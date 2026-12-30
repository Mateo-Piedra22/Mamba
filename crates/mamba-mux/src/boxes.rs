//! Serialización ISO-BMFF (ISO/IEC 14496-12 / 14496-15 / 14496-3 / Opus-ISOBMFF)
//! para **Fragmented MP4 (`fMP4`)** con video y hasta 6 pistas de audio simultáneas.
//!
//! Genera:
//! - Segmento de inicialización (`ftyp` + `moov` con `mvhd`, `trak` de video + `trak` de audio
//!   AAC-LC `mp4a`/`esds` u `Opus`/`dOps`, y `mvex/trex`).
//! - Fragmentos independientes (`moof` + `mdat`) multi-`traf` con `tfdt` de 64 bits exacto
//!   (`90_000 Hz` para video, `48_000 Hz` para audio).

use mamba_common::audio::{
    AudioCodec, AudioTrackConfig, aac_lc_48k_stereo_specific_config, opus_48k_stereo_dops_config,
};
use mamba_common::config::VideoCodec;
use mamba_common::constants::{AUDIO_SAMPLE_RATE_HZ, HNS_PER_SECOND};
use mamba_common::error::MambaError;
use mamba_common::media::ChapterBookmark;
use mamba_common::types::{Hns, TrackIndex};

use crate::nal::{CodecInitData, construir_av1c, construir_avcc, construir_hvcc};

/// Escala de tiempo estándar del track de video (`90_000 Hz`).
///
/// Es divisor entero exacto de todas las tasas soportadas (`30`, `60`, `90`, `120`, `144`, `240` FPS),
/// eliminando cualquier error acumulado de redondeo en sesiones de varias horas.
pub const VIDEO_TIMESCALE: u32 = 90_000;

/// Escala de tiempo estándar de las pistas de audio (`48_000 Hz`).
pub const AUDIO_TIMESCALE: u32 = AUDIO_SAMPLE_RATE_HZ;

/// Identificador de la pista de video principal dentro del contenedor `fMP4`.
pub const VIDEO_TRACK_ID: u32 = 1;

/// Bandera de muestra sync (IDR / Keyframe o frame de audio independiente) según `trun`.
pub const SAMPLE_FLAG_KEYFRAME: u32 = 0x0200_0000;

/// Bandera de muestra no-sync (P/B frame dependiente) según ISO/IEC 14496-12 `trun`.
pub const SAMPLE_FLAG_NON_KEYFRAME: u32 = 0x0101_0000;

/// Convierte un [`TrackIndex`] lógico (`1..=6`) al `track_ID` MP4 correspondiente (`2..=7`).
///
/// El `track_ID = 1` está reservado para el video principal; así Track 1 (`Master Mix`)
/// siempre ocupa el `track_ID = 2` (primera pista de audio) y Tracks 2..6 ocupan `3..=7`.
#[must_use]
pub const fn mp4_track_id_para_audio(track: TrackIndex) -> u32 {
    VIDEO_TRACK_ID + (track.raw() as u32)
}

/// Muestra de video o audio lista para empaquetarse en un fragmento `moof` + `mdat`.
#[derive(Debug, Clone)]
pub struct FragmentSample {
    /// Duración de la muestra en ticks del timescale de su pista.
    pub duration_ticks: u32,
    /// Desplazamiento de composición (`PTS - DTS`) en ticks (siempre `0` en audio).
    pub cts_offset_ticks: i32,
    /// Marca si esta muestra es un punto de sincronización (IDR en video o paquete de audio).
    pub is_keyframe: bool,
    /// Payload ya normalizado al formato nativo `mdat`.
    pub payload: Vec<u8>,
}

/// Conjunto de muestras pertenecientes a una pista (`traf`) dentro de un fragmento `fMP4`.
#[derive(Debug, Clone)]
pub struct TrackFragmentData<'a> {
    /// `track_ID` MP4 (`1` para video, `2..=7` para audio Track 1..6).
    pub track_id: u32,
    /// Tiempo base de decodificación (`tfdt`) en ticks de la pista.
    pub base_decode_time_ticks: u64,
    /// Muestras secuenciales de esta pista dentro del fragmento.
    pub samples: &'a [FragmentSample],
}

/// Convierte un timestamp exacto [`Hns`] (`100 ns`) a ticks enteros para cualquier escala de tiempo.
#[must_use]
pub fn hns_a_ticks_con_escala(hns: Hns, timescale: u32) -> u64 {
    if hns.raw() <= 0 || timescale == 0 {
        return 0;
    }
    let numerador = i128::from(hns.raw()) * i128::from(timescale) + i128::from(HNS_PER_SECOND / 2);
    let ticks = numerador / i128::from(HNS_PER_SECOND);
    u64::try_from(ticks).unwrap_or(u64::MAX)
}

/// Convierte un timestamp exacto [`Hns`] (`100 ns`) a ticks enteros de [`VIDEO_TIMESCALE`].
#[must_use]
pub fn hns_a_ticks(hns: Hns) -> u64 {
    hns_a_ticks_con_escala(hns, VIDEO_TIMESCALE)
}

