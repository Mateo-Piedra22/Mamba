//! Motor de edición Studio `fMP4` (`#![forbid(unsafe_code)]`):
//! - Recorte **Lossless** (stream-copy en keyframes `< 0.5 s` con re-base exacto `tfdt`).
//! - Exportación **Frame-Exact** con **Remix de Audio Post-Grabación** (`T2..T6 → Track 1 Master Mix`)
//!   en dominio PCM real: decodifica AAC-LC (`PcmDecoder`) → mezcla stems con ganancias/muteo →
//!   re-codifica Track 1 (`PcmEncoder`), manteniendo `tfdt`/`trun`/`tkhd` coherentes.
//! - **Stitcher rápido** de 2 o más clips `fMP4` en un solo archivo continuo.
//! - Extracción de pistas de audio y envolventes de forma de onda (*waveforms*) **reales** desde
//!   PCM decodificado por pista (picos máximos normalizados, sin envolventes sintéticas).
//!
//! Los puertos [`PcmDecoder`], [`PcmEncoder`] y [`BackendAudioPcm`] son la frontera hexagonal:
//! `mamba-mux` no depende del codificador/decodificador nativo (DAG); el Composition Root
//! (`mamba-daemon`) inyecta un backend real (Media Foundation `MfAacDecoder`/`MfAacEncoder` de
//! `mamba-encode`) o un *fake* determinista en tests. Sin backend inyectado, cualquier pedido de
//! remix con ganancia o de waveforms reales devuelve un error explícito y **jamás** muta bytes
//! comprimidos ni fabrica picos sintéticos.
//!
//! Todas las operaciones disponen de variantes *streaming* que leen una caja `moof`+`mdat`
//! por vez y escriben directo al `Write` de destino, sin cargar el clip completo en RAM.

use std::collections::BTreeMap;
use std::io::{Cursor, Read, Seek, SeekFrom, Write};

use mamba_common::audio::{AUDIO_CHANNELS_STEREO, AudioCodec};
use mamba_common::constants::AUDIO_SAMPLE_RATE_HZ;
use mamba_common::error::MambaError;
use mamba_common::ipc::{ClipAudioTrackInfo, TrackRemixGain, TrackWaveform};
use mamba_common::types::{Decibels, Milliseconds};

use crate::boxes::{
    AUDIO_TIMESCALE, FragmentSample, TrackFragmentData, VIDEO_TIMESCALE, VIDEO_TRACK_ID,
    construir_fragmento_multipista,
};
use crate::inspect::{TrackSummary, inspeccionar_fmp4};

/// Tope máximo del segmento inicial (`ftyp` + `moov`) leído en memoria.
const LIMITE_INIT_SEGMENT_BYTES: u64 = 4 * 1024 * 1024;
/// Tope máximo por fragmento (`moof` + `mdat`) leído en memoria.
const LIMITE_FRAGMENTO_BYTES: u64 = 64 * 1024 * 1024;
/// Margen de alineación a keyframe para validar la duración resultante de una exportación.
const MARGEN_KEYFRAME_MS: u64 = 250;

/// Frecuencia de muestreo del dominio PCM de Studio (`48_000 Hz`, un tick = una muestra).
pub const PCM_SAMPLE_RATE_HZ: u32 = AUDIO_SAMPLE_RATE_HZ;
/// Canales del dominio PCM de Studio (estéreo intercalado).
pub const PCM_CHANNELS: u16 = AUDIO_CHANNELS_STEREO;
/// Duración nominal en ticks (`48 kHz`) de un frame AAC-LC re-codificado para Track 1.
const TICKS_POR_FRAME_AAC: u32 = 1024;
/// Tope de frames PCM por fragmento (`10 s` a `48 kHz`) para acotar la memoria del remix.
const LIMITE_FRAMES_PCM_POR_FRAGMENTO: usize = 480_000;
/// Tope de paquetes almacenados por pista para calcular waveforms en una sola pasada.
const MAX_PAQUETES_WAVEFORM_POR_PISTA: usize = 250_000;
/// Ganancia mínima admitida por pista (`-96 dB` equivale a silencio digital).
const GANANCIA_MIN_DB: f32 = -96.0;
/// Ganancia máxima admitida por pista (`+12 dB`, admite amplificación real con limitador).
const GANANCIA_MAX_DB: f32 = 12.0;
/// Techo del limitador de pico del Master Mix (`-0.5 dBFS`, igual que el mezclador de captura).
const TECHO_MASTER_I16: f32 = 30_933.0;

/// Descriptor de una pista de audio del contenedor que necesita el backend PCM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PistaAudioPcm {
    /// Índice lógico de pista (`1..=6`, donde `1` es Master Mix).
    pub track_index: u8,
    /// Codec del bitstream almacenado en el `fMP4` (`AAC-LC` u `Opus`).
    pub codec: AudioCodec,
    /// Frecuencia de muestreo nominal en Hz (`48_000`).
    pub sample_rate_hz: u32,
    /// Cantidad de canales intercalados (`2`).
    pub channels: u16,
}

/// Puerto hexagonal de decodificación de una pista comprimida a PCM16 intercalado `48 kHz`.
///
/// El Composition Root (`mamba-daemon`) implementa este puerto con el decoder AAC-LC de Media
/// Foundation (`mamba_encode::MfAacDecoder`) o con un *fake* PCM determinista en tests.
pub trait PcmDecoder {
    /// Decodifica un paquete comprimido crudo (frame AAC-LC sin ADTS o paquete Opus) y devuelve
    /// las muestras PCM16 intercaladas (`48 kHz` estéreo) producidas (`0..N` frames).
    fn decodificar(&mut self, paquete: &[u8]) -> Result<Vec<i16>, MambaError>;
}

/// Puerto hexagonal de codificación PCM16 intercalado `48 kHz` a frames AAC-LC crudos.
pub trait PcmEncoder {
    /// Codifica un bloque de PCM16 intercalado y devuelve los paquetes AAC disponibles (`0..N`).
    fn codificar(&mut self, pcm: &[i16]) -> Result<Vec<Vec<u8>>, MambaError>;

    /// Drena los paquetes remanentes del codificador al cerrar el stream.
    fn drenar(&mut self) -> Result<Vec<Vec<u8>>, MambaError>;
}

/// Puerto hexagonal que crea decodificadores/codificadores PCM por pista (inyectado por el
/// Composition Root). `mamba-mux` nunca depende de `mamba-encode` ni de Win32/COM.
///
/// Contrato que debe cumplir el backend (por ejemplo el adaptador sobre
/// `mamba_encode::{MfAacDecoder, MfAacEncoder}` en `mamba-daemon`):
/// - PCM siempre `16-bit` intercalado `48 kHz` estéreo; el backend decide el bitrate AAC-LC de
///   salida del Master (la captura usa `192 kbps`) y valida el formato de `pista`.
/// - Si el codec de `pista` no es decodificable (p. ej. `Opus` sin decoder), devolver
///   `Err(MambaError::Validacion { campo: "decoder_pcm", .. })` explícito.
/// - Un decodificador por pista conserva su estado entre fragmentos consecutivos.
/// - `PcmEncoder` entrega `0..N` frames AAC-LC crudos por llamada y la cola final en `drenar`;
///   cada frame se empaqueta con duración `1024` ticks (`48 kHz`).
pub trait BackendAudioPcm {
    /// Instancia un decodificador independiente para la pista indicada (con su propio estado).
    fn crear_decodificador(
        &mut self,
        pista: &PistaAudioPcm,
    ) -> Result<Box<dyn PcmDecoder>, MambaError>;

    /// Instancia un codificador AAC-LC para regenerar el Track 1 Master Mix.
    fn crear_codificador(
        &mut self,
        pista: &PistaAudioPcm,
    ) -> Result<Box<dyn PcmEncoder>, MambaError>;
}

/// Rasgo de lector con desplazamiento para los clips de entrada del Stitcher streaming.
pub trait ReadSeek: Read + Seek {}

impl<T: Read + Seek> ReadSeek for T {}

/// Resultado binario de una operación de recorte, remix o unión `fMP4`.
#[derive(Debug, Clone)]
pub struct StudioEditResult {
    /// Archivo `fMP4` completo resultante, 100 % verificable por [`inspeccionar_fmp4`].
    pub bytes: Vec<u8>,
    /// Duración exacta en milisegundos del archivo generado.
    pub duration_ms: Milliseconds,
    /// Cantidad de fragmentos `moof`+`mdat` escritos.
    pub fragments_written: u32,
    /// Indica si se aplicó remix de audio sobre Track 1 Master Mix.
    pub audio_remixed: bool,
}

/// Resultado de una edición *streaming* sin el buffer completo del archivo resultante.
#[derive(Debug, Clone)]
pub struct StudioEditResultStreaming {
    /// Duración exacta en milisegundos del archivo generado.
    pub duration_ms: Milliseconds,
    /// Cantidad de fragmentos `moof`+`mdat` escritos.
    pub fragments_written: u32,
    /// Indica si se aplicó remix de audio sobre Track 1 Master Mix.
    pub audio_remixed: bool,
    /// Bytes efectivamente escritos en el `Write` de salida.
    pub bytes_written: u64,
    /// Cantidad de pistas de audio reales detectadas en el segmento inicial.
    pub tracks_count: u8,
}

/// Resultado de validar un prefijo `fMP4` reproducible en streaming (recuperación crash-safe).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValidacionPrefijoStreaming {
    /// Bytes desde el inicio del archivo que conforman boxes completos reproducibles.
    pub playable_prefix_bytes: u64,
    /// Fragmentos `moof`+`mdat` completos reparables.
    pub complete_fragments: u32,
    /// Duración real en milisegundos calculada desde `tfdt`/`trun`.
    pub duration_ms: u64,
}

struct BoxHeader {
    fourcc: [u8; 4],
    size: u64,
    header_len: u64,
    body_start: u64,
}

impl BoxHeader {
    fn end(&self) -> u64 {
        self.body_start.saturating_add(self.size - self.header_len)
    }
}

fn err_io(contexto: &str, source: std::io::Error) -> MambaError {
    MambaError::Io {
        contexto: contexto.to_owned(),
        source,
    }
}

fn leer_header_en<R: Read + Seek>(
    reader: &mut R,
    offset: u64,
    longitud: u64,
) -> Result<Option<BoxHeader>, MambaError> {
    if offset >= longitud {
        return Ok(None);
    }
    if longitud.saturating_sub(offset) < 8 {
        return Err(MambaError::Muxer {
            detalle: "cabecera de box ISO-BMFF truncada".to_owned(),
        });
    }
    reader
        .seek(SeekFrom::Start(offset))
        .map_err(|e| err_io("buscar cabecera de box ISO-BMFF", e))?;
    let mut cab = [0u8; 8];
    reader
        .read_exact(&mut cab)
        .map_err(|e| err_io("leer cabecera de box ISO-BMFF", e))?;
    let size32 = u32::from_be_bytes([cab[0], cab[1], cab[2], cab[3]]);
    let (size, header_len) = if size32 == 1 {
        let mut ext = [0u8; 8];
        reader
            .read_exact(&mut ext)
            .map_err(|e| err_io("leer tamaño extendido de box ISO-BMFF", e))?;
        (u64::from_be_bytes(ext), 16)
    } else if size32 == 0 {
        (longitud - offset, 8)
    } else {
        (u64::from(size32), 8)
    };
    if size < header_len || offset.checked_add(size).is_none_or(|end| end > longitud) {
        return Err(MambaError::Muxer {
            detalle: format!("box ISO-BMFF con tamaño inválido ({size}) en offset {offset}"),
        });
    }
    Ok(Some(BoxHeader {
        fourcc: [cab[4], cab[5], cab[6], cab[7]],
        size,
        header_len,
        body_start: offset + header_len,
    }))
}

fn leer_cuerpo<R: Read + Seek>(
    reader: &mut R,
    hdr: &BoxHeader,
    limite: u64,
) -> Result<Vec<u8>, MambaError> {
    let len = hdr.size - hdr.header_len;
    if len > limite {
        return Err(MambaError::Validacion {
            campo: "fragmento".to_owned(),
            detalle: format!("el box supera el límite streaming de {limite} bytes"),
        });
    }
    let len_usize = usize::try_from(len).map_err(|_| MambaError::Muxer {
        detalle: "box demasiado grande para la arquitectura actual".to_owned(),
    })?;
    reader
        .seek(SeekFrom::Start(hdr.body_start))
        .map_err(|e| err_io("buscar cuerpo de box ISO-BMFF", e))?;
    let mut buf = vec![0u8; len_usize];
    reader
        .read_exact(&mut buf)
        .map_err(|e| err_io("leer cuerpo de box ISO-BMFF", e))?;
    Ok(buf)
}

/// Lector `fMP4` que carga únicamente `ftyp` + `moov` y luego entrega un fragmento
/// `moof` + `mdat` por llamada, sin mantener el clip completo en memoria.
pub struct LectorFmp4Streaming<R: Read + Seek> {
    reader: R,
    init_segment: Vec<u8>,
    tracks: Vec<TrackSummary>,
    pos: u64,
    longitud: u64,
    pending_moof: Option<(u64, u64, Vec<ParsedTrafHeader>)>,
}

impl<R: Read + Seek> LectorFmp4Streaming<R> {
    /// Lee y valida el segmento inicial acotado a [`LIMITE_INIT_SEGMENT_BYTES`].
    pub fn nuevo(mut reader: R) -> Result<Self, MambaError> {
        let longitud = reader
            .seek(SeekFrom::End(0))
            .map_err(|e| err_io("stat del clip fMP4", e))?;
        reader
            .seek(SeekFrom::Start(0))
            .map_err(|e| err_io("reiniciar lectura del clip fMP4", e))?;

        let mut pos = 0u64;
        let mut init_segment = Vec::new();
        let mut has_ftyp = false;
        let mut has_moov = false;
        while !(has_ftyp && has_moov) {
            let Some(hdr) = leer_header_en(&mut reader, pos, longitud)? else {
                break;
            };
            if u64::try_from(init_segment.len())
                .unwrap_or(u64::MAX)
                .saturating_add(hdr.size)
                > LIMITE_INIT_SEGMENT_BYTES
            {
                return Err(MambaError::Validacion {
                    campo: "init_segment".to_owned(),
                    detalle: format!(
                        "el segmento inicial supera el límite streaming de {LIMITE_INIT_SEGMENT_BYTES} bytes"
                    ),
                });
            }
            match &hdr.fourcc {
                b"ftyp" => has_ftyp = true,
                b"moov" => has_moov = true,
                _ => {}
            }
            let mut completo = vec![0u8; usize::try_from(hdr.size).unwrap_or(0)];
            reader
                .seek(SeekFrom::Start(pos))
                .map_err(|e| err_io("leer caja completa del segmento inicial", e))?;
            reader
                .read_exact(&mut completo)
                .map_err(|e| err_io("leer caja completa del segmento inicial", e))?;
            init_segment.extend_from_slice(&completo);
            pos = hdr.end();
        }

        let inspection = inspeccionar_fmp4(&init_segment)?;
        if !inspection.has_ftyp || !inspection.has_moov {
            return Err(MambaError::Muxer {
                detalle: "el archivo fMP4 no contiene cabecera válida ftyp + moov".to_owned(),
            });
        }
        Ok(Self {
            reader,
            init_segment,
            tracks: inspection.tracks,
            pos,
            longitud,
            pending_moof: None,
        })
    }

    /// Segmento inicial `ftyp` + `moov` ya validado.
    #[must_use]
    pub fn init_segment(&self) -> &[u8] {
        &self.init_segment
    }

    /// Pistas declaradas en `moov`.
    #[must_use]
    pub fn tracks(&self) -> &[TrackSummary] {
        &self.tracks
    }

    /// Cantidad de pistas de audio reales (`soun`) declaradas en `moov`.
    #[must_use]
    pub fn audio_tracks_count(&self) -> u8 {
        u8::try_from(
            self.tracks
                .iter()
                .filter(|t| &t.handler_type == b"soun")
                .count(),
        )
        .unwrap_or(6)
    }

