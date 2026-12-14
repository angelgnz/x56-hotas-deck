//! Renderizado del reporte a documentos SVG y exportación a PDF / PNG / SVG.
//!
//! El SVG es la fuente única de verdad: cada página se genera como un documento SVG de
//! 842×595 pt (A4 apaisada). Para PNG y PDF se rasteriza con `resvg`; en PDF cada imagen se
//! embebe en una página A4 apaisada mediante `printpdf`, garantizando una apariencia idéntica.

use std::path::{Path, PathBuf};

use x56_core::DeviceKind;

use crate::l10n::L10n;
use crate::model::{AssignmentKind, AssignmentReport};
use crate::schematic;
use crate::util::{wrap_text, xml_escape};
use crate::{ButtonLabelStyle, ReportError, ReportFormat};

/// Geometría de una página A4 apaisada, en puntos (pt).
const PAGE_W: f32 = 842.0;
const PAGE_H: f32 = 595.0;
/// Margen del contenido.
const MARGIN: f32 = 28.0;
/// Ancho de contenido útil.
const CONTENT_W: f32 = PAGE_W - 2.0 * MARGIN;
/// Familia tipográfica con soporte de español.
const FONT_FAMILY: &str = "DejaVu Sans, Liberation Sans, Noto Sans, sans-serif";

// Paleta de alto contraste para impresión.
const COLOR_TEXT: &str = "#000000";
const COLOR_MUTED: &str = "#333333";
const COLOR_NAVY: &str = "#14306b";
const COLOR_NATIVE: &str = "#ffb300"; // ámbar
const COLOR_KEY: &str = "#2f6fd0"; // azul
const COLOR_MACRO: &str = "#d64541"; // rojo
const COLOR_EMPTY: &str = "#d6d6d6"; // gris claro
const COLOR_HEADER_BG: &str = "#14306b";

/// Una página renderizada del reporte (documento SVG autónomo).
#[derive(Debug, Clone)]
pub struct ReportPage {
    /// Contenido SVG completo de la página.
    pub svg: String,
}

/// Genera las páginas SVG del reporte.
pub fn render(report: &AssignmentReport) -> Vec<ReportPage> {
    let l10n = L10n::new(report.language);
    let mut flow = Flow::new();

    // Portada (página 1): cabecera + diagramas + leyenda.
    flow.push(&title_block(report, &l10n, flow.y), 60.0);
    flow.push(&diagram_block(report, &l10n, flow.y), 316.0);
    flow.push(&legend_block(&l10n, flow.y), 56.0);

    // Tabla de asignaciones nativas globales, siempre en página nueva.
    flow.new_page();
    render_native_table(report, &l10n, &mut flow);

    // Una página por modo.
    for mode in &report.modes {
        // Cada modo arranca en página nueva.
        flow.new_page();
        render_mode_page(mode, report.button_labels, &l10n, &mut flow);
    }

    // Notas al pie de la última página.
    let notes_h = notes_block_height(report);
    if notes_h > 0.0 {
        flow.ensure(notes_h);
        let notes_y = flow.y;
        flow.push(&notes_block(report, notes_y), notes_h);
    }

    let total = flow.pages.len();
    flow.pages
        .into_iter()
        .enumerate()
        .map(|(i, body)| ReportPage {
            svg: wrap_svg(&report.profile_name, i + 1, total, &body),
        })
        .collect()
}

/// Escribe las páginas en disco según el formato pedido.
pub fn write_pages(
    pages: &[ReportPage],
    format: ReportFormat,
    output: &Path,
) -> Result<Vec<PathBuf>, ReportError> {
    match format {
        ReportFormat::Svg => write_svg_pages(pages, output),
        ReportFormat::Png => write_png_pages(pages, output),
        ReportFormat::Pdf => write_pdf(pages, output),
    }
}

// ---------------------------------------------------------------------------
// Flujo de páginas (cursor vertical)
// ---------------------------------------------------------------------------

struct Flow {
    pages: Vec<String>,
    y: f32,
}

impl Flow {
    fn new() -> Self {
        Self {
            pages: vec![String::new()],
            y: MARGIN,
        }
    }

    fn new_page(&mut self) {
        self.pages.push(String::new());
        self.y = MARGIN;
    }

    /// Garantiza espacio vertical; si no cabe, abre una página nueva.
    fn ensure(&mut self, height: f32) {
        if self.y + height > PAGE_H - MARGIN {
            self.new_page();
        }
    }

    /// Añade un fragmento SVG y avanza el cursor.
    fn push(&mut self, fragment: &str, height: f32) {
        self.ensure(height);
        // `pages` nunca está vacío: `new` inicializa una página y `new_page` añade más.
        if let Some(page) = self.pages.last_mut() {
            page.push_str(fragment);
        }
        self.y += height;
    }
}

// ---------------------------------------------------------------------------
// Primitivas SVG
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn svg_rect(
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    fill: &str,
    stroke: &str,
    stroke_w: f32,
    rx: f32,
) -> String {
    format!(
        "<rect x=\"{x:.1}\" y=\"{y:.1}\" width=\"{w:.1}\" height=\"{h:.1}\" fill=\"{fill}\" stroke=\"{stroke}\" stroke-width=\"{stroke_w:.1}\" rx=\"{rx:.1}\"/>"
    )
}

fn svg_circle(cx: f32, cy: f32, r: f32, fill: &str, stroke: &str, stroke_w: f32) -> String {
    format!(
        "<circle cx=\"{cx:.1}\" cy=\"{cy:.1}\" r=\"{r:.1}\" fill=\"{fill}\" stroke=\"{stroke}\" stroke-width=\"{stroke_w:.1}\"/>"
    )
}

fn svg_text(
    x: f32,
    y: f32,
    size: f32,
    fill: &str,
    weight: &str,
    anchor: &str,
    content: &str,
) -> String {
    format!(
        "<text x=\"{x:.1}\" y=\"{y:.1}\" font-size=\"{size:.1}\" fill=\"{fill}\" font-weight=\"{weight}\" text-anchor=\"{anchor}\" font-family=\"{FONT_FAMILY}\">{}</text>",
        xml_escape(content)
    )
}

/// Texto SVG con halo blanco (`paint-order="stroke"`) para mantener el alto contraste
/// sobre rellenos de color y sobre etiquetas adyacentes.
fn svg_text_halo(
    x: f32,
    y: f32,
    size: f32,
    fill: &str,
    weight: &str,
    anchor: &str,
    content: &str,
) -> String {
    format!(
        "<text x=\"{x:.1}\" y=\"{y:.1}\" font-size=\"{size:.1}\" fill=\"{fill}\" font-weight=\"{weight}\" text-anchor=\"{anchor}\" font-family=\"{FONT_FAMILY}\" paint-order=\"stroke\" stroke=\"#ffffff\" stroke-width=\"2\">{}</text>",
        xml_escape(content)
    )
}