/// Convierte una duración en [`Hns`] a ticks de `u32` (mínimo 1 tick si > 0).
#[must_use]
pub fn hns_duracion_a_ticks_u32(duracion: Hns, default_fps: u32) -> u32 {
    if duracion.raw() <= 0 {
        return VIDEO_TIMESCALE / default_fps.max(1);
    }
    let ticks = hns_a_ticks(duracion);
    u32::try_from(ticks.max(1)).unwrap_or(u32::MAX)
}

/// Construye el segmento de inicialización completo (`ftyp` + `moov`) solo con video (retrocompatible M1).
pub fn construir_segmento_inicial(
    width: u32,
    height: u32,
    fps: u32,
    codec: VideoCodec,
    init_data: &CodecInitData,
    is_hdr: bool,
) -> Result<Vec<u8>, MambaError> {
    construir_segmento_inicial_multipista(width, height, fps, codec, init_data, is_hdr, &[])
}

/// Construye el segmento de inicialización completo (`ftyp` + `moov`) con video y 0..=6 pistas de audio.
pub fn construir_segmento_inicial_multipista(
    width: u32,
    height: u32,
    fps: u32,
    codec: VideoCodec,
    init_data: &CodecInitData,
    is_hdr: bool,
    audio_tracks: &[AudioTrackConfig],
) -> Result<Vec<u8>, MambaError> {
    construir_segmento_inicial_completo(
        width,
        height,
        fps,
        codec,
        init_data,
        is_hdr,
        audio_tracks,
        &[],
    )
}

/// Construye el segmento de inicialización completo (`ftyp` + `moov`) con video, 0..=6 pistas de
/// audio y capítulos opcionales (`udta`/`chpl`) generados a partir de los Bookmarks (`F7`).
#[allow(clippy::too_many_arguments)]
pub fn construir_segmento_inicial_completo(
    width: u32,
    height: u32,
    fps: u32,
    codec: VideoCodec,
    init_data: &CodecInitData,
    is_hdr: bool,
    audio_tracks: &[AudioTrackConfig],
    chapters: &[ChapterBookmark],
) -> Result<Vec<u8>, MambaError> {
    for track in audio_tracks {
        track.validar()?;
    }
    let mut out = Vec::with_capacity(1024 + audio_tracks.len() * 512 + chapters.len() * 64);
    escribir_ftyp(&mut out, codec);
    escribir_moov(
        &mut out,
        width,
        height,
        fps,
        init_data,
        is_hdr,
        audio_tracks,
        chapters,
    )?;
    Ok(out)
}

/// Construye un fragmento independiente crash-safe (`moof` + `mdat`) de una sola pista de video.
pub fn construir_fragmento(
    sequence_number: u32,
    base_decode_time_ticks: u64,
    samples: &[FragmentSample],
) -> Result<Vec<u8>, MambaError> {
    let track = TrackFragmentData {
        track_id: VIDEO_TRACK_ID,
        base_decode_time_ticks,
        samples,
    };
    construir_fragmento_multipista(sequence_number, &[track])
}

/// Construye un fragmento independiente crash-safe (`moof` + `mdat`) con múltiples pistas (`traf`).
///
/// Cada `traf` apunta al desplazamiento exacto de sus muestras dentro del `mdat` contiguo,
/// permitiendo multiplexar video y hasta 6 pistas de audio en un único flush atómico `<= 2 s`.
pub fn construir_fragmento_multipista(
    sequence_number: u32,
    tracks: &[TrackFragmentData<'_>],
) -> Result<Vec<u8>, MambaError> {
    let pistas_activas: Vec<&TrackFragmentData<'_>> =
        tracks.iter().filter(|t| !t.samples.is_empty()).collect();
    if pistas_activas.is_empty() {
        return Err(MambaError::Muxer {
            detalle: "no se puede construir un fragmento fMP4 sin muestras".to_owned(),
        });
    }

    let zero_offsets = vec![0i32; pistas_activas.len()];
    let moof_tam =
        construir_moof_multipista(sequence_number, &pistas_activas, &zero_offsets)?.len();

    let mut offsets = Vec::with_capacity(pistas_activas.len());
    let mut cursor_mdat = moof_tam.checked_add(8).ok_or_else(|| MambaError::Muxer {
        detalle: "tamaño de box moof excede usize".to_owned(),
    })?;
    let mut mdat_payload_len = 0usize;

    for pista in &pistas_activas {
        let offset_i32 = i32::try_from(cursor_mdat).map_err(|_| MambaError::Muxer {
            detalle: "data_offset de traf excede i32".to_owned(),
        })?;
        offsets.push(offset_i32);

        let bytes_pista: usize = pista.samples.iter().map(|s| s.payload.len()).sum();
        cursor_mdat = cursor_mdat
            .checked_add(bytes_pista)
            .ok_or_else(|| MambaError::Muxer {
                detalle: "tamaño acumulado de mdat excede usize".to_owned(),
            })?;
        mdat_payload_len =
            mdat_payload_len
                .checked_add(bytes_pista)
                .ok_or_else(|| MambaError::Muxer {
                    detalle: "tamaño total de mdat excede usize".to_owned(),
                })?;
    }

    let moof = construir_moof_multipista(sequence_number, &pistas_activas, &offsets)?;
    let mdat_total = mdat_payload_len
        .checked_add(8)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| MambaError::Muxer {
            detalle: "tamaño de box mdat excede el límite de 4 GiB".to_owned(),
        })?;

    let mut out = Vec::with_capacity(moof.len() + (mdat_total as usize));
    out.extend_from_slice(&moof);
    out.extend_from_slice(&mdat_total.to_be_bytes());
    out.extend_from_slice(b"mdat");
    for pista in &pistas_activas {
        for sample in pista.samples {
            out.extend_from_slice(&sample.payload);
        }
    }
    Ok(out)
}

