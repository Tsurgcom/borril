import { Pause, Play } from "lucide-react";
import { useEffect, useId, useRef, useState } from "react";

function usePlayback(seconds: number, still: number) {
  const ref = useRef<HTMLElement>(null);
  const [visible, setVisible] = useState(false);
  const [paused, setPaused] = useState(true);
  const [time, setTime] = useState(still);

  useEffect(() => {
    const motion = window.matchMedia("(prefers-reduced-motion: reduce)");
    const reset = () => {
      setPaused(motion.matches);
      setTime(motion.matches ? still : 0);
    };
    reset();
    motion.addEventListener("change", reset);
    const observer = new IntersectionObserver(([entry]) =>
      setVisible(entry.isIntersecting),
    );
    if (ref.current) observer.observe(ref.current);
    return () => {
      motion.removeEventListener("change", reset);
      observer.disconnect();
    };
  }, [still]);

  useEffect(() => {
    if (!visible || paused) return;
    let last = performance.now();
    let frame: number;
    function tick(now: number) {
      const delta = now - last;
      if (delta >= 1000 / 30) {
        last = now;
        setTime((t) => (t + Math.min(delta, 100) / 1000) % seconds);
      }
      frame = requestAnimationFrame(tick);
    }
    frame = requestAnimationFrame(tick);
    return () => cancelAnimationFrame(frame);
  }, [visible, paused, seconds]);

  return { ref, time, paused, toggle: () => setPaused((p) => !p) };
}

function Playback({
  paused,
  toggle,
  name,
}: {
  paused: boolean;
  toggle: () => void;
  name: string;
}) {
  const Icon = paused ? Play : Pause;
  return (
    <button
      type="button"
      onClick={toggle}
      aria-label={`${paused ? "Play" : "Pause"} ${name}`}
      className="flex size-10 shrink-0 cursor-pointer items-center justify-center text-fd-muted-foreground hover:text-fd-primary"
    >
      <Icon size={17} fill="currentColor" />
    </button>
  );
}

type Point = readonly [number, number];

function ribbon(points: readonly Point[], offset: number) {
  return points
    .map(([x, y], i) => {
      if (!i) return `M${x} ${y + offset}`;
      const [px, py] = points[i - 1];
      const dx = (x - px) / 3;
      return `C${px + dx} ${py + offset} ${x - dx} ${y + offset} ${x} ${y + offset}`;
    })
    .join(" ");
}

function traceHeight(points: readonly Point[], x: number) {
  const end = points.findIndex(([px]) => px > x);
  if (end < 1) return points[points.length - 1][1];
  const [left, from] = points[end - 1];
  const [right, to] = points[end];
  const t = (x - left) / (right - left);
  return from + (to - from) * t * t * (3 - 2 * t);
}

function tracePath(points: readonly Point[]) {
  const top = ribbon(points, -10);
  const bottom = ribbon([...points].reverse(), 10).replace(/^M/, "L");
  return `${top}${bottom}Z`;
}

const workflow = {
  name: "Release review",
  duration: 14,
  traces: [
    [
      [12, 135],
      [82, 135],
      [184, 49],
      [292, 49],
      [408, 135],
      [484, 135],
    ],
    [
      [12, 135],
      [484, 135],
    ],
    [
      [12, 135],
      [82, 135],
      [184, 221],
      [292, 221],
      [408, 135],
      [484, 135],
    ],
  ],
  labels: [
    [12, 107, "Build"],
    [238, 23, "Code changes"],
    [238, 109, "Test results"],
    [238, 195, "Dependencies"],
    [484, 107, "Report"],
  ],
  captions: [
    [0, "A completed build starts the review."],
    [0.15, "The lead agent delegates three independent checks."],
    [0.36, "Each subagent works with its own tools and context."],
    [0.62, "The subagents return their findings to the lead agent."],
    [0.84, "The lead agent combines all three results into one report."],
  ],
  summary:
    "A build triggers parallel reviews of code, tests and dependencies. The three branches join in a release report.",
} as const;

const paths = workflow.traces.map(tracePath);
export function WorkflowAnimation() {
  const scene = workflow;
  const { ref, time, ...controls } = usePlayback(
    scene.duration,
    scene.duration * 0.44,
  );
  const id = useId();
  const progress = time / scene.duration;
  const x = 12 + 472 * progress;
  const heights = scene.traces.map((points) => traceHeight(points, x));
  const caption = scene.captions.findLast(([at]) => at <= progress)?.[1];
  return (
    <figure ref={ref} className="min-w-0 self-center">
      <div className="flex items-center justify-between">
        <span className="font-mono text-sm tabular-nums">{scene.name}</span>
        <Playback {...controls} name={`${scene.name} animation`} />
      </div>
      <svg
        viewBox="0 0 496 266"
        className="my-5 w-full text-fd-primary"
        aria-hidden="true"
      >
        <defs>
          <pattern id={id} patternUnits="userSpaceOnUse" width="5" height="5">
            <circle cx="2" cy="2" r="1.15" fill="currentColor" />
          </pattern>
          <clipPath id={`${id}-past`}>
            <rect width={x + 1} height="266" />
          </clipPath>
          <g id={`${id}-paths`}>
            {paths.map((d) => (
              <path
                key={d}
                d={d}
                fill={`url(#${id})`}
                stroke="currentColor"
                strokeWidth="1.4"
              />
            ))}
          </g>
        </defs>
        <use href={`#${id}-paths`} opacity=".24" />
        <use href={`#${id}-paths`} clipPath={`url(#${id}-past)`} />
        <path
          d={`M${x} 34V232`}
          stroke="currentColor"
          strokeDasharray="2 4"
          opacity=".4"
        />
        {heights.map(
          (y, index) =>
            heights.indexOf(y) === index && (
              <g key={paths[index]} fill="currentColor">
                <circle cx={x} cy={y} r="10" opacity=".22" />
                <circle cx={x} cy={y} r="5" />
              </g>
            ),
        )}
        <g fontSize="20" fill="var(--color-fd-foreground)">
          {scene.labels.map(([px, y, label]) => (
            <text
              key={`${px}-${y}`}
              x={px}
              y={y}
              textAnchor={px === 12 ? "start" : px === 484 ? "end" : "middle"}
            >
              {label}
            </text>
          ))}
        </g>
      </svg>
      <figcaption className="min-h-26 sm:min-h-20 border-t pt-4">
        <span aria-hidden="true">{caption}</span>
        <span className="sr-only">{scene.summary}</span>
      </figcaption>
    </figure>
  );
}

