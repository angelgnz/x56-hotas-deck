//! Integración con Elite Dangerous (Odyssey 4.2): autodetección de carpetas Steam/Proton,
//! parser y parcheador XML sin pérdidas para archivos `.binds`, auditoría de conflictos con
//! Interfaz 0, importación/vinculación hacia perfiles TOML y exportación/inyección con respaldo.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use x56_hid::DeviceKind;

use crate::buttons::{catalog_for_device, CommandCell, ModeSlot};
use crate::profile::FullProfile;

use super::{
    ActionMismatch as GameActionMismatch, CellActionLink as GameCellActionLink, GameAdapter,
    GameAuditReport, GameBindingFile, GameCapabilities, GameDescriptor, GameError,
    GameExportOptions, GameExportReport, GameId, GameImportOptions, GameImportReport,
    GameInstallation, Interface0Conflict as GameInterface0Conflict,
    MissingKeyIssue as GameMissingKeyIssue, NativeHoldInfo as GameNativeHoldInfo,
};

const ELITE_GAME_SLUG: &str = "elite_dangerous";

/// Plantilla `.binds` integrada de Elite Dangerous Odyssey 4.2 sincronizada con `X56DeckComplete`.
pub const BUILTIN_TEMPLATE_BINDS: &str =
    include_str!("../../../../examples/X56DeckComplete.4.2.binds");

const ED_STEAM_APP_ID: &str = "359320";

/// Errores tipados del módulo de integración con Elite Dangerous.
#[derive(Debug)]
pub enum EliteError {
    /// Error de lectura o escritura en disco.
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    /// El archivo XML `.binds` tiene estructura inválida o mal cerrada.
    InvalidXml(String),
    /// Falta la etiqueta raíz `<Root ...>` en el archivo `.binds`.
    MissingRoot,
    /// No se encontró un directorio de bindings válido.
    BindingsDirNotFound,
    /// Tecla de `x56linux` sin equivalencia conocida en Elite Dangerous.
    UnsupportedKey(String),
    /// Celda o acorde vacío sin tecla principal.
    EmptyChord,
}

impl fmt::Display for EliteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(f, "I/O error on '{}': {source}", path.display())
            }
            Self::InvalidXml(msg) => write!(f, "invalid .binds XML: {msg}"),
            Self::MissingRoot => write!(f, "missing <Root> element in .binds file"),
            Self::BindingsDirNotFound => {
                write!(f, "Elite Dangerous bindings directory not found")
            }
            Self::UnsupportedKey(key) => {
                write!(f, "unsupported Elite Dangerous key '{key}'")
            }
            Self::EmptyChord => write!(f, "cannot convert empty key chord for Elite Dangerous"),
        }
    }
}

impl std::error::Error for EliteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Autodetección Steam / Proton
// ---------------------------------------------------------------------------

/// Metadatos resumidos de un archivo `.binds` detectado en disco.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BindsFileInfo {
    pub path: PathBuf,
    pub file_name: String,
    pub preset_name: String,
    pub major_version: u32,
    pub minor_version: u32,
}

/// Instalación detectada de bindings de Elite Dangerous (Proton o ruta manual).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EliteInstallation {
    pub bindings_dir: PathBuf,
    pub start_preset_path: Option<PathBuf>,
    pub active_presets: Vec<String>,
    pub binds_files: Vec<BindsFileInfo>,
    pub binding_errors_log: Option<String>,
}

impl EliteInstallation {
    /// Resuelve el archivo `.binds` activo según `StartPreset*.start` o el fallback habitual.
    pub fn resolve_active_binds_path(&self) -> Option<PathBuf> {
        for preset in &self.active_presets {
            let needle = preset.trim();
            if needle.is_empty() {
                continue;
            }
            let mut candidates: Vec<&BindsFileInfo> = self
                .binds_files
                .iter()
                .filter(|b| {
                    b.preset_name.eq_ignore_ascii_case(needle)
                        || b.file_name
                            .strip_suffix(".binds")
                            .is_some_and(|stem| stem.eq_ignore_ascii_case(needle))
                })
                .collect();
            if !candidates.is_empty() {
                candidates.sort_by_key(|b| (b.major_version, b.minor_version));
                if let Some(best) = candidates.last() {
                    return Some(best.path.clone());
                }
            }
        }

        if let Some(custom) = self
            .binds_files
            .iter()
            .filter(|b| {
                b.preset_name.eq_ignore_ascii_case("Custom")
                    || b.file_name.to_ascii_lowercase().starts_with("custom.")
            })
            .max_by_key(|b| (b.major_version, b.minor_version))
        {
            return Some(custom.path.clone());
        }

        self.binds_files.first().map(|b| b.path.clone())
    }
}

/// Extrae rutas de bibliotecas de Steam desde el contenido de `libraryfolders.vdf`.
pub fn parse_steam_library_folders(vdf: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut seen = HashSet::new();

    for line in vdf.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("\"path\"") else {
            continue;
        };
        let rest = rest.trim();
        let Some(after_open) = rest.strip_prefix('"') else {
            continue;
        };
        if let Some(end_idx) = after_open.find('"') {
            let raw = &after_open[..end_idx];
            let unescaped = raw.replace("\\\\", "\\");
            if !unescaped.is_empty() && seen.insert(unescaped.clone()) {
                paths.push(PathBuf::from(unescaped));
            }
        }
    }

    paths
}

fn proton_bindings_dir_for_library(library_root: &Path) -> PathBuf {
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
        .join("Bindings")
}

/// Detecta automáticamente carpetas `Options/Bindings` de Elite Dangerous (Proton / env var).
pub fn detect_bindings_installations() -> Vec<EliteInstallation> {
    let mut candidate_dirs = Vec::new();

    if let Ok(env_dir) = std::env::var("X56_ED_BINDINGS_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            candidate_dirs.push(PathBuf::from(trimmed));
        }
    }

    let mut steam_roots = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        let home_path = PathBuf::from(home);
        steam_roots.push(home_path.join(".local/share/Steam"));
        steam_roots.push(home_path.join(".steam/steam"));
        steam_roots.push(home_path.join(".var/app/com.valvesoftware.Steam/.local/share/Steam"));
    }

    let mut library_roots = Vec::new();
    for root in steam_roots {
        if root.exists() {
            let vdf_path = root.join("steamapps/libraryfolders.vdf");
            if let Ok(vdf_content) = fs::read_to_string(&vdf_path) {
                library_roots.extend(parse_steam_library_folders(&vdf_content));
            }
            library_roots.push(root);
        }
    }

    for lib in library_roots {
        candidate_dirs.push(proton_bindings_dir_for_library(&lib));
    }

    let mut seen_canonical = HashSet::new();
    let mut installations = Vec::new();

    for dir in candidate_dirs {
        if !dir.is_dir() {
            continue;
        }
        let canon = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        if !seen_canonical.insert(canon) {
            continue;
        }
        if let Ok(inst) = inspect_bindings_dir(&dir) {
            installations.push(inst);
        }
    }

    installations
}

