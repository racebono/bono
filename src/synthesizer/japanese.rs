//! Japanese text to IPA + prosody phonemes using `jpreprocess` (pure-Rust OpenJTalk),
//! matching `OHF-Voice/piper1-gpl`'s `phonemize_japanese` mapping so Piper Japanese voices
//! (such as `ja_JP-hi_fi_captain-medium`) work without espeak-ng.

use anyhow::{Context, anyhow};
use jpreprocess::{
    DefaultTokenizer, JPreprocess, SystemDictionaryConfig, kind::JPreprocessDictionaryKind,
};
use std::sync::OnceLock;

const ACCENT_RISE: char = '↑';
const ACCENT_FALL: char = '↓';
const ACCENT_PHRASE_BOUNDARY: char = '#';
const PAUSE: char = ',';
const DECLARATIVE_END: char = '.';
const INTERROGATIVE_END: char = '?';
const NO_FEATURE: i32 = -50;

static PREPROCESSOR: OnceLock<Result<JPreprocess<DefaultTokenizer>, String>> = OnceLock::new();

fn preprocessor() -> anyhow::Result<&'static JPreprocess<DefaultTokenizer>> {
    let initialized = PREPROCESSOR.get_or_init(|| {
        let dictionary = SystemDictionaryConfig::Bundled(JPreprocessDictionaryKind::NaistJdic)
            .load()
            .map_err(|e| format!("Error loading bundled Japanese dictionary: {e}"))?;
        Ok(JPreprocess::with_dictionaries(dictionary, None))
    });
    initialized
        .as_ref()
        .map_err(|message| anyhow!("{message}"))
}

/// Converts Japanese `text` into one IPA + prosody string per sentence.
/// Empty or whitespace-only text returns an empty vector (and warms up the preprocessor).
pub fn phonemize(text: &str) -> anyhow::Result<Vec<String>> {
    let jp = preprocessor()?;
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }

    let mut out = Vec::new();
    for sentence in split_sentences(text) {
        let labels = jp
            .extract_fullcontext(sentence)
            .with_context(|| format!("Error phonemizing Japanese sentence '{sentence}'"))?;
        let label_strings = labels
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<String>>();
        let ipa = labels_to_ipa(&label_strings);
        if !ipa.is_empty() {
            out.push(ipa);
        }
    }
    Ok(out)
}

fn labels_to_ipa(labels: &[String]) -> String {
    let mut out = String::new();
    let num_labels = labels.len();

    for (idx, label) in labels.iter().enumerate() {
        let Some(raw_phone) = extract_phone(label) else {
            continue;
        };
        let phone = fold_devoiced_vowel(raw_phone);

        if phone == "sil" {
            if idx + 1 == num_labels {
                let is_question = extract_int_between(label, '!', '_') == 1;
                out.push(if is_question {
                    INTERROGATIVE_END
                } else {
                    DECLARATIVE_END
                });
            }
            continue;
        }

        if phone == "pau" {
            out.push(PAUSE);
            continue;
        }

        if let Some(ipa) = openjtalk_to_ipa(phone) {
            out.push_str(ipa);
        } else {
            log::debug!("Skipping unknown OpenJTalk phone '{phone}'");
            continue;
        }

        if idx + 1 >= num_labels {
            continue;
        }

        let (a1, a2, a3) = extract_a_features(label);
        let f1 = extract_f1(label);
        let (_, a2_next, _) = extract_a_features(&labels[idx + 1]);

        if a3 == 1 && a2_next == 1 && is_mora_final(phone) {
            out.push(ACCENT_PHRASE_BOUNDARY);
        } else if a1 == 0 && a2_next == a2 + 1 && a2 != f1 {
            out.push(ACCENT_FALL);
        } else if a2 == 1 && a2_next == 2 {
            out.push(ACCENT_RISE);
        }
    }

    out
}

fn fold_devoiced_vowel(phone: &str) -> &str {
    match phone {
        "A" => "a",
        "I" => "i",
        "U" => "u",
        "E" => "e",
        "O" => "o",
        other => other,
    }
}

