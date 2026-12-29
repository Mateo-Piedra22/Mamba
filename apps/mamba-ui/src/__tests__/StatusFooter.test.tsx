import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { StatusFooter } from "../components/StatusFooter";
import type { DaemonStatus } from "../lib/ipc";

const BASE_STATUS: DaemonStatus = {
  mode: "idle",
  tray_state: "idle",
  active_game: null,
  encoder: "AMD AMF (AMDh264Encoder)",
  ram_mb: 3.2,
  private_mb: 9.8,
  cpu_pct: 0.06,
  gpu_enc_pct: null,
  dropped_frames: 0,
  replay_fill_sec: 0,
  disk_free_gb: 75.8,
  daemon_pid: 1234,
  pipe_name: "\\\\.\\pipe\\mamba-control-v1-test",
  vu_shm_name: "Local\\MambaVuShmV1-test",
  uptime_ms: 1000,
  tray_ok: true,
  ipc_ok: true,
  watcher_ok: true,
  hud_ok: false,
  replay_ring_ok: false,
  last_error: null,
};

describe("StatusFooter", () => {
  it("renderiza sin romperse cuando gpu_enc_pct es null", () => {
    render(<StatusFooter status={BASE_STATUS} connected />);
    expect(screen.getByText(/AMD AMF \(AMDh264Encoder\)/)).toBeInTheDocument();
    expect(screen.getByText("3.2 MB")).toBeInTheDocument();
    expect(screen.queryByText(/NaN/)).not.toBeInTheDocument();
  });

  it("muestra el porcentaje GPU cuando hay medición disponible", () => {
    render(<StatusFooter status={{ ...BASE_STATUS, gpu_enc_pct: 4.5 }} connected />);
    expect(screen.getByText(/4\.5 %/)).toBeInTheDocument();
  });
});
