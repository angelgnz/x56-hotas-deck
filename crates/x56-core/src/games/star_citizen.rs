//! Adaptador de Star Citizen (`actionmaps.xml` / `Controls/Mappings/*.xml`) para `x56linux`.
//!
//! Soporta autodetección de prefijos Wine / Lutris / LUG-Helper en Linux (`LIVE`, `PTU`, `EPTU`),
//! detección dinámica de instancias Stick/Throttle (`js1` / `js2`) mediante `<options Product="...">`,
//! parser y parcheador XML sin pérdidas para `<ActionMaps>`, auditoría de conflictos con Interfaz 0,
//! vinculación/importación hacia TOML y exportación/inyección con copia de seguridad `.bak`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use x56_hid::DeviceKind;

use crate::buttons::{catalog_for_device, CommandCell, ModeSlot};
use crate::profile::FullProfile;

use super::elite::ImportMode;
use super::{
    ActionMismatch, CellActionLink, GameAdapter, GameAuditReport, GameBindingFile,
    GameCapabilities, GameDescriptor, GameError, GameExportOptions, GameExportReport, GameId,
    GameImportOptions, GameImportReport, GameInstallation, Interface0Conflict, MissingKeyIssue,
    NativeHoldInfo,
};

/// Plantilla integrada de Star Citizen (`examples/X56DeckStarCitizen.xml`).
pub const BUILTIN_SC_TEMPLATE_XML: &str =
    include_str!("../../../../examples/X56DeckStarCitizen.xml");

const SC_GAME_SLUG: &str = "star_citizen";
const SC_CHANNELS: [&str; 4] = ["LIVE", "PTU", "EPTU", "TECH-PREVIEW"];

// ---------------------------------------------------------------------------
// Autodetección Wine / Lutris / LUG-Helper
// ---------------------------------------------------------------------------

/// Detecta carpetas `USER/Client/0` de Star Citizen en prefijos Linux (Wine / Lutris / LUG).
pub fn detect_sc_installations() -> Vec<GameInstallation> {
    let mut candidate_dirs: Vec<(PathBuf, String)> = Vec::new();

    if let Ok(env_user_dir) = std::env::var("X56_SC_USER_DIR") {
        let trimmed = env_user_dir.trim();
        if !trimmed.is_empty() {
            candidate_dirs.push((PathBuf::from(trimmed), "Custom".to_string()));
        }
    }

    let mut prefixes = Vec::new();
    if let Ok(env_prefix) = std::env::var("X56_SC_PREFIX") {
        let trimmed = env_prefix.trim();
        if !trimmed.is_empty() {
            prefixes.push(PathBuf::from(trimmed));
        }
    }

    if let Ok(home) = std::env::var("HOME") {
        let home_path = PathBuf::from(home);
        prefixes.push(home_path.join("Games/star-citizen"));
        prefixes.push(home_path.join("Games/StarCitizen"));
        prefixes.push(home_path.join("lutris/prefix/star-citizen"));
        prefixes.push(home_path.join("StarCitizen"));
    }

    let linux_user = std::env::var("USER").unwrap_or_else(|_| "steamuser".to_string());
    let mut win_users = vec![linux_user];
    if !win_users.iter().any(|u| u == "steamuser") {
        win_users.push("steamuser".to_string());
    }

    for prefix in prefixes {
        if !prefix.is_dir() {
            continue;
        }
        for channel in SC_CHANNELS {
            let program_files_dir = prefix
                .join("drive_c")
                .join("Program Files")
                .join("Roberts Space Industries")
                .join("StarCitizen")
                .join(channel)
                .join("USER")
                .join("Client")
                .join("0");
            candidate_dirs.push((program_files_dir, format!("Wine / Lutris ({channel})")));

            for win_user in &win_users {
                let saved_games_dir = prefix
                    .join("drive_c")
                    .join("users")
                    .join(win_user)
                    .join("Saved Games")
                    .join("Roberts Space Industries")
                    .join("StarCitizen")
                    .join(channel)
                    .join("USER")
                    .join("Client")
                    .join("0");
                candidate_dirs.push((saved_games_dir, format!("Wine / Lutris ({channel})")));
            }
        }
    }

    let mut seen_canonical = HashSet::new();
    let mut installations = Vec::new();

    for (dir, runtime_tag) in candidate_dirs {
        if !dir.is_dir() {
            continue;
        }
        let canon = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        if !seen_canonical.insert(canon) {
            continue;
        }
        if let Ok(inst) = inspect_sc_user_dir(&dir, &runtime_tag) {
            installations.push(inst);
        }
    }

    installations
}

/// Inspecciona una carpeta `USER/Client/0` (o `Controls/Mappings` / `Profiles/default`) de Star Citizen.
pub fn inspect_sc_user_dir(dir: &Path, runtime_tag: &str) -> Result<GameInstallation, GameError> {
    if !dir.is_dir() {
        return Err(GameError::ConfigDirNotFound(GameId::StarCitizen));
    }

    let mut files = Vec::new();
    let mut active_file: Option<PathBuf> = None;

    let live_actionmaps = dir.join("Profiles/default/actionmaps.xml");
    if live_actionmaps.is_file() {
        let label = fs::read_to_string(&live_actionmaps)
            .ok()
            .and_then(|xml| extract_sc_profile_name(&xml))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Live actionmaps.xml".to_string());
        active_file = Some(live_actionmaps.clone());
        files.push(GameBindingFile {
            path: live_actionmaps,
            file_name: "actionmaps.xml".to_string(),
            label,
            version_label: Some("live".to_string()),
            is_active: true,
        });
    } else if dir.join("actionmaps.xml").is_file() {
        let direct = dir.join("actionmaps.xml");
        let label = fs::read_to_string(&direct)
            .ok()
            .and_then(|xml| extract_sc_profile_name(&xml))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "actionmaps.xml".to_string());
        active_file = Some(direct.clone());
        files.push(GameBindingFile {
            path: direct,
            file_name: "actionmaps.xml".to_string(),
            label,
            version_label: Some("live".to_string()),
            is_active: true,
        });
    }

    let mappings_dir = if dir.join("Controls/Mappings").is_dir() {
        Some(dir.join("Controls/Mappings"))
    } else if dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("Mappings"))
    {
        Some(dir.to_path_buf())
    } else {
        None
    };

    if let Some(mdir) = mappings_dir {
        if let Ok(entries) = fs::read_dir(&mdir) {
            let mut mapping_files = Vec::new();
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let Some(file_name) = path.file_name().and_then(|n| n.to_str()).map(String::from)
                else {
                    continue;
                };
                if !file_name.ends_with(".xml") || file_name.contains(".bak") {
                    continue;
                }
                let label = fs::read_to_string(&path)
                    .ok()
                    .and_then(|xml| extract_sc_profile_name(&xml))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| file_name.trim_end_matches(".xml").to_string());
                mapping_files.push(GameBindingFile {
                    path,
                    file_name,
                    label,
                    version_label: Some("mapping".to_string()),
                    is_active: false,
                });
            }
            mapping_files.sort_by(|a, b| a.file_name.cmp(&b.file_name));
            if active_file.is_none() {
                if let Some(first) = mapping_files.first_mut() {
                    first.is_active = true;
                    active_file = Some(first.path.clone());
                }
            }
            files.extend(mapping_files);
        }
    }

    Ok(GameInstallation {
        game: GameId::StarCitizen,
        config_dir: dir.to_path_buf(),
        runtime_tag: runtime_tag.to_string(),
        active_file,
        files,
        sub_targets: Vec::new(),
        warnings: Vec::new(),
    })
}

