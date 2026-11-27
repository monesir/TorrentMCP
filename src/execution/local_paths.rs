//! Shared filename rules for files created from remote release metadata.
pub(super) fn safe_filename(name: &str) -> String {
    let safe = name
        .chars()
        .map(|c| {
            if c < '\u{20}' || "\\/:*?\"<>|".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect::<String>();
    let safe = safe
        .trim_matches([' ', '.'])
        .chars()
        .take(180)
        .collect::<String>();
    let stem = safe
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if safe.is_empty()
        || ["con", "prn", "aux", "nul"].contains(&stem.as_str())
        || stem
            .strip_prefix("com")
            .or_else(|| stem.strip_prefix("lpt"))
            .is_some_and(|suffix| suffix.len() == 1 && matches!(suffix.as_bytes()[0], b'1'..=b'9'))
    {
        format!("media_{safe}")
    } else {
        safe
    }
}