    /// Devuelve el siguiente fragmento `moof` + `mdat` completo, o `None` al llegar al final.
    fn siguiente_fragmento(&mut self) -> Result<Option<ParsedFragment>, MambaError> {
        loop {
            let Some(hdr) = leer_header_en(&mut self.reader, self.pos, self.longitud)? else {
                self.pos = self.longitud;
                return Ok(None);
            };
            let box_start = self.pos;
            let box_size = hdr.size;
            self.pos = hdr.end();
            match &hdr.fourcc {
                b"moof" => {
                    if box_size > LIMITE_FRAGMENTO_BYTES {
                        return Err(MambaError::Validacion {
                            campo: "fragmento".to_owned(),
                            detalle: format!(
                                "un fragmento supera el límite streaming de {LIMITE_FRAGMENTO_BYTES} bytes"
                            ),
                        });
                    }
                    let body = leer_cuerpo(&mut self.reader, &hdr, LIMITE_FRAGMENTO_BYTES)?;
                    let headers = parsear_moof_headers(&body)?;
                    self.pending_moof = Some((box_start, box_size, headers));
                }
                b"mdat" => {
                    if box_size > LIMITE_FRAGMENTO_BYTES {
                        return Err(MambaError::Validacion {
                            campo: "fragmento".to_owned(),
                            detalle: format!(
                                "un fragmento supera el límite streaming de {LIMITE_FRAGMENTO_BYTES} bytes"
                            ),
                        });
                    }
                    let Some((moof_pos, moof_size, headers)) = self.pending_moof.take() else {
                        continue;
                    };
                    let mdat_body_start = hdr.body_start;
                    let mdat_end = hdr.end();
                    let mut trafs = Vec::with_capacity(headers.len());
                    for h in headers {
                        let start_in_file = moof_pos
                            .checked_add(u64::try_from(h.data_offset).unwrap_or(0))
                            .ok_or_else(|| MambaError::Muxer {
                                detalle: "data_offset de mdat fuera de rango".to_owned(),
                            })?;
                        if start_in_file < moof_pos.saturating_add(moof_size)
                            || start_in_file < mdat_body_start
                            || start_in_file > mdat_end
                        {
                            return Err(MambaError::Muxer {
                                detalle: "muestra de mdat fuera de los límites del fragmento"
                                    .to_owned(),
                            });
                        }
                        let mut cursor = start_in_file;
                        self.reader
                            .seek(SeekFrom::Start(cursor))
                            .map_err(|e| err_io("buscar muestras de mdat", e))?;
                        let mut samples = Vec::with_capacity(h.samples.len());
                        for sm in h.samples {
                            let end = cursor.saturating_add(u64::try_from(sm.size).unwrap_or(0));
                            if end > mdat_end {
                                return Err(MambaError::Muxer {
                                    detalle: "muestra de mdat fuera de los límites del box"
                                        .to_owned(),
                                });
                            }
                            let mut payload = vec![0u8; sm.size];
                            self.reader
                                .read_exact(&mut payload)
                                .map_err(|e| err_io("leer muestra de mdat", e))?;
                            samples.push(FragmentSample {
                                duration_ticks: sm.duration_ticks,
                                cts_offset_ticks: sm.cts_offset_ticks,
                                is_keyframe: sm.is_keyframe,
                                payload,
                            });
                            cursor = end;
                        }
                        trafs.push(ParsedTraf {
                            track_id: h.track_id,
                            base_decode_time_ticks: h.base_decode_time_ticks,
                            samples,
                        });
                    }
                    return Ok(Some(ParsedFragment { trafs }));
                }
                _ => {}
            }
        }
    }

    /// Valida en streaming el prefijo `fMP4` reproducible de un archivo parcial (corte abrupto).
    ///
    /// Lee fragmento por fragmento sin cargar el archivo completo en memoria. Un fragmento final
    /// truncado se reporta como fin del prefijo reproducible; si el segmento inicial o el primer
    /// fragmento ya están corruptos, devuelve el error.
    pub fn validar_prefijo_parcial(&mut self) -> Result<ValidacionPrefijoStreaming, MambaError> {
        let mut fragmentos = 0u32;
        let mut ultimo_fin = self.pos;
        let mut inicio_ms: Option<u64> = None;
        let mut fin_ms = 0u64;

        loop {
            match self.siguiente_fragmento() {
                Ok(Some(fragmento)) => {
                    if fragmentos == 0 {
                        inicio_ms = Some(fragmento.video_start_ms());
                    }
                    fin_ms = fin_ms.max(fragmento.video_end_ms());
                    fragmentos = fragmentos.saturating_add(1);
                    ultimo_fin = self.pos;
                }
                Ok(None) => break,
                Err(err) => {
                    self.pending_moof = None;
                    if fragmentos == 0 {
                        return Err(err);
                    }
                    break;
                }
            }
        }

        if fragmentos == 0 {
            return Ok(ValidacionPrefijoStreaming {
                playable_prefix_bytes: 0,
                complete_fragments: 0,
                duration_ms: 0,
            });
        }
        Ok(ValidacionPrefijoStreaming {
            playable_prefix_bytes: ultimo_fin,
            complete_fragments: fragmentos,
            duration_ms: fin_ms.saturating_sub(inicio_ms.unwrap_or(0)),
        })
    }

    /// Cuenta muestras por pista y obtiene la duración de la primera muestra de video
    /// leyendo únicamente cabeceras `moof` (sin payloads de `mdat`).
    fn conteo_muestras_y_fps(&mut self) -> Result<(BTreeMap<u8, usize>, Option<u32>), MambaError> {
        let mut conteo: BTreeMap<u8, usize> = BTreeMap::new();
        let mut ticks_video: Option<u32> = None;
        let mut offset = self.pos;
        while let Some(hdr) = leer_header_en(&mut self.reader, offset, self.longitud)? {
            offset = hdr.end();
            if &hdr.fourcc == b"moof" {
                let body = leer_cuerpo(&mut self.reader, &hdr, LIMITE_FRAGMENTO_BYTES)?;
                for traf in parsear_moof_headers(&body)? {
                    let idx =
                        u8::try_from(traf.track_id.saturating_sub(VIDEO_TRACK_ID)).unwrap_or(1);
                    let entry = conteo.entry(idx).or_insert(0);
                    *entry = entry.saturating_add(traf.samples.len());
                    if traf.track_id == VIDEO_TRACK_ID
                        && ticks_video.is_none()
                        && let Some(first) = traf.samples.first()
                    {
                        ticks_video = Some(first.duration_ticks);
                    }
                }
            }
        }
        Ok((conteo, ticks_video))
    }
}

#[derive(Debug, Clone)]
struct ParsedTraf {
    track_id: u32,
    base_decode_time_ticks: u64,
    samples: Vec<FragmentSample>,
}

impl ParsedTraf {
    fn total_duration_ticks(&self) -> u64 {
        self.samples
            .iter()
            .map(|s| u64::from(s.duration_ticks))
            .sum()
    }
}

#[derive(Debug, Clone)]
struct ParsedFragment {
    trafs: Vec<ParsedTraf>,
}

impl ParsedFragment {
    fn video_traf(&self) -> Option<&ParsedTraf> {
        self.trafs.iter().find(|t| t.track_id == VIDEO_TRACK_ID)
    }

    fn video_start_ms(&self) -> u64 {
        let ticks = self.video_traf().map_or(0, |t| t.base_decode_time_ticks);
        ticks.saturating_mul(1_000) / u64::from(VIDEO_TIMESCALE)
    }

    fn video_end_ms(&self) -> u64 {
        let Some(v) = self.video_traf() else {
            return 0;
        };
        let end_ticks = v
            .base_decode_time_ticks
            .saturating_add(v.total_duration_ticks());
        end_ticks.saturating_mul(1_000) / u64::from(VIDEO_TIMESCALE)
    }
}

/// Recorte **Lossless** (stream-copy sin recodificar) alineado a fragmentos Keyframe IDR.
///
/// Re-basa `tfdt` de video y todas las pistas de audio a `0` usando aritmética entera exacta
/// (`90_000 Hz` / `48_000 Hz`), sin cargar el clip completo en RAM.
pub fn recortar_fmp4_lossless(
    input: &[u8],
    in_ms: Milliseconds,
    out_ms: Milliseconds,
) -> Result<StudioEditResult, MambaError> {
    let mut out = Vec::new();
    let res = recortar_fmp4_lossless_streaming(&mut Cursor::new(input), &mut out, in_ms, out_ms)?;
    Ok(StudioEditResult {
        bytes: out,
        duration_ms: res.duration_ms,
        fragments_written: res.fragments_written,
        audio_remixed: res.audio_remixed,
    })
}

/// Variante *streaming* del recorte Lossless que escribe directo en `writer`.
pub fn recortar_fmp4_lossless_streaming<R: Read + Seek, W: Write>(
    reader: &mut R,
    writer: &mut W,
    in_ms: Milliseconds,
    out_ms: Milliseconds,
) -> Result<StudioEditResultStreaming, MambaError> {
    validar_rango_recorte(in_ms, out_ms)?;
    let base_por_pista = bases_recorte_streaming(reader, in_ms, out_ms)?;
    let mut lector = LectorFmp4Streaming::nuevo(reader)?;
    let tracks_count = lector.audio_tracks_count();

    let init_segment = lector.init_segment();
    writer
        .write_all(init_segment)
        .map_err(|e| err_io("escribir segmento inicial del recorte lossless", e))?;
    let mut bytes_written = u64::try_from(init_segment.len()).unwrap_or(0);
    let mut seq = 1u32;
    let mut total_video_ticks = 0u64;
    let mut primer_fragmento = true;

    while let Some(frag) = lector.siguiente_fragmento()? {
        if frag.video_end_ms() <= in_ms.raw() || frag.video_start_ms() >= out_ms.raw() {
            continue;
        }
        // Un recorte stream-copy solo es reproducible si su primer fragmento arranca en IDR:
        // la granularidad es por fragmento/GOP, no por muestra exacta.
        if primer_fragmento {
            let arranca_en_idr = frag
                .video_traf()
                .and_then(|traf| traf.samples.first())
                .is_some_and(|sample| sample.is_keyframe);
            if !arranca_en_idr {
                return Err(MambaError::Validacion {
                    campo: "in_ms".to_owned(),
                    detalle: "el recorte lossless debe iniciar en un fragmento que comience con keyframe IDR; re-encodeá o mové el punto de inicio al keyframe anterior".to_owned(),
                });
            }
            primer_fragmento = false;
        }
        let mut owned_tracks: Vec<(u32, u64, &[FragmentSample])> =
            Vec::with_capacity(frag.trafs.len());
        for traf in &frag.trafs {
            let origin = base_por_pista
                .get(&traf.track_id)
                .copied()
                .unwrap_or(traf.base_decode_time_ticks);
            let rebased = traf.base_decode_time_ticks.saturating_sub(origin);
            if traf.track_id == VIDEO_TRACK_ID {
                total_video_ticks = total_video_ticks.saturating_add(traf.total_duration_ticks());
            }
            owned_tracks.push((traf.track_id, rebased, &traf.samples));
        }
        let refs: Vec<TrackFragmentData<'_>> = owned_tracks
            .iter()
            .map(|(track_id, base_dt, samples)| TrackFragmentData {
                track_id: *track_id,
                base_decode_time_ticks: *base_dt,
                samples,
            })
            .collect();
        let frag_bytes = construir_fragmento_multipista(seq, &refs)?;
        writer
            .write_all(&frag_bytes)
            .map_err(|e| err_io("escribir fragmento del recorte lossless", e))?;
        bytes_written = bytes_written.saturating_add(u64::try_from(frag_bytes.len()).unwrap_or(0));
        seq = seq.saturating_add(1);
    }

    if seq == 1 {
        return Err(MambaError::Validacion {
            campo: "in_ms..out_ms".to_owned(),
            detalle: "el rango seleccionado no contiene fragmentos de video válidos".to_owned(),
        });
    }

    Ok(StudioEditResultStreaming {
        duration_ms: Milliseconds(
            total_video_ticks.saturating_mul(1_000) / u64::from(VIDEO_TIMESCALE),
        ),
        fragments_written: seq.saturating_sub(1),
        audio_remixed: false,
        bytes_written,
        tracks_count,
    })
}

fn bases_recorte_streaming<R: Read + Seek>(
    reader: &mut R,
    in_ms: Milliseconds,
    out_ms: Milliseconds,
) -> Result<BTreeMap<u32, u64>, MambaError> {
    let mut lector = LectorFmp4Streaming::nuevo(reader)?;
    let mut base_por_pista: BTreeMap<u32, u64> = BTreeMap::new();
    while let Some(frag) = lector.siguiente_fragmento()? {
        if frag.video_end_ms() <= in_ms.raw() || frag.video_start_ms() >= out_ms.raw() {
            continue;
        }
        for traf in &frag.trafs {
            base_por_pista
                .entry(traf.track_id)
                .or_insert(traf.base_decode_time_ticks);
        }
        return Ok(base_por_pista);
    }
    Err(MambaError::Validacion {
        campo: "in_ms..out_ms".to_owned(),
        detalle: "el rango seleccionado no contiene fragmentos de video válidos".to_owned(),
    })
}

/// Índice lógico de pista (`1..=6`) derivado del `track_ID` MP4 (`2..=7`), o `None` para video.
fn indice_logico(track_id: u32) -> Option<u8> {
    let raw = track_id.checked_sub(VIDEO_TRACK_ID)?;
    let idx = u8::try_from(raw).ok()?;
    (1..=6).contains(&idx).then_some(idx)
}

/// Descriptor interno de una pista de audio declarada en `moov` con su codec resoluble.
#[derive(Debug, Clone)]
struct PistaAudioContenedor {
    track_id: u32,
    track_index: u8,
    codigo_fourcc: [u8; 4],
    codec: Option<AudioCodec>,
}

/// Inventario de pistas `soun` del contenedor (Track 1 Master Mix + stems 2..6).
fn inventario_audio(tracks: &[TrackSummary]) -> Vec<PistaAudioContenedor> {
    tracks
        .iter()
        .filter(|t| &t.handler_type == b"soun")
        .filter_map(|t| {
            let track_index = indice_logico(t.track_id)?;
            let codec = match &t.codec_fourcc {
                b"mp4a" => Some(AudioCodec::AacLc),
                b"Opus" => Some(AudioCodec::Opus),
                _ => None,
            };
            Some(PistaAudioContenedor {
                track_id: t.track_id,
                track_index,
                codigo_fourcc: t.codec_fourcc,
                codec,
            })
        })
        .collect()
}

/// Error explícito cuando falta el backend PCM o el codec no es decodificable en este dominio.
fn error_decoder_pcm(detalle: impl Into<String>) -> MambaError {
    MambaError::Validacion {
        campo: "decoder_pcm".to_owned(),
        detalle: detalle.into(),
    }
}

/// Error de validación de ganancias/muteo o de pistas inexistentes en el remix.
fn error_track_gains(detalle: impl Into<String>) -> MambaError {
    MambaError::Validacion {
        campo: "track_gains".to_owned(),
        detalle: detalle.into(),
    }
}

/// Estrategia real de regeneración de Track 1 Master Mix en dominio PCM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModoRemix {
    /// Mezcla los stems `T2..T6` (decode AAC por pista → gain/mute → suma + limitador).
    MezclaDeStems,
    /// El clip solo tiene Track 1: se decodifica su PCM y se aplica la ganancia del master.
    SoloMaster,
}

/// Resultado de validar la semántica de `track_gains` antes de escribir un solo byte.
struct PlanRemix {
    /// Ganancia lineal y bandera de muteo por índice lógico de pista (`1..=6`).
    ganancias: BTreeMap<u8, (f32, bool)>,
    /// `None` si solo se ajustan banderas `tkhd` (sin backend PCM o sin ganancias reales).
    modo: Option<ModoRemix>,
    /// Indica si la exportación aplicó remix (banderas `tkhd` o Track 1 regenerado).
    audio_remixed: bool,
}

