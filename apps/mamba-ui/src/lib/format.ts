/**
 * Utilidades puras de formateo numérico y temporal en español (`es-AR`).
 *
 * Todas las métricas temporales usan enteros exactos en milisegundos.
 */

/** Formatea una duración en milisegundos como `MM:SS` o `HH:MM:SS`. */
export function formatearDuracionMs(ms: number): string {
  const safe = Math.max(0, Math.floor(ms));
  const totalSeg = Math.floor(safe / 1_000);
  const horas = Math.floor(totalSeg / 3_600);
  const minutos = Math.floor((totalSeg % 3_600) / 60);
  const segundos = totalSeg % 60;
  if (horas > 0) {
    return `${String(horas).padStart(2, "0")}:${String(minutos).padStart(2, "0")}:${String(segundos).padStart(2, "0")}`;
  }
  return `${String(minutos).padStart(2, "0")}:${String(segundos).padStart(2, "0")}`;
}

/** Formatea un instante del Trimmer con precisión de centésimas (`MM:SS.cc`). */
export function formatearTiempoPrecisoMs(ms: number): string {
  const safe = Math.max(0, Math.floor(ms));
  const minutos = Math.floor(safe / 60_000);
  const segundos = Math.floor((safe % 60_000) / 1_000);
  const centesimas = Math.floor((safe % 1_000) / 10);
  return `${String(minutos).padStart(2, "0")}:${String(segundos).padStart(2, "0")}.${String(centesimas).padStart(2, "0")}`;
}

/** Formatea uptime en `HH:MM:SS`. */
export function formatearUptime(uptimeMs: number): string {
  const totalSeg = Math.max(0, Math.floor(uptimeMs / 1_000));
  const horas = Math.floor(totalSeg / 3_600);
  const minutos = Math.floor((totalSeg % 3_600) / 60);
  const segundos = totalSeg % 60;
  return `${String(horas).padStart(2, "0")}:${String(minutos).padStart(2, "0")}:${String(segundos).padStart(2, "0")}`;
}

/** Formatea un tamaño en bytes decimales (`KB`, `MB`, `GB`). */
export function formatearBytes(bytes: number): string {
  const safe = Math.max(0, bytes);
  if (safe >= 1_000_000_000) {
    return `${(safe / 1_000_000_000).toFixed(2)} GB`;
  }
  if (safe >= 1_000_000) {
    return `${(safe / 1_000_000).toFixed(1)} MB`;
  }
  if (safe >= 1_000) {
    return `${(safe / 1_000).toFixed(0)} KB`;
  }
  return `${safe} B`;
}

/** Convierte ganancia dB a porcentaje visual (`-96 dB` = `0 %`, `0 dB` = `100 %`, `+12 dB` = `200 %`). */
export function dbAPorcentaje(db: number): number {
  if (db <= -60) {
    return 0;
  }
  if (db <= 0) {
    return Math.round(((db + 60) / 60) * 100);
  }
  return Math.round(100 + (db / 12) * 100);
}

/** Convierte porcentaje del fader (`0..=200 %`) a ganancia en dB (`-96..=+12 dB`). */
export function porcentajeADb(pct: number): number {
  if (pct <= 0) {
    return -96;
  }
  if (pct <= 100) {
    return Math.round(((pct / 100) * 60 - 60) * 10) / 10;
  }
  return Math.round((((pct - 100) / 100) * 12) * 10) / 10;
}

/** Extrae el nombre de archivo base de una ruta Windows o POSIX. */
export function nombreArchivoBase(ruta: string): string {
  const partes = ruta.split(/[\\/]/);
  return partes[partes.length - 1] ?? ruta;
}

/** Formatea una fecha ISO-8601 UTC a etiqueta corta legible (`DD/MM HH:mm`). */
export function formatearFechaCorta(iso: string): string {
  const fecha = new Date(iso);
  if (Number.isNaN(fecha.getTime())) {
    return iso;
  }
  const dia = String(fecha.getDate()).padStart(2, "0");
  const mes = String(fecha.getMonth() + 1).padStart(2, "0");
  const hora = String(fecha.getHours()).padStart(2, "0");
  const min = String(fecha.getMinutes()).padStart(2, "0");
  return `${dia}/${mes} ${hora}:${min}`;
}
