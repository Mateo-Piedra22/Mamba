import { useEffect, useState } from "react";
import { ErrorBoundary } from "./components/ErrorBoundary";
import { OnboardingWizard } from "./components/OnboardingWizard";
import { ActionButton, Badge, ModalDialog } from "./components/Primitives";
import { Sidebar } from "./components/Sidebar";
import { StatusFooter } from "./components/StatusFooter";
import { Titlebar } from "./components/Titlebar";
import { WhatsNewModal } from "./components/WhatsNewModal";
import { useAudioMixer } from "./hooks/useAudioMixer";
import { useClipLibrary } from "./hooks/useClipLibrary";
import { useDaemonState } from "./hooks/useDaemonState";
import { useTrimmerStudio } from "./hooks/useTrimmerStudio";
import { useUpdater } from "./hooks/useUpdater";
import { cerrarProcesoUi, type FivemAudioMode } from "./lib/ipc";
import type { StudioSection } from "./store/daemonStore";
import { AudioView } from "./views/AudioView";
import { CaptureView } from "./views/CaptureView";
import { ChangelogsView } from "./views/ChangelogsView";
import { ClipsView } from "./views/ClipsView";
import { SettingsView } from "./views/SettingsView";
import { TrimmerView } from "./views/TrimmerView";

const SECTION_TITLES: Record<StudioSection, string> = {
  captura: "Captura | Mamba Studio",
  audio: "Audio Mixer | Mamba Studio",
  clips: "Biblioteca de Clips | Mamba Studio",
  trimmer: "Estudio Trimmer | Mamba Studio",
  ajustes: "Ajustes | Mamba Studio",
  novedades: "Novedades y Actualizador | Mamba Studio",
};

/**
 * Raíz de composición de Mamba Studio ("Obsidian & Venom" — Fase M4).
 *
 * - Proyecta exclusivamente el estado recibido por IPC desde `mamba-daemon.exe`.
 * - Cierra y destruye por completo `mamba-ui.exe` al cerrar la ventana (interceptando solo si
 *   hay una exportación activa en curso).
 * - Cero `React.useState` en loops de 60 Hz (VU meters y playhead manejados por `<canvas>` + refs).
 */