fn svg_line(x1: f32, y1: f32, x2: f32, y2: f32, stroke: &str, w: f32) -> String {
    format!(
        "<line x1=\"{x1:.1}\" y1=\"{y1:.1}\" x2=\"{x2:.1}\" y2=\"{y2:.1}\" stroke=\"{stroke}\" stroke-width=\"{w:.1}\"/>"
    )
}

fn estimate_text_width(text: &str, font_size: f32) -> f32 {
    let raw: f32 = text
        .chars()
        .map(|ch| match ch {
            'i' | 'í' | 'l' | 't' | 'r' | 'f' | 'j' | 'I' | '.' | ',' | ':' | ';' | '!' | '|'
            | '/' | '(' | ')' | '[' | ']' | '\'' | ' ' | '-' => 0.38 * font_size,
            'm' | 'w' | 'M' | 'W' => 0.85 * font_size,
            c if c.is_uppercase() => 0.72 * font_size,
            '0'..='9' => 0.63 * font_size,
            _ => 0.60 * font_size,
        })
        .sum();
    raw * 1.06
}

fn wrap_svg(profile_name: &str, page: usize, total: usize, body: &str) -> String {
    let border_inset = 14.0;
    let border_y = PAGE_H - border_inset;
    let border_right = PAGE_W - border_inset;
    let font_size = 9.0;
    let footer_y = border_y + 3.1;
    let mask_h = 13.0;
    let mask_y = border_y - mask_h / 2.0;

    // Contador de página (X/Y) en la esquina inferior derecha sobre el borde.
    let page_text = format!("{page}/{total}");
    let page_mask_w = estimate_text_width(&page_text, font_size) + 12.0;
    let page_mask_right = border_right - 18.0;
    let page_mask_x = page_mask_right - page_mask_w;
    let page_cx = page_mask_x + page_mask_w / 2.0;

    // Nombre del perfil centrado sobre el borde inferior sin solaparse con el contador.
    let max_half = ((PAGE_W / 2.0) - 32.0).min(page_mask_x - 16.0 - PAGE_W / 2.0);
    let max_title_w = (max_half * 2.0 - 16.0).max(40.0);
    let mut title_text = profile_name.to_string();
    if estimate_text_width(&title_text, font_size) > max_title_w {
        let mut keep = title_text.chars().count();
        while keep > 1 {
            keep -= 1;
            let candidate = truncate_chars_with_ellipsis(profile_name, keep);
            if estimate_text_width(&candidate, font_size) <= max_title_w {
                title_text = candidate;
                break;
            }
        }
    }
    let title_mask_w = (estimate_text_width(&title_text, font_size) + 16.0).min(max_half * 2.0);
    let title_mask_x = PAGE_W / 2.0 - title_mask_w / 2.0;

    let mut footer_svg = String::new();
    footer_svg.push_str(&svg_rect(
        title_mask_x,
        mask_y,
        title_mask_w,
        mask_h,
        "#ffffff",
        "none",
        0.0,
        0.0,
    ));
    footer_svg.push_str(&svg_text(
        PAGE_W / 2.0,
        footer_y,
        font_size,
        COLOR_MUTED,
        "normal",
        "middle",
        &title_text,
    ));
    footer_svg.push_str(&svg_rect(
        page_mask_x,
        mask_y,
        page_mask_w,
        mask_h,
        "#ffffff",
        "none",
        0.0,
        0.0,
    ));
    footer_svg.push_str(&svg_text(
        page_cx,
        footer_y,
        font_size,
        COLOR_MUTED,
        "normal",
        "middle",
        &page_text,
    ));

    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{PAGE_W}\" height=\"{PAGE_H}\" viewBox=\"0 0 {PAGE_W} {PAGE_H}\" font-family=\"{FONT_FAMILY}\">\n{background}{border}\n{body}\n{footer_svg}\n</svg>\n",
        background = svg_rect(0.0, 0.0, PAGE_W, PAGE_H, "#ffffff", "none", 0.0, 0.0),
        border = svg_rect(
            border_inset,
            border_inset,
            PAGE_W - 2.0 * border_inset,
            PAGE_H - 2.0 * border_inset,
            "none",
            COLOR_NAVY,
            1.2,
            0.0,
        ),
    )
}

// ---------------------------------------------------------------------------
// Bloques de contenido
// ---------------------------------------------------------------------------

fn title_block(report: &AssignmentReport, l10n: &L10n, y: f32) -> String {
    let mut s = String::new();
    s.push_str(&svg_text(
        MARGIN,
        y + 22.0,
        22.0,
        COLOR_NAVY,
        "bold",
        "start",
        l10n.title(),
    ));
    s.push_str(&svg_text(
        MARGIN,
        y + 40.0,
        12.0,
        COLOR_TEXT,
        "normal",
        "start",
        &format!("{}: {}", l10n.profile_label(), report.profile_name),
    ));
    s.push_str(&svg_text(
        PAGE_W - MARGIN,
        y + 40.0,
        12.0,
        COLOR_TEXT,
        "normal",
        "end",
        &format!("{}: {}", l10n.game_label(), report.game_display),
    ));
    s.push_str(&svg_text(
        MARGIN,
        y + 55.0,
        11.0,
        COLOR_MUTED,
        "normal",
        "start",
        &format!(
            "{}: {}    ·    {}: {}",
            l10n.date_label(),
            report.date,
            l10n.version_label(),
            report.version
        ),
    ));
    s
}

/// Tipo de color de un botón en el diagrama de portada.
#[derive(Clone, Copy, PartialEq)]
enum CoverKind {
    Joy,
    Macro,
    Key,
    Empty,
}

impl CoverKind {
    fn fill(self) -> &'static str {
        match self {
            Self::Joy => COLOR_NATIVE,
            Self::Macro => COLOR_MACRO,
            Self::Key => COLOR_KEY,
            Self::Empty => COLOR_EMPTY,
        }
    }

    fn text_fill(self) -> &'static str {
        match self {
            Self::Key | Self::Macro => "#ffffff",
            Self::Joy | Self::Empty => COLOR_NAVY,
        }
    }
}

