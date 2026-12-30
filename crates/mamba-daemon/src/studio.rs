//! Backend de Estudio (Fase M4):
//! - Generación y cacheo atómico de thumbnails de clips con colores de `styles/tokens.css`.
//! - Gestor **Auto-Prune** (cuota en GB o retención en días, protegiendo siempre favoritos)
//!   con reconciliación de tamaños reales y transacción SQLite.
//! - **Trimmer Lossless** (stream-copy alineado a keyframes), **Exportación Frame-Exact con
//!   Remix de Audio** y **Compresor 1-Click Discord** (`8 / 10 / 25 / 50 / 100 MB`) sin
//!   truncar la duración + copia al portapapeles de Windows (`CF_HDROP`).
//! - **Stitcher rápido** de 2+ clips en secuencia con streaming y validación previa.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufReader, ErrorKind};
use std::path::Path;
use std::time::Instant;

use mamba_common::audio::AudioCodec;
use mamba_common::config::MambaConfig;
use mamba_common::costos::calcular_bitrate_discord;
use mamba_common::error::MambaError;
use mamba_common::ipc::{
    BookmarkItem, ClipMeta, ExportClipParams, ExportClipResult, ExportMode, GetClipDetailResult,
    RunPruneResult, StitchClipsParams, StitchClipsResult,
};
use mamba_common::types::{BitrateKbps, Milliseconds};
use mamba_mux::studio::{
    BackendAudioPcm, PcmDecoder, PcmEncoder, PistaAudioPcm, ReadSeek,
    exportar_fmp4_frame_exact_y_remix_pcm_streaming, exportar_fmp4_frame_exact_y_remix_streaming,
    extraer_waveforms_y_pistas_pcm_streaming, recortar_fmp4_lossless_streaming,
    unir_clips_fmp4_streaming,
};
use rusqlite::{Connection, params};
use tracing::{info, warn};

#[cfg(windows)]
use mamba_encode::{MfAacDecoder, MfAacEncoder};

use crate::archivos::{
    EscrituraAtomica, LIMITE_DETALLE_BYTES, LIMITE_EDICION_BYTES, MAX_CLIPS_STITCH, escapar_xml,
    escribir_atomico, nombre_unico, validar_ruta_salida,
};
use crate::db::repositories::{BookmarkRepository, ClipRepository, NuevoClip};
use crate::pipeline::{resolver_carpeta_grabaciones, sanitizar_nombre};
use crate::sys::clipboard::copiar_archivo_al_portapapeles;
use crate::sys::thread_prio::marca_temporal_local_compacta;

const AUDIO_BITRATE_DISCORD_KBPS: u32 = 128;
/// Margen de tolerancia sobre la duración declarada del clip origen.
const MARGEN_DURACION_MS: u64 = 250;
/// Intervalo de keyframe / flush del muxer fMP4 de captura (2 s).
const INTERVALO_KEYFRAME_MS: u64 = 2_000;

/// Bitrate AAC-LC nativo de Media Foundation más cercano al solicitado por la configuración.
const fn bitrate_aac_mf_soportado(kbps: u32) -> u32 {
    match kbps {
        96 | 128 | 160 | 192 => kbps,
        1..=127 => 128,
        129..=159 => 160,
        _ => 192,
    }
}

/// Adaptador hexagonado que conecta `mamba-mux` con el decodificador AAC-LC MF real.
#[cfg(windows)]
struct DecoderPcmMf(MfAacDecoder);

#[cfg(windows)]
impl PcmDecoder for DecoderPcmMf {
    fn decodificar(&mut self, paquete: &[u8]) -> Result<Vec<i16>, MambaError> {
        self.0.decodificar(paquete)
    }
}

/// Adaptador hexagonado que conecta `mamba-mux` con el encoder AAC-LC MF real.
#[cfg(windows)]
struct EncoderPcmMf(MfAacEncoder);

#[cfg(windows)]
impl PcmEncoder for EncoderPcmMf {
    fn codificar(&mut self, pcm: &[i16]) -> Result<Vec<Vec<u8>>, MambaError> {
        self.0.codificar(pcm)
    }

    fn drenar(&mut self) -> Result<Vec<Vec<u8>>, MambaError> {
        self.0.drenar()
    }
}

/// Backend PCM real basado en los MFT AAC de Windows.
#[cfg(windows)]
struct BackendPcmMf {
    bitrate_kbps: u32,
}

#[cfg(windows)]
impl BackendAudioPcm for BackendPcmMf {
    fn crear_decodificador(
        &mut self,
        pista: &PistaAudioPcm,
    ) -> Result<Box<dyn PcmDecoder>, MambaError> {
        match pista.codec {
            AudioCodec::AacLc => Ok(Box::new(DecoderPcmMf(MfAacDecoder::nuevo(
                pista.sample_rate_hz,
                pista.channels,
            )?))),
            AudioCodec::Opus => Err(MambaError::Validacion {
                campo: "decoder_pcm".to_owned(),
                detalle: "Opus no tiene decoder PCM en el backend Media Foundation actual"
                    .to_owned(),
            }),
        }
    }

    fn crear_codificador(
        &mut self,
        pista: &PistaAudioPcm,
    ) -> Result<Box<dyn PcmEncoder>, MambaError> {
        match pista.codec {
            AudioCodec::AacLc => Ok(Box::new(EncoderPcmMf(MfAacEncoder::nuevo(
                pista.sample_rate_hz,
                pista.channels,
                self.bitrate_kbps,
            )?))),
            AudioCodec::Opus => Err(MambaError::Validacion {
                campo: "encoder_pcm".to_owned(),
                detalle: "Opus no tiene encoder PCM en el backend Media Foundation actual"
                    .to_owned(),
            }),
        }
    }
}

/// Backend sin soporte PCM en plataformas no Windows (falla explícitamente, sin audio falso).
#[cfg(not(windows))]
struct BackendPcmNoDisponible;

#[cfg(not(windows))]
impl BackendAudioPcm for BackendPcmNoDisponible {
    fn crear_decodificador(
        &mut self,
        _pista: &PistaAudioPcm,
    ) -> Result<Box<dyn PcmDecoder>, MambaError> {
        Err(MambaError::Validacion {
            campo: "decoder_pcm".to_owned(),
            detalle: "el remix PCM solo está disponible en Windows con AAC MF".to_owned(),
        })
    }

    fn crear_codificador(
        &mut self,
        _pista: &PistaAudioPcm,
    ) -> Result<Box<dyn PcmEncoder>, MambaError> {
        Err(MambaError::Validacion {
            campo: "encoder_pcm".to_owned(),
            detalle: "el remix PCM solo está disponible en Windows con AAC MF".to_owned(),
        })
    }
}

fn crear_backend_pcm(bitrate_kbps: u32) -> Box<dyn BackendAudioPcm> {
    #[cfg(windows)]
    {
        Box::new(BackendPcmMf {
            bitrate_kbps: bitrate_aac_mf_soportado(bitrate_kbps),
        })
    }
    #[cfg(not(windows))]
    {
        let _ = bitrate_kbps;
        Box::new(BackendPcmNoDisponible)
    }
}
/// Desvío máximo aceptable antes de sugerir exportación `reencode`.
const MARGEN_DESVIO_KEYFRAME_MS: u64 = 250;

