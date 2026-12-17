//! Arquitectura multi-simulador para exportar, importar y auditar asignaciones de `x56linux`.
//!
//! Cada simulador implementa [`GameAdapter`], exponiendo sus capacidades reales
//! ([`GameCapabilities`]) y permitiendo que CLI y GUI trabajen con un flujo unificado
//! tanto para simuladores ya soportados como para los pendientes de implementación.

pub mod common;
pub mod dcs;
pub mod elite;
pub mod elite_hud;
pub mod flightgear;
pub mod il2;
pub mod msfs;
pub mod star_citizen;
pub mod war_thunder;
pub mod xml;
pub mod xplane;

use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::buttons::ModeSlot;
use crate::profile::FullProfile;

use dcs::DcsAdapter;
use elite::{EliteDangerousAdapter, EliteError, ImportMode};
use flightgear::FlightGearAdapter;
use il2::Il2Adapter;
use msfs::MsfsAdapter;
use star_citizen::StarCitizenAdapter;
use war_thunder::WarThunderAdapter;
use xplane::XPlaneAdapter;

/// Simuladores soportados y en hoja de ruta.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
pub enum GameId {
    #[default]
    EliteDangerous,
    StarCitizen,
    Msfs,
    FlightGear,
    DcsWorld,
    WarThunder,
    Il2Sturmovik,
    XPlane,
}

impl GameId {
    /// Lista ordenada de los 8 simuladores del catálogo.
    pub const ALL: [GameId; 8] = [
        GameId::EliteDangerous,
        GameId::StarCitizen,
        GameId::Msfs,
        GameId::FlightGear,
        GameId::DcsWorld,
        GameId::WarThunder,
        GameId::Il2Sturmovik,
        GameId::XPlane,
    ];

    /// Identificador estable usado en TOML (`target_game`, `game_actions`) y CLI.
    pub const fn slug(&self) -> &'static str {
        match self {
            Self::EliteDangerous => "elite_dangerous",
            Self::StarCitizen => "star_citizen",
            Self::Msfs => "msfs",
            Self::FlightGear => "flightgear",
            Self::DcsWorld => "dcs",
            Self::WarThunder => "war_thunder",
            Self::Il2Sturmovik => "il2",
            Self::XPlane => "xplane",
        }
    }

    /// Código abreviado de 2–4 letras para badges en GUI (ej. `"ED"`, `"SC"`, `"DCS"`).
    pub const fn short_code(&self) -> &'static str {
        match self {
            Self::EliteDangerous => "ED",
            Self::StarCitizen => "SC",
            Self::Msfs => "MSFS",
            Self::FlightGear => "FG",
            Self::DcsWorld => "DCS",
            Self::WarThunder => "WT",
            Self::Il2Sturmovik => "IL-2",
            Self::XPlane => "XP",
        }
    }

    /// Nombre legible del simulador.
    pub const fn display_name(&self) -> &'static str {
        match self {
            Self::EliteDangerous => "Elite Dangerous",
            Self::StarCitizen => "Star Citizen",
            Self::Msfs => "MSFS 2020/2024",
            Self::FlightGear => "FlightGear",
            Self::DcsWorld => "DCS World",
            Self::WarThunder => "War Thunder",
            Self::Il2Sturmovik => "IL-2 Sturmovik",
            Self::XPlane => "X-Plane 11/12",
        }
    }

    /// Resuelve un [`GameId`] desde un slug o alias común (insensible a mayúsculas/guiones).
    pub fn from_slug(input: &str) -> Option<Self> {
        let norm = input.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        match norm.as_str() {
            "elite_dangerous" | "elite" | "ed" | "elitedangerous" => Some(Self::EliteDangerous),
            "star_citizen" | "starcitizen" | "sc" => Some(Self::StarCitizen),
            "msfs" | "msfs_2020" | "msfs_2024" | "msfs2020" | "msfs2024" => Some(Self::Msfs),
            "flightgear" | "flight_gear" | "fg" => Some(Self::FlightGear),
            "dcs" | "dcs_world" | "dcsworld" => Some(Self::DcsWorld),
            "war_thunder" | "warthunder" | "wt" => Some(Self::WarThunder),
            "il2" | "il_2" | "il2_sturmovik" | "il_2_sturmovik" => Some(Self::Il2Sturmovik),
            "xplane" | "x_plane" | "x_plane_11" | "x_plane_12" | "xp" => Some(Self::XPlane),
            _ => None,
        }
    }
}

