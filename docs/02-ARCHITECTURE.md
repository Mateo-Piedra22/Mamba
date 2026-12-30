# 02 — Arquitectura Técnica del Sistema

Este documento define la arquitectura de ingeniería de **Mamba**, diseñada para alcanzar un consumo de recursos igual o inferior a Ombra durante el juego, manteniendo la riqueza visual y productividad de un estudio moderno.

---

## 1. Decisión Arquitectónica Central: Modelo Dual-Process

El mayor error de grabadores modernos (Medal, Outplayed, apps Electron/Tauri mal diseñadas) es mantener un motor web/Chromium cargado en memoria mientras el usuario juega. Incluso un WebView2 "oculto" en Tauri retiene **80–150 MB de RAM** y varios procesos auxiliares de GPU.

**Solución de Mamba — Separación Total Daemon / UI:**

```mermaid
flowchart LR
    subgraph OS["Windows 10/11 (Mientras Jugás — Cero WebView2)"]
        TRAY["System Tray + Hotkeys"] --> DAEMON["mamba-daemon.exe\n(Rust Nativo Puro)\n~12–25 MB RAM | <0.8% CPU"]
        WGC["WGC / DXGI\nID3D11Texture2D"] --> DAEMON
        WASAPI["WASAPI Process Loopback\nFiveM + Discord + Mic"] --> DAEMON
        DAEMON --> HWENC["NVENC / AMF / QSV\n(Zero-Copy GPU)"]
        HWENC --> RING["GOP Replay Ring\n(RAM o NVMe)"]
        HWENC --> MUX["Crash-Safe fMP4 / MKV\nWriter"]
        DAEMON --> HUD["DirectComposition HUD Pill\n(Opcional, Cero Hook)"]
    end

    subgraph STUDIO["Bajo Demanda (Solo cuando abrís la app)"]
        UI["mamba-ui.exe\n(Tauri v2 + React 19 + Tailwind v4)\nBiblioteca, Mixer, Trimmer, Changelogs"]
    end

    DAEMON <-->|"Named Pipe (IPC)\n+ Shared Memory (VU Meters)"| UI
```

### Por qué Dual-Process gana en todos los frentes
1. **0 MB de UI mientras jugás**: Cuando cerrás la ventana de Mamba, `mamba-ui.exe` **finaliza su proceso completamente**. Windows recupera el 100 % de la RAM y los handles de GPU de WebView2 (eliminando además cualquier bug histórico de fugas COM al destruir/recrear webviews dentro del mismo proceso).
2. **Aislamiento Total de Fallos**: Si WebView2 o el reproductor de la biblioteca se traban abriendo 200 clips, **`mamba-daemon.exe` no pierde ni un solo fotograma** de tu partida en FiveM.
3. **Arranque Instantáneo con Windows**: Al iniciar sesión en Windows, solo arranca `mamba-daemon.exe` en **< 80 ms** directamente al System Tray.
4. **Estudio de Nivel Profesional**: Cuando abrís la interfaz (click en Tray o hotkey `Alt+M`), `mamba-ui.exe` se abre en ~200–350 ms conectado al daemon por Named Pipe, mostrándote VU meters en tiempo real, biblioteca con previews, editor multi-pista y changelogs.

---

## 2. Stack Tecnológico Seleccionado

