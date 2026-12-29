//! Inspector y validador estructural ISO-BMFF para archivos `fMP4` crash-safe.
//!
//! Permite verificar que un archivo `.mp4` (incluso cortado abruptamente tras un crash
//! o `taskkill /F`) conserva `ftyp`, `moov` y todos los fragmentos `moof`+`mdat`
//! completos previos con marcas temporales monotónicas y `data_offset` íntegros.

use mamba_common::error::MambaError;

use crate::boxes::VIDEO_TIMESCALE;

/// Resumen de un fragmento `moof` + `mdat` completo dentro de un `fMP4`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FragmentSummary {
    /// Número de secuencia leído de `mfhd`.
    pub sequence_number: u32,
    /// Tiempo base de decodificación (`tfdt`) en ticks de `90_000 Hz`.
    pub base_decode_time_ticks: u64,
    /// Cantidad de muestras declaradas en `trun`.
    pub sample_count: u32,
    /// Duración total sumada de las muestras del fragmento en ticks.
    pub total_duration_ticks: u64,
    /// Desplazamiento `data_offset` verificado contra el inicio del `mdat` siguiente.
    pub data_offset: i32,
    /// Tamaño en bytes del payload dentro de `mdat`.
    pub mdat_payload_bytes: usize,
    /// Indica si la primera muestra del fragmento está marcada como Keyframe IDR.
    pub starts_with_keyframe: bool,
}

/// Resultado de inspeccionar un archivo o buffer `fMP4`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fmp4Inspection {
    /// Presencia de box `ftyp` válido al inicio.
    pub has_ftyp: bool,
    /// Presencia de box `moov` válido con `mvex`.
    pub has_moov: bool,
    /// Fragmentos `moof` + `mdat` completamente íntegros y reproducibles.
    pub complete_fragments: Vec<FragmentSummary>,
    /// Bytes sobrantes al final por un corte abrupto (simulación de crash / apagón).
    pub trailing_truncated_bytes: usize,
    /// Cantidad total de bytes que conforman el prefijo 100 % reproducible.
    pub playable_prefix_bytes: usize,
}

impl Fmp4Inspection {
    /// Duración reproducible acumulada en milisegundos.
    #[must_use]
    pub fn playable_duration_ms(&self) -> u64 {
        let total_ticks: u64 = self
            .complete_fragments
            .iter()
            .map(|f| f.total_duration_ticks)
            .sum();
        total_ticks.saturating_mul(1_000) / u64::from(VIDEO_TIMESCALE)
    }

    /// Verifica que todos los fragmentos completos tengan `base_decode_time_ticks` monotónicos.
    #[must_use]
    pub fn timestamps_monotonicos(&self) -> bool {
        let mut ultimo: Option<u64> = None;
        for frag in &self.complete_fragments {
            if let Some(prev) = ultimo
                && frag.base_decode_time_ticks < prev
            {
                return false;
            }
            ultimo = Some(frag.base_decode_time_ticks);
        }
        true
    }
}

/// Parsea y valida todos los boxes de nivel superior de un buffer `fMP4`.
pub fn inspeccionar_fmp4(data: &[u8]) -> Result<Fmp4Inspection, MambaError> {
    let mut pos = 0usize;
    let mut has_ftyp = false;
    let mut has_moov = false;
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
            _ => {
                // Corte abrupto a mitad de un box (comportamiento esperado tras un crash)
                break;
            }
        };

        let body = &data[pos + 8..end];
        match fourcc {
            b"ftyp" => {
                has_ftyp = true;
                playable_prefix_bytes = end;
            }
            b"moov" => {
                has_moov = true;
                playable_prefix_bytes = end;
            }
            b"moof" => {
                let summary = parsear_moof(body)?;
                pending_moof = Some((pos, size, summary));
            }
            b"mdat" => {
                if let Some((_moof_pos, moof_size, mut summary)) = pending_moof.take() {
                    let expected_offset =
                        i32::try_from(moof_size + 8).map_err(|_| MambaError::Muxer {
                            detalle: "offset de mdat fuera de rango i32".to_owned(),
                        })?;
                    if summary.data_offset != expected_offset {
                        return Err(MambaError::Muxer {
                            detalle: format!(
                                "data_offset inconsistente en fragmento {}: esperado {}, encontrado {}",
                                summary.sequence_number, expected_offset, summary.data_offset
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

fn parsear_moof(body: &[u8]) -> Result<FragmentSummary, MambaError> {
    let mut pos = 0usize;
    let mut seq = 0u32;
    let mut tfdt = 0u64;
    let mut sample_count = 0u32;
    let mut total_duration = 0u64;
    let mut data_offset = 0i32;
    let mut starts_with_keyframe = false;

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
                parsear_traf(
                    sub,
                    &mut tfdt,
                    &mut sample_count,
                    &mut total_duration,
                    &mut data_offset,
                    &mut starts_with_keyframe,
                )?;
            }
            _ => {}
        }
        pos += size;
    }

    Ok(FragmentSummary {
        sequence_number: seq,
        base_decode_time_ticks: tfdt,
        sample_count,
        total_duration_ticks: total_duration,
        data_offset,
        mdat_payload_bytes: 0,
        starts_with_keyframe,
    })
}

fn parsear_traf(
    body: &[u8],
    tfdt_out: &mut u64,
    sample_count_out: &mut u32,
    total_duration_out: &mut u64,
    data_offset_out: &mut i32,
    starts_with_keyframe_out: &mut bool,
) -> Result<(), MambaError> {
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
            b"tfdt" if sub.len() >= 12 => {
                let version = sub[0];
                if version == 1 {
                    *tfdt_out = u64::from_be_bytes([
                        sub[4], sub[5], sub[6], sub[7], sub[8], sub[9], sub[10], sub[11],
                    ]);
                } else {
                    *tfdt_out = u64::from(u32::from_be_bytes([sub[4], sub[5], sub[6], sub[7]]));
                }
            }
            b"trun" if sub.len() >= 12 => {
                let flags = u32::from_be_bytes([0, sub[1], sub[2], sub[3]]);
                let count = u32::from_be_bytes([sub[4], sub[5], sub[6], sub[7]]);
                *sample_count_out = count;
                let mut cursor = 8usize;
                if (flags & 0x00_0001) != 0 && cursor + 4 <= sub.len() {
                    *data_offset_out = i32::from_be_bytes([
                        sub[cursor],
                        sub[cursor + 1],
                        sub[cursor + 2],
                        sub[cursor + 3],
                    ]);
                    cursor += 4;
                }
                if (flags & 0x00_0004) != 0 {
                    cursor += 4; // first_sample_flags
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
                        *total_duration_out = total_duration_out.saturating_add(u64::from(d));
                        cursor += 4;
                    }
                    if has_size {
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
                            // bit 16 = sample_is_non_sync_sample (0 => Keyframe IDR)
                            *starts_with_keyframe_out = (sample_flags & 0x0001_0000) == 0;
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
    Ok(())
}
