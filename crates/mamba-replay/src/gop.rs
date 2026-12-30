//! Representación y serialización binaria determinista de segmentos GOP alineados a Keyframe IDR.
//!
//! Un [`GopSegment`] agrupa todos los paquetes de video (comenzando siempre en un Keyframe IDR)
//! y todos los paquetes de audio multi-pista (`Track 1..=6`) comprendidos en esa ventana temporal.

use mamba_common::audio::{AudioCodec, EncodedAudioPacket};
use mamba_common::config::VideoCodec;
use mamba_common::error::MambaError;
use mamba_common::media::EncodedVideoPacket;
use mamba_common::types::{Hns, TrackIndex};

/// Cabecera mágica de archivo binario de segmento GOP en modo Hybrid Disk Ring (`"MGOP"`).
const MGOP_MAGIC: &[u8; 4] = b"MGOP";
/// Versión actual del formato binario `.mgop`.
const MGOP_VERSION: u16 = 1;

/// Marcador temporal (Bookmark `F7`) retenido dentro de la ventana del buffer de Instant Replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayBookmark {
    /// Identificador secuencial asignado al crear el marcador.
    pub id: u64,
    /// Marca temporal exacta en unidades [`Hns`] (`100 ns`) sobre el reloj del buffer.
    pub pts: Hns,
    /// Etiqueta legible en español (ej. `"Marcador #1"` o nota personalizada).
    pub label: String,
}

/// Metadatos livianos de un segmento GOP almacenado (usado tanto por RAM Ring como por Disk Ring).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GopSegmentMeta {
    /// Número de secuencia monotónico del GOP.
    pub sequence: u64,
    /// Marca temporal exacta (`PTS`) del Keyframe IDR inicial.
    pub start_pts: Hns,
    /// Marca temporal exacta de fin del último paquete del GOP.
    pub end_pts: Hns,
    /// Duración exacta del GOP en unidades [`Hns`].
    pub duration_hns: Hns,
    /// Cantidad de paquetes de video dentro del GOP.
    pub video_packets: usize,
    /// Cantidad de paquetes de audio multi-pista dentro del GOP.
    pub audio_packets: usize,
    /// Peso aproximado en bytes del payload comprimido.
    pub payload_bytes: usize,
}

/// Segmento GOP completo alineado a Keyframe IDR (video + 0..=6 pistas de audio).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GopSegment {
    /// Metadatos de secuencia y ventana temporal del GOP.
    pub meta: GopSegmentMeta,
    /// Datos privados del codec de video (SPS/PPS/VPS/AV1C) vigentes para este GOP.
    pub video_codec_private_data: Option<Vec<u8>>,
    /// Paquetes de video comprimidos ordenados (el índice `0` siempre es Keyframe IDR).
    pub video: Vec<EncodedVideoPacket>,
    /// Paquetes de audio comprimidos multi-pista dentro de la ventana de este GOP.
    pub audio: Vec<EncodedAudioPacket>,
}

impl GopSegment {
    /// Estima la huella total en RAM de este segmento GOP en bytes (capacidades reales de `Vec`).
    #[must_use]
    pub fn ram_bytes(&self) -> usize {
        let mut total = core::mem::size_of::<Self>();
        total = total
            .saturating_add(self.video.capacity() * core::mem::size_of::<EncodedVideoPacket>());
        total = total
            .saturating_add(self.audio.capacity() * core::mem::size_of::<EncodedAudioPacket>());
        if let Some(priv_data) = &self.video_codec_private_data {
            total = total.saturating_add(priv_data.capacity());
        }
        for pkt in &self.video {
            total = total
                .saturating_add(pkt.data.capacity())
                .saturating_add(pkt.codec_private_data.as_ref().map_or(0, Vec::capacity));
        }
        for pkt in &self.audio {
            total = total
                .saturating_add(pkt.data.capacity())
                .saturating_add(pkt.codec_private_data.as_ref().map_or(0, Vec::capacity));
        }
        total
    }
}

impl GopSegmentMeta {
    /// Estima de forma conservadora la huella en RAM de un segmento dado su tamaño serializado
    /// en disco, para planificar volcados en streaming sin leer ni materializar el `.mgop`.
    #[must_use]
    pub fn ram_bytes_estimado(&self, bytes_archivo: u64) -> usize {
        let base = usize::try_from(bytes_archivo).unwrap_or(usize::MAX);
        base.saturating_add(core::mem::size_of::<GopSegment>())
            .saturating_add(
                self.video_packets
                    .saturating_mul(core::mem::size_of::<EncodedVideoPacket>()),
            )
            .saturating_add(
                self.audio_packets
                    .saturating_mul(core::mem::size_of::<EncodedAudioPacket>()),
            )
            .saturating_add(512)
    }
}

