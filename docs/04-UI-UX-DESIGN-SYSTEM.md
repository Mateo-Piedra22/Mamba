# 04 — Sistema de Diseño, UI/UX y Guía Visual ("Obsidian & Venom")

La interfaz de **Mamba** está diseñada para sentirse como un **instrumento de precisión industrial** (inspirada en la claridad de Linear, DaVinci Resolve y hardware pro-audio), nunca como un launcher gamer recargado ni un feed social con anuncios.

---

## 1. Filosofía Visual y de Usabilidad

1. **Velocidad Percibida Instantánea**: Cero spinners innecesarios, cero pantallas de carga pesadas, cero animaciones de 600 ms que estorben. Toda transición funcional dura `120–200 ms` con `cubic-bezier(0.2, 0.8, 0.2, 1)`.
2. **Densidad Inteligente (Cero Sub-Menús Escondidos)**: Lo que cambiás seguido (fuente de captura, activar/desactivar Replay, volúmenes de FiveM / Discord / Mic, hotkey de clip) está **siempre a 1 click**.
3. **Semántica Cromática Estricta**:
   - **Obsidian Carbon** (`#080A0D` → `#161C23`): superficies profundas que reducen fatiga visual en sesiones nocturnas de FiveM.
   - **Venom Emerald** (`#00E676`): estado armado (*Instant Replay activo*), confirmación, controles activos y medidores nominales.
   - **Crimson Pulse** (`#FF3B5C`): reservado **exclusivamente** para *Grabando en Vivo (`REC`)*, pico de clipping de audio (`0 dBFS`) y acciones destructivas.
   - **Amber Caution** (`#FFB020`): alertas de consumo alto, espacio en disco bajo o actualizaciones pendientes.
4. **Respeto por GPU/CPU en la UI**:
   - Los medidores VU (`60 Hz`) se dibujan en `<canvas>` 2D o `transform: scaleX()` compuesto en GPU (cero *layout reflows* de React por frame).
   - Al cerrar la ventana (`X`), el proceso `mamba-ui.exe` se cierra completamente (confirmado con un micro-toast opcional en la primera vez: *"Mamba sigue grabando en segundo plano · 16 MB RAM"*).

---

## 2. Identidad de Marca y Assets (`assets/brand/`)

| Archivo | Uso |
| :--- | :--- |
| `assets/brand/mamba-banner.jpg` | Banner hero de GitHub README y Releases |
| `assets/brand/mamba-app-icon.svg` | Fuente vectorial maestra para `.ico` de Windows (16, 24, 32, 48, 64, 128, 256 px) y MSI/NSIS |
| `assets/brand/mamba-mark.svg` | Isotipo compacto para sidebar, splash mínimo y modal "Acerca de" |
| `assets/brand/mamba-logo-dark.svg` | Logotipo horizontal sobre fondo oscuro (UI y GitHub Dark) |
| `assets/brand/mamba-logo-light.svg` | Logotipo horizontal sobre fondo claro (GitHub Light / Docs) |
| `assets/brand/mamba-tray-idle.svg` | Ícono de bandeja: en espera (gris plateado) |
| `assets/brand/mamba-tray-replay.svg` | Ícono de bandeja: Instant Replay armado (esmeralda) |
| `assets/brand/mamba-tray-recording.svg` | Ícono de bandeja: grabando sesión (punto carmesí) |

---

## 3. Tokens de Diseño (ver `styles/tokens.css`)

### Paleta de Superficies (Elevación por Luminosidad, No Sombras Pesadas)
| Token | Hex | Uso |
| :--- | :--- | :--- |
| `--bg-canvas` | `#080A0D` | Fondo base de la aplicación y Titlebar |
| `--bg-surface` | `#0E1217` | Paneles laterales, tarjetas de clips, canales de mixer |
| `--bg-elevated` | `#141A21` | Hover en tarjetas, popovers, menús contextuales |
| `--bg-interactive` | `#1C242E` | Inputs, botones secundarios, tracks de sliders |
| `--border-subtle` | `rgba(255,255,255,0.06)` | Divisores finos de 1 px |
| `--border-strong` | `rgba(255,255,255,0.12)` | Bordes de paneles activos y foco |

