//! Parser estructurado de `CHANGELOG.md` y caché offline `changelog-history.json`.
//!
//! Convierte las secciones Keep a Changelog en [`ReleaseManifest`] categorizados
//! (`fivem`, `feature`, `perf` con `metric_badge`, `fix`) listos para el visor editorial
//! "Obsidian & Venom" incluso sin conexión a internet.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use mamba_common::config::UpdateChannel;
use mamba_common::error::MambaError;
use mamba_common::updater_ipc::{
    ChangelogCategory, ChangelogItem, ChangelogSection, ReleaseManifest,
};

/// `CHANGELOG.md` embebido en compilación para garantizar historial offline desde el primer arranque.
const EMBEDDED_CHANGELOG_MD: &str = include_str!("../../../CHANGELOG.md");

/// Devuelve el historial estructurado generado a partir del `CHANGELOG.md` embebido.
#[must_use]
pub fn historial_embebido() -> Vec<ReleaseManifest> {
    parsear_changelog_markdown(EMBEDDED_CHANGELOG_MD)
}

/// Parsea un documento `CHANGELOG.md` (Keep a Changelog en español) a una lista de
/// [`ReleaseManifest`] ordenados tal como aparecen en el archivo (más reciente primero).
#[must_use]
pub fn parsear_changelog_markdown(markdown: &str) -> Vec<ReleaseManifest> {
    let mut releases = Vec::new();
    let mut current: Option<ReleaseManifest> = None;
    let mut current_section_cat: Option<(ChangelogCategory, String)> = None;

    for raw_line in markdown.lines() {
        let line = raw_line.trim();
        if let Some(rest) = line.strip_prefix("## ") {
            if let Some(prev) = current.take() {
                releases.push(finalizar_manifiesto(prev));
            }
            current_section_cat = None;
            current = Some(iniciar_manifiesto_desde_encabezado(rest));
            continue;
        }

        let Some(manifest) = current.as_mut() else {
            continue;
        };

        if let Some(sub) = line.strip_prefix("### ") {
            let (cat, label) = clasificar_subseccion(sub);
            current_section_cat = Some((cat, label));
            continue;
        }

        if let Some(bullet) = line.strip_prefix("- ") {
            let (title, detail, metric_badge) = parsear_item_vinieta(bullet);
            let (cat, label) = determinar_categoria_item(&title, &detail, &current_section_cat);

            if manifest.highlights.len() < 3 && !title.is_empty() {
                let resumen = if detail.is_empty() {
                    title.clone()
                } else {
                    format!("{title}: {detail}")
                };
                manifest.highlights.push(recortar_texto(&resumen, 150));
            }

            agregar_item_a_seccion(
                &mut manifest.sections,
                cat,
                &label,
                ChangelogItem {
                    title,
                    detail,
                    metric_badge,
                },
            );
        }
    }

    if let Some(last) = current.take() {
        releases.push(finalizar_manifiesto(last));
    }

    releases
        .into_iter()
        .filter(|r| !r.sections.is_empty() || !r.highlights.is_empty())
        .collect()
}

/// Carga `changelog-history.json` desde disco; si no existe o está vacío devuelve el historial embebido.
pub fn cargar_historial_offline(history_path: &Path) -> Result<Vec<ReleaseManifest>, MambaError> {
    if !history_path.is_file() {
        return Ok(historial_embebido());
    }
    let raw = fs::read_to_string(history_path).map_err(|source| MambaError::Io {
        contexto: format!("leer historial offline {}", history_path.display()),
        source,
    })?;
    let mut parsed: Vec<ReleaseManifest> =
        serde_json::from_str(&raw).map_err(|e| MambaError::Serializacion {
            detalle: format!("changelog-history.json inválido: {e}"),
        })?;
    if parsed.is_empty() {
        parsed = historial_embebido();
    }
    Ok(parsed)
}

/// Fusiona un manifiesto nuevo (ej. recibido desde `latest.json` o embebido) dentro de
/// `changelog-history.json` sin duplicar versiones y persiste de forma atómica.
pub fn fusionar_y_guardar_historial(
    history_path: &Path,
    nuevos: &[ReleaseManifest],
) -> Result<Vec<ReleaseManifest>, MambaError> {
    let mut existentes = if history_path.is_file() {
        cargar_historial_offline(history_path).unwrap_or_else(|_| historial_embebido())
    } else {
        historial_embebido()
    };

    for entrada in nuevos {
        if let Some(pos) = existentes.iter().position(|e| e.version == entrada.version) {
            existentes[pos] = entrada.clone();
        } else {
            existentes.insert(0, entrada.clone());
        }
    }

    // Ordenar versiones semánticas válidas de mayor a menor conservando entradas especiales al final
    existentes.sort_by(|a, b| {
        let va = semver::Version::parse(a.version.trim_start_matches('v')).ok();
        let vb = semver::Version::parse(b.version.trim_start_matches('v')).ok();
        match (va, vb) {
            (Some(x), Some(y)) => y.cmp(&x),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => b.pub_date.cmp(&a.pub_date),
        }
    });

    if let Some(parent) = history_path.parent() {
        fs::create_dir_all(parent).map_err(|source| MambaError::Io {
            contexto: format!("crear carpeta para historial {}", parent.display()),
            source,
        })?;
    }

    let json =
        serde_json::to_string_pretty(&existentes).map_err(|e| MambaError::Serializacion {
            detalle: format!("serializar changelog-history.json: {e}"),
        })?;
    let tmp = history_path.with_extension("json.tmp");
    fs::write(&tmp, json).map_err(|source| MambaError::Io {
        contexto: format!("escribir historial temporal {}", tmp.display()),
        source,
    })?;
    if history_path.exists() {
        let _ = fs::remove_file(history_path);
    }
    fs::rename(&tmp, history_path).map_err(|source| MambaError::Io {
        contexto: format!("guardar historial offline {}", history_path.display()),
        source,
    })?;

    Ok(existentes)
}

