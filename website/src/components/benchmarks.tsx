import { Tabs } from "@base-ui/react/tabs";
import { type ReactNode, useState } from "react";
import * as data from "@/lib/benchmarks";
import { cn } from "@/lib/cn";

const barCharts = {
  memory: data.memory,
  cpu: data.cpu,
  single: data.single,
  sandboxed: data.sandboxed,
  history: data.history,
  bursts: data.bursts,
};

const lineCharts = { growth: data.growth, context: data.context };

const tabs = [
  { label: "Memory", chart: "memory" },
  { label: "CPU", chart: "cpu" },
  { label: "One agent", chart: "single" },
  { label: "Sandboxes", chart: "sandboxed" },
  { label: "Long history", chart: "history" },
] as const;

const ownFill = "bg-fd-primary";
const dithered =
  "bg-[radial-gradient(var(--color-fd-muted-foreground)_1.05px,transparent_1.3px)] bg-size-[4px_4px]";

function Heading({ title, note }: { title: string; note?: string }) {
  return (
    <figcaption>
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
  const most = Math.max(...rows.map(({ value }) => value));
  return (
    <figure
      className={cn(
        "not-prose my-8 text-base leading-snug tabular-nums",
        className,
      )}
    >
      <Heading title={title} note={hideNote ? undefined : note} />
      <ul className="mt-5 grid gap-x-5 gap-y-3 sm:grid-cols-[auto_minmax(0,1fr)]">
        {rows.map(({ name, detail, own, value, label }) => (
          <li
            key={`${name} ${detail}`}
            className={cn(
              "grid items-center gap-y-1 sm:col-span-full sm:grid-cols-subgrid",
              own && "font-semibold",
            )}
          >
            <span>
              {name}
              {detail && (
                <span className="font-normal text-fd-muted-foreground">
                  {" "}
                  {detail}
                </span>
              )}
            </span>
            <span className="flex items-center gap-3 pr-20">
              <span
                aria-hidden="true"
                className={cn(
                  "h-6 min-w-0.5 shrink-0 origin-left transition-transform duration-500 ease-out starting:scale-x-0 motion-reduce:transition-none",
                  own ? ownFill : dithered,
                )}
                style={{ width: `${(value / most) * 100}%` }}
              />
              <span className="-mr-20 whitespace-nowrap">{label}</span>
            </span>
          </li>
        ))}
      </ul>
    </figure>
  );
}

const labelSides = {
  above: "-translate-y-[90%]",
  below: "-translate-y-[15%]",
  right: "-translate-y-1/2",
};
const endLabelSides = {
  above: "-translate-x-full -translate-y-[calc(100%+0.4rem)]",
  below: "-translate-x-full translate-y-1",
  right: "-translate-x-full",
};

export function LineChart({
  chart,
  className,
}: {
  chart: keyof typeof lineCharts;
  className?: string;
}) {
  const { title, note, x, y, series } = lineCharts[chart];
  const left = (value: number) => ((value - x.min) / (x.max - x.min)) * 100;
  const top = (value: number) => (1 - value / y.max) * 100;
  return (
    <figure className={cn("not-prose @container my-8 tabular-nums", className)}>
      <Heading title={title} note={note} />
      <div className="relative mt-7 mr-2 mb-8 ml-9 h-80 text-sm">
        {y.ticks.map(({ at, label }) => (
          <span
            key={at}
            className="absolute inset-x-0 border-t text-fd-muted-foreground"
            style={{ top: `${top(at)}%` }}
          >
            <span className="absolute -left-9 -translate-y-1/2">{label}</span>
          </span>
        ))}
        {x.ticks.map(({ at, label }) => (
          <span
            key={at}
            className={cn(
              "absolute top-full mt-2 whitespace-nowrap text-fd-muted-foreground",
              at === x.max
                ? "-translate-x-[calc(100%-0.5rem)]"
                : "-translate-x-1/2",
            )}
            style={{ left: `${left(at)}%` }}
          >
            {label}
          </span>
        ))}
        <svg
          aria-hidden="true"
          viewBox="0 0 100 100"
          preserveAspectRatio="none"
          className="absolute size-full overflow-visible fill-none"
        >
          {series.map(({ name, own, points }) => (
            <polyline
              key={name}
              vectorEffect="non-scaling-stroke"
              className={
                own
                  ? "stroke-fd-primary stroke-[2.5]"
                  : "stroke-fd-muted-foreground stroke-[1.5] [stroke-dasharray:1_4] [stroke-linecap:round]"
              }
              points={points
                .map((point) => `${left(point.x)},${top(point.y)}`)
                .join(" ")}
            />
          ))}
        </svg>
        {series.map(({ name, own, points, label }) => {
          const last = points[points.length - 1];
          const atEnd = left(last.x) > 60;
          return (
            <div key={name}>
              {points.map((point) => (
                <span
                  key={point.x}
                  className="group absolute grid size-6 -translate-1/2 place-items-center hover:z-10"
                  style={{ left: `${left(point.x)}%`, top: `${top(point.y)}%` }}
                >
                  <span
                    className={cn(
                      "size-2 rounded-full ring-2 ring-fd-background",
                      own ? ownFill : "bg-fd-muted-foreground",
                    )}
                  />
                  <span
                    className={cn(
                      "pointer-events-none absolute bottom-full hidden w-max max-w-48 bg-fd-foreground px-2 py-1 text-fd-background group-hover:block",
                      left(point.x) > 60 ? "right-0" : "left-0",
                    )}
                  >
                    {name}: {point.label}
                  </span>
                </span>
              ))}
              {label && (
                <span
                  className={cn(
                    "pointer-events-none absolute whitespace-nowrap bg-fd-background",
                    own && "font-semibold",
                    atEnd
                      ? endLabelSides[label.side]
                      : cn("ml-3", labelSides[label.side]),
                  )}
                  style={{ left: `${left(last.x)}%`, top: `${top(last.y)}%` }}
                >
                  {label.short === undefined ? (
                    label.text
                  ) : (
                    <>
                      <span className="@md:hidden">{label.short}</span>
                      <span className="hidden @md:inline">{label.text}</span>
                    </>
                  )}
                </span>
              )}
            </div>
          );
        })}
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
      className="min-w-0 border border-fd-foreground bg-fd-background"
    >
      <Tabs.List
        aria-label="Benchmarks"
        className="flex divide-x overflow-x-auto border-b border-fd-foreground [scrollbar-width:none]"
      >
        {tabs.map(({ label, chart }) => (
          <Tabs.Tab
            key={chart}
            value={chart}
            className="flex-auto cursor-pointer whitespace-nowrap px-3 py-2.5 text-[0.9375rem] font-medium -outline-offset-4 hover:bg-fd-accent focus-visible:outline-2 focus-visible:outline-fd-ring data-active:bg-fd-foreground data-active:text-fd-background"
          >
            {label}
          </Tabs.Tab>
        ))}
      </Tabs.List>
      <div className="grid lg:min-h-84">
        {tabs.map(({ chart }) => (
          <Tabs.Panel key={chart} value={chart} keepMounted className="min-w-0">
            <BarChart chart={chart} hideNote className="m-0 p-6" />
          </Tabs.Panel>
        ))}
      </div>
      <div className="flex flex-wrap items-baseline justify-between gap-x-6 gap-y-2 px-6 pb-6 text-base">
        <span className="text-sm text-fd-muted-foreground">
          {barCharts[chart].note}
        </span>
        {children}
      </div>
    </Tabs.Root>
  );
}
