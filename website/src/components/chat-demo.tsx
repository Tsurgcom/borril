import { ArrowDown, Minus, Pause, Play, Plus, X } from "lucide-react";
import {
  type KeyboardEvent,
  useCallback,
  useEffect,
  useRef,
  useState,
} from "react";
import { buildAtlas } from "@/components/chat-atlas";
import {
  type Cell,
  cellAt,
  cellCenter,
  fovY,
  frame,
  hit,
  maxHeight,
  minHeight,
  naturalTilt,
  period,
  phoneClock,
  phoneHeight,
  pixelsPerUnit,
  radius,
  ray,
  rowCount,
  type View,
  wrap,
} from "@/components/chat-camera";
import { ChatPhone } from "@/components/chat-phone";
import { Planet, readPalette } from "@/components/chat-planet";
import {
  type PhoneState,
  phoneState,
  slotSeconds,
  timelines,
  transcripts,
} from "@/components/chat-transcripts";
import { cn } from "@/lib/cn";

const firstCell = cellCenter(rowCount / 2, 0);
const firstEvents = timelines[0]?.events ?? [];
const startPhase = (firstEvents[0]?.shown ?? 0.05) - 0.1 / slotSeconds;
const pullPhase = (firstEvents[2]?.end ?? 0.2) + 0.45 / slotSeconds;
const startTime = (() => {
  const { offset } = phoneClock(firstCell, 0);
  const t = startPhase * slotSeconds - offset;
  return t < 0 ? t + period : t;
})();
const initialPhone = phoneState(0, startPhase);
const pullLength = 3000;
const introRate = 1.9;
const endHeight = radius * 0.16;
const tanHalf = Math.tan(fovY / 2);

const control =
  "inline-flex size-9 items-center justify-center rounded-md text-fd-muted-foreground transition-colors hover:bg-fd-accent hover:text-fd-accent-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-fd-ring";

type Flight = {
  from: View;
  to: View;
  start: number;
  duration: number;
  bend: number;
  done: () => void;
};

type Pointer = { x: number; y: number; sx: number; sy: number; type: string };

type Engine = {
  view: View;
  time: number;
  rate: number;
  width: number;
  height: number;
  phoneScale: number;
  intro: "wait" | "play" | "pull" | "done";
  pullStart: number;
  pullFrom: View;
  reveal: number;
  lagHeight: number;
  flight: Flight | null;
  zoomTo: { height: number; x: number; y: number } | null;
  velocity: { lat: number; lon: number };
  drift: number;
  lastInput: number;
  dragging: boolean;
  pointers: Map<number, Pointer>;
  grab: { lat: number; lon: number } | null;
  pinch: { distance: number; height: number } | null;
  last: { x: number; y: number; t: number };
  visible: boolean;
  reduced: boolean;
  paused: boolean;
  frame: number;
  previous: number;
  lastDraw: number;
  renderScale: number;
  slowFrames: number;
  fastFrames: number;
  open: Cell | null;
  shown: Cell | null;
  exploring: boolean;
  wheel: { mode: "page" | "zoom"; last: number };
  clickTimer: number;
  dirty: boolean;
  phoneKey: string;
};

function easeInOut(u: number) {
  const k = Math.min(1, Math.max(0, u));
  return k < 0.5 ? 4 * k * k * k : 1 - (-2 * k + 2) ** 3 / 2;
}

const idle = () => {};