/// Valida `track_gains` contra el inventario del contenedor y decide si hay remix PCM real.
fn planificar_remix(
    track_gains: &[TrackRemixGain],
    inventario: &[PistaAudioContenedor],
    con_backend: bool,
) -> Result<PlanRemix, MambaError> {
    let mut ganancias: BTreeMap<u8, (f32, bool)> = BTreeMap::new();
    for gain in track_gains {
        if !(1..=6).contains(&gain.track_index) {
            return Err(error_track_gains(format!(
                "el índice de pista T{} está fuera del rango admitido 1..=6",
                gain.track_index
            )));
        }
        let db = gain.gain_db.raw();
        if !db.is_finite() || !(GANANCIA_MIN_DB..=GANANCIA_MAX_DB).contains(&db) {
            return Err(error_track_gains(format!(
                "la ganancia {db} dB de T{} está fuera del rango admitido ({GANANCIA_MIN_DB}..={GANANCIA_MAX_DB} dB)",
                gain.track_index
            )));
        }
        // `Decibels::to_linear` devuelve 0.0 para -96 dB (silencio digital) y no finitos.
        let factor = if gain.muted {
            0.0
        } else {
            Decibels(db).to_linear()
        };
        ganancias.insert(gain.track_index, (factor, gain.muted));
    }

    if track_gains.is_empty() {
        return Ok(PlanRemix {
            ganancias,
            modo: None,
            audio_remixed: false,
        });
    }

    if !con_backend {
        // Sin decoder PCM inyectado solo se admite silenciar pistas (banderas `tkhd`); jamás se
        // escalan bytes comprimidos AAC/Opus.
        for gain in track_gains {
            if !gain.muted && gain.gain_db.raw() != 0.0 {
                return Err(error_track_gains(
                    "sin backend PCM inyectado solo se admite silenciar (muted=true) o 0 dB; el remix con ganancia real requiere exportar_fmp4_frame_exact_y_remix_pcm_streaming con un PcmDecoder/PcmEncoder del Composition Root",
                ));
            }
        }
        return Ok(PlanRemix {
            ganancias,
            modo: None,
            audio_remixed: true,
        });
    }

    for gain in track_gains {
        if !inventario.iter().any(|p| p.track_index == gain.track_index) {
            return Err(error_track_gains(format!(
                "la pista T{} no existe en el contenedor: no se puede aplicar su ganancia/muteo",
                gain.track_index
            )));
        }
    }
    let Some(master) = inventario.iter().find(|p| p.track_index == 1) else {
        return Err(error_track_gains(
            "el contenedor no declara Track 1 Master Mix: no hay pista maestra que regenerar",
        ));
    };
    if master.codec != Some(AudioCodec::AacLc) {
        return Err(error_track_gains(format!(
            "el remix PCM real solo re-codifica Track 1 AAC-LC (`mp4a`); la pista master usa `{}`",
            String::from_utf8_lossy(&master.codigo_fourcc)
        )));
    }
    let stems: Vec<&PistaAudioContenedor> =
        inventario.iter().filter(|p| p.track_index >= 2).collect();
    for stem in &stems {
        if stem.codec.is_none() {
            return Err(error_track_gains(format!(
                "el stem T{} usa un codec `{}` no soportado por el dominio PCM",
                stem.track_index,
                String::from_utf8_lossy(&stem.codigo_fourcc)
            )));
        }
    }
    let modo = if stems.is_empty() {
        ModoRemix::SoloMaster
    } else {
        ModoRemix::MezclaDeStems
    };
    Ok(PlanRemix {
        ganancias,
        modo: Some(modo),
        audio_remixed: true,
    })
}

/// Estado inter-fragmento del remix PCM real: decoders/encoder con estado y línea de tiempo del
/// Track 1 Master Mix regenerado (`48 kHz`: un tick = una muestra).
struct EstadoRemixPcm<'b> {
    backend: &'b mut dyn BackendAudioPcm,
    inventario: Vec<PistaAudioContenedor>,
    ganancias: BTreeMap<u8, (f32, bool)>,
    modo: ModoRemix,
    pista_maestro: PistaAudioPcm,
    decodificadores: BTreeMap<u32, Box<dyn PcmDecoder>>,
    codificador: Option<Box<dyn PcmEncoder>>,
    /// Tick absoluto del primer sample PCM inyectado al encoder del Master.
    origen_maestro_abs: Option<u64>,
    /// Total de frames PCM ya inyectados al encoder (define el `tfdt` de cada paquete).
    muestras_maestro_fed: u64,
    /// Total de paquetes AAC emitidos para Track 1 (cada uno cubre `TICKS_POR_FRAME_AAC`).
    paquetes_maestro_emitidos: u64,
}

impl<'b> EstadoRemixPcm<'b> {
    fn nuevo(
        backend: &'b mut dyn BackendAudioPcm,
        inventario: Vec<PistaAudioContenedor>,
        ganancias: BTreeMap<u8, (f32, bool)>,
        modo: ModoRemix,
    ) -> Self {
        Self {
            backend,
            inventario,
            ganancias,
            modo,
            pista_maestro: PistaAudioPcm {
                track_index: 1,
                codec: AudioCodec::AacLc,
                sample_rate_hz: PCM_SAMPLE_RATE_HZ,
                channels: PCM_CHANNELS,
            },
            decodificadores: BTreeMap::new(),
            codificador: None,
            origen_maestro_abs: None,
            muestras_maestro_fed: 0,
            paquetes_maestro_emitidos: 0,
        }
    }

    /// Ganancia lineal y muteo configurados para una pista (por defecto `0 dB` sin muteo).
    fn factor_y_muteo(&self, track_index: u8) -> (f32, bool) {
        self.ganancias
            .get(&track_index)
            .copied()
            .unwrap_or((1.0, false))
    }

    fn decodificador(&mut self, track_id: u32) -> Result<&mut Box<dyn PcmDecoder>, MambaError> {
        if !self.decodificadores.contains_key(&track_id) {
            let pista = self
                .inventario
                .iter()
                .find(|p| p.track_id == track_id)
                .cloned()
                .ok_or_else(|| {
                    error_decoder_pcm(format!("no hay descriptor PCM para track_id {track_id}"))
                })?;
            let codec = pista.codec.ok_or_else(|| {
                error_decoder_pcm(format!(
                    "el codec `{}` de track_id {track_id} no es decodificable por el dominio PCM",
                    String::from_utf8_lossy(&pista.codigo_fourcc)
                ))
            })?;
            let descripcion = PistaAudioPcm {
                track_index: pista.track_index,
                codec,
                sample_rate_hz: PCM_SAMPLE_RATE_HZ,
                channels: PCM_CHANNELS,
            };
            let decodificador = self.backend.crear_decodificador(&descripcion)?;
            self.decodificadores.insert(track_id, decodificador);
        }
        self.decodificadores
            .get_mut(&track_id)
            .ok_or_else(|| error_decoder_pcm("decoder PCM no disponible"))
    }

    fn codificador(&mut self) -> Result<&mut Box<dyn PcmEncoder>, MambaError> {
        if self.codificador.is_none() {
            let descripcion = self.pista_maestro.clone();
            let codificador = self.backend.crear_codificador(&descripcion)?;
            self.codificador = Some(codificador);
        }
        self.codificador.as_mut().ok_or_else(|| MambaError::Audio {
            detalle: "el backend no devolvió un codificador PCM para el Master Mix".to_owned(),
        })
    }

    fn drenar_maestro(&mut self) -> Result<Vec<Vec<u8>>, MambaError> {
        match self.codificador.as_mut() {
            Some(codificador) => codificador.drenar(),
            None => Ok(Vec::new()),
        }
    }

    /// Anexa paquetes AAC del Master al `traf` de Track 1 con `tfdt` coherente y orden canónico.
    fn anexar_paquetes_maestro(
        &mut self,
        trafs: &mut Vec<ParsedTraf>,
        paquetes: Vec<Vec<u8>>,
        origen_abs: u64,
        ancla: u64,
    ) {
        if paquetes.is_empty() {
            return;
        }
        let track_maestro = VIDEO_TRACK_ID + 1;
        let base_abs = origen_abs.saturating_add(
            self.paquetes_maestro_emitidos
                .saturating_mul(u64::from(TICKS_POR_FRAME_AAC)),
        );
        let base_rel = base_abs.saturating_sub(ancla);
        let nuevos: Vec<FragmentSample> = paquetes
            .into_iter()
            .map(|payload| FragmentSample {
                duration_ticks: TICKS_POR_FRAME_AAC,
                cts_offset_ticks: 0,
                is_keyframe: true,
                payload,
            })
            .collect();
        self.paquetes_maestro_emitidos = self
            .paquetes_maestro_emitidos
            .saturating_add(u64::try_from(nuevos.len()).unwrap_or(0));
        if let Some(existente) = trafs.iter_mut().find(|t| t.track_id == track_maestro) {
            existente.samples.extend(nuevos);
        } else {
            trafs.push(ParsedTraf {
                track_id: track_maestro,
                base_decode_time_ticks: base_rel,
                samples: nuevos,
            });
        }
        trafs.sort_by_key(|t| t.track_id);
    }

    /// Regenera el `traf` de Track 1 Master Mix del fragmento: decode stems → mezcla PCM con
    /// ganancias/muteo → limitador `-0.5 dBFS` → re-encode AAC-LC con `tfdt`/duraciones exactas.
    fn regenerar_maestro(
        &mut self,
        trafs: &mut Vec<ParsedTraf>,
        inicios: &BTreeMap<u32, u64>,
        ancla: u64,
    ) -> Result<(), MambaError> {
        let track_maestro = VIDEO_TRACK_ID + 1;
        let inicio_master = inicios.get(&track_maestro).copied();
        let duracion_master = trafs
            .iter()
            .find(|t| t.track_id == track_maestro)
            .map(ParsedTraf::total_duration_ticks);

        // Piezas PCM decodificadas: `(índice lógico de pista, inicio absoluto en ticks, PCM)`.
        let mut piezas: Vec<(u8, u64, Vec<i16>)> = Vec::new();
        match self.modo {
            ModoRemix::MezclaDeStems => {
                for traf in trafs.iter() {
                    let Some(logico) = indice_logico(traf.track_id) else {
                        continue;
                    };
                    if logico < 2 || traf.samples.is_empty() {
                        continue;
                    }
                    let Some(&inicio) = inicios.get(&traf.track_id) else {
                        continue;
                    };
                    let mut pcm: Vec<i16> = Vec::new();
                    {
                        let decodificador = self.decodificador(traf.track_id)?;
                        for sample in &traf.samples {
                            pcm.extend(decodificador.decodificar(&sample.payload)?);
                        }
                    }
                    if pcm.is_empty() {
                        continue;
                    }
                    if pcm.len() / usize::from(PCM_CHANNELS) > LIMITE_FRAMES_PCM_POR_FRAGMENTO {
                        return Err(MambaError::Validacion {
                            campo: "fragmento".to_owned(),
                            detalle: format!(
                                "el stem T{logico} del fragmento supera el tope PCM de {LIMITE_FRAMES_PCM_POR_FRAGMENTO} frames para remix"
                            ),
                        });
                    }
                    piezas.push((logico, inicio, pcm));
                }
                // El payload comprimido original de Track 1 se descarta: se reemplaza por el nuevo
                // Master Mix re-codificado desde los stems.
                trafs.retain(|t| t.track_id != track_maestro);
            }
            ModoRemix::SoloMaster => {
                let Some(pos) = trafs.iter().position(|t| t.track_id == track_maestro) else {
                    return Ok(());
                };
                let traf_master = trafs.remove(pos);
                let mut pcm: Vec<i16> = Vec::new();
                {
                    let decodificador = self.decodificador(track_maestro)?;
                    for sample in &traf_master.samples {
                        pcm.extend(decodificador.decodificar(&sample.payload)?);
                    }
                }
                if pcm.len() / usize::from(PCM_CHANNELS) > LIMITE_FRAMES_PCM_POR_FRAGMENTO {
                    return Err(MambaError::Validacion {
                        campo: "fragmento".to_owned(),
                        detalle: format!(
                            "Track 1 del fragmento supera el tope PCM de {LIMITE_FRAMES_PCM_POR_FRAGMENTO} frames para remix"
                        ),
                    });
                }
                if !pcm.is_empty() {
                    let inicio = inicio_master.unwrap_or(traf_master.base_decode_time_ticks);
                    piezas.push((1, inicio, pcm));
                }
            }
        }

        // Tramo temporal a regenerar: unión del Master original y los stems decodificados.
        let mut span_ini = u64::MAX;
        let mut span_fin = 0u64;
        let mut hay_span = false;
        if let (Some(ini), Some(dur)) = (inicio_master, duracion_master) {
            span_ini = ini;
            span_fin = ini.saturating_add(dur);
            hay_span = true;
        }
        for (_, ini, pcm) in &piezas {
            let frames = u64::try_from(pcm.len() / usize::from(PCM_CHANNELS)).unwrap_or(0);
            span_ini = span_ini.min(*ini);
            span_fin = span_fin.max(ini.saturating_add(frames));
            hay_span = true;
        }
        if !hay_span {
            return Ok(());
        }
        let frames_span = usize::try_from(span_fin.saturating_sub(span_ini)).unwrap_or(usize::MAX);
        if frames_span > LIMITE_FRAMES_PCM_POR_FRAGMENTO {
            return Err(MambaError::Validacion {
                campo: "fragmento".to_owned(),
                detalle: format!(
                    "el tramo de audio del fragmento ({frames_span} frames) supera el tope PCM de {LIMITE_FRAMES_PCM_POR_FRAGMENTO}"
                ),
            });
        }

        // Mezcla en punto flotante (i16 como escala) para admitir amplificación real sin recortes.
        let mut mezcla: Vec<f32> = vec![0.0; frames_span.saturating_mul(usize::from(PCM_CHANNELS))];
        for (logico, ini, pcm) in &piezas {
            // En modo SoloMaster la pieza ES Track 1: su ganancia se aplica una sola vez como
            // fader maestro al final; en MezclaDeStems cada pieza es un stem T2..T6.
            let factor = if self.modo == ModoRemix::SoloMaster {
                1.0
            } else {
                self.factor_y_muteo(*logico).0
            };
            if factor <= 0.0 {
                continue;
            }
            let frames_pieza = pcm.len() / usize::from(PCM_CHANNELS);
            let usables = &pcm[..frames_pieza * usize::from(PCM_CHANNELS)];
            let offset = usize::try_from(ini.saturating_sub(span_ini)).unwrap_or(usize::MAX);
            for frame in 0..frames_pieza {
                let destino = offset.saturating_add(frame);
                if destino >= frames_span {
                    break;
                }
                let origen = frame * usize::from(PCM_CHANNELS);
                let dest = destino * usize::from(PCM_CHANNELS);
                mezcla[dest] += f32::from(usables[origen]) * factor;
                mezcla[dest + 1] += f32::from(usables[origen + 1]) * factor;
            }
        }
        let (factor_maestro, _) = self.factor_y_muteo(1);
        let mut bloque: Vec<i16> = Vec::with_capacity(mezcla.len());
        for valor in &mezcla {
            let escalado = (valor * factor_maestro).clamp(-TECHO_MASTER_I16, TECHO_MASTER_I16);
            bloque.push(escalado.round() as i16);
        }

        // Encadenar el PCM con la línea de tiempo continua del encoder (huecos = silencio exacto).
        match self.origen_maestro_abs {
            None => {
                self.origen_maestro_abs = Some(span_ini);
            }
            Some(origen) => {
                let fin_previo = origen.saturating_add(self.muestras_maestro_fed);
                if span_ini > fin_previo {
                    let hueco = usize::try_from(span_ini - fin_previo).unwrap_or(usize::MAX);
                    if hueco > LIMITE_FRAMES_PCM_POR_FRAGMENTO {
                        return Err(MambaError::Validacion {
                            campo: "fragmento".to_owned(),
                            detalle: format!(
                                "hueco de audio de {hueco} frames entre fragmentos supera el tope PCM de {LIMITE_FRAMES_PCM_POR_FRAGMENTO}"
                            ),
                        });
                    }
                    let mut con_hueco = vec![0i16; hueco.saturating_mul(usize::from(PCM_CHANNELS))];
                    con_hueco.extend_from_slice(&bloque);
                    bloque = con_hueco;
                } else if span_ini < fin_previo {
                    let salto = usize::try_from(fin_previo - span_ini).unwrap_or(usize::MAX);
                    let frames_bloque = bloque.len() / usize::from(PCM_CHANNELS);
                    if salto >= frames_bloque {
                        bloque.clear();
                    } else {
                        bloque.drain(..salto.saturating_mul(usize::from(PCM_CHANNELS)));
                    }
                }
            }
        }
        if bloque.is_empty() {
            return Ok(());
        }

        let origen = self.origen_maestro_abs.unwrap_or(span_ini);
        let paquetes = self.codificador()?.codificar(&bloque)?;
        let frames_codificados =
            u64::try_from(bloque.len() / usize::from(PCM_CHANNELS)).unwrap_or(0);
        self.muestras_maestro_fed = self.muestras_maestro_fed.saturating_add(frames_codificados);
        self.anexar_paquetes_maestro(trafs, paquetes, origen, ancla);
        Ok(())
    }

