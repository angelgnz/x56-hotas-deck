//! Adaptador de X-Plane 11/12 (`X-Plane Keys.prf`, `X-Plane Joystick Settings.prf`,
//! `control profiles/*.prf`) para `x56linux`.
//!
//! Soporta autodetección nativa y Steam en Linux (`~/X-Plane 12`, `~/X-Plane 11`,
//! `steamapps/common`), sub-objetivos por perfil en `control profiles/`,
//! parser y parcheador `.prf` sin pérdidas (formatos de 3 y 4 tokens + `_joy_BUTN_use<N>`),
//! auditoría de conflictos de Interfaz 0, importación/vinculación hacia TOML y
//! exportación/inyección con respaldo `.bak` y activación de `X-Plane Keys.prf`.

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

/// Plantilla integrada de X-Plane 11/12 (`examples/X56DeckXPlane.prf`).
pub const BUILTIN_XPLANE_TEMPLATE_PRF: &str =
    include_str!("../../../../examples/X56DeckXPlane.prf");

const XPLANE_GAME_SLUG: &str = "xplane";
const XPLANE_NONE_CMD: &str = "sim/none/none";

// ---------------------------------------------------------------------------
// Autodetección Linux Nativo / Steam
// ---------------------------------------------------------------------------

/// Detecta carpetas `Output/preferences` de X-Plane 11/12 en Linux nativo y Steam.
pub fn detect_xplane_installations() -> Vec<GameInstallation> {
    let mut candidates: Vec<(PathBuf, String)> = Vec::new();

    if let Ok(env_dir) = std::env::var("X56_XPLANE_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            let sub = p.join("Output/preferences");
            if sub.is_dir() {
                candidates.push((sub, "Custom".to_string()));
            }
            candidates.push((p, "Custom".to_string()));
        }
    }

    if let Ok(home) = std::env::var("HOME") {
        let h = PathBuf::from(home);
        candidates.push((
            h.join("X-Plane 12/Output/preferences"),
            "Linux Nativo (X-Plane 12)".to_string(),
        ));
        candidates.push((
            h.join("X-Plane 11/Output/preferences"),
            "Linux Nativo (X-Plane 11)".to_string(),
        ));
    }

    for steam_dir in steam_common_game_dirs("X-Plane 12") {
        candidates.push((
            steam_dir.join("Output/preferences"),
            "Steam (X-Plane 12)".to_string(),
        ));
    }
    for steam_dir in steam_common_game_dirs("X-Plane 11") {
        candidates.push((
            steam_dir.join("Output/preferences"),
            "Steam (X-Plane 11)".to_string(),
        ));
    }

    let mut installations = Vec::new();
    for (dir, runtime_tag) in dedup_canonical_dirs(candidates) {
        if let Ok(inst) = inspect_xplane_dir(&dir, &runtime_tag) {
            installations.push(inst);
        }
    }
    installations
}

/// Inspecciona una carpeta `Output/preferences` de X-Plane 11/12.
pub fn inspect_xplane_dir(dir: &Path, runtime_tag: &str) -> Result<GameInstallation, GameError> {
    if !dir.is_dir() {
        return Err(GameError::ConfigDirNotFound(GameId::XPlane));
    }

    let mut files = Vec::new();
    let mut active_file: Option<PathBuf> = None;
    let mut sub_targets = Vec::new();

    let keys_path = dir.join("X-Plane Keys.prf");
    if keys_path.is_file() {
        active_file = Some(keys_path.clone());
        files.push(GameBindingFile {
            path: keys_path,
            file_name: "X-Plane Keys.prf".to_string(),
            label: "X-Plane Keys.prf (Active)".to_string(),
            version_label: Some("keys".to_string()),
            is_active: true,
        });
    }

    let joy_path = dir.join("X-Plane Joystick Settings.prf");
    if joy_path.is_file() {
        let is_active = active_file.is_none();
        if is_active {
            active_file = Some(joy_path.clone());
        }
        files.push(GameBindingFile {
            path: joy_path,
            file_name: "X-Plane Joystick Settings.prf".to_string(),
            label: "X-Plane Joystick Settings.prf".to_string(),
            version_label: Some("joystick".to_string()),
            is_active,
        });
    }

    let profiles_dir = dir.join("control profiles");
    if profiles_dir.is_dir() {
        if let Ok(entries) = fs::read_dir(&profiles_dir) {
            let mut profile_files = Vec::new();
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let Some(file_name) = path.file_name().and_then(|n| n.to_str()).map(String::from)
                else {
                    continue;
                };
                if file_name.contains(".bak") || !file_name.to_ascii_lowercase().ends_with(".prf") {
                    continue;
                }
                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&file_name)
                    .to_string();
                sub_targets.push(stem.clone());
                profile_files.push(GameBindingFile {
                    path,
                    file_name,
                    label: format!("Profile: {stem}"),
                    version_label: Some("control_profile".to_string()),
                    is_active: false,
                });
            }
            profile_files.sort_by(|a, b| a.file_name.cmp(&b.file_name));
            sub_targets.sort();
            sub_targets.dedup();
            if active_file.is_none() {
                if let Some(first) = profile_files.first_mut() {
                    first.is_active = true;
                    active_file = Some(first.path.clone());
                }
            }
            files.extend(profile_files);
        }
    }

    if let Ok(entries) = fs::read_dir(dir) {
        let mut extra_prfs = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(file_name) = path.file_name().and_then(|n| n.to_str()).map(String::from)
            else {
                continue;
            };
            if file_name == "X-Plane Keys.prf"
                || file_name == "X-Plane Joystick Settings.prf"
                || file_name.contains(".bak")
            {
                continue;
            }
            let low = file_name.to_ascii_lowercase();
            if !low.ends_with(".prf") && !low.ends_with(".joy") {
                continue;
            }
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&file_name)
                .to_string();
            extra_prfs.push(GameBindingFile {
                path,
                file_name,
                label: stem,
                version_label: Some("prf".to_string()),
                is_active: false,
            });
        }
        extra_prfs.sort_by(|a, b| a.file_name.cmp(&b.file_name));
        if active_file.is_none() {
            if let Some(first) = extra_prfs.first_mut() {
                first.is_active = true;
                active_file = Some(first.path.clone());
            }
        }
        files.extend(extra_prfs);
    }

    Ok(GameInstallation {
        game: GameId::XPlane,
        config_dir: dir.to_path_buf(),
        runtime_tag: runtime_tag.to_string(),
        active_file,
        files,
        sub_targets,
        warnings: Vec::new(),
    })
}