impl fmt::Display for GameId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.display_name())
    }
}

/// Capacidades declaradas por el adaptador de un simulador.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameCapabilities {
    pub implemented: bool,
    pub supports_auto_detect: bool,
    pub supports_audit: bool,
    pub supports_import: bool,
    pub supports_export: bool,
    pub supports_inject: bool,
    pub supports_sub_target: bool,
    pub supports_start_preset: bool,
    pub supports_strip_interface0: bool,
    #[serde(skip)]
    pub file_extensions: &'static [&'static str],
}

/// Metadatos descriptivos de un simulador en el catálogo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameDescriptor {
    pub id: GameId,
    pub slug: &'static str,
    pub short_code: &'static str,
    pub name: &'static str,
    pub native_format: &'static str,
    pub platform_hint: &'static str,
    pub capabilities: GameCapabilities,
}

/// Error unificado para operaciones sobre simuladores.
#[derive(Debug)]
pub enum GameError {
    Elite(EliteError),
    NotImplemented(GameId),
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    ConfigDirNotFound(GameId),
    InvalidInput(String),
}

impl fmt::Display for GameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Elite(err) => write!(f, "{err}"),
            Self::NotImplemented(game) => write!(
                f,
                "simulator '{}' adapter is not implemented yet (coming soon)",
                game.display_name()
            ),
            Self::Io { path, source } => {
                write!(f, "I/O error on '{}': {source}", path.display())
            }
            Self::ConfigDirNotFound(game) => write!(
                f,
                "bindings/config folder not found for {}",
                game.display_name()
            ),
            Self::InvalidInput(msg) => write!(f, "invalid input: {msg}"),
        }
    }
}

impl std::error::Error for GameError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Elite(err) => Some(err),
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<EliteError> for GameError {
    fn from(err: EliteError) -> Self {
        Self::Elite(err)
    }
}

/// Archivo de configuración de controles detectado para un simulador.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameBindingFile {
    pub path: PathBuf,
    pub file_name: String,
    pub label: String,
    pub version_label: Option<String>,
    pub is_active: bool,
}

/// Instalación detectada en el sistema para un simulador.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameInstallation {
    pub game: GameId,
    pub config_dir: PathBuf,
    pub runtime_tag: String,
    pub active_file: Option<PathBuf>,
    pub files: Vec<GameBindingFile>,
    pub sub_targets: Vec<String>,
    pub warnings: Vec<String>,
}

/// Conflicto de doble disparo entre Interfaz 0 y `uinput`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Interface0Conflict {
    pub button_id: String,
    pub modes: Vec<ModeSlot>,
    pub actions: Vec<String>,
}

/// Tecla o paso de macro presente en el perfil TOML sin correspondencia en el archivo del juego.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingKeyIssue {
    pub mode: ModeSlot,
    pub button_id: String,
    pub cell_name: String,
    pub keys_display: String,
    pub from_macro_step: bool,
}

/// Divergencia entre la tecla definida en `CommandCell` y el archivo nativo del juego.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionMismatch {
    pub mode: ModeSlot,
    pub button_id: String,
    pub action: String,
    pub toml_keys: String,
    pub game_keys: String,
}

/// Botón físico dejado libre en `uinput` para operar nativamente por Interfaz 0.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeHoldInfo {
    pub button_id: String,
    pub actions: Vec<String>,
}

/// Vínculo detectado o explícito entre una celda TOML y acciones nativas del simulador.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CellActionLink {
    pub mode: ModeSlot,
    pub button_id: String,
    pub cell_name: String,
    pub keys_display: String,
    pub actions: Vec<String>,
    pub explicit: bool,
}

/// Reporte unificado de auditoría entre un [`FullProfile`] y un simulador.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GameAuditReport {
    pub game: GameId,
    pub preset_name: String,
    pub keyboard_layout: Option<String>,
    pub total_cells_checked: usize,
    pub matched_cells: usize,
    pub explicit_actions_count: usize,
    pub interface0_conflicts: Vec<Interface0Conflict>,
    pub missing_keys: Vec<MissingKeyIssue>,
    pub mismatched_actions: Vec<ActionMismatch>,
    pub native_hold_buttons: Vec<NativeHoldInfo>,
    pub linked_cells: Vec<CellActionLink>,
    #[serde(default)]
    pub native_binding_errors: Vec<String>,
}