fn extract_sc_profile_name(xml: &str) -> Option<String> {
    let header_pos = xml.find("<ActionMaps")?;
    let tag_end = find_tag_end(xml, header_pos + 1)?;
    let tag = &xml[header_pos..tag_end];
    if let Some(name) = extract_attr(tag, "profileName").filter(|s| !s.trim().is_empty()) {
        return Some(name);
    }
    if let Some(ui_pos) = xml.find("<CustomisationUIHeader") {
        if let Some(ui_end) = find_tag_end(xml, ui_pos + 1) {
            return extract_attr(&xml[ui_pos..ui_end], "label").filter(|s| !s.trim().is_empty());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Traducción bidireccional de teclas y botones X56 (CryEngine / Star Citizen)
// ---------------------------------------------------------------------------

/// Convierte un nombre de tecla de `x56linux` al token de Star Citizen (sin prefijo `kb1_`).
pub fn x56_key_to_sc_key(name: &str) -> Option<&'static str> {
    let up = name.trim().to_ascii_uppercase();
    let n = up.strip_prefix("KEY_").unwrap_or(&up);
    let sc = match n {
        "ESC" | "ESCAPE" => "escape",
        "1" => "1",
        "2" => "2",
        "3" => "3",
        "4" => "4",
        "5" => "5",
        "6" => "6",
        "7" => "7",
        "8" => "8",
        "9" => "9",
        "0" => "0",
        "-" | "MINUS" => "minus",
        "=" | "EQUAL" | "EQUALS" => "equals",
        "BACKSPACE" => "backspace",
        "TAB" => "tab",
        "Q" => "q",
        "W" => "w",
        "E" => "e",
        "R" => "r",
        "T" => "t",
        "Y" => "y",
        "U" => "u",
        "I" => "i",
        "O" => "o",
        "P" => "p",
        "[" | "LEFTBRACE" | "LEFTBRACKET" => "lbracket",
        "]" | "RIGHTBRACE" | "RIGHTBRACKET" => "rbracket",
        "ENTER" | "RETURN" => "return",
        "CTRL" | "CONTROL" | "LCTRL" | "LEFTCTRL" | "LEFTCONTROL" => "lctrl",
        "A" => "a",
        "S" => "s",
        "D" => "d",
        "F" => "f",
        "G" => "g",
        "H" => "h",
        "J" => "j",
        "K" => "k",
        "L" => "l",
        ";" | "SEMICOLON" => "semicolon",
        "'" | "APOSTROPHE" => "apostrophe",
        "`" | "GRAVE" => "grave",
        "SHIFT" | "LSHIFT" | "LEFTSHIFT" => "lshift",
        "\\" | "BACKSLASH" => "backslash",
        "Z" => "z",
        "X" => "x",
        "C" => "c",
        "V" => "v",
        "B" => "b",
        "N" => "n",
        "M" => "m",
        "," | "COMMA" => "comma",
        "." | "DOT" | "PERIOD" => "period",
        "/" | "SLASH" => "slash",
        "RSHIFT" | "RIGHTSHIFT" => "rshift",
        "KPASTERISK" | "NUMMULTIPLY" | "NUMPAD_MULTIPLY" => "np_multiply",
        "ALT" | "LALT" | "LEFTALT" => "lalt",
        "SPACE" | "SPACEBAR" => "space",
        "CAPSLOCK" => "capslock",
        "F1" => "f1",
        "F2" => "f2",
        "F3" => "f3",
        "F4" => "f4",
        "F5" => "f5",
        "F6" => "f6",
        "F7" => "f7",
        "F8" => "f8",
        "F9" => "f9",
        "F10" => "f10",
        "F11" => "f11",
        "F12" => "f12",
        "NUMLOCK" => "numlock",
        "SCROLLLOCK" => "scrolllock",
        "KP7" | "NUM7" | "NUMPAD7" | "NUMPAD_7" => "np_7",
        "KP8" | "NUM8" | "NUMPAD8" | "NUMPAD_8" => "np_8",
        "KP9" | "NUM9" | "NUMPAD9" | "NUMPAD_9" => "np_9",
        "KPMINUS" | "NUMMINUS" | "NUMSUBTRACT" | "NUMPAD_SUBTRACT" => "np_subtract",
        "KP4" | "NUM4" | "NUMPAD4" | "NUMPAD_4" => "np_4",
        "KP5" | "NUM5" | "NUMPAD5" | "NUMPAD_5" => "np_5",
        "KP6" | "NUM6" | "NUMPAD6" | "NUMPAD_6" => "np_6",
        "KPPLUS" | "NUMPLUS" | "NUMADD" | "NUMPAD_ADD" => "np_add",
        "KP1" | "NUM1" | "NUMPAD1" | "NUMPAD_1" => "np_1",
        "KP2" | "NUM2" | "NUMPAD2" | "NUMPAD_2" => "np_2",
        "KP3" | "NUM3" | "NUMPAD3" | "NUMPAD_3" => "np_3",
        "KP0" | "NUM0" | "NUMPAD0" | "NUMPAD_0" => "np_0",
        "KPDOT" | "NUMDOT" | "NUMDECIMAL" | "NUMPAD_DECIMAL" => "np_period",
        "KPENTER" | "NUMENTER" | "NUMPAD_ENTER" => "np_enter",
        "RCTRL" | "RIGHTCTRL" | "RIGHTCONTROL" => "rctrl",
        "KPSLASH" | "NUMDIVIDE" | "NUMPAD_DIVIDE" => "np_divide",
        "SYSRQ" | "PRINTSCREEN" | "PRTSC" => "print",
        "RALT" | "RIGHTALT" | "ALTGR" => "ralt",
        "HOME" => "home",
        "UP" | "ARROWUP" | "UPARROW" => "up",
        "PAGEUP" | "PGUP" => "pgup",
        "LEFT" | "ARROWLEFT" | "LEFTARROW" => "left",
        "RIGHT" | "ARROWRIGHT" | "RIGHTARROW" => "right",
        "END" => "end",
        "DOWN" | "ARROWDOWN" | "DOWNARROW" => "down",
        "PAGEDOWN" | "PGDN" => "pgdn",
        "INSERT" | "INS" => "insert",
        "DELETE" | "DEL" => "delete",
        "PAUSE" | "BREAK" => "pause",
        _ => return None,
    };
    Some(sc)
}

/// Convierte un token de tecla de Star Citizen (sin prefijo `kb1_`) al nombre canónico en `x56linux`.
pub fn sc_key_to_x56_key(sc_key: &str) -> Option<&'static str> {
    let low = sc_key.trim().to_ascii_lowercase();
    let x56 = match low.as_str() {
        "escape" | "esc" => "Esc",
        "1" => "1",
        "2" => "2",
        "3" => "3",
        "4" => "4",
        "5" => "5",
        "6" => "6",
        "7" => "7",
        "8" => "8",
        "9" => "9",
        "0" => "0",
        "minus" => "-",
        "equals" => "=",
        "backspace" => "Backspace",
        "tab" => "Tab",
        "q" => "Q",
        "w" => "W",
        "e" => "E",
        "r" => "R",
        "t" => "T",
        "y" => "Y",
        "u" => "U",
        "i" => "I",
        "o" => "O",
        "p" => "P",
        "lbracket" => "[",
        "rbracket" => "]",
        "return" | "enter" => "Enter",
        "lctrl" => "LCtrl",
        "a" => "A",
        "s" => "S",
        "d" => "D",
        "f" => "F",
        "g" => "G",
        "h" => "H",
        "j" => "J",
        "k" => "K",
        "l" => "L",
        "semicolon" => ";",
        "apostrophe" => "'",
        "grave" => "`",
        "lshift" => "LShift",
        "backslash" => "\\",
        "z" => "Z",
        "x" => "X",
        "c" => "C",
        "v" => "V",
        "b" => "B",
        "n" => "N",
        "m" => "M",
        "comma" => ",",
        "period" => ".",
        "slash" => "/",
        "rshift" => "RShift",
        "np_multiply" => "KPAsterisk",
        "lalt" => "LAlt",
        "space" => "Space",
        "capslock" => "CapsLock",
        "f1" => "F1",
        "f2" => "F2",
        "f3" => "F3",
        "f4" => "F4",
        "f5" => "F5",
        "f6" => "F6",
        "f7" => "F7",
        "f8" => "F8",
        "f9" => "F9",
        "f10" => "F10",
        "f11" => "F11",
        "f12" => "F12",
        "numlock" => "NumLock",
        "scrolllock" => "ScrollLock",
        "np_7" => "KP7",
        "np_8" => "KP8",
        "np_9" => "KP9",
        "np_subtract" => "KPMinus",
        "np_4" => "KP4",
        "np_5" => "KP5",
        "np_6" => "KP6",
        "np_add" => "KPPlus",
        "np_1" => "KP1",
        "np_2" => "KP2",
        "np_3" => "KP3",
        "np_0" => "KP0",
        "np_period" => "KPDot",
        "np_enter" => "KPEnter",
        "rctrl" => "RCtrl",
        "np_divide" => "KPSlash",
        "print" | "sysrq" => "SysRq",
        "ralt" => "RAlt",
        "home" => "Home",
        "up" => "Up",
        "pgup" => "PageUp",
        "left" => "Left",
        "right" => "Right",
        "end" => "End",
        "down" => "Down",
        "pgdn" => "PageDown",
        "insert" => "Insert",
        "delete" => "Delete",
        "pause" => "Pause",
        _ => return None,
    };
    Some(x56)
}

fn is_sc_modifier(sc_key: &str) -> bool {
    matches!(
        sc_key,
        "lctrl" | "rctrl" | "lalt" | "ralt" | "lshift" | "rshift" | "lwin" | "rwin"
    )
}

fn sc_modifier_rank(sc_key: &str) -> (u8, &str) {
    let rank = match sc_key {
        "lctrl" => 0,
        "rctrl" => 1,
        "lalt" => 2,
        "ralt" => 3,
        "lshift" => 4,
        "rshift" => 5,
        "lwin" => 6,
        "rwin" => 7,
        _ => 8,
    };
    (rank, sc_key)
}

fn strip_kb_prefix(token: &str) -> Option<&str> {
    let trimmed = token.trim();
    if let Some(rest) = trimmed.strip_prefix("kb") {
        if let Some(us_idx) = rest.find('_') {
            if rest[..us_idx].chars().all(|c| c.is_ascii_digit()) && us_idx > 0 {
                return Some(&rest[us_idx + 1..]);
            }
        }
    }
    None
}

/// Acorde de teclado normalizado en formato de Star Citizen (`kb1_...`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ScKeyChord {
    pub key: String,
    pub modifiers: Vec<String>,
}

