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

use crate::buttons::{catalog_for_device, CommandCell, ModeSlot};
use crate::profile::FullProfile;

use super::common::{
    backup_file_if_exists, dedup_canonical_dirs, sanitize_file_stem, scancode_to_x56_key,
    steam_compatdata_pfx_dirs, x56_key_to_scancode,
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
    if let Ok(entries) = fs::read_dir(&saves) {
        for entry in entries.flatten() {
            let prod = entry.path().join("production");
            if prod.is_dir() {
                out.push((prod, tag.to_string()));
            }
        }
    }
    out.push((wt_root.to_path_buf(), tag.to_string()));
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

    let mut installations = Vec::new();
    for (dir, runtime_tag) in dedup_canonical_dirs(candidate_dirs) {
        if let Ok(inst) = inspect_wt_dir(&dir, &runtime_tag) {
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
    matches!(code, 29 | 97 | 56 | 100 | 42 | 54)
}

fn wt_modifier_rank(code: u16) -> (u8, u16) {
    let rank = match code {
        29 => 0,  // LCtrl
        97 => 1,  // RCtrl
        56 => 2,  // LAlt
        100 => 3, // RAlt
        42 => 4,  // LShift
        54 => 5,  // RShift
        _ => 6,
    };
    (rank, code)
}

/// Acorde de teclado normalizado en scancodes Linux/DIK de War Thunder.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WtKeyChord {
    pub key: u16,
    pub modifiers: Vec<u16>,
}

impl WtKeyChord {
    pub fn normalized(key: u16, mut modifiers: Vec<u16>) -> Self {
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
            let code = x56_key_to_scancode(k).ok_or_else(|| {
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
            let x56 = scancode_to_x56_key(c)?;
            let canon = x56_key_to_scancode(x56)?;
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
            if let Some(name) = scancode_to_x56_key(m) {
                out.push(name.to_string());
            }
        }
        if let Some(name) = scancode_to_x56_key(self.key) {
            out.push(name.to_string());
        }
        out
    }

    pub fn display_string(&self) -> String {
        self.to_x56_keys().join(" + ")
    }
}

/// Resuelve `joyButton:i=<N>` (0-indexado, fallback `DeviceKind::Stick`) a `button_id` de `x56-core`.
pub fn wt_joy_button_to_button_id(button_index: u8) -> Option<String> {
    catalog_for_device(DeviceKind::Stick)
        .into_iter()
        .find(|d| d.index == button_index)
        .map(|d| d.id)
}

// ---------------------------------------------------------------------------
// Parser jerárquico .blk sin pérdidas y parcheador quirúrgico
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WtHotkeyEntry {
    pub action_id: String,
    pub chords: Vec<WtKeyChord>,
    pub joy_buttons: Vec<u8>,
}

/// Documento `.blk` de War Thunder con mutaciones quirúrgicas sin pérdidas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WarThunderBlkDocument {
    pub raw_blk: String,
    pub base_preset: String,
    pub version: Option<u32>,
    pub hotkeys: BTreeMap<String, WtHotkeyEntry>,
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

    fn parse_unquoted_value(&mut self) -> (String, usize, usize) {
        let val_start = self.pos;
        while let Some(b) = self.peek() {
            if b.is_ascii_whitespace()
                || b == b';'
                || b == b'}'
                || b == b'{'
                || self.starts_with("//")
                || self.starts_with("/*")
            {
                break;
            }
            self.pos += 1;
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
            while let Some(b) = self.peek() {
                if b.is_ascii_whitespace()
                    || b == b'{'
                    || b == b'}'
                    || b == b':'
                    || b == b'='
                    || b == b';'
                {
                    break;
                }
                self.pos += 1;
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

            if self.peek() == Some(b':') {
                self.pos += 1;
                while let Some(b) = self.peek() {
                    if b.is_ascii_whitespace() || b == b'=' || b == b'}' {
                        break;
                    }
                    self.pos += 1;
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
                _ => self.parse_unquoted_value(),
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

type ParsedWtBlk = (
    Vec<BlkItem>,
    String,
    Option<u32>,
    BTreeMap<String, WtHotkeyEntry>,
);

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

    let mut hotkeys = BTreeMap::new();
    if let Some(hk_block) = find_block(scope_items, "hotkeys") {
        for item in &hk_block.items {
            let BlkItem::Block(act_blk) = item else {
                continue;
            };
            let mut chords = Vec::new();
            let mut joy_buttons = Vec::new();

            for sub in &act_blk.items {
                match sub {
                    BlkItem::Prop(p) => {
                        if p.name == "keyboardKey" {
                            if let Ok(code) = p.value.parse::<u16>() {
                                if let Some(chord) = WtKeyChord::from_scancodes(&[code]) {
                                    if !chords.contains(&chord) {
                                        chords.push(chord);
                                    }
                                }
                            }
                        } else if p.name == "joyButton" {
                            if let Ok(btn) = p.value.parse::<u8>() {
                                if !joy_buttons.contains(&btn) {
                                    joy_buttons.push(btn);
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
                                    if let Ok(btn) = p.value.parse::<u8>() {
                                        if !joy_buttons.contains(&btn) {
                                            joy_buttons.push(btn);
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(chord) = WtKeyChord::from_scancodes(&ev_kb_codes) {
                            if !chords.contains(&chord) {
                                chords.push(chord);
                            }
                        }
                    }
                    _ => {}
                }
            }

            hotkeys.insert(
                act_blk.name.clone(),
                WtHotkeyEntry {
                    action_id: act_blk.name.clone(),
                    chords,
                    joy_buttons,
                },
            );
        }
    }

    Ok((root_items, base_preset, version, hotkeys))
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
        let (_, base_preset, version, hotkeys) = parse_wt_blk(blk)?;
        Ok(Self {
            raw_blk: blk.to_string(),
            base_preset,
            version,
            hotkeys,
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

    fn resync(&mut self) -> Result<(), GameError> {
        let (_, base_preset, version, hotkeys) = parse_wt_blk(&self.raw_blk)?;
        self.base_preset = base_preset;
        self.version = version;
        self.hotkeys = hotkeys;
        Ok(())
    }

    /// Actualiza `basePreset:t="..."` dentro de `controls{ ... }`.
    pub fn set_base_preset(&mut self, name: &str) -> Result<(), GameError> {
        let clean = name.trim();
        let escaped = blk_escape_string(clean);
        let (root_items, _, _, _) = parse_wt_blk(&self.raw_blk)?;
        let controls_opt = find_block(&root_items, "controls");
        let scope_items: &[BlkItem] = controls_opt
            .map(|c| c.items.as_slice())
            .unwrap_or(&root_items);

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
        if clean_id.is_empty() {
            return Err(GameError::InvalidInput(
                "empty War Thunder action id".into(),
            ));
        }

        let (root_items, _, _, _) = parse_wt_blk(&self.raw_blk)?;
        let controls_opt = find_block(&root_items, "controls");
        let scope_items: &[BlkItem] = controls_opt
            .map(|c| c.items.as_slice())
            .unwrap_or(&root_items);

        if let Some(hk_block) = find_block(scope_items, "hotkeys") {
            if let Some(act_block) = find_block(&hk_block.items, clean_id) {
                let mut spans_to_remove: Vec<(usize, usize)> = Vec::new();
                for sub in &act_block.items {
                    match sub {
                        BlkItem::Prop(p) if p.name == "keyboardKey" => {
                            spans_to_remove.push((p.full_start, p.full_end));
                        }
                        BlkItem::Block(ev_blk) if ev_blk.name == "event" => {
                            let has_kb = ev_blk.items.iter().any(
                                |it| matches!(it, BlkItem::Prop(p) if p.name == "keyboardKey"),
                            );
                            let has_joy = ev_blk
                                .items
                                .iter()
                                .any(|it| matches!(it, BlkItem::Prop(p) if p.name == "joyButton"));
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

                spans_to_remove.sort_by_key(|a| std::cmp::Reverse(a.0));
                for (s, e) in spans_to_remove {
                    remove_span_cleanly(&mut self.raw_blk, s, e);
                }

                // Re-localizar el bloque `ID_*` tras remover spans anteriores
                let (root_after, _, _, _) = parse_wt_blk(&self.raw_blk)?;
                let scope_after = find_block(&root_after, "controls")
                    .map(|c| c.items.as_slice())
                    .unwrap_or(&root_after);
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

    /// Elimina enlaces `joyButton:i=<N>` que correspondan a `target_button_id` dentro de `action_id`.
    pub fn strip_joy_button_from_action(
        &mut self,
        action_id: &str,
        target_button_id: &str,
    ) -> Result<bool, GameError> {
        let (root_items, _, _, _) = parse_wt_blk(&self.raw_blk)?;
        let scope_items = find_block(&root_items, "controls")
            .map(|c| c.items.as_slice())
            .unwrap_or(&root_items);
        let Some(hk_block) = find_block(scope_items, "hotkeys") else {
            return Ok(false);
        };
        let Some(act_block) = find_block(&hk_block.items, action_id) else {
            return Ok(false);
        };

        let mut spans_to_remove: Vec<(usize, usize)> = Vec::new();
        for sub in &act_block.items {
            match sub {
                BlkItem::Prop(p) if p.name == "joyButton" => {
                    if let Ok(btn) = p.value.parse::<u8>() {
                        if wt_joy_button_to_button_id(btn).as_deref() == Some(target_button_id) {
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
                                if let Ok(btn) = p.value.parse::<u8>() {
                                    if wt_joy_button_to_button_id(btn).as_deref()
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
            if let Some(btn_id) = wt_joy_button_to_button_id(btn_idx) {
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
                let bindings = prog.bindings_for_mut(slot);
                for cell in bindings.cells.values_mut() {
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
                    if let Some(btn_id) = wt_joy_button_to_button_id(btn_idx) {
                        let list = joy_to_actions.entry(btn_id).or_default();
                        if !list.contains(action_id) {
                            list.push(action_id.clone());
                        }
                    }
                }
            }

            let target_bindings = prog.bindings_for_mut(target_mode);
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
                new_cell.set_actions_for_game(WT_GAME_SLUG, actions);
                target_bindings.cells.insert(button_id, new_cell);
                report.cells_imported += 1;
            }
        }
    }

    if profile.target_game.is_none() {
        profile.target_game = Some(WT_GAME_SLUG.to_string());
    }

    let assigned_chords: BTreeSet<WtKeyChord> = ModeSlot::ALL
        .into_iter()
        .flat_map(|m| prog.bindings_for(m).cells.values())
        .filter(|c| c.is_assigned() && !c.is_sequence())
        .filter_map(|c| WtKeyChord::from_x56_keys(&c.keys).ok())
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
        for mode in ModeSlot::ALL {
            for (button_id, cell) in &prog.bindings_for(mode).cells {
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
                if let Some(btn_id) = wt_joy_button_to_button_id(btn_idx) {
                    if uinput_buttons.contains(&btn_id) {
                        to_strip.push((action_id.clone(), btn_id));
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

    fs::write(&dest_path, doc.to_blk()).map_err(|source| GameError::Io {
        path: dest_path.clone(),
        source,
    })?;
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
        for inst in detect_wt_installations() {
            if let Some(active) = inst.active_file {
                return WarThunderBlkDocument::load_from_file(active);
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
        fs::write(output_path, doc.to_blk()).map_err(|source| GameError::Io {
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
}
