use crate::{
    ConfigError, DnsResolver, Event, Failure, Lookup, Outcome, Probe, ProbeBackend, ProbeCount,
    ProbeMode, ProbeSession, Resolution, ResolutionSource, Resolver, RunError, Session,
    SessionConfig, SessionError, StopReason, Summary, stats::Statistics,
};
use std::{
    convert::Infallible,
    future::{Future, pending},
    io,
    net::SocketAddr,
    ops::ControlFlow,
    time::{Duration, SystemTime},
};
use tokio::time::{Instant, sleep_until};

#[derive(Debug)]
pub struct Engine<R = DnsResolver, B = ProbeMode> {
    resolver: R,
    backend: B,
}
impl Default for Engine {
    fn default() -> Self {
        Self::new(DnsResolver::default(), ProbeMode::Connect)
    }
}
impl<R, B> Engine<R, B> {
    pub fn new(resolver: R, backend: B) -> Self {
        Self { resolver, backend }
    }
}

impl<R: Resolver, B: ProbeBackend> Engine<R, B> {
    /// Streams borrowed events. The handler may stop the session or return its own error.
    /// Handlers run inline and must return promptly. The caller provides a Tokio runtime
    /// with I/O and time enabled; the engine never creates a runtime.
    pub async fn run<H, E>(
        &self,
        config: &SessionConfig,
        handler: H,
    ) -> Result<Summary, RunError<E>>
    where
        H: FnMut(Event<'_>) -> Result<ControlFlow<()>, E>,
    {
        self.run_until(config, pending(), handler).await
    }

    /// Cancellation has priority over deadlines, which have priority over network results.
    /// A cancelled in-flight connection is recorded separately from failed attempts.
    pub async fn run_until<H, E, F>(
        &self,
        config: &SessionConfig,
        cancel: F,
        mut handler: H,
    ) -> Result<Summary, RunError<E>>
    where
        H: FnMut(Event<'_>) -> Result<ControlFlow<()>, E>,
        F: Future<Output = ()>,
    {
        let mut state = RunState::new(config, self.backend.mode());
        tokio::pin!(cancel);
        let resolution = tokio::select! {
            biased;
            _ = &mut cancel => return state.finish(StopReason::Cancelled, &mut handler),
            result = self.resolve(config, state.mode) => result?,
        };
        let selected = resolution.selected();
        let mut endpoint =
            self.backend
                .prepare(selected)
                .map_err(|source| SessionError::ProbeSetup {
                    mode: state.mode,
                    source,
                })?;
        state.resolution = Some((selected, resolution.elapsed()));
        let action = handler(Event::Resolved(&resolution)).map_err(RunError::Handler)?;
        drop(resolution);
        if action.is_break() {
            return state.finish(StopReason::HandlerStopped, &mut handler);
        }

        let mut next_start = Instant::now();
        loop {
            tokio::select! {
                biased;
                _ = &mut cancel => return state.finish(StopReason::Cancelled, &mut handler),
                _ = sleep_until(next_start) => {},
            }
            let started = Instant::now();
            let started_at = SystemTime::now();
            let probe_deadline = deadline(started, config.probe_timeout)?;
            let outcome = tokio::select! {
                biased;
                _ = &mut cancel => Outcome::Cancelled,
                _ = sleep_until(probe_deadline) => Outcome::TimedOut,
                result = endpoint.probe() => {
                    if Instant::now() >= probe_deadline { Outcome::TimedOut }
                    else {
                        match result {
                            Ok(rtt) => Outcome::Open { rtt },
                            Err(error) if error.kind() == io::ErrorKind::TimedOut => Outcome::TimedOut,
                            Err(error) => Outcome::Failed(Failure::from_io(error)),
                        }
                    }
                }
            };
            let elapsed = started.elapsed();
            let jitter = state.stats.observe(&outcome);
            let probe = Probe {
                mode: state.mode,
                sequence: state.stats.counts().attempted(),
                address: selected,
                started_at,
                elapsed,
                timeout: config.probe_timeout,
                outcome,
                jitter,
            };
            let action = handler(Event::Probe(&probe)).map_err(RunError::Handler)?;
            if let Some(reason) = state.stop_reason(&probe, action) {
                return state.finish(reason, &mut handler);
            }
            next_start = deadline(started, config.interval)?;
        }
    }

    async fn resolve(
        &self,
        config: &SessionConfig,
        mode: ProbeMode,
    ) -> Result<Resolution, SessionError> {
        let resolve_started = Instant::now();
        let resolve_wall = SystemTime::now();
        let resolve_deadline = deadline(resolve_started, config.resolve_timeout)?;
        let resolve = async {
            match config.target.literal_address() {
                Some(address) => Ok(Lookup {
                    addresses: vec![address],
                    source: ResolutionSource::Literal,
                }),
                None => self.resolver.resolve(&config.target, config.family).await,
            }
        };
        let timeout = SessionError::ResolveTimeout(config.resolve_timeout);
        let result = tokio::select! {
            biased;
            _ = sleep_until(resolve_deadline) => return Err(timeout),
            result = resolve => result,
        };
        if Instant::now() >= resolve_deadline {
            return Err(timeout);
        }
        let lookup = result.map_err(SessionError::Resolve)?;
        let mut candidates = Vec::new();
        for address in lookup.addresses {
            if address.port() != config.target.port() {
                return Err(SessionError::Resolve(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "resolver returned an address with a different port",
                )));
            }
            if config.family.accepts(&address) && !candidates.contains(&address) {
                candidates.push(address);
            }
        }
        let selected = *candidates.first().ok_or(SessionError::NoAddress)?;
        Ok(Resolution {
            mode,
            target: config.target.clone(),
            candidates,
            source: lookup.source,
            selected,
            started_at: resolve_wall,
            elapsed: resolve_started.elapsed(),
        })
    }

    /// Collects a finite session. Use streaming events for continuous sessions.
    pub async fn collect(&self, config: &SessionConfig) -> Result<Session, SessionError> {
        self.collect_until(config, pending()).await
    }

    pub async fn collect_until<F: Future<Output = ()>>(
        &self,
        config: &SessionConfig,
        cancel: F,
    ) -> Result<Session, SessionError> {
        if matches!(config.count, ProbeCount::Continuous) {
            return Err(ConfigError::ContinuousCollection.into());
        }
        let mut resolution = None;
        let mut probes = Vec::new();
        let result = self
            .run_until(config, cancel, |event| {
                match event {
                    Event::Resolved(value) => resolution = Some(value.clone()),
                    Event::Probe(value) => probes.push(value.clone()),
                    Event::Summary(_) => {}
                }
                Ok::<_, Infallible>(ControlFlow::Continue(()))
            })
            .await;
        let summary = match result {
            Ok(summary) => summary,
            Err(RunError::Session(error)) => return Err(error),
            Err(RunError::Handler(never)) => match never {},
        };
        Ok(Session {
            resolution,
            probes,
            summary,
        })
    }
}

fn deadline(start: Instant, duration: Duration) -> Result<Instant, SessionError> {
    start
        .checked_add(duration)
        .ok_or_else(|| ConfigError::DurationOverflow.into())
}

struct RunState<'a> {
    mode: ProbeMode,
    config: &'a SessionConfig,
    started: Instant,
    started_at: SystemTime,
    stats: Statistics,
    resolution: Option<(SocketAddr, Duration)>,
}
impl<'a> RunState<'a> {
    fn new(config: &'a SessionConfig, mode: ProbeMode) -> Self {
        Self {
            config,
            mode,
            started: Instant::now(),
            started_at: SystemTime::now(),
            stats: Statistics::new(config.jitter),
            resolution: None,
        }
    }
    fn stop_reason(&self, probe: &Probe, action: ControlFlow<()>) -> Option<StopReason> {
        if matches!(probe.outcome(), Outcome::Cancelled) {
            Some(StopReason::Cancelled)
        } else if action.is_break() {
            Some(StopReason::HandlerStopped)
        } else if self.config.exit_on_success && probe.outcome().is_open() {
            Some(StopReason::FirstSuccess)
        } else if let ProbeCount::Finite(count) = self.config.count
            && probe.sequence() >= count.get() as u64
        {
            Some(StopReason::CountReached)
        } else {
            None
        }
    }

    fn finish<H, E>(&self, reason: StopReason, handler: &mut H) -> Result<Summary, RunError<E>>
    where
        H: FnMut(Event<'_>) -> Result<ControlFlow<()>, E>,
    {
        let (address, resolution_elapsed) = self.resolution.unzip();
        let summary = Summary {
            mode: self.mode,
            target: self.config.target.clone(),
            address,
            started_at: self.started_at,
            finished_at: SystemTime::now(),
            elapsed: self.started.elapsed(),
            resolution_elapsed,
            reason,
            counts: self.stats.counts(),
            latency: self.stats.latency(),
            jitter_samples: self.stats.jitter_samples(),
            jitter_p95: self.stats.jitter_p95(),
        };
        let _ = handler(Event::Summary(&summary)).map_err(RunError::Handler)?;
        Ok(summary)
    }
}
