#!/usr/bin/env node
/**
 * Verificador post-empaquetado de Mamba:
 * comprueba que los artefactos publicados (`Mamba-Setup-<ver>-x64.exe` y
 * `Mamba-Portable-<ver>-x64.zip`) contengan un `mamba-ui.exe` con el frontend
 * embebido (marcadores del bundle de `apps/mamba-ui/dist`).
 *
 * Uso:
 *   node scripts/verificar-release.mjs [--version <ver>] [--dir dist-release]
 */

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "..");

function parseArgs(argv) {
  const opts = { version: null, dir: path.join(repoRoot, "dist-release") };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--version" && argv[i + 1]) {
      opts.version = argv[++i].replace(/^v/, "");
    } else if (arg === "--dir" && argv[i + 1]) {
      opts.dir = path.resolve(argv[++i]);
    }
  }
  return opts;
}

function leerVersionCargo() {
  const raw = fs.readFileSync(path.join(repoRoot, "Cargo.toml"), "utf8");
  const m = raw.match(/\[workspace\.package\][\s\S]*?version\s*=\s*"([^"]+)"/);
  if (!m?.[1]) {
    throw new Error("No se pudo leer version desde Cargo.toml");
  }
  return m[1];
}

function buscarSieteZip() {
  const candidatos = [
    process.env.SEVENZIP_EXE,
    "7z",
    "7za",
    "C:\\Program Files\\7-Zip\\7z.exe",
    "C:\\Program Files (x86)\\7-Zip\\7z.exe",
    "C:\\ProgramData\\chocolatey\\bin\\7z.exe",
  ].filter(Boolean);
  for (const c of candidatos) {
    try {
      execFileSync(c, ["i"], { stdio: "ignore" });
      return c;
    } catch {
      // Intentar siguiente candidato
    }
  }
  throw new Error("No se encontró 7z/7za. Instalá 7-Zip o definí SEVENZIP_EXE.");
}

/** Extrae los marcadores esperados desde el bundle Vite compilado. */
function marcadoresDelBundle() {
  const assetsDir = path.join(repoRoot, "apps", "mamba-ui", "dist", "assets");
  if (!fs.existsSync(assetsDir)) {
    throw new Error(
      "No existe apps/mamba-ui/dist/assets. Ejecutá 'pnpm --dir apps/mamba-ui build' antes de verificar.",
    );
  }
  const archivos = fs.readdirSync(assetsDir);
  const indexJs = archivos.find((f) => /^index-.*\.js$/.test(f));
  if (!indexJs) {
    throw new Error("No se encontró el chunk index-*.js en apps/mamba-ui/dist/assets.");
  }
  const marcadores = [indexJs];
  const vendorReact = archivos.find((f) => /^vendor-react-.*\.js$/.test(f));
  if (vendorReact) {
    marcadores.push(vendorReact);
  }
  return marcadores;
}

function contarMarcadoresEnExe(exePath, marcadores) {
  const bytes = fs.readFileSync(exePath);
  const resultados = {};
  for (const marcador of marcadores) {
    resultados[marcador] = bytes.includes(Buffer.from(marcador, "utf8"));
  }
  return resultados;
}

function extraerYVerificar(sevenZip, archivo, workDir, marcadores) {
  const destino = fs.mkdtempSync(path.join(workDir, "extraido-"));
  // Extrae sólo los binarios relevantes del instalador NSIS o del ZIP portable.
  execFileSync(sevenZip, ["x", "-y", `-o${destino}`, archivo, "mamba-ui.exe"], {
    stdio: "pipe",
  });
  const posibles = [
    path.join(destino, "mamba-ui.exe"),
    path.join(destino, "$PLUGINSDIR", "mamba-ui.exe"),
    path.join(destino, "$INSTDIR", "mamba-ui.exe"),
  ];
  let exePath = posibles.find((p) => fs.existsSync(p));
  if (!exePath) {
    // Búsqueda recursiva acotada por si 7z cambia la disposición interna del NSIS.
    const pila = [destino];
    while (pila.length > 0 && !exePath) {
      const actual = pila.pop();
      for (const entry of fs.readdirSync(actual, { withFileTypes: true })) {
        const full = path.join(actual, entry.name);
        if (entry.isDirectory()) {
          pila.push(full);
        } else if (entry.name.toLowerCase() === "mamba-ui.exe") {
          exePath = full;
        }
      }
    }
  }
  if (!exePath) {
    throw new Error(`El artefacto ${path.basename(archivo)} no contiene mamba-ui.exe.`);
  }
  const resultados = contarMarcadoresEnExe(exePath, marcadores);
  const faltantes = Object.entries(resultados)
    .filter(([, ok]) => !ok)
    .map(([m]) => m);
  if (faltantes.length > 0) {
    throw new Error(
      `El mamba-ui.exe de ${path.basename(archivo)} no embebe el frontend (faltan: ${faltantes.join(", ")}). Compilá con --features mamba-ui/custom-protocol.`,
    );
  }
  return { exePath, resultados };
}

function main() {
  const opts = parseArgs(process.argv.slice(2));
  const version = opts.version ?? leerVersionCargo();
  const setup = path.join(opts.dir, `Mamba-Setup-${version}-x64.exe`);
  const portable = path.join(opts.dir, `Mamba-Portable-${version}-x64.zip`);

  for (const artefacto of [setup, portable]) {
    if (!fs.existsSync(artefacto)) {
      throw new Error(`Falta artefacto de release: ${artefacto}`);
    }
  }

  const sevenZip = buscarSieteZip();
  const marcadores = marcadoresDelBundle();
  const workDir = fs.mkdtempSync(path.join(os.tmpdir(), "mamba-verif-release-"));

  try {
    let total = 0;
    for (const artefacto of [setup, portable]) {
      const { resultados } = extraerYVerificar(sevenZip, artefacto, workDir, marcadores);
      const encontrados = Object.values(resultados).filter(Boolean).length;
      total += encontrados;
      console.log(
        `  ${path.basename(artefacto)} → mamba-ui.exe contiene ${encontrados}/${marcadores.length} marcadores (${Object.keys(resultados).join(", ")})`,
      );
    }
    console.log(
      `OK scripts/verificar-release.mjs — v${version}: ${total} marcadores de bundle embebidos verificados en Setup y Portable.`,
    );
  } finally {
    fs.rmSync(workDir, { recursive: true, force: true });
  }
}

main();
