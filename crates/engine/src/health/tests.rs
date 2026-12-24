use super::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

struct TempTree(PathBuf);

impl TempTree {
    fn new(files: &[(&str, &str)]) -> Self {
        let path = std::env::temp_dir().join(format!(
            "openobsidian-health-{}-{}",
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

    fn age(&self, relative: &str, days: u64) {
        let modified = SystemTime::now() - Duration::from_secs(days * SECONDS_PER_DAY + 60);
        fs::File::options()
            .write(true)
            .open(self.0.join(relative))
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }

    fn doctor(&self) -> HealthReport {
        VaultReader::open(&self.0)
            .unwrap()
            .doctor(DEFAULT_STALE_DAYS)
            .unwrap()
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn issue(path: &str, line: usize, target: &str) -> LinkIssue {
    LinkIssue {
        path: path.to_owned(),
        line,
        target: target.to_owned(),
    }
}

#[test]
fn links_orphans_and_duplicates_are_listed() {
    let temp = TempTree::new(&[
        (
            "home.md",
            "[[gone]]\n[[twin]] ![[image.png]]\nhttps://example.com [x](https://example.com)\n",
        ),
        ("one/twin.md", "same\n"),
        ("two/twin.md", "same\n"),
        ("image.png", "png"),
        ("alone.md", "[[#Here]]\n# Here\n"),
        ("empty-a.md", ""),
        ("empty-b.md", ""),
        (".trash/copy.md", "same\n"),
    ]);
    let report = temp.doctor();
    assert_eq!(report.unresolved_links, [issue("home.md", 1, "gone")]);
    assert_eq!(report.ambiguous_links, [issue("home.md", 2, "twin")]);
    assert_eq!(
        report.orphans,
        [
            "alone.md",
            "empty-a.md",
            "empty-b.md",
            "one/twin.md",
            "two/twin.md"
        ]
    );
    assert_eq!(report.duplicates, [["one/twin.md", "two/twin.md"]]);
    assert!(report.skipped.is_empty() && report.stale_tasks.is_empty());
}

#[test]
fn only_open_tasks_in_old_notes_are_stale() {
    let text = "---\nx: |\n  - [ ] yaml\n---\n- [ ] old one\r\n  - [x] done\r\n- [ ](url)\n\
                ```\n- [ ] example\n```\n1. [ ] numbered\n";
    let temp = TempTree::new(&[("old.md", text), ("new.md", "- [ ] fresh\n")]);
    temp.age("old.md", 40);
    temp.age("new.md", 29);
    let found: Vec<(String, usize, String, u64)> = temp
        .doctor()
        .stale_tasks
        .into_iter()
        .map(|task| (task.path, task.line, task.text, task.age_days))
        .collect();
    assert_eq!(
        found,
        [
            ("old.md".to_owned(), 5, "- [ ] old one".to_owned(), 40),
            ("old.md".to_owned(), 11, "1. [ ] numbered".to_owned(), 40),
        ]
    );
}

#[test]
fn files_that_cannot_be_checked_are_named_and_nothing_is_written() {
    let temp = TempTree::new(&[("a.md", "[[b]]\n")]);
    fs::write(temp.0.join("big.bin"), vec![0; MAX_READER_FILE_BYTES + 1]).unwrap();
    fs::write(temp.0.join("bad.md"), [0xff, 0xfe]).unwrap();
    assert_eq!(temp.doctor().skipped, ["bad.md", "big.bin"]);
    let mut names: Vec<String> = fs::read_dir(&temp.0)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["a.md", "bad.md", "big.bin"]);
}

#[test]
fn links_to_private_notes_are_not_unresolved_however_they_are_spelled() {
    let private = "---\nvisibility: private\n---\n";
    let links = "[[Payroll]] [[payroll.MD]] [[UP.md]] [[up.MD]] [[sub/../Secret Plan]] \
                 [[sub//Deep Note]] [c](./sub/./Deep%20Note.md) [[Secret Plan ]] \
                 [d](Secret%20Plan.md?x) [[gone]]\n";
    let temp = TempTree::new(&[
        ("pub.md", links),
        ("Payroll.MD", private),
        ("UP.MD", private),
        ("Secret Plan.md", private),
        ("sub/Deep Note.md", private),
    ]);
    assert_eq!(temp.doctor().unresolved_links, [issue("pub.md", 1, "gone")]);
}
