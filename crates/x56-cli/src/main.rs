use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use clap::{Args, Parser, Subcommand, ValueEnum};
use x56_core::{
    adapter_for, all_button_descriptors, all_game_descriptors, audit_profile_against_binds,
    axis_name, catalog_for_device, detect_bindings_installations, detect_edhm_installed,
    detect_graphics_installations, export_profile_to_binds, find_hud_preset, format_rgb_hex,
    import_binds_into_profile, inspect_graphics_dir, install_binds_to_dir, parse_color,
    patch_hud_override_xml, reset_hud_override, write_hud_override, BindingMode, BindsDocument,
    ButtonDescriptor, ButtonMonitor, Calibrator, CheckStatus, CurveProfile, DeviceKind, Doctor,
    EliteExportOptions, EliteGraphicsInstallation, EliteHudMatrix, FullProfile, GameExportOptions,
    GameId, GameImportOptions, ImportMode, ModeSlot, NativeBindingError, ProfileManager,
    ProgrammingProfile, TargetDevice, X56Descriptor, X56Manager, ELITE_HUD_PRESETS,
    GRAPHICS_OVERRIDE_FILE_NAME,
};
use x56_report::{ButtonLabelStyle, ReportFormat, ReportLanguage, ReportOptions};

#[derive(Parser)]
#[command(
    name = "x56",
    author = "Angel",
    version,
    about = "Herramienta moderna de configuración para Saitek X-56 Rhino y Logitech G X56 HOTAS",
    long_about = "Permite configurar iluminación LED RGB, curvas de respuesta de ejes, zonas muertas y calibración de hardware en Linux mediante hidraw sin desconectar el driver del joystick."
)]
struct Cli {
    /// Activa modo debug y registro detallado de eventos
    #[arg(long, global = true)]
    debug: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Lista los periféricos X56 detectados en la interfaz de configuración (hidraw)
    List {
        /// Salida en formato JSON
        #[arg(long)]
        json: bool,
    },

    /// Configura el color de la iluminación LED RGB
    Rgb(RgbArgs),

    /// Consulta o modifica las curvas de respuesta y zonas muertas de los ejes
    Axis {
        #[command(subcommand)]
        command: AxisCommands,
    },

    /// Exporta o aplica perfiles completos de configuración en formato TOML
    Profile {
        #[command(subcommand)]
        command: ProfileCommands,
    },

    /// Diagnostica permisos udev, conectividad USB e integridad del sistema
    Doctor {
        /// Salida en formato JSON
        #[arg(long)]
        json: bool,
    },

    /// Calibra el punto cero del sensor Hall (centrado) de la palanca (Stick)
    Calibrate(CalibrateArgs),

    /// Restaura los ajustes de fábrica predeterminados del hardware
    ResetDefaults {
        /// Dispositivo destino: stick, throttle o all (por defecto: all)
        #[arg(short, long, default_value = "all")]
        device: CliTargetDevice,
    },

    /// Catálogo de botones, estado en vivo y asignación de teclas por modo (M1/M2/S1)
    Buttons {
        #[command(subcommand)]
        command: ButtonsCommands,
    },

    /// Integración con Elite Dangerous (.binds): detectar, auditar, importar y exportar (atajo de `x56 game ... --game elite`)
    Elite {
        #[command(subcommand)]
        command: EliteCommands,
    },

    /// Integración multi-simulador (Elite Dangerous, Star Citizen, MSFS, FlightGear, DCS, War Thunder, IL-2, X-Plane)
    Game {
        #[command(subcommand)]
        command: GameCommands,
    },

    /// Exporta un reporte imprimible (PDF/PNG/SVG) de las asignaciones del perfil activo
    Report(ReportArgs),
}

#[derive(Subcommand)]
enum GameCommands {
    /// Lista todos los simuladores soportados y en hoja de ruta
    List {
        /// Salida en formato JSON
        #[arg(long)]
        json: bool,
    },

    /// Detecta carpetas de configuración de uno o todos los simuladores soportados
    Detect {
        /// Slug o alias del simulador (ej: elite, sc, dcs). Si se omite, escanea todos los implementados
        #[arg(short, long)]
        game: Option<String>,

        /// Salida en formato JSON
        #[arg(long)]
        json: bool,
    },

    /// Audita un perfil TOML frente a los controles nativos de un simulador
    Audit {
        /// Slug o alias del simulador (ej: elite, sc, dcs)
        #[arg(short, long)]
        game: String,

        /// Ruta del perfil .toml a auditar
        #[arg(short, long)]
        profile: PathBuf,

        /// Ruta del archivo nativo de controles del simulador (opcional)
        #[arg(short, long)]
        file: Option<PathBuf>,

        /// Sub-objetivo específico del simulador (ej: módulo/avión en DCS o X-Plane, o contexto en MSFS)
        #[arg(long)]
        sub_target: Option<String>,

        /// Salida en formato JSON
        #[arg(long)]
        json: bool,
    },

    /// Vincula o importa asignaciones desde el archivo nativo de un simulador hacia TOML
    Import {
        /// Slug o alias del simulador (ej: elite, sc, dcs)
        #[arg(short, long)]
        game: String,

        /// Perfil .toml destino (se crea si no existe al usar --mode)
        #[arg(short, long)]
        profile: PathBuf,

        /// Archivo nativo origen del simulador (opcional)
        #[arg(short, long)]
        file: Option<PathBuf>,

        /// Ruta de salida para el perfil .toml (por defecto: sobrescribe --profile)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Modo destino (m1, m2, s1) para importar botones físicos
        #[arg(short, long, ignore_case = true)]
        mode: Option<CliModeSlot>,

        /// Solo vincula acciones en celdas existentes sin importar botones nuevos
        #[arg(long, conflicts_with = "mode")]
        link_only: bool,

        /// Actualiza las teclas del TOML desde el archivo del juego para celdas ya vinculadas
        #[arg(long)]
        sync_keys: bool,

        /// Sobrescribe celdas ya asignadas cuando se usa --mode
        #[arg(long)]
        overwrite: bool,

        /// Sub-objetivo específico del simulador (ej: módulo/avión en DCS o X-Plane)
        #[arg(long)]
        sub_target: Option<String>,

        /// Simula la importación sin escribir cambios en disco
        #[arg(long)]
        dry_run: bool,

        /// Salida en formato JSON
        #[arg(long)]
        json: bool,
    },

    /// Exporta o inyecta un perfil TOML hacia el formato nativo de un simulador
    #[command(group(clap::ArgGroup::new("install_target").multiple(true)))]
    Export {
        /// Slug o alias del simulador (ej: elite, sc, dcs)
        #[arg(short, long)]
        game: String,

        /// Ruta del perfil .toml origen
        #[arg(short, long)]
        profile: PathBuf,

        /// Plantilla nativa base (opcional)
        #[arg(short, long)]
        template: Option<PathBuf>,

        /// Ruta de salida del archivo generado
        #[arg(short, long, conflicts_with_all = ["install", "dir"])]
        output: Option<PathBuf>,

        /// Instala directamente en la carpeta de configuración detectada del simulador
        #[arg(long, group = "install_target")]
        install: bool,

        /// Directorio destino explícito para --install
        #[arg(long, group = "install_target")]
        dir: Option<PathBuf>,

        /// Nombre de preset/perfil a exportar
        #[arg(long)]
        preset_name: Option<String>,

        /// Distribución de teclado (ej: es-ES, en-US)
        #[arg(long)]
        layout: Option<String>,

        /// Sub-objetivo específico del simulador (ej: módulo/avión en DCS o X-Plane)
        #[arg(long)]
        sub_target: Option<String>,

        /// Conserva los botones X56 en Interfaz 0 aunque colisionen con uinput
        #[arg(long)]
        keep_conflicts: bool,

        /// Activa el preset exportado (p. ej. StartPreset.4.start en Elite Dangerous)
        #[arg(long, requires = "install_target")]
        activate: bool,

        /// Omite la creación de copias .bak antes de sobrescribir archivos existentes
        #[arg(long)]
        no_backup: bool,

        /// Simula la exportación sin escribir cambios en disco
        #[arg(long)]
        dry_run: bool,

        /// Salida en formato JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum EliteCommands {
    /// Detecta carpetas Options/Bindings de Elite Dangerous (Steam/Proton) y presets activos
    Detect {
        /// Salida en formato JSON
        #[arg(long)]
        json: bool,
    },

    /// Audita un perfil TOML frente a un archivo .binds (conflictos Interfaz 0 y teclas faltantes)
    Audit {
        /// Ruta del perfil .toml a auditar
        #[arg(short, long)]
        profile: PathBuf,

        /// Ruta del archivo .binds (por defecto: preset activo detectado o plantilla integrada)
        #[arg(short, long)]
        binds: Option<PathBuf>,

        /// Salida en formato JSON
        #[arg(long)]
        json: bool,
    },

    /// Exporta e inyecta un perfil TOML hacia un archivo .binds de Elite Dangerous
    #[command(group(clap::ArgGroup::new("install_target").multiple(true)))]
    Export {
        /// Ruta del perfil .toml origen
        #[arg(short, long)]
        profile: PathBuf,

        /// Plantilla .binds base (por defecto: preset activo detectado o plantilla integrada)
        #[arg(short, long)]
        template: Option<PathBuf>,

        /// Ruta de salida del archivo .binds generado
        #[arg(short, long, conflicts_with_all = ["install", "bindings_dir"])]
        output: Option<PathBuf>,

        /// Instala directamente en la carpeta Options/Bindings de Proton
        #[arg(long, group = "install_target")]
        install: bool,

        /// Directorio Options/Bindings destino explícito para --install
        #[arg(long, group = "install_target")]
        bindings_dir: Option<PathBuf>,

        /// Nombre de preset XML (`PresetName`) para el .binds generado
        #[arg(long)]
        preset_name: Option<String>,

        /// Distribución de teclado XML (`<KeyboardLayout>`, ej. es-ES o en-US)
        #[arg(long)]
        layout: Option<String>,

        /// Conserva los botones X56 en Interfaz 0 aunque colisionen con uinput
        #[arg(long)]
        keep_conflicts: bool,

        /// Selecciona el preset exportado en StartPreset.4.start (con --install)
        #[arg(long, requires = "install_target")]
        activate: bool,

        /// Omite la creación de copias .bak antes de sobrescribir archivos existentes
        #[arg(long)]
        no_backup: bool,

        /// Simula la exportación sin escribir cambios en disco
        #[arg(long)]
        dry_run: bool,

        /// Salida en formato JSON
        #[arg(long)]
        json: bool,
    },

    /// Vincula acciones XML o importa asignaciones desde un .binds hacia un perfil TOML
    Import {
        /// Perfil .toml a actualizar (se crea si no existe al usar --mode)
        #[arg(short, long)]
        profile: PathBuf,

        /// Archivo .binds origen (por defecto: preset activo detectado o plantilla integrada)
        #[arg(short, long)]
        binds: Option<PathBuf>,

        /// Ruta de salida para el perfil .toml (por defecto: sobrescribe --profile)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Modo destino (m1, m2, s1) para importar botones físicos desde .binds
        #[arg(short, long, ignore_case = true)]
        mode: Option<CliModeSlot>,

        /// Solo vincula acciones en celdas existentes sin importar botones nuevos
        #[arg(long, conflicts_with = "mode")]
        link_only: bool,

        /// Actualiza las teclas del TOML desde el .binds para celdas ya vinculadas
        #[arg(long)]
        sync_keys: bool,

        /// Sobrescribe celdas ya asignadas cuando se usa --mode
        #[arg(long)]
        overwrite: bool,

        /// Simula la importación sin escribir cambios en disco
        #[arg(long)]
        dry_run: bool,

        /// Salida en formato JSON
        #[arg(long)]
        json: bool,
    },

    /// Configura el color del HUD de Elite Dangerous vía GraphicsConfigurationOverride.xml
    Hud {
        #[command(subcommand)]
        command: EliteHudCommands,
    },
}

#[derive(Subcommand)]
enum EliteHudCommands {
    /// Muestra las carpetas Options/Graphics detectadas y la matriz RGB actual del HUD
    Show {
        /// Directorio Options/Graphics explícito (por defecto: detección automática Proton)
        #[arg(long)]
        graphics_dir: Option<PathBuf>,

        /// Salida en formato JSON
        #[arg(long)]
        json: bool,
    },

    /// Lista los preajustes curados de matriz RGB para el HUD de Elite Dangerous
    Presets {
        /// Salida en formato JSON
        #[arg(long)]
        json: bool,
    },

    /// Aplica una matriz de color HUD en GraphicsConfigurationOverride.xml
    #[command(group(clap::ArgGroup::new("hud_source").required(true).multiple(false)))]
    Set {
        /// ID o nombre del preajuste curado (ver `x56 elite hud presets`)
        #[arg(long, group = "hud_source")]
        preset: Option<String>,

        /// Matriz 3x3 manual con 9 valores separados por comas o ';' (R;G;B)
        #[arg(long, group = "hud_source", value_name = "R1,R2,R3;G1,G2,G3;B1,B2,B3")]
        matrix: Option<String>,

        /// Genera la matriz HUD a partir de un color hex/nombre (ej. "#00BFFF" o "cyan")
        #[arg(long, group = "hud_source", value_name = "COLOR")]
        from_rgb: Option<String>,

        /// Directorio Options/Graphics explícito destino
        #[arg(long, conflicts_with = "output")]
        graphics_dir: Option<PathBuf>,

        /// Ruta de archivo XML de salida (exportación sin instalar en Proton)
        #[arg(short, long, conflicts_with = "graphics_dir")]
        output: Option<PathBuf>,

        /// Sincroniza también los LEDs RGB de Stick y Throttle con el color dominante del HUD
        #[arg(long)]
        sync_leds: bool,

        /// Omite la creación de copias .bak antes de sobrescribir
        #[arg(long)]
        no_backup: bool,

        /// Simula la escritura sin modificar archivos ni hardware
        #[arg(long)]
        dry_run: bool,

        /// Salida en formato JSON
        #[arg(long)]
        json: bool,
    },

    /// Restaura la matriz identidad naranja original en GraphicsConfigurationOverride.xml
    Reset {
        /// Directorio Options/Graphics explícito destino
        #[arg(long)]
        graphics_dir: Option<PathBuf>,

        /// Omite la creación de copias .bak antes de sobrescribir
        #[arg(long)]
        no_backup: bool,

        /// Simula la restauración sin escribir en disco
        #[arg(long)]
        dry_run: bool,

        /// Salida en formato JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum ButtonsCommands {
    /// Lista el catálogo de botones con su ID, sección del manual, código evdev y grupo
    List {
        /// Dispositivo: stick, throttle o all (por defecto: all)
        #[arg(short, long, default_value = "all")]
        device: CliTargetDevice,

        /// Salida en formato JSON
        #[arg(long)]
        json: bool,
    },

    /// Muestra el estado en vivo: modo M1/M2/S1, deslizador SLD y botones pulsados
    Status {
        /// Salida en formato JSON
        #[arg(long)]
        json: bool,
    },

    /// Asigna teclas a un botón en un modo y guarda el perfil TOML
    Bind(ButtonsBindArgs),

    /// Ejecuta el perfil: emite las teclas asignadas por /dev/uinput hasta Ctrl+C
    Run {
        /// Ruta del perfil .toml con las asignaciones
        path: PathBuf,
    },
}

#[derive(Args)]
struct ButtonsBindArgs {
    /// Perfil .toml a modificar (se crea si no existe)
    #[arg(short, long)]
    file: PathBuf,

    /// Modo del selector rotativo: m1, m2 o s1
    #[arg(short, long, ignore_case = true)]
    mode: CliModeSlot,

    /// ID del botón (ver `x56 buttons list`)
    #[arg(short, long)]
    button: String,

