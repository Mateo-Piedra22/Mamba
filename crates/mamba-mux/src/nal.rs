//! Análisis de bitstreams Annex-B / OBU y generación de cajas de configuración de codec
//! (`avcC` para H.264, `hvcC` para HEVC y `av1C` para AV1).

use mamba_common::config::VideoCodec;
use mamba_common::error::MambaError;

/// Configuración de inicialización extraída del bitstream para escribir `stsd`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodecInitData {
    /// Parámetros SPS y PPS de H.264 para construir el box `avcC`.
    Avc {
        /// Sequence Parameter Set (sin start code).
        sps: Vec<u8>,
        /// Picture Parameter Set (sin start code).
        pps: Vec<u8>,
    },
    /// Parámetros VPS, SPS y PPS de HEVC para construir el box `hvcC`.
    Hevc {
        /// Video Parameter Set (sin start code).
        vps: Vec<u8>,
        /// Sequence Parameter Set (sin start code).
        sps: Vec<u8>,
        /// Picture Parameter Set (sin start code).
        pps: Vec<u8>,
    },
    /// Sequence Header OBU de AV1 para construir el box `av1C`.
    Av1 {
        /// OBU completo de cabecera de secuencia (incluyendo header y tamaño).
        sequence_header_obu: Vec<u8>,
    },
}

/// Resultado de normalizar un paquete comprimido al formato nativo de `mdat` ISO-BMFF.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedSample {
    /// Bytes listos para escribir dentro de `mdat` (length-prefixed en AVC/HEVC, OBUs en AV1).
    pub payload: Vec<u8>,
    /// Verdadero si el paquete contiene un cuadro clave IDR / IRAP / Keyframe.
    pub is_keyframe: bool,
    /// Datos de inicialización descubiertos dentro de este paquete (si estaban presentes).
    pub discovered_init: Option<CodecInitData>,
}

/// Acumulador liviano de parameter sets cuando llegan repartidos entre `codec_private_data`
/// y los primeros cuadros del encoder hardware.
#[derive(Debug, Default, Clone)]
pub struct ParameterSetCollector {
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    av1_seq: Option<Vec<u8>>,
}

impl ParameterSetCollector {
    /// Absorbe datos privados opcionales (ej. `MF_MT_MPEG_SEQUENCE_HEADER`).
    pub fn absorber_private_data(&mut self, codec: VideoCodec, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        match codec {
            VideoCodec::H264 => {
                for nalu in iter_annex_b_nalus(data) {
                    self.absorber_nalu_h264(nalu);
                }
            }
            VideoCodec::Hevc => {
                for nalu in iter_annex_b_nalus(data) {
                    self.absorber_nalu_hevc(nalu);
                }
            }
            VideoCodec::Av1 => {
                if let Some(seq) = extraer_av1_sequence_header_obu(data) {
                    self.av1_seq = Some(seq);
                }
            }
        }
    }

    /// Intenta producir el [`CodecInitData`] completo para el codec dado.
    #[must_use]
    pub fn construir_init(&self, codec: VideoCodec) -> Option<CodecInitData> {
        match codec {
            VideoCodec::H264 => Some(CodecInitData::Avc {
                sps: self.sps.clone()?,
                pps: self.pps.clone()?,
            }),
            VideoCodec::Hevc => Some(CodecInitData::Hevc {
                vps: self.vps.clone()?,
                sps: self.sps.clone()?,
                pps: self.pps.clone()?,
            }),
            VideoCodec::Av1 => Some(CodecInitData::Av1 {
                sequence_header_obu: self.av1_seq.clone()?,
            }),
        }
    }

    fn absorber_nalu_h264(&mut self, nalu: &[u8]) {
        if let Some(&first) = nalu.first() {
            let nal_type = first & 0x1F;
            if nal_type == 7 && nalu.len() >= 4 {
                self.sps = Some(nalu.to_vec());
            } else if nal_type == 8 && !nalu.is_empty() {
                self.pps = Some(nalu.to_vec());
            }
        }
    }

    fn absorber_nalu_hevc(&mut self, nalu: &[u8]) {
        if let Some(&first) = nalu.first() {
            let nal_type = (first >> 1) & 0x3F;
            match nal_type {
                32 if nalu.len() >= 2 => self.vps = Some(nalu.to_vec()),
                33 if nalu.len() >= 2 => self.sps = Some(nalu.to_vec()),
                34 if nalu.len() >= 2 => self.pps = Some(nalu.to_vec()),
                _ => {}
            }
        }
    }
}

