import { useEffect, useId, useRef, type ButtonHTMLAttributes, type ReactNode } from "react";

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
        <div className="min-w-0">
          <h2 className="font-display text-sm font-semibold tracking-wide text-text-primary uppercase">
            {title}
          </h2>
          {subtitle ? <p className="mt-0.5 text-xs text-text-secondary">{subtitle}</p> : null}
        </div>
        {badge ? <div className="shrink-0">{badge}</div> : null}
      </header>
      {children}
    </section>
  );
}

interface BadgeProps {
  tone?: SemanticTone;
  children: ReactNode;
  className?: string;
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
export function Badge({ tone = "neutral", children, className = "" }: BadgeProps) {
  return (
    <span
      className={`inline-flex max-w-full min-w-0 items-center gap-1.5 rounded-full border px-2.5 py-0.5 text-xs font-medium ${BADGE_CLASSES[tone]} ${className}`}
    >
      {children}
    </span>
  );
}

interface StatusDotProps {
  tone: SemanticTone;
  label: string;
  pulse?: boolean;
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
export function StatusDot({ tone, label, pulse = false }: StatusDotProps) {
  return (
    <span
      aria-label={label}
      className={`inline-block h-2 w-2 rounded-full ${DOT_CLASSES[tone]} ${pulse ? "mamba-pulse" : ""}`}
    />
  );
}

interface KbdProps {
  children: ReactNode;
}

/** Atajo de teclado estilizado con tipografía monospace tabular. */
export function Kbd({ children }: KbdProps) {
  return <kbd className="mamba-kbd">{children}</kbd>;
}

interface ActionButtonProps extends ButtonHTMLAttributes<HTMLButtonElement> {
  variant?: "primary" | "secondary" | "danger" | "ghost";
  size?: "sm" | "md";
}

const BUTTON_CLASSES: Record<"primary" | "secondary" | "danger" | "ghost", string> = {
  primary:
    "bg-venom text-text-inverse hover:bg-venom-hover active:bg-venom-active border-transparent font-semibold",
  secondary:
    "bg-interactive text-text-primary hover:bg-interactive-hover mamba-border-strong font-medium",
  danger: "bg-rec text-text-primary hover:bg-rec-hover border-transparent font-semibold",
  ghost:
    "bg-transparent text-text-secondary hover:bg-elevated hover:text-text-primary border-transparent font-medium",
};

const BUTTON_SIZES: Record<"sm" | "md", string> = {
  sm: "min-h-8 px-2.5 py-1 text-xs",
  md: "min-h-9 px-3.5 py-2 text-sm",
};

/** Botón accesible con área de toque WCAG 2.2 AA+ (`>= 32px`) y estados de foco. */
export function ActionButton({
  variant = "secondary",
  size = "md",
  className = "",
  type = "button",
  ...rest
}: ActionButtonProps) {
  return (
    <button
      type={type}
      className={`mamba-transition inline-flex cursor-pointer items-center justify-center gap-2 rounded-lg border disabled:cursor-not-allowed disabled:opacity-50 ${BUTTON_CLASSES[variant]} ${BUTTON_SIZES[size]} ${className}`}
      {...rest}
    />
  );
}

interface ToggleSwitchProps {
  label: string;
  description?: string;
  checked: boolean;
  onChange: (checked: boolean) => void;
  disabled?: boolean;
}

/** Interruptor accesible nativo (`<input type="checkbox" role="switch">`). */
export function ToggleSwitch({
  label,
  description,
  checked,
  onChange,
  disabled = false,
}: ToggleSwitchProps) {
  const id = useId();
  const descId = useId();

  return (
    <div className="flex items-center justify-between gap-3">
      <div className="min-w-0">
        <label htmlFor={id} className="cursor-pointer text-xs font-medium text-text-primary">
          {label}
        </label>
        {description ? (
          <p id={descId} className="text-[11px] text-text-muted">
            {description}
          </p>
        ) : null}
      </div>
      <label
        htmlFor={id}
        className={`relative inline-flex h-6 w-11 shrink-0 cursor-pointer items-center rounded-full border p-0.5 mamba-transition ${
          checked
            ? "mamba-border-venom bg-venom-soft"
            : "mamba-border-strong bg-interactive"
        } ${disabled ? "cursor-not-allowed opacity-50" : ""}`}
      >
        <input
          id={id}
          type="checkbox"
          role="switch"
          checked={checked}
          disabled={disabled}
          aria-describedby={description ? descId : undefined}
          onChange={(e) => onChange(e.target.checked)}
          className="sr-only"
        />
        <span
          aria-hidden="true"
          className={`inline-block h-4 w-4 rounded-full mamba-transition ${
            checked ? "translate-x-5 bg-venom" : "translate-x-0 bg-text-secondary"
          }`}
        />
      </label>
    </div>
  );
}

interface ModalDialogProps {
  open: boolean;
  title: string;
  subtitle?: string;
  onClose: () => void;
  dismissible?: boolean;
  children: ReactNode;
  footer?: ReactNode;
}

/**
 * Diálogo modal accesible basado en el elemento nativo `<dialog>` (`showModal()`).
 *
 * Delega el bloqueo inerte del fondo, contención de foco y cierre con `Esc` al navegador
 * sin focus-traps manuales ni atributos redundantes (`role="dialog"`/`aria-modal`).
 */
export function ModalDialog({
  open,
  title,
  subtitle,
  onClose,
  dismissible = true,
  children,
  footer,
}: ModalDialogProps) {
  const dialogRef = useRef<HTMLDialogElement | null>(null);
  const titleId = useId();

  useEffect(() => {
    const dialog = dialogRef.current;
    if (!dialog) {
      return;
    }
    if (open) {
      if (!dialog.open) {
        if (typeof dialog.showModal === "function") {
          dialog.showModal();
        } else {
          dialog.setAttribute("open", "");
        }
      }
    } else if (dialog.open) {
      if (typeof dialog.close === "function") {
        dialog.close();
      } else {
        dialog.removeAttribute("open");
      }
    }
  }, [open]);

  if (!open) {
    return null;
  }

  return (
    <dialog
      ref={dialogRef}
      aria-labelledby={titleId}
      onCancel={(e) => {
        if (!dismissible) {
          e.preventDefault();
          return;
        }
        e.preventDefault();
        onClose();
      }}
    >
      <div className="flex flex-col">
        <header className="mamba-border-subtle flex items-start justify-between gap-4 border-b px-5 py-4">
          <div>
            <h1 id={titleId} className="font-display text-base font-bold text-text-primary">
              {title}
            </h1>
            {subtitle ? <p className="mt-0.5 text-xs text-text-secondary">{subtitle}</p> : null}
          </div>
          {dismissible ? (
            <button
              type="button"
              onClick={onClose}
              aria-label="Cerrar ventana modal"
              className="mamba-transition inline-flex h-8 w-8 cursor-pointer items-center justify-center rounded-lg text-text-secondary hover:bg-elevated hover:text-text-primary"
            >
              ×
            </button>
          ) : null}
        </header>
        <div className="max-h-[70vh] overflow-y-auto px-5 py-4">{children}</div>
        {footer ? (
          <footer className="mamba-border-subtle flex items-center justify-end gap-2 border-t bg-elevated px-5 py-3">
            {footer}
          </footer>
        ) : null}
      </div>
    </dialog>
  );
}
