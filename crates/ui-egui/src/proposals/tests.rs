use super::*;
use crate::OpenObsidianApp;
use egui_kittest::{Harness, kittest::Queryable as _};
use openobsidian_engine::{EditRequest, ProposalRequest, VaultReader};
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "openobsidian-review-{}-{}",
            std::process::id(),
            NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir_all(path.join("vault")).unwrap();
        fs::create_dir_all(path.join("data")).unwrap();
        fs::write(path.join("vault/a.md"), "keep\nold\n").unwrap();
        Self(path)
    }

    fn text(&self) -> String {
        fs::read_to_string(self.0.join("vault/a.md")).unwrap()
    }

    /// The app on this vault, with one proposed edit of `a.md`.
    fn app(&self) -> Harness<'static, OpenObsidianApp> {
        let session = VaultSession::open(self.0.join("vault"), self.0.join("data")).unwrap();
        let reader = VaultReader::open(self.0.join("vault")).unwrap();
        session
            .proposal_queue()
            .propose(
                &reader,
                ProposalRequest::Edit {
                    title: "Update a".to_owned(),
                    changes: vec![EditRequest {
                        path: "a.md".to_owned(),
                        revision: Some(reader.read("a.md").unwrap().revision_sha256),
                        content: "keep\nnew\n".to_owned(),
                    }],
                },
            )
            .unwrap();
        let app = OpenObsidianApp {
            session: Some(Arc::new(session)),
            ..OpenObsidianApp::default()
        };
        let mut harness = Harness::builder()
            .with_size([1000.0, 800.0])
            .build_ui_state(|ui, app: &mut OpenObsidianApp| app.show_ui(ui), app);
        click(&mut harness, "Proposed changes");
        click(&mut harness, "Review a.md");
        harness
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn click(harness: &mut Harness<'_, OpenObsidianApp>, label: &str) {
    // The window button and the window title share a label.
    harness
        .query_all_by_label(label)
        .next()
        .unwrap_or_else(|| panic!("no {label}"))
        .click();
    harness.run();
}

#[test]
fn the_diff_is_shown_and_accept_and_undo_write_the_file() {
    let temp = Temp::new();
    let mut harness = temp.app();
    for line in ["  keep", "- old", "+ new"] {
        harness.get_by_label(line);
    }
    assert_eq!(temp.text(), "keep\nold\n");

    click(&mut harness, "Accept");
    assert_eq!(temp.text(), "keep\nnew\n");
    harness.get_by_label("Change applied.");
    click(&mut harness, "Undo");
    assert_eq!(temp.text(), "keep\nold\n");
    harness.get_by_label("Change undone.");
}

#[test]
fn reject_leaves_the_file_and_removes_the_buttons() {
    let temp = Temp::new();
    let mut harness = temp.app();
    click(&mut harness, "Reject");
    assert_eq!(temp.text(), "keep\nold\n");
    assert!(harness.query_by_label("Accept").is_none());
}

#[test]
fn a_file_changed_after_review_is_refused() {
    let temp = Temp::new();
    let mut harness = temp.app();
    fs::write(temp.0.join("vault/a.md"), "mine\n").unwrap();
    click(&mut harness, "Accept");
    assert_eq!(temp.text(), "mine\n");
    harness.get_by_label("a.md changed since it was last read; nothing was written");
    harness.get_by_label("The file changed since this was proposed, so it cannot be applied.");
}

#[test]
fn hidden_characters_are_spelled_out() {
    assert_eq!(visible("a\u{202e}b\rc\td"), "a\\u{202e}b\\u{d}c\td");
    // The deprecated format characters after the isolates are invisible too.
    assert_eq!(visible("\u{206a}\u{206f}"), "\\u{206a}\\u{206f}");
}
