//! Line diff for reviewing a proposed change.

/// Largest product of differing line counts compared line by line.
const MAX_DIFF_CELLS: usize = 4_000_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiffLineKind {
    Same,
    Removed,
    Added,
}

/// One line of a diff. `text` keeps its line ending, so a change of line endings shows.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub text: String,
}

/// Every line of both texts, in order. Differences too large to compare line by line are shown
/// as all old lines removed and all new lines added.
pub fn diff_lines(old: &str, new: &str) -> Vec<DiffLine> {
    let old: Vec<&str> = old.split_inclusive('\n').collect();
    let new: Vec<&str> = new.split_inclusive('\n').collect();
    let start = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let end = old[start..]
        .iter()
        .rev()
        .zip(new[start..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (before, after) = (&old[start..old.len() - end], &new[start..new.len() - end]);
    let line = |kind, text: &&str| DiffLine {
        kind,
        text: (*text).to_owned(),
    };
    let mut output: Vec<DiffLine> = old[..start]
        .iter()
        .map(|text| line(DiffLineKind::Same, text))
        .collect();
    let width = after.len() + 1;
    if (before.len() + 1).saturating_mul(width) <= MAX_DIFF_CELLS {
        // common[i * width + j]: longest common subsequence of before[i..] and after[j..].
        let mut common = vec![0_u32; (before.len() + 1) * width];
        for i in (0..before.len()).rev() {
            for j in (0..after.len()).rev() {
                common[i * width + j] = if before[i] == after[j] {
                    common[(i + 1) * width + j + 1] + 1
                } else {
                    common[(i + 1) * width + j].max(common[i * width + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < before.len() || j < after.len() {
            if i < before.len() && j < after.len() && before[i] == after[j] {
                output.push(line(DiffLineKind::Same, &before[i]));
                i += 1;
                j += 1;
            } else if i < before.len()
                && (j == after.len() || common[(i + 1) * width + j] >= common[i * width + j + 1])
            {
                output.push(line(DiffLineKind::Removed, &before[i]));
                i += 1;
            } else {
                output.push(line(DiffLineKind::Added, &after[j]));
                j += 1;
            }
        }
    } else {
        output.extend(before.iter().map(|text| line(DiffLineKind::Removed, text)));
        output.extend(after.iter().map(|text| line(DiffLineKind::Added, text)));
    }
    output.extend(
        old[old.len() - end..]
            .iter()
            .map(|text| line(DiffLineKind::Same, text)),
    );
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_removed_and_added_lines_and_keeps_line_endings() {
        use DiffLineKind::{Added, Removed, Same};
        let lines = diff_lines("a\nb\nc\nd\n", "a\nc\nx\nd");
        let shape: Vec<(DiffLineKind, &str)> = lines
            .iter()
            .map(|line| (line.kind, line.text.as_str()))
            .collect();
        assert_eq!(
            shape,
            [
                (Same, "a\n"),
                (Removed, "b\n"),
                (Same, "c\n"),
                (Removed, "d\n"),
                (Added, "x\n"),
                (Added, "d"),
            ]
        );
        assert!(diff_lines("", "").is_empty());
    }
}
