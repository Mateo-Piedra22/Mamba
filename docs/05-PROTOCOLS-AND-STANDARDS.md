# 05 — Protocolos de Ingeniería, Contratos IPC y Estándares

Este documento fija las **reglas técnicas obligatorias** que garantizan que Mamba permanezca ultra-ligero, estable y mantenible durante todo su desarrollo.

---

## 1. Protocolo IPC (`mamba-daemon` ↔ `mamba-ui`)

La comunicación entre el daemon nativo Rust y la UI Tauri usa **dos canales especializados** para evitar cualquier overhead en los hilos de captura y audio:

### Canal A: Control y Eventos (Windows Named Pipe)
- **Ruta**: `\\.\pipe\mamba-control-v1-<USER_SID_HASH>` (aislado por sesión de usuario, sin puertos TCP abiertos ni alertas de Windows Firewall).
- **Descubrimiento seguro**: `mamba-daemon` publica la sesión activa (`pid`, `protocol_version`, `pipe_name`, `vu_shm_name`) en `mamba.lock` dentro de la carpeta de datos local (`%LOCALAPPDATA%\Mamba` o modo portable); `mamba-ui` valida los prefijos oficiales antes de conectar (`#![forbid(unsafe_code)]`).
- **Framing**: `[u32 little-endian payload length][payload JSON-UTF8 o MessagePack]`. Cada marco del servidor es un `ServerFrame` (`untagged`): una `IpcResponse` (`id`/`ok`/`result`/`error`) o un `IpcPushEvent` (`{"event": "event.*", "payload": {...}}`). El servidor escribe los eventos push pendientes **antes** de la respuesta de cada solicitud; el cliente lee marcos hasta recibir su respuesta y reenvía los eventos a la UI (`mamba://event` en Tauri + `suscribirEventosPush()` en `src/lib/ipc.ts`).
- **Concurrencia y seguridad**: pool de instancias Named Pipe con un hilo por cliente (tope de 8 conexiones simultáneas), timeouts de lectura/escritura de 10 s, `PIPE_REJECT_REMOTE_CLIENTS` y DACL explícita limitada al SID del usuario actual (`D:P(A;;GA;;;<SID>)`). `mamba.lock` se publica recién cuando el Named Pipe ya escucha; el cliente reintenta `ERROR_FILE_NOT_FOUND` (2) y `ERROR_PIPE_BUSY` (231) con backoff 5 × 100 ms.
- **Semántica**: Request/Response correlacionado por `id` + Server-Push Events con backlog acotado (256 eventos) entregados por el pipe.

