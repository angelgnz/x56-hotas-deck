//! Adaptador de Star Citizen (`actionmaps.xml` / `Controls/Mappings/*.xml`) para `x56linux`.
//!
//! Soporta autodetección de prefijos Wine / Lutris / LUG-Helper en Linux (`LIVE`, `PTU`, `EPTU`),
//! detección dinámica de instancias Stick/Throttle (`js1` / `js2`) mediante `<options Product="...">`,
//! parser y parcheador XML sin pérdidas para `<ActionMaps>`, auditoría de conflictos con Interfaz 0,
//! vinculación/importación hacia TOML y exportación/inyección con copia de seguridad `.bak`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use x56_hid::DeviceKind;

use crate::buttons::{catalog_for_device, BindingMode, CommandCell, ModeSlot};
use crate::profile::FullProfile;

use super::common;
use super::elite::ImportMode;
use super::xml::{self, Span};
use super::{
    ActionCatalog, ActionItem, ActionMismatch, CellActionLink, GameAdapter, GameAuditReport,
    GameBindingFile, GameCapabilities, GameDescriptor, GameError, GameExportOptions,
    GameExportReport, GameId, GameImportOptions, GameImportReport, GameInstallation,
    Interface0Conflict, MissingKeyIssue, NativeHoldInfo,
};

/// Plantilla integrada de Star Citizen (`examples/X56DeckStarCitizen.xml`).
pub const BUILTIN_SC_TEMPLATE_XML: &str =
    include_str!("../../../../examples/X56DeckStarCitizen.xml");

const SC_GAME_SLUG: &str = "star_citizen";
const SC_CHANNELS: [&str; 4] = ["LIVE", "PTU", "EPTU", "TECH-PREVIEW"];

// ---------------------------------------------------------------------------
// Autodetección Wine / Lutris / LUG-Helper
// ---------------------------------------------------------------------------

fn expand_home_prefix(val: &str, home: Option<&Path>) -> PathBuf {
    if let Some(h) = home {
        if val == "~" {
            return h.to_path_buf();
        }
        if let Some(rest) = val.strip_prefix("~/") {
            return h.join(rest);
        }
        if let Some(rest) = val
            .strip_prefix("$HOME/")
            .or_else(|| val.strip_prefix("${HOME}/"))
        {
            return h.join(rest);
        }
    }
    PathBuf::from(val)
}

fn strip_lug_quotes(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        inner
    } else if let Some(inner) = trimmed
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
    {
        inner
    } else {
        trimmed.split('#').next().unwrap_or(trimmed).trim()
    }
}

fn parse_lug_helper_config(content: &str, home: Option<&Path>) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut prefixes = Vec::new();
    let mut base_dirs = Vec::new();

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let trimmed = trimmed
            .strip_prefix("export ")
            .map(str::trim_start)
            .unwrap_or(trimmed);
        let Some((raw_key, raw_val)) = trimmed.split_once('=') else {
            continue;
        };
        let key = raw_key.trim().to_ascii_lowercase();
        let val = strip_lug_quotes(raw_val).trim();
        if val.is_empty() {
            continue;
        }
        let path = expand_home_prefix(val, home);
        match key.as_str() {
            "wine_prefix" | "wineprefix" | "sc_prefix" | "prefix" => {
                prefixes.push(path);
            }
            "game_path" | "sc_path" | "install_dir" | "sc_dir" | "sc_install_dir"
            | "star_citizen_dir" => {
                if path.join("drive_c").is_dir() {
                    prefixes.push(path);
                } else {
                    base_dirs.push(path);
                }
            }
            _ => {}
        }
    }

    (prefixes, base_dirs)
}

fn push_sc_prefix_candidates(
    prefix: &Path,
    tag_label: &str,
    win_users: &[String],
    candidate_dirs: &mut Vec<(PathBuf, String)>,
) {
    if !prefix.is_dir() {
        return;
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
        candidate_dirs.push((program_files_dir, format!("{tag_label} ({channel})")));

        for win_user in win_users {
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
            candidate_dirs.push((saved_games_dir, format!("{tag_label} ({channel})")));
        }
    }
}

/// Detecta carpetas `USER/Client/0` de Star Citizen en prefijos Linux (Wine / Lutris / LUG).
pub fn detect_sc_installations() -> Vec<GameInstallation> {
    let mut candidate_dirs: Vec<(PathBuf, String)> = Vec::new();

    if let Ok(env_user_dir) = std::env::var("X56_SC_USER_DIR") {
        let trimmed = env_user_dir.trim();
        if !trimmed.is_empty() {
            candidate_dirs.push((PathBuf::from(trimmed), "Custom".to_string()));
        }
    }

    let mut tagged_prefixes: Vec<(PathBuf, &str)> = Vec::new();
    if let Ok(env_prefix) = std::env::var("X56_SC_PREFIX") {
        let trimmed = env_prefix.trim();
        if !trimmed.is_empty() {
            tagged_prefixes.push((PathBuf::from(trimmed), "Wine / Lutris"));
        }
    }

    let home_path = std::env::var("HOME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    let mut lug_config_paths = Vec::new();
    if let Ok(xdg_cfg) = std::env::var("XDG_CONFIG_HOME") {
        let trimmed = xdg_cfg.trim();
        if !trimmed.is_empty() {
            lug_config_paths.push(PathBuf::from(trimmed).join("starcitizen-lug/config"));
        }
    }
    if let Some(ref h) = home_path {
        lug_config_paths.push(h.join(".config/starcitizen-lug/config"));
    }

    let mut lug_base_dirs = Vec::new();
    for cfg_path in lug_config_paths {
        if let Ok(content) = fs::read_to_string(&cfg_path) {
            let (prefixes, base_dirs) = parse_lug_helper_config(&content, home_path.as_deref());
            for p in prefixes {
                tagged_prefixes.push((p, "LUG-Helper"));
            }
            lug_base_dirs.extend(base_dirs);
        }
    }

    if let Ok(wineprefix) = std::env::var("WINEPREFIX") {
        let trimmed = wineprefix.trim();
        if !trimmed.is_empty() {
            tagged_prefixes.push((PathBuf::from(trimmed), "Wine"));
        }
    }

    if let Some(ref h) = home_path {
        tagged_prefixes.push((h.join("Games/star-citizen"), "Wine / Lutris"));
        tagged_prefixes.push((h.join("Games/StarCitizen"), "Wine / Lutris"));
        tagged_prefixes.push((h.join("lutris/prefix/star-citizen"), "Wine / Lutris"));
        tagged_prefixes.push((h.join("StarCitizen"), "Wine / Lutris"));
    }

    for base in lug_base_dirs {
        candidate_dirs.push((base.clone(), "LUG-Helper".to_string()));
        candidate_dirs.push((base.join("USER/Client/0"), "LUG-Helper".to_string()));
        for channel in SC_CHANNELS {
            candidate_dirs.push((
                base.join(channel).join("USER/Client/0"),
                format!("LUG-Helper ({channel})"),
            ));
        }
    }

    let linux_user = std::env::var("USER")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "steamuser".to_string());
    let mut win_users = vec![linux_user];
    if !win_users.iter().any(|u| u == "steamuser") {
        win_users.push("steamuser".to_string());
    }

    for (prefix, tag_label) in tagged_prefixes {
        push_sc_prefix_candidates(&prefix, tag_label, &win_users, &mut candidate_dirs);
    }

    let mut installations = Vec::new();
    for (dir, runtime_tag) in common::dedup_canonical_dirs(candidate_dirs) {
        if let Ok(inst) = inspect_sc_user_dir(&dir, &runtime_tag) {
            installations.push(inst);
        }
    }

    installations
}

