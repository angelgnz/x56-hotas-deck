//! Adaptador de IL-2 Sturmovik: Great Battles (`current.actions` / `devices.txt`) para `x56linux`.
//!
//! Soporta autodetección de carpetas `data/input` en Steam/Proton y Wine/Lutris,
//! mapeo dinámico Stick/Throttle desde `devices.txt` (con respaldo `joy0` = Stick,
//! `joy1` = Throttle), parser y parcheador quirúrgico sin pérdidas de `current.actions`,
//! auditoría de conflictos de Interfaz 0, importación/vinculación hacia TOML y
//! exportación/inyección con respaldo `.bak` y activación de `current.actions`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use x56_hid::DeviceKind;

use crate::buttons::{catalog_for_device, CommandCell, ModeSlot};
use crate::profile::FullProfile;

use super::common::{
    backup_file_if_exists, dedup_canonical_dirs, sanitize_file_stem, steam_common_game_dirs,
};
use super::elite::ImportMode;
use super::{
    ActionMismatch, CellActionLink, GameAdapter, GameAuditReport, GameBindingFile,
    GameCapabilities, GameDescriptor, GameError, GameExportOptions, GameExportReport, GameId,
    GameImportOptions, GameImportReport, GameInstallation, Interface0Conflict, MissingKeyIssue,
    NativeHoldInfo,
};

/// Plantilla integrada de IL-2 Sturmovik (`examples/X56DeckIl2.actions`).
pub const BUILTIN_IL2_TEMPLATE_ACTIONS: &str =
    include_str!("../../../../examples/X56DeckIl2.actions");

const IL2_GAME_SLUG: &str = "il2";
const IL2_STEAM_FOLDER: &str = "IL-2 Sturmovik Battle of Stalingrad";

// ---------------------------------------------------------------------------
// Autodetección Steam / Proton / Wine / Lutris
// ---------------------------------------------------------------------------

/// Detecta carpetas `data/input` de IL-2 Sturmovik en Steam/Proton y Wine/Lutris.
pub fn detect_il2_installations() -> Vec<GameInstallation> {
    let mut candidates: Vec<(PathBuf, String)> = Vec::new();

    if let Ok(env_dir) = std::env::var("X56_IL2_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            let sub = p.join("data/input");
            if sub.is_dir() {
                candidates.push((sub, "Custom".to_string()));
            }
            candidates.push((p, "Custom".to_string()));
        }
    }

    for steam_dir in steam_common_game_dirs(IL2_STEAM_FOLDER) {
        candidates.push((steam_dir.join("data/input"), "Steam / Proton".to_string()));
    }

    if let Ok(home) = std::env::var("HOME") {
        let h = PathBuf::from(home);
        let wine_rels = [
            "Games/il2-sturmovik/drive_c/Program Files/1C Game Studios/IL-2 Sturmovik Great Battles/data/input",
            "Games/il2-sturmovik/drive_c/Program Files (x86)/1C Game Studios/IL-2 Sturmovik Great Battles/data/input",
            "Games/il2-sturmovik/drive_c/IL-2 Sturmovik Great Battles/data/input",
            "Games/il2-sturmovik/drive_c/Program Files (x86)/IL-2 Sturmovik Battle of Stalingrad/data/input",
            "Games/il2-sturmovik/drive_c/Program Files/IL-2 Sturmovik Battle of Stalingrad/data/input",
        ];
        for rel in wine_rels {
            candidates.push((h.join(rel), "Wine / Lutris".to_string()));
        }
    }

    let mut installations = Vec::new();
    for (dir, runtime_tag) in dedup_canonical_dirs(candidates) {
        if let Ok(inst) = inspect_il2_dir(&dir, &runtime_tag) {
            installations.push(inst);
        }
    }
    installations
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

/// Parsea `devices.txt` de IL-2 Sturmovik para mapear índices `joy{N}` a Stick / Throttle.
pub fn parse_il2_devices_txt(content: &str) -> BTreeMap<u8, DeviceKind> {
    let mut map = BTreeMap::new();
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("//") || line.starts_with('#') {
            continue;
        }
        let cleaned = line.trim_end_matches('|').replace("%20", " ");
        if let Some((idx_raw, rest)) = cleaned.split_once(',') {
            let idx_tok = idx_raw.trim();
            let parsed_idx = idx_tok
                .strip_prefix("joy")
                .unwrap_or(idx_tok)
                .parse::<u8>()
                .ok();
            if let Some(idx) = parsed_idx {
                let product = rest.rsplit(',').next().unwrap_or(rest);
                if let Some(kind) = detect_x56_kind_from_product(product) {
                    map.insert(idx, kind);
                }
            }
        } else if let Some((lhs, rhs)) = cleaned.split_once('=') {
            let key = lhs.trim().to_ascii_lowercase();
            if let Some(idx_str) = key.strip_prefix("joy") {
                if let Ok(idx) = idx_str.parse::<u8>() {
                    if let Some(kind) = detect_x56_kind_from_product(rhs) {
                        map.insert(idx, kind);
                    }
                }
            }
        }
    }
    map
}

fn with_default_il2_device_map(mut parsed: BTreeMap<u8, DeviceKind>) -> BTreeMap<u8, DeviceKind> {
    if parsed.is_empty() {
        parsed.insert(0, DeviceKind::Stick);
        parsed.insert(1, DeviceKind::Throttle);
    } else {
        parsed.entry(0).or_insert(DeviceKind::Stick);
        parsed.entry(1).or_insert(DeviceKind::Throttle);
    }
    parsed
}

/// Inspecciona una carpeta `data/input` de IL-2 Sturmovik.
pub fn inspect_il2_dir(dir: &Path, runtime_tag: &str) -> Result<GameInstallation, GameError> {
    if !dir.is_dir() {
        return Err(GameError::ConfigDirNotFound(GameId::Il2Sturmovik));
    }

    let mut files = Vec::new();
    let mut active_file: Option<PathBuf> = None;
    let mut warnings = Vec::new();

    let current_path = dir.join("current.actions");
    if current_path.is_file() {
        active_file = Some(current_path.clone());
        files.push(GameBindingFile {
            path: current_path,
            file_name: "current.actions".to_string(),
            label: "current.actions (Active)".to_string(),
            version_label: Some("active".to_string()),
            is_active: true,
        });
    }

    if let Ok(entries) = fs::read_dir(dir) {
        let mut extras = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(file_name) = path.file_name().and_then(|n| n.to_str()).map(String::from)
            else {
                continue;
            };
            if file_name == "current.actions" || file_name.contains(".bak") {
                continue;
            }
            if !file_name.to_ascii_lowercase().ends_with(".actions") {
                continue;
            }
            let stem = file_name
                .strip_suffix(".actions")
                .unwrap_or(&file_name)
                .to_string();
            extras.push(GameBindingFile {
                path,
                file_name,
                label: stem,
                version_label: Some("preset".to_string()),
                is_active: false,
            });
        }
        extras.sort_by(|a, b| a.file_name.cmp(&b.file_name));
        if active_file.is_none() {
            if let Some(first) = extras.first_mut() {
                first.is_active = true;
                active_file = Some(first.path.clone());
            }
        }
        files.extend(extras);
    }

    let devices_path = dir.join("devices.txt");
    if devices_path.is_file() {
        if let Ok(content) = fs::read_to_string(&devices_path) {
            let dev_map = parse_il2_devices_txt(&content);
            if dev_map.is_empty() {
                warnings.push(
                    "devices.txt found but no X56 Stick/Throttle detected; using joy0=Stick, joy1=Throttle fallback"
                        .to_string(),
                );
            }
        }
    }

    Ok(GameInstallation {
        game: GameId::Il2Sturmovik,
        config_dir: dir.to_path_buf(),
        runtime_tag: runtime_tag.to_string(),
        active_file,
        files,
        sub_targets: Vec::new(),
        warnings,
    })
}

