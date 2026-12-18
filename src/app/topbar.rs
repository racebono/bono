use crate::{
    app::{
        Subsystems,
        topbar::{
            account::AccountTopbar, audio::AudioTopbar, engineer::EngineerTopbar,
            provider::ProviderTopbar, settings::SettingsTopbar, simulators::SimulatorsTopbar,
            spotter::SpotterTopbar, update::UpdateTopbar, volume::VolumeTopbar,
        },
    },
    config::{Config, RawConfig, Setting},
    engineer::Engineer,
    recordings::RecordingsManager,
    sim::{ActiveSimulator, PitKeyStatus, Sim, key_name},
    synthesizer::Synthesizer,
};
use bono_i18n::t;
use camino::Utf8Path;
use egui::{
    Atoms, IntoAtoms, PopupCloseBehavior,
    menu::{MenuButton, MenuConfig},
};
use sdl3::event::Event;
use std::sync::Arc;
use tokio::runtime::Handle;

pub(super) mod account;
pub(super) mod audio;
pub(super) mod engineer;
pub(super) mod provider;
pub(super) mod settings;
pub(super) mod simulators;
mod spotter;
pub(super) mod update;
pub(super) mod volume;

pub struct Topbar {
    pub account: AccountTopbar,
    pub settings: SettingsTopbar,
    pub audio: AudioTopbar,
    volume: VolumeTopbar,
    pub provider: ProviderTopbar,
    pub engineer: EngineerTopbar,
    spotter: SpotterTopbar,
    pub simulators: SimulatorsTopbar,
    pub update: UpdateTopbar,
    /// "Clear data" was clicked: asking before clearing
    confirm_clear: bool,
}

/// Actions requested by top-bar clicks that open app-level modals.
#[derive(Default, Clone, Copy)]
pub struct TopbarAction {
    pub open_guide: bool,
    pub open_recordings: bool,
}

impl Topbar {
    pub fn new(
        pref_path: &Arc<Utf8Path>,
        ss: &Subsystems,
        config: &RawConfig,
        client: &reqwest::Client,
        account: Option<&crate::account::Account>,
    ) -> Self {
        Self {
            account: AccountTopbar::default(),
            settings: SettingsTopbar::default(),
            volume: VolumeTopbar,
            provider: ProviderTopbar::new(client, account),
            engineer: EngineerTopbar,
            spotter: SpotterTopbar,
            simulators: SimulatorsTopbar::default(),
            update: UpdateTopbar::new(client),
            confirm_clear: false,
            audio: AudioTopbar::new(pref_path, ss, config, client),
        }
    }

    pub fn event(&mut self, rt: &Handle, config: &Config, event: &Event) -> bool {
        if self.audio.event(rt, config, event) {
            return true;
        }
        return false;
    }

    /// Pauses menu-open polling and cancels any pending button rebind when the window becomes hidden.
    pub fn window_hidden(&mut self) {
        self.settings.closed();
        self.simulators.window_hidden();
        self.audio.window_hidden();
    }

    /// Polls non-UI background topbar tasks (audio devices, STT model loading, voice setup,
    /// account operations, and app updates). Called every background tick regardless of whether
    /// the window is visible or repainted.
    pub fn poll(
        &mut self,
        rt: &Handle,
        ss: &Subsystems,
        config: &Config,
        synth: &mut Synthesizer,
        simulators: &mut ActiveSimulator,
    ) {
        self.audio.poll(rt, config, synth);
        self.account.poll(rt);
        self.update.poll(rt, ss);
        self.simulators.poll(rt, simulators);
        self.provider.poll(rt);
    }

