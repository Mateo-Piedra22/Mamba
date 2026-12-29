//! Serialización ISO-BMFF (ISO/IEC 14496-12 / 14496-15) para **Fragmented MP4 (`fMP4`)**.
//!
//! Genera:
//! - Segmento de inicialización (`ftyp` + `moov` con `mvhd`, `trak`, `stsd`, `mvex/trex`).
//! - Fragmentos independientes (`moof` + `mdat`) con `tfdt` de 64 bits exacto en escala `90_000 Hz`.

use mamba_common::config::VideoCodec;
use mamba_common::constants::HNS_PER_SECOND;
use mamba_common::error::MambaError;
use mamba_common::types::Hns;

use crate::nal::{CodecInitData, construir_av1c, construir_avcc, construir_hvcc};

/// Escala de tiempo estándar del track de video (`90_000 Hz`).
///
/// Es divisor entero exacto de todas las tasas soportadas (`30`, `60`, `90`, `120`, `144`, `240` FPS),
/// eliminando cualquier error acumulado de redondeo en sesiones de varias horas.
pub const VIDEO_TIMESCALE: u32 = 90_000;

/// Identificador de la pista de video principal dentro del contenedor `fMP4`.
pub const VIDEO_TRACK_ID: u32 = 1;

/// Bandera de muestra sync (IDR / Keyframe) según ISO/IEC 14496-12 `trun`.
pub const SAMPLE_FLAG_KEYFRAME: u32 = 0x0200_0000;

/// Bandera de muestra no-sync (P/B frame dependiente) según ISO/IEC 14496-12 `trun`.
pub const SAMPLE_FLAG_NON_KEYFRAME: u32 = 0x0101_0000;

/// Muestra de video lista para empaquetarse en un fragmento `moof` + `mdat`.
#[derive(Debug, Clone)]
pub struct FragmentSample {
    /// Duración de la muestra en ticks de [`VIDEO_TIMESCALE`] (`90_000 Hz`).
    pub duration_ticks: u32,
    /// Desplazamiento de composición (`PTS - DTS`) en ticks de `90_000 Hz`.
    pub cts_offset_ticks: i32,
    /// Marca si esta muestra es un Keyframe IDR.
    pub is_keyframe: bool,
    /// Payload ya normalizado al formato nativo `mdat` (length-prefixed en AVC/HEVC, OBU en AV1).
    pub payload: Vec<u8>,
}