| Capa | Tecnología | Justificación Técnica |
| :--- | :--- | :--- |
| **Core & Daemon** | **Rust (Edition 2024, MSRV 1.85+)** | Rendimiento C/C++ sin garbage collector, seguridad de memoria en buffers concurrentes lock-free, bindings oficiales `windows` de Microsoft. |
| **Captura Video** | `windows` crate (WGC + DXGI Desktop Duplication) | Acceso directo a `ID3D11Texture2D` sin copias a RAM del host. 0 inyección de DLLs. |
| **GPU Processing** | Direct3D 11 (`ID3D11VideoProcessor` + HLSL Compute) | Conversión BGRA→NV12/P010, escalado Lanczos/Bicubic, corrección 4:3 Stretched y HDR→SDR Tone-Mapping íntegramente en GPU. |
| **Encoders Video** | NVENC / AMF / QSV vía Media Foundation Async MFT (`IMFTransform` + `IMFDXGIDeviceManager`) | Unifica NVIDIA, AMD e Intel sobre superficies D3D11 zero-copy con binario minúsculo (sin empaquetar 80 MB de FFmpeg completo). No hay backends SDK directos ni exposición de LUID por adaptador. |
| **Motor de Audio** | WASAPI (`IAudioClient3`, `ActivateAudioInterfaceAsync` Process Loopback) | Captura por PID / árbol de procesos y sesiones de audio sin drivers virtuales externos. |
| **DSP & Audio Enc** | `nnnoiseless` (RNNoise puro Rust) + DSP propio biquad/gate/comp/limiter + AAC (Media Foundation AAC MFT) / Opus (`audiopus` o `opus`) | Latencia <10 ms, consumo CPU despreciable, máxima compatibilidad con MP4/Discord. |
| **Muxing & Trim** | Muxer propio / `oxideav-mp4` (**fMP4** crash-safe) + Matroska opcional + Remuxer/Trimmer nativo (o `ffmpeg` micro-build solo si se necesita para filtros complejos) | Escritura por fragmentos (`moof`+`mdat`) cada 1–2 s: inmune a crashes de FiveM o cortes de luz. |
| **UI de Escritorio** | **Tauri v2 + React 19 + TypeScript + Vite 6 + Tailwind CSS v4** | Interfaz fluida a 60/120 FPS, ecosistema moderno, tamaño de paquete reducido (~8–12 MB total), destrucción completa del proceso al cerrar. |
| **HUD Overlay** | Win32 + Direct2D + DirectComposition (`WS_EX_LAYERED \| WS_EX_TRANSPARENT \| WS_EX_TOPMOST`) | Cero hook a DirectX/Vulkan del juego; <1 MB VRAM; invisible para anti-cheats. |
| **IPC & Estado** | Windows Named Pipes (`\\.\pipe\mamba-v1`) con **MessagePack / JSON-RPC** + Memoria Compartida (`CreateFileMappingW`) para niveles VU (60 Hz) | Cero overhead de sockets HTTP; los medidores de audio no generan asignaciones ni tráfico serializado en el pipeline de audio. |
| **Base Local** | **SQLite** (`rusqlite` en modo WAL) + `config.toml` legible por humanos | Índice instantáneo de miles de clips, tags, bookmarks y métricas sin servidor externo. |
| **Empaquetado & Updates** | NSIS Installer (`.exe`) + Portable `.zip` + Updater nativo firmado con **Ed25519** sobre GitHub Releases | Instalador <15 MB, actualización atómica in-app con rollback automático si falla la verificación. |

---

## 3. Estructura del Repositorio (Cargo Workspace + UI)

```text
Mamba/
├── AGENTS.md                        # Reglas maestras para desarrolladores y agentes IA
├── README.md                        # Portada del proyecto
├── CHANGELOG.md                     # Historial fuente (parseado también por releases)
├── Cargo.toml                       # Cargo workspace raíz
├── assets/
│   └── brand/                       # Logos SVG, íconos de tray, app icon, banners
├── styles/
│   └── tokens.css                   # Tokens oficiales del Design System (Obsidian & Venom)
├── docs/                            # Especificaciones completas (01 a 08)
├── crates/
│   ├── mamba-common/                # Tipos compartidos, config, IPC schema, errores, logging
│   ├── mamba-capture/               # WGC + DXGI Desktop Duplication + D3D11 VideoProcessor/Shaders
│   ├── mamba-audio/                 # WASAPI Loopback, FiveM Process Family Resolver, DSP, Mixer
│   ├── mamba-encode/                # MFT Hardware Encoders (NVENC/AMF/QSV) + AAC/Opus
│   ├── mamba-mux/                   # Crash-Safe Fragmented MP4 (fMP4) + MKV + Stream-Copy Trimmer
│   ├── mamba-replay/                # Circular GOP Ring Buffer (RAM & Hybrid NVMe) + Prepend Engine
│   ├── mamba-watcher/               # Monitor de procesos (FiveM/Juegos), Auto-Profile, Hotkeys
│   ├── mamba-hud/                   # DirectComposition Click-Through Status Pill & Toasts
│   ├── mamba-updater/               # Verificador GitHub Releases + Ed25519 + Changelog parser
│   ├── mamba-plugins/               # Runtime de Add-ons opt-in y API de hooks
│   └── mamba-daemon/                # Binario residente ultra-liviano (tray + orquestador)
├── apps/
│   └── mamba-ui/                    # App Tauri v2 + React 19 + TypeScript + Tailwind v4
│       ├── src/                     # Frontend Studio UI
│       └── src-tauri/               # Shell mínimo Tauri conectado por IPC a mamba-daemon
├── installer/                       # Scripts NSIS (.nsi), manifest Windows, iconos .ico
└── .github/
    └── workflows/                   # CI (check/test/bench), Release (.exe + latest.json + sig)
```