    /// Teclas separadas por '+' o ',' (ej: Ctrl+Shift+F5). No usar con --native.
    #[arg(short, long)]
    keys: Option<String>,

    /// Enlaza el botón directamente al joystick del juego (sin emitir teclas).
    #[arg(long, conflicts_with_all = ["keyboard", "keys"])]
    native: bool,

    /// Fuerza binding por teclado (emisión uinput).
    #[arg(long)]
    keyboard: bool,

    /// Nombre del comando (por defecto: etiqueta del botón)
    #[arg(short, long)]
    name: Option<String>,

    /// Simulador destino para --game-action / --native (slug o alias, ej: elite, sc, dcs)
    #[arg(long)]
    game: Option<String>,

    /// Acciones del simulador vinculadas (repetible, ej: --game-action PrimaryFire)
    #[arg(long = "game-action")]
    game_actions: Vec<String>,

    /// Acciones XML de Elite Dangerous vinculadas (atajo para --game elite --game-action)
    #[arg(long = "ed-action")]
    ed_actions: Vec<String>,
}

#[derive(Copy, Clone, PartialEq, Eq, ValueEnum)]
enum CliModeSlot {
    M1,
    M2,
    S1,
}

impl From<CliModeSlot> for ModeSlot {
    fn from(m: CliModeSlot) -> Self {
        match m {
            CliModeSlot::M1 => ModeSlot::M1,
            CliModeSlot::M2 => ModeSlot::M2,
            CliModeSlot::S1 => ModeSlot::S1,
        }
    }
}

#[derive(Copy, Clone, PartialEq, Eq, ValueEnum)]
enum ReportFormatArg {
    Pdf,
    Png,
    Svg,
}

impl From<ReportFormatArg> for ReportFormat {
    fn from(f: ReportFormatArg) -> Self {
        match f {
            ReportFormatArg::Pdf => ReportFormat::Pdf,
            ReportFormatArg::Png => ReportFormat::Png,
            ReportFormatArg::Svg => ReportFormat::Svg,
        }
    }
}

#[derive(Copy, Clone, PartialEq, Eq, ValueEnum)]
enum ReportLanguageArg {
    Es,
    En,
}

impl From<ReportLanguageArg> for ReportLanguage {
    fn from(l: ReportLanguageArg) -> Self {
        match l {
            ReportLanguageArg::Es => ReportLanguage::Es,
            ReportLanguageArg::En => ReportLanguage::En,
        }
    }
}

#[derive(Copy, Clone, PartialEq, Eq, ValueEnum)]
enum ReportButtonLabelsArg {
    Friendly,
    #[value(name = "id", alias = "technical")]
    Id,
}

impl From<ReportButtonLabelsArg> for ButtonLabelStyle {
    fn from(style: ReportButtonLabelsArg) -> Self {
        match style {
            ReportButtonLabelsArg::Friendly => ButtonLabelStyle::Friendly,
            ReportButtonLabelsArg::Id => ButtonLabelStyle::TechnicalId,
        }
    }
}

#[derive(Args)]
struct ReportArgs {
    /// Ruta del perfil .toml con las asignaciones
    #[arg(short, long)]
    profile: PathBuf,

    /// Slug o alias del simulador (por defecto: target_game del perfil o elite)
    #[arg(short, long)]
    game: Option<String>,

    /// Formato de salida: pdf, png o svg (por defecto: pdf)
    #[arg(long, value_enum, default_value_t = ReportFormatArg::Pdf)]
    format: ReportFormatArg,

    /// Ruta del archivo de salida (para PNG/SVG multipágina se añade -pN al nombre)
    #[arg(short, long)]
    output: PathBuf,

    /// Idioma del reporte: es o en (por defecto: es)
    #[arg(long, value_enum, default_value_t = ReportLanguageArg::Es)]
    language: ReportLanguageArg,

    /// Modo único a incluir: m1, m2 o s1 (por defecto: todos)
    #[arg(short, long, ignore_case = true)]
    mode: Option<CliModeSlot>,

    /// Formato de la columna Botón: friendly (nombre localizado) o id (ID técnico) (por defecto: friendly)
    #[arg(long = "button-labels", value_enum, default_value_t = ReportButtonLabelsArg::Friendly)]
    button_labels: ReportButtonLabelsArg,

    /// Salida en formato JSON con la lista de archivos generados
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct RgbArgs {
    /// Color a aplicar: formato hex (#ff8800 o ff8800) o nombre (red, green, blue, white, off, etc.)
    color: String,

    /// Dispositivo destino: stick, throttle o all (por defecto: all)
    #[arg(short, long, default_value = "all")]
    device: CliTargetDevice,
}

#[derive(Copy, Clone, PartialEq, Eq, ValueEnum)]
enum CliTargetDevice {
    Stick,
    Throttle,
    All,
}

impl From<CliTargetDevice> for TargetDevice {
    fn from(t: CliTargetDevice) -> Self {
        match t {
            CliTargetDevice::Stick => TargetDevice::Stick,
            CliTargetDevice::Throttle => TargetDevice::Throttle,
            CliTargetDevice::All => TargetDevice::All,
        }
    }
}

#[derive(Copy, Clone, PartialEq, Eq, ValueEnum)]
enum CliDeviceKind {
    Stick,
    Throttle,
}

impl From<CliDeviceKind> for DeviceKind {
    fn from(k: CliDeviceKind) -> Self {
        match k {
            CliDeviceKind::Stick => DeviceKind::Stick,
            CliDeviceKind::Throttle => DeviceKind::Throttle,
        }
    }
}

#[derive(Copy, Clone, PartialEq, Eq, ValueEnum)]
enum CliCurveProfile {
    S,
    J,
}

impl From<CliCurveProfile> for CurveProfile {
    fn from(p: CliCurveProfile) -> Self {
        match p {
            CliCurveProfile::S => CurveProfile::S,
            CliCurveProfile::J => CurveProfile::J,
        }
    }
}

#[derive(Subcommand)]
enum AxisCommands {
    /// Lee la configuración actual de un eje del dispositivo
    Get {
        /// Dispositivo a consultar: stick o throttle
        #[arg(short, long)]
        device: CliDeviceKind,

        /// Nombre del eje (ej: x, y, z en stick; left, right, r1..r4 en throttle) o ID numérico (ej: 30)
        #[arg(short, long)]
        axis: String,

        /// Salida en formato JSON
        #[arg(long)]
        json: bool,
    },

    /// Modifica la configuración de saturación, zona muerta o curvatura de un eje
    Set(AxisSetArgs),
}

#[derive(Args)]
struct AxisSetArgs {
    /// Dispositivo destino: stick o throttle
    #[arg(short, long)]
    device: CliDeviceKind,

    /// Nombre del eje o ID numérico (ej: x, y, z, 30)
    #[arg(short, long)]
    axis: String,

    /// Saturación X (rango 0 a 1000)
    #[arg(long)]
    xsat: Option<u16>,

    /// Saturación Y (rango 0 a 1000)
    #[arg(long)]
    ysat: Option<u16>,

    /// Zona muerta / Deadband (rango 0 a 1000)
    #[arg(long)]
    deadband: Option<u16>,

    /// Curvatura (rango 0 a 1000, 500 = lineal)
    #[arg(long)]
    curvature: Option<u16>,

    /// Perfil de curva: s (simétrica) o j (asimétrica)
    #[arg(long)]
    profile: Option<CliCurveProfile>,

    /// Salida en formato JSON
    #[arg(long)]
    json: bool,
}

#[derive(Subcommand)]
enum ProfileCommands {
    /// Guarda el perfil actual de todos los ejes y luces en un archivo TOML
    Save {
        /// Ruta del archivo .toml destino
        path: PathBuf,

        /// Nombre opcional para el perfil
        #[arg(short, long)]
        name: Option<String>,

        /// Color RGB para el Stick (ej: #00ffff)
        #[arg(long)]
        stick_rgb: Option<String>,

        /// Color RGB para el Throttle (ej: #ff5500)
        #[arg(long)]
        throttle_rgb: Option<String>,
    },