/// Convierte un timestamp exacto [`Hns`] (`100 ns`) a ticks enteros de [`VIDEO_TIMESCALE`].
#[must_use]
pub fn hns_a_ticks(hns: Hns) -> u64 {
    if hns.raw() <= 0 {
        return 0;
    }
    let numerador =
        i128::from(hns.raw()) * i128::from(VIDEO_TIMESCALE) + i128::from(HNS_PER_SECOND / 2);
    let ticks = numerador / i128::from(HNS_PER_SECOND);
    u64::try_from(ticks).unwrap_or(u64::MAX)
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

/// Construye el segmento de inicialización completo (`ftyp` + `moov`).
pub fn construir_segmento_inicial(
    width: u32,
    height: u32,
    fps: u32,
    codec: VideoCodec,
    init_data: &CodecInitData,
    is_hdr: bool,
) -> Result<Vec<u8>, MambaError> {
    let mut out = Vec::with_capacity(1024);
    escribir_ftyp(&mut out, codec);
    escribir_moov(&mut out, width, height, fps, init_data, is_hdr)?;
    Ok(out)
}

/// Construye un fragmento independiente crash-safe (`moof` + `mdat`).
pub fn construir_fragmento(
    sequence_number: u32,
    base_decode_time_ticks: u64,
    samples: &[FragmentSample],
) -> Result<Vec<u8>, MambaError> {
    if samples.is_empty() {
        return Err(MambaError::Muxer {
            detalle: "no se puede construir un fragmento fMP4 sin muestras".to_owned(),
        });
    }

    let tiene_cts = samples.iter().any(|s| s.cts_offset_ticks != 0);
    let mdat_payload_len: usize = samples.iter().map(|s| s.payload.len()).sum();

    // Primer pase de `moof` con data_offset = 0 para calcular su tamaño exacto
    let moof_tam = construir_moof(
        sequence_number,
        base_decode_time_ticks,
        samples,
        tiene_cts,
        0,
    )?
    .len();

    let data_offset = i32::try_from(moof_tam + 8).map_err(|_| MambaError::Muxer {
        detalle: "tamaño de box moof excede i32".to_owned(),
    })?;

    let moof = construir_moof(
        sequence_number,
        base_decode_time_ticks,
        samples,
        tiene_cts,
        data_offset,
    )?;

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
    for sample in samples {
        out.extend_from_slice(&sample.payload);
    }
    Ok(out)
}

fn escribir_ftyp(dst: &mut Vec<u8>, codec: VideoCodec) {
    let mut body = Vec::with_capacity(28);
    body.extend_from_slice(b"isom"); // major_brand
    body.extend_from_slice(&0x0000_0200u32.to_be_bytes()); // minor_version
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

fn escribir_moov(
    dst: &mut Vec<u8>,
    width: u32,
    height: u32,
    fps: u32,
    init_data: &CodecInitData,
    is_hdr: bool,
) -> Result<(), MambaError> {
    let mut moov_body = Vec::with_capacity(768);
    escribir_mvhd(&mut moov_body);
    escribir_trak(&mut moov_body, width, height, init_data, is_hdr)?;
    escribir_mvex(&mut moov_body, fps);
    escribir_box(dst, b"moov", &moov_body);
    Ok(())
}

fn escribir_mvhd(dst: &mut Vec<u8>) {
    let mut body = Vec::with_capacity(108);
    body.extend_from_slice(&0u64.to_be_bytes()); // creation_time
    body.extend_from_slice(&0u64.to_be_bytes()); // modification_time
    body.extend_from_slice(&VIDEO_TIMESCALE.to_be_bytes());
    body.extend_from_slice(&0u64.to_be_bytes()); // duration (0 = fragmentado)
    body.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    body.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    body.extend_from_slice(&[0u8; 10]); // reserved
    escribir_matriz_identidad(&mut body);
    body.extend_from_slice(&[0u8; 24]); // pre_defined
    body.extend_from_slice(&(VIDEO_TRACK_ID + 1).to_be_bytes()); // next_track_ID
    escribir_full_box(dst, b"mvhd", 1, 0, &body);
}

fn escribir_trak(
    dst: &mut Vec<u8>,
    width: u32,
    height: u32,
    init_data: &CodecInitData,
    is_hdr: bool,
) -> Result<(), MambaError> {
    let mut trak_body = Vec::with_capacity(512);
    escribir_tkhd(&mut trak_body, width, height);
    escribir_mdia(&mut trak_body, width, height, init_data, is_hdr)?;
    escribir_box(dst, b"trak", &trak_body);
    Ok(())
}

fn escribir_tkhd(dst: &mut Vec<u8>, width: u32, height: u32) {
    let mut body = Vec::with_capacity(96);
    body.extend_from_slice(&0u64.to_be_bytes()); // creation_time
    body.extend_from_slice(&0u64.to_be_bytes()); // modification_time
    body.extend_from_slice(&VIDEO_TRACK_ID.to_be_bytes());
    body.extend_from_slice(&0u32.to_be_bytes()); // reserved
    body.extend_from_slice(&0u64.to_be_bytes()); // duration
    body.extend_from_slice(&[0u8; 8]); // reserved
    body.extend_from_slice(&0i16.to_be_bytes()); // layer
    body.extend_from_slice(&0i16.to_be_bytes()); // alternate_group
    body.extend_from_slice(&0i16.to_be_bytes()); // volume (video = 0)
    body.extend_from_slice(&0u16.to_be_bytes()); // reserved
    escribir_matriz_identidad(&mut body);
    body.extend_from_slice(&(width << 16).to_be_bytes()); // fixed 16.16
    body.extend_from_slice(&(height << 16).to_be_bytes()); // fixed 16.16
    // flags: 0x000003 = track_enabled | track_in_movie
    escribir_full_box(dst, b"tkhd", 1, 0x0000_0003, &body);
}

fn escribir_mdia(
    dst: &mut Vec<u8>,
    width: u32,
    height: u32,
    init_data: &CodecInitData,
    is_hdr: bool,
) -> Result<(), MambaError> {
    let mut mdia_body = Vec::with_capacity(384);

    // mdhd (version 1)
    let mut mdhd = Vec::with_capacity(32);
    mdhd.extend_from_slice(&0u64.to_be_bytes()); // creation_time
    mdhd.extend_from_slice(&0u64.to_be_bytes()); // modification_time
    mdhd.extend_from_slice(&VIDEO_TIMESCALE.to_be_bytes());
    mdhd.extend_from_slice(&0u64.to_be_bytes()); // duration
    mdhd.extend_from_slice(&0x55C4u16.to_be_bytes()); // language = "und"
    mdhd.extend_from_slice(&0u16.to_be_bytes());
    escribir_full_box(&mut mdia_body, b"mdhd", 1, 0, &mdhd);

    // hdlr
    let mut hdlr = Vec::with_capacity(36);
    hdlr.extend_from_slice(&0u32.to_be_bytes()); // pre_defined
    hdlr.extend_from_slice(b"vide");
    hdlr.extend_from_slice(&[0u8; 12]); // reserved
    hdlr.extend_from_slice(b"Mamba Video\0");
    escribir_full_box(&mut mdia_body, b"hdlr", 0, 0, &hdlr);

    // minf
    escribir_minf(&mut mdia_body, width, height, init_data, is_hdr)?;
    escribir_box(dst, b"mdia", &mdia_body);
    Ok(())
}

fn escribir_minf(
    dst: &mut Vec<u8>,
    width: u32,
    height: u32,
    init_data: &CodecInitData,
    is_hdr: bool,
) -> Result<(), MambaError> {
    let mut minf_body = Vec::with_capacity(300);

    // vmhd
    let vmhd = [0u8; 8];
    escribir_full_box(&mut minf_body, b"vmhd", 0, 1, &vmhd);

    // dinf -> dref -> url
    let mut url_box = Vec::with_capacity(12);
    escribir_full_box(&mut url_box, b"url ", 0, 1, &[]);
    let mut dref_body = Vec::with_capacity(16);
    dref_body.extend_from_slice(&1u32.to_be_bytes());
    dref_body.extend_from_slice(&url_box);
    let mut dinf_body = Vec::with_capacity(28);
    escribir_full_box(&mut dinf_body, b"dref", 0, 0, &dref_body);
    escribir_box(&mut minf_body, b"dinf", &dinf_body);

    // stbl
    escribir_stbl(&mut minf_body, width, height, init_data, is_hdr)?;
    escribir_box(dst, b"minf", &minf_body);
    Ok(())
}

fn escribir_stbl(
    dst: &mut Vec<u8>,
    width: u32,
    height: u32,
    init_data: &CodecInitData,
    is_hdr: bool,
) -> Result<(), MambaError> {
    let mut stbl_body = Vec::with_capacity(256);

    // stsd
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

    sample_entry.extend_from_slice(&[0u8; 6]); // reserved
    sample_entry.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    sample_entry.extend_from_slice(&[0u8; 16]); // pre_defined + reserved
    sample_entry.extend_from_slice(&width_u16.to_be_bytes());
    sample_entry.extend_from_slice(&height_u16.to_be_bytes());
    sample_entry.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // horizresolution 72 dpi
    sample_entry.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // vertresolution 72 dpi
    sample_entry.extend_from_slice(&0u32.to_be_bytes()); // reserved
    sample_entry.extend_from_slice(&1u16.to_be_bytes()); // frame_count
    sample_entry.extend_from_slice(&[0u8; 32]); // compressorname
    sample_entry.extend_from_slice(&0x0018u16.to_be_bytes()); // depth = 24
    sample_entry.extend_from_slice(&(-1i16).to_be_bytes()); // pre_defined = -1

    escribir_box(&mut sample_entry, config_fourcc, &config_bytes);

    // colr (nclx): Rec.709 para SDR o BT.2020/PQ para HDR10
    let mut colr = Vec::with_capacity(11);
    colr.extend_from_slice(b"nclx");
    if is_hdr {
        colr.extend_from_slice(&9u16.to_be_bytes()); // BT.2020 primaries
        colr.extend_from_slice(&16u16.to_be_bytes()); // SMPTE ST 2084 PQ
        colr.extend_from_slice(&9u16.to_be_bytes()); // BT.2020 NCL matrix
    } else {
        colr.extend_from_slice(&1u16.to_be_bytes()); // BT.709 primaries
        colr.extend_from_slice(&1u16.to_be_bytes()); // BT.709 transfer
        colr.extend_from_slice(&1u16.to_be_bytes()); // BT.709 matrix
    }
    colr.push(0x00); // full_range_flag = 0 (TV/limited NV12 standard)
    escribir_box(&mut sample_entry, b"colr", &colr);

    let mut stsd_body = Vec::with_capacity(sample_entry.len() + 12);
    stsd_body.extend_from_slice(&1u32.to_be_bytes()); // entry_count
    escribir_box(&mut stsd_body, fourcc, &sample_entry);
    escribir_full_box(&mut stbl_body, b"stsd", 0, 0, &stsd_body);

    // Tablas vacías obligatorias para fMP4
    escribir_full_box(&mut stbl_body, b"stts", 0, 0, &0u32.to_be_bytes());
    escribir_full_box(&mut stbl_body, b"stsc", 0, 0, &0u32.to_be_bytes());
    escribir_full_box(&mut stbl_body, b"stsz", 0, 0, &[0u8; 8]);
    escribir_full_box(&mut stbl_body, b"stco", 0, 0, &0u32.to_be_bytes());

    escribir_box(dst, b"stbl", &stbl_body);
    Ok(())
}

fn escribir_mvex(dst: &mut Vec<u8>, fps: u32) {
    let mut trex = Vec::with_capacity(20);
    trex.extend_from_slice(&VIDEO_TRACK_ID.to_be_bytes());
    trex.extend_from_slice(&1u32.to_be_bytes()); // default_sample_description_index
    trex.extend_from_slice(&(VIDEO_TIMESCALE / fps.max(1)).to_be_bytes());
    trex.extend_from_slice(&0u32.to_be_bytes()); // default_sample_size
    trex.extend_from_slice(&SAMPLE_FLAG_NON_KEYFRAME.to_be_bytes());

    let mut mvex_body = Vec::with_capacity(32);
    escribir_full_box(&mut mvex_body, b"trex", 0, 0, &trex);
    escribir_box(dst, b"mvex", &mvex_body);
}

fn construir_moof(
    sequence_number: u32,
    base_decode_time_ticks: u64,
    samples: &[FragmentSample],
    tiene_cts: bool,
    data_offset: i32,
) -> Result<Vec<u8>, MambaError> {
    let sample_count = u32::try_from(samples.len()).map_err(|_| MambaError::Muxer {
        detalle: "la cantidad de muestras por fragmento excede u32".to_owned(),
    })?;

    let mut moof_body = Vec::with_capacity(64 + samples.len() * 16);

    // mfhd
    escribir_full_box(
        &mut moof_body,
        b"mfhd",
        0,
        0,
        &sequence_number.to_be_bytes(),
    );

    // traf
    let mut traf_body = Vec::with_capacity(48 + samples.len() * 16);

    // tfhd (flags = 0x020000: default-base-is-moof)
    escribir_full_box(
        &mut traf_body,
        b"tfhd",
        0,
        0x02_0000,
        &VIDEO_TRACK_ID.to_be_bytes(),
    );

    // tfdt (version 1: baseMediaDecodeTime de 64 bits)
    escribir_full_box(
        &mut traf_body,
        b"tfdt",
        1,
        0,
        &base_decode_time_ticks.to_be_bytes(),
    );

    // trun
    let mut trun_flags: u32 = 0x00_0001 | 0x00_0100 | 0x00_0200 | 0x00_0400;
    if tiene_cts {
        trun_flags |= 0x00_0800;
    }
    let trun_version: u8 = u8::from(tiene_cts);

    let mut trun_body = Vec::with_capacity(8 + samples.len() * 16);
    trun_body.extend_from_slice(&sample_count.to_be_bytes());
    trun_body.extend_from_slice(&data_offset.to_be_bytes());
    for s in samples {
        let size = u32::try_from(s.payload.len()).map_err(|_| MambaError::Muxer {
            detalle: "el tamaño de una muestra de video excede u32".to_owned(),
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

    escribir_box(&mut moof_body, b"traf", &traf_body);

    let mut moof = Vec::with_capacity(moof_body.len() + 8);
    escribir_box(&mut moof, b"moof", &moof_body);
    Ok(moof)
}

fn escribir_matriz_identidad(dst: &mut Vec<u8>) {
    let matriz: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];
    for val in matriz {
        dst.extend_from_slice(&val.to_be_bytes());
    }
}

fn escribir_box(dst: &mut Vec<u8>, fourcc: &[u8; 4], body: &[u8]) {
    let size = u32::try_from(body.len() + 8).unwrap_or(u32::MAX);
    dst.extend_from_slice(&size.to_be_bytes());
    dst.extend_from_slice(fourcc);
    dst.extend_from_slice(body);
}

fn escribir_full_box(dst: &mut Vec<u8>, fourcc: &[u8; 4], version: u8, flags: u32, body: &[u8]) {
    let size = u32::try_from(body.len() + 12).unwrap_or(u32::MAX);
    let vf = (u32::from(version) << 24) | (flags & 0x00FF_FFFF);
    dst.extend_from_slice(&size.to_be_bytes());
    dst.extend_from_slice(fourcc);
    dst.extend_from_slice(&vf.to_be_bytes());
    dst.extend_from_slice(body);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversion_hns_a_ticks_es_exacta_para_todos_los_fps_soportados() {
        // 1 segundo exacto = 10_000_000 HNS = 90_000 ticks
        assert_eq!(hns_a_ticks(Hns(10_000_000)), 90_000);
        // 2 segundos exactos
        assert_eq!(hns_a_ticks(Hns(20_000_000)), 180_000);
        // 1 cuadro a 60 FPS = 166_667 HNS -> 1500 ticks
        assert_eq!(hns_a_ticks(Hns(166_667)), 1_500);
        // 1 cuadro a 144 FPS = 69_444 HNS -> 625 ticks
        assert_eq!(hns_a_ticks(Hns(69_444)), 625);
        // 1 cuadro a 240 FPS = 41_667 HNS -> 375 ticks
        assert_eq!(hns_a_ticks(Hns(41_667)), 375);
    }
}
