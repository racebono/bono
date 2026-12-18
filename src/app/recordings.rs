//! Recordings modal window, native folder picker, move-or-keep modal, and delete confirmation.

use crate::recordings::{
    ChangeRootOutcome, DeleteError, FinalizationSnapshot, MoveError, MoveErrorKind, MoveProgress,
    RecordingsManager, RootChangeInvalid,
    index::{RecordingEntry, ScanCache, ScanResult, count_recordings, scan_recordings},
    validate_root_change,
};
use bono_i18n::t;
use bono_sim::recorder::{default_recordings_root, env_recordings_dir, paths_equivalent};
use egui::Widget;
use egui_extras::Column;
use std::{
    collections::HashMap,
    ffi::{CStr, c_char, c_int, c_void},
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    ptr,
    sync::{Arc, Mutex, PoisonError, atomic::Ordering},
};
use tokio::runtime::Handle;

/// Dedicated modal window for browsing, deleting, and relocating saved telemetry recordings.
pub struct RecordingsWindow {
    open: bool,
    default_root: Option<PathBuf>,
    cache: Arc<Mutex<ScanCache>>,
    scan_task: Option<tokio::task::JoinHandle<ScanResult>>,
    scan_result: Option<ScanResult>,
    scan_gen: u64,
    last_manager_gen: Option<u64>,
    last_sim_running: Option<bool>,
    last_active_db: Option<PathBuf>,
    deleting: HashMap<PathBuf, oneshot::Receiver<Result<(), DeleteError>>>,
    confirm_delete: Option<DeleteConfirm>,
    folder_picker_request: bool,
    folder_picker_rx: Option<oneshot::Receiver<Result<Option<PathBuf>, String>>>,
    folder_modal: Option<FolderModal>,
    error_message: Option<String>,
}

impl Default for RecordingsWindow {
    fn default() -> Self {
        Self {
            open: false,
            default_root: None,
            cache: Arc::new(Mutex::new(ScanCache::default())),
            scan_task: None,
            scan_result: None,
            scan_gen: 0,
            last_manager_gen: None,
            last_sim_running: None,
            last_active_db: None,
            deleting: HashMap::new(),
            confirm_delete: None,
            folder_picker_request: false,
            folder_picker_rx: None,
            folder_modal: None,
            error_message: None,
        }
    }
}

struct DeleteConfirm {
    path: PathBuf,
    label: String,
    date: String,
    size_bytes: u64,
}

enum FolderModal {
    Counting {
        old_root: PathBuf,
        new_root: PathBuf,
        reset_to_default: bool,
        task: tokio::task::JoinHandle<io::Result<(usize, u64)>>,
    },
    Confirm {
        old_root: PathBuf,
        new_root: PathBuf,
        reset_to_default: bool,
        count: usize,
        total_bytes: u64,
        nested_blocks_move: bool,
    },
    Moving {
        progress: Arc<MoveProgress>,
        rx: oneshot::Receiver<Result<ChangeRootOutcome, MoveError>>,
    },
    Failed {
        message: String,
        /// When counting the old folder failed (e.g. locked drive or path replaced by a file),
        /// lets the user explicitly choose to switch to the new folder without moving.
        switch_without_moving: Option<(PathBuf, bool)>,
    },
}

