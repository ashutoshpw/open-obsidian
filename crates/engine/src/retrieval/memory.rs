//! Memory metadata read from frontmatter, and which notes it hides.

use super::SearchOptions;
use crate::reader::ReaderNote;
use openobsidian_doc::{MarkdownPropertySource, MarkdownSource, SourceSpan, YamlValue};
use std::collections::{HashMap, HashSet, VecDeque};

/// A note with the frontmatter facts retrieval uses.
pub(super) struct Note<'a> {
    pub source: &'a ReaderNote,
    /// Zero-based index of the first line after the frontmatter.
    pub body_line: usize,
    /// `title`, `aliases` and `tags` values.
    pub labels: Vec<String>,
    /// The `trust` property says `untrusted`.
    pub untrusted: bool,
    /// `status` retired or archived, or a `status` that cannot be read.
    retired: bool,
    /// `visibility` private, or a `visibility` that cannot be read.
    private: bool,
    projects: Vec<String>,
    supersedes: Vec<String>,
}

/// Returns the notes a search may return, and a warning for every `supersedes` cycle.
pub(super) fn visible_notes<'a>(
    sources: &'a [ReaderNote],
    options: &SearchOptions,
) -> (Vec<Note<'a>>, Vec<String>) {
    let notes: Vec<Note<'a>> = sources.iter().map(parse).collect();
    // Every note counts here: a replacement that is itself hidden still replaces.
    let supersedes = Supersedes::resolve(&notes);
    let project = options.project.as_deref().map(str::to_lowercase);
    let visible: Vec<Note<'a>> = notes
        .into_iter()
        .filter(|note| {
            !note.retired
                && !note.private
                && !supersedes.hidden.contains(&note.source.path)
                && !is_excluded(&note.source.path, &options.exclude)
                && project
                    .as_ref()
                    .is_none_or(|wanted| note.projects.is_empty() || note.projects.contains(wanted))
        })
        .collect();
    let warnings = supersedes.warnings(&visible);
    (visible, warnings)
}

/// The note body without its frontmatter, or `None` when its metadata hides the note.
pub(crate) fn unhidden_body(source: &ReaderNote) -> Option<&str> {
    let note = parse(source);
    if note.retired || note.private {
        return None;
    }
    let content = source
        .content
        .strip_prefix('\u{feff}')
        .unwrap_or(&source.content);
    Some(match note.body_line.checked_sub(1) {
        Some(skip) => content
            .match_indices('\n')
            .nth(skip)
            .map_or("", |(end, _)| &content[end + 1..]),
        None => content,
    })
}

/// True when a note's `visibility` keeps it from every agent: it says `private` or cannot be
/// read. `bytes` may be only the start of a larger note; frontmatter that does not end within
/// them cannot be read either.
pub(crate) fn is_private(bytes: &[u8], truncated: bool) -> bool {
    let note = ReaderNote {
        path: String::new(),
        revision_sha256: String::new(),
        content: String::from_utf8_lossy(bytes).into_owned(),
    };
    let unfinished = truncated
        && note
            .content
            .trim_start_matches('\u{feff}')
            .starts_with("---")
        && MarkdownSource::parse(note.content.as_bytes().to_vec())
            .map_or(true, |markdown| markdown.frontmatter_bounds().is_none());
    unfinished || parse(&note).private
}