### Paleta Semántica
| Token | Hex | Uso |
| :--- | :--- | :--- |
| `--accent-venom` | `#00E676` | Acento primario, Replay activo, VU nominal |
| `--accent-venom-hover` | `#34F59A` | Hover en CTA primario |
| `--accent-venom-dim` | `rgba(0, 230, 118, 0.14)` | Fondo de pills y badges activos |
| `--status-rec` | `#FF3B5C` | Grabación activa (`REC`), peak clipping |
| `--status-warn` | `#FFB020` | Advertencia de bitrate/disco, zona `-6..-1 dB` VU |
| `--status-info` | `#38BDF8` | Etiquetas técnicas, updates disponibles |
| `--text-primary` | `#F1F5F3` | Títulos y datos principales |
| `--text-secondary` | `#96A59F` | Subtítulos, metadatos, etiquetas |
| `--text-muted` | `#5E6D67` | Placeholders, teclas deshabilitadas |

### Tipografía
- **Display / UI Sans**: `Inter` (fallback: `Segoe UI Variable`, `system-ui`). Pesos `400`, `500`, `600`, `700`.
- **Monospace Técnico**: `JetBrains Mono` (fallback: `Cascadia Code`, `Consolas`) — obligatorio con `font-variant-numeric: tabular-nums` para:
  - Cronómetros (`01:42:18`)
  - Bitrates y tamaños (`24.5 Mbps`, `148 MB`)
  - Niveles dBFS (`-14.2 dB`)
  - Atajos de teclado (`Alt` + `F10`) y tags de versión (`v1.2.0`).

---

## 4. Arquitectura de Pantallas (Layout & Wireframes)

La ventana principal usa una **barra lateral compacta de 64 px (expandible a 220 px)** + **barra superior sin bordes (Custom Win32 Titlebar con estado vivo)** + **área principal**.

```text
┌────────────────────────────────────────────────────────────────────────────┐
│ [M] MAMBA   ● FiveM Detectado (1080p60 NVENC)   [REC 00:00] [Replay ON] — □ × │
├──────┬─────────────────────────────────────────────────────────────────────┤
│ [●]  │  CONTROL RÁPIDO & MIXER EN VIVO                                     │
│ Capt │  ┌──────────────────────────────┐ ┌───────────────────────────────┐ │
│      │  │  FUENTE DE VIDEO             │ │  ACCIONES RÁPIDAS             │ │
│ [▤]  │  │  [FiveM_b3095_GTAProcess] ▾  │ │  (●) Grabar Sesión   Alt+F9   │ │
│ Clips│  │  1920×1080 · 60 FPS · CQP 20 │ │  (↺) Guardar Replay  F8 (2m)  │ │
│      │  │  [4:3 → 16:9: OFF] [HDR→SDR] │ │  (⚑) Marcar Momento  F7       │ │
│ [🎚] │  └──────────────────────────────┘ └───────────────────────────────┘ │
│ Audio│                                                                     │
│      │  MIXER MULTI-APP (6 Pistas)                         [+ Agregar App] │
│ [⚙]  │  ┌────────────────────────────────────────────────────────────────┐ │
│ Ajust│  │ ★ FiveM (Grupo Inteligente)  [Unificado | Pro-Split]  [T2/T3] │ │
│      │  │   ├─ Juego + Voz RP  ████████████░░  100%  [🔊]               │ │
│ [🧩] │  │   └─ NUI / Radios    ████████░░░░░░   70%  [🔊]               │ │
│ Addon│  │ 🎙 Micrófono (Shure)  █████████░░░░░  100%  [RNNoise ON] [T4]  │ │
│      │  │ 💬 Discord            ███████░░░░░░░   85%  [🔊]         [T5]  │ │
│ ──── │  │ 🎵 Spotify            ░░░░░░░░░░░░░░    0%  [🔇 Excluido]      │ │
│ [✨] │  └────────────────────────────────────────────────────────────────┘ │
│ v1.0 │  Daemon: 18 MB RAM · CPU 0.4% · NVENC 4% · Disco libre: 312 GB     │
└──────┴─────────────────────────────────────────────────────────────────────┘
```