// ---------------------------------------------------------------------------
// Traducción bidireccional de teclas y botones X56 (X-Plane 11/12)
// ---------------------------------------------------------------------------

/// Convierte un nombre de tecla de `x56linux` al token de X-Plane `.prf`.
pub fn x56_key_to_xplane_key(name: &str) -> Option<&'static str> {
    let up = name.trim().to_ascii_uppercase();
    let n = up.strip_prefix("KEY_").unwrap_or(&up);
    let xp = match n {
        "ESC" | "ESCAPE" => "ESCAPE",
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
        "BACKSPACE" | "BACK" => "BACK",
        "TAB" => "TAB",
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
        "ENTER" | "RETURN" => "RETURN",
        "CTRL" | "CONTROL" | "LCTRL" | "LEFTCTRL" | "LEFTCONTROL" | "RCTRL" | "RIGHTCTRL"
        | "RIGHTCONTROL" => "CTRL",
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
        "SHIFT" | "LSHIFT" | "LEFTSHIFT" | "RSHIFT" | "RIGHTSHIFT" => "SHIFT",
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
        "KPASTERISK" | "NUMMULTIPLY" => "NUMPAD-*",
        "ALT" | "LALT" | "LEFTALT" | "RALT" | "RIGHTALT" | "ALTGR" => "ALT",
        "SPACE" | "SPACEBAR" => "SPACE",
        "CAPSLOCK" => "CAPSLOCK",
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
        "F11" => "F11",
        "F12" => "F12",
        "NUMLOCK" => "NUMLOCK",
        "SCROLLLOCK" => "SCROLLLOCK",
        "KP7" | "NUM7" | "NUMPAD7" | "NUMPAD-7" => "NUMPAD-7",
        "KP8" | "NUM8" | "NUMPAD8" | "NUMPAD-8" => "NUMPAD-8",
        "KP9" | "NUM9" | "NUMPAD9" | "NUMPAD-9" => "NUMPAD-9",
        "KPMINUS" | "NUMMINUS" | "NUMSUBTRACT" => "NUMPAD--",
        "KP4" | "NUM4" | "NUMPAD4" | "NUMPAD-4" => "NUMPAD-4",
        "KP5" | "NUM5" | "NUMPAD5" | "NUMPAD-5" => "NUMPAD-5",
        "KP6" | "NUM6" | "NUMPAD6" | "NUMPAD-6" => "NUMPAD-6",
        "KPPLUS" | "NUMPLUS" | "NUMADD" => "NUMPAD-+",
        "KP1" | "NUM1" | "NUMPAD1" | "NUMPAD-1" => "NUMPAD-1",
        "KP2" | "NUM2" | "NUMPAD2" | "NUMPAD-2" => "NUMPAD-2",
        "KP3" | "NUM3" | "NUMPAD3" | "NUMPAD-3" => "NUMPAD-3",
        "KP0" | "NUM0" | "NUMPAD0" | "NUMPAD-0" => "NUMPAD-0",
        "KPDOT" | "NUMDOT" | "NUMDECIMAL" => "NUMPAD-.",
        "KPENTER" | "NUMENTER" => "NUMPAD-ENTER",
        "KPSLASH" | "NUMDIVIDE" => "NUMPAD-/",
        "SYSRQ" | "PRINTSCREEN" | "PRTSC" | "PRINT" => "PRINT",
        "HOME" => "HOME",
        "UP" | "ARROWUP" => "UP",
        "PAGEUP" | "PGUP" | "PRIOR" => "PRIOR",
        "LEFT" | "ARROWLEFT" => "LEFT",
        "RIGHT" | "ARROWRIGHT" => "RIGHT",
        "END" => "END",
        "DOWN" | "ARROWDOWN" => "DOWN",
        "PAGEDOWN" | "PGDN" | "NEXT" => "NEXT",
        "INSERT" | "INS" => "INSERT",
        "DELETE" | "DEL" => "DELETE",
        "PAUSE" | "BREAK" => "PAUSE",
        _ => return None,
    };
    Some(xp)
}

/// Convierte un token de tecla de X-Plane `.prf` al nombre canónico en `x56linux`.
pub fn xplane_key_to_x56_key(xp_key: &str) -> Option<&'static str> {
    let up = xp_key.trim().to_ascii_uppercase();
    let x56 = match up.as_str() {
        "ESCAPE" | "ESC" => "Esc",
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
        "BACK" | "BACKSPACE" => "Backspace",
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
        "[" | "LBRACKET" => "[",
        "]" | "RBRACKET" => "]",
        "RETURN" | "ENTER" => "Enter",
        "CTRL" | "CONTROL" | "LCTRL" | "RCTRL" => "LCtrl",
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
        "SHIFT" | "LSHIFT" | "RSHIFT" => "LShift",
        "\\" | "BACKSLASH" => "\\",
        "Z" => "Z",
        "X" => "X",
        "C" => "C",
        "V" => "V",
        "B" => "B",
        "N" => "N",
        "M" => "M",
        "," | "COMMA" => ",",
        "." | "PERIOD" => ".",
        "/" | "SLASH" => "/",
        "NUMPAD-*" | "MULTIPLY" => "KPAsterisk",
        "ALT" | "MENU" | "LALT" | "RALT" => "LAlt",
        "SPACE" => "Space",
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
        "F11" => "F11",
        "F12" => "F12",
        "NUMLOCK" => "NumLock",
        "SCROLLLOCK" => "ScrollLock",
        "NUMPAD-7" | "NUMPAD7" | "KP7" => "KP7",
        "NUMPAD-8" | "NUMPAD8" | "KP8" => "KP8",
        "NUMPAD-9" | "NUMPAD9" | "KP9" => "KP9",
        "NUMPAD--" | "SUBTRACT" => "KPMinus",
        "NUMPAD-4" | "NUMPAD4" | "KP4" => "KP4",
        "NUMPAD-5" | "NUMPAD5" | "KP5" => "KP5",
        "NUMPAD-6" | "NUMPAD6" | "KP6" => "KP6",
        "NUMPAD-+" | "ADD" => "KPPlus",
        "NUMPAD-1" | "NUMPAD1" | "KP1" => "KP1",
        "NUMPAD-2" | "NUMPAD2" | "KP2" => "KP2",
        "NUMPAD-3" | "NUMPAD3" | "KP3" => "KP3",
        "NUMPAD-0" | "NUMPAD0" | "KP0" => "KP0",
        "NUMPAD-." | "DECIMAL" => "KPDot",
        "NUMPAD-ENTER" => "KPEnter",
        "NUMPAD-/" | "DIVIDE" => "KPSlash",
        "PRINT" | "SYSRQ" => "SysRq",
        "HOME" => "Home",
        "UP" => "Up",
        "PRIOR" | "PAGEUP" | "PGUP" => "PageUp",
        "LEFT" => "Left",
        "RIGHT" => "Right",
        "END" => "End",
        "DOWN" => "Down",
        "NEXT" | "PAGEDOWN" | "PGDN" => "PageDown",
        "INSERT" | "INS" => "Insert",
        "DELETE" | "DEL" => "Delete",
        "PAUSE" => "Pause",
        _ => return None,
    };
    Some(x56)
}

