//! Shared filename rules for files created from remote release metadata.
pub(super) fn safe_filename(name: &str) -> String {
    let safe = name
        .chars()
        .map(|c| {
            if c.is_control() || "\\/:*?\"<>|".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect::<String>();
    let safe = safe.trim_matches([' ', '.']);
    let device_stem = safe
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_lowercase();
    let prefix = if safe.is_empty()
        || ["con", "prn", "aux", "nul", "conin$", "conout$"].contains(&device_stem.as_str())
        || device_stem
            .strip_prefix("com")
            .or_else(|| device_stem.strip_prefix("lpt"))
            .is_some_and(|suffix| matches!(suffix, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"))
    {
        "media_"
    } else {
        ""
    };
    let (stem, extension) = safe.rsplit_once('.').filter(|(_, ext)| {
        (1..=10).contains(&ext.len()) && ext.bytes().all(|b| b.is_ascii_alphanumeric())
    }).map_or((safe, ""), |(stem, _)| (stem, &safe[stem.len()..]));
    let mut result = prefix.to_owned();
    let mut remaining = 180 - prefix.len() - extension.len();
    for character in stem.chars() {
        let width = character.len_utf16();
        if width > remaining {
            break;
        }
        result.push(character);
        remaining -= width;
    }
    result.truncate(result.trim_end_matches([' ', '.']).len());
    result.push_str(extension);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_utf16_names_without_losing_the_media_extension() {
        let name = safe_filename(&format!("{}.mkv", "🎬".repeat(200)));
        assert!(name.ends_with(".mkv"));
        assert!(name.encode_utf16().count() <= 180);
        assert!(name.starts_with('🎬'));
        assert!(!safe_filename(&format!("{} mid", "x".repeat(179))).ends_with(' '));
    }

    #[test]
    fn avoids_extended_windows_device_names_and_control_characters() {
        for name in ["CON .mp4", "LPT¹.mkv", "CONOUT$.srt", "NUL.flac"] {
            assert!(safe_filename(name).starts_with("media_"), "{name}");
        }
        assert_eq!(safe_filename("a\u{0085}b.mkv"), "a_b.mkv");
    }
}
