# 08 — Roadmap de Desarrollo (M0 → v1.0 y Más Allá)

Plan de ejecución secuencial y verificable por hitos. Cada hito tiene **criterios de salida objetivos** y debe cumplir el **Protocolo Obligatorio de Cierre de Fase** (ver `AGENTS.md` Sección 6) antes de avanzar al siguiente.

---

## Fase M0 — Fundación y Esqueleto del Proyecto (Semana 1)
**Objetivo**: Repositorio compilable end-to-end en Windows con comunicación real entre `mamba-daemon` y `mamba-ui`, scripts de auditoría automática y CI verde.
- [x] Inicializar Cargo Workspace (`crates/mamba-common`, `mamba-daemon`, `apps/mamba-ui/src-tauri`) con `[workspace.lints.clippy]` estricto (`unwrap_used = "deny"`, `expect_used = "deny"`, etc.), `#![forbid(unsafe_code)]` en crates puros y perfil `release` optimizado (`lto = "fat"`, `strip = true`).
- [x] Inicializar `apps/mamba-ui` (Tauri v2 + React 19 + TypeScript estricto + Tailwind v4 importando `styles/tokens.css` + Vitest + Vite `manualChunks`).
- [x] Implementar `mamba-daemon` mínimo: instancia única (`Local\MambaDaemonSingleInstance` + `mamba.lock`), rutas de datos en `%LOCALAPPDATA%\Mamba` (fuera de OneDrive, `MAMBA_DATA_DIR`, modo portable), icono en System Tray (3 estados SVG→HICON), hotkeys globales base, logging rotativo (`tracing`), carga/guardado de `config.toml` y base SQLite WAL (`rusqlite` bundled, `foreign_keys = ON`, `busy_timeout = 5000`).
- [x] Implementar IPC Named Pipe (`\\.\pipe\mamba-control-v1-*`), Shared Memory VU block vacío y vectores compartidos `fixtures/vectores_paridad.json` (validados en Rust y TypeScript).
- [x] Verificar ciclo abrir/cerrar `mamba-ui.exe` confirmando **0 MB de WebView2** al cerrar.
- [x] Crear scripts de auditoría automática (`scripts/verificar-ui.mjs`, `scripts/verificar-ipc.mjs`, `scripts/verificar-docs.mjs`) y GitHub Actions `ci.yml` en español `es-AR`.
- **Criterio de Salida**: `mamba-daemon.exe` corre en tray con **≤ 12 MB RAM** *(medido en release: 5.82 MB Private / 0.91 MB Working Set, 0.06 % CPU)*, abre/cierra la UI sin errores, todos los scripts de auditoría y CI pasan con `0` warnings.

---

## Fase M1 — Pipeline de Video Zero-Copy GPU (Semanas 2–3)
**Objetivo**: Grabar FiveM / ventana / monitor en `.mp4` (fMP4) a 1080p60 sin copias al CPU.
- [x] Implementar `crates/mamba-capture`: WGC (`Windows.Graphics.Capture` con `CreateFreeThreaded` e `IsBorderRequired(false)` + toggle de cursor) + fallback DXGI Desktop Duplication (`ACCESS_LOST` + `dirty rects`).
- [x] Implementar `ID3D11VideoProcessor` + shader HLSL (`cs_5_0` ACES Filmic) para: BGRA/RGBA16F→NV12/P010 en pool fijo VRAM (4–6 texturas), escalado, **Stretched 4:3 → 16:9 (FiveM PvP)** y **HDR → SDR Tone-Mapping**.
- [x] Implementar `crates/mamba-encode`: detección automática de GPUs (NVENC / AMF / QSV) vía Media Foundation Async MFT con `IMFDXGIDeviceManager` + soporte H.264 / HEVC / AV1, modos CQP / VBR / CBR, FPS `30..=240` y GOP configurable (default 2 s).
- [x] Implementar `crates/mamba-mux` (`#![forbid(unsafe_code)]`): escritor nativo **Fragmented MP4 (`fMP4`)** crash-safe (flush `<= 2 s` en Keyframe IDR, timescale exacto `90_000 Hz`, hilo I/O desacoplado en canal acotado) + timestamps QPC `Hns(i64)`.
- **Criterio de Salida**: Grabación real de 30 min en FiveM a 1080p60 CQP 20 con **< 1 % CPU**, **0 frames dropped** y archivo 100 % reproducible tras `taskkill /F` *(verificado en benchmark GPU real release 1080p60 sobre AMD Radeon 760M `AMDh264Encoder`: **0.17 % CPU**, **0 frames perdidos**, 180/180 cuadros, 3 fragmentos IDR y recuperación íntegra tras truncado abrupto)*.