fn canonicalize_xplane_key(token: &str) -> Option<&'static str> {
    let x56 = xplane_key_to_x56_key(token)?;
    x56_key_to_xplane_key(x56)
}

fn is_xplane_modifier(tok: &str) -> bool {
    matches!(tok, "CTRL" | "SHIFT" | "ALT")
}

fn xplane_modifier_rank(tok: &str) -> (u8, &str) {
    let rank = match tok {
        "CTRL" => 0,
        "SHIFT" => 1,
        "ALT" => 2,
        _ => 3,
    };
    (rank, tok)
}

fn parse_modifier_token_list(mod_tokens: &[&str]) -> Option<Vec<String>> {
    let mut mods = Vec::new();
    for raw in mod_tokens {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("<NONE>")
            || trimmed.eq_ignore_ascii_case("NONE")
        {
            continue;
        }
        for part in trimmed.split('+') {
            let up = part.trim().to_ascii_uppercase();
            if up.is_empty() || up == "<NONE>" || up == "NONE" {
                continue;
            }
            let canon = match up.as_str() {
                "CTRL" | "CONTROL" | "LCTRL" | "RCTRL" => "CTRL",
                "SHIFT" | "LSHIFT" | "RSHIFT" => "SHIFT",
                "ALT" | "MENU" | "LALT" | "RALT" => "ALT",
                _ => return None,
            };
            mods.push(canon.to_string());
        }
    }
    mods.sort_by(|a, b| xplane_modifier_rank(a).cmp(&xplane_modifier_rank(b)));
    mods.dedup();
    Some(mods)
}

/// Acorde de teclado normalizado en formato X-Plane `.prf` (`KEY` + `CTRL`/`SHIFT`/`ALT`/`<NONE>`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct XPlaneKeyChord {
    pub key: String,
    pub modifiers: Vec<String>,
}

impl XPlaneKeyChord {
    pub fn normalized(key: impl Into<String>, mut modifiers: Vec<String>) -> Self {
        modifiers.sort_by(|a, b| xplane_modifier_rank(a).cmp(&xplane_modifier_rank(b)));
        modifiers.dedup();
        Self {
            key: key.into(),
            modifiers,
        }
    }

    pub fn from_x56_keys(keys: &[String]) -> Result<Self, GameError> {
        if keys.is_empty() {
            return Err(GameError::InvalidInput(
                "cannot convert empty key chord for X-Plane".into(),
            ));
        }

        let mut translated = Vec::with_capacity(keys.len());
        for k in keys {
            let xp = x56_key_to_xplane_key(k)
                .ok_or_else(|| GameError::InvalidInput(format!("unsupported X-Plane key '{k}'")))?;
            translated.push(xp.to_string());
        }

        let mut modifiers = Vec::new();
        let mut primary: Option<String> = None;
        for (idx, tok) in translated.iter().enumerate() {
            let is_last = idx + 1 == translated.len();
            if is_xplane_modifier(tok) && (!is_last || primary.is_some()) {
                modifiers.push(tok.clone());
            } else if let Some(prev) = primary.replace(tok.clone()) {
                modifiers.push(prev);
            }
        }

        let key = primary.ok_or_else(|| {
            GameError::InvalidInput("cannot convert empty key chord for X-Plane".into())
        })?;
        Ok(Self::normalized(key, modifiers))
    }

    /// Parsea un acorde a partir de token de tecla y tokens de modificadores de una línea `.prf`.
    pub fn parse_tokens(key_tok: &str, mod_tokens: &[&str]) -> Option<Self> {
        let key = canonicalize_xplane_key(key_tok)?;
        let modifiers = parse_modifier_token_list(mod_tokens)?;
        Some(Self::normalized(key, modifiers))
    }

    /// Devuelve `(KEY, MODS)` para serializar en formato `.prf` de 3 tokens.
    pub fn to_prf_tokens(&self) -> (String, String) {
        let mods = if self.modifiers.is_empty() {
            "<NONE>".to_string()
        } else {
            self.modifiers.join("+")
        };
        (self.key.clone(), mods)
    }

    pub fn to_x56_keys(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.modifiers.len() + 1);
        for m in &self.modifiers {
            out.push(
                xplane_key_to_x56_key(m)
                    .map(String::from)
                    .unwrap_or_else(|| m.clone()),
            );
        }
        out.push(
            xplane_key_to_x56_key(&self.key)
                .map(String::from)
                .unwrap_or_else(|| self.key.clone()),
        );
        out
    }

    pub fn display_string(&self) -> String {
        self.to_x56_keys().join(" + ")
    }
}

/// Resuelve el índice `N` de `_joy_BUTN_use<N>` al `button_id` de `x56-core`.
///
/// `0..=32` se mapea a Stick; `33..` se mapea a Throttle (o a Stick módulo 33 si `single_unit`).
pub fn xplane_joy_button_to_button_id(btn_num: u16, single_unit: bool) -> Option<String> {
    let (kind, idx) = if btn_num <= 32 {
        (DeviceKind::Stick, btn_num as u8)
    } else if single_unit {
        (DeviceKind::Stick, (btn_num % 33) as u8)
    } else {
        (DeviceKind::Throttle, ((btn_num - 33) % 33) as u8)
    };

    catalog_for_device(kind)
        .into_iter()
        .find(|d| d.index == idx)
        .map(|d| d.id)
}

