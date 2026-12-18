//! The engineer: how it talks on the radio.

use crate::{
    app::topbar::{SETUP_COLOR, combo, section_header},
    config::{ArrayStr, Config, EngineerStyle, ModelProvider},
    language,
};
use bono_i18n::t;

#[derive(Default)]
pub struct EngineerTopbar;

impl EngineerTopbar {
    /// Renders the `Settings → Engineer` tab using `egui::ComboBox` pickers.
    pub fn update_modal(
        &mut self,
        ui: &mut egui::Ui,
        config: &mut Config,
        analyst_entitled: bool,
        heard_language_conflict: Option<&[ArrayStr<2>]>,
    ) {
        section_header(ui, t!("engineer.section_languages"));
        ui.add_space(2.0);
        config.maybe_update(|raw| {
            let mut spoken = vec![(None, t!("engineer.pilots_language").to_owned())];
            spoken.extend(
                raw.voices()
                    .keys()
                    .map(|&code| (Some(code), language::ui_name(code))),
            );
            combo(
                ui,
                "engineer_spoken_language",
                t!("engineer.spoken_language"),
                *raw.spoken_language(),
                &mut raw.spoken_language,
                spoken,
                |lang| match lang {
                    Some(code) => t!("spotter.no_voice", language = language::ui_name(*code)),
                    None => t!("engineer.pilots_language").into(),
                },
            )
            .on_hover_text(t!("engineer.spoken_language_hover"))
            .changed()
        });
        heard_language_combo(ui, "engineer_heard_language", config);

        if let Some(langs) = heard_language_conflict {
            show_heard_language_conflict(ui, langs);
        }

        ui.add_space(6.0);
        ui.separator();
        ui.add_space(4.0);
        section_header(ui, t!("engineer.section_behavior"));
        ui.add_space(2.0);
        config.maybe_update(|raw| {
            let name = |style: &EngineerStyle| match style {
                EngineerStyle::Spicy => t!("engineer.style_spicy"),
                EngineerStyle::Neutral => t!("engineer.style_neutral"),
            };
            combo(
                ui,
                "engineer_style",
                t!("engineer.style"),
                *raw.engineer_style(),
                &mut raw.engineer_style,
                [EngineerStyle::Spicy, EngineerStyle::Neutral].map(|s| (s, name(&s).to_owned())),
                |style| name(style).into(),
            )
            .on_hover_text(t!("engineer.style_hover"))
            .changed()
        });
        behavior_toggles(ui, config, analyst_entitled);
    }
}

/// Renders the `Heard language` `egui::ComboBox` over `language::SUPPORTED` inside modal panels
/// (used in both `Settings → Engineer` and `Settings → Speech & Voices`).
pub(super) fn heard_language_combo(ui: &mut egui::Ui, id: &str, config: &mut Config) {
    config.maybe_update(|raw| {
        combo(
            ui,
            id,
            t!("engineer.heard_language"),
            *raw.heard_language(),
            &mut raw.heard_language,
            heard_language_options(),
            |lang| {
                lang.map(language::ui_name)
                    .unwrap_or_else(|| t!("engineer.detect_language").into())
            },
        )
        .on_hover_text(t!("engineer.heard_language_hover"))
        .changed()
    });
}

fn show_heard_language_conflict(ui: &mut egui::Ui, langs: &[ArrayStr<2>]) {
    let languages = langs
        .iter()
        .map(|&code| language::ui_name(code))
        .collect::<Vec<_>>()
        .join(", ");
    ui.horizontal_wrapped(|ui| {
        ui.label(egui::RichText::new(egui_phosphor::bold::WARNING).color(SETUP_COLOR));
        ui.label(t!("engineer.heard_language_conflict", languages = languages));
    });
}

