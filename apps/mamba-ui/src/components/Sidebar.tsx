import type { ReactNode } from "react";
import {
  IconAudio,
  IconCapture,
  IconChevron,
  IconClips,
  IconScissors,
  IconSettings,
  IconSparkles,
} from "./Icons";
import type { StudioSection } from "../store/daemonStore";

interface SidebarProps {
  activeSection: StudioSection;
  collapsed: boolean;
  clipsCount: number;
  hasOpenClip: boolean;
  currentVersion: string;
  hasUpdateAvailable: boolean;
  onSelect: (section: StudioSection) => void;
  onToggleCollapse: () => void;
  onOpenOnboarding: () => void;
}

interface NavDef {
  id: StudioSection;
  label: string;
  icon: ReactNode;
  badge?: string;
}

/**
 * Barra lateral colapsable (`64 px` ↔ `220 px`) con navegación accesible por teclado.
 */
export function Sidebar({
  activeSection,
  collapsed,
  clipsCount,
  hasOpenClip,
  currentVersion,
  hasUpdateAvailable,
  onSelect,
  onToggleCollapse,
  onOpenOnboarding,
}: SidebarProps) {
  const items: NavDef[] = [
    { id: "captura", label: "Captura", icon: <IconCapture /> },
    { id: "audio", label: "Audio", icon: <IconAudio /> },
    {
      id: "clips",
      label: "Clips",
      icon: <IconClips />,
      badge: clipsCount > 0 ? String(clipsCount) : undefined,
    },
    {
      id: "trimmer",
      label: "Trimmer",
      icon: <IconScissors />,
      badge: hasOpenClip ? "Activo" : undefined,
    },
    { id: "ajustes", label: "Ajustes", icon: <IconSettings /> },
    {
      id: "novedades",
      label: "Novedades",
      icon: <IconSparkles />,
      badge: hasUpdateAvailable ? "Nueva" : undefined,
    },
  ];

  return (
    <aside
      aria-label="Barra lateral de Mamba Studio"
      className={`mamba-border-subtle mamba-transition flex min-h-0 shrink-0 flex-col justify-between overflow-y-auto border-r bg-surface p-2 ${
        collapsed ? "w-16" : "w-52"
      }`}
    >
      <div className="space-y-2">
        <div className="flex justify-end">
          <button
            type="button"
            onClick={onToggleCollapse}
            aria-expanded={!collapsed}
            aria-label={collapsed ? "Expandir barra lateral" : "Colapsar barra lateral"}
            className="mamba-transition inline-flex h-8 w-8 cursor-pointer items-center justify-center rounded-lg text-text-secondary hover:bg-elevated hover:text-text-primary"
          >
            <IconChevron collapsed={collapsed} />
          </button>
        </div>

        <nav aria-label="Principal">
          <ul className="space-y-1">
            {items.map((item) => {
              const activo = activeSection === item.id;
              return (
                <li key={item.id}>
                  <button
                    type="button"
                    aria-current={activo ? "page" : undefined}
                    aria-label={collapsed ? item.label : undefined}
                    onClick={() => onSelect(item.id)}
                    className={`mamba-transition flex min-h-10 w-full cursor-pointer items-center gap-3 rounded-lg border px-2.5 text-sm ${
                      collapsed ? "justify-center" : "justify-between"
                    } ${
                      activo
                        ? "mamba-border-venom bg-venom-soft font-semibold text-venom"
                        : "border-transparent text-text-secondary hover:bg-elevated hover:text-text-primary"
                    }`}
                  >
                    <span className="flex items-center gap-2.5">
                      {item.icon}
                      {collapsed ? null : <span>{item.label}</span>}
                    </span>
                    {!collapsed && item.badge ? (
                      <span className="mamba-tabular rounded-full bg-interactive px-2 py-0.5 text-[11px] text-text-secondary">
                        {item.badge}
                      </span>
                    ) : null}
                  </button>
                </li>
              );
            })}
          </ul>
        </nav>
      </div>

      <div className="shrink-0 space-y-2 pt-2">
        {!collapsed ? (
          <div className="mamba-border-subtle rounded-lg border bg-elevated p-2.5 text-[11px] text-text-secondary">
            <p className="font-semibold text-text-primary">0 MB WebView2 al jugar</p>
            <p className="mt-0.5 leading-snug text-text-muted">
              Al cerrar esta ventana, el daemon sigue grabando en segundo plano.
            </p>
          </div>
        ) : null}

        <button
          type="button"
          onClick={() => onSelect("novedades")}
          aria-label={
            hasUpdateAvailable
              ? `Versión v${currentVersion} — Nueva versión disponible`
              : `Versión v${currentVersion} — Ver novedades`
          }
          className={`mamba-transition mamba-border-subtle flex min-h-9 w-full cursor-pointer items-center rounded-lg border bg-elevated px-2.5 text-xs text-text-secondary hover:border-venom hover:text-text-primary ${
            collapsed ? "justify-center" : "justify-between"
          }`}
        >
          <span className="mamba-tabular font-semibold text-venom">v{currentVersion}</span>
          {collapsed ? null : (
            <span className={`text-[11px] ${hasUpdateAvailable ? "font-semibold text-warn" : "text-text-muted"}`}>
              {hasUpdateAvailable ? "Actualización ●" : "Novedades"}
            </span>
          )}
        </button>

        {!collapsed ? (
          <button
            type="button"
            onClick={onOpenOnboarding}
            className="mamba-transition w-full cursor-pointer rounded-lg px-2 py-1 text-left text-[11px] text-text-muted hover:bg-elevated hover:text-text-primary"
          >
            Asistente inicial (30s)
          </button>
        ) : null}
      </div>
    </aside>
  );
}
