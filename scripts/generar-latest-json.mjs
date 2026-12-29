#!/usr/bin/env node
/**
 * Genera el manifiesto oficial `latest.json` desde `CHANGELOG.md`, calcula el hash
 * SHA-256 del instalador NSIS y firma el mensaje canónico con Ed25519 usando
 * `process.env.MAMBA_SIGNING_PRIVATE_KEY` (GitHub Secrets).
 *
 * Modos:
 * - `--derivar-publica`: imprime en stdout la clave pública Ed25519 (32 bytes Base64)
 *   derivada de `MAMBA_SIGNING_PRIVATE_KEY` para inyectarla en compilación Rust.
 * - `--version 1.0.0 --installer <ruta.exe> --out <latest.json> [--channel stable|beta]`:
 *   construye y firma `latest.json`.
 * - `--clave-efimera-test`: genera un par de claves Ed25519 efímero en memoria solo para
 *   pruebas locales (jamás escribe claves privadas en disco ni en el repositorio).
 */

import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "..");

const REPO_SLUG = "Mateo-Piedra22/Mamba";
// Prefijo PKCS#8 DER estándar de 16 bytes para una semilla privada Ed25519 de 32 bytes
const ED25519_PKCS8_PREFIX = Buffer.from("302e020100300506032b657004220420", "hex");

function parseArgs(argv) {
  const opts = {
    version: null,
    channel: null,
    installer: null,
    portable: null,
    out: path.join(repoRoot, "dist-release", "latest.json"),
    derivarPublica: false,
    claveEfimeraTest: false,
  };
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    if (a === "--version" && argv[i + 1]) opts.version = argv[++i].replace(/^v/, "");
    else if (a === "--channel" && argv[i + 1]) opts.channel = argv[++i];
    else if (a === "--installer" && argv[i + 1]) opts.installer = path.resolve(argv[++i]);
    else if (a === "--portable" && argv[i + 1]) opts.portable = path.resolve(argv[++i]);
    else if (a === "--out" && argv[i + 1]) opts.out = path.resolve(argv[++i]);
    else if (a === "--derivar-publica") opts.derivarPublica = true;
    else if (a === "--clave-efimera-test") opts.claveEfimeraTest = true;
  }
  return opts;
}

function cargarClavePrivadaEd25519(claveEfimeraTest) {
  const raw = process.env.MAMBA_SIGNING_PRIVATE_KEY?.trim();
  if (!raw) {
    if (claveEfimeraTest) {
      return crypto.generateKeyPairSync("ed25519").privateKey;
    }
    throw new Error(
      "Falta la variable de entorno MAMBA_SIGNING_PRIVATE_KEY (secreto de GitHub Actions).",
    );
  }

  if (raw.includes("BEGIN PRIVATE KEY")) {
    return crypto.createPrivateKey(raw);
  }

  // Soporta semilla de 32 bytes codificada en Base64 o Hex (64 chars)
  const seed = /^[0-9a-fA-F]{64}$/.test(raw)
    ? Buffer.from(raw, "hex")
    : Buffer.from(raw, "base64");
  if (seed.length !== 32) {
    throw new Error(
      `MAMBA_SIGNING_PRIVATE_KEY debe ser PEM PKCS#8 o semilla Ed25519 de 32 bytes (recibidos ${seed.length} bytes).`,
    );
  }
  const der = Buffer.concat([ED25519_PKCS8_PREFIX, seed]);
  return crypto.createPrivateKey({ key: der, format: "der", type: "pkcs8" });
}

function exportarClavePublicaB64(privateKey) {
  const publicKey = crypto.createPublicKey(privateKey);
  const spkiDer = publicKey.export({ type: "spki", format: "der" });
  return spkiDer.subarray(spkiDer.length - 32).toString("base64");
}

function clasificarSubseccion(sub) {
  const lower = sub.toLowerCase();
  if (lower.includes("fivem")) return { category: "fivem", label: "FiveM" };
  if (lower.includes("rendimiento") || lower.includes("perf") || lower.includes("benchmark")) {
    return { category: "perf", label: "Rendimiento" };
  }
  if (lower.includes("correc") || lower.includes("fix") || lower.includes("seguridad")) {
    return { category: "fix", label: "Correcciones" };
  }
  return { category: "feature", label: "Nuevo" };
}

function extraerMetricBadge(texto) {
  const bracket = texto.match(/\[([^\]]*(?:MB|CPU|ms|RAM|FPS|KB)[^\]]*)\]/i);
  if (bracket?.[1]) return bracket[1].trim();
  const bold = texto.match(/\*\*([^*]{1,24}\d[^*]*(?:MB|% CPU|ms|FPS)[^*]*)\*\*/i);
  if (bold?.[1]) return bold[1].trim();
  return undefined;
}

