//! Sexta sección del sidebar: gestor Master-Detail multi-simulador.
//!
//! Muestra todos los simuladores soportados y en hoja de ruta (`GameId::ALL`),
//! agrupando en la columna izquierda los detectados automáticamente en el sistema
//! y el catálogo completo (incluyendo simuladores marcados como "Próximamente").

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::mpsc;

use eframe::egui::{self, Color32, CornerRadius, FontId, Pos2, RichText, Sense, Stroke, Ui, Vec2};
use x56_core::{
    adapter_for, all_game_descriptors, detect_edhm_installed, detect_graphics_installations,
    format_rgb_hex, graphics_dir_from_bindings_dir, inspect_graphics_dir, reset_hud_override, t,
    write_hud_override, EliteError, EliteGraphicsInstallation, EliteHudMatrix, EliteHudWriteReport,
    FullProfile, GameAuditReport, GameDescriptor, GameError, GameExportOptions, GameExportReport,
    GameId, GameImportOptions, GameImportReport, GameInstallation, ImportMode, ModeSlot, RgbColor,
    DEFAULT_HUD_ORANGE, ELITE_HUD_PRESETS, GRAPHICS_OVERRIDE_FILE_NAME, MATRIX_MAX, MATRIX_MIN,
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
    SaveHudXml,
}

fn wrapped_path_or_text_label(
    ui: &mut Ui,
    text: &str,
    color: Color32,
    font_id: FontId,
) -> egui::Response {
    let max_w = ui.available_width().max(60.0);
    let mut job = egui::text::LayoutJob::simple(text.to_string(), font_id, color, max_w);
    job.wrap.break_anywhere = true;
    let galley = ui.ctx().fonts_mut(|f| f.layout_job(job));
    ui.label(galley)
}

