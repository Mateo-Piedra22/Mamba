import { useMemo, useState } from "react";
import { ActionButton, Badge, Kbd, Panel, StatusDot, type SemanticTone } from "./components/Primitives";
import { RecordingTestPanel } from "./components/RecordingTestPanel";
import { useDaemonState } from "./hooks/useDaemonState";
import { calcularBitrateDiscord, estimarImpacto } from "./lib/costos";
import type { DaemonMode, TrayState } from "./lib/ipc";

type NavSection = "captura" | "audio" | "clips" | "ajustes" | "novedades";

const NAV_ITEMS: ReadonlyArray<{ id: NavSection; label: string; fase: string }> = [
  { id: "captura", label: "Captura", fase: "M1" },
  { id: "clips", label: "Clips", fase: "M4" },
  { id: "audio", label: "Audio", fase: "M2" },
  { id: "ajustes", label: "Ajustes", fase: "M4" },
  { id: "novedades", label: "Novedades", fase: "M5" },
];

function etiquetaModo(mode: DaemonMode | undefined): string {
  switch (mode) {
    case "replay_armed":
      return "Instant Replay armado";
    case "recording":
      return "Grabando sesión";
    case "saving":
      return "Guardando Replay";
    case "finalizing":
      return "Finalizando fMP4";
    default:
      return "En espera";
  }
}

function descripcionTray(tray: TrayState | undefined): { texto: string; tono: SemanticTone } {
  switch (tray) {
    case "replay":
      return { texto: "Tray: Replay armado", tono: "venom" };
    case "recording":
      return { texto: "Tray: Grabando (REC)", tono: "rec" };
    default:
      return { texto: "Tray: En espera", tono: "neutral" };
  }
}

function formatearUptime(uptimeMs: number): string {
  const totalSeg = Math.floor(uptimeMs / 1000);
  const horas = Math.floor(totalSeg / 3600);
  const minutos = Math.floor((totalSeg % 3600) / 60);
  const segundos = totalSeg % 60;
  return `${String(horas).padStart(2, "0")}:${String(minutos).padStart(2, "0")}:${String(segundos).padStart(2, "0")}`;
}

/**
 * Shell de Mamba Studio (Fase M1 — Estética "Obsidian & Venom").
 *
 * Proyecta en tiempo real el estado del proceso nativo `mamba-daemon.exe`
 * vía Named Pipe, controla el pipeline Zero-Copy GPU y finaliza completamente
 * al cerrar la ventana (0 MB WebView2).
 */