impl RecordingsWindow {
    pub fn open(&mut self) {
        if !self.open {
            self.open = true;
            self.error_message = None;
            // Force a fresh scan when opening.
            self.last_manager_gen = None;
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Whether any background scan, delete, native folder picker, or folder move is active.
    pub fn has_pending_work(&self) -> bool {
        self.scan_task.is_some()
            || !self.deleting.is_empty()
            || self.folder_picker_request
            || self.folder_picker_rx.is_some()
            || matches!(
                self.folder_modal,
                Some(FolderModal::Counting { .. } | FolderModal::Moving { .. })
            )
    }

    /// Coarse state key for `UiSnapshot` on-demand repaint invalidation.
    pub fn ui_state_key(&self) -> (bool, u64, u8, bool) {
        let modal_tag = match &self.folder_modal {
            None => 0,
            Some(FolderModal::Counting { .. }) => 1,
            Some(FolderModal::Confirm { .. }) => 2,
            Some(FolderModal::Moving { .. }) => 3,
            Some(FolderModal::Failed { .. }) => 4,
        };
        (
            self.open,
            self.scan_gen,
            modal_tag,
            self.error_message.is_some() || self.confirm_delete.is_some(),
        )
    }

    /// Returns whether the user requested opening the native OS folder picker.
    pub fn take_folder_picker_request(&mut self) -> bool {
        std::mem::take(&mut self.folder_picker_request)
    }

    /// Installs the receiver returned by [`show_open_folder_dialog`].
    pub fn start_folder_picker(&mut self, rx: oneshot::Receiver<Result<Option<PathBuf>, String>>) {
        self.folder_picker_rx = Some(rx);
    }

    /// Advances background scans, deletes, folder picker results, and folder moves.
    ///
    /// Returns `Some(new_root)` when a folder switch succeeds so `AppState` can live-switch all
    /// simulators without restarting Bono.
    pub fn poll(
        &mut self,
        rt: &Handle,
        recordings: Option<&RecordingsManager>,
        active_db: Option<&Path>,
        sim_running: bool,
    ) -> Option<PathBuf> {
        let mut switched_root = None;

        // 1. Poll completed directory scan.
        if let Some(task) = self.scan_task.as_mut()
            && task.is_finished()
        {
            let task = self.scan_task.take().unwrap();
            if let Ok(result) = rt.block_on(task) {
                self.scan_result = Some(result);
                self.scan_gen = self.scan_gen.wrapping_add(1);
            }
        }

        // 2. Poll in-flight deletions.
        let mut finished_deletes = Vec::new();
        for (path, rx) in &self.deleting {
            match rx.try_recv() {
                Ok(res) => finished_deletes.push((path.clone(), res)),
                Err(oneshot::TryRecvError::Empty) => {}
                Err(oneshot::TryRecvError::Disconnected) => {
                    finished_deletes.push((path.clone(), Err(DeleteError::ManagerStopped)));
                }
            }
        }
        let mut trigger_rescan = false;
        for (path, res) in finished_deletes {
            self.deleting.remove(&path);
            match res {
                Ok(()) => {
                    if let Some(scan) = &mut self.scan_result {
                        scan.entries.retain(|e| e.path != path);
                        scan.total_bytes = scan.entries.iter().map(|e| e.size_bytes).sum();
                    }
                    self.scan_gen = self.scan_gen.wrapping_add(1);
                    trigger_rescan = true;
                }
                Err(err) => {
                    self.error_message = Some(format_delete_error(&err));
                    self.scan_gen = self.scan_gen.wrapping_add(1);
                }
            }
        }

        // 3. Poll native folder picker result.
        if let Some(rx) = &self.folder_picker_rx {
            match rx.try_recv() {
                Ok(Ok(Some(picked))) => {
                    self.folder_picker_rx = None;
                    if let Some(mgr) = recordings {
                        self.begin_folder_change(rt, mgr, picked, false);
                    }
                    self.scan_gen = self.scan_gen.wrapping_add(1);
                }
                Ok(Ok(None)) => {
                    // User canceled dialog.
                    self.folder_picker_rx = None;
                    self.scan_gen = self.scan_gen.wrapping_add(1);
                }
                Ok(Err(err)) => {
                    self.folder_picker_rx = None;
                    self.error_message = Some(err);
                    self.scan_gen = self.scan_gen.wrapping_add(1);
                }
                Err(oneshot::TryRecvError::Empty) => {}
                Err(oneshot::TryRecvError::Disconnected) => {
                    self.folder_picker_rx = None;
                    self.scan_gen = self.scan_gen.wrapping_add(1);
                }
            }
        }

        // 4. Poll folder counting / moving modal tasks.
        let mut next_modal = None;
        if let Some(modal) = &mut self.folder_modal {
            match modal {
                FolderModal::Counting { task, .. } if task.is_finished() => {
                    if let Some(FolderModal::Counting {
                        old_root,
                        new_root,
                        reset_to_default,
                        task,
                    }) = self.folder_modal.take()
                    {
                        match rt.block_on(task) {
                            Ok(Ok((0, _))) => {
                                if let Some(mgr) = recordings {
                                    let progress = Arc::new(MoveProgress::default());
                                    let rx = mgr.change_root(
                                        new_root,
                                        reset_to_default,
                                        false,
                                        progress.clone(),
                                    );
                                    next_modal = Some(FolderModal::Moving { progress, rx });
                                }
                            }
                            Ok(Ok((count, total_bytes))) => {
                                let nested_blocks_move = matches!(
                                    validate_root_change(&old_root, &new_root, true),
                                    Err(RootChangeInvalid::NestedFolder)
                                );
                                next_modal = Some(FolderModal::Confirm {
                                    old_root,
                                    new_root,
                                    reset_to_default,
                                    count,
                                    total_bytes,
                                    nested_blocks_move,
                                });
                            }
                            Ok(Err(io_err)) => {
                                next_modal = Some(FolderModal::Failed {
                                    message: t!(
                                        "recordings.err_count_failed",
                                        error = io_err
                                    ),
                                    switch_without_moving: Some((new_root, reset_to_default)),
                                });
                            }
                            Err(join_err) => {
                                next_modal = Some(FolderModal::Failed {
                                    message: t!(
                                        "recordings.err_count_failed",
                                        error = join_err
                                    ),
                                    switch_without_moving: Some((new_root, reset_to_default)),
                                });
                            }
                        }
                        self.scan_gen = self.scan_gen.wrapping_add(1);
                    }
                }
                FolderModal::Moving { rx, .. } => match rx.try_recv() {
                    Ok(Ok(outcome)) => {
                        self.folder_modal = None;
                        self.error_message = (outcome.leftover_sources > 0).then(|| {
                            t!(
                                "recordings.move_leftover_warning",
                                count = outcome.leftover_sources
                            )
                        });
                        switched_root = Some(outcome.new_root);
                        trigger_rescan = true;
                        self.scan_gen = self.scan_gen.wrapping_add(1);
                    }
                    Ok(Err(err)) => {
                        let message = format_move_error(&err);
                        next_modal = Some(FolderModal::Failed {
                            message,
                            switch_without_moving: None,
                        });
                        trigger_rescan = true;
                        self.scan_gen = self.scan_gen.wrapping_add(1);
                    }
                    Err(oneshot::TryRecvError::Empty) => {}
                    Err(oneshot::TryRecvError::Disconnected) => {
                        next_modal = Some(FolderModal::Failed {
                            message: t!(
                                "recordings.move_failed",
                                error = t!("recordings.err_manager_stopped")
                            ),
                            switch_without_moving: None,
                        });
                        self.scan_gen = self.scan_gen.wrapping_add(1);
                    }
                },
                _ => {}
            }
        }
        if let Some(modal) = next_modal {
            self.folder_modal = Some(modal);
        }

        // 5. Auto-rescan while open when manager generation, sim state, or active_db changes.
        if self.open
            && let Some(mgr) = recordings
        {
            let manager_gen = mgr.generation();
            let needs_scan = trigger_rescan
                || self.last_manager_gen != Some(manager_gen)
                || self.last_sim_running != Some(sim_running)
                || self.last_active_db.as_deref() != active_db;
            if needs_scan && self.scan_task.is_none() {
                self.last_manager_gen = Some(manager_gen);
                self.last_sim_running = Some(sim_running);
                self.last_active_db = active_db.map(Path::to_path_buf);
                self.start_scan(rt, mgr.root(), active_db.map(Path::to_path_buf));
            }
        }

        switched_root
    }

    fn start_scan(&mut self, rt: &Handle, root: PathBuf, active_db: Option<PathBuf>) {
        let cache = self.cache.clone();
        self.scan_task = Some(rt.spawn_blocking(move || {
            let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
            scan_recordings(&root, active_db.as_deref(), &mut guard)
        }));
    }

    fn begin_folder_change(
        &mut self,
        rt: &Handle,
        mgr: &RecordingsManager,
        new_root: PathBuf,
        reset_to_default: bool,
    ) {
        let old_root = mgr.root();
        match validate_root_change(&old_root, &new_root, false) {
            Ok(()) => {}
            Err(err) => {
                self.error_message = Some(format_root_invalid(err));
                return;
            }
        }
        self.error_message = None;
        let count_root = old_root.clone();
        let task = rt.spawn_blocking(move || count_recordings(&count_root));
        self.folder_modal = Some(FolderModal::Counting {
            old_root,
            new_root,
            reset_to_default,
            task,
        });
    }

    /// Renders the Recordings modal window and any child confirmation/move modals.
    pub fn update(
        &mut self,
        rt: &Handle,
        ctx: &egui::Context,
        recordings: Option<&RecordingsManager>,
        active_db: Option<&Path>,
        sim_running: bool,
    ) {
        if !self.open {
            return;
        }
        let Some(mgr) = recordings else {
            self.open = false;
            return;
        };

        let root = mgr.root();
        let default_root = self
            .default_root
            .get_or_insert_with(default_recordings_root)
            .clone();
        let env_override = env_recordings_dir();
        let is_default_root = paths_equivalent(&root, &default_root);
        let root_unavailable = mgr.is_root_unavailable();
        let finalization = mgr.finalization_progress();
        let picker_or_move_busy =
            self.folder_picker_rx.is_some() || self.folder_modal.is_some();
        let has_child_modal = self.confirm_delete.is_some() || self.folder_modal.is_some();

        let mut close_requested = false;
        let mut refresh_requested = false;
        let mut reset_requested = false;
        let mut delete_candidate: Option<DeleteConfirm> = None;

        let modal = egui::Modal::new(egui::Id::new("recordings")).show(ctx, |ui| {
            let max_width = (ctx.content_rect().width() - 32.0).clamp(440.0, 860.0);
            ui.set_width(max_width);

            // Title bar
            ui.horizontal(|ui| {
                ui.heading(t!("recordings.title"));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(
                            !has_child_modal && self.folder_picker_rx.is_none(),
                            egui::Button::new(egui_phosphor::bold::X).frame(false),
                        )
                        .clicked()
                    {
                        close_requested = true;
                    }
                });
            });

            ui.add_space(4.0);

            // Folder path display
            let root_text = root.display().to_string();
            ui.horizontal(|ui| {
                ui.strong(format!("{}:", t!("recordings.folder")));
                ui.add(egui::Label::new(egui::RichText::new(&root_text).monospace()).truncate())
                    .on_hover_text(&root_text);
            });
            if env_override.is_some() {
                ui.weak(t!("recordings.env_override"));
            }
            if root_unavailable {
                ui.add_space(4.0);
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    format!(
                        "{} {}",
                        egui_phosphor::bold::WARNING,
                        t!("recordings.unavailable_banner")
                    ),
                );
            }

            ui.add_space(4.0);

            // Folder controls + total usage
            let can_change_folder =
                env_override.is_none() && !sim_running && !picker_or_move_busy;
            let disabled_folder_tip = if env_override.is_some() {
                t!("recordings.env_override")
            } else if sim_running {
                t!("recordings.sim_running_folder_hover")
            } else {
                ""
            };
            ui.horizontal(|ui| {
                let mut change_btn = ui.add_enabled(
                    can_change_folder,
                    egui::Button::new(t!("recordings.change_folder")),
                );
                if !disabled_folder_tip.is_empty() {
                    change_btn = change_btn.on_disabled_hover_text(disabled_folder_tip);
                }
                if change_btn.clicked() {
                    self.folder_picker_request = true;
                }

                let mut reset_btn = ui.add_enabled(
                    can_change_folder && !is_default_root,
                    egui::Button::new(t!("recordings.reset_folder")),
                );
                if !disabled_folder_tip.is_empty() {
                    reset_btn = reset_btn.on_disabled_hover_text(disabled_folder_tip);
                }
                if reset_btn.clicked() {
                    reset_requested = true;
                }

                if ui
                    .add_enabled(
                        !root_unavailable,
                        egui::Button::new(t!("recordings.open_folder")),
                    )
                    .clicked()
                {
                    let open_path = root.clone();
                    rt.spawn_blocking(move || open_in_file_manager(&open_path));
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(scan) = &self.scan_result {
                        ui.strong(t!(
                            "recordings.total",
                            size = format_size_bytes(scan.total_bytes),
                            count = scan.entries.len()
                        ));
                    }
                });
            });

            // Overall finalization progress banner (only when finalizing)
            if let Some(snap) = &finalization {
                ui.separator();
                let current_num = (snap.files_done + 1).min(snap.files_total.max(1));
                ui.horizontal(|ui| {
                    ui.label(t!(
                        "recordings.optimizing_banner",
                        done = current_num,
                        total = snap.files_total.max(1)
                    ));
                    let frac = snap.overall_fraction();
                    let pct = (frac * 100.0).round() as u32;
                    let bar = egui::ProgressBar::new(frac)
                        .text(format!("{pct}%"))
                        .animate(snap.chunks_total == 0);
                    ui.add(bar);
                });
            }

            ui.separator();

            // Recordings table
            let table_height = (ctx.content_rect().height() - 260.0).clamp(100.0, 420.0);
            match &self.scan_result {
                None => {
                    ui.allocate_ui_with_layout(
                        egui::vec2(ui.available_width(), table_height),
                        egui::Layout::centered_and_justified(egui::Direction::LeftToRight),
                        |ui| {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(t!("recordings.scanning"));
                            });
                        },
                    );
                }
                Some(scan) if scan.entries.is_empty() => {
                    ui.allocate_ui_with_layout(
                        egui::vec2(ui.available_width(), table_height),
                        egui::Layout::centered_and_justified(egui::Direction::LeftToRight),
                        |ui| {
                            ui.weak(t!("recordings.empty"));
                        },
                    );
                }
                Some(scan) => {
                    self.draw_table(
                        ui,
                        table_height,
                        &scan.entries,
                        finalization.as_ref(),
                        &mut delete_candidate,
                    );
                }
            }

            if let Some(err) = self.error_message.clone() {
                ui.add_space(6.0);
                ui.colored_label(ui.visuals().error_fg_color, err);
            }

            ui.separator();
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(
                            !has_child_modal && self.folder_picker_rx.is_none(),
                            egui::Button::new(t!("recordings.close")),
                        )
                        .clicked()
                    {
                        close_requested = true;
                    }
                    if ui
                        .add_enabled(
                            self.scan_task.is_none(),
                            egui::Button::new(t!("recordings.refresh")),
                        )
                        .clicked()
                    {
                        refresh_requested = true;
                    }
                });
            });
        });

        if reset_requested {
            self.begin_folder_change(rt, mgr, default_root, true);
        }
        if refresh_requested && self.scan_task.is_none() {
            self.error_message = None;
            self.cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
            self.start_scan(rt, mgr.root(), active_db.map(Path::to_path_buf));
        }
        if let Some(candidate) = delete_candidate {
            self.confirm_delete = Some(candidate);
        }

        // Render child modals on top of the Recordings modal.
        self.draw_confirm_delete(ctx, mgr);
        self.draw_folder_modal(ctx, mgr);

        if (close_requested || modal.should_close())
            && self.confirm_delete.is_none()
            && self.folder_modal.is_none()
            && self.folder_picker_rx.is_none()
        {
            self.open = false;
            self.error_message = None;
        }
    }

    fn draw_table(
        &self,
        ui: &mut egui::Ui,
        table_height: f32,
        entries: &[RecordingEntry],
        finalization: Option<&FinalizationSnapshot>,
        delete_candidate: &mut Option<DeleteConfirm>,
    ) {
        let em = ui.text_style_height(&egui::TextStyle::Body);
        egui::ScrollArea::horizontal()
            .id_salt("recordings_table_hscroll")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                egui_extras::TableBuilder::new(ui)
                    .id_salt("recordings_table")
                    .striped(true)
                    .resizable(false)
                    .min_scrolled_height(table_height.min(180.0))
                    .max_scroll_height(table_height)
                    .auto_shrink([false, false])
                    .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                    .column(Column::exact((em * 8.4).max(120.0)).clip(true)) // Date
                    .column(Column::exact((em * 5.0).max(72.0)).clip(true)) // Simulator
                    .column(Column::remainder().at_least((em * 7.5).max(110.0)).clip(true)) // Track / Car
                    .column(Column::exact((em * 9.5).max(128.0)).clip(true)) // Sessions
                    .column(Column::exact((em * 4.2).max(62.0)).clip(true)) // Size
                    .column(Column::exact((em * 7.4).max(110.0)).clip(true)) // Status + Delete
                    .header((em * 1.4).max(22.0), |mut header| {
                        for title in [
                            t!("recordings.col_date"),
                            t!("recordings.col_sim"),
                            t!("recordings.col_session_info"),
                            t!("recordings.col_sessions"),
                            t!("recordings.col_size"),
                            "",
                        ] {
                            header.col(|ui| {
                                ui.strong(title);
                            });
                        }
                    })
                    .body(|mut body| {
                        for entry in entries {
                            let row_height = if entry.car.is_some() || entry.unreadable {
                                (em * 2.3).max(36.0)
                            } else {
                                (em * 1.7).max(26.0)
                            };
                            body.row(row_height, |mut row| {
                                row.col(|ui| {
                                    ui.label(&entry.date_display)
                                        .on_hover_text(&entry.file_name);
                                });
                                row.col(|ui| {
                                    ui.label(entry.sim.display_name());
                                });
                                row.col(|ui| {
                                    ui.vertical(|ui| {
                                        if entry.unreadable {
                                            ui.add(egui::Label::new(&entry.file_name).truncate())
                                                .on_hover_text(&entry.file_name);
                                            ui.colored_label(
                                                ui.visuals().warn_fg_color,
                                                t!("recordings.status_unreadable"),
                                            );
                                        } else {
                                            let track = entry.track.as_deref().unwrap_or("—");
                                            ui.add(egui::Label::new(track).truncate())
                                                .on_hover_text(track);
                                            if let Some(car) = &entry.car {
                                                ui.add(
                                                    egui::Label::new(
                                                        egui::RichText::new(car).weak().small(),
                                                    )
                                                    .truncate(),
                                                )
                                                .on_hover_text(car);
                                            }
                                        }
                                    });
                                });
                                row.col(|ui| {
                                    let sessions = format_sessions(&entry.sessions);
                                    ui.add(egui::Label::new(&sessions).truncate())
                                        .on_hover_text(&sessions);
                                });
                                row.col(|ui| {
                                    ui.label(format_size_bytes(entry.size_bytes));
                                });
                                row.col(|ui| {
                                    let is_deleting = self.deleting.contains_key(&entry.path);
                                    let optimizing_row = finalization.filter(|snap| {
                                        paths_equivalent(&snap.current_file, &entry.path)
                                    });
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if is_deleting {
                                                ui.spinner();
                                                return;
                                            }
                                            let size = format_size_bytes(entry.size_bytes);
                                            let btn = ui
                                                .add_enabled(
                                                    !entry.is_active,
                                                    egui::Button::new(egui_phosphor::bold::TRASH),
                                                )
                                                .on_hover_text(t!(
                                                    "recordings.delete_hover",
                                                    size = size
                                                ))
                                                .on_disabled_hover_text(t!(
                                                    "recordings.delete_active_hover"
                                                ));
                                            if btn.clicked() {
                                                let label = entry
                                                    .track
                                                    .clone()
                                                    .unwrap_or_else(|| entry.file_name.clone());
                                                *delete_candidate = Some(DeleteConfirm {
                                                    path: entry.path.clone(),
                                                    label,
                                                    date: entry.date_display.clone(),
                                                    size_bytes: entry.size_bytes,
                                                });
                                            }

                                            if entry.is_active {
                                                ui.colored_label(
                                                    ui.visuals().hyperlink_color,
                                                    t!("recordings.status_recording"),
                                                );
                                            } else if let Some(snap) = optimizing_row {
                                                let frac = snap.file_fraction();
                                                let pct = (frac * 100.0).round() as u32;
                                                egui::ProgressBar::new(frac)
                                                    .desired_width((em * 3.8).max(58.0))
                                                    .text(format!("{pct}%"))
                                                    .animate(snap.chunks_total == 0)
                                                    .ui(ui);
                                            } else if entry.is_live {
                                                ui.weak(t!("recordings.status_pending"));
                                            }
                                        },
                                    );
                                });
                            });
                        }
                    });
            });
    }

    fn draw_confirm_delete(&mut self, ctx: &egui::Context, mgr: &RecordingsManager) {
        let Some(confirm) = &self.confirm_delete else {
            return;
        };
        let label = confirm.label.clone();
        let date = confirm.date.clone();
        let size = format_size_bytes(confirm.size_bytes);

        let modal = egui::Modal::new(egui::Id::new("recordings_confirm_delete")).show(ctx, |ui| {
            ui.set_width(380.0);
            ui.heading(t!("recordings.confirm_delete_title"));
            ui.add_space(4.0);
            ui.label(t!(
                "recordings.confirm_delete_body",
                label = label,
                date = date,
                size = size
            ));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let delete = ui.button(t!("recordings.delete_confirm")).clicked();
                let cancel = ui.button(t!("cancel")).clicked();
                (delete, cancel)
            })
            .inner
        });

        let (delete, cancel) = modal.inner;
        if delete {
            if let Some(confirm) = self.confirm_delete.take() {
                self.error_message = None;
                let rx = mgr.delete(confirm.path.clone());
                self.deleting.insert(confirm.path, rx);
            }
        } else if cancel || modal.should_close() {
            self.confirm_delete = None;
        }
    }

    fn draw_folder_modal(&mut self, ctx: &egui::Context, mgr: &RecordingsManager) {
        let Some(modal_state) = &self.folder_modal else {
            return;
        };

        enum Action {
            None,
            Move,
            Keep,
            Cancel,
        }

        let mut action = Action::None;
        let response = egui::Modal::new(egui::Id::new("recordings_folder_change")).show(ctx, |ui| {
            ui.set_width(460.0);
            ui.heading(t!("recordings.move_title"));
            ui.add_space(4.0);

            match modal_state {
                FolderModal::Counting { .. } => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(t!("recordings.scanning"));
                    });
                }
                FolderModal::Confirm {
                    old_root,
                    new_root,
                    count,
                    total_bytes,
                    nested_blocks_move,
                    ..
                } => {
                    ui.label(t!(
                        "recordings.move_body",
                        count = count,
                        size = format_size_bytes(*total_bytes)
                    ));
                    ui.add_space(6.0);
                    ui.weak(t!("recordings.move_from", path = old_root.display()));
                    ui.weak(t!("recordings.move_to", path = new_root.display()));
                    ui.add_space(10.0);

                    ui.horizontal(|ui| {
                        let move_btn = ui
                            .add_enabled(
                                !*nested_blocks_move,
                                egui::Button::new(t!("recordings.move_action")),
                            )
                            .on_disabled_hover_text(t!("recordings.move_nested_hover"));
                        if move_btn.clicked() {
                            action = Action::Move;
                        }
                        if ui.button(t!("recordings.keep_action")).clicked() {
                            action = Action::Keep;
                        }
                        if ui.button(t!("cancel")).clicked() {
                            action = Action::Cancel;
                        }
                    });
                }
                FolderModal::Moving { progress, .. } => {
                    let done = progress.files_done.load(Ordering::Relaxed);
                    let total = progress.files_total.load(Ordering::Relaxed);
                    let frac = progress.fraction();
                    let label = if total > 0 {
                        t!("recordings.moving_progress", done = done, total = total)
                    } else {
                        t!("recordings.scanning").to_owned()
                    };
                    ui.label(label);
                    ui.add_space(6.0);
                    let pct = (frac * 100.0).round() as u32;
                    egui::ProgressBar::new(frac)
                        .text(format!("{pct}%"))
                        .animate(total == 0)
                        .ui(ui);
                }
                FolderModal::Failed {
                    message,
                    switch_without_moving,
                } => {
                    ui.colored_label(ui.visuals().error_fg_color, message);
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if switch_without_moving.is_some()
                            && ui.button(t!("recordings.keep_action")).clicked()
                        {
                            action = Action::Keep;
                        }
                        if ui.button(t!("recordings.close")).clicked() {
                            action = Action::Cancel;
                        }
                    });
                }
            }
        });

        let dismissible = matches!(
            self.folder_modal,
            Some(FolderModal::Confirm { .. } | FolderModal::Failed { .. })
        );
        if dismissible && response.should_close() {
            action = Action::Cancel;
        }

        match action {
            Action::None => {}
            Action::Cancel => {
                self.folder_modal = None;
            }
            Action::Move | Action::Keep => {
                let move_existing = matches!(action, Action::Move);
                let target = match self.folder_modal.take() {
                    Some(FolderModal::Confirm {
                        new_root,
                        reset_to_default,
                        ..
                    }) => Some((new_root, reset_to_default)),
                    Some(FolderModal::Failed {
                        switch_without_moving: Some((new_root, reset_to_default)),
                        ..
                    }) if !move_existing => Some((new_root, reset_to_default)),
                    _ => None,
                };
                if let Some((new_root, reset_to_default)) = target {
                    let progress = Arc::new(MoveProgress::default());
                    let rx = mgr.change_root(
                        new_root,
                        reset_to_default,
                        move_existing,
                        progress.clone(),
                    );
                    self.folder_modal = Some(FolderModal::Moving { progress, rx });
                }
            }
        }
    }
}

