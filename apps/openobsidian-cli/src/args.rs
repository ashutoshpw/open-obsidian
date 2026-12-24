//! Command-line parsing.

use crate::commands::{DEFAULT_CONTEXT_BUDGET, DEFAULT_SEARCH_BUDGET, DEFAULT_SEARCH_LIMIT, Query};
use openobsidian_engine::{
    ContextOptions, DEFAULT_CONTEXT_FOLDER, DEFAULT_STALE_DAYS, SearchOptions,
};
use std::ffi::OsString;
use std::path::PathBuf;

pub const USAGE: &str = "\
Usage: openobsidian-cli <command> --vault <dir> [--json]

Commands:
  search <text>                 Rank note passages by heading; options:
    [--limit <n>]                 most passages (default 20)
    [--budget <chars>]            most characters of passage text (default 8000)
    [--project <name>]            leave out notes of other projects
    [--exclude <path>]...         leave out a file or folder
  context                       Print rules, open threads and the last handoff; options:
    [--folder <dir>]              vault folder of the three notes (default agent)
    [--budget <chars>]            most characters of note text (default 8000)
  read <path>                   Print one file
  backlinks <path>              List notes linking to a file
  tags [tag]                    Count tags, or list the notes with one tag
  doctor                        List broken and ambiguous links, orphans, identical files
    [--stale-days <n>]            and open tasks in notes unchanged for n days (default 30)
  propose                       Queue a change from JSON on standard input for review
  capture [text]                Queue text, or standard input, as an untrusted inbox note; options:
    [--folder <dir>]              vault folder of the new note (default inbox)
    [--source <text>]             where the text came from
  mcp                           Serve the commands above as MCP tools over stdio; capture is
                                the propose tool with type capture

No command writes to the vault: propose and capture store the change in the app's data
directory, and only accepting it in the app changes the vault. Put -- before an argument that starts with a
dash.
";

#[derive(Debug, Eq, PartialEq)]
pub enum Command {
    Help,
    Mcp {
        vault: PathBuf,
    },
    Propose {
        vault: PathBuf,
        json: bool,
    },
    Capture {
        vault: PathBuf,
        json: bool,
        /// `None` reads standard input.
        text: Option<String>,
        folder: Option<String>,
        source: Option<String>,
    },
    Query {
        vault: PathBuf,
        json: bool,
        query: Query,
    },
}