impl ScKeyChord {
    pub fn normalized(key: impl Into<String>, mut modifiers: Vec<String>) -> Self {
        modifiers.sort_by(|a, b| sc_modifier_rank(a).cmp(&sc_modifier_rank(b)));
        modifiers.dedup();
        Self {
            key: key.into(),
            modifiers,
        }
    }

    pub fn from_x56_keys(keys: &[String]) -> Result<Self, GameError> {
        if keys.is_empty() {
            return Err(GameError::InvalidInput(
                "cannot convert empty key chord for Star Citizen".into(),
            ));
        }

        let mut translated = Vec::with_capacity(keys.len());
        for k in keys {
            let sc = x56_key_to_sc_key(k).ok_or_else(|| {
                GameError::InvalidInput(format!("unsupported Star Citizen key '{k}'"))
            })?;
            translated.push(sc.to_string());
        }

        let mut modifiers = Vec::new();
        let mut primary: Option<String> = None;

        for (idx, sc) in translated.iter().enumerate() {
            let is_last = idx + 1 == translated.len();
            if is_sc_modifier(sc) && (!is_last || primary.is_some()) {
                modifiers.push(sc.clone());
            } else if let Some(prev) = primary.replace(sc.clone()) {
                modifiers.push(prev);
            }
        }

        let key = primary.ok_or_else(|| {
            GameError::InvalidInput("cannot convert empty key chord for Star Citizen".into())
        })?;
        Ok(Self::normalized(key, modifiers))
    }

    /// Parsea un atributo `input="..."` de Star Citizen (ej. `"kb1_lctrl+g"` o `"kb1_lctrl+kb1_g"`).
    pub fn parse_rebind_input(input: &str) -> Option<Self> {
        let trimmed = input.trim();
        if trimmed.is_empty() || !trimmed.starts_with("kb") {
            return None;
        }
        // Asegura que el primer token lleva prefijo `kb<N>_`
        let _first_stripped = strip_kb_prefix(trimmed.split('+').next()?)?;

        let mut tokens = Vec::new();
        for part in trimmed.split('+') {
            let raw = strip_kb_prefix(part).unwrap_or_else(|| part.trim());
            let low = raw.to_ascii_lowercase();
            if low.is_empty() || sc_key_to_x56_key(&low).is_none() {
                return None;
            }
            tokens.push(low);
        }

        if tokens.is_empty() {
            return None;
        }

        let mut modifiers = Vec::new();
        let mut primary: Option<String> = None;
        for (idx, tok) in tokens.iter().enumerate() {
            let is_last = idx + 1 == tokens.len();
            if is_sc_modifier(tok) && (!is_last || primary.is_some()) {
                modifiers.push(tok.clone());
            } else if let Some(prev) = primary.replace(tok.clone()) {
                modifiers.push(prev);
            }
        }

        let key = primary?;
        Some(Self::normalized(key, modifiers))
    }

    /// Serializa este acorde en formato `input="..."` de Star Citizen (`kb1_...`).
    pub fn to_rebind_input(&self) -> String {
        if self.modifiers.is_empty() {
            format!("kb1_{}", self.key)
        } else {
            format!("kb1_{}+{}", self.modifiers.join("+"), self.key)
        }
    }

    pub fn to_x56_keys(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.modifiers.len() + 1);
        for m in &self.modifiers {
            out.push(
                sc_key_to_x56_key(m)
                    .map(String::from)
                    .unwrap_or_else(|| m.clone()),
            );
        }
        out.push(
            sc_key_to_x56_key(&self.key)
                .map(String::from)
                .unwrap_or_else(|| self.key.clone()),
        );
        out
    }

    pub fn display_string(&self) -> String {
        self.to_x56_keys().join(" + ")
    }
}

