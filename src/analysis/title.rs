use super::{AnalyzedTitle, SearchTarget, TitleCorrection};
use encoding_rs::WINDOWS_1252;
use unicode_normalization::UnicodeNormalization;

fn corruption_score(text: &str) -> usize {
    ["Ã", "Â", "â€", "â…", "ðŸ", "ï¿½", "�"]
        .iter()
        .map(|marker| text.matches(marker).count())
        .sum()
}

fn normalize_digit(character: char) -> char {
    match character {
        '٠'..='٩' => char::from(b'0' + (character as u32 - '٠' as u32) as u8),
        '۰'..='۹' => char::from(b'0' + (character as u32 - '۰' as u32) as u8),
        _ => character,
    }
}

pub(super) fn normalize_title(raw: &str, source_id: &str) -> AnalyzedTitle {
    let mut title = AnalyzedTitle {
        source_id: source_id.into(),
        raw: raw.into(),
        normalized: raw.into(),
        corrections: vec![],
        issues: vec![],
    };
    for _ in 0..2 {
        if corruption_score(&title.normalized) == 0 {
            break;
        }
        let (bytes, _, lossy) = WINDOWS_1252.encode(&title.normalized);
        if lossy {
            break;
        }
        let Ok(repaired) = std::str::from_utf8(&bytes) else {
            break;
        };
        if corruption_score(repaired) >= corruption_score(&title.normalized) {
            break;
        }
        title.corrections.push(TitleCorrection {
            rule: "strict_windows1252_utf8_roundtrip".into(),
            before: title.normalized.clone(),
            after: repaired.into(),
        });
        title.normalized = repaired.into();
    }
    if corruption_score(&title.normalized) > 0 {
        title
            .issues
            .push("possible_unrepaired_encoding_damage".into());
    }
    let normalized: String = title
        .normalized
        .nfkc()
        .map(|character| {
            if character.is_control() || character == '_' {
                ' '
            } else if matches!(character, '–' | '—' | '−') {
                '-'
            } else {
                normalize_digit(character)
            }
        })
        .collect();
    let normalized = normalized.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized != title.normalized {
        title.corrections.push(TitleCorrection {
            rule: "unicode_nfkc_and_whitespace".into(),
            before: title.normalized.clone(),
            after: normalized.clone(),
        });
        title.normalized = normalized;
    }
    title
}

fn words(text: &str) -> Vec<(usize, usize, String)> {
    let mut words = Vec::new();
    let mut start = None;
    for (index, character) in text
        .char_indices()
        .chain(std::iter::once((text.len(), ' ')))
    {
        if character.is_alphanumeric() {
            start.get_or_insert(index);
        } else if let Some(begin) = start.take() {
            words.push((begin, index, fold(&text[begin..index])));
        }
    }
    words
}

/// Lowercase without diacritics, so "Shōgun" and "Shogun" compare equal.
fn fold(word: &str) -> String {
    if word.is_ascii() {
        return word.to_ascii_lowercase();
    }
    word.nfd()
        .filter(|character| !unicode_normalization::char::is_combining_mark(*character))
        .map(normalize_digit)
        .collect::<String>()
        .to_lowercase()
}

static SITE_PREFIX: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)^\s*[\[(]?\s*(?:www\.)?[a-z0-9-]+(?:\.[a-z0-9-]+)*\.(?:com|org|net|to|io|me|info|cc|xyz|ru|lol|club|site|ws|se|pro|gg|mx|in|li|is|nz|eu)\b\s*[\])]?\s*[-–:|]?",
    )
    .unwrap()
});

pub(super) fn canonical_words(text: &str) -> Vec<String> {
    words(&text.nfkc().collect::<String>())
        .into_iter()
        .map(|(_, _, word)| word)
        .collect()
}

pub(super) struct TitlePrefixes(Vec<Vec<String>>);

impl TitlePrefixes {
    pub(super) fn new(target: &SearchTarget) -> Self {
        Self(
            std::iter::once(&target.title)
                .chain(&target.aliases)
                .map(|alias| canonical_words(alias))
                .filter(|alias| !alias.is_empty())
                .collect(),
        )
    }

    /// Return the byte boundary after a full title prefix, including after a group or site tag.
    pub(super) fn end(&self, text: &str) -> Option<usize> {
        let tokens = words(text);
        let group_end = text
            .strip_prefix('[')
            .and_then(|rest| rest.find(']').map(|end| end + 2));
        // Uploader sites prefix names: "www.UIndex.org - The Bear S03 ...".
        let site_end = SITE_PREFIX.find(text).map(|found| found.end());
        let token_index = |end: usize| {
            tokens
                .iter()
                .take_while(|(start, _, _)| *start < end)
                .count()
        };
        let starts = [
            Some(0),
            group_end.map(token_index),
            site_end.map(token_index),
        ];
        let mut best = None;
        for alias in &self.0 {
            for start in starts.into_iter().flatten() {
                if tokens.len() < start + alias.len() {
                    continue;
                }
                if tokens[start..start + alias.len()]
                    .iter()
                    .map(|(_, _, token)| token)
                    .eq(alias.iter())
                {
                    let end = tokens[start + alias.len() - 1].1;
                    if best.is_none_or(|previous| end > previous) {
                        best = Some(end);
                    }
                }
            }
        }
        best
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repairs_observed_roman_corruption_without_touching_legitimate_multilingual_titles() {
        assert_eq!(
            normalize_title("Nirvana in Fire â…¡", "fixture").normalized,
            "Nirvana in Fire II"
        );
        for text in ["Château", "São Paulo", "琅琊榜", "اختبار | عربي"] {
            let title = normalize_title(text, "fixture");
            assert_eq!(title.normalized, text);
            assert!(title.corrections.is_empty());
        }
    }
}