#### Comandos Principales (UI → Daemon)
| Método | Parámetros | Respuesta |
| :--- | :--- | :--- |
| `daemon.ping` | `{}` | `{ pong: true, protocol_version, daemon_version, daemon_pid, uptime_ms }` |
| `daemon.status` | `{}` | Estado completo: `mode`, `tray_state`, `active_game`, `encoder`, `ram_mb`, `cpu_pct`, `gpu_enc_pct`, `dropped_frames`, `replay_fill_sec`, `disk_free_gb`, `daemon_pid`, `pipe_name`, `vu_shm_name`, `uptime_ms` |
| `capture.list_targets` | `{}` | `{ monitors: CaptureTarget[], windows: CaptureTarget[], encoders: EncoderInfo[] }` |
| `capture.start_recording` | `{ profile_id?, prepend_replay?: bool, target_id?, game_name?, backend?, stretch_4_3_to_16_9?, hdr_to_sdr?, capture_cursor?, codec?, fps? }` | `{ session_id, file_path, backend, encoder, width, height, fps }` |
| `capture.stop_recording` | `{}` | `{ clip_id, file_path, duration_ms, bytes, frames_encoded, dropped_frames, fragments_written }` |
| `capture.save_replay` | `{ duration_sec?, game_name? }` | `{ clip_id, file_path, duration_ms, bytes, dump_elapsed_ms, bookmarks_attached }` |
| `capture.toggle_replay` | `{ enabled: bool }` | `{ enabled: bool, mode, tray_state }` |
| `capture.add_bookmark` | `{ label?: string }` | `{ bookmark_id, timestamp_ms, label, clip_id? }` |
| `capture.screenshot` | `{ format: "png" \| "webp" }` | `{ file_path, format, width, height, bytes }` |
| `audio.list_sessions` | `{}` | `{ sessions: AudioSessionInfo[], fivem_mode, process_loopback_supported, channels: AudioChannelConfig[], warnings }` |
| `audio.set_channel` | `{ channel_id, display_name?, volume_db, muted, tracks: u8[], mode?, dsp? }` | `{ ok: true, channel: AudioChannelConfig }` |
| `audio.set_fivem_mode` | `{ mode: "unified" \| "pro_split" }` | `{ ok: true, mode, channels: AudioChannelConfig[] }` |
| `audio.vu_snapshot` | `{}` | `{ sequence, shm_name, channels: VuMeterSample[] }` (lectura atómica del bloque Shared Memory VU) |
| `audio.test_monitor` | `{ enabled: bool, duration_secs?: u8 }` | `{ active, remaining_secs, gain_reduction_db }` — captura real del micrófono predeterminado (WASAPI) y publica el pico en el bloque VU SHM |
| `audio.list_devices` | `{}` | `{ outputs: AudioDeviceInfo[], inputs: AudioDeviceInfo[] }` — endpoints WASAPI activos con nombre e indicador de predeterminado |
| `audio.remove_channel` | `{ channel_id: string }` | `{ ok: bool, channels: AudioChannelConfig[] }` (no permite quitar `mic`; persiste en `audio_channels.json`) |
| `config.get` | `{}` | `{ config: MambaConfig, profiles: GameProfileItem[], storage_usage: StorageUsageSummary, data_dir }` |
| `config.update` | `{ patch: PartialConfig }` | `{ applied: bool, restart_pipeline: bool, restart_required: bool, warnings: string[] }` (transaccional: valida sobre copia y persiste atómico; si falla, `config.toml` queda intacto) |
| `profiles.save` | `{ action: "upsert" \| "delete", id?, name?, exe_pattern?, video_codec?, cqp_level?, fivem_mode?, replay_duration_secs? }` | `{ profiles: GameProfileItem[], saved?: GameProfileItem }` |
| `library.list_clips` | `{ filter?, game?, search?, sort?, limit?, offset? }` | `{ items: ClipMeta[], total: u32, quota_used_bytes, quota_max_bytes, games }` |
| `library.get_clip_detail` | `{ clip_id, waveform_bins? }` | `{ clip, bookmarks, audio_tracks, waveforms, file_exists }` |
| `library.update_clip` | `{ clip_id, action: "toggle_favorite" \| "delete" \| "open_explorer" \| "duplicate" \| "add_bookmark", timestamp_ms?, label? }` | `{ ok, clip?, bookmark?, message }` |
| `library.run_prune` | `{ dry_run: bool }` (obligatorio salvo `params: null`, que simula) | `{ pruned_count, freed_bytes, protected_skipped, storage_usage }` |
| `studio.export_clip` | `{ clip_id, in_ms, out_ms, mode: "lossless" \| "reencode" \| "discord_target", target_mb?, track_gains?, copy_clipboard: bool }` | `{ job_id, output_clip_id, output_path, mode, duration_ms, size_bytes, elapsed_ms, target_video_kbps?, copied_to_clipboard, audio_remixed }` |
| `studio.stitch_clips` | `{ clip_ids: i64[], output_title?, copy_clipboard?: bool }` | `{ output_clip_id, output_path, clips_merged, duration_ms, size_bytes, elapsed_ms, copied_to_clipboard }` |
| `studio.copy_to_clipboard` | `{ file_path }` | `{ copied: bool, file_path }` |
| `updater.status` | `{}` | `{ phase, current_version, channel, mode, downloaded_bytes, total_bytes, speed_mbps, sha256_verified, ed25519_verified, can_apply_now, deferred_reason?, backup_path?, pending_release?, history, show_whats_new_modal, whats_new_release? }` |
| `updater.check` | `{ channel?: "stable" \| "beta", force?: bool }` | `{ update_available: bool, current_version, release?: ReleaseManifest, status }` |
| `updater.download` | `{ version?: string }` | `{ verified: bool, installer_path, sha256, ed25519_verified, size_bytes, status }` |
| `updater.install` | `{ defer_until_idle?: bool }` | `{ scheduled: bool, applied_immediately: bool, deferred: bool, backup_path?, message, status }` |
| `updater.dismiss_whats_new` | `{ version, disable_future?: bool }` | `{ ok: true, last_seen_version, show_whats_new }` |
| `diagnostics.export_bundle` | `{ sanitize_user_paths?: bool }` | `{ zip_path, size_bytes, files_included[], sanitized }` |

