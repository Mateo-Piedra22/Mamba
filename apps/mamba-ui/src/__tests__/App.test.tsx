import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import { ErrorBoundary } from "../components/ErrorBoundary";
import { daemonStore } from "../store/daemonStore";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(),
}));

describe("Mamba Studio M0 Shell", () => {
  beforeEach(() => {
    daemonStore.reset();
  });

  it("renderiza estado vivo proyectado desde el store unidireccional del daemon", () => {
    daemonStore.applyStatus({
      mode: "replay_armed",
      tray_state: "replay",
      active_game: null,
      encoder: "Pendiente detección GPU (Fase M1)",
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