---

## 4. Pipeline de Video Zero-Copy (Detalle de Bajo Nivel)

El secreto para que Mamba no robe FPS en FiveM es que **ningún píxel sin comprimir atraviesa el bus PCIe hacia la RAM del sistema**:

```mermaid
sequenceDiagram
    participant Game as FiveM / Juego (GPU)
    participant Cap as mamba-capture (WGC / DXGI)
    participant Proc as D3D11 VideoProcessor / Shader
    participant Enc as HW Encoder (NVENC/AMF/QSV)
    participant Ring as GOP Ring / fMP4 Muxer

    Game->>Cap: Present() → Frame listo en VRAM
    Cap->>Proc: ID3D11Texture2D (BGRA8 / RGBA16F HDR) [0 bytes CPU]
    Note over Proc: Escala + Stretch 4:3→16:9 + HDR→SDR + BGRA→NV12 (GPU)
    Proc->>Enc: ID3D11Texture2D (NV12) vía IMFDXGIDeviceManager
    Note over Enc: Codificación en chip dedicado (NVENC/VCN/QSV)
    Enc->>Ring: Paquete comprimido NAL (H.264/HEVC/AV1) + QPC Timestamp
    Note over Ring: Solo unos pocos KB pasan a RAM del CPU
```

### Detalles Críticos de Implementación
1. **D3D11 Device Dedicado con `D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT`**:
   - Habilitar protección multihilo (`ID3D11Multithread::SetMultithreadProtected(true)`).
   - Pool fijo de **4 a 6 texturas NV12/P010 pre-asignadas en VRAM** (`CPUAccessFlags = 0`, retorno automático por RAII `PooledGpuTexture`, cero alocaciones por frame).
2. **Sincronización Temporal Unificada (Zero A/V Drift)**:
   - Toda muestra de video y todo bloque de audio se marca con el reloj monotónico de Windows **`QueryPerformanceCounter` (QPC)** convertido a unidades de `100 ns` (`Hns(i64)`) relativas a `session_start_qpc`, y serializado en `fMP4` con escala `90_000 Hz` (divisor entero exacto de `30/60/90/120/144/240 FPS`).
   - En sesiones de 4+ horas en FiveM, si el juego tiene FPS variables (VFR), el muxer respeta timestamps reales (o aplica CFR opcional mediante duplicación de referencia en GPU, nunca bloqueando al juego).
3. **Resolución Estirada (Stretched Resolution Fix para FiveM PvP)**:
   - Si el jugador juega FiveM en `1440x1080` (4:3) estirado en monitor 16:9, WGC entrega `1440x1080`.
   - El `ID3D11VideoProcessor` (o shader HLSL) mapea el rectángulo origen `1440x1080` al rectángulo destino `1920x1080` (`StretchTo16x9`) en menos de **0.08 ms de GPU**, sin barras negras.
4. **HDR a SDR Tone-Mapping Automático**:
   - Si WGC entrega formato `DXGI_FORMAT_R16G16B16A16_FLOAT` (Windows HDR / Auto-HDR activo), un shader HLSL aplica tone-mapping ACES con clamp de NaN/Inf a SDR Rec.709 en NV12 (`hdr_to_sdr`, o siempre para H.264); con HEVC/AV1 y `hdr_to_sdr = false` se entrega P010 de 10 bits. La decisión es única en `CaptureFormatDecision::decidir` (`mamba-common`).
5. **Eliminación del Borde Amarillo de WGC**:
   - En Windows 11 (Build 22000+), activar `GraphicsCaptureSession::SetIsBorderRequired(false)`. Si WGC no está soportado al crear la fuente, `WindowsCaptureSource` hace fallback a DXGI Desktop Duplication con recorte validado a las coordenadas DWM de la ventana; no hay conmutación en caliente entre backends.