fn tamano_real(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// Genera y cachea de forma atómica una miniatura visual liviana (`SVG` determinista con
/// metadatos de keyframe) en `%LOCALAPPDATA%\Mamba\cache\thumbnails\clip_<id>.svg`.
pub fn asegurar_thumbnail_clip(data_dir: &Path, clip: &ClipMeta) -> Option<String> {
    let thumb_dir = data_dir.join("cache").join("thumbnails");
    if std::fs::create_dir_all(&thumb_dir).is_err() {
        return None;
    }
    let path = thumb_dir.join(format!("clip_{}.svg", clip.id));
    if !path.exists() {
        let svg = construir_svg_thumbnail(clip);
        if let Err(err) = escribir_atomico(&path, svg.as_bytes()) {
            warn!(clip_id = clip.id, error = %err, "No se pudo escribir thumbnail en caché");
            return None;
        }
    }
    Some(path.to_string_lossy().into_owned())
}

/// Elimina thumbnails en caché cuyo clip ya no existe en SQLite.
pub fn barrer_thumbnails_huerfanos(data_dir: &Path, conn: &Connection) -> Result<u32, MambaError> {
    let thumb_dir = data_dir.join("cache").join("thumbnails");
    let entries = match std::fs::read_dir(&thumb_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(0),
        Err(err) => {
            return Err(MambaError::Io {
                contexto: format!("listar thumbnails en {}", thumb_dir.display()),
                source: err,
            });
        }
    };

    let mut ids = HashSet::new();
    let mut query = conn
        .prepare("SELECT id FROM clips")
        .map_err(|e| MambaError::BaseDeDatos {
            detalle: format!("error consultando IDs de clips para limpiar thumbnails: {e}"),
        })?;
    let filas = query
        .query_map([], |row| row.get::<_, i64>(0))
        .map_err(|e| MambaError::BaseDeDatos {
            detalle: format!("error leyendo IDs de clips para limpiar thumbnails: {e}"),
        })?;
    for fila in filas {
        let id = fila.map_err(|e| MambaError::BaseDeDatos {
            detalle: format!("error en fila de IDs de clips: {e}"),
        })?;
        ids.insert(id);
    }
    drop(query);

    let mut barridos = 0u32;
    for entrada in entries {
        let entrada = entrada.map_err(|err| MambaError::Io {
            contexto: format!("recorrer thumbnails en {}", thumb_dir.display()),
            source: err,
        })?;
        let nombre = entrada.file_name();
        let Some(texto) = nombre.to_str() else {
            continue;
        };
        let Some(id_txt) = texto
            .strip_prefix("clip_")
            .and_then(|resto| resto.strip_suffix(".svg"))
        else {
            continue;
        };
        let Ok(id) = id_txt.parse::<i64>() else {
            continue;
        };
        if ids.contains(&id) {
            continue;
        }
        match std::fs::remove_file(entrada.path()) {
            Ok(()) => barridos = barridos.saturating_add(1),
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => warn!(
                ruta = %entrada.path().display(),
                error = %err,
                "No se pudo eliminar thumbnail huérfano"
            ),
        }
    }
    Ok(barridos)
}

/// Ejecuta el gestor **Auto-Prune** respetando cuota máxima en GB y retención en días.
///
/// Invariantes críticas:
/// - Jamás elimina clips marcados como favoritos (`is_favorite = true`).
/// - La cuota y `freed_bytes` usan siempre `metadata().len()` real, nunca `size_bytes` de DB.
/// - `remove_file` con `NotFound` borra solo la fila (limpieza de índice) y no suma bytes.
/// - Cualquier otro error de borrado conserva la fila y se contabiliza en `failed`.
/// - `dry_run` no muta archivos ni base de datos.
pub fn ejecutar_auto_prune(
    conn: &Connection,
    config: &MambaConfig,
    data_dir: &Path,
    dry_run: bool,
) -> Result<RunPruneResult, MambaError> {
    let inicio = Instant::now();
    let recordings_dir = resolver_carpeta_grabaciones(config, data_dir)
        .to_string_lossy()
        .into_owned();
    let repo = ClipRepository::new(conn);

    if !dry_run {
        // Sincroniza tamaños de DB con el disco antes de decidir sobre la cuota.
        let faltantes = repo.reconciliar_tamanos()?;
        if faltantes > 0 {
            info!(
                faltantes,
                "Auto-Prune detectó archivos indexados ausentes en disco"
            );
        }
    }

    let resumen_inicial =
        repo.resumen_almacenamiento(&recordings_dir, config.storage.max_quota_gb)?;
    let candidatos = repo.listar_candidatos_prune(config.storage.max_age_days)?;
    let excede_cuota_inicial =
        resumen_inicial.quota_bytes > 0 && resumen_inicial.used_bytes > resumen_inicial.quota_bytes;
    let protected_skipped =
        contar_favoritos_candidatos(conn, config.storage.max_age_days, excede_cuota_inicial)?;

    let mut remaining_bytes = resumen_inicial.used_bytes;
    let quota_bytes = resumen_inicial.quota_bytes;
    let mut a_eliminar: Vec<(ClipMeta, u64)> = Vec::new();

    for (clip, expired) in candidatos {
        let real = tamano_real(Path::new(&clip.file_path));
        let excede_cuota = quota_bytes > 0 && remaining_bytes > quota_bytes;
        if expired || excede_cuota {
            remaining_bytes = remaining_bytes.saturating_sub(real);
            a_eliminar.push((clip, real));
        }
    }

    let mut pruned_count = 0u32;
    let mut freed_bytes = 0u64;
    let mut failed = 0u32;

    if !dry_run {
        // El daemon posee el guard de DB en exclusiva; la transacción agrupa todas las bajas.
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("no se pudo abrir transacción de Auto-Prune: {e}"),
            })?;
        let repo_tx = ClipRepository::new(&tx);
        for (clip, real) in &a_eliminar {
            let eliminado_fisicamente = match std::fs::remove_file(&clip.file_path) {
                Ok(()) => true,
                Err(err) if err.kind() == ErrorKind::NotFound => false,
                Err(err) => {
                    warn!(
                        clip_id = clip.id,
                        ruta = %clip.file_path,
                        error = %err,
                        "No se pudo eliminar archivo físico durante Auto-Prune; se conserva la fila"
                    );
                    failed = failed.saturating_add(1);
                    continue;
                }
            };

            if let Some(thumb) = &clip.thumbnail_path {
                match std::fs::remove_file(thumb) {
                    Ok(()) => {}
                    Err(err) if err.kind() == ErrorKind::NotFound => {}
                    Err(err) => warn!(
                        clip_id = clip.id,
                        ruta = %thumb,
                        error = %err,
                        "No se pudo eliminar thumbnail del clip durante Auto-Prune"
                    ),
                }
            }

            if let Err(err) = repo_tx.eliminar(clip.id) {
                warn!(
                    clip_id = clip.id,
                    error = %err,
                    "No se pudo eliminar la fila del clip durante Auto-Prune"
                );
                failed = failed.saturating_add(1);
                continue;
            }

            pruned_count = pruned_count.saturating_add(1);
            if eliminado_fisicamente {
                freed_bytes = freed_bytes.saturating_add(*real);
            }
        }
        tx.commit().map_err(|e| MambaError::BaseDeDatos {
            detalle: format!("no se pudo confirmar transacción de Auto-Prune: {e}"),
        })?;
        let _barridos = barrer_thumbnails_huerfanos(data_dir, conn)?;
    } else {
        pruned_count = u32::try_from(a_eliminar.len()).unwrap_or(u32::MAX);
        for (_, real) in &a_eliminar {
            freed_bytes = freed_bytes.saturating_add(*real);
        }
    }

    let storage_usage = if dry_run {
        resumen_inicial
    } else {
        repo.resumen_almacenamiento(&recordings_dir, config.storage.max_quota_gb)?
    };

    if pruned_count > 0 || failed > 0 {
        info!(
            dry_run,
            pruned_count,
            failed,
            freed_bytes,
            protected_skipped,
            elapsed_ms = u64::try_from(inicio.elapsed().as_millis()).unwrap_or(0),
            "Auto-Prune ejecutado respetando favoritos y tamaños reales"
        );
    }

    Ok(RunPruneResult {
        pruned_count,
        freed_bytes,
        protected_skipped,
        storage_usage,
    })
}

fn contar_favoritos_candidatos(
    conn: &Connection,
    max_age_days: u32,
    excede_cuota: bool,
) -> Result<u32, MambaError> {
    let check_age = i64::from(max_age_days > 0);
    let age_modifier = format!("-{max_age_days} days");
    let total: i64 = conn
        .query_row(
            "SELECT COUNT(1) FROM clips
             WHERE is_favorite = 1
               AND (?1 = 1 OR (?2 = 1 AND created_at < strftime('%Y-%m-%dT%H:%M:%SZ', 'now', ?3)))",
            params![i64::from(excede_cuota), check_age, age_modifier],
            |row| row.get(0),
        )
        .map_err(|e| MambaError::BaseDeDatos {
            detalle: format!("error contando favoritos candidatos a Auto-Prune: {e}"),
        })?;
    Ok(u32::try_from(total).unwrap_or(u32::MAX))
}

/// Calcula el rango alineado a keyframes que produce realmente el recorte Lossless
/// y el desvío total en milisegundos respecto a lo solicitado por el operador.
#[must_use]
pub fn rango_efectivo_recorte(
    duracion_total_ms: Milliseconds,
    in_ms: Milliseconds,
    out_ms: Milliseconds,
) -> (Milliseconds, Milliseconds, u64) {
    let in_efectivo = Milliseconds((in_ms.raw() / INTERVALO_KEYFRAME_MS) * INTERVALO_KEYFRAME_MS);
    let out_efectivo = Milliseconds(
        (out_ms.raw().div_ceil(INTERVALO_KEYFRAME_MS) * INTERVALO_KEYFRAME_MS)
            .min(duracion_total_ms.raw()),
    );
    let desvio = in_ms
        .raw()
        .saturating_sub(in_efectivo.raw())
        .saturating_add(out_efectivo.raw().saturating_sub(out_ms.raw()));
    (in_efectivo, out_efectivo, desvio)
}

/// Obtiene el detalle completo de un clip para el Estudio Trimmer (bookmarks, pistas y waveforms).
///
/// Las waveforms se extraen por streaming del `fMP4` real con tope [`LIMITE_DETALLE_BYTES`].
/// Ante archivo ausente, corrupto o sobredimensionado se devuelven listas vacías y
/// `waveforms_available = false`, sin fabricar jamás picos sintéticos.
pub fn obtener_detalle_clip(
    conn: &Connection,
    clip_id: i64,
    waveform_bins: u16,
) -> Result<GetClipDetailResult, MambaError> {
    let repo = ClipRepository::new(conn);
    let mut clip = repo
        .obtener_por_id(clip_id)?
        .ok_or_else(|| MambaError::Validacion {
            campo: "clip_id".to_owned(),
            detalle: format!("no se encontró el clip #{clip_id} en la biblioteca"),
        })?;
    clip.thumbnail_data_url = Some(generar_thumbnail_data_url(&clip));

    let bookmarks: Vec<BookmarkItem> = BookmarkRepository::new(conn)
        .listar_por_clip(clip_id)?
        .into_iter()
        .map(BookmarkItem::from)
        .collect();

    let path = Path::new(&clip.file_path);
    let file_exists = path.exists();
    let bins = usize::from(waveform_bins).clamp(24, 192);

    let (audio_tracks, waveforms, waveforms_available) = if !file_exists {
        warn!(
            clip_id,
            ruta = %path.display(),
            "No se puede extraer waveforms: el archivo físico no existe"
        );
        (Vec::new(), Vec::new(), false)
    } else {
        match std::fs::metadata(path) {
            Err(err) => {
                warn!(clip_id, error = %err, "No se pudo estadear el clip para extraer waveforms");
                (Vec::new(), Vec::new(), false)
            }
            Ok(meta) if meta.len() > LIMITE_DETALLE_BYTES => {
                warn!(
                    clip_id,
                    bytes = meta.len(),
                    limite = LIMITE_DETALLE_BYTES,
                    "No se extraen waveforms: el clip supera el tope seguro de detalle"
                );
                (Vec::new(), Vec::new(), false)
            }
            Ok(_) => match File::open(path) {
                Err(err) => {
                    warn!(clip_id, error = %err, "No se pudo abrir el clip para extraer waveforms");
                    (Vec::new(), Vec::new(), false)
                }
                Ok(archivo) => {
                    let mut reader = BufReader::new(archivo);
                    let mut backend_pcm = crear_backend_pcm(192);
                    match extraer_waveforms_y_pistas_pcm_streaming(
                        &mut reader,
                        bins,
                        backend_pcm.as_mut(),
                    ) {
                        Ok((tracks, waves)) if !tracks.is_empty() => (tracks, waves, true),
                        Ok(_) => {
                            warn!(
                                clip_id,
                                "No se encontraron pistas de audio reales en el clip"
                            );
                            (Vec::new(), Vec::new(), false)
                        }
                        Err(err) => {
                            warn!(
                                clip_id,
                                error = %err,
                                "No se pudieron extraer waveforms reales del archivo fMP4"
                            );
                            (Vec::new(), Vec::new(), false)
                        }
                    }
                }
            },
        }
    };

    Ok(GetClipDetailResult {
        clip,
        bookmarks,
        audio_tracks,
        waveforms,
        file_exists,
        waveforms_available,
    })
}