// ---------------------------------------------------------------------------
// Traducción bidireccional de teclas y botones X56 (IL-2 Great Battles)
// ---------------------------------------------------------------------------

/// Convierte un nombre de tecla de `x56linux` al token de IL-2 Sturmovik (`key_*`).
pub fn x56_key_to_il2_key(name: &str) -> Option<&'static str> {
    let up = name.trim().to_ascii_uppercase();
    let n = up.strip_prefix("KEY_").unwrap_or(&up);
    let il2 = match n {
        "ESC" | "ESCAPE" => "key_escape",
        "1" => "key_1",
        "2" => "key_2",
        "3" => "key_3",
        "4" => "key_4",
        "5" => "key_5",
        "6" => "key_6",
        "7" => "key_7",
        "8" => "key_8",
        "9" => "key_9",
        "0" => "key_0",
        "-" | "MINUS" => "key_minus",
        "=" | "EQUAL" | "EQUALS" => "key_equals",
        "BACKSPACE" | "BACK" => "key_back",
        "TAB" => "key_tab",
        "Q" => "key_q",
        "W" => "key_w",
        "E" => "key_e",
        "R" => "key_r",
        "T" => "key_t",
        "Y" => "key_y",
        "U" => "key_u",
        "I" => "key_i",
        "O" => "key_o",
        "P" => "key_p",
        "[" | "LEFTBRACE" | "LEFTBRACKET" | "LBRACKET" => "key_lbracket",
        "]" | "RIGHTBRACE" | "RIGHTBRACKET" | "RBRACKET" => "key_rbracket",
        "ENTER" | "RETURN" => "key_return",
        "CTRL" | "CONTROL" | "LCTRL" | "LEFTCTRL" | "LEFTCONTROL" | "LCONTROL" => "key_lcontrol",
        "A" => "key_a",
        "S" => "key_s",
        "D" => "key_d",
        "F" => "key_f",
        "G" => "key_g",
        "H" => "key_h",
        "J" => "key_j",
        "K" => "key_k",
        "L" => "key_l",
        ";" | "SEMICOLON" => "key_semicolon",
        "'" | "APOSTROPHE" => "key_apostrophe",
        "`" | "GRAVE" => "key_grave",
        "SHIFT" | "LSHIFT" | "LEFTSHIFT" => "key_lshift",
        "\\" | "BACKSLASH" => "key_backslash",
        "Z" => "key_z",
        "X" => "key_x",
        "C" => "key_c",
        "V" => "key_v",
        "B" => "key_b",
        "N" => "key_n",
        "M" => "key_m",
        "," | "COMMA" => "key_comma",
        "." | "DOT" | "PERIOD" => "key_period",
        "/" | "SLASH" => "key_slash",
        "RSHIFT" | "RIGHTSHIFT" => "key_rshift",
        "KPASTERISK" | "NUMMULTIPLY" | "MULTIPLY" => "key_multiply",
        "ALT" | "LALT" | "LEFTALT" | "LMENU" => "key_lmenu",
        "SPACE" | "SPACEBAR" => "key_space",
        "CAPSLOCK" | "CAPITAL" => "key_capital",
        "F1" => "key_f1",
        "F2" => "key_f2",
        "F3" => "key_f3",
        "F4" => "key_f4",
        "F5" => "key_f5",
        "F6" => "key_f6",
        "F7" => "key_f7",
        "F8" => "key_f8",
        "F9" => "key_f9",
        "F10" => "key_f10",
        "F11" => "key_f11",
        "F12" => "key_f12",
        "NUMLOCK" => "key_numlock",
        "SCROLLLOCK" | "SCROLL" => "key_scroll",
        "KP7" | "NUM7" | "NUMPAD7" => "key_numpad7",
        "KP8" | "NUM8" | "NUMPAD8" => "key_numpad8",
        "KP9" | "NUM9" | "NUMPAD9" => "key_numpad9",
        "KPMINUS" | "NUMMINUS" | "NUMSUBTRACT" | "SUBTRACT" => "key_subtract",
        "KP4" | "NUM4" | "NUMPAD4" => "key_numpad4",
        "KP5" | "NUM5" | "NUMPAD5" => "key_numpad5",
        "KP6" | "NUM6" | "NUMPAD6" => "key_numpad6",
        "KPPLUS" | "NUMPLUS" | "NUMADD" | "ADD" => "key_add",
        "KP1" | "NUM1" | "NUMPAD1" => "key_numpad1",
        "KP2" | "NUM2" | "NUMPAD2" => "key_numpad2",
        "KP3" | "NUM3" | "NUMPAD3" => "key_numpad3",
        "KP0" | "NUM0" | "NUMPAD0" => "key_numpad0",
        "KPDOT" | "NUMDOT" | "NUMDECIMAL" | "DECIMAL" => "key_decimal",
        "KPENTER" | "NUMENTER" | "NUMPADENTER" => "key_numpadenter",
        "RCTRL" | "RIGHTCTRL" | "RIGHTCONTROL" | "RCONTROL" => "key_rcontrol",
        "KPSLASH" | "NUMDIVIDE" | "DIVIDE" => "key_divide",
        "SYSRQ" | "PRINTSCREEN" | "PRTSC" => "key_sysrq",
        "RALT" | "RIGHTALT" | "ALTGR" | "RMENU" => "key_rmenu",
        "HOME" => "key_home",
        "UP" | "ARROWUP" => "key_up",
        "PAGEUP" | "PGUP" | "PRIOR" => "key_prior",
        "LEFT" | "ARROWLEFT" => "key_left",
        "RIGHT" | "ARROWRIGHT" => "key_right",
        "END" => "key_end",
        "DOWN" | "ARROWDOWN" => "key_down",
        "PAGEDOWN" | "PGDN" | "NEXT" => "key_next",
        "INSERT" | "INS" => "key_insert",
        "DELETE" | "DEL" => "key_delete",
        "PAUSE" | "BREAK" => "key_pause",
        "META" | "SUPER" | "WIN" | "LWIN" | "LMETA" | "LEFTMETA" | "CMD" => "key_lwin",
        "RMETA" | "RIGHTMETA" | "RWIN" => "key_rwin",
        _ => return None,
    };
    Some(il2)
}