---

## 5. Motor de Instant Replay (GOP Ring Buffer) y Prepend

### Cómo funciona sin comer RAM
En lugar de almacenar frames crudos (que ocuparían decenas de GB), Mamba almacena **paquetes ya codificados por la GPU** agrupados por **GOP (Group of Pictures)**, comenzando siempre en un *IDR Keyframe* (cada 1 o 2 segundos):

| Calidad / Bitrate | 30 s | 1 min | 2 min | 5 min | 10 min |
| :--- | :---: | :---: | :---: | :---: | :---: |
| 1080p60 — 15 Mbps | ~56 MB | ~112 MB | ~225 MB | ~562 MB | ~1.12 GB |
| 1080p60 — 25 Mbps | ~94 MB | ~187 MB | ~375 MB | ~937 MB | ~1.87 GB |
| 1440p60 — 35 Mbps | ~131 MB | ~262 MB | ~525 MB | ~1.31 GB | ~2.62 GB |

- **Modo RAM Ring (Default para ≤ 5 min)**: 0 escrituras al SSD mientras jugás (protege la vida útil de tu NVMe!). Al apretar `F8` (Guardar Replay), se vuelcan los GOPs completos más las muestras AAC/Opus sincronizadas en un archivo `.mp4` en **< 100 ms**.
- **Modo Híbrido / Disco Ring (Opcional para 5–15 min o PCs con ≤ 16 GB RAM)**: escribe segmentos temporales rotativos en una carpeta caché en SSD/HDD y los ensambla instantáneamente al guardar el clip, consumiendo **< 20 MB de RAM**.
- **Prepend Buffer (Replay → Full Rec)**: al iniciar grabación completa (`Alt+F9`) con la opción activada, el `fMP4 Muxer` escribe primero los GOPs de los últimos `N` segundos del Replay Ring (ajustando los timestamps base a `0`) y luego continúa recibiendo paquetes en vivo del encoder sin perder ni un fotograma de transición.

---

## 6. Contenedor Crash-Safe (`fMP4`) y Recuperación

Un archivo MP4 tradicional escribe su índice (`moov` atom) recién al cerrar la grabación; si FiveM crashea con BSOD o se corta la luz, el video queda corrupto e ilegible.

**Estrategia de Mamba:**
1. **Fragmented MP4 (`fMP4`) por defecto**:
   - Cabecera inicial (`ftyp` + `moov` vacío de inicialización) escrita al abrir el archivo.
   - Cada **2 segundos** (alineado a Keyframe IDR), Mamba hace flush de un fragmento independiente (`moof` + `mdat`) a disco.
   - Si el sistema muere abruptamente, **el archivo ya es reproducible** en VLC, Windows Media Player, Discord, Premiere y DaVinci Resolve, perdiendo como máximo los últimos ≤ 2 segundos en vuelo.
2. **Remux Opcional a Fast-Start MP4 (`moov` al inicio)**:
   - Al detener una grabación normalmente, si el usuario lo prefiere (o al exportar/recortar para Discord), un paso *stream-copy* instantáneo (sin recodificar) genera un MP4 clásico con `faststart` optimizado para preview instantáneo en web/Discord.
3. **Recuperador al Arrancar**:
   - Al iniciar `mamba-daemon`, escanea la carpeta temporal por grabaciones interrumpidas (`*.mamba.part`), finaliza el último fragmento válido, lo indexa en SQLite y notifica al usuario: *"Se recuperó tu grabación de FiveM de 42 min tras el cierre inesperado"*.

---

## 7. Presupuestos de Rendimiento (Performance Budgets)

Estos límites son **bloqueantes en CI y en pruebas de aceptación** (ver `05-PROTOCOLS-AND-STANDARDS.md`):

