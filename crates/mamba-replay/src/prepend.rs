//! Motor **Prepend Buffer** (escalado sin cortes de Instant Replay → Grabación Completa).
//!
//! Cuando el usuario inicia una grabación completa (`Alt+F9`) con `prepend_on_record` activo
//! mientras Instant Replay está armado:
//! 1. Se captura un [`ReplaySnapshot`] con los últimos `X` segundos re-basados exactamente a `Hns(0)`.
//! 2. [`PrependStreamRebaser`] antepone esos paquetes al inicio de la grabación y re-basa
//!    continuamente los paquetes en vivo (video y las 6 pistas de audio) usando aritmética entera
//!    [`Hns`] (`100 ns`), evitando saltos, duplicaciones o solapamientos tanto si el encoder
//!    mantiene el mismo reloj QPC como si reinicia en `Hns(0)`.
//!
//! El modo de reloj puede fijarse explícitamente con [`PrependClockMode`]; el modo `Detectar`
//! mantiene la heurística conservadora para integraciones existentes.

use mamba_common::audio::EncodedAudioPacket;
use mamba_common::constants::HNS_PER_MILLISECOND;
use mamba_common::media::{ChapterBookmark, EncodedVideoPacket};
use mamba_common::types::{Hns, Milliseconds};

use crate::ring::ReplaySnapshot;

/// Modo explícito de continuidad de reloj para el flujo en vivo tras anteponer el Replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PrependClockMode {
    /// Heurística conservadora: si el flujo en vivo parece continuar el mismo reloj QPC que el
    /// Replay usa offset `-origin`; si no, empata en `replay_end` asumiendo reinicio en `0`.
    #[default]
    Detectar,
    /// El flujo en vivo continúa exactamente el mismo reloj QPC que el Replay (`offset = -origin`).
    Continuo,
    /// El flujo en vivo reinicia su PTS en `0` al iniciar la grabación (empata en `replay_end`).
    Reiniciado,
}

/// Paquete unificado del flujo a escribir en el muxer (Replay + en vivo) en orden cronológico.
#[derive(Debug, Clone)]
pub enum PrependPacket {
    /// Paquete de video comprimido.
    Video(EncodedVideoPacket),
    /// Paquete de audio comprimido (Track 1..=6).
    Audio(EncodedAudioPacket),
}

impl PrependPacket {
    /// Timestamp de presentación (`PTS`) en [`Hns`] para ordenar el flujo intercalado.
    #[must_use]
    pub const fn pts(&self) -> Hns {
        match self {
            Self::Video(pkt) => pkt.pts,
            Self::Audio(pkt) => pkt.pts,
        }
    }
}

/// Plan inmutable de anteposición generado desde un [`ReplaySnapshot`] para iniciar grabación.
#[derive(Debug, Clone)]
pub struct PrependPlan {
    /// Snapshot ya re-basado a `Hns(0)` que se escribirá antes de los paquetes en vivo.
    pub snapshot: ReplaySnapshot,
}

impl PrependPlan {
    /// Crea un plan de Prepend a partir de un [`ReplaySnapshot`] válido.
    #[must_use]
    pub const fn desde_snapshot(snapshot: ReplaySnapshot) -> Self {
        Self { snapshot }
    }

    /// Duración total antepuesta en milisegundos.
    #[must_use]
    pub fn prepended_duration_ms(&self) -> Milliseconds {
        let ms =
            u64::try_from(self.snapshot.total_duration_hns.to_millis_i64().max(0)).unwrap_or(0);
        Milliseconds(ms)
    }

    /// Construye el [`PrependStreamRebaser`] en modo `Detectar` listo para emitir el Replay y el
    /// flujo en vivo (API compatible histórica).
    #[must_use]
    pub fn crear_rebaser(
        self,
    ) -> (
        Vec<EncodedVideoPacket>,
        Vec<EncodedAudioPacket>,
        Vec<ChapterBookmark>,
        PrependStreamRebaser,
    ) {
        self.crear_rebaser_con_modo(PrependClockMode::Detectar)
    }

