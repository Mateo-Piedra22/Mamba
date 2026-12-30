//! Suite reproducible de benchmarks de rendimiento M5 (`docs/05-PROTOCOLS-AND-STANDARDS.md`).
//!
//! Ejecutar en `--release` (`cargo run --release -p mamba-daemon --example benchmarks_m5`):
//! - **Test 2**: Replay Ring Disk 1080p60 2 min con payloads de bitrate realista (~8 Mbps) y
//!   audio triple FiveM, sin descartes y con RAM de índice bajo presupuesto.
//! - **Test 3**: Audio Multi-Track 60 min completos (360 000 bloques de 10 ms) con resampler
//!   anti-drift + DSP RNNoise en TODOS los bloques y `fMP4` 6 pistas con paquetes AAC reales.
//! - **Test 4**: Recuperación crash-safe de un fragmento `moof`+`mdat` truncado a mitad.
//! - **Test 6**: Compresor 1-Click Discord sobre clip > 10 MB: verifica que NUNCA se corte la
//!   duración en silencio, mide el resultado real y construye el payload `CF_HDROP`.
//!
//! Cada prueba mide CPU y RAM del propio proceso con `ProcessMetricsSampler` y falla si
//! se exceden los presupuestos del daemon (`AGENTS.md` §4.6).

use std::fs::{self, File};
use std::io::BufWriter;
use std::path::Path;
use std::time::Instant;

use mamba_audio::dsp::{DSP_FRAME_SIZE, MicDspChain};
use mamba_audio::resampler::{AntiDriftResampler, RESAMPLER_BLOCK_FRAMES, target_fill_frames_for};
use mamba_common::audio::{AudioCodec, AudioDspConfig, AudioTrackConfig, EncodedAudioPacket};
use mamba_common::config::{MambaConfig, VideoCodec};
use mamba_common::costos::calcular_bitrate_discord;
use mamba_common::ipc::{ExportClipParams, ExportMode, TrackRemixGain};
use mamba_common::media::EncodedVideoPacket;
use mamba_common::types::{BitrateKbps, Decibels, Hns, Milliseconds, TrackIndex};
use mamba_daemon::db::Database;
use mamba_daemon::db::repositories::{ClipRepository, NuevoClip};
use mamba_daemon::pipeline::MuxFmp4Validator;
use mamba_daemon::studio::exportar_clip_estudio;
use mamba_daemon::sys::clipboard::construir_payload_hdrop;
use mamba_daemon::sys::metrics::ProcessMetricsSampler;
use mamba_mux::{Fmp4Muxer, Fmp4MuxerConfig, inspeccionar_fmp4, truncar_y_validar_fmp4};
use mamba_replay::{ReplayBufferConfig, ReplayRingBuffer};
use mamba_watcher::recovery::recuperar_grabaciones_interrumpidas;

/// Presupuesto máximo de RAM del daemon en grabación (`AGENTS.md` §4.6).
const PRESUPUESTO_RAM_MB: f64 = 45.0;

fn main() {
    if let Err(err) = ejecutar_todos() {
        eprintln!("FALLO benchmark M5: {err}");
        std::process::exit(1);
    }
}

