//! Generador de reportes imprimibles (PDF / PNG / SVG) de las asignaciones del perfil activo.
//!
//! Este crate depende únicamente de `x56-core` (además de las librerías de renderizado),
//! por lo que puede usarse tanto desde la CLI como desde la GUI sin arrastrar egui.
//!
//! La cadena de generación es:
//! 1. [`build_report`] resuelve un [`FullProfile`] en un [`AssignmentReport`] tipado.
//! 2. [`render`] convierte ese modelo en una lista de documentos SVG (una página por documento).
//! 3. [`export_report`] serializa cada página al formato pedido:
//!    - `Svg`: escribe un archivo SVG por página.
//!    - `Png`: rasteriza cada SVG con `resvg` y escribe un PNG por página.
//!    - `Pdf`: rasteriza cada SVG a alta resolución y embebe cada imagen en una página
//!      A4 apaisada con `printpdf` (apariencia idéntica al resto de formatos).

mod l10n;
mod model;
mod render;
mod schematic;
mod util;

use std::path::{Path, PathBuf};

pub use model::{build_report, AssignmentKind, AssignmentReport, ModeAssignment, NativeAssignment};
pub use render::{render, ReportPage};

use x56_core::{FullProfile, GameId, ModeSlot};

/// Formato de salida del reporte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportFormat {
    Pdf,
    Png,
    Svg,
}

/// Idioma del reporte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReportLanguage {
    /// Español (valor por defecto).
    #[default]
    Es,
    /// Inglés.
    En,
}

impl ReportLanguage {
    pub(crate) fn to_core_language(self) -> x56_core::Language {
        match self {
            Self::Es => x56_core::Language::EsEs,
            Self::En => x56_core::Language::EnUs,
        }
    }
}

/// Formato de presentación de la columna «Botón» en las tablas del reporte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ButtonLabelStyle {
    /// Nombre amigable localizado según el idioma del reporte (p. ej. `Botón D` / `Button D`).
    #[default]
    Friendly,
    /// Identificador técnico con guiones bajos del perfil (p. ej. `stick_btn_d`).
    TechnicalId,
}

/// Opciones de generación de un reporte.
#[derive(Debug, Clone)]
pub struct ReportOptions {
    /// Simulador objetivo del que se extraen las acciones nativas y las asignaciones.
    pub game: GameId,
    /// Idioma del reporte (por defecto `Es`).
    pub language: ReportLanguage,
    /// Modo a incluir (`None` = todos los modos M1/M2/S1).
    pub mode: Option<ModeSlot>,
    /// Formato de la columna «Botón» (`Friendly` por defecto).
    pub button_labels: ButtonLabelStyle,
}

impl Default for ReportOptions {
    fn default() -> Self {
        Self {
            game: GameId::EliteDangerous,
            language: ReportLanguage::Es,
            mode: None,
            button_labels: ButtonLabelStyle::Friendly,
        }
    }
}

/// Resumen del resultado de una exportación.
#[derive(Debug, Clone)]
pub struct ReportOutput {
    /// Archivos generados (uno por página, salvo el PDF que es un único archivo multipágina).
    pub files: Vec<PathBuf>,
    /// Número de páginas del reporte.
    pub pages: usize,
}

/// Error tipado del generador de reportes.
#[derive(Debug, thiserror::Error)]
pub enum ReportError {
    #[error("el perfil no tiene sección [programming]")]
    NoProgramming,

    #[error("el perfil no tiene asignaciones para el simulador '{0}'")]
    NoAssignmentsForGame(String),

    #[error("error de entrada/salida: {0}")]
    Io(#[from] std::io::Error),

    #[error("error al interpretar el SVG generado: {0}")]
    Svg(String),

    #[error("error al rasterizar a PNG: {0}")]
    Png(String),

    #[error("error al componer el PDF: {0}")]
    Pdf(String),
}

/// Genera el reporte de asignaciones del perfil y lo escribe en disco con el formato pedido.
///
/// - `Pdf` produce un único archivo multipágina.
/// - `Png` y `Svg` producen un archivo por página; si hay varias páginas se añade el sufijo
///   `-p1`, `-p2`, ... al nombre base de `output`.
pub fn export_report(
    profile: &FullProfile,
    opts: &ReportOptions,
    format: ReportFormat,
    output: &Path,
) -> Result<ReportOutput, ReportError> {
    let report = build_report(profile, opts)?;
    let pages = render(&report);

    let files = render::write_pages(&pages, format, output)?;
    Ok(ReportOutput {
        files,
        pages: pages.len(),
    })
}