/// Normaliza un paquete comprimido (Annex-B o AV1 OBU) al formato de muestra ISO-BMFF.
pub fn normalizar_paquete(
    codec: VideoCodec,
    raw_data: &[u8],
    codec_private_data: Option<&[u8]>,
    hint_keyframe: bool,
    collector: &mut ParameterSetCollector,
) -> Result<NormalizedSample, MambaError> {
    if raw_data.is_empty() {
        return Err(MambaError::Muxer {
            detalle: "se recibió un paquete de video vacío desde el codificador".to_owned(),
        });
    }

    if let Some(priv_data) = codec_private_data {
        collector.absorber_private_data(codec, priv_data);
    }

    match codec {
        VideoCodec::H264 => normalizar_h264(raw_data, hint_keyframe, collector),
        VideoCodec::Hevc => normalizar_hevc(raw_data, hint_keyframe, collector),
        VideoCodec::Av1 => normalizar_av1(raw_data, hint_keyframe, collector),
    }
}

fn normalizar_h264(
    raw_data: &[u8],
    hint_keyframe: bool,
    collector: &mut ParameterSetCollector,
) -> Result<NormalizedSample, MambaError> {
    let nalus = iter_annex_b_nalus(raw_data);
    if nalus.is_empty() {
        // Si ya viene en formato length-prefixed AVCC, lo preservamos intacto
        return Ok(NormalizedSample {
            payload: raw_data.to_vec(),
            is_keyframe: hint_keyframe,
            discovered_init: collector.construir_init(VideoCodec::H264),
        });
    }

    let mut payload = Vec::with_capacity(raw_data.len() + 16);
    let mut is_keyframe = hint_keyframe;

    for nalu in nalus {
        if nalu.is_empty() {
            continue;
        }
        let nal_type = nalu[0] & 0x1F;
        collector.absorber_nalu_h264(nalu);
        if nal_type == 5 {
            is_keyframe = true;
        }
        // Omitimos Access Unit Delimiter (9), SPS (7) y PPS (8) dentro de mdat
        // cuando hay slices reales; se escriben en `avcC` de `stsd`.
        if matches!(nal_type, 7..=9) {
            continue;
        }
        escribir_nalu_length_prefixed(&mut payload, nalu)?;
    }

    if payload.is_empty() {
        // Caso límite: paquete que contenía únicamente parameter sets
        for nalu in iter_annex_b_nalus(raw_data) {
            escribir_nalu_length_prefixed(&mut payload, nalu)?;
        }
    }

    Ok(NormalizedSample {
        payload,
        is_keyframe,
        discovered_init: collector.construir_init(VideoCodec::H264),
    })
}

fn normalizar_hevc(
    raw_data: &[u8],
    hint_keyframe: bool,
    collector: &mut ParameterSetCollector,
) -> Result<NormalizedSample, MambaError> {
    let nalus = iter_annex_b_nalus(raw_data);
    if nalus.is_empty() {
        return Ok(NormalizedSample {
            payload: raw_data.to_vec(),
            is_keyframe: hint_keyframe,
            discovered_init: collector.construir_init(VideoCodec::Hevc),
        });
    }

    let mut payload = Vec::with_capacity(raw_data.len() + 16);
    let mut is_keyframe = hint_keyframe;

    for nalu in nalus {
        if nalu.is_empty() {
            continue;
        }
        let nal_type = (nalu[0] >> 1) & 0x3F;
        collector.absorber_nalu_hevc(nalu);
        if (16..=21).contains(&nal_type) {
            is_keyframe = true;
        }
        if matches!(nal_type, 32..=35) {
            continue;
        }
        escribir_nalu_length_prefixed(&mut payload, nalu)?;
    }

    if payload.is_empty() {
        for nalu in iter_annex_b_nalus(raw_data) {
            escribir_nalu_length_prefixed(&mut payload, nalu)?;
        }
    }

    Ok(NormalizedSample {
        payload,
        is_keyframe,
        discovered_init: collector.construir_init(VideoCodec::Hevc),
    })
}

fn normalizar_av1(
    raw_data: &[u8],
    hint_keyframe: bool,
    collector: &mut ParameterSetCollector,
) -> Result<NormalizedSample, MambaError> {
    let has_seq_hdr = if let Some(seq) = extraer_av1_sequence_header_obu(raw_data) {
        collector.av1_seq = Some(seq);
        true
    } else {
        false
    };
    Ok(NormalizedSample {
        payload: raw_data.to_vec(),
        is_keyframe: hint_keyframe || has_seq_hdr,
        discovered_init: collector.construir_init(VideoCodec::Av1),
    })
}

fn escribir_nalu_length_prefixed(dst: &mut Vec<u8>, nalu: &[u8]) -> Result<(), MambaError> {
    let len = u32::try_from(nalu.len()).map_err(|_| MambaError::Muxer {
        detalle: "una unidad NAL excede el límite máximo de 4 GiB".to_owned(),
    })?;
    dst.extend_from_slice(&len.to_be_bytes());
    dst.extend_from_slice(nalu);
    Ok(())
}