/// True when `path` is one of the excluded files or lies in one of the excluded folders.
pub(crate) fn is_excluded(path: &str, exclude: &[String]) -> bool {
    let path = path.to_lowercase();
    exclude.iter().any(|entry| {
        let entry = entry.replace('\\', "/").to_lowercase();
        let entry = entry.strip_prefix("./").unwrap_or(&entry).trim_matches('/');
        !entry.is_empty()
            && path
                .strip_prefix(entry)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

/// True for a block opened by `---` that is not recognised as frontmatter (spaces after the
/// opener, or never closed) and still has a `visibility` line. Hiding it is the safe reading.
fn has_malformed_visibility(content: &str) -> bool {
    let mut lines = content.trim_start_matches('\u{feff}').lines();
    lines.next().is_some_and(|line| line.trim_end() == "---")
        && lines.any(|line| {
            line.split_once(':')
                .is_some_and(|(key, _)| key.trim().eq_ignore_ascii_case("visibility"))
        })
}

fn parse(source: &ReaderNote) -> Note<'_> {
    let mut note = Note {
        source,
        body_line: 0,
        labels: Vec::new(),
        untrusted: false,
        retired: false,
        private: false,
        projects: Vec::new(),
        supersedes: Vec::new(),
    };
    let Ok(markdown) = MarkdownSource::parse(source.content.as_bytes().to_vec()) else {
        return note;
    };
    let Some(bounds) = markdown.frontmatter_bounds() else {
        note.private = has_malformed_visibility(&source.content);
        return note;
    };
    let before_body = markdown
        .as_bytes()
        .get(..bounds.closing_delimiter.end)
        .unwrap_or_default();
    note.body_line = before_body.iter().filter(|byte| **byte == b'\n').count() + 1;

    let front = source
        .content
        .get(bounds.content.start..bounds.content.end)
        .unwrap_or_default();
    // A key written in a form the parser does not read (flow, explicit `?`, anchored, tagged,
    // merged or indented) may name anything the frontmatter mentions.
    let properties = markdown.frontmatter_properties();
    if has_unread_key(source.content.as_bytes(), bounds.content, &properties) {
        let lowercase = front.to_lowercase();
        // An escape can spell a word that the text does not show.
        let mentions = |word: &str| lowercase.contains(word) || lowercase.contains('\\');
        note.private = mentions("visibility");
        note.retired = mentions("status");
    }
    // The source spans still show a value the YAML projection cannot, so a marker in an
    // unsupported form hides the note rather than exposing it.
    for property in &properties {
        if hides_by_source(&source.content, bounds.content.end, property) {
            hide(&mut note, &property.key);
        }
    }
    // Read from the source too, so the label stays when the YAML cannot be projected.
    note.untrusted = properties.iter().any(|property| {
        property.key.eq_ignore_ascii_case("trust")
            && source
                .content
                .get(property.value_span.start..property.value_span.end)
                .is_some_and(|value| value.to_lowercase().contains("untrusted"))
    });
    for entry in markdown.parse_frontmatter_yaml().entries {
        let mut values = Vec::new();
        strings(&entry.value, &mut values);
        let has = |wanted: &[&str]| {
            values
                .iter()
                .any(|value| wanted.contains(&value.trim().to_lowercase().as_str()))
        };
        let key = entry.key.to_lowercase();
        if restricts(&key) && !is_readable(&entry.value) {
            hide(&mut note, &key);
        }
        match key.as_str() {
            "status" => note.retired |= has(&["retired", "archived"]),
            "visibility" => note.private |= has(&["private"]),
            "project" => note
                .projects
                .extend(values.iter().map(|value| value.trim().to_lowercase())),
            "supersedes" => note.supersedes.extend(values),
            "trust" => note.untrusted |= has(&["untrusted"]),
            "title" | "aliases" | "tags" => note.labels.extend(values),
            _ => {}
        }
    }
    note
}

/// True when an unindented frontmatter line is not a plain `key:` entry or a list item under one,
/// or the whole mapping is indented.
fn has_unread_key(bytes: &[u8], front: SourceSpan, properties: &[MarkdownPropertySource]) -> bool {
    let mut start = front.start;
    let mut first = true;
    for line in bytes
        .get(front.start..front.end)
        .unwrap_or_default()
        .split(|byte| matches!(byte, b'\n' | b'\r'))
    {
        let span = start..start + line.len();
        start = span.end + 1;
        let trimmed = line.trim_ascii_start();
        if trimmed.is_empty() || trimmed.starts_with(b"#") {
            continue;
        }
        let was_first = std::mem::take(&mut first);
        if line.starts_with(b" ") || line.starts_with(b"\t") {
            if was_first {
                return true;
            }
            continue;
        }
        if !was_first && (line == b"-" || line.starts_with(b"- ")) {
            continue;
        }
        let plain = properties.iter().any(|property| {
            span.contains(&property.key_span.start)
                && bytes
                    .get(property.key_span.start..property.key_span.end)
                    .is_some_and(|key| {
                        !key.first()
                            .is_some_and(|first| b"?:&!*{}[]<>|%@`,".contains(first))
                            && !key.contains(&b'\\')
                    })
        });
        if !plain {
            return true;
        }
    }
    false
}

/// Records that the value of a restricting key hides the note.
fn hide(note: &mut Note<'_>, key: &str) {
    if key.eq_ignore_ascii_case("visibility") {
        note.private = true;
    } else {
        note.retired = true;
    }
}

/// Keys whose value can hide a note.
fn restricts(key: &str) -> bool {
    key.eq_ignore_ascii_case("visibility") || key.eq_ignore_ascii_case("status")
}

/// True when the source text of a property is enough to hide the note: it mentions `private`,
/// or the value goes on over indented lines that change what it means.
fn hides_by_source(content: &str, front_end: usize, property: &MarkdownPropertySource) -> bool {
    if !restricts(&property.key) {
        return false;
    }
    let Some(value) = content.get(property.value_span.start..property.value_span.end) else {
        return true;
    };
    let continued = !value.is_empty()
        && content
            .get(property.value_span.end..front_end)
            .unwrap_or_default()
            .lines()
            .skip(1)
            .find(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
            .is_some_and(|line| line.starts_with([' ', '\t']));
    continued
        || (property.key.eq_ignore_ascii_case("visibility")
            && value.to_lowercase().contains("private"))
}

/// True for a plain or quoted scalar, or a list of them. Block scalars, aliases, anchors, tags,
/// mappings, open quotes and unknown escapes are not: what they say cannot be known.
fn is_readable(value: &YamlValue) -> bool {
    match value {
        YamlValue::Null | YamlValue::Boolean(_) | YamlValue::Number(_) => true,
        YamlValue::String(text) => !text.starts_with(['"', '\'']) && !text.contains('\\'),
        YamlValue::Sequence(items) => items.iter().all(is_readable),
        YamlValue::Mapping(_) | YamlValue::Unsupported(_) => false,
    }
}

/// Collects the text of a value, flattening lists (`[[Note]]` unquoted is a nested list).
fn strings(value: &YamlValue, output: &mut Vec<String>) {
    match value {
        YamlValue::String(text) | YamlValue::Number(text) | YamlValue::Unsupported(text) => {
            output.push(text.clone());
        }
        YamlValue::Sequence(items) => items.iter().for_each(|item| strings(item, output)),
        YamlValue::Null | YamlValue::Boolean(_) | YamlValue::Mapping(_) => {}
    }
}

/// Which notes `supersedes` properties replace.
struct Supersedes {
    hidden: HashSet<String>,
    /// Notes that replace each other, directly or through others. None of them hides another.
    cycles: Vec<Vec<String>>,
}

impl Supersedes {
    fn resolve(notes: &[Note<'_>]) -> Self {
        let paths: Vec<(&str, String)> = notes
            .iter()
            .map(|note| {
                let path = note.source.path.as_str();
                (path, path.to_lowercase())
            })
            .collect();
        let mut edges: HashMap<&str, Vec<&str>> = HashMap::new();
        for note in notes {
            let own = note.source.path.as_str();
            for value in &note.supersedes {
                if let Some(path) = find_target(&paths, own, value)
                    && path != own
                {
                    edges.entry(own).or_default().push(path);
                }
            }
        }

        let mut hidden = HashSet::new();
        let mut cycles: Vec<Vec<String>> = Vec::new();
        for note in notes {
            let own = note.source.path.as_str();
            for target in edges.get(own).into_iter().flatten() {
                let back = reachable(&edges, target);
                if !back.contains(own) {
                    hidden.insert((*target).to_owned());
                    continue;
                }
                if cycles.iter().any(|cycle| cycle.iter().any(|p| p == own)) {
                    continue;
                }
                let mut members: Vec<String> = back
                    .into_iter()
                    .filter(|path| reachable(&edges, path).contains(own))
                    .map(str::to_owned)
                    .collect();
                members.sort();
                cycles.push(members);
            }
        }
        cycles.sort();
        Self { hidden, cycles }
    }

    /// Names only notes the search may return, so a warning discloses nothing hidden.
    fn warnings(&self, visible: &[Note<'_>]) -> Vec<String> {
        let visible: HashSet<&str> = visible.iter().map(|n| n.source.path.as_str()).collect();
        self.cycles
            .iter()
            .filter_map(|cycle| {
                let named: Vec<&str> = cycle
                    .iter()
                    .map(String::as_str)
                    .filter(|path| visible.contains(path))
                    .collect();
                (!named.is_empty()).then(|| {
                    format!(
                        "supersedes cycle, so these notes do not hide each other: {}",
                        named.join(", ")
                    )
                })
            })
            .collect()
    }
}

/// Every note reached from `start` by following `supersedes`, including `start`.
fn reachable<'a>(edges: &HashMap<&'a str, Vec<&'a str>>, start: &'a str) -> HashSet<&'a str> {
    let mut seen = HashSet::from([start]);
    let mut queue = VecDeque::from([start]);
    while let Some(path) = queue.pop_front() {
        for next in edges.get(path).into_iter().flatten() {
            if seen.insert(next) {
                queue.push_back(next);
            }
        }
    }
    seen
}

/// The note a `supersedes` value names. A value is a path or a note name, optionally written as
/// a wiki or Markdown link, and is compared without regard to case. A name shared by several
/// notes only counts for the one in the same folder.
fn find_target<'a>(paths: &[(&'a str, String)], own: &str, value: &str) -> Option<&'a str> {
    let target = link_target(value)?;
    let folder = own.rsplit_once('/').map_or("", |(folder, _)| folder);
    let relative = target.starts_with("./") || target.starts_with("../");
    let sibling = join(folder, &target)?;
    let from_root = join("", target.trim_start_matches("./"));

    // The spelling that matches exactly wins over one that only differs in case.
    let named = |wanted: &str| {
        let lowercase = wanted.to_lowercase();
        let mut close = paths.iter().filter(|(_, path)| *path == lowercase);
        paths
            .iter()
            .find(|(path, _)| *path == wanted)
            .or_else(|| close.next().filter(|_| close.next().is_none()))
            .map(|(path, _)| *path)
    };
    if relative {
        return named(&sibling).or_else(|| named(&from_root?));
    }
    let from_root = from_root?;
    named(&from_root).or_else(|| named(&sibling)).or_else(|| {
        let suffix = format!("/{}", from_root.to_lowercase());
        let mut ending = paths.iter().filter(|(_, path)| path.ends_with(&suffix));
        ending
            .next()
            .filter(|_| ending.next().is_none())
            .map(|(path, _)| *path)
    })
}

