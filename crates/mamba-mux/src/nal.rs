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
    conflicto: Option<&'static str>,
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
                    if let Some(previo) = &self.av1_seq
                        && previo != &seq
                    {
                        self.conflicto = Some("secuencia AV1 cambió en mitad del archivo");
                    }
                    self.av1_seq = Some(seq);
                }
            }
        }
    }

    /// Intenta producir el [`CodecInitData`] completo para el codec dado.
    #[must_use]
    pub fn construir_init(&self, codec: VideoCodec) -> Option<CodecInitData> {
        if self.conflicto.is_some() {
            return None;
        }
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

    /// Indica si llegó un parameter set distinto al ya fijado en el `stsd`.
    #[must_use]
    pub fn conflicto_parameter_sets(&self) -> Option<&'static str> {
        self.conflicto
    }

    fn fijar_sin_cambio(
        destino: &mut Option<Vec<u8>>,
        valor: &[u8],
        conflicto: &mut Option<&'static str>,
        etiqueta: &'static str,
    ) {
        if let Some(previo) = destino {
            if previo.as_slice() != valor {
                *conflicto = Some(etiqueta);
            }
        } else {
            *destino = Some(valor.to_vec());
        }
    }

    fn absorber_nalu_h264(&mut self, nalu: &[u8]) {
        if let Some(&first) = nalu.first() {
            let nal_type = first & 0x1F;
            if nal_type == 7 && nalu.len() >= 4 {
                Self::fijar_sin_cambio(
                    &mut self.sps,
                    nalu,
                    &mut self.conflicto,
                    "SPS H.264 cambió en caliente",
                );
            } else if nal_type == 8 && !nalu.is_empty() {
                Self::fijar_sin_cambio(
                    &mut self.pps,
                    nalu,
                    &mut self.conflicto,
                    "PPS H.264 cambió en caliente",
                );
            }
        }
    }

    fn absorber_nalu_hevc(&mut self, nalu: &[u8]) {
        if let Some(&first) = nalu.first() {
            let nal_type = (first >> 1) & 0x3F;
            match nal_type {
                32 if nalu.len() >= 2 => Self::fijar_sin_cambio(
                    &mut self.vps,
                    nalu,
                    &mut self.conflicto,
                    "VPS HEVC cambió en caliente",
                ),
                33 if nalu.len() >= 2 => Self::fijar_sin_cambio(
                    &mut self.sps,
                    nalu,
                    &mut self.conflicto,
                    "SPS HEVC cambió en caliente",
                ),
                34 if nalu.len() >= 2 => Self::fijar_sin_cambio(
                    &mut self.pps,
                    nalu,
                    &mut self.conflicto,
                    "PPS HEVC cambió en caliente",
                ),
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
    if let Some(motivo) = collector.conflicto {
        return Err(MambaError::Muxer {
            detalle: format!(
                "parameter sets incompatibles: {motivo}; se requiere iniciar un archivo nuevo"
            ),
        });
    }

    match codec {
        VideoCodec::H264 => normalizar_h264(raw_data, hint_keyframe, collector),
        VideoCodec::Hevc => normalizar_hevc(raw_data, hint_keyframe, collector),
        VideoCodec::Av1 => normalizar_av1(raw_data, hint_keyframe, collector),
    }
}

fn es_annex_b(data: &[u8]) -> bool {
    buscar_start_code(data, 0).is_some()
}

fn normalizar_h264(
    raw_data: &[u8],
    hint_keyframe: bool,
    collector: &mut ParameterSetCollector,
) -> Result<NormalizedSample, MambaError> {
    if !es_annex_b(raw_data) {
        let (payload, keyframe_avcc) = preservar_avcc_o_nal(raw_data, VideoCodec::H264)?;
        return Ok(NormalizedSample {
            payload,
            is_keyframe: hint_keyframe || keyframe_avcc,
            discovered_init: collector.construir_init(VideoCodec::H264),
        });
    }

    let mut payload = Vec::with_capacity(raw_data.len() + 16);
    let mut is_keyframe = hint_keyframe;
    let mut tuvo_slice = false;
    let mut parameter_sets: Vec<&[u8]> = Vec::new();

    for nalu in iter_annex_b_nalus(raw_data) {
        if nalu.is_empty() {
            continue;
        }
        let nal_type = nalu[0] & 0x1F;
        collector.absorber_nalu_h264(nalu);
        if nal_type == 5 {
            is_keyframe = true;
        }
        if matches!(nal_type, 7..=9) {
            parameter_sets.push(nalu);
            continue;
        }
        tuvo_slice = true;
        escribir_nalu_length_prefixed(&mut payload, nalu)?;
    }

    if !tuvo_slice {
        // Paquete con solo parameter sets: los conservamos en mdat para no perder el acceso inicial.
        for nalu in parameter_sets {
            escribir_nalu_length_prefixed(&mut payload, nalu)?;
        }
    }
    if let Some(motivo) = collector.conflicto {
        return Err(MambaError::Muxer {
            detalle: format!("parameter sets incompatibles: {motivo}"),
        });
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
    if !es_annex_b(raw_data) {
        let (payload, keyframe_avcc) = preservar_avcc_o_nal(raw_data, VideoCodec::Hevc)?;
        return Ok(NormalizedSample {
            payload,
            is_keyframe: hint_keyframe || keyframe_avcc,
            discovered_init: collector.construir_init(VideoCodec::Hevc),
        });
    }

    let mut payload = Vec::with_capacity(raw_data.len() + 16);
    let mut is_keyframe = hint_keyframe;
    let mut tuvo_slice = false;
    let mut parameter_sets: Vec<&[u8]> = Vec::new();

    for nalu in iter_annex_b_nalus(raw_data) {
        if nalu.is_empty() {
            continue;
        }
        let nal_type = (nalu[0] >> 1) & 0x3F;
        collector.absorber_nalu_hevc(nalu);
        if (16..=21).contains(&nal_type) {
            is_keyframe = true;
        }
        if matches!(nal_type, 32..=35) {
            parameter_sets.push(nalu);
            continue;
        }
        tuvo_slice = true;
        escribir_nalu_length_prefixed(&mut payload, nalu)?;
    }
    if !tuvo_slice {
        for nalu in parameter_sets {
            escribir_nalu_length_prefixed(&mut payload, nalu)?;
        }
    }
    if let Some(motivo) = collector.conflicto {
        return Err(MambaError::Muxer {
            detalle: format!("parameter sets incompatibles: {motivo}"),
        });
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
    if let Some(seq) = extraer_av1_sequence_header_obu(raw_data) {
        if let Some(previo) = &collector.av1_seq
            && previo != &seq
        {
            collector.conflicto = Some("secuencia AV1 cambió en caliente");
            return Err(MambaError::Muxer {
                detalle:
                    "secuencia AV1 incompatible en mitad del archivo; se requiere un archivo nuevo"
                        .to_owned(),
            });
        }
        collector.av1_seq = Some(seq);
    }
    let keyframe_obu = av1_tiene_frame_keyframe(raw_data);
    Ok(NormalizedSample {
        payload: raw_data.to_vec(),
        is_keyframe: hint_keyframe || keyframe_obu,
        discovered_init: collector.construir_init(VideoCodec::Av1),
    })
}

fn preservar_avcc_o_nal(raw: &[u8], codec: VideoCodec) -> Result<(Vec<u8>, bool), MambaError> {
    if avcc_valido(raw, codec) {
        let key = avcc_contiene_keyframe(raw, codec);
        return Ok((raw.to_vec(), key));
    }
    let mut out = Vec::with_capacity(raw.len() + 4);
    escribir_nalu_length_prefixed(&mut out, raw)?;
    Ok((out, false))
}

fn avcc_longitud_nalus(data: &[u8]) -> Option<usize> {
    let mut pos = 0usize;
    let mut count = 0usize;
    while pos < data.len() {
        if pos + 4 > data.len() {
            return None;
        }
        let len =
            u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        pos = pos.checked_add(4)?;
        if len == 0 || pos.checked_add(len)? > data.len() {
            return None;
        }
        pos += len;
        count += 1;
    }
    Some(count)
}

fn avcc_valido(data: &[u8], _codec: VideoCodec) -> bool {
    avcc_longitud_nalus(data).is_some_and(|count| count > 0)
}

fn avcc_contiene_keyframe(data: &[u8], codec: VideoCodec) -> bool {
    let mut pos = 0usize;
    while pos + 4 <= data.len() {
        let len =
            u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        pos += 4;
        let Some(end) = pos.checked_add(len) else {
            return false;
        };
        if len == 0 || end > data.len() {
            return false;
        }
        let header = data[pos];
        let key = match codec {
            VideoCodec::H264 => (header & 0x1F) == 5,
            VideoCodec::Hevc => (16..=21).contains(&((header >> 1) & 0x3F)),
            VideoCodec::Av1 => false,
        };
        if key {
            return true;
        }
        pos = end;
    }
    false
}

fn escribir_nalu_length_prefixed(dst: &mut Vec<u8>, nalu: &[u8]) -> Result<(), MambaError> {
    let len = u32::try_from(nalu.len()).map_err(|_| MambaError::Muxer {
        detalle: "una unidad NAL excede el límite máximo de 4 GiB".to_owned(),
    })?;
    dst.extend_from_slice(&len.to_be_bytes());
    dst.extend_from_slice(nalu);
    Ok(())
}

fn buscar_start_code(data: &[u8], desde: usize) -> Option<(usize, usize)> {
    let mut i = desde;
    while i + 2 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                return Some((i, i + 3));
            }
            if i + 3 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                return Some((i, i + 4));
            }
        }
        i += 1;
    }
    None
}

