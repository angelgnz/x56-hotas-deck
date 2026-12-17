//! Gestión nativa de color del HUD de Elite Dangerous mediante `GraphicsConfigurationOverride.xml`.
//!
//! Elite Dangerous permite recolorar los elementos del HUD de cabina, SRV y menús de estación
//! aplicando una matriz RGB 3×3 sobre la paleta naranja base sin modificar archivos binarios del
//! juego ni inyectar DLLs de shaders. Este módulo detecta la carpeta `Options/Graphics` en
//! prefijos Steam/Proton, parsea y parchea `GraphicsConfigurationOverride.xml` sin pérdidas, crea
//! respaldos `.bak` antes de sobrescribir y ofrece preajustes curados + conversión desde el color
//! RGB del X56.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use x56_proto::RgbColor;

use super::common;
use super::elite::{map_common_io_err, map_xml_err, EliteError, ED_STEAM_APP_ID};
use super::xml;

/// Nombre del archivo nativo de override gráfico de Elite Dangerous.
pub const GRAPHICS_OVERRIDE_FILE_NAME: &str = "GraphicsConfigurationOverride.xml";

/// Límite inferior permitido por componente en la matriz RGB 3×3.
pub const MATRIX_MIN: f32 = -2.0;

/// Límite superior permitido por componente en la matriz RGB 3×3.
pub const MATRIX_MAX: f32 = 2.0;

/// Color naranja base aproximado del HUD original de Elite Dangerous (`#FF7100`).
pub const DEFAULT_HUD_ORANGE: RgbColor = RgbColor::new(255, 113, 0);

/// Formatea un [`RgbColor`] como hexadecimal `#RRGGBB` en mayúsculas.
pub fn format_rgb_hex(c: RgbColor) -> String {
    format!("#{:02X}{:02X}{:02X}", c.r, c.g, c.b)
}

/// Matriz de transformación RGB 3×3 de `<GUIColour><Default>` en `GraphicsConfigurationOverride.xml`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EliteHudMatrix {
    pub red: [f32; 3],
    pub green: [f32; 3],
    pub blue: [f32; 3],
}

impl Default for EliteHudMatrix {
    fn default() -> Self {
        Self {
            red: [1.0, 0.0, 0.0],
            green: [0.0, 1.0, 0.0],
            blue: [0.0, 0.0, 1.0],
        }
    }
}

impl EliteHudMatrix {
    /// Construye una matriz 3×3 a partir de sus tres filas (`MatrixRed`, `MatrixGreen`, `MatrixBlue`).
    pub const fn new(red: [f32; 3], green: [f32; 3], blue: [f32; 3]) -> Self {
        Self { red, green, blue }
    }

    /// Devuelve `true` si la matriz equivale a la identidad original del juego (tolerancia `0.001`).
    pub fn is_default(&self) -> bool {
        self.approx_eq(&Self::default(), 0.001)
    }

    /// Comprueba que los 9 coeficientes sean finitos y estén en `MATRIX_MIN..=MATRIX_MAX`.
    pub fn validate(&self) -> Result<(), EliteError> {
        for (row_name, row) in [
            ("MatrixRed", self.red),
            ("MatrixGreen", self.green),
            ("MatrixBlue", self.blue),
        ] {
            for (idx, val) in row.iter().enumerate() {
                if !val.is_finite() {
                    return Err(EliteError::InvalidXml(format!(
                        "{row_name}[{idx}] must be a finite number"
                    )));
                }
                if *val < MATRIX_MIN || *val > MATRIX_MAX {
                    return Err(EliteError::InvalidXml(format!(
                        "{row_name}[{idx}] = {val} out of range ({MATRIX_MIN}..={MATRIX_MAX})"
                    )));
                }
            }
        }
        Ok(())
    }

    /// Aplica la matriz 3×3 a un color RGB de entrada con clamping a `[0, 255]`.
    pub fn apply_rgb(&self, input: RgbColor) -> RgbColor {
        let r = input.r as f32 / 255.0;
        let g = input.g as f32 / 255.0;
        let b = input.b as f32 / 255.0;

        let out_r = (r * self.red[0] + g * self.green[0] + b * self.blue[0]).clamp(0.0, 1.0);
        let out_g = (r * self.red[1] + g * self.green[1] + b * self.blue[1]).clamp(0.0, 1.0);
        let out_b = (r * self.red[2] + g * self.green[2] + b * self.blue[2]).clamp(0.0, 1.0);

        RgbColor::new(
            (out_r * 255.0).round() as u8,
            (out_g * 255.0).round() as u8,
            (out_b * 255.0).round() as u8,
        )
    }

    /// Devuelve el color dominante resultante tras transformar el naranja base del HUD.
    pub fn primary_hud_color(&self) -> RgbColor {
        self.apply_rgb(DEFAULT_HUD_ORANGE)
    }

