//! Read-only command-line access to a vault.

mod args;
mod commands;
mod mcp;

use args::Command;
use openobsidian_engine::VaultReader;
use std::error::Error;
use std::io::{self, Write};
use std::process::ExitCode;

fn main() -> ExitCode {
    let command = match args::parse(std::env::args_os().skip(1)) {
        Ok(command) => command,
        Err(error) => {
            eprintln!("openobsidian-cli: {error}\n\n{}", args::USAGE);
            return ExitCode::from(2);
        }
    };
    match execute(command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("openobsidian-cli: {error}");
            ExitCode::FAILURE
        }
    }
}

fn execute(command: Command) -> Result<(), Box<dyn Error>> {
    let mut output = io::stdout().lock();
    match command {
        Command::Help => output.write_all(args::USAGE.as_bytes())?,
        Command::Mcp { vault } => {
            let reader = VaultReader::open(vault)?;
            mcp::serve(&reader, io::stdin().lock(), &mut output)?;
        }
        Command::Query { vault, json, query } => {
            let reader = VaultReader::open(vault)?;
            let result = commands::run(&reader, &query)?;
            if json {
                writeln!(output, "{result}")?;
            } else {
                output.write_all(commands::text(&query, &result).as_bytes())?;
                for warning in commands::warnings(&result) {
                    eprintln!("openobsidian-cli: {warning}");
                }
            }
        }
    }
    output.flush()?;
    Ok(())
}
