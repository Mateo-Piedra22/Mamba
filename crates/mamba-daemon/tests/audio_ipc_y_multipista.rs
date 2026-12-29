//! Tests de integración de Fase M2:
//! 1. Comandos IPC `audio.list_sessions`, `audio.set_channel` y `audio.set_fivem_mode` en `DaemonContext`.
//! 2. Pipeline completo: Mezclador lock-free 6 pistas + DSP RNNoise + Media Foundation AAC-LC MFT real
//!    + Opus + muxing `fMP4` crash-safe con inspección de las 7 pistas (1 video + 6 audio).

use core::f32::consts::PI;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use mamba_audio::{
    AtomicChannelControl, AudioMatrixMixer, AudioTrackEncoder, DEFAULT_TRACK_NAMES, MicDspChain,
    crear_codificador_pista,
};
use mamba_common::audio::{AudioCodec, AudioDspConfig, AudioTrackConfig};
use mamba_common::config::{MambaConfig, VideoCodec};
use mamba_common::constants::HNS_PER_SECOND;
use mamba_common::error::MambaError;
use mamba_common::ipc::{
    FivemAudioMode, IpcMethod, IpcRequest, ListAudioSessionsResult, SetAudioChannelResult,
    SetFivemModeResult,
};
use mamba_common::media::EncodedVideoPacket;
use mamba_common::types::{BitrateKbps, Decibels, Hns, TrackIndex};
use mamba_common::vu::VuSharedBlock;
use mamba_daemon::db::Database;
use mamba_daemon::ipc_server::DaemonContext;
use mamba_mux::nal::paquete_sintetico_h264;
use mamba_mux::{AsyncFmp4Muxer, Fmp4MuxerConfig, inspeccionar_fmp4, truncar_y_validar_fmp4};
use serde_json::json;

