//! Inspector y validador estructural ISO-BMFF para archivos `fMP4` crash-safe (video + 0..=6 pistas de audio).
//!
//! Permite verificar que un archivo `.mp4` (incluso cortado abruptamente tras un crash
//! o `taskkill /F`) conserva `ftyp`, `moov` (con todas sus pistas declaradas `vide`/`soun`)
//! y todos los fragmentos `moof`+`mdat` completos previos con marcas temporales monotónicas
//! y `data_offset` íntegros para cada `traf`.

use mamba_common::error::MambaError;

use crate::boxes::VIDEO_TIMESCALE;

/// Metadatos de una pista declarada en `moov` (`trak`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackSummary {
    /// Identificador MP4 de la pista (`1` = video, `2..=7` = audio Track 1..6).
    pub track_id: u32,
    /// Tipo de handler (`b"vide"` o `b"soun"`).
    pub handler_type: [u8; 4],
    /// Nombre descriptivo leído del box `hdlr`.
    pub name: String,
    /// FourCC del sample entry en `stsd` (ej. `b"avc1"`, `b"mp4a"`, `b"Opus"`).
    pub codec_fourcc: [u8; 4],
    /// Escala de tiempo leída de `mdhd` (`90_000` para video, `48_000` para audio).
    pub timescale: u32,
    /// Marca si `tkhd` tiene el bit `track_enabled` (`0x0000_0001`).
    pub enabled: bool,
}

/// Resumen de un `traf` individual dentro de un fragmento `moof`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrafSummary {
    /// `track_ID` MP4 leído de `tfhd`.
    pub track_id: u32,
    /// Tiempo base de decodificación (`tfdt`) en ticks de la pista.
    pub base_decode_time_ticks: u64,
    /// Cantidad de muestras declaradas en `trun`.
    pub sample_count: u32,
    /// Duración total sumada de las muestras de este `traf` en ticks.
    pub total_duration_ticks: u64,
    /// Desplazamiento `data_offset` declarado en `trun`.
    pub data_offset: i32,
    /// Suma de tamaños de muestras declarados en `trun`.
    pub payload_bytes: usize,
    /// Indica si la primera muestra está marcada como sync/keyframe.
    pub starts_with_keyframe: bool,
}

/// Resumen de un fragmento `moof` + `mdat` completo dentro de un `fMP4`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FragmentSummary {
    /// Número de secuencia leído de `mfhd`.
    pub sequence_number: u32,
    /// Tiempo base de decodificación (`tfdt`) del primer `traf` (video) en ticks.
    pub base_decode_time_ticks: u64,
    /// Cantidad de muestras del primer `traf`.
    pub sample_count: u32,
    /// Duración total sumada del primer `traf` en ticks.
    pub total_duration_ticks: u64,
    /// Desplazamiento `data_offset` del primer `traf`.
    pub data_offset: i32,
    /// Tamaño total en bytes del payload dentro de `mdat`.
    pub mdat_payload_bytes: usize,
    /// Indica si la primera muestra del primer `traf` es Keyframe IDR.
    pub starts_with_keyframe: bool,
    /// Detalle de todos los `traf` (video + pistas de audio) incluidos en este fragmento.
    pub trafs: Vec<TrafSummary>,
}

/// Resultado de inspeccionar un archivo o buffer `fMP4`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fmp4Inspection {
    /// Presencia de box `ftyp` válido al inicio.
    pub has_ftyp: bool,
    /// Presencia de box `moov` válido con `mvex`.
    pub has_moov: bool,
    /// Pistas declaradas en `moov` (video y pistas de audio).
    pub tracks: Vec<TrackSummary>,
    /// Fragmentos `moof` + `mdat` completamente íntegros y reproducibles.
    pub complete_fragments: Vec<FragmentSummary>,
    /// Bytes sobrantes al final por un corte abrupto (simulación de crash / apagón).
    pub trailing_truncated_bytes: usize,
    /// Cantidad total de bytes que conforman el prefijo 100 % reproducible.
    pub playable_prefix_bytes: usize,
}

