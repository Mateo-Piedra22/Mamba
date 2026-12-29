# AGENTS.md — Reglas Maestras Permanentes de Mamba

Este archivo define las reglas obligatorias y permanentes para cualquier desarrollador humano o agente de IA que trabaje en el repositorio **Mamba**. Antes de escribir o modificar código, leer los documentos pertinentes en `docs/`.

---

## 1. Identidad del Proyecto
**Mamba** es un grabador de juegos/pantalla e *Instant Replay* **100 % local, ultra-ligero y de bajísimo consumo para Windows 10/11 (x64)**, diseñado específicamente para resolver la arquitectura de audio multi-proceso de **FiveM** (`GTAProcess` + `ChromeBrowser`) y superar a Medal.tv y Ombra en eficiencia, calidad, audio multi-pista y experiencia de usuario.

---

## 2. Idioma Obligatorio (100 % Español `es-AR`)
- **Todo** lo visible para personas y documentación debe escribirse en español rioplatense neutro (`es-AR`):
  - Textos de interfaz de usuario, etiquetas, botones, tooltips, alertas, toasts y mensajes de error.
  - Comentarios de código (`//`, `/* */`) y comentarios de documentación (`///`, JSDoc).
  - Documentación (`README.md`, `AGENTS.md`, `SECURITY.md`, `CONTRIBUTING.md`, `CHANGELOG.md`, `docs/*.md`).
  - Plantillas de Pull Request e Issues y nombres de jobs/steps en workflows de GitHub Actions.
  - Mensajes de commit (Conventional Commits en español: `feat(m0): ...`, `perf(capture): ...`, `fix(audio): ...`, `docs: ...`).
- Los nombres técnicos de APIs nativas de Windows/Rust/CSS (`ID3D11Texture2D`, `WASAPI`, `NVENC`, `fMP4`, `QPC`) conservan su nomenclatura técnica estándar.

---

## 3. Mapa de Documentación (Fuente Única de Verdad)
- `docs/01-VISION-AND-PRODUCT.md` — Visión, comparativa competitiva y catálogo completo de funcionalidades.
- `docs/02-ARCHITECTURE.md` — Arquitectura Dual-Process (`mamba-daemon` + `mamba-ui`), pipeline GPU Zero-Copy, `fMP4`, Replay Ring y presupuestos.
- `docs/03-AUDIO-ENGINE-FIVEM.md` — Motor WASAPI Process Loopback, FiveM Process Family Resolver (`GTAProcess` + `ChromeBrowser`), 6 pistas y DSP RNNoise.
- `docs/04-UI-UX-DESIGN-SYSTEM.md` — Sistema visual **"Obsidian & Venom"**, wireframes, HUD cero-hook, Changelogs y Onboarding.
- `docs/05-PROTOCOLS-AND-STANDARDS.md` — Protocolo IPC (Named Pipe + SharedMemory VU), estándares Rust/TS, benchmarks y protocolo Git.
- `docs/06-PACKAGING-UPDATER-CICD.md` — Instalador `.exe` NSIS, Portable `.zip`, Auto-Updater Ed25519 y esquema `latest.json` de Changelogs in-app.
- `docs/07-ADDONS-AND-EXTENSIONS.md` — Arquitectura modular opt-in y catálogo de Add-ons.
- `docs/08-DEVELOPMENT-ROADMAP.md` — Hitos `M0 → M6` y criterios de salida.
- `docs/adr/` — Registros de Decisiones Arquitectónicas (ADRs) y plantilla base.
- `profiles/app_families.toml` — Reglas declarativas de familias de procesos (FiveM, Discord, Spotify, etc.).
- `styles/tokens.css` — Única fuente de verdad de colores, tipografía, espaciados y animaciones.

---