fn is_mora_final(phone: &str) -> bool {
    matches!(phone, "a" | "i" | "u" | "e" | "o" | "N" | "cl")
}

/// OpenJTalk phone -> IPA, matching `OHF-Voice/piper1-gpl`'s `OPENJTALK_TO_IPA`.
fn openjtalk_to_ipa(phone: &str) -> Option<&'static str> {
    Some(match phone {
        "a" => "a",
        "i" => "i",
        "u" => "ɯ",
        "e" => "e",
        "o" => "o",
        "k" => "k",
        "ky" => "kʲ",
        "kw" => "kʷ",
        "g" => "ɡ",
        "gy" => "ɡʲ",
        "gw" => "ɡʷ",
        "s" => "s",
        "sh" => "ɕ",
        "z" => "z",
        "j" => "dʑ",
        "t" => "t",
        "ts" => "ts",
        "ty" => "tʲ",
        "ch" => "tɕ",
        "d" => "d",
        "dy" => "dʲ",
        "n" => "n",
        "ny" => "nʲ",
        "h" => "h",
        "hy" => "hʲ",
        "f" => "ɸ",
        "b" => "b",
        "by" => "bʲ",
        "p" => "p",
        "py" => "pʲ",
        "m" => "m",
        "my" => "mʲ",
        "y" => "j",
        "r" => "ɾ",
        "ry" => "ɾʲ",
        "w" => "w",
        "v" => "v",
        "N" => "ɴ",
        "cl" => "ʔ",
        _ => return None,
    })
}

/// Extracts the current phone between `-` and `+` in the phoneme prefix (before `/A:`).
fn extract_phone(label: &str) -> Option<&str> {
    let prefix = label.split_once('/').map_or(label, |(p, _)| p);
    let (_, after_dash) = prefix.split_once('-')?;
    let (phone, _) = after_dash.split_once('+')?;
    Some(phone)
}

/// Extracts `(a1, a2, a3)` from `/A:<a1>+<a2>+<a3>/`.
fn extract_a_features(label: &str) -> (i32, i32, i32) {
    let Some((_, after_a)) = label.split_once("/A:") else {
        return (NO_FEATURE, NO_FEATURE, NO_FEATURE);
    };
    let section = after_a.split_once('/').map_or(after_a, |(s, _)| s);
    let mut parts = section.split('+');
    let parse = |part: Option<&str>| part.and_then(|s| s.parse::<i32>().ok()).unwrap_or(NO_FEATURE);
    (parse(parts.next()), parse(parts.next()), parse(parts.next()))
}

/// Extracts `f1` from `/F:<f1>_`.
fn extract_f1(label: &str) -> i32 {
    let Some((_, after_f)) = label.split_once("/F:") else {
        return NO_FEATURE;
    };
    let field = after_f.split_once('_').map_or(after_f, |(f, _)| f);
    field.parse::<i32>().unwrap_or(NO_FEATURE)
}

fn extract_int_between(label: &str, start: char, end: char) -> i32 {
    let Some((_, rest)) = label.split_once(start) else {
        return NO_FEATURE;
    };
    let field = rest.split_once(end).map_or(rest, |(f, _)| f);
    field.parse::<i32>().unwrap_or(NO_FEATURE)
}

fn is_sentence_end(c: char) -> bool {
    matches!(c, '。' | '．' | '！' | '？' | '!' | '?' | '.')
}

fn is_closing_punct(c: char) -> bool {
    matches!(
        c,
        '」' | '』' | '）' | '】' | '〉' | '》' | '”' | '’' | '"' | '\'' | ')' | ']'
    )
}

