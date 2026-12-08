//! Axis response curves, deadband, live transfer HUD, and 2D gimbal telemetry tab.

use eframe::egui::{
    self, Align, Color32, CornerRadius, FontId, Layout, Margin, Pos2, Rect, RichText, Sense,
    Stroke, StrokeKind, Ui, Vec2,
};
use x56_core::{AxisConfig, DeviceKind, X56Device, X56Manager};

use crate::curve_math::{CurveParameters, CurveType, LiveAxesState, LiveInputPoller};
use crate::theme::{self, PhysicalSpring};

/// Virtual UI axis IDs for the analog stick ministick and throttle mini-gimbal.
pub const AXIS_MINISTICK_X: u8 = 0x38;
pub const AXIS_MINISTICK_Y: u8 = 0x39;
pub const AXIS_THROTTLE_MINISTICK_X: u8 = 0x3a;
pub const AXIS_THROTTLE_MINISTICK_Y: u8 = 0x3b;

const DEADBAND_FILL: Color32 = Color32::from_rgba_unmultiplied_const(229, 72, 77, 22);
const DEADBAND_STROKE: Color32 = Color32::from_rgba_unmultiplied_const(229, 72, 77, 96);
const SATURATION_FILL: Color32 = Color32::from_rgba_unmultiplied_const(237, 237, 237, 12);
const CROSSHAIR_GUIDE: Color32 = Color32::from_rgba_unmultiplied_const(76, 195, 138, 100);

pub struct CurvesTab {
    pub selected_device: DeviceKind,
    pub selected_axis_id: u8,
    pub params: CurveParameters,
    pub hall_zero: u16,
    pub installed_spring: PhysicalSpring,
    pub eeprom_synced: bool,
    pub status_message: Option<(String, bool)>,
    pub stick_usb: Option<(String, u16, u16)>,
    pub throttle_usb: Option<(String, u16, u16)>,
    last_hw_scan: std::time::Instant,
}

impl Default for CurvesTab {
    fn default() -> Self {
        let mut tab = Self {
            selected_device: DeviceKind::Stick,
            selected_axis_id: 0x30,
            params: CurveParameters::default(),
            hall_zero: 0x8000,
            installed_spring: PhysicalSpring::Green47mm,
            eeprom_synced: false,
            status_message: None,
            stick_usb: None,
            throttle_usb: None,
            last_hw_scan: std::time::Instant::now(),
        };
        tab.read_from_hardware();
        tab
    }
}

impl CurvesTab {
    /// Refreshes the cached USB device descriptors using `X56Device::enumerate()`.
    fn refresh_usb_devices(&mut self) {
        let mut stick = None;
        let mut throttle = None;
        for desc in X56Device::enumerate() {
            let entry = (
                desc.path.to_string_lossy().into_owned(),
                desc.vendor_id,
                desc.product_id,
            );
            match desc.kind {
                DeviceKind::Stick if stick.is_none() => stick = Some(entry),
                DeviceKind::Throttle if throttle.is_none() => throttle = Some(entry),
                _ => {}
            }
        }
        self.stick_usb = stick;
        self.throttle_usb = throttle;
        self.last_hw_scan = std::time::Instant::now();
    }

    fn is_virtual_ministick(&self) -> bool {
        (self.selected_device == DeviceKind::Stick
            && matches!(self.selected_axis_id, AXIS_MINISTICK_X | AXIS_MINISTICK_Y))
            || (self.selected_device == DeviceKind::Throttle
                && matches!(
                    self.selected_axis_id,
                    AXIS_THROTTLE_MINISTICK_X | AXIS_THROTTLE_MINISTICK_Y
                ))
    }

    fn is_bipolar_axis(&self) -> bool {
        !(self.selected_device == DeviceKind::Throttle
            && matches!(self.selected_axis_id, 0x30 | 0x31))
    }

    fn localized_device_name(&self) -> String {
        match self.selected_device {
            DeviceKind::Stick => x56_core::t!("curves-stick-short"),
            DeviceKind::Throttle => x56_core::t!("curves-throttle-short"),
        }
    }

    fn axis_adc_spec(&self) -> String {
        match (self.selected_device, self.selected_axis_id) {
            (DeviceKind::Stick, 0x30 | 0x31) => x56_core::t!("curves-adc-16bit"),
            (DeviceKind::Stick, 0x32 | 0x35) => x56_core::t!("curves-adc-12bit"),
            (
                _,
                AXIS_MINISTICK_X
                | AXIS_MINISTICK_Y
                | AXIS_THROTTLE_MINISTICK_X
                | AXIS_THROTTLE_MINISTICK_Y,
            ) => x56_core::t!("curves-adc-8bit"),
            (DeviceKind::Throttle, _) => x56_core::t!("curves-adc-10bit"),
            _ => x56_core::t!("curves-adc-16bit"),
        }
    }

    /// Reads the active axis parameters from hardware EEPROM when connected.
    pub fn read_from_hardware(&mut self) {
        self.refresh_usb_devices();

        if self.is_virtual_ministick() {
            self.eeprom_synced = false;
            self.status_message = Some((x56_core::t!("curves-ministick-no-eeprom"), false));
            return;
        }

        if let Ok(cfg) = X56Manager::get_axis_config(
            self.selected_device,
            &format!("{:#04x}", self.selected_axis_id),
        ) {
            self.params.xsat = cfg.xsat;
            self.params.ysat = cfg.ysat;
            self.params.deadband = cfg.deadband;
            self.params.curvature = cfg.curvature;
            self.params.profile = cfg.profile;
            self.params.sync_curve_type_from_hardware();
            self.hall_zero = cfg.hall_zero;
            self.eeprom_synced = true;
            self.status_message = Some((x56_core::t!("curves-status-eeprom-synced"), false));
        } else {
            self.eeprom_synced = false;
            let dev_str = self.localized_device_name();
            self.status_message = Some((
                x56_core::t!("curves-status-sim-mode", "device" => &dev_str),
                false,
            ));
        }
    }

    /// Resets the active axis parameters to genuine 1:1 linear defaults.
    pub fn reset_current_axis(&mut self) {
        self.params = CurveParameters::linear();
        self.eeprom_synced = false;
        self.status_message = Some((x56_core::t!("curves-status-reset"), false));
    }

