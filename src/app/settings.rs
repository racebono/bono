//! Tabbed Settings modal window (`General`, `Speech & Voices`, `Engineer`, `Provider`, `Account`,
//! `Updates`).

use crate::{
    account::Account,
    app::{
        Subsystems,
        topbar::{
            Topbar,
            audio::SpeechBrowserState,
            section_header,
            settings::{ChangeButton, button_name, picked, talk_options},
            setup_label,
            update::READY_COLOR,
        },
    },
    button::ConfigButton,
    config::Config,
    engineer::Engineer,
    recordings::RecordingsManager,
    synthesizer::Synthesizer,
};
use bono_i18n::{locales, t};
use egui::{Atoms, IntoAtoms};
use tokio::runtime::Handle;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsTab {
    #[default]
    General,
    SpeechAndVoices,
    Engineer,
    Provider,
    Account,
    Updates,
}

impl SettingsTab {
    const ALL: [Self; 6] = [
        Self::General,
        Self::SpeechAndVoices,
        Self::Engineer,
        Self::Provider,
        Self::Account,
        Self::Updates,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::General => t!("settings.tab_general"),
            Self::SpeechAndVoices => t!("settings.tab_speech"),
            Self::Engineer => t!("settings.tab_engineer"),
            Self::Provider => t!("settings.tab_provider"),
            Self::Account => t!("settings.tab_account"),
            Self::Updates => t!("settings.tab_updates"),
        }
    }
}

/// Launcher actions returned by `SettingsWindow::update` when the pilot opens a dedicated modal.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct SettingsAction {
    pub open_recordings: bool,
    pub open_guide: bool,
}

#[derive(Default)]
pub struct SettingsWindow {
    open: bool,
    tab: SettingsTab,
    talk_button: ChangeButton,
    session_button: ChangeButton,
    speech_browser: SpeechBrowserState,
}

impl SettingsWindow {
    /// Toggles the Settings modal open/closed, remembering the last active tab.
    pub fn open_toggle(&mut self) {
        if self.open {
            self.close();
        } else {
            self.open = true;
        }
    }

    /// Opens the Settings modal directly to `tab`.
    pub fn open_tab(&mut self, tab: SettingsTab) {
        self.open = true;
        self.select_tab(tab);
    }

    /// Closes the Settings modal and cancels any pending button capture.
    pub fn close(&mut self) {
        self.open = false;
        self.cancel_buttons();
    }

