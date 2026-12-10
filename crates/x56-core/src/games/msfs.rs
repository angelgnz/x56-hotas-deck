//! Adaptador de Microsoft Flight Simulator 2020/2024 (`inputprofile_*.xml` / `.xml`) para `x56linux`.
//!
//! Soporta autodetección en carpetas de Steam/Proton (`AppID 1250410` y `2537590`) o mediante
//! `X56_MSFS_DIR`, detección de dispositivo Stick/Throttle desde `<Device ProductName="..." GUID="...">`,
//! parser y parcheador XML sin pérdidas para `<Model>` / `<Device>` / `<Context>` / `<Action>`,
//! auditoría de conflictos con Interfaz 0 (`BUTTON_1..33`, `POV_*`), importación hacia TOML
//! y exportación/inyección con copia de seguridad `.bak`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use x56_hid::DeviceKind;

use crate::buttons::{catalog_for_device, CommandCell, ModeSlot};
use crate::profile::FullProfile;

use super::common::{
    backup_file_if_exists, dedup_canonical_dirs, sanitize_file_stem, scancode_to_x56_key,
    steam_userdata_app_dirs, x56_key_to_scancode,
};
use super::elite::ImportMode;
use super::{
    ActionMismatch, CellActionLink, GameAdapter, GameAuditReport, GameBindingFile,
    GameCapabilities, GameDescriptor, GameError, GameExportOptions, GameExportReport, GameId,
    GameImportOptions, GameImportReport, GameInstallation, Interface0Conflict, MissingKeyIssue,
    NativeHoldInfo,
};

/// Plantilla integrada de MSFS 2020/2024 (`examples/X56DeckMsfs.xml`).
pub const BUILTIN_MSFS_TEMPLATE_XML: &str = include_str!("../../../../examples/X56DeckMsfs.xml");

const MSFS_GAME_SLUG: &str = "msfs";
const MSFS_2020_APP_ID: &str = "1250410";
const MSFS_2024_APP_ID: &str = "2537590";

// ---------------------------------------------------------------------------
// Autodetección Steam / Proton (AppID 1250410 / 2537590)
// ---------------------------------------------------------------------------

/// Detecta carpetas de perfiles de entrada de MSFS 2020/2024 (`X56_MSFS_DIR` y Steam userdata).
pub fn detect_msfs_installations() -> Vec<GameInstallation> {
    let mut candidate_dirs: Vec<(PathBuf, String)> = Vec::new();

    if let Ok(env_dir) = std::env::var("X56_MSFS_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            candidate_dirs.push((PathBuf::from(trimmed), "Custom".to_string()));
        }
    }

    for dir in steam_userdata_app_dirs(MSFS_2020_APP_ID) {
        candidate_dirs.push((dir, "Steam / Proton (MSFS 2020)".to_string()));
    }
    for dir in steam_userdata_app_dirs(MSFS_2024_APP_ID) {
        candidate_dirs.push((dir, "Steam / Proton (MSFS 2024)".to_string()));
    }

    let mut installations = Vec::new();
    for (dir, runtime_tag) in dedup_canonical_dirs(candidate_dirs) {
        if let Ok(inst) = inspect_msfs_dir(&dir, &runtime_tag) {
            installations.push(inst);
        }
    }
    installations
}

fn is_msfs_candidate_file(file_name: &str) -> bool {
    !file_name.contains(".bak")
        && (file_name.ends_with(".xml") || file_name.starts_with("inputprofile_"))
}