/// Iterador sin alocaciones sobre NALUs Annex-B (`00 00 01` / `00 00 00 01`).
#[derive(Debug, Clone)]
pub struct AnnexBNalus<'a> {
    data: &'a [u8],
    desde: usize,
}

impl<'a> Iterator for AnnexBNalus<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let (_, payload_start) = buscar_start_code(self.data, self.desde)?;
            let next_start = buscar_start_code(self.data, payload_start);
            let payload_end = next_start.map_or(self.data.len(), |(idx, _)| idx);
            self.desde = payload_end;
            if payload_start < payload_end {
                return Some(&self.data[payload_start..payload_end]);
            }
            next_start?;
        }
    }
}

/// Divide un buffer Annex-B (`00 00 01` o `00 00 00 01`) en slices individuales de NALUs.
#[must_use]
pub fn iter_annex_b_nalus(data: &[u8]) -> AnnexBNalus<'_> {
    AnnexBNalus { data, desde: 0 }
}

fn av1_tiene_frame_keyframe(data: &[u8]) -> bool {
    let mut pos = 0usize;
    while pos < data.len() {
        let header = data[pos];
        pos += 1;
        if (header & 0x80) != 0 {
            return false;
        }
        let obu_type = (header >> 3) & 0x0F;
        let has_extension = (header & 0x04) != 0;
        let has_size_field = (header & 0x02) != 0;
        if has_extension {
            if pos >= data.len() {
                return false;
            }
            pos += 1;
        }
        let payload_len = if has_size_field {
            let Some((len, consumed)) = leer_leb128(&data[pos..]) else {
                return false;
            };
            pos = match pos.checked_add(consumed) {
                Some(v) => v,
                None => return false,
            };
            len
        } else {
            match data.len().checked_sub(pos) {
                Some(v) => v,
                None => return false,
            }
        };
        let Some(end) = pos.checked_add(payload_len) else {
            return false;
        };
        if end > data.len() {
            return false;
        }
        if matches!(obu_type, 3 | 6) && payload_len > 0 {
            let first = data[pos];
            let show_existing = (first & 0x80) != 0;
            if !show_existing {
                let frame_type = (first >> 5) & 0x03;
                if frame_type == 0 {
                    return true;
                }
            }
        }
        pos = end;
    }
    false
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

struct BitReader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit: 0 }
    }

    fn read_bits(&mut self, count: u32) -> Option<u64> {
        if count > 64 {
            return None;
        }
        let total_bits = self.data.len().checked_mul(8)?;
        let end = self.bit.checked_add(count as usize)?;
        if end > total_bits {
            return None;
        }
        let mut value = 0u64;
        for _ in 0..count {
            let byte = *self.data.get(self.bit / 8)?;
            let shift = 7 - (self.bit % 8);
            value = (value << 1) | u64::from((byte >> shift) & 1);
            self.bit += 1;
        }
        Some(value)
    }

    fn skip_bits(&mut self, count: u32) -> Option<()> {
        let total_bits = self.data.len().checked_mul(8)?;
        let end = self.bit.checked_add(count as usize)?;
        if end > total_bits {
            return None;
        }
        self.bit = end;
        Some(())
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut leading_zeros = 0u32;
        while self.read_bits(1)? == 0 {
            leading_zeros += 1;
            if leading_zeros > 31 {
                return None;
            }
        }
        if leading_zeros == 0 {
            return Some(0);
        }
        let suffix = self.read_bits(leading_zeros)?;
        let base = (1u64 << leading_zeros) - 1;
        u32::try_from(base + suffix).ok()
    }
}

