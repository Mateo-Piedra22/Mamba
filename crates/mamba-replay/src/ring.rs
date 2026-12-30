//! Buffer Circular GOP de Instant Replay (`15 s` a `15 min`) con soporte RAM Ring y Hybrid Disk Ring.
//!
//! Invariantes garantizados:
//! - Todo segmento volcado comienza obligatoriamente en un **Keyframe IDR** válido con
//!   `codec_private_data` (SPS/PPS/VPS/AV1C) propagado incluso tras horas de rotación.
//! - Toda aritmética temporal usa enteros exactos [`Hns`] (`100 ns`), cero drift.
//! - Los Bookmarks (`F7`) se retienen y expiran sincronizados con la ventana del buffer y se
//!   re-basan limpiamente a `0` al volcar un clip o al hacer Prepend.

use std::collections::VecDeque;
use std::path::PathBuf;

use mamba_common::audio::EncodedAudioPacket;
use mamba_common::config::ReplayStorageMode;
use mamba_common::constants::{HNS_PER_MILLISECOND, HNS_PER_SECOND};
use mamba_common::error::MambaError;
use mamba_common::media::{ChapterBookmark, EncodedVideoPacket};
use mamba_common::types::{Hns, Milliseconds};
use tracing::warn;

use crate::gop::{GopSegment, GopSegmentMeta, ReplayBookmark};
use crate::storage::{DiskRingStorage, RamRingStorage, ReplayRingStorage, validar_session_prefix};

/// Duración mínima permitida del buffer de Instant Replay en segundos (15 s).
pub const MIN_REPLAY_DURATION_SECS: u32 = 15;

/// Duración máxima permitida del buffer de Instant Replay en segundos (15 min = 900 s).
pub const MAX_REPLAY_DURATION_SECS: u32 = 900;

/// Presupuesto por defecto de RAM para el ring en memoria (340 MiB).
pub const DEFAULT_MAX_RAM_BYTES: usize = 340 * 1024 * 1024;
/// Presupuesto por defecto de disco para el Hybrid Disk Ring (2 GiB).
pub const DEFAULT_MAX_DISK_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Tope por defecto para materializar un snapshot completo en RAM (256 MiB).
pub const DEFAULT_MAX_DUMP_BYTES: usize = 256 * 1024 * 1024;

/// Configuración del [`ReplayRingBuffer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayBufferConfig {
    /// Ventana objetivo en segundos (`15..=900`).
    pub duration_secs: u32,
    /// Estrategia de almacenamiento (`Ram` o `Disk`).
    pub storage_mode: ReplayStorageMode,
    /// Carpeta local para modo `Disk` (`%LOCALAPPDATA%\Mamba\cache\replay\`).
    pub disk_cache_dir: Option<PathBuf>,
    /// Prefijo de sesión para aislar archivos temporales `.mgop` (`[A-Za-z0-9_-]`).
    pub session_prefix: String,
    /// Presupuesto máximo de bytes en RAM antes de evictar GOPs antiguos.
    pub max_ram_bytes: usize,
    /// Presupuesto máximo de bytes en disco antes de evictar GOPs antiguos.
    pub max_disk_bytes: u64,
    /// Tope máximo de bytes que un snapshot puede materializar en RAM.
    pub max_dump_bytes: usize,
}

impl ReplayBufferConfig {
    /// Crea una configuración en modo RAM Ring (`0` escrituras SSD).
    #[must_use]
    pub fn ram(duration_secs: u32) -> Self {
        Self {
            duration_secs,
            storage_mode: ReplayStorageMode::Ram,
            disk_cache_dir: None,
            session_prefix: format!("mamba_ram_{}", std::process::id()),
            max_ram_bytes: DEFAULT_MAX_RAM_BYTES,
            max_disk_bytes: DEFAULT_MAX_DISK_BYTES,
            max_dump_bytes: DEFAULT_MAX_DUMP_BYTES,
        }
    }

    /// Crea una configuración en modo Hybrid Disk Ring sobre `cache_dir`.
    #[must_use]
    pub fn disk(duration_secs: u32, cache_dir: PathBuf, session_prefix: impl Into<String>) -> Self {
        Self {
            duration_secs,
            storage_mode: ReplayStorageMode::Disk,
            disk_cache_dir: Some(cache_dir),
            session_prefix: session_prefix.into(),
            max_ram_bytes: DEFAULT_MAX_RAM_BYTES,
            max_disk_bytes: DEFAULT_MAX_DISK_BYTES,
            max_dump_bytes: DEFAULT_MAX_DUMP_BYTES,
        }
    }

    /// Valida duración y parámetros del modo seleccionado.
    pub fn validar(&self) -> Result<(), MambaError> {
        if !(MIN_REPLAY_DURATION_SECS..=MAX_REPLAY_DURATION_SECS).contains(&self.duration_secs) {
            return Err(MambaError::Validacion {
                campo: "replay.duration_secs".to_owned(),
                detalle: format!(
                    "la duración del buffer de Instant Replay debe estar entre {MIN_REPLAY_DURATION_SECS} y {MAX_REPLAY_DURATION_SECS} segundos, recibida {}",
                    self.duration_secs
                ),
            });
        }
        if self.storage_mode == ReplayStorageMode::Disk && self.disk_cache_dir.is_none() {
            return Err(MambaError::Validacion {
                campo: "replay.disk_cache_dir".to_owned(),
                detalle: "el modo Hybrid Disk Ring requiere una carpeta local de caché".to_owned(),
            });
        }
        validar_session_prefix(&self.session_prefix)?;
        if self.max_ram_bytes == 0 || self.max_disk_bytes == 0 || self.max_dump_bytes == 0 {
            return Err(MambaError::Validacion {
                campo: "replay.budget".to_owned(),
                detalle: "los presupuestos de bytes de Replay deben ser mayores a cero".to_owned(),
            });
        }
        Ok(())
    }
}

