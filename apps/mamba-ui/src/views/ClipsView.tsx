import { useRef, useState } from "react";
import { IconBookmark, IconScissors, IconStar } from "../components/Icons";
import { ActionButton, Badge, ModalDialog, Panel } from "../components/Primitives";
import type { ClipFilterKey, ClipSortKey } from "../hooks/useClipLibrary";
import { useVirtualGrid } from "../hooks/useVirtualGrid";
import { formatearBytes, formatearDuracionMs, formatearFechaCorta } from "../lib/format";
import type { ClipAction, ClipMeta } from "../lib/ipc";

interface ClipsViewProps {
  clips: ClipMeta[];
  total: number;
  quotaUsedBytes: number;
  quotaMaxBytes: number;
  filter: ClipFilterKey;
  search: string;
  sort: ClipSortKey;
  isLoading: boolean;
  isBusy: boolean;
  onChangeFilter: (next: ClipFilterKey) => void;
  onChangeSearch: (next: string) => void;
  onChangeSort: (next: ClipSortKey) => void;
  onOpenTrimmer: (clipId: number) => void;
  onClipAction: (clipId: number, action: ClipAction) => Promise<void>;
  onCopyClip: (filePath: string) => Promise<void>;
  onRunAutoPrune: () => Promise<void>;
  onStitchClips: (clipIds: number[], title: string) => Promise<void>;
}

const FILTER_PILLS: ReadonlyArray<{ id: ClipFilterKey; label: string }> = [
  { id: "all", label: "Todos" },
  { id: "fivem", label: "FiveM" },
  { id: "other", label: "Otros Juegos" },
  { id: "favorites", label: "Favoritos" },
  { id: "replay", label: "Instant Replays" },
  { id: "recording", label: "Grabaciones" },
];

interface ClipCardProps {
  clip: ClipMeta;
  selectedForStitch: boolean;
  onToggleSelect: (clipId: number) => void;
  onOpenTrimmer: (clipId: number) => void;
  onToggleFavorite: (clipId: number) => void;
  onCopy: (filePath: string) => void;
  onRequestDelete: (clip: ClipMeta) => void;
}

