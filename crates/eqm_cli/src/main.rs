//! Command-line entry point for EquivalenceMatrix.

#![forbid(unsafe_code)]

mod cli;
mod commands;
mod failure;
mod renderer;
mod session;
#[cfg(test)]
mod test_support;

use std::io::{self, IsTerminal};
use std::process::ExitCode;

fn main() -> ExitCode {
    match cli::parse(std::env::args().skip(1)) {
        Ok(cli::ParseOutcome::Help) => {
            print!("{}", cli::help());
            ExitCode::SUCCESS
        }
        Ok(cli::ParseOutcome::Run(parsed)) => {
            let command = parsed.command.name;
            if command == cli::CommandName::McpServe {
                return match std::env::current_dir()
                    .map_err(|error| Box::new(error) as Box<dyn std::error::Error>)
                    .and_then(|start| commands::mcp::serve_stdio(parsed, &start))
                {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(error) => {
                        eprintln!("error: {error}");
                        ExitCode::from(6)
                    }
                };
            }
            let format = parsed.global.format;
            let no_progress = parsed.global.no_progress;
            let color = parsed.global.color;
            let output = renderer::explicit_output_path(parsed.global.output.clone());
            let _decorate = renderer::color_enabled(format, color, io::stdout().is_terminal());
            let mut stderr = io::stderr();
            let mut reporter = renderer::StderrReporter::new(&mut stderr, no_progress);
            let output = match output
                .as_deref()
                .map(renderer::prepare_explicit_output)
                .transpose()
            {
                Ok(path) => path,
                Err(_) => {
                    failure::report_failure(
                        &failure::invalid_output(command),
                        format,
                        None,
                        true,
                        &mut io::stdout(),
                        &mut reporter,
                    );
                    return ExitCode::from(6);
                }
            };
            let cancellation = eqm_runner::CancellationToken::default();
            if (command == cli::CommandName::Discover
                || (command == cli::CommandName::Verify
                    && !parsed.command.options.contains_key("--dry-run")))
                && ctrlc::set_handler({
                    let cancellation = cancellation.clone();
                    move || cancellation.cancel()
                })
                .is_err()
            {
                failure::report_failure(
                    &failure::unavailable(command),
                    format,
                    output.as_ref(),
                    true,
                    &mut io::stdout(),
                    &mut reporter,
                );
                return ExitCode::from(6);
            }
            if reporter.progress("rendering command result").is_err() {
                failure::report_failure(
                    &failure::unavailable(command),
                    format,
                    output.as_ref(),
                    true,
                    &mut io::stdout(),
                    &mut reporter,
                );
                return ExitCode::from(6);
            }
            let execution = std::env::current_dir()
                .map_err(|error| Box::new(error) as Box<dyn std::error::Error>)
                .and_then(|start| commands::execute_cancellable(parsed, &start, &cancellation));
            let execution = match execution {
                Ok(value) => value,
                Err(error) => {
                    let report = failure::execution_failure(command, error.as_ref());
                    failure::report_failure(
                        &report,
                        format,
                        output.as_ref(),
                        true,
                        &mut io::stdout(),
                        &mut reporter,
                    );
                    return ExitCode::from(report.error.exit_code);
                }
            };
            ExitCode::from(failure::finish_command(
                command,
                format,
                execution,
                output.as_ref(),
                &mut io::stdout(),
                &mut reporter,
            ))
        }
        Err(error) => {
            if let Some((command, format)) = error.command_output()
                && format != cli::OutputFormat::Human
            {
                let mut stderr = io::stderr();
                let mut reporter = renderer::StderrReporter::new(&mut stderr, true);
                failure::report_failure(
                    &failure::usage_failure(command),
                    format,
                    None,
                    true,
                    &mut io::stdout(),
                    &mut reporter,
                );
            } else {
                eprintln!("error: {error}\n\n{}", cli::help());
            }
            ExitCode::from(cli::USAGE_EXIT)
        }
    }
}