/// Convierte un token de tecla de IL-2 Sturmovik (`key_*`) al nombre canónico en `x56linux`.
pub fn il2_key_to_x56_key(il2_key: &str) -> Option<&'static str> {
    let low = il2_key.trim().to_ascii_lowercase();
    let x56 = match low.as_str() {
        "key_escape" | "key_esc" => "Esc",
        "key_1" => "1",
        "key_2" => "2",
        "key_3" => "3",
        "key_4" => "4",
        "key_5" => "5",
        "key_6" => "6",
        "key_7" => "7",
        "key_8" => "8",
        "key_9" => "9",
        "key_0" => "0",
        "key_minus" => "-",
        "key_equals" | "key_equal" => "=",
        "key_back" | "key_backspace" => "Backspace",
        "key_tab" => "Tab",
        "key_q" => "Q",
        "key_w" => "W",
        "key_e" => "E",
        "key_r" => "R",
        "key_t" => "T",
        "key_y" => "Y",
        "key_u" => "U",
        "key_i" => "I",
        "key_o" => "O",
        "key_p" => "P",
        "key_lbracket" => "[",
        "key_rbracket" => "]",
        "key_return" | "key_enter" => "Enter",
        "key_lcontrol" | "key_lctrl" => "LCtrl",
        "key_a" => "A",
        "key_s" => "S",
        "key_d" => "D",
        "key_f" => "F",
        "key_g" => "G",
        "key_h" => "H",
        "key_j" => "J",
        "key_k" => "K",
        "key_l" => "L",
        "key_semicolon" => ";",
        "key_apostrophe" => "'",
        "key_grave" => "`",
        "key_lshift" => "LShift",
        "key_backslash" => "\\",
        "key_z" => "Z",
        "key_x" => "X",
        "key_c" => "C",
        "key_v" => "V",
        "key_b" => "B",
        "key_n" => "N",
        "key_m" => "M",
        "key_comma" => ",",
        "key_period" => ".",
        "key_slash" => "/",
        "key_rshift" => "RShift",
        "key_multiply" => "KPAsterisk",
        "key_lmenu" | "key_lalt" => "LAlt",
        "key_space" => "Space",
        "key_capital" | "key_capslock" => "CapsLock",
        "key_f1" => "F1",
        "key_f2" => "F2",
        "key_f3" => "F3",
        "key_f4" => "F4",
        "key_f5" => "F5",
        "key_f6" => "F6",
        "key_f7" => "F7",
        "key_f8" => "F8",
        "key_f9" => "F9",
        "key_f10" => "F10",
        "key_f11" => "F11",
        "key_f12" => "F12",
        "key_numlock" => "NumLock",
        "key_scroll" | "key_scrolllock" => "ScrollLock",
        "key_numpad7" => "KP7",
        "key_numpad8" => "KP8",
        "key_numpad9" => "KP9",
        "key_subtract" => "KPMinus",
        "key_numpad4" => "KP4",
        "key_numpad5" => "KP5",
        "key_numpad6" => "KP6",
        "key_add" => "KPPlus",
        "key_numpad1" => "KP1",
        "key_numpad2" => "KP2",
        "key_numpad3" => "KP3",
        "key_numpad0" => "KP0",
        "key_decimal" => "KPDot",
        "key_numpadenter" => "KPEnter",
        "key_rcontrol" | "key_rctrl" => "RCtrl",
        "key_divide" => "KPSlash",
        "key_sysrq" | "key_print" | "key_snapshot" => "SysRq",
        "key_rmenu" | "key_ralt" => "RAlt",
        "key_home" => "Home",
        "key_up" => "Up",
        "key_prior" | "key_pageup" | "key_pgup" => "PageUp",
        "key_left" => "Left",
        "key_right" => "Right",
        "key_end" => "End",
        "key_down" => "Down",
        "key_next" | "key_pagedown" | "key_pgdn" => "PageDown",
        "key_insert" | "key_ins" => "Insert",
        "key_delete" | "key_del" => "Delete",
        "key_pause" => "Pause",
        "key_lwin" => "Meta",
        "key_rwin" => "RMeta",
        _ => return None,
    };
    Some(x56)
}

fn canonicalize_il2_key(token: &str) -> Option<&'static str> {
    let x56 = il2_key_to_x56_key(token)?;
    x56_key_to_il2_key(x56)
}

fn is_il2_modifier(il2_key: &str) -> bool {
    matches!(
        il2_key,
        "key_lcontrol"
            | "key_rcontrol"
            | "key_lmenu"
            | "key_rmenu"
            | "key_lshift"
            | "key_rshift"
            | "key_lwin"
            | "key_rwin"
    )
}

fn il2_modifier_rank(il2_key: &str) -> (u8, &str) {
    let rank = match il2_key {
        "key_lcontrol" => 0,
        "key_rcontrol" => 1,
        "key_lmenu" => 2,
        "key_rmenu" => 3,
        "key_lshift" => 4,
        "key_rshift" => 5,
        "key_lwin" => 6,
        "key_rwin" => 7,
        _ => 8,
    };
    (rank, il2_key)
}

/// Acorde de teclado normalizado en formato de IL-2 Sturmovik (`key_lcontrol+key_g`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Il2KeyChord {
    pub key: String,
    pub modifiers: Vec<String>,
}

impl Il2KeyChord {
    pub fn normalized(key: impl Into<String>, mut modifiers: Vec<String>) -> Self {
        modifiers.sort_by(|a, b| il2_modifier_rank(a).cmp(&il2_modifier_rank(b)));
        modifiers.dedup();
        Self {
            key: key.into(),
            modifiers,
        }
    }