    /// Draws the top bar and returns any modal actions requested by user clicks.
    #[allow(clippy::too_many_arguments)]
    pub fn update(
        &mut self,
        rt: &Handle,
        ss: &Subsystems,
        ui: &mut egui::Ui,
        config: &mut Config,
        synth: &mut Synthesizer,
        simulators: &mut ActiveSimulator,
        engineer: &Engineer,
        account: Option<&crate::account::Account>,
        recordings: Option<&RecordingsManager>,
    ) -> TopbarAction {
        // Every menu with something in it that isn't set up yet
        let settings_setup = config.get().talk_button().is_none()
            || recordings.is_some_and(RecordingsManager::is_root_unavailable);
        let audio_setup = self.audio.needs_setup(config, synth);
        let provider_setup = self.provider.needs_setup(rt, config);
        let simulators_setup = self.simulators.needs_setup();

        let mut action = TopbarAction::default();
        egui::Panel::top("tobpar").show(ui, |ui| {
            egui::MenuBar::new().ui(ui, |ui| {
                let (_, settings) = MenuButton::new(setup_label(settings_setup, t!("settings")))
                    .config(
                        MenuConfig::new().close_behavior(PopupCloseBehavior::CloseOnClickOutside),
                    )
                    .ui(ui, |ui| {
                        self.settings.update(rt, ss, ui, config, recordings)
                    });
                if let Some(settings) = settings {
                    action.open_guide |= settings.inner.open_guide;
                    action.open_recordings |= settings.inner.open_recordings;
                } else {
                    self.settings.closed();
                }

                let (_, audio_menu) = MenuButton::new(setup_label(audio_setup, t!("audio")))
                    .config(
                        MenuConfig::new().close_behavior(PopupCloseBehavior::CloseOnClickOutside),
                    )
                    .ui(ui, |ui| self.audio.update(rt, ss, ui, config, synth));
                if audio_menu.is_none() {
                    self.audio.closed();
                }

                MenuButton::new(t!("volume"))
                    .config(
                        MenuConfig::new().close_behavior(PopupCloseBehavior::CloseOnClickOutside),
                    )
                    .ui(ui, |ui| self.volume.update(ui, config));

                MenuButton::new(setup_label(provider_setup, t!("provider")))
                    .config(
                        MenuConfig::new().close_behavior(PopupCloseBehavior::CloseOnClickOutside),
                    )
                    .ui(ui, |ui| self.provider.update(rt, ui, config));

                MenuButton::new(t!("engineer"))
                    .config(
                        MenuConfig::new().close_behavior(PopupCloseBehavior::CloseOnClickOutside),
                    )
                    .ui(ui, |ui| {
                        (self.engineer).update(ui, config, engineer.analyst_entitled())
                    });

                MenuButton::new(t!("spotter"))
                    .config(
                        MenuConfig::new().close_behavior(PopupCloseBehavior::CloseOnClickOutside),
                    )
                    .ui(ui, |ui| self.spotter.update(ui, config));

                let (_, sims) = MenuButton::new(setup_label(simulators_setup, t!("simulators")))
                    .config(
                        MenuConfig::new().close_behavior(PopupCloseBehavior::CloseOnClickOutside),
                    )
                    .ui(ui, |ui| self.simulators.update(rt, ui, simulators, config));
                if sims.is_none() {
                    self.simulators.closed();
                }

                MenuButton::new(t!("account"))
                    .config(
                        MenuConfig::new().close_behavior(PopupCloseBehavior::CloseOnClickOutside),
                    )
                    .ui(ui, |ui| self.account.update(ui, account));

                let label = self.update.label();
                let (update, _) = MenuButton::new(label)
                    .config(
                        MenuConfig::new().close_behavior(PopupCloseBehavior::CloseOnClickOutside),
                    )
                    .ui(ui, |ui| self.update.update(ui));
                if self.update.ready() {
                    update.on_hover_text(t!("update.ready_hover"));
                }

                let simulator = simulators.current();
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let clear = ui
                        .add_enabled(
                            simulator.is_some(),
                            egui::Button::new(t!("topbar.clear_data")),
                        )
                        .on_hover_text(t!("topbar.clear_data_hover"))
                        .on_disabled_hover_text(t!("topbar.no_simulator_hover"));

                    if clear.clicked() {
                        self.confirm_clear = true;
                    }

                    if simulator.is_none()
                        && let Some(snap) =
                            recordings.and_then(RecordingsManager::finalization_progress)
                    {
                        let frac = snap.overall_fraction();
                        let pct = (frac * 100.0).round() as u32;
                        let total = snap.files_total.max(1);
                        let current = (snap.files_done + 1).min(total);
                        let label = if total > 1 {
                            t!(
                                "recordings.optimizing_many",
                                done = current,
                                total = total,
                                percent = pct
                            )
                        } else {
                            t!("recordings.optimizing_one", percent = pct)
                        };
                        let bar = egui::ProgressBar::new(frac)
                            .desired_width(160.0)
                            .text(label)
                            .animate(snap.chunks_total == 0);
                        let resp = ui
                            .add(bar)
                            .interact(egui::Sense::click())
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(t!(
                                "recordings.optimizing_hover",
                                done = current,
                                total = total
                            ));
                        if resp.clicked() {
                            action.open_recordings = true;
                        }
                    } else {
                        ui.label(
                            simulator
                                .map_or(t!("topbar.no_simulator"), |simulator| simulator.name()),
                        );
                    }
                    if simulator.is_some_and(|simulator| simulator.plugin_outdated()) {
                        ui.colored_label(ui.visuals().warn_fg_color, t!("topbar.plugin_outdated"))
                            .on_hover_text(t!("topbar.plugin_outdated_hover"));
                    }
                    let warn = ui.visuals().warn_fg_color;
                    match simulator.and_then(|simulator| simulator.pit_key()) {
                        Some(PitKeyStatus::Key(key)) => {
                            ui.label(t!("topbar.pit_key", key = key_name(key)))
                                .on_hover_text(t!("topbar.pit_key_hover"));
                        }
                        Some(PitKeyStatus::Unbound) => {
                            ui.colored_label(warn, t!("topbar.pit_key_none"))
                                .on_hover_text(t!("topbar.pit_key_unbound_hover"));
                        }
                        Some(PitKeyStatus::F11Taken) => {
                            ui.colored_label(warn, t!("topbar.pit_key_none"))
                                .on_hover_text(t!("topbar.pit_key_taken_hover"));
                        }
                        Some(PitKeyStatus::Unreadable) => {
                            ui.colored_label(warn, t!("topbar.pit_key_none"))
                                .on_hover_text(t!("topbar.pit_key_unreadable_hover"));
                        }
                        Some(PitKeyStatus::Off) | None => {}
                    }
                });
            });
        });

        if self.confirm_clear {
            match simulators.current_mut() {
                Some(simulator) => self.confirm_clear = confirm_clear(ui.ctx(), simulator),
                // It stopped meanwhile: nothing to clear
                None => self.confirm_clear = false,
            }
        }
        action
    }
}

