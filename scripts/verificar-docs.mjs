#!/usr/bin/env node
/**
 * Auditoría automática de documentación, enlaces internos, ADRs y coherencia
 * entre `docs/08-DEVELOPMENT-ROADMAP.md`, `README.md` y `CHANGELOG.md`.
 */

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "..");

const ARCHIVOS_OBLIGATORIOS = [
  "README.md",
  "AGENTS.md",
  "CHANGELOG.md",
  "SECURITY.md",
  "CONTRIBUTING.md",
  "styles/tokens.css",
  "profiles/app_families.toml",
  "fixtures/vectores_paridad.json",
  "docs/01-VISION-AND-PRODUCT.md",
  "docs/02-ARCHITECTURE.md",
  "docs/03-AUDIO-ENGINE-FIVEM.md",
  "docs/04-UI-UX-DESIGN-SYSTEM.md",
  "docs/05-PROTOCOLS-AND-STANDARDS.md",
  "docs/06-PACKAGING-UPDATER-CICD.md",
  "docs/07-ADDONS-AND-EXTENSIONS.md",
  "docs/08-DEVELOPMENT-ROADMAP.md",
  "docs/adr/0000-plantilla-adr.md",
  "docs/adr/0001-arquitectura-dual-process-y-zero-copy.md",
  "docs/adr/0002-audio-multiproceso-wasapi-fivem.md",
];

function listarMarkdowns() {
  const archivos = [
    path.join(repoRoot, "README.md"),
    path.join(repoRoot, "AGENTS.md"),
    path.join(repoRoot, "CHANGELOG.md"),
    path.join(repoRoot, "SECURITY.md"),
    path.join(repoRoot, "CONTRIBUTING.md"),
  ];

  function recorrer(dir) {
    if (!fs.existsSync(dir)) return;
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      const full = path.join(dir, entry.name);
      if (entry.isDirectory()) {
        recorrer(full);
      } else if (entry.name.endsWith(".md") && entry.name !== "09-PROMPTS-POR-FASE.md") {
        archivos.push(full);
      }
    }
  }

  recorrer(path.join(repoRoot, "docs"));
  return archivos.filter((f) => fs.existsSync(f));
}

function verificarEnlacesInternos(archivo, errores) {
  const contenido = fs.readFileSync(archivo, "utf8");
  const relOrigen = path.relative(repoRoot, archivo).replaceAll("\\", "/");
  const baseDir = path.dirname(archivo);

  // Elimina bloques de código cercados para no confundir ejemplos con enlaces reales
  const sinCodigo = contenido.replace(/```[\s\S]*?```/g, "");
  const linkRegex = /!?\[[^\]]*\]\(([^)]+)\)/g;

  let m;
  while ((m = linkRegex.exec(sinCodigo)) !== null) {
    const rawTarget = (m[1] ?? "").trim();
    if (
      !rawTarget ||
      rawTarget.startsWith("http://") ||
      rawTarget.startsWith("https://") ||
      rawTarget.startsWith("mailto:") ||
      rawTarget.startsWith("#")
    ) {
      continue;
    }

    const limpio = rawTarget.split("#")[0]?.split("?")[0] ?? "";
    if (!limpio) continue;

    const destino = path.resolve(baseDir, limpio);
    if (!fs.existsSync(destino)) {
      errores.push(`Enlace roto en ${relOrigen} → '${rawTarget}'`);
    }
  }
}

function verificarCoherenciaRoadmapYChangelog(errores) {
  const roadmap = fs.readFileSync(
    path.join(repoRoot, "docs", "08-DEVELOPMENT-ROADMAP.md"),
    "utf8",
  );
  const changelog = fs.readFileSync(path.join(repoRoot, "CHANGELOG.md"), "utf8");
  const readme = fs.readFileSync(path.join(repoRoot, "README.md"), "utf8");

  if (!changelog.includes("## [Unreleased]")) {
    errores.push("CHANGELOG.md debe contener la sección '## [Unreleased]' (Keep a Changelog).");
  }

  const m0EnReadmeMarcado = /- \[x\] \*\*M0\*\*/i.test(readme);
  const bloqueM0 = roadmap.split("## Fase M1")[0] ?? "";
  const pendientesM0 = (bloqueM0.match(/^- \[ \]/gm) ?? []).length;

  if (m0EnReadmeMarcado && pendientesM0 > 0) {
    errores.push(
      `Inconsistencia: README.md marca M0 como completada pero docs/08-DEVELOPMENT-ROADMAP.md aún tiene ${pendientesM0} ítems pendientes en M0.`,
    );
  }
  if (!m0EnReadmeMarcado && pendientesM0 === 0 && /- \[x\]/m.test(bloqueM0)) {
    errores.push(
      "Inconsistencia: docs/08-DEVELOPMENT-ROADMAP.md tiene M0 al 100 % pero README.md aún no marca [x] en M0.",
    );
  }
  if (m0EnReadmeMarcado && !/M0/i.test(changelog)) {
    errores.push(
      "Inconsistencia: M0 figura completada en README/Roadmap pero no está documentada en CHANGELOG.md.",
    );
  }
}

function main() {
  const errores = [];

  for (const rel of ARCHIVOS_OBLIGATORIOS) {
    const abs = path.join(repoRoot, rel);
    if (!fs.existsSync(abs)) {
      errores.push(`Archivo obligatorio ausente: ${rel}`);
    }
  }

  const markdowns = listarMarkdowns();
  for (const md of markdowns) {
    verificarEnlacesInternos(md, errores);
  }

  if (errores.length === 0) {
    verificarCoherenciaRoadmapYChangelog(errores);
  }

  if (errores.length > 0) {
    console.error("FALLO en auditoría de documentación (scripts/verificar-docs.mjs):");
    for (const err of errores) {
      console.error(`  - ${err}`);
    }
    process.exit(1);
  }

  console.log(
    `OK scripts/verificar-docs.mjs — ${markdowns.length} documentos auditados, enlaces válidos y coherencia verificada.`,
  );
}

main();
