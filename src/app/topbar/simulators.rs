//! The simulators bono supports, as they are on this computer: whether they're installed and
//! running, and for those that need a plugin, which version is installed, with a button installing
//! the one that comes with the app.

use crate::{
    app::topbar::{section_header, setup_label},
    config::Config,
    sim::{ActiveSimulator, PluginStatus},
    task::MaybeDone,
};
use bono_i18n::t;
use bono_sim::recorder::{MAX_OPPONENT_WHEEL_HZ, MIN_OPPONENT_WHEEL_HZ};
use std::{
    num::NonZeroU32,
    path::PathBuf,
    time::{Duration, Instant},
};
use tokio::runtime::Handle;

/// How often it looks at the games' folders again (the pilot may install one, or the plugin,
/// meanwhile).
const REFRESH_EVERY: Duration = Duration::from_secs(2);

#[derive(Default)]
pub struct SimulatorsTopbar {
    /// Every simulator's last known status, retained while a lookup runs.
    found: Vec<Found>,
    /// When the last lookup started; `None` requests a fresh lookup.
    looked: Option<Instant>,
    /// Whether the menu was showing last frame
    open: bool,
    /// The last plugin install: its simulator's name, progress, and result.
    install: Option<(&'static str, MaybeDone<anyhow::Result<()>>)>,
    /// Incremented whenever any lookup or install completes, for on-demand UI invalidation.
    generation: u64,
}

/// What the disk says about a simulator: slow enough not to look every frame.
#[derive(Default)]
struct Found {
    /// Whether the simulator looks for the game's folder: those that don't can't tell whether it's
    /// installed
    locates: bool,
    install_dir: Option<PathBuf>,
    /// Looking for `install_dir` (e.g. in Steam's libraries)
    dir_lookup: Option<MaybeDone<Option<PathBuf>>>,
    plugin: Option<PluginStatus>,
    lookup: Option<MaybeDone<PluginStatus>>,
}

impl Found {
    /// Whether the game is installed, and its plugin isn't (or is outdated, disabled, or not the
    /// code its version should be).
    fn needs_setup(&self) -> bool {
        let Some(plugin) = self.install_dir.as_ref().and(self.plugin.as_ref()) else {
            return false;
        };
        !plugin.enabled
            || plugin.unexpected_code()
            || plugin.installed.is_none()
            || plugin.outdated()
    }
}

impl SimulatorsTopbar {
    /// Whether an installed game's plugin needs installing, updating or enabling (from the last lookup).
    pub fn needs_setup(&self) -> bool {
        self.found.iter().any(Found::needs_setup)
    }

    /// Requests a fresh disk lookup on the next poll (e.g., when a simulator starts or stops,
    /// or after onboarding installs/updates a plugin).
    pub fn invalidate(&mut self) {
        for found in &mut self.found {
            found.dir_lookup = None;
            found.lookup = None;
        }
        self.looked = None;
    }

    /// Advances in-flight lookups/installs and refreshes disk status on startup, after an
    /// invalidation/install, or periodically while the Simulators menu is open.
    pub fn poll(&mut self, rt: &Handle, simulators: &mut ActiveSimulator) {
        self.refresh(rt, simulators);
    }

    /// Whether any simulator lookup or plugin installation is currently in flight.
    pub fn has_pending_work(&self) -> bool {
        matches!(self.install, Some((_, MaybeDone::Task(_))))
            || self
                .found
                .iter()
                .any(|found| found.dir_lookup.is_some() || found.lookup.is_some())
    }

    /// Monotonic counter incremented when any lookup or plugin install completes.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Whether any of the games is installed, as last looked up. Games whose simulators don't look
    /// for their folder don't count.
    pub fn any_installed(&self) -> bool {
        self.found.iter().any(|found| found.install_dir.is_some())
    }