fn rbsp_sin_epb(ebsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(ebsp.len());
    let mut zeros = 0usize;
    for &byte in ebsp {
        if zeros >= 2 && byte == 0x03 {
            zeros = 0;
            continue;
        }
        out.push(byte);
        if byte == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
    }
    out
}

struct HevcSpsInfo {
    profile_space: u8,
    tier: u8,
    profile_idc: u8,
    compatibility: u32,
    constraint: u64,
    level_idc: u8,
    chroma_format: u8,
    bit_depth_luma_minus8: u8,
    bit_depth_chroma_minus8: u8,
}

fn parsear_sps_hevc(sps: &[u8]) -> Option<HevcSpsInfo> {
    if sps.len() < 4 {
        return None;
    }
    let rbsp = rbsp_sin_epb(&sps[2..]);
    let mut br = BitReader::new(&rbsp);
    let _vps_id = br.read_bits(4)?;
    let max_sub_layers_minus1 = br.read_bits(3)?;
    let _nesting = br.read_bits(1)?;
    let profile_space = u8::try_from(br.read_bits(2)?).ok()?;
    let tier = u8::try_from(br.read_bits(1)?).ok()?;
    let profile_idc = u8::try_from(br.read_bits(5)?).ok()?;
    let compatibility = u32::try_from(br.read_bits(32)?).ok()?;
    let constraint = br.read_bits(48)?;
    let level_idc = u8::try_from(br.read_bits(8)?).ok()?;
    if max_sub_layers_minus1 != 0 {
        // Con capas temporales adicionales el PT L tiene flags extra; no arriesgamos hvcC inválido.
        return None;
    }
    let _sps_id = br.read_ue()?;
    let chroma_format = u8::try_from(br.read_ue()?.min(3)).ok()?;
    if chroma_format == 3 {
        let _separate_planes = br.read_bits(1)?;
    }
    let _width = br.read_ue()?;
    let _height = br.read_ue()?;
    let conformance = br.read_bits(1)?;
    if conformance != 0 {
        for _ in 0..4 {
            let _ = br.read_ue()?;
        }
    }
    let bit_depth_luma_minus8 = u8::try_from(br.read_ue()?.min(7)).ok()?;
    let bit_depth_chroma_minus8 = u8::try_from(br.read_ue()?.min(7)).ok()?;
    Some(HevcSpsInfo {
        profile_space,
        tier,
        profile_idc,
        compatibility,
        constraint,
        level_idc,
        chroma_format,
        bit_depth_luma_minus8,
        bit_depth_chroma_minus8,
    })
}