    /// Writes the active axis curve parameters to hardware EEPROM.
    pub fn apply_to_hardware(&mut self) {
        self.refresh_usb_devices();

        if self.is_virtual_ministick() {
            self.eeprom_synced = false;
            self.status_message = Some((x56_core::t!("curves-ministick-no-eeprom-apply"), true));
            return;
        }

        let Ok(cfg) = AxisConfig::new(
            self.selected_axis_id,
            self.params.xsat,
            self.params.ysat,
            self.params.deadband,
            self.params.curvature,
            self.params.profile,
            self.hall_zero,
        ) else {
            self.status_message = Some((x56_core::t!("curves-params-out-of-range"), true));
            return;
        };

        if let Ok(dev) = X56Device::open(self.selected_device) {
            match dev.set_axis_config(&cfg) {
                Ok(_) => {
                    self.eeprom_synced = true;
                    let mut preview_notes = Vec::new();
                    if self.params.curve_type == CurveType::Bezier {
                        preview_notes.push(x56_core::t!("curves-feature-bezier"));
                    }
                    if self.params.invert {
                        preview_notes.push(x56_core::t!("curves-feature-invert"));
                    }
                    let base = x56_core::t!("curves-applied-success");
                    let msg = if preview_notes.is_empty() {
                        base
                    } else {
                        let sep = format!(" {} ", x56_core::t!("curves-join-and"));
                        let features = preview_notes.join(&sep);
                        x56_core::t!(
                            "curves-applied-preview-note",
                            "base" => &base,
                            "features" => &features
                        )
                    };
                    self.status_message = Some((msg, false));
                }
                Err(err) => {
                    self.eeprom_synced = false;
                    let err_str = err.to_string();
                    self.status_message =
                        Some((x56_core::t!("curves-apply-err", "err" => &err_str), true));
                }
            }
        } else {
            self.eeprom_synced = false;
            let dev_str = self.localized_device_name();
            self.status_message = Some((
                x56_core::t!("curves-no-usb-eeprom", "device" => &dev_str),
                true,
            ));
        }
    }

    /// Returns the normalized physical input and raw scaled ADC sample for the selected axis.
    fn current_live_input(&self, state: &LiveAxesState) -> (f64, u16) {
        match (self.selected_device, self.selected_axis_id) {
            (DeviceKind::Stick, 0x30) => (state.stick_x, state.raw_adc_x),
            (DeviceKind::Stick, 0x31) => (state.stick_y, state.raw_adc_y),
            (DeviceKind::Stick, 0x32 | 0x35) => {
                let adc12 = ((state.stick_z + 1.0) * 0.5 * 4095.0)
                    .round()
                    .clamp(0.0, 4095.0) as u16;
                (state.stick_z, adc12)
            }
            (DeviceKind::Stick, AXIS_MINISTICK_X) => {
                let adc8 = ((state.ministick_x + 1.0) * 0.5 * 255.0)
                    .round()
                    .clamp(0.0, 255.0) as u16;
                (state.ministick_x, adc8)
            }
            (DeviceKind::Stick, AXIS_MINISTICK_Y) => {
                let adc8 = ((state.ministick_y + 1.0) * 0.5 * 255.0)
                    .round()
                    .clamp(0.0, 255.0) as u16;
                (state.ministick_y, adc8)
            }
            (DeviceKind::Throttle, 0x30) => {
                let adc10 = (state.throttle_left * 1023.0).round().clamp(0.0, 1023.0) as u16;
                (state.throttle_left, adc10)
            }
            (DeviceKind::Throttle, 0x31) => {
                let adc10 = (state.throttle_right * 1023.0).round().clamp(0.0, 1023.0) as u16;
                (state.throttle_right, adc10)
            }
            (DeviceKind::Throttle, 0x32) => {
                let adc10 = ((state.rotary_1 + 1.0) * 0.5 * 1023.0)
                    .round()
                    .clamp(0.0, 1023.0) as u16;
                (state.rotary_1, adc10)
            }
            (DeviceKind::Throttle, 0x35) => {
                let adc10 = ((state.rotary_2 + 1.0) * 0.5 * 1023.0)
                    .round()
                    .clamp(0.0, 1023.0) as u16;
                (state.rotary_2, adc10)
            }
            (DeviceKind::Throttle, 0x36) => {
                let adc10 = ((state.rotary_4 + 1.0) * 0.5 * 1023.0)
                    .round()
                    .clamp(0.0, 1023.0) as u16;
                (state.rotary_4, adc10)
            }
            (DeviceKind::Throttle, 0x37) => {
                let adc10 = ((state.rotary_3 + 1.0) * 0.5 * 1023.0)
                    .round()
                    .clamp(0.0, 1023.0) as u16;
                (state.rotary_3, adc10)
            }
            (DeviceKind::Throttle, AXIS_THROTTLE_MINISTICK_X) => {
                let adc8 = ((state.throttle_ministick_x + 1.0) * 0.5 * 255.0)
                    .round()
                    .clamp(0.0, 255.0) as u16;
                (state.throttle_ministick_x, adc8)
            }
            (DeviceKind::Throttle, AXIS_THROTTLE_MINISTICK_Y) => {
                let adc8 = ((state.throttle_ministick_y + 1.0) * 0.5 * 255.0)
                    .round()
                    .clamp(0.0, 255.0) as u16;
                (state.throttle_ministick_y, adc8)
            }
            _ => (0.0, 0),
        }
    }