    /// Construye el [`PrependStreamRebaser`] con un [`PrependClockMode`] explícito.
    #[must_use]
    pub fn crear_rebaser_con_modo(
        self,
        modo: PrependClockMode,
    ) -> (
        Vec<EncodedVideoPacket>,
        Vec<EncodedAudioPacket>,
        Vec<ChapterBookmark>,
        PrependStreamRebaser,
    ) {
        let snap = self.snapshot;
        let mut replay_end = snap.total_duration_hns;
        if let Some(video_end) = snap
            .video
            .last()
            .and_then(|v| v.pts.checked_add(v.duration))
            && video_end > replay_end
        {
            replay_end = video_end;
        }
        let audio_end = snap
            .audio
            .iter()
            .filter_map(|a| a.pts.checked_add(a.duration))
            .fold(None::<Hns>, |acc, end| match acc {
                Some(actual) if actual >= end => Some(actual),
                _ => Some(end),
            });
        if let Some(audio_end) = audio_end
            && audio_end > replay_end
        {
            replay_end = audio_end;
        }
        let last_video_pts = snap.video.last().map_or(Hns(-1), |v| v.pts);
        let last_video_dts = snap.video.last().map_or(Hns(-1), |v| v.dts);

        let mut last_audio_pts = [Hns(-1); 6];
        for a in &snap.audio {
            let idx = usize::from(a.track.raw().saturating_sub(1));
            if idx < 6 && a.pts > last_audio_pts[idx] {
                last_audio_pts[idx] = a.pts;
            }
        }

        let rebaser = PrependStreamRebaser {
            modo,
            original_origin_pts: snap.original_origin_pts,
            replay_end_rebased_pts: replay_end,
            live_video_offset: None,
            live_audio_offset: None,
            last_video_pts,
            last_video_dts,
            last_audio_pts,
        };

        (snap.video, snap.audio, snap.bookmarks, rebaser)
    }

    /// Devuelve el flujo de Replay intercalado por PTS (video antes que audio en empate) junto
    /// con los bookmarks y el rebaser en modo `Detectar`.
    #[must_use]
    pub fn crear_flujo(
        self,
    ) -> (
        Vec<PrependPacket>,
        Vec<ChapterBookmark>,
        PrependStreamRebaser,
    ) {
        self.crear_flujo_con_modo(PrependClockMode::Detectar)
    }

    /// Devuelve el flujo de Replay intercalado por PTS con un modo de reloj explícito.
    #[must_use]
    pub fn crear_flujo_con_modo(
        self,
        modo: PrependClockMode,
    ) -> (
        Vec<PrependPacket>,
        Vec<ChapterBookmark>,
        PrependStreamRebaser,
    ) {
        let (video, audio, bookmarks, rebaser) = self.crear_rebaser_con_modo(modo);
        let mut flujo = Vec::with_capacity(video.len().saturating_add(audio.len()));
        let mut video_iter = video.into_iter().peekable();
        let mut audio_iter = audio.into_iter().peekable();
        loop {
            let tomar_video = match (video_iter.peek(), audio_iter.peek()) {
                (Some(v), Some(a)) => v.pts <= a.pts,
                (Some(_), None) => true,
                _ => false,
            };
            if tomar_video {
                if let Some(pkt) = video_iter.next() {
                    flujo.push(PrependPacket::Video(pkt));
                }
            } else if let Some(pkt) = audio_iter.next() {
                flujo.push(PrependPacket::Audio(pkt));
            } else {
                break;
            }
        }
        (flujo, bookmarks, rebaser)
    }
}

/// Re-basador continuo de timestamps [`Hns`] para paquetes en vivo tras anteponer un Replay.
#[derive(Debug, Clone)]
pub struct PrependStreamRebaser {
    modo: PrependClockMode,
    original_origin_pts: Hns,
    replay_end_rebased_pts: Hns,
    live_video_offset: Option<Hns>,
    live_audio_offset: Option<Hns>,
    last_video_pts: Hns,
    last_video_dts: Hns,
    last_audio_pts: [Hns; 6],
}

impl PrependStreamRebaser {
    /// Devuelve la duración antepuesta en unidades [`Hns`] (`0` si no hubo Prepend).
    #[must_use]
    pub const fn replay_end_pts(&self) -> Hns {
        self.replay_end_rebased_pts
    }

    /// Devuelve el modo de reloj configurado en este rebaser.
    #[must_use]
    pub const fn modo(&self) -> PrependClockMode {
        self.modo
    }