fn validar_export_params(
    origen: &ClipMeta,
    params: &ExportClipParams,
) -> Result<(u32, Option<BitrateKbps>, Option<u64>), MambaError> {
    if params.in_ms.raw() >= params.out_ms.raw() {
        return Err(MambaError::Validacion {
            campo: "in_ms..out_ms".to_owned(),
            detalle: "el rango de recorte debe tener Out mayor que In".to_owned(),
        });
    }
    if params.in_ms.raw() >= origen.duration_ms.raw().saturating_add(MARGEN_DURACION_MS)
        || params.out_ms.raw() > origen.duration_ms.raw().saturating_add(MARGEN_DURACION_MS)
    {
        return Err(MambaError::Validacion {
            campo: "out_ms".to_owned(),
            detalle: format!(
                "el rango solicitado excede la duración del clip ({} ms)",
                origen.duration_ms.raw()
            ),
        });
    }

    if let Some(target_mb) = params.target_mb
        && (!target_mb.is_finite() || !(0.5..=200.0).contains(&target_mb))
    {
        return Err(MambaError::Validacion {
            campo: "target_mb".to_owned(),
            detalle: "el objetivo debe ser un número finito entre 0,5 y 200 MB".to_owned(),
        });
    }

    let dur_seg = u32::try_from((params.out_ms.raw() - params.in_ms.raw()).div_ceil(1_000))
        .map_err(|_| MambaError::Validacion {
            campo: "out_ms".to_owned(),
            detalle: "la duración del rango supera el límite admitido".to_owned(),
        })?
        .max(1);

    let mut target_video_kbps = None;
    let mut max_target_bytes = None;
    if params.mode == ExportMode::DiscordTarget {
        let target_mb = params.target_mb.unwrap_or(10.0);
        let bitrate =
            calcular_bitrate_discord(target_mb, dur_seg, BitrateKbps(AUDIO_BITRATE_DISCORD_KBPS))?;
        target_video_kbps = Some(bitrate);
        // Margen estricto de 99.5 % del objetivo decimal para entrar seguro en Discord
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let max_bytes = (target_mb * 995_000.0) as u64;
        max_target_bytes = Some(max_bytes);
    }

    Ok((dur_seg, target_video_kbps, max_target_bytes))
}

fn validar_stitch_params(params: &StitchClipsParams) -> Result<Vec<i64>, MambaError> {
    let mut ids = Vec::with_capacity(params.clip_ids.len());
    for &cid in &params.clip_ids {
        if !ids.contains(&cid) {
            ids.push(cid);
        }
    }
    if !(2..=MAX_CLIPS_STITCH).contains(&ids.len()) {
        return Err(MambaError::Validacion {
            campo: "clip_ids".to_owned(),
            detalle: format!(
                "seleccioná entre 2 y {MAX_CLIPS_STITCH} clips distintos para unir con el Stitcher"
            ),
        });
    }
    Ok(ids)
}

/// Ejecuta la exportación de un clip en el Estudio Trimmer (`lossless`, `reencode` o `discord_target`).
pub fn exportar_clip_estudio(
    conn: &Connection,
    config: &MambaConfig,
    data_dir: &Path,
    params: &ExportClipParams,
) -> Result<(ExportClipResult, ClipMeta), MambaError> {
    let inicio = Instant::now();
    let repo = ClipRepository::new(conn);
    let origen = repo
        .obtener_por_id(params.clip_id)?
        .ok_or_else(|| MambaError::Validacion {
            campo: "clip_id".to_owned(),
            detalle: format!("no se encontró el clip #{} para exportar", params.clip_id),
        })?;
    let (_dur_seg, target_video_kbps, max_target_bytes) = validar_export_params(&origen, params)?;

    if params.mode == ExportMode::Lossless {
        let (in_ef, out_ef, desvio) =
            rango_efectivo_recorte(origen.duration_ms, params.in_ms, params.out_ms);
        let sugerencia = if desvio > MARGEN_DESVIO_KEYFRAME_MS {
            "la diferencia supera 250 ms: usá modo reencode para un corte frame-exact"
        } else {
            "desvío dentro del margen de keyframe"
        };
        info!(
            clip_id = origen.id,
            in_ms = params.in_ms.raw(),
            out_ms = params.out_ms.raw(),
            in_efectivo_ms = in_ef.raw(),
            out_efectivo_ms = out_ef.raw(),
            desvio_ms = desvio,
            sugerencia,
            "Alineación a keyframes del recorte lossless"
        );
    }

    let input_path = Path::new(&origen.file_path);
    let meta_origen = std::fs::metadata(input_path).map_err(|source| MambaError::Io {
        contexto: format!("estadear clip origen {}", input_path.display()),
        source,
    })?;
    if meta_origen.len() > LIMITE_EDICION_BYTES {
        return Err(MambaError::Validacion {
            campo: "size_bytes".to_owned(),
            detalle: format!(
                "el clip origen supera el límite seguro de edición de {LIMITE_EDICION_BYTES} bytes"
            ),
        });
    }
    let archivo_origen = File::open(input_path).map_err(|source| MambaError::Io {
        contexto: format!("abrir clip origen {}", input_path.display()),
        source,
    })?;
    let mut reader = BufReader::new(archivo_origen);
    info!(
        etapa = "metadatos",
        clip_id = origen.id,
        elapsed_ms = u64::try_from(inicio.elapsed().as_millis()).unwrap_or(0),
        "Exportación: metadatos validados"
    );

    let out_dir = resolver_carpeta_grabaciones(config, data_dir).join("Exports");
    validar_ruta_salida(&out_dir)?;
    std::fs::create_dir_all(&out_dir).map_err(|source| MambaError::Io {
        contexto: format!("crear carpeta de exportaciones {}", out_dir.display()),
        source,
    })?;

    let sufijo = match params.mode {
        ExportMode::Lossless => "Trim",
        ExportMode::Reencode => "Remix",
        ExportMode::DiscordTarget => "Discord",
    };
    let stamp = marca_temporal_local_compacta();
    let out_path = nombre_unico(
        &out_dir,
        &format!("Mamba_{sufijo}"),
        &sanitizar_nombre(&origen.game_name),
        "mp4",
    )?;
    let (mut archivo_destino, guarda) = EscrituraAtomica::nuevo(&out_path)?;

    let t_streaming = Instant::now();
    let usar_remix_pcm = !params.track_gains.is_empty();
    let mut backend_pcm = crear_backend_pcm(config.audio.track_bitrate_kbps.raw());
    let edit_res = match params.mode {
        ExportMode::Lossless => recortar_fmp4_lossless_streaming(
            &mut reader,
            &mut archivo_destino,
            params.in_ms,
            params.out_ms,
        )?,
        ExportMode::Reencode if usar_remix_pcm => exportar_fmp4_frame_exact_y_remix_pcm_streaming(
            &mut reader,
            &mut archivo_destino,
            params.in_ms,
            params.out_ms,
            &params.track_gains,
            None,
            backend_pcm.as_mut(),
        )?,
        ExportMode::Reencode => exportar_fmp4_frame_exact_y_remix_streaming(
            &mut reader,
            &mut archivo_destino,
            params.in_ms,
            params.out_ms,
            &params.track_gains,
            None,
        )?,
        ExportMode::DiscordTarget if usar_remix_pcm => {
            exportar_fmp4_frame_exact_y_remix_pcm_streaming(
                &mut reader,
                &mut archivo_destino,
                params.in_ms,
                params.out_ms,
                &params.track_gains,
                max_target_bytes,
                backend_pcm.as_mut(),
            )?
        }
        ExportMode::DiscordTarget => exportar_fmp4_frame_exact_y_remix_streaming(
            &mut reader,
            &mut archivo_destino,
            params.in_ms,
            params.out_ms,
            &params.track_gains,
            max_target_bytes,
        )?,
    };
    let out_path = guarda.publicar(archivo_destino)?;
    let size_bytes = tamano_real(&out_path);
    info!(
        etapa = "streaming",
        clip_id = origen.id,
        fragments_written = edit_res.fragments_written,
        bytes_written = edit_res.bytes_written,
        duration_ms = edit_res.duration_ms.raw(),
        elapsed_ms = u64::try_from(t_streaming.elapsed().as_millis()).unwrap_or(0),
        "Exportación: archivo publicado atómicamente"
    );

    let out_path_str = out_path.to_string_lossy().into_owned();
    let (output_clip_id, thumb) = indexar_clip_nuevo(
        conn,
        data_dir,
        &out_path,
        &NuevoClip {
            profile_id: origen.profile_id,
            parent_clip_id: Some(origen.id),
            game_name: &origen.game_name,
            file_path: &out_path_str,
            capture_kind: "export",
            duration_ms: edit_res.duration_ms,
            size_bytes,
            width: origen.width,
            height: origen.height,
            fps: origen.fps,
            codec: &origen.codec,
            thumbnail_path: None,
            audio_tracks_count: edit_res.tracks_count.clamp(1, 6),
        },
    )?;

    let mut new_meta =
        repo.obtener_por_id(output_clip_id)?
            .ok_or_else(|| MambaError::BaseDeDatos {
                detalle: "el clip exportado no pudo leerse tras indexarlo".to_owned(),
            })?;
    if let Some(thumb_path) = thumb {
        new_meta.thumbnail_path = Some(thumb_path);
    }
    new_meta.thumbnail_data_url = Some(generar_thumbnail_data_url(&new_meta));
    info!(
        etapa = "indice",
        output_clip_id,
        elapsed_ms = u64::try_from(inicio.elapsed().as_millis()).unwrap_or(0),
        "Exportación: clip indexado en SQLite"
    );

    let copied_to_clipboard = if params.copy_clipboard {
        match copiar_archivo_al_portapapeles(&out_path) {
            Ok(()) => true,
            Err(err) => {
                warn!(error = %err, "No se pudo copiar el archivo exportado al portapapeles CF_HDROP");
                false
            }
        }
    } else {
        false
    };

    let elapsed_ms = u64::try_from(inicio.elapsed().as_millis()).unwrap_or(0);
    let job_id = format!("exp_{output_clip_id}_{stamp}");

    Ok((
        ExportClipResult {
            job_id,
            output_clip_id,
            output_path: out_path_str,
            mode: params.mode,
            duration_ms: edit_res.duration_ms,
            size_bytes,
            elapsed_ms,
            target_video_kbps,
            copied_to_clipboard,
            audio_remixed: edit_res.audio_remixed,
        },
        new_meta,
    ))
}