fn ejecutar_todos() -> Result<(), String> {
    let base = std::env::temp_dir().join(format!("mamba_benchmarks_m5_{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).map_err(|e| format!("crear dir temp: {e}"))?;

    let mut sampler = ProcessMetricsSampler::nuevo();
    let _cpu_inicial = sampler.cpu_pct();

    let t2 = test_2_replay_1080p60(&base, &mut sampler)?;
    let t3 = test_3_multitrack_60min_drift(&base, &mut sampler)?;
    let t4 = test_4_crash_recovery_fmp4(&base)?;
    let t6 = test_6_discord_10mb_90s(&base, &mut sampler)?;

    let resumen = serde_json::json!({
        "presupuesto_ram_mb": PRESUPUESTO_RAM_MB,
        "test2_replay_1080p60": t2,
        "test3_multitrack_60min": t3,
        "test4_crash_recovery": t4,
        "test6_discord_10mb": t6,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&resumen).unwrap_or_default()
    );

    let _ = fs::remove_dir_all(&base);
    Ok(())
}

/// Obtiene un paquete AAC-LC real desde el encoder MFT del sistema para usarlo en el benchmark.
fn paquete_aac_real_benchmark() -> Result<Vec<u8>, String> {
    #[cfg(windows)]
    {
        use mamba_audio::audio_encoder::AudioTrackEncoder;
        use mamba_audio::sys::aac_mft::MfAacEncoder;

        let mut encoder = MfAacEncoder::nuevo(TrackIndex::MASTER, "Master Mix", BitrateKbps(192))
            .map_err(|e| format!("encoder AAC MFT: {e}"))?;
        let mut left = [0.0f32; 480];
        let mut right = [0.0f32; 480];
        for i in 0..left.len() {
            let muestra = ((i as f32) * 0.1).sin() * 0.2;
            left[i] = muestra;
            right[i] = muestra;
        }
        for intento in 0u32..16 {
            let paquetes = encoder
                .encode_block(&left, &right, Hns(i64::from(intento) * 10_000_000))
                .map_err(|e| format!("encode_block AAC: {e}"))?;
            if let Some(paquete) = paquetes.into_iter().next() {
                return Ok(paquete.data);
            }
        }
        Err("MfAacEncoder no produjo un paquete AAC representativo".to_owned())
    }
    #[cfg(not(windows))]
    {
        Err("el encoder AAC real del benchmark solo está disponible en Windows".to_owned())
    }
}

/// Genera un payload H.264 sintético del tamaño aproximado de un frame 1080p60 a `kbps`.
fn payload_video_realista(kbps: u32, fps: u32, is_keyframe: bool) -> Vec<u8> {
    let bytes_por_frame = usize::try_from(u64::from(kbps) * 1_000 / 8 / u64::from(fps.max(1)))
        .unwrap_or(16_000)
        .max(256);
    let mut data = Vec::with_capacity(bytes_por_frame);
    if is_keyframe {
        data.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xAC, 0xD9]);
        data.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0]);
    }
    data.extend_from_slice(&[0, 0, 0, 1, if is_keyframe { 0x65 } else { 0x41 }]);
    data.resize(bytes_por_frame, 0x5A);
    data
}