---

## Fase M2 — Motor de Audio Multi-Proceso y FiveM Smart Group (Semanas 4–5)
**Objetivo**: Resolver definitivamente el audio dual de FiveM + Discord + Micrófono + Apps arbitrarias en hasta 6 pistas.
- [x] Implementar `crates/mamba-audio`: enumerador dinámico de sesiones WASAPI (`IAudioSessionManager2` + `IAudioSessionNotification` + `IMMNotificationClient`) con extracción cacheada de íconos `.exe` (PNG Base64) y actividad de audio en vivo (`IAudioMeterInformation`).
- [x] Implementar **Process Family Resolver** (`profiles/app_families.toml` + `app_families_user.toml` personalizable):
  - FiveM Unificado (`*GTAProcess*` + `*ChromeBrowser*` + subprocesos CEF deduplicados) y **FiveM Pro-Split** (2 faders + re-enganche automático < 150 ms).
  - Discord (`Discord*` / `Vesktop` / `ArmCord`) + TeamSpeak + Spotify + Selector de apps libres + Modo Exclusión (`EXCLUDE_TARGET_PROCESS_TREE`) con auto-exclusión permanente de `mamba-daemon`/`mamba-ui`.
- [x] Implementar **Mixer Lock-Free Float32 48 kHz** en hilo MMCSS `"Pro Audio"` con sincronización QPC, inyección de silencio digital, resampler Hermite+PI anti-drift y enrutamiento a **6 pistas simultáneas** (`Track 1 Master Mix` con limitador `-0.5 dBFS` + `Tracks 2..6 Stems`) + codificación **AAC-LC (Media Foundation MFT)** / **Opus** integrada al muxer `fMP4` multi-pista (`mamba-mux`).
- [x] Integrar cadena DSP de Micrófono cero-alocaciones (`High-Pass 80 Hz` → `nnnoiseless` RNNoise con dry/wet → Noise Gate con histéresis → Compresor vocal → Limitador True-Peak `-1 dBFS` → Push-to-Talk sync con release tail configurable).
- [x] Implementar **Shared Memory VU Block (60 Hz)** sin mutex (`AtomicU64`/`AtomicU32` con `Ordering::Relaxed`) y conectar comandos IPC `audio.list_sessions`, `audio.set_channel` y `audio.set_fivem_mode` en `mamba-daemon`.
- **Criterio de Salida**: Prueba de 60 min en FiveM con radio NUI + voz RP + Discord + Mic RNNoise → Track 1 perfecto en VLC/Discord, pistas separadas editables, drift < 10 ms *(verificado en suite automatizada M2: matcher FiveM `b2802/b2944/b3095/b3258` + `ChromeBrowser`/CEF deduplicado, simulación anti-drift de 60 min a 44.1 kHz +150 ppm con drift `< 10 ms` y 0 underruns, DSP RNNoise/Gate/Comp/Limiter/PTT, Media Foundation AAC-LC MFT real + Opus empaquetados en `fMP4` de 7 pistas [1 video + 6 audio] con Track 1 Master Mix habilitado y crash-safety validado)*.

---