    /// Carga y aplica un perfil completo desde un archivo TOML
    Load {
        /// Ruta del archivo .toml a aplicar
        path: PathBuf,

        /// Salida en formato JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Args)]
struct CalibrateArgs {
    /// Dispositivo a calibrar (actualmente: stick)
    #[arg(short, long, default_value = "stick")]
    device: CliDeviceKind,

    /// Número de muestras de posición a promediar (por defecto: 50)
    #[arg(short, long, default_value_t = 50)]
    samples: usize,

    /// Solo simular y mostrar valores calculados sin escribir en la EEPROM del dispositivo
    #[arg(long)]
    dry_run: bool,

    /// Salida en formato JSON
    #[arg(long)]
    json: bool,
}

fn main() -> ExitCode {
    let debug_flag = std::env::args().any(|arg| arg == "--debug" || arg == "-d");
    let rust_log_set = std::env::var_os("RUST_LOG").is_some();
    if debug_flag || rust_log_set {
        let mut builder = env_logger::Builder::from_default_env();
        if debug_flag && !rust_log_set {
            builder.filter_level(log::LevelFilter::Debug);
        }
        builder.format_timestamp_millis();
        builder.format_module_path(true);
        let _ = builder.try_init();
    }

    let cli = Cli::parse();

    match cli.command {
        Commands::List { json } => handle_list(json),
        Commands::Rgb(args) => handle_rgb(args),
        Commands::Axis { command } => match command {
            AxisCommands::Get { device, axis, json } => handle_axis_get(device.into(), &axis, json),
            AxisCommands::Set(args) => handle_axis_set(args),
        },
        Commands::Profile { command } => match command {
            ProfileCommands::Save {
                path,
                name,
                stick_rgb,
                throttle_rgb,
            } => handle_profile_save(path, name, stick_rgb, throttle_rgb),
            ProfileCommands::Load { path, json } => handle_profile_load(path, json),
        },
        Commands::Doctor { json } => handle_doctor(json),
        Commands::Calibrate(args) => handle_calibrate(args),
        Commands::ResetDefaults { device } => handle_reset_defaults(device.into()),
        Commands::Buttons { command } => match command {
            ButtonsCommands::List { device, json } => handle_buttons_list(device, json),
            ButtonsCommands::Status { json } => handle_buttons_status(json),
            ButtonsCommands::Bind(args) => handle_buttons_bind(args),
            ButtonsCommands::Run { path } => handle_buttons_run(&path),
        },
        Commands::Elite { command } => match command {
            EliteCommands::Detect { json } => handle_elite_detect(json),
            EliteCommands::Audit {
                profile,
                binds,
                json,
            } => handle_elite_audit(&profile, binds.as_deref(), json),
            EliteCommands::Export {
                profile,
                template,
                output,
                install,
                bindings_dir,
                preset_name,
                layout,
                keep_conflicts,
                activate,
                no_backup,
                dry_run,
                json,
            } => handle_elite_export(
                &profile,
                template.as_deref(),
                output.as_deref(),
                install,
                bindings_dir.as_deref(),
                preset_name,
                layout,
                keep_conflicts,
                activate,
                no_backup,
                dry_run,
                json,
            ),
            EliteCommands::Import {
                profile,
                binds,
                output,
                mode,
                link_only,
                sync_keys,
                overwrite,
                dry_run,
                json,
            } => handle_elite_import(
                &profile,
                binds.as_deref(),
                output.as_deref(),
                mode,
                link_only,
                sync_keys,
                overwrite,
                dry_run,
                json,
            ),
            EliteCommands::Hud { command } => match command {
                EliteHudCommands::Show { graphics_dir, json } => {
                    handle_elite_hud_show(graphics_dir.as_deref(), json)
                }
                EliteHudCommands::Presets { json } => handle_elite_hud_presets(json),
                EliteHudCommands::Set {
                    preset,
                    matrix,
                    from_rgb,
                    graphics_dir,
                    output,
                    sync_leds,
                    no_backup,
                    dry_run,
                    json,
                } => handle_elite_hud_set(
                    preset.as_deref(),
                    matrix.as_deref(),
                    from_rgb.as_deref(),
                    graphics_dir.as_deref(),
                    output.as_deref(),
                    sync_leds,
                    no_backup,
                    dry_run,
                    json,
                ),
                EliteHudCommands::Reset {
                    graphics_dir,
                    no_backup,
                    dry_run,
                    json,
                } => handle_elite_hud_reset(graphics_dir.as_deref(), no_backup, dry_run, json),
            },
        },
        Commands::Game { command } => match command {
            GameCommands::List { json } => handle_game_list(json),
            GameCommands::Detect { game, json } => handle_game_detect(game.as_deref(), json),
            GameCommands::Audit {
                game,
                profile,
                file,
                sub_target,
                json,
            } => handle_game_audit(
                &game,
                &profile,
                file.as_deref(),
                sub_target.as_deref(),
                json,
            ),
            GameCommands::Import {
                game,
                profile,
                file,
                output,
                mode,
                link_only,
                sync_keys,
                overwrite,
                sub_target,
                dry_run,
                json,
            } => handle_game_import(
                &game,
                &profile,
                file.as_deref(),
                output.as_deref(),
                mode,
                link_only,
                sync_keys,
                overwrite,
                sub_target,
                dry_run,
                json,
            ),
            GameCommands::Export {
                game,
                profile,
                template,
                output,
                install,
                dir,
                preset_name,
                layout,
                sub_target,
                keep_conflicts,
                activate,
                no_backup,
                dry_run,
                json,
            } => handle_game_export(
                &game,
                &profile,
                template.as_deref(),
                output.as_deref(),
                install,
                dir.as_deref(),
                preset_name,
                layout,
                sub_target,
                keep_conflicts,
                activate,
                no_backup,
                dry_run,
                json,
            ),
        },
        Commands::Report(args) => handle_report(args),
    }
}

fn handle_list(json: bool) -> ExitCode {
    let devices = X56Manager::list_devices();

    if json {
        let json_list: Vec<serde_json::Value> = devices
            .iter()
            .map(|d| {
                serde_json::json!({
                    "vendor": d.vendor.to_string(),
                    "kind": d.kind.to_string(),
                    "vendor_id": format!("{:#06x}", d.vendor_id),
                    "product_id": format!("{:#06x}", d.product_id),
                    "path": d.path.to_string_lossy(),
                    "interface_number": d.interface_number,
                    "product_string": d.product_string,
                    "serial_number": d.serial_number,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&json_list).unwrap());
        return ExitCode::SUCCESS;
    }

    if devices.is_empty() {
        println!("No se detectaron dispositivos X56 en la interfaz de configuración (Interfaz 2).");
        println!("Verifica que el Stick o Throttle estén conectados y que la regla udev 70-x56.rules esté activa.");
        return ExitCode::FAILURE;
    }

    println!("Dispositivos Saitek / Logitech X56 detectados (Interfaz 2 / hidraw):");
    println!("------------------------------------------------------------------");
    for dev in devices {
        print_device_info(&dev);
    }

    ExitCode::SUCCESS
}

fn print_device_info(d: &X56Descriptor) {
    let name = d.product_string.as_deref().unwrap_or("X56 Device");
    println!("• {} [{} - {}]", name, d.vendor, d.kind);
    println!("  Ruta hidraw : {}", d.path.to_string_lossy());
    println!("  USB ID      : {:04x}:{:04x}", d.vendor_id, d.product_id);
    if let Some(ref s) = d.serial_number {
        println!("  Nº Serie    : {}", s);
    }
    println!();
}

fn handle_rgb(args: RgbArgs) -> ExitCode {
    let color = match parse_color(&args.color) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("Error: {}", err);
            return ExitCode::FAILURE;
        }
    };

    let target: TargetDevice = args.device.into();
    match X56Manager::set_rgb(target, color) {
        Ok(count) => {
            let hex = format!("#{:02x}{:02x}{:02x}", color.r, color.g, color.b);
            match target {
                TargetDevice::All => {
                    println!(
                        "Color RGB {} aplicado exitosamente en {} dispositivo(s).",
                        hex, count
                    );
                }
                TargetDevice::Stick => {
                    println!("Color RGB {} aplicado en el Stick.", hex);
                }
                TargetDevice::Throttle => {
                    println!("Color RGB {} aplicado en el Throttle.", hex);
                }
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("Error aplicando color RGB: {}", err);
            ExitCode::FAILURE
        }
    }
}

fn handle_axis_get(device: DeviceKind, axis_str: &str, json: bool) -> ExitCode {
    match X56Manager::get_axis_config(device, axis_str) {
        Ok(cfg) => {
            let name = axis_name(cfg.axis_id, device);

            if json {
                let json_obj = serde_json::json!({
                    "device": device.to_string(),
                    "axis_id": cfg.axis_id,
                    "axis_name": name,
                    "xsat": cfg.xsat,
                    "ysat": cfg.ysat,
                    "deadband": cfg.deadband,
                    "curvature": cfg.curvature,
                    "profile": match cfg.profile {
                        CurveProfile::S => "s",
                        CurveProfile::J => "j",
                    },
                    "hall_zero": format!("{:#06x}", cfg.hall_zero),
                });
                println!("{}", serde_json::to_string_pretty(&json_obj).unwrap());
            } else {
                println!("Configuración de eje: {} ({})", name, device);
                println!("--------------------------------------------------");
                println!("  ID del eje           : {}", cfg.axis_id);
                println!("  Saturación X (xsat)  : {} / 1000", cfg.xsat);
                println!("  Saturación Y (ysat)  : {} / 1000", cfg.ysat);
                println!("  Zona muerta (deadband: {} / 1000", cfg.deadband);
                println!("  Curvatura (curvature): {} / 1000", cfg.curvature);
                println!(
                    "  Perfil de curva      : {}",
                    match cfg.profile {
                        CurveProfile::S => "S (Curva simétrica estándar)",
                        CurveProfile::J => "J (Curva en J / Progresiva)",
                    }
                );
                println!(
                    "  Calibración Hall     : {:#06x} ({})",
                    cfg.hall_zero, cfg.hall_zero
                );
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("Error consultando eje: {}", err);
            ExitCode::FAILURE
        }
    }
}

fn handle_axis_set(args: AxisSetArgs) -> ExitCode {
    let device: DeviceKind = args.device.into();
    let profile = args.profile.map(Into::into);
    match X56Manager::set_axis_config(
        device,
        &args.axis,
        args.xsat,
        args.ysat,
        args.deadband,
        args.curvature,
        profile,
    ) {
        Ok(cfg) => {
            let name = axis_name(cfg.axis_id, device);
            if args.json {
                let json_obj = serde_json::json!({
                    "status": "updated",
                    "device": device.to_string(),
                    "axis_id": cfg.axis_id,
                    "axis_name": name,
                    "xsat": cfg.xsat,
                    "ysat": cfg.ysat,
                    "deadband": cfg.deadband,
                    "curvature": cfg.curvature,
                    "profile": match cfg.profile {
                        CurveProfile::S => "s",
                        CurveProfile::J => "j",
                    },
                    "hall_zero": format!("{:#06x}", cfg.hall_zero),
                });
                println!("{}", serde_json::to_string_pretty(&json_obj).unwrap());
            } else {
                println!("Ajustes aplicados con éxito para: {} ({})", name, device);
                println!("--------------------------------------------------");
                println!("  Saturación X : {} / 1000", cfg.xsat);
                println!("  Saturación Y : {} / 1000", cfg.ysat);
                println!("  Zona muerta  : {} / 1000", cfg.deadband);
                println!("  Curvatura    : {} / 1000", cfg.curvature);
                println!(
                    "  Perfil       : {}",
                    match cfg.profile {
                        CurveProfile::S => "S (Simétrica)",
                        CurveProfile::J => "J (Asimétrica)",
                    }
                );
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("Error configurando eje: {}", err);
            ExitCode::FAILURE
        }
    }
}

fn handle_doctor(json: bool) -> ExitCode {
    let report = Doctor::run();

    if json {
        println!("{}", serde_json::to_string_pretty(&report).unwrap());
        return if report.is_healthy() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }

    println!("Diagnóstico del Sistema Saitek / Logitech X56 (x56 doctor)");
    println!("==========================================================");
    for check in &report.checks {
        let tag = match check.status {
            CheckStatus::Ok => "✓ [OK]  ",
            CheckStatus::Warn => "! [WARN]",
            CheckStatus::Fail => "✗ [FAIL]",
        };
        println!("{} {}: {}", tag, check.title, check.message);
        if let Some(ref remedy) = check.remedy {
            println!("         ↳ Solución sugerida: {}", remedy);
        }
    }
    println!("----------------------------------------------------------");
    println!(
        "Resumen: {} OK, {} advertencias, {} fallos.",
        report.ok_count, report.warn_count, report.fail_count
    );

    if report.is_healthy() {
        if report.has_warnings() {
            println!("Estado del sistema: OPERATIVO CON ADVERTENCIAS.");
        } else {
            println!("Estado del sistema: 100% OPERATIVO.");
        }
        ExitCode::SUCCESS
    } else {
        println!("Se detectaron problemas que impiden el funcionamiento óptimo sin privilegios.");
        ExitCode::FAILURE
    }
}

fn handle_profile_save(
    path: PathBuf,
    name: Option<String>,
    stick_rgb: Option<String>,
    throttle_rgb: Option<String>,
) -> ExitCode {
    let profile_name = name.unwrap_or_else(|| {
        path.file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "X56 Profile".into())
    });

    match ProfileManager::dump_current(&profile_name, stick_rgb.as_deref(), throttle_rgb.as_deref())
    {
        Ok(profile) => match profile.save_to_file(&path) {
            Ok(_) => {
                println!(
                    "Perfil '{}' guardado exitosamente en: {}",
                    profile.name,
                    path.display()
                );
                if let Some(ref s) = profile.stick {
                    println!("  • Palanca (Stick) : {} ejes exportados", s.axes.len());
                }
                if let Some(ref t) = profile.throttle {
                    println!(
                        "  • Acelerador (Throttle): {} ejes exportados",
                        t.axes.len()
                    );
                }
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("Error escribiendo archivo de perfil: {}", err);
                ExitCode::FAILURE
            }
        },
        Err(err) => {
            eprintln!("Error volcando configuración de hardware: {}", err);
            ExitCode::FAILURE
        }
    }
}

fn handle_profile_load(path: PathBuf, json: bool) -> ExitCode {
    let profile = match FullProfile::load_from_file(&path) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("Error leyendo archivo de perfil {:?}: {}", path, err);
            return ExitCode::FAILURE;
        }
    };

    match ProfileManager::apply(&profile) {
        Ok(summary) => {
            if json {
                let json_obj = serde_json::json!({
                    "status": "applied",
                    "profile_name": profile.name,
                    "file": path.display().to_string(),
                    "stick_axes_updated": summary.stick_axes_updated,
                    "throttle_axes_updated": summary.throttle_axes_updated,
                    "rgb_updated": summary.rgb_updated,
                });
                println!("{}", serde_json::to_string_pretty(&json_obj).unwrap());
            } else {
                println!("Perfil '{}' aplicado exitosamente:", profile.name);
                println!(
                    "  • Ejes actualizados en Stick    : {}",
                    summary.stick_axes_updated
                );
                println!(
                    "  • Ejes actualizados en Throttle : {}",
                    summary.throttle_axes_updated
                );
                if summary.rgb_updated {
                    println!("  • Iluminación RGB               : Actualizada según perfil");
                }
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("Error aplicando perfil al hardware: {}", err);
            ExitCode::FAILURE
        }
    }
}

fn handle_reset_defaults(target: TargetDevice) -> ExitCode {
    match ProfileManager::reset_defaults(target) {
        Ok(_) => {
            match target {
                TargetDevice::All => {
                    println!("Valores predeterminados de fábrica restaurados en Stick y Throttle.")
                }
                TargetDevice::Stick => {
                    println!("Valores predeterminados de fábrica restaurados en el Stick.")
                }
                TargetDevice::Throttle => {
                    println!("Valores predeterminados de fábrica restaurados en el Throttle.")
                }
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("Error restaurando valores de fábrica: {}", err);
            ExitCode::FAILURE
        }
    }
}

fn handle_calibrate(args: CalibrateArgs) -> ExitCode {
    if args.device != CliDeviceKind::Stick {
        eprintln!("Error: La calibración de sensores de efecto Hall está disponible únicamente para la palanca (Stick).");
        return ExitCode::FAILURE;
    }

    match Calibrator::calibrate_stick(args.samples, args.dry_run) {
        Ok(results) => {
            if args.json {
                println!("{}", serde_json::to_string_pretty(&results).unwrap());
                return ExitCode::SUCCESS;
            }

            println!("Calibración de Sensores de Efecto Hall (Stick X e Y)");
            println!("====================================================");
            if args.dry_run {
                println!("MODO SIMULACIÓN (DRY-RUN): Ningún dato fue escrito en la EEPROM.");
            } else {
                println!("MODO ACTIVO: Puntos cero aplicados y guardados en el hardware.");
            }
            println!(
                "Muestras analizadas: {} paquetes desde la Interfaz 0 (solo lectura)",
                args.samples
            );
            println!();

            for r in &results {
                println!("• {}", r.axis_name);
                println!(
                    "  Punto cero anterior  : {:#06x} ({})",
                    r.old_hall_zero, r.old_hall_zero
                );
                println!(
                    "  Punto cero muestreado: {:#06x} ({})",
                    r.sampled_hall_zero, r.sampled_hall_zero
                );
                println!("  Ajuste (Delta)       : {:+}", r.delta);
                println!(
                    "  Estado               : {}",
                    if r.applied {
                        "APLICADO"
                    } else {
                        "PENDIENTE (dry-run)"
                    }
                );
                println!();
            }

            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("Error ejecutando calibración: {}", err);
            ExitCode::FAILURE
        }
    }
}

// ---------------------------------------------------------------------------
// Subcomando `buttons`
// ---------------------------------------------------------------------------

fn device_name(kind: DeviceKind) -> &'static str {
    match kind {
        DeviceKind::Stick => "stick",
        DeviceKind::Throttle => "throttle",
    }
}

/// Código evdev en hexadecimal; el POV (código 0) se lee de `ABS_HAT0X/Y`.
fn evdev_display(d: &ButtonDescriptor) -> String {
    match abs_axis(d) {
        Some(axis) => axis.to_string(),
        None => format!("{:#05x}", d.evdev_code),
    }
}

fn abs_axis(d: &ButtonDescriptor) -> Option<&'static str> {
    if d.evdev_code != 0 {
        return None;
    }
    match d.index {
        100 | 102 => Some("ABS_HAT0Y"),
        _ => Some("ABS_HAT0X"),
    }
}

fn handle_buttons_list(device: CliTargetDevice, json: bool) -> ExitCode {
    let descriptors = match device {
        CliTargetDevice::All => all_button_descriptors(),
        CliTargetDevice::Stick => catalog_for_device(DeviceKind::Stick),
        CliTargetDevice::Throttle => catalog_for_device(DeviceKind::Throttle),
    };

    if json {
        let list: Vec<serde_json::Value> = descriptors
            .iter()
            .map(|d| {
                serde_json::json!({
                    "id": d.id,
                    "device": device_name(d.device),
                    "index": d.index,
                    "code_label": d.code_label,
                    "evdev_code": evdev_display(d),
                    "group": d.group,
                    "label": d.label,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&list).unwrap());
        return ExitCode::SUCCESS;
    }

    let id_w = descriptors
        .iter()
        .map(|d| d.id.len())
        .max()
        .unwrap_or(2)
        .max(2);
    let ev_w = descriptors
        .iter()
        .map(|d| evdev_display(d).len())
        .max()
        .unwrap_or(5)
        .max(5);
    let grp_w = descriptors
        .iter()
        .map(|d| d.group.chars().count())
        .max()
        .unwrap_or(5)
        .max(5);

    println!(
        "{:<id_w$}  {:<3}  {:<ev_w$}  {:<grp_w$}  NOMBRE",
        "ID", "SEC", "EVDEV", "GRUPO"
    );
    let mut current: Option<DeviceKind> = None;
    for d in &descriptors {
        if current != Some(d.device) {
            current = Some(d.device);
            println!("-- {} --", device_name(d.device).to_uppercase());
        }
        let pad = grp_w.saturating_sub(d.group.chars().count());
        println!(
            "{:<id_w$}  {:<3}  {:<ev_w$}  {}{}  {}",
            d.id,
            d.code_label,
            evdev_display(d),
            d.group,
            " ".repeat(pad),
            d.label
        );
    }
    println!();
    println!(
        "Total: {} botones. Selector de modo F (M1/M2/S1) = 0x2d1/0x2d2/0x2d3.",
        descriptors.len()
    );
    ExitCode::SUCCESS
}

fn handle_buttons_status(json: bool) -> ExitCode {
    let monitor = ButtonMonitor::new();
    // Deja que el hilo poller lea el estado real de evdev.
    thread::sleep(Duration::from_millis(60));
    let snap = monitor.snapshot();
    drop(monitor);

    let all = all_button_descriptors();
    let mut pressed: Vec<&String> = snap.pressed_buttons.iter().collect();
    pressed.sort();

    if json {
        let obj = serde_json::json!({
            "active_mode": snap.active_mode.as_str(),
            "active_mode_description": snap.active_mode.description(),
            "slider_sld": if snap.slider_sld_on { "ON" } else { "OFF" },
            "stick_connected": snap.stick_connected,
            "throttle_connected": snap.throttle_connected,
            "pressed_buttons": pressed,
        });
        println!("{}", serde_json::to_string_pretty(&obj).unwrap());
        return ExitCode::SUCCESS;
    }

    let conn = |c: bool| if c { "CONECTADO" } else { "NO DETECTADO" };
    println!("Estado en vivo del X56 (evdev)");
    println!("------------------------------");
    println!("Stick    : {}", conn(snap.stick_connected));
    println!("Throttle : {}", conn(snap.throttle_connected));
    println!(
        "Modo     : {} - {}",
        snap.active_mode.as_str(),
        snap.active_mode.description()
    );
    println!(
        "SLD      : {}",
        if snap.slider_sld_on { "ON" } else { "OFF" }
    );
    if pressed.is_empty() {
        println!("Botones pulsados: ninguno");
    } else {
        println!("Botones pulsados ({}):", pressed.len());
        for id in pressed {
            let label = all
                .iter()
                .find(|d| &d.id == id)
                .map(|d| d.label)
                .unwrap_or("?");
            println!("  • {id} ({label})");
        }
    }
    if !snap.stick_connected && !snap.throttle_connected {
        eprintln!(
            "Aviso: no se pudo leer ningún nodo /dev/input/event* del X56 (¿desconectado o sin permisos?)."
        );
    }
    ExitCode::SUCCESS
}

/// Divide una lista de teclas separadas por `+` o `,`.
fn parse_keys(input: &str) -> Vec<String> {
    input
        .split(['+', ','])
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(str::to_string)
        .collect()
}

/// Emite un error en JSON (`{"error": "..."}`) por stdout cuando `json` es `true`,
/// o por stderr en modo texto, devolviendo [`ExitCode::FAILURE`].
fn report_cli_error(json: bool, msg: &str) -> ExitCode {
    if json {
        let payload = serde_json::json!({ "error": msg });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload)
                .unwrap_or_else(|_| "{\"error\":\"internal error\"}".to_string())
        );
    } else {
        eprintln!("{msg}");
    }
    ExitCode::FAILURE
}

/// Crea un directorio temporal único para simulaciones `--dry-run` sin tocar archivos reales.
fn unique_dry_run_dir() -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "x56_dry_run_{}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
        seq
    ));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Valida el botón y asigna la celda en el modo indicado para Elite Dangerous.
#[cfg(test)]
fn apply_bind(
    profile: &mut FullProfile,
    mode: ModeSlot,
    button_id: &str,
    keys: Option<Vec<String>>,
    name: Option<String>,
    ed_actions: Vec<String>,
    native: bool,
) -> Result<ButtonDescriptor, String> {
    apply_bind_for_game(
        profile,
        mode,
        button_id,
        keys,
        name,
        GameId::EliteDangerous,
        Vec::new(),
        ed_actions,
        native,
    )
}

/// Valida el botón y asigna la celda en el modo indicado para cualquier simulador;
/// devuelve el descriptor del botón.
///
/// Con `native == true` el botón queda libre para que el simulador lo lea por Interfaz 0
/// (sin teclas ni pasos de macro en ninguno de los modos) y se exige al menos una acción
/// vinculada para el simulador objetivo (ya sea nueva o existente en la celda/modos).
/// En modo teclado se conservan `steps` y `keys` existentes si `keys` es `None` y la celda ya
/// estaba asignada; además se preservan las `game_actions` de otros simuladores.
#[allow(clippy::too_many_arguments)]
fn apply_bind_for_game(
    profile: &mut FullProfile,
    mode: ModeSlot,
    button_id: &str,
    keys: Option<Vec<String>>,
    name: Option<String>,
    target_game: GameId,
    game_actions: Vec<String>,
    ed_actions: Vec<String>,
    native: bool,
) -> Result<ButtonDescriptor, String> {
    let descriptor = all_button_descriptors()
        .into_iter()
        .find(|d| d.id == button_id)
        .ok_or_else(|| {
            format!("botón desconocido '{button_id}' (usa `x56 buttons list` para ver los IDs)")
        })?;

    // Trabaja sobre una copia para que un fallo de validación no deje el perfil a medias.
    let mut programming = profile.programming.clone().unwrap_or_default();
    // Reutiliza la celda previa para conservar `steps` y acciones de otros simuladores.
    let mut cell = programming
        .get_cell(mode, &descriptor.id)
        .cloned()
        .unwrap_or_default();

    if native {
        if keys.as_ref().is_some_and(|k| !k.is_empty()) {
            return Err("no combines --native con --keys".to_string());
        }
        cell.keys.clear();
        cell.steps.clear();
        // Al pasar a modo nativo (global al botón), limpia teclas/macros residuales en los demás modos.
        for other_mode in ModeSlot::ALL {
            if other_mode == mode {
                continue;
            }
            let cells = &mut programming.bindings_for_mut(other_mode).cells;
            let should_remove = if let Some(other_cell) = cells.get_mut(&descriptor.id) {
                other_cell.keys.clear();
                other_cell.steps.clear();
                !other_cell.is_configured()
            } else {
                false
            };
            if should_remove {
                cells.remove(&descriptor.id);
            }
        }
    } else {
        match keys {
            Some(k) => {
                if k.is_empty() {
                    return Err("--keys no contiene ninguna tecla".to_string());
                }
                cell.keys = k;
                cell.steps.clear();
            }
            None => {
                if !cell.is_assigned() {
                    return Err("--keys no contiene ninguna tecla".to_string());
                }
            }
        }
    }

    cell.button_id = descriptor.id.clone();
    if let Some(name) = name {
        cell.name = name;
    } else if cell.name.trim().is_empty() {
        cell.name = descriptor.label.to_string();
    }

    if target_game == GameId::EliteDangerous {
        let mut merged = game_actions;
        merged.extend(ed_actions);
        if !merged.is_empty() {
            cell.set_actions_for_game(GameId::EliteDangerous.slug(), merged);
        }
    } else {
        if !game_actions.is_empty() {
            cell.set_actions_for_game(target_game.slug(), game_actions);
        }
        if !ed_actions.is_empty() {
            cell.set_actions_for_game(GameId::EliteDangerous.slug(), ed_actions);
        }
    }

    programming.set_cell(mode, cell);
    programming.set_binding_mode(
        &descriptor.id,
        if native {
            BindingMode::Joystick
        } else {
            BindingMode::Keyboard
        },
    );

    if native {
        if let Err(err) =
            programming.native_binding_actions_for_game(&descriptor.id, target_game.slug())
        {
            return Err(match err {
                NativeBindingError::WithoutActions { .. } => {
                    "--native requiere al menos una --game-action / --ed-action (ej: --ed-action PrimaryFire)"
                        .to_string()
                }
                other => other.to_string(),
            });
        }
    }

    profile.programming = Some(programming);
    Ok(descriptor)
}

fn handle_buttons_bind(args: ButtonsBindArgs) -> ExitCode {
    let mode: ModeSlot = args.mode.into();

    let mut profile = if args.file.exists() {
        match FullProfile::load_from_file(&args.file) {
            Ok(p) => p,
            Err(err) => {
                eprintln!("Error cargando perfil {}: {}", args.file.display(), err);
                return ExitCode::FAILURE;
            }
        }
    } else {
        let name = args
            .file
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "x56-profile".to_string());
        FullProfile::new(name)
    };

