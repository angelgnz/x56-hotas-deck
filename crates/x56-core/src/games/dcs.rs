//! Adaptador de DCS World (`.diff.lua` por módulo) para `x56linux`.
//!
//! Soporta autodetección en Steam Proton (`AppID 223750`) y Wine / Lutris (`DCS` y `DCS.openbeta`),
//! descubrimiento de módulos (`FA-18C_hornet`, `F-16C_50`, etc.), parser y parcheador Lua sin
//! pérdidas para `keyDiffs` (preservando `axisDiffs`, comentarios y entradas intactas), auditoría
//! de conflictos con Interfaz 0 (`JOY_BTN*`), importación/vinculación hacia TOML y exportación /
//! inyección con copia de seguridad `.bak`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use x56_hid::DeviceKind;

use crate::buttons::{catalog_for_device, CommandCell, ModeSlot};
use crate::profile::FullProfile;

use super::common::{
    backup_file_if_exists, dedup_canonical_dirs, sanitize_file_stem, steam_compatdata_pfx_dirs,
};
use super::elite::ImportMode;
use super::{
    ActionMismatch, CellActionLink, GameAdapter, GameAuditReport, GameBindingFile,
    GameCapabilities, GameDescriptor, GameError, GameExportOptions, GameExportReport, GameId,
    GameImportOptions, GameImportReport, GameInstallation, Interface0Conflict, MissingKeyIssue,
    NativeHoldInfo,
};

/// Plantilla `.diff.lua` integrada de DCS World (`examples/X56DeckDcs.diff.lua`).
pub const BUILTIN_DCS_TEMPLATE_LUA: &str = include_str!("../../../../examples/X56DeckDcs.diff.lua");

const DCS_GAME_SLUG: &str = "dcs";
const DCS_STEAM_APP_ID: &str = "223750";

// ---------------------------------------------------------------------------
// Autodetección Steam Proton / Wine / Lutris
// ---------------------------------------------------------------------------

/// Detecta carpetas `Config/Input` de DCS World (`DCS` y `DCS.openbeta`) en Linux.
pub fn detect_dcs_installations() -> Vec<GameInstallation> {
    let mut candidate_dirs: Vec<(PathBuf, String)> = Vec::new();

    if let Ok(env_dir) = std::env::var("X56_DCS_INPUT_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            candidate_dirs.push((PathBuf::from(trimmed), "Custom".to_string()));
        }
    }

    for pfx in steam_compatdata_pfx_dirs(DCS_STEAM_APP_ID) {
        let saved_games = pfx.join("drive_c/users/steamuser/Saved Games");
        candidate_dirs.push((
            saved_games.join("DCS/Config/Input"),
            "Steam / Proton".to_string(),
        ));
        candidate_dirs.push((
            saved_games.join("DCS.openbeta/Config/Input"),
            "Steam / Proton (OpenBeta)".to_string(),
        ));
    }

    if let Ok(home) = std::env::var("HOME") {
        let home_path = PathBuf::from(home);
        let linux_user = std::env::var("USER").unwrap_or_else(|_| "steamuser".to_string());
        let mut win_users = vec![linux_user];
        if !win_users.iter().any(|u| u == "steamuser") {
            win_users.push("steamuser".to_string());
        }

        let wine_prefixes = [
            home_path.join("Games/dcs-world"),
            home_path.join("Games/DCS-World"),
            home_path.join("Games/dcs"),
        ];

        for prefix in wine_prefixes {
            if !prefix.is_dir() {
                continue;
            }
            for win_user in &win_users {
                let saved_games = prefix
                    .join("drive_c/users")
                    .join(win_user)
                    .join("Saved Games");
                candidate_dirs.push((
                    saved_games.join("DCS/Config/Input"),
                    "Wine / Lutris".to_string(),
                ));
                candidate_dirs.push((
                    saved_games.join("DCS.openbeta/Config/Input"),
                    "Wine / Lutris (OpenBeta)".to_string(),
                ));
            }
        }
    }

    let mut installations = Vec::new();
    for (dir, runtime_tag) in dedup_canonical_dirs(candidate_dirs) {
        if let Ok(inst) = inspect_dcs_input_dir(&dir, &runtime_tag) {
            installations.push(inst);
        }
    }

    installations
}

fn collect_diff_lua_files(
    dir: &Path,
    module_name: Option<&str>,
    device_folder: Option<&str>,
    out: &mut Vec<GameBindingFile>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()).map(String::from) else {
            continue;
        };
        if !file_name.ends_with(".diff.lua") || file_name.contains(".bak") {
            continue;
        }
        let label = match (module_name, device_folder) {
            (Some(m), Some(d)) => format!("{m} / {d} / {file_name}"),
            (None, Some(d)) => format!("{d} / {file_name}"),
            _ => file_name.clone(),
        };
        out.push(GameBindingFile {
            path,
            file_name,
            label,
            version_label: device_folder.map(String::from),
            is_active: false,
        });
    }
}

/// Inspecciona una carpeta `Config/Input` (o carpeta de módulo / `keyboard`) de DCS World.
pub fn inspect_dcs_input_dir(dir: &Path, runtime_tag: &str) -> Result<GameInstallation, GameError> {
    if !dir.is_dir() {
        return Err(GameError::ConfigDirNotFound(GameId::DcsWorld));
    }

    let mut files = Vec::new();
    let mut sub_targets = Vec::new();

    // 1. Archivos .diff.lua directos (cuando `dir` ya apunta a `keyboard/` o `joystick/`).
    let dir_name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let direct_device_folder = if dir_name == "keyboard" || dir_name == "joystick" {
        Some(dir_name.as_str())
    } else {
        None
    };
    collect_diff_lua_files(dir, None, direct_device_folder, &mut files);

    // 2. Si `dir` es una carpeta de módulo individual (contiene `keyboard/` o `joystick/`).
    for dev in ["keyboard", "joystick"] {
        let sub = dir.join(dev);
        if sub.is_dir() {
            collect_diff_lua_files(&sub, None, Some(dev), &mut files);
        }
    }

    // 3. Estructura estándar `Config/Input/<module>/{keyboard,joystick}/*.diff.lua`.
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let mod_path = entry.path();
            if !mod_path.is_dir() {
                continue;
            }
            let Some(mod_name) = mod_path
                .file_name()
                .and_then(|n| n.to_str())
                .map(String::from)
            else {
                continue;
            };
            if mod_name.starts_with('.')
                || mod_name.eq_ignore_ascii_case("keyboard")
                || mod_name.eq_ignore_ascii_case("joystick")
            {
                continue;
            }

            let kb_dir = mod_path.join("keyboard");
            let joy_dir = mod_path.join("joystick");
            if kb_dir.is_dir() {
                collect_diff_lua_files(&kb_dir, Some(&mod_name), Some("keyboard"), &mut files);
            }
            if joy_dir.is_dir() {
                collect_diff_lua_files(&joy_dir, Some(&mod_name), Some("joystick"), &mut files);
            }
            sub_targets.push(mod_name);
        }
    }

    sub_targets.sort();
    sub_targets.dedup();
    files.sort_by(|a, b| a.path.cmp(&b.path));

    let active_idx = files
        .iter()
        .position(|f| f.version_label.as_deref() == Some("keyboard"))
        .or_else(|| (!files.is_empty()).then_some(0));

    let active_file = if let Some(idx) = active_idx {
        if let Some(first) = files.get_mut(idx) {
            first.is_active = true;
            Some(first.path.clone())
        } else {
            None
        }
    } else {
        None
    };

    Ok(GameInstallation {
        game: GameId::DcsWorld,
        config_dir: dir.to_path_buf(),
        runtime_tag: runtime_tag.to_string(),
        active_file,
        files,
        sub_targets,
        warnings: Vec::new(),
    })
}

// ---------------------------------------------------------------------------
// Traducción bidireccional de teclas y botones X56 (DCS World)
// ---------------------------------------------------------------------------

