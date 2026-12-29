//! Pruebas de paridad SSOT cargadas desde `fixtures/vectores_paridad.json`.
//!
//! Valida que `mamba-common` cumpla exactamente los mismos contratos IPC, framing
//! y fórmulas de costos que la capa TypeScript en `apps/mamba-ui/src/lib/`.

use std::path::PathBuf;

use mamba_common::constants::{IPC_PIPE_PREFIX, IPC_PROTOCOL_VERSION, VU_SHM_PREFIX};
use mamba_common::costos::{
    calcular_bitrate_discord, calcular_gb_por_hora, calcular_ram_buffer_mb,
};
use mamba_common::ipc::{
    IpcEventName, IpcMethod, IpcRequest, decode_frame_header, encode_frame, fnv1a_hex_64,
};
use mamba_common::types::BitrateKbps;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct VectoresParidad {
    ipc: VectoresIpc,
    costos: VectoresCostos,
}

#[derive(Debug, Deserialize)]
struct VectoresIpc {
    protocol_version: u32,
    pipe_prefix: String,
    vu_shm_prefix: String,
    methods: Vec<String>,
    events: Vec<String>,
    sample_ping_request: IpcRequest,
    sample_frame_headers: Vec<VectorHeader>,
    fnv1a_samples: Vec<VectorFnv>,
}

#[derive(Debug, Deserialize)]
struct VectorHeader {
    payload_len: usize,
    header_le: [u8; 4],
}

#[derive(Debug, Deserialize)]
struct VectorFnv {
    input: String,
    expected_hex: String,
}

#[derive(Debug, Deserialize)]
struct VectoresCostos {
    gb_por_hora: Vec<VectorGbHora>,
    ram_buffer_mb: Vec<VectorRamBuffer>,
    bitrate_discord: Vec<VectorDiscord>,
}

#[derive(Debug, Deserialize)]
struct VectorGbHora {
    nombre: String,
    video_kbps: u32,
    audio_kbps: u32,
    esperado_gb_h: f64,
}

#[derive(Debug, Deserialize)]
struct VectorRamBuffer {
    nombre: String,
    video_kbps: u32,
    audio_kbps: u32,
    duracion_seg: u32,
    esperado_mb: f64,
}

#[derive(Debug, Deserialize)]
struct VectorDiscord {
    nombre: String,
    objetivo_mb: f64,
    duracion_seg: u32,
    audio_kbps: u32,
    esperado_ok: bool,
    esperado_video_kbps: Option<u32>,
}

fn cargar_vectores() -> Result<VectoresParidad, String> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fixture_path = manifest_dir
        .join("..")
        .join("..")
        .join("fixtures")
        .join("vectores_paridad.json");

    let contenido = std::fs::read_to_string(&fixture_path)
        .map_err(|e| format!("no se pudo leer {}: {e}", fixture_path.display()))?;
    serde_json::from_str(&contenido).map_err(|e| format!("JSON inválido en fixture: {e}"))
}

#[test]
fn paridad_ipc_y_constantes() -> Result<(), String> {
    let vectores = cargar_vectores()?;

    assert_eq!(vectores.ipc.protocol_version, IPC_PROTOCOL_VERSION);
    assert_eq!(vectores.ipc.pipe_prefix, IPC_PIPE_PREFIX);
    assert_eq!(vectores.ipc.vu_shm_prefix, VU_SHM_PREFIX);

    let rust_methods: Vec<String> = IpcMethod::ALL_NAMES
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    assert_eq!(vectores.ipc.methods, rust_methods);

    let rust_events: Vec<String> = IpcEventName::ALL_NAMES
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    assert_eq!(vectores.ipc.events, rust_events);

    assert_eq!(vectores.ipc.sample_ping_request.id, 42);
    assert_eq!(
        vectores.ipc.sample_ping_request.method,
        IpcMethod::DaemonPing
    );

    for muestra in &vectores.ipc.sample_frame_headers {
        let len = decode_frame_header(muestra.header_le)
            .map_err(|e| format!("error decodificando header: {e}"))?;
        assert_eq!(len, muestra.payload_len);

        let payload = vec![b'a'; muestra.payload_len];
        let framed = encode_frame(&payload).map_err(|e| format!("error codificando frame: {e}"))?;
        assert_eq!(&framed[..4], &muestra.header_le);
    }

    for muestra in &vectores.ipc.fnv1a_samples {
        assert_eq!(fnv1a_hex_64(&muestra.input), muestra.expected_hex);
    }

    Ok(())
}

#[test]
fn paridad_calculadora_de_costos() -> Result<(), String> {
    let vectores = cargar_vectores()?;

    for caso in &vectores.costos.gb_por_hora {
        let obtenido =
            calcular_gb_por_hora(BitrateKbps(caso.video_kbps), BitrateKbps(caso.audio_kbps));
        assert!(
            (obtenido - caso.esperado_gb_h).abs() < 1e-6,
            "caso '{}': esperado {}, obtenido {}",
            caso.nombre,
            caso.esperado_gb_h,
            obtenido
        );
    }

    for caso in &vectores.costos.ram_buffer_mb {
        let obtenido = calcular_ram_buffer_mb(
            BitrateKbps(caso.video_kbps),
            BitrateKbps(caso.audio_kbps),
            caso.duracion_seg,
        );
        assert!(
            (obtenido - caso.esperado_mb).abs() < 1e-6,
            "caso '{}': esperado {}, obtenido {}",
            caso.nombre,
            caso.esperado_mb,
            obtenido
        );
    }

    for caso in &vectores.costos.bitrate_discord {
        let res = calcular_bitrate_discord(
            caso.objetivo_mb,
            caso.duracion_seg,
            BitrateKbps(caso.audio_kbps),
        );
        assert_eq!(
            res.is_ok(),
            caso.esperado_ok,
            "caso '{}': estado inesperado {:?}",
            caso.nombre,
            res
        );
        if let (Ok(bitrate), Some(esperado)) = (res, caso.esperado_video_kbps) {
            assert_eq!(
                bitrate.raw(),
                esperado,
                "caso '{}': bitrate esperado {}, obtenido {}",
                caso.nombre,
                esperado,
                bitrate.raw()
            );
        }
    }

    Ok(())
}