/// Une 2 o más clips en un único archivo `fMP4` continuo (Stitcher rápido).
pub fn unir_clips_estudio(
    conn: &Connection,
    config: &MambaConfig,
    data_dir: &Path,
    params: &StitchClipsParams,
) -> Result<(StitchClipsResult, ClipMeta), MambaError> {
    let inicio = Instant::now();
    let ids = validar_stitch_params(params)?;
    let repo = ClipRepository::new(conn);
    let mut metas = Vec::with_capacity(ids.len());
    let mut total_origen_bytes = 0u64;

    for &cid in &ids {
        let meta = repo
            .obtener_por_id(cid)?
            .ok_or_else(|| MambaError::Validacion {
                campo: "clip_ids".to_owned(),
                detalle: format!("no existe el clip #{cid} para unir"),
            })?;
        let real = tamano_real(Path::new(&meta.file_path));
        if real == 0 {
            return Err(MambaError::Validacion {
                campo: "clip_ids".to_owned(),
                detalle: format!("no se pudo leer el tamaño real del clip #{cid}"),
            });
        }
        total_origen_bytes = total_origen_bytes.saturating_add(real);
        metas.push(meta);
    }
    if total_origen_bytes > LIMITE_EDICION_BYTES {
        return Err(MambaError::Validacion {
            campo: "size_bytes".to_owned(),
            detalle: format!(
                "la suma de tamaños reales supera el límite seguro de edición de {LIMITE_EDICION_BYTES} bytes"
            ),
        });
    }

    let first = &metas[0];
    for meta in &metas[1..] {
        if meta.width != first.width
            || meta.height != first.height
            || meta.fps != first.fps
            || meta.codec != first.codec
            || meta.audio_tracks_count != first.audio_tracks_count
        {
            return Err(MambaError::Validacion {
                campo: "clip_ids".to_owned(),
                detalle: format!(
                    "el clip #{} no es compatible con #{} (resolución, FPS, códec o pistas distintos)",
                    meta.id, first.id
                ),
            });
        }
    }
    info!(
        etapa = "metadatos",
        clips = metas.len(),
        total_origen_bytes,
        elapsed_ms = u64::try_from(inicio.elapsed().as_millis()).unwrap_or(0),
        "Stitcher: metadatos y compatibilidad validados"
    );

    let mut readers: Vec<Box<dyn ReadSeek>> = Vec::with_capacity(metas.len());
    for meta in &metas {
        let archivo = File::open(&meta.file_path).map_err(|source| MambaError::Io {
            contexto: format!("abrir clip #{} ({})", meta.id, meta.file_path),
            source,
        })?;
        readers.push(Box::new(BufReader::new(archivo)));
    }

    let out_dir = resolver_carpeta_grabaciones(config, data_dir).join("Exports");
    validar_ruta_salida(&out_dir)?;
    std::fs::create_dir_all(&out_dir).map_err(|source| MambaError::Io {
        contexto: format!("crear carpeta de exportaciones {}", out_dir.display()),
        source,
    })?;

    let game_name = params
        .output_title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&first.game_name);
    let out_path = nombre_unico(
        &out_dir,
        "Mamba_Stitch",
        &sanitizar_nombre(game_name),
        "mp4",
    )?;
    let (mut archivo_destino, guarda) = EscrituraAtomica::nuevo(&out_path)?;

    let t_streaming = Instant::now();
    let merged = unir_clips_fmp4_streaming(&mut readers, &mut archivo_destino)?;
    drop(readers);
    let out_path = guarda.publicar(archivo_destino)?;
    let size_bytes = tamano_real(&out_path);
    info!(
        etapa = "streaming",
        clips = metas.len(),
        fragments_written = merged.fragments_written,
        bytes_written = merged.bytes_written,
        duration_ms = merged.duration_ms.raw(),
        elapsed_ms = u64::try_from(t_streaming.elapsed().as_millis()).unwrap_or(0),
        "Stitcher: archivo unido publicado atómicamente"
    );

    let out_path_str = out_path.to_string_lossy().into_owned();
    let (output_clip_id, thumb) = indexar_clip_nuevo(
        conn,
        data_dir,
        &out_path,
        &NuevoClip {
            profile_id: first.profile_id,
            parent_clip_id: Some(first.id),
            game_name,
            file_path: &out_path_str,
            capture_kind: "stitch",
            duration_ms: merged.duration_ms,
            size_bytes,
            width: first.width,
            height: first.height,
            fps: first.fps,
            codec: &first.codec,
            thumbnail_path: None,
            audio_tracks_count: merged.tracks_count.clamp(1, 6),
        },
    )?;

    let mut new_meta =
        repo.obtener_por_id(output_clip_id)?
            .ok_or_else(|| MambaError::BaseDeDatos {
                detalle: "no se pudo leer el clip unido tras indexarlo".to_owned(),
            })?;
    if let Some(thumb_path) = thumb {
        new_meta.thumbnail_path = Some(thumb_path);
    }
    new_meta.thumbnail_data_url = Some(generar_thumbnail_data_url(&new_meta));

    let copied_to_clipboard = if params.copy_clipboard {
        match copiar_archivo_al_portapapeles(&out_path) {
            Ok(()) => true,
            Err(err) => {
                warn!(error = %err, "No se pudo copiar el clip unido al portapapeles CF_HDROP");
                false
            }
        }
    } else {
        false
    };

    let elapsed_ms = u64::try_from(inicio.elapsed().as_millis()).unwrap_or(0);
    let clips_merged = u32::try_from(metas.len()).unwrap_or(2);
    info!(
        etapa = "finalizado",
        output_clip_id, elapsed_ms, "Stitcher: clip unido indexado"
    );

    Ok((
        StitchClipsResult {
            output_clip_id,
            output_path: out_path_str,
            clips_merged,
            duration_ms: merged.duration_ms,
            size_bytes,
            elapsed_ms,
            copied_to_clipboard,
        },
        new_meta,
    ))
}

/// Indexa un clip publicado en una transacción corta; si falla, borra el archivo publicado
/// para no dejar huérfanos en disco.
fn indexar_clip_nuevo(
    conn: &Connection,
    data_dir: &Path,
    ruta_publicada: &Path,
    nuevo: &NuevoClip<'_>,
) -> Result<(i64, Option<String>), MambaError> {
    let resultado = (|| -> Result<(i64, Option<String>), MambaError> {
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("no se pudo abrir transacción de indexado: {e}"),
            })?;
        let repo_tx = ClipRepository::new(&tx);
        let id = repo_tx.insertar(nuevo)?;
        let meta = repo_tx
            .obtener_por_id(id)?
            .ok_or_else(|| MambaError::BaseDeDatos {
                detalle: "el clip recién indexado no pudo leerse".to_owned(),
            })?;
        let thumb = asegurar_thumbnail_clip(data_dir, &meta);
        if let Some(path) = &thumb {
            repo_tx.actualizar_thumbnail(id, path)?;
        }
        tx.commit().map_err(|e| MambaError::BaseDeDatos {
            detalle: format!("no se pudo confirmar el indexado del clip: {e}"),
        })?;
        Ok((id, thumb))
    })();

    if let Err(err) = resultado {
        if let Err(clean) = std::fs::remove_file(ruta_publicada) {
            warn!(
                ruta = %ruta_publicada.display(),
                error = %clean,
                "No se pudo revertir el archivo publicado tras fallar el indexado"
            );
        }
        return Err(err);
    }
    resultado
}

