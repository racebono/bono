//! Which language a typed question is in, so the answer (which Claude writes in the pilot's
//! language) is spoken in that language's voice. Questions asked on the radio don't need it:
//! whisper says which language they're in.

use crate::{config::ArrayStr, task::Task};
use camino::Utf8PathBuf;
use lingua::{Language, LanguageDetectorBuilder};
use std::collections::{BTreeMap, BTreeSet};
use tokio::runtime::Handle;

/// How much likelier the language has to be than the next one when no session language is
/// established yet: short questions ("gap?") often aren't in any language in particular.
const MIN_RELATIVE_DISTANCE: f64 = 0.1;

/// Minimum combined raw probability mass across installed voices before `detect` trusts the
/// renormalized ranking among them (prevents tiny residual scores on an unvoiced language like
/// French from flipping `{en, es}` to Spanish).
const MIN_VOICE_MASS: f64 = 0.25;

/// Minimum margin and ratio over the current session language (and runner-up) required to switch
/// languages mid-session (prevents single-word / noisy transcripts like "Chao" or "Hello?" from
/// flipping).
const SWITCH_MIN_MARGIN: f64 = 0.30;
const SWITCH_MIN_RUNNER_UP_MARGIN: f64 = 0.20;
const SWITCH_MIN_RATIO: f64 = 2.5;

/// Minimum confidence, margins, and ratio over the expected language required to flag a mismatch
/// (e.g. a French speaker locked to English-only config). Across ~11 built-in languages, short
/// phrases spread probability mass across close languages, so we combine a floor with strong
/// runner-up and expected-language margins.
const MISMATCH_MIN_CONFIDENCE: f64 = 0.40;
const MISMATCH_MIN_MARGIN: f64 = 0.30;
const MISMATCH_MIN_RUNNER_UP_MARGIN: f64 = 0.20;
const MISMATCH_MIN_RATIO: f64 = 3.0;

/// Built-in default languages checked for single-voice mismatch detection even when
/// `all-languages` is enabled (keeps background loading lightweight).
const COMMON_LANGUAGES: &[&str] = &[
    "ca", "de", "en", "es", "fr", "it", "ja", "ko", "nl", "pt", "zh",
];

pub struct LanguageDetector {
    /// The languages there are voices for, which are the only ones worth telling apart
    voices: BTreeSet<ArrayStr<2>>,
    /// The voice-code languages actually loaded into `detector`
    detected_languages: BTreeSet<ArrayStr<2>>,
    detector: Detector,
}

enum Detector {
    /// No voices configured (or fewer than two built-in languages available)
    None,
    /// Its models are being loaded
    Loading(Task<lingua::LanguageDetector>),
    Ready(lingua::LanguageDetector),
}

impl LanguageDetector {
    pub fn new() -> Self {
        Self {
            voices: BTreeSet::new(),
            detected_languages: BTreeSet::new(),
            detector: Detector::None,
        }
    }

    /// Keeps up with the voices installed. Called every frame.
    pub fn update(&mut self, rt: &Handle, voices: &BTreeMap<ArrayStr<2>, Utf8PathBuf>) {
        if let Detector::Loading(task) = &mut self.detector
            && let Some(detector) = task.update(rt)
        {
            self.detector = Detector::Ready(detector);
        }

        if self.voices.iter().eq(voices.keys()) {
            return;
        }

        self.voices = voices.keys().copied().collect();
        // Always include the lightweight built-in common languages alongside installed voices so
        // mismatch detection never misattributes an unvoiced language to another installed voice.
        let languages = if self.voices.is_empty() {
            Vec::new()
        } else {
            Language::all()
                .into_iter()
                .filter(|&language| {
                    voice_language(language).is_some_and(|code| {
                        self.voices.contains(&code) || COMMON_LANGUAGES.contains(&&*code)
                    })
                })
                .collect()
        };
        let detected_languages = languages
            .iter()
            .filter_map(|&lang| voice_language(lang))
            .collect::<BTreeSet<_>>();
        if detected_languages == self.detected_languages
            && !matches!(self.detector, Detector::None)
        {
            return;
        }
        self.detected_languages = detected_languages;

        log::debug!("Detecting questions in {languages:?}");
        self.detector = match languages.len() {
            0 | 1 => Detector::None,
            _ => Detector::Loading(Task::spawn_blocking(move || {
                LanguageDetectorBuilder::from_languages(&languages)
                    .with_minimum_relative_distance(MIN_RELATIVE_DISTANCE)
                    .with_preloaded_language_models()
                    .build()
            })),
        };
    }