/// Convierte un nombre de tecla de `x56linux` al nombre usado por DCS World en `.diff.lua`.
pub fn x56_key_to_dcs_key(name: &str) -> Option<&'static str> {
    let up = name.trim().to_ascii_uppercase();
    let n = up.strip_prefix("KEY_").unwrap_or(&up);
    let dcs = match n {
        "ESC" | "ESCAPE" => "Escape",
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
        "-" | "MINUS" => "-",
        "=" | "EQUAL" | "EQUALS" => "=",
        "BACKSPACE" | "BACK" => "Back",
        "TAB" => "Tab",
        "Q" => "Q",
        "W" => "W",
        "E" => "E",
        "R" => "R",
        "T" => "T",
        "Y" => "Y",
        "U" => "U",
        "I" => "I",
        "O" => "O",
        "P" => "P",
        "[" | "LEFTBRACE" | "LEFTBRACKET" => "[",
        "]" | "RIGHTBRACE" | "RIGHTBRACKET" => "]",
        "ENTER" | "RETURN" => "Return",
        "CTRL" | "CONTROL" | "LCTRL" | "LEFTCTRL" | "LEFTCONTROL" => "LCtrl",
        "A" => "A",
        "S" => "S",
        "D" => "D",
        "F" => "F",
        "G" => "G",
        "H" => "H",
        "J" => "J",
        "K" => "K",
        "L" => "L",
        ";" | "SEMICOLON" => ";",
        "'" | "APOSTROPHE" => "'",
        "`" | "GRAVE" => "`",
        "SHIFT" | "LSHIFT" | "LEFTSHIFT" => "LShift",
        "\\" | "BACKSLASH" => "\\",
        "Z" => "Z",
        "X" => "X",
        "C" => "C",
        "V" => "V",
        "B" => "B",
        "N" => "N",
        "M" => "M",
        "," | "COMMA" => ",",
        "." | "DOT" | "PERIOD" => ".",
        "/" | "SLASH" => "/",
        "RSHIFT" | "RIGHTSHIFT" => "RShift",
        "KPASTERISK" | "NUMMULTIPLY" => "Num*",
        "ALT" | "LALT" | "LEFTALT" => "LAlt",
        "SPACE" | "SPACEBAR" => "Space",
        "CAPSLOCK" => "CapsLock",
        "F1" => "F1",
        "F2" => "F2",
        "F3" => "F3",
        "F4" => "F4",
        "F5" => "F5",
        "F6" => "F6",
        "F7" => "F7",
        "F8" => "F8",
        "F9" => "F9",
        "F10" => "F10",
        "NUMLOCK" => "NumLock",
        "SCROLLLOCK" => "ScrollLock",
        "KP7" | "NUM7" | "NUMPAD7" => "Num7",
        "KP8" | "NUM8" | "NUMPAD8" => "Num8",
        "KP9" | "NUM9" | "NUMPAD9" => "Num9",
        "KPMINUS" | "NUMMINUS" | "NUMSUBTRACT" => "Num-",
        "KP4" | "NUM4" | "NUMPAD4" => "Num4",
        "KP5" | "NUM5" | "NUMPAD5" => "Num5",
        "KP6" | "NUM6" | "NUMPAD6" => "Num6",
        "KPPLUS" | "NUMPLUS" | "NUMADD" => "Num+",
        "KP1" | "NUM1" | "NUMPAD1" => "Num1",
        "KP2" | "NUM2" | "NUMPAD2" => "Num2",
        "KP3" | "NUM3" | "NUMPAD3" => "Num3",
        "KP0" | "NUM0" | "NUMPAD0" => "Num0",
        "KPDOT" | "NUMDOT" | "NUMDECIMAL" => "Num.",
        "F11" => "F11",
        "F12" => "F12",
        "KPENTER" | "NUMENTER" => "NumEnter",
        "RCTRL" | "RIGHTCTRL" | "RIGHTCONTROL" => "RCtrl",
        "KPSLASH" | "NUMDIVIDE" => "Num/",
        "SYSRQ" | "PRINTSCREEN" | "PRTSC" => "SysRq",
        "RALT" | "RIGHTALT" | "ALTGR" => "RAlt",
        "HOME" => "Home",
        "UP" | "ARROWUP" => "Up",
        "PAGEUP" | "PGUP" => "PageUp",
        "LEFT" | "ARROWLEFT" => "Left",
        "RIGHT" | "ARROWRIGHT" => "Right",
        "END" => "End",
        "DOWN" | "ARROWDOWN" => "Down",
        "PAGEDOWN" | "PGDN" => "PageDown",
        "INSERT" | "INS" => "Insert",
        "DELETE" | "DEL" => "Delete",
        "PAUSE" | "BREAK" => "Pause",
        "META" | "SUPER" | "WIN" | "LWIN" | "LMETA" | "LEFTMETA" | "CMD" => "LWin",
        "RMETA" | "RIGHTMETA" | "RWIN" => "RWin",
        _ => return None,
    };
    Some(dcs)
}

/// Convierte un nombre de tecla de DCS World al nombre canónico en `x56linux`.
pub fn dcs_key_to_x56_key(dcs_key: &str) -> Option<&'static str> {
    let low = dcs_key.trim().to_ascii_lowercase();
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
        "-" | "minus" => "-",
        "=" | "equals" | "equal" => "=",
        "back" | "backspace" => "Backspace",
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
        "[" | "lbracket" => "[",
        "]" | "rbracket" => "]",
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
        ";" | "semicolon" => ";",
        "'" | "apostrophe" => "'",
        "`" | "grave" => "`",
        "lshift" => "LShift",
        "\\" | "backslash" => "\\",
        "z" => "Z",
        "x" => "X",
        "c" => "C",
        "v" => "V",
        "b" => "B",
        "n" => "N",
        "m" => "M",
        "," | "comma" => ",",
        "." | "period" => ".",
        "/" | "slash" => "/",
        "rshift" => "RShift",
        "num*" | "nummultiply" => "KPAsterisk",
        "lalt" => "LAlt",
        "space" => "Space",
        "capslock" | "capital" => "CapsLock",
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
        "numlock" => "NumLock",
        "scrolllock" | "scroll" => "ScrollLock",
        "num7" => "KP7",
        "num8" => "KP8",
        "num9" => "KP9",
        "num-" | "numminus" | "numsubtract" => "KPMinus",
        "num4" => "KP4",
        "num5" => "KP5",
        "num6" => "KP6",
        "num+" | "numplus" | "numadd" => "KPPlus",
        "num1" => "KP1",
        "num2" => "KP2",
        "num3" => "KP3",
        "num0" => "KP0",
        "num." | "numdot" | "numdecimal" => "KPDot",
        "f11" => "F11",
        "f12" => "F12",
        "numenter" => "KPEnter",
        "rctrl" => "RCtrl",
        "num/" | "numdivide" => "KPSlash",
        "sysrq" | "print" | "printscreen" => "SysRq",
        "ralt" => "RAlt",
        "home" => "Home",
        "up" => "Up",
        "pageup" | "pgup" => "PageUp",
        "left" => "Left",
        "right" => "Right",
        "end" => "End",
        "down" => "Down",
        "pagedown" | "pgdn" => "PageDown",
        "insert" | "ins" => "Insert",
        "delete" | "del" => "Delete",
        "pause" => "Pause",
        "lwin" => "LWin",
        "rwin" => "RWin",
        _ => return None,
    };
    Some(x56)
}

fn is_dcs_modifier(dcs_key: &str) -> bool {
    matches!(
        dcs_key,
        "LCtrl" | "RCtrl" | "LAlt" | "RAlt" | "LShift" | "RShift" | "LWin" | "RWin"
    )
}

fn dcs_modifier_rank(dcs_key: &str) -> (u8, &str) {
    let rank = match dcs_key {
        "LCtrl" => 0,
        "RCtrl" => 1,
        "LAlt" => 2,
        "RAlt" => 3,
        "LShift" => 4,
        "RShift" => 5,
        "LWin" => 6,
        "RWin" => 7,
        _ => 8,
    };
    (rank, dcs_key)
}

/// Acorde de teclado normalizado en formato DCS World (`key` + `reformers`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DcsKeyChord {
    pub key: String,
    pub reformers: Vec<String>,
}

impl DcsKeyChord {
    pub fn normalized(key: impl Into<String>, mut reformers: Vec<String>) -> Self {
        reformers.sort_by(|a, b| dcs_modifier_rank(a).cmp(&dcs_modifier_rank(b)));
        reformers.dedup();
        Self {
            key: key.into(),
            reformers,
        }
    }

    pub fn from_x56_keys(keys: &[String]) -> Result<Self, GameError> {
        if keys.is_empty() {
            return Err(GameError::InvalidInput(
                "cannot convert empty key chord for DCS World".into(),
            ));
        }

        let mut translated = Vec::with_capacity(keys.len());
        for k in keys {
            let dk = x56_key_to_dcs_key(k)
                .ok_or_else(|| GameError::InvalidInput(format!("unsupported DCS key '{k}'")))?;
            translated.push(dk.to_string());
        }

        let mut reformers = Vec::new();
        let mut primary: Option<String> = None;
        for (idx, dk) in translated.iter().enumerate() {
            let is_last = idx + 1 == translated.len();
            if is_dcs_modifier(dk) && (!is_last || primary.is_some()) {
                reformers.push(dk.clone());
            } else if let Some(prev) = primary.replace(dk.clone()) {
                reformers.push(prev);
            }
        }

        let key = primary.ok_or_else(|| {
            GameError::InvalidInput("cannot convert empty key chord for DCS World".into())
        })?;
        Ok(Self::normalized(key, reformers))
    }