// ---------------------------------------------------------------------------
// Parser sin pérdidas y parcheador quirúrgico para `.prf`
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XPlaneKeyBinding {
    pub command: String,
    pub chord: XPlaneKeyChord,
    pub four_token: bool,
    pub line_index: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XPlaneJoyBinding {
    pub button_num: u16,
    pub command: String,
    pub line_index: usize,
}

/// Documento `.prf` de X-Plane 11/12 con mutaciones quirúrgicas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XPlanePrfDocument {
    pub raw_text: String,
    pub single_unit: bool,
    pub key_bindings: BTreeMap<String, Vec<XPlaneKeyBinding>>,
    pub joy_buttons: BTreeMap<u16, XPlaneJoyBinding>,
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

fn format_xplane_key_line(chord: &XPlaneKeyChord, command: &str, four_token: bool) -> String {
    if !four_token {
        let (key, mods) = chord.to_prf_tokens();
        return format!("{key} {mods} {command}");
    }
    match chord.modifiers.as_slice() {
        [] => format!("{} <NONE> <NONE> {command}", chord.key),
        [m1] => format!("{} {m1} <NONE> {command}", chord.key),
        [m1, m2] => format!("{} {m1} {m2} {command}", chord.key),
        many => {
            let split_at = many.len() - 1;
            let first = many[..split_at].join("+");
            let second = &many[split_at];
            format!("{} {first} {second} {command}", chord.key)
        }
    }
}

type ParsedPrf = (
    bool,
    BTreeMap<String, Vec<XPlaneKeyBinding>>,
    BTreeMap<u16, XPlaneJoyBinding>,
);

fn parse_xplane_prf(text: &str) -> Result<ParsedPrf, GameError> {
    if text.trim().is_empty() {
        return Err(GameError::InvalidInput("empty X-Plane .prf file".into()));
    }

    let mut key_bindings: BTreeMap<String, Vec<XPlaneKeyBinding>> = BTreeMap::new();
    let mut joy_buttons: BTreeMap<u16, XPlaneJoyBinding> = BTreeMap::new();
    let mut has_dev0 = false;
    let mut has_dev1 = false;

    for (idx, raw_line) in text.lines().enumerate() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed == "I" || trimmed == "A" {
            continue;
        }

        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        if tokens.len() == 2 && tokens[1].eq_ignore_ascii_case("Version") {
            continue;
        }

        if let Some(first) = tokens.first() {
            if first.starts_with("_joy_DEV0") {
                has_dev0 = true;
                continue;
            }
            if first.starts_with("_joy_DEV1") {
                has_dev1 = true;
                continue;
            }
            if let Some(num_str) = first.strip_prefix("_joy_BUTN_use") {
                if let Ok(btn_num) = num_str.parse::<u16>() {
                    if let Some(cmd) = tokens.get(1) {
                        joy_buttons.insert(
                            btn_num,
                            XPlaneJoyBinding {
                                button_num: btn_num,
                                command: (*cmd).to_string(),
                                line_index: idx,
                            },
                        );
                    }
                }
                continue;
            }
            if first.starts_with('_') {
                continue;
            }
        }

        if tokens.len() == 3 {
            let (key_tok, mod_tok, cmd_tok) = (tokens[0], tokens[1], tokens[2]);
            if !cmd_tok.eq_ignore_ascii_case("<NONE>") {
                if let Some(chord) = XPlaneKeyChord::parse_tokens(key_tok, &[mod_tok]) {
                    key_bindings
                        .entry(cmd_tok.to_string())
                        .or_default()
                        .push(XPlaneKeyBinding {
                            command: cmd_tok.to_string(),
                            chord,
                            four_token: false,
                            line_index: idx,
                        });
                }
            }
        } else if tokens.len() == 4 {
            let (key_tok, mod1_tok, mod2_tok, cmd_tok) =
                (tokens[0], tokens[1], tokens[2], tokens[3]);
            if !cmd_tok.eq_ignore_ascii_case("<NONE>") {
                if let Some(chord) = XPlaneKeyChord::parse_tokens(key_tok, &[mod1_tok, mod2_tok]) {
                    key_bindings
                        .entry(cmd_tok.to_string())
                        .or_default()
                        .push(XPlaneKeyBinding {
                            command: cmd_tok.to_string(),
                            chord,
                            four_token: true,
                            line_index: idx,
                        });
                }
            }
        }
    }

    let single_unit = has_dev0 && !has_dev1;
    Ok((single_unit, key_bindings, joy_buttons))
}

impl XPlanePrfDocument {
    pub fn parse(text: &str) -> Result<Self, GameError> {
        let (single_unit, key_bindings, joy_buttons) = parse_xplane_prf(text)?;
        Ok(Self {
            raw_text: text.to_string(),
            single_unit,
            key_bindings,
            joy_buttons,
        })
    }

    pub fn load_from_file(path: impl AsRef<Path>) -> Result<Self, GameError> {
        let path_ref = path.as_ref();
        let text = fs::read_to_string(path_ref).map_err(|source| GameError::Io {
            path: path_ref.to_path_buf(),
            source,
        })?;
        Self::parse(&text)
    }

    pub fn builtin_template() -> Result<Self, GameError> {
        Self::parse(BUILTIN_XPLANE_TEMPLATE_PRF)
    }

    pub fn to_prf_text(&self) -> &str {
        &self.raw_text
    }

    fn resync(&mut self) -> Result<(), GameError> {
        let (single_unit, key_bindings, joy_buttons) = parse_xplane_prf(&self.raw_text)?;
        self.single_unit = single_unit;
        self.key_bindings = key_bindings;
        self.joy_buttons = joy_buttons;
        Ok(())
    }