/// The warning sign's color
pub(super) const SETUP_COLOR: egui::Color32 = egui::Color32::from_rgb(240, 190, 0);

/// Muted section heading used inside topbar dropdowns and Settings tabs.
pub(super) fn section_header(ui: &mut egui::Ui, text: &str) {
    ui.label(egui::RichText::new(text).small().strong().weak());
}

/// `text`, after a yellow warning sign when what it names isn't set up yet (for a menu, something
/// in it).
pub(super) fn setup_label<'a>(missing: bool, text: impl IntoAtoms<'a>) -> Atoms<'a> {
    let mut atoms = text.into_atoms();
    if missing {
        atoms.push_left(egui::RichText::new(egui_phosphor::bold::WARNING).color(SETUP_COLOR));
    }
    atoms
}

/// Bytes as Ollama shows them, e.g. `6.6 GB`.
fn size_text(bytes: u64) -> String {
    let bytes = bytes as f64;
    match bytes >= 1e9 {
        true => format!("{:.1} GB", bytes / 1e9),
        false => format!("{:.0} MB", bytes / 1e6),
    }
}

/// A sub-menu picking one of `options` (a `ComboBox` would close the menu it's in), with
/// `other` naming a value that isn't one of them (set in the config file). Returns the sub-menu's
/// button, changed if the pick did.
fn pick<T, S>(
    ui: &mut egui::Ui,
    label: &str,
    current: T,
    setting: &mut Setting<T>,
    options: impl IntoIterator<Item = (T, S)>,
    other: impl FnOnce(&T) -> String,
) -> egui::Response
where
    T: Clone + PartialEq,
    S: Into<String>,
{
    let options = options
        .into_iter()
        .map(|(value, text)| (value, text.into()))
        .collect::<Vec<(T, String)>>();
    let text = match options.iter().find(|(value, _)| *value == current) {
        Some((_, text)) => text.clone(),
        None => other(&current),
    };

    let mut response = None;
    setting.edit(current, |value| {
        let before = value.clone();
        let menu = ui.menu_button(format!("{label}: {text}"), |ui| {
            egui::ScrollArea::vertical()
                .max_height(400.0)
                .show(ui, |ui| {
                    for (option, text) in options {
                        ui.selectable_value(value, option, text);
                    }
                });
        });
        let changed = *value != before;
        let mut button = menu.response;
        if changed {
            button.mark_changed();
        }
        response = Some(button);
        changed
    });
    response.unwrap()
}

