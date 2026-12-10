//! The engineer: how it talks on the radio.

use crate::{
    app::topbar::pick,
    config::{ArrayStr, Config, EngineerStyle, ModelProvider},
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

            let mut languages = (0..=whisper_rs::get_lang_max_id())
                .filter_map(|id| {
                    let code = ArrayStr::from_str(whisper_rs::get_lang_str(id)?)?;
                    let localized = language::ui_name(code);
                    let name = if localized == &*code {
                        let name = whisper_rs::get_lang_str_full(id).unwrap_or(&code);
                        let mut chars = name.chars();
                        chars
                            .next()
                            .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
                            .unwrap_or_default()
                    } else {
                        localized
                    };
                    Some((Some(code), name))
                })
                .collect::<Vec<_>>();
            languages.sort_by(|a, b| a.1.cmp(&b.1));
            languages.insert(0, (None, t!("engineer.detect_language").to_owned()));
            changed |= pick(
                ui,
                t!("engineer.heard_language"),
                *raw.heard_language(),
                &mut raw.heard_language,
                languages,
                |lang| {
                    lang.map(language::ui_name)
                        .unwrap_or_else(|| t!("engineer.detect_language").into())
                },
            )
            .on_hover_text(t!("engineer.heard_language_hover"))
            .changed();
            changed
        });
        config.maybe_update(|raw| {
            raw.corner_names.edit(*raw.corner_names(), |names| {
                ui.checkbox(names, t!("engineer.corner_names"))
                    .on_hover_text(t!("engineer.corner_names_hover"))
                    .changed()
            })
        });
        // Only Bono Cloud's engineer has a style and speaks up on its own
        if matches!(config.get().model.provider(), ModelProvider::BonoCloud) {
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
            config.maybe_update(|raw| {
                raw.proactive_commentary
                    .edit(*raw.proactive_commentary(), |on| {
                        ui.checkbox(on, t!("engineer.proactive_commentary"))
                            .on_hover_text(t!("engineer.proactive_commentary_hover"))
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
}
