import { type Atlas, buildAtlas } from "@/components/chat-atlas";
import { type Cell, frame, phoneClock } from "@/components/chat-camera";
import { listen } from "@/components/chat-input";
import {
  type Layout,
  layOut,
  type PhoneState,
  phoneFonts,
  phoneState,
} from "@/components/chat-layout";
import { Motion } from "@/components/chat-motion";
import { Planet, readPalette } from "@/components/chat-planet";

const mostPixels = 5_200_000;
const idleInterval = 30;

export type OpenPhone = {
  transcript: number;
  state: PhoneState;
  scale: number;
};

export type StageEvents = {
  phone: (phone: OpenPhone | null) => void;
  opened: () => void;
  drawn: (on: boolean) => void;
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
  events: StageEvents,
): StageControls {
  const motion = new Motion(
    window.matchMedia("(prefers-reduced-motion: reduce)").matches,
    () => {
      sync();
      events.opened();
    },
    () => events.phone(null),
  );
  let planet: Planet | null = null;
  let atlas: Atlas | null = null;
  let layouts: Layout[] | null = null;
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
    const phone = { transcript, state, scale: motion.scale };
    const next = JSON.stringify(phone);
    if (next === last) return;
    last = next;
    events.phone(phone);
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
    motion.resize({ width, height });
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
    const { busy, running } = motion;
    if (dirty || busy || now - drawnAt >= idleInterval) {
      if (busy && gap < 200) adapt(gap);
      drawnAt = now;
      dirty = false;
      planet?.draw({
        frame: frame(motion.view),
        time: motion.time,
        scale: ratio,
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
      layouts ??= ctx && layOut(ctx, fonts);
      if (!layouts) throw new Error("2d");
      atlas ??= buildAtlas(layouts, fonts);
      planet = new Planet(canvas, atlas, readPalette(node));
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
  document.fonts.ready.then(() => {
    if (!disposed) paint();
  });

  const input = listen(node, canvas, motion, wake, events.grabbing);
  const sizes = new ResizeObserver(resize);
  sizes.observe(node);
  sizes.observe(document.documentElement);
  const views = new IntersectionObserver(
    ([entry]) => {
      visible = entry.isIntersecting;
      if (entry.intersectionRatio >= 0.4) motion.begin(performance.now());
      if (entry.intersectionRatio < 0.45) input.explore(false);
      wake();
    },
    { threshold: [0, 0.4, 0.45] },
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
      act(() => motion.zoomBy(factor, width / 2, height / 2, true))(),
    pan: (dx, dy) =>
      act(() => {
        const place = motion.placeAt(width / 2, height / 2);
        motion.take();
        motion.drag(place, width / 2 + dx, height / 2 + dy, dx, dy);
      })(),
    openMiddle: () => openCell(motion.cellAt(width / 2, height / 2)),
    close: () => {
      motion.close(performance.now());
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