    /// Genera una matriz HUD equilibrada tomando como tono dominante un color RGB del X56.
    pub fn from_led_color(color: RgbColor) -> Self {
        let r = color.r as f32 / 255.0;
        let g = color.g as f32 / 255.0;
        let b = color.b as f32 / 255.0;
        let max_c = r.max(g).max(b);
        if max_c < 0.05 {
            return Self::default();
        }

        let tr = r / max_c;
        let tg = g / max_c;
        let tb = b / max_c;

        let round2 = |v: f32| (v * 100.0).round() / 100.0;

        Self {
            red: [round2(tr), round2(tg), round2(tb)],
            green: [
                round2((1.0 - tr) * 0.25 + 0.15),
                round2((1.0 - tg) * 0.25 + 0.55),
                round2((1.0 - tb) * 0.25 + 0.20),
            ],
            blue: [
                round2((1.0 - tr) * 0.75 + 0.15),
                round2((1.0 - tg) * 0.65 + 0.15),
                round2((1.0 - tb) * 0.75 + 0.15),
            ],
        }
    }

    /// Parsea 9 valores flotantes separados por comas, punto y coma o espacios.
    pub fn parse_flat(input: &str) -> Result<Self, EliteError> {
        let tokens: Vec<&str> = input
            .split([',', ';', ' ', '\t', '\n', '\r'])
            .filter(|s| !s.is_empty())
            .collect();
        if tokens.len() != 9 {
            return Err(EliteError::InvalidXml(format!(
                "expected 9 matrix values, got {}",
                tokens.len()
            )));
        }

        let mut vals = [0.0_f32; 9];
        for (idx, tok) in tokens.iter().enumerate() {
            let parsed = tok.parse::<f32>().map_err(|_| {
                EliteError::InvalidXml(format!("invalid float '{tok}' at matrix index {idx}"))
            })?;
            vals[idx] = parsed;
        }

        let matrix = Self::new(
            [vals[0], vals[1], vals[2]],
            [vals[3], vals[4], vals[5]],
            [vals[6], vals[7], vals[8]],
        );
        matrix.validate()?;
        Ok(matrix)
    }

    /// Compara dos matrices componente a componente con tolerancia `eps`.
    pub fn approx_eq(&self, other: &Self, eps: f32) -> bool {
        let rows_a = [self.red, self.green, self.blue];
        let rows_b = [other.red, other.green, other.blue];
        for (ra, rb) in rows_a.iter().zip(rows_b.iter()) {
            for (a, b) in ra.iter().zip(rb.iter()) {
                if (a - b).abs() > eps {
                    return false;
                }
            }
        }
        true
    }

    /// Devuelve el preajuste curado equivalente si la matriz coincide dentro de `0.01`.
    pub fn matching_preset(&self) -> Option<&'static EliteHudPreset> {
        ELITE_HUD_PRESETS
            .iter()
            .find(|preset| self.approx_eq(&preset.matrix, 0.01))
    }
}

impl fmt::Display for EliteHudMatrix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "R=[{:.2}, {:.2}, {:.2}] G=[{:.2}, {:.2}, {:.2}] B=[{:.2}, {:.2}, {:.2}]",
            self.red[0],
            self.red[1],
            self.red[2],
            self.green[0],
            self.green[1],
            self.green[2],
            self.blue[0],
            self.blue[1],
            self.blue[2],
        )
    }
}

/// Preajuste curado de matriz de color HUD para Elite Dangerous.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EliteHudPreset {
    pub id: &'static str,
    pub name: &'static str,
    pub portrait_safe: bool,
    pub matrix: EliteHudMatrix,
}

