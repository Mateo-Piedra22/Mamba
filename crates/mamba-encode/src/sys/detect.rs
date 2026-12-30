//! Detección de encoders hardware disponibles vía Media Foundation `MFTEnumEx`.
//!
//! NVIDIA NVENC, AMD (VCN/AMF) e Intel Quick Sync se exponen como MFTs hardware provistos por
//! el driver del sistema; Mamba no enlaza SDKs directos ni usa nombres comerciales fijos.

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::sync::OnceLock;

use mamba_common::config::VideoCodec;
use mamba_common::error::MambaError;
use mamba_common::media::EncoderInfo;
use tracing::warn;
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, MF_E_ATTRIBUTENOTFOUND, MFMediaType_Video, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_FRIENDLY_NAME_Attribute, MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_AV1,
    MFVideoFormat_H264, MFVideoFormat_HEVC,
};
use windows::core::GUID;

use crate::sys::guards::{ActivateArrayGuard, ComGuard, MfGuard};
use crate::{EncoderDetector, clasificar_fabricante_mft};

/// Detector nativo de Windows que consulta Media Foundation Async Hardware MFTs.
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsEncoderDetector;

impl EncoderDetector for WindowsEncoderDetector {
    fn detectar_encoders_hardware(&self) -> Result<Vec<EncoderInfo>, MambaError> {
        static CACHE: OnceLock<Vec<EncoderInfo>> = OnceLock::new();
        if let Some(cached) = CACHE.get() {
            return Ok(cached.clone());
        }

        let _com = ComGuard::inicializar()?;
        let _mf = MfGuard::iniciar()?;

        let mut resultado = Vec::new();
        for codec in [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1] {
            match enumerar_activadores_hw(codec) {
                Ok(activadores) => {
                    resultado.extend(activadores.into_iter().map(|(info, _)| info));
                }
                Err(err) => {
                    // Un codec sin MFTs o un fallo puntual de enumeración no debe tumbar
                    // la detección de los demás codecs.
                    warn!(?codec, error = %err, "MFTEnumEx falló para un codec; continuando con el resto");
                }
            }
        }
        if CACHE.set(resultado.clone()).is_err() {
            tracing::debug!("Caché de encoders hardware ya inicializado concurrentemente");
        }
        Ok(resultado)
    }
}

/// Convierte un [`VideoCodec`] de Mamba al subtipo GUID oficial de Media Foundation.
#[must_use]
pub const fn codec_a_mf_subtype(codec: VideoCodec) -> GUID {
    match codec {
        VideoCodec::H264 => MFVideoFormat_H264,
        VideoCodec::Hevc => MFVideoFormat_HEVC,
        VideoCodec::Av1 => MFVideoFormat_AV1,
    }
}

/// Enumera los activadores `IMFActivate` hardware disponibles para un codec específico.
pub(crate) fn enumerar_activadores_hw(
    codec: VideoCodec,
) -> Result<Vec<(EncoderInfo, IMFActivate)>, MambaError> {
    let output_type = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: codec_a_mf_subtype(codec),
    };
    let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER;

    let mut raw_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;

    // SAFETY: `MFTEnumEx` escribe en `raw_ptr` y `count`, cuya memoria COM queda inmediatamente
    // administrada por la guarda RAII `ActivateArrayGuard`.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            None,
            Some(&output_type),
            &mut raw_ptr,
            &mut count,
        )
    }
    .map_err(|e| MambaError::Encoder {
        detalle: format!("MFTEnumEx falló enumerando encoders hardware ({codec:?}): {e}"),
    })?;

    let guard = ActivateArrayGuard::desde_raw(raw_ptr, count as usize);
    let activadores = guard.clonar_activadores();

    let mut lista = Vec::with_capacity(activadores.len());
    for act in activadores {
        let name = leer_friendly_name(&act).unwrap_or_else(|| format!("Hardware MFT ({codec:?})"));
        let vendor = clasificar_fabricante_mft(&name);
        lista.push((
            EncoderInfo {
                vendor,
                name,
                codec,
                supports_hardware: true,
                adapter_luid: None,
            },
            act,
        ));
    }
    Ok(lista)
}

fn leer_friendly_name(activate: &IMFActivate) -> Option<String> {
    // SAFETY: `GetStringLength` y `GetString` operan sobre un `IMFActivate` válido.
    let len = match unsafe { activate.GetStringLength(&MFT_FRIENDLY_NAME_Attribute) } {
        Ok(l) => l as usize,
        Err(e) if e.code() == MF_E_ATTRIBUTENOTFOUND => return None,
        Err(_) => return None,
    };
    let mut buf = vec![0u16; len + 1];
    let mut written = 0u32;
    // SAFETY: `buf` tiene tamaño `len + 1` requerido para el terminador nulo.
    unsafe { activate.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, Some(&mut written)) }
        .ok()?;
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(
        OsString::from_wide(&buf[..end])
            .to_string_lossy()
            .into_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detector_windows_ejecuta_sin_fallos() -> Result<(), MambaError> {
        let detector = WindowsEncoderDetector;
        let lista = detector.detectar_encoders_hardware()?;
        // En máquinas con GPU física (como AMD Radeon 760M / NVIDIA / Intel) suele devolver >= 1;
        // en runners CI sin GPU puede ser 0 sin fallar.
        for enc in &lista {
            assert!(enc.supports_hardware);
            assert!(!enc.name.is_empty());
        }
        Ok(())
    }
}
