# Changelog

Todos los cambios notables de **Mamba** se documentan en este archivo siguiendo [Keep a Changelog](https://keepachangelog.com/es-ES/1.1.0/) y [Versionado Semántico](https://semver.org/lang/es/).

Este archivo también es la fuente oficial que utiliza el pipeline de GitHub Releases para generar `latest.json` y renderizar la pantalla de **Novedades** dentro de la aplicación.

---

## [Unreleased]

### Fase F01 — Remediación: pipeline de grabación, Studio y SQLite
- **Estudio sin duplicación de RAM**: `library.get_clip_detail`, `studio.export_clip` y `studio.stitch_clips` leen el `fMP4` en streaming (`LectorFmp4Streaming`, `ftyp`/`moov` + un fragmento `moof`+`mdat` a la vez) y escriben a un temporal atómico con topes explícitos (256 MB detalle, 512 MB export/stitch, 16 clips). Exportar un clip de 56,4 MB añadió **0,6 MB** de RAM al proceso (antes duplicaba el archivo completo bajo mutex). Se agregó `waveforms_available` al contrato IPC para distinguir waveforms reales de archivos ausentes/corruptos, sin picos sintéticos.
- **Compresor Discord sin truncado silencioso**: si el stream-copy no alcanza el objetivo (`8/10/25/50/100 MB`), `studio.export_clip` devuelve un error de validación explícito en vez de cortar la duración del clip.
- **Auto-Prune sobre disco real y transaccional**: reconcilia `size_bytes` con `metadata().len()`, solo elimina la fila SQLite si el borrado físico tuvo éxito o el archivo ya faltaba, conserva la fila ante fallos de permisos, calcula `protected_skipped` únicamente sobre favoritos candidatos y reporta `freed_bytes` real. Los exports se indexan con `capture_kind = export/stitch` y `parent_clip_id` para trazabilidad.
- **Pipeline de grabación crash-safe**: `GrabacionGuard` RAII detiene audio, drena encoder y finaliza el muxer incluso ante `?` o error inyectado; `.part` queda recuperable con prefijo `fMP4` válido (o se elimina si falló antes de la cabecera). Nombres únicos con milisegundos + PID + secuencia, publicación sin borrar destino existente, handshake antes de Prepend, sesión única atómica, `Drop` con timeout acotado, audio coherente con las pistas declaradas en `moov`, keyframes nunca descartados y validación anti-OneDrive para `recordings_dir` configurado.
- **SQLite blindado**: migración `003_integridad_indices.sql` con `PRAGMA user_version`, checksum SHA-256 por migración, idempotencia, `synchronous = FULL`, `journal_size_limit = 16 MiB`, checkpoint `TRUNCATE` al cerrar, índices compuestos y `COLLATE NOCASE` para rutas, búsqueda `LIKE` escapada con normalización Unicode (`norm_busqueda`), `UnitOfWork` y tests de migración desde `001` con datos reales.
- **Verificación (F01)**: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings` (0 warnings), `cargo test --workspace --locked` (**158 tests aprobados, 0 fallos, 2 ignorados por requerir GPU hardware**), `cargo audit --file Cargo.lock` (0 vulnerabilidades nuevas), `node scripts/verificar-{ipc,ui,docs}.mjs`, `pnpm --dir apps/mamba-ui typecheck` y `vitest` (13/13), más benchmarks reales en `--release` (`examples/benchmarks_m5.rs`: 7200 frames sin descartes, 60 min DSP/drift 0,07 ms, recuperación de fragmento truncado y rechazo Discord sin truncar).

### Fase F00 — Release, arranque y daemon core (tray + IPC)
- **Release reproducible con frontend embebido**: feature explícita `mamba-ui/custom-protocol` (ya no es `default`, `tauri dev`/HMR intactos), `scripts/verificar-release.mjs` extrae con `7z` el `mamba-ui.exe` del instalador y del Portable y exige los marcadores del bundle Vite, `release.yml` valida tag vs `Cargo.toml`/`tauri.conf.json`, elimina interpolaciones `${{ }}` en `run:` y el instalador sanitiza `VIProductVersion` a 4 componentes numéricos.
- **Arranque y cierre confiables**: `mamba.lock` se publica recién cuando el Named Pipe escucha; el cliente UI reintenta `ERROR_FILE_NOT_FOUND`/`ERROR_PIPE_BUSY` (5×100 ms) y autoinicia el daemon si falta el lock; mutex de instancia única global con sufijo de SID; `LockFileGuard` sólo borra su propio lock; `--shutdown` ordenado desde el instalador; panic hook + `MessageBoxW` visible en release; modo `--headless` aislado en carpeta temporal; cierre ordenado finaliza la grabación activa antes de salir.
- **System Tray resistente**: `agregar_icono_tray` devuelve éxito real, reintentos con timer y verificación de `Shell_TrayWnd`, manejo de `TaskbarCreated`, `NIM_SETVERSION` v4 + `NIF_SHOWTIP`, menú con Grabación/Guardar Replay/Captura/Salir, `PostMessage(WM_NULL)`, log de `GetLastError` y salud `tray_ok` en `daemon.status`.
- **IPC concurrente y eventos push reales**: bus `EventBus` con backlog acotado entregado como `ServerFrame::Event` antes de cada respuesta (`suscribirEventosPush()` en la UI vía `mamba://event`), pool de Named Pipe con un hilo por cliente, tope de conexiones, timeouts de 10 s, `PIPE_REJECT_REMOTE_CLIENTS` y DACL por SID; locks separados para DB y updater; `config.update` transaccional (valida sobre copia, persiste atómico y no toca `config.toml` si falla); validación estricta de parámetros IPC; contención de rutas de biblioteca; `library.run_prune` exige `dry_run` explícito.
- **Diagnóstico y telemetría reales**: sanitización por patrones (tokens, credenciales, URLs, e-mails, hostname, rutas de otros usuarios), lectura de logs por cola (512 KiB) filtrada a `mamba-daemon.log*`, versión real de Windows desde registro, `ram_mb` = Working Set (tasklist) + `private_mb`, CPU sin ceros falsos, disco de la carpeta de grabaciones; HUD perezoso y compactación de Working Set en reposo.
- **Medición reproducible (F00)**: `mamba-daemon.exe` idle = **3.2 MB Working Set / 9.8 MB Private / 0.08–0.13 % CPU** con `tasklist` + `daemon.status`. Las cifras históricas de 1.19 MB / 0.069 % de la sección `[1.0.0]` no eran reproducibles y quedan corregidas por esta medición.

- Preparación para Fase M6 (ecosistema modular de Add-ons opt-in).

---

## [1.0.0] - 2026-12-29 — Lanzamiento Oficial de Mamba v1.0.0 (Empaquetado NSIS, Auto-Updater Ed25519 y Changelogs In-App)

### FiveM
- **Espera inteligente sin interrupciones con FiveM activo**: El actualizador automático detecta grabación activa o sesiones de FiveM (`GTAProcess` + `ChromeBrowser`) y difiere automáticamente la actualización a `DeferredWait` ("Instalar al terminar grabación / al cerrar").
- **FiveM Smart Group completo en `v1.0.0`**: Captura dual-proceso WASAPI (`GTAProcess` + `ChromeBrowser`/CEF deduplicado), switch 1-click Unificado / Pro-Split con re-enganche `< 150 ms`, Fix `4:3 Stretched → 16:9` en GPU y perfiles automáticos por juego.

### Nuevo
- **Crate `crates/mamba-updater` (`#![forbid(unsafe_code)]`)**:
  - Cliente HTTPS liviano (`ureq`) para `latest.json` en GitHub Releases con soporte para canales `Estable` / `Beta` y modos `Automático` / `Solo notificar` / `Manual`.
  - **Verificación criptográfica doble obligatoria (`SHA-256` + `Ed25519`)**: valida el mensaje canónico `mamba-release-v1:{version}:{channel}:{sha256}:{size_bytes}` con clave pública embebida (inyectable vía `MAMBA_SIGNING_PUBLIC_KEY_B64` en Release CI), abortando y eliminando temporales `.part` ante cualquier alteración.
  - **Respaldo automático pre-actualización y rollback atómico**: crea `backups/backup-vX.Y.Z/` con copias verificadas por SHA-256 de `config.toml` y `mamba.db` antes de lanzar el instalador silencioso `/S`.
  - **Parser estructurado de `CHANGELOG.md` + caché offline (`changelog-history.json`)** y escritor ZIP Deflate puro (`ZipArchiveWriter`, cero dependencias pesadas).
- **Vista 6 — Novedades y Actualizador (`ChangelogsView`) + Modal `"Qué hay de nuevo"` (`WhatsNewModal`)**:
  - Diseño editorial "Obsidian & Venom" con banner de versión, tarjetas de highlights, pills de categoría (`FiveM`, `Nuevo`, `Rendimiento` con `metric_badge`, `Correcciones`), acordeón técnico con SHA-256 y firma Ed25519, historial offline completo y barra de descarga con velocidad `MB/s` y badge `Firma Ed25519 verificada ✓`.
  - Modal automático `"Qué hay de nuevo"` al abrir tras actualizar con opción `"No mostrar automáticamente al actualizar"`.
- **Exportador de Paquete de Diagnóstico Sanitizado (`.zip`) en `Ajustes → Diagnóstico`**:
  - Genera un `.zip` local con logs recientes, estado del daemon, encoders GPU, sesiones WASAPI y `config_sanitizado.toml` reemplazando `C:\Users\<usuario>` por `C:\Users\<USUARIO>` y redactando posibles secretos.
- **Empaquetado Windows Oficial y Release CI/CD**:
  - Generador multi-resolución `.ico` (`scripts/generar-iconos.mjs`, 7 tamaños `16..256 px` desde SVG oficiales).
  - Instalador NSIS sin privilegios de administrador (`installer/mamba.nsi`, compresión `/SOLID lzma`, `%LOCALAPPDATA%\Programs\Mamba`, chequeo de WebView2 Evergreen, inicio con Windows opcional, desinstalador limpio y modo silencioso `/S`).
  - Empaquetado Portable (`Mamba-Portable-1.0.0-x64.zip` con `mamba.portable` y `./portable_data/`), generador firmado `latest.json` (`scripts/generar-latest-json.mjs`) y workflow `.github/workflows/release.yml` en español (`es-AR`).
- **Contratos IPC SSOT ampliados (30 métodos + 6 eventos)**: agregados `updater.status`, `updater.download`, `updater.dismiss_whats_new` y `diagnostics.export_bundle` sincronizados entre Rust, TypeScript, `fixtures/vectores_paridad.json` y `scripts/verificar-ipc.mjs`.

### Rendimiento
- **Instalador NSIS ultra-compacto**: `Mamba-Setup-1.0.0-x64.exe` compilado con LTO fat + `/SOLID lzma` casi 4x por debajo del límite de 15 MB [3.96 MiB]
- **Paquete Portable ligero**: `Mamba-Portable-1.0.0-x64.zip` listo para pendrive sin instalación [5.37 MiB]
- **Consumo en reposo en System Tray (Test 1)**: medición histórica no reproducible; ver medición reproducible de F00 en `[Unreleased]` (`3.2 MB Working Set / 9.8 MB Private / 0.08–0.13 % CPU`)
- **Cero crecimiento de memoria tras 20 ciclos UI (Test 5)**: abrir y cerrar `mamba-ui.exe` 20 veces deja `0` procesos WebView2 residuales y `0.00 MB` de crecimiento en el daemon [0.00 MB RAM]
- **Sincronización de audio 60 min (Test 3)**: resampler Hermite+PI con RNNoise y 5 pistas `fMP4` mantiene deriva mínima con 0 underruns [0.07 ms drift]
- **Compresor 1-Click Discord 10 MB (Test 6)**: cifra histórica no reproducible; ver medición real de F01 en `[Unreleased]` (rechazo explícito sin truncar cuando el stream-copy no comprime hasta el objetivo)

### Correcciones
- **Higiene de procesos y rollback ante fallo de actualización**: el instalador NSIS cierra instancias previas limpiamente antes de reemplazar binarios y `mamba-updater` verifica SHA-256 de respaldos antes de ejecutar rollback sin tocar archivos vivos si el backup está dañado.
- **Compilación de íconos multi-resolución en Tauri**: actualizado `apps/mamba-ui/src-tauri/build.rs` para incrustar los 7 tamaños estándar (`16..256 px`) en `icon.ico`.

---

## [0.4.0] - 2026-12-29 — Fase M4 Completada (Studio UI "Obsidian & Venom", Biblioteca Virtualizada, Trimmer Multi-Pista y Compresor 1-Click Discord)

### Nuevo (Fase M4)
- **Motor de Estudio ISO-BMFF en `mamba-mux` (`studio.rs`, `#![forbid(unsafe_code)]`)**:
  - **Trimmer Lossless (`recortar_fmp4_lossless`)**: stream-copy alineado a keyframes IDR en `< 0.5 s` con re-base temporal entero exacto (`90_000 Hz` / `48_000 Hz`, cero drift).
  - **Exportación Frame-Exact + Remix de Audio Post-Grabación (`exportar_fmp4_frame_exact_y_remix`)**: permite silenciar o ajustar ganancia por pista (`T2..T6`) generando un nuevo `Track 1 Master Mix` limpio y actualizando banderas `tkhd`, más control estricto de tamaño objetivo para Discord.
  - **Stitcher Rápido (`unir_clips_fmp4`)**: une 2 o más clips `fMP4` en un solo archivo continuo sin recodificar con timestamps monotónicos validados por `inspeccionar_fmp4`.
  - **Extractor de Pistas y Waveforms (`extraer_waveforms_y_pistas`)**: calcula envolventes normalizadas por pista directamente desde `mdat` para el timeline multi-pista.
- **Backend de Estudio, SQLite Migración 002 y Portapapeles Win32 en `mamba-daemon`**:
  - Migración SQLite `002_studio_library.sql` agregando `width`, `height`, `fps`, `codec`, `thumbnail_path`, `audio_tracks_count` e índices rápidos para filtros y **Auto-Prune** (cuota en GB y retención en días, protegiendo siempre `is_favorite = 1`).
  - Caché de thumbnails de clips en `%LOCALAPPDATA%\Mamba\cache\thumbnails\` + Data URL instantánea.
  - Adaptador Win32 RAII `sys/clipboard.rs` (`CF_HDROP` con `DROPFILES` UTF-16 doblemente terminado en nulo) listo para pegar directamente con `Ctrl+V` en Discord + apertura en Explorador de Windows (`/select`).
  - Nuevos contratos IPC SSOT sincronizados en Rust (`mamba-common/src/studio_ipc.rs`), TypeScript (`apps/mamba-ui/src/lib/ipc.ts`) y `fixtures/vectores_paridad.json`: `audio.vu_snapshot`, `audio.test_monitor`, `config.get`, `profiles.save`, `library.get_clip_detail`, `library.update_clip`, `library.run_prune`, `studio.export_clip`, `studio.stitch_clips` y `studio.copy_to_clipboard`.
  - Actualización de dependencias de seguridad (`rusqlite 0.44.0` / `libsqlite3-sys 0.41.0`, `time 0.3.55`, `plist 1.11.1` / `quick-xml 0.43.0`) dejando `cargo audit --file Cargo.lock` en **0 vulnerabilidades**.
- **Studio UI Completa "Obsidian & Venom" (`apps/mamba-ui`, 100 % `es-AR`, WCAG 2.2 AA+)**:
  - **Shell Industrial**: Titlebar custom sin bordes (`decorations: false`, cierre limpio `exit_app` destruyendo `mamba-ui.exe` a `0 MB` WebView2, interceptado con `<dialog>` nativo solo si hay una exportación activa), Sidebar colapsable (`64 px` ↔ `220 px`), enlace de salto por teclado y Footer de telemetría real (RAM/CPU/Encoder/Drops/Disco).
  - **Onboarding de 30 segundos (3 pasos)**: Detección GPU/Monitor → Micrófono con VU en vivo + RNNoise + FiveM/Discord → Carpeta, Cuota Auto-Prune y Hotkeys.
  - **Vista 1 (Captura)**: selector de fuente con auto-detección FiveM, toggles `Stretched 4:3 → 16:9` / `HDR → SDR` / `Cursor` / `Prepend`, acciones rápidas con anillo circular del Replay Buffer y mini-mixer en vivo.
  - **Vista 2 (Audio)**: medidores VU estéreo a 60 FPS en `<canvas>` (`VuMeterCanvas`, 0 `useState` a 60 Hz), tarjeta FiveM Smart Group con PIDs en vivo + switch Unificado/Pro-Split, selector de apps con íconos reales + punto verde de actividad, modo Exclusión, panel DSP Micrófono con prueba **Monitor 5 s** y matriz visual `T1–T6`.
  - **Vista 3 (Clips)**: grilla virtualizada (`useVirtualGrid`, probada con 120+ clips), hover-scrubbing, filtros rápidos, búsqueda, favoritos protegidos, barra de cuota + Auto-Prune y selección múltiple para Stitcher.
  - **Vista 4 (Trimmer)**: vista previa acelerada con playhead 60 Hz por DOM ref, atajos `Espacio`/`J`/`K`/`L`/`I`/`O`/`←`/`→`/`B`, waveforms multi-pista en `<canvas>`, agujas de Bookmarks clicables, Remix de Audio Post-Grabación (`T2..T6`) y botón 1-Click **"Para Discord (8/10/25/50/100 MB) + Copiar"**.
  - **Vista 5 (Ajustes)**: pestañas ARIA (`Video`, `Replay & Grabación`, `Atajos`, `Perfiles por Juego`, `HUD & Sonidos`, `Almacenamiento`) y panel fijo **"Impacto Estimado en tu PC"** conectado a `lib/costos.ts` (paridad SSOT).
- **Suite E2E Playwright (`apps/mamba-ui/e2e/studio.spec.ts`)**: valida Onboarding 3 pasos, navegación completa de las 5 vistas, grilla virtualizada, atajos de Trimmer, Remix + Compresor Discord 10 MB `CF_HDROP`, accesibilidad/teclado y destrucción limpia de `mamba-ui.exe`.

### Verificación (Fase M4)
- Rust (cifra histórica de cierre M4; conteo vigente en F01): `cargo fmt`, `cargo clippy --workspace --all-targets --locked -- -D warnings` (0 warnings), `cargo test --workspace --locked` (**85 tests en 23 suites al cierre de M4**, 0 fallos) y `cargo audit --file Cargo.lock` (**0 vulnerabilidades**).
- Frontend & SSOT: `typecheck` (0 errores), `eslint` (0 warnings), `vitest` (**10 tests**, paridad `vectores_paridad.json`), `vite build` (`31.45 kB` JS gzip), `pnpm audit --audit-level=high` (0 vulnerabilidades), `verificar-ui.mjs` (0 violaciones), `verificar-ipc.mjs` (26 métodos + 6 eventos al 100 %), `verificar-docs.mjs` y Playwright E2E (**2/2 suites en Chromium**).

### Nuevo (Fase M3)
- **Crate `mamba-replay` (`#![forbid(unsafe_code)]`, Strategy Pattern + aritmética exacta `Hns(i64)`)**:
  - **GOP Circular Ring Buffer (`gop.rs`, `storage.rs`, `ring.rs`)**: retiene paquetes comprimidos de video (`H.264`/`HEVC`/`AV1`) + audio multi-pista (`Tracks 1..=6`) alineados a Keyframes IDR con ventana configurable `15 s..=15 min`, propagando siempre `codec_private_data` (SPS/PPS/VPS/AV1C) tras rotaciones prolongadas.
  - **Dos estrategias de almacenamiento (`ReplayRingStorage`)**:
    - **`RamRingStorage`**: `0` escrituras en SSD mientras jugás y volcado a `.mp4` (`fMP4` crash-safe) sin recodificar en `< 100 ms`.
    - **`DiskRingStorage`**: segmentos binarios rotativos `.mgop` con integridad CRC-32 en `%LOCALAPPDATA%\Mamba\cache\replay\` (con bloqueo anti-OneDrive), índice mínimo en RAM (`< 1 MB` → daemon `<= 30 MB` RAM) y limpieza determinista al rotar y en `Drop` (`0` fugas de archivos).
  - **Motor Prepend Buffer (`prepend.rs`)**: al escalar de Instant Replay a grabación completa (`Alt+F9`), antepone sin cortes los últimos `X` segundos re-basados exactamente a `Hns(0)` y sincroniza el empalme al flujo en vivo de video y audio sin saltos ni retrocesos.
  - **Bookmarks (`F7`) y Capturas Instantáneas (`F11`) (`screenshot.rs`)**: retención/expiración de marcadores en ventana persistidos en SQLite (`bookmarks`) e incrustados como capítulos estándar `udta`/`chpl` en `mamba-mux`, más codificadores puros Rust **PNG lossless** y **WebP lossless (`VP8L`)** con guardado atómico.
- **Crate `mamba-watcher` (`unsafe` aislado en `sys/` con `// SAFETY:`, 100 % Anti-Cheat Safe)**:
  - **Game Watcher & Perfiles Automáticos (`profiles.rs`, `watcher.rs`)**: detecta juegos vía `CreateToolhelp32Snapshot` + `GetForegroundWindow` leyendo patrones FiveM SSOT de `profiles/app_families.toml` (`GTAProcess` + `ChromeBrowser`), aplica perfiles automáticos desde SQLite (`game_profiles`) y restaura la configuración base al salir.
  - **Protección de Privacidad en Alt-Tab**: pausa/congela la captura mediante bandera atómica lock-free cuando el juego objetivo pierde foco y reanuda al volver.
  - **Hotkeys Globales + Raw Input (`hotkeys.rs`, `sys/raw_input.rs`)**: combina `RegisterHotKey` (teclado) con `RegisterRawInputDevices` (`RIDEV_INPUTSINK` / `WM_INPUT`, cero hooks sobre juegos) para soportar botones laterales de mouse (`Mouse4`/`Mouse5`/`MouseMiddle`) y Push-to-Talk sin conflictos.
  - **Recuperador al Iniciar Daemon (`recovery.rs`)**: escanea grabaciones interrumpidas (`*.mamba.part`), repara truncando fragmentos finales incompletos usando `mamba_mux::inspeccionar_fmp4`, renombra atómicamente a `.mp4`, indexa en SQLite y notifica vía `event.clip_saved`, `event.warning` y HUD.
- **Crate `mamba-hud` (`unsafe` aislado en `sys/` con `// SAFETY:`)**:
  - **Cápsula Direct2D + DirectComposition (`sys/dcomp_window.rs`, `model.rs`, `renderer.rs`)**: ventana click-through (`WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE`) con verificación obligatoria de `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` (100 % invisible en la grabación), estética "Obsidian & Venom", estados (`Replay armado`, `REC` + cronómetro, `Privacidad`, `Mic muteado`, alerta `"Mic silenciado mientras hablás"`) y toasts efímeros (`"✓ Clip guardado"`, `"⚑ Marcador #N"`, `"✓ Captura guardada"`).
  - **Feedback Sonoro Auto-Excluido (`sound.rs`, `sys/audio_cue.rs`)**: cues sintetizados en PCM 48 kHz estéreo con volumen independiente reproducidos vía WASAPI desde `mamba-daemon.exe` (auto-excluido por `[[internal_exclude]]`).
- **Orquestación Completa en `mamba-daemon` y Contratos SSOT (`mamba-common` / `apps/mamba-ui/src/lib/ipc.ts`)**:
  - Conectados `capture.toggle_replay`, `capture.save_replay`, `capture.add_bookmark`, `capture.screenshot`, `config.update`, eventos push (`event.state_changed`, `event.game_detected`, `event.clip_saved`, `event.warning`), escritura `*.mamba.part` → `.mp4`, Game Watcher, Raw Input y HUD DirectComposition.

### Verificación (Fase M3)
- Suite completa del workspace: **80 tests en 23 suites (0 fallos, 0 warnings de `clippy --locked -D warnings`)**, incluyendo estrés de rotación larga (RAM Ring 0 escrituras SSD + volcado `< 100 ms`; Disk Ring 10 min con `< 1 MB` RAM y 0 fugas `.mgop`), Prepend `fMP4` sin saltos de timestamp, Game Watcher + privacidad Alt-Tab, recuperación íntegra de `*.mamba.part`, screenshots PNG/WebP y HUD DirectComposition con `WDA_EXCLUDEFROMCAPTURE`.

### Nuevo (Fase M2)
- **Crate `mamba-audio` (Arquitectura Hexagonal + `unsafe` aislado en `sys/` con `// SAFETY:` y Guardas RAII)**:
  - **Enumerador Dinámico WASAPI (`sys/sessions.rs` + `sys/icons.rs`)**: descubre sesiones activas con `IAudioSessionManager2`, mide actividad sonora en vivo vía `IAudioMeterInformation`, extrae y cachea íconos `.exe` en PNG Base64 (codificador PNG + Base64 propio cero dependencias pesadas), resuelve árboles padre-hijo Win32 y escucha cambios de dispositivos/sesiones en vivo con `IMMNotificationClient` (hot-swap) e `IAudioSessionNotification`.
  - **Process Family Resolver SSOT (`families.rs`)**: carga declarativamente `profiles/app_families.toml` y overrides del usuario (`app_families_user.toml`). Resuelve FiveM completo (`FiveM_*GTAProcess.exe` + `FiveM_*ChromeBrowser.exe` en builds `b2802`/`b2944`/`b3095`/`b3258` + subprocesos CEF bajo ruta FiveM), deduplica árboles padre-hijo para jamás capturar doble, soporta switch 1-click **Unificado** ↔ **Pro-Split** con re-enganche rápido `< 150 ms`, resuelve Discord/PTB/Canary/Vesktop/ArmCord, TeamSpeak, Spotify, apps personalizadas y Modo Exclusión (`PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE`), auto-excluyendo siempre `mamba-daemon` y `mamba-ui`.
  - **Mezclador Lock-Free Float32 Stereo 48 kHz (`mixer.rs` + `resampler.rs` + `sys/loopback.rs`)**: corre en hilo MMCSS `"Pro Audio"` sobre ring buffers SPSC `rtrb` con cero alocaciones y cero `Mutex::lock()` en callbacks; reloj exacto por `Samples` → `Hns`, inyección de silencio digital cuando una app no emite audio, resampler Hermite cúbico con controlador PI anti-drift (`< 10 ms` en 60 min), matriz de **6 pistas simultáneas** (**Track 1 siempre Master Mix** con limitador `-0.5 dBFS` + Tracks 2..6 Stems) y escritura atómica a 60 Hz en `VuSharedBlock`.
  - **Cadena DSP de Micrófono Zero-Alloc (`dsp.rs`)**: Static Pipeline pre-asignado: High-Pass 80 Hz Butterworth opcional → RNNoise (`nnnoiseless` sin default-features, mezcla Dry/Wet `0–100 %`) → Noise Gate con histéresis → Compresor vocal con auto makeup → Limitador True-Peak (`-1.0 dBFS`) → Push-to-Talk sync con *release tail* configurable.
  - **Codificación AAC-LC / Opus (`sys/aac_mft.rs` + `audio_encoder.rs`)**: codificador nativo Windows Media Foundation AAC-LC MFT (raw AAC + `AudioSpecificConfig` real) y soporte Opus (`dOps`) integrados en `ActiveAudioRecording` (`session.rs`).
- **Extensión Multi-Pista en `mamba-mux` (`#![forbid(unsafe_code)]`)**:
  - Soporte `fMP4` crash-safe para video + hasta **6 pistas de audio simultáneas** (`mp4a`/`esds` para AAC-LC y `Opus`/`dOps` para Opus) con múltiples `traf` por fragmento `moof`+`mdat`, Track 1 Master Mix habilitado por defecto (`alternate_group = 1`) y validador estructural multi-pista en `inspeccionar_fmp4`.
- **Contratos SSOT e Integración IPC en `mamba-common`, `mamba-daemon` y `mamba-ui`**:
  - Nuevo módulo `mamba_common::audio`, error `MambaError::Audio`, `VuChannelSlot::channel_hash: AtomicU64`, contratos tipados `ListAudioSessionsResult`, `SetAudioChannelParams`/`Result` y `SetFivemModeResult` reflejados en `apps/mamba-ui/src/lib/ipc.ts` y validados por `scripts/verificar-ipc.mjs`.
  - Comandos IPC `audio.list_sessions`, `audio.set_channel` y `audio.set_fivem_mode` conectados al `AudioEngine` real y al `VuShmGuard` en `mamba-daemon`, junto con grabación `fMP4` multi-pista integrada en `pipeline.rs`.

### Verificación (Fase M2)
- Simulación continua de 60 minutos (360 000 bloques de 10 ms) con fuente a 44.1 kHz y deriva +150 ppm: **drift < 10 ms** y **0 underruns**.
- Integración end-to-end 6 pistas (Mezclador lock-free + DSP RNNoise + Media Foundation AAC-LC MFT real + Opus + `mamba-mux` `fMP4`): 7 pistas verificadas (`1 vide + 6 soun`), Track 1 `"Master Mix"` habilitado y recuperación crash-safe íntegra tras truncado abrupto.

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
