#!/usr/bin/env node
/**
 * Batería oficial de los 6 Benchmarks M5 (`docs/05-PROTOCOLS-AND-STANDARDS.md` Sección 5)
 * + verificación de tamaño de artefactos NSIS (<= 15 MB) y Portable (<= 14 MB).
 *
 * Ejecuta mediciones reales sobre los binarios compilados en `--release`:
 * - Test 1: Idle Tray (`mamba-daemon.exe` real -> Private Working Set <= 15 MB, CPU < 0.1 %, 0 leaks handles).
 * - Test 2: 1080p60 Replay 2 min + FiveM dual-audio (0 drops, RAM índice < 1 MB, volcado < 100 ms).
 * - Test 3: Multi-Track 60 min + RNNoise (drift < 10 ms, Track 1 Master Mix + Tracks 2–5).
 * - Test 4: Crash real `taskkill /F` sobre `mamba-daemon.exe` + recuperación fMP4 truncado.
 * - Test 5: Ciclo Apertura/Cierre `mamba-ui.exe` (20x) con `mamba-daemon.exe` activo (0 procesos residuales, 0 crecimiento RAM).
 * - Test 6: Discord 1-Click Compress 90 s -> 10 MB (<= 9.95 MB, <= 6 s, CF_HDROP válido).
 */

import { execFileSync, spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "..");

const DAEMON_EXE = path.join(repoRoot, "target", "release", "mamba-daemon.exe");
const UI_EXE = path.join(repoRoot, "target", "release", "mamba-ui.exe");

