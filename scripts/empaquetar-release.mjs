#!/usr/bin/env node
/**
 * Empaquetador local y de CI para Mamba Windows x64:
 * 1. Genera los íconos `.ico` multi-resolución desde `assets/brand/*.svg`.
 * 2. Verifica la existencia de `target/release/mamba-daemon.exe` y `target/release/mamba-ui.exe`
 *    (o los compila si se pasa `--build`).
 * 3. Compila el instalador NSIS `dist-release/Mamba-Setup-X.Y.Z-x64.exe` y verifica <= 15 MB.
 * 4. Empaqueta `dist-release/Mamba-Portable-X.Y.Z-x64.zip` (con `mamba.portable`) y verifica <= 14 MB.
 * 5. Genera `dist-release/SHA256SUMS.txt`.
 */

import { execFileSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "..");

const MAX_SETUP_BYTES = 15 * 1024 * 1024; // 15 MiB presupuesto bloqueante
const MAX_PORTABLE_BYTES = 14 * 1024 * 1024; // 14 MiB presupuesto objetivo

function parseArgs(argv) {
  const opts = { version: null, build: false, outDir: path.join(repoRoot, "dist-release") };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--version" && argv[i + 1]) {
      opts.version = argv[++i].replace(/^v/, "");
    } else if (arg === "--build") {
      opts.build = true;
    } else if (arg === "--out-dir" && argv[i + 1]) {
      opts.outDir = path.resolve(argv[++i]);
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

function resolverMakensis() {
  const candidatos = [
    process.env.MAKENSIS_EXE,
    "C:\\Program Files (x86)\\NSIS\\makensis.exe",
    "C:\\Program Files\\NSIS\\makensis.exe",
    "C:\\ProgramData\\chocolatey\\bin\\makensis.exe",
    "makensis.exe",
  ].filter(Boolean);

  for (const c of candidatos) {
    if (c === "makensis.exe" || fs.existsSync(c)) {
      return c;
    }
  }
  throw new Error("No se encontró makensis.exe (NSIS). Instalá NSIS 3.x o definí MAKENSIS_EXE.");
}

function sha256Archivo(filePath) {
  const hash = crypto.createHash("sha256");
  hash.update(fs.readFileSync(filePath));
  return hash.digest("hex");
}

/**
 * Convierte una versión semántica (estable o prerelease) en los 4 componentes
 * numéricos que exige `VIProductVersion` de NSIS: `a.b.c.d`.
 * Para `1.0.0-rc1` se deriva `1.0.0.<número de prerelease>` (o `1` si no hay número).
 */
export function versionNumericaCuatroPartes(version) {
  const m = /^(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z.-]+))?/.exec(version);
  if (!m) {
    throw new Error(`Versión semántica inválida para VIProductVersion: '${version}'`);
  }
  const [, major, minor, patch, prerelease] = m;
  let build = 0;
  if (prerelease) {
    const num = /(\d+)/.exec(prerelease);
    build = num ? Math.min(Number(num[1]), 65535) : 1;
    // Los prerelease siempre deben ser menores que el estable para Windows.
    if (build === 0) build = 1;
  }
  const partes = [major, minor, patch, String(build)].map((n) => Math.min(Number(n), 65535));
  return partes.join(".");
}