    pub fn ui(
        &mut self,
        ui: &mut Ui,
        poller: &LiveInputPoller,
        _monitor: &x56_core::ButtonMonitor,
    ) {
        if self.last_hw_scan.elapsed() >= std::time::Duration::from_secs(2) {
            self.refresh_usb_devices();
        }

        let viewport_w = ui.available_width();
        ui.set_max_width(viewport_w);

        let live_state = poller.get_state();

        self.render_hardware_telemetry_bar(ui);
        ui.add_space(theme::SPACE_MD);

        let two_col_mode = viewport_w >= 840.0;

        egui::ScrollArea::vertical()
            .id_salt("curves_body_scroll")
            .max_width(viewport_w)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let body_w = ui.available_width().min(viewport_w);
                ui.set_max_width(body_w);
                ui.set_width(body_w);

                if two_col_mode {
                    let gap = theme::SPACE_MD;
                    let avail_cols = (body_w - gap).max(400.0);
                    let left_width = (avail_cols * 0.56).floor();
                    let right_width = (avail_cols - left_width).floor();

                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;

                        ui.allocate_ui_with_layout(
                            Vec2::new(left_width, 10.0),
                            Layout::top_down(Align::Min),
                            |ui| {
                                ui.set_max_width(left_width);
                                ui.set_width(left_width);
                                self.render_transfer_curve_section(ui, &live_state);
                                ui.add_space(theme::SPACE_MD);
                                self.render_telemetry_cards(ui, &live_state);
                            },
                        );

                        ui.allocate_ui_with_layout(
                            Vec2::new(right_width, 10.0),
                            Layout::top_down(Align::Min),
                            |ui| {
                                ui.set_max_width(right_width);
                                ui.set_width(right_width);
                                self.render_curve_type_selector(ui);
                                ui.add_space(theme::SPACE_MD);
                                self.render_axis_parameters_card(ui);
                                ui.add_space(theme::SPACE_MD);
                                self.render_physical_springs_card(ui);
                            },
                        );
                    });
                } else {
                    self.render_transfer_curve_section(ui, &live_state);
                    ui.add_space(theme::SPACE_MD);
                    self.render_telemetry_cards(ui, &live_state);
                    ui.add_space(theme::SPACE_MD);
                    ui.separator();
                    ui.add_space(theme::SPACE_MD);
                    self.render_curve_type_selector(ui);
                    ui.add_space(theme::SPACE_MD);
                    self.render_axis_parameters_card(ui);
                    ui.add_space(theme::SPACE_MD);
                    self.render_physical_springs_card(ui);
                }
            });
    }

    /// Unified top device + axis strip: single card housing Stick/Throttle switcher, USB telemetry, and axis buttons.
    fn render_hardware_telemetry_bar(&mut self, ui: &mut Ui) {
        theme::card_frame()
            .inner_margin(Margin::symmetric(
                theme::SPACE_MD as i8,
                theme::SPACE_SM as i8,
            ))
            .show(ui, |ui| {
                let inner_w = ui.available_width().max(100.0);
                ui.set_max_width(inner_w);
                ui.set_width(inner_w);

                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(theme::SPACE_SM, theme::SPACE_SM);

                    ui.label(
                        RichText::new(x56_core::t!("curves-active-device"))
                            .color(theme::COLOR_TEXT_MUTED)
                            .size(theme::FONT_META),
                    );

                    let compact = inner_w < 580.0;
                    let is_stick = self.selected_device == DeviceKind::Stick;
                    let stick_lbl = if compact {
                        x56_core::t!("curves-stick-short")
                    } else {
                        x56_core::t!("curves-stick-rhino")
                    };
                    if theme::segmented_button(ui, &stick_lbl, is_stick).clicked() && !is_stick {
                        self.selected_device = DeviceKind::Stick;
                        self.selected_axis_id = 0x30;
                        self.read_from_hardware();
                    }

                    let is_throttle = self.selected_device == DeviceKind::Throttle;
                    let thr_lbl = if compact {
                        x56_core::t!("curves-throttle-short")
                    } else {
                        x56_core::t!("curves-throttle-rhino")
                    };
                    if theme::segmented_button(ui, &thr_lbl, is_throttle).clicked() && !is_throttle
                    {
                        self.selected_device = DeviceKind::Throttle;
                        self.selected_axis_id = 0x30;
                        self.read_from_hardware();
                    }

                    ui.add_space(theme::SPACE_SM);

                    let adc_val = self.axis_adc_spec();
                    theme::meta_kv(
                        ui,
                        &x56_core::t!("curves-adc-label"),
                        &adc_val,
                        theme::COLOR_TEXT_SECONDARY,
                    );

                    let active_usb = match self.selected_device {
                        DeviceKind::Stick => self.stick_usb.as_ref(),
                        DeviceKind::Throttle => self.throttle_usb.as_ref(),
                    };
                    let offline_lbl = x56_core::t!("header-offline");
                    let (node_str, node_col) = match active_usb {
                        Some((path, vid, pid)) => {
                            if inner_w >= 920.0 {
                                (
                                    format!("{path} · {vid:04X}:{pid:04X}"),
                                    theme::COLOR_TEXT_PRIMARY,
                                )
                            } else {
                                (path.clone(), theme::COLOR_TEXT_PRIMARY)
                            }
                        }
                        None => (offline_lbl, theme::COLOR_TEXT_MUTED),
                    };
                    theme::meta_kv(ui, &x56_core::t!("curves-node-label"), &node_str, node_col);

                    let (sync_label, sync_dot_col, sync_text_col) =
                        match (self.eeprom_synced, inner_w >= 520.0) {
                            (true, true) => (
                                x56_core::t!("curves-eeprom-synced"),
                                theme::COLOR_POSITIVE,
                                theme::COLOR_TEXT_SECONDARY,
                            ),
                            (true, false) => (
                                x56_core::t!("curves-synced-short"),
                                theme::COLOR_POSITIVE,
                                theme::COLOR_TEXT_SECONDARY,
                            ),
                            (false, true) => (
                                x56_core::t!("curves-eeprom-modified"),
                                theme::COLOR_WARNING,
                                theme::COLOR_WARNING,
                            ),
                            (false, false) => (
                                x56_core::t!("curves-modified-short"),
                                theme::COLOR_WARNING,
                                theme::COLOR_WARNING,
                            ),
                        };
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = theme::SPACE_XS;
                        theme::status_dot(ui, sync_dot_col, 7.0);
                        ui.label(
                            RichText::new(sync_label)
                                .color(sync_text_col)
                                .size(theme::FONT_META),
                        );
                    });
                });

                ui.add_space(theme::SPACE_XS);
                ui.separator();
                ui.add_space(theme::SPACE_XS);

                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(theme::SPACE_XS, theme::SPACE_XS);
                    ui.label(
                        RichText::new(x56_core::t!("curves-active-axis"))
                            .color(theme::COLOR_TEXT_MUTED)
                            .size(theme::FONT_META),
                    );
                    ui.add_space(theme::SPACE_XS);

                    let compact = inner_w < 580.0;
                    let axes: Vec<(u8, String)> = match (self.selected_device, compact) {
                        (DeviceKind::Stick, false) => vec![
                            (0x30, x56_core::t!("curves-axis-x")),
                            (0x31, x56_core::t!("curves-axis-y")),
                            (0x35, x56_core::t!("curves-axis-z")),
                            (AXIS_MINISTICK_X, x56_core::t!("curves-axis-mini-x")),
                            (AXIS_MINISTICK_Y, x56_core::t!("curves-axis-mini-y")),
                        ],
                        (DeviceKind::Stick, true) => vec![
                            (0x30, x56_core::t!("curves-axis-x-short")),
                            (0x31, x56_core::t!("curves-axis-y-short")),
                            (0x35, x56_core::t!("curves-axis-z-short")),
                            (AXIS_MINISTICK_X, x56_core::t!("curves-axis-mini-x-short")),
                            (AXIS_MINISTICK_Y, x56_core::t!("curves-axis-mini-y-short")),
                        ],
                        (DeviceKind::Throttle, false) => vec![
                            (0x30, x56_core::t!("curves-axis-tl")),
                            (0x31, x56_core::t!("curves-axis-tr")),
                            (0x32, x56_core::t!("curves-axis-r1")),
                            (0x35, x56_core::t!("curves-axis-r2")),
                            (0x37, x56_core::t!("curves-axis-r3")),
                            (0x36, x56_core::t!("curves-axis-r4")),
                            (
                                AXIS_THROTTLE_MINISTICK_X,
                                x56_core::t!("curves-axis-thr-mini-x"),
                            ),
                            (
                                AXIS_THROTTLE_MINISTICK_Y,
                                x56_core::t!("curves-axis-thr-mini-y"),
                            ),
                        ],
                        (DeviceKind::Throttle, true) => vec![
                            (0x30, x56_core::t!("curves-axis-tl-short")),
                            (0x31, x56_core::t!("curves-axis-tr-short")),
                            (0x32, x56_core::t!("curves-axis-r1-short")),
                            (0x35, x56_core::t!("curves-axis-r2-short")),
                            (0x37, x56_core::t!("curves-axis-r3-short")),
                            (0x36, x56_core::t!("curves-axis-r4-short")),
                            (
                                AXIS_THROTTLE_MINISTICK_X,
                                x56_core::t!("curves-axis-mini-x-short"),
                            ),
                            (
                                AXIS_THROTTLE_MINISTICK_Y,
                                x56_core::t!("curves-axis-mini-y-short"),
                            ),
                        ],
                    };

                    for (id, label) in axes {
                        let is_active = self.selected_axis_id == id;
                        if theme::segmented_button(ui, &label, is_active).clicked() && !is_active {
                            self.selected_axis_id = id;
                            self.read_from_hardware();
                        }
                    }
                });
            });
    }

    /// Hero Moment 1: Transfer Response Curve inside `card_frame` -> `canvas_frame`.
    fn render_transfer_curve_section(&mut self, ui: &mut Ui, live_state: &LiveAxesState) {
        let (live_in, _raw_adc) = self.current_live_input(live_state);
        let live_out = self.params.evaluate(live_in);
        let is_bipolar = self.is_bipolar_axis();

        theme::card_frame().show(ui, |ui| {
            let inner_w = ui.available_width().max(120.0);
            ui.set_max_width(inner_w);
            ui.set_width(inner_w);

            let title = if inner_w >= 340.0 {
                x56_core::t!("curves-transfer-title")
            } else {
                x56_core::t!("curves-transfer-short")
            };

            ui.horizontal(|ui| {
                ui.set_width(inner_w);
                theme::section_heading(ui, &title);
            });

            ui.add_space(theme::SPACE_XS);
            ui.label(
                RichText::new(format!(
                    "{} {:.1}% · Expo {:.2} · Sat {:.1}%",
                    x56_core::t!("curves-deadband-short"),
                    self.params.deadband_pct(),
                    self.params.expo_factor(),
                    self.params.saturation_pct()
                ))
                .color(theme::COLOR_TEXT_MUTED)
                .size(theme::FONT_META)
                .monospace(),
            );

            ui.add_space(theme::SPACE_SM);

            theme::canvas_frame().show(ui, |ui| {
                let canvas_width = ui.available_width().max(100.0);
                let canvas_height = if canvas_width >= 360.0 {
                    (canvas_width * 0.72).clamp(280.0, 380.0)
                } else {
                    (canvas_width * 0.78).clamp(220.0, 320.0)
                };
                let (response, painter) =
                    ui.allocate_painter(Vec2::new(canvas_width, canvas_height), Sense::hover());
                let rect = response.rect;
                let painter = painter.with_clip_rect(rect);

                painter.rect_filled(rect, 0.0, theme::COLOR_SURFACE_LOWEST);

                let pad_left = 54.0;
                let pad_right = 24.0;
                let pad_top = 12.0;
                let pad_bottom = 26.0;
                let plot_rect = Rect::from_min_max(
                    Pos2::new(rect.min.x + pad_left, rect.min.y + pad_top),
                    Pos2::new(rect.max.x - pad_right, rect.max.y - pad_bottom),
                );

                let (x_min, x_max) = if is_bipolar { (-1.0, 1.0) } else { (0.0, 1.0) };
                let (y_min, y_max) = if is_bipolar {
                    (-1.0, 1.0)
                } else if self.params.invert {
                    (-1.0, 0.0)
                } else {
                    (0.0, 1.0)
                };

                let to_screen = |nx: f64, ny: f64| -> Pos2 {
                    let tx = ((nx - x_min) / (x_max - x_min)) as f32;
                    let ty = ((ny - y_min) / (y_max - y_min)) as f32;
                    let sx = plot_rect.min.x + tx * plot_rect.width();
                    let sy = plot_rect.max.y - ty * plot_rect.height();
                    Pos2::new(sx, sy)
                };

                // 1. Subtle 5% hairline gridlines and quiet 12px mono axis ticks
                let x_steps: &[f64] = if is_bipolar {
                    &[-1.0, -0.5, 0.0, 0.5, 1.0]
                } else {
                    &[0.0, 0.25, 0.5, 0.75, 1.0]
                };
                let y_steps: &[f64] = if is_bipolar {
                    &[-1.0, -0.5, 0.0, 0.5, 1.0]
                } else if self.params.invert {
                    &[-1.0, -0.75, -0.5, -0.25, 0.0]
                } else {
                    &[0.0, 0.25, 0.5, 0.75, 1.0]
                };

                let minor_stroke = Stroke::new(1.0, theme::COLOR_BORDER_SUBTLE);
                let major_stroke = Stroke::new(1.0, theme::COLOR_BORDER_HAIRLINE);

                if is_bipolar {
                    for &sub in &[-0.75, -0.25, 0.25, 0.75] {
                        let sx = to_screen(sub, 0.0).x;
                        let sy = to_screen(0.0, sub).y;
                        painter.line_segment(
                            [
                                Pos2::new(sx, plot_rect.min.y),
                                Pos2::new(sx, plot_rect.max.y),
                            ],
                            minor_stroke,
                        );
                        painter.line_segment(
                            [
                                Pos2::new(plot_rect.min.x, sy),
                                Pos2::new(plot_rect.max.x, sy),
                            ],
                            minor_stroke,
                        );
                    }
                }

                for &gx in x_steps {
                    let px = to_screen(gx, y_min);
                    let stroke = if gx == 0.0 && is_bipolar {
                        major_stroke
                    } else {
                        minor_stroke
                    };
                    painter.line_segment(
                        [
                            Pos2::new(px.x, plot_rect.min.y),
                            Pos2::new(px.x, plot_rect.max.y),
                        ],
                        stroke,
                    );
                    let lbl = format_tick_pct(gx);
                    let (x_pos, x_align) = if (gx - x_min).abs() < 1e-6 {
                        (
                            Pos2::new(px.x + 2.0, plot_rect.max.y + 14.0),
                            egui::Align2::LEFT_CENTER,
                        )
                    } else {
                        (
                            Pos2::new(px.x, plot_rect.max.y + 14.0),
                            egui::Align2::CENTER_CENTER,
                        )
                    };
                    painter.text(
                        x_pos,
                        x_align,
                        &lbl,
                        FontId::monospace(theme::FONT_META),
                        theme::COLOR_TEXT_MUTED,
                    );
                }

                for &gy in y_steps {
                    let py = to_screen(x_min, gy);
                    let stroke = if gy == 0.0 && is_bipolar {
                        major_stroke
                    } else {
                        minor_stroke
                    };
                    painter.line_segment(
                        [
                            Pos2::new(plot_rect.min.x, py.y),
                            Pos2::new(plot_rect.max.x, py.y),
                        ],
                        stroke,
                    );
                    let lbl = format_tick_pct(gy);
                    painter.text(
                        Pos2::new(plot_rect.min.x - 8.0, py.y),
                        egui::Align2::RIGHT_CENTER,
                        &lbl,
                        FontId::monospace(theme::FONT_META),
                        theme::COLOR_TEXT_MUTED,
                    );
                }

                // 2. Outer saturation region (only when sat_norm < 0.999)
                let sat_norm = ((self.params.xsat as f64) / 1000.0).clamp(0.1, 1.0);
                if sat_norm < 0.999 {
                    let sat_stroke = Stroke::new(1.0, theme::COLOR_BORDER_HAIRLINE);
                    if is_bipolar {
                        let left_sat_x = to_screen(-sat_norm, y_min).x;
                        let left_rect = Rect::from_min_max(
                            plot_rect.min,
                            Pos2::new(left_sat_x, plot_rect.max.y),
                        );
                        painter.rect_filled(left_rect, 0.0, SATURATION_FILL);
                        painter.line_segment(
                            [
                                Pos2::new(left_sat_x, plot_rect.min.y),
                                Pos2::new(left_sat_x, plot_rect.max.y),
                            ],
                            sat_stroke,
                        );
                    }
                    let right_sat_x = to_screen(sat_norm, y_min).x;
                    let right_rect =
                        Rect::from_min_max(Pos2::new(right_sat_x, plot_rect.min.y), plot_rect.max);
                    painter.rect_filled(right_rect, 0.0, SATURATION_FILL);
                    painter.line_segment(
                        [
                            Pos2::new(right_sat_x, plot_rect.min.y),
                            Pos2::new(right_sat_x, plot_rect.max.y),
                        ],
                        sat_stroke,
                    );
                }

                // 3. Deadband region (subtle fill + 1px hairline border)
                let dz_norm = ((self.params.deadband as f64) / 1000.0).clamp(0.0, 0.5);
                if dz_norm > 0.002 {
                    let dz_left_val = if is_bipolar { -dz_norm } else { 0.0 };
                    let dz_left = to_screen(dz_left_val, y_min).x;
                    let dz_right = to_screen(dz_norm, y_min).x;
                    let dz_rect = Rect::from_min_max(
                        Pos2::new(dz_left, plot_rect.min.y),
                        Pos2::new(dz_right, plot_rect.max.y),
                    );
                    painter.rect_filled(dz_rect, 0.0, DEADBAND_FILL);

                    let dz_border = Stroke::new(1.0, DEADBAND_STROKE);
                    if is_bipolar {
                        painter.line_segment(
                            [
                                Pos2::new(dz_left, plot_rect.min.y),
                                Pos2::new(dz_left, plot_rect.max.y),
                            ],
                            dz_border,
                        );
                    }
                    painter.line_segment(
                        [
                            Pos2::new(dz_right, plot_rect.min.y),
                            Pos2::new(dz_right, plot_rect.max.y),
                        ],
                        dz_border,
                    );
                }

                // 4. Crisp 1:1 dashed reference line in COLOR_TEXT_MUTED
                let (ref_start, ref_end) = if is_bipolar {
                    (to_screen(-1.0, -1.0), to_screen(1.0, 1.0))
                } else if self.params.invert {
                    (to_screen(0.0, 0.0), to_screen(1.0, -1.0))
                } else {
                    (to_screen(0.0, 0.0), to_screen(1.0, 1.0))
                };
                draw_dashed_line(
                    &painter,
                    ref_start,
                    ref_end,
                    Stroke::new(1.0, theme::COLOR_TEXT_MUTED),
                    6.0,
                    5.0,
                );

                // 5. Single clean 2.2px curve in active mode-LED accent
                let plot_pts = self.params.generate_plot_points(is_bipolar, 140);
                let polyline: Vec<Pos2> = plot_pts
                    .into_iter()
                    .map(|[nx, ny]| to_screen(nx, ny))
                    .collect();
                painter.add(egui::Shape::line(
                    polyline,
                    Stroke::new(2.2, theme::accent(ui).solid),
                ));

                // 6. Live operating point: 1px crosshair guides + single 4px positive dot
                let clamped_in = live_in.clamp(x_min, x_max);
                let live_pos = to_screen(clamped_in, live_out.clamp(y_min, y_max));
                let guide_stroke = Stroke::new(1.0, CROSSHAIR_GUIDE);
                draw_dashed_line(
                    &painter,
                    Pos2::new(live_pos.x, plot_rect.min.y),
                    Pos2::new(live_pos.x, plot_rect.max.y),
                    guide_stroke,
                    4.0,
                    4.0,
                );
                draw_dashed_line(
                    &painter,
                    Pos2::new(plot_rect.min.x, live_pos.y),
                    Pos2::new(plot_rect.max.x, live_pos.y),
                    guide_stroke,
                    4.0,
                    4.0,
                );
                painter.circle_filled(live_pos, 4.0, theme::COLOR_POSITIVE);

                painter.rect_stroke(
                    plot_rect,
                    0.0,
                    Stroke::new(1.0, theme::COLOR_BORDER_HAIRLINE),
                    StrokeKind::Inside,
                );
            });
        });
    }

    fn render_single_telemetry_cell(
        ui: &mut Ui,
        col_w: f32,
        title: &str,
        main_val: &str,
        sub_val: &str,
    ) {
        let inner_w = col_w.max(40.0);
        ui.vertical(|ui| {
            ui.set_max_width(inner_w);
            ui.set_width(inner_w);
            ui.add(
                egui::Label::new(
                    RichText::new(title)
                        .color(theme::COLOR_TEXT_MUTED)
                        .size(theme::FONT_META),
                )
                .truncate(),
            );
            ui.add_space(theme::SPACE_XS);
            let figure_size = if inner_w >= 115.0 {
                theme::FONT_FIGURE
            } else {
                20.0
            };
            ui.add(
                egui::Label::new(
                    RichText::new(main_val)
                        .color(theme::COLOR_TEXT_PRIMARY)
                        .size(figure_size)
                        .monospace(),
                )
                .truncate(),
            );
            ui.add_space(theme::SPACE_XS);
            ui.add(
                egui::Label::new(
                    RichText::new(sub_val)
                        .color(theme::COLOR_TEXT_SECONDARY)
                        .size(theme::FONT_META)
                        .monospace(),
                )
                .truncate(),
            );
        });
    }

    /// Unified 4-cell hardware telemetry readout strip with 1px hairline column dividers.
    fn render_telemetry_cards(&self, ui: &mut Ui, live_state: &LiveAxesState) {
        let (live_in, raw_adc) = self.current_live_input(live_state);
        let live_out = self.params.evaluate(live_in);
        let comp_rate = self.params.compression_rate(live_in);

        let avail_w = ui.available_width();
        let use_four_cols = avail_w >= 560.0;
        let is_wide_card = avail_w >= 680.0;

        let title_0 = if is_wide_card {
            x56_core::t!("curves-stat-raw")
        } else {
            x56_core::t!("curves-stat-raw-short")
        };
        let title_1 = if is_wide_card {
            x56_core::t!("curves-stat-deflection")
        } else {
            x56_core::t!("curves-stat-deflection-short")
        };
        let title_2 = if is_wide_card {
            x56_core::t!("curves-stat-output")
        } else {
            x56_core::t!("curves-stat-output-short")
        };
        let title_3 = if is_wide_card {
            x56_core::t!("curves-stat-gain")
        } else {
            x56_core::t!("curves-stat-gain-short")
        };

        let live_in_disp = if live_in.abs() < 0.0005 { 0.0 } else { live_in };
        let live_out_disp = if live_out.abs() < 0.0005 {
            0.0
        } else {
            live_out
        };
        let in_pct_val = live_in_disp * 100.0;
        let out_pct_val = live_out_disp * 100.0;
        let in_pct = format!(
            "{:+5.1}",
            if in_pct_val.abs() < 0.05 {
                0.0
            } else {
                in_pct_val
            }
        );
        let out_pct = format!(
            "{:+5.1}",
            if out_pct_val.abs() < 0.05 {
                0.0
            } else {
                out_pct_val
            }
        );

        let cells: [(String, String, String); 4] = [
            (
                title_0,
                format!("0x{:04X}", raw_adc),
                format!("{raw_adc} LSB"),
            ),
            (
                title_1,
                format!("{:+.3}", live_in_disp),
                x56_core::t!("curves-stat-input-pct", "val" => &in_pct),
            ),
            (
                title_2,
                format!("{:+.3}", live_out_disp),
                x56_core::t!("curves-stat-output-pct", "val" => &out_pct),
            ),
            (
                title_3,
                format!("{:.2}x", comp_rate),
                x56_core::t!("curves-stat-gain-sub"),
            ),
        ];

        theme::inset_well_frame().show(ui, |ui| {
            let strip_w = ui.available_width().max(120.0);
            ui.set_width(strip_w);

            if use_four_cols {
                let mut rects = Vec::with_capacity(4);
                ui.columns(4, |cols| {
                    for (idx, (title, main_val, sub_val)) in cells.iter().enumerate() {
                        let c_w = cols[idx].available_width();
                        Self::render_single_telemetry_cell(
                            &mut cols[idx],
                            c_w,
                            title,
                            main_val,
                            sub_val,
                        );
                        rects.push(cols[idx].min_rect());
                    }
                });
                let y_range = ui.min_rect().y_range();
                for pair in rects.windows(2) {
                    let mid_x = (pair[0].max.x + pair[1].min.x) * 0.5;
                    ui.painter().vline(
                        mid_x,
                        y_range,
                        Stroke::new(1.0, theme::COLOR_BORDER_SUBTLE),
                    );
                }
            } else {
                ui.columns(2, |cols| {
                    let w0 = cols[0].available_width();
                    Self::render_single_telemetry_cell(
                        &mut cols[0],
                        w0,
                        &cells[0].0,
                        &cells[0].1,
                        &cells[0].2,
                    );
                    let w1 = cols[1].available_width();
                    Self::render_single_telemetry_cell(
                        &mut cols[1],
                        w1,
                        &cells[1].0,
                        &cells[1].1,
                        &cells[1].2,
                    );
                });
                ui.add_space(theme::SPACE_XS);
                ui.separator();
                ui.add_space(theme::SPACE_XS);
                ui.columns(2, |cols| {
                    let w0 = cols[0].available_width();
                    Self::render_single_telemetry_cell(
                        &mut cols[0],
                        w0,
                        &cells[2].0,
                        &cells[2].1,
                        &cells[2].2,
                    );
                    let w1 = cols[1].available_width();
                    Self::render_single_telemetry_cell(
                        &mut cols[1],
                        w1,
                        &cells[3].0,
                        &cells[3].1,
                        &cells[3].2,
                    );
                });
            }
        });
    }

    /// Hardware curve profile selector: 3 real EEPROM curve modes (`Linear`, `S-Curve`, `Expo`).
    fn render_curve_type_selector(&mut self, ui: &mut Ui) {
        theme::card_frame().show(ui, |ui| {
            let inner_w = ui.available_width().max(100.0);
            ui.set_max_width(inner_w);
            ui.set_width(inner_w);

            ui.horizontal(|ui| {
                theme::section_heading(ui, &x56_core::t!("curves-type-heading"));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(self.params.curve_type.polynomial_badge())
                            .color(theme::COLOR_TEXT_MUTED)
                            .size(theme::FONT_META),
                    );
                });
            });
            ui.add_space(theme::SPACE_SM);

            let hw_types = CurveType::HARDWARE;
            if inner_w >= 260.0 {
                let col_w = ((inner_w - theme::SPACE_SM * 2.0) / 3.0).floor().max(64.0);
                ui.columns(3, |cols| {
                    for (idx, ct) in hw_types.iter().enumerate() {
                        cols[idx].set_max_width(col_w);
                        let is_active = self.params.curve_type == *ct;
                        let lbl = ct.label();
                        cols[idx].vertical_centered_justified(|ui| {
                            ui.set_max_width(col_w);
                            if theme::segmented_button(ui, &lbl, is_active).clicked() {
                                self.params.set_curve_type(*ct);
                                self.eeprom_synced = false;
                            }
                        });
                    }
                });
            } else {
                for ct in hw_types {
                    let is_active = self.params.curve_type == ct;
                    let lbl = ct.label();
                    ui.vertical_centered_justified(|ui| {
                        ui.set_max_width(inner_w);
                        if theme::segmented_button(ui, &lbl, is_active).clicked() {
                            self.params.set_curve_type(ct);
                            self.eeprom_synced = false;
                        }
                    });
                    ui.add_space(theme::SPACE_XS);
                }
            }
        });
    }

    /// Axis parameters card: Gestalt spacing, tabular mono values, invert checkbox, and action buttons.
    fn render_axis_parameters_card(&mut self, ui: &mut Ui) {
        theme::card_frame().show(ui, |ui| {
            let inner_w = ui.available_width().max(100.0);
            ui.set_max_width(inner_w);
            ui.set_width(inner_w);
            ui.spacing_mut().slider_width = inner_w;

            theme::section_heading(ui, &x56_core::t!("curves-params-heading"));
            ui.add_space(theme::SPACE_MD);

            let compact = inner_w < 260.0;

            // 1. Center deadband (0.0..=25.0%)
            let mut db_pct = self.params.deadband_pct();
            let db_lbl = if compact {
                x56_core::t!("curves-deadband-short")
            } else {
                x56_core::t!("curves-deadband")
            };
            render_param_header(ui, inner_w, &db_lbl, &format!("{:.1}%", db_pct));
            ui.add_space(theme::SPACE_XS);
            if ui
                .add(
                    egui::Slider::new(&mut db_pct, 0.0..=25.0)
                        .step_by(0.1)
                        .show_value(false),
                )
                .changed()
            {
                self.params.set_deadband_pct(db_pct);
                self.eeprom_synced = false;
            }

            ui.add_space(theme::SPACE_MD);

            // 2. Curvature / expo (1.00..=3.00)
            let mut expo = self.params.expo_factor();
            render_param_header(
                ui,
                inner_w,
                &x56_core::t!("curves-curvature"),
                &format!("{:.2}", expo),
            );
            ui.add_space(theme::SPACE_XS);
            if ui
                .add(
                    egui::Slider::new(&mut expo, 1.00..=3.00)
                        .step_by(0.01)
                        .show_value(false),
                )
                .changed()
            {
                self.params.set_expo_factor(expo);
                self.eeprom_synced = false;
            }

            ui.add_space(theme::SPACE_MD);

            // 3. Outer saturation (70.0..=100.0%)
            let mut sat_pct = self.params.saturation_pct();
            render_param_header(
                ui,
                inner_w,
                &x56_core::t!("curves-saturation-outer"),
                &format!("{:.1}%", sat_pct),
            );
            ui.add_space(theme::SPACE_XS);
            if ui
                .add(
                    egui::Slider::new(&mut sat_pct, 70.0..=100.0)
                        .step_by(0.5)
                        .show_value(false),
                )
                .changed()
            {
                self.params.set_saturation_pct(sat_pct);
                self.eeprom_synced = false;
            }

            ui.add_space(theme::SPACE_MD);
            ui.separator();
            ui.add_space(theme::SPACE_SM);

            // Preview-only GUI controls kept distinct from hardware EEPROM actions
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(x56_core::t!("curves-preview-section"))
                        .color(theme::COLOR_TEXT_SECONDARY)
                        .size(theme::FONT_SMALL),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(x56_core::t!("curves-preview-note"))
                            .color(theme::COLOR_TEXT_MUTED)
                            .size(theme::FONT_META),
                    );
                });
            });
            ui.add_space(theme::SPACE_XS);

            let mut use_bezier = self.params.curve_type == CurveType::Bezier;
            if ui
                .checkbox(
                    &mut use_bezier,
                    RichText::new(x56_core::t!("curves-type-bezier"))
                        .color(theme::COLOR_TEXT_SECONDARY)
                        .size(theme::FONT_SMALL),
                )
                .changed()
            {
                self.params.set_curve_type(if use_bezier {
                    CurveType::Bezier
                } else {
                    CurveType::SCurve
                });
                self.eeprom_synced = false;
            }

            // Conditional Bezier control points
            if self.params.curve_type == CurveType::Bezier {
                ui.add_space(theme::SPACE_XS);
                ui.label(
                    RichText::new(x56_core::t!("curves-bezier-nodes"))
                        .color(theme::COLOR_TEXT_SECONDARY)
                        .size(theme::FONT_SMALL),
                );
                ui.add_space(theme::SPACE_XS);

                if inner_w >= 260.0 {
                    let sub_col_w = ((inner_w - theme::SPACE_SM) * 0.5).floor().max(60.0);
                    ui.columns(2, |cols| {
                        cols[0].set_max_width(sub_col_w);
                        cols[0].spacing_mut().slider_width = sub_col_w;
                        render_param_header(
                            &mut cols[0],
                            sub_col_w,
                            "P1",
                            &format!("{:.2}", self.params.bezier_p1[1]),
                        );
                        cols[0].add_space(theme::SPACE_XS);
                        if cols[0]
                            .add(
                                egui::Slider::new(&mut self.params.bezier_p1[1], 0.0..=1.0)
                                    .step_by(0.01)
                                    .show_value(false),
                            )
                            .changed()
                        {
                            self.eeprom_synced = false;
                        }

                        cols[1].set_max_width(sub_col_w);
                        cols[1].spacing_mut().slider_width = sub_col_w;
                        render_param_header(
                            &mut cols[1],
                            sub_col_w,
                            "P2",
                            &format!("{:.2}", self.params.bezier_p2[1]),
                        );
                        cols[1].add_space(theme::SPACE_XS);
                        if cols[1]
                            .add(
                                egui::Slider::new(&mut self.params.bezier_p2[1], 0.0..=1.0)
                                    .step_by(0.01)
                                    .show_value(false),
                            )
                            .changed()
                        {
                            self.eeprom_synced = false;
                        }
                    });
                } else {
                    render_param_header(
                        ui,
                        inner_w,
                        "P1",
                        &format!("{:.2}", self.params.bezier_p1[1]),
                    );
                    ui.add_space(theme::SPACE_XS);
                    if ui
                        .add(
                            egui::Slider::new(&mut self.params.bezier_p1[1], 0.0..=1.0)
                                .step_by(0.01)
                                .show_value(false),
                        )
                        .changed()
                    {
                        self.eeprom_synced = false;
                    }
                    ui.add_space(theme::SPACE_SM);
                    render_param_header(
                        ui,
                        inner_w,
                        "P2",
                        &format!("{:.2}", self.params.bezier_p2[1]),
                    );
                    ui.add_space(theme::SPACE_XS);
                    if ui
                        .add(
                            egui::Slider::new(&mut self.params.bezier_p2[1], 0.0..=1.0)
                                .step_by(0.01)
                                .show_value(false),
                        )
                        .changed()
                    {
                        self.eeprom_synced = false;
                    }
                }
            }

            if ui
                .checkbox(
                    &mut self.params.invert,
                    RichText::new(x56_core::t!("curves-invert-preview"))
                        .color(theme::COLOR_TEXT_SECONDARY)
                        .size(theme::FONT_SMALL),
                )
                .changed()
            {
                self.eeprom_synced = false;
            }

            ui.add_space(theme::SPACE_SM);
            ui.separator();
            ui.add_space(theme::SPACE_SM);

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(theme::SPACE_SM, theme::SPACE_SM);

                if theme::secondary_button(ui, &x56_core::t!("curves-reset-btn")).clicked() {
                    self.reset_current_axis();
                }

                if theme::secondary_button(ui, &x56_core::t!("curves-read-btn")).clicked() {
                    self.read_from_hardware();
                }
            });
        });
    }

    /// Physical springs selector: compact 4-column segmented selector + active spring readout.
    fn render_physical_springs_card(&mut self, ui: &mut Ui) {
        theme::card_frame().show(ui, |ui| {
            let inner_w = ui.available_width().max(100.0);
            ui.set_max_width(inner_w);
            ui.set_width(inner_w);

            ui.horizontal(|ui| {
                theme::section_heading(ui, &x56_core::t!("curves-springs-heading"));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(self.installed_spring.localized_desc())
                            .color(theme::COLOR_TEXT_SECONDARY)
                            .size(theme::FONT_META),
                    );
                });
            });
            ui.add_space(theme::SPACE_SM);

            let springs = [
                PhysicalSpring::Red52mm,
                PhysicalSpring::Green47mm,
                PhysicalSpring::Yellow42mm,
                PhysicalSpring::Blue36mm,
            ];

            let cols_count = if inner_w >= 260.0 { 4 } else { 2 };
            let col_w = ((inner_w - theme::SPACE_XS * ((cols_count - 1) as f32))
                / cols_count as f32)
                .floor()
                .max(60.0);

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(theme::SPACE_XS, theme::SPACE_XS);
                let act = theme::accent(ui);
                for spring in springs {
                    let is_installed = self.installed_spring == spring;
                    let (rect, response) =
                        ui.allocate_exact_size(Vec2::new(col_w, 30.0), Sense::click());
                    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);

                    if ui.is_rect_visible(rect) {
                        let painter = ui.painter();
                        let (bg_col, border_col) = if is_installed {
                            (act.soft, act.border)
                        } else if response.hovered() {
                            (theme::COLOR_SURFACE_HIGH, theme::COLOR_BORDER_STRONG)
                        } else {
                            (theme::COLOR_SURFACE_CONTAINER, theme::COLOR_BORDER_HAIRLINE)
                        };

                        painter.rect_filled(
                            rect,
                            CornerRadius::same(theme::RADIUS_CONTROL),
                            bg_col,
                        );
                        painter.rect_stroke(
                            rect,
                            CornerRadius::same(theme::RADIUS_CONTROL),
                            Stroke::new(1.0, border_col),
                            StrokeKind::Inside,
                        );

                        let dot_center =
                            Pos2::new(rect.min.x + theme::SPACE_SM + 4.0, rect.center().y);
                        painter.circle_filled(dot_center, 4.0, spring.color());

                        let label_col = if is_installed {
                            theme::COLOR_TEXT_PRIMARY
                        } else {
                            theme::COLOR_TEXT_SECONDARY
                        };
                        let name_galley = painter.layout_no_wrap(
                            spring.localized_label(),
                            FontId::proportional(theme::FONT_SMALL),
                            label_col,
                        );
                        painter.galley(
                            Pos2::new(
                                dot_center.x + 8.0,
                                rect.center().y - name_galley.size().y * 0.5,
                            ),
                            name_galley,
                            label_col,
                        );
                    }

                    if response.clicked() {
                        self.installed_spring = spring;
                    }
                }
            });
        });
    }
}