/// A `ComboBox` picking one of `options` for use inside modal windows (outside topbar menus),
/// with `other` naming a value that isn't one of them (set in the config file). Returns the
/// combo box's button response, marked changed if the pick did.
pub(super) fn combo<T, S>(
    ui: &mut egui::Ui,
    id: &str,
    label: &str,
    current: T,
    setting: &mut Setting<T>,
    options: impl IntoIterator<Item = (T, S)>,
    other: impl FnOnce(&T) -> String,
) -> egui::Response
where
    T: Clone + PartialEq,
    S: Into<String>,
{
    let options = options
        .into_iter()
        .map(|(value, text)| (value, text.into()))
        .collect::<Vec<(T, String)>>();
    let text = match options.iter().find(|(value, _)| *value == current) {
        Some((_, text)) => text.clone(),
        None => other(&current),
    };

    let mut response = None;
    setting.edit(current, |value| {
        let before = value.clone();
        let combo = ui
            .horizontal(|ui| {
                ui.label(format!("{label}:"));
                egui::ComboBox::from_id_salt(id)
                    .selected_text(&text)
                    .show_ui(ui, |ui| {
                        for (option, text) in options {
                            ui.selectable_value(value, option, text);
                        }
                    })
                    .response
            })
            .inner;
        let changed = *value != before;
        let mut button = combo;
        if changed {
            button.mark_changed();
        }
        response = Some(button);
        changed
    });
    response.unwrap()
}

/// Asks before clearing the simulator's recorded data, and clears it if confirmed. Returns whether
/// the dialog stays open.
fn confirm_clear(ctx: &egui::Context, simulator: &mut Sim) -> bool {
    let name = simulator.name();
    let modal = egui::Modal::new(egui::Id::new("confirm clear")).show(ctx, |ui| {
        ui.heading(t!("clear.title"));
        ui.label(t!("clear.body", name = name));
        ui.add_space(8.0);

        ui.horizontal(|ui| {
            let clear = ui.button(t!("clear.confirm")).clicked();
            let cancel = ui.button(t!("cancel")).clicked();
            (clear, cancel)
        })
        .inner
    });

    let (clear, cancel) = modal.inner;
    if clear {
        // The simulator's plugin clears it within a few seconds
        simulator.clear();
    }

    // Escape or a click outside cancels too
    !(clear || cancel || modal.should_close())
}