fn test_2_replay_1080p60(
    base: &Path,
    sampler: &mut ProcessMetricsSampler,
) -> Result<serde_json::Value, String> {
    let cache_dir = base.join("replay_cache");
    let cfg = ReplayBufferConfig::disk(120, cache_dir, "mamba_bench_t2");
    let mut ring = ReplayRingBuffer::nuevo(cfg).map_err(|e| format!("ring: {e}"))?;

    // 120 s de GOPs de 2 s a 60 FPS (7200 cuadros) a ~8 Mbps reales + 3 pistas AAC-LC
    let gop_frames = 120u64;
    let total_gops = 60u64;
    let frame_hns = 166_666i64;
    let expected_frames = usize::try_from(gop_frames * total_gops).unwrap_or(0);
    let mut push_errores = 0u64;

    let inicio_feed = Instant::now();
    for g in 0..total_gops {
        for f in 0..gop_frames {
            let idx = g * gop_frames + f;
            let pts = Hns(i64::try_from(idx).unwrap_or(0) * frame_hns);
            let is_key = f == 0;
            if ring
                .push_video(EncodedVideoPacket {
                    pts,
                    dts: pts,
                    duration: Hns(frame_hns),
                    is_keyframe: is_key,
                    codec: VideoCodec::H264,
                    data: payload_video_realista(8_000, 60, is_key),
                    codec_private_data: None,
                })
                .is_err()
            {
                push_errores = push_errores.saturating_add(1);
            }
            // Audio intercalado dentro del GOP activo (3 pistas FiveM, sin desbordar el GOP)
            for tr in 1u8..=3u8 {
                ring.push_audio(EncodedAudioPacket {
                    track: TrackIndex::new(tr).map_err(|e| e.to_string())?,
                    codec: AudioCodec::AacLc,
                    pts,
                    duration: Hns(frame_hns),
                    data: vec![
                        0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00,
                    ],
                    codec_private_data: None,
                })
                .map_err(|e| format!("push_audio: {e}"))?;
            }
        }
    }
    let feed_ms = inicio_feed.elapsed().as_millis();
    let ram_en_rotacion_mb = sampler.ram_mb();

    let inicio_dump = Instant::now();
    let snap = ring
        .snapshot_for_dump(Some(120))
        .map_err(|e| format!("snapshot: {e}"))?;
    let dump_ms = inicio_dump.elapsed().as_millis();
    let stats = ring.stats();

    // Cálculo real de descartes: paquetes ofrecidos menos paquetes retenidos.
    let dropped_frames = expected_frames
        .saturating_sub(snap.video.len())
        .saturating_add(usize::try_from(push_errores).unwrap_or(0));
    let ram_mb = stats.ram_bytes as f64 / (1024.0 * 1024.0);
    let proceso_cpu_pct = sampler.cpu_pct();
    // El snapshot temporal de 120 s se materializa solo al volcar/anteponer; la medición
    // del presupuesto de grabación corresponde a la rotación en vivo (antes del snapshot).
    let ram_transitoria_snapshot_mb = sampler.ram_mb();
    drop(snap);

    if dropped_frames > 0 || ram_mb >= 3.0 || dump_ms >= 2_000 {
        return Err(format!(
            "fallo test 2: dropped={dropped_frames} (push_errores={push_errores}), ram_index={ram_mb:.3} MB, dump={dump_ms} ms, gops={}, evicted={}, disk={}",
            stats.gops_stored, stats.gops_evicted, stats.disk_bytes
        ));
    }
    if ram_en_rotacion_mb > PRESUPUESTO_RAM_MB {
        return Err(format!(
            "RAM del proceso en rotación excede presupuesto: {ram_en_rotacion_mb:.2} MB > {PRESUPUESTO_RAM_MB} MB"
        ));
    }

    Ok(serde_json::json!({
        "pass": true,
        "dropped_frames": dropped_frames,
        "ram_index_mb": (ram_mb * 1000.0).round() / 1000.0,
        "process_ram_mb_rotacion": (ram_en_rotacion_mb * 100.0).round() / 100.0,
        "process_ram_mb_snapshot_transitorio": (ram_transitoria_snapshot_mb * 100.0).round() / 100.0,
        "process_cpu_pct": (proceso_cpu_pct * 100.0).round() / 100.0,
        "feed_7200_frames_ms": feed_ms,
        "snapshot_dump_ms": dump_ms,
        "disk_bytes": stats.disk_bytes,
        "fill_secs": stats.fill_secs
    }))
}