    /// Convierte un timestamp en vivo a un timestamp continuo en milisegundos desde `0`
    /// (usado para los Bookmarks `F7` presionados durante la fase en vivo).
    #[must_use]
    pub fn bookmark_ms_para_tiempo_vivo(&self, live_pts: Hns) -> Milliseconds {
        let rebased = self.calcular_pts_continuo_video(live_pts);
        let ms = u64::try_from(rebased.raw().max(0) / HNS_PER_MILLISECOND).unwrap_or(0);
        Milliseconds(ms)
    }

    fn calcular_offset(&self, live_pts: Hns) -> Hns {
        match self.modo {
            PrependClockMode::Continuo => Hns(0i64.saturating_sub(self.original_origin_pts.raw())),
            PrependClockMode::Reiniciado => self
                .replay_end_rebased_pts
                .checked_sub(live_pts)
                .unwrap_or(self.replay_end_rebased_pts),
            PrependClockMode::Detectar => match live_pts.checked_sub(self.original_origin_pts) {
                Some(rel) if rel >= self.replay_end_rebased_pts => {
                    Hns(0i64.saturating_sub(self.original_origin_pts.raw()))
                }
                _ => self
                    .replay_end_rebased_pts
                    .checked_sub(live_pts)
                    .unwrap_or(Hns::ZERO),
            },
        }
    }

    /// Re-basa un paquete de video en vivo garantizando monotonía estricta y cero saltos.
    #[must_use]
    pub fn rebase_live_video(&mut self, mut packet: EncodedVideoPacket) -> EncodedVideoPacket {
        let offset = match self.live_video_offset.or(self.live_audio_offset) {
            Some(off) => off,
            None => {
                let calculated = self.calcular_offset(packet.pts);
                self.live_video_offset = Some(calculated);
                if self.live_audio_offset.is_none() {
                    self.live_audio_offset = Some(calculated);
                }
                calculated
            }
        };

        let mut new_pts = packet
            .pts
            .checked_add(offset)
            .unwrap_or(self.replay_end_rebased_pts);
        let mut new_dts = packet.dts.checked_add(offset).unwrap_or(new_pts);

        if new_pts.raw() < 0 {
            new_pts = Hns::ZERO;
        }
        if new_dts.raw() < 0 {
            new_dts = Hns::ZERO;
        }
        if new_dts <= self.last_video_dts {
            new_dts = Hns(self.last_video_dts.raw().saturating_add(1));
        }
        if new_pts < new_dts {
            new_pts = new_dts;
        }

        self.last_video_pts = new_pts;
        self.last_video_dts = new_dts;

        packet.pts = new_pts;
        packet.dts = new_dts;
        packet
    }

    /// Re-basa un paquete de audio en vivo (Tracks 1..=6) alineado exactamente al mismo reloj base.
    #[must_use]
    pub fn rebase_live_audio(&mut self, mut packet: EncodedAudioPacket) -> EncodedAudioPacket {
        let offset = match self.live_audio_offset.or(self.live_video_offset) {
            Some(off) => off,
            None => {
                let calculated = self.calcular_offset(packet.pts);
                self.live_audio_offset = Some(calculated);
                calculated
            }
        };

        let idx = usize::from(packet.track.raw().saturating_sub(1));
        let mut new_pts = packet
            .pts
            .checked_add(offset)
            .unwrap_or(self.replay_end_rebased_pts);
        if new_pts.raw() < 0 {
            new_pts = Hns::ZERO;
        }
        if idx < 6 {
            if new_pts <= self.last_audio_pts[idx] {
                let step = packet.duration.raw().max(1);
                new_pts = Hns(self.last_audio_pts[idx].raw().saturating_add(step));
            }
            self.last_audio_pts[idx] = new_pts;
        }
        packet.pts = new_pts;
        packet
    }

