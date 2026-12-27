mod app;
mod cli;
mod output;
mod signals;

use cli::Command;
use std::{
    io::{self, Write},
    process::ExitCode,
};

fn main() -> ExitCode {
    let result = match cli::parse(osarg::Parser::from_env()) {
        Ok(Command::Run(args)) => app::run(args),
        Ok(Command::Print(flag)) => match cli::write_info(flag, &mut io::stdout().lock()) {
            Ok(()) => Ok(0),
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(0),
            Err(error) => Err(error.into()),
        },
        Err(error) => {
            let _ = writeln!(
                io::stderr().lock(),
                "error: {}\n\n{}\n\nFor more information, try '--help'.",
                output::single_line(&error.to_string()),
                cli::USAGE,
            );
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            let _ = writeln!(
                io::stderr().lock(),
                "error: {}",
                output::single_line(&error.to_string())
            );
            ExitCode::from(2)
        }
    }
}
