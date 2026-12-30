//! Inspector y validador estructural ISO-BMFF para archivos `fMP4` crash-safe (video + 0..=6 pistas de audio).
//!
//! Permite verificar que un archivo `.mp4` (incluso cortado abruptamente tras un crash
//! o `taskkill /F`) conserva `ftyp`, `moov` (con `mvex` y todas sus pistas declaradas `vide`/`soun`)
//! y todos los fragmentos `moof`+`mdat` completos previos con marcas temporales monotónicas
//! y `data_offset` íntegros para cada `traf`.
//!
//! Soporta cajas con `largesize` de 64 bits (`size == 1`) y cajas que se extienden hasta el final
//! (`size == 0`), además de defaults de `tfhd` cuando `trun` omite campos.

use mamba_common::error::MambaError;

use crate::boxes::VIDEO_TIMESCALE;

/// Cota dura de muestras por `trun` aceptada por el inspector/parser.
pub const MAX_MUESTRAS_POR_TRUN: u32 = 1_000_000;
/// Cota dura de cajas anidadas por contenedor.
const MAX_CAJAS_POR_CONTENEDOR: usize = 4096;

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
    /// Tiempo base de decodificación (`tfdt`) del `traf` de video en ticks.
    pub base_decode_time_ticks: u64,
    /// Cantidad de muestras del `traf` de video.
    pub sample_count: u32,
    /// Duración total sumada del `traf` de video en ticks.
    pub total_duration_ticks: u64,
    /// Desplazamiento `data_offset` del `traf` de video.
    pub data_offset: i32,
    /// Tamaño total en bytes del payload dentro de `mdat`.
    pub mdat_payload_bytes: usize,
    /// Indica si la primera muestra del `traf` de video es Keyframe IDR.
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

/// Cabecera de una caja ISO-BMFF ya validada contra el buffer.
pub(crate) struct CabeceraCaja<'a> {
    pub(crate) fourcc: [u8; 4],
    pub(crate) header_len: usize,
    pub(crate) total_len: usize,
    pub(crate) body: &'a [u8],
}

/// Lee la cabecera de una caja en `data[pos..]`. Devuelve `Ok(None)` si no hay bytes suficientes
/// para una caja completa (cola truncada por crash).
pub(crate) fn leer_caja<'a>(
    data: &'a [u8],
    pos: usize,
    contexto: &str,
) -> Result<Option<CabeceraCaja<'a>>, MambaError> {
    let restantes = data.len().saturating_sub(pos);
    if restantes < 8 {
        return Ok(None);
    }
    let size32 = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
    let mut fourcc = [0u8; 4];
    fourcc.copy_from_slice(&data[pos + 4..pos + 8]);
    let (total_u64, header_len) = if size32 == 1 {
        if restantes < 16 {
            return Ok(None);
        }
        let size64 = u64::from_be_bytes([
            data[pos + 8],
            data[pos + 9],
            data[pos + 10],
            data[pos + 11],
            data[pos + 12],
            data[pos + 13],
            data[pos + 14],
            data[pos + 15],
        ]);
        if size64 < 16 {
            return Err(MambaError::Muxer {
                detalle: format!(
                    "box ISO-BMFF con largesize inválido ({size64}) en offset {pos} ({contexto})"
                ),
            });
        }
        (size64, 16usize)
    } else if size32 == 0 {
        (u64::try_from(restantes).unwrap_or(u64::MAX), 8usize)
    } else if size32 < 8 {
        return Err(MambaError::Muxer {
            detalle: format!(
                "box ISO-BMFF con tamaño inválido ({size32}) en offset {pos} ({contexto})"
            ),
        });
    } else {
        (u64::from(size32), 8usize)
    };
    let total = match usize::try_from(total_u64) {
        Ok(v) if v >= header_len => v,
        _ => {
            return Err(MambaError::Muxer {
                detalle: format!(
                    "box ISO-BMFF con tamaño fuera de rango ({total_u64}) en offset {pos} ({contexto})"
                ),
            });
        }
    };
    let end = match pos.checked_add(total) {
        Some(e) if e <= data.len() => e,
        _ => return Ok(None),
    };
    Ok(Some(CabeceraCaja {
        fourcc,
        header_len,
        total_len: total,
        body: &data[pos + header_len..end],
    }))
}