fn resolve_sc_dirs(dir: &Path) -> (PathBuf, Option<PathBuf>) {
    let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    let parent_name = dir
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or_default();

    if name.eq_ignore_ascii_case("Mappings") {
        if parent_name.eq_ignore_ascii_case("Controls") {
            if let Some(user_dir) = dir.parent().and_then(|p| p.parent()) {
                return (
                    dir.to_path_buf(),
                    Some(user_dir.join("Profiles/default/actionmaps.xml")),
                );
            }
        }
        return (dir.to_path_buf(), None);
    }

    if name.eq_ignore_ascii_case("default") && parent_name.eq_ignore_ascii_case("Profiles") {
        if let Some(user_dir) = dir.parent().and_then(|p| p.parent()) {
            return (
                user_dir.join("Controls/Mappings"),
                Some(dir.join("actionmaps.xml")),
            );
        }
        return (dir.to_path_buf(), Some(dir.join("actionmaps.xml")));
    }

    (
        dir.join("Controls/Mappings"),
        Some(dir.join("Profiles/default/actionmaps.xml")),
    )
}

/// Inspecciona una carpeta `USER/Client/0` (o `Controls/Mappings` / `Profiles/default`) de Star Citizen.
pub fn inspect_sc_user_dir(dir: &Path, runtime_tag: &str) -> Result<GameInstallation, GameError> {
    if !dir.is_dir() {
        return Err(GameError::ConfigDirNotFound(GameId::StarCitizen));
    }

    let mut files = Vec::new();
    let mut active_file: Option<PathBuf> = None;

    let (resolved_mappings_dir, resolved_live_path) = resolve_sc_dirs(dir);
    let live_actionmaps = resolved_live_path.filter(|p| p.is_file()).or_else(|| {
        let dir_name = dir.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        if dir_name.eq_ignore_ascii_case("Mappings") {
            None
        } else {
            let direct = dir.join("actionmaps.xml");
            direct.is_file().then_some(direct)
        }
    });

    if let Some(live_path) = live_actionmaps {
        let label = fs::read_to_string(&live_path)
            .ok()
            .and_then(|xml| extract_sc_profile_name(&xml))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Live actionmaps.xml".to_string());
        active_file = Some(live_path.clone());
        files.push(GameBindingFile {
            path: live_path,
            file_name: "actionmaps.xml".to_string(),
            label,
            version_label: Some("live".to_string()),
            is_active: true,
        });
    }

    let mappings_dir = resolved_mappings_dir
        .is_dir()
        .then_some(resolved_mappings_dir);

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
    let root = xml::find_root_element(xml, "ActionMaps").ok()?;
    if let Some(name) = root
        .attr(xml, "profileName")
        .filter(|s| !s.trim().is_empty())
    {
        return Some(name);
    }
    if !root.self_closing {
        if let Some(ui_span) = xml::direct_children(xml, root.inner_start, root.inner_end)
            .ok()?
            .into_iter()
            .find(|c| c.name(xml) == "CustomisationUIHeader")
        {
            return ui_span.attr(xml, "label").filter(|s| !s.trim().is_empty());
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
        "META" | "SUPER" | "WIN" | "LWIN" | "LEFTWIN" | "LMETA" | "LEFTMETA" | "CMD" => "lwin",
        "RMETA" | "RIGHTMETA" | "RWIN" | "RIGHTWIN" => "rwin",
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
        "lwin" | "lmeta" | "meta" => "Meta",
        "rwin" | "rmeta" => "RMeta",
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
    let prefix = trimmed.get(..2)?;
    if !prefix.eq_ignore_ascii_case("kb") {
        return None;
    }
    let rest = trimmed.get(2..)?;
    let us_idx = rest.find('_')?;
    if us_idx > 0 && rest[..us_idx].chars().all(|c| c.is_ascii_digit()) {
        return Some(&rest[us_idx + 1..]);
    }
    None
}

fn is_kb_rebind_input(input: &str) -> bool {
    input
        .trim()
        .split('+')
        .next()
        .is_some_and(|first| strip_kb_prefix(first).is_some())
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
        if trimmed.is_empty() {
            return None;
        }
        // Asegura que el primer token lleva prefijo `kb<N>_` (insensible a mayúsculas).
        let first = trimmed.split('+').next()?;
        let _first_stripped = strip_kb_prefix(first)?;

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

fn parse_sc_joy_token_with_instance(
    token: &str,
    instance_map: &BTreeMap<u8, DeviceKind>,
) -> Option<(u8, String)> {
    let trimmed = token.trim().to_ascii_lowercase();
    let rest = trimmed.strip_prefix("js")?;
    let us_idx = rest.find('_')?;
    let inst: u8 = rest.get(..us_idx)?.parse().ok()?;
    let key_part = rest.get(us_idx + 1..)?;

    let kind = if instance_map.is_empty() {
        match inst {
            1 => DeviceKind::Stick,
            2 => DeviceKind::Throttle,
            _ => return None,
        }
    } else {
        *instance_map.get(&inst)?
    };

    let target_index: u8 = if let Some(num_str) = key_part.strip_prefix("button") {
        let n: u8 = num_str.parse().ok()?;
        if n >= 100 {
            return None;
        }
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
        .map(|d| (inst, d.id))
}

/// Resuelve todos los `button_id` de `x56-core` presentes en un `input="..."` de Star Citizen
/// (incluyendo combos con `+` como `"js1_button6+js1_button2"` o `"kb1_lalt+js1_button1"`).
pub fn sc_joy_input_to_button_ids(
    input: &str,
    instance_map: &BTreeMap<u8, DeviceKind>,
) -> Vec<String> {
    let mut out = Vec::new();
    for part in input.split('+') {
        if let Some((_, btn_id)) = parse_sc_joy_token_with_instance(part, instance_map) {
            if !out.contains(&btn_id) {
                out.push(btn_id);
            }
        }
    }
    out
}

/// Resuelve un `input="jsX_buttonY"` o `"jsX_hat1_up"` (o combo con `+`) de Star Citizen
/// al `button_id` de `x56-core`.
pub fn sc_joy_input_to_button_id(
    input: &str,
    instance_map: &BTreeMap<u8, DeviceKind>,
) -> Option<String> {
    sc_joy_input_to_button_ids(input, instance_map)
        .into_iter()
        .next()
}

fn extract_matching_js_instance(
    input: &str,
    target_button_id: &str,
    instance_map: &BTreeMap<u8, DeviceKind>,
) -> Option<u8> {
    for part in input.split('+') {
        if let Some((inst, btn_id)) = parse_sc_joy_token_with_instance(part, instance_map) {
            if btn_id == target_button_id {
                return Some(inst);
            }
        }
    }
    None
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

type ParsedSc = (
    String,
    BTreeMap<u8, DeviceKind>,
    BTreeMap<String, ScActionEntry>,
);

fn parse_sc_xml(xml: &str) -> Result<ParsedSc, GameError> {
    let root = xml::find_root_element(xml, "ActionMaps")?;
    let mut profile_name = root.attr(xml, "profileName").unwrap_or_default();
    let mut joystick_instances = BTreeMap::new();
    let mut actions = BTreeMap::new();

    if !root.self_closing {
        for child in xml::direct_children(xml, root.inner_start, root.inner_end)? {
            let cname = child.name(xml);

            if cname == "CustomisationUIHeader" && profile_name.is_empty() {
                if let Some(lbl) = child.attr(xml, "label") {
                    profile_name = lbl;
                }
            } else if cname == "options" {
                let opt_type = child.attr(xml, "type").unwrap_or_default();
                if opt_type.eq_ignore_ascii_case("joystick") {
                    if let (Some(inst_str), Some(product)) =
                        (child.attr(xml, "instance"), child.attr(xml, "Product"))
                    {
                        if let Ok(inst) = inst_str.trim().parse::<u8>() {
                            if let Some(kind) = common::detect_x56_device_kind(&product) {
                                joystick_instances.insert(inst, kind);
                            }
                        }
                    }
                }
            } else if cname == "actionmap" && !child.self_closing {
                let map_name = child.attr(xml, "name").unwrap_or_default();
                for act_span in xml::direct_children(xml, child.inner_start, child.inner_end)? {
                    if act_span.name(xml) != "action" {
                        continue;
                    }
                    let act_name = act_span.attr(xml, "name").unwrap_or_default();
                    let mut rebinds = Vec::new();
                    if !act_span.self_closing {
                        for rb_span in
                            xml::direct_children(xml, act_span.inner_start, act_span.inner_end)?
                        {
                            let rtag_name = rb_span.name(xml);
                            if rtag_name == "rebind" || rtag_name == "addbind" {
                                let input = rb_span.attr(xml, "input").unwrap_or_default();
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

fn open_tag_from_self_closing(span: Span, xml: &str) -> String {
    let open_tag = span.open_tag(xml);
    let head = open_tag
        .trim_end()
        .strip_suffix("/>")
        .unwrap_or(open_tag)
        .trim_end();
    format!("{head}>")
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
        let root = xml::find_root_element(&self.raw_xml, "ActionMaps")?;
        let new_root =
            xml::replace_or_insert_attr(root.open_tag(&self.raw_xml), "profileName", clean);
        self.raw_xml
            .replace_range(root.full_start..root.open_end, &new_root);

        let root_after = xml::find_root_element(&self.raw_xml, "ActionMaps")?;
        if !root_after.self_closing {
            if let Some(ui_span) =
                xml::direct_children(&self.raw_xml, root_after.inner_start, root_after.inner_end)?
                    .into_iter()
                    .find(|c| c.name(&self.raw_xml) == "CustomisationUIHeader")
            {
                let new_ui =
                    xml::replace_or_insert_attr(ui_span.open_tag(&self.raw_xml), "label", clean);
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
        let escaped_input = xml::xml_escape_attr(&rebind_input);
        let root = xml::find_root_element(&self.raw_xml, "ActionMaps")?;

        if root.self_closing {
            let root_indent = detect_line_indent(&self.raw_xml, root.full_start);
            let map_indent = format!("{root_indent}\t");
            let act_indent = format!("{map_indent}\t");
            let rb_indent = format!("{act_indent}\t");
            let open = open_tag_from_self_closing(root, &self.raw_xml);
            let escaped_map = xml::xml_escape_attr(&target_map);
            let escaped_act = xml::xml_escape_attr(&target_act);
            let replacement = format!(
                "{open}\n{map_indent}<actionmap name=\"{escaped_map}\">\n{act_indent}<action name=\"{escaped_act}\">\n{rb_indent}<rebind input=\"{escaped_input}\" />\n{act_indent}</action>\n{map_indent}</actionmap>\n{root_indent}</ActionMaps>"
            );
            self.raw_xml
                .replace_range(root.full_start..root.full_end, &replacement);
            return self.resync();
        }

        let map_span_opt = xml::direct_children(&self.raw_xml, root.inner_start, root.inner_end)?
            .into_iter()
            .find(|c| {
                c.name(&self.raw_xml) == "actionmap"
                    && c.attr(&self.raw_xml, "name").as_deref() == Some(target_map.as_str())
            });

        if let Some(map_span) = map_span_opt {
            if map_span.self_closing {
                let map_indent = detect_line_indent(&self.raw_xml, map_span.full_start);
                let act_indent = format!("{map_indent}\t");
                let rb_indent = format!("{act_indent}\t");
                let open = open_tag_from_self_closing(map_span, &self.raw_xml);
                let escaped_act = xml::xml_escape_attr(&target_act);
                let replacement = format!(
                    "{open}\n{act_indent}<action name=\"{escaped_act}\">\n{rb_indent}<rebind input=\"{escaped_input}\" />\n{act_indent}</action>\n{map_indent}</actionmap>"
                );
                self.raw_xml
                    .replace_range(map_span.full_start..map_span.full_end, &replacement);
                return self.resync();
            }

            if let Some(act_span) =
                xml::direct_children(&self.raw_xml, map_span.inner_start, map_span.inner_end)?
                    .into_iter()
                    .find(|a| {
                        a.name(&self.raw_xml) == "action"
                            && a.attr(&self.raw_xml, "name").as_deref() == Some(target_act.as_str())
                    })
            {
                if !act_span.self_closing {
                    let rb_spans = xml::direct_children(
                        &self.raw_xml,
                        act_span.inner_start,
                        act_span.inner_end,
                    )?;
                    let kb_or_empty = rb_spans.iter().find(|r| {
                        let rname = r.name(&self.raw_xml);
                        if rname != "rebind" && rname != "addbind" {
                            return false;
                        }
                        let inp = r.attr(&self.raw_xml, "input").unwrap_or_default();
                        inp.trim().is_empty() || is_kb_rebind_input(&inp)
                    });

                    if let Some(rb) = kb_or_empty {
                        let new_rb = xml::replace_or_insert_attr(
                            rb.open_tag(&self.raw_xml),
                            "input",
                            &rebind_input,
                        );
                        self.raw_xml
                            .replace_range(rb.full_start..rb.open_end, &new_rb);
                        return self.resync();
                    }

                    let has_kb_rebind = rb_spans.iter().any(|r| {
                        r.name(&self.raw_xml) == "rebind"
                            && r.attr(&self.raw_xml, "input")
                                .is_some_and(|inp| is_kb_rebind_input(&inp))
                    });
                    let tag = if has_kb_rebind { "addbind" } else { "rebind" };
                    let act_indent = detect_line_indent(&self.raw_xml, act_span.full_start);
                    let rb_indent = format!("{act_indent}\t");
                    let insert = format!("\n{rb_indent}<{tag} input=\"{escaped_input}\" />");
                    self.raw_xml.insert_str(act_span.inner_start, &insert);
                    return self.resync();
                }

                let act_indent = detect_line_indent(&self.raw_xml, act_span.full_start);
                let rb_indent = format!("{act_indent}\t");
                let open = open_tag_from_self_closing(act_span, &self.raw_xml);
                let replacement = format!(
                    "{open}\n{rb_indent}<rebind input=\"{escaped_input}\" />\n{act_indent}</action>"
                );
                self.raw_xml
                    .replace_range(act_span.full_start..act_span.full_end, &replacement);
                return self.resync();
            }

            let map_indent = detect_line_indent(&self.raw_xml, map_span.full_start);
            let act_indent = format!("{map_indent}\t");
            let rb_indent = format!("{act_indent}\t");
            let escaped_act = xml::xml_escape_attr(&target_act);
            let needs_leading_nl = self
                .raw_xml
                .get(..map_span.inner_end)
                .is_some_and(|before| !before.ends_with('\n'));
            let leading = if needs_leading_nl { "\n" } else { "" };
            let new_act = format!(
                "{leading}{act_indent}<action name=\"{escaped_act}\">\n{rb_indent}<rebind input=\"{escaped_input}\" />\n{act_indent}</action>\n{map_indent}"
            );
            self.raw_xml.insert_str(map_span.inner_end, &new_act);
            return self.resync();
        }

        let root_indent = detect_line_indent(&self.raw_xml, root.full_start);
        let map_indent = format!("{root_indent}\t");
        let act_indent = format!("{map_indent}\t");
        let rb_indent = format!("{act_indent}\t");
        let escaped_map = xml::xml_escape_attr(&target_map);
        let escaped_act = xml::xml_escape_attr(&target_act);
        let needs_leading_nl = self
            .raw_xml
            .get(..root.inner_end)
            .is_some_and(|before| !before.ends_with('\n'));
        let leading = if needs_leading_nl { "\n" } else { "" };
        let new_block = format!(
            "{leading}{map_indent}<actionmap name=\"{escaped_map}\">\n{act_indent}<action name=\"{escaped_act}\">\n{rb_indent}<rebind input=\"{escaped_input}\" />\n{act_indent}</action>\n{map_indent}</actionmap>\n{root_indent}"
        );
        self.raw_xml.insert_str(root.inner_end, &new_block);
        self.resync()
    }

    /// Limpia el enlace de un botón X56 (`jsX_buttonY` / `jsX_hat1_*`) en una acción concreta,
    /// sustituyéndolo por el token explícito de desvinculación de CryEngine (`js{inst}_ `).
    pub fn clear_x56_button_rebind(
        &mut self,
        action_key: &str,
        target_button_id: &str,
    ) -> Result<bool, GameError> {
        let (target_map, target_act) = action_key.split_once(':').ok_or_else(|| {
            GameError::InvalidInput(format!("invalid SC action key '{action_key}'"))
        })?;

        let root = xml::find_root_element(&self.raw_xml, "ActionMaps")?;
        if root.self_closing {
            return Ok(false);
        }
        let Some(map_span) = xml::direct_children(&self.raw_xml, root.inner_start, root.inner_end)?
            .into_iter()
            .find(|c| {
                c.name(&self.raw_xml) == "actionmap"
                    && c.attr(&self.raw_xml, "name").as_deref() == Some(target_map)
                    && !c.self_closing
            })
        else {
            return Ok(false);
        };

        let Some(act_span) =
            xml::direct_children(&self.raw_xml, map_span.inner_start, map_span.inner_end)?
                .into_iter()
                .find(|a| {
                    a.name(&self.raw_xml) == "action"
                        && a.attr(&self.raw_xml, "name").as_deref() == Some(target_act)
                        && !a.self_closing
                })
        else {
            return Ok(false);
        };

        let rb_spans =
            xml::direct_children(&self.raw_xml, act_span.inner_start, act_span.inner_end)?;
        for rb in rb_spans.into_iter().rev() {
            let rname = rb.name(&self.raw_xml);
            if rname != "rebind" && rname != "addbind" {
                continue;
            }
            let inp = rb.attr(&self.raw_xml, "input").unwrap_or_default();
            if let Some(inst) =
                extract_matching_js_instance(&inp, target_button_id, &self.joystick_instances)
            {
                let unbind_token = format!("js{inst}_ ");
                let cleared =
                    xml::replace_or_insert_attr(rb.open_tag(&self.raw_xml), "input", &unbind_token);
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
                if prog.is_native_button(button_id) || !cell.is_assigned() {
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
            for btn_id in sc_joy_input_to_button_ids(&rb.input, &doc.joystick_instances) {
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
                    for btn_id in sc_joy_input_to_button_ids(&rb.input, &doc.joystick_instances) {
                        let list = joy_to_actions.entry(btn_id).or_default();
                        if !list.contains(action_key) {
                            list.push(action_key.clone());
                        }
                    }
                }
            }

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

                let (existing_ed_actions, existing_game_actions) = prog
                    .bindings_for(target_mode)
                    .cells
                    .get(&button_id)
                    .map(|c| (c.ed_actions.clone(), c.game_actions.clone()))
                    .unwrap_or_default();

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
                    ed_actions: existing_ed_actions,
                    game_actions: existing_game_actions,
                };
                new_cell.set_actions_for_game(SC_GAME_SLUG, actions);
                prog.bindings_for_mut(target_mode)
                    .cells
                    .insert(button_id, new_cell);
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
        .filter(|c| !prog.is_native_button(&c.button_id) && c.is_assigned() && !c.is_sequence())
        .filter_map(|c| ScKeyChord::from_x56_keys(&c.keys).ok())
        .collect();

    for (action_key, entry) in &doc.actions {
        let kb_chords: Vec<ScKeyChord> = entry
            .rebinds
            .iter()
            .filter_map(|rb| ScKeyChord::parse_rebind_input(&rb.input))
            .collect();
        if let Some(first) = kb_chords.first() {
            if !kb_chords.iter().any(|c| assigned_chords.contains(c)) {
                report
                    .unassigned_keyboard_actions
                    .push((action_key.clone(), first.to_x56_keys()));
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
                if prog.is_native_button(button_id) || !cell.is_assigned() {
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
                for btn_id in sc_joy_input_to_button_ids(&rb.input, &doc.joystick_instances) {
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

pub fn install_sc_to_dir(
    doc: &ScActionMapsDocument,
    dir: &Path,
    opts: &GameExportOptions,
    report: &mut GameExportReport,
) -> Result<PathBuf, GameError> {
    let (mappings_dir, live_actionmaps_path) = resolve_sc_dirs(dir);

    fs::create_dir_all(&mappings_dir).map_err(|source| GameError::Io {
        path: mappings_dir.clone(),
        source,
    })?;

    let stem = common::sanitize_file_stem(&doc.profile_name, "X56DeckStarCitizen");
    let mapping_path = mappings_dir.join(format!("layout_{stem}_exported.xml"));
    if opts.create_backup {
        report.backup_path = common::backup_file_if_exists(&mapping_path)?;
    }

    common::atomic_write_file(&mapping_path, doc.to_xml().as_bytes())?;
    report.output_path = Some(mapping_path.clone());

    if opts.activate_preset {
        if let Some(live_path) = live_actionmaps_path {
            if opts.create_backup {
                report.preset_backup = common::backup_file_if_exists(&live_path)?;
            }
            common::atomic_write_file(&live_path, doc.to_xml().as_bytes())?;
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

    fn action_catalog_from_doc(doc: &ScActionMapsDocument) -> ActionCatalog {
        let mut seen = BTreeSet::new();
        let mut actions = Vec::new();
        for entry in doc.actions.values() {
            if entry.action.is_empty() || !seen.insert(entry.action.as_str()) {
                continue;
            }
            let id = entry.action.clone();
            let category = (!entry.actionmap.is_empty()).then(|| entry.actionmap.clone());
            let label = match &category {
                Some(map) => format!("{map} / {id}"),
                None => id.clone(),
            };
            actions.push(ActionItem {
                id,
                label,
                category,
            });
        }
        actions.sort_by(|a, b| a.category.cmp(&b.category).then_with(|| a.id.cmp(&b.id)));
        ActionCatalog {
            game: GameId::StarCitizen,
            actions,
        }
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
        if opts.create_backup {
            report.backup_path = common::backup_file_if_exists(output_path)?;
        }
        common::atomic_write_file(output_path, doc.to_xml().as_bytes())?;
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
        let template = match template_path {
            Some(path) => ScActionMapsDocument::load_from_file(path)?,
            None => {
                let in_target = inspect_sc_user_dir(&dir, "Target")
                    .ok()
                    .and_then(|inst| inst.active_file);
                if let Some(active) = in_target {
                    ScActionMapsDocument::load_from_file(active)?
                } else if target_dir.is_none() {
                    Self::resolve_sc_doc(None)?
                } else {
                    ScActionMapsDocument::builtin_template()?
                }
            }
        };
        let (doc, mut report) = export_profile_to_sc(profile, &template, opts)?;
        let _written = install_sc_to_dir(&doc, &dir, opts, &mut report)?;
        Ok(report)
    }

    fn action_catalog(&self) -> Result<ActionCatalog, GameError> {
        let doc = ScActionMapsDocument::builtin_template()?;
        Ok(Self::action_catalog_from_doc(&doc))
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

    fn example_sc_path() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("examples")
            .join("X56DeckStarCitizen.xml")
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

        let fixture = example_sc_path();
        let adapter = StarCitizenAdapter;
        let import_rep = adapter
            .import(
                &mut prof,
                Some(&fixture),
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
            common::unix_timestamp_millis()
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
            .inject(&prof, Some(&fixture), Some(&user_dir), &opts)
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

    struct ScEnvGuard {
        key: &'static str,
        prev: Option<String>,
    }

    impl ScEnvGuard {
        fn set(key: &'static str, val: &str) -> Self {
            let prev = std::env::var(key).ok();
            std::env::set_var(key, val);
            Self { key, prev }
        }
    }

    impl Drop for ScEnvGuard {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }

    #[test]
    fn xml_bom_non_ascii_entities_prefix_and_device_kind_detection() {
        let xml = "\u{FEFF}<?xml version=\"1.0\"?>\n\
                   <!-- ñandú ✈ -->\n\
                   <ActionMapsExtra profileName=\"Fake\"/>\n\
                   <ActionMaps profileName='Pilot &amp; Co&apos;s'>\n\
                       <options type=\"joystick\" instance=\"1\" Product=\"Logitech X56 {C22B046D-0000-0000-0000-504944564944}\" />\n\
                       <options type=\"joystick\" instance=\"2\" Product=\"Logitech X56 {C22A046D-0000-0000-0000-504944564944}\" />\n\
                       <options type=\"joystick\" instance=\"3\" Product=\"VKBsim Gladiator EVO Stick\" />\n\
                       <options type=\"joystick\" instance=\"4\" Product=\"Thrustmaster TWCS Throttle\" />\n\
                       <actionmap name=\"spaceship_weapons\">\n\
                           <action name=\"v_attack_group1\">\n\
                               <rebind input=\"js1_button1\" />\n\
                           </action>\n\
                           <action name=\"v_vkb_fire\">\n\
                               <rebind input=\"js3_button1\" />\n\
                           </action>\n\
                       </actionmap>\n\
                   </ActionMaps>\n";

        let mut doc = ScActionMapsDocument::parse(xml).unwrap();
        assert_eq!(doc.profile_name, "Pilot & Co's");
        assert_eq!(doc.joystick_instances.get(&1), Some(&DeviceKind::Stick));
        assert_eq!(doc.joystick_instances.get(&2), Some(&DeviceKind::Throttle));
        assert!(!doc.joystick_instances.contains_key(&3));
        assert!(!doc.joystick_instances.contains_key(&4));
        assert_eq!(
            extract_sc_profile_name(xml).as_deref(),
            Some("Pilot & Co's")
        );
        assert!(ScActionMapsDocument::parse("<ActionMapsExtra/>").is_err());

        doc.set_profile_name("Ace's <Deck>").unwrap();
        assert_eq!(doc.profile_name, "Ace's <Deck>");
        assert!(doc
            .to_xml()
            .contains("profileName='Ace&apos;s &lt;Deck&gt;'"));
    }

    #[test]
    fn joystick_fallback_combos_and_button_index_bounds() {
        let mut map = BTreeMap::new();
        // Cuando instance_map está vacío, 1 => Stick, 2 => Throttle.
        assert_eq!(
            sc_joy_input_to_button_id("js1_button1", &map).as_deref(),
            Some("stick_trigger")
        );
        assert_eq!(
            sc_joy_input_to_button_id("js2_button1", &map).as_deref(),
            Some("thr_btn_e")
        );
        // Rechaza botones numéricos >= 100 para no colisionar con hat1_* (100..=103).
        assert_eq!(sc_joy_input_to_button_id("js1_button100", &map), None);
        assert_eq!(sc_joy_input_to_button_id("js1_button101", &map), None);
        assert_eq!(
            sc_joy_input_to_button_id("js1_hat1_up", &map).as_deref(),
            Some("stick_pov_up")
        );

        // Cuando instance_map NO está vacío (VKB en js1, X56 en js2/js3), no hace fallback en js1.
        map.insert(2, DeviceKind::Stick);
        map.insert(3, DeviceKind::Throttle);
        assert_eq!(sc_joy_input_to_button_id("js1_button1", &map), None);
        assert_eq!(
            sc_joy_input_to_button_id("js2_button1", &map).as_deref(),
            Some("stick_trigger")
        );

        // Combos con +: múltiples botones joystick y acorde teclado+joystick.
        let combo = sc_joy_input_to_button_ids("js2_button6+js2_button2", &map);
        assert_eq!(
            combo,
            vec!["stick_pinkie".to_string(), "stick_btn_a".to_string()]
        );
        let kb_joy = sc_joy_input_to_button_ids("kb1_lalt+js2_button1", &map);
        assert_eq!(kb_joy, vec!["stick_trigger".to_string()]);
        // Un acorde mixto teclado+joystick no debe parsearse como acorde puro de teclado.
        assert_eq!(ScKeyChord::parse_rebind_input("kb1_lalt+js2_button1"), None);
    }

    #[test]
    fn cryengine_unbind_rebind_self_closing_actionmap_case_kb_and_meta_keys() {
        // Mapeo Meta/LWin/RMeta/RWin y prefijo KB insensible a mayúsculas.
        assert_eq!(x56_key_to_sc_key("Meta"), Some("lwin"));
        assert_eq!(x56_key_to_sc_key("LWin"), Some("lwin"));
        assert_eq!(x56_key_to_sc_key("RMeta"), Some("rwin"));
        assert_eq!(x56_key_to_sc_key("RWin"), Some("rwin"));
        assert_eq!(sc_key_to_x56_key("lwin"), Some("Meta"));
        assert_eq!(sc_key_to_x56_key("rwin"), Some("RMeta"));
        assert!(is_valid_key_name("Meta"));
        assert!(is_valid_key_name("RMeta"));

        let meta_chord = ScKeyChord::parse_rebind_input("KB1_LWIN+kb1_G").expect("KB1_ + LWIN");
        assert_eq!(meta_chord.modifiers, vec!["lwin"]);
        assert_eq!(meta_chord.key, "g");
        assert_eq!(meta_chord.to_x56_keys(), vec!["Meta", "G"]);

        let xml = r#"<ActionMaps profileName="PatchTest">
	<options type="joystick" instance="1" Product="Logitech X56 {C22B046D-0000-0000-0000-504944564944}" />
	<options type="joystick" instance="2" Product="Logitech X56 {C22A046D-0000-0000-0000-504944564944}" />
	<actionmap name="spaceship_weapons">
		<action name="v_attack_group1">
			<rebind input="js1_button1" />
		</action>
		<action name="v_combo_clear">
			<rebind input="kb1_lalt+js2_button1" />
		</action>
		<action name="v_upper_kb">
			<rebind input="KB1_X" />
		</action>
	</actionmap>
	<actionmap name="spaceship_radar" />
</ActionMaps>
"#;
        let mut doc = ScActionMapsDocument::parse(xml).unwrap();

        // Al añadir teclado a acción que solo tiene joystick debe usar <rebind>, no <addbind>.
        doc.set_action_keyboard_rebind(
            "spaceship_weapons:v_attack_group1",
            &ScKeyChord::normalized("f", vec![]),
        )
        .unwrap();
        let attack = doc
            .actions
            .get("spaceship_weapons:v_attack_group1")
            .unwrap();
        assert!(attack
            .rebinds
            .iter()
            .any(|rb| rb.tag == "rebind" && rb.input == "kb1_f"));
        assert!(!attack.rebinds.iter().any(|rb| rb.tag == "addbind"));

        // Actualiza KB1_X existente (case-insensitive) en lugar de insertar otro tag.
        doc.set_action_keyboard_rebind(
            "spaceship_weapons:v_upper_kb",
            &ScKeyChord::normalized("y", vec![]),
        )
        .unwrap();
        let upper = doc.actions.get("spaceship_weapons:v_upper_kb").unwrap();
        assert_eq!(upper.rebinds.len(), 1);
        assert_eq!(upper.rebinds[0].input, "kb1_y");

        // <actionmap ... /> autocerrado se expande en su sitio sin duplicarse.
        doc.set_action_keyboard_rebind(
            "spaceship_radar:v_invoke_ping",
            &ScKeyChord::normalized("tab", vec![]),
        )
        .unwrap();
        assert_eq!(doc.to_xml().matches("name=\"spaceship_radar\"").count(), 1);
        assert!(doc
            .actions
            .get("spaceship_radar:v_invoke_ping")
            .is_some_and(|e| e.rebinds[0].input == "kb1_tab"));

        // clear_x56_button_rebind usa token explícito CryEngine js{inst}_ .
        assert!(doc
            .clear_x56_button_rebind("spaceship_weapons:v_attack_group1", "stick_trigger")
            .unwrap());
        assert!(doc
            .actions
            .get("spaceship_weapons:v_attack_group1")
            .unwrap()
            .rebinds
            .iter()
            .any(|rb| rb.input == "js1_ "));

        assert!(doc
            .clear_x56_button_rebind("spaceship_weapons:v_combo_clear", "thr_btn_e")
            .unwrap());
        assert!(doc
            .actions
            .get("spaceship_weapons:v_combo_clear")
            .unwrap()
            .rebinds
            .iter()
            .any(|rb| rb.input == "js2_ "));
    }

    #[test]
    fn native_button_guards_in_audit_import_and_export() {
        let xml = r#"<ActionMaps profileName="NativeGuards">
	<options type="joystick" instance="1" Product="Saitek Pro Flight X-56 Rhino Stick {22210738-0000-0000-0000-504944564944}" />
	<actionmap name="spaceship_weapons">
		<action name="v_attack_group1">
			<rebind input="js1_button1" />
			<addbind input="kb1_f" />
		</action>
		<action name="v_multi_kb">
			<rebind input="kb1_k" />
			<addbind input="kb1_l" />
		</action>
	</actionmap>
</ActionMaps>
"#;
        let doc = ScActionMapsDocument::parse(xml).unwrap();

        let mut prof = FullProfile::new("SC Native Guard");
        let prog = prof
            .programming
            .get_or_insert_with(ProgrammingProfile::default);
        prog.set_binding_mode("stick_trigger", BindingMode::Joystick);
        let mut trigger_cell = CommandCell {
            button_id: "stick_trigger".into(),
            name: "Trigger".into(),
            keys: vec!["Space".into()], // aunque tenga teclas residuales, al ser nativo se ignora
            ..CommandCell::default()
        };
        trigger_cell.set_actions_for_game("elite_dangerous", vec!["PrimaryFire".into()]);
        prog.set_cell(ModeSlot::M1, trigger_cell);

        // kb1_l está cubierto por thr_sw_3 -> v_multi_kb no debe aparecer en unassigned_keyboard_actions.
        prog.set_cell(
            ModeSlot::M1,
            CommandCell {
                button_id: "thr_sw_3".into(),
                name: "L".into(),
                keys: vec!["L".into()],
                ..CommandCell::default()
            },
        );

        let audit = audit_profile_against_sc(&prof, &doc);
        assert!(audit.interface0_conflicts.is_empty());
        assert!(audit.missing_keys.is_empty());
        assert!(audit
            .native_hold_buttons
            .iter()
            .any(|h| h.button_id == "stick_trigger"));

        let (exported, exp_rep) =
            export_profile_to_sc(&prof, &doc, &GameExportOptions::default()).unwrap();
        assert!(exp_rep.conflicts_stripped.is_empty());
        assert_eq!(
            exported
                .actions
                .get("spaceship_weapons:v_attack_group1")
                .unwrap()
                .rebinds[0]
                .input,
            "js1_button1"
        );

        // LinkExisting ignora botón nativo; unassigned_keyboard_actions comprueba todos los rebinds kb
        // e ignora teclas residuales de botones nativos (Space -> kb1_space no cuenta).
        let link_rep = import_sc_into_profile(
            &mut prof,
            &doc,
            ImportMode::LinkExisting {
                sync_keys_from_binds: true,
            },
        )
        .unwrap();
        assert_eq!(link_rep.cells_linked, 1); // solo thr_sw_3
        assert!(!link_rep
            .unassigned_keyboard_actions
            .iter()
            .any(|(act, _)| act == "spaceship_weapons:v_multi_kb"));

        // ImportToMode { overwrite: false } respeta is_configured() en celda nativa sin teclas;
        // overwrite: true resetea modo a Keyboard y preserva game_actions de otros juegos.
        let mut nat_only_prof = FullProfile::new("SC Import Overwrite");
        let nprog = nat_only_prof
            .programming
            .get_or_insert_with(ProgrammingProfile::default);
        nprog.set_binding_mode("stick_trigger", BindingMode::Joystick);
        let mut nat_cell = CommandCell {
            button_id: "stick_trigger".into(),
            ..CommandCell::default()
        };
        nat_cell.set_actions_for_game("elite_dangerous", vec!["PrimaryFire".into()]);
        nprog.set_cell(ModeSlot::M1, nat_cell);

        let no_ov = import_sc_into_profile(
            &mut nat_only_prof,
            &doc,
            ImportMode::ImportToMode {
                target_mode: ModeSlot::M1,
                overwrite: false,
            },
        )
        .unwrap();
        assert_eq!(no_ov.cells_skipped, 1);
        assert_eq!(no_ov.cells_imported, 0);

        let ov = import_sc_into_profile(
            &mut nat_only_prof,
            &doc,
            ImportMode::ImportToMode {
                target_mode: ModeSlot::M1,
                overwrite: true,
            },
        )
        .unwrap();
        assert_eq!(ov.cells_imported, 1);
        let nprog = nat_only_prof.programming.as_ref().unwrap();
        assert_eq!(
            nprog.binding_mode_for("stick_trigger"),
            BindingMode::Keyboard
        );
        let updated = nprog.get_cell(ModeSlot::M1, "stick_trigger").unwrap();
        assert_eq!(
            updated.actions_for_game("elite_dangerous"),
            vec!["PrimaryFire".to_string()]
        );
    }

    #[test]
    fn install_dir_subfolders_backup_target_first_inject_lug_and_unique_template() {
        // 1. La plantilla integrada no debe tener duplicados de teclado/joystick.
        let builtin = ScActionMapsDocument::builtin_template().unwrap();
        let mut seen_inputs: BTreeMap<String, String> = BTreeMap::new();
        for (action_key, entry) in &builtin.actions {
            for rb in &entry.rebinds {
                let norm = rb.input.trim().to_ascii_lowercase();
                if let Some(prev) = seen_inputs.insert(norm.clone(), action_key.clone()) {
                    panic!(
                        "duplicate input '{norm}' in builtin SC template: {prev} vs {action_key}"
                    );
                }
            }
        }

        // 2. install_sc_to_dir pasado con Profiles/default o Controls/Mappings no duplica rutas.
        let base = std::env::temp_dir().join(format!(
            "x56linux_sc_dirs_{}_{}",
            std::process::id(),
            common::unix_timestamp_millis()
        ));
        let user_dir = base.join("USER/Client/0");
        let profiles_default = user_dir.join("Profiles/default");
        let controls_mappings = user_dir.join("Controls/Mappings");
        fs::create_dir_all(&profiles_default).unwrap();
        fs::create_dir_all(&controls_mappings).unwrap();

        let opts = GameExportOptions {
            preset_name: Some("SubdirCheck".into()),
            activate_preset: true,
            create_backup: true,
            ..GameExportOptions::default()
        };
        let mut subdir_doc = builtin.clone();
        subdir_doc.set_profile_name("SubdirCheck").unwrap();
        let mut rep1 = GameExportReport::default();
        let out1 = install_sc_to_dir(&subdir_doc, &profiles_default, &opts, &mut rep1).unwrap();
        assert_eq!(
            out1,
            controls_mappings.join("layout_SubdirCheck_exported.xml")
        );
        assert!(profiles_default.join("actionmaps.xml").is_file());
        assert!(!profiles_default.join("Profiles").exists());
        assert!(!profiles_default.join("Controls").exists());

        let mut rep2 = GameExportReport::default();
        let out2 = install_sc_to_dir(&subdir_doc, &controls_mappings, &opts, &mut rep2).unwrap();
        assert_eq!(out2, out1);
        assert!(rep2.backup_path.as_ref().is_some_and(|p| p.is_file()));
        assert!(rep2.preset_backup.as_ref().is_some_and(|p| p.is_file()));

        // 3. export_to_file respeta create_backup, e inject inspecciona target_dir primero.
        let adapter = StarCitizenAdapter;
        let fixture = example_sc_path();
        let prof = FullProfile::new("SC IO Test");
        let export_file = base.join("exported_sc.xml");
        fs::write(&export_file, "<ActionMaps profileName=\"Old\" />").unwrap();

        let no_bak = adapter
            .export_to_file(
                &prof,
                Some(&fixture),
                &export_file,
                &GameExportOptions {
                    create_backup: false,
                    ..GameExportOptions::default()
                },
            )
            .unwrap();
        assert_eq!(no_bak.backup_path, None);

        let with_bak = adapter
            .export_to_file(
                &prof,
                Some(&fixture),
                &export_file,
                &GameExportOptions {
                    create_backup: true,
                    ..GameExportOptions::default()
                },
            )
            .unwrap();
        assert!(with_bak.backup_path.as_ref().is_some_and(|p| p.is_file()));

        let inject_dir = base.join("inject_user");
        let inj_live = inject_dir.join("Profiles/default");
        fs::create_dir_all(&inj_live).unwrap();
        let custom_live = r#"<ActionMaps profileName="TargetLive">
	<actionmap name="custom_map">
		<action name="custom_action">
			<rebind input="kb1_f12" />
		</action>
	</actionmap>
</ActionMaps>
"#;
        fs::write(inj_live.join("actionmaps.xml"), custom_live).unwrap();
        let inj_rep = adapter
            .inject(
                &prof,
                None,
                Some(&inject_dir),
                &GameExportOptions {
                    preset_name: Some("InjectedTarget".into()),
                    create_backup: false,
                    ..GameExportOptions::default()
                },
            )
            .unwrap();
        let injected = ScActionMapsDocument::load_from_file(inj_rep.output_path.unwrap()).unwrap();
        assert!(injected.actions.contains_key("custom_map:custom_action"));

        // 4. LUG config y WINEPREFIX en detección.
        let lug_cfg = r#"
# comentario
wine_prefix="~/sc-lug-prefix"
game_path="$HOME/sc-lug-game"
"#;
        let fake_home = base.join("fake_home");
        let (prefixes, bases) = parse_lug_helper_config(lug_cfg, Some(&fake_home));
        assert_eq!(prefixes, vec![fake_home.join("sc-lug-prefix")]);
        assert_eq!(bases, vec![fake_home.join("sc-lug-game")]);

        let wine_pfx = base.join("wine_pfx");
        let wine_user = wine_pfx
            .join("drive_c/Program Files/Roberts Space Industries/StarCitizen/LIVE/USER/Client/0");
        fs::create_dir_all(wine_user.join("Profiles/default")).unwrap();
        fs::write(
            wine_user.join("Profiles/default/actionmaps.xml"),
            custom_live,
        )
        .unwrap();

        let lug_cfg_dir = fake_home.join(".config/starcitizen-lug");
        fs::create_dir_all(&lug_cfg_dir).unwrap();
        let lug_pfx = base.join("lug_pfx");
        let lug_user = lug_pfx
            .join("drive_c/Program Files/Roberts Space Industries/StarCitizen/PTU/USER/Client/0");
        fs::create_dir_all(lug_user.join("Profiles/default")).unwrap();
        fs::write(
            lug_user.join("Profiles/default/actionmaps.xml"),
            custom_live,
        )
        .unwrap();
        fs::write(
            lug_cfg_dir.join("config"),
            format!("wine_prefix=\"{}\"\n", lug_pfx.display()),
        )
        .unwrap();

        static SC_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        {
            let _lock = SC_ENV_LOCK.lock().unwrap();
            let _g_home = ScEnvGuard::set("HOME", &fake_home.to_string_lossy());
            let _g_xdg = ScEnvGuard::set(
                "XDG_CONFIG_HOME",
                &fake_home.join(".config").to_string_lossy(),
            );
            let _g_wine = ScEnvGuard::set("WINEPREFIX", &wine_pfx.to_string_lossy());
            let detected = detect_sc_installations();
            assert!(detected.iter().any(|i| {
                fs::canonicalize(&i.config_dir).ok() == fs::canonicalize(&wine_user).ok()
            }));
            assert!(detected.iter().any(|i| {
                fs::canonicalize(&i.config_dir).ok() == fs::canonicalize(&lug_user).ok()
            }));
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn action_catalog_extracts_sorted_deduped_entries_with_categories() {
        let adapter = StarCitizenAdapter;
        let catalog = adapter.action_catalog().expect("SC action catalog");
        assert_eq!(catalog.game, GameId::StarCitizen);
        assert!(!catalog.actions.is_empty());

        let ids: Vec<&str> = catalog.actions.iter().map(|a| a.id.as_str()).collect();
        assert!(ids.contains(&"v_roll"));
        assert!(ids.contains(&"v_pitch"));

        let roll = catalog
            .actions
            .iter()
            .find(|a| a.id == "v_roll")
            .expect("v_roll present");
        assert_eq!(roll.category.as_deref(), Some("spaceship_movement"));
        assert_eq!(roll.label, "spaceship_movement / v_roll");

        for item in &catalog.actions {
            assert!(!item.id.is_empty());
            assert!(item.category.is_some());
        }

        let unique: BTreeSet<&str> = ids.iter().copied().collect();
        assert_eq!(
            unique.len(),
            ids.len(),
            "SC catalog must not contain duplicate ids"
        );
        assert!(
            catalog
                .actions
                .windows(2)
                .all(|w| (&w[0].category, &w[0].id) < (&w[1].category, &w[1].id)),
            "SC catalog must be strictly sorted by (category, id)"
        );

        let second = adapter
            .action_catalog()
            .expect("SC action catalog second call");
        assert_eq!(catalog, second);

        let custom_xml = r#"
<ActionMaps version="1">
    <actionmap name="z_map">
        <action name="dup_action"><rebind input="kb1_a" /></action>
        <action name=""><rebind input="kb1_b" /></action>
        <action name="alpha_action"><rebind input="kb1_c" /></action>
    </actionmap>
    <actionmap name="a_map">
        <action name="dup_action"><rebind input="kb1_d" /></action>
    </actionmap>
    <actionmap name="">
        <action name="uncategorized"><rebind input="kb1_e" /></action>
    </actionmap>
</ActionMaps>
"#;
        let custom_doc = ScActionMapsDocument::parse(custom_xml).expect("custom SC xml parses");
        let custom_catalog = StarCitizenAdapter::action_catalog_from_doc(&custom_doc);
        assert_eq!(
            custom_catalog.actions,
            vec![
                ActionItem {
                    id: "uncategorized".to_string(),
                    label: "uncategorized".to_string(),
                    category: None,
                },
                ActionItem {
                    id: "dup_action".to_string(),
                    label: "a_map / dup_action".to_string(),
                    category: Some("a_map".to_string()),
                },
                ActionItem {
                    id: "alpha_action".to_string(),
                    label: "z_map / alpha_action".to_string(),
                    category: Some("z_map".to_string()),
                },
            ]
        );
    }
}
