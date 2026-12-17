//! Integración con Elite Dangerous (Odyssey 4.2): autodetección de carpetas Steam/Proton,
//! parser y parcheador XML sin pérdidas para archivos `.binds`, auditoría de conflictos con
//! Interfaz 0, importación/vinculación hacia perfiles TOML y exportación/inyección con respaldo.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use x56_hid::DeviceKind;

use crate::buttons::{catalog_for_device, BindingMode, CommandCell, ModeSlot, NativeBindingError};
use crate::profile::FullProfile;

use super::common;
use super::xml::{self, ElementSpan};
use super::{
    ActionCatalog, ActionItem, ActionMismatch as GameActionMismatch,
    CellActionLink as GameCellActionLink, GameAdapter, GameAuditReport, GameBindingFile,
    GameCapabilities, GameDescriptor, GameError, GameExportOptions, GameExportReport, GameId,
    GameImportOptions, GameImportReport, GameInstallation,
    Interface0Conflict as GameInterface0Conflict, MissingKeyIssue as GameMissingKeyIssue,
    NativeHoldInfo as GameNativeHoldInfo,
};

const ELITE_GAME_SLUG: &str = "elite_dangerous";

/// Plantilla `.binds` integrada de Elite Dangerous Odyssey 4.2 sincronizada con `X56DeckComplete`.
pub const BUILTIN_TEMPLATE_BINDS: &str =
    include_str!("../../../../examples/X56DeckComplete.4.2.binds");

pub(crate) const ED_STEAM_APP_ID: &str = "359320";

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
    /// Botón nativo con acciones ausentes o divergentes entre modos.
    NativeBinding(NativeBindingError),
    /// Botón nativo sin mapeo conocido a `Device`/`Key` de joystick de Elite Dangerous.
    NativeBindingUnsupportedButton { button_id: String },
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
            Self::NativeBinding(err) => write!(f, "{err}"),
            Self::NativeBindingUnsupportedButton { button_id } => write!(
                f,
                "button '{button_id}' has no known Elite Dangerous joystick binding"
            ),
        }
    }
}

impl std::error::Error for EliteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::NativeBinding(err) => Some(err),
            _ => None,
        }
    }
}