    /// How many installed voices are actually in the loaded `lingua` detector.
    fn voiced_detected_count(&self) -> usize {
        self.voices
            .intersection(&self.detected_languages)
            .count()
    }

    /// The language `text` is in, among the ones with a voice. `None` if it's unclear, if there
    /// aren't two built-in voice languages to choose from, or while the models load.
    ///
    /// When `current` is an established session language with a voice, short or ambiguous
    /// utterances stay on `current` instead of flipping mid-session.
    pub fn detect(&self, text: &str, current: Option<ArrayStr<2>>) -> Option<ArrayStr<2>> {
        if self.voiced_detected_count() < 2 {
            return None;
        }
        let Detector::Ready(detector) = &self.detector else {
            return None;
        };
        let current = current.map(voice_code).filter(|lang| self.voices.contains(lang));
        if let Some(cur) = current
            && (!self.detected_languages.contains(&cur) || !enough_text_to_switch(text))
        {
            return Some(cur);
        }

        let ranked = ranked_by_voice_code(detector.compute_language_confidence_values(text));
        let mut voices_ranked = ranked
            .into_iter()
            .filter(|(code, _)| self.voices.contains(code))
            .collect::<Vec<_>>();
        let total: f64 = voices_ranked.iter().map(|(_, conf)| *conf).sum();
        if total < MIN_VOICE_MASS {
            return current;
        }
        for (_, conf) in &mut voices_ranked {
            *conf /= total;
        }
        let &(top_lang, top_conf) = voices_ranked.first()?;
        let second_conf = voices_ranked.get(1).map(|&(_, conf)| conf).unwrap_or(0.0);

        if let Some(cur) = current {
            if top_lang == cur {
                return Some(cur);
            }
            let cur_conf = voices_ranked
                .iter()
                .find(|&&(code, _)| code == cur)
                .map(|&(_, conf)| conf)
                .unwrap_or(0.0);
            if top_conf - cur_conf >= SWITCH_MIN_MARGIN
                && top_conf - second_conf >= SWITCH_MIN_RUNNER_UP_MARGIN
                && top_conf >= cur_conf * SWITCH_MIN_RATIO
            {
                return Some(top_lang);
            }
            return Some(cur);
        }

        (top_conf - second_conf >= MIN_RELATIVE_DISTANCE).then_some(top_lang)
    }

    /// Returns `Some(detected)` when a substantial utterance is unmistakably in a different
    /// built-in language than `expected` (e.g. a French speaker locked to English). Returns `None`
    /// when `expected` itself is not in the loaded detector so unsupported languages (e.g. Danish,
    /// Romanian, Polish in default builds) are never falsely flagged.
    pub fn detect_mismatch(&self, text: &str, expected: ArrayStr<2>) -> Option<ArrayStr<2>> {
        if !enough_text_to_switch(text) {
            return None;
        }
        let Detector::Ready(detector) = &self.detector else {
            return None;
        };
        let expected = voice_code(expected);
        if !self.detected_languages.contains(&expected) {
            return None;
        }
        let ranked = ranked_by_voice_code(detector.compute_language_confidence_values(text));
        let &(top_lang, top_conf) = ranked.first()?;
        if top_lang == expected || top_conf < MISMATCH_MIN_CONFIDENCE {
            return None;
        }
        let second_conf = ranked.get(1).map(|&(_, conf)| conf).unwrap_or(0.0);
        if top_conf - second_conf < MISMATCH_MIN_RUNNER_UP_MARGIN {
            return None;
        }
        let expected_conf = ranked
            .iter()
            .find(|&&(code, _)| code == expected)
            .map(|&(_, conf)| conf)
            .unwrap_or(0.0);
        (top_conf - expected_conf >= MISMATCH_MIN_MARGIN
            && top_conf >= expected_conf * MISMATCH_MIN_RATIO)
            .then_some(top_lang)
    }

