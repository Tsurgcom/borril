import { type Atlas, buildAtlas } from "@/components/chat-atlas";
import { type Cell, frame, phoneClock } from "@/components/chat-camera";
import { listen } from "@/components/chat-input";
import { buildLand } from "@/components/chat-land";
import {
  type Layout,
  layOut,
  type PhoneState,
  phoneFonts,
  phoneState,
  pillWidths,
} from "@/components/chat-layout";
import { Motion } from "@/components/chat-motion";
import { usualPlace, visitorPlace } from "@/components/chat-place";
import { Planet, readPalette } from "@/components/chat-planet";
import { sideControls } from "@/components/chat-room";

const mostPixels = 5_200_000;
const idleInterval = 30;

export type OpenPhone = {
  transcript: number;
  state: PhoneState;
  pill?: number;
  spot?: { x: number; y: number; scale: number };
};

export type StageEvents = {
  phone: (phone: OpenPhone | null) => void;
  opened: () => void;
  drawn: (on: boolean) => void;
  line: (on: boolean) => void;
  grabbing: (on: boolean) => void;
};

export type StageControls = {
  zoom: (factor: number) => void;
  pan: (dx: number, dy: number) => void;
  openMiddle: () => void;
  close: () => void;
  pause: (on: boolean) => void;
  leave: () => void;
  dispose: () => void;
};

