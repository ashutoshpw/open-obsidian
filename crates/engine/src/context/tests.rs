use super::*;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

struct TempVault(PathBuf);

impl TempVault {
    fn new(files: &[(&str, &str)]) -> Self {
        let path = std::env::temp_dir().join(format!(
            "openobsidian-context-{}-{}",
            std::process::id(),
            NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir_all(&path).unwrap();
        for (relative, contents) in files {
            let file = path.join(relative);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, contents).unwrap();
        }
        Self(path)
    }

    fn context(&self, folder: &str, budget: usize) -> Result<SessionContext, VaultReaderError> {
        VaultReader::open(&self.0)
            .unwrap()
            .context(&ContextOptions {
                folder: folder.to_owned(),
                budget,
            })
    }
}

impl Drop for TempVault {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn texts(context: &SessionContext) -> Vec<&str> {
    context.sections.iter().map(|s| s.text.as_str()).collect()
}

#[test]
fn sections_come_from_the_folder_without_frontmatter_or_completed_tasks() {
    let vault = TempVault::new(&[
        (
            "team/memory/rules.md",
            "---\r\ntitle: Rules\r\n---\r\n\r\nBe brief.\r\n",
        ),
        (
            "team/memory/threads.md",
            "- [ ] ship\n- [x] plan\n  detail of plan\n\n  more\n1. [X] draft\n- [ ] test\n```\n- [x] example\n```\n",
        ),
        ("team/memory/handoff.md", "Stopped at the parser.\n"),
    ]);
    let context = vault.context("./team/memory/", 1000).unwrap();
    assert_eq!(
        texts(&context),
        [
            "Be brief.",
            "- [ ] ship\n- [ ] test\n```\n- [x] example\n```",
            "Stopped at the parser.",
        ]
    );
    assert_eq!(context.sections[0].path, "team/memory/rules.md");
    assert!(context.sections[0].revision_sha256.is_some());
    assert!(context.sections.iter().all(|s| !s.clipped));
    assert!(context.warnings.is_empty());
}

#[test]
fn missing_notes_and_folders_give_empty_sections_without_warnings() {
    let vault = TempVault::new(&[("agent/rules.md", "Rule.\n")]);
    for (folder, expected) in [("agent", "Rule."), ("nowhere", ""), ("", "")] {
        let context = vault.context(folder, 100).unwrap();
        assert_eq!(texts(&context), [expected, "", ""], "{folder}");
        assert!(context.warnings.is_empty(), "{folder}");
    }
}

#[test]
fn hidden_and_unreadable_notes_are_not_shown() {
    let vault = TempVault::new(&[
        ("agent/rules.md", "---\nvisibility: private\n---\nsecret\n"),
        ("agent/threads.md", "---\nstatus: |\n  x\n---\nsecret\n"),
    ]);
    fs::write(vault.0.join("agent/handoff.md"), [0xff, 0xfe]).unwrap();
    let context = vault.context("agent", 100).unwrap();
    assert_eq!(texts(&context), ["", "", ""]);
    // The private note looks like a missing one; the others say why they are not shown.
    assert_eq!(context.warnings.len(), 2, "{:?}", context.warnings);
    assert!(context.sections[0].unavailable.is_none());
    assert!(context.sections[0].revision_sha256.is_none());
    assert!(
        context.sections[1..]
            .iter()
            .all(|s| s.unavailable.is_some())
    );
}

#[test]
fn folders_outside_the_vault_or_hidden_from_clients_are_refused() {
    let vault = TempVault::new(&[(".trash/rules.md", "old\n")]);
    for folder in ["..", "a/../..", "/etc", ".trash", "sub/.git"] {
        assert!(
            matches!(vault.context(folder, 10), Err(VaultReaderError::Refused(_))),
            "{folder}"
        );
    }
}

#[test]
fn a_budget_is_shared_and_never_exceeded() {
    let long = "ünïcode line\n".repeat(50);
    let vault = TempVault::new(&[
        ("agent/rules.md", &long),
        ("agent/threads.md", "short\n"),
        ("agent/handoff.md", &long),
    ]);
    for budget in 0..200 {
        let context = vault.context("agent", budget).unwrap();
        let used: usize = texts(&context).iter().map(|t| t.chars().count()).sum();
        assert!(used <= budget, "{budget}: {used}");
    }
    let context = vault.context("agent", 105).unwrap();
    assert_eq!(context.sections[1].text, "short");
    assert!(!context.sections[1].clipped);
    for section in [&context.sections[0], &context.sections[2]] {
        assert!(section.clipped, "{section:?}");
        assert!(section.text.ends_with("ünïcode line"), "{section:?}");
    }
}

#[test]
fn a_long_paragraph_is_cut_at_a_word_instead_of_collapsing_to_its_heading() {
    let paragraph = format!("# Handoff\n\n{}", "word ".repeat(100));
    let vault = TempVault::new(&[("agent/handoff.md", &paragraph)]);
    let context = vault.context("agent", 63).unwrap();
    let section = &context.sections[2];
    assert_eq!(
        section.text,
        format!("# Handoff\n\n{}", ["word"; 10].join(" "))
    );
    assert!(section.clipped);
}
