import { getCurrentWindow } from "@tauri-apps/api/window";
import { Badge, StatusDot } from "./Primitives";
import { esEntornoTauri, type DaemonMode, type DaemonStatus } from "../lib/ipc";

interface TitlebarProps {
  connected: boolean;
  connectionLabel: string;
  status: DaemonStatus | null;
  isExporting: boolean;
  onRequestClose: () => void;
  onToggleReplay: () => void;
}

function etiquetaModo(mode: DaemonMode | undefined): string {
  switch (mode) {
    case "replay_armed":
      return "Replay ON";
    case "recording":
      return "REC";
    case "saving":
      return "Guardando";
    case "finalizing":
      return "Finalizando";
    default:
      return "En espera";
  }
}

/**
 * Barra superior custom sin bordes (40 px) con estado vivo del juego, encoder y controles Win32.
 *
 * El botón de cierre (`×`) finaliza por completo `mamba-ui.exe` salvo cuando hay una
 * exportación activa (en cuyo caso delega al diálogo de confirmación).
 */
export function Titlebar({
  connected,
  connectionLabel,
  status,
  isExporting,
  onRequestClose,
  onToggleReplay,
}: TitlebarProps) {
  const grabando = status?.mode === "recording";
  const replayActivo = status?.tray_state === "replay";

  const minimizar = async () => {
    if (window.__MAMBA_TEST_BRIDGE__?.windowAction) {
      await window.__MAMBA_TEST_BRIDGE__.windowAction("minimize");
      return;
    }
    if (esEntornoTauri()) {
      await getCurrentWindow().minimize();
    }
  };

  const maximizar = async () => {
    if (window.__MAMBA_TEST_BRIDGE__?.windowAction) {
      await window.__MAMBA_TEST_BRIDGE__.windowAction("toggle_maximize");
      return;
    }
    if (esEntornoTauri()) {
      await getCurrentWindow().toggleMaximize();
    }
  };

  return (
    <header
      data-tauri-drag-region
      className="mamba-border-subtle mamba-titlebar-drag flex h-10 shrink-0 select-none items-center justify-between border-b bg-canvas px-3"
    >
      <div className="flex min-w-0 items-center gap-2.5">
        <div
          aria-hidden="true"
          className="mamba-border-venom flex h-6 w-6 shrink-0 items-center justify-center rounded-md border bg-venom-soft font-display text-xs font-bold text-venom"
        >
          M
        </div>
        <span className="font-display text-xs font-bold tracking-widest text-text-primary">
          MAMBA
        </span>

        <span aria-hidden="true" className="text-text-muted">
          ·
        </span>

        <Badge tone={grabando ? "rec" : status?.active_game ? "fivem" : connected ? "venom" : "warn"}>
          <StatusDot
            tone={grabando ? "rec" : connected ? "venom" : "warn"}
            label={connectionLabel}
            pulse={grabando}
          />
          <span className="truncate">
            {status?.active_game
              ? `${status.active_game} detectado (${status.encoder})`
              : connected
                ? `${status?.encoder ?? "GPU lista"}`
                : connectionLabel}
          </span>
        </Badge>
      </div>

      <div className="mamba-titlebar-nodrag flex items-center gap-1.5">
        {isExporting ? <Badge tone="info">Exportando clip...</Badge> : null}

        <button
          type="button"
          disabled={!connected || grabando}
          onClick={onToggleReplay}
          aria-pressed={replayActivo}
          className={`mamba-transition inline-flex h-7 cursor-pointer items-center gap-1.5 rounded-full border px-2.5 text-xs font-semibold disabled:cursor-not-allowed disabled:opacity-50 ${
            grabando
              ? "mamba-border-rec bg-rec-soft text-rec"
              : replayActivo
                ? "mamba-border-venom bg-venom-soft text-venom"
                : "mamba-border-default bg-interactive text-text-secondary hover:text-text-primary"
          }`}
        >
          <StatusDot
            tone={grabando ? "rec" : replayActivo ? "venom" : "neutral"}
            label={`Estado ${etiquetaModo(status?.mode)}`}
            pulse={grabando}
          />
          <span className="mamba-tabular">{etiquetaModo(status?.mode)}</span>
        </button>

        <div className="ml-2 flex items-center">
          <button
            type="button"
            onClick={() => {
              void minimizar();
            }}
            aria-label="Minimizar ventana"
            className="mamba-transition inline-flex h-8 w-8 cursor-pointer items-center justify-center rounded-md text-text-secondary hover:bg-elevated hover:text-text-primary"
          >
            ─
          </button>
          <button
            type="button"
            onClick={() => {
              void maximizar();
            }}
            aria-label="Maximizar o restaurar ventana"
            className="mamba-transition inline-flex h-8 w-8 cursor-pointer items-center justify-center rounded-md text-text-secondary hover:bg-elevated hover:text-text-primary"
          >
            □
          </button>
          <button
            type="button"
            onClick={onRequestClose}
            aria-label="Cerrar Mamba Studio"
            className="mamba-transition inline-flex h-8 w-8 cursor-pointer items-center justify-center rounded-md text-text-secondary hover:bg-rec hover:text-text-primary"
          >
            ×
          </button>
        </div>
      </div>
    </header>
  );
}
