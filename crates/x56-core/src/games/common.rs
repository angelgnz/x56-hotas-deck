//! Utilidades compartidas entre adaptadores de simuladores (`games/`).
//!
//! Centraliza la resolución de bibliotecas Steam/Proton en Linux, respaldos `.bak`,
//! saneamiento de nombres de archivo y traducción a códigos de teclado DIK/scancode.

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use super::GameError;
use crate::DeviceKind;

/// Devuelve las raíces de instalación de Steam (nativo, Flatpak y Snap) en Linux,
/// deduplicadas por ruta canónica (p. ej. `~/.steam/steam` suele ser un symlink).
pub fn steam_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut seen = HashSet::new();
    if let Ok(home) = std::env::var("HOME") {
        let h = PathBuf::from(home);
        for rel in [
            ".local/share/Steam",
            ".steam/steam",
            ".steam/root",
            ".var/app/com.valvesoftware.Steam/.local/share/Steam",
            "snap/steam/common/.local/share/Steam",
        ] {
            let p = h.join(rel);
            if p.is_dir() {
                let canon = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
                if seen.insert(canon) {
                    roots.push(p);
                }
            }
        }
    }
    roots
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

/// Milisegundos desde la época UNIX (`0` si el reloj del sistema es anterior a 1970).
pub fn unix_timestamp_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Contador de proceso para garantizar nombres temporales únicos aun con el mismo `nanos`.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Escribe `content` en `path` de forma atómica.
///
/// Crea los directorios padre si faltan, escribe en un archivo temporal hermano único
/// (`.{nombre}.x56tmp.{pid}.{nanos}.{n}`), sincroniza a disco y lo renombra sobre `path`.
/// Si `path` ya existía, se preservan sus permisos. Ante cualquier error el temporal se
/// elimina y `path` queda intacto.
pub fn atomic_write_file(path: &Path, content: &[u8]) -> Result<(), GameError> {
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| {
            GameError::InvalidInput(format!("invalid output file path '{}'", path.display()))
        })?;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    fs::create_dir_all(&parent).map_err(|source| GameError::Io {
        path: parent.clone(),
        source,
    })?;

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(
        ".{file_name}.x56tmp.{}.{nanos}.{seq}",
        std::process::id()
    ));

    let write_result = (|| -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        if let Ok(meta) = fs::metadata(path) {
            if meta.is_file() {
                file.set_permissions(meta.permissions())?;
            }
        }
        file.write_all(content)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, path)
    })();

    if let Err(source) = write_result {
        // Limpieza best-effort: el temporal puede no existir si falló su creación.
        let _ = fs::remove_file(&tmp_path);
        return Err(GameError::Io {
            path: path.to_path_buf(),
            source,
        });
    }

    // Persistir la entrada de directorio (best-effort; no todos los FS lo admiten).
    if let Ok(dir) = fs::File::open(&parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Crea una copia `<nombre>.bak.<epoch_ms>` si `path` existe como archivo.
///
/// Si ya existe un respaldo con ese nombre (dos llamadas en el mismo milisegundo), se añade
/// un sufijo incremental (`.1`, `.2`, ...). La reserva del nombre usa `create_new`, por lo que
/// dos respaldos nunca se sobrescriben entre sí.
pub fn backup_file_if_exists(path: &Path) -> Result<Option<PathBuf>, GameError> {
    if !path.is_file() {
        return Ok(None);
    }
    let ts = unix_timestamp_millis();
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("backup");
    let base = format!("{file_name}.bak.{ts}");

    const MAX_ATTEMPTS: u32 = 10_000;
    for attempt in 0..MAX_ATTEMPTS {
        let candidate = if attempt == 0 {
            path.with_file_name(&base)
        } else {
            path.with_file_name(format!("{base}.{attempt}"))
        };
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(reserved) => {
                drop(reserved);
                if let Err(source) = fs::copy(path, &candidate) {
                    let _ = fs::remove_file(&candidate);
                    return Err(GameError::Io {
                        path: candidate,
                        source,
                    });
                }
                return Ok(Some(candidate));
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(GameError::Io {
                    path: candidate,
                    source,
                })
            }
        }
    }
    Err(GameError::InvalidInput(format!(
        "could not find a free backup name for '{}'",
        path.display()
    )))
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
        "META" | "SUPER" | "WIN" | "LWIN" | "LMETA" | "LEFTMETA" | "CMD" => 125,
        "RMETA" | "RIGHTMETA" | "RWIN" => 126,
        _ => return None,
    };
    Some(code)
}