impl GameAuditReport {
    /// Devuelve `true` si no se encontraron conflictos de Interfaz 0, teclas faltantes ni desajustes.
    pub fn is_clean(&self) -> bool {
        self.interface0_conflicts.is_empty()
            && self.missing_keys.is_empty()
            && self.mismatched_actions.is_empty()
            && self.native_binding_errors.is_empty()
    }
}

/// Opciones comunes de importación/vinculación desde un simulador hacia TOML.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameImportOptions {
    pub mode: ImportMode,
    pub sub_target: Option<String>,
}

/// Resumen unificado de importación/vinculación hacia TOML.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GameImportReport {
    pub game: GameId,
    pub cells_linked: usize,
    pub cells_keys_synced: usize,
    pub cells_imported: usize,
    pub cells_skipped: usize,
    pub native_holds_preserved: Vec<String>,
    pub unassigned_keyboard_actions: Vec<(String, Vec<String>)>,
}

/// Opciones comunes de exportación/inyección desde TOML hacia un simulador.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameExportOptions {
    pub preset_name: Option<String>,
    pub keyboard_layout: Option<String>,
    pub sub_target: Option<String>,
    pub strip_conflicting_interface0: bool,
    pub activate_preset: bool,
    pub create_backup: bool,
}

impl Default for GameExportOptions {
    fn default() -> Self {
        Self {
            preset_name: None,
            keyboard_layout: None,
            sub_target: None,
            strip_conflicting_interface0: true,
            activate_preset: false,
            create_backup: true,
        }
    }
}

/// Resumen unificado de exportación o inyección hacia un simulador.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GameExportReport {
    pub game: GameId,
    pub preset_name: String,
    pub output_path: Option<PathBuf>,
    pub backup_path: Option<PathBuf>,
    pub preset_activated: bool,
    pub preset_backup: Option<PathBuf>,
    pub actions_updated: Vec<String>,
    pub conflicts_stripped: Vec<(String, String)>,
    pub unlinked_cells: Vec<(ModeSlot, String)>,
    #[serde(default)]
    pub native_buttons: Vec<String>,
    #[serde(default)]
    pub native_actions_updated: Vec<String>,
}

/// Entrada del catálogo de acciones nativas expuestas por un simulador.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionItem {
    pub id: String,
    pub label: String,
    pub category: Option<String>,
}

/// Catálogo determinista de acciones nativas soportadas por un simulador.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionCatalog {
    pub game: GameId,
    pub actions: Vec<ActionItem>,
}

/// Contrato común que implementa cada adaptador de simulador.
pub trait GameAdapter: Send + Sync {
    fn descriptor(&self) -> GameDescriptor;
    fn detect(&self) -> Vec<GameInstallation>;
    fn audit(
        &self,
        profile: &FullProfile,
        file_path: Option<&Path>,
    ) -> Result<GameAuditReport, GameError>;
    fn import(
        &self,
        profile: &mut FullProfile,
        file_path: Option<&Path>,
        opts: &GameImportOptions,
    ) -> Result<GameImportReport, GameError>;
    fn export_to_file(
        &self,
        profile: &FullProfile,
        template_path: Option<&Path>,
        output_path: &Path,
        opts: &GameExportOptions,
    ) -> Result<GameExportReport, GameError>;
    fn inject(
        &self,
        profile: &FullProfile,
        template_path: Option<&Path>,
        target_dir: Option<&Path>,
        opts: &GameExportOptions,
    ) -> Result<GameExportReport, GameError>;

    /// Nombre de archivo sugerido al exportar un preset: nombre saneado con
    /// [`common::sanitize_file_stem`] + extensión principal del simulador
    /// (`descriptor().capabilities.file_extensions[0]`).
    fn default_export_file_name(&self, preset_name: &str) -> String {
        let desc = self.descriptor();
        let fallback = format!("X56Deck_{}", desc.slug);
        let stem = common::sanitize_file_stem(preset_name, &fallback);
        match desc.capabilities.file_extensions.first() {
            Some(ext) => {
                let ext = ext.trim_start_matches('.');
                if ext.is_empty() {
                    stem
                } else {
                    format!("{stem}.{ext}")
                }
            }
            None => stem,
        }
    }

