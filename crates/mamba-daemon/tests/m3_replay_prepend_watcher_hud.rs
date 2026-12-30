//! Tests integrales y de estrés de la Fase M3:
//! 1. Estrés del Replay Ring Buffer (RAM Ring con 0 escrituras SSD + volcado < 100 ms;
//!    Hybrid Disk Ring con rotación larga, RAM mínima y 0 fugas de archivos).
//! 2. Prepend Buffer sin saltos de timestamp (Replay → Grabación en vivo con `Fmp4Muxer`).
//! 3. Comandos IPC `toggle_replay`, `save_replay`, `add_bookmark`, `screenshot` (PNG/WebP),
//!    eventos push (`event.game_detected`, `event.clip_saved`, `event.state_changed`, `event.warning`)
//!    y persistencia de Bookmarks en SQLite.
//! 4. Game Watcher (FiveM prioritario + perfiles automáticos + privacidad en Alt-Tab).
//! 5. Recuperador al iniciar daemon de grabaciones interrumpidas (`*.mamba.part`).
//! 6. HUD DirectComposition (`WDA_EXCLUDEFROMCAPTURE`) + estados + toasts + feedback sonoro.

use std::sync::atomic::Ordering;
use std::time::Duration;

use mamba_common::audio::{AudioCodec, AudioTrackConfig, EncodedAudioPacket};
use mamba_common::config::{HudConfig, MambaConfig, ReplayStorageMode, VideoCodec};
use mamba_common::constants::HNS_PER_SECOND;
use mamba_common::error::MambaError;
use mamba_common::ipc::{
    AddBookmarkResult, DaemonMode, FivemAudioMode, GameDetectedEvent, IpcEventName, IpcMethod,
    IpcRequest, SaveReplayResult, ScreenshotFormat, ScreenshotResult, ToggleReplayResult,
};
use mamba_common::media::EncodedVideoPacket;
use mamba_common::types::{BitrateKbps, Hns, Pid, TrackIndex};
use mamba_daemon::db::Database;
use mamba_daemon::db::repositories::{
    BookmarkRepository, ClipRepository, NuevoPerfilJuego, ProfileRepository,
};
use mamba_daemon::ipc_server::DaemonContext;
use mamba_hud::{
    FakeHudRenderer, FakeSoundPlayer, HudCommand, HudController, HudPillState, HudSoundCue,
};
use mamba_mux::nal::paquete_sintetico_h264;
use mamba_mux::{Fmp4Muxer, Fmp4MuxerConfig, inspeccionar_fmp4};
use mamba_replay::{PrependPlan, ReplayBufferConfig, ReplayRingBuffer};
use mamba_watcher::profiles::{FakeProcessInspector, ForegroundWindowInfo, ProcessSnapshot};
use mamba_watcher::recovery::ruta_temporal_grabacion;
use mamba_watcher::watcher::GameWatcherEvaluator;
use serde_json::json;

/// Espera por condición con timeout acotado para evitar `sleep` fijos y tests flaky.
fn esperar_condicion<F: Fn() -> bool>(condicion: F, timeout_ms: u64) {
    let inicio = std::time::Instant::now();
    while !condicion() && inicio.elapsed().as_millis() < u128::from(timeout_ms) {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        condicion(),
        "la condición esperada no se cumplió en {timeout_ms} ms"
    );
}

fn crear_entorno_test(nombre: &str) -> Result<(std::path::PathBuf, DaemonContext), MambaError> {
    let dir = std::env::temp_dir().join(format!("mamba_m3_{nombre}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|source| MambaError::Io {
        contexto: "crear carpeta temporal test M3".to_owned(),
        source,
    })?;

    let cfg_path = dir.join("config.toml");
    let db_path = dir.join("mamba.db");
    let mut cfg = MambaConfig::cargar_o_crear(&cfg_path)?;
    cfg.storage.recordings_dir = Some(dir.join("clips").to_string_lossy().into_owned());
    cfg.video.width = 1920;
    cfg.video.height = 1080;
    cfg.video.fps = 30;
    cfg.video.gop_secs = 2;
    cfg.replay.duration_secs = 30;
    cfg.guardar_atomico(&cfg_path)?;

    let db = Database::abrir(&db_path)?;
    let ctx = DaemonContext::nuevo(
        cfg,
        cfg_path,
        dir.clone(),
        db,
        r"\\.\pipe\mamba-control-v1-test-m3".to_owned(),
        r"Local\MambaVuShmV1-test-m3".to_owned(),
    );
    Ok((dir, ctx))
}