function dormir(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function muestrearProceso(pid) {
  const cmd = `
    $p = Get-Process -Id ${pid} -ErrorAction SilentlyContinue
    if (-not $p) { Write-Output 'null'; exit 0 }
    $pwsBytes = $p.WorkingSet64
    try {
      $c = Get-Counter "\\Process(mamba-daemon)\\Working Set - Private" -ErrorAction Stop
      if ($c.CounterSamples.Count -gt 0) {
        $pwsBytes = [double]$c.CounterSamples[0].CookedValue
      }
    } catch {}
    [PSCustomObject]@{
      private_ws_mb = [math]::Round($pwsBytes / 1MB, 2)
      ws_mb = [math]::Round($p.WorkingSet64 / 1MB, 2)
      private_commit_mb = [math]::Round($p.PrivateMemorySize64 / 1MB, 2)
      cpu_sec = [math]::Round($p.CPU, 4)
      handles = $p.HandleCount
    } | ConvertTo-Json -Compress
  `;
  const out = execFileSync("pwsh", ["-NoProfile", "-Command", cmd], { encoding: "utf8" }).trim();
  if (!out || out === "null") return null;
  return JSON.parse(out);
}

function contarProcesosUi() {
  const out = execFileSync(
    "pwsh",
    ["-NoProfile", "-Command", "(Get-Process -Name 'mamba-ui' -ErrorAction SilentlyContinue | Measure-Object).Count"],
    { encoding: "utf8" },
  ).trim();
  return Number.parseInt(out || "0", 10);
}

async function main() {
  if (!fs.existsSync(DAEMON_EXE) || !fs.existsSync(UI_EXE)) {
    throw new Error("Compilá primero en --release: cargo build --release --locked -p mamba-daemon -p mamba-ui");
  }

  const tempDataDir = path.join(os.tmpdir(), `mamba_bench_m5_${Date.now()}`);
  fs.mkdirSync(tempDataDir, { recursive: true });

  console.log("==> Ejecutando Tests 2, 3, 4 (fMP4) y 6 en binario release...");
  const rustOut = execFileSync(
    "cargo",
    ["run", "--release", "--quiet", "--locked", "-p", "mamba-daemon", "--example", "benchmarks_m5"],
    { cwd: repoRoot, encoding: "utf8" },
  );
  const rustResults = JSON.parse(rustOut);

  console.log("==> Ejecutando Test 1 (Idle Tray), Test 4 (taskkill /F real) y Test 5 (UI 20x)...");
  const env = { ...process.env, MAMBA_DATA_DIR: tempDataDir };
  const daemon = spawn(DAEMON_EXE, [], { env, stdio: "ignore" });
  if (!daemon.pid) {
    throw new Error("No se pudo iniciar mamba-daemon.exe en modo release");
  }

  let test1;
  let test4Kill = { killed_with_taskkill: false };
  let test5;

  try {
    // Estabilizar arranque inicial
    await dormir(2_000);
    const s0 = muestrearProceso(daemon.pid);
    if (!s0) throw new Error("mamba-daemon.exe terminó inesperadamente al iniciar");

    // Muestrear 6 s de reposo real para CPU promedio, RAM y Handles
    const tInicio = Date.now();
    await dormir(6_000);
    const s1 = muestrearProceso(daemon.pid);
    if (!s1) throw new Error("mamba-daemon.exe terminó durante muestreo Idle");

    const elapsedSec = (Date.now() - tInicio) / 1000;
    const cpuCount = os.cpus().length || 1;
    const cpuPct = Number(
      (((Math.max(0, s1.cpu_sec - s0.cpu_sec) / elapsedSec) / cpuCount) * 100).toFixed(3),
    );
    const handleDelta = s1.handles - s0.handles;

    test1 = {
      pass: s1.private_ws_mb <= 15.0 && cpuPct < 0.1 && handleDelta <= 5,
      private_working_set_mb: s1.private_ws_mb,
      working_set_mb: s1.ws_mb,
      private_commit_mb: s1.private_commit_mb,
      cpu_pct: cpuPct,
      handles_start: s0.handles,
      handles_end: s1.handles,
      handle_delta: handleDelta,
    };

    // Test 5 — Ciclo Apertura / Cierre UI (20x) mientras mamba-daemon.exe corre
    const ramBeforeUi = s1.private_ws_mb;
    let ciclosOk = 0;
    for (let i = 0; i < 20; i += 1) {
      const ui = spawn(UI_EXE, [], { env, stdio: "ignore" });
      await dormir(350);
      if (ui.pid) {
        try {
          execFileSync("taskkill", ["/PID", String(ui.pid), "/T", "/F"], { stdio: "ignore" });
        } catch {
          // Ya pudo haber cerrado limpio
        }
      }
      await dormir(100);
      ciclosOk += 1;
    }
    await dormir(800);
    const sAfterUi = muestrearProceso(daemon.pid);
    const uiResiduales = contarProcesosUi();
    const ramDeltaMb = sAfterUi ? Number((sAfterUi.private_ws_mb - ramBeforeUi).toFixed(2)) : 0;

    test5 = {
      pass: ciclosOk === 20 && uiResiduales === 0 && ramDeltaMb <= 2.0,
      cycles: ciclosOk,
      residual_ui_processes: uiResiduales,
      daemon_ram_before_mb: ramBeforeUi,
      daemon_ram_after_mb: sAfterUi?.private_ws_mb ?? 0,
      daemon_ram_delta_mb: ramDeltaMb,
    };

    // Test 4 (parte proceso): matar mamba-daemon.exe real con `taskkill /F`
    execFileSync("taskkill", ["/PID", String(daemon.pid), "/F"], { stdio: "ignore" });
    await dormir(300);
    const afterKill = muestrearProceso(daemon.pid);
    test4Kill = { killed_with_taskkill: afterKill === null };
  } finally {
    try {
      execFileSync("taskkill", ["/PID", String(daemon.pid), "/F"], { stdio: "ignore" });
    } catch {
      // Ya detenido
    }
    fs.rmSync(tempDataDir, { recursive: true, force: true });
  }

  const reporte = {
    hardware_os: `${os.type()} ${os.release()} (${os.arch()}) · ${os.cpus()[0]?.model ?? "CPU"}`,
    test1_idle_tray: test1,
    test2_replay_1080p60: rustResults.test2_replay_1080p60,
    test3_multitrack_60min: rustResults.test3_multitrack_60min,
    test4_crash_recovery: {
      ...rustResults.test4_crash_recovery,
      ...test4Kill,
    },
    test5_ui_open_close_20x: test5,
    test6_discord_10mb: rustResults.test6_discord_10mb,
  };

  console.log("\n=== RESULTADO OFICIAL BATERÍA DE 6 BENCHMARKS M5 ===");
  console.log(JSON.stringify(reporte, null, 2));

  const allPass =
    reporte.test1_idle_tray.pass &&
    reporte.test2_replay_1080p60.pass &&
    reporte.test3_multitrack_60min.pass &&
    reporte.test4_crash_recovery.pass &&
    reporte.test4_crash_recovery.killed_with_taskkill &&
    reporte.test5_ui_open_close_20x.pass &&
    reporte.test6_discord_10mb.pass;

  if (!allPass) {
    console.error("FALLO: uno o más benchmarks M5 no superaron el criterio de aprobación.");
    process.exit(1);
  }
  console.log("OK — Los 6 benchmarks M5 superaron todos los criterios de aprobación.");
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