fn cover_kind(report: &AssignmentReport, button_id: &str) -> CoverKind {
    if report.native.iter().any(|n| n.button_id == button_id) {
        return CoverKind::Joy;
    }
    let mut kind = CoverKind::Empty;
    for mode in &report.modes {
        for a in &mode.assignments {
            if a.button_id == button_id {
                match a.kind {
                    AssignmentKind::Macro => kind = CoverKind::Macro,
                    AssignmentKind::Key if kind != CoverKind::Macro => kind = CoverKind::Key,
                    _ => {}
                }
            }
        }
    }
    kind
}

fn diagram_block(report: &AssignmentReport, l10n: &L10n, y: f32) -> String {
    let top = y;
    let box_w = (CONTENT_W - 16.0) / 2.0;
    let box_h = 280.0;

    let mut s = String::new();
    s.push_str(&draw_device_diagram(
        report,
        DeviceKind::Throttle,
        MARGIN,
        top,
        box_w,
        box_h,
        l10n.throttle(),
    ));
    s.push_str(&draw_device_diagram(
        report,
        DeviceKind::Stick,
        MARGIN + box_w + 16.0,
        top,
        box_w,
        box_h,
        l10n.stick(),
    ));
    s
}

fn draw_device_diagram(
    report: &AssignmentReport,
    device: DeviceKind,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    title: &str,
) -> String {
    let mut s = String::new();
    // Marco del panel.
    s.push_str(&svg_rect(x, y, w, h, "#ffffff", COLOR_NAVY, 1.2, 6.0));
    s.push_str(&svg_text(
        x + 8.0,
        y + 18.0,
        12.0,
        COLOR_NAVY,
        "bold",
        "start",
        title,
    ));

    let nodes = schematic::nodes_for(device);
    let labels = schematic::node_label_map();
    let clusters = schematic::directional_clusters_for(device);
    // Escala homóloga a la GUI (ancho de diseño 1180).
    let scale = w / 1180.0;
    let draw_top = y + 26.0;
    let draw_h = h - 34.0;

    let positions: std::collections::HashMap<&'static str, (f32, f32)> = nodes
        .iter()
        .map(|n| (n.id, (x + n.norm_x * w, draw_top + n.norm_y * draw_h)))
        .collect();

    // 1. Capa inferior: crucetas tenues conectando las 4 direcciones de cada HAT/POV.
    for cluster in clusters {
        if let (Some(&up), Some(&right), Some(&down), Some(&left)) = (
            positions.get(cluster.node_ids[0]),
            positions.get(cluster.node_ids[1]),
            positions.get(cluster.node_ids[2]),
            positions.get(cluster.node_ids[3]),
        ) {
            s.push_str(&svg_line(up.0, up.1, down.0, down.1, "#b8c4d9", 0.9));
            s.push_str(&svg_line(left.0, left.1, right.0, right.1, "#b8c4d9", 0.9));
        }
    }

    // 2. Capa media: nodos y etiquetas (solo número dentro en los grupos direccionales).
    for node in &nodes {
        let (cx, cy) = positions
            .get(node.id)
            .copied()
            .unwrap_or((x + node.norm_x * w, draw_top + node.norm_y * draw_h));
        let kind = cover_kind(report, node.id);
        let fill = kind.fill();
        let label = labels.get(node.id).map(String::as_str).unwrap_or("");

        if node.is_rect {
            let rw = (node.rect_w * scale).max(18.0);
            let rh = (node.rect_h * scale).max(12.0);
            s.push_str(&svg_rect(
                cx - rw / 2.0,
                cy - rh / 2.0,
                rw,
                rh,
                fill,
                COLOR_NAVY,
                1.0,
                2.0,
            ));
            s.push_str(&node_label(cx, cy + 4.0, 7.0, label));
        } else if let Some(prefix) = cluster_prefix_for(clusters, node.id) {
            let r = (node.radius * scale).clamp(6.0, 18.0);
            s.push_str(&svg_circle(cx, cy, r, fill, COLOR_NAVY, 1.0));
            let num = label.strip_prefix(prefix).unwrap_or(label);
            let (font_size, dy) = if num.len() > 1 {
                (5.8, 2.1)
            } else {
                (6.5, 2.3)
            };
            s.push_str(&svg_text(
                cx,
                cy + dy,
                font_size,
                kind.text_fill(),
                "bold",
                "middle",
                num,
            ));
        } else {
            let r = (node.radius * scale).clamp(6.0, 18.0);
            s.push_str(&svg_circle(cx, cy, r, fill, COLOR_NAVY, 1.0));
            if r >= 9.0 {
                s.push_str(&node_label(cx, cy + 3.0, 7.0, label));
            } else {
                s.push_str(&node_label(cx, cy + r + 8.0, 6.0, label));
            }
        }
    }

    // 3. Capa superior: letra identificadora (S / T) centrada en cada cruceta.
    for cluster in clusters {
        if let (Some(&up), Some(&right), Some(&down), Some(&left)) = (
            positions.get(cluster.node_ids[0]),
            positions.get(cluster.node_ids[1]),
            positions.get(cluster.node_ids[2]),
            positions.get(cluster.node_ids[3]),
        ) {
            let center_x = (up.0 + right.0 + down.0 + left.0) / 4.0;
            let center_y = (up.1 + right.1 + down.1 + left.1) / 4.0;
            s.push_str(&svg_text_halo(
                center_x,
                center_y + 2.3,
                6.5,
                COLOR_NAVY,
                "bold",
                "middle",
                cluster.prefix,
            ));
        }
    }
    s
}

fn cluster_prefix_for(
    clusters: &[schematic::DirectionalCluster],
    id: &str,
) -> Option<&'static str> {
    clusters
        .iter()
        .find(|c| c.node_ids.contains(&id))
        .map(|c| c.prefix)
}

/// Etiqueta numerada con halo blanco para legibilidad sobre rellenos de color.
fn node_label(cx: f32, cy: f32, size: f32, label: &str) -> String {
    svg_text_halo(cx, cy, size, COLOR_NAVY, "bold", "middle", label)
}

