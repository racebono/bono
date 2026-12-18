//! Shared percentage volume slider helpers used by the Audio dropdown and Onboarding.

use crate::config::Setting;
use std::ops::RangeInclusive;

/// The loudest a volume goes: 150%, for voices too quiet over the simulator.
pub const MAX_VOLUME: f32 = 1.5;

/// A percentage within `range` (0 to 1 is 0 to 100%), `current` until it's set. Returns whether
/// it changed.
pub fn volume(
    ui: &mut egui::Ui,
    current: f32,
    setting: &mut Setting<f32>,
    range: RangeInclusive<f32>,
    name: &str,
    hover: &str,
) -> bool {
    setting.edit(current, |value| {
        ui.add(
            egui::Slider::new(value, range)
                .text(name)
                .custom_formatter(|value, _| format!("{:.0}%", value * 100.0))
                .custom_parser(|text| {
                    let text = text.trim().trim_end_matches('%').trim();
                    text.parse::<f64>().ok().map(|percent| percent / 100.0)
                }),
        )
        .on_hover_text(hover)
        .changed()
    })
}