/// Resuelve un `input="jsX_buttonY"` o `"jsX_hat1_up"` de Star Citizen a `button_id` de `x56-core`.
pub fn sc_joy_input_to_button_id(
    input: &str,
    instance_map: &BTreeMap<u8, DeviceKind>,
) -> Option<String> {
    let trimmed = input.trim().to_ascii_lowercase();
    let rest = trimmed.strip_prefix("js")?;
    let us_idx = rest.find('_')?;
    let inst: u8 = rest[..us_idx].parse().ok()?;
    let key_part = &rest[us_idx + 1..];

    let kind = instance_map.get(&inst).copied().or(match inst {
        1 => Some(DeviceKind::Stick),
        2 => Some(DeviceKind::Throttle),
        _ => None,
    })?;

    let target_index: u8 = if let Some(num_str) = key_part.strip_prefix("button") {
        let n: u8 = num_str.parse().ok()?;
        n.checked_sub(1)?
    } else {
        match key_part {
            "hat1_up" => 100,
            "hat1_right" => 101,
            "hat1_down" => 102,
            "hat1_left" => 103,
            _ => return None,
        }
    };

    catalog_for_device(kind)
        .into_iter()
        .find(|d| d.index == target_index)
        .map(|d| d.id)
}

// ---------------------------------------------------------------------------
// Parser XML sin pérdidas y parcheador quirúrgico para `<ActionMaps>`
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScRebind {
    pub tag: String,
    pub input: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScActionEntry {
    pub actionmap: String,
    pub action: String,
    pub rebinds: Vec<ScRebind>,
}

/// Documento `actionmaps.xml` / `layout_*_exported.xml` con mutaciones quirúrgicas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScActionMapsDocument {
    pub raw_xml: String,
    pub profile_name: String,
    pub joystick_instances: BTreeMap<u8, DeviceKind>,
    pub actions: BTreeMap<String, ScActionEntry>,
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
                .ok_or_else(|| GameError::InvalidInput("unterminated PI".into()))?;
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

fn find_root_actionmaps(xml: &str) -> Result<Span, GameError> {
    let mut pos = skip_ws_and_specials(xml, 0)?;
    while pos < xml.len() {
        if xml[pos..].starts_with("<ActionMaps") {
            return parse_element_at(xml, pos);
        }
        if let Some(next_lt) = xml[pos + 1..].find('<') {
            pos = skip_ws_and_specials(xml, pos + 1 + next_lt)?;
        } else {
            break;
        }
    }
    Err(GameError::InvalidInput(
        "missing <ActionMaps> root element in Star Citizen XML".into(),
    ))
}

fn detect_x56_kind_from_product(product: &str) -> Option<DeviceKind> {
    let low = product.to_ascii_lowercase();
    if low.contains("throttle") || low.contains("a2210738") || low.contains("a22106a3") {
        Some(DeviceKind::Throttle)
    } else if low.contains("x-56")
        || low.contains("x56")
        || low.contains("stick")
        || low.contains("22210738")
        || low.contains("222106a3")
    {
        Some(DeviceKind::Stick)
    } else {
        None
    }
}

type ParsedSc = (
    String,
    BTreeMap<u8, DeviceKind>,
    BTreeMap<String, ScActionEntry>,
);

fn parse_sc_xml(xml: &str) -> Result<ParsedSc, GameError> {
    let root = find_root_actionmaps(xml)?;
    let root_tag = &xml[root.full_start..root.open_end];
    let mut profile_name = extract_attr(root_tag, "profileName").unwrap_or_default();
    let mut joystick_instances = BTreeMap::new();
    let mut actions = BTreeMap::new();

    if !root.self_closing {
        for child in direct_children(xml, root.inner_start, root.inner_end)? {
            let cname = &xml[child.name_start..child.name_end];
            let ctag = &xml[child.full_start..child.open_end];

            if cname == "CustomisationUIHeader" && profile_name.is_empty() {
                if let Some(lbl) = extract_attr(ctag, "label") {
                    profile_name = lbl;
                }
            } else if cname == "options" {
                let opt_type = extract_attr(ctag, "type").unwrap_or_default();
                if opt_type.eq_ignore_ascii_case("joystick") {
                    if let (Some(inst_str), Some(product)) = (
                        extract_attr(ctag, "instance"),
                        extract_attr(ctag, "Product"),
                    ) {
                        if let Ok(inst) = inst_str.parse::<u8>() {
                            if let Some(kind) = detect_x56_kind_from_product(&product) {
                                joystick_instances.insert(inst, kind);
                            }
                        }
                    }
                }
            } else if cname == "actionmap" && !child.self_closing {
                let map_name = extract_attr(ctag, "name").unwrap_or_default();
                for act_span in direct_children(xml, child.inner_start, child.inner_end)? {
                    if &xml[act_span.name_start..act_span.name_end] != "action" {
                        continue;
                    }
                    let act_tag = &xml[act_span.full_start..act_span.open_end];
                    let act_name = extract_attr(act_tag, "name").unwrap_or_default();
                    let mut rebinds = Vec::new();
                    if !act_span.self_closing {
                        for rb_span in
                            direct_children(xml, act_span.inner_start, act_span.inner_end)?
                        {
                            let rtag_name = &xml[rb_span.name_start..rb_span.name_end];
                            if rtag_name == "rebind" || rtag_name == "addbind" {
                                let rb_tag = &xml[rb_span.full_start..rb_span.open_end];
                                let input = extract_attr(rb_tag, "input").unwrap_or_default();
                                rebinds.push(ScRebind {
                                    tag: rtag_name.to_string(),
                                    input,
                                });
                            }
                        }
                    }
                    let key = format!("{map_name}:{act_name}");
                    actions.insert(
                        key,
                        ScActionEntry {
                            actionmap: map_name.clone(),
                            action: act_name,
                            rebinds,
                        },
                    );
                }
            }
        }
    }

    Ok((profile_name, joystick_instances, actions))
}

impl ScActionMapsDocument {
    pub fn parse(xml: &str) -> Result<Self, GameError> {
        let (profile_name, joystick_instances, actions) = parse_sc_xml(xml)?;
        Ok(Self {
            raw_xml: xml.to_string(),
            profile_name,
            joystick_instances,
            actions,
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
        Self::parse(BUILTIN_SC_TEMPLATE_XML)
    }

    pub fn to_xml(&self) -> &str {
        &self.raw_xml
    }

    fn resync(&mut self) -> Result<(), GameError> {
        let (profile_name, joystick_instances, actions) = parse_sc_xml(&self.raw_xml)?;
        self.profile_name = profile_name;
        self.joystick_instances = joystick_instances;
        self.actions = actions;
        Ok(())
    }

    /// Resuelve `"actionmap:action"` o `"action"` a la clave canónica en `self.actions`.
    pub fn resolve_action_key(&self, spec: &str) -> Option<String> {
        let trimmed = spec.trim();
        if self.actions.contains_key(trimmed) {
            return Some(trimmed.to_string());
        }
        self.actions
            .iter()
            .find(|(_, entry)| entry.action == trimmed)
            .map(|(k, _)| k.clone())
    }

    /// Actualiza `profileName` en `<ActionMaps>` y `label` en `<CustomisationUIHeader>`.
    pub fn set_profile_name(&mut self, name: &str) -> Result<(), GameError> {
        let clean = name.trim();
        let root = find_root_actionmaps(&self.raw_xml)?;
        let new_root = replace_or_insert_attr(
            &self.raw_xml[root.full_start..root.open_end],
            "profileName",
            clean,
        );
        self.raw_xml
            .replace_range(root.full_start..root.open_end, &new_root);

        let root_after = find_root_actionmaps(&self.raw_xml)?;
        if !root_after.self_closing {
            if let Some(ui_span) =
                direct_children(&self.raw_xml, root_after.inner_start, root_after.inner_end)?
                    .into_iter()
                    .find(|c| &self.raw_xml[c.name_start..c.name_end] == "CustomisationUIHeader")
            {
                let new_ui = replace_or_insert_attr(
                    &self.raw_xml[ui_span.full_start..ui_span.open_end],
                    "label",
                    clean,
                );
                self.raw_xml
                    .replace_range(ui_span.full_start..ui_span.open_end, &new_ui);
            }
        }

        self.resync()
    }

    /// Parchea o inserta el enlace de teclado (`kb1_...`) para `"actionmap:action"` o `"action"`.
    pub fn set_action_keyboard_rebind(
        &mut self,
        action_spec: &str,
        chord: &ScKeyChord,
    ) -> Result<(), GameError> {
        let resolved_key = self.resolve_action_key(action_spec);
        let (target_map, target_act) = if let Some(ref full) = resolved_key {
            let (m, a) = full.split_once(':').unwrap_or(("spaceship_general", full));
            (m.to_string(), a.to_string())
        } else if let Some((m, a)) = action_spec.trim().split_once(':') {
            (m.trim().to_string(), a.trim().to_string())
        } else {
            (
                "spaceship_general".to_string(),
                action_spec.trim().to_string(),
            )
        };

        let rebind_input = chord.to_rebind_input();
        let root = find_root_actionmaps(&self.raw_xml)?;
        if root.self_closing {
            return Err(GameError::InvalidInput(
                "cannot insert actionmap into self-closing <ActionMaps />".into(),
            ));
        }

        let map_span_opt = direct_children(&self.raw_xml, root.inner_start, root.inner_end)?
            .into_iter()
            .find(|c| {
                &self.raw_xml[c.name_start..c.name_end] == "actionmap"
                    && extract_attr(&self.raw_xml[c.full_start..c.open_end], "name").as_deref()
                        == Some(target_map.as_str())
            });

        if let Some(map_span) = map_span_opt {
            if !map_span.self_closing {
                if let Some(act_span) =
                    direct_children(&self.raw_xml, map_span.inner_start, map_span.inner_end)?
                        .into_iter()
                        .find(|a| {
                            &self.raw_xml[a.name_start..a.name_end] == "action"
                                && extract_attr(&self.raw_xml[a.full_start..a.open_end], "name")
                                    .as_deref()
                                    == Some(target_act.as_str())
                        })
                {
                    if !act_span.self_closing {
                        let rb_spans = direct_children(
                            &self.raw_xml,
                            act_span.inner_start,
                            act_span.inner_end,
                        )?;
                        let kb_or_empty = rb_spans.iter().find(|r| {
                            let rname = &self.raw_xml[r.name_start..r.name_end];
                            if rname != "rebind" && rname != "addbind" {
                                return false;
                            }
                            let inp =
                                extract_attr(&self.raw_xml[r.full_start..r.open_end], "input")
                                    .unwrap_or_default();
                            inp.trim().is_empty() || inp.trim().starts_with("kb")
                        });

                        if let Some(rb) = kb_or_empty {
                            let new_rb = replace_or_insert_attr(
                                &self.raw_xml[rb.full_start..rb.open_end],
                                "input",
                                &rebind_input,
                            );
                            self.raw_xml
                                .replace_range(rb.full_start..rb.open_end, &new_rb);
                            return self.resync();
                        }

                        let has_rebind = rb_spans
                            .iter()
                            .any(|r| &self.raw_xml[r.name_start..r.name_end] == "rebind");
                        let tag = if has_rebind { "addbind" } else { "rebind" };
                        let insert = format!("\n\t\t\t<{tag} input=\"{rebind_input}\" />");
                        self.raw_xml.insert_str(act_span.inner_start, &insert);
                        return self.resync();
                    }

                    let escaped_act = xml_escape_attr(&target_act);
                    let replacement = format!(
                        "<action name=\"{escaped_act}\">\n\t\t\t<rebind input=\"{rebind_input}\" />\n\t\t</action>"
                    );
                    self.raw_xml
                        .replace_range(act_span.full_start..act_span.full_end, &replacement);
                    return self.resync();
                }

                let escaped_act = xml_escape_attr(&target_act);
                let new_act = format!(
                    "\t\t<action name=\"{escaped_act}\">\n\t\t\t<rebind input=\"{rebind_input}\" />\n\t\t</action>\n\t"
                );
                self.raw_xml.insert_str(map_span.inner_end, &new_act);
                return self.resync();
            }
        }

        let escaped_map = xml_escape_attr(&target_map);
        let escaped_act = xml_escape_attr(&target_act);
        let new_block = format!(
            "\t<actionmap name=\"{escaped_map}\">\n\t\t<action name=\"{escaped_act}\">\n\t\t\t<rebind input=\"{rebind_input}\" />\n\t\t</action>\n\t</actionmap>\n"
        );
        self.raw_xml.insert_str(root.inner_end, &new_block);
        self.resync()
    }

    /// Limpia el enlace de un botón X56 (`jsX_buttonY` / `jsX_hat1_*`) en una acción concreta.
    pub fn clear_x56_button_rebind(
        &mut self,
        action_key: &str,
        target_button_id: &str,
    ) -> Result<bool, GameError> {
        let (target_map, target_act) = action_key.split_once(':').ok_or_else(|| {
            GameError::InvalidInput(format!("invalid SC action key '{action_key}'"))
        })?;

        let root = find_root_actionmaps(&self.raw_xml)?;
        let Some(map_span) = direct_children(&self.raw_xml, root.inner_start, root.inner_end)?
            .into_iter()
            .find(|c| {
                &self.raw_xml[c.name_start..c.name_end] == "actionmap"
                    && extract_attr(&self.raw_xml[c.full_start..c.open_end], "name").as_deref()
                        == Some(target_map)
                    && !c.self_closing
            })
        else {
            return Ok(false);
        };

        let Some(act_span) =
            direct_children(&self.raw_xml, map_span.inner_start, map_span.inner_end)?
                .into_iter()
                .find(|a| {
                    &self.raw_xml[a.name_start..a.name_end] == "action"
                        && extract_attr(&self.raw_xml[a.full_start..a.open_end], "name").as_deref()
                            == Some(target_act)
                        && !a.self_closing
                })
        else {
            return Ok(false);
        };

        let rb_spans = direct_children(&self.raw_xml, act_span.inner_start, act_span.inner_end)?;
        for rb in rb_spans.into_iter().rev() {
            let rname = &self.raw_xml[rb.name_start..rb.name_end];
            if rname != "rebind" && rname != "addbind" {
                continue;
            }
            let inp = extract_attr(&self.raw_xml[rb.full_start..rb.open_end], "input")
                .unwrap_or_default();
            if sc_joy_input_to_button_id(&inp, &self.joystick_instances).as_deref()
                == Some(target_button_id)
            {
                let cleared =
                    replace_or_insert_attr(&self.raw_xml[rb.full_start..rb.open_end], "input", "");
                self.raw_xml
                    .replace_range(rb.full_start..rb.open_end, &cleared);
                self.resync()?;
                return Ok(true);
            }
        }

        Ok(false)
    }
}

// ---------------------------------------------------------------------------
// Auditoría, Importación, Exportación e Inyección
// ---------------------------------------------------------------------------

fn build_sc_keyboard_index(doc: &ScActionMapsDocument) -> BTreeMap<ScKeyChord, Vec<String>> {
    let mut index: BTreeMap<ScKeyChord, Vec<String>> = BTreeMap::new();
    for (action_key, entry) in &doc.actions {
        for rb in &entry.rebinds {
            if let Some(chord) = ScKeyChord::parse_rebind_input(&rb.input) {
                let list = index.entry(chord).or_default();
                if !list.contains(action_key) {
                    list.push(action_key.clone());
                }
            }
        }
    }
    index
}

fn entry_matches_chord(entry: &ScActionEntry, chord: &ScKeyChord) -> bool {
    entry
        .rebinds
        .iter()
        .any(|rb| ScKeyChord::parse_rebind_input(&rb.input).as_ref() == Some(chord))
}

fn describe_entry_keyboard(entry: &ScActionEntry) -> String {
    let parts: Vec<String> = entry
        .rebinds
        .iter()
        .filter_map(|rb| ScKeyChord::parse_rebind_input(&rb.input))
        .map(|c| c.display_string())
        .collect();
    if parts.is_empty() {
        "{unassigned}".to_string()
    } else {
        parts.join(" / ")
    }
}

pub fn audit_profile_against_sc(
    profile: &FullProfile,
    doc: &ScActionMapsDocument,
) -> GameAuditReport {
    let mut report = GameAuditReport {
        game: GameId::StarCitizen,
        preset_name: doc.profile_name.clone(),
        keyboard_layout: None,
        ..GameAuditReport::default()
    };

    let chord_index = build_sc_keyboard_index(doc);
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

                let cell_actions = cell.actions_for_game(SC_GAME_SLUG);
                if !cell_actions.is_empty() {
                    report.explicit_actions_count += 1;
                }

                if cell.is_sequence() {
                    let mut all_ok = true;
                    for step in cell.effective_steps() {
                        match ScKeyChord::from_x56_keys(&step.keys) {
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

                let Ok(chord) = ScKeyChord::from_x56_keys(&cell.keys) else {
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
                            .resolve_action_key(act_spec)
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
        for rb in &entry.rebinds {
            if let Some(btn_id) = sc_joy_input_to_button_id(&rb.input, &doc.joystick_instances) {
                let list = joy_actions_by_btn.entry(btn_id).or_default();
                if !list.contains(action_key) {
                    list.push(action_key.clone());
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

pub fn import_sc_into_profile(
    profile: &mut FullProfile,
    doc: &ScActionMapsDocument,
    mode: ImportMode,
) -> Result<GameImportReport, GameError> {
    let mut report = GameImportReport {
        game: GameId::StarCitizen,
        ..GameImportReport::default()
    };
    let chord_index = build_sc_keyboard_index(doc);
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
                    let current_actions = cell.actions_for_game(SC_GAME_SLUG);
                    if sync_keys_from_binds && !current_actions.is_empty() {
                        if let Some(first_act) = current_actions.first() {
                            if let Some(entry) = doc
                                .resolve_action_key(first_act)
                                .and_then(|k| doc.actions.get(&k))
                            {
                                if let Some(c) = entry
                                    .rebinds
                                    .iter()
                                    .find_map(|rb| ScKeyChord::parse_rebind_input(&rb.input))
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
                        if let Ok(chord) = ScKeyChord::from_x56_keys(&cell.keys) {
                            if let Some(actions) = chord_index.get(&chord) {
                                cell.set_actions_for_game(SC_GAME_SLUG, actions.clone());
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
                for rb in &entry.rebinds {
                    if let Some(btn_id) =
                        sc_joy_input_to_button_id(&rb.input, &doc.joystick_instances)
                    {
                        let list = joy_to_actions.entry(btn_id).or_default();
                        if !list.contains(action_key) {
                            list.push(action_key.clone());
                        }
                    }
                }
            }

            let target_bindings = prog.bindings_for_mut(target_mode);
            for (button_id, actions) in joy_to_actions {
                let mut found_chord: Option<ScKeyChord> = None;
                for act in &actions {
                    if let Some(entry) = doc.actions.get(act) {
                        found_chord = entry
                            .rebinds
                            .iter()
                            .find_map(|rb| ScKeyChord::parse_rebind_input(&rb.input));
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
                new_cell.set_actions_for_game(SC_GAME_SLUG, actions);
                target_bindings.cells.insert(button_id, new_cell);
                report.cells_imported += 1;
            }
        }
    }

    if profile.target_game.is_none() {
        profile.target_game = Some(SC_GAME_SLUG.to_string());
    }

    let assigned_chords: BTreeSet<ScKeyChord> = ModeSlot::ALL
        .into_iter()
        .flat_map(|m| prog.bindings_for(m).cells.values())
        .filter(|c| c.is_assigned() && !c.is_sequence())
        .filter_map(|c| ScKeyChord::from_x56_keys(&c.keys).ok())
        .collect();

    for (action_key, entry) in &doc.actions {
        if let Some(chord) = entry
            .rebinds
            .iter()
            .find_map(|rb| ScKeyChord::parse_rebind_input(&rb.input))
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

pub fn export_profile_to_sc(
    profile: &FullProfile,
    template: &ScActionMapsDocument,
    opts: &GameExportOptions,
) -> Result<(ScActionMapsDocument, GameExportReport), GameError> {
    let mut doc = template.clone();
    let target_name = opts
        .preset_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if template.profile_name.trim().is_empty() {
                "X56DeckStarCitizen"
            } else {
                template.profile_name.trim()
            }
        })
        .to_string();
    doc.set_profile_name(&target_name)?;

    let mut report = GameExportReport {
        game: GameId::StarCitizen,
        preset_name: doc.profile_name.clone(),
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

                let cell_actions = cell.actions_for_game(SC_GAME_SLUG);
                if cell_actions.is_empty() {
                    if !cell.is_sequence() {
                        report.unlinked_cells.push((mode, button_id.clone()));
                    }
                    continue;
                }
                if cell.is_sequence() {
                    continue;
                }

                let chord = ScKeyChord::from_x56_keys(&cell.keys)?;
                for act_spec in &cell_actions {
                    doc.set_action_keyboard_rebind(act_spec, &chord)?;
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
            for rb in &entry.rebinds {
                if let Some(btn_id) = sc_joy_input_to_button_id(&rb.input, &doc.joystick_instances)
                {
                    if uinput_buttons.contains(&btn_id) {
                        to_clear.push((action_key.clone(), btn_id));
                    }
                }
            }
        }

        for (action_key, btn_id) in to_clear {
            if doc.clear_x56_button_rebind(&action_key, &btn_id)? {
                report.conflicts_stripped.push((action_key, btn_id));
            }
        }
    }

    Ok((doc, report))
}

fn unix_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn backup_file_if_exists(path: &Path) -> Result<Option<PathBuf>, GameError> {
    if !path.is_file() {
        return Ok(None);
    }
    let ts = unix_timestamp_secs();
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("backup");
    let bak_path = path.with_file_name(format!("{file_name}.bak.{ts}"));
    fs::copy(path, &bak_path).map_err(|source| GameError::Io {
        path: bak_path.clone(),
        source,
    })?;
    Ok(Some(bak_path))
}

fn sanitize_mapping_stem(name: &str) -> String {
    let cleaned: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "X56DeckStarCitizen".to_string()
    } else {
        cleaned
    }
}

pub fn install_sc_to_dir(
    doc: &ScActionMapsDocument,
    dir: &Path,
    opts: &GameExportOptions,
    report: &mut GameExportReport,
) -> Result<PathBuf, GameError> {
    let dir_name = dir.file_name().and_then(|n| n.to_str()).unwrap_or_default();

    let (mappings_dir, live_actionmaps_path) = if dir_name.eq_ignore_ascii_case("Mappings") {
        (dir.to_path_buf(), None)
    } else {
        (
            dir.join("Controls/Mappings"),
            Some(dir.join("Profiles/default/actionmaps.xml")),
        )
    };

    fs::create_dir_all(&mappings_dir).map_err(|source| GameError::Io {
        path: mappings_dir.clone(),
        source,
    })?;

    let stem = sanitize_mapping_stem(&doc.profile_name);
    let mapping_path = mappings_dir.join(format!("layout_{stem}_exported.xml"));
    if opts.create_backup {
        report.backup_path = backup_file_if_exists(&mapping_path)?;
    }

    fs::write(&mapping_path, doc.to_xml()).map_err(|source| GameError::Io {
        path: mapping_path.clone(),
        source,
    })?;
    report.output_path = Some(mapping_path.clone());

    if opts.activate_preset {
        if let Some(live_path) = live_actionmaps_path {
            if let Some(parent) = live_path.parent() {
                fs::create_dir_all(parent).map_err(|source| GameError::Io {
                    path: parent.to_path_buf(),
                    source,
                })?;
            }
            if opts.create_backup {
                report.preset_backup = backup_file_if_exists(&live_path)?;
            }
            fs::write(&live_path, doc.to_xml()).map_err(|source| GameError::Io {
                path: live_path,
                source,
            })?;
            report.preset_activated = true;
        }
    }

    Ok(mapping_path)
}

// ---------------------------------------------------------------------------
// Adaptador GameAdapter para Star Citizen
// ---------------------------------------------------------------------------

/// Adaptador unificado [`GameAdapter`] para Star Citizen (`actionmaps.xml`).
pub struct StarCitizenAdapter;

impl StarCitizenAdapter {
    pub fn descriptor_static() -> GameDescriptor {
        GameDescriptor {
            id: GameId::StarCitizen,
            slug: GameId::StarCitizen.slug(),
            short_code: GameId::StarCitizen.short_code(),
            name: GameId::StarCitizen.display_name(),
            native_format: "actionmaps.xml (XML)",
            platform_hint: "Wine / Lutris / LUG-Helper",
            capabilities: GameCapabilities {
                implemented: true,
                supports_auto_detect: true,
                supports_audit: true,
                supports_import: true,
                supports_export: true,
                supports_inject: true,
                supports_sub_target: false,
                supports_start_preset: true,
                supports_strip_interface0: true,
                file_extensions: &["xml"],
            },
        }
    }

    fn resolve_sc_doc(file_path: Option<&Path>) -> Result<ScActionMapsDocument, GameError> {
        if let Some(path) = file_path {
            return ScActionMapsDocument::load_from_file(path);
        }
        for inst in detect_sc_installations() {
            if let Some(active) = inst.active_file {
                return ScActionMapsDocument::load_from_file(active);
            }
        }
        ScActionMapsDocument::builtin_template()
    }
}

impl GameAdapter for StarCitizenAdapter {
    fn descriptor(&self) -> GameDescriptor {
        Self::descriptor_static()
    }

    fn detect(&self) -> Vec<GameInstallation> {
        detect_sc_installations()
    }

    fn audit(
        &self,
        profile: &FullProfile,
        file_path: Option<&Path>,
    ) -> Result<GameAuditReport, GameError> {
        let doc = Self::resolve_sc_doc(file_path)?;
        Ok(audit_profile_against_sc(profile, &doc))
    }

    fn import(
        &self,
        profile: &mut FullProfile,
        file_path: Option<&Path>,
        opts: &GameImportOptions,
    ) -> Result<GameImportReport, GameError> {
        let doc = Self::resolve_sc_doc(file_path)?;
        import_sc_into_profile(profile, &doc, opts.mode)
    }

    fn export_to_file(
        &self,
        profile: &FullProfile,
        template_path: Option<&Path>,
        output_path: &Path,
        opts: &GameExportOptions,
    ) -> Result<GameExportReport, GameError> {
        let template = Self::resolve_sc_doc(template_path)?;
        let (doc, mut report) = export_profile_to_sc(profile, &template, opts)?;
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
            detect_sc_installations()
                .into_iter()
                .next()
                .map(|i| i.config_dir)
                .ok_or(GameError::ConfigDirNotFound(GameId::StarCitizen))?
        };
        let template = Self::resolve_sc_doc(template_path)?;
        let (doc, mut report) = export_profile_to_sc(profile, &template, opts)?;
        let _written = install_sc_to_dir(&doc, &dir, opts, &mut report)?;
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buttons::{is_valid_key_name, ProgrammingProfile};

    #[test]
    fn key_translation_and_rebind_parsing_cover_modifiers_and_prefixes() {
        let pairs = [
            ("LCtrl", "lctrl"),
            ("LShift", "lshift"),
            ("LAlt", "lalt"),
            ("Space", "space"),
            ("Backspace", "backspace"),
            ("Enter", "return"),
            ("PageUp", "pgup"),
            ("PageDown", "pgdn"),
            ("KP0", "np_0"),
            ("KP8", "np_8"),
            ("=", "equals"),
            ("-", "minus"),
            ("F8", "f8"),
        ];
        for (x56, sc) in pairs {
            assert_eq!(x56_key_to_sc_key(x56), Some(sc));
            let back = sc_key_to_x56_key(sc).expect("maps back to x56");
            assert!(
                is_valid_key_name(back),
                "key '{back}' must be valid for uinput"
            );
        }

        let c1 = ScKeyChord::parse_rebind_input("kb1_lctrl+g").expect("parses kb1_lctrl+g");
        let c2 = ScKeyChord::parse_rebind_input("kb1_lctrl+kb1_g").expect("parses kb1_lctrl+kb1_g");
        assert_eq!(c1, c2);
        assert_eq!(c1.to_rebind_input(), "kb1_lctrl+g");
        assert_eq!(c1.to_x56_keys(), vec!["LCtrl", "G"]);

        let multi = ScKeyChord::parse_rebind_input("kb1_lshift+lctrl+f").expect("multi-modifier");
        assert_eq!(multi.modifiers, vec!["lctrl", "lshift"]);
        assert_eq!(multi.key, "f");
        assert_eq!(multi.to_rebind_input(), "kb1_lctrl+lshift+f");
    }

    #[test]
    fn parses_builtin_template_and_swapped_joystick_instances() {
        let doc = ScActionMapsDocument::builtin_template().expect("builtin SC template parses");
        assert_eq!(doc.profile_name, "X56DeckStarCitizen");
        assert_eq!(doc.joystick_instances.get(&1), Some(&DeviceKind::Stick));
        assert_eq!(doc.joystick_instances.get(&2), Some(&DeviceKind::Throttle));

        let fire = doc
            .actions
            .get("spaceship_weapons:v_attack_group1")
            .expect("v_attack_group1 present");
        assert_eq!(fire.rebinds[0].input, "js1_button1");
        assert_eq!(
            sc_joy_input_to_button_id(&fire.rebinds[0].input, &doc.joystick_instances).as_deref(),
            Some("stick_trigger")
        );

        let swapped_xml = BUILTIN_SC_TEMPLATE_XML
            .replace(
                "instance=\"1\" Product=\"Saitek Pro Flight X-56 Rhino Stick",
                "instance=\"2\" Product=\"Saitek Pro Flight X-56 Rhino Stick",
            )
            .replace(
                "instance=\"2\" Product=\"Saitek Pro Flight X-56 Rhino Throttle",
                "instance=\"1\" Product=\"Saitek Pro Flight X-56 Rhino Throttle",
            );
        let swapped = ScActionMapsDocument::parse(&swapped_xml).expect("swapped XML parses");
        assert_eq!(
            swapped.joystick_instances.get(&1),
            Some(&DeviceKind::Throttle)
        );
        assert_eq!(swapped.joystick_instances.get(&2), Some(&DeviceKind::Stick));
        assert_eq!(
            sc_joy_input_to_button_id("js1_button1", &swapped.joystick_instances).as_deref(),
            Some("thr_btn_e")
        );
    }

    #[test]
    fn audit_strips_interface0_conflicts_and_patches_rebinds_losslessly() {
        let mut prof = FullProfile::new("SC Pilot");
        let prog = prof
            .programming
            .get_or_insert_with(ProgrammingProfile::default);

        // 1. Conflicto intencional en stick_trigger (js1_button1 en template)
        prog.set_cell(
            ModeSlot::M1,
            CommandCell {
                button_id: "stick_trigger".into(),
                name: "Conflict Trigger".into(),
                keys: vec!["Space".into()],
                steps: Vec::new(),
                ed_actions: Vec::new(),
                game_actions: BTreeMap::new(),
            },
        );

        // 2. Celda vinculada explícitamente a Star Citizen con tecla nueva
        let mut landing = CommandCell {
            button_id: "thr_sw_3".into(),
            name: "Landing System".into(),
            keys: vec!["LCtrl".into(), "G".into()],
            steps: Vec::new(),
            ed_actions: Vec::new(),
            game_actions: BTreeMap::new(),
        };
        landing.set_actions_for_game(
            SC_GAME_SLUG,
            vec!["spaceship_movement:v_toggle_landing_system".into()],
        );
        prog.set_cell(ModeSlot::M1, landing);

        let template = ScActionMapsDocument::builtin_template().unwrap();
        let pre_audit = audit_profile_against_sc(&prof, &template);
        assert!(pre_audit
            .interface0_conflicts
            .iter()
            .any(|c| c.button_id == "stick_trigger"));
        assert!(pre_audit
            .mismatched_actions
            .iter()
            .any(|m| m.action.contains("v_toggle_landing_system")));

        let opts = GameExportOptions {
            preset_name: Some("MySCPreset".into()),
            strip_conflicting_interface0: true,
            ..GameExportOptions::default()
        };
        let (exported, exp_report) = export_profile_to_sc(&prof, &template, &opts).unwrap();
        assert_eq!(exported.profile_name, "MySCPreset");
        assert!(exp_report
            .actions_updated
            .contains(&"spaceship_movement:v_toggle_landing_system".to_string()));
        assert!(!exp_report.conflicts_stripped.is_empty());

        let reparsed = ScActionMapsDocument::parse(exported.to_xml()).unwrap();
        let post_audit = audit_profile_against_sc(&prof, &reparsed);
        assert!(post_audit.interface0_conflicts.is_empty());
        assert!(post_audit.mismatched_actions.is_empty());

        let landing_entry = reparsed
            .actions
            .get("spaceship_movement:v_toggle_landing_system")
            .unwrap();
        assert_eq!(landing_entry.rebinds[0].input, "kb1_lctrl+g");
        // Untouched bindings remain intact
        assert!(reparsed
            .actions
            .get("spaceship_weapons:v_attack_group2")
            .is_some_and(|e| e.rebinds[0].input == "js1_button2"));
    }

    #[test]
    fn link_import_and_inject_creates_mapping_backup_and_live_actionmaps() {
        let mut prof = FullProfile::new("SC Link Test");
        let prog = prof
            .programming
            .get_or_insert_with(ProgrammingProfile::default);
        prog.set_cell(
            ModeSlot::M1,
            CommandCell {
                button_id: "thr_sw_1".into(),
                name: "Quantum Spool".into(),
                keys: vec!["B".into()],
                steps: Vec::new(),
                ed_actions: Vec::new(),
                game_actions: BTreeMap::new(),
            },
        );
        prog.set_cell(
            ModeSlot::M1,
            CommandCell {
                button_id: "thr_sw_3".into(),
                name: "Landing Gear".into(),
                keys: vec!["N".into()],
                steps: Vec::new(),
                ed_actions: Vec::new(),
                game_actions: BTreeMap::new(),
            },
        );

        let adapter = StarCitizenAdapter;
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
            .expect("SC link import succeeds");
        assert_eq!(import_rep.cells_linked, 2);
        assert_eq!(prof.target_game.as_deref(), Some(SC_GAME_SLUG));

        let unique = format!(
            "x56linux_sc_test_{}_{}",
            std::process::id(),
            unix_timestamp_secs()
        );
        let user_dir = std::env::temp_dir().join(unique);
        let live_dir = user_dir.join("Profiles/default");
        let mappings_dir = user_dir.join("Controls/Mappings");
        fs::create_dir_all(&live_dir).unwrap();
        fs::create_dir_all(&mappings_dir).unwrap();
        fs::write(live_dir.join("actionmaps.xml"), BUILTIN_SC_TEMPLATE_XML).unwrap();
        fs::write(
            mappings_dir.join("layout_X56SCInstall_exported.xml"),
            BUILTIN_SC_TEMPLATE_XML,
        )
        .unwrap();

        let opts = GameExportOptions {
            preset_name: Some("X56SCInstall".into()),
            activate_preset: true,
            create_backup: true,
            ..GameExportOptions::default()
        };
        let exp_rep = adapter
            .inject(&prof, None, Some(&user_dir), &opts)
            .expect("inject succeeds");
        assert!(exp_rep.output_path.as_ref().is_some_and(|p| p.is_file()));
        assert!(exp_rep.backup_path.as_ref().is_some_and(|p| p.is_file()));
        assert!(exp_rep.preset_activated);
        assert!(exp_rep.preset_backup.as_ref().is_some_and(|p| p.is_file()));

        let inst = inspect_sc_user_dir(&user_dir, "Test").unwrap();
        assert!(inst.files.len() >= 2);
        assert!(inst
            .active_file
            .as_ref()
            .is_some_and(|p| p.ends_with("actionmaps.xml")));

        let _ = fs::remove_dir_all(&user_dir);
    }
}
