//! Utilidades compartidas entre adaptadores de simuladores (`games/`).
//!
//! Centraliza la resolución de bibliotecas Steam/Proton en Linux, respaldos `.bak`,
//! saneamiento de nombres de archivo y traducción a códigos de teclado DIK/scancode.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::elite::parse_steam_library_folders;
use super::GameError;

/// Devuelve las raíces de instalación de Steam (nativo + Flatpak) en Linux.
pub fn steam_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        let h = PathBuf::from(home);
        for rel in [
            ".local/share/Steam",
            ".steam/steam",
            ".var/app/com.valvesoftware.Steam/.local/share/Steam",
        ] {
            let p = h.join(rel);
            if p.is_dir() {
                roots.push(p);
            }
        }
    }
    roots
}

/// Devuelve todas las bibliotecas de Steam detectadas desde `libraryfolders.vdf`.
pub fn steam_library_roots() -> Vec<PathBuf> {
    let mut libs = Vec::new();
    let mut seen = HashSet::new();

    for root in steam_roots() {
        let vdf = root.join("steamapps/libraryfolders.vdf");
        if let Ok(content) = fs::read_to_string(&vdf) {
            for lib in parse_steam_library_folders(&content) {
                let canon = fs::canonicalize(&lib).unwrap_or_else(|_| lib.clone());
                if seen.insert(canon) {
                    libs.push(lib);
                }
            }
        }
        let canon = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        if seen.insert(canon) {
            libs.push(root);
        }
    }

    libs
}

/// Devuelve carpetas `<steam_root>/userdata/<uid>/<app_id>/remote` existentes.
pub fn steam_userdata_app_dirs(app_id: &str) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for root in steam_roots() {
        let userdata = root.join("userdata");
        let Ok(entries) = fs::read_dir(&userdata) else {
            continue;
        };
        for entry in entries.flatten() {
            let remote = entry.path().join(app_id).join("remote");
            if remote.is_dir() {
                dirs.push(remote);
            }
        }
    }
    dirs
}

/// Devuelve prefijos `<lib>/steamapps/compatdata/<app_id>/pfx` existentes.
pub fn steam_compatdata_pfx_dirs(app_id: &str) -> Vec<PathBuf> {
    steam_library_roots()
        .into_iter()
        .map(|lib| {
            lib.join("steamapps")
                .join("compatdata")
                .join(app_id)
                .join("pfx")
        })
        .filter(|p| p.is_dir())
        .collect()
}

/// Devuelve directorios `<lib>/steamapps/common/<folder_name>` existentes.
pub fn steam_common_game_dirs(folder_name: &str) -> Vec<PathBuf> {
    steam_library_roots()
        .into_iter()
        .map(|lib| lib.join("steamapps").join("common").join(folder_name))
        .filter(|p| p.is_dir())
        .collect()
}

/// Deduplica pares `(dir, runtime_tag)` mediante `canonicalize`, descartando inexistentes.
pub fn dedup_canonical_dirs(dirs: Vec<(PathBuf, String)>) -> Vec<(PathBuf, String)> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (dir, tag) in dirs {
        if !dir.is_dir() {
            continue;
        }
        let canon = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        if seen.insert(canon) {
            out.push((dir, tag));
        }
    }
    out
}

pub fn unix_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Crea una copia `<nombre>.bak.<timestamp>` si `path` existe como archivo.
pub fn backup_file_if_exists(path: &Path) -> Result<Option<PathBuf>, GameError> {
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

/// Sanea un nombre para usarlo como base de nombre de archivo.
pub fn sanitize_file_stem(name: &str, fallback: &str) -> String {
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
        fallback.to_string()
    } else {
        cleaned
    }
}