impl Fmp4Inspection {
    /// Duración reproducible acumulada en milisegundos (basada en el track de video).
    #[must_use]
    pub fn playable_duration_ms(&self) -> u64 {
        let total_ticks: u64 = self
            .complete_fragments
            .iter()
            .map(|f| f.total_duration_ticks)
            .sum();
        total_ticks.saturating_mul(1_000) / u64::from(VIDEO_TIMESCALE)
    }

    /// Devuelve todas las pistas de audio (`soun`) declaradas en `moov`.
    #[must_use]
    pub fn audio_tracks(&self) -> Vec<&TrackSummary> {
        self.tracks
            .iter()
            .filter(|t| &t.handler_type == b"soun")
            .collect()
    }

    /// Verifica que todos los fragmentos completos tengan `base_decode_time_ticks` monotónicos
    /// por cada pista (`track_id`).
    #[must_use]
    pub fn timestamps_monotonicos(&self) -> bool {
        let mut ultimos: Vec<(u32, u64)> = Vec::new();
        for frag in &self.complete_fragments {
            for traf in &frag.trafs {
                if let Some((_, prev)) = ultimos.iter_mut().find(|(id, _)| *id == traf.track_id) {
                    if traf.base_decode_time_ticks < *prev {
                        return false;
                    }
                    *prev = traf.base_decode_time_ticks;
                } else {
                    ultimos.push((traf.track_id, traf.base_decode_time_ticks));
                }
            }
        }
        true
    }
}

/// Parsea y valida todos los boxes de nivel superior de un buffer `fMP4`.
pub fn inspeccionar_fmp4(data: &[u8]) -> Result<Fmp4Inspection, MambaError> {
    let mut pos = 0usize;
    let mut has_ftyp = false;
    let mut has_moov = false;
    let mut tracks = Vec::new();
    let mut complete_fragments = Vec::new();
    let mut pending_moof: Option<(usize, usize, FragmentSummary)> = None;
    let mut playable_prefix_bytes = 0usize;

    while pos + 8 <= data.len() {
        let size =
            u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        let fourcc = &data[pos + 4..pos + 8];
        if size < 8 {
            return Err(MambaError::Muxer {
                detalle: format!("box ISO-BMFF con tamaño inválido ({size}) en offset {pos}"),
            });
        }
        let end = match pos.checked_add(size) {
            Some(e) if e <= data.len() => e,
            _ => break,
        };

        let body = &data[pos + 8..end];
        match fourcc {
            b"ftyp" => {
                has_ftyp = true;
                playable_prefix_bytes = end;
            }
            b"moov" => {
                has_moov = true;
                tracks = parsear_moov_tracks(body)?;
                playable_prefix_bytes = end;
            }
            b"moof" => {
                let summary = parsear_moof(body)?;
                pending_moof = Some((pos, size, summary));
            }
            b"mdat" => {
                if let Some((_moof_pos, moof_size, mut summary)) = pending_moof.take() {
                    let mut expected_cursor = moof_size + 8;
                    for traf in &summary.trafs {
                        let expected_offset =
                            i32::try_from(expected_cursor).map_err(|_| MambaError::Muxer {
                                detalle: "offset de mdat fuera de rango i32".to_owned(),
                            })?;
                        if traf.data_offset != expected_offset {
                            return Err(MambaError::Muxer {
                                detalle: format!(
                                    "data_offset inconsistente en fragmento {} pista {}: esperado {}, encontrado {}",
                                    summary.sequence_number,
                                    traf.track_id,
                                    expected_offset,
                                    traf.data_offset
                                ),
                            });
                        }
                        expected_cursor = expected_cursor.saturating_add(traf.payload_bytes);
                    }
                    let expected_mdat_bytes = expected_cursor.saturating_sub(moof_size + 8);
                    if expected_mdat_bytes != body.len() {
                        return Err(MambaError::Muxer {
                            detalle: format!(
                                "tamaño de mdat inconsistente en fragmento {}: trun suma {} bytes, mdat tiene {} bytes",
                                summary.sequence_number,
                                expected_mdat_bytes,
                                body.len()
                            ),
                        });
                    }
                    summary.mdat_payload_bytes = body.len();
                    complete_fragments.push(summary);
                    playable_prefix_bytes = end;
                }
            }
            _ => {
                playable_prefix_bytes = end;
            }
        }
        pos = end;
    }

    let trailing_truncated_bytes = data.len().saturating_sub(playable_prefix_bytes);

    Ok(Fmp4Inspection {
        has_ftyp,
        has_moov,
        tracks,
        complete_fragments,
        trailing_truncated_bytes,
        playable_prefix_bytes,
    })
}

