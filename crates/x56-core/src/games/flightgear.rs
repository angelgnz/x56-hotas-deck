//! Adaptador de FlightGear (`<PropertyList>` joystick/keyboard XML) para `x56linux`.
//!
//! Soporta autodetección en `$HOME/.fgfs/Input/{Joysticks,Keyboard}` y `X56_FG_DIR`,
//! identificación de unidad Stick/Throttle desde `<name>`, parser y parcheador XML sin pérdidas
//! para `<PropertyList>`, auditoría de conflictos de Interfaz 0 (`<button n="0..">`),
//! importación hacia TOML y exportación/inyección con copia de seguridad `.bak`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use x56_hid::DeviceKind;

use crate::buttons::{catalog_for_device, BindingMode, CommandCell, ModeSlot};
use crate::profile::FullProfile;

use super::common::{
    atomic_write_file, backup_file_if_exists, dedup_canonical_dirs, detect_x56_device_kind,
    sanitize_file_stem, scancode_to_x56_key, x56_key_to_scancode,
};
use super::elite::ImportMode;
use super::xml::{
    direct_children, find_root_element, replace_or_insert_attr, xml_escape_text, xml_unescape, Span,
};
use super::{
    ActionMismatch, CellActionLink, GameAdapter, GameAuditReport, GameBindingFile,
    GameCapabilities, GameDescriptor, GameError, GameExportOptions, GameExportReport, GameId,
    GameImportOptions, GameImportReport, GameInstallation, Interface0Conflict, MissingKeyIssue,
    NativeHoldInfo,
};

/// Plantilla integrada de FlightGear (`examples/X56DeckFlightGear.xml`).
pub const BUILTIN_FG_TEMPLATE_XML: &str =
    include_str!("../../../../examples/X56DeckFlightGear.xml");

const FG_GAME_SLUG: &str = "flightgear";

// ---------------------------------------------------------------------------
// Autodetección Linux Nativo (~/.fgfs)
// ---------------------------------------------------------------------------

/// Detecta carpetas de configuración de entrada de FlightGear (`X56_FG_DIR` y `~/.fgfs/Input/*`).
///
/// Prioriza `Input/Keyboard` frente a `Input/Joysticks` y evita duplicar el directorio padre
/// `Input/` cuando ya existe alguno de sus subdirectorios estándar.
pub fn detect_fg_installations() -> Vec<GameInstallation> {
    let custom_dir = std::env::var("X56_FG_DIR")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let home_dir = std::env::var("HOME").ok().map(PathBuf::from);
    detect_fg_installations_from(custom_dir.as_deref(), home_dir.as_deref())
}

fn detect_fg_installations_from(
    custom_dir: Option<&Path>,
    home_dir: Option<&Path>,
) -> Vec<GameInstallation> {
    let mut candidate_dirs: Vec<(PathBuf, String)> = Vec::new();

    if let Some(dir) = custom_dir {
        candidate_dirs.push((dir.to_path_buf(), "Custom".to_string()));
    }

    if let Some(home) = home_dir {
        let fgfs_input = home.join(".fgfs").join("Input");
        let keyboard_dir = fgfs_input.join("Keyboard");
        let joysticks_dir = fgfs_input.join("Joysticks");
        let has_keyboard = keyboard_dir.is_dir();
        let has_joysticks = joysticks_dir.is_dir();

        if has_keyboard {
            candidate_dirs.push((keyboard_dir, "Linux Nativo".to_string()));
        }
        if has_joysticks {
            candidate_dirs.push((joysticks_dir, "Linux Nativo".to_string()));
        }
        if !has_keyboard && !has_joysticks && fgfs_input.is_dir() {
            candidate_dirs.push((fgfs_input, "Linux Nativo".to_string()));
        }
    }

    let mut installations = Vec::new();
    for (dir, runtime_tag) in dedup_canonical_dirs(candidate_dirs) {
        if let Ok(inst) = inspect_fg_dir(&dir, &runtime_tag) {
            installations.push(inst);
        }
    }
    installations
}

fn collect_fg_xml_paths(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), GameError> {
    let entries = fs::read_dir(dir).map_err(|source| GameError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.contains(".bak") {
            continue;
        }
        if path.is_file() && name.to_ascii_lowercase().ends_with(".xml") {
            out.push(path);
        } else if path.is_dir() && (name == "Joysticks" || name == "Keyboard") {
            let _ = collect_fg_xml_paths(&path, out);
        }
    }
    Ok(())
}

/// Inspecciona una carpeta de configuración XML de FlightGear.
pub fn inspect_fg_dir(dir: &Path, runtime_tag: &str) -> Result<GameInstallation, GameError> {
    if !dir.is_dir() {
        return Err(GameError::ConfigDirNotFound(GameId::FlightGear));
    }

    let mut xml_paths = Vec::new();
    collect_fg_xml_paths(dir, &mut xml_paths)?;
    xml_paths.sort();

    let mut files = Vec::new();
    let mut warnings = Vec::new();
    let mut active_file: Option<PathBuf> = None;

    for path in xml_paths {
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        match fs::read_to_string(&path) {
            Ok(xml) => match FlightGearDocument::parse(&xml) {
                Ok(doc) => {
                    let label = if !doc.device_names.is_empty() {
                        doc.device_names[0].clone()
                    } else {
                        file_name.trim_end_matches(".xml").to_string()
                    };
                    let is_x56 = label.to_ascii_lowercase().contains("x-56")
                        || label.to_ascii_lowercase().contains("x56")
                        || file_name.to_ascii_lowercase().contains("x56");
                    files.push(GameBindingFile {
                        path: path.clone(),
                        file_name,
                        label,
                        version_label: None,
                        is_active: is_x56,
                    });
                }
                Err(err) => {
                    warnings.push(format!("skipped '{file_name}': {err}"));
                }
            },
            Err(err) => {
                warnings.push(format!("cannot read '{file_name}': {err}"));
            }
        }
    }

    if let Some(idx) = files.iter().position(|f| f.is_active) {
        for (i, f) in files.iter_mut().enumerate() {
            f.is_active = i == idx;
        }
        active_file = Some(files[idx].path.clone());
    } else if let Some(first) = files.first_mut() {
        first.is_active = true;
        active_file = Some(first.path.clone());
    }

    Ok(GameInstallation {
        game: GameId::FlightGear,
        config_dir: dir.to_path_buf(),
        runtime_tag: runtime_tag.to_string(),
        active_file,
        files,
        sub_targets: Vec::new(),
        warnings,
    })
}

// ---------------------------------------------------------------------------
// Traducción de teclas FlightGear (<key n="..."> + <mod-*>) <-> x56linux
// ---------------------------------------------------------------------------

/// Acorde de teclado de FlightGear con modificadores `<mod-ctrl>`, `<mod-shift>`, `<mod-alt>`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FgKeyChord {
    pub key: String,
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

impl FgKeyChord {
    pub fn new(key: impl Into<String>, ctrl: bool, shift: bool, alt: bool) -> Self {
        Self {
            key: key.into(),
            ctrl,
            shift,
            alt,
        }
    }

    pub fn from_x56_keys(keys: &[String]) -> Result<Self, GameError> {
        if keys.is_empty() {
            return Err(GameError::InvalidInput(
                "cannot convert empty key chord for FlightGear".into(),
            ));
        }

        let mut ctrl = false;
        let mut shift = false;
        let mut alt = false;
        let mut primary: Option<String> = None;

        for raw in keys {
            let Some(code) = x56_key_to_scancode(raw) else {
                return Err(GameError::InvalidInput(format!(
                    "unsupported FlightGear key '{raw}'"
                )));
            };
            let Some(canon) = scancode_to_x56_key(code) else {
                return Err(GameError::InvalidInput(format!(
                    "unsupported FlightGear key '{raw}'"
                )));
            };
            match canon {
                "LCtrl" | "RCtrl" => ctrl = true,
                "LShift" | "RShift" => shift = true,
                "LAlt" | "RAlt" => alt = true,
                other => {
                    primary = Some(other.to_string());
                }
            }
        }

        let key = primary.ok_or_else(|| {
            GameError::InvalidInput("key chord for FlightGear requires a non-modifier key".into())
        })?;
        Ok(Self {
            key,
            ctrl,
            shift,
            alt,
        })
    }

    pub fn to_fg_code_and_name(&self) -> Option<(u16, String)> {
        x56_to_fg_key(&self.key)
    }

    pub fn to_x56_keys(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.ctrl {
            out.push("LCtrl".to_string());
        }
        if self.alt {
            out.push("LAlt".to_string());
        }
        if self.shift {
            out.push("LShift".to_string());
        }
        out.push(self.key.clone());
        out
    }

    pub fn display_string(&self) -> String {
        self.to_x56_keys().join(" + ")
    }
}

fn canonical_x56_from_token(tok: &str) -> Option<String> {
    let trimmed = tok.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = match trimmed.to_ascii_lowercase().as_str() {
        "page-up" | "page_up" => "PAGEUP",
        "page-down" | "page_down" => "PAGEDOWN",
        "return" => "ENTER",
        "escape" => "ESC",
        "del" => "DELETE",
        "ins" => "INSERT",
        "kp_0" | "kp-0" => "KP0",
        "kp_1" | "kp-1" => "KP1",
        "kp_2" | "kp-2" => "KP2",
        "kp_3" | "kp-3" => "KP3",
        "kp_4" | "kp-4" => "KP4",
        "kp_5" | "kp-5" | "kp_begin" | "kp-begin" => "KP5",
        "kp_6" | "kp-6" => "KP6",
        "kp_7" | "kp-7" => "KP7",
        "kp_8" | "kp-8" => "KP8",
        "kp_9" | "kp-9" => "KP9",
        "kp_enter" | "kp-enter" => "KPENTER",
        "kp_add" | "kp-add" | "kp_plus" | "kp-plus" | "+" => "KPPLUS",
        "kp_subtract" | "kp-subtract" | "kp_minus" | "kp-minus" => "KPMINUS",
        "kp_multiply" | "kp-multiply" | "kp_asterisk" | "kp-asterisk" | "*" => "KPASTERISK",
        "kp_divide" | "kp-divide" | "kp_slash" | "kp-slash" => "KPSLASH",
        "kp_decimal" | "kp-decimal" | "kp_dot" | "kp-dot" => "KPDOT",
        _ => trimmed,
    };
    x56_key_to_scancode(normalized)
        .and_then(scancode_to_x56_key)
        .map(String::from)
}