/// Estado aislado de la tarjeta de color del HUD de Elite Dangerous (`GraphicsConfigurationOverride.xml`).
#[derive(Debug, Clone, Default)]
pub struct EliteHudUiState {
    pub matrix: EliteHudMatrix,
    pub graphics_dir: Option<PathBuf>,
    pub override_exists: bool,
    pub edhm_detected: bool,
    pub busy: bool,
    pub status_message: Option<(String, bool)>,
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
    EliteHudLoaded(Option<EliteGraphicsInstallation>),
    EliteHudWritten {
        result: Result<EliteHudWriteReport, EliteError>,
        is_reset: bool,
        is_export: bool,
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
    SyncX56LedsFromHud {
        color: RgbColor,
        message: String,
    },
}

pub struct SimulatorsTab {
    pub selected_game: GameId,
    pub installations_by_game: BTreeMap<GameId, Vec<GameInstallation>>,
    pub states: BTreeMap<GameId, GameTabState>,
    pub elite_hud: EliteHudUiState,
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
            elite_hud: EliteHudUiState::default(),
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
            let elite_gfx = detect_graphics_installations()
                .into_iter()
                .next()
                .or_else(|| {
                    let edhm = detect_edhm_installed();
                    found_map
                        .get(&GameId::EliteDangerous)
                        .and_then(|v| v.first())
                        .and_then(|inst| graphics_dir_from_bindings_dir(&inst.config_dir))
                        .map(|gfx| inspect_graphics_dir(&gfx, "Proton", edhm))
                });
            let _ = tx.send(WorkerResult::DetectAll(found_map));
            let _ = tx.send(WorkerResult::EliteHudLoaded(elite_gfx));
            ctx.request_repaint();
        });
    }

    fn spawn_inspect_elite_hud(
        &mut self,
        bindings_dir: PathBuf,
        runtime_tag: String,
        ctx: egui::Context,
    ) {
        let Some(gfx_dir) = graphics_dir_from_bindings_dir(&bindings_dir) else {
            return;
        };
        let tx = self.worker_tx.clone();
        self.elite_hud.busy = true;
        std::thread::spawn(move || {
            let edhm = detect_edhm_installed();
            let inst = inspect_graphics_dir(&gfx_dir, &runtime_tag, edhm);
            let _ = tx.send(WorkerResult::EliteHudLoaded(Some(inst)));
            ctx.request_repaint();
        });
    }

    fn spawn_write_elite_hud(
        &mut self,
        dest: PathBuf,
        matrix: EliteHudMatrix,
        is_reset: bool,
        is_export: bool,
        ctx: egui::Context,
    ) {
        if self.elite_hud.busy {
            return;
        }
        let create_backup = self
            .states
            .get(&GameId::EliteDangerous)
            .is_none_or(|s| s.create_backup);
        self.elite_hud.busy = true;
        let tx = self.worker_tx.clone();
        std::thread::spawn(move || {
            let result = if is_reset {
                reset_hud_override(&dest, create_backup)
            } else {
                write_hud_override(&dest, matrix, create_backup)
            };
            let _ = tx.send(WorkerResult::EliteHudWritten {
                result,
                is_reset,
                is_export,
            });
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
        if self.dialog_rx.is_some()
            || self.is_game_busy(game)
            || (mode == SimDialogMode::SaveHudXml && self.elite_hud.busy)
        {
            return;
        }
        let exts: Vec<String> = if mode == SimDialogMode::SaveHudXml {
            vec!["xml".to_string()]
        } else {
            desc.capabilities
                .file_extensions
                .iter()
                .map(|e| (*e).to_string())
                .collect()
        };
        let start_dir = if mode == SimDialogMode::SaveHudXml {
            self.elite_hud.graphics_dir.clone()
        } else {
            self.selected_file_for(game)
                .as_ref()
                .and_then(|p| p.parent().map(PathBuf::from))
                .or_else(|| {
                    self.resolve_target_installation(game)
                        .map(|i| i.config_dir.clone())
                })
        };

        let adapter = adapter_for(game);
        let base_name = self
            .states
            .get(&game)
            .map(|s| s.preset_name_input.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("X56DeckCustom");
        let default_file = if mode == SimDialogMode::SaveHudXml {
            GRAPHICS_OVERRIDE_FILE_NAME.to_string()
        } else {
            adapter.default_export_file_name(base_name)
        };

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
                SimDialogMode::SaveHudXml => dialog
                    .set_title(t!("elite-hud-dialog-save-title"))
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
                        SimDialogMode::SaveHudXml => {
                            let final_path = if path.extension().is_some() {
                                path
                            } else {
                                path.with_extension("xml")
                            };
                            self.spawn_write_elite_hud(
                                final_path,
                                self.elite_hud.matrix,
                                false,
                                true,
                                ctx.clone(),
                            );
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
                WorkerResult::EliteHudLoaded(inst_opt) => {
                    self.elite_hud.busy = false;
                    if let Some(inst) = inst_opt {
                        self.elite_hud.graphics_dir = Some(inst.graphics_dir);
                        self.elite_hud.override_exists = inst.override_exists;
                        self.elite_hud.edhm_detected = inst.edhm_detected;
                        if let Some(matrix) = inst.current_matrix {
                            self.elite_hud.matrix = matrix;
                        }
                    } else {
                        self.elite_hud.graphics_dir = None;
                        self.elite_hud.override_exists = false;
                    }
                }
                WorkerResult::EliteHudWritten {
                    result,
                    is_reset,
                    is_export,
                } => {
                    self.elite_hud.busy = false;
                    match result {
                        Ok(report) => {
                            self.elite_hud.edhm_detected = report.edhm_detected;
                            if !is_export {
                                self.elite_hud.override_exists = true;
                            }
                            if is_reset {
                                self.elite_hud.matrix = report.matrix;
                            }
                            let path_s = report.override_path.display().to_string();
                            let msg = if is_export {
                                t!("elite-hud-status-exported", "path" => &path_s)
                            } else if is_reset {
                                t!("elite-hud-status-reset", "path" => &path_s)
                            } else {
                                t!("elite-hud-status-applied", "path" => &path_s)
                            };
                            self.elite_hud.status_message = Some((msg.clone(), false));
                            actions.push(SimulatorsAction::BannerMessage {
                                message: msg,
                                is_error: false,
                            });
                        }
                        Err(err) => {
                            let err_s = err.to_string();
                            let msg = t!("elite-hud-status-err", "err" => &err_s);
                            self.elite_hud.status_message = Some((msg.clone(), true));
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

    pub fn ui(
        &mut self,
        ui: &mut Ui,
        target_game: Option<&str>,
        active_led_color: Option<RgbColor>,
    ) -> SimulatorsAction {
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
                let detail_w = ui.available_width().max(1.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(detail_w, ui.available_height()),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        let inner = self.render_detail_panel(
                            ui,
                            &descriptors,
                            target_game,
                            active_led_color,
                        );
                        if !matches!(inner, SimulatorsAction::None) {
                            action = inner;
                        }
                    },
                );
            });
        } else {
            self.render_master_list(ui, &descriptors, target_game, true);
            ui.add_space(SPACE_MD);
            let inner = self.render_detail_panel(ui, &descriptors, target_game, active_led_color);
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
            ui.set_width(ui.available_width().max(1.0));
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
            let painter = ui.painter_at(rect);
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
        active_led_color: Option<RgbColor>,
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
                let inner_scroll_w = ui.available_width().max(1.0);
                ui.set_max_width(inner_scroll_w);
                theme::card_frame().show(ui, |ui| {
                    let card_w = ui.available_width().max(1.0);
                    ui.set_width(card_w);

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
                        wrapped_path_or_text_label(
                            ui,
                            desc.platform_hint,
                            COLOR_TEXT_MUTED,
                            FontId::proportional(FONT_SMALL),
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
                            ui.set_width(ui.available_width().max(1.0));
                            ui.label(
                                RichText::new(t!("sim-coming-soon-title"))
                                    .color(COLOR_WARNING)
                                    .size(FONT_BODY),
                            );
                            ui.add_space(SPACE_XS);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(t!(
                                        "sim-coming-soon-desc",
                                        "format" => desc.native_format,
                                        "platform" => desc.platform_hint
                                    ))
                                    .color(COLOR_TEXT_SECONDARY)
                                    .size(FONT_META),
                                )
                                .wrap(),
                            );
                            if desc.capabilities.supports_sub_target {
                                ui.add_space(SPACE_XS);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(t!("sim-coming-soon-subtarget"))
                                            .color(COLOR_TEXT_MUTED)
                                            .size(FONT_SMALL),
                                    )
                                    .wrap(),
                                );
                            }
                        });
                        return;
                    }

                    // Bloque 1: Instalación y archivo activo / plantilla
                    let mut browse_clicked = false;
                    let mut inspect_elite_inst: Option<(PathBuf, String)> = None;
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(t!("sim-config-dir-label"))
                                .color(COLOR_TEXT_SECONDARY)
                                .size(FONT_META),
                        );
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
                    ui.add_space(SPACE_XS);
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
                        let combo_w = (card_w - 4.0).max(120.0);
                        egui::ComboBox::from_id_salt(("sim_install_combo", desc.slug))
                            .selected_text(selected_inst_label.clone())
                            .width(combo_w)
                            .truncate()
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
                                        if desc.id == GameId::EliteDangerous {
                                            inspect_elite_inst = Some((
                                                inst.config_dir.clone(),
                                                inst.runtime_tag.clone(),
                                            ));
                                        }
                                    }
                                }
                            })
                            .response
                            .on_hover_text(selected_inst_label);
                    } else {
                        let dir_display = resolved_dir.unwrap_or_else(|| t!("sim-not-detected"));
                        wrapped_path_or_text_label(
                            ui,
                            &dir_display,
                            if is_detected {
                                COLOR_TEXT_PRIMARY
                            } else {
                                COLOR_TEXT_MUTED
                            },
                            FontId::monospace(FONT_META),
                        )
                        .on_hover_text(&dir_display);
                    }
                    if browse_clicked {
                        self.spawn_dialog(SimDialogMode::PickFile, &desc, ctx.clone());
                    }
                    if let Some((dir, tag)) = inspect_elite_inst {
                        self.spawn_inspect_elite_hud(dir, tag, ctx.clone());
                    }

                    for inst in &installations {
                        for warn_msg in &inst.warnings {
                            ui.add_space(SPACE_XS);
                            let warn_text = if desc.id == GameId::EliteDangerous {
                                t!("elite-errors-log-warning", "log" => warn_msg)
                            } else {
                                t!("sim-install-warning", "warning" => warn_msg)
                            };
                            wrapped_path_or_text_label(
                                ui,
                                &warn_text,
                                COLOR_WARNING,
                                FontId::proportional(FONT_SMALL),
                            );
                        }
                    }

                    ui.add_space(SPACE_SM);

                    let mut current_file = self.selected_file_for(desc.id);
                    let selected_label = match &current_file {
                        None => t!("sim-builtin-template"),
                        Some(p) => p
                            .file_name()
                            .and_then(|n| n.to_str())
                            .map(String::from)
                            .unwrap_or_else(|| p.display().to_string()),
                    };
                    let mut render_file_combo = |ui: &mut Ui, cb_w: f32| {
                        egui::ComboBox::from_id_salt(("sim_file_combo", desc.slug))
                            .selected_text(selected_label.clone())
                            .width(cb_w)
                            .truncate()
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
                    };
                    if card_w >= 520.0 {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(t!("sim-file-select-label"))
                                    .color(COLOR_TEXT_SECONDARY)
                                    .size(FONT_META),
                            );
                            let cb_w = (ui.available_width() - 4.0).clamp(140.0, 380.0);
                            render_file_combo(ui, cb_w);
                        });
                    } else {
                        ui.label(
                            RichText::new(t!("sim-file-select-label"))
                                .color(COLOR_TEXT_SECONDARY)
                                .size(FONT_META),
                        );
                        ui.add_space(SPACE_XS);
                        let cb_w = (card_w - 4.0).max(120.0);
                        render_file_combo(ui, cb_w);
                    }

                    ui.add_space(SPACE_SM);

                    // Bloque 2: Opciones específicas según GameCapabilities (estado aislado por juego)
                    {
                        let state = self.states.entry(desc.id).or_default();
                        let max_input_w = (card_w - 24.0).max(100.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(SPACE_MD, SPACE_XS);
                            ui.label(
                                RichText::new(t!("elite-preset-name-label"))
                                    .color(COLOR_TEXT_SECONDARY)
                                    .size(FONT_META),
                            );
                            ui.add(
                                egui::TextEdit::singleline(&mut state.preset_name_input)
                                    .desired_width(170.0_f32.min(max_input_w)),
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
                                    .width(150.0_f32.min(max_input_w))
                                    .truncate()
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
                                        .desired_width(140.0_f32.min(max_input_w)),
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

                    // Bloque 3: Barra de acciones fija (sin add_enabled_ui anidados para permitir wrapping real)
                    let mut export_clicked = false;
                    let can_open_dialog = self.dialog_rx.is_none();
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(SPACE_SM, SPACE_XS);

                        if desc.capabilities.supports_audit {
                            let audit_lbl =
                                format!("{} {}", icons::SHIELD_CHECK, t!("elite-btn-audit"));
                            if theme::secondary_button_enabled(ui, !is_busy, &audit_lbl).clicked() {
                                action = SimulatorsAction::RequestJob(SimulatorJobRequest::Audit {
                                    game: desc.id,
                                });
                            }
                        }

                        if desc.capabilities.supports_import {
                            let import_lbl =
                                format!("{} {}", icons::DOWNLOAD, t!("elite-btn-import-link"));
                            if theme::secondary_button_enabled(ui, !is_busy, &import_lbl).clicked()
                            {
                                action =
                                    SimulatorsAction::RequestJob(SimulatorJobRequest::ImportLink {
                                        game: desc.id,
                                    });
                            }
                        }

                        if desc.capabilities.supports_export {
                            let export_lbl =
                                format!("{} {}", icons::FILE_CODE, t!("sim-btn-export-file"));
                            if theme::secondary_button_enabled(
                                ui,
                                !is_busy && can_open_dialog,
                                &export_lbl,
                            )
                            .clicked()
                            {
                                export_clicked = true;
                            }
                        }

                        if desc.capabilities.supports_inject {
                            let inject_lbl =
                                format!("{} {}", icons::UPLOAD, t!("sim-btn-inject-game"));
                            if theme::primary_button_enabled(
                                ui,
                                !is_busy && is_detected,
                                &inject_lbl,
                            )
                            .clicked()
                            {
                                action =
                                    SimulatorsAction::RequestJob(SimulatorJobRequest::Inject {
                                        game: desc.id,
                                    });
                            }
                        }
                    });
                    if export_clicked {
                        self.spawn_dialog(SimDialogMode::SaveExport, &desc, ctx.clone());
                    }

                    if let Some((ref msg, is_err)) = self
                        .states
                        .get(&desc.id)
                        .and_then(|s| s.status_message.as_ref())
                    {
                        ui.add_space(SPACE_SM);
                        wrapped_path_or_text_label(
                            ui,
                            msg,
                            if *is_err {
                                COLOR_NEGATIVE
                            } else {
                                COLOR_POSITIVE
                            },
                            FontId::proportional(FONT_META),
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
                            ui.set_width(ui.available_width().max(1.0));
                            let matched_s = report.matched_cells.to_string();
                            let total_s = report.total_cells_checked.to_string();
                            let exp_s = report.explicit_actions_count.to_string();
                            let holds_s = report.native_hold_buttons.len().to_string();
                            let summary = t!(
                                "sim-audit-summary",
                                "code" => desc.short_code,
                                "matched" => &matched_s,
                                "total" => &total_s,
                                "explicit" => &exp_s,
                                "holds" => &holds_s
                            );
                            wrapped_path_or_text_label(
                                ui,
                                &summary,
                                COLOR_TEXT_PRIMARY,
                                FontId::proportional(FONT_META),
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

                if desc.id == GameId::EliteDangerous {
                    ui.add_space(SPACE_MD);
                    self.render_elite_hud_card(ui, &desc, active_led_color, &mut action, ctx);
                }
            });

        action
    }

    fn render_elite_hud_card(
        &mut self,
        ui: &mut Ui,
        desc: &GameDescriptor,
        active_led_color: Option<RgbColor>,
        action: &mut SimulatorsAction,
        ctx: egui::Context,
    ) {
        let mut export_clicked = false;
        let mut apply_dest: Option<(PathBuf, EliteHudMatrix, bool)> = None;

        theme::card_frame().show(ui, |ui| {
            let card_w = ui.available_width().max(1.0);
            ui.set_width(card_w);

            // Header
            ui.horizontal_wrapped(|ui| {
                theme::section_heading(
                    ui,
                    &icons::icon_label(icons::PALETTE, &t!("elite-hud-title")),
                );
                theme::keycap(ui, GRAPHICS_OVERRIDE_FILE_NAME);
                if self.elite_hud.busy {
                    ui.add(egui::Spinner::new().size(14.0));
                    ui.label(
                        RichText::new(t!("sim-working"))
                            .color(theme::accent(ui).solid)
                            .size(FONT_SMALL),
                    );
                }
            });

            ui.add_space(SPACE_XS);
            wrapped_path_or_text_label(
                ui,
                &t!("elite-hud-restart-note"),
                COLOR_TEXT_MUTED,
                FontId::proportional(FONT_SMALL),
            );

            if self.elite_hud.edhm_detected {
                ui.add_space(SPACE_XS);
                let edhm_msg =
                    format!("{} {}", icons::ALERT_TRIANGLE, t!("elite-hud-edhm-warning"));
                wrapped_path_or_text_label(
                    ui,
                    &edhm_msg,
                    COLOR_WARNING,
                    FontId::proportional(FONT_SMALL),
                );
            }

            ui.add_space(SPACE_SM);

            // Target GraphicsConfigurationOverride.xml path (wrapped cleanly on its own block)
            ui.label(
                RichText::new(t!("elite-hud-file-label"))
                    .color(COLOR_TEXT_SECONDARY)
                    .size(FONT_META),
            );
            ui.add_space(2.0);
            if let Some(ref gfx_dir) = self.elite_hud.graphics_dir {
                let full_path_str = gfx_dir
                    .join(GRAPHICS_OVERRIDE_FILE_NAME)
                    .display()
                    .to_string();
                wrapped_path_or_text_label(
                    ui,
                    &full_path_str,
                    COLOR_TEXT_PRIMARY,
                    FontId::monospace(FONT_META),
                )
                .on_hover_text(&full_path_str);
            } else {
                wrapped_path_or_text_label(
                    ui,
                    &t!("elite-hud-file-not-detected"),
                    COLOR_TEXT_MUTED,
                    FontId::proportional(FONT_META),
                );
            }

            ui.add_space(SPACE_MD);

            // Responsive 2-column editor + preview (stacks cleanly below 820px inner card width)
            let two_cols = card_w >= 820.0;
            if two_cols {
                ui.horizontal_top(|ui| {
                    let left_w = (card_w * 0.54).clamp(420.0, 520.0);
                    let right_w = (card_w - left_w - SPACE_MD - 8.0).max(260.0);
                    ui.allocate_ui_with_layout(
                        Vec2::new(left_w, ui.available_height()),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.set_width(left_w);
                            self.render_elite_hud_controls(ui);
                        },
                    );
                    ui.add_space(SPACE_MD);
                    ui.allocate_ui_with_layout(
                        Vec2::new(right_w, ui.available_height()),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.set_width(right_w);
                            Self::render_elite_hud_preview(ui, &self.elite_hud.matrix);
                        },
                    );
                });
            } else {
                self.render_elite_hud_controls(ui);
                ui.add_space(SPACE_MD);
                Self::render_elite_hud_preview(ui, &self.elite_hud.matrix);
            }

            ui.add_space(SPACE_MD);

            // Action bar (botones planos en horizontal_wrapped sin add_enabled_ui anidados)
            let has_graphics_dir = self.elite_hud.graphics_dir.is_some();
            let is_busy = self.elite_hud.busy;
            let dialog_idle = self.dialog_rx.is_none();

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(SPACE_SM, SPACE_XS);

                let apply_lbl = icons::icon_label(icons::UPLOAD, &t!("elite-hud-btn-apply"));
                if theme::primary_button_enabled(ui, !is_busy && has_graphics_dir, &apply_lbl)
                    .clicked()
                {
                    if let Some(ref dir) = self.elite_hud.graphics_dir {
                        apply_dest = Some((
                            dir.join(GRAPHICS_OVERRIDE_FILE_NAME),
                            self.elite_hud.matrix,
                            false,
                        ));
                    }
                }

                let exp_lbl = icons::icon_label(icons::FILE_CODE, &t!("elite-hud-btn-export"));
                if theme::secondary_button_enabled(ui, !is_busy && dialog_idle, &exp_lbl).clicked()
                {
                    export_clicked = true;
                }

                let sync_lbl = icons::icon_label(icons::LIGHTBULB, &t!("elite-hud-btn-sync-leds"));
                if theme::secondary_button_enabled(ui, !is_busy, &sync_lbl).clicked() {
                    let color = self.elite_hud.matrix.primary_hud_color();
                    let hex = format_rgb_hex(color);
                    let msg = t!("elite-hud-status-leds-synced", "hex" => &hex);
                    self.elite_hud.status_message = Some((msg.clone(), false));
                    *action = SimulatorsAction::SyncX56LedsFromHud {
                        color,
                        message: msg,
                    };
                }

                let from_lbl = icons::icon_label(icons::PALETTE, &t!("elite-hud-btn-from-leds"));
                if theme::secondary_button_enabled(
                    ui,
                    !is_busy && active_led_color.is_some(),
                    &from_lbl,
                )
                .clicked()
                {
                    if let Some(led) = active_led_color {
                        self.elite_hud.matrix = EliteHudMatrix::from_led_color(led);
                        let hex = format_rgb_hex(led);
                        self.elite_hud.status_message =
                            Some((t!("elite-hud-status-from-leds", "hex" => &hex), false));
                    }
                }

                let reset_lbl = icons::icon_label(icons::ROTATE_CCW, &t!("elite-hud-btn-reset"));
                if theme::ghost_button_enabled(ui, !is_busy, &reset_lbl).clicked() {
                    if let (Some(ref dir), true) =
                        (&self.elite_hud.graphics_dir, self.elite_hud.override_exists)
                    {
                        apply_dest = Some((
                            dir.join(GRAPHICS_OVERRIDE_FILE_NAME),
                            EliteHudMatrix::default(),
                            true,
                        ));
                    } else {
                        self.elite_hud.matrix = EliteHudMatrix::default();
                    }
                }
            });

            if let Some((ref msg, is_err)) = self.elite_hud.status_message {
                ui.add_space(SPACE_SM);
                wrapped_path_or_text_label(
                    ui,
                    msg,
                    if is_err {
                        COLOR_NEGATIVE
                    } else {
                        COLOR_POSITIVE
                    },
                    FontId::proportional(FONT_META),
                );
            }
        });

        if export_clicked {
            self.spawn_dialog(SimDialogMode::SaveHudXml, desc, ctx.clone());
        }
        if let Some((dest, matrix, is_reset)) = apply_dest {
            self.spawn_write_elite_hud(dest, matrix, is_reset, false, ctx);
        }
    }

    fn render_elite_hud_controls(&mut self, ui: &mut Ui) {
        let ctrl_w = ui.available_width().max(1.0);
        let matched = self.elite_hud.matrix.matching_preset();
        let combo_label = matched
            .map(|p| p.name.to_string())
            .unwrap_or_else(|| "Custom".to_string());

        if ctrl_w < 340.0 {
            ui.label(
                RichText::new(t!("elite-hud-presets-label"))
                    .color(COLOR_TEXT_SECONDARY)
                    .size(FONT_META),
            );
            ui.add_space(SPACE_XS);
        }
        ui.horizontal_wrapped(|ui| {
            if ctrl_w >= 340.0 {
                ui.label(
                    RichText::new(t!("elite-hud-presets-label"))
                        .color(COLOR_TEXT_SECONDARY)
                        .size(FONT_META),
                );
            }
            egui::ComboBox::from_id_salt("elite_hud_preset_combo")
                .selected_text(combo_label)
                .width(ctrl_w.clamp(120.0, 210.0))
                .truncate()
                .show_ui(ui, |ui| {
                    for preset in ELITE_HUD_PRESETS {
                        let is_sel = matched.is_some_and(|m| m.id == preset.id);
                        if ui.selectable_label(is_sel, preset.name).clicked() {
                            self.elite_hud.matrix = preset.matrix;
                        }
                    }
                });
            if let Some(p) = matched {
                let (ptxt, pcol) = if p.portrait_safe {
                    (t!("elite-hud-portrait-safe"), COLOR_POSITIVE)
                } else {
                    (t!("elite-hud-portrait-tinted"), COLOR_WARNING)
                };
                ui.label(RichText::new(ptxt).color(pcol).size(FONT_SMALL));
            }
        });

        ui.add_space(SPACE_XS);

        // Quick preset swatch chips
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
            for preset in ELITE_HUD_PRESETS {
                let c = preset.matrix.primary_hud_color();
                let color32 = Color32::from_rgb(c.r, c.g, c.b);
                let is_sel = matched.is_some_and(|m| m.id == preset.id);
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(22.0, 22.0), Sense::click());
                let resp = resp
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(preset.name);
                if ui.is_rect_visible(rect) {
                    let painter = ui.painter();
                    painter.rect_filled(rect, CornerRadius::same(RADIUS_CONTROL), color32);
                    let stroke = if is_sel {
                        Stroke::new(2.0, COLOR_TEXT_PRIMARY)
                    } else if resp.hovered() {
                        Stroke::new(1.5, theme::accent(ui).solid)
                    } else {
                        Stroke::new(1.0, COLOR_BORDER_SUBTLE)
                    };
                    painter.rect_stroke(
                        rect,
                        CornerRadius::same(RADIUS_CONTROL),
                        stroke,
                        egui::StrokeKind::Inside,
                    );
                }
                if resp.clicked() {
                    self.elite_hud.matrix = preset.matrix;
                }
            }
        });

        ui.add_space(SPACE_SM);

        ui.label(
            RichText::new(t!("elite-hud-matrix-label"))
                .color(COLOR_TEXT_SECONDARY)
                .size(FONT_META),
        );
        ui.add_space(SPACE_XS);

        let rows = [
            (
                t!("elite-hud-row-red"),
                Color32::from_rgb(0xe5, 0x5a, 0x52),
                &mut self.elite_hud.matrix.red,
                "r",
            ),
            (
                t!("elite-hud-row-green"),
                Color32::from_rgb(0x4c, 0xc3, 0x8a),
                &mut self.elite_hud.matrix.green,
                "g",
            ),
            (
                t!("elite-hud-row-blue"),
                Color32::from_rgb(0x4f, 0x8f, 0xf7),
                &mut self.elite_hud.matrix.blue,
                "b",
            ),
        ];

        if ctrl_w >= 460.0 {
            let label_col_w = 102.0;
            let slider_w = ((ctrl_w - label_col_w - 224.0) / 3.0).clamp(32.0, 110.0);
            for (label, dot_col, row, row_id) in rows {
                ui.push_id(("elite_hud_wide_row", row_id), |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.allocate_ui_with_layout(
                            Vec2::new(label_col_w, 20.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                theme::status_dot(ui, dot_col, 7.0);
                                ui.label(
                                    RichText::new(label)
                                        .color(COLOR_TEXT_PRIMARY)
                                        .size(FONT_SMALL)
                                        .monospace(),
                                );
                            },
                        );
                        ui.spacing_mut().slider_width = slider_w;
                        for val in row.iter_mut() {
                            ui.add(
                                egui::Slider::new(val, MATRIX_MIN..=MATRIX_MAX)
                                    .step_by(0.05)
                                    .fixed_decimals(2)
                                    .show_value(true),
                            );
                        }
                    });
                });
                ui.add_space(4.0);
            }
        } else {
            let use_drag_only = ctrl_w < 290.0;
            let slider_w = ((ctrl_w - 220.0) / 3.0).clamp(20.0, 95.0);
            for (label, dot_col, row, row_id) in rows {
                ui.push_id(("elite_hud_narrow_row", row_id), |ui| {
                    ui.horizontal(|ui| {
                        theme::status_dot(ui, dot_col, 7.0);
                        ui.label(
                            RichText::new(label)
                                .color(COLOR_TEXT_PRIMARY)
                                .size(FONT_SMALL)
                                .monospace(),
                        );
                    });
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        ui.spacing_mut().slider_width = slider_w;
                        for val in row.iter_mut() {
                            if use_drag_only {
                                ui.add(
                                    egui::DragValue::new(val)
                                        .range(MATRIX_MIN..=MATRIX_MAX)
                                        .speed(0.02)
                                        .fixed_decimals(2),
                                );
                            } else {
                                ui.add(
                                    egui::Slider::new(val, MATRIX_MIN..=MATRIX_MAX)
                                        .step_by(0.05)
                                        .fixed_decimals(2)
                                        .show_value(true),
                                );
                            }
                        }
                    });
                });
                ui.add_space(4.0);
            }
        }
    }

    fn render_elite_hud_preview(ui: &mut Ui, matrix: &EliteHudMatrix) {
        let to_c32 = |rgb: RgbColor| Color32::from_rgb(rgb.r, rgb.g, rgb.b);

        let hud_main = to_c32(matrix.apply_rgb(DEFAULT_HUD_ORANGE));
        let hud_dim =
            Color32::from_rgba_unmultiplied(hud_main.r(), hud_main.g(), hud_main.b(), 120);
        let shields = to_c32(matrix.apply_rgb(RgbColor::new(60, 175, 255)));
        let friendly = to_c32(matrix.apply_rgb(RgbColor::new(45, 235, 75)));
        let hostile = to_c32(matrix.apply_rgb(RgbColor::new(255, 35, 35)));
        let neutral = to_c32(matrix.apply_rgb(RgbColor::new(255, 145, 20)));
        let npc_skin = to_c32(matrix.apply_rgb(RgbColor::new(228, 178, 142)));
        let dominant = matrix.primary_hud_color();
        let dominant_hex = format_rgb_hex(dominant);

        theme::canvas_frame().show(ui, |ui| {
            let prev_w = ui.available_width().max(1.0);
            ui.set_width(prev_w);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(SPACE_SM, SPACE_XS);
                ui.label(
                    RichText::new(t!("elite-hud-preview-title"))
                        .color(COLOR_TEXT_SECONDARY)
                        .size(FONT_META),
                );
                ui.label(
                    RichText::new(t!("elite-hud-dominant-led", "hex" => &dominant_hex))
                        .color(COLOR_TEXT_MUTED)
                        .size(FONT_SMALL)
                        .monospace(),
                );
                theme::led_swatch(ui, to_c32(dominant), 12.0);
            });
            ui.add_space(SPACE_XS);

            let canvas_w = ui.available_width().max(120.0);
            let (rect, _) = ui.allocate_exact_size(Vec2::new(canvas_w, 138.0), Sense::hover());
            if ui.is_rect_visible(rect) {
                let p = ui.painter_at(rect);
                let w = rect.width();
                let margin = (w * 0.08).clamp(10.0, 26.0);
                let scale = (w / 320.0).clamp(0.55, 1.0);

                p.rect_filled(
                    rect,
                    CornerRadius::same(RADIUS_CONTROL),
                    Color32::from_rgb(0x09, 0x0b, 0x0f),
                );
                p.rect_stroke(
                    rect,
                    CornerRadius::same(RADIUS_CONTROL),
                    Stroke::new(1.0, hud_dim),
                    egui::StrokeKind::Inside,
                );

                // Top heading tape
                let tape_y = rect.min.y + 18.0;
                p.line_segment(
                    [
                        Pos2::new(rect.min.x + margin, tape_y),
                        Pos2::new(rect.max.x - margin, tape_y),
                    ],
                    Stroke::new(1.2, hud_dim),
                );
                for i in -4..=4 {
                    let x = rect.center().x + i as f32 * (18.0 * scale);
                    let h = if i == 0 { 8.0 } else { 4.0 };
                    p.line_segment(
                        [Pos2::new(x, tape_y - h), Pos2::new(x, tape_y)],
                        Stroke::new(1.4, hud_main),
                    );
                }

                // Left & right cockpit brackets
                let mid_y = rect.center().y + 6.0;
                let left_x = rect.min.x + margin;
                let right_x = rect.max.x - margin;
                let bracket_half = 26.0 * scale;
                let tick_len = 10.0 * scale;
                p.line_segment(
                    [
                        Pos2::new(left_x, mid_y - bracket_half),
                        Pos2::new(left_x, mid_y + bracket_half),
                    ],
                    Stroke::new(2.0, hud_main),
                );
                p.line_segment(
                    [
                        Pos2::new(right_x, mid_y - bracket_half),
                        Pos2::new(right_x, mid_y + bracket_half),
                    ],
                    Stroke::new(2.0, hud_main),
                );
                for k in 0..4 {
                    let bar_y = mid_y + (18.0 - k as f32 * 10.0) * scale;
                    p.line_segment(
                        [
                            Pos2::new(left_x + 4.0 * scale, bar_y),
                            Pos2::new(left_x + 4.0 * scale + tick_len, bar_y),
                        ],
                        Stroke::new(2.2, hud_main),
                    );
                    p.line_segment(
                        [
                            Pos2::new(right_x - 4.0 * scale - tick_len, bar_y),
                            Pos2::new(right_x - 4.0 * scale, bar_y),
                        ],
                        Stroke::new(2.2, hud_main),
                    );
                }

                // Central ship wireframe + shield rings (left-of-center)
                let ship_offset = (w * 0.16).clamp(26.0, 56.0);
                let ship_c = Pos2::new(rect.center().x - ship_offset, mid_y + 4.0);
                for r in [22.0, 27.0, 32.0] {
                    p.circle_stroke(ship_c, r * scale, Stroke::new(1.6, shields));
                }
                let ship_pts = [
                    Pos2::new(ship_c.x, ship_c.y - 13.0 * scale),
                    Pos2::new(ship_c.x + 12.0 * scale, ship_c.y + 8.0 * scale),
                    Pos2::new(ship_c.x, ship_c.y + 4.0 * scale),
                    Pos2::new(ship_c.x - 12.0 * scale, ship_c.y + 8.0 * scale),
                    Pos2::new(ship_c.x, ship_c.y - 13.0 * scale),
                ];
                for win in ship_pts.windows(2) {
                    p.line_segment([win[0], win[1]], Stroke::new(1.8, hud_main));
                }

                // Mini scanner / radar disc (right-of-center)
                let radar_offset = (w * 0.17).clamp(28.0, 60.0);
                let radar_c = Pos2::new(rect.center().x + radar_offset, mid_y + 4.0);
                let radar_r = 32.0 * scale;
                p.circle_stroke(radar_c, radar_r, Stroke::new(1.4, hud_main));
                p.circle_stroke(radar_c, 17.0 * scale, Stroke::new(1.0, hud_dim));
                p.line_segment(
                    [
                        Pos2::new(radar_c.x - radar_r, radar_c.y),
                        Pos2::new(radar_c.x + radar_r, radar_c.y),
                    ],
                    Stroke::new(0.8, hud_dim),
                );
                let blip_r = (4.0 * scale).max(2.5);
                p.circle_filled(
                    Pos2::new(radar_c.x - 12.0 * scale, radar_c.y - 10.0 * scale),
                    blip_r,
                    friendly,
                );
                p.circle_filled(
                    Pos2::new(radar_c.x + 14.0 * scale, radar_c.y - 7.0 * scale),
                    blip_r,
                    hostile,
                );
                p.circle_filled(
                    Pos2::new(radar_c.x + 5.0 * scale, radar_c.y + 14.0 * scale),
                    blip_r,
                    neutral,
                );
            }

            ui.add_space(SPACE_XS);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(SPACE_MD, SPACE_XS);
                for (lbl, col) in [
                    (t!("elite-hud-preview-primary"), hud_main),
                    (t!("elite-hud-preview-shields"), shields),
                    (t!("elite-hud-preview-friendly"), friendly),
                    (t!("elite-hud-preview-hostile"), hostile),
                    (t!("elite-hud-preview-npc"), npc_skin),
                ] {
                    let mut job = egui::text::LayoutJob::default();
                    job.append(
                        "● ",
                        0.0,
                        egui::TextFormat::simple(FontId::proportional(FONT_SMALL), col),
                    );
                    job.append(
                        &lbl,
                        0.0,
                        egui::TextFormat::simple(
                            FontId::proportional(FONT_SMALL),
                            COLOR_TEXT_SECONDARY,
                        ),
                    );
                    ui.label(job);
                }
            });
        });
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
                        let _ = tab.ui(
                            ui,
                            profile.target_game.as_deref(),
                            Some(RgbColor::new(0x78, 0x00, 0xB6)),
                        );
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

    #[test]
    fn elite_hud_state_and_preview_render_cleanly_across_presets() {
        let ctx = egui::Context::default();
        let mut tab = SimulatorsTab::new_empty();
        tab.selected_game = GameId::EliteDangerous;
        tab.elite_hud.edhm_detected = true;
        tab.elite_hud.graphics_dir = Some(PathBuf::from("/fake/Options/Graphics"));

        for preset in ELITE_HUD_PRESETS {
            tab.elite_hud.matrix = preset.matrix;
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 900.0),
                )),
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = tab.ui(
                        ui,
                        Some("elite_dangerous"),
                        Some(RgbColor::new(0, 220, 255)),
                    );
                });
            });
            out.textures_delta.clear();
        }

        let suggested = EliteHudMatrix::from_led_color(RgbColor::new(0, 220, 255));
        assert!(suggested.validate().is_ok());
    }

    #[test]
    fn simulators_layout_never_overflows_viewport_with_long_paths() {
        let ctx = egui::Context::default();
        let mut tab = SimulatorsTab::new_empty();
        tab.selected_game = GameId::EliteDangerous;

        let long_bindings_dir = PathBuf::from(
            "/home/pilot/.local/share/Steam/steamapps/compatdata/359320/pfx/drive_c/users/steamuser/AppData/Local/Frontier Developments/Elite Dangerous/Options/Bindings",
        );
        let long_graphics_dir = PathBuf::from(
            "/home/pilot/.local/share/Steam/steamapps/compatdata/359320/pfx/drive_c/users/steamuser/AppData/Local/Frontier Developments/Elite Dangerous/Options/Graphics",
        );
        let inst = GameInstallation {
            game: GameId::EliteDangerous,
            config_dir: long_bindings_dir.clone(),
            runtime_tag: "Proton Experimental".to_string(),
            active_file: Some(long_bindings_dir.join("X56DeckCustomVeryLongPresetName.4.2.binds")),
            files: vec![GameBindingFile {
                path: long_bindings_dir.join("X56DeckCustomVeryLongPresetName.4.2.binds"),
                file_name: "X56DeckCustomVeryLongPresetName.4.2.binds".to_string(),
                label: "X56DeckCustomVeryLongPresetName".to_string(),
                version_label: Some("4.2".to_string()),
                is_active: true,
            }],
            sub_targets: Vec::new(),
            warnings: vec![
                "Long warning message from BindingLoadingErrors.log describing an unexpected XML element inside Options/Bindings".to_string(),
            ],
        };
        tab.apply_detections_for_game(GameId::EliteDangerous, vec![inst]);
        tab.state_mut(GameId::EliteDangerous).status_message = Some((
            format!("Injected preset into {}", long_bindings_dir.display()),
            false,
        ));
        tab.elite_hud.graphics_dir = Some(long_graphics_dir.clone());
        tab.elite_hud.edhm_detected = true;
        tab.elite_hud.status_message = Some((
            format!(
                "HUD matrix saved to {}",
                long_graphics_dir
                    .join(GRAPHICS_OVERRIDE_FILE_NAME)
                    .display()
            ),
            false,
        ));

        for width in [1440.0_f32, 1100.0, 900.0, 740.0, 540.0, 380.0] {
            for frame in 0..2 {
                let raw = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 900.0),
                    )),
                    ..Default::default()
                };
                let mut used_max_x = 0.0_f32;
                let mut out = ctx.run_ui(raw, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let _ = tab.ui(
                            ui,
                            Some("elite_dangerous"),
                            Some(RgbColor::new(0x78, 0x00, 0xB6)),
                        );
                        used_max_x = ui.min_rect().max.x;
                    });
                });
                out.textures_delta.clear();

                let has_id_clash = out.shapes.iter().any(|clipped| {
                    let dbg = format!("{:?}", clipped.shape);
                    dbg.contains("First use of") || dbg.contains("Second use of")
                });
                assert!(
                    !has_id_clash,
                    "duplicate egui ID at width {width} (frame {frame})"
                );
                assert!(
                    used_max_x <= width + 2.0,
                    "simulators layout overflowed viewport width {width} (used_max_x={used_max_x}, frame={frame})"
                );
            }
        }
    }
}
