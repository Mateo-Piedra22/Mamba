import { useEffect, useRef, type MutableRefObject } from "react";
import type { VuMeterSample } from "../lib/ipc";

interface VuMeterCanvasProps {
  channelId: string;
  vuFramesRef: MutableRefObject<Map<string, VuMeterSample>>;
  muted?: boolean;
  height?: number;
  label: string;
}

interface VuPalette {
  track: string;
  nominal: string;
  hot: string;
  clip: string;
  mutedText: string;
}

function leerPaletaVuDesdeTokens(): VuPalette {
  const styles = getComputedStyle(document.documentElement);
  return {
    track: styles.getPropertyValue("--mamba-vu-track").trim() || "Canvas",
    nominal: styles.getPropertyValue("--mamba-vu-nominal").trim() || "Highlight",
    hot: styles.getPropertyValue("--mamba-vu-hot").trim() || "Mark",
    clip: styles.getPropertyValue("--mamba-vu-clip").trim() || "LinkText",
    mutedText: styles.getPropertyValue("--mamba-text-muted").trim() || "GrayText",
  };
}

/**
 * Medidor VU estéreo (L/R) de 60 FPS dibujado en `<canvas>` 2D con indicador *peak-hold*.
 *
 * Garantía de rendimiento:
 * - **Cero `React.useState`** en el loop de 60 Hz; lee directamente de `vuFramesRef`.
 * - Cero colores literales: resuelve `--mamba-vu-*` desde `styles/tokens.css`.
 * - Respeta `prefers-reduced-motion` reduciendo el refresco cuando está activado.
 */
export function VuMeterCanvas({
  channelId,
  vuFramesRef,
  muted = false,
  height = 18,
  label,
}: VuMeterCanvasProps) {
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const mutedRef = useRef<boolean>(muted);
  mutedRef.current = muted;

  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) {
      return undefined;
    }
    const ctx = canvas.getContext("2d");
    if (!ctx) {
      return undefined;
    }

    const paleta = leerPaletaVuDesdeTokens();
    const reduceMotion =
      typeof window !== "undefined" &&
      typeof window.matchMedia === "function" &&
      window.matchMedia("(prefers-reduced-motion: reduce)").matches;

    let smoothL = 0;
    let smoothR = 0;
    let holdL = 0;
    let holdR = 0;
    let holdTimerL = 0;
    let holdTimerR = 0;
    let rafId = 0;
    let lastDraw = 0;

    const dibujarBarra = (
      y: number,
      barH: number,
      width: number,
      nivel: number,
      peak: number,
      clipped: boolean,
    ) => {
      ctx.fillStyle = paleta.track;
      ctx.fillRect(0, y, width, barH);

      const clamped = Math.max(0, Math.min(1, nivel));
      const fillW = Math.round(clamped * width);
      if (fillW > 0) {
        const nominalEnd = Math.round(width * 0.72);
        const hotEnd = Math.round(width * 0.9);

        const seg1 = Math.min(fillW, nominalEnd);
        if (seg1 > 0) {
          ctx.fillStyle = mutedRef.current ? paleta.mutedText : paleta.nominal;
          ctx.fillRect(0, y, seg1, barH);
        }
        if (fillW > nominalEnd) {
          const seg2 = Math.min(fillW, hotEnd) - nominalEnd;
          if (seg2 > 0) {
            ctx.fillStyle = mutedRef.current ? paleta.mutedText : paleta.hot;
            ctx.fillRect(nominalEnd, y, seg2, barH);
          }
        }
        if (fillW > hotEnd) {
          const seg3 = fillW - hotEnd;
          if (seg3 > 0) {
            ctx.fillStyle = mutedRef.current ? paleta.mutedText : paleta.clip;
            ctx.fillRect(hotEnd, y, seg3, barH);
          }
        }
      }

      // Indicador Peak-Hold (2 px)
      const peakX = Math.round(Math.max(0, Math.min(1, peak)) * (width - 2));
      if (peak > 0.02) {
        ctx.fillStyle = clipped ? paleta.clip : peak > 0.88 ? paleta.hot : paleta.nominal;
        ctx.fillRect(peakX, y, 2, barH);
      }
    };

    const tick = (now: number) => {
      const minDelta = reduceMotion ? 120 : 16;
      if (now - lastDraw >= minDelta) {
        lastDraw = now;
        const w = canvas.width;
        const h = canvas.height;
        const sample = vuFramesRef.current.get(channelId);

        const targetL = mutedRef.current ? 0 : (sample?.rms_left ?? 0);
        const targetR = mutedRef.current ? 0 : (sample?.rms_right ?? 0);
        const peakL = mutedRef.current ? 0 : (sample?.peak_left ?? targetL);
        const peakR = mutedRef.current ? 0 : (sample?.peak_right ?? targetR);

        // Balística VU suave: ataque rápido (0.55), caída natural (0.14)
        smoothL = targetL > smoothL ? smoothL + (targetL - smoothL) * 0.55 : smoothL * 0.86;
        smoothR = targetR > smoothR ? smoothR + (targetR - smoothR) * 0.55 : smoothR * 0.86;

        if (peakL >= holdL) {
          holdL = peakL;
          holdTimerL = 30;
        } else if (holdTimerL > 0) {
          holdTimerL -= 1;
        } else {
          holdL *= 0.94;
        }

        if (peakR >= holdR) {
          holdR = peakR;
          holdTimerR = 30;
        } else if (holdTimerR > 0) {
          holdTimerR -= 1;
        } else {
          holdR *= 0.94;
        }

        ctx.clearRect(0, 0, w, h);
        const gap = 2;
        const barH = Math.max(4, Math.floor((h - gap) / 2));
        dibujarBarra(0, barH, w, smoothL, holdL, Boolean(sample?.clipped));
        dibujarBarra(barH + gap, barH, w, smoothR, holdR, Boolean(sample?.clipped));
      }

      rafId = window.requestAnimationFrame(tick);
    };

    rafId = window.requestAnimationFrame(tick);
    return () => {
      window.cancelAnimationFrame(rafId);
    };
  }, [channelId, vuFramesRef]);

  return (
    <canvas
      ref={canvasRef}
      width={240}
      height={height}
      role="img"
      aria-label={`Medidor de volumen estéreo ${label}`}
      className="block w-full rounded-sm"
      style={{ height: `${height}px` }}
    />
  );
}
