#!/usr/bin/env node
/**
 * Auditoría automática de seguridad y sistema visual de la UI (`apps/mamba-ui/src`).
 *
 * Verifica:
 * - Cero colores literales (`#hex`, `rgb(`, `rgba(`, `hsl(`, `hsla(`) fuera de `styles/tokens.css`.
 * - Cero `dangerouslySetInnerHTML`.
 * - Cero popups nativos (`alert(`, `confirm(`, `prompt(`).
 * - Cero `console.log(`, `console.debug(`, `console.info(`.
 * - Cero `target="_blank"` sin `rel="noopener noreferrer"`.
 * - Cero `as any` ni anotaciones explícitas `: any`.
 */

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "..");
const uiSrcDir = path.join(repoRoot, "apps", "mamba-ui", "src");

const EXTENSIONES_VALIDAS = new Set([".ts", ".tsx", ".css"]);

const REGLAS = [
  {
    nombre: "Color hexadecimal literal fuera de styles/tokens.css",
    regex: /#[0-9a-fA-F]{3,8}\b/g,
  },
  {
    nombre: "Función de color literal rgb()/rgba()/hsl()/hsla() fuera de styles/tokens.css",
    regex: /\b(?:rgb|rgba|hsl|hsla)\s*\(/gi,
  },
  {
    nombre: "Uso prohibido de dangerouslySetInnerHTML",
    regex: /\bdangerouslySetInnerHTML\b/g,
  },
  {
    nombre: "Uso prohibido de popup nativo (alert/confirm/prompt)",
    regex: /\b(?:window\.)?(?:alert|confirm|prompt)\s*\(/g,
  },
  {
    nombre: "Uso prohibido de console.log / debug / info",
    regex: /\bconsole\.(?:log|debug|info)\s*\(/g,
  },
  {
    nombre: "Uso prohibido de 'as any'",
    regex: /\bas\s+any\b/g,
  },
  {
    nombre: "Uso prohibido de anotación explícita ': any'",
    regex: /:\s*any\b/g,
  },
];

function listarArchivos(dir) {
  const resultado = [];
  if (!fs.existsSync(dir)) {
    return resultado;
  }
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      resultado.push(...listarArchivos(full));
    } else if (EXTENSIONES_VALIDAS.has(path.extname(entry.name))) {
      resultado.push(full);
    }
  }
  return resultado;
}

function verificarTargetBlank(contenido, relPath, hallazgos) {
  const lineas = contenido.split(/\r?\n/);
  for (let i = 0; i < lineas.length; i += 1) {
    const linea = lineas[i] ?? "";
    if (linea.includes('target="_blank"') || linea.includes("target='_blank'")) {
      const contexto = lineas.slice(Math.max(0, i - 1), Math.min(lineas.length, i + 3)).join(" ");
      if (!/rel\s*=\s*["'][^"']*noopener[^"']*noreferrer[^"']*["']/.test(contexto)) {
        hallazgos.push(
          `${relPath}:${i + 1} — target="_blank" sin rel="noopener noreferrer"`,
        );
      }
    }
  }
}

function main() {
  if (!fs.existsSync(uiSrcDir)) {
    console.error(`Error: no se encontró el directorio ${uiSrcDir}`);
    process.exit(1);
  }

  const archivos = listarArchivos(uiSrcDir);
  if (archivos.length === 0) {
    console.error("Error: no se encontraron archivos fuente en apps/mamba-ui/src");
    process.exit(1);
  }

  const hallazgos = [];

  for (const archivo of archivos) {
    const relPath = path.relative(repoRoot, archivo).replaceAll("\\", "/");
    const contenido = fs.readFileSync(archivo, "utf8");
    const lineas = contenido.split(/\r?\n/);

    for (let i = 0; i < lineas.length; i += 1) {
      const linea = lineas[i] ?? "";
      for (const regla of REGLAS) {
        regla.regex.lastIndex = 0;
        if (regla.regex.test(linea)) {
          hallazgos.push(`${relPath}:${i + 1} — ${regla.nombre}: ${linea.trim()}`);
        }
      }
    }

    verificarTargetBlank(contenido, relPath, hallazgos);
  }

  if (hallazgos.length > 0) {
    console.error("FALLO en auditoría UI (scripts/verificar-ui.mjs):");
    for (const h of hallazgos) {
      console.error(`  - ${h}`);
    }
    process.exit(1);
  }

  console.log(
    `OK scripts/verificar-ui.mjs — ${archivos.length} archivos auditados sin violaciones de tokens ni seguridad UI.`,
  );
}

main();
