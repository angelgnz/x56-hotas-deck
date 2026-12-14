//! Modelo de datos del reporte y resolución de un [`FullProfile`] a ese modelo.

use std::collections::BTreeMap;

use x56_core::{all_button_descriptors, ButtonDescriptor, FullProfile, GameId, ModeSlot};

use crate::schematic;
use crate::util;
use crate::{ButtonLabelStyle, ReportError, ReportLanguage, ReportOptions};

/// Tipo de una asignación.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssignmentKind {
    /// Teclas de teclado (`keys`).
    Key,
    /// Secuencia de macro paso a paso (`steps`).
    Macro,
    /// Binding nativo del simulador (Interfaz 0).
    Joy,
    /// Sin asignación.
    Empty,
}

impl AssignmentKind {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Key => "KEY",
            Self::Macro => "MACRO",
            Self::Joy => "JOY",
            Self::Empty => "EMPTY",
        }
    }
}

/// Asignación nativa global (se muestra una sola vez, no por modo).
#[derive(Debug, Clone)]
pub struct NativeAssignment {
    pub button_id: String,
    pub label: String,
    pub node: Option<String>,
    pub actions: Vec<String>,
}

/// Asignación no nativa dentro de un modo.
#[derive(Debug, Clone)]
pub struct ModeAssignment {
    pub button_id: String,
    pub label: String,
    pub node: Option<String>,
    pub name: String,
    pub output: String,
    pub kind: AssignmentKind,
}

/// Metadatos y asignaciones de un modo (M1/M2/S1).
#[derive(Debug, Clone)]
pub struct ModeInfo {
    pub slot: ModeSlot,
    pub name: String,
    pub rgb: Option<String>,
    pub assignments: Vec<ModeAssignment>,
}

/// Reporte de asignaciones resuelto, listo para renderizar.
#[derive(Debug, Clone)]
pub struct AssignmentReport {
    pub profile_name: String,
    pub game: GameId,
    pub game_display: String,
    pub date: String,
    pub version: String,
    pub language: ReportLanguage,
    pub button_labels: ButtonLabelStyle,
    pub native: Vec<NativeAssignment>,
    pub modes: Vec<ModeInfo>,
    pub notes: Vec<String>,
}

