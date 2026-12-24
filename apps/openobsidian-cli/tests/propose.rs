//! Runs the built command's `propose` against a temporary vault and app-data home.

use openobsidian_engine::{ChangeState, ProposalQueue};
use openobsidian_platform::vault_app_data_directory_under;
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "openobsidian-propose-{}-{}",
            std::process::id(),
            NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir_all(path.join("vault/.obsidian")).unwrap();
        fs::create_dir_all(path.join("home")).unwrap();
        fs::write(path.join("vault/a.md"), "old\n").unwrap();
        // Canonical, so the expected app-data directory matches where the system resolves it.
        Self(fs::canonicalize(path).unwrap())
    }

    /// Runs the command with every variable that locates app data pointed into the temp tree.
    fn run(&self, arguments: &[&str], input: &str) -> Output {
        let home = self.0.join("home");
        let mut child = Command::new(env!("CARGO_BIN_EXE_openobsidian-cli"))
            .args(arguments)
            .arg("--vault")
            .arg(self.0.join("vault"))
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &home)
            .env("APPDATA", &home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    fn vault_files(&self) -> Vec<(PathBuf, Option<Vec<u8>>)> {
        let mut pending = vec![self.0.join("vault")];
        let mut files = Vec::new();
        while let Some(directory) = pending.pop() {
            for entry in fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path.clone());
                }
                let bytes = fs::read(&path).ok();
                files.push((path, bytes));
            }
        }
        files.sort();
        files
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn proposals_are_queued_in_app_data_and_never_written_to_the_vault() {
    let temp = Temp::new();
    let read = temp.run(&["read", "a.md", "--json"], "");
    let read: Value = serde_json::from_slice(&read.stdout).unwrap();
    let before = temp.vault_files();

    let request = json!({"type": "edit", "title": "Update", "changes": [
        {"path": "a.md", "revision": read["revision"], "content": "new\n"},
        {"path": "b.md", "content": "created\n"},
    ]});
    let output = temp.run(&["propose", "--json"], &request.to_string());
    assert!(output.status.success(), "{output:?}");
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    let queue = PathBuf::from(result["queue"].as_str().unwrap());
    assert!(
        queue.starts_with(temp.0.join("home")),
        "{}",
        queue.display()
    );
    // The directory the app computes for the same vault.
    let user_data = queue.ancestors().nth(3).unwrap();
    let app_data = vault_app_data_directory_under(user_data, &temp.0.join("vault")).unwrap();
    let proposals = ProposalQueue::new(app_data).list().unwrap().proposals;
    assert_eq!(proposals.len(), 1);
    assert_eq!(result["proposal"], proposals[0].id.as_str());
    assert_eq!(proposals[0].changes[1].state, ChangeState::Pending);

    for request in [
        json!({"type": "edit", "title": "t", "changes": [
            {"path": ".obsidian/x.md", "content": "y"}]}),
        json!({"type": "edit", "title": "t", "changes": [{"path": "a.md", "content": "y"}]}),
        json!({"type": "task", "path": "a.md", "revision": "0", "line": 1, "evidence": []}),
        json!({"type": "delete", "path": "a.md"}),
    ] {
        let output = temp.run(&["propose"], &request.to_string());
        assert_eq!(output.status.code(), Some(1), "{request}");
    }

    let call = |id: u32, arguments: Value| {
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
               "params": {"name": "propose", "arguments": arguments}})
        .to_string()
    };
    let input = [
        call(
            1,
            json!({"type": "receipt", "title": "Done", "path": "done.md",
                       "content": "Done.", "evidence": ["a.md"]}),
        ),
        call(
            2,
            json!({"type": "receipt", "title": "Done", "path": ".git/done.md",
                       "content": "Done.", "evidence": ["a.md"]}),
        ),
    ]
    .join("\n");
    let output = temp.run(&["mcp"], &input);
    let replies: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(replies[0]["result"]["isError"], false, "{replies:?}");
    assert_eq!(replies[1]["result"]["isError"], true, "{replies:?}");

    assert_eq!(temp.vault_files(), before);
}

#[test]
fn capture_queues_an_untrusted_inbox_note_from_an_argument_or_standard_input() {
    let temp = Temp::new();
    let before = temp.vault_files();
    let mut queued = Vec::new();
    for (arguments, input) in [
        (
            &["capture", "from argument", "--source", "chat", "--json"] as &[&str],
            "",
        ),
        (&["capture", "--folder", "in/box", "--json"], "from stdin\n"),
    ] {
        let output = temp.run(arguments, input);
        assert!(output.status.success(), "{output:?}");
        queued.push(serde_json::from_slice::<Value>(&output.stdout).unwrap());
    }
    let queue = PathBuf::from(queued[0]["queue"].as_str().unwrap());
    let user_data = queue.ancestors().nth(3).unwrap();
    let app_data = vault_app_data_directory_under(user_data, &temp.0.join("vault")).unwrap();
    let queue = ProposalQueue::new(app_data);
    for (result, folder, text) in [
        (&queued[0], "inbox/", "from argument\n"),
        (&queued[1], "in/box/", "from stdin\n"),
    ] {
        let proposal = queue.load(result["proposal"].as_str().unwrap()).unwrap();
        let change = &proposal.changes[0];
        assert!(change.path.starts_with(folder), "{}", change.path);
        assert!(change.content.contains("\ntrust: untrusted\n"));
        assert!(change.content.ends_with(text), "{}", change.content);
    }

    assert_eq!(temp.run(&["capture"], "  \n").status.code(), Some(1));
    assert_eq!(temp.vault_files(), before);
}

#[test]
fn private_notes_can_be_neither_changed_nor_cited() {
    let temp = Temp::new();
    let secret = "---\nvisibility: private\n---\n- [ ] zzsecret\n";
    fs::write(temp.0.join("vault/private.md"), secret).unwrap();
    // The note's true revision, so that only its privacy can refuse these.
    let revision = "cac2be28bbe5167b1e7141dbb4168281554e8c711ba58a9f190a758b6b7c76c6";
    let before = temp.vault_files();

    for request in [
        json!({"type": "edit", "title": "t", "changes": [
            {"path": "private.md", "revision": revision, "content": "new\n"}]}),
        json!({"type": "edit", "title": "t", "changes": [
            {"path": "private.md", "content": "new\n"}]}),
        json!({"type": "task", "path": "private.md", "revision": revision, "line": 4,
               "evidence": ["a.md"]}),
        json!({"type": "receipt", "title": "t", "path": "done.md", "content": "c",
               "evidence": ["private.md"]}),
        json!({"type": "receipt", "title": "t", "path": "private.md", "content": "c",
               "evidence": ["a.md"]}),
    ] {
        let output = temp.run(&["propose"], &request.to_string());
        assert_eq!(output.status.code(), Some(1), "{request}");
        assert!(output.stdout.is_empty(), "{request}");
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(!error.contains("zzsecret"), "{error}");

        let message = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "propose", "arguments": request}});
        let output = temp.run(&["mcp"], &format!("{message}\n"));
        let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        assert!(!reply.to_string().contains("zzsecret"), "{reply}");
    }
    assert_eq!(temp.vault_files(), before);
}