fn x56_to_fg_key(canonical: &str) -> Option<(u16, String)> {
    let code_and_name = match canonical {
        "Esc" => (27, "Esc".to_string()),
        "Tab" => (9, "Tab".to_string()),
        "Enter" => (13, "Enter".to_string()),
        "Space" => (32, "Space".to_string()),
        "Backspace" => (8, "Backspace".to_string()),
        "Delete" => (127, "Delete".to_string()),
        "Pause" => (275, "Pause".to_string()),
        "F1" => (257, "F1".to_string()),
        "F2" => (258, "F2".to_string()),
        "F3" => (259, "F3".to_string()),
        "F4" => (260, "F4".to_string()),
        "F5" => (261, "F5".to_string()),
        "F6" => (262, "F6".to_string()),
        "F7" => (263, "F7".to_string()),
        "F8" => (264, "F8".to_string()),
        "F9" => (265, "F9".to_string()),
        "F10" => (266, "F10".to_string()),
        "F11" => (267, "F11".to_string()),
        "F12" => (268, "F12".to_string()),
        "Left" => (356, "Left".to_string()),
        "Up" => (357, "Up".to_string()),
        "Right" => (358, "Right".to_string()),
        "Down" => (359, "Down".to_string()),
        "PageUp" => (360, "PageUp".to_string()),
        "PageDown" => (361, "PageDown".to_string()),
        "Home" => (362, "Home".to_string()),
        "End" => (363, "End".to_string()),
        "Insert" => (364, "Insert".to_string()),
        "KP0" => (48, "KP0".to_string()),
        "KP1" => (49, "KP1".to_string()),
        "KP2" => (50, "KP2".to_string()),
        "KP3" => (51, "KP3".to_string()),
        "KP4" => (52, "KP4".to_string()),
        "KP5" => (53, "KP5".to_string()),
        "KP6" => (54, "KP6".to_string()),
        "KP7" => (55, "KP7".to_string()),
        "KP8" => (56, "KP8".to_string()),
        "KP9" => (57, "KP9".to_string()),
        "KPDot" => (46, "KPDot".to_string()),
        "KPEnter" => (13, "KPEnter".to_string()),
        "KPPlus" => (43, "KPPlus".to_string()),
        "KPMinus" => (45, "KPMinus".to_string()),
        "KPAsterisk" => (42, "KPAsterisk".to_string()),
        "KPSlash" => (47, "KPSlash".to_string()),
        other => {
            let mut chars = other.chars();
            let ch = chars.next()?;
            if chars.next().is_some() || !ch.is_ascii() {
                return None;
            }
            let lower = ch.to_ascii_lowercase();
            (lower as u16, lower.to_string())
        }
    };
    Some(code_and_name)
}

/// Decodifica un par `(n, <name>)` de FlightGear en un [`FgKeyChord`], respetando las
/// convenciones nativas de `keyboard.xml` (`n="1".."26"` -> `Ctrl+A..Z`, `n="65".."90"` ->
/// `Shift+A..Z`, `n="275"` -> `Pause`, `n="309"` / `KP*` -> numpad).
pub fn fg_key_to_chord(code: Option<u16>, fg_name: Option<&str>) -> Option<FgKeyChord> {
    let trimmed_name = fg_name.map(str::trim).filter(|s| !s.is_empty());

    // 1. Nombres explícitos con prefijo Ctrl-/Ctrl+ (p. ej. `Ctrl-A`, `Ctrl-H`, `Ctrl-I`, `Ctrl-M`, `Ctrl-S`).
    if let Some(name) = trimmed_name {
        let low = name.to_ascii_lowercase();
        if let Some(rest) = low
            .strip_prefix("ctrl-")
            .or_else(|| low.strip_prefix("ctrl+"))
        {
            if let Some(canon) = canonical_x56_from_token(rest) {
                return Some(FgKeyChord::new(canon, true, false, false));
            }
        }
    }

    // 2. Códigos de tecla de FlightGear con semántica de modificador o tecla especial unívoca.
    if let Some(c) = code {
        match c {
            275 => return Some(FgKeyChord::new("Pause", false, false, false)),
            309 => return Some(FgKeyChord::new("KP5", false, false, false)),
            // Ctrl+A..Z (excluye Backspace=8, Tab=9, Enter=13 salvo que `<name>` indicara Ctrl-H/I/M arriba).
            1..=7 | 10..=12 | 14..=26 => {
                let letter = (b'A' + (c as u8 - 1)) as char;
                return Some(FgKeyChord::new(letter.to_string(), true, false, false));
            }
            // Letras mayúsculas ASCII (`A`..`Z`): implican Shift en FlightGear.
            65..=90 => {
                let letter = (c as u8) as char;
                return Some(FgKeyChord::new(letter.to_string(), false, true, false));
            }
            _ => {}
        }
    }

    // 3. Nombre explícito en `<name>` (preserva `KP0..KP9`, `KPEnter`, `KPPlus`, `Space`, etc.).
    if let Some(name) = trimmed_name {
        if name.len() == 1 {
            if let Some(ch) = name.chars().next() {
                if ch.is_ascii_uppercase() && code.is_none() {
                    return Some(FgKeyChord::new(ch.to_string(), false, true, false));
                }
            }
        }
        if let Some(canon) = canonical_x56_from_token(name) {
            return Some(FgKeyChord::new(canon, false, false, false));
        }
    }

    // 4. Código numérico restante (`Backspace`, `Tab`, `Enter`, `Esc`, `Space`, `F1..F12`, flechas, ASCII).
    let c = code?;
    let special = match c {
        8 => "Backspace",
        9 => "Tab",
        13 => "Enter",
        27 => "Esc",
        32 => "Space",
        42 => "KPAsterisk",
        43 => "KPPlus",
        127 => "Delete",
        257 => "F1",
        258 => "F2",
        259 => "F3",
        260 => "F4",
        261 => "F5",
        262 => "F6",
        263 => "F7",
        264 => "F8",
        265 => "F9",
        266 => "F10",
        267 => "F11",
        268 => "F12",
        356 => "Left",
        357 => "Up",
        358 => "Right",
        359 => "Down",
        360 => "PageUp",
        361 => "PageDown",
        362 => "Home",
        363 => "End",
        364 => "Insert",
        33..=126 => {
            let ch = (c as u8) as char;
            let canon = canonical_x56_from_token(&ch.to_string())?;
            return Some(FgKeyChord::new(canon, false, false, false));
        }
        _ => return None,
    };
    Some(FgKeyChord::new(special, false, false, false))
}

pub fn fg_key_to_x56(code: Option<u16>, fg_name: Option<&str>) -> Option<String> {
    fg_key_to_chord(code, fg_name).map(|c| c.key)
}

/// Detecta el tipo de unidad X56 a partir de `<name>` de FlightGear.
pub fn detect_x56_kind_from_fg_names(names: &[String]) -> DeviceKind {
    for name in names {
        if let Some(kind) = detect_x56_device_kind(name) {
            return kind;
        }
        if name.to_ascii_lowercase().contains("throttle") {
            return DeviceKind::Throttle;
        }
    }
    DeviceKind::Stick
}

/// Resuelve un índice de `<button n="...">` (base 0) al `button_id` de `x56-core`.
pub fn fg_button_index_to_button_id(button_index: u8, device: DeviceKind) -> Option<String> {
    catalog_for_device(device)
        .into_iter()
        .find(|d| d.index == button_index)
        .map(|d| d.id)
}

// ---------------------------------------------------------------------------
// Parser XML sin pérdidas y parcheador quirúrgico para `<PropertyList>`
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FgBindingInfo {
    pub command: String,
    pub script: Option<String>,
    pub property: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FgButtonEntry {
    pub index: u8,
    pub desc: String,
    pub bindings: Vec<FgBindingInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FgKeyEntry {
    pub code: u16,
    pub fg_name: String,
    pub desc: String,
    pub chord: FgKeyChord,
    pub bindings: Vec<FgBindingInfo>,
    pub nested_mod_tag: Option<String>,
}

impl FgKeyEntry {
    pub fn primary_action_label(&self) -> String {
        if !self.desc.trim().is_empty() {
            self.desc.trim().to_string()
        } else {
            format!("key:{}", self.code)
        }
    }

    pub fn matches_action_spec(&self, spec: &str) -> bool {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return false;
        }
        if let Some(rest) = trimmed
            .strip_prefix("key:")
            .or_else(|| trimmed.strip_prefix("KEY:"))
        {
            if let Ok(code) = rest.trim().parse::<u16>() {
                return self.code == code;
            }
        }
        if !self.desc.is_empty() && self.desc.eq_ignore_ascii_case(trimmed) {
            return true;
        }
        for b in &self.bindings {
            if let Some(script) = &b.script {
                if script.trim() == trimmed {
                    return true;
                }
            }
            if let Some(prop) = &b.property {
                if prop.trim() == trimmed {
                    return true;
                }
            }
            if !b.command.is_empty() && b.command == trimmed {
                return true;
            }
        }
        false
    }
}

/// Documento `<PropertyList>` de FlightGear con mutaciones quirúrgicas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlightGearDocument {
    pub raw_xml: String,
    pub device_names: Vec<String>,
    pub device_kind: DeviceKind,
    pub buttons: BTreeMap<u8, FgButtonEntry>,
    pub keys: Vec<FgKeyEntry>,
}

fn find_root_propertylist(xml: &str) -> Result<Span, GameError> {
    find_root_element(xml, "PropertyList")
}

/// Extrae el texto interior de un elemento, des-escapando entidades XML y desenvolviendo
/// secciones `<![CDATA[...]]>` (p. ej. scripts Nasal en FlightGear).
fn extract_element_text(xml: &str, span: Span) -> String {
    if span.self_closing {
        return String::new();
    }
    let inner = span.inner(xml);
    if !inner.contains("<![CDATA[") {
        return xml_unescape(inner.trim());
    }
    let mut out = String::with_capacity(inner.len());
    let mut rest = inner;
    while let Some(start) = rest.find("<![CDATA[") {
        if let Some(before) = rest.get(..start) {
            out.push_str(&xml_unescape(before));
        }
        let after_open = rest.get(start + 9..).unwrap_or("");
        if let Some(end) = after_open.find("]]>") {
            if let Some(cdata) = after_open.get(..end) {
                out.push_str(cdata);
            }
            rest = after_open.get(end + 3..).unwrap_or("");
        } else {
            out.push_str(after_open);
            rest = "";
            break;
        }
    }
    out.push_str(&xml_unescape(rest));
    out.trim().to_string()
}

fn trim_leading_line_break(xml: &str, range_min: usize, pos: usize) -> usize {
    let bytes = xml.as_bytes();
    let mut rm_start = pos;
    while rm_start > range_min
        && bytes
            .get(rm_start - 1)
            .is_some_and(|&b| b == b' ' || b == b'\t')
    {
        rm_start -= 1;
    }
    if rm_start > range_min && bytes.get(rm_start - 1) == Some(&b'\n') {
        rm_start -= 1;
        if rm_start > range_min && bytes.get(rm_start - 1) == Some(&b'\r') {
            rm_start -= 1;
        }
    }
    rm_start
}

fn detect_line_indent(xml: &str, pos: usize) -> String {
    let prefix = xml.get(..pos).unwrap_or("");
    let line_start = prefix.rfind('\n').map_or(0, |idx| idx + 1);
    let line = prefix.get(line_start..).unwrap_or("");
    line.chars()
        .take_while(|&c| c == ' ' || c == '\t')
        .collect()
}

fn detect_line_ending(xml: &str) -> &'static str {
    if xml.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

