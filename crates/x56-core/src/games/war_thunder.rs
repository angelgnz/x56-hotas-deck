//! Adaptador de War Thunder (`.blk`) para `x56linux`.
//!
//! Soporta autodetección en Linux Nativo (`~/.config/WarThunder`) y Steam Proton (`AppID 236390`),
//! parser y parcheador jerárquico `.blk` sin pérdidas para `controls { hotkeys { ... } }`
//! (preservando `axes`, `params`, comentarios y entradas intactas), traducción de scancodes
//! Linux/DIK (`keyboardKey:i=...`) y acordes `event{ ... }`, auditoría de conflictos con
//! Interfaz 0 (`joyButton:i=...`), importación/vinculación hacia TOML y exportación / inyección
//! con copia de seguridad `.bak`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use x56_hid::DeviceKind;

use crate::buttons::{catalog_for_device, BindingMode, CommandCell, ModeSlot};
use crate::profile::FullProfile;

use super::common::{
    atomic_write_file, backup_file_if_exists, dedup_canonical_dirs, detect_x56_device_kind,
    dik_scancode_to_x56_key, sanitize_file_stem, steam_compatdata_pfx_dirs,
    x56_key_to_dik_scancode,
};
use super::elite::ImportMode;
use super::{
    ActionMismatch, CellActionLink, GameAdapter, GameAuditReport, GameBindingFile,
    GameCapabilities, GameDescriptor, GameError, GameExportOptions, GameExportReport, GameId,
    GameImportOptions, GameImportReport, GameInstallation, Interface0Conflict, MissingKeyIssue,
    NativeHoldInfo,
};

/// Plantilla `.blk` integrada de War Thunder (`examples/X56DeckWarThunder.blk`).
pub const BUILTIN_WT_TEMPLATE_BLK: &str =
    include_str!("../../../../examples/X56DeckWarThunder.blk");

const WT_GAME_SLUG: &str = "war_thunder";
const WT_STEAM_APP_ID: &str = "236390";

// ---------------------------------------------------------------------------
// Autodetección Linux Nativo / Steam Proton
// ---------------------------------------------------------------------------

fn collect_wt_saves_production_dirs(wt_root: &Path, tag: &str, out: &mut Vec<(PathBuf, String)>) {
    let saves = wt_root.join("Saves");
    let mut found_prod = false;
    if let Ok(entries) = fs::read_dir(&saves) {
        for entry in entries.flatten() {
            let prod = entry.path().join("production");
            if prod.is_dir() {
                out.push((prod, tag.to_string()));
                found_prod = true;
            }
        }
    }
    if !found_prod {
        out.push((wt_root.to_path_buf(), tag.to_string()));
    }
}

/// Detecta carpetas de configuración `.blk` de War Thunder en Linux Nativo y Steam Proton.
pub fn detect_wt_installations() -> Vec<GameInstallation> {
    let mut candidate_dirs: Vec<(PathBuf, String)> = Vec::new();

    if let Ok(env_dir) = std::env::var("X56_WT_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            candidate_dirs.push((PathBuf::from(trimmed), "Custom".to_string()));
        }
    }

    if let Ok(home) = std::env::var("HOME") {
        let wt_native = PathBuf::from(home).join(".config/WarThunder");
        if wt_native.is_dir() {
            collect_wt_saves_production_dirs(&wt_native, "Linux Nativo", &mut candidate_dirs);
        }
    }

    for pfx in steam_compatdata_pfx_dirs(WT_STEAM_APP_ID) {
        let wt_proton = pfx.join("drive_c/users/steamuser/Documents/My Games/WarThunder");
        if wt_proton.is_dir() {
            collect_wt_saves_production_dirs(&wt_proton, "Steam / Proton", &mut candidate_dirs);
        }
    }

    inspect_wt_candidate_dirs(candidate_dirs)
}

fn inspect_wt_candidate_dirs(candidate_dirs: Vec<(PathBuf, String)>) -> Vec<GameInstallation> {
    let deduped: Vec<(PathBuf, String, PathBuf)> = dedup_canonical_dirs(candidate_dirs)
        .into_iter()
        .map(|(dir, tag)| {
            let canon = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
            (dir, tag, canon)
        })
        .collect();

    let mut installations = Vec::new();
    for (idx, (dir, runtime_tag, canon)) in deduped.iter().enumerate() {
        let is_parent_of_other = deduped.iter().enumerate().any(|(j, (_, _, other_canon))| {
            j != idx && other_canon != canon && other_canon.starts_with(canon)
        });
        if is_parent_of_other {
            continue;
        }
        if let Ok(inst) = inspect_wt_dir(dir, runtime_tag) {
            installations.push(inst);
        }
    }

    installations
}

fn collect_blk_files_in_dir(dir: &Path, out: &mut Vec<GameBindingFile>) {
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
        if !file_name.ends_with(".blk") || file_name.contains(".bak") {
            continue;
        }
        let (label, version_label) = fs::read_to_string(&path)
            .ok()
            .and_then(|txt| WarThunderBlkDocument::parse(&txt).ok())
            .map(|doc| {
                let lbl = if doc.base_preset.trim().is_empty() {
                    file_name.trim_end_matches(".blk").to_string()
                } else {
                    doc.base_preset
                };
                let ver = doc.version.map(|v| format!("v{v}"));
                (lbl, ver)
            })
            .unwrap_or_else(|| (file_name.trim_end_matches(".blk").to_string(), None));

        out.push(GameBindingFile {
            path,
            file_name,
            label,
            version_label,
            is_active: false,
        });
    }
}

/// Inspecciona una carpeta de War Thunder (`production/` o `~/.config/WarThunder`).
pub fn inspect_wt_dir(dir: &Path, runtime_tag: &str) -> Result<GameInstallation, GameError> {
    if !dir.is_dir() {
        return Err(GameError::ConfigDirNotFound(GameId::WarThunder));
    }

    let mut files = Vec::new();
    collect_blk_files_in_dir(dir, &mut files);

    let saves_dir = dir.join("Saves");
    if saves_dir.is_dir() {
        collect_blk_files_in_dir(&saves_dir, &mut files);
        if let Ok(entries) = fs::read_dir(&saves_dir) {
            for entry in entries.flatten() {
                let prod = entry.path().join("production");
                if prod.is_dir() {
                    collect_blk_files_in_dir(&prod, &mut files);
                }
            }
        }
    }

    files.sort_by(|a, b| a.path.cmp(&b.path));
    files.dedup_by(|a, b| a.path == b.path);

    let active_idx = files
        .iter()
        .position(|f| {
            let lower = f.file_name.to_ascii_lowercase();
            lower == "profile.config.blk" || lower == "controls.blk" || lower == "machine.blk"
        })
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
        game: GameId::WarThunder,
        config_dir: dir.to_path_buf(),
        runtime_tag: runtime_tag.to_string(),
        active_file,
        files,
        sub_targets: Vec::new(),
        warnings: Vec::new(),
    })
}

// ---------------------------------------------------------------------------
// Traducción de scancodes y botones X56 (War Thunder .blk)
// ---------------------------------------------------------------------------

fn is_wt_modifier(code: u16) -> bool {
    matches!(code, 29 | 157 | 56 | 184 | 42 | 54 | 219 | 220)
}

fn wt_modifier_rank(code: u16) -> (u8, u16) {
    let rank = match code {
        29 => 0,  // LCtrl
        157 => 1, // RCtrl
        56 => 2,  // LAlt
        184 => 3, // RAlt
        42 => 4,  // LShift
        54 => 5,  // RShift
        219 => 6, // Meta / LWin
        220 => 7, // RMeta / RWin
        _ => 8,
    };
    (rank, code)
}

/// Acorde de teclado normalizado en scancodes DirectInput (DIK) de War Thunder.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WtKeyChord {
    pub key: u16,
    pub modifiers: Vec<u16>,
}

impl WtKeyChord {
    pub fn normalized(key: u16, mut modifiers: Vec<u16>) -> Self {
        modifiers.retain(|&m| m != key);
        modifiers.sort_by_key(|a| wt_modifier_rank(*a));
        modifiers.dedup();
        Self { key, modifiers }
    }

    pub fn from_x56_keys(keys: &[String]) -> Result<Self, GameError> {
        if keys.is_empty() {
            return Err(GameError::InvalidInput(
                "cannot convert empty key chord for War Thunder".into(),
            ));
        }

        let mut codes = Vec::with_capacity(keys.len());
        for k in keys {
            let code = x56_key_to_dik_scancode(k).ok_or_else(|| {
                GameError::InvalidInput(format!("unsupported War Thunder key '{k}'"))
            })?;
            codes.push(code);
        }

        Self::from_scancodes(&codes).ok_or_else(|| {
            GameError::InvalidInput("cannot convert empty key chord for War Thunder".into())
        })
    }

