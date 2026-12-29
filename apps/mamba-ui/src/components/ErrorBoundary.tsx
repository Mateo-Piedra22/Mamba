import { Component, type ErrorInfo, type ReactNode } from "react";

interface ErrorBoundaryProps {
  children: ReactNode;
}

interface ErrorBoundaryState {
  hasError: boolean;
  errorMessage: string;
}

/**
 * Límite de error explícito para evitar pantallas en blanco en `mamba-ui`
 * sin afectar nunca la ejecución de `mamba-daemon.exe`.
 */
export class ErrorBoundary extends Component<ErrorBoundaryProps, ErrorBoundaryState> {
  override state: ErrorBoundaryState = {
    hasError: false,
    errorMessage: "",
  };

  static getDerivedStateFromError(error: Error): ErrorBoundaryState {
    return {
      hasError: true,
      errorMessage: error.message || "Error inesperado en la interfaz de Mamba Studio.",
    };
  }

  override componentDidCatch(error: Error, info: ErrorInfo): void {
    console.error("Error capturado por ErrorBoundary de Mamba Studio:", error, info);
  }

  private readonly reintentar = (): void => {
    this.setState({ hasError: false, errorMessage: "" });
  };

  override render(): ReactNode {
    if (this.state.hasError) {
      return (
        <main
          role="alert"
          className="flex min-h-screen flex-col items-center justify-center bg-canvas p-6 text-text-primary"
        >
          <section className="mamba-border-rec mamba-card-shadow max-w-lg rounded-xl border bg-surface p-6">
            <h1 className="font-display text-lg font-semibold text-rec">
              Ocurrió un error en Mamba Studio
            </h1>
            <p className="mt-2 text-sm text-text-secondary">
              El daemon en segundo plano sigue funcionando con normalidad y tus grabaciones están
              a salvo. Podés recargar la vista para continuar.
            </p>
            <p className="mamba-tabular mt-3 rounded-md bg-elevated px-3 py-2 text-xs text-text-muted">
              {this.state.errorMessage}
            </p>
            <button
              type="button"
              onClick={this.reintentar}
              className="mamba-transition mt-4 cursor-pointer rounded-md bg-venom px-4 py-2 text-sm font-semibold text-text-inverse hover:bg-venom-hover"
            >
              Reintentar vista
            </button>
          </section>
        </main>
      );
    }

    return this.props.children;
  }
}
