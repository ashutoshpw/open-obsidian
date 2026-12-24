use super::*;

fn note(path: &str, content: &str) -> ReaderNote {
    ReaderNote {
        path: path.to_owned(),
        revision_sha256: format!("rev-{path}"),
        content: content.to_owned(),
    }
}

fn options() -> SearchOptions {
    SearchOptions {
        limit: 20,
        ..SearchOptions::default()
    }
}

fn found(notes: &[ReaderNote], options: &SearchOptions) -> Vec<String> {
    let mut paths: Vec<String> = search_passages(notes, "rollout", options)
        .into_iter()
        .map(|passage| passage.path)
        .collect();
    paths.sort();
    paths
}

#[test]
fn passages_follow_headings_and_cite_lines() {
    let notes = [note(
        "plan.md",
        "---\ntitle: T\n---\nintro rollout\n\n# Release\n\n## Steps\nrollout the build\n\n```\n# rollout not a heading\n```\n\n## Other\nnothing\n",
    )];
    let passages = search_passages(&notes, "rollout", &options());
    let mut cited: Vec<_> = passages
        .iter()
        .map(|p| (p.heading.as_deref(), p.line_start, p.line_end))
        .collect();
    cited.sort();
    assert_eq!(cited, [(None, 4, 4), (Some("Steps"), 8, 13)]);
    assert!(passages.iter().all(|p| p.revision_sha256 == "rev-plan.md"));
    // The bare parent heading still leads to its subsections.
    let under_release = search_passages(&notes, "release", &options());
    assert_eq!(under_release.len(), 2);
}

#[test]
fn line_numbers_hold_with_a_byte_order_mark_and_windows_line_ends() {
    let notes = [note(
        "a.md",
        "\u{feff}---\r\nvisibility: public\r\n---\r\n# H\r\nrollout\r\n",
    )];
    let passages = search_passages(&notes, "rollout", &options());
    assert_eq!(passages[0].text, "# H\nrollout");
    assert_eq!((passages[0].line_start, passages[0].line_end), (4, 5));
}

#[test]
fn rarer_words_and_titles_rank_higher_and_stop_words_do_not_match() {
    let notes = [
        note("a.md", "the build and the build and the build\n"),
        note("b.md", "the build uses a zeppelin\n"),
        note("zeppelin.md", "airship notes\n"),
    ];
    let paths = |query| -> Vec<String> {
        search_passages(&notes, query, &options())
            .into_iter()
            .map(|passage| passage.path)
            .collect()
    };
    assert_eq!(paths("zeppelin build")[0], "b.md");
    assert_eq!(paths("zeppelin")[0], "zeppelin.md");
    assert!(paths("the and of").is_empty());
    assert!(paths("").is_empty());
}

#[test]
fn unicode_words_and_unspaced_scripts_match() {
    let notes = [
        note("de.md", "Die Übersicht der Änderungen\n"),
        note("hi.md", "परियोजना की योजना\n"),
        note("ja.md", "来週の会議の議事録\n"),
    ];
    for (query, path) in [
        ("ÜBERSICHT", "de.md"),
        ("योजना", "hi.md"),
        ("会議", "ja.md"),
    ] {
        let passages = search_passages(&notes, query, &options());
        assert_eq!(passages.len(), 1, "{query}");
        assert_eq!(passages[0].path, path);
    }
}

#[test]
fn retired_and_archived_notes_are_left_out() {
    let notes = [
        note("live.md", "---\nstatus: active\n---\nrollout\n"),
        note("retired.md", "---\nstatus: Retired\n---\nrollout\n"),
        note("archived.md", "---\nStatus: \"archived\"\n---\nrollout\n"),
    ];
    assert_eq!(found(&notes, &options()), ["live.md"]);
}

#[test]
fn private_notes_are_left_out_however_the_value_is_written() {
    let notes = [
        note("open.md", "---\nvisibility: public\n---\nrollout\n"),
        note("a.md", "---\nvisibility: private\n---\nrollout\n"),
        note("b.md", "---\nVisibility: 'Private' # note\n---\nrollout\n"),
        note("c.md", "---\nvisibility:\n  - private\n---\nrollout\n"),
        note("d.md", "---\nvisibility: !tag private\n---\nrollout\n"),
    ];
    assert_eq!(found(&notes, &options()), ["open.md"]);
}

#[test]
fn superseded_notes_are_left_out() {
    let notes = [
        note("old/Plan.md", "rollout\n"),
        note("old/Spec.md", "rollout\n"),
        note("Idea.md", "rollout\n"),
        note("Draft.md", "rollout\n"),
        note("x/Twin.md", "rollout\n"),
        note("y/Twin.md", "rollout\n"),
        note(
            "new.md",
            "---\nsupersedes:\n  - \"[[old/Plan|the plan]]\"\n  - Spec\n---\nrollout\n",
        ),
        note("newer.md", "---\nsupersedes: [[Idea]]\n---\nrollout\n"),
        // A hidden replacement still replaces.
        note(
            "hidden.md",
            "---\nstatus: archived\nsupersedes: Draft.md\n---\n",
        ),
        // An ambiguous name and a note naming itself hide nothing.
        note("self.md", "---\nsupersedes: [Twin, self]\n---\nrollout\n"),
    ];
    assert_eq!(
        found(&notes, &options()),
        ["new.md", "newer.md", "self.md", "x/Twin.md", "y/Twin.md"]
    );
}

#[test]
fn a_project_filter_keeps_that_project_and_shared_notes() {
    let notes = [
        note("alpha.md", "---\nproject: Alpha\n---\nrollout\n"),
        note("beta.md", "---\nproject: beta\n---\nrollout\n"),
        note("both.md", "---\nproject: [alpha, beta]\n---\nrollout\n"),
        note("shared.md", "rollout\n"),
    ];
    let filtered = SearchOptions {
        project: Some("alpha".to_owned()),
        ..options()
    };
    assert_eq!(
        found(&notes, &filtered),
        ["alpha.md", "both.md", "shared.md"]
    );
    assert_eq!(found(&notes, &options()).len(), 4);
}

#[test]
fn excluded_files_and_folders_are_left_out() {
    let notes = [
        note("Journal/day.md", "rollout\n"),
        note("journal-plan.md", "rollout\n"),
        note("secret.md", "rollout\n"),
    ];
    let filtered = SearchOptions {
        exclude: vec![
            "./journal/".to_owned(),
            "Secret.md".to_owned(),
            String::new(),
        ],
        ..options()
    };
    assert_eq!(found(&notes, &filtered), ["journal-plan.md"]);
}

#[test]
fn a_budget_is_never_exceeded() {
    let notes = [
        note("a.md", "# A\nrollout ünïcode line\nsecond rollout line\n"),
        note("b.md", "# B\nrollout again\n"),
        note("rollout.md", ""),
    ];
    let full = search_passages(&notes, "rollout", &options());
    let total: usize = full.iter().map(|p| p.text.chars().count()).sum();
    for budget in 0..=total + 1 {
        let limited = SearchOptions {
            budget: Some(budget),
            ..options()
        };
        let passages = search_passages(&notes, "rollout", &limited);
        let used: usize = passages.iter().map(|p| p.text.chars().count()).sum();
        assert!(used <= budget, "{budget}: {used}");
        for passage in &passages {
            let lines = passage.line_end - passage.line_start;
            assert_eq!(lines, passage.text.matches('\n').count());
            let shortened = !full.iter().any(|p| p.text == passage.text);
            assert_eq!(passage.clipped, shortened, "{budget}");
        }
        if budget >= total {
            assert_eq!(passages, full);
        }
    }
}
