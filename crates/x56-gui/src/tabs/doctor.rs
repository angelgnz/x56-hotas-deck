//! System diagnostics and permissions integrity tab (`x56 doctor`).

use eframe::egui::{self, RichText, Ui};
use x56_core::{CheckStatus, Doctor, DoctorReport};

use crate::theme;

pub struct DoctorTab {
    pub report: DoctorReport,
}

impl Default for DoctorTab {
    fn default() -> Self {
        Self {
            report: Doctor::run(),
        }
    }
}

impl DoctorTab {
    pub fn refresh(&mut self) {
        self.report = Doctor::run();
    }

    pub fn ui(&mut self, ui: &mut Ui) {
        ui.set_min_width(ui.available_width());

        ui.horizontal(|ui| {
            theme::section_heading(ui, &x56_core::t!("doc-title"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::secondary_button(ui, &x56_core::t!("doc-refresh")).clicked() {
                    self.refresh();
                }
            });
        });

        ui.add_space(theme::SPACE_XS);
        ui.label(
            RichText::new(x56_core::t!("doc-subtitle"))
                .color(theme::COLOR_TEXT_SECONDARY)
                .size(theme::FONT_SMALL),
        );

        ui.add_space(theme::SPACE_MD);

        let (status_color, status_text) = if self.report.fail_count > 0 {
            (theme::COLOR_NEGATIVE, x56_core::t!("doc-status-fail"))
        } else if self.report.warn_count > 0 {
            (theme::COLOR_WARNING, x56_core::t!("doc-status-warn"))
        } else {
            (theme::COLOR_POSITIVE, x56_core::t!("doc-status-ok"))
        };

        let ok_str = self.report.ok_count.to_string();
        let warn_str = self.report.warn_count.to_string();
        let fail_str = self.report.fail_count.to_string();
        let warn_label = if self.report.warn_count == 1 {
            x56_core::t!("doc-unit-warn-one")
        } else {
            x56_core::t!("doc-unit-warn-many")
        };
        let fail_label = if self.report.fail_count == 1 {
            x56_core::t!("doc-unit-fail-one")
        } else {
            x56_core::t!("doc-unit-fail-many")
        };
        let summary_text = x56_core::t!(
            "doc-summary",
            "ok" => &ok_str,
            "warn" => &warn_str,
            "warn_label" => &warn_label,
            "fail" => &fail_str,
            "fail_label" => &fail_label
        );

        ui.horizontal_wrapped(|ui| {
            let tag = if self.report.fail_count > 0 {
                x56_core::t!("doc-fail")
            } else if self.report.warn_count > 0 {
                x56_core::t!("doc-warn")
            } else {
                x56_core::t!("doc-pass")
            };
            render_status_badge(ui, &tag, status_color);
            ui.label(
                RichText::new(status_text)
                    .color(status_color)
                    .size(theme::FONT_SMALL),
            );
            ui.label(
                RichText::new(summary_text)
                    .color(theme::COLOR_TEXT_MUTED)
                    .size(theme::FONT_META)
                    .monospace(),
            );
        });

        ui.add_space(theme::SPACE_MD);

        theme::inset_well_frame().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            egui::ScrollArea::vertical()
                .id_salt("doctor_checks_scroll")
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());

                    for (idx, check) in self.report.checks.iter().enumerate() {
                        if idx > 0 {
                            ui.add_space(theme::SPACE_XS);
                            ui.separator();
                            ui.add_space(theme::SPACE_XS);
                        }

                        let (tag_col, tag) = match check.status {
                            CheckStatus::Ok => (theme::COLOR_POSITIVE, x56_core::t!("doc-pass")),
                            CheckStatus::Warn => (theme::COLOR_WARNING, x56_core::t!("doc-warn")),
                            CheckStatus::Fail => (theme::COLOR_NEGATIVE, x56_core::t!("doc-fail")),
                        };

                        ui.horizontal_wrapped(|ui| {
                            render_status_badge(ui, &tag, tag_col);
                            ui.label(
                                RichText::new(format!("{} · {}", check.category, check.title))
                                    .color(theme::COLOR_TEXT_PRIMARY)
                                    .size(theme::FONT_BODY),
                            );
                        });

                        ui.add_space(theme::SPACE_XS);
                        ui.indent(("doc_msg", &check.category, &check.title), |ui| {
                            ui.label(
                                RichText::new(&check.message)
                                    .color(theme::COLOR_TEXT_SECONDARY)
                                    .size(theme::FONT_SMALL),
                            );

                            if let Some(ref remedy) = check.remedy {
                                ui.add_space(theme::SPACE_XS);
                                if check.status == CheckStatus::Ok {
                                    ui.label(
                                        RichText::new(x56_core::t!("doc-note", "remedy" => remedy))
                                            .color(theme::COLOR_TEXT_MUTED)
                                            .size(theme::FONT_META),
                                    );
                                } else {
                                    ui.label(
                                        RichText::new(
                                            x56_core::t!("doc-remedy", "remedy" => remedy),
                                        )
                                        .color(theme::COLOR_WARNING)
                                        .size(theme::FONT_SMALL),
                                    );
                                }
                            }
                        });
                    }
                });
        });
    }
}

fn render_status_badge(ui: &mut Ui, label: &str, color: egui::Color32) {
    let fill = egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 28);
    let stroke = egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 110);
    egui::Frame::new()
        .fill(fill)
        .stroke(egui::Stroke::new(1.0, stroke))
        .corner_radius(egui::CornerRadius::same(theme::RADIUS_KEYCAP))
        .inner_margin(egui::Margin::symmetric(6, 1))
        .show(ui, |ui| {
            ui.label(
                RichText::new(label)
                    .color(color)
                    .size(theme::FONT_META)
                    .monospace(),
            );
        });
}