/// Simula un cierre abrupto truncando el archivo en `cut_at_bytes` y valida que el prefijo
/// siga siendo un `fMP4` 100 % válido y reproducible.
pub fn truncar_y_validar_fmp4(
    data: &[u8],
    cut_at_bytes: usize,
) -> Result<Fmp4Inspection, MambaError> {
    let corte = cut_at_bytes.min(data.len());
    inspeccionar_fmp4(&data[..corte])
}

fn parsear_moov_tracks(body: &[u8]) -> Result<Vec<TrackSummary>, MambaError> {
    let mut tracks = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= body.len() {
        let size =
            u32::from_be_bytes([body[pos], body[pos + 1], body[pos + 2], body[pos + 3]]) as usize;
        let fourcc = &body[pos + 4..pos + 8];
        if size < 8 || pos + size > body.len() {
            return Err(MambaError::Muxer {
                detalle: "sub-box inválido dentro de moov".to_owned(),
            });
        }
        if fourcc == b"trak" {
            tracks.push(parsear_trak(&body[pos + 8..pos + size])?);
        }
        pos += size;
    }
    Ok(tracks)
}

fn parsear_trak(body: &[u8]) -> Result<TrackSummary, MambaError> {
    let mut track_id = 0u32;
    let mut enabled = false;
    let mut handler_type = [0u8; 4];
    let mut name = String::new();
    let mut codec_fourcc = [0u8; 4];
    let mut timescale = 0u32;

    let mut pos = 0usize;
    while pos + 8 <= body.len() {
        let size =
            u32::from_be_bytes([body[pos], body[pos + 1], body[pos + 2], body[pos + 3]]) as usize;
        let fourcc = &body[pos + 4..pos + 8];
        if size < 8 || pos + size > body.len() {
            return Err(MambaError::Muxer {
                detalle: "sub-box inválido dentro de trak".to_owned(),
            });
        }
        let sub = &body[pos + 8..pos + size];
        match fourcc {
            b"tkhd" if sub.len() >= 24 => {
                let version = sub[0];
                let flags = u32::from_be_bytes([0, sub[1], sub[2], sub[3]]);
                enabled = (flags & 0x0000_0001) != 0;
                let id_off = if version == 1 { 20 } else { 12 };
                if id_off + 4 <= sub.len() {
                    track_id = u32::from_be_bytes([
                        sub[id_off],
                        sub[id_off + 1],
                        sub[id_off + 2],
                        sub[id_off + 3],
                    ]);
                }
            }
            b"mdia" => {
                parsear_mdia(
                    sub,
                    &mut handler_type,
                    &mut name,
                    &mut codec_fourcc,
                    &mut timescale,
                )?;
            }
            _ => {}
        }
        pos += size;
    }

    Ok(TrackSummary {
        track_id,
        handler_type,
        name,
        codec_fourcc,
        timescale,
        enabled,
    })
}