fn legend_block(l10n: &L10n, y: f32) -> String {
    let mut s = String::new();
    s.push_str(&svg_text(
        MARGIN,
        y + 14.0,
        11.0,
        COLOR_NAVY,
        "bold",
        "start",
        l10n.legend_title(),
    ));

    // 4 ítems en una retícula 2×2 con posiciones calculadas (sin descartar ninguno).
    let items = [
        (COLOR_NATIVE, l10n.legend_joy()),
        (COLOR_KEY, l10n.legend_key()),
        (COLOR_MACRO, l10n.legend_macro()),
        (COLOR_EMPTY, l10n.legend_empty()),
    ];
    let swatch_w = 14.0;
    let half_w = CONTENT_W / 2.0;
    let rows = [y + 28.0, y + 48.0];
    for (i, (color, text)) in items.iter().enumerate() {
        let col = i % 2;
        let row = i / 2;
        let x = MARGIN + col as f32 * half_w;
        let ry = rows[row];
        s.push_str(&svg_rect(
            x,
            ry - 9.0,
            swatch_w,
            swatch_w,
            color,
            COLOR_NAVY,
            0.8,
            2.0,
        ));
        s.push_str(&svg_text(
            x + swatch_w + 5.0,
            ry + 3.0,
            9.5,
            COLOR_TEXT,
            "normal",
            "start",
            text,
        ));
    }
    s
}

// ---------------------------------------------------------------------------
// Tablas
// ---------------------------------------------------------------------------

const CELL_PAD_X: f32 = 5.0;
const ROW_SINGLE_H: f32 = 18.0;
const ROW_DOUBLE_H: f32 = 28.0;
const ROW_LINE_STEP: f32 = 10.0;
const TABLE_CHAR_W: f32 = 5.2;

struct Col {
    x: f32,
    w: f32,
}

struct PreparedRow {
    cells: Vec<Vec<String>>,
    height: f32,
}

fn prepare_row(columns: &[Col], row: &[String], char_w: f32) -> PreparedRow {
    let mut cells = Vec::with_capacity(columns.len());
    let mut max_lines = 1usize;
    for (col, cell) in columns.iter().zip(row.iter()) {
        let wrapped = wrap_cell(cell, col.w, char_w);
        max_lines = max_lines.max(wrapped.len());
        cells.push(wrapped);
    }
    let height = if max_lines >= 2 {
        ROW_DOUBLE_H
    } else {
        ROW_SINGLE_H
    };
    PreparedRow { cells, height }
}

fn render_table(
    flow: &mut Flow,
    title: &str,
    title_rgb: Option<&str>,
    columns: &[Col],
    header: &[&str],
    rows: &[Vec<String>],
    char_w: f32,
) {
    let header_h = 20.0;
    let prepared: Vec<PreparedRow> = rows
        .iter()
        .map(|row| prepare_row(columns, row, char_w))
        .collect();
    let first_row_h = prepared.first().map(|r| r.height).unwrap_or(ROW_SINGLE_H);

    // Evita títulos huérfanos: asegura espacio para título + cabecera + 1ª fila.
    flow.ensure(header_h + header_h + first_row_h);
    flow.push(&table_title(flow.y, title, title_rgb), header_h);

    let page_bottom = PAGE_H - MARGIN - 20.0;
    let mut idx = 0usize;
    let mut first = true;
    while idx < prepared.len() {
        if !first {
            flow.new_page();
        }
        first = false;
        flow.push(&table_header_row(flow.y, columns, header, char_w), header_h);

        let mut placed_any = false;
        while idx < prepared.len() {
            let row = &prepared[idx];
            if placed_any && flow.y + row.height > page_bottom {
                break;
            }
            let ry = flow.y;
            flow.push(&table_data_row_prepared(ry, columns, row), row.height);
            idx += 1;
            placed_any = true;
        }
    }
}

fn table_title(y: f32, title: &str, title_rgb: Option<&str>) -> String {
    let mut s = String::new();
    if let Some(rgb) = title_rgb {
        s.push_str(&svg_rect(
            MARGIN,
            y + 2.0,
            12.0,
            12.0,
            rgb,
            COLOR_NAVY,
            0.8,
            2.0,
        ));
        s.push_str(&svg_text(
            MARGIN + 18.0,
            y + 13.0,
            13.0,
            COLOR_NAVY,
            "bold",
            "start",
            title,
        ));
    } else {
        s.push_str(&svg_text(
            MARGIN,
            y + 13.0,
            13.0,
            COLOR_NAVY,
            "bold",
            "start",
            title,
        ));
    }
    s
}

fn table_header_row(y: f32, columns: &[Col], header: &[&str], char_w: f32) -> String {
    let h = 20.0;
    let mut s = String::new();
    for col in columns {
        s.push_str(&svg_rect(
            col.x,
            y,
            col.w,
            h,
            COLOR_HEADER_BG,
            COLOR_HEADER_BG,
            0.0,
            0.0,
        ));
    }
    for (col, text) in columns.iter().zip(header.iter()) {
        let cell = truncate_to(text, col.w, char_w);
        s.push_str(&svg_text(
            col.x + 5.0,
            y + 14.0,
            10.5,
            "#ffffff",
            "bold",
            "start",
            &cell,
        ));
    }
    s
}

fn table_data_row(y: f32, columns: &[Col], row: &[String], char_w: f32) -> String {
    let prepared = prepare_row(columns, row, char_w);
    table_data_row_prepared(y, columns, &prepared)
}

fn table_data_row_prepared(y: f32, columns: &[Col], row: &PreparedRow) -> String {
    let h = row.height;
    let mut s = String::new();
    // Línea de separación sutil.
    s.push_str(&svg_line(
        MARGIN,
        y + h,
        MARGIN + CONTENT_W,
        y + h,
        "#c9c9c9",
        0.6,
    ));
    let base_y = if h <= ROW_SINGLE_H {
        y + 12.0
    } else {
        y + 11.5
    };
    for (col, lines) in columns.iter().zip(row.cells.iter()) {
        let first = lines.first().map(String::as_str).unwrap_or("");
        let second = lines.get(1).map(String::as_str).unwrap_or("");
        s.push_str(&svg_text(
            col.x + CELL_PAD_X,
            base_y,
            8.5,
            COLOR_TEXT,
            "normal",
            "start",
            first,
        ));
        if !second.is_empty() {
            s.push_str(&svg_text(
                col.x + CELL_PAD_X,
                base_y + ROW_LINE_STEP,
                8.5,
                COLOR_MUTED,
                "normal",
                "start",
                second,
            ));
        }
    }
    s
}

fn truncate_chars_with_ellipsis(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = text.chars().take(keep).collect();
    out.push('…');
    out
}

