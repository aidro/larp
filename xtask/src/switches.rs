//! The `LARP_*` switch names a text holds. `agents release` lists the
//! switches a range of commits added and removed with it.

use std::collections::BTreeSet;

/// The `LARP_*` names in `text`, without trailing underscores (a prefix
/// such as `LARP_` alone or `LARP_...` is not a name).
pub(crate) fn names(text: &str) -> BTreeSet<String> {
    const PREFIX: &str = "LARP_";
    let mut found = BTreeSet::new();
    let mut rest = text;
    while let Some(at) = rest.find(PREFIX) {
        let tail = &rest[at + PREFIX.len()..];
        let len = tail
            .bytes()
            .take_while(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
            .count();
        let suffix = tail[..len].trim_end_matches('_');
        if !suffix.is_empty() {
            found.insert(format!("{PREFIX}{suffix}"));
        }
        rest = &tail[len..];
    }
    found
}

#[test]
fn finds_whole_names_only() {
    let text = "`LARP_LATE_WAIT=3`, LARP_LATE_WAITS, `LARP_...`, LARP_ alone, LARP_X_ end";
    let found: Vec<String> = names(text).into_iter().collect();
    assert_eq!(found, ["LARP_LATE_WAIT", "LARP_LATE_WAITS", "LARP_X"]);
}