fn parsear_mdia(
    body: &[u8],
    handler_type: &mut [u8; 4],
    name: &mut String,
    codec_fourcc: &mut [u8; 4],
    timescale: &mut u32,
) -> Result<(), MambaError> {
    let mut pos = 0usize;
    while pos + 8 <= body.len() {
        let size =
            u32::from_be_bytes([body[pos], body[pos + 1], body[pos + 2], body[pos + 3]]) as usize;
        let fourcc = &body[pos + 4..pos + 8];
        if size < 8 || pos + size > body.len() {
            return Err(MambaError::Muxer {
                detalle: "sub-box inválido dentro de mdia".to_owned(),
            });
        }
        let sub = &body[pos + 8..pos + size];
        match fourcc {
            b"mdhd" if sub.len() >= 24 => {
                let version = sub[0];
                let ts_off = if version == 1 { 20 } else { 12 };
                if ts_off + 4 <= sub.len() {
                    *timescale = u32::from_be_bytes([
                        sub[ts_off],
                        sub[ts_off + 1],
                        sub[ts_off + 2],
                        sub[ts_off + 3],
                    ]);
                }
            }
            b"hdlr" if sub.len() >= 24 => {
                handler_type.copy_from_slice(&sub[8..12]);
                let raw_name = &sub[24..];
                let clean = raw_name.split(|&b| b == 0).next().unwrap_or(&[]);
                *name = String::from_utf8_lossy(clean).into_owned();
            }
            b"minf" => {
                parsear_minf_codec(sub, codec_fourcc)?;
            }
            _ => {}
        }
        pos += size;
    }
    Ok(())
}

fn parsear_minf_codec(body: &[u8], codec_fourcc: &mut [u8; 4]) -> Result<(), MambaError> {
    let mut pos = 0usize;
    while pos + 8 <= body.len() {
        let size =
            u32::from_be_bytes([body[pos], body[pos + 1], body[pos + 2], body[pos + 3]]) as usize;
        let fourcc = &body[pos + 4..pos + 8];
        if size < 8 || pos + size > body.len() {
            return Err(MambaError::Muxer {
                detalle: "sub-box inválido dentro de minf".to_owned(),
            });
        }
        if fourcc == b"stbl" {
            let stbl = &body[pos + 8..pos + size];
            let mut sp = 0usize;
            while sp + 8 <= stbl.len() {
                let ssize = u32::from_be_bytes([stbl[sp], stbl[sp + 1], stbl[sp + 2], stbl[sp + 3]])
                    as usize;
                let sfourcc = &stbl[sp + 4..sp + 8];
                if ssize < 8 || sp + ssize > stbl.len() {
                    break;
                }
                if sfourcc == b"stsd" {
                    let stsd = &stbl[sp + 8..sp + ssize];
                    // fullbox(4) + entry_count(4) + sample_entry_size(4) + sample_entry_fourcc(4)
                    if stsd.len() >= 16 {
                        codec_fourcc.copy_from_slice(&stsd[12..16]);
                    }
                }
                sp += ssize;
            }
        }
        pos += size;
    }
    Ok(())
}

fn parsear_moof(body: &[u8]) -> Result<FragmentSummary, MambaError> {
    let mut pos = 0usize;
    let mut seq = 0u32;
    let mut trafs = Vec::new();

    while pos + 8 <= body.len() {
        let size =
            u32::from_be_bytes([body[pos], body[pos + 1], body[pos + 2], body[pos + 3]]) as usize;
        let fourcc = &body[pos + 4..pos + 8];
        if size < 8 || pos + size > body.len() {
            return Err(MambaError::Muxer {
                detalle: "sub-box inválido dentro de moof".to_owned(),
            });
        }
        let sub = &body[pos + 8..pos + size];
        match fourcc {
            b"mfhd" if sub.len() >= 8 => {
                seq = u32::from_be_bytes([sub[4], sub[5], sub[6], sub[7]]);
            }
            b"traf" => {
                trafs.push(parsear_traf(sub)?);
            }
            _ => {}
        }
        pos += size;
    }

    let first = trafs.first();
    Ok(FragmentSummary {
        sequence_number: seq,
        base_decode_time_ticks: first.map_or(0, |t| t.base_decode_time_ticks),
        sample_count: first.map_or(0, |t| t.sample_count),
        total_duration_ticks: first.map_or(0, |t| t.total_duration_ticks),
        data_offset: first.map_or(0, |t| t.data_offset),
        mdat_payload_bytes: 0,
        starts_with_keyframe: first.is_some_and(|t| t.starts_with_keyframe),
        trafs,
    })
}