/// Métricas en vivo del buffer de Instant Replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReplayStats {
    /// Cantidad de segmentos GOP cerrados retenidos.
    pub gops_stored: usize,
    /// Segundos actualmente disponibles en el buffer.
    pub fill_secs: u32,
    /// Duración exacta disponible en milisegundos.
    pub fill_ms: Milliseconds,
    /// Memoria RAM usada por el ring buffer en bytes.
    pub ram_bytes: usize,
    /// Bytes usados en disco (0 en modo RAM Ring).
    pub disk_bytes: u64,
    /// Cantidad total de escrituras a disco efectuadas (0 en modo RAM Ring).
    pub disk_writes: u64,
    /// Cantidad total de GOPs rotados/expulsados desde el inicio.
    pub gops_evicted: u64,
    /// Cantidad de marcadores activos dentro de la ventana.
    pub bookmarks_in_window: usize,
    /// Paquetes descartados por llegar sin un GOP abierto o tras un fallo de storage.
    pub discarded_packets: u64,
}

/// Fotografía inmutable lista para volcar a `.mp4` sin recodificar o anteponer (Prepend).
///
/// Todos los timestamps de [`video`](Self::video), [`audio`](Self::audio) y
/// [`bookmarks`](Self::bookmarks) ya están re-basados exactamente desde [`Hns::ZERO`].
#[derive(Debug, Clone)]
pub struct ReplaySnapshot {
    /// Timestamp original (antes de re-basar) del Keyframe IDR inicial del snapshot.
    pub original_origin_pts: Hns,
    /// Timestamp original (antes de re-basar) de fin del último cuadro del snapshot.
    pub original_end_pts: Hns,
    /// Duración total exacta del snapshot en [`Hns`].
    pub total_duration_hns: Hns,
    /// Paquetes de video comprimidos ordenados comenzando en Keyframe IDR con `pts = Hns(0)`.
    pub video: Vec<EncodedVideoPacket>,
    /// Paquetes de audio multi-pista sincronizados re-basados con el mismo `original_origin_pts`.
    pub audio: Vec<EncodedAudioPacket>,
    /// Marcadores (`F7`) comprendidos en la ventana re-basados desde `0 ms`.
    pub bookmarks: Vec<ChapterBookmark>,
}

struct OpenGopBuilder {
    sequence: u64,
    start_pts: Hns,
    end_pts: Hns,
    video_codec_private_data: Option<Vec<u8>>,
    video: Vec<EncodedVideoPacket>,
    audio: Vec<EncodedAudioPacket>,
    payload_bytes: usize,
}

impl OpenGopBuilder {
    fn nuevo(
        sequence: u64,
        first_keyframe: EncodedVideoPacket,
        priv_data: Option<Vec<u8>>,
    ) -> Self {
        let start_pts = first_keyframe.pts;
        let end_pts = first_keyframe
            .pts
            .checked_add(first_keyframe.duration)
            .unwrap_or(first_keyframe.pts);
        let payload_bytes = first_keyframe.data.len();
        Self {
            sequence,
            start_pts,
            end_pts,
            video_codec_private_data: priv_data,
            video: vec![first_keyframe],
            audio: Vec::new(),
            payload_bytes,
        }
    }

    fn push_video(&mut self, pkt: EncodedVideoPacket) {
        let pkt_end = pkt.pts.checked_add(pkt.duration).unwrap_or(pkt.pts);
        if pkt_end > self.end_pts {
            self.end_pts = pkt_end;
        }
        self.payload_bytes = self.payload_bytes.saturating_add(pkt.data.len());
        self.video.push(pkt);
    }

    fn push_audio(&mut self, pkt: EncodedAudioPacket) {
        let pkt_end = pkt.pts.checked_add(pkt.duration).unwrap_or(pkt.pts);
        if pkt_end > self.end_pts {
            self.end_pts = pkt_end;
        }
        self.payload_bytes = self.payload_bytes.saturating_add(pkt.data.len());
        self.audio.push(pkt);
    }

    fn ram_bytes(&self) -> usize {
        core::mem::size_of::<Self>()
            .saturating_add(self.payload_bytes)
            .saturating_add(self.video.len() * core::mem::size_of::<EncodedVideoPacket>())
            .saturating_add(self.audio.len() * core::mem::size_of::<EncodedAudioPacket>())
            .saturating_add(
                self.video_codec_private_data
                    .as_ref()
                    .map_or(0, Vec::capacity),
            )
    }

    /// Reconstruye un GOP abierto a partir de un segmento ya sellado (para no perder el GOP
    /// activo si el almacenamiento falla al intentar persistirlo).
    fn desde_segmento(segmento: GopSegment) -> Self {
        Self {
            sequence: segmento.meta.sequence,
            start_pts: segmento.meta.start_pts,
            end_pts: segmento.meta.end_pts,
            video_codec_private_data: segmento.video_codec_private_data,
            video: segmento.video,
            audio: segmento.audio,
            payload_bytes: segmento.meta.payload_bytes,
        }
    }

    fn sellar(self) -> GopSegment {
        let duration_hns = self
            .end_pts
            .checked_sub(self.start_pts)
            .unwrap_or(Hns::ZERO);
        GopSegment {
            meta: GopSegmentMeta {
                sequence: self.sequence,
                start_pts: self.start_pts,
                end_pts: self.end_pts,
                duration_hns,
                video_packets: self.video.len(),
                audio_packets: self.audio.len(),
                payload_bytes: self.payload_bytes,
            },
            video_codec_private_data: self.video_codec_private_data,
            video: self.video,
            audio: self.audio,
        }
    }
}