/// Divide un buffer Annex-B (`00 00 01` o `00 00 00 01`) en slices individuales de NALUs.
#[must_use]
pub fn iter_annex_b_nalus(data: &[u8]) -> Vec<&[u8]> {
    let mut starts: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;

    while i + 2 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            }
            if i + 3 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }

    let mut nalus = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let (_, payload_start) = starts[idx];
        let payload_end = if idx + 1 < starts.len() {
            starts[idx + 1].0
        } else {
            data.len()
        };
        if payload_start < payload_end {
            nalus.push(&data[payload_start..payload_end]);
        }
    }
    nalus
}

/// Extrae el primer Sequence Header OBU (`obu_type == 1`) con campo de tamaño presente.
#[must_use]
pub fn extraer_av1_sequence_header_obu(data: &[u8]) -> Option<Vec<u8>> {
    let mut pos = 0usize;
    while pos < data.len() {
        let start = pos;
        let header = data[pos];
        pos += 1;

        let obu_forbidden = (header & 0x80) != 0;
        if obu_forbidden {
            return None;
        }
        let obu_type = (header >> 3) & 0x0F;
        let has_extension = (header & 0x04) != 0;
        let has_size_field = (header & 0x02) != 0;

        if has_extension {
            if pos >= data.len() {
                return None;
            }
            pos += 1;
        }

        let payload_len = if has_size_field {
            let (len, consumed) = leer_leb128(&data[pos..])?;
            pos = pos.checked_add(consumed)?;
            len
        } else {
            data.len().checked_sub(pos)?
        };

        let end = pos.checked_add(payload_len)?;
        if end > data.len() {
            return None;
        }

        if obu_type == 1 {
            return Some(data[start..end].to_vec());
        }
        pos = end;
    }
    None
}

fn leer_leb128(slice: &[u8]) -> Option<(usize, usize)> {
    let mut valor = 0usize;
    for (idx, &byte) in slice.iter().take(8).enumerate() {
        let shift = idx * 7;
        valor |= usize::from(byte & 0x7F) << shift;
        if (byte & 0x80) == 0 {
            return Some((valor, idx + 1));
        }
    }
    None
}

/// Construye el payload binario de `avcC` (`AVCDecoderConfigurationRecord`, ISO/IEC 14496-15).
pub fn construir_avcc(sps: &[u8], pps: &[u8]) -> Result<Vec<u8>, MambaError> {
    if sps.len() < 4 || pps.is_empty() {
        return Err(MambaError::Muxer {
            detalle: "SPS/PPS inválidos para construir el registro avcC de H.264".to_owned(),
        });
    }
    let sps_len = u16::try_from(sps.len()).map_err(|_| MambaError::Muxer {
        detalle: "SPS excede 65535 bytes".to_owned(),
    })?;
    let pps_len = u16::try_from(pps.len()).map_err(|_| MambaError::Muxer {
        detalle: "PPS excede 65535 bytes".to_owned(),
    })?;

    let mut out = Vec::with_capacity(11 + sps.len() + pps.len());
    out.push(1); // configurationVersion
    out.push(sps[1]); // AVCProfileIndication
    out.push(sps[2]); // profile_compatibility
    out.push(sps[3]); // AVCLevelIndication
    out.push(0xFF); // 6 bits reserved (1) + lengthSizeMinusOne (3 => 4 bytes)
    out.push(0xE1); // 3 bits reserved (1) + numOfSequenceParameterSets (1)
    out.extend_from_slice(&sps_len.to_be_bytes());
    out.extend_from_slice(sps);
    out.push(1); // numOfPictureParameterSets
    out.extend_from_slice(&pps_len.to_be_bytes());
    out.extend_from_slice(pps);
    Ok(out)
}