    /// Auditoría con sub-objetivo opcional (aeronave DCS, perfil X-Plane, etc.).
    ///
    /// La implementación por defecto ignora `sub_target` y delega en [`GameAdapter::audit`].
    fn audit_with_sub_target(
        &self,
        profile: &FullProfile,
        file_path: Option<&Path>,
        sub_target: Option<&str>,
    ) -> Result<GameAuditReport, GameError> {
        let _ = sub_target;
        self.audit(profile, file_path)
    }

    /// Devuelve el catálogo integrado de acciones nativas del simulador (sin I/O de disco).
    fn action_catalog(&self) -> Result<ActionCatalog, GameError> {
        Err(GameError::NotImplemented(self.descriptor().id))
    }
}

/// Adaptador placeholder para pruebas unitarias de capacidades no implementadas.
#[cfg(test)]
pub struct ComingSoonAdapter {
    pub game: GameId,
}

#[cfg(test)]
impl ComingSoonAdapter {
    fn descriptor_for(game: GameId) -> GameDescriptor {
        GameDescriptor {
            id: game,
            slug: game.slug(),
            short_code: game.short_code(),
            name: game.display_name(),
            native_format: "placeholder",
            platform_hint: "Test",
            capabilities: GameCapabilities {
                implemented: false,
                supports_auto_detect: false,
                supports_audit: false,
                supports_import: false,
                supports_export: false,
                supports_inject: false,
                supports_sub_target: true,
                supports_start_preset: false,
                supports_strip_interface0: false,
                file_extensions: &[],
            },
        }
    }
}

#[cfg(test)]
impl GameAdapter for ComingSoonAdapter {
    fn descriptor(&self) -> GameDescriptor {
        Self::descriptor_for(self.game)
    }

    fn detect(&self) -> Vec<GameInstallation> {
        Vec::new()
    }

    fn audit(
        &self,
        _profile: &FullProfile,
        _file_path: Option<&Path>,
    ) -> Result<GameAuditReport, GameError> {
        Err(GameError::NotImplemented(self.game))
    }

    fn import(
        &self,
        _profile: &mut FullProfile,
        _file_path: Option<&Path>,
        _opts: &GameImportOptions,
    ) -> Result<GameImportReport, GameError> {
        Err(GameError::NotImplemented(self.game))
    }

    fn export_to_file(
        &self,
        _profile: &FullProfile,
        _template_path: Option<&Path>,
        _output_path: &Path,
        _opts: &GameExportOptions,
    ) -> Result<GameExportReport, GameError> {
        Err(GameError::NotImplemented(self.game))
    }

    fn inject(
        &self,
        _profile: &FullProfile,
        _template_path: Option<&Path>,
        _target_dir: Option<&Path>,
        _opts: &GameExportOptions,
    ) -> Result<GameExportReport, GameError> {
        Err(GameError::NotImplemented(self.game))
    }
}

/// Devuelve el catálogo completo de los 8 simuladores soportados.
pub fn all_game_descriptors() -> Vec<GameDescriptor> {
    GameId::ALL
        .into_iter()
        .map(|g| adapter_for(g).descriptor())
        .collect()
}

/// Instancia el adaptador correspondiente al simulador solicitado.
pub fn adapter_for(game: GameId) -> Box<dyn GameAdapter> {
    match game {
        GameId::EliteDangerous => Box::new(EliteDangerousAdapter),
        GameId::StarCitizen => Box::new(StarCitizenAdapter),
        GameId::Msfs => Box::new(MsfsAdapter),
        GameId::FlightGear => Box::new(FlightGearAdapter),
        GameId::DcsWorld => Box::new(DcsAdapter),
        GameId::WarThunder => Box::new(WarThunderAdapter),
        GameId::Il2Sturmovik => Box::new(Il2Adapter),
        GameId::XPlane => Box::new(XPlaneAdapter),
    }
}