/// Catálogo de preajustes curados (incluye variantes NO2O seguras para retratos de NPC).
pub const ELITE_HUD_PRESETS: &[EliteHudPreset] = &[
    EliteHudPreset {
        id: "default",
        name: "Default Orange",
        portrait_safe: true,
        matrix: EliteHudMatrix::new([1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]),
    },
    EliteHudPreset {
        id: "x56_violet",
        name: "X56 Violet / Cyan",
        portrait_safe: false,
        matrix: EliteHudMatrix::new([0.45, 0.0, 0.85], [0.0, 0.85, 0.35], [0.85, 0.25, 0.0]),
    },
    EliteHudPreset {
        id: "no2o_ice_blue",
        name: "NO2O Ice Blue",
        portrait_safe: true,
        matrix: EliteHudMatrix::new([0.0, 0.4, 1.0], [0.0, 0.8, 0.4], [1.0, 0.15, 0.0]),
    },
    EliteHudPreset {
        id: "no2o_emerald",
        name: "NO2O Tactical Green",
        portrait_safe: true,
        matrix: EliteHudMatrix::new([0.18, 0.72, 0.18], [0.0, 0.45, 0.65], [0.78, 0.12, 0.12]),
    },
    EliteHudPreset {
        id: "no2o_cobalt_gold",
        name: "NO2O Cobalt & Gold",
        portrait_safe: true,
        matrix: EliteHudMatrix::new([0.2, 0.45, 1.0], [0.65, 0.65, 0.0], [0.8, 0.15, 0.15]),
    },
    EliteHudPreset {
        id: "crimson_combat",
        name: "Crimson Combat",
        portrait_safe: true,
        matrix: EliteHudMatrix::new([1.0, 0.05, 0.05], [0.15, 0.8, 0.25], [0.15, 0.35, 1.0]),
    },
    EliteHudPreset {
        id: "imperial_white",
        name: "Imperial White / Blue",
        portrait_safe: true,
        matrix: EliteHudMatrix::new([0.55, 0.65, 0.85], [0.25, 0.65, 0.75], [0.75, 0.25, 0.15]),
    },
    EliteHudPreset {
        id: "amber_retro",
        name: "Deep Amber CRT",
        portrait_safe: true,
        matrix: EliteHudMatrix::new([1.0, 0.25, 0.0], [0.85, 0.55, 0.0], [0.0, 0.35, 0.85]),
    },
];

/// Busca un preajuste por `id` o nombre legible (insensible a mayúsculas, guiones o espacios).
pub fn find_hud_preset(query: &str) -> Option<&'static EliteHudPreset> {
    let norm = query.trim().to_ascii_lowercase().replace(['-', ' '], "_");
    if norm.is_empty() {
        return None;
    }
    ELITE_HUD_PRESETS.iter().find(|preset| {
        preset.id == norm || preset.name.to_ascii_lowercase().replace(['-', ' '], "_") == norm
    })
}

/// Instalación detectada de configuración gráfica de Elite Dangerous (`Options/Graphics`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EliteGraphicsInstallation {
    pub graphics_dir: PathBuf,
    pub override_path: PathBuf,
    pub runtime_tag: String,
    pub override_exists: bool,
    pub current_matrix: Option<EliteHudMatrix>,
    pub edhm_detected: bool,
}

/// Resultado de escribir o restaurar `GraphicsConfigurationOverride.xml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EliteHudWriteReport {
    pub override_path: PathBuf,
    pub backup_path: Option<PathBuf>,
    pub matrix: EliteHudMatrix,
    pub primary_hud_hex: String,
    pub edhm_detected: bool,
}

/// Obtiene la carpeta hermana `Options/Graphics` a partir de `Options/Bindings`.
pub fn graphics_dir_from_bindings_dir(bindings_dir: &Path) -> Option<PathBuf> {
    bindings_dir.parent().map(|p| p.join("Graphics"))
}

fn proton_graphics_dir_for_library(library_root: &Path) -> PathBuf {
    library_root
        .join("steamapps")
        .join("compatdata")
        .join(ED_STEAM_APP_ID)
        .join("pfx")
        .join("drive_c")
        .join("users")
        .join("steamuser")
        .join("AppData")
        .join("Local")
        .join("Frontier Developments")
        .join("Elite Dangerous")
        .join("Options")
        .join("Graphics")
}

/// Detecta si existe `d3d11.dll` (típico de EDHM / 3DMigoto) en la carpeta de instalación de Steam.
pub fn detect_edhm_installed() -> bool {
    for game_dir in common::steam_common_game_dirs("Elite Dangerous") {
        for sub in [
            "Products/elite-dangerous-odyssey-64/d3d11.dll",
            "Products/elite-dangerous-64/d3d11.dll",
        ] {
            if game_dir.join(sub).is_file() {
                return true;
            }
        }
    }
    false
}

/// Inspecciona un directorio `Options/Graphics` leyendo `GraphicsConfigurationOverride.xml` si existe.
pub fn inspect_graphics_dir(
    graphics_dir: &Path,
    runtime_tag: &str,
    edhm_detected: bool,
) -> EliteGraphicsInstallation {
    let override_path = graphics_dir.join(GRAPHICS_OVERRIDE_FILE_NAME);
    let override_exists = override_path.is_file();
    let current_matrix = if override_exists {
        match fs::read_to_string(&override_path) {
            Ok(xml) => match parse_hud_override_xml(&xml) {
                Ok(m) => m,
                Err(err) => {
                    log::warn!("Failed to parse {}: {err}", override_path.display());
                    None
                }
            },
            Err(err) => {
                log::warn!("Failed to read {}: {err}", override_path.display());
                None
            }
        }
    } else {
        None
    };

    EliteGraphicsInstallation {
        graphics_dir: graphics_dir.to_path_buf(),
        override_path,
        runtime_tag: runtime_tag.to_string(),
        override_exists,
        current_matrix,
        edhm_detected,
    }
}

