//! Shared settings controls used by both `SettingsWindow` (`General` tab) and `Onboarding`.

use crate::{
    app::Subsystems,
    button::ConfigButton,
    config::{Config, RawConfig},
    error, guid_to_str,
    task::LocalTask,
};
use bono_i18n::{locales, t};
use egui::IntoAtoms;
use tokio::runtime::Handle;

/// How the talk button works: held, or pressed to start and to stop.
pub fn talk_options(ui: &mut egui::Ui, config: &Config) {
    config.maybe_update(|raw| {
        raw.talk_toggle.edit(*raw.talk_toggle(), |on| {
            ui.checkbox(on, t!("settings.talk_toggle"))
                .on_hover_text(t!("settings.talk_toggle_hover"))
                .changed()
        })
    });

    // Let go of, the button itself tells the pilot the microphone closed
    if !*config.get().talk_toggle() {
        return;
    }
    ui.indent("talk close beep", |ui| {
        config.maybe_update(|raw| {
            raw.talk_close_beep.edit(*raw.talk_close_beep(), |on| {
                ui.checkbox(on, t!("settings.talk_close_beep"))
                    .on_hover_text(t!("settings.talk_close_beep_hover"))
                    .changed()
            })
        })
    });
}

/// A button as the pilot reads it: the key, or the joystick's button.
pub fn button_name(button: Option<ConfigButton>) -> String {
    match button {
        Some(ConfigButton::Key(key)) => t!("settings.key", key = key.name()),
        Some(ConfigButton::Joystick { guid, button }) => t!(
            "settings.joystick_button",
            button = button,
            device = guid_to_str(&guid)
        ),
        None => t!("settings.disabled").to_owned(),
    }
}

/// Whether `locale` is the one picked, `current`: `en-US` is English's when there's only `en`.
pub(in crate::app) fn picked(current: &str, locale: &str) -> bool {
    current == locale
        || (!locales!().contains(&current) && current.split('-').next() == Some(locale))
}

/// Every language the app is in, to pick one. Returns whether the pick changed.
pub fn languages(ui: &mut egui::Ui, raw: &mut RawConfig) -> bool {
    let current = raw.locale().clone();
    let mut changed = false;
    for locale in locales!() {
        let option = ui.selectable_label(picked(&current, locale), t!("language_name": locale));
        if option.clicked() && !picked(&current, locale) {
            changed |= raw.set_locale(locale);
        }
    }
    changed
}

/// A button that, clicked, waits for the next button pressed (a key, or a joystick's) to bind it.
#[derive(Default)]
pub struct ChangeButton {
    waiting: Option<LocalTask<anyhow::Result<ConfigButton>>>,
}

impl ChangeButton {
    /// Whether it's waiting for a press.
    pub fn is_waiting(&self) -> bool {
        self.waiting.is_some()
    }

    /// Stops waiting for a press.
    pub fn cancel(&mut self) {
        self.waiting = None;
    }

    #[cfg(test)]
    pub(in crate::app) fn set_waiting_for_test(&mut self) {
        self.waiting = Some(LocalTask::spawn_local(std::future::pending()));
    }

    /// `pending` until clicked, then `working` until a button is pressed (clicking it again
    /// stops waiting). Returns the button pressed.
    pub fn update<'a>(
        &mut self,
        rt: &Handle,
        ss: &Subsystems,
        ui: &mut egui::Ui,
        pending: impl IntoAtoms<'a>,
        working: impl IntoAtoms<'a>,
    ) -> Option<ConfigButton> {
        if let Some(ref mut waiting) = self.waiting {
            if ui.button(working).clicked() {
                self.waiting = None;
                return None;
            }

            let result = waiting.update(rt)?;
            self.waiting = None;
            // The "Press a button..." label already drew in this pass; repaint immediately
            // so the newly bound button replaces it on the next frame.
            ui.ctx().request_repaint();
            match result {
                Ok(button) => return Some(button),
                Err(e) => error(t!("error.title"), e),
            }
        }

        if ui.button(pending).clicked() {
            let ss = ss.clone();
            self.waiting = Some(LocalTask::spawn_local(async move {
                Ok(ss.next_button().await?.to_config(&ss.joystick)?)
            }));
        }

        return None;
    }
}
