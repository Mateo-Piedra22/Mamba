#!/usr/bin/env node
/**
 * Auditoría automática SSOT de contratos IPC entre:
 * 1. `crates/mamba-common/src/ipc.rs` (Rust — fuente primaria)
 * 2. `apps/mamba-ui/src/lib/ipc.ts` (TypeScript — espejo validado)
 * 3. `fixtures/vectores_paridad.json` (vectores compartidos)
 */

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "..");

const RUST_IPC_PATH = path.join(repoRoot, "crates", "mamba-common", "src", "ipc.rs");
const RUST_STUDIO_IPC_PATH = path.join(repoRoot, "crates", "mamba-common", "src", "studio_ipc.rs");
const RUST_UPDATER_IPC_PATH = path.join(repoRoot, "crates", "mamba-common", "src", "updater_ipc.rs");
const TS_IPC_PATH = path.join(repoRoot, "apps", "mamba-ui", "src", "lib", "ipc.ts");
const FIXTURE_PATH = path.join(repoRoot, "fixtures", "vectores_paridad.json");

function extraerBloqueRust(source, enumName) {
  const regex = new RegExp(`pub\\s+enum\\s+${enumName}\\s*\\{([\\s\\S]*?)\\n\\}`);
  const match = source.match(regex);
  if (!match) {
    throw new Error(`No se encontró 'pub enum ${enumName}' en ${RUST_IPC_PATH}`);
  }
  const bloque = match[1] ?? "";
  const nombres = [];
  const renameRegex = /#\[serde\(rename\s*=\s*"([^"]+)"\)\]/g;
  let m;
  while ((m = renameRegex.exec(bloque)) !== null) {
    if (m[1]) {
      nombres.push(m[1]);
    }
  }
  return nombres;
}

function extraerArrayTs(source, constName) {
  const regex = new RegExp(
    `export\\s+const\\s+${constName}\\s*=\\s*\\[([\\s\\S]*?)\\]\\s*as\\s+const`,
  );
  const match = source.match(regex);
  if (!match) {
    throw new Error(`No se encontró 'export const ${constName}' en ${TS_IPC_PATH}`);
  }
  const bloque = match[1] ?? "";
  const nombres = [];
  const strRegex = /"([^"]+)"/g;
  let m;
  while ((m = strRegex.exec(bloque)) !== null) {
    if (m[1]) {
      nombres.push(m[1]);
    }
  }
  return nombres;
}

function compararConjuntos(etiqueta, origenA, listaA, origenB, listaB, errores) {
  const setA = new Set(listaA);
  const setB = new Set(listaB);

  for (const item of setA) {
    if (!setB.has(item)) {
      errores.push(`[${etiqueta}] Presente en ${origenA} pero ausente en ${origenB}: '${item}'`);
    }
  }
  for (const item of setB) {
    if (!setA.has(item)) {
      errores.push(`[${etiqueta}] Presente en ${origenB} pero ausente en ${origenA}: '${item}'`);
    }
  }
  if (listaA.length !== setA.size) {
    errores.push(`[${etiqueta}] Se detectaron duplicados en ${origenA}`);
  }
  if (listaB.length !== setB.size) {
    errores.push(`[${etiqueta}] Se detectaron duplicados en ${origenB}`);
  }
}