fn format_root_invalid(err: RootChangeInvalid) -> String {
    match err {
        RootChangeInvalid::SameFolder => t!("recordings.same_folder").to_owned(),
        RootChangeInvalid::NotAbsolute => t!("recordings.err_not_absolute").to_owned(),
        RootChangeInvalid::NestedFolder => t!("recordings.move_nested_hover").to_owned(),
        RootChangeInvalid::NetworkPath => t!("recordings.err_network_path").to_owned(),
    }
}

fn format_delete_error(err: &DeleteError) -> String {
    match err {
        DeleteError::InvalidPath => t!("recordings.err_delete_invalid").to_owned(),
        DeleteError::ActiveRecording => t!("recordings.delete_active_hover").to_owned(),
        DeleteError::NotFound => t!("recordings.err_delete_not_found").to_owned(),
        DeleteError::ManagerStopped => t!("recordings.err_manager_stopped").to_owned(),
        DeleteError::Io(msg) => msg.clone(),
    }
}

fn format_move_error(err: &MoveError) -> String {
    let detail = match &err.kind {
        MoveErrorKind::SimRunning => t!("recordings.err_sim_running").to_owned(),
        MoveErrorKind::Invalid(invalid) => format_root_invalid(*invalid),
        MoveErrorKind::DestinationUnwritable(e) => {
            t!("recordings.err_unwritable", error = e)
        }
        MoveErrorKind::Collision(path) => {
            t!("recordings.err_collision", path = path.display())
        }
        MoveErrorKind::Cancelled => t!("recordings.err_cancelled").to_owned(),
        MoveErrorKind::PersistFailed(e) => t!("recordings.err_persist", error = e),
        MoveErrorKind::ManagerStopped => t!("recordings.err_manager_stopped").to_owned(),
        MoveErrorKind::Io(e) => e.clone(),
    };
    let base = t!("recordings.move_failed", error = detail);
    if err.rollback_failed > 0 {
        t!(
            "recordings.move_rollback_warning",
            error = base,
            count = err.rollback_failed
        )
    } else {
        base
    }
}