    let target_game = if let Some(ref g) = args.game {
        match parse_game_id(g) {
            Ok(id) => id,
            Err(err) => {
                eprintln!("Error: {err}");
                return ExitCode::FAILURE;
            }
        }
    } else if !args.ed_actions.is_empty() {
        GameId::EliteDangerous
    } else if let Some(tg) = profile.target_game.as_deref().and_then(GameId::from_slug) {
        tg
    } else {
        GameId::EliteDangerous
    };

    let keys = args.keys.as_deref().map(parse_keys);
    // `--keyboard` solo fuerza el comportamiento por defecto; clap impide combinarlo con --native.
    let native = args.native && !args.keyboard;
    let descriptor = match apply_bind_for_game(
        &mut profile,
        mode,
        &args.button,
        keys,
        args.name,
        target_game,
        args.game_actions,
        args.ed_actions,
        native,
    ) {
        Ok(d) => d,
        Err(err) => {
            eprintln!("Error: {err}");
            return ExitCode::FAILURE;
        }
    };

    if let Err(err) = profile.save_to_file(&args.file) {
        eprintln!("Error guardando perfil {}: {}", args.file.display(), err);
        return ExitCode::FAILURE;
    }

    if native {
        let actions = profile
            .programming
            .as_ref()
            .and_then(|p| {
                p.native_binding_actions_for_game(&descriptor.id, target_game.slug())
                    .ok()
            })
            .unwrap_or_default();
        println!(
            "Botón {} ({}) enlazado al joystick ({}) en {}: {}",
            descriptor.label,
            descriptor.id,
            target_game.short_code(),
            mode.as_str(),
            actions.join(", ")
        );
    } else {
        let display = profile
            .programming
            .as_ref()
            .and_then(|p| p.get_cell(mode, &descriptor.id))
            .map(|c| c.keys_display())
            .unwrap_or_default();
        println!(
            "[{}] {} ({}) -> {}",
            mode.as_str(),
            descriptor.id,
            descriptor.label,
            display
        );
    }
    println!("Perfil guardado en {}", args.file.display());
    ExitCode::SUCCESS
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sigint(_signum: i32) {
    STOP.store(true, Ordering::SeqCst);
}

extern "C" {
    fn signal(signum: i32, handler: extern "C" fn(i32)) -> usize;
}

fn install_sigint_handler() {
    const SIGINT: i32 = 2;
    // SAFETY: el manejador solo escribe un `AtomicBool` (async-signal-safe).
    unsafe {
        signal(SIGINT, on_sigint);
    }
}

fn handle_buttons_run(path: &Path) -> ExitCode {
    let profile = match FullProfile::load_from_file(path) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("Error cargando perfil {}: {}", path.display(), err);
            return ExitCode::FAILURE;
        }
    };
    let programming = profile.programming.unwrap_or_else(|| {
        eprintln!("Aviso: el perfil no contiene asignaciones de botones ([programming]).");
        ProgrammingProfile::default()
    });
    let assigned = programming.total_configured_count();

    install_sigint_handler();
    let monitor = ButtonMonitor::new();
    let fallback_stick = profile.stick.as_ref().and_then(|s| s.rgb.clone());
    let fallback_throttle = profile.throttle.as_ref().and_then(|t| t.rgb.clone());
    monitor.set_fallback_rgb(fallback_stick, fallback_throttle);
    monitor.set_profile(programming.clone());
    monitor.set_active(true);

    println!(
        "Perfil '{}' activo: {} asignación(es). Ctrl+C para salir.",
        profile.name, assigned
    );
    if !monitor.uinput_available() {
        eprintln!(
            "Aviso: /dev/uinput no disponible; los eventos se registrarán pero no se emitirán teclas."
        );
    }

    let mode_desc = |m: ModeSlot| -> String {
        let name_str = programming
            .bindings_for(m)
            .name
            .as_deref()
            .map(|n| format!(" ({n})"))
            .unwrap_or_default();
        let rgb_str = programming
            .rgb_for_mode(m, DeviceKind::Stick)
            .map(|c| format!(" [RGB: {c}]"))
            .unwrap_or_default();
        format!("{}: {}{}{}", m.as_str(), m.description(), name_str, rgb_str)
    };

    thread::sleep(Duration::from_millis(60));
    let mut last_mode = monitor.snapshot().active_mode;
    println!("Modo actual: {}", mode_desc(last_mode));

    while !STOP.load(Ordering::SeqCst) {
        let mode = monitor.snapshot().active_mode;
        if mode != last_mode {
            println!("Modo -> {}", mode_desc(mode));
            last_mode = mode;
        }
        for ev in monitor.drain_events() {
            println!(
                "[{}] [{}] {} ({}) -> {} [{}] {}",
                ev.timestamp_hms,
                ev.mode.as_str(),
                ev.button_id,
                ev.button_label,
                ev.command_name,
                ev.keys.join(" + "),
                if ev.uinput_emitted {
                    "uinput: emitido"
                } else {
                    "uinput: NO emitido"
                }
            );
        }
        thread::sleep(Duration::from_millis(20));
    }