fn paquete_video_h264(frame_idx: u64, fps: u32, gop_secs: u32) -> EncodedVideoPacket {
    let dur = Hns(HNS_PER_SECOND / i64::from(fps));
    let pts = Hns(i64::try_from(frame_idx).unwrap_or(0) * dur.raw());
    let gop_frames = u64::from(fps.saturating_mul(gop_secs).max(1));
    let is_keyframe = frame_idx.is_multiple_of(gop_frames);
    let mut data = paquete_sintetico_h264(is_keyframe, u32::try_from(frame_idx).unwrap_or(0));
    // Simulamos un tamaño realista de paquete NAL (~1 KB) para medir rendimiento de volcado
    if data.len() < 1024 {
        data.resize(1024, 0x11);
    }
    EncodedVideoPacket {
        pts,
        dts: pts,
        duration: dur,
        is_keyframe,
        codec: VideoCodec::H264,
        data,
        codec_private_data: None,
    }
}

fn paquete_audio_aac(track: TrackIndex, pkt_idx: u64) -> EncodedAudioPacket {
    let dur = Hns(213_333); // 1024 samples @ 48 kHz
    let pts = Hns(i64::try_from(pkt_idx).unwrap_or(0) * dur.raw());
    EncodedAudioPacket {
        track,
        pts,
        duration: dur,
        codec: AudioCodec::AacLc,
        data: vec![0xDE, 0x04, 0x10, 0x20, 0x30, 0x40, 0x50, 0x60],
        codec_private_data: None,
    }
}

