/**
 * Espejo TypeScript de la calculadora SSOT `crates/mamba-common/src/costos.rs`.
 *
 * Validado contra `fixtures/vectores_paridad.json` en Vitest para garantizar
 * paridad exacta entre el daemon Rust y la interfaz Studio.
 */

/** Margen de overhead de contenedor reservado al comprimir para Discord (2 %). */
export const DISCORD_CONTAINER_OVERHEAD_RATIO = 0.02;

/** Bitrate mínimo de video permitido al comprimir para Discord (kbps). */
export const DISCORD_MIN_VIDEO_BITRATE_KBPS = 150;

/** Resumen consolidado de impacto de almacenamiento y RAM de buffer. */
export interface EstimacionImpacto {
  gbPorHora: number;
  ramBufferMb: number;
  horasEnCuota: number;
}

/** Resultado tipado para el cálculo de bitrate objetivo para Discord. */
export type ResultadoBitrateDiscord =
  | { ok: true; videoKbps: number }
  | { ok: false; mensaje: string };

function redondear2Decimales(valor: number): number {
  return Math.round(valor * 100) / 100;
}

/**
 * Calcula el consumo estimado en disco en **GB/hora** (`1 GB = 10^9 bytes`).
 */
export function calcularGbPorHora(videoKbps: number, audioTotalKbps: number): number {
  const totalKbps = videoKbps + audioTotalKbps;
  const gbHora = (totalKbps * 3_600) / 8_000_000;
  return redondear2Decimales(gbHora);
}

/**
 * Calcula el tamaño estimado en **MB** (`1 MB = 10^6 bytes`) del GOP Replay Ring Buffer en RAM.
 */
export function calcularRamBufferMb(
  videoKbps: number,
  audioTotalKbps: number,
  duracionSeg: number,
): number {
  const totalKbps = videoKbps + audioTotalKbps;
  const mb = (totalKbps * duracionSeg) / 8_000;
  return redondear2Decimales(mb);
}

/**
 * Calcula el bitrate de video máximo en `kbps` para que un clip entre dentro del límite
 * de Discord (`objetivoMb`) respetando el overhead del contenedor MP4.
 */
export function calcularBitrateDiscord(
  objetivoMb: number,
  duracionSeg: number,
  audioKbps: number,
): ResultadoBitrateDiscord {
  if (!Number.isFinite(objetivoMb) || objetivoMb <= 0) {
    return {
      ok: false,
      mensaje: "El tamaño objetivo en MB debe ser mayor a 0.",
    };
  }
  if (!Number.isInteger(duracionSeg) || duracionSeg <= 0) {
    return {
      ok: false,
      mensaje: "La duración del clip debe ser mayor a 0 segundos.",
    };
  }

  const mbUtiles = objetivoMb * (1 - DISCORD_CONTAINER_OVERHEAD_RATIO);
  const totalKbps = (mbUtiles * 8_000) / duracionSeg;
  const videoKbps = Math.floor(totalKbps - audioKbps);

  if (!Number.isFinite(videoKbps) || videoKbps < DISCORD_MIN_VIDEO_BITRATE_KBPS) {
    return {
      ok: false,
      mensaje: `El clip de ${duracionSeg} s es demasiado largo para comprimirse a ${objetivoMb.toFixed(1)} MB manteniendo calidad mínima (${DISCORD_MIN_VIDEO_BITRATE_KBPS} kbps).`,
    };
  }

  return { ok: true, videoKbps };
}

/**
 * Calcula el resumen completo de impacto para el panel "Impacto Estimado".
 */
export function estimarImpacto(
  videoKbps: number,
  audioTotalKbps: number,
  duracionReplaySeg: number,
  cuotaGb: number,
): EstimacionImpacto {
  const gbPorHora = calcularGbPorHora(videoKbps, audioTotalKbps);
  const ramBufferMb = calcularRamBufferMb(videoKbps, audioTotalKbps, duracionReplaySeg);
  const horasEnCuota = gbPorHora > 0 ? redondear2Decimales(cuotaGb / gbPorHora) : 0;

  return {
    gbPorHora,
    ramBufferMb,
    horasEnCuota,
  };
}