/// Ajusta un texto a una celda: recorta al ancho útil y admite como máximo 2 líneas con `…`.
fn wrap_cell(text: &str, width: f32, char_w: f32) -> Vec<String> {
    let usable_w = (width - 2.0 * CELL_PAD_X).max(20.0);
    let max_chars = (usable_w / char_w).floor().max(6.0) as usize;
    let mut lines = wrap_text(text, max_chars);
    let overflowed = lines.len() > 2;
    if overflowed {
        lines.truncate(2);
    }
    for line in &mut lines {
        if line.chars().count() > max_chars {
            *line = truncate_chars_with_ellipsis(line, max_chars);
        }
    }
    if overflowed {
        if let Some(last) = lines.last_mut() {
            if !last.ends_with('…') {
                if last.chars().count() >= max_chars {
                    *last = truncate_chars_with_ellipsis(last, max_chars);
                } else {
                    last.push('…');
                }
            }
        }
    }
    lines
}

fn truncate_to(text: &str, width: f32, char_w: f32) -> String {
    let usable_w = (width - 2.0 * CELL_PAD_X).max(20.0);
    let max_chars = (usable_w / char_w).floor().max(4.0) as usize;
    truncate_chars_with_ellipsis(text, max_chars)
}

// ---------------------------------------------------------------------------
// Tablas concretas
// ---------------------------------------------------------------------------

fn native_table_columns() -> Vec<Col> {
    vec![
        Col { x: MARGIN, w: 40.0 },
        Col {
            x: MARGIN + 40.0,
            w: 160.0,
        },
        Col {
            x: MARGIN + 200.0,
            w: 490.0,
        },
        Col {
            x: MARGIN + 690.0,
            w: 96.0,
        },
    ]
}

fn mode_table_columns() -> Vec<Col> {
    vec![
        Col { x: MARGIN, w: 44.0 },
        Col {
            x: MARGIN + 44.0,
            w: 160.0,
        },
        Col {
            x: MARGIN + 204.0,
            w: 250.0,
        },
        Col {
            x: MARGIN + 454.0,
            w: 236.0,
        },
        Col {
            x: MARGIN + 690.0,
            w: 96.0,
        },
    ]
}

fn format_button_cell(button_id: &str, label: &str, style: ButtonLabelStyle) -> String {
    match style {
        ButtonLabelStyle::Friendly => label.to_string(),
        ButtonLabelStyle::TechnicalId => button_id.to_string(),
    }
}

fn render_native_table(report: &AssignmentReport, l10n: &L10n, flow: &mut Flow) {
    let header = [
        l10n.col_node(),
        l10n.col_button(),
        l10n.col_actions(),
        l10n.col_type(),
    ];
    let columns = native_table_columns();
    let rows: Vec<Vec<String>> = report
        .native
        .iter()
        .map(|n| {
            vec![
                n.node.clone().unwrap_or_else(|| "—".to_string()),
                format_button_cell(&n.button_id, &n.label, report.button_labels),
                if n.actions.is_empty() {
                    l10n.empty_output().to_string()
                } else {
                    n.actions.join(", ")
                },
                AssignmentKind::Joy.code().to_string(),
            ]
        })
        .collect();

    // Si no hay nativos, se muestra una fila informativa.
    if rows.is_empty() {
        flow.push(&table_title(flow.y, l10n.native_title(), None), 24.0);
        let cols = native_table_columns();
        flow.push(
            &table_data_row(
                flow.y,
                &cols,
                &[
                    String::new(),
                    String::new(),
                    l10n.empty_output().to_string(),
                    String::new(),
                ],
                TABLE_CHAR_W,
            ),
            ROW_SINGLE_H,
        );
        return;
    }

    flow.ensure(24.0);
    render_table(
        flow,
        l10n.native_title(),
        None,
        &columns,
        &header,
        &rows,
        TABLE_CHAR_W,
    );
}

fn render_mode_page(
    mode: &crate::model::ModeInfo,
    button_labels: ButtonLabelStyle,
    l10n: &L10n,
    flow: &mut Flow,
) {
    let header = [
        l10n.col_node(),
        l10n.col_button(),
        l10n.col_name(),
        l10n.col_output(),
        l10n.col_type(),
    ];
    let columns = mode_table_columns();
    let title = format!("{} {}", l10n.mode_title(), mode.name);
    let rows: Vec<Vec<String>> = mode
        .assignments
        .iter()
        .map(|a| {
            vec![
                a.node.clone().unwrap_or_else(|| "—".to_string()),
                format_button_cell(&a.button_id, &a.label, button_labels),
                a.name.clone(),
                if a.output.is_empty() {
                    l10n.empty_output().to_string()
                } else {
                    a.output.clone()
                },
                a.kind.code().to_string(),
            ]
        })
        .collect();

    if rows.is_empty() {
        flow.push(&table_title(flow.y, &title, mode.rgb.as_deref()), 24.0);
        flow.push(
            &table_data_row(
                flow.y,
                &columns,
                &[
                    String::new(),
                    String::new(),
                    String::new(),
                    l10n.empty_output().to_string(),
                    String::new(),
                ],
                TABLE_CHAR_W,
            ),
            ROW_SINGLE_H,
        );
        return;
    }

    render_table(
        flow,
        &title,
        mode.rgb.as_deref(),
        &columns,
        &header,
        &rows,
        TABLE_CHAR_W,
    );
}

fn notes_block_height(report: &AssignmentReport) -> f32 {
    if report.notes.is_empty() {
        0.0
    } else {
        18.0 + (report.notes.len().saturating_sub(1) as f32) * 12.0 + 6.0
    }
}

fn notes_block(report: &AssignmentReport, y: f32) -> String {
    let mut s = String::new();
    let mut yy = y + 18.0;
    for note in &report.notes {
        s.push_str(&svg_text(
            MARGIN + 10.0,
            yy,
            8.5,
            COLOR_MUTED,
            "normal",
            "start",
            note,
        ));
        yy += 12.0;
    }
    s
}

// ---------------------------------------------------------------------------
// Escritura de archivos
// ---------------------------------------------------------------------------

/// Resuelve la lista de rutas de salida según el número de páginas.
fn page_paths(output: &Path, pages: usize, ext: &str) -> Vec<PathBuf> {
    if pages <= 1 {
        return vec![output.to_path_buf()];
    }
    let parent = output.parent().unwrap_or_else(|| Path::new("."));
    let stem = output
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("report");
    (1..=pages)
        .map(|i| parent.join(format!("{stem}-p{i}.{ext}")))
        .collect()
}

fn write_svg_pages(pages: &[ReportPage], output: &Path) -> Result<Vec<PathBuf>, ReportError> {
    let paths = page_paths(output, pages.len(), "svg");
    for (page, path) in pages.iter().zip(paths.iter()) {
        std::fs::write(path, page.svg.as_bytes())?;
    }
    Ok(paths)
}