    monitor.set_active(false);
    println!("\nDetenido.");
    ExitCode::SUCCESS
}

// ---------------------------------------------------------------------------
// Elite Dangerous (.binds) subcommands
// ---------------------------------------------------------------------------

fn resolve_binds_document(binds_path: Option<&Path>) -> Result<(BindsDocument, String), String> {
    if let Some(path) = binds_path {
        let doc = BindsDocument::load_from_file(path)
            .map_err(|err| format!("Error leyendo {}: {err}", path.display()))?;
        return Ok((doc, path.display().to_string()));
    }

    let installations = detect_bindings_installations();
    for inst in installations {
        if let Some(active) = inst.resolve_active_binds_path() {
            let doc = BindsDocument::load_from_file(&active)
                .map_err(|err| format!("Error leyendo {}: {err}", active.display()))?;
            return Ok((doc, active.display().to_string()));
        }
    }

    let doc = BindsDocument::builtin_template()
        .map_err(|err| format!("Error cargando plantilla integrada: {err}"))?;
    Ok((doc, "builtin:X56DeckComplete.4.2.binds".to_string()))
}

fn handle_elite_detect(json: bool) -> ExitCode {
    let installations = detect_bindings_installations();
    if json {
        let payload: Vec<serde_json::Value> = installations
            .iter()
            .map(|inst| {
                serde_json::json!({
                    "bindings_dir": inst.bindings_dir,
                    "start_preset_path": inst.start_preset_path,
                    "active_presets": inst.active_presets,
                    "active_binds_path": inst.resolve_active_binds_path(),
                    "binds_files": inst.binds_files,
                    "binding_errors_log": inst.binding_errors_log,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "[]".to_string())
        );
        return ExitCode::SUCCESS;
    }

    if installations.is_empty() {
        println!("No se detectaron carpetas Options/Bindings de Elite Dangerous (AppID 359320).");
        println!("Usa X56_ED_BINDINGS_DIR o --bindings-dir para indicar una ruta manual.");
        return ExitCode::SUCCESS;
    }

    for inst in installations {
        println!("Carpeta Bindings : {}", inst.bindings_dir.display());
        if let Some(ref sp) = inst.start_preset_path {
            println!("StartPreset      : {}", sp.display());
        }
        if !inst.active_presets.is_empty() {
            println!("Presets activos  : {}", inst.active_presets.join(", "));
        }
        if let Some(active) = inst.resolve_active_binds_path() {
            println!("Archivo activo   : {}", active.display());
        }
        println!("Archivos .binds  : {}", inst.binds_files.len());
        for f in &inst.binds_files {
            println!(
                "  • {} -> Preset='{}' (v{}.{})",
                f.file_name, f.preset_name, f.major_version, f.minor_version
            );
        }
        if let Some(ref log) = inst.binding_errors_log {
            println!("BindingLoadingErrors.log:\n{log}");
        }
        println!();
    }

    ExitCode::SUCCESS
}

fn handle_elite_audit(profile_path: &Path, binds_path: Option<&Path>, json: bool) -> ExitCode {
    let profile = match FullProfile::load_from_file(profile_path) {
        Ok(p) => p,
        Err(err) => {
            return report_cli_error(
                json,
                &format!("Error cargando perfil {}: {err}", profile_path.display()),
            );
        }
    };
    let (binds, source_desc) = match resolve_binds_document(binds_path) {
        Ok(res) => res,
        Err(err) => return report_cli_error(json, &err),
    };

    let report = audit_profile_against_binds(&profile, &binds);

    if json {
        let payload = serde_json::json!({
            "source": source_desc,
            "clean": report.is_clean(),
            "report": report,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string())
        );
        return if report.is_clean() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }

    println!("Auditoría Elite Dangerous (.binds)");
    println!(
        "  Perfil TOML : {} ({})",
        profile.name,
        profile_path.display()
    );
    println!(
        "  Archivo ED  : {} [Preset='{}', Layout={}]",
        source_desc,
        report.preset_name,
        report.keyboard_layout.as_deref().unwrap_or("desconocido")
    );
    println!(
        "  Cobertura   : {}/{} celdas emparejadas ({} con acciones explícitas)",
        report.matched_cells, report.total_cells_checked, report.explicit_ed_actions_count
    );
    println!(
        "  Hold nativo : {} botones libres en Interfaz 0",
        report.native_hold_buttons.len()
    );
    for h in &report.native_hold_buttons {
        println!("    • {} -> {}", h.button_id, h.ed_actions.join(", "));
    }

    if !report.interface0_conflicts.is_empty() {
        println!(
            "\nCONFLICTOS Interfaz 0 ({}):",
            report.interface0_conflicts.len()
        );
        for c in &report.interface0_conflicts {
            let modes: Vec<&str> = c.modes.iter().map(ModeSlot::as_str).collect();
            println!(
                "  ! {} [modos {}] también está asignado en .binds a: {}",
                c.button_id,
                modes.join(", "),
                c.ed_actions.join(", ")
            );
        }
    }

    if !report.missing_keys.is_empty() {
        println!(
            "\nTECLAS FALTANTES EN .binds ({}):",
            report.missing_keys.len()
        );
        for m in &report.missing_keys {
            let tag = if m.from_macro_step {
                "paso macro"
            } else {
                "celda"
            };
            println!(
                "  ! [{}] {} ({}, {}): tecla '{}' no asignada en .binds",
                m.mode.as_str(),
                m.button_id,
                m.cell_name,
                tag,
                m.keys_display
            );
        }
    }

    if !report.mismatched_ed_actions.is_empty() {
        println!(
            "\nDESAJUSTES ed_actions ({}):",
            report.mismatched_ed_actions.len()
        );
        for mm in &report.mismatched_ed_actions {
            println!(
                "  ! [{}] {} -> {}: TOML='{}' vs .binds='{}'",
                mm.mode.as_str(),
                mm.button_id,
                mm.ed_action,
                mm.toml_keys,
                mm.binds_keys
            );
        }
    }

    if !report.native_binding_errors.is_empty() {
        println!(
            "\nERRORES DE BINDING NATIVO ({}):",
            report.native_binding_errors.len()
        );
        for err in &report.native_binding_errors {
            println!("  ! {err}");
        }
    }

    if report.is_clean() {
        println!("\nEstado: LIMPIO (sin conflictos ni teclas faltantes).");
        ExitCode::SUCCESS
    } else {
        println!("\nEstado: SE DETECTARON PROBLEMAS.");
        ExitCode::FAILURE
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_elite_export(
    profile_path: &Path,
    template_path: Option<&Path>,
    output_path: Option<&Path>,
    install: bool,
    bindings_dir: Option<&Path>,
    preset_name: Option<String>,
    layout: Option<String>,
    keep_conflicts: bool,
    activate: bool,
    no_backup: bool,
    dry_run: bool,
    json: bool,
) -> ExitCode {
    let profile = match FullProfile::load_from_file(profile_path) {
        Ok(p) => p,
        Err(err) => {
            return report_cli_error(
                json,
                &format!("Error cargando perfil {}: {err}", profile_path.display()),
            );
        }
    };
    let (template, template_desc) = match resolve_binds_document(template_path) {
        Ok(res) => res,
        Err(err) => return report_cli_error(json, &err),
    };

    let opts = EliteExportOptions {
        preset_name,
        keyboard_layout: layout,
        strip_conflicting_interface0: !keep_conflicts,
        activate_start_preset: activate,
        create_backup: !no_backup,
    };

    let (doc, mut report) = match export_profile_to_binds(&profile, &template, &opts) {
        Ok(res) => res,
        Err(err) => {
            return report_cli_error(json, &format!("Error exportando .binds: {err}"));
        }
    };

    let written_path = if install || bindings_dir.is_some() {
        let target_dir = if let Some(dir) = bindings_dir {
            dir.to_path_buf()
        } else {
            let detections = detect_bindings_installations();
            let Some(first) = detections.into_iter().next() else {
                return report_cli_error(
                    json,
                    "No se detectó carpeta Options/Bindings; especifica --bindings-dir o --output.",
                );
            };
            first.bindings_dir
        };

        if dry_run {
            let dest = target_dir.join(doc.expected_file_name());
            report.output_path = Some(dest.clone());
            report.start_preset_updated = opts.activate_start_preset;
            dest
        } else {
            match install_binds_to_dir(&doc, &target_dir, &opts, &mut report) {
                Ok(p) => p,
                Err(err) => {
                    return report_cli_error(
                        json,
                        &format!("Error instalando .binds en {}: {err}", target_dir.display()),
                    );
                }
            }
        }
    } else {
        let dest = output_path
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(doc.expected_file_name()));
        if !dry_run {
            if let Err(err) = std::fs::write(&dest, doc.to_xml()) {
                return report_cli_error(
                    json,
                    &format!("Error escribiendo {}: {err}", dest.display()),
                );
            }
        }
        report.output_path = Some(dest.clone());
        dest
    };

    if json {
        let payload = serde_json::json!({
            "template": template_desc,
            "dry_run": dry_run,
            "report": report,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string())
        );
        return ExitCode::SUCCESS;
    }

    if dry_run {
        println!("Simulación de exportación Elite Dangerous (.binds) [DRY-RUN]");
    } else {
        println!("Exportación Elite Dangerous (.binds) completada");
    }
    println!("  Plantilla        : {template_desc}");
    println!("  Preset XML       : {}", report.preset_name);
    println!(
        "  Archivo {} : {}",
        if dry_run { "destino " } else { "generado" },
        written_path.display()
    );
    if let Some(ref bak) = report.backup_path {
        println!("  Respaldo .binds  : {}", bak.display());
    }
    if report.start_preset_updated {
        println!(
            "  StartPreset      : {} '{}'",
            if dry_run {
                "Se activaría"
            } else {
                "Actualizado a"
            },
            report.preset_name
        );
    }
    if let Some(ref sp_bak) = report.start_preset_backup {
        println!("  Respaldo StartPr.: {}", sp_bak.display());
    }

    let mut total_actions = report.actions_updated.clone();
    for act in &report.native_actions_updated {
        if !total_actions.contains(act) {
            total_actions.push(act.clone());
        }
    }
    println!(
        "  Acciones parched : {} ({})",
        total_actions.len(),
        if total_actions.is_empty() {
            "ninguna".to_string()
        } else {
            total_actions.join(", ")
        }
    );
    println!(
        "  Botones nativos  : {} ({})",
        report.native_buttons.len(),
        if report.native_buttons.is_empty() {
            "ninguno".to_string()
        } else {
            report.native_buttons.join(", ")
        }
    );
    println!(
        "  Acciones nativas : {} ({})",
        report.native_actions_updated.len(),
        if report.native_actions_updated.is_empty() {
            "ninguna".to_string()
        } else {
            report.native_actions_updated.join(", ")
        }
    );
    println!("  Conflictos limp. : {}", report.conflicts_stripped.len());
    if !report.unlinked_cells.is_empty() {
        let unlinked: Vec<String> = report
            .unlinked_cells
            .iter()
            .map(|(m, b)| format!("[{}] {}", m.as_str(), b))
            .collect();
        println!(
            "  Celdas sin link  : {} ({})",
            report.unlinked_cells.len(),
            unlinked.join(", ")
        );
    }

    ExitCode::SUCCESS
}

#[allow(clippy::too_many_arguments)]
fn handle_elite_import(
    profile_path: &Path,
    binds_path: Option<&Path>,
    output_path: Option<&Path>,
    mode: Option<CliModeSlot>,
    link_only: bool,
    sync_keys: bool,
    overwrite: bool,
    dry_run: bool,
    json: bool,
) -> ExitCode {
    let mut profile = if profile_path.exists() {
        match FullProfile::load_from_file(profile_path) {
            Ok(p) => p,
            Err(err) => {
                return report_cli_error(
                    json,
                    &format!("Error cargando perfil {}: {err}", profile_path.display()),
                );
            }
        }
    } else if mode.is_some() && !link_only {
        let name = profile_path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Elite Dangerous".to_string());
        FullProfile::new(name)
    } else {
        return report_cli_error(
            json,
            &format!(
                "El perfil {} no existe (especifica --mode para crear uno nuevo al importar).",
                profile_path.display()
            ),
        );
    };

    let (binds, source_desc) = match resolve_binds_document(binds_path) {
        Ok(res) => res,
        Err(err) => return report_cli_error(json, &err),
    };

    let strategy = match (link_only, mode) {
        (true, _) | (false, None) => ImportMode::LinkExisting {
            sync_keys_from_binds: sync_keys,
        },
        (false, Some(m)) => ImportMode::ImportToMode {
            target_mode: m.into(),
            overwrite,
        },
    };

    let report = match import_binds_into_profile(&mut profile, &binds, strategy) {
        Ok(r) => r,
        Err(err) => {
            return report_cli_error(json, &format!("Error importando desde .binds: {err}"));
        }
    };
    if profile.target_game.is_none() {
        profile.target_game = Some(GameId::EliteDangerous.slug().to_string());
    }

    let dest = output_path.unwrap_or(profile_path);
    if !dry_run {
        if let Err(err) = profile.save_to_file(dest) {
            return report_cli_error(
                json,
                &format!("Error guardando perfil {}: {err}", dest.display()),
            );
        }
    }

    if json {
        let payload = serde_json::json!({
            "source": source_desc,
            "output": dest,
            "dry_run": dry_run,
            "report": report,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string())
        );
        return ExitCode::SUCCESS;
    }

    if dry_run {
        println!("Simulación de importación / vinculación Elite Dangerous [DRY-RUN]");
        println!("  Perfil destino       : {} (no guardado)", dest.display());
    } else {
        println!("Importación / vinculación Elite Dangerous completada");
        println!("  Perfil guardado      : {}", dest.display());
    }
    println!("  Origen .binds        : {source_desc}");
    println!("  Celdas vinculadas    : {}", report.cells_linked);
    println!("  Teclas sincronizadas : {}", report.cells_keys_synced);
    println!("  Celdas importadas    : {}", report.cells_imported);
    println!("  Celdas omitidas      : {}", report.cells_skipped);
    println!(
        "  Hold nativos intact. : {}",
        report.native_holds_preserved.len()
    );

    ExitCode::SUCCESS
}

fn resolve_elite_hud_target_path(
    graphics_dir: Option<&Path>,
    output: Option<&Path>,
) -> Result<(PathBuf, bool), String> {
    if let Some(out) = output {
        return Ok((out.to_path_buf(), detect_edhm_installed()));
    }
    if let Some(dir) = graphics_dir {
        let edhm = detect_edhm_installed();
        return Ok((dir.join(GRAPHICS_OVERRIDE_FILE_NAME), edhm));
    }
    let installations = detect_graphics_installations();
    let Some(first) = installations.into_iter().next() else {
        return Err(
            "No se detectó carpeta Options/Graphics; especifica --graphics-dir o --output."
                .to_string(),
        );
    };
    Ok((first.override_path, first.edhm_detected))
}

fn handle_elite_hud_show(graphics_dir: Option<&Path>, json: bool) -> ExitCode {
    let installations: Vec<EliteGraphicsInstallation> = if let Some(dir) = graphics_dir {
        vec![inspect_graphics_dir(dir, "Manual", detect_edhm_installed())]
    } else {
        detect_graphics_installations()
    };

    if json {
        let payload: Vec<serde_json::Value> = installations
            .iter()
            .map(|inst| {
                let active_matrix = inst.current_matrix.unwrap_or_default();
                let preset_id = active_matrix.matching_preset().map(|p| p.id);
                serde_json::json!({
                    "graphics_dir": inst.graphics_dir,
                    "override_path": inst.override_path,
                    "runtime_tag": inst.runtime_tag,
                    "override_exists": inst.override_exists,
                    "current_matrix": inst.current_matrix,
                    "effective_matrix": active_matrix,
                    "matching_preset": preset_id,
                    "primary_hud_hex": format_rgb_hex(active_matrix.primary_hud_color()),
                    "edhm_detected": inst.edhm_detected,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "[]".to_string())
        );
        return ExitCode::SUCCESS;
    }

    if installations.is_empty() {
        println!("No se detectaron carpetas Options/Graphics de Elite Dangerous (AppID 359320).");
        println!("Usa --graphics-dir o X56_ED_GRAPHICS_DIR para indicar una ruta manual.");
        return ExitCode::SUCCESS;
    }

    for inst in installations {
        println!(
            "Carpeta Graphics : {} ({})",
            inst.graphics_dir.display(),
            inst.runtime_tag
        );
        println!(
            "Archivo override : {} [{}]",
            inst.override_path.display(),
            if inst.override_exists {
                "existe"
            } else {
                "no creado aún"
            }
        );
        let eff = inst.current_matrix.unwrap_or_default();
        println!("Matriz activa    : {eff}");
        if let Some(preset) = eff.matching_preset() {
            println!(
                "Preajuste        : {} ({}) [{}]",
                preset.name,
                preset.id,
                if preset.portrait_safe {
                    "apto para retratos"
                } else {
                    "tiñe retratos NPC"
                }
            );
        }
        println!(
            "Color HUD dom.   : {}",
            format_rgb_hex(eff.primary_hud_color())
        );
        if inst.edhm_detected {
            println!(
                "AVISO            : d3d11.dll (EDHM) detectado en la instalación; puede anular el XML."
            );
        }
        println!();
    }

    ExitCode::SUCCESS
}

fn handle_elite_hud_presets(json: bool) -> ExitCode {
    if json {
        let payload: Vec<serde_json::Value> = ELITE_HUD_PRESETS
            .iter()
            .map(|p| {
                serde_json::json!({
                    "id": p.id,
                    "name": p.name,
                    "portrait_safe": p.portrait_safe,
                    "primary_hud_hex": format_rgb_hex(p.matrix.primary_hud_color()),
                    "matrix": p.matrix,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "[]".to_string())
        );
        return ExitCode::SUCCESS;
    }

    println!("Preajustes curados de matriz HUD para Elite Dangerous:");
    for p in ELITE_HUD_PRESETS {
        let portrait = if p.portrait_safe {
            "retratos OK"
        } else {
            "tiñe retratos"
        };
        println!(
            "  • {:<18} {:<22} {}  [{portrait}]  {}",
            p.id,
            p.name,
            format_rgb_hex(p.matrix.primary_hud_color()),
            p.matrix
        );
    }

    ExitCode::SUCCESS
}

#[allow(clippy::too_many_arguments)]
fn handle_elite_hud_set(
    preset: Option<&str>,
    matrix_arg: Option<&str>,
    from_rgb: Option<&str>,
    graphics_dir: Option<&Path>,
    output: Option<&Path>,
    sync_leds: bool,
    no_backup: bool,
    dry_run: bool,
    json: bool,
) -> ExitCode {
    let matrix = if let Some(preset_query) = preset {
        let Some(found) = find_hud_preset(preset_query) else {
            return report_cli_error(
                json,
                &format!(
                    "Preajuste HUD desconocido '{preset_query}'. Usa `x56 elite hud presets` para ver los disponibles."
                ),
            );
        };
        found.matrix
    } else if let Some(raw_matrix) = matrix_arg {
        match EliteHudMatrix::parse_flat(raw_matrix) {
            Ok(m) => m,
            Err(err) => return report_cli_error(json, &format!("Matriz HUD inválida: {err}")),
        }
    } else if let Some(color_str) = from_rgb {
        let color = match parse_color(color_str) {
            Ok(c) => c,
            Err(err) => return report_cli_error(json, &format!("Color inválido: {err}")),
        };
        EliteHudMatrix::from_led_color(color)
    } else {
        return report_cli_error(json, "Debe indicar --preset, --matrix o --from-rgb.");
    };

    let (target_path, edhm_detected) = match resolve_elite_hud_target_path(graphics_dir, output) {
        Ok(res) => res,
        Err(err) => return report_cli_error(json, &err),
    };

    let primary_color = matrix.primary_hud_color();
    let primary_hex = format_rgb_hex(primary_color);

    let (backup_path, xml_preview) = if dry_run {
        let existing = std::fs::read_to_string(&target_path).ok();
        let preview = match patch_hud_override_xml(existing.as_deref(), matrix) {
            Ok(x) => x,
            Err(err) => return report_cli_error(json, &format!("Error generando XML HUD: {err}")),
        };
        (None, Some(preview))
    } else {
        match write_hud_override(&target_path, matrix, !no_backup) {
            Ok(rep) => (rep.backup_path, None),
            Err(err) => {
                return report_cli_error(
                    json,
                    &format!("Error escribiendo {}: {err}", target_path.display()),
                );
            }
        }
    };

    let mut leds_synced_count = 0usize;
    let mut led_warning: Option<String> = None;
    if sync_leds && !dry_run {
        match X56Manager::set_rgb(TargetDevice::All, primary_color) {
            Ok(0) => {
                led_warning = Some(
                    "No se detectaron dispositivos X56 conectados para sincronizar LEDs.".into(),
                );
            }
            Ok(n) => leds_synced_count = n,
            Err(err) => {
                led_warning = Some(format!("No se pudo sincronizar LEDs X56: {err}"));
            }
        }
    }

    if json {
        let payload = serde_json::json!({
            "dry_run": dry_run,
            "override_path": target_path,
            "backup_path": backup_path,
            "matrix": matrix,
            "primary_hud_hex": primary_hex,
            "edhm_detected": edhm_detected,
            "sync_leds_requested": sync_leds,
            "leds_synced_devices": leds_synced_count,
            "led_warning": led_warning,
            "xml_preview": xml_preview,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string())
        );
        return ExitCode::SUCCESS;
    }

    if dry_run {
        println!("Simulación de color HUD Elite Dangerous [DRY-RUN]");
    } else {
        println!("Color HUD de Elite Dangerous guardado");
    }
    println!("  Archivo XML    : {}", target_path.display());
    if let Some(ref bak) = backup_path {
        println!("  Respaldo .bak  : {}", bak.display());
    }
    println!("  Matriz         : {matrix}");
    println!("  Color HUD dom. : {primary_hex}");
    if let Some(p) = matrix.matching_preset() {
        println!("  Preajuste      : {} ({})", p.name, p.id);
    }
    if sync_leds {
        if dry_run {
            println!("  LEDs X56       : se sincronizarían a {primary_hex}");
        } else if leds_synced_count > 0 {
            println!(
                "  LEDs X56       : sincronizados a {primary_hex} ({leds_synced_count} disp.)"
            );
        } else if let Some(ref warn) = led_warning {
            eprintln!("AVISO: {warn}");
        }
    }
    if edhm_detected {
        println!("  AVISO          : d3d11.dll (EDHM) detectado; puede anular el XML.");
    }
    println!("  Nota           : Reinicia Elite Dangerous para ver el cambio en cabina.");

    ExitCode::SUCCESS
}

fn handle_elite_hud_reset(
    graphics_dir: Option<&Path>,
    no_backup: bool,
    dry_run: bool,
    json: bool,
) -> ExitCode {
    let (target_path, edhm_detected) = match resolve_elite_hud_target_path(graphics_dir, None) {
        Ok(res) => res,
        Err(err) => return report_cli_error(json, &err),
    };

    let matrix = EliteHudMatrix::default();
    let backup_path = if dry_run {
        let existing = std::fs::read_to_string(&target_path).ok();
        if let Err(err) = patch_hud_override_xml(existing.as_deref(), matrix) {
            return report_cli_error(json, &format!("Error generando XML HUD: {err}"));
        }
        None
    } else {
        match reset_hud_override(&target_path, !no_backup) {
            Ok(rep) => rep.backup_path,
            Err(err) => {
                return report_cli_error(
                    json,
                    &format!("Error restaurando {}: {err}", target_path.display()),
                );
            }
        }
    };

    if json {
        let payload = serde_json::json!({
            "dry_run": dry_run,
            "override_path": target_path,
            "backup_path": backup_path,
            "matrix": matrix,
            "primary_hud_hex": format_rgb_hex(matrix.primary_hud_color()),
            "edhm_detected": edhm_detected,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string())
        );
        return ExitCode::SUCCESS;
    }

    if dry_run {
        println!("Simulación de restauración HUD Elite Dangerous [DRY-RUN]");
    } else {
        println!("Color HUD original de Elite Dangerous restaurado");
    }
    println!("  Archivo XML : {}", target_path.display());
    if let Some(ref bak) = backup_path {
        println!("  Respaldo    : {}", bak.display());
    }
    println!("  Matriz      : {matrix}");

    ExitCode::SUCCESS
}

// ---------------------------------------------------------------------------
// Multi-simulator (`x56 game ...`) subcommands
// ---------------------------------------------------------------------------

fn parse_game_id(slug: &str) -> Result<GameId, String> {
    GameId::from_slug(slug).ok_or_else(|| {
        let valid: Vec<&str> = GameId::ALL.into_iter().map(|g| g.slug()).collect();
        format!(
            "simulador desconocido '{slug}'. Disponibles: {}",
            valid.join(", ")
        )
    })
}

fn handle_game_list(json: bool) -> ExitCode {
    let descs = all_game_descriptors();
    if json {
        let rows: Vec<serde_json::Value> = descs
            .iter()
            .map(|d| {
                let detected_count = if d.capabilities.implemented {
                    adapter_for(d.id).detect().len()
                } else {
                    0
                };
                serde_json::json!({
                    "slug": d.slug,
                    "short_code": d.short_code,
                    "name": d.name,
                    "native_format": d.native_format,
                    "platform_hint": d.platform_hint,
                    "status": if d.capabilities.implemented { "ready" } else { "coming_soon" },
                    "detected_installations": detected_count,
                    "capabilities": d.capabilities,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&rows).unwrap_or_else(|_| "[]".to_string())
        );
        return ExitCode::SUCCESS;
    }

    println!("Simuladores en x56linux:");
    println!("------------------------");
    for d in descs {
        let status = if d.capabilities.implemented {
            let n = adapter_for(d.id).detect().len();
            if n > 0 {
                format!("LISTO ({n} detectada)")
            } else {
                "LISTO (manual)".to_string()
            }
        } else {
            "PRÓXIMAMENTE".to_string()
        };
        println!(
            "• {:<16} [{}] {:<20} {:<26} -> {}",
            d.slug, d.short_code, d.name, d.native_format, status
        );
    }
    ExitCode::SUCCESS
}

fn handle_game_detect(game_slug: Option<&str>, json: bool) -> ExitCode {
    let targets: Vec<GameId> = match game_slug {
        Some(s) => match parse_game_id(s) {
            Ok(g) => vec![g],
            Err(err) => return report_cli_error(json, &format!("Error: {err}")),
        },
        None => GameId::ALL
            .into_iter()
            .filter(|g| adapter_for(*g).descriptor().capabilities.implemented)
            .collect(),
    };

    let mut all_found = Vec::new();
    for g in targets {
        let adapter = adapter_for(g);
        if !adapter.descriptor().capabilities.implemented {
            if game_slug.is_some() && !json {
                eprintln!(
                    "Aviso: el adaptador de '{}' aún está marcado como Próximamente.",
                    g.display_name()
                );
            }
            continue;
        }
        all_found.extend(adapter.detect());
    }

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&all_found).unwrap_or_else(|_| "[]".to_string())
        );
        return ExitCode::SUCCESS;
    }

    if all_found.is_empty() {
        println!("No se detectaron instalaciones automáticas para los simuladores seleccionados.");
        return ExitCode::SUCCESS;
    }

    for inst in all_found {
        println!(
            "Simulador : {} [{}]",
            inst.game.display_name(),
            inst.runtime_tag
        );
        println!("Carpeta   : {}", inst.config_dir.display());
        if let Some(ref active) = inst.active_file {
            println!("Activo    : {}", active.display());
        }
        println!("Archivos  : {}", inst.files.len());
        for f in &inst.files {
            println!(
                "  • {} -> {} {}",
                f.file_name,
                f.label,
                if f.is_active { "[activo]" } else { "" }
            );
        }
        for w in &inst.warnings {
            println!("  Aviso: {w}");
        }
        println!();
    }
    ExitCode::SUCCESS
}

fn handle_game_audit(
    game_slug: &str,
    profile_path: &Path,
    file_path: Option<&Path>,
    sub_target: Option<&str>,
    json: bool,
) -> ExitCode {
    let game = match parse_game_id(game_slug) {
        Ok(g) => g,
        Err(err) => return report_cli_error(json, &format!("Error: {err}")),
    };
    let profile = match FullProfile::load_from_file(profile_path) {
        Ok(p) => p,
        Err(err) => {
            return report_cli_error(
                json,
                &format!("Error cargando perfil {}: {err}", profile_path.display()),
            );
        }
    };
    let adapter = adapter_for(game);
    let report = match adapter.audit_with_sub_target(&profile, file_path, sub_target) {
        Ok(r) => r,
        Err(err) => {
            return report_cli_error(
                json,
                &format!("Error auditando {}: {err}", game.display_name()),
            );
        }
    };

    if json {
        let payload = serde_json::json!({
            "clean": report.is_clean(),
            "report": report,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string())
        );
        return if report.is_clean() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }

    println!("Auditoría {} ({})", game.display_name(), report.preset_name);
    println!(
        "  Perfil TOML : {} ({})",
        profile.name,
        profile_path.display()
    );
    if let Some(ref layout) = report.keyboard_layout {
        println!("  Layout      : {layout}");
    }
    if let Some(sub) = sub_target {
        println!("  Sub-objetivo: {sub}");
    }
    println!(
        "  Cobertura   : {}/{} celdas emparejadas ({} con acciones explícitas)",
        report.matched_cells, report.total_cells_checked, report.explicit_actions_count
    );
    println!(
        "  Hold nativo : {} botones libres en Interfaz 0",
        report.native_hold_buttons.len()
    );
    for h in &report.native_hold_buttons {
        println!("    • {} -> {}", h.button_id, h.actions.join(", "));
    }

    if !report.interface0_conflicts.is_empty() {
        println!(
            "\nCONFLICTOS Interfaz 0 ({}):",
            report.interface0_conflicts.len()
        );
        for c in &report.interface0_conflicts {
            let modes: Vec<&str> = c.modes.iter().map(ModeSlot::as_str).collect();
            println!(
                "  ! {} [modos {}] también está asignado en el simulador a: {}",
                c.button_id,
                modes.join(", "),
                c.actions.join(", ")
            );
        }
    }

    if !report.missing_keys.is_empty() {
        println!("\nTECLAS FALTANTES ({}):", report.missing_keys.len());
        for m in &report.missing_keys {
            let tag = if m.from_macro_step {
                "paso macro"
            } else {
                "celda"
            };
            println!(
                "  ! [{}] {} ({}, {}): tecla '{}' no asignada en el simulador",
                m.mode.as_str(),
                m.button_id,
                m.cell_name,
                tag,
                m.keys_display
            );
        }
    }

    if !report.mismatched_actions.is_empty() {
        println!("\nDESAJUSTES ({}):", report.mismatched_actions.len());
        for mm in &report.mismatched_actions {
            println!(
                "  ! [{}] {} -> {}: TOML='{}' vs simulador='{}'",
                mm.mode.as_str(),
                mm.button_id,
                mm.action,
                mm.toml_keys,
                mm.game_keys
            );
        }
    }

    if !report.native_binding_errors.is_empty() {
        println!(
            "\nERRORES DE BINDING NATIVO ({}):",
            report.native_binding_errors.len()
        );
        for err in &report.native_binding_errors {
            println!("  ! {err}");
        }
    }

    if report.is_clean() {
        println!("\nEstado: LIMPIO (sin conflictos ni teclas faltantes).");
        ExitCode::SUCCESS
    } else {
        println!("\nEstado: SE DETECTARON PROBLEMAS.");
        ExitCode::FAILURE
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_game_import(
    game_slug: &str,
    profile_path: &Path,
    file_path: Option<&Path>,
    output_path: Option<&Path>,
    mode: Option<CliModeSlot>,
    link_only: bool,
    sync_keys: bool,
    overwrite: bool,
    sub_target: Option<String>,
    dry_run: bool,
    json: bool,
) -> ExitCode {
    let game = match parse_game_id(game_slug) {
        Ok(g) => g,
        Err(err) => return report_cli_error(json, &format!("Error: {err}")),
    };
    let mut profile = if profile_path.exists() {
        match FullProfile::load_from_file(profile_path) {
            Ok(p) => p,
            Err(err) => {
                return report_cli_error(
                    json,
                    &format!("Error cargando perfil {}: {err}", profile_path.display()),
                );
            }
        }
    } else if mode.is_some() && !link_only {
        let name = profile_path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| game.display_name().to_string());
        FullProfile::new(name)
    } else {
        return report_cli_error(
            json,
            &format!(
                "El perfil {} no existe (especifica --mode para crear uno nuevo).",
                profile_path.display()
            ),
        );
    };

    let strategy = match (link_only, mode) {
        (true, _) | (false, None) => ImportMode::LinkExisting {
            sync_keys_from_binds: sync_keys,
        },
        (false, Some(m)) => ImportMode::ImportToMode {
            target_mode: m.into(),
            overwrite,
        },
    };
    let adapter = adapter_for(game);
    let report = match adapter.import(
        &mut profile,
        file_path,
        &GameImportOptions {
            mode: strategy,
            sub_target,
        },
    ) {
        Ok(r) => r,
        Err(err) => {
            return report_cli_error(
                json,
                &format!("Error importando {}: {err}", game.display_name()),
            );
        }
    };

    let dest = output_path.unwrap_or(profile_path);
    if !dry_run {
        if let Err(err) = profile.save_to_file(dest) {
            return report_cli_error(json, &format!("Error guardando {}: {err}", dest.display()));
        }
    }

    if json {
        let val = if dry_run {
            let mut obj = serde_json::to_value(&report).unwrap_or_else(|_| serde_json::json!({}));
            if let Some(map) = obj.as_object_mut() {
                map.insert("dry_run".to_string(), serde_json::Value::Bool(true));
                map.insert(
                    "output".to_string(),
                    serde_json::Value::String(dest.display().to_string()),
                );
            }
            obj
        } else {
            serde_json::to_value(&report).unwrap_or_else(|_| serde_json::json!({}))
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&val).unwrap_or_else(|_| "{}".to_string())
        );
    } else {
        if dry_run {
            println!(
                "Simulación de importación {} [DRY-RUN] -> {} (no guardado)",
                game.display_name(),
                dest.display()
            );
        } else {
            println!(
                "Importación {} completada -> {}",
                game.display_name(),
                dest.display()
            );
        }
        println!(
            "  vinculadas: {}, sincronizadas: {}, importadas: {}, omitidas: {}, hold nativos: {}",
            report.cells_linked,
            report.cells_keys_synced,
            report.cells_imported,
            report.cells_skipped,
            report.native_holds_preserved.len()
        );
    }
    ExitCode::SUCCESS
}

#[allow(clippy::too_many_arguments)]
fn handle_game_export(
    game_slug: &str,
    profile_path: &Path,
    template_path: Option<&Path>,
    output_path: Option<&Path>,
    install: bool,
    dir: Option<&Path>,
    preset_name: Option<String>,
    layout: Option<String>,
    sub_target: Option<String>,
    keep_conflicts: bool,
    activate: bool,
    no_backup: bool,
    dry_run: bool,
    json: bool,
) -> ExitCode {
    let game = match parse_game_id(game_slug) {
        Ok(g) => g,
        Err(err) => return report_cli_error(json, &format!("Error: {err}")),
    };
    let profile = match FullProfile::load_from_file(profile_path) {
        Ok(p) => p,
        Err(err) => {
            return report_cli_error(
                json,
                &format!("Error cargando perfil {}: {err}", profile_path.display()),
            );
        }
    };
    let adapter = adapter_for(game);
    let opts = GameExportOptions {
        preset_name,
        keyboard_layout: layout,
        sub_target,
        strip_conflicting_interface0: !keep_conflicts,
        activate_preset: activate,
        create_backup: !no_backup,
    };

    let preset_hint = opts.preset_name.as_deref().unwrap_or("");
    let report = if dry_run {
        let intended_output = if install || dir.is_some() {
            let target_dir = if let Some(d) = dir {
                d.to_path_buf()
            } else {
                match adapter.detect().into_iter().next() {
                    Some(inst) => inst.config_dir,
                    None => {
                        return report_cli_error(
                            json,
                            &format!(
                                "Error exportando {}: {}",
                                game.display_name(),
                                x56_core::GameError::ConfigDirNotFound(game)
                            ),
                        );
                    }
                }
            };
            target_dir.join(adapter.default_export_file_name(preset_hint))
        } else {
            output_path
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from(adapter.default_export_file_name(preset_hint)))
        };

        let temp_dir = unique_dry_run_dir();
        let preview_file = temp_dir.join(adapter.default_export_file_name(preset_hint));
        let dry_opts = GameExportOptions {
            create_backup: false,
            activate_preset: false,
            ..opts.clone()
        };
        let res = adapter.export_to_file(&profile, template_path, &preview_file, &dry_opts);
        let _ = std::fs::remove_dir_all(&temp_dir);
        res.map(|mut rep| {
            rep.output_path = Some(intended_output);
            rep.backup_path = None;
            rep.preset_activated = opts.activate_preset;
            rep.preset_backup = None;
            rep
        })
    } else if install || dir.is_some() {
        adapter.inject(&profile, template_path, dir, &opts)
    } else {
        let dest = output_path
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(adapter.default_export_file_name(preset_hint)));
        adapter.export_to_file(&profile, template_path, &dest, &opts)
    };

    match report {
        Ok(rep) => {
            if json {
                let val = if dry_run {
                    let mut obj =
                        serde_json::to_value(&rep).unwrap_or_else(|_| serde_json::json!({}));
                    if let Some(map) = obj.as_object_mut() {
                        map.insert("dry_run".to_string(), serde_json::Value::Bool(true));
                    }
                    obj
                } else {
                    serde_json::to_value(&rep).unwrap_or_else(|_| serde_json::json!({}))
                };
                println!(
                    "{}",
                    serde_json::to_string_pretty(&val).unwrap_or_else(|_| "{}".to_string())
                );
            } else {
                if dry_run {
                    println!(
                        "Simulación de exportación {} [DRY-RUN]",
                        game.display_name()
                    );
                } else {
                    println!("Exportación {} completada", game.display_name());
                }
                println!("  Preset           : {}", rep.preset_name);
                println!(
                    "  Archivo {} : {}",
                    if dry_run { "destino " } else { "generado" },
                    rep.output_path
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "-".to_string())
                );
                if let Some(ref bak) = rep.backup_path {
                    println!("  Respaldo         : {}", bak.display());
                }
                if rep.preset_activated {
                    println!(
                        "  Preset activado  : {}",
                        if dry_run { "Sí (simulado)" } else { "Sí" }
                    );
                }
                if let Some(ref pbak) = rep.preset_backup {
                    println!("  Respaldo preset  : {}", pbak.display());
                }
                println!(
                    "  Acciones         : {} ({})",
                    rep.actions_updated.len(),
                    if rep.actions_updated.is_empty() {
                        "ninguna".to_string()
                    } else {
                        rep.actions_updated.join(", ")
                    }
                );
                println!(
                    "  Botones nativos  : {} ({})",
                    rep.native_buttons.len(),
                    if rep.native_buttons.is_empty() {
                        "ninguno".to_string()
                    } else {
                        rep.native_buttons.join(", ")
                    }
                );
                println!(
                    "  Acciones nativas : {} ({})",
                    rep.native_actions_updated.len(),
                    if rep.native_actions_updated.is_empty() {
                        "ninguna".to_string()
                    } else {
                        rep.native_actions_updated.join(", ")
                    }
                );
                println!("  Conflictos limp. : {}", rep.conflicts_stripped.len());
                if !rep.unlinked_cells.is_empty() {
                    let unlinked: Vec<String> = rep
                        .unlinked_cells
                        .iter()
                        .map(|(m, b)| format!("[{}] {}", m.as_str(), b))
                        .collect();
                    println!(
                        "  Celdas sin link  : {} ({})",
                        rep.unlinked_cells.len(),
                        unlinked.join(", ")
                    );
                }
            }
            ExitCode::SUCCESS
        }
        Err(err) => report_cli_error(
            json,
            &format!("Error exportando {}: {err}", game.display_name()),
        ),
    }
}

/// Exporta el reporte de asignaciones del perfil en el formato indicado.
fn handle_report(args: ReportArgs) -> ExitCode {
    let profile = match FullProfile::load_from_file(&args.profile) {
        Ok(p) => p,
        Err(err) => {
            return report_cli_error(
                args.json,
                &format!("Error cargando perfil {}: {err}", args.profile.display()),
            );
        }
    };

    let game = match args.game.as_deref() {
        Some(slug) => match parse_game_id(slug) {
            Ok(g) => g,
            Err(err) => return report_cli_error(args.json, &format!("Error: {err}")),
        },
        None => profile
            .target_game
            .as_deref()
            .and_then(GameId::from_slug)
            .unwrap_or(GameId::EliteDangerous),
    };

    let opts = ReportOptions {
        game,
        language: args.language.into(),
        mode: args.mode.map(Into::into),
        button_labels: args.button_labels.into(),
    };
    let format: ReportFormat = args.format.into();

    match x56_report::export_report(&profile, &opts, format, &args.output) {
        Ok(report) => {
            if args.json {
                let files: Vec<String> = report
                    .files
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect();
                let payload = serde_json::json!({
                    "format": match format {
                        ReportFormat::Pdf => "pdf",
                        ReportFormat::Png => "png",
                        ReportFormat::Svg => "svg",
                    },
                    "pages": report.pages,
                    "files": files,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload)
                        .unwrap_or_else(|_| "{\"pages\":0,\"files\":[]}".to_string())
                );
            } else {
                println!("Reporte exportado: {} página(s).", report.pages);
                for file in &report.files {
                    println!("  • {}", file.display());
                }
            }
            ExitCode::SUCCESS
        }
        Err(err) => report_cli_error(args.json, &format!("Error generando reporte: {err}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_buttons_subcommands() {
        assert!(
            Cli::try_parse_from(["x56", "buttons", "list", "--device", "stick", "--json"]).is_ok()
        );
        assert!(Cli::try_parse_from(["x56", "buttons", "status", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["x56", "buttons", "run", "p.toml"]).is_ok());
        assert!(Cli::try_parse_from([
            "x56",
            "buttons",
            "bind",
            "--file",
            "p.toml",
            "--mode",
            "m2",
            "--button",
            "stick_trigger",
            "--keys",
            "Ctrl+F",
            "--name",
            "Fuego",
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "x56", "buttons", "bind", "--file", "p.toml", "--mode", "m9", "--button", "x",
            "--keys", "A",
        ])
        .is_err());
    }

    #[test]
    fn keys_split_on_plus_and_comma() {
        assert_eq!(parse_keys("Ctrl+Shift, F5"), ["Ctrl", "Shift", "F5"]);
        assert_eq!(parse_keys(" A "), ["A"]);
        assert!(parse_keys("+ , ").is_empty());
    }

    #[test]
    fn parses_elite_subcommands() {
        assert!(Cli::try_parse_from(["x56", "elite", "detect", "--json"]).is_ok());
        assert!(Cli::try_parse_from([
            "x56",
            "elite",
            "audit",
            "--profile",
            "p.toml",
            "--binds",
            "b.binds",
            "--json"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "x56",
            "elite",
            "export",
            "--profile",
            "p.toml",
            "--install",
            "--activate",
            "--preset-name",
            "MyPreset",
            "--dry-run"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "x56",
            "elite",
            "export",
            "--profile",
            "p.toml",
            "--bindings-dir",
            "/tmp/ed",
            "--activate"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "x56",
            "elite",
            "export",
            "--profile",
            "p.toml",
            "--install",
            "--bindings-dir",
            "/tmp/ed",
            "--activate"
        ])
        .is_ok());
        // Conflictos y requisitos de `elite export`.
        assert!(Cli::try_parse_from([
            "x56",
            "elite",
            "export",
            "--profile",
            "p.toml",
            "--output",
            "out.binds",
            "--install"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "x56",
            "elite",
            "export",
            "--profile",
            "p.toml",
            "--output",
            "out.binds",
            "--bindings-dir",
            "/tmp/ed"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "x56",
            "elite",
            "export",
            "--profile",
            "p.toml",
            "--activate"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "x56",
            "elite",
            "import",
            "--profile",
            "p.toml",
            "--link-only",
            "--sync-keys",
            "--dry-run"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "x56",
            "elite",
            "import",
            "--profile",
            "p.toml",
            "--link-only",
            "--mode",
            "m1"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "x56",
            "buttons",
            "bind",
            "--file",
            "p.toml",
            "--mode",
            "m1",
            "--button",
            "thr_sw_3",
            "--keys",
            "L",
            "--ed-action",
            "LandingGearToggle"
        ])
        .is_ok());
    }

    #[test]
    fn parses_native_binding_flags() {
        assert!(Cli::try_parse_from([
            "x56",
            "buttons",
            "bind",
            "-f",
            "p.toml",
            "-m",
            "m1",
            "-b",
            "stick_btn_a",
            "--native",
            "--ed-action",
            "PrimaryFire"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "x56",
            "buttons",
            "bind",
            "-f",
            "p.toml",
            "-m",
            "m1",
            "-b",
            "stick_btn_a",
            "--native",
            "--game",
            "dcs",
            "--game-action",
            "iCommandPlaneFire"
        ])
        .is_ok());
        // `--native` y `--keyboard` son mutuamente excluyentes (validado por clap).
        assert!(Cli::try_parse_from([
            "x56",
            "buttons",
            "bind",
            "-f",
            "p.toml",
            "-m",
            "m1",
            "-b",
            "stick_btn_a",
            "--native",
            "--keyboard"
        ])
        .is_err());
        // `--native` y `--keys` también son mutuamente excluyentes en clap.
        assert!(Cli::try_parse_from([
            "x56",
            "buttons",
            "bind",
            "-f",
            "p.toml",
            "-m",
            "m1",
            "-b",
            "stick_btn_a",
            "--native",
            "--keys",
            "Ctrl+G"
        ])
        .is_err());
    }

    #[test]
    fn parses_game_subcommands() {
        assert!(Cli::try_parse_from(["x56", "game", "list", "--json"]).is_ok());
        assert!(
            Cli::try_parse_from(["x56", "game", "detect", "--game", "elite", "--json"]).is_ok()
        );
        assert!(Cli::try_parse_from([
            "x56",
            "game",
            "audit",
            "--game",
            "dcs",
            "--profile",
            "p.toml",
            "--file",
            "f16.diff.lua",
            "--sub-target",
            "FA-18C_hornet"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "x56",
            "game",
            "import",
            "--game",
            "elite_dangerous",
            "--profile",
            "p.toml",
            "--link-only",
            "--sub-target",
            "Cessna_172",
            "--dry-run"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "x56",
            "game",
            "import",
            "--game",
            "elite_dangerous",
            "--profile",
            "p.toml",
            "--link-only",
            "--mode",
            "m1"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "x56",
            "game",
            "export",
            "--game",
            "elite",
            "--profile",
            "p.toml",
            "--install",
            "--activate",
            "--dry-run"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "x56",
            "game",
            "export",
            "--game",
            "elite",
            "--profile",
            "p.toml",
            "--dir",
            "/tmp/ed",
            "--activate"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "x56",
            "game",
            "export",
            "--game",
            "elite",
            "--profile",
            "p.toml",
            "--output",
            "out.binds",
            "--install"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "x56",
            "game",
            "export",
            "--game",
            "elite",
            "--profile",
            "p.toml",
            "--output",
            "out.binds",
            "--dir",
            "/tmp/ed"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "x56",
            "game",
            "export",
            "--game",
            "elite",
            "--profile",
            "p.toml",
            "--activate"
        ])
        .is_err());
    }

    #[test]
    fn bind_validates_and_assigns() {
        let mut p = FullProfile::new("t");
        let d = apply_bind(
            &mut p,
            ModeSlot::S1,
            "thr_sld",
            Some(vec!["G".into()]),
            None,
            vec!["LandingGearToggle".into()],
            false,
        )
        .unwrap();
        assert_eq!(d.id, "thr_sld");
        let cell = p
            .programming
            .as_ref()
            .unwrap()
            .get_cell(ModeSlot::S1, "thr_sld")
            .unwrap();
        assert_eq!(cell.name, d.label);
        assert_eq!(cell.keys, ["G"]);
        assert_eq!(
            cell.actions_for_game(GameId::EliteDangerous.slug()),
            ["LandingGearToggle"]
        );

        assert!(apply_bind(
            &mut p,
            ModeSlot::M1,
            "nope",
            Some(vec!["A".into()]),
            None,
            vec![],
            false
        )
        .is_err());
        assert!(apply_bind(&mut p, ModeSlot::M1, "thr_sld", None, None, vec![], false).is_err());
        assert!(apply_bind(
            &mut p,
            ModeSlot::M1,
            "thr_sld",
            Some(vec![]),
            None,
            vec![],
            false
        )
        .is_err());
        assert_eq!(p.programming.unwrap().total_assigned_count(), 1);
    }

    #[test]
    fn native_bind_sets_joystick_without_keys() {
        let mut p = FullProfile::new("t");
        let d = apply_bind(
            &mut p,
            ModeSlot::M1,
            "stick_btn_a",
            None,
            None,
            vec!["PrimaryFire".into()],
            true,
        )
        .unwrap();
        assert_eq!(d.id, "stick_btn_a");

        let prog = p.programming.as_ref().unwrap();
        let cell = prog.get_cell(ModeSlot::M1, "stick_btn_a").unwrap();
        assert!(cell.keys.is_empty());
        assert!(cell.steps.is_empty());
        assert_eq!(
            cell.actions_for_game(GameId::EliteDangerous.slug()),
            ["PrimaryFire"]
        );
        assert_eq!(prog.binding_mode_for("stick_btn_a"), BindingMode::Joystick);
        assert!(prog.is_native_button("stick_btn_a"));
        assert_eq!(prog.total_configured_count(), 1);
    }

    #[test]
    fn native_bind_rejects_keys_and_missing_actions() {
        let mut p = FullProfile::new("t");
        // `--native` no admite `--keys` con contenido.
        let err = apply_bind(
            &mut p,
            ModeSlot::M1,
            "stick_btn_a",
            Some(vec!["G".into()]),
            None,
            vec!["PrimaryFire".into()],
            true,
        )
        .unwrap_err();
        assert!(err.contains("--native con --keys"));
        // `--native` exige al menos una acción vinculada cuando no hay previas.
        let err_missing = apply_bind(
            &mut p,
            ModeSlot::M1,
            "stick_btn_a",
            None,
            None,
            vec![],
            true,
        )
        .unwrap_err();
        assert!(err_missing.contains("PrimaryFire"));
        assert!(!err_missing.contains("FirePrimary"));
        // Ningún intento fallido debe dejar el perfil a medias.
        assert!(p
            .programming
            .as_ref()
            .is_none_or(|prog| { prog.get_cell(ModeSlot::M1, "stick_btn_a").is_none() }));
    }

    #[test]
    fn native_bind_divergent_actions_are_not_saved() {
        let mut p = FullProfile::new("t");
        apply_bind(
            &mut p,
            ModeSlot::M1,
            "stick_btn_a",
            None,
            None,
            vec!["PrimaryFire".into()],
            true,
        )
        .unwrap();
        let err = apply_bind(
            &mut p,
            ModeSlot::M2,
            "stick_btn_a",
            None,
            None,
            vec!["SecondaryFire".into()],
            true,
        )
        .unwrap_err();
        assert!(err.contains("divergent"));
        assert!(p
            .programming
            .as_ref()
            .unwrap()
            .get_cell(ModeSlot::M2, "stick_btn_a")
            .is_none());
    }

    #[test]
    fn rebind_preserves_existing_ed_actions() {
        let mut p = FullProfile::new("t");
        apply_bind(
            &mut p,
            ModeSlot::M1,
            "stick_btn_a",
            None,
            None,
            vec!["PrimaryFire".into()],
            true,
        )
        .unwrap();
        // Volver a teclado sin repetir `--ed-action` conserva la acción vinculada.
        apply_bind(
            &mut p,
            ModeSlot::M1,
            "stick_btn_a",
            Some(vec!["G".into()]),
            None,
            vec![],
            false,
        )
        .unwrap();
        let prog = p.programming.as_ref().unwrap();
        let cell = prog.get_cell(ModeSlot::M1, "stick_btn_a").unwrap();
        assert_eq!(cell.keys, ["G"]);
        assert_eq!(
            cell.actions_for_game(GameId::EliteDangerous.slug()),
            ["PrimaryFire"]
        );
        assert_eq!(prog.binding_mode_for("stick_btn_a"), BindingMode::Keyboard);
    }

    #[test]
    fn native_bind_reuses_existing_actions_and_clears_stale_keys_across_modes() {
        let mut p = FullProfile::new("t");
        apply_bind(
            &mut p,
            ModeSlot::M1,
            "stick_btn_a",
            Some(vec!["G".into()]),
            None,
            vec!["PrimaryFire".into()],
            false,
        )
        .unwrap();
        apply_bind(
            &mut p,
            ModeSlot::M2,
            "stick_btn_a",
            Some(vec!["H".into()]),
            None,
            vec![],
            false,
        )
        .unwrap();

        // Pasar a `--native` sin repetir `--ed-action` reutiliza `PrimaryFire` existente
        // y limpia teclas residuales en M1 y M2.
        apply_bind(
            &mut p,
            ModeSlot::M1,
            "stick_btn_a",
            None,
            None,
            vec![],
            true,
        )
        .unwrap();

        let prog = p.programming.as_ref().unwrap();
        assert!(prog.is_native_button("stick_btn_a"));
        let c1 = prog.get_cell(ModeSlot::M1, "stick_btn_a").unwrap();
        assert!(c1.keys.is_empty());
        assert_eq!(
            c1.actions_for_game(GameId::EliteDangerous.slug()),
            ["PrimaryFire"]
        );
        assert!(prog.get_cell(ModeSlot::M2, "stick_btn_a").is_none());
    }

    #[test]
    fn bind_for_game_preserves_macro_steps_and_other_game_actions() {
        use x56_core::{CommandCell, MacroStep};

        let mut p = FullProfile::new("t");
        let mut prog = ProgrammingProfile::default();
        let mut cell = CommandCell {
            button_id: "thr_rty_g_push".to_string(),
            name: "Macro Inicial".to_string(),
            keys: Vec::new(),
            ed_actions: Vec::new(),
            steps: vec![
                MacroStep {
                    keys: vec!["1".into()],
                    delay_ms: 0,
                },
                MacroStep {
                    keys: vec!["E".into()],
                    delay_ms: 50,
                },
            ],
            game_actions: Default::default(),
        };
        cell.set_actions_for_game(GameId::DcsWorld.slug(), vec!["iCommandPlaneFire".into()]);
        prog.set_cell(ModeSlot::M1, cell);
        p.programming = Some(prog);

        apply_bind_for_game(
            &mut p,
            ModeSlot::M1,
            "thr_rty_g_push",
            None,
            None,
            GameId::StarCitizen,
            vec!["v_attack1".into()],
            vec![],
            false,
        )
        .unwrap();

        let updated = p
            .programming
            .as_ref()
            .unwrap()
            .get_cell(ModeSlot::M1, "thr_rty_g_push")
            .unwrap();
        assert_eq!(updated.steps.len(), 2);
        assert_eq!(
            updated.actions_for_game(GameId::DcsWorld.slug()),
            ["iCommandPlaneFire"]
        );
        assert_eq!(
            updated.actions_for_game(GameId::StarCitizen.slug()),
            ["v_attack1"]
        );
    }

    #[test]
    fn import_metadata_and_dry_run_do_not_mutate_disk() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..");
        let binds_path = root.join("examples/X56DeckComplete.4.2.binds");
        let temp_dir = unique_dry_run_dir();
        let src_profile = temp_dir.join("src_profile.toml");
        let dry_out_profile = temp_dir.join("dry_import.toml");
        let saved_elite_profile = temp_dir.join("saved_elite.toml");
        let saved_game_profile = temp_dir.join("saved_game.toml");
        let dry_export_file = temp_dir.join("dry_export.4.2.binds");

        let mut base = FullProfile::new("Base");
        apply_bind(
            &mut base,
            ModeSlot::M1,
            "thr_sw_3",
            Some(vec!["L".into()]),
            None,
            vec![],
            false,
        )
        .unwrap();
        base.save_to_file(&src_profile).unwrap();

        // `--dry-run` en import no crea el archivo destino.
        assert_eq!(
            handle_elite_import(
                &src_profile,
                Some(&binds_path),
                Some(&dry_out_profile),
                None,
                true,
                false,
                false,
                true,
                true,
            ),
            ExitCode::SUCCESS
        );
        assert!(!dry_out_profile.exists());

        assert_eq!(
            handle_game_import(
                "elite",
                &src_profile,
                Some(&binds_path),
                Some(&dry_out_profile),
                None,
                true,
                false,
                false,
                None,
                true,
                true,
            ),
            ExitCode::SUCCESS
        );
        assert!(!dry_out_profile.exists());

        // Importación real alinea `target_game = Some("elite_dangerous")`.
        assert_eq!(
            handle_elite_import(
                &src_profile,
                Some(&binds_path),
                Some(&saved_elite_profile),
                None,
                true,
                false,
                false,
                false,
                true,
            ),
            ExitCode::SUCCESS
        );
        let elite_loaded = FullProfile::load_from_file(&saved_elite_profile).unwrap();
        assert_eq!(elite_loaded.target_game.as_deref(), Some("elite_dangerous"));

        assert_eq!(
            handle_game_import(
                "elite",
                &src_profile,
                Some(&binds_path),
                Some(&saved_game_profile),
                None,
                true,
                false,
                false,
                None,
                false,
                true,
            ),
            ExitCode::SUCCESS
        );
        let game_loaded = FullProfile::load_from_file(&saved_game_profile).unwrap();
        assert_eq!(game_loaded.target_game.as_deref(), Some("elite_dangerous"));

        // `--dry-run` en export no escribe en disco.
        assert_eq!(
            handle_elite_export(
                &saved_elite_profile,
                Some(&binds_path),
                Some(&dry_export_file),
                false,
                None,
                Some("DryPreset".into()),
                None,
                false,
                false,
                false,
                true,
                true,
            ),
            ExitCode::SUCCESS
        );
        assert!(!dry_export_file.exists());

        assert_eq!(
            handle_game_export(
                "elite",
                &saved_game_profile,
                Some(&binds_path),
                Some(&dry_export_file),
                false,
                None,
                Some("DryPreset".into()),
                None,
                None,
                false,
                false,
                false,
                true,
                true,
            ),
            ExitCode::SUCCESS
        );
        assert!(!dry_export_file.exists());

        // Errores en modo `--json` retornan ExitCode::FAILURE limpiamente.
        assert_eq!(
            handle_game_audit("unknown_sim", &saved_game_profile, None, None, true,),
            ExitCode::FAILURE
        );
        assert_eq!(
            handle_elite_audit(&temp_dir.join("missing.toml"), None, true),
            ExitCode::FAILURE
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn evdev_display_formats() {
        let all = all_button_descriptors();
        let get = |id: &str| all.iter().find(|d| d.id == id).unwrap();
        assert_eq!(evdev_display(get("stick_trigger")), "0x120");
        assert_eq!(evdev_display(get("thr_sld")), "0x2d0");
        assert_eq!(evdev_display(get("stick_pov_up")), "ABS_HAT0Y");
        assert_eq!(evdev_display(get("stick_pov_left")), "ABS_HAT0X");
    }

    #[test]
    fn parses_report_subcommands() {
        assert!(Cli::try_parse_from(
            ["x56", "report", "--profile", "p.toml", "--output", "r.pdf",]
        )
        .is_ok());
        assert!(Cli::try_parse_from([
            "x56",
            "report",
            "--profile",
            "p.toml",
            "--game",
            "elite",
            "--format",
            "png",
            "--output",
            "r.png",
            "--json",
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "x56",
            "report",
            "--profile",
            "p.toml",
            "--format",
            "svg",
            "--output",
            "r.svg",
            "--language",
            "en",
            "--mode",
            "m2",
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "x56",
            "report",
            "--profile",
            "p.toml",
            "--output",
            "r.pdf",
            "--button-labels",
            "friendly",
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "x56",
            "report",
            "--profile",
            "p.toml",
            "--output",
            "r.pdf",
            "--button-labels",
            "id",
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "x56",
            "report",
            "--profile",
            "p.toml",
            "--output",
            "r.pdf",
            "--button-labels",
            "technical",
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "x56",
            "report",
            "--profile",
            "p.toml",
            "--output",
            "r.pdf",
            "--button-labels",
            "both",
        ])
        .is_err());
        // `--format` inválido.
        assert!(Cli::try_parse_from([
            "x56",
            "report",
            "--profile",
            "p.toml",
            "--format",
            "docx",
            "--output",
            "r",
        ])
        .is_err());
        // Sin `--output`.
        assert!(Cli::try_parse_from(["x56", "report", "--profile", "p.toml"]).is_err());
    }

    /// Perfil de prueba con un botón nativo y teclas por modo, para generación de reportes.
    fn report_sample_profile() -> FullProfile {
        let mut profile = FullProfile::new("Perfil CLI reporte");
        profile.target_game = Some("elite_dangerous".to_string());
        let mut prog = ProgrammingProfile::default();
        prog.set_binding_mode("thr_sw_3", x56_core::BindingMode::Joystick);
        let mut native = x56_core::CommandCell {
            button_id: "thr_sw_3".to_string(),
            name: "Tren de aterrizaje".to_string(),
            ..Default::default()
        };
        native.set_actions_for_game("elite_dangerous", vec!["LandingGearToggle".to_string()]);
        for mode in ModeSlot::ALL {
            prog.set_cell(mode, native.clone());
        }
        prog.set_cell(
            ModeSlot::M1,
            x56_core::CommandCell {
                button_id: "stick_trigger".to_string(),
                name: "Disparo".to_string(),
                keys: vec!["L".to_string()],
                ..Default::default()
            },
        );
        profile.programming = Some(prog);
        profile
    }

    #[test]
    fn report_generates_pdf_png_svg_in_temp_dir() {
        let dir = unique_dry_run_dir();
        let profile_path = dir.join("report_profile.toml");
        report_sample_profile().save_to_file(&profile_path).unwrap();

        let pdf_out = dir.join("reporte.pdf");
        let pdf_args = ReportArgs {
            profile: profile_path.clone(),
            game: Some("elite".to_string()),
            format: ReportFormatArg::Pdf,
            output: pdf_out.clone(),
            language: ReportLanguageArg::Es,
            mode: None,
            button_labels: ReportButtonLabelsArg::Friendly,
            json: false,
        };
        assert_eq!(handle_report(pdf_args), ExitCode::SUCCESS);
        let pdf = std::fs::read(&pdf_out).unwrap();
        assert!(pdf.starts_with(b"%PDF"));

        let png_out = dir.join("reporte.png");
        let png_args = ReportArgs {
            profile: profile_path.clone(),
            game: None,
            format: ReportFormatArg::Png,
            output: png_out.clone(),
            language: ReportLanguageArg::Es,
            mode: Some(CliModeSlot::M1),
            button_labels: ReportButtonLabelsArg::Friendly,
            json: false,
        };
        assert_eq!(handle_report(png_args), ExitCode::SUCCESS);
        // Con un solo modo (m1) se generan 3 páginas: portada + nativos + M1.
        let png = std::fs::read(dir.join("reporte-p1.png")).unwrap();
        assert_eq!(&png[0..8], b"\x89PNG\r\n\x1a\n");

        let svg_out = dir.join("reporte.svg");
        let svg_args = ReportArgs {
            profile: profile_path.clone(),
            game: None,
            format: ReportFormatArg::Svg,
            output: svg_out.clone(),
            language: ReportLanguageArg::Es,
            mode: None,
            button_labels: ReportButtonLabelsArg::Friendly,
            json: true,
        };
        assert_eq!(handle_report(svg_args), ExitCode::SUCCESS);
        let svg = std::fs::read_to_string(dir.join("reporte-p1.svg")).unwrap();
        assert!(svg.contains("Perfil CLI reporte"));
        // La tabla de nativos (con LandingGearToggle) va en la página 2, tras la portada.
        let native_svg = std::fs::read_to_string(dir.join("reporte-p2.svg")).unwrap();
        assert!(native_svg.contains("LandingGearToggle"));
        assert!(native_svg.contains("Switch 3 arriba"));
        assert!(!native_svg.contains("thr_sw_3"));

        let svg_id_out = dir.join("reporte_id.svg");
        let svg_id_args = ReportArgs {
            profile: profile_path.clone(),
            game: None,
            format: ReportFormatArg::Svg,
            output: svg_id_out,
            language: ReportLanguageArg::Es,
            mode: None,
            button_labels: ReportButtonLabelsArg::Id,
            json: false,
        };
        assert_eq!(handle_report(svg_id_args), ExitCode::SUCCESS);
        let native_id_svg = std::fs::read_to_string(dir.join("reporte_id-p2.svg")).unwrap();
        assert!(native_id_svg.contains("thr_sw_3"));
        assert!(!native_id_svg.contains("Switch 3 arriba"));

        // Error: perfil inexistente.
        let bad_args = ReportArgs {
            profile: dir.join("missing.toml"),
            game: None,
            format: ReportFormatArg::Pdf,
            output: dir.join("x.pdf"),
            language: ReportLanguageArg::Es,
            mode: None,
            button_labels: ReportButtonLabelsArg::Friendly,
            json: false,
        };
        assert_eq!(handle_report(bad_args), ExitCode::FAILURE);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_elite_hud_subcommands_and_enforces_mutex() {
        assert!(Cli::try_parse_from(["x56", "elite", "hud", "show"]).is_ok());
        assert!(Cli::try_parse_from([
            "x56",
            "elite",
            "hud",
            "show",
            "--graphics-dir",
            "/tmp/gfx",
            "--json"
        ])
        .is_ok());
        assert!(Cli::try_parse_from(["x56", "elite", "hud", "presets", "--json"]).is_ok());
        assert!(Cli::try_parse_from([
            "x56",
            "elite",
            "hud",
            "set",
            "--preset",
            "no2o_ice_blue",
            "--sync-leds",
            "--dry-run"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "x56",
            "elite",
            "hud",
            "set",
            "--matrix",
            "1,0,0;0,1,0;0,0,1",
            "--output",
            "/tmp/override.xml"
        ])
        .is_ok());
        assert!(
            Cli::try_parse_from(["x56", "elite", "hud", "set", "--from-rgb", "#7800B6"]).is_ok()
        );
        assert!(Cli::try_parse_from([
            "x56",
            "elite",
            "hud",
            "reset",
            "--graphics-dir",
            "/tmp/gfx",
            "--no-backup"
        ])
        .is_ok());

        // `set` requires exactly one of --preset / --matrix / --from-rgb
        assert!(Cli::try_parse_from(["x56", "elite", "hud", "set"]).is_err());
        assert!(Cli::try_parse_from([
            "x56",
            "elite",
            "hud",
            "set",
            "--preset",
            "default",
            "--from-rgb",
            "cyan"
        ])
        .is_err());
        // `--graphics-dir` conflicts with `--output`
        assert!(Cli::try_parse_from([
            "x56",
            "elite",
            "hud",
            "set",
            "--preset",
            "default",
            "--graphics-dir",
            "/tmp/gfx",
            "--output",
            "/tmp/out.xml"
        ])
        .is_err());
    }

    #[test]
    fn elite_hud_set_show_and_reset_roundtrip_in_temp_dir() {
        let dir = unique_dry_run_dir();
        assert_eq!(handle_elite_hud_presets(true), ExitCode::SUCCESS);
        assert_eq!(
            handle_elite_hud_set(
                Some("no2o_ice_blue"),
                None,
                None,
                Some(&dir),
                None,
                false,
                false,
                false,
                false
            ),
            ExitCode::SUCCESS
        );
        let xml_path = dir.join(GRAPHICS_OVERRIDE_FILE_NAME);
        assert!(xml_path.is_file());
        assert_eq!(handle_elite_hud_show(Some(&dir), true), ExitCode::SUCCESS);
        assert_eq!(
            handle_elite_hud_reset(Some(&dir), false, false, false),
            ExitCode::SUCCESS
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
