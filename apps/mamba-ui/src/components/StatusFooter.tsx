import type { DaemonStatus } from "../lib/ipc";

interface StatusFooterProps {
  status: DaemonStatus | null;
  connected: boolean;
}

/**
 * Barra inferior de telemetría real en vivo del proceso `mamba-daemon.exe`.
 */
export function StatusFooter({ status, connected }: StatusFooterProps) {
  return (
    <footer className="mamba-border-subtle mamba-tabular flex h-8 shrink-0 items-center justify-between gap-4 border-t bg-surface px-4 text-xs text-text-secondary">
      <div className="flex flex-wrap items-center gap-3">
        <span>
          RAM:{" "}
          <strong className="text-venom">
            {connected && status ? `${status.ram_mb.toFixed(1)} MB` : "--"}
          </strong>
        </span>
        <span aria-hidden="true" className="text-text-muted">
          ·
        </span>
        <span>
          CPU:{" "}
          <strong className="text-text-primary">
            {connected && status ? `${status.cpu_pct.toFixed(2)} %` : "--"}
          </strong>
        </span>
        <span aria-hidden="true" className="text-text-muted">
          ·
        </span>
        <span>
          Encoder:{" "}
          <strong className="text-text-primary">
            {connected && status
              ? status.gpu_enc_pct === null || status.gpu_enc_pct === undefined
                ? status.encoder
                : `${status.encoder} (${status.gpu_enc_pct.toFixed(1)} %)`
              : "Desconectado"}
          </strong>
        </span>
        <span aria-hidden="true" className="text-text-muted">
          ·
        </span>
        <span>
          Drops:{" "}
          <strong className={status && status.dropped_frames > 0 ? "text-warn" : "text-venom"}>
            {status ? status.dropped_frames : 0}
          </strong>
        </span>
      </div>

      <div className="flex items-center gap-3">
        <span>
          Disco libre:{" "}
          <strong className="text-text-primary">
            {connected && status ? `${status.disk_free_gb.toFixed(1)} GB` : "--"}
          </strong>
        </span>
        <span aria-hidden="true" className="text-text-muted">
          ·
        </span>
        <span>100 % Local</span>
      </div>
    </footer>
  );
}
