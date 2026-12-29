import type { ButtonHTMLAttributes, ReactNode } from "react";

/** Variante semántica basada estrictamente en `styles/tokens.css`. */
export type SemanticTone = "neutral" | "venom" | "rec" | "warn" | "info" | "fivem";

interface PanelProps {
  title: string;
  subtitle?: string;
  badge?: ReactNode;
  children: ReactNode;
  className?: string;
}

/** Tarjeta/panel industrial Obsidian & Venom. */
export function Panel({ title, subtitle, badge, children, className = "" }: PanelProps) {
  return (
    <section
      className={`mamba-border-default mamba-card-shadow rounded-xl border bg-surface p-4 ${className}`}
    >
      <header className="mb-3 flex items-start justify-between gap-3">
        <div>
          <h2 className="font-display text-sm font-semibold tracking-wide text-text-primary uppercase">
            {title}
          </h2>
          {subtitle ? <p className="mt-0.5 text-xs text-text-secondary">{subtitle}</p> : null}
        </div>
        {badge ? <div>{badge}</div> : null}
      </header>
      {children}
    </section>
  );
}

interface BadgeProps {
  tone?: SemanticTone;
  children: ReactNode;
}

const BADGE_CLASSES: Record<SemanticTone, string> = {
  neutral: "bg-interactive text-text-secondary mamba-border-default",
  venom: "bg-venom-soft text-venom mamba-border-venom",
  rec: "bg-rec-soft text-rec mamba-border-rec",
  warn: "bg-warn-soft text-warn mamba-border-default",
  info: "bg-info-soft text-info mamba-border-default",
  fivem: "bg-fivem-soft text-fivem mamba-border-default",
};

/** Etiqueta compacta con semántica cromática oficial. */
export function Badge({ tone = "neutral", children }: BadgeProps) {
  return (
    <span
      className={`inline-flex items-center gap-1.5 rounded-full border px-2.5 py-0.5 text-xs font-medium ${BADGE_CLASSES[tone]}`}
    >
      {children}
    </span>
  );
}

interface StatusDotProps {
  tone: SemanticTone;
  label: string;
}

const DOT_CLASSES: Record<SemanticTone, string> = {
  neutral: "bg-text-muted",
  venom: "bg-venom",
  rec: "bg-rec",
  warn: "bg-warn",
  info: "bg-info",
  fivem: "bg-fivem",
};

/** Indicador circular accesible de estado vivo. */
export function StatusDot({ tone, label }: StatusDotProps) {
  return <span aria-label={label} className={`inline-block h-2 w-2 rounded-full ${DOT_CLASSES[tone]}`} />;
}

interface KbdProps {
  children: ReactNode;
}

/** Atajo de teclado estilizado con tipografía monospace tabular. */
export function Kbd({ children }: KbdProps) {
  return <kbd className="mamba-kbd">{children}</kbd>;
}

interface ActionButtonProps extends ButtonHTMLAttributes<HTMLButtonElement> {
  variant?: "primary" | "secondary" | "danger";
}

const BUTTON_CLASSES: Record<"primary" | "secondary" | "danger", string> = {
  primary:
    "bg-venom text-text-inverse hover:bg-venom-hover active:bg-venom-active border-transparent font-semibold",
  secondary:
    "bg-interactive text-text-primary hover:bg-interactive-hover mamba-border-strong font-medium",
  danger: "bg-rec text-text-primary hover:bg-rec-hover border-transparent font-semibold",
};

/** Botón accesible con estados de foco WCAG 2.2 AA+. */
export function ActionButton({
  variant = "secondary",
  className = "",
  type = "button",
  ...rest
}: ActionButtonProps) {
  return (
    <button
      type={type}
      className={`mamba-transition inline-flex cursor-pointer items-center justify-center gap-2 rounded-lg border px-3.5 py-2 text-sm disabled:cursor-not-allowed disabled:opacity-50 ${BUTTON_CLASSES[variant]} ${className}`}
      {...rest}
    />
  );
}