/// Inspecciona un directorio `Options/Bindings` específico (Proton o carpeta local).
pub fn inspect_bindings_dir(dir: &Path) -> Result<EliteInstallation, EliteError> {
    if !dir.is_dir() {
        return Err(EliteError::BindingsDirNotFound);
    }

    let start_preset_path = ["StartPreset.4.start", "StartPreset.start"]
        .into_iter()
        .map(|name| dir.join(name))
        .find(|p| p.is_file());

    let active_presets = start_preset_path
        .as_ref()
        .and_then(|p| fs::read_to_string(p).ok())
        .map(|content| {
            content
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let mut binds_files = Vec::new();
    let entries = fs::read_dir(dir).map_err(|source| EliteError::Io {
        path: dir.to_path_buf(),
        source,
    })?;

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()).map(String::from) else {
            continue;
        };
        if !file_name.ends_with(".binds") || file_name.contains(".bak") {
            continue;
        }
        if let Ok(xml) = fs::read_to_string(&path) {
            if let Ok(header) = parse_root_header(&xml) {
                binds_files.push(BindsFileInfo {
                    path,
                    file_name,
                    preset_name: header.preset_name,
                    major_version: header.major_version,
                    minor_version: header.minor_version,
                });
            }
        }
    }

    binds_files.sort_by(|a, b| a.file_name.cmp(&b.file_name));

    let error_log_path = dir.join("BindingLoadingErrors.log");
    let binding_errors_log = fs::read_to_string(&error_log_path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    Ok(EliteInstallation {
        bindings_dir: dir.to_path_buf(),
        start_preset_path,
        active_presets,
        binds_files,
        binding_errors_log,
    })
}

// ---------------------------------------------------------------------------
// Traducción bidireccional de teclas y controles X56
// ---------------------------------------------------------------------------

/// Convierte un nombre de tecla de `x56linux` al identificador `Key_*` de Elite Dangerous.
pub fn x56_key_to_ed_key(name: &str) -> Option<&'static str> {
    let up = name.trim().to_ascii_uppercase();
    let n = up.strip_prefix("KEY_").unwrap_or(&up);
    let ed = match n {
        "ESC" | "ESCAPE" => "Key_Escape",
        "1" => "Key_1",
        "2" => "Key_2",
        "3" => "Key_3",
        "4" => "Key_4",
        "5" => "Key_5",
        "6" => "Key_6",
        "7" => "Key_7",
        "8" => "Key_8",
        "9" => "Key_9",
        "0" => "Key_0",
        "-" | "MINUS" => "Key_Minus",
        "=" | "EQUAL" | "EQUALS" => "Key_Equals",
        "BACKSPACE" => "Key_Backspace",
        "TAB" => "Key_Tab",
        "Q" => "Key_Q",
        "W" => "Key_W",
        "E" => "Key_E",
        "R" => "Key_R",
        "T" => "Key_T",
        "Y" => "Key_Y",
        "U" => "Key_U",
        "I" => "Key_I",
        "O" => "Key_O",
        "P" => "Key_P",
        "[" | "LEFTBRACE" | "LEFTBRACKET" => "Key_LeftBracket",
        "]" | "RIGHTBRACE" | "RIGHTBRACKET" => "Key_RightBracket",
        "ENTER" | "RETURN" => "Key_Enter",
        "CTRL" | "CONTROL" | "LCTRL" | "LEFTCTRL" | "LEFTCONTROL" => "Key_LeftControl",
        "A" => "Key_A",
        "S" => "Key_S",
        "D" => "Key_D",
        "F" => "Key_F",
        "G" => "Key_G",
        "H" => "Key_H",
        "J" => "Key_J",
        "K" => "Key_K",
        "L" => "Key_L",
        ";" | "SEMICOLON" => "Key_SemiColon",
        "'" | "APOSTROPHE" => "Key_Apostrophe",
        "`" | "GRAVE" => "Key_Grave",
        "SHIFT" | "LSHIFT" | "LEFTSHIFT" => "Key_LeftShift",
        "\\" | "BACKSLASH" => "Key_BackSlash",
        "Z" => "Key_Z",
        "X" => "Key_X",
        "C" => "Key_C",
        "V" => "Key_V",
        "B" => "Key_B",
        "N" => "Key_N",
        "M" => "Key_M",
        "," | "COMMA" => "Key_Comma",
        "." | "DOT" | "PERIOD" => "Key_Period",
        "/" | "SLASH" => "Key_Slash",
        "RSHIFT" | "RIGHTSHIFT" => "Key_RightShift",
        "KPASTERISK" | "NUMMULTIPLY" | "NUMPAD_MULTIPLY" => "Key_Numpad_Multiply",
        "ALT" | "LALT" | "LEFTALT" => "Key_LeftAlt",
        "SPACE" | "SPACEBAR" => "Key_Space",
        "CAPSLOCK" => "Key_CapsLock",
        "F1" => "Key_F1",
        "F2" => "Key_F2",
        "F3" => "Key_F3",
        "F4" => "Key_F4",
        "F5" => "Key_F5",
        "F6" => "Key_F6",
        "F7" => "Key_F7",
        "F8" => "Key_F8",
        "F9" => "Key_F9",
        "F10" => "Key_F10",
        "F11" => "Key_F11",
        "F12" => "Key_F12",
        "NUMLOCK" => "Key_NumLock",
        "SCROLLLOCK" => "Key_ScrollLock",
        "KP7" | "NUM7" | "NUMPAD7" | "NUMPAD_7" => "Key_Numpad_7",
        "KP8" | "NUM8" | "NUMPAD8" | "NUMPAD_8" => "Key_Numpad_8",
        "KP9" | "NUM9" | "NUMPAD9" | "NUMPAD_9" => "Key_Numpad_9",
        "KPMINUS" | "NUMMINUS" | "NUMSUBTRACT" | "NUMPAD_SUBTRACT" => "Key_Numpad_Subtract",
        "KP4" | "NUM4" | "NUMPAD4" | "NUMPAD_4" => "Key_Numpad_4",
        "KP5" | "NUM5" | "NUMPAD5" | "NUMPAD_5" => "Key_Numpad_5",
        "KP6" | "NUM6" | "NUMPAD6" | "NUMPAD_6" => "Key_Numpad_6",
        "KPPLUS" | "NUMPLUS" | "NUMADD" | "NUMPAD_ADD" => "Key_Numpad_Add",
        "KP1" | "NUM1" | "NUMPAD1" | "NUMPAD_1" => "Key_Numpad_1",
        "KP2" | "NUM2" | "NUMPAD2" | "NUMPAD_2" => "Key_Numpad_2",
        "KP3" | "NUM3" | "NUMPAD3" | "NUMPAD_3" => "Key_Numpad_3",
        "KP0" | "NUM0" | "NUMPAD0" | "NUMPAD_0" => "Key_Numpad_0",
        "KPDOT" | "NUMDOT" | "NUMDECIMAL" | "NUMPAD_DECIMAL" => "Key_Numpad_Decimal",
        "KPENTER" | "NUMENTER" | "NUMPAD_ENTER" => "Key_Numpad_Enter",
        "RCTRL" | "RIGHTCTRL" | "RIGHTCONTROL" => "Key_RightControl",
        "KPSLASH" | "NUMDIVIDE" | "NUMPAD_DIVIDE" => "Key_Numpad_Divide",
        "SYSRQ" | "PRINTSCREEN" | "PRTSC" => "Key_SysRq",
        "RALT" | "RIGHTALT" | "ALTGR" => "Key_RightAlt",
        "HOME" => "Key_Home",
        "UP" | "ARROWUP" | "UPARROW" => "Key_UpArrow",
        "PAGEUP" | "PGUP" => "Key_PageUp",
        "LEFT" | "ARROWLEFT" | "LEFTARROW" => "Key_LeftArrow",
        "RIGHT" | "ARROWRIGHT" | "RIGHTARROW" => "Key_RightArrow",
        "END" => "Key_End",
        "DOWN" | "ARROWDOWN" | "DOWNARROW" => "Key_DownArrow",
        "PAGEDOWN" | "PGDN" => "Key_PageDown",
        "INSERT" | "INS" => "Key_Insert",
        "DELETE" | "DEL" => "Key_Delete",
        "PAUSE" | "BREAK" => "Key_Pause",
        "META" | "SUPER" | "WIN" | "LWIN" | "LMETA" | "LEFTMETA" | "CMD" => "Key_LeftWin",
        "RMETA" | "RIGHTMETA" | "RWIN" => "Key_RightWin",
        _ => return None,
    };
    Some(ed)
}

/// Convierte un identificador `Key_*` de Elite Dangerous al nombre canónico en `x56linux`.
pub fn ed_key_to_x56_key(ed_key: &str) -> Option<&'static str> {
    let trimmed = ed_key.trim();
    let x56 = match trimmed {
        "Key_Escape" => "Esc",
        "Key_1" => "1",
        "Key_2" => "2",
        "Key_3" => "3",
        "Key_4" => "4",
        "Key_5" => "5",
        "Key_6" => "6",
        "Key_7" => "7",
        "Key_8" => "8",
        "Key_9" => "9",
        "Key_0" => "0",
        "Key_Minus" => "-",
        "Key_Equals" => "=",
        "Key_Backspace" => "Backspace",
        "Key_Tab" => "Tab",
        "Key_Q" => "Q",
        "Key_W" => "W",
        "Key_E" => "E",
        "Key_R" => "R",
        "Key_T" => "T",
        "Key_Y" => "Y",
        "Key_U" => "U",
        "Key_I" => "I",
        "Key_O" => "O",
        "Key_P" => "P",
        "Key_LeftBracket" => "[",
        "Key_RightBracket" => "]",
        "Key_Enter" | "Key_Return" => "Enter",
        "Key_LeftControl" => "LCtrl",
        "Key_A" => "A",
        "Key_S" => "S",
        "Key_D" => "D",
        "Key_F" => "F",
        "Key_G" => "G",
        "Key_H" => "H",
        "Key_J" => "J",
        "Key_K" => "K",
        "Key_L" => "L",
        "Key_SemiColon" => ";",
        "Key_Apostrophe" => "'",
        "Key_Grave" => "`",
        "Key_LeftShift" => "LShift",
        "Key_BackSlash" => "\\",
        "Key_Z" => "Z",
        "Key_X" => "X",
        "Key_C" => "C",
        "Key_V" => "V",
        "Key_B" => "B",
        "Key_N" => "N",
        "Key_M" => "M",
        "Key_Comma" => ",",
        "Key_Period" => ".",
        "Key_Slash" => "/",
        "Key_RightShift" => "RShift",
        "Key_Numpad_Multiply" => "KPAsterisk",
        "Key_LeftAlt" => "LAlt",
        "Key_Space" => "Space",
        "Key_CapsLock" => "CapsLock",
        "Key_F1" => "F1",
        "Key_F2" => "F2",
        "Key_F3" => "F3",
        "Key_F4" => "F4",
        "Key_F5" => "F5",
        "Key_F6" => "F6",
        "Key_F7" => "F7",
        "Key_F8" => "F8",
        "Key_F9" => "F9",
        "Key_F10" => "F10",
        "Key_F11" => "F11",
        "Key_F12" => "F12",
        "Key_NumLock" => "NumLock",
        "Key_ScrollLock" => "ScrollLock",
        "Key_Numpad_7" => "KP7",
        "Key_Numpad_8" => "KP8",
        "Key_Numpad_9" => "KP9",
        "Key_Numpad_Subtract" => "KPMinus",
        "Key_Numpad_4" => "KP4",
        "Key_Numpad_5" => "KP5",
        "Key_Numpad_6" => "KP6",
        "Key_Numpad_Add" => "KPPlus",
        "Key_Numpad_1" => "KP1",
        "Key_Numpad_2" => "KP2",
        "Key_Numpad_3" => "KP3",
        "Key_Numpad_0" => "KP0",
        "Key_Numpad_Decimal" => "KPDot",
        "Key_Numpad_Enter" => "KPEnter",
        "Key_RightControl" => "RCtrl",
        "Key_Numpad_Divide" => "KPSlash",
        "Key_SysRq" => "SysRq",
        "Key_RightAlt" => "RAlt",
        "Key_Home" => "Home",
        "Key_UpArrow" => "Up",
        "Key_PageUp" => "PageUp",
        "Key_LeftArrow" => "Left",
        "Key_RightArrow" => "Right",
        "Key_End" => "End",
        "Key_DownArrow" => "Down",
        "Key_PageDown" => "PageDown",
        "Key_Insert" => "Insert",
        "Key_Delete" => "Delete",
        "Key_Pause" => "Pause",
        "Key_LeftWin" => "Meta",
        "Key_RightWin" => "RMeta",
        _ => return None,
    };
    Some(x56)
}

fn is_ed_modifier(ed_key: &str) -> bool {
    matches!(
        ed_key,
        "Key_LeftControl"
            | "Key_RightControl"
            | "Key_LeftShift"
            | "Key_RightShift"
            | "Key_LeftAlt"
            | "Key_RightAlt"
            | "Key_LeftWin"
            | "Key_RightWin"
    )
}

