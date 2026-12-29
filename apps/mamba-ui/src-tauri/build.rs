//! Script de compilación de Tauri v2 para `mamba-ui`.
//!
//! Genera los íconos PNG e ICO oficiales a partir de `assets/brand/mamba-app-icon.svg`
//! si aún no existen, y luego invoca `tauri_build::build()`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    let manifest_dir = match env::var("CARGO_MANIFEST_DIR") {
        Ok(dir) => PathBuf::from(dir),
        Err(err) => {
            println!("cargo:warning=No se pudo leer CARGO_MANIFEST_DIR: {err}");
            std::process::exit(1);
        }
    };

    let svg_path = manifest_dir
        .join("..")
        .join("..")
        .join("..")
        .join("assets")
        .join("brand")
        .join("mamba-app-icon.svg");
    println!("cargo:rerun-if-changed={}", svg_path.display());

    let icons_dir = manifest_dir.join("icons");
    let png_32 = icons_dir.join("32x32.png");
    let png_128 = icons_dir.join("128x128.png");
    let ico_path = icons_dir.join("icon.ico");

    if (!png_32.is_file() || !png_128.is_file() || !ico_path.is_file())
        && let Err(err) = generar_iconos_desde_svg(&svg_path, &icons_dir)
    {
        println!("cargo:warning=No se pudieron generar íconos de mamba-ui: {err}");
        std::process::exit(1);
    }

    tauri_build::build();
}

fn generar_iconos_desde_svg(svg_path: &Path, icons_dir: &Path) -> Result<(), String> {
    fs::create_dir_all(icons_dir).map_err(|e| format!("error creando icons/: {e}"))?;
    let svg_bytes = fs::read(svg_path).map_err(|e| format!("error leyendo SVG: {e}"))?;
    let opts = resvg::usvg::Options::default();
    let tree = resvg::usvg::Tree::from_data(&svg_bytes, &opts)
        .map_err(|e| format!("SVG inválido: {e}"))?;

    let bytes_32 = renderizar_png(&tree, 32)?;
    let bytes_128 = renderizar_png(&tree, 128)?;

    fs::write(icons_dir.join("32x32.png"), &bytes_32)
        .map_err(|e| format!("error escribiendo 32x32.png: {e}"))?;
    fs::write(icons_dir.join("128x128.png"), &bytes_128)
        .map_err(|e| format!("error escribiendo 128x128.png: {e}"))?;

    let sizes = [16u32, 24, 32, 48, 64, 128, 256];
    let mut pngs = Vec::with_capacity(sizes.len());
    for size in sizes {
        pngs.push((size, renderizar_png(&tree, size)?));
    }
    let ico = construir_ico_multiresolucion(&pngs);
    fs::write(icons_dir.join("icon.ico"), ico)
        .map_err(|e| format!("error escribiendo icon.ico: {e}"))?;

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
        .map_err(|e| format!("error codificando PNG {size}x{size}: {e}"))
}

fn construir_ico_multiresolucion(imagenes: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let count = u16::try_from(imagenes.len()).unwrap_or(1);
    let header_size = 6usize + 16usize * imagenes.len();
    let total_payload: usize = imagenes.iter().map(|(_, p)| p.len()).sum();
    let mut ico = Vec::with_capacity(header_size + total_payload);
    ico.extend_from_slice(&0u16.to_le_bytes());
    ico.extend_from_slice(&1u16.to_le_bytes());
    ico.extend_from_slice(&count.to_le_bytes());

    let mut offset = header_size;
    for (size, png_bytes) in imagenes {
        let dim = if *size >= 256 {
            0u8
        } else {
            u8::try_from(*size).unwrap_or(0)
        };
        ico.push(dim);
        ico.push(dim);
        ico.push(0);
        ico.push(0);
        ico.extend_from_slice(&1u16.to_le_bytes());
        ico.extend_from_slice(&32u16.to_le_bytes());
        let len_u32 = u32::try_from(png_bytes.len()).unwrap_or(0);
        let off_u32 = u32::try_from(offset).unwrap_or(0);
        ico.extend_from_slice(&len_u32.to_le_bytes());
        ico.extend_from_slice(&off_u32.to_le_bytes());
        offset += png_bytes.len();
    }
    for (_, png_bytes) in imagenes {
        ico.extend_from_slice(png_bytes);
    }
    ico
}