/// Formats byte counts cleanly for recordings (`KB` / `MB` / `GB`).
pub fn format_size_bytes(bytes: u64) -> String {
    if bytes < 1_000_000 {
        format!("{} KB", bytes / 1024)
    } else if bytes < 10_000_000 {
        format!("{:.1} MB", bytes as f64 / 1e6)
    } else if bytes < 1_000_000_000 {
        format!("{:.0} MB", bytes as f64 / 1e6)
    } else {
        format!("{:.2} GB", bytes as f64 / 1e9)
    }
}

/// Formats distinct session type strings (`practice`, `qualifying`, `race`, etc.) into localized
/// comma-separated labels.
pub fn format_sessions(sessions: &[String]) -> String {
    if sessions.is_empty() {
        return "—".to_owned();
    }
    sessions
        .iter()
        .map(|s| match s.to_ascii_lowercase().as_str() {
            "test" => t!("recordings.session_test").to_owned(),
            "practice" => t!("recordings.session_practice").to_owned(),
            "qualifying" => t!("recordings.session_qualifying").to_owned(),
            "warmup" => t!("recordings.session_warmup").to_owned(),
            "race" => t!("recordings.session_race").to_owned(),
            _ => s.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Opens a native, non-blocking OS folder picker parented to `window` via SDL3's documented
/// `SDL_ShowOpenFolderDialog` C API (passing `NULL` for `default_location`, which SDL3 documents
/// explicitly). Must be called from the main thread.
pub fn show_open_folder_dialog(
    window: &sdl3::video::Window,
) -> oneshot::Receiver<Result<Option<PathBuf>, String>> {
    let (tx, rx) = oneshot::channel();
    let userdata = Box::into_raw(Box::new(tx)) as *mut c_void;

    // SAFETY: called on the main thread per SDL3 docs; `userdata` is reclaimed exactly once inside
    // `folder_dialog_callback` (which SDL3 documents as invoked once, possibly from another thread,
    // and `oneshot::Sender` is `Send`); `default_location` is NULL per `SDL_dialog.h`.
    unsafe {
        sdl3::sys::dialog::SDL_ShowOpenFolderDialog(
            Some(folder_dialog_callback),
            userdata,
            window.raw(),
            ptr::null(),
            false,
        );
    }
    rx
}

unsafe extern "C" fn folder_dialog_callback(
    userdata: *mut c_void,
    filelist: *const *const c_char,
    _filter: c_int,
) {
    if userdata.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `userdata` was created with `Box::into_raw` for this single callback invocation.
        let tx = unsafe {
            Box::from_raw(userdata as *mut oneshot::Sender<Result<Option<PathBuf>, String>>)
        };
        let outcome = if filelist.is_null() {
            Err(sdl3::get_error().to_string())
        } else {
            // SAFETY: SDL3 documents `filelist` as a NULL-terminated array of UTF-8 C strings.
            let first = unsafe { *filelist };
            if first.is_null() {
                Ok(None)
            } else {
                // SAFETY: `first` is a valid NUL-terminated UTF-8 C string for the callback call.
                match unsafe { CStr::from_ptr(first) }.to_str() {
                    Ok(path) if !path.is_empty() => Ok(Some(PathBuf::from(path))),
                    Ok(_) => Ok(None),
                    Err(e) => Err(e.to_string()),
                }
            }
        };
        let _ = tx.send(outcome);
    }));
}