#### Eventos Push (Daemon → UI)
- `event.state_changed` (Idle / ReplayArmed / Recording / Saving)
- `event.game_detected` (`{ exe, title, matched_profile, fivem_pids: { game_pid, nui_pids[] } }`)
- `event.clip_saved` (`{ clip_meta }`)
- `event.export_progress` (`{ job_id, pct, speed_x, done, output_path? }`)
- `event.audio_sessions_changed` (cuando abre/cierra FiveM, Discord o un navegador)
- `event.warning` (ej. disco bajo, conflicto Exclusive Mode, actualización lista)

### Canal B: Telemetría de Audio 60 Hz (Shared Memory Lock-Free)
Para que los medidores VU en la UI se muevan fluidos a 60 FPS **sin serializar JSON 60 veces por segundo**:
- Nombre: `Local\MambaVuShmV1-<USER_SID_HASH>`.
- Layout `#[repr(C)]` fijo (tamaño total < 2 KB):
  ```rust
  #[repr(C)]
  pub struct VuChannelSlot {
      pub channel_hash: AtomicU64,
      pub rms_left_bits: AtomicU32,   // f32::to_bits()
      pub rms_right_bits: AtomicU32,
      pub peak_left_bits: AtomicU32,
      pub peak_right_bits: AtomicU32,
      pub clipped_flag: AtomicU32,
      pub active_pids_count: AtomicU32,
  }

  #[repr(C)]
  pub struct VuSharedBlock {
      pub magic: u32,                 // 0x4D414D42 ("MAMB")
      pub version: u32,
      pub sequence: AtomicU64,
      pub channel_count: AtomicU32,
      pub slots: [VuChannelSlot; 32],
  }
  ```
- El hilo de audio escribe con `Ordering::Relaxed` (cero mutex, cero esperas). Si la UI no está abierta, el bloque ni siquiera se mapea en otro proceso.

---

## 2. Reglas Estrictas de Código — Rust (`crates/*`)

1. **Cero Alocaciones en Rutas Críticas (Hot Paths)**:
   - Prohibido `Vec::new`, `String::from`, `format!`, `Box::new` o `Mutex::lock()` bloqueante dentro del callback de audio WASAPI o el loop de captura D3D11.
   - Usar ring buffers SPSC pre-asignados (`ringbuf` / `rtrb`) y pools fijos de texturas GPU.
2. **Aritmética Temporal Exacta (Cero Drift)**:
   - Prohibido acumular `f32`/`f64` para timestamps o duraciones de video/audio. Usar siempre enteros exactos: `Hns(i64)` (unidades de `100 ns` alineadas a QPC / Media Foundation), `Samples(u64)` y `Milliseconds(u64)`.
3. **Manejo de Errores Explícito y Lints Estrictos (`[workspace.lints.clippy]`)**:
   - `unwrap_used = "deny"`, `expect_used = "deny"`, `panic = "deny"`, `dbg_macro = "deny"`, `todo = "deny"`, `unimplemented = "deny"`, `missing_docs = "warn"` en todo el workspace (incluyendo `#[cfg(test)]`).
   - Prohibido `let _ =` silencioso sobre errores reales; usar `thiserror` en crates de librería con códigos semánticos (`MambaError::*`) y `anyhow` solo en el punto de entrada de `mamba-daemon`.
4. **Seguridad `unsafe` Estratificada y COM / Win32**:
   - Crates de lógica pura (`mamba-common`, `mamba-mux`, `mamba-replay`, `mamba-updater`, `mamba-plugins`, `apps/mamba-ui/src-tauri`): **`#![forbid(unsafe_code)]`** obligatorio.
   - Crates Win32/COM (`mamba-capture`, `mamba-audio`, `mamba-encode`, `mamba-watcher`, `mamba-hud`): todo `unsafe` encapsulado en módulos `sys/` o wrappers RAII con comentario `// SAFETY: ...` justificando invariantes de punteros, lifetimes y modelo de hilos COM (`COINIT_MULTITHREADED`).