/// Parses the arguments that follow the program name.
pub fn parse(arguments: impl IntoIterator<Item = OsString>) -> Result<Command, String> {
    let mut arguments = arguments.into_iter();
    let mut vault = None;
    let mut json = false;
    let mut limit = None;
    let mut budget = None;
    let mut project = None;
    let mut folder = None;
    let mut stale_days = None;
    let mut source = None;
    let mut exclude = Vec::new();
    let mut positional = Vec::new();
    let mut options_ended = false;
    while let Some(argument) = arguments.next() {
        if !options_ended {
            match argument.to_str() {
                Some("--") => {
                    options_ended = true;
                    continue;
                }
                Some("--help" | "-h") => return Ok(Command::Help),
                Some("--json") => {
                    json = true;
                    continue;
                }
                Some("--vault") => {
                    let value = arguments.next().ok_or("--vault needs a directory")?;
                    vault = Some(PathBuf::from(value));
                    continue;
                }
                Some(option @ ("--limit" | "--budget" | "--stale-days")) => {
                    let value = arguments.next().and_then(|value| value.into_string().ok());
                    let value = value
                        .and_then(|value| value.parse::<usize>().ok())
                        .ok_or_else(|| format!("{option} needs a whole number"))?;
                    match option {
                        "--limit" => limit = Some(value),
                        "--budget" => budget = Some(value),
                        _ => stale_days = Some(value),
                    }
                    continue;
                }
                Some(option @ ("--project" | "--exclude" | "--folder" | "--source")) => {
                    let value = arguments
                        .next()
                        .and_then(|value| value.into_string().ok())
                        .ok_or_else(|| format!("{option} needs a value"))?;
                    match option {
                        "--project" => project = Some(value),
                        "--folder" => folder = Some(value),
                        "--source" => source = Some(value),
                        _ => exclude.push(value),
                    }
                    continue;
                }
                Some(option) if option.starts_with('-') => {
                    return Err(format!("unknown option {option}"));
                }
                _ => {}
            }
        }
        positional.push(
            argument
                .into_string()
                .map_err(|_| "arguments must be valid UTF-8")?,
        );
    }

    let mut positional = positional.into_iter();
    let command = positional.next().ok_or("missing command")?;
    let narrowed = limit.is_some() || project.is_some() || !exclude.is_empty();
    if narrowed && command != "search" {
        return Err("--limit, --project and --exclude only apply to search".to_owned());
    }
    if budget.is_some() && !matches!(command.as_str(), "search" | "context") {
        return Err("--budget only applies to search and context".to_owned());
    }
    if stale_days.is_some() && command != "doctor" {
        return Err("--stale-days only applies to doctor".to_owned());
    }
    if folder.is_some() && !matches!(command.as_str(), "context" | "capture") {
        return Err("--folder only applies to context and capture".to_owned());
    }
    if source.is_some() && command != "capture" {
        return Err("--source only applies to capture".to_owned());
    }
    if command == "mcp" {
        if json {
            return Err("--json does not apply to mcp".to_owned());
        }
        if let Some(extra) = positional.next() {
            return Err(format!("unexpected argument {extra}"));
        }
        return Ok(Command::Mcp {
            vault: vault.ok_or("--vault <dir> is required")?,
        });
    }
    if command == "propose" {
        if let Some(extra) = positional.next() {
            return Err(format!("unexpected argument {extra}"));
        }
        return Ok(Command::Propose {
            vault: vault.ok_or("--vault <dir> is required")?,
            json,
        });
    }
    if command == "capture" {
        let text = positional.next();
        if let Some(extra) = positional.next() {
            return Err(format!("unexpected argument {extra}"));
        }
        return Ok(Command::Capture {
            vault: vault.ok_or("--vault <dir> is required")?,
            json,
            text,
            folder,
            source,
        });
    }
    let mut operand = || {
        positional
            .next()
            .ok_or_else(|| format!("{command} needs an argument"))
    };
    let query = match command.as_str() {
        "search" => Query::Search {
            query: operand()?,
            options: SearchOptions {
                limit: limit.unwrap_or(DEFAULT_SEARCH_LIMIT),
                budget: Some(budget.unwrap_or(DEFAULT_SEARCH_BUDGET)),
                project,
                exclude,
            },
        },
        "context" => Query::Context {
            options: ContextOptions {
                folder: folder.unwrap_or_else(|| DEFAULT_CONTEXT_FOLDER.to_owned()),
                budget: budget.unwrap_or(DEFAULT_CONTEXT_BUDGET),
            },
        },
        "read" => Query::Read { path: operand()? },
        "doctor" => Query::Doctor {
            stale_days: stale_days.map_or(DEFAULT_STALE_DAYS, |days| days as u64),
        },
        "backlinks" => Query::Backlinks { path: operand()? },
        "tags" => Query::Tags {
            tag: positional.next(),
        },
        other => return Err(format!("unknown command {other}")),
    };
    if let Some(extra) = positional.next() {
        return Err(format!("unexpected argument {extra}"));
    }
    Ok(Command::Query {
        vault: vault.ok_or("--vault <dir> is required")?,
        json,
        query,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_words(words: &[&str]) -> Result<Command, String> {
        parse(words.iter().map(OsString::from))
    }

    #[test]
    fn parses_options_in_any_position() {
        let command = parse_words(&[
            "--json",
            "search",
            "--limit",
            "3",
            "--exclude",
            "x",
            "--budget",
            "9",
            "--project",
            "p",
            "--exclude",
            "y",
            "--vault",
            "v",
            "a b",
        ]);
        assert_eq!(
            command,
            Ok(Command::Query {
                vault: PathBuf::from("v"),
                json: true,
                query: Query::Search {
                    query: "a b".to_owned(),
                    options: SearchOptions {
                        limit: 3,
                        budget: Some(9),
                        project: Some("p".to_owned()),
                        exclude: vec!["x".to_owned(), "y".to_owned()],
                    },
                },
            })
        );
    }

    #[test]
    fn double_dash_ends_options() {
        let command = parse_words(&["search", "--vault", "v", "--", "--json"]).unwrap();
        assert!(matches!(
            command,
            Command::Query {
                json: false,
                query: Query::Search { query, .. },
                ..
            } if query == "--json"
        ));
    }

    #[test]
    fn rejects_incomplete_or_unknown_input() {
        for words in [
            &[] as &[&str],
            &["read", "--vault", "v"],
            &["read", "a.md"],
            &["read", "a.md", "b.md", "--vault", "v"],
            &["tags", "--limit", "1", "--vault", "v"],
            &["read", "a.md", "--budget", "1", "--vault", "v"],
            &["search", "a", "--folder", "f", "--vault", "v"],
            &["context", "--limit", "1", "--vault", "v"],
            &["context", "extra", "--vault", "v"],
            &["search", "a", "--budget", "-1", "--vault", "v"],
            &["write", "a.md", "--vault", "v"],
            &["propose", "a.md", "--vault", "v"],
            &["propose", "--budget", "1", "--vault", "v"],
            &["tags", "--force", "--vault", "v"],
            &["tags", "--stale-days", "1", "--vault", "v"],
            &["capture", "a", "b", "--vault", "v"],
            &["propose", "--source", "s", "--vault", "v"],
            &["doctor", "extra", "--vault", "v"],
        ] {
            assert!(parse_words(words).is_err(), "{words:?}");
        }
    }
}
