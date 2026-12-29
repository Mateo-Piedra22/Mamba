import { expect, test, type Page } from "@playwright/test";

/**
 * Inyecta un puente IPC determinista que simula `mamba-daemon.exe` y `exit_app`
 * para validar todos los flujos críticos de Studio UI, accesibilidad, atajos de teclado
 * y cierre limpio de `mamba-ui.exe` en un navegador Chromium real.
 */
async function inyectarDaemonMock(
  page: Page,
  opts: { onboardingCompleted?: boolean; clipCount?: number; slowExport?: boolean } = {},
) {
  await page.addInitScript(({ onboardingCompleted, clipCount, slowExport }) => {
    const win = window as unknown as {
      __MAMBA_TEST_BRIDGE__?: unknown;
      __MAMBA_E2E_STATE__?: {
        exited: boolean;
        lastExportParams: unknown;
        fivemMode: string;
        pruned: boolean;
      };
    };

    const state = {
      exited: false,
      lastExportParams: null as unknown,
      fivemMode: "pro_split",
      pruned: false,
    };
    win.__MAMBA_E2E_STATE__ = state;

    const totalClips = clipCount ?? 120;
    const clips = Array.from({ length: totalClips }, (_, idx) => ({
      id: idx + 1,
      profile_id: idx % 2 === 0 ? 1 : null,
      game_name: idx % 2 === 0 ? "FiveM" : "Valorant",
      file_path: `C:\\Videos\\Mamba\\Mamba_Clip_${idx + 1}.mp4`,
      capture_kind: idx % 3 === 0 ? "recording" : "replay",
      duration_ms: 90_000,
      size_bytes: 84_000_000,
      is_favorite: idx === 0,
      created_at: "2026-12-29T12:00:00Z",
      width: 1920,
      height: 1080,
      fps: 60,
      codec: "h264",
      thumbnail_path: null,
      thumbnail_data_url: null,
      bookmark_count: idx === 0 ? 2 : 0,
      audio_tracks_count: 5,
    }));

    const configData = {
      config: {
        schema_version: 1,
        video: {
          width: 1920,
          height: 1080,
          fps: 60,
          codec: "h264",
          rate_control: "cqp",
          cqp_level: 20,
          bitrate_kbps: 20_000,
          gop_secs: 2,
          stretch_4_3_to_16_9: false,
          hdr_to_sdr: true,
          capture_cursor: true,
        },
        replay: {
          enabled_on_startup: true,
          duration_secs: 120,
          storage_mode: "ram",
          prepend_on_record: true,
        },
        audio: {
          fivem_mode: "pro_split",
          codec: "aac_lc",
          track_bitrate_kbps: 192,
          active_tracks: 4,
          mic_rnnoise_enabled: true,
        },
        hotkeys: {
          save_replay: "F8",
          toggle_recording: "Alt+F9",
          add_bookmark: "F7",
          screenshot: "F11",
          open_studio: "Alt+M",
          push_to_talk: "Mouse4",
        },
        storage: {
          recordings_dir: "C:\\Videos\\Mamba",
          max_quota_gb: 50,
          max_age_days: 30,
        },
        hud: {
          enabled: true,
          opacity_pct: 85,
          sound_feedback: true,
          sound_volume_pct: 60,
          corner: "top_right",
          offset_x: 20,
          offset_y: 20,
          scale: "medium",
          auto_hide_when_armed: false,
        },
        watcher: {
          auto_switch_profiles: true,
          privacy_pause_on_alt_tab: true,
          poll_interval_ms: 500,
        },
        updater: { channel: "stable", auto_check: true },
        onboarding_completed: onboardingCompleted ?? true,
      },
      profiles: [
        {
          id: 1,
          name: "FiveM",
          exe_pattern: "FiveM_*GTAProcess.exe",
          video_codec: "h264",
          cqp_level: 20,
          fivem_mode: "pro_split",
          replay_duration_secs: 120,
        },
      ],
      storage_usage: {
        recordings_dir: "C:\\Videos\\Mamba",
        used_bytes: 18_400_000_000,
        quota_bytes: 50_000_000_000,
        total_clips: totalClips,
        protected_clips: 1,
      },
      data_dir: "C:\\Users\\Test\\AppData\\Local\\Mamba",
    };

    const audioChannels = [
      {
        channel_id: "fivem-game",
        display_name: "FiveM (Juego + Voz RP)",
        volume_db: 0,
        muted: false,
        tracks: [1, 2],
        mode: "include_tree",
      },
      {
        channel_id: "fivem-nui",
        display_name: "FiveM (NUI / Radios)",
        volume_db: -2,
        muted: false,
        tracks: [1, 3],
        mode: "include_tree",
      },
      {
        channel_id: "mic",
        display_name: "Micrófono",
        volume_db: 0,
        muted: false,
        tracks: [1, 4],
        mode: "microphone",
      },
      {
        channel_id: "discord",
        display_name: "Discord",
        volume_db: -1,
        muted: false,
        tracks: [1, 5],
        mode: "include_tree",
      },
    ];

    win.__MAMBA_TEST_BRIDGE__ = {
      ipcCall: async (req: { id: number; method: string; params: Record<string, unknown> }) => {
        switch (req.method) {
          case "daemon.status":
            return {
              id: req.id,
              ok: true,
              result: {
                mode: "replay_armed",
                tray_state: "replay",
                active_game: "FiveM",
                encoder: "NVIDIA NVENC H.264",
                ram_mb: 13.8,
                cpu_pct: 0.25,
                gpu_enc_pct: 3.1,
                dropped_frames: 0,
                replay_fill_sec: 95,
                disk_free_gb: 280.0,
                daemon_pid: 8120,
                pipe_name: "\\\\.\\pipe\\mamba-control-v1-e2e",
                vu_shm_name: "Local\\MambaVuShmV1-e2e",
                uptime_ms: 120_000,
              },
            };
          case "daemon.ping":
            return {
              id: req.id,
              ok: true,
              result: {
                pong: true,
                protocol_version: 1,
                daemon_version: "0.1.0",
                daemon_pid: 8120,
                uptime_ms: 120_000,
              },
            };
          case "config.get":
            return { id: req.id, ok: true, result: configData };
          case "config.update":
            configData.config.onboarding_completed = true;
            return { id: req.id, ok: true, result: { applied: true, restart_pipeline: false } };
          case "capture.list_targets":
            return {
              id: req.id,
              ok: true,
              result: {
                monitors: [
                  {
                    id: "monitor:0",
                    kind: "monitor",
                    title: "Monitor 1 (1920x1080 · Principal)",
                    exe_name: null,
                    width: 1920,
                    height: 1080,
                    is_primary: true,
                    handle_raw: 1,
                  },
                ],
                windows: [
                  {
                    id: "window:101",
                    kind: "window",
                    title: "FiveM® by Cfx.re",
                    exe_name: "FiveM_b3095_GTAProcess.exe",
                    width: 1920,
                    height: 1080,
                    is_primary: false,
                    handle_raw: 101,
                  },
                ],
                encoders: [
                  {
                    vendor: "nvidia_nvenc",
                    name: "NVIDIA NVENC H.264",
                    codec: "h264",
                    supports_hardware: true,
                    adapter_luid: null,
                  },
                ],
              },
            };
          case "audio.list_sessions":
            return {
              id: req.id,
              ok: true,
              result: {
                sessions: [
                  {
                    pid: 14820,
                    parent_pid: 1000,
                    exe_name: "FiveM_b3095_GTAProcess.exe",
                    exe_path: null,
                    display_name: "FiveM Juego",
                    icon_b64: null,
                    is_emitting_audio: true,
                    peak_level: 0.78,
                    matched_family: "fivem",
                    matched_group: "game",
                    is_internal_excluded: false,
                  },
                  {
                    pid: 19204,
                    parent_pid: 14820,
                    exe_name: "FiveM_b3095_ChromeBrowser.exe",
                    exe_path: null,
                    display_name: "FiveM NUI",
                    icon_b64: null,
                    is_emitting_audio: true,
                    peak_level: 0.51,
                    matched_family: "fivem",
                    matched_group: "nui",
                    is_internal_excluded: false,
                  },
                ],
                fivem_mode: state.fivemMode,
                process_loopback_supported: true,
                channels: audioChannels,
                warnings: [],
              },
            };
          case "audio.set_fivem_mode":
            state.fivemMode = String(req.params.mode ?? "pro_split");
            return {
              id: req.id,
              ok: true,
              result: { ok: true, mode: state.fivemMode, channels: audioChannels },
            };
          case "audio.vu_snapshot":
            return {
              id: req.id,
              ok: true,
              result: {
                sequence: 42,
                shm_name: "Local\\MambaVuShmV1-e2e",
                channels: audioChannels.map((c) => ({
                  channel_id: c.channel_id,
                  rms_left: 0.45,
                  rms_right: 0.48,
                  peak_left: 0.72,
                  peak_right: 0.7,
                  clipped: false,
                  active_pids: 1,
                })),
              },
            };
          case "audio.test_monitor":
            return {
              id: req.id,
              ok: true,
              result: { active: true, remaining_secs: 5, gain_reduction_db: -4.2 },
            };
          case "library.list_clips": {
            const filter = String(req.params.filter ?? "all");
            const filtered = clips.filter((c) => {
              if (filter === "favorites") return c.is_favorite;
              if (filter === "fivem") return c.game_name === "FiveM";
              return true;
            });
            return {
              id: req.id,
              ok: true,
              result: {
                items: filtered,
                total: filtered.length,
                quota_used_bytes: 18_400_000_000,
                quota_max_bytes: 50_000_000_000,
                games: ["FiveM", "Valorant"],
              },
            };
          }
          case "library.get_clip_detail":
            return {
              id: req.id,
              ok: true,
              result: {
                clip: clips[0],
                bookmarks: [
                  { id: 1, clip_id: 1, timestamp_ms: 15_000, label: "Persecución" },
                  { id: 2, clip_id: 1, timestamp_ms: 60_000, label: "Remate" },
                ],
                audio_tracks: [
                  { track_index: 1, name: "Track 1 — Master Mix", codec: "mp4a", enabled: true, is_master: true },
                  { track_index: 2, name: "Track 2 — FiveM", codec: "mp4a", enabled: true, is_master: false },
                  { track_index: 5, name: "Track 5 — Discord", codec: "mp4a", enabled: true, is_master: false },
                ],
                waveforms: [
                  { track_index: 1, label: "Track 1 — Master Mix", peaks: [0.2, 0.8, 0.6, 0.5, 0.9, 0.4] },
                  { track_index: 2, label: "Track 2 — FiveM", peaks: [0.4, 0.7, 0.5, 0.8, 0.6, 0.3] },
                  { track_index: 5, label: "Track 5 — Discord", peaks: [0.1, 0.9, 0.2, 0.1, 0.7, 0.2] },
                ],
                file_exists: true,
              },
            };
          case "library.run_prune":
            state.pruned = true;
            return {
              id: req.id,
              ok: true,
              result: {
                pruned_count: 2,
                freed_bytes: 168_000_000,
                protected_skipped: 1,
                storage_usage: configData.storage_usage,
              },
            };
          case "studio.export_clip":
            state.lastExportParams = req.params;
            if (slowExport) {
              await new Promise((resolve) => setTimeout(resolve, 2_500));
            }
            return {
              id: req.id,
              ok: true,
              result: {
                job_id: "exp_e2e_1",
                output_clip_id: 999,
                output_path: "C:\\Videos\\Mamba\\Exports\\Mamba_Discord_10MB.mp4",
                mode: req.params.mode ?? "discord_target",
                duration_ms: 90_000,
                size_bytes: 9_650_000,
                elapsed_ms: 180,
                target_video_kbps: 743,
                copied_to_clipboard: Boolean(req.params.copy_clipboard),
                audio_remixed: true,
              },
            };
          case "updater.status":
            return {
              id: req.id,
              ok: true,
              result: {
                phase: "ready_to_install",
                current_version: "1.0.0-rc1",
                channel: "stable",
                mode: "notify",
                downloaded_bytes: 9_800_000,
                total_bytes: 9_800_000,
                speed_mbps: 24.5,
                sha256_verified: true,
                ed25519_verified: true,
                can_apply_now: false,
                deferred_reason:
                  "Juego activo detectado (FiveM). La actualización se aplicará al cerrar el juego.",
                pending_release: {
                  version: "1.0.0",
                  channel: "stable",
                  pub_date: "2026-12-29T18:00:00Z",
                  min_os_build: 19041,
                  headline: "Mamba v1.0.0 Estable",
                  highlights: ["Auto-Updater Ed25519 y Changelogs In-App"],
                  sections: [
                    {
                      category: "perf",
                      label: "Rendimiento",
                      items: [
                        {
                          title: "Instalador NSIS compacto",
                          detail: "Por debajo del presupuesto de 15 MB.",
                          metric_badge: "< 15 MB",
                        },
                      ],
                    },
                  ],
                  platforms: {
                    "windows-x86_64": {
                      url: "https://github.com/Mateo-Piedra22/Mamba/releases/download/v1.0.0/Mamba-Setup-1.0.0-x64.exe",
                      sha256: "b".repeat(64),
                      signature: "ZmFrZV9zaWc=",
                      size_bytes: 9_800_000,
                    },
                  },
                },
                history: [],
                show_whats_new_modal: false,
              },
            };
          case "diagnostics.export_bundle":
            return {
              id: req.id,
              ok: true,
              result: {
                zip_path:
                  "C:\\Users\\Test\\AppData\\Local\\Mamba\\diagnostics\\Mamba-Diagnostico-E2E.zip",
                size_bytes: 32_768,
                files_included: ["sistema.json", "config_sanitizado.toml", "LEEME.txt"],
                sanitized: true,
              },
            };
          default:
            return { id: req.id, ok: true, result: { ok: true } };
        }
      },
      exitApp: async () => {
        state.exited = true;
      },
    };
  }, opts);
}

