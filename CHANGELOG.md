# Changelog

Todos los cambios notables de **Mamba** se documentan en este archivo siguiendo [Keep a Changelog](https://keepachangelog.com/es-ES/1.1.0/) y [Versionado Semántico](https://semver.org/lang/es/).

Este archivo también es la fuente oficial que utiliza el pipeline de GitHub Releases para generar `latest.json` y renderizar la pantalla de **Novedades** dentro de la aplicación.

---

## [Unreleased] — Fase M0 Completada (Fundación y Esqueleto)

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