fn write_png_pages(pages: &[ReportPage], output: &Path) -> Result<Vec<PathBuf>, ReportError> {
    let paths = page_paths(output, pages.len(), "png");
    for (page, path) in pages.iter().zip(paths.iter()) {
        let png = rasterize_svg(&page.svg, 3.0)?;
        std::fs::write(path, png)?;
    }
    Ok(paths)
}

fn write_pdf(pages: &[ReportPage], output: &Path) -> Result<Vec<PathBuf>, ReportError> {
    let mut doc = printpdf::PdfDocument::new("x56 HOTAS assignment report");
    for page in pages {
        let (rgb, w, h) = rasterize_rgb(&page.svg, 3.0)?;
        let image = printpdf::RawImage {
            pixels: printpdf::RawImageData::U8(rgb),
            width: w,
            height: h,
            data_format: printpdf::RawImageFormat::RGB8,
            tag: Vec::new(),
        };
        let id = doc.add_image(&image);
        // 1 px == 1 pt a 72 dpi; se escala por 1/scale para rellenar la página exacta.
        let ops = vec![printpdf::Op::UseXobject {
            id,
            transform: printpdf::XObjectTransform {
                dpi: Some(72.0),
                scale_x: Some(1.0 / 3.0),
                scale_y: Some(1.0 / 3.0),
                translate_x: Some(printpdf::Pt(0.0)),
                translate_y: Some(printpdf::Pt(0.0)),
                ..Default::default()
            },
        }];
        doc.pages.push(printpdf::PdfPage::new(
            printpdf::Mm(PAGE_W * 0.352_778),
            printpdf::Mm(PAGE_H * 0.352_778),
            ops,
        ));
    }
    let mut warnings = Vec::new();
    let bytes = doc.save(&printpdf::PdfSaveOptions::default(), &mut warnings);
    std::fs::write(output, bytes)?;
    Ok(vec![output.to_path_buf()])
}

/// Rasteriza un SVG a PNG (bytes) con un factor de escala dado.
fn rasterize_svg(svg: &str, scale: f32) -> Result<Vec<u8>, ReportError> {
    let (pixmap, _w, _h) = rasterize_pixmap(svg, scale)?;
    pixmap
        .encode_png()
        .map_err(|e| ReportError::Png(e.to_string()))
}

/// Rasteriza un SVG a un buffer RGB8 (sin alfa) con factor de escala.
fn rasterize_rgb(svg: &str, scale: f32) -> Result<(Vec<u8>, usize, usize), ReportError> {
    let (pixmap, w, h) = rasterize_pixmap(svg, scale)?;
    let mut rgb = Vec::with_capacity(w * h * 3);
    for px in pixmap.data().as_chunks::<4>().0 {
        rgb.push(px[0]);
        rgb.push(px[1]);
        rgb.push(px[2]);
    }
    Ok((rgb, w, h))
}