fn canonical_key_for_dir(dir: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(dir) {
        return canon;
    }
    if let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) {
        if let Ok(canon_parent) = fs::canonicalize(parent) {
            return canon_parent.join(name);
        }
    }
    dir.to_path_buf()
}

/// Detecta directorios `Options/Graphics` de Elite Dangerous (env vars y bibliotecas Steam/Proton).
pub fn detect_graphics_installations() -> Vec<EliteGraphicsInstallation> {
    let edhm_detected = detect_edhm_installed();
    let mut candidates: Vec<(PathBuf, String)> = Vec::new();

    if let Ok(env_gfx) = std::env::var("X56_ED_GRAPHICS_DIR") {
        let trimmed = env_gfx.trim();
        if !trimmed.is_empty() {
            candidates.push((PathBuf::from(trimmed), "Custom".to_string()));
        }
    }

    if let Ok(env_bindings) = std::env::var("X56_ED_BINDINGS_DIR") {
        let trimmed = env_bindings.trim();
        if !trimmed.is_empty() {
            if let Some(gfx) = graphics_dir_from_bindings_dir(Path::new(trimmed)) {
                candidates.push((gfx, "Custom".to_string()));
            }
        }
    }

    for lib in common::steam_library_roots() {
        let gfx = proton_graphics_dir_for_library(&lib);
        let options_exists = gfx.parent().is_some_and(|p| p.is_dir());
        if gfx.is_dir() || options_exists {
            candidates.push((gfx, "Proton".to_string()));
        }
    }

    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for (dir, tag) in candidates {
        let key = canonical_key_for_dir(&dir);
        if seen.insert(key) {
            out.push(inspect_graphics_dir(&dir, &tag, edhm_detected));
        }
    }
    out
}

fn parse_matrix_row(tag: &str, text: &str) -> Result<[f32; 3], EliteError> {
    let parts: Vec<&str> = text
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.len() != 3 {
        return Err(EliteError::InvalidXml(format!(
            "<{tag}> must contain 3 comma-separated floats, got {}",
            parts.len()
        )));
    }
    let mut row = [0.0_f32; 3];
    for (idx, part) in parts.iter().enumerate() {
        row[idx] = part
            .parse::<f32>()
            .map_err(|_| EliteError::InvalidXml(format!("invalid float '{part}' in <{tag}>")))?;
    }
    Ok(row)
}

/// Parsea la matriz `<GUIColour><Default>` desde un `GraphicsConfigurationOverride.xml`.
///
/// Devuelve `Ok(None)` si `<GraphicsConfig>` no define `<GUIColour><Default>` o ninguna fila `Matrix*`.
pub fn parse_hud_override_xml(src: &str) -> Result<Option<EliteHudMatrix>, EliteError> {
    let root = xml::find_root_element(src, "GraphicsConfig").map_err(map_xml_err)?;
    if root.self_closing {
        return Ok(None);
    }

    let root_children =
        xml::direct_children(src, root.inner_start, root.inner_end).map_err(map_xml_err)?;
    let Some(gui_colour) = root_children
        .into_iter()
        .find(|c| c.name(src) == "GUIColour")
    else {
        return Ok(None);
    };
    if gui_colour.self_closing {
        return Ok(None);
    }

    let gui_children = xml::direct_children(src, gui_colour.inner_start, gui_colour.inner_end)
        .map_err(map_xml_err)?;
    let Some(default_span) = gui_children.into_iter().find(|c| c.name(src) == "Default") else {
        return Ok(None);
    };
    if default_span.self_closing {
        return Ok(None);
    }

    let def_children = xml::direct_children(src, default_span.inner_start, default_span.inner_end)
        .map_err(map_xml_err)?;

    let mut red_span = None;
    let mut green_span = None;
    let mut blue_span = None;

    for child in def_children {
        match child.name(src) {
            "MatrixRed" => red_span = Some(child),
            "MatrixGreen" => green_span = Some(child),
            "MatrixBlue" => blue_span = Some(child),
            _ => {}
        }
    }

    match (red_span, green_span, blue_span) {
        (None, None, None) => Ok(None),
        (Some(r), Some(g), Some(b)) => {
            let matrix = EliteHudMatrix::new(
                parse_matrix_row("MatrixRed", &r.inner_trimmed(src))?,
                parse_matrix_row("MatrixGreen", &g.inner_trimmed(src))?,
                parse_matrix_row("MatrixBlue", &b.inner_trimmed(src))?,
            );
            matrix.validate()?;
            Ok(Some(matrix))
        }
        _ => Err(EliteError::InvalidXml(
            "incomplete <GUIColour><Default> matrix: expected MatrixRed, MatrixGreen, and MatrixBlue"
                .into(),
        )),
    }
}

