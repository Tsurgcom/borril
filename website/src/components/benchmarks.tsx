import { Tabs } from "@base-ui/react/tabs";
import { type ReactNode, useId, useRef, useState } from "react";
import {
  CartesianGrid,
  Legend,
  Line,
  LineChart as RechartsLineChart,
  ResponsiveContainer,
  Tooltip,
  XAxis,
  YAxis,
} from "recharts";
import { ChartTooltip } from "@/components/chart-tooltip";
import { DotPattern } from "@/components/dots";
import * as data from "@/lib/benchmarks";
import { cn } from "@/lib/cn";

const barCharts = {
  memory: data.memory,
  cpu: data.cpu,
  single: data.single,
  sandboxed: data.sandboxed,
  history: data.history,
};

const lineCharts = { growth: data.growth, context: data.context };

const tabs = [
  { label: "Memory", chart: "memory" },
  { label: "CPU", chart: "cpu" },
  { label: "One agent", chart: "single" },
  { label: "Sandboxes", chart: "sandboxed" },
  { label: "Long history", chart: "history" },
] as const;

const teal = "var(--color-fd-primary)";
const muted = "var(--color-fd-muted-foreground)";
const axis = {
  axisLine: false,
  tickLine: false,
  tick: { fill: muted, fontSize: 14 },
};
const strokes: Record<string, { stroke: string; strokeDasharray?: string }> = {
  Borril: { stroke: teal },
  Codex: { stroke: muted, strokeDasharray: "8 4" },
  "Pi Durable": { stroke: muted, strokeDasharray: "2 4" },
  fx: { stroke: muted, strokeDasharray: "12 4 2 4" },
  eve: { stroke: muted },
};
const plain = "h-full [&_.recharts-surface]:outline-none";

function Heading({ title, note }: { title: string; note?: string }) {
  return (
    <figcaption className="mb-4">
      <span className="block text-lg font-semibold">{title}</span>
      {note && (
        <span className="block text-sm text-fd-muted-foreground">{note}</span>
      )}
    </figcaption>
  );
}

export function BarChart({
  chart,
  hideNote = false,
  className,
}: {
  chart: keyof typeof barCharts;
  hideNote?: boolean;
  className?: string;
}) {
  const { title, note, rows } = barCharts[chart];
  const dither = useId();
  const plot = useRef<HTMLUListElement>(null);
  const [hovered, setHovered] = useState<{
    row: data.Bar;
    x: number;
    y: number;
  } | null>(null);
  const pitch = Math.min(56, 252 / rows.length);
  const longest = Math.max(...rows.map(({ value }) => value));
  return (
    <figure
      data-chart-frame
      className={cn("not-prose tabular-nums", className)}
    >
      <Heading title={title} note={hideNote ? undefined : note} />
      <ul ref={plot} className="text-base leading-none">
        {rows.map((row, index) => (
          <li
            key={row.name}
            className="flex items-center hover:bg-fd-accent"
            style={{ height: pitch }}
            onMouseMove={(event) => {
              const box = plot.current?.getBoundingClientRect();
              if (box)
                setHovered({
                  row,
                  x: event.clientX - box.left,
                  y: event.clientY - box.top,
                });
            }}
            onMouseLeave={() => setHovered(null)}
          >
            <span
              className={cn(
                "w-23 shrink-0",
                row.name === "Borril" && "font-semibold",
              )}
            >
              {row.name}
            </span>
            <span className="flex min-w-0 flex-1 items-center pe-20">
              <span
                className="min-w-1 shrink-0"
                style={{ width: `${(row.value / longest) * 100}%` }}
              >
                <svg
                  aria-hidden="true"
                  className={cn(
                    "block w-full min-w-1 supports-[width:round(1px,1px)]:w-[round(100%,4px)]",
                    pitch > 40 ? "h-8" : "h-6",
                  )}
                >
                  <defs>
                    <DotPattern id={`${dither}-${index}`} fill={muted} />
                  </defs>
                  <rect
                    width="100%"
                    height="100%"
                    fill={muted}
                    fillOpacity={0.14}
                  />
                  <rect
                    width="100%"
                    height="100%"
                    fill={
                      row.name === "Borril" ? teal : `url(#${dither}-${index})`
                    }
                  />
                </svg>
              </span>
              <span className="ms-2.5 shrink-0 whitespace-nowrap">
                {row.label}
              </span>
            </span>
          </li>
        ))}
      </ul>
      {hovered && (
        <ChartTooltip
          plot={plot}
          x={hovered.x}
          y={hovered.y}
          title={hovered.row.name}
          rows={hovered.row.details}
        />
      )}
    </figure>
  );
}

