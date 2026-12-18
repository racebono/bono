//! Which speech to text engine hears the pilot: Parakeet v3 (22 European languages) or
//! SenseVoiceSmall (English, Japanese, Chinese, Korean), both running on the CPU so the simulator
//! loses no GPU frames.

use crate::{
    config::ArrayStr,
    language::{self, SttSupport},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    Parakeet,
    SenseVoice,
}

/// Why an engine is wanted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Why {
    /// One engine hears every language in use (and can tell them apart if there are several).
    Known(Vec<ArrayStr<2>>),
    /// Multiple languages in use cannot be auto-detected together (either they span Parakeet and
    /// SenseVoice, or Parakeet needs `lingua` to tell them apart and one isn't built in). The
    /// returned engine is the deterministic fallback covering the most installed languages.
    NeedsHeardLanguage(Vec<ArrayStr<2>>),
}

/// What automatic engine selection uses on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Used {
    Engine(Engine),
    /// Not known yet: what's loaded stays
    Wait,
    /// No engine is on disk
    Nothing,
}

/// Whether `engine` can transcribe `code`.
pub fn engine_hears(engine: Engine, code: ArrayStr<2>) -> bool {
    let Some(lang) = language::supported(code) else {
        return false;
    };
    match (engine, lang.stt) {
        (Engine::Parakeet, SttSupport::Parakeet | SttSupport::Both) => true,
        (Engine::SenseVoice, SttSupport::SenseVoice | SttSupport::Both) => true,
        _ => false,
    }
}

/// The engine wanted to hear the pilot, and why. `voices`: the languages with a voice, or getting
/// one. `app`: the app's language.
pub fn wanted(heard: Option<ArrayStr<2>>, voices: &[ArrayStr<2>], app: ArrayStr<2>) -> (Engine, Why) {
    let languages = in_use(heard, voices, app);
    if languages.len() <= 1 {
        let engine = match languages.first().copied() {
            Some(lang)
                if !engine_hears(Engine::Parakeet, lang)
                    && engine_hears(Engine::SenseVoice, lang) =>
            {
                Engine::SenseVoice
            }
            _ => Engine::Parakeet,
        };
        return (engine, Why::Known(languages));
    }

    // SenseVoice natively emits language tags for all four of its languages (en, ja, zh, ko).
    if languages
        .iter()
        .all(|&lang| engine_hears(Engine::SenseVoice, lang))
    {
        return (Engine::SenseVoice, Why::Known(languages));
    }

    // Parakeet covers the 22 European languages; multiple languages need `lingua` to distinguish.
    if languages
        .iter()
        .all(|&lang| engine_hears(Engine::Parakeet, lang))
    {
        let why = if languages.iter().all(|&lang| language::told_apart(lang)) {
            Why::Known(languages)
        } else {
            Why::NeedsHeardLanguage(languages)
        };
        return (Engine::Parakeet, why);
    }

    // Cross-engine mix (e.g. es + ja): pick the engine covering more languages (tie -> Parakeet).
    let parakeet_count = languages
        .iter()
        .filter(|&&lang| engine_hears(Engine::Parakeet, lang))
        .count();
    let sensevoice_count = languages
        .iter()
        .filter(|&&lang| engine_hears(Engine::SenseVoice, lang))
        .count();
    let fallback = if sensevoice_count > parakeet_count {
        Engine::SenseVoice
    } else {
        Engine::Parakeet
    };
    (fallback, Why::NeedsHeardLanguage(languages))
}

/// The languages the pilot is heard in: the Heard language, or else those with a voice, or else the
/// app's.
pub fn in_use(heard: Option<ArrayStr<2>>, voices: &[ArrayStr<2>], app: ArrayStr<2>) -> Vec<ArrayStr<2>> {
    match heard {
        Some(heard) => vec![heard],
        None if voices.is_empty() => vec![app],
        None => voices.to_vec(),
    }
}

/// The engine used, from the one wanted and whether each one's files are on disk (`None`: not
/// checked yet). The other one hears until the wanted one is there.
pub fn used(wanted: Engine, parakeet: Option<bool>, sensevoice: Option<bool>) -> Used {
    let (other, wanted_on_disk, other_on_disk) = match wanted {
        Engine::Parakeet => (Engine::SenseVoice, parakeet, sensevoice),
        Engine::SenseVoice => (Engine::Parakeet, sensevoice, parakeet),
    };
    match (wanted_on_disk, other_on_disk) {
        (Some(true), _) => Used::Engine(wanted),
        (Some(false), Some(true)) => Used::Engine(other),
        (Some(false), Some(false)) => Used::Nothing,
        (None, _) | (Some(false), None) => Used::Wait,
    }
}

/// What the menu says about speech to text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Note {
    Using(Engine, Why),
    /// The one wanted isn't on disk. `used`: the one that hears meanwhile, if any
    Missing {
        wanted: Engine,
        used: Option<Engine>,
        why: Why,
    },
    /// It's on disk, but couldn't be loaded
    Failed(Engine),
}