/// Parsea y valida todos los boxes de nivel superior de un buffer `fMP4`.
pub fn inspeccionar_fmp4(data: &[u8]) -> Result<Fmp4Inspection, MambaError> {
    let mut pos = 0usize;
    let mut has_ftyp = false;
    let mut has_moov = false;
    let mut tracks: Vec<TrackSummary> = Vec::new();
    let mut complete_fragments = Vec::new();
    let mut pending_moof: Option<(usize, usize, FragmentSummary)> = None;
    let mut playable_prefix_bytes = 0usize;
    let mut cajas = 0usize;

    while pos + 8 <= data.len() {
        let Some(caja) = leer_caja(data, pos, "top-level")? else {
            break;
        };
        cajas += 1;
        if cajas > MAX_CAJAS_POR_CONTENEDOR {
            return Err(MambaError::Muxer {
                detalle: "demasiadas cajas de nivel superior en fMP4".to_owned(),
            });
        }
        let end = pos + caja.total_len;
        match &caja.fourcc {
            b"ftyp" => {
                has_ftyp = true;
                playable_prefix_bytes = playable_prefix_bytes.max(end);
            }
            b"moov" => {
                let (tracks_moov, tiene_mvex) = parsear_moov(caja.body)?;
                has_moov = tiene_mvex;
                tracks = tracks_moov;
                playable_prefix_bytes = playable_prefix_bytes.max(end);
            }
            b"moof" => {
                if pending_moof.is_some() {
                    return Err(MambaError::Muxer {
                        detalle: format!("moof sin mdat en offset {pos}"),
                    });
                }
                let video_track_id = tracks
                    .iter()
                    .find(|t| &t.handler_type == b"vide")
                    .map(|t| t.track_id);
                let summary = parsear_moof(caja.body, video_track_id)?;
                pending_moof = Some((pos, caja.total_len, summary));
            }
            b"mdat" => {
                if let Some((moof_pos, moof_len, mut summary)) = pending_moof.take() {
                    // data_offset es relativo al inicio del moof (default-base-is-moof).
                    let mut expected_cursor =
                        moof_len
                            .checked_add(caja.header_len)
                            .ok_or_else(|| MambaError::Muxer {
                                detalle: "offset de mdat desbordado".to_owned(),
                            })?;
                    let payload_inicio = moof_len + caja.header_len;
                    let payload_fin = payload_inicio + caja.body.len();
                    let mut min_offset = usize::MAX;
                    for traf in &summary.trafs {
                        if traf.data_offset < 0 {
                            return Err(MambaError::Muxer {
                                detalle: format!(
                                    "data_offset negativo ({}) en fragmento {} pista {} (offset {moof_pos})",
                                    traf.data_offset, summary.sequence_number, traf.track_id
                                ),
                            });
                        }
                        let offset_usize =
                            usize::try_from(traf.data_offset).map_err(|_| MambaError::Muxer {
                                detalle: "data_offset fuera de rango usize".to_owned(),
                            })?;
                        min_offset = min_offset.min(offset_usize);
                        if offset_usize < payload_inicio
                            || offset_usize.saturating_add(traf.payload_bytes) > payload_fin
                        {
                            return Err(MambaError::Muxer {
                                detalle: format!(
                                    "data_offset fuera de mdat en fragmento {} pista {}: offset {}, payload {}, rango mdat [{payload_inicio},{payload_fin})",
                                    summary.sequence_number,
                                    traf.track_id,
                                    traf.data_offset,
                                    traf.payload_bytes
                                ),
                            });
                        }
                        if usize::try_from(traf.data_offset).ok() != Some(expected_cursor) {
                            return Err(MambaError::Muxer {
                                detalle: format!(
                                    "data_offset inconsistente en fragmento {} pista {}: esperado {}, encontrado {}",
                                    summary.sequence_number,
                                    traf.track_id,
                                    expected_cursor,
                                    traf.data_offset
                                ),
                            });
                        }
                        expected_cursor = expected_cursor
                            .checked_add(traf.payload_bytes)
                            .ok_or_else(|| MambaError::Muxer {
                                detalle: "cursor de mdat desbordado".to_owned(),
                            })?;
                    }
                    let expected_mdat_bytes = expected_cursor
                        .checked_sub(payload_inicio)
                        .ok_or_else(|| MambaError::Muxer {
                            detalle: "tamaño esperado de mdat inválido".to_owned(),
                        })?;
                    if expected_mdat_bytes != caja.body.len() {
                        return Err(MambaError::Muxer {
                            detalle: format!(
                                "tamaño de mdat inconsistente en fragmento {}: trun suma {} bytes, mdat tiene {} bytes",
                                summary.sequence_number,
                                expected_mdat_bytes,
                                caja.body.len()
                            ),
                        });
                    }
                    summary.mdat_payload_bytes = caja.body.len();
                    complete_fragments.push(summary);
                    playable_prefix_bytes = playable_prefix_bytes.max(end);
                }
            }
            _ => {
                playable_prefix_bytes = playable_prefix_bytes.max(end);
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

fn parsear_moov(body: &[u8]) -> Result<(Vec<TrackSummary>, bool), MambaError> {
    let mut tracks = Vec::new();
    let mut tiene_mvex = false;
    let mut pos = 0usize;
    let mut cajas = 0usize;
    while pos + 8 <= body.len() {
        let Some(caja) = leer_caja(body, pos, "moov")? else {
            break;
        };
        cajas += 1;
        if cajas > MAX_CAJAS_POR_CONTENEDOR {
            return Err(MambaError::Muxer {
                detalle: "demasiadas cajas dentro de moov".to_owned(),
            });
        }
        match &caja.fourcc {
            b"trak" => tracks.push(parsear_trak(caja.body)?),
            b"mvex" => tiene_mvex = true,
            _ => {}
        }
        pos += caja.total_len;
    }
    Ok((tracks, tiene_mvex))
}

fn parsear_trak(body: &[u8]) -> Result<TrackSummary, MambaError> {
    let mut track_id = 0u32;
    let mut enabled = false;
    let mut handler_type = [0u8; 4];
    let mut name = String::new();
    let mut codec_fourcc = [0u8; 4];
    let mut timescale = 0u32;

    let mut pos = 0usize;
    let mut cajas = 0usize;
    while pos + 8 <= body.len() {
        let Some(caja) = leer_caja(body, pos, "trak")? else {
            break;
        };
        cajas += 1;
        if cajas > MAX_CAJAS_POR_CONTENEDOR {
            return Err(MambaError::Muxer {
                detalle: "demasiadas cajas dentro de trak".to_owned(),
            });
        }
        let sub = caja.body;
        match &caja.fourcc {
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
        pos += caja.total_len;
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
    let mut cajas = 0usize;
    while pos + 8 <= body.len() {
        let Some(caja) = leer_caja(body, pos, "mdia")? else {
            break;
        };
        cajas += 1;
        if cajas > MAX_CAJAS_POR_CONTENEDOR {
            return Err(MambaError::Muxer {
                detalle: "demasiadas cajas dentro de mdia".to_owned(),
            });
        }
        let sub = caja.body;
        match &caja.fourcc {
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
        pos += caja.total_len;
    }
    Ok(())
}

fn parsear_minf_codec(body: &[u8], codec_fourcc: &mut [u8; 4]) -> Result<(), MambaError> {
    let mut pos = 0usize;
    let mut cajas = 0usize;
    while pos + 8 <= body.len() {
        let Some(caja) = leer_caja(body, pos, "minf")? else {
            break;
        };
        cajas += 1;
        if cajas > MAX_CAJAS_POR_CONTENEDOR {
            return Err(MambaError::Muxer {
                detalle: "demasiadas cajas dentro de minf".to_owned(),
            });
        }
        if &caja.fourcc == b"stbl" {
            let stbl = caja.body;
            let mut sp = 0usize;
            while sp + 8 <= stbl.len() {
                let Some(scaja) = leer_caja(stbl, sp, "stbl")? else {
                    break;
                };
                if &scaja.fourcc == b"stsd" {
                    let stsd = scaja.body;
                    // fullbox(4) + entry_count(4) + sample_entry_size(4) + sample_entry_fourcc(4)
                    if stsd.len() >= 16 {
                        codec_fourcc.copy_from_slice(&stsd[12..16]);
                    }
                }
                sp += scaja.total_len;
            }
        }
        pos += caja.total_len;
    }
    Ok(())
}

fn parsear_moof(body: &[u8], video_track_id: Option<u32>) -> Result<FragmentSummary, MambaError> {
    let mut pos = 0usize;
    let mut seq = 0u32;
    let mut trafs = Vec::new();
    let mut cajas = 0usize;

    while pos + 8 <= body.len() {
        let Some(caja) = leer_caja(body, pos, "moof")? else {
            break;
        };
        cajas += 1;
        if cajas > MAX_CAJAS_POR_CONTENEDOR {
            return Err(MambaError::Muxer {
                detalle: "demasiadas cajas dentro de moof".to_owned(),
            });
        }
        let sub = caja.body;
        match &caja.fourcc {
            b"mfhd" if sub.len() >= 8 => {
                seq = u32::from_be_bytes([sub[4], sub[5], sub[6], sub[7]]);
            }
            b"traf" => {
                trafs.push(parsear_traf(sub)?);
            }
            _ => {}
        }
        pos += caja.total_len;
    }

    let video = video_track_id
        .and_then(|id| trafs.iter().find(|t| t.track_id == id))
        .or_else(|| trafs.first());
    Ok(FragmentSummary {
        sequence_number: seq,
        base_decode_time_ticks: video.map_or(0, |t| t.base_decode_time_ticks),
        sample_count: video.map_or(0, |t| t.sample_count),
        total_duration_ticks: video.map_or(0, |t| t.total_duration_ticks),
        data_offset: video.map_or(0, |t| t.data_offset),
        mdat_payload_bytes: 0,
        starts_with_keyframe: video.is_some_and(|t| t.starts_with_keyframe),
        trafs,
    })
}

fn leer_u32(data: &[u8], pos: usize) -> Option<u32> {
    let bytes = data.get(pos..pos + 4)?;
    Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn parsear_traf(body: &[u8]) -> Result<TrafSummary, MambaError> {
    let mut track_id = 0u32;
    let mut tfdt = 0u64;
    let mut default_duration = 0u32;
    let mut default_size = 0u32;
    let mut default_flags = 0u32;
    let mut sample_count = 0u32;
    let mut total_duration = 0u64;
    let mut data_offset = 0i32;
    let mut payload_bytes = 0usize;
    let mut has_trun = false;
    let mut primer_sample_flags: Option<u32> = None;

    let mut pos = 0usize;
    let mut cajas = 0usize;
    while pos + 8 <= body.len() {
        let Some(caja) = leer_caja(body, pos, "traf")? else {
            break;
        };
        cajas += 1;
        if cajas > MAX_CAJAS_POR_CONTENEDOR {
            return Err(MambaError::Muxer {
                detalle: "demasiadas cajas dentro de traf".to_owned(),
            });
        }
        let sub = caja.body;
        match &caja.fourcc {
            b"tfhd" if sub.len() >= 8 => {
                let flags = u32::from_be_bytes([0, sub[1], sub[2], sub[3]]);
                track_id = leer_u32(sub, 4).unwrap_or(0);
                let mut cursor = 8usize;
                if (flags & 0x00_0001) != 0 {
                    cursor = cursor.saturating_add(8);
                }
                if (flags & 0x00_0002) != 0 {
                    cursor = cursor.saturating_add(4);
                }
                if (flags & 0x00_0008) != 0 {
                    default_duration = leer_u32(sub, cursor).unwrap_or(0);
                    cursor = cursor.saturating_add(4);
                }
                if (flags & 0x00_0010) != 0 {
                    default_size = leer_u32(sub, cursor).unwrap_or(0);
                    cursor = cursor.saturating_add(4);
                }
                if (flags & 0x00_0020) != 0 {
                    default_flags = leer_u32(sub, cursor).unwrap_or(0);
                }
            }
            b"tfdt" if sub.len() >= 8 => {
                let version = sub[0];
                if version == 1 && sub.len() >= 12 {
                    tfdt = u64::from_be_bytes([
                        sub[4], sub[5], sub[6], sub[7], sub[8], sub[9], sub[10], sub[11],
                    ]);
                } else {
                    tfdt = u64::from(leer_u32(sub, 4).unwrap_or(0));
                }
            }
            b"trun" if sub.len() >= 8 => {
                has_trun = true;
                let flags = u32::from_be_bytes([0, sub[1], sub[2], sub[3]]);
                let count = leer_u32(sub, 4).unwrap_or(0);
                if count > MAX_MUESTRAS_POR_TRUN {
                    return Err(MambaError::Muxer {
                        detalle: format!(
                            "trun declara {count} muestras, excede el máximo {MAX_MUESTRAS_POR_TRUN}"
                        ),
                    });
                }
                sample_count =
                    sample_count
                        .checked_add(count)
                        .ok_or_else(|| MambaError::Muxer {
                            detalle: "sample_count de trun desbordado".to_owned(),
                        })?;
                let mut cursor = 8usize;
                if (flags & 0x00_0001) != 0 {
                    let Some(off) = leer_u32(sub, cursor) else {
                        return Err(MambaError::Muxer {
                            detalle: "trun con data_offset truncado".to_owned(),
                        });
                    };
                    let off_i32 = i32::from_be_bytes(off.to_be_bytes());
                    if off_i32 < 0 {
                        return Err(MambaError::Muxer {
                            detalle: format!("trun con data_offset negativo ({off_i32})"),
                        });
                    }
                    data_offset = off_i32;
                    cursor += 4;
                }
                if (flags & 0x00_0004) != 0 {
                    if cursor + 4 > sub.len() {
                        return Err(MambaError::Muxer {
                            detalle: "trun con first_sample_flags truncado".to_owned(),
                        });
                    }
                    cursor += 4;
                }
                let has_dur = (flags & 0x00_0100) != 0;
                let has_size = (flags & 0x00_0200) != 0;
                let has_flags = (flags & 0x00_0400) != 0;
                let has_cts = (flags & 0x00_0800) != 0;
                let campos_por_muestra = usize::from(has_dur)
                    + usize::from(has_size)
                    + usize::from(has_flags)
                    + usize::from(has_cts);
                if campos_por_muestra == 0 {
                    // Sin campos por muestra: usar defaults de tfhd; no hace falta iterar.
                    total_duration = u64::from(default_duration)
                        .checked_mul(u64::from(count))
                        .and_then(|d| total_duration.checked_add(d))
                        .ok_or_else(|| MambaError::Muxer {
                            detalle: "duración total de trun desbordada".to_owned(),
                        })?;
                    payload_bytes = usize::try_from(u64::from(default_size))
                        .ok()
                        .and_then(|sz| sz.checked_mul(count as usize))
                        .and_then(|b| payload_bytes.checked_add(b))
                        .ok_or_else(|| MambaError::Muxer {
                            detalle: "tamaño total de trun desbordado".to_owned(),
                        })?;
                    if count > 0 && primer_sample_flags.is_none() {
                        primer_sample_flags = Some(default_flags);
                    }
                } else {
                    let bytes_requeridos = (campos_por_muestra)
                        .checked_mul(count as usize)
                        .and_then(|v| v.checked_mul(4))
                        .ok_or_else(|| MambaError::Muxer {
                            detalle: "bytes requeridos por trun desbordados".to_owned(),
                        })?;
                    let restantes = sub.len().saturating_sub(cursor);
                    if bytes_requeridos > restantes {
                        return Err(MambaError::Muxer {
                            detalle: format!(
                                "trun declara {count} muestras con {campos_por_muestra} campos ({bytes_requeridos} bytes) pero solo quedan {restantes} bytes"
                            ),
                        });
                    }
                    for idx in 0..count {
                        let dur = if has_dur {
                            let v = leer_u32(sub, cursor).ok_or_else(|| MambaError::Muxer {
                                detalle: "trun truncado en duración".to_owned(),
                            })?;
                            cursor += 4;
                            v
                        } else {
                            default_duration
                        };
                        let sz = if has_size {
                            let v = leer_u32(sub, cursor).ok_or_else(|| MambaError::Muxer {
                                detalle: "trun truncado en tamaño".to_owned(),
                            })?;
                            cursor += 4;
                            v
                        } else {
                            default_size
                        };
                        let sample_flags = if has_flags {
                            let v = leer_u32(sub, cursor).ok_or_else(|| MambaError::Muxer {
                                detalle: "trun truncado en flags".to_owned(),
                            })?;
                            cursor += 4;
                            v
                        } else {
                            default_flags
                        };
                        if has_cts {
                            cursor += 4;
                        }
                        total_duration =
                            u64::from(dur).checked_add(total_duration).ok_or_else(|| {
                                MambaError::Muxer {
                                    detalle: "duración total de trun desbordada".to_owned(),
                                }
                            })?;
                        payload_bytes = usize::try_from(sz)
                            .ok()
                            .and_then(|v| payload_bytes.checked_add(v))
                            .ok_or_else(|| MambaError::Muxer {
                                detalle: "tamaño total de trun desbordado".to_owned(),
                            })?;
                        if idx == 0 {
                            primer_sample_flags = Some(sample_flags);
                        }
                    }
                }
            }
            _ => {}
        }
        pos += caja.total_len;
    }
    if has_trun && primer_sample_flags.is_none() && sample_count > 0 {
        primer_sample_flags = Some(default_flags);
    }
    let starts_with_keyframe = if sample_count == 0 {
        false
    } else {
        primer_sample_flags.is_none_or(|f| (f & 0x0001_0000) == 0)
    };
    if has_trun && track_id == 0 {
        return Err(MambaError::Muxer {
            detalle: "traf sin track_id válido en tfhd".to_owned(),
        });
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

#[cfg(test)]
mod tests {
    use super::*;

    fn box_simple(fourcc: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(
            &u32::try_from(body.len() + 8)
                .unwrap_or(u32::MAX)
                .to_be_bytes(),
        );
        out.extend_from_slice(fourcc);
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn acepta_caja_con_largesize_de_64_bits() -> Result<(), MambaError> {
        let mut data = Vec::new();
        data.extend_from_slice(&1u32.to_be_bytes());
        data.extend_from_slice(b"ftyp");
        data.extend_from_slice(&24u64.to_be_bytes());
        data.extend_from_slice(b"isom\0\0\0\0");
        let insp = inspeccionar_fmp4(&data)?;
        assert!(insp.has_ftyp);
        assert_eq!(insp.trailing_truncated_bytes, 0);
        Ok(())
    }

    #[test]
    fn trun_con_count_malicioso_devuelve_error_sin_oom() {
        let mut trun_body = Vec::new();
        trun_body.extend_from_slice(&[0, 0, 0x01, 0x00]); // flags: data_offset + sample_duration
        trun_body.extend_from_slice(&0xFFFF_FFFFu32.to_be_bytes()); // count
        trun_body.extend_from_slice(&16i32.to_be_bytes()); // data_offset
        let trun = box_simple(b"trun", &trun_body);

        let mut tfhd_body = Vec::new();
        tfhd_body.extend_from_slice(&[0, 0, 0, 0]);
        tfhd_body.extend_from_slice(&1u32.to_be_bytes());
        let tfhd = box_simple(b"tfhd", &tfhd_body);
        let mut traf_body = Vec::new();
        traf_body.extend_from_slice(&tfhd);
        traf_body.extend_from_slice(&trun);
        let traf = box_simple(b"traf", &traf_body);
        let mut moof_body = Vec::new();
        let mut mfhd_body = Vec::new();
        mfhd_body.extend_from_slice(&[0, 0, 0, 0]);
        mfhd_body.extend_from_slice(&1u32.to_be_bytes());
        moof_body.extend_from_slice(&box_simple(b"mfhd", &mfhd_body));
        moof_body.extend_from_slice(&traf);
        let moof = box_simple(b"moof", &moof_body);
        let mdat = box_simple(b"mdat", &[0u8; 64]);
        let mut data = moof;
        data.extend_from_slice(&mdat);
        let res = inspeccionar_fmp4(&data);
        assert!(res.is_err());
    }
}