    fn calcular_pts_continuo_video(&self, live_pts: Hns) -> Hns {
        if let Some(off) = self.live_video_offset.or(self.live_audio_offset) {
            let rebased = live_pts.checked_add(off).unwrap_or(self.last_video_pts);
            Hns(rebased.raw().max(0))
        } else {
            match self.modo {
                PrependClockMode::Continuo => {
                    let off = Hns(0i64.saturating_sub(self.original_origin_pts.raw()));
                    let rebased = live_pts.checked_add(off).unwrap_or(Hns::ZERO);
                    Hns(rebased.raw().max(0))
                }
                PrependClockMode::Reiniciado | PrependClockMode::Detectar => self
                    .replay_end_rebased_pts
                    .checked_add(live_pts)
                    .unwrap_or(self.replay_end_rebased_pts),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ring::{ReplayBufferConfig, ReplayRingBuffer};
    use mamba_common::audio::AudioCodec;
    use mamba_common::config::VideoCodec;
    use mamba_common::constants::HNS_PER_SECOND;
    use mamba_common::error::MambaError;
    use mamba_common::types::TrackIndex;

    #[test]
    fn prepend_rebasado_a_cero_sin_saltos_con_reloj_reiniciado_y_continuo() -> Result<(), MambaError>
    {
        let mut ring = ReplayRingBuffer::nuevo(ReplayBufferConfig::ram(15))?;
        let fps = 60u32;
        let frame_dur = Hns(HNS_PER_SECOND / i64::from(fps));

        // Simulamos 25 segundos corriendo en Replay (el buffer retiene los últimos ~15 s)
        for idx in 0..(25 * 60u64) {
            let pts = Hns(i64::try_from(idx).unwrap_or(0) * frame_dur.raw());
            ring.push_video(EncodedVideoPacket {
                pts,
                dts: pts,
                duration: frame_dur,
                is_keyframe: idx % 60 == 0,
                codec: VideoCodec::H264,
                data: vec![0x65; 64],
                codec_private_data: if idx == 0 { Some(vec![1, 2, 3]) } else { None },
            })?;
        }

        let snap = ring.snapshot_for_dump(Some(15))?;
        let expected_handoff = snap.total_duration_hns;
        let (mut all_video, _audio, _bms, mut rebaser) =
            PrependPlan::desde_snapshot(snap).crear_rebaser();

        assert_eq!(all_video[0].pts, Hns::ZERO);
        assert!(all_video[0].is_keyframe);

        // Simulamos 3 segundos en vivo con un encoder nuevo que arranca en PTS = 0
        for live_idx in 0..(3 * 60u64) {
            let live_pts = Hns(i64::try_from(live_idx).unwrap_or(0) * frame_dur.raw());
            let pkt = EncodedVideoPacket {
                pts: live_pts,
                dts: live_pts,
                duration: frame_dur,
                is_keyframe: live_idx % 60 == 0,
                codec: VideoCodec::H264,
                data: vec![0x41; 64],
                codec_private_data: None,
            };
            all_video.push(rebaser.rebase_live_video(pkt));
        }

        // Verificamos transición exacta sin saltos ni retrocesos
        for pair in all_video.windows(2) {
            let delta = pair[1].pts.raw() - pair[0].pts.raw();
            assert!(
                delta > 0 && delta <= frame_dur.raw() + 2,
                "Salto o retroceso de timestamp detectado: {} -> {} (delta {delta})",
                pair[0].pts.raw(),
                pair[1].pts.raw()
            );
        }

        // Audio en vivo también continúa desde `expected_handoff` sin retroceder
        let audio_live = rebaser.rebase_live_audio(EncodedAudioPacket {
            track: TrackIndex::MASTER,
            pts: Hns::ZERO,
            duration: Hns(213_333),
            codec: AudioCodec::AacLc,
            data: vec![0xBB; 32],
            codec_private_data: None,
        });
        assert!(audio_live.pts >= expected_handoff);
        Ok(())
    }

    fn snap_minimo(origin: i64, duracion: i64) -> Result<ReplaySnapshot, MambaError> {
        let frame_dur = Hns(HNS_PER_SECOND / 60);
        Ok(ReplaySnapshot {
            original_origin_pts: Hns(origin),
            original_end_pts: Hns(origin.saturating_add(duracion)),
            total_duration_hns: Hns(duracion),
            video: vec![
                EncodedVideoPacket {
                    pts: Hns(0),
                    dts: Hns(0),
                    duration: frame_dur,
                    is_keyframe: true,
                    codec: VideoCodec::H264,
                    data: vec![0x65; 8],
                    codec_private_data: Some(vec![1, 2, 3]),
                },
                EncodedVideoPacket {
                    pts: Hns(frame_dur.raw()),
                    dts: Hns(frame_dur.raw()),
                    duration: frame_dur,
                    is_keyframe: false,
                    codec: VideoCodec::H264,
                    data: vec![0x41; 8],
                    codec_private_data: None,
                },
            ],
            audio: vec![
                EncodedAudioPacket {
                    track: TrackIndex::MASTER,
                    pts: Hns(0),
                    duration: Hns(213_333),
                    codec: AudioCodec::AacLc,
                    data: vec![0xAA; 8],
                    codec_private_data: None,
                },
                EncodedAudioPacket {
                    track: TrackIndex::new(2)?,
                    pts: Hns(0),
                    duration: Hns(213_333),
                    codec: AudioCodec::AacLc,
                    data: vec![0xAB; 8],
                    codec_private_data: None,
                },
            ],
            bookmarks: Vec::new(),
        })
    }

    #[test]
    fn modos_explicitos_continuo_reiniciado_y_flujo_intercalado() -> Result<(), MambaError> {
        let snap = snap_minimo(10_000_000, 5_000_000)?;
        let (video_cont, _, _, mut reb_cont) = PrependPlan::desde_snapshot(snap.clone())
            .crear_rebaser_con_modo(PrependClockMode::Continuo);
        assert!(!video_cont.is_empty());
        // Mismo reloj QPC: un paquete en vivo en origin+duracion+1s debe caer en duracion+1s.
        let live_pts = Hns(10_000_000 + 5_000_000 + HNS_PER_SECOND);
        let pkt = EncodedVideoPacket {
            pts: live_pts,
            dts: live_pts,
            duration: Hns(HNS_PER_SECOND / 60),
            is_keyframe: true,
            codec: VideoCodec::H264,
            data: vec![0x65; 8],
            codec_private_data: None,
        };
        let reb = reb_cont.rebase_live_video(pkt);
        assert_eq!(reb.pts, Hns(5_000_000 + HNS_PER_SECOND));
        assert_eq!(reb_cont.modo(), PrependClockMode::Continuo);

        let (_, _, _, mut reb_reiniciado) = PrependPlan::desde_snapshot(snap.clone())
            .crear_rebaser_con_modo(PrependClockMode::Reiniciado);
        let pkt_reinicio = EncodedVideoPacket {
            pts: Hns::ZERO,
            dts: Hns::ZERO,
            duration: Hns(HNS_PER_SECOND / 60),
            is_keyframe: true,
            codec: VideoCodec::H264,
            data: vec![0x65; 8],
            codec_private_data: None,
        };
        let reb2 = reb_reiniciado.rebase_live_video(pkt_reinicio);
        assert_eq!(reb2.pts, Hns(5_000_000));

        // Flujo intercalado: video y audio ordenados por PTS, video primero en empate.
        let (flujo, _bms, _rebaser) = PrependPlan::desde_snapshot(snap).crear_flujo();
        assert_eq!(flujo.len(), 4);
        assert!(matches!(flujo[0], PrependPacket::Video(_)));
        for pair in flujo.windows(2) {
            assert!(pair[0].pts() <= pair[1].pts());
        }
        Ok(())
    }

    #[test]
    fn snapshot_vacio_y_pts_negativos_no_generan_dts_negativos() -> Result<(), MambaError> {
        let snap = ReplaySnapshot {
            original_origin_pts: Hns::ZERO,
            original_end_pts: Hns::ZERO,
            total_duration_hns: Hns::ZERO,
            video: Vec::new(),
            audio: Vec::new(),
            bookmarks: Vec::new(),
        };
        let (_, _, _, mut rebaser) =
            PrependPlan::desde_snapshot(snap).crear_rebaser_con_modo(PrependClockMode::Continuo);
        let pkt = EncodedVideoPacket {
            pts: Hns(-1_000),
            dts: Hns(-2_000),
            duration: Hns(HNS_PER_SECOND / 60),
            is_keyframe: true,
            codec: VideoCodec::H264,
            data: vec![0x65; 8],
            codec_private_data: None,
        };
        let reb = rebaser.rebase_live_video(pkt);
        assert!(reb.pts.raw() >= 0);
        assert!(reb.dts.raw() >= 0);
        assert!(reb.pts >= reb.dts);
        Ok(())
    }
}