impl GopSegment {
    /// Serializa este segmento GOP a un formato binario compacto con verificación CRC-32
    /// para almacenamiento rotativo en `%LOCALAPPDATA%\Mamba\cache\replay\`.
    pub fn to_bytes(&self) -> Result<Vec<u8>, MambaError> {
        if self.video.is_empty() || !self.video[0].is_keyframe {
            return Err(MambaError::Replay {
                detalle:
                    "un segmento GOP siempre debe contener video y comenzar en un keyframe IDR"
                        .to_owned(),
            });
        }
        let payload_real = self
            .video
            .iter()
            .map(|v| v.data.len())
            .chain(self.audio.iter().map(|a| a.data.len()))
            .fold(0usize, usize::saturating_add);
        if self.meta.video_packets != self.video.len()
            || self.meta.audio_packets != self.audio.len()
            || self.meta.payload_bytes != payload_real
        {
            return Err(MambaError::Replay {
                detalle: "metadatos inconsistentes con los paquetes del segmento GOP".to_owned(),
            });
        }
        let est = 64 + self.meta.payload_bytes + (self.video.len() + self.audio.len()) * 40;
        let mut out = Vec::with_capacity(est);

        out.extend_from_slice(MGOP_MAGIC);
        out.extend_from_slice(&MGOP_VERSION.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // Placeholder para CRC-32

        let body_start = out.len();
        out.extend_from_slice(&self.meta.sequence.to_le_bytes());
        out.extend_from_slice(&self.meta.start_pts.raw().to_le_bytes());
        out.extend_from_slice(&self.meta.end_pts.raw().to_le_bytes());
        out.extend_from_slice(&self.meta.duration_hns.raw().to_le_bytes());

        write_opt_bytes(&mut out, self.video_codec_private_data.as_deref())?;

        let video_len = u32::try_from(self.video.len()).map_err(|_| MambaError::Replay {
            detalle: "la cantidad de paquetes de video del GOP excede u32".to_owned(),
        })?;
        out.extend_from_slice(&video_len.to_le_bytes());
        for v in &self.video {
            out.extend_from_slice(&v.pts.raw().to_le_bytes());
            out.extend_from_slice(&v.dts.raw().to_le_bytes());
            out.extend_from_slice(&v.duration.raw().to_le_bytes());
            out.push(u8::from(v.is_keyframe));
            out.push(encode_video_codec(v.codec));
            write_bytes(&mut out, &v.data)?;
            write_opt_bytes(&mut out, v.codec_private_data.as_deref())?;
        }

        let audio_len = u32::try_from(self.audio.len()).map_err(|_| MambaError::Replay {
            detalle: "la cantidad de paquetes de audio del GOP excede u32".to_owned(),
        })?;
        out.extend_from_slice(&audio_len.to_le_bytes());
        for a in &self.audio {
            out.push(a.track.raw());
            out.push(encode_audio_codec(a.codec));
            out.extend_from_slice(&a.pts.raw().to_le_bytes());
            out.extend_from_slice(&a.duration.raw().to_le_bytes());
            write_bytes(&mut out, &a.data)?;
            write_opt_bytes(&mut out, a.codec_private_data.as_deref())?;
        }

        let crc = crc32_ieee(&out[body_start..]);
        out[6..10].copy_from_slice(&crc.to_le_bytes());
        Ok(out)
    }

    /// Deserializa y valida integridad CRC-32 de un segmento `.mgop` desde disco.
    pub fn from_bytes(raw: &[u8]) -> Result<Self, MambaError> {
        if raw.len() < 10 {
            return Err(MambaError::Replay {
                detalle: "archivo de segmento GOP truncado (< 10 bytes)".to_owned(),
            });
        }
        if &raw[0..4] != MGOP_MAGIC {
            return Err(MambaError::Replay {
                detalle: "cabecera mágica inválida en segmento GOP".to_owned(),
            });
        }
        let version = u16::from_le_bytes([raw[4], raw[5]]);
        if version != MGOP_VERSION {
            return Err(MambaError::Replay {
                detalle: format!("versión de segmento GOP no soportada: {version}"),
            });
        }
        let expected_crc = u32::from_le_bytes([raw[6], raw[7], raw[8], raw[9]]);
        let actual_crc = crc32_ieee(&raw[10..]);
        if expected_crc != actual_crc {
            return Err(MambaError::Replay {
                detalle: format!(
                    "checksum CRC-32 corrupto en segmento GOP (esperado {expected_crc:#010x}, calculado {actual_crc:#010x})"
                ),
            });
        }

        let mut cursor = ByteCursor::new(&raw[10..]);
        let sequence = cursor.read_u64()?;
        let start_pts = Hns(cursor.read_i64()?);
        let end_pts = Hns(cursor.read_i64()?);
        let duration_hns = Hns(cursor.read_i64()?);
        let video_codec_private_data = cursor.read_opt_bytes()?;

        let video_count = cursor.read_u32()? as usize;
        // Cada paquete de video ocupa al menos 31 bytes en el formato `.mgop`; acotamos la
        // reserva por los bytes realmente restantes para evitar OOM con archivos manipulados.
        const MIN_BYTES_POR_VIDEO: usize = 8 + 8 + 8 + 1 + 1 + 4 + 1;
        if video_count > cursor.restantes() / MIN_BYTES_POR_VIDEO {
            return Err(MambaError::Replay {
                detalle: "cantidad de paquetes de video incoherente con el tamaño del segmento GOP"
                    .to_owned(),
            });
        }
        let mut video = Vec::with_capacity(video_count);
        let mut payload_bytes = 0usize;
        for _ in 0..video_count {
            let pts = Hns(cursor.read_i64()?);
            let dts = Hns(cursor.read_i64()?);
            let duration = Hns(cursor.read_i64()?);
            let is_keyframe = cursor.read_u8()? != 0;
            let codec = decode_video_codec(cursor.read_u8()?)?;
            let data = cursor.read_bytes()?;
            payload_bytes = payload_bytes.saturating_add(data.len());
            let codec_private_data = cursor.read_opt_bytes()?;
            video.push(EncodedVideoPacket {
                pts,
                dts,
                duration,
                is_keyframe,
                codec,
                data,
                codec_private_data,
            });
        }

        let audio_count = cursor.read_u32()? as usize;
        const MIN_BYTES_POR_AUDIO: usize = 1 + 1 + 8 + 8 + 4 + 1;
        if audio_count > cursor.restantes() / MIN_BYTES_POR_AUDIO {
            return Err(MambaError::Replay {
                detalle: "cantidad de paquetes de audio incoherente con el tamaño del segmento GOP"
                    .to_owned(),
            });
        }
        let mut audio = Vec::with_capacity(audio_count);
        for _ in 0..audio_count {
            let track = TrackIndex::new(cursor.read_u8()?)?;
            let codec = decode_audio_codec(cursor.read_u8()?)?;
            let pts = Hns(cursor.read_i64()?);
            let duration = Hns(cursor.read_i64()?);
            let data = cursor.read_bytes()?;
            payload_bytes = payload_bytes.saturating_add(data.len());
            let codec_private_data = cursor.read_opt_bytes()?;
            audio.push(EncodedAudioPacket {
                track,
                pts,
                duration,
                codec,
                data,
                codec_private_data,
            });
        }

        if cursor.restantes() != 0 {
            return Err(MambaError::Replay {
                detalle: format!(
                    "segmento GOP con basura final: quedan {} bytes sin consumir",
                    cursor.restantes()
                ),
            });
        }
        if video.is_empty() || !video[0].is_keyframe {
            return Err(MambaError::Replay {
                detalle: "segmento GOP inválido: debe tener video y comenzar con un keyframe IDR"
                    .to_owned(),
            });
        }

        Ok(Self {
            meta: GopSegmentMeta {
                sequence,
                start_pts,
                end_pts,
                duration_hns,
                video_packets: video.len(),
                audio_packets: audio.len(),
                payload_bytes,
            },
            video_codec_private_data,
            video,
            audio,
        })
    }
}

const fn encode_video_codec(codec: VideoCodec) -> u8 {
    match codec {
        VideoCodec::H264 => 1,
        VideoCodec::Hevc => 2,
        VideoCodec::Av1 => 3,
    }
}

fn decode_video_codec(tag: u8) -> Result<VideoCodec, MambaError> {
    match tag {
        1 => Ok(VideoCodec::H264),
        2 => Ok(VideoCodec::Hevc),
        3 => Ok(VideoCodec::Av1),
        _ => Err(MambaError::Replay {
            detalle: format!("etiqueta de codec de video desconocida en GOP: {tag}"),
        }),
    }
}

const fn encode_audio_codec(codec: AudioCodec) -> u8 {
    match codec {
        AudioCodec::AacLc => 1,
        AudioCodec::Opus => 2,
    }
}

fn decode_audio_codec(tag: u8) -> Result<AudioCodec, MambaError> {
    match tag {
        1 => Ok(AudioCodec::AacLc),
        2 => Ok(AudioCodec::Opus),
        _ => Err(MambaError::Replay {
            detalle: format!("etiqueta de codec de audio desconocida en GOP: {tag}"),
        }),
    }
}

fn write_bytes(out: &mut Vec<u8>, data: &[u8]) -> Result<(), MambaError> {
    let len = u32::try_from(data.len()).map_err(|_| MambaError::Replay {
        detalle: "longitud de paquete excede u32".to_owned(),
    })?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(data);
    Ok(())
}

fn write_opt_bytes(out: &mut Vec<u8>, data: Option<&[u8]>) -> Result<(), MambaError> {
    match data {
        Some(slice) => {
            out.push(1);
            write_bytes(out, slice)
        }
        None => {
            out.push(0);
            Ok(())
        }
    }
}

struct ByteCursor<'a> {
    slice: &'a [u8],
    pos: usize,
}

