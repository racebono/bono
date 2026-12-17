//! Which language a typed question is in, so the answer (which Claude writes in the pilot's
//! language) is spoken in that language's voice. Questions asked on the radio don't need it:
//! whisper says which language they're in.

use crate::{config::ArrayStr, task::Task};
use camino::Utf8PathBuf;
use lingua::{Language, LanguageDetectorBuilder};
use std::collections::{BTreeMap, BTreeSet};
use tokio::runtime::Handle;

/// How much likelier the language has to be than the next one: short questions ("gap?") often
/// aren't in any language in particular.
const MIN_RELATIVE_DISTANCE: f64 = 0.1;

pub struct LanguageDetector {
    /// The languages there are voices for, which are the only ones worth telling apart
    voices: BTreeSet<ArrayStr<2>>,
    detector: Detector,
}

enum Detector {
    /// Fewer than two languages to tell apart
    None,
    /// Its models are being loaded
    Loading(Task<lingua::LanguageDetector>),
    Ready(lingua::LanguageDetector),
}

impl LanguageDetector {
    pub fn new() -> Self {
        Self {
            voices: BTreeSet::new(),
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
        let languages = Language::all()
            .into_iter()
            .filter(|&language| {
                voice_language(language).is_some_and(|code| self.voices.contains(&code))
            })
            .collect::<Vec<_>>();

        log::debug!("Detecting typed questions in {languages:?}");
        self.detector = match languages.len() {
            0 | 1 => Detector::None,
            _ => Detector::Loading(Task::spawn_blocking(move || {
                // Limit Rayon's global pool to 1 thread before `lingua` preloads models: avoids
                // spawning one permanent OS thread per logical core while still using `lingua`'s
                // documented preloading off the UI thread for every script (including CJK).
                let _ = rayon::ThreadPoolBuilder::new().num_threads(1).build_global();
                LanguageDetectorBuilder::from_languages(&languages)
                    .with_minimum_relative_distance(MIN_RELATIVE_DISTANCE)
                    .with_preloaded_language_models()
                    .build()
            })),
        };
    }

    /// The language `text` is in, among the ones with a voice. `None` if it's unclear, if there
    /// aren't two languages to choose from, or while the models load.
    pub fn detect(&self, text: &str) -> Option<ArrayStr<2>> {
        match &self.detector {
            Detector::Ready(detector) => detector.detect_language_of(text).and_then(voice_language),
            Detector::None | Detector::Loading(_) => None,
        }
    }

    /// Whether [`Self::detect`] tells languages apart: when it does, a question it can't place
    /// is too short or ambiguous to be in any language in particular ("Positions.").
    pub fn is_ready(&self) -> bool {
        matches!(self.detector, Detector::Ready(_))
    }
}

/// What the model is told at the end of a question and after its tool results: the voice
/// speaks the answer in the language with `code`, whatever the
/// pilot, telemetry, the skill's examples or earlier answers are in.
#[cfg(test)]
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
            detector.detect("How are the tyres looking?"),
            Some(arrstr!("en"))
        );
        assert_eq!(
            detector.detect("¿Cuánto combustible me queda?"),
            Some(arrstr!("es"))
        );
        assert_eq!(detector.detect("cuándo paro"), Some(arrstr!("es")));

        // Nothing to choose between with a single voice
        let one = BTreeMap::from([(arrstr!("en"), Utf8PathBuf::from("en.onnx"))]);
        detector.update(rt, &one);
        assert_eq!(detector.detect("¿Cuánto combustible me queda?"), None);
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
