//! Sexta sección del sidebar: gestor Master-Detail multi-simulador.
//!
//! Muestra todos los simuladores soportados y en hoja de ruta (`GameId::ALL`),
//! agrupando en la columna izquierda los detectados automáticamente en el sistema
//! y el catálogo completo (incluyendo simuladores marcados como "Próximamente").

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc;

use eframe::egui::{self, CornerRadius, RichText, Sense, Stroke, Ui, Vec2};
use x56_core::{
    adapter_for, all_game_descriptors, t, FullProfile, GameAuditReport, GameDescriptor,
    GameExportOptions, GameId, GameImportOptions, GameInstallation, ImportMode, ModeSlot,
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

/// Acción devuelta por [`SimulatorsTab::ui`] hacia [`crate::app::X56App`].
pub enum SimulatorsAction {
    None,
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
    pub selected_file_by_game: BTreeMap<GameId, Option<PathBuf>>,
    pub preset_name_input: String,
    pub sub_target_input: String,
    pub strip_conflicting_interface0: bool,
    pub activate_preset: bool,
    pub create_backup: bool,
    pub last_audit_by_game: BTreeMap<GameId, GameAuditReport>,
    pub status_message: Option<(String, bool)>,
    dialog_rx: Option<mpsc::Receiver<(SimDialogMode, GameId, Option<PathBuf>)>>,
}

impl Default for SimulatorsTab {
    fn default() -> Self {
        Self::new()
    }
}

impl SimulatorsTab {
    pub fn new() -> Self {
        let mut tab = Self::new_empty();
        tab.refresh_all_detections();
        tab
    }

    pub fn new_empty() -> Self {
        Self {
            selected_game: GameId::EliteDangerous,
            installations_by_game: BTreeMap::new(),
            selected_file_by_game: BTreeMap::new(),
            preset_name_input: "X56DeckCustom".to_string(),
            sub_target_input: String::new(),
            strip_conflicting_interface0: true,
            activate_preset: false,
            create_backup: true,
            last_audit_by_game: BTreeMap::new(),
            status_message: None,
            dialog_rx: None,
        }
    }

    pub fn refresh_all_detections(&mut self) {
        self.installations_by_game.clear();
        for desc in all_game_descriptors() {
            if !desc.capabilities.implemented {
                continue;
            }
            let found = adapter_for(desc.id).detect();
            if !found.is_empty() {
                self.selected_file_by_game
                    .entry(desc.id)
                    .or_insert_with(|| found.first().and_then(|i| i.active_file.clone()));
                self.installations_by_game.insert(desc.id, found);
            }
        }
    }

    /// Sincroniza el simulador seleccionado desde `FullProfile::target_game`.
    pub fn sync_from_target_game(&mut self, target_game: Option<&str>) {
        if let Some(slug) = target_game {
            if let Some(game) = GameId::from_slug(slug) {
                self.selected_game = game;
            }
        }
    }

    fn selected_file_for(&self, game: GameId) -> Option<PathBuf> {
        self.selected_file_by_game
            .get(&game)
            .and_then(|opt| opt.clone())
    }

    fn current_export_options(&self) -> GameExportOptions {
        let preset = self.preset_name_input.trim();
        let sub = self.sub_target_input.trim();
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
            strip_conflicting_interface0: self.strip_conflicting_interface0,
            activate_preset: self.activate_preset,
            create_backup: self.create_backup,
        }
    }

    fn spawn_dialog(&mut self, mode: SimDialogMode, desc: &GameDescriptor) {
        if self.dialog_rx.is_some() {
            return;
        }
        let game = desc.id;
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
                self.installations_by_game
                    .get(&game)
                    .and_then(|v| v.first())
                    .map(|i| i.config_dir.clone())
            });

        let ext_first = exts.first().map(String::as_str).unwrap_or("xml");
        let base_name = if self.preset_name_input.trim().is_empty() {
            "X56DeckCustom"
        } else {
            self.preset_name_input.trim()
        };
        let default_file = if game == GameId::EliteDangerous {
            format!("{base_name}.4.2.binds")
        } else {
            format!("{base_name}.{ext_first}")
        };

        let (tx, rx) = mpsc::channel();
        self.dialog_rx = Some(rx);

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
        });
    }

    fn poll_dialog(&mut self, profile: &FullProfile) -> SimulatorsAction {
        let Some(rx) = self.dialog_rx.as_ref() else {
            return SimulatorsAction::None;
        };

        match rx.try_recv() {
            Ok((mode, game, Some(path))) => {
                self.dialog_rx = None;
                match mode {
                    SimDialogMode::PickFile => {
                        self.selected_file_by_game.insert(game, Some(path));
                        self.run_audit(game, profile)
                    }
                    SimDialogMode::SaveExport => {
                        let adapter = adapter_for(game);
                        let desc = adapter.descriptor();
                        let default_ext = desc
                            .capabilities
                            .file_extensions
                            .first()
                            .copied()
                            .unwrap_or("xml");
                        let final_path = if path.extension().is_some() {
                            path
                        } else {
                            let mut s = path.display().to_string();
                            s.push('.');
                            s.push_str(default_ext);
                            PathBuf::from(s)
                        };
                        self.export_to_file(game, profile, final_path)
                    }
                }
            }
            Ok((_, _, None)) => {
                self.dialog_rx = None;
                SimulatorsAction::None
            }
            Err(mpsc::TryRecvError::Empty) => SimulatorsAction::None,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.dialog_rx = None;
                SimulatorsAction::None
            }
        }
    }

    fn run_audit(&mut self, game: GameId, profile: &FullProfile) -> SimulatorsAction {
        let adapter = adapter_for(game);
        let selected = self.selected_file_for(game);
        match adapter.audit(profile, selected.as_deref()) {
            Ok(report) => {
                let matched_s = report.matched_cells.to_string();
                let total_s = report.total_cells_checked.to_string();
                let (msg, is_err) = if report.is_clean() {
                    (
                        t!("elite-status-audit-ok", "matched" => &matched_s, "total" => &total_s),
                        false,
                    )
                } else {
                    let c_s = report.interface0_conflicts.len().to_string();
                    let m_s = report.missing_keys.len().to_string();
                    let mm_s = report.mismatched_actions.len().to_string();
                    (
                        t!(
                            "elite-status-audit-issues",
                            "conflicts" => &c_s,
                            "missing" => &m_s,
                            "mismatches" => &mm_s
                        ),
                        true,
                    )
                };
                self.last_audit_by_game.insert(game, report);
                self.status_message = Some((msg.clone(), is_err));
                SimulatorsAction::BannerMessage {
                    message: msg,
                    is_error: is_err,
                }
            }
            Err(err) => {
                let err_s = err.to_string();
                let msg = t!("sim-status-err", "game" => game.display_name(), "err" => &err_s);
                self.status_message = Some((msg.clone(), true));
                SimulatorsAction::BannerMessage {
                    message: msg,
                    is_error: true,
                }
            }
        }
    }

    fn run_import_link(&mut self, game: GameId, profile: &FullProfile) -> SimulatorsAction {
        let adapter = adapter_for(game);
        let selected = self.selected_file_for(game);
        let mut updated = profile.clone();
        let sub = self.sub_target_input.trim();
        let opts = GameImportOptions {
            mode: ImportMode::LinkExisting {
                sync_keys_from_binds: false,
            },
            sub_target: if sub.is_empty() {
                None
            } else {
                Some(sub.to_string())
            },
        };
        match adapter.import(&mut updated, selected.as_deref(), &opts) {
            Ok(rep) => {
                let linked_s = rep.cells_linked.to_string();
                let synced_s = rep.cells_keys_synced.to_string();
                let msg = t!(
                    "sim-status-import-ok",
                    "game" => game.display_name(),
                    "linked" => &linked_s,
                    "synced" => &synced_s
                );
                if let Ok(audit_rep) = adapter.audit(&updated, selected.as_deref()) {
                    self.last_audit_by_game.insert(game, audit_rep);
                }
                self.status_message = Some((msg.clone(), false));
                SimulatorsAction::ProfileUpdated {
                    profile: Box::new(updated),
                    message: msg,
                }
            }
            Err(err) => {
                let err_s = err.to_string();
                let msg = t!("sim-status-err", "game" => game.display_name(), "err" => &err_s);
                self.status_message = Some((msg.clone(), true));
                SimulatorsAction::BannerMessage {
                    message: msg,
                    is_error: true,
                }
            }
        }
    }

    fn export_to_file(
        &mut self,
        game: GameId,
        profile: &FullProfile,
        dest: PathBuf,
    ) -> SimulatorsAction {
        let adapter = adapter_for(game);
        let template = self.selected_file_for(game);
        let opts = self.current_export_options();
        match adapter.export_to_file(profile, template.as_deref(), &dest, &opts) {
            Ok(report) => {
                let upd_s = report.actions_updated.len().to_string();
                let path_s = dest.display().to_string();
                let msg = t!(
                    "sim-status-export-ok",
                    "game" => game.display_name(),
                    "updated" => &upd_s,
                    "path" => &path_s
                );
                self.status_message = Some((msg.clone(), false));
                SimulatorsAction::BannerMessage {
                    message: msg,
                    is_error: false,
                }
            }
            Err(err) => {
                let err_s = err.to_string();
                let msg = t!("sim-status-err", "game" => game.display_name(), "err" => &err_s);
                self.status_message = Some((msg.clone(), true));
                SimulatorsAction::BannerMessage {
                    message: msg,
                    is_error: true,
                }
            }
        }
    }

    fn inject_into_game(&mut self, game: GameId, profile: &FullProfile) -> SimulatorsAction {
        let target_dir = self
            .installations_by_game
            .get(&game)
            .and_then(|v| v.first())
            .map(|i| i.config_dir.clone());
        let Some(dir) = target_dir else {
            return SimulatorsAction::None;
        };
        let adapter = adapter_for(game);
        let template = self.selected_file_for(game);
        let opts = self.current_export_options();
        match adapter.inject(profile, template.as_deref(), Some(&dir), &opts) {
            Ok(report) => {
                self.refresh_all_detections();
                if let Some(ref out_p) = report.output_path {
                    self.selected_file_by_game.insert(game, Some(out_p.clone()));
                }
                let updated_selected = self.selected_file_for(game);
                if let Ok(audit_rep) = adapter.audit(profile, updated_selected.as_deref()) {
                    self.last_audit_by_game.insert(game, audit_rep);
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
                self.status_message = Some((msg.clone(), false));
                SimulatorsAction::BannerMessage {
                    message: msg,
                    is_error: false,
                }
            }
            Err(err) => {
                let err_s = err.to_string();
                let msg = t!("sim-status-err", "game" => game.display_name(), "err" => &err_s);
                self.status_message = Some((msg.clone(), true));
                SimulatorsAction::BannerMessage {
                    message: msg,
                    is_error: true,
                }
            }
        }
    }

    pub fn ui(&mut self, ui: &mut Ui, profile: &FullProfile) -> SimulatorsAction {
        let mut action = self.poll_dialog(profile);
        let descriptors = all_game_descriptors();
        let avail_w = ui.available_width();

        if avail_w >= 860.0 {
            ui.horizontal_top(|ui| {
                let master_w = 248.0;
                ui.allocate_ui_with_layout(
                    Vec2::new(master_w, ui.available_height()),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        self.render_master_list(ui, &descriptors, profile);
                    },
                );
                ui.add_space(SPACE_MD);
                let detail_w = (ui.available_width()).max(320.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(detail_w, ui.available_height()),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        let inner = self.render_detail_panel(ui, &descriptors, profile);
                        if !matches!(inner, SimulatorsAction::None) {
                            action = inner;
                        }
                    },
                );
            });
        } else {
            self.render_master_list(ui, &descriptors, profile);
            ui.add_space(SPACE_MD);
            let inner = self.render_detail_panel(ui, &descriptors, profile);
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
        profile: &FullProfile,
    ) {
        theme::card_frame().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                theme::section_heading(ui, &t!("sim-master-title"));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let refresh_lbl = icons::REFRESH_CW.to_string();
                    if theme::ghost_button(ui, &refresh_lbl)
                        .on_hover_text(t!("elite-refresh"))
                        .clicked()
                    {
                        self.refresh_all_detections();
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

            egui::ScrollArea::vertical()
                .id_salt("sim_master_list_scroll")
                .max_height(520.0)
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
                                .installations_by_game
                                .get(&desc.id)
                                .and_then(|v| v.first())
                                .map(|i| i.runtime_tag.clone());
                            self.render_master_item(ui, desc, true, tag.as_deref(), profile);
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
                        self.render_master_item(ui, desc, false, None, profile);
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
        profile: &FullProfile,
    ) {
        let is_selected = self.selected_game == desc.id;
        let is_profile_target =
            profile.target_game.as_deref().and_then(GameId::from_slug) == Some(desc.id);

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
                runtime_tag.unwrap_or("Detected").to_string()
            } else if desc.capabilities.implemented {
                t!("sim-status-manual")
            } else {
                t!("sim-status-coming-soon")
            };
            let sub_line = if is_profile_target {
                format!("{} · ★", desc.native_format)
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
            self.status_message = None;
        }
    }

    fn render_detail_panel(
        &mut self,
        ui: &mut Ui,
        descriptors: &[GameDescriptor],
        profile: &FullProfile,
    ) -> SimulatorsAction {
        let Some(desc) = descriptors
            .iter()
            .find(|d| d.id == self.selected_game)
            .cloned()
        else {
            return SimulatorsAction::None;
        };

        let mut action = SimulatorsAction::None;

        egui::ScrollArea::vertical()
            .id_salt("sim_detail_scroll")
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
                        profile.target_game.as_deref().and_then(GameId::from_slug) == Some(desc.id);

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
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(t!("sim-config-dir-label"))
                                .color(COLOR_TEXT_SECONDARY)
                                .size(FONT_META),
                        );
                        let dir_display = installations
                            .first()
                            .map(|i| i.config_dir.display().to_string())
                            .unwrap_or_else(|| t!("sim-not-detected"));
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
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let browse_lbl =
                                format!("{} {}", icons::FOLDER, t!("sim-btn-browse-file"));
                            if theme::secondary_button(ui, &browse_lbl).clicked() {
                                self.spawn_dialog(SimDialogMode::PickFile, &desc);
                            }
                        });
                    });

                    for inst in &installations {
                        for warn_msg in &inst.warnings {
                            ui.add_space(SPACE_XS);
                            ui.label(
                                RichText::new(t!("elite-errors-log-warning", "log" => warn_msg))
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
                                    self.selected_file_by_game.insert(desc.id, None);
                                    self.last_audit_by_game.remove(&desc.id);
                                }
                                for inst in &installations {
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
                                            self.selected_file_by_game
                                                .insert(desc.id, Some(bf.path.clone()));
                                            self.last_audit_by_game.remove(&desc.id);
                                        }
                                    }
                                }
                            });
                    });

                    ui.add_space(SPACE_SM);

                    // Bloque 2: Opciones específicas según GameCapabilities
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(SPACE_MD, SPACE_XS);
                        ui.label(
                            RichText::new(t!("elite-preset-name-label"))
                                .color(COLOR_TEXT_SECONDARY)
                                .size(FONT_META),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut self.preset_name_input)
                                .desired_width(170.0),
                        );

                        if desc.capabilities.supports_sub_target {
                            ui.label(
                                RichText::new(t!("sim-subtarget-label"))
                                    .color(COLOR_TEXT_SECONDARY)
                                    .size(FONT_META),
                            );
                            let sub_choices: Vec<String> = installations
                                .iter()
                                .flat_map(|i| i.sub_targets.iter().cloned())
                                .collect();
                            if !sub_choices.is_empty() {
                                let preview = if self.sub_target_input.trim().is_empty() {
                                    sub_choices[0].as_str()
                                } else {
                                    self.sub_target_input.trim()
                                };
                                egui::ComboBox::from_id_salt(("sim_subtarget_combo", desc.slug))
                                    .selected_text(preview)
                                    .width(150.0)
                                    .show_ui(ui, |ui| {
                                        for choice in &sub_choices {
                                            ui.selectable_value(
                                                &mut self.sub_target_input,
                                                choice.clone(),
                                                choice,
                                            );
                                        }
                                    });
                            }
                            ui.add(
                                egui::TextEdit::singleline(&mut self.sub_target_input)
                                    .desired_width(140.0),
                            );
                        }

                        if desc.capabilities.supports_strip_interface0 {
                            ui.checkbox(
                                &mut self.strip_conflicting_interface0,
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
                            ui.checkbox(&mut self.activate_preset, activate_lbl);
                        }
                        ui.checkbox(&mut self.create_backup, t!("elite-opt-create-backup"));
                    });

                    ui.add_space(SPACE_MD);

                    // Bloque 3: Barra de acciones fija
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(SPACE_SM, SPACE_XS);

                        if desc.capabilities.supports_audit {
                            let audit_lbl =
                                format!("{} {}", icons::SHIELD_CHECK, t!("elite-btn-audit"));
                            if theme::secondary_button(ui, &audit_lbl).clicked() {
                                action = self.run_audit(desc.id, profile);
                            }
                        }

                        if desc.capabilities.supports_import {
                            let import_lbl =
                                format!("{} {}", icons::DOWNLOAD, t!("elite-btn-import-link"));
                            if theme::secondary_button(ui, &import_lbl).clicked() {
                                action = self.run_import_link(desc.id, profile);
                            }
                        }

                        if desc.capabilities.supports_export {
                            let export_lbl =
                                format!("{} {}", icons::FILE_CODE, t!("sim-btn-export-file"));
                            if theme::secondary_button(ui, &export_lbl).clicked() {
                                self.spawn_dialog(SimDialogMode::SaveExport, &desc);
                            }
                        }

                        if desc.capabilities.supports_inject {
                            let inject_lbl =
                                format!("{} {}", icons::UPLOAD, t!("sim-btn-inject-game"));
                            ui.add_enabled_ui(is_detected, |ui| {
                                if theme::primary_button(ui, &inject_lbl).clicked() {
                                    action = self.inject_into_game(desc.id, profile);
                                }
                            });
                        }
                    });

                    if let Some((ref msg, is_err)) = self.status_message {
                        ui.add_space(SPACE_SM);
                        ui.label(
                            RichText::new(msg)
                                .color(if is_err {
                                    COLOR_NEGATIVE
                                } else {
                                    COLOR_POSITIVE
                                })
                                .size(FONT_META),
                        );
                    }

                    // Bloque 4: Visor unificado de auditoría
                    if let Some(report) = self.last_audit_by_game.get(&desc.id) {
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
                                });

                                egui::ScrollArea::vertical()
                                    .id_salt("sim_audit_issues_scroll")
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
    use x56_core::{GameActionMismatch, GameInterface0Conflict, GameMissingKeyIssue};

    #[test]
    fn simulators_master_detail_renders_desktop_and_narrow_without_id_clashes() {
        let ctx = egui::Context::default();
        let mut tab = SimulatorsTab::new_empty();
        tab.last_audit_by_game.insert(
            GameId::EliteDangerous,
            GameAuditReport {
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
            },
        );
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
                        let _ = tab.ui(ui, &profile);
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
}