    /// Normaliza una entrada `key` + `reformers` leída desde `.diff.lua` (descarta `JOY_BTN*`).
    pub fn from_dcs_parts(key: &str, reformers: &[String]) -> Option<Self> {
        let trimmed = key.trim();
        if trimmed.is_empty() || trimmed.to_ascii_uppercase().starts_with("JOY_") {
            return None;
        }
        let x56_main = dcs_key_to_x56_key(trimmed)?;
        let dcs_main = x56_key_to_dcs_key(x56_main)?;

        let mut norm_refs = Vec::with_capacity(reformers.len());
        for r in reformers {
            let rt = r.trim();
            if rt.is_empty() {
                continue;
            }
            if let Some(x56_r) = dcs_key_to_x56_key(rt) {
                if let Some(dcs_r) = x56_key_to_dcs_key(x56_r) {
                    norm_refs.push(dcs_r.to_string());
                    continue;
                }
            }
            norm_refs.push(rt.to_string());
        }

        Some(Self::normalized(dcs_main, norm_refs))
    }

    pub fn to_x56_keys(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.reformers.len() + 1);
        for r in &self.reformers {
            out.push(
                dcs_key_to_x56_key(r)
                    .map(String::from)
                    .unwrap_or_else(|| r.clone()),
            );
        }
        out.push(
            dcs_key_to_x56_key(&self.key)
                .map(String::from)
                .unwrap_or_else(|| self.key.clone()),
        );
        out
    }

    pub fn display_string(&self) -> String {
        self.to_x56_keys().join(" + ")
    }
}

/// Determina si el archivo DCS corresponde al Stick o al Throttle según su ruta/nombre.
pub fn detect_dcs_device_kind_from_path(path: &Path) -> DeviceKind {
    if path
        .to_string_lossy()
        .to_ascii_lowercase()
        .contains("throttle")
    {
        DeviceKind::Throttle
    } else {
        DeviceKind::Stick
    }
}

/// Resuelve `JOY_BTN1..33` o `JOY_BTN_POV1_U/R/D/L` a `button_id` de `x56-core`.
pub fn dcs_joy_input_to_button_id(key: &str, device_kind: DeviceKind) -> Option<String> {
    let up = key.trim().to_ascii_uppercase();
    let target_index: u8 = if let Some(num_str) = up.strip_prefix("JOY_BTN_POV1_") {
        match num_str {
            "U" | "UP" => 100,
            "R" | "RIGHT" => 101,
            "D" | "DOWN" => 102,
            "L" | "LEFT" => 103,
            _ => return None,
        }
    } else if let Some(num_str) = up.strip_prefix("JOY_BTN_POV_") {
        match num_str {
            "U" | "UP" => 100,
            "R" | "RIGHT" => 101,
            "D" | "DOWN" => 102,
            "L" | "LEFT" => 103,
            _ => return None,
        }
    } else {
        let num_str = up.strip_prefix("JOY_BTN")?;
        let n: u8 = num_str.parse().ok()?;
        if !(1..=33).contains(&n) {
            return None;
        }
        n - 1
    };

    catalog_for_device(device_kind)
        .into_iter()
        .find(|d| d.index == target_index)
        .map(|d| d.id)
}

// ---------------------------------------------------------------------------
// Parser Lua sin pérdidas y parcheador quirúrgico para `.diff.lua`
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DcsBindingEntry {
    pub key: String,
    pub reformers: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DcsKeyDiff {
    pub hash: String,
    pub name: String,
    pub added: Vec<DcsBindingEntry>,
    pub removed: Vec<DcsBindingEntry>,
    pub changed: Vec<DcsBindingEntry>,
}

/// Documento `.diff.lua` de DCS World con mutaciones quirúrgicas sin pérdidas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DcsDiffLuaDocument {
    pub raw_lua: String,
    pub device_kind: DeviceKind,
    pub key_diffs: BTreeMap<String, DcsKeyDiff>,
}

#[derive(Debug, Clone)]
enum LuaKey {
    Str(String),
    Index,
    Ident(String),
}

#[derive(Debug, Clone)]
enum LuaVal {
    Str(String),
    Other,
    Table(LuaTableNode),
}

#[derive(Debug, Clone)]
struct LuaFieldNode {
    key: LuaKey,
    val: LuaVal,
    field_start: usize,
    val_start: usize,
    val_end: usize,
}

#[derive(Debug, Clone)]
struct LuaTableNode {
    close_brace: usize,
    last_field_end: Option<usize>,
    has_trailing_sep: bool,
    fields: Vec<LuaFieldNode>,
}