impl From<NativeBindingError> for EliteError {
    fn from(err: NativeBindingError) -> Self {
        Self::NativeBinding(err)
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

pub use crate::games::common::parse_steam_library_folders;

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

fn detect_bindings_installations_with_tags() -> Vec<(EliteInstallation, String)> {
    let mut candidate_dirs: Vec<(PathBuf, String)> = Vec::new();

    if let Ok(env_dir) = std::env::var("X56_ED_BINDINGS_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            candidate_dirs.push((PathBuf::from(trimmed), "Custom".to_string()));
        }
    }

    for lib in common::steam_library_roots() {
        candidate_dirs.push((proton_bindings_dir_for_library(&lib), "Proton".to_string()));
    }

    let mut installations = Vec::new();
    for (dir, runtime_tag) in common::dedup_canonical_dirs(candidate_dirs) {
        if let Ok(inst) = inspect_bindings_dir(&dir) {
            installations.push((inst, runtime_tag));
        }
    }

    installations
}

/// Detecta automáticamente carpetas `Options/Bindings` de Elite Dangerous (Proton / env var).
pub fn detect_bindings_installations() -> Vec<EliteInstallation> {
    detect_bindings_installations_with_tags()
        .into_iter()
        .map(|(inst, _)| inst)
        .collect()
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
        || trimmed.eq_ignore_ascii_case("046DC22B")
    {
        Some(DeviceKind::Stick)
    } else if trimmed.eq_ignore_ascii_case("SaitekX56Throttle")
        || trimmed.eq_ignore_ascii_case("0738A221")
        || trimmed.eq_ignore_ascii_case("06A3A221")
        || trimmed.eq_ignore_ascii_case("046DC22A")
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

    let target_index: u8 = match trimmed_key {
        "Joy_POV1Up" => 100,
        "Joy_POV1Right" => 101,
        "Joy_POV1Down" => 102,
        "Joy_POV1Left" => 103,
        _ => {
            let num_str = trimmed_key.strip_prefix("Joy_")?;
            let n: u8 = num_str.parse().ok()?;
            let idx = n.checked_sub(1)?;
            if idx >= 100 {
                return None;
            }
            idx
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
    /// Devuelve el acorde de teclado normalizado si este slot apunta a `Keyboard` y todos sus
    /// `<Modifier>` (si los hubiera) son también de `Keyboard`.
    pub fn as_keyboard_chord(&self) -> Option<EdKeyChord> {
        if !self.device.eq_ignore_ascii_case("Keyboard") || self.key.is_empty() {
            return None;
        }
        if self
            .modifiers
            .iter()
            .any(|m| !m.device.eq_ignore_ascii_case("Keyboard"))
        {
            return None;
        }
        let mods = self
            .modifiers
            .iter()
            .filter(|m| !m.key.is_empty())
            .map(|m| m.key.clone())
            .collect();
        Some(EdKeyChord::normalized(self.key.clone(), mods))
    }

    fn direct_x56_button_id(&self) -> Option<String> {
        ed_joy_key_to_button_id(&self.device, &self.key)
    }

    /// Devuelve todos los `button_id` del X56 referenciados por este slot (propio o `<Modifier>`).
    pub fn x56_button_ids(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(btn) = self.direct_x56_button_id() {
            out.push(btn);
        }
        for m in &self.modifiers {
            if let Some(btn) = ed_joy_key_to_button_id(&m.device, &m.key) {
                if !out.contains(&btn) {
                    out.push(btn);
                }
            }
        }
        out
    }

    /// Devuelve el `button_id` de `x56-core` si este slot (o alguno de sus `<Modifier>`)
    /// apunta a un botón físico del X56.
    pub fn as_x56_button_id(&self) -> Option<String> {
        self.x56_button_ids().into_iter().next()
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
    span: ElementSpan,
}

pub(crate) fn map_xml_err(err: GameError) -> EliteError {
    match err {
        GameError::InvalidInput(msg) => {
            if msg.contains("missing <Root>") {
                EliteError::MissingRoot
            } else {
                EliteError::InvalidXml(msg)
            }
        }
        GameError::Io { path, source } => EliteError::Io { path, source },
        other => EliteError::InvalidXml(other.to_string()),
    }
}

pub(crate) fn map_common_io_err(path: &Path, err: GameError) -> EliteError {
    match err {
        GameError::Io { path, source } => EliteError::Io { path, source },
        GameError::Elite(e) => e,
        GameError::InvalidInput(msg) => EliteError::Io {
            path: path.to_path_buf(),
            source: std::io::Error::new(std::io::ErrorKind::InvalidInput, msg),
        },
        other => EliteError::InvalidXml(other.to_string()),
    }
}

fn validate_xml_tag_name(name: &str) -> Result<(), EliteError> {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return Err(EliteError::InvalidXml(
            "action tag name cannot be empty".into(),
        ));
    };
    let valid_first = first.is_ascii_alphabetic() || first == '_';
    let valid_rest = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
    if !valid_first || !valid_rest {
        return Err(EliteError::InvalidXml(format!(
            "invalid XML action tag name '{name}'"
        )));
    }
    Ok(())
}

fn parse_root_header(xml: &str) -> Result<RootHeader, EliteError> {
    let span = xml::find_root_element(xml, "Root").map_err(map_xml_err)?;
    let preset_name = span.attr(xml, "PresetName").unwrap_or_default();
    let major_version = span
        .attr(xml, "MajorVersion")
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(4);
    let minor_version = span
        .attr(xml, "MinorVersion")
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(2);
    Ok(RootHeader {
        preset_name,
        major_version,
        minor_version,
        span,
    })
}

fn parse_binding_slot(xml: &str, span: ElementSpan) -> Result<BindingSlot, EliteError> {
    let device = span.attr(xml, "Device").unwrap_or_default();
    let key = span.attr(xml, "Key").unwrap_or_default();
    let mut modifiers = Vec::new();
    let mut hold = None;

    if !span.self_closing {
        for child in
            xml::direct_children(xml, span.inner_start, span.inner_end).map_err(map_xml_err)?
        {
            let cname = child.name(xml);
            if cname == "Modifier" {
                modifiers.push(ModifierSlot {
                    device: child.attr(xml, "Device").unwrap_or_default(),
                    key: child.attr(xml, "Key").unwrap_or_default(),
                });
            } else if cname == "Hold" {
                hold = child
                    .attr(xml, "Value")
                    .map(|v| v == "1" || v.eq_ignore_ascii_case("true"));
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

    if !root.span.self_closing {
        for child in xml::direct_children(xml, root.span.inner_start, root.span.inner_end)
            .map_err(map_xml_err)?
        {
            let name = child.name(xml);
            if name == "KeyboardLayout" && !child.self_closing {
                let text = xml::xml_unescape(&child.inner_trimmed(xml));
                if !text.is_empty() {
                    keyboard_layout = Some(text);
                }
                continue;
            }
            if child.self_closing {
                continue;
            }

            let sub = xml::direct_children(xml, child.inner_start, child.inner_end)
                .map_err(map_xml_err)?;
            if sub.is_empty() {
                continue;
            }

            let mut bindings = ActionBindings::default();
            let mut is_action = false;
            for s in sub {
                let sname = s.name(xml);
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
                        let dev = s.attr(xml, "Device").unwrap_or_default();
                        let key = s.attr(xml, "Key").unwrap_or_default();
                        bindings.axis_binding = Some((dev, key));
                    }
                    "ToggleOn" => {
                        bindings.toggle_on = s
                            .attr(xml, "Value")
                            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"));
                    }
                    _ => {}
                }
            }

            if is_action {
                actions.insert(name.to_string(), bindings);
            }
        }
    }

    Ok((root, keyboard_layout, actions))
}

fn detect_line_indent(xml: &str, byte_pos: usize) -> String {
    let Some(prefix) = xml.get(..byte_pos) else {
        return String::new();
    };
    let line_start = prefix.rfind('\n').map(|i| i + 1).unwrap_or(0);
    xml.get(line_start..byte_pos)
        .unwrap_or("")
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
    let dev_esc = xml::xml_escape_attr(device);
    let key_esc = xml::xml_escape_attr(key);
    if modifiers.is_empty() && hold.is_none() {
        return format!("<{tag_name} Device=\"{dev_esc}\" Key=\"{key_esc}\" />");
    }

    let child_indent = format!("{indent}\t");
    let mut out = format!("<{tag_name} Device=\"{dev_esc}\" Key=\"{key_esc}\">\n");
    for m in modifiers {
        let m_esc = xml::xml_escape_attr(m);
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
        let base = common::sanitize_file_stem(&self.preset_name, "Custom");
        format!("{base}.{}.{}.binds", self.major_version, self.minor_version)
    }

    /// Infiere el atributo `Device="..."` de Stick o Throttle usado en esta plantilla
    /// (por ejes o botones existentes), o devuelve el nombre Saitek por defecto.
    fn infer_ed_device_name(&self, kind: DeviceKind) -> String {
        for binding in self.actions.values() {
            if let Some((dev, _)) = &binding.axis_binding {
                if ed_device_kind(dev) == Some(kind) {
                    return dev.clone();
                }
            }
        }
        for binding in self.actions.values() {
            for slot in [&binding.primary, &binding.secondary].into_iter().flatten() {
                if ed_device_kind(&slot.device) == Some(kind) {
                    return slot.device.clone();
                }
                for m in &slot.modifiers {
                    if ed_device_kind(&m.device) == Some(kind) {
                        return m.device.clone();
                    }
                }
            }
        }
        match kind {
            DeviceKind::Stick => "SaitekX56Joystick".to_string(),
            DeviceKind::Throttle => "SaitekX56Throttle".to_string(),
        }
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
        let open_tag = root.span.open_tag(&self.raw_xml);
        let new_open_tag = xml::replace_or_insert_attr(open_tag, "PresetName", name.trim());
        self.raw_xml
            .replace_range(root.span.full_start..root.span.open_end, &new_open_tag);
        self.resync()
    }

    /// Actualiza `<KeyboardLayout>...</KeyboardLayout>` o lo inserta tras `<Root ...>`.
    pub fn set_keyboard_layout(&mut self, layout: &str) -> Result<(), EliteError> {
        let root = parse_root_header(&self.raw_xml)?;
        let escaped = xml::xml_escape_text(layout.trim());
        if root.span.self_closing {
            let root_indent = detect_line_indent(&self.raw_xml, root.span.full_start);
            let child_indent = format!("{root_indent}\t");
            let open_tag = root.span.open_tag(&self.raw_xml);
            let open = format!(
                "{}>",
                open_tag
                    .trim_end()
                    .strip_suffix("/>")
                    .unwrap_or(open_tag)
                    .trim_end()
            );
            let replacement = format!(
                "{open}\n{child_indent}<KeyboardLayout>{escaped}</KeyboardLayout>\n{root_indent}</Root>"
            );
            self.raw_xml
                .replace_range(root.span.full_start..root.span.full_end, &replacement);
            return self.resync();
        }

        let children =
            xml::direct_children(&self.raw_xml, root.span.inner_start, root.span.inner_end)
                .map_err(map_xml_err)?;
        if let Some(kl) = children
            .into_iter()
            .find(|c| c.name(&self.raw_xml) == "KeyboardLayout")
        {
            if kl.self_closing {
                let replacement = format!("<KeyboardLayout>{escaped}</KeyboardLayout>");
                self.raw_xml
                    .replace_range(kl.full_start..kl.full_end, &replacement);
            } else {
                self.raw_xml
                    .replace_range(kl.inner_start..kl.inner_end, &escaped);
            }
        } else {
            let root_indent = detect_line_indent(&self.raw_xml, root.span.full_start);
            let child_indent = format!("{root_indent}\t");
            let insertion = format!("\n{child_indent}<KeyboardLayout>{escaped}</KeyboardLayout>");
            self.raw_xml.insert_str(root.span.inner_start, &insertion);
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
        self.set_action_primary_slot(action, "Keyboard", &chord.key, &chord.modifiers)
    }

    /// Parchea el slot `<Primary>` de una acción con un binding nativo de joystick
    /// (`Device`/`Key`). Conserva `<Secondary>` (limpiándolo si duplica exactamente el mismo
    /// `(Device, Key)`), `<ToggleOn>` y el `<Hold>` preexistente.
    pub fn set_action_primary_joystick(
        &mut self,
        action: &str,
        device: &str,
        key: &str,
    ) -> Result<(), EliteError> {
        self.set_action_primary_slot(action, device, key, &[])?;
        let dup_secondary = self
            .actions
            .get(action)
            .and_then(|ab| ab.secondary.as_ref())
            .is_some_and(|s| s.device == device && s.key == key && s.modifiers.is_empty());
        if dup_secondary {
            let _ = self.clear_action_slot(action, false)?;
        }
        Ok(())
    }

    /// Implementación común del parcheo de `<Primary>` (teclado o joystick).
    fn set_action_primary_slot(
        &mut self,
        action: &str,
        device: &str,
        key: &str,
        modifiers: &[String],
    ) -> Result<(), EliteError> {
        validate_xml_tag_name(action)?;
        let root = parse_root_header(&self.raw_xml)?;
        if root.span.self_closing {
            let root_indent = detect_line_indent(&self.raw_xml, root.span.full_start);
            let child_indent = format!("{root_indent}\t");
            let slot_indent = format!("{child_indent}\t");
            let open_tag = root.span.open_tag(&self.raw_xml);
            let open = format!(
                "{}>",
                open_tag
                    .trim_end()
                    .strip_suffix("/>")
                    .unwrap_or(open_tag)
                    .trim_end()
            );
            let primary_xml =
                format_primary_or_secondary("Primary", device, key, modifiers, None, &slot_indent);
            let replacement = format!(
                "{open}\n{child_indent}<{action}>\n{slot_indent}{primary_xml}\n{slot_indent}<Secondary Device=\"{{NoDevice}}\" Key=\"\" />\n{child_indent}</{action}>\n{root_indent}</Root>"
            );
            self.raw_xml
                .replace_range(root.span.full_start..root.span.full_end, &replacement);
            return self.resync();
        }

        let children =
            xml::direct_children(&self.raw_xml, root.span.inner_start, root.span.inner_end)
                .map_err(map_xml_err)?;

        if let Some(action_span) = children
            .into_iter()
            .find(|c| c.name(&self.raw_xml) == action)
        {
            if !action_span.self_closing {
                let sub = xml::direct_children(
                    &self.raw_xml,
                    action_span.inner_start,
                    action_span.inner_end,
                )
                .map_err(map_xml_err)?;
                if let Some(primary_span) =
                    sub.into_iter().find(|s| s.name(&self.raw_xml) == "Primary")
                {
                    let existing_hold = parse_binding_slot(&self.raw_xml, primary_span)?.hold;
                    let indent = detect_line_indent(&self.raw_xml, primary_span.full_start);
                    let replacement = format_primary_or_secondary(
                        "Primary",
                        device,
                        key,
                        modifiers,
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
                    device,
                    key,
                    modifiers,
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
            let primary_xml =
                format_primary_or_secondary("Primary", device, key, modifiers, None, &child_indent);
            let replacement = format!(
                "<{action}>\n{child_indent}{primary_xml}\n{child_indent}<Secondary Device=\"{{NoDevice}}\" Key=\"\" />\n{indent}</{action}>"
            );
            self.raw_xml
                .replace_range(action_span.full_start..action_span.full_end, &replacement);
            return self.resync();
        }

        let root_indent = detect_line_indent(&self.raw_xml, root.span.full_start);
        let child_indent = format!("{root_indent}\t");
        let slot_indent = format!("{child_indent}\t");
        let primary_xml =
            format_primary_or_secondary("Primary", device, key, modifiers, None, &slot_indent);
        let needs_leading_nl = self
            .raw_xml
            .get(..root.span.inner_end)
            .is_some_and(|before| !before.ends_with('\n'));
        let leading = if needs_leading_nl { "\n" } else { "" };
        let new_block = format!(
            "{leading}{child_indent}<{action}>\n{slot_indent}{primary_xml}\n{slot_indent}<Secondary Device=\"{{NoDevice}}\" Key=\"\" />\n{child_indent}</{action}>\n{root_indent}"
        );
        self.raw_xml.insert_str(root.span.inner_end, &new_block);
        self.resync()
    }

    /// Limpia `<Primary>` (`is_primary = true`) o `<Secondary>` (`false`) dejándolo en `{NoDevice}`.
    pub fn clear_action_slot(
        &mut self,
        action: &str,
        is_primary: bool,
    ) -> Result<bool, EliteError> {
        let root = parse_root_header(&self.raw_xml)?;
        if root.span.self_closing {
            return Ok(false);
        }
        let children =
            xml::direct_children(&self.raw_xml, root.span.inner_start, root.span.inner_end)
                .map_err(map_xml_err)?;
        let Some(action_span) = children
            .into_iter()
            .find(|c| c.name(&self.raw_xml) == action && !c.self_closing)
        else {
            return Ok(false);
        };

        let slot_name = if is_primary { "Primary" } else { "Secondary" };
        let sub = xml::direct_children(
            &self.raw_xml,
            action_span.inner_start,
            action_span.inner_end,
        )
        .map_err(map_xml_err)?;
        let Some(slot_span) = sub.into_iter().find(|s| s.name(&self.raw_xml) == slot_name) else {
            return Ok(false);
        };

        let replacement = format!("<{slot_name} Device=\"{{NoDevice}}\" Key=\"\" />");
        self.raw_xml
            .replace_range(slot_span.full_start..slot_span.full_end, &replacement);
        self.resync()?;
        Ok(true)
    }

    /// Limpia todos los enlaces nativos (`<Primary>`/`<Secondary>`) de un botón físico.
    ///
    /// Se usa antes de reescribir un botón en modo nativo para eliminar acciones antiguas
    /// de la plantilla que ya no pertenecen al perfil. Solo afecta a slots cuyo `Device`/`Key`
    /// corresponde al botón indicado; los slots de teclado se conservan.
    pub fn clear_joystick_bindings_for_button(
        &mut self,
        button_id: &str,
    ) -> Result<usize, EliteError> {
        self.clear_joystick_bindings_matching(button_id, None)
    }

    /// Limpia enlaces nativos de `button_id` únicamente en los contextos de `contexts`.
    fn clear_joystick_bindings_for_button_in_contexts(
        &mut self,
        button_id: &str,
        contexts: &HashSet<EdActionContext>,
    ) -> Result<usize, EliteError> {
        self.clear_joystick_bindings_matching(button_id, Some(contexts))
    }

    fn clear_joystick_bindings_matching(
        &mut self,
        button_id: &str,
        contexts: Option<&HashSet<EdActionContext>>,
    ) -> Result<usize, EliteError> {
        let mut targets: Vec<(String, bool)> = Vec::new();
        for (action, binding) in &self.actions {
            if let Some(allowed) = contexts {
                if !allowed.contains(&ed_action_context(action)) {
                    continue;
                }
            }
            if binding
                .primary
                .as_ref()
                .and_then(BindingSlot::as_x56_button_id)
                .as_deref()
                == Some(button_id)
            {
                targets.push((action.clone(), true));
            }
            if binding
                .secondary
                .as_ref()
                .and_then(BindingSlot::as_x56_button_id)
                .as_deref()
                == Some(button_id)
            {
                targets.push((action.clone(), false));
            }
        }

        let mut cleared = 0;
        for (action, is_primary) in targets {
            if self.clear_action_slot(&action, is_primary)? {
                cleared += 1;
            }
        }
        Ok(cleared)
    }
}

/// Contextos de entrada mutuamente exclusivos en Elite Dangerous.
///
/// Un mismo botón físico (p. ej. `Joy_1` en el gatillo) puede compartirse sin conflicto
/// entre vuelo, menús UI, mapa galáctico, FSS, cámara libre o SRV.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum EdActionContext {
    ShipFlight,
    UiMenu,
    GalaxyMap,
    FreeCamera,
    Store,
    ExplorationScanner,
    Buggy,
    MultiCrew,
    OnFoot,
}

fn ed_action_context(action: &str) -> EdActionContext {
    if action.starts_with("UI_")
        || matches!(
            action,
            "CycleNextPanel" | "CyclePreviousPanel" | "CycleNextPage" | "CyclePreviousPage"
        )
    {
        EdActionContext::UiMenu
    } else if action.starts_with("Cam") || action == "GalaxyMapHome" {
        EdActionContext::GalaxyMap
    } else if action.starts_with("FreeCam")
        || action.starts_with("VanityCamera")
        || action.starts_with("MoveFreeCam")
        || action.starts_with("FixCamera")
        || action.ends_with("FreeCam")
        || matches!(
            action,
            "ToggleFreeCam"
                | "ToggleAdvanceMode"
                | "QuitCamera"
                | "ToggleRotationLock"
                | "PitchCameraUp"
                | "PitchCameraDown"
                | "YawCameraLeft"
                | "YawCameraRight"
                | "RollCameraLeft"
                | "RollCameraRight"
        )
    {
        EdActionContext::FreeCamera
    } else if action.starts_with("Store") {
        EdActionContext::Store
    } else if (action.starts_with("ExplorationFSS") && action != "ExplorationFSSEnter")
        || action.starts_with("ExplorationSAA")
    {
        EdActionContext::ExplorationScanner
    } else if action.contains("Buggy")
        || matches!(
            action,
            "ToggleDriveAssist" | "VerticalThrustersButton" | "RecallDismissShip"
        )
    {
        EdActionContext::Buggy
    } else if action.starts_with("MultiCrew") {
        EdActionContext::MultiCrew
    } else if action.contains("Humanoid")
        || action.contains("PlacementCam")
        || matches!(action, "PlaceSettlement" | "ExitSettlementPlacementCamera")
    {
        EdActionContext::OnFoot
    } else {
        EdActionContext::ShipFlight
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
    /// Errores de validación de botones con binding nativo (acciones ausentes o divergentes).
    #[serde(default)]
    pub native_binding_errors: Vec<String>,
}

impl EliteAuditReport {
    /// Devuelve `true` cuando no hay conflictos de Interfaz 0, teclas faltantes ni desajustes.
    pub fn is_clean(&self) -> bool {
        self.interface0_conflicts.is_empty()
            && self.missing_keys.is_empty()
            && self.mismatched_ed_actions.is_empty()
            && self.native_binding_errors.is_empty()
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

fn describe_slot(slot: &BindingSlot) -> Option<String> {
    if slot.is_empty() {
        return None;
    }
    if let Some(chord) = slot.as_keyboard_chord() {
        return Some(chord.display_string());
    }
    let mut s = format!("{} {}", slot.device, slot.key);
    if !slot.modifiers.is_empty() {
        let mods: Vec<String> = slot
            .modifiers
            .iter()
            .map(|m| format!("{} {}", m.device, m.key))
            .collect();
        s.push_str(&format!(" (+ {})", mods.join(", ")));
    }
    Some(s)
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

fn describe_any_binding(binding: &ActionBindings) -> String {
    let mut parts = Vec::new();
    if let Some(p) = binding.primary.as_ref().and_then(describe_slot) {
        parts.push(p);
    }
    if let Some(s) = binding.secondary.as_ref().and_then(describe_slot) {
        parts.push(s);
    }
    if parts.is_empty() {
        "{unassigned}".to_string()
    } else {
        parts.join(" / ")
    }
}

fn slot_binds_native_x56_button(slot: &BindingSlot, button_id: &str) -> bool {
    slot.modifiers.is_empty()
        && ed_joy_key_to_button_id(&slot.device, &slot.key).as_deref() == Some(button_id)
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
        // Pre-paso: validar botones nativos, reflejarlos como retenidos y comprobar el `.binds`.
        for button_id in prog.configured_native_buttons_for_game(ELITE_GAME_SLUG) {
            let actions_res = prog.native_binding_actions_for_game(&button_id, ELITE_GAME_SLUG);
            let Some((default_device, expected_key)) = button_id_to_ed_joy(&button_id) else {
                let err_msg = EliteError::NativeBindingUnsupportedButton {
                    button_id: button_id.clone(),
                }
                .to_string();
                if !report.native_binding_errors.contains(&err_msg) {
                    report.native_binding_errors.push(err_msg);
                }
                if let Err(err) = actions_res {
                    let msg = err.to_string();
                    if !report.native_binding_errors.contains(&msg) {
                        report.native_binding_errors.push(msg);
                    }
                }
                continue;
            };

            match actions_res {
                Ok(ed_actions) => {
                    let first_mode = ModeSlot::ALL
                        .into_iter()
                        .find(|&m| {
                            prog.get_cell(m, &button_id)
                                .is_some_and(|c| !c.actions_for_game(ELITE_GAME_SLUG).is_empty())
                        })
                        .unwrap_or(ModeSlot::M1);
                    let expected_device = ed_device_kind(default_device)
                        .map(|k| binds.infer_ed_device_name(k))
                        .unwrap_or_else(|| default_device.to_string());
                    let expected_desc = format!("{expected_device} {expected_key} ({button_id})");

                    for ed_action in &ed_actions {
                        match binds.actions.get(ed_action) {
                            Some(action_binding) => {
                                let is_bound = [&action_binding.primary, &action_binding.secondary]
                                    .into_iter()
                                    .flatten()
                                    .any(|slot| slot_binds_native_x56_button(slot, &button_id));
                                if !is_bound {
                                    report.mismatched_ed_actions.push(ActionMismatch {
                                        mode: first_mode,
                                        button_id: button_id.clone(),
                                        ed_action: ed_action.clone(),
                                        toml_keys: expected_desc.clone(),
                                        binds_keys: describe_any_binding(action_binding),
                                    });
                                }
                            }
                            None => {
                                report.mismatched_ed_actions.push(ActionMismatch {
                                    mode: first_mode,
                                    button_id: button_id.clone(),
                                    ed_action: ed_action.clone(),
                                    toml_keys: expected_desc.clone(),
                                    binds_keys: "{missing action}".to_string(),
                                });
                            }
                        }
                    }

                    let already = report
                        .native_hold_buttons
                        .iter()
                        .any(|h| h.button_id == button_id);
                    if !already {
                        report.native_hold_buttons.push(NativeHoldInfo {
                            button_id,
                            ed_actions,
                        });
                    }
                }
                Err(err) => {
                    let msg = err.to_string();
                    if !report.native_binding_errors.contains(&msg) {
                        report.native_binding_errors.push(msg);
                    }
                }
            }
        }

        for mode in ModeSlot::ALL {
            let bindings = prog.bindings_for(mode);
            for (button_id, cell) in &bindings.cells {
                // Los botones nativos no se auditan como teclado ni cuentan para Interfaz 0.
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
            for btn_id in slot.x56_button_ids() {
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
        } else if let Some(existing) = report
            .native_hold_buttons
            .iter_mut()
            .find(|h| h.button_id == button_id)
        {
            // Fusiona acciones nativas del XML sin duplicar la entrada del pre-paso.
            for action in ed_actions {
                if !existing.ed_actions.contains(&action) {
                    existing.ed_actions.push(action);
                }
            }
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
            let native_buttons: HashSet<String> = ModeSlot::ALL
                .into_iter()
                .flat_map(|s| prog.bindings_for(s).cells.keys())
                .filter(|btn_id| prog.is_native_button(btn_id))
                .cloned()
                .collect();
            for slot in ModeSlot::ALL {
                let bindings = prog.bindings_for_mut(slot);
                for (button_id, cell) in &mut bindings.cells {
                    if native_buttons.contains(button_id)
                        || !cell.is_assigned()
                        || cell.is_sequence()
                    {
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
                    if let Some(btn_id) = s.direct_x56_button_id() {
                        let list = joy_to_actions.entry(btn_id).or_default();
                        if !list.contains(action_name) {
                            list.push(action_name.clone());
                        }
                    }
                }
            }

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

                let already_configured = prog
                    .bindings_for(target_mode)
                    .cells
                    .get(&button_id)
                    .is_some_and(CommandCell::is_configured);
                if already_configured && !overwrite {
                    report.cells_skipped += 1;
                    continue;
                }

                if overwrite {
                    prog.set_binding_mode(button_id.clone(), BindingMode::Keyboard);
                }

                let existing_game_actions = prog
                    .bindings_for(target_mode)
                    .cells
                    .get(&button_id)
                    .map(|c| c.game_actions.clone())
                    .unwrap_or_default();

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
                    game_actions: existing_game_actions,
                };
                new_cell.set_actions_for_game(ELITE_GAME_SLUG, actions);
                prog.bindings_for_mut(target_mode)
                    .cells
                    .insert(button_id, new_cell);
                report.cells_imported += 1;
            }
        }
    }

    let assigned_chords: BTreeSet<EdKeyChord> = ModeSlot::ALL
        .into_iter()
        .flat_map(|m| prog.bindings_for(m).cells.values())
        .filter(|c| !prog.is_native_button(&c.button_id) && c.is_assigned() && !c.is_sequence())
        .filter_map(|c| EdKeyChord::from_x56_keys(&c.keys).ok())
        .collect();

    for (action_name, binding) in &binds.actions {
        let kb_chords: Vec<EdKeyChord> = [&binding.primary, &binding.secondary]
            .into_iter()
            .flatten()
            .filter_map(BindingSlot::as_keyboard_chord)
            .collect();
        if let Some(first) = kb_chords.first() {
            if !kb_chords.iter().any(|c| assigned_chords.contains(c)) {
                report
                    .unassigned_keyboard_actions
                    .push((action_name.clone(), first.to_x56_keys()));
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
    /// Botones exportados con binding nativo de joystick.
    pub native_buttons: Vec<String>,
    /// Acciones cuyo `<Primary>` se reescribió a joystick nativo.
    pub native_actions_updated: Vec<String>,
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
    let mut claimed_native_actions = HashSet::new();
    if let Some(prog) = &profile.programming {
        // Paso 1: botones con binding nativo -> reescribe `<Primary>` como joystick.
        for button_id in prog.configured_native_buttons_for_game(ELITE_GAME_SLUG) {
            let actions = prog.native_binding_actions_for_game(&button_id, ELITE_GAME_SLUG)?;
            let (default_device, key) = button_id_to_ed_joy(&button_id).ok_or_else(|| {
                EliteError::NativeBindingUnsupportedButton {
                    button_id: button_id.clone(),
                }
            })?;
            let device = ed_device_kind(default_device)
                .map(|kind| template.infer_ed_device_name(kind))
                .unwrap_or_else(|| default_device.to_string());
            // Elimina acciones antiguas de este botón solo en los contextos que reasigna el perfil,
            // preservando otros contextos de la plantilla (p. ej. UI_*, GalaxyMap, FSS, cámara).
            let active_contexts: HashSet<EdActionContext> =
                actions.iter().map(|a| ed_action_context(a)).collect();
            doc.clear_joystick_bindings_for_button_in_contexts(&button_id, &active_contexts)?;
            for action in &actions {
                doc.set_action_primary_joystick(action, &device, &key)?;
                claimed_native_actions.insert(action.clone());
                if !report.native_actions_updated.contains(action) {
                    report.native_actions_updated.push(action.clone());
                }
            }
            report.native_buttons.push(button_id);
        }

        // Paso 2: celdas de teclado; los botones nativos nunca entran en `uinput_buttons`.
        for mode in ModeSlot::ALL {
            let bindings = prog.bindings_for(mode);
            for (button_id, cell) in &bindings.cells {
                if prog.is_native_button(button_id) {
                    continue;
                }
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
                    if claimed_native_actions.contains(action) {
                        continue;
                    }
                    doc.set_action_primary_keyboard(action, &chord)?;
                    if !report.actions_updated.contains(action) {
                        report.actions_updated.push(action.clone());
                    }
                }
            }
        }
    }

    if opts.strip_conflicting_interface0 && !uinput_buttons.is_empty() {
        let mut to_clear: Vec<(String, bool, Vec<String>)> = Vec::new();
        for (action_name, binding) in &doc.actions {
            if let Some(p) = &binding.primary {
                let btns: Vec<String> = p
                    .x56_button_ids()
                    .into_iter()
                    .filter(|btn_id| uinput_buttons.contains(btn_id))
                    .collect();
                if !btns.is_empty() {
                    to_clear.push((action_name.clone(), true, btns));
                }
            }
            if let Some(s) = &binding.secondary {
                let btns: Vec<String> = s
                    .x56_button_ids()
                    .into_iter()
                    .filter(|btn_id| uinput_buttons.contains(btn_id))
                    .collect();
                if !btns.is_empty() {
                    to_clear.push((action_name.clone(), false, btns));
                }
            }
        }

        for (action_name, is_primary, btns) in to_clear {
            if doc.clear_action_slot(&action_name, is_primary)? {
                for btn_id in btns {
                    report
                        .conflicts_stripped
                        .push((action_name.clone(), btn_id));
                }
            }
        }
    }

    Ok((doc, report))
}

/// Combina acciones actualizadas por teclado y por binding nativo, sin duplicados.
fn merge_updated_actions(mut keyboard: Vec<String>, native: Vec<String>) -> Vec<String> {
    for action in native {
        if !keyboard.contains(&action) {
            keyboard.push(action);
        }
    }
    keyboard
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
        report.backup_path = common::backup_file_if_exists(&target_path)
            .map_err(|e| map_common_io_err(&target_path, e))?;
    }

    common::atomic_write_file(&target_path, doc.to_xml().as_bytes())
        .map_err(|e| map_common_io_err(&target_path, e))?;
    report.output_path = Some(target_path.clone());

    if opts.activate_start_preset {
        let start_file_name = if doc.major_version >= 4 {
            format!("StartPreset.{}.start", doc.major_version)
        } else {
            "StartPreset.start".to_string()
        };
        let start_path = dir.join(start_file_name);
        if opts.create_backup {
            report.start_preset_backup = common::backup_file_if_exists(&start_path)
                .map_err(|e| map_common_io_err(&start_path, e))?;
        }
        let preset = if doc.preset_name.trim().is_empty() {
            "Custom"
        } else {
            doc.preset_name.trim()
        };
        let start_content = if doc.major_version >= 4 {
            format!("{preset}\n{preset}\n{preset}\n{preset}\n")
        } else {
            format!("{preset}\n")
        };
        common::atomic_write_file(&start_path, start_content.as_bytes())
            .map_err(|e| map_common_io_err(&start_path, e))?;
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

    fn action_catalog_from_doc(doc: &BindsDocument) -> ActionCatalog {
        let mut seen = BTreeSet::new();
        let mut actions = Vec::new();
        for (name, bindings) in &doc.actions {
            if name.is_empty() || !(bindings.primary.is_some() || bindings.secondary.is_some()) {
                continue;
            }
            if seen.insert(name.as_str()) {
                actions.push(ActionItem {
                    id: name.clone(),
                    label: name.clone(),
                    category: None,
                });
            }
        }
        actions.sort_by(|a, b| a.id.cmp(&b.id));
        ActionCatalog {
            game: GameId::EliteDangerous,
            actions,
        }
    }
}

impl GameAdapter for EliteDangerousAdapter {
    fn descriptor(&self) -> GameDescriptor {
        Self::descriptor_static()
    }

    fn detect(&self) -> Vec<GameInstallation> {
        detect_bindings_installations_with_tags()
            .into_iter()
            .map(|(inst, runtime_tag)| {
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
                    runtime_tag,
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
            native_binding_errors: ed.native_binding_errors,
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
        if opts.create_backup {
            rep.backup_path = common::backup_file_if_exists(output_path)?;
        }
        common::atomic_write_file(output_path, doc.to_xml().as_bytes())?;
        rep.output_path = Some(output_path.to_path_buf());
        let actions_updated =
            merge_updated_actions(rep.actions_updated, rep.native_actions_updated.clone());
        Ok(GameExportReport {
            game: GameId::EliteDangerous,
            preset_name: rep.preset_name,
            output_path: rep.output_path,
            backup_path: rep.backup_path,
            preset_activated: rep.start_preset_updated,
            preset_backup: rep.start_preset_backup,
            actions_updated,
            conflicts_stripped: rep.conflicts_stripped,
            unlinked_cells: rep.unlinked_cells,
            native_buttons: rep.native_buttons,
            native_actions_updated: rep.native_actions_updated,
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
        let template = match template_path {
            Some(path) => BindsDocument::load_from_file(path)?,
            None => {
                let in_target = inspect_bindings_dir(&dir)
                    .ok()
                    .and_then(|inst| inst.resolve_active_binds_path());
                if let Some(active) = in_target {
                    BindsDocument::load_from_file(&active)?
                } else if target_dir.is_none() {
                    Self::resolve_binds_doc(None)?
                } else {
                    BindsDocument::builtin_template()?
                }
            }
        };
        let ed_opts = EliteExportOptions {
            preset_name: opts.preset_name.clone(),
            keyboard_layout: opts.keyboard_layout.clone(),
            strip_conflicting_interface0: opts.strip_conflicting_interface0,
            activate_start_preset: opts.activate_preset,
            create_backup: opts.create_backup,
        };
        let (doc, mut rep) = export_profile_to_binds(profile, &template, &ed_opts)?;
        let _written = install_binds_to_dir(&doc, &dir, &ed_opts, &mut rep)?;
        let actions_updated =
            merge_updated_actions(rep.actions_updated, rep.native_actions_updated.clone());
        Ok(GameExportReport {
            game: GameId::EliteDangerous,
            preset_name: rep.preset_name,
            output_path: rep.output_path,
            backup_path: rep.backup_path,
            preset_activated: rep.start_preset_updated,
            preset_backup: rep.start_preset_backup,
            actions_updated,
            conflicts_stripped: rep.conflicts_stripped,
            unlinked_cells: rep.unlinked_cells,
            native_buttons: rep.native_buttons,
            native_actions_updated: rep.native_actions_updated,
        })
    }

    fn default_export_file_name(&self, preset_name: &str) -> String {
        let stem = common::sanitize_file_stem(preset_name, "X56Deck_elite_dangerous");
        format!("{stem}.4.2.binds")
    }

    fn action_catalog(&self) -> Result<ActionCatalog, GameError> {
        let doc = BindsDocument::builtin_template()?;
        Ok(Self::action_catalog_from_doc(&doc))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buttons::{is_valid_key_name, BindingMode};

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
            common::unix_timestamp_millis()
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

    fn native_cell(button_id: &str, actions: &[&str], keys: &[&str]) -> CommandCell {
        let mut cell = CommandCell {
            button_id: button_id.to_string(),
            keys: keys.iter().map(|k| k.to_string()).collect(),
            ..CommandCell::default()
        };
        if !actions.is_empty() {
            cell.set_actions_for_game(
                ELITE_GAME_SLUG,
                actions.iter().map(|a| a.to_string()).collect(),
            );
        }
        cell
    }

    #[test]
    fn export_native_button_writes_joystick_primary_and_preserves_it() {
        let mut prof = FullProfile::new("Native Export");
        let prog = prof.programming.get_or_insert_with(Default::default);
        prog.set_binding_mode("stick_trigger", BindingMode::Joystick);
        prog.set_cell(
            ModeSlot::M1,
            native_cell("stick_trigger", &["LandingGearToggle"], &[]),
        );

        let template = BindsDocument::builtin_template().expect("builtin template");
        let opts = EliteExportOptions {
            preset_name: Some("NativeExportTest".into()),
            ..EliteExportOptions::default()
        };
        let (doc, report) = export_profile_to_binds(&prof, &template, &opts).expect("export");

        let gear = doc
            .actions
            .get("LandingGearToggle")
            .expect("LandingGearToggle exists");
        let primary = gear.primary.as_ref().expect("primary slot");
        assert_eq!(primary.device, "SaitekX56Joystick");
        assert_eq!(primary.key, "Joy_1");
        assert_eq!(primary.as_x56_button_id().as_deref(), Some("stick_trigger"));
        assert!(doc
            .to_xml()
            .contains("<Primary Device=\"SaitekX56Joystick\" Key=\"Joy_1\" />"));

        assert_eq!(report.native_buttons, vec!["stick_trigger".to_string()]);
        assert_eq!(
            report.native_actions_updated,
            vec!["LandingGearToggle".to_string()]
        );
        // El botón nativo no entra en `uinput_buttons`, así que no se limpia su binding.
        assert!(report.conflicts_stripped.is_empty());
    }

    #[test]
    fn clear_joystick_bindings_for_button_only_clears_matching_slots() {
        let xml = r#"<Root PresetName="ClearTest" MajorVersion="4" MinorVersion="2" KeyboardLayout="en-US">
  <SomeAction>
    <Primary Device="SaitekX56Joystick" Key="Joy_3" />
    <Secondary Device="Keyboard" Key="Key_T" />
  </SomeAction>
  <OtherAction>
    <Primary Device="SaitekX56Joystick" Key="Joy_3" />
    <Secondary Device="{NoDevice}" Key="" />
  </OtherAction>
  <KeyboardAction>
    <Primary Device="Keyboard" Key="Key_G" />
    <Secondary Device="{NoDevice}" Key="" />
  </KeyboardAction>
</Root>"#;
        let mut doc = BindsDocument::parse(xml).expect("parse synthetic binds");
        assert_eq!(
            doc.clear_joystick_bindings_for_button("stick_btn_b")
                .expect("clear native bindings"),
            2
        );

        let some = doc.actions.get("SomeAction").expect("SomeAction");
        assert!(some.primary.as_ref().is_some_and(BindingSlot::is_empty));
        assert!(some
            .secondary
            .as_ref()
            .and_then(BindingSlot::as_keyboard_chord)
            .is_some());

        let other = doc.actions.get("OtherAction").expect("OtherAction");
        assert!(other.primary.as_ref().is_some_and(BindingSlot::is_empty));

        let keyboard = doc.actions.get("KeyboardAction").expect("KeyboardAction");
        assert_eq!(
            keyboard
                .primary
                .as_ref()
                .and_then(BindingSlot::as_keyboard_chord)
                .map(|chord| chord.display_string()),
            Some("G".to_string())
        );

        assert_eq!(
            doc.clear_joystick_bindings_for_button("stick_btn_b")
                .expect("second clear is a no-op"),
            0
        );
    }

    #[test]
    fn export_native_button_clears_stale_template_bindings() {
        let mut prof = FullProfile::new("Native Clean");
        let prog = prof.programming.get_or_insert_with(Default::default);
        prog.set_binding_mode("thr_sw_3", BindingMode::Joystick);
        prog.set_cell(
            ModeSlot::M1,
            native_cell("thr_sw_3", &["LandingGearToggle"], &[]),
        );

        let xml = r#"<Root PresetName="NativeClean" MajorVersion="4" MinorVersion="2" KeyboardLayout="en-US">
  <LandingGearToggle>
    <Primary Device="Keyboard" Key="Key_L" />
    <Secondary Device="{NoDevice}" Key="" />
  </LandingGearToggle>
  <StaleAction>
    <Primary Device="SaitekX56Throttle" Key="Joy_8" />
    <Secondary Device="{NoDevice}" Key="" />
  </StaleAction>
</Root>"#;
        let template = BindsDocument::parse(xml).expect("synthetic template");
        let (doc, _) = export_profile_to_binds(&prof, &template, &EliteExportOptions::default())
            .expect("export");

        // La plantilla tenía StaleAction en este botón; debe quedar limpio.
        let stale = doc.actions.get("StaleAction").expect("StaleAction exists");
        assert!(stale.primary.as_ref().is_some_and(BindingSlot::is_empty));
        assert!(stale.secondary.as_ref().is_none_or(BindingSlot::is_empty));

        let gear = doc
            .actions
            .get("LandingGearToggle")
            .expect("LandingGearToggle exists");
        assert_eq!(
            gear.primary
                .as_ref()
                .and_then(BindingSlot::as_x56_button_id)
                .as_deref(),
            Some("thr_sw_3")
        );
    }

    #[test]
    fn export_native_button_with_divergent_actions_fails() {
        let mut prof = FullProfile::new("Native Divergent");
        let prog = prof.programming.get_or_insert_with(Default::default);
        prog.set_binding_mode("stick_trigger", BindingMode::Joystick);
        prog.set_cell(
            ModeSlot::M1,
            native_cell("stick_trigger", &["PrimaryFire"], &[]),
        );
        prog.set_cell(
            ModeSlot::M2,
            native_cell("stick_trigger", &["TargetLock"], &[]),
        );

        let template = BindsDocument::builtin_template().expect("builtin template");
        let opts = EliteExportOptions::default();
        let err = export_profile_to_binds(&prof, &template, &opts)
            .expect_err("divergent native actions must fail");
        assert!(matches!(
            err,
            EliteError::NativeBinding(NativeBindingError::Divergent { .. })
        ));
    }

    #[test]
    fn export_native_button_without_actions_fails() {
        let mut prof = FullProfile::new("Native Without Actions");
        let prog = prof.programming.get_or_insert_with(Default::default);
        prog.set_binding_mode("stick_trigger", BindingMode::Joystick);
        // Celda configurada por teclas, pero sin acciones de juego.
        prog.set_cell(ModeSlot::M1, native_cell("stick_trigger", &[], &["Space"]));

        let template = BindsDocument::builtin_template().expect("builtin template");
        let err = export_profile_to_binds(&prof, &template, &EliteExportOptions::default())
            .expect_err("native button without actions must fail");
        assert!(matches!(
            err,
            EliteError::NativeBinding(NativeBindingError::WithoutActions { .. })
        ));
    }

    #[test]
    fn export_keyboard_button_still_writes_keyboard_primary() {
        let mut prof = FullProfile::new("Keyboard Export");
        let prog = prof.programming.get_or_insert_with(Default::default);
        prog.set_cell(
            ModeSlot::M1,
            native_cell("thr_sw_3", &["LandingGearToggle"], &["L"]),
        );

        let template = BindsDocument::builtin_template().expect("builtin template");
        let (doc, report) =
            export_profile_to_binds(&prof, &template, &EliteExportOptions::default())
                .expect("export");

        assert!(report.native_buttons.is_empty());
        assert!(report.native_actions_updated.is_empty());
        assert!(report
            .actions_updated
            .contains(&"LandingGearToggle".to_string()));
        let gear = doc
            .actions
            .get("LandingGearToggle")
            .expect("LandingGearToggle exists");
        let chord = gear
            .primary
            .as_ref()
            .and_then(BindingSlot::as_keyboard_chord)
            .expect("keyboard primary");
        assert_eq!(chord.key, "Key_L");
        assert!(chord.modifiers.is_empty());
    }

    #[test]
    fn audit_native_button_reports_native_hold_without_missing_keys() {
        let template = BindsDocument::builtin_template().expect("builtin template");
        let mut prof = FullProfile::new("Audit Native");
        let prog = prof.programming.get_or_insert_with(Default::default);
        prog.set_binding_mode("stick_trigger", BindingMode::Joystick);
        prog.set_cell(
            ModeSlot::M1,
            native_cell("stick_trigger", &["PrimaryFire"], &[]),
        );

        let report = audit_profile_against_binds(&prof, &template);
        assert!(report.native_binding_errors.is_empty());
        assert!(report.missing_keys.is_empty());
        assert!(report.interface0_conflicts.is_empty());
        assert!(report.is_clean());

        let holds: Vec<&NativeHoldInfo> = report
            .native_hold_buttons
            .iter()
            .filter(|h| h.button_id == "stick_trigger")
            .collect();
        assert_eq!(holds.len(), 1, "no debe duplicar el botón nativo");
        assert!(holds[0].ed_actions.contains(&"PrimaryFire".to_string()));
    }

    #[test]
    fn audit_native_button_with_divergent_actions_reports_errors() {
        let template = BindsDocument::builtin_template().expect("builtin template");
        let mut prof = FullProfile::new("Audit Divergent");
        let prog = prof.programming.get_or_insert_with(Default::default);
        prog.set_binding_mode("stick_trigger", BindingMode::Joystick);
        prog.set_cell(
            ModeSlot::M1,
            native_cell("stick_trigger", &["PrimaryFire"], &[]),
        );
        prog.set_cell(
            ModeSlot::M2,
            native_cell("stick_trigger", &["TargetLock"], &[]),
        );

        let report = audit_profile_against_binds(&prof, &template);
        assert_eq!(report.native_binding_errors.len(), 1);
        assert!(!report.is_clean());
        // Las celdas nativas no se auditan como teclado.
        assert!(report.missing_keys.is_empty());

        let adapter = EliteDangerousAdapter;
        let game_report = adapter
            .audit(&prof, Some(&example_paths().1))
            .expect("el adaptador debe reportar native_binding_errors sin abortar");
        assert_eq!(game_report.native_binding_errors.len(), 1);
        assert!(!game_report.is_clean());
    }

    struct EnvVarGuard {
        key: &'static str,
        prev: Option<String>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, val: &str) -> Self {
            let prev = std::env::var(key).ok();
            std::env::set_var(key, val);
            Self { key, prev }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }

    #[test]
    fn xml_bom_non_ascii_entities_root_prefix_self_closing_and_tag_validation() {
        // <RootConfig/> antes de <Root> no debe confundir el buscador; BOM, comentarios no-ASCII y entidades.
        let xml = "\u{FEFF}<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
                   <!-- ñandú ✈ -->\n\
                   <RootConfig PresetName=\"Fake\"/>\n\
                   <Root PresetName='Tom &amp; Jerry&apos;s' MajorVersion=\"4\" MinorVersion=\"2\" />\n";
        let mut doc = BindsDocument::parse(xml).expect("parses BOM + self-closing Root");
        assert_eq!(doc.preset_name, "Tom & Jerry's");
        assert!(matches!(
            BindsDocument::parse("<RootConfig PresetName=\"Only\"/>"),
            Err(EliteError::MissingRoot)
        ));

        // set_preset_name en <Root ... /> y escape de comilla simple (').
        doc.set_preset_name("Pilot's \"Best\" <1>").unwrap();
        assert_eq!(doc.preset_name, "Pilot's \"Best\" <1>");
        assert!(doc
            .to_xml()
            .contains("PresetName='Pilot&apos;s &quot;Best&quot; &lt;1&gt;'"));

        // set_keyboard_layout en <Root ... /> expande la raíz y escapa caracteres XML.
        doc.set_keyboard_layout("es&ES<1>").unwrap();
        assert_eq!(doc.keyboard_layout.as_deref(), Some("es&ES<1>"));
        assert!(doc
            .to_xml()
            .contains("<KeyboardLayout>es&amp;ES&lt;1&gt;</KeyboardLayout>"));

        // set_action_primary_keyboard y set_action_primary_joystick sobre <Root ... /> recién creado.
        let mut sc_doc = BindsDocument::parse("<Root PresetName=\"SC\" />").unwrap();
        sc_doc
            .set_action_primary_keyboard(
                "LandingGearToggle",
                &EdKeyChord::normalized("Key_L", vec![]),
            )
            .unwrap();
        assert_eq!(
            sc_doc
                .actions
                .get("LandingGearToggle")
                .and_then(|a| a.primary.as_ref())
                .and_then(BindingSlot::as_keyboard_chord)
                .map(|c| c.key),
            Some("Key_L".to_string())
        );

        let mut sc_joy = BindsDocument::parse("<Root PresetName=\"SCJoy\" />").unwrap();
        sc_joy
            .set_action_primary_joystick("PrimaryFire", "SaitekX56Joystick", "Joy_1")
            .unwrap();
        assert_eq!(
            sc_joy
                .actions
                .get("PrimaryFire")
                .and_then(|a| a.primary.as_ref())
                .and_then(BindingSlot::as_x56_button_id)
                .as_deref(),
            Some("stick_trigger")
        );

        // Validación de nombre de etiqueta XML.
        for bad in ["", "Foo Bar", "<Evil>", "123Start", "map:action", "a/b"] {
            assert!(
                sc_joy
                    .set_action_primary_joystick(bad, "SaitekX56Joystick", "Joy_1")
                    .is_err(),
                "expected invalid tag name error for '{bad}'"
            );
        }
    }

    #[test]
    fn logitech_hex_ids_and_device_inference_from_template() {
        assert_eq!(ed_device_kind("046DC22B"), Some(DeviceKind::Stick));
        assert_eq!(ed_device_kind("046dc22b"), Some(DeviceKind::Stick));
        assert_eq!(ed_device_kind("046DC22A"), Some(DeviceKind::Throttle));
        assert_eq!(ed_device_kind("046dc22a"), Some(DeviceKind::Throttle));

        // Joy_101..=104 no deben colisionar con índices POV (100..=103).
        assert_eq!(
            ed_joy_key_to_button_id("046DC22B", "Joy_1"),
            Some("stick_trigger".into())
        );
        assert_eq!(
            ed_joy_key_to_button_id("046DC22B", "Joy_POV1Up"),
            Some("stick_pov_up".into())
        );
        assert_eq!(ed_joy_key_to_button_id("046DC22B", "Joy_101"), None);
        assert_eq!(ed_joy_key_to_button_id("046DC22B", "Joy_104"), None);

        let template_xml = r#"<Root PresetName="Logitech" MajorVersion="4" MinorVersion="2">
	<RollAxisRaw>
		<Binding Device="046DC22B" Key="Joy_XAxis" />
	</RollAxisRaw>
	<ThrottleAxis>
		<Binding Device="046DC22A" Key="Joy_XAxis" />
	</ThrottleAxis>
</Root>
"#;
        let template = BindsDocument::parse(template_xml).unwrap();
        let mut prof = FullProfile::new("Logitech Native");
        let prog = prof.programming.get_or_insert_with(Default::default);
        prog.set_binding_mode("stick_trigger", BindingMode::Joystick);
        prog.set_binding_mode("thr_btn_e", BindingMode::Joystick);
        prog.set_cell(
            ModeSlot::M1,
            native_cell("stick_trigger", &["PrimaryFire"], &[]),
        );
        prog.set_cell(
            ModeSlot::M1,
            native_cell("thr_btn_e", &["UseBoostJuice"], &[]),
        );

        let (exported, _) =
            export_profile_to_binds(&prof, &template, &EliteExportOptions::default()).unwrap();
        let fire = exported
            .actions
            .get("PrimaryFire")
            .unwrap()
            .primary
            .as_ref()
            .unwrap();
        assert_eq!(fire.device, "046DC22B");
        let boost = exported
            .actions
            .get("UseBoostJuice")
            .unwrap()
            .primary
            .as_ref()
            .unwrap();
        assert_eq!(boost.device, "046DC22A");
    }

    #[test]
    fn start_preset_lines_sanitized_file_name_and_custom_runtime_tag() {
        let doc_v3 = BindsDocument::parse(
            "<Root PresetName=\"My Preset / ñ\" MajorVersion=\"3\" MinorVersion=\"0\"></Root>",
        )
        .unwrap();
        assert_eq!(
            doc_v3.expected_file_name(),
            "My_Preset___ñ.3.0.binds".replace('ñ', "_")
        );

        let empty_doc = BindsDocument::parse(
            "<Root PresetName=\"   \" MajorVersion=\"3\" MinorVersion=\"0\"></Root>",
        )
        .unwrap();
        assert_eq!(empty_doc.expected_file_name(), "Custom.3.0.binds");

        let dir = std::env::temp_dir().join(format!(
            "x56linux_ed_start_{}_{}",
            std::process::id(),
            common::unix_timestamp_millis()
        ));
        fs::create_dir_all(&dir).unwrap();

        let opts = EliteExportOptions {
            activate_start_preset: true,
            create_backup: false,
            ..EliteExportOptions::default()
        };
        let mut rep = EliteExportReport::default();
        install_binds_to_dir(&empty_doc, &dir, &opts, &mut rep).unwrap();
        let start_v3 = fs::read_to_string(dir.join("StartPreset.start")).unwrap();
        assert_eq!(start_v3, "Custom\n");

        // MajorVersion >= 4 escribe 4 líneas; X56_ED_BINDINGS_DIR etiqueta runtime como "Custom".
        let mut doc_v4 = BindsDocument::parse(
            "<Root PresetName=\"DeckV4\" MajorVersion=\"4\" MinorVersion=\"2\"></Root>",
        )
        .unwrap();
        doc_v4.set_preset_name("DeckV4").unwrap();
        install_binds_to_dir(&doc_v4, &dir, &opts, &mut rep).unwrap();
        let start_v4 = fs::read_to_string(dir.join("StartPreset.4.start")).unwrap();
        assert_eq!(start_v4, "DeckV4\nDeckV4\nDeckV4\nDeckV4\n");

        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        {
            let _lock = ENV_LOCK.lock().unwrap();
            let _guard = EnvVarGuard::set("X56_ED_BINDINGS_DIR", &dir.to_string_lossy());
            let detected = EliteDangerousAdapter.detect();
            let found = detected
                .into_iter()
                .find(|i| fs::canonicalize(&i.config_dir).ok() == fs::canonicalize(&dir).ok())
                .expect("custom X56_ED_BINDINGS_DIR detected");
            assert_eq!(found.runtime_tag, "Custom");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_to_file_backup_and_inject_target_dir_first() {
        let dir = std::env::temp_dir().join(format!(
            "x56linux_ed_io_{}_{}",
            std::process::id(),
            common::unix_timestamp_millis()
        ));
        fs::create_dir_all(&dir).unwrap();

        let out_file = dir.join("out.binds");
        fs::write(&out_file, "<Root PresetName=\"Prev\" />").unwrap();

        let prof = FullProfile::new("Backup Check");
        let adapter = EliteDangerousAdapter;
        let (_, fixture_path) = example_paths();

        let rep_no_bak = adapter
            .export_to_file(
                &prof,
                Some(&fixture_path),
                &out_file,
                &GameExportOptions {
                    preset_name: Some("NoBak".into()),
                    create_backup: false,
                    ..GameExportOptions::default()
                },
            )
            .unwrap();
        assert_eq!(rep_no_bak.backup_path, None);

        let rep_with_bak = adapter
            .export_to_file(
                &prof,
                Some(&fixture_path),
                &out_file,
                &GameExportOptions {
                    preset_name: Some("WithBak".into()),
                    create_backup: true,
                    ..GameExportOptions::default()
                },
            )
            .unwrap();
        assert!(rep_with_bak
            .backup_path
            .as_ref()
            .is_some_and(|p| p.is_file()));

        // inject con template_path = None debe inspeccionar target_dir primero (preserva acciones/Device existentes).
        let inject_dir = dir.join("target_bindings");
        fs::create_dir_all(&inject_dir).unwrap();
        let target_template = r#"<Root PresetName="LocalTarget" MajorVersion="4" MinorVersion="2">
	<RollAxisRaw>
		<Binding Device="046DC22B" Key="Joy_XAxis" />
	</RollAxisRaw>
	<CustomTargetOnlyAction>
		<Primary Device="Keyboard" Key="Key_F9" />
		<Secondary Device="{NoDevice}" Key="" />
	</CustomTargetOnlyAction>
</Root>
"#;
        fs::write(inject_dir.join("LocalTarget.4.2.binds"), target_template).unwrap();
        fs::write(
            inject_dir.join("StartPreset.4.start"),
            "LocalTarget\nLocalTarget\nLocalTarget\nLocalTarget\n",
        )
        .unwrap();

        let mut nat_prof = FullProfile::new("Inject Native");
        let prog = nat_prof.programming.get_or_insert_with(Default::default);
        prog.set_binding_mode("stick_trigger", BindingMode::Joystick);
        prog.set_cell(
            ModeSlot::M1,
            native_cell("stick_trigger", &["PrimaryFire"], &[]),
        );

        let inj_rep = adapter
            .inject(
                &nat_prof,
                None,
                Some(&inject_dir),
                &GameExportOptions {
                    preset_name: Some("InjectedTarget".into()),
                    create_backup: false,
                    ..GameExportOptions::default()
                },
            )
            .unwrap();
        assert_eq!(inj_rep.native_buttons, vec!["stick_trigger".to_string()]);
        assert_eq!(
            inj_rep.native_actions_updated,
            vec!["PrimaryFire".to_string()]
        );

        let injected_doc =
            BindsDocument::load_from_file(inj_rep.output_path.as_ref().unwrap()).unwrap();
        assert!(injected_doc.actions.contains_key("CustomTargetOnlyAction"));
        assert_eq!(
            injected_doc
                .actions
                .get("PrimaryFire")
                .and_then(|a| a.primary.as_ref())
                .map(|p| p.device.as_str()),
            Some("046DC22B")
        );
        assert_eq!(
            adapter.default_export_file_name("My Preset ñ/1"),
            "My_Preset___1.4.2.binds"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn modifier_slot_non_keyboard_and_interface0_conflict_stripping() {
        let xml = r#"<Root PresetName="ModTest" MajorVersion="4" MinorVersion="2">
	<LandingGearToggle>
		<Primary Device="Keyboard" Key="Key_G">
			<Modifier Device="SaitekX56Joystick" Key="Joy_6" />
		</Primary>
		<Secondary Device="{NoDevice}" Key="" />
	</LandingGearToggle>
</Root>
"#;
        let doc = BindsDocument::parse(xml).unwrap();
        let slot = doc
            .actions
            .get("LandingGearToggle")
            .unwrap()
            .primary
            .as_ref()
            .unwrap();
        assert_eq!(slot.as_keyboard_chord(), None);
        assert_eq!(slot.as_x56_button_id().as_deref(), Some("stick_pinkie"));

        let mut prof = FullProfile::new("Mod Conflict");
        let prog = prof.programming.get_or_insert_with(Default::default);
        prog.set_cell(
            ModeSlot::M1,
            CommandCell {
                button_id: "stick_pinkie".into(),
                name: "Pinkie uinput".into(),
                keys: vec!["Space".into()],
                ..CommandCell::default()
            },
        );

        let audit = audit_profile_against_binds(&prof, &doc);
        assert!(audit
            .interface0_conflicts
            .iter()
            .any(|c| c.button_id == "stick_pinkie"
                && c.ed_actions.contains(&"LandingGearToggle".to_string())));

        let (patched, exp_rep) =
            export_profile_to_binds(&prof, &doc, &EliteExportOptions::default()).unwrap();
        assert!(exp_rep
            .conflicts_stripped
            .contains(&("LandingGearToggle".to_string(), "stick_pinkie".to_string())));
        assert!(audit_profile_against_binds(&prof, &patched)
            .interface0_conflicts
            .is_empty());
    }

    #[test]
    fn native_audit_import_and_export_invariants() {
        // 1. Botón nativo de otro juego no debe fallar en auditoría ED; botón nativo ED debe verificar el .binds.
        let xml = r#"<Root PresetName="NativeAudit" MajorVersion="4" MinorVersion="2">
	<PrimaryFire>
		<Primary Device="SaitekX56Joystick" Key="Joy_1" />
		<Secondary Device="SaitekX56Joystick" Key="Joy_1" />
	</PrimaryFire>
	<LandingGearToggle>
		<Primary Device="Keyboard" Key="Key_L" />
		<Secondary Device="{NoDevice}" Key="" />
	</LandingGearToggle>
	<SecondaryOnlyAction>
		<Primary Device="{NoDevice}" Key="" />
		<Secondary Device="Keyboard" Key="Key_K" />
	</SecondaryOnlyAction>
</Root>
"#;
        let doc = BindsDocument::parse(xml).unwrap();
        let mut prof = FullProfile::new("Multi Sim Native");
        let prog = prof.programming.get_or_insert_with(Default::default);
        prog.default_binding_mode = BindingMode::Joystick;

        // Botón nativo exclusivo de Star Citizen: no debe reportar error en ED.
        let mut sc_only = CommandCell {
            button_id: "stick_btn_b".into(),
            ..CommandCell::default()
        };
        sc_only.set_actions_for_game(
            "star_citizen",
            vec!["spaceship_weapons:v_attack_group2".into()],
        );
        prog.set_cell(ModeSlot::M1, sc_only);

        // Botón nativo ED cuya acción en .binds apunta a Keyboard en lugar de Joy_1 -> mismatch!
        prog.set_cell(
            ModeSlot::M1,
            native_cell(
                "stick_trigger",
                &["LandingGearToggle", "MissingEdAction"],
                &[],
            ),
        );
        // Botón nativo con ID desconocido -> native_binding_errors.
        prog.set_cell(
            ModeSlot::M1,
            native_cell("nonexistent_btn", &["PrimaryFire"], &[]),
        );

        let audit = audit_profile_against_binds(&prof, &doc);
        assert_eq!(audit.native_binding_errors.len(), 1);
        assert!(audit.native_binding_errors[0].contains("nonexistent_btn"));
        assert_eq!(audit.mismatched_ed_actions.len(), 2);
        assert!(!audit.is_clean());

        // 2. ImportToMode { overwrite: false } respeta is_configured(), y overwrite: true resetea modo a Keyboard
        //    preservando game_actions de otros simuladores.
        let mut import_prof = FullProfile::new("Import Native Test");
        let iprog = import_prof.programming.get_or_insert_with(Default::default);
        iprog.set_binding_mode("stick_trigger", BindingMode::Joystick);
        let mut existing_native = native_cell("stick_trigger", &["PrimaryFire"], &[]);
        existing_native.set_actions_for_game("star_citizen", vec!["v_attack_group1".into()]);
        iprog.set_cell(ModeSlot::M1, existing_native);

        // LinkExisting ignora is_native_button y unassigned_keyboard_actions incluye <Secondary> e ignora nativos.
        let link_rep = import_binds_into_profile(
            &mut import_prof,
            &doc,
            ImportMode::LinkExisting {
                sync_keys_from_binds: true,
            },
        )
        .unwrap();
        assert_eq!(link_rep.cells_linked, 0);
        assert_eq!(link_rep.cells_keys_synced, 0);
        assert!(link_rep
            .unassigned_keyboard_actions
            .iter()
            .any(|(act, keys)| act == "SecondaryOnlyAction" && keys == &vec!["K".to_string()]));

        // ImportToMode sobre un .binds que tiene Joy_1 con Keyboard Secondary.
        let joy_and_kb_xml = r#"<Root PresetName="JoyAndKb" MajorVersion="4" MinorVersion="2">
	<PrimaryFire>
		<Primary Device="SaitekX56Joystick" Key="Joy_1" />
		<Secondary Device="Keyboard" Key="Key_F" />
	</PrimaryFire>
</Root>
"#;
        let joy_and_kb = BindsDocument::parse(joy_and_kb_xml).unwrap();
        let rep_no_ov = import_binds_into_profile(
            &mut import_prof,
            &joy_and_kb,
            ImportMode::ImportToMode {
                target_mode: ModeSlot::M1,
                overwrite: false,
            },
        )
        .unwrap();
        assert_eq!(rep_no_ov.cells_skipped, 1);
        assert_eq!(rep_no_ov.cells_imported, 0);

        let rep_ov = import_binds_into_profile(
            &mut import_prof,
            &joy_and_kb,
            ImportMode::ImportToMode {
                target_mode: ModeSlot::M1,
                overwrite: true,
            },
        )
        .unwrap();
        assert_eq!(rep_ov.cells_imported, 1);
        let iprog = import_prof.programming.as_ref().unwrap();
        assert_eq!(
            iprog.binding_mode_for("stick_trigger"),
            BindingMode::Keyboard
        );
        let cell = iprog.get_cell(ModeSlot::M1, "stick_trigger").unwrap();
        assert_eq!(
            cell.actions_for_game("star_citizen"),
            vec!["v_attack_group1".to_string()]
        );

        // 3. export_profile_to_binds: Step 2 no sobrescribe acciones reclamadas por Step 1;
        //    set_action_primary_joystick limpia <Secondary> si duplica exactamente (Device, Key).
        let mut exp_prof = FullProfile::new("Step1 Claims");
        let eprog = exp_prof.programming.get_or_insert_with(Default::default);
        eprog.set_binding_mode("stick_trigger", BindingMode::Joystick);
        eprog.set_cell(
            ModeSlot::M1,
            native_cell("stick_trigger", &["PrimaryFire"], &[]),
        );
        eprog.set_cell(
            ModeSlot::M1,
            native_cell("thr_sw_3", &["PrimaryFire", "LandingGearToggle"], &["L"]),
        );

        let (exp_doc, exp_rep) =
            export_profile_to_binds(&exp_prof, &doc, &EliteExportOptions::default()).unwrap();
        assert_eq!(
            exp_rep.native_actions_updated,
            vec!["PrimaryFire".to_string()]
        );
        assert_eq!(
            exp_rep.actions_updated,
            vec!["LandingGearToggle".to_string()]
        );
        let fire = exp_doc.actions.get("PrimaryFire").unwrap();
        assert_eq!(
            fire.primary
                .as_ref()
                .and_then(BindingSlot::as_x56_button_id)
                .as_deref(),
            Some("stick_trigger")
        );
        // <Secondary> duplicado (SaitekX56Joystick, Joy_1) fue limpiado a {NoDevice}.
        assert!(fire.secondary.as_ref().is_some_and(BindingSlot::is_empty));
    }

    #[test]
    fn action_catalog_extracts_bindable_actions_sorted_and_deduped() {
        let adapter = EliteDangerousAdapter;
        let catalog = adapter.action_catalog().expect("ED action catalog");
        assert_eq!(catalog.game, GameId::EliteDangerous);
        assert!(!catalog.actions.is_empty());

        let ids: Vec<&str> = catalog.actions.iter().map(|a| a.id.as_str()).collect();
        assert!(ids.contains(&"LandingGearToggle"));
        assert!(ids.contains(&"PrimaryFire"));
        assert!(!ids.contains(&"YawAxisRaw"));
        assert!(!ids.contains(&"RollAxisRaw"));

        for item in &catalog.actions {
            assert!(!item.id.is_empty());
            assert_eq!(item.label, item.id);
            assert_eq!(item.category, None);
        }

        let unique: BTreeSet<&str> = ids.iter().copied().collect();
        assert_eq!(
            unique.len(),
            ids.len(),
            "ED catalog must not contain duplicate ids"
        );
        assert!(
            catalog.actions.windows(2).all(|w| w[0].id < w[1].id),
            "ED catalog must be strictly sorted by id"
        );

        let second = adapter
            .action_catalog()
            .expect("ED action catalog second call");
        assert_eq!(catalog, second);
    }

    #[test]
    fn export_native_button_preserves_other_contexts_from_template() {
        let xml = r#"<Root PresetName="ContextsTest" MajorVersion="4" MinorVersion="2" KeyboardLayout="en-US">
  <PrimaryFire>
    <Primary Device="{NoDevice}" Key="" />
    <Secondary Device="{NoDevice}" Key="" />
  </PrimaryFire>
  <StaleFlightAction>
    <Primary Device="SaitekX56Joystick" Key="Joy_1" />
    <Secondary Device="{NoDevice}" Key="" />
  </StaleFlightAction>
  <UI_Select>
    <Primary Device="SaitekX56Joystick" Key="Joy_1" />
    <Secondary Device="Keyboard" Key="Key_Space" />
  </UI_Select>
  <ExplorationFSSZoomIn>
    <Primary Device="SaitekX56Joystick" Key="Joy_1" />
    <Secondary Device="{NoDevice}" Key="" />
  </ExplorationFSSZoomIn>
  <HeadLookReset>
    <Primary Device="{NoDevice}" Key="" />
    <Secondary Device="{NoDevice}" Key="" />
  </HeadLookReset>
  <CamTranslateZHold>
    <Primary Device="SaitekX56Throttle" Key="Joy_32" />
    <Secondary Device="{NoDevice}" Key="" />
  </CamTranslateZHold>
</Root>"#;
        let template = BindsDocument::parse(xml).expect("parse template");

        let mut prof = FullProfile::new("Preserve Contexts");
        let prog = prof.programming.get_or_insert_with(Default::default);
        prog.set_binding_mode("stick_trigger", BindingMode::Joystick);
        prog.set_cell(
            ModeSlot::M1,
            native_cell("stick_trigger", &["PrimaryFire"], &[]),
        );
        prog.set_binding_mode("thr_ministick_push", BindingMode::Joystick);
        prog.set_cell(
            ModeSlot::M1,
            native_cell("thr_ministick_push", &["HeadLookReset"], &[]),
        );

        let (doc, _) = export_profile_to_binds(&prof, &template, &EliteExportOptions::default())
            .expect("export");

        // Misma categoría (`ShipFlight`) no declarada en el perfil -> se limpia.
        let stale = doc.actions.get("StaleFlightAction").unwrap();
        assert!(stale.primary.as_ref().is_some_and(BindingSlot::is_empty));

        // Contextos distintos (`UiMenu`, `ExplorationScanner`, `GalaxyMap`) -> se preservan.
        let ui_select = doc.actions.get("UI_Select").unwrap();
        assert_eq!(
            ui_select
                .primary
                .as_ref()
                .and_then(BindingSlot::as_x56_button_id)
                .as_deref(),
            Some("stick_trigger")
        );
        assert_eq!(
            ui_select
                .secondary
                .as_ref()
                .and_then(BindingSlot::as_keyboard_chord)
                .map(|c| c.display_string()),
            Some("Space".to_string())
        );

        let fss_zoom = doc.actions.get("ExplorationFSSZoomIn").unwrap();
        assert_eq!(
            fss_zoom
                .primary
                .as_ref()
                .and_then(BindingSlot::as_x56_button_id)
                .as_deref(),
            Some("stick_trigger")
        );

        let cam_z = doc.actions.get("CamTranslateZHold").unwrap();
        assert_eq!(
            cam_z
                .primary
                .as_ref()
                .and_then(BindingSlot::as_x56_button_id)
                .as_deref(),
            Some("thr_ministick_push")
        );
    }

    #[test]
    fn hybrid_profile_exports_ui_select_and_ui_back_on_trigger_and_btn_a() {
        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let toml_path = manifest_dir
            .join("..")
            .join("..")
            .join("examples")
            .join("elite_dangerous_native_hybrid.toml");
        let prof = FullProfile::load_from_file(&toml_path).expect("load hybrid profile");
        let template = BindsDocument::builtin_template().expect("builtin template");

        let (doc, _) = export_profile_to_binds(&prof, &template, &EliteExportOptions::default())
            .expect("export hybrid profile");

        assert_eq!(
            doc.actions
                .get("UI_Select")
                .and_then(|b| b.primary.as_ref())
                .and_then(BindingSlot::as_x56_button_id)
                .as_deref(),
            Some("stick_trigger")
        );
        assert_eq!(
            doc.actions
                .get("UI_Back")
                .and_then(|b| b.primary.as_ref())
                .and_then(BindingSlot::as_x56_button_id)
                .as_deref(),
            Some("stick_btn_a")
        );

        let audit = audit_profile_against_binds(&prof, &doc);
        assert!(
            audit.interface0_conflicts.is_empty(),
            "sin conflictos Interfaz 0: {:?}",
            audit.interface0_conflicts
        );
        assert!(
            audit.mismatched_ed_actions.is_empty(),
            "sin desajustes en acciones nativas: {:?}",
            audit.mismatched_ed_actions
        );
        assert!(
            audit.native_binding_errors.is_empty(),
            "sin errores de binding nativo: {:?}",
            audit.native_binding_errors
        );
    }

    #[test]
    fn hybrid_profile_exports_mode_switches_and_uinput_actions_onto_empty_template() {
        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let toml_path = manifest_dir
            .join("..")
            .join("..")
            .join("examples")
            .join("elite_dangerous_native_hybrid.toml");
        let prof = FullProfile::load_from_file(&toml_path).expect("load hybrid profile");
        let bare = BindsDocument::parse(
            r#"<Root PresetName="Bare" MajorVersion="4" MinorVersion="2" KeyboardLayout="es-ES"></Root>"#,
        )
        .expect("parse bare template");

        let (doc, report) =
            export_profile_to_binds(&prof, &bare, &EliteExportOptions::default()).expect("export");

        assert_eq!(
            report.unlinked_cells,
            vec![
                (ModeSlot::M1, "thr_h4_left".to_string()),
                (ModeSlot::M2, "stick_pinkie".to_string()),
                (ModeSlot::M2, "thr_h4_down".to_string()),
            ]
        );

        let expected_keys = [
            ("FocusLeftPanel", "1"),
            ("FocusCommsPanel", "2"),
            ("FocusRadarPanel", "3"),
            ("FocusRightPanel", "4"),
            ("GalaxyMapOpen", "LShift + M"),
            ("SystemMapOpen", "LCtrl + M"),
            ("OpenCodexGoToDiscovery", "LCtrl + K"),
            ("ExplorationFSSEnter", "F1"),
            ("Hyperspace", "J"),
            ("ToggleFlightAssist", "Z"),
            ("OrbitLinesToggle", "O"),
        ];
        for (action, expected_chord) in expected_keys {
            let actual = doc
                .actions
                .get(action)
                .and_then(|b| b.primary.as_ref())
                .and_then(BindingSlot::as_keyboard_chord)
                .map(|c| c.display_string());
            assert_eq!(
                actual.as_deref(),
                Some(expected_chord),
                "acción '{action}' debe quedar con tecla '{expected_chord}'"
            );
        }

        let expected_native = [
            ("CycleNextPanel", "thr_scroll_fwd"),
            ("RadarIncreaseRange", "thr_scroll_fwd"),
            ("ExplorationFSSZoomIn", "thr_scroll_fwd"),
            ("CyclePreviousPanel", "thr_scroll_bck"),
            ("RadarDecreaseRange", "thr_scroll_bck"),
            ("ExplorationFSSZoomOut", "thr_scroll_bck"),
            ("CycleNextPage", "thr_k1_up"),
            ("CyclePreviousPage", "thr_k1_down"),
        ];
        for (action, expected_btn) in expected_native {
            let actual = doc
                .actions
                .get(action)
                .and_then(|b| b.primary.as_ref())
                .and_then(BindingSlot::as_x56_button_id);
            assert_eq!(
                actual.as_deref(),
                Some(expected_btn),
                "acción '{action}' debe quedar en botón nativo '{expected_btn}'"
            );
        }

        let audit = audit_profile_against_binds(&prof, &doc);
        assert!(
            audit.interface0_conflicts.is_empty(),
            "sin conflictos Interfaz 0: {:?}",
            audit.interface0_conflicts
        );
        assert!(
            audit.mismatched_ed_actions.is_empty(),
            "sin desajustes en acciones: {:?}",
            audit.mismatched_ed_actions
        );
        assert!(
            audit.native_binding_errors.is_empty(),
            "sin errores nativos: {:?}",
            audit.native_binding_errors
        );
    }
}
