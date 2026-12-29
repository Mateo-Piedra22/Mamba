# Changelog

Todos los cambios notables de **Mamba** se documentan en este archivo siguiendo [Keep a Changelog](https://keepachangelog.com/es-ES/1.1.0/) y [Versionado Semántico](https://semver.org/lang/es/).

Este archivo también es la fuente oficial que utiliza el pipeline de GitHub Releases para generar `latest.json` y renderizar la pantalla de **Novedades** dentro de la aplicación.

---

## [Unreleased] — Fase de Diseño y Preparación

### Nuevo
- **Arquitectura Dual-Process**: Diseño completo separando `mamba-daemon.exe` (Rust nativo, 0 WebView2 en juego) y `mamba-ui.exe` (Tauri v2 bajo demanda).
- **Motor de Audio FiveM Smart Group**: Especificación de captura multi-proceso WASAPI (`FiveM_*GTAProcess*` + `FiveM_*ChromeBrowser*`) en modo Unificado o Pro-Split con 6 pistas simultáneas y DSP RNNoise.
- **Identidad Visual "Obsidian & Venom"**: Logos vectoriales SVG, íconos de bandeja (Idle / Replay / Rec), banner hero y `styles/tokens.css`.
- **Especificaciones de Auto-Updater y Add-ons**: Esquema firmado con Ed25519, changelogs formateados in-app y arquitectura de extensiones opt-in.
- **Documentación, SSOT, Patrones y Gobierno**: Guías completas `docs/01` a `docs/08`, registros de decisiones `docs/adr/`, `AGENTS.md` ampliado con matriz SSOT, arquitectura hexagonal, patrones de diseño obligatorios y protocolo de cierre de fase, `SECURITY.md`, `CONTRIBUTING.md`, `cliff.toml`, `.editorconfig`, `.gitattributes`, `.nvmrc`/`.node-version` (`22.22.2`) y plantillas de GitHub listas para iniciar la Fase M0.
