import { type RefObject, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";

const gap = 12;
const header = 56;

function clamp(value: number, low: number, high: number) {
  return Math.max(low, Math.min(value, high));
}

function place(plot: Element, tip: Element, x: number, y: number) {
  const chart = plot.getBoundingClientRect();
  const frame = (
    plot.closest("[data-chart-panel]") ??
    plot.closest("[data-chart-frame]") ??
    plot
  ).getBoundingClientRect();
  const { width, height } = tip.getBoundingClientRect();
  const page = document.documentElement.clientWidth;
  const beside = frame.right + gap;
  if (beside + width + gap <= page) {
    return {
      left: beside + window.scrollX,
      top:
        clamp(chart.top + y - height / 2, frame.top, frame.bottom - height) +
        window.scrollY,
    };
  }
  const above = frame.top - height - gap;
  const below = frame.bottom + gap;
  const top = [above, below, chart.top - height - gap].find(
    (edge) =>
      edge >= header + gap &&
      edge + height + gap <= document.documentElement.clientHeight,
  );
  return {
    left:
      clamp(chart.left + x - width / 2, gap, page - width - gap) +
      window.scrollX,
    top: (top ?? chart.bottom + gap) + window.scrollY,
  };
}

export function ChartTooltip({
  plot,
  x = 0,
  y = 0,
  title,
  rows,
}: {
  plot: RefObject<HTMLElement | null>;
  x?: number;
  y?: number;
  title: string;
  rows: [name: string, value: string][];
}) {
  const tip = useRef<HTMLDivElement>(null);
  const [position, setPosition] = useState({ left: 0, top: 0 });
  useLayoutEffect(() => {
    if (!plot.current || !tip.current) return;
    const next = place(plot.current, tip.current, x, y);
    setPosition((now) =>
      now.left === next.left && now.top === next.top ? now : next,
    );
  });
  return createPortal(
    <div
      ref={tip}
      aria-hidden="true"
      className="pointer-events-none absolute z-50 w-max rounded-lg border bg-fd-popover px-3 py-2 text-sm text-fd-popover-foreground shadow-md"
      style={position}
    >
      <p className="mb-1 font-semibold">{title}</p>
      <dl className="grid grid-cols-[auto_auto] gap-x-5 gap-y-0.5">
        {rows.map(([name, value]) => (
          <div key={name} className="contents">
            <dt className="text-fd-muted-foreground">{name}</dt>
            <dd className="text-end tabular-nums">{value}</dd>
          </div>
        ))}
      </dl>
    </div>,
    document.body,
  );
}
