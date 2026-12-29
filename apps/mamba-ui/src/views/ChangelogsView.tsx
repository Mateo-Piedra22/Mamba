import { useMemo, useState } from "react";
import { IconDownload, IconShieldCheck, IconSparkles } from "../components/Icons";
import { ActionButton, Badge, Panel, type SemanticTone } from "../components/Primitives";
import { formatearBytes } from "../lib/format";
import type {
  ChangelogCategory,
  ReleaseManifest,
  UpdateChannel,
  UpdaterStatusResult,
} from "../lib/ipc";

interface ChangelogsViewProps {
  updaterStatus: UpdaterStatusResult | null;
  isUpdating: boolean;
  onCheckUpdates: (channel?: UpdateChannel, force?: boolean) => Promise<void>;
  onDownloadUpdate: () => Promise<void>;
  onInstallUpdate: (deferUntilIdle: boolean) => Promise<void>;
  onChangeChannel: (channel: UpdateChannel) => Promise<void>;
}

const CATEGORY_TONES: Record<ChangelogCategory, SemanticTone> = {
  fivem: "fivem",
  feature: "venom",
  perf: "warn",
  fix: "info",
};

function formatearFechaLocal(iso: string): string {
  const parsed = Date.parse(iso);
  if (Number.isNaN(parsed)) {
    return iso;
  }
  return new Intl.DateTimeFormat("es-AR", {
    day: "2-digit",
    month: "short",
    year: "numeric",
  }).format(new Date(parsed));
}

/**
 * Vista 6 — Novedades y Actualizador Automático Ed25519 ("Obsidian & Venom").
 *
 * - Banner superior editorial con versión, fecha, highlights y pills de categoría.
 * - Barra de progreso de descarga con velocidad en `MB/s` y badge `Firma Ed25519 verificada ✓`.
 * - Botón inteligente `Reiniciar e Instalar` o `Instalar al terminar grabación` (jamás interrumpe).
 * - Acordeón técnico con hashes `SHA-256` y navegador completo de historial offline.
 */