export function ChatDemo() {
  const stage = useRef<HTMLDivElement>(null);
  const canvas = useRef<HTMLCanvasElement>(null);
  const phoneRef = useRef<HTMLElement>(null);
  const [phone, setPhone] = useState<PhoneState>(initialPhone);
  const [label, setLabel] = useState(transcripts[0]?.title ?? "");
  const [shown, setShown] = useState<"intro" | "open" | "fading" | "none">(
    "intro",
  );
  const [scale, setScale] = useState(1);
  const [sent, setSent] = useState<{ id: number; text: string }[]>([]);
  const [paused, setPaused] = useState(false);
  const [grabbing, setGrabbing] = useState(false);
  const [webgl, setWebgl] = useState(true);
  const api = useRef({
    close: idle as (focus: boolean) => void,
    zoom: idle as (factor: number) => void,
    explore: idle as (on: boolean) => void,
    pause: idle,
    pan: idle as (dx: number, dy: number) => void,
    pickCenter: idle,
    hold: idle,
  });
  const engine = useRef<Engine>({
    view: { lat: firstCell.lat, lon: firstCell.lon, height: 1300, tilt: 0 },
    time: startTime,
    rate: introRate,
    width: 1,
    height: 1,
    phoneScale: 1,
    intro: "wait",
    pullStart: 0,
    pullFrom: { lat: 0, lon: 0, height: 1, tilt: 0 },
    reveal: 0.0026,
    lagHeight: 1300,
    flight: null,
    zoomTo: null,
    velocity: { lat: 0, lon: 0 },
    drift: 0,
    lastInput: 0,
    dragging: false,
    pointers: new Map(),
    grab: null,
    pinch: null,
    last: { x: 0, y: 0, t: 0 },
    visible: false,
    reduced: false,
    paused: false,
    frame: 0,
    previous: 0,
    lastDraw: 0,
    renderScale: 1,
    slowFrames: 0,
    fastFrames: 0,
    open: null,
    shown: firstCell,
    exploring: false,
    wheel: { mode: "page", last: 0 },
    clickTimer: 0,
    dirty: true,
    phoneKey: "",
  });

  useEffect(() => {
    const e = engine.current;
    const stageNode = stage.current;
    const canvasNode = canvas.current;
    if (!stageNode || !canvasNode) return;
    e.reduced = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
    Object.assign(window, { planetDebug: e });
    let planet: Planet | null = null;
    let disposed = false;

    const openView = (cell: Cell): View => ({
      lat: cell.lat,
      lon: cell.lon,
      height: e.height / (2 * e.phoneScale * tanHalf),
      tilt: 0,
    });
    const limit = () => maxHeight(e.width / e.height);
    const setHeight = (h: number) => {
      e.view.height = Math.min(limit(), Math.max(minHeight, h));
      e.view.tilt = naturalTilt(e.view.height);
    };
    const hitAt = (x: number, y: number) => {
      const f = frame(e.view);
      return hit(
        f,
        ray(
          f,
          (x / e.width) * 2 - 1,
          1 - (y / e.height) * 2,
          e.width / e.height,
        ),
      );
    };
    const panTo = (
      grab: { lat: number; lon: number },
      x: number,
      y: number,
    ) => {
      for (let i = 0; i < 3; i++) {
        const g = hitAt(x, y);
        if (!g) return false;
        e.view.lat = Math.max(
          -1.3,
          Math.min(1.3, e.view.lat + grab.lat - g.lat),
        );
        e.view.lon = wrap(e.view.lon + wrap(grab.lon - g.lon));
      }
      return true;
    };
    const rotateBy = (dx: number, dy: number) => {
      const k = (frame(e.view).altitude * 2 * tanHalf) / e.height / radius;
      e.view.lon = wrap(
        e.view.lon - (dx * k) / Math.max(0.2, Math.cos(e.view.lat)),
      );
      e.view.lat = Math.max(-1.3, Math.min(1.3, e.view.lat + dy * k));
    };
    const zoomAt = (factor: number, x: number, y: number) => {
      const g = hitAt(x, y);
      setHeight(e.view.height * factor);
      if (g) panTo(g, x, y);
      e.dirty = true;
    };

    const syncPhone = () => {
      const cell = e.shown;
      if (!cell) return;
      const { transcript, phase } = phoneClock(cell, e.time);
      const state = phoneState(transcript, phase);
      const key = JSON.stringify(state);
      if (key !== e.phoneKey) {
        e.phoneKey = key;
        setPhone(state);
        setLabel(transcripts[transcript]?.title ?? "");
      }
    };

    const finishIntro = () => {
      if (e.intro === "done") return;
      e.intro = "done";
      e.rate = 1;
      if (!e.open) {
        e.shown = null;
        setShown((s) => (s === "intro" ? "fading" : s));
      }
    };

    const close = (focus: boolean) => {
      finishIntro();
      if (!e.open) return;
      e.open = null;
      e.shown = null;
      setShown("fading");
      if (focus) canvasNode.focus({ preventScroll: true });
    };

    const explore = (on: boolean) => {
      e.exploring = on;
      if (on) e.lastInput = performance.now();
    };

    const open = (cell: Cell) => {
      explore(true);
      e.velocity = { lat: 0, lon: 0 };
      e.zoomTo = null;
      finishIntro();
      const box = stageNode.getBoundingClientRect();
      if (Math.abs(box.top) > 2 && box.height <= window.innerHeight + 2) {
        window.scrollBy({
          top: box.top,
          behavior: e.reduced ? "auto" : "smooth",
        });
      }
      const show = () => {
        e.open = cell;
        e.shown = cell;
        e.phoneKey = "";
        setSent([]);
        syncPhone();
        setShown("open");
        requestAnimationFrame(() =>
          phoneRef.current?.focus({ preventScroll: true }),
        );
      };
      const to = openView(cell);
      if (e.reduced) {
        e.view = to;
        e.dirty = true;
        show();
        kick();
        return;
      }
      const from = { ...e.view };
      const cos =
        Math.sin(from.lat) * Math.sin(to.lat) +
        Math.cos(from.lat) * Math.cos(to.lat) * Math.cos(to.lon - from.lon);
      const distance = Math.acos(Math.min(1, cos)) * radius;
      const peak = Math.max(from.height, to.height, distance * 0.7);
      const bend = Math.max(
        0,
        Math.log(peak) - Math.max(Math.log(from.height), Math.log(to.height)),
      );
      e.flight = {
        from,
        to,
        start: performance.now(),
        duration: Math.min(
          2600,
          700 + 260 * Math.abs(Math.log(from.height / to.height)) + 500 * bend,
        ),
        bend,
        done: show,
      };
      e.open = null;
      e.shown = null;
      setShown((s) => (s === "none" ? s : "fading"));
      kick();
    };

    api.current = {
      close,
      explore,
      zoom: (factor) => {
        explore(true);
        finishIntro();
        close(false);
        const target = Math.min(
          limit(),
          Math.max(minHeight, (e.zoomTo?.height ?? e.view.height) * factor),
        );
        if (e.reduced) setHeight(target);
        else e.zoomTo = { height: target, x: e.width / 2, y: e.height / 2 };
        e.dirty = true;
        kick();
      },
      pan: (dx, dy) => {
        explore(true);
        finishIntro();
        close(false);
        const grab = hitAt(e.width / 2, e.height / 2);
        if (!grab || !panTo(grab, e.width / 2 - dx, e.height / 2 - dy)) {
          rotateBy(dx, dy);
        }
        e.dirty = true;
        kick();
      },
      pickCenter: () => {
        const g = hitAt(e.width / 2, e.height / 2);
        const cell = g && cellAt(g.lat, g.lon);
        if (cell) open(cell);
      },
      pause: () => {
        e.paused = !e.paused;
        setPaused(e.paused);
        kick();
      },
      hold: () => {
        if (e.intro === "wait" || e.intro === "play") {
          e.intro = "done";
          e.rate = 1;
          e.reveal = Math.max(e.reveal, 0.01);
          e.open = firstCell;
          e.shown = firstCell;
          setShown("open");
          explore(true);
        }
      },
    };

    const resize = () => {
      const section = stageNode.parentElement;
      const left = section ? section.getBoundingClientRect().left : 0;
      const viewport = document.documentElement.clientWidth;
      stageNode.style.marginLeft = `${-left}px`;
      stageNode.style.width = `${viewport}px`;
      e.width = viewport;
      e.height = stageNode.clientHeight;
      const s = Math.min(
        1,
        (e.height - 144) / phoneHeight,
        (e.width - 48) / 336,
      );
      e.phoneScale = s;
      setScale(s);
      if (e.open) e.view = openView(e.open);
      else if (e.intro === "wait" || e.intro === "play") {
        e.view = openView(firstCell);
      }
      const dpr = Math.min(window.devicePixelRatio || 1, 1.75) * e.renderScale;
      canvasNode.width = Math.max(1, Math.round(e.width * dpr));
      canvasNode.height = Math.max(1, Math.round(e.height * dpr));
      e.dirty = true;
      kick();
    };

    const draw = () => {
      if (!planet || planet.lost) return;
      planet.draw(frame(e.view), e.time, {
        lat: firstCell.lat,
        lon: firstCell.lon,
        angle: e.reveal,
      });
    };

    const adapt = (interval: number, busy: boolean) => {
      if (interval > (busy ? 22 : 48)) {
        e.slowFrames += 1;
        e.fastFrames = 0;
      } else if (interval < (busy ? 18 : 36)) {
        e.fastFrames += 1;
        e.slowFrames = 0;
      }
      if (e.slowFrames > 8 && e.renderScale > 0.4) {
        e.renderScale = Math.max(0.4, e.renderScale * 0.8);
        e.slowFrames = 0;
        resize();
      } else if (e.fastFrames > 120 && e.renderScale < 1) {
        e.renderScale = Math.min(1, e.renderScale * 1.15);
        e.fastFrames = 0;
        resize();
      }
    };

    const tick = (now: number) => {
      e.frame = 0;
      const dt = Math.min(now - e.previous, 100);
      e.previous = now;
      if (!e.visible || document.hidden || disposed) return;
      const running = !e.reduced && !e.paused;
      if (running && e.intro !== "wait") e.time += (dt / 1000) * e.rate;

      if (e.intro === "play") {
        const { phase } = phoneClock(firstCell, e.time);
        if (phase >= pullPhase || phase < startPhase - 0.01) {
          e.intro = "pull";
          e.pullStart = now;
          e.pullFrom = { ...e.view };
          e.shown = null;
          setShown("fading");
        }
      }
      if (e.intro === "pull") {
        const u = (now - e.pullStart - 150) / pullLength;
        const k = easeInOut(u);
        setHeight(
          Math.exp(
            Math.log(e.pullFrom.height) * (1 - k) + Math.log(endHeight) * k,
          ),
        );
        e.rate = introRate - (introRate - 1) * Math.min(1, Math.max(0, u));
        if (u >= 1) finishIntro();
      }

      const flight = e.flight;
      if (flight) {
        const s = Math.min(1, (now - flight.start) / flight.duration);
        const k = easeInOut(s);
        const a = Math.log(flight.from.height);
        const b = Math.log(flight.to.height);
        e.view.lat = flight.from.lat + (flight.to.lat - flight.from.lat) * k;
        e.view.lon = wrap(
          flight.from.lon + wrap(flight.to.lon - flight.from.lon) * k,
        );
        setHeight(Math.exp(a + (b - a) * k + 4 * flight.bend * k * (1 - k)));
        if (s >= 1) {
          e.view = { ...flight.to };
          e.flight = null;
          flight.done();
        }
      }

      if (e.zoomTo) {
        const z = e.zoomTo;
        const ratio = z.height / e.view.height;
        if (Math.abs(Math.log(ratio)) < 0.002) e.zoomTo = null;
        else zoomAt(ratio ** Math.min(1, dt / 110), z.x, z.y);
      }

      const moving = Math.abs(e.velocity.lat) + Math.abs(e.velocity.lon) > 1e-9;
      if (!e.dragging && moving) {
        e.view.lat = Math.max(
          -1.3,
          Math.min(1.3, e.view.lat + e.velocity.lat * dt),
        );
        e.view.lon = wrap(e.view.lon + e.velocity.lon * dt);
        const decay = Math.exp(-dt / 380);
        e.velocity.lat *= decay;
        e.velocity.lon *= decay;
      }

      const free =
        e.intro === "done" && !e.open && !e.flight && !e.dragging && running;
      const wantDrift = free && now - e.lastInput > 5000 ? 1 : 0;
      e.drift +=
        (wantDrift - e.drift) * Math.min(1, dt / (wantDrift ? 2500 : 200));
      if (e.drift > 0.001 || e.intro === "pull") {
        const k =
          e.intro === "pull"
            ? easeInOut((now - e.pullStart) / pullLength)
            : e.drift;
        const ppu = pixelsPerUnit(e.view, e.height);
        e.view.lon = wrap(
          e.view.lon +
            (k * 16 * dt) / 1000 / (ppu * radius * Math.cos(e.view.lat)),
        );
      }

      if (e.intro === "done") {
        e.reveal = Math.min(Math.PI, e.reveal * (1 + dt / 600) + dt * 1e-5);
      } else if (e.intro === "pull") {
        e.lagHeight += (e.view.height - e.lagHeight) * Math.min(1, dt / 420);
        const aspect = Math.max(1, e.width / e.height);
        const reach = (h: number) =>
          ((h * tanHalf * aspect * 1.15) / radius) * (1 + naturalTilt(h) * 2);
        e.reveal = Math.max(
          e.reveal,
          0.0026 + reach(e.lagHeight) - reach(e.pullFrom.height),
        );
      }

      if (e.shown && running) syncPhone();

      const busy =
        e.intro === "pull" ||
        !!e.flight ||
        !!e.zoomTo ||
        e.dragging ||
        moving ||
        !!e.pinch;
      const animate = running || busy || e.reveal < Math.PI;
      if (e.dirty || now - e.lastDraw >= (busy ? 0 : 31)) {
        if (e.lastDraw && animate) adapt(now - e.lastDraw, busy);
        e.lastDraw = now;
        e.dirty = false;
        draw();
      }
      if (animate || e.dirty) kick();
    };

    function kick() {
      if (e.frame || disposed) return;
      e.previous = performance.now();
      e.frame = requestAnimationFrame(tick);
    }

    const start = () => {
      try {
        planet = new Planet(canvasNode);
        const mono = getComputedStyle(document.documentElement)
          .getPropertyValue("--font-jetbrains")
          .trim();
        planet.setAtlas(
          buildAtlas(
            getComputedStyle(stageNode).fontFamily,
            mono || "monospace",
          ),
        );
        planet.setPalette(readPalette(stageNode));
        e.dirty = true;
        kick();
      } catch {
        planet = null;
        setWebgl(false);
        e.intro = "done";
        e.open = firstCell;
        e.shown = firstCell;
        setShown("open");
      }
    };

    if (e.reduced) {
      e.intro = "done";
      e.time = startTime + 15;
      e.reveal = Math.PI;
      e.shown = null;
      setShown("none");
    }
    resize();
    if (e.reduced) {
      e.view = {
        lat: firstCell.lat,
        lon: firstCell.lon,
        height: endHeight,
        tilt: naturalTilt(endHeight),
      };
    } else {
      e.lagHeight = e.view.height;
    }
    document.fonts.ready.then(() => {
      if (!disposed) start();
    });

    const lost = (event: Event) => {
      event.preventDefault();
      cancelAnimationFrame(e.frame);
      e.frame = 0;
    };
    const restored = () => start();
    canvasNode.addEventListener("webglcontextlost", lost);
    canvasNode.addEventListener("webglcontextrestored", restored);

    const intersection = new IntersectionObserver(
      ([entry]) => {
        if (!entry) return;
        e.visible = entry.isIntersecting;
        if (entry.intersectionRatio >= 0.35 && e.intro === "wait") {
          e.intro = "play";
        }
        if (entry.intersectionRatio < 0.5) explore(false);
        kick();
      },
      { threshold: [0, 0.35, 0.5] },
    );
    intersection.observe(stageNode);
    const observer = new ResizeObserver(resize);
    observer.observe(stageNode);
    window.addEventListener("resize", resize);
    const theme = new MutationObserver(() => {
      planet?.setPalette(readPalette(stageNode));
      e.dirty = true;
      kick();
    });
    theme.observe(document.documentElement, {
      attributes: true,
      attributeFilter: ["class", "style"],
    });
    const visibility = () => kick();
    document.addEventListener("visibilitychange", visibility);

    const point = (event: MouseEvent) => {
      const box = canvasNode.getBoundingClientRect();
      return { x: event.clientX - box.left, y: event.clientY - box.top };
    };

    const down = (event: PointerEvent) => {
      if (event.pointerType === "mouse" && event.button !== 0) return;
      const { x, y } = point(event);
      e.pointers.set(event.pointerId, {
        x,
        y,
        sx: x,
        sy: y,
        type: event.pointerType,
      });
      canvasNode.setPointerCapture(event.pointerId);
      e.velocity = { lat: 0, lon: 0 };
      e.zoomTo = null;
      e.last = { x, y, t: performance.now() };
      if (e.pointers.size === 1) {
        e.grab = hitAt(x, y);
        e.dragging = false;
      } else if (e.pointers.size === 2) {
        const [p, q] = [...e.pointers.values()];
        if (p && q) {
          e.pinch = {
            distance: Math.hypot(p.x - q.x, p.y - q.y),
            height: e.view.height,
          };
          e.grab = hitAt((p.x + q.x) / 2, (p.y + q.y) / 2);
        }
      }
    };

    const beginDrag = () => {
      e.dragging = true;
      setGrabbing(true);
      explore(true);
      finishIntro();
      e.flight = null;
      close(false);
    };

    const move = (event: PointerEvent) => {
      const p = e.pointers.get(event.pointerId);
      if (!p) return;
      const { x, y } = point(event);
      const dx = x - p.x;
      const dy = y - p.y;
      p.x = x;
      p.y = y;
      if (e.pointers.size === 1) {
        if (!e.dragging && Math.hypot(x - p.sx, y - p.sy) > 5) beginDrag();
        if (!e.dragging) return;
        const before = { lat: e.view.lat, lon: e.view.lon };
        if (!e.grab || !panTo(e.grab, x, y)) rotateBy(dx, dy);
        const now = performance.now();
        const span = Math.max(8, now - e.last.t);
        e.velocity = {
          lat: e.velocity.lat * 0.5 + ((e.view.lat - before.lat) / span) * 0.5,
          lon:
            e.velocity.lon * 0.5 + (wrap(e.view.lon - before.lon) / span) * 0.5,
        };
        e.last = { x, y, t: now };
      } else if (e.pointers.size === 2 && e.pinch) {
        if (!e.dragging) beginDrag();
        const [a, b] = [...e.pointers.values()];
        if (!a || !b) return;
        const distance = Math.max(10, Math.hypot(a.x - b.x, a.y - b.y));
        setHeight(e.pinch.height * (e.pinch.distance / distance));
        if (e.grab) panTo(e.grab, (a.x + b.x) / 2, (a.y + b.y) / 2);
        e.velocity = { lat: 0, lon: 0 };
      }
      e.lastInput = performance.now();
      e.dirty = true;
      kick();
    };

    const up = (event: PointerEvent) => {
      const p = e.pointers.get(event.pointerId);
      if (!p) return;
      e.pointers.delete(event.pointerId);
      if (e.pointers.size < 2) e.pinch = null;
      if (e.pointers.size === 1) {
        const rest = [...e.pointers.values()][0];
        if (rest) e.grab = hitAt(rest.x, rest.y);
        e.velocity = { lat: 0, lon: 0 };
        return;
      }
      const wasDragging = e.dragging;
      e.dragging = false;
      setGrabbing(false);
      if (performance.now() - e.last.t > 80) e.velocity = { lat: 0, lon: 0 };
      if (wasDragging || event.type === "pointercancel") {
        kick();
        return;
      }
      const g = hitAt(p.x, p.y);
      const cell = g && cellAt(g.lat, g.lon);
      if (!cell) return;
      if (p.type === "mouse") {
        window.clearTimeout(e.clickTimer);
        e.clickTimer = window.setTimeout(() => open(cell), 230);
      } else {
        open(cell);
      }
    };

    const dbl = (event: MouseEvent) => {
      window.clearTimeout(e.clickTimer);
      const { x, y } = point(event);
      explore(true);
      finishIntro();
      close(false);
      const target = Math.max(minHeight, e.view.height * 0.35);
      if (e.reduced) zoomAt(target / e.view.height, x, y);
      else e.zoomTo = { height: target, x, y };
      kick();
    };

    const wheel = (event: WheelEvent) => {
      const now = performance.now();
      const modifier = event.ctrlKey || event.metaKey || event.altKey;
      if (now - e.wheel.last > 250) {
        let mode: "page" | "zoom" =
          (modifier || e.exploring) && !(event.shiftKey && !modifier)
            ? "zoom"
            : "page";
        if (
          mode === "zoom" &&
          !modifier &&
          event.deltaY > 0 &&
          e.view.height >= limit() * 0.995
        ) {
          mode = "page";
          explore(false);
        }
        e.wheel.mode = mode;
      }
      e.wheel.last = now;
      if (e.wheel.mode !== "zoom" || !planet) return;
      event.preventDefault();
      const unit =
        event.deltaMode === 1 ? 16 : event.deltaMode === 2 ? e.height : 1;
      const { x, y } = point(event);
      explore(true);
      finishIntro();
      close(false);
      e.zoomTo = null;
      const amount = Math.max(-0.5, Math.min(0.5, event.deltaY * unit * 0.002));
      zoomAt(Math.exp(amount), x, y);
      kick();
    };

    const leave = (event: PointerEvent) => {
      if (event.pointerType === "mouse" && !e.dragging) explore(false);
    };
    const outside = (event: PointerEvent) => {
      if (!stageNode.contains(event.target as Node)) explore(false);
    };
    const blur = (event: FocusEvent) => {
      const next = event.relatedTarget as Node | null;
      if (next && !stageNode.contains(next)) explore(false);
    };

    canvasNode.addEventListener("pointerdown", down);
    canvasNode.addEventListener("pointermove", move);
    canvasNode.addEventListener("pointerup", up);
    canvasNode.addEventListener("pointercancel", up);
    canvasNode.addEventListener("dblclick", dbl);
    stageNode.addEventListener("wheel", wheel, { passive: false });
    stageNode.addEventListener("pointerleave", leave);
    stageNode.addEventListener("focusout", blur);
    const leaveOnEscape = (event: globalThis.KeyboardEvent) => {
      if (event.key !== "Escape") return;
      if (e.open) close(true);
      else explore(false);
    };
    stageNode.addEventListener("keydown", leaveOnEscape);
    document.addEventListener("pointerdown", outside);

    return () => {
      disposed = true;
      cancelAnimationFrame(e.frame);
      e.frame = 0;
      window.clearTimeout(e.clickTimer);
      intersection.disconnect();
      observer.disconnect();
      theme.disconnect();
      window.removeEventListener("resize", resize);
      document.removeEventListener("visibilitychange", visibility);
      canvasNode.removeEventListener("webglcontextlost", lost);
      canvasNode.removeEventListener("webglcontextrestored", restored);
      canvasNode.removeEventListener("pointerdown", down);
      canvasNode.removeEventListener("pointermove", move);
      canvasNode.removeEventListener("pointerup", up);
      canvasNode.removeEventListener("pointercancel", up);
      canvasNode.removeEventListener("dblclick", dbl);
      stageNode.removeEventListener("wheel", wheel);
      stageNode.removeEventListener("pointerleave", leave);
      stageNode.removeEventListener("focusout", blur);
      stageNode.removeEventListener("keydown", leaveOnEscape);
      document.removeEventListener("pointerdown", outside);
    };
  }, []);

  useEffect(() => {
    if (shown !== "fading") return;
    const timer = window.setTimeout(
      () => setShown((s) => (s === "fading" ? "none" : s)),
      260,
    );
    return () => window.clearTimeout(timer);
  }, [shown]);

  const keyDown = useCallback((event: KeyboardEvent<HTMLCanvasElement>) => {
    const e = engine.current;
    const step = 0.15 * Math.min(e.width, e.height);
    const keys: Record<string, () => void> = {
      ArrowLeft: () => api.current.pan(step, 0),
      ArrowRight: () => api.current.pan(-step, 0),
      ArrowUp: () => api.current.pan(0, step),
      ArrowDown: () => api.current.pan(0, -step),
      "+": () => api.current.zoom(0.5),
      "=": () => api.current.zoom(0.5),
      "-": () => api.current.zoom(2),
      Enter: () => api.current.pickCenter(),
    };
    const action = keys[event.key];
    if (action) {
      event.preventDefault();
      action();
    }
  }, []);

  function goOn() {
    api.current.explore(false);
    const next = stage.current?.closest("section")?.nextElementSibling;
    if (!(next instanceof HTMLElement)) return;
    next.scrollIntoView({
      behavior: engine.current.reduced ? "auto" : "smooth",
      block: "start",
    });
    if (!next.hasAttribute("tabindex")) next.setAttribute("tabindex", "-1");
    next.focus({ preventScroll: true });
  }

  return (
    <div
      ref={stage}
      className="relative mt-14 ml-[calc(50%-50vw)] h-svh w-screen overflow-hidden"
    >
      <p id="chat-planet-description" className="sr-only">
        Every phone is a separate chat with its own agent: a shop tracking an
        order, a clinic moving an appointment, a train booking, an on-call
        engineer rolling back a deploy and many more, each at a different stage.
        Drag or use the arrow keys to move, plus and minus to zoom, and Enter to
        open the chat in the middle.
      </p>
      <canvas
        ref={canvas}
        aria-roledescription="explorable view"
        aria-label="Chats on a globe of phones"
        aria-describedby="chat-planet-description"
        tabIndex={0}
        onKeyDown={keyDown}
        className={cn(
          "absolute inset-0 size-full touch-pan-y select-none outline-none focus-visible:ring-2 focus-visible:ring-fd-ring focus-visible:ring-inset [mask-image:linear-gradient(to_bottom,transparent,black_4rem,black_calc(100%-4rem),transparent)]",
          !webgl && "hidden",
          grabbing ? "cursor-grabbing" : "cursor-grab",
        )}
      />
      {shown !== "none" && (
        <div
          className={cn(
            "absolute top-1/2 left-1/2 transition-opacity duration-250 motion-reduce:transition-none",
            shown === "fading"
              ? "pointer-events-none opacity-0"
              : "opacity-100",
          )}
          style={{ transform: `translate(-50%, -50%) scale(${scale})` }}
        >
          <ChatPhone
            ref={phoneRef}
            state={phone}
            label={label}
            sent={sent}
            onFocus={() => api.current.hold()}
            onSend={(text) => {
              api.current.hold();
              setSent((list) => [...list, { id: Date.now(), text }]);
            }}
          />
          {shown === "open" && webgl && (
            <button
              type="button"
              onClick={() => api.current.close(true)}
              aria-label="Close chat"
              style={{ transform: `scale(${1 / scale})` }}
              className="absolute -top-3 -right-3 inline-flex size-10 items-center justify-center rounded-full border bg-fd-background text-fd-muted-foreground transition-colors hover:bg-fd-accent hover:text-fd-accent-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-fd-ring"
            >
              <X aria-hidden className="size-4" />
            </button>
          )}
        </div>
      )}
      <div className="pointer-events-none absolute inset-x-0 bottom-4 flex justify-center">
        <button
          type="button"
          onClick={goOn}
          className="pointer-events-auto inline-flex items-center gap-1.5 rounded-md border bg-fd-background px-3 py-1.5 text-sm font-medium text-fd-muted-foreground transition-colors hover:bg-fd-accent hover:text-fd-accent-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-fd-ring"
        >
          Continue
          <ArrowDown aria-hidden className="size-3.5" />
        </button>
      </div>
      {webgl && (
        <div className="absolute right-4 bottom-4 flex items-center gap-0.5 rounded-lg border bg-fd-background p-0.5 max-sm:flex-col">
          <button
            type="button"
            aria-label="Zoom in"
            onClick={() => api.current.zoom(0.4)}
            className={control}
          >
            <Plus aria-hidden className="size-4" />
          </button>
          <button
            type="button"
            aria-label="Zoom out"
            onClick={() => api.current.zoom(2.5)}
            className={control}
          >
            <Minus aria-hidden className="size-4" />
          </button>
          <button
            type="button"
            aria-label={paused ? "Play" : "Pause"}
            onClick={() => api.current.pause()}
            className={control}
          >
            {paused ? (
              <Play aria-hidden className="size-3.5" fill="currentColor" />
            ) : (
              <Pause aria-hidden className="size-3.5" fill="currentColor" />
            )}
          </button>
        </div>
      )}
    </div>
  );
}