/// Motor principal del GOP Circular Ring Buffer de Instant Replay.
///
/// Modelo de concurrencia: el buffer es de **propiedad única** (todas las operaciones requieren
/// `&mut self`) y el daemon lo protege en su Composition Root; el almacenamiento Disk desacopla
/// la E/S en su propio hilo, por lo que el hilo de captura sólo paga serialización/encolado y
/// nunca bloqueos de disco. No se expone `Sync` deliberadamente para evitar accesos concurrentes
/// no coordinados sobre `current_gop`.
pub struct ReplayRingBuffer {
    config: ReplayBufferConfig,
    storage: Box<dyn ReplayRingStorage>,
    current_gop: Option<OpenGopBuilder>,
    next_sequence: u64,
    last_codec_private_data: Option<Vec<u8>>,
    latest_pts: Hns,
    gops_evicted: u64,
    discarded_packets: u64,
    bookmarks: VecDeque<ReplayBookmark>,
    next_bookmark_id: u64,
}

impl ReplayRingBuffer {
    /// Construye un buffer circular seleccionando automáticamente la estrategia RAM o Disco.
    pub fn nuevo(config: ReplayBufferConfig) -> Result<Self, MambaError> {
        config.validar()?;
        let storage: Box<dyn ReplayRingStorage> = match config.storage_mode {
            ReplayStorageMode::Ram => Box::new(RamRingStorage::nuevo()),
            ReplayStorageMode::Disk => {
                let dir = config
                    .disk_cache_dir
                    .clone()
                    .ok_or_else(|| MambaError::Validacion {
                        campo: "replay.disk_cache_dir".to_owned(),
                        detalle: "falta carpeta local de caché para Hybrid Disk Ring".to_owned(),
                    })?;
                Box::new(DiskRingStorage::nuevo(dir, config.session_prefix.clone())?)
            }
        };
        Ok(Self::con_estrategia(config, storage))
    }

    /// Construye el buffer inyectando explícitamente una estrategia [`ReplayRingStorage`] (útil en tests).
    #[must_use]
    pub fn con_estrategia(config: ReplayBufferConfig, storage: Box<dyn ReplayRingStorage>) -> Self {
        Self {
            config,
            storage,
            current_gop: None,
            next_sequence: 1,
            last_codec_private_data: None,
            latest_pts: Hns::ZERO,
            gops_evicted: 0,
            discarded_packets: 0,
            bookmarks: VecDeque::new(),
            next_bookmark_id: 1,
        }
    }

    /// Devuelve la configuración vigente del buffer.
    #[must_use]
    pub const fn config(&self) -> &ReplayBufferConfig {
        &self.config
    }

    /// Actualiza la duración objetivo en segundos (`15..=900`) y recorta inmediatamente si sobra.
    pub fn actualizar_duracion_secs(&mut self, duration_secs: u32) -> Result<(), MambaError> {
        if !(MIN_REPLAY_DURATION_SECS..=MAX_REPLAY_DURATION_SECS).contains(&duration_secs) {
            return Err(MambaError::Validacion {
                campo: "replay.duration_secs".to_owned(),
                detalle: format!(
                    "duración fuera de rango ({MIN_REPLAY_DURATION_SECS}..={MAX_REPLAY_DURATION_SECS} s)"
                ),
            });
        }
        self.config.duration_secs = duration_secs;
        self.rotar_excedentes()?;
        Ok(())
    }

    /// Ingiere un paquete de video comprimido alineando los cortes de segmento a Keyframes IDR.
    ///
    /// Los paquetes P/B previos al primer Keyframe IDR se descartan limpiamente porque no son
    /// decodificables de forma independiente.
    pub fn push_video(&mut self, mut packet: EncodedVideoPacket) -> Result<(), MambaError> {
        if let Some(priv_data) = &packet.codec_private_data
            && !priv_data.is_empty()
        {
            self.last_codec_private_data = Some(priv_data.clone());
        } else if packet.is_keyframe && self.last_codec_private_data.is_some() {
            packet.codec_private_data = self.last_codec_private_data.clone();
        }

        let pkt_end = packet
            .pts
            .checked_add(packet.duration)
            .unwrap_or(packet.pts);

        if packet.is_keyframe {
            if let Some(open) = self.current_gop.take() {
                let gop = open.sellar();
                if let Err(err) = self.storage.push_gop(&gop) {
                    // Conservamos el GOP abierto para seguir aceptando P-frames y reintentar en
                    // el próximo keyframe; nunca se descarta el GOP completo por un error de E/S.
                    self.current_gop = Some(OpenGopBuilder::desde_segmento(gop));
                    return Err(err);
                }
            }
            let seq = self.next_sequence;
            self.next_sequence = self.next_sequence.saturating_add(1);
            let priv_data = packet
                .codec_private_data
                .clone()
                .or_else(|| self.last_codec_private_data.clone());
            self.current_gop = Some(OpenGopBuilder::nuevo(seq, packet, priv_data));
            if pkt_end > self.latest_pts {
                self.latest_pts = pkt_end;
            }
            self.rotar_excedentes()?;
        } else if let Some(open) = &mut self.current_gop {
            open.push_video(packet);
            if pkt_end > self.latest_pts {
                self.latest_pts = pkt_end;
            }
        } else {
            self.discarded_packets = self.discarded_packets.saturating_add(1);
        }

        Ok(())
    }

    /// Ingiere un paquete de audio comprimido (Track 1..=6) dentro del GOP activo.
    pub fn push_audio(&mut self, packet: EncodedAudioPacket) -> Result<(), MambaError> {
        let pkt_end = packet
            .pts
            .checked_add(packet.duration)
            .unwrap_or(packet.pts);
        if let Some(open) = &mut self.current_gop {
            open.push_audio(packet);
            if pkt_end > self.latest_pts {
                self.latest_pts = pkt_end;
            }
        } else {
            // Audio previo al primer keyframe (no decodificable): se descarta y no mueve el reloj.
            self.discarded_packets = self.discarded_packets.saturating_add(1);
        }
        Ok(())
    }