fn escribir_ftyp(dst: &mut Vec<u8>, codec: VideoCodec) {
    let mut body = Vec::with_capacity(28);
    body.extend_from_slice(b"isom");
    body.extend_from_slice(&0x0000_0200u32.to_be_bytes());
    body.extend_from_slice(b"isom");
    body.extend_from_slice(b"iso5");
    body.extend_from_slice(b"iso6");
    body.extend_from_slice(b"mp41");
    let codec_brand: &[u8; 4] = match codec {
        VideoCodec::H264 => b"avc1",
        VideoCodec::Hevc => b"hvc1",
        VideoCodec::Av1 => b"av01",
    };
    body.extend_from_slice(codec_brand);
    escribir_box(dst, b"ftyp", &body);
}

#[allow(clippy::too_many_arguments)]
fn escribir_moov(
    dst: &mut Vec<u8>,
    width: u32,
    height: u32,
    fps: u32,
    init_data: &CodecInitData,
    is_hdr: bool,
    audio_tracks: &[AudioTrackConfig],
    chapters: &[ChapterBookmark],
) -> Result<(), MambaError> {
    let max_track_id = audio_tracks
        .iter()
        .map(|t| mp4_track_id_para_audio(t.track))
        .max()
        .unwrap_or(VIDEO_TRACK_ID);

    let mut moov_body = Vec::with_capacity(768 + audio_tracks.len() * 448 + chapters.len() * 64);
    escribir_mvhd(&mut moov_body, max_track_id + 1);
    escribir_trak_video(&mut moov_body, width, height, init_data, is_hdr)?;
    for audio in audio_tracks {
        escribir_trak_audio(&mut moov_body, audio)?;
    }
    escribir_mvex(&mut moov_body, fps, audio_tracks);
    if !chapters.is_empty() {
        escribir_udta_capitulos(&mut moov_body, chapters);
    }
    escribir_box(dst, b"moov", &moov_body);
    Ok(())
}

/// Escribe un box `udta` con sub-box estándar `chpl` (capítulos en unidades de 100 ns,
/// reconocido por VLC, mpv, FFmpeg y editores NLE).
fn escribir_udta_capitulos(dst: &mut Vec<u8>, chapters: &[ChapterBookmark]) {
    let cantidad = chapters.len().min(255);
    let mut chpl = Vec::with_capacity(9 + cantidad * 40);
    chpl.push(1); // version = 1 (soporta count de 32 bits)
    chpl.extend_from_slice(&[0, 0, 0]); // flags
    chpl.extend_from_slice(&0u32.to_be_bytes()); // reserved
    chpl.push(u8::try_from(cantidad).unwrap_or(u8::MAX));

    for cap in chapters.iter().take(cantidad) {
        let start_hns = u64::try_from(cap.timestamp_hns.raw().max(0)).unwrap_or(0);
        chpl.extend_from_slice(&start_hns.to_be_bytes());
        let label_bytes = cap.label.as_bytes();
        // El box `chpl` usa un byte de longitud por etiqueta: cortamos sin partir caracteres UTF-8.
        let label_len = truncar_utf8_a_bytes(label_bytes, 255);
        chpl.push(u8::try_from(label_len).unwrap_or(255));
        chpl.extend_from_slice(&label_bytes[..label_len]);
    }

    let mut udta_body = Vec::with_capacity(chpl.len() + 8);
    escribir_box(&mut udta_body, b"chpl", &chpl);
    escribir_box(dst, b"udta", &udta_body);
}

fn escribir_mvhd(dst: &mut Vec<u8>, next_track_id: u32) {
    let mut body = Vec::with_capacity(108);
    body.extend_from_slice(&0u64.to_be_bytes());
    body.extend_from_slice(&0u64.to_be_bytes());
    body.extend_from_slice(&VIDEO_TIMESCALE.to_be_bytes());
    body.extend_from_slice(&0u64.to_be_bytes());
    body.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    body.extend_from_slice(&0x0100u16.to_be_bytes());
    body.extend_from_slice(&[0u8; 10]);
    escribir_matriz_identidad(&mut body);
    body.extend_from_slice(&[0u8; 24]);
    body.extend_from_slice(&next_track_id.to_be_bytes());
    escribir_full_box(dst, b"mvhd", 1, 0, &body);
}