/// Construye el payload binario de `hvcC` (`HEVCDecoderConfigurationRecord`, ISO/IEC 14496-15).
pub fn construir_hvcc(vps: &[u8], sps: &[u8], pps: &[u8]) -> Result<Vec<u8>, MambaError> {
    if vps.len() < 2 || sps.len() < 4 || pps.len() < 2 {
        return Err(MambaError::Muxer {
            detalle: "VPS/SPS/PPS inválidos para construir el registro hvcC de HEVC".to_owned(),
        });
    }
    let info = parsear_sps_hevc(sps).ok_or_else(|| MambaError::Muxer {
        detalle: "no se pudo derivar perfil/bit depth del SPS HEVC para hvcC".to_owned(),
    })?;

    let mut out = Vec::with_capacity(38 + vps.len() + sps.len() + pps.len());
    out.push(1); // configurationVersion
    out.push((info.profile_space << 6) | (info.tier << 5) | (info.profile_idc & 0x1F));
    out.extend_from_slice(&info.compatibility.to_be_bytes());
    for shift in [40u32, 32, 24, 16, 8, 0] {
        out.push(u8::try_from((info.constraint >> shift) & 0xFF).unwrap_or(0));
    }
    out.push(info.level_idc);
    out.extend_from_slice(&[0xF0, 0x00]); // min_spatial_segmentation_idc
    out.push(0xFC); // parallelismType
    out.push(0xFC | (info.chroma_format & 0x03));
    out.push(0xF8 | (info.bit_depth_luma_minus8 & 0x07));
    out.push(0xF8 | (info.bit_depth_chroma_minus8 & 0x07));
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

struct Av1SequenceInfo {
    profile: u8,
    level: u8,
    tier: u8,
    high_bitdepth: bool,
    twelve_bit: bool,
    mono_chrome: bool,
    subsampling_x: bool,
    subsampling_y: bool,
}

fn payload_sequence_header_av1(obu: &[u8]) -> Option<&[u8]> {
    let header = *obu.first()?;
    if (header & 0x80) != 0 {
        return None;
    }
    let has_extension = (header & 0x04) != 0;
    let has_size_field = (header & 0x02) != 0;
    let mut pos = 1usize;
    if has_extension {
        pos += 1;
    }
    if has_size_field {
        let (len, consumed) = leer_leb128(obu.get(pos..)?)?;
        pos = pos.checked_add(consumed)?;
        let end = pos.checked_add(len)?;
        obu.get(pos..end)
    } else {
        obu.get(pos..)
    }
}

fn parsear_sequence_header_av1(obu: &[u8]) -> Option<Av1SequenceInfo> {
    let payload = payload_sequence_header_av1(obu)?;
    let mut br = BitReader::new(payload);
    let profile = u8::try_from(br.read_bits(3)?).ok()?;
    let _still_picture = br.read_bits(1)?;
    let reduced = br.read_bits(1)? != 0;
    let mut level = 0u8;
    let mut tier = 0u8;
    if reduced {
        level = u8::try_from(br.read_bits(5)?).ok()?;
    } else {
        let timing_info = br.read_bits(1)? != 0;
        if timing_info {
            let _num_units = br.read_bits(32)?;
            let _time_scale = br.read_bits(32)?;
            let equal_picture = br.read_bits(1)? != 0;
            if equal_picture {
                return None;
            }
        }
        let decoder_model = br.read_bits(1)? != 0;
        if decoder_model {
            let _buffer_delay_len = br.read_bits(5)?;
            let _num_units = br.read_bits(32)?;
            let _buffer_removal_len = br.read_bits(5)?;
            let _frame_presentation_len = br.read_bits(5)?;
        }
        let initial_delay = br.read_bits(1)? != 0;
        let operating_points = br.read_bits(5)? as usize;
        if operating_points > 31 {
            return None;
        }
        for idx in 0..=operating_points {
            let _op_idc = br.read_bits(12)?;
            let op_level = u8::try_from(br.read_bits(5)?).ok()?;
            let op_tier = if op_level > 7 {
                u8::try_from(br.read_bits(1)?).ok()?
            } else {
                0
            };
            if idx == 0 {
                level = op_level;
                tier = op_tier;
            }
            if decoder_model && br.read_bits(1)? != 0 {
                return None;
            }
            if initial_delay && br.read_bits(1)? != 0 {
                let _delay_minus1 = br.read_bits(4)?;
            }
        }
    }
    let width_bits = br.read_bits(4)? + 1;
    let height_bits = br.read_bits(4)? + 1;
    if width_bits > 16 || height_bits > 16 {
        return None;
    }
    br.skip_bits(u32::try_from(width_bits).ok()?)?;
    br.skip_bits(u32::try_from(height_bits).ok()?)?;
    let frame_id_numbers = if reduced {
        false
    } else {
        br.read_bits(1)? != 0
    };
    if frame_id_numbers {
        br.skip_bits(7)?;
    }
    br.skip_bits(3)?; // use_128x128_superblock, enable_filter_intra, enable_intra_edge_filter
    if !reduced {
        br.skip_bits(4)?; // interintra, masked, warped, dual
        let order_hint = br.read_bits(1)? != 0;
        if order_hint {
            br.skip_bits(2)?;
        }
        let choose_tools = br.read_bits(1)? != 0;
        let force_tools = if choose_tools { 2 } else { br.read_bits(1)? };
        if force_tools > 0 && br.read_bits(1)? == 0 {
            br.skip_bits(1)?;
        }
        if order_hint {
            br.skip_bits(3)?;
        }
    }
    br.skip_bits(3)?; // enable_superres, enable_cdef, enable_restoration

    let high_bitdepth = br.read_bits(1)? != 0;
    let twelve_bit = profile == 2 && high_bitdepth && br.read_bits(1)? != 0;
    let mono_chrome = profile != 1 && br.read_bits(1)? != 0;
    let color_description = br.read_bits(1)? != 0;
    if color_description {
        br.skip_bits(24)?;
    }
    let (subsampling_x, subsampling_y) = if mono_chrome {
        let _range = br.read_bits(1)?;
        (true, true)
    } else {
        let _range = br.read_bits(1)?;
        if profile == 0 {
            (true, true)
        } else if profile == 1 {
            (false, false)
        } else if twelve_bit {
            let sx = br.read_bits(1)? != 0;
            let sy = if sx { br.read_bits(1)? != 0 } else { false };
            (sx, sy)
        } else {
            (true, false)
        }
    };
    if subsampling_x && subsampling_y {
        let _chroma_sample_pos = br.read_bits(2)?;
    }

    Some(Av1SequenceInfo {
        profile,
        level,
        tier,
        high_bitdepth,
        twelve_bit,
        mono_chrome,
        subsampling_x,
        subsampling_y,
    })
}

/// Construye el payload binario de `av1C` (`AV1CodecConfigurationRecord`) derivado del bitstream.
#[must_use]
pub fn construir_av1c(sequence_header_obu: &[u8]) -> Vec<u8> {
    let info = parsear_sequence_header_av1(sequence_header_obu).unwrap_or(Av1SequenceInfo {
        profile: 0,
        level: 8,
        tier: 0,
        high_bitdepth: false,
        twelve_bit: false,
        mono_chrome: false,
        subsampling_x: true,
        subsampling_y: true,
    });
    let mut out = Vec::with_capacity(4 + sequence_header_obu.len());
    out.push(0x81); // marker=1, version=1
    out.push(((info.profile & 0x07) << 5) | (info.level & 0x1F));
    out.push(
        ((info.tier & 0x01) << 7)
            | (u8::from(info.high_bitdepth) << 6)
            | (u8::from(info.twelve_bit) << 5)
            | (u8::from(info.mono_chrome) << 4)
            | (u8::from(info.subsampling_x) << 3)
            | (u8::from(info.subsampling_y) << 2),
    );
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