    pub fn from_x56_keys(keys: &[String]) -> Result<Self, GameError> {
        if keys.is_empty() {
            return Err(GameError::InvalidInput(
                "cannot convert empty key chord for IL-2 Sturmovik".into(),
            ));
        }

        let mut translated = Vec::with_capacity(keys.len());
        for k in keys {
            let il2 = x56_key_to_il2_key(k).ok_or_else(|| {
                GameError::InvalidInput(format!("unsupported IL-2 Sturmovik key '{k}'"))
            })?;
            translated.push(il2.to_string());
        }

        let mut modifiers = Vec::new();
        let mut primary: Option<String> = None;
        for (idx, tok) in translated.iter().enumerate() {
            let is_last = idx + 1 == translated.len();
            if is_il2_modifier(tok) && (!is_last || primary.is_some()) {
                modifiers.push(tok.clone());
            } else if let Some(prev) = primary.replace(tok.clone()) {
                modifiers.push(prev);
            }
        }

        let key = primary.ok_or_else(|| {
            GameError::InvalidInput("cannot convert empty key chord for IL-2 Sturmovik".into())
        })?;
        Ok(Self::normalized(key, modifiers))
    }

    /// Parsea un acorde de teclado de IL-2 (ej. `"key_lcontrol+key_g"` o `"key_lctrl+key_g"`).
    pub fn parse(expr: &str) -> Option<Self> {
        let trimmed = expr.trim();
        if trimmed.is_empty() {
            return None;
        }

        let mut tokens = Vec::new();
        for part in trimmed.split('+') {
            let canon = canonicalize_il2_key(part)?;
            tokens.push(canon.to_string());
        }

        if tokens.is_empty() {
            return None;
        }

        let mut modifiers = Vec::new();
        let mut primary: Option<String> = None;
        for (idx, tok) in tokens.iter().enumerate() {
            let is_last = idx + 1 == tokens.len();
            if is_il2_modifier(tok) && (!is_last || primary.is_some()) {
                modifiers.push(tok.clone());
            } else if let Some(prev) = primary.replace(tok.clone()) {
                modifiers.push(prev);
            }
        }

        let key = primary?;
        Some(Self::normalized(key, modifiers))
    }

    /// Serializa este acorde al formato de IL-2 (`key_lcontrol+key_g`).
    pub fn to_il2_expr(&self) -> String {
        if self.modifiers.is_empty() {
            self.key.clone()
        } else {
            format!("{}+{}", self.modifiers.join("+"), self.key)
        }
    }

    pub fn to_x56_keys(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.modifiers.len() + 1);
        for m in &self.modifiers {
            out.push(
                il2_key_to_x56_key(m)
                    .map(String::from)
                    .unwrap_or_else(|| m.clone()),
            );
        }
        out.push(
            il2_key_to_x56_key(&self.key)
                .map(String::from)
                .unwrap_or_else(|| self.key.clone()),
        );
        out
    }

    pub fn display_string(&self) -> String {
        self.to_x56_keys().join(" + ")
    }
}

/// Resuelve `joy{N}_b{M}` o `joy{N}_pov0_{0,90,180,270}` al `button_id` de `x56-core`.
pub fn il2_joy_input_to_button_id(
    input: &str,
    device_map: &BTreeMap<u8, DeviceKind>,
) -> Option<String> {
    let trimmed = input.trim().to_ascii_lowercase();
    let rest = trimmed.strip_prefix("joy")?;
    let us_idx = rest.find('_')?;
    let dev_idx: u8 = rest[..us_idx].parse().ok()?;
    let suffix = &rest[us_idx + 1..];

    let kind = device_map.get(&dev_idx).copied().or(match dev_idx {
        0 => Some(DeviceKind::Stick),
        1 => Some(DeviceKind::Throttle),
        _ => None,
    })?;

    let target_index: u8 = if let Some(btn_str) = suffix.strip_prefix('b') {
        btn_str.parse().ok()?
    } else {
        let deg_str = suffix.strip_prefix("pov0_")?;
        match deg_str {
            "0" => 100,
            "90" => 101,
            "180" => 102,
            "270" => 103,
            _ => return None,
        }
    };

    catalog_for_device(kind)
        .into_iter()
        .find(|d| d.index == target_index)
        .map(|d| d.id)
}

// ---------------------------------------------------------------------------
// Parser sin pérdidas y parcheador quirúrgico para `current.actions`
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Il2ActionEntry {
    pub action: String,
    pub alternatives: Vec<String>,
    pub has_ampersand: bool,
    pub flags: String,
    pub comment: Option<String>,
    pub line_index: usize,
}

/// Documento `current.actions` / `*.actions` de IL-2 Sturmovik con mutaciones quirúrgicas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Il2ActionsDocument {
    pub raw_text: String,
    pub device_map: BTreeMap<u8, DeviceKind>,
    pub actions: BTreeMap<String, Il2ActionEntry>,
}

fn split_line_ending(line_with_nl: &str) -> (&str, &str) {
    if let Some(stripped) = line_with_nl.strip_suffix("\r\n") {
        (stripped, "\r\n")
    } else if let Some(stripped) = line_with_nl.strip_suffix('\n') {
        (stripped, "\n")
    } else {
        (line_with_nl, "")
    }
}

fn parse_il2_line(line: &str, line_index: usize) -> Option<Il2ActionEntry> {
    let (code_raw, comment) = match line.find("//") {
        Some(idx) => (&line[..idx], Some(line[idx..].to_string())),
        None => (line, None),
    };
    let trimmed = code_raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }

    let mut parts = trimmed.splitn(3, ',');
    let action_raw = parts.next()?.trim();
    let input_raw = parts.next()?;
    let flags = parts
        .next()
        .map(|f| f.trim().to_string())
        .unwrap_or_default();

    let (has_ampersand, action_name) = if let Some(rest) = action_raw.strip_prefix('&') {
        (true, rest.trim().to_string())
    } else {
        (false, action_raw.to_string())
    };

    if action_name.is_empty() {
        return None;
    }

    let alternatives: Vec<String> = input_raw
        .split('/')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();

    Some(Il2ActionEntry {
        action: action_name,
        alternatives,
        has_ampersand,
        flags,
        comment,
        line_index,
    })
}

fn format_il2_line(entry: &Il2ActionEntry) -> String {
    let prefix = if entry.has_ampersand { "&" } else { "" };
    let input_expr = entry.alternatives.join("/");
    let mut out = if entry.flags.is_empty() {
        format!("{prefix}{}, {input_expr}, 0|", entry.action)
    } else {
        format!("{prefix}{}, {input_expr}, {}", entry.action, entry.flags)
    };
    if let Some(ref cmt) = entry.comment {
        out.push(' ');
        out.push_str(cmt);
    }
    out
}

fn parse_il2_actions_map(text: &str) -> Result<BTreeMap<String, Il2ActionEntry>, GameError> {
    if text.trim().is_empty() {
        return Err(GameError::InvalidInput(
            "empty IL-2 Sturmovik .actions file".into(),
        ));
    }

    let mut actions = BTreeMap::new();
    for (idx, line) in text.lines().enumerate() {
        if let Some(entry) = parse_il2_line(line, idx) {
            actions.insert(entry.action.clone(), entry);
        }
    }
    Ok(actions)
}