export function App({ autoPoll = true }: { autoPoll?: boolean }) {
  const [seccionActiva, setSeccionActiva] = useState<StudioSection>("captura");
  const [sidebarCollapsed, setSidebarCollapsed] = useState(false);
  const [activeClipId, setActiveClipId] = useState<number | null>(null);
  const [onboardingManualOpen, setOnboardingManualOpen] = useState(false);
  const [onboardingDismissed, setOnboardingDismissed] = useState(false);
  const [confirmCloseExportOpen, setConfirmCloseExportOpen] = useState(false);

  const daemon = useDaemonState(autoPoll);
  const conectado = daemon.connection === "connected";

  const audio = useAudioMixer(
    autoPoll && (seccionActiva === "captura" || seccionActiva === "audio" || onboardingManualOpen),
    autoPoll && (seccionActiva === "captura" || seccionActiva === "audio" || onboardingManualOpen),
  );

  const library = useClipLibrary(autoPoll && seccionActiva === "clips");
  const trimmer = useTrimmerStudio(activeClipId);
  const updater = useUpdater(autoPoll);

  const showOnboarding =
    onboardingManualOpen ||
    (Boolean(daemon.config) && !daemon.config?.onboarding_completed && !onboardingDismissed);

  const showWhatsNew =
    !showOnboarding &&
    Boolean(updater.updaterStatus?.show_whats_new_modal) &&
    Boolean(updater.updaterStatus?.whats_new_release);

  const hasUpdateAvailable =
    updater.updaterStatus?.phase === "update_available" ||
    updater.updaterStatus?.phase === "ready_to_install" ||
    updater.updaterStatus?.phase === "deferred_wait";

  useEffect(() => {
    document.title = SECTION_TITLES[seccionActiva];
  }, [seccionActiva]);

  const { toast, limpiarToast } = daemon;

  useEffect(() => {
    if (!toast) {
      return undefined;
    }
    const t = window.setTimeout(() => {
      limpiarToast();
    }, 3_500);
    return () => {
      window.clearTimeout(t);
    };
  }, [toast, limpiarToast]);

  const abrirClipEnTrimmer = (clipId: number) => {
    setActiveClipId(clipId);
    setSeccionActiva("trimmer");
  };

  const manejarSolicitudCierre = () => {
    if (daemon.isExporting) {
      setConfirmCloseExportOpen(true);
      return;
    }
    void cerrarProcesoUi();
  };

  const finalizarOnboarding = async (
    patch: Record<string, unknown>,
    fivemMode: FivemAudioMode,
  ) => {
    await daemon.actualizarConfig(patch, "Configuración inicial guardada. ¡Listo para jugar!");
    await audio.cambiarModoFivem(fivemMode);
    setOnboardingManualOpen(false);
    setOnboardingDismissed(true);
  };

  const connectionLabel = conectado
    ? "Daemon conectado"
    : daemon.connection === "connecting"
      ? "Conectando con mamba-daemon..."
      : "Sin conexión con mamba-daemon";

  return (
    <div className="flex h-full min-h-screen flex-col bg-canvas text-text-primary">
      {/* Enlace de salto WCAG 2.2 para navegación por teclado */}
      <a
        href="#contenido-principal"
        className="visually-hidden fixed top-2 left-2 z-50 rounded-lg bg-venom px-3 py-1.5 text-xs font-bold text-text-inverse"
      >
        Saltar al contenido principal
      </a>

      <Titlebar
        connected={conectado}
        connectionLabel={connectionLabel}
        status={daemon.status}
        isExporting={daemon.isExporting}
        onRequestClose={manejarSolicitudCierre}
        onToggleReplay={() => {
          void daemon.alternarReplay();
        }}
      />

      <div className="flex min-h-0 flex-1">
        <Sidebar
          activeSection={seccionActiva}
          collapsed={sidebarCollapsed}
          clipsCount={library.total}
          hasOpenClip={activeClipId !== null}
          currentVersion={updater.updaterStatus?.current_version ?? "1.0.0"}
          hasUpdateAvailable={hasUpdateAvailable}
          onSelect={setSeccionActiva}
          onToggleCollapse={() => setSidebarCollapsed((prev) => !prev)}
          onOpenOnboarding={() => setOnboardingManualOpen(true)}
        />

        <main
          id="contenido-principal"
          tabIndex={-1}
          className="flex min-h-0 min-w-0 flex-1 flex-col overflow-x-hidden overflow-y-auto p-5"
        >
          {daemon.lastError ? (
            <div
              role="alert"
              className="mamba-border-rec mb-4 flex flex-wrap items-center justify-between gap-3 rounded-xl border bg-rec-soft px-4 py-2.5 text-xs text-rec"
            >
              <span>{daemon.lastError}</span>
              <div className="flex items-center gap-2">
                <ActionButton
                  size="sm"
                  variant="secondary"
                  onClick={() => {
                    void daemon.refrescarEstado();
                  }}
                >
                  Reintentar
                </ActionButton>
                <ActionButton size="sm" variant="ghost" onClick={daemon.descartarError}>
                  Ocultar
                </ActionButton>
              </div>
            </div>
          ) : null}

          <ErrorBoundary>
            {seccionActiva === "captura" ? (
              <CaptureView
                connected={conectado}
                isBusy={daemon.isBusy}
                status={daemon.status}
                config={daemon.config}
                targets={daemon.targets}
                activeRecording={daemon.activeRecording}
                lastClip={daemon.lastClip}
                channels={audio.audioState?.channels ?? []}
                vuFramesRef={audio.vuFramesRef}
                onRefreshTargets={daemon.cargarObjetivos}
                onStartRecording={daemon.iniciarGrabacion}
                onStopRecording={daemon.detenerGrabacion}
                onToggleReplay={daemon.alternarReplay}
                onSaveReplay={async () => {
                  const saved = await daemon.guardarReplay();
                  if (saved) {
                    await library.recargarClips();
                  }
                }}
                onAddBookmark={async () => {
                  await daemon.agregarBookmark();
                }}
                onTakeScreenshot={async () => {
                  await daemon.tomarScreenshot("png");
                }}
                onUpdateConfig={daemon.actualizarConfig}
                onUpdateChannel={audio.actualizarCanal}
                onOpenAudioView={() => setSeccionActiva("audio")}
                onOpenClipInTrimmer={abrirClipEnTrimmer}
              />
            ) : null}

            {seccionActiva === "audio" ? (
              <AudioView
                audioState={audio.audioState}
                vuFramesRef={audio.vuFramesRef}
                monitorStatus={audio.monitorStatus}
                onRefreshSessions={audio.refrescarSesiones}
                onUpdateChannel={audio.actualizarCanal}
                onChangeFivemMode={audio.cambiarModoFivem}
                onToggleMicMonitor={audio.alternarMonitorMic}
              />
            ) : null}

            {seccionActiva === "clips" ? (
              <ClipsView
                clips={library.clips}
                total={library.total}
                quotaUsedBytes={library.quotaUsedBytes}
                quotaMaxBytes={library.quotaMaxBytes}
                filter={library.filter}
                search={library.search}
                sort={library.sort}
                isLoading={library.isLoading}
                isBusy={daemon.isBusy}
                onChangeFilter={library.setFilter}
                onChangeSearch={library.setSearch}
                onChangeSort={library.setSort}
                onOpenTrimmer={abrirClipEnTrimmer}
                onClipAction={async (id, action) => {
                  await library.ejecutarAccionClip(id, action);
                }}
                onCopyClip={async (path) => {
                  await library.copiarClipPortapapeles(path);
                }}
                onRunAutoPrune={async () => {
                  await library.ejecutarAutoPrune(false);
                }}
                onStitchClips={async (ids, title) => {
                  const res = await library.unirClips(ids, title);
                  if (res) {
                    abrirClipEnTrimmer(res.output_clip_id);
                  }
                }}
              />
            ) : null}

            {seccionActiva === "trimmer" ? (
              <TrimmerView
                detail={trimmer.detail}
                lastExport={trimmer.lastExport}
                isExporting={trimmer.isExporting}
                inMs={trimmer.inMs}
                outMs={trimmer.outMs}
                isPlaying={trimmer.isPlaying}
                playbackRate={trimmer.playbackRate}
                trackGains={trimmer.trackGains}
                playheadMsRef={trimmer.playheadMsRef}
                playheadLineRef={trimmer.playheadLineRef}
                timecodeDisplayRef={trimmer.timecodeDisplayRef}
                onSeek={trimmer.buscarA}
                onTogglePlay={trimmer.togglePlay}
                onSetPlaybackRate={trimmer.ajustarVelocidad}
                onMarkIn={trimmer.marcarInicio}
                onMarkOut={trimmer.marcarFin}
                onJumpBookmark={trimmer.saltarSiguienteBookmark}
                onAddBookmark={trimmer.agregarBookmarkEnPlayhead}
                onUpdateTrackRemix={trimmer.actualizarRemixPista}
                onExport={trimmer.exportarClip}
                onClipAction={async (id, action) => {
                  await library.ejecutarAccionClip(id, action);
                }}
                onBackToClips={() => setSeccionActiva("clips")}
              />
            ) : null}

            {seccionActiva === "ajustes" ? (
              <SettingsView
                config={daemon.config}
                profiles={daemon.profiles}
                storageUsage={daemon.storageUsage}
                status={daemon.status}
                lastPing={daemon.lastPing}
                lastDiagnostics={updater.lastDiagnostics}
                isBusy={daemon.isBusy}
                isExportingDiag={updater.isExportingDiag}
                onUpdateConfig={daemon.actualizarConfig}
                onSaveProfile={daemon.guardarPerfil}
                onRunAutoPrune={async () => {
                  await library.ejecutarAutoPrune(false);
                  await daemon.cargarConfiguracion();
                }}
                onTestPing={daemon.probarPing}
                onExportDiagnostics={updater.exportarDiagnostico}
                onOpenChangelogs={() => setSeccionActiva("novedades")}
                onOpenOnboarding={() => setOnboardingManualOpen(true)}
              />
            ) : null}

            {seccionActiva === "novedades" ? (
              <ChangelogsView
                updaterStatus={updater.updaterStatus}
                isUpdating={updater.isUpdating}
                onCheckUpdates={updater.buscarActualizaciones}
                onDownloadUpdate={updater.descargarActualizacion}
                onInstallUpdate={updater.instalarActualizacion}
                onChangeChannel={async (channel) => {
                  await daemon.actualizarConfig(
                    { updater: { channel } },
                    `Canal cambiado a ${channel === "beta" ? "Beta" : "Estable"}`,
                  );
                  await updater.refrescarUpdater();
                }}
              />
            ) : null}
          </ErrorBoundary>
        </main>
      </div>

      <StatusFooter status={daemon.status} connected={conectado} />

      {/* Región viva centralizada para toasts no intrusivos */}
      <div
        aria-live="polite"
        aria-atomic="true"
        className="pointer-events-none fixed right-5 bottom-12 z-40"
      >
        {daemon.toast ? (
          <div className="mamba-card-shadow pointer-events-auto rounded-xl bg-surface p-1">
            <Badge tone={daemon.toast.tone}>{daemon.toast.message}</Badge>
          </div>
        ) : null}
      </div>

      {/* Onboarding de 30 segundos en 3 pasos */}
      <OnboardingWizard
        open={showOnboarding}
        config={daemon.config}
        targets={daemon.targets}
        detectedEncoder={daemon.status?.encoder}
        vuFramesRef={audio.vuFramesRef}
        onFinish={finalizarOnboarding}
        onDismiss={() => {
          setOnboardingManualOpen(false);
          setOnboardingDismissed(true);
        }}
      />

      {/* Modal automático "Qué hay de nuevo" tras actualizar */}
      <WhatsNewModal
        open={showWhatsNew}
        release={updater.updaterStatus?.whats_new_release ?? null}
        onDismiss={updater.descartarWhatsNew}
        onOpenFullChangelogs={() => setSeccionActiva("novedades")}
      />

      {/* Confirmación de cierre SOLO cuando hay una exportación activa */}
      <ModalDialog
        open={confirmCloseExportOpen}
        title="Hay una exportación en curso"
        subtitle="Si cerrás Mamba Studio ahora se interrumpirá el progreso visible"
        onClose={() => setConfirmCloseExportOpen(false)}
        footer={
          <>
            <ActionButton
              variant="secondary"
              autoFocus
              onClick={() => setConfirmCloseExportOpen(false)}
            >
              Seguir esperando
            </ActionButton>
            <ActionButton
              variant="danger"
              onClick={() => {
                setConfirmCloseExportOpen(false);
                void cerrarProcesoUi();
              }}
            >
              Cerrar de todos modos
            </ActionButton>
          </>
        }
      >
        <p className="text-sm text-text-secondary">
          Normalmente cerrar la ventana destruye <code className="text-text-primary">mamba-ui.exe</code> al instante para liberar el 100 % de RAM de WebView2. ¿Querés cerrar ahora o esperar a que finalice la exportación?
        </p>
      </ModalDialog>
    </div>
  );
}

export default App;