fn escribir_trak_video(
    dst: &mut Vec<u8>,
    width: u32,
    height: u32,
    init_data: &CodecInitData,
    is_hdr: bool,
) -> Result<(), MambaError> {
    let mut trak_body = Vec::with_capacity(512);
    escribir_tkhd_video(&mut trak_body, width, height);
    escribir_mdia_video(&mut trak_body, width, height, init_data, is_hdr)?;
    escribir_box(dst, b"trak", &trak_body);
    Ok(())
}

fn escribir_tkhd_video(dst: &mut Vec<u8>, width: u32, height: u32) {
    let mut body = Vec::with_capacity(96);
    body.extend_from_slice(&0u64.to_be_bytes());
    body.extend_from_slice(&0u64.to_be_bytes());
    body.extend_from_slice(&VIDEO_TRACK_ID.to_be_bytes());
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(&0u64.to_be_bytes());
    body.extend_from_slice(&[0u8; 8]);
    body.extend_from_slice(&0i16.to_be_bytes());
    body.extend_from_slice(&0i16.to_be_bytes());
    body.extend_from_slice(&0i16.to_be_bytes());
    body.extend_from_slice(&0u16.to_be_bytes());
    escribir_matriz_identidad(&mut body);
    body.extend_from_slice(&(width << 16).to_be_bytes());
    body.extend_from_slice(&(height << 16).to_be_bytes());
    escribir_full_box(dst, b"tkhd", 1, 0x0000_0003, &body);
}

fn escribir_mdia_video(
    dst: &mut Vec<u8>,
    width: u32,
    height: u32,
    init_data: &CodecInitData,
    is_hdr: bool,
) -> Result<(), MambaError> {
    let mut mdia_body = Vec::with_capacity(384);
    escribir_mdhd(&mut mdia_body, VIDEO_TIMESCALE);
    escribir_hdlr(&mut mdia_body, b"vide", "Mamba Video");
    escribir_minf_video(&mut mdia_body, width, height, init_data, is_hdr)?;
    escribir_box(dst, b"mdia", &mdia_body);
    Ok(())
}

fn escribir_trak_audio(dst: &mut Vec<u8>, audio: &AudioTrackConfig) -> Result<(), MambaError> {
    let track_id = mp4_track_id_para_audio(audio.track);
    let mut trak_body = Vec::with_capacity(448);

    // Track 1 (Master Mix) y stems 2..6 habilitados (track_enabled | track_in_movie) con
    // `alternate_group = 0`: todos son seleccionables en el reproductor y ningún player los
    // trata como alternativas mutuamente excluyentes.
    let flags = 0x0000_0003;
    escribir_tkhd_audio(&mut trak_body, track_id, flags);
    escribir_mdia_audio(&mut trak_body, audio)?;
    escribir_box(dst, b"trak", &trak_body);
    Ok(())
}

fn escribir_tkhd_audio(dst: &mut Vec<u8>, track_id: u32, flags: u32) {
    let mut body = Vec::with_capacity(96);
    body.extend_from_slice(&0u64.to_be_bytes());
    body.extend_from_slice(&0u64.to_be_bytes());
    body.extend_from_slice(&track_id.to_be_bytes());
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(&0u64.to_be_bytes());
    body.extend_from_slice(&[0u8; 8]);
    body.extend_from_slice(&0i16.to_be_bytes()); // layer
    body.extend_from_slice(&0i16.to_be_bytes()); // alternate_group = 0: stems visibles/activables en paralelo
    body.extend_from_slice(&0x0100i16.to_be_bytes()); // volume = 1.0 (8.8 fixed)
    body.extend_from_slice(&0u16.to_be_bytes());
    escribir_matriz_identidad(&mut body);
    body.extend_from_slice(&0u32.to_be_bytes()); // width = 0
    body.extend_from_slice(&0u32.to_be_bytes()); // height = 0
    escribir_full_box(dst, b"tkhd", 1, flags, &body);
}

fn escribir_mdia_audio(dst: &mut Vec<u8>, audio: &AudioTrackConfig) -> Result<(), MambaError> {
    let mut mdia_body = Vec::with_capacity(320);
    escribir_mdhd(&mut mdia_body, audio.sample_rate_hz);
    let nombre = if audio.name.trim().is_empty() {
        format!("Track {}", audio.track.raw())
    } else {
        audio.name.clone()
    };
    escribir_hdlr(&mut mdia_body, b"soun", &nombre);
    escribir_minf_audio(&mut mdia_body, audio)?;
    escribir_box(dst, b"mdia", &mdia_body);
    Ok(())
}

fn escribir_mdhd(dst: &mut Vec<u8>, timescale: u32) {
    let mut mdhd = Vec::with_capacity(32);
    mdhd.extend_from_slice(&0u64.to_be_bytes());
    mdhd.extend_from_slice(&0u64.to_be_bytes());
    mdhd.extend_from_slice(&timescale.to_be_bytes());
    mdhd.extend_from_slice(&0u64.to_be_bytes());
    mdhd.extend_from_slice(&0x55C4u16.to_be_bytes()); // language = "und"
    mdhd.extend_from_slice(&0u16.to_be_bytes());
    escribir_full_box(dst, b"mdhd", 1, 0, &mdhd);
}

