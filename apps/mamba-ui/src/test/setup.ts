import "@testing-library/jest-dom/vitest";

// Mock mínimo de CanvasRenderingContext2D para jsdom (pruebas de VuMeterCanvas y WaveformCanvas)
if (typeof HTMLCanvasElement !== "undefined") {
  Object.defineProperty(HTMLCanvasElement.prototype, "getContext", {
    configurable: true,
    value: () => ({
      clearRect: () => {},
      fillRect: () => {},
      fillStyle: "",
      globalAlpha: 1,
    }),
  });
}

// Soporte de showModal / close en HTMLDialogElement para jsdom
if (typeof HTMLDialogElement !== "undefined") {
  if (typeof HTMLDialogElement.prototype.showModal !== "function") {
    HTMLDialogElement.prototype.showModal = function showModal() {
      this.setAttribute("open", "");
    };
  }
  if (typeof HTMLDialogElement.prototype.close !== "function") {
    HTMLDialogElement.prototype.close = function close() {
      this.removeAttribute("open");
    };
  }
}
