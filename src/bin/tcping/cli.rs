use anstream::ColorChoice;
use osarg::{
    Arg::{Long, Short, Value},
    ErrorKind, Parser, standard,
};
use std::{
    ffi::OsString,
    io::{self, Write},
    num::{NonZeroU64, NonZeroUsize},
    str::FromStr,
    time::Duration,
};
use tcping::{AddressFamily, ConfigError, ProbeMode, SessionConfig, Target};

pub(crate) const USAGE: &str = "Usage: tcping [OPTIONS] <HOST:PORT>";

#[derive(Debug, thiserror::Error)]
pub(crate) enum ParseError {
    #[error(transparent)]
    Argument(#[from] osarg::Error),
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("{0} requires a positive integer")]
    InvalidNumber(&'static str),
    #[error("{0}")]
    Invalid(&'static str),
}

#[derive(Debug)]
pub(crate) enum Command {
    Run(Args),
    Print(standard::Flag),
}

#[derive(Debug)]
pub(crate) struct Args {
    pub config: SessionConfig,
    pub mode: ProbeMode,
    pub output_mode: OutputMode,
    pub color: ColorChoice,
    pub timestamp: Option<TimestampFormat>,
}

#[derive(Default)]
struct SessionOptions {
    target: Option<Target>,
    count: Option<NonZeroUsize>,
    interval_ms: Option<NonZeroU64>,
    timeout_ms: Option<NonZeroU64>,
    resolve_timeout_ms: Option<NonZeroU64>,
    continuous: bool,
    exit_on_success: bool,
    jitter: bool,
    ipv4: bool,
    ipv6: bool,
}

impl SessionOptions {
    fn into_config(self) -> Result<SessionConfig, ParseError> {
        let family = match (self.ipv4, self.ipv6) {
            (true, true) => return Err(ParseError::Invalid("--ipv4 conflicts with --ipv6")),
            (true, false) => AddressFamily::Ipv4,
            (false, true) => AddressFamily::Ipv6,
            (false, false) => AddressFamily::Any,
        };
        let target = osarg::required(self.target, "<HOST:PORT>")?;
        let config = SessionConfig::new(target)
            .with_family(family)
            .exit_on_success(self.exit_on_success)
            .jitter(self.jitter);
        let mut config = match (self.continuous, self.count) {
            (true, Some(_)) => {
                return Err(ParseError::Invalid("--continuous conflicts with --count"));
            }
            (true, None) => config.continuous(),
            (false, Some(count)) => config.with_count(count.get())?,
            (false, None) => config,
        };
        if let Some(ms) = self.timeout_ms {
            config = config.with_probe_timeout(Duration::from_millis(ms.get()))?;
        }
        if let Some(ms) = self.resolve_timeout_ms {
            config = config.with_resolve_timeout(Duration::from_millis(ms.get()))?;
        }
        if let Some(ms) = self.interval_ms {
            config = config.with_interval(Duration::from_millis(ms.get()))?;
        }
        Ok(config)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OutputMode {
    Normal,
    Json,
    Csv,
    Md,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TimestampFormat {
    Unix,
    Iso8601,
}

pub(crate) fn write_info(flag: standard::Flag, writer: &mut impl Write) -> io::Result<()> {
    match flag {
        standard::Flag::Version => writeln!(writer, "tcping {}", env!("CARGO_PKG_VERSION")),
        standard::Flag::Help => write!(
            writer,
            include_str!("help.txt"),
            description = env!("CARGO_PKG_DESCRIPTION"),
            usage = USAGE,
            mode = ProbeMode::default(),
            count = SessionConfig::DEFAULT_COUNT,
            timeout = SessionConfig::DEFAULT_PROBE_TIMEOUT_MS,
            resolve_timeout = SessionConfig::DEFAULT_RESOLVE_TIMEOUT_MS,
            interval = SessionConfig::DEFAULT_INTERVAL_MS,
        ),
    }
}

fn number<T: FromStr>(option: &'static str, value: &str) -> Result<T, ParseError> {
    value.parse().map_err(|_| ParseError::InvalidNumber(option))
}

// osarg keeps the '=' in a short option's suffix. Only strip it for '-c=2', never '-c =2'.
fn option_value<I: Iterator<Item: Into<OsString>>>(
    parser: &mut Parser<I>,
    short: bool,
) -> Result<&str, osarg::Error> {
    let attached =
        short && matches!(parser.check_flag(), Err(e) if e.kind() == ErrorKind::UnexpectedValue);
    let value = parser.string()?;
    Ok(if attached {
        value.strip_prefix('=').unwrap_or(value)
    } else {
        value
    })
}

fn timestamp<I: Iterator<Item: Into<OsString>>>(
    parser: &mut Parser<I>,
) -> Result<TimestampFormat, ParseError> {
    match parser.check_flag() {
        Ok(()) => Ok(TimestampFormat::Iso8601),
        Err(error) if error.kind() == ErrorKind::UnexpectedValue => match parser.string()? {
            "iso8601" => Ok(TimestampFormat::Iso8601),
            "unix" => Ok(TimestampFormat::Unix),
            _ => Err(ParseError::Invalid(
                "expected --timestamp=unix or --timestamp=iso8601",
            )),
        },
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn parse<I: Iterator<Item: Into<OsString>>>(
    mut parser: Parser<I>,
) -> Result<Command, ParseError> {
    use ParseError::Invalid;
    let mut session = SessionOptions::default();
    let mut mode = None;
    let mut output_mode = None;
    let mut color = None;
    let mut timestamp_format = None;
    let mut unix_timestamp = false;

    while let Some(arg) = parser.next()? {
        if let Some(flag) = standard::classify(arg) {
            parser.check_flag()?;
            return Ok(Command::Print(flag));
        }
        let short = arg.as_short().is_some();
        match arg {
            Short('4') | Long("ipv4") => parser.store_flag(&mut session.ipv4)?,
            Short('6') | Long("ipv6") => parser.store_flag(&mut session.ipv6)?,
            Short('t') | Long("continuous") => parser.store_flag(&mut session.continuous)?,
            Short('e') | Long("exit-on-success") => {
                parser.store_flag(&mut session.exit_on_success)?
            }
            Short('j') | Long("jitter") => parser.store_flag(&mut session.jitter)?,
            Short('D') => parser.store_flag(&mut unix_timestamp)?,
            Long("interval-ms") if session.interval_ms.is_none() => {
                session.interval_ms = Some(number("--interval-ms", parser.string()?)?);
            }
            Long("timeout-ms") if session.timeout_ms.is_none() => {
                session.timeout_ms = Some(number("--timeout-ms", parser.string()?)?);
            }
            Long("resolve-timeout-ms") if session.resolve_timeout_ms.is_none() => {
                session.resolve_timeout_ms =
                    Some(number("--resolve-timeout-ms", parser.string()?)?);
            }
            Long("mode") if mode.is_none() => mode = Some(parser.string()?.parse()?),
            Short('c') | Long("count") if session.count.is_none() => {
                session.count = Some(number("--count", option_value(&mut parser, short)?)?);
            }
            Short('o') | Long("output-mode") if output_mode.is_none() => {
                output_mode = Some(match option_value(&mut parser, short)? {
                    "normal" => OutputMode::Normal,
                    "json" => OutputMode::Json,
                    "csv" => OutputMode::Csv,
                    "md" => OutputMode::Md,
                    _ => return Err(Invalid("expected --output-mode normal, json, csv or md")),
                });
            }
            Long("color") if color.is_none() => {
                color = Some(match parser.string()? {
                    "auto" => ColorChoice::Auto,
                    "always" => ColorChoice::Always,
                    "never" => ColorChoice::Never,
                    _ => return Err(Invalid("expected --color auto, always or never")),
                });
            }
            Long("timestamp" | "date") if timestamp_format.is_none() => {
                timestamp_format = Some(timestamp(&mut parser)?);
            }
            Value(value) if session.target.is_none() => {
                session.target = Some(value.to_str()?.parse()?)
            }
            other => return Err(other.unexpected().into()),
        }
    }

    if unix_timestamp && timestamp_format.is_some() {
        return Err(Invalid("--timestamp conflicts with -D"));
    }

    Ok(Command::Run(Args {
        config: session.into_config()?,
        mode: mode.unwrap_or_default(),
        output_mode: output_mode.unwrap_or(OutputMode::Normal),
        color: color.unwrap_or(ColorChoice::Auto),
        timestamp: if unix_timestamp {
            Some(TimestampFormat::Unix)
        } else {
            timestamp_format
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: impl IntoIterator<Item: Into<OsString>>) -> Result<Args, ParseError> {
        match parse(Parser::from_args(args))? {
            Command::Run(args) => Ok(args),
            Command::Print(flag) => panic!("unexpected {flag:?}"),
        }
    }

    #[test]
    fn defaults_match_library_configuration_and_overrides_are_preserved() {
        let defaults = SessionConfig::new("localhost:80".parse().unwrap());
        let parsed = parse_args(["localhost:80"]).unwrap().config;
        assert_eq!(parsed.count(), defaults.count());
        assert_eq!(parsed.interval(), defaults.interval());
        assert_eq!(parsed.probe_timeout(), defaults.probe_timeout());
        assert_eq!(parsed.resolve_timeout(), defaults.resolve_timeout());
        let parsed = parse_args([
            "localhost:80",
            "-c",
            "7",
            "--interval-ms",
            "123",
            "--timeout-ms",
            "456",
            "--resolve-timeout-ms",
            "789",
        ])
        .unwrap()
        .config;
        assert_eq!(parsed.count(), tcping::ProbeCount::finite(7).unwrap());
        assert_eq!(parsed.interval(), Duration::from_millis(123));
        assert_eq!(parsed.probe_timeout(), Duration::from_millis(456));
        assert_eq!(parsed.resolve_timeout(), Duration::from_millis(789));
    }
    #[test]
    fn invalid_numbers_identify_the_option() {
        for name in [
            "--count",
            "--timeout-ms",
            "--resolve-timeout-ms",
            "--interval-ms",
        ] {
            for value in ["0", "abc"] {
                let error = parse_args(["localhost:80", name, value]).unwrap_err();
                assert!(error.to_string().contains(name), "{name} {value}: {error}");
            }
        }
    }

    #[test]
    fn validates_values_and_conflicts() {
        for args in [
            vec!["-4", "-6"],
            vec!["-t", "-c", "2"],
            vec!["--timestamp", "-D"],
            vec!["-D", "--date=unix"],
            vec!["--timestamp="],
            vec!["--timestamp", "unix"],
            vec!["--color=auto", "--color=always"],
            vec!["--mode=connect", "--mode=connect"],
            vec!["--interval-ms=10", "--interval-ms=20"],
            vec!["-o=json", "--output-mode=csv"],
            vec!["-c", "=2"],
            vec!["--count==2"],
            vec!["-o", "=json"],
            vec!["--output-mode==json"],
            vec!["-o", "unknown"],
            vec!["-o", "color"],
            vec!["--color", "unknown"],
            vec!["--mode", "unknown"],
        ] {
            assert!(
                parse_args(["localhost:80"].into_iter().chain(args.iter().copied())).is_err(),
                "{args:?}"
            );
        }
    }

    #[test]
    fn grouped_short_options_and_attached_values_are_supported() {
        for (count, output) in [("-4jc2", "-ojson"), ("-4jc=2", "-o=json")] {
            let args = parse_args([count, output, "-D", "--", "localhost:80"]).unwrap();
            let config = args.config;
            assert_eq!(config.count(), tcping::ProbeCount::finite(2).unwrap());
            assert_eq!(config.family(), AddressFamily::Ipv4);
            assert_eq!(args.output_mode, OutputMode::Json);
            assert_eq!(args.timestamp, Some(TimestampFormat::Unix));
        }
    }
    #[test]
    fn optional_timestamp_does_not_consume_the_target() {
        let args = parse_args(["--timestamp", "localhost:80"]).unwrap();
        assert_eq!(args.timestamp, Some(TimestampFormat::Iso8601));
        let args = parse_args(["localhost:80", "--date=unix", "-4"]).unwrap();
        assert_eq!(args.timestamp, Some(TimestampFormat::Unix));
        assert_eq!(args.config.family(), AddressFamily::Ipv4);
    }
}
