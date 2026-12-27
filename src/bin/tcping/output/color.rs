use anstream::ColorChoice;
use anstyle::{AnsiColor, Style};
use std::env;
use tcping::{FailureKind, Outcome};

pub(crate) fn enabled(choice: ColorChoice, is_terminal: bool) -> bool {
    match choice {
        ColorChoice::Always | ColorChoice::AlwaysAnsi => true,
        ColorChoice::Never => false,
        ColorChoice::Auto => {
            is_terminal
                && env::var_os("NO_COLOR").is_none_or(|value| value.is_empty())
                && env::var_os("TERM").is_none_or(|value| value != "dumb")
        }
    }
}

pub(super) fn status(outcome: &Outcome, enabled: bool) -> Style {
    if !enabled {
        return Style::new();
    }
    let color = match outcome {
        Outcome::Open { .. } => AnsiColor::Green,
        Outcome::Cancelled => AnsiColor::BrightBlack,
        Outcome::TimedOut => AnsiColor::Yellow,
        Outcome::Failed(failure)
            if matches!(
                failure.kind(),
                FailureKind::HostUnreachable | FailureKind::NetworkUnreachable
            ) =>
        {
            AnsiColor::Yellow
        }
        _ => AnsiColor::Red,
    };
    color.on_default()
}