function main() {
  const opts = parseArgs(process.argv.slice(2));
  const version = opts.version ?? leerVersionCargo();
  const outDir = opts.outDir;
  const stageDir = path.join(outDir, "stage");
  const portableDir = path.join(outDir, "portable-stage");

  console.log(`==> Empaquetando Mamba v${version} (Windows x64) en ${outDir}`);

  // 1. Generar íconos multi-resolución
  execFileSync(process.execPath, [path.join(repoRoot, "scripts", "generar-iconos.mjs")], {
    cwd: repoRoot,
    stdio: "inherit",
  });

  // 2. Compilar binarios release si se solicitó --build
  if (opts.build) {
    execFileSync("cmd.exe", ["/d", "/s", "/c", "pnpm --dir apps/mamba-ui build"], {
      cwd: repoRoot,
      stdio: "inherit",
    });
    execFileSync(
      "cargo",
      [
        "build",
        "--release",
        "--locked",
        "--features",
        "mamba-ui/custom-protocol",
        "-p",
        "mamba-daemon",
        "-p",
        "mamba-ui",
      ],
      { cwd: repoRoot, stdio: "inherit" },
    );
  }

  const daemonExe = path.join(repoRoot, "target", "release", "mamba-daemon.exe");
  const uiExe = path.join(repoRoot, "target", "release", "mamba-ui.exe");

  for (const bin of [daemonExe, uiExe]) {
    if (!fs.existsSync(bin)) {
      throw new Error(`Falta binario release: ${bin}. Ejecutá con --build o cargo build --release.`);
    }
  }

  // 3. Preparar carpeta staging común
  fs.rmSync(stageDir, { recursive: true, force: true });
  fs.mkdirSync(path.join(stageDir, "profiles"), { recursive: true });
  fs.copyFileSync(daemonExe, path.join(stageDir, "mamba-daemon.exe"));
  fs.copyFileSync(uiExe, path.join(stageDir, "mamba-ui.exe"));
  fs.copyFileSync(
    path.join(repoRoot, "profiles", "app_families.toml"),
    path.join(stageDir, "profiles", "app_families.toml"),
  );
  fs.copyFileSync(path.join(repoRoot, "LICENSE"), path.join(stageDir, "LICENSE"));
  fs.copyFileSync(path.join(repoRoot, "CHANGELOG.md"), path.join(stageDir, "CHANGELOG.md"));

  // 4. Compilar instalador NSIS
  const makensis = resolverMakensis();
  const setupName = `Mamba-Setup-${version}-x64.exe`;
  const setupPath = path.join(outDir, setupName);
  const nsiScript = path.join(repoRoot, "installer", "mamba.nsi");
  const iconPath = path.join(repoRoot, "assets", "icons", "mamba-app.ico");
  const versionNumerica = versionNumericaCuatroPartes(version);

  execFileSync(
    makensis,
    [
      "/V2",
      `/DMAMBA_VERSION=${version}`,
      `/DMAMBA_VERSION_NUMERIC=${versionNumerica}`,
      `/DMAMBA_STAGE_DIR=${stageDir}`,
      `/DMAMBA_OUT_FILE=${setupPath}`,
      `/DMAMBA_ICON=${iconPath}`,
      nsiScript,
    ],
    { cwd: repoRoot, stdio: "inherit" },
  );

  const setupSize = fs.statSync(setupPath).size;
  const setupMb = (setupSize / (1024 * 1024)).toFixed(2);
  console.log(`==> Instalador NSIS generado: ${setupName} (${setupMb} MiB / ${setupSize} bytes)`);
  if (setupSize > MAX_SETUP_BYTES) {
    throw new Error(
      `PRESUPUESTO EXCEDIDO: ${setupName} pesa ${setupMb} MiB (> 15.00 MiB permitidos)`,
    );
  }

  // 5. Empaquetar versión Portable (.zip)
  fs.rmSync(portableDir, { recursive: true, force: true });
  fs.mkdirSync(path.join(portableDir, "profiles"), { recursive: true });
  fs.mkdirSync(path.join(portableDir, "portable_data"), { recursive: true });
  fs.copyFileSync(daemonExe, path.join(portableDir, "mamba-daemon.exe"));
  fs.copyFileSync(uiExe, path.join(portableDir, "mamba-ui.exe"));
  fs.copyFileSync(
    path.join(repoRoot, "profiles", "app_families.toml"),
    path.join(portableDir, "profiles", "app_families.toml"),
  );
  fs.copyFileSync(path.join(repoRoot, "LICENSE"), path.join(portableDir, "LICENSE"));
  fs.copyFileSync(path.join(repoRoot, "CHANGELOG.md"), path.join(portableDir, "CHANGELOG.md"));
  fs.writeFileSync(
    path.join(portableDir, "mamba.portable"),
    "Este archivo activa el modo portable de Mamba (datos en ./portable_data/).\r\n",
    "utf8",
  );
  fs.writeFileSync(
    path.join(portableDir, "portable_data", "LEEME.txt"),
    "Carpeta de datos portable de Mamba (config.toml, mamba.db, logs y caché local).\r\nNo ubiques esta carpeta dentro de OneDrive.\r\n",
    "utf8",
  );

  const portableName = `Mamba-Portable-${version}-x64.zip`;
  const portablePath = path.join(outDir, portableName);
  fs.rmSync(portablePath, { force: true });

  execFileSync(
    "pwsh",
    [
      "-NoProfile",
      "-Command",
      `Compress-Archive -Path '${portableDir}\\*' -DestinationPath '${portablePath}' -CompressionLevel Optimal -Force`,
    ],
    { cwd: repoRoot, stdio: "inherit" },
  );

  const portableSize = fs.statSync(portablePath).size;
  const portableMb = (portableSize / (1024 * 1024)).toFixed(2);
  console.log(
    `==> Paquete Portable generado: ${portableName} (${portableMb} MiB / ${portableSize} bytes)`,
  );
  if (portableSize > MAX_PORTABLE_BYTES) {
    throw new Error(
      `PRESUPUESTO EXCEDIDO: ${portableName} pesa ${portableMb} MiB (> 14.00 MiB objetivo)`,
    );
  }

  // 6. Generar SHA256SUMS.txt
  const sums = [
    `${sha256Archivo(setupPath)}  ${setupName}`,
    `${sha256Archivo(portablePath)}  ${portableName}`,
  ].join("\n") + "\n";
  const sumsPath = path.join(outDir, "SHA256SUMS.txt");
  fs.writeFileSync(sumsPath, sums, "utf8");

  // 7. Verificar que ambos artefactos contengan el frontend embebido en mamba-ui.exe
  execFileSync(
    process.execPath,
    [path.join(repoRoot, "scripts", "verificar-release.mjs"), "--version", version, "--dir", outDir],
    { cwd: repoRoot, stdio: "inherit" },
  );

  // Limpiar carpetas staging temporales
  fs.rmSync(stageDir, { recursive: true, force: true });
  fs.rmSync(portableDir, { recursive: true, force: true });

  const daemonMb = (fs.statSync(daemonExe).size / (1024 * 1024)).toFixed(2);
  const uiMb = (fs.statSync(uiExe).size / (1024 * 1024)).toFixed(2);
  console.log(
    `OK empaquetado v${version}: daemon=${daemonMb} MiB, ui=${uiMb} MiB, setup=${setupMb} MiB (<=15 MiB), portable=${portableMb} MiB (<=14 MiB).`,
  );
}

main();
