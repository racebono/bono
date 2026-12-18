//! The engineer: how it talks on the radio.

use crate::{
    app::topbar::{
        SETUP_COLOR,
        audio::{
            app_language,
            engine::{self, Why},
        },
        combo, pick, section_header,
    },
    config::{ArrayStr, Config, EngineerStyle, ModelProvider, RawConfig},
    language,
};
use bono_i18n::t;

#[derive(Default)]
pub struct EngineerTopbar;

impl EngineerTopbar {
    /// `analyst_entitled`: whether the signed-in account may use the race analyst, which shows its
    /// toggle
    pub fn update(&mut self, ui: &mut egui::Ui, config: &mut Config, analyst_entitled: bool) {
        config.maybe_update(|raw| {
            let mut spoken = vec![(None, t!("engineer.pilots_language").to_owned())];
            spoken.extend(
                raw.voices()
                    .keys()
                    .map(|&code| (Some(code), language::ui_name(code))),
            );
            let mut changed = pick(
                ui,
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
            .changed();

            changed |= pick(
                ui,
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
            .changed();
            changed
        });
        if let Some(langs) = heard_language_conflict(&config.get()) {
            show_heard_language_conflict(ui, &langs);
        }
        config.maybe_update(|raw| {
            let name = |style: &EngineerStyle| match style {
                EngineerStyle::Spicy => t!("engineer.style_spicy"),
                EngineerStyle::Neutral => t!("engineer.style_neutral"),
            };
            pick(
                ui,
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

    /// Renders the `Settings → Engineer` tab using `egui::ComboBox` pickers.
    pub fn update_modal(
        &mut self,
        ui: &mut egui::Ui,
        config: &mut Config,
        analyst_entitled: bool,
        needs_heard_language: bool,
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

        if let Some(langs) = heard_language_conflict(&config.get()) {
            show_heard_language_conflict(ui, &langs);
        } else if needs_heard_language {
            let langs: Vec<_> = config.get().voices().keys().copied().collect();
            if !langs.is_empty() {
                show_heard_language_conflict(ui, &langs);
            }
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

fn heard_language_conflict(raw: &RawConfig) -> Option<Vec<ArrayStr<2>>> {
    let voices = raw.voices().keys().copied().collect::<Vec<_>>();
    heard_language_conflict_for(*raw.heard_language(), &voices, app_language(raw.locale()))
}

fn heard_language_conflict_for(
    heard: Option<ArrayStr<2>>,
    voices: &[ArrayStr<2>],
    app: ArrayStr<2>,
) -> Option<Vec<ArrayStr<2>>> {
    if heard.is_some() {
        return None;
    }
    match engine::wanted(None, voices, app).1 {
        Why::NeedsHeardLanguage(langs) => Some(langs),
        Why::Known(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arrstr;

    #[test]
    fn heard_language_options_lists_only_supported_languages() {
        let options = heard_language_options();
        assert_eq!(options.len(), language::SUPPORTED.len() + 1);
        assert_eq!(options[0].0, None);
        assert!(options.iter().any(|(code, _)| *code == Some(arrstr!("ja"))));
        assert!(!options.iter().any(|(code, _)| *code == Some(arrstr!("ca"))));
        assert!(!options.iter().any(|(code, _)| *code == Some(arrstr!("no"))));
    }

    #[test]
    fn heard_language_conflict_detects_incompatible_voices() {
        let mut raw = crate::config::RawConfig::default();
        assert_eq!(heard_language_conflict(&raw), None);
        // Simulate Spanish + Japanese voices installed without a fixed heard language
        let voices = vec![arrstr!("es"), arrstr!("ja")];
        assert_eq!(
            heard_language_conflict_for(None, &voices, arrstr!("en")),
            Some(vec![arrstr!("es"), arrstr!("ja")])
        );
        // English + Japanese is compatible (SenseVoice)
        assert_eq!(
            heard_language_conflict_for(None, &[arrstr!("en"), arrstr!("ja")], arrstr!("en")),
            None
        );
        // Picking a heard language resolves the conflict
        raw.heard_language.set(Some(arrstr!("ja")));
        assert_eq!(
            heard_language_conflict_for(*raw.heard_language(), &voices, arrstr!("en")),
            None
        );
    }
}