export function LineChart({
  chart,
  className,
}: {
  chart: keyof typeof lineCharts;
  className?: string;
}) {
  const { title, note, x, unit, ticks, series, points } = lineCharts[chart];
  const plot = useRef<HTMLDivElement>(null);
  const measured = (point: (typeof points)[number]) =>
    series.flatMap((name): [string, string][] =>
      point[name] === undefined
        ? []
        : [[name, `${point[name].toLocaleString("en-US")} ${unit}`]],
    );
  const compact = (value: number) =>
    value >= 10_000 ? `${value / 1000}k` : value.toLocaleString("en-US");
  return (
    <figure
      data-chart-frame
      className={cn("not-prose tabular-nums", className)}
    >
      <Heading title={title} note={note} />
      <ul className="sr-only">
        {points.map((point) => (
          <li key={point.x}>
            {compact(point.x)} {x.unit}:{" "}
            {measured(point)
              .map((entry) => entry.join(" "))
              .join(", ")}
          </li>
        ))}
      </ul>
      <div ref={plot} aria-hidden="true" className="h-80">
        <ResponsiveContainer initialDimension={{ width: 600, height: 288 }}>
          <RechartsLineChart
            data={points}
            accessibilityLayer={false}
            margin={{ top: 8, right: 24, bottom: 0, left: 0 }}
            className={plain}
          >
            <CartesianGrid vertical={false} stroke="var(--color-fd-border)" />
            <XAxis
              {...axis}
              type="number"
              dataKey="x"
              domain={[x.ticks[0], x.ticks[x.ticks.length - 1]]}
              ticks={x.ticks}
              tickFormatter={compact}
              tickMargin={8}
            />
            <YAxis
              {...axis}
              width={78}
              domain={[0, ticks[ticks.length - 1]]}
              ticks={ticks}
              tickFormatter={(value) =>
                value ? `${value.toLocaleString("en-US")}\u00a0${unit}` : "0"
              }
            />
            <Tooltip
              cursor={{ stroke: muted, strokeDasharray: "2 4" }}
              content={({ active, payload, coordinate }) => {
                const point: (typeof points)[number] | undefined =
                  payload?.[0]?.payload;
                return active && point ? (
                  <ChartTooltip
                    plot={plot}
                    x={coordinate?.x}
                    y={coordinate?.y}
                    title={`${compact(point.x)} ${x.unit}`}
                    rows={measured(point)}
                  />
                ) : null;
              }}
            />
            {series.length > 1 && (
              <Legend
                iconType="plainline"
                itemSorter={null}
                wrapperStyle={{ paddingTop: 12, fontSize: 14 }}
                formatter={(name) => (
                  <span className="mr-3 text-fd-foreground">{name}</span>
                )}
              />
            )}
            {series.map((name) => (
              <Line
                key={name}
                dataKey={name}
                {...strokes[name]}
                strokeWidth={name === "Borril" ? 2.5 : 1.5}
                type="linear"
                dot={false}
                connectNulls
                activeDot={{ r: 4, fill: strokes[name].stroke, stroke: "none" }}
                animationDuration={500}
              />
            ))}
          </RechartsLineChart>
        </ResponsiveContainer>
      </div>
    </figure>
  );
}

export function BenchmarkPanel({ children }: { children: ReactNode }) {
  const [chart, setChart] = useState<(typeof tabs)[number]["chart"]>("memory");
  return (
    <Tabs.Root
      value={chart}
      onValueChange={setChart}
      data-chart-panel
      className="flex min-w-0 flex-col overflow-hidden rounded-xl border bg-fd-card"
    >
      <Tabs.List
        aria-label="Benchmarks"
        className="flex overflow-x-auto border-b px-3 text-fd-muted-foreground [scrollbar-width:none]"
      >
        {tabs.map(({ label, chart }) => (
          <Tabs.Tab
            key={chart}
            value={chart}
            className="group relative cursor-pointer whitespace-nowrap px-3 py-3 text-[0.9375rem] font-medium transition-colors -outline-offset-2 hover:text-fd-accent-foreground focus-visible:outline-2 focus-visible:outline-fd-ring data-active:text-fd-primary"
          >
            <span className="absolute inset-x-3 bottom-0 h-px group-data-active:bg-fd-primary" />
            {label}
          </Tabs.Tab>
        ))}
      </Tabs.List>
      <div className="grid lg:min-h-88">
        {tabs.map(({ chart }) => (
          <Tabs.Panel key={chart} value={chart} className="min-w-0">
            <BarChart chart={chart} hideNote className="m-0 p-6" />
          </Tabs.Panel>
        ))}
      </div>
      <div className="mt-auto flex flex-wrap items-baseline justify-between gap-x-6 gap-y-2 border-t px-6 py-4 text-base">
        {barCharts[chart].note && (
          <span className="text-sm text-fd-muted-foreground">
            {barCharts[chart].note}
          </span>
        )}
        <div className="ms-auto">{children}</div>
      </div>
    </Tabs.Root>
  );
}
