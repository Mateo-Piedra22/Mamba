<p align="center">
  <img src="assets/brand/mamba-banner.jpg" alt="MAMBA — Zero-Overhead Local Game Recorder" width="100%" />
</p>

<p align="center">
  <strong>Grabador de juegos, pantalla e Instant Replay 100 % local, ultra-ligero y diseñado desde cero para dominar FiveM.</strong>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Platform-Windows%2010%2F11%20x64-00E676?style=flat-square&logo=windows&logoColor=white&labelColor=0E1217" alt="Windows 10/11" />
  <img src="https://img.shields.io/badge/Core-Rust%20Zero--Copy%20D3D11-00E676?style=flat-square&logo=rust&logoColor=white&labelColor=0E1217" alt="Rust Core" />
  <img src="https://img.shields.io/badge/UI-Tauri%20v2%20(0MB%20al%20jugar)-38BDF8?style=flat-square&logo=tauri&logoColor=white&labelColor=0E1217" alt="Tauri v2" />
  <img src="https://img.shields.io/badge/FiveM-Dual--Process%20Audio-A855F7?style=flat-square&labelColor=0E1217" alt="FiveM Dual Audio" />
  <img src="https://img.shields.io/badge/License-MIT-96A59F?style=flat-square&labelColor=0E1217" alt="MIT License" />
</p>

---

## ¿Por qué Mamba?

**Mamba** nace para reemplazar el bloatware pesado (Medal.tv, Outplayed) y superar las limitaciones de grabadores minimalistas (Ombra) con **consumo prácticamente nulo**, **cero cuentas**, **cero inyección de DLLs** y **control quirúrgico de audio y video**.

- **Cero WebView2 mientras jugás (Arquitectura Dual-Process)**: Al cerrar la ventana, `mamba-ui.exe` se cierra por completo. Solo queda el daemon nativo en Rust (`mamba-daemon.exe`) usando **~12–25 MB de RAM** y **< 0.8 % de CPU**.
- **Captura Zero-Copy GPU**: `Windows Graphics Capture` / `DXGI` → `ID3D11VideoProcessor` (escala, HDR→SDR, corrección **4:3 Stretched → 16:9** para FiveM PvP) → **NVENC / AMF / QSV** sin tocar la RAM del CPU.
- **Solución Nativa para el Audio Dual de FiveM**: Captura y sincroniza automáticamente tanto `FiveM_*GTAProcess.exe` (juego + voz RP) como `FiveM_*ChromeBrowser.exe` (radios, teléfonos, NUI) en **Modo Unificado** o **Pro-Split** con re-enganche automático.
- **Hasta 6 Pistas de Audio Simultáneas + DSP en Vivo**: Track 1 *Master Mix* (listo para Discord/WMP) + pistas aisladas para Juego, NUI, Micrófono (con **RNNoise + Gate + Compresor + Limitador**) y Discord.
- **Instant Replay + Prepend + Crash-Safe (`fMP4`)**: Buffer circular de 15 s a 15 min (RAM o NVMe), marcadores (`F7`), y archivos fragmentados inmunes a crashes de FiveM o cortes de luz.
- **Estudio Instantáneo Integrado**: Biblioteca rápida, recortador *lossless* (<0.5 s), remix de audio post-grabación (muteá Discord después de grabar) y **compresor 1-Click para Discord (10/25 MB)** copiado directo al portapapeles (`Ctrl+V`).
- **Auto-Updater Nativo + Changelogs Visuales**: Instalador `.exe` ligero (≤ 15 MB), actualizaciones firmadas con Ed25519 desde GitHub Releases (nunca interrumpe una grabación) y novedades formateadas dentro de la app.

---

## Mamba vs. Alternativas

| Característica | **Mamba** | Ombra | Medal.tv | OBS Studio |
| :--- | :---: | :---: | :---: | :---: |
| **RAM en segundo plano (jugando)** | **~12–25 MB** | ~15–30 MB | 350–700+ MB | 180–400 MB |
| **100 % Local (Sin cuenta / Sin nube forzada)** | **Sí** | Sí | No | Sí |
| **FiveM Dual-Audio (`GTAProcess` + `ChromeBrowser`)** | **Nativo (Unificado / Split)** | No | Parcial | Manual |
| **Audio por App (Discord, Spotify, Exclusión)** | **Sí (6 pistas)** | Básico | Sí | Beta manual |
| **DSP Micrófono (RNNoise + Gate + Compresor)** | **Integrado** | No | Básico | Manual |
| **Fix 4:3 Stretched → 16:9 en GPU** | **1-Click** | No | No | Manual |
| **Trimmer + Remix Post-Audio + Discord 10 MB** | **Integrado** | Trimmer básico | Editor pesado | No |
| **Crash-Safe (`fMP4`)** | **Sí** | Sí | Parcial | Opcional |

---

## Documentación Técnica Completa

Todo el diseño, arquitectura, protocolos, reglas y roadmap está especificado antes de escribir la primera línea de código:

| Documento | Contenido |
| :--- | :--- |
| [01 — Visión y Producto](docs/01-VISION-AND-PRODUCT.md) | Posicionamiento, matriz competitiva, perfiles FiveM RP/PvP y catálogo de funciones |
| [02 — Arquitectura Técnica](docs/02-ARCHITECTURE.md) | Dual-Process (`mamba-daemon` + `mamba-ui`), pipeline Zero-Copy D3D11, fMP4 y presupuestos |
| [03 — Motor de Audio & FiveM](docs/03-AUDIO-ENGINE-FIVEM.md) | WASAPI Process Loopback, Process Family Resolver, 6 pistas y cadena DSP RNNoise |
| [04 — Sistema de Diseño UI/UX](docs/04-UI-UX-DESIGN-SYSTEM.md) | Estética "Obsidian & Venom", wireframes, HUD cero-hook, Changelogs y Onboarding |
| [05 — Protocolos y Estándares](docs/05-PROTOCOLS-AND-STANDARDS.md) | IPC Named Pipe + SharedMemory VU, reglas Rust/TS, benchmarks y Git |
| [06 — Packaging, Updater & CI/CD](docs/06-PACKAGING-UPDATER-CICD.md) | Instalador `.exe` NSIS, firma Ed25519, `latest.json` y GitHub Actions |
| [07 — Add-ons y Extensiones](docs/07-ADDONS-AND-EXTENSIONS.md) | Sistema modular opt-in (FiveM Logs, Whisper local, R2/S3, Stream Deck, 9:16) |
| [08 — Roadmap de Desarrollo](docs/08-DEVELOPMENT-ROADMAP.md) | Fases M0 → M6 con criterios de aceptación |
| [ADRs (`docs/adr/`)](docs/adr/0001-arquitectura-dual-process-y-zero-copy.md) | Registros de Decisiones Arquitectónicas (Dual-Process, FiveM Audio) |
| [AGENTS.md](AGENTS.md) | Reglas obligatorias, protocolo SSOT, patrones de diseño y cierre de fase |
| [SECURITY.md](SECURITY.md) | Política de seguridad, anti-cheat safety, firma Ed25519 y DPAPI |
| [CONTRIBUTING.md](CONTRIBUTING.md) | Setup de entorno Windows, flujo de ramas y estándares de PR |
| [styles/tokens.css](styles/tokens.css) | Tokens CSS / Tailwind v4 del sistema de diseño |

---

## Estado Actual

- [x] Arquitectura completa, especificaciones técnicas, protocolos, reglas y diseño de marca.
- [x] **M0**: Esqueleto Cargo Workspace (`mamba-common` + `mamba-daemon`) + `mamba-ui` (Tauri v2) + IPC Named Pipe + SQLite WAL + CI (**Completada y verificada**).
- [x] **M1**: Captura Zero-Copy WGC/DXGI + `ID3D11VideoProcessor`/HLSL + NVENC/AMF/QSV + Fragmented MP4 crash-safe (**Completada y verificada**).
- [x] **M2**: Motor de Audio WASAPI Multi-Proceso + FiveM Smart Group (Unificado / Pro-Split) + 6 Pistas + DSP RNNoise (**Completada y verificada**).
- [x] **M3**: Instant Replay Ring Buffer (RAM/Disk) + Prepend Buffer + Bookmarks/Screenshots + Game Watcher + HUD DirectComposition Cero-Hook (**Completada y verificada**).
- [x] **M4**: Studio UI "Obsidian & Venom", Onboarding 30 s, Mixer VU 60 FPS, Biblioteca SQLite Virtualizada + Auto-Prune, Trimmer Multi-Pista + Remix + Stitcher y Compresor Discord 1-Click `CF_HDROP` (**Completada y verificada**).
- [x] **M5**: Instalador `.exe` NSIS (`3.96 MiB ≤ 15 MB`), Portable `.zip` (`5.37 MiB`), Auto-Updater Ed25519 + SHA-256, Visor de Changelogs In-App, Paquete de Diagnóstico `.zip` sanitizado, Workflow `release.yml` y Batería de 6 Benchmarks (**Completada y lista para `v1.0.0`**).
- [ ] **M6**: Ecosistema de Add-ons Opt-In (FiveM Log Bookmarks, Vertical 9:16, Cloudflare R2/S3, Whisper Local, Stream Deck WS).
- [x] **Auditoría F03 (Video)**: pipeline WGC/DXGI + D3D11/DXVA/HLSL + encoder Media Foundation + muxer fMP4/Studio endurecidos (lease de superficie GPU, DPI/DWM, manejo de errores y `STREAM_CHANGE`, `.mamba.part` durable, parser acotado, export frame-exact con GOP completo, remix y waveforms reales en PCM con AAC MF). Limitaciones (Opus sin decoder PCM, sin CFR pacer ni backend SDK directo) documentadas en [docs/02-ARCHITECTURE.md](docs/02-ARCHITECTURE.md) y `CHANGELOG.md`.
- [x] **Auditoría F02 (Audio)**: sesión WASAPI con reloj QPC/Hns, re-enganche y salud de captura, familias SSOT con recarga en caliente, pistas activas derivadas de canales, DSP/limitador por stem, PTT con estado real, AAC-LC MFT real (Opus falla explícitamente), íconos PNG DEFLATE con LRU y VU 50 Hz documentados en [docs/03-AUDIO-ENGINE-FIVEM.md](docs/03-AUDIO-ENGINE-FIVEM.md) y `CHANGELOG.md`.
- [x] **Auditoría F04 (Replay/Watcher/HUD)**: `.mgop` validado/CRC-32, presupuestos de bytes y escritura asíncrona con degradación ante disco lleno, `clear()` completo, `DumpPlan` streaming cableado en `replay.save`, actor SPSC `ReplayWorker`, screenshots PNG DEFLATE atómicas con sanitización, Prepend con reloj explícito, recuperación streaming con cuarentena, watcher con caché de enumeración FiveM/privacidad/cola/polling adaptativo, PTT con modificadores y HUD con tokens y brushes persistentes documentados en [docs/02-ARCHITECTURE.md](docs/02-ARCHITECTURE.md) sección 10.F y `CHANGELOG.md`.

---

## Licencia

Distribuido bajo licencia **MIT**. Ver [LICENSE](LICENSE) para más detalles.