/// Splits Japanese text into sentences while keeping final punctuation and ignoring decimal points.
fn split_sentences(text: &str) -> Vec<&str> {
    let mut sentences = Vec::new();
    let mut start = 0usize;
    let mut iter = text.char_indices().peekable();

    while let Some((i, c)) = iter.next() {
        if !is_sentence_end(c) {
            continue;
        }
        // Decimal point like "1.5" is not a sentence boundary.
        if c == '.' {
            let before = text[..i].chars().next_back();
            let after = iter.peek().map(|&(_, next)| next);
            if before.is_some_and(|b| b.is_ascii_digit())
                && after.is_some_and(|a| a.is_ascii_digit())
            {
                continue;
            }
        }
        let mut end = i + c.len_utf8();
        while let Some(&(j, next)) = iter.peek() {
            if is_sentence_end(next) || is_closing_punct(next) || next.is_whitespace() {
                end = j + next.len_utf8();
                iter.next();
            } else {
                break;
            }
        }
        let sentence = text[start..end].trim();
        if !sentence.is_empty() {
            sentences.push(sentence);
        }
        start = end;
    }

    let tail = text[start..].trim();
    if !tail.is_empty() {
        sentences.push(tail);
    }
    sentences
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phonemizes_japanese_with_accent_punctuation_and_decimals() {
        assert!(phonemize("   \n\t ").unwrap().is_empty());

        let decl = phonemize("燃料はあと1.5周です。").unwrap();
        assert_eq!(decl.len(), 1);
        assert!(decl[0].ends_with('.'), "got {:?}", decl[0]);
        assert!(
            decl[0].contains('↑') || decl[0].contains('↓'),
            "expected pitch accent symbols in {:?}",
            decl[0]
        );

        let q = phonemize("燃料はあと何周？").unwrap();
        assert_eq!(q.len(), 1);
        assert!(q[0].ends_with('?'), "got {:?}", q[0]);

        let multi = phonemize("タイヤは良好です。今周ピットに入りますか？").unwrap();
        assert_eq!(multi.len(), 2);
        assert!(multi[0].ends_with('.'), "got {:?}", multi[0]);
        assert!(multi[1].ends_with('?'), "got {:?}", multi[1]);
    }

    /// It spells Latin letters out, so the spotter's calls can't fall back to English.
    #[test]
    fn every_spotter_call_is_in_japanese() {
        let strings = include_str!("../../i18n/intl.json");
        let strings = serde_json::from_str::<serde_json::Value>(strings).unwrap();
        let calls = (strings.as_object().unwrap().iter()).filter(|(key, _)| key.starts_with("call."));
        for (key, call) in calls {
            let ja = call["ja"].as_str().unwrap_or_else(|| panic!("no {key}"));
            assert!(!ja.contains(|c: char| c.is_ascii_alphabetic()), "{key}: {ja}");
            let said = phonemize(&ja.replace("{}", "1 42.3")).unwrap();
            println!("{ja}: {said:?}");
            assert_eq!(said.len(), 1, "{key}: {ja}");
        }
    }

    #[test]
    fn every_emitted_japanese_char_is_in_piper_id_map() {
        // Every codepoint emitted by Piper's OpenJTalk->IPA+prosody mapping must exist in
        // ja_JP-hi_fi_captain-medium.onnx.json's single-codepoint `phoneme_id_map`.
        let allowed = "aiɯeokɡszdtnhɸbpmjɾwvɴʔʲʷɕʑ↑↓#,.?";
        let phones = [
            "a", "i", "u", "e", "o", "k", "ky", "kw", "g", "gy", "gw", "s", "sh", "z", "j", "t",
            "ts", "ty", "ch", "d", "dy", "n", "ny", "h", "hy", "f", "b", "by", "p", "py", "m",
            "my", "y", "r", "ry", "w", "v", "N", "cl",
        ];
        for phone in phones {
            let ipa = openjtalk_to_ipa(phone).unwrap();
            assert!(ipa.chars().all(|c| allowed.contains(c)), "{phone}: {ipa}");
        }
        for sentence in phonemize("左フロントの温度は95.5度。次でピットインする？").unwrap() {
            for c in sentence.chars() {
                assert!(
                    allowed.contains(c),
                    "unexpected phoneme char '{c}' ({:#x}) in {sentence}",
                    c as u32
                );
            }
        }
    }
}