    /// Whether [`Self::detect`] tells languages apart: when it does, a question it can't place
    /// is too short or ambiguous to be in any language in particular ("Positions.").
    pub fn is_ready(&self) -> bool {
        self.voiced_detected_count() >= 2 && matches!(self.detector, Detector::Ready(_))
    }

    /// Whether mismatch detection is ready (including single-voice configurations).
    #[cfg(test)]
    pub fn is_mismatch_ready(&self) -> bool {
        matches!(self.detector, Detector::Ready(_))
    }
}

/// Aggregates `lingua` confidence scores by voice code (merging e.g. `nb` + `nn` -> `no` when
/// `all-languages` is enabled) and sorts highest confidence first.
fn ranked_by_voice_code(scores: Vec<(Language, f64)>) -> Vec<(ArrayStr<2>, f64)> {
    let mut totals = BTreeMap::<ArrayStr<2>, f64>::new();
    for (lang, conf) in scores {
        if let Some(code) = voice_language(lang) {
            *totals.entry(code).or_default() += conf;
        }
    }
    let mut ranked = totals.into_iter().collect::<Vec<_>>();
    ranked.sort_by(|(_, a), (_, b)| b.total_cmp(a));
    ranked
}

/// Whether `text` has enough linguistic content to switch away from an established session
/// language (or flag a mismatch): at least 3 alphabetic words, 15 letters, or 4 CJK/Kana/Hangul
/// characters.
fn enough_text_to_switch(text: &str) -> bool {
    let mut words = 0usize;
    let mut in_word = false;
    let mut letters = 0usize;
    let mut cjk = 0usize;
    for c in text.chars() {
        if c.is_alphabetic() {
            letters += 1;
            if is_cjk_script(c) {
                cjk += 1;
            }
            if !in_word {
                words += 1;
                in_word = true;
            }
        } else {
            in_word = false;
        }
    }
    words >= 3 || letters >= 15 || cjk >= 4
}

fn is_cjk_script(c: char) -> bool {
    matches!(
        c as u32,
        0x3040..=0x30FF // Hiragana & Katakana
            | 0x3400..=0x4DBF // CJK Unified Ideographs Extension A
            | 0x4E00..=0x9FFF // CJK Unified Ideographs
            | 0xAC00..=0xD7AF // Hangul Syllables
    )
}

/// What the model is told at the end of a question and after its tool results: the voice
/// speaks the answer in the language with `code`, whatever the
/// pilot, telemetry, the skill's examples or earlier answers are in.
pub fn reply_note(code: ArrayStr<2>) -> String {
    let language = name(code).unwrap_or_else(|| code.to_string());
    format!("[Reply in {language}.]")
}

/// The English name of the language with `code` (as the voices have it), if `lingua` (as built,
/// see the `all-languages` feature) or Whisper knows it.
pub fn name(code: ArrayStr<2>) -> Option<String> {
    let lingua = match &*code {
        // Norwegian's voices are Bokmål's
        "no" => "nb",
        code => code,
    };
    if let Ok(iso) = lingua.parse::<lingua::IsoCode639_1>() {
        return Some(Language::from_iso_code_639_1(&iso).to_string());
    }
    // `get_lang_id` panics on a NUL, which a hand-edited config could have
    if code.contains('\0') {
        return None;
    }
    let name = whisper_rs::get_lang_str_full(whisper_rs::get_lang_id(&code)?)?;
    let mut chars = name.chars();
    Some(chars.next()?.to_uppercase().collect::<String>() + chars.as_str())
}

/// The name of the language with `code` (as the voices have it), in the app's language: in
/// English for those the app hasn't translated, or its code if neither `lingua` nor Whisper knows
/// it.
pub fn ui_name(code: ArrayStr<2>) -> String {
    use bono_i18n::t;

    let name = match &*code {
        "en" => t!("lang.en"),
        "es" => t!("lang.es"),
        "ca" => t!("lang.ca"),
        "fr" => t!("lang.fr"),
        "de" => t!("lang.de"),
        "it" => t!("lang.it"),
        "pt" => t!("lang.pt"),
        "nl" => t!("lang.nl"),
        "zh" => t!("lang.zh"),
        "ja" => t!("lang.ja"),
        "ko" => t!("lang.ko"),
        _ => return name(code).unwrap_or_else(|| code.to_string()),
    };
    name.to_owned()
}