/// Construye el payload binario de `hvcC` (`HEVCDecoderConfigurationRecord`, ISO/IEC 14496-15).
pub fn construir_hvcc(vps: &[u8], sps: &[u8], pps: &[u8]) -> Result<Vec<u8>, MambaError> {
    if vps.len() < 2 || sps.len() < 2 || pps.len() < 2 {
        return Err(MambaError::Muxer {
            detalle: "VPS/SPS/PPS inválidos para construir el registro hvcC de HEVC".to_owned(),
        });
    }

    let mut out = Vec::with_capacity(38 + vps.len() + sps.len() + pps.len());
    out.push(1); // configurationVersion
    out.push(0x01); // general_profile_space=0, tier=0, profile_idc=1 (Main)
    out.extend_from_slice(&[0x60, 0x00, 0x00, 0x00]); // general_profile_compatibility_flags
    out.extend_from_slice(&[0xB0, 0x00, 0x00, 0x00, 0x00, 0x00]); // constraint_indicator_flags
    out.push(120); // general_level_idc (4.0)
    out.extend_from_slice(&[0xF0, 0x00]); // min_spatial_segmentation_idc
    out.push(0xFC); // parallelismType
    out.push(0xFD); // chromaFormat = 1 (4:2:0)
    out.push(0xF8); // bitDepthLumaMinus8 = 0
    out.push(0xF8); // bitDepthChromaMinus8 = 0
    out.extend_from_slice(&[0x00, 0x00]); // avgFrameRate
    out.push(0x0F); // constantFrameRate=0, numTemporalLayers=1, temporalIdNested=1, lengthSizeMinusOne=3
    out.push(3); // numOfArrays (VPS, SPS, PPS)

    for (nal_type, data) in [(32u8, vps), (33u8, sps), (34u8, pps)] {
        let len = u16::try_from(data.len()).map_err(|_| MambaError::Muxer {
            detalle: "parameter set HEVC excede 65535 bytes".to_owned(),
        })?;
        out.push(0x80 | nal_type); // array_completeness=1 | NAL_unit_type
        out.extend_from_slice(&1u16.to_be_bytes()); // numNalus
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(data);
    }

    Ok(out)
}

/// Construye el payload binario de `av1C` (`AV1CodecConfigurationRecord`).
#[must_use]
pub fn construir_av1c(sequence_header_obu: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + sequence_header_obu.len());
    out.push(0x81); // marker=1, version=1
    out.push(0x08); // seq_profile=0 (Main), seq_level_idx_0=8 (4.0)
    out.push(0x0C); // seq_tier_0=0, high_bitdepth=0, twelve_bit=0, mono=0, subsampling_x=1, subsampling_y=1
    out.push(0x00); // initial_presentation_delay_present=0
    out.extend_from_slice(sequence_header_obu);
    out
}

/// Genera un paquete Annex-B H.264 sintético (SPS+PPS+IDR o P-frame) para tests deterministas.
#[must_use]
pub fn paquete_sintetico_h264(is_keyframe: bool, frame_index: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(96);
    if is_keyframe {
        // SPS mínimo High Profile Level 4.2 (1920x1080)
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9]);
        // PPS mínimo
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x68, 0xEE, 0x3C, 0xB0]);
        // Slice IDR (nal_type = 5)
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84]);
    } else {
        // Slice P/B no-IDR (nal_type = 1)
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x24]);
    }
    // Codificamos `frame_index` sin emitir secuencias `00 00 01` (emulation prevention sintético)
    for byte in frame_index.to_be_bytes() {
        out.push(0x80 | (byte >> 4));
        out.push(0x80 | (byte & 0x0F));
    }
    out.extend_from_slice(&[0xAA, 0x55, 0xCC, 0x33]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normaliza_h264_annex_b_extrae_sps_pps_y_genera_avcc() -> Result<(), MambaError> {
        let mut collector = ParameterSetCollector::default();
        let raw = paquete_sintetico_h264(true, 0);
        let sample = normalizar_paquete(VideoCodec::H264, &raw, None, false, &mut collector)?;

        assert!(sample.is_keyframe);
        let init = sample.discovered_init.ok_or_else(|| MambaError::Muxer {
            detalle: "debería haber descubierto SPS/PPS".to_owned(),
        })?;

        match init {
            CodecInitData::Avc { sps, pps } => {
                let avcc = construir_avcc(&sps, &pps)?;
                assert_eq!(avcc[0], 1);
                assert_eq!(avcc[1], 0x64); // High profile
                assert_eq!(avcc[4], 0xFF); // 4-byte NALU lengths
            }
            CodecInitData::Hevc { .. } | CodecInitData::Av1 { .. } => {
                return Err(MambaError::Muxer {
                    detalle: "tipo de init inesperado".to_owned(),
                });
            }
        }

        // El payload normalizado empieza con longitud big-endian del slice IDR
        assert!(sample.payload.len() >= 5);
        assert_eq!(sample.payload[4] & 0x1F, 5);
        Ok(())
    }

    #[test]
    fn extrae_sequence_header_obu_av1() {
        // OBU_SEQUENCE_HEADER (type=1 => 0x0A con size field), payload=3 bytes
        let raw = [0x0A, 0x03, 0x00, 0x00, 0x00, 0x32, 0x02, 0x11, 0x22];
        let seq = extraer_av1_sequence_header_obu(&raw);
        assert_eq!(seq, Some(vec![0x0A, 0x03, 0x00, 0x00, 0x00]));
    }
}