    fn anexar_cola_maestro(
        &mut self,
        trafs: &mut Vec<ParsedTraf>,
        paquetes: Vec<Vec<u8>>,
        ancla: u64,
    ) {
        let origen = self.origen_maestro_abs.unwrap_or(ancla);
        self.anexar_paquetes_maestro(trafs, paquetes, origen, ancla);
    }
}

/// Construye y escribe un fragmento `moof`+`mdat` aplicando el tope estricto de tamaño.
fn escribir_fragmento_export<W: Write>(
    writer: &mut W,
    trafs: &[ParsedTraf],
    seq: &mut u32,
    bytes_written: &mut u64,
    max_target_bytes: Option<u64>,
) -> Result<(), MambaError> {
    if trafs.is_empty() {
        return Ok(());
    }
    let refs: Vec<TrackFragmentData<'_>> = trafs
        .iter()
        .map(|t| TrackFragmentData {
            track_id: t.track_id,
            base_decode_time_ticks: t.base_decode_time_ticks,
            samples: &t.samples,
        })
        .collect();
    let frag_bytes = construir_fragmento_multipista(*seq, &refs)?;
    let frag_len = u64::try_from(frag_bytes.len()).unwrap_or(0);

    // Modo Discord target: jamás cortar fragmentos ni duración para entrar en el límite.
    if let Some(limit) = max_target_bytes
        && bytes_written.saturating_add(frag_len) > limit
    {
        return Err(MambaError::Validacion {
            campo: "target_mb".to_owned(),
            detalle:
                "el clip no entra en el objetivo sin cortar la duración ni recodificar; elegí un objetivo mayor o usá modo reencode"
                    .to_owned(),
        });
    }

    writer
        .write_all(&frag_bytes)
        .map_err(|e| err_io("escribir fragmento de la exportación", e))?;
    *bytes_written = bytes_written.saturating_add(frag_len);
    *seq = seq.saturating_add(1);
    Ok(())
}

/// Exportación **Frame-Exact** con **Remix de Audio Post-Grabación** (`T2..T6 → Track 1 Master Mix`)
/// y soporte opcional de límite estricto de tamaño (`max_target_bytes`) para Discord 1-Click.
///
/// Esta variante en memoria no inyecta backend PCM: solo admite silenciar pistas por `tkhd`
/// (ver [`exportar_fmp4_frame_exact_y_remix_pcm`] para el remix real con decode/encode AAC).
/// Nunca trunca fragmentos para cumplir el límite: si el resultado no entra, devuelve error.
pub fn exportar_fmp4_frame_exact_y_remix(
    input: &[u8],
    in_ms: Milliseconds,
    out_ms: Milliseconds,
    track_gains: &[TrackRemixGain],
    max_target_bytes: Option<usize>,
) -> Result<StudioEditResult, MambaError> {
    let mut out = Vec::new();
    let res = exportar_fmp4_frame_exact_y_remix_streaming(
        &mut Cursor::new(input),
        &mut out,
        in_ms,
        out_ms,
        track_gains,
        max_target_bytes
            .map(u64::try_from)
            .transpose()
            .map_err(|_| MambaError::Validacion {
                campo: "target_mb".to_owned(),
                detalle: "el objetivo de tamaño supera el rango admitido".to_owned(),
            })?,
    )?;
    Ok(StudioEditResult {
        bytes: out,
        duration_ms: res.duration_ms,
        fragments_written: res.fragments_written,
        audio_remixed: res.audio_remixed,
    })
}

/// Exportación **Frame-Exact** con **Remix de Audio PCM real** (`T2..T6 → Track 1 Master Mix`).
///
/// Decodifica cada stem AAC-LC con el [`BackendAudioPcm`] inyectado, aplica ganancias/muteo en
/// dominio PCM, re-codifica Track 1 con el encoder del backend y actualiza `tfdt`/`trun`/`tkhd`.
/// Si el backend no está disponible o el codec no se puede decodificar, devuelve error explícito
/// sin mutar los payloads comprimidos ni generar audio falso.
pub fn exportar_fmp4_frame_exact_y_remix_pcm(
    input: &[u8],
    in_ms: Milliseconds,
    out_ms: Milliseconds,
    track_gains: &[TrackRemixGain],
    max_target_bytes: Option<usize>,
    backend: &mut dyn BackendAudioPcm,
) -> Result<StudioEditResult, MambaError> {
    let mut out = Vec::new();
    let res = exportar_fmp4_frame_exact_y_remix_pcm_streaming(
        &mut Cursor::new(input),
        &mut out,
        in_ms,
        out_ms,
        track_gains,
        max_target_bytes
            .map(u64::try_from)
            .transpose()
            .map_err(|_| MambaError::Validacion {
                campo: "target_mb".to_owned(),
                detalle: "el objetivo de tamaño supera el rango admitido".to_owned(),
            })?,
        backend,
    )?;
    Ok(StudioEditResult {
        bytes: out,
        duration_ms: res.duration_ms,
        fragments_written: res.fragments_written,
        audio_remixed: res.audio_remixed,
    })
}

/// Variante *streaming* de la exportación Frame-Exact con remix de audio.
///
/// El único remix posible sin backend PCM en este crate es habilitar/silenciar pistas
/// cambiando `track_enabled` en `tkhd` (nunca se mutan bytes comprimidos AAC/Opus).
/// Se rechaza cualquier ganancia distinta de `muted == true` o `0 dB`; para el remix real en
/// dominio PCM usá [`exportar_fmp4_frame_exact_y_remix_pcm_streaming`].
///
/// Conserva el GOP completo desde el último IDR hasta `out_ms` (sin forzar keyframes ni
/// descartar frames de referencia) y rebasa todas las pistas contra un ancla común.
pub fn exportar_fmp4_frame_exact_y_remix_streaming<R: Read + Seek, W: Write>(
    reader: &mut R,
    writer: &mut W,
    in_ms: Milliseconds,
    out_ms: Milliseconds,
    track_gains: &[TrackRemixGain],
    max_target_bytes: Option<u64>,
) -> Result<StudioEditResultStreaming, MambaError> {
    exportar_remix_interno(
        reader,
        writer,
        in_ms,
        out_ms,
        track_gains,
        max_target_bytes,
        None,
    )
}

/// Variante *streaming* con **backend PCM inyectado por el Composition Root** (`mamba-daemon`).
///
/// - Con `track_gains` no vacío, decodifica los stems (`T2..T6`, o Track 1 si es el único audio)
///   a PCM `48 kHz` estéreo, mezcla con ganancia lineal (`10^(dB/20)`) y muteo, aplica el
///   limitador `-0.5 dBFS` del Master y re-codifica AAC-LC reemplazando Track 1.
/// - Sin `track_gains`, no toca el audio (stream-copy exacto).
/// - Si `track_gains` pide una pista inexistente, un codec no decodificable o un Master no
///   AAC-LC, devuelve error explícito antes de escribir un fragmento.
/// - Los stems muteados conservan su payload comprimido intacto y se deshabilitan en `tkhd`.
pub fn exportar_fmp4_frame_exact_y_remix_pcm_streaming<R: Read + Seek, W: Write>(
    reader: &mut R,
    writer: &mut W,
    in_ms: Milliseconds,
    out_ms: Milliseconds,
    track_gains: &[TrackRemixGain],
    max_target_bytes: Option<u64>,
    backend: &mut dyn BackendAudioPcm,
) -> Result<StudioEditResultStreaming, MambaError> {
    exportar_remix_interno(
        reader,
        writer,
        in_ms,
        out_ms,
        track_gains,
        max_target_bytes,
        Some(backend),
    )
}

/// Implementación común: exportación Frame-Exact con remix opcional inyectado por backend.
fn exportar_remix_interno<R: Read + Seek, W: Write>(
    reader: &mut R,
    writer: &mut W,
    in_ms: Milliseconds,
    out_ms: Milliseconds,
    track_gains: &[TrackRemixGain],
    max_target_bytes: Option<u64>,
    backend: Option<&mut dyn BackendAudioPcm>,
) -> Result<StudioEditResultStreaming, MambaError> {
    validar_rango_recorte(in_ms, out_ms)?;
    let mut lector = LectorFmp4Streaming::nuevo(reader)?;
    let tracks_count = lector.audio_tracks_count();
    let inventario = inventario_audio(lector.tracks());

    let in_video_ticks = ms_a_ticks(in_ms.raw(), VIDEO_TIMESCALE);
    let out_video_ticks = ms_a_ticks(out_ms.raw(), VIDEO_TIMESCALE);
    let in_audio_ticks = ms_a_ticks(in_ms.raw(), AUDIO_TIMESCALE);
    let out_audio_ticks = ms_a_ticks(out_ms.raw(), AUDIO_TIMESCALE);

    // Validar la semántica de ganancias antes de escribir un solo byte.
    let plan = planificar_remix(track_gains, &inventario, backend.is_some())?;
    let audio_remixed = plan.audio_remixed;
    let gain_map: BTreeMap<u8, &TrackRemixGain> =
        track_gains.iter().map(|g| (g.track_index, g)).collect();

    // Ajustar banderas `tkhd` del segmento inicial para pistas muteadas (Track 1 siempre activo)
    let mut init_segment = lector.init_segment().to_vec();
    if audio_remixed {
        actualizar_flags_tkhd_en_init(&mut init_segment, &gain_map);
    }
    writer
        .write_all(&init_segment)
        .map_err(|e| err_io("escribir segmento inicial de la exportación", e))?;
    let mut bytes_written = u64::try_from(init_segment.len()).unwrap_or(0);

    let mut estado_remix: Option<EstadoRemixPcm<'_>> = match (backend, plan.modo) {
        (Some(backend), Some(modo)) => Some(EstadoRemixPcm::nuevo(
            backend,
            inventario,
            plan.ganancias,
            modo,
        )),
        _ => None,
    };

    let mut seq = 1u32;
    let mut ancla_ticks: Option<u64> = None;
    let mut total_video_ticks = 0u64;
    let mut video_iniciado = false;
    // Con remix PCM se retiene un fragmento: la cola del encoder AAC (`drenar`) pertenece al
    // último fragmento escrito y debe anexarse antes de serializarlo.
    let mut fragmento_pendiente: Option<Vec<ParsedTraf>> = None;

    while let Some(frag) = lector.siguiente_fragmento()? {
        if frag.video_end_ms() <= in_ms.raw() || frag.video_start_ms() >= out_ms.raw() {
            continue;
        }

        let mut recortados: Vec<(ParsedTraf, u64)> = Vec::with_capacity(frag.trafs.len());
        for traf in &frag.trafs {
            let is_video = traf.track_id == VIDEO_TRACK_ID;
            let (win_start, win_end) = if is_video {
                (in_video_ticks, out_video_ticks)
            } else {
                (in_audio_ticks, out_audio_ticks)
            };

            let mut cur_t = traf.base_decode_time_ticks;
            let mut kept: Vec<FragmentSample> = Vec::new();
            let mut primer_ticks: Option<u64> = None;

            if is_video {
                // Buscar el último IDR <= win_start dentro del fragmento; conservar desde allí
                // todos los frames hasta que dejen de solapar la ventana (GOP completo).
                let mut indice_idr: Option<usize> = None;
                let mut t = traf.base_decode_time_ticks;
                if video_iniciado {
                    indice_idr = Some(0);
                    primer_ticks = Some(traf.base_decode_time_ticks);
                } else {
                    for (idx, sample) in traf.samples.iter().enumerate() {
                        if sample.is_keyframe && t <= win_start {
                            indice_idr = Some(idx);
                            primer_ticks = Some(t);
                        }
                        t = t.saturating_add(u64::from(sample.duration_ticks));
                    }
                    if indice_idr.is_none() {
                        let primer_es_idr = traf.samples.first().is_some_and(|sm| sm.is_keyframe)
                            && traf.base_decode_time_ticks <= win_start;
                        if primer_es_idr {
                            indice_idr = Some(0);
                            primer_ticks = Some(traf.base_decode_time_ticks);
                        } else {
                            return Err(MambaError::Validacion {
                                campo: "in_ms..out_ms".to_owned(),
                                detalle: "el rango solicitado no tiene un IDR previo en el fragmento; frame-exact sin recodificar exige clave de referencia".to_owned(),
                            });
                        }
                    }
                }
                let idr_idx = indice_idr.unwrap_or(0);
                if !traf.samples.is_empty() {
                    video_iniciado = true;
                }
                cur_t = traf.base_decode_time_ticks;
                for (idx, sample) in traf.samples.iter().enumerate() {
                    let sample_end = cur_t.saturating_add(u64::from(sample.duration_ticks));
                    if idx >= idr_idx {
                        let overlaps = sample_end > win_start && cur_t < win_end;
                        if cur_t < win_end || overlaps {
                            kept.push(sample.clone());
                        } else {
                            break;
                        }
                    }
                    cur_t = sample_end;
                }
                // Recalcular primer_ticks desde el primer sample realmente conservado.
                if !kept.is_empty() {
                    let mut t2 = traf.base_decode_time_ticks;
                    for idx in 0..traf.samples.len() {
                        if idx == idr_idx {
                            primer_ticks = Some(t2);
                            break;
                        }
                        t2 = t2.saturating_add(u64::from(traf.samples[idx].duration_ticks));
                    }
                }
            } else {
                for sample in &traf.samples {
                    let sample_end = cur_t.saturating_add(u64::from(sample.duration_ticks));
                    if sample_end > win_start && cur_t < win_end {
                        if primer_ticks.is_none() {
                            primer_ticks = Some(cur_t);
                        }
                        kept.push(sample.clone());
                    }
                    cur_t = sample_end;
                }
            }

            if kept.is_empty() {
                continue;
            }
            let inicio = primer_ticks.unwrap_or(traf.base_decode_time_ticks);
            recortados.push((
                ParsedTraf {
                    track_id: traf.track_id,
                    base_decode_time_ticks: 0,
                    samples: kept,
                },
                inicio,
            ));
        }

        if recortados.is_empty() {
            continue;
        }
        let ancla = *ancla_ticks.get_or_insert_with(|| {
            let min_video = recortados
                .iter()
                .filter(|(t, _)| t.track_id == VIDEO_TRACK_ID)
                .map(|(_, inicio)| *inicio)
                .min();
            let min_todas = recortados
                .iter()
                .map(|(_, inicio)| *inicio)
                .min()
                .unwrap_or(0);
            min_video.map_or(min_todas, |v| v.min(min_todas))
        });

        let mut trimmed_trafs: Vec<ParsedTraf> = Vec::with_capacity(recortados.len());
        let mut inicios_fragmento: BTreeMap<u32, u64> = BTreeMap::new();
        for (mut traf, inicio) in recortados {
            traf.base_decode_time_ticks = inicio.saturating_sub(ancla);
            let dur_kept: u64 = traf
                .samples
                .iter()
                .map(|s| u64::from(s.duration_ticks))
                .sum();
            if traf.track_id == VIDEO_TRACK_ID {
                total_video_ticks = total_video_ticks.saturating_add(dur_kept);
            } else {
                inicios_fragmento.insert(traf.track_id, inicio);
            }
            trimmed_trafs.push(traf);
        }

        if let Some(estado) = estado_remix.as_mut() {
            // Reemplaza Track 1 por el Master Mix re-codificado desde los stems decodificados.
            estado.regenerar_maestro(&mut trimmed_trafs, &inicios_fragmento, ancla)?;
            // Retener el fragmento hasta conocer la cola del encoder AAC (`drenar`).
            if let Some(previo) = fragmento_pendiente.replace(trimmed_trafs) {
                escribir_fragmento_export(
                    writer,
                    &previo,
                    &mut seq,
                    &mut bytes_written,
                    max_target_bytes,
                )?;
            }
        } else {
            escribir_fragmento_export(
                writer,
                &trimmed_trafs,
                &mut seq,
                &mut bytes_written,
                max_target_bytes,
            )?;
        }
    }

    if let Some(estado) = estado_remix.as_mut() {
        // La cola de frames AAC emitida al drenar el encoder pertenece al último fragmento.
        let cola = estado.drenar_maestro()?;
        if let Some(mut pendiente) = fragmento_pendiente.take() {
            let ancla_global = ancla_ticks.unwrap_or(0);
            estado.anexar_cola_maestro(&mut pendiente, cola, ancla_global);
            escribir_fragmento_export(
                writer,
                &pendiente,
                &mut seq,
                &mut bytes_written,
                max_target_bytes,
            )?;
        }
    }

    if seq == 1 {
        return Err(MambaError::Validacion {
            campo: "in_ms..out_ms".to_owned(),
            detalle: "no quedaron cuadros reproducibles dentro del rango de exportación".to_owned(),
        });
    }

    let duration_ms =
        Milliseconds(total_video_ticks.saturating_mul(1_000) / u64::from(VIDEO_TIMESCALE));
    let esperado_ms = out_ms.raw().saturating_sub(in_ms.raw());
    if duration_ms
        .raw()
        .saturating_add(MARGEN_KEYFRAME_MS)
        .lt(&esperado_ms)
    {
        return Err(MambaError::Validacion {
            campo: "in_ms..out_ms".to_owned(),
            detalle: format!(
                "la duración exportada ({} ms) no cubre el rango solicitado ({} ms) con margen de keyframe",
                duration_ms.raw(),
                esperado_ms
            ),
        });
    }

    Ok(StudioEditResultStreaming {
        duration_ms,
        fragments_written: seq.saturating_sub(1),
        audio_remixed,
        bytes_written,
        tracks_count,
    })
}