/// Construye una Data URL liviana para previsualizar el thumbnail instantáneamente en Studio UI.
#[must_use]
pub fn generar_thumbnail_data_url(clip: &ClipMeta) -> String {
    let svg = construir_svg_thumbnail(clip);
    let encoded = codificar_base64(svg.as_bytes());
    format!("data:image/svg+xml;base64,{encoded}")
}

/// Resuelve un color del design system leyendo `styles/tokens.css` (SSOT de tokens visuales).
fn token_color(nombre: &str) -> &'static str {
    const TOKENS: &str = include_str!("../../../styles/tokens.css");
    let prefijo = format!("{nombre}:");
    for linea in TOKENS.lines() {
        let Some(resto) = linea.trim().strip_prefix(&prefijo) else {
            continue;
        };
        let valor = resto.split(';').next().unwrap_or("").trim();
        let resuelto = valor
            .strip_prefix("var(")
            .and_then(|v| v.strip_suffix(')'))
            .map(str::trim)
            .unwrap_or(valor);
        if resuelto.starts_with('#') || resuelto.starts_with("rgb") {
            return resuelto;
        }
    }
    ""
}

fn construir_svg_thumbnail(clip: &ClipMeta) -> String {
    // El título se acota para que nunca desborde el viewBox de 320 px del SVG.
    let titulo_crudo: String = clip.game_name.chars().take(24).collect();
    let titulo = if clip.game_name.chars().count() > 24 {
        escapar_xml(&format!("{titulo_crudo}…"))
    } else {
        escapar_xml(&clip.game_name)
    };
    let res = escapar_xml(&format!(
        "{}×{} · {} FPS",
        clip.width, clip.height, clip.fps
    ));
    let codec = escapar_xml(&clip.codec.to_ascii_uppercase());
    let accent = if clip.game_name.to_ascii_lowercase().contains("fivem") {
        token_color("--mamba-fivem")
    } else {
        token_color("--mamba-venom")
    };
    let bg_inicio = token_color("--mamba-bg-surface");
    let bg_fin = token_color("--mamba-bg-interactive");
    let venom = token_color("--mamba-venom");
    let texto_primario = token_color("--mamba-text-primary");
    let texto_secundario = token_color("--mamba-text-secondary");

    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 320 180" width="320" height="180" data-placeholder="true" role="img" aria-label="Miniatura placeholder sin fotograma real">
  <title>Miniatura placeholder · metadatos del clip (sin fotograma decodificado)</title>
  <defs>
    <linearGradient id="bg" x1="0" y1="0" x2="1" y2="1">
      <stop offset="0%" stop-color="{bg_inicio}"/>
      <stop offset="100%" stop-color="{bg_fin}"/>
    </linearGradient>
    <linearGradient id="bar" x1="0" y1="0" x2="1" y2="0">
      <stop offset="0%" stop-color="{accent}"/>
      <stop offset="100%" stop-color="{venom}"/>
    </linearGradient>
  </defs>
  <rect width="320" height="180" fill="url(#bg)"/>
  <rect x="0" y="176" width="320" height="4" fill="url(#bar)"/>
  <circle cx="28" cy="28" r="5" fill="{accent}"/>
  <text x="42" y="33" fill="{texto_primario}" font-family="Segoe UI, sans-serif" font-size="14" font-weight="700">{titulo}</text>
  <text x="20" y="152" fill="{texto_secundario}" font-family="Consolas, monospace" font-size="11">{res} · {codec}</text>
</svg>"##
    )
}