fn reindent_xml_block(block: &str, target_indent: &str, eol: &str) -> String {
    let lines: Vec<&str> = block.lines().collect();
    if lines.is_empty() {
        return String::new();
    }
    if lines.len() == 1 {
        return format!("{target_indent}{}", lines[0].trim());
    }
    // Calcula la indentación común de las líneas 1.. para preservar la estructura interior.
    let min_indent = lines
        .iter()
        .skip(1)
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.chars().take_while(|&c| c == ' ' || c == '\t').count())
        .min()
        .unwrap_or(0);

    let mut out = Vec::with_capacity(lines.len());
    out.push(format!("{target_indent}{}", lines[0].trim()));
    for line in lines.iter().skip(1) {
        if line.trim().is_empty() {
            out.push(String::new());
        } else {
            let trimmed: String = line.chars().skip(min_indent).collect();
            out.push(format!("{target_indent}{trimmed}"));
        }
    }
    out.join(eol)
}

fn parse_binding_span(xml: &str, span: Span) -> Result<Option<FgBindingInfo>, GameError> {
    if span.self_closing {
        return Ok(None);
    }
    let mut command = String::new();
    let mut script = None;
    let mut property = None;
    for child in direct_children(xml, span.inner_start, span.inner_end)? {
        let cname = child.name(xml);
        let val = extract_element_text(xml, child);
        match cname {
            "command" => command = val,
            "script" if !val.is_empty() => script = Some(val),
            "property" if !val.is_empty() => property = Some(val),
            _ => {}
        }
    }
    if command.is_empty() || command.eq_ignore_ascii_case("null") {
        return Ok(None);
    }
    Ok(Some(FgBindingInfo {
        command,
        script,
        property,
    }))
}

fn collect_bindings_in_range(
    xml: &str,
    range_start: usize,
    range_end: usize,
    include_mod_up_down: bool,
) -> Result<Vec<FgBindingInfo>, GameError> {
    let mut out = Vec::new();
    for child in direct_children(xml, range_start, range_end)? {
        let cname = child.name(xml);
        if cname == "binding" {
            if let Some(info) = parse_binding_span(xml, child)? {
                out.push(info);
            }
        } else if include_mod_up_down
            && (cname == "mod-up" || cname == "mod-down")
            && !child.self_closing
        {
            out.extend(collect_bindings_in_range(
                xml,
                child.inner_start,
                child.inner_end,
                false,
            )?);
        }
    }
    Ok(out)
}

/// Entrada de tecla localizada con sus metadatos de span para parcheo sin pérdidas.
struct ParsedFgKeyEntry {
    entry: FgKeyEntry,
    /// Span del contenedor `<mod-*>` directo bajo `<key>` que origina esta entrada (`None` si es directa).
    top_mod_span: Option<Span>,
    /// Span del contenedor `<mod-*>` más interno que contiene el `<binding>` (`None` si es directa).
    leaf_mod_span: Option<Span>,
    /// `<desc>` efectivo de esta rama (si existe).
    desc_text: Option<String>,
    /// Fragmentos XML íntegros de `<binding>`, `<mod-up>`, `<mod-down>`, `<repeatable>` de esta rama.
    body_chunks: Vec<String>,
}

