import { Pause, Play } from "lucide-react";
import { useEffect, useId, useRef, useState } from "react";
import { DotPattern } from "@/components/dots";

function usePlayback(seconds: number, still: number) {
  const ref = useRef<HTMLElement>(null);
  const [visible, setVisible] = useState(false);
  const [paused, setPaused] = useState(true);
  const [time, setTime] = useState(still);
  const [held, setHeld] = useState(false);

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
    if (!visible || paused || held) return;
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
  }, [visible, paused, held, seconds]);

  return {
    ref,
    time,
    controls: { paused, toggle: () => setPaused((p) => !p) },
    scrub: { seek: setTime, hold: setHeld },
  };
}

function Scrubber({
  label,
  text,
  value,
  max,
  inset,
  seek,
  hold,
}: {
  label: string;
  text: string;
  value: number;
  max: number;
  inset: number;
  seek: (value: number) => void;
  hold: (held: boolean) => void;
}) {
  const edge = `calc(${inset * 100}% - 1.5rem)`;
  return (
    <input
      type="range"
      aria-label={label}
      aria-valuetext={text}
      min={0}
      max={max}
      step="any"
      value={value}
      onChange={(event) => seek(Number(event.target.value))}
      onPointerDown={() => hold(true)}
      onPointerUp={() => hold(false)}
      onPointerCancel={() => hold(false)}
      className="absolute inset-y-0 m-0 cursor-ew-resize touch-pan-y appearance-none rounded-lg bg-transparent focus-visible:outline-2 focus-visible:outline-fd-ring [&::-moz-range-thumb]:h-full [&::-moz-range-thumb]:w-12 [&::-moz-range-thumb]:border-0 [&::-moz-range-thumb]:bg-transparent [&::-moz-range-track]:bg-transparent [&::-webkit-slider-runnable-track]:h-full [&::-webkit-slider-thumb]:h-full [&::-webkit-slider-thumb]:w-12 [&::-webkit-slider-thumb]:appearance-none"
      style={{ left: edge, width: `calc(${(1 - 2 * inset) * 100}% + 3rem)` }}
    />
  );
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
      [12, 134],
      [82, 134],
      [184, 50],
      [292, 50],
      [408, 134],
      [484, 134],
    ],
    [
      [12, 134],
      [484, 134],
    ],
    [
      [12, 134],
      [82, 134],
      [184, 222],
      [292, 222],
      [408, 134],
      [484, 134],
    ],
  ],
  labels: [
    [12, 107, "Build"],
    [238, 23, "Code changes"],
    [238, 109, "Test results"],
    [238, 195, "Dependencies"],
    [484, 107, "Report"],
  ],
  summary:
    "A build kicks off parallel reviews of code changes, test results, and dependencies, then merges all three into a release report.",
} as const;

const paths = workflow.traces.map(tracePath);
export function WorkflowAnimation() {
  const scene = workflow;
  const { ref, time, controls, scrub } = usePlayback(
    scene.duration,
    scene.duration * 0.44,
  );
  const id = useId();
  const progress = time / scene.duration;
  const x = 12 + 472 * progress;
  const heights = scene.traces.map((points) => traceHeight(points, x));
  return (
    <figure ref={ref} className="min-w-0 self-center">
      <div className="flex justify-end">
        <Playback {...controls} name={`${scene.name} animation`} />
      </div>
      <div className="relative">
        <svg
          viewBox="0 0 496 266"
          className="w-full text-fd-primary"
          aria-hidden="true"
        >
          <defs>
            <DotPattern id={id} />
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
        <Scrubber
          {...scrub}
          label="Progress"
          text={`${Math.round(progress * 100)}%`}
          value={time}
          max={scene.duration - 0.001}
          inset={12 / 496}
        />
      </div>
      <figcaption className="sr-only">{scene.summary}</figcaption>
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
  const { ref, time, controls, scrub } = usePlayback(24, 10);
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
        <span className="text-base text-fd-muted-foreground">
          Example day, {clock}
        </span>
        <Playback {...controls} name="session comparison" />
      </div>
      <div className="relative mt-3">
        <svg
          className="w-full text-fd-primary"
          viewBox="-8 0 496 297"
          aria-hidden="true"
        >
          <defs>
            <DotPattern id={id} />
            <clipPath id={`${id}-past`}>
              <rect width={x} height="260" />
            </clipPath>
            <g id={`${id}-day`}>
              <path d="M0 40H480V120H0Z" fill={`url(#${id})`} />
              <path d="M0 40H480" stroke="currentColor" strokeWidth="2" />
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
            <path d={`M${x} 40V120 M${x} 154V254`} />
          </g>
          {[40, 254 - 0.82 * loaded(hour)].map((y, i) => (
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
        <Scrubber
          label="Time of day"
          text={`${clock}, ${count} sessions in memory`}
          value={hour}
          max={23.999}
          inset={8 / 496}
          seek={(to) => scrub.seek((to + 18) % 24)}
          hold={scrub.hold}
        />
      </div>
      <figcaption className="sr-only">
        In this example, 100 dedicated sandboxes stay running all day. Borril
        keeps up to 88 sessions in memory during peak hours and hibernates all
        100 overnight.
      </figcaption>
    </figure>
  );
}
