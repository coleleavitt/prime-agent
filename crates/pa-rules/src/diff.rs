//! The lines of a file a write changed, so the after-write check reports
//! only what the agent just wrote.

use std::collections::BTreeSet;

/// The most lines (after trimming the common prefix and suffix) the exact
/// line diff compares; past it the whole middle counts as changed.
const MAX_DIFF_LINES: usize = 4_000;

/// The 1-based line numbers of `new` that are not in `old` (inserted or
/// replaced lines). `old = None` (a new file) changes every line.
pub(crate) fn changed_lines(old: Option<&str>, new: &str) -> BTreeSet<usize> {
    let new_lines: Vec<&str> = new.lines().collect();
    let Some(old) = old else {
        return (1..=new_lines.len()).collect();
    };
    let old_lines: Vec<&str> = old.lines().collect();
    let prefix = old_lines
        .iter()
        .zip(&new_lines)
        .take_while(|(a, b)| a == b)
        .count();
    let suffix = old_lines[prefix..]
        .iter()
        .rev()
        .zip(new_lines[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let old_middle = &old_lines[prefix..old_lines.len() - suffix];
    let new_middle = &new_lines[prefix..new_lines.len() - suffix];
    if new_middle.is_empty() {
        return BTreeSet::new();
    }
    if old_middle.len() > MAX_DIFF_LINES || new_middle.len() > MAX_DIFF_LINES {
        return (prefix + 1..=prefix + new_middle.len()).collect();
    }
    // Longest common subsequence over the middle; the new lines outside it
    // changed.
    let rows = old_middle.len();
    let cols = new_middle.len();
    let mut table = vec![0u32; (rows + 1) * (cols + 1)];
    let at = |i: usize, j: usize| i * (cols + 1) + j;
    for i in (0..rows).rev() {
        for j in (0..cols).rev() {
            table[at(i, j)] = if old_middle[i] == new_middle[j] {
                table[at(i + 1, j + 1)] + 1
            } else {
                table[at(i + 1, j)].max(table[at(i, j + 1)])
            };
        }
    }
    let mut changed = BTreeSet::new();
    let (mut i, mut j) = (0, 0);
    while j < cols {
        if i < rows && old_middle[i] == new_middle[j] {
            i += 1;
            j += 1;
        } else if i < rows && table[at(i + 1, j)] >= table[at(i, j + 1)] {
            i += 1;
        } else {
            changed.insert(prefix + j + 1);
            j += 1;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_inserted_and_replaced_lines_count() {
        let old = "a\nb\nc\nd\ne\n";
        let new = "a\nB\nc\nx\nd\ne\nf\n";
        assert_eq!(changed_lines(Some(old), new), BTreeSet::from([2, 4, 7]));
        assert_eq!(changed_lines(Some(old), old), BTreeSet::new());
        assert_eq!(changed_lines(None, "a\nb\n"), BTreeSet::from([1, 2]));
    }
}