### Vista 1: Panel de Control (`Captura`)
- **Card de Fuente Activa**: Auto-detección del juego actual (ej. `FiveM`), selector manual rápido (Juego / Ventana / Monitor 1 / Monitor 2), toggles rápidos de `Stretched 4:3 → 16:9`, `Capturar Cursor` y `Prepend Replay al grabar`.
- **Controles de Acción Gigantes y Claros**: Grabar Sesión, Guardar Instant Replay (con barra circular de llenado del buffer en vivo), Bookmark, Captura de Pantalla.
- **Mini-Mixer Integrado**: Faders principales sin cambiar de pestaña.
- **Footer de Telemetría Real**: Consumo en tiempo real del `mamba-daemon` (RAM, CPU %, Carga de Encoder GPU %, Frames perdidos `0`, Espacio libre en disco).

### Vista 2: Mixer de Audio Profesional (`Audio`)
- **Vista Completa Multi-Canal** con medidores VU estéreo de 60 FPS en `<canvas>` con indicador de pico (*peak-hold*).
- **Tarjeta Destacada de FiveM Smart Group**:
  - Indicador de procesos enlazados en vivo (`GTAProcess PID 14820 ●`, `ChromeBrowser PID 19204 ●`).
  - Switch inmediato entre **Unificado** y **Pro-Split** (2 faders independientes).
- **Selector de Aplicaciones en Vivo (`+ Agregar App`)**:
  - Muestra todas las ventanas/procesos abiertos con su ícono real de Windows y un **punto verde animado en las apps que están emitiendo sonido en ese instante** (encontrás cualquier fuente en 1 segundo).
  - Switch global entre **Modo Incluir (Lista Blanca)** y **Modo Excluir ("Todo el PC excepto...")**.
- **Panel Lateral de DSP de Micrófono**:
  - Toggles y sliders con vista previa de reducción de ganancia en vivo: `RNNoise (0–100%)`, `Noise Gate (dB)`, `Compresor`, `Limitador -1dB`, `Push-to-Talk Sync`, y botón **"Escuchar Monitor (Prueba 5s)"** para calibrar tu voz sin tener que grabar un video de prueba.
- **Matriz Visual de Pistas (`T1`–`T6`)**: checkboxes claros para elegir qué fuente va a qué pista del archivo MP4 (con `T1 Master Mix` protegido por defecto).

### Vista 3: Biblioteca de Clips (`Clips`)
- **Grilla Ultra-Fluida Virtualizada** (soporta 2,000+ clips sin lag).
- **Hover Scrubbing**: al pasar el mouse horizontalmente sobre una miniatura, previsualiza el clip instantáneamente.
- **Badges Limpios en cada Tarjeta**: Juego (`FiveM`), duración (`02:14`), resolución/FPS (`1080p60`), tamaño (`84 MB`), ícono de estrella (Favorito / Protegido contra Auto-Prune) y conteo de Bookmarks (`⚑ 3`).
- **Filtros Rápidos**: Todos / FiveM / Otros Juegos / Favoritos / Instant Replays / Grabaciones Completas + barra de búsqueda + indicador de cuota de disco (`18.4 GB / 50 GB usados`).

### Vista 4: Estudio de Recorte y Post-Mezcla (`Trimmer` — al abrir un clip)
- **Reproductor Acelerado por GPU** con atajos estilo editor pro (`Espacio` Play/Pause, `J/K/L` velocidad, `I`/`O` marcar Inicio/Fin, `←`/`→` frame exacto, `B` saltar entre Bookmarks).
- **Timeline Multi-Pista con Formas de Onda (Waveforms)**:
  - Muestra la pista de video con mini-frames + las ondas de audio separadas (`FiveM`, `NUI`, `Mic`, `Discord`).
  - **Marcadores de Bookmarks (`⚑`)** visibles como agujas esmeralda clicables en la línea de tiempo.
  - **Remix de Audio Post-Grabación**: cada pista tiene su propio botón `Mute` y slider de volumen *antes de exportar* (ej. muteás a un amigo en Discord que habló encima de tu mejor clip de FiveM sin abrir Premiere).
