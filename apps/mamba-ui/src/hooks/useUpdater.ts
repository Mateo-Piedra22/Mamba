/**
 * Domain Hook para Auto-Updater Ed25519, Changelogs estructurados offline
 * y Exportación de Paquete de Diagnóstico `.zip` sanitizado.
 */

import { useCallback, useEffect, useState, useSyncExternalStore } from "react";
import {
  invocarDaemon,
  type DismissWhatsNewResult,
  type ExportDiagnosticsResult,
  type UpdateChannel,
  type UpdaterCheckResult,
  type UpdaterDownloadResult,
  type UpdaterInstallResult,
  type UpdaterStatusResult,
} from "../lib/ipc";
import { daemonStore } from "../store/daemonStore";

export interface UseUpdaterResult {
  updaterStatus: UpdaterStatusResult | null;
  lastDiagnostics: ExportDiagnosticsResult | null;
  isUpdating: boolean;
  isExportingDiag: boolean;
  refrescarUpdater: () => Promise<void>;
  buscarActualizaciones: (channel?: UpdateChannel, force?: boolean) => Promise<void>;
  descargarActualizacion: () => Promise<void>;
  instalarActualizacion: (deferUntilIdle: boolean) => Promise<void>;
  descartarWhatsNew: (version: string, disableFuture: boolean) => Promise<void>;
  exportarDiagnostico: (sanitizeUserPaths: boolean) => Promise<ExportDiagnosticsResult | null>;
}

/**
 * Conecta la Vista 6 (Changelogs), el modal "Qué hay de nuevo" y Ajustes → Diagnóstico
 * con el motor `mamba-updater` que reside en `mamba-daemon`.
 */
export function useUpdater(autoLoad = true): UseUpdaterResult {
  const snapshot = useSyncExternalStore(daemonStore.subscribe, daemonStore.getSnapshot);
  const [isUpdating, setIsUpdating] = useState(false);
  const [isExportingDiag, setIsExportingDiag] = useState(false);

  const refrescarUpdater = useCallback(async () => {
    try {
      const status = await invocarDaemon<UpdaterStatusResult>("updater.status");
      daemonStore.applyUpdaterStatus(status);
    } catch {
      // El error de conexión general ya es gestionado por useDaemonState
    }
  }, []);

  const buscarActualizaciones = useCallback(async (channel?: UpdateChannel, force = true) => {
    setIsUpdating(true);
    try {
      const res = await invocarDaemon<UpdaterCheckResult>("updater.check", {
        channel,
        force,
      });
      daemonStore.applyUpdaterStatus(res.status);
      if (res.update_available && res.release) {
        daemonStore.showToast(
          "info",
          `Nueva versión disponible: v${res.release.version} (${res.release.headline})`,
        );
      } else {
        daemonStore.showToast("venom", `Mamba v${res.current_version} ya está actualizada`);
      }
    } catch (err) {
      const mensaje =
        err instanceof Error ? err.message : "No se pudo consultar actualizaciones en GitHub";
      daemonStore.applyActionError(mensaje);
    } finally {
      setIsUpdating(false);
    }
  }, []);

  const descargarActualizacion = useCallback(async () => {
    setIsUpdating(true);
    try {
      const res = await invocarDaemon<UpdaterDownloadResult>("updater.download", {});
      daemonStore.applyUpdaterStatus(res.status);
      daemonStore.showToast(
        "venom",
        "Instalador descargado y verificado (SHA-256 + Ed25519 ✓)",
      );
    } catch (err) {
      const mensaje =
        err instanceof Error
          ? err.message
          : "Falló la descarga o verificación criptográfica Ed25519";
      daemonStore.applyActionError(mensaje);
      await refrescarUpdater();
    } finally {
      setIsUpdating(false);
    }
  }, [refrescarUpdater]);

  const instalarActualizacion = useCallback(async (deferUntilIdle: boolean) => {
    setIsUpdating(true);
    try {
      const res = await invocarDaemon<UpdaterInstallResult>("updater.install", {
        defer_until_idle: deferUntilIdle,
      });
      daemonStore.applyUpdaterStatus(res.status);
      daemonStore.showToast(res.deferred ? "warn" : "venom", res.message);
    } catch (err) {
      const mensaje =
        err instanceof Error ? err.message : "No se pudo aplicar la actualización";
      daemonStore.applyActionError(mensaje);
    } finally {
      setIsUpdating(false);
    }
  }, []);

  const descartarWhatsNew = useCallback(
    async (version: string, disableFuture: boolean) => {
      try {
        await invocarDaemon<DismissWhatsNewResult>("updater.dismiss_whats_new", {
          version,
          disable_future: disableFuture,
        });
        await refrescarUpdater();
      } catch (err) {
        const mensaje =
          err instanceof Error ? err.message : "No se pudo guardar la preferencia de novedades";
        daemonStore.applyActionError(mensaje);
      }
    },
    [refrescarUpdater],
  );

  const exportarDiagnostico = useCallback(
    async (sanitizeUserPaths: boolean): Promise<ExportDiagnosticsResult | null> => {
      setIsExportingDiag(true);
      try {
        const res = await invocarDaemon<ExportDiagnosticsResult>("diagnostics.export_bundle", {
          sanitize_user_paths: sanitizeUserPaths,
        });
        daemonStore.applyDiagnostics(res);
        daemonStore.showToast(
          "venom",
          `Paquete de diagnóstico exportado (${res.files_included.length} archivos)`,
        );
        return res;
      } catch (err) {
        const mensaje =
          err instanceof Error ? err.message : "No se pudo exportar el paquete de diagnóstico";
        daemonStore.applyActionError(mensaje);
        return null;
      } finally {
        setIsExportingDiag(false);
      }
    },
    [],
  );

  useEffect(() => {
    if (!autoLoad) {
      return;
    }
    void refrescarUpdater();
  }, [autoLoad, refrescarUpdater]);

  return {
    updaterStatus: snapshot.updaterStatus,
    lastDiagnostics: snapshot.lastDiagnostics,
    isUpdating,
    isExportingDiag,
    refrescarUpdater,
    buscarActualizaciones,
    descargarActualizacion,
    instalarActualizacion,
    descartarWhatsNew,
    exportarDiagnostico,
  };
}