fn parsear_traf(body: &[u8]) -> Result<TrafSummary, MambaError> {
    let mut track_id = 0u32;
    let mut tfdt = 0u64;
    let mut sample_count = 0u32;
    let mut total_duration = 0u64;
    let mut data_offset = 0i32;
    let mut payload_bytes = 0usize;
    let mut starts_with_keyframe = false;

    let mut pos = 0usize;
    while pos + 8 <= body.len() {
        let size =
            u32::from_be_bytes([body[pos], body[pos + 1], body[pos + 2], body[pos + 3]]) as usize;
        let fourcc = &body[pos + 4..pos + 8];
        if size < 8 || pos + size > body.len() {
            return Err(MambaError::Muxer {
                detalle: "sub-box inválido dentro de traf".to_owned(),
            });
        }
        let sub = &body[pos + 8..pos + size];
        match fourcc {
            b"tfhd" if sub.len() >= 8 => {
                track_id = u32::from_be_bytes([sub[4], sub[5], sub[6], sub[7]]);
            }
            b"tfdt" if sub.len() >= 8 => {
                let version = sub[0];
                if version == 1 && sub.len() >= 12 {
                    tfdt = u64::from_be_bytes([
                        sub[4], sub[5], sub[6], sub[7], sub[8], sub[9], sub[10], sub[11],
                    ]);
                } else {
                    tfdt = u64::from(u32::from_be_bytes([sub[4], sub[5], sub[6], sub[7]]));
                }
            }
            b"trun" if sub.len() >= 8 => {
                let flags = u32::from_be_bytes([0, sub[1], sub[2], sub[3]]);
                let count = u32::from_be_bytes([sub[4], sub[5], sub[6], sub[7]]);
                sample_count = count;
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

                for idx in 0..count {
                    if has_dur && cursor + 4 <= sub.len() {
                        let d = u32::from_be_bytes([
                            sub[cursor],
                            sub[cursor + 1],
                            sub[cursor + 2],
                            sub[cursor + 3],
                        ]);
                        total_duration = total_duration.saturating_add(u64::from(d));
                        cursor += 4;
                    }
                    if has_size && cursor + 4 <= sub.len() {
                        let sz = u32::from_be_bytes([
                            sub[cursor],
                            sub[cursor + 1],
                            sub[cursor + 2],
                            sub[cursor + 3],
                        ]) as usize;
                        payload_bytes = payload_bytes.saturating_add(sz);
                        cursor += 4;
                    }
                    if has_flags && cursor + 4 <= sub.len() {
                        let sample_flags = u32::from_be_bytes([
                            sub[cursor],
                            sub[cursor + 1],
                            sub[cursor + 2],
                            sub[cursor + 3],
                        ]);
                        if idx == 0 {
                            starts_with_keyframe = (sample_flags & 0x0001_0000) == 0;
                        }
                        cursor += 4;
                    }
                    if has_cts {
                        cursor += 4;
                    }
                }
            }
            _ => {}
        }
        pos += size;
    }

    Ok(TrafSummary {
        track_id,
        base_decode_time_ticks: tfdt,
        sample_count,
        total_duration_ticks: total_duration,
        data_offset,
        payload_bytes,
        starts_with_keyframe,
    })
}