    pub fn from_scancodes(codes: &[u16]) -> Option<Self> {
        if codes.is_empty() {
            return None;
        }
        let mut normalized_codes = Vec::with_capacity(codes.len());
        for &c in codes {
            let x56 = dik_scancode_to_x56_key(c)?;
            let canon = x56_key_to_dik_scancode(x56)?;
            normalized_codes.push(canon);
        }

        let mut modifiers = Vec::new();
        let mut primary: Option<u16> = None;
        for (idx, &code) in normalized_codes.iter().enumerate() {
            let is_last = idx + 1 == normalized_codes.len();
            if is_wt_modifier(code) && (!is_last || primary.is_some()) {
                modifiers.push(code);
            } else if let Some(prev) = primary.replace(code) {
                modifiers.push(prev);
            }
        }

        let key = primary?;
        Some(Self::normalized(key, modifiers))
    }

    pub fn to_scancodes(&self) -> Vec<u16> {
        let mut out = Vec::with_capacity(self.modifiers.len() + 1);
        out.extend_from_slice(&self.modifiers);
        out.push(self.key);
        out
    }

    pub fn to_x56_keys(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.modifiers.len() + 1);
        for &m in &self.modifiers {
            if let Some(name) = dik_scancode_to_x56_key(m) {
                out.push(name.to_string());
            }
        }
        if let Some(name) = dik_scancode_to_x56_key(self.key) {
            out.push(name.to_string());
        }
        out
    }

    pub fn display_string(&self) -> String {
        self.to_x56_keys().join(" + ")
    }
}

/// Resuelve un índice de botón local (`0..`) para una unidad X56 a `button_id` de `x56-core`.
pub fn wt_joy_button_to_button_id_for_device(
    button_index: u16,
    device: DeviceKind,
) -> Option<String> {
    catalog_for_device(device)
        .into_iter()
        .find(|d| d.index < 100 && u16::from(d.index) == button_index)
        .map(|d| d.id)
}

/// Resuelve `joyButton:i=<N>` (0-indexado, fallback `DeviceKind::Stick`) a `button_id` de `x56-core`.
pub fn wt_joy_button_to_button_id(button_index: u16) -> Option<String> {
    wt_joy_button_to_button_id_for_device(button_index, DeviceKind::Stick)
}

// ---------------------------------------------------------------------------
// Parser jerárquico .blk sin pérdidas y parcheador quirúrgico
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WtHotkeyEntry {
    pub action_id: String,
    pub chords: Vec<WtKeyChord>,
    pub joy_buttons: Vec<u16>,
}

/// Entrada de `deviceMapping{ joystick{ ... } }` en un `.blk` de War Thunder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WtDeviceMappingEntry {
    pub name: String,
    pub dev_id: String,
    pub buttons_offset: u16,
    pub buttons_count: u16,
    pub x56_kind: Option<DeviceKind>,
}

/// Documento `.blk` de War Thunder con mutaciones quirúrgicas sin pérdidas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WarThunderBlkDocument {
    pub raw_blk: String,
    pub base_preset: String,
    pub version: Option<u32>,
    pub hotkeys: BTreeMap<String, WtHotkeyEntry>,
    pub device_mappings: Vec<WtDeviceMappingEntry>,
}

#[derive(Debug, Clone)]
struct BlkProp {
    name: String,
    value: String,
    full_start: usize,
    full_end: usize,
    val_start: usize,
    val_end: usize,
}

#[derive(Debug, Clone)]
struct BlkBlock {
    name: String,
    open_brace: usize,
    close_brace: usize,
    full_start: usize,
    full_end: usize,
    items: Vec<BlkItem>,
}

#[derive(Debug, Clone)]
enum BlkItem {
    Prop(BlkProp),
    Block(BlkBlock),
}

struct BlkParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> BlkParser<'a> {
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

    fn skip_ws_and_comments(&mut self) -> Result<(), GameError> {
        loop {
            while let Some(b) = self.peek() {
                if b.is_ascii_whitespace() || b == b';' {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            if self.starts_with("//") {
                self.pos += 2;
                while let Some(b) = self.peek() {
                    self.pos += 1;
                    if b == b'\n' {
                        break;
                    }
                }
            } else if self.starts_with("/*") {
                self.pos += 2;
                let Some(rel) = self.src[self.pos..].find("*/") else {
                    return Err(GameError::InvalidInput("unterminated .blk comment".into()));
                };
                self.pos += rel + 2;
            } else {
                break;
            }
        }
        Ok(())
    }

    fn parse_quoted_value(&mut self) -> Result<(String, usize, usize), GameError> {
        let val_start = self.pos;
        let quote = self
            .peek()
            .filter(|&b| b == b'"' || b == b'\'')
            .ok_or_else(|| GameError::InvalidInput("expected quoted .blk string".into()))?;
        self.pos += 1;
        let mut out = String::new();
        while !self.is_eof() {
            let Some(ch) = self.src[self.pos..].chars().next() else {
                break;
            };
            self.pos += ch.len_utf8();
            if ch as u32 == quote as u32 {
                return Ok((out, val_start, self.pos));
            }
            if ch == '\\' {
                let esc = self.src[self.pos..].chars().next().ok_or_else(|| {
                    GameError::InvalidInput("unterminated .blk string escape".into())
                })?;
                self.pos += esc.len_utf8();
                match esc {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    '\'' => out.push('\''),
                    other => out.push(other),
                }
            } else {
                out.push(ch);
            }
        }
        Err(GameError::InvalidInput("unterminated .blk string".into()))
    }

    fn parse_unquoted_value(&mut self, prop_type: Option<&str>) -> (String, usize, usize) {
        let val_start = self.pos;
        let mut bracket_depth: usize = 0;
        while let Some(ch) = self.src[self.pos..].chars().next() {
            if ch == '[' {
                bracket_depth += 1;
                self.pos += 1;
                continue;
            }
            if ch == ']' {
                bracket_depth = bracket_depth.saturating_sub(1);
                self.pos += 1;
                continue;
            }
            if ch == ' ' || ch == '\t' {
                if bracket_depth > 0 {
                    self.pos += 1;
                    continue;
                }
                let mut la = self.pos;
                while let Some(&b) = self.bytes.get(la) {
                    if b == b' ' || b == b'\t' {
                        la += 1;
                    } else {
                        break;
                    }
                }
                let next_ch = self.src[la..].chars().next();
                let prev_was_comma = self.src[val_start..self.pos].trim_end().ends_with(',');
                let next_is_comma = next_ch == Some(',');
                let next_is_eol_or_delim = matches!(
                    next_ch,
                    None | Some('\n') | Some('\r') | Some(';') | Some('}') | Some('{')
                ) || self.src[la..].starts_with("//")
                    || self.src[la..].starts_with("/*");
                let is_multi_type = matches!(
                    prop_type,
                    Some("p2" | "p3" | "p4" | "ip2" | "ip3" | "c" | "m")
                );
                let next_looks_like_component = next_ch.is_some_and(|c| {
                    c.is_ascii_digit() || c == '-' || c == '+' || c == '.' || c == '['
                });

                if !next_is_eol_or_delim
                    && (prev_was_comma
                        || next_is_comma
                        || (is_multi_type && next_looks_like_component))
                {
                    self.pos = la;
                    continue;
                }
                break;
            }
            if bracket_depth == 0 {
                if ch.is_ascii_whitespace()
                    || ch == ';'
                    || ch == '}'
                    || ch == '{'
                    || self.starts_with("//")
                    || self.starts_with("/*")
                {
                    break;
                }
            } else if ch == '}' || ch == '{' {
                break;
            }
            self.pos += ch.len_utf8();
        }
        let val_end = self.pos;
        (self.src[val_start..val_end].to_string(), val_start, val_end)
    }

    fn parse_items(&mut self, inside_block: bool) -> Result<Vec<BlkItem>, GameError> {
        let mut items = Vec::new();
        loop {
            self.skip_ws_and_comments()?;
            if self.is_eof() {
                if inside_block {
                    return Err(GameError::InvalidInput("unclosed .blk block '{'".into()));
                }
                break;
            }
            if self.peek() == Some(b'}') {
                if !inside_block {
                    return Err(GameError::InvalidInput("unexpected '}' in .blk".into()));
                }
                break;
            }

            let item_start = self.pos;
            let name_start = self.pos;
            while let Some(ch) = self.src[self.pos..].chars().next() {
                if ch.is_ascii_whitespace()
                    || ch == '{'
                    || ch == '}'
                    || ch == ':'
                    || ch == '='
                    || ch == ';'
                {
                    break;
                }
                self.pos += ch.len_utf8();
            }
            let name = self.src[name_start..self.pos].to_string();
            if name.is_empty() {
                return Err(GameError::InvalidInput(format!(
                    "expected identifier in .blk at byte {item_start}"
                )));
            }

            self.skip_ws_and_comments()?;
            if self.peek() == Some(b'{') {
                let open_brace = self.pos;
                self.pos += 1;
                let sub_items = self.parse_items(true)?;
                if self.peek() != Some(b'}') {
                    return Err(GameError::InvalidInput(format!(
                        "expected '}}' for block '{name}'"
                    )));
                }
                let close_brace = self.pos;
                self.pos += 1;
                items.push(BlkItem::Block(BlkBlock {
                    name,
                    open_brace,
                    close_brace,
                    full_start: item_start,
                    full_end: self.pos,
                    items: sub_items,
                }));
                continue;
            }

            let mut prop_type: Option<String> = None;
            if self.peek() == Some(b':') {
                self.pos += 1;
                let type_start = self.pos;
                while let Some(ch) = self.src[self.pos..].chars().next() {
                    if ch.is_ascii_whitespace() || ch == '=' || ch == '}' {
                        break;
                    }
                    self.pos += ch.len_utf8();
                }
                let t = &self.src[type_start..self.pos];
                if !t.is_empty() {
                    prop_type = Some(t.to_string());
                }
                self.skip_ws_and_comments()?;
            }

            if self.peek() != Some(b'=') {
                return Err(GameError::InvalidInput(format!(
                    "expected '=' or '{{' after '{name}' at byte {}",
                    self.pos
                )));
            }
            self.pos += 1;
            self.skip_ws_and_comments()?;

            let (value, val_start, val_end) = match self.peek() {
                Some(b'"') | Some(b'\'') => self.parse_quoted_value()?,
                _ => self.parse_unquoted_value(prop_type.as_deref()),
            };
            items.push(BlkItem::Prop(BlkProp {
                name,
                value,
                full_start: item_start,
                full_end: val_end,
                val_start,
                val_end,
            }));
        }
        Ok(items)
    }
}

fn find_block<'a>(items: &'a [BlkItem], name: &str) -> Option<&'a BlkBlock> {
    items.iter().find_map(|it| match it {
        BlkItem::Block(b) if b.name == name => Some(b),
        _ => None,
    })
}