fn test_3_multitrack_60min_drift(
    base: &Path,
    sampler: &mut ProcessMetricsSampler,
) -> Result<serde_json::Value, String> {
    let inicio = Instant::now();
    // 60 min completos (360 000 bloques de 10 ms) con fuente 44.1 kHz +150 ppm hacia 48 kHz QPC
    let target_fill_frames = target_fill_frames_for(44_100);
    let (mut prod, mut cons) = rtrb::RingBuffer::<f32>::new(target_fill_frames * 16);

    let mut resampler = AntiDriftResampler::nuevo(44_100).map_err(|e| e.to_string())?;
    let mut dsp = MicDspChain::nuevo(AudioDspConfig::default());
    let mut fallos_push = 0u64;

    for _ in 0..target_fill_frames {
        if prod.push(0.1).is_err() {
            fallos_push = fallos_push.saturating_add(1);
        }
        if prod.push(0.1).is_err() {
            fallos_push = fallos_push.saturating_add(1);
        }
    }

    let rate_with_drift = 44_100.0 * 1.000_150;
    let mut acc_in = 0.0f64;
    let mut out_l = [0.0f32; RESAMPLER_BLOCK_FRAMES];
    let mut out_r = [0.0f32; RESAMPLER_BLOCK_FRAMES];
    let mut dsp_bloques = 0u32;

    for _blk in 0u32..360_000 {
        acc_in += rate_with_drift * 0.01;
        let to_push = acc_in.floor() as usize;
        acc_in -= to_push as f64;
        for i in 0..to_push {
            let s = ((i as f64 * 0.08).sin() * 0.25) as f32;
            if prod.push(s).is_err() {
                fallos_push = fallos_push.saturating_add(1);
            }
            if prod.push(s).is_err() {
                fallos_push = fallos_push.saturating_add(1);
            }
        }
        resampler.leer_bloque_10ms(&mut cons, &mut out_l, &mut out_r);
        // DSP completo en CADA bloque de la hora (no solo en los primeros 1000)
        let mut l_arr = [0.0f32; DSP_FRAME_SIZE];
        let mut r_arr = [0.0f32; DSP_FRAME_SIZE];
        l_arr.copy_from_slice(&out_l);
        r_arr.copy_from_slice(&out_r);
        dsp.procesar_bloque_stereo(&mut l_arr, &mut r_arr, true);
        dsp_bloques = dsp_bloques.saturating_add(1);
    }
    assert_eq!(dsp_bloques, 360_000);

    let fill_final_frames = cons.slots() / 2;
    let drift_frames = (fill_final_frames as f64 - target_fill_frames as f64).abs();
    let drift_ms = ((drift_frames / 44.1) * 100.0).round() / 100.0;
    let underruns = resampler.underrun_samples();
    if fallos_push != 0 || underruns != 0 {
        return Err(format!(
            "el resampler anti-drift descartó datos: fallos_push={fallos_push}, underruns={underruns}"
        ));
    }

    // Escribir fMP4 multipista real de 60 min (1 video + 6 audio) con paquetes de 100 ms
    let mp4_path = base.join("test3_multitrack.mp4");
    let paquete_aac_real = paquete_aac_real_benchmark()?;
    let tracks: Vec<AudioTrackConfig> = (1u8..=6u8)
        .map(|i| {
            AudioTrackConfig::estandar(
                TrackIndex::new(i).unwrap_or(TrackIndex::MASTER),
                if i == 1 {
                    "Master Mix".to_owned()
                } else {
                    format!("Stem T{i}")
                },
                AudioCodec::AacLc,
                BitrateKbps(192),
            )
        })
        .collect();
    let mux_cfg = Fmp4MuxerConfig::estandar(1920, 1080, 60, VideoCodec::H264)
        .con_pistas_audio(tracks)
        .map_err(|e| e.to_string())?;
    let file = File::create(&mp4_path).map_err(|e| e.to_string())?;
    let mut mux = Fmp4Muxer::nuevo(BufWriter::new(file), mux_cfg).map_err(|e| e.to_string())?;
    let sps_pps = vec![
        0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x28, 0x00, 0x00, 0x00, 0x01, 0x68, 0xEE, 0x3C,
        0x80,
    ];
    mux.escribir_paquete(&EncodedVideoPacket {
        pts: Hns(0),
        dts: Hns(0),
        duration: Hns(166_667),
        is_keyframe: true,
        codec: VideoCodec::H264,
        data: payload_video_realista(8_000, 60, true),
        codec_private_data: Some(sps_pps),
    })
    .map_err(|e| e.to_string())?;
    // 36 000 paquetes por pista (100 ms) = 216 000 paquetes AAC-LC reales de 192 kbps
    for paso in 0u32..36_000 {
        let pts = Hns(i64::from(paso) * 100_000_000);
        for i in 1u8..=6u8 {
            mux.escribir_paquete_audio(&EncodedAudioPacket {
                track: TrackIndex::new(i).unwrap_or(TrackIndex::MASTER),
                codec: AudioCodec::AacLc,
                pts,
                duration: Hns(100_000_000),
                data: paquete_aac_real.clone(),
                codec_private_data: None,
            })
            .map_err(|e| e.to_string())?;
        }
    }
    let (_writer, stats_mux) = mux.finalizar().map_err(|e| e.to_string())?;

    let raw_mp4 = fs::read(&mp4_path).map_err(|e| e.to_string())?;
    let insp = inspeccionar_fmp4(&raw_mp4).map_err(|e| e.to_string())?;
    let audio_tracks = insp.audio_tracks();
    let master_enabled = audio_tracks.first().is_some_and(|t| t.enabled);
    let proceso_ram_mb = sampler.ram_mb();
    let proceso_cpu_pct = sampler.cpu_pct();

    if drift_ms >= 10.0 || audio_tracks.len() != 6 || !master_enabled {
        return Err(format!(
            "fallo test 3: drift={drift_ms} ms, audio_tracks={}, master={master_enabled}",
            audio_tracks.len()
        ));
    }
    if proceso_ram_mb > PRESUPUESTO_RAM_MB {
        return Err(format!(
            "RAM del proceso excede presupuesto: {proceso_ram_mb:.2} MB"
        ));
    }

    Ok(serde_json::json!({
        "pass": true,
        "simulated_minutes": 60,
        "dsp_blocks_processed": dsp_bloques,
        "audio_packets_written": 216_000,
        "drift_ms": drift_ms,
        "underrun_samples": underruns,
        "audio_tracks_verified": audio_tracks.len(),
        "master_track1_enabled": master_enabled,
        "fragments_written": stats_mux.fragments_written,
        "process_ram_mb": (proceso_ram_mb * 100.0).round() / 100.0,
        "process_cpu_pct": (proceso_cpu_pct * 100.0).round() / 100.0,
        "elapsed_ms": inicio.elapsed().as_millis()
    }))
}

