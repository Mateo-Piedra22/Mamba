#!/usr/bin/env node
/**
 * Genera los íconos `.ico` multi-resolución (16, 24, 32, 48, 64, 128, 256 px)
 * desde `assets/brand/mamba-app-icon.svg` y `assets/brand/mamba-tray-*.svg`.
 *
 * Delega el rasterizado SVG vectorial exacto al ejemplo puro Rust `generar_iconos`
 * (`resvg`, `#![forbid(unsafe_code)]`, 0 dependencias externas del SO).
 */

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "..");

const ICONOS_ESPERADOS = [
  "assets/icons/mamba-app.ico",
  "assets/icons/mamba-tray-idle.ico",
  "assets/icons/mamba-tray-replay.ico",
  "assets/icons/mamba-tray-recording.ico",
  "apps/mamba-ui/src-tauri/icons/icon.ico",
];

function main() {
  execFileSync(
    "cargo",
    ["run", "--quiet", "--locked", "-p", "mamba-updater", "--example", "generar_iconos"],
    { cwd: repoRoot, stdio: "inherit" },
  );

  for (const rel of ICONOS_ESPERADOS) {
    const abs = path.join(repoRoot, rel);
    if (!fs.existsSync(abs)) {
      console.error(`Error: no se generó el ícono esperado ${rel}`);
      process.exit(1);
    }
    const buf = fs.readFileSync(abs);
    const count = buf.readUInt16LE(4);
    if (buf.readUInt16LE(0) !== 0 || buf.readUInt16LE(2) !== 1 || count !== 7) {
      console.error(`Error: cabecera ICO multi-resolución inválida en ${rel} (count=${count})`);
      process.exit(1);
    }
  }

  console.log("OK scripts/generar-iconos.mjs — 4 archivos .ico multi-resolución (7 tamaños c/u) generados.");
}

main();