impl Il2ActionsDocument {
    pub fn parse(text: &str) -> Result<Self, GameError> {
        Self::parse_with_devices(text, None)
    }

    pub fn parse_with_devices(text: &str, devices_txt: Option<&str>) -> Result<Self, GameError> {
        let actions = parse_il2_actions_map(text)?;
        let parsed_devs = devices_txt.map(parse_il2_devices_txt).unwrap_or_default();
        Ok(Self {
            raw_text: text.to_string(),
            device_map: with_default_il2_device_map(parsed_devs),
            actions,
        })
    }

    pub fn load_from_file(path: impl AsRef<Path>) -> Result<Self, GameError> {
        let path_ref = path.as_ref();
        let text = fs::read_to_string(path_ref).map_err(|source| GameError::Io {
            path: path_ref.to_path_buf(),
            source,
        })?;
        let devices_txt = path_ref
            .parent()
            .map(|p| p.join("devices.txt"))
            .filter(|p| p.is_file())
            .and_then(|p| fs::read_to_string(p).ok());
        Self::parse_with_devices(&text, devices_txt.as_deref())
    }

    pub fn builtin_template() -> Result<Self, GameError> {
        Self::parse(BUILTIN_IL2_TEMPLATE_ACTIONS)
    }

    pub fn to_actions_text(&self) -> &str {
        &self.raw_text
    }

    fn resync(&mut self) -> Result<(), GameError> {
        self.actions = parse_il2_actions_map(&self.raw_text)?;
        Ok(())
    }

    pub fn resolve_action_key(&self, spec: &str) -> Option<String> {
        let trimmed = spec.trim().trim_start_matches('&');
        if self.actions.contains_key(trimmed) {
            return Some(trimmed.to_string());
        }
        self.actions
            .keys()
            .find(|k| k.eq_ignore_ascii_case(trimmed))
            .cloned()
    }

    fn rewrite_line(&mut self, line_index: usize, new_line: &str) {
        let mut rebuilt = String::with_capacity(self.raw_text.len() + new_line.len());
        for (idx, chunk) in self.raw_text.split_inclusive('\n').enumerate() {
            if idx == line_index {
                let (_, nl) = split_line_ending(chunk);
                rebuilt.push_str(new_line);
                rebuilt.push_str(nl);
            } else {
                rebuilt.push_str(chunk);
            }
        }
        self.raw_text = rebuilt;
    }

    /// Parchea quirúrgicamente la alternativa de teclado para `action_name`, preservando
    /// comentarios (`// ...`), flags (`0|`), prefijo `&` y otras alternativas (`/joy0_b0`).
    pub fn set_action_keyboard_binding(
        &mut self,
        action_name: &str,
        chord: &Il2KeyChord,
    ) -> Result<(), GameError> {
        let chord_expr = chord.to_il2_expr();
        if let Some(key) = self.resolve_action_key(action_name) {
            if let Some(entry) = self.actions.get(&key).cloned() {
                let mut new_alts = Vec::with_capacity(entry.alternatives.len() + 1);
                let mut replaced = false;
                for alt in &entry.alternatives {
                    if Il2KeyChord::parse(alt).is_some() {
                        if !replaced {
                            new_alts.push(chord_expr.clone());
                            replaced = true;
                        }
                    } else {
                        new_alts.push(alt.clone());
                    }
                }
                if !replaced {
                    new_alts.insert(0, chord_expr);
                }

                let updated = Il2ActionEntry {
                    alternatives: new_alts,
                    ..entry
                };
                let new_line = format_il2_line(&updated);
                self.rewrite_line(updated.line_index, &new_line);
                return self.resync();
            }
        }

        let clean_name = action_name.trim().trim_start_matches('&');
        if !self.raw_text.is_empty() && !self.raw_text.ends_with('\n') {
            self.raw_text.push('\n');
        }
        self.raw_text.push_str(&format!(
            "{clean_name}, {chord_expr}, 0| // Added by x56linux\n"
        ));
        self.resync()
    }

    /// Elimina alternativas `joy{N}_b{M}` / `joy{N}_pov0_*` que correspondan a `target_button_id`.
    pub fn strip_conflicting_joy_binding(
        &mut self,
        action_name: &str,
        target_button_id: &str,
    ) -> Result<bool, GameError> {
        let Some(key) = self.resolve_action_key(action_name) else {
            return Ok(false);
        };
        let Some(entry) = self.actions.get(&key).cloned() else {
            return Ok(false);
        };

        let mut new_alts = Vec::with_capacity(entry.alternatives.len());
        let mut removed = false;
        for alt in &entry.alternatives {
            if il2_joy_input_to_button_id(alt, &self.device_map).as_deref()
                == Some(target_button_id)
            {
                removed = true;
            } else {
                new_alts.push(alt.clone());
            }
        }

        if !removed {
            return Ok(false);
        }

        let updated = Il2ActionEntry {
            alternatives: new_alts,
            ..entry
        };
        let new_line = format_il2_line(&updated);
        self.rewrite_line(updated.line_index, &new_line);
        self.resync()?;
        Ok(true)
    }
}

// ---------------------------------------------------------------------------
// Auditoría, Importación, Exportación e Inyección
// ---------------------------------------------------------------------------

fn build_il2_keyboard_index(doc: &Il2ActionsDocument) -> BTreeMap<Il2KeyChord, Vec<String>> {
    let mut index: BTreeMap<Il2KeyChord, Vec<String>> = BTreeMap::new();
    for (action_name, entry) in &doc.actions {
        for alt in &entry.alternatives {
            if let Some(chord) = Il2KeyChord::parse(alt) {
                let list = index.entry(chord).or_default();
                if !list.contains(action_name) {
                    list.push(action_name.clone());
                }
            }
        }
    }
    index
}

fn entry_matches_chord(entry: &Il2ActionEntry, chord: &Il2KeyChord) -> bool {
    entry
        .alternatives
        .iter()
        .any(|alt| Il2KeyChord::parse(alt).as_ref() == Some(chord))
}

fn describe_entry_keyboard(entry: &Il2ActionEntry) -> String {
    let parts: Vec<String> = entry
        .alternatives
        .iter()
        .filter_map(|alt| Il2KeyChord::parse(alt))
        .map(|c| c.display_string())
        .collect();
    if parts.is_empty() {
        "{unassigned}".to_string()
    } else {
        parts.join(" / ")
    }
}