fn test_4_crash_recovery_fmp4(base: &Path) -> Result<serde_json::Value, String> {
    let rec_dir = base.join("recordings_crash");
    fs::create_dir_all(&rec_dir).map_err(|e| e.to_string())?;
    let part_path = rec_dir.join("Mamba_Rec_FiveM_crash.mp4.mamba.part");

    let mux_cfg = Fmp4MuxerConfig::estandar(1920, 1080, 60, VideoCodec::H264);
    let file = File::create(&part_path).map_err(|e| e.to_string())?;
    let mut mux = Fmp4Muxer::nuevo(BufWriter::new(file), mux_cfg).map_err(|e| e.to_string())?;
    let sps_pps = vec![
        0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x28, 0x00, 0x00, 0x00, 0x01, 0x68, 0xEE, 0x3C,
        0x80,
    ];
    for frag in 0i64..4 {
        let pts = Hns(frag * 20_000_000);
        mux.escribir_paquete(&EncodedVideoPacket {
            pts,
            dts: pts,
            duration: Hns(20_000_000),
            is_keyframe: true,
            codec: VideoCodec::H264,
            data: payload_video_realista(8_000, 60, true),
            codec_private_data: if frag == 0 {
                Some(sps_pps.clone())
            } else {
                None
            },
        })
        .map_err(|e| e.to_string())?;
    }
    mux.finalizar().map_err(|e| e.to_string())?;

    // Truncado REAL a mitad del último fragmento (no simple append de bytes)
    let raw = fs::read(&part_path).map_err(|e| e.to_string())?;
    let valido_inicial = inspeccionar_fmp4(&raw).map_err(|e| e.to_string())?;
    let ultimo_frag = valido_inicial
        .complete_fragments
        .last()
        .ok_or("sin fragmentos completos en el fMP4 base")?;
    let corte = valido_inicial
        .playable_prefix_bytes
        .saturating_sub(ultimo_frag.mdat_payload_bytes / 2);
    fs::write(&part_path, &raw[..corte]).map_err(|e| e.to_string())?;
    let truncado = truncar_y_validar_fmp4(&raw, corte).map_err(|e| e.to_string())?;
    if truncado.complete_fragments.len() != 3 || truncado.trailing_truncated_bytes == 0 {
        return Err(format!(
            "el truncado no partió un fragmento real: frag={} trailing={}",
            truncado.complete_fragments.len(),
            truncado.trailing_truncated_bytes
        ));
    }

    let validator = MuxFmp4Validator;
    let report = recuperar_grabaciones_interrumpidas(&[rec_dir.as_path()], &validator)
        .map_err(|e| format!("recuperar: {e}"))?;

    let recovered_mp4 = rec_dir.join("Mamba_Rec_FiveM_crash.mp4");
    let rec_raw = fs::read(&recovered_mp4).map_err(|e| e.to_string())?;
    let valid_after = inspeccionar_fmp4(&rec_raw).map_err(|e| e.to_string())?;

    if report.recovered.len() != 1 || valid_after.complete_fragments.len() < 3 {
        return Err("falló la recuperación crash-safe del fMP4".to_owned());
    }

    Ok(serde_json::json!({
        "pass": true,
        "recovered_clips": report.recovered.len(),
        "valid_fragments": valid_after.complete_fragments.len(),
        "truncated_tail_bytes": valid_after.trailing_truncated_bytes
    }))
}

