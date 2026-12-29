import fs from "node:fs";
import path from "node:path";
import { describe, expect, it } from "vitest";
import {
  calcularBitrateDiscord,
  calcularGbPorHora,
  calcularRamBufferMb,
  estimarImpacto,
} from "../costos";
import {
  IPC_EVENTS,
  IPC_METHODS,
  IPC_PIPE_PREFIX,
  IPC_PROTOCOL_VERSION,
  VU_SHM_PREFIX,
  decodeFrameHeader,
  encodeFrameHeader,
  fnv1aHex64,
} from "../ipc";

interface VectoresParidad {
  ipc: {
    protocol_version: number;
    pipe_prefix: string;
    vu_shm_prefix: string;
    methods: string[];
    events: string[];
    sample_frame_headers: Array<{
      payload_len: number;
      header_le: number[];
    }>;
    fnv1a_samples: Array<{
      input: string;
      expected_hex: string;
    }>;
  };
  costos: {
    gb_por_hora: Array<{
      nombre: string;
      video_kbps: number;
      audio_kbps: number;
      esperado_gb_h: number;
    }>;
    ram_buffer_mb: Array<{
      nombre: string;
      video_kbps: number;
      audio_kbps: number;
      duracion_seg: number;
      esperado_mb: number;
    }>;
    bitrate_discord: Array<{
      nombre: string;
      objetivo_mb: number;
      duracion_seg: number;
      audio_kbps: number;
      esperado_ok: boolean;
      esperado_video_kbps: number | null;
    }>;
  };
}

function cargarVectores(): VectoresParidad {
  const fixturePath = path.resolve(__dirname, "../../../../../fixtures/vectores_paridad.json");
  const raw = fs.readFileSync(fixturePath, "utf8");
  return JSON.parse(raw) as VectoresParidad;
}

describe("Paridad SSOT con fixtures/vectores_paridad.json", () => {
  const vectores = cargarVectores();

  it("coincide exactamente en constantes, métodos, eventos y framing IPC", () => {
    expect(IPC_PROTOCOL_VERSION).toBe(vectores.ipc.protocol_version);
    expect(IPC_PIPE_PREFIX).toBe(vectores.ipc.pipe_prefix);
    expect(VU_SHM_PREFIX).toBe(vectores.ipc.vu_shm_prefix);
    expect([...IPC_METHODS]).toEqual(vectores.ipc.methods);
    expect([...IPC_EVENTS]).toEqual(vectores.ipc.events);

    for (const muestra of vectores.ipc.sample_frame_headers) {
      const encoded = Array.from(encodeFrameHeader(muestra.payload_len));
      expect(encoded).toEqual(muestra.header_le);
      expect(decodeFrameHeader(muestra.header_le)).toBe(muestra.payload_len);
    }

    for (const fnv of vectores.ipc.fnv1a_samples) {
      expect(fnv1aHex64(fnv.input)).toBe(fnv.expected_hex);
    }
  });

  it("calcula GB/hora idéntico a Rust", () => {
    for (const caso of vectores.costos.gb_por_hora) {
      expect(calcularGbPorHora(caso.video_kbps, caso.audio_kbps)).toBeCloseTo(
        caso.esperado_gb_h,
        6,
      );
    }
  });

  it("calcula tamaño de Replay Buffer RAM idéntico a Rust", () => {
    for (const caso of vectores.costos.ram_buffer_mb) {
      expect(
        calcularRamBufferMb(caso.video_kbps, caso.audio_kbps, caso.duracion_seg),
      ).toBeCloseTo(caso.esperado_mb, 6);
    }
  });

  it("calcula bitrate objetivo para Discord idéntico a Rust", () => {
    for (const caso of vectores.costos.bitrate_discord) {
      const res = calcularBitrateDiscord(caso.objetivo_mb, caso.duracion_seg, caso.audio_kbps);
      expect(res.ok).toBe(caso.esperado_ok);
      if (res.ok && caso.esperado_video_kbps !== null) {
        expect(res.videoKbps).toBe(caso.esperado_video_kbps);
      }
    }
  });

  it("calcula resumen consolidado de impacto", () => {
    const impacto = estimarImpacto(20_000, 512, 120, 50);
    expect(impacto.gbPorHora).toBeCloseTo(9.23, 2);
    expect(impacto.ramBufferMb).toBeCloseTo(307.68, 2);
    expect(impacto.horasEnCuota).toBeGreaterThan(5);
  });

  it("rechaza cabeceras IPC inválidas", () => {
    expect(() => encodeFrameHeader(0)).toThrow();
    expect(() => decodeFrameHeader([0, 0, 0, 0])).toThrow();
    expect(() => decodeFrameHeader([1, 2])).toThrow();
  });
});