fn iniciar_manifiesto_desde_encabezado(header: &str) -> ReleaseManifest {
    let mut version = "1.0.0".to_owned();
    let mut pub_date = "2026-12-29T18:00:00Z".to_owned();
    let mut headline = header.trim().to_owned();

    if let Some(after_open) = header.strip_prefix('[')
        && let Some(close_idx) = after_open.find(']')
    {
        let raw_ver = after_open[..close_idx].trim();
        let resto = after_open[close_idx + 1..].trim();
        if raw_ver.eq_ignore_ascii_case("Unreleased") {
            version = env!("CARGO_PKG_VERSION").to_owned();
        } else {
            version = raw_ver.trim_start_matches('v').to_owned();
        }

        let limpio = resto.trim_start_matches('—').trim_start_matches('-').trim();
        // Detectar fecha inicial YYYY-MM-DD
        if limpio.len() >= 10
            && limpio.as_bytes()[4] == b'-'
            && limpio.as_bytes()[7] == b'-'
            && limpio[..4].bytes().all(|b| b.is_ascii_digit())
        {
            pub_date = format!("{}T18:00:00Z", &limpio[..10]);
            let titulo_extra = limpio[10..]
                .trim()
                .trim_start_matches('—')
                .trim_start_matches('-')
                .trim();
            headline = if titulo_extra.is_empty() {
                format!("Mamba v{version}")
            } else {
                titulo_extra.to_owned()
            };
        } else if !limpio.is_empty() {
            headline = limpio.to_owned();
        } else {
            headline = format!("Mamba v{version}");
        }
    }

    let channel = if version.contains('-') {
        UpdateChannel::Beta
    } else {
        UpdateChannel::Stable
    };

    ReleaseManifest {
        version,
        channel,
        pub_date,
        min_os_build: 19041,
        headline,
        highlights: Vec::new(),
        sections: Vec::new(),
        platforms: BTreeMap::new(),
    }
}

fn finalizar_manifiesto(mut manifest: ReleaseManifest) -> ReleaseManifest {
    if manifest.headline.is_empty() {
        manifest.headline = format!("Mamba v{}", manifest.version);
    }
    manifest
}

fn clasificar_subseccion(sub: &str) -> (ChangelogCategory, String) {
    let lower = sub.to_ascii_lowercase();
    if lower.contains("fivem") {
        (ChangelogCategory::Fivem, "FiveM".to_owned())
    } else if lower.contains("rendimiento") || lower.contains("perf") || lower.contains("benchmark")
    {
        (ChangelogCategory::Perf, "Rendimiento".to_owned())
    } else if lower.contains("correc") || lower.contains("fix") || lower.contains("seguridad") {
        (ChangelogCategory::Fix, "Correcciones".to_owned())
    } else {
        (ChangelogCategory::Feature, "Nuevo".to_owned())
    }
}

fn determinar_categoria_item(
    title: &str,
    detail: &str,
    sub: &Option<(ChangelogCategory, String)>,
) -> (ChangelogCategory, String) {
    let combinado = format!("{title} {detail}").to_ascii_lowercase();
    if let Some((cat, label)) = sub {
        if *cat == ChangelogCategory::Feature && combinado.contains("fivem") {
            return (ChangelogCategory::Fivem, "FiveM".to_owned());
        }
        return (*cat, label.clone());
    }
    if combinado.contains("fivem") {
        (ChangelogCategory::Fivem, "FiveM".to_owned())
    } else if combinado.contains("ram") || combinado.contains("cpu") || combinado.contains("mb") {
        (ChangelogCategory::Perf, "Rendimiento".to_owned())
    } else if combinado.contains("fix") || combinado.contains("corrig") {
        (ChangelogCategory::Fix, "Correcciones".to_owned())
    } else {
        (ChangelogCategory::Feature, "Nuevo".to_owned())
    }
}