/// Huella de compatibilidad de pistas, códec, dimensiones y FPS entre clips a unir.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FirmaCompatibilidad {
    pistas: Vec<(u32, [u8; 4], [u8; 4], u32)>,
    dimensiones: Option<(u32, u32)>,
    ticks_video: Option<u32>,
    init_segment: Vec<u8>,
}

fn firma_de_compatibilidad<R: Read + Seek>(
    lector: &mut LectorFmp4Streaming<R>,
) -> Result<FirmaCompatibilidad, MambaError> {
    let pistas = lector
        .tracks()
        .iter()
        .map(|t| (t.track_id, t.handler_type, t.codec_fourcc, t.timescale))
        .collect();
    let dimensiones = leer_dimensiones_tkhd(lector.init_segment());
    let (conteo, ticks_video) = lector.conteo_muestras_y_fps()?;
    let fragmentos: usize = conteo.values().sum();
    if fragmentos == 0 {
        return Err(MambaError::Validacion {
            campo: "clip_ids".to_owned(),
            detalle: "uno de los clips no contiene muestras de audio/video para unir".to_owned(),
        });
    }
    Ok(FirmaCompatibilidad {
        pistas,
        dimensiones,
        ticks_video,
        init_segment: lector.init_segment().to_vec(),
    })
}

fn leer_dimensiones_tkhd(init: &[u8]) -> Option<(u32, u32)> {
    let mut pos = 0usize;
    while pos + 8 <= init.len() {
        let size =
            u32::from_be_bytes([init[pos], init[pos + 1], init[pos + 2], init[pos + 3]]) as usize;
        if size < 8 || pos + size > init.len() {
            break;
        }
        if &init[pos + 4..pos + 8] == b"moov" {
            let moov_end = pos + size;
            let mut mpos = pos + 8;
            while mpos + 8 <= moov_end {
                let tsize = u32::from_be_bytes([
                    init[mpos],
                    init[mpos + 1],
                    init[mpos + 2],
                    init[mpos + 3],
                ]) as usize;
                if tsize < 8 || mpos + tsize > moov_end {
                    break;
                }
                if &init[mpos + 4..mpos + 8] == b"trak" {
                    let trak = &init[mpos + 8..mpos + tsize];
                    let mut tpos = 0usize;
                    while tpos + 8 <= trak.len() {
                        let sz = u32::from_be_bytes([
                            trak[tpos],
                            trak[tpos + 1],
                            trak[tpos + 2],
                            trak[tpos + 3],
                        ]) as usize;
                        if sz < 8 || tpos + sz > trak.len() {
                            break;
                        }
                        if &trak[tpos + 4..tpos + 8] == b"tkhd" {
                            let sub = &trak[tpos + 8..tpos + sz];
                            let off = if sub.first().copied() == Some(1) {
                                88
                            } else {
                                76
                            };
                            if sub.len() >= off + 8 {
                                let w = u32::from_be_bytes([
                                    sub[off],
                                    sub[off + 1],
                                    sub[off + 2],
                                    sub[off + 3],
                                ]) >> 16;
                                let h = u32::from_be_bytes([
                                    sub[off + 4],
                                    sub[off + 5],
                                    sub[off + 6],
                                    sub[off + 7],
                                ]) >> 16;
                                if w > 0 && h > 0 {
                                    return Some((w, h));
                                }
                            }
                        }
                        tpos += sz;
                    }
                }
                mpos += tsize;
            }
        }
        pos += size;
    }
    None
}

