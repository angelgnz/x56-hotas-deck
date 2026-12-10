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

use crate::buttons::{catalog_for_device, CommandCell, ModeSlot};
use crate::profile::FullProfile;

use super::common::{
    backup_file_if_exists, dedup_canonical_dirs, sanitize_file_stem, scancode_to_x56_key,
    x56_key_to_scancode,
};
use super::elite::ImportMode;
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
pub fn detect_fg_installations() -> Vec<GameInstallation> {
    let mut candidate_dirs: Vec<(PathBuf, String)> = Vec::new();

    if let Ok(env_dir) = std::env::var("X56_FG_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            candidate_dirs.push((PathBuf::from(trimmed), "Custom".to_string()));
        }
    }

    if let Ok(home) = std::env::var("HOME") {
        let fgfs_input = PathBuf::from(home).join(".fgfs").join("Input");
        candidate_dirs.push((fgfs_input.join("Joysticks"), "Linux Nativo".to_string()));
        candidate_dirs.push((fgfs_input.join("Keyboard"), "Linux Nativo".to_string()));
        candidate_dirs.push((fgfs_input, "Linux Nativo".to_string()));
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
// Traducción de teclas FlightGear (<key n="..."> + <mod-*/>) <-> x56linux
// ---------------------------------------------------------------------------

/// Acorde de teclado de FlightGear con modificadores `<mod-ctrl/>`, `<mod-shift/>`, `<mod-alt/>`.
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
        "Pause" => (19, "Pause".to_string()),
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

pub fn fg_key_to_x56(code: Option<u16>, fg_name: Option<&str>) -> Option<String> {
    if let Some(name) = fg_name {
        if let Some(canon) = canonical_x56_from_token(name) {
            return Some(canon);
        }
    }
    let code = code?;
    let special = match code {
        8 => "Backspace",
        9 => "Tab",
        13 => "Enter",
        19 | 275 => "Pause",
        27 => "Esc",
        32 => "Space",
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
            let ch = (code as u8) as char;
            return canonical_x56_from_token(&ch.to_string());
        }
        _ => return None,
    };
    Some(special.to_string())
}