fn format_matrix_inner(row: [f32; 3]) -> String {
    format!(" {:.2}, {:.2}, {:.2} ", row[0], row[1], row[2])
}

fn render_default_block(matrix: EliteHudMatrix, indent: &str) -> String {
    let child_indent = format!("{indent}\t");
    format!(
        "{indent}<Default>\n\
         {child_indent}<LocalisationName>Standard</LocalisationName>\n\
         {child_indent}<MatrixRed>{}</MatrixRed>\n\
         {child_indent}<MatrixGreen>{}</MatrixGreen>\n\
         {child_indent}<MatrixBlue>{}</MatrixBlue>\n\
         {indent}</Default>",
        format_matrix_inner(matrix.red),
        format_matrix_inner(matrix.green),
        format_matrix_inner(matrix.blue),
    )
}

fn render_gui_colour_block(matrix: EliteHudMatrix, indent: &str) -> String {
    let default_indent = format!("{indent}\t");
    format!(
        "{indent}<GUIColour>\n{}\n{indent}</GUIColour>",
        render_default_block(matrix, &default_indent),
    )
}

/// Genera un documento `GraphicsConfigurationOverride.xml` completo y bien formateado.
pub fn render_hud_override_xml(matrix: EliteHudMatrix) -> Result<String, EliteError> {
    matrix.validate()?;
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\n<GraphicsConfig>\n{}\n</GraphicsConfig>\n",
        render_gui_colour_block(matrix, "\t")
    ))
}

fn line_indent_at(src: &str, byte_pos: usize) -> &str {
    let before = src.get(..byte_pos).unwrap_or("");
    let line_start = before.rfind('\n').map_or(0, |idx| idx + 1);
    let prefix = before.get(line_start..).unwrap_or("");
    let ws_len = prefix.len() - prefix.trim_start_matches([' ', '\t']).len();
    prefix.get(..ws_len).unwrap_or("")
}

/// Devuelve el punto de inserción justo antes del cierre `</Tag>` (antes de su indentación si
/// la etiqueta de cierre está en una línea nueva) y si requiere `\n` inicial.
fn insertion_pos_before_close(src: &str, inner_start: usize, inner_end: usize) -> (usize, bool) {
    let inner = src.get(inner_start..inner_end).unwrap_or("");
    if let Some(last_nl) = inner.rfind('\n') {
        let after_nl = &inner[last_nl + 1..];
        if after_nl.chars().all(|c| c == ' ' || c == '\t') {
            return (inner_start + last_nl + 1, false);
        }
    }
    (inner_end, true)
}

fn expand_self_closing_open(open_tag: &str) -> String {
    let trimmed = open_tag.trim_end();
    let without_close = trimmed.strip_suffix("/>").unwrap_or(trimmed).trim_end();
    format!("{without_close}>")
}