    /// Inserta un marcador (Bookmark `F7`) en el instante actual del buffer circular.
    pub fn add_bookmark(&mut self, label: Option<String>) -> ReplayBookmark {
        let id = self.next_bookmark_id;
        self.next_bookmark_id = self.next_bookmark_id.saturating_add(1);
        let etiqueta = label
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("Marcador #{id}"));

        let bookmark = ReplayBookmark {
            id,
            pts: self.latest_pts,
            label: etiqueta,
        };
        self.bookmarks.push_back(bookmark.clone());
        bookmark
    }

    /// Devuelve el timestamp más reciente observado por el buffer circular.
    #[must_use]
    pub const fn latest_pts(&self) -> Hns {
        self.latest_pts
    }

    /// Devuelve estadísticas en vivo (llenado, RAM, disco, escrituras y bookmarks activos).
    #[must_use]
    pub fn stats(&self) -> ReplayStats {
        if let Err(err) = self.storage.flush() {
            warn!(error = %err, "No se pudo sincronizar el almacenamiento de Replay al consultar stats");
        }
        let open_dur = self
            .current_gop
            .as_ref()
            .and_then(|g| g.end_pts.checked_sub(g.start_pts))
            .map_or(0, Hns::raw)
            .max(0);
        let total_hns = self
            .storage
            .total_duration_hns()
            .raw()
            .max(0)
            .saturating_add(open_dur);
        let fill_ms_u64 = u64::try_from(total_hns / HNS_PER_MILLISECOND).unwrap_or(0);
        let fill_secs = u32::try_from(fill_ms_u64 / 1_000).unwrap_or(u32::MAX);
        let open_ram = self
            .current_gop
            .as_ref()
            .map_or(0, OpenGopBuilder::ram_bytes);

        ReplayStats {
            gops_stored: self.storage.len(),
            fill_secs,
            fill_ms: Milliseconds(fill_ms_u64),
            ram_bytes: self.storage.ram_bytes().saturating_add(open_ram),
            disk_bytes: self.storage.disk_bytes(),
            disk_writes: self.storage.disk_writes_count(),
            gops_evicted: self.gops_evicted,
            bookmarks_in_window: self.bookmarks.len(),
            discarded_packets: self.discarded_packets,
        }
    }

    /// Genera una fotografía inmutable de los últimos `requested_duration_secs` (o la ventana
    /// completa configurada), alineada limpiamente a Keyframe IDR y con timestamps re-basados a `0`.
    ///
    /// El snapshot se acota a `config.max_dump_bytes` (descartando GOPs completos más antiguos
    /// antes de clonarlos en RAM). Para clips extensos preferí [`Self::dump_stream`], que recorre
    /// los GOPs de a uno sin materializar el snapshot completo.
    pub fn snapshot_for_dump(
        &self,
        requested_duration_secs: Option<u32>,
    ) -> Result<ReplaySnapshot, MambaError> {
        let window_secs = requested_duration_secs
            .unwrap_or(self.config.duration_secs)
            .clamp(1, self.config.duration_secs);
        let window_hns = i64::from(window_secs).saturating_mul(HNS_PER_SECOND);
        let min_start_pts = Hns(self.latest_pts.raw().saturating_sub(window_hns));

        let mut gops = self.storage.read_gops_since(min_start_pts)?;

        if let Some(open) = &self.current_gop
            && open.end_pts >= min_start_pts
        {
            let duration_hns = open
                .end_pts
                .checked_sub(open.start_pts)
                .unwrap_or(Hns::ZERO);
            gops.push(GopSegment {
                meta: GopSegmentMeta {
                    sequence: open.sequence,
                    start_pts: open.start_pts,
                    end_pts: open.end_pts,
                    duration_hns,
                    video_packets: open.video.len(),
                    audio_packets: open.audio.len(),
                    payload_bytes: open.payload_bytes,
                },
                video_codec_private_data: open.video_codec_private_data.clone(),
                video: open.video.clone(),
                audio: open.audio.clone(),
            });
        }

        if gops.is_empty() {
            return Err(MambaError::Replay {
                detalle:
                    "el buffer de Instant Replay aún no contiene un Keyframe IDR completo para guardar"
                        .to_owned(),
            });
        }

        // Acotamos el snapshot a `max_dump_bytes` descartando GOPs completos antiguos.
        let mut bytes_gops = gops
            .iter()
            .map(GopSegment::ram_bytes)
            .fold(0usize, usize::saturating_add);
        while gops.len() > 1 && bytes_gops > self.config.max_dump_bytes {
            let removed = gops.remove(0);
            bytes_gops = bytes_gops.saturating_sub(removed.ram_bytes());
        }
        if bytes_gops > self.config.max_dump_bytes {
            return Err(MambaError::Replay {
                detalle: format!(
                    "el snapshot de Replay requiere {bytes_gops} bytes y excede el tope configurado de {} bytes",
                    self.config.max_dump_bytes
                ),
            });
        }

        // El primer GOP debe comenzar en un Keyframe IDR genuino; nunca forzamos `is_keyframe`.
        let Some(first_pkt) = gops[0].video.first() else {
            return Err(MambaError::Replay {
                detalle: "el primer segmento GOP no contiene paquetes de video".to_owned(),
            });
        };
        if !first_pkt.is_keyframe {
            return Err(MambaError::Replay {
                detalle: "el primer segmento GOP no comienza en un Keyframe IDR".to_owned(),
            });
        }
        let origin_pts = if first_pkt.dts < first_pkt.pts {
            first_pkt.dts
        } else {
            first_pkt.pts
        };
        let end_pts = gops.last().map_or(origin_pts, |g| g.meta.end_pts);
        let total_duration_hns = end_pts
            .checked_sub(origin_pts)
            .unwrap_or(Hns::ZERO)
            .raw()
            .max(0);
        let total_duration_hns = Hns(total_duration_hns);

        let total_video: usize = gops.iter().map(|g| g.video.len()).sum();
        let total_audio: usize = gops.iter().map(|g| g.audio.len()).sum();
        let mut video = Vec::with_capacity(total_video);
        let mut audio = Vec::with_capacity(total_audio);

        for (gop_idx, gop) in gops.into_iter().enumerate() {
            let fallback_priv = gop
                .video_codec_private_data
                .or_else(|| self.last_codec_private_data.clone());

            for (pkt_idx, mut v) in gop.video.into_iter().enumerate() {
                if gop_idx == 0 && pkt_idx == 0 && v.codec_private_data.is_none() {
                    v.codec_private_data = fallback_priv.clone();
                }
                v.pts = Hns(v
                    .pts
                    .checked_sub(origin_pts)
                    .unwrap_or(Hns::ZERO)
                    .raw()
                    .max(0));
                v.dts = Hns(v
                    .dts
                    .checked_sub(origin_pts)
                    .unwrap_or(Hns::ZERO)
                    .raw()
                    .max(0));
                video.push(v);
            }

            for mut a in gop.audio {
                if a.pts < origin_pts {
                    continue;
                }
                a.pts = a.pts.checked_sub(origin_pts).unwrap_or(Hns::ZERO);
                audio.push(a);
            }
        }

        audio.sort_by_key(|a| (a.pts.raw(), a.track.raw()));

        let mut chapters = Vec::new();
        for bm in &self.bookmarks {
            if bm.pts >= origin_pts && bm.pts <= end_pts {
                let rel_hns = bm.pts.checked_sub(origin_pts).unwrap_or(Hns::ZERO);
                let rel_ms = u64::try_from(rel_hns.to_millis_i64().max(0)).unwrap_or(0);
                chapters.push(ChapterBookmark {
                    timestamp_hns: rel_hns,
                    timestamp_ms: Milliseconds(rel_ms),
                    label: bm.label.clone(),
                });
            }
        }

        Ok(ReplaySnapshot {
            original_origin_pts: origin_pts,
            original_end_pts: end_pts,
            total_duration_hns,
            video,
            audio,
            bookmarks: chapters,
        })
    }

    /// Recorre en **streaming** los GOPs de la ventana solicitada (sin materializar un
    /// [`ReplaySnapshot`] completo en RAM) entregando cada GOP ya re-basado al origen del primer
    /// Keyframe IDR. Devuelve el origen absoluto utilizado para el re-base.
    pub fn dump_stream(
        &self,
        requested_duration_secs: Option<u32>,
        visit: &mut dyn FnMut(GopSegment) -> Result<(), MambaError>,
    ) -> Result<Hns, MambaError> {
        let window_secs = requested_duration_secs
            .unwrap_or(self.config.duration_secs)
            .clamp(1, self.config.duration_secs);
        let window_hns = i64::from(window_secs).saturating_mul(HNS_PER_SECOND);
        let min_start_pts = Hns(self.latest_pts.raw().saturating_sub(window_hns));

        let mut origen: Option<Hns> = None;
        let mut bytes_acumulados = 0usize;
        let mut visitados = 0usize;

        {
            let mut visitar = |mut gop: GopSegment| -> Result<(), MambaError> {
                if gop.video.is_empty() || !gop.video[0].is_keyframe {
                    return Err(MambaError::Replay {
                        detalle: "el buffer contiene un GOP sin Keyframe IDR inicial".to_owned(),
                    });
                }
                let origin = match origen {
                    Some(actual) => actual,
                    None => {
                        let first = &gop.video[0];
                        let nuevo = if first.dts < first.pts {
                            first.dts
                        } else {
                            first.pts
                        };
                        origen = Some(nuevo);
                        nuevo
                    }
                };
                bytes_acumulados = bytes_acumulados.saturating_add(gop.ram_bytes());
                if bytes_acumulados > self.config.max_dump_bytes {
                    return Err(MambaError::Replay {
                        detalle: format!(
                            "el volcado streaming de Replay supera el tope de {} bytes",
                            self.config.max_dump_bytes
                        ),
                    });
                }
                rebasar_gop(&mut gop, origin, self.last_codec_private_data.as_ref());
                visitados = visitados.saturating_add(1);
                visit(gop)
            };

            self.storage
                .for_each_gop_since(min_start_pts, &mut visitar)?;

            if let Some(open) = &self.current_gop
                && open.end_pts >= min_start_pts
            {
                let duration_hns = open
                    .end_pts
                    .checked_sub(open.start_pts)
                    .unwrap_or(Hns::ZERO);
                let gop = GopSegment {
                    meta: GopSegmentMeta {
                        sequence: open.sequence,
                        start_pts: open.start_pts,
                        end_pts: open.end_pts,
                        duration_hns,
                        video_packets: open.video.len(),
                        audio_packets: open.audio.len(),
                        payload_bytes: open.payload_bytes,
                    },
                    video_codec_private_data: open.video_codec_private_data.clone(),
                    video: open.video.clone(),
                    audio: open.audio.clone(),
                };
                visitar(gop)?;
            }
        }

        if visitados == 0 {
            return Err(MambaError::Replay {
                detalle: "el buffer de Instant Replay no contiene GOPs completos en la ventana"
                    .to_owned(),
            });
        }
        Ok(origen.unwrap_or(Hns::ZERO))
    }

    /// Vacía completamente el buffer (memoria y archivos temporales) sin perder la configuración,
    /// reiniciando el reloj y la secuencia para que el próximo snapshot arranque limpio en `0`.
    pub fn clear(&mut self) -> Result<(), MambaError> {
        self.current_gop = None;
        self.next_sequence = 1;
        self.last_codec_private_data = None;
        self.latest_pts = Hns::ZERO;
        self.gops_evicted = 0;
        self.discarded_packets = 0;
        self.bookmarks.clear();
        self.next_bookmark_id = 1;
        self.storage.clear()
    }

    fn rotar_excedentes(&mut self) -> Result<(), MambaError> {
        let max_window_hns = i64::from(self.config.duration_secs).saturating_mul(HNS_PER_SECOND);
        let (presupuesto_bytes, es_ram) = match self.config.storage_mode {
            ReplayStorageMode::Ram => (
                u64::try_from(self.config.max_ram_bytes).unwrap_or(u64::MAX),
                true,
            ),
            ReplayStorageMode::Disk => (self.config.max_disk_bytes, false),
        };

        // Retenemos suficientes GOPs para cubrir al menos `max_window_hns`, y además respetamos
        // estrictamente los presupuestos de bytes configurados (RAM o disco).
        while self.storage.len() > 1 {
            let Some(oldest) = self.storage.oldest_meta() else {
                break;
            };
            let dur_sin_mas_viejo = self
                .storage
                .total_duration_hns()
                .raw()
                .saturating_sub(oldest.duration_hns.raw().max(0));
            let bytes_actuales = if es_ram {
                let open_bytes = self
                    .current_gop
                    .as_ref()
                    .map_or(0, OpenGopBuilder::ram_bytes);
                u64::try_from(self.storage.ram_bytes().saturating_add(open_bytes))
                    .unwrap_or(u64::MAX)
            } else {
                self.storage.disk_bytes()
            };
            let excede_presupuesto = bytes_actuales > presupuesto_bytes;
            if dur_sin_mas_viejo < max_window_hns && !excede_presupuesto {
                break;
            }
            if self.storage.pop_oldest()?.is_some() {
                self.gops_evicted = self.gops_evicted.saturating_add(1);
            } else {
                break;
            }
        }

        // Expiramos bookmarks que ya quedaron anteriores al GOP más antiguo disponible
        let min_retained_pts = self
            .storage
            .oldest_meta()
            .map(|m| m.start_pts)
            .or_else(|| self.current_gop.as_ref().map(|g| g.start_pts));

        if let Some(min_pts) = min_retained_pts {
            while let Some(front) = self.bookmarks.front() {
                if front.pts < min_pts {
                    self.bookmarks.pop_front();
                } else {
                    break;
                }
            }
        }

        Ok(())
    }
}