fn escribir_hdlr(dst: &mut Vec<u8>, handler_type: &[u8; 4], name: &str) {
    let mut hdlr = Vec::with_capacity(24 + name.len() + 1);
    hdlr.extend_from_slice(&0u32.to_be_bytes());
    hdlr.extend_from_slice(handler_type);
    hdlr.extend_from_slice(&[0u8; 12]);
    hdlr.extend_from_slice(name.as_bytes());
    hdlr.push(0);
    escribir_full_box(dst, b"hdlr", 0, 0, &hdlr);
}

fn escribir_dinf(dst: &mut Vec<u8>) {
    let mut url_box = Vec::with_capacity(12);
    escribir_full_box(&mut url_box, b"url ", 0, 1, &[]);
    let mut dref_body = Vec::with_capacity(16);
    dref_body.extend_from_slice(&1u32.to_be_bytes());
    dref_body.extend_from_slice(&url_box);
    let mut dinf_body = Vec::with_capacity(28);
    escribir_full_box(&mut dinf_body, b"dref", 0, 0, &dref_body);
    escribir_box(dst, b"dinf", &dinf_body);
}

fn escribir_tablas_vacias_fmp4(stbl_body: &mut Vec<u8>) {
    escribir_full_box(stbl_body, b"stts", 0, 0, &0u32.to_be_bytes());
    escribir_full_box(stbl_body, b"stsc", 0, 0, &0u32.to_be_bytes());
    escribir_full_box(stbl_body, b"stsz", 0, 0, &[0u8; 8]);
    escribir_full_box(stbl_body, b"stco", 0, 0, &0u32.to_be_bytes());
}

fn escribir_minf_video(
    dst: &mut Vec<u8>,
    width: u32,
    height: u32,
    init_data: &CodecInitData,
    is_hdr: bool,
) -> Result<(), MambaError> {
    let mut minf_body = Vec::with_capacity(300);
    escribir_full_box(&mut minf_body, b"vmhd", 0, 1, &[0u8; 8]);
    escribir_dinf(&mut minf_body);
    escribir_stbl_video(&mut minf_body, width, height, init_data, is_hdr)?;
    escribir_box(dst, b"minf", &minf_body);
    Ok(())
}

fn escribir_minf_audio(dst: &mut Vec<u8>, audio: &AudioTrackConfig) -> Result<(), MambaError> {
    let mut minf_body = Vec::with_capacity(256);
    escribir_full_box(&mut minf_body, b"smhd", 0, 0, &[0u8; 4]);
    escribir_dinf(&mut minf_body);
    escribir_stbl_audio(&mut minf_body, audio)?;
    escribir_box(dst, b"minf", &minf_body);
    Ok(())
}

fn escribir_stbl_video(
    dst: &mut Vec<u8>,
    width: u32,
    height: u32,
    init_data: &CodecInitData,
    is_hdr: bool,
) -> Result<(), MambaError> {
    let mut stbl_body = Vec::with_capacity(256);

    let mut sample_entry = Vec::with_capacity(160);
    let (fourcc, config_fourcc, config_bytes): (&[u8; 4], &[u8; 4], Vec<u8>) = match init_data {
        CodecInitData::Avc { sps, pps } => (b"avc1", b"avcC", construir_avcc(sps, pps)?),
        CodecInitData::Hevc { vps, sps, pps } => (b"hvc1", b"hvcC", construir_hvcc(vps, sps, pps)?),
        CodecInitData::Av1 {
            sequence_header_obu,
        } => (b"av01", b"av1C", construir_av1c(sequence_header_obu)),
    };

    let width_u16 = u16::try_from(width).map_err(|_| MambaError::Muxer {
        detalle: format!("ancho {width} excede u16 en VisualSampleEntry"),
    })?;
    let height_u16 = u16::try_from(height).map_err(|_| MambaError::Muxer {
        detalle: format!("alto {height} excede u16 en VisualSampleEntry"),
    })?;

    sample_entry.extend_from_slice(&[0u8; 6]);
    sample_entry.extend_from_slice(&1u16.to_be_bytes());
    sample_entry.extend_from_slice(&[0u8; 16]);
    sample_entry.extend_from_slice(&width_u16.to_be_bytes());
    sample_entry.extend_from_slice(&height_u16.to_be_bytes());
    sample_entry.extend_from_slice(&0x0048_0000u32.to_be_bytes());
    sample_entry.extend_from_slice(&0x0048_0000u32.to_be_bytes());
    sample_entry.extend_from_slice(&0u32.to_be_bytes());
    sample_entry.extend_from_slice(&1u16.to_be_bytes());
    sample_entry.extend_from_slice(&[0u8; 32]);
    sample_entry.extend_from_slice(&0x0018u16.to_be_bytes());
    sample_entry.extend_from_slice(&(-1i16).to_be_bytes());

    escribir_box(&mut sample_entry, config_fourcc, &config_bytes);

    let mut colr = Vec::with_capacity(11);
    colr.extend_from_slice(b"nclx");
    if is_hdr {
        colr.extend_from_slice(&9u16.to_be_bytes());
        colr.extend_from_slice(&16u16.to_be_bytes());
        colr.extend_from_slice(&9u16.to_be_bytes());
    } else {
        colr.extend_from_slice(&1u16.to_be_bytes());
        colr.extend_from_slice(&1u16.to_be_bytes());
        colr.extend_from_slice(&1u16.to_be_bytes());
    }
    colr.push(0x00);
    escribir_box(&mut sample_entry, b"colr", &colr);

    let mut stsd_body = Vec::with_capacity(sample_entry.len() + 12);
    stsd_body.extend_from_slice(&1u32.to_be_bytes());
    escribir_box(&mut stsd_body, fourcc, &sample_entry);
    escribir_full_box(&mut stbl_body, b"stsd", 0, 0, &stsd_body);

    escribir_tablas_vacias_fmp4(&mut stbl_body);
    escribir_box(dst, b"stbl", &stbl_body);
    Ok(())
}