export function ChangelogsView({
  updaterStatus,
  isUpdating,
  onCheckUpdates,
  onDownloadUpdate,
  onInstallUpdate,
  onChangeChannel,
}: ChangelogsViewProps) {
  const [selectedVersion, setSelectedVersion] = useState<string | null>(null);

  const allReleases = useMemo<ReleaseManifest[]>(() => {
    const lista: ReleaseManifest[] = [];
    if (updaterStatus?.pending_release) {
      lista.push(updaterStatus.pending_release);
    }
    for (const entry of updaterStatus?.history ?? []) {
      if (!lista.some((r) => r.version === entry.version)) {
        lista.push(entry);
      }
    }
    return lista;
  }, [updaterStatus]);

  const activeRelease = useMemo<ReleaseManifest | null>(() => {
    if (allReleases.length === 0) {
      return null;
    }
    if (selectedVersion) {
      const match = allReleases.find((r) => r.version === selectedVersion);
      if (match) {
        return match;
      }
    }
    return allReleases[0] ?? null;
  }, [allReleases, selectedVersion]);

  const currentVersion = updaterStatus?.current_version ?? "1.0.0";
  const channel = updaterStatus?.channel ?? "stable";
  const phase = updaterStatus?.phase ?? "idle";
  const pending = updaterStatus?.pending_release ?? null;
  const canApplyNow = updaterStatus?.can_apply_now ?? true;

  const progressPct =
    updaterStatus && updaterStatus.total_bytes > 0
      ? Math.min(100, Math.round((updaterStatus.downloaded_bytes / updaterStatus.total_bytes) * 100))
      : phase === "ready_to_install" || phase === "deferred_wait" || phase === "applying"
        ? 100
        : 0;

  const winArtifact = activeRelease?.platforms["windows-x86_64"];

  return (
    <div className="mx-auto max-w-6xl space-y-4">
      {/* Encabezado principal */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h1 className="font-display flex items-center gap-2 text-xl font-bold text-text-primary">
            <IconSparkles className="h-5 w-5 text-venom" />
            <span>Novedades y Actualizador</span>
          </h1>
          <p className="text-xs text-text-secondary">
            Versión instalada{" "}
            <strong className="mamba-tabular text-venom">v{currentVersion}</strong> · Verificación
            doble SHA-256 + Ed25519 · Historial disponible offline
          </p>
        </div>

        <div className="flex flex-wrap items-center gap-2">
          <label htmlFor="updater-channel-select" className="visually-hidden">
            Canal de actualizaciones
          </label>
          <select
            id="updater-channel-select"
            value={channel}
            disabled={isUpdating}
            onChange={(e) => {
              void onChangeChannel(e.target.value as UpdateChannel);
            }}
            className="mamba-border-strong min-h-9 rounded-lg border bg-interactive px-2.5 text-xs text-text-primary"
          >
            <option value="stable">Canal Estable</option>
            <option value="beta">Canal Beta (Pre-release)</option>
          </select>

          <ActionButton
            size="sm"
            variant="secondary"
            disabled={isUpdating}
            onClick={() => {
              void onCheckUpdates(channel, true);
            }}
          >
            {isUpdating ? "Consultando..." : "Buscar actualizaciones"}
          </ActionButton>
        </div>
      </div>

      {/* Tarjeta de estado del Actualizador Ed25519 */}
      <Panel
        title="Estado del Actualizador Seguro"
        subtitle="Nunca reinicia ni interrumpe mientras estás grabando o jugando FiveM"
        badge={
          updaterStatus?.ed25519_verified ? (
            <Badge tone="venom">
              <IconShieldCheck className="h-3.5 w-3.5" />
              <span>Firma Ed25519 verificada ✓</span>
            </Badge>
          ) : phase === "verification_failed" ? (
            <Badge tone="rec">Verificación fallida — temporal eliminado</Badge>
          ) : phase === "update_available" ? (
            <Badge tone="info">Nueva versión v{pending?.version}</Badge>
          ) : phase === "deferred_wait" ? (
            <Badge tone="warn">Instalación en espera</Badge>
          ) : (
            <Badge tone="neutral">Al día · v{currentVersion}</Badge>
          )
        }
      >
        <div className="space-y-3">
          {updaterStatus?.last_error ? (
            <div
              role="alert"
              className="mamba-border-rec rounded-lg border bg-rec-soft px-3 py-2 text-xs text-rec"
            >
              {updaterStatus.last_error}
            </div>
          ) : null}

          {pending ? (
            <div className="mamba-border-subtle space-y-3 rounded-xl border bg-elevated p-3.5">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div>
                  <p className="text-sm font-semibold text-text-primary">
                    Mamba{" "}
                    <span className="mamba-tabular text-venom">v{pending.version}</span>{" "}
                    <span className="text-xs font-normal text-text-secondary">
                      — {pending.headline}
                    </span>
                  </p>
                  <p className="mamba-tabular mt-0.5 text-[11px] text-text-muted">
                    {pending.platforms["windows-x86_64"]
                      ? `Instalador x64: ${formatearBytes(pending.platforms["windows-x86_64"].size_bytes)}`
                      : "Artefacto x64"}
                    {updaterStatus?.sha256_verified ? " · SHA-256 ✓" : ""}
                    {updaterStatus?.backup_path ? ` · Respaldo: ${updaterStatus.backup_path}` : ""}
                  </p>
                </div>

                <div className="flex flex-wrap items-center gap-2">
                  {phase === "update_available" || phase === "verification_failed" ? (
                    <ActionButton
                      size="sm"
                      variant="primary"
                      disabled={isUpdating}
                      onClick={() => {
                        void onDownloadUpdate();
                      }}
                    >
                      <IconDownload className="h-3.5 w-3.5" />
                      <span>Descargar y verificar</span>
                    </ActionButton>
                  ) : null}

                  {phase === "ready_to_install" || phase === "deferred_wait" ? (
                    canApplyNow ? (
                      <ActionButton
                        size="sm"
                        variant="primary"
                        disabled={isUpdating}
                        onClick={() => {
                          void onInstallUpdate(false);
                        }}
                      >
                        Reiniciar e Instalar
                      </ActionButton>
                    ) : (
                      <ActionButton
                        size="sm"
                        variant="secondary"
                        disabled={isUpdating}
                        onClick={() => {
                          void onInstallUpdate(true);
                        }}
                      >
                        Instalar al terminar grabación
                      </ActionButton>
                    )
                  ) : null}
                </div>
              </div>

              {/* Barra de progreso con velocidad MB/s */}
              {phase === "downloading" ||
              phase === "verifying" ||
              phase === "ready_to_install" ||
              phase === "deferred_wait" ? (
                <div className="space-y-1">
                  <div className="flex items-center justify-between text-[11px] text-text-secondary">
                    <span>
                      {phase === "downloading"
                        ? "Descargando instalador oficial..."
                        : phase === "verifying"
                          ? "Verificando SHA-256 y firma Ed25519..."
                          : phase === "deferred_wait"
                            ? "Verificado ✓ — esperando que termine la grabación / juego"
                            : "Descarga completa y firma Ed25519 verificada ✓"}
                    </span>
                    <span className="mamba-tabular text-venom">
                      {progressPct} % · {(updaterStatus?.speed_mbps ?? 0).toFixed(2)} MB/s
                    </span>
                  </div>
                  <div
                    role="progressbar"
                    aria-label="Progreso de descarga de actualización"
                    aria-valuenow={progressPct}
                    aria-valuemin={0}
                    aria-valuemax={100}
                    className="h-2 w-full overflow-hidden rounded-full bg-interactive"
                  >
                    <div
                      className="mamba-transition h-full rounded-full bg-venom"
                      style={{ width: `${progressPct}%` }}
                    />
                  </div>
                </div>
              ) : null}

              {!canApplyNow && updaterStatus?.deferred_reason ? (
                <p className="rounded-lg bg-warn-soft px-3 py-1.5 text-xs text-warn">
                  {updaterStatus.deferred_reason}
                </p>
              ) : null}
            </div>
          ) : (
            <p className="text-xs text-text-secondary">
              Estás usando la versión más reciente disponible en el canal{" "}
              <strong className="text-text-primary">
                {channel === "beta" ? "Beta" : "Estable"}
              </strong>
              . Antes de instalar cualquier versión nueva, Mamba respalda automáticamente{" "}
              <code className="text-text-primary">config.toml</code> y{" "}
              <code className="text-text-primary">mamba.db</code> en{" "}
              <code className="text-text-primary">backups/backup-v{currentVersion}/</code>.
            </p>
          )}
        </div>
      </Panel>

      {/* Grid Editorial: Historial Offline (izquierda) + Notas Formateadas (derecha) */}
      <div className="grid grid-cols-1 gap-4 lg:grid-cols-[240px_1fr]">
        <Panel
          title="Historial Offline"
          subtitle={`${allReleases.length} versiones cacheadas`}
          className="h-fit"
        >
          <ul className="space-y-1.5">
            {allReleases.map((rel) => {
              const isSelected = activeRelease?.version === rel.version;
              const isCurrent = rel.version === currentVersion;
              return (
                <li key={rel.version}>
                  <button
                    type="button"
                    onClick={() => setSelectedVersion(rel.version)}
                    className={`mamba-transition flex w-full cursor-pointer items-center justify-between rounded-lg border px-2.5 py-2 text-left text-xs ${
                      isSelected
                        ? "mamba-border-venom bg-venom-soft text-venom"
                        : "mamba-border-subtle bg-elevated text-text-secondary hover:text-text-primary"
                    }`}
                  >
                    <div>
                      <span className="mamba-tabular font-semibold">v{rel.version}</span>
                      <p className="text-[10px] text-text-muted">
                        {formatearFechaLocal(rel.pub_date)}
                      </p>
                    </div>
                    {isCurrent ? (
                      <Badge tone="venom" className="text-[10px]">
                        Actual
                      </Badge>
                    ) : rel.channel === "beta" ? (
                      <Badge tone="warn" className="text-[10px]">
                        Beta
                      </Badge>
                    ) : null}
                  </button>
                </li>
              );
            })}
          </ul>
        </Panel>

        {activeRelease ? (
          <article className="space-y-4">
            {/* Banner Superior Editorial Obsidian & Venom */}
            <section className="mamba-border-venom mamba-card-shadow rounded-xl border bg-surface p-5">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div className="flex flex-wrap items-center gap-2">
                  <span className="mamba-tabular rounded-lg bg-venom-soft px-2.5 py-1 text-sm font-bold text-venom">
                    v{activeRelease.version}
                  </span>
                  <Badge tone={activeRelease.channel === "beta" ? "warn" : "venom"}>
                    {activeRelease.channel === "beta" ? "Beta" : "Estable"}
                  </Badge>
                  <span className="text-xs text-text-muted">
                    {formatearFechaLocal(activeRelease.pub_date)}
                  </span>
                </div>
                <span className="mamba-tabular text-[11px] text-text-muted">
                  Windows 10/11 Build {activeRelease.min_os_build}+
                </span>
              </div>

              <h2 className="font-display mt-3 text-lg font-bold text-text-primary">
                {activeRelease.headline}
              </h2>

              {activeRelease.highlights.length > 0 ? (
                <div className="mt-4 grid grid-cols-1 gap-2.5 sm:grid-cols-2">
                  {activeRelease.highlights.map((hl, idx) => (
                    <div
                      key={idx}
                      className="mamba-border-default rounded-lg border bg-elevated p-3 text-xs leading-relaxed text-text-primary"
                    >
                      {hl}
                    </div>
                  ))}
                </div>
              ) : null}
            </section>

            {/* Secciones Categorizadas con Pills Oficiales */}
            <div className="space-y-3">
              {activeRelease.sections.map((section) => (
                <Panel
                  key={section.category}
                  title={section.label}
                  badge={<Badge tone={CATEGORY_TONES[section.category]}>{section.label}</Badge>}
                >
                  <ul className="space-y-2.5">
                    {section.items.map((item, idx) => (
                      <li
                        key={idx}
                        className="mamba-border-subtle rounded-lg border bg-elevated p-3 text-xs"
                      >
                        <div className="flex flex-wrap items-center justify-between gap-2">
                          <h3 className="font-semibold text-text-primary">{item.title}</h3>
                          {item.metric_badge ? (
                            <Badge tone="venom" className="mamba-tabular text-[11px]">
                              {item.metric_badge}
                            </Badge>
                          ) : null}
                        </div>
                        {item.detail ? (
                          <p className="mt-1 leading-relaxed text-text-secondary">{item.detail}</p>
                        ) : null}
                      </li>
                    ))}
                  </ul>
                </Panel>
              ))}
            </div>

            {/* Acordeón Técnico con SHA-256 y Ed25519 */}
            <details className="mamba-border-default rounded-xl border bg-surface p-4 text-xs">
              <summary className="cursor-pointer font-semibold text-text-primary">
                Detalles técnicos y hashes SHA-256
              </summary>
              <div className="mt-3 space-y-2 text-text-secondary">
                {winArtifact ? (
                  <>
                    <p>
                      <strong className="text-text-primary">Artefacto x64:</strong>{" "}
                      <span className="mamba-tabular">{formatearBytes(winArtifact.size_bytes)}</span>
                    </p>
                    <p className="break-all">
                      <strong className="text-text-primary">SHA-256:</strong>{" "}
                      <code className="mamba-tabular text-venom">{winArtifact.sha256}</code>
                    </p>
                    <p className="break-all">
                      <strong className="text-text-primary">Firma Ed25519:</strong>{" "}
                      <code className="mamba-tabular text-info">{winArtifact.signature}</code>
                    </p>
                    <p>
                      <a
                        href={winArtifact.url}
                        target="_blank"
                        rel="noopener noreferrer"
                        className="text-info underline hover:text-venom"
                      >
                        Ver artefacto oficial en GitHub Releases
                      </a>
                    </p>
                  </>
                ) : (
                  <p className="text-text-muted">
                    Versión cargada desde el historial local offline (
                    <code>changelog-history.json</code>). Los hashes SHA-256 y firmas Ed25519 se
                    adjuntan automáticamente en <code>latest.json</code> y{" "}
                    <code>SHA256SUMS.txt</code> al publicar el release en GitHub.
                  </p>
                )}
              </div>
            </details>
          </article>
        ) : (
          <Panel title="Sin novedades registradas">
            <p className="text-xs text-text-secondary">
              Todavía no hay notas de versión en caché. Hacé click en{" "}
              <strong>Buscar actualizaciones</strong> para consultar GitHub Releases.
            </p>
          </Panel>
        )}
      </div>
    </div>
  );
}