fn rasterize_pixmap(
    svg: &str,
    scale: f32,
) -> Result<(resvg::tiny_skia::Pixmap, usize, usize), ReportError> {
    let opt = resvg::usvg::Options::default();
    let font_resolver = resvg::usvg::FontdbResolver::system();
    let resolvers = resvg::usvg::Resolvers {
        font: &font_resolver,
        ..Default::default()
    };
    let tree = resvg::usvg::Tree::from_str(svg, &opt, &resolvers)
        .map_err(|e| ReportError::Svg(e.to_string()))?;
    let size = tree.size();
    let w = (size.width() * scale).ceil().max(1.0) as u32;
    let h = (size.height() * scale).ceil().max(1.0) as u32;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(w, h)
        .ok_or_else(|| ReportError::Png("dimensiones de píxeles no válidas".to_string()))?;
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    Ok((pixmap, w as usize, h as usize))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::build_report;
    use crate::ReportOptions;
    use x56_core::{BindingMode, CommandCell, FullProfile, ModeSlot, ProgrammingProfile};

    fn sample() -> FullProfile {
        let mut profile = FullProfile::new("Perfil de prueba");
        profile.target_game = Some("elite_dangerous".to_string());
        let mut prog = ProgrammingProfile::default();
        prog.set_binding_mode("thr_sw_3", BindingMode::Joystick);
        let mut native = CommandCell {
            button_id: "thr_sw_3".to_string(),
            name: "Tren de aterrizaje".to_string(),
            ..Default::default()
        };
        native.set_actions_for_game("elite_dangerous", vec!["LandingGearToggle".to_string()]);
        for mode in ModeSlot::ALL {
            prog.set_cell(mode, native.clone());
        }
        prog.set_cell(
            ModeSlot::M1,
            CommandCell {
                button_id: "stick_trigger".to_string(),
                name: "Disparo".to_string(),
                keys: vec!["L".to_string()],
                ..Default::default()
            },
        );
        profile.programming = Some(prog);
        profile
    }

    #[test]
    fn svg_contains_profile_action_and_key() {
        let profile = sample();
        let report = build_report(&profile, &ReportOptions::default()).unwrap();
        let pages = render(&report);
        assert!(!pages.is_empty());
        let all: String = pages.iter().map(|p| p.svg.clone()).collect();
        assert!(all.contains("Perfil de prueba"));
        assert!(all.contains("LandingGearToggle"));
        assert!(
            all.contains(">L<") || all.contains(">L "),
            "debe contener la tecla L"
        );
    }

    #[test]
    fn pdf_has_header_and_nonzero_size() {
        let profile = sample();
        let report = build_report(&profile, &ReportOptions::default()).unwrap();
        let pages = render(&report);
        let dir = std::env::temp_dir().join(format!("x56_report_pdf_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("reporte.pdf");
        write_pdf(&pages, &out).unwrap();
        let bytes = std::fs::read(&out).unwrap();
        assert!(bytes.starts_with(b"%PDF"), "debe empezar con %PDF");
        assert!(bytes.len() > 1000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn png_has_signature_and_dimensions() {
        let profile = sample();
        let report = build_report(&profile, &ReportOptions::default()).unwrap();
        let pages = render(&report);
        assert!(pages.len() > 1, "el perfil de prueba genera varias páginas");
        let dir = std::env::temp_dir().join(format!("x56_report_png_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("reporte.png");
        write_png_pages(&pages, &out).unwrap();
        let bytes = std::fs::read(dir.join("reporte-p1.png")).unwrap();
        assert_eq!(&bytes[0..8], b"\x89PNG\r\n\x1a\n");
        // Ancho/alto en el IHDR (bytes 16..24).
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        assert!(w > 0 && h > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn extract_text_x(svg: &str, exact_text: &str) -> f32 {
        let needle = format!(">{exact_text}</text>");
        let end = svg
            .find(&needle)
            .unwrap_or_else(|| panic!("no se encontró el texto '{exact_text}' en el SVG"));
        let start = svg[..end]
            .rfind("<text ")
            .expect("el texto debe estar dentro de un elemento <text>");
        let tag = &svg[start..end];
        let x_attr = tag
            .find("x=\"")
            .expect("el elemento <text> debe tener atributo x");
        let after = &tag[x_attr + 3..];
        let quote_end = after.find('"').expect("atributo x sin cierre");
        after[..quote_end]
            .parse::<f32>()
            .expect("el atributo x debe ser f32")
    }

    #[test]
    fn throttle_diagram_is_left_of_stick() {
        let profile = sample();

        let report_es = build_report(&profile, &ReportOptions::default()).unwrap();
        let pages_es = render(&report_es);
        let cover_es = &pages_es[0].svg;
        let throttle_x_es = extract_text_x(cover_es, "Acelerador (Throttle)");
        let stick_x_es = extract_text_x(cover_es, "Palanca (Stick)");
        assert!(
            throttle_x_es < stick_x_es,
            "Throttle ({throttle_x_es}) debe ir a la izquierda de Stick ({stick_x_es})"
        );
        assert!((throttle_x_es - (MARGIN + 8.0)).abs() < 0.1);
        assert!(stick_x_es > PAGE_W / 2.0);

        let opts_en = ReportOptions {
            language: crate::ReportLanguage::En,
            ..Default::default()
        };
        let report_en = build_report(&profile, &opts_en).unwrap();
        let pages_en = render(&report_en);
        let cover_en = &pages_en[0].svg;
        let throttle_x_en = extract_text_x(cover_en, "Throttle");
        let stick_x_en = extract_text_x(cover_en, "Stick");
        assert!(
            throttle_x_en < stick_x_en,
            "Throttle ({throttle_x_en}) debe ir a la izquierda de Stick ({stick_x_en})"
        );
        assert!((throttle_x_en - (MARGIN + 8.0)).abs() < 0.1);
        assert!(stick_x_en > PAGE_W / 2.0);
    }

    #[test]
    fn button_labels_friendly_respects_language() {
        let profile = sample();

        let report_es = build_report(&profile, &ReportOptions::default()).unwrap();
        let pages_es: String = render(&report_es).into_iter().map(|p| p.svg).collect();
        assert!(pages_es.contains("Switch 3 arriba"));
        assert!(pages_es.contains("Gatillo principal"));
        assert!(!pages_es.contains("thr_sw_3"));
        assert!(!pages_es.contains("stick_trigger"));

        let opts_en = ReportOptions {
            language: crate::ReportLanguage::En,
            ..Default::default()
        };
        let report_en = build_report(&profile, &opts_en).unwrap();
        let pages_en: String = render(&report_en).into_iter().map(|p| p.svg).collect();
        assert!(pages_en.contains("Switch 3 up"));
        assert!(pages_en.contains("Primary trigger"));
        assert!(!pages_en.contains("Switch 3 arriba"));
        assert!(!pages_en.contains("Gatillo principal"));
        assert!(!pages_en.contains("thr_sw_3"));
        assert!(!pages_en.contains("stick_trigger"));
    }

    #[test]
    fn button_labels_technical_id_renders_raw_ids() {
        let profile = sample();
        let opts = ReportOptions {
            button_labels: ButtonLabelStyle::TechnicalId,
            ..Default::default()
        };
        let report = build_report(&profile, &opts).unwrap();
        let pages: String = render(&report).into_iter().map(|p| p.svg).collect();
        assert!(pages.contains("thr_sw_3"));
        assert!(pages.contains("stick_trigger"));
        assert!(!pages.contains("Switch 3 arriba"));
        assert!(!pages.contains("Gatillo principal"));
    }

    fn extract_text_y_containing(svg: &str, needle: &str) -> f32 {
        let pos = svg
            .find(needle)
            .unwrap_or_else(|| panic!("no se encontró '{needle}' en el SVG"));
        let start = svg[..pos]
            .rfind("<text ")
            .expect("el fragmento debe estar dentro de un <text>");
        let tag_end = svg[start..]
            .find('>')
            .map(|rel| start + rel)
            .expect("<text> sin cierre '>'");
        let tag = &svg[start..tag_end];
        let y_attr = tag.find("y=\"").expect("<text> debe tener atributo y");
        let after = &tag[y_attr + 3..];
        let quote_end = after.find('"').expect("atributo y sin cierre");
        after[..quote_end]
            .parse::<f32>()
            .expect("el atributo y debe ser f32")
    }

    fn extract_line_y_positions(svg: &str) -> Vec<f32> {
        let mut ys = Vec::new();
        let mut rest = svg;
        while let Some(idx) = rest.find("<line ") {
            let after_line = &rest[idx..];
            let end = after_line.find("/>").unwrap_or(after_line.len());
            let tag = &after_line[..end];
            if let Some(y1_idx) = tag.find("y1=\"") {
                let val_start = &tag[y1_idx + 4..];
                if let Some(q) = val_start.find('"') {
                    if let Ok(y) = val_start[..q].parse::<f32>() {
                        ys.push(y);
                    }
                }
            }
            rest = &after_line[end..];
        }
        ys
    }

    #[test]
    fn wrap_cell_limits_to_two_lines_and_handles_utf8_safely() {
        let text =
            "Ctrl + Shift + A (50 ms) → Alt + B (120 ms) → Acción larga con tilde y flecha → F12";
        let width = 120.0;
        let usable_w = (width - 2.0 * CELL_PAD_X).max(20.0);
        let max_chars = (usable_w / TABLE_CHAR_W).floor().max(6.0) as usize;
        let lines = wrap_cell(text, width, TABLE_CHAR_W);
        assert_eq!(lines.len(), 2);
        assert!(lines[1].ends_with('…'));
        for line in &lines {
            assert!(
                line.chars().count() <= max_chars,
                "línea '{}' excede {} caracteres",
                line,
                max_chars
            );
        }
    }

    #[test]
    fn multiline_macro_row_expands_without_overlapping_divider() {
        let mut profile = sample();
        let prog = profile.programming.as_mut().unwrap();
        let steps: Vec<x56_core::MacroStep> = ["1", "2", "3", "4", "5", "6", "7", "8", "9", "0"]
            .into_iter()
            .map(|k| x56_core::MacroStep {
                keys: vec!["Ctrl".to_string(), k.to_string()],
                delay_ms: 120,
            })
            .collect();
        prog.set_cell(
            ModeSlot::M1,
            CommandCell {
                button_id: "thr_sw_11".to_string(),
                name: "Secuencia extensa".to_string(),
                steps,
                ..Default::default()
            },
        );

        let report = build_report(&profile, &ReportOptions::default()).unwrap();
        let pages = render(&report);
        // Página 0: portada, página 1: nativos, página 2: Modo 1.
        let m1_svg = &pages[2].svg;
        let line_ys = extract_line_y_positions(m1_svg);
        assert_eq!(line_ys.len(), 2, "M1 debe tener 2 filas");
        assert!(
            (line_ys[1] - line_ys[0] - ROW_DOUBLE_H).abs() < 0.1,
            "la fila macro debe medir {} pt (divisores {:?})",
            ROW_DOUBLE_H,
            line_ys
        );
        let truncated_y = extract_text_y_containing(m1_svg, "…");
        assert!(
            line_ys[1] - truncated_y >= 5.0,
            "la 2ª línea ({truncated_y}) debe quedar al menos 5 pt sobre el divisor ({})",
            line_ys[1]
        );
    }

    #[test]
    fn notes_block_has_clearance_below_last_table_row() {
        let profile = sample();
        let report = build_report(&profile, &ReportOptions::default()).unwrap();
        let pages = render(&report);
        let last_svg = &pages.last().unwrap().svg;
        let last_line_y = extract_line_y_positions(last_svg)
            .into_iter()
            .reduce(f32::max)
            .expect("la última página debe tener al menos una línea de tabla");
        let note_y = extract_text_y_containing(last_svg, "Los botones nativos se declaran");
        assert!(
            note_y - last_line_y >= 16.0,
            "la primera nota ({note_y}) está demasiado cerca de la última línea ({last_line_y})"
        );
    }

    fn extract_svg_attr(tag: &str, attr: &str) -> f32 {
        let pat = format!("{attr}=\"");
        let idx = tag
            .find(&pat)
            .unwrap_or_else(|| panic!("falta atributo {attr} en '{tag}'"));
        let after = &tag[idx + pat.len()..];
        let end = after.find('"').expect("atributo sin cierre");
        after[..end].parse::<f32>().expect("atributo numérico")
    }

    fn extract_text_xy_exact(svg: &str, exact_text: &str) -> (f32, f32) {
        let needle = format!(">{exact_text}</text>");
        let pos = svg
            .find(&needle)
            .unwrap_or_else(|| panic!("no se encontró '{exact_text}'"));
        let start = svg[..pos].rfind("<text ").expect("dentro de <text>");
        let tag = &svg[start..pos];
        (extract_svg_attr(tag, "x"), extract_svg_attr(tag, "y"))
    }

    fn has_circle_near(svg: &str, target_x: f32, target_y: f32) -> bool {
        let mut rest = svg;
        while let Some(idx) = rest.find("<circle ") {
            let after = &rest[idx..];
            let end = after.find("/>").unwrap_or(after.len());
            let tag = &after[..end];
            let cx = extract_svg_attr(tag, "cx");
            let cy = extract_svg_attr(tag, "cy");
            if (cx - target_x).abs() < 0.5 && (target_y - cy).abs() < 3.0 {
                return true;
            }
            rest = &after[end..];
        }
        false
    }

    #[test]
    fn directional_clusters_render_center_prefix_and_inner_numbers() {
        let profile = sample();
        let report = build_report(&profile, &ReportOptions::default()).unwrap();
        let pages = render(&report);
        let cover = &pages[0].svg;

        assert_eq!(cover.matches(">S</text>").count(), 3);
        assert_eq!(cover.matches(">T</text>").count(), 2);

        for num in [1, 2, 3, 4, 6, 7, 8, 9, 11, 12, 13, 14, 15, 16, 17, 18, 19] {
            let needle = format!(">{num}</text>");
            assert!(cover.contains(&needle), "falta número interior {num}");
        }

        for old_label in ["S1", "S6", "S11", "T12", "T16"] {
            let needle = format!(">{old_label}</text>");
            assert!(
                !cover.contains(&needle),
                "no debe aparecer la etiqueta compuesta {old_label} en la portada"
            );
        }

        // Nodos no direccionales mantienen su prefijo + número.
        assert!(cover.contains(">S5</text>"));
        assert!(cover.contains(">T1</text>"));

        // Los números únicos de direccionales están centrados dentro de su círculo.
        for unique_num in ["1", "15"] {
            let (tx, ty) = extract_text_xy_exact(cover, unique_num);
            assert!(
                has_circle_near(cover, tx, ty),
                "la etiqueta '{unique_num}' en ({tx}, {ty}) no está dentro de su círculo"
            );
        }
    }

    #[test]
    fn footer_centers_profile_and_places_page_number_on_bottom_right_border() {
        let mut profile = sample();
        profile.name = "Elite & Dangerous (Híbrido)".to_string();
        let report = build_report(&profile, &ReportOptions::default()).unwrap();
        let pages = render(&report);
        let cover = &pages[0].svg;

        // El borde es sólido continuo (sin punteado).
        assert!(!cover.contains("stroke-dasharray"));
        // No se duplica el escape XML ni se muestra "Página".
        assert!(!cover.contains("&amp;amp;"));
        assert!(!cover.contains("Página "));

        let expected_y = PAGE_H - 14.0 + 3.1;
        let (title_x, title_y) = extract_text_xy_exact(cover, "Elite &amp; Dangerous (Híbrido)");
        assert!(
            (title_x - PAGE_W / 2.0).abs() < 0.2,
            "título del footer debe estar centrado ({title_x})"
        );
        assert!(
            (title_y - expected_y).abs() < 0.2,
            "título del footer debe alinearse sobre el borde inferior ({title_y})"
        );

        let page_text = format!("1/{}", pages.len());
        let (page_x, page_y) = extract_text_xy_exact(cover, &page_text);
        assert!(
            page_x > PAGE_W - 100.0 && page_x < PAGE_W - 14.0,
            "número de página debe ir en esquina inferior derecha ({page_x})"
        );
        assert!(
            (page_y - expected_y).abs() < 0.2,
            "número de página debe alinearse sobre el borde inferior ({page_y})"
        );

        // Hay exactamente dos máscaras blancas sobre el borde inferior (y = 574.5).
        let mask_needle = "y=\"574.5\"";
        assert_eq!(cover.matches(mask_needle).count(), 2);
    }
}