fn modifier_sort_key(ed_key: &str) -> (u8, &str) {
    let rank = match ed_key {
        "Key_LeftControl" => 0,
        "Key_RightControl" => 1,
        "Key_LeftAlt" => 2,
        "Key_RightAlt" => 3,
        "Key_LeftShift" => 4,
        "Key_RightShift" => 5,
        "Key_LeftWin" => 6,
        "Key_RightWin" => 7,
        _ => 8,
    };
    (rank, ed_key)
}

/// Acorde de teclado normalizado en formato de Elite Dangerous.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct EdKeyChord {
    pub key: String,
    pub modifiers: Vec<String>,
}

impl EdKeyChord {
    /// Construye un acorde normalizado ordenando sus modificadores canónicamente.
    pub fn normalized(key: impl Into<String>, mut modifiers: Vec<String>) -> Self {
        modifiers.sort_by(|a, b| modifier_sort_key(a).cmp(&modifier_sort_key(b)));
        modifiers.dedup();
        Self {
            key: key.into(),
            modifiers,
        }
    }

    /// Convierte una lista de teclas de `x56linux` (p. ej. `["LCtrl", "T"]`) a [`EdKeyChord`].
    pub fn from_x56_keys(keys: &[String]) -> Result<Self, EliteError> {
        if keys.is_empty() {
            return Err(EliteError::EmptyChord);
        }

        let mut translated = Vec::with_capacity(keys.len());
        for k in keys {
            let ed = x56_key_to_ed_key(k).ok_or_else(|| EliteError::UnsupportedKey(k.clone()))?;
            translated.push(ed.to_string());
        }

        let mut modifiers = Vec::new();
        let mut primary: Option<String> = None;

        for (idx, ed) in translated.iter().enumerate() {
            let is_last = idx + 1 == translated.len();
            if is_ed_modifier(ed) && (!is_last || primary.is_some()) {
                modifiers.push(ed.clone());
            } else if let Some(prev) = primary.replace(ed.clone()) {
                modifiers.push(prev);
            }
        }

        let key = primary.ok_or(EliteError::EmptyChord)?;
        Ok(Self::normalized(key, modifiers))
    }

    /// Convierte este acorde de Elite Dangerous al formato de teclas de `x56linux`.
    pub fn to_x56_keys(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.modifiers.len() + 1);
        for m in &self.modifiers {
            out.push(
                ed_key_to_x56_key(m)
                    .map(String::from)
                    .unwrap_or_else(|| m.clone()),
            );
        }
        out.push(
            ed_key_to_x56_key(&self.key)
                .map(String::from)
                .unwrap_or_else(|| self.key.clone()),
        );
        out
    }

    /// Representación legible para mostrar en CLI, GUI o reportes.
    pub fn display_string(&self) -> String {
        self.to_x56_keys().join(" + ")
    }
}

/// Identifica si un atributo `Device="..."` de `.binds` corresponde al Stick o Throttle del X56.
pub fn ed_device_kind(device: &str) -> Option<DeviceKind> {
    let trimmed = device.trim();
    if trimmed.eq_ignore_ascii_case("SaitekX56Joystick")
        || trimmed.eq_ignore_ascii_case("07382221")
        || trimmed.eq_ignore_ascii_case("06A32221")
    {
        Some(DeviceKind::Stick)
    } else if trimmed.eq_ignore_ascii_case("SaitekX56Throttle")
        || trimmed.eq_ignore_ascii_case("0738A221")
        || trimmed.eq_ignore_ascii_case("06A3A221")
    {
        Some(DeviceKind::Throttle)
    } else {
        None
    }
}

/// Convierte un par `(Device, Key)` de joystick en `.binds` al `button_id` canónico de `x56-core`.
pub fn ed_joy_key_to_button_id(device: &str, key: &str) -> Option<String> {
    let kind = ed_device_kind(device)?;
    let trimmed_key = key.trim();

    let target_index: u8 = if let Some(num_str) = trimmed_key.strip_prefix("Joy_") {
        let n: u8 = num_str.parse().ok()?;
        n.checked_sub(1)?
    } else {
        match trimmed_key {
            "Joy_POV1Up" => 100,
            "Joy_POV1Right" => 101,
            "Joy_POV1Down" => 102,
            "Joy_POV1Left" => 103,
            _ => return None,
        }
    };

    catalog_for_device(kind)
        .into_iter()
        .find(|d| d.index == target_index)
        .map(|d| d.id)
}

/// Convierte un `button_id` canónico de `x56-core` al par `(Device, Key)` de Elite Dangerous.
pub fn button_id_to_ed_joy(button_id: &str) -> Option<(&'static str, String)> {
    for kind in [DeviceKind::Stick, DeviceKind::Throttle] {
        if let Some(desc) = catalog_for_device(kind)
            .into_iter()
            .find(|d| d.id == button_id)
        {
            let dev_name = match kind {
                DeviceKind::Stick => "SaitekX56Joystick",
                DeviceKind::Throttle => "SaitekX56Throttle",
            };
            let key_name = match desc.index {
                100 => "Joy_POV1Up".to_string(),
                101 => "Joy_POV1Right".to_string(),
                102 => "Joy_POV1Down".to_string(),
                103 => "Joy_POV1Left".to_string(),
                idx => format!("Joy_{}", idx as u16 + 1),
            };
            return Some((dev_name, key_name));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Parser XML sin pérdidas y parcheador quirúrgico de `.binds`
// ---------------------------------------------------------------------------

/// Modificador dentro de una asignación `<Primary>` o `<Secondary>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModifierSlot {
    pub device: String,
    pub key: String,
}

/// Asignación `<Primary>` o `<Secondary>` de una acción en Elite Dangerous.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BindingSlot {
    pub device: String,
    pub key: String,
    pub modifiers: Vec<ModifierSlot>,
    pub hold: Option<bool>,
}

impl BindingSlot {
    /// Devuelve el acorde de teclado normalizado si este slot apunta a `Keyboard`.
    pub fn as_keyboard_chord(&self) -> Option<EdKeyChord> {
        if !self.device.eq_ignore_ascii_case("Keyboard") || self.key.is_empty() {
            return None;
        }
        let mods = self
            .modifiers
            .iter()
            .filter(|m| m.device.eq_ignore_ascii_case("Keyboard") && !m.key.is_empty())
            .map(|m| m.key.clone())
            .collect();
        Some(EdKeyChord::normalized(self.key.clone(), mods))
    }

    /// Devuelve el `button_id` de `x56-core` si este slot apunta a un botón físico del X56.
    pub fn as_x56_button_id(&self) -> Option<String> {
        ed_joy_key_to_button_id(&self.device, &self.key)
    }

    /// Indica si el slot está vacío (`{NoDevice}`).
    pub fn is_empty(&self) -> bool {
        self.key.is_empty() || self.device == "{NoDevice}"
    }
}

/// Conjunto de bindings asociados a una acción XML de Elite Dangerous.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ActionBindings {
    pub primary: Option<BindingSlot>,
    pub secondary: Option<BindingSlot>,
    pub axis_binding: Option<(String, String)>,
    pub toggle_on: Option<bool>,
}

/// Documento `.binds` que conserva el XML original y permite mutaciones quirúrgicas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindsDocument {
    pub raw_xml: String,
    pub preset_name: String,
    pub major_version: u32,
    pub minor_version: u32,
    pub keyboard_layout: Option<String>,
    pub actions: BTreeMap<String, ActionBindings>,
}

struct RootHeader {
    preset_name: String,
    major_version: u32,
    minor_version: u32,
    tag_start: usize,
    tag_end: usize,
    inner_start: usize,
    close_start: usize,
}