/// **Stitcher rápido** de 2 o más clips `fMP4` en un solo archivo continuo sin recodificar.
pub fn unir_clips_fmp4(clips: &[&[u8]]) -> Result<StudioEditResult, MambaError> {
    let mut readers: Vec<Box<dyn ReadSeek + '_>> = clips
        .iter()
        .map(|raw| Box::new(Cursor::new(*raw)) as Box<dyn ReadSeek + '_>)
        .collect();
    let mut out = Vec::new();
    let res = unir_clips_fmp4_streaming(&mut readers, &mut out)?;
    Ok(StudioEditResult {
        bytes: out,
        duration_ms: res.duration_ms,
        fragments_written: res.fragments_written,
        audio_remixed: res.audio_remixed,
    })
}

/// Variante *streaming* del Stitcher: valida compatibilidad de todos los clips ANTES de
/// escribir y re-basa los `tfdt` de forma monotónica y exacta (`90_000 Hz` / `48_000 Hz`).
pub fn unir_clips_fmp4_streaming<'a, W: Write>(
    readers: &mut [Box<dyn ReadSeek + 'a>],
    writer: &mut W,
) -> Result<StudioEditResultStreaming, MambaError> {
    if readers.len() < 2 {
        return Err(MambaError::Validacion {
            campo: "clip_ids".to_owned(),
            detalle: "el Stitcher requiere al menos 2 clips para unir".to_owned(),
        });
    }

    // Fase 1: validar cabeceras y compatibilidad antes de escribir un solo byte.
    let mut referencia: Option<FirmaCompatibilidad> = None;
    for (idx, reader) in readers.iter_mut().enumerate() {
        let mut lector =
            LectorFmp4Streaming::nuevo(reader.as_mut()).map_err(|e| MambaError::Muxer {
                detalle: format!("clip #{idx} inválido para Stitcher: {e}"),
            })?;
        let firma = firma_de_compatibilidad(&mut lector)?;
        if let Some(esperada) = &referencia
            && &firma != esperada
        {
            return Err(MambaError::Validacion {
                campo: "clip_ids".to_owned(),
                detalle:
                    "los clips no son compatibles para unir (pistas, códec, parámetros de sample entry, dimensiones o FPS distintos)"
                        .to_owned(),
            });
        }
        referencia = Some(firma);
    }

    let (tracks_count, mut bytes_written) = {
        let primero = LectorFmp4Streaming::nuevo(readers[0].as_mut())?;
        let tracks_count = primero.audio_tracks_count();
        writer
            .write_all(primero.init_segment())
            .map_err(|e| err_io("escribir segmento inicial del Stitcher", e))?;
        let bytes_written = u64::try_from(primero.init_segment().len()).unwrap_or(0);
        (tracks_count, bytes_written)
    };

    let mut seq = 1u32;
    let mut track_cursors: BTreeMap<u32, u64> = BTreeMap::new();
    let mut total_video_ticks = 0u64;

    for reader in readers.iter_mut() {
        let mut lector = LectorFmp4Streaming::nuevo(reader.as_mut())?;
        while let Some(frag) = lector.siguiente_fragmento()? {
            let mut entries: Vec<(u32, u64, &[FragmentSample])> =
                Vec::with_capacity(frag.trafs.len());
            for traf in &frag.trafs {
                let base = *track_cursors.get(&traf.track_id).unwrap_or(&0);
                let dur = traf.total_duration_ticks();
                track_cursors.insert(traf.track_id, base.saturating_add(dur));
                if traf.track_id == VIDEO_TRACK_ID {
                    total_video_ticks = total_video_ticks.saturating_add(dur);
                }
                entries.push((traf.track_id, base, &traf.samples));
            }
            let refs: Vec<TrackFragmentData<'_>> = entries
                .iter()
                .map(|(track_id, base_dt, samples)| TrackFragmentData {
                    track_id: *track_id,
                    base_decode_time_ticks: *base_dt,
                    samples,
                })
                .collect();
            let frag_bytes = construir_fragmento_multipista(seq, &refs)?;
            writer
                .write_all(&frag_bytes)
                .map_err(|e| err_io("escribir fragmento del Stitcher", e))?;
            bytes_written =
                bytes_written.saturating_add(u64::try_from(frag_bytes.len()).unwrap_or(0));
            seq = seq.saturating_add(1);
        }
    }

    Ok(StudioEditResultStreaming {
        duration_ms: Milliseconds(
            total_video_ticks.saturating_mul(1_000) / u64::from(VIDEO_TIMESCALE),
        ),
        fragments_written: seq.saturating_sub(1),
        audio_remixed: false,
        bytes_written,
        tracks_count,
    })
}

/// Acumulador de picos PCM reales por pista para reducir a `bins` una sola vez.
struct AcumuladorWaveform {
    /// `(inicio_muestra, fin_muestra, pico_normalizado)` en orden de decodificación.
    paquetes: Vec<(u64, u64, f32)>,
    /// Total de muestras (frames) decodificadas de la pista.
    total_muestras: u64,
}

impl AcumuladorWaveform {
    fn nuevo() -> Self {
        Self {
            paquetes: Vec::new(),
            total_muestras: 0,
        }
    }

    fn agregar(&mut self, pcm: &[i16]) -> Result<(), MambaError> {
        if self.paquetes.len() >= MAX_PAQUETES_WAVEFORM_POR_PISTA {
            return Err(MambaError::Validacion {
                campo: "waveform_bins".to_owned(),
                detalle: format!(
                    "la pista supera el tope de {MAX_PAQUETES_WAVEFORM_POR_PISTA} paquetes para calcular waveforms reales en memoria"
                ),
            });
        }
        let frames = u64::try_from(pcm.len() / usize::from(PCM_CHANNELS)).unwrap_or(0);
        let pico = pcm
            .iter()
            .map(|s| f32::from(*s).abs() / 32768.0)
            .fold(0.0f32, f32::max)
            .clamp(0.0, 1.0);
        let inicio = self.total_muestras;
        let fin = inicio.saturating_add(frames);
        self.paquetes.push((inicio, fin, pico));
        self.total_muestras = fin;
        Ok(())
    }

    /// Reduce los picos por paquete a `bins` barras por máximo en la ventana temporal de cada una.
    fn a_bins(&self, bins: usize) -> Vec<f32> {
        let mut salida = vec![0.0f32; bins];
        if bins == 0 || self.paquetes.is_empty() || self.total_muestras == 0 {
            return salida;
        }
        let mut desde = 0usize;
        let total = self.total_muestras;
        let bins_u64 = u64::try_from(bins).unwrap_or(1);
        for (indice, slot) in salida.iter_mut().enumerate() {
            let indice_u64 = u64::try_from(indice).unwrap_or(0);
            let inicio_bin = total.saturating_mul(indice_u64) / bins_u64;
            let fin_bin = total.saturating_mul(indice_u64.saturating_add(1)) / bins_u64;
            while desde < self.paquetes.len() && self.paquetes[desde].1 <= inicio_bin {
                desde = desde.saturating_add(1);
            }
            let mut cursor = desde;
            let mut max_pico = 0.0f32;
            while cursor < self.paquetes.len() && self.paquetes[cursor].0 < fin_bin {
                max_pico = max_pico.max(self.paquetes[cursor].2);
                cursor = cursor.saturating_add(1);
            }
            *slot = max_pico.clamp(0.0, 1.0);
        }
        salida
    }
}

/// Extrae el catálogo de pistas de audio embebidas y waveforms reales (picos PCM `0.0..=1.0`).
///
/// Requiere un [`BackendAudioPcm`] inyectado por el Composition Root (`mamba-daemon`): decodifica
/// cada pista desde su bitstream AAC-LC/Opus a PCM y mide el pico real por ventana. **No** existe
/// un camino silencioso que devuelva picos sintéticos: sin backend se devuelve error explícito
/// (ver [`extraer_waveforms_y_pistas_pcm`]).
pub fn extraer_waveforms_y_pistas(
    input: &[u8],
    bins: usize,
) -> Result<(Vec<ClipAudioTrackInfo>, Vec<TrackWaveform>), MambaError> {
    extraer_waveforms_y_pistas_streaming(&mut Cursor::new(input), bins)
}

/// Variante *streaming* sin backend PCM: **siempre** devuelve error explícito `decoder_pcm`.
///
/// Antes esta función devolvía picos `0.0` presentados como waveforms reales (`waveforms_available`
/// falso); ahora el `mamba-daemon` debe inyectar un backend y llamar a
/// [`extraer_waveforms_y_pistas_pcm_streaming`], o marcar `waveforms_available = false`.
pub fn extraer_waveforms_y_pistas_streaming<R: Read + Seek>(
    _reader: &mut R,
    _bins: usize,
) -> Result<(Vec<ClipAudioTrackInfo>, Vec<TrackWaveform>), MambaError> {
    Err(error_decoder_pcm(
        "las waveforms reales requieren un backend PCM inyectado por el Composition Root (usá extraer_waveforms_y_pistas_pcm_streaming con mamba_encode::MfAacDecoder); no se fabrican picos sintéticos desde bytes comprimidos",
    ))
}

/// Extrae pistas y waveforms reales decodificando cada pista a PCM con el backend inyectado.
pub fn extraer_waveforms_y_pistas_pcm(
    input: &[u8],
    bins: usize,
    backend: &mut dyn BackendAudioPcm,
) -> Result<(Vec<ClipAudioTrackInfo>, Vec<TrackWaveform>), MambaError> {
    extraer_waveforms_y_pistas_pcm_streaming(&mut Cursor::new(input), bins, backend)
}

/// Variante *streaming* de waveforms reales: lee un fragmento por vez y acumula el pico RMS de
/// cada paquete decodificado (memoria acotada por [`MAX_PAQUETES_WAVEFORM_POR_PISTA`]).
pub fn extraer_waveforms_y_pistas_pcm_streaming<R: Read + Seek>(
    reader: &mut R,
    bins: usize,
    backend: &mut dyn BackendAudioPcm,
) -> Result<(Vec<ClipAudioTrackInfo>, Vec<TrackWaveform>), MambaError> {
    let mut lector = LectorFmp4Streaming::nuevo(reader)?;
    let tracks_info: Vec<TrackSummary> = lector.tracks().to_vec();
    let audio_tracks = extraer_pistas_de_tracks(&tracks_info);
    if audio_tracks.is_empty() {
        return Ok((audio_tracks, Vec::new()));
    }
    let inventario = inventario_audio(&tracks_info);
    let bin_count = bins.clamp(16, 256);

    let mut decodificadores: BTreeMap<u32, Box<dyn PcmDecoder>> = BTreeMap::new();
    let mut acumuladores: BTreeMap<u32, AcumuladorWaveform> = BTreeMap::new();
    for pista in &inventario {
        let codec = pista.codec.ok_or_else(|| {
            error_decoder_pcm(format!(
                "la pista T{} usa el codec `{}` no decodificable por el dominio PCM",
                pista.track_index,
                String::from_utf8_lossy(&pista.codigo_fourcc)
            ))
        })?;
        let descripcion = PistaAudioPcm {
            track_index: pista.track_index,
            codec,
            sample_rate_hz: PCM_SAMPLE_RATE_HZ,
            channels: PCM_CHANNELS,
        };
        let decodificador = backend.crear_decodificador(&descripcion)?;
        decodificadores.insert(pista.track_id, decodificador);
        acumuladores.insert(pista.track_id, AcumuladorWaveform::nuevo());
    }

    while let Some(fragmento) = lector.siguiente_fragmento()? {
        for traf in &fragmento.trafs {
            let (Some(decodificador), Some(acumulador)) = (
                decodificadores.get_mut(&traf.track_id),
                acumuladores.get_mut(&traf.track_id),
            ) else {
                continue;
            };
            for sample in &traf.samples {
                let pcm = decodificador.decodificar(&sample.payload)?;
                acumulador.agregar(&pcm)?;
            }
        }
    }

    let mut waveforms = Vec::with_capacity(audio_tracks.len());
    for info in &audio_tracks {
        let track_id = VIDEO_TRACK_ID + u32::from(info.track_index);
        let peaks = acumuladores
            .get(&track_id)
            .map_or_else(|| vec![0.0f32; bin_count], |acc| acc.a_bins(bin_count));
        waveforms.push(TrackWaveform {
            track_index: info.track_index,
            label: info.name.clone(),
            peaks,
        });
    }
    Ok((audio_tracks, waveforms))
}

fn extraer_pistas_de_tracks(tracks: &[TrackSummary]) -> Vec<ClipAudioTrackInfo> {
    tracks
        .iter()
        .filter(|t| &t.handler_type == b"soun")
        .map(|t| {
            let track_index = u8::try_from(t.track_id.saturating_sub(VIDEO_TRACK_ID)).unwrap_or(1);
            ClipAudioTrackInfo {
                track_index,
                name: if t.name.is_empty() {
                    format!("Pista T{track_index}")
                } else {
                    t.name.clone()
                },
                codec: String::from_utf8_lossy(&t.codec_fourcc).into_owned(),
                enabled: t.enabled,
                is_master: track_index == 1,
            }
        })
        .collect()
}

fn validar_rango_recorte(in_ms: Milliseconds, out_ms: Milliseconds) -> Result<(), MambaError> {
    if out_ms.raw() <= in_ms.raw() {
        return Err(MambaError::Validacion {
            campo: "in_ms..out_ms".to_owned(),
            detalle: "el punto de salida (Out) debe ser estrictamente mayor que el de entrada (In)"
                .to_owned(),
        });
    }
    Ok(())
}

fn ms_a_ticks(ms: u64, timescale: u32) -> u64 {
    let num = u128::from(ms).saturating_mul(u128::from(timescale));
    u64::try_from(num / 1_000).unwrap_or(u64::MAX)
}

fn actualizar_flags_tkhd_en_init(init: &mut [u8], gain_map: &BTreeMap<u8, &TrackRemixGain>) {
    // Recorre `moov` -> `trak` -> `tkhd` y desactiva `track_enabled` (bit 0) en pistas muteadas T2..T6
    let mut pos = 0usize;
    while pos + 8 <= init.len() {
        let size =
            u32::from_be_bytes([init[pos], init[pos + 1], init[pos + 2], init[pos + 3]]) as usize;
        if size < 8 || pos + size > init.len() {
            break;
        }
        if &init[pos + 4..pos + 8] == b"moov" {
            let moov_end = pos + size;
            let mut mpos = pos + 8;
            while mpos + 8 <= moov_end {
                let tsize = u32::from_be_bytes([
                    init[mpos],
                    init[mpos + 1],
                    init[mpos + 2],
                    init[mpos + 3],
                ]) as usize;
                if tsize < 8 || mpos + tsize > moov_end {
                    break;
                }
                if &init[mpos + 4..mpos + 8] == b"trak" {
                    actualizar_tkhd_en_trak(&mut init[mpos + 8..mpos + tsize], gain_map);
                }
                mpos += tsize;
            }
        }
        pos += size;
    }
}

fn actualizar_tkhd_en_trak(trak: &mut [u8], gain_map: &BTreeMap<u8, &TrackRemixGain>) {
    let mut pos = 0usize;
    while pos + 8 <= trak.len() {
        let size =
            u32::from_be_bytes([trak[pos], trak[pos + 1], trak[pos + 2], trak[pos + 3]]) as usize;
        if size < 8 || pos + size > trak.len() {
            break;
        }
        if &trak[pos + 4..pos + 8] == b"tkhd" && size >= 32 {
            let sub = &mut trak[pos + 8..pos + size];
            let version = sub[0];
            let id_off = if version == 1 { 20 } else { 12 };
            if id_off + 4 <= sub.len() {
                let track_id = u32::from_be_bytes([
                    sub[id_off],
                    sub[id_off + 1],
                    sub[id_off + 2],
                    sub[id_off + 3],
                ]);
                if track_id > VIDEO_TRACK_ID + 1 {
                    let logical_idx = u8::try_from(track_id - VIDEO_TRACK_ID).unwrap_or(0);
                    if let Some(cfg) = gain_map.get(&logical_idx) {
                        if cfg.muted {
                            sub[3] &= !0x01;
                        } else {
                            sub[3] |= 0x01;
                        }
                    }
                }
            }
        }
        pos += size;
    }
}

struct SampleMeta {
    duration_ticks: u32,
    size: usize,
    is_keyframe: bool,
    cts_offset_ticks: i32,
}

struct ParsedTrafHeader {
    track_id: u32,
    base_decode_time_ticks: u64,
    data_offset: i32,
    samples: Vec<SampleMeta>,
}

fn parsear_moof_headers(body: &[u8]) -> Result<Vec<ParsedTrafHeader>, MambaError> {
    let mut trafs = Vec::new();
    let mut pos = 0usize;
    let mut cajas = 0usize;
    while pos + 8 <= body.len() {
        let Some(caja) = crate::inspect::leer_caja(body, pos, "moof-studio")? else {
            break;
        };
        cajas += 1;
        if cajas > 4096 {
            return Err(MambaError::Muxer {
                detalle: "demasiadas cajas dentro de moof al editar clip".to_owned(),
            });
        }
        if &caja.fourcc == b"traf" {
            trafs.push(parsear_traf_header(caja.body)?);
        }
        pos += caja.total_len;
    }
    Ok(trafs)
}

fn leer_u32_opcional(data: &[u8], pos: usize) -> Option<u32> {
    let b = data.get(pos..pos + 4)?;
    Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

fn parsear_traf_header(body: &[u8]) -> Result<ParsedTrafHeader, MambaError> {
    let mut track_id = 0u32;
    let mut tfdt = 0u64;
    let mut data_offset = 0i32;
    let mut default_duration = 0u32;
    let mut default_size = 0u32;
    let mut default_flags = 0u32;
    let mut samples: Vec<SampleMeta> = Vec::new();

    let mut pos = 0usize;
    let mut cajas = 0usize;
    while pos + 8 <= body.len() {
        let Some(caja) = crate::inspect::leer_caja(body, pos, "traf-studio")? else {
            break;
        };
        cajas += 1;
        if cajas > 4096 {
            return Err(MambaError::Muxer {
                detalle: "demasiadas cajas dentro de traf al editar clip".to_owned(),
            });
        }
        let sub = caja.body;
        match &caja.fourcc {
            b"tfhd" if sub.len() >= 8 => {
                let flags = u32::from_be_bytes([0, sub[1], sub[2], sub[3]]);
                track_id = leer_u32_opcional(sub, 4).unwrap_or(0);
                let mut cursor = 8usize;
                if (flags & 0x00_0001) != 0 {
                    cursor = cursor.saturating_add(8);
                }
                if (flags & 0x00_0002) != 0 {
                    cursor = cursor.saturating_add(4);
                }
                if (flags & 0x00_0008) != 0 {
                    default_duration = leer_u32_opcional(sub, cursor).unwrap_or(0);
                    cursor = cursor.saturating_add(4);
                }
                if (flags & 0x00_0010) != 0 {
                    default_size = leer_u32_opcional(sub, cursor).unwrap_or(0);
                    cursor = cursor.saturating_add(4);
                }
                if (flags & 0x00_0020) != 0 {
                    default_flags = leer_u32_opcional(sub, cursor).unwrap_or(0);
                }
            }
            b"tfdt" if sub.len() >= 8 => {
                if sub[0] == 1 && sub.len() >= 12 {
                    tfdt = u64::from_be_bytes([
                        sub[4], sub[5], sub[6], sub[7], sub[8], sub[9], sub[10], sub[11],
                    ]);
                } else {
                    tfdt = u64::from(leer_u32_opcional(sub, 4).unwrap_or(0));
                }
            }
            b"trun" if sub.len() >= 8 => {
                let flags = u32::from_be_bytes([0, sub[1], sub[2], sub[3]]);
                let count = leer_u32_opcional(sub, 4).unwrap_or(0);
                if count > crate::inspect::MAX_MUESTRAS_POR_TRUN {
                    return Err(MambaError::Muxer {
                        detalle: format!(
                            "trun declara {count} muestras, excede el máximo {}",
                            crate::inspect::MAX_MUESTRAS_POR_TRUN
                        ),
                    });
                }
                let count_usize = count as usize;
                let mut cursor = 8usize;
                if (flags & 0x00_0001) != 0 {
                    let Some(off) = leer_u32_opcional(sub, cursor) else {
                        return Err(MambaError::Muxer {
                            detalle: "trun con data_offset truncado al editar clip".to_owned(),
                        });
                    };
                    let off_i32 = i32::from_be_bytes(off.to_be_bytes());
                    if off_i32 < 0 {
                        return Err(MambaError::Muxer {
                            detalle: format!(
                                "trun con data_offset negativo ({off_i32}) al editar clip"
                            ),
                        });
                    }
                    data_offset = off_i32;
                    cursor += 4;
                }
                let mut first_sample_flags: Option<u32> = None;
                if (flags & 0x00_0004) != 0 {
                    let Some(v) = leer_u32_opcional(sub, cursor) else {
                        return Err(MambaError::Muxer {
                            detalle: "trun con first_sample_flags truncado al editar clip"
                                .to_owned(),
                        });
                    };
                    first_sample_flags = Some(v);
                    cursor += 4;
                }
                let has_dur = (flags & 0x00_0100) != 0;
                let has_size = (flags & 0x00_0200) != 0;
                let has_flags = (flags & 0x00_0400) != 0;
                let has_cts = (flags & 0x00_0800) != 0;
                let campos = usize::from(has_dur)
                    + usize::from(has_size)
                    + usize::from(has_flags)
                    + usize::from(has_cts);
                let bytes_requeridos = campos
                    .checked_mul(count_usize)
                    .and_then(|v| v.checked_mul(4))
                    .ok_or_else(|| MambaError::Muxer {
                        detalle: "tamaño de trun desbordado al editar clip".to_owned(),
                    })?;
                let restantes = sub.len().saturating_sub(cursor);
                if bytes_requeridos > restantes {
                    return Err(MambaError::Muxer {
                        detalle: format!(
                            "trun declara {count} muestras ({bytes_requeridos} bytes) pero solo quedan {restantes} bytes"
                        ),
                    });
                }
                samples
                    .try_reserve(count_usize)
                    .map_err(|_| MambaError::Muxer {
                        detalle: "no hay memoria para las muestras del trun".to_owned(),
                    })?;
                for idx in 0..count_usize {
                    let duration_ticks = if has_dur {
                        let v =
                            leer_u32_opcional(sub, cursor).ok_or_else(|| MambaError::Muxer {
                                detalle: "trun truncado en duración".to_owned(),
                            })?;
                        cursor += 4;
                        v
                    } else {
                        default_duration
                    };
                    let size_u32 = if has_size {
                        let v =
                            leer_u32_opcional(sub, cursor).ok_or_else(|| MambaError::Muxer {
                                detalle: "trun truncado en tamaño".to_owned(),
                            })?;
                        cursor += 4;
                        v
                    } else {
                        default_size
                    };
                    let sample_flags = if has_flags {
                        let v =
                            leer_u32_opcional(sub, cursor).ok_or_else(|| MambaError::Muxer {
                                detalle: "trun truncado en flags".to_owned(),
                            })?;
                        cursor += 4;
                        v
                    } else if idx == 0 {
                        first_sample_flags.unwrap_or(default_flags)
                    } else {
                        default_flags
                    };
                    let cts_offset_ticks = if has_cts {
                        let v =
                            leer_u32_opcional(sub, cursor).ok_or_else(|| MambaError::Muxer {
                                detalle: "trun truncado en cts".to_owned(),
                            })?;
                        cursor += 4;
                        i32::from_be_bytes(v.to_be_bytes())
                    } else {
                        0
                    };
                    let size = usize::try_from(size_u32).map_err(|_| MambaError::Muxer {
                        detalle: "tamaño de muestra fuera de rango usize".to_owned(),
                    })?;
                    samples.push(SampleMeta {
                        duration_ticks,
                        size,
                        is_keyframe: (sample_flags & 0x0001_0000) == 0,
                        cts_offset_ticks,
                    });
                }
            }
            _ => {}
        }
        pos += caja.total_len;
    }
    if track_id == 0 {
        return Err(MambaError::Muxer {
            detalle: "traf sin track_id válido en tfhd al editar clip".to_owned(),
        });
    }
    Ok(ParsedTrafHeader {
        track_id,
        base_decode_time_ticks: tfdt,
        data_offset,
        samples,
    })
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use mamba_common::audio::{AudioCodec, AudioTrackConfig, EncodedAudioPacket};
    use mamba_common::config::VideoCodec;
    use mamba_common::constants::HNS_PER_SECOND;
    use mamba_common::media::EncodedVideoPacket;
    use mamba_common::types::{BitrateKbps, Decibels, Hns, TrackIndex};

    use super::*;
    use crate::writer::{Fmp4Muxer, Fmp4MuxerConfig};

    fn construir_fmp4_prueba(segundos: u32) -> Result<Vec<u8>, MambaError> {
        construir_fmp4_prueba_con_config(segundos, 1920, 1080, 30)
    }

    fn construir_fmp4_prueba_con_config(
        segundos: u32,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<Vec<u8>, MambaError> {
        let mut tracks = Vec::new();
        for (idx, nombre) in [
            (1, "Track 1 — Master Mix"),
            (2, "Track 2 — FiveM Juego"),
            (3, "Track 3 — Discord"),
        ] {
            let track = TrackIndex::new(idx)?;
            tracks.push(AudioTrackConfig::estandar(
                track,
                nombre,
                AudioCodec::AacLc,
                BitrateKbps(192),
            ));
        }

        let cfg = Fmp4MuxerConfig::estandar(width, height, fps, VideoCodec::H264)
            .con_pistas_audio(tracks)?;
        let mut buf = Vec::new();
        let mut muxer = Fmp4Muxer::nuevo(&mut buf, cfg)?;

        let frame_hns = HNS_PER_SECOND / i64::from(fps);
        let total_frames = segundos * fps;
        for f in 0..total_frames {
            let is_idr = f % (fps * 2) == 0;
            let pts = Hns(i64::from(f) * frame_hns);
            let mut data = Vec::new();
            if is_idr {
                // SPS + PPS + IDR Annex-B mínimo válido
                data.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xAC, 0xD9]);
                data.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0]);
                data.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x10]);
            } else {
                data.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9A, 0x22, 0x11, 0x09]);
            }
            muxer.escribir_paquete(&EncodedVideoPacket {
                pts,
                dts: pts,
                duration: Hns(frame_hns),
                is_keyframe: is_idr,
                codec: VideoCodec::H264,
                data,
                codec_private_data: None,
            })?;

            for t_idx in 1..=3u8 {
                let track = TrackIndex::new(t_idx)?;
                let mut audio_data = vec![0x21, 0x10, 0x99, 0xC0, 0xA5, 0xB4, 0x88, 0x77];
                audio_data[2] = 128u8.saturating_add(t_idx * 25);
                muxer.escribir_paquete_audio(&EncodedAudioPacket {
                    track,
                    pts,
                    duration: Hns(frame_hns),
                    codec: AudioCodec::AacLc,
                    data: audio_data,
                    codec_private_data: None,
                })?;
            }
        }
        let (_escritor, _stats) = muxer.finalizar()?;
        Ok(buf)
    }

    // ---------------------------------------------------------------------------------------
    // Backend PCM "fake" determinista para tests: el payload comprimido del fixture ES PCM16
    // little-endian estéreo (`1024` frames por paquete) y el encoder trocea el PCM en frames
    // de `1024` muestras sin comprimir. Permite verificar el remix y las waveforms reales sin
    // depender de Media Foundation ni mutar bytes de audio real.
    // ---------------------------------------------------------------------------------------

    /// Frames por paquete AAC-LC falso (`1024` muestras = `1024` ticks a `48 kHz`).
    const FRAMES_POR_PAQUETE_FALSO: usize = 1024;

    fn pcm_bytes_a_muestras(bytes: &[u8]) -> Vec<i16> {
        bytes
            .chunks_exact(2)
            .map(|par| i16::from_le_bytes([par[0], par[1]]))
            .collect()
    }

    fn muestras_a_pcm_bytes(pcm: &[i16]) -> Vec<u8> {
        let mut out = Vec::with_capacity(pcm.len() * 2);
        for muestra in pcm {
            out.extend_from_slice(&muestra.to_le_bytes());
        }
        out
    }

    /// Paquete PCM falso: onda cuadrada determinista de amplitud `amplitud` (i16) en ambos canales.
    fn paquete_pcm_falso(amplitud: i16, frame_base: u64) -> Vec<u8> {
        let mut pcm = Vec::with_capacity(FRAMES_POR_PAQUETE_FALSO * usize::from(PCM_CHANNELS));
        for frame in 0..FRAMES_POR_PAQUETE_FALSO as u64 {
            let positivo = ((frame_base + frame) / 256).is_multiple_of(2);
            let valor = if positivo { amplitud } else { -amplitud };
            pcm.push(valor);
            pcm.push(valor);
        }
        muestras_a_pcm_bytes(&pcm)
    }

    /// Decoder *fake*: interpreta el payload del fixture como PCM16 LE estéreo.
    struct DecoderFakePcm;

    impl PcmDecoder for DecoderFakePcm {
        fn decodificar(&mut self, paquete: &[u8]) -> Result<Vec<i16>, MambaError> {
            Ok(pcm_bytes_a_muestras(paquete))
        }
    }

    /// Encoder *fake*: re-encuadra el PCM en paquetes de `1024` frames (rellenando con silencio).
    #[derive(Default)]
    struct EncoderFakePcm {
        pendiente: Vec<i16>,
    }

    impl EncoderFakePcm {
        fn emitir(&mut self, rellenar_resto: bool, salida: &mut Vec<Vec<u8>>) {
            let muestras_por_paquete = FRAMES_POR_PAQUETE_FALSO * usize::from(PCM_CHANNELS);
            while self.pendiente.len() >= muestras_por_paquete {
                let bloque: Vec<i16> = self.pendiente.drain(..muestras_por_paquete).collect();
                salida.push(muestras_a_pcm_bytes(&bloque));
            }
            if rellenar_resto && !self.pendiente.is_empty() {
                let mut resto = std::mem::take(&mut self.pendiente);
                resto.resize(muestras_por_paquete, 0i16);
                salida.push(muestras_a_pcm_bytes(&resto));
            }
        }
    }

    impl PcmEncoder for EncoderFakePcm {
        fn codificar(&mut self, pcm: &[i16]) -> Result<Vec<Vec<u8>>, MambaError> {
            self.pendiente.extend_from_slice(pcm);
            let mut salida = Vec::new();
            self.emitir(false, &mut salida);
            Ok(salida)
        }

        fn drenar(&mut self) -> Result<Vec<Vec<u8>>, MambaError> {
            let mut salida = Vec::new();
            self.emitir(true, &mut salida);
            Ok(salida)
        }
    }

    /// Backend *fake* completo: decoders/encoders PCM deterministas en memoria.
    struct BackendFakePcm;

    impl BackendAudioPcm for BackendFakePcm {
        fn crear_decodificador(
            &mut self,
            pista: &PistaAudioPcm,
        ) -> Result<Box<dyn PcmDecoder>, MambaError> {
            if pista.sample_rate_hz != PCM_SAMPLE_RATE_HZ || pista.channels != PCM_CHANNELS {
                return Err(error_decoder_pcm(
                    "el backend fake solo admite PCM 48 kHz estéreo",
                ));
            }
            Ok(Box::new(DecoderFakePcm))
        }

        fn crear_codificador(
            &mut self,
            _pista: &PistaAudioPcm,
        ) -> Result<Box<dyn PcmEncoder>, MambaError> {
            Ok(Box::new(EncoderFakePcm::default()))
        }
    }

    /// Construye un `fMP4` con video H.264 mínimo y 1..=3 pistas AAC-LC cuyos payloads son PCM
    /// falso real (`1024` ticks = `1024` frames por paquete) con la amplitud indicada por pista.
    fn construir_fmp4_pcm_falso(segundos: u32, amplitudes: &[i16]) -> Result<Vec<u8>, MambaError> {
        let fps = 30u32;
        let mut tracks = Vec::new();
        let nombres = [
            "Track 1 — Master Mix",
            "Track 2 — FiveM Juego",
            "Track 3 — Discord",
        ];
        for (offset, _) in amplitudes.iter().enumerate() {
            let idx = u8::try_from(offset + 1).unwrap_or(1);
            let nombre = nombres.get(offset).copied().unwrap_or("Pista");
            tracks.push(AudioTrackConfig::estandar(
                TrackIndex::new(idx)?,
                nombre,
                AudioCodec::AacLc,
                BitrateKbps(192),
            ));
        }
        let cfg = Fmp4MuxerConfig::estandar(1920, 1080, fps, VideoCodec::H264)
            .con_pistas_audio(tracks)?;
        let mut buf = Vec::new();
        let mut muxer = Fmp4Muxer::nuevo(&mut buf, cfg)?;

        let frame_hns = HNS_PER_SECOND / i64::from(fps);
        let total_video_frames = segundos * fps;
        // 47 paquetes de 1024 ticks por segundo ≈ 1.0027 s de audio por segundo de video.
        let total_paquetes_audio = usize::try_from(segundos).unwrap_or(0) * 47;
        let pts_audio = |indice: usize| -> Hns {
            let ticks = u64::try_from(indice).unwrap_or(0).saturating_mul(1024);
            Hns(i64::try_from(ticks.saturating_mul(10_000_000) / 48_000).unwrap_or(0))
        };
        let mut siguiente_paquete = 0usize;

        let escribir_audio_pendiente = |muxer: &mut Fmp4Muxer<&mut Vec<u8>>,
                                        hasta_hns: i64,
                                        siguiente: &mut usize|
         -> Result<(), MambaError> {
            while *siguiente < total_paquetes_audio && pts_audio(*siguiente).raw() < hasta_hns {
                let base_frame = u64::try_from(*siguiente).unwrap_or(0) * 1024;
                for (offset, amplitud) in amplitudes.iter().enumerate() {
                    let idx = u8::try_from(offset + 1).unwrap_or(1);
                    let track = TrackIndex::new(idx)?;
                    muxer.escribir_paquete_audio(&EncodedAudioPacket {
                        track,
                        pts: pts_audio(*siguiente),
                        duration: Hns(213_333),
                        codec: AudioCodec::AacLc,
                        data: paquete_pcm_falso(*amplitud, base_frame),
                        codec_private_data: None,
                    })?;
                }
                *siguiente = siguiente.saturating_add(1);
            }
            Ok(())
        };

        for f in 0..total_video_frames {
            let is_idr = f % (fps * 2) == 0;
            let pts = Hns(i64::from(f) * frame_hns);
            let mut data = Vec::new();
            if is_idr {
                data.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xAC, 0xD9]);
                data.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0]);
                data.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x10]);
            } else {
                data.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9A, 0x22, 0x11, 0x09]);
            }
            muxer.escribir_paquete(&EncodedVideoPacket {
                pts,
                dts: pts,
                duration: Hns(frame_hns),
                is_keyframe: is_idr,
                codec: VideoCodec::H264,
                data,
                codec_private_data: None,
            })?;
            let fin_frame_hns = i64::from(f + 1) * frame_hns;
            escribir_audio_pendiente(&mut muxer, fin_frame_hns, &mut siguiente_paquete)?;
        }
        escribir_audio_pendiente(&mut muxer, i64::MAX / 2, &mut siguiente_paquete)?;
        let (_escritor, _stats) = muxer.finalizar()?;
        Ok(buf)
    }

    /// Decodifica los payloads de una pista del `fMP4` con el decoder *fake* y devuelve su PCM.
    fn pcm_de_pista(clip: &[u8], track_id: u32) -> Result<Vec<i16>, MambaError> {
        let mut lector = LectorFmp4Streaming::nuevo(Cursor::new(clip))?;
        let mut pcm = Vec::new();
        let mut decoder = DecoderFakePcm;
        while let Some(frag) = lector.siguiente_fragmento()? {
            if let Some(traf) = frag.trafs.iter().find(|t| t.track_id == track_id) {
                for sample in &traf.samples {
                    pcm.extend(decoder.decodificar(&sample.payload)?);
                }
            }
        }
        Ok(pcm)
    }

    /// Duración total en ticks (`48 kHz`) de una pista del `fMP4` sumando `trun`.
    fn duracion_ticks_de_pista(clip: &[u8], track_id: u32) -> Result<u64, MambaError> {
        let mut lector = LectorFmp4Streaming::nuevo(Cursor::new(clip))?;
        let mut total = 0u64;
        while let Some(frag) = lector.siguiente_fragmento()? {
            if let Some(traf) = frag.trafs.iter().find(|t| t.track_id == track_id) {
                total = total.saturating_add(traf.total_duration_ticks());
            }
        }
        Ok(total)
    }

    #[test]
    fn recorte_lossless_rebasa_timestamps_y_mantiene_fmp4_valido() -> Result<(), MambaError> {
        let clip = construir_fmp4_prueba(6)?;
        let res = recortar_fmp4_lossless(&clip, Milliseconds(2_000), Milliseconds(4_000))?;
        let insp = inspeccionar_fmp4(&res.bytes)?;
        assert!(insp.has_ftyp && insp.has_moov);
        assert!(insp.timestamps_monotonicos());
        assert_eq!(insp.complete_fragments[0].base_decode_time_ticks, 0);
        assert!(res.duration_ms.raw() >= 1_900 && res.duration_ms.raw() <= 2_200);
        Ok(())
    }

    #[test]
    fn exportacion_con_remix_y_stitcher_producen_fmp4_integro() -> Result<(), MambaError> {
        let clip_a = construir_fmp4_prueba(4)?;
        let clip_b = construir_fmp4_prueba(2)?;

        let remix = exportar_fmp4_frame_exact_y_remix(
            &clip_a,
            Milliseconds(500),
            Milliseconds(3_500),
            &[
                TrackRemixGain {
                    track_index: 2,
                    gain_db: Decibels(0.0),
                    muted: false,
                },
                TrackRemixGain {
                    track_index: 3,
                    gain_db: Decibels(-96.0),
                    muted: true,
                },
            ],
            None,
        )?;
        assert!(remix.audio_remixed);
        let insp_remix = inspeccionar_fmp4(&remix.bytes)?;
        assert!(insp_remix.has_ftyp && insp_remix.has_moov);
        assert!(insp_remix.timestamps_monotonicos());
        // Track 3 (mp4 track_id 4) debe quedar deshabilitada en tkhd mientras Track 1 sigue activa
        let t1 = insp_remix.tracks.iter().find(|t| t.track_id == 2);
        let t3 = insp_remix.tracks.iter().find(|t| t.track_id == 4);
        assert_eq!(t1.map(|t| t.enabled), Some(true));
        assert_eq!(t3.map(|t| t.enabled), Some(false));

        let stitched = unir_clips_fmp4(&[&clip_a, &clip_b])?;
        let insp_stitch = inspeccionar_fmp4(&stitched.bytes)?;
        assert!(insp_stitch.timestamps_monotonicos());
        assert!(stitched.duration_ms.raw() >= 5_800);

        let (pistas, waves) = extraer_waveforms_y_pistas_pcm(&clip_a, 48, &mut BackendFakePcm)?;
        assert_eq!(pistas.len(), 3);
        assert_eq!(waves.len(), 3);
        assert_eq!(waves[0].peaks.len(), 48);
        Ok(())
    }

    #[test]
    fn streaming_produce_misma_inspeccion_que_version_en_memoria() -> Result<(), MambaError> {
        let clip = construir_fmp4_prueba(6)?;
        let mut out_trim = Vec::new();
        let trim_stream = recortar_fmp4_lossless_streaming(
            &mut Cursor::new(&clip),
            &mut out_trim,
            Milliseconds(2_000),
            Milliseconds(4_000),
        )?;
        let trim_mem = recortar_fmp4_lossless(&clip, Milliseconds(2_000), Milliseconds(4_000))?;
        assert_eq!(out_trim, trim_mem.bytes);
        assert_eq!(trim_stream.duration_ms, trim_mem.duration_ms);
        assert_eq!(
            trim_stream.bytes_written,
            u64::try_from(out_trim.len()).unwrap_or(0)
        );
        assert_eq!(trim_stream.tracks_count, 3);
        assert_eq!(
            inspeccionar_fmp4(&out_trim)?,
            inspeccionar_fmp4(&trim_mem.bytes)?
        );

        let mut out_export = Vec::new();
        let export_stream = exportar_fmp4_frame_exact_y_remix_streaming(
            &mut Cursor::new(&clip),
            &mut out_export,
            Milliseconds(500),
            Milliseconds(3_500),
            &[TrackRemixGain {
                track_index: 3,
                gain_db: Decibels(-96.0),
                muted: true,
            }],
            None,
        )?;
        let export_mem = exportar_fmp4_frame_exact_y_remix(
            &clip,
            Milliseconds(500),
            Milliseconds(3_500),
            &[TrackRemixGain {
                track_index: 3,
                gain_db: Decibels(-96.0),
                muted: true,
            }],
            None,
        )?;
        assert_eq!(out_export, export_mem.bytes);
        assert_eq!(export_stream.duration_ms, export_mem.duration_ms);
        assert_eq!(export_stream.tracks_count, 3);
        assert_eq!(
            inspeccionar_fmp4(&out_export)?,
            inspeccionar_fmp4(&export_mem.bytes)?
        );

        let clip_b = construir_fmp4_prueba(2)?;
        let mut readers: Vec<Box<dyn ReadSeek + '_>> =
            vec![Box::new(Cursor::new(&clip)), Box::new(Cursor::new(&clip_b))];
        let mut out_stitch = Vec::new();
        let stitch_stream = unir_clips_fmp4_streaming(&mut readers, &mut out_stitch)?;
        let stitch_mem = unir_clips_fmp4(&[&clip, &clip_b])?;
        assert_eq!(out_stitch, stitch_mem.bytes);
        assert_eq!(stitch_stream.duration_ms, stitch_mem.duration_ms);
        assert_eq!(
            inspeccionar_fmp4(&out_stitch)?,
            inspeccionar_fmp4(&stitch_mem.bytes)?
        );

        let (pistas_s, waves_s) = extraer_waveforms_y_pistas_pcm_streaming(
            &mut Cursor::new(&clip),
            48,
            &mut BackendFakePcm,
        )?;
        let (pistas_m, waves_m) = extraer_waveforms_y_pistas_pcm(&clip, 48, &mut BackendFakePcm)?;
        assert_eq!(pistas_s, pistas_m);
        assert_eq!(waves_s, waves_m);
        Ok(())
    }

    #[test]
    fn objetivo_discord_menor_que_el_clip_devuelve_error_sin_truncar() -> Result<(), MambaError> {
        let clip = construir_fmp4_prueba(4)?;
        let limite = u64::try_from(clip.len()).unwrap_or(0).saturating_div(2);
        let mut out = Vec::new();
        let res = exportar_fmp4_frame_exact_y_remix_streaming(
            &mut Cursor::new(&clip),
            &mut out,
            Milliseconds(0),
            Milliseconds(4_000),
            &[],
            Some(limite),
        );
        assert!(matches!(
            res,
            Err(MambaError::Validacion { campo, .. }) if campo == "target_mb"
        ));
        assert!(!out.is_empty()); // Solo el segmento inicial; ningún fragmento truncado
        let mem = exportar_fmp4_frame_exact_y_remix(
            &clip,
            Milliseconds(0),
            Milliseconds(4_000),
            &[],
            Some(usize::try_from(limite).unwrap_or(1)),
        );
        assert!(mem.is_err());
        Ok(())
    }

    #[test]
    fn remix_rechaza_ganancia_real_y_no_muta_payload_de_pista_muteada() -> Result<(), MambaError> {
        let clip = construir_fmp4_prueba(4)?;
        let rechazo = exportar_fmp4_frame_exact_y_remix(
            &clip,
            Milliseconds(0),
            Milliseconds(2_000),
            &[TrackRemixGain {
                track_index: 2,
                gain_db: Decibels(-6.0),
                muted: false,
            }],
            None,
        );
        assert!(matches!(
            rechazo,
            Err(MambaError::Validacion { campo, .. }) if campo == "track_gains"
        ));

        let mut out = Vec::new();
        let res = exportar_fmp4_frame_exact_y_remix_streaming(
            &mut Cursor::new(&clip),
            &mut out,
            Milliseconds(0),
            Milliseconds(2_000),
            &[TrackRemixGain {
                track_index: 3,
                gain_db: Decibels(-96.0),
                muted: true,
            }],
            None,
        )?;
        assert!(res.audio_remixed);
        let insp = inspeccionar_fmp4(&out)?;
        let t3 = insp.tracks.iter().find(|t| t.track_id == 4);
        assert_eq!(t3.map(|t| t.enabled), Some(false));
        // El payload comprimido de las pistas no se toca: nunca queda relleno de ceros ni bytes mutados.
        let mut lector_in = LectorFmp4Streaming::nuevo(Cursor::new(&clip))?;
        let mut lector_out = LectorFmp4Streaming::nuevo(Cursor::new(&out))?;
        let mut originales: Vec<Vec<u8>> = Vec::new();
        if let Some(frag) = lector_in.siguiente_fragmento()?
            && let Some(t) = frag.trafs.iter().find(|t| t.track_id == 4)
        {
            originales = t.samples.iter().map(|s| s.payload.clone()).collect();
        }
        let mut salida: Vec<Vec<u8>> = Vec::new();
        while let Some(frag) = lector_out.siguiente_fragmento()? {
            if let Some(t) = frag.trafs.iter().find(|t| t.track_id == 4) {
                salida.extend(t.samples.iter().map(|s| s.payload.clone()));
            }
        }
        assert!(!salida.is_empty());
        assert_eq!(
            &salida[..originales.len().min(salida.len())],
            &originales[..originales.len().min(salida.len())]
        );
        Ok(())
    }

    #[test]
    fn frame_exact_conserva_gop_completo_desde_idr_sin_forzar_keyframes() -> Result<(), MambaError>
    {
        let clip = construir_fmp4_prueba(4)?;
        let res = exportar_fmp4_frame_exact_y_remix(
            &clip,
            Milliseconds(500),
            Milliseconds(3_500),
            &[],
            None,
        )?;
        let insp = inspeccionar_fmp4(&res.bytes)?;
        assert!(insp.timestamps_monotonicos());
        let total_video: u32 = insp.complete_fragments.iter().map(|f| f.sample_count).sum();
        // 30 fps: GOP 0..2s = 60 frames + 2.0..3.5s = 45 frames -> 105 frames, todos los de referencia.
        assert_eq!(total_video, 105);
        assert!(res.duration_ms.raw() >= 3_450);
        let mut lector = LectorFmp4Streaming::nuevo(Cursor::new(&res.bytes))?;
        let primero = lector
            .siguiente_fragmento()?
            .ok_or_else(|| MambaError::Muxer {
                detalle: "export sin fragmentos".to_owned(),
            })?;
        let video = primero.video_traf().ok_or_else(|| MambaError::Muxer {
            detalle: "export sin video".to_owned(),
        })?;
        assert_eq!(video.samples.len(), 60);
        assert!(video.samples[0].is_keyframe);
        assert!(video.samples[1..].iter().all(|s| !s.is_keyframe));
        Ok(())
    }

    #[test]
    fn stitch_rechaza_clip_sin_fragmentos_y_clip_vacio() -> Result<(), MambaError> {
        let clip = construir_fmp4_prueba(2)?;
        let pos_moof = clip
            .windows(4)
            .position(|w| w == b"moof")
            .unwrap_or(clip.len());
        // Recortar justo tras el init (ftyp+moov) deja un clip sin muestras.
        let solo_init = &clip[..pos_moof.saturating_sub(4)];
        let vacio: &[u8] = &[];
        let mut readers: Vec<Box<dyn ReadSeek + '_>> = vec![
            Box::new(Cursor::new(&clip)),
            Box::new(Cursor::new(solo_init)),
        ];
        let mut out = Vec::new();
        let res = unir_clips_fmp4_streaming(&mut readers, &mut out);
        assert!(res.is_err());
        assert!(out.is_empty());

        let mut readers2: Vec<Box<dyn ReadSeek + '_>> =
            vec![Box::new(Cursor::new(&clip)), Box::new(Cursor::new(vacio))];
        assert!(unir_clips_fmp4_streaming(&mut readers2, &mut Vec::new()).is_err());
        Ok(())
    }

    #[test]
    fn stitch_streaming_rechaza_clips_incompatibles_antes_de_escribir() -> Result<(), MambaError> {
        let clip_a = construir_fmp4_prueba(3)?;
        let clip_distinto = construir_fmp4_prueba_con_config(2, 1280, 720, 30)?;
        let mut readers: Vec<Box<dyn ReadSeek + '_>> = vec![
            Box::new(Cursor::new(&clip_a)),
            Box::new(Cursor::new(&clip_distinto)),
        ];
        let mut out = Vec::new();
        let res = unir_clips_fmp4_streaming(&mut readers, &mut out);
        assert!(matches!(
            res,
            Err(MambaError::Validacion { campo, .. }) if campo == "clip_ids"
        ));
        assert!(out.is_empty());
        Ok(())
    }

    #[test]
    fn remix_pcm_real_mezcla_stems_con_ganancia_y_mute_conserva_duracion() -> Result<(), MambaError>
    {
        // Track 1 original (será reemplazado), Track 2 con amplitud 6000 y Track 3 con 4000.
        let clip = construir_fmp4_pcm_falso(4, &[5_000, 6_000, 4_000])?;
        let base = exportar_fmp4_frame_exact_y_remix(
            &clip,
            Milliseconds(0),
            Milliseconds(4_000),
            &[],
            None,
        )?;
        let duracion_audio_entrada = duracion_ticks_de_pista(&clip, VIDEO_TRACK_ID + 1)?;

        // T2 a 0 dB (factor 1.0) y T3 a -12 dB (factor ≈ 0.251188): mezcla = 6000 + 4000*0.2512.
        let gains_mezcla = [
            TrackRemixGain {
                track_index: 2,
                gain_db: Decibels(0.0),
                muted: false,
            },
            TrackRemixGain {
                track_index: 3,
                gain_db: Decibels(-12.0),
                muted: false,
            },
        ];
        let remix = exportar_fmp4_frame_exact_y_remix_pcm(
            &clip,
            Milliseconds(0),
            Milliseconds(4_000),
            &gains_mezcla,
            None,
            &mut BackendFakePcm,
        )?;
        assert!(remix.audio_remixed);
        assert_eq!(
            remix.duration_ms, base.duration_ms,
            "el remix PCM no debe alterar la duración temporal del video exportado"
        );
        let insp = inspeccionar_fmp4(&remix.bytes)?;
        assert!(insp.has_ftyp && insp.has_moov);
        assert!(insp.timestamps_monotonicos());
        let t2 = insp.tracks.iter().find(|t| t.track_id == 3);
        let t3 = insp.tracks.iter().find(|t| t.track_id == 4);
        assert_eq!(t2.map(|t| t.enabled), Some(true));
        assert_eq!(t3.map(|t| t.enabled), Some(true));

        let pcm_maestro = pcm_de_pista(&remix.bytes, VIDEO_TRACK_ID + 1)?;
        assert!(!pcm_maestro.is_empty());
        let factor_t3 = Decibels(-12.0).to_linear();
        let esperado = (6_000.0 + 4_000.0 * factor_t3).round();
        let primero = f32::from(*pcm_maestro.first().unwrap_or(&0)).abs();
        assert!(
            (primero - esperado).abs() <= 2.0,
            "primer sample del Master re-codificado {primero} != esperado {esperado}"
        );
        // Duración del Track 1 regenerado ≈ duración del audio original (±1 frame AAC = 1024 ticks).
        let duracion_maestro = duracion_ticks_de_pista(&remix.bytes, VIDEO_TRACK_ID + 1)?;
        assert!(
            duracion_maestro.abs_diff(duracion_audio_entrada) <= 1_024,
            "duración del Master {duracion_maestro} ticks difiere del audio original {duracion_audio_entrada} ticks"
        );

        // Muteo real de T3: el Master queda solo con T2 y T3 se deshabilita en tkhd sin tocar su payload.
        let gains_mute = [
            TrackRemixGain {
                track_index: 2,
                gain_db: Decibels(0.0),
                muted: false,
            },
            TrackRemixGain {
                track_index: 3,
                gain_db: Decibels(-96.0),
                muted: true,
            },
        ];
        let remix_mute = exportar_fmp4_frame_exact_y_remix_pcm(
            &clip,
            Milliseconds(0),
            Milliseconds(4_000),
            &gains_mute,
            None,
            &mut BackendFakePcm,
        )?;
        let insp_mute = inspeccionar_fmp4(&remix_mute.bytes)?;
        assert!(insp_mute.timestamps_monotonicos());
        let t3_mute = insp_mute.tracks.iter().find(|t| t.track_id == 4);
        assert_eq!(t3_mute.map(|t| t.enabled), Some(false));
        let pcm_mute = pcm_de_pista(&remix_mute.bytes, VIDEO_TRACK_ID + 1)?;
        let primero_mute = f32::from(*pcm_mute.first().unwrap_or(&0)).abs();
        assert!(
            (primero_mute - 6_000.0).abs() <= 2.0,
            "con T3 muteado el Master debe quedar en 6000, obtenido {primero_mute}"
        );
        // El payload comprimido original de T3 permanece idéntico byte a byte.
        let mut lector_in = LectorFmp4Streaming::nuevo(Cursor::new(&clip))?;
        let mut lector_out = LectorFmp4Streaming::nuevo(Cursor::new(&remix_mute.bytes))?;
        let mut originales_t3: Vec<Vec<u8>> = Vec::new();
        if let Some(frag) = lector_in.siguiente_fragmento()?
            && let Some(traf) = frag.trafs.iter().find(|t| t.track_id == 4)
        {
            originales_t3 = traf.samples.iter().map(|s| s.payload.clone()).collect();
        }
        let mut salida_t3: Vec<Vec<u8>> = Vec::new();
        while let Some(frag) = lector_out.siguiente_fragmento()? {
            if let Some(traf) = frag.trafs.iter().find(|t| t.track_id == 4) {
                salida_t3.extend(traf.samples.iter().map(|s| s.payload.clone()));
            }
        }
        assert!(!originales_t3.is_empty());
        assert_eq!(
            &salida_t3[..originales_t3.len().min(salida_t3.len())],
            &originales_t3[..originales_t3.len().min(salida_t3.len())]
        );
        Ok(())
    }

    #[test]
    fn remix_pcm_sin_stems_aplica_ganancia_sobre_track_1_master() -> Result<(), MambaError> {
        let clip = construir_fmp4_pcm_falso(2, &[8_000])?;
        let remix = exportar_fmp4_frame_exact_y_remix_pcm(
            &clip,
            Milliseconds(0),
            Milliseconds(2_000),
            &[TrackRemixGain {
                track_index: 1,
                gain_db: Decibels(-6.0),
                muted: false,
            }],
            None,
            &mut BackendFakePcm,
        )?;
        assert!(remix.audio_remixed);
        let insp = inspeccionar_fmp4(&remix.bytes)?;
        assert!(insp.timestamps_monotonicos());
        let pcm = pcm_de_pista(&remix.bytes, VIDEO_TRACK_ID + 1)?;
        let esperado = (8_000.0 * Decibels(-6.0).to_linear()).round();
        let primero = f32::from(*pcm.first().unwrap_or(&0)).abs();
        assert!(
            (primero - esperado).abs() <= 2.0,
            "Track 1 solo con -6 dB debe dar {esperado}, obtenido {primero}"
        );
        Ok(())
    }

    #[test]
    fn remix_pcm_con_ganancias_vacias_es_stream_copy_identico() -> Result<(), MambaError> {
        let clip = construir_fmp4_pcm_falso(2, &[5_000, 6_000])?;
        let con_backend = exportar_fmp4_frame_exact_y_remix_pcm(
            &clip,
            Milliseconds(0),
            Milliseconds(2_000),
            &[],
            None,
            &mut BackendFakePcm,
        )?;
        let sin_backend = exportar_fmp4_frame_exact_y_remix(
            &clip,
            Milliseconds(0),
            Milliseconds(2_000),
            &[],
            None,
        )?;
        assert_eq!(con_backend.bytes, sin_backend.bytes);
        assert!(!con_backend.audio_remixed);
        Ok(())
    }

    #[test]
    fn remix_pcm_rechaza_pista_inexistente_sin_escribir_salida() -> Result<(), MambaError> {
        let clip = construir_fmp4_pcm_falso(2, &[5_000, 6_000])?;
        let mut out = Vec::new();
        let res = exportar_fmp4_frame_exact_y_remix_pcm_streaming(
            &mut Cursor::new(&clip),
            &mut out,
            Milliseconds(0),
            Milliseconds(2_000),
            &[TrackRemixGain {
                track_index: 5,
                gain_db: Decibels(0.0),
                muted: false,
            }],
            None,
            &mut BackendFakePcm,
        );
        assert!(matches!(
            res,
            Err(MambaError::Validacion { campo, .. }) if campo == "track_gains"
        ));
        assert!(out.is_empty(), "no debe escribir ni el segmento inicial");
        Ok(())
    }

    #[test]
    fn waveforms_reales_salen_del_pcm_decodificado_por_pista() -> Result<(), MambaError> {
        let clip = construir_fmp4_pcm_falso(2, &[5_000, 12_000, 3_000])?;
        let (pistas, waves) = extraer_waveforms_y_pistas_pcm(&clip, 48, &mut BackendFakePcm)?;
        assert_eq!(pistas.len(), 3);
        assert_eq!(waves.len(), 3);
        assert_eq!(waves[0].peaks.len(), 48);
        let esperado = |amplitud: i16| f32::from(amplitud) / 32_768.0;
        let pico = |indice: usize| -> f32 {
            waves
                .get(indice)
                .and_then(|w| {
                    w.peaks.iter().copied().fold(None, |acc: Option<f32>, v| {
                        Some(acc.map_or(v, |a| a.max(v)))
                    })
                })
                .unwrap_or(0.0)
        };
        let p1 = pico(0);
        let p2 = pico(1);
        let p3 = pico(2);
        assert!((p1 - esperado(5_000)).abs() < 0.005, "pico T1 {p1}");
        assert!((p2 - esperado(12_000)).abs() < 0.005, "pico T2 {p2}");
        assert!((p3 - esperado(3_000)).abs() < 0.005, "pico T3 {p3}");
        assert!(p2 > p1 && p1 > p3);
        // Todos los bins deben reflejar señal real (ningún pico sintético ni relleno en cero).
        for wave in &waves {
            assert!(
                wave.peaks.iter().all(|v| *v > 0.0 && *v <= 1.0),
                "la pista T{} contiene bins en cero: {:?}",
                wave.track_index,
                wave.peaks
            );
        }
        Ok(())
    }

    #[test]
    fn waveforms_sin_backend_pcm_devuelven_error_explicito() -> Result<(), MambaError> {
        let clip = construir_fmp4_pcm_falso(2, &[5_000, 6_000])?;
        let memoria = extraer_waveforms_y_pistas(&clip, 48);
        assert!(matches!(
            memoria,
            Err(MambaError::Validacion { campo, .. }) if campo == "decoder_pcm"
        ));
        let streaming = extraer_waveforms_y_pistas_streaming(&mut Cursor::new(&clip), 48);
        assert!(matches!(
            streaming,
            Err(MambaError::Validacion { campo, .. }) if campo == "decoder_pcm"
        ));
        Ok(())
    }
}
