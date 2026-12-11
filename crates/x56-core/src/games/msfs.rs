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

use crate::buttons::{catalog_for_device, BindingMode, CommandCell, ModeSlot};
use crate::profile::FullProfile;

use super::common::{
    atomic_write_file, backup_file_if_exists, dedup_canonical_dirs, detect_x56_device_kind,
    dik_scancode_to_x56_key, sanitize_file_stem, scancode_to_x56_key, steam_userdata_app_dirs,
    x56_key_to_dik_scancode,
};
use super::elite::ImportMode;
use super::xml::{
    direct_children, extract_attr, replace_or_insert_attr, xml_escape_attr, xml_escape_text,
    xml_unescape, Span,
};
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
    let mut priorities = Vec::new();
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
                    priorities.push(msfs_file_priority(&doc, &file_name, &label));
                    files.push(GameBindingFile {
                        path,
                        file_name,
                        label,
                        version_label: doc.version.clone(),
                        is_active: false,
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

    if let Some((best_idx, _)) = priorities
        .iter()
        .enumerate()
        .max_by_key(|(idx, &prio)| (prio, std::cmp::Reverse(*idx)))
    {
        if let Some(best) = files.get_mut(best_idx) {
            best.is_active = true;
            active_file = Some(best.path.clone());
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

/// Puntuación para elegir el archivo activo preferido dentro de una carpeta de MSFS:
/// prioriza perfiles X56/teclado frente a archivos alfabéticos de ratón o gamepad.
fn msfs_file_priority(doc: &MsfsProfileDocument, file_name: &str, label: &str) -> u8 {
    let fname_low = file_name.to_ascii_lowercase();
    let label_low = label.to_ascii_lowercase();
    let has_x56_tag = doc.device_kind.is_some()
        || fname_low.contains("x56")
        || fname_low.contains("x-56")
        || label_low.contains("x56")
        || label_low.contains("x-56");
    let has_keyboard_chords = doc.has_keyboard_bindings();

    if has_x56_tag && has_keyboard_chords {
        4
    } else if doc.is_keyboard_profile() || fname_low.contains("keyboard") {
        3
    } else if has_x56_tag {
        2
    } else if has_keyboard_chords {
        1
    } else {
        0
    }
}

// ---------------------------------------------------------------------------
// Acordes de teclado (scancodes DirectInput DIK <-> x56linux) y botones X56
// ---------------------------------------------------------------------------

fn normalize_scancode(code: u16) -> Option<u16> {
    dik_scancode_to_x56_key(code)
        .or_else(|| scancode_to_x56_key(code))
        .and_then(x56_key_to_dik_scancode)
}

fn is_msfs_modifier_scancode(code: u16) -> bool {
    matches!(code, 29 | 42 | 54 | 56 | 157 | 184 | 219 | 220)
}

fn msfs_modifier_rank(code: u16) -> (u8, u16) {
    let rank = match code {
        29 => 0,  // LCtrl
        157 => 1, // RCtrl
        56 => 2,  // LAlt
        184 => 3, // RAlt
        42 => 4,  // LShift
        54 => 5,  // RShift
        219 => 6, // Meta
        220 => 7, // RMeta
        _ => 8,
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
    x56_key_to_dik_scancode(normalized)
}

/// Acorde de teclado normalizado en formato de scancodes MSFS (`<KEY Information="...">code</KEY>`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MsfsKeyChord {
    pub key: u16,
    pub modifiers: Vec<u16>,
}

impl MsfsKeyChord {
    pub fn normalized(key: u16, mut modifiers: Vec<u16>) -> Self {
        modifiers.retain(|&m| m != key);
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
            .filter_map(|c| dik_scancode_to_x56_key(c).map(String::from))
            .collect()
    }

    pub fn display_string(&self) -> String {
        self.to_x56_keys().join(" + ")
    }

    pub fn to_xml_keys(&self, indent: &str) -> String {
        self.to_scancodes()
            .into_iter()
            .filter_map(|code| {
                let info = dik_scancode_to_x56_key(code)?;
                Some(format!(
                    "{indent}<KEY Information=\"{}\">{code}</KEY>",
                    xml_escape_attr(info)
                ))
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Clasificación de un bloque `<Device>` en un perfil XML de MSFS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MsfsDeviceClass {
    /// Unidad X56 Stick o Throttle identificada explícitamente.
    X56(DeviceKind),
    /// Dispositivo de teclado (`DeviceName="Keyboard"` o GUID estándar de teclado).
    Keyboard,
    /// Otros periféricos (ratón, gamepad u otro joystick distinto del X56).
    Other,
    /// Sin etiqueta `<Device>` envolvente.
    Unspecified,
}

impl MsfsDeviceClass {
    pub fn x56_kind(self) -> Option<DeviceKind> {
        match self {
            Self::X56(kind) => Some(kind),
            _ => None,
        }
    }
}

/// Detecta el tipo de unidad X56 a partir de `ProductName` / `DeviceName` y `GUID`.
///
/// Usa [`detect_x56_device_kind`] para reconocer VID/PID de Saitek, Mad Catz y Logitech
/// (`c22a046d` / `c22b046d`) sin clasificar nunca `Keyboard`, `Mouse` u otros joysticks como Stick.
pub fn detect_x56_kind_from_device(product_name: &str, guid: &str) -> Option<DeviceKind> {
    detect_x56_device_kind(product_name).or_else(|| detect_x56_device_kind(guid))
}

fn classify_msfs_device(product_name: &str, guid: &str) -> MsfsDeviceClass {
    if let Some(kind) = detect_x56_kind_from_device(product_name, guid) {
        return MsfsDeviceClass::X56(kind);
    }
    let prod_low = product_name.trim().to_ascii_lowercase();
    let guid_low = guid.trim().to_ascii_lowercase();
    if prod_low.contains("keyboard") || guid_low.contains("6f1d2b61-d5a0-11cf-bfc7-444553540000") {
        MsfsDeviceClass::Keyboard
    } else if !prod_low.is_empty() || !guid_low.is_empty() {
        MsfsDeviceClass::Other
    } else {
        MsfsDeviceClass::Unspecified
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

fn is_msfs_numeric_joy_code(code: u16) -> bool {
    code <= 32 || (256..=259).contains(&code)
}

fn msfs_numeric_joy_code_to_button_id(code: u16, device: DeviceKind) -> Option<String> {
    let (lookup_device, target_index) = match code {
        0..=32 => (device, code as u8),
        256 => (DeviceKind::Stick, 100),
        257 => (DeviceKind::Stick, 101),
        258 => (DeviceKind::Stick, 102),
        259 => (DeviceKind::Stick, 103),
        _ => return None,
    };
    catalog_for_device(lookup_device)
        .into_iter()
        .find(|d| d.index == target_index)
        .map(|d| d.id)
}

fn is_joystick_information(info: &str) -> bool {
    let low = info.trim().to_ascii_lowercase();
    low.starts_with("joystick")
        || low.starts_with("joy ")
        || low.starts_with("joy_")
        || low.starts_with("pov")
        || low.starts_with("hat ")
        || low.starts_with("hat_")
        || low.starts_with("button ")
}

fn is_non_keyboard_information(info: &str) -> bool {
    let low = info.trim().to_ascii_lowercase();
    is_joystick_information(&low)
        || low.starts_with("mouse")
        || low.starts_with("gamepad")
        || low.starts_with("controller")
}

fn parse_msfs_joy_information(info: &str, device: DeviceKind) -> Option<String> {
    let low = info.trim().to_ascii_lowercase();
    if low.contains("axis") || low.contains("slider") {
        return None;
    }

    if let Some(after_btn) = low
        .strip_prefix("joystick button")
        .or_else(|| low.strip_prefix("joy button"))
        .or_else(|| low.strip_prefix("button"))
    {
        let n: u8 = after_btn.trim().parse().ok()?;
        let idx = n.checked_sub(1)?;
        return msfs_numeric_joy_code_to_button_id(u16::from(idx), device);
    }

    if let Some(pov_idx) = low.find("pov") {
        let after_pov = low.get(pov_idx + 3..)?;
        let dirs: Vec<&str> = after_pov
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|t| !t.is_empty() && !t.chars().all(|c| c.is_ascii_digit()))
            .collect();
        let target_index = match dirs.as_slice() {
            ["up"] => 100,
            ["right"] => 101,
            ["down"] => 102,
            ["left"] => 103,
            _ => return None,
        };
        return catalog_for_device(DeviceKind::Stick)
            .into_iter()
            .find(|d| d.index == target_index)
            .map(|d| d.id);
    }

    None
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
        if let Some(btn) = msfs_joy_token_to_button_id(&self.text, device) {
            return Some(btn);
        }
        if let Some(info) = &self.information {
            if !is_joystick_information(info) {
                return None;
            }
            if let Some(btn) = parse_msfs_joy_information(info, device) {
                return Some(btn);
            }
            let info_low = info.trim().to_ascii_lowercase();
            if info_low.contains("axis") || info_low.contains("slider") {
                return None;
            }
            if let Ok(code) = self.text.trim().parse::<u16>() {
                return msfs_numeric_joy_code_to_button_id(code, device);
            }
            return None;
        }
        if self.id_attr.is_none() {
            if let Ok(code) = self.text.trim().parse::<u16>() {
                return msfs_numeric_joy_code_to_button_id(code, device);
            }
        }
        None
    }

    /// Resuelve este `<KEY>` a un scancode DirectInput (`DIK_*`) si representa una tecla de teclado.
    pub fn as_scancode(&self) -> Option<u16> {
        if let Some(info) = &self.information {
            if is_non_keyboard_information(info) {
                return None;
            }
        }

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

    /// Resuelve este `<KEY>` a un scancode teniendo en cuenta la clase del `<Device>` padre.
    pub fn as_scancode_for_device(&self, device_class: MsfsDeviceClass) -> Option<u16> {
        match device_class {
            MsfsDeviceClass::Other => None,
            MsfsDeviceClass::X56(_) => {
                // En un `<Device>` de joystick real sin atributo `Information` ni `Id`,
                // los enteros `0..=32` y `256..=259` son botones/POV de joystick, nunca teclas.
                if self.information.is_none()
                    && self.id_attr.is_none()
                    && self
                        .text
                        .trim()
                        .parse::<u16>()
                        .ok()
                        .is_some_and(is_msfs_numeric_joy_code)
                {
                    return None;
                }
                self.as_scancode()
            }
            MsfsDeviceClass::Keyboard | MsfsDeviceClass::Unspecified => self.as_scancode(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MsfsBindingGroup {
    pub device: Option<DeviceKind>,
    pub device_class: MsfsDeviceClass,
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
            codes.push(item.as_scancode_for_device(self.device_class)?);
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
    pub device_kind: Option<DeviceKind>,
    pub device_class: MsfsDeviceClass,
    pub contexts: BTreeSet<String>,
    pub actions: BTreeMap<String, MsfsActionEntry>,
}

fn expand_self_closing_open_tag(open_tag: &str) -> String {
    let trimmed = open_tag.trim_end();
    if let Some(prefix) = trimmed.strip_suffix("/>") {
        format!("{}>", prefix.trim_end())
    } else {
        open_tag.to_string()
    }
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
    let tag = span.open_tag(xml);
    let information = extract_attr(tag, "Information");
    let id_attr = extract_attr(tag, "Id").or_else(|| extract_attr(tag, "ID"));
    let text = xml_unescape(&span.inner_trimmed(xml));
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
    primary_device_class: MsfsDeviceClass,
    contexts: BTreeSet<String>,
    actions: BTreeMap<String, MsfsActionEntry>,
}

fn parse_msfs_action_span(
    xml: &str,
    act_span: Span,
    context_name: &str,
    device_class: MsfsDeviceClass,
    state: &mut MsfsParseState,
) -> Result<(), GameError> {
    let act_tag = act_span.open_tag(xml);
    let Some(action_name) = action_attr_name(act_tag) else {
        return Ok(());
    };

    let device_kind = device_class.x56_kind();
    let mut parsed_groups = Vec::new();
    let mut direct_keys = Vec::new();
    if !act_span.self_closing {
        for sub in direct_children(xml, act_span.inner_start, act_span.inner_end)? {
            let sname = sub.name(xml);
            if sname == "Primary" || sname == "Secondary" {
                let mut keys = Vec::new();
                if !sub.self_closing {
                    for kspan in direct_children(xml, sub.inner_start, sub.inner_end)? {
                        if kspan.name(xml) == "KEY" {
                            keys.push(parse_key_span(xml, kspan));
                        }
                    }
                }
                if !keys.is_empty() {
                    parsed_groups.push(MsfsBindingGroup {
                        device: device_kind,
                        device_class,
                        slot: sname.to_string(),
                        keys,
                    });
                }
            } else if sname == "KEY" {
                direct_keys.push(parse_key_span(xml, sub));
            }
        }
    }
    if !direct_keys.is_empty() {
        parsed_groups.push(MsfsBindingGroup {
            device: device_kind,
            device_class,
            slot: "Primary".to_string(),
            keys: direct_keys,
        });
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
    current_device: MsfsDeviceClass,
    current_context: Option<&str>,
    state: &mut MsfsParseState,
) -> Result<(), GameError> {
    for &span in spans {
        let name = span.name(xml);
        let tag = span.open_tag(xml);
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
                    let txt = xml_unescape(&span.inner_trimmed(xml));
                    if !txt.is_empty() {
                        state.profile_name = txt;
                    }
                }
            }
            "Device" => {
                let prod = extract_attr(tag, "ProductName")
                    .or_else(|| extract_attr(tag, "DeviceName"))
                    .unwrap_or_default();
                let guid = extract_attr(tag, "GUID").unwrap_or_default();
                let dev_class = classify_msfs_device(&prod, &guid);
                if state.primary_device_class == MsfsDeviceClass::Unspecified {
                    state.primary_device_class = dev_class;
                }
                if state.primary_device.is_none() {
                    state.primary_device = dev_class.x56_kind();
                }
                if !span.self_closing {
                    let children = direct_children(xml, span.inner_start, span.inner_end)?;
                    walk_msfs_spans(xml, &children, dev_class, current_context, state)?;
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
            s.name(xml),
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
        primary_device_class: MsfsDeviceClass::Unspecified,
        contexts: BTreeSet::new(),
        actions: BTreeMap::new(),
    };
    walk_msfs_spans(
        xml,
        &top_spans,
        MsfsDeviceClass::Unspecified,
        None,
        &mut state,
    )?;
    Ok(state)
}

impl MsfsProfileDocument {
    pub fn parse(xml: &str) -> Result<Self, GameError> {
        let state = parse_msfs_xml(xml)?;
        Ok(Self {
            raw_xml: xml.to_string(),
            profile_name: state.profile_name,
            version: state.version,
            device_kind: state.primary_device,
            device_class: state.primary_device_class,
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

    /// Devuelve `true` si el documento pertenece a un perfil de teclado de MSFS.
    pub fn is_keyboard_profile(&self) -> bool {
        self.device_class == MsfsDeviceClass::Keyboard
    }

    /// Devuelve `true` si el documento contiene al menos un acorde de teclado reconocible.
    pub fn has_keyboard_bindings(&self) -> bool {
        self.actions.values().any(|entry| {
            entry
                .bindings
                .iter()
                .any(|g| g.as_keyboard_chord().is_some())
        })
    }

    fn resync(&mut self) -> Result<(), GameError> {
        let state = parse_msfs_xml(&self.raw_xml)?;
        self.profile_name = state.profile_name;
        self.version = state.version;
        self.device_kind = state.primary_device;
        self.device_class = state.primary_device_class;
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

    /// Actualiza `<FriendlyName>` y/o `<Model Name="...">` / `<Profile>` / `<InputProfile>`.
    pub fn set_profile_name(&mut self, name: &str) -> Result<(), GameError> {
        let clean = name.trim();
        let top = direct_children(&self.raw_xml, 0, self.raw_xml.len())?;

        let mut search_spans = top;
        if let Some(model_span) = search_spans
            .iter()
            .find(|s| matches!(s.name(&self.raw_xml), "Model" | "Profile" | "InputProfile"))
            .copied()
        {
            let new_open =
                replace_or_insert_attr(model_span.open_tag(&self.raw_xml), "Name", clean);
            self.raw_xml
                .replace_range(model_span.full_start..model_span.open_end, &new_open);

            let top_after = direct_children(&self.raw_xml, 0, self.raw_xml.len())?;
            if let Some(m_after) = top_after
                .iter()
                .find(|s| matches!(s.name(&self.raw_xml), "Model" | "Profile" | "InputProfile"))
            {
                if !m_after.self_closing {
                    search_spans =
                        direct_children(&self.raw_xml, m_after.inner_start, m_after.inner_end)?;
                }
            }
        }

        if let Some(fn_span) = search_spans
            .iter()
            .find(|s| s.name(&self.raw_xml) == "FriendlyName")
            .copied()
        {
            let escaped = xml_escape_text(clean);
            if fn_span.self_closing {
                let open_expanded = expand_self_closing_open_tag(fn_span.open_tag(&self.raw_xml));
                let replacement = format!("{open_expanded}{escaped}</FriendlyName>");
                self.raw_xml
                    .replace_range(fn_span.full_start..fn_span.full_end, &replacement);
            } else {
                self.raw_xml
                    .replace_range(fn_span.inner_start..fn_span.inner_end, &escaped);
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
            let ctx = c.trim();
            let ctx = if ctx.is_empty() { fallback_ctx } else { ctx };
            (ctx.to_string(), a.trim().to_string())
        } else {
            (fallback_ctx.to_string(), action_spec.trim().to_string())
        };

        if target_act.is_empty() {
            return Err(GameError::InvalidInput(
                "MSFS action name cannot be empty".into(),
            ));
        }

        if let Some(act_span) = self.find_action_span(&target_ctx, &target_act)? {
            if act_span.self_closing {
                let open_expanded = expand_self_closing_open_tag(act_span.open_tag(&self.raw_xml));
                let keys_xml = chord.to_xml_keys("\t\t\t\t\t");
                let replacement = format!(
                    "{open_expanded}\n\t\t\t\t<Primary>\n{keys_xml}\n\t\t\t\t</Primary>\n\t\t\t</Action>"
                );
                self.raw_xml
                    .replace_range(act_span.full_start..act_span.full_end, &replacement);
                return self.resync();
            }

            let sub_spans =
                direct_children(&self.raw_xml, act_span.inner_start, act_span.inner_end)?;
            if let Some(primary) = sub_spans
                .iter()
                .find(|s| s.name(&self.raw_xml) == "Primary")
            {
                let keys_xml = chord.to_xml_keys("\t\t\t\t\t");
                let new_primary = format!("<Primary>\n{keys_xml}\n\t\t\t\t</Primary>");
                self.raw_xml
                    .replace_range(primary.full_start..primary.full_end, &new_primary);
                return self.resync();
            }

            let direct_keys: Vec<Span> = sub_spans
                .iter()
                .copied()
                .filter(|s| s.name(&self.raw_xml) == "KEY")
                .collect();
            if !direct_keys.is_empty() {
                let keys_xml = chord.to_xml_keys("\t\t\t\t\t");
                let new_primary = format!("<Primary>\n{keys_xml}\n\t\t\t\t</Primary>");
                for ks in direct_keys.iter().skip(1).rev() {
                    let rm_start =
                        trim_leading_line_break(&self.raw_xml, act_span.inner_start, ks.full_start);
                    self.raw_xml.replace_range(rm_start..ks.full_end, "");
                }
                if let Some(first) = direct_keys.first() {
                    self.raw_xml
                        .replace_range(first.full_start..first.full_end, &new_primary);
                }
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
            if ctx_span.self_closing {
                let open_expanded = expand_self_closing_open_tag(ctx_span.open_tag(&self.raw_xml));
                let replacement = format!("{open_expanded}\n{new_action}</Context>");
                self.raw_xml
                    .replace_range(ctx_span.full_start..ctx_span.full_end, &replacement);
                return self.resync();
            }
            self.raw_xml.insert_str(ctx_span.inner_end, &new_action);
            return self.resync();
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

    /// Elimina enlaces nativos de Interfaz 0 (`BUTTON_*` / `POV_*` / códigos numéricos de joystick)
    /// que colisionan con `target_button_id`.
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

        for (device_class, act_span) in matches.into_iter().rev() {
            let Some(device_kind) = device_class.x56_kind() else {
                continue;
            };
            if act_span.self_closing {
                continue;
            }
            let sub_spans =
                direct_children(&self.raw_xml, act_span.inner_start, act_span.inner_end)?;
            for slot_span in sub_spans.into_iter().rev() {
                let slot_name = slot_span.name(&self.raw_xml).to_string();
                if slot_name == "KEY" {
                    if parse_key_span(&self.raw_xml, slot_span)
                        .as_joy_button_id(device_kind)
                        .as_deref()
                        == Some(target_button_id)
                    {
                        let rm_start = trim_leading_line_break(
                            &self.raw_xml,
                            act_span.inner_start,
                            slot_span.full_start,
                        );
                        self.raw_xml.replace_range(rm_start..slot_span.full_end, "");
                        changed = true;
                    }
                    continue;
                }
                if slot_name != "Primary" && slot_name != "Secondary" {
                    continue;
                }
                if slot_span.self_closing {
                    continue;
                }
                let key_spans: Vec<Span> =
                    direct_children(&self.raw_xml, slot_span.inner_start, slot_span.inner_end)?
                        .into_iter()
                        .filter(|s| s.name(&self.raw_xml) == "KEY")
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
                        let rm_start = trim_leading_line_break(
                            &self.raw_xml,
                            slot_span.inner_start,
                            ks.full_start,
                        );
                        self.raw_xml.replace_range(rm_start..ks.full_end, "");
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
    ) -> Result<Vec<(MsfsDeviceClass, Span)>, GameError> {
        let mut out = Vec::new();
        let top = direct_children(&self.raw_xml, 0, self.raw_xml.len())?;
        self.collect_action_spans_in(
            &top,
            MsfsDeviceClass::Unspecified,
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
        device_class: MsfsDeviceClass,
        ctx_name: Option<&str>,
        target_ctx: &str,
        target_act: &str,
        out: &mut Vec<(MsfsDeviceClass, Span)>,
    ) -> Result<(), GameError> {
        for &span in spans {
            let name = span.name(&self.raw_xml);
            let tag = span.open_tag(&self.raw_xml);
            match name {
                "Model" | "Profile" | "InputProfile" if !span.self_closing => {
                    let ch = direct_children(&self.raw_xml, span.inner_start, span.inner_end)?;
                    self.collect_action_spans_in(
                        &ch,
                        device_class,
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
                    let dc = classify_msfs_device(&prod, &guid);
                    let ch = direct_children(&self.raw_xml, span.inner_start, span.inner_end)?;
                    self.collect_action_spans_in(&ch, dc, ctx_name, target_ctx, target_act, out)?;
                }
                "Context" if !span.self_closing => {
                    let cname = context_attr_name(tag).unwrap_or_else(|| "PLANE".to_string());
                    let ch = direct_children(&self.raw_xml, span.inner_start, span.inner_end)?;
                    self.collect_action_spans_in(
                        &ch,
                        device_class,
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
                        out.push((device_class, span));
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
        let all = self.find_all_action_spans(target_ctx, target_act)?;
        if let Some((_, s)) = all.iter().find(|(dc, _)| *dc == MsfsDeviceClass::Keyboard) {
            return Ok(Some(*s));
        }
        Ok(all.into_iter().next().map(|(_, s)| s))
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
            let name = span.name(&self.raw_xml);
            let tag = span.open_tag(&self.raw_xml);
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
        let mut fallback: Option<usize> = None;
        for &span in &top {
            let name = span.name(&self.raw_xml);
            if name == "Device" && !span.self_closing {
                let tag = span.open_tag(&self.raw_xml);
                let prod = extract_attr(tag, "ProductName")
                    .or_else(|| extract_attr(tag, "DeviceName"))
                    .unwrap_or_default();
                let guid = extract_attr(tag, "GUID").unwrap_or_default();
                if classify_msfs_device(&prod, &guid) == MsfsDeviceClass::Keyboard {
                    return Ok(Some(span.inner_end));
                }
                if fallback.is_none() {
                    fallback = Some(span.inner_end);
                }
            } else if matches!(name, "Model" | "Profile" | "InputProfile") && !span.self_closing {
                let ch = direct_children(&self.raw_xml, span.inner_start, span.inner_end)?;
                let mut first_dev: Option<usize> = None;
                for dev in &ch {
                    if dev.name(&self.raw_xml) == "Device" && !dev.self_closing {
                        let tag = dev.open_tag(&self.raw_xml);
                        let prod = extract_attr(tag, "ProductName")
                            .or_else(|| extract_attr(tag, "DeviceName"))
                            .unwrap_or_default();
                        let guid = extract_attr(tag, "GUID").unwrap_or_default();
                        if classify_msfs_device(&prod, &guid) == MsfsDeviceClass::Keyboard {
                            return Ok(Some(dev.inner_end));
                        }
                        if first_dev.is_none() {
                            first_dev = Some(dev.inner_end);
                        }
                    }
                }
                if let Some(pos) = first_dev {
                    if fallback.is_none() {
                        fallback = Some(pos);
                    }
                } else if fallback.is_none() {
                    fallback = Some(span.inner_end);
                }
            }
        }
        Ok(fallback)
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
    audit_profile_against_msfs_with_context(profile, doc, None)
}

pub fn audit_profile_against_msfs_with_context(
    profile: &FullProfile,
    doc: &MsfsProfileDocument,
    context_filter: Option<&str>,
) -> GameAuditReport {
    let mut report = GameAuditReport {
        game: GameId::Msfs,
        preset_name: doc.profile_name.clone(),
        keyboard_layout: None,
        ..GameAuditReport::default()
    };

    let ctx_filter = context_filter.map(str::trim).filter(|s| !s.is_empty());
    let chord_index = build_msfs_keyboard_index(doc, ctx_filter);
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
                            .resolve_action_key(act_spec, ctx_filter)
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
        if let Some(ctx) = ctx_filter {
            if !entry.context.eq_ignore_ascii_case(ctx) {
                continue;
            }
        }
        for group in &entry.bindings {
            let Some(device_kind) = group.device else {
                continue;
            };
            for key_item in &group.keys {
                if let Some(btn_id) = key_item.as_joy_button_id(device_kind) {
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
                    let Some(device_kind) = group.device else {
                        continue;
                    };
                    for key_item in &group.keys {
                        if let Some(btn_id) = key_item.as_joy_button_id(device_kind) {
                            let list = joy_to_actions.entry(btn_id).or_default();
                            if !list.contains(action_key) {
                                list.push(action_key.clone());
                            }
                        }
                    }
                }
            }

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

                let already_configured = prog
                    .bindings_for(target_mode)
                    .cells
                    .get(&button_id)
                    .is_some_and(CommandCell::is_configured);
                if (already_configured || prog.is_native_button(&button_id)) && !overwrite {
                    report.cells_skipped += 1;
                    continue;
                }

                let display_name = actions
                    .first()
                    .and_then(|s| s.split(':').next_back())
                    .unwrap_or(&button_id)
                    .to_string();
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
                new_cell.name = display_name;
                new_cell.keys = chord.to_x56_keys();
                new_cell.steps.clear();
                new_cell.set_actions_for_game(MSFS_GAME_SLUG, actions);

                prog.set_binding_mode(button_id.clone(), BindingMode::Keyboard);
                prog.bindings_for_mut(target_mode)
                    .cells
                    .insert(button_id, new_cell);
                report.cells_imported += 1;
            }
        }
    }

    if profile.target_game.is_none() {
        profile.target_game = Some(MSFS_GAME_SLUG.to_string());
    }

    let assigned_chords: BTreeSet<MsfsKeyChord> = ModeSlot::ALL
        .into_iter()
        .flat_map(|m| prog.bindings_for(m).cells.iter())
        .filter(|(id, c)| !prog.is_native_button(id) && c.is_assigned() && !c.is_sequence())
        .filter_map(|(_, c)| MsfsKeyChord::from_x56_keys(&c.keys).ok())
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
                if prog.is_native_button(button_id) {
                    continue;
                }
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
                let Some(device_kind) = group.device else {
                    continue;
                };
                for key_item in &group.keys {
                    if let Some(btn_id) = key_item.as_joy_button_id(device_kind) {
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
    atomic_write_file(&output_path, doc.to_xml().as_bytes())?;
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

    fn audit_with_sub_target(
        &self,
        profile: &FullProfile,
        file_path: Option<&Path>,
        sub_target: Option<&str>,
    ) -> Result<GameAuditReport, GameError> {
        let doc = Self::resolve_msfs_doc(file_path)?;
        Ok(audit_profile_against_msfs_with_context(
            profile, &doc, sub_target,
        ))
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
        assert_eq!(doc.device_kind, Some(DeviceKind::Stick));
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

    #[test]
    fn handles_bom_non_ascii_cdata_doctype_entities_and_self_closing_context() {
        let xml = "\u{FEFF}<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE InputProfile [\n  <!ENTITY test \"x>y\">\n]>\n\
<!-- Comentario ñandú ✈ -->\n\
<InputProfile Name=\"Original &amp; ñ\">\n\
\t<FriendlyName PlatformAvailability=\"15\">Vuelo &amp; &lt;MSFS&gt; ñ</FriendlyName>\n\
\t<Device DeviceName=\"Keyboard\" GUID=\"{6F1D2B61-D5A0-11CF-BFC7-444553540000}\">\n\
\t\t<![CDATA[ <Action ActionName=\"FAKE\"><Primary><KEY>34</KEY></Primary></Action> ]]>\n\
\t\t<Context Name=\"PLANE\" />\n\
\t</Device>\n\
</InputProfile>\n";

        let mut doc = MsfsProfileDocument::parse(xml).expect("parses BOM/non-ASCII/CDATA/DOCTYPE");
        assert_eq!(doc.profile_name, "Vuelo & <MSFS> ñ");
        assert_eq!(doc.device_kind, None);
        assert!(doc.is_keyboard_profile());
        assert!(doc.actions.is_empty());

        doc.set_profile_name("A & B <C> \"D\"").unwrap();
        assert_eq!(doc.profile_name, "A & B <C> \"D\"");
        assert!(doc.to_xml().contains(
            "<FriendlyName PlatformAvailability=\"15\">A &amp; B &lt;C&gt; \"D\"</FriendlyName>"
        ));
        assert!(doc
            .to_xml()
            .contains("<InputProfile Name=\"A &amp; B &lt;C&gt; &quot;D&quot;\">"));

        // Rejects empty action name
        let chord = MsfsKeyChord::from_x56_keys(&["End".into()]).unwrap();
        assert_eq!(chord.key, 207);
        assert!(doc
            .set_action_keyboard_binding("", Some("PLANE"), &chord)
            .is_err());
        assert!(doc
            .set_action_keyboard_binding("PLANE:   ", None, &chord)
            .is_err());

        // Expands self-closing <Context Name="PLANE" /> in-place
        doc.set_action_keyboard_binding("PLANE:KEY_VIEW_COCKPIT_EXTERNAL_TOGGLE", None, &chord)
            .unwrap();
        assert!(!doc.to_xml().contains("<Context Name=\"PLANE\" />"));
        let reparsed = MsfsProfileDocument::parse(doc.to_xml()).unwrap();
        assert_eq!(
            reparsed.actions["PLANE:KEY_VIEW_COCKPIT_EXTERNAL_TOGGLE"].bindings[0]
                .as_keyboard_chord(),
            Some(MsfsKeyChord::normalized(207, vec![]))
        );
    }

    #[test]
    fn real_msfs_joystick_buttons_and_logitech_guids_never_misparse_as_keyboard() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Model Name="RealMsfsJoy">
	<Device DeviceName="Logitech X56 H.O.T.A.S. Throttle" GUID="{C22A046D-0000-0000-0000-504944564944}">
		<Context Name="PLANE">
			<Action ActionName="KEY_BRAKES" Flag="2">
				<Primary>
					<KEY Information="Joystick Button 1">0</KEY>
				</Primary>
			</Action>
			<Action ActionName="KEY_PARKING_BRAKES" Flag="2">
				<Primary>
					<KEY Information="Joystick Button 2">1</KEY>
				</Primary>
			</Action>
			<Action ActionName="KEY_SLIDER_ACT" Flag="2">
				<Primary>
					<KEY Information="Joystick Button 33">32</KEY>
				</Primary>
			</Action>
			<Action ActionName="KEY_POV_ACT" Flag="2">
				<Primary>
					<KEY Information="Joystick Pov Up">256</KEY>
				</Primary>
				<Secondary>
					<KEY Information="Joystick Pov Left">259</KEY>
				</Secondary>
			</Action>
			<Action ActionName="KEY_BARE_JOY" Flag="2">
				<Primary>
					<KEY>1</KEY>
				</Primary>
			</Action>
		</Context>
	</Device>
</Model>"#;

        let doc = MsfsProfileDocument::parse(xml).expect("real MSFS joystick XML parses");
        assert_eq!(doc.device_kind, Some(DeviceKind::Throttle));
        assert!(!doc.has_keyboard_bindings());

        // Never misparsed as Esc(1) or D(32)
        for entry in doc.actions.values() {
            for group in &entry.bindings {
                assert_eq!(
                    group.as_keyboard_chord(),
                    None,
                    "joystick binding in {} misparsed as keyboard",
                    entry.action
                );
            }
        }

        assert_eq!(
            doc.actions["PLANE:KEY_BRAKES"].bindings[0].keys[0]
                .as_joy_button_id(DeviceKind::Throttle)
                .as_deref(),
            Some("thr_btn_e")
        );
        assert_eq!(
            doc.actions["PLANE:KEY_PARKING_BRAKES"].bindings[0].keys[0]
                .as_joy_button_id(DeviceKind::Throttle)
                .as_deref(),
            Some("thr_rty_f_push")
        );
        assert_eq!(
            doc.actions["PLANE:KEY_SLIDER_ACT"].bindings[0].keys[0]
                .as_joy_button_id(DeviceKind::Throttle)
                .as_deref(),
            Some("thr_sld")
        );
        assert_eq!(
            doc.actions["PLANE:KEY_POV_ACT"].bindings[0].keys[0]
                .as_joy_button_id(DeviceKind::Throttle)
                .as_deref(),
            Some("stick_pov_up")
        );
        assert_eq!(
            doc.actions["PLANE:KEY_POV_ACT"].bindings[1].keys[0]
                .as_joy_button_id(DeviceKind::Throttle)
                .as_deref(),
            Some("stick_pov_left")
        );
        assert_eq!(
            doc.actions["PLANE:KEY_BARE_JOY"].bindings[0].keys[0]
                .as_joy_button_id(DeviceKind::Throttle)
                .as_deref(),
            Some("thr_rty_f_push")
        );

        // Device detection for Logitech Stick & Keyboard
        assert_eq!(
            detect_x56_kind_from_device("", "{C22B046D-0000-0000-0000-504944564944}"),
            Some(DeviceKind::Stick)
        );
        assert_eq!(
            detect_x56_kind_from_device("", "{C22A046D-0000-0000-0000-504944564944}"),
            Some(DeviceKind::Throttle)
        );
        assert_eq!(detect_x56_kind_from_device("Keyboard", ""), None);
        assert_eq!(detect_x56_kind_from_device("Mouse", ""), None);
        assert_eq!(
            detect_x56_kind_from_device("VKBsim Gladiator EVO R", ""),
            None
        );
    }

    #[test]
    fn dik_extended_keys_and_duplicate_modifier_dedup() {
        let end_chord = MsfsKeyChord::from_x56_keys(&["End".into()]).unwrap();
        assert_eq!(end_chord.key, 207);
        assert_eq!(end_chord.to_scancodes(), vec![207]);
        assert_eq!(end_chord.to_x56_keys(), vec!["End"]);

        let rctrl_del = MsfsKeyChord::from_x56_keys(&["RCtrl".into(), "Delete".into()]).unwrap();
        assert_eq!(rctrl_del.modifiers, vec![157]);
        assert_eq!(rctrl_del.key, 211);
        assert_eq!(rctrl_del.to_x56_keys(), vec!["RCtrl", "Delete"]);

        let dup_mod = MsfsKeyChord::from_x56_keys(&["LCtrl".into(), "LCtrl".into()]).unwrap();
        assert_eq!(dup_mod.key, 29);
        assert!(dup_mod.modifiers.is_empty());
        assert_eq!(dup_mod.to_x56_keys(), vec!["LCtrl"]);

        let dup_combo =
            MsfsKeyChord::from_x56_keys(&["LCtrl".into(), "LCtrl".into(), "G".into()]).unwrap();
        assert_eq!(dup_combo.modifiers, vec![29]);
        assert_eq!(dup_combo.key, 34);

        // Builtin template uses DIK 207 for End
        let doc = MsfsProfileDocument::builtin_template().unwrap();
        assert!(doc.to_xml().contains("<KEY Information=\"End\">207</KEY>"));
        assert_eq!(
            doc.actions["PLANE:KEY_VIEW_COCKPIT_EXTERNAL_TOGGLE"].bindings[0].as_keyboard_chord(),
            Some(MsfsKeyChord::normalized(207, vec![]))
        );
    }

    #[test]
    fn handles_direct_key_children_under_action_for_set_and_clear() {
        let xml = r#"<Model Name="DirectKeys">
	<Device ProductName="Saitek Pro Flight X-56 Rhino Stick">
		<Context Name="PLANE">
			<Action ActionName="KEY_BRAKES" Flag="2">
				<KEY Information="Joystick Button 1">0</KEY>
			</Action>
			<Action ActionName="KEY_GEAR_TOGGLE" Flag="2">
				<Scale Value="1.0" />
				<KEY Information="G">34</KEY>
			</Action>
		</Context>
	</Device>
</Model>"#;
        let mut doc = MsfsProfileDocument::parse(xml).unwrap();
        assert!(doc
            .clear_x56_button_binding("PLANE:KEY_BRAKES", "stick_trigger")
            .unwrap());
        assert!(doc.actions["PLANE:KEY_BRAKES"].bindings.is_empty());

        let new_chord = MsfsKeyChord::from_x56_keys(&["LCtrl".into(), "G".into()]).unwrap();
        doc.set_action_keyboard_binding("PLANE:KEY_GEAR_TOGGLE", None, &new_chord)
            .unwrap();
        let entry = &doc.actions["PLANE:KEY_GEAR_TOGGLE"];
        assert_eq!(entry.bindings.len(), 1);
        assert_eq!(entry.bindings[0].as_keyboard_chord(), Some(new_chord));
        assert!(doc.to_xml().contains("<Scale Value=\"1.0\" />"));
    }

    #[test]
    fn native_buttons_guarded_in_audit_import_export_and_sub_target_audit() {
        let mut prof = FullProfile::new("Native Guard");
        let prog = prof
            .programming
            .get_or_insert_with(ProgrammingProfile::default);

        // stick_trigger is native (Joystick) even though it has keys & other game's actions
        prog.set_binding_mode("stick_trigger", BindingMode::Joystick);
        let mut trig = CommandCell {
            button_id: "stick_trigger".into(),
            name: "Brakes".into(),
            keys: vec!["G".into()],
            steps: Vec::new(),
            ed_actions: Vec::new(),
            game_actions: BTreeMap::new(),
        };
        trig.set_actions_for_game("dcs", vec!["WheelBrake".into()]);
        prog.set_cell(ModeSlot::M1, trig);

        // Build a template where KEY_BRAKES has both Joystick Button 1 and keyboard B
        let xml = r#"<Model Name="Hybrid">
	<Device ProductName="Saitek Pro Flight X-56 Rhino Stick">
		<Context Name="PLANE">
			<Action ActionName="KEY_BRAKES" Flag="2">
				<Primary>
					<KEY Information="Joystick Button 1">0</KEY>
				</Primary>
				<Secondary>
					<KEY Information="B">48</KEY>
				</Secondary>
			</Action>
			<Action ActionName="KEY_GEAR_TOGGLE" Flag="2">
				<Primary>
					<KEY Information="G">34</KEY>
				</Primary>
			</Action>
		</Context>
		<Context Name="MENU">
			<Action ActionName="MENU_SELECT" Flag="2">
				<Primary>
					<KEY Information="Enter">28</KEY>
				</Primary>
			</Action>
		</Context>
	</Device>
</Model>"#;
        let doc = MsfsProfileDocument::parse(xml).unwrap();

        // Audit: stick_trigger is native -> NO interface0 conflict, NOT counted as checked cell
        let audit = audit_profile_against_msfs(&prof, &doc);
        assert!(audit.interface0_conflicts.is_empty());
        assert_eq!(audit.total_cells_checked, 0);
        assert!(audit
            .native_hold_buttons
            .iter()
            .any(|h| h.button_id == "stick_trigger"));

        // Export: never strips Interface 0 on native button
        let (exported, exp_rep) =
            export_profile_to_msfs(&prof, &doc, &GameExportOptions::default()).unwrap();
        assert!(exp_rep.conflicts_stripped.is_empty());
        assert_eq!(
            exported.actions["PLANE:KEY_BRAKES"].bindings[0].keys[0]
                .as_joy_button_id(DeviceKind::Stick)
                .as_deref(),
            Some("stick_trigger")
        );

        // Import LinkExisting: skips native button and does NOT count its keys in assigned_chords
        let link_rep = import_msfs_into_profile(
            &mut prof,
            &doc,
            &GameImportOptions {
                mode: ImportMode::LinkExisting {
                    sync_keys_from_binds: false,
                },
                sub_target: Some("PLANE".into()),
            },
        )
        .unwrap();
        assert_eq!(link_rep.cells_linked, 0);
        // KEY_GEAR_TOGGLE (G) must still be unassigned because stick_trigger is native
        assert!(link_rep
            .unassigned_keyboard_actions
            .iter()
            .any(|(act, _)| act == "PLANE:KEY_GEAR_TOGGLE"));

        // ImportToMode overwrite=false: respects is_configured() & native mode -> skips
        let skip_rep = import_msfs_into_profile(
            &mut prof,
            &doc,
            &GameImportOptions {
                mode: ImportMode::ImportToMode {
                    target_mode: ModeSlot::M1,
                    overwrite: false,
                },
                sub_target: Some("PLANE".into()),
            },
        )
        .unwrap();
        assert_eq!(skip_rep.cells_skipped, 1);
        assert_eq!(skip_rep.cells_imported, 0);
        assert!(prof
            .programming
            .as_ref()
            .unwrap()
            .is_native_button("stick_trigger"));

        // ImportToMode overwrite=true: preserves other games' game_actions & switches to Keyboard
        let ow_rep = import_msfs_into_profile(
            &mut prof,
            &doc,
            &GameImportOptions {
                mode: ImportMode::ImportToMode {
                    target_mode: ModeSlot::M1,
                    overwrite: true,
                },
                sub_target: Some("PLANE".into()),
            },
        )
        .unwrap();
        assert_eq!(ow_rep.cells_imported, 1);
        let prog_after = prof.programming.as_ref().unwrap();
        assert!(!prog_after.is_native_button("stick_trigger"));
        let cell_after = prog_after.get_cell(ModeSlot::M1, "stick_trigger").unwrap();
        assert_eq!(cell_after.actions_for_game("dcs"), vec!["WheelBrake"]);
        assert_eq!(
            cell_after.actions_for_game(MSFS_GAME_SLUG),
            vec!["PLANE:KEY_BRAKES"]
        );
        assert_eq!(cell_after.keys, vec!["B"]);

        // GameAdapter::audit_with_sub_target filters by context
        let mut sub_prof = FullProfile::new("SubTarget");
        sub_prof
            .programming
            .get_or_insert_with(ProgrammingProfile::default)
            .set_cell(
                ModeSlot::M1,
                CommandCell {
                    button_id: "thr_btn_e".into(),
                    name: "Menu Select".into(),
                    keys: vec!["Enter".into()],
                    steps: Vec::new(),
                    ed_actions: Vec::new(),
                    game_actions: BTreeMap::new(),
                },
            );
        let dir = std::env::temp_dir().join(format!(
            "x56linux_msfs_subtarget_{}_{}",
            std::process::id(),
            unix_timestamp_secs()
        ));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("hybrid.xml");
        fs::write(&file, xml).unwrap();
        let adapter = MsfsAdapter;
        let menu_audit = adapter
            .audit_with_sub_target(&sub_prof, Some(&file), Some("MENU"))
            .unwrap();
        assert!(menu_audit.is_clean());
        let plane_audit = adapter
            .audit_with_sub_target(&sub_prof, Some(&file), Some("PLANE"))
            .unwrap();
        assert_eq!(plane_audit.missing_keys.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_to_file_respects_backup_and_inspect_prefers_keyboard_or_x56() {
        let dir = std::env::temp_dir().join(format!(
            "x56linux_msfs_pref_{}_{}",
            std::process::id(),
            unix_timestamp_secs()
        ));
        fs::create_dir_all(&dir).unwrap();

        let mouse_xml = r#"<Model Name="Mouse Default">
	<Device DeviceName="Mouse" GUID="{6F1D2B60-D5A0-11CF-BFC7-444553540000}">
		<Context Name="PLANE">
			<Action ActionName="MOUSE_LOOK"><Primary><KEY Information="Mouse Left">0</KEY></Primary></Action>
		</Context>
	</Device>
</Model>"#;
        let kb_xml = r#"<Model Name="Keyboard Profile">
	<Device DeviceName="Keyboard" GUID="{6F1D2B61-D5A0-11CF-BFC7-444553540000}">
		<Context Name="PLANE">
			<Action ActionName="KEY_GEAR_TOGGLE"><Primary><KEY Information="G">34</KEY></Primary></Action>
		</Context>
	</Device>
</Model>"#;
        // Alphabetically Mouse comes before Keyboard
        fs::write(dir.join("aaa_mouse.xml"), mouse_xml).unwrap();
        fs::write(dir.join("zzz_keyboard.xml"), kb_xml).unwrap();

        let inst = inspect_msfs_dir(&dir, "Test").unwrap();
        assert!(inst
            .active_file
            .as_ref()
            .is_some_and(|p| p.ends_with("zzz_keyboard.xml")));

        // export_to_file creates backup when create_backup = true and skips when false
        let out_file = dir.join("out.xml");
        fs::write(&out_file, kb_xml).unwrap();
        let prof = FullProfile::new("Backup Test");
        let adapter = MsfsAdapter;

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