/// Parchea `<GUIColour><Default>` en un XML existente preservando comentarios y elementos hermanos.
///
/// Si `existing` es `None` o está vacío, genera un documento nuevo mediante [`render_hud_override_xml`].
pub fn patch_hud_override_xml(
    existing: Option<&str>,
    matrix: EliteHudMatrix,
) -> Result<String, EliteError> {
    matrix.validate()?;
    let Some(src) = existing.filter(|s| !s.trim().is_empty()) else {
        return render_hud_override_xml(matrix);
    };

    let root = xml::find_root_element(src, "GraphicsConfig").map_err(map_xml_err)?;
    let root_indent = line_indent_at(src, root.full_start);
    let gui_indent = format!("{root_indent}\t");

    if root.self_closing {
        let open = expand_self_closing_open(root.open_tag(src));
        let block = render_gui_colour_block(matrix, &gui_indent);
        let replacement = format!("{open}\n{block}\n{root_indent}</GraphicsConfig>");
        let mut out = src.to_string();
        out.replace_range(root.full_start..root.full_end, &replacement);
        return Ok(out);
    }

    let root_children =
        xml::direct_children(src, root.inner_start, root.inner_end).map_err(map_xml_err)?;
    let Some(gui_colour) = root_children
        .into_iter()
        .find(|c| c.name(src) == "GUIColour")
    else {
        let (ins_pos, needs_nl) = insertion_pos_before_close(src, root.inner_start, root.inner_end);
        let block = render_gui_colour_block(matrix, &gui_indent);
        let insertion = if needs_nl {
            format!("\n{block}\n{root_indent}")
        } else {
            format!("{block}\n")
        };
        let mut out = src.to_string();
        out.insert_str(ins_pos, &insertion);
        return Ok(out);
    };

    let actual_gui_indent = line_indent_at(src, gui_colour.full_start);
    let default_indent = format!("{actual_gui_indent}\t");

    if gui_colour.self_closing {
        let open = expand_self_closing_open(gui_colour.open_tag(src));
        let block = render_default_block(matrix, &default_indent);
        let replacement = format!("{open}\n{block}\n{actual_gui_indent}</GUIColour>");
        let mut out = src.to_string();
        out.replace_range(gui_colour.full_start..gui_colour.full_end, &replacement);
        return Ok(out);
    }

    let gui_children = xml::direct_children(src, gui_colour.inner_start, gui_colour.inner_end)
        .map_err(map_xml_err)?;
    let Some(default_span) = gui_children.into_iter().find(|c| c.name(src) == "Default") else {
        let (ins_pos, needs_nl) =
            insertion_pos_before_close(src, gui_colour.inner_start, gui_colour.inner_end);
        let block = render_default_block(matrix, &default_indent);
        let insertion = if needs_nl {
            format!("\n{block}\n{actual_gui_indent}")
        } else {
            format!("{block}\n")
        };
        let mut out = src.to_string();
        out.insert_str(ins_pos, &insertion);
        return Ok(out);
    };

    let actual_def_indent = line_indent_at(src, default_span.full_start);
    let row_indent = format!("{actual_def_indent}\t");

    if default_span.self_closing {
        let open = expand_self_closing_open(default_span.open_tag(src));
        let replacement = format!(
            "{open}\n\
             {row_indent}<LocalisationName>Standard</LocalisationName>\n\
             {row_indent}<MatrixRed>{}</MatrixRed>\n\
             {row_indent}<MatrixGreen>{}</MatrixGreen>\n\
             {row_indent}<MatrixBlue>{}</MatrixBlue>\n\
             {actual_def_indent}</Default>",
            format_matrix_inner(matrix.red),
            format_matrix_inner(matrix.green),
            format_matrix_inner(matrix.blue),
        );
        let mut out = src.to_string();
        out.replace_range(default_span.full_start..default_span.full_end, &replacement);
        return Ok(out);
    }

    let def_children = xml::direct_children(src, default_span.inner_start, default_span.inner_end)
        .map_err(map_xml_err)?;

    let mut red_span = None;
    let mut green_span = None;
    let mut blue_span = None;
    for child in def_children {
        match child.name(src) {
            "MatrixRed" if red_span.is_none() => red_span = Some(child),
            "MatrixGreen" if green_span.is_none() => green_span = Some(child),
            "MatrixBlue" if blue_span.is_none() => blue_span = Some(child),
            _ => {}
        }
    }

    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let mut missing_rows = Vec::new();

    for (tag, row, span_opt) in [
        ("MatrixRed", matrix.red, red_span),
        ("MatrixGreen", matrix.green, green_span),
        ("MatrixBlue", matrix.blue, blue_span),
    ] {
        let formatted = format_matrix_inner(row);
        match span_opt {
            Some(span) if span.self_closing => {
                edits.push((
                    span.full_start,
                    span.full_end,
                    format!("<{tag}>{formatted}</{tag}>"),
                ));
            }
            Some(span) => {
                edits.push((span.inner_start, span.inner_end, formatted));
            }
            None => {
                missing_rows.push(format!("{row_indent}<{tag}>{formatted}</{tag}>"));
            }
        }
    }

    if !missing_rows.is_empty() {
        let (ins_pos, needs_nl) =
            insertion_pos_before_close(src, default_span.inner_start, default_span.inner_end);
        let joined = missing_rows.join("\n");
        let insertion = if needs_nl {
            format!("\n{joined}\n{actual_def_indent}")
        } else {
            format!("{joined}\n")
        };
        edits.push((ins_pos, ins_pos, insertion));
    }

    // Ordenar en sentido inverso de bytes para no desplazar los offsets pendientes.
    edits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    let mut out = src.to_string();
    for (start, end, repl) in edits {
        out.replace_range(start..end, &repl);
    }
    Ok(out)
}

/// Escribe o actualiza `GraphicsConfigurationOverride.xml` de forma atómica con respaldo `.bak`.
pub fn write_hud_override(
    override_path: &Path,
    matrix: EliteHudMatrix,
    create_backup: bool,
) -> Result<EliteHudWriteReport, EliteError> {
    matrix.validate()?;
    let existing = if override_path.is_file() {
        Some(
            fs::read_to_string(override_path).map_err(|source| EliteError::Io {
                path: override_path.to_path_buf(),
                source,
            })?,
        )
    } else {
        None
    };

    let patched_xml = patch_hud_override_xml(existing.as_deref(), matrix)?;
    let backup_path = if create_backup {
        common::backup_file_if_exists(override_path)
            .map_err(|err| map_common_io_err(override_path, err))?
    } else {
        None
    };

    common::atomic_write_file(override_path, patched_xml.as_bytes())
        .map_err(|err| map_common_io_err(override_path, err))?;

    Ok(EliteHudWriteReport {
        override_path: override_path.to_path_buf(),
        backup_path,
        matrix,
        primary_hud_hex: format_rgb_hex(matrix.primary_hud_color()),
        edhm_detected: detect_edhm_installed(),
    })
}