#[test]
fn comandos_ipc_audio_list_set_channel_y_fivem_mode_funcionan_y_persisten() -> Result<(), MambaError>
{
    let dir = std::env::temp_dir().join(format!("mamba_m2_ipc_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|source| MambaError::Io {
        contexto: "crear carpeta temporal test M2".to_owned(),
        source,
    })?;

    let cfg_path = dir.join("config.toml");
    let db_path = dir.join("mamba.db");
    let cfg = MambaConfig::cargar_o_crear(&cfg_path)?;
    let db = Database::abrir(&db_path)?;

    let ctx = DaemonContext::nuevo(
        cfg,
        cfg_path.clone(),
        dir.clone(),
        db,
        r"\\.\pipe\mamba-control-v1-test".to_owned(),
        r"Local\MambaVuShmV1-test".to_owned(),
    );

    // 1. audio.list_sessions
    let resp_list = ctx.manejar_solicitud(IpcRequest {
        id: 1,
        method: IpcMethod::AudioListSessions,
        params: json!({}),
    });
    assert!(
        resp_list.ok,
        "audio.list_sessions falló: {:?}",
        resp_list.error
    );
    let list_val = resp_list.result.ok_or_else(|| MambaError::Ipc {
        detalle: "sin resultado en audio.list_sessions".to_owned(),
    })?;
    let parsed_list: ListAudioSessionsResult =
        serde_json::from_value(list_val).map_err(|e| MambaError::Serializacion {
            detalle: e.to_string(),
        })?;
    assert_eq!(parsed_list.fivem_mode, FivemAudioMode::ProSplit);
    assert!(
        parsed_list
            .channels
            .iter()
            .any(|c| c.channel_id == "fivem-game")
    );
    assert!(
        parsed_list
            .channels
            .iter()
            .any(|c| c.channel_id == "fivem-nui")
    );

    // 2. audio.set_fivem_mode -> Unified (1-click switch + persistencia en config.toml)
    let resp_mode = ctx.manejar_solicitud(IpcRequest {
        id: 2,
        method: IpcMethod::AudioSetFivemMode,
        params: json!({ "mode": "unified" }),
    });
    assert!(
        resp_mode.ok,
        "audio.set_fivem_mode falló: {:?}",
        resp_mode.error
    );
    let mode_val = resp_mode.result.ok_or_else(|| MambaError::Ipc {
        detalle: "sin resultado en audio.set_fivem_mode".to_owned(),
    })?;
    let parsed_mode: SetFivemModeResult =
        serde_json::from_value(mode_val).map_err(|e| MambaError::Serializacion {
            detalle: e.to_string(),
        })?;
    assert_eq!(parsed_mode.mode, FivemAudioMode::Unified);
    assert!(parsed_mode.channels.iter().any(|c| c.channel_id == "fivem"));
    assert!(
        !parsed_mode
            .channels
            .iter()
            .any(|c| c.channel_id == "fivem-nui")
    );

    let cfg_reloaded = MambaConfig::cargar_o_crear(&cfg_path)?;
    assert_eq!(cfg_reloaded.audio.fivem_mode, FivemAudioMode::Unified);

    // 3. audio.set_channel -> ajusta ganancia, pistas y DSP de micrófono
    let resp_ch = ctx.manejar_solicitud(IpcRequest {
        id: 3,
        method: IpcMethod::AudioSetChannel,
        params: json!({
            "channel_id": "mic",
            "volume_db": -3.0,
            "muted": false,
            "tracks": [1, 4],
            "dsp": AudioDspConfig::default()
        }),
    });
    assert!(resp_ch.ok, "audio.set_channel falló: {:?}", resp_ch.error);
    let ch_val = resp_ch.result.ok_or_else(|| MambaError::Ipc {
        detalle: "sin resultado en audio.set_channel".to_owned(),
    })?;
    let parsed_ch: SetAudioChannelResult =
        serde_json::from_value(ch_val).map_err(|e| MambaError::Serializacion {
            detalle: e.to_string(),
        })?;
    assert!(parsed_ch.ok);
    assert_eq!(parsed_ch.channel.channel_id, "mic");
    assert_eq!(parsed_ch.channel.tracks, vec![1, 4]);

    // 4. Validación estricta: pista 7 fuera de rango debe fallar con error tipado
    let resp_bad = ctx.manejar_solicitud(IpcRequest {
        id: 4,
        method: IpcMethod::AudioSetChannel,
        params: json!({
            "channel_id": "discord",
            "volume_db": 0.0,
            "muted": false,
            "tracks": [1, 7]
        }),
    });
    assert!(!resp_bad.ok);

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn integracion_mezclador_6_pistas_dsp_aac_mft_real_y_fmp4_crash_safe() -> Result<(), MambaError> {
    let dir = std::env::temp_dir().join(format!("mamba_m2_6tracks_e2e_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let archivo = dir.join("fivem_6_pistas_real_aac.mp4");

    // 1. Preparamos 6 codificadores reales (Tracks 1..=5 con Media Foundation AAC-LC MFT real + Track 6 Opus)
    let mut track_configs = Vec::with_capacity(6);
    let mut encoders: Vec<Box<dyn AudioTrackEncoder>> = Vec::with_capacity(6);
    for (idx, nombre) in DEFAULT_TRACK_NAMES.iter().enumerate() {
        let track = TrackIndex::new(u8::try_from(idx + 1).unwrap_or(1))?;
        let codec = if idx == 5 {
            AudioCodec::Opus
        } else {
            AudioCodec::AacLc
        };
        let cfg = AudioTrackConfig::estandar(track, *nombre, codec, BitrateKbps(192));
        let enc = crear_codificador_pista(&cfg)?;
        track_configs.push(enc.track_config());
        encoders.push(enc);
    }

    // 2. Mezclador Lock-Free con 5 fuentes: FiveM Game, FiveM NUI, Mic (+RNNoise DSP), Discord, Spotify
    let mut mixer = AudioMatrixMixer::nuevo(Hns::ZERO);
    let mut p_game = mixer.agregar_fuente(
        48_000,
        Arc::new(AtomicChannelControl::nuevo(
            "fivem-game",
            Decibels(0.0),
            false,
            0b0000_0011,
            1,
        )),
        None,
    );
    let mut p_nui = mixer.agregar_fuente(
        48_000,
        Arc::new(AtomicChannelControl::nuevo(
            "fivem-nui",
            Decibels(-2.0),
            false,
            0b0000_0101,
            1,
        )),
        None,
    );
    let mut p_mic = mixer.agregar_fuente(
        48_000,
        Arc::new(AtomicChannelControl::nuevo(
            "mic",
            Decibels(0.0),
            false,
            0b0000_1001,
            1,
        )),
        Some(MicDspChain::nuevo(AudioDspConfig::default())),
    );
    let mut p_discord = mixer.agregar_fuente(
        48_000,
        Arc::new(AtomicChannelControl::nuevo(
            "discord",
            Decibels(-1.0),
            false,
            0b0001_0001,
            1,
        )),
        None,
    );
    let mut p_spotify = mixer.agregar_fuente(
        48_000,
        Arc::new(AtomicChannelControl::nuevo(
            "spotify",
            Decibels(-6.0),
            false,
            0b0010_0001,
            1,
        )),
        None,
    );

    // 3. Muxer fMP4 asíncrono con video 1080p60 + 6 pistas de audio
    let mux_cfg = Fmp4MuxerConfig::estandar(1920, 1080, 60, VideoCodec::H264)
        .con_pistas_audio(track_configs)?;
    let muxer = AsyncFmp4Muxer::crear_archivo(&archivo, mux_cfg)?;
    let audio_tx = muxer.clon_emisor_audio()?;

    let vu_shm = VuSharedBlock::nuevo_vacio();
    let video_fps = 60u32;
    let video_frame_dur = Hns(HNS_PER_SECOND / i64::from(video_fps));

    // Simulamos 2.5 segundos (250 bloques de audio de 10 ms + 150 cuadros de video @ 60 FPS -> 2 fragmentos)
    let mut next_video_idx = 0u32;
    for blk in 0..250u64 {
        // Alimentamos 480 frames estéreo por fuente (frecuencias distintas por canal)
        for i in 0..480 {
            let t = (blk * 480 + i as u64) as f32 / 48_000.0;
            let s_game = (2.0 * PI * 220.0 * t).sin() * 0.35;
            let s_nui = (2.0 * PI * 330.0 * t).sin() * 0.25;
            let s_mic = (2.0 * PI * 440.0 * t).sin() * 0.30;
            let s_disc = (2.0 * PI * 550.0 * t).sin() * 0.20;
            let s_spot = (2.0 * PI * 660.0 * t).sin() * 0.15;
            let _ = p_game.push(s_game);
            let _ = p_game.push(s_game);
            let _ = p_nui.push(s_nui);
            let _ = p_nui.push(s_nui);
            let _ = p_mic.push(s_mic);
            let _ = p_mic.push(s_mic);
            let _ = p_discord.push(s_disc);
            let _ = p_discord.push(s_disc);
            let _ = p_spotify.push(s_spot);
            let _ = p_spotify.push(s_spot);
        }

        let mixed = mixer.mezclar_bloque_10ms(Some(&vu_shm));
        let audio_pts = mixed.pts;

        // Intercalamos los cuadros de video correspondientes a esta ventana temporal
        while i64::from(next_video_idx) * video_frame_dur.raw() <= audio_pts.raw()
            && next_video_idx < 150
        {
            let vpts = Hns(i64::from(next_video_idx) * video_frame_dur.raw());
            let is_kf = next_video_idx.is_multiple_of(120);
            muxer.enviar_bloqueante(EncodedVideoPacket {
                pts: vpts,
                dts: vpts,
                duration: video_frame_dur,
                is_keyframe: is_kf,
                codec: VideoCodec::H264,
                data: paquete_sintetico_h264(is_kf, next_video_idx),
                codec_private_data: None,
            })?;
            next_video_idx += 1;
        }

        // Codificamos las 6 pistas y las enviamos al muxer fMP4
        for (track_idx, enc) in encoders.iter_mut().enumerate() {
            let l = &mixed.tracks[track_idx][0];
            let r = &mixed.tracks[track_idx][1];
            for pkt in enc.encode_block(l, r, audio_pts)? {
                audio_tx.enviar_bloqueante(pkt)?;
            }
        }
    }

    for enc in &mut encoders {
        for pkt in enc.drain()? {
            audio_tx.enviar_bloqueante(pkt)?;
        }
    }

    let stats = muxer.finalizar()?;
    assert_eq!(stats.frames_written, 150);
    assert!(
        stats.audio_packets_written >= 6 * 100,
        "se esperaban >= 600 paquetes de audio en 2.5 s de 6 pistas, escritos {}",
        stats.audio_packets_written
    );
    assert_eq!(stats.fragments_written, 2);
    assert!(vu_shm.sequence.load(Ordering::Acquire) > 100);

    // 4. Inspeccionamos el archivo .mp4 generado confirmando 1 pista de video + 6 de audio
    let raw = std::fs::read(&archivo).map_err(|source| MambaError::Io {
        contexto: "leer fmp4 multi-pista".to_owned(),
        source,
    })?;
    let insp = inspeccionar_fmp4(&raw)?;
    assert!(insp.has_ftyp && insp.has_moov);
    assert_eq!(insp.tracks.len(), 7);
    let audio_tracks = insp.audio_tracks();
    assert_eq!(audio_tracks.len(), 6);
    assert_eq!(audio_tracks[0].name, "Master Mix");
    assert!(audio_tracks[0].enabled);
    assert_eq!(&audio_tracks[0].codec_fourcc, b"mp4a");
    assert_eq!(&audio_tracks[5].codec_fourcc, b"Opus");
    assert!(insp.timestamps_monotonicos());
    assert_eq!(insp.complete_fragments.len(), 2);
    assert_eq!(insp.complete_fragments[0].trafs.len(), 7);
    assert_eq!(insp.complete_fragments[1].trafs.len(), 7);

    // 5. Crash-safety: truncar a mitad del 2º fragmento preserva el 1º fragmento con las 7 pistas intactas
    let tras_crash = truncar_y_validar_fmp4(&raw, raw.len().saturating_sub(512))?;
    assert!(tras_crash.has_ftyp && tras_crash.has_moov);
    assert_eq!(tras_crash.complete_fragments.len(), 1);
    assert_eq!(tras_crash.complete_fragments[0].trafs.len(), 7);
    assert!(tras_crash.timestamps_monotonicos());

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