function parsearSeccionChangelog(markdown, versionObjetivo) {
  const lineas = markdown.split(/\r?\n/);
  let capturando = false;
  let headline = `Mamba v${versionObjetivo}`;
  let pubDate = new Date().toISOString().replace(/\.\d{3}Z$/, "Z");
  const highlights = [];
  const sectionsMap = new Map();
  let subActual = { category: "feature", label: "Nuevo" };

  for (const raw of lineas) {
    const line = raw.trim();
    if (line.startsWith("## ")) {
      if (capturando) break;
      const header = line.slice(3).trim();
      const match = header.match(/^\[([^\]]+)\](.*)$/);
      const tag = match?.[1]?.trim().replace(/^v/, "") ?? "";
      if (
        tag === versionObjetivo ||
        (tag.toLowerCase() === "unreleased" && !markdown.includes(`## [${versionObjetivo}]`))
      ) {
        capturando = true;
        const resto = (match?.[2] ?? "").replace(/^[—\-\s]+/, "").trim();
        const dateMatch = resto.match(/^(\d{4}-\d{2}-\d{2})(.*)$/);
        if (dateMatch?.[1]) {
          pubDate = `${dateMatch[1]}T18:00:00Z`;
          const titulo = (dateMatch[2] ?? "").replace(/^[—\-\s]+/, "").trim();
          if (titulo) headline = titulo;
        } else if (resto) {
          headline = resto;
        }
      }
      continue;
    }

    if (!capturando) continue;

    if (line.startsWith("### ")) {
      subActual = clasificarSubseccion(line.slice(4).trim());
      continue;
    }

    if (line.startsWith("- ")) {
      const bullet = line.slice(2).trim();
      const metricBadge = extraerMetricBadge(bullet);
      const limpio = metricBadge ? bullet.replace(`[${metricBadge}]`, "").trim() : bullet;

      let title = limpio;
      let detail = "";
      const boldMatch = limpio.match(/^\*\*([^*]+)\*\*:?\s*(.*)$/);
      if (boldMatch?.[1]) {
        title = boldMatch[1].replace(/:$/, "").trim();
        detail = (boldMatch[2] ?? "").trim();
      } else if (limpio.includes(":")) {
        const idx = limpio.indexOf(":");
        title = limpio.slice(0, idx).trim();
        detail = limpio.slice(idx + 1).trim();
      }

      const combined = `${title} ${detail}`.toLowerCase();
      let sec = subActual;
      if (sec.category === "feature" && combined.includes("fivem")) {
        sec = { category: "fivem", label: "FiveM" };
      }

      if (highlights.length < 3 && title) {
        const h = (detail ? `${title}: ${detail}` : title).replaceAll("**", "").replaceAll("`", "");
        highlights.push(h.length > 150 ? `${h.slice(0, 149)}…` : h);
      }

      if (!sectionsMap.has(sec.category)) {
        sectionsMap.set(sec.category, { category: sec.category, label: sec.label, items: [] });
      }
      const item = { title, detail };
      if (metricBadge) item.metric_badge = metricBadge;
      sectionsMap.get(sec.category).items.push(item);
    }
  }

  return {
    headline,
    pub_date: pubDate,
    highlights,
    sections: Array.from(sectionsMap.values()),
  };
}

function main() {
  const opts = parseArgs(process.argv.slice(2));
  const privateKey = cargarClavePrivadaEd25519(opts.claveEfimeraTest);

  if (opts.derivarPublica) {
    process.stdout.write(exportarClavePublicaB64(privateKey));
    return;
  }

  const cargoRaw = fs.readFileSync(path.join(repoRoot, "Cargo.toml"), "utf8");
  const version =
    opts.version ??
    cargoRaw.match(/\[workspace\.package\][\s\S]*?version\s*=\s*"([^"]+)"/)?.[1] ??
    "1.0.0";
  const channel = opts.channel ?? (version.includes("-") ? "beta" : "stable");

  const installerPath =
    opts.installer ?? path.join(repoRoot, "dist-release", `Mamba-Setup-${version}-x64.exe`);
  if (!fs.existsSync(installerPath)) {
    throw new Error(`No existe el instalador para firmar: ${installerPath}`);
  }

  const installerBuf = fs.readFileSync(installerPath);
  const sha256 = crypto.createHash("sha256").update(installerBuf).digest("hex");
  const sizeBytes = installerBuf.length;

  // Mensaje canónico idéntico a crates/mamba-updater/src/crypto.rs::mensaje_canonico_manifiesto
  const canonicalMsg = `mamba-release-v1:${version}:${channel}:${sha256}:${sizeBytes}`;
  const signatureBytes = crypto.sign(null, Buffer.from(canonicalMsg, "utf8"), privateKey);
  const signatureB64 = signatureBytes.toString("base64");

  // Auto-verificación criptográfica antes de escribir latest.json
  const verified = crypto.verify(
    null,
    Buffer.from(canonicalMsg, "utf8"),
    crypto.createPublicKey(privateKey),
    signatureBytes,
  );
  if (!verified) {
    throw new Error("Fallo crítico: la firma Ed25519 recién generada no pasó verificación.");
  }

  const changelogMd = fs.readFileSync(path.join(repoRoot, "CHANGELOG.md"), "utf8");
  const parsed = parsearSeccionChangelog(changelogMd, version);

  const setupFile = path.basename(installerPath);
  const portableFile = opts.portable
    ? path.basename(opts.portable)
    : `Mamba-Portable-${version}-x64.zip`;

  const manifest = {
    version,
    channel,
    pub_date: parsed.pub_date,
    min_os_build: 19041,
    headline: parsed.headline,
    highlights: parsed.highlights,
    sections: parsed.sections,
    platforms: {
      "windows-x86_64": {
        url: `https://github.com/${REPO_SLUG}/releases/download/v${version}/${setupFile}`,
        portable_url: `https://github.com/${REPO_SLUG}/releases/download/v${version}/${portableFile}`,
        sha256,
        signature: signatureB64,
        size_bytes: sizeBytes,
      },
    },
  };

  fs.mkdirSync(path.dirname(opts.out), { recursive: true });
  fs.writeFileSync(opts.out, `${JSON.stringify(manifest, null, 2)}\n`, "utf8");

  console.log(
    `OK scripts/generar-latest-json.mjs — v${version} (${channel}), SHA-256 ${sha256.slice(0, 12)}..., firma Ed25519 verificada ✓ -> ${opts.out}`,
  );
}

main();