/// Resuelve un [`FullProfile`] a un [`AssignmentReport`] tipado.
pub fn build_report(
    profile: &FullProfile,
    opts: &ReportOptions,
) -> Result<AssignmentReport, ReportError> {
    let programming = profile
        .programming
        .as_ref()
        .ok_or(ReportError::NoProgramming)?;

    let slug = opts.game.slug();

    // Guarda contra reportes vacíos (posible simulador equivocado).
    if programming.total_configured_count() == 0 {
        return Err(ReportError::NoAssignmentsForGame(slug.to_string()));
    }

    let descriptors: BTreeMap<String, ButtonDescriptor> = all_button_descriptors()
        .into_iter()
        .map(|d| (d.id.clone(), d))
        .collect();

    let core_lang = opts.language.to_core_language();
    let label_for = |id: &str| {
        let fallback = descriptors.get(id).map(|d| d.label).unwrap_or(id);
        x56_core::localized_button_label(id, core_lang, fallback)
    };
    // --- Asignaciones nativas globales (una sola vez) ---
    let mut native: Vec<NativeAssignment> = Vec::new();
    for button_id in programming.configured_native_buttons_for_game(slug) {
        let actions = programming
            .native_binding_actions_for_game(&button_id, slug)
            .map(|a| {
                if a.is_empty() {
                    collect_actions_across_modes(programming, &button_id, slug)
                } else {
                    a
                }
            })
            .unwrap_or_else(|_| collect_actions_across_modes(programming, &button_id, slug));
        native.push(NativeAssignment {
            label: label_for(&button_id),
            node: schematic::node_label_for(&button_id),
            actions,
            button_id,
        });
    }

    // --- Asignaciones por modo ---
    let modes: Vec<ModeSlot> = match opts.mode {
        Some(m) => vec![m],
        None => ModeSlot::ALL.to_vec(),
    };

    let mut mode_infos = Vec::with_capacity(modes.len());
    for mode in modes {
        let bindings = programming.bindings_for(mode);
        let mut assignments = Vec::new();
        for desc in all_button_descriptors() {
            if programming.is_native_button(&desc.id) {
                continue; // los nativos se muestran una sola vez arriba
            }
            let Some(cell) = bindings.cells.get(&desc.id) else {
                continue;
            };
            if !cell.is_configured() {
                continue;
            }
            let actions = cell.actions_for_game(slug);
            let (kind, output) = if cell.is_sequence() {
                (AssignmentKind::Macro, cell.keys_display())
            } else if !cell.keys.is_empty() {
                (AssignmentKind::Key, cell.keys.join(" + "))
            } else if !actions.is_empty() {
                (AssignmentKind::Joy, actions.join(", "))
            } else {
                (AssignmentKind::Empty, String::new())
            };
            let friendly_label = label_for(&desc.id);
            assignments.push(ModeAssignment {
                button_id: desc.id.clone(),
                label: friendly_label.clone(),
                node: schematic::node_label_for(&desc.id),
                name: if cell.name.trim().is_empty() {
                    friendly_label
                } else {
                    cell.name.clone()
                },
                output,
                kind,
            });
        }
        let fallback = mode_fallback_name(mode, opts.language);
        mode_infos.push(ModeInfo {
            slot: mode,
            name: bindings.name.clone().unwrap_or(fallback),
            rgb: bindings.rgb.clone(),
            assignments,
        });
    }

    let notes = vec![
        note_native_global(opts.language),
        note_macro(opts.language),
        note_active_only(opts.language),
    ];

    Ok(AssignmentReport {
        profile_name: profile.name.clone(),
        game: opts.game,
        game_display: opts.game.display_name().to_string(),
        date: util::today_iso(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        language: opts.language,
        button_labels: opts.button_labels,
        native,
        modes: mode_infos,
        notes,
    })
}

fn collect_actions_across_modes(
    programming: &x56_core::ProgrammingProfile,
    button_id: &str,
    slug: &str,
) -> Vec<String> {
    for mode in ModeSlot::ALL {
        if let Some(cell) = programming.get_cell(mode, button_id) {
            let actions = cell.actions_for_game(slug);
            if !actions.is_empty() {
                return actions;
            }
        }
    }
    Vec::new()
}

fn mode_fallback_name(mode: ModeSlot, lang: ReportLanguage) -> String {
    match (mode, lang) {
        (ModeSlot::M1, ReportLanguage::Es) => "Modo 1".to_string(),
        (ModeSlot::M2, ReportLanguage::Es) => "Modo 2".to_string(),
        (ModeSlot::S1, ReportLanguage::Es) => "Modo S1".to_string(),
        (ModeSlot::M1, ReportLanguage::En) => "Mode 1".to_string(),
        (ModeSlot::M2, ReportLanguage::En) => "Mode 2".to_string(),
        (ModeSlot::S1, ReportLanguage::En) => "Mode S1".to_string(),
    }
}

fn note_native_global(lang: ReportLanguage) -> String {
    match lang {
        ReportLanguage::Es => {
            "Los botones nativos se declaran una sola vez y aplican por igual a M1, M2 y S1."
                .to_string()
        }
        ReportLanguage::En => {
            "Native buttons are declared once and apply equally to M1, M2 and S1.".to_string()
        }
    }
}

fn note_macro(lang: ReportLanguage) -> String {
    match lang {
        ReportLanguage::Es => {
            "Las macros dependen del teclado virtual (uinput); requieren que el router esté activo."
                .to_string()
        }
        ReportLanguage::En => {
            "Macros depend on the virtual keyboard (uinput); the router must be active.".to_string()
        }
    }
}

fn note_active_only(lang: ReportLanguage) -> String {
    match lang {
        ReportLanguage::Es => "Se muestra únicamente el simulador activo del perfil.".to_string(),
        ReportLanguage::En => "Only the active simulator of the profile is shown.".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use x56_core::{BindingMode, CommandCell, ProgrammingProfile};

    /// Construye un perfil de prueba con un botón nativo y varios por modo.
    fn sample_profile() -> FullProfile {
        let mut profile = FullProfile::new("Perfil de prueba");
        profile.target_game = Some("elite_dangerous".to_string());

        let mut prog = ProgrammingProfile::default();

        // Botón nativo global: tren de aterrizaje.
        prog.set_binding_mode("thr_sw_3", BindingMode::Joystick);
        let mut native_cell = CommandCell {
            button_id: "thr_sw_3".to_string(),
            name: "Tren de aterrizaje".to_string(),
            ..Default::default()
        };
        native_cell.set_actions_for_game("elite_dangerous", vec!["LandingGearToggle".to_string()]);
        for mode in ModeSlot::ALL {
            prog.set_cell(mode, native_cell.clone());
        }

        // Celda de teclado en M1.
        prog.set_cell(
            ModeSlot::M1,
            CommandCell {
                button_id: "stick_trigger".to_string(),
                name: "Disparo".to_string(),
                keys: vec!["L".to_string()],
                ..Default::default()
            },
        );

        // Celda macro en M2.
        prog.set_cell(
            ModeSlot::M2,
            CommandCell {
                button_id: "thr_rty_g_push".to_string(),
                name: "Solicitar aterrizaje".to_string(),
                steps: vec![
                    x56_core::MacroStep {
                        keys: vec!["1".to_string()],
                        delay_ms: 0,
                    },
                    x56_core::MacroStep {
                        keys: vec!["E".to_string()],
                        delay_ms: 120,
                    },
                ],
                ..Default::default()
            },
        );

        profile.programming = Some(prog);
        profile
    }

    #[test]
    fn native_reported_once_not_per_mode() {
        let profile = sample_profile();
        let report = build_report(&profile, &ReportOptions::default()).unwrap();

        assert_eq!(report.native.len(), 1);
        assert_eq!(report.native[0].button_id, "thr_sw_3");
        assert_eq!(report.native[0].actions, vec!["LandingGearToggle"]);

        // El nativo no debe aparecer en las tablas por modo.
        for mode in &report.modes {
            assert!(
                mode.assignments.iter().all(|a| a.button_id != "thr_sw_3"),
                "el nativo aparece en el modo {:?}",
                mode.slot
            );
        }
    }

    #[test]
    fn keyboard_and_macro_classified_per_mode() {
        let profile = sample_profile();
        let report = build_report(&profile, &ReportOptions::default()).unwrap();

        let m1 = report
            .modes
            .iter()
            .find(|m| m.slot == ModeSlot::M1)
            .unwrap();
        let key = m1
            .assignments
            .iter()
            .find(|a| a.button_id == "stick_trigger")
            .unwrap();
        assert_eq!(key.kind, AssignmentKind::Key);
        assert_eq!(key.output, "L");

        let m2 = report
            .modes
            .iter()
            .find(|m| m.slot == ModeSlot::M2)
            .unwrap();
        let mac = m2
            .assignments
            .iter()
            .find(|a| a.button_id == "thr_rty_g_push")
            .unwrap();
        assert_eq!(mac.kind, AssignmentKind::Macro);
        assert!(mac.output.contains("1 → E"));
    }

    #[test]
    fn single_mode_filter() {
        let profile = sample_profile();
        let opts = ReportOptions {
            mode: Some(ModeSlot::M1),
            ..Default::default()
        };
        let report = build_report(&profile, &opts).unwrap();
        assert_eq!(report.modes.len(), 1);
        assert_eq!(report.modes[0].slot, ModeSlot::M1);
    }

    #[test]
    fn missing_programming_errors() {
        let profile = FullProfile::new("Sin programación");
        let err = build_report(&profile, &ReportOptions::default()).unwrap_err();
        assert!(matches!(err, ReportError::NoProgramming));
    }
}