/// Convierte un nombre de tecla `x56linux` al scancode Linux/DIK (`1..=119`, equivalente a `KEY_*`).
pub fn x56_key_to_scancode(name: &str) -> Option<u16> {
    let up = name.trim().to_ascii_uppercase();
    let n = up.strip_prefix("KEY_").unwrap_or(&up);
    let code = match n {
        "ESC" | "ESCAPE" => 1,
        "1" => 2,
        "2" => 3,
        "3" => 4,
        "4" => 5,
        "5" => 6,
        "6" => 7,
        "7" => 8,
        "8" => 9,
        "9" => 10,
        "0" => 11,
        "-" | "MINUS" => 12,
        "=" | "EQUAL" | "EQUALS" => 13,
        "BACKSPACE" => 14,
        "TAB" => 15,
        "Q" => 16,
        "W" => 17,
        "E" => 18,
        "R" => 19,
        "T" => 20,
        "Y" => 21,
        "U" => 22,
        "I" => 23,
        "O" => 24,
        "P" => 25,
        "[" | "LEFTBRACE" | "LEFTBRACKET" => 26,
        "]" | "RIGHTBRACE" | "RIGHTBRACKET" => 27,
        "ENTER" | "RETURN" => 28,
        "CTRL" | "CONTROL" | "LCTRL" | "LEFTCTRL" | "LEFTCONTROL" => 29,
        "A" => 30,
        "S" => 31,
        "D" => 32,
        "F" => 33,
        "G" => 34,
        "H" => 35,
        "J" => 36,
        "K" => 37,
        "L" => 38,
        ";" | "SEMICOLON" => 39,
        "'" | "APOSTROPHE" => 40,
        "`" | "GRAVE" => 41,
        "SHIFT" | "LSHIFT" | "LEFTSHIFT" => 42,
        "\\" | "BACKSLASH" => 43,
        "Z" => 44,
        "X" => 45,
        "C" => 46,
        "V" => 47,
        "B" => 48,
        "N" => 49,
        "M" => 50,
        "," | "COMMA" => 51,
        "." | "DOT" | "PERIOD" => 52,
        "/" | "SLASH" => 53,
        "RSHIFT" | "RIGHTSHIFT" => 54,
        "KPASTERISK" | "NUMMULTIPLY" => 55,
        "ALT" | "LALT" | "LEFTALT" => 56,
        "SPACE" | "SPACEBAR" => 57,
        "CAPSLOCK" => 58,
        "F1" => 59,
        "F2" => 60,
        "F3" => 61,
        "F4" => 62,
        "F5" => 63,
        "F6" => 64,
        "F7" => 65,
        "F8" => 66,
        "F9" => 67,
        "F10" => 68,
        "NUMLOCK" => 69,
        "SCROLLLOCK" => 70,
        "KP7" | "NUM7" | "NUMPAD7" => 71,
        "KP8" | "NUM8" | "NUMPAD8" => 72,
        "KP9" | "NUM9" | "NUMPAD9" => 73,
        "KPMINUS" | "NUMMINUS" | "NUMSUBTRACT" => 74,
        "KP4" | "NUM4" | "NUMPAD4" => 75,
        "KP5" | "NUM5" | "NUMPAD5" => 76,
        "KP6" | "NUM6" | "NUMPAD6" => 77,
        "KPPLUS" | "NUMPLUS" | "NUMADD" => 78,
        "KP1" | "NUM1" | "NUMPAD1" => 79,
        "KP2" | "NUM2" | "NUMPAD2" => 80,
        "KP3" | "NUM3" | "NUMPAD3" => 81,
        "KP0" | "NUM0" | "NUMPAD0" => 82,
        "KPDOT" | "NUMDOT" | "NUMDECIMAL" => 83,
        "F11" => 87,
        "F12" => 88,
        "KPENTER" | "NUMENTER" => 96,
        "RCTRL" | "RIGHTCTRL" | "RIGHTCONTROL" => 97,
        "KPSLASH" | "NUMDIVIDE" => 98,
        "SYSRQ" | "PRINTSCREEN" | "PRTSC" => 99,
        "RALT" | "RIGHTALT" | "ALTGR" => 100,
        "HOME" => 102,
        "UP" | "ARROWUP" => 103,
        "PAGEUP" | "PGUP" => 104,
        "LEFT" | "ARROWLEFT" => 105,
        "RIGHT" | "ARROWRIGHT" => 106,
        "END" => 107,
        "DOWN" | "ARROWDOWN" => 108,
        "PAGEDOWN" | "PGDN" => 109,
        "INSERT" | "INS" => 110,
        "DELETE" | "DEL" => 111,
        "PAUSE" | "BREAK" => 119,
        _ => return None,
    };
    Some(code)
}

/// Convierte un scancode Linux/DIK (`1..=119`, o DIK extendido `200..=211`) al nombre canónico en `x56linux`.
pub fn scancode_to_x56_key(code: u16) -> Option<&'static str> {
    let key = match code {
        1 => "Esc",
        2 => "1",
        3 => "2",
        4 => "3",
        5 => "4",
        6 => "5",
        7 => "6",
        8 => "7",
        9 => "8",
        10 => "9",
        11 => "0",
        12 => "-",
        13 => "=",
        14 => "Backspace",
        15 => "Tab",
        16 => "Q",
        17 => "W",
        18 => "E",
        19 => "R",
        20 => "T",
        21 => "Y",
        22 => "U",
        23 => "I",
        24 => "O",
        25 => "P",
        26 => "[",
        27 => "]",
        28 => "Enter",
        29 => "LCtrl",
        30 => "A",
        31 => "S",
        32 => "D",
        33 => "F",
        34 => "G",
        35 => "H",
        36 => "J",
        37 => "K",
        38 => "L",
        39 => ";",
        40 => "'",
        41 => "`",
        42 => "LShift",
        43 => "\\",
        44 => "Z",
        45 => "X",
        46 => "C",
        47 => "V",
        48 => "B",
        49 => "N",
        50 => "M",
        51 => ",",
        52 => ".",
        53 => "/",
        54 => "RShift",
        55 => "KPAsterisk",
        56 => "LAlt",
        57 => "Space",
        58 => "CapsLock",
        59 => "F1",
        60 => "F2",
        61 => "F3",
        62 => "F4",
        63 => "F5",
        64 => "F6",
        65 => "F7",
        66 => "F8",
        67 => "F9",
        68 => "F10",
        69 => "NumLock",
        70 => "ScrollLock",
        71 => "KP7",
        72 => "KP8",
        73 => "KP9",
        74 => "KPMinus",
        75 => "KP4",
        76 => "KP5",
        77 => "KP6",
        78 => "KPPlus",
        79 => "KP1",
        80 => "KP2",
        81 => "KP3",
        82 => "KP0",
        83 => "KPDot",
        87 => "F11",
        88 => "F12",
        96 | 156 => "KPEnter",
        97 | 157 => "RCtrl",
        98 | 181 => "KPSlash",
        99 | 183 => "SysRq",
        100 | 184 => "RAlt",
        102 | 199 => "Home",
        103 | 200 => "Up",
        104 | 201 => "PageUp",
        105 | 203 => "Left",
        106 | 205 => "Right",
        107 | 207 => "End",
        108 | 208 => "Down",
        109 | 209 => "PageDown",
        110 | 210 => "Insert",
        111 | 211 => "Delete",
        119 | 197 => "Pause",
        _ => return None,
    };
    Some(key)
}