| Escenario | RAM Máxima (`mamba-daemon`) | CPU Máxima (Ryzen 5 / i5 moderno) | GPU 3D Impacto | Frames Perdidos |
| :--- | :---: | :---: | :---: | :---: |
| **Idle en Tray (sin juego)** | ≤ 15 MB | < 0.1 % | 0 % | N/A |
| **Instant Replay 1080p60 (2 min, Disk Ring)** | ≤ 30 MB | < 0.8 % | < 1.5 % | < 0.05 % |
| **Instant Replay 1080p60 (2 min, RAM Ring 20 Mbps)** | ≤ 340 MB *(300 MB buffer + 40 MB app)* | < 0.8 % | < 1.5 % | < 0.05 % |
| **Grabación 1080p60 + 4 pistas audio + RNNoise** | ≤ 45 MB | < 1.5 % | < 1.5 % | < 0.05 % |
| **UI Abierta (`mamba-ui.exe` — Biblioteca 500 clips)** | ≤ 140 MB *(solo mientras está abierta)* | < 2 % en idle | Hardware accel | N/A |
| **Tamaño del Instalador `.exe`** | **≤ 15 MB** | — | — | — |

---

## 8. Seguridad y Compatibilidad Anti-Cheat

| Aspecto | Implementación en Mamba |
| :--- | :--- |
| **Inyección de DLLs** | **NUNCA.** Cero `SetWindowsHookEx` intrusivos en procesos de juego, cero hooking de `IDXGISwapChain::Present`. |
| **Anti-Cheats (FiveM Adhesive, EAC, BattlEye, Vanguard, Ricochet)** | 100 % compatible. WGC, DXGI Desktop Duplication y WASAPI Loopback son APIs públicas y autorizadas de Windows. |
| **Red / Telemetría** | Cero tráfico saliente salvo consultas explícitas de actualización a GitHub Releases (desactivables en Ajustes). |
| **Permisos Windows** | Corre sin requerir privilegios de Administrador en el 99 % de los casos (solo necesita elevación opcional si el usuario quiere capturar una app ejecutada como Admin con hotkeys globales bajo UIPI). |

---

## 9. Protocolo SSOT (Single Source of Truth)

Ningún dato, contrato, cálculo, regla de negocio ni token visual puede definirse en dos lugares sin verificación automatizada. Esta matriz es **ley obligatoria** en todo el repositorio:

