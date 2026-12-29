# Changelog

Todos los cambios notables de **Mamba** se documentan en este archivo siguiendo [Keep a Changelog](https://keepachangelog.com/es-ES/1.1.0/) y [Versionado Semántico](https://semver.org/lang/es/).

Este archivo también es la fuente oficial que utiliza el pipeline de GitHub Releases para generar `latest.json` y renderizar la pantalla de **Novedades** dentro de la aplicación.

---

## [Unreleased] — Fase M1 Completada (Pipeline de Video Zero-Copy GPU y fMP4 Crash-Safe)

### Nuevo (Fase M1)
- **Crate `mamba-capture` (Zero-Copy GPU D3D11 / WGC / DXGI)**:
  - Dispositivo D3D11 multihilo dedicado (`D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT`, `ID3D11Multithread`) con pool fijo pre-asignado de 4–6 texturas NV12/P010 en VRAM (`CPUAccessFlags = 0`, retorno RAII `PooledGpuTexture`, cero alocaciones por cuadro y 0 bytes sin comprimir al CPU).
  - Backend primario **Windows Graphics Capture (WGC)** con `CreateFreeThreaded`, `IsBorderRequired(false)` en Windows 11, toggle de cursor y manejo de redimensionado.
  - Backend secundario / fallback **DXGI Desktop Duplication** (`IDXGIOutputDuplication`) con recuperación transparente de `DXGI_ERROR_ACCESS_LOST`, lectura de `dirty rects` sobre buffers pre-asignados y crop por ventana.
  - Procesamiento 100 % GPU mediante `ID3D11VideoProcessor` (escalado, Rec.709, **Stretched Fix 4:3 → 16:9** para FiveM PvP sin barras negras) + compute shader HLSL `cs_5_0` para **tone-mapping ACES Filmic HDR (`RGBA16F`) → SDR** en VRAM.
  - Reloj monotónico exacto `QpcClock` (`QueryPerformanceCounter` → `Hns(i64)` sin drift) y enumerador nativo Win32 de monitores y ventanas (`WindowsTargetEnumerator`), más puertos hexagonales y adaptadores *Fake* para CI.
- **Crate `mamba-encode` (Media Foundation Async MFT Hardware)**:
  - Detección automática de encoders hardware disponibles (NVIDIA NVENC, AMD AMF, Intel QSV) vía `MFTEnumEx`.
  - Ingesta directa Zero-Copy de `ID3D11Texture2D` vía `IMFDXGIDeviceManager` y `MFCreateDXGISurfaceBuffer`.
  - Soporte H.264, HEVC (H.265) y AV1; modos CQP, VBR y CBR; tasas `30/60/90/120/144/240 FPS`; GOP/Keyframe interval configurable (default 2 s) y baja latencia sin B-frames.
- **Crate `mamba-mux` (`#![forbid(unsafe_code)]`, fMP4 Crash-Safe)**:
  - Escritor ISO-BMFF **Fragmented MP4 (`fMP4`)** en Rust puro (`ftyp` + `moov` + `moof`/`mdat` cada `<= 2 s` alineado a Keyframe IDR, escala `90_000 Hz`, soporte `avcC`/`hvcC`/`av1C` y normalización Annex-B/OBU).
  - Escritura I/O desacoplada en hilo dedicado (`AsyncFmp4Muxer`) sobre canal acotado (`sync_channel`) con backpressure no bloqueante y `flush()` por fragmento.
  - Inspector estructural `inspeccionar_fmp4` y verificador de recuperación tras truncado abrupto (`truncar_y_validar_fmp4`).
- **Orquestación en `mamba-daemon` + Panel de Prueba en `mamba-ui`**:
  - Nuevo comando IPC SSOT `capture.list_targets` + implementación real de `capture.start_recording` y `capture.stop_recording` (con indexado automático en SQLite WAL y atajo global `Alt+F9`).
  - Panel de prueba M1 (`RecordingTestPanel`) en `mamba-ui` para listar monitores/ventanas/encoders HW, elegir WGC/DXGI, codec, FPS, Stretched 4:3→16:9, HDR→SDR y validar grabaciones `fMP4` reales.

### Rendimiento (Fase M1)
- Benchmark GPU real release 1080p60 (entrada 4:3 `1440x1080` → Stretched `1920x1080` @ 60 FPS en AMD Radeon 760M `AMDh264Encoder`): **0.17 % CPU**, **0 frames perdidos** (180/180 cuadros), 3 fragmentos `fMP4` alineados a IDR y recuperación 100 % válida tras corte abrupto.

### Nuevo (Fase M0)
- **Cargo Workspace y DAG Acíclico (`Cargo.toml`)**: Configurado workspace Rust (`edition = "2024"`, MSRV `1.85+`) con perfil `release` optimizado (`lto = "fat"`, `codegen-units = 1`, `strip = true`, `opt-level = "s"`) y lints estrictos (`unwrap_used`, `expect_used`, `panic`, `dbg_macro`, `todo`, `unimplemented` en `deny`, `missing_docs` en `warn`).
- **Crate SSOT `mamba-common` (`#![forbid(unsafe_code)]`)**: Constantes de protocolo (`constants.rs`), Newtypes temporales y de dominio (`Hns`, `Samples`, `Milliseconds`, `BitrateKbps`, `Decibels`, `Pid`, `TrackIndex`), errores tipados `thiserror`, esquema versionado `config.toml` con guardado atómico, resolución de rutas (`%LOCALAPPDATA%\Mamba`, `MAMBA_DATA_DIR`, modo portable `./portable_data/`) con bloqueo anti-OneDrive, contratos IPC Named Pipe, layout `#[repr(C)]` `VuSharedBlock` y calculadora de costos (`GB/h`, buffer RAM, bitrate Discord).
- **Daemon Nativo `mamba-daemon.exe` (sin WebView2)**: Instancia única RAII (`Local\MambaDaemonSingleInstance` + `mamba.lock`), máquina de estados (`DaemonStateMachine`), logging rotativo diario (`tracing`), persistencia SQLite en modo WAL (`rusqlite` bundled, `foreign_keys = ON`, `busy_timeout = 5000`, migración `001_inicial.sql` + repositorios con FKs indexadas), System Tray nativo con los 3 íconos SVG rasterizados en compilación (`Idle`/`Replay`/`Recording`), hotkeys globales base (`RegisterHotKey`), bloque Shared Memory VU (`VuShmGuard`) y servidor Win32 Named Pipe con pre-creación continua de instancias.
- **Shell `mamba-ui` (Tauri v2 + React 19 + TypeScript estricto + Tailwind CSS v4)**: Interfaz minimalista "Obsidian & Venom" basada en `styles/tokens.css`, Unidirectional Daemon Mirror Store (`useSyncExternalStore`), domain hook `useDaemonState`, `ErrorBoundary`, cliente IPC seguro (`#![forbid(unsafe_code)]`) y cierre completo del proceso al cerrar la ventana (`0 MB` WebView2 en juego).
- **Paridad SSOT y Auditoría Automática**: Vectores compartidos `fixtures/vectores_paridad.json` validados en Rust y Vitest, scripts `scripts/verificar-ui.mjs`, `scripts/verificar-ipc.mjs` y `scripts/verificar-docs.mjs`, workflow `.github/workflows/ci.yml` en español (`es-AR`) y ecosistemas `cargo` y `npm` activados en `.github/dependabot.yml`.

### Rendimiento (Fase M0)
- `mamba-daemon.exe` en reposo (System Tray): **5.82 MB Private / 0.91 MB Working Set**, **0.06 % CPU**, binario release **2.87 MB** (presupuesto ≤ 12 MB RAM / < 0.1 % CPU).
- `mamba-ui.exe` release: **5.57 MB**, verificado cierre limpio (`ExitCode 0`, 0 procesos residuales).

### Diseño y Preparación Inicial
- **Arquitectura Dual-Process**: Diseño completo separando `mamba-daemon.exe` (Rust nativo, 0 WebView2 en juego) y `mamba-ui.exe` (Tauri v2 bajo demanda).
- **Motor de Audio FiveM Smart Group**: Especificación de captura multi-proceso WASAPI (`FiveM_*GTAProcess*` + `FiveM_*ChromeBrowser*`) en modo Unificado o Pro-Split con 6 pistas simultáneas y DSP RNNoise.
- **Identidad Visual "Obsidian & Venom"**: Logos vectoriales SVG, íconos de bandeja (Idle / Replay / Rec), banner hero y `styles/tokens.css`.
- **Especificaciones de Auto-Updater y Add-ons**: Esquema firmado con Ed25519, changelogs formateados in-app y arquitectura de extensiones opt-in.
- **Documentación, SSOT, Patrones y Gobierno**: Guías completas `docs/01` a `docs/08`, registros de decisiones `docs/adr/`, `AGENTS.md` ampliado con matriz SSOT, arquitectura hexagonal, patrones de diseño obligatorios y protocolo de cierre de fase, `SECURITY.md`, `CONTRIBUTING.md`, `cliff.toml`, `.editorconfig`, `.gitattributes`, `.nvmrc`/`.node-version` (`22.22.2`) y plantillas de GitHub listas para iniciar la Fase M0.