fn parsear_item_vinieta(bullet: &str) -> (String, String, Option<String>) {
    let limpio = bullet.trim();
    let metric_badge = extraer_metric_badge(limpio);
    let sin_metrica = if let Some(badge) = &metric_badge {
        limpio.replace(&format!("[{badge}]"), "").trim().to_owned()
    } else {
        limpio.to_owned()
    };

    // Formato habitual: **Título**: detalle
    if let Some(after) = sin_metrica.strip_prefix("**")
        && let Some(end_bold) = after.find("**")
    {
        let title = after[..end_bold].trim().trim_end_matches(':').to_owned();
        let detail = after[end_bold + 2..]
            .trim()
            .trim_start_matches(':')
            .trim()
            .to_owned();
        return (title, detail, metric_badge);
    }

    if let Some((izq, der)) = sin_metrica.split_once(':') {
        return (izq.trim().to_owned(), der.trim().to_owned(), metric_badge);
    }

    (sin_metrica, String::new(), metric_badge)
}

fn extraer_metric_badge(texto: &str) -> Option<String> {
    // 1. Etiqueta explícita `[metric: ...]` o `[... MB / % CPU / ms]`
    let mut cursor = texto;
    while let Some(open) = cursor.find('[') {
        let rest = &cursor[open + 1..];
        let Some(close) = rest.find(']') else {
            break;
        };
        let contenido = rest[..close].trim();
        let lower = contenido.to_ascii_lowercase();
        if lower.contains("mb")
            || lower.contains("cpu")
            || lower.contains("ms")
            || lower.contains("ram")
            || lower.contains("fps")
            || lower.contains("kb")
        {
            return Some(contenido.to_owned());
        }
        cursor = &rest[close + 1..];
    }

    // 2. Patrones comunes de métricas en negrita (`**5.82 MB Private**`, `**0.17 % CPU**`)
    let mut bold_cursor = texto;
    while let Some(start) = bold_cursor.find("**") {
        let rest = &bold_cursor[start + 2..];
        let Some(end) = rest.find("**") else {
            break;
        };
        let seg = rest[..end].trim();
        let lower = seg.to_ascii_lowercase();
        if seg.len() <= 24
            && seg.bytes().any(|b| b.is_ascii_digit())
            && (lower.contains("mb")
                || lower.contains("% cpu")
                || lower.contains("ms")
                || lower.contains("fps"))
        {
            return Some(seg.to_owned());
        }
        bold_cursor = &rest[end + 2..];
    }

    None
}

fn agregar_item_a_seccion(
    sections: &mut Vec<ChangelogSection>,
    category: ChangelogCategory,
    label: &str,
    item: ChangelogItem,
) {
    if let Some(sec) = sections.iter_mut().find(|s| s.category == category) {
        sec.items.push(item);
    } else {
        sections.push(ChangelogSection {
            category,
            label: label.to_owned(),
            items: vec![item],
        });
    }
}

fn recortar_texto(texto: &str, max_chars: usize) -> String {
    let clean = texto.replace("**", "").replace('`', "");
    if clean.chars().count() <= max_chars {
        return clean;
    }
    let mut out: String = clean.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsea_changelog_markdown_en_secciones_categorizadas_y_metric_badges() {
        let md = r#"
# Changelog

## [1.0.0] - 2026-12-29 — Lanzamiento Oficial v1.0.0

### FiveM
- **Re-enganche ChromeBrowser**: Recupera radios NUI automáticamente [< 150 ms]

### Nuevo
- **Auto-Updater Ed25519**: Actualizaciones verificadas con firma digital y respaldo automático.

### Rendimiento
- **Consumo en reposo**: Daemon residente optimizado en System Tray [-4.2 MB RAM]

### Correcciones
- **Fix HDR en recorte**: Corrige exposición al exportar clips con Windows Auto-HDR.
"#;

        let parsed = parsear_changelog_markdown(md);
        assert_eq!(parsed.len(), 1);
        let rel = &parsed[0];
        assert_eq!(rel.version, "1.0.0");
        assert_eq!(rel.channel, UpdateChannel::Stable);
        assert_eq!(rel.headline, "Lanzamiento Oficial v1.0.0");
        assert_eq!(rel.sections.len(), 4);

        let perf = rel
            .sections
            .iter()
            .find(|s| s.category == ChangelogCategory::Perf);
        assert!(perf.is_some());
        if let Some(p) = perf {
            assert_eq!(p.items[0].metric_badge.as_deref(), Some("-4.2 MB RAM"));
        }
    }

    #[test]
    fn historial_embebido_contiene_entradas_y_persiste_offline() {
        let emb = historial_embebido();
        assert!(!emb.is_empty());

        let tmp = std::env::temp_dir().join("mamba_test_changelog_history.json");
        let _ = fs::remove_file(&tmp);

        let merged = fusionar_y_guardar_historial(&tmp, &emb);
        assert!(merged.is_ok());
        let reloaded = cargar_historial_offline(&tmp);
        assert!(reloaded.is_ok());
        if let Ok(list) = reloaded {
            assert!(!list.is_empty());
        }

        let _ = fs::remove_file(&tmp);
    }
}
