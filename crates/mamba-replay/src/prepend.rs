//! Motor **Prepend Buffer** (escalado sin cortes de Instant Replay → Grabación Completa).
//!
//! Cuando el usuario inicia una grabación completa (`Alt+F9`) con `prepend_on_record` activo
//! mientras Instant Replay está armado:
//! 1. Se captura un [`ReplaySnapshot`] con los últimos `X` segundos re-basados exactamente a `Hns(0)`.
//! 2. [`PrependStreamRebaser`] antepone esos paquetes al inicio de la grabación y re-basa
//!    continuamente los paquetes en vivo (video y las 6 pistas de audio) usando aritmética entera
//!    [`Hns`] (`100 ns`), evitando saltos, duplicaciones o solapamientos tanto si el encoder
//!    mantiene el mismo reloj QPC como si reinicia en `Hns(0)`.

use mamba_common::audio::EncodedAudioPacket;
use mamba_common::constants::HNS_PER_MILLISECOND;
use mamba_common::media::{ChapterBookmark, EncodedVideoPacket};
use mamba_common::types::{Hns, Milliseconds};

use crate::ring::ReplaySnapshot;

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

    /// Construye el [`PrependStreamRebaser`] listo para emitir primero el Replay y luego el flujo en vivo.
    #[must_use]
    pub fn crear_rebaser(
        self,
    ) -> (
        Vec<EncodedVideoPacket>,
        Vec<EncodedAudioPacket>,
        Vec<ChapterBookmark>,
        PrependStreamRebaser,
    ) {
        let snap = self.snapshot;
        let last_video_end = snap
            .video
            .last()
            .and_then(|v| v.pts.checked_add(v.duration))
            .unwrap_or(snap.total_duration_hns);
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
            original_origin_pts: snap.original_origin_pts,
            replay_end_rebased_pts: last_video_end,
            live_video_offset: None,
            live_audio_offset: None,
            last_video_pts,
            last_video_dts,
            last_audio_pts,
        };

        (snap.video, snap.audio, snap.bookmarks, rebaser)
    }
}

/// Re-basador continuo de timestamps [`Hns`] para paquetes en vivo tras anteponer un Replay.
#[derive(Debug, Clone)]
pub struct PrependStreamRebaser {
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

    /// Convierte un timestamp en vivo a un timestamp continuo en milisegundos desde `0`
    /// (usado para los Bookmarks `F7` presionados durante la fase en vivo).
    #[must_use]
    pub fn bookmark_ms_para_tiempo_vivo(&self, live_pts: Hns) -> Milliseconds {
        let rebased = self.calcular_pts_continuo_video(live_pts);
        let ms = u64::try_from(rebased.raw().max(0) / HNS_PER_MILLISECOND).unwrap_or(0);
        Milliseconds(ms)
    }

    /// Re-basa un paquete de video en vivo garantizando monotonía estricta y cero saltos.
    #[must_use]
    pub fn rebase_live_video(&mut self, mut packet: EncodedVideoPacket) -> EncodedVideoPacket {
        let offset = match self.live_video_offset {
            Some(off) => off,
            None => {
                // Si el flujo en vivo continúa el mismo reloj QPC sin reinicio, el offset natural
                // es `-original_origin_pts`; si reinició en 0 (nuevo encoder), empatamos en `replay_end_rebased_pts`.
                let same_clock_pts = packet.pts.checked_sub(self.original_origin_pts);
                let calculated = match same_clock_pts {
                    Some(rel) if rel >= self.replay_end_rebased_pts => {
                        Hns(0i64.saturating_sub(self.original_origin_pts.raw()))
                    }
                    _ => self
                        .replay_end_rebased_pts
                        .checked_sub(packet.pts)
                        .unwrap_or(self.replay_end_rebased_pts),
                };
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
                let same_clock = packet.pts.checked_sub(self.original_origin_pts);
                let calculated = match same_clock {
                    Some(rel) if rel >= self.replay_end_rebased_pts => {
                        Hns(0i64.saturating_sub(self.original_origin_pts.raw()))
                    }
                    _ => self
                        .replay_end_rebased_pts
                        .checked_sub(packet.pts)
                        .unwrap_or(self.replay_end_rebased_pts),
                };
                self.live_audio_offset = Some(calculated);
                calculated
            }
        };

        let idx = usize::from(packet.track.raw().saturating_sub(1));
        let mut new_pts = packet
            .pts
            .checked_add(offset)
            .unwrap_or(self.replay_end_rebased_pts);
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
        if let Some(off) = self.live_video_offset {
            live_pts.checked_add(off).unwrap_or(self.last_video_pts)
        } else {
            self.replay_end_rebased_pts
                .checked_add(live_pts)
                .unwrap_or(self.replay_end_rebased_pts)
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
}