fn escribir_stbl_audio(dst: &mut Vec<u8>, audio: &AudioTrackConfig) -> Result<(), MambaError> {
    let mut stbl_body = Vec::with_capacity(224);

    // AudioSampleEntry (ISO/IEC 14496-12)
    let mut sample_entry = Vec::with_capacity(96);
    sample_entry.extend_from_slice(&[0u8; 6]); // reserved
    sample_entry.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    sample_entry.extend_from_slice(&[0u8; 8]); // reserved[2]
    sample_entry.extend_from_slice(&audio.channels.to_be_bytes());
    sample_entry.extend_from_slice(&16u16.to_be_bytes()); // samplesize = 16 bits
    sample_entry.extend_from_slice(&0u16.to_be_bytes()); // pre_defined
    sample_entry.extend_from_slice(&0u16.to_be_bytes()); // reserved
    sample_entry.extend_from_slice(&(audio.sample_rate_hz << 16).to_be_bytes()); // 16.16 fixed

    let default_aac = aac_lc_48k_stereo_specific_config();
    let default_opus = opus_48k_stereo_dops_config();
    let bitrate_bps = audio.bitrate_kbps.raw().saturating_mul(1_000);
    let fourcc: &[u8; 4] = match audio.codec {
        AudioCodec::AacLc => {
            let asc = if audio.codec_private_data.is_empty() {
                default_aac.as_slice()
            } else {
                audio.codec_private_data.as_slice()
            };
            let esds_body =
                construir_esds_aac(mp4_track_id_para_audio(audio.track), bitrate_bps, asc)?;
            escribir_full_box(&mut sample_entry, b"esds", 0, 0, &esds_body);
            escribir_btrt(&mut sample_entry, bitrate_bps);
            b"mp4a"
        }
        AudioCodec::Opus => {
            let dops = if audio.codec_private_data.len() >= 11 {
                audio.codec_private_data.as_slice()
            } else {
                default_opus.as_slice()
            };
            escribir_box(&mut sample_entry, b"dOps", dops);
            escribir_btrt(&mut sample_entry, bitrate_bps);
            b"Opus"
        }
    };

    let mut stsd_body = Vec::with_capacity(sample_entry.len() + 12);
    stsd_body.extend_from_slice(&1u32.to_be_bytes());
    escribir_box(&mut stsd_body, fourcc, &sample_entry);
    escribir_full_box(&mut stbl_body, b"stsd", 0, 0, &stsd_body);

    escribir_tablas_vacias_fmp4(&mut stbl_body);
    escribir_box(dst, b"stbl", &stbl_body);
    Ok(())
}

/// Escribe un box `btrt` estándar (bufferSizeDB = 0, maxBitrate = avgBitrate = `bitrate_bps`).
fn escribir_btrt(dst: &mut Vec<u8>, bitrate_bps: u32) {
    let mut btrt = Vec::with_capacity(12);
    btrt.extend_from_slice(&0u32.to_be_bytes());
    btrt.extend_from_slice(&bitrate_bps.to_be_bytes());
    btrt.extend_from_slice(&bitrate_bps.to_be_bytes());
    escribir_box(dst, b"btrt", &btrt);
}

/// Escribe una longitud de descriptor MPEG-4 con codificación variable (1..=4 bytes de 7 bits).
fn escribir_longitud_descriptor(out: &mut Vec<u8>, len: usize) {
    let mut bytes = [0u8; 4];
    let mut n = 0usize;
    let mut valor = len;
    loop {
        bytes[n] = u8::try_from(valor & 0x7F).unwrap_or(0);
        valor >>= 7;
        n += 1;
        if valor == 0 || n == 4 {
            break;
        }
    }
    for i in (0..n).rev() {
        let mut b = bytes[i];
        if i != 0 {
            b |= 0x80;
        }
        out.push(b);
    }
}

/// Devuelve el mayor prefijo de `bytes` de longitud <= `max` que no parte un carácter UTF-8.
fn truncar_utf8_a_bytes(bytes: &[u8], max: usize) -> usize {
    if bytes.len() <= max {
        return bytes.len();
    }
    let mut len = max;
    while len > 0 && (bytes[len] & 0xC0) == 0x80 {
        len -= 1;
    }
    len
}

