//! Reproductor WASAPI en modo compartido para feedback sonoro sutil con volumen propio.
//!
//! Se ejecuta desde `mamba-daemon.exe`, proceso que figura en `[[internal_exclude]]`
//! de `profiles/app_families.toml`, por lo que sus tonos quedan **100 % auto-excluidos**
//! de cualquier captura WASAPI Process Loopback de Mamba.

use core::ffi::c_void;
use std::thread;
use std::time::Duration;

use mamba_common::error::MambaError;
use tracing::debug;
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator,
    MMDeviceEnumerator, WAVEFORMATEX, eConsole, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};

use crate::sound::{HudSoundCue, SoundFeedbackPlayer, sintetizar_cue_pcm_estereo};

const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;

/// Guarda RAII para inicialización COM en el hilo efímero de audio feedback.
struct ComGuard(bool);

impl ComGuard {
    fn init() -> Self {
        // SAFETY: Inicializa COM en modo multihilo para el hilo actual.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self(hr.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: Emparejado exactamente con `CoInitializeEx` exitoso en este hilo.
            unsafe { CoUninitialize() };
        }
    }
}

/// Guarda RAII para liberar el `WAVEFORMATEX*` devuelto por `IAudioClient::GetMixFormat`.
struct CoTaskMemGuard(*mut WAVEFORMATEX);

impl Drop for CoTaskMemGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Puntero asignado por COM `GetMixFormat`.
            unsafe { CoTaskMemFree(Some(self.0.cast::<c_void>())) };
        }
    }
}

/// Reproductor WASAPI no bloqueante (lanza hilo efímero corto por cue para no frenar el HUD).
#[derive(Debug, Default)]
pub struct WasapiSoundFeedbackPlayer;

impl WasapiSoundFeedbackPlayer {
    /// Crea el reproductor WASAPI de feedback sonoro.
    #[must_use]
    pub const fn nuevo() -> Self {
        Self
    }
}

impl SoundFeedbackPlayer for WasapiSoundFeedbackPlayer {
    fn play(&mut self, cue: HudSoundCue, volume_pct: u8) -> Result<(), MambaError> {
        if volume_pct == 0 {
            return Ok(());
        }
        let pcm_48k = sintetizar_cue_pcm_estereo(cue, volume_pct);
        if pcm_48k.is_empty() {
            return Ok(());
        }

        if let Err(err) = thread::Builder::new()
            .name("mamba-hud-cue".to_owned())
            .spawn(move || {
                if let Err(play_err) = reproducir_pcm_wasapi(&pcm_48k) {
                    debug!(error = %play_err, "Feedback sonoro WASAPI omitido (sin endpoint activo)");
                }
            })
        {
            debug!(error = %err, "No se pudo lanzar hilo de cue sonoro");
        }
        Ok(())
    }
}