    /// Looks at the disk again, if it's been a while.
    fn refresh(&mut self, rt: &Handle, simulators: &mut ActiveSimulator) {
        if let Some((_, task)) = &mut self.install
            && matches!(task, MaybeDone::Task(_))
            && task.update(rt).is_some()
        {
            // Discard lookups started before the install completed.
            for found in &mut self.found {
                found.dir_lookup = None;
                found.lookup = None;
            }
            self.looked = None;
            self.generation = self.generation.wrapping_add(1);
        }
        let should_look = self.looked.is_none()
            || (self.open && self.looked.is_some_and(|at| at.elapsed() >= REFRESH_EVERY));
        if should_look {
            self.found
                .resize_with(simulators.simulators().count(), Found::default);
            for (sim, found) in simulators.simulators().zip(&mut self.found) {
                if found.dir_lookup.is_none() {
                    found.dir_lookup = sim.install_dir();
                    found.locates = found.dir_lookup.is_some();
                }
                if found.lookup.is_none() {
                    found.lookup = sim.plugin();
                }
            }
            self.looked = Some(Instant::now());
        }
        for found in &mut self.found {
            if found
                .dir_lookup
                .as_mut()
                .is_some_and(|lookup| lookup.update(rt).is_some())
                && let Some(MaybeDone::Done(dir)) = found.dir_lookup.take()
                && found.install_dir != dir
            {
                found.install_dir = dir;
                self.generation = self.generation.wrapping_add(1);
            }
            if found
                .lookup
                .as_mut()
                .is_some_and(|lookup| lookup.update(rt).is_some())
                && let Some(MaybeDone::Done(plugin)) = found.lookup.take()
                && found.plugin.as_ref() != Some(&plugin)
            {
                found.plugin = Some(plugin);
                self.generation = self.generation.wrapping_add(1);
            }
        }
    }

    /// Renders the simulator list and plugin install/update controls (also used by Onboarding).
    pub fn update_plugins(
        &mut self,
        rt: &Handle,
        ui: &mut egui::Ui,
        simulators: &mut ActiveSimulator,
    ) {
        if !self.open {
            self.open = true;
            self.looked = None;
        }
        self.refresh(rt, simulators);
        let installing = matches!(self.install, Some((_, MaybeDone::Task(_))));

        let mut install = None;
        for (i, (sim, found)) in simulators.simulators().zip(&self.found).enumerate() {
            if i > 0 {
                ui.separator();
            }

            let running = sim.is_running();
            ui.horizontal(|ui| {
                ui.strong(sim.name());
                match &found.install_dir {
                    _ if running => {
                        ui.colored_label(ui.visuals().selection.bg_fill, t!("simulators.running"));
                    }
                    // Whether it's installed isn't known: only whether it runs
                    None if !found.locates => {}
                    Some(dir) => {
                        ui.label(t!("simulators.installed")).on_hover_text(t!(
                            "simulators.install_dir_hover",
                            path = dir.display()
                        ));
                    }
                    None => {
                        ui.weak(t!("simulators.not_installed"))
                            .on_hover_text(t!("simulators.not_installed_hover"));
                    }
                }
            });

            let Some(plugin) = &found.plugin else {
                continue;
            };
            plugin_status(ui, plugin);

            let button = ui
                .add_enabled(
                    found.install_dir.is_some()
                        && !running
                        && !installing
                        && plugin.bundled.is_some(),
                    egui::Button::new(setup_label(found.needs_setup(), install_label(plugin))),
                )
                .on_hover_text(t!("plugin.install_hover"))
                .on_disabled_hover_text(if found.install_dir.is_none() {
                    t!("simulators.not_installed_hover")
                } else if running {
                    t!("plugin.running_hover")
                } else if installing {
                    t!("plugin.installing")
                } else {
                    t!("plugin.missing_hover")
                });
            if button.clicked() {
                install = Some(i);
            }

            match &self.install {
                Some((name, MaybeDone::Task(_))) if *name == sim.name() => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(t!("plugin.installing"));
                    });
                }
                Some((name, MaybeDone::Done(Ok(())))) if *name == sim.name() => {
                    ui.label(t!("plugin.install_done"));
                }
                Some((name, MaybeDone::Done(Err(e)))) if *name == sim.name() => {
                    ui.colored_label(
                        ui.visuals().error_fg_color,
                        t!("plugin.install_failed", error = e),
                    );
                }
                _ => {}
            }
        }

        if let Some(sim) = install.and_then(|i| simulators.simulators().nth(i)) {
            self.install = Some((sim.name(), sim.install_plugin()));
        }
    }

    /// Renders the Simulators topbar dropdown: simulator/plugin list plus telemetry & pit controls.
    pub fn update(
        &mut self,
        rt: &Handle,
        ui: &mut egui::Ui,
        simulators: &mut ActiveSimulator,
        config: &mut Config,
    ) {
        self.update_plugins(rt, ui, simulators);

        ui.separator();
        section_header(ui, t!("simulators.section_telemetry"));
        config.maybe_update(|raw| {
            let mut changed = raw
                .opponent_frequency
                .edit(*raw.opponent_frequency(), |frequency| {
                    let mut updates = frequency.get();
                    let field = ui
                        .add(
                            egui::DragValue::new(&mut updates)
                                .range(1..=60)
                                .prefix(t!("settings.opponents_prefix"))
                                .suffix(t!("settings.opponents_suffix")),
                        )
                        .on_hover_text(t!("settings.opponents_hover"));
                    let changed = field.changed() && updates != frequency.get();
                    if let Some(updates) = NonZeroU32::new(updates) {
                        *frequency = updates;
                    }
                    changed
                });
            changed |= raw
                .opponent_wheel_rate
                .edit(raw.opponent_wheel_hz(), |rate| {
                    ui.add(
                        egui::Slider::new(rate, MIN_OPPONENT_WHEEL_HZ..=MAX_OPPONENT_WHEEL_HZ)
                            .step_by(0.05)
                            .suffix(" Hz")
                            .text(t!("settings.opponent_wheels")),
                    )
                    .on_hover_text(t!("settings.opponent_wheels_hover"))
                    .changed()
                });
            changed |= raw.pit_requests.edit(*raw.pit_requests(), |on| {
                ui.checkbox(on, t!("settings.pit_requests"))
                    .on_hover_text(t!("settings.pit_requests_hover"))
                    .changed()
            });
            changed
        });
    }

    /// Pauses periodic disk polling while the window is hidden/occluded without forgetting a
    /// completed plugin install status or error message still shown when restored.
    pub fn window_hidden(&mut self) {
        self.open = false;
    }

    /// Looks again next time the menu opens, and forgets completed installs. Keeps a running
    /// install alive so closing the menu doesn't cancel it halfway through.
    pub fn closed(&mut self) {
        self.open = false;
        if matches!(self.install, Some((_, MaybeDone::Done(_)))) {
            self.install = None;
        }
    }
}