/// Construye el cuerpo `ES_Descriptor` (ISO/IEC 14496-1) para AAC-LC dentro del box `esds`.
fn construir_esds_aac(
    es_id: u32,
    bitrate_bps: u32,
    audio_specific_config: &[u8],
) -> Result<Vec<u8>, MambaError> {
    if audio_specific_config.len() > 512 {
        return Err(MambaError::Muxer {
            detalle: "AudioSpecificConfig AAC-LC excede el límite esperado de 512 bytes".to_owned(),
        });
    }

    // DecoderSpecificInfo (tag 0x05)
    let mut dec_spec = Vec::with_capacity(5 + audio_specific_config.len());
    dec_spec.push(0x05);
    escribir_longitud_descriptor(&mut dec_spec, audio_specific_config.len());
    dec_spec.extend_from_slice(audio_specific_config);

    // DecoderConfigDescriptor (tag 0x04)
    let dec_cfg_payload_len = 13 + dec_spec.len();
    let mut dec_cfg = Vec::with_capacity(5 + dec_cfg_payload_len);
    dec_cfg.push(0x04);
    escribir_longitud_descriptor(&mut dec_cfg, dec_cfg_payload_len);
    dec_cfg.push(0x40); // objectTypeIndication = Audio ISO/IEC 14496-3 (MPEG-4 Audio)
    dec_cfg.push(0x15); // streamType = 0x05 (AudioStream) << 2 | upstream=0 | reserved=1
    dec_cfg.extend_from_slice(&[0x00, 0x00, 0x00]); // bufferSizeDB
    dec_cfg.extend_from_slice(&bitrate_bps.to_be_bytes()); // maxBitrate
    dec_cfg.extend_from_slice(&bitrate_bps.to_be_bytes()); // avgBitrate
    dec_cfg.extend_from_slice(&dec_spec);

    // SLConfigDescriptor (tag 0x06)
    let sl_cfg = [0x06u8, 0x01, 0x02];

    // ES_Descriptor (tag 0x03)
    let es_payload_len = 3 + dec_cfg.len() + sl_cfg.len();
    let es_id_u16 = u16::try_from(es_id).unwrap_or(2);
    let mut out = Vec::with_capacity(5 + es_payload_len);
    out.push(0x03);
    escribir_longitud_descriptor(&mut out, es_payload_len);
    out.extend_from_slice(&es_id_u16.to_be_bytes());
    out.push(0x00); // flags
    out.extend_from_slice(&dec_cfg);
    out.extend_from_slice(&sl_cfg);
    Ok(out)
}

fn escribir_mvex(dst: &mut Vec<u8>, fps: u32, audio_tracks: &[AudioTrackConfig]) {
    let mut mvex_body = Vec::with_capacity(32 * (1 + audio_tracks.len()));

    // trex de video
    let mut trex_vid = Vec::with_capacity(20);
    trex_vid.extend_from_slice(&VIDEO_TRACK_ID.to_be_bytes());
    trex_vid.extend_from_slice(&1u32.to_be_bytes());
    trex_vid.extend_from_slice(&(VIDEO_TIMESCALE / fps.max(1)).to_be_bytes());
    trex_vid.extend_from_slice(&0u32.to_be_bytes());
    trex_vid.extend_from_slice(&SAMPLE_FLAG_NON_KEYFRAME.to_be_bytes());
    escribir_full_box(&mut mvex_body, b"trex", 0, 0, &trex_vid);

    // trex por cada pista de audio
    for audio in audio_tracks {
        let mut trex_aud = Vec::with_capacity(20);
        trex_aud.extend_from_slice(&mp4_track_id_para_audio(audio.track).to_be_bytes());
        trex_aud.extend_from_slice(&1u32.to_be_bytes());
        trex_aud.extend_from_slice(&audio.codec.frame_samples_48k().to_be_bytes());
        trex_aud.extend_from_slice(&0u32.to_be_bytes());
        trex_aud.extend_from_slice(&SAMPLE_FLAG_KEYFRAME.to_be_bytes());
        escribir_full_box(&mut mvex_body, b"trex", 0, 0, &trex_aud);
    }

    escribir_box(dst, b"mvex", &mvex_body);
}

