import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import { ErrorBoundary } from "../components/ErrorBoundary";
import { daemonStore } from "../store/daemonStore";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(),
}));

describe("Mamba Studio M1 Shell y Panel de Grabación GPU", () => {
  beforeEach(() => {
    daemonStore.reset();
  });

  it("renderiza estado vivo proyectado desde el store unidireccional del daemon", () => {
    daemonStore.applyStatus({
      mode: "replay_armed",
      tray_state: "replay",
      active_game: null,
      encoder: "AMD AMF (AMD H264 Hardware MFT Encoder)",
      ram_mb: 8.42,
      cpu_pct: 0.04,
      gpu_enc_pct: 0,
      dropped_frames: 0,
      replay_fill_sec: 0,
      disk_free_gb: 240.5,
      daemon_pid: 4321,
      pipe_name: "\\\\.\\pipe\\mamba-control-v1-test",
      vu_shm_name: "Local\\MambaVuShmV1-test",
      uptime_ms: 65_000,
    });

    render(<App autoPoll={false} />);

    expect(screen.getByText("MAMBA STUDIO")).toBeInTheDocument();
    expect(screen.getByText("8.42 MB")).toBeInTheDocument();
    expect(screen.getByText("0.04 %")).toBeInTheDocument();
    expect(screen.getByText("240.5 GB")).toBeInTheDocument();
    expect(screen.getByText("00:01:05")).toBeInTheDocument();
    expect(screen.getByText("Tray: Replay armado")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Probar Ping al Daemon" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Iniciar Grabación de Prueba" })).toBeEnabled();
  });

  it("muestra fuentes enumeradas, encoders hardware y resultado de último clip fMP4", async () => {
    const user = userEvent.setup();
    daemonStore.applyStatus({
      mode: "idle",
      tray_state: "idle",
      active_game: null,
      encoder: "AMD AMF (AMD H264 Hardware MFT Encoder)",
      ram_mb: 9.1,
      cpu_pct: 0.05,
      gpu_enc_pct: 0,
      dropped_frames: 0,
      replay_fill_sec: 0,
      disk_free_gb: 150.0,
      daemon_pid: 999,
      pipe_name: "\\\\.\\pipe\\mamba-control-v1-test",
      vu_shm_name: "Local\\MambaVuShmV1-test",
      uptime_ms: 12_000,
    });
    daemonStore.applyTargets({
      monitors: [
        {
          id: "monitor:0",
          kind: "monitor",
          title: "Monitor 1 (1920x1080 · Principal)",
          exe_name: null,
          width: 1920,
          height: 1080,
          is_primary: true,
          handle_raw: 1,
        },
      ],
      windows: [
        {
          id: "window:00000000000000f5",
          kind: "window",
          title: "FiveM® by Cfx.re",
          exe_name: "FiveM_b3095_GTAProcess.exe",
          width: 1440,
          height: 1080,
          is_primary: false,
          handle_raw: 245,
        },
      ],
      encoders: [
        {
          vendor: "amd_amf",
          name: "AMD H264 Hardware MFT Encoder",
          codec: "h264",
          supports_hardware: true,
          adapter_luid: null,
        },
      ],
    });
    daemonStore.applyRecordingStopped({
      clip_id: 7,
      file_path: "C:\\Videos\\Mamba\\Mamba_FiveM_20261229.mp4",
      duration_ms: 4_000,
      bytes: 10_485_760,
      frames_encoded: 240,
      dropped_frames: 0,
      fragments_written: 2,
    });

    render(<App autoPoll={false} />);

    expect(screen.getByText(/H264 · AMD H264 Hardware MFT Encoder/i)).toBeInTheDocument();
    expect(screen.getByText(/Último video fMP4 validado e indexado \(Clip #7\)/i)).toBeInTheDocument();
    expect(screen.getByText(/Fragmentos fMP4: 2/i)).toBeInTheDocument();

    const selectFuente = screen.getByLabelText("Fuente de captura");
    await user.selectOptions(selectFuente, "window:00000000000000f5");
    expect(selectFuente).toHaveValue("window:00000000000000f5");

    const toggleStretch = screen.getByLabelText(/Stretched Fix 4:3/i);
    await user.click(toggleStretch);
    expect(toggleStretch).toBeChecked();
  });

  it("muestra estado de grabación activa y botón de detención", () => {
    daemonStore.applyStatus({
      mode: "recording",
      tray_state: "recording",
      active_game: "FiveM",
      encoder: "AMD H264 Hardware MFT Encoder",
      ram_mb: 18.5,
      cpu_pct: 0.45,
      gpu_enc_pct: 4.2,
      dropped_frames: 0,
      replay_fill_sec: 0,
      disk_free_gb: 150.0,
      daemon_pid: 999,
      pipe_name: "\\\\.\\pipe\\mamba-control-v1-test",
      vu_shm_name: "Local\\MambaVuShmV1-test",
      uptime_ms: 25_000,
    });
    daemonStore.applyRecordingStarted({
      session_id: "rec-1",
      file_path: "C:\\Videos\\Mamba\\Mamba_FiveM.mp4",
      backend: "wgc",
      encoder: "AMD H264 Hardware MFT Encoder",
      width: 1920,
      height: 1080,
      fps: 60,
    });

    render(<App autoPoll={false} />);

    expect(screen.getByText("GRABANDO fMP4")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Detener Grabación fMP4" })).toBeEnabled();
    expect(screen.getByText(/Archivo: C:\\Videos\\Mamba\\Mamba_FiveM\.mp4/i)).toBeInTheDocument();
  });

  it("permite navegar por las secciones laterales mediante clicks", async () => {
    const user = userEvent.setup();
    render(<App autoPoll={false} />);

    const botonAudio = screen.getByRole("button", { name: /Audio/i });
    await user.click(botonAudio);
    expect(botonAudio).toHaveAttribute("aria-current", "page");
  });

  it("muestra alerta accesible cuando falla la prueba de ping fuera de Tauri", async () => {
    const user = userEvent.setup();
    render(<App autoPoll={false} />);

    await user.click(screen.getByRole("button", { name: "Probar Ping al Daemon" }));
    expect(screen.getByRole("alert")).toHaveTextContent(/mamba-daemon/i);
  });

  it("captura errores de renderizado en ErrorBoundary sin pantalla en blanco", () => {
    const consoleErrorSpy = vi.spyOn(console, "error").mockImplementation(() => {});

    function ComponenteFallido(): never {
      throw new Error("Fallo simulado de UI");
    }

    render(
      <ErrorBoundary>
        <ComponenteFallido />
      </ErrorBoundary>,
    );

    expect(screen.getByRole("alert")).toHaveTextContent("Ocurrió un error en Mamba Studio");
    expect(screen.getByText("Fallo simulado de UI")).toBeInTheDocument();

    consoleErrorSpy.mockRestore();
  });
});
