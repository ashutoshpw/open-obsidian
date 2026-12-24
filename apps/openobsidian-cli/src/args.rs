//! Command-line parsing.

use crate::commands::{DEFAULT_SEARCH_LIMIT, Query};
use std::ffi::OsString;
use std::path::PathBuf;

pub const USAGE: &str = "\
Usage: openobsidian-cli <command> --vault <dir> [--json]

Commands:
  search <text> [--limit <n>]   Find notes by text or path
  read <path>                   Print one file
  backlinks <path>              List notes linking to a file
  tags [tag]                    Count tags, or list the notes with one tag
  mcp                           Serve the commands above as MCP tools over stdio

All commands only read the vault. Put -- before an argument that starts with a dash.
";

#[derive(Debug, Eq, PartialEq)]
pub enum Command {
    Help,
    Mcp {
        vault: PathBuf,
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
                Some("--limit") => {
                    let value = arguments.next().and_then(|value| value.into_string().ok());
                    let value = value.and_then(|value| value.parse::<usize>().ok());
                    limit = Some(value.ok_or("--limit needs a whole number")?);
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
    if limit.is_some() && command != "search" {
        return Err("--limit only applies to search".to_owned());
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
    let mut operand = || {
        positional
            .next()
            .ok_or_else(|| format!("{command} needs an argument"))
    };
    let query = match command.as_str() {
        "search" => Query::Search {
            query: operand()?,
            limit: limit.unwrap_or(DEFAULT_SEARCH_LIMIT),
        },
        "read" => Query::Read { path: operand()? },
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
        let command = parse_words(&["--json", "search", "--limit", "3", "--vault", "v", "a b"]);
        assert_eq!(
            command,
            Ok(Command::Query {
                vault: PathBuf::from("v"),
                json: true,
                query: Query::Search {
                    query: "a b".to_owned(),
                    limit: 3,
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
            &["write", "a.md", "--vault", "v"],
            &["tags", "--force", "--vault", "v"],
        ] {
            assert!(parse_words(words).is_err(), "{words:?}");
        }
    }
}
