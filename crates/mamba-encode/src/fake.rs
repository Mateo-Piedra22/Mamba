//! Adaptadores *Fake* deterministas para probar `mamba-encode` en CI sin GPU física.

use mamba_common::config::VideoCodec;
use mamba_common::error::MambaError;
use mamba_common::media::{
    EncodedVideoPacket, EncoderInfo, GpuSurfaceLease, GpuVendor, VideoEncodingConfig,
};
use mamba_common::types::Hns;

use crate::{EncoderDetector, VideoEncoder};

/// Codificador sintético que emite bitstreams Annex-B/OBU válidos respetando el intervalo GOP.
pub struct FakeVideoEncoder {
    cfg: VideoEncodingConfig,
    info: EncoderInfo,
    frame_counter: u64,
    force_next_keyframe: bool,
}

impl FakeVideoEncoder {
    /// Crea un codificador *Fake* validando la configuración de video.
    pub fn nuevo(cfg: VideoEncodingConfig) -> Result<Self, MambaError> {
        cfg.validar()?;
        let info = EncoderInfo {
            vendor: GpuVendor::Fake,
            name: format!("Mamba Fake {:?} Encoder", cfg.codec),
            codec: cfg.codec,
            supports_hardware: false,
            adapter_luid: None,
        };
        Ok(Self {
            cfg,
            info,
            frame_counter: 0,
            force_next_keyframe: false,
        })
    }
}

impl VideoEncoder for FakeVideoEncoder {
    type Surface = ();

    fn info(&self) -> &EncoderInfo {
        &self.info
    }

    fn encode(
        &mut self,
        _surface: &Self::Surface,
        pts: Hns,
        duration: Hns,
    ) -> Result<Vec<EncodedVideoPacket>, MambaError> {
        let gop = u64::from(self.cfg.gop_frame_count().max(1));
        let is_keyframe = self.force_next_keyframe || self.frame_counter.is_multiple_of(gop);
        self.force_next_keyframe = false;
        let idx = u32::try_from(self.frame_counter).unwrap_or(u32::MAX);
        let data = generar_paquete_sintetico(self.cfg.codec, is_keyframe, idx);
        self.frame_counter = self.frame_counter.saturating_add(1);

        Ok(vec![EncodedVideoPacket {
            pts,
            dts: pts,
            duration,
            is_keyframe,
            codec: self.cfg.codec,
            data,
            codec_private_data: None,
        }])
    }

    fn encode_con_lease(
        &mut self,
        _surface: &Self::Surface,
        lease: GpuSurfaceLease,
        pts: Hns,
        duration: Hns,
    ) -> Result<Vec<EncodedVideoPacket>, MambaError> {
        drop(lease);
        self.encode(&(), pts, duration)
    }

    fn force_keyframe(&mut self) -> Result<(), MambaError> {
        self.force_next_keyframe = true;
        Ok(())
    }

    fn drain(&mut self) -> Result<Vec<EncodedVideoPacket>, MambaError> {
        Ok(Vec::new())
    }
}

/// Detector *Fake* de encoders para pruebas deterministas sin Media Foundation.
#[derive(Debug, Default)]
pub struct FakeEncoderDetector;

impl EncoderDetector for FakeEncoderDetector {
    fn detectar_encoders_hardware(&self) -> Result<Vec<EncoderInfo>, MambaError> {
        Ok(vec![
            EncoderInfo {
                vendor: GpuVendor::NvidiaNvenc,
                name: "NVIDIA H.264 Encoder MFT (Simulado)".to_owned(),
                codec: VideoCodec::H264,
                supports_hardware: true,
                adapter_luid: Some(0x10DE),
            },
            EncoderInfo {
                vendor: GpuVendor::AmdAmf,
                name: "AMD HEVC Hardware MFT (Simulado)".to_owned(),
                codec: VideoCodec::Hevc,
                supports_hardware: true,
                adapter_luid: Some(0x1002),
            },
        ])
    }
}

fn generar_paquete_sintetico(codec: VideoCodec, is_keyframe: bool, idx: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    match codec {
        VideoCodec::H264 => {
            if is_keyframe {
                out.extend_from_slice(&[
                    0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9,
                ]);
                out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x68, 0xEE, 0x3C, 0xB0]);
                out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84]);
            } else {
                out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x24]);
            }
        }
        VideoCodec::Hevc => {
            if is_keyframe {
                // VPS (32 -> 0x40), SPS (33 -> 0x42), PPS (34 -> 0x44), IDR_W_RADL (19 -> 0x26)
                out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0C, 0x01]);
                // SPS con profile_tier_level (104 bits) y RBSP mínimo válido para hvcC
                out.extend_from_slice(&[
                    0x00, 0x00, 0x00, 0x01, 0x42, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
                    0x00, 0x00, 0x00, 0x00, 0x00, 0x5D, 0xAD, 0x80, 0x00,
                ]);
                out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x44, 0x01, 0xC1, 0x72]);
                out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x26, 0x01, 0xAF, 0x06]);
            } else {
                // TRAIL_R (1 -> 0x02)
                out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x02, 0x01, 0xD0, 0x01]);
            }
        }
        VideoCodec::Av1 => {
            if is_keyframe {
                // OBU_SEQUENCE_HEADER (type=1, has_size=1 => 0x0A, size=4)
                out.extend_from_slice(&[0x0A, 0x04, 0x00, 0x00, 0x00, 0x24]);
            }
            // OBU_FRAME (type=6, has_size=1 => 0x32, size=8). El primer byte del
            // payload codifica show_existing=0 y frame_type=0 (KEY) o 1 (INTER).
            let frame_header = if is_keyframe { 0x10 } else { 0x48 };
            out.extend_from_slice(&[0x32, 0x08, frame_header, 0x00, 0x00, 0x00]);
        }
    }
    // Evitamos emitir secuencias `00 00 01` dentro del payload (emulation prevention sintético)
    for byte in idx.to_be_bytes() {
        out.push(0x80 | (byte >> 4));
        out.push(0x80 | (byte & 0x0F));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use mamba_common::config::VideoConfig;

    #[test]
    fn fake_encoder_respeta_gop_para_h264_hevc_y_av1() -> Result<(), MambaError> {
        for codec in [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1] {
            let mut cfg = VideoEncodingConfig::desde_video_config(&VideoConfig::default());
            cfg.codec = codec;
            cfg.fps = 30;
            cfg.gop_secs = 2; // 60 frames por GOP
            let mut enc = FakeVideoEncoder::nuevo(cfg)?;

            let p0 = enc.encode(&(), Hns(0), Hns(333_333))?;
            assert_eq!(p0.len(), 1);
            assert!(p0[0].is_keyframe);

            let p1 = enc.encode(&(), Hns(333_333), Hns(333_333))?;
            assert_eq!(p1.len(), 1);
            assert!(!p1[0].is_keyframe);
        }
        Ok(())
    }
}
