import { type Cell, frame, phoneClock } from "@/components/chat-camera";
import { listen } from "@/components/chat-input";
import type { Kit } from "@/components/chat-kit";
import { type PhoneState, phoneState } from "@/components/chat-layout";
import { Motion } from "@/components/chat-motion";
import { readPalette } from "@/components/chat-palette";
import { usualPlace, visitorPlace } from "@/components/chat-place";
import { Quality } from "@/components/chat-quality";
import { sideControls } from "@/components/chat-room";
import type { Globe } from "@/components/chat-scene";
import { setUp } from "@/components/chat-setup";
import { finish } from "@/components/chat-work";

const mostPixels = 5_200_000;
const calmPace = 30;
const busyPace = 10;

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
  finished: (on: boolean) => void;
  grabbing: (on: boolean) => void;
  plain: () => void;
};

export type StageControls = {
  zoom: (factor: number) => void;
  pan: (dx: number, dy: number) => void;
  openMiddle: () => void;
  close: () => void;
  pause: (on: boolean) => void;
  replay: () => void;
  leave: () => void;
  dispose: () => void;
};

export function startStage(
  node: HTMLElement,
  canvas: HTMLCanvasElement,
  line: HTMLElement,
  plain: boolean,
  events: StageEvents,
): StageControls {
  const motion = new Motion(
    window.matchMedia("(prefers-reduced-motion: reduce)").matches,
    usualPlace,
    () => {
      sync();
      delete node.dataset.tabbing;
      events.opened();
    },
    () => events.phone(null),
  );
  const quality = new Quality();
  let globe: Globe | null = null;
  let kit: Kit | null = null;
  let attempt = 0;
  let lineShown = false;
  let finished = false;
  let request = 0;
  let previous = 0;
  let drawnAt = 0;
  let visible = false;
  let watched = false;
  let dirty = true;
  let last = "";
  let width = 1;
  let height = 1;
  let ratio = 1;
  let disposed = false;

  const sync = () => {
    if (!motion.opened) return;
    const { transcript, seconds } = phoneClock(motion.opened, motion.time);
    const state = phoneState(transcript, seconds, kit?.layouts ?? null);
    const phone = {
      transcript,
      state,
      pill: kit?.pills[transcript],
      spot: motion.room.phone,
    };
    const next = JSON.stringify(phone);
    if (next === last) return;
    last = next;
    events.phone(phone);
  };

  const syncLine = () => {
    const on = !!globe && motion.line === "shown" && !!motion.room.line;
    if (on === lineShown) return;
    lineShown = on;
    events.line(on);
  };

  const syncFinished = () => {
    const on = !motion.reduced && !motion.opening;
    if (on === finished) return;
    finished = on;
    events.finished(on);
  };

  const loadOf = ({ load }: Globe) => load * ratio ** 2;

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
    last = "";
    sync();
    wake();
  };

  const draw = () => {
    if (!globe) return;
    const cap = Math.sqrt(mostPixels / (width * height));
    ratio = Math.min(window.devicePixelRatio || 1, 2, cap);
    quality.suit(loadOf(globe));
    return globe.draw({
      frame: frame(motion.view),
      stage: { width, height },
      middle: motion.middle,
      time: motion.time,
      scale: ratio * quality.sharpness,
      home: motion.home,
      pop: motion.pop,
      front: motion.front,
      focus: motion.focus,
      dim: motion.dim,
    });
  };

  const tick = (now: number) => {
    request = 0;
    if (!globe || !visible || document.hidden || disposed) return;
    const dt = Math.min(now - previous, 100);
    previous = now;
    motion.step(now, dt);
    syncLine();
    syncFinished();
    const active = dirty || motion.busy;
    const since = now - drawnAt;
    const software = Number.isFinite(globe.power);
    const pace = !active || software ? calmPace : busyPace;
    const due = since >= pace || (motion.dragging && !software);
    if (due || motion.busy) sync();
    if (due && !globe.busy) {
      if (motion.busy || software) quality.judge(since, loadOf(globe));
      drawnAt = now;
      dirty = false;
      draw();
    }
    if (dirty || motion.busy || motion.running || motion.fading) schedule();
  };

  const schedule = () => {
    if (!request && !disposed) request = requestAnimationFrame(tick);
  };
  const wake = () => {
    dirty = true;
    if (request || disposed) return;
    previous = performance.now();
    drawnAt = 0;
    schedule();
  };

  const begin = () => {
    if (globe && watched) motion.begin(performance.now());
  };

  const fail = () => {
    attempt += 1;
    globe?.dispose?.();
    globe = null;
    input.stop();
    events.drawn(false);
    motion.openHome();
    last = "";
    sync();
    wake();
  };

  const paint = async () => {
    attempt += 1;
    const mine = attempt;
    const wanted = () => !disposed && mine === attempt;
    try {
      const heard = { failed: () => wanted() && fail(), changed: wake };
      const made = await finish(setUp(node, canvas, kit, plain, heard), wanted);
      if (!made) return;
      if (!wanted()) {
        made.globe.dispose?.();
        return;
      }
      if (!kit) motion.settleOn(made.kit.land);
      ({ kit, globe } = made);
      quality.start(globe.power);
      await draw();
      if (!wanted()) return;
      events.drawn(true);
      begin();
      wake();
    } catch {
      if (!wanted()) return;
      if (plain) fail();
      else events.plain();
    }
  };

  resize();
  const placed = visitorPlace().then((place) => {
    motion.arrive(place);
    wake();
  });

  const input = listen(node, canvas, motion, wake, events.grabbing);
  const sizes = new ResizeObserver(resize);
  sizes.observe(node);
  sizes.observe(document.documentElement);
  const nearby = new IntersectionObserver(
    async ([entry]) => {
      if (!entry.isIntersecting) return;
      nearby.disconnect();
      await Promise.all([document.fonts.ready, motion.reduced && placed]);
      if (disposed) return;
      resize();
      paint();
    },
    { rootMargin: "75% 0px" },
  );
  nearby.observe(node);
  const views = new IntersectionObserver(
    ([entry]) => {
      visible = entry.isIntersecting;
      watched = entry.intersectionRatio >= 0.55;
      if (entry.intersectionRatio < 0.45) input.explore(false);
      begin();
      wake();
    },
    { threshold: [0, 0.45, 0.55] },
  );
  views.observe(node);
  const theme = new MutationObserver(() => {
    globe?.setPalette(readPalette(node));
    wake();
  });
  theme.observe(document.documentElement, { attributeFilter: ["class"] });
  const lost = (event: Event) => {
    event.preventDefault();
    attempt += 1;
    globe = null;
  };
  document.addEventListener("visibilitychange", wake);
  canvas.addEventListener("webglcontextlost", lost);
  canvas.addEventListener("webglcontextrestored", paint);

  const act = (action: () => void) => {
    if (!globe) return;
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
      }),
    pan: (dx, dy) =>
      act(() => {
        const { x, y } = motion.middle;
        const place = motion.placeAt(x, y);
        motion.take();
        motion.drag(place, x + dx, y + dy, dx, dy);
      }),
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
    replay: async () => {
      if (!globe) return;
      input.explore(false);
      const away = canvas.animate(
        { opacity: [1, 0] },
        { duration: 250, fill: "forwards" },
      );
      await away.finished;
      if (disposed) return;
      motion.replay(performance.now());
      wake();
      canvas.animate({ opacity: [0, 1] }, { duration: 400 });
      away.cancel();
    },
    leave: () => input.explore(false),
    dispose: () => {
      disposed = true;
      cancelAnimationFrame(request);
      globe?.dispose?.();
      input.stop();
      sizes.disconnect();
      nearby.disconnect();
      views.disconnect();
      theme.disconnect();
      document.removeEventListener("visibilitychange", wake);
      canvas.removeEventListener("webglcontextlost", lost);
      canvas.removeEventListener("webglcontextrestored", paint);
    },
  };
}