/// Inspecciona una carpeta de perfiles XML de MSFS 2020/2024.
pub fn inspect_msfs_dir(dir: &Path, runtime_tag: &str) -> Result<GameInstallation, GameError> {
    if !dir.is_dir() {
        return Err(GameError::ConfigDirNotFound(GameId::Msfs));
    }

    let mut candidate_paths = Vec::new();
    let entries = fs::read_dir(dir).map_err(|source| GameError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if is_msfs_candidate_file(file_name) {
            candidate_paths.push((file_name.to_string(), path));
        }
    }
    candidate_paths.sort_by(|a, b| a.0.cmp(&b.0));

    let mut files = Vec::new();
    let mut sub_targets_set = BTreeSet::new();
    let mut warnings = Vec::new();
    let mut active_file: Option<PathBuf> = None;

    for (file_name, path) in candidate_paths {
        match fs::read_to_string(&path) {
            Ok(xml) => match MsfsProfileDocument::parse(&xml) {
                Ok(doc) => {
                    for ctx in &doc.contexts {
                        sub_targets_set.insert(ctx.clone());
                    }
                    let label = if !doc.profile_name.trim().is_empty() {
                        doc.profile_name.clone()
                    } else {
                        file_name.trim_end_matches(".xml").to_string()
                    };
                    let is_active = active_file.is_none();
                    if is_active {
                        active_file = Some(path.clone());
                    }
                    files.push(GameBindingFile {
                        path,
                        file_name,
                        label,
                        version_label: doc.version.clone(),
                        is_active,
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

    Ok(GameInstallation {
        game: GameId::Msfs,
        config_dir: dir.to_path_buf(),
        runtime_tag: runtime_tag.to_string(),
        active_file,
        files,
        sub_targets: sub_targets_set.into_iter().collect(),
        warnings,
    })
}

// ---------------------------------------------------------------------------
// Acordes de teclado (scancodes Linux/DIK <-> x56linux) y botones X56
// ---------------------------------------------------------------------------

fn normalize_scancode(code: u16) -> Option<u16> {
    scancode_to_x56_key(code).and_then(x56_key_to_scancode)
}

fn is_msfs_modifier_scancode(code: u16) -> bool {
    matches!(code, 29 | 42 | 54 | 56 | 97 | 100)
}

fn msfs_modifier_rank(code: u16) -> (u8, u16) {
    let rank = match code {
        29 => 0,  // LCtrl
        97 => 1,  // RCtrl
        56 => 2,  // LAlt
        100 => 3, // RAlt
        42 => 4,  // LShift
        54 => 5,  // RShift
        _ => 6,
    };
    (rank, code)
}

fn msfs_key_alias_to_scancode(name: &str) -> Option<u16> {
    let up = name.trim().to_ascii_uppercase();
    let stripped = up.strip_prefix("KEY_").unwrap_or(&up);
    let normalized = match stripped {
        "LCONTROL" => "LCTRL",
        "RCONTROL" => "RCTRL",
        "OEM_1" => "SEMICOLON",
        "OEM_2" | "DIVIDE" => "SLASH",
        "OEM_3" => "GRAVE",
        "OEM_4" => "LEFTBRACKET",
        "OEM_5" => "BACKSLASH",
        "OEM_6" => "RIGHTBRACKET",
        "OEM_7" => "APOSTROPHE",
        "OEM_PLUS" => "EQUALS",
        "OEM_MINUS" => "MINUS",
        "OEM_COMMA" => "COMMA",
        "OEM_PERIOD" => "PERIOD",
        "PRIOR" => "PAGEUP",
        "NEXT" => "PAGEDOWN",
        other => other,
    };
    x56_key_to_scancode(normalized)
}

/// Acorde de teclado normalizado en formato de scancodes MSFS (`<KEY Information="...">code</KEY>`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MsfsKeyChord {
    pub key: u16,
    pub modifiers: Vec<u16>,
}

impl MsfsKeyChord {
    pub fn normalized(key: u16, mut modifiers: Vec<u16>) -> Self {
        modifiers.sort_by_key(|&m| msfs_modifier_rank(m));
        modifiers.dedup();
        Self { key, modifiers }
    }

    pub fn from_scancodes(codes: &[u16]) -> Option<Self> {
        if codes.is_empty() {
            return None;
        }
        let mut norm = Vec::with_capacity(codes.len());
        for &raw in codes {
            norm.push(normalize_scancode(raw)?);
        }

        let mut modifiers = Vec::new();
        let mut primary: Option<u16> = None;
        for (idx, &code) in norm.iter().enumerate() {
            let is_last = idx + 1 == norm.len();
            if is_msfs_modifier_scancode(code) && (!is_last || primary.is_some()) {
                modifiers.push(code);
            } else if let Some(prev) = primary.replace(code) {
                modifiers.push(prev);
            }
        }
        let key = primary?;
        Some(Self::normalized(key, modifiers))
    }

    pub fn from_x56_keys(keys: &[String]) -> Result<Self, GameError> {
        if keys.is_empty() {
            return Err(GameError::InvalidInput(
                "cannot convert empty key chord for MSFS".into(),
            ));
        }
        let mut codes = Vec::with_capacity(keys.len());
        for k in keys {
            let code = msfs_key_alias_to_scancode(k)
                .ok_or_else(|| GameError::InvalidInput(format!("unsupported MSFS key '{k}'")))?;
            codes.push(code);
        }
        Self::from_scancodes(&codes)
            .ok_or_else(|| GameError::InvalidInput("cannot normalize MSFS key chord".into()))
    }

    pub fn to_scancodes(&self) -> Vec<u16> {
        let mut out = Vec::with_capacity(self.modifiers.len() + 1);
        out.extend_from_slice(&self.modifiers);
        out.push(self.key);
        out
    }

    pub fn to_x56_keys(&self) -> Vec<String> {
        self.to_scancodes()
            .into_iter()
            .filter_map(|c| scancode_to_x56_key(c).map(String::from))
            .collect()
    }

    pub fn display_string(&self) -> String {
        self.to_x56_keys().join(" + ")
    }

    pub fn to_xml_keys(&self, indent: &str) -> String {
        self.to_scancodes()
            .into_iter()
            .filter_map(|code| {
                let info = scancode_to_x56_key(code)?;
                Some(format!(
                    "{indent}<KEY Information=\"{}\">{code}</KEY>",
                    xml_escape_attr(info)
                ))
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Detecta el tipo de unidad X56 a partir de `ProductName` / `DeviceName` y `GUID`.
pub fn detect_x56_kind_from_device(product_name: &str, guid: &str) -> DeviceKind {
    let prod_low = product_name.to_ascii_lowercase();
    let guid_low = guid.to_ascii_lowercase();
    if prod_low.contains("throttle")
        || guid_low.contains("a2210738")
        || guid_low.contains("a22106a3")
    {
        DeviceKind::Throttle
    } else {
        DeviceKind::Stick
    }
}

/// Resuelve un token de botón MSFS (`BUTTON_1..33`, `POV_UP/RIGHT/DOWN/LEFT`) a `button_id` de `x56-core`.
pub fn msfs_joy_token_to_button_id(token: &str, device: DeviceKind) -> Option<String> {
    let up = token.trim().to_ascii_uppercase();
    if up.is_empty() {
        return None;
    }

    let (lookup_device, target_index) = if let Some(rest) = up
        .strip_prefix("BUTTON_")
        .or_else(|| up.strip_prefix("JOY_BUTTON_"))
        .or_else(|| up.strip_prefix("JOY_BUTTON"))
    {
        let n: u8 = rest.parse().ok()?;
        let idx = n.checked_sub(1)?;
        (device, idx)
    } else {
        let pov_idx = match up.as_str() {
            "POV_UP" | "POV1_UP" | "HAT_UP" => 100,
            "POV_RIGHT" | "POV1_RIGHT" | "HAT_RIGHT" => 101,
            "POV_DOWN" | "POV1_DOWN" | "HAT_DOWN" => 102,
            "POV_LEFT" | "POV1_LEFT" | "HAT_LEFT" => 103,
            _ => return None,
        };
        (DeviceKind::Stick, pov_idx)
    };

    catalog_for_device(lookup_device)
        .into_iter()
        .find(|d| d.index == target_index)
        .map(|d| d.id)
}

// ---------------------------------------------------------------------------
// Parser XML sin pérdidas y parcheador quirúrgico para MSFS
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MsfsKeyItem {
    pub information: Option<String>,
    pub id_attr: Option<String>,
    pub text: String,
}

impl MsfsKeyItem {
    /// Resuelve este `<KEY>` a un botón físico de Interfaz 0 si corresponde.
    pub fn as_joy_button_id(&self, device: DeviceKind) -> Option<String> {
        if let Some(id_attr) = &self.id_attr {
            if let Some(btn) = msfs_joy_token_to_button_id(id_attr, device) {
                return Some(btn);
            }
        }
        msfs_joy_token_to_button_id(&self.text, device)
    }

    /// Resuelve este `<KEY>` a un scancode Linux/DIK si representa una tecla de teclado.
    pub fn as_scancode(&self) -> Option<u16> {
        if let Some(id_attr) = &self.id_attr {
            let trimmed = id_attr.trim();
            if msfs_joy_token_to_button_id(trimmed, DeviceKind::Stick).is_some() {
                return None;
            }
            if let Some(code) = msfs_key_alias_to_scancode(trimmed) {
                return normalize_scancode(code);
            }
        }

        let trimmed = self.text.trim();
        if trimmed.is_empty() {
            return None;
        }
        if msfs_joy_token_to_button_id(trimmed, DeviceKind::Stick).is_some() {
            return None;
        }
        if let Ok(code) = trimmed.parse::<u16>() {
            return normalize_scancode(code);
        }
        msfs_key_alias_to_scancode(trimmed).and_then(normalize_scancode)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MsfsBindingGroup {
    pub device: DeviceKind,
    pub slot: String,
    pub keys: Vec<MsfsKeyItem>,
}

impl MsfsBindingGroup {
    pub fn as_keyboard_chord(&self) -> Option<MsfsKeyChord> {
        if self.keys.is_empty() {
            return None;
        }
        let mut codes = Vec::with_capacity(self.keys.len());
        for item in &self.keys {
            codes.push(item.as_scancode()?);
        }
        MsfsKeyChord::from_scancodes(&codes)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MsfsActionEntry {
    pub context: String,
    pub action: String,
    pub bindings: Vec<MsfsBindingGroup>,
}

/// Documento XML de perfil de MSFS 2020/2024 con mutaciones quirúrgicas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MsfsProfileDocument {
    pub raw_xml: String,
    pub profile_name: String,
    pub version: Option<String>,
    pub device_kind: DeviceKind,
    pub contexts: BTreeSet<String>,
    pub actions: BTreeMap<String, MsfsActionEntry>,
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

fn xml_escape_attr(val: &str) -> String {
    val.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn replace_or_insert_attr(open_tag: &str, attr_name: &str, value: &str) -> String {
    let escaped = xml_escape_attr(value);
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
                            escaped,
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
            "{} {attr_name}=\"{escaped}\" />",
            open_tag[..slash_gt].trim_end()
        )
    } else if let Some(gt) = open_tag.rfind('>') {
        format!("{} {attr_name}=\"{escaped}\">", &open_tag[..gt])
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

fn action_attr_name(tag: &str) -> Option<String> {
    extract_attr(tag, "ActionName")
        .or_else(|| extract_attr(tag, "ID"))
        .or_else(|| extract_attr(tag, "Name"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn context_attr_name(tag: &str) -> Option<String> {
    extract_attr(tag, "Name")
        .or_else(|| extract_attr(tag, "ContextName"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn parse_key_span(xml: &str, span: Span) -> MsfsKeyItem {
    let tag = &xml[span.full_start..span.open_end];
    let information = extract_attr(tag, "Information");
    let id_attr = extract_attr(tag, "Id").or_else(|| extract_attr(tag, "ID"));
    let text = if span.self_closing {
        String::new()
    } else {
        xml[span.inner_start..span.inner_end].trim().to_string()
    };
    MsfsKeyItem {
        information,
        id_attr,
        text,
    }
}

struct MsfsParseState {
    profile_name: String,
    version: Option<String>,
    primary_device: Option<DeviceKind>,
    contexts: BTreeSet<String>,
    actions: BTreeMap<String, MsfsActionEntry>,
}

fn parse_msfs_action_span(
    xml: &str,
    act_span: Span,
    context_name: &str,
    device_kind: DeviceKind,
    state: &mut MsfsParseState,
) -> Result<(), GameError> {
    let act_tag = &xml[act_span.full_start..act_span.open_end];
    let Some(action_name) = action_attr_name(act_tag) else {
        return Ok(());
    };

    let mut parsed_groups = Vec::new();
    if !act_span.self_closing {
        for sub in direct_children(xml, act_span.inner_start, act_span.inner_end)? {
            let sname = &xml[sub.name_start..sub.name_end];
            if sname == "Primary" || sname == "Secondary" {
                let mut keys = Vec::new();
                if !sub.self_closing {
                    for kspan in direct_children(xml, sub.inner_start, sub.inner_end)? {
                        if &xml[kspan.name_start..kspan.name_end] == "KEY" {
                            keys.push(parse_key_span(xml, kspan));
                        }
                    }
                }
                if !keys.is_empty() {
                    parsed_groups.push(MsfsBindingGroup {
                        device: device_kind,
                        slot: sname.to_string(),
                        keys,
                    });
                }
            } else if sname == "KEY" {
                parsed_groups.push(MsfsBindingGroup {
                    device: device_kind,
                    slot: "Primary".to_string(),
                    keys: vec![parse_key_span(xml, sub)],
                });
            }
        }
    }

    let full_key = format!("{context_name}:{action_name}");
    let entry = state
        .actions
        .entry(full_key)
        .or_insert_with(|| MsfsActionEntry {
            context: context_name.to_string(),
            action: action_name,
            bindings: Vec::new(),
        });
    entry.bindings.extend(parsed_groups);
    Ok(())
}

fn walk_msfs_spans(
    xml: &str,
    spans: &[Span],
    current_device: DeviceKind,
    current_context: Option<&str>,
    state: &mut MsfsParseState,
) -> Result<(), GameError> {
    for &span in spans {
        let name = &xml[span.name_start..span.name_end];
        let tag = &xml[span.full_start..span.open_end];
        match name {
            "Model" | "Profile" | "InputProfile" => {
                if state.profile_name.is_empty() {
                    if let Some(n) = extract_attr(tag, "Name") {
                        state.profile_name = n.trim().to_string();
                    }
                }
                if !span.self_closing {
                    let children = direct_children(xml, span.inner_start, span.inner_end)?;
                    walk_msfs_spans(xml, &children, current_device, current_context, state)?;
                }
            }
            "Version" => {
                if state.version.is_none() {
                    state.version = extract_attr(tag, "Num");
                }
            }
            "FriendlyName" => {
                if !span.self_closing {
                    let txt = xml[span.inner_start..span.inner_end].trim();
                    if !txt.is_empty() {
                        state.profile_name = txt.to_string();
                    }
                }
            }
            "Device" => {
                let prod = extract_attr(tag, "ProductName")
                    .or_else(|| extract_attr(tag, "DeviceName"))
                    .unwrap_or_default();
                let guid = extract_attr(tag, "GUID").unwrap_or_default();
                let dev_kind = detect_x56_kind_from_device(&prod, &guid);
                if state.primary_device.is_none() {
                    state.primary_device = Some(dev_kind);
                }
                if !span.self_closing {
                    let children = direct_children(xml, span.inner_start, span.inner_end)?;
                    walk_msfs_spans(xml, &children, dev_kind, current_context, state)?;
                }
            }
            "Context" => {
                let ctx_name = context_attr_name(tag).unwrap_or_else(|| "PLANE".to_string());
                state.contexts.insert(ctx_name.clone());
                if !span.self_closing {
                    let children = direct_children(xml, span.inner_start, span.inner_end)?;
                    walk_msfs_spans(xml, &children, current_device, Some(&ctx_name), state)?;
                }
            }
            "Action" => {
                let ctx = current_context.unwrap_or("PLANE");
                state.contexts.insert(ctx.to_string());
                parse_msfs_action_span(xml, span, ctx, current_device, state)?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn parse_msfs_xml(xml: &str) -> Result<MsfsParseState, GameError> {
    let top_spans = direct_children(xml, 0, xml.len())?;
    if top_spans.is_empty() {
        return Err(GameError::InvalidInput("empty MSFS XML document".into()));
    }

    let has_msfs_markers = top_spans.iter().any(|s| {
        matches!(
            &xml[s.name_start..s.name_end],
            "Model"
                | "Version"
                | "Device"
                | "Context"
                | "FriendlyName"
                | "Profile"
                | "InputProfile"
        )
    });
    if !has_msfs_markers {
        return Err(GameError::InvalidInput(
            "missing MSFS root elements (<Model>, <Version>, or <Device>)".into(),
        ));
    }

    let mut state = MsfsParseState {
        profile_name: String::new(),
        version: None,
        primary_device: None,
        contexts: BTreeSet::new(),
        actions: BTreeMap::new(),
    };
    walk_msfs_spans(xml, &top_spans, DeviceKind::Stick, None, &mut state)?;
    Ok(state)
}

impl MsfsProfileDocument {
    pub fn parse(xml: &str) -> Result<Self, GameError> {
        let state = parse_msfs_xml(xml)?;
        Ok(Self {
            raw_xml: xml.to_string(),
            profile_name: state.profile_name,
            version: state.version,
            device_kind: state.primary_device.unwrap_or(DeviceKind::Stick),
            contexts: state.contexts,
            actions: state.actions,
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
        Self::parse(BUILTIN_MSFS_TEMPLATE_XML)
    }

    pub fn to_xml(&self) -> &str {
        &self.raw_xml
    }

    fn resync(&mut self) -> Result<(), GameError> {
        let state = parse_msfs_xml(&self.raw_xml)?;
        self.profile_name = state.profile_name;
        self.version = state.version;
        self.device_kind = state.primary_device.unwrap_or(DeviceKind::Stick);
        self.contexts = state.contexts;
        self.actions = state.actions;
        Ok(())
    }

    /// Resuelve `"CONTEXT:ACTION"` o `"ACTION"` (priorizando `preferred_context` si existe).
    pub fn resolve_action_key(
        &self,
        spec: &str,
        preferred_context: Option<&str>,
    ) -> Option<String> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return None;
        }
        if self.actions.contains_key(trimmed) {
            return Some(trimmed.to_string());
        }
        if let Some((ctx, act)) = trimmed.split_once(':') {
            let ctx_t = ctx.trim();
            let act_t = act.trim();
            return self
                .actions
                .iter()
                .find(|(_, e)| {
                    e.context.eq_ignore_ascii_case(ctx_t) && e.action.eq_ignore_ascii_case(act_t)
                })
                .map(|(k, _)| k.clone());
        }
        if let Some(ctx) = preferred_context.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some((k, _)) = self.actions.iter().find(|(_, e)| {
                e.context.eq_ignore_ascii_case(ctx) && e.action.eq_ignore_ascii_case(trimmed)
            }) {
                return Some(k.clone());
            }
        }
        self.actions
            .iter()
            .find(|(_, e)| e.action == trimmed)
            .or_else(|| {
                self.actions
                    .iter()
                    .find(|(_, e)| e.action.eq_ignore_ascii_case(trimmed))
            })
            .map(|(k, _)| k.clone())
    }

    /// Actualiza `<FriendlyName>` y/o `<Model Name="...">`.
    pub fn set_profile_name(&mut self, name: &str) -> Result<(), GameError> {
        let clean = name.trim();
        let top = direct_children(&self.raw_xml, 0, self.raw_xml.len())?;

        let mut search_spans = top;
        if let Some(model_span) = search_spans
            .iter()
            .find(|s| matches!(&self.raw_xml[s.name_start..s.name_end], "Model" | "Profile"))
            .copied()
        {
            let new_open = replace_or_insert_attr(
                &self.raw_xml[model_span.full_start..model_span.open_end],
                "Name",
                clean,
            );
            self.raw_xml
                .replace_range(model_span.full_start..model_span.open_end, &new_open);

            let top_after = direct_children(&self.raw_xml, 0, self.raw_xml.len())?;
            if let Some(m_after) = top_after
                .iter()
                .find(|s| matches!(&self.raw_xml[s.name_start..s.name_end], "Model" | "Profile"))
            {
                if !m_after.self_closing {
                    search_spans =
                        direct_children(&self.raw_xml, m_after.inner_start, m_after.inner_end)?;
                }
            }
        }

        if let Some(fn_span) = search_spans
            .iter()
            .find(|s| &self.raw_xml[s.name_start..s.name_end] == "FriendlyName")
            .copied()
        {
            if !fn_span.self_closing {
                self.raw_xml
                    .replace_range(fn_span.inner_start..fn_span.inner_end, clean);
            }
        }

        self.resync()
    }

    /// Parchea o inserta el enlace `<Primary>` de teclado para `"CONTEXT:ACTION"` o `"ACTION"`.
    pub fn set_action_keyboard_binding(
        &mut self,
        action_spec: &str,
        default_context: Option<&str>,
        chord: &MsfsKeyChord,
    ) -> Result<(), GameError> {
        let resolved_key = self.resolve_action_key(action_spec, default_context);
        let fallback_ctx = default_context
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("PLANE");

        let (target_ctx, target_act) = if let Some(ref full) = resolved_key {
            let (c, a) = full.split_once(':').unwrap_or((fallback_ctx, full));
            (c.to_string(), a.to_string())
        } else if let Some((c, a)) = action_spec.trim().split_once(':') {
            (c.trim().to_string(), a.trim().to_string())
        } else {
            (fallback_ctx.to_string(), action_spec.trim().to_string())
        };

        if let Some(act_span) = self.find_action_span(&target_ctx, &target_act)? {
            if act_span.self_closing {
                let escaped_act = xml_escape_attr(&target_act);
                let keys_xml = chord.to_xml_keys("\t\t\t\t\t");
                let replacement = format!(
                    "<Action ActionName=\"{escaped_act}\" Flag=\"2\">\n\t\t\t\t<Primary>\n{keys_xml}\n\t\t\t\t</Primary>\n\t\t\t</Action>"
                );
                self.raw_xml
                    .replace_range(act_span.full_start..act_span.full_end, &replacement);
                return self.resync();
            }

            let sub_spans =
                direct_children(&self.raw_xml, act_span.inner_start, act_span.inner_end)?;
            if let Some(primary) = sub_spans
                .iter()
                .find(|s| &self.raw_xml[s.name_start..s.name_end] == "Primary")
            {
                let keys_xml = chord.to_xml_keys("\t\t\t\t\t");
                let new_primary = format!("<Primary>\n{keys_xml}\n\t\t\t\t</Primary>");
                self.raw_xml
                    .replace_range(primary.full_start..primary.full_end, &new_primary);
                return self.resync();
            }

            let keys_xml = chord.to_xml_keys("\t\t\t\t\t");
            let new_primary = format!("\n\t\t\t\t<Primary>\n{keys_xml}\n\t\t\t\t</Primary>");
            self.raw_xml.insert_str(act_span.inner_end, &new_primary);
            return self.resync();
        }

        let keys_xml = chord.to_xml_keys("\t\t\t\t\t");
        let escaped_act = xml_escape_attr(&target_act);
        let new_action = format!(
            "\t\t\t<Action ActionName=\"{escaped_act}\" Flag=\"2\">\n\t\t\t\t<Primary>\n{keys_xml}\n\t\t\t\t</Primary>\n\t\t\t</Action>\n\t\t"
        );

        if let Some(ctx_span) = self.find_context_span(&target_ctx)? {
            if !ctx_span.self_closing {
                self.raw_xml.insert_str(ctx_span.inner_end, &new_action);
                return self.resync();
            }
        }

        let escaped_ctx = xml_escape_attr(&target_ctx);
        let new_ctx_block =
            format!("\t\t<Context Name=\"{escaped_ctx}\">\n{new_action}</Context>\n\t");

        if let Some(insert_pos) = self.find_context_container_end()? {
            self.raw_xml.insert_str(insert_pos, &new_ctx_block);
            return self.resync();
        }

        self.raw_xml.push_str(&format!("\n{new_ctx_block}"));
        self.resync()
    }

    /// Elimina enlaces nativos de Interfaz 0 (`BUTTON_*` / `POV_*`) que colisionan con `target_button_id`.
    pub fn clear_x56_button_binding(
        &mut self,
        action_key: &str,
        target_button_id: &str,
    ) -> Result<bool, GameError> {
        let (target_ctx, target_act) = action_key.split_once(':').ok_or_else(|| {
            GameError::InvalidInput(format!("invalid MSFS action key '{action_key}'"))
        })?;

        let matches = self.find_all_action_spans(target_ctx, target_act)?;
        let mut changed = false;

        for (device_kind, act_span) in matches.into_iter().rev() {
            if act_span.self_closing {
                continue;
            }
            let sub_spans =
                direct_children(&self.raw_xml, act_span.inner_start, act_span.inner_end)?;
            for slot_span in sub_spans.into_iter().rev() {
                let slot_name = &self.raw_xml[slot_span.name_start..slot_span.name_end];
                if slot_name != "Primary" && slot_name != "Secondary" {
                    continue;
                }
                if slot_span.self_closing {
                    continue;
                }
                let key_spans: Vec<Span> =
                    direct_children(&self.raw_xml, slot_span.inner_start, slot_span.inner_end)?
                        .into_iter()
                        .filter(|s| &self.raw_xml[s.name_start..s.name_end] == "KEY")
                        .collect();
                if key_spans.is_empty() {
                    continue;
                }
                let conflicting: Vec<Span> = key_spans
                    .iter()
                    .copied()
                    .filter(|&ks| {
                        parse_key_span(&self.raw_xml, ks)
                            .as_joy_button_id(device_kind)
                            .as_deref()
                            == Some(target_button_id)
                    })
                    .collect();

                if conflicting.is_empty() {
                    continue;
                }

                if conflicting.len() == key_spans.len() {
                    let empty_slot = format!("<{slot_name} />");
                    self.raw_xml
                        .replace_range(slot_span.full_start..slot_span.full_end, &empty_slot);
                } else {
                    for ks in conflicting.into_iter().rev() {
                        self.raw_xml.replace_range(ks.full_start..ks.full_end, "");
                    }
                }
                changed = true;
            }
        }

        if changed {
            self.resync()?;
        }
        Ok(changed)
    }

    fn find_all_action_spans(
        &self,
        target_ctx: &str,
        target_act: &str,
    ) -> Result<Vec<(DeviceKind, Span)>, GameError> {
        let mut out = Vec::new();
        let top = direct_children(&self.raw_xml, 0, self.raw_xml.len())?;
        self.collect_action_spans_in(
            &top,
            DeviceKind::Stick,
            None,
            target_ctx,
            target_act,
            &mut out,
        )?;
        Ok(out)
    }

    fn collect_action_spans_in(
        &self,
        spans: &[Span],
        device_kind: DeviceKind,
        ctx_name: Option<&str>,
        target_ctx: &str,
        target_act: &str,
        out: &mut Vec<(DeviceKind, Span)>,
    ) -> Result<(), GameError> {
        for &span in spans {
            let name = &self.raw_xml[span.name_start..span.name_end];
            let tag = &self.raw_xml[span.full_start..span.open_end];
            match name {
                "Model" | "Profile" | "InputProfile" if !span.self_closing => {
                    let ch = direct_children(&self.raw_xml, span.inner_start, span.inner_end)?;
                    self.collect_action_spans_in(
                        &ch,
                        device_kind,
                        ctx_name,
                        target_ctx,
                        target_act,
                        out,
                    )?;
                }
                "Device" if !span.self_closing => {
                    let prod = extract_attr(tag, "ProductName")
                        .or_else(|| extract_attr(tag, "DeviceName"))
                        .unwrap_or_default();
                    let guid = extract_attr(tag, "GUID").unwrap_or_default();
                    let dk = detect_x56_kind_from_device(&prod, &guid);
                    let ch = direct_children(&self.raw_xml, span.inner_start, span.inner_end)?;
                    self.collect_action_spans_in(&ch, dk, ctx_name, target_ctx, target_act, out)?;
                }
                "Context" if !span.self_closing => {
                    let cname = context_attr_name(tag).unwrap_or_else(|| "PLANE".to_string());
                    let ch = direct_children(&self.raw_xml, span.inner_start, span.inner_end)?;
                    self.collect_action_spans_in(
                        &ch,
                        device_kind,
                        Some(&cname),
                        target_ctx,
                        target_act,
                        out,
                    )?;
                }
                "Action" => {
                    let cur_ctx = ctx_name.unwrap_or("PLANE");
                    if cur_ctx == target_ctx && action_attr_name(tag).as_deref() == Some(target_act)
                    {
                        out.push((device_kind, span));
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn find_action_span(
        &self,
        target_ctx: &str,
        target_act: &str,
    ) -> Result<Option<Span>, GameError> {
        Ok(self
            .find_all_action_spans(target_ctx, target_act)?
            .into_iter()
            .next()
            .map(|(_, s)| s))
    }

    fn find_context_span(&self, target_ctx: &str) -> Result<Option<Span>, GameError> {
        let top = direct_children(&self.raw_xml, 0, self.raw_xml.len())?;
        self.find_context_span_in(&top, target_ctx)
    }

    fn find_context_span_in(
        &self,
        spans: &[Span],
        target_ctx: &str,
    ) -> Result<Option<Span>, GameError> {
        for &span in spans {
            let name = &self.raw_xml[span.name_start..span.name_end];
            let tag = &self.raw_xml[span.full_start..span.open_end];
            if name == "Context" {
                if context_attr_name(tag).as_deref() == Some(target_ctx) {
                    return Ok(Some(span));
                }
            } else if matches!(name, "Model" | "Profile" | "InputProfile" | "Device")
                && !span.self_closing
            {
                let ch = direct_children(&self.raw_xml, span.inner_start, span.inner_end)?;
                if let Some(found) = self.find_context_span_in(&ch, target_ctx)? {
                    return Ok(Some(found));
                }
            }
        }
        Ok(None)
    }

    fn find_context_container_end(&self) -> Result<Option<usize>, GameError> {
        let top = direct_children(&self.raw_xml, 0, self.raw_xml.len())?;
        for &span in &top {
            let name = &self.raw_xml[span.name_start..span.name_end];
            if name == "Device" && !span.self_closing {
                return Ok(Some(span.inner_end));
            }
            if matches!(name, "Model" | "Profile" | "InputProfile") && !span.self_closing {
                let ch = direct_children(&self.raw_xml, span.inner_start, span.inner_end)?;
                if let Some(dev) = ch.iter().find(|s| {
                    &self.raw_xml[s.name_start..s.name_end] == "Device" && !s.self_closing
                }) {
                    return Ok(Some(dev.inner_end));
                }
                return Ok(Some(span.inner_end));
            }
        }
        Ok(None)
    }
}

// ---------------------------------------------------------------------------
// Auditoría, Importación, Exportación e Inyección
// ---------------------------------------------------------------------------

fn build_msfs_keyboard_index(
    doc: &MsfsProfileDocument,
    context_filter: Option<&str>,
) -> BTreeMap<MsfsKeyChord, Vec<String>> {
    let mut index: BTreeMap<MsfsKeyChord, Vec<String>> = BTreeMap::new();
    for (action_key, entry) in &doc.actions {
        if let Some(ctx) = context_filter.map(str::trim).filter(|s| !s.is_empty()) {
            if !entry.context.eq_ignore_ascii_case(ctx) {
                continue;
            }
        }
        for group in &entry.bindings {
            if let Some(chord) = group.as_keyboard_chord() {
                let list = index.entry(chord).or_default();
                if !list.contains(action_key) {
                    list.push(action_key.clone());
                }
            }
        }
    }
    index
}

fn entry_matches_chord(entry: &MsfsActionEntry, chord: &MsfsKeyChord) -> bool {
    entry
        .bindings
        .iter()
        .any(|g| g.as_keyboard_chord().as_ref() == Some(chord))
}

fn describe_entry_keyboard(entry: &MsfsActionEntry) -> String {
    let parts: Vec<String> = entry
        .bindings
        .iter()
        .filter_map(MsfsBindingGroup::as_keyboard_chord)
        .map(|c| c.display_string())
        .collect();
    if parts.is_empty() {
        "{unassigned}".to_string()
    } else {
        parts.join(" / ")
    }
}

pub fn audit_profile_against_msfs(
    profile: &FullProfile,
    doc: &MsfsProfileDocument,
) -> GameAuditReport {
    let mut report = GameAuditReport {
        game: GameId::Msfs,
        preset_name: doc.profile_name.clone(),
        keyboard_layout: None,
        ..GameAuditReport::default()
    };

    let chord_index = build_msfs_keyboard_index(doc, None);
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

                let cell_actions = cell.actions_for_game(MSFS_GAME_SLUG);
                if !cell_actions.is_empty() {
                    report.explicit_actions_count += 1;
                }

                if cell.is_sequence() {
                    let mut all_ok = true;
                    for step in cell.effective_steps() {
                        match MsfsKeyChord::from_x56_keys(&step.keys) {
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

                let Ok(chord) = MsfsKeyChord::from_x56_keys(&cell.keys) else {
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
                        let resolved = doc
                            .resolve_action_key(act_spec, None)
                            .and_then(|k| doc.actions.get(&k));
                        match resolved {
                            Some(entry) if entry_matches_chord(entry, &chord) => {}
                            Some(entry) => {
                                all_match = false;
                                report.mismatched_actions.push(ActionMismatch {
                                    mode,
                                    button_id: button_id.clone(),
                                    action: act_spec.clone(),
                                    toml_keys: chord.display_string(),
                                    game_keys: describe_entry_keyboard(entry),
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

    let mut joy_actions_by_btn: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (action_key, entry) in &doc.actions {
        for group in &entry.bindings {
            for key_item in &group.keys {
                if let Some(btn_id) = key_item.as_joy_button_id(group.device) {
                    let list = joy_actions_by_btn.entry(btn_id).or_default();
                    if !list.contains(action_key) {
                        list.push(action_key.clone());
                    }
                }
            }
        }
    }

    for (button_id, actions) in joy_actions_by_btn {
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

pub fn import_msfs_into_profile(
    profile: &mut FullProfile,
    doc: &MsfsProfileDocument,
    opts: &GameImportOptions,
) -> Result<GameImportReport, GameError> {
    let mut report = GameImportReport {
        game: GameId::Msfs,
        ..GameImportReport::default()
    };
    let sub_ctx = opts.sub_target.as_deref();
    let chord_index = build_msfs_keyboard_index(doc, sub_ctx);
    let prog = profile.programming.get_or_insert_with(Default::default);

    match opts.mode {
        ImportMode::LinkExisting {
            sync_keys_from_binds,
        } => {
            for slot in ModeSlot::ALL {
                let bindings = prog.bindings_for_mut(slot);
                for cell in bindings.cells.values_mut() {
                    if !cell.is_assigned() || cell.is_sequence() {
                        continue;
                    }
                    let current_actions = cell.actions_for_game(MSFS_GAME_SLUG);
                    if sync_keys_from_binds && !current_actions.is_empty() {
                        if let Some(first_act) = current_actions.first() {
                            if let Some(entry) = doc
                                .resolve_action_key(first_act, sub_ctx)
                                .and_then(|k| doc.actions.get(&k))
                            {
                                if let Some(c) = entry
                                    .bindings
                                    .iter()
                                    .find_map(MsfsBindingGroup::as_keyboard_chord)
                                {
                                    let new_keys = c.to_x56_keys();
                                    if new_keys != cell.keys {
                                        cell.keys = new_keys;
                                        report.cells_keys_synced += 1;
                                    }
                                }
                            }
                        }
                    }

                    if current_actions.is_empty() {
                        if let Ok(chord) = MsfsKeyChord::from_x56_keys(&cell.keys) {
                            if let Some(actions) = chord_index.get(&chord) {
                                cell.set_actions_for_game(MSFS_GAME_SLUG, actions.clone());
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
            let mut joy_to_actions: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for (action_key, entry) in &doc.actions {
                if let Some(ctx) = sub_ctx.map(str::trim).filter(|s| !s.is_empty()) {
                    if !entry.context.eq_ignore_ascii_case(ctx) {
                        continue;
                    }
                }
                for group in &entry.bindings {
                    for key_item in &group.keys {
                        if let Some(btn_id) = key_item.as_joy_button_id(group.device) {
                            let list = joy_to_actions.entry(btn_id).or_default();
                            if !list.contains(action_key) {
                                list.push(action_key.clone());
                            }
                        }
                    }
                }
            }

            let target_bindings = prog.bindings_for_mut(target_mode);
            for (button_id, actions) in joy_to_actions {
                let mut found_chord: Option<MsfsKeyChord> = None;
                for act in &actions {
                    if let Some(entry) = doc.actions.get(act) {
                        found_chord = entry
                            .bindings
                            .iter()
                            .find_map(MsfsBindingGroup::as_keyboard_chord);
                        if found_chord.is_some() {
                            break;
                        }
                    }
                }

                let Some(chord) = found_chord else {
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

                let display_name = actions
                    .first()
                    .and_then(|s| s.split(':').next_back())
                    .unwrap_or(&button_id)
                    .to_string();
                let mut new_cell = CommandCell {
                    button_id: button_id.clone(),
                    name: display_name,
                    keys: chord.to_x56_keys(),
                    steps: Vec::new(),
                    ed_actions: Vec::new(),
                    game_actions: BTreeMap::new(),
                };
                new_cell.set_actions_for_game(MSFS_GAME_SLUG, actions);
                target_bindings.cells.insert(button_id, new_cell);
                report.cells_imported += 1;
            }
        }
    }

    if profile.target_game.is_none() {
        profile.target_game = Some(MSFS_GAME_SLUG.to_string());
    }

    let assigned_chords: BTreeSet<MsfsKeyChord> = ModeSlot::ALL
        .into_iter()
        .flat_map(|m| prog.bindings_for(m).cells.values())
        .filter(|c| c.is_assigned() && !c.is_sequence())
        .filter_map(|c| MsfsKeyChord::from_x56_keys(&c.keys).ok())
        .collect();

    for (action_key, entry) in &doc.actions {
        if let Some(ctx) = sub_ctx.map(str::trim).filter(|s| !s.is_empty()) {
            if !entry.context.eq_ignore_ascii_case(ctx) {
                continue;
            }
        }
        if let Some(chord) = entry
            .bindings
            .iter()
            .find_map(MsfsBindingGroup::as_keyboard_chord)
        {
            if !assigned_chords.contains(&chord) {
                report
                    .unassigned_keyboard_actions
                    .push((action_key.clone(), chord.to_x56_keys()));
            }
        }
    }

    Ok(report)
}

pub fn export_profile_to_msfs(
    profile: &FullProfile,
    template: &MsfsProfileDocument,
    opts: &GameExportOptions,
) -> Result<(MsfsProfileDocument, GameExportReport), GameError> {
    let mut doc = template.clone();
    let target_name = opts
        .preset_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if template.profile_name.trim().is_empty() {
                "X56DeckMsfs"
            } else {
                template.profile_name.trim()
            }
        })
        .to_string();
    doc.set_profile_name(&target_name)?;

    let mut report = GameExportReport {
        game: GameId::Msfs,
        preset_name: doc.profile_name.clone(),
        ..GameExportReport::default()
    };

    let default_ctx = opts.sub_target.as_deref();
    let mut uinput_buttons = HashSet::new();

    if let Some(prog) = &profile.programming {
        for mode in ModeSlot::ALL {
            for (button_id, cell) in &prog.bindings_for(mode).cells {
                if !cell.is_assigned() {
                    continue;
                }
                uinput_buttons.insert(button_id.clone());

                let cell_actions = cell.actions_for_game(MSFS_GAME_SLUG);
                if cell_actions.is_empty() {
                    if !cell.is_sequence() {
                        report.unlinked_cells.push((mode, button_id.clone()));
                    }
                    continue;
                }
                if cell.is_sequence() {
                    continue;
                }

                let chord = MsfsKeyChord::from_x56_keys(&cell.keys)?;
                for act_spec in &cell_actions {
                    doc.set_action_keyboard_binding(act_spec, default_ctx, &chord)?;
                    if !report.actions_updated.contains(act_spec) {
                        report.actions_updated.push(act_spec.clone());
                    }
                }
            }
        }
    }

    if opts.strip_conflicting_interface0 && !uinput_buttons.is_empty() {
        let mut to_clear: Vec<(String, String)> = Vec::new();
        for (action_key, entry) in &doc.actions {
            for group in &entry.bindings {
                for key_item in &group.keys {
                    if let Some(btn_id) = key_item.as_joy_button_id(group.device) {
                        if uinput_buttons.contains(&btn_id) {
                            to_clear.push((action_key.clone(), btn_id));
                        }
                    }
                }
            }
        }

        for (action_key, btn_id) in to_clear {
            if doc.clear_x56_button_binding(&action_key, &btn_id)? {
                report.conflicts_stripped.push((action_key, btn_id));
            }
        }
    }

    Ok((doc, report))
}

pub fn install_msfs_to_dir(
    doc: &MsfsProfileDocument,
    dir: &Path,
    opts: &GameExportOptions,
    report: &mut GameExportReport,
) -> Result<PathBuf, GameError> {
    fs::create_dir_all(dir).map_err(|source| GameError::Io {
        path: dir.to_path_buf(),
        source,
    })?;

    let stem = sanitize_file_stem(&doc.profile_name, "X56DeckMsfs");
    let file_name = if stem.starts_with("inputprofile_") {
        format!("{stem}.xml")
    } else {
        format!("inputprofile_{stem}.xml")
    };
    let output_path = dir.join(file_name);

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
// Adaptador GameAdapter para MSFS 2020/2024
// ---------------------------------------------------------------------------

/// Adaptador unificado [`GameAdapter`] para Microsoft Flight Simulator 2020/2024.
pub struct MsfsAdapter;

impl MsfsAdapter {
    pub fn descriptor_static() -> GameDescriptor {
        GameDescriptor {
            id: GameId::Msfs,
            slug: GameId::Msfs.slug(),
            short_code: GameId::Msfs.short_code(),
            name: GameId::Msfs.display_name(),
            native_format: "input profiles (.xml)",
            platform_hint: "Steam / Proton (AppID 1250410 / 2537590)",
            capabilities: GameCapabilities {
                implemented: true,
                supports_auto_detect: true,
                supports_audit: true,
                supports_import: true,
                supports_export: true,
                supports_inject: true,
                supports_sub_target: true,
                supports_start_preset: false,
                supports_strip_interface0: true,
                file_extensions: &["xml"],
            },
        }
    }

    fn resolve_msfs_doc(file_path: Option<&Path>) -> Result<MsfsProfileDocument, GameError> {
        if let Some(path) = file_path {
            return MsfsProfileDocument::load_from_file(path);
        }
        for inst in detect_msfs_installations() {
            if let Some(active) = inst.active_file {
                if let Ok(doc) = MsfsProfileDocument::load_from_file(active) {
                    return Ok(doc);
                }
            }
        }
        MsfsProfileDocument::builtin_template()
    }
}

impl GameAdapter for MsfsAdapter {
    fn descriptor(&self) -> GameDescriptor {
        Self::descriptor_static()
    }

    fn detect(&self) -> Vec<GameInstallation> {
        detect_msfs_installations()
    }

    fn audit(
        &self,
        profile: &FullProfile,
        file_path: Option<&Path>,
    ) -> Result<GameAuditReport, GameError> {
        let doc = Self::resolve_msfs_doc(file_path)?;
        Ok(audit_profile_against_msfs(profile, &doc))
    }

    fn import(
        &self,
        profile: &mut FullProfile,
        file_path: Option<&Path>,
        opts: &GameImportOptions,
    ) -> Result<GameImportReport, GameError> {
        let doc = Self::resolve_msfs_doc(file_path)?;
        import_msfs_into_profile(profile, &doc, opts)
    }

    fn export_to_file(
        &self,
        profile: &FullProfile,
        template_path: Option<&Path>,
        output_path: &Path,
        opts: &GameExportOptions,
    ) -> Result<GameExportReport, GameError> {
        let template = Self::resolve_msfs_doc(template_path)?;
        let (doc, mut report) = export_profile_to_msfs(profile, &template, opts)?;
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
            detect_msfs_installations()
                .into_iter()
                .next()
                .map(|i| i.config_dir)
                .ok_or(GameError::ConfigDirNotFound(GameId::Msfs))?
        };
        let template = Self::resolve_msfs_doc(template_path)?;
        let (doc, mut report) = export_profile_to_msfs(profile, &template, opts)?;
        let _written = install_msfs_to_dir(&doc, &dir, opts, &mut report)?;
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buttons::{is_valid_key_name, ProgrammingProfile};
    use crate::games::common::unix_timestamp_secs;

    #[test]
    fn msfs_key_and_scancode_roundtrips_work_with_modifiers() {
        let keys = [
            "G", "L", "Z", "F5", "F8", "KP1", "KP7", "Space", "Enter", "Esc", "/", "End",
        ];
        for key in keys {
            let chord = MsfsKeyChord::from_x56_keys(&[key.to_string()]).expect("valid x56 key");
            let x56_back = chord.to_x56_keys();
            assert_eq!(x56_back.len(), 1);
            assert!(is_valid_key_name(&x56_back[0]));
            let reparsed =
                MsfsKeyChord::from_scancodes(&chord.to_scancodes()).expect("roundtrip scancode");
            assert_eq!(reparsed, chord);
        }

        let combo = MsfsKeyChord::from_x56_keys(&["LShift".into(), "LCtrl".into(), "F4".into()])
            .expect("multi-modifier chord");
        assert_eq!(combo.modifiers, vec![29, 42]);
        assert_eq!(combo.key, 62);
        assert_eq!(combo.to_x56_keys(), vec!["LCtrl", "LShift", "F4"]);
    }

    #[test]
    fn parses_builtin_template_contexts_devices_and_id_formats() {
        let doc = MsfsProfileDocument::builtin_template().expect("builtin MSFS template parses");
        assert_eq!(doc.profile_name, "X56DeckMsfs");
        assert_eq!(doc.device_kind, DeviceKind::Stick);
        assert!(doc.contexts.contains("PLANE"));
        assert!(doc.contexts.contains("MENU"));
        assert!(doc.contexts.contains("DRONE"));

        let gear = doc
            .actions
            .get("PLANE:KEY_GEAR_TOGGLE")
            .expect("KEY_GEAR_TOGGLE present");
        assert_eq!(
            gear.bindings[0].as_keyboard_chord(),
            Some(MsfsKeyChord::normalized(34, vec![]))
        );

        let rev = doc
            .actions
            .get("PLANE:KEY_TOGGLE_THRUST_REVERSERS")
            .expect("ID action format parses");
        assert_eq!(
            rev.bindings[0].as_keyboard_chord(),
            Some(MsfsKeyChord::normalized(60, vec![]))
        );

        let brakes = doc
            .actions
            .get("PLANE:KEY_BRAKES")
            .expect("KEY_BRAKES present");
        assert_eq!(
            brakes.bindings[0].keys[0]
                .as_joy_button_id(DeviceKind::Stick)
                .as_deref(),
            Some("stick_trigger")
        );

        assert_eq!(
            msfs_joy_token_to_button_id("BUTTON_33", DeviceKind::Throttle).as_deref(),
            Some("thr_sld")
        );
        assert_eq!(
            msfs_joy_token_to_button_id("POV_UP", DeviceKind::Stick).as_deref(),
            Some("stick_pov_up")
        );
    }

    #[test]
    fn detects_and_strips_interface0_conflicts_and_preserves_xml_losslessly() {
        let mut prof = FullProfile::new("MSFS Pilot");
        let prog = prof
            .programming
            .get_or_insert_with(ProgrammingProfile::default);

        // 1. Intentional Interface 0 conflict on stick_trigger (BUTTON_1 -> KEY_BRAKES)
        prog.set_cell(
            ModeSlot::M1,
            CommandCell {
                button_id: "stick_trigger".into(),
                name: "Brakes Conflict".into(),
                keys: vec![".".into()],
                steps: Vec::new(),
                ed_actions: Vec::new(),
                game_actions: BTreeMap::new(),
            },
        );

        // 2. Link explicitly to PLANE:KEY_GEAR_TOGGLE and change key to LCtrl + G
        let mut gear = CommandCell {
            button_id: "thr_sw_3".into(),
            name: "Landing Gear".into(),
            keys: vec!["LCtrl".into(), "G".into()],
            steps: Vec::new(),
            ed_actions: Vec::new(),
            game_actions: BTreeMap::new(),
        };
        gear.set_actions_for_game(MSFS_GAME_SLUG, vec!["PLANE:KEY_GEAR_TOGGLE".into()]);
        prog.set_cell(ModeSlot::M1, gear);

        let template = MsfsProfileDocument::builtin_template().unwrap();
        let pre_audit = audit_profile_against_msfs(&prof, &template);
        assert!(pre_audit
            .interface0_conflicts
            .iter()
            .any(|c| c.button_id == "stick_trigger"));
        assert!(pre_audit
            .mismatched_actions
            .iter()
            .any(|m| m.action == "PLANE:KEY_GEAR_TOGGLE"));

        let opts = GameExportOptions {
            preset_name: Some("MyMsfsPreset".into()),
            strip_conflicting_interface0: true,
            ..GameExportOptions::default()
        };
        let (exported, exp_report) = export_profile_to_msfs(&prof, &template, &opts).unwrap();
        assert_eq!(exported.profile_name, "MyMsfsPreset");
        assert!(exp_report
            .actions_updated
            .contains(&"PLANE:KEY_GEAR_TOGGLE".to_string()));
        assert!(!exp_report.conflicts_stripped.is_empty());

        // Lossless preservation of comments, Scale/Deadzone, and untouched contexts
        let out_xml = exported.to_xml();
        assert!(out_xml.contains("<!-- Native Interface 0 Holds -->"));
        assert!(out_xml.contains("<Scale Value=\"1.0\" />"));
        assert!(out_xml.contains("<Deadzone Value=\"0.0\" />"));
        assert!(out_xml.contains("<Context Name=\"MENU\">"));
        assert!(out_xml.contains("<Primary />"));

        let reparsed = MsfsProfileDocument::parse(out_xml).unwrap();
        let post_audit = audit_profile_against_msfs(&prof, &reparsed);
        assert!(post_audit.interface0_conflicts.is_empty());
        assert!(post_audit.mismatched_actions.is_empty());

        let gear_entry = reparsed.actions.get("PLANE:KEY_GEAR_TOGGLE").unwrap();
        assert_eq!(
            gear_entry.bindings[0].as_keyboard_chord(),
            Some(MsfsKeyChord::normalized(34, vec![29]))
        );
    }

    #[test]
    fn link_inspect_and_inject_creates_backup_and_sub_targets() {
        let mut prof = FullProfile::new("MSFS Link");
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
                name: "HDG Hold".into(),
                keys: vec!["LCtrl".into(), "H".into()],
                steps: Vec::new(),
                ed_actions: Vec::new(),
                game_actions: BTreeMap::new(),
            },
        );

        let adapter = MsfsAdapter;
        let import_rep = adapter
            .import(
                &mut prof,
                None,
                &GameImportOptions {
                    mode: ImportMode::LinkExisting {
                        sync_keys_from_binds: false,
                    },
                    sub_target: Some("PLANE".into()),
                },
            )
            .expect("MSFS link import succeeds");
        assert_eq!(import_rep.cells_linked, 2);
        assert_eq!(prof.target_game.as_deref(), Some(MSFS_GAME_SLUG));

        let unique = format!(
            "x56linux_msfs_test_{}_{}",
            std::process::id(),
            unix_timestamp_secs()
        );
        let dir = std::env::temp_dir().join(unique);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("inputprofile_X56MsfsInstall.xml"),
            BUILTIN_MSFS_TEMPLATE_XML,
        )
        .unwrap();

        let opts = GameExportOptions {
            preset_name: Some("X56MsfsInstall".into()),
            create_backup: true,
            ..GameExportOptions::default()
        };
        let exp_rep = adapter
            .inject(&prof, None, Some(&dir), &opts)
            .expect("inject succeeds");
        assert!(exp_rep.output_path.as_ref().is_some_and(|p| p.is_file()));
        assert!(exp_rep.backup_path.as_ref().is_some_and(|p| p.is_file()));

        let inst = inspect_msfs_dir(&dir, "Test").unwrap();
        assert!(!inst.files.is_empty());
        assert!(inst.sub_targets.contains(&"PLANE".to_string()));
        assert!(inst.sub_targets.contains(&"MENU".to_string()));
        assert!(inst.sub_targets.contains(&"DRONE".to_string()));

        let _ = fs::remove_dir_all(&dir);
    }
}
