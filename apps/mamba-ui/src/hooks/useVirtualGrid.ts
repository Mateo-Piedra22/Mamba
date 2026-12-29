/**
 * Hook de virtualización de grilla sin dependencias externas (soporta 2,000+ clips sin lag).
 *
 * Calcula filas visibles + overscan a partir del contenedor scrolleable para renderizar
 * únicamente las tarjetas necesarias en el DOM.
 */

import { useCallback, useEffect, useState, type RefObject } from "react";

interface UseVirtualGridOptions {
  itemCount: number;
  rowHeight: number;
  minColumnWidth: number;
  overscanRows?: number;
  containerRef: RefObject<HTMLDivElement | null>;
}

export interface VirtualGridWindow {
  columns: number;
  totalHeight: number;
  startIndex: number;
  endIndex: number;
  offsetTop: number;
  onScroll: () => void;
}

/** Calcula la ventana virtualizada de tarjetas visibles en una grilla responsiva. */
export function useVirtualGrid({
  itemCount,
  rowHeight,
  minColumnWidth,
  overscanRows = 2,
  containerRef,
}: UseVirtualGridOptions): VirtualGridWindow {
  const [viewportWidth, setViewportWidth] = useState(960);
  const [viewportHeight, setViewportHeight] = useState(640);
  const [scrollTop, setScrollTop] = useState(0);

  useEffect(() => {
    const el = containerRef.current;
    if (!el) {
      return undefined;
    }

    const syncSize = () => {
      if (el.clientWidth > 0) {
        setViewportWidth(el.clientWidth);
      }
      if (el.clientHeight > 0) {
        setViewportHeight(el.clientHeight);
      }
    };
    syncSize();

    if (typeof ResizeObserver === "undefined") {
      return undefined;
    }
    const observer = new ResizeObserver(syncSize);
    observer.observe(el);
    return () => {
      observer.disconnect();
    };
  }, [containerRef]);

  const onScroll = useCallback(() => {
    const el = containerRef.current;
    if (el) {
      setScrollTop(el.scrollTop);
    }
  }, [containerRef]);

  const columns = Math.max(1, Math.floor(viewportWidth / minColumnWidth));
  const totalRows = Math.ceil(itemCount / columns);
  const totalHeight = totalRows * rowHeight;

  const firstVisibleRow = Math.max(0, Math.floor(scrollTop / rowHeight) - overscanRows);
  const visibleRowCount = Math.ceil(viewportHeight / rowHeight) + overscanRows * 2 + 1;
  const lastVisibleRow = Math.min(totalRows, firstVisibleRow + visibleRowCount);

  const startIndex = firstVisibleRow * columns;
  const endIndex = Math.min(itemCount, lastVisibleRow * columns);
  const offsetTop = firstVisibleRow * rowHeight;

  return {
    columns,
    totalHeight,
    startIndex,
    endIndex,
    offsetTop,
    onScroll,
  };
}