/// Re-basa un segmento GOP completo a `origin` (asegurando timestamps no negativos y audio
/// recortado al inicio del video) sin tocar el flag `is_keyframe`.
fn rebasar_gop(gop: &mut GopSegment, origin: Hns, fallback_priv: Option<&Vec<u8>>) {
    let fallback = gop
        .video_codec_private_data
        .clone()
        .or_else(|| fallback_priv.cloned());
    for (idx, v) in gop.video.iter_mut().enumerate() {
        if idx == 0 && v.codec_private_data.is_none() {
            v.codec_private_data = fallback.clone();
        }
        v.pts = Hns(v.pts.checked_sub(origin).unwrap_or(Hns::ZERO).raw().max(0));
        v.dts = Hns(v.dts.checked_sub(origin).unwrap_or(Hns::ZERO).raw().max(0));
    }
    gop.audio.retain(|a| a.pts >= origin);
    for a in &mut gop.audio {
        a.pts = Hns(a.pts.checked_sub(origin).unwrap_or(Hns::ZERO).raw().max(0));
    }
    gop.audio.sort_by_key(|a| (a.pts.raw(), a.track.raw()));
    gop.meta.start_pts = Hns(gop
        .meta
        .start_pts
        .checked_sub(origin)
        .unwrap_or(Hns::ZERO)
        .raw()
        .max(0));
    gop.meta.end_pts = Hns(gop
        .meta
        .end_pts
        .checked_sub(origin)
        .unwrap_or(Hns::ZERO)
        .raw()
        .max(0));
}