    pub fn resolve_command_key(&self, spec: &str) -> Option<String> {
        let trimmed = spec.trim();
        if self.key_bindings.contains_key(trimmed) {
            return Some(trimmed.to_string());
        }
        self.key_bindings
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

    /// Parchea o inserta el enlace de teclado para una ruta de comando X-Plane.
    pub fn set_command_key_binding(
        &mut self,
        command: &str,
        chord: &XPlaneKeyChord,
    ) -> Result<(), GameError> {
        let clean_cmd = command.trim();
        if clean_cmd.is_empty() {
            return Err(GameError::InvalidInput("empty X-Plane command path".into()));
        }

        if let Some(resolved_cmd) = self.resolve_command_key(clean_cmd) {
            if let Some(first) = self
                .key_bindings
                .get(&resolved_cmd)
                .and_then(|list| list.first())
                .cloned()
            {
                let new_line = format_xplane_key_line(chord, &first.command, first.four_token);
                self.rewrite_line(first.line_index, &new_line);
                return self.resync();
            }
        }

        if !self.raw_text.is_empty() && !self.raw_text.ends_with('\n') {
            self.raw_text.push('\n');
        }
        let new_line = format_xplane_key_line(chord, clean_cmd, false);
        self.raw_text.push_str(&new_line);
        self.raw_text.push('\n');
        self.resync()
    }

    /// Resetea a `sim/none/none` la línea `_joy_BUTN_use<N>` conflictiva.
    pub fn clear_joy_button(&mut self, button_num: u16) -> Result<bool, GameError> {
        let Some(jb) = self.joy_buttons.get(&button_num).cloned() else {
            return Ok(false);
        };
        if jb.command.eq_ignore_ascii_case(XPLANE_NONE_CMD) || jb.command.trim().is_empty() {
            return Ok(false);
        }
        let new_line = format!("_joy_BUTN_use{} {XPLANE_NONE_CMD}", jb.button_num);
        self.rewrite_line(jb.line_index, &new_line);
        self.resync()?;
        Ok(true)
    }
}

// ---------------------------------------------------------------------------
// Auditoría, Importación, Exportación e Inyección
// ---------------------------------------------------------------------------

fn is_active_xplane_cmd(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case(XPLANE_NONE_CMD)
}

fn build_xplane_keyboard_index(doc: &XPlanePrfDocument) -> BTreeMap<XPlaneKeyChord, Vec<String>> {
    let mut index: BTreeMap<XPlaneKeyChord, Vec<String>> = BTreeMap::new();
    for (cmd, bindings) in &doc.key_bindings {
        if !is_active_xplane_cmd(cmd) {
            continue;
        }
        for b in bindings {
            let list = index.entry(b.chord.clone()).or_default();
            if !list.contains(cmd) {
                list.push(cmd.clone());
            }
        }
    }
    index
}

fn bindings_match_chord(bindings: &[XPlaneKeyBinding], chord: &XPlaneKeyChord) -> bool {
    bindings.iter().any(|b| &b.chord == chord)
}

fn describe_command_keyboard(bindings: &[XPlaneKeyBinding]) -> String {
    if bindings.is_empty() {
        "{unassigned}".to_string()
    } else {
        bindings
            .iter()
            .map(|b| b.chord.display_string())
            .collect::<Vec<_>>()
            .join(" / ")
    }
}

pub fn audit_profile_against_xplane(
    profile: &FullProfile,
    doc: &XPlanePrfDocument,
) -> GameAuditReport {
    let mut report = GameAuditReport {
        game: GameId::XPlane,
        preset_name: "X-Plane Keys.prf".to_string(),
        keyboard_layout: None,
        ..GameAuditReport::default()
    };

    let chord_index = build_xplane_keyboard_index(doc);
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

                let cell_actions = cell.actions_for_game(XPLANE_GAME_SLUG);
                if !cell_actions.is_empty() {
                    report.explicit_actions_count += 1;
                }

                if cell.is_sequence() {
                    let mut all_ok = true;
                    for step in cell.effective_steps() {
                        match XPlaneKeyChord::from_x56_keys(&step.keys) {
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

                let Ok(chord) = XPlaneKeyChord::from_x56_keys(&cell.keys) else {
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
                    for cmd_spec in &cell_actions {
                        let resolved = doc
                            .resolve_command_key(cmd_spec)
                            .and_then(|k| doc.key_bindings.get(&k));
                        match resolved {
                            Some(list) if bindings_match_chord(list, &chord) => {}
                            Some(list) => {
                                all_match = false;
                                report.mismatched_actions.push(ActionMismatch {
                                    mode,
                                    button_id: button_id.clone(),
                                    action: cmd_spec.clone(),
                                    toml_keys: chord.display_string(),
                                    game_keys: describe_command_keyboard(list),
                                });
                            }
                            None => {
                                all_match = false;
                                report.mismatched_actions.push(ActionMismatch {
                                    mode,
                                    button_id: button_id.clone(),
                                    action: cmd_spec.clone(),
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
    for jb in doc.joy_buttons.values() {
        if !is_active_xplane_cmd(&jb.command) {
            continue;
        }
        if let Some(btn_id) = xplane_joy_button_to_button_id(jb.button_num, doc.single_unit) {
            let list = joy_actions_by_btn.entry(btn_id).or_default();
            if !list.contains(&jb.command) {
                list.push(jb.command.clone());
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

pub fn import_xplane_into_profile(
    profile: &mut FullProfile,
    doc: &XPlanePrfDocument,
    mode: ImportMode,
) -> Result<GameImportReport, GameError> {
    let mut report = GameImportReport {
        game: GameId::XPlane,
        ..GameImportReport::default()
    };
    let chord_index = build_xplane_keyboard_index(doc);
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
                    let current_actions = cell.actions_for_game(XPLANE_GAME_SLUG);
                    if sync_keys_from_binds && !current_actions.is_empty() {
                        if let Some(first_cmd) = current_actions.first() {
                            if let Some(first_binding) = doc
                                .resolve_command_key(first_cmd)
                                .and_then(|k| doc.key_bindings.get(&k))
                                .and_then(|v| v.first())
                            {
                                let new_keys = first_binding.chord.to_x56_keys();
                                if new_keys != cell.keys {
                                    cell.keys = new_keys;
                                    report.cells_keys_synced += 1;
                                }
                            }
                        }
                    }

                    if current_actions.is_empty() {
                        if let Ok(chord) = XPlaneKeyChord::from_x56_keys(&cell.keys) {
                            if let Some(actions) = chord_index.get(&chord) {
                                cell.set_actions_for_game(XPLANE_GAME_SLUG, actions.clone());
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
            for jb in doc.joy_buttons.values() {
                if !is_active_xplane_cmd(&jb.command) {
                    continue;
                }
                if let Some(btn_id) = xplane_joy_button_to_button_id(jb.button_num, doc.single_unit)
                {
                    let list = joy_to_actions.entry(btn_id).or_default();
                    if !list.contains(&jb.command) {
                        list.push(jb.command.clone());
                    }
                }
            }

            let target_bindings = prog.bindings_for_mut(target_mode);
            for (button_id, actions) in joy_to_actions {
                let mut found_chord: Option<XPlaneKeyChord> = None;
                for cmd in &actions {
                    if let Some(b) = doc.key_bindings.get(cmd).and_then(|v| v.first()) {
                        found_chord = Some(b.chord.clone());
                        break;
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
                    .and_then(|s| s.rsplit('/').next())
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
                new_cell.set_actions_for_game(XPLANE_GAME_SLUG, actions);
                target_bindings.cells.insert(button_id, new_cell);
                report.cells_imported += 1;
            }
        }
    }

    if profile.target_game.is_none() {
        profile.target_game = Some(XPLANE_GAME_SLUG.to_string());
    }

    let assigned_chords: BTreeSet<XPlaneKeyChord> = ModeSlot::ALL
        .into_iter()
        .flat_map(|m| prog.bindings_for(m).cells.values())
        .filter(|c| c.is_assigned() && !c.is_sequence())
        .filter_map(|c| XPlaneKeyChord::from_x56_keys(&c.keys).ok())
        .collect();

    for (cmd, bindings) in &doc.key_bindings {
        if !is_active_xplane_cmd(cmd) {
            continue;
        }
        if let Some(first) = bindings.first() {
            if !assigned_chords.contains(&first.chord) {
                report
                    .unassigned_keyboard_actions
                    .push((cmd.clone(), first.chord.to_x56_keys()));
            }
        }
    }

    Ok(report)
}

pub fn export_profile_to_xplane(
    profile: &FullProfile,
    template: &XPlanePrfDocument,
    opts: &GameExportOptions,
) -> Result<(XPlanePrfDocument, GameExportReport), GameError> {
    let mut doc = template.clone();
    let preset_name = opts
        .preset_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("X56DeckXPlane")
        .to_string();

    let mut report = GameExportReport {
        game: GameId::XPlane,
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

                let cell_actions = cell.actions_for_game(XPLANE_GAME_SLUG);
                if cell_actions.is_empty() {
                    if !cell.is_sequence() {
                        report.unlinked_cells.push((mode, button_id.clone()));
                    }
                    continue;
                }
                if cell.is_sequence() {
                    continue;
                }

                let chord = XPlaneKeyChord::from_x56_keys(&cell.keys)?;
                for cmd_spec in &cell_actions {
                    doc.set_command_key_binding(cmd_spec, &chord)?;
                    if !report.actions_updated.contains(cmd_spec) {
                        report.actions_updated.push(cmd_spec.clone());
                    }
                }
            }
        }
    }

    if opts.strip_conflicting_interface0 && !uinput_buttons.is_empty() {
        let mut to_clear: Vec<(u16, String, String)> = Vec::new();
        for jb in doc.joy_buttons.values() {
            if !is_active_xplane_cmd(&jb.command) {
                continue;
            }
            if let Some(btn_id) = xplane_joy_button_to_button_id(jb.button_num, doc.single_unit) {
                if uinput_buttons.contains(&btn_id) {
                    to_clear.push((jb.button_num, jb.command.clone(), btn_id));
                }
            }
        }

        for (btn_num, cmd, btn_id) in to_clear {
            if doc.clear_joy_button(btn_num)? {
                report.conflicts_stripped.push((cmd, btn_id));
            }
        }
    }

    Ok((doc, report))
}

pub fn install_xplane_to_dir(
    doc: &XPlanePrfDocument,
    dir: &Path,
    opts: &GameExportOptions,
    report: &mut GameExportReport,
) -> Result<PathBuf, GameError> {
    let sub_target = opts
        .sub_target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let output_path = if let Some(st) = sub_target {
        let profiles_dir = dir.join("control profiles");
        fs::create_dir_all(&profiles_dir).map_err(|source| GameError::Io {
            path: profiles_dir.clone(),
            source,
        })?;
        let stem = sanitize_file_stem(st, "X56DeckXPlane");
        profiles_dir.join(format!("{stem}.prf"))
    } else {
        fs::create_dir_all(dir).map_err(|source| GameError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        let stem = sanitize_file_stem(&report.preset_name, "X56DeckXPlane");
        dir.join(format!("{stem}.prf"))
    };

    if opts.create_backup {
        report.backup_path = backup_file_if_exists(&output_path)?;
    }

    fs::write(&output_path, doc.to_prf_text()).map_err(|source| GameError::Io {
        path: output_path.clone(),
        source,
    })?;
    report.output_path = Some(output_path.clone());

    if opts.activate_preset {
        let keys_path = dir.join("X-Plane Keys.prf");
        if keys_path == output_path {
            report.preset_backup = report.backup_path.clone();
            report.preset_activated = true;
        } else {
            if opts.create_backup {
                report.preset_backup = backup_file_if_exists(&keys_path)?;
            }
            fs::write(&keys_path, doc.to_prf_text()).map_err(|source| GameError::Io {
                path: keys_path,
                source,
            })?;
            report.preset_activated = true;
        }
    }

    Ok(output_path)
}

// ---------------------------------------------------------------------------
// Adaptador GameAdapter para X-Plane 11/12
// ---------------------------------------------------------------------------

/// Adaptador unificado [`GameAdapter`] para X-Plane 11/12 (`.prf`).
pub struct XPlaneAdapter;

impl XPlaneAdapter {
    pub fn descriptor_static() -> GameDescriptor {
        GameDescriptor {
            id: GameId::XPlane,
            slug: GameId::XPlane.slug(),
            short_code: GameId::XPlane.short_code(),
            name: GameId::XPlane.display_name(),
            native_format: ".prf / Joystick Configs",
            platform_hint: "Linux Nativo / Steam",
            capabilities: GameCapabilities {
                implemented: true,
                supports_auto_detect: true,
                supports_audit: true,
                supports_import: true,
                supports_export: true,
                supports_inject: true,
                supports_sub_target: true,
                supports_start_preset: true,
                supports_strip_interface0: true,
                file_extensions: &["prf", "joy"],
            },
        }
    }

    fn resolve_xplane_doc(
        file_path: Option<&Path>,
        sub_target: Option<&str>,
    ) -> Result<XPlanePrfDocument, GameError> {
        if let Some(path) = file_path {
            return XPlanePrfDocument::load_from_file(path);
        }
        let installations = detect_xplane_installations();
        if let Some(st) = sub_target.map(str::trim).filter(|s| !s.is_empty()) {
            let stem = sanitize_file_stem(st, "X56DeckXPlane");
            for inst in &installations {
                let candidate = inst
                    .config_dir
                    .join("control profiles")
                    .join(format!("{stem}.prf"));
                if candidate.is_file() {
                    return XPlanePrfDocument::load_from_file(candidate);
                }
            }
        }
        for inst in installations {
            if let Some(active) = inst.active_file {
                return XPlanePrfDocument::load_from_file(active);
            }
        }
        XPlanePrfDocument::builtin_template()
    }
}

impl GameAdapter for XPlaneAdapter {
    fn descriptor(&self) -> GameDescriptor {
        Self::descriptor_static()
    }

    fn detect(&self) -> Vec<GameInstallation> {
        detect_xplane_installations()
    }

    fn audit(
        &self,
        profile: &FullProfile,
        file_path: Option<&Path>,
    ) -> Result<GameAuditReport, GameError> {
        let doc = Self::resolve_xplane_doc(file_path, None)?;
        Ok(audit_profile_against_xplane(profile, &doc))
    }

    fn import(
        &self,
        profile: &mut FullProfile,
        file_path: Option<&Path>,
        opts: &GameImportOptions,
    ) -> Result<GameImportReport, GameError> {
        let doc = Self::resolve_xplane_doc(file_path, opts.sub_target.as_deref())?;
        import_xplane_into_profile(profile, &doc, opts.mode)
    }

    fn export_to_file(
        &self,
        profile: &FullProfile,
        template_path: Option<&Path>,
        output_path: &Path,
        opts: &GameExportOptions,
    ) -> Result<GameExportReport, GameError> {
        let template = Self::resolve_xplane_doc(template_path, opts.sub_target.as_deref())?;
        let (doc, mut report) = export_profile_to_xplane(profile, &template, opts)?;
        fs::write(output_path, doc.to_prf_text()).map_err(|source| GameError::Io {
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
            detect_xplane_installations()
                .into_iter()
                .next()
                .map(|i| i.config_dir)
                .ok_or(GameError::ConfigDirNotFound(GameId::XPlane))?
        };

        let template = if let Some(tp) = template_path {
            XPlanePrfDocument::load_from_file(tp)?
        } else if let Some(st) = opts
            .sub_target
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let stem = sanitize_file_stem(st, "X56DeckXPlane");
            let sub_prf = dir.join("control profiles").join(format!("{stem}.prf"));
            if sub_prf.is_file() {
                XPlanePrfDocument::load_from_file(&sub_prf)?
            } else {
                let keys_prf = dir.join("X-Plane Keys.prf");
                if keys_prf.is_file() {
                    XPlanePrfDocument::load_from_file(&keys_prf)?
                } else {
                    XPlanePrfDocument::builtin_template()?
                }
            }
        } else {
            let keys_prf = dir.join("X-Plane Keys.prf");
            if keys_prf.is_file() {
                XPlanePrfDocument::load_from_file(&keys_prf)?
            } else {
                XPlanePrfDocument::builtin_template()?
            }
        };

        let (doc, mut report) = export_profile_to_xplane(profile, &template, opts)?;
        let _written = install_xplane_to_dir(&doc, &dir, opts, &mut report)?;
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buttons::{is_valid_key_name, ProgrammingProfile};
    use crate::games::common::unix_timestamp_secs;

    #[test]
    fn key_translation_and_three_four_token_prf_parsing() {
        let pairs = [
            ("G", "G"),
            ("Space", "SPACE"),
            ("Enter", "RETURN"),
            ("Backspace", "BACK"),
            ("Esc", "ESCAPE"),
            ("Tab", "TAB"),
            ("PageUp", "PRIOR"),
            ("PageDown", "NEXT"),
            ("KP0", "NUMPAD-0"),
            ("KP9", "NUMPAD-9"),
            ("F1", "F1"),
            ("F12", "F12"),
            ("LCtrl", "CTRL"),
            ("LShift", "SHIFT"),
            ("LAlt", "ALT"),
        ];
        for (x56, xp) in pairs {
            assert_eq!(x56_key_to_xplane_key(x56), Some(xp));
            let back = xplane_key_to_x56_key(xp).expect("maps back to x56");
            assert!(
                is_valid_key_name(back),
                "key '{back}' must be valid for uinput"
            );
        }

        let prf = "\
I
1005 Version
G <NONE> sim/flight_controls/landing_gear_toggle
F <NONE> <NONE> sim/flight_controls/flaps_down
L CTRL+SHIFT sim/lights/landing_lights_toggle
R SHIFT CTRL sim/lights/taxi_lights_toggle
";
        let doc = XPlanePrfDocument::parse(prf).expect("parses 3 & 4 token prf");
        let gear = doc
            .key_bindings
            .get("sim/flight_controls/landing_gear_toggle")
            .unwrap();
        assert!(!gear[0].four_token);
        assert_eq!(gear[0].chord.key, "G");
        assert!(gear[0].chord.modifiers.is_empty());

        let flaps = doc
            .key_bindings
            .get("sim/flight_controls/flaps_down")
            .unwrap();
        assert!(flaps[0].four_token);
        assert_eq!(flaps[0].chord.key, "F");
        assert!(flaps[0].chord.modifiers.is_empty());

        let landing = doc
            .key_bindings
            .get("sim/lights/landing_lights_toggle")
            .unwrap();
        assert_eq!(landing[0].chord.modifiers, vec!["CTRL", "SHIFT"]);
        assert_eq!(landing[0].chord.to_x56_keys(), vec!["LCtrl", "LShift", "L"]);

        let taxi = doc
            .key_bindings
            .get("sim/lights/taxi_lights_toggle")
            .unwrap();
        assert!(taxi[0].four_token);
        assert_eq!(taxi[0].chord.modifiers, vec!["CTRL", "SHIFT"]);
    }

    #[test]
    fn joy_butn_use_detects_and_resets_conflicts_to_sim_none_none() {
        let mut prof = FullProfile::new("X-Plane Pilot");
        let prog = prof
            .programming
            .get_or_insert_with(ProgrammingProfile::default);

        // Stick trigger (_joy_BUTN_use0) and Throttle E (_joy_BUTN_use33)
        prog.set_cell(
            ModeSlot::M1,
            CommandCell {
                button_id: "stick_trigger".into(),
                name: "Fire Guns".into(),
                keys: vec!["LShift".into(), "Space".into()],
                steps: Vec::new(),
                ed_actions: Vec::new(),
                game_actions: BTreeMap::new(),
            },
        );
        prog.set_cell(
            ModeSlot::M1,
            CommandCell {
                button_id: "thr_btn_e".into(),
                name: "Speedbrakes".into(),
                keys: vec!["T".into()],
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
        gear.set_actions_for_game(
            XPLANE_GAME_SLUG,
            vec!["sim/flight_controls/landing_gear_toggle".into()],
        );
        prog.set_cell(ModeSlot::M1, gear);

        let template = XPlanePrfDocument::builtin_template().expect("builtin X-Plane template");
        let pre_audit = audit_profile_against_xplane(&prof, &template);
        assert!(pre_audit
            .interface0_conflicts
            .iter()
            .any(|c| c.button_id == "stick_trigger"));
        assert!(pre_audit
            .interface0_conflicts
            .iter()
            .any(|c| c.button_id == "thr_btn_e"));
        // _joy_BUTN_use2 is sim/none/none and must be skipped
        assert!(!pre_audit
            .native_hold_buttons
            .iter()
            .any(|n| n.button_id == "stick_btn_b"));
        assert!(pre_audit
            .mismatched_actions
            .iter()
            .any(|m| m.action == "sim/flight_controls/landing_gear_toggle"));

        let opts = GameExportOptions {
            preset_name: Some("MyXPPreset".into()),
            strip_conflicting_interface0: true,
            ..GameExportOptions::default()
        };
        let (exported, exp_report) = export_profile_to_xplane(&prof, &template, &opts).unwrap();
        assert_eq!(exp_report.conflicts_stripped.len(), 2);
        assert!(exported
            .to_prf_text()
            .contains("_joy_BUTN_use0 sim/none/none"));
        assert!(exported
            .to_prf_text()
            .contains("_joy_BUTN_use33 sim/none/none"));
        assert!(exported
            .to_prf_text()
            .contains("G CTRL sim/flight_controls/landing_gear_toggle"));
        // Untouched button remains active
        assert!(exported
            .to_prf_text()
            .contains("_joy_BUTN_use1 sim/weapons/fire_missiles"));

        let reparsed = XPlanePrfDocument::parse(exported.to_prf_text()).unwrap();
        let post_audit = audit_profile_against_xplane(&prof, &reparsed);
        assert!(post_audit.interface0_conflicts.is_empty());
        assert!(post_audit.mismatched_actions.is_empty());
    }

    #[test]
    fn link_edit_export_reaudit_and_inject_subtarget_with_activation_and_backup() {
        let mut prof = FullProfile::new("XP Link Test");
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
                name: "Lights".into(),
                keys: vec!["LCtrl".into(), "LShift".into(), "L".into()],
                steps: Vec::new(),
                ed_actions: Vec::new(),
                game_actions: BTreeMap::new(),
            },
        );

        let adapter = XPlaneAdapter;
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
            .expect("XP link import succeeds");
        assert_eq!(import_rep.cells_linked, 2);
        assert_eq!(prof.target_game.as_deref(), Some(XPLANE_GAME_SLUG));

        // Edit chord on linked cell -> export -> reaudit
        if let Some(cell) = prof
            .programming
            .as_mut()
            .and_then(|p| p.bindings_for_mut(ModeSlot::M1).cells.get_mut("thr_sw_5"))
        {
            cell.keys = vec!["LAlt".into(), "L".into()];
        }

        let unique = format!(
            "x56linux_xp_test_{}_{}",
            std::process::id(),
            unix_timestamp_secs()
        );
        let prefs_dir = std::env::temp_dir().join(unique);
        let profiles_dir = prefs_dir.join("control profiles");
        fs::create_dir_all(&profiles_dir).unwrap();
        fs::write(
            prefs_dir.join("X-Plane Keys.prf"),
            BUILTIN_XPLANE_TEMPLATE_PRF,
        )
        .unwrap();
        fs::write(
            profiles_dir.join("Cessna_172.prf"),
            BUILTIN_XPLANE_TEMPLATE_PRF,
        )
        .unwrap();

        let opts = GameExportOptions {
            preset_name: Some("X56XP".into()),
            sub_target: Some("Cessna_172".into()),
            activate_preset: true,
            create_backup: true,
            ..GameExportOptions::default()
        };
        let exp_rep = adapter
            .inject(&prof, None, Some(&prefs_dir), &opts)
            .expect("inject succeeds");

        assert!(exp_rep
            .output_path
            .as_ref()
            .is_some_and(|p| p.ends_with("control profiles/Cessna_172.prf") && p.is_file()));
        assert!(exp_rep.backup_path.as_ref().is_some_and(|p| p.is_file()));
        assert!(exp_rep.preset_activated);
        assert!(exp_rep.preset_backup.as_ref().is_some_and(|p| p.is_file()));

        let active_keys = prefs_dir.join("X-Plane Keys.prf");
        let reaudit = adapter
            .audit(&prof, Some(&active_keys))
            .expect("reaudit ok");
        assert!(reaudit.is_clean());

        let inst = inspect_xplane_dir(&prefs_dir, "Test").unwrap();
        assert!(inst.sub_targets.contains(&"Cessna_172".to_string()));
        assert!(inst
            .active_file
            .as_ref()
            .is_some_and(|p| p.ends_with("X-Plane Keys.prf")));

        let _ = fs::remove_dir_all(&prefs_dir);
    }
}