pub fn audit_profile_against_il2(
    profile: &FullProfile,
    doc: &Il2ActionsDocument,
) -> GameAuditReport {
    let mut report = GameAuditReport {
        game: GameId::Il2Sturmovik,
        preset_name: "current.actions".to_string(),
        keyboard_layout: None,
        ..GameAuditReport::default()
    };

    let chord_index = build_il2_keyboard_index(doc);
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

                let cell_actions = cell.actions_for_game(IL2_GAME_SLUG);
                if !cell_actions.is_empty() {
                    report.explicit_actions_count += 1;
                }

                if cell.is_sequence() {
                    let mut all_ok = true;
                    for step in cell.effective_steps() {
                        match Il2KeyChord::from_x56_keys(&step.keys) {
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

                let Ok(chord) = Il2KeyChord::from_x56_keys(&cell.keys) else {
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
    for (action_name, entry) in &doc.actions {
        for alt in &entry.alternatives {
            if let Some(btn_id) = il2_joy_input_to_button_id(alt, &doc.device_map) {
                let list = joy_actions_by_btn.entry(btn_id).or_default();
                if !list.contains(action_name) {
                    list.push(action_name.clone());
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

pub fn import_il2_into_profile(
    profile: &mut FullProfile,
    doc: &Il2ActionsDocument,
    mode: ImportMode,
) -> Result<GameImportReport, GameError> {
    let mut report = GameImportReport {
        game: GameId::Il2Sturmovik,
        ..GameImportReport::default()
    };
    let chord_index = build_il2_keyboard_index(doc);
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
                    let current_actions = cell.actions_for_game(IL2_GAME_SLUG);
                    if sync_keys_from_binds && !current_actions.is_empty() {
                        if let Some(first_act) = current_actions.first() {
                            if let Some(entry) = doc
                                .resolve_action_key(first_act)
                                .and_then(|k| doc.actions.get(&k))
                            {
                                if let Some(c) = entry
                                    .alternatives
                                    .iter()
                                    .find_map(|a| Il2KeyChord::parse(a))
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
                        if let Ok(chord) = Il2KeyChord::from_x56_keys(&cell.keys) {
                            if let Some(actions) = chord_index.get(&chord) {
                                cell.set_actions_for_game(IL2_GAME_SLUG, actions.clone());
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
            for (action_name, entry) in &doc.actions {
                for alt in &entry.alternatives {
                    if let Some(btn_id) = il2_joy_input_to_button_id(alt, &doc.device_map) {
                        let list = joy_to_actions.entry(btn_id).or_default();
                        if !list.contains(action_name) {
                            list.push(action_name.clone());
                        }
                    }
                }
            }

            let target_bindings = prog.bindings_for_mut(target_mode);
            for (button_id, actions) in joy_to_actions {
                let mut found_chord: Option<Il2KeyChord> = None;
                for act in &actions {
                    if let Some(entry) = doc.actions.get(act) {
                        found_chord = entry
                            .alternatives
                            .iter()
                            .find_map(|a| Il2KeyChord::parse(a));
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
                    .cloned()
                    .unwrap_or_else(|| button_id.clone());
                let mut new_cell = CommandCell {
                    button_id: button_id.clone(),
                    name: display_name,
                    keys: chord.to_x56_keys(),
                    steps: Vec::new(),
                    ed_actions: Vec::new(),
                    game_actions: BTreeMap::new(),
                };
                new_cell.set_actions_for_game(IL2_GAME_SLUG, actions);
                target_bindings.cells.insert(button_id, new_cell);
                report.cells_imported += 1;
            }
        }
    }

    if profile.target_game.is_none() {
        profile.target_game = Some(IL2_GAME_SLUG.to_string());
    }

    let assigned_chords: BTreeSet<Il2KeyChord> = ModeSlot::ALL
        .into_iter()
        .flat_map(|m| prog.bindings_for(m).cells.values())
        .filter(|c| c.is_assigned() && !c.is_sequence())
        .filter_map(|c| Il2KeyChord::from_x56_keys(&c.keys).ok())
        .collect();

    for (action_name, entry) in &doc.actions {
        if let Some(chord) = entry
            .alternatives
            .iter()
            .find_map(|a| Il2KeyChord::parse(a))
        {
            if !assigned_chords.contains(&chord) {
                report
                    .unassigned_keyboard_actions
                    .push((action_name.clone(), chord.to_x56_keys()));
            }
        }
    }

    Ok(report)
}

pub fn export_profile_to_il2(
    profile: &FullProfile,
    template: &Il2ActionsDocument,
    opts: &GameExportOptions,
) -> Result<(Il2ActionsDocument, GameExportReport), GameError> {
    let mut doc = template.clone();
    let preset_name = opts
        .preset_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("X56DeckIl2")
        .to_string();

    let mut report = GameExportReport {
        game: GameId::Il2Sturmovik,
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

                let cell_actions = cell.actions_for_game(IL2_GAME_SLUG);
                if cell_actions.is_empty() {
                    if !cell.is_sequence() {
                        report.unlinked_cells.push((mode, button_id.clone()));
                    }
                    continue;
                }
                if cell.is_sequence() {
                    continue;
                }

                let chord = Il2KeyChord::from_x56_keys(&cell.keys)?;
                for act_spec in &cell_actions {
                    doc.set_action_keyboard_binding(act_spec, &chord)?;
                    if !report.actions_updated.contains(act_spec) {
                        report.actions_updated.push(act_spec.clone());
                    }
                }
            }
        }
    }

    if opts.strip_conflicting_interface0 && !uinput_buttons.is_empty() {
        let mut to_strip: Vec<(String, String)> = Vec::new();
        for (action_name, entry) in &doc.actions {
            for alt in &entry.alternatives {
                if let Some(btn_id) = il2_joy_input_to_button_id(alt, &doc.device_map) {
                    if uinput_buttons.contains(&btn_id) {
                        to_strip.push((action_name.clone(), btn_id));
                    }
                }
            }
        }

        for (action_name, btn_id) in to_strip {
            if doc.strip_conflicting_joy_binding(&action_name, &btn_id)? {
                report.conflicts_stripped.push((action_name, btn_id));
            }
        }
    }

    Ok((doc, report))
}

pub fn install_il2_to_dir(
    doc: &Il2ActionsDocument,
    dir: &Path,
    opts: &GameExportOptions,
    report: &mut GameExportReport,
) -> Result<PathBuf, GameError> {
    fs::create_dir_all(dir).map_err(|source| GameError::Io {
        path: dir.to_path_buf(),
        source,
    })?;

    let stem = sanitize_file_stem(&report.preset_name, "X56DeckIl2");
    let preset_path = dir.join(format!("{stem}.actions"));
    if opts.create_backup {
        report.backup_path = backup_file_if_exists(&preset_path)?;
    }

    fs::write(&preset_path, doc.to_actions_text()).map_err(|source| GameError::Io {
        path: preset_path.clone(),
        source,
    })?;
    report.output_path = Some(preset_path.clone());

    if opts.activate_preset {
        let current_path = dir.join("current.actions");
        if current_path == preset_path {
            report.preset_backup = report.backup_path.clone();
            report.preset_activated = true;
        } else {
            if opts.create_backup {
                report.preset_backup = backup_file_if_exists(&current_path)?;
            }
            fs::write(&current_path, doc.to_actions_text()).map_err(|source| GameError::Io {
                path: current_path,
                source,
            })?;
            report.preset_activated = true;
        }
    }

    Ok(preset_path)
}

// ---------------------------------------------------------------------------
// Adaptador GameAdapter para IL-2 Sturmovik
// ---------------------------------------------------------------------------

/// Adaptador unificado [`GameAdapter`] para IL-2 Sturmovik (`current.actions`).
pub struct Il2Adapter;

impl Il2Adapter {
    pub fn descriptor_static() -> GameDescriptor {
        GameDescriptor {
            id: GameId::Il2Sturmovik,
            slug: GameId::Il2Sturmovik.slug(),
            short_code: GameId::Il2Sturmovik.short_code(),
            name: GameId::Il2Sturmovik.display_name(),
            native_format: "current.actions / devices.txt",
            platform_hint: "Steam / Proton",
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
                file_extensions: &["actions", "txt"],
            },
        }
    }

    fn resolve_il2_doc(file_path: Option<&Path>) -> Result<Il2ActionsDocument, GameError> {
        if let Some(path) = file_path {
            return Il2ActionsDocument::load_from_file(path);
        }
        for inst in detect_il2_installations() {
            if let Some(active) = inst.active_file {
                return Il2ActionsDocument::load_from_file(active);
            }
        }
        Il2ActionsDocument::builtin_template()
    }
}

impl GameAdapter for Il2Adapter {
    fn descriptor(&self) -> GameDescriptor {
        Self::descriptor_static()
    }

    fn detect(&self) -> Vec<GameInstallation> {
        detect_il2_installations()
    }

    fn audit(
        &self,
        profile: &FullProfile,
        file_path: Option<&Path>,
    ) -> Result<GameAuditReport, GameError> {
        let doc = Self::resolve_il2_doc(file_path)?;
        Ok(audit_profile_against_il2(profile, &doc))
    }

    fn import(
        &self,
        profile: &mut FullProfile,
        file_path: Option<&Path>,
        opts: &GameImportOptions,
    ) -> Result<GameImportReport, GameError> {
        let doc = Self::resolve_il2_doc(file_path)?;
        import_il2_into_profile(profile, &doc, opts.mode)
    }

    fn export_to_file(
        &self,
        profile: &FullProfile,
        template_path: Option<&Path>,
        output_path: &Path,
        opts: &GameExportOptions,
    ) -> Result<GameExportReport, GameError> {
        let template = Self::resolve_il2_doc(template_path)?;
        let (doc, mut report) = export_profile_to_il2(profile, &template, opts)?;
        fs::write(output_path, doc.to_actions_text()).map_err(|source| GameError::Io {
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
            detect_il2_installations()
                .into_iter()
                .next()
                .map(|i| i.config_dir)
                .ok_or(GameError::ConfigDirNotFound(GameId::Il2Sturmovik))?
        };
        let resolved_template = if let Some(tp) = template_path {
            Il2ActionsDocument::load_from_file(tp)?
        } else {
            let current = dir.join("current.actions");
            if current.is_file() {
                Il2ActionsDocument::load_from_file(&current)?
            } else {
                Il2ActionsDocument::builtin_template()?
            }
        };
        let (doc, mut report) = export_profile_to_il2(profile, &resolved_template, opts)?;
        let _written = install_il2_to_dir(&doc, &dir, opts, &mut report)?;
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buttons::{is_valid_key_name, ProgrammingProfile};
    use crate::games::common::unix_timestamp_secs;

    #[test]
    fn key_translation_and_chord_parsing_cover_aliases_and_alternatives() {
        let pairs = [
            ("LCtrl", "key_lcontrol"),
            ("RCtrl", "key_rcontrol"),
            ("LShift", "key_lshift"),
            ("RShift", "key_rshift"),
            ("LAlt", "key_lmenu"),
            ("RAlt", "key_rmenu"),
            ("Space", "key_space"),
            ("Enter", "key_return"),
            ("Backspace", "key_back"),
            ("Esc", "key_escape"),
            ("PageUp", "key_prior"),
            ("PageDown", "key_next"),
            ("KP0", "key_numpad0"),
            ("KP9", "key_numpad9"),
            ("F1", "key_f1"),
            ("F12", "key_f12"),
            ("=", "key_equals"),
            ("-", "key_minus"),
        ];
        for (x56, il2) in pairs {
            assert_eq!(x56_key_to_il2_key(x56), Some(il2));
            let back = il2_key_to_x56_key(il2).expect("maps back to x56");
            assert!(
                is_valid_key_name(back),
                "key '{back}' must be valid for uinput"
            );
        }

        // Parse aliases
        assert_eq!(il2_key_to_x56_key("key_lctrl"), Some("LCtrl"));
        assert_eq!(il2_key_to_x56_key("key_lalt"), Some("LAlt"));
        assert_eq!(il2_key_to_x56_key("key_backspace"), Some("Backspace"));
        assert_eq!(il2_key_to_x56_key("key_enter"), Some("Enter"));

        let c1 = Il2KeyChord::parse("key_lcontrol+key_g").expect("parses key_lcontrol+key_g");
        let c2 = Il2KeyChord::parse("key_lctrl+key_g").expect("parses key_lctrl+key_g");
        assert_eq!(c1, c2);
        assert_eq!(c1.to_il2_expr(), "key_lcontrol+key_g");
        assert_eq!(c1.to_x56_keys(), vec!["LCtrl", "G"]);

        let multi = Il2KeyChord::parse("key_lshift+key_lctrl+key_f").expect("multi modifier");
        assert_eq!(multi.modifiers, vec!["key_lcontrol", "key_lshift"]);
        assert_eq!(multi.key, "key_f");

        let snippet = "bomb_drop, key_space/joy0_b0, 0| // Drop bombs\n";
        let doc = Il2ActionsDocument::parse(snippet).expect("parses alternative expr");
        let entry = doc.actions.get("bomb_drop").expect("bomb_drop present");
        assert_eq!(entry.alternatives, vec!["key_space", "joy0_b0"]);
        assert_eq!(
            Il2KeyChord::parse(&entry.alternatives[0]),
            Il2KeyChord::parse("key_space")
        );
        assert_eq!(
            il2_joy_input_to_button_id(&entry.alternatives[1], &doc.device_map).as_deref(),
            Some("stick_trigger")
        );
    }

    #[test]
    fn devices_txt_maps_stick_and_throttle_dynamically() {
        let devices = "\
0,%22{11111111-0000-0000-0000-000000000000}%22,Saitek%20Pro%20Flight%20X-56%20Rhino%20Throttle|
1,%22{22222222-0000-0000-0000-000000000000}%22,Saitek%20Pro%20Flight%20X-56%20Rhino%20Stick|
";
        let doc = Il2ActionsDocument::parse_with_devices(
            "fire_guns, joy1_b0, 0| // Fire guns\nboost, joy0_b0, 0| // Boost\n",
            Some(devices),
        )
        .expect("parses with swapped devices.txt");

        assert_eq!(doc.device_map.get(&0), Some(&DeviceKind::Throttle));
        assert_eq!(doc.device_map.get(&1), Some(&DeviceKind::Stick));
        assert_eq!(
            il2_joy_input_to_button_id("joy1_b0", &doc.device_map).as_deref(),
            Some("stick_trigger")
        );
        assert_eq!(
            il2_joy_input_to_button_id("joy0_b0", &doc.device_map).as_deref(),
            Some("thr_btn_e")
        );
        assert_eq!(
            il2_joy_input_to_button_id("joy1_pov0_90", &doc.device_map).as_deref(),
            Some("stick_pov_right")
        );
    }

    #[test]
    fn audit_detects_and_strips_interface0_conflicts_and_preserves_comments() {
        let mut prof = FullProfile::new("IL-2 Pilot");
        let prog = prof
            .programming
            .get_or_insert_with(ProgrammingProfile::default);

        // Intentional conflict on stick_trigger (joy0_b0 -> fire_guns) & stick_pov_up (joy0_pov0_0)
        prog.set_cell(
            ModeSlot::M1,
            CommandCell {
                button_id: "stick_trigger".into(),
                name: "Trigger Key".into(),
                keys: vec!["Space".into()],
                steps: Vec::new(),
                ed_actions: Vec::new(),
                game_actions: BTreeMap::new(),
            },
        );
        prog.set_cell(
            ModeSlot::M1,
            CommandCell {
                button_id: "stick_pov_up".into(),
                name: "POV Up".into(),
                keys: vec!["F1".into()],
                steps: Vec::new(),
                ed_actions: Vec::new(),
                game_actions: BTreeMap::new(),
            },
        );

        let mut gear = CommandCell {
            button_id: "thr_sw_3".into(),
            name: "Landing Gear".into(),
            keys: vec!["LCtrl".into(), "G".into()],
            steps: Vec::new(),
            ed_actions: Vec::new(),
            game_actions: BTreeMap::new(),
        };
        gear.set_actions_for_game(IL2_GAME_SLUG, vec!["gear_down".into()]);
        prog.set_cell(ModeSlot::M1, gear);

        let template = Il2ActionsDocument::builtin_template().expect("builtin IL-2 template");
        let pre_audit = audit_profile_against_il2(&prof, &template);
        assert!(pre_audit
            .interface0_conflicts
            .iter()
            .any(|c| c.button_id == "stick_trigger"));
        assert!(pre_audit
            .interface0_conflicts
            .iter()
            .any(|c| c.button_id == "stick_pov_up"));
        assert!(pre_audit
            .mismatched_actions
            .iter()
            .any(|m| m.action == "gear_down"));

        let opts = GameExportOptions {
            preset_name: Some("MyIl2Preset".into()),
            strip_conflicting_interface0: true,
            ..GameExportOptions::default()
        };
        let (exported, exp_report) = export_profile_to_il2(&prof, &template, &opts).unwrap();
        assert!(exp_report
            .actions_updated
            .contains(&"gear_down".to_string()));
        assert_eq!(exp_report.conflicts_stripped.len(), 2);

        let text = exported.to_actions_text();
        assert!(text.contains("&gear_down, key_lcontrol+key_g, 0| // Landing gear"));
        assert!(text.contains("// Fire cannons"));
        assert!(text.contains("fire_cannons, joy0_b1, 0| // Fire cannons"));

        let reparsed = Il2ActionsDocument::parse(text).unwrap();
        let post_audit = audit_profile_against_il2(&prof, &reparsed);
        assert!(post_audit.interface0_conflicts.is_empty());
        assert!(post_audit.mismatched_actions.is_empty());
    }

    #[test]
    fn link_edit_export_reaudit_and_inject_with_backup() {
        let mut prof = FullProfile::new("IL-2 Link Test");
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
                button_id: "thr_sw_5".into(),
                name: "Airbrakes".into(),
                keys: vec!["B".into()],
                steps: Vec::new(),
                ed_actions: Vec::new(),
                game_actions: BTreeMap::new(),
            },
        );

        let adapter = Il2Adapter;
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
            .expect("IL-2 link import succeeds");
        assert_eq!(import_rep.cells_linked, 2);
        assert_eq!(prof.target_game.as_deref(), Some(IL2_GAME_SLUG));

        // Edit key on linked cell -> export -> reaudit
        if let Some(cell) = prof
            .programming
            .as_mut()
            .and_then(|p| p.bindings_for_mut(ModeSlot::M1).cells.get_mut("thr_sw_5"))
        {
            cell.keys = vec!["LAlt".into(), "B".into()];
        }

        let unique = format!(
            "x56linux_il2_test_{}_{}",
            std::process::id(),
            unix_timestamp_secs()
        );
        let input_dir = std::env::temp_dir().join(unique);
        fs::create_dir_all(&input_dir).unwrap();
        fs::write(
            input_dir.join("current.actions"),
            BUILTIN_IL2_TEMPLATE_ACTIONS,
        )
        .unwrap();
        fs::write(
            input_dir.join("X56Il2Custom.actions"),
            BUILTIN_IL2_TEMPLATE_ACTIONS,
        )
        .unwrap();

        let opts = GameExportOptions {
            preset_name: Some("X56Il2Custom".into()),
            activate_preset: true,
            create_backup: true,
            ..GameExportOptions::default()
        };
        let exp_rep = adapter
            .inject(&prof, None, Some(&input_dir), &opts)
            .expect("inject succeeds");

        assert!(exp_rep.output_path.as_ref().is_some_and(|p| p.is_file()));
        assert!(exp_rep.backup_path.as_ref().is_some_and(|p| p.is_file()));
        assert!(exp_rep.preset_activated);
        assert!(exp_rep.preset_backup.as_ref().is_some_and(|p| p.is_file()));

        let active_path = input_dir.join("current.actions");
        let reaudit = adapter
            .audit(&prof, Some(&active_path))
            .expect("reaudit ok");
        assert!(reaudit.is_clean());

        let inst = inspect_il2_dir(&input_dir, "Test").unwrap();
        assert!(inst.files.len() >= 2);
        assert!(inst
            .active_file
            .as_ref()
            .is_some_and(|p| p.ends_with("current.actions")));

        let _ = fs::remove_dir_all(&input_dir);
    }
}