#[cfg(test)]
mod tests {
    use super::*;
    use mamba_common::audio::AudioCodec;
    use mamba_common::config::VideoCodec;
    use mamba_common::types::TrackIndex;

    fn crear_video_pkt(
        idx: u64,
        fps: u32,
        gop_frames: u64,
        payload_size: usize,
    ) -> EncodedVideoPacket {
        let dur = Hns(HNS_PER_SECOND / i64::from(fps));
        let pts = Hns(i64::try_from(idx).unwrap_or(0) * dur.raw());
        let is_keyframe = idx.is_multiple_of(gop_frames);
        EncodedVideoPacket {
            pts,
            dts: pts,
            duration: dur,
            is_keyframe,
            codec: VideoCodec::H264,
            data: vec![if is_keyframe { 0x65 } else { 0x41 }; payload_size],
            codec_private_data: if idx == 0 {
                Some(vec![0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x1E])
            } else {
                None
            },
        }
    }

    fn crear_audio_pkt(track: u8, idx: u64) -> Result<EncodedAudioPacket, MambaError> {
        let dur = Hns(213_333); // ~21.33 ms (1024 samples @ 48 kHz)
        let pts = Hns(i64::try_from(idx).unwrap_or(0) * dur.raw());
        Ok(EncodedAudioPacket {
            track: TrackIndex::new(track)?,
            pts,
            duration: dur,
            codec: AudioCodec::AacLc,
            data: vec![0xAA; 128],
            codec_private_data: None,
        })
    }