#[allow(clippy::too_many_arguments)]
fn parse_fg_mod_container(
    xml: &str,
    mod_tag: &str,
    mod_span: Span,
    top_mod_span: Span,
    code: u16,
    fg_name: &str,
    inherited_desc: &str,
    base_chord: &FgKeyChord,
    mods: (bool, bool, bool),
    mod_path: &str,
    out: &mut Vec<ParsedFgKeyEntry>,
) -> Result<(), GameError> {
    let (mut ctrl, mut shift, mut alt) = mods;
    match mod_tag {
        "mod-ctrl" => ctrl = true,
        "mod-shift" => shift = true,
        "mod-alt" => alt = true,
        _ => {}
    }

    let mut local_desc = inherited_desc.to_string();
    let mut explicit_desc: Option<String> = None;
    let mut local_bindings = Vec::new();
    let mut body_chunks = Vec::new();
    let mut nested_mods: Vec<(String, Span)> = Vec::new();

    for sub in direct_children(xml, mod_span.inner_start, mod_span.inner_end)? {
        let sname = sub.name(xml);
        match sname {
            "desc" => {
                let d = extract_element_text(xml, sub);
                if !d.is_empty() {
                    local_desc = d.clone();
                    explicit_desc = Some(d);
                }
            }
            "binding" => {
                body_chunks.push(sub.full(xml).to_string());
                if let Some(b) = parse_binding_span(xml, sub)? {
                    local_bindings.push(b);
                }
            }
            "mod-up" | "mod-down" | "repeatable" => {
                body_chunks.push(sub.full(xml).to_string());
            }
            "mod-ctrl" | "mod-shift" | "mod-alt" => {
                let has_nested = !sub.self_closing
                    && !direct_children(xml, sub.inner_start, sub.inner_end)?.is_empty();
                if has_nested {
                    nested_mods.push((sname.to_string(), sub));
                } else {
                    match sname {
                        "mod-ctrl" => ctrl = true,
                        "mod-shift" => shift = true,
                        "mod-alt" => alt = true,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    if !local_bindings.is_empty() || nested_mods.is_empty() {
        let effective_desc = explicit_desc.or_else(|| {
            if local_desc.is_empty() {
                None
            } else {
                Some(local_desc.clone())
            }
        });
        out.push(ParsedFgKeyEntry {
            entry: FgKeyEntry {
                code,
                fg_name: fg_name.to_string(),
                desc: local_desc.clone(),
                chord: FgKeyChord::new(
                    base_chord.key.clone(),
                    base_chord.ctrl || ctrl,
                    base_chord.shift || shift,
                    base_chord.alt || alt,
                ),
                bindings: local_bindings,
                nested_mod_tag: Some(mod_path.to_string()),
            },
            top_mod_span: Some(top_mod_span),
            leaf_mod_span: Some(mod_span),
            desc_text: effective_desc,
            body_chunks,
        });
    }

    for (child_mod_tag, child_span) in nested_mods {
        let next_path = format!("{mod_path}/{child_mod_tag}");
        parse_fg_mod_container(
            xml,
            &child_mod_tag,
            child_span,
            top_mod_span,
            code,
            fg_name,
            &local_desc,
            base_chord,
            (ctrl, shift, alt),
            &next_path,
            out,
        )?;
    }

    Ok(())
}

fn parse_fg_key_span_detailed(
    xml: &str,
    key_span: Span,
) -> Result<Vec<ParsedFgKeyEntry>, GameError> {
    let code_opt = key_span
        .attr(xml, "n")
        .and_then(|s| s.trim().parse::<u16>().ok());
    let Some(code) = code_opt else {
        return Ok(Vec::new());
    };
    if key_span.self_closing {
        return Ok(Vec::new());
    }

    let children = direct_children(xml, key_span.inner_start, key_span.inner_end)?;
    let mut fg_name = String::new();
    let mut desc = String::new();
    let mut marker_ctrl = false;
    let mut marker_shift = false;
    let mut marker_alt = false;
    let mut direct_bindings = Vec::new();
    let mut direct_body_chunks = Vec::new();
    let mut nested_mods: Vec<(String, Span)> = Vec::new();

    for ch in children {
        let cname = ch.name(xml);
        match cname {
            "name" => fg_name = extract_element_text(xml, ch),
            "desc" => desc = extract_element_text(xml, ch),
            "binding" => {
                direct_body_chunks.push(ch.full(xml).to_string());
                if let Some(b) = parse_binding_span(xml, ch)? {
                    direct_bindings.push(b);
                }
            }
            "mod-up" | "mod-down" | "repeatable" => {
                direct_body_chunks.push(ch.full(xml).to_string());
            }
            "mod-ctrl" | "mod-shift" | "mod-alt" => {
                let has_nested_content = !ch.self_closing
                    && !direct_children(xml, ch.inner_start, ch.inner_end)?.is_empty();
                if has_nested_content {
                    nested_mods.push((cname.to_string(), ch));
                } else {
                    match cname {
                        "mod-ctrl" => marker_ctrl = true,
                        "mod-shift" => marker_shift = true,
                        "mod-alt" => marker_alt = true,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    let Some(base_chord) =
        fg_key_to_chord(Some(code), Some(fg_name.as_str()).filter(|s| !s.is_empty()))
    else {
        return Ok(Vec::new());
    };

    let mut entries = Vec::new();
    if !direct_bindings.is_empty() || nested_mods.is_empty() {
        let desc_opt = if desc.is_empty() {
            None
        } else {
            Some(desc.clone())
        };
        entries.push(ParsedFgKeyEntry {
            entry: FgKeyEntry {
                code,
                fg_name: fg_name.clone(),
                desc: desc.clone(),
                chord: FgKeyChord::new(
                    base_chord.key.clone(),
                    base_chord.ctrl || marker_ctrl,
                    base_chord.shift || marker_shift,
                    base_chord.alt || marker_alt,
                ),
                bindings: direct_bindings,
                nested_mod_tag: None,
            },
            top_mod_span: None,
            leaf_mod_span: None,
            desc_text: desc_opt,
            body_chunks: direct_body_chunks,
        });
    }

    for (mod_tag, mod_span) in nested_mods {
        parse_fg_mod_container(
            xml,
            &mod_tag,
            mod_span,
            mod_span,
            code,
            &fg_name,
            &desc,
            &base_chord,
            (false, false, false),
            &mod_tag,
            &mut entries,
        )?;
    }

    Ok(entries)
}

fn parse_fg_key_span(xml: &str, key_span: Span) -> Result<Vec<FgKeyEntry>, GameError> {
    Ok(parse_fg_key_span_detailed(xml, key_span)?
        .into_iter()
        .map(|p| p.entry)
        .collect())
}

/// Devuelve los contenedores que pueden alojar `<key>` en FlightGear:
/// `<PropertyList><input><keyboard>`, `<PropertyList><keyboard>` y `<PropertyList>` directo.
fn find_fg_key_containers(xml: &str, root: Span) -> Result<Vec<Span>, GameError> {
    let mut containers = Vec::new();
    if !root.self_closing {
        for child in direct_children(xml, root.inner_start, root.inner_end)? {
            let cname = child.name(xml);
            if cname == "input" && !child.self_closing {
                for sub in direct_children(xml, child.inner_start, child.inner_end)? {
                    if sub.name(xml) == "keyboard" && !sub.self_closing {
                        containers.push(sub);
                    }
                }
            } else if cname == "keyboard" && !child.self_closing {
                containers.push(child);
            }
        }
    }
    containers.push(root);
    Ok(containers)
}

fn render_fg_binding_block(
    desc: Option<&str>,
    body_chunks: &[String],
    chord: &FgKeyChord,
    base_indent: &str,
    eol: &str,
) -> String {
    let mut mod_tags: Vec<&'static str> = Vec::new();
    if chord.ctrl {
        mod_tags.push("mod-ctrl");
    }
    if chord.alt {
        mod_tags.push("mod-alt");
    }
    if chord.shift {
        mod_tags.push("mod-shift");
    }

    let mut lines: Vec<String> = Vec::new();
    let mut cur_indent = base_indent.to_string();
    for &tag in &mod_tags {
        lines.push(format!("{cur_indent}<{tag}>"));
        cur_indent.push('\t');
    }

    if let Some(d) = desc.map(str::trim).filter(|s| !s.is_empty()) {
        lines.push(format!("{cur_indent}<desc>{}</desc>", xml_escape_text(d)));
    }
    for chunk in body_chunks {
        lines.push(reindent_xml_block(chunk, &cur_indent, eol));
    }

    for &tag in mod_tags.iter().rev() {
        cur_indent.pop();
        lines.push(format!("{cur_indent}</{tag}>"));
    }

    lines.join(eol)
}

fn default_new_binding_chunk(action_spec: &str, eol: &str) -> String {
    let trimmed = action_spec.trim();
    if trimmed.starts_with('/') {
        format!(
            "<binding>{eol}\t<command>property-toggle</command>{eol}\t<property>{}</property>{eol}</binding>",
            xml_escape_text(trimmed)
        )
    } else if trimmed.contains('(') && trimmed.contains(')') {
        format!(
            "<binding>{eol}\t<command>nasal</command>{eol}\t<script>{}</script>{eol}</binding>",
            xml_escape_text(trimmed)
        )
    } else {
        format!("<binding>{eol}\t<command>null</command>{eol}</binding>")
    }
}

type ParsedFg = (
    Vec<String>,
    DeviceKind,
    BTreeMap<u8, FgButtonEntry>,
    Vec<FgKeyEntry>,
);

fn parse_fg_xml(xml: &str) -> Result<ParsedFg, GameError> {
    let root = find_root_propertylist(xml)?;
    let mut device_names = Vec::new();
    let mut buttons = BTreeMap::new();
    let mut keys = Vec::new();

    if !root.self_closing {
        for child in direct_children(xml, root.inner_start, root.inner_end)? {
            let cname = child.name(xml);
            match cname {
                "name" => {
                    let n = extract_element_text(xml, child);
                    if !n.is_empty() {
                        device_names.push(n);
                    }
                }
                "button" => {
                    if let Some(idx) = child
                        .attr(xml, "n")
                        .and_then(|s| s.trim().parse::<u8>().ok())
                    {
                        let mut desc = String::new();
                        let bindings = if child.self_closing {
                            Vec::new()
                        } else {
                            for sub in direct_children(xml, child.inner_start, child.inner_end)? {
                                if sub.name(xml) == "desc" {
                                    desc = extract_element_text(xml, sub);
                                }
                            }
                            collect_bindings_in_range(
                                xml,
                                child.inner_start,
                                child.inner_end,
                                true,
                            )?
                        };
                        if !bindings.is_empty() {
                            buttons.insert(
                                idx,
                                FgButtonEntry {
                                    index: idx,
                                    desc,
                                    bindings,
                                },
                            );
                        }
                    }
                }
                "key" => {
                    keys.extend(parse_fg_key_span(xml, child)?);
                }
                "keyboard" if !child.self_closing => {
                    for kchild in direct_children(xml, child.inner_start, child.inner_end)? {
                        if kchild.name(xml) == "key" {
                            keys.extend(parse_fg_key_span(xml, kchild)?);
                        }
                    }
                }
                "input" if !child.self_closing => {
                    for ichild in direct_children(xml, child.inner_start, child.inner_end)? {
                        if ichild.name(xml) == "keyboard" && !ichild.self_closing {
                            for kchild in
                                direct_children(xml, ichild.inner_start, ichild.inner_end)?
                            {
                                if kchild.name(xml) == "key" {
                                    keys.extend(parse_fg_key_span(xml, kchild)?);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let device_kind = detect_x56_kind_from_fg_names(&device_names);
    Ok((device_names, device_kind, buttons, keys))
}

impl FlightGearDocument {
    pub fn parse(xml: &str) -> Result<Self, GameError> {
        let (device_names, device_kind, buttons, keys) = parse_fg_xml(xml)?;
        Ok(Self {
            raw_xml: xml.to_string(),
            device_names,
            device_kind,
            buttons,
            keys,
        })
    }

    pub fn load_from_file(path: impl AsRef<Path>) -> Result<Self, GameError> {
        let path_ref = path.as_ref();
        let xml = fs::read_to_string(path_ref).map_err(|source| GameError::Io {
            path: path_ref.to_path_buf(),
            source,
        })?;
        Self::parse(&xml)
    }

    pub fn builtin_template() -> Result<Self, GameError> {
        Self::parse(BUILTIN_FG_TEMPLATE_XML)
    }

    pub fn to_xml(&self) -> &str {
        &self.raw_xml
    }

    fn resync(&mut self) -> Result<(), GameError> {
        let (device_names, device_kind, buttons, keys) = parse_fg_xml(&self.raw_xml)?;
        self.device_names = device_names;
        self.device_kind = device_kind;
        self.buttons = buttons;
        self.keys = keys;
        Ok(())
    }

    pub fn resolve_key_entry(&self, spec: &str) -> Option<&FgKeyEntry> {
        self.keys.iter().find(|k| k.matches_action_spec(spec))
    }

    /// Parchea o inserta un `<key n="...">` para la acción especificada (`<desc>`, `key:<n>`, o `<script>`).
    ///
    /// Emite siempre contenedores válidos de FlightGear (`<mod-ctrl><binding>...</binding></mod-ctrl>`,
    /// `<mod-shift>`, `<mod-alt>`) y actualiza entradas anidadas existentes preservando su `<binding>`.
    pub fn set_key_action_chord(
        &mut self,
        action_spec: &str,
        chord: &FgKeyChord,
    ) -> Result<(), GameError> {
        let trimmed_spec = action_spec.trim();
        if trimmed_spec.is_empty() {
            return Err(GameError::InvalidInput(
                "FlightGear action spec cannot be empty".into(),
            ));
        }

        let (fg_code, fg_name) = chord.to_fg_code_and_name().ok_or_else(|| {
            GameError::InvalidInput(format!("unsupported FlightGear key '{}'", chord.key))
        })?;

        let root = find_root_propertylist(&self.raw_xml)?;
        if root.self_closing {
            return Err(GameError::InvalidInput(
                "cannot insert <key> into self-closing <PropertyList />".into(),
            ));
        }

        let eol = detect_line_ending(&self.raw_xml);
        let containers = find_fg_key_containers(&self.raw_xml, root)?;

        for container in &containers {
            for key_span in
                direct_children(&self.raw_xml, container.inner_start, container.inner_end)?
            {
                if key_span.name(&self.raw_xml) != "key" {
                    continue;
                }
                let detailed = parse_fg_key_span_detailed(&self.raw_xml, key_span)?;
                let Some(match_idx) = detailed
                    .iter()
                    .position(|p| p.entry.matches_action_spec(trimmed_spec))
                else {
                    continue;
                };

                let has_siblings = detailed.len() > 1;
                let matched = &detailed[match_idx];
                let key_indent = detect_line_indent(&self.raw_xml, key_span.full_start);
                let child_indent = format!("{key_indent}\t");
                let preserved_desc = matched.desc_text.clone();
                let preserved_chunks = matched.body_chunks.clone();

                if !has_siblings {
                    // Caso común: este `<key>` solo contiene la acción buscada; se reemplaza
                    // in-place actualizando `n`, `<name>` y los contenedores `<mod-*>`.
                    let new_open = replace_or_insert_attr(
                        key_span.open_tag(&self.raw_xml),
                        "n",
                        &fg_code.to_string(),
                    );
                    let body = render_fg_binding_block(
                        preserved_desc.as_deref(),
                        &preserved_chunks,
                        chord,
                        &child_indent,
                        eol,
                    );
                    let replacement = format!(
                        "{new_open}{eol}{child_indent}<name>{}</name>{eol}{body}{eol}{key_indent}</key>",
                        xml_escape_text(&fg_name),
                    );
                    self.raw_xml
                        .replace_range(key_span.full_start..key_span.full_end, &replacement);
                    return self.resync();
                }

                // Caso con entradas hermanas dentro del mismo `<key>`:
                // extrae solo la rama coincidente sin dañar las demás.
                let same_key_code = matched.entry.code == fg_code;
                let target_has_mods = chord.ctrl || chord.alt || chord.shift;

                if let Some(leaf_span) = matched.leaf_mod_span {
                    // Comprueba si el contenedor `<mod-*>` superior solo contenía esta entrada.
                    let top_span = matched.top_mod_span.unwrap_or(leaf_span);
                    let shared_top = detailed
                        .iter()
                        .enumerate()
                        .any(|(i, p)| i != match_idx && p.top_mod_span == Some(top_span));
                    let remove_span = if shared_top { leaf_span } else { top_span };
                    let rm_start = trim_leading_line_break(
                        &self.raw_xml,
                        key_span.inner_start,
                        remove_span.full_start,
                    );
                    self.raw_xml
                        .replace_range(rm_start..remove_span.full_end, "");
                } else {
                    // Rama directa bajo `<key>` con hermanos `<mod-*>`: elimina `<binding>` directos
                    // y marcadores vacíos heredados.
                    let key_children =
                        direct_children(&self.raw_xml, key_span.inner_start, key_span.inner_end)?;
                    for ch in key_children.into_iter().rev() {
                        let cname = ch.name(&self.raw_xml);
                        let remove =
                            matches!(cname, "binding" | "mod-up" | "mod-down" | "repeatable")
                                || (matches!(cname, "mod-ctrl" | "mod-shift" | "mod-alt")
                                    && (ch.self_closing
                                        || direct_children(
                                            &self.raw_xml,
                                            ch.inner_start,
                                            ch.inner_end,
                                        )?
                                        .is_empty()));
                        if remove {
                            let rm_start = trim_leading_line_break(
                                &self.raw_xml,
                                key_span.inner_start,
                                ch.full_start,
                            );
                            self.raw_xml.replace_range(rm_start..ch.full_end, "");
                        }
                    }
                }

                if same_key_code && target_has_mods {
                    // Re-localiza el mismo `<key>` tras la eliminación y añade el bloque `<mod-*>`.
                    let root2 = find_root_propertylist(&self.raw_xml)?;
                    let containers2 = find_fg_key_containers(&self.raw_xml, root2)?;
                    for c2 in &containers2 {
                        if let Some(k2) =
                            direct_children(&self.raw_xml, c2.inner_start, c2.inner_end)?
                                .into_iter()
                                .find(|s| s.full_start == key_span.full_start)
                        {
                            let body = render_fg_binding_block(
                                preserved_desc.as_deref(),
                                &preserved_chunks,
                                chord,
                                &child_indent,
                                eol,
                            );
                            let insert_pos = trim_leading_line_break(
                                &self.raw_xml,
                                k2.inner_start,
                                k2.inner_end,
                            );
                            self.raw_xml.insert_str(insert_pos, &format!("{eol}{body}"));
                            return self.resync();
                        }
                    }
                }

                // Inserta el `<key n="{fg_code}">` en el contenedor de teclado preservando el `<binding>`.
                let root2 = find_root_propertylist(&self.raw_xml)?;
                let insert_container = find_fg_key_containers(&self.raw_xml, root2)?
                    .into_iter()
                    .next()
                    .unwrap_or(root2);
                let body = render_fg_binding_block(
                    preserved_desc.as_deref(),
                    &preserved_chunks,
                    chord,
                    &child_indent,
                    eol,
                );
                let new_key_xml = format!(
                    "{key_indent}<key n=\"{fg_code}\">{eol}{child_indent}<name>{}</name>{eol}{body}{eol}{key_indent}</key>{eol}",
                    xml_escape_text(&fg_name),
                );
                self.raw_xml
                    .insert_str(insert_container.inner_end, &new_key_xml);
                return self.resync();
            }
        }

        // Acción inexistente en el documento: inserta un nuevo `<key>` con contenedores `<mod-*>`.
        let insert_container = containers.into_iter().next().unwrap_or(root);
        let key_indent = if insert_container.full_start == root.full_start {
            "\t".to_string()
        } else {
            format!(
                "{}\t",
                detect_line_indent(&self.raw_xml, insert_container.full_start)
            )
        };
        let child_indent = format!("{key_indent}\t");
        let desc_label = trimmed_spec
            .strip_prefix("key:")
            .or_else(|| trimmed_spec.strip_prefix("KEY:"))
            .map(|_| format!("Action {trimmed_spec}"))
            .unwrap_or_else(|| trimmed_spec.to_string());
        let body_chunk = default_new_binding_chunk(trimmed_spec, eol);
        let body =
            render_fg_binding_block(Some(&desc_label), &[body_chunk], chord, &child_indent, eol);
        let new_key_xml = format!(
            "{key_indent}<key n=\"{fg_code}\">{eol}{child_indent}<name>{}</name>{eol}{body}{eol}{key_indent}</key>{eol}",
            xml_escape_text(&fg_name),
        );
        self.raw_xml
            .insert_str(insert_container.inner_end, &new_key_xml);
        self.resync()
    }

    /// Limpia los `<binding>` (y `<mod-up>` / `<mod-down>`) de un `<button n="...">` en conflicto con Interfaz 0.
    pub fn clear_x56_button_binding(&mut self, button_index: u8) -> Result<bool, GameError> {
        let root = find_root_propertylist(&self.raw_xml)?;
        if root.self_closing {
            return Ok(false);
        }

        let children = direct_children(&self.raw_xml, root.inner_start, root.inner_end)?;
        let mut changed = false;

        for btn_span in children.into_iter().rev() {
            if btn_span.name(&self.raw_xml) != "button" {
                continue;
            }
            let idx = btn_span
                .attr(&self.raw_xml, "n")
                .and_then(|s| s.trim().parse::<u8>().ok());
            if idx != Some(button_index) || btn_span.self_closing {
                continue;
            }

            let sub_spans =
                direct_children(&self.raw_xml, btn_span.inner_start, btn_span.inner_end)?;
            for sub in sub_spans.into_iter().rev() {
                let sname = sub.name(&self.raw_xml);
                if sname == "binding" || sname == "mod-up" || sname == "mod-down" {
                    let rm_start = trim_leading_line_break(
                        &self.raw_xml,
                        btn_span.inner_start,
                        sub.full_start,
                    );
                    self.raw_xml.replace_range(rm_start..sub.full_end, "");
                    changed = true;
                }
            }
        }

        if changed {
            self.resync()?;
        }
        Ok(changed)
    }
}

// ---------------------------------------------------------------------------
// Auditoría, Importación, Exportación e Inyección
// ---------------------------------------------------------------------------

fn build_fg_keyboard_index(doc: &FlightGearDocument) -> BTreeMap<FgKeyChord, Vec<String>> {
    let mut index: BTreeMap<FgKeyChord, Vec<String>> = BTreeMap::new();
    for entry in &doc.keys {
        if entry.bindings.is_empty() {
            continue;
        }
        let label = entry.primary_action_label();
        let list = index.entry(entry.chord.clone()).or_default();
        if !list.contains(&label) {
            list.push(label);
        }
    }
    index
}

pub fn audit_profile_against_fg(
    profile: &FullProfile,
    doc: &FlightGearDocument,
) -> GameAuditReport {
    let preset_name = doc
        .device_names
        .first()
        .cloned()
        .unwrap_or_else(|| "FlightGear".to_string());

    let mut report = GameAuditReport {
        game: GameId::FlightGear,
        preset_name,
        keyboard_layout: None,
        ..GameAuditReport::default()
    };

    let chord_index = build_fg_keyboard_index(doc);
    let mut uinput_buttons: BTreeMap<String, Vec<ModeSlot>> = BTreeMap::new();

    if let Some(prog) = &profile.programming {
        for mode in ModeSlot::ALL {
            let bindings = prog.bindings_for(mode);
            for (button_id, cell) in &bindings.cells {
                if prog.is_native_button(button_id) {
                    continue;
                }
                if !cell.is_assigned() {
                    continue;
                }
                report.total_cells_checked += 1;
                uinput_buttons
                    .entry(button_id.clone())
                    .or_default()
                    .push(mode);

                let cell_actions = cell.actions_for_game(FG_GAME_SLUG);
                if !cell_actions.is_empty() {
                    report.explicit_actions_count += 1;
                }

                if cell.is_sequence() {
                    let mut all_ok = true;
                    for step in cell.effective_steps() {
                        match FgKeyChord::from_x56_keys(&step.keys) {
                            Ok(chord) if chord_index.contains_key(&chord) => {}
                            _ => {
                                all_ok = false;
                                report.missing_keys.push(MissingKeyIssue {
                                    mode,
                                    button_id: button_id.clone(),
                                    cell_name: cell.name.clone(),
                                    keys_display: step.keys_display(),
                                    from_macro_step: true,
                                });
                            }
                        }
                    }
                    if all_ok {
                        report.matched_cells += 1;
                    }
                    continue;
                }

                let Ok(chord) = FgKeyChord::from_x56_keys(&cell.keys) else {
                    report.missing_keys.push(MissingKeyIssue {
                        mode,
                        button_id: button_id.clone(),
                        cell_name: cell.name.clone(),
                        keys_display: cell.keys_display(),
                        from_macro_step: false,
                    });
                    continue;
                };

                if !cell_actions.is_empty() {
                    let mut all_match = true;
                    for act_spec in &cell_actions {
                        match doc.resolve_key_entry(act_spec) {
                            Some(entry) if entry.chord == chord => {}
                            Some(entry) => {
                                all_match = false;
                                report.mismatched_actions.push(ActionMismatch {
                                    mode,
                                    button_id: button_id.clone(),
                                    action: act_spec.clone(),
                                    toml_keys: chord.display_string(),
                                    game_keys: entry.chord.display_string(),
                                });
                            }
                            None => {
                                all_match = false;
                                report.mismatched_actions.push(ActionMismatch {
                                    mode,
                                    button_id: button_id.clone(),
                                    action: act_spec.clone(),
                                    toml_keys: chord.display_string(),
                                    game_keys: "{missing action}".to_string(),
                                });
                            }
                        }
                    }
                    if all_match {
                        report.matched_cells += 1;
                    }
                    report.linked_cells.push(CellActionLink {
                        mode,
                        button_id: button_id.clone(),
                        cell_name: cell.name.clone(),
                        keys_display: cell.keys_display(),
                        actions: cell_actions,
                        explicit: true,
                    });
                } else if let Some(matched) = chord_index.get(&chord) {
                    report.matched_cells += 1;
                    report.linked_cells.push(CellActionLink {
                        mode,
                        button_id: button_id.clone(),
                        cell_name: cell.name.clone(),
                        keys_display: cell.keys_display(),
                        actions: matched.clone(),
                        explicit: false,
                    });
                } else {
                    report.missing_keys.push(MissingKeyIssue {
                        mode,
                        button_id: button_id.clone(),
                        cell_name: cell.name.clone(),
                        keys_display: cell.keys_display(),
                        from_macro_step: false,
                    });
                }
            }
        }
    }

    for (btn_idx, btn_entry) in &doc.buttons {
        let Some(button_id) = fg_button_index_to_button_id(*btn_idx, doc.device_kind) else {
            continue;
        };
        let label = if !btn_entry.desc.trim().is_empty() {
            btn_entry.desc.trim().to_string()
        } else {
            format!("button:{btn_idx}")
        };
        let actions = vec![label];
        if let Some(modes) = uinput_buttons.get(&button_id) {
            report.interface0_conflicts.push(Interface0Conflict {
                button_id,
                modes: modes.clone(),
                actions,
            });
        } else {
            report
                .native_hold_buttons
                .push(NativeHoldInfo { button_id, actions });
        }
    }

    report
}

pub fn import_fg_into_profile(
    profile: &mut FullProfile,
    doc: &FlightGearDocument,
    mode: ImportMode,
) -> Result<GameImportReport, GameError> {
    let mut report = GameImportReport {
        game: GameId::FlightGear,
        ..GameImportReport::default()
    };
    let chord_index = build_fg_keyboard_index(doc);
    let prog = profile.programming.get_or_insert_with(Default::default);

    match mode {
        ImportMode::LinkExisting {
            sync_keys_from_binds,
        } => {
            for slot in ModeSlot::ALL {
                let native_ids: HashSet<String> = prog
                    .bindings_for(slot)
                    .cells
                    .keys()
                    .filter(|id| prog.is_native_button(id))
                    .cloned()
                    .collect();
                let bindings = prog.bindings_for_mut(slot);
                for (button_id, cell) in &mut bindings.cells {
                    if native_ids.contains(button_id) {
                        continue;
                    }
                    if !cell.is_assigned() || cell.is_sequence() {
                        continue;
                    }
                    let current_actions = cell.actions_for_game(FG_GAME_SLUG);
                    if sync_keys_from_binds && !current_actions.is_empty() {
                        if let Some(first_act) = current_actions.first() {
                            if let Some(entry) = doc.resolve_key_entry(first_act) {
                                let new_keys = entry.chord.to_x56_keys();
                                if new_keys != cell.keys {
                                    cell.keys = new_keys;
                                    report.cells_keys_synced += 1;
                                }
                            }
                        }
                    }

                    if current_actions.is_empty() {
                        if let Ok(chord) = FgKeyChord::from_x56_keys(&cell.keys) {
                            if let Some(actions) = chord_index.get(&chord) {
                                cell.set_actions_for_game(FG_GAME_SLUG, actions.clone());
                                report.cells_linked += 1;
                            }
                        }
                    }
                }
            }
        }
        ImportMode::ImportToMode {
            target_mode,
            overwrite,
        } => {
            for (btn_idx, btn_entry) in &doc.buttons {
                let Some(button_id) = fg_button_index_to_button_id(*btn_idx, doc.device_kind)
                else {
                    continue;
                };
                let matching_key = if !btn_entry.desc.is_empty() {
                    doc.keys
                        .iter()
                        .find(|k| k.desc.eq_ignore_ascii_case(&btn_entry.desc))
                } else {
                    None
                };

                let Some(key_entry) = matching_key else {
                    report.native_holds_preserved.push(button_id);
                    continue;
                };

                let already_configured = prog
                    .bindings_for(target_mode)
                    .cells
                    .get(&button_id)
                    .is_some_and(CommandCell::is_configured);
                if (already_configured || prog.is_native_button(&button_id)) && !overwrite {
                    report.cells_skipped += 1;
                    continue;
                }

                let action_label = key_entry.primary_action_label();
                let mut new_cell = prog
                    .bindings_for(target_mode)
                    .cells
                    .get(&button_id)
                    .cloned()
                    .unwrap_or_else(|| CommandCell {
                        button_id: button_id.clone(),
                        ..CommandCell::default()
                    });
                new_cell.button_id = button_id.clone();
                new_cell.name = action_label.clone();
                new_cell.keys = key_entry.chord.to_x56_keys();
                new_cell.steps.clear();
                new_cell.set_actions_for_game(FG_GAME_SLUG, vec![action_label]);

                prog.set_binding_mode(button_id.clone(), BindingMode::Keyboard);
                prog.bindings_for_mut(target_mode)
                    .cells
                    .insert(button_id, new_cell);
                report.cells_imported += 1;
            }
        }
    }

    if profile.target_game.is_none() {
        profile.target_game = Some(FG_GAME_SLUG.to_string());
    }

    let assigned_chords: BTreeSet<FgKeyChord> = ModeSlot::ALL
        .into_iter()
        .flat_map(|m| prog.bindings_for(m).cells.iter())
        .filter(|(id, c)| !prog.is_native_button(id) && c.is_assigned() && !c.is_sequence())
        .filter_map(|(_, c)| FgKeyChord::from_x56_keys(&c.keys).ok())
        .collect();

    for entry in &doc.keys {
        if !entry.bindings.is_empty() && !assigned_chords.contains(&entry.chord) {
            report
                .unassigned_keyboard_actions
                .push((entry.primary_action_label(), entry.chord.to_x56_keys()));
        }
    }

    Ok(report)
}

pub fn export_profile_to_fg(
    profile: &FullProfile,
    template: &FlightGearDocument,
    opts: &GameExportOptions,
) -> Result<(FlightGearDocument, GameExportReport), GameError> {
    let mut doc = template.clone();
    let preset_name = opts
        .preset_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("X56DeckFlightGear")
        .to_string();

    let mut report = GameExportReport {
        game: GameId::FlightGear,
        preset_name,
        ..GameExportReport::default()
    };

    let mut uinput_buttons = HashSet::new();
    if let Some(prog) = &profile.programming {
        for mode in ModeSlot::ALL {
            for (button_id, cell) in &prog.bindings_for(mode).cells {
                if prog.is_native_button(button_id) {
                    continue;
                }
                if !cell.is_assigned() {
                    continue;
                }
                uinput_buttons.insert(button_id.clone());

                let cell_actions = cell.actions_for_game(FG_GAME_SLUG);
                if cell_actions.is_empty() {
                    if !cell.is_sequence() {
                        report.unlinked_cells.push((mode, button_id.clone()));
                    }
                    continue;
                }
                if cell.is_sequence() {
                    continue;
                }

                let chord = FgKeyChord::from_x56_keys(&cell.keys)?;
                for act_spec in &cell_actions {
                    doc.set_key_action_chord(act_spec, &chord)?;
                    if !report.actions_updated.contains(act_spec) {
                        report.actions_updated.push(act_spec.clone());
                    }
                }
            }
        }
    }

    if opts.strip_conflicting_interface0 && !uinput_buttons.is_empty() {
        let mut to_clear: Vec<(u8, String, String)> = Vec::new();
        for (btn_idx, btn_entry) in &doc.buttons {
            if let Some(btn_id) = fg_button_index_to_button_id(*btn_idx, doc.device_kind) {
                if uinput_buttons.contains(&btn_id) {
                    let label = if !btn_entry.desc.trim().is_empty() {
                        btn_entry.desc.clone()
                    } else {
                        format!("button:{btn_idx}")
                    };
                    to_clear.push((*btn_idx, label, btn_id));
                }
            }
        }

        for (btn_idx, label, btn_id) in to_clear {
            if doc.clear_x56_button_binding(btn_idx)? {
                report.conflicts_stripped.push((label, btn_id));
            }
        }
    }

    Ok((doc, report))
}

pub fn install_fg_to_dir(
    doc: &FlightGearDocument,
    preset_name: &str,
    dir: &Path,
    opts: &GameExportOptions,
    report: &mut GameExportReport,
) -> Result<PathBuf, GameError> {
    fs::create_dir_all(dir).map_err(|source| GameError::Io {
        path: dir.to_path_buf(),
        source,
    })?;

    let stem = sanitize_file_stem(preset_name, "X56DeckFlightGear");
    let output_path = dir.join(format!("{stem}.xml"));

    if opts.create_backup {
        report.backup_path = backup_file_if_exists(&output_path)?;
    }
    atomic_write_file(&output_path, doc.to_xml().as_bytes())?;
    report.output_path = Some(output_path.clone());
    Ok(output_path)
}

// ---------------------------------------------------------------------------
// Adaptador GameAdapter para FlightGear
// ---------------------------------------------------------------------------

/// Adaptador unificado [`GameAdapter`] para FlightGear (`<PropertyList>` XML).
pub struct FlightGearAdapter;

impl FlightGearAdapter {
    pub fn descriptor_static() -> GameDescriptor {
        GameDescriptor {
            id: GameId::FlightGear,
            slug: GameId::FlightGear.slug(),
            short_code: GameId::FlightGear.short_code(),
            name: GameId::FlightGear.display_name(),
            native_format: "joystick XML (.xml)",
            platform_hint: "Linux Nativo (~/.fgfs)",
            capabilities: GameCapabilities {
                implemented: true,
                supports_auto_detect: true,
                supports_audit: true,
                supports_import: true,
                supports_export: true,
                supports_inject: true,
                supports_sub_target: false,
                supports_start_preset: false,
                supports_strip_interface0: true,
                file_extensions: &["xml"],
            },
        }
    }

    fn resolve_fg_doc(file_path: Option<&Path>) -> Result<FlightGearDocument, GameError> {
        if let Some(path) = file_path {
            return FlightGearDocument::load_from_file(path);
        }
        for inst in detect_fg_installations() {
            if let Some(active) = inst.active_file {
                if let Ok(doc) = FlightGearDocument::load_from_file(active) {
                    return Ok(doc);
                }
            }
        }
        FlightGearDocument::builtin_template()
    }
}

impl GameAdapter for FlightGearAdapter {
    fn descriptor(&self) -> GameDescriptor {
        Self::descriptor_static()
    }

    fn detect(&self) -> Vec<GameInstallation> {
        detect_fg_installations()
    }

    fn audit(
        &self,
        profile: &FullProfile,
        file_path: Option<&Path>,
    ) -> Result<GameAuditReport, GameError> {
        let doc = Self::resolve_fg_doc(file_path)?;
        Ok(audit_profile_against_fg(profile, &doc))
    }

    fn import(
        &self,
        profile: &mut FullProfile,
        file_path: Option<&Path>,
        opts: &GameImportOptions,
    ) -> Result<GameImportReport, GameError> {
        let doc = Self::resolve_fg_doc(file_path)?;
        import_fg_into_profile(profile, &doc, opts.mode)
    }

    fn export_to_file(
        &self,
        profile: &FullProfile,
        template_path: Option<&Path>,
        output_path: &Path,
        opts: &GameExportOptions,
    ) -> Result<GameExportReport, GameError> {
        let template = Self::resolve_fg_doc(template_path)?;
        let (doc, mut report) = export_profile_to_fg(profile, &template, opts)?;
        if opts.create_backup {
            report.backup_path = backup_file_if_exists(output_path)?;
        }
        atomic_write_file(output_path, doc.to_xml().as_bytes())?;
        report.output_path = Some(output_path.to_path_buf());
        Ok(report)
    }

    fn inject(
        &self,
        profile: &FullProfile,
        template_path: Option<&Path>,
        target_dir: Option<&Path>,
        opts: &GameExportOptions,
    ) -> Result<GameExportReport, GameError> {
        let dir = if let Some(d) = target_dir {
            d.to_path_buf()
        } else {
            detect_fg_installations()
                .into_iter()
                .next()
                .map(|i| i.config_dir)
                .ok_or(GameError::ConfigDirNotFound(GameId::FlightGear))?
        };
        let template = Self::resolve_fg_doc(template_path)?;
        let (doc, mut report) = export_profile_to_fg(profile, &template, opts)?;
        let preset_name = report.preset_name.clone();
        let _written = install_fg_to_dir(&doc, &preset_name, &dir, opts, &mut report)?;
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buttons::{is_valid_key_name, ProgrammingProfile};
    use crate::games::common::unix_timestamp_secs;

    #[test]
    fn key_parsing_handles_modifiers_and_special_keys() {
        let chords = [
            vec!["G"],
            vec!["["],
            vec!["Space"],
            vec!["Esc"],
            vec!["F1"],
            vec!["Up"],
            vec!["LCtrl", "L"],
            vec!["LAlt", "N"],
            vec!["LShift", "M"],
            vec!["LCtrl", "LShift", "F5"],
        ];
        for raw in chords {
            let keys: Vec<String> = raw.iter().map(|s| (*s).to_string()).collect();
            let chord = FgKeyChord::from_x56_keys(&keys).expect("valid FG chord");
            let back = chord.to_x56_keys();
            for k in &back {
                assert!(is_valid_key_name(k), "key '{k}' must be valid for uinput");
            }
            let (code, name) = chord.to_fg_code_and_name().expect("fg code");
            let parsed_key = fg_key_to_x56(Some(code), Some(&name)).expect("roundtrip");
            assert_eq!(parsed_key, chord.key);
        }

        let nested_xml = r#"<PropertyList>
            <name>Saitek Pro Flight X-56 Rhino Throttle</name>
            <key n="103">
                <name>g</name>
                <mod-ctrl>
                    <desc>Deploy gear</desc>
                    <binding><command>nasal</command><script>controls.gearDown(1)</script></binding>
                </mod-ctrl>
            </key>
        </PropertyList>"#;
        let doc = FlightGearDocument::parse(nested_xml).expect("nested mod-ctrl parses");
        assert_eq!(doc.device_kind, DeviceKind::Throttle);
        assert_eq!(doc.keys.len(), 1);
        assert_eq!(doc.keys[0].chord, FgKeyChord::new("G", true, false, false));
    }

    #[test]
    fn parses_builtin_template_propertylist() {
        let doc = FlightGearDocument::builtin_template().expect("builtin FG template parses");
        assert_eq!(doc.device_kind, DeviceKind::Stick);
        assert_eq!(
            doc.device_names,
            vec!["Saitek Pro Flight X-56 Rhino Stick".to_string()]
        );
        assert!(doc.buttons.contains_key(&0));
        assert!(doc.buttons.contains_key(&1));

        let gear = doc
            .resolve_key_entry("Toggle gear")
            .expect("Toggle gear present");
        assert_eq!(gear.code, 103);
        assert_eq!(gear.chord, FgKeyChord::new("G", false, false, false));
        assert!(doc.resolve_key_entry("key:103").is_some());
        assert!(doc.resolve_key_entry("controls.gearToggle()").is_some());

        let ldg_lights = doc
            .resolve_key_entry("Toggle landing lights")
            .expect("modified key present");
        assert_eq!(ldg_lights.chord, FgKeyChord::new("L", true, false, false));
    }

    #[test]
    fn detects_and_strips_interface0_conflicts_and_patches_losslessly() {
        let mut prof = FullProfile::new("FG Pilot");
        let prog = prof
            .programming
            .get_or_insert_with(ProgrammingProfile::default);

        // 1. Intentional Interface 0 conflict on stick_trigger (<button n="0">)
        prog.set_cell(
            ModeSlot::M1,
            CommandCell {
                button_id: "stick_trigger".into(),
                name: "Brakes Conflict".into(),
                keys: vec!["B".into()],
                steps: Vec::new(),
                ed_actions: Vec::new(),
                game_actions: BTreeMap::new(),
            },
        );

        // 2. Link explicitly to "Toggle gear" and change chord to LCtrl + LShift + G
        let mut gear = CommandCell {
            button_id: "thr_sw_3".into(),
            name: "Landing Gear".into(),
            keys: vec!["LCtrl".into(), "LShift".into(), "G".into()],
            steps: Vec::new(),
            ed_actions: Vec::new(),
            game_actions: BTreeMap::new(),
        };
        gear.set_actions_for_game(FG_GAME_SLUG, vec!["Toggle gear".into()]);
        prog.set_cell(ModeSlot::M1, gear);

        let template = FlightGearDocument::builtin_template().unwrap();
        let pre_audit = audit_profile_against_fg(&prof, &template);
        assert!(pre_audit
            .interface0_conflicts
            .iter()
            .any(|c| c.button_id == "stick_trigger"));
        assert!(pre_audit
            .mismatched_actions
            .iter()
            .any(|m| m.action == "Toggle gear"));

        let opts = GameExportOptions {
            preset_name: Some("MyFGPreset".into()),
            strip_conflicting_interface0: true,
            ..GameExportOptions::default()
        };
        let (exported, exp_report) = export_profile_to_fg(&prof, &template, &opts).unwrap();
        assert_eq!(exp_report.preset_name, "MyFGPreset");
        assert!(exp_report
            .actions_updated
            .contains(&"Toggle gear".to_string()));
        assert!(!exp_report.conflicts_stripped.is_empty());

        let out_xml = exported.to_xml();
        assert!(out_xml.contains("<axis n=\"0\">"));
        assert!(out_xml.contains("<mod-ctrl>"));
        assert!(out_xml.contains("</mod-ctrl>"));
        assert!(out_xml.contains("<mod-shift>"));
        assert!(out_xml.contains("</mod-shift>"));
        assert!(!out_xml.contains("<mod-ctrl/>"));
        assert!(!out_xml.contains("<mod-shift/>"));
        assert!(!out_xml.contains("<command>null</command>"));
        assert!(out_xml.contains("controls.gearToggle()"));
        assert!(out_xml.contains("controls.applyParkingBrake(1)"));

        let reparsed = FlightGearDocument::parse(out_xml).unwrap();
        let post_audit = audit_profile_against_fg(&prof, &reparsed);
        assert!(post_audit.interface0_conflicts.is_empty());
        assert!(post_audit.mismatched_actions.is_empty());
        assert!(!reparsed.buttons.contains_key(&0));
        assert!(reparsed.buttons.contains_key(&1));
    }

    #[test]
    fn link_inspect_and_inject_creates_backup_in_temp_dir() {
        let mut prof = FullProfile::new("FG Link");
        let prog = prof
            .programming
            .get_or_insert_with(ProgrammingProfile::default);
        prog.set_cell(
            ModeSlot::M1,
            CommandCell {
                button_id: "thr_sw_3".into(),
                name: "Gear".into(),
                keys: vec!["G".into()],
                steps: Vec::new(),
                ed_actions: Vec::new(),
                game_actions: BTreeMap::new(),
            },
        );
        prog.set_cell(
            ModeSlot::M1,
            CommandCell {
                button_id: "thr_sw_1".into(),
                name: "Landing Lights".into(),
                keys: vec!["LCtrl".into(), "L".into()],
                steps: Vec::new(),
                ed_actions: Vec::new(),
                game_actions: BTreeMap::new(),
            },
        );

        let adapter = FlightGearAdapter;
        let import_rep = adapter
            .import(
                &mut prof,
                None,
                &GameImportOptions {
                    mode: ImportMode::LinkExisting {
                        sync_keys_from_binds: false,
                    },
                    sub_target: None,
                },
            )
            .expect("FG link import succeeds");
        assert_eq!(import_rep.cells_linked, 2);
        assert_eq!(prof.target_game.as_deref(), Some(FG_GAME_SLUG));

        let unique = format!(
            "x56linux_fg_test_{}_{}",
            std::process::id(),
            unix_timestamp_secs()
        );
        let dir = std::env::temp_dir().join(unique);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("X56FGInstall.xml"), BUILTIN_FG_TEMPLATE_XML).unwrap();

        let opts = GameExportOptions {
            preset_name: Some("X56FGInstall".into()),
            create_backup: true,
            ..GameExportOptions::default()
        };
        let exp_rep = adapter
            .inject(&prof, None, Some(&dir), &opts)
            .expect("inject succeeds");
        assert!(exp_rep.output_path.as_ref().is_some_and(|p| p.is_file()));
        assert!(exp_rep.backup_path.as_ref().is_some_and(|p| p.is_file()));

        let inst = inspect_fg_dir(&dir, "Linux Nativo").unwrap();
        assert!(!inst.files.is_empty());
        assert!(inst
            .active_file
            .as_ref()
            .is_some_and(|p| p.ends_with("X56FGInstall.xml")));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn handles_bom_non_ascii_cdata_nasal_doctype_and_crlf_cleanup() {
        let xml = "\u{FEFF}<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n\
<!DOCTYPE PropertyList [\r\n  <!ENTITY fg \"FlightGear\">\r\n]>\r\n\
<!-- Configuración ñandú ✈ -->\r\n\
<PropertyList>\r\n\
\t<name>Saitek Pro Flight X-56 Rhino Stick</name>\r\n\
\t<button n=\"0\">\r\n\
\t\t<desc>Frenos ñ</desc>\r\n\
\t\t<binding>\r\n\
\t\t\t<command>nasal</command>\r\n\
\t\t\t<script><![CDATA[if (a < b && c > 0) controls.applyBrakes(1);]]></script>\r\n\
\t\t</binding>\r\n\
\t</button>\r\n\
\t<key n=\"103\">\r\n\
\t\t<name>g</name>\r\n\
\t\t<desc>Tren &amp; Compuertas ñ</desc>\r\n\
\t\t<binding>\r\n\
\t\t\t<command>nasal</command>\r\n\
\t\t\t<script><![CDATA[if (x < 1) controls.gearToggle();]]></script>\r\n\
\t\t</binding>\r\n\
\t</key>\r\n\
</PropertyList>\r\n";

        let mut doc = FlightGearDocument::parse(xml).expect("parses BOM/CDATA/DOCTYPE/CRLF");
        assert_eq!(
            doc.buttons[&0].bindings[0].script.as_deref(),
            Some("if (a < b && c > 0) controls.applyBrakes(1);")
        );
        let gear = doc
            .resolve_key_entry("Tren & Compuertas ñ")
            .expect("unescaped desc resolves");
        assert_eq!(
            gear.bindings[0].script.as_deref(),
            Some("if (x < 1) controls.gearToggle();")
        );

        assert!(doc.clear_x56_button_binding(0).unwrap());
        assert!(!doc.buttons.contains_key(&0));
        // CRLF cleanup never leaves bare `\r` without `\n`
        let bytes = doc.to_xml().as_bytes();
        for (i, &b) in bytes.iter().enumerate() {
            if b == b'\r' {
                assert_eq!(bytes.get(i + 1), Some(&b'\n'), "orphan CR at byte {i}");
            }
        }
    }

    #[test]
    fn updates_existing_nested_mod_entries_cleanly_without_null_command() {
        let mut doc = FlightGearDocument::builtin_template().unwrap();
        // Builtin template uses valid container <mod-ctrl> / <mod-alt> / <mod-shift>
        assert!(!doc.to_xml().contains("<mod-ctrl/>"));
        assert!(!doc.to_xml().contains("<mod-alt/>"));
        assert!(!doc.to_xml().contains("<mod-shift/>"));

        // Update existing nested <mod-ctrl> entry to Alt + Shift + K
        let new_chord = FgKeyChord::new("K", false, true, true);
        doc.set_key_action_chord("Toggle landing lights", &new_chord)
            .unwrap();
        assert!(!doc.to_xml().contains("<command>null</command>"));
        assert!(!doc.to_xml().contains("<mod-alt/>"));
        assert!(!doc.to_xml().contains("<mod-shift/>"));
        assert!(doc.to_xml().contains("<mod-alt>"));
        assert!(doc.to_xml().contains("<mod-shift>"));
        assert!(doc.to_xml().contains("/controls/lighting/landing-lights"));

        let reparsed = FlightGearDocument::parse(doc.to_xml()).unwrap();
        let matches: Vec<&FgKeyEntry> = reparsed
            .keys
            .iter()
            .filter(|k| k.desc == "Toggle landing lights")
            .collect();
        assert_eq!(matches.len(), 1, "must not duplicate updated nested entry");
        assert_eq!(matches[0].code, 107);
        assert_eq!(matches[0].chord, new_chord);
        assert_eq!(
            matches[0].bindings[0].property.as_deref(),
            Some("/controls/lighting/landing-lights")
        );

        // Update nested entry back to plain unmodified key L
        let plain = FgKeyChord::new("L", false, false, false);
        doc.set_key_action_chord("Toggle landing lights", &plain)
            .unwrap();
        let reparsed2 = FlightGearDocument::parse(doc.to_xml()).unwrap();
        let entry2 = reparsed2
            .resolve_key_entry("Toggle landing lights")
            .unwrap();
        assert_eq!(entry2.code, 108);
        assert_eq!(entry2.chord, plain);
        assert_eq!(entry2.bindings.len(), 1);
    }

    #[test]
    fn parses_and_patches_nested_input_keyboard_structure() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<PropertyList>
	<input>
		<keyboard>
			<key n="103">
				<name>g</name>
				<desc>Gear Down</desc>
				<binding>
					<command>nasal</command>
					<script>controls.gearDown(1)</script>
				</binding>
				<mod-ctrl>
					<desc>Gear Up</desc>
					<binding>
						<command>nasal</command>
						<script>controls.gearDown(-1)</script>
					</binding>
				</mod-ctrl>
			</key>
		</keyboard>
	</input>
</PropertyList>"#;
        let mut doc = FlightGearDocument::parse(xml).expect("parses <input><keyboard><key>");
        assert_eq!(doc.keys.len(), 2);
        assert_eq!(
            doc.resolve_key_entry("Gear Down").unwrap().chord,
            FgKeyChord::new("G", false, false, false)
        );
        assert_eq!(
            doc.resolve_key_entry("Gear Up").unwrap().chord,
            FgKeyChord::new("G", true, false, false)
        );

        // Update sibling nested entry inside <input><keyboard> to Alt+G without touching Gear Down
        doc.set_key_action_chord("Gear Up", &FgKeyChord::new("G", false, false, true))
            .unwrap();
        let reparsed = FlightGearDocument::parse(doc.to_xml()).unwrap();
        assert_eq!(
            reparsed.resolve_key_entry("Gear Down").unwrap().chord,
            FgKeyChord::new("G", false, false, false)
        );
        assert_eq!(
            reparsed.resolve_key_entry("Gear Up").unwrap().chord,
            FgKeyChord::new("G", false, false, true)
        );
        assert!(!doc.to_xml().contains("<command>null</command>"));
    }

    #[test]
    fn decodes_fg_keycode_conventions_ctrl_shift_pause_and_numpad() {
        // Ctrl+A..Z (1..=26), uppercase Shift+A..Z (65..=90), Pause=275 (not 19), numpad
        let xml = r#"<PropertyList>
	<input>
		<keyboard>
			<key n="1">
				<name>Ctrl-A</name>
				<desc>Altitude Hold</desc>
				<binding><command>nasal</command><script>ap.alt()</script></binding>
			</key>
			<key n="19">
				<name>Ctrl-S</name>
				<desc>Autothrottle</desc>
				<binding><command>nasal</command><script>ap.at()</script></binding>
			</key>
			<key n="71">
				<name>G</name>
				<desc>Gear Up</desc>
				<binding><command>nasal</command><script>controls.gearDown(-1)</script></binding>
			</key>
			<key n="275">
				<name>Pause</name>
				<desc>Sim Pause</desc>
				<binding><command>property-toggle</command><property>/sim/freeze/master</property></binding>
			</key>
			<key n="309">
				<name>5</name>
				<desc>Center Controls</desc>
				<binding><command>nasal</command><script>controls.centerFlightControls()</script></binding>
			</key>
			<key n="8">
				<name>Backspace</name>
				<desc>Reset View</desc>
				<binding><command>nasal</command><script>view.resetView()</script></binding>
			</key>
			<key n="13">
				<name>Enter</name>
				<desc>Rudder Right</desc>
				<binding><command>nasal</command><script>controls.rudder(1)</script></binding>
			</key>
		</keyboard>
	</input>
</PropertyList>"#;
        let doc = FlightGearDocument::parse(xml).unwrap();

        assert_eq!(
            doc.resolve_key_entry("Altitude Hold").unwrap().chord,
            FgKeyChord::new("A", true, false, false)
        );
        assert_eq!(
            doc.resolve_key_entry("Autothrottle").unwrap().chord,
            FgKeyChord::new("S", true, false, false)
        );
        assert_eq!(
            doc.resolve_key_entry("Gear Up").unwrap().chord,
            FgKeyChord::new("G", false, true, false)
        );
        assert_eq!(
            doc.resolve_key_entry("Sim Pause").unwrap().chord,
            FgKeyChord::new("Pause", false, false, false)
        );
        assert_eq!(
            doc.resolve_key_entry("Center Controls").unwrap().chord,
            FgKeyChord::new("KP5", false, false, false)
        );
        assert_eq!(
            doc.resolve_key_entry("Reset View").unwrap().chord,
            FgKeyChord::new("Backspace", false, false, false)
        );
        assert_eq!(
            doc.resolve_key_entry("Rudder Right").unwrap().chord,
            FgKeyChord::new("Enter", false, false, false)
        );

        // Encoding Pause -> 275 (not 19)
        let pause_chord = FgKeyChord::from_x56_keys(&["Pause".into()]).unwrap();
        assert_eq!(
            pause_chord.to_fg_code_and_name(),
            Some((275, "Pause".to_string()))
        );

        // Numpad roundtrips
        for kp in [
            "KP0",
            "KP1",
            "KP5",
            "KP9",
            "KPDot",
            "KPEnter",
            "KPPlus",
            "KPMinus",
            "KPAsterisk",
            "KPSlash",
        ] {
            let chord = FgKeyChord::from_x56_keys(&[kp.into()]).unwrap();
            let (code, name) = chord.to_fg_code_and_name().expect("numpad supported");
            assert_eq!(fg_key_to_x56(Some(code), Some(&name)).as_deref(), Some(kp));
        }
    }

    #[test]
    fn detect_fg_installations_avoids_parent_duplicate_and_prioritizes_keyboard() {
        let home = std::env::temp_dir().join(format!(
            "x56linux_fg_detect_{}_{}",
            std::process::id(),
            unix_timestamp_secs()
        ));
        let kb_dir = home.join(".fgfs/Input/Keyboard");
        let joy_dir = home.join(".fgfs/Input/Joysticks");
        fs::create_dir_all(&kb_dir).unwrap();
        fs::create_dir_all(&joy_dir).unwrap();
        fs::write(kb_dir.join("keyboard.xml"), BUILTIN_FG_TEMPLATE_XML).unwrap();
        fs::write(joy_dir.join("x56.xml"), BUILTIN_FG_TEMPLATE_XML).unwrap();

        let insts = detect_fg_installations_from(None, Some(&home));
        assert_eq!(insts.len(), 2, "must not duplicate parent Input/");
        assert_eq!(insts[0].config_dir, kb_dir);
        assert_eq!(insts[1].config_dir, joy_dir);

        // Fallback to parent Input/ only when neither Keyboard nor Joysticks exists
        let _ = fs::remove_dir_all(&kb_dir);
        let _ = fs::remove_dir_all(&joy_dir);
        let input_dir = home.join(".fgfs/Input");
        fs::write(input_dir.join("custom.xml"), BUILTIN_FG_TEMPLATE_XML).unwrap();
        let fallback_insts = detect_fg_installations_from(None, Some(&home));
        assert_eq!(fallback_insts.len(), 1);
        assert_eq!(fallback_insts[0].config_dir, input_dir);

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn native_buttons_guarded_and_export_to_file_respects_backup() {
        let xml = r#"<PropertyList>
	<name>Saitek Pro Flight X-56 Rhino Stick</name>
	<button n="0">
		<desc>Toggle gear</desc>
		<binding><command>nasal</command><script>controls.gearToggle()</script></binding>
	</button>
	<key n="103">
		<name>g</name>
		<desc>Toggle gear</desc>
		<binding><command>nasal</command><script>controls.gearToggle()</script></binding>
	</key>
</PropertyList>"#;
        let doc = FlightGearDocument::parse(xml).unwrap();

        let mut prof = FullProfile::new("FG Native");
        let prog = prof
            .programming
            .get_or_insert_with(ProgrammingProfile::default);
        prog.set_binding_mode("stick_trigger", BindingMode::Joystick);
        let mut cell = CommandCell {
            button_id: "stick_trigger".into(),
            name: "Gear".into(),
            keys: vec!["G".into()],
            steps: Vec::new(),
            ed_actions: Vec::new(),
            game_actions: BTreeMap::new(),
        };
        cell.set_actions_for_game("msfs", vec!["PLANE:KEY_GEAR_TOGGLE".into()]);
        prog.set_cell(ModeSlot::M1, cell);

        // Audit skips native button
        let audit = audit_profile_against_fg(&prof, &doc);
        assert!(audit.interface0_conflicts.is_empty());
        assert_eq!(audit.total_cells_checked, 0);
        assert!(audit
            .native_hold_buttons
            .iter()
            .any(|h| h.button_id == "stick_trigger"));

        // Export never strips native button
        let (exported, exp_rep) =
            export_profile_to_fg(&prof, &doc, &GameExportOptions::default()).unwrap();
        assert!(exp_rep.conflicts_stripped.is_empty());
        assert!(exported.buttons.contains_key(&0));

        // LinkExisting skips native button & excludes from assigned_chords
        let link_rep = import_fg_into_profile(
            &mut prof,
            &doc,
            ImportMode::LinkExisting {
                sync_keys_from_binds: false,
            },
        )
        .unwrap();
        assert_eq!(link_rep.cells_linked, 0);
        assert!(link_rep
            .unassigned_keyboard_actions
            .iter()
            .any(|(act, _)| act == "Toggle gear"));

        // ImportToMode overwrite=false skips configured/native button
        let skip_rep = import_fg_into_profile(
            &mut prof,
            &doc,
            ImportMode::ImportToMode {
                target_mode: ModeSlot::M1,
                overwrite: false,
            },
        )
        .unwrap();
        assert_eq!(skip_rep.cells_skipped, 1);
        assert_eq!(skip_rep.cells_imported, 0);

        // ImportToMode overwrite=true preserves other games' game_actions & switches mode to Keyboard
        let ow_rep = import_fg_into_profile(
            &mut prof,
            &doc,
            ImportMode::ImportToMode {
                target_mode: ModeSlot::M1,
                overwrite: true,
            },
        )
        .unwrap();
        assert_eq!(ow_rep.cells_imported, 1);
        let prog_after = prof.programming.as_ref().unwrap();
        assert!(!prog_after.is_native_button("stick_trigger"));
        let cell_after = prog_after.get_cell(ModeSlot::M1, "stick_trigger").unwrap();
        assert_eq!(
            cell_after.actions_for_game("msfs"),
            vec!["PLANE:KEY_GEAR_TOGGLE"]
        );
        assert_eq!(
            cell_after.actions_for_game(FG_GAME_SLUG),
            vec!["Toggle gear"]
        );

        // export_to_file respects create_backup
        let dir = std::env::temp_dir().join(format!(
            "x56linux_fg_bak_{}_{}",
            std::process::id(),
            unix_timestamp_secs()
        ));
        fs::create_dir_all(&dir).unwrap();
        let out_file = dir.join("fg_out.xml");
        fs::write(&out_file, xml).unwrap();
        let adapter = FlightGearAdapter;

        let rep_no_bak = adapter
            .export_to_file(
                &prof,
                Some(&out_file),
                &out_file,
                &GameExportOptions {
                    create_backup: false,
                    ..GameExportOptions::default()
                },
            )
            .unwrap();
        assert!(rep_no_bak.backup_path.is_none());

        let rep_bak = adapter
            .export_to_file(
                &prof,
                Some(&out_file),
                &out_file,
                &GameExportOptions {
                    create_backup: true,
                    ..GameExportOptions::default()
                },
            )
            .unwrap();
        assert!(rep_bak.backup_path.as_ref().is_some_and(|p| p.is_file()));

        let _ = fs::remove_dir_all(&dir);
    }
}