5. **Paridad Backend / Frontend (`fixtures/vectores_paridad.json`)**:
   - Contratos IPC, cálculo de tamaño de Replay Buffer, estimador de `GB/hora` y calculadora de bitrate para Discord deben pasar los mismos vectores de prueba en `crates/mamba-common` y `apps/mamba-ui/src/lib/`.
6. **Hilos y Prioridades**:
   - Hilo de Audio: `AvSetMmThreadCharacteristicsW("Pro Audio")`.
   - Hilo de Captura/Encoder: prioridad `THREAD_PRIORITY_ABOVE_NORMAL`.
   - Hilo de Muxing/Disco: prioridad normal con buffer I/O asíncrono para que un HDD lento nunca frene al encoder GPU.
7. **Linting y Auditoría Obligatorios**:
   - `cargo fmt --all -- --check`
   - `cargo clippy --workspace --all-targets --locked -- -D warnings`
   - `cargo test --workspace --locked`
   - `cargo audit --file Cargo.lock`

---

## 3. Reglas Estrictas de Código — Frontend (`apps/mamba-ui`)

1. **TypeScript Estricto y Runtime Pinneado**: `"strict": true`, `"noUncheckedIndexedAccess": true`, cero `any`, `pnpm` y **Node.js `>= 22.22.2`** (`.nvmrc` / `.node-version`).
2. **Cero Re-renders de React a 60 Hz**:
   - Los medidores VU y la cabeza de reproducción (*playhead*) del Trimmer se actualizan vía `requestAnimationFrame` + `<canvas>` o refs DOM directos (`transform`), **nunca** vía `setState` a 60 Hz.
3. **Seguridad UI y Scripts de Auditoría**:
   - Cero `dangerouslySetInnerHTML`, cero popups nativos (`alert`/`confirm`/`prompt`), cero `console.log`/`debug`/`info` en producción, cero `target="_blank"` sin `rel="noopener noreferrer"`.
   - Validado automáticamente con `node scripts/verificar-ui.mjs`, `node scripts/verificar-ipc.mjs` y `node scripts/verificar-docs.mjs`.
4. **Destrucción Limpia al Cerrar**:
   - Interceptar el cierre solo si hay una exportación activa en curso (mostrar diálogo de confirmación); en cualquier otro caso, cerrar el proceso `mamba-ui.exe` completamente para devolver el 100 % de RAM a Windows.
5. **Estilos y Accesibilidad**:
   - Usar exclusivamente los tokens definidos en `styles/tokens.css` (cero colores literales). Cumplir **WCAG 2.2 AA+**, navegación completa por teclado, `tabular-nums` en valores numéricos y soporte para `prefers-reduced-motion`.

---

## 4. Logging, Diagnóstico y Crash Reports (100 % Locales)

- **Logs Rotativos**: `%LOCALAPPDATA%\Mamba\logs\mamba-daemon.log` (rotación diaria, máx. 5 archivos de 5 MB, usando `tracing` + `tracing-appender`).
- **Nivel por defecto**: `INFO` (sin loguear por frame). Modo `DEBUG` activable desde Ajustes → Diagnóstico para reportar bugs.
- **Botón "Exportar Paquete de Diagnóstico"**: genera un `.zip` local con logs sanitizados (sin rutas de usuario privadas si se marca), info de GPU/driver, versión de Windows, procesos de audio detectados y `config.toml` — listo para adjuntar en un Issue de GitHub.
- **Minidumps locales**: ante un panic inesperado en Rust, escribir backtrace en `crash-YYYYMMDD-HHMMSS.log` y reiniciar automáticamente el watcher si es seguro.

---

## 5. Protocolo de Benchmarking y Validación de Rendimiento

Antes de cada Release (`vX.Y.Z`), ejecutar el protocolo de verificación en máquina real con **FiveM activo**:

