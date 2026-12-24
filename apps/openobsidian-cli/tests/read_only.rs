//! Runs the built command against a temporary vault and checks that the vault is untouched.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

struct TempVault(PathBuf);

impl TempVault {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "openobsidian-cli-{}-{}",
            std::process::id(),
            NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed),
        ));
        for (relative, contents) in [
            ("home.md", "# Home\n#project see [[Plan]]\n"),
            ("notes/Plan.md", "plan the rollout\n"),
            (".obsidian/app.json", "{}"),
            (".git/HEAD", "ref: refs/heads/main\n"),
            (".trash/old.md", "rollout\n"),
            // A leftover staging file that write recovery would act on.
            (".openobsidian-create-1.tmp", "partial"),
        ] {
            let file = path.join(relative);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, contents).unwrap();
        }
        Self(path)
    }

    fn run(&self, arguments: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_openobsidian-cli"))
            .args(arguments)
            .arg("--vault")
            .arg(&self.0)
            .output()
            .unwrap()
    }

    fn stdout(&self, arguments: &[&str]) -> String {
        let output = self.run(arguments);
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }
}

impl Drop for TempVault {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn contents(directory: &Path, output: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
    for entry in fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            output.insert(path.clone(), None);
            contents(&path, output);
        } else {
            output.insert(path.clone(), Some(fs::read(&path).unwrap()));
        }
    }
}

#[test]
fn commands_answer_without_changing_the_vault() {
    let vault = TempVault::new();
    let mut before = BTreeMap::new();
    contents(&vault.0, &mut before);

    assert_eq!(vault.stdout(&["search", "rollout"]), "notes/Plan.md\t1\n");
    assert_eq!(
        vault.stdout(&["read", "notes/Plan.md"]),
        "plan the rollout\n"
    );
    assert_eq!(vault.stdout(&["backlinks", "notes/Plan.md"]), "home.md:2\n");
    assert_eq!(vault.stdout(&["tags"]), "project\t1\n");
    assert_eq!(vault.stdout(&["tags", "#project"]), "home.md\n");

    let read: serde_json::Value =
        serde_json::from_str(&vault.stdout(&["read", "home.md", "--json"])).unwrap();
    assert_eq!(read["path"], "home.md");
    assert_eq!(read["revision"].as_str().unwrap().len(), 64);
    let search: serde_json::Value =
        serde_json::from_str(&vault.stdout(&["search", "rollout", "--json"])).unwrap();
    assert_eq!(search["hits"][0]["path"], "notes/Plan.md");

    let mut after = BTreeMap::new();
    contents(&vault.0, &mut after);
    assert_eq!(before, after);
}

#[test]
fn hidden_and_outside_paths_fail() {
    let vault = TempVault::new();
    for arguments in [
        ["read", ".obsidian/app.json"],
        ["read", ".git/HEAD"],
        ["backlinks", ".trash/old.md"],
        ["read", "../outside.md"],
        ["read", "/etc/hostname"],
    ] {
        let output = vault.run(&arguments);
        assert_eq!(output.status.code(), Some(1), "{arguments:?}");
        assert!(output.stdout.is_empty(), "{arguments:?}");
        assert!(!output.stderr.is_empty(), "{arguments:?}");
    }
}

#[test]
fn usage_errors_exit_with_two() {
    let vault = TempVault::new();
    assert_eq!(vault.run(&["delete", "home.md"]).status.code(), Some(2));
}
