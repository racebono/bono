//! The spotter: whether it calls at all, which sessions and callout families are active, and in
//! which language.

use crate::{
    app::topbar::{pick, section_header},
    config::{Config, Setting},
    language,
};
use bono_i18n::t;

#[derive(Default)]
pub struct SpotterTopbar;

impl SpotterTopbar {
    pub fn update(&mut self, ui: &mut egui::Ui, config: &mut Config) {
        config.maybe_update(|raw| {
            let spotter = &mut raw.spotter;
            let mut changed = toggle(
                ui,
                *spotter.enabled(),
                &mut spotter.enabled,
                t!("spotter.enabled"),
                t!("spotter.enabled_hover"),
            );
            ui.separator();

            // Any language with a voice (the calls are in English without one)
            let mut options = vec![(None, t!("spotter.pilots_language").to_owned())];
            options.extend(
                raw.voices()
                    .keys()
                    .map(|&code| (Some(code), language::ui_name(code))),
            );

            let spotter = &mut raw.spotter;
            ui.add_enabled_ui(*spotter.enabled(), |ui| {
                section_header(ui, t!("spotter.section_sessions"));
                changed |= toggle(
                    ui,
                    *spotter.qualifying(),
                    &mut spotter.qualifying,
                    t!("spotter.qualifying"),
                    t!("spotter.qualifying_hover"),
                );
                // Said even when it's otherwise quiet in qualifying
                changed |= toggle(
                    ui,
                    *spotter.qualifying_lap_times(),
                    &mut spotter.qualifying_lap_times,
                    t!("spotter.qualifying_lap_times"),
                    t!("spotter.qualifying_lap_times_hover"),
                );

                ui.add_space(4.0);
                section_header(ui, t!("spotter.section_traffic"));
                changed |= toggle(
                    ui,
                    *spotter.traffic(),
                    &mut spotter.traffic,
                    t!("spotter.traffic"),
                    t!("spotter.traffic_hover"),
                );
                changed |= toggle(
                    ui,
                    *spotter.gap_behind(),
                    &mut spotter.gap_behind,
                    t!("spotter.gap_behind"),
                    t!("spotter.gap_behind_hover"),
                );
                changed |= toggle(
                    ui,
                    *spotter.race_starts(),
                    &mut spotter.race_starts,
                    t!("spotter.race_starts"),
                    t!("spotter.race_starts_hover"),
                );

                ui.add_space(4.0);
                section_header(ui, t!("spotter.section_flags"));
                changed |= toggle(
                    ui,
                    *spotter.full_course_yellow(),
                    &mut spotter.full_course_yellow,
                    t!("spotter.full_course_yellow"),
                    t!("spotter.full_course_yellow_hover"),
                );
                changed |= toggle(
                    ui,
                    *spotter.yellow_flags(),
                    &mut spotter.yellow_flags,
                    t!("spotter.yellow_flags"),
                    t!("spotter.yellow_flags_hover"),
                );
                changed |= toggle(
                    ui,
                    *spotter.blue_flags(),
                    &mut spotter.blue_flags,
                    t!("spotter.blue_flags"),
                    t!("spotter.blue_flags_hover"),
                );
                changed |= toggle(
                    ui,
                    *spotter.penalties(),
                    &mut spotter.penalties,
                    t!("spotter.penalties"),
                    t!("spotter.penalties_hover"),
                );
                changed |= toggle(
                    ui,
                    *spotter.lap_invalidated(),
                    &mut spotter.lap_invalidated,
                    t!("spotter.lap_invalidated"),
                    t!("spotter.lap_invalidated_hover"),
                );

                ui.add_space(4.0);
                section_header(ui, t!("spotter.section_car_track"));
                changed |= toggle(
                    ui,
                    *spotter.pit_limiter(),
                    &mut spotter.pit_limiter,
                    t!("spotter.pit_limiter"),
                    t!("spotter.pit_limiter_hover"),
                );
                changed |= toggle(
                    ui,
                    *spotter.car_damage(),
                    &mut spotter.car_damage,
                    t!("spotter.car_damage"),
                    t!("spotter.car_damage_hover"),
                );
                changed |= toggle(
                    ui,
                    *spotter.weather(),
                    &mut spotter.weather,
                    t!("spotter.weather"),
                    t!("spotter.weather_hover"),
                );

                ui.separator();
                changed |= pick(
                    ui,
                    t!("language"),
                    *spotter.language(),
                    &mut spotter.language,
                    options,
                    |language| match language {
                        Some(code) => {
                            t!("spotter.no_voice", language = language::ui_name(*code))
                        }
                        None => t!("spotter.pilots_language").into(),
                    },
                )
                .on_hover_text(t!("spotter.language_hover"))
                .changed();
            });
            changed
        });
    }
}

fn toggle(
    ui: &mut egui::Ui,
    current: bool,
    setting: &mut Setting<bool>,
    label: &str,
    hover: &str,
) -> bool {
    setting.edit(current, |on| ui.checkbox(on, label).on_hover_text(hover).changed())
}