fn reproducir_pcm_wasapi(pcm_48k_stereo: &[f32]) -> Result<(), MambaError> {
    let _com = ComGuard::init();

    // SAFETY: Crea el enumerador COM estándar de dispositivos de audio de Windows.
    let enumerator: IMMDeviceEnumerator = unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
    }
    .map_err(|e| MambaError::Hud {
        detalle: format!("error creando IMMDeviceEnumerator para cue sonoro: {e}"),
    })?;

    // SAFETY: Consulta el dispositivo de reproducción por defecto de consola.
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.map_err(|e| {
        MambaError::Hud {
            detalle: format!("no hay dispositivo de salida de audio para cue sonoro: {e}"),
        }
    })?;

    // SAFETY: Activa `IAudioClient` en el endpoint de reproducción por defecto.
    let audio_client: IAudioClient =
        unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(|e| MambaError::Hud {
            detalle: format!("error activando IAudioClient para cue sonoro: {e}"),
        })?;

    // SAFETY: Obtiene el formato de mezcla compartido del sistema (liberado por `CoTaskMemGuard`).
    let mix_ptr = unsafe { audio_client.GetMixFormat() }.map_err(|e| MambaError::Hud {
        detalle: format!("error obteniendo GetMixFormat: {e}"),
    })?;
    let _mix_guard = CoTaskMemGuard(mix_ptr);
    if mix_ptr.is_null() {
        return Err(MambaError::Hud {
            detalle: "GetMixFormat devolvió puntero nulo".to_owned(),
        });
    }

    // SAFETY: `mix_ptr` es un `WAVEFORMATEX` válido asignado por WASAPI.
    let mix = unsafe { *mix_ptr };
    let channels = usize::from(mix.nChannels.max(1));
    let target_rate = mix.nSamplesPerSec.max(8_000);
    let is_float = mix.wBitsPerSample == 32
        && (mix.wFormatTag == WAVE_FORMAT_IEEE_FLOAT_TAG
            || mix.wFormatTag == WAVE_FORMAT_EXTENSIBLE_TAG);
    if !is_float {
        return Ok(());
    }

    // Remuestreo lineal simple si el endpoint no corre exactamente a 48 kHz
    let src_frames = pcm_48k_stereo.len() / 2;
    let dst_frames = ((src_frames as u64) * u64::from(target_rate) / 48_000).max(1) as usize;

    // Buffer de 400 ms en unidades de 100 ns (suficiente para cualquier cue de <= 200 ms)
    let buffer_hns: i64 = 4_000_000;
    // SAFETY: Inicializa `IAudioClient` en modo compartido usando el formato exacto del mezclador.
    unsafe { audio_client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, buffer_hns, 0, mix_ptr, None) }
        .map_err(|e| MambaError::Hud {
        detalle: format!("error inicializando IAudioClient compartido: {e}"),
    })?;

    // SAFETY: Obtiene el tamaño total del buffer en frames.
    let buffer_frames = unsafe { audio_client.GetBufferSize() }.map_err(|e| MambaError::Hud {
        detalle: format!("error consultando GetBufferSize: {e}"),
    })? as usize;

    // SAFETY: Obtiene la interfaz `IAudioRenderClient` para escribir muestras.
    let render: IAudioRenderClient =
        unsafe { audio_client.GetService() }.map_err(|e| MambaError::Hud {
            detalle: format!("error obteniendo IAudioRenderClient: {e}"),
        })?;

    let frames_to_write = dst_frames.min(buffer_frames);
    // SAFETY: Solicita `frames_to_write` frames del buffer de reproducción.
    let out_ptr = unsafe { render.GetBuffer(u32::try_from(frames_to_write).unwrap_or(0)) }
        .map_err(|e| MambaError::Hud {
            detalle: format!("error en GetBuffer de audio feedback: {e}"),
        })?;

    // SAFETY: `out_ptr` apunta a `frames_to_write * channels` floats f32 válidos.
    let out_slice = unsafe {
        core::slice::from_raw_parts_mut(out_ptr.cast::<f32>(), frames_to_write * channels)
    };
    for i in 0..frames_to_write {
        let src_idx = ((i as u64) * (src_frames as u64) / (dst_frames as u64))
            .min((src_frames.saturating_sub(1)) as u64) as usize;
        let l = pcm_48k_stereo[src_idx * 2];
        let r = pcm_48k_stereo[src_idx * 2 + 1];
        for ch in 0..channels {
            out_slice[i * channels + ch] = if ch == 0 {
                l
            } else if ch == 1 {
                r
            } else {
                0.0
            };
        }
    }

    // SAFETY: Libera los frames escritos listos para reproducir.
    unsafe { render.ReleaseBuffer(u32::try_from(frames_to_write).unwrap_or(0), 0) }.map_err(
        |e| MambaError::Hud {
            detalle: format!("error en ReleaseBuffer de audio feedback: {e}"),
        },
    )?;

    // SAFETY: Inicia reproducción del buffer corto y espera exactamente su duración.
    unsafe { audio_client.Start() }.map_err(|e| MambaError::Hud {
        detalle: format!("error iniciando reproducción WASAPI del cue: {e}"),
    })?;

    let play_ms = ((frames_to_write as u64) * 1_000 / u64::from(target_rate)).saturating_add(25);
    thread::sleep(Duration::from_millis(play_ms));

    // SAFETY: Detiene limpiamente el stream al finalizar.
    let _ = unsafe { audio_client.Stop() };
    Ok(())
}