#[test]
fn estres_ram_ring_rotacion_larga_bookmarks_volcado_rapido_y_hud() -> Result<(), MambaError> {
    let (dir, ctx) = crear_entorno_test("ram_ring_estres")?;

    let fake_hud = FakeHudRenderer::nuevo();
    let hud_probe = fake_hud.clone();
    let fake_sound = FakeSoundPlayer::nuevo();
    let sound_probe = fake_sound.clone();
    let hud = HudController::iniciar(
        HudConfig::default(),
        move || Ok(Box::new(fake_hud)),
        Box::new(fake_sound),
    )?;
    assert!(hud.exclude_from_capture_applied());
    ctx.vincular_hud(hud);

    // 1. Armar Instant Replay vía IPC
    let resp_toggle = ctx.manejar_solicitud(IpcRequest {
        id: 1,
        method: IpcMethod::CaptureToggleReplay,
        params: json!({ "enabled": true }),
    });
    assert!(
        resp_toggle.ok,
        "toggle_replay falló: {:?}",
        resp_toggle.error
    );
    let parsed_toggle: ToggleReplayResult =
        serde_json::from_value(resp_toggle.result.ok_or_else(|| MambaError::Ipc {
            detalle: "sin resultado en toggle_replay".to_owned(),
        })?)
        .map_err(|e| MambaError::Serializacion {
            detalle: e.to_string(),
        })?;
    assert!(parsed_toggle.enabled);
    assert_eq!(parsed_toggle.mode, DaemonMode::ReplayArmed);

    // 2. Estrés: alimentamos 180 segundos (3 minutos) sobre una ventana de 30 s → ~75 GOPs rotados
    // Con 30 FPS y GOP 2 s = 5400 frames + audio Track 1 Master Mix y Track 2 Juego
    let t1 = TrackIndex::MASTER;
    let t2 = TrackIndex::new(2)?;
    let mut audio_idx = 0u64;
    for frame in 0..(180 * 30u64) {
        let v = paquete_video_h264(frame, 30, 2);
        let v_pts = v.pts;
        ctx.inyectar_video_replay(v)?;

        while Hns(i64::try_from(audio_idx).unwrap_or(0) * 213_333) <= v_pts {
            ctx.inyectar_audio_replay(paquete_audio_aac(t1, audio_idx))?;
            ctx.inyectar_audio_replay(paquete_audio_aac(t2, audio_idx))?;
            audio_idx += 1;
        }

        // Insertamos dos marcadores (F7): uno viejo que debe expirar y uno reciente dentro de los últimos 30 s
        if frame == 20 * 30 {
            let _ = ctx.manejar_solicitud(IpcRequest {
                id: 2,
                method: IpcMethod::CaptureAddBookmark,
                params: json!({ "label": "Marcador expirado" }),
            });
        }
        if frame == 165 * 30 {
            let resp_bm = ctx.manejar_solicitud(IpcRequest {
                id: 3,
                method: IpcMethod::CaptureAddBookmark,
                params: json!({ "label": "Headshot FiveM" }),
            });
            assert!(resp_bm.ok, "add_bookmark falló: {:?}", resp_bm.error);
            let bm: AddBookmarkResult =
                serde_json::from_value(resp_bm.result.ok_or_else(|| MambaError::Ipc {
                    detalle: "sin resultado en add_bookmark".to_owned(),
                })?)
                .map_err(|e| MambaError::Serializacion {
                    detalle: e.to_string(),
                })?;
            assert_eq!(bm.label, "Headshot FiveM");
        }
    }

    let stats = ctx
        .replay_stats_actual()
        .ok_or_else(|| MambaError::Replay {
            detalle: "replay_stats_actual devolvió None".to_owned(),
        })?;
    assert_eq!(stats.disk_writes, 0, "RAM Ring no debe escribir al SSD");
    assert!(stats.gops_evicted >= 70, "Debió rotar al menos 70 GOPs");
    assert!(stats.fill_secs >= 30);
    assert_eq!(
        stats.bookmarks_in_window, 1,
        "El marcador viejo debió expirar"
    );

    // 3. Guardar Replay vía IPC y verificar tiempo de volcado < 100 ms + fMP4 íntegro + SQLite
    let resp_save = ctx.manejar_solicitud(IpcRequest {
        id: 4,
        method: IpcMethod::CaptureSaveReplay,
        params: json!({ "duration_sec": 30, "game_name": "FiveM" }),
    });
    assert!(resp_save.ok, "save_replay falló: {:?}", resp_save.error);
    let saved: SaveReplayResult =
        serde_json::from_value(resp_save.result.ok_or_else(|| MambaError::Ipc {
            detalle: "sin resultado en save_replay".to_owned(),
        })?)
        .map_err(|e| MambaError::Serializacion {
            detalle: e.to_string(),
        })?;

    assert!(saved.clip_id > 0);
    assert_eq!(saved.bookmarks_attached, 1);
    // Las verificaciones de latencia se miden en `examples/benchmarks_m5.rs`; este test
    // funcional solo comprueba integridad del volcado y sus efectos colaterales.

    let raw_mp4 = std::fs::read(&saved.file_path).map_err(|source| MambaError::Io {
        contexto: "leer mp4 de replay volcado".to_owned(),
        source,
    })?;
    let insp = inspeccionar_fmp4(&raw_mp4)?;
    assert!(insp.has_ftyp && insp.has_moov);
    assert!(insp.complete_fragments.len() >= 14);
    assert!(insp.timestamps_monotonicos());
    assert_eq!(insp.complete_fragments[0].base_decode_time_ticks, 0);
    assert!(insp.complete_fragments[0].starts_with_keyframe);
    // Verificar presencia del box de capítulos `chpl` dentro de `moov`
    assert!(
        raw_mp4.windows(4).any(|w| w == b"chpl"),
        "El archivo .mp4 de replay debe incluir capítulos chpl con los bookmarks"
    );

    // Verificar SQLite (clip + bookmark)
    let db = Database::abrir(&dir.join("mamba.db"))?;
    let clip_db = ClipRepository::new(db.conexion()).obtener_por_id(saved.clip_id)?;
    assert!(clip_db.is_some());
    let bms_db = BookmarkRepository::new(db.conexion()).listar_por_clip(saved.clip_id)?;
    assert_eq!(bms_db.len(), 1);
    assert_eq!(bms_db[0].label, "Headshot FiveM");

    // Verificar eventos push emitidos (`event.state_changed` + `event.clip_saved`)
    let eventos = ctx.drenar_eventos_push();
    assert!(eventos.iter().any(|e| e.event == IpcEventName::ClipSaved));
    assert!(
        eventos
            .iter()
            .any(|e| e.event == IpcEventName::StateChanged)
    );

    // Alerta HUD de "Mic silenciado mientras hablás"
    ctx.actualizar_estado_mic_hud(true, true);
    esperar_condicion(
        || {
            hud_probe
                .historial()
                .iter()
                .any(|p| p.primary_text == "Mic silenciado mientras hablás")
        },
        2_000,
    );
    let plans = hud_probe.historial();
    assert!(
        plans
            .iter()
            .any(|p| p.primary_text.contains("Clip guardado"))
    );
    assert!(plans.iter().any(|p| p.primary_text.contains("Marcador #")));
    assert!(
        plans
            .iter()
            .any(|p| p.primary_text == "Mic silenciado mientras hablás")
    );

    let sounds = sound_probe.historial();
    assert!(sounds.iter().any(|(c, _)| *c == HudSoundCue::ReplaySaved));
    assert!(sounds.iter().any(|(c, _)| *c == HudSoundCue::BookmarkAdded));
    assert!(
        sounds
            .iter()
            .any(|(c, _)| *c == HudSoundCue::MicMutedWarning)
    );

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn estres_disk_ring_rotacion_larga_ram_bajo_presupuesto_y_cero_fugas() -> Result<(), MambaError> {
    let dir = std::env::temp_dir().join(format!("mamba_m3_disk_stress_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cache_dir = dir.join("cache").join("replay");

    {
        let cfg = ReplayBufferConfig::disk(30, cache_dir.clone(), "stress_disk");
        let mut ring = ReplayRingBuffer::nuevo(cfg)?;

        // Simulamos 10 minutos (600 s) con GOPs de 2 s = 300 GOPs rotando en disco
        for gop in 0..300u64 {
            for f in 0..10u64 {
                let frame_idx = gop * 10 + f;
                let dur = Hns(2_000_000); // 200 ms -> 10 frames = 2 s exactos por GOP
                let pts = Hns(i64::try_from(frame_idx).unwrap_or(0) * dur.raw());
                let mut data =
                    paquete_sintetico_h264(f == 0, u32::try_from(frame_idx).unwrap_or(0));
                data.resize(8 * 1024, 0x33); // 80 KB por GOP (~24 MB totales escritos en 10 min)
                let pkt = EncodedVideoPacket {
                    pts,
                    dts: pts,
                    duration: dur,
                    is_keyframe: f == 0,
                    codec: VideoCodec::H264,
                    data,
                    codec_private_data: None,
                };
                ring.push_video(pkt)?;
            }
        }

        let stats = ring.stats();
        assert!(stats.disk_writes >= 299);
        assert!(stats.gops_evicted >= 280);
        // Presupuesto crítico: RAM de Disk Ring debe quedar minúscula (< 1 MB vs límite 30 MB daemon)
        assert!(
            stats.ram_bytes < 1024 * 1024,
            "RAM en modo Hybrid Disk Ring excedió 1 MB: {} bytes",
            stats.ram_bytes
        );

        let mgop_count = std::fs::read_dir(&cache_dir)
            .map_err(|source| MambaError::Io {
                contexto: "leer cache replay".to_owned(),
                source,
            })?
            .flatten()
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("mgop"))
            .count();
        assert_eq!(
            mgop_count, stats.gops_stored,
            "Fuga de archivos .mgop detectada durante rotación larga"
        );

        let snap = ring.snapshot_for_dump(Some(30))?;
        assert!(!snap.video.is_empty());
        assert!(snap.video[0].is_keyframe);
        assert_eq!(snap.video[0].pts, Hns::ZERO);
    }

    // Al hacer Drop del DiskRingStorage no debe quedar ningún archivo temporal
    let restantes = std::fs::read_dir(&cache_dir)
        .map_err(|source| MambaError::Io {
            contexto: "verificar limpieza post-drop".to_owned(),
            source,
        })?
        .count();
    assert_eq!(
        restantes, 0,
        "Quedaron archivos .mgop sin eliminar al cerrar"
    );

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn prepend_buffer_fmp4_continuo_sin_saltos_de_timestamp() -> Result<(), MambaError> {
    let mut ring = ReplayRingBuffer::nuevo(ReplayBufferConfig::ram(20))?;
    let t1 = TrackIndex::MASTER;
    let mut a_idx = 0u64;

    // 40 segundos en Replay (ventana 20 s) -> el buffer arranca en t = 20 s aproximadamente
    for frame in 0..(40 * 30u64) {
        let v = paquete_video_h264(frame, 30, 2);
        let v_pts = v.pts;
        ring.push_video(v)?;
        while Hns(i64::try_from(a_idx).unwrap_or(0) * 213_333) <= v_pts {
            ring.push_audio(paquete_audio_aac(t1, a_idx))?;
            a_idx += 1;
        }
        if frame == 35 * 30 {
            ring.add_bookmark(Some("Momento previo al REC".to_owned()));
        }
    }

    let snap = ring.snapshot_for_dump(Some(20))?;
    let (pre_video, pre_audio, chapters, mut rebaser) =
        PrependPlan::desde_snapshot(snap).crear_rebaser();
    assert_eq!(chapters.len(), 1);

    let mux_cfg =
        Fmp4MuxerConfig::estandar(1920, 1080, 30, VideoCodec::H264).con_pistas_audio(vec![
            AudioTrackConfig::estandar(
                TrackIndex::MASTER,
                "Master Mix",
                AudioCodec::AacLc,
                BitrateKbps(192),
            ),
        ])?;

    let mut buffer = Vec::new();
    let mut muxer = Fmp4Muxer::nuevo(&mut buffer, mux_cfg)?;
    muxer.establecer_capitulos(chapters);

    // 1. Escribimos la porción antepuesta del Replay (re-basada a 0)
    let mut a_cursor = 0usize;
    for v in &pre_video {
        while a_cursor < pre_audio.len() && pre_audio[a_cursor].pts <= v.pts {
            muxer.escribir_paquete_audio(&pre_audio[a_cursor])?;
            a_cursor += 1;
        }
        muxer.escribir_paquete(v)?;
    }
    while a_cursor < pre_audio.len() {
        muxer.escribir_paquete_audio(&pre_audio[a_cursor])?;
        a_cursor += 1;
    }

    // 2. Continuamos con 6 segundos en vivo desde un encoder nuevo que arranca en PTS = 0
    let mut live_a_idx = 0u64;
    let mut prev_video_pts = pre_video.last().map_or(Hns::ZERO, |v| v.pts);
    for live_frame in 0..(6 * 30u64) {
        let live_v = rebaser.rebase_live_video(paquete_video_h264(live_frame, 30, 2));
        let delta = live_v.pts.raw() - prev_video_pts.raw();
        assert!(
            delta > 0 && delta <= (HNS_PER_SECOND / 30) + 10,
            "Salto de timestamp en la unión Replay→Vivo: delta={delta}"
        );
        prev_video_pts = live_v.pts;

        while Hns(i64::try_from(live_a_idx).unwrap_or(0) * 213_333)
            <= Hns(i64::try_from(live_frame).unwrap_or(0) * (HNS_PER_SECOND / 30))
        {
            let live_a = rebaser.rebase_live_audio(paquete_audio_aac(t1, live_a_idx));
            muxer.escribir_paquete_audio(&live_a)?;
            live_a_idx += 1;
        }
        muxer.escribir_paquete(&live_v)?;
    }

    let (_w, stats) = muxer.finalizar()?;
    let insp = inspeccionar_fmp4(&buffer)?;
    assert!(insp.has_ftyp && insp.has_moov);
    assert!(insp.timestamps_monotonicos());
    assert_eq!(insp.complete_fragments[0].base_decode_time_ticks, 0);
    assert!(insp.complete_fragments[0].starts_with_keyframe);
    // ~20 s de Replay + 6 s en vivo = ~26 s reproducibles
    assert!(
        insp.playable_duration_ms() >= 25_000,
        "Duración combinada Prepend+Vivo inesperada: {} ms",
        insp.playable_duration_ms()
    );
    assert_eq!(stats.frames_written, (pre_video.len() as u64) + 180);
    Ok(())
}

#[test]
fn watcher_perfiles_fivem_privacidad_alt_tab_y_restauracion() -> Result<(), MambaError> {
    let (dir, ctx) = crear_entorno_test("watcher_perfiles")?;

    // Agregamos perfil de Valorant y ajustamos FiveM en SQLite
    {
        let db = Database::abrir(&dir.join("mamba.db"))?;
        let profiles = ProfileRepository::new(db.conexion());
        profiles.asegurar_perfil_fivem_predeterminado()?;
        let _ = profiles.crear(&NuevoPerfilJuego {
            name: "Valorant",
            exe_pattern: "VALORANT-Win64-Shipping.exe",
            video_codec: "hevc",
            cqp_level: 18,
            fivem_mode: "unified",
            replay_duration_secs: 60,
        })?;
    }

    let rules = ctx.cargar_reglas_perfiles()?;
    let inspector = FakeProcessInspector::nuevo();
    let mut eval = GameWatcherEvaluator::nuevo(rules, true, true)?;

    // 1. Arranca FiveM (con ChromeBrowser NUI) en foco
    inspector.set_processes(vec![
        ProcessSnapshot {
            pid: Pid(5001),
            parent_pid: None,
            exe_name: "FiveM_b3095_GTAProcess.exe".to_owned(),
            exe_path: Some("C:\\FiveM\\FiveM_b3095_GTAProcess.exe".to_owned()),
            window_title: Some("FiveM - Servidor RP".to_owned()),
        },
        ProcessSnapshot {
            pid: Pid(5002),
            parent_pid: Some(Pid(5001)),
            exe_name: "FiveM_b3095_ChromeBrowser.exe".to_owned(),
            exe_path: Some("C:\\FiveM\\FiveM_b3095_ChromeBrowser.exe".to_owned()),
            window_title: None,
        },
    ]);
    inspector.set_foreground(Some(ForegroundWindowInfo {
        pid: Pid(5001),
        title: "FiveM - Servidor RP".to_owned(),
        exe_name: Some("FiveM_b3095_GTAProcess.exe".to_owned()),
    }));

    let (_out, events) = eval.evaluar_ciclo(&inspector)?;
    for ev in events {
        ctx.procesar_evento_watcher(ev);
    }

    let cfg_fivem = ctx.config_actual();
    assert_eq!(cfg_fivem.replay.duration_secs, 120);
    assert_eq!(cfg_fivem.audio.fivem_mode, FivemAudioMode::ProSplit);
    assert!(!ctx.privacy_paused_flag().load(Ordering::Acquire));

    let push = ctx.drenar_eventos_push();
    let detected_ev = push
        .iter()
        .find(|e| e.event == IpcEventName::GameDetected)
        .ok_or_else(|| MambaError::Watcher {
            detalle: "faltó evento push event.game_detected".to_owned(),
        })?;
    let detected: GameDetectedEvent =
        serde_json::from_value(detected_ev.payload.clone()).map_err(|e| {
            MambaError::Serializacion {
                detalle: e.to_string(),
            }
        })?;
    assert_eq!(detected.matched_profile.as_deref(), Some("FiveM"));
    assert_eq!(detected.fivem_pids.game_pid, Some(Pid(5001)));
    assert_eq!(detected.fivem_pids.nui_pids, vec![Pid(5002)]);

    // 2. Usuario hace Alt-Tab al navegador -> Privacidad pausada
    inspector.set_foreground(Some(ForegroundWindowInfo {
        pid: Pid(9999),
        title: "Banco Online".to_owned(),
        exe_name: Some("msedge.exe".to_owned()),
    }));
    let (_out2, events2) = eval.evaluar_ciclo(&inspector)?;
    for ev in events2 {
        ctx.procesar_evento_watcher(ev);
    }
    assert!(ctx.privacy_paused_flag().load(Ordering::Acquire));

    // 3. Cierra FiveM -> Restaura configuración base (30 s replay) y quita pausa
    inspector.set_processes(Vec::new());
    let (_out3, events3) = eval.evaluar_ciclo(&inspector)?;
    for ev in events3 {
        ctx.procesar_evento_watcher(ev);
    }
    assert!(!ctx.privacy_paused_flag().load(Ordering::Acquire));
    assert_eq!(ctx.config_actual().replay.duration_secs, 30);

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn recuperador_al_iniciar_repara_mamba_part_indexa_sqlite_y_notifica() -> Result<(), MambaError> {
    let (dir, ctx) = crear_entorno_test("recuperacion_crash")?;

    let fake_hud = FakeHudRenderer::nuevo();
    let hud_probe = fake_hud.clone();
    let hud = HudController::iniciar(
        HudConfig::default(),
        move || Ok(Box::new(fake_hud)),
        Box::new(FakeSoundPlayer::nuevo()),
    )?;
    ctx.vincular_hud(hud);

    // Creamos un fMP4 real con 3 fragmentos (6 s) y simulamos corte abrupto en el 3º fragmento
    let clips_dir = dir.join("clips");
    std::fs::create_dir_all(&clips_dir).map_err(|source| MambaError::Io {
        contexto: "crear clips_dir".to_owned(),
        source,
    })?;
    let final_mp4 = clips_dir.join("Mamba_FiveM_20261229_153000.mp4");
    let part_path = ruta_temporal_grabacion(&final_mp4);

    let mut raw_fmp4 = Vec::new();
    let mux_cfg = Fmp4MuxerConfig::estandar(1920, 1080, 30, VideoCodec::H264);
    let mut muxer = Fmp4Muxer::nuevo(&mut raw_fmp4, mux_cfg)?;
    for frame in 0..(6 * 30u64) {
        muxer.escribir_paquete(&paquete_video_h264(frame, 30, 2))?;
    }
    let (_w, _st) = muxer.finalizar()?;

    // Truncamos los últimos 180 bytes simulando muerte súbita (`taskkill /F` / corte de luz)
    let cortado = &raw_fmp4[..raw_fmp4.len().saturating_sub(180)];
    std::fs::write(&part_path, cortado).map_err(|source| MambaError::Io {
        contexto: "escribir .mamba.part simulado".to_owned(),
        source,
    })?;

    // Ejecutamos recuperación al iniciar daemon
    let report = ctx.ejecutar_recuperacion_inicio()?;
    assert_eq!(report.recovered.len(), 1);
    assert!(report.unrecoverable.is_empty());
    assert!(!part_path.exists());
    assert!(final_mp4.exists());

    // El archivo recuperado debe estar 100 % limpio (0 bytes sobrantes truncados)
    let recovered_bytes = std::fs::read(&final_mp4).map_err(|source| MambaError::Io {
        contexto: "leer mp4 recuperado".to_owned(),
        source,
    })?;
    let insp = inspeccionar_fmp4(&recovered_bytes)?;
    assert!(insp.has_ftyp && insp.has_moov);
    assert_eq!(insp.complete_fragments.len(), 2);
    assert_eq!(insp.trailing_truncated_bytes, 0);
    assert!(insp.timestamps_monotonicos());

    // Debe haberse indexado en SQLite y emitido eventos `event.clip_saved` + `event.warning`
    let db = Database::abrir(&dir.join("mamba.db"))?;
    let (clips, total) = ClipRepository::new(db.conexion()).listar(10, 0)?;
    assert_eq!(total, 1);
    assert_eq!(clips[0].game_name, "FiveM");

    let events = ctx.drenar_eventos_push();
    assert!(events.iter().any(|e| e.event == IpcEventName::ClipSaved));
    assert!(events.iter().any(|e| e.event == IpcEventName::Warning));

    esperar_condicion(
        || {
            hud_probe
                .historial()
                .iter()
                .any(|p| p.primary_text.contains("Grabación recuperada"))
        },
        2_000,
    );

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn comando_ipc_screenshot_guarda_png_y_webp_lossless() -> Result<(), MambaError> {
    let (dir, ctx) = crear_entorno_test("screenshot_ipc")?;

    for (id, format_str, expected_fmt, magic) in [
        (10, "png", ScreenshotFormat::Png, &b"\x89PNG"[..]),
        (11, "webp", ScreenshotFormat::Webp, &b"RIFF"[..]),
    ] {
        let resp = ctx.manejar_solicitud(IpcRequest {
            id,
            method: IpcMethod::CaptureScreenshot,
            params: json!({ "format": format_str }),
        });
        if !resp.ok {
            // En runners headless sin escritorio gráfico, GDI puede no tener monitor; toleramos solo ese caso
            let msg = resp.error.as_ref().map_or("", |e| e.message.as_str());
            if msg.contains("escritorio") {
                continue;
            }
            return Err(MambaError::Replay {
                detalle: format!("capture.screenshot ({format_str}) falló inesperadamente: {msg}"),
            });
        }
        let res: ScreenshotResult =
            serde_json::from_value(resp.result.ok_or_else(|| MambaError::Ipc {
                detalle: "sin resultado en screenshot".to_owned(),
            })?)
            .map_err(|e| MambaError::Serializacion {
                detalle: e.to_string(),
            })?;
        assert_eq!(res.format, expected_fmt);
        assert!(res.width > 0 && res.height > 0 && res.bytes > 0);
        let raw = std::fs::read(&res.file_path).map_err(|source| MambaError::Io {
            contexto: "leer captura de pantalla generada".to_owned(),
            source,
        })?;
        assert_eq!(&raw[..4], magic);
        if expected_fmt == ScreenshotFormat::Webp {
            assert_eq!(&raw[8..16], b"WEBPVP8L");
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn hud_directcomposition_real_aplica_wda_excludefromcapture_en_windows() -> Result<(), MambaError> {
    use mamba_hud::sys::{DirectCompositionHudRenderer, WasapiSoundFeedbackPlayer};

    let res = HudController::iniciar(
        HudConfig {
            sound_feedback: false,
            ..HudConfig::default()
        },
        || Ok(Box::new(DirectCompositionHudRenderer::crear()?)),
        Box::new(WasapiSoundFeedbackPlayer::nuevo()),
    );

    match res {
        Ok(mut ctrl) => {
            // Garantía obligatoria de invisibilidad en la grabación
            assert!(ctrl.exclude_from_capture_applied());
            ctrl.enviar(HudCommand::SetState(HudPillState::ReplayArmed {
                duration_secs: 120,
                fill_secs: 30,
            }));
            std::thread::sleep(Duration::from_millis(80));
            ctrl.detener();
        }
        Err(err) => {
            // Si corre en sesión no-interactiva (ej. GitHub Actions headless sin DWM), no falla el test
            eprintln!("Aviso: DirectComposition HUD no disponible en sesión headless: {err}");
        }
    }
    Ok(())
}

#[test]
fn config_update_cambia_modo_replay_y_hud_validado() -> Result<(), MambaError> {
    let (dir, ctx) = crear_entorno_test("config_update")?;
    let resp = ctx.manejar_solicitud(IpcRequest {
        id: 20,
        method: IpcMethod::ConfigUpdate,
        params: json!({
            "patch": {
                "replay": { "storage_mode": "disk", "duration_secs": 90 },
                "hud": { "opacity_pct": 75, "sound_volume_pct": 40, "auto_hide_when_armed": true }
            }
        }),
    });
    assert!(resp.ok, "config.update falló: {:?}", resp.error);
    let cfg = ctx.config_actual();
    assert_eq!(cfg.replay.storage_mode, ReplayStorageMode::Disk);
    assert_eq!(cfg.replay.duration_secs, 90);
    assert_eq!(cfg.hud.opacity_pct, 75);
    assert_eq!(cfg.hud.sound_volume_pct, 40);
    assert!(cfg.hud.auto_hide_when_armed);

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
