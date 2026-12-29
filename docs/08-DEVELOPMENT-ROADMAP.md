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
- [ ] Implementar `crates/mamba-replay`: GOP Circular Ring Buffer en RAM y modo Híbrido NVMe (15 s a 15 min) con volcado a `.mp4` en < 100 ms.
- [ ] Implementar **Escalado Replay → Grabación Completa (Prepend Buffer)** + **Bookmarks (`F7`)** + **Capturas (`F11`)**.
- [ ] Implementar `crates/mamba-watcher`: auto-detección de juegos, perfiles automáticos por juego (ej. FiveM vs. Valorant), protección de privacidad en Alt-Tab y recuperador de grabaciones interrumpidas.
- [ ] Implementar `crates/mamba-hud`: cápsula DirectComposition click-through con `WDA_EXCLUDEFROMCAPTURE` + feedback sonoro excluido del audio grabado.
- **Criterio de Salida**: Jugar 2 h de FiveM con Instant Replay 2 min armado → RAM daemon ≤ 30 MB (+buffer), hotkeys infalibles, HUD invisible en el video final.

---

## Fase M4 — Studio UI "Obsidian & Venom", Biblioteca y Trimmer (Semanas 8–10)
**Objetivo**: Interfaz ultra-cómoda, rápida y completa para controlar todo y editar/compartir clips en segundos.
- [ ] Implementar Onboarding de 30 segundos (detección GPU + Mic + FiveM + carpeta).
- [ ] Implementar **Panel de Control Rápido** + **Mixer Multi-App** con `<canvas>` VU meters a 60 FPS y switch FiveM Unificado / Pro-Split.
- [ ] Implementar **Biblioteca SQLite Virtualizada** con thumbnails GPU, hover-scrubbing, filtros, favoritos y **Auto-Prune** por cuota de GB/días.
- [ ] Implementar **Estudio Trimmer**:
  - Recorte *Lossless* (< 0.5 s) y *Frame-Exact GPU*.
  - Timeline con waveforms multi-pista, Bookmarks clicables y **Remix de Audio Post-Grabación** (mutear Discord/NUI/Mic antes de exportar).
  - **Botón "Para Discord (8/10/25/50 MB)"** con compresión GPU + copia automática al portapapeles (`CF_HDROP`).
- [ ] Implementar **Ajustes + Estimador de Impacto en Vivo** (GB/h, RAM buffer, carga GPU).
- **Criterio de Salida**: De apretar `F8` en FiveM a pegar un clip recortado sin audio de Discord en un canal de Discord en **< 10 segundos**.

---

## Fase M5 — Empaquetado `.exe`, Auto-Updater, Changelogs y Release `v1.0.0` (Semanas 11–12)
**Objetivo**: Producto listo para distribución pública en GitHub.
- [ ] Implementar `crates/mamba-updater`: consulta a `latest.json` en GitHub Releases, verificación `SHA-256` + firma `Ed25519`, descarga con progreso, espera inteligente si estás grabando y actualización atómica.
- [ ] Implementar **Visor de Changelogs Formateados** in-app (categorías, badges de rendimiento, historial offline, modal "Qué hay de nuevo" post-update).
- [ ] Crear scripts NSIS (`Mamba-Setup-x64.exe`) + empaquetado Portable `.zip` + workflow `release.yml`.
- [ ] Ejecutar batería completa de 6 benchmarks (ver `05-PROTOCOLS-AND-STANDARDS.md`) en hardware NVIDIA, AMD e Intel.
- **Criterio de Salida**: Instalador `.exe` ≤ 15 MB, actualización automática verificada `v1.0.0-rc1 → v1.0.0`, cero bugs críticos.

---

## Fase M6 — Post-v1.0 (Ecosistema de Add-ons Opt-In)
- [ ] `mamba.fivem-log-bookmarks` (etiquetado automático por servidor/logs locales sin hooks).
- [ ] `mamba.vertical-export` (exportación rápida `9:16` para Shorts/TikTok/Reels).
- [ ] `mamba.custom-cloud` (subida opcional a Cloudflare R2 / S3 / Webhook Discord).
- [ ] `mamba.whisper-local` (subtítulos automáticos offline por GPU).
- [ ] `mamba.remote-ws` (Stream Deck / WebSocket API local).