struct LuaParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> LuaParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn starts_with(&self, pat: &str) -> bool {
        self.src[self.pos..].starts_with(pat)
    }

    fn match_long_bracket_open(&self, pos: usize) -> Option<(usize, usize)> {
        if self.bytes.get(pos) != Some(&b'[') {
            return None;
        }
        let mut p = pos + 1;
        let mut eqs = 0usize;
        while p < self.bytes.len() && self.bytes[p] == b'=' {
            eqs += 1;
            p += 1;
        }
        if self.bytes.get(p) == Some(&b'[') {
            Some((eqs, p + 1))
        } else {
            None
        }
    }

    fn read_long_bracket(&mut self, eqs: usize, content_start: usize) -> Result<String, GameError> {
        let mut p = content_start;
        if self.bytes.get(p) == Some(&b'\r') && self.bytes.get(p + 1) == Some(&b'\n') {
            p += 2;
        } else if self.bytes.get(p) == Some(&b'\n') {
            p += 1;
        }
        let mut close_pat = String::with_capacity(eqs + 2);
        close_pat.push(']');
        for _ in 0..eqs {
            close_pat.push('=');
        }
        close_pat.push(']');

        let Some(rel) = self.src[p..].find(&close_pat) else {
            return Err(GameError::InvalidInput(
                "unterminated Lua long bracket".into(),
            ));
        };
        let end_content = p + rel;
        let text = self.src[p..end_content].to_string();
        self.pos = end_content + close_pat.len();
        Ok(text)
    }

    fn skip_ws_and_comments(&mut self) -> Result<(), GameError> {
        loop {
            while let Some(b) = self.peek() {
                if b.is_ascii_whitespace() {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            if self.starts_with("--") {
                self.pos += 2;
                if let Some((eqs, content_start)) = self.match_long_bracket_open(self.pos) {
                    let _ = self.read_long_bracket(eqs, content_start)?;
                } else {
                    while let Some(b) = self.peek() {
                        self.pos += 1;
                        if b == b'\n' {
                            break;
                        }
                    }
                }
            } else {
                break;
            }
        }
        Ok(())
    }

    fn parse_quoted_string(&mut self) -> Result<String, GameError> {
        let quote = self
            .peek()
            .filter(|&b| b == b'"' || b == b'\'')
            .ok_or_else(|| GameError::InvalidInput("expected Lua string".into()))?;
        self.pos += 1;
        let mut out = String::new();
        while !self.is_eof() {
            let rest = &self.src[self.pos..];
            let Some(ch) = rest.chars().next() else {
                break;
            };
            self.pos += ch.len_utf8();
            if ch as u32 == quote as u32 {
                return Ok(out);
            }
            if ch == '\\' {
                let esc = self.src[self.pos..].chars().next().ok_or_else(|| {
                    GameError::InvalidInput("unterminated Lua string escape".into())
                })?;
                self.pos += esc.len_utf8();
                match esc {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    '\'' => out.push('\''),
                    '\n' => out.push('\n'),
                    other => out.push(other),
                }
            } else {
                out.push(ch);
            }
        }
        Err(GameError::InvalidInput("unterminated Lua string".into()))
    }

    fn parse_ident(&mut self) -> Option<String> {
        let start = self.pos;
        let first = self.peek()?;
        if !(first.is_ascii_alphabetic() || first == b'_') {
            return None;
        }
        self.pos += 1;
        while let Some(b) = self.peek() {
            if b.is_ascii_alphanumeric() || b == b'_' {
                self.pos += 1;
            } else {
                break;
            }
        }
        Some(self.src[start..self.pos].to_string())
    }

    fn parse_value(&mut self) -> Result<(LuaVal, usize, usize), GameError> {
        self.skip_ws_and_comments()?;
        let val_start = self.pos;
        let Some(b) = self.peek() else {
            return Err(GameError::InvalidInput(
                "unexpected EOF in Lua value".into(),
            ));
        };

        if b == b'{' {
            let tbl = self.parse_table()?;
            let val_end = tbl.close_brace + 1;
            return Ok((LuaVal::Table(tbl), val_start, val_end));
        }
        if b == b'"' || b == b'\'' {
            let s = self.parse_quoted_string()?;
            let val_end = self.pos;
            return Ok((LuaVal::Str(s), val_start, val_end));
        }
        if let Some((eqs, content_start)) = self.match_long_bracket_open(self.pos) {
            let s = self.read_long_bracket(eqs, content_start)?;
            let val_end = self.pos;
            return Ok((LuaVal::Str(s), val_start, val_end));
        }

        // Number / boolean / nil / identifier expression
        while let Some(ch) = self.peek() {
            if ch == b',' || ch == b';' || ch == b'}' || ch.is_ascii_whitespace() {
                break;
            }
            if self.starts_with("--") {
                break;
            }
            self.pos += 1;
        }
        let val_end = self.pos;
        if val_end == val_start {
            return Err(GameError::InvalidInput(format!(
                "invalid Lua value at byte {val_start}"
            )));
        }
        Ok((LuaVal::Other, val_start, val_end))
    }

    fn parse_table(&mut self) -> Result<LuaTableNode, GameError> {
        self.skip_ws_and_comments()?;
        if self.peek() != Some(b'{') {
            return Err(GameError::InvalidInput(format!(
                "expected '{{' at byte {}",
                self.pos
            )));
        }
        self.pos += 1;

        let mut fields = Vec::new();
        let mut last_field_end = None;
        let mut has_trailing_sep = false;

        loop {
            self.skip_ws_and_comments()?;
            if self.peek() == Some(b'}') {
                let close_brace = self.pos;
                self.pos += 1;
                return Ok(LuaTableNode {
                    close_brace,
                    last_field_end,
                    has_trailing_sep,
                    fields,
                });
            }
            if self.is_eof() {
                return Err(GameError::InvalidInput("unclosed Lua table '{'".into()));
            }

            let field_start = self.pos;
            let (key, val, val_start, val_end) = if self.peek() == Some(b'[') {
                if let Some((eqs, content_start)) = self.match_long_bracket_open(self.pos) {
                    let s = self.read_long_bracket(eqs, content_start)?;
                    let val_end = self.pos;
                    (LuaKey::Index, LuaVal::Str(s), field_start, val_end)
                } else {
                    self.pos += 1; // '['
                    self.skip_ws_and_comments()?;
                    let key = match self.peek() {
                        Some(b'"') | Some(b'\'') => LuaKey::Str(self.parse_quoted_string()?),
                        Some(d) if d.is_ascii_digit() => {
                            let num_start = self.pos;
                            while let Some(c) = self.peek() {
                                if c.is_ascii_digit() {
                                    self.pos += 1;
                                } else {
                                    break;
                                }
                            }
                            let _idx =
                                self.src[num_start..self.pos]
                                    .parse::<usize>()
                                    .map_err(|_| {
                                        GameError::InvalidInput(
                                            "invalid Lua table numeric key".into(),
                                        )
                                    })?;
                            LuaKey::Index
                        }
                        _ => {
                            return Err(GameError::InvalidInput(format!(
                                "unsupported Lua bracket key at byte {}",
                                self.pos
                            )));
                        }
                    };
                    self.skip_ws_and_comments()?;
                    if self.peek() != Some(b']') {
                        return Err(GameError::InvalidInput(format!(
                            "expected ']' after Lua key at byte {}",
                            self.pos
                        )));
                    }
                    self.pos += 1;
                    self.skip_ws_and_comments()?;
                    if self.peek() != Some(b'=') {
                        return Err(GameError::InvalidInput(format!(
                            "expected '=' after Lua key at byte {}",
                            self.pos
                        )));
                    }
                    self.pos += 1;
                    let (val, vs, ve) = self.parse_value()?;
                    (key, val, vs, ve)
                }
            } else {
                let save = self.pos;
                if let Some(ident) = self.parse_ident() {
                    self.skip_ws_and_comments()?;
                    if self.peek() == Some(b'=') {
                        self.pos += 1;
                        let (val, vs, ve) = self.parse_value()?;
                        (LuaKey::Ident(ident), val, vs, ve)
                    } else {
                        self.pos = save;
                        let (val, vs, ve) = self.parse_value()?;
                        (LuaKey::Index, val, vs, ve)
                    }
                } else {
                    let (val, vs, ve) = self.parse_value()?;
                    (LuaKey::Index, val, vs, ve)
                }
            };

            last_field_end = Some(val_end);
            self.skip_ws_and_comments()?;
            if matches!(self.peek(), Some(b',') | Some(b';')) {
                self.pos += 1;
                has_trailing_sep = true;
            } else {
                has_trailing_sep = false;
            }

            fields.push(LuaFieldNode {
                key,
                val,
                field_start,
                val_start,
                val_end,
            });
        }
    }

    fn parse_root_diff_table(&mut self) -> Result<LuaTableNode, GameError> {
        loop {
            self.skip_ws_and_comments()?;
            if self.is_eof() {
                return Err(GameError::InvalidInput(
                    "missing root diff table in DCS .diff.lua".into(),
                ));
            }
            if self.peek() == Some(b'{') {
                return self.parse_table();
            }
            if self.starts_with("local") {
                self.pos += 5;
                continue;
            }
            if self.starts_with("return") {
                self.pos += 6;
                continue;
            }
            if let Some(_ident) = self.parse_ident() {
                self.skip_ws_and_comments()?;
                if self.peek() == Some(b'=') {
                    self.pos += 1;
                    continue;
                }
            }
            if let Some(ch) = self.src[self.pos..].chars().next() {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
        Err(GameError::InvalidInput(
            "missing root diff table in DCS .diff.lua".into(),
        ))
    }
}

fn lua_key_str(key: &LuaKey) -> Option<&str> {
    match key {
        LuaKey::Str(s) | LuaKey::Ident(s) => Some(s.as_str()),
        LuaKey::Index => None,
    }
}

fn parse_binding_entries(table: &LuaTableNode) -> Vec<DcsBindingEntry> {
    let mut out = Vec::new();
    for field in &table.fields {
        let LuaVal::Table(entry_tbl) = &field.val else {
            continue;
        };
        let mut key = String::new();
        let mut reformers = Vec::new();
        for ef in &entry_tbl.fields {
            match lua_key_str(&ef.key) {
                Some("key") => {
                    if let LuaVal::Str(s) = &ef.val {
                        key = s.clone();
                    }
                }
                Some("reformers") => {
                    if let LuaVal::Table(ref_tbl) = &ef.val {
                        for rf in &ref_tbl.fields {
                            if let LuaVal::Str(r) = &rf.val {
                                if !r.trim().is_empty() {
                                    reformers.push(r.clone());
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if !key.trim().is_empty() {
            out.push(DcsBindingEntry { key, reformers });
        }
    }
    out
}

fn parse_dcs_lua(lua: &str) -> Result<(LuaTableNode, BTreeMap<String, DcsKeyDiff>), GameError> {
    let mut parser = LuaParser::new(lua);
    let root = parser.parse_root_diff_table()?;

    let mut key_diffs = BTreeMap::new();
    if let Some(kd_field) = root
        .fields
        .iter()
        .find(|f| lua_key_str(&f.key) == Some("keyDiffs"))
    {
        if let LuaVal::Table(kd_table) = &kd_field.val {
            for entry_field in &kd_table.fields {
                let Some(hash) = lua_key_str(&entry_field.key) else {
                    continue;
                };
                let LuaVal::Table(entry_tbl) = &entry_field.val else {
                    continue;
                };
                let mut name = String::new();
                let mut added = Vec::new();
                let mut removed = Vec::new();
                let mut changed = Vec::new();

                for f in &entry_tbl.fields {
                    match lua_key_str(&f.key) {
                        Some("name") => {
                            if let LuaVal::Str(s) = &f.val {
                                name = s.clone();
                            }
                        }
                        Some("added") => {
                            if let LuaVal::Table(t) = &f.val {
                                added = parse_binding_entries(t);
                            }
                        }
                        Some("removed") => {
                            if let LuaVal::Table(t) = &f.val {
                                removed = parse_binding_entries(t);
                            }
                        }
                        Some("changed") => {
                            if let LuaVal::Table(t) = &f.val {
                                changed = parse_binding_entries(t);
                            }
                        }
                        _ => {}
                    }
                }

                key_diffs.insert(
                    hash.to_string(),
                    DcsKeyDiff {
                        hash: hash.to_string(),
                        name,
                        added,
                        removed,
                        changed,
                    },
                );
            }
        }
    }

    Ok((root, key_diffs))
}

fn lua_escape_string(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

fn format_binding_list_table(entries: &[DcsBindingEntry], base_indent: &str) -> String {
    if entries.is_empty() {
        return "{}".to_string();
    }
    let item_indent = format!("{base_indent}\t");
    let prop_indent = format!("{item_indent}\t");
    let ref_indent = format!("{prop_indent}\t");

    let mut out = String::from("{\n");
    for (idx, entry) in entries.iter().enumerate() {
        out.push_str(&format!("{item_indent}[{}] = {{\n", idx + 1));
        out.push_str(&format!(
            "{prop_indent}[\"key\"] = \"{}\",\n",
            lua_escape_string(&entry.key)
        ));
        if !entry.reformers.is_empty() {
            out.push_str(&format!("{prop_indent}[\"reformers\"] = {{\n"));
            for (r_idx, r) in entry.reformers.iter().enumerate() {
                out.push_str(&format!(
                    "{ref_indent}[{}] = \"{}\",\n",
                    r_idx + 1,
                    lua_escape_string(r)
                ));
            }
            out.push_str(&format!("{prop_indent}}},\n"));
        }
        out.push_str(&format!("{item_indent}}},\n"));
    }
    out.push_str(&format!("{base_indent}}}"));
    out
}

fn indent_before(src: &str, pos: usize) -> String {
    let line_start = src[..pos].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let prefix = &src[line_start..pos];
    let ws: String = prefix
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect();
    if ws.is_empty() {
        "\t\t\t".to_string()
    } else {
        ws
    }
}

fn insert_field_into_lua_table(raw_lua: &mut String, table: &LuaTableNode, field_text: &str) {
    if !table.fields.is_empty() && !table.has_trailing_sep {
        if let Some(last_end) = table.last_field_end {
            raw_lua.insert(last_end, ',');
            let new_close = table.close_brace + 1;
            raw_lua.insert_str(new_close, field_text);
            return;
        }
    }
    raw_lua.insert_str(table.close_brace, field_text);
}

impl DcsDiffLuaDocument {
    pub fn parse(lua: &str) -> Result<Self, GameError> {
        let (_, key_diffs) = parse_dcs_lua(lua)?;
        Ok(Self {
            raw_lua: lua.to_string(),
            device_kind: DeviceKind::Stick,
            key_diffs,
        })
    }

    pub fn load_from_file(path: impl AsRef<Path>) -> Result<Self, GameError> {
        let path_ref = path.as_ref();
        let lua = fs::read_to_string(path_ref).map_err(|source| GameError::Io {
            path: path_ref.to_path_buf(),
            source,
        })?;
        let mut doc = Self::parse(&lua)?;
        doc.device_kind = detect_dcs_device_kind_from_path(path_ref);
        Ok(doc)
    }

    pub fn builtin_template() -> Result<Self, GameError> {
        Self::parse(BUILTIN_DCS_TEMPLATE_LUA)
    }

    pub fn to_lua(&self) -> &str {
        &self.raw_lua
    }

    fn resync(&mut self) -> Result<(), GameError> {
        let (_, key_diffs) = parse_dcs_lua(&self.raw_lua)?;
        self.key_diffs = key_diffs;
        Ok(())
    }

    /// Resuelve un hash DCS (`d350pnil...`) o un nombre `["name"]` a la clave hash en `self.key_diffs`.
    pub fn resolve_action_key(&self, spec: &str) -> Option<String> {
        let trimmed = spec.trim();
        if self.key_diffs.contains_key(trimmed) {
            return Some(trimmed.to_string());
        }
        if let Some((hash, _)) = self
            .key_diffs
            .iter()
            .find(|(_, entry)| entry.name == trimmed)
        {
            return Some(hash.clone());
        }
        self.key_diffs
            .iter()
            .find(|(_, entry)| entry.name.eq_ignore_ascii_case(trimmed))
            .map(|(hash, _)| hash.clone())
    }

    /// Parchea o inserta el enlace de teclado en `["added"]` para un hash o `["name"]` DCS.
    pub fn set_action_keyboard_binding(
        &mut self,
        action_spec: &str,
        chord: &DcsKeyChord,
    ) -> Result<(), GameError> {
        let resolved_hash = self.resolve_action_key(action_spec);
        let new_entry = DcsBindingEntry {
            key: chord.key.clone(),
            reformers: chord.reformers.clone(),
        };

        let (root, _) = parse_dcs_lua(&self.raw_lua)?;
        let kd_field = root
            .fields
            .iter()
            .find(|f| lua_key_str(&f.key) == Some("keyDiffs"));

        if let Some(hash) = resolved_hash {
            let Some(LuaFieldNode {
                val: LuaVal::Table(kd_table),
                ..
            }) = kd_field
            else {
                return Err(GameError::InvalidInput("missing keyDiffs table".into()));
            };
            let entry_field = kd_table
                .fields
                .iter()
                .find(|f| lua_key_str(&f.key) == Some(hash.as_str()))
                .ok_or_else(|| {
                    GameError::InvalidInput(format!("DCS keyDiff '{hash}' not found"))
                })?;
            let LuaVal::Table(entry_tbl) = &entry_field.val else {
                return Err(GameError::InvalidInput(format!(
                    "DCS keyDiff '{hash}' is not a table"
                )));
            };

            let mut updated_added: Vec<DcsBindingEntry> = self
                .key_diffs
                .get(&hash)
                .map(|d| {
                    d.added
                        .iter()
                        .filter(|b| b.key.trim().to_ascii_uppercase().starts_with("JOY_"))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            updated_added.push(new_entry);

            if let Some(added_field) = entry_tbl
                .fields
                .iter()
                .find(|f| lua_key_str(&f.key) == Some("added"))
            {
                let base_indent = indent_before(&self.raw_lua, added_field.field_start);
                let formatted = format_binding_list_table(&updated_added, &base_indent);
                self.raw_lua
                    .replace_range(added_field.val_start..added_field.val_end, &formatted);
            } else {
                let entry_indent = indent_before(&self.raw_lua, entry_field.field_start);
                let field_indent = format!("{entry_indent}\t");
                let formatted = format_binding_list_table(&updated_added, &field_indent);
                let insert_text = format!("\n{field_indent}[\"added\"] = {formatted},");
                insert_field_into_lua_table(&mut self.raw_lua, entry_tbl, &insert_text);
            }
            return self.resync();
        }

        // Acción nueva: insertar un bloque en `["keyDiffs"]` (o crear `["keyDiffs"]`).
        let clean_spec = action_spec.trim();
        if clean_spec.is_empty() {
            return Err(GameError::InvalidInput(
                "empty DCS action identifier".into(),
            ));
        }

        let formatted_added = format_binding_list_table(&[new_entry], "\t\t\t");
        if let Some(LuaFieldNode {
            val: LuaVal::Table(kd_table),
            ..
        }) = kd_field
        {
            let insert_block = format!(
                "\n\t\t[\"{}\"] = {{\n\t\t\t[\"added\"] = {formatted_added},\n\t\t\t[\"name\"] = \"{}\",\n\t\t}},",
                lua_escape_string(clean_spec),
                lua_escape_string(clean_spec)
            );
            insert_field_into_lua_table(&mut self.raw_lua, kd_table, &insert_block);
        } else {
            let insert_kd = format!(
                "\n\t[\"keyDiffs\"] = {{\n\t\t[\"{}\"] = {{\n\t\t\t[\"added\"] = {formatted_added},\n\t\t\t[\"name\"] = \"{}\",\n\t\t}},\n\t}},",
                lua_escape_string(clean_spec),
                lua_escape_string(clean_spec)
            );
            insert_field_into_lua_table(&mut self.raw_lua, &root, &insert_kd);
        }

        self.resync()
    }

    /// Mueve las asignaciones `JOY_BTN*` que coincidan con `target_button_id` desde `added` a `removed`.
    pub fn strip_joy_button_from_action(
        &mut self,
        hash: &str,
        target_button_id: &str,
    ) -> Result<bool, GameError> {
        let Some(diff) = self.key_diffs.get(hash).cloned() else {
            return Ok(false);
        };

        let mut remaining_added = Vec::new();
        let mut moved_to_removed = Vec::new();
        for entry in &diff.added {
            if dcs_joy_input_to_button_id(&entry.key, self.device_kind).as_deref()
                == Some(target_button_id)
            {
                moved_to_removed.push(entry.clone());
            } else {
                remaining_added.push(entry.clone());
            }
        }

        if moved_to_removed.is_empty() {
            return Ok(false);
        }

        let mut updated_removed = diff.removed.clone();
        for m in moved_to_removed {
            if !updated_removed.contains(&m) {
                updated_removed.push(m);
            }
        }

        // Aplicar parches quirúrgicos sobre `added` y `removed` (de derecha a izquierda si ambos existen)
        let (root, _) = parse_dcs_lua(&self.raw_lua)?;
        let Some(kd_field) = root
            .fields
            .iter()
            .find(|f| lua_key_str(&f.key) == Some("keyDiffs"))
        else {
            return Ok(false);
        };
        let LuaVal::Table(kd_table) = &kd_field.val else {
            return Ok(false);
        };
        let Some(entry_field) = kd_table
            .fields
            .iter()
            .find(|f| lua_key_str(&f.key) == Some(hash))
        else {
            return Ok(false);
        };
        let LuaVal::Table(entry_tbl) = &entry_field.val else {
            return Ok(false);
        };

        if let Some(added_field) = entry_tbl
            .fields
            .iter()
            .find(|f| lua_key_str(&f.key) == Some("added"))
        {
            let base_indent = indent_before(&self.raw_lua, added_field.field_start);
            let formatted = format_binding_list_table(&remaining_added, &base_indent);
            self.raw_lua
                .replace_range(added_field.val_start..added_field.val_end, &formatted);
        }

        // Re-parsear tras la primera mutación para obtener offsets exactos de `removed`
        let (root_after, _) = parse_dcs_lua(&self.raw_lua)?;
        let Some(kd_after) = root_after
            .fields
            .iter()
            .find(|f| lua_key_str(&f.key) == Some("keyDiffs"))
        else {
            return self.resync().map(|_| true);
        };
        let LuaVal::Table(kd_tbl_after) = &kd_after.val else {
            return self.resync().map(|_| true);
        };
        let Some(entry_after) = kd_tbl_after
            .fields
            .iter()
            .find(|f| lua_key_str(&f.key) == Some(hash))
        else {
            return self.resync().map(|_| true);
        };
        let LuaVal::Table(entry_tbl_after) = &entry_after.val else {
            return self.resync().map(|_| true);
        };

        if let Some(removed_field) = entry_tbl_after
            .fields
            .iter()
            .find(|f| lua_key_str(&f.key) == Some("removed"))
        {
            let base_indent = indent_before(&self.raw_lua, removed_field.field_start);
            let formatted = format_binding_list_table(&updated_removed, &base_indent);
            self.raw_lua
                .replace_range(removed_field.val_start..removed_field.val_end, &formatted);
        } else {
            let entry_indent = indent_before(&self.raw_lua, entry_after.field_start);
            let field_indent = format!("{entry_indent}\t");
            let formatted = format_binding_list_table(&updated_removed, &field_indent);
            let insert_text = format!("\n{field_indent}[\"removed\"] = {formatted},");
            insert_field_into_lua_table(&mut self.raw_lua, entry_tbl_after, &insert_text);
        }

        self.resync()?;
        Ok(true)
    }
}

// ---------------------------------------------------------------------------
// Auditoría, Importación, Exportación e Inyección
// ---------------------------------------------------------------------------

fn build_dcs_keyboard_index(doc: &DcsDiffLuaDocument) -> BTreeMap<DcsKeyChord, Vec<String>> {
    let mut index: BTreeMap<DcsKeyChord, Vec<String>> = BTreeMap::new();
    for (hash, diff) in &doc.key_diffs {
        for entry in diff.added.iter().chain(diff.changed.iter()) {
            if let Some(chord) = DcsKeyChord::from_dcs_parts(&entry.key, &entry.reformers) {
                let list = index.entry(chord).or_default();
                if !list.contains(hash) {
                    list.push(hash.clone());
                }
            }
        }
    }
    index
}

fn diff_matches_chord(diff: &DcsKeyDiff, chord: &DcsKeyChord) -> bool {
    diff.added
        .iter()
        .chain(diff.changed.iter())
        .any(|b| DcsKeyChord::from_dcs_parts(&b.key, &b.reformers).as_ref() == Some(chord))
}

fn describe_diff_keyboard(diff: &DcsKeyDiff) -> String {
    let parts: Vec<String> = diff
        .added
        .iter()
        .chain(diff.changed.iter())
        .filter_map(|b| DcsKeyChord::from_dcs_parts(&b.key, &b.reformers))
        .map(|c| c.display_string())
        .collect();
    if parts.is_empty() {
        "{unassigned}".to_string()
    } else {
        parts.join(" / ")
    }
}

pub fn audit_profile_against_dcs(
    profile: &FullProfile,
    doc: &DcsDiffLuaDocument,
) -> GameAuditReport {
    let mut report = GameAuditReport {
        game: GameId::DcsWorld,
        preset_name: "DCS World".to_string(),
        keyboard_layout: None,
        ..GameAuditReport::default()
    };

    let chord_index = build_dcs_keyboard_index(doc);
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

                let cell_actions = cell.actions_for_game(DCS_GAME_SLUG);
                if !cell_actions.is_empty() {
                    report.explicit_actions_count += 1;
                }

                if cell.is_sequence() {
                    let mut all_ok = true;
                    for step in cell.effective_steps() {
                        match DcsKeyChord::from_x56_keys(&step.keys) {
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

                let Ok(chord) = DcsKeyChord::from_x56_keys(&cell.keys) else {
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
                            .and_then(|k| doc.key_diffs.get(&k));
                        match resolved {
                            Some(diff) if diff_matches_chord(diff, &chord) => {}
                            Some(diff) => {
                                all_match = false;
                                report.mismatched_actions.push(ActionMismatch {
                                    mode,
                                    button_id: button_id.clone(),
                                    action: act_spec.clone(),
                                    toml_keys: chord.display_string(),
                                    game_keys: describe_diff_keyboard(diff),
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
    for (hash, diff) in &doc.key_diffs {
        for entry in diff.added.iter().chain(diff.changed.iter()) {
            if let Some(btn_id) = dcs_joy_input_to_button_id(&entry.key, doc.device_kind) {
                let list = joy_actions_by_btn.entry(btn_id).or_default();
                if !list.contains(hash) {
                    list.push(hash.clone());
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

pub fn import_dcs_into_profile(
    profile: &mut FullProfile,
    doc: &DcsDiffLuaDocument,
    mode: ImportMode,
) -> Result<GameImportReport, GameError> {
    let mut report = GameImportReport {
        game: GameId::DcsWorld,
        ..GameImportReport::default()
    };
    let chord_index = build_dcs_keyboard_index(doc);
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
                    let current_actions = cell.actions_for_game(DCS_GAME_SLUG);
                    if sync_keys_from_binds && !current_actions.is_empty() {
                        if let Some(first_act) = current_actions.first() {
                            if let Some(diff) = doc
                                .resolve_action_key(first_act)
                                .and_then(|k| doc.key_diffs.get(&k))
                            {
                                if let Some(c) =
                                    diff.added.iter().chain(diff.changed.iter()).find_map(|b| {
                                        DcsKeyChord::from_dcs_parts(&b.key, &b.reformers)
                                    })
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
                        if let Ok(chord) = DcsKeyChord::from_x56_keys(&cell.keys) {
                            if let Some(actions) = chord_index.get(&chord) {
                                cell.set_actions_for_game(DCS_GAME_SLUG, actions.clone());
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
            for (hash, diff) in &doc.key_diffs {
                for entry in diff.added.iter().chain(diff.changed.iter()) {
                    if let Some(btn_id) = dcs_joy_input_to_button_id(&entry.key, doc.device_kind) {
                        let list = joy_to_actions.entry(btn_id).or_default();
                        if !list.contains(hash) {
                            list.push(hash.clone());
                        }
                    }
                }
            }

            let target_bindings = prog.bindings_for_mut(target_mode);
            for (button_id, actions) in joy_to_actions {
                let mut found_chord: Option<DcsKeyChord> = None;
                for hash in &actions {
                    if let Some(diff) = doc.key_diffs.get(hash) {
                        found_chord = diff
                            .added
                            .iter()
                            .chain(diff.changed.iter())
                            .find_map(|b| DcsKeyChord::from_dcs_parts(&b.key, &b.reformers));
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
                    .and_then(|h| doc.key_diffs.get(h))
                    .map(|d| d.name.trim())
                    .filter(|n| !n.is_empty())
                    .map(String::from)
                    .unwrap_or_else(|| button_id.clone());

                let mut new_cell = CommandCell {
                    button_id: button_id.clone(),
                    name: display_name,
                    keys: chord.to_x56_keys(),
                    steps: Vec::new(),
                    ed_actions: Vec::new(),
                    game_actions: BTreeMap::new(),
                };
                new_cell.set_actions_for_game(DCS_GAME_SLUG, actions);
                target_bindings.cells.insert(button_id, new_cell);
                report.cells_imported += 1;
            }
        }
    }

    if profile.target_game.is_none() {
        profile.target_game = Some(DCS_GAME_SLUG.to_string());
    }

    let assigned_chords: BTreeSet<DcsKeyChord> = ModeSlot::ALL
        .into_iter()
        .flat_map(|m| prog.bindings_for(m).cells.values())
        .filter(|c| c.is_assigned() && !c.is_sequence())
        .filter_map(|c| DcsKeyChord::from_x56_keys(&c.keys).ok())
        .collect();

    for (hash, diff) in &doc.key_diffs {
        if let Some(chord) = diff
            .added
            .iter()
            .chain(diff.changed.iter())
            .find_map(|b| DcsKeyChord::from_dcs_parts(&b.key, &b.reformers))
        {
            if !assigned_chords.contains(&chord) {
                let label = if diff.name.trim().is_empty() {
                    hash.clone()
                } else {
                    diff.name.clone()
                };
                report
                    .unassigned_keyboard_actions
                    .push((label, chord.to_x56_keys()));
            }
        }
    }

    Ok(report)
}

pub fn export_profile_to_dcs(
    profile: &FullProfile,
    template: &DcsDiffLuaDocument,
    opts: &GameExportOptions,
) -> Result<(DcsDiffLuaDocument, GameExportReport), GameError> {
    let mut doc = template.clone();
    let preset_name = opts
        .preset_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("X56DeckDcs")
        .to_string();

    let mut report = GameExportReport {
        game: GameId::DcsWorld,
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

                let cell_actions = cell.actions_for_game(DCS_GAME_SLUG);
                if cell_actions.is_empty() {
                    if !cell.is_sequence() {
                        report.unlinked_cells.push((mode, button_id.clone()));
                    }
                    continue;
                }
                if cell.is_sequence() {
                    continue;
                }

                let chord = DcsKeyChord::from_x56_keys(&cell.keys)?;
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
        for (hash, diff) in &doc.key_diffs {
            for entry in &diff.added {
                if let Some(btn_id) = dcs_joy_input_to_button_id(&entry.key, doc.device_kind) {
                    if uinput_buttons.contains(&btn_id) {
                        to_strip.push((hash.clone(), btn_id));
                    }
                }
            }
        }

        for (hash, btn_id) in to_strip {
            if doc.strip_joy_button_from_action(&hash, &btn_id)? {
                report.conflicts_stripped.push((hash, btn_id));
            }
        }
    }

    Ok((doc, report))
}

fn validate_sub_target_rel(sub_target: &str) -> Result<&str, GameError> {
    let trimmed = sub_target.trim();
    if trimmed.is_empty() {
        return Err(GameError::InvalidInput(
            "empty DCS module sub_target".into(),
        ));
    }
    let p = Path::new(trimmed);
    for comp in p.components() {
        match comp {
            Component::Normal(_) => {}
            _ => {
                return Err(GameError::InvalidInput(format!(
                    "invalid DCS module sub_target '{trimmed}'"
                )));
            }
        }
    }
    Ok(trimmed)
}

pub fn install_dcs_to_dir(
    doc: &DcsDiffLuaDocument,
    dir: &Path,
    opts: &GameExportOptions,
    report: &mut GameExportReport,
) -> Result<PathBuf, GameError> {
    let dir_is_keyboard = dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("keyboard"));

    let dest_dir = if dir_is_keyboard {
        dir.to_path_buf()
    } else if let Some(sub) = opts
        .sub_target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let valid_sub = validate_sub_target_rel(sub)?;
        dir.join(valid_sub).join("keyboard")
    } else {
        dir.to_path_buf()
    };

    fs::create_dir_all(&dest_dir).map_err(|source| GameError::Io {
        path: dest_dir.clone(),
        source,
    })?;

    let stem = sanitize_file_stem(&report.preset_name, "X56DeckDcs");
    let dest_path = dest_dir.join(format!("{stem}.diff.lua"));
    if opts.create_backup {
        report.backup_path = backup_file_if_exists(&dest_path)?;
    }

    fs::write(&dest_path, doc.to_lua()).map_err(|source| GameError::Io {
        path: dest_path.clone(),
        source,
    })?;
    report.output_path = Some(dest_path.clone());
    Ok(dest_path)
}

// ---------------------------------------------------------------------------
// Adaptador GameAdapter para DCS World
// ---------------------------------------------------------------------------

/// Adaptador unificado [`GameAdapter`] para DCS World (`.diff.lua`).
pub struct DcsAdapter;

impl DcsAdapter {
    pub fn descriptor_static() -> GameDescriptor {
        GameDescriptor {
            id: GameId::DcsWorld,
            slug: GameId::DcsWorld.slug(),
            short_code: GameId::DcsWorld.short_code(),
            name: GameId::DcsWorld.display_name(),
            native_format: ".diff.lua (Lua por módulo)",
            platform_hint: "Steam / Proton / Wine",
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
                file_extensions: &["lua"],
            },
        }
    }

    fn resolve_dcs_doc(
        file_path: Option<&Path>,
        sub_target: Option<&str>,
    ) -> Result<DcsDiffLuaDocument, GameError> {
        if let Some(path) = file_path {
            return DcsDiffLuaDocument::load_from_file(path);
        }
        let installations = detect_dcs_installations();
        if let Some(sub) = sub_target.map(str::trim).filter(|s| !s.is_empty()) {
            for inst in &installations {
                if let Some(f) = inst.files.iter().find(|f| {
                    f.path
                        .components()
                        .any(|c| c.as_os_str().to_string_lossy() == sub)
                        && f.version_label.as_deref() == Some("keyboard")
                }) {
                    return DcsDiffLuaDocument::load_from_file(&f.path);
                }
                if let Some(f) = inst.files.iter().find(|f| {
                    f.path
                        .components()
                        .any(|c| c.as_os_str().to_string_lossy() == sub)
                }) {
                    return DcsDiffLuaDocument::load_from_file(&f.path);
                }
            }
        }
        for inst in installations {
            if let Some(active) = inst.active_file {
                return DcsDiffLuaDocument::load_from_file(active);
            }
        }
        DcsDiffLuaDocument::builtin_template()
    }
}

impl GameAdapter for DcsAdapter {
    fn descriptor(&self) -> GameDescriptor {
        Self::descriptor_static()
    }

    fn detect(&self) -> Vec<GameInstallation> {
        detect_dcs_installations()
    }

    fn audit(
        &self,
        profile: &FullProfile,
        file_path: Option<&Path>,
    ) -> Result<GameAuditReport, GameError> {
        let doc = Self::resolve_dcs_doc(file_path, None)?;
        Ok(audit_profile_against_dcs(profile, &doc))
    }

    fn import(
        &self,
        profile: &mut FullProfile,
        file_path: Option<&Path>,
        opts: &GameImportOptions,
    ) -> Result<GameImportReport, GameError> {
        let doc = Self::resolve_dcs_doc(file_path, opts.sub_target.as_deref())?;
        import_dcs_into_profile(profile, &doc, opts.mode)
    }

    fn export_to_file(
        &self,
        profile: &FullProfile,
        template_path: Option<&Path>,
        output_path: &Path,
        opts: &GameExportOptions,
    ) -> Result<GameExportReport, GameError> {
        let template = Self::resolve_dcs_doc(template_path, opts.sub_target.as_deref())?;
        let (doc, mut report) = export_profile_to_dcs(profile, &template, opts)?;
        if opts.create_backup {
            report.backup_path = backup_file_if_exists(output_path)?;
        }
        fs::write(output_path, doc.to_lua()).map_err(|source| GameError::Io {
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
            detect_dcs_installations()
                .into_iter()
                .next()
                .map(|i| i.config_dir)
                .ok_or(GameError::ConfigDirNotFound(GameId::DcsWorld))?
        };
        let template = Self::resolve_dcs_doc(template_path, opts.sub_target.as_deref())?;
        let (doc, mut report) = export_profile_to_dcs(profile, &template, opts)?;
        let _written = install_dcs_to_dir(&doc, &dir, opts, &mut report)?;
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::super::common::unix_timestamp_secs;
    use super::*;
    use crate::buttons::{is_valid_key_name, ProgrammingProfile};

    #[test]
    fn key_translation_covers_dcs_names_and_validates_uinput() {
        let pairs = [
            ("G", "G"),
            ("Space", "Space"),
            ("Backspace", "Back"),
            ("Enter", "Return"),
            ("Esc", "Escape"),
            ("Up", "Up"),
            ("Down", "Down"),
            ("Left", "Left"),
            ("Right", "Right"),
            ("KP0", "Num0"),
            ("KP9", "Num9"),
            ("PageUp", "PageUp"),
            ("PageDown", "PageDown"),
            ("Home", "Home"),
            ("End", "End"),
            ("Insert", "Insert"),
            ("Delete", "Delete"),
            ("LCtrl", "LCtrl"),
            ("RCtrl", "RCtrl"),
            ("LShift", "LShift"),
            ("RShift", "RShift"),
            ("LAlt", "LAlt"),
            ("RAlt", "RAlt"),
            ("F1", "F1"),
            ("F12", "F12"),
        ];

        for (x56, dcs) in pairs {
            assert_eq!(x56_key_to_dcs_key(x56), Some(dcs));
            let back = dcs_key_to_x56_key(dcs).expect("maps back to x56");
            assert!(
                is_valid_key_name(back),
                "key '{back}' must be valid for uinput"
            );
        }

        let chord = DcsKeyChord::from_x56_keys(&["LShift".into(), "LCtrl".into(), "G".into()])
            .expect("builds normalized DCS chord");
        assert_eq!(chord.reformers, vec!["LCtrl", "LShift"]);
        assert_eq!(chord.key, "G");
    }

    #[test]
    fn parses_lua_key_diffs_added_reformers_removed_and_joy_buttons() {
        let doc = DcsDiffLuaDocument::builtin_template().expect("builtin DCS template parses");
        assert!(doc.key_diffs.contains_key("d84pnilu84cdnilvdnilvpnilvunil"));
        assert!(doc
            .key_diffs
            .contains_key("d68pnilunilcdnilvdnilvpnilvunil"));

        let fire = doc.key_diffs.get("d84pnilu84cdnilvdnilvpnilvunil").unwrap();
        assert_eq!(fire.name, "Weapon Fire");
        assert_eq!(fire.added.len(), 1);
        assert_eq!(fire.added[0].key, "JOY_BTN1");
        assert_eq!(fire.removed.len(), 1);
        assert_eq!(fire.removed[0].key, "Space");

        let master_arm = doc
            .key_diffs
            .get("d430pnilu431cdnilvdnilvpnilvunil")
            .unwrap();
        assert_eq!(master_arm.added[0].key, "M");
        assert_eq!(master_arm.added[0].reformers, vec!["LCtrl"]);

        assert_eq!(
            dcs_joy_input_to_button_id("JOY_BTN1", DeviceKind::Stick).as_deref(),
            Some("stick_trigger")
        );
        assert_eq!(
            dcs_joy_input_to_button_id("JOY_BTN1", DeviceKind::Throttle).as_deref(),
            Some("thr_btn_e")
        );
        assert_eq!(
            dcs_joy_input_to_button_id("JOY_BTN_POV1_U", DeviceKind::Stick).as_deref(),
            Some("stick_pov_up")
        );
        assert_eq!(
            detect_dcs_device_kind_from_path(Path::new(
                "FA-18C_hornet/joystick/Throttle - HOTAS Warthog.diff.lua"
            )),
            DeviceKind::Throttle
        );
    }

    #[test]
    fn detects_and_strips_interface0_conflicts_moving_added_to_removed_losslessly() {
        let sample = r#"-- DCS user config
local diff = {
	["axisDiffs"] = {
		["a2001cdnil"] = {
			["added"] = {
				[1] = {
					["key"] = "JOY_Y",
				},
			},
			["name"] = "Pitch",
		},
	},
	["keyDiffs"] = {
		["d84pnilu84cdnilvdnilvpnilvunil"] = {
			["added"] = {
				[1] = {
					["key"] = "JOY_BTN1",
				},
			},
			["name"] = "Weapon Fire"
		},
		["d68pnilunilcdnilvdnilvpnilvunil"] = {
			["added"] = {
				[1] = {
					["key"] = "G",
				},
			},
			["name"] = "Landing Gear Control Handle - UP/DOWN",
		},
	},
}
return diff
"#;

        let doc = DcsDiffLuaDocument::parse(sample).unwrap();
        let mut prof = FullProfile::new("DCS Pilot");
        let prog = prof
            .programming
            .get_or_insert_with(ProgrammingProfile::default);

        prog.set_cell(
            ModeSlot::M1,
            CommandCell {
                button_id: "stick_trigger".into(),
                name: "Trigger".into(),
                keys: vec!["Space".into()],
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
        // Vinculación por ["name"] en lugar de hash
        gear.set_actions_for_game(
            DCS_GAME_SLUG,
            vec!["Landing Gear Control Handle - UP/DOWN".into()],
        );
        prog.set_cell(ModeSlot::M1, gear);

        let pre_audit = audit_profile_against_dcs(&prof, &doc);
        assert!(pre_audit
            .interface0_conflicts
            .iter()
            .any(|c| c.button_id == "stick_trigger"));
        assert!(pre_audit
            .mismatched_actions
            .iter()
            .any(|m| m.action == "Landing Gear Control Handle - UP/DOWN"));

        let opts = GameExportOptions {
            preset_name: Some("X56F18".into()),
            strip_conflicting_interface0: true,
            ..GameExportOptions::default()
        };
        let (exported, exp_report) = export_profile_to_dcs(&prof, &doc, &opts).unwrap();
        assert!(!exp_report.conflicts_stripped.is_empty());
        assert!(exported.to_lua().contains("-- DCS user config"));
        assert!(exported.to_lua().contains("[\"axisDiffs\"]"));
        assert!(exported.to_lua().contains("[\"key\"] = \"JOY_Y\""));

        let reparsed = DcsDiffLuaDocument::parse(exported.to_lua()).unwrap();
        let fire = reparsed
            .key_diffs
            .get("d84pnilu84cdnilvdnilvpnilvunil")
            .unwrap();
        assert!(fire.added.is_empty());
        assert_eq!(fire.removed.len(), 1);
        assert_eq!(fire.removed[0].key, "JOY_BTN1");

        let gear_diff = reparsed
            .key_diffs
            .get("d68pnilunilcdnilvdnilvpnilvunil")
            .unwrap();
        assert_eq!(gear_diff.added[0].key, "G");
        assert_eq!(gear_diff.added[0].reformers, vec!["LCtrl"]);

        let post_audit = audit_profile_against_dcs(&prof, &reparsed);
        assert!(post_audit.interface0_conflicts.is_empty());
        assert!(post_audit.mismatched_actions.is_empty());
    }

    #[test]
    fn link_edit_export_reaudit_and_inject_with_sub_target_and_backup() {
        let mut prof = FullProfile::new("DCS Hornet");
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
                button_id: "thr_btn_i".into(),
                name: "Master Arm".into(),
                keys: vec!["LCtrl".into(), "M".into()],
                steps: Vec::new(),
                ed_actions: Vec::new(),
                game_actions: BTreeMap::new(),
            },
        );

        let adapter = DcsAdapter;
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
            .expect("DCS link import succeeds");
        assert_eq!(import_rep.cells_linked, 2);
        assert_eq!(prof.target_game.as_deref(), Some(DCS_GAME_SLUG));

        // Editar tecla en TOML -> exportar -> re-auditar
        if let Some(cell) = prof
            .programming
            .as_mut()
            .and_then(|p| p.bindings_for_mut(ModeSlot::M1).cells.get_mut("thr_sw_3"))
        {
            cell.keys = vec!["LAlt".into(), "G".into()];
        }

        let unique = format!(
            "x56linux_dcs_test_{}_{}",
            std::process::id(),
            unix_timestamp_secs()
        );
        let input_root = std::env::temp_dir().join(unique);
        let kb_dir = input_root.join("FA-18C_hornet/keyboard");
        let joy_dir = input_root.join("F-16C_50/joystick");
        fs::create_dir_all(&kb_dir).unwrap();
        fs::create_dir_all(&joy_dir).unwrap();
        fs::write(kb_dir.join("X56Hornet.diff.lua"), BUILTIN_DCS_TEMPLATE_LUA).unwrap();
        fs::write(
            joy_dir.join("Throttle - X56.diff.lua"),
            BUILTIN_DCS_TEMPLATE_LUA,
        )
        .unwrap();

        let opts = GameExportOptions {
            preset_name: Some("X56Hornet".into()),
            sub_target: Some("FA-18C_hornet".into()),
            create_backup: true,
            ..GameExportOptions::default()
        };
        let exp_rep = adapter
            .inject(&prof, None, Some(&input_root), &opts)
            .expect("inject succeeds");

        let out_path = exp_rep.output_path.as_ref().expect("output path set");
        assert!(out_path.ends_with("FA-18C_hornet/keyboard/X56Hornet.diff.lua"));
        assert!(out_path.is_file());
        assert!(exp_rep.backup_path.as_ref().is_some_and(|p| p.is_file()));

        let reaudit = adapter.audit(&prof, Some(out_path)).unwrap();
        assert!(reaudit.is_clean());

        let inst = inspect_dcs_input_dir(&input_root, "Test").unwrap();
        assert!(inst.sub_targets.contains(&"FA-18C_hornet".to_string()));
        assert!(inst.sub_targets.contains(&"F-16C_50".to_string()));
        assert_eq!(inst.files.len(), 2);

        let _ = fs::remove_dir_all(&input_root);
    }
}