/// Restaura la matriz identidad original en `GraphicsConfigurationOverride.xml`.
pub fn reset_hud_override(
    override_path: &Path,
    create_backup: bool,
) -> Result<EliteHudWriteReport, EliteError> {
    write_hud_override(override_path, EliteHudMatrix::default(), create_backup)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_tmp_dir(tag: &str) -> PathBuf {
        let nanos = common::unix_timestamp_millis();
        let dir = std::env::temp_dir().join(format!(
            "x56_elite_hud_{tag}_{}_{nanos}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn apply_rgb_and_from_led_math_behave_accurately() {
        let id = EliteHudMatrix::default();
        assert!(id.is_default());
        assert_eq!(id.primary_hud_color(), DEFAULT_HUD_ORANGE);

        let arkku_blue = EliteHudMatrix::new([0.0, 0.4, 1.0], [0.0, 0.8, 0.4], [1.0, 0.15, 0.0]);
        let transformed = arkku_blue.apply_rgb(DEFAULT_HUD_ORANGE);
        // Orange (1.0, 0.443, 0.0) -> R=0.0, G=0.4+0.354=0.754, B=1.0+0.177=1.0 (clamped)
        assert_eq!(transformed.r, 0);
        assert!(transformed.g > 180 && transformed.g < 205);
        assert_eq!(transformed.b, 255);

        let clamp_test = EliteHudMatrix::new([-1.0, 2.0, 0.5], [0.0, 0.0, 0.0], [0.0, 0.0, 0.0]);
        assert_eq!(
            clamp_test.apply_rgb(RgbColor::new(255, 0, 0)),
            RgbColor::new(0, 255, 128)
        );

        let suggested = EliteHudMatrix::from_led_color(RgbColor::new(0x78, 0x00, 0xB6));
        assert!(suggested.validate().is_ok());
        let primary = suggested.primary_hud_color();
        assert!(primary.b > primary.g);

        // Dark LED falls back safely to default matrix
        assert_eq!(
            EliteHudMatrix::from_led_color(RgbColor::new(0, 0, 0)),
            EliteHudMatrix::default()
        );
    }

    #[test]
    fn validate_and_parse_flat_enforce_bounds_and_count() {
        let valid = EliteHudMatrix::parse_flat("0.0, 0.4, 1.0; 0.0, 0.8, 0.4; 1.0, 0.15, 0.0")
            .expect("valid flat matrix");
        assert!(valid.approx_eq(&find_hud_preset("no2o_ice_blue").unwrap().matrix, 0.001));

        let ws_only =
            EliteHudMatrix::parse_flat("1 0 0 0 1 0 0 0 1").expect("space-separated matrix");
        assert!(ws_only.is_default());

        assert!(EliteHudMatrix::parse_flat("1,0,0").is_err());
        assert!(EliteHudMatrix::parse_flat("1,0,0,0,1,0,0,0,abc").is_err());
        assert!(EliteHudMatrix::parse_flat("3.0,0,0,0,1,0,0,0,1").is_err());

        let nan_m = EliteHudMatrix::new([f32::NAN, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]);
        assert!(nan_m.validate().is_err());

        let inf_m =
            EliteHudMatrix::new([f32::INFINITY, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]);
        assert!(inf_m.validate().is_err());
    }

    #[test]
    fn parse_hud_override_xml_handles_valid_partial_and_empty_docs() {
        let xml = "\u{FEFF}<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\n\
            <!-- User HUD -->\n\
            <GraphicsConfig>\n\
              <GUIColour>\n\
                <Default>\n\
                  <LocalisationName>Standard</LocalisationName>\n\
                  <MatrixRed> 0.18, 0.72, 0.18 </MatrixRed>\n\
                  <MatrixGreen> 0.00, 0.45, 0.65 </MatrixGreen>\n\
                  <MatrixBlue> 0.78, 0.12, 0.12 </MatrixBlue>\n\
                </Default>\n\
              </GUIColour>\n\
            </GraphicsConfig>\n";
        let parsed = parse_hud_override_xml(xml)
            .expect("parses cleanly")
            .expect("matrix present");
        assert_eq!(parsed.matching_preset().map(|p| p.id), Some("no2o_emerald"));

        let no_gui = "<GraphicsConfig><Planets><High><TextureSize>4096</TextureSize></High></Planets></GraphicsConfig>";
        assert_eq!(parse_hud_override_xml(no_gui).expect("ok"), None);

        let partial = "<GraphicsConfig><GUIColour><Default><MatrixRed>1, 0, 0</MatrixRed></Default></GUIColour></GraphicsConfig>";
        assert!(parse_hud_override_xml(partial).is_err());
    }

    #[test]
    fn patch_hud_override_xml_preserves_siblings_and_expands_missing_nodes() {
        let matrix = EliteHudMatrix::new([0.2, 0.45, 1.0], [0.65, 0.65, 0.0], [0.8, 0.15, 0.15]);

        // 1. Fresh document
        let fresh = patch_hud_override_xml(None, matrix).unwrap();
        assert_eq!(parse_hud_override_xml(&fresh).unwrap(), Some(matrix));

        // 2. Existing document with sibling settings and comments
        let existing = "\u{FEFF}<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\n\
            <!-- Custom overrides -->\n\
            <GraphicsConfig>\n\
            \t<Planets>\n\
            \t\t<Ultra><TextureSize>4096</TextureSize></Ultra>\n\
            \t</Planets>\n\
            \t<GUIColour>\n\
            \t\t<Default>\n\
            \t\t\t<LocalisationName>Standard</LocalisationName>\n\
            \t\t\t<MatrixRed> 1, 0, 0 </MatrixRed>\n\
            \t\t\t<MatrixGreen> 0, 1, 0 </MatrixGreen>\n\
            \t\t\t<MatrixBlue> 0, 0, 1 </MatrixBlue>\n\
            \t\t</Default>\n\
            \t</GUIColour>\n\
            \t<GalaxyMap>\n\
            \t\t<High><StarInstanceCount>4000</StarInstanceCount></High>\n\
            \t</GalaxyMap>\n\
            </GraphicsConfig>\n";
        let patched = patch_hud_override_xml(Some(existing), matrix).unwrap();
        assert!(patched.contains("<!-- Custom overrides -->"));
        assert!(patched.contains("<Ultra><TextureSize>4096</TextureSize></Ultra>"));
        assert!(patched.contains("<High><StarInstanceCount>4000</StarInstanceCount></High>"));
        assert_eq!(parse_hud_override_xml(&patched).unwrap(), Some(matrix));

        // 3. Existing <GraphicsConfig> without <GUIColour>
        let no_gui = "<GraphicsConfig>\n\t<Bloom><High /></Bloom>\n</GraphicsConfig>\n";
        let inserted = patch_hud_override_xml(Some(no_gui), matrix).unwrap();
        assert!(inserted.contains("<Bloom><High /></Bloom>"));
        assert_eq!(parse_hud_override_xml(&inserted).unwrap(), Some(matrix));

        // 4. Self-closing <GraphicsConfig />
        let self_close = "<GraphicsConfig />";
        let expanded = patch_hud_override_xml(Some(self_close), matrix).unwrap();
        assert_eq!(parse_hud_override_xml(&expanded).unwrap(), Some(matrix));
    }

    #[test]
    fn write_and_reset_hud_override_create_backup_and_preserve_siblings() {
        let dir = unique_tmp_dir("io");
        let path = dir.join(GRAPHICS_OVERRIDE_FILE_NAME);
        let initial = "<GraphicsConfig>\n\t<Planets><High /></Planets>\n</GraphicsConfig>\n";
        fs::write(&path, initial).unwrap();

        let preset = find_hud_preset("NO2O Cobalt & Gold").unwrap().matrix;
        let rep = write_hud_override(&path, preset, true).unwrap();
        assert!(rep.backup_path.as_ref().is_some_and(|p| p.is_file()));
        let after_write = fs::read_to_string(&path).unwrap();
        assert!(after_write.contains("<Planets><High /></Planets>"));
        assert_eq!(parse_hud_override_xml(&after_write).unwrap(), Some(preset));

        let reset_rep = reset_hud_override(&path, true).unwrap();
        assert!(reset_rep.matrix.is_default());
        let after_reset = fs::read_to_string(&path).unwrap();
        assert!(after_reset.contains("<Planets><High /></Planets>"));
        assert_eq!(
            parse_hud_override_xml(&after_reset).unwrap(),
            Some(EliteHudMatrix::default())
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn graphics_dir_and_preset_lookup_helpers() {
        let bindings = Path::new("/tmp/ed/Options/Bindings");
        assert_eq!(
            graphics_dir_from_bindings_dir(bindings),
            Some(PathBuf::from("/tmp/ed/Options/Graphics"))
        );
        assert_eq!(
            find_hud_preset("X56 Violet / Cyan").map(|p| p.id),
            Some("x56_violet")
        );
        assert_eq!(
            find_hud_preset("no2o-ice-blue").map(|p| p.id),
            Some("no2o_ice_blue")
        );
        assert!(find_hud_preset("unknown_preset").is_none());
    }
}