fn open_in_file_manager(path: &Path) {
    let _ = std::fs::create_dir_all(path);
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer.exe").arg(path).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(path).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(path).spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recordings::{RootChangeInvalid, validate_root_change};
    use std::fs;

    #[test]
    fn format_size_bytes_scales_kb_mb_gb() {
        assert_eq!(format_size_bytes(0), "0 KB");
        assert_eq!(format_size_bytes(512 * 1024), "512 KB");
        assert_eq!(format_size_bytes(4_500_000), "4.5 MB");
        assert_eq!(format_size_bytes(31_400_000), "31 MB");
        assert_eq!(format_size_bytes(1_550_000_000), "1.55 GB");
    }

    #[test]
    fn session_type_labels_map_known_and_unknown_values() {
        let joined = format_sessions(&[
            "practice".into(),
            "qualifying".into(),
            "race".into(),
            "test".into(),
            "warmup".into(),
            "custom_heat".into(),
        ]);
        assert!(joined.contains(t!("recordings.session_practice")));
        assert!(joined.contains(t!("recordings.session_race")));
        assert!(joined.contains("custom_heat"));
        assert_eq!(format_sessions(&[]), "—");
    }

    #[test]
    fn validate_root_change_rejects_equal_and_nested_paths() {
        let base = tempfile::tempdir().unwrap();
        let old_root = base.path().join("recordings");
        assert_eq!(
            validate_root_change(&old_root, &old_root, false),
            Err(RootChangeInvalid::SameFolder)
        );
        assert_eq!(
            validate_root_change(&old_root, &old_root.join("lmu").join("nested"), true),
            Err(RootChangeInvalid::NestedFolder)
        );
        assert_eq!(
            validate_root_change(&old_root, base.path(), true),
            Err(RootChangeInvalid::NestedFolder)
        );
        assert!(validate_root_change(&old_root, &base.path().join("other"), true).is_ok());
    }

    #[test]
    fn failed_count_task_shows_error_modal_instead_of_switching_root() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let base = tempfile::tempdir().unwrap();
        let old_root = base.path().join("file_not_dir");
        let new_root = base.path().join("dest");
        fs::write(&old_root, b"not a directory").unwrap();

        let mgr = RecordingsManager::start(old_root.clone());
        let mut win = RecordingsWindow::default();
        win.open();
        win.begin_folder_change(rt.handle(), &mgr, new_root, false);

        while matches!(win.folder_modal, Some(FolderModal::Counting { .. })) {
            std::thread::sleep(std::time::Duration::from_millis(10));
            assert!(win.poll(rt.handle(), Some(&mgr), None, false).is_none());
        }
        assert!(
            matches!(
                win.folder_modal,
                Some(FolderModal::Failed {
                    switch_without_moving: Some(_),
                    ..
                })
            ),
            "count failure must show Failed modal with explicit switch-without-moving recovery option"
        );
        assert_eq!(mgr.root(), old_root);
    }

    #[test]
    fn recordings_window_rescans_when_active_db_rotates_while_open() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let root = tempfile::tempdir().unwrap();
        let lmu = root.path().join("lmu");
        fs::create_dir_all(&lmu).unwrap();
        let live1 = lmu.join("20261218-130000Z-99990001.live.db");
        let live2 = lmu.join("20261218-130500Z-99990002.live.db");
        fs::write(&live1, b"").unwrap();
        fs::write(&live2, b"").unwrap();

        let mgr = RecordingsManager::start(root.path().to_path_buf());
        let mut win = RecordingsWindow::default();
        win.open();

        // First poll starts scan for active_db = Some(live1).
        let _ = win.poll(rt.handle(), Some(&mgr), Some(&live1), true);
        while win.scan_task.is_some() {
            std::thread::sleep(std::time::Duration::from_millis(10));
            let _ = win.poll(rt.handle(), Some(&mgr), Some(&live1), true);
        }
        let gen1 = win.scan_gen;

        // Rotating active_db -> live2 while sim stays running must trigger a rescan.
        let _ = win.poll(rt.handle(), Some(&mgr), Some(&live2), true);
        assert!(
            win.scan_task.is_some(),
            "rotating active_db while window is open must trigger a fresh scan"
        );
        while win.scan_task.is_some() {
            std::thread::sleep(std::time::Duration::from_millis(10));
            let _ = win.poll(rt.handle(), Some(&mgr), Some(&live2), true);
        }
        assert!(win.scan_gen > gen1);
    }
}