/** Tarjeta individual de clip con hover-scrubbing fluido vía refs DOM (sin lag). */
function ClipCard({
  clip,
  selectedForStitch,
  onToggleSelect,
  onOpenTrimmer,
  onToggleFavorite,
  onCopy,
  onRequestDelete,
}: ClipCardProps) {
  const scrubBarRef = useRef<HTMLDivElement | null>(null);
  const scrubTimeRef = useRef<HTMLSpanElement | null>(null);
  const isFivem = clip.game_name.toLowerCase().includes("fivem");

  const onHoverScrub = (e: React.MouseEvent<HTMLDivElement>) => {
    const rect = e.currentTarget.getBoundingClientRect();
    if (rect.width <= 0) {
      return;
    }
    const ratio = Math.max(0, Math.min(1, (e.clientX - rect.left) / rect.width));
    if (scrubBarRef.current) {
      scrubBarRef.current.style.width = `${(ratio * 100).toFixed(1)}%`;
    }
    if (scrubTimeRef.current) {
      scrubTimeRef.current.textContent = formatearDuracionMs(Math.round(ratio * clip.duration_ms));
    }
  };

  return (
    <article
      className={`mamba-transition group flex h-[284px] flex-col overflow-hidden rounded-xl border bg-surface ${
        selectedForStitch
          ? "mamba-border-venom mamba-venom-glow"
          : "mamba-border-default hover:border-strong hover:bg-elevated"
      }`}
    >
      {/* Miniatura interactiva con hover-scrubbing */}
      <div
        onMouseMove={onHoverScrub}
        className="relative h-36 w-full shrink-0 overflow-hidden bg-canvas"
      >
        {clip.thumbnail_data_url ? (
          <img
            src={clip.thumbnail_data_url}
            alt={`Miniatura de ${clip.game_name}`}
            className="h-full w-full object-cover"
          />
        ) : (
          <div className="flex h-full w-full items-center justify-center bg-elevated text-xs text-text-muted">
            {clip.game_name}
          </div>
        )}

        {/* Badges superiores (el nombre largo se trunca para no pisar los controles) */}
        <div className="absolute top-2 left-2 right-20 flex min-w-0 items-center gap-1.5 overflow-hidden">
          <Badge tone={isFivem ? "fivem" : "venom"} className="min-w-0">
            <span className="min-w-0 truncate" title={clip.game_name}>
              {clip.game_name}
            </span>
          </Badge>
          {clip.bookmark_count > 0 ? (
            <Badge tone="info" className="shrink-0">
              <IconBookmark className="h-3 w-3" />
              {clip.bookmark_count}
            </Badge>
          ) : null}
        </div>

        {/* Selección para Stitcher + Favorito */}
        <div className="absolute top-2 right-2 flex items-center gap-1.5">
          <input
            type="checkbox"
            checked={selectedForStitch}
            aria-label={`Seleccionar clip #${clip.id} para unir`}
            onChange={() => onToggleSelect(clip.id)}
            className="h-4 w-4 cursor-pointer accent-venom"
          />
          <button
            type="button"
            aria-label={clip.is_favorite ? `Quitar favorito de clip #${clip.id}` : `Marcar clip #${clip.id} como favorito`}
            aria-pressed={clip.is_favorite}
            onClick={() => onToggleFavorite(clip.id)}
            className={`mamba-transition inline-flex h-7 w-7 cursor-pointer items-center justify-center rounded-md border ${
              clip.is_favorite
                ? "mamba-border-venom bg-venom-soft text-venom"
                : "mamba-border-default bg-surface text-text-secondary hover:text-text-primary"
            }`}
          >
            <IconStar filled={clip.is_favorite} className="h-3.5 w-3.5" />
          </button>
        </div>

        {/* Duración + resolución inferior */}
        <div className="mamba-tabular absolute right-2 bottom-2.5 flex items-center gap-1.5 text-[11px]">
          <span
            ref={scrubTimeRef}
            className="rounded bg-canvas px-1.5 py-0.5 font-semibold text-venom opacity-0 group-hover:opacity-100"
          >
            00:00
          </span>
          <span className="rounded bg-canvas px-1.5 py-0.5 font-semibold text-text-primary">
            {formatearDuracionMs(clip.duration_ms)}
          </span>
        </div>

        {/* Barra de hover-scrubbing */}
        <div className="absolute inset-x-0 bottom-0 h-1 bg-interactive">
          <div ref={scrubBarRef} className="h-full w-0 bg-venom" />
        </div>
      </div>

      {/* Metadatos y acciones rápidas */}
      <div className="flex flex-1 flex-col justify-between p-3">
        <div className="space-y-1">
          <div className="mamba-tabular flex items-center justify-between gap-2 text-xs text-text-secondary">
            <span className="truncate">
              {clip.height}p{clip.fps} · {clip.codec.toUpperCase()} · {clip.audio_tracks_count} pistas
            </span>
            <strong className="shrink-0 text-text-primary">{formatearBytes(clip.size_bytes)}</strong>
          </div>
          <p className="mamba-tabular text-[11px] text-text-muted">
            {clip.capture_kind === "replay" ? "Instant Replay" : "Grabación"} ·{" "}
            {formatearFechaCorta(clip.created_at)}
            {clip.is_favorite ? " · Protegido" : ""}
          </p>
        </div>

        <div className="flex items-center justify-between gap-1.5 pt-2">
          <ActionButton
            size="sm"
            variant="primary"
            onClick={() => onOpenTrimmer(clip.id)}
            className="flex-1 whitespace-nowrap"
          >
            <IconScissors className="h-3.5 w-3.5" />
            Recortar
          </ActionButton>
          <ActionButton
            size="sm"
            variant="secondary"
            aria-label={`Copiar clip #${clip.id} para Discord`}
            onClick={() => onCopy(clip.file_path)}
          >
            Copiar
          </ActionButton>
          <ActionButton
            size="sm"
            variant="ghost"
            aria-label={`Eliminar clip #${clip.id}`}
            onClick={() => onRequestDelete(clip)}
            className="text-rec hover:bg-rec-soft hover:text-rec"
          >
            ×
          </ActionButton>
        </div>
      </div>
    </article>
  );
}