fn behavior_toggles(ui: &mut egui::Ui, config: &mut Config, analyst_entitled: bool) {
    config.maybe_update(|raw| {
        raw.proactive_commentary
            .edit(*raw.proactive_commentary(), |on| {
                ui.checkbox(on, t!("engineer.proactive_commentary"))
                    .on_hover_text(t!("engineer.proactive_commentary_hover"))
                    .changed()
            })
    });
    // Only Bono Cloud's Hard engineer names corners
    if matches!(config.get().model.provider(), ModelProvider::BonoCloud) {
        config.maybe_update(|raw| {
            raw.corner_names.edit(*raw.corner_names(), |names| {
                ui.checkbox(names, t!("engineer.corner_names"))
                    .on_hover_text(t!("engineer.corner_names_hover"))
                    .changed()
            })
        });
    }
    if analyst_entitled {
        config.maybe_update(|raw| {
            raw.race_analyst.edit(*raw.race_analyst(), |on| {
                ui.checkbox(on, t!("engineer.race_analyst"))
                    .on_hover_text(t!("engineer.race_analyst_hover"))
                    .changed()
            })
        });
        // Only the race analyst's stops are prepared
        let analyst_on = *config.get().race_analyst();
        config.maybe_update(|raw| {
            raw.auto_prepare_pit_stops
                .edit(*raw.auto_prepare_pit_stops(), |on| {
                    ui.add_enabled(
                        analyst_on,
                        egui::Checkbox::new(on, t!("engineer.auto_prepare_pit_stops")),
                    )
                    .on_hover_text(t!("engineer.auto_prepare_pit_stops_hover"))
                    .changed()
                })
        });
    }
}

fn heard_language_options() -> Vec<(Option<ArrayStr<2>>, String)> {
    let mut languages = language::SUPPORTED
        .iter()
        .filter_map(|entry| {
            let code = ArrayStr::from_str(entry.code)?;
            Some((Some(code), language::ui_name(code)))
        })
        .collect::<Vec<_>>();
    languages.sort_by(|a, b| a.1.cmp(&b.1));
    languages.insert(0, (None, t!("engineer.detect_language").to_owned()));
    languages
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::topbar::audio::{
            ModelFiles,
            stt::Stt,
        },
        arrstr,
        config::RawConfig,
    };
    use camino::Utf8Path;
    use std::sync::Arc;

    #[test]
    fn heard_language_options_lists_only_supported_languages() {
        let options = heard_language_options();
        assert_eq!(options.len(), language::SUPPORTED.len() + 1);
        assert_eq!(options[0].0, None);
        assert!(options.iter().any(|(code, _)| *code == Some(arrstr!("ja"))));
        assert!(!options.iter().any(|(code, _)| *code == Some(arrstr!("ca"))));
        assert!(!options.iter().any(|(code, _)| *code == Some(arrstr!("no"))));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn heard_language_conflict_includes_pending_voice_downloads() {
        let dir = tempfile::tempdir().unwrap();
        let pref = Arc::from(Utf8Path::from_path(dir.path()).unwrap());
        let stt = Stt::new(&pref, reqwest::Client::new(), None, ModelFiles::new());
        let raw = RawConfig::default();

        // No installed voices, no downloads -> no conflict
        assert_eq!(stt.heard_language_conflict(&raw, &[]), None);

        // Pending incompatible downloads alone (nothing installed yet) still report both languages
        assert_eq!(
            stt.heard_language_conflict(&raw, &[arrstr!("es"), arrstr!("ja")]),
            Some(vec![arrstr!("es"), arrstr!("ja")])
        );

        // Installed Spanish + pending Japanese reports both languages
        let raw: RawConfig = serde_json::from_str(r#"{"voices":{"es":"es.onnx"}}"#).unwrap();
        assert_eq!(
            stt.heard_language_conflict(&raw, &[arrstr!("ja")]),
            Some(vec![arrstr!("es"), arrstr!("ja")])
        );

        // Compatible pair (English + Japanese) has no conflict
        let raw: RawConfig = serde_json::from_str(r#"{"voices":{"en":"en.onnx"}}"#).unwrap();
        assert_eq!(stt.heard_language_conflict(&raw, &[arrstr!("ja")]), None);

        // Fixing heard_language resolves any conflict
        let mut raw: RawConfig =
            serde_json::from_str(r#"{"voices":{"es":"es.onnx","ja":"ja.onnx"}}"#).unwrap();
        raw.heard_language.set(Some(arrstr!("ja")));
        assert_eq!(stt.heard_language_conflict(&raw, &[]), None);
    }
}