## 4. Arquitectura, Rutas de Datos y Stack Oficial
1. **Separación Dual-Process Obligatoria**:
   - `mamba-daemon.exe`: Rust puro (`edition = "2024"`, MSRV `1.85+`), **sin WebView2**, corre en System Tray y ejecuta captura, audio, encoding, replay buffer, hotkeys, watcher y HUD.
   - `mamba-ui.exe`: Tauri v2 + React 19 + TypeScript estricto + Tailwind CSS v4 + Vite (`manualChunks`) + Vitest + Playwright E2E (**pnpm**, **Node.js `>= 22.22.2`**, `.nvmrc`/`.node-version` = `22.22.2`). Solo existe mientras la ventana está abierta y **debe finalizar su proceso completamente al cerrar la ventana** (`0 MB` de WebView2 mientras jugás).
2. **Ubicación Real de Datos en Windows y Bloqueo de Instancia Única**:
   - Datos del runtime: `%LOCALAPPDATA%\Mamba\` (`config.toml`, `mamba.db`, `logs/`, `cache/replay/`, `backups/`, `addons/`), sobrescribible con `MAMBA_DATA_DIR` o modo portable (`./portable_data/`).
   - **Nunca guardar la base SQLite activa ni el buffer caché de Replay dentro de OneDrive** (evita locks, corrupción y tráfico en la nube).
   - Instancia única garantizada por Win32 Named Mutex (`Local\MambaDaemonSingleInstance`) + archivo lock (`mamba.lock`).
   - Base local SQLite (`rusqlite` bundled) siempre en modo **WAL**, `foreign_keys = ON`, `busy_timeout = 5000`, con tablas migradas versionadas y FKs indexadas.
   - Secretos opcionales de add-ons (ej. credenciales S3/R2/Webhooks) protegidos exclusivamente mediante **Windows DPAPI `CurrentUser`** / Credential Manager.
3. **Zero-Copy Video Pipeline**:
   - Prohibido copiar frames sin comprimir (`BGRA`/`NV12`) de VRAM a RAM del CPU en la ruta de grabación. Todo escalado, corrección **4:3 Stretched → 16:9**, **HDR → SDR** y conversión de color ocurre en GPU (`ID3D11VideoProcessor` / HLSL) alimentando directamente al encoder hardware (NVENC / AMF / QSV).
4. **100 % Anti-Cheat Safe**:
   - PROHIBIDO inyectar DLLs en juegos, hookear `IDXGISwapChain::Present` o leer memoria de procesos de terceros (FiveM/GTA V/juegos). Usar exclusivamente APIs públicas de Windows (WGC, DXGI Desktop Duplication, WASAPI Process Loopback, DirectComposition con `WDA_EXCLUDEFROMCAPTURE`).
5. **Cero Bloat / Local-First**:
   - Sin cuentas obligatorias, sin telemetría, sin procesos de fondo innecesarios, sin dependencias masivas ni binarios redundantes.
6. **Presupuestos de Rendimiento (Bloqueantes)**:
   - `mamba-daemon.exe` en idle (tray): **≤ 15 MB RAM**, **< 0.1 % CPU**.
   - Instant Replay 1080p60 (Disk Ring): **≤ 30 MB RAM**, **< 0.8 % CPU**.
   - Grabación 1080p60 + 4 pistas de audio + RNNoise: **≤ 45 MB RAM**, **< 1.5 % CPU**, **< 0.05 % frames perdidos**.
   - Instalador `.exe`: **≤ 15 MB**.

---

## 5. Invariantes de Audio, Video, Código y Seguridad

### Arquitectura SSOT, Patrones de Diseño y Fronteras (OBLIGATORIO)
0. **Single Source of Truth (SSOT) Estricto**:
   - Contratos IPC y constantes de protocolo viven únicamente en `crates/mamba-common` + `fixtures/vectores_paridad.json` (validados por `scripts/verificar-ipc.mjs`).
   - `mamba-daemon` es el único dueño de `config.toml`, `mamba.db` y la máquina de estados de grabación; `mamba-ui` nunca escribe esos archivos directamente.
   - Reglas de familias de procesos viven únicamente en `profiles/app_families.toml`; tokens visuales únicamente en `styles/tokens.css`; notas de versión únicamente en `CHANGELOG.md`.
   - **Arquitectura Hexagonal + DAG Acíclico**: `mamba-common` es la hoja raíz; los crates de dominio (`mamba-capture`, `mamba-audio`, `mamba-encode`, `mamba-mux`, `mamba-replay`, `mamba-watcher`, `mamba-hud`, `mamba-updater`, `mamba-plugins`) **no dependen entre sí**; solo `mamba-daemon` es el **Composition Root**. Todo crate Win32/COM expone traits de puerto + adaptador `sys/` + *Fake* testeable en CI.
   - **Patrones Obligatorios** (detalle en `docs/02-ARCHITECTURE.md` Sección 10): FSM / Type-State para grabación y updater, Newtypes (`Hns(i64)`, `Samples(u64)`, `BitrateKbps(u32)`, `Pid(u32)`), RAII Drop Guards para handles Win32/COM, Strategy para captura/encoders/replay, Static Pipeline sin alocaciones para DSP, Bounded Channels (prohibido `unbounded` en media), Repository + Unit of Work en SQLite, y Store Unidireccional + Ref-Driven Canvas (60 Hz) en React.
   - Toda decisión arquitectónica mayor se registra como ADR en `docs/adr/`.

### Audio y FiveM
1. **Soporte Nativo Multi-Proceso FiveM**: Nunca asumir un solo PID. Resolver siempre la familia completa (`FiveM_*GTAProcess*` + `FiveM_*ChromeBrowser*`) con re-enganche dinámico (`< 150 ms`) y soporte para modo **Unificado** y **Pro-Split**.
2. **Track 1 siempre es Master Mix**: Todo archivo multi-pista escribe la mezcla balanceada en `Track 1` (reproducible directo en Discord/WMP/VLC) y los stems aislados en `Tracks 2..6`.
3. **Hot Path Lock-Free**: Prohibido asignar memoria (`Vec::new`, `String`, `format!`, `Box`) o tomar `Mutex` bloqueantes dentro de callbacks WASAPI o el loop de captura/encoding D3D11.
4. **Aritmética Temporal Exacta (Cero Drift)**: Prohibido acumular `f32`/`f64` para timestamps o duraciones de video/audio. Usar exclusivamente enteros exactos (`Hns(i64)` en unidades de 100 ns alineadas a QPC, `Samples(u64)`, `Milliseconds(u64)`).

### Rust (`crates/*` y `apps/mamba-ui/src-tauri`)
5. **Seguridad `unsafe` Estratificada**:
   - Crates de lógica pura (`mamba-common`, `mamba-mux`, `mamba-replay`, `mamba-updater`, `mamba-plugins`, `mamba-ui/src-tauri`): **`#![forbid(unsafe_code)]`** obligatorio.
   - Crates Win32/COM/D3D11/WASAPI (`mamba-capture`, `mamba-audio`, `mamba-encode`, `mamba-watcher`, `mamba-hud`): `unsafe` estrictamente encapsulado en módulos `sys/` o wrappers RAII con comentario obligatorio `// SAFETY:` justificando invariantes de punteros, lifetimes y threading COM.
6. **Clippy Estricto en Todo el Workspace**:
   - `unwrap_used = "deny"`, `expect_used = "deny"`, `panic = "deny"`, `dbg_macro = "deny"`, `todo = "deny"`, `unimplemented = "deny"`, `missing_docs = "warn"` (tampoco usar `.unwrap()` ni `.expect()` dentro de `#[cfg(test)]`).
   - Prohibido `let _ =` silencioso sobre errores reales; propagar o registrar explícitamente con `tracing`.
7. **Paridad Backend / Frontend**:
   - `crates/mamba-common` y `apps/mamba-ui/src/lib/` (protocolo IPC, estimador de consumo GB/h y RAM de buffer, cálculo de bitrate objetivo para Discord) deben pasar los mismos vectores compartidos (`fixtures/vectores_paridad.json`).

### Frontend (`apps/mamba-ui`)
8. **TypeScript Estricto**: `"strict": true`, `"noUncheckedIndexedAccess": true`, cero `any`.
9. **Cero Re-renders a 60 Hz**: Prohibido actualizar medidores VU o playhead con `React.useState`; usar `<canvas>` + `requestAnimationFrame` + refs.
10. **Seguridad y Pulcritud UI**:
    - Cero `dangerouslySetInnerHTML`, cero popups nativos (`alert`/`confirm`/`prompt`), cero `console.log`/`debug`/`info` en producción, cero `target="_blank"` sin `rel="noopener noreferrer"`.
    - Cero colores literales fuera de `styles/tokens.css`. Accesibilidad **WCAG 2.2 AA+**, navegación completa por teclado y respeto por `prefers-reduced-motion`.
11. **Crash-Safe y Auto-Updater**:
    - Grabación por defecto en `fMP4` (flush ≤ 2 s alineado a keyframes).
    - Toda actualización se verifica con `SHA-256` + firma `Ed25519` antes de ejecutarse y **jamás** puede reiniciar Mamba mientras haya una grabación activa.
12. **Sin Secretos en el Repositorio**: Nunca commitear llaves privadas (`*.key`, `*.pem`, `*.pfx`), `.env*`, dumps ni bases de datos reales.

---

## 6. Disciplina de Ejecución, Concurrencia y Cierre de Fase (OBLIGATORIO)

- **Máximo 3 subagentes en simultáneo** bajo cualquier circunstancia.
- **Compuerta estricta por fase (`M0 → M6`)**: Una fase debe completarse al 100 % y superar toda su auditoría antes de comenzar la siguiente.

### Protocolo Obligatorio al Terminar CADA Fase
Antes de dar una fase por terminada, el agente **DEBE** ejecutar estos 6 pasos en orden y sin saltear ninguno:
1. **Auditar el código escrito**: revisar cumplimiento de todas las reglas de este `AGENTS.md` (límites de `unsafe`, ausencia de `unwrap`/`expect`/`any`, hot paths lock-free, tokens visuales, accesibilidad, seguridad, presupuestos de memoria/CPU). Corregir cualquier hallazgo antes de seguir.
2. **Evaluar y comprobar con tests reales**: ejecutar todos los comandos de verificación aplicables a la fase (Sección 7) y confirmar `0` errores y `0` warnings.
3. **Actualizar documentación y changelogs**:
   - Marcar los entregables completados (`[x]`) en `docs/08-DEVELOPMENT-ROADMAP.md` y actualizar el estado en `README.md`.
   - Agregar la entrada detallada y formateada de la fase en `CHANGELOG.md` (bajo `[Unreleased]` o la versión liberada).
   - Actualizar `docs/02`–`07` si algún contrato IPC, esquema SQLite, comando o ruta evolucionó durante la implementación.
4. **Verificar higiene de Git**: confirmar `git status` limpio de artefactos temporales/secretos y diff revisado.
5. **Commit y Push**: hacer commit siguiendo Conventional Commits en español `es-AR` (ej. `feat(m0): inicializar workspace daemon, ui tauri e ipc named pipe`) y ejecutar `git push` al repositorio remoto (si hay remoto configurado; si aún no existe, avisarlo explícitamente al usuario).
6. **Reporte Final de Cierre**: entregar un resumen conciso confirmando que la fase está 100 % completa, auditada, verificada y pusheada, adjuntando los resultados reales de los checks y dejando todo listo para el prompt de la siguiente fase.

---

## 7. Comandos de Verificación Obligatorios

*(Activar progresivamente conforme se crea cada componente a partir de `M0`; a partir de `M4` todos son obligatorios en cada cierre de fase y en CI.)*

```powershell
# Rust (Workspace completo)
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo audit --file Cargo.lock                                   # obligatorio en CI; local si está instalado

# Frontend (apps/mamba-ui)
pnpm --dir apps/mamba-ui typecheck
pnpm --dir apps/mamba-ui lint
pnpm --dir apps/mamba-ui test:coverage
pnpm --dir apps/mamba-ui build
pnpm --dir apps/mamba-ui audit --audit-level=high

# Auditorías automáticas del repositorio (desde M0/M4)
node scripts/verificar-ui.mjs                                   # sin colores literales, sin alert/console/dangerouslySetInnerHTML
node scripts/verificar-ipc.mjs                                  # paridad de comandos IPC y vectores compartidos
node scripts/verificar-docs.mjs                                 # consistencia entre docs, roadmap y changelog
pnpm --dir apps/mamba-ui exec playwright test                   # E2E UI (desde M4)
```