    #[test]
    fn ram_ring_buffer_cero_escrituras_disco_y_preserva_headers_tras_rotacion()
    -> Result<(), MambaError> {
        let mut ring = ReplayRingBuffer::nuevo(ReplayBufferConfig::ram(15))?;

        // Alimentamos 40 segundos a 30 fps (GOP de 1 s = 30 frames) → rota ~25 GOPs
        for frame in 0..(40 * 30) {
            ring.push_video(crear_video_pkt(frame, 30, 30, 2048))?;
            if frame == 32 * 30 {
                ring.add_bookmark(Some("Clutch FiveM".to_owned()));
            }
        }
        ring.push_audio(crear_audio_pkt(1, 1500)?)?;

        let stats = ring.stats();
        assert_eq!(stats.disk_writes, 0);
        assert_eq!(stats.disk_bytes, 0);
        assert!(stats.gops_evicted >= 20);
        assert!(stats.fill_secs >= 15);
        assert_eq!(stats.bookmarks_in_window, 1);

        let snap = ring.snapshot_for_dump(Some(15))?;
        assert!(!snap.video.is_empty());
        assert!(snap.video[0].is_keyframe);
        assert_eq!(snap.video[0].pts, Hns::ZERO);
        assert!(snap.video[0].codec_private_data.is_some());
        assert_eq!(snap.bookmarks.len(), 1);
        assert_eq!(snap.bookmarks[0].label, "Clutch FiveM");
        Ok(())
    }