const demand = [
  0, 0, 0, 0, 0, 1, 4, 12, 42, 83, 62, 73, 25, 38, 67, 52, 88, 59, 31, 18, 8, 4,
  1, 0, 0,
];

function loaded(hour: number) {
  const i = Math.floor(hour);
  const t = hour - i;
  return demand[i] + (demand[i + 1] - demand[i]) * t * t * (3 - 2 * t);
}

const curve = Array.from(
  { length: 480 },
  (_, x) => `L${x} ${(254 - 0.82 * loaded(x / 20)).toFixed(2)}`,
).join(" ");

export function SessionComparison() {
  const { ref, time, ...controls } = usePlayback(24, 10);
  const id = useId();
  const hour = (time + 6) % 24;
  const x = hour * 20;
  const count = Math.round(loaded(hour));
  const clock = [Math.floor(hour), Math.floor((hour % 1) * 60)]
    .map((n) => String(n).padStart(2, "0"))
    .join(":");
  return (
    <figure ref={ref} className="self-center tabular-nums">
      <div className="flex items-center justify-between">
        <span className="font-mono text-sm tabular-nums">
          {clock} · Simulated day
        </span>
        <Playback {...controls} name="session comparison" />
      </div>
      <svg
        className="mt-3 w-full text-fd-primary"
        viewBox="-8 0 496 297"
        aria-hidden="true"
      >
        <defs>
          <pattern id={id} patternUnits="userSpaceOnUse" width="5" height="5">
            <circle cx="2" cy="2" r="1.15" fill="currentColor" />
          </pattern>
          <clipPath id={`${id}-past`}>
            <rect width={x} height="260" />
          </clipPath>
          <g id={`${id}-day`}>
            <path d="M0 38H480V120H0Z" fill={`url(#${id})`} />
            <path d="M0 38H480" stroke="currentColor" strokeWidth="2" />
            <path
              d={`M0 254 ${curve} L480 254Z`}
              fill={`url(#${id})`}
              stroke="currentColor"
              strokeWidth="2"
            />
          </g>
        </defs>
        <use href={`#${id}-day`} opacity="0.23" />
        <use href={`#${id}-day`} clipPath={`url(#${id}-past)`} />
        <g stroke="currentColor" opacity=".45">
          <path d="M0 120H480 M0 254H480" />
          <path d={`M${x} 38V120 M${x} 154V254`} />
        </g>
        {[38, 254 - 0.82 * loaded(hour)].map((y, i) => (
          <g key={i === 0 ? "fixed" : "shared"}>
            <circle cx={x} cy={y} r="8" fill="currentColor" opacity=".2" />
            <circle cx={x} cy={y} r="4" fill="currentColor" />
          </g>
        ))}
        <g fontSize="19" fill="var(--color-fd-foreground)">
          <text y="23">Always-on sandboxes</text>
          <text x="480" y="23" textAnchor="end">
            100 running
          </text>
          <text y="146">Borril sessions</text>
          <text x="480" y="146" textAnchor="end">
            {count} in memory
          </text>
        </g>
        <g fontSize="16" fill="var(--color-fd-muted-foreground)">
          {[0, 6, 12, 18, 24].map((h) => (
            <text
              key={h}
              x={h * 20}
              y="284"
              textAnchor={h === 0 ? "start" : h === 24 ? "end" : "middle"}
            >
              {String(h).padStart(2, "0")}:00
            </text>
          ))}
        </g>
      </svg>
      <figcaption className="mt-4 min-h-26 sm:min-h-20 border-t pt-4">
        <span aria-hidden="true">
          {count === 0
            ? "All 100 sessions are asleep. The runtime is ready for new work."
            : `${count} ${count === 1 ? "session is" : "sessions are"} loaded. The other ${100 - count} are asleep on disk.`}
        </span>
        <span className="sr-only">
          In this illustration 100 dedicated sandboxes stay running all day.
          Borril loads up to 88 sessions during the day and lets all 100
          hibernate overnight.
        </span>
      </figcaption>
    </figure>
  );
}
