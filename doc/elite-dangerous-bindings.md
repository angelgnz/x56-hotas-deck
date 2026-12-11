# Configuración Completa de Elite Dangerous Odyssey (4.2) para X56 HOTAS Deck

Esta guía documenta la configuración sincronizada entre:
- **Perfil de hardware y `uinput`:** [elite_dangerous_profile.toml](file:///home/angel/Develop/x56linux/examples/elite_dangerous_profile.toml)
- **Perfil alterno híbrido nativo:** [elite_dangerous_native_hybrid.toml](file:///home/angel/Develop/x56linux/examples/elite_dangerous_native_hybrid.toml)
- **Preset de controles del juego (Odyssey 4.2):** [X56DeckComplete.4.2.binds](file:///home/angel/Develop/x56linux/examples/X56DeckComplete.4.2.binds)

El diseño evita cualquier conflicto de doble pulsación entre la **Interfaz 0** (DirectInput/evdev nativo hacia Elite Dangerous) y el router **`uinput`** de `x56-deck`:
- **3 botones de retención continua (Hold)** operan nativamente por Interfaz 0 y permanecen libres en `uinput`.
- **Todos los ejes analógicos** operan nativamente por Interfaz 0 con las curvas hardware cargadas en EEPROM por `x56-deck`.
- **Los 48 botones restantes** (`16` en Palanca + `32` en Acelerador) se gestionan en `x56-deck` a través del selector físico **`M1` / `M2` / `S1`** (`144` celdas totales) emitiendo atajos seguros para distribución `es-ES` y macros tácticas multi-paso.

---

## 1. Instalación y Activación

1. **Cargar el perfil en `x56-deck`:**
   - Abre `x56-deck` (`x56-gui`) o usa el CLI:
     ```bash
     x56 profile apply examples/elite_dangerous_profile.toml
     ```
   - En la pestaña **Botones y mapeo**, verifica que **`uinput: Activo`** y **`Sincronizar HW: Sí`** estén habilitados para que al girar el selector físico del acelerador (`M1` / `M2` / `S1`) cambie automáticamente el color RGB y la capa activa.
2. **Copiar el preset `.binds` en Elite Dangerous Odyssey (Steam / Proton):**
   - Copia [X56DeckComplete.4.2.binds](file:///home/angel/Develop/x56linux/examples/X56DeckComplete.4.2.binds) a tu carpeta de bindings de Elite Dangerous (sin borrar tu `Custom.4.2.binds`):
     ```bash
     cp examples/X56DeckComplete.4.2.binds \
       "/mnt/steam1/SteamLibrary/steamapps/compatdata/359320/pfx/drive_c/users/steamuser/AppData/Local/Frontier Developments/Elite Dangerous/Options/Bindings/X56DeckComplete.4.2.binds"
     ```
   - Dentro del juego ve a **Opciones → Controles** y selecciona el preset **`X56DeckComplete`**.

> **Nota sobre `YawAxisRaw` (Torsión / Guiñada en Proton):**
> El preset asigna el eje de guiñada (`YawAxisRaw`) al eje estándar `SaitekX56Joystick -> Joy_RZAxis`. Si tu versión de Wine/Proton mapea la torsión del X56 a `Joy_RYAxis`, reasigna únicamente **Guiñada (Eje)** dentro del menú de controles de nave del juego moviendo la torsión de la palanca.

---

## 2. Ejes Analógicos y Botones Nativos de Retención (Interfaz 0)

### Ejes Analógicos (Curvas en EEPROM + Interfaz 0)

| Control Físico | Eje X56 | Curva TOML (`examples/elite_dangerous_profile.toml`) | Función en Elite Dangerous |
|---|---|---|---|
| **Palanca X** | `RollAxisRaw` (`Joy_XAxis`) | `S-Curve`, deadband `2.5%`, curvatura `620` | Alabeo de Nave, Dirección / Alabeo SRV, Cámara FSS |
| **Palanca Y** | `PitchAxisRaw` (`Joy_YAxis`, inv.) | `S-Curve`, deadband `2.5%`, curvatura `640` | Cabeceo de Nave, Cabeceo SRV, Cámara FSS |
| **Palanca Z (Twist)** | `YawAxisRaw` (`Joy_RZAxis`) | `S-Curve`, deadband `4.0%`, curvatura `580` | Guiñada (Yaw) de Nave y Rotación de Comandante |
| **Minipalanca C (Palanca)** | `Joy_RXAxis` / `Joy_RYAxis` | Lineal nativa | Vista Libre (Headlook), Giro de Cámara Libre |
| **Acelerador Principal** | `ThrottleAxis` (`Joy_XAxis`, inv.) | `J-Curve`, deadband `1.5%`, curvatura `500` | Acelerador **Solo Avance (`Forward Only`)** en Nave y SRV (reversa con botón `I`) |
| **Mini-gimbal Acelerador** | `Joy_RXAxis` / `Joy_RYAxis` | Lineal nativa | Impulsores Laterales/Verticales (Strafe), Torreta SRV, Traslación Cámara |
| **Rotatorio 1 (Superior F)** | `RadarRangeAxis` (`Joy_ZAxis`) | `S-Curve`, deadband `1.5%`, curvatura `500` | Escala / Zoom del Radar y Zoom de Cámara Libre |
| **Rotatorio 2 (Inferior G)** | `ExplorationFSSRadioTuningAbsoluteX` (`Joy_RZAxis`) | `S-Curve`, deadband `1.5%`, curvatura `500` | Sintonizador Absoluto del Escáner FSS |

### Botones de Retención Continua (Nativos en `.binds`, sin asignar en `uinput`)

| Control Físico | ID `.binds` | Función en Nave / SRV / FSS |
|---|---|---|
| **Gatillo Principal (`stick_trigger`)** | `SaitekX56Joystick -> Joy_1` | Fuego Primario, Escáner FSS Discovery Scan, Selección UI (sec.) |
| **Botón A (`stick_btn_a`)** | `SaitekX56Joystick -> Joy_2` | Fuego Secundario, Fijar Objetivo FSS |
| **Botón E (`thr_btn_e`)** | `SaitekX56Throttle -> Joy_1` | Impulso / Boost de Motores (Nave) y Propulsores Verticales de Salto (SRV) |

---

## 3. Matriz de 3 Modos (`M1` / `M2` / `S1`)

### Modo `M1` — Vuelo, Navegación y Supercrucero (LED Violeta `#7800B6`)

| Control | Acción | Tecla / Macro `uinput` |
|---|---|---|
| `stick_btn_b` | Fijar Blanco Al Frente | `T` |
| `stick_btn_c` | Alternar Vista Libre (Headlook) | `F10` |
| `stick_btn_d` | Seleccionar Mayor Amenaza | `H` |
| `stick_pinkie` | Asistencia de Vuelo (FA Off/On) | `Z` |
| `stick_pov_up/right/down/left` | Navegación de Menús UI | `W` / `D` / `S` / `A` |
| `stick_h1_up/right/down/left` | Paneles Comms / Sistemas / Rol / Nav | `2` / `4` / `3` / `1` |
| `stick_h2_up/right/down/left` | Distribuidor ENG / WEP / RST / SYS | `Up` / `Right` / `Down` / `Left` |
| `thr_btn_i` | Invertir Empuje (Reversa) | `R` |
| `thr_btn_h` | Parada Total de Motores (0%) | `X` |
| `thr_rty_f_push` | Modo HUD (Combate / Análisis) | `M` |
| `thr_rty_g_push` | **Macro: Solicitar Permiso de Aterrizaje** | `1 → E → E → Space → S → Space → Q → Q → 1` |
| `thr_ministick_push` | Centrar Vista Libre | `F11` |
| `thr_sld` | Desplegar / Retraer Anclajes | `U` |
| `thr_k1_up / down` | Grupo de Fuego Siguiente / Anterior | `N` / `LShift+N` |
| `thr_scroll_fwd / bck` | Pestaña UI Siguiente / Anterior | `E` / `Q` |
| `thr_h3_up/right/down/left` | Presets de Empuje 100% / 75% / 50% / 25% | `LCtrl+0` / `LCtrl+7` / `LCtrl+5` / `LCtrl+2` |
| `thr_h4_up/right/down/left` | Siguiente Ruta / Blanco + / Blanco - / Volver UI | `LCtrl+T` / `F` / `LShift+F` / `Backspace` |
| `thr_sw_1 / 2` | Hiperespacio / Supercrucero | `J` / `K` |
| `thr_sw_3 / 4` | Tren de Aterrizaje / Colector de Carga | `L` / `Home` |
| `thr_sw_5 / 6` | Luces de Nave / Visión Nocturna | `Insert` / `Delete` |
| `thr_sw_7 / 8` | Mapa de la Galaxia / Mapa del Sistema | `LShift+M` / `LCtrl+M` |
| `thr_sw_9 / 10` | Líneas de Órbita / Abrir Códice | `O` / `LCtrl+K` |
| `thr_sw_11 / 12` | Suite de Cámara / Ocultar HUD Cámara | `LCtrl+LAlt+Space` / `LCtrl+LAlt+G` |
| `thr_sw_13 / 14` | Fijar Escuadrón 1 / Nav-Lock Escuadrón | `F5` / `F9` |

### Modo `M2` — Minería, Exploración FSS/DSS y SRV (LED Azul `#0032BB`)

| Control | Acción | Tecla / Macro `uinput` |
|---|---|---|
| `stick_btn_d` / `stick_pinkie` | Torreta SRV / Freno de Mano SRV | `U` / `X` |
| `thr_rty_g_push` | Entrar al Escáner FSS | `F1` |
| `thr_scroll_fwd / bck` | Zoom + / - (FSS y Radar) | `PageUp` / `PageDown` |
| `thr_h3_up/right/down/left` | FSS / Siguiente Género DSS / Salir FSS-DSS / Cara Planeta DSS | `F1` / `F4` / `F2` / `F3` |
| `thr_h4_up` | **Macro PIPs `2-0-4` (Minería)** | `Down → Right×2 → Left×2 → Right` |
| `thr_h4_right` | **Macro PIPs `4-2-0` (Recolección / Escudos)** | `Down → Left×2 → Up×2 → Left` |
| `thr_h4_down` | Equilibrar PIPs (`2-2-2`) | `Down` |
| `thr_h4_left` | **Macro PIPs `2-4-0` (Velocidad)** | `Down → Up×2 → Left×2 → Up` |
| `thr_sw_1 / 2` | Escáner FSS / Salir FSS-DSS | `F1` / `F2` |
| `thr_sw_7` | Llamar / Despedir Nave en SRV | `LCtrl+R` |
| `thr_sw_8` | **Macro: Solicitar Permiso de Aterrizaje** | `1 → E → E → Space → S → Space → Q → Q → 1` |
| `thr_sw_9 / 10 / 11` | Mapa Galaxia / Mapa Sistema / Cámara Libre | `LShift+M` / `LCtrl+M` / `LCtrl+LAlt+Space` |
| `thr_sw_12 / 13 / 14` | Asistencia Conducción SRV / Velocidad 50% / Velocidad 75% | `Z` / `LCtrl+5` / `LCtrl+7` |

### Modo `S1` — Combate Táctico y Guerra Electrónica (LED Rojo `#F30000`)

| Control | Acción | Tecla / Macro `uinput` |
|---|---|---|
| `stick_h1_up/right/down/left` | Subsistema + / Hostil + / Subsistema - / Hostil - | `Y` / `G` / `LShift+Y` / `LShift+G` |
| `thr_rty_g_push` | **Macro: Eyector Térmico + SCB** | `V → B (350 ms)` |
| `thr_h3_up/right/down/left` | Órdenes Caza SLF (Atacar / Seguir / Bahía / Defensivo) | `KP3` / `KP6` / `KP0` / `KP1` |
| `thr_h4_up` | **Macro PIPs `0-2-4` (Máximo Ataque)** | `Down → Right×2 → Up×2 → Right` |
| `thr_h4_right` | **Macro PIPs `2-4-0` (Intercepción)** | `Down → Up×2 → Left×2 → Up` |
| `thr_h4_down` | **Macro PIPs `4-2-0` (Escudo + Motor)** | `Down → Left×2 → Up×2 → Left` |
| `thr_h4_left` | **Macro PIPs `4-0-2` (Tanque Defensivo)** | `Down → Left×2 → Right×2 → Left` |
| `thr_sw_7 / 8 / 9 / 10` | Chaff / Heat Sink / SCB / ECM | `C` / `V` / `B` / `LCtrl+C` |
| `thr_sw_11 / 12` | Navegación Silenciosa / Neutralizador Thargoide | `LCtrl+S` / `LCtrl+F` |
| `thr_sw_13` | Fijar Blanco del Compañero | `F8` |
| `thr_sw_14` | **Macro: Escape High-Wake** (`4-2-0` + Chaff + Sink + 100% + FSD) | Secuencia multi-paso completa |

*(El resto de controles base de Palanca y Switches `SW 1–6`, `K1`, `SC`, `SLD`, `I`, `H` mantienen su posición consistente con `M1`.)*

---

## 4. Sincronización Automática CLI y GUI (`.binds` ↔ `.toml`)

`x56linux` incluye soporte nativo y multi-simulador para detectar tu carpeta `Options/Bindings` de Steam/Proton (AppID `359320`), auditar conflictos entre Interfaz 0 y `uinput`, vincular acciones nativas (`game_actions` bajo la clave `"elite_dangerous"`, manteniendo retrocompatibilidad al leer el campo legado `ed_actions`), configurar botones en modo nativo `BindingMode::Joystick` e inyectar archivos `.binds` con copia de seguridad `.bak` y activación opcional en `StartPreset.4.start`.

### Flujo unificado con `x56 game` (y atajo `x56 elite`)

```bash
# 1. Listar simuladores e instalaciones detectadas (Elite Dangerous y resto de adaptadores)
x56 game list
x56 game detect --game elite

# 2. Auditar un perfil TOML frente a un archivo .binds (o al preset activo)
x56 game audit --game elite --profile examples/elite_dangerous_profile.toml --file examples/X56DeckComplete.4.2.binds

# 3. Vincular acciones en `game_actions` sobre celdas existentes o importar botones hacia un modo
#    (admite --dry-run para previsualizar sin modificar archivos)
x56 game import --game elite --profile examples/elite_dangerous_profile.toml --output mi_perfil_ed.toml --link-only

# 4. Asignar o convertir un botón a binding nativo de joystick (BindingMode::Joystick) por Interfaz 0
x56 buttons bind --file mi_perfil_ed.toml --mode m1 --button stick_trigger --native --game elite --game-action PrimaryFire
#    Atajo equivalente para Elite Dangerous: --ed-action PrimaryFire

# 5. Exportar o inyectar en Proton (con respaldo .bak, activación en StartPreset.4.start y soporte --dry-run)
x56 game export --game elite --profile mi_perfil_ed.toml --preset-name X56DeckCustom --install --activate
```

Los subcomandos `x56 elite detect|audit|import|export` se mantienen como atajo directo de `x56 game ... --game elite`.

### Aplicación gráfica (`x56-deck` / `x56-gui`)

- **Sección dedicada `Simuladores` (barra lateral):** gestor *Master-Detail* multi-simulador desde el que puedes vincular el perfil actual a Elite Dangerous (`target_game = "elite_dangerous"`), detectar carpetas `Options/Bindings`, seleccionar plantilla o archivo `.binds`, ejecutar auditorías, importar/vincular acciones hacia `game_actions` y exportar o inyectar el `.binds` en Proton (con respaldo `.bak` y activación de `StartPreset.4.start`).
- **Editor en `Botones y Mapeo`:** cada celda permite alternar el enlace entre **Teclado** (`uinput`) y **Joystick nativo** (`BindingMode::Joystick`, identificado con el distintivo **`JOY`** en la tarjeta para que el botón quede libre en `uinput` y opere directo por Interfaz 0), además de editar las acciones vinculadas en el campo dinámico **`{ $code }:`** (`ED:` cuando Elite Dangerous está activo, o el código del simulador correspondiente).

---

## 5. Perfil híbrido nativo (`elite_dangerous_native_hybrid.toml`)

Alternativa al perfil completo que maximiza el uso de **Interfaz 0** y deja solo las funciones dependientes del selector físico en `uinput`:

- **25 botones nativos** (`BindingMode::Joystick`, sin teclas): fuego primario/secundario, boost, blanco al frente, vista libre, PIPs, navegación UI, 0% de empuje, reversa, grupos de fuego, centrar vista, modo HUD, supercrucero, tren, colector, luces/faros, visión nocturna y anclajes.
- **26 botones por modo** (`M1`/`M2`/`S1` con teclas y `uinput`): paneles, subsistemas, FA-off/SRV, distribuidor/FSS/SLF, macros PIP, mapas, combate/exploración y secuencias.
- El selector de simulador global de la GUI cambia el juego activo; en este perfil el destino es `elite_dangerous`.

Exportación y validación:

```bash
x56 game export --game elite \
  --profile examples/elite_dangerous_native_hybrid.toml \
  --template examples/X56DeckComplete.4.2.binds \
  --output X56DeckNativeHybrid.4.2.binds \
  --preset-name X56DeckNativeHybrid --layout es-ES

x56 game audit --game elite \
  --profile examples/elite_dangerous_native_hybrid.toml \
  --file X56DeckNativeHybrid.4.2.binds
```

La exportación limpia primero los enlaces `SaitekX56Joystick`/`SaitekX56Throttle` antiguos de cada botón nativo y después escribe las acciones del perfil. Así se evita que la plantilla conserve acciones obsoletas (por ejemplo, `HeadlightsBuggyButton` en el mismo botón que el tren de aterrizaje).

> **Matices:** el binding nativo es global por botón, por lo que `thr_sld` queda como anclajes (pierde minería/torreta en `M2`) y `thr_sw_2` como supercrucero (pierde salir de FSS en `M2`). Las macros PIP y de escape siguen enviando teclas por `uinput` y dependen de los bindings de teclado de Elite Dangerous.