    #[test]
    fn disk_ring_buffer_mantiene_ram_minima_y_limpia_archivos_al_rotar_y_en_drop()
    -> Result<(), MambaError> {
        let cache_dir =
            std::env::temp_dir().join(format!("mamba_replay_disk_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cache_dir);

        {
            let cfg = ReplayBufferConfig::disk(15, cache_dir.clone(), "test_disk_ring");
            let mut ring = ReplayRingBuffer::nuevo(cfg)?;

            // Alimentamos 35 s de GOPs de 1 s con paquetes de 16 KB (~480 KB/s)
            for frame in 0..(35 * 30) {
                ring.push_video(crear_video_pkt(frame, 30, 30, 16_384))?;
            }

            let stats = ring.stats();
            assert!(stats.disk_writes >= 34);
            assert!(stats.gops_evicted >= 18);
            // La huella en RAM de DiskRingStorage debe ser ínfima (< 2 MB, muy debajo del límite de 30 MB)
            assert!(
                stats.ram_bytes < 2 * 1024 * 1024,
                "RAM en modo Disk Ring excesiva: {} bytes",
                stats.ram_bytes
            );

            // Cantidad real de archivos .mgop en disco coincide exactamente con gops_stored (cero fugas)
            let archivos_en_disco = std::fs::read_dir(&cache_dir)
                .map_err(|source| MambaError::Io {
                    contexto: "leer cache_dir".to_owned(),
                    source,
                })?
                .flatten()
                .filter(|e| {
                    e.path()
                        .extension()
                        .and_then(|x| x.to_str())
                        .is_some_and(|x| x == "mgop")
                })
                .count();
            assert_eq!(archivos_en_disco, stats.gops_stored);

            let snap = ring.snapshot_for_dump(Some(15))?;
            assert!(snap.video[0].is_keyframe);
            assert_eq!(snap.video[0].pts, Hns::ZERO);
        }

        // Al salir de scope (Drop), todos los .mgop temporales deben haberse eliminado
        let remanentes = std::fs::read_dir(&cache_dir)
            .map_err(|source| MambaError::Io {
                contexto: "verificar limpieza post-drop".to_owned(),
                source,
            })?
            .count();
        assert_eq!(
            remanentes, 0,
            "Quedaron archivos temporales .mgop sin limpiar"
        );

        let _ = std::fs::remove_dir_all(&cache_dir);
        Ok(())
    }

    struct StorageConFalla {
        inner: RamRingStorage,
        fallar: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl ReplayRingStorage for StorageConFalla {
        fn push_gop(&mut self, gop: &GopSegment) -> Result<(), MambaError> {
            if self.fallar.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(MambaError::Replay {
                    detalle: "fallo simulado de storage".to_owned(),
                });
            }
            self.inner.push_gop(gop)
        }
        fn pop_oldest(&mut self) -> Result<Option<GopSegmentMeta>, MambaError> {
            self.inner.pop_oldest()
        }
        fn len(&self) -> usize {
            self.inner.len()
        }
        fn oldest_meta(&self) -> Option<&GopSegmentMeta> {
            self.inner.oldest_meta()
        }
        fn newest_meta(&self) -> Option<&GopSegmentMeta> {
            self.inner.newest_meta()
        }
        fn total_duration_hns(&self) -> Hns {
            self.inner.total_duration_hns()
        }
        fn ram_bytes(&self) -> usize {
            self.inner.ram_bytes()
        }
        fn disk_bytes(&self) -> u64 {
            0
        }
        fn disk_writes_count(&self) -> u64 {
            0
        }
        fn read_gops_since(&self, min_start_pts: Hns) -> Result<Vec<GopSegment>, MambaError> {
            self.inner.read_gops_since(min_start_pts)
        }
        fn read_all_gops(&self) -> Result<Vec<GopSegment>, MambaError> {
            self.inner.read_all_gops()
        }
        fn clear(&mut self) -> Result<(), MambaError> {
            self.inner.clear()
        }
    }

    #[test]
    fn clear_reinicia_pts_secuencia_y_contadores() -> Result<(), MambaError> {
        let mut ring = ReplayRingBuffer::nuevo(ReplayBufferConfig::ram(15))?;
        for frame in 0..(40 * 30) {
            ring.push_video(crear_video_pkt(frame, 30, 30, 512))?;
        }
        ring.add_bookmark(Some("marca".to_owned()));
        ring.push_audio(crear_audio_pkt(1, 10)?)?;
        ring.clear()?;
        let stats = ring.stats();
        assert_eq!(stats.gops_stored, 0);
        assert_eq!(stats.gops_evicted, 0);
        assert_eq!(stats.ram_bytes, 0);
        assert_eq!(stats.bookmarks_in_window, 0);
        assert_eq!(ring.latest_pts(), Hns::ZERO);
        assert!(ring.snapshot_for_dump(Some(15)).is_err());

        // Tras clear, el primer keyframe vuelve a abrir un GOP limpio desde PTS 0.
        ring.push_video(crear_video_pkt(0, 30, 30, 256))?;
        let snap = ring.snapshot_for_dump(Some(15))?;
        assert_eq!(snap.video[0].pts, Hns::ZERO);
        assert!(snap.video[0].is_keyframe);
        Ok(())
    }

    #[test]
    fn fallo_de_push_gop_conserva_el_gop_abierto_y_no_descarta_p_frames() -> Result<(), MambaError>
    {
        let fallar = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let storage = StorageConFalla {
            inner: RamRingStorage::nuevo(),
            fallar: std::sync::Arc::clone(&fallar),
        };
        let mut ring =
            ReplayRingBuffer::con_estrategia(ReplayBufferConfig::ram(15), Box::new(storage));
        ring.push_video(crear_video_pkt(0, 30, 30, 128))?;
        ring.push_video(crear_video_pkt(1, 30, 30, 128))?;
        fallar.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(ring.push_video(crear_video_pkt(30, 30, 30, 128)).is_err());
        // El P-frame posterior al fallo entra en el GOP restaurado, no se descarta.
        ring.push_video(crear_video_pkt(31, 30, 30, 128))?;
        assert_eq!(ring.stats().discarded_packets, 0);
        fallar.store(false, std::sync::atomic::Ordering::Relaxed);
        ring.push_video(crear_video_pkt(60, 30, 30, 128))?;
        let snap = ring.snapshot_for_dump(Some(15))?;
        assert!(snap.video[0].is_keyframe);
        assert!(snap.video.iter().any(|v| v.pts.raw() > 0));
        Ok(())
    }

    #[test]
    fn presupuesto_de_bytes_evicta_gops_aunque_sobre_duracion() -> Result<(), MambaError> {
        let mut cfg = ReplayBufferConfig::ram(15);
        cfg.max_ram_bytes = 10_000;
        cfg.validar()?;
        let mut ring = ReplayRingBuffer::nuevo(cfg)?;
        for frame in 0..(10 * 30) {
            ring.push_video(crear_video_pkt(frame, 30, 30, 4096))?;
        }
        let stats = ring.stats();
        assert!(
            stats.gops_stored <= 2,
            "gops retenidos: {}",
            stats.gops_stored
        );
        assert!(stats.gops_evicted >= 5);
        Ok(())
    }

    #[test]
    fn dump_stream_recorre_gops_rebasados_sin_snapshot() -> Result<(), MambaError> {
        let mut ring = ReplayRingBuffer::nuevo(ReplayBufferConfig::ram(15))?;
        for frame in 0..(35 * 30) {
            ring.push_video(crear_video_pkt(frame, 30, 30, 512))?;
            if frame.is_multiple_of(15) {
                ring.push_audio(crear_audio_pkt(1, frame / 15)?)?;
            }
        }
        let mut gops = 0usize;
        let mut primer_video_pts: Option<Hns> = None;
        let origin = ring.dump_stream(Some(15), &mut |gop| {
            gops += 1;
            if primer_video_pts.is_none() {
                primer_video_pts = gop.video.first().map(|v| v.pts);
            }
            assert!(!gop.video.is_empty());
            assert!(gop.video[0].is_keyframe);
            for a in &gop.audio {
                assert!(a.pts.raw() >= 0);
            }
            Ok(())
        })?;
        assert!(gops >= 1);
        assert_eq!(primer_video_pts, Some(Hns::ZERO));
        assert!(origin.raw() >= 0);
        Ok(())
    }

    #[test]
    fn disk_ring_omite_mgop_corrupto_y_valida_prefijo() -> Result<(), MambaError> {
        let dir = std::env::temp_dir().join(format!("mamba_replay_corrupt_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(validar_session_prefix("../escape").is_err());
        let cfg_bad = ReplayBufferConfig::disk(15, dir.clone(), "../escape");
        assert!(cfg_bad.validar().is_err());
        assert!(ReplayRingBuffer::nuevo(cfg_bad).is_err());

        let cfg = ReplayBufferConfig::disk(15, dir.clone(), "prefijo_ok");
        let mut ring = ReplayRingBuffer::nuevo(cfg)?;
        for frame in 0..90 {
            ring.push_video(crear_video_pkt(frame, 30, 30, 256))?;
        }
        let _ = ring.stats();
        let mut corrupto = None;
        if let Ok(lectura) = std::fs::read_dir(&dir) {
            for entry in lectura.flatten() {
                if entry.path().extension().and_then(|e| e.to_str()) == Some("mgop") {
                    corrupto = Some(entry.path());
                    break;
                }
            }
        }
        let Some(ruta_corrupta) = corrupto else {
            return Err(MambaError::Replay {
                detalle: "no se generó ningún .mgop para el test".to_owned(),
            });
        };
        std::fs::write(&ruta_corrupta, b"basura que no es un GOP").map_err(|source| {
            MambaError::Io {
                contexto: "corromper .mgop de prueba".to_owned(),
                source,
            }
        })?;
        // El snapshot sigue funcionando porque el .mgop corrupto se omite con log.
        let snap = ring.snapshot_for_dump(Some(15))?;
        assert!(snap.video[0].is_keyframe);
        drop(ring);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
