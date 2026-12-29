//! Verificación criptográfica doble (`SHA-256` + `Ed25519`) para actualizaciones de Mamba.
//!
//! Nunca se permite ejecutar un instalador si falla el tamaño, el hash `SHA-256` o la firma
//! digital `Ed25519` del manifiesto; ante cualquier fallo el archivo temporal es eliminado.

use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use mamba_common::config::UpdateChannel;
use mamba_common::error::MambaError;
use mamba_common::updater_ipc::ReleaseManifest;
use sha2::{Digest, Sha256};

/// Identificador canónico de la plataforma objetivo en `latest.json`.
pub const PLATFORM_WINDOWS_X64: &str = "windows-x86_64";

/// Clave pública oficial Ed25519 (32 bytes en Base64 estándar) embebida en el binario.
///
/// En el workflow de release oficial se inyecta automáticamente en compilación mediante
/// `MAMBA_SIGNING_PUBLIC_KEY_B64` derivada desde el secreto privado `MAMBA_SIGNING_PRIVATE_KEY`.
pub const OFFICIAL_ED25519_PUBLIC_KEY_B64: &str = match option_env!("MAMBA_SIGNING_PUBLIC_KEY_B64")
{
    Some(val) => val,
    None => "nIAnRMgW/3yM6cq82ASr7IS1UpTlHPlzXK+l9tISDUM=",
};

/// Resultado de una verificación criptográfica doble exitosa.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationSummary {
    /// Hash SHA-256 real calculado sobre el archivo en hexadecimal minúsculas.
    pub sha256_hex: String,
    /// Tamaño real del archivo verificado en bytes.
    pub size_bytes: u64,
    /// Confirmación explícita de verificación de firma Ed25519.
    pub ed25519_verified: bool,
}

/// Construye el mensaje canónico firmado con Ed25519 para enlazar versión, canal, hash y tamaño.
///
/// Este mismo formato exacto lo genera `scripts/generar-latest-json.mjs`.
#[must_use]
pub fn mensaje_canonico_manifiesto(
    version: &str,
    channel: UpdateChannel,
    sha256_hex: &str,
    size_bytes: u64,
) -> String {
    let canal = match channel {
        UpdateChannel::Stable => "stable",
        UpdateChannel::Beta => "beta",
    };
    format!(
        "mamba-release-v1:{version}:{canal}:{}:{size_bytes}",
        sha256_hex.trim().to_ascii_lowercase()
    )
}

/// Decodifica una clave pública Ed25519 de 32 bytes codificada en Base64 estándar.
pub fn decodificar_clave_publica_b64(b64: &str) -> Result<[u8; 32], MambaError> {
    let bytes = BASE64_STD
        .decode(b64.trim())
        .map_err(|e| MambaError::Updater {
            detalle: format!("clave pública Ed25519 en Base64 inválida: {e}"),
        })?;
    let arr: [u8; 32] = bytes.try_into().map_err(|_| MambaError::Updater {
        detalle: "la clave pública Ed25519 debe tener exactamente 32 bytes".to_owned(),
    })?;
    // Validar que el punto pertenezca a la curva Ed25519
    let _ = VerifyingKey::from_bytes(&arr).map_err(|e| MambaError::Updater {
        detalle: format!("clave pública Ed25519 malformada: {e}"),
    })?;
    Ok(arr)
}

/// Devuelve la clave pública Ed25519 oficial embebida en esta compilación.
pub fn clave_publica_embebida() -> Result<[u8; 32], MambaError> {
    decodificar_clave_publica_b64(OFFICIAL_ED25519_PUBLIC_KEY_B64)
}