export function App({ autoPoll = true }: { autoPoll?: boolean }) {
  const [seccionActiva, setSeccionActiva] = useState<NavSection>("captura");
  const {
    connection,
    status,
    lastPing,
    targets,
    activeRecording,
    lastClip,
    lastError,
    isBusy,
    probarPing,
    refrescarEstado,
    alternarReplay,
    cargarObjetivos,
    iniciarGrabacion,
    detenerGrabacion,
  } = useDaemonState(autoPoll);

  const impactoBase = useMemo(() => estimarImpacto(20_000, 512, 120, 50), []);
  const discordPreview = useMemo(() => calcularBitrateDiscord(10, 90, 128), []);

  const trayInfo = descripcionTray(status?.tray_state);
  const conectado = connection === "connected";
  const grabando = status?.mode === "recording";

  return (
    <div className="flex h-full min-h-screen flex-col bg-canvas text-text-primary">
      {/* Barra superior de estado vivo */}
      <header className="mamba-border-subtle flex h-12 shrink-0 items-center justify-between border-b bg-surface px-4">
        <div className="flex items-center gap-3">
          <div className="mamba-border-venom flex h-7 w-7 items-center justify-center rounded-md border bg-venom-soft font-display text-sm font-bold text-venom">
            M
          </div>
          <span className="font-display text-sm font-bold tracking-wider text-text-primary">
            MAMBA STUDIO
          </span>
          <Badge tone={grabando ? "rec" : conectado ? "venom" : "warn"}>
            <StatusDot
              tone={grabando ? "rec" : conectado ? "venom" : "warn"}
              label={conectado ? "Daemon conectado" : "Daemon desconectado"}
            />
            {conectado
              ? `Daemon activo · ${etiquetaModo(status?.mode)}`
              : connection === "connecting"
                ? "Conectando con mamba-daemon..."
                : "Sin conexión con mamba-daemon"}
          </Badge>
        </div>

        <div className="flex items-center gap-2">
          <Badge tone={trayInfo.tono}>{trayInfo.texto}</Badge>
          <Badge tone="info">Fase M1</Badge>
        </div>
      </header>

      {/* Cuerpo principal: barra lateral compacta + área de diagnóstico y captura */}
      <div className="flex min-h-0 flex-1">
        <nav
          aria-label="Navegación principal de Mamba Studio"
          className="mamba-border-subtle flex w-44 shrink-0 flex-col justify-between border-r bg-surface p-3"
        >
          <ul className="space-y-1">
            {NAV_ITEMS.map((item) => {
              const activo = seccionActiva === item.id;
              return (
                <li key={item.id}>
                  <button
                    type="button"
                    aria-current={activo ? "page" : undefined}
                    onClick={() => setSeccionActiva(item.id)}
                    className={`mamba-transition flex w-full cursor-pointer items-center justify-between rounded-lg px-3 py-2 text-left text-sm ${
                      activo
                        ? "mamba-border-venom border bg-venom-soft font-semibold text-venom"
                        : "border border-transparent text-text-secondary hover:bg-elevated hover:text-text-primary"
                    }`}
                  >
                    <span>{item.label}</span>
                    <span className="mamba-tabular text-[11px] text-text-muted">{item.fase}</span>
                  </button>
                </li>
              );
            })}
          </ul>

          <div className="mamba-border-subtle rounded-lg border bg-elevated p-2.5 text-xs text-text-secondary">
            <p className="font-medium text-text-primary">Arquitectura Dual-Process</p>
            <p className="mt-1 leading-relaxed text-text-muted">
              Al cerrar esta ventana, <code className="text-text-secondary">mamba-ui.exe</code> se
              finaliza por completo (0 MB de WebView2 en juego).
            </p>
          </div>
        </nav>

        <main className="flex-1 overflow-y-auto p-5">
          <div className="mx-auto max-w-4xl space-y-4">
            <div className="flex flex-wrap items-center justify-between gap-3">
              <div>
                <h1 className="font-display text-xl font-bold text-text-primary">
                  Captura Zero-Copy GPU y Enlace IPC
                </h1>
                <p className="text-sm text-text-secondary">
                  Pipeline nativo D3D11 + Media Foundation Async MFT + fMP4 crash-safe en{" "}
                  <code className="text-venom">mamba-daemon.exe</code>.
                </p>
              </div>
              <div className="flex items-center gap-2">
                <ActionButton
                  variant="primary"
                  disabled={isBusy}
                  onClick={() => {
                    void probarPing();
                  }}
                >
                  Probar Ping al Daemon
                </ActionButton>
                <ActionButton
                  variant="secondary"
                  disabled={isBusy || !conectado || grabando}
                  onClick={() => {
                    void alternarReplay();
                  }}
                >
                  {status?.tray_state === "replay"
                    ? "Desarmar Instant Replay"
                    : "Armar Instant Replay"}
                </ActionButton>
              </div>
            </div>

            {lastError ? (
              <div
                role="alert"
                className="mamba-border-rec flex items-center justify-between gap-3 rounded-xl border bg-rec-soft px-4 py-3 text-sm text-rec"
              >
                <span>{lastError}</span>
                <ActionButton
                  variant="secondary"
                  onClick={() => {
                    void refrescarEstado();
                  }}
                >
                  Reintentar
                </ActionButton>
              </div>
            ) : null}

            {/* Panel de prueba M1 para grabar video real Zero-Copy GPU */}
            <RecordingTestPanel
              connected={conectado}
              isRecording={grabando}
              isBusy={isBusy}
              detectedEncoder={status?.encoder}
              targets={targets}
              activeRecording={activeRecording}
              lastClip={lastClip}
              onRefreshTargets={cargarObjetivos}
              onStartRecording={iniciarGrabacion}
              onStopRecording={detenerGrabacion}
            />

            {/* Métricas en vivo del daemon */}
            <div className="grid grid-cols-1 gap-4 md:grid-cols-2">
              <Panel
                title="Estado Vivo del Daemon"
                subtitle="Métricas reales medidas por Win32 en mamba-daemon.exe"
                badge={<Badge tone={trayInfo.tono}>{etiquetaModo(status?.mode)}</Badge>}
              >
                <dl className="grid grid-cols-2 gap-3 text-sm">
                  <div className="mamba-border-subtle rounded-lg border bg-elevated p-3">
                    <dt className="text-xs text-text-secondary">RAM Daemon</dt>
                    <dd className="mamba-tabular mt-1 text-lg font-semibold text-venom">
                      {status ? `${status.ram_mb.toFixed(2)} MB` : "--"}
                    </dd>
                  </div>
                  <div className="mamba-border-subtle rounded-lg border bg-elevated p-3">
                    <dt className="text-xs text-text-secondary">CPU Daemon</dt>
                    <dd className="mamba-tabular mt-1 text-lg font-semibold text-text-primary">
                      {status ? `${status.cpu_pct.toFixed(2)} %` : "--"}
                    </dd>
                  </div>
                  <div className="mamba-border-subtle rounded-lg border bg-elevated p-3">
                    <dt className="text-xs text-text-secondary">Disco libre</dt>
                    <dd className="mamba-tabular mt-1 text-lg font-semibold text-text-primary">
                      {status ? `${status.disk_free_gb.toFixed(1)} GB` : "--"}
                    </dd>
                  </div>
                  <div className="mamba-border-subtle rounded-lg border bg-elevated p-3">
                    <dt className="text-xs text-text-secondary">Actividad (Uptime)</dt>
                    <dd className="mamba-tabular mt-1 text-lg font-semibold text-text-primary">
                      {status ? formatearUptime(status.uptime_ms) : "--:--:--"}
                    </dd>
                  </div>
                </dl>
              </Panel>

              <Panel
                title="Diagnóstico IPC y Shared Memory"
                subtitle="Canal de control Named Pipe + bloque lock-free VU 60 Hz"
                badge={
                  lastPing ? (
                    <Badge tone="venom">Ping {lastPing.rttMs.toFixed(2)} ms</Badge>
                  ) : (
                    <Badge tone="neutral">Sin prueba aún</Badge>
                  )
                }
              >
                <div className="space-y-2.5 text-xs">
                  <div className="mamba-border-subtle rounded-lg border bg-elevated p-2.5">
                    <span className="text-text-muted">Named Pipe activo</span>
                    <p className="mamba-tabular mt-0.5 break-all text-text-primary">
                      {status?.pipe_name ?? "Esperando conexión con mamba-daemon..."}
                    </p>
                  </div>
                  <div className="mamba-border-subtle rounded-lg border bg-elevated p-2.5">
                    <span className="text-text-muted">Bloque Shared Memory VU</span>
                    <p className="mamba-tabular mt-0.5 break-all text-text-primary">
                      {status?.vu_shm_name ?? "Local\\MambaVuShmV1-<SID_HASH>"}
                    </p>
                  </div>
                  <div className="flex items-center justify-between pt-1 text-text-secondary">
                    <span>
                      PID Daemon:{" "}
                      <strong className="mamba-tabular text-text-primary">
                        {status ? status.daemon_pid : "--"}
                      </strong>
                    </span>
                    <span>
                      Protocolo:{" "}
                      <strong className="mamba-tabular text-venom">
                        v{lastPing?.result.protocol_version ?? 1}
                      </strong>
                    </span>
                  </div>
                </div>
              </Panel>
            </div>

            {/* Estimador SSOT y atajos base */}
            <div className="grid grid-cols-1 gap-4 md:grid-cols-2">
              <Panel
                title="Impacto Estimado (Perfil FiveM Base)"
                subtitle="1080p60 · 20 Mbps + 4 pistas audio · Replay 2 min"
                badge={<Badge tone="fivem">SSOT Paridad</Badge>}
              >
                <div className="grid grid-cols-3 gap-2.5 text-center">
                  <div className="mamba-border-subtle rounded-lg border bg-elevated p-2.5">
                    <p className="text-[11px] text-text-muted">Disco / hora</p>
                    <p className="mamba-tabular mt-1 text-sm font-semibold text-text-primary">
                      {impactoBase.gbPorHora.toFixed(2)} GB/h
                    </p>
                  </div>
                  <div className="mamba-border-subtle rounded-lg border bg-elevated p-2.5">
                    <p className="text-[11px] text-text-muted">Buffer RAM</p>
                    <p className="mamba-tabular mt-1 text-sm font-semibold text-venom">
                      {impactoBase.ramBufferMb.toFixed(1)} MB
                    </p>
                  </div>
                  <div className="mamba-border-subtle rounded-lg border bg-elevated p-2.5">
                    <p className="text-[11px] text-text-muted">Discord 10 MB (90s)</p>
                    <p className="mamba-tabular mt-1 text-sm font-semibold text-info">
                      {discordPreview.ok ? `${discordPreview.videoKbps} kbps` : "N/A"}
                    </p>
                  </div>
                </div>
              </Panel>

              <Panel
                title="Atajos Globales Base"
                subtitle="Registrados de forma nativa sin inyección ni hooks"
                badge={<Badge tone="venom">100 % Anti-Cheat Safe</Badge>}
              >
                <ul className="space-y-2 text-xs text-text-secondary">
                  <li className="flex items-center justify-between">
                    <span>Guardar Instant Replay</span>
                    <Kbd>F8</Kbd>
                  </li>
                  <li className="flex items-center justify-between">
                    <span>Iniciar / Detener Grabación</span>
                    <span className="flex items-center gap-1">
                      <Kbd>Alt</Kbd>
                      <span>+</span>
                      <Kbd>F9</Kbd>
                    </span>
                  </li>
                  <li className="flex items-center justify-between">
                    <span>Marcar Momento (Bookmark)</span>
                    <Kbd>F7</Kbd>
                  </li>
                  <li className="flex items-center justify-between">
                    <span>Abrir Mamba Studio</span>
                    <span className="flex items-center gap-1">
                      <Kbd>Alt</Kbd>
                      <span>+</span>
                      <Kbd>M</Kbd>
                    </span>
                  </li>
                </ul>
              </Panel>
            </div>
          </div>
        </main>
      </div>

      {/* Footer de telemetría real */}
      <footer className="mamba-border-subtle mamba-tabular flex h-8 shrink-0 items-center justify-between border-t bg-surface px-4 text-xs text-text-secondary">
        <span>
          Daemon:{" "}
          {status
            ? `${status.ram_mb.toFixed(2)} MB RAM · CPU ${status.cpu_pct.toFixed(2)} %`
            : "Desconectado"}{" "}
          · Frames perdidos: {status ? status.dropped_frames : 0}
        </span>
        <span>Mamba v0.1.0 · 100 % Local</span>
      </footer>
    </div>
  );
}

export default App;