function main() {
  for (const archivo of [
    RUST_IPC_PATH,
    RUST_STUDIO_IPC_PATH,
    RUST_UPDATER_IPC_PATH,
    TS_IPC_PATH,
    FIXTURE_PATH,
  ]) {
    if (!fs.existsSync(archivo)) {
      console.error(`Error: archivo requerido inexistente: ${archivo}`);
      process.exit(1);
    }
  }

  const rustSource = fs.readFileSync(RUST_IPC_PATH, "utf8");
  const rustCombinedSource = `${rustSource}\n${fs.readFileSync(RUST_STUDIO_IPC_PATH, "utf8")}\n${fs.readFileSync(RUST_UPDATER_IPC_PATH, "utf8")}`;
  const tsSource = fs.readFileSync(TS_IPC_PATH, "utf8");
  const fixture = JSON.parse(fs.readFileSync(FIXTURE_PATH, "utf8"));

  const errores = [];

  const rustMethods = extraerBloqueRust(rustSource, "IpcMethod");
  const rustEvents = extraerBloqueRust(rustSource, "IpcEventName");
  const rustAudioHealthCodes = extraerBloqueRust(rustSource, "AudioHealthWarningCode");
  const tsMethods = extraerArrayTs(tsSource, "IPC_METHODS");
  const tsEvents = extraerArrayTs(tsSource, "IPC_EVENTS");
  const tsAudioHealthCodes = extraerArrayTs(tsSource, "AUDIO_HEALTH_WARNING_CODES");

  const fixtureMethods = Array.isArray(fixture?.ipc?.methods) ? fixture.ipc.methods : [];
  const fixtureEvents = Array.isArray(fixture?.ipc?.events) ? fixture.ipc.events : [];
  const fixtureAudioHealthCodes = Array.isArray(fixture?.audio_health?.warning_codes)
    ? fixture.audio_health.warning_codes
    : [];

  if (rustMethods.length === 0 || rustEvents.length === 0) {
    errores.push("No se pudieron extraer métodos o eventos IPC desde Rust.");
  }
  if (rustAudioHealthCodes.length === 0) {
    errores.push("No se pudieron extraer los códigos de AudioHealthWarningCode desde Rust.");
  }

  compararConjuntos("Métodos IPC", "Rust (mamba-common)", rustMethods, "TypeScript (mamba-ui)", tsMethods, errores);
  compararConjuntos("Métodos IPC", "Rust (mamba-common)", rustMethods, "fixtures/vectores_paridad.json", fixtureMethods, errores);
  compararConjuntos("Eventos IPC", "Rust (mamba-common)", rustEvents, "TypeScript (mamba-ui)", tsEvents, errores);
  compararConjuntos("Eventos IPC", "Rust (mamba-common)", rustEvents, "fixtures/vectores_paridad.json", fixtureEvents, errores);
  compararConjuntos(
    "Códigos de salud de audio",
    "Rust (AudioHealthWarningCode)",
    rustAudioHealthCodes,
    "TypeScript (AUDIO_HEALTH_WARNING_CODES)",
    tsAudioHealthCodes,
    errores,
  );
  compararConjuntos(
    "Códigos de salud de audio",
    "Rust (AudioHealthWarningCode)",
    rustAudioHealthCodes,
    "fixtures/vectores_paridad.json (audio_health.warning_codes)",
    fixtureAudioHealthCodes,
    errores,
  );

  if (!rustSource.includes("pub enum AudioHealthWarningCode")) {
    errores.push("[IPC Tipado] Falta 'pub enum AudioHealthWarningCode' en crates/mamba-common/src/ipc.rs");
  }
  if (!tsSource.includes("export type AudioHealthWarningCode")) {
    errores.push("[IPC Tipado] Falta 'export type AudioHealthWarningCode' en apps/mamba-ui/src/lib/ipc.ts");
  }

  const presupuestosAudio = fixture?.audio_health?.presupuestos;
  if (
    typeof presupuestosAudio?.list_sessions_ms !== "number" ||
    presupuestosAudio.list_sessions_ms <= 0 ||
    presupuestosAudio.list_sessions_ms !== 50
  ) {
    errores.push(
      "fixtures/vectores_paridad.json debe declarar audio_health.presupuestos.list_sessions_ms = 50.",
    );
  }
  if (
    typeof presupuestosAudio?.sesiones_simultaneas !== "number" ||
    presupuestosAudio.sesiones_simultaneas <= 0 ||
    presupuestosAudio.sesiones_simultaneas !== 10
  ) {
    errores.push(
      "fixtures/vectores_paridad.json debe declarar audio_health.presupuestos.sesiones_simultaneas = 10.",
    );
  }

  if (!Array.isArray(fixture?.costos?.gb_por_hora) || fixture.costos.gb_por_hora.length === 0) {
    errores.push("fixtures/vectores_paridad.json no contiene vectores de 'costos.gb_por_hora'.");
  }
  if (!Array.isArray(fixture?.costos?.ram_buffer_mb) || fixture.costos.ram_buffer_mb.length === 0) {
    errores.push("fixtures/vectores_paridad.json no contiene vectores de 'costos.ram_buffer_mb'.");
  }
  if (!Array.isArray(fixture?.costos?.bitrate_discord) || fixture.costos.bitrate_discord.length === 0) {
    errores.push("fixtures/vectores_paridad.json no contiene vectores de 'costos.bitrate_discord'.");
  }

  // Verificar presencia de contratos tipados de audio (M2), replay/watcher (M3) y Studio (M4)
  const tiposRequeridos = [
    "ListAudioSessionsResult",
    "AudioCaptureWarning",
    "AudioCaptureHealth",
    "SetAudioChannelParams",
    "SetAudioChannelResult",
    "SetFivemModeParams",
    "SetFivemModeResult",
    "VuMeterSample",
    "VuSnapshotResult",
    "TestMonitorParams",
    "TestMonitorResult",
    "GameProfileItem",
    "StorageUsageSummary",
    "GetConfigResult",
    "SaveProfileParams",
    "SaveProfileResult",
    "SaveReplayParams",
    "SaveReplayResult",
    "AddBookmarkParams",
    "AddBookmarkResult",
    "ScreenshotParams",
    "ScreenshotResult",
    "GameDetectedEvent",
    "ClipSavedEvent",
    "StateChangedEvent",
    "WarningEvent",
    "ListClipsParams",
    "BookmarkItem",
    "ClipAudioTrackInfo",
    "TrackWaveform",
    "GetClipDetailParams",
    "GetClipDetailResult",
    "UpdateClipParams",
    "UpdateClipResult",
    "RunPruneParams",
    "RunPruneResult",
    "TrackRemixGain",
    "ExportClipParams",
    "ExportClipResult",
    "ExportProgressEvent",
    "StitchClipsParams",
    "StitchClipsResult",
    "CopyClipboardParams",
    "CopyClipboardResult",
    "ChangelogItem",
    "ChangelogSection",
    "PlatformArtifact",
    "ReleaseManifest",
    "UpdaterStatusResult",
    "UpdaterCheckParams",
    "UpdaterCheckResult",
    "UpdaterDownloadParams",
    "UpdaterDownloadResult",
    "UpdaterInstallParams",
    "UpdaterInstallResult",
    "DismissWhatsNewParams",
    "DismissWhatsNewResult",
    "ExportDiagnosticsParams",
    "ExportDiagnosticsResult",
  ];
  for (const tipo of tiposRequeridos) {
    if (!rustCombinedSource.includes(`pub struct ${tipo}`)) {
      errores.push(`[IPC Tipado] Falta 'pub struct ${tipo}' en Rust (crates/mamba-common/src/{ipc,studio_ipc}.rs)`);
    }
    if (!tsSource.includes(`export interface ${tipo}`)) {
      errores.push(`[IPC Tipado] Falta 'export interface ${tipo}' en TypeScript (apps/mamba-ui/src/lib/ipc.ts)`);
    }
  }

  if (errores.length > 0) {
    console.error("FALLO en auditoría SSOT de IPC (scripts/verificar-ipc.mjs):");
    for (const err of errores) {
      console.error(`  - ${err}`);
    }
    process.exit(1);
  }

  console.log(
    `OK scripts/verificar-ipc.mjs — ${rustMethods.length} métodos IPC, ${rustEvents.length} eventos push y vectores de paridad sincronizados al 100 %.`,
  );
}

main();