/// Calcula el hash SHA-256 (hex minúsculas) y el tamaño en bytes de un archivo por streaming.
pub fn calcular_sha256_archivo(path: &Path) -> Result<(String, u64), MambaError> {
    let mut file = File::open(path).map_err(|source| MambaError::Io {
        contexto: format!("abrir archivo para hash SHA-256 {}", path.display()),
        source,
    })?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;

    loop {
        let n = file.read(&mut buf).map_err(|source| MambaError::Io {
            contexto: format!("leer bloque para hash SHA-256 {}", path.display()),
            source,
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }

    let digest = hasher.finalize();
    Ok((bytes_a_hex_minusculas(&digest), total))
}

/// Verifica una firma digital Ed25519 en Base64 estándar contra `public_key_bytes`.
pub fn verificar_firma_ed25519(
    public_key_bytes: &[u8; 32],
    mensaje: &[u8],
    firma_b64: &str,
) -> Result<(), MambaError> {
    let verifying_key =
        VerifyingKey::from_bytes(public_key_bytes).map_err(|e| MambaError::Updater {
            detalle: format!("clave pública Ed25519 inválida: {e}"),
        })?;

    let sig_bytes = BASE64_STD
        .decode(firma_b64.trim())
        .map_err(|e| MambaError::Updater {
            detalle: format!("firma Ed25519 en Base64 inválida: {e}"),
        })?;

    let sig_arr: [u8; 64] = sig_bytes.try_into().map_err(|_| MambaError::Updater {
        detalle: "la firma Ed25519 debe tener exactamente 64 bytes".to_owned(),
    })?;

    let signature = Signature::from_bytes(&sig_arr);
    verifying_key
        .verify(mensaje, &signature)
        .map_err(|_| MambaError::Updater {
            detalle: "firma criptográfica Ed25519 inválida: el manifiesto fue alterado o no proviene del canal oficial de Mamba".to_owned(),
        })
}

/// Ejecuta la verificación criptográfica doble (`SHA-256` + `Ed25519`) sobre un instalador descargado.
///
/// **Invariante de seguridad**: si cualquier comprobación falla (artefacto ausente, tamaño
/// distinto, hash SHA-256 alterado o firma Ed25519 inválida), **elimina inmediatamente** el
/// archivo en `installer_path` antes de devolver el error.
pub fn verificar_artefacto_completo(
    installer_path: &Path,
    manifest: &ReleaseManifest,
    platform_key: &str,
    public_key_bytes: &[u8; 32],
) -> Result<VerificationSummary, MambaError> {
    let resultado = validar_sin_limpieza(installer_path, manifest, platform_key, public_key_bytes);
    if resultado.is_err() && installer_path.exists() {
        let _ = fs::remove_file(installer_path);
    }
    resultado
}

fn validar_sin_limpieza(
    installer_path: &Path,
    manifest: &ReleaseManifest,
    platform_key: &str,
    public_key_bytes: &[u8; 32],
) -> Result<VerificationSummary, MambaError> {
    let artifact = manifest
        .platforms
        .get(platform_key)
        .ok_or_else(|| MambaError::Updater {
            detalle: format!(
                "el manifiesto v{} no incluye artefacto para la plataforma '{platform_key}'",
                manifest.version
            ),
        })?;

    let expected_sha = artifact.sha256.trim().to_ascii_lowercase();
    if expected_sha.len() != 64 || !expected_sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(MambaError::Updater {
            detalle: "el manifiesto contiene un hash SHA-256 malformado".to_owned(),
        });
    }

    // 1. Verificar primero la firma Ed25519 del manifiesto canónico
    let mensaje = mensaje_canonico_manifiesto(
        &manifest.version,
        manifest.channel,
        &expected_sha,
        artifact.size_bytes,
    );
    verificar_firma_ed25519(public_key_bytes, mensaje.as_bytes(), &artifact.signature)?;

    // 2. Calcular tamaño y SHA-256 real del archivo descargado
    let (actual_sha, actual_size) = calcular_sha256_archivo(installer_path)?;

    if artifact.size_bytes > 0 && actual_size != artifact.size_bytes {
        return Err(MambaError::Updater {
            detalle: format!(
                "tamaño del instalador inconsistente: esperados {} bytes, descargados {actual_size} bytes",
                artifact.size_bytes
            ),
        });
    }

    if actual_sha != expected_sha {
        return Err(MambaError::Updater {
            detalle: format!(
                "hash SHA-256 inválido para v{}: esperado {expected_sha}, calculado {actual_sha}",
                manifest.version
            ),
        });
    }

    Ok(VerificationSummary {
        sha256_hex: actual_sha,
        size_bytes: actual_size,
        ed25519_verified: true,
    })
}

fn bytes_a_hex_minusculas(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ed25519_dalek::{Signer, SigningKey};
    use mamba_common::updater_ipc::PlatformArtifact;

    use super::*;

    fn generar_par_claves_prueba() -> (SigningKey, [u8; 32]) {
        let seed: [u8; 32] = [0x42; 32];
        let sk = SigningKey::from_bytes(&seed);
        let pk = sk.verifying_key().to_bytes();
        (sk, pk)
    }

    fn crear_manifiesto_firmado(
        sk: &SigningKey,
        version: &str,
        sha256: &str,
        size_bytes: u64,
    ) -> ReleaseManifest {
        let msg = mensaje_canonico_manifiesto(version, UpdateChannel::Stable, sha256, size_bytes);
        let sig = sk.sign(msg.as_bytes());
        let sig_b64 = BASE64_STD.encode(sig.to_bytes());

        let mut platforms = BTreeMap::new();
        platforms.insert(
            PLATFORM_WINDOWS_X64.to_owned(),
            PlatformArtifact {
                url: "https://github.com/Mateo-Piedra22/Mamba/releases/download/v1.0.0/Mamba-Setup-1.0.0-x64.exe".to_owned(),
                portable_url: None,
                sha256: sha256.to_owned(),
                signature: sig_b64,
                size_bytes,
            },
        );

        ReleaseManifest {
            version: version.to_owned(),
            channel: UpdateChannel::Stable,
            pub_date: "2026-12-29T18:00:00Z".to_owned(),
            min_os_build: 19041,
            headline: "Lanzamiento de prueba".to_owned(),
            highlights: vec![],
            sections: vec![],
            platforms,
        }
    }

    #[test]
    fn clave_publica_embebida_es_valida() {
        let pk = clave_publica_embebida();
        assert!(pk.is_ok());
    }

    #[test]
    fn verificacion_doble_valida_pasa_con_firma_y_hash_correctos() {
        let (sk, pk) = generar_par_claves_prueba();
        let tmp = std::env::temp_dir().join("mamba_updater_test_ok.exe.part");
        let payload = b"binario simulado del instalador mamba v1.0.0";
        assert!(fs::write(&tmp, payload).is_ok());

        let hash_res = calcular_sha256_archivo(&tmp);
        assert!(hash_res.is_ok());
        if let Ok((sha, size)) = hash_res {
            let manifest = crear_manifiesto_firmado(&sk, "1.0.0", &sha, size);
            let res = verificar_artefacto_completo(&tmp, &manifest, PLATFORM_WINDOWS_X64, &pk);
            assert!(res.is_ok());
            if let Ok(summary) = res {
                assert!(summary.ed25519_verified);
                assert_eq!(summary.sha256_hex, sha);
                assert_eq!(summary.size_bytes, size);
            }
            assert!(tmp.exists());
            let _ = fs::remove_file(&tmp);
        }
    }

    #[test]
    fn firma_invalida_aborta_y_borra_archivo_temporal() {
        let (sk, pk) = generar_par_claves_prueba();
        let tmp = std::env::temp_dir().join("mamba_updater_test_bad_sig.exe.part");
        assert!(fs::write(&tmp, b"instalador valido").is_ok());

        let hash_res = calcular_sha256_archivo(&tmp);
        assert!(hash_res.is_ok());
        if let Ok((sha, size)) = hash_res {
            let mut manifest = crear_manifiesto_firmado(&sk, "1.0.0", &sha, size);
            if let Some(art) = manifest.platforms.get_mut(PLATFORM_WINDOWS_X64) {
                art.signature = BASE64_STD.encode([0xFFu8; 64]);
            }
            let res = verificar_artefacto_completo(&tmp, &manifest, PLATFORM_WINDOWS_X64, &pk);
            assert!(res.is_err());
            assert!(
                !tmp.exists(),
                "el archivo temporal debe eliminarse ante firma inválida"
            );
        }
    }

    #[test]
    fn hash_alterado_aborta_y_borra_archivo_temporal() {
        let (sk, pk) = generar_par_claves_prueba();
        let tmp = std::env::temp_dir().join("mamba_updater_test_bad_hash.exe.part");
        assert!(fs::write(&tmp, b"instalador original").is_ok());

        let hash_res = calcular_sha256_archivo(&tmp);
        assert!(hash_res.is_ok());
        if let Ok((sha, size)) = hash_res {
            let manifest = crear_manifiesto_firmado(&sk, "1.0.0", &sha, size);
            // Alterar 1 byte del instalador manteniendo exactamente el mismo tamaño
            assert!(fs::write(&tmp, b"instalador alterad!").is_ok());

            let res = verificar_artefacto_completo(&tmp, &manifest, PLATFORM_WINDOWS_X64, &pk);
            assert!(res.is_err());
            assert!(
                !tmp.exists(),
                "el archivo temporal debe eliminarse ante hash SHA-256 alterado"
            );
        }
    }
}
