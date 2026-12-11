//! Sexta sección del sidebar: gestor Master-Detail multi-simulador.
//!
//! Muestra todos los simuladores soportados y en hoja de ruta (`GameId::ALL`),
//! agrupando en la columna izquierda los detectados automáticamente en el sistema
//! y el catálogo completo (incluyendo simuladores marcados como "Próximamente").

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::mpsc;

use eframe::egui::{self, CornerRadius, RichText, Sense, Stroke, Ui, Vec2};
use x56_core::{
    adapter_for, all_game_descriptors, t, FullProfile, GameAuditReport, GameDescriptor, GameError,
    GameExportOptions, GameExportReport, GameId, GameImportOptions, GameImportReport,
    GameInstallation, ImportMode, ModeSlot,
};

use crate::icons;
use crate::theme::{
    self, COLOR_BORDER_SUBTLE, COLOR_NEGATIVE, COLOR_POSITIVE, COLOR_SURFACE_CONTAINER,
    COLOR_SURFACE_HIGH, COLOR_TEXT_MUTED, COLOR_TEXT_PRIMARY, COLOR_TEXT_SECONDARY, COLOR_WARNING,
    FONT_BODY, FONT_META, FONT_SMALL, RADIUS_CONTROL, SPACE_MD, SPACE_SM, SPACE_XS,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SimDialogMode {
    PickFile,
    SaveExport,
}

/// Estado aislado por simulador para evitar filtraciones al cambiar entre juegos.
#[derive(Debug, Clone)]
pub struct GameTabState {
    pub preset_name_input: String,
    pub sub_target_input: String,
    pub strip_conflicting_interface0: bool,
    pub activate_preset: bool,
    pub create_backup: bool,
    pub selected_installation_idx: usize,
    pub selected_file: Option<PathBuf>,
    pub last_audit: Option<GameAuditReport>,
    pub status_message: Option<(String, bool)>,
}

impl Default for GameTabState {
    fn default() -> Self {
        Self {
            preset_name_input: "X56DeckCustom".to_string(),
            sub_target_input: String::new(),
            strip_conflicting_interface0: true,
            activate_preset: false,
            create_backup: true,
            selected_installation_idx: 0,
            selected_file: None,
            last_audit: None,
            status_message: None,
        }
    }
}

/// Petición diferida de un trabajo en segundo plano que requiere un snapshot de [`FullProfile`].
#[derive(Debug, Clone)]
pub enum SimulatorJobRequest {
    Audit { game: GameId },
    ImportLink { game: GameId },
    ExportToFile { game: GameId, dest: PathBuf },
    Inject { game: GameId },
}

impl SimulatorJobRequest {
    pub fn game(&self) -> GameId {
        match self {
            Self::Audit { game }
            | Self::ImportLink { game }
            | Self::ExportToFile { game, .. }
            | Self::Inject { game } => *game,
        }
    }
}

enum WorkerResult {
    DetectAll(BTreeMap<GameId, Vec<GameInstallation>>),
    Audit {
        game: GameId,
        result: Result<GameAuditReport, GameError>,
    },
    Import {
        game: GameId,
        result: Result<(Box<FullProfile>, GameImportReport, Option<GameAuditReport>), GameError>,
    },
    Export {
        game: GameId,
        dest: PathBuf,
        result: Result<GameExportReport, GameError>,
    },
    Inject {
        game: GameId,
        result: Result<
            (
                GameExportReport,
                Vec<GameInstallation>,
                Option<GameAuditReport>,
            ),
            GameError,
        >,
    },
}

/// Acción devuelta por [`SimulatorsTab::ui`] o [`SimulatorsTab::poll_background`] hacia [`crate::app::X56App`].
pub enum SimulatorsAction {
    None,
    RequestJob(SimulatorJobRequest),
    ProfileUpdated {
        profile: Box<FullProfile>,
        message: String,
    },
    TargetGameChanged {
        game: GameId,
        message: String,
    },
    BannerMessage {
        message: String,
        is_error: bool,
    },
}

pub struct SimulatorsTab {
    pub selected_game: GameId,
    pub installations_by_game: BTreeMap<GameId, Vec<GameInstallation>>,
    pub states: BTreeMap<GameId, GameTabState>,
    initial_detect_pending: bool,
    refreshing_all: bool,
    busy_games: BTreeSet<GameId>,
    worker_tx: mpsc::Sender<WorkerResult>,
    worker_rx: mpsc::Receiver<WorkerResult>,
    dialog_rx: Option<mpsc::Receiver<(SimDialogMode, GameId, Option<PathBuf>)>>,
    dialog_game: Option<GameId>,
}

impl Default for SimulatorsTab {
    fn default() -> Self {
        Self::new()
    }
}

impl SimulatorsTab {
    /// Crea la pestaña programando la detección inicial en segundo plano (sin bloquear el arranque).
    pub fn new() -> Self {
        let mut tab = Self::new_empty();
        tab.initial_detect_pending = true;
        tab
    }

    /// Crea la pestaña vacía sin lanzar detección de sistema de archivos (útil para tests headless).
    pub fn new_empty() -> Self {
        let (worker_tx, worker_rx) = mpsc::channel();
        Self {
            selected_game: GameId::EliteDangerous,
            installations_by_game: BTreeMap::new(),
            states: BTreeMap::new(),
            initial_detect_pending: false,
            refreshing_all: false,
            busy_games: BTreeSet::new(),
            worker_tx,
            worker_rx,
            dialog_rx: None,
            dialog_game: None,
        }
    }

    /// Acceso de solo lectura al estado aislado de un simulador (en pruebas).
    #[cfg(test)]
    pub fn state_for(&self, game: GameId) -> Option<&GameTabState> {
        self.states.get(&game)
    }

    /// Acceso mutable al estado aislado de un simulador (creándolo con valores por defecto si falta).
    #[cfg(test)]
    pub fn state_mut(&mut self, game: GameId) -> &mut GameTabState {
        self.states.entry(game).or_default()
    }

    /// Indica si hay un escaneo global o un trabajo activo para el simulador indicado.
    pub fn is_game_busy(&self, game: GameId) -> bool {
        self.refreshing_all || self.busy_games.contains(&game) || self.dialog_game == Some(game)
    }

    /// Inicia una re-detección completa de todos los simuladores en un hilo secundario.
    pub fn request_refresh_all(&mut self, ctx: &egui::Context) {
        self.initial_detect_pending = false;
        if self.refreshing_all {
            return;
        }
        self.refreshing_all = true;
        let tx = self.worker_tx.clone();
        let ctx = ctx.clone();

        std::thread::spawn(move || {
            let mut found_map = BTreeMap::new();
            for desc in all_game_descriptors() {
                if !desc.capabilities.implemented {
                    continue;
                }
                let found = adapter_for(desc.id).detect();
                if !found.is_empty() {
                    found_map.insert(desc.id, found);
                }
            }
            let _ = tx.send(WorkerResult::DetectAll(found_map));
            ctx.request_repaint();
        });
    }

    /// Aplica las instalaciones detectadas para un simulador, podando archivos borrados/inexistentes.
    pub(crate) fn apply_detections_for_game(&mut self, game: GameId, found: Vec<GameInstallation>) {
        let state = self.states.entry(game).or_default();
        if let Some(ref sel) = state.selected_file {
            let still_in_detected = found.iter().any(|i| i.files.iter().any(|f| &f.path == sel));
            if !still_in_detected && !sel.is_file() {
                state.selected_file = None;
                state.last_audit = None;
            }
        }
        if state.selected_file.is_none() {
            state.selected_file = found.first().and_then(|i| i.active_file.clone());
        }
        if state.selected_installation_idx >= found.len() {
            state.selected_installation_idx = 0;
        }
        if let Some(ref sel) = state.selected_file {
            if let Some(idx) = found.iter().position(|i| {
                i.files.iter().any(|f| &f.path == sel) || sel.starts_with(&i.config_dir)
            }) {
                state.selected_installation_idx = idx;
            }
        }
        if found.is_empty() {
            self.installations_by_game.remove(&game);
        } else {
            self.installations_by_game.insert(game, found);
        }
    }

    /// Sincroniza el simulador seleccionado desde `FullProfile::target_game`.
    /// Si es `None`, vuelve al simulador predeterminado (`GameId::EliteDangerous`).
    pub fn sync_from_target_game(&mut self, target_game: Option<&str>) {
        self.selected_game = target_game
            .and_then(GameId::from_slug)
            .unwrap_or(GameId::EliteDangerous);
    }

    /// Limpia resultados de auditoría y mensajes de estado potencialmente obsoletos
    /// (p. ej. tras cargar un perfil o editar celdas en Programación).
    pub fn invalidate_audit_cache(&mut self) {
        for state in self.states.values_mut() {
            state.last_audit = None;
            state.status_message = None;
        }
    }

    fn selected_file_for(&self, game: GameId) -> Option<PathBuf> {
        self.states.get(&game).and_then(|s| s.selected_file.clone())
    }

    fn sub_target_for(&self, game: GameId) -> Option<String> {
        self.states
            .get(&game)
            .map(|s| s.sub_target_input.trim())
            .filter(|s| !s.is_empty())
            .map(String::from)
    }

    fn export_options_for(&self, game: GameId) -> GameExportOptions {
        let state = self.states.get(&game).cloned().unwrap_or_default();
        let preset = state.preset_name_input.trim();
        let sub = state.sub_target_input.trim();
        GameExportOptions {
            preset_name: if preset.is_empty() {
                None
            } else {
                Some(preset.to_string())
            },
            keyboard_layout: None,
            sub_target: if sub.is_empty() {
                None
            } else {
                Some(sub.to_string())
            },
            strip_conflicting_interface0: state.strip_conflicting_interface0,
            activate_preset: state.activate_preset,
            create_backup: state.create_backup,
        }
    }

    /// Resuelve la instalación destino asociada al archivo seleccionado o al índice activo.
    pub(crate) fn resolve_target_installation(&self, game: GameId) -> Option<&GameInstallation> {
        let installations = self.installations_by_game.get(&game)?;
        if installations.is_empty() {
            return None;
        }
        let state = self.states.get(&game);
        if let Some(sel_file) = state.and_then(|s| s.selected_file.as_ref()) {
            if let Some(inst) = installations.iter().find(|i| {
                i.files.iter().any(|bf| &bf.path == sel_file) || sel_file.starts_with(&i.config_dir)
            }) {
                return Some(inst);
            }
        }
        let idx = state.map(|s| s.selected_installation_idx).unwrap_or(0);
        installations.get(idx).or_else(|| installations.first())
    }

    /// Despacha un trabajo de I/O en segundo plano usando un snapshot de [`FullProfile`].
    pub fn start_job(
        &mut self,
        req: SimulatorJobRequest,
        profile: FullProfile,
        ctx: egui::Context,
    ) {
        let game = req.game();
        if self.refreshing_all || self.busy_games.contains(&game) {
            return;
        }

        let tx = self.worker_tx.clone();
        match req {
            SimulatorJobRequest::Audit { game } => {
                self.busy_games.insert(game);
                let selected = self.selected_file_for(game);
                let sub_target = self.sub_target_for(game);
                std::thread::spawn(move || {
                    let adapter = adapter_for(game);
                    let result = adapter.audit_with_sub_target(
                        &profile,
                        selected.as_deref(),
                        sub_target.as_deref(),
                    );
                    let _ = tx.send(WorkerResult::Audit { game, result });
                    ctx.request_repaint();
                });
            }
            SimulatorJobRequest::ImportLink { game } => {
                self.busy_games.insert(game);
                let selected = self.selected_file_for(game);
                let sub_target = self.sub_target_for(game);
                std::thread::spawn(move || {
                    let adapter = adapter_for(game);
                    let mut updated = profile;
                    let opts = GameImportOptions {
                        mode: ImportMode::LinkExisting {
                            sync_keys_from_binds: false,
                        },
                        sub_target: sub_target.clone(),
                    };
                    let result = adapter
                        .import(&mut updated, selected.as_deref(), &opts)
                        .map(|rep| {
                            let audit_rep = adapter
                                .audit_with_sub_target(
                                    &updated,
                                    selected.as_deref(),
                                    sub_target.as_deref(),
                                )
                                .ok();
                            (Box::new(updated), rep, audit_rep)
                        });
                    let _ = tx.send(WorkerResult::Import { game, result });
                    ctx.request_repaint();
                });
            }
            SimulatorJobRequest::ExportToFile { game, dest } => {
                self.busy_games.insert(game);
                let template = self.selected_file_for(game);
                let opts = self.export_options_for(game);
                std::thread::spawn(move || {
                    let adapter = adapter_for(game);
                    let result =
                        adapter.export_to_file(&profile, template.as_deref(), &dest, &opts);
                    let _ = tx.send(WorkerResult::Export { game, dest, result });
                    ctx.request_repaint();
                });
            }
            SimulatorJobRequest::Inject { game } => {
                let Some(dir) = self
                    .resolve_target_installation(game)
                    .map(|i| i.config_dir.clone())
                else {
                    return;
                };
                self.busy_games.insert(game);
                let template = self.selected_file_for(game);
                let opts = self.export_options_for(game);
                std::thread::spawn(move || {
                    let adapter = adapter_for(game);
                    let result = adapter
                        .inject(&profile, template.as_deref(), Some(&dir), &opts)
                        .map(|report| {
                            // Re-detectar únicamente este simulador tras la inyección.
                            let installations = adapter.detect();
                            let audit_target =
                                report.output_path.as_deref().or(template.as_deref());
                            let audit_rep = adapter
                                .audit_with_sub_target(
                                    &profile,
                                    audit_target,
                                    opts.sub_target.as_deref(),
                                )
                                .ok();
                            (report, installations, audit_rep)
                        });
                    let _ = tx.send(WorkerResult::Inject { game, result });
                    ctx.request_repaint();
                });
            }
        }
    }

    fn spawn_dialog(&mut self, mode: SimDialogMode, desc: &GameDescriptor, ctx: egui::Context) {
        let game = desc.id;
        if self.dialog_rx.is_some() || self.is_game_busy(game) {
            return;
        }
        let exts: Vec<String> = desc
            .capabilities
            .file_extensions
            .iter()
            .map(|e| (*e).to_string())
            .collect();
        let start_dir = self
            .selected_file_for(game)
            .as_ref()
            .and_then(|p| p.parent().map(PathBuf::from))
            .or_else(|| {
                self.resolve_target_installation(game)
                    .map(|i| i.config_dir.clone())
            });

        let adapter = adapter_for(game);
        let base_name = self
            .states
            .get(&game)
            .map(|s| s.preset_name_input.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("X56DeckCustom");
        let default_file = adapter.default_export_file_name(base_name);

        let (tx, rx) = mpsc::channel();
        self.dialog_rx = Some(rx);
        self.dialog_game = Some(game);

        std::thread::spawn(move || {
            let filter_all = t!("filter-all");
            let ext_refs: Vec<&str> = exts.iter().map(String::as_str).collect();
            let mut dialog = rfd::FileDialog::new();
            if !ext_refs.is_empty() {
                let filter_label = format!("{} (*.{})", game.display_name(), ext_refs.join(", *."));
                dialog = dialog.add_filter(&filter_label, &ext_refs);
            }
            dialog = dialog.add_filter(&filter_all, &["*"]);
            if let Some(dir) = start_dir {
                if dir.is_dir() {
                    dialog = dialog.set_directory(dir);
                }
            }
            let picked = match mode {
                SimDialogMode::PickFile => {
                    dialog.set_title(t!("sim-dialog-pick-title")).pick_file()
                }
                SimDialogMode::SaveExport => dialog
                    .set_title(t!("sim-dialog-save-title"))
                    .set_file_name(&default_file)
                    .save_file(),
            };
            let _ = tx.send((mode, game, picked));
            ctx.request_repaint();
        });
    }

    /// Drena de forma no bloqueante resultados de diálogos `rfd` y trabajadores en segundo plano.
    /// Debe invocarse en cada frame desde [`crate::app::X56App`] con independencia del subsistema activo.
    pub fn poll_background(&mut self, ctx: &egui::Context) -> Vec<SimulatorsAction> {
        if self.initial_detect_pending {
            self.initial_detect_pending = false;
            self.request_refresh_all(ctx);
        }

        let mut actions = Vec::new();

        // 1. Poll rfd dialog channel
        if let Some(rx) = self.dialog_rx.as_ref() {
            match rx.try_recv() {
                Ok((mode, game, Some(path))) => {
                    self.dialog_rx = None;
                    self.dialog_game = None;
                    match mode {
                        SimDialogMode::PickFile => {
                            let matched_idx = self.installations_by_game.get(&game).and_then(|v| {
                                v.iter().position(|i| {
                                    i.files.iter().any(|bf| bf.path == path)
                                        || path.starts_with(&i.config_dir)
                                })
                            });
                            let state = self.states.entry(game).or_default();
                            state.selected_file = Some(path);
                            state.last_audit = None;
                            if let Some(idx) = matched_idx {
                                state.selected_installation_idx = idx;
                            }
                            actions.push(SimulatorsAction::RequestJob(
                                SimulatorJobRequest::Audit { game },
                            ));
                        }
                        SimDialogMode::SaveExport => {
                            let adapter = adapter_for(game);
                            let desc = adapter.descriptor();
                            let final_path = if path.extension().is_some() {
                                path
                            } else if let Some(stem) = path.file_name().and_then(|n| n.to_str()) {
                                path.with_file_name(adapter.default_export_file_name(stem))
                            } else {
                                let default_ext = desc
                                    .capabilities
                                    .file_extensions
                                    .first()
                                    .copied()
                                    .unwrap_or("xml");
                                let mut s = path.display().to_string();
                                s.push('.');
                                s.push_str(default_ext);
                                PathBuf::from(s)
                            };
                            actions.push(SimulatorsAction::RequestJob(
                                SimulatorJobRequest::ExportToFile {
                                    game,
                                    dest: final_path,
                                },
                            ));
                        }
                    }
                }
                Ok((_, _, None)) | Err(mpsc::TryRecvError::Disconnected) => {
                    self.dialog_rx = None;
                    self.dialog_game = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }

        // 2. Drain background worker results
        while let Ok(res) = self.worker_rx.try_recv() {
            match res {
                WorkerResult::DetectAll(map) => {
                    self.refreshing_all = false;
                    for game in GameId::ALL {
                        let found = map.get(&game).cloned().unwrap_or_default();
                        self.apply_detections_for_game(game, found);
                    }
                }
                WorkerResult::Audit { game, result } => {
                    self.busy_games.remove(&game);
                    match result {
                        Ok(report) => {
                            let matched_s = report.matched_cells.to_string();
                            let total_s = report.total_cells_checked.to_string();
                            let (msg, is_err) = if report.is_clean() {
                                (
                                    t!(
                                        "elite-status-audit-ok",
                                        "matched" => &matched_s,
                                        "total" => &total_s
                                    ),
                                    false,
                                )
                            } else {
                                let c_s = report.interface0_conflicts.len().to_string();
                                let m_s = report.missing_keys.len().to_string();
                                let mm_s = report.mismatched_actions.len().to_string();
                                let mut base = t!(
                                    "elite-status-audit-issues",
                                    "conflicts" => &c_s,
                                    "missing" => &m_s,
                                    "mismatches" => &mm_s
                                );
                                if !report.native_binding_errors.is_empty() {
                                    let n_s = report.native_binding_errors.len().to_string();
                                    base.push_str(" · ");
                                    base.push_str(&t!(
                                        "sim-audit-native-errors",
                                        "count" => &n_s
                                    ));
                                }
                                (base, true)
                            };
                            let state = self.states.entry(game).or_default();
                            state.last_audit = Some(report);
                            state.status_message = Some((msg.clone(), is_err));
                            actions.push(SimulatorsAction::BannerMessage {
                                message: msg,
                                is_error: is_err,
                            });
                        }
                        Err(err) => {
                            let err_s = err.to_string();
                            let msg = t!(
                                "sim-status-err",
                                "game" => game.display_name(),
                                "err" => &err_s
                            );
                            let state = self.states.entry(game).or_default();
                            state.status_message = Some((msg.clone(), true));
                            actions.push(SimulatorsAction::BannerMessage {
                                message: msg,
                                is_error: true,
                            });
                        }
                    }
                }
                WorkerResult::Import { game, result } => {
                    self.busy_games.remove(&game);
                    match result {
                        Ok((updated, rep, audit_rep)) => {
                            let linked_s = rep.cells_linked.to_string();
                            let synced_s = rep.cells_keys_synced.to_string();
                            let msg = t!(
                                "sim-status-import-ok",
                                "game" => game.display_name(),
                                "linked" => &linked_s,
                                "synced" => &synced_s
                            );
                            let state = self.states.entry(game).or_default();
                            if let Some(audit) = audit_rep {
                                state.last_audit = Some(audit);
                            }
                            state.status_message = Some((msg.clone(), false));
                            actions.push(SimulatorsAction::ProfileUpdated {
                                profile: updated,
                                message: msg,
                            });
                        }
                        Err(err) => {
                            let err_s = err.to_string();
                            let msg = t!(
                                "sim-status-err",
                                "game" => game.display_name(),
                                "err" => &err_s
                            );
                            let state = self.states.entry(game).or_default();
                            state.status_message = Some((msg.clone(), true));
                            actions.push(SimulatorsAction::BannerMessage {
                                message: msg,
                                is_error: true,
                            });
                        }
                    }
                }
                WorkerResult::Export { game, dest, result } => {
                    self.busy_games.remove(&game);
                    match result {
                        Ok(report) => {
                            let upd_s = report.actions_updated.len().to_string();
                            let path_s = dest.display().to_string();
                            let msg = t!(
                                "sim-status-export-ok",
                                "game" => game.display_name(),
                                "updated" => &upd_s,
                                "path" => &path_s
                            );
                            let state = self.states.entry(game).or_default();
                            state.status_message = Some((msg.clone(), false));
                            actions.push(SimulatorsAction::BannerMessage {
                                message: msg,
                                is_error: false,
                            });
                        }
                        Err(err) => {
                            let err_s = err.to_string();
                            let msg = t!(
                                "sim-status-err",
                                "game" => game.display_name(),
                                "err" => &err_s
                            );
                            let state = self.states.entry(game).or_default();
                            state.status_message = Some((msg.clone(), true));
                            actions.push(SimulatorsAction::BannerMessage {
                                message: msg,
                                is_error: true,
                            });
                        }
                    }
                }
                WorkerResult::Inject { game, result } => {
                    self.busy_games.remove(&game);
                    match result {
                        Ok((report, installations, audit_rep)) => {
                            self.apply_detections_for_game(game, installations);
                            let matched_idx = report.output_path.as_ref().and_then(|out_p| {
                                self.installations_by_game.get(&game).and_then(|v| {
                                    v.iter().position(|i| {
                                        i.files.iter().any(|bf| &bf.path == out_p)
                                            || out_p.starts_with(&i.config_dir)
                                    })
                                })
                            });
                            let state = self.states.entry(game).or_default();
                            if let Some(ref out_p) = report.output_path {
                                state.selected_file = Some(out_p.clone());
                            }
                            if let Some(idx) = matched_idx {
                                state.selected_installation_idx = idx;
                            }
                            if let Some(audit) = audit_rep {
                                state.last_audit = Some(audit);
                            }
                            let upd_s = report.actions_updated.len().to_string();
                            let str_s = report.conflicts_stripped.len().to_string();
                            let path_s = report
                                .output_path
                                .as_ref()
                                .map(|p| p.display().to_string())
                                .unwrap_or_default();
                            let msg = t!(
                                "sim-status-inject-ok",
                                "game" => game.display_name(),
                                "preset" => &report.preset_name,
                                "updated" => &upd_s,
                                "stripped" => &str_s,
                                "path" => &path_s
                            );
                            state.status_message = Some((msg.clone(), false));
                            actions.push(SimulatorsAction::BannerMessage {
                                message: msg,
                                is_error: false,
                            });
                        }
                        Err(err) => {
                            let err_s = err.to_string();
                            let msg = t!(
                                "sim-status-err",
                                "game" => game.display_name(),
                                "err" => &err_s
                            );
                            let state = self.states.entry(game).or_default();
                            state.status_message = Some((msg.clone(), true));
                            actions.push(SimulatorsAction::BannerMessage {
                                message: msg,
                                is_error: true,
                            });
                        }
                    }
                }
            }
        }

        actions
    }

    pub fn ui(&mut self, ui: &mut Ui, target_game: Option<&str>) -> SimulatorsAction {
        let mut action = SimulatorsAction::None;
        let descriptors = all_game_descriptors();
        let avail_w = ui.available_width();
        let is_narrow = avail_w < 860.0;

        if !is_narrow {
            ui.horizontal_top(|ui| {
                let master_w = 248.0;
                ui.allocate_ui_with_layout(
                    Vec2::new(master_w, ui.available_height()),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        self.render_master_list(ui, &descriptors, target_game, false);
                    },
                );
                ui.add_space(SPACE_MD);
                let detail_w = (ui.available_width()).max(320.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(detail_w, ui.available_height()),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        let inner = self.render_detail_panel(ui, &descriptors, target_game);
                        if !matches!(inner, SimulatorsAction::None) {
                            action = inner;
                        }
                    },
                );
            });
        } else {
            self.render_master_list(ui, &descriptors, target_game, true);
            ui.add_space(SPACE_MD);
            let inner = self.render_detail_panel(ui, &descriptors, target_game);
            if !matches!(inner, SimulatorsAction::None) {
                action = inner;
            }
        }

        action
    }

    fn render_master_list(
        &mut self,
        ui: &mut Ui,
        descriptors: &[GameDescriptor],
        target_game: Option<&str>,
        is_narrow: bool,
    ) {
        theme::card_frame().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                theme::section_heading(ui, &t!("sim-master-title"));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let refresh_lbl = icons::REFRESH_CW.to_string();
                    let refresh_clicked = ui
                        .add_enabled_ui(!self.refreshing_all, |ui| {
                            theme::ghost_button(ui, &refresh_lbl)
                                .on_hover_text(t!("elite-refresh"))
                                .clicked()
                        })
                        .inner;
                    if refresh_clicked {
                        self.request_refresh_all(ui.ctx());
                    }
                    if self.refreshing_all {
                        ui.add(egui::Spinner::new().size(14.0));
                    }
                });
            });
            ui.add_space(SPACE_SM);

            let detected: Vec<&GameDescriptor> = descriptors
                .iter()
                .filter(|d| {
                    self.installations_by_game
                        .get(&d.id)
                        .is_some_and(|v| !v.is_empty())
                })
                .collect();
            let others: Vec<&GameDescriptor> = descriptors
                .iter()
                .filter(|d| {
                    !self
                        .installations_by_game
                        .get(&d.id)
                        .is_some_and(|v| !v.is_empty())
                })
                .collect();

            let max_height = if is_narrow { 200.0 } else { 520.0 };

            egui::ScrollArea::vertical()
                .id_salt("sim_master_list_scroll")
                .max_height(max_height)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    if !detected.is_empty() {
                        ui.label(
                            RichText::new(t!("sim-group-detected"))
                                .color(COLOR_TEXT_MUTED)
                                .size(FONT_SMALL),
                        );
                        ui.add_space(SPACE_XS);
                        for desc in &detected {
                            let tag = self
                                .resolve_target_installation(desc.id)
                                .map(|i| i.runtime_tag.clone());
                            self.render_master_item(ui, desc, true, tag.as_deref(), target_game);
                            ui.add_space(SPACE_XS);
                        }
                        ui.add_space(SPACE_SM);
                    }

                    ui.label(
                        RichText::new(t!("sim-group-catalog"))
                            .color(COLOR_TEXT_MUTED)
                            .size(FONT_SMALL),
                    );
                    ui.add_space(SPACE_XS);
                    for desc in &others {
                        self.render_master_item(ui, desc, false, None, target_game);
                        ui.add_space(SPACE_XS);
                    }
                });
        });
    }

    fn render_master_item(
        &mut self,
        ui: &mut Ui,
        desc: &GameDescriptor,
        is_detected: bool,
        runtime_tag: Option<&str>,
        target_game: Option<&str>,
    ) {
        let is_selected = self.selected_game == desc.id;
        let is_profile_target = target_game.and_then(GameId::from_slug) == Some(desc.id);

        let (rect, resp) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), 44.0), Sense::click());
        let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);

        if ui.is_rect_visible(rect) {
            let painter = ui.painter();
            let fill = if is_selected {
                COLOR_SURFACE_HIGH
            } else if resp.hovered() {
                COLOR_SURFACE_CONTAINER
            } else {
                egui::Color32::TRANSPARENT
            };
            painter.rect_filled(rect, CornerRadius::same(RADIUS_CONTROL), fill);
            if is_selected {
                painter.rect_stroke(
                    rect,
                    CornerRadius::same(RADIUS_CONTROL),
                    Stroke::new(1.0, theme::accent(ui).border),
                    egui::StrokeKind::Inside,
                );
            } else {
                painter.rect_stroke(
                    rect,
                    CornerRadius::same(RADIUS_CONTROL),
                    Stroke::new(1.0, COLOR_BORDER_SUBTLE),
                    egui::StrokeKind::Inside,
                );
            }

            let dot_col = if is_detected {
                COLOR_POSITIVE
            } else if desc.capabilities.implemented {
                COLOR_TEXT_SECONDARY
            } else {
                COLOR_TEXT_MUTED
            };
            painter.circle_filled(
                egui::Pos2::new(rect.min.x + SPACE_SM + 4.0, rect.center().y - 6.0),
                4.0,
                dot_col,
            );

            let title_col = if desc.capabilities.implemented {
                COLOR_TEXT_PRIMARY
            } else {
                COLOR_TEXT_SECONDARY
            };
            painter.text(
                egui::Pos2::new(rect.min.x + SPACE_SM + 14.0, rect.center().y - 7.0),
                egui::Align2::LEFT_CENTER,
                desc.name,
                egui::FontId::proportional(FONT_BODY),
                title_col,
            );

            let status_txt = if is_detected {
                runtime_tag
                    .filter(|tag| !tag.trim().is_empty())
                    .map(String::from)
                    .unwrap_or_else(|| t!("sim-status-detected"))
            } else if desc.capabilities.implemented {
                t!("sim-status-manual")
            } else {
                t!("sim-status-coming-soon")
            };
            let sub_line = if is_profile_target {
                format!("★ {} · {}", desc.native_format, status_txt)
            } else {
                format!("{} · {}", desc.native_format, status_txt)
            };
            painter.text(
                egui::Pos2::new(rect.min.x + SPACE_SM + 14.0, rect.center().y + 9.0),
                egui::Align2::LEFT_CENTER,
                sub_line,
                egui::FontId::proportional(FONT_SMALL),
                if desc.capabilities.implemented {
                    COLOR_TEXT_MUTED
                } else {
                    COLOR_WARNING
                },
            );
        }

        if resp.clicked() {
            self.selected_game = desc.id;
        }
    }

    fn render_detail_panel(
        &mut self,
        ui: &mut Ui,
        descriptors: &[GameDescriptor],
        target_game: Option<&str>,
    ) -> SimulatorsAction {
        let Some(desc) = descriptors
            .iter()
            .find(|d| d.id == self.selected_game)
            .cloned()
        else {
            return SimulatorsAction::None;
        };

        let mut action = SimulatorsAction::None;
        let is_busy = self.is_game_busy(desc.id);
        let ctx = ui.ctx().clone();

        egui::ScrollArea::vertical()
            .id_salt(("sim_detail_scroll", desc.slug))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                theme::card_frame().show(ui, |ui| {
                    ui.set_min_width(ui.available_width());

                    let installations = self
                        .installations_by_game
                        .get(&desc.id)
                        .cloned()
                        .unwrap_or_default();
                    let is_detected = !installations.is_empty();
                    let is_profile_target =
                        target_game.and_then(GameId::from_slug) == Some(desc.id);
                    let resolved_dir = self
                        .resolve_target_installation(desc.id)
                        .map(|i| i.config_dir.display().to_string());

                    // Cabecera del simulador seleccionado
                    ui.horizontal_wrapped(|ui| {
                        theme::section_heading(ui, desc.name);
                        theme::keycap(ui, desc.short_code);
                        theme::keycap(ui, desc.native_format);
                        if is_detected {
                            ui.label(
                                RichText::new(t!("sim-status-detected"))
                                    .color(COLOR_POSITIVE)
                                    .size(FONT_SMALL),
                            );
                        } else if desc.capabilities.implemented {
                            ui.label(
                                RichText::new(t!("sim-status-manual"))
                                    .color(COLOR_TEXT_SECONDARY)
                                    .size(FONT_SMALL),
                            );
                        } else {
                            ui.label(
                                RichText::new(t!("sim-status-coming-soon"))
                                    .color(COLOR_WARNING)
                                    .size(FONT_SMALL),
                            );
                        }
                        if is_busy {
                            ui.add(egui::Spinner::new().size(14.0));
                            ui.label(
                                RichText::new(t!("sim-working"))
                                    .color(theme::accent(ui).solid)
                                    .size(FONT_SMALL),
                            );
                        }
                    });

                    ui.add_space(SPACE_XS);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(desc.platform_hint)
                                .color(COLOR_TEXT_MUTED)
                                .size(FONT_SMALL),
                        );
                        if is_profile_target {
                            ui.label(
                                RichText::new(format!("· ★ {}", t!("sim-badge-profile-target")))
                                    .color(theme::accent(ui).solid)
                                    .size(FONT_SMALL),
                            );
                        } else if theme::ghost_button(ui, &t!("sim-btn-set-profile-target"))
                            .clicked()
                        {
                            let name_s = desc.name.to_string();
                            action = SimulatorsAction::TargetGameChanged {
                                game: desc.id,
                                message: t!("sim-status-target-updated", "name" => &name_s),
                            };
                        }
                    });

                    ui.add_space(SPACE_MD);

                    if !desc.capabilities.implemented {
                        theme::inset_well_frame().show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.label(
                                RichText::new(t!("sim-coming-soon-title"))
                                    .color(COLOR_WARNING)
                                    .size(FONT_BODY),
                            );
                            ui.add_space(SPACE_XS);
                            ui.label(
                                RichText::new(t!(
                                    "sim-coming-soon-desc",
                                    "format" => desc.native_format,
                                    "platform" => desc.platform_hint
                                ))
                                .color(COLOR_TEXT_SECONDARY)
                                .size(FONT_META),
                            );
                            if desc.capabilities.supports_sub_target {
                                ui.add_space(SPACE_XS);
                                ui.label(
                                    RichText::new(t!("sim-coming-soon-subtarget"))
                                        .color(COLOR_TEXT_MUTED)
                                        .size(FONT_SMALL),
                                );
                            }
                        });
                        return;
                    }

                    // Bloque 1: Instalación y archivo activo / plantilla
                    let mut browse_clicked = false;
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(t!("sim-config-dir-label"))
                                .color(COLOR_TEXT_SECONDARY)
                                .size(FONT_META),
                        );
                        if installations.len() > 1 {
                            let state = self.states.entry(desc.id).or_default();
                            if state.selected_installation_idx >= installations.len() {
                                state.selected_installation_idx = 0;
                            }
                            let cur_idx = state.selected_installation_idx;
                            let selected_inst_label = format!(
                                "{} ({})",
                                installations[cur_idx].config_dir.display(),
                                installations[cur_idx].runtime_tag
                            );
                            egui::ComboBox::from_id_salt(("sim_install_combo", desc.slug))
                                .selected_text(selected_inst_label)
                                .width(ui.available_width().min(360.0))
                                .show_ui(ui, |ui| {
                                    for (idx, inst) in installations.iter().enumerate() {
                                        let lbl = format!(
                                            "{} ({})",
                                            inst.config_dir.display(),
                                            inst.runtime_tag
                                        );
                                        if ui
                                            .selectable_value(
                                                &mut state.selected_installation_idx,
                                                idx,
                                                lbl,
                                            )
                                            .clicked()
                                        {
                                            state.selected_file = inst.active_file.clone();
                                            state.last_audit = None;
                                        }
                                    }
                                });
                        } else {
                            let dir_display =
                                resolved_dir.unwrap_or_else(|| t!("sim-not-detected"));
                            ui.label(
                                RichText::new(dir_display)
                                    .color(if is_detected {
                                        COLOR_TEXT_PRIMARY
                                    } else {
                                        COLOR_TEXT_MUTED
                                    })
                                    .size(FONT_META)
                                    .monospace(),
                            );
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let browse_lbl =
                                format!("{} {}", icons::FOLDER, t!("sim-btn-browse-file"));
                            browse_clicked = ui
                                .add_enabled_ui(!is_busy && self.dialog_rx.is_none(), |ui| {
                                    theme::secondary_button(ui, &browse_lbl).clicked()
                                })
                                .inner;
                        });
                    });
                    if browse_clicked {
                        self.spawn_dialog(SimDialogMode::PickFile, &desc, ctx.clone());
                    }

                    for inst in &installations {
                        for warn_msg in &inst.warnings {
                            ui.add_space(SPACE_XS);
                            let warn_text = if desc.id == GameId::EliteDangerous {
                                t!("elite-errors-log-warning", "log" => warn_msg)
                            } else {
                                t!("sim-install-warning", "warning" => warn_msg)
                            };
                            ui.label(
                                RichText::new(warn_text)
                                    .color(COLOR_WARNING)
                                    .size(FONT_SMALL),
                            );
                        }
                    }

                    ui.add_space(SPACE_SM);

                    let mut current_file = self.selected_file_for(desc.id);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(t!("sim-file-select-label"))
                                .color(COLOR_TEXT_SECONDARY)
                                .size(FONT_META),
                        );
                        let selected_label = match &current_file {
                            None => t!("sim-builtin-template"),
                            Some(p) => p
                                .file_name()
                                .and_then(|n| n.to_str())
                                .map(String::from)
                                .unwrap_or_else(|| p.display().to_string()),
                        };
                        egui::ComboBox::from_id_salt(("sim_file_combo", desc.slug))
                            .selected_text(selected_label)
                            .width(ui.available_width().min(380.0))
                            .show_ui(ui, |ui| {
                                if ui
                                    .selectable_value(
                                        &mut current_file,
                                        None,
                                        t!("sim-builtin-template"),
                                    )
                                    .clicked()
                                {
                                    let state = self.states.entry(desc.id).or_default();
                                    state.selected_file = None;
                                    state.last_audit = None;
                                }
                                for (inst_idx, inst) in installations.iter().enumerate() {
                                    for bf in &inst.files {
                                        let label = if bf.is_active {
                                            format!(
                                                "{} ({}) {}",
                                                bf.file_name,
                                                bf.label,
                                                t!("elite-preset-active-tag")
                                            )
                                        } else {
                                            format!("{} ({})", bf.file_name, bf.label)
                                        };
                                        if ui
                                            .selectable_value(
                                                &mut current_file,
                                                Some(bf.path.clone()),
                                                label,
                                            )
                                            .clicked()
                                        {
                                            let state = self.states.entry(desc.id).or_default();
                                            state.selected_file = Some(bf.path.clone());
                                            state.selected_installation_idx = inst_idx;
                                            state.last_audit = None;
                                        }
                                    }
                                }
                            });
                    });

                    ui.add_space(SPACE_SM);

                    // Bloque 2: Opciones específicas según GameCapabilities (estado aislado por juego)
                    {
                        let state = self.states.entry(desc.id).or_default();
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(SPACE_MD, SPACE_XS);
                            ui.label(
                                RichText::new(t!("elite-preset-name-label"))
                                    .color(COLOR_TEXT_SECONDARY)
                                    .size(FONT_META),
                            );
                            ui.add(
                                egui::TextEdit::singleline(&mut state.preset_name_input)
                                    .desired_width(170.0),
                            );

                            if desc.capabilities.supports_sub_target {
                                ui.label(
                                    RichText::new(t!("sim-subtarget-label"))
                                        .color(COLOR_TEXT_SECONDARY)
                                        .size(FONT_META),
                                );
                                let mut sub_choices: Vec<String> = Vec::new();
                                for inst in &installations {
                                    for choice in &inst.sub_targets {
                                        let trimmed = choice.trim();
                                        if !trimmed.is_empty()
                                            && !sub_choices.iter().any(|s| s == trimmed)
                                        {
                                            sub_choices.push(trimmed.to_string());
                                        }
                                    }
                                }
                                if !sub_choices.is_empty() {
                                    let none_lbl = t!("sim-sub-target-none");
                                    let preview = if state.sub_target_input.trim().is_empty() {
                                        none_lbl.as_str()
                                    } else {
                                        state.sub_target_input.trim()
                                    };
                                    egui::ComboBox::from_id_salt((
                                        "sim_subtarget_combo",
                                        desc.slug,
                                    ))
                                    .selected_text(preview)
                                    .width(150.0)
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(
                                            &mut state.sub_target_input,
                                            String::new(),
                                            &none_lbl,
                                        );
                                        for choice in &sub_choices {
                                            ui.selectable_value(
                                                &mut state.sub_target_input,
                                                choice.clone(),
                                                choice,
                                            );
                                        }
                                    });
                                }
                                ui.add(
                                    egui::TextEdit::singleline(&mut state.sub_target_input)
                                        .hint_text(t!("sim-sub-target-none"))
                                        .desired_width(140.0),
                                );
                            }

                            if desc.capabilities.supports_strip_interface0 {
                                ui.checkbox(
                                    &mut state.strip_conflicting_interface0,
                                    t!("elite-opt-strip-conflicts"),
                                );
                            }
                            if desc.capabilities.supports_start_preset {
                                let activate_lbl = match desc.id {
                                    GameId::StarCitizen => t!("sim-opt-activate-sc"),
                                    GameId::Il2Sturmovik => t!("sim-opt-activate-il2"),
                                    GameId::XPlane => t!("sim-opt-activate-xplane"),
                                    _ => t!("elite-opt-activate-preset"),
                                };
                                ui.checkbox(&mut state.activate_preset, activate_lbl);
                            }
                            ui.checkbox(&mut state.create_backup, t!("elite-opt-create-backup"));
                        });
                    }

                    ui.add_space(SPACE_MD);

                    // Bloque 3: Barra de acciones fija (deshabilitada si el simulador está ocupado)
                    let mut export_clicked = false;
                    ui.add_enabled_ui(!is_busy, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(SPACE_SM, SPACE_XS);

                            if desc.capabilities.supports_audit {
                                let audit_lbl =
                                    format!("{} {}", icons::SHIELD_CHECK, t!("elite-btn-audit"));
                                if theme::secondary_button(ui, &audit_lbl).clicked() {
                                    action =
                                        SimulatorsAction::RequestJob(SimulatorJobRequest::Audit {
                                            game: desc.id,
                                        });
                                }
                            }

                            if desc.capabilities.supports_import {
                                let import_lbl =
                                    format!("{} {}", icons::DOWNLOAD, t!("elite-btn-import-link"));
                                if theme::secondary_button(ui, &import_lbl).clicked() {
                                    action = SimulatorsAction::RequestJob(
                                        SimulatorJobRequest::ImportLink { game: desc.id },
                                    );
                                }
                            }

                            if desc.capabilities.supports_export {
                                let export_lbl =
                                    format!("{} {}", icons::FILE_CODE, t!("sim-btn-export-file"));
                                let can_open_dialog = self.dialog_rx.is_none();
                                if ui
                                    .add_enabled_ui(can_open_dialog, |ui| {
                                        theme::secondary_button(ui, &export_lbl).clicked()
                                    })
                                    .inner
                                {
                                    export_clicked = true;
                                }
                            }

                            if desc.capabilities.supports_inject {
                                let inject_lbl =
                                    format!("{} {}", icons::UPLOAD, t!("sim-btn-inject-game"));
                                ui.add_enabled_ui(is_detected, |ui| {
                                    if theme::primary_button(ui, &inject_lbl).clicked() {
                                        action = SimulatorsAction::RequestJob(
                                            SimulatorJobRequest::Inject { game: desc.id },
                                        );
                                    }
                                });
                            }
                        });
                    });
                    if export_clicked {
                        self.spawn_dialog(SimDialogMode::SaveExport, &desc, ctx);
                    }

                    if let Some((ref msg, is_err)) = self
                        .states
                        .get(&desc.id)
                        .and_then(|s| s.status_message.as_ref())
                    {
                        ui.add_space(SPACE_SM);
                        ui.label(
                            RichText::new(msg)
                                .color(if *is_err {
                                    COLOR_NEGATIVE
                                } else {
                                    COLOR_POSITIVE
                                })
                                .size(FONT_META),
                        );
                    }

                    // Bloque 4: Visor unificado de auditoría
                    if let Some(report) = self
                        .states
                        .get(&desc.id)
                        .and_then(|s| s.last_audit.as_ref())
                    {
                        ui.add_space(SPACE_SM);
                        theme::inset_well_frame().show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            let matched_s = report.matched_cells.to_string();
                            let total_s = report.total_cells_checked.to_string();
                            let exp_s = report.explicit_actions_count.to_string();
                            let holds_s = report.native_hold_buttons.len().to_string();
                            ui.label(
                                RichText::new(t!(
                                    "sim-audit-summary",
                                    "code" => desc.short_code,
                                    "matched" => &matched_s,
                                    "total" => &total_s,
                                    "explicit" => &exp_s,
                                    "holds" => &holds_s
                                ))
                                .color(COLOR_TEXT_PRIMARY)
                                .size(FONT_META),
                            );

                            if report.is_clean() {
                                ui.label(
                                    RichText::new(t!("elite-audit-clean"))
                                        .color(COLOR_POSITIVE)
                                        .size(FONT_SMALL),
                                );
                            } else {
                                let c_s = report.interface0_conflicts.len().to_string();
                                let m_s = report.missing_keys.len().to_string();
                                let mm_s = report.mismatched_actions.len().to_string();
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing.x = SPACE_MD;
                                    ui.label(
                                        RichText::new(t!("elite-audit-conflicts", "count" => &c_s))
                                            .color(if report.interface0_conflicts.is_empty() {
                                                COLOR_TEXT_MUTED
                                            } else {
                                                COLOR_NEGATIVE
                                            })
                                            .size(FONT_SMALL),
                                    );
                                    ui.label(
                                        RichText::new(t!(
                                            "sim-audit-missing",
                                            "game" => desc.short_code,
                                            "count" => &m_s
                                        ))
                                        .color(if report.missing_keys.is_empty() {
                                            COLOR_TEXT_MUTED
                                        } else {
                                            COLOR_WARNING
                                        })
                                        .size(FONT_SMALL),
                                    );
                                    ui.label(
                                        RichText::new(
                                            t!("elite-audit-mismatches", "count" => &mm_s),
                                        )
                                        .color(if report.mismatched_actions.is_empty() {
                                            COLOR_TEXT_MUTED
                                        } else {
                                            COLOR_WARNING
                                        })
                                        .size(FONT_SMALL),
                                    );
                                    if !report.native_binding_errors.is_empty() {
                                        let n_s = report.native_binding_errors.len().to_string();
                                        ui.label(
                                            RichText::new(t!(
                                                "sim-audit-native-errors",
                                                "count" => &n_s
                                            ))
                                            .color(COLOR_NEGATIVE)
                                            .size(FONT_SMALL),
                                        );
                                    }
                                });

                                egui::ScrollArea::vertical()
                                    .id_salt(("sim_audit_issues_scroll", desc.slug))
                                    .max_height(180.0)
                                    .show(ui, |ui| {
                                        for c in &report.interface0_conflicts {
                                            let modes: Vec<&str> =
                                                c.modes.iter().map(ModeSlot::as_str).collect();
                                            ui.label(
                                                RichText::new(format!(
                                                    "! {} [{}] <-> {}",
                                                    c.button_id,
                                                    modes.join(", "),
                                                    c.actions.join(", ")
                                                ))
                                                .color(COLOR_NEGATIVE)
                                                .size(FONT_SMALL)
                                                .monospace(),
                                            );
                                        }
                                        for m in &report.missing_keys {
                                            ui.label(
                                                RichText::new(format!(
                                                    "? [{}] {} ({}): '{}'",
                                                    m.mode.as_str(),
                                                    m.button_id,
                                                    m.cell_name,
                                                    m.keys_display
                                                ))
                                                .color(COLOR_WARNING)
                                                .size(FONT_SMALL)
                                                .monospace(),
                                            );
                                        }
                                        for mm in &report.mismatched_actions {
                                            ui.label(
                                                RichText::new(format!(
                                                    "≠ [{}] {} -> {}: '{}' != '{}'",
                                                    mm.mode.as_str(),
                                                    mm.button_id,
                                                    mm.action,
                                                    mm.toml_keys,
                                                    mm.game_keys
                                                ))
                                                .color(COLOR_WARNING)
                                                .size(FONT_SMALL)
                                                .monospace(),
                                            );
                                        }
                                        for err in &report.native_binding_errors {
                                            ui.label(
                                                RichText::new(format!("✕ {err}"))
                                                    .color(COLOR_NEGATIVE)
                                                    .size(FONT_SMALL)
                                                    .monospace(),
                                            );
                                        }
                                    });
                            }
                        });
                    }
                });
            });

        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use x56_core::{
        GameActionMismatch, GameBindingFile, GameInterface0Conflict, GameMissingKeyIssue,
    };

    #[test]
    fn simulators_master_detail_renders_desktop_and_narrow_without_id_clashes() {
        let ctx = egui::Context::default();
        let mut tab = SimulatorsTab::new_empty();
        tab.state_mut(GameId::EliteDangerous).last_audit = Some(GameAuditReport {
            game: GameId::EliteDangerous,
            preset_name: "TestPreset".to_string(),
            keyboard_layout: Some("es-ES".to_string()),
            total_cells_checked: 3,
            matched_cells: 0,
            explicit_actions_count: 1,
            interface0_conflicts: vec![GameInterface0Conflict {
                button_id: "stick_trigger".to_string(),
                modes: vec![ModeSlot::M1],
                actions: vec!["PrimaryFire".to_string()],
            }],
            missing_keys: vec![GameMissingKeyIssue {
                mode: ModeSlot::M1,
                button_id: "thr_sw_1".to_string(),
                cell_name: "FSD".to_string(),
                keys_display: "J".to_string(),
                from_macro_step: false,
            }],
            mismatched_actions: vec![GameActionMismatch {
                mode: ModeSlot::M1,
                button_id: "thr_sw_3".to_string(),
                action: "LandingGearToggle".to_string(),
                toml_keys: "L".to_string(),
                game_keys: "G".to_string(),
            }],
            native_hold_buttons: Vec::new(),
            linked_cells: Vec::new(),
            native_binding_errors: vec!["native button 'stick_trigger' has no actions".to_string()],
        });
        let profile = FullProfile::new("Test");

        for (game, width) in [
            (GameId::EliteDangerous, 1280.0),
            (GameId::EliteDangerous, 780.0),
            (GameId::StarCitizen, 1280.0),
            (GameId::Msfs, 1280.0),
            (GameId::FlightGear, 1280.0),
            (GameId::DcsWorld, 1280.0),
            (GameId::WarThunder, 1280.0),
            (GameId::Il2Sturmovik, 1280.0),
            (GameId::XPlane, 1280.0),
        ] {
            tab.selected_game = game;
            for _ in 0..2 {
                let raw = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 900.0),
                    )),
                    ..Default::default()
                };
                let mut out = ctx.run_ui(raw, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let _ = tab.ui(ui, profile.target_game.as_deref());
                    });
                });
                out.textures_delta.clear();

                let has_id_clash = out.shapes.iter().any(|clipped| {
                    let dbg = format!("{:?}", clipped.shape);
                    dbg.contains("First use of") || dbg.contains("Second use of")
                });
                assert!(
                    !has_id_clash,
                    "egui reported a duplicate ID for {game:?} at width {width}"
                );
            }
        }
    }

    #[test]
    fn per_game_state_is_isolated_across_simulators() {
        let mut tab = SimulatorsTab::new_empty();

        {
            let dcs = tab.state_mut(GameId::DcsWorld);
            dcs.preset_name_input = "DCS_Hornet".to_string();
            dcs.sub_target_input = "FA-18C_hornet".to_string();
            dcs.activate_preset = true;
            dcs.create_backup = false;
            dcs.status_message = Some(("DCS ready".to_string(), false));
        }
        {
            let ed = tab.state_mut(GameId::EliteDangerous);
            ed.preset_name_input = "ED_Mining".to_string();
            ed.strip_conflicting_interface0 = false;
            ed.status_message = Some(("ED audit ok".to_string(), false));
        }

        // Switching selected_game does not leak or overwrite state between games
        tab.selected_game = GameId::DcsWorld;
        tab.selected_game = GameId::EliteDangerous;

        let dcs = tab.state_for(GameId::DcsWorld).expect("DCS state exists");
        assert_eq!(dcs.preset_name_input, "DCS_Hornet");
        assert_eq!(dcs.sub_target_input, "FA-18C_hornet");
        assert!(dcs.activate_preset);
        assert!(!dcs.create_backup);
        assert_eq!(
            dcs.status_message.as_ref().map(|(m, _)| m.as_str()),
            Some("DCS ready")
        );

        let ed = tab
            .state_for(GameId::EliteDangerous)
            .expect("ED state exists");
        assert_eq!(ed.preset_name_input, "ED_Mining");
        assert!(ed.sub_target_input.is_empty());
        assert!(!ed.strip_conflicting_interface0);
        assert!(ed.create_backup);
        assert_eq!(
            ed.status_message.as_ref().map(|(m, _)| m.as_str()),
            Some("ED audit ok")
        );

        // Invalidating audit cache clears audits and status messages without resetting user inputs
        tab.invalidate_audit_cache();
        assert!(tab
            .state_for(GameId::DcsWorld)
            .unwrap()
            .status_message
            .is_none());
        assert_eq!(
            tab.state_for(GameId::DcsWorld).unwrap().preset_name_input,
            "DCS_Hornet"
        );
    }

    #[test]
    fn target_installation_resolution_matches_selected_file_and_prunes_missing() {
        let mut tab = SimulatorsTab::new_empty();
        let inst0 = GameInstallation {
            game: GameId::EliteDangerous,
            config_dir: PathBuf::from("/fake/proton/pfx0/Bindings"),
            runtime_tag: "Proton 9".to_string(),
            active_file: Some(PathBuf::from("/fake/proton/pfx0/Bindings/Custom.4.2.binds")),
            files: vec![GameBindingFile {
                path: PathBuf::from("/fake/proton/pfx0/Bindings/Custom.4.2.binds"),
                file_name: "Custom.4.2.binds".to_string(),
                label: "Custom".to_string(),
                version_label: Some("4.2".to_string()),
                is_active: true,
            }],
            sub_targets: Vec::new(),
            warnings: Vec::new(),
        };
        let inst1 = GameInstallation {
            game: GameId::EliteDangerous,
            config_dir: PathBuf::from("/fake/proton/pfx1/Bindings"),
            runtime_tag: "Proton Experimental".to_string(),
            active_file: Some(PathBuf::from("/fake/proton/pfx1/Bindings/Second.4.2.binds")),
            files: vec![GameBindingFile {
                path: PathBuf::from("/fake/proton/pfx1/Bindings/Second.4.2.binds"),
                file_name: "Second.4.2.binds".to_string(),
                label: "Second".to_string(),
                version_label: Some("4.2".to_string()),
                is_active: true,
            }],
            sub_targets: Vec::new(),
            warnings: Vec::new(),
        };

        tab.apply_detections_for_game(GameId::EliteDangerous, vec![inst0.clone(), inst1.clone()]);
        assert_eq!(
            tab.resolve_target_installation(GameId::EliteDangerous)
                .unwrap()
                .config_dir,
            inst0.config_dir
        );

        // Selecting a file from the second installation routes inject to the second installation
        tab.state_mut(GameId::EliteDangerous).selected_file =
            Some(PathBuf::from("/fake/proton/pfx1/Bindings/Second.4.2.binds"));
        assert_eq!(
            tab.resolve_target_installation(GameId::EliteDangerous)
                .unwrap()
                .config_dir,
            inst1.config_dir
        );

        // Refreshing when the second installation is removed prunes the stale missing selected_file
        tab.apply_detections_for_game(GameId::EliteDangerous, vec![inst0.clone()]);
        assert_eq!(
            tab.state_for(GameId::EliteDangerous)
                .unwrap()
                .selected_file
                .as_deref(),
            inst0.active_file.as_deref()
        );
        assert_eq!(
            tab.state_for(GameId::EliteDangerous)
                .unwrap()
                .selected_installation_idx,
            0
        );
    }
}