fn construir_moof_multipista(
    sequence_number: u32,
    pistas: &[&TrackFragmentData<'_>],
    offsets: &[i32],
) -> Result<Vec<u8>, MambaError> {
    let mut moof_body = Vec::with_capacity(64 + pistas.len() * 128);
    escribir_full_box(
        &mut moof_body,
        b"mfhd",
        0,
        0,
        &sequence_number.to_be_bytes(),
    );

    for (idx, pista) in pistas.iter().enumerate() {
        let data_offset = offsets.get(idx).copied().unwrap_or(0);
        escribir_traf(&mut moof_body, pista, data_offset)?;
    }

    let mut moof = Vec::with_capacity(moof_body.len() + 8);
    escribir_box(&mut moof, b"moof", &moof_body);
    Ok(moof)
}

fn escribir_traf(
    moof_body: &mut Vec<u8>,
    pista: &TrackFragmentData<'_>,
    data_offset: i32,
) -> Result<(), MambaError> {
    let sample_count = u32::try_from(pista.samples.len()).map_err(|_| MambaError::Muxer {
        detalle: "la cantidad de muestras por fragmento excede u32".to_owned(),
    })?;
    let tiene_cts = pista.samples.iter().any(|s| s.cts_offset_ticks != 0);

    let mut traf_body = Vec::with_capacity(48 + pista.samples.len() * 16);

    // tfhd (flags = 0x020000: default-base-is-moof)
    escribir_full_box(
        &mut traf_body,
        b"tfhd",
        0,
        0x02_0000,
        &pista.track_id.to_be_bytes(),
    );

    // tfdt (version 1: baseMediaDecodeTime de 64 bits)
    escribir_full_box(
        &mut traf_body,
        b"tfdt",
        1,
        0,
        &pista.base_decode_time_ticks.to_be_bytes(),
    );

    let mut trun_flags: u32 = 0x00_0001 | 0x00_0100 | 0x00_0200 | 0x00_0400;
    if tiene_cts {
        trun_flags |= 0x00_0800;
    }
    let trun_version: u8 = u8::from(tiene_cts);

    let mut trun_body = Vec::with_capacity(8 + pista.samples.len() * 16);
    trun_body.extend_from_slice(&sample_count.to_be_bytes());
    trun_body.extend_from_slice(&data_offset.to_be_bytes());
    for s in pista.samples {
        let size = u32::try_from(s.payload.len()).map_err(|_| MambaError::Muxer {
            detalle: "el tamaño de una muestra excede u32".to_owned(),
        })?;
        let flags = if s.is_keyframe {
            SAMPLE_FLAG_KEYFRAME
        } else {
            SAMPLE_FLAG_NON_KEYFRAME
        };
        trun_body.extend_from_slice(&s.duration_ticks.to_be_bytes());
        trun_body.extend_from_slice(&size.to_be_bytes());
        trun_body.extend_from_slice(&flags.to_be_bytes());
        if tiene_cts {
            trun_body.extend_from_slice(&s.cts_offset_ticks.to_be_bytes());
        }
    }
    escribir_full_box(
        &mut traf_body,
        b"trun",
        trun_version,
        trun_flags,
        &trun_body,
    );

    escribir_box(moof_body, b"traf", &traf_body);
    Ok(())
}

fn escribir_matriz_identidad(dst: &mut Vec<u8>) {
    let matriz: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];
    for val in matriz {
        dst.extend_from_slice(&val.to_be_bytes());
    }
}

fn escribir_box(dst: &mut Vec<u8>, fourcc: &[u8; 4], body: &[u8]) {
    let body_len = u64::try_from(body.len()).unwrap_or(u64::MAX);
    let normal = body_len.saturating_add(8);
    if normal <= u64::from(u32::MAX) {
        dst.extend_from_slice(&(normal as u32).to_be_bytes());
        dst.extend_from_slice(fourcc);
    } else {
        // Box con largesize de 64 bits (ISO/IEC 14496-12): size=1 + tipo + 8 bytes de tamaño.
        dst.extend_from_slice(&1u32.to_be_bytes());
        dst.extend_from_slice(fourcc);
        dst.extend_from_slice(&body_len.saturating_add(16).to_be_bytes());
    }
    dst.extend_from_slice(body);
}

fn escribir_full_box(dst: &mut Vec<u8>, fourcc: &[u8; 4], version: u8, flags: u32, body: &[u8]) {
    let body_len = u64::try_from(body.len()).unwrap_or(u64::MAX);
    let normal = body_len.saturating_add(12);
    let vf = (u32::from(version) << 24) | (flags & 0x00FF_FFFF);
    if normal <= u64::from(u32::MAX) {
        dst.extend_from_slice(&(normal as u32).to_be_bytes());
        dst.extend_from_slice(fourcc);
        dst.extend_from_slice(&vf.to_be_bytes());
    } else {
        dst.extend_from_slice(&1u32.to_be_bytes());
        dst.extend_from_slice(fourcc);
        dst.extend_from_slice(&body_len.saturating_add(20).to_be_bytes());
        dst.extend_from_slice(&vf.to_be_bytes());
    }
    dst.extend_from_slice(body);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversion_hns_a_ticks_es_exacta_para_todos_los_fps_soportados() {
        assert_eq!(hns_a_ticks(Hns(10_000_000)), 90_000);
        assert_eq!(hns_a_ticks(Hns(20_000_000)), 180_000);
        assert_eq!(hns_a_ticks(Hns(166_667)), 1_500);
        assert_eq!(hns_a_ticks(Hns(69_444)), 625);
        assert_eq!(hns_a_ticks(Hns(41_667)), 375);
        // Audio 48 kHz: 1 segundo exacto = 48_000 ticks, 20 ms Opus = 960 ticks
        assert_eq!(
            hns_a_ticks_con_escala(Hns(10_000_000), AUDIO_TIMESCALE),
            48_000
        );
        assert_eq!(hns_a_ticks_con_escala(Hns(200_000), AUDIO_TIMESCALE), 960);
    }
}