/// Convierte un scancode Linux/DIK (`1..=126`, o DIK extendido `156..=220`) al nombre canónico en `x56linux`.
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
        125 | 219 => "Meta",
        126 | 220 => "RMeta",
        _ => return None,
    };
    Some(key)
}

/// Convierte un nombre de tecla `x56linux` a su código Linux evdev (`KEY_*`).
pub fn x56_key_to_evdev(name: &str) -> Option<u16> {
    x56_key_to_scancode(name)
}

/// Convierte un código Linux evdev (`KEY_*`, `1..=126`) al nombre canónico en `x56linux`.
///
/// A diferencia de [`scancode_to_x56_key`], no acepta los alias DIK extendidos (`156..=220`),
/// que en evdev corresponden a otras teclas.
pub fn evdev_to_x56_key(code: u16) -> Option<&'static str> {
    if code <= 126 {
        scancode_to_x56_key(code)
    } else {
        None
    }
}

/// Traduce un código evdev (`KEY_*`) al scancode DirectInput (`DIK_*`) equivalente.
fn evdev_to_dik(code: u16) -> Option<u16> {
    let dik = match code {
        // Bloque principal: idéntico en evdev y DIK (DIK_ESCAPE..DIK_DECIMAL, DIK_F11, DIK_F12).
        1..=83 | 87 | 88 => code,
        96 => 156,  // DIK_NUMPADENTER
        97 => 157,  // DIK_RCONTROL
        98 => 181,  // DIK_DIVIDE
        99 => 183,  // DIK_SYSRQ
        100 => 184, // DIK_RMENU
        102 => 199, // DIK_HOME
        103 => 200, // DIK_UP
        104 => 201, // DIK_PRIOR
        105 => 203, // DIK_LEFT
        106 => 205, // DIK_RIGHT
        107 => 207, // DIK_END
        108 => 208, // DIK_DOWN
        109 => 209, // DIK_NEXT
        110 => 210, // DIK_INSERT
        111 => 211, // DIK_DELETE
        119 => 197, // DIK_PAUSE
        125 => 219, // DIK_LWIN
        126 => 220, // DIK_RWIN
        _ => return None,
    };
    Some(dik)
}

/// Traduce un scancode DirectInput (`DIK_*`) al código evdev (`KEY_*`) equivalente.
fn dik_to_evdev(code: u16) -> Option<u16> {
    let evdev = match code {
        1..=83 | 87 | 88 => code,
        156 => 96,
        157 => 97,
        181 => 98,
        183 => 99,
        184 => 100,
        199 => 102,
        200 => 103,
        201 => 104,
        203 => 105,
        205 => 106,
        207 => 107,
        208 => 108,
        209 => 109,
        210 => 110,
        211 => 111,
        197 => 119,
        219 => 125,
        220 => 126,
        _ => return None,
    };
    Some(evdev)
}

/// Convierte un nombre de tecla `x56linux` a su scancode DirectInput (`DIK_*`).
///
/// Las teclas extendidas usan su valor DIK real (`KPEnter=156`, `RCtrl=157`, `KPSlash=181`,
/// `RAlt=184`, `Pause=197`, `Home=199`, `Up=200`, ..., `Delete=211`, `LWin=219`, `RWin=220`).
pub fn x56_key_to_dik_scancode(key: &str) -> Option<u16> {
    x56_key_to_evdev(key).and_then(evdev_to_dik)
}

/// Convierte un scancode DirectInput (`DIK_*`) al nombre canónico en `x56linux`.
pub fn dik_scancode_to_x56_key(code: u16) -> Option<&'static str> {
    dik_to_evdev(code).and_then(evdev_to_x56_key)
}

/// Pares VID/PID (y sus formas de GUID DirectInput, `PIDVID`) del Stick X56
/// (Saitek `0738`, Mad Catz `06a3`, Logitech `046d`).
const X56_STICK_IDS: [&str; 6] = [
    "07382221", "06a32221", "046dc22b", "22210738", "222106a3", "c22b046d",
];

/// Pares VID/PID (y sus formas de GUID DirectInput) del Throttle X56.
const X56_THROTTLE_IDS: [&str; 6] = [
    "0738a221", "06a3a221", "046dc22a", "a2210738", "a22106a3", "c22a046d",
];

/// `true` si `low` contiene `x56` como identificador (no precedido por alfanumérico, p. ej.
/// `0x56`, ni seguido de un dígito, p. ej. `x560`).
fn contains_x56_token(low: &str) -> bool {
    let bytes = low.as_bytes();
    low.match_indices("x56").any(|(idx, _)| {
        let prev_ok = idx
            .checked_sub(1)
            .and_then(|i| bytes.get(i))
            .is_none_or(|b| !b.is_ascii_alphanumeric());
        let next_ok = bytes.get(idx + 3).is_none_or(|b| !b.is_ascii_digit());
        prev_ok && next_ok
    })
}

