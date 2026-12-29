//! Prueba de integración end-to-end del Auto-Updater sobre HTTP local real (`127.0.0.1:0`):
//! - Flujo completo `v1.0.0-rc1 → v1.0.0` con descarga real vía `HttpReleaseTransport` (`ureq`).
//! - Verificación criptográfica doble `SHA-256` + `Ed25519`.
//! - Protección anti-interrupción durante grabación activa + disparo al finalizar.
//! - Respaldo pre-actualización `backup-v1.0.0-rc1/` y rollback completo.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use ed25519_dalek::{Signer, SigningKey};
use mamba_common::config::{UpdateChannel, UpdateMode};
use mamba_common::constants::{CONFIG_FILE_NAME, DB_FILE_NAME};
use mamba_common::error::MambaError;
use mamba_common::ipc::DaemonMode;
use mamba_common::updater_ipc::{PlatformArtifact, ReleaseManifest, UpdaterPhase};
use mamba_updater::{
    HttpReleaseTransport, InstallerLauncher, PLATFORM_WINDOWS_X64, UpdaterManager,
    mensaje_canonico_manifiesto, restaurar_respaldo,
};
use sha2::{Digest, Sha256};

struct TestLauncher {
    invoked: Arc<AtomicBool>,
}

impl InstallerLauncher for TestLauncher {
    fn lanzar_instalador_silencioso(&self, installer_path: &Path) -> Result<(), MambaError> {
        if !installer_path.is_file() {
            return Err(MambaError::Updater {
                detalle: "instalador inexistente".to_owned(),
            });
        }
        self.invoked.store(true, Ordering::SeqCst);
        Ok(())
    }
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut s = String::with_capacity(64);
    for b in digest {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

#[test]
fn ciclo_completo_http_rc1_a_v1_0_0_con_ed25519_y_rollback() {
    let data_dir = std::env::temp_dir().join("mamba_updater_http_e2e_test");
    let _ = fs::remove_dir_all(&data_dir);
    assert!(fs::create_dir_all(&data_dir).is_ok());

    assert!(
        fs::write(
            data_dir.join(CONFIG_FILE_NAME),
            "schema_version = 1\n# rc1\n"
        )
        .is_ok()
    );
    assert!(fs::write(data_dir.join(DB_FILE_NAME), b"SQLite format 3\0rc1_db").is_ok());

    let sk = SigningKey::from_bytes(&[0x33u8; 32]);
    let pk = sk.verifying_key().to_bytes();

    let srv = TcpListener::bind("127.0.0.1:0");
    assert!(srv.is_ok());
    let Ok(srv) = srv else { return };
    let Ok(srv_port) = srv.local_addr().map(|a| a.port()) else {
        return;
    };

    let installer_bytes = vec![0x4Du8; 96 * 1024];
    let sha = sha256_hex(&installer_bytes);
    let size = installer_bytes.len() as u64;
    let msg = mensaje_canonico_manifiesto("1.0.0", UpdateChannel::Stable, &sha, size);
    let sig = BASE64_STD.encode(sk.sign(msg.as_bytes()).to_bytes());

    let mut platforms = BTreeMap::new();
    platforms.insert(
        PLATFORM_WINDOWS_X64.to_owned(),
        PlatformArtifact {
            url: format!("http://127.0.0.1:{srv_port}/Mamba-Setup-1.0.0-x64.exe"),
            portable_url: None,
            sha256: sha,
            signature: sig,
            size_bytes: size,
        },
    );
    let manifest = ReleaseManifest {
        version: "1.0.0".to_owned(),
        channel: UpdateChannel::Stable,
        pub_date: "2026-12-29T18:00:00Z".to_owned(),
        min_os_build: 19041,
        headline: "Mamba v1.0.0 Producción".to_owned(),
        highlights: vec!["Instalador NSIS <= 15 MB".to_owned()],
        sections: vec![],
        platforms,
    };
    let Ok(manifest_json) = serde_json::to_string(&manifest) else {
        return;
    };

    let srv_thread = thread::spawn(move || {
        for stream_res in srv.incoming().take(2) {
            let Ok(mut stream) = stream_res else {
                break;
            };
            let mut req_buf = [0u8; 2048];
            let Ok(n) = stream.read(&mut req_buf) else {
                continue;
            };
            let req = String::from_utf8_lossy(&req_buf[..n]);
            if req.starts_with("GET /latest.json") {
                let b = manifest_json.as_bytes();
                let h = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    b.len()
                );
                let _ = stream.write_all(h.as_bytes());
                let _ = stream.write_all(b);
            } else {
                let h = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    installer_bytes.len()
                );
                let _ = stream.write_all(h.as_bytes());
                let _ = stream.write_all(&installer_bytes);
            }
            let _ = stream.flush();
        }
    });

    let transport = HttpReleaseTransport::con_localhost_http();
    let invoked = Arc::new(AtomicBool::new(false));
    let launcher = TestLauncher {
        invoked: Arc::clone(&invoked),
    };

    let mut mgr = UpdaterManager::con_clave_publica(
        "1.0.0-rc1".to_owned(),
        data_dir.clone(),
        UpdateChannel::Stable,
        UpdateMode::Notify,
        pk,
    );
    mgr.set_manifest_url_override(Some(format!("http://127.0.0.1:{srv_port}/latest.json")));

    // 1. Consulta HTTP real
    let check = mgr.comprobar_actualizaciones(
        &transport,
        UpdateChannel::Stable,
        true,
        DaemonMode::Recording,
        Some("FiveM"),
        true,
        None,
    );
    assert!(check.is_ok());
    if let Ok(c) = check {
        assert!(c.update_available);
    }

    // 2. Descarga HTTP real + verificación SHA-256 + Ed25519
    let dl =
        mgr.descargar_y_verificar(&transport, DaemonMode::Recording, Some("FiveM"), true, None);
    assert!(dl.is_ok());
    if let Ok(d) = dl {
        assert!(d.verified);
        assert!(d.ed25519_verified);
        assert_eq!(d.size_bytes, size);
    }

    // 3. Intento de instalación durante grabación -> diferido
    let inst = mgr.solicitar_instalacion(
        DaemonMode::Recording,
        Some("FiveM"),
        false,
        &launcher,
        true,
        None,
    );
    assert!(inst.is_ok());
    if let Ok(res) = inst {
        assert!(res.deferred);
        assert!(!invoked.load(Ordering::SeqCst));
    }

    // 4. Fin de grabación y cierre de juego -> crea backup y ejecuta instalador
    let applied = mgr.notificar_inactivo(DaemonMode::Idle, None, &launcher);
    assert_eq!(applied.ok(), Some(true));
    assert!(invoked.load(Ordering::SeqCst));
    assert_eq!(mgr.phase(), UpdaterPhase::Applying);

    // 5. Verificar rollback desde backup-v1.0.0-rc1
    let backup_dir = data_dir.join("backups").join("backup-v1.0.0-rc1");
    assert!(backup_dir.is_dir());
    assert!(fs::write(data_dir.join(CONFIG_FILE_NAME), "corrupto").is_ok());
    let rb = restaurar_respaldo(&backup_dir, &data_dir);
    assert!(rb.is_ok());
    assert_eq!(
        fs::read_to_string(data_dir.join(CONFIG_FILE_NAME))
            .ok()
            .as_deref(),
        Some("schema_version = 1\n# rc1\n")
    );

    let _ = srv_thread.join();
    let _ = fs::remove_dir_all(&data_dir);
}
