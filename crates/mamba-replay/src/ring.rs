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

use crate::gop::{GopSegment, GopSegmentMeta, ReplayBookmark};
use crate::storage::{DiskRingStorage, RamRingStorage, ReplayRingStorage};

/// Duración mínima permitida del buffer de Instant Replay en segundos (15 s).
pub const MIN_REPLAY_DURATION_SECS: u32 = 15;

/// Duración máxima permitida del buffer de Instant Replay en segundos (15 min = 900 s).
pub const MAX_REPLAY_DURATION_SECS: u32 = 900;

/// Configuración del [`ReplayRingBuffer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayBufferConfig {
    /// Ventana objetivo en segundos (`15..=900`).
    pub duration_secs: u32,
    /// Estrategia de almacenamiento (`Ram` o `Disk`).
    pub storage_mode: ReplayStorageMode,
    /// Carpeta local para modo `Disk` (`%LOCALAPPDATA%\Mamba\cache\replay\`).
    pub disk_cache_dir: Option<PathBuf>,
    /// Prefijo de sesión para aislar archivos temporales `.mgop`.
    pub session_prefix: String,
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
        self.payload_bytes
            .saturating_add(self.video.len() * core::mem::size_of::<EncodedVideoPacket>())
            .saturating_add(self.audio.len() * core::mem::size_of::<EncodedAudioPacket>())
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
pub struct ReplayRingBuffer {
    config: ReplayBufferConfig,
    storage: Box<dyn ReplayRingStorage>,
    current_gop: Option<OpenGopBuilder>,
    next_sequence: u64,
    last_codec_private_data: Option<Vec<u8>>,
    latest_pts: Hns,
    gops_evicted: u64,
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
        if pkt_end > self.latest_pts {
            self.latest_pts = pkt_end;
        }

        if packet.is_keyframe {
            if let Some(open) = self.current_gop.take() {
                let gop = open.sellar();
                self.storage.push_gop(gop)?;
                self.rotar_excedentes()?;
            }
            let seq = self.next_sequence;
            self.next_sequence = self.next_sequence.saturating_add(1);
            let priv_data = packet
                .codec_private_data
                .clone()
                .or_else(|| self.last_codec_private_data.clone());
            self.current_gop = Some(OpenGopBuilder::nuevo(seq, packet, priv_data));
        } else if let Some(open) = &mut self.current_gop {
            open.push_video(packet);
        }

        Ok(())
    }

    /// Ingiere un paquete de audio comprimido (Track 1..=6) dentro del GOP activo.
    pub fn push_audio(&mut self, packet: EncodedAudioPacket) -> Result<(), MambaError> {
        let pkt_end = packet
            .pts
            .checked_add(packet.duration)
            .unwrap_or(packet.pts);
        if pkt_end > self.latest_pts {
            self.latest_pts = pkt_end;
        }
        if let Some(open) = &mut self.current_gop {
            open.push_audio(packet);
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
        }
    }

    /// Genera una fotografía inmutable de los últimos `requested_duration_secs` (o la ventana
    /// completa configurada), alineada limpiamente a Keyframe IDR y con timestamps re-basados a `0`.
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
                detalle: "el buffer de Instant Replay aún no contiene un Keyframe IDR completo para guardar".to_owned(),
            });
        }

        // Aseguramos que el primer GOP comience en Keyframe IDR con codec_private_data vigente
        let first_gop = &gops[0];
        let origin_pts = first_gop.meta.start_pts;
        let end_pts = gops.last().map_or(origin_pts, |g| g.meta.end_pts);
        let total_duration_hns = end_pts.checked_sub(origin_pts).unwrap_or(Hns::ZERO);

        let total_video: usize = gops.iter().map(|g| g.video.len()).sum();
        let total_audio: usize = gops.iter().map(|g| g.audio.len()).sum();
        let mut video = Vec::with_capacity(total_video);
        let mut audio = Vec::with_capacity(total_audio);

        for (gop_idx, gop) in gops.into_iter().enumerate() {
            let fallback_priv = gop
                .video_codec_private_data
                .or_else(|| self.last_codec_private_data.clone());

            for (pkt_idx, mut v) in gop.video.into_iter().enumerate() {
                if gop_idx == 0 && pkt_idx == 0 {
                    v.is_keyframe = true;
                    if v.codec_private_data.is_none() {
                        v.codec_private_data = fallback_priv.clone();
                    }
                }
                v.pts = v.pts.checked_sub(origin_pts).unwrap_or(Hns::ZERO);
                v.dts = v.dts.checked_sub(origin_pts).unwrap_or(Hns::ZERO);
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

    /// Vacía completamente el buffer (memoria y archivos temporales) sin perder la configuración.
    pub fn clear(&mut self) -> Result<(), MambaError> {
        self.current_gop = None;
        self.bookmarks.clear();
        self.storage.clear()
    }

    fn rotar_excedentes(&mut self) -> Result<(), MambaError> {
        let max_window_hns = i64::from(self.config.duration_secs).saturating_mul(HNS_PER_SECOND);

        // Retenemos suficientes GOPs para cubrir al menos `max_window_hns`: solo expulsamos el más
        // antiguo si los GOPs restantes aún cubren la ventana completa (o si excede 1 GOP extra).
        while self.storage.len() > 1 {
            let Some(oldest) = self.storage.oldest_meta() else {
                break;
            };
            let dur_sin_mas_viejo = self
                .storage
                .total_duration_hns()
                .raw()
                .saturating_sub(oldest.duration_hns.raw().max(0));
            if dur_sin_mas_viejo >= max_window_hns {
                if self.storage.pop_oldest()?.is_some() {
                    self.gops_evicted = self.gops_evicted.saturating_add(1);
                }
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
}
