/**
 * Domain Hook para la Biblioteca SQLite de Clips, Filtros, Favoritos, Auto-Prune y Stitcher.
 */

import { useCallback, useEffect, useState, useSyncExternalStore } from "react";
import {
  invocarDaemon,
  type ClipAction,
  type ClipMeta,
  type CopyClipboardResult,
  type ListClipsParams,
  type ListClipsResult,
  type RunPruneResult,
  type StitchClipsResult,
  type UpdateClipResult,
} from "../lib/ipc";
import { daemonStore } from "../store/daemonStore";

export type ClipFilterKey = "all" | "fivem" | "other" | "favorites" | "replay" | "recording";
export type ClipSortKey = "newest" | "oldest" | "largest" | "longest";

export interface UseClipLibraryResult {
  clips: ClipMeta[];
  total: number;
  games: string[];
  quotaUsedBytes: number;
  quotaMaxBytes: number;
  filter: ClipFilterKey;
  search: string;
  sort: ClipSortKey;
  isLoading: boolean;
  setFilter: (next: ClipFilterKey) => void;
  setSearch: (next: string) => void;
  setSort: (next: ClipSortKey) => void;
  recargarClips: () => Promise<void>;
  ejecutarAccionClip: (clipId: number, action: ClipAction) => Promise<UpdateClipResult | null>;
  ejecutarAutoPrune: (dryRun?: boolean) => Promise<RunPruneResult | null>;
  copiarClipPortapapeles: (filePath: string) => Promise<boolean>;
  unirClips: (clipIds: number[], title?: string) => Promise<StitchClipsResult | null>;
}

/** Conecta la vista Biblioteca con `library.*` y `studio.stitch_clips` en `mamba-daemon`. */
export function useClipLibrary(active = true): UseClipLibraryResult {
  const snapshot = useSyncExternalStore(daemonStore.subscribe, daemonStore.getSnapshot);
  const [filter, setFilter] = useState<ClipFilterKey>("all");
  const [search, setSearch] = useState("");
  const [sort, setSort] = useState<ClipSortKey>("newest");
  const [isLoading, setIsLoading] = useState(false);

  const recargarClips = useCallback(async () => {
    setIsLoading(true);
    try {
      const params: ListClipsParams = {
        filter,
        search: search.trim() || undefined,
        sort,
        limit: 500,
        offset: 0,
      };
      const res = await invocarDaemon<ListClipsResult>(
        "library.list_clips",
        params as unknown as Record<string, unknown>,
      );
      daemonStore.applyClips(res);
    } catch (err) {
      const mensaje =
        err instanceof Error ? err.message : "No se pudieron cargar los clips desde SQLite";
      daemonStore.applyActionError(mensaje);
    } finally {
      setIsLoading(false);
    }
  }, [filter, search, sort]);

  const ejecutarAccionClip = useCallback(
    async (clipId: number, action: ClipAction): Promise<UpdateClipResult | null> => {
      try {
        const res = await invocarDaemon<UpdateClipResult>("library.update_clip", {
          clip_id: clipId,
          action,
        });
        daemonStore.showToast("venom", res.message);
        await recargarClips();
        return res;
      } catch (err) {
        const mensaje =
          err instanceof Error ? err.message : "No se pudo completar la acción sobre el clip";
        daemonStore.applyActionError(mensaje);
        return null;
      }
    },
    [recargarClips],
  );

  const ejecutarAutoPrune = useCallback(
    async (dryRun = false): Promise<RunPruneResult | null> => {
      daemonStore.setBusy(true);
      try {
        const res = await invocarDaemon<RunPruneResult>("library.run_prune", {
          dry_run: dryRun,
        });
        daemonStore.showToast(
          res.pruned_count > 0 ? "venom" : "info",
          res.pruned_count > 0
            ? `Auto-Prune liberó ${res.pruned_count} clip(s) respetando ${res.protected_skipped} favorito(s)`
            : `Biblioteca dentro de cuota (${res.protected_skipped} favorito(s) protegidos)`,
        );
        if (!dryRun) {
          await recargarClips();
        }
        return res;
      } catch (err) {
        const mensaje = err instanceof Error ? err.message : "Error ejecutando Auto-Prune";
        daemonStore.applyActionError(mensaje);
        return null;
      } finally {
        daemonStore.setBusy(false);
      }
    },
    [recargarClips],
  );

  const copiarClipPortapapeles = useCallback(async (filePath: string): Promise<boolean> => {
    try {
      const res = await invocarDaemon<CopyClipboardResult>("studio.copy_to_clipboard", {
        file_path: filePath,
      });
      if (res.copied) {
        daemonStore.showToast("venom", "Archivo copiado al portapapeles (listo para Ctrl+V en Discord)");
      }
      return res.copied;
    } catch (err) {
      const mensaje =
        err instanceof Error ? err.message : "No se pudo copiar el clip al portapapeles";
      daemonStore.applyActionError(mensaje);
      return false;
    }
  }, []);

  const unirClips = useCallback(
    async (clipIds: number[], title?: string): Promise<StitchClipsResult | null> => {
      daemonStore.setExporting(true);
      try {
        const res = await invocarDaemon<StitchClipsResult>("studio.stitch_clips", {
          clip_ids: clipIds,
          output_title: title,
          copy_clipboard: false,
        });
        daemonStore.showToast(
          "venom",
          `Stitcher unió ${res.clips_merged} clips en ${res.elapsed_ms} ms (Clip #${res.output_clip_id})`,
        );
        await recargarClips();
        return res;
      } catch (err) {
        const mensaje = err instanceof Error ? err.message : "No se pudieron unir los clips";
        daemonStore.applyActionError(mensaje);
        return null;
      } finally {
        daemonStore.setExporting(false);
      }
    },
    [recargarClips],
  );

  useEffect(() => {
    if (!active) {
      return;
    }
    void recargarClips();
  }, [active, recargarClips]);

  return {
    clips: snapshot.clips,
    total: snapshot.clipsTotal,
    games: snapshot.clipsGames,
    quotaUsedBytes: snapshot.quotaUsedBytes,
    quotaMaxBytes: snapshot.quotaMaxBytes,
    filter,
    search,
    sort,
    isLoading,
    setFilter,
    setSearch,
    setSort,
    recargarClips,
    ejecutarAccionClip,
    ejecutarAutoPrune,
    copiarClipPortapapeles,
    unirClips,
  };
}