fn codificar_base64(input: &[u8]) -> String {
    const TABLA: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(char::from(TABLA[usize::from(b0 >> 2)]));
        out.push(char::from(
            TABLA[usize::from(((b0 & 0x03) << 4) | (b1 >> 4))],
        ));
        if chunk.len() > 1 {
            out.push(char::from(
                TABLA[usize::from(((b1 & 0x0F) << 2) | (b2 >> 6))],
            ));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(char::from(TABLA[usize::from(b2 & 0x3F)]));
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use mamba_common::audio::{AudioCodec, AudioTrackConfig, EncodedAudioPacket};
    use mamba_common::config::VideoCodec;
    use mamba_common::constants::HNS_PER_SECOND;
    use mamba_common::ipc::TrackRemixGain;
    use mamba_common::media::EncodedVideoPacket;
    use mamba_common::types::{Decibels, Hns, Milliseconds, TrackIndex};
    use mamba_mux::{Fmp4Muxer, Fmp4MuxerConfig, inspeccionar_fmp4};
    use tempfile::tempdir;

    use super::*;
    use crate::db::Database;

    /// Genera un frame AAC-LC real con el encoder MF del sistema para el fixture de Studio.
    #[cfg(windows)]
    fn paquete_aac_real_de_prueba() -> Result<Vec<u8>, MambaError> {
        let mut pcm = Vec::with_capacity(1024 * 2);
        for i in 0..1024u32 {
            let muestra = ((i as f32 * 0.12).sin() * 0.3 * f32::from(i16::MAX))
                .clamp(-32767.0, 32767.0) as i16;
            pcm.push(muestra);
            pcm.push(muestra);
        }
        let mut encoder = MfAacEncoder::nuevo(48_000, 2, 192)?;
        let mut paquetes = encoder.codificar(&pcm)?;
        paquetes.extend(encoder.drenar()?);
        paquetes
            .into_iter()
            .next()
            .ok_or_else(|| MambaError::Audio {
                detalle: "el encoder AAC MF no generó un paquete para el fixture de Studio"
                    .to_owned(),
            })
    }

    #[cfg(not(windows))]
    fn paquete_aac_real_de_prueba() -> Result<Vec<u8>, MambaError> {
        Err(MambaError::Audio {
            detalle: "fixture AAC real solo disponible en Windows".to_owned(),
        })
    }

    fn crear_fmp4_en_disco(
        path: &Path,
        segundos: u32,
        payload_extra: usize,
    ) -> Result<(u64, Milliseconds), MambaError> {
        let tracks = vec![
            AudioTrackConfig::estandar(
                TrackIndex::new(1)?,
                "Track 1 — Master Mix",
                AudioCodec::AacLc,
                BitrateKbps(192),
            ),
            AudioTrackConfig::estandar(
                TrackIndex::new(2)?,
                "Track 2 — FiveM",
                AudioCodec::AacLc,
                BitrateKbps(192),
            ),
            AudioTrackConfig::estandar(
                TrackIndex::new(3)?,
                "Track 3 — Discord",
                AudioCodec::AacLc,
                BitrateKbps(192),
            ),
        ];
        let cfg =
            Fmp4MuxerConfig::estandar(1920, 1080, 30, VideoCodec::H264).con_pistas_audio(tracks)?;
        let paquete_aac = paquete_aac_real_de_prueba()?;
        let mut buf = Vec::new();
        let mut muxer = Fmp4Muxer::nuevo(&mut buf, cfg)?;
        let frame_hns = HNS_PER_SECOND / 30;
        let aac_hns = 213_333i64; // 1024 muestras @ 48 kHz
        let audio_total = (u64::from(segundos) * 48_000 / 1024).max(1) as usize;
        let mut audio_idx = 0usize;
        for f in 0..(segundos * 30) {
            let idr = f % 60 == 0;
            let pts = Hns(i64::from(f) * frame_hns);
            let mut data = Vec::new();
            if idr {
                data.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xAC, 0xD9]);
                data.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0]);
                data.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x10]);
            } else {
                data.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9A, 0x22, 0x11, 0x09]);
            }
            data.resize(data.len() + payload_extra, 0x5A);
            muxer.escribir_paquete(&EncodedVideoPacket {
                pts,
                dts: pts,
                duration: Hns(frame_hns),
                is_keyframe: idr,
                codec: VideoCodec::H264,
                data,
                codec_private_data: None,
            })?;
            // Audio AAC real a cadencia de 1024 muestras/frame, intercalado con el video.
            while audio_idx < audio_total
                && Hns(i64::try_from(audio_idx).unwrap_or(0) * aac_hns)
                    <= Hns(frame_hns * i64::from(f) + frame_hns)
            {
                let audio_pts = Hns(i64::try_from(audio_idx).unwrap_or(0) * aac_hns);
                for t in 1..=3u8 {
                    muxer.escribir_paquete_audio(&EncodedAudioPacket {
                        track: TrackIndex::new(t)?,
                        pts: audio_pts,
                        duration: Hns(aac_hns),
                        codec: AudioCodec::AacLc,
                        data: paquete_aac.clone(),
                        codec_private_data: None,
                    })?;
                }
                audio_idx = audio_idx.saturating_add(1);
            }
        }
        while audio_idx < audio_total {
            let audio_pts = Hns(i64::try_from(audio_idx).unwrap_or(0) * aac_hns);
            for t in 1..=3u8 {
                muxer.escribir_paquete_audio(&EncodedAudioPacket {
                    track: TrackIndex::new(t)?,
                    pts: audio_pts,
                    duration: Hns(aac_hns),
                    codec: AudioCodec::AacLc,
                    data: paquete_aac.clone(),
                    codec_private_data: None,
                })?;
            }
            audio_idx = audio_idx.saturating_add(1);
        }
        let _ = muxer.finalizar()?;
        std::fs::write(path, &buf).map_err(|source| MambaError::Io {
            contexto: "escribir fmp4 de prueba".to_owned(),
            source,
        })?;
        Ok((
            u64::try_from(buf.len()).unwrap_or(0),
            Milliseconds(u64::from(segundos) * 1_000),
        ))
    }

    fn insertar_clip_prueba(
        repo: &ClipRepository<'_>,
        game: &str,
        path: &Path,
        size_bytes: u64,
        duration_ms: Milliseconds,
    ) -> Result<i64, MambaError> {
        repo.insertar(&NuevoClip {
            profile_id: None,
            parent_clip_id: None,
            game_name: game,
            file_path: &path.to_string_lossy(),
            capture_kind: "replay",
            duration_ms,
            size_bytes,
            width: 1920,
            height: 1080,
            fps: 30,
            codec: "h264",
            thumbnail_path: None,
            audio_tracks_count: 3,
        })
    }

    fn cfg_prueba(dir: &Path) -> MambaConfig {
        let mut cfg = MambaConfig::default();
        cfg.storage.recordings_dir = Some(dir.to_string_lossy().into_owned());
        cfg
    }

    fn marcar_antiguo(conn: &Connection, id: i64) -> Result<(), MambaError> {
        conn.execute(
            "UPDATE clips SET created_at = '2020-01-01T00:00:00Z' WHERE id = ?1",
            [id],
        )
        .map_err(|e| MambaError::BaseDeDatos {
            detalle: format!("marcar clip antiguo #{id}: {e}"),
        })?;
        Ok(())
    }

    #[test]
    fn auto_prune_usa_tamanos_reales_y_registra_archivo_faltante_sin_sumar_bytes()
    -> Result<(), MambaError> {
        let dir = tempdir().map_err(|e| MambaError::Io {
            contexto: "crear tempdir".to_owned(),
            source: e,
        })?;
        let db = Database::abrir_en_memoria()?;
        let repo = ClipRepository::new(db.conexion());

        let f_fav = dir.path().join("clip_fav.mp4");
        let f_old = dir.path().join("clip_old.mp4");
        let f_missing = dir.path().join("clip_missing.mp4");
        std::fs::write(&f_fav, vec![7u8; 40]).map_err(|e| MambaError::Io {
            contexto: "escribir fav".to_owned(),
            source: e,
        })?;
        std::fs::write(&f_old, vec![9u8; 120]).map_err(|e| MambaError::Io {
            contexto: "escribir old".to_owned(),
            source: e,
        })?;

        let id_fav = insertar_clip_prueba(&repo, "FiveM", &f_fav, 999_000, Milliseconds(30_000))?;
        let _ = repo.alternar_favorito(id_fav)?;
        let id_old = insertar_clip_prueba(&repo, "FiveM", &f_old, 999_000, Milliseconds(30_000))?;
        let id_missing =
            insertar_clip_prueba(&repo, "FiveM", &f_missing, 999_000, Milliseconds(30_000))?;
        marcar_antiguo(db.conexion(), id_missing)?;

        let mut cfg = cfg_prueba(dir.path());
        cfg.storage.max_age_days = 1; // Solo el archivo faltante expiró por edad

        let res = ejecutar_auto_prune(db.conexion(), &cfg, dir.path(), false)?;
        assert_eq!(res.pruned_count, 1);
        assert_eq!(res.freed_bytes, 0); // No existía físicamente: NO sumar bytes
        assert_eq!(res.protected_skipped, 0); // El favorito no era candidato por edad/cuota
        assert!(repo.obtener_por_id(id_fav)?.is_some());
        assert!(repo.obtener_por_id(id_old)?.is_some());
        assert!(repo.obtener_por_id(id_missing)?.is_none());
        Ok(())
    }

    #[test]
    fn auto_prune_dry_run_no_muta_y_freed_bytes_es_real() -> Result<(), MambaError> {
        let dir = tempdir().map_err(|e| MambaError::Io {
            contexto: "crear tempdir".to_owned(),
            source: e,
        })?;
        let db = Database::abrir_en_memoria()?;
        let repo = ClipRepository::new(db.conexion());

        let f1 = dir.path().join("a.mp4");
        let f2 = dir.path().join("b.mp4");
        std::fs::write(&f1, vec![1u8; 320]).map_err(|e| MambaError::Io {
            contexto: "escribir a".to_owned(),
            source: e,
        })?;
        std::fs::write(&f2, vec![2u8; 480]).map_err(|e| MambaError::Io {
            contexto: "escribir b".to_owned(),
            source: e,
        })?;
        let id1 = insertar_clip_prueba(&repo, "FiveM", &f1, 10_000, Milliseconds(2_000))?;
        let id2 = insertar_clip_prueba(&repo, "FiveM", &f2, 10_000, Milliseconds(2_000))?;
        marcar_antiguo(db.conexion(), id1)?;
        marcar_antiguo(db.conexion(), id2)?;

        let mut cfg = cfg_prueba(dir.path());
        cfg.storage.max_age_days = 1;

        let estimado = ejecutar_auto_prune(db.conexion(), &cfg, dir.path(), true)?;
        assert_eq!(estimado.pruned_count, 2);
        assert_eq!(estimado.freed_bytes, 800);
        assert!(f1.exists() && f2.exists());
        assert!(repo.obtener_por_id(id1)?.is_some());
        assert!(repo.obtener_por_id(id2)?.is_some());

        let real = ejecutar_auto_prune(db.conexion(), &cfg, dir.path(), false)?;
        assert_eq!(real.pruned_count, 2);
        assert_eq!(real.freed_bytes, 800);
        assert!(!f1.exists() && !f2.exists());
        assert!(repo.obtener_por_id(id1)?.is_none());
        assert!(repo.obtener_por_id(id2)?.is_none());
        Ok(())
    }

    #[test]
    fn auto_prune_fallo_de_borrado_conserva_fila_y_cuenta_failed() -> Result<(), MambaError> {
        let dir = tempdir().map_err(|e| MambaError::Io {
            contexto: "crear tempdir".to_owned(),
            source: e,
        })?;
        let db = Database::abrir_en_memoria()?;
        let repo = ClipRepository::new(db.conexion());

        // Un directorio en lugar de archivo hace fallar `remove_file` con un error real.
        let bloqueada = dir.path().join("clip_bloqueada.mp4");
        std::fs::create_dir(&bloqueada).map_err(|e| MambaError::Io {
            contexto: "crear directorio bloqueante".to_owned(),
            source: e,
        })?;
        let id = insertar_clip_prueba(&repo, "FiveM", &bloqueada, 50, Milliseconds(2_000))?;
        marcar_antiguo(db.conexion(), id)?;

        let mut cfg = cfg_prueba(dir.path());
        cfg.storage.max_age_days = 1;

        let res = ejecutar_auto_prune(db.conexion(), &cfg, dir.path(), false)?;
        assert_eq!(res.pruned_count, 0);
        assert_eq!(res.freed_bytes, 0);
        assert!(repo.obtener_por_id(id)?.is_some());
        Ok(())
    }

    #[test]
    fn auto_prune_protege_favoritos_candidatos_por_edad() -> Result<(), MambaError> {
        let dir = tempdir().map_err(|e| MambaError::Io {
            contexto: "crear tempdir".to_owned(),
            source: e,
        })?;
        let db = Database::abrir_en_memoria()?;
        let repo = ClipRepository::new(db.conexion());
        let f1 = dir.path().join("fav.mp4");
        let f2 = dir.path().join("normal.mp4");
        std::fs::write(&f1, vec![3u8; 100]).map_err(|e| MambaError::Io {
            contexto: "escribir fav".to_owned(),
            source: e,
        })?;
        std::fs::write(&f2, vec![4u8; 200]).map_err(|e| MambaError::Io {
            contexto: "escribir normal".to_owned(),
            source: e,
        })?;
        let id_fav = insertar_clip_prueba(&repo, "FiveM", &f1, 100, Milliseconds(2_000))?;
        let _ = repo.alternar_favorito(id_fav)?;
        let id_normal = insertar_clip_prueba(&repo, "FiveM", &f2, 200, Milliseconds(2_000))?;
        marcar_antiguo(db.conexion(), id_fav)?;
        marcar_antiguo(db.conexion(), id_normal)?;

        let mut cfg = cfg_prueba(dir.path());
        cfg.storage.max_age_days = 1;

        let res = ejecutar_auto_prune(db.conexion(), &cfg, dir.path(), false)?;
        assert_eq!(res.pruned_count, 1);
        assert_eq!(res.freed_bytes, 200);
        assert_eq!(res.protected_skipped, 1);
        assert!(repo.obtener_por_id(id_fav)?.is_some());
        assert!(repo.obtener_por_id(id_normal)?.is_none());
        Ok(())
    }

    #[test]
    fn obtener_detalle_clip_sin_picos_sinteticos_y_con_fixture_real() -> Result<(), MambaError> {
        let dir = tempdir().map_err(|e| MambaError::Io {
            contexto: "crear tempdir".to_owned(),
            source: e,
        })?;
        let db = Database::abrir_en_memoria()?;
        let repo = ClipRepository::new(db.conexion());

        let corrupto = dir.path().join("corrupto.mp4");
        std::fs::write(&corrupto, b"no es un fmp4").map_err(|e| MambaError::Io {
            contexto: "escribir corrupto".to_owned(),
            source: e,
        })?;
        let id_corrupto = insertar_clip_prueba(&repo, "FiveM", &corrupto, 13, Milliseconds(2_000))?;
        let detalle_bad = obtener_detalle_clip(db.conexion(), id_corrupto, 48)?;
        assert!(detalle_bad.file_exists);
        assert!(!detalle_bad.waveforms_available);
        assert!(detalle_bad.audio_tracks.is_empty());
        assert!(detalle_bad.waveforms.is_empty());

        let real = dir.path().join("real.mp4");
        let (size, dur) = crear_fmp4_en_disco(&real, 3, 0)?;
        let id_real = insertar_clip_prueba(&repo, "FiveM", &real, size, dur)?;
        let detalle_ok = obtener_detalle_clip(db.conexion(), id_real, 48)?;
        assert!(detalle_ok.file_exists);
        assert!(detalle_ok.waveforms_available);
        assert_eq!(detalle_ok.audio_tracks.len(), 3);
        assert_eq!(detalle_ok.waveforms.len(), 3);
        assert_eq!(detalle_ok.waveforms[0].peaks.len(), 48);
        Ok(())
    }

    #[test]
    fn exportar_valida_rangos_target_y_no_sobrescribe_en_el_mismo_segundo() -> Result<(), MambaError>
    {
        let dir = tempdir().map_err(|e| MambaError::Io {
            contexto: "crear tempdir".to_owned(),
            source: e,
        })?;
        let db = Database::abrir_en_memoria()?;
        let repo = ClipRepository::new(db.conexion());
        let src = dir.path().join("src.mp4");
        let (size, dur) = crear_fmp4_en_disco(&src, 4, 0)?;
        let id = insertar_clip_prueba(&repo, "FiveM", &src, size, dur)?;
        let cfg = cfg_prueba(dir.path());

        let base = ExportClipParams {
            clip_id: id,
            in_ms: Milliseconds(0),
            out_ms: Milliseconds(2_000),
            mode: ExportMode::Lossless,
            target_mb: None,
            track_gains: Vec::new(),
            copy_clipboard: false,
        };
        assert!(
            exportar_clip_estudio(
                db.conexion(),
                &cfg,
                dir.path(),
                &ExportClipParams {
                    out_ms: Milliseconds(9_000),
                    ..base.clone()
                }
            )
            .is_err()
        );
        for target in [0.0, f64::NAN, f64::INFINITY, 500.0] {
            assert!(
                exportar_clip_estudio(
                    db.conexion(),
                    &cfg,
                    dir.path(),
                    &ExportClipParams {
                        mode: ExportMode::DiscordTarget,
                        target_mb: Some(target),
                        ..base.clone()
                    }
                )
                .is_err()
            );
        }

        let (a, _) = exportar_clip_estudio(db.conexion(), &cfg, dir.path(), &base)?;
        let (b, _) = exportar_clip_estudio(db.conexion(), &cfg, dir.path(), &base)?;
        assert_ne!(a.output_path, b.output_path);
        assert!(Path::new(&a.output_path).exists() && Path::new(&b.output_path).exists());
        assert_eq!(a.size_bytes, tamano_real(Path::new(&a.output_path)));
        Ok(())
    }

    #[test]
    fn exportar_discord_con_input_mayor_al_objetivo_falla_sin_truncar() -> Result<(), MambaError> {
        let dir = tempdir().map_err(|e| MambaError::Io {
            contexto: "crear tempdir".to_owned(),
            source: e,
        })?;
        let db = Database::abrir_en_memoria()?;
        let repo = ClipRepository::new(db.conexion());
        let src = dir.path().join("src.mp4");
        // 12 KB por cuadro => ~1,44 MB para 4 s, por encima del objetivo de 1 MB.
        let (size, dur) = crear_fmp4_en_disco(&src, 4, 12_000)?;
        let id = insertar_clip_prueba(&repo, "FiveM", &src, size, dur)?;
        let cfg = cfg_prueba(dir.path());

        let exports_dir = dir.path().join("Exports");
        let antes: Vec<PathBuf> = std::fs::read_dir(&exports_dir)
            .ok()
            .map(|it| it.flatten().map(|e| e.path()).collect())
            .unwrap_or_default();

        let res = exportar_clip_estudio(
            db.conexion(),
            &cfg,
            dir.path(),
            &ExportClipParams {
                clip_id: id,
                in_ms: Milliseconds(0),
                out_ms: Milliseconds(4_000),
                mode: ExportMode::DiscordTarget,
                target_mb: Some(1.0),
                track_gains: Vec::new(),
                copy_clipboard: false,
            },
        );
        assert!(matches!(res, Err(MambaError::Validacion { campo, .. }) if campo == "target_mb"));
        let despues: Vec<PathBuf> = std::fs::read_dir(&exports_dir)
            .ok()
            .map(|it| it.flatten().map(|e| e.path()).collect())
            .unwrap_or_default();
        assert_eq!(antes.len(), despues.len()); // Sin publicar archivo truncado ni temporales
        Ok(())
    }

    #[test]
    fn exportar_fallo_de_db_revierte_archivo_publicado() -> Result<(), MambaError> {
        let dir = tempdir().map_err(|e| MambaError::Io {
            contexto: "crear tempdir".to_owned(),
            source: e,
        })?;
        let db = Database::abrir_en_memoria()?;
        let repo = ClipRepository::new(db.conexion());
        let src = dir.path().join("src.mp4");
        let (size, dur) = crear_fmp4_en_disco(&src, 3, 0)?;
        let id = insertar_clip_prueba(&repo, "FiveM", &src, size, dur)?;
        let cfg = cfg_prueba(dir.path());

        // Una restricción CHECK artificial sobre `capture_kind` fuerza el fallo de `insertar`.
        db.conexion()
            .execute_batch("CREATE TRIGGER fallo_indexado BEFORE INSERT ON clips BEGIN SELECT RAISE(ABORT, 'indexado bloqueado'); END;")
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("crear trigger de prueba: {e}"),
            })?;
        let antes = repo.listar(100, 0)?.1;
        let res = exportar_clip_estudio(
            db.conexion(),
            &cfg,
            dir.path(),
            &ExportClipParams {
                clip_id: id,
                in_ms: Milliseconds(0),
                out_ms: Milliseconds(2_000),
                mode: ExportMode::Lossless,
                target_mb: None,
                track_gains: Vec::new(),
                copy_clipboard: false,
            },
        );
        assert!(res.is_err());
        assert_eq!(repo.listar(100, 0)?.1, antes);
        let exports_dir = dir.path().join("Exports");
        let restantes: Vec<_> = std::fs::read_dir(&exports_dir)
            .ok()
            .map(|it| it.flatten().collect())
            .unwrap_or_default();
        assert!(restantes.is_empty());
        Ok(())
    }

    #[test]
    fn exportacion_lossless_discord_y_stitcher_funcionan_e2e() -> Result<(), MambaError> {
        let dir = tempdir().map_err(|e| MambaError::Io {
            contexto: "crear tempdir".to_owned(),
            source: e,
        })?;
        let db = Database::abrir_en_memoria()?;
        let repo = ClipRepository::new(db.conexion());
        let p1 = dir.path().join("c1.mp4");
        let p2 = dir.path().join("c2.mp4");
        let (sz1, dur1) = crear_fmp4_en_disco(&p1, 4, 0)?;
        let (sz2, dur2) = crear_fmp4_en_disco(&p2, 2, 0)?;

        let id1 = insertar_clip_prueba(&repo, "FiveM", &p1, sz1, dur1)?;
        let id2 = insertar_clip_prueba(&repo, "FiveM", &p2, sz2, dur2)?;
        let cfg = cfg_prueba(dir.path());

        // 1. Trimmer Lossless (sin assert de latencia: PRB-A4-022 / CAM-A4-025)
        let (lossless, _) = exportar_clip_estudio(
            db.conexion(),
            &cfg,
            dir.path(),
            &ExportClipParams {
                clip_id: id1,
                in_ms: Milliseconds(0),
                out_ms: Milliseconds(2_000),
                mode: ExportMode::Lossless,
                target_mb: None,
                track_gains: Vec::new(),
                copy_clipboard: false,
            },
        )?;
        let bytes_lossless =
            std::fs::read(&lossless.output_path).map_err(|source| MambaError::Io {
                contexto: "leer lossless".to_owned(),
                source,
            })?;
        assert!(inspeccionar_fmp4(&bytes_lossless)?.timestamps_monotonicos());

        // 2. Discord 1-Click 10 MB con Remix muteando Discord (Track 3)
        let (discord, meta_discord) = exportar_clip_estudio(
            db.conexion(),
            &cfg,
            dir.path(),
            &ExportClipParams {
                clip_id: id1,
                in_ms: Milliseconds(0),
                out_ms: Milliseconds(4_000),
                mode: ExportMode::DiscordTarget,
                target_mb: Some(10.0),
                track_gains: vec![TrackRemixGain {
                    track_index: 3,
                    gain_db: Decibels(-96.0),
                    muted: true,
                }],
                copy_clipboard: false,
            },
        )?;
        assert!(discord.audio_remixed);
        assert!(discord.target_video_kbps.is_some());
        assert!(discord.size_bytes <= 10_000_000);
        assert_eq!(meta_discord.capture_kind, "export");
        assert_eq!(meta_discord.size_bytes, discord.size_bytes);
        let padre: Option<i64> = db
            .conexion()
            .query_row(
                "SELECT parent_clip_id FROM clips WHERE id = ?1",
                [discord.output_clip_id],
                |row| row.get(0),
            )
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("consultar parent_clip_id: {e}"),
            })?;
        assert_eq!(padre, Some(id1));

        // 3. Stitcher 2 clips
        let (stitch, meta_stitch) = unir_clips_estudio(
            db.conexion(),
            &cfg,
            dir.path(),
            &StitchClipsParams {
                clip_ids: vec![id1, id2],
                output_title: Some("FiveM Compilado".to_owned()),
                copy_clipboard: false,
            },
        )?;
        assert_eq!(stitch.clips_merged, 2);
        assert!(stitch.duration_ms.raw() >= 5_800);
        assert_eq!(meta_stitch.capture_kind, "stitch");
        assert_eq!(meta_stitch.size_bytes, stitch.size_bytes);
        let padre: Option<i64> = db
            .conexion()
            .query_row(
                "SELECT parent_clip_id FROM clips WHERE id = ?1",
                [stitch.output_clip_id],
                |row| row.get(0),
            )
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("consultar parent_clip_id del stitch: {e}"),
            })?;
        assert_eq!(padre, Some(id1));
        Ok(())
    }

    #[test]
    fn stitch_rechaza_ids_duplicados_mas_de_16_y_clips_incompatibles() -> Result<(), MambaError> {
        let dir = tempdir().map_err(|e| MambaError::Io {
            contexto: "crear tempdir".to_owned(),
            source: e,
        })?;
        let db = Database::abrir_en_memoria()?;
        let repo = ClipRepository::new(db.conexion());
        let p1 = dir.path().join("c1.mp4");
        let p2 = dir.path().join("c2.mp4");
        let (sz1, dur1) = crear_fmp4_en_disco(&p1, 2, 0)?;
        let (sz2, dur2) = crear_fmp4_en_disco(&p2, 2, 0)?;
        let id1 = insertar_clip_prueba(&repo, "FiveM", &p1, sz1, dur1)?;
        let id2 = insertar_clip_prueba(&repo, "FiveM", &p2, sz2, dur2)?;
        let cfg = cfg_prueba(dir.path());

        // Duplicados + exceso de cantidad
        assert!(
            unir_clips_estudio(
                db.conexion(),
                &cfg,
                dir.path(),
                &StitchClipsParams {
                    clip_ids: vec![id1, id1],
                    output_title: None,
                    copy_clipboard: false,
                }
            )
            .is_err()
        );
        assert!(
            unir_clips_estudio(
                db.conexion(),
                &cfg,
                dir.path(),
                &StitchClipsParams {
                    clip_ids: (1..=17i64).collect(),
                    output_title: None,
                    copy_clipboard: false,
                }
            )
            .is_err()
        );

        // Incompatibilidad de resolución
        let incompatible = dir.path().join("otra.mp4");
        let mut buf = Vec::new();
        let cfg_mux =
            Fmp4MuxerConfig::estandar(1280, 720, 30, VideoCodec::H264).con_pistas_audio(vec![
                AudioTrackConfig::estandar(
                    TrackIndex::new(1)?,
                    "Track 1 — Master Mix",
                    AudioCodec::AacLc,
                    BitrateKbps(192),
                ),
            ])?;
        let mut muxer = Fmp4Muxer::nuevo(&mut buf, cfg_mux)?;
        let frame_hns = HNS_PER_SECOND / 30;
        for f in 0..60i64 {
            let pts = Hns(f * frame_hns);
            let idr = f % 60 == 0;
            let mut data = Vec::new();
            if idr {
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
                is_keyframe: idr,
                codec: VideoCodec::H264,
                data,
                codec_private_data: None,
            })?;
        }
        let _ = muxer.finalizar()?;
        std::fs::write(&incompatible, &buf).map_err(|e| MambaError::Io {
            contexto: "escribir incompatible".to_owned(),
            source: e,
        })?;
        let id3 = insertar_clip_prueba(
            &repo,
            "FiveM",
            &incompatible,
            u64::try_from(buf.len()).unwrap_or(0),
            Milliseconds(2_000),
        )?;
        let res = unir_clips_estudio(
            db.conexion(),
            &cfg,
            dir.path(),
            &StitchClipsParams {
                clip_ids: vec![id1, id3],
                output_title: None,
                copy_clipboard: false,
            },
        );
        assert!(matches!(res, Err(MambaError::Validacion { campo, .. }) if campo == "clip_ids"));
        assert!(id2 > 0);
        Ok(())
    }

    #[test]
    fn thumbnail_escape_xml_control_comillas_emojis_y_titulo_largo() {
        let clip = ClipMeta {
            id: 1,
            profile_id: None,
            game_name: "🎮 FiveM <RP> & \"Juego\" 'Beta' \x00\x01 con un título muchísimo más largo de lo normal".to_owned(),
            file_path: String::new(),
            capture_kind: "replay".to_owned(),
            duration_ms: Milliseconds(1_000),
            size_bytes: 1,
            is_favorite: false,
            created_at: String::new(),
            width: 1920,
            height: 1080,
            fps: 60,
            codec: "h264".to_owned(),
            thumbnail_path: None,
            thumbnail_data_url: None,
            bookmark_count: 0,
            audio_tracks_count: 4,
        };
        let svg = construir_svg_thumbnail(&clip);
        assert!(svg.contains("&lt;RP&gt;"));
        assert!(svg.contains("&amp;"));
        assert!(svg.contains("&quot;"));
        assert!(svg.contains("&apos;"));
        assert!(svg.contains("🎮"));
        assert!(!svg.contains('\x00'));
        assert!(!svg.contains('\x01'));
        assert!(svg.contains('…'));
        assert!(svg.contains(token_color("--mamba-fivem")));
        assert!(svg.contains(token_color("--mamba-text-primary")));
        // El título truncado a 24 caracteres + ellipsis no contiene el final del texto original
        assert!(!svg.contains("normal"));
        assert_eq!(
            escapar_xml("a<b>&\"'\x00\n"),
            "a&lt;b&gt;&amp;&quot;&apos;\n"
        );
    }

    #[test]
    fn barrer_thumbnails_huerfanos_elimina_solo_los_sin_fila() -> Result<(), MambaError> {
        let dir = tempdir().map_err(|e| MambaError::Io {
            contexto: "crear tempdir".to_owned(),
            source: e,
        })?;
        let db = Database::abrir_en_memoria()?;
        let repo = ClipRepository::new(db.conexion());
        let src = dir.path().join("c.mp4");
        std::fs::write(&src, b"x").map_err(|e| MambaError::Io {
            contexto: "escribir c".to_owned(),
            source: e,
        })?;
        let id = insertar_clip_prueba(&repo, "FiveM", &src, 1, Milliseconds(1_000))?;
        let t_dir = dir.path().join("cache").join("thumbnails");
        std::fs::create_dir_all(&t_dir).map_err(|e| MambaError::Io {
            contexto: "crear thumbnails".to_owned(),
            source: e,
        })?;
        let vigente = t_dir.join(format!("clip_{id}.svg"));
        let huerfano = t_dir.join("clip_999999.svg");
        std::fs::write(&vigente, "<svg/>").map_err(|e| MambaError::Io {
            contexto: "escribir vigente".to_owned(),
            source: e,
        })?;
        std::fs::write(&huerfano, "<svg/>").map_err(|e| MambaError::Io {
            contexto: "escribir huerfano".to_owned(),
            source: e,
        })?;
        assert_eq!(barrer_thumbnails_huerfanos(dir.path(), db.conexion())?, 1);
        assert!(vigente.exists());
        assert!(!huerfano.exists());
        Ok(())
    }

    #[test]
    fn exportar_clip_de_60s_no_duplica_el_contenido_en_ram() -> Result<(), MambaError> {
        use crate::sys::metrics::ProcessMetricsSampler;

        let dir = tempdir().map_err(|e| MambaError::Io {
            contexto: "crear tempdir".to_owned(),
            source: e,
        })?;
        let db = Database::abrir_en_memoria()?;
        let repo = ClipRepository::new(db.conexion());
        // 60 s a ~8 Mbps -> ~60 MB en disco, muy por encima del presupuesto de 45 MB del daemon.
        let src = dir.path().join("c60.mp4");
        let (size_in, dur) = crear_fmp4_en_disco(&src, 60, 32 * 1024)?;
        assert!(size_in > 55_000_000);
        let id = insertar_clip_prueba(&repo, "FiveM", &src, size_in, dur)?;
        let cfg = cfg_prueba(dir.path());

        let sampler = ProcessMetricsSampler::nuevo();
        let ram_antes_mb = sampler.ram_mb();
        let (res, _) = exportar_clip_estudio(
            db.conexion(),
            &cfg,
            dir.path(),
            &ExportClipParams {
                clip_id: id,
                in_ms: Milliseconds(0),
                out_ms: Milliseconds(60_000),
                mode: ExportMode::Lossless,
                target_mb: None,
                track_gains: Vec::new(),
                copy_clipboard: false,
            },
        )?;
        let ram_despues_mb = sampler.ram_mb();
        let delta_mb = (ram_despues_mb - ram_antes_mb).max(0.0);
        let clip_mb = size_in as f64 / (1024.0 * 1024.0);
        eprintln!(
            "[MEDICIÓN EXPORT 60 s] clip={clip_mb:.1} MB | RAM antes={ram_antes_mb:.1} MB | RAM después={ram_despues_mb:.1} MB | delta={delta_mb:.1} MB"
        );
        assert_eq!(res.duration_ms.raw(), 60_000);
        // Con fs::read del origen + copia de salida el pico superaría 2× el clip (>110 MB).
        assert!(
            delta_mb < clip_mb,
            "la exportación duplicó el clip en RAM: delta={delta_mb:.1} MB vs clip={clip_mb:.1} MB"
        );
        Ok(())
    }
}