/// `wanted`: from [`wanted`]. `used`: the engine in use, and `failed`: whether it couldn't be loaded.
pub fn note(wanted: (Engine, Why), used: Option<Engine>, failed: bool) -> Note {
    let (wanted, why) = wanted;
    match used {
        Some(used) if failed => Note::Failed(used),
        Some(used) if used == wanted => Note::Using(used, why),
        used => Note::Missing { wanted, used, why },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arrstr;

    const EN: ArrayStr<2> = arrstr!("en");
    const ES: ArrayStr<2> = arrstr!("es");
    const FR: ArrayStr<2> = arrstr!("fr");
    const PL: ArrayStr<2> = arrstr!("pl");
    const JA: ArrayStr<2> = arrstr!("ja");
    const ZH: ArrayStr<2> = arrstr!("zh");
    const KO: ArrayStr<2> = arrstr!("ko");

    #[test]
    fn single_language_picks_matching_engine() {
        assert_eq!(
            wanted(None, &[EN], EN),
            (Engine::Parakeet, Why::Known(vec![EN]))
        );
        assert_eq!(
            wanted(None, &[ES], EN),
            (Engine::Parakeet, Why::Known(vec![ES]))
        );
        assert_eq!(
            wanted(None, &[PL], EN),
            (Engine::Parakeet, Why::Known(vec![PL]))
        );
        assert_eq!(
            wanted(None, &[JA], EN),
            (Engine::SenseVoice, Why::Known(vec![JA]))
        );
        assert_eq!(
            wanted(None, &[ZH], EN),
            (Engine::SenseVoice, Why::Known(vec![ZH]))
        );
        assert_eq!(
            wanted(None, &[KO], EN),
            (Engine::SenseVoice, Why::Known(vec![KO]))
        );
        assert_eq!(
            wanted(Some(JA), &[ES, FR], EN),
            (Engine::SenseVoice, Why::Known(vec![JA]))
        );
        // App language fallback when no voices are installed
        assert_eq!(
            wanted(None, &[], ES),
            (Engine::Parakeet, Why::Known(vec![ES]))
        );
    }

    #[test]
    fn compatible_bilingual_sets_use_single_engine() {
        assert_eq!(
            wanted(None, &[EN, JA], EN),
            (Engine::SenseVoice, Why::Known(vec![EN, JA]))
        );
        assert_eq!(
            wanted(None, &[EN, JA, ZH, KO], EN),
            (Engine::SenseVoice, Why::Known(vec![EN, JA, ZH, KO]))
        );
        assert_eq!(
            wanted(None, &[EN, ES, FR], EN),
            (Engine::Parakeet, Why::Known(vec![EN, ES, FR]))
        );
    }

    #[test]
    fn incompatible_mixes_request_heard_language_with_deterministic_fallback() {
        // Cross-engine: es + ja -> 1 vs 1, tie breaks to Parakeet
        assert_eq!(
            wanted(None, &[ES, JA], EN),
            (Engine::Parakeet, Why::NeedsHeardLanguage(vec![ES, JA]))
        );
        // Cross-engine: es + ja + ko -> SenseVoice covers 2 vs Parakeet 1
        assert_eq!(
            wanted(None, &[ES, JA, KO], EN),
            (
                Engine::SenseVoice,
                Why::NeedsHeardLanguage(vec![ES, JA, KO])
            )
        );
        // Non-lingua Parakeet pair in default build
        #[cfg(not(feature = "all-languages"))]
        assert_eq!(
            wanted(None, &[EN, PL], EN),
            (Engine::Parakeet, Why::NeedsHeardLanguage(vec![EN, PL]))
        );
        // Fixed heard language clears the conflict
        assert_eq!(
            wanted(Some(JA), &[ES, JA], EN),
            (Engine::SenseVoice, Why::Known(vec![JA]))
        );
    }

    #[test]
    fn engine_hears_matches_supported_catalog() {
        for lang in language::SUPPORTED {
            let code = ArrayStr::from_str(lang.code).unwrap();
            let p = engine_hears(Engine::Parakeet, code);
            let s = engine_hears(Engine::SenseVoice, code);
            match lang.stt {
                language::SttSupport::Parakeet => assert!(p && !s, "{}", lang.code),
                language::SttSupport::SenseVoice => assert!(!p && s, "{}", lang.code),
                language::SttSupport::Both => assert!(p && s, "{}", lang.code),
            }
        }
        assert!(!engine_hears(Engine::Parakeet, arrstr!("ca")));
        assert!(!engine_hears(Engine::SenseVoice, arrstr!("ca")));
    }

    #[test]
    fn the_other_engine_is_used_until_the_wanted_one_is_there() {
        use Engine::*;
        assert_eq!(
            used(Parakeet, Some(true), Some(false)),
            Used::Engine(Parakeet)
        );
        assert_eq!(used(Parakeet, Some(true), None), Used::Engine(Parakeet));
        assert_eq!(
            used(Parakeet, Some(false), Some(true)),
            Used::Engine(SenseVoice)
        );
        assert_eq!(
            used(SenseVoice, Some(true), Some(false)),
            Used::Engine(Parakeet)
        );
        assert_eq!(used(SenseVoice, Some(false), Some(false)), Used::Nothing);
        assert_eq!(used(Parakeet, None, Some(true)), Used::Wait);
        assert_eq!(used(Parakeet, Some(false), None), Used::Wait);
    }

    #[test]
    fn note_reports_failed_first_then_using_or_missing() {
        let wanted_ja = wanted(Some(JA), &[ES], EN);
        assert_eq!(
            note(wanted_ja.clone(), Some(Engine::Parakeet), true),
            Note::Failed(Engine::Parakeet)
        );
        assert_eq!(
            note(wanted_ja.clone(), Some(Engine::SenseVoice), false),
            Note::Using(Engine::SenseVoice, Why::Known(vec![JA]))
        );
        assert_eq!(
            note(wanted_ja, Some(Engine::Parakeet), false),
            Note::Missing {
                wanted: Engine::SenseVoice,
                used: Some(Engine::Parakeet),
                why: Why::Known(vec![JA]),
            }
        );
    }
}