fn find_prop<'a>(items: &'a [BlkItem], name: &str) -> Option<&'a BlkProp> {
    items.iter().find_map(|it| match it {
        BlkItem::Prop(p) if p.name == name => Some(p),
        _ => None,
    })
}

struct ParsedWtBlk {
    root_items: Vec<BlkItem>,
    base_preset: String,
    version: Option<u32>,
    hotkeys: BTreeMap<String, WtHotkeyEntry>,
    device_mappings: Vec<WtDeviceMappingEntry>,
}

fn parse_wt_blk(blk: &str) -> Result<ParsedWtBlk, GameError> {
    let mut parser = BlkParser::new(blk);
    let root_items = parser.parse_items(false)?;

    let scope_items: &[BlkItem] = if let Some(controls) = find_block(&root_items, "controls") {
        &controls.items
    } else {
        &root_items
    };

    let base_preset = find_prop(scope_items, "basePreset")
        .map(|p| p.value.clone())
        .unwrap_or_default();
    let version = find_prop(scope_items, "version").and_then(|p| p.value.parse::<u32>().ok());

    let mut device_mappings = Vec::new();
    if let Some(dm_block) = find_block(scope_items, "deviceMapping") {
        for item in &dm_block.items {
            let BlkItem::Block(joy_blk) = item else {
                continue;
            };
            if joy_blk.name != "joystick" {
                continue;
            }
            let Some(buttons_offset) = find_prop(&joy_blk.items, "buttonsOffset")
                .and_then(|p| p.value.parse::<u16>().ok())
            else {
                continue;
            };
            let buttons_count = find_prop(&joy_blk.items, "buttonsCount")
                .and_then(|p| p.value.parse::<u16>().ok())
                .unwrap_or(0);
            let dev_id = find_prop(&joy_blk.items, "devId")
                .map(|p| p.value.clone())
                .unwrap_or_default();
            let name = find_prop(&joy_blk.items, "name")
                .map(|p| p.value.clone())
                .unwrap_or_default();
            let x56_kind =
                detect_x56_device_kind(&dev_id).or_else(|| detect_x56_device_kind(&name));
            device_mappings.push(WtDeviceMappingEntry {
                name,
                dev_id,
                buttons_offset,
                buttons_count,
                x56_kind,
            });
        }
    }

    let mut hotkeys: BTreeMap<String, WtHotkeyEntry> = BTreeMap::new();
    if let Some(hk_block) = find_block(scope_items, "hotkeys") {
        for item in &hk_block.items {
            let BlkItem::Block(act_blk) = item else {
                continue;
            };
            let entry = hotkeys
                .entry(act_blk.name.clone())
                .or_insert_with(|| WtHotkeyEntry {
                    action_id: act_blk.name.clone(),
                    chords: Vec::new(),
                    joy_buttons: Vec::new(),
                });

            let mut direct_kb_codes: Vec<u16> = Vec::new();
            for sub in &act_blk.items {
                match sub {
                    BlkItem::Prop(p) => {
                        if p.name == "keyboardKey" {
                            if let Ok(code) = p.value.parse::<u16>() {
                                direct_kb_codes.push(code);
                            }
                        } else if p.name == "joyButton" {
                            if let Ok(btn) = p.value.parse::<u16>() {
                                if !entry.joy_buttons.contains(&btn) {
                                    entry.joy_buttons.push(btn);
                                }
                            }
                        }
                    }
                    BlkItem::Block(ev_blk) if ev_blk.name == "event" => {
                        let mut ev_kb_codes = Vec::new();
                        for ev_item in &ev_blk.items {
                            if let BlkItem::Prop(p) = ev_item {
                                if p.name == "keyboardKey" {
                                    if let Ok(code) = p.value.parse::<u16>() {
                                        ev_kb_codes.push(code);
                                    }
                                } else if p.name == "joyButton" {
                                    if let Ok(btn) = p.value.parse::<u16>() {
                                        if !entry.joy_buttons.contains(&btn) {
                                            entry.joy_buttons.push(btn);
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(chord) = WtKeyChord::from_scancodes(&ev_kb_codes) {
                            if !entry.chords.contains(&chord) {
                                entry.chords.push(chord);
                            }
                        }
                    }
                    _ => {}
                }
            }

            if !direct_kb_codes.is_empty() {
                if let Some(chord) = WtKeyChord::from_scancodes(&direct_kb_codes) {
                    if !entry.chords.contains(&chord) {
                        entry.chords.push(chord);
                    }
                }
            }
        }
    }

    Ok(ParsedWtBlk {
        root_items,
        base_preset,
        version,
        hotkeys,
        device_mappings,
    })
}

fn blk_escape_string(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn remove_span_cleanly(src: &mut String, start: usize, end: usize) {
    let line_start = src[..start].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let line_end = src[end..]
        .find('\n')
        .map(|i| end + i + 1)
        .unwrap_or(src.len());

    let before_on_line = &src[line_start..start];
    let after_end_line = if line_end > end && src.as_bytes().get(line_end - 1) == Some(&b'\n') {
        line_end - 1
    } else {
        line_end
    };
    let after_on_line = &src[end..after_end_line];

    if before_on_line.chars().all(|c| c == ' ' || c == '\t')
        && after_on_line
            .chars()
            .all(|c| c == ' ' || c == '\t' || c == '\r')
    {
        src.replace_range(line_start..line_end, "");
    } else {
        let mut adj_end = end;
        if src.as_bytes().get(adj_end) == Some(&b' ') {
            adj_end += 1;
        }
        src.replace_range(start..adj_end, "");
    }
}

fn format_wt_chord_inner(chord: &WtKeyChord, prop_indent: &str) -> String {
    if chord.modifiers.is_empty() {
        format!("{prop_indent}keyboardKey:i={}\n", chord.key)
    } else {
        let inner_indent = format!("{prop_indent}  ");
        let mut out = format!("{prop_indent}event{{\n");
        for code in chord.to_scancodes() {
            out.push_str(&format!("{inner_indent}keyboardKey:i={code}\n"));
        }
        out.push_str(&format!("{prop_indent}}}\n"));
        out
    }
}

fn indent_of_line_at(src: &str, pos: usize) -> String {
    let line_start = src[..pos].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let ws: String = src[line_start..pos]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect();
    ws
}

impl WarThunderBlkDocument {
    pub fn parse(blk: &str) -> Result<Self, GameError> {
        let parsed = parse_wt_blk(blk)?;
        Ok(Self {
            raw_blk: blk.to_string(),
            base_preset: parsed.base_preset,
            version: parsed.version,
            hotkeys: parsed.hotkeys,
            device_mappings: parsed.device_mappings,
        })
    }

    pub fn load_from_file(path: impl AsRef<Path>) -> Result<Self, GameError> {
        let path_ref = path.as_ref();
        let blk = fs::read_to_string(path_ref).map_err(|source| GameError::Io {
            path: path_ref.to_path_buf(),
            source,
        })?;
        Self::parse(&blk)
    }

    pub fn builtin_template() -> Result<Self, GameError> {
        Self::parse(BUILTIN_WT_TEMPLATE_BLK)
    }

    pub fn to_blk(&self) -> &str {
        &self.raw_blk
    }

    /// Resuelve un `joyButton:i=<N>` al `button_id` X56 usando `deviceMapping` si existe,
    /// o `DeviceKind::Stick` por defecto cuando no hay `deviceMapping` en el documento.
    pub fn joy_button_to_button_id(&self, button_index: u16) -> Option<String> {
        if self.device_mappings.is_empty() {
            return wt_joy_button_to_button_id(button_index);
        }
        for mapping in &self.device_mappings {
            if let Some(local) = button_index.checked_sub(mapping.buttons_offset) {
                if local < mapping.buttons_count {
                    return mapping
                        .x56_kind
                        .and_then(|kind| wt_joy_button_to_button_id_for_device(local, kind));
                }
            }
        }
        None
    }

    fn resync(&mut self) -> Result<(), GameError> {
        let parsed = parse_wt_blk(&self.raw_blk)?;
        self.base_preset = parsed.base_preset;
        self.version = parsed.version;
        self.hotkeys = parsed.hotkeys;
        self.device_mappings = parsed.device_mappings;
        Ok(())
    }

    /// Actualiza `basePreset:t="..."` dentro de `controls{ ... }`.
    pub fn set_base_preset(&mut self, name: &str) -> Result<(), GameError> {
        let clean = name.trim();
        let escaped = blk_escape_string(clean);
        let parsed = parse_wt_blk(&self.raw_blk)?;
        let controls_opt = find_block(&parsed.root_items, "controls");
        let scope_items: &[BlkItem] = controls_opt
            .map(|c| c.items.as_slice())
            .unwrap_or(&parsed.root_items);

        if let Some(prop) = find_prop(scope_items, "basePreset") {
            self.raw_blk
                .replace_range(prop.val_start..prop.val_end, &format!("\"{escaped}\""));
        } else if let Some(controls) = controls_opt {
            let insert_pos = controls.open_brace + 1;
            self.raw_blk
                .insert_str(insert_pos, &format!("\n  basePreset:t=\"{escaped}\""));
        } else {
            self.raw_blk
                .insert_str(0, &format!("basePreset:t=\"{escaped}\"\n"));
        }

        self.resync()
    }

    /// Parchea o inserta el enlace de teclado (`keyboardKey:i=` / `event{ ... }`) para `ID_*`.
    pub fn set_action_keyboard_binding(
        &mut self,
        action_id: &str,
        chord: &WtKeyChord,
    ) -> Result<(), GameError> {
        let clean_id = action_id.trim();
        if clean_id.is_empty()
            || clean_id
                .chars()
                .any(|c| c.is_whitespace() || matches!(c, '{' | '}' | '=' | ':' | ';'))
        {
            return Err(GameError::InvalidInput(format!(
                "invalid War Thunder action id '{clean_id}'"
            )));
        }

        let parsed = parse_wt_blk(&self.raw_blk)?;
        let controls_opt = find_block(&parsed.root_items, "controls");
        let scope_items: &[BlkItem] = controls_opt
            .map(|c| c.items.as_slice())
            .unwrap_or(&parsed.root_items);

        if let Some(hk_block) = find_block(scope_items, "hotkeys") {
            let matching_blocks: Vec<&BlkBlock> = hk_block
                .items
                .iter()
                .filter_map(|it| match it {
                    BlkItem::Block(b) if b.name == clean_id => Some(b),
                    _ => None,
                })
                .collect();

            if !matching_blocks.is_empty() {
                let mut spans_to_remove: Vec<(usize, usize)> = Vec::new();
                for act_block in matching_blocks {
                    for sub in &act_block.items {
                        match sub {
                            BlkItem::Prop(p) if p.name == "keyboardKey" => {
                                spans_to_remove.push((p.full_start, p.full_end));
                            }
                            BlkItem::Block(ev_blk) if ev_blk.name == "event" => {
                                let has_kb = ev_blk.items.iter().any(
                                    |it| matches!(it, BlkItem::Prop(p) if p.name == "keyboardKey"),
                                );
                                let has_joy = ev_blk.items.iter().any(
                                    |it| matches!(it, BlkItem::Prop(p) if p.name == "joyButton"),
                                );
                                if has_kb && !has_joy {
                                    spans_to_remove.push((ev_blk.full_start, ev_blk.full_end));
                                } else if has_kb {
                                    for it in &ev_blk.items {
                                        if let BlkItem::Prop(p) = it {
                                            if p.name == "keyboardKey" {
                                                spans_to_remove.push((p.full_start, p.full_end));
                                            }
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }

                spans_to_remove.sort_by_key(|a| std::cmp::Reverse(a.0));
                for (s, e) in spans_to_remove {
                    remove_span_cleanly(&mut self.raw_blk, s, e);
                }

                // Re-localizar el bloque `ID_*` tras remover spans anteriores
                let parsed_after = parse_wt_blk(&self.raw_blk)?;
                let scope_after = find_block(&parsed_after.root_items, "controls")
                    .map(|c| c.items.as_slice())
                    .unwrap_or(&parsed_after.root_items);
                if let Some(hk_after) = find_block(scope_after, "hotkeys") {
                    if let Some(act_after) = find_block(&hk_after.items, clean_id) {
                        let base_indent = indent_of_line_at(&self.raw_blk, act_after.full_start);
                        let prop_indent = format!("{base_indent}  ");
                        let formatted = format_wt_chord_inner(chord, &prop_indent);

                        let close_line_start = self.raw_blk[..act_after.close_brace]
                            .rfind('\n')
                            .map(|i| i + 1)
                            .unwrap_or(act_after.open_brace + 1);
                        let insert_pos = if close_line_start > act_after.open_brace {
                            close_line_start
                        } else {
                            self.raw_blk.insert(act_after.close_brace, '\n');
                            act_after.close_brace + 1
                        };
                        self.raw_blk.insert_str(insert_pos, &formatted);
                    }
                }
                return self.resync();
            }

            let hk_indent = indent_of_line_at(&self.raw_blk, hk_block.full_start);
            let act_indent = format!("{hk_indent}  ");
            let prop_indent = format!("{act_indent}  ");
            let inner = format_wt_chord_inner(chord, &prop_indent);
            let new_act = format!("\n{act_indent}{clean_id}{{\n{inner}{act_indent}}}\n");

            let close_line_start = self.raw_blk[..hk_block.close_brace]
                .rfind('\n')
                .map(|i| i + 1)
                .unwrap_or(hk_block.close_brace);
            let insert_pos = if close_line_start > hk_block.open_brace {
                close_line_start
            } else {
                hk_block.close_brace
            };
            self.raw_blk.insert_str(insert_pos, &new_act);
            return self.resync();
        }

        let inner = format_wt_chord_inner(chord, "      ");
        let new_hk = format!("\n  hotkeys{{\n    {clean_id}{{\n{inner}    }}\n  }}\n");
        if let Some(controls) = controls_opt {
            self.raw_blk.insert_str(controls.close_brace, &new_hk);
        } else {
            self.raw_blk.push_str(&new_hk);
        }

        self.resync()
    }

    /// Elimina enlaces `joyButton:i=<N>` que correspondan a `target_button_id` en todos los
    /// bloques hermanos `action_id` dentro de `hotkeys{}`.
    pub fn strip_joy_button_from_action(
        &mut self,
        action_id: &str,
        target_button_id: &str,
    ) -> Result<bool, GameError> {
        let parsed = parse_wt_blk(&self.raw_blk)?;
        let scope_items = find_block(&parsed.root_items, "controls")
            .map(|c| c.items.as_slice())
            .unwrap_or(&parsed.root_items);
        let Some(hk_block) = find_block(scope_items, "hotkeys") else {
            return Ok(false);
        };

        let mut spans_to_remove: Vec<(usize, usize)> = Vec::new();
        for item in &hk_block.items {
            let BlkItem::Block(act_block) = item else {
                continue;
            };
            if act_block.name != action_id {
                continue;
            }
            for sub in &act_block.items {
                match sub {
                    BlkItem::Prop(p) if p.name == "joyButton" => {
                        if let Ok(btn) = p.value.parse::<u16>() {
                            if self.joy_button_to_button_id(btn).as_deref()
                                == Some(target_button_id)
                            {
                                spans_to_remove.push((p.full_start, p.full_end));
                            }
                        }
                    }
                    BlkItem::Block(ev_blk) if ev_blk.name == "event" => {
                        let mut matching_joy_spans = Vec::new();
                        let mut has_kb = false;
                        for ev_it in &ev_blk.items {
                            if let BlkItem::Prop(p) = ev_it {
                                if p.name == "keyboardKey" {
                                    has_kb = true;
                                } else if p.name == "joyButton" {
                                    if let Ok(btn) = p.value.parse::<u16>() {
                                        if self.joy_button_to_button_id(btn).as_deref()
                                            == Some(target_button_id)
                                        {
                                            matching_joy_spans.push((p.full_start, p.full_end));
                                        }
                                    }
                                }
                            }
                        }
                        if !matching_joy_spans.is_empty() {
                            if !has_kb {
                                spans_to_remove.push((ev_blk.full_start, ev_blk.full_end));
                            } else {
                                spans_to_remove.extend(matching_joy_spans);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        if spans_to_remove.is_empty() {
            return Ok(false);
        }

        spans_to_remove.sort_by_key(|a| std::cmp::Reverse(a.0));
        for (s, e) in spans_to_remove {
            remove_span_cleanly(&mut self.raw_blk, s, e);
        }

        self.resync()?;
        Ok(true)
    }
}

// ---------------------------------------------------------------------------
// Auditoría, Importación, Exportación e Inyección
// ---------------------------------------------------------------------------

fn build_wt_keyboard_index(doc: &WarThunderBlkDocument) -> BTreeMap<WtKeyChord, Vec<String>> {
    let mut index: BTreeMap<WtKeyChord, Vec<String>> = BTreeMap::new();
    for (action_id, entry) in &doc.hotkeys {
        for chord in &entry.chords {
            let list = index.entry(chord.clone()).or_default();
            if !list.contains(action_id) {
                list.push(action_id.clone());
            }
        }
    }
    index
}

fn describe_entry_keyboard(entry: &WtHotkeyEntry) -> String {
    if entry.chords.is_empty() {
        "{unassigned}".to_string()
    } else {
        entry
            .chords
            .iter()
            .map(WtKeyChord::display_string)
            .collect::<Vec<_>>()
            .join(" / ")
    }
}

pub fn audit_profile_against_wt(
    profile: &FullProfile,
    doc: &WarThunderBlkDocument,
) -> GameAuditReport {
    let mut report = GameAuditReport {
        game: GameId::WarThunder,
        preset_name: doc.base_preset.clone(),
        keyboard_layout: None,
        ..GameAuditReport::default()
    };

    let chord_index = build_wt_keyboard_index(doc);
    let mut uinput_buttons: BTreeMap<String, Vec<ModeSlot>> = BTreeMap::new();

    if let Some(prog) = &profile.programming {
        for button_id in prog.configured_native_buttons_for_game(WT_GAME_SLUG) {
            match prog.native_binding_actions_for_game(&button_id, WT_GAME_SLUG) {
                Ok(actions) => {
                    if !report
                        .native_hold_buttons
                        .iter()
                        .any(|h| h.button_id == button_id)
                    {
                        report
                            .native_hold_buttons
                            .push(NativeHoldInfo { button_id, actions });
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

                let cell_actions = cell.actions_for_game(WT_GAME_SLUG);
                if !cell_actions.is_empty() {
                    report.explicit_actions_count += 1;
                }

                if cell.is_sequence() {
                    let mut all_ok = true;
                    for step in cell.effective_steps() {
                        match WtKeyChord::from_x56_keys(&step.keys) {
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

                let Ok(chord) = WtKeyChord::from_x56_keys(&cell.keys) else {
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
                    for act_id in &cell_actions {
                        match doc.hotkeys.get(act_id) {
                            Some(entry) if entry.chords.contains(&chord) => {}
                            Some(entry) => {
                                all_match = false;
                                report.mismatched_actions.push(ActionMismatch {
                                    mode,
                                    button_id: button_id.clone(),
                                    action: act_id.clone(),
                                    toml_keys: chord.display_string(),
                                    game_keys: describe_entry_keyboard(entry),
                                });
                            }
                            None => {
                                all_match = false;
                                report.mismatched_actions.push(ActionMismatch {
                                    mode,
                                    button_id: button_id.clone(),
                                    action: act_id.clone(),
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
    for (action_id, entry) in &doc.hotkeys {
        for &btn_idx in &entry.joy_buttons {
            if let Some(btn_id) = doc.joy_button_to_button_id(btn_idx) {
                let list = joy_actions_by_btn.entry(btn_id).or_default();
                if !list.contains(action_id) {
                    list.push(action_id.clone());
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
        } else if let Some(existing) = report
            .native_hold_buttons
            .iter_mut()
            .find(|h| h.button_id == button_id)
        {
            for action in actions {
                if !existing.actions.contains(&action) {
                    existing.actions.push(action);
                }
            }
        } else {
            report
                .native_hold_buttons
                .push(NativeHoldInfo { button_id, actions });
        }
    }

    report
}

pub fn import_wt_into_profile(
    profile: &mut FullProfile,
    doc: &WarThunderBlkDocument,
    mode: ImportMode,
) -> Result<GameImportReport, GameError> {
    let mut report = GameImportReport {
        game: GameId::WarThunder,
        ..GameImportReport::default()
    };
    let chord_index = build_wt_keyboard_index(doc);
    let prog = profile.programming.get_or_insert_with(Default::default);

    match mode {
        ImportMode::LinkExisting {
            sync_keys_from_binds,
        } => {
            for slot in ModeSlot::ALL {
                let button_ids: Vec<String> =
                    prog.bindings_for(slot).cells.keys().cloned().collect();
                for button_id in button_ids {
                    if prog.is_native_button(&button_id) {
                        continue;
                    }
                    let Some(cell) = prog.bindings_for_mut(slot).cells.get_mut(&button_id) else {
                        continue;
                    };
                    if !cell.is_assigned() || cell.is_sequence() {
                        continue;
                    }
                    let current_actions = cell.actions_for_game(WT_GAME_SLUG);
                    if sync_keys_from_binds && !current_actions.is_empty() {
                        if let Some(first_act) = current_actions.first() {
                            if let Some(entry) = doc.hotkeys.get(first_act) {
                                if let Some(c) = entry.chords.first() {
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
                        if let Ok(chord) = WtKeyChord::from_x56_keys(&cell.keys) {
                            if let Some(actions) = chord_index.get(&chord) {
                                cell.set_actions_for_game(WT_GAME_SLUG, actions.clone());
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
            for (action_id, entry) in &doc.hotkeys {
                for &btn_idx in &entry.joy_buttons {
                    if let Some(btn_id) = doc.joy_button_to_button_id(btn_idx) {
                        let list = joy_to_actions.entry(btn_id).or_default();
                        if !list.contains(action_id) {
                            list.push(action_id.clone());
                        }
                    }
                }
            }

            for (button_id, actions) in joy_to_actions {
                let mut found_chord: Option<WtKeyChord> = None;
                for act in &actions {
                    if let Some(entry) = doc.hotkeys.get(act) {
                        if let Some(c) = entry.chords.first() {
                            found_chord = Some(c.clone());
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

                let display_name = actions
                    .first()
                    .cloned()
                    .unwrap_or_else(|| button_id.clone());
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
                new_cell.set_actions_for_game(WT_GAME_SLUG, actions);
                prog.bindings_for_mut(target_mode)
                    .cells
                    .insert(button_id.clone(), new_cell);
                if overwrite {
                    prog.set_binding_mode(button_id, BindingMode::Keyboard);
                }
                report.cells_imported += 1;
            }
        }
    }

    if profile.target_game.is_none() {
        profile.target_game = Some(WT_GAME_SLUG.to_string());
    }

    let assigned_chords: BTreeSet<WtKeyChord> = ModeSlot::ALL
        .into_iter()
        .flat_map(|m| prog.bindings_for(m).cells.iter())
        .filter(|(button_id, c)| {
            !prog.is_native_button(button_id) && c.is_assigned() && !c.is_sequence()
        })
        .filter_map(|(_, c)| WtKeyChord::from_x56_keys(&c.keys).ok())
        .collect();

    for (action_id, entry) in &doc.hotkeys {
        if let Some(chord) = entry.chords.first() {
            if !assigned_chords.contains(chord) {
                report
                    .unassigned_keyboard_actions
                    .push((action_id.clone(), chord.to_x56_keys()));
            }
        }
    }

    Ok(report)
}

pub fn export_profile_to_wt(
    profile: &FullProfile,
    template: &WarThunderBlkDocument,
    opts: &GameExportOptions,
) -> Result<(WarThunderBlkDocument, GameExportReport), GameError> {
    let mut doc = template.clone();
    let target_name = opts
        .preset_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if template.base_preset.trim().is_empty() {
                "X56DeckWarThunder"
            } else {
                template.base_preset.trim()
            }
        })
        .to_string();
    doc.set_base_preset(&target_name)?;

    let mut report = GameExportReport {
        game: GameId::WarThunder,
        preset_name: doc.base_preset.clone(),
        ..GameExportReport::default()
    };

    let mut uinput_buttons = HashSet::new();
    if let Some(prog) = &profile.programming {
        report.native_buttons = prog.configured_native_buttons_for_game(WT_GAME_SLUG);
        for mode in ModeSlot::ALL {
            for (button_id, cell) in &prog.bindings_for(mode).cells {
                if prog.is_native_button(button_id) {
                    continue;
                }
                if !cell.is_assigned() {
                    continue;
                }
                uinput_buttons.insert(button_id.clone());

                let cell_actions = cell.actions_for_game(WT_GAME_SLUG);
                if cell_actions.is_empty() {
                    if !cell.is_sequence() {
                        report.unlinked_cells.push((mode, button_id.clone()));
                    }
                    continue;
                }
                if cell.is_sequence() {
                    continue;
                }

                let chord = WtKeyChord::from_x56_keys(&cell.keys)?;
                for act_id in &cell_actions {
                    doc.set_action_keyboard_binding(act_id, &chord)?;
                    if !report.actions_updated.contains(act_id) {
                        report.actions_updated.push(act_id.clone());
                    }
                }
            }
        }
    }

    if opts.strip_conflicting_interface0 && !uinput_buttons.is_empty() {
        let mut to_strip: Vec<(String, String)> = Vec::new();
        for (action_id, entry) in &doc.hotkeys {
            for &btn_idx in &entry.joy_buttons {
                if let Some(btn_id) = doc.joy_button_to_button_id(btn_idx) {
                    if uinput_buttons.contains(&btn_id) {
                        let pair = (action_id.clone(), btn_id);
                        if !to_strip.contains(&pair) {
                            to_strip.push(pair);
                        }
                    }
                }
            }
        }

        for (action_id, btn_id) in to_strip {
            if doc.strip_joy_button_from_action(&action_id, &btn_id)? {
                report.conflicts_stripped.push((action_id, btn_id));
            }
        }
    }

    Ok((doc, report))
}

pub fn install_wt_to_dir(
    doc: &WarThunderBlkDocument,
    dir: &Path,
    opts: &GameExportOptions,
    report: &mut GameExportReport,
) -> Result<PathBuf, GameError> {
    fs::create_dir_all(dir).map_err(|source| GameError::Io {
        path: dir.to_path_buf(),
        source,
    })?;

    let stem = sanitize_file_stem(&doc.base_preset, "X56DeckWarThunder");
    let dest_path = dir.join(format!("{stem}.blk"));
    if opts.create_backup {
        report.backup_path = backup_file_if_exists(&dest_path)?;
    }

    atomic_write_file(&dest_path, doc.to_blk().as_bytes())?;
    report.output_path = Some(dest_path.clone());
    Ok(dest_path)
}

// ---------------------------------------------------------------------------
// Adaptador GameAdapter para War Thunder
// ---------------------------------------------------------------------------

/// Adaptador unificado [`GameAdapter`] para War Thunder (`.blk`).
pub struct WarThunderAdapter;

impl WarThunderAdapter {
    pub fn descriptor_static() -> GameDescriptor {
        GameDescriptor {
            id: GameId::WarThunder,
            slug: GameId::WarThunder.slug(),
            short_code: GameId::WarThunder.short_code(),
            name: GameId::WarThunder.display_name(),
            native_format: ".blk (texto jerárquico)",
            platform_hint: "Linux Nativo / Steam / Proton",
            capabilities: GameCapabilities {
                implemented: true,
                supports_auto_detect: true,
                supports_audit: true,
                supports_import: true,
                supports_export: true,
                supports_inject: true,
                supports_sub_target: false,
                supports_start_preset: false,
                supports_strip_interface0: true,
                file_extensions: &["blk"],
            },
        }
    }

    fn resolve_wt_doc(file_path: Option<&Path>) -> Result<WarThunderBlkDocument, GameError> {
        if let Some(path) = file_path {
            return WarThunderBlkDocument::load_from_file(path);
        }
        let installations = detect_wt_installations();
        Self::resolve_wt_doc_from_installations(&installations)
    }

    fn resolve_wt_doc_from_installations(
        installations: &[GameInstallation],
    ) -> Result<WarThunderBlkDocument, GameError> {
        for inst in installations {
            if let Some(active) = &inst.active_file {
                if let Ok(doc) = WarThunderBlkDocument::load_from_file(active) {
                    return Ok(doc);
                }
            }
            for f in &inst.files {
                if let Ok(doc) = WarThunderBlkDocument::load_from_file(&f.path) {
                    return Ok(doc);
                }
            }
        }
        WarThunderBlkDocument::builtin_template()
    }
}

impl GameAdapter for WarThunderAdapter {
    fn descriptor(&self) -> GameDescriptor {
        Self::descriptor_static()
    }

    fn detect(&self) -> Vec<GameInstallation> {
        detect_wt_installations()
    }

    fn audit(
        &self,
        profile: &FullProfile,
        file_path: Option<&Path>,
    ) -> Result<GameAuditReport, GameError> {
        let doc = Self::resolve_wt_doc(file_path)?;
        Ok(audit_profile_against_wt(profile, &doc))
    }

    fn import(
        &self,
        profile: &mut FullProfile,
        file_path: Option<&Path>,
        opts: &GameImportOptions,
    ) -> Result<GameImportReport, GameError> {
        let doc = Self::resolve_wt_doc(file_path)?;
        import_wt_into_profile(profile, &doc, opts.mode)
    }

    fn export_to_file(
        &self,
        profile: &FullProfile,
        template_path: Option<&Path>,
        output_path: &Path,
        opts: &GameExportOptions,
    ) -> Result<GameExportReport, GameError> {
        let template = Self::resolve_wt_doc(template_path)?;
        let (doc, mut report) = export_profile_to_wt(profile, &template, opts)?;
        if opts.create_backup {
            report.backup_path = backup_file_if_exists(output_path)?;
        }
        atomic_write_file(output_path, doc.to_blk().as_bytes())?;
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
            detect_wt_installations()
                .into_iter()
                .next()
                .map(|i| i.config_dir)
                .ok_or(GameError::ConfigDirNotFound(GameId::WarThunder))?
        };
        let template = Self::resolve_wt_doc(template_path)?;
        let (doc, mut report) = export_profile_to_wt(profile, &template, opts)?;
        let _written = install_wt_to_dir(&doc, &dir, opts, &mut report)?;
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::super::common::unix_timestamp_secs;
    use super::*;
    use crate::buttons::{is_valid_key_name, ProgrammingProfile};

    #[test]
    fn parses_scancode_chords_and_blk_blocks() {
        let doc = WarThunderBlkDocument::builtin_template().expect("builtin WT template parses");
        assert_eq!(doc.base_preset, "X56DeckWarThunder");
        assert_eq!(doc.version, Some(5));

        let flaps = doc.hotkeys.get("ID_FLAPS").expect("ID_FLAPS present");
        assert_eq!(flaps.chords.len(), 1);
        assert_eq!(flaps.chords[0].to_x56_keys(), vec!["F"]);

        let cockpit = doc
            .hotkeys
            .get("ID_OPEN_COCKPIT")
            .expect("ID_OPEN_COCKPIT present");
        assert_eq!(cockpit.chords.len(), 1);
        assert_eq!(cockpit.chords[0].to_x56_keys(), vec!["LCtrl", "G"]);

        let mguns = doc.hotkeys.get("ID_FIRE_MGUNS").expect("ID_FIRE_MGUNS");
        assert_eq!(mguns.joy_buttons, vec![0]);
        assert_eq!(
            wt_joy_button_to_button_id(0).as_deref(),
            Some("stick_trigger")
        );

        let inline_chord_blk = r#"
controls{
  version:i=5
  basePreset:t="InlineChord"
  hotkeys{
    ID_COMBO{
      event{ keyboardKey:i=42 keyboardKey:i=29 keyboardKey:i=34 }
    }
  }
}
"#;
        let parsed = WarThunderBlkDocument::parse(inline_chord_blk).unwrap();
        let combo = parsed.hotkeys.get("ID_COMBO").unwrap();
        assert_eq!(combo.chords[0].modifiers, vec![29, 42]);
        assert_eq!(combo.chords[0].key, 34);
        for k in combo.chords[0].to_x56_keys() {
            assert!(is_valid_key_name(&k));
        }
    }

    #[test]
    fn detects_and_strips_interface0_conflicts_and_patches_losslessly() {
        let doc = WarThunderBlkDocument::builtin_template().unwrap();
        let mut prof = FullProfile::new("WT Pilot");
        let prog = prof
            .programming
            .get_or_insert_with(ProgrammingProfile::default);

        // 1. Conflicto intencional en stick_trigger (joyButton:i=0 en ID_FIRE_MGUNS)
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

        // 2. Celda vinculada explícitamente a ID_GEAR con acorde nuevo (LCtrl + G)
        let mut gear = CommandCell {
            button_id: "thr_sw_3".into(),
            name: "Landing Gear".into(),
            keys: vec!["LCtrl".into(), "G".into()],
            steps: Vec::new(),
            ed_actions: Vec::new(),
            game_actions: BTreeMap::new(),
        };
        gear.set_actions_for_game(WT_GAME_SLUG, vec!["ID_GEAR".into()]);
        prog.set_cell(ModeSlot::M1, gear);

        let pre_audit = audit_profile_against_wt(&prof, &doc);
        assert!(pre_audit
            .interface0_conflicts
            .iter()
            .any(|c| c.button_id == "stick_trigger"));
        assert!(pre_audit
            .mismatched_actions
            .iter()
            .any(|m| m.action == "ID_GEAR"));

        let opts = GameExportOptions {
            preset_name: Some("MyWTPreset".into()),
            strip_conflicting_interface0: true,
            ..GameExportOptions::default()
        };
        let (exported, exp_report) = export_profile_to_wt(&prof, &doc, &opts).unwrap();
        assert_eq!(exported.base_preset, "MyWTPreset");
        assert!(!exp_report.conflicts_stripped.is_empty());
        assert!(exported.to_blk().contains("axes{"));
        assert!(exported.to_blk().contains("params{"));

        let reparsed = WarThunderBlkDocument::parse(exported.to_blk()).unwrap();
        assert!(reparsed
            .hotkeys
            .get("ID_FIRE_MGUNS")
            .unwrap()
            .joy_buttons
            .is_empty());
        assert_eq!(
            reparsed.hotkeys.get("ID_GEAR").unwrap().chords[0].to_x56_keys(),
            vec!["LCtrl", "G"]
        );
        // Entradas no tocadas intactas
        assert_eq!(
            reparsed.hotkeys.get("ID_FIRE_CANNONS").unwrap().joy_buttons,
            vec![1]
        );

        let post_audit = audit_profile_against_wt(&prof, &reparsed);
        assert!(post_audit.interface0_conflicts.is_empty());
        assert!(post_audit.mismatched_actions.is_empty());
    }

    #[test]
    fn link_edit_export_reaudit_and_inject_with_backup() {
        let mut prof = FullProfile::new("WT Link Test");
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
                name: "Flaps".into(),
                keys: vec!["F".into()],
                steps: Vec::new(),
                ed_actions: Vec::new(),
                game_actions: BTreeMap::new(),
            },
        );

        let adapter = WarThunderAdapter;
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
            .expect("WT link import succeeds");
        assert_eq!(import_rep.cells_linked, 2);
        assert_eq!(prof.target_game.as_deref(), Some(WT_GAME_SLUG));

        // Editar tecla en TOML -> inyectar -> re-auditar
        if let Some(cell) = prof
            .programming
            .as_mut()
            .and_then(|p| p.bindings_for_mut(ModeSlot::M1).cells.get_mut("thr_sw_3"))
        {
            cell.keys = vec!["LShift".into(), "G".into()];
        }

        let unique = format!(
            "x56linux_wt_test_{}_{}",
            std::process::id(),
            unix_timestamp_secs()
        );
        let wt_dir = std::env::temp_dir().join(unique);
        fs::create_dir_all(&wt_dir).unwrap();
        fs::write(wt_dir.join("X56WTInstall.blk"), BUILTIN_WT_TEMPLATE_BLK).unwrap();

        let opts = GameExportOptions {
            preset_name: Some("X56WTInstall".into()),
            create_backup: true,
            ..GameExportOptions::default()
        };
        let exp_rep = adapter
            .inject(&prof, None, Some(&wt_dir), &opts)
            .expect("inject succeeds");

        let out_path = exp_rep.output_path.as_ref().expect("output path set");
        assert!(out_path.ends_with("X56WTInstall.blk"));
        assert!(out_path.is_file());
        assert!(exp_rep.backup_path.as_ref().is_some_and(|p| p.is_file()));

        let reaudit = adapter.audit(&prof, Some(out_path)).unwrap();
        assert!(reaudit.is_clean());

        let inst = inspect_wt_dir(&wt_dir, "Test").unwrap();
        assert_eq!(inst.files.len(), 1);
        assert!(inst.active_file.is_some());

        let _ = fs::remove_dir_all(&wt_dir);
    }

    #[test]
    fn blk_parser_handles_utf8_and_dagor_space_separated_values() {
        let blk = r#"
controls{
  version:i=5
  basePreset:t="DagorTest"
  label:t=señal_ñ // inline comment
  pos:p2=0.5, 0.5
  color:c=255, 255, 255, 255
  tm:m=[[1, 0, 0] [0, 1, 0] [0, 0, 1] [0, 0, 0]]
  hotkeys{
    ID_FLAPS{
      keyboardKey:i=33
    }
    ID_COMBO{
      event{ keyboardKey:i=42 keyboardKey:i=29 keyboardKey:i=34 }
    }
  }
}
"#;
        let doc = WarThunderBlkDocument::parse(blk).expect("Dagor values and UTF-8 parse cleanly");
        assert_eq!(doc.base_preset, "DagorTest");
        assert_eq!(
            doc.hotkeys.get("ID_FLAPS").unwrap().chords[0].to_x56_keys(),
            vec!["F"]
        );
        assert_eq!(
            doc.hotkeys.get("ID_COMBO").unwrap().chords[0].to_x56_keys(),
            vec!["LCtrl", "LShift", "G"]
        );
    }

    #[test]
    fn merges_sibling_hotkey_blocks_direct_chords_and_strips_all_siblings() {
        let blk = r#"
controls{
  version:i=5
  basePreset:t="Siblings"
  hotkeys{
    ID_FIRE_MGUNS{
      joyButton:i=0
    }
    ID_FIRE_MGUNS{
      keyboardKey:i=57
    }
    ID_FIRE_MGUNS{
      joyButton:i=0
    }
    ID_OPEN_COCKPIT{
      keyboardKey:i=29
      keyboardKey:i=34
    }
    ID_GEAR{
      keyboardKey:i=34
    }
    ID_GEAR{
      keyboardKey:i=35
    }
  }
}
"#;
        let mut doc = WarThunderBlkDocument::parse(blk).unwrap();
        let mguns = doc.hotkeys.get("ID_FIRE_MGUNS").unwrap();
        assert_eq!(mguns.joy_buttons, vec![0]);
        assert_eq!(mguns.chords.len(), 1);
        assert_eq!(mguns.chords[0].to_x56_keys(), vec!["Space"]);

        let cockpit = doc.hotkeys.get("ID_OPEN_COCKPIT").unwrap();
        assert_eq!(cockpit.chords.len(), 1);
        assert_eq!(cockpit.chords[0].to_x56_keys(), vec!["LCtrl", "G"]);

        let stripped = doc
            .strip_joy_button_from_action("ID_FIRE_MGUNS", "stick_trigger")
            .unwrap();
        assert!(stripped);
        let mguns_after = doc.hotkeys.get("ID_FIRE_MGUNS").unwrap();
        assert!(mguns_after.joy_buttons.is_empty());
        assert_eq!(mguns_after.chords.len(), 1);
        assert_eq!(mguns_after.chords[0].to_x56_keys(), vec!["Space"]);

        // Updating keyboard binding strips stale keyboardKey across all sibling ID_GEAR blocks
        let new_gear = WtKeyChord::from_x56_keys(&["LAlt".into(), "G".into()]).unwrap();
        doc.set_action_keyboard_binding("ID_GEAR", &new_gear)
            .unwrap();
        let gear_after = doc.hotkeys.get("ID_GEAR").unwrap();
        assert_eq!(gear_after.chords, vec![new_gear]);
    }

    #[test]
    fn dik_scancodes_extended_keys_and_duplicate_modifier_chords() {
        let chord = WtKeyChord::from_x56_keys(&["RCtrl".into(), "Up".into()]).unwrap();
        assert_eq!(chord.modifiers, vec![157]);
        assert_eq!(chord.key, 200);
        assert_eq!(chord.to_x56_keys(), vec!["RCtrl", "Up"]);

        for (name, expected_dik) in [
            ("KPEnter", 156),
            ("RCtrl", 157),
            ("KPSlash", 181),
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
            ("Meta", 219),
            ("RMeta", 220),
        ] {
            let single = WtKeyChord::from_x56_keys(&[name.into()]).unwrap();
            assert_eq!(single.key, expected_dik, "{name}");
            assert_eq!(single.to_x56_keys(), vec![name]);
        }

        let dup = WtKeyChord::from_x56_keys(&["LCtrl".into(), "LCtrl".into()]).unwrap();
        assert_eq!(dup.key, 29);
        assert!(dup.modifiers.is_empty());
        assert_eq!(dup.to_x56_keys(), vec!["LCtrl"]);

        let dup_dik = WtKeyChord::from_scancodes(&[157, 157]).unwrap();
        assert_eq!(dup_dik.key, 157);
        assert!(dup_dik.modifiers.is_empty());
        assert_eq!(dup_dik.to_x56_keys(), vec!["RCtrl"]);
    }

    #[test]
    fn device_mapping_maps_stick_throttle_u16_and_preserves_other_controllers() {
        let blk = r#"
controls{
  version:i=5
  basePreset:t="MultiDevice"
  hotkeys{
    ID_VKB_FIRE{
      joyButton:i=0
    }
    ID_X56_TRIGGER{
      joyButton:i=250
    }
    ID_X56_HAT{
      joyButton:i=257
    }
    ID_X56_GEAR{
      joyButton:i=290
    }
  }
  deviceMapping{
    joystick{
      connected:b=yes
      devId:t="231D:0200"
      buttonsOffset:i=0
      buttonsCount:i=32
      name:t="VKBsim Gladiator EVO"
    }
    joystick{
      connected:b=yes
      devId:t="0738:2221"
      buttonsOffset:i=250
      buttonsCount:i=33
      name:t="Saitek Pro Flight X-56 Rhino Stick"
    }
    joystick{
      connected:b=yes
      devId:t="0738:A221"
      buttonsOffset:i=283
      buttonsCount:i=33
      name:t="Saitek Pro Flight X-56 Rhino Throttle"
    }
  }
}
"#;
        let doc = WarThunderBlkDocument::parse(blk).unwrap();
        assert_eq!(doc.joy_button_to_button_id(0), None);
        assert_eq!(
            doc.joy_button_to_button_id(250).as_deref(),
            Some("stick_trigger")
        );
        assert_eq!(
            doc.joy_button_to_button_id(257).as_deref(),
            Some("stick_h1_right")
        );
        assert_eq!(
            doc.joy_button_to_button_id(290).as_deref(),
            Some("thr_sw_3")
        );

        let mut prof = FullProfile::new("MultiDevice");
        let prog = prof
            .programming
            .get_or_insert_with(ProgrammingProfile::default);
        prog.set_cell(
            ModeSlot::M1,
            CommandCell {
                button_id: "stick_trigger".into(),
                name: "Trigger".into(),
                keys: vec!["Space".into()],
                ..CommandCell::default()
            },
        );
        prog.set_cell(
            ModeSlot::M1,
            CommandCell {
                button_id: "stick_h1_right".into(),
                name: "Hat1R".into(),
                keys: vec!["H".into()],
                ..CommandCell::default()
            },
        );
        prog.set_cell(
            ModeSlot::M1,
            CommandCell {
                button_id: "thr_sw_3".into(),
                name: "Gear".into(),
                keys: vec!["G".into()],
                ..CommandCell::default()
            },
        );

        let audit = audit_profile_against_wt(&prof, &doc);
        assert_eq!(audit.interface0_conflicts.len(), 3);
        let (exported, exp_rep) =
            export_profile_to_wt(&prof, &doc, &GameExportOptions::default()).unwrap();
        assert_eq!(exp_rep.conflicts_stripped.len(), 3);
        // VKB joyButton:i=0 untouched!
        assert_eq!(
            exported.hotkeys.get("ID_VKB_FIRE").unwrap().joy_buttons,
            vec![0]
        );
        assert!(exported
            .hotkeys
            .get("ID_X56_TRIGGER")
            .unwrap()
            .joy_buttons
            .is_empty());
        assert!(exported
            .hotkeys
            .get("ID_X56_HAT")
            .unwrap()
            .joy_buttons
            .is_empty());
        assert!(exported
            .hotkeys
            .get("ID_X56_GEAR")
            .unwrap()
            .joy_buttons
            .is_empty());
    }

    #[test]
    fn rejects_invalid_action_id_in_set_action_keyboard_binding() {
        let mut doc = WarThunderBlkDocument::builtin_template().unwrap();
        let chord = WtKeyChord::from_x56_keys(&["G".into()]).unwrap();
        for bad in [
            "",
            "   ",
            "ID FOO",
            "ID_FOO{bad=1}",
            "ID_FOO}bar",
            "ID_FOO=1",
            "ID_FOO\nID_BAR",
            "ID_FOO:t",
            "ID_FOO;bar",
        ] {
            assert!(
                doc.set_action_keyboard_binding(bad, &chord).is_err(),
                "expected rejection for '{bad}'"
            );
        }
    }

    #[test]
    fn resolve_wt_doc_skips_binary_blk_and_detect_dedups_parent_child() {
        let unique = format!(
            "x56linux_wt_edge_{}_{}",
            std::process::id(),
            unix_timestamp_secs()
        );
        let wt_root = std::env::temp_dir().join(unique);
        let prod_dir = wt_root.join("Saves/999/production");
        fs::create_dir_all(&prod_dir).unwrap();
        fs::write(prod_dir.join("machine.blk"), [0xff, 0xfe, 0x00, 0x01, 0x80]).unwrap();
        fs::write(prod_dir.join("controls.blk"), BUILTIN_WT_TEMPLATE_BLK).unwrap();

        let mut candidates = Vec::new();
        collect_wt_saves_production_dirs(&wt_root, "Test", &mut candidates);
        // Simulate parent also added explicitly
        candidates.push((wt_root.clone(), "Custom".to_string()));
        let insts = inspect_wt_candidate_dirs(candidates);
        assert_eq!(insts.len(), 1);
        assert_eq!(insts[0].config_dir, prod_dir);

        // resolve_wt_doc_from_installations skips binary machine.blk and loads controls.blk
        let mut bin_first = insts.clone();
        bin_first[0].active_file = Some(prod_dir.join("machine.blk"));
        let resolved =
            WarThunderAdapter::resolve_wt_doc_from_installations(&bin_first).expect("skips binary");
        assert_eq!(resolved.base_preset, "X56DeckWarThunder");

        // All binary -> falls back to builtin template
        let mut only_bin = insts;
        only_bin[0].files.retain(|f| f.file_name == "machine.blk");
        only_bin[0].active_file = Some(prod_dir.join("machine.blk"));
        let fallback = WarThunderAdapter::resolve_wt_doc_from_installations(&only_bin)
            .expect("falls back to builtin template");
        assert_eq!(fallback.base_preset, "X56DeckWarThunder");

        let _ = fs::remove_dir_all(&wt_root);
    }

    #[test]
    fn native_button_guards_preserve_interface0_and_other_games() {
        let doc = WarThunderBlkDocument::builtin_template().unwrap();
        let mut prof = FullProfile::new("WT Native");
        let prog = prof
            .programming
            .get_or_insert_with(ProgrammingProfile::default);
        prog.set_binding_mode("stick_trigger", BindingMode::Joystick);

        let mut trig = CommandCell {
            button_id: "stick_trigger".into(),
            name: "Trigger".into(),
            keys: vec!["Space".into()],
            ..CommandCell::default()
        };
        trig.set_actions_for_game(WT_GAME_SLUG, vec!["ID_FIRE_MGUNS".into()]);
        trig.set_actions_for_game("elite_dangerous", vec!["PrimaryFire".into()]);
        prog.set_cell(ModeSlot::M1, trig);

        let audit = audit_profile_against_wt(&prof, &doc);
        assert!(audit.interface0_conflicts.is_empty());
        assert!(audit.missing_keys.is_empty());
        assert!(audit.is_clean());
        assert!(audit
            .native_hold_buttons
            .iter()
            .any(|h| h.button_id == "stick_trigger"));

        // Export never strips joyButton:i=0 on native stick_trigger
        let (exported, exp_rep) =
            export_profile_to_wt(&prof, &doc, &GameExportOptions::default()).unwrap();
        assert!(exp_rep.conflicts_stripped.is_empty());
        assert_eq!(
            exported.hotkeys.get("ID_FIRE_MGUNS").unwrap().joy_buttons,
            vec![0]
        );

        // ImportToMode { overwrite: false } skips configured native cell even without keys
        let mut nat_only_prof = FullProfile::new("WT Native Empty Keys");
        let np = nat_only_prof
            .programming
            .get_or_insert_with(ProgrammingProfile::default);
        np.set_binding_mode("stick_trigger", BindingMode::Joystick);
        let mut cell_no_keys = CommandCell {
            button_id: "stick_trigger".into(),
            name: "Native Fire".into(),
            ..CommandCell::default()
        };
        cell_no_keys.set_actions_for_game("elite_dangerous", vec!["PrimaryFire".into()]);
        np.set_cell(ModeSlot::M1, cell_no_keys);

        let doc_kb_on_joy = WarThunderBlkDocument::parse(
            r#"controls{
  version:i=5
  basePreset:t="Test"
  hotkeys{
    ID_FIRE_MGUNS{
      joyButton:i=0
      keyboardKey:i=57
    }
  }
}"#,
        )
        .unwrap();

        let skip_rep = import_wt_into_profile(
            &mut nat_only_prof,
            &doc_kb_on_joy,
            ImportMode::ImportToMode {
                target_mode: ModeSlot::M1,
                overwrite: false,
            },
        )
        .unwrap();
        assert_eq!(skip_rep.cells_skipped, 1);

        let ow_rep = import_wt_into_profile(
            &mut nat_only_prof,
            &doc_kb_on_joy,
            ImportMode::ImportToMode {
                target_mode: ModeSlot::M1,
                overwrite: true,
            },
        )
        .unwrap();
        assert_eq!(ow_rep.cells_imported, 1);
        let prog_after = nat_only_prof.programming.as_ref().unwrap();
        assert!(!prog_after.is_native_button("stick_trigger"));
        let updated = prog_after.get_cell(ModeSlot::M1, "stick_trigger").unwrap();
        assert_eq!(
            updated.actions_for_game("elite_dangerous"),
            vec!["PrimaryFire"]
        );
        assert_eq!(
            updated.actions_for_game(WT_GAME_SLUG),
            vec!["ID_FIRE_MGUNS"]
        );
        assert_eq!(updated.keys, vec!["Space"]);
    }
}
