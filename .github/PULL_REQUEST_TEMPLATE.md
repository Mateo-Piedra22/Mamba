## Resumen
Describe brevemente qué cambia este PR y por qué.

## Tipo de Cambio
- [ ] `feat` — Nueva funcionalidad
- [ ] `fivem` — Mejora / soporte específico de FiveM
- [ ] `perf` — Mejora de rendimiento / reducción de RAM o CPU
- [ ] `fix` — Corrección de bug
- [ ] `ui` — Cambios de interfaz / diseño
- [ ] `docs` — Documentación

## Checklist Obligatorio (ver `AGENTS.md` y `docs/05-PROTOCOLS-AND-STANDARDS.md`)
- [ ] `cargo fmt --check` y `cargo clippy --workspace --all-targets -- -D warnings` pasan sin advertencias
- [ ] Sin `.unwrap()` / `.expect()` nuevos en código de producción Rust
- [ ] Sin alocaciones ni mutex bloqueantes en hot paths de audio/video
- [ ] `pnpm typecheck` y `pnpm build` pasan sin errores (si aplica UI)
- [ ] Sin degradación en presupuestos de RAM / CPU / frames perdidos
- [ ] Actualizado `CHANGELOG.md` bajo `[Unreleased]` (si es visible para el usuario)
