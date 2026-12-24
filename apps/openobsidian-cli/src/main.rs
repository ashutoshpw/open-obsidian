//! Command-line access to a vault: reading it, and proposing changes for review in the app.

mod args;
mod commands;
mod mcp;
mod propose;

use args::Command;
use openobsidian_engine::VaultReader;
use std::error::Error;
use std::io::{self, Read, Write};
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
            let reader = VaultReader::open(&vault)?;
            mcp::serve(&reader, &vault, io::stdin().lock(), &mut output)?;
        }
        Command::Propose { vault, json } => {
            let reader = VaultReader::open(&vault)?;
            let mut input = Vec::new();
            io::stdin()
                .lock()
                .take(propose::MAX_REQUEST_BYTES + 1)
                .read_to_end(&mut input)?;
            if input.len() as u64 > propose::MAX_REQUEST_BYTES {
                return Err("the request is too large".into());
            }
            let request = propose::request(&serde_json::from_slice(&input)?)?;
            let result = propose::queue(&reader, &vault, request)?;
            if json {
                writeln!(output, "{result}")?;
            } else {
                writeln!(
                    output,
                    "Proposal {} is waiting for review in the app; the vault is unchanged.",
                    result["proposal"].as_str().unwrap_or_default()
                )?;
            }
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