/// The path text of a `supersedes` value, with its `.md` extension.
fn link_target(value: &str) -> Option<String> {
    let value = value.trim();
    let markdown = value
        .strip_suffix(')')
        .filter(|_| value.starts_with('['))
        .and_then(|link| link.split_once("]("));
    let target = match markdown {
        Some((_, destination)) => {
            let destination = destination.trim();
            let destination = match destination.strip_prefix('<') {
                Some(angled) => angled.split('>').next().unwrap_or_default(),
                None => destination.split([' ', '\t']).next().unwrap_or_default(),
            };
            percent_decode(destination.split('#').next().unwrap_or_default())
        }
        None => {
            let link = value.trim_start_matches('[').trim_end_matches(']');
            link.split(['|', '#']).next().unwrap_or_default().to_owned()
        }
    };
    let target = target.trim().replace('\\', "/");
    if target.is_empty() {
        return None;
    }
    Some(if target.to_lowercase().ends_with(".md") {
        target
    } else {
        format!("{target}.md")
    })
}

/// Decodes `%XX` escapes; text that is not UTF-8 afterwards is kept as written.
fn percent_decode(text: &str) -> String {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((&first, tail)) = rest.split_first() {
        let escaped = tail
            .get(..2)
            .filter(|hex| first == b'%' && hex.iter().all(u8::is_ascii_hexdigit))
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match escaped {
            Some(byte) => {
                bytes.push(byte);
                rest = &tail[2..];
            }
            None => {
                bytes.push(first);
                rest = tail;
            }
        }
    }
    String::from_utf8(bytes).unwrap_or_else(|_| text.to_owned())
}

/// Joins a relative path to a folder, resolving `.` and `..`; `None` when it leaves the vault.
fn join(folder: &str, path: &str) -> Option<String> {
    let mut parts: Vec<&str> = folder.split('/').filter(|part| !part.is_empty()).collect();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}