export function startStage(
  node: HTMLElement,
  canvas: HTMLCanvasElement,
  line: HTMLElement,
  events: StageEvents,
): StageControls {
  const land = buildLand();
  const motion = new Motion(
    window.matchMedia("(prefers-reduced-motion: reduce)").matches,
    usualPlace,
    land,
    () => {
      sync();
      delete node.dataset.tabbing;
      events.opened();
    },
    () => events.phone(null),
  );
  let planet: Planet | null = null;
  let atlas: Atlas | null = null;
  let layouts: Layout[] | null = null;
  let pills: number[] = [];
  let lineShown = false;
  let request = 0;
  let previous = 0;
  let drawnAt = 0;
  let visible = false;
  let dirty = true;
  let last = "";
  let width = 1;
  let height = 1;
  let sharpness = 1;
  let ratio = 1;
  let slow = 0;
  let fast = 0;
  let disposed = false;

  const sync = () => {
    if (!motion.opened) return;
    const { transcript, seconds } = phoneClock(motion.opened, motion.time);
    const state = phoneState(transcript, seconds, layouts);
    const phone = {
      transcript,
      state,
      pill: pills[transcript],
      spot: motion.room.phone,
    };
    const next = JSON.stringify(phone);
    if (next === last) return;
    last = next;
    events.phone(phone);
  };

  const syncLine = () => {
    const on = !!planet && motion.line === "shown" && !!motion.room.line;
    if (on === lineShown) return;
    lineShown = on;
    events.line(on);
  };

  const fit = () => {
    const wanted = Math.min(window.devicePixelRatio || 1, 2);
    const cap = Math.sqrt(mostPixels / (width * height));
    ratio = Math.min(wanted, cap) * sharpness;
    canvas.width = Math.max(1, Math.round(width * ratio));
    canvas.height = Math.max(1, Math.round(height * ratio));
    dirty = true;
  };

  const resize = () => {
    const section = node.parentElement;
    const left = section ? section.getBoundingClientRect().left : 0;
    width = document.documentElement.clientWidth;
    height = node.clientHeight;
    node.style.marginLeft = `${-left}px`;
    node.style.width = `${width}px`;
    canvas.style.width = `${width}px`;
    canvas.style.height = `${height}px`;
    motion.resize(
      { width, height },
      { width: line.offsetWidth, height: line.offsetHeight },
      window.matchMedia(sideControls).matches,
    );
    if (motion.room.line) {
      line.style.left = `${Math.round(motion.room.line.left)}px`;
      line.style.top = `${Math.round(motion.room.line.top)}px`;
    }
    fit();
    last = "";
    sync();
    wake();
  };

  const adapt = (interval: number) => {
    const late = interval > 45 ? 4 : 1;
    slow = interval > 25 ? slow + late : Math.max(0, slow - 0.5);
    fast = interval < 14 ? fast + 1 : 0;
    if (slow > 10 && sharpness > 0.45) {
      sharpness = Math.max(0.45, sharpness * 0.8);
      slow = 0;
      fit();
    } else if (fast > 240 && sharpness < 1) {
      sharpness = Math.min(1, sharpness * 1.2);
      fast = 0;
      fit();
    }
  };

  const tick = (now: number) => {
    request = 0;
    if (!visible || document.hidden || disposed) return;
    const gap = now - previous;
    const dt = Math.min(gap, 100);
    previous = now;
    motion.step(now, dt);
    sync();
    syncLine();
    const { busy, running } = motion;
    if (dirty || busy || now - drawnAt >= idleInterval) {
      if (busy && gap < 200) adapt(gap);
      drawnAt = now;
      dirty = false;
      planet?.draw({
        frame: frame(motion.view),
        middle: motion.middle,
        time: motion.time,
        scale: ratio,
        home: motion.home,
        pop: motion.pop,
        front: motion.front,
        focus: motion.focus,
        dim: motion.dim,
      });
    }
    if (busy || running || motion.fading) schedule();
  };

  const schedule = () => {
    if (!request && !disposed) request = requestAnimationFrame(tick);
  };
  const wake = () => {
    dirty = true;
    if (request || disposed) return;
    previous = performance.now();
    schedule();
  };

  const paint = () => {
    try {
      const style = getComputedStyle(node);
      const fonts = phoneFonts(
        style.fontFamily,
        style.getPropertyValue("--font-jetbrains").trim() || "monospace",
      );
      const ctx = document.createElement("canvas").getContext("2d");
      if (!ctx) throw new Error("2d");
      layouts ??= layOut(ctx, fonts);
      pills = pillWidths(ctx, fonts);
      atlas ??= buildAtlas(layouts, pills, fonts);
      planet = new Planet(canvas, atlas, land, readPalette(node));
      events.drawn(true);
    } catch {
      planet = null;
      events.drawn(false);
      motion.openHome();
      last = "";
      sync();
    }
    wake();
  };

  resize();
  const placed = visitorPlace().then((place) => {
    motion.arrive(place);
    wake();
  });
  Promise.all([document.fonts.ready, motion.reduced && placed]).then(() => {
    if (disposed) return;
    resize();
    paint();
  });

  const input = listen(node, canvas, motion, wake, events.grabbing);
  const sizes = new ResizeObserver(resize);
  sizes.observe(node);
  sizes.observe(document.documentElement);
  const views = new IntersectionObserver(
    ([entry]) => {
      visible = entry.isIntersecting;
      if (entry.intersectionRatio >= 0.55) motion.begin(performance.now());
      if (entry.intersectionRatio < 0.45) input.explore(false);
      wake();
    },
    { threshold: [0, 0.45, 0.55] },
  );
  views.observe(node);
  const theme = new MutationObserver(() => {
    planet?.setPalette(readPalette(node));
    wake();
  });
  theme.observe(document.documentElement, { attributeFilter: ["class"] });
  const lost = (event: Event) => {
    event.preventDefault();
    planet = null;
  };
  document.addEventListener("visibilitychange", wake);
  canvas.addEventListener("webglcontextlost", lost);
  canvas.addEventListener("webglcontextrestored", paint);

  const act = (action: () => void) => () => {
    input.explore(true);
    action();
    wake();
  };
  const openCell = (cell: Cell | null) => cell && input.open(cell);

  return {
    zoom: (factor) =>
      act(() => {
        const { x, y } = motion.middle;
        motion.zoomBy(factor, x, y, true);
      })(),
    pan: (dx, dy) =>
      act(() => {
        const { x, y } = motion.middle;
        const place = motion.placeAt(x, y);
        motion.take();
        motion.drag(place, x + dx, y + dy, dx, dy);
      })(),
    openMiddle: () => {
      const { x, y } = motion.middle;
      openCell(motion.cellAt(x, y, Number.POSITIVE_INFINITY));
    },
    close: () => {
      motion.close(performance.now());
      delete node.dataset.tabbing;
      canvas.focus({ preventScroll: true });
      wake();
    },
    pause: (on) => {
      motion.pause(on);
      wake();
    },
    leave: () => input.explore(false),
    dispose: () => {
      disposed = true;
      cancelAnimationFrame(request);
      input.stop();
      sizes.disconnect();
      views.disconnect();
      theme.disconnect();
      document.removeEventListener("visibilitychange", wake);
      canvas.removeEventListener("webglcontextlost", lost);
      canvas.removeEventListener("webglcontextrestored", paint);
    },
  };
}