- **Barra de Exportación de 1 Click**:
  - `Recorte Instantáneo (Sin pérdida · <0.5s)` — stream copy alineado a keyframes.
  - `Exportar con Remix de Audio (GPU)` — frame-exacto regenerando Track 1 Master Mix.
  - **`Para Discord (8 / 10 / 25 / 50 / 100 MB) + Copiar`** — calcula el bitrate exacto (SSOT), comprime al tamaño objetivo y **copia el archivo al portapapeles de Windows (`CF_HDROP`)** listo para `Ctrl+V`.
  - **Stitcher Rápido**: permite seleccionar 2 o más clips desde la Biblioteca para unirlos en un solo archivo continuo sin pérdida.
  - `Abrir en Explorador` / `Duplicar` / `Eliminar` (protegido por diálogo nativo `<dialog>`, al igual que el aviso de cierre únicamente cuando hay una exportación en curso).

### Vista 5: Ajustes + Estimador de Costo en Vivo (`Ajustes`)
Organizado en pestañas limpias: `Video`, `Replay & Grabación`, `Atajos (Hotkeys)`, `Perfiles por Juego`, `HUD & Sonidos`, `Almacenamiento`, `Actualizaciones`.
- **Panel Fijo "Impacto Estimado" (Inspirado en Ombra, mejorado)**:
  ```text
  ┌─ IMPACTO ESTIMADO EN TU PC ──────────────────────────────────┐
  │ Disco: ~9.2 GB/hora   │ Buffer RAM (2m): ~310 MB             │
  │ Encoder: NVENC (RTX)  │ Carga GPU 3D: ~0.8% (Despreciable)   │
  │ Compatibilidad: ★★★★★ (Excelente para FiveM)                 │
  └──────────────────────────────────────────────────────────────┘
  ```
- **Perfiles por Juego**: creá un perfil específico para FiveM (ej. 1080p60 CQP 20, Split Audio, Replay 2 min) que se activa automáticamente cuando `FiveM` arranca y vuelve al perfil General al cerrarlo.

### Vista 6: Novedades y Actualizador (`Changelogs`)
- Accesible desde el badge de versión en el sidebar (`v1.2.0 · Nueva versión disponible`) o automáticamente tras actualizar (con opción "No mostrar al abrir").
- **Diseño Editorial Formateado**:
  - Encabezado con número de versión, fecha y badge (`Estable` / `Beta`).
  - Secciones categorizadas con pills de color:
    - `NUEVO` (esmeralda)
    - `FIVEM` (violeta/cian distintivo)
    - `RENDIMIENTO` (dorado/verde con delta ej. `-4 MB RAM`)
    - `CORRECCIÓN` (azul cielo)
  - Acordeón opcional `"Detalles técnicos y hashes SHA-256"` para usuarios avanzados.
  - Navegador de historial completo de versiones anteriores.
  - Barra de progreso de descarga con velocidad (`MB/s`), verificación criptográfica `Ed25519 ✓` y botón **"Reiniciar e Instalar"** (o **"Instalar cuando termine la grabación"** si estás grabando en ese momento).

---

## 5. HUD Pill Cero-Hook (Opcional en Juego)

Renderizado por `mamba-hud` (Direct2D + DirectComposition, ventana `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE`):
- **Posición configurable**: cualquiera de las 4 esquinas + offset en píxeles + escala (`S / M / L`) + opacidad (`20–100 %`).
- **Auto-ocultamiento inteligente**: en modo Replay armado puede permanecer oculto y aparecer solo `2.5 s` como toast cuando guardás un clip (`✓ Clip guardado · 02:00 · FiveM`) o colocás un Bookmark (`⚑ Marcador #2`).
- **Nunca visible en la grabación** (excluido automáticamente de WGC mediante `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)`!).

---

## 6. Asistente de Primera Vez (Onboarding de 30 Segundos)

Al abrir Mamba por primera vez, un flujo limpio de **3 pasos sin cuentas**:
1. **Detección de Hardware**: Mamba detecta tu GPU (ej. *NVIDIA RTX 4070 — NVENC AV1/HEVC/H.264*), tu monitor y te sugiere automáticamente la configuración óptima de calidad/consumo.
2. **Audio Rápido**: Detecta tu micrófono (con barra VU en vivo para probar RNNoise al instante), activa el **Perfil Inteligente de FiveM** y **Discord** con un click.
3. **Carpeta y Hotkeys**: Elegís dónde guardar tus clips, cuota máxima de disco (ej. `50 GB`), y confirmás tus teclas (`F8` Replay, `Alt+F9` Grabar). ¡Listo para jugar!