/// Which version of the plugin is installed, next to the one that comes with the app.
fn plugin_status(ui: &mut egui::Ui, plugin: &PluginStatus) {
    let warn = ui.visuals().warn_fg_color;
    let latest = plugin.bundled_version();
    match &plugin.installed {
        None => {
            ui.colored_label(warn, t!("plugin.not_installed"));
        }
        Some(None) => {
            ui.colored_label(warn, t!("plugin.unknown_version"));
        }
        Some(Some(version)) => match latest {
            Some(latest) if latest.replaces(version) => {
                ui.colored_label(
                    warn,
                    t!("plugin.outdated", version = version, latest = latest),
                );
            }
            Some(latest) if latest == version && !plugin.unexpected_code() => {
                ui.label(t!("plugin.up_to_date", version = version));
            }
            _ => {
                ui.label(t!("plugin.installed", version = version));
            }
        },
    }

    if plugin.outdated() {
        ui.colored_label(warn, t!("plugin.outdated_blocks"));
    }
    if plugin.unexpected_code() {
        ui.colored_label(warn, t!("plugin.unexpected_code"))
            .on_hover_text(t!("plugin.unexpected_code_hover"));
    }
    if plugin.installed.is_some() && !plugin.enabled {
        ui.colored_label(warn, t!("plugin.disabled"));
    }
}

/// Install, update (the installed one is outdated, see `PluginStatus::outdated`), or reinstall.
fn install_label(plugin: &PluginStatus) -> &'static str {
    match plugin.installed {
        None => t!("plugin.install"),
        Some(_) if plugin.outdated() => t!("plugin.update"),
        Some(_) => t!("plugin.reinstall"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_hidden_preserves_install_status_while_closed_clears_completed() {
        let mut bar = SimulatorsTopbar {
            open: true,
            install: Some(("LMU", MaybeDone::Done(Ok(())))),
            ..Default::default()
        };

        bar.window_hidden();
        assert!(!bar.open);
        assert!(bar.install.is_some());

        bar.closed();
        assert!(bar.install.is_none());
    }
}