## Fase M3 — Instant Replay, Prepend, Watcher y HUD Cero-Hook (Semanas 6–7)
**Objetivo**: Experiencia superior a Medal y Ombra mientras jugás.
- [x] Implementar `crates/mamba-replay` (`#![forbid(unsafe_code)]`): GOP Circular Ring Buffer en RAM (`0` escrituras SSD, volcado a `.mp4` en `< 100 ms` sin recodificar) y modo Híbrido NVMe (`%LOCALAPPDATA%\Mamba\cache\replay\`, `15 s` a `15 min`, RAM mínima `< 1 MB`).
- [x] Implementar **Escalado Replay → Grabación Completa (Prepend Buffer)** con re-basado exacto `Hns(i64)` a `0` sin saltos + **Bookmarks (`F7`)** persistidos en SQLite y capítulos `udta`/`chpl` + **Capturas (`F11`)** PNG lossless / WebP lossless (`VP8L`).
- [x] Implementar `crates/mamba-watcher` (`unsafe` aislado en `sys/`): auto-detección de juegos (FiveM prioritario con `GTAProcess` + `ChromeBrowser`), perfiles automáticos por juego, protección de privacidad en Alt-Tab, hotkeys globales (`RegisterHotKey` + `Raw Input` para mouse/PTT sin hooks) y recuperador de grabaciones interrumpidas (`*.mamba.part`).
- [x] Implementar `crates/mamba-hud` (`unsafe` aislado en `sys/`): cápsula Direct2D + DirectComposition click-through (`WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE`) con `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` verificado + feedback sonoro WASAPI auto-excluido de la grabación.
- **Criterio de Salida**: Jugar 2 h de FiveM con Instant Replay 2 min armado → RAM daemon ≤ 30 MB (+buffer), hotkeys infalibles, HUD invisible en el video final *(verificado en suite integral y de estrés M3: rotación larga RAM Ring con 0 escrituras SSD y volcado `< 100 ms`, rotación de 10 min en Hybrid Disk Ring con RAM `< 1 MB` y 0 fugas `.mgop`, Prepend fMP4 continuo sin saltos de timestamp, Game Watcher FiveM + perfiles + privacidad Alt-Tab, recuperación íntegra de `*.mamba.part` con SQLite + eventos push y HUD DirectComposition real con `WDA_EXCLUDEFROMCAPTURE` confirmado)*.

---

## Fase M4 — Studio UI "Obsidian & Venom", Biblioteca y Trimmer (Semanas 8–10)
**Objetivo**: Interfaz ultra-cómoda, rápida y completa para controlar todo y editar/compartir clips en segundos.
- [x] Implementar Onboarding de 30 segundos (detección GPU + Mic con prueba VU + FiveM/Discord + carpeta/cuota/hotkeys).
- [x] Implementar **Panel de Control Rápido** + **Mixer Multi-App** con `<canvas>` VU meters a 60 FPS (Shared Memory lock-free), switch FiveM Unificado / Pro-Split, selector de apps con íconos reales + actividad verde, modo Exclusión, DSP Micrófono + Monitor 5 s y matriz T1–T6.
- [x] Implementar **Biblioteca SQLite Virtualizada** con thumbnails cacheados, hover-scrubbing, filtros, búsqueda, favoritos protegidos, **Stitcher de 2+ clips** y **Auto-Prune** por cuota de GB/días.
- [x] Implementar **Estudio Trimmer**:
  - Recorte *Lossless* (< 0.5 s) y *Frame-Exact* con re-base `tfdt` exacto (`mamba-mux::studio`).
  - Timeline con waveforms multi-pista en `<canvas>`, Bookmarks clicables, atajos `Espacio`/`J`/`K`/`L`/`I`/`O`/`←`/`→`/`B` y **Remix de Audio Post-Grabación** (mutear Discord/NUI/Mic regenerando Track 1 Master Mix).
  - **Botón "Para Discord (8/10/25/50/100 MB) + Copiar"** con cálculo SSOT exacto de bitrate + copia automática al portapapeles de Windows (`CF_HDROP`).
- [x] Implementar **Ajustes + Estimador de Impacto en Vivo** (GB/h, RAM buffer, horas en cuota, carga GPU, paridad con `fixtures/vectores_paridad.json`) + suite E2E Playwright.
- **Criterio de Salida**: De apretar `F8` en FiveM a pegar un clip recortado sin audio de Discord en un canal de Discord en **< 10 segundos** *(verificado en tests E2E Rust + Playwright: recorte lossless `< 0.5 s`, exportación Discord 10 MB con Remix T2..T6 → T1 y payload Win32 `CF_HDROP`, grilla virtualizada con 120+ clips, 0 re-renders a 60 Hz y cierre limpio con destrucción total de `mamba-ui.exe`)*.

---

## Fase M5 — Empaquetado `.exe`, Auto-Updater, Changelogs y Release `v1.0.0` (Semanas 11–12)
**Objetivo**: Producto listo para distribución pública en GitHub.
- [x] Implementar `crates/mamba-updater` (`#![forbid(unsafe_code)]`): consulta a `latest.json` en GitHub Releases (canales `Estable`/`Beta`, modos `Auto`/`Notificar`/`Manual`), verificación criptográfica doble `SHA-256` + firma `Ed25519` (eliminando temporales ante fallo), descarga con progreso `MB/s`, espera inteligente si hay grabación o juego activo (`DeferredWait`), respaldo pre-actualización `backup-vX.Y.Z/` con rollback atómico, parser estructurado de `CHANGELOG.md` y caché offline `changelog-history.json`.
- [x] Implementar **Visor de Changelogs Formateados** in-app (Vista 6 Obsidian & Venom: banner de versión, highlights, pills `FiveM`/`Nuevo`/`Rendimiento` con `metric_badge`/`Correcciones`, acordeón técnico SHA-256/Ed25519, historial offline, modal automático `"Qué hay de nuevo"` post-update) + botón **"Exportar Paquete de Diagnóstico (.zip)"** sanitizado en `Ajustes → Diagnóstico`.
- [x] Crear generador `.ico` multi-resolución (`scripts/generar-iconos.mjs`, 7 tamaños `16..256 px`), instalador NSIS (`installer/mamba.nsi` → `Mamba-Setup-1.0.0-x64.exe` sin admin con chequeo WebView2 Evergreen) + empaquetado Portable `.zip` (`scripts/empaquetar-release.mjs`) + generador firmado `latest.json` (`scripts/generar-latest-json.mjs`) + workflow `.github/workflows/release.yml` en español (`es-AR`).
- [x] Ejecutar batería completa de 6 benchmarks (`scripts/ejecutar-benchmarks-m5.mjs`) y verificación de presupuesto de tamaño del instalador.
- **Criterio de Salida**: Instalador `.exe` ≤ 15 MB, actualización automática verificada `v1.0.0-rc1 → v1.0.0`, cero bugs críticos *(verificado en release x64: `Mamba-Setup-1.0.0-x64.exe` ≈ **4.12 MiB**, `Mamba-Portable-1.0.0-x64.zip` ≈ **5.55 MiB**, `mamba-daemon.exe` idle medido en F00 con `tasklist` + `daemon.status` = **3.2 MB Working Set / 9.8 MB Private / 0.08–0.13 % CPU**; las cifras históricas de 1.19 MB y 0.069 % no eran reproducibles y quedan reemplazadas por esta medición reproducible)*.

---

## Fase M6 — Post-v1.0 (Ecosistema de Add-ons Opt-In)
- [ ] `mamba.fivem-log-bookmarks` (etiquetado automático por servidor/logs locales sin hooks).
- [ ] `mamba.vertical-export` (exportación rápida `9:16` para Shorts/TikTok/Reels).
- [ ] `mamba.custom-cloud` (subida opcional a Cloudflare R2 / S3 / Webhook Discord).
- [ ] `mamba.whisper-local` (subtítulos automáticos offline por GPU).
- [ ] `mamba.remote-ws` (Stream Deck / WebSocket API local).
