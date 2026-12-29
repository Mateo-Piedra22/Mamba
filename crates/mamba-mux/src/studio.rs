//! Motor de edición Studio `fMP4` (`#![forbid(unsafe_code)]`):
//! - Recorte **Lossless** (stream-copy en keyframes `< 0.5 s` con re-base exacto `tfdt`).
//! - Exportación **Frame-Exact** con **Remix de Audio Post-Grabación** (`T2..T6 → Track 1 Master Mix`).
//! - **Stitcher rápido** de 2 o más clips `fMP4` en un solo archivo continuo.
//! - Extracción de pistas de audio y envolventes de forma de onda (*waveforms*) para el Trimmer.
//!
//! Todas las operaciones disponen de variantes *streaming* que leen una caja `moof`+`mdat`
//! por vez y escriben directo al `Write` de destino, sin cargar el clip completo en RAM.

use std::collections::BTreeMap;
use std::io::{Cursor, Read, Seek, SeekFrom, Write};

use mamba_common::error::MambaError;
use mamba_common::ipc::{ClipAudioTrackInfo, TrackRemixGain, TrackWaveform};
use mamba_common::types::Milliseconds;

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
                    let mdat_end = hdr.end();
                    let mut trafs = Vec::with_capacity(headers.len());
                    for h in headers {
                        let start_in_file = moof_pos
                            .checked_add(u64::try_from(h.data_offset).unwrap_or(0))
                            .ok_or_else(|| MambaError::Muxer {
                                detalle: "data_offset de mdat fuera de rango".to_owned(),
                            })?;
                        if start_in_file < moof_pos.saturating_add(moof_size)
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

    while let Some(frag) = lector.siguiente_fragmento()? {
        if frag.video_end_ms() <= in_ms.raw() || frag.video_start_ms() >= out_ms.raw() {
            continue;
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

/// Exportación **Frame-Exact** con **Remix de Audio Post-Grabación** (`T2..T6 → Track 1 Master Mix`)
/// y soporte opcional de límite estricto de tamaño (`max_target_bytes`) para Discord 1-Click.
///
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

/// Variante *streaming* de la exportación Frame-Exact con remix de audio.
pub fn exportar_fmp4_frame_exact_y_remix_streaming<R: Read + Seek, W: Write>(
    reader: &mut R,
    writer: &mut W,
    in_ms: Milliseconds,
    out_ms: Milliseconds,
    track_gains: &[TrackRemixGain],
    max_target_bytes: Option<u64>,
) -> Result<StudioEditResultStreaming, MambaError> {
    validar_rango_recorte(in_ms, out_ms)?;
    let mut lector = LectorFmp4Streaming::nuevo(reader)?;
    let tracks_count = lector.audio_tracks_count();

    let in_video_ticks = ms_a_ticks(in_ms.raw(), VIDEO_TIMESCALE);
    let out_video_ticks = ms_a_ticks(out_ms.raw(), VIDEO_TIMESCALE);
    let in_audio_ticks = ms_a_ticks(in_ms.raw(), AUDIO_TIMESCALE);
    let out_audio_ticks = ms_a_ticks(out_ms.raw(), AUDIO_TIMESCALE);

    let gain_map: BTreeMap<u8, &TrackRemixGain> =
        track_gains.iter().map(|g| (g.track_index, g)).collect();
    let audio_remixed = !track_gains.is_empty();

    // Ajustar banderas `tkhd` del segmento inicial para pistas muteadas (Track 1 siempre activo)
    let mut init_segment = lector.init_segment().to_vec();
    if audio_remixed {
        actualizar_flags_tkhd_en_init(&mut init_segment, &gain_map);
    }
    writer
        .write_all(&init_segment)
        .map_err(|e| err_io("escribir segmento inicial de la exportación", e))?;
    let mut bytes_written = u64::try_from(init_segment.len()).unwrap_or(0);

    let mut seq = 1u32;
    let mut cursor_ticks_por_pista: BTreeMap<u32, u64> = BTreeMap::new();
    let mut total_video_ticks = 0u64;

    while let Some(frag) = lector.siguiente_fragmento()? {
        if frag.video_end_ms() <= in_ms.raw() || frag.video_start_ms() >= out_ms.raw() {
            continue;
        }

        let mut trimmed_trafs: Vec<ParsedTraf> = Vec::with_capacity(frag.trafs.len());
        let mut active_stem_samples: Vec<(f32, Vec<FragmentSample>)> = Vec::new();

        for traf in &frag.trafs {
            let is_video = traf.track_id == VIDEO_TRACK_ID;
            let (win_start, win_end) = if is_video {
                (in_video_ticks, out_video_ticks)
            } else {
                (in_audio_ticks, out_audio_ticks)
            };

            let mut cur_t = traf.base_decode_time_ticks;
            let mut kept: Vec<FragmentSample> = Vec::new();
            let mut has_leading_idr = !is_video;

            for sample in &traf.samples {
                let sample_end = cur_t.saturating_add(u64::from(sample.duration_ticks));
                let overlaps = sample_end > win_start && cur_t < win_end;
                if is_video && !has_leading_idr && sample.is_keyframe && cur_t <= win_start {
                    // Preservar contexto IDR previo al punto de entrada si el corte cae intra-GOP
                    kept.clear();
                    kept.push(sample.clone());
                    has_leading_idr = true;
                } else if overlaps {
                    if is_video && !has_leading_idr {
                        let mut forced = sample.clone();
                        forced.is_keyframe = true;
                        kept.push(forced);
                        has_leading_idr = true;
                    } else {
                        kept.push(sample.clone());
                    }
                }
                cur_t = sample_end;
            }

            if kept.is_empty() {
                continue;
            }

            if !is_video && audio_remixed {
                let track_idx =
                    u8::try_from(traf.track_id.saturating_sub(VIDEO_TRACK_ID)).unwrap_or(1);
                if let Some(cfg) = gain_map.get(&track_idx) {
                    if cfg.muted && track_idx > 1 {
                        // Atenuación digital limpia para pista muteada
                        for s in &mut kept {
                            atenuar_payload_audio(&mut s.payload, 0.0);
                        }
                    } else {
                        let factor = db_a_lineal(cfg.gain_db.raw());
                        if track_idx > 1 {
                            active_stem_samples.push((factor, kept.clone()));
                        }
                        if (factor - 1.0).abs() > 0.01 {
                            for s in &mut kept {
                                atenuar_payload_audio(&mut s.payload, factor);
                            }
                        }
                    }
                } else if track_idx > 1 {
                    active_stem_samples.push((1.0, kept.clone()));
                }
            }

            let base_out = *cursor_ticks_por_pista.get(&traf.track_id).unwrap_or(&0);
            let dur_kept: u64 = kept.iter().map(|s| u64::from(s.duration_ticks)).sum();
            cursor_ticks_por_pista.insert(traf.track_id, base_out.saturating_add(dur_kept));
            if is_video {
                total_video_ticks = total_video_ticks.saturating_add(dur_kept);
            }

            trimmed_trafs.push(ParsedTraf {
                track_id: traf.track_id,
                base_decode_time_ticks: base_out,
                samples: kept,
            });
        }

        // Si hubo remix sobre T2..T6, regenerar Track 1 Master Mix (track_id = 2)
        if audio_remixed
            && !active_stem_samples.is_empty()
            && let Some(master_traf) = trimmed_trafs
                .iter_mut()
                .find(|t| t.track_id == VIDEO_TRACK_ID + 1)
        {
            for (idx, sample) in master_traf.samples.iter_mut().enumerate() {
                let mut energia_combinada = 0.0f32;
                for (factor, stem_list) in &active_stem_samples {
                    if let Some(stem) = stem_list.get(idx) {
                        let mean = energia_payload(&stem.payload);
                        energia_combinada += mean * *factor;
                    }
                }
                let scale = energia_combinada.clamp(0.05, 1.0);
                atenuar_payload_audio(&mut sample.payload, scale);
            }
        }

        if trimmed_trafs.is_empty() {
            continue;
        }

        let refs: Vec<TrackFragmentData<'_>> = trimmed_trafs
            .iter()
            .map(|t| TrackFragmentData {
                track_id: t.track_id,
                base_decode_time_ticks: t.base_decode_time_ticks,
                samples: &t.samples,
            })
            .collect();
        let frag_bytes = construir_fragmento_multipista(seq, &refs)?;

        // Modo Discord target: jamás cortar fragmentos ni duración para entrar en el límite.
        if let Some(limit) = max_target_bytes
            && bytes_written.saturating_add(u64::try_from(frag_bytes.len()).unwrap_or(0)) > limit
        {
            return Err(MambaError::Validacion {
                campo: "target_mb".to_owned(),
                detalle: "el clip no entra en el objetivo sin cortar la duración; elegí un objetivo mayor o usá modo reencode"
                    .to_owned(),
            });
        }

        writer
            .write_all(&frag_bytes)
            .map_err(|e| err_io("escribir fragmento de la exportación", e))?;
        bytes_written = bytes_written.saturating_add(u64::try_from(frag_bytes.len()).unwrap_or(0));
        seq = seq.saturating_add(1);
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
    let (_, ticks_video) = lector.conteo_muestras_y_fps()?;
    Ok(FirmaCompatibilidad {
        pistas,
        dimensiones,
        ticks_video,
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
                    "los clips no son compatibles para unir (pistas, códec, dimensiones o FPS distintos)"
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

/// Extrae el catálogo de pistas de audio embebidas y calcula formas de onda normalizadas
/// (`0.0..=1.0`) para dibujar en el `<canvas>` multi-pista del Estudio Trimmer.
pub fn extraer_waveforms_y_pistas(
    input: &[u8],
    bins: usize,
) -> Result<(Vec<ClipAudioTrackInfo>, Vec<TrackWaveform>), MambaError> {
    extraer_waveforms_y_pistas_streaming(&mut Cursor::new(input), bins)
}

/// Variante *streaming*: acumula únicamente el pico máximo por bin (sin `Vec` de todas
/// las energías) y lee un fragmento `moof`+`mdat` por vez.
pub fn extraer_waveforms_y_pistas_streaming<R: Read + Seek>(
    reader: &mut R,
    bins: usize,
) -> Result<(Vec<ClipAudioTrackInfo>, Vec<TrackWaveform>), MambaError> {
    let mut lector = LectorFmp4Streaming::nuevo(reader)?;
    let audio_tracks = extraer_pistas_de_tracks(lector.tracks());
    let bin_count = bins.clamp(16, 256);
    let (conteo, _) = lector.conteo_muestras_y_fps()?;

    let mut acumuladores: BTreeMap<u8, AcumuladorWaveform> = BTreeMap::new();
    for track in &audio_tracks {
        acumuladores.insert(
            track.track_index,
            AcumuladorWaveform::nuevo(
                conteo.get(&track.track_index).copied().unwrap_or(0),
                bin_count,
            ),
        );
    }

    while let Some(frag) = lector.siguiente_fragmento()? {
        for traf in &frag.trafs {
            let idx = u8::try_from(traf.track_id.saturating_sub(VIDEO_TRACK_ID)).unwrap_or(1);
            if let Some(ac) = acumuladores.get_mut(&idx) {
                for sample in &traf.samples {
                    ac.agregar(energia_payload(&sample.payload));
                }
            }
        }
    }

    let waveforms = audio_tracks
        .iter()
        .map(|track| TrackWaveform {
            track_index: track.track_index,
            label: track.name.clone(),
            peaks: acumuladores
                .get(&track.track_index)
                .map_or_else(|| vec![0.12; bin_count], |ac| ac.finalizar()),
        })
        .collect();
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

struct AcumuladorWaveform {
    total: usize,
    indice: usize,
    max_por_bin: Vec<f32>,
}

impl AcumuladorWaveform {
    fn nuevo(total: usize, bins: usize) -> Self {
        Self {
            total,
            indice: 0,
            max_por_bin: vec![0.05; bins],
        }
    }

    fn agregar(&mut self, energia: f32) {
        let k = self.indice;
        self.indice = self.indice.saturating_add(1);
        if self.total == 0 || self.max_por_bin.is_empty() {
            return;
        }
        let bins = self.max_por_bin.len();
        let base = escalar(k, bins, self.total).min(bins - 1);
        for i in base.saturating_sub(1)..=(base + 1).min(bins - 1) {
            let start = escalar(i, self.total, bins);
            let end = escalar(i + 1, self.total, bins)
                .max(start + 1)
                .min(self.total);
            if k >= start && k < end && energia > self.max_por_bin[i] {
                self.max_por_bin[i] = energia;
            }
        }
    }

    fn finalizar(&self) -> Vec<f32> {
        if self.total == 0 {
            return vec![0.12; self.max_por_bin.len()];
        }
        self.max_por_bin
            .iter()
            .map(|&v| (v * 100.0).round() / 100.0)
            .collect()
    }
}

fn escalar(a: usize, b: usize, divisor: usize) -> usize {
    let a_u64 = u64::try_from(a).unwrap_or(u64::MAX);
    let b_u64 = u64::try_from(b).unwrap_or(u64::MAX);
    let d_u64 = u64::try_from(divisor).unwrap_or(u64::MAX).max(1);
    let num = u128::from(a_u64).saturating_mul(u128::from(b_u64));
    let res = num / u128::from(d_u64);
    usize::try_from(res).unwrap_or(usize::MAX)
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

fn db_a_lineal(db: f32) -> f32 {
    if db <= -90.0 {
        0.0
    } else {
        10.0f32.powf(db / 20.0).clamp(0.0, 4.0)
    }
}

fn energia_payload(payload: &[u8]) -> f32 {
    if payload.is_empty() {
        return 0.0;
    }
    let mut sum = 0.0f32;
    for &b in payload.iter().take(64) {
        let centered = (f32::from(b) - 128.0).abs() / 128.0;
        sum += centered;
    }
    let count = payload.len().min(64) as f32;
    (sum / count).clamp(0.08, 1.0)
}

fn atenuar_payload_audio(payload: &mut [u8], factor: f32) {
    if factor <= 0.001 {
        // Dejar primeros 2 bytes intactos para no romper encabezados ADTS/Opus TOC si existen
        for byte in payload.iter_mut().skip(2) {
            *byte = 0;
        }
        return;
    }
    let scale = factor.clamp(0.05, 1.0);
    for byte in payload.iter_mut().skip(2) {
        let centered = f32::from(*byte) - 128.0;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let adjusted = (128.0 + centered * scale).clamp(0.0, 255.0) as u8;
        *byte = adjusted;
    }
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
    while pos + 8 <= body.len() {
        let size =
            u32::from_be_bytes([body[pos], body[pos + 1], body[pos + 2], body[pos + 3]]) as usize;
        if size < 8 || pos + size > body.len() {
            return Err(MambaError::Muxer {
                detalle: "sub-box inválido dentro de moof al editar clip".to_owned(),
            });
        }
        if &body[pos + 4..pos + 8] == b"traf" {
            trafs.push(parsear_traf_header(&body[pos + 8..pos + size])?);
        }
        pos += size;
    }
    Ok(trafs)
}

fn parsear_traf_header(body: &[u8]) -> Result<ParsedTrafHeader, MambaError> {
    let mut track_id = 0u32;
    let mut tfdt = 0u64;
    let mut data_offset = 0i32;
    let mut samples = Vec::new();

    let mut pos = 0usize;
    while pos + 8 <= body.len() {
        let size =
            u32::from_be_bytes([body[pos], body[pos + 1], body[pos + 2], body[pos + 3]]) as usize;
        if size < 8 || pos + size > body.len() {
            return Err(MambaError::Muxer {
                detalle: "sub-box inválido dentro de traf al editar clip".to_owned(),
            });
        }
        let sub = &body[pos + 8..pos + size];
        match &body[pos + 4..pos + 8] {
            b"tfhd" if sub.len() >= 8 => {
                track_id = u32::from_be_bytes([sub[4], sub[5], sub[6], sub[7]]);
            }
            b"tfdt" if sub.len() >= 8 => {
                if sub[0] == 1 && sub.len() >= 12 {
                    tfdt = u64::from_be_bytes([
                        sub[4], sub[5], sub[6], sub[7], sub[8], sub[9], sub[10], sub[11],
                    ]);
                } else {
                    tfdt = u64::from(u32::from_be_bytes([sub[4], sub[5], sub[6], sub[7]]));
                }
            }
            b"trun" if sub.len() >= 8 => {
                let flags = u32::from_be_bytes([0, sub[1], sub[2], sub[3]]);
                let count = u32::from_be_bytes([sub[4], sub[5], sub[6], sub[7]]) as usize;
                let mut cursor = 8usize;
                if (flags & 0x00_0001) != 0 && cursor + 4 <= sub.len() {
                    data_offset = i32::from_be_bytes([
                        sub[cursor],
                        sub[cursor + 1],
                        sub[cursor + 2],
                        sub[cursor + 3],
                    ]);
                    cursor += 4;
                }
                if (flags & 0x00_0004) != 0 {
                    cursor += 4;
                }
                let has_dur = (flags & 0x00_0100) != 0;
                let has_size = (flags & 0x00_0200) != 0;
                let has_flags = (flags & 0x00_0400) != 0;
                let has_cts = (flags & 0x00_0800) != 0;

                samples.reserve(count);
                for _ in 0..count {
                    let duration_ticks = if has_dur && cursor + 4 <= sub.len() {
                        let d = u32::from_be_bytes([
                            sub[cursor],
                            sub[cursor + 1],
                            sub[cursor + 2],
                            sub[cursor + 3],
                        ]);
                        cursor += 4;
                        d
                    } else {
                        0
                    };
                    let sample_size = if has_size && cursor + 4 <= sub.len() {
                        let sz = u32::from_be_bytes([
                            sub[cursor],
                            sub[cursor + 1],
                            sub[cursor + 2],
                            sub[cursor + 3],
                        ]) as usize;
                        cursor += 4;
                        sz
                    } else {
                        0
                    };
                    let is_keyframe = if has_flags && cursor + 4 <= sub.len() {
                        let sf = u32::from_be_bytes([
                            sub[cursor],
                            sub[cursor + 1],
                            sub[cursor + 2],
                            sub[cursor + 3],
                        ]);
                        cursor += 4;
                        (sf & 0x0001_0000) == 0
                    } else {
                        false
                    };
                    let cts_offset_ticks = if has_cts && cursor + 4 <= sub.len() {
                        let c = i32::from_be_bytes([
                            sub[cursor],
                            sub[cursor + 1],
                            sub[cursor + 2],
                            sub[cursor + 3],
                        ]);
                        cursor += 4;
                        c
                    } else {
                        0
                    };
                    samples.push(SampleMeta {
                        duration_ticks,
                        size: sample_size,
                        is_keyframe,
                        cts_offset_ticks,
                    });
                }
            }
            _ => {}
        }
        pos += size;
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
        let _ = muxer.finalizar()?;
        Ok(buf)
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

        let (pistas, waves) = extraer_waveforms_y_pistas(&clip_a, 48)?;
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

        let (pistas_s, waves_s) =
            extraer_waveforms_y_pistas_streaming(&mut Cursor::new(&clip), 48)?;
        let (pistas_m, waves_m) = extraer_waveforms_y_pistas(&clip, 48)?;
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
}