| Prueba | Criterio de Aprobación (Pass) |
| :--- | :--- |
| **Test 1 — Idle Tray (10 min)** | `mamba-daemon.exe` ≤ 15 MB Private Working Set, CPU promedio < 0.1 %, 0 leaks de handles Win32. |
| **Test 2 — FiveM 1080p60 Replay 2 min (30 min juego)** | CPU promedio < 1.0 %, ΔFPS en FiveM < 1 % vs. Mamba cerrado, 0 frames dropped, audio `GTAProcess` + `ChromeBrowser` sin cortes ni desfase. |
| **Test 3 — FiveM Multi-Track + Discord + Mic RNNoise** | 60 min continuos: verificar en DaVinci/VLC que Track 1 suena balanceado y Tracks 2–5 están perfectamente sincronizados (< 10 ms drift al minuto 60). |
| **Test 4 — Simulación de Crash (`taskkill /F`)** | Matar `mamba-daemon.exe` a mitad de grabación: el `.mp4` parcial debe reproducirse sin errores hasta los últimos 2 s y recuperarse al relanzar. |
| **Test 5 — Ciclo Apertura/Cierre UI (20x)** | Abrir y cerrar `mamba-ui.exe` 20 veces mientras graba FiveM: 0 frames perdidos en el video y 0 crecimiento residual de RAM en `mamba-daemon`. |
| **Test 6 — Discord 1-Click Compress** | Clip de 90 s (220 MB) comprimido a target `10 MB` → archivo final ≤ `9.95 MB`, tiempo ≤ 6 s en NVENC, pegable directo con `Ctrl+V` en Discord. |

---

## 6. Protocolo SSOT, ADRs y Anti-Patrones Prohibidos

### Verificación Automática de SSOT (Bloqueante en CI)
- **`scripts/verificar-ipc.mjs`**: falla si existe un comando IPC declarado en `mamba-common` sin contraparte tipada en `apps/mamba-ui/src/lib/ipc.ts` (o viceversa), o si `fixtures/vectores_paridad.json` está desfasado.
- **`scripts/verificar-ui.mjs`**: falla si detecta colores literales (`#hex`, `rgb()`, `hsl()`) fuera de `styles/tokens.css`, `dangerouslySetInnerHTML`, `alert`/`confirm`/`prompt`, `console.log`/`debug`/`info`, `target="_blank"` sin `rel="noopener noreferrer"` o `as any`.
- **`scripts/verificar-docs.mjs`**: verifica enlaces internos rotos entre `README.md`, `AGENTS.md` y `docs/*.md`, presencia de `CHANGELOG.md` y coherencia de versiones.

### Anti-Patrones Prohibidos (Rechazo Automático en Auditoría)
- **God Objects / Mega-archivos**: módulos > 600 líneas que mezclen Win32/COM, lógica de negocio y persistencia (dividir en Puerto + Adaptador `sys/` + Dominio).
- **Dependencias Circulares o Laterales entre Crates**: los crates de dominio nunca se importan entre sí; solo `mamba-daemon` (Composition Root) los orquesta.
- **Colas No Acotadas (`unbounded`) en Rutas de Media**: toda cola de frames o bloques PCM debe tener capacidad fija y política explícita de descarte/alerta.
- **Lógica Duplicada de Dominio en UI**: el frontend nunca calcula estados de grabación ni muta archivos `config.toml` / `mamba.db` directamente.
- **Cambios Arquitectónicos Sin ADR**: cualquier cambio estructural relevante requiere un archivo en `docs/adr/`.

---

## 7. Protocolo Git y Convenciones de Commits

- **Ramas**:
  - `main`: siempre compilable y estable (protegida).
  - `feat/<tema>`, `fix/<tema>`, `perf/<tema>`, `docs/<tema>`.
- **Conventional Commits** (alimentan automáticamente el generador de `CHANGELOG.md` y el visor in-app):
  - `feat(audio): soporte Pro-Split para FiveM ChromeBrowser`
  - `perf(capture): eliminar copia staging en conversión HDR→SDR`
  - `fix(mux): reparar recuperación de fragmento final fMP4`
  - `ui(trimmer): agregar compresión 1-click para Discord 10 MB`
  - `chore(release): v1.0.0`