impl<'a> ByteCursor<'a> {
    const fn new(slice: &'a [u8]) -> Self {
        Self { slice, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], MambaError> {
        let end = self.pos.checked_add(n).ok_or_else(|| MambaError::Replay {
            detalle: "desbordamiento de cursor leyendo segmento GOP".to_owned(),
        })?;
        if end > self.slice.len() {
            return Err(MambaError::Replay {
                detalle: "fin inesperado al leer segmento GOP desde disco".to_owned(),
            });
        }
        let chunk = &self.slice[self.pos..end];
        self.pos = end;
        Ok(chunk)
    }

    fn read_u8(&mut self) -> Result<u8, MambaError> {
        Ok(self.take(1)?[0])
    }

    fn read_u32(&mut self) -> Result<u32, MambaError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_u64(&mut self) -> Result<u64, MambaError> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_i64(&mut self) -> Result<i64, MambaError> {
        let b = self.take(8)?;
        Ok(i64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_bytes(&mut self) -> Result<Vec<u8>, MambaError> {
        let len = self.read_u32()? as usize;
        Ok(self.take(len)?.to_vec())
    }

    fn read_opt_bytes(&mut self) -> Result<Option<Vec<u8>>, MambaError> {
        let flag = self.read_u8()?;
        if flag == 0 {
            Ok(None)
        } else {
            Ok(Some(self.read_bytes()?))
        }
    }

    const fn restantes(&self) -> usize {
        self.slice.len().saturating_sub(self.pos)
    }
}

/// CRC-32 IEEE 802.3 usado para integridad de segmentos `.mgop` y chunks PNG.
#[must_use]
pub(crate) fn crc32_ieee(data: &[u8]) -> u32 {
    crc32fast::hash(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segmento_base() -> GopSegment {
        let pkt = EncodedVideoPacket {
            pts: Hns(1_000),
            dts: Hns(1_000),
            duration: Hns(2_000),
            is_keyframe: true,
            codec: VideoCodec::H264,
            data: vec![0x65; 32],
            codec_private_data: Some(vec![0, 0, 0, 1, 0x67]),
        };
        GopSegment {
            meta: GopSegmentMeta {
                sequence: 1,
                start_pts: Hns(1_000),
                end_pts: Hns(3_000),
                duration_hns: Hns(2_000),
                video_packets: 1,
                audio_packets: 0,
                payload_bytes: 32,
            },
            video_codec_private_data: Some(vec![0, 0, 0, 1, 0x67]),
            video: vec![pkt],
            audio: Vec::new(),
        }
    }

    #[test]
    fn roundtrip_mgop_valido_y_rechaza_corrupcion_y_basura() -> Result<(), MambaError> {
        let seg = segmento_base();
        let bytes = seg.to_bytes()?;
        let parsed = GopSegment::from_bytes(&bytes)?;
        assert_eq!(parsed.meta, seg.meta);
        assert_eq!(parsed.video.len(), 1);
        assert!(parsed.video[0].is_keyframe);

        let mut corrupto = bytes.clone();
        corrupto[20] ^= 0xFF;
        assert!(GopSegment::from_bytes(&corrupto).is_err());

        let mut con_basura = bytes;
        con_basura.extend_from_slice(&[0xAA, 0xBB]);
        assert!(GopSegment::from_bytes(&con_basura).is_err());
        Ok(())
    }

    #[test]
    fn rechaza_mgop_sin_video_o_sin_idr() -> Result<(), MambaError> {
        let mut sin_idr = segmento_base();
        sin_idr.video[0].is_keyframe = false;
        assert!(sin_idr.to_bytes().is_err());

        let mut vacio = segmento_base();
        vacio.meta.video_packets = 0;
        vacio.meta.payload_bytes = 0;
        vacio.video.clear();
        assert!(vacio.to_bytes().is_err());
        Ok(())
    }
}