/// The language's code as the voices have it: whisper's two-letter codes, which make
/// Norwegian's two written forms one.
pub fn voice_code(code: ArrayStr<2>) -> ArrayStr<2> {
    match &*code {
        "nb" | "nn" => crate::arrstr!("no"),
        _ => code,
    }
}

/// Whether text in `code` (as the voices have it) can be told from text in other languages: whether
/// it's one of the languages built in.
pub fn told_apart(code: ArrayStr<2>) -> bool {
    Language::all()
        .into_iter()
        .any(|language| voice_language(language) == Some(code))
}

fn voice_language(language: Language) -> Option<ArrayStr<2>> {
    let code = language.iso_code_639_1().to_string();
    ArrayStr::from_str(&code).map(voice_code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arrstr;

    #[test]
    fn names_languages_that_are_not_built_in() {
        assert_eq!(ui_name(arrstr!("eu")), "Basque");
        // `lingua` names it after Bokmål, when it's built in
        #[cfg(not(feature = "all-languages"))]
        assert_eq!(ui_name(arrstr!("no")), "Norwegian");
        assert_eq!(ui_name(arrstr!("xx")), "xx");
        assert_eq!(ui_name(ArrayStr::from_str("e\0").unwrap()), "e\0");
        assert_eq!(reply_note(arrstr!("pl")), "[Reply in Polish.]");
    }

    // Driven like the app does, from outside the runtime
    #[test]
    fn detects_typed_questions_among_the_voices() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let rt = runtime.handle();
        let voices = BTreeMap::from([
            (arrstr!("en"), Utf8PathBuf::from("en.onnx")),
            (arrstr!("es"), Utf8PathBuf::from("es.onnx")),
        ]);

        let mut detector = LanguageDetector::new();
        detector.update(rt, &voices);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !matches!(detector.detector, Detector::Ready(_)) {
            assert!(std::time::Instant::now() < deadline, "models never loaded");
            std::thread::sleep(std::time::Duration::from_millis(10));
            detector.update(rt, &voices);
        }

        assert_eq!(
            detector.detect("How are the tyres looking?", None),
            Some(arrstr!("en"))
        );
        assert_eq!(
            detector.detect("¿Cuánto combustible me queda?", None),
            Some(arrstr!("es"))
        );
        assert_eq!(detector.detect("cuándo paro", None), Some(arrstr!("es")));

        // Nothing to choose between with a single voice
        let one = BTreeMap::from([(arrstr!("en"), Utf8PathBuf::from("en.onnx"))]);
        detector.update(rt, &one);
        assert_eq!(detector.detect("¿Cuánto combustible me queda?", None), None);
    }

    #[test]
    fn short_utterances_do_not_flip_established_session_language() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let rt = runtime.handle();
        let voices = BTreeMap::from([
            (arrstr!("en"), Utf8PathBuf::from("en.onnx")),
            (arrstr!("fr"), Utf8PathBuf::from("fr.onnx")),
            (arrstr!("it"), Utf8PathBuf::from("it.onnx")),
        ]);

        let mut detector = LanguageDetector::new();
        detector.update(rt, &voices);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !detector.is_ready() {
            assert!(std::time::Instant::now() < deadline, "models never loaded");
            std::thread::sleep(std::time::Duration::from_millis(10));
            detector.update(rt, &voices);
        }

        let fr = Some(arrstr!("fr"));
        // Short noisy/single-word transcripts stay on French
        assert_eq!(detector.detect("Chao", fr), fr);
        assert_eq!(detector.detect("Hello?", fr), fr);
        assert_eq!(detector.detect("Merci.", fr), fr);
        // Full sentence in English switches intentionally
        assert_eq!(
            detector.detect("How are the tyres looking right now?", fr),
            Some(arrstr!("en"))
        );
    }

    #[test]
    fn detects_clear_language_mismatch_with_single_voice() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let rt = runtime.handle();
        let voices = BTreeMap::from([(arrstr!("en"), Utf8PathBuf::from("en.onnx"))]);

        let mut detector = LanguageDetector::new();
        detector.update(rt, &voices);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !detector.is_mismatch_ready() {
            assert!(std::time::Instant::now() < deadline, "models never loaded");
            std::thread::sleep(std::time::Duration::from_millis(10));
            detector.update(rt, &voices);
        }

        assert_eq!(
            detector.detect_mismatch(
                "Mon temps au tour est de 1 minute 47. Combien de tours je fais en 15 minutes ?",
                arrstr!("en"),
            ),
            Some(arrstr!("fr"))
        );
        assert_eq!(
            detector.detect_mismatch("Quelle est ma position ?", arrstr!("en")),
            Some(arrstr!("fr"))
        );
        // Short or English utterances don't trigger a false mismatch
        assert_eq!(detector.detect_mismatch("Merci.", arrstr!("en")), None);
        assert_eq!(
            detector.detect_mismatch("How is Leclerc doing at Spa?", arrstr!("en")),
            None
        );

        // Languages not built into `lingua` (in default builds) never trigger false mismatches
        #[cfg(not(feature = "all-languages"))]
        {
            let da_voices = BTreeMap::from([(arrstr!("da"), Utf8PathBuf::from("da.onnx"))]);
            detector.update(rt, &da_voices);
            while !detector.is_mismatch_ready() {
                assert!(std::time::Instant::now() < deadline, "models never loaded");
                std::thread::sleep(std::time::Duration::from_millis(10));
                detector.update(rt, &da_voices);
            }
            assert_eq!(
                detector.detect_mismatch("Hvor meget brændstof har jeg tilbage?", arrstr!("da")),
                None
            );
        }

        // With 2+ voices (en + es), French text is identified as French, not misattributed to Spanish
        let multi = BTreeMap::from([
            (arrstr!("en"), Utf8PathBuf::from("en.onnx")),
            (arrstr!("es"), Utf8PathBuf::from("es.onnx")),
        ]);
        detector.update(rt, &multi);
        while !detector.is_ready() {
            assert!(std::time::Instant::now() < deadline, "models never loaded");
            std::thread::sleep(std::time::Duration::from_millis(10));
            detector.update(rt, &multi);
        }
        assert_eq!(
            detector.detect_mismatch("Quelle est ma position ?", arrstr!("en")),
            Some(arrstr!("fr"))
        );
        // Unvoiced French text does not flip `{en, es}` to Spanish via tiny residual mass
        assert_eq!(
            detector.detect("Quelle est ma position ?", Some(arrstr!("en"))),
            Some(arrstr!("en"))
        );
        assert_eq!(detector.detect("Quelle est ma position ?", None), None);

        // Fewer than 2 built-in voices: `is_ready()` is false and `detect` returns `None`
        #[cfg(not(feature = "all-languages"))]
        {
            let mixed = BTreeMap::from([
                (arrstr!("en"), Utf8PathBuf::from("en.onnx")),
                (arrstr!("da"), Utf8PathBuf::from("da.onnx")),
            ]);
            detector.update(rt, &mixed);
            assert!(!detector.is_ready());
            assert_eq!(
                detector.detect("Hvor meget brændstof har jeg tilbage?", None),
                None
            );
            assert_eq!(
                detector.detect("Hvor meget brændstof har jeg tilbage?", Some(arrstr!("da"))),
                None
            );
        }
    }

    #[test]
    fn tells_the_languages_built_in_apart() {
        assert!(told_apart(arrstr!("es")) && told_apart(arrstr!("fr")));
        #[cfg(not(feature = "all-languages"))]
        assert!(!told_apart(arrstr!("pl")));
    }

    #[test]
    fn notes_the_language_to_reply_in() {
        assert_eq!(reply_note(arrstr!("it")), "[Reply in Italian.]");
        assert_eq!(reply_note(arrstr!("xx")), "[Reply in xx.]");
    }

    #[test]
    fn names_the_languages() {
        assert_eq!(name(arrstr!("es")).as_deref(), Some("Spanish"));
        assert_eq!(name(arrstr!("en")).as_deref(), Some("English"));
        // Not built in
        assert_eq!(name(arrstr!("xx")), None);
    }
}