fn format_tick_pct(norm: f64) -> String {
    let pct = (norm * 100.0).round() as i32;
    if pct == 0 {
        "0%".to_owned()
    } else {
        format!("{pct:+}%")
    }
}

fn render_param_header(ui: &mut Ui, row_w: f32, label: &str, value: &str) {
    ui.horizontal(|ui| {
        ui.set_max_width(row_w);
        ui.set_width(row_w);
        ui.label(
            RichText::new(label)
                .color(theme::COLOR_TEXT_SECONDARY)
                .size(theme::FONT_SMALL),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(
                RichText::new(value)
                    .color(theme::COLOR_TEXT_PRIMARY)
                    .size(theme::FONT_SMALL)
                    .monospace(),
            );
        });
    });
}

/// Draws a dashed line segment between `p0` and `p1`.
fn draw_dashed_line(
    painter: &egui::Painter,
    p0: Pos2,
    p1: Pos2,
    stroke: Stroke,
    dash_len: f32,
    gap_len: f32,
) {
    let delta = p1 - p0;
    let total_len = delta.length();
    if total_len < 1e-3 {
        return;
    }
    let dir = delta / total_len;
    let mut dist = 0.0;
    while dist < total_len {
        let end = (dist + dash_len).min(total_len);
        painter.line_segment([p0 + dir * dist, p0 + dir * end], stroke);
        dist += dash_len + gap_len;
    }
}