    /// Switches to `tab`, cancelling any pending button capture when leaving `General`.
    pub fn select_tab(&mut self, tab: SettingsTab) {
        if tab != SettingsTab::General {
            self.cancel_buttons();
        }
        self.tab = tab;
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Whether the `Speech & Voices` tab is currently open (combined with window visibility by
    /// `AppState::tick_background` to drive fast model/voice disk polling).
    pub fn is_speech_tab_open(&self) -> bool {
        self.open && self.tab == SettingsTab::SpeechAndVoices
    }

    /// Whether a button rebind inside `General` is waiting for a key or joystick press.
    pub fn changing_button(&self) -> bool {
        self.talk_button.is_waiting() || self.session_button.is_waiting()
    }

    /// Cancels any pending button capture when the window is hidden/minimized while keeping the
    /// modal open across restore.
    pub fn window_hidden(&mut self) {
        self.cancel_buttons();
    }

    /// Compact state key for `UiSnapshot` on-demand repaint detection.
    pub fn ui_state_key(&self) -> (bool, SettingsTab, bool) {
        (self.open, self.tab, self.changing_button())
    }

    #[cfg(test)]
    pub fn tab(&self) -> SettingsTab {
        self.tab
    }

    fn cancel_buttons(&mut self) {
        self.talk_button.cancel();
        self.session_button.cancel();
    }

    fn apply_launcher_action(&mut self, action: SettingsAction) {
        if action.open_recordings || action.open_guide {
            self.close();
        }
    }

    /// Renders the tabbed Settings modal when open and returns any modal-launcher actions.
    #[allow(clippy::too_many_arguments)]
    pub fn update(
        &mut self,
        rt: &Handle,
        ss: &Subsystems,
        ctx: &egui::Context,
        config: &mut Config,
        topbar: &mut Topbar,
        synth: &mut Synthesizer,
        engineer: &Engineer,
        account: Option<&Account>,
        recordings: Option<&RecordingsManager>,
    ) -> SettingsAction {
        if !self.open {
            return SettingsAction::default();
        }

        // Captured before drawing so pressing Escape to complete a key rebind on this frame
        // does not also trigger `modal.should_close()`.
        let was_changing_button = self.changing_button();

        let general_setup = config.get().talk_button().is_none()
            || recordings.is_some_and(RecordingsManager::is_root_unavailable);
        let speech_setup = topbar.audio.speech_needs_setup(config, synth);
        let provider_setup = topbar.provider.needs_setup(rt, config);
        let update_ready = topbar.update.ready();

        let mut close_clicked = false;
        let mut selected_tab = None;
        let mut action = SettingsAction::default();

        let modal = egui::Modal::new(egui::Id::new("settings")).show(ctx, |ui| {
            let content = ctx.content_rect();
            let modal_width = (content.width() - 32.0).clamp(520.0, 760.0);
            let body_height = (content.height() - 120.0).clamp(260.0, 520.0);
            ui.set_width(modal_width);

            // Title bar
            ui.horizontal(|ui| {
                ui.heading(t!("settings"));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(egui::Button::new(egui_phosphor::bold::X).frame(false))
                        .clicked()
                    {
                        close_clicked = true;
                    }
                });
            });
            ui.separator();

            let em = ui.text_style_height(&egui::TextStyle::Body);
            let rail_width = (em * 10.5).clamp(145.0, 210.0).min(modal_width * 0.34);

            ui.horizontal_top(|ui| {
                // Left tab rail
                ui.allocate_ui_with_layout(
                    egui::vec2(rail_width, body_height),
                    egui::Layout::top_down_justified(egui::Align::LEFT),
                    |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("settings-tab-rail")
                            .max_height(body_height)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                for tab in SettingsTab::ALL {
                                    let atoms = tab_label(
                                        tab,
                                        general_setup,
                                        speech_setup,
                                        provider_setup,
                                        update_ready,
                                    );
                                    if ui.selectable_label(self.tab == tab, atoms).clicked() {
                                        selected_tab = Some(tab);
                                    }
                                }
                            });
                    },
                );

                ui.separator();

                // Right scrollable content pane
                ui.vertical(|ui| {
                    ui.set_min_height(body_height);
                    egui::ScrollArea::vertical()
                        .id_salt(("settings-tab", self.tab as u8))
                        .max_height(body_height)
                        .auto_shrink([false, false])
                        .show(ui, |ui| match self.tab {
                            SettingsTab::General => {
                                action = self.general_tab(rt, ss, ui, config, recordings);
                            }
                            SettingsTab::SpeechAndVoices => {
                                topbar.audio.update_speech_tab(
                                    rt,
                                    ui,
                                    config,
                                    synth,
                                    &mut self.speech_browser,
                                );
                            }
                            SettingsTab::Engineer => {
                                let conflict = topbar.audio.heard_language_conflict(config);
                                topbar.engineer.update_modal(
                                    ui,
                                    config,
                                    engineer.analyst_entitled(),
                                    conflict.as_deref(),
                                );
                            }
                            SettingsTab::Provider => {
                                topbar.provider.update_modal(rt, ui, config);
                            }
                            SettingsTab::Account => {
                                topbar.account.update_modal(ui, account);
                            }
                            SettingsTab::Updates => {
                                topbar.update.update_modal(ui);
                            }
                        });
                });
            });
        });

        if let Some(tab) = selected_tab {
            self.select_tab(tab);
        }
        self.apply_launcher_action(action);
        if self.open
            && should_close_modal(
                close_clicked,
                modal.should_close(),
                was_changing_button || self.changing_button(),
            )
        {
            self.close();
        }
        action
    }

    fn general_tab(
        &mut self,
        rt: &Handle,
        ss: &Subsystems,
        ui: &mut egui::Ui,
        config: &mut Config,
        recordings: Option<&RecordingsManager>,
    ) -> SettingsAction {
        let (talk, session) = {
            let config = config.get();
            (
                config.talk_button().clone(),
                config.session_button().clone(),
            )
        };
        let button_label =
            |pre: &str, val: Option<ConfigButton>| format!("{pre}: {}", button_name(val));

        section_header(ui, t!("settings.section_controls"));
        ui.add_space(2.0);
        let next_talk = self.talk_button.update(
            rt,
            ss,
            ui,
            setup_label(
                talk.is_none(),
                button_label(t!("settings.change_talk"), talk.clone()),
            ),
            t!("settings.press_button"),
        );
        talk_options(ui, config);
        let next_session = self.session_button.update(
            rt,
            ss,
            ui,
            button_label(t!("settings.change_session"), session),
            t!("settings.press_button"),
        );
        if next_talk.is_some() || next_session.is_some() {
            config.update(|raw| {
                if let Some(talk) = next_talk {
                    raw.talk_button.set(Some(talk));
                }
                if let Some(session) = next_session {
                    raw.session_button.set(Some(session));
                }
            });
        }

        ui.add_space(6.0);
        ui.separator();
        ui.add_space(4.0);
        section_header(ui, t!("settings.section_interface"));
        ui.add_space(2.0);
        config.maybe_update(|raw| {
            let current = raw.locale().clone();
            let current_name = locales!()
                .into_iter()
                .find(|locale| picked(&current, locale))
                .map_or(current.as_str(), |locale| t!("language_name": locale));
            let mut changed = false;
            ui.horizontal(|ui| {
                ui.label(format!("{}:", t!("language")));
                egui::ComboBox::from_id_salt("settings_ui_language")
                    .selected_text(current_name)
                    .show_ui(ui, |ui| {
                        for locale in locales!() {
                            let selected = picked(&current, locale);
                            if ui
                                .selectable_label(selected, t!("language_name": locale))
                                .clicked()
                                && !selected
                            {
                                changed |= raw.set_locale(locale);
                            }
                        }
                    });
            });
            changed
        });
        config.maybe_update(|raw| {
            raw.text_scale.edit(*raw.text_scale(), |text_scale| {
                ui.add(egui::Slider::new(text_scale, 0.25..=4.0).text(t!("settings.text_scale")))
                    .changed()
            })
        });

        ui.add_space(6.0);
        ui.separator();
        ui.add_space(4.0);
        section_header(ui, t!("settings.section_data"));
        ui.add_space(2.0);
        let mut action = SettingsAction::default();
        ui.horizontal_wrapped(|ui| {
            if let Some(recordings) = recordings {
                let root_unavailable = recordings.is_root_unavailable();
                let mut btn = ui.button(setup_label(
                    root_unavailable,
                    t!("settings.recordings_button"),
                ));
                if root_unavailable {
                    btn = btn.on_hover_text(t!("recordings.unavailable_hover"));
                }
                if btn.clicked() {
                    action.open_recordings = true;
                }
            }
            if ui.button(t!("settings.setup_guide_button")).clicked() {
                action.open_guide = true;
            }
        });
        action
    }
}

