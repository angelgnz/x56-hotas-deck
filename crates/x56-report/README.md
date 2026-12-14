# x56-report

Generador de reportes imprimibles (**PDF / PNG / SVG**) de las asignaciones del perfil activo
de un HOTAS Saitek / Logitech X56.

## Arquitectura

El crate depende únicamente de `x56-core` (además de las librerías de renderizado), por lo que
puede usarse tanto desde la CLI (`x56 report ...`) como desde la GUI sin arrastrar `egui`.

La cadena de generación es:

1. [`build_report`](src/model.rs) resuelve un [`FullProfile`](https://docs.rs/x56-core) en un
   [`AssignmentReport`] tipado (nativos globales + asignaciones por modo).
2. [`render`](src/render.rs) convierte ese modelo en una lista de documentos SVG, uno por página
   (A4 apaisada, 842×595 pt).
3. [`export_report`](src/lib.rs) serializa cada página al formato pedido:
   - **SVG**: escribe un archivo por página (`nombre-p1.svg`, `nombre-p2.svg`, …).
   - **PNG**: rasteriza cada SVG con `resvg` (factor 3×) y escribe un PNG por página.
   - **PDF**: rasteriza cada SVG a alta resolución y embebe cada imagen en una página A4
     apaisada mediante `printpdf` (apariencia idéntica a PNG/SVG).

## Decisiones de diseño

- **El SVG es la fuente única de verdad.** PDF y PNG se obtienen rasterizando el mismo SVG, lo
  que garantiza una apariencia idéntica entre formatos.
- **PDF raster de alta resolución** (no vectorial). El PDF embebe cada página como una imagen
  rasterizada a 3× de resolución con `resvg`, de modo que el texto y el diagrama son nítidos en
  pantalla e impresión, pero el contenido del PDF **no es editable ni vectorial**. La **fuente
  vectorial** es el **SVG**: si necesitas gráficos escalables o editar el documento, usa la
  exportación SVG (un archivo por página). PNG y PDF se derivan del mismo SVG, garantizando una
  apariencia idéntica entre los tres formatos.
- **Fuentes del sistema.** El texto usa `DejaVu Sans, Liberation Sans, Noto Sans, sans-serif`
  resuelto con `resvg::usvg::FontdbResolver::system()` (fontconfig), con soporte de caracteres
  españoles (ñ, á, é, í, ó, ú, ¿, ¡).
- **Diagrama vectorial.** Se replicó la geometría normalizada de `programming.rs`
  (`get_device_schematic_nodes`) sin depender de `egui`, definiendo `SchematicNode` en
  `src/schematic.rs`. Los nodos se numeran `S1..S18` (Stick) y `T1..T33` (Throttle; incluye el
  push del mini-stick `thr_ministick_push`, que no aparece en la réplica de la GUI).
- **Colores de alto contraste**: fondo blanco, texto negro, borde azul marino (`#14306b`),
  relleno ámbar para nativo, azul para teclado, rojo para macro y gris claro para no asignado.

## API pública

```rust
pub enum ReportFormat { Pdf, Png, Svg }
pub enum ReportLanguage { Es, En }      // por defecto Es
pub enum ButtonLabelStyle { Friendly, TechnicalId } // por defecto Friendly

pub struct ReportOptions {
    pub game: GameId,                    // simulador objetivo
    pub language: ReportLanguage,
    pub mode: Option<ModeSlot>,          // None = todos
    pub button_labels: ButtonLabelStyle, // formato de la columna Botón
}

pub struct ReportOutput {
    pub files: Vec<PathBuf>,
    pub pages: usize,
}

pub fn build_report(profile: &FullProfile, opts: &ReportOptions)
    -> Result<AssignmentReport, ReportError>;

pub fn export_report(profile: &FullProfile, opts: &ReportOptions,
    format: ReportFormat, output: &Path) -> Result<ReportOutput, ReportError>;
```

## Estructura del reporte

- **Portada**: título, nombre del perfil, simulador, fecha y versión; diagrama vectorial de
  Throttle (izquierda) y Stick (derecha); y leyenda de colores.
- **Asignaciones nativas globales**: una tabla en página propia (los nativos se declaran una
  sola vez y aplican por igual a M1, M2 y S1).
- **Una página por modo** (M1/M2/S1): tabla con nº de nodo, botón, nombre, salida y tipo
  (`KEY`, `MACRO`, `JOY`, `EMPTY`), paginada solo si hay más filas de las que caben (~26).
- **Pie de página**: nombre del perfil centrado y contador `X/Y` en la esquina inferior
  derecha, integrados sobre el borde inferior.
- **Notas**: binding nativo global, dependencia de macros de `uinput` y simulador activo.
