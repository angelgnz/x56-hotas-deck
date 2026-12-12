//! Etiquetas localizadas (español / inglés) del reporte.
//!
//! Se mantienen en este módulo, fuera de los `locales` Fluent de `x56-core`, para que el
//! crate `x56-report` no dependa de recursos de la GUI.

use crate::ReportLanguage;

/// Conjunto de cadenas de texto del reporte.
pub struct L10n {
    pub lang: ReportLanguage,
}

impl L10n {
    pub fn new(lang: ReportLanguage) -> Self {
        Self { lang }
    }

    /// Devuelve el texto en el idioma activo.
    pub fn tr(&self, es: &'static str, en: &'static str) -> &'static str {
        match self.lang {
            ReportLanguage::Es => es,
            ReportLanguage::En => en,
        }
    }

    pub fn title(&self) -> &'static str {
        self.tr(
            "Reporte de asignaciones del HOTAS",
            "HOTAS assignment report",
        )
    }

    pub fn profile_label(&self) -> &'static str {
        self.tr("Perfil", "Profile")
    }

    pub fn game_label(&self) -> &'static str {
        self.tr("Simulador", "Simulator")
    }

    pub fn date_label(&self) -> &'static str {
        self.tr("Fecha", "Date")
    }

    pub fn version_label(&self) -> &'static str {
        self.tr("Versión", "Version")
    }

    pub fn native_title(&self) -> &'static str {
        self.tr(
            "Asignaciones nativas globales (JOY)",
            "Global native bindings (JOY)",
        )
    }

    pub fn mode_title(&self) -> &'static str {
        self.tr("Asignaciones del modo", "Mode assignments")
    }

    pub fn col_node(&self) -> &'static str {
        self.tr("Nº", "No.")
    }

    pub fn col_button(&self) -> &'static str {
        self.tr("Botón", "Button")
    }

    pub fn col_name(&self) -> &'static str {
        self.tr("Nombre", "Name")
    }

    pub fn col_output(&self) -> &'static str {
        self.tr("Salida", "Output")
    }

    pub fn col_type(&self) -> &'static str {
        self.tr("Tipo", "Type")
    }

    pub fn col_section(&self) -> &'static str {
        self.tr("Sec.", "Sec.")
    }

    pub fn col_actions(&self) -> &'static str {
        self.tr("Acciones nativas", "Native actions")
    }

    pub fn legend_title(&self) -> &'static str {
        self.tr("Leyenda", "Legend")
    }

    pub fn legend_joy(&self) -> &'static str {
        self.tr("JOY: Interfaz 0", "JOY: Interface 0")
    }

    pub fn legend_key(&self) -> &'static str {
        self.tr("KEY: teclado uinput", "KEY: keyboard uinput")
    }

    pub fn legend_macro(&self) -> &'static str {
        self.tr("MACRO: secuencia", "MACRO: sequence")
    }

    pub fn legend_empty(&self) -> &'static str {
        self.tr("Sin asignar", "Unassigned")
    }

    pub fn stick(&self) -> &'static str {
        self.tr("Palanca (Stick)", "Stick")
    }

    pub fn throttle(&self) -> &'static str {
        self.tr("Acelerador (Throttle)", "Throttle")
    }

    pub fn footer_page(&self) -> &'static str {
        self.tr("Página", "Page")
    }

    pub fn empty_output(&self) -> &'static str {
        self.tr("—", "—")
    }
}
