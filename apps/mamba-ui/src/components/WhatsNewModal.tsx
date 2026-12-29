import { useState } from "react";
import { ActionButton, Badge, ModalDialog, type SemanticTone } from "./Primitives";
import type { ChangelogCategory, ReleaseManifest } from "../lib/ipc";

interface WhatsNewModalProps {
  open: boolean;
  release: ReleaseManifest | null;
  onDismiss: (version: string, disableFuture: boolean) => Promise<void>;
  onOpenFullChangelogs: () => void;
}

const CATEGORY_TONE: Record<ChangelogCategory, SemanticTone> = {
  fivem: "fivem",
  feature: "venom",
  perf: "warn",
  fix: "info",
};

/**
 * Modal automático "Qué hay de nuevo" mostrado una sola vez tras actualizar Mamba.
 */
export function WhatsNewModal({
  open,
  release,
  onDismiss,
  onOpenFullChangelogs,
}: WhatsNewModalProps) {
  const [disableFuture, setDisableFuture] = useState(false);
  const [saving, setSaving] = useState(false);

  if (!open || !release) {
    return null;
  }

  const cerrar = async () => {
    setSaving(true);
    try {
      await onDismiss(release.version, disableFuture);
    } finally {
      setSaving(false);
    }
  };

  return (
    <ModalDialog
      open={open}
      title={`Qué hay de nuevo en Mamba v${release.version}`}
      subtitle={release.headline}
      onClose={() => {
        void cerrar();
      }}
      footer={
        <div className="flex w-full flex-wrap items-center justify-between gap-3">
          <label className="flex cursor-pointer items-center gap-2 text-xs text-text-secondary">
            <input
              type="checkbox"
              checked={disableFuture}
              onChange={(e) => setDisableFuture(e.target.checked)}
              className="mamba-slider h-3.5 w-3.5"
            />
            <span>No mostrar automáticamente al actualizar</span>
          </label>
          <div className="flex items-center gap-2">
            <ActionButton
              size="sm"
              variant="secondary"
              disabled={saving}
              onClick={() => {
                void cerrar().then(() => onOpenFullChangelogs());
              }}
            >
              Ver historial completo
            </ActionButton>
            <ActionButton
              size="sm"
              variant="primary"
              disabled={saving}
              autoFocus
              onClick={() => {
                void cerrar();
              }}
            >
              Entendido
            </ActionButton>
          </div>
        </div>
      }
    >
      <div className="space-y-4">
        <div className="flex flex-wrap items-center gap-2">
          <Badge tone={release.channel === "beta" ? "warn" : "venom"}>
            {release.channel === "beta" ? "Beta / Pre-release" : "Estable"}
          </Badge>
          <span className="mamba-tabular text-xs text-text-muted">v{release.version}</span>
        </div>

        {release.highlights.length > 0 ? (
          <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
            {release.highlights.slice(0, 4).map((hl, idx) => (
              <div
                key={idx}
                className="mamba-border-venom rounded-lg border bg-elevated p-3 text-xs leading-relaxed text-text-primary"
              >
                {hl}
              </div>
            ))}
          </div>
        ) : null}

        <div className="space-y-3">
          {release.sections.slice(0, 4).map((sec) => (
            <div key={sec.category} className="space-y-1.5">
              <Badge tone={CATEGORY_TONE[sec.category]}>{sec.label}</Badge>
              <ul className="space-y-1.5 pl-1">
                {sec.items.slice(0, 3).map((item, idx) => (
                  <li key={idx} className="text-xs text-text-secondary">
                    <div className="flex flex-wrap items-center gap-2">
                      <strong className="text-text-primary">{item.title}</strong>
                      {item.metric_badge ? (
                        <Badge tone="venom" className="mamba-tabular text-[11px]">
                          {item.metric_badge}
                        </Badge>
                      ) : null}
                    </div>
                    {item.detail ? <p className="mt-0.5 text-text-muted">{item.detail}</p> : null}
                  </li>
                ))}
              </ul>
            </div>
          ))}
        </div>
      </div>
    </ModalDialog>
  );
}
