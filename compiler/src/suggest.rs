//! "Did you mean" for a name that does not exist.

/// How many single-letter edits turn `a` into `b`, ignoring case and `_`.
fn distance(a: &str, b: &str) -> usize {
    let plain = |s: &str| -> Vec<char> {
        s.chars()
            .filter(|c| *c != '_')
            .flat_map(char::to_lowercase)
            .collect()
    };
    let (a, b) = (plain(a), plain(b));
    // Rows of the edit distance; two neighbouring letters swapped are one edit.
    let mut before = vec![0; b.len() + 1];
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut next = vec![i; b.len() + 1];
        for j in 1..=b.len() {
            let changed = row[j - 1] + usize::from(a[i - 1] != b[j - 1]);
            next[j] = changed.min(row[j] + 1).min(next[j - 1] + 1);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                next[j] = next[j].min(before[j - 2] + 1);
            }
        }
        before = std::mem::replace(&mut row, next);
    }
    row[b.len()]
}

/// ` (did you mean `x`?)` for the closest of `names` to `name`, or nothing
/// when none is close.
pub(crate) fn meant<'a>(name: &str, names: impl IntoIterator<Item = &'a str>) -> String {
    let allowed = (name.chars().count() / 3).clamp(1, 3);
    names
        .into_iter()
        .filter(|candidate| *candidate != name)
        .map(|candidate| (distance(name, candidate), candidate))
        .filter(|(d, _)| *d <= allowed)
        .min()
        .map_or_else(String::new, |(_, candidate)| {
            format!(" (did you mean `{candidate}`?)")
        })
}

#[cfg(test)]
mod tests {
    use super::meant;

    #[test]
    fn only_a_close_name_is_suggested() {
        assert_eq!(
            meant("scroe", ["score", "speed"]),
            " (did you mean `score`?)"
        );
        assert_eq!(
            meant("begin_Play", ["beginplay"]),
            " (did you mean `beginplay`?)"
        );
        assert_eq!(meant("health", ["speed"]), "");
    }
}