/// Devuelve el catálogo integrado de acciones nativas para el simulador indicado.
pub fn action_catalog_for(game: GameId) -> Result<ActionCatalog, GameError> {
    adapter_for(game).action_catalog()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buttons::ProgrammingProfile;

    #[test]
    fn all_eight_descriptors_have_unique_slugs_and_short_codes() {
        let descs = all_game_descriptors();
        assert_eq!(descs.len(), 8);
        let slugs: std::collections::BTreeSet<&str> = descs.iter().map(|d| d.slug).collect();
        let codes: std::collections::BTreeSet<&str> = descs.iter().map(|d| d.short_code).collect();
        assert_eq!(slugs.len(), 8);
        assert_eq!(codes.len(), 8);
        assert!(descs.iter().all(|d| d.capabilities.implemented));
    }

    /// Plantilla de ejemplo (`examples/`) que se usa como archivo nativo en los tests, para
    /// no depender de instalaciones de simuladores presentes en el host.
    fn example_fixture_for(game: GameId) -> PathBuf {
        let file = match game {
            GameId::EliteDangerous => "X56DeckComplete.4.2.binds",
            GameId::StarCitizen => "X56DeckStarCitizen.xml",
            GameId::Msfs => "X56DeckMsfs.xml",
            GameId::FlightGear => "X56DeckFlightGear.xml",
            GameId::DcsWorld => "X56DeckDcs.diff.lua",
            GameId::WarThunder => "X56DeckWarThunder.blk",
            GameId::Il2Sturmovik => "X56DeckIl2.actions",
            GameId::XPlane => "X56DeckXPlane.prf",
        };
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("examples")
            .join(file)
    }

    #[test]
    fn all_eight_adapters_audit_cleanly_on_empty_profile() {
        let prof = FullProfile::new("Empty Smoke");
        for game in GameId::ALL {
            let adapter = adapter_for(game);
            let fixture = example_fixture_for(game);
            assert!(fixture.is_file(), "missing fixture {}", fixture.display());
            let report = adapter
                .audit(&prof, Some(&fixture))
                .unwrap_or_else(|e| panic!("audit failed for {game:?}: {e}"));
            assert_eq!(report.game, game);
            assert_eq!(report.total_cells_checked, 0);
            assert!(report.is_clean());

            // La implementación por defecto con sub-objetivo delega en `audit`.
            let with_sub = adapter
                .audit_with_sub_target(&prof, Some(&fixture), None)
                .unwrap_or_else(|e| panic!("audit_with_sub_target failed for {game:?}: {e}"));
            assert_eq!(with_sub.game, game);
            assert!(with_sub.is_clean());
        }
    }

    #[test]
    fn default_export_file_name_uses_sanitized_stem_and_primary_extension() {
        for game in GameId::ALL {
            let adapter = adapter_for(game);
            let desc = adapter.descriptor();
            let name = adapter.default_export_file_name("My Preset ñ/1");
            assert!(name.starts_with("My_Preset___1"), "{game:?}: {name}");
            if let Some(ext) = desc.capabilities.file_extensions.first() {
                assert!(
                    name.ends_with(&format!(".{}", ext.trim_start_matches('.'))),
                    "{game:?}: {name}"
                );
            }
            let fallback = adapter.default_export_file_name("   ");
            assert!(fallback.starts_with("X56Deck_"), "{game:?}: {fallback}");
        }

        let coming = ComingSoonAdapter {
            game: GameId::DcsWorld,
        };
        assert_eq!(coming.default_export_file_name("Preset"), "Preset");
    }

    #[test]
    fn from_slug_resolves_canonical_and_alias_names() {
        assert_eq!(GameId::from_slug("ed"), Some(GameId::EliteDangerous));
        assert_eq!(
            GameId::from_slug("elite_dangerous"),
            Some(GameId::EliteDangerous)
        );
        assert_eq!(GameId::from_slug("SC"), Some(GameId::StarCitizen));
        assert_eq!(GameId::from_slug("msfs2024"), Some(GameId::Msfs));
        assert_eq!(GameId::from_slug("fg"), Some(GameId::FlightGear));
        assert_eq!(GameId::from_slug("dcs-world"), Some(GameId::DcsWorld));
        assert_eq!(GameId::from_slug("wt"), Some(GameId::WarThunder));
        assert_eq!(GameId::from_slug("il-2"), Some(GameId::Il2Sturmovik));
        assert_eq!(GameId::from_slug("xplane"), Some(GameId::XPlane));
        assert_eq!(GameId::from_slug("unknown_sim"), None);
    }

    #[test]
    fn legacy_ed_actions_toml_interoperates_with_game_actions() {
        let legacy_toml = r#"
version = 1
name = "Legacy ED Profile"

[programming.m1.cells.thr_sw_3]
button_id = "thr_sw_3"
name = "Landing Gear"
keys = ["L"]
ed_actions = ["LandingGearToggle"]
"#;
        let mut prof = FullProfile::from_toml(legacy_toml).expect("legacy profile parses");
        assert_eq!(prof.target_game, None);

        let cell = prof
            .programming
            .as_ref()
            .unwrap()
            .get_cell(ModeSlot::M1, "thr_sw_3")
            .unwrap();
        assert_eq!(
            cell.actions_for_game("elite_dangerous"),
            vec!["LandingGearToggle"]
        );

        let binds_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("examples")
            .join("X56DeckComplete.4.2.binds");
        let adapter = adapter_for(GameId::EliteDangerous);
        let audit = adapter
            .audit(&prof, Some(&binds_path))
            .expect("adapter audit works with legacy ed_actions");
        assert!(audit.is_clean());
        assert_eq!(audit.explicit_actions_count, 1);

        // Updating via set_actions_for_game migrates cleanly without duplicating legacy ed_actions
        let mut cell_mut = cell.clone();
        cell_mut.set_actions_for_game(
            "elite_dangerous",
            vec!["LandingGearToggle".into(), "ToggleCargoScoop".into()],
        );
        assert!(cell_mut.ed_actions.is_empty());
        assert_eq!(
            cell_mut.actions_for_game("elite_dangerous"),
            vec!["LandingGearToggle", "ToggleCargoScoop"]
        );

        prof.target_game = Some(GameId::EliteDangerous.slug().to_string());
        prof.programming
            .get_or_insert_with(ProgrammingProfile::default)
            .set_cell(ModeSlot::M1, cell_mut);
        let encoded = prof.to_toml().unwrap();
        assert!(encoded.contains("target_game = \"elite_dangerous\""));
        assert!(encoded.contains("game_actions"));
        let decoded = FullProfile::from_toml(&encoded).unwrap();
        assert_eq!(decoded, prof);
    }

    #[test]
    fn coming_soon_adapter_returns_empty_detect_and_not_implemented_errors() {
        let dcs = ComingSoonAdapter {
            game: GameId::DcsWorld,
        };
        let desc = dcs.descriptor();
        assert!(!desc.capabilities.implemented);
        assert!(desc.capabilities.supports_sub_target);
        assert!(dcs.detect().is_empty());

        let mut prof = FullProfile::new("DCS Test");
        assert!(matches!(
            dcs.audit(&prof, None),
            Err(GameError::NotImplemented(GameId::DcsWorld))
        ));
        assert!(matches!(
            dcs.import(
                &mut prof,
                None,
                &GameImportOptions {
                    mode: ImportMode::LinkExisting {
                        sync_keys_from_binds: false
                    },
                    sub_target: None
                }
            ),
            Err(GameError::NotImplemented(GameId::DcsWorld))
        ));
        assert!(matches!(
            dcs.inject(&prof, None, None, &GameExportOptions::default()),
            Err(GameError::NotImplemented(GameId::DcsWorld))
        ));
    }

    #[test]
    fn action_catalog_for_returns_catalog_for_ed_and_sc_and_not_implemented_for_others() {
        let ed = action_catalog_for(GameId::EliteDangerous).expect("ED catalog");
        assert_eq!(ed.game, GameId::EliteDangerous);
        assert!(!ed.actions.is_empty());

        let sc = action_catalog_for(GameId::StarCitizen).expect("SC catalog");
        assert_eq!(sc.game, GameId::StarCitizen);
        assert!(!sc.actions.is_empty());

        let unimplemented = [
            GameId::Msfs,
            GameId::FlightGear,
            GameId::DcsWorld,
            GameId::WarThunder,
            GameId::Il2Sturmovik,
            GameId::XPlane,
        ];
        for game in unimplemented {
            let err = action_catalog_for(game).expect_err("expected NotImplemented");
            assert!(
                matches!(err, GameError::NotImplemented(g) if g == game),
                "unexpected error for {game:?}: {err}"
            );
        }
    }
}