fn tab_label(
    tab: SettingsTab,
    general_setup: bool,
    speech_setup: bool,
    provider_setup: bool,
    update_ready: bool,
) -> Atoms<'static> {
    match tab {
        SettingsTab::General => setup_label(general_setup, tab.label()),
        SettingsTab::SpeechAndVoices => setup_label(speech_setup, tab.label()),
        SettingsTab::Provider => setup_label(provider_setup, tab.label()),
        SettingsTab::Updates => {
            let mut atoms = tab.label().into_atoms();
            if update_ready {
                atoms.push_left(
                    egui::RichText::new(egui_phosphor::bold::ARROW_CIRCLE_UP).color(READY_COLOR),
                );
            }
            atoms
        }
        SettingsTab::Engineer | SettingsTab::Account => tab.label().into_atoms(),
    }
}

/// Clicking the explicit `[X]` button always closes (and cancels capture), while Escape or
/// clicking outside is suppressed while a button capture awaits input.
fn should_close_modal(
    close_clicked: bool,
    modal_should_close: bool,
    changing_button: bool,
) -> bool {
    close_clicked || (modal_should_close && !changing_button)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_toggle_remembers_last_tab_and_open_tab_jumps_directly() {
        let mut window = SettingsWindow::default();
        assert!(!window.is_open());
        assert_eq!(window.tab(), SettingsTab::General);

        window.open_toggle();
        assert!(window.is_open());
        assert_eq!(window.tab(), SettingsTab::General);

        window.select_tab(SettingsTab::Provider);
        assert_eq!(window.tab(), SettingsTab::Provider);

        window.open_toggle();
        assert!(!window.is_open());

        window.open_toggle();
        assert!(window.is_open());
        assert_eq!(window.tab(), SettingsTab::Provider);

        window.open_tab(SettingsTab::SpeechAndVoices);
        assert!(window.is_open());
        assert_eq!(window.tab(), SettingsTab::SpeechAndVoices);
    }

    #[test]
    fn close_is_suppressed_while_changing_button_and_cancels_on_tab_switch_or_hide() {
        assert!(!should_close_modal(false, true, true));
        assert!(should_close_modal(false, true, false));
        assert!(should_close_modal(true, false, true));
        assert!(!should_close_modal(false, false, false));

        let mut window = SettingsWindow::default();
        window.open_toggle();
        window.talk_button.set_waiting_for_test();
        assert!(window.changing_button());

        // Switching away from General cancels pending capture.
        window.select_tab(SettingsTab::Engineer);
        assert!(!window.changing_button());

        // Closing cancels pending capture.
        window.select_tab(SettingsTab::General);
        window.session_button.set_waiting_for_test();
        assert!(window.changing_button());
        window.close();
        assert!(!window.changing_button());
        assert!(!window.is_open());

        // window_hidden cancels pending capture while keeping the modal open across restore.
        window.open_tab(SettingsTab::General);
        window.talk_button.set_waiting_for_test();
        assert!(window.changing_button());
        window.window_hidden();
        assert!(!window.changing_button());
        assert!(window.is_open());
    }

    #[test]
    fn speech_tab_open_tracks_modal_tab_close_and_window_hidden() {
        let mut window = SettingsWindow::default();
        assert!(!window.is_speech_tab_open());

        window.open_toggle();
        assert!(!window.is_speech_tab_open());

        window.open_tab(SettingsTab::SpeechAndVoices);
        assert!(window.is_speech_tab_open());
        assert!(!(false && window.is_speech_tab_open()));

        window.select_tab(SettingsTab::Provider);
        assert!(!window.is_speech_tab_open());

        window.select_tab(SettingsTab::SpeechAndVoices);
        assert!(window.is_speech_tab_open());
        window.close();
        assert!(!window.is_speech_tab_open());
    }

    #[test]
    fn opening_recordings_or_guide_closes_settings_modal() {
        let mut window = SettingsWindow::default();
        window.open_toggle();
        window.apply_launcher_action(SettingsAction::default());
        assert!(window.is_open());

        window.apply_launcher_action(SettingsAction {
            open_recordings: true,
            open_guide: false,
        });
        assert!(!window.is_open());

        window.open_toggle();
        window.talk_button.set_waiting_for_test();
        window.apply_launcher_action(SettingsAction {
            open_recordings: false,
            open_guide: true,
        });
        assert!(!window.is_open());
        assert!(!window.changing_button());
    }
}