/// Detecta si un texto (nombre de producto, GUID, ruta `by-id`, VID/PID...) identifica una
/// unidad del X56 y cuál.
///
/// Exige un identificador explícito del X56: VID/PID de Saitek/Mad Catz/Logitech (en cualquier
/// forma: `0738:2221`, `VID_0738&PID_2221`, GUID `{22210738-...}`), o los términos `x56`,
/// `x-56` o `rhino` acompañados de `throttle` / `stick`. Nunca acepta `"stick"` o
/// `"throttle"` por sí solos, de modo que VKB, Thrustmaster o Virpil devuelven `None`.
pub fn detect_x56_device_kind(text: &str) -> Option<DeviceKind> {
    let low = text.to_ascii_lowercase();

    // Forma compacta para VID/PID: sin prefijos `vid`/`pid` ni separadores.
    let compact: String = low
        .replace("vid", "")
        .replace("pid", "")
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    if X56_THROTTLE_IDS.iter().any(|id| compact.contains(id)) {
        return Some(DeviceKind::Throttle);
    }
    if X56_STICK_IDS.iter().any(|id| compact.contains(id)) {
        return Some(DeviceKind::Stick);
    }

    let has_x56_name = contains_x56_token(&low) || low.contains("x-56") || low.contains("rhino");
    if !has_x56_name {
        return None;
    }
    if low.contains("throttle") {
        Some(DeviceKind::Throttle)
    } else if low.contains("stick") {
        Some(DeviceKind::Stick)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "x56-common-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn leftover_temps(dir: &Path) -> Vec<PathBuf> {
        fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.to_string_lossy().contains(".x56tmp."))
            .collect()
    }

    #[test]
    fn atomic_write_file_creates_parents_overwrites_and_cleans_up() {
        let dir = unique_temp_dir("atomic");
        let target = dir.join("nested/deeper/out.xml");

        atomic_write_file(&target, "first ñ ✈".as_bytes()).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "first ñ ✈");

        atomic_write_file(&target, b"second").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "second");
        assert!(leftover_temps(target.parent().unwrap()).is_empty());

        // Destino que es un directorio: error, sin temporales huérfanos.
        let as_dir = dir.join("is_a_dir");
        fs::create_dir_all(as_dir.join("child")).unwrap();
        assert!(atomic_write_file(&as_dir, b"nope").is_err());
        assert!(leftover_temps(&dir).is_empty());
        assert!(as_dir.is_dir());

        // Ruta sin nombre de archivo.
        assert!(atomic_write_file(Path::new("/"), b"x").is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn backup_file_if_exists_never_collides() {
        let dir = unique_temp_dir("backup");
        let src = dir.join("profile.binds");
        assert_eq!(backup_file_if_exists(&src).unwrap(), None);

        fs::write(&src, b"v1").unwrap();
        let mut backups = Vec::new();
        for _ in 0..5 {
            let bak = backup_file_if_exists(&src).unwrap().unwrap();
            backups.push(bak);
        }
        let unique: HashSet<&PathBuf> = backups.iter().collect();
        assert_eq!(unique.len(), backups.len(), "backups collided: {backups:?}");
        for bak in &backups {
            assert_eq!(fs::read(bak).unwrap(), b"v1");
            let name = bak.file_name().unwrap().to_string_lossy().into_owned();
            assert!(name.starts_with("profile.binds.bak."), "{name}");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_x56_device_kind_requires_explicit_identifiers() {
        for text in [
            "VKBsim Gladiator EVO R",
            "VKB-Sim Gunfighter Joystick 231d:0200",
            "Thrustmaster T.16000M Joystick",
            "Thrustmaster TWCS Throttle",
            "VIRPIL Controls 20220407 R-VPC Stick MT-50CM2",
            "VPC Throttle MT-50 CM3",
            "Generic USB Joystick",
            "stick",
            "throttle",
            "device 0x56a3",
            "",
        ] {
            assert_eq!(detect_x56_device_kind(text), None, "{text}");
        }

        let cases = [
            ("Saitek Pro Flight X-56 Rhino Stick", DeviceKind::Stick),
            (
                "Saitek Pro Flight X-56 Rhino Throttle",
                DeviceKind::Throttle,
            ),
            ("Logitech X56 H.O.T.A.S. Stick", DeviceKind::Stick),
            ("Logitech X56 H.O.T.A.S. Throttle", DeviceKind::Throttle),
            (
                "usb-Logitech_X56_HOTAS_Throttle-event-joystick",
                DeviceKind::Throttle,
            ),
            ("{22210738-0000-0000-0000-504944564944}", DeviceKind::Stick),
            (
                "{A2210738-0000-0000-0000-504944564944}",
                DeviceKind::Throttle,
            ),
            ("HID\\VID_0738&PID_2221", DeviceKind::Stick),
            ("VID_046D&PID_C22A", DeviceKind::Throttle),
            ("046d:c22b", DeviceKind::Stick),
            ("06a3:a221", DeviceKind::Throttle),
            ("{C22B046D-0000-0000-0000-504944564944}", DeviceKind::Stick),
            (
                "{A22106A3-0000-0000-0000-504944564944}",
                DeviceKind::Throttle,
            ),
        ];
        for (text, kind) in cases {
            assert_eq!(detect_x56_device_kind(text), Some(kind), "{text}");
        }
        // Identificador X56 sin unidad explícita: ambiguo.
        assert_eq!(detect_x56_device_kind("Logitech X56"), None);
    }

    #[test]
    fn dik_scancodes_roundtrip() {
        let expected = [
            ("Esc", 1),
            ("A", 30),
            ("Space", 57),
            ("F12", 88),
            ("KP0", 82),
            ("KPEnter", 156),
            ("RCtrl", 157),
            ("KPSlash", 181),
            ("SysRq", 183),
            ("RAlt", 184),
            ("Pause", 197),
            ("Home", 199),
            ("Up", 200),
            ("PageUp", 201),
            ("Left", 203),
            ("Right", 205),
            ("End", 207),
            ("Down", 208),
            ("PageDown", 209),
            ("Insert", 210),
            ("Delete", 211),
            ("LWin", 219),
            ("RWin", 220),
        ];
        for (key, dik) in expected {
            assert_eq!(x56_key_to_dik_scancode(key), Some(dik), "{key}");
        }
        assert_eq!(dik_scancode_to_x56_key(219), Some("Meta"));
        assert_eq!(dik_scancode_to_x56_key(220), Some("RMeta"));

        // Ida y vuelta para todo código DIK soportado.
        let mut count = 0;
        for code in 0..=255u16 {
            if let Some(name) = dik_scancode_to_x56_key(code) {
                assert_eq!(x56_key_to_dik_scancode(name), Some(code), "{name}");
                count += 1;
            }
        }
        assert_eq!(count, 103);

        // Códigos evdev extendidos no son DIK válidos (102 = DIK_F15, no Home).
        assert_eq!(dik_scancode_to_x56_key(102), None);
        assert_eq!(dik_scancode_to_x56_key(96), None);
        assert_eq!(dik_scancode_to_x56_key(0), None);
        assert_eq!(x56_key_to_dik_scancode("NotAKey"), None);
    }

    #[test]
    fn meta_keys_map_to_evdev() {
        assert_eq!(x56_key_to_evdev("Meta"), Some(125));
        assert_eq!(x56_key_to_evdev("Super"), Some(125));
        assert_eq!(x56_key_to_evdev("LWin"), Some(125));
        assert_eq!(x56_key_to_evdev("RMeta"), Some(126));
        assert_eq!(x56_key_to_evdev("RWin"), Some(126));
        assert_eq!(evdev_to_x56_key(125), Some("Meta"));
        assert_eq!(evdev_to_x56_key(126), Some("RMeta"));
        assert_eq!(scancode_to_x56_key(125), Some("Meta"));
        // Alias DIK no son evdev.
        assert_eq!(evdev_to_x56_key(156), None);
        assert_eq!(evdev_to_x56_key(219), None);

        for code in 1..=126u16 {
            if let Some(name) = evdev_to_x56_key(code) {
                assert_eq!(x56_key_to_evdev(name), Some(code), "{name}");
                assert!(crate::buttons::is_valid_key_name(name), "{name}");
            }
        }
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
	"3"
	{
		"path"		"D:\\Games\\Steam Library ñ"
	}
}
"#;
        let libs = parse_steam_library_folders(vdf);
        assert_eq!(
            libs,
            vec![
                PathBuf::from("/home/angel/.local/share/Steam"),
                PathBuf::from("/mnt/steam1/SteamLibrary"),
                PathBuf::from("D:\\Games\\Steam Library ñ"),
            ]
        );
        assert!(parse_steam_library_folders("").is_empty());
    }
}