| Dominio | Única Fuente de Verdad (SSOT) | Regla de Cumplimiento |
| :--- | :--- | :--- |
| **Contratos IPC y Tipos de Dominio** | `crates/mamba-common/src/ipc.rs` + `fixtures/vectores_paridad.json` | La capa TS (`apps/mamba-ui/src/lib/ipc.ts`) refleja exactamente el contrato y se valida en CI con `scripts/verificar-ipc.mjs`. Prohibido usar strings mágicos de métodos IPC en componentes React. |
| **Constantes de Protocolo y Presupuestos** | `crates/mamba-common/src/constants.rs` | Nombres de Named Pipe, `magic` de Shared Memory, versión IPC y límites viven aquí una sola vez. |
| **Cálculos de Costo, Buffer y Bitrate Discord** | `crates/mamba-common/src/costos.rs` (espejo validado en `apps/mamba-ui/src/lib/costos.ts`) | Ambos pasan los mismos vectores en `fixtures/vectores_paridad.json`. Prohibido calcular `GB/h` o bitrate inline en JSX. |
| **Configuración Persistente** | `config.toml` versionado (`schema_version`), propiedad exclusiva de `mamba-daemon` | `mamba-ui` jamás escribe `config.toml` ni `mamba.db` directo a disco; toda mutación pasa por IPC (`config.update`). |
| **Estado Vivo de Captura / Replay** | Máquina de Estados (`DaemonStateMachine`) en `mamba-daemon` | La UI proyecta el estado recibido por IPC; prohibido deducir si está grabando con flags locales desincronizados. |
| **Reglas de Familias de Audio (FiveM / Discord)** | `profiles/app_families.toml` (+ overrides del usuario en `%LOCALAPPDATA%\Mamba\`) | Prohibido hardcodear regex o nombres `FiveM_b*_GTAProcess.exe` en otros crates o en la UI. |
| **Esquema SQLite** | Migraciones versionadas secuenciales (`crates/mamba-daemon/migrations/001_*.sql` … `003_*.sql`), `PRAGMA user_version` y checksum SHA-256 en `schema_migrations` | Prohibido ejecutar DDL (`CREATE TABLE`/`ALTER TABLE`) disperso fuera del migrador; toda migración es transaccional, idempotente y rechaza versiones futuras o SQL alterado. |
| **Sistema Visual y Tokens** | `styles/tokens.css` | Prohibido cualquier color literal (`#...`, `rgb(...)`, `hsl(...)`) o duración mágica fuera de `tokens.css` (bloqueado por `scripts/verificar-ui.mjs`). |
| **Changelogs y Notas de Release** | `CHANGELOG.md` (Keep a Changelog) | Fuente única desde la cual CI genera `latest.json` y el historial offline in-app. |

---

## 10. Patrones de Diseño Obligatorios por Capa

### A. Arquitectura Hexagonal (Ports & Adapters) y Grafo Acíclico de Crates (DAG)
- **`mamba-common`** es la única hoja raíz (cero dependencias de otros crates internos).
- Los crates de dominio (`mamba-capture`, `mamba-audio`, `mamba-encode`, `mamba-mux`, `mamba-replay`, `mamba-watcher`, `mamba-hud`, `mamba-updater`, `mamba-plugins`) **NO dependen entre sí**: solo dependen de `mamba-common`.
- **`mamba-daemon`** es el único **Composition Root** que instancia y conecta los adaptadores reales.
- Todo crate con APIs Win32/COM/GPU expone **traits de puerto** (`FrameSource`, `VideoEncoder`, `AudioCaptureBackend`, `ProcessInspector`, `HudRenderer`) con:
  1. Adaptador real de producción encapsulado en `sys/`.
  2. Adaptador *Fake / In-Memory* para ejecutar tests deterministas en CI sin GPU física ni FiveM abierto.

### B. Patrones Obligatorios en Rust (`crates/*`)
| Patrón | Dónde se Aplica | Por qué es Obligatorio |
| :--- | :--- | :--- |
| **Finite State Machine (FSM) / Type-State** | Ciclo de grabación (`Idle → ReplayArmed → Recording → Finalizing`) y Auto-Updater (`Idle → Checking → Downloading → Verifying → DeferredWait → Applying`) | Hace imposibles en compilación transiciones ilegales (ej. reiniciar para actualizar mientras graba). |
| **Newtype Pattern** | `Hns(i64)`, `Samples(u64)`, `Milliseconds(u64)`, `BitrateKbps(u32)`, `Decibels(f32)`, `Pid(u32)`, `TrackIndex(u8)` | Elimina errores de unidades (100 ns vs ms, bits vs bytes) y garantiza aritmética temporal exacta sin drift. |
| **RAII / Drop Guard** | `ComGuard`, `HandleGuard`, `MappedViewGuard`, `MmcssGuard`, `SingleInstanceMutexGuard` | Garantiza liberación determinista de handles Win32/COM incluso ante retornos anticipados con `?`. |
| **Strategy Pattern** | Captura (`WGC` vs `DXGI`), Encoders (`NVENC` / `AMF` / `QSV`), Replay (`RAM Ring` vs `Disk Ring`) | Permite fallback automático y selección por perfil sin condicionales espagueti. |
| **Static Pipeline (Zero-Alloc Chain)** | Cadena DSP del micrófono (`HighPass → RNNoise → NoiseGate → Compressor → TruePeakLimiter`) | Composición estática sin `Box<dyn Trait>` ni alocaciones en el callback WASAPI. |
| **Bounded Channels + SPSC Lock-Free Ring** | Comunicación Captura → Encoder → Muxer y WASAPI → Mixer | Backpressure explícito y acotado: si un disco se traba, jamás explota la RAM. |
| **Repository + Unit of Work** | `ClipRepository`, `BookmarkRepository`, `ProfileRepository` sobre SQLite WAL | SQL parametrizado centralizado, transacciones atómicas y FKs siempre indexadas. |

### C. Patrones Obligatorios en Frontend (`apps/mamba-ui`)
| Patrón | Dónde se Aplica | Por qué es Obligatorio |
| :--- | :--- | :--- |
| **Unidirectional Daemon Mirror Store** | Store único sincronizado vía `daemon.status` + eventos push `event.*` | Evita estados contradictorios entre vistas (`Captura`, `Audio`, `Clips`, `Ajustes`). |
| **Container / Presentational + Domain Hooks** | `useDaemonState`, `useAudioMixer`, `useClipLibrary`, `useUpdater` | Separa la capa IPC de los componentes visuales puros (fácil de testear con Vitest). |
| **Ref-Driven Canvas Rendering (60 Hz)** | Medidores VU estéreo, waveforms y playhead del Trimmer | 0 re-renders de React a 60 Hz; CPU mínima mientras la UI está abierta. |
| **Compound Components + Primitives** | `Panel`, `Fader`, `Badge`, `Modal`, `Kbd`, `Toast` basados en `tokens.css` | Consistencia visual absoluta en todas las vistas y accesibilidad WCAG 2.2 AA+ centralizada. |
| **Explicit Error Boundary + Fallback UI** | Raíz de la app y por vista crítica (Trimmer / Biblioteca) | Un error puntual de renderizado nunca deja una pantalla en blanco ni afecta al daemon. |

### D. Durabilidad SQLite y Límites de Memoria en Studio (remediación F01)
- **WAL + `synchronous = FULL` + `journal_size_limit = 16 MiB`**: garantiza durabilidad de metadatos confirmados ante corte de energía y acota el crecimiento del `-wal`; al apagar el daemon se ejecuta `PRAGMA wal_checkpoint(TRUNCATE)` y se re-verifica `foreign_keys = ON` tras cada migración.
- **Estudio en streaming**: ni `library.get_clip_detail`, ni `studio.export_clip`, ni `studio.stitch_clips` cargan clips completos en RAM. Un lector ISO-BMFF incremental procesa `ftyp`/`moov` y un fragmento `moof`+`mdat` a la vez hacia un archivo temporal con topes explícitos (`256 MB` detalle, `512 MB` export/stitch, `16` clips), publicado de forma atómica sin sobrescribir destinos existentes.
- **Auto-Prune transaccional sobre tamaño real**: consulta `metadata().len()` en disco y solo elimina la fila SQLite si el borrado físico tuvo éxito o el archivo ya no existía; ante fallo de permisos conserva la fila y reporta el error.

### E. Pipeline de Video y Contenedor fMP4 (remediación F03)
- **Zero-Copy de píxeles con lease de superficie**: la captura retiene su slot VRAM (`GpuSurfaceLease`) hasta que el encoder hardware libera el cuadro; el device D3D11 se crea en el adaptador dueño del monitor del `CaptureTarget`. No hay copia `VRAM→CPU` en la ruta de grabación, aunque sí se crean descriptores COM y un `Vec<u8>` por paquete comprimido para la cola del muxer.
- **Captura WGC/DXGI**: WGC soporta `RGBA16F` HDR, frames y tokens RAII, recreación de `ID3D11VideoProcessor` al redimensionar y errores HRESULT propagados; DXGI falla explícitamente si el monitor objetivo no existe, detecta HDR real del monitor objetivo vía `IDXGIOutput6` y lo alimenta en `CaptureFormatDecision`, reconstruye el procesador ante `DXGI_ERROR_ACCESS_LOST`, usa límites DWM con DPI awareness V2 y clasifica `DEVICE_REMOVED/HUNG/RESET` y sesión desconectada. El cursor y el tone-mapping DXGI HDR no están compuestos; WGC no solicita `DirtyRegionMode` ni `MinUpdateInterval`.
- **Encoder Media Foundation**: un único `ProcessOutput` por `METransformHaveOutput`, reintento tras `MF_E_TRANSFORM_STREAM_CHANGE`, crecimiento de buffer ante `MF_E_BUFFERTOOSMALL`, espera acotada con `MEError`, `drain` con `END_STREAMING`, verificación de `ICodecAPI` y `force_keyframe`; fallback explícito `P010→NV12` exponiendo el formato efectivo al muxer. El tipo de salida y el sequence header se leen tras `SetInputType`; H.264+P010 se rechaza; los parameter sets en banda evitan conflictos de color con el blob del driver.
- **Muxer y Studio**: escritura atómica `.mamba.part` + `sync_data` + rename sin duplicar el sufijo, rechazo de fMP4 solo-audio y de primer cuadro no keyframe, fragmentos cerrados en keyframe con cotas de muestras/bytes por fragmento, stems AAC/Opus habilitados, `chpl` truncado en límites UTF-8 y descriptores `esds`/`btrt` con longitudes variables; cajas 64-bit, validación de `data_offset` negativo y parser fMP4 acotado que acepta `largesize`/archivos de terceros sin reservas por `count`. La exportación frame-exact conserva el GOP completo desde el IDR anterior, re-basa todas las pistas a un ancla común, valida recortes desde keyframe real y rechaza objetivos Discord inalcanzables sin truncar; el Stitcher valida compatibilidad y el init completo. **Remix y waveforms reales**: puertos `BackendAudioPcm`/`PcmDecoder`/`PcmEncoder` en `mamba-mux`, backend AAC-LC Media Foundation en `mamba-encode` inyectado por el daemon; el remix decodifica PCM, mezcla stems con ganancias/mute/limitador y re-codifica Track 1 Master Mix real; las waveforms salen de PCM decodificado por pista y sin backend devuelven error explícito (`waveforms_available=false`). Limitaciones vigentes: Opus sin decoder/encoder PCM en el backend MF (error explícito), latencia AAC de ≤1 frame (21,3 ms), no hay CFR pacer estricto ni reconstrucción total del device ante pérdida, y la detección de encoders informa el MFT provisto por el driver sin publicar capacidades ni LUID.

### F. Replay, Recuperación Crash-Safe y Watcher (remediación F04)
- **Replay Ring**: `.mgop` con validación de IDR/metadatos/CRC-32 rápido, `size==0` y `largesize`, DTS no negativos, `clear()` completo, evicción por presupuestos de bytes (RAM/disco) y por duración, escritura `.mgop` asíncrona con *ack*/rollback y degradación a RAM ante disco lleno/cuota, prefijo de sesión validado `[A-Za-z0-9_-]`, limpieza global de `.mgop/.tmp` huérfanos, borrado tolerante que conserva la entrada si falla `remove_file`, y volcado planarizado con `DumpPlan` (`planificar_dump` captura sólo metadatos/referencias y `for_each_gop`/`for_each_paquete` leen GOP por GOP con tope de bytes). `replay.save` del daemon usa `DumpPlan` fuera del mutex de control y `ReplayWorker`/`ReplayIngesta` implementa el actor SPSC sin lock del ring (en migración de cableado en el daemon).
- **Capturas y Prepend**: PNG con DEFLATE real (`flate2`), WebP `VP8L` literal documentado (sin LZ77), nombre único por timestamp+contador sin sobrescritura, escritura atómica `tmp+sync+rename`, sanitización de `file_stem` contra path traversal y nombres reservados de Windows, límite de píxeles/DPI y stride tipados, `pHYs` opcional; Prepend con modo de reloj explícito (`Detectar/Continuo/Reiniciado`), flujo intercalado por PTS, clamping a no-negativos y casos borde de snapshot vacío.
- **Recovery y Watcher**: recuperación `.mamba.part` en streaming con `LectorFmp4Streaming` de `mamba-mux` (sin leer el archivo completo), cuarentena de irrecuperables para no re-escanearlos, tolerancia a errores de carpeta; FiveM nunca cede prioridad a perfiles genéricos, privacidad pausa sin foco, `path_contains` con `exe_path`, re-detección por cambio de PID, cola acotada de eventos con reintento, polling adaptativo 150 ms con juego activo, fail-open de privacidad tras 5 fallos, PTT con modificadores/repeticiones/KeyUp real, combos reservados rechazados y reporte de registro de hotkeys.
- **HUD y paths**: tokens alineados con `styles/tokens.css`, brushes Direct2D persistentes, bloqueo en `recv()` sin wakeups a 250 ms en idle, coalescing de planes idénticos; validación OneDrive con canonicalización de mejor esfuerzo (junctions/symlinks/ancestros no existentes).
- **Limitaciones vigentes F04**: el actor SPSC `ReplayIngesta`/`ReplayWorker` está implementado y probado en `mamba-replay`, pero el daemon conserva el ring bajo su mutex de control en la ruta incremental de cableado; WebP no implementa compresión LZ77; el TTL activo del watcher (`150 ms`) refresca la enumeración en cada sondeo mientras haya juego activo.

---

## 11. Decisiones Arquitectónicas Registradas (ADRs)

Toda decisión estructural importante (cambio de contenedor, backend de captura, protocolo IPC o framework UI) debe documentarse como un **ADR** en `docs/adr/NNNN-titulo.md` usando la plantilla `docs/adr/0000-plantilla-adr.md`:
- `docs/adr/0001-arquitectura-dual-process-y-zero-copy.md`
- `docs/adr/0002-audio-multiproceso-wasapi-fivem.md`
