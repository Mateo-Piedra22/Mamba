//! Generador multi-resolución de íconos `.ico` y `.png` de Mamba a partir de los SVG oficiales.
//!
//! Genera íconos Windows `.ico` con 7 tamaños embebidos (`16, 24, 32, 48, 64, 128, 256 px`):
//! - `assets/icons/mamba-app.ico` (desde `assets/brand/mamba-app-icon.svg`)
//! - `assets/icons/mamba-tray-idle.ico` (desde `assets/brand/mamba-tray-idle.svg`)
//! - `assets/icons/mamba-tray-replay.ico` (desde `assets/brand/mamba-tray-replay.svg`)
//! - `assets/icons/mamba-tray-recording.ico` (desde `assets/brand/mamba-tray-recording.svg`)
//!
//! Y actualiza `apps/mamba-ui/src-tauri/icons/{32x32.png,128x128.png,icon.ico}`.

#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};

const ICO_SIZES: &[u32] = &[16, 24, 32, 48, 64, 128, 256];

fn main() {
    if let Err(err) = ejecutar() {
        eprintln!("Error generando íconos de Mamba: {err}");
        std::process::exit(1);
    }
}

fn ejecutar() -> Result<(), String> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir
        .join("..")
        .join("..")
        .canonicalize()
        .map_err(|e| format!("no se pudo resolver raíz del repositorio: {e}"))?;

    let brand_dir = repo_root.join("assets").join("brand");
    let out_icons = repo_root.join("assets").join("icons");
    let tauri_icons = repo_root
        .join("apps")
        .join("mamba-ui")
        .join("src-tauri")
        .join("icons");

    fs::create_dir_all(&out_icons).map_err(|e| format!("crear assets/icons: {e}"))?;
    fs::create_dir_all(&tauri_icons).map_err(|e| format!("crear tauri icons: {e}"))?;

    let objetivos = [
        ("mamba-app-icon.svg", "mamba-app.ico", true),
        ("mamba-tray-idle.svg", "mamba-tray-idle.ico", false),
        ("mamba-tray-replay.svg", "mamba-tray-replay.ico", false),
        (
            "mamba-tray-recording.svg",
            "mamba-tray-recording.ico",
            false,
        ),
    ];

    for (svg_name, ico_name, exportar_tauri) in objetivos {
        let svg_path = brand_dir.join(svg_name);
        let svg_bytes =
            fs::read(&svg_path).map_err(|e| format!("leer {}: {e}", svg_path.display()))?;
        let opts = resvg::usvg::Options::default();
        let tree = resvg::usvg::Tree::from_data(&svg_bytes, &opts)
            .map_err(|e| format!("SVG inválido {svg_name}: {e}"))?;

        let mut pngs: Vec<(u32, Vec<u8>)> = Vec::with_capacity(ICO_SIZES.len());
        for &size in ICO_SIZES {
            let png = renderizar_png(&tree, size)?;
            pngs.push((size, png));
        }

        let ico_bytes = construir_ico_multiresolucion(&pngs)?;
        let destino = out_icons.join(ico_name);
        fs::write(&destino, &ico_bytes)
            .map_err(|e| format!("escribir {}: {e}", destino.display()))?;
        println!(
            "OK {} ({} bytes, {} resoluciones)",
            destino.display(),
            ico_bytes.len(),
            ICO_SIZES.len()
        );

        if exportar_tauri {
            fs::write(tauri_icons.join("icon.ico"), &ico_bytes)
                .map_err(|e| format!("escribir tauri icon.ico: {e}"))?;
            for (size, png) in &pngs {
                if *size == 32 {
                    fs::write(tauri_icons.join("32x32.png"), png)
                        .map_err(|e| format!("escribir 32x32.png: {e}"))?;
                } else if *size == 128 {
                    fs::write(tauri_icons.join("128x128.png"), png)
                        .map_err(|e| format!("escribir 128x128.png: {e}"))?;
                }
            }
            verificar_cabecera_ico(&tauri_icons.join("icon.ico"))?;
        }
    }

    Ok(())
}

fn renderizar_png(tree: &resvg::usvg::Tree, size: u32) -> Result<Vec<u8>, String> {
    let mut pixmap = resvg::tiny_skia::Pixmap::new(size, size)
        .ok_or_else(|| format!("no se pudo crear pixmap {size}x{size}"))?;
    let tree_size = tree.size();
    let sx = size as f32 / tree_size.width();
    let sy = size as f32 / tree_size.height();
    let transform = resvg::tiny_skia::Transform::from_scale(sx, sy);
    resvg::render(tree, transform, &mut pixmap.as_mut());
    pixmap
        .encode_png()
        .map_err(|e| format!("codificar PNG {size}x{size}: {e}"))
}

fn construir_ico_multiresolucion(imagenes: &[(u32, Vec<u8>)]) -> Result<Vec<u8>, String> {
    let count = u16::try_from(imagenes.len()).map_err(|_| "demasiadas imágenes".to_owned())?;
    let header_size = 6usize + (16usize * imagenes.len());
    let total_payload: usize = imagenes.iter().map(|(_, b)| b.len()).sum();
    let mut out = Vec::with_capacity(header_size + total_payload);

    // ICONDIR (6 bytes)
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type = ICO
    out.extend_from_slice(&count.to_le_bytes());

    // ICONDIRENTRY[] (16 bytes c/u)
    let mut offset = header_size;
    for (size, png) in imagenes {
        // En formato ICO, 256 px se codifica como byte 0
        let dim = if *size >= 256 {
            0u8
        } else {
            u8::try_from(*size).unwrap_or(0)
        };
        let len_u32 = u32::try_from(png.len()).map_err(|_| "PNG demasiado grande".to_owned())?;
        let off_u32 = u32::try_from(offset).map_err(|_| "offset ICO excede u32".to_owned())?;
        out.push(dim); // width
        out.push(dim); // height
        out.push(0); // color count
        out.push(0); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bpp
        out.extend_from_slice(&len_u32.to_le_bytes());
        out.extend_from_slice(&off_u32.to_le_bytes());
        offset += png.len();
    }

    for (_, png) in imagenes {
        out.extend_from_slice(png);
    }

    Ok(out)
}

fn verificar_cabecera_ico(path: &Path) -> Result<(), String> {
    let bytes = fs::read(path).map_err(|e| format!("leer {}: {e}", path.display()))?;
    if bytes.len() < 22 || bytes[0..4] != [0, 0, 1, 0] {
        return Err(format!("cabecera ICO inválida en {}", path.display()));
    }
    let count = u16::from_le_bytes([bytes[4], bytes[5]]);
    if usize::from(count) != ICO_SIZES.len() {
        return Err(format!(
            "cantidad de resoluciones ICO incorrecta: {count} != {}",
            ICO_SIZES.len()
        ));
    }
    Ok(())
}
