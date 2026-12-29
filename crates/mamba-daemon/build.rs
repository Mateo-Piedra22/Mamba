//! Script de compilación de `mamba-daemon`.
//!
//! Rasteriza en tiempo de compilación los 3 íconos SVG oficiales de System Tray
//! (`assets/brand/mamba-tray-{idle,replay,recording}.svg`) a mapas BGRA de 32×32 px
//! para evitar cargar un parser SVG en la memoria RAM residente del daemon.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const ICON_SIZE: u32 = 32;

fn main() {
    let manifest_dir = match env::var("CARGO_MANIFEST_DIR") {
        Ok(dir) => PathBuf::from(dir),
        Err(err) => {
            println!("cargo:warning=No se pudo leer CARGO_MANIFEST_DIR: {err}");
            std::process::exit(1);
        }
    };
    let out_dir = match env::var("OUT_DIR") {
        Ok(dir) => PathBuf::from(dir),
        Err(err) => {
            println!("cargo:warning=No se pudo leer OUT_DIR: {err}");
            std::process::exit(1);
        }
    };

    let brand_dir = manifest_dir
        .join("..")
        .join("..")
        .join("assets")
        .join("brand");
    let iconos = [
        ("mamba-tray-idle.svg", "tray_idle_bgra.bin"),
        ("mamba-tray-replay.svg", "tray_replay_bgra.bin"),
        ("mamba-tray-recording.svg", "tray_recording_bgra.bin"),
    ];

    for (svg_name, bin_name) in iconos {
        let svg_path = brand_dir.join(svg_name);
        println!("cargo:rerun-if-changed={}", svg_path.display());

        let bgra = match rasterizar_svg_a_bgra(&svg_path) {
            Ok(bytes) => bytes,
            Err(err) => {
                println!(
                    "cargo:warning=Error al rasterizar {}: {err}",
                    svg_path.display()
                );
                std::process::exit(1);
            }
        };

        let out_path = out_dir.join(bin_name);
        if let Err(err) = fs::write(&out_path, bgra) {
            println!(
                "cargo:warning=Error al escribir {}: {err}",
                out_path.display()
            );
            std::process::exit(1);
        }
    }
}

fn rasterizar_svg_a_bgra(svg_path: &Path) -> Result<Vec<u8>, String> {
    let datos = fs::read(svg_path).map_err(|e| format!("lectura fallida: {e}"))?;
    let opts = resvg::usvg::Options::default();
    let tree =
        resvg::usvg::Tree::from_data(&datos, &opts).map_err(|e| format!("SVG inválido: {e}"))?;

    let mut pixmap = resvg::tiny_skia::Pixmap::new(ICON_SIZE, ICON_SIZE)
        .ok_or_else(|| "no se pudo crear pixmap 32x32".to_owned())?;

    let size = tree.size();
    let sx = ICON_SIZE as f32 / size.width();
    let sy = ICON_SIZE as f32 / size.height();
    let transform = resvg::tiny_skia::Transform::from_scale(sx, sy);

    resvg::render(&tree, transform, &mut pixmap.as_mut());

    // tiny-skia usa RGBA premultiplicado; Win32 DIBV5 / CreateIconIndirect espera BGRA.
    let rgba = pixmap.data();
    let mut bgra = Vec::with_capacity(rgba.len());
    for pixel in rgba.as_chunks::<4>().0 {
        let r = pixel[0];
        let g = pixel[1];
        let b = pixel[2];
        let a = pixel[3];
        bgra.push(b);
        bgra.push(g);
        bgra.push(r);
        bgra.push(a);
    }

    Ok(bgra)
}