/// Detecta el tipo de unidad X56 a partir de `<name>` de FlightGear.
pub fn detect_x56_kind_from_fg_names(names: &[String]) -> DeviceKind {
    for name in names {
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

#[derive(Debug, Clone, Copy)]
struct Span {
    name_start: usize,
    name_end: usize,
    open_end: usize,
    inner_start: usize,
    inner_end: usize,
    full_start: usize,
    full_end: usize,
    self_closing: bool,
}

fn find_closing_quote(s: &str, quote: char, start: usize) -> Option<usize> {
    s[start..].find(quote).map(|off| start + off)
}

fn find_tag_end(xml: &str, start: usize) -> Option<usize> {
    let mut i = start;
    let bytes = xml.as_bytes();
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' || b == b'\'' {
            if let Some(end_q) = find_closing_quote(xml, b as char, i + 1) {
                i = end_q + 1;
                continue;
            }
            return None;
        }
        if b == b'>' {
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

fn extract_attr(tag_text: &str, attr_name: &str) -> Option<String> {
    let bytes = tag_text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' || b == b'\'' {
            if let Some(end_q) = find_closing_quote(tag_text, b as char, i + 1) {
                i = end_q + 1;
                continue;
            }
            return None;
        }
        if let Some(rest) = tag_text[i..].strip_prefix(attr_name) {
            let prev_ok = i == 0 || bytes[i - 1].is_ascii_whitespace();
            let after_ws = rest.trim_start();
            if prev_ok && after_ws.starts_with('=') {
                let after_eq = after_ws[1..].trim_start();
                if let Some(quote) = after_eq.chars().next().filter(|&c| c == '"' || c == '\'') {
                    let val_start = tag_text.len() - after_eq.len() + 1;
                    if let Some(val_end) = find_closing_quote(tag_text, quote, val_start) {
                        return Some(tag_text[val_start..val_end].to_string());
                    }
                }
            }
        }
        i += 1;
    }
    None
}

fn xml_escape_text(val: &str) -> String {
    val.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn replace_or_insert_attr(open_tag: &str, attr_name: &str, value: &str) -> String {
    let bytes = open_tag.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' || b == b'\'' {
            if let Some(end_q) = find_closing_quote(open_tag, b as char, i + 1) {
                i = end_q + 1;
                continue;
            }
            break;
        }
        if let Some(rest) = open_tag[i..].strip_prefix(attr_name) {
            let prev_ok = i == 0 || bytes[i - 1].is_ascii_whitespace();
            let after_ws = rest.trim_start();
            if prev_ok && after_ws.starts_with('=') {
                let after_eq = after_ws[1..].trim_start();
                if let Some(quote) = after_eq.chars().next().filter(|&c| c == '"' || c == '\'') {
                    let val_start = open_tag.len() - after_eq.len() + 1;
                    if let Some(val_end) = find_closing_quote(open_tag, quote, val_start) {
                        return format!(
                            "{}{}{}",
                            &open_tag[..val_start],
                            value,
                            &open_tag[val_end..]
                        );
                    }
                }
            }
        }
        i += 1;
    }

    if let Some(slash_gt) = open_tag.rfind("/>") {
        format!(
            "{} {attr_name}=\"{value}\" />",
            open_tag[..slash_gt].trim_end()
        )
    } else if let Some(gt) = open_tag.rfind('>') {
        format!("{} {attr_name}=\"{value}\">", &open_tag[..gt])
    } else {
        open_tag.to_string()
    }
}

fn skip_ws_and_specials(xml: &str, mut pos: usize) -> Result<usize, GameError> {
    loop {
        while pos < xml.len() && xml.as_bytes()[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if xml[pos..].starts_with("<?") {
            let end = xml[pos..]
                .find("?>")
                .ok_or_else(|| GameError::InvalidInput("unterminated XML PI".into()))?;
            pos += end + 2;
        } else if xml[pos..].starts_with("<!--") {
            let end = xml[pos..]
                .find("-->")
                .ok_or_else(|| GameError::InvalidInput("unterminated XML comment".into()))?;
            pos += end + 3;
        } else {
            break;
        }
    }
    Ok(pos)
}

fn parse_element_at(xml: &str, start: usize) -> Result<Span, GameError> {
    if !xml[start..].starts_with('<') {
        return Err(GameError::InvalidInput(format!(
            "expected '<' at byte {start}"
        )));
    }
    let tag_end = find_tag_end(xml, start + 1)
        .ok_or_else(|| GameError::InvalidInput(format!("unterminated tag at byte {start}")))?;
    let tag_slice = &xml[start..tag_end];
    let self_closing = tag_slice.trim_end().ends_with("/>");

    let name_start = start + 1;
    let mut name_end = name_start;
    let bytes = xml.as_bytes();
    while name_end < tag_end
        && !bytes[name_end].is_ascii_whitespace()
        && bytes[name_end] != b'>'
        && bytes[name_end] != b'/'
    {
        name_end += 1;
    }
    if name_end == name_start {
        return Err(GameError::InvalidInput(format!(
            "empty tag name at byte {start}"
        )));
    }
    let name = &xml[name_start..name_end];

    if self_closing {
        return Ok(Span {
            name_start,
            name_end,
            open_end: tag_end,
            inner_start: tag_end,
            inner_end: tag_end,
            full_start: start,
            full_end: tag_end,
            self_closing: true,
        });
    }

    let mut cursor = tag_end;
    let mut depth = 1usize;
    while cursor < xml.len() {
        let Some(lt_rel) = xml[cursor..].find('<') else {
            return Err(GameError::InvalidInput(format!("unclosed <{name}> tag")));
        };
        let pos = cursor + lt_rel;
        if xml[pos..].starts_with("<!--") {
            let end = xml[pos..]
                .find("-->")
                .ok_or_else(|| GameError::InvalidInput("unterminated XML comment".into()))?;
            cursor = pos + end + 3;
            continue;
        }
        if xml[pos..].starts_with("<?") {
            let end = xml[pos..]
                .find("?>")
                .ok_or_else(|| GameError::InvalidInput("unterminated XML PI".into()))?;
            cursor = pos + end + 2;
            continue;
        }
        let next_end = find_tag_end(xml, pos + 1)
            .ok_or_else(|| GameError::InvalidInput(format!("unterminated tag at byte {pos}")))?;
        let slice = &xml[pos..next_end];
        if slice.starts_with("</") {
            let close_name = slice[2..slice.len() - 1].trim();
            if close_name == name {
                depth -= 1;
                if depth == 0 {
                    return Ok(Span {
                        name_start,
                        name_end,
                        open_end: tag_end,
                        inner_start: tag_end,
                        inner_end: pos,
                        full_start: start,
                        full_end: next_end,
                        self_closing: false,
                    });
                }
            }
        } else if !slice.trim_end().ends_with("/>") {
            let mut cn_end = pos + 1;
            while cn_end < next_end
                && !bytes[cn_end].is_ascii_whitespace()
                && bytes[cn_end] != b'>'
                && bytes[cn_end] != b'/'
            {
                cn_end += 1;
            }
            if &xml[pos + 1..cn_end] == name {
                depth += 1;
            }
        }
        cursor = next_end;
    }

    Err(GameError::InvalidInput(format!("unclosed <{name}> tag")))
}

fn direct_children(
    xml: &str,
    range_start: usize,
    range_end: usize,
) -> Result<Vec<Span>, GameError> {
    let mut children = Vec::new();
    let mut pos = range_start;
    while pos < range_end {
        pos = skip_ws_and_specials(xml, pos)?;
        if pos >= range_end {
            break;
        }
        if !xml[pos..].starts_with('<') {
            if let Some(next_lt) = xml[pos..range_end].find('<') {
                pos += next_lt;
                continue;
            }
            break;
        }
        if xml[pos..].starts_with("</") {
            break;
        }
        let elem = parse_element_at(xml, pos)?;
        pos = elem.full_end;
        children.push(elem);
    }
    Ok(children)
}

fn find_root_propertylist(xml: &str) -> Result<Span, GameError> {
    let mut pos = skip_ws_and_specials(xml, 0)?;
    while pos < xml.len() {
        if xml[pos..].starts_with("<PropertyList") {
            return parse_element_at(xml, pos);
        }
        if let Some(next_lt) = xml[pos + 1..].find('<') {
            pos = skip_ws_and_specials(xml, pos + 1 + next_lt)?;
        } else {
            break;
        }
    }
    Err(GameError::InvalidInput(
        "missing <PropertyList> root element in FlightGear XML".into(),
    ))
}

fn span_inner_trimmed(xml: &str, span: Span) -> String {
    if span.self_closing {
        String::new()
    } else {
        xml[span.inner_start..span.inner_end].trim().to_string()
    }
}

fn parse_binding_span(xml: &str, span: Span) -> Result<Option<FgBindingInfo>, GameError> {
    if span.self_closing {
        return Ok(None);
    }
    let mut command = String::new();
    let mut script = None;
    let mut property = None;
    for child in direct_children(xml, span.inner_start, span.inner_end)? {
        let cname = &xml[child.name_start..child.name_end];
        let val = span_inner_trimmed(xml, child);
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
        let cname = &xml[child.name_start..child.name_end];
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

fn parse_fg_key_span(xml: &str, key_span: Span) -> Result<Vec<FgKeyEntry>, GameError> {
    let tag = &xml[key_span.full_start..key_span.open_end];
    let code_opt = extract_attr(tag, "n").and_then(|s| s.trim().parse::<u16>().ok());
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
    let mut nested_mods: Vec<(String, Span)> = Vec::new();

    for ch in children {
        let cname = &xml[ch.name_start..ch.name_end];
        match cname {
            "name" => fg_name = span_inner_trimmed(xml, ch),
            "desc" => desc = span_inner_trimmed(xml, ch),
            "binding" => {
                if let Some(b) = parse_binding_span(xml, ch)? {
                    direct_bindings.push(b);
                }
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

    let Some(base_x56) =
        fg_key_to_x56(Some(code), Some(fg_name.as_str()).filter(|s| !s.is_empty()))
    else {
        return Ok(Vec::new());
    };

    let mut entries = Vec::new();
    if !direct_bindings.is_empty() || nested_mods.is_empty() {
        entries.push(FgKeyEntry {
            code,
            fg_name: fg_name.clone(),
            desc: desc.clone(),
            chord: FgKeyChord::new(base_x56.clone(), marker_ctrl, marker_shift, marker_alt),
            bindings: direct_bindings,
            nested_mod_tag: None,
        });
    }

    for (mod_tag, mod_span) in nested_mods {
        let mut mod_desc = desc.clone();
        let mut mod_bindings = Vec::new();
        for sub in direct_children(xml, mod_span.inner_start, mod_span.inner_end)? {
            let sname = &xml[sub.name_start..sub.name_end];
            if sname == "desc" {
                mod_desc = span_inner_trimmed(xml, sub);
            } else if sname == "binding" {
                if let Some(b) = parse_binding_span(xml, sub)? {
                    mod_bindings.push(b);
                }
            }
        }
        let (c, s, a) = match mod_tag.as_str() {
            "mod-ctrl" => (true, false, false),
            "mod-shift" => (false, true, false),
            "mod-alt" => (false, false, true),
            _ => (false, false, false),
        };
        entries.push(FgKeyEntry {
            code,
            fg_name: fg_name.clone(),
            desc: mod_desc,
            chord: FgKeyChord::new(base_x56.clone(), c, s, a),
            bindings: mod_bindings,
            nested_mod_tag: Some(mod_tag),
        });
    }

    Ok(entries)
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
            let cname = &xml[child.name_start..child.name_end];
            let ctag = &xml[child.full_start..child.open_end];
            match cname {
                "name" => {
                    let n = span_inner_trimmed(xml, child);
                    if !n.is_empty() {
                        device_names.push(n);
                    }
                }
                "button" => {
                    if let Some(idx) =
                        extract_attr(ctag, "n").and_then(|s| s.trim().parse::<u8>().ok())
                    {
                        let mut desc = String::new();
                        let bindings = if child.self_closing {
                            Vec::new()
                        } else {
                            for sub in direct_children(xml, child.inner_start, child.inner_end)? {
                                if &xml[sub.name_start..sub.name_end] == "desc" {
                                    desc = span_inner_trimmed(xml, sub);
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
    pub fn set_key_action_chord(
        &mut self,
        action_spec: &str,
        chord: &FgKeyChord,
    ) -> Result<(), GameError> {
        let (fg_code, fg_name) = chord.to_fg_code_and_name().ok_or_else(|| {
            GameError::InvalidInput(format!("unsupported FlightGear key '{}'", chord.key))
        })?;

        let matched_entry = self.resolve_key_entry(action_spec).cloned();
        let root = find_root_propertylist(&self.raw_xml)?;
        if root.self_closing {
            return Err(GameError::InvalidInput(
                "cannot insert <key> into self-closing <PropertyList />".into(),
            ));
        }

        if let Some(target) = matched_entry {
            if target.nested_mod_tag.is_none() {
                for key_span in direct_children(&self.raw_xml, root.inner_start, root.inner_end)? {
                    if &self.raw_xml[key_span.name_start..key_span.name_end] != "key" {
                        continue;
                    }
                    let entries = parse_fg_key_span(&self.raw_xml, key_span)?;
                    if !entries
                        .iter()
                        .any(|e| e.nested_mod_tag.is_none() && e.matches_action_spec(action_spec))
                    {
                        continue;
                    }

                    // 1. Update n="..." on <key ...>
                    let new_open = replace_or_insert_attr(
                        &self.raw_xml[key_span.full_start..key_span.open_end],
                        "n",
                        &fg_code.to_string(),
                    );
                    let len_delta = new_open.len() as isize
                        - (key_span.open_end - key_span.full_start) as isize;
                    self.raw_xml
                        .replace_range(key_span.full_start..key_span.open_end, &new_open);

                    let adjusted_inner_start = (key_span.inner_start as isize + len_delta) as usize;
                    let adjusted_inner_end = (key_span.inner_end as isize + len_delta) as usize;

                    let children =
                        direct_children(&self.raw_xml, adjusted_inner_start, adjusted_inner_end)?;

                    // 2. Patch children in reverse order (removing old <mod-*> markers and updating <name>)
                    let mut saw_name = false;

                    for ch in children.into_iter().rev() {
                        let cname = &self.raw_xml[ch.name_start..ch.name_end];
                        if cname == "name" {
                            saw_name = true;
                            if ch.self_closing {
                                let repl = format!("<name>{}</name>", xml_escape_text(&fg_name));
                                self.raw_xml
                                    .replace_range(ch.full_start..ch.full_end, &repl);
                            } else {
                                self.raw_xml.replace_range(
                                    ch.inner_start..ch.inner_end,
                                    &xml_escape_text(&fg_name),
                                );
                            }
                        } else if cname == "mod-ctrl" || cname == "mod-shift" || cname == "mod-alt"
                        {
                            let is_marker = ch.self_closing
                                || direct_children(&self.raw_xml, ch.inner_start, ch.inner_end)?
                                    .is_empty();
                            if is_marker {
                                // Remove old marker tag (and preceding horizontal indent + newline if whole line)
                                let mut rm_start = ch.full_start;
                                while rm_start > adjusted_inner_start
                                    && matches!(self.raw_xml.as_bytes()[rm_start - 1], b' ' | b'\t')
                                {
                                    rm_start -= 1;
                                }
                                if rm_start > adjusted_inner_start
                                    && self.raw_xml.as_bytes()[rm_start - 1] == b'\n'
                                {
                                    rm_start -= 1;
                                }
                                self.raw_xml.replace_range(rm_start..ch.full_end, "");
                            }
                        }
                    }

                    // Re-locate insertion point for <name> / <mod-*>
                    let root2 = find_root_propertylist(&self.raw_xml)?;
                    if let Some(updated_key) =
                        direct_children(&self.raw_xml, root2.inner_start, root2.inner_end)?
                            .into_iter()
                            .find(|s| s.full_start == key_span.full_start)
                    {
                        let kids2 = direct_children(
                            &self.raw_xml,
                            updated_key.inner_start,
                            updated_key.inner_end,
                        )?;
                        let mut mod_tags = String::new();
                        if chord.ctrl {
                            mod_tags.push_str("\n\t\t<mod-ctrl/>");
                        }
                        if chord.shift {
                            mod_tags.push_str("\n\t\t<mod-shift/>");
                        }
                        if chord.alt {
                            mod_tags.push_str("\n\t\t<mod-alt/>");
                        }

                        if !saw_name {
                            let name_xml = format!(
                                "\n\t\t<name>{}</name>{mod_tags}",
                                xml_escape_text(&fg_name)
                            );
                            let desc_start = kids2
                                .iter()
                                .find(|s| &self.raw_xml[s.name_start..s.name_end] == "desc")
                                .map(|s| s.full_start);
                            let pos = desc_start.unwrap_or(updated_key.inner_start);
                            self.raw_xml.insert_str(pos, &name_xml);
                        } else if !mod_tags.is_empty() {
                            if let Some(name_span) = kids2
                                .iter()
                                .find(|s| &self.raw_xml[s.name_start..s.name_end] == "name")
                            {
                                self.raw_xml.insert_str(name_span.full_end, &mod_tags);
                            }
                        }
                    }

                    return self.resync();
                }
            }
        }

        let desc_label = action_spec
            .trim()
            .strip_prefix("key:")
            .map(|_| format!("Action {action_spec}"))
            .unwrap_or_else(|| action_spec.trim().to_string());
        let mut mod_block = String::new();
        if chord.ctrl {
            mod_block.push_str("\t\t<mod-ctrl/>\n");
        }
        if chord.shift {
            mod_block.push_str("\t\t<mod-shift/>\n");
        }
        if chord.alt {
            mod_block.push_str("\t\t<mod-alt/>\n");
        }
        let new_key_xml = format!(
            "\t<key n=\"{fg_code}\">\n\t\t<name>{}</name>\n{mod_block}\t\t<desc>{}</desc>\n\t\t<binding>\n\t\t\t<command>null</command>\n\t\t</binding>\n\t</key>\n",
            xml_escape_text(&fg_name),
            xml_escape_text(&desc_label),
        );
        self.raw_xml.insert_str(root.inner_end, &new_key_xml);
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
            if &self.raw_xml[btn_span.name_start..btn_span.name_end] != "button" {
                continue;
            }
            let tag = &self.raw_xml[btn_span.full_start..btn_span.open_end];
            let idx = extract_attr(tag, "n").and_then(|s| s.trim().parse::<u8>().ok());
            if idx != Some(button_index) || btn_span.self_closing {
                continue;
            }

            let sub_spans =
                direct_children(&self.raw_xml, btn_span.inner_start, btn_span.inner_end)?;
            for sub in sub_spans.into_iter().rev() {
                let sname = &self.raw_xml[sub.name_start..sub.name_end];
                if sname == "binding" || sname == "mod-up" || sname == "mod-down" {
                    let mut rm_start = sub.full_start;
                    while rm_start > btn_span.inner_start
                        && matches!(self.raw_xml.as_bytes()[rm_start - 1], b' ' | b'\t')
                    {
                        rm_start -= 1;
                    }
                    if rm_start > btn_span.inner_start
                        && self.raw_xml.as_bytes()[rm_start - 1] == b'\n'
                    {
                        rm_start -= 1;
                    }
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
                let bindings = prog.bindings_for_mut(slot);
                for cell in bindings.cells.values_mut() {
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
            let target_bindings = prog.bindings_for_mut(target_mode);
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

                let already_assigned = target_bindings
                    .cells
                    .get(&button_id)
                    .is_some_and(CommandCell::is_assigned);
                if already_assigned && !overwrite {
                    report.cells_skipped += 1;
                    continue;
                }

                let action_label = key_entry.primary_action_label();
                let mut new_cell = CommandCell {
                    button_id: button_id.clone(),
                    name: action_label.clone(),
                    keys: key_entry.chord.to_x56_keys(),
                    steps: Vec::new(),
                    ed_actions: Vec::new(),
                    game_actions: BTreeMap::new(),
                };
                new_cell.set_actions_for_game(FG_GAME_SLUG, vec![action_label]);
                target_bindings.cells.insert(button_id, new_cell);
                report.cells_imported += 1;
            }
        }
    }

    if profile.target_game.is_none() {
        profile.target_game = Some(FG_GAME_SLUG.to_string());
    }

    let assigned_chords: BTreeSet<FgKeyChord> = ModeSlot::ALL
        .into_iter()
        .flat_map(|m| prog.bindings_for(m).cells.values())
        .filter(|c| c.is_assigned() && !c.is_sequence())
        .filter_map(|c| FgKeyChord::from_x56_keys(&c.keys).ok())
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
    fs::write(&output_path, doc.to_xml()).map_err(|source| GameError::Io {
        path: output_path.clone(),
        source,
    })?;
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
        fs::write(output_path, doc.to_xml()).map_err(|source| GameError::Io {
            path: output_path.to_path_buf(),
            source,
        })?;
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
        assert!(out_xml.contains("<mod-ctrl/>"));
        assert!(out_xml.contains("<mod-shift/>"));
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
}