test.describe("Mamba Studio E2E (Fase M4)", () => {
  test("completa Onboarding 3 pasos, navega las 5 vistas, recorta para Discord y cierra limpio", async ({
    page,
  }) => {
    const erroresConsola: string[] = [];
    page.on("pageerror", (err) => erroresConsola.push(err.message));

    await inyectarDaemonMock(page, { onboardingCompleted: false, clipCount: 120 });
    await page.goto("/");

    // 1. Onboarding 30 s en 3 pasos
    await expect(
      page.getByRole("heading", { name: "Configuración Rápida de Mamba (30 segundos)" }),
    ).toBeVisible();
    await page.getByRole("button", { name: "Siguiente paso" }).click();
    await expect(page.getByText("Prueba de Micrófono en Vivo (VU)")).toBeVisible();
    await page.getByRole("button", { name: "Siguiente paso" }).click();
    await page.getByRole("button", { name: "¡Listo para jugar!" }).click();

    // 2. Vista 1 (Captura) + Sidebar colapsable + Telemetría Footer
    await expect(page.getByRole("heading", { name: "Control Rápido y Captura Zero-Copy" })).toBeVisible();
    await expect(page.locator("footer")).toContainText("13.8 MB");
    await page.getByRole("button", { name: "Colapsar barra lateral" }).click();
    await page.getByRole("button", { name: "Expandir barra lateral" }).click();

    // 3. Vista 2 (Audio): FiveM Smart Group + VU <canvas> + Monitor 5s
    await page.getByRole("button", { name: /^Audio/i }).click();
    await expect(page.getByText("GTAProcess PID 14820")).toBeVisible();
    await expect(page.locator("canvas").first()).toBeVisible();
    await page.getByRole("button", { name: "Unificado" }).click();
    await page.getByRole("button", { name: "Escuchar Monitor (Prueba 5s)" }).click();

    // 4. Vista 3 (Clips): Grilla virtualizada con 120 clips (renderiza solo ventana visible)
    await page.getByRole("button", { name: /^Clips/i }).click();
    await expect(page.getByRole("heading", { name: "Biblioteca de Clips (120)" })).toBeVisible();
    const renderedCards = await page.locator("article").count();
    expect(renderedCards).toBeGreaterThan(0);
    expect(renderedCards).toBeLessThan(60);

    // 5. Vista 4 (Trimmer): atajos de teclado + Remix mute Discord + 1-Click Discord 10 MB + Copiar
    await page.locator("article").first().getByRole("button", { name: /Recortar/i }).click();
    await expect(
      page.getByText("Línea de Tiempo Multi-Pista y Remix de Audio Post-Grabación"),
    ).toBeVisible();

    await page.keyboard.press("Space");
    await expect(page.getByText(/Reproduciendo 1x/i)).toBeVisible();
    await page.keyboard.press("k");
    await expect(page.getByText("Pausado")).toBeVisible();
    await page.keyboard.press("b");

    // Mutear pista 5 (Discord) en Remix y exportar a Discord 10 MB con CF_HDROP
    await page.getByRole("button", { name: /Mutear pista Track 5/i }).click();
    await page.getByRole("button", { name: /Para Discord \(10 MB\) \+ Copiar/i }).click();
    await expect(page.getByText(/En portapapeles ✓/i)).toBeVisible();

    // 6. Vista 5 (Ajustes): Impacto Estimado SSOT + Diagnóstico (.zip)
    await page.getByRole("button", { name: /^Ajustes/i }).click();
    await expect(page.getByText("Impacto Estimado en tu PC")).toBeVisible();
    await expect(page.getByText("~9.35 GB/h")).toBeVisible();
    await page.getByRole("tab", { name: "Diagnóstico" }).click();
    await page.getByRole("button", { name: "Exportar Paquete de Diagnóstico (.zip)" }).click();
    await expect(page.getByText(/Mamba-Diagnostico-E2E\.zip/i)).toBeVisible();

    // 7. Vista 6 (Novedades): Changelogs editorial + Firma Ed25519 + diferimiento FiveM
    await page.getByRole("button", { name: /^Novedades/i }).click();
    await expect(page.getByRole("heading", { name: "Novedades y Actualizador" })).toBeVisible();
    await expect(page.getByText("Firma Ed25519 verificada ✓", { exact: true })).toBeVisible();
    await expect(
      page.getByRole("button", { name: "Instalar al terminar grabación" }),
    ).toBeVisible();

    // 8. Cierre limpio de mamba-ui.exe (0 MB WebView2)
    await page.getByRole("button", { name: "Cerrar Mamba Studio" }).click();
    const exited = await page.evaluate(
      () =>
        (window as unknown as { __MAMBA_E2E_STATE__?: { exited: boolean } }).__MAMBA_E2E_STATE__
          ?.exited,
    );
    expect(exited).toBe(true);
    expect(erroresConsola).toEqual([]);
  });

  test("cumple landmarks semánticos, navegación por teclado y diálogo protector durante exportación", async ({
    page,
  }) => {
    await inyectarDaemonMock(page, { onboardingCompleted: true, clipCount: 4, slowExport: true });
    await page.goto("/");

    // Landmarks WCAG 2.2 AA+ obligatorios
    await expect(page.locator("header").first()).toBeVisible();
    await expect(page.locator("nav[aria-label='Principal']")).toBeVisible();
    await expect(page.locator("main#contenido-principal")).toBeVisible();
    await expect(page.locator("footer").first()).toBeVisible();

    // Skip link alcanzable con el primer Tab
    await page.keyboard.press("Tab");
    const activeText = await page.evaluate(() => document.activeElement?.textContent?.trim());
    expect(activeText).toBe("Saltar al contenido principal");

    // Verificar diálogo protector al intentar cerrar durante una exportación activa
    await page.getByRole("button", { name: /^Clips/i }).click();
    await page.locator("article").first().getByRole("button", { name: /Recortar/i }).click();
    await page.getByRole("button", { name: /Para Discord \(10 MB\) \+ Copiar/i }).click();
    await page.getByRole("button", { name: "Cerrar Mamba Studio" }).click();

    await expect(page.getByText("Hay una exportación en curso")).toBeVisible();
    await page.getByRole("button", { name: "Seguir esperando" }).click();
    await expect(page.getByText("Hay una exportación en curso")).not.toBeVisible();
  });
});