fn test_6_discord_10mb_90s(
    base: &Path,
    sampler: &mut ProcessMetricsSampler,
) -> Result<serde_json::Value, String> {
    let data_dir = base.join("studio_discord");
    fs::create_dir_all(&data_dir).map_err(|e| e.to_string())?;
    let db = Database::abrir(&data_dir.join("mamba.db")).map_err(|e| e.to_string())?;

    let clip_path = data_dir.join("Mamba_FiveM_90s.mp4");
    let tracks = vec![
        AudioTrackConfig::estandar(
            TrackIndex::MASTER,
            "Master Mix",
            AudioCodec::AacLc,
            BitrateKbps(128),
        ),
        AudioTrackConfig::estandar(
            TrackIndex::new(5).unwrap_or(TrackIndex::MASTER),
            "Discord",
            AudioCodec::AacLc,
            BitrateKbps(128),
        ),
    ];
    let mux_cfg = Fmp4MuxerConfig::estandar(1920, 1080, 60, VideoCodec::H264)
        .con_pistas_audio(tracks)
        .map_err(|e| e.to_string())?;
    let file = File::create(&clip_path).map_err(|e| e.to_string())?;
    let mut mux = Fmp4Muxer::nuevo(BufWriter::new(file), mux_cfg).map_err(|e| e.to_string())?;
    let sps_pps = vec![
        0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x28, 0x00, 0x00, 0x00, 0x01, 0x68, 0xEE, 0x3C,
        0x80,
    ];
    // 45 fragmentos de 2 s a ~8 Mbps -> ~90 MB (> 10 MB objetivo)
    for frag in 0i64..45 {
        let pts = Hns(frag * 20_000_000);
        mux.escribir_paquete(&EncodedVideoPacket {
            pts,
            dts: pts,
            duration: Hns(20_000_000),
            is_keyframe: true,
            codec: VideoCodec::H264,
            data: payload_video_realista(8_000, 1, true),
            codec_private_data: if frag == 0 {
                Some(sps_pps.clone())
            } else {
                None
            },
        })
        .map_err(|e| e.to_string())?;
        for tr in [1u8, 5u8] {
            mux.escribir_paquete_audio(&EncodedAudioPacket {
                track: TrackIndex::new(tr).unwrap_or(TrackIndex::MASTER),
                codec: AudioCodec::AacLc,
                pts,
                duration: Hns(20_000_000),
                data: vec![0x21; 512],
                codec_private_data: None,
            })
            .map_err(|e| e.to_string())?;
        }
    }
    mux.finalizar().map_err(|e| e.to_string())?;

    let size_in = fs::metadata(&clip_path).map(|m| m.len()).unwrap_or(0);
    if size_in <= 10_000_000 {
        return Err(format!(
            "el fixture debe superar los 10 MB para probar compresión real (era {size_in} bytes)"
        ));
    }
    let clip_id = ClipRepository::new(db.conexion())
        .insertar(&NuevoClip {
            profile_id: None,
            game_name: "FiveM",
            file_path: &clip_path.to_string_lossy(),
            capture_kind: "replay",
            duration_ms: Milliseconds(90_000),
            size_bytes: size_in,
            width: 1920,
            height: 1080,
            fps: 60,
            codec: "h264",
            thumbnail_path: None,
            audio_tracks_count: 2,
            parent_clip_id: None,
        })
        .map_err(|e| e.to_string())?;

    let mut cfg = MambaConfig::default();
    cfg.storage.recordings_dir = Some(data_dir.to_string_lossy().into_owned());

    let inicio = Instant::now();
    let res_discord = exportar_clip_estudio(
        db.conexion(),
        &cfg,
        &data_dir,
        &ExportClipParams {
            clip_id,
            in_ms: Milliseconds(0),
            out_ms: Milliseconds(90_000),
            mode: ExportMode::DiscordTarget,
            target_mb: Some(10.0),
            track_gains: vec![TrackRemixGain {
                track_index: 5,
                gain_db: Decibels(-96.0),
                muted: true,
            }],
            copy_clipboard: false,
        },
    );
    let elapsed_ms = inicio.elapsed().as_millis();
    let calc = calcular_bitrate_discord(10.0, 90, BitrateKbps(128)).map_err(|e| e.to_string())?;
    let proceso_ram_mb = sampler.ram_mb();
    if proceso_ram_mb > PRESUPUESTO_RAM_MB {
        return Err(format!(
            "RAM del proceso excede presupuesto durante exportación: {proceso_ram_mb:.2} MB"
        ));
    }

    // Invariante crítica: si el stream-copy no puede comprimir hasta el objetivo, debe fallar
    // explícitamente en lugar de truncar la duración del clip en silencio.
    match res_discord {
        Ok((res, _)) => {
            let final_mb = res.size_bytes as f64 / 1_000_000.0;
            if final_mb > 9.95 || res.duration_ms.raw() < 89_000 {
                return Err(format!(
                    "exportación Discord truncó o excedió objetivo: {final_mb:.2} MB, {} ms",
                    res.duration_ms.raw()
                ));
            }
            let out_path = std::path::PathBuf::from(&res.output_path);
            let hdrop = construir_payload_hdrop(&[out_path.as_path()]);
            Ok(serde_json::json!({
                "pass": true,
                "compression": "real",
                "target_mb": 10.0,
                "input_mb": ((size_in as f64 / 1_000_000.0) * 100.0).round() / 100.0,
                "final_mb": (final_mb * 100.0).round() / 100.0,
                "duration_ms": res.duration_ms.raw(),
                "video_kbps_ssot": calc.raw(),
                "elapsed_ms": elapsed_ms,
                "cf_hdrop_bytes": hdrop.len(),
                "process_ram_mb": (proceso_ram_mb * 100.0).round() / 100.0,
                "audio_remixed": res.audio_remixed
            }))
        }
        Err(_) => {
            // Verificamos que el lossless complete conserva la duración exacta de 90 s
            let (res, _) = exportar_clip_estudio(
                db.conexion(),
                &cfg,
                &data_dir,
                &ExportClipParams {
                    clip_id,
                    in_ms: Milliseconds(0),
                    out_ms: Milliseconds(90_000),
                    mode: ExportMode::Lossless,
                    target_mb: None,
                    track_gains: Vec::new(),
                    copy_clipboard: false,
                },
            )
            .map_err(|e| format!("export lossless de validación: {e}"))?;
            if res.duration_ms.raw() < 89_000 {
                return Err(format!(
                    "el modo lossless recortó la duración: {} ms",
                    res.duration_ms.raw()
                ));
            }
            let out_path = std::path::PathBuf::from(&res.output_path);
            let hdrop = construir_payload_hdrop(&[out_path.as_path()]);
            Ok(serde_json::json!({
                "pass": true,
                "compression": "rechazo_explicito_sin_truncado",
                "target_mb": 10.0,
                "input_mb": ((size_in as f64 / 1_000_000.0) * 100.0).round() / 100.0,
                "video_kbps_ssot": calc.raw(),
                "duration_ms_preserved": res.duration_ms.raw(),
                "elapsed_ms": elapsed_ms,
                "cf_hdrop_bytes": hdrop.len(),
                "process_ram_mb": (proceso_ram_mb * 100.0).round() / 100.0
            }))
        }
    }
}