/**
 * Vista 3 — Biblioteca de Clips Virtualizada (`Clips`).
 *
 * Soporta 2,000+ clips sin lag con hover-scrubbing, filtros rápidos, favoritos protegidos,
 * indicador de cuota Auto-Prune y selección múltiple para Stitcher.
 */
export function ClipsView({
  clips,
  total,
  quotaUsedBytes,
  quotaMaxBytes,
  filter,
  search,
  sort,
  isLoading,
  isBusy,
  onChangeFilter,
  onChangeSearch,
  onChangeSort,
  onOpenTrimmer,
  onClipAction,
  onCopyClip,
  onRunAutoPrune,
  onStitchClips,
}: ClipsViewProps) {
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const [selectedIds, setSelectedIds] = useState<number[]>([]);
  const [pendingDelete, setPendingDelete] = useState<ClipMeta | null>(null);

  const ROW_HEIGHT = 300;
  const grid = useVirtualGrid({
    itemCount: clips.length,
    rowHeight: ROW_HEIGHT,
    minColumnWidth: 270,
    overscanRows: 2,
    containerRef: scrollRef,
  });

  const visibleClips = clips.slice(grid.startIndex, grid.endIndex);
  const quotaPct =
    quotaMaxBytes > 0 ? Math.min(100, Math.round((quotaUsedBytes / quotaMaxBytes) * 100)) : 0;

  const toggleSelect = (id: number) => {
    setSelectedIds((prev) =>
      prev.includes(id) ? prev.filter((item) => item !== id) : [...prev, id],
    );
  };

  return (
    <div className="mx-auto flex h-full w-full min-w-0 max-w-6xl flex-col gap-4">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h1 className="font-display text-xl font-bold text-text-primary">
            Biblioteca de Clips ({total})
          </h1>
          <p className="text-xs text-text-secondary">
            Indexación SQLite WAL instantánea · Grilla virtualizada · Favoritos protegidos contra Auto-Prune
          </p>
        </div>

        {/* Barra de cuota de disco + Auto-Prune */}
        <div className="mamba-border-default flex shrink-0 items-center gap-3 rounded-xl border bg-surface px-3.5 py-2">
          <div className="min-w-60">
            <div className="mamba-tabular flex items-center justify-between gap-3 whitespace-nowrap text-[11px] text-text-secondary">
              <span>Cuota de disco</span>
              <strong className={quotaPct >= 85 ? "text-warn" : "text-venom"}>
                {formatearBytes(quotaUsedBytes)} / {formatearBytes(quotaMaxBytes)}
              </strong>
            </div>
            <div className="mt-1 h-1.5 w-full overflow-hidden rounded-full bg-interactive">
              <div
                className={`h-full rounded-full ${quotaPct >= 85 ? "bg-warn" : "bg-venom"}`}
                style={{ width: `${quotaPct}%` }}
              />
            </div>
          </div>
          <ActionButton
            size="sm"
            variant="secondary"
            disabled={isBusy}
            onClick={() => {
              void onRunAutoPrune();
            }}
          >
            Auto-Prune
          </ActionButton>
        </div>
      </div>

      {/* Filtros rápidos + Búsqueda + Ordenamiento + Stitcher */}
      <Panel title="Filtros y Acciones" className="shrink-0">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div role="group" aria-label="Filtros rápidos de clips" className="flex flex-wrap gap-1.5">
            {FILTER_PILLS.map((pill) => (
              <button
                key={pill.id}
                type="button"
                aria-pressed={filter === pill.id}
                onClick={() => onChangeFilter(pill.id)}
                className={`mamba-transition min-h-8 cursor-pointer rounded-full border px-3 text-xs font-medium ${
                  filter === pill.id
                    ? "mamba-border-venom bg-venom-soft text-venom"
                    : "mamba-border-default bg-elevated text-text-secondary hover:text-text-primary"
                }`}
              >
                {pill.label}
              </button>
            ))}
          </div>

          <div className="flex flex-wrap items-center gap-2">
            <label htmlFor="clips-busqueda" className="visually-hidden">
              Buscar clips por juego o archivo
            </label>
            <input
              id="clips-busqueda"
              type="search"
              placeholder="Buscar juego o clip..."
              value={search}
              onChange={(e) => onChangeSearch(e.target.value)}
              className="mamba-border-strong min-h-8 rounded-lg border bg-interactive px-3 text-xs text-text-primary placeholder:text-text-muted"
            />

            <label htmlFor="clips-orden" className="visually-hidden">
              Ordenar clips
            </label>
            <select
              id="clips-orden"
              value={sort}
              onChange={(e) => onChangeSort(e.target.value as ClipSortKey)}
              className="mamba-border-strong min-h-8 rounded-lg border bg-interactive px-2.5 text-xs text-text-primary"
            >
              <option value="newest">Más recientes</option>
              <option value="oldest">Más antiguos</option>
              <option value="largest">Mayor tamaño</option>
              <option value="longest">Mayor duración</option>
            </select>

            {selectedIds.length >= 2 ? (
              <ActionButton
                size="sm"
                variant="primary"
                disabled={isBusy}
                onClick={() => {
                  void onStitchClips(selectedIds, "Compilado Mamba").then(() => {
                    setSelectedIds([]);
                  });
                }}
              >
                Unir {selectedIds.length} clips (Stitcher)
              </ActionButton>
            ) : null}
          </div>
        </div>
      </Panel>

      {/* Contenedor virtualizado de grilla */}
      <div
        ref={scrollRef}
        onScroll={grid.onScroll}
        aria-label="Grilla virtualizada de clips"
        className="min-h-72 flex-1 overflow-y-auto pr-1"
      >
        {isLoading && clips.length === 0 ? (
          <p className="py-12 text-center text-sm text-text-secondary">Cargando biblioteca...</p>
        ) : clips.length === 0 ? (
          <div className="mamba-border-default rounded-xl border bg-surface p-10 text-center">
            <p className="font-display text-base font-semibold text-text-primary">
              Todavía no hay clips que coincidan con este filtro
            </p>
            <p className="mt-1 text-xs text-text-secondary">
              Apretá <span className="mamba-kbd">F8</span> para guardar un Instant Replay o iniciá una grabación desde Captura.
            </p>
          </div>
        ) : (
          <div className="relative w-full" style={{ height: `${grid.totalHeight}px` }}>
            <div
              className="grid gap-4"
              style={{
                transform: `translateY(${grid.offsetTop}px)`,
                gridTemplateColumns: `repeat(${grid.columns}, minmax(0, 1fr))`,
              }}
            >
              {visibleClips.map((clip) => (
                <ClipCard
                  key={clip.id}
                  clip={clip}
                  selectedForStitch={selectedIds.includes(clip.id)}
                  onToggleSelect={toggleSelect}
                  onOpenTrimmer={onOpenTrimmer}
                  onToggleFavorite={(id) => {
                    void onClipAction(id, "toggle_favorite");
                  }}
                  onCopy={(path) => {
                    void onCopyClip(path);
                  }}
                  onRequestDelete={setPendingDelete}
                />
              ))}
            </div>
          </div>
        )}
      </div>

      {/* Diálogo nativo de confirmación de borrado */}
      <ModalDialog
        open={pendingDelete !== null}
        title="¿Eliminar este clip definitivamente?"
        subtitle={pendingDelete ? `${pendingDelete.game_name} · ${formatearBytes(pendingDelete.size_bytes)}` : undefined}
        onClose={() => setPendingDelete(null)}
        footer={
          <>
            <ActionButton variant="secondary" autoFocus onClick={() => setPendingDelete(null)}>
              Cancelar
            </ActionButton>
            <ActionButton
              variant="danger"
              onClick={() => {
                if (pendingDelete) {
                  const id = pendingDelete.id;
                  setPendingDelete(null);
                  void onClipAction(id, "delete");
                }
              }}
            >
              Eliminar clip
            </ActionButton>
          </>
        }
      >
        <p className="text-sm text-text-secondary">
          Se borrará el archivo físico del disco y su registro en SQLite (incluidos sus marcadores). Esta acción no se puede deshacer.
        </p>
      </ModalDialog>
    </div>
  );
}