#[derive(Debug, Clone, Copy)]
struct ElementSpan {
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
            let q = b as char;
            if let Some(end_q) = find_closing_quote(xml, q, i + 1) {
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
            let q = b as char;
            if let Some(end_q) = find_closing_quote(tag_text, q, i + 1) {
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

fn skip_ws_and_specials(xml: &str, mut pos: usize) -> Result<usize, EliteError> {
    loop {
        while pos < xml.len() && xml.as_bytes()[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if xml[pos..].starts_with("<?") {
            let end = xml[pos..].find("?>").ok_or_else(|| {
                EliteError::InvalidXml("unterminated processing instruction".into())
            })?;
            pos += end + 2;
        } else if xml[pos..].starts_with("<!--") {
            let end = xml[pos..]
                .find("-->")
                .ok_or_else(|| EliteError::InvalidXml("unterminated XML comment".into()))?;
            pos += end + 3;
        } else {
            break;
        }
    }
    Ok(pos)
}

fn parse_element_at(xml: &str, start: usize) -> Result<ElementSpan, EliteError> {
    if !xml[start..].starts_with('<') {
        return Err(EliteError::InvalidXml(format!(
            "expected '<' at byte {start}"
        )));
    }
    let tag_end = find_tag_end(xml, start + 1)
        .ok_or_else(|| EliteError::InvalidXml(format!("unterminated tag at byte {start}")))?;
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
        return Err(EliteError::InvalidXml(format!(
            "empty tag name at byte {start}"
        )));
    }
    let name = &xml[name_start..name_end];

    if self_closing {
        return Ok(ElementSpan {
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
            return Err(EliteError::InvalidXml(format!("unclosed <{name}> tag")));
        };
        let pos = cursor + lt_rel;
        if xml[pos..].starts_with("<!--") {
            let end = xml[pos..]
                .find("-->")
                .ok_or_else(|| EliteError::InvalidXml("unterminated XML comment".into()))?;
            cursor = pos + end + 3;
            continue;
        }
        if xml[pos..].starts_with("<?") {
            let end = xml[pos..]
                .find("?>")
                .ok_or_else(|| EliteError::InvalidXml("unterminated PI".into()))?;
            cursor = pos + end + 2;
            continue;
        }
        let next_end = find_tag_end(xml, pos + 1)
            .ok_or_else(|| EliteError::InvalidXml(format!("unterminated tag at byte {pos}")))?;
        let slice = &xml[pos..next_end];
        if slice.starts_with("</") {
            let close_name = slice[2..slice.len() - 1].trim();
            if close_name == name {
                depth -= 1;
                if depth == 0 {
                    return Ok(ElementSpan {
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

    Err(EliteError::InvalidXml(format!("unclosed <{name}> tag")))
}

fn direct_children(
    xml: &str,
    range_start: usize,
    range_end: usize,
) -> Result<Vec<ElementSpan>, EliteError> {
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

fn parse_root_header(xml: &str) -> Result<RootHeader, EliteError> {
    let mut pos = skip_ws_and_specials(xml, 0)?;
    while pos < xml.len() {
        if xml[pos..].starts_with("<Root") {
            let elem = parse_element_at(xml, pos)?;
            let open_tag = &xml[elem.full_start..elem.open_end];
            let preset_name = extract_attr(open_tag, "PresetName").unwrap_or_default();
            let major_version = extract_attr(open_tag, "MajorVersion")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(4);
            let minor_version = extract_attr(open_tag, "MinorVersion")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(2);
            return Ok(RootHeader {
                preset_name,
                major_version,
                minor_version,
                tag_start: elem.full_start,
                tag_end: elem.open_end,
                inner_start: elem.inner_start,
                close_start: elem.inner_end,
            });
        }
        if let Some(next_lt) = xml[pos + 1..].find('<') {
            pos = skip_ws_and_specials(xml, pos + 1 + next_lt)?;
        } else {
            break;
        }
    }
    Err(EliteError::MissingRoot)
}

fn parse_binding_slot(xml: &str, span: ElementSpan) -> Result<BindingSlot, EliteError> {
    let open_tag = &xml[span.full_start..span.open_end];
    let device = extract_attr(open_tag, "Device").unwrap_or_default();
    let key = extract_attr(open_tag, "Key").unwrap_or_default();
    let mut modifiers = Vec::new();
    let mut hold = None;

    if !span.self_closing {
        for child in direct_children(xml, span.inner_start, span.inner_end)? {
            let cname = &xml[child.name_start..child.name_end];
            let ctag = &xml[child.full_start..child.open_end];
            if cname == "Modifier" {
                modifiers.push(ModifierSlot {
                    device: extract_attr(ctag, "Device").unwrap_or_default(),
                    key: extract_attr(ctag, "Key").unwrap_or_default(),
                });
            } else if cname == "Hold" {
                hold =
                    extract_attr(ctag, "Value").map(|v| v == "1" || v.eq_ignore_ascii_case("true"));
            }
        }
    }

    Ok(BindingSlot {
        device,
        key,
        modifiers,
        hold,
    })
}

type ParsedBinds = (RootHeader, Option<String>, BTreeMap<String, ActionBindings>);

fn parse_all_actions(xml: &str) -> Result<ParsedBinds, EliteError> {
    let root = parse_root_header(xml)?;
    let mut keyboard_layout = None;
    let mut actions = BTreeMap::new();

    for child in direct_children(xml, root.inner_start, root.close_start)? {
        let name = &xml[child.name_start..child.name_end];
        if name == "KeyboardLayout" && !child.self_closing {
            let text = xml[child.inner_start..child.inner_end].trim();
            if !text.is_empty() {
                keyboard_layout = Some(text.to_string());
            }
            continue;
        }
        if child.self_closing {
            continue;
        }

        let sub = direct_children(xml, child.inner_start, child.inner_end)?;
        if sub.is_empty() {
            continue;
        }

        let mut bindings = ActionBindings::default();
        let mut is_action = false;
        for s in sub {
            let sname = &xml[s.name_start..s.name_end];
            let stag = &xml[s.full_start..s.open_end];
            match sname {
                "Primary" => {
                    is_action = true;
                    bindings.primary = Some(parse_binding_slot(xml, s)?);
                }
                "Secondary" => {
                    is_action = true;
                    bindings.secondary = Some(parse_binding_slot(xml, s)?);
                }
                "Binding" => {
                    is_action = true;
                    let dev = extract_attr(stag, "Device").unwrap_or_default();
                    let key = extract_attr(stag, "Key").unwrap_or_default();
                    bindings.axis_binding = Some((dev, key));
                }
                "ToggleOn" => {
                    bindings.toggle_on = extract_attr(stag, "Value")
                        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"));
                }
                _ => {}
            }
        }

        if is_action {
            actions.insert(name.to_string(), bindings);
        }
    }

    Ok((root, keyboard_layout, actions))
}

fn detect_line_indent(xml: &str, byte_pos: usize) -> String {
    let prefix = &xml[..byte_pos];
    let line_start = prefix.rfind('\n').map(|i| i + 1).unwrap_or(0);
    xml[line_start..byte_pos]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect()
}

fn format_primary_or_secondary(
    tag_name: &str,
    device: &str,
    key: &str,
    modifiers: &[String],
    hold: Option<bool>,
    indent: &str,
) -> String {
    let dev_esc = xml_escape_attr(device);
    let key_esc = xml_escape_attr(key);
    if modifiers.is_empty() && hold.is_none() {
        return format!("<{tag_name} Device=\"{dev_esc}\" Key=\"{key_esc}\" />");
    }

    let child_indent = format!("{indent}\t");
    let mut out = format!("<{tag_name} Device=\"{dev_esc}\" Key=\"{key_esc}\">\n");
    for m in modifiers {
        let m_esc = xml_escape_attr(m);
        out.push_str(&format!(
            "{child_indent}<Modifier Device=\"Keyboard\" Key=\"{m_esc}\" />\n"
        ));
    }
    if let Some(h) = hold {
        let h_val = if h { "1" } else { "0" };
        out.push_str(&format!("{child_indent}<Hold Value=\"{h_val}\" />\n"));
    }
    out.push_str(&format!("{indent}</{tag_name}>"));
    out
}

impl BindsDocument {
    /// Parsea un archivo `.binds` conservando el XML original íntegro.
    pub fn parse(xml: &str) -> Result<Self, EliteError> {
        let (root, keyboard_layout, actions) = parse_all_actions(xml)?;
        Ok(Self {
            raw_xml: xml.to_string(),
            preset_name: root.preset_name,
            major_version: root.major_version,
            minor_version: root.minor_version,
            keyboard_layout,
            actions,
        })
    }

    /// Carga y parsea un archivo `.binds` desde disco.
    pub fn load_from_file(path: impl AsRef<Path>) -> Result<Self, EliteError> {
        let path_ref = path.as_ref();
        let xml = fs::read_to_string(path_ref).map_err(|source| EliteError::Io {
            path: path_ref.to_path_buf(),
            source,
        })?;
        Self::parse(&xml)
    }

    /// Devuelve la plantilla oficial integrada (`X56DeckComplete.4.2.binds`).
    pub fn builtin_template() -> Result<Self, EliteError> {
        Self::parse(BUILTIN_TEMPLATE_BINDS)
    }

    /// Devuelve el XML actual con todos los parches aplicados.
    pub fn to_xml(&self) -> &str {
        &self.raw_xml
    }

    /// Nombre de archivo esperado para este preset (`<PresetName>.<Major>.<Minor>.binds`).
    pub fn expected_file_name(&self) -> String {
        let base = if self.preset_name.trim().is_empty() {
            "Custom"
        } else {
            self.preset_name.trim()
        };
        format!("{base}.{}.{}.binds", self.major_version, self.minor_version)
    }

    fn resync(&mut self) -> Result<(), EliteError> {
        let (root, keyboard_layout, actions) = parse_all_actions(&self.raw_xml)?;
        self.preset_name = root.preset_name;
        self.major_version = root.major_version;
        self.minor_version = root.minor_version;
        self.keyboard_layout = keyboard_layout;
        self.actions = actions;
        Ok(())
    }

    /// Actualiza el atributo `PresetName="..."` en `<Root ...>` sin alterar el resto del XML.
    pub fn set_preset_name(&mut self, name: &str) -> Result<(), EliteError> {
        let root = parse_root_header(&self.raw_xml)?;
        let open_tag = &self.raw_xml[root.tag_start..root.tag_end];
        let escaped = xml_escape_attr(name.trim());

        let new_open_tag = if let Some(idx) = open_tag.find("PresetName=") {
            let after_eq = &open_tag[idx + "PresetName=".len()..];
            if let Some(quote) = after_eq.chars().next().filter(|&c| c == '"' || c == '\'') {
                let val_start = idx + "PresetName=".len() + 1;
                if let Some(end_rel) = after_eq[1..].find(quote) {
                    let val_end = val_start + end_rel;
                    format!(
                        "{}{}{}",
                        &open_tag[..val_start],
                        escaped,
                        &open_tag[val_end..]
                    )
                } else {
                    open_tag.to_string()
                }
            } else {
                open_tag.to_string()
            }
        } else if let Some(gt_idx) = open_tag.rfind('>') {
            format!(
                "{} PresetName=\"{}\"{}",
                &open_tag[..gt_idx],
                escaped,
                &open_tag[gt_idx..]
            )
        } else {
            open_tag.to_string()
        };

        self.raw_xml
            .replace_range(root.tag_start..root.tag_end, &new_open_tag);
        self.resync()
    }

    /// Actualiza `<KeyboardLayout>...</KeyboardLayout>` o lo inserta tras `<Root ...>`.
    pub fn set_keyboard_layout(&mut self, layout: &str) -> Result<(), EliteError> {
        let root = parse_root_header(&self.raw_xml)?;
        let children = direct_children(&self.raw_xml, root.inner_start, root.close_start)?;
        if let Some(kl) = children
            .into_iter()
            .find(|c| &self.raw_xml[c.name_start..c.name_end] == "KeyboardLayout")
        {
            if kl.self_closing {
                let replacement = format!("<KeyboardLayout>{}</KeyboardLayout>", layout.trim());
                self.raw_xml
                    .replace_range(kl.full_start..kl.full_end, &replacement);
            } else {
                self.raw_xml
                    .replace_range(kl.inner_start..kl.inner_end, layout.trim());
            }
        } else {
            let insertion = format!("\n\t<KeyboardLayout>{}</KeyboardLayout>", layout.trim());
            self.raw_xml.insert_str(root.inner_start, &insertion);
        }
        self.resync()
    }

    /// Parchea el slot `<Primary>` de una acción con un acorde de teclado de Elite Dangerous.
    /// Si la acción no existe, la crea antes de `</Root>`. Preserva `<Secondary>`, `<ToggleOn>`
    /// y cualquier etiqueta `<Hold Value="..." />` preexistente en `<Primary>`.
    pub fn set_action_primary_keyboard(
        &mut self,
        action: &str,
        chord: &EdKeyChord,
    ) -> Result<(), EliteError> {
        let root = parse_root_header(&self.raw_xml)?;
        let children = direct_children(&self.raw_xml, root.inner_start, root.close_start)?;

        if let Some(action_span) = children
            .into_iter()
            .find(|c| &self.raw_xml[c.name_start..c.name_end] == action)
        {
            if !action_span.self_closing {
                let sub = direct_children(
                    &self.raw_xml,
                    action_span.inner_start,
                    action_span.inner_end,
                )?;
                if let Some(primary_span) = sub
                    .into_iter()
                    .find(|s| &self.raw_xml[s.name_start..s.name_end] == "Primary")
                {
                    let existing_hold = parse_binding_slot(&self.raw_xml, primary_span)?.hold;
                    let indent = detect_line_indent(&self.raw_xml, primary_span.full_start);
                    let replacement = format_primary_or_secondary(
                        "Primary",
                        "Keyboard",
                        &chord.key,
                        &chord.modifiers,
                        existing_hold,
                        &indent,
                    );
                    self.raw_xml.replace_range(
                        primary_span.full_start..primary_span.full_end,
                        &replacement,
                    );
                    return self.resync();
                }

                let child_indent = format!(
                    "{}\t",
                    detect_line_indent(&self.raw_xml, action_span.full_start)
                );
                let primary_xml = format_primary_or_secondary(
                    "Primary",
                    "Keyboard",
                    &chord.key,
                    &chord.modifiers,
                    None,
                    &child_indent,
                );
                self.raw_xml.insert_str(
                    action_span.inner_start,
                    &format!("\n{child_indent}{primary_xml}"),
                );
                return self.resync();
            }

            let indent = detect_line_indent(&self.raw_xml, action_span.full_start);
            let child_indent = format!("{indent}\t");
            let primary_xml = format_primary_or_secondary(
                "Primary",
                "Keyboard",
                &chord.key,
                &chord.modifiers,
                None,
                &child_indent,
            );
            let replacement = format!(
                "<{action}>\n{child_indent}{primary_xml}\n{child_indent}<Secondary Device=\"{{NoDevice}}\" Key=\"\" />\n{indent}</{action}>"
            );
            self.raw_xml
                .replace_range(action_span.full_start..action_span.full_end, &replacement);
            return self.resync();
        }

        let primary_xml = format_primary_or_secondary(
            "Primary",
            "Keyboard",
            &chord.key,
            &chord.modifiers,
            None,
            "\t\t",
        );
        let new_block = format!(
            "\t<{action}>\n\t\t{primary_xml}\n\t\t<Secondary Device=\"{{NoDevice}}\" Key=\"\" />\n\t</{action}>\n"
        );
        self.raw_xml.insert_str(root.close_start, &new_block);
        self.resync()
    }

    /// Limpia `<Primary>` (`is_primary = true`) o `<Secondary>` (`false`) dejándolo en `{NoDevice}`.
    pub fn clear_action_slot(
        &mut self,
        action: &str,
        is_primary: bool,
    ) -> Result<bool, EliteError> {
        let root = parse_root_header(&self.raw_xml)?;
        let children = direct_children(&self.raw_xml, root.inner_start, root.close_start)?;
        let Some(action_span) = children
            .into_iter()
            .find(|c| &self.raw_xml[c.name_start..c.name_end] == action && !c.self_closing)
        else {
            return Ok(false);
        };

        let slot_name = if is_primary { "Primary" } else { "Secondary" };
        let sub = direct_children(
            &self.raw_xml,
            action_span.inner_start,
            action_span.inner_end,
        )?;
        let Some(slot_span) = sub
            .into_iter()
            .find(|s| &self.raw_xml[s.name_start..s.name_end] == slot_name)
        else {
            return Ok(false);
        };

        let replacement = format!("<{slot_name} Device=\"{{NoDevice}}\" Key=\"\" />");
        self.raw_xml
            .replace_range(slot_span.full_start..slot_span.full_end, &replacement);
        self.resync()?;
        Ok(true)
    }
}

// ---------------------------------------------------------------------------
// Auditoría de conflictos y cobertura (TOML ↔ .binds)
// ---------------------------------------------------------------------------

/// Conflicto de doble disparo entre Interfaz 0 (`.binds`) y `uinput` (`.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Interface0Conflict {
    pub button_id: String,
    pub modes: Vec<ModeSlot>,
    pub ed_actions: Vec<String>,
}

/// Tecla o acorde de macro presente en el perfil TOML sin correspondencia en `.binds`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingKeyIssue {
    pub mode: ModeSlot,
    pub button_id: String,
    pub cell_name: String,
    pub keys_display: String,
    pub from_macro_step: bool,
}

/// Divergencia entre la tecla definida en `CommandCell` y el XML de su `ed_action`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionMismatch {
    pub mode: ModeSlot,
    pub button_id: String,
    pub ed_action: String,
    pub toml_keys: String,
    pub binds_keys: String,
}

/// Botón físico dejado libre en `uinput` para operar nativamente por Interfaz 0.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeHoldInfo {
    pub button_id: String,
    pub ed_actions: Vec<String>,
}

/// Vínculo detectado o explícito entre una celda TOML y acciones XML de Elite Dangerous.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CellActionLink {
    pub mode: ModeSlot,
    pub button_id: String,
    pub cell_name: String,
    pub keys_display: String,
    pub ed_actions: Vec<String>,
    pub explicit: bool,
}

/// Resultado completo de la auditoría entre un `FullProfile` y un `BindsDocument`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct EliteAuditReport {
    pub preset_name: String,
    pub keyboard_layout: Option<String>,
    pub total_cells_checked: usize,
    pub matched_cells: usize,
    pub explicit_ed_actions_count: usize,
    pub interface0_conflicts: Vec<Interface0Conflict>,
    pub missing_keys: Vec<MissingKeyIssue>,
    pub mismatched_ed_actions: Vec<ActionMismatch>,
    pub native_hold_buttons: Vec<NativeHoldInfo>,
    pub linked_cells: Vec<CellActionLink>,
}

impl EliteAuditReport {
    /// Devuelve `true` cuando no hay conflictos de Interfaz 0, teclas faltantes ni desajustes.
    pub fn is_clean(&self) -> bool {
        self.interface0_conflicts.is_empty()
            && self.missing_keys.is_empty()
            && self.mismatched_ed_actions.is_empty()
    }
}

fn build_keyboard_chord_index(binds: &BindsDocument) -> BTreeMap<EdKeyChord, Vec<String>> {
    let mut index: BTreeMap<EdKeyChord, Vec<String>> = BTreeMap::new();
    for (action_name, binding) in &binds.actions {
        for slot in [&binding.primary, &binding.secondary].into_iter().flatten() {
            if let Some(chord) = slot.as_keyboard_chord() {
                let entry = index.entry(chord).or_default();
                if !entry.contains(action_name) {
                    entry.push(action_name.clone());
                }
            }
        }
    }
    index
}

fn slot_matches_chord(binding: &ActionBindings, chord: &EdKeyChord) -> bool {
    [&binding.primary, &binding.secondary]
        .into_iter()
        .flatten()
        .any(|slot| slot.as_keyboard_chord().as_ref() == Some(chord))
}

fn describe_keyboard_binding(binding: &ActionBindings) -> String {
    let mut parts = Vec::new();
    if let Some(p) = binding
        .primary
        .as_ref()
        .and_then(BindingSlot::as_keyboard_chord)
    {
        parts.push(p.display_string());
    }
    if let Some(s) = binding
        .secondary
        .as_ref()
        .and_then(BindingSlot::as_keyboard_chord)
    {
        parts.push(s.display_string());
    }
    if parts.is_empty() {
        "{unassigned}".to_string()
    } else {
        parts.join(" / ")
    }
}

/// Audita un perfil TOML frente a un `.binds` de Elite Dangerous.
pub fn audit_profile_against_binds(
    profile: &FullProfile,
    binds: &BindsDocument,
) -> EliteAuditReport {
    let mut report = EliteAuditReport {
        preset_name: binds.preset_name.clone(),
        keyboard_layout: binds.keyboard_layout.clone(),
        ..EliteAuditReport::default()
    };

    let chord_index = build_keyboard_chord_index(binds);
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

                let cell_actions = cell.actions_for_game(ELITE_GAME_SLUG);
                if !cell_actions.is_empty() {
                    report.explicit_ed_actions_count += 1;
                }

                if cell.is_sequence() {
                    let mut all_steps_found = true;
                    for step in cell.effective_steps() {
                        match EdKeyChord::from_x56_keys(&step.keys) {
                            Ok(chord) => {
                                if !chord_index.contains_key(&chord) {
                                    all_steps_found = false;
                                    report.missing_keys.push(MissingKeyIssue {
                                        mode,
                                        button_id: button_id.clone(),
                                        cell_name: cell.name.clone(),
                                        keys_display: step.keys_display(),
                                        from_macro_step: true,
                                    });
                                }
                            }
                            Err(_) => {
                                all_steps_found = false;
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
                    if all_steps_found {
                        report.matched_cells += 1;
                    }
                    continue;
                }

                let Ok(chord) = EdKeyChord::from_x56_keys(&cell.keys) else {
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
                    for ed_action in &cell_actions {
                        match binds.actions.get(ed_action) {
                            Some(action_binding) if slot_matches_chord(action_binding, &chord) => {}
                            Some(action_binding) => {
                                all_match = false;
                                report.mismatched_ed_actions.push(ActionMismatch {
                                    mode,
                                    button_id: button_id.clone(),
                                    ed_action: ed_action.clone(),
                                    toml_keys: chord.display_string(),
                                    binds_keys: describe_keyboard_binding(action_binding),
                                });
                            }
                            None => {
                                all_match = false;
                                report.mismatched_ed_actions.push(ActionMismatch {
                                    mode,
                                    button_id: button_id.clone(),
                                    ed_action: ed_action.clone(),
                                    toml_keys: chord.display_string(),
                                    binds_keys: "{missing action}".to_string(),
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
                        ed_actions: cell_actions,
                        explicit: true,
                    });
                } else if let Some(matched_actions) = chord_index.get(&chord) {
                    report.matched_cells += 1;
                    report.linked_cells.push(CellActionLink {
                        mode,
                        button_id: button_id.clone(),
                        cell_name: cell.name.clone(),
                        keys_display: cell.keys_display(),
                        ed_actions: matched_actions.clone(),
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
    for (action_name, binding) in &binds.actions {
        for slot in [&binding.primary, &binding.secondary].into_iter().flatten() {
            if let Some(btn_id) = slot.as_x56_button_id() {
                let entry = joy_actions_by_btn.entry(btn_id).or_default();
                if !entry.contains(action_name) {
                    entry.push(action_name.clone());
                }
            }
        }
    }

    for (button_id, ed_actions) in joy_actions_by_btn {
        if let Some(modes) = uinput_buttons.get(&button_id) {
            report.interface0_conflicts.push(Interface0Conflict {
                button_id,
                modes: modes.clone(),
                ed_actions,
            });
        } else {
            report.native_hold_buttons.push(NativeHoldInfo {
                button_id,
                ed_actions,
            });
        }
    }

    report
}

// ---------------------------------------------------------------------------
// Importación y vinculación (.binds -> TOML)
// ---------------------------------------------------------------------------

/// Estrategia de importación o vinculación desde un `.binds` hacia un perfil TOML.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportMode {
    /// Mantiene la estructura del perfil actual y rellena `ed_actions` (y opcionalmente sincroniza teclas).
    LinkExisting { sync_keys_from_binds: bool },
    /// Importa botones del X56 detectados en `.binds` hacia un modo concreto (`M1`/`M2`/`S1`).
    ImportToMode {
        target_mode: ModeSlot,
        overwrite: bool,
    },
}

/// Resumen de la operación de importación / vinculación `.binds` -> TOML.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct EliteImportReport {
    pub cells_linked: usize,
    pub cells_keys_synced: usize,
    pub cells_imported: usize,
    pub cells_skipped: usize,
    pub native_holds_preserved: Vec<String>,
    pub unassigned_keyboard_actions: Vec<(String, Vec<String>)>,
}

/// Vincula o importa asignaciones de un [`BindsDocument`] dentro de un [`FullProfile`].
pub fn import_binds_into_profile(
    profile: &mut FullProfile,
    binds: &BindsDocument,
    mode: ImportMode,
) -> Result<EliteImportReport, EliteError> {
    let mut report = EliteImportReport::default();
    let chord_index = build_keyboard_chord_index(binds);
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
                    let current_actions = cell.actions_for_game(ELITE_GAME_SLUG);
                    if sync_keys_from_binds && !current_actions.is_empty() {
                        if let Some(first_action) = current_actions.first() {
                            if let Some(action_bind) = binds.actions.get(first_action) {
                                let chord = action_bind
                                    .primary
                                    .as_ref()
                                    .and_then(BindingSlot::as_keyboard_chord)
                                    .or_else(|| {
                                        action_bind
                                            .secondary
                                            .as_ref()
                                            .and_then(BindingSlot::as_keyboard_chord)
                                    });
                                if let Some(c) = chord {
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
                        if let Ok(chord) = EdKeyChord::from_x56_keys(&cell.keys) {
                            if let Some(actions) = chord_index.get(&chord) {
                                cell.set_actions_for_game(ELITE_GAME_SLUG, actions.clone());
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
            for (action_name, binding) in &binds.actions {
                for s in [&binding.primary, &binding.secondary].into_iter().flatten() {
                    if let Some(btn_id) = s.as_x56_button_id() {
                        let list = joy_to_actions.entry(btn_id).or_default();
                        if !list.contains(action_name) {
                            list.push(action_name.clone());
                        }
                    }
                }
            }

            let target_bindings = prog.bindings_for_mut(target_mode);
            for (button_id, actions) in joy_to_actions {
                let mut found_chord: Option<EdKeyChord> = None;
                for act in &actions {
                    if let Some(ab) = binds.actions.get(act) {
                        found_chord = ab
                            .primary
                            .as_ref()
                            .and_then(BindingSlot::as_keyboard_chord)
                            .or_else(|| {
                                ab.secondary
                                    .as_ref()
                                    .and_then(BindingSlot::as_keyboard_chord)
                            });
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
                new_cell.set_actions_for_game(ELITE_GAME_SLUG, actions);
                target_bindings.cells.insert(button_id, new_cell);
                report.cells_imported += 1;
            }
        }
    }

    let assigned_chords: BTreeSet<EdKeyChord> = ModeSlot::ALL
        .into_iter()
        .flat_map(|m| prog.bindings_for(m).cells.values())
        .filter(|c| c.is_assigned() && !c.is_sequence())
        .filter_map(|c| EdKeyChord::from_x56_keys(&c.keys).ok())
        .collect();

    for (action_name, binding) in &binds.actions {
        if let Some(chord) = binding
            .primary
            .as_ref()
            .and_then(BindingSlot::as_keyboard_chord)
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

// ---------------------------------------------------------------------------
// Exportación e inyección (TOML -> .binds)
// ---------------------------------------------------------------------------

/// Opciones de exportación e instalación de un `.binds` generado desde un perfil TOML.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EliteExportOptions {
    pub preset_name: Option<String>,
    pub keyboard_layout: Option<String>,
    pub strip_conflicting_interface0: bool,
    pub activate_start_preset: bool,
    pub create_backup: bool,
}

impl Default for EliteExportOptions {
    fn default() -> Self {
        Self {
            preset_name: None,
            keyboard_layout: None,
            strip_conflicting_interface0: true,
            activate_start_preset: false,
            create_backup: true,
        }
    }
}

/// Resumen de la exportación / inyección a `.binds`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct EliteExportReport {
    pub preset_name: String,
    pub output_path: Option<PathBuf>,
    pub backup_path: Option<PathBuf>,
    pub start_preset_updated: bool,
    pub start_preset_backup: Option<PathBuf>,
    pub actions_updated: Vec<String>,
    pub conflicts_stripped: Vec<(String, String)>,
    pub unlinked_cells: Vec<(ModeSlot, String)>,
}

/// Genera un [`BindsDocument`] parcheado a partir de un [`FullProfile`] y una plantilla `.binds`.
pub fn export_profile_to_binds(
    profile: &FullProfile,
    template: &BindsDocument,
    opts: &EliteExportOptions,
) -> Result<(BindsDocument, EliteExportReport), EliteError> {
    let mut doc = template.clone();
    let target_preset = opts
        .preset_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if template.preset_name.trim().is_empty() {
                "X56DeckCustom"
            } else {
                template.preset_name.trim()
            }
        })
        .to_string();

    doc.set_preset_name(&target_preset)?;
    if let Some(layout) = opts
        .keyboard_layout
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        doc.set_keyboard_layout(layout)?;
    }

    let mut report = EliteExportReport {
        preset_name: doc.preset_name.clone(),
        ..EliteExportReport::default()
    };

    let mut uinput_buttons = HashSet::new();
    if let Some(prog) = &profile.programming {
        for mode in ModeSlot::ALL {
            let bindings = prog.bindings_for(mode);
            for (button_id, cell) in &bindings.cells {
                if !cell.is_assigned() {
                    continue;
                }
                uinput_buttons.insert(button_id.clone());

                let cell_actions = cell.actions_for_game(ELITE_GAME_SLUG);
                if cell_actions.is_empty() {
                    if !cell.is_sequence() {
                        report.unlinked_cells.push((mode, button_id.clone()));
                    }
                    continue;
                }

                if cell.is_sequence() {
                    continue;
                }

                let chord = EdKeyChord::from_x56_keys(&cell.keys)?;
                for action in &cell_actions {
                    doc.set_action_primary_keyboard(action, &chord)?;
                    if !report.actions_updated.contains(action) {
                        report.actions_updated.push(action.clone());
                    }
                }
            }
        }
    }

    if opts.strip_conflicting_interface0 && !uinput_buttons.is_empty() {
        let mut to_clear: Vec<(String, bool, String)> = Vec::new();
        for (action_name, binding) in &doc.actions {
            if let Some(p) = &binding.primary {
                if let Some(btn_id) = p.as_x56_button_id() {
                    if uinput_buttons.contains(&btn_id) {
                        to_clear.push((action_name.clone(), true, btn_id));
                    }
                }
            }
            if let Some(s) = &binding.secondary {
                if let Some(btn_id) = s.as_x56_button_id() {
                    if uinput_buttons.contains(&btn_id) {
                        to_clear.push((action_name.clone(), false, btn_id));
                    }
                }
            }
        }

        for (action_name, is_primary, btn_id) in to_clear {
            if doc.clear_action_slot(&action_name, is_primary)? {
                report.conflicts_stripped.push((action_name, btn_id));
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

fn backup_file_if_exists(path: &Path) -> Result<Option<PathBuf>, EliteError> {
    if !path.is_file() {
        return Ok(None);
    }
    let ts = unix_timestamp_secs();
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("backup");
    let bak_path = path.with_file_name(format!("{file_name}.bak.{ts}"));
    fs::copy(path, &bak_path).map_err(|source| EliteError::Io {
        path: bak_path.clone(),
        source,
    })?;
    Ok(Some(bak_path))
}

/// Escribe un [`BindsDocument`] en el directorio `Options/Bindings` de Elite Dangerous,
/// creando respaldos opcionales y actualizando `StartPreset.4.start` si se solicita.
pub fn install_binds_to_dir(
    doc: &BindsDocument,
    dir: &Path,
    opts: &EliteExportOptions,
    report: &mut EliteExportReport,
) -> Result<PathBuf, EliteError> {
    fs::create_dir_all(dir).map_err(|source| EliteError::Io {
        path: dir.to_path_buf(),
        source,
    })?;

    let target_path = dir.join(doc.expected_file_name());
    if opts.create_backup {
        report.backup_path = backup_file_if_exists(&target_path)?;
    }

    fs::write(&target_path, doc.to_xml()).map_err(|source| EliteError::Io {
        path: target_path.clone(),
        source,
    })?;
    report.output_path = Some(target_path.clone());

    if opts.activate_start_preset {
        let start_file_name = if doc.major_version >= 4 {
            format!("StartPreset.{}.start", doc.major_version)
        } else {
            "StartPreset.start".to_string()
        };
        let start_path = dir.join(start_file_name);
        if opts.create_backup {
            report.start_preset_backup = backup_file_if_exists(&start_path)?;
        }
        let preset = doc.preset_name.trim();
        let start_content = format!("{preset}\n{preset}\n{preset}\n{preset}\n");
        fs::write(&start_path, start_content).map_err(|source| EliteError::Io {
            path: start_path,
            source,
        })?;
        report.start_preset_updated = true;
    }

    Ok(target_path)
}

// ---------------------------------------------------------------------------
// Adaptador GameAdapter para Elite Dangerous
// ---------------------------------------------------------------------------

/// Adaptador unificado [`GameAdapter`] para Elite Dangerous Odyssey (`.binds`).
pub struct EliteDangerousAdapter;

impl EliteDangerousAdapter {
    pub fn descriptor_static() -> GameDescriptor {
        GameDescriptor {
            id: GameId::EliteDangerous,
            slug: GameId::EliteDangerous.slug(),
            short_code: GameId::EliteDangerous.short_code(),
            name: GameId::EliteDangerous.display_name(),
            native_format: ".binds (XML)",
            platform_hint: "Steam / Proton (AppID 359320)",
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
                file_extensions: &["binds"],
            },
        }
    }

    fn resolve_binds_doc(file_path: Option<&Path>) -> Result<BindsDocument, GameError> {
        if let Some(path) = file_path {
            return Ok(BindsDocument::load_from_file(path)?);
        }
        for inst in detect_bindings_installations() {
            if let Some(active) = inst.resolve_active_binds_path() {
                return Ok(BindsDocument::load_from_file(&active)?);
            }
        }
        Ok(BindsDocument::builtin_template()?)
    }
}

impl GameAdapter for EliteDangerousAdapter {
    fn descriptor(&self) -> GameDescriptor {
        Self::descriptor_static()
    }

    fn detect(&self) -> Vec<GameInstallation> {
        detect_bindings_installations()
            .into_iter()
            .map(|inst| {
                let active_file = inst.resolve_active_binds_path();
                let files = inst
                    .binds_files
                    .into_iter()
                    .map(|bf| {
                        let is_active = active_file.as_ref() == Some(&bf.path);
                        GameBindingFile {
                            path: bf.path,
                            file_name: bf.file_name,
                            label: bf.preset_name,
                            version_label: Some(format!(
                                "v{}.{}",
                                bf.major_version, bf.minor_version
                            )),
                            is_active,
                        }
                    })
                    .collect();
                let warnings = inst.binding_errors_log.into_iter().collect();
                GameInstallation {
                    game: GameId::EliteDangerous,
                    config_dir: inst.bindings_dir,
                    runtime_tag: "Proton".to_string(),
                    active_file,
                    files,
                    sub_targets: Vec::new(),
                    warnings,
                }
            })
            .collect()
    }

    fn audit(
        &self,
        profile: &FullProfile,
        file_path: Option<&Path>,
    ) -> Result<GameAuditReport, GameError> {
        let doc = Self::resolve_binds_doc(file_path)?;
        let ed = audit_profile_against_binds(profile, &doc);
        Ok(GameAuditReport {
            game: GameId::EliteDangerous,
            preset_name: ed.preset_name,
            keyboard_layout: ed.keyboard_layout,
            total_cells_checked: ed.total_cells_checked,
            matched_cells: ed.matched_cells,
            explicit_actions_count: ed.explicit_ed_actions_count,
            interface0_conflicts: ed
                .interface0_conflicts
                .into_iter()
                .map(|c| GameInterface0Conflict {
                    button_id: c.button_id,
                    modes: c.modes,
                    actions: c.ed_actions,
                })
                .collect(),
            missing_keys: ed
                .missing_keys
                .into_iter()
                .map(|m| GameMissingKeyIssue {
                    mode: m.mode,
                    button_id: m.button_id,
                    cell_name: m.cell_name,
                    keys_display: m.keys_display,
                    from_macro_step: m.from_macro_step,
                })
                .collect(),
            mismatched_actions: ed
                .mismatched_ed_actions
                .into_iter()
                .map(|mm| GameActionMismatch {
                    mode: mm.mode,
                    button_id: mm.button_id,
                    action: mm.ed_action,
                    toml_keys: mm.toml_keys,
                    game_keys: mm.binds_keys,
                })
                .collect(),
            native_hold_buttons: ed
                .native_hold_buttons
                .into_iter()
                .map(|h| GameNativeHoldInfo {
                    button_id: h.button_id,
                    actions: h.ed_actions,
                })
                .collect(),
            linked_cells: ed
                .linked_cells
                .into_iter()
                .map(|l| GameCellActionLink {
                    mode: l.mode,
                    button_id: l.button_id,
                    cell_name: l.cell_name,
                    keys_display: l.keys_display,
                    actions: l.ed_actions,
                    explicit: l.explicit,
                })
                .collect(),
        })
    }

    fn import(
        &self,
        profile: &mut FullProfile,
        file_path: Option<&Path>,
        opts: &GameImportOptions,
    ) -> Result<GameImportReport, GameError> {
        let doc = Self::resolve_binds_doc(file_path)?;
        let rep = import_binds_into_profile(profile, &doc, opts.mode)?;
        if profile.target_game.is_none() {
            profile.target_game = Some(ELITE_GAME_SLUG.to_string());
        }
        Ok(GameImportReport {
            game: GameId::EliteDangerous,
            cells_linked: rep.cells_linked,
            cells_keys_synced: rep.cells_keys_synced,
            cells_imported: rep.cells_imported,
            cells_skipped: rep.cells_skipped,
            native_holds_preserved: rep.native_holds_preserved,
            unassigned_keyboard_actions: rep.unassigned_keyboard_actions,
        })
    }

    fn export_to_file(
        &self,
        profile: &FullProfile,
        template_path: Option<&Path>,
        output_path: &Path,
        opts: &GameExportOptions,
    ) -> Result<GameExportReport, GameError> {
        let template = Self::resolve_binds_doc(template_path)?;
        let ed_opts = EliteExportOptions {
            preset_name: opts.preset_name.clone(),
            keyboard_layout: opts.keyboard_layout.clone(),
            strip_conflicting_interface0: opts.strip_conflicting_interface0,
            activate_start_preset: opts.activate_preset,
            create_backup: opts.create_backup,
        };
        let (doc, mut rep) = export_profile_to_binds(profile, &template, &ed_opts)?;
        fs::write(output_path, doc.to_xml()).map_err(|source| EliteError::Io {
            path: output_path.to_path_buf(),
            source,
        })?;
        rep.output_path = Some(output_path.to_path_buf());
        Ok(GameExportReport {
            game: GameId::EliteDangerous,
            preset_name: rep.preset_name,
            output_path: rep.output_path,
            backup_path: rep.backup_path,
            preset_activated: rep.start_preset_updated,
            preset_backup: rep.start_preset_backup,
            actions_updated: rep.actions_updated,
            conflicts_stripped: rep.conflicts_stripped,
            unlinked_cells: rep.unlinked_cells,
        })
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
            detect_bindings_installations()
                .into_iter()
                .next()
                .map(|i| i.bindings_dir)
                .ok_or(GameError::ConfigDirNotFound(GameId::EliteDangerous))?
        };
        let template = Self::resolve_binds_doc(template_path)?;
        let ed_opts = EliteExportOptions {
            preset_name: opts.preset_name.clone(),
            keyboard_layout: opts.keyboard_layout.clone(),
            strip_conflicting_interface0: opts.strip_conflicting_interface0,
            activate_start_preset: opts.activate_preset,
            create_backup: opts.create_backup,
        };
        let (doc, mut rep) = export_profile_to_binds(profile, &template, &ed_opts)?;
        let _written = install_binds_to_dir(&doc, &dir, &ed_opts, &mut rep)?;
        Ok(GameExportReport {
            game: GameId::EliteDangerous,
            preset_name: rep.preset_name,
            output_path: rep.output_path,
            backup_path: rep.backup_path,
            preset_activated: rep.start_preset_updated,
            preset_backup: rep.start_preset_backup,
            actions_updated: rep.actions_updated,
            conflicts_stripped: rep.conflicts_stripped,
            unlinked_cells: rep.unlinked_cells,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buttons::is_valid_key_name;

    fn example_paths() -> (PathBuf, PathBuf) {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..");
        (
            root.join("examples/elite_dangerous_profile.toml"),
            root.join("examples/X56DeckComplete.4.2.binds"),
        )
    }

    #[test]
    fn parse_steam_library_folders_extracts_unique_libraries() {
        let vdf = r#"
"libraryfolders"
{
	"0"
	{
		"path"		"/home/angel/.local/share/Steam"
		"label"		""
	}
	"1"
	{
		"path"		"/mnt/steam1/SteamLibrary"
		"label"		"SSD"
	}
	"2"
	{
		"path"		"/mnt/steam1/SteamLibrary"
	}
}
"#;
        let libs = parse_steam_library_folders(vdf);
        assert_eq!(
            libs,
            vec![
                PathBuf::from("/home/angel/.local/share/Steam"),
                PathBuf::from("/mnt/steam1/SteamLibrary"),
            ]
        );
    }

    #[test]
    fn key_translation_roundtrips_and_validates_against_uinput() {
        let pairs = [
            ("LCtrl", "Key_LeftControl"),
            ("LShift", "Key_LeftShift"),
            ("LAlt", "Key_LeftAlt"),
            ("Space", "Key_Space"),
            ("Backspace", "Key_Backspace"),
            ("Up", "Key_UpArrow"),
            ("Down", "Key_DownArrow"),
            ("Left", "Key_LeftArrow"),
            ("Right", "Key_RightArrow"),
            ("PageUp", "Key_PageUp"),
            ("PageDown", "Key_PageDown"),
            ("KP0", "Key_Numpad_0"),
            ("KP6", "Key_Numpad_6"),
            ("=", "Key_Equals"),
            ("-", "Key_Minus"),
            ("F11", "Key_F11"),
        ];
        for (x56, ed) in pairs {
            assert_eq!(x56_key_to_ed_key(x56), Some(ed));
            let back = ed_key_to_x56_key(ed).expect("ed key maps back");
            assert!(
                is_valid_key_name(back),
                "key '{back}' must be valid for uinput"
            );
        }

        let chord = EdKeyChord::from_x56_keys(&["LAlt".into(), "LCtrl".into(), "Space".into()])
            .expect("chord builds");
        assert_eq!(chord.key, "Key_Space");
        assert_eq!(chord.modifiers, vec!["Key_LeftControl", "Key_LeftAlt"]);
        assert_eq!(chord.to_x56_keys(), vec!["LCtrl", "LAlt", "Space"]);
    }

    #[test]
    fn parses_example_binds_document_faithfully() {
        let (_, binds_path) = example_paths();
        let doc = BindsDocument::load_from_file(&binds_path).expect("example .binds parses");
        assert_eq!(doc.preset_name, "X56DeckComplete");
        assert_eq!(doc.major_version, 4);
        assert_eq!(doc.minor_version, 2);
        assert_eq!(doc.keyboard_layout.as_deref(), Some("es-ES"));

        let fire = doc.actions.get("PrimaryFire").expect("PrimaryFire present");
        let p = fire.primary.as_ref().expect("Primary slot");
        assert_eq!(p.device, "SaitekX56Joystick");
        assert_eq!(p.key, "Joy_1");
        assert_eq!(p.as_x56_button_id().as_deref(), Some("stick_trigger"));

        let cam = doc
            .actions
            .get("PhotoCameraToggle")
            .expect("PhotoCameraToggle present");
        let chord = cam
            .primary
            .as_ref()
            .and_then(BindingSlot::as_keyboard_chord)
            .expect("keyboard chord");
        assert_eq!(chord.key, "Key_Space");
        assert_eq!(chord.modifiers, vec!["Key_LeftControl", "Key_LeftAlt"]);

        let wheel = doc
            .actions
            .get("HumanoidItemWheelButton")
            .expect("HumanoidItemWheelButton present");
        assert_eq!(wheel.primary.as_ref().and_then(|s| s.hold), Some(true));
        assert_eq!(wheel.toggle_on, Some(false));
    }

    #[test]
    fn example_elite_profile_audits_clean_against_example_binds() {
        let (toml_path, binds_path) = example_paths();
        let profile = FullProfile::load_from_file(&toml_path).expect("example toml parses");
        let binds = BindsDocument::load_from_file(&binds_path).expect("example binds parses");

        let report = audit_profile_against_binds(&profile, &binds);
        assert!(
            report.interface0_conflicts.is_empty(),
            "unexpected Interface 0 conflicts: {:?}",
            report.interface0_conflicts
        );
        assert!(
            report.missing_keys.is_empty(),
            "unexpected missing keys: {:?}",
            report.missing_keys
        );
        assert!(report.mismatched_ed_actions.is_empty());
        assert!(report.is_clean());

        let hold_ids: BTreeSet<&str> = report
            .native_hold_buttons
            .iter()
            .map(|h| h.button_id.as_str())
            .collect();
        assert_eq!(
            hold_ids,
            BTreeSet::from(["stick_btn_a", "stick_trigger", "thr_btn_e"])
        );
    }

    #[test]
    fn detects_and_strips_interface0_conflicts_on_export() {
        let mut prof = FullProfile::new("Conflict Test");
        let prog = prof.programming.get_or_insert_with(Default::default);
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

        let template = BindsDocument::builtin_template().expect("builtin template");
        let audit_before = audit_profile_against_binds(&prof, &template);
        assert!(audit_before
            .interface0_conflicts
            .iter()
            .any(|c| c.button_id == "stick_trigger"));

        let opts = EliteExportOptions {
            preset_name: Some("NoConflictTest".into()),
            strip_conflicting_interface0: true,
            ..EliteExportOptions::default()
        };
        let (patched, export_report) =
            export_profile_to_binds(&prof, &template, &opts).expect("export succeeds");
        assert!(!export_report.conflicts_stripped.is_empty());

        let audit_after = audit_profile_against_binds(&prof, &patched);
        assert!(audit_after.interface0_conflicts.is_empty());
    }

    #[test]
    fn link_edit_export_and_reaudit_preserves_xml_structure() {
        let (toml_path, _) = example_paths();
        let mut prof = FullProfile::load_from_file(&toml_path).expect("example toml parses");
        let template = BindsDocument::builtin_template().expect("builtin template");

        let import_rep = import_binds_into_profile(
            &mut prof,
            &template,
            ImportMode::LinkExisting {
                sync_keys_from_binds: false,
            },
        )
        .expect("link succeeds");
        assert!(import_rep.cells_linked > 20);

        // Cambia una tecla en el TOML vinculado (p. ej. Tren de aterrizaje L -> LCtrl+G)
        let prog = prof.programming.as_mut().expect("programming present");
        let mut updated_modes = 0;
        for slot in ModeSlot::ALL {
            if let Some(cell) = prog.bindings_for_mut(slot).cells.get_mut("thr_sw_3") {
                assert!(cell
                    .actions_for_game(ELITE_GAME_SLUG)
                    .contains(&"LandingGearToggle".to_string()));
                cell.keys = vec!["LCtrl".into(), "G".into()];
                updated_modes += 1;
            }
        }
        assert_eq!(updated_modes, 3);

        let pre_audit = audit_profile_against_binds(&prof, &template);
        assert!(pre_audit
            .mismatched_ed_actions
            .iter()
            .any(|m| m.ed_action == "LandingGearToggle"));

        let opts = EliteExportOptions {
            preset_name: Some("X56Patched".into()),
            keyboard_layout: Some("en-US".into()),
            strip_conflicting_interface0: true,
            activate_start_preset: false,
            create_backup: false,
        };
        let (exported, exp_report) =
            export_profile_to_binds(&prof, &template, &opts).expect("export succeeds");
        assert_eq!(exported.preset_name, "X56Patched");
        assert_eq!(exported.keyboard_layout.as_deref(), Some("en-US"));
        assert!(exp_report
            .actions_updated
            .contains(&"LandingGearToggle".to_string()));

        // Verifica que XML intacto se preserva (<Hold Value="1" /> en HumanoidItemWheelButton)
        let reparsed = BindsDocument::parse(exported.to_xml()).expect("re-parse exported XML");
        let gear = reparsed
            .actions
            .get("LandingGearToggle")
            .expect("LandingGearToggle exists");
        let gear_chord = gear
            .primary
            .as_ref()
            .and_then(BindingSlot::as_keyboard_chord)
            .expect("LandingGearToggle keyboard chord");
        assert_eq!(gear_chord.key, "Key_G");
        assert_eq!(gear_chord.modifiers, vec!["Key_LeftControl"]);

        let wheel = reparsed
            .actions
            .get("HumanoidItemWheelButton")
            .expect("HumanoidItemWheelButton preserved");
        assert_eq!(wheel.primary.as_ref().and_then(|s| s.hold), Some(true));
        assert_eq!(wheel.toggle_on, Some(false));

        // El re-auditoría ya no reporta desajuste en LandingGearToggle
        let post_audit = audit_profile_against_binds(&prof, &reparsed);
        assert!(!post_audit
            .mismatched_ed_actions
            .iter()
            .any(|m| m.ed_action == "LandingGearToggle"));
    }

    #[test]
    fn install_binds_to_dir_writes_backup_and_start_preset() {
        let unique = format!(
            "x56linux_elite_test_{}_{}",
            std::process::id(),
            unix_timestamp_secs()
        );
        let temp_dir = std::env::temp_dir().join(unique);
        fs::create_dir_all(&temp_dir).unwrap();

        let mut doc = BindsDocument::builtin_template().unwrap();
        doc.set_preset_name("X56InstallTest").unwrap();

        let start_path = temp_dir.join("StartPreset.4.start");
        fs::write(&start_path, "OldPreset\nOldPreset\nOldPreset\nOldPreset\n").unwrap();

        let existing_binds = temp_dir.join("X56InstallTest.4.2.binds");
        fs::write(&existing_binds, "<Root PresetName=\"X56InstallTest\" />\n").unwrap();

        let opts = EliteExportOptions {
            preset_name: Some("X56InstallTest".into()),
            activate_start_preset: true,
            create_backup: true,
            ..EliteExportOptions::default()
        };
        let mut report = EliteExportReport::default();
        let written = install_binds_to_dir(&doc, &temp_dir, &opts, &mut report).unwrap();
        assert_eq!(written, existing_binds);
        assert!(report.backup_path.as_ref().is_some_and(|p| p.is_file()));
        assert!(report.start_preset_updated);
        assert!(report
            .start_preset_backup
            .as_ref()
            .is_some_and(|p| p.is_file()));

        let start_content = fs::read_to_string(&start_path).unwrap();
        assert_eq!(
            start_content,
            "X56InstallTest\nX56InstallTest\nX56InstallTest\nX56InstallTest\n"
        );

        let inst = inspect_bindings_dir(&temp_dir).unwrap();
        assert_eq!(inst.resolve_active_binds_path(), Some(existing_binds));

        let _ = fs::remove_dir_all(&temp_dir);
    }
}
