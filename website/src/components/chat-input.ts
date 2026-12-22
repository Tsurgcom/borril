import { type Cell, type Place, wrap } from "@/components/chat-camera";
import type { Motion } from "@/components/chat-motion";

type Finger = { x: number; y: number; startX: number; startY: number };
type SafariPinch = MouseEvent & { scale: number };

const dragThreshold = 6;
const gestureGap = 220;
const doubleClick = 320;

export function listen(
  stage: HTMLElement,
  canvas: HTMLCanvasElement,
  motion: Motion,
  changed: () => void,
  grabbing: (on: boolean) => void,
) {
  const off = new AbortController();
  const { signal } = off;
  const fingers = new Map<number, Finger>();
  let exploring = false;
  let grab: Place | null = null;
  let spread = { distance: 1, height: 1 };
  let last = { t: 0, lat: 0, lon: 0 };
  let speed = { lat: 0, lon: 0 };
  let click = { t: 0, x: 0, y: 0 };
  let delayed = 0;
  let gesture = { zoom: false, modifier: false, t: 0 };

  const explore = (on: boolean) => {
    exploring = on;
  };
  const point = (event: MouseEvent) => {
    const box = canvas.getBoundingClientRect();
    return { x: event.clientX - box.left, y: event.clientY - box.top };
  };
  const middle = () => {
    const [a, b] = [...fingers.values()];
    return {
      x: (a.x + b.x) / 2,
      y: (a.y + b.y) / 2,
      distance: Math.max(20, Math.hypot(a.x - b.x, a.y - b.y)),
    };
  };

  const open = (cell: Cell) => {
    explore(true);
    stage.scrollIntoView({ behavior: motion.reduced ? "auto" : "smooth" });
    motion.open(cell, performance.now());
    changed();
  };

  const startDrag = () => {
    motion.take();
    motion.dragging = true;
    explore(true);
    grabbing(true);
  };

  const down = (event: PointerEvent) => {
    if (event.button !== 0) return;
    const { x, y } = point(event);
    canvas.setPointerCapture(event.pointerId);
    fingers.set(event.pointerId, { x, y, startX: x, startY: y });
    motion.touch();
    motion.pressed = true;
    motion.stop();
    speed = { lat: 0, lon: 0 };
    last = { t: performance.now(), lat: motion.view.lat, lon: motion.view.lon };
    if (fingers.size === 1) {
      grab = motion.placeAt(x, y);
    } else if (fingers.size === 2) {
      const at = middle();
      spread = { distance: at.distance, height: motion.view.height };
      grab = motion.placeAt(at.x, at.y);
    }
    changed();
  };

  const move = (event: PointerEvent) => {
    const finger = fingers.get(event.pointerId);
    if (!finger) return;
    const { x, y } = point(event);
    const dx = x - finger.x;
    const dy = y - finger.y;
    finger.x = x;
    finger.y = y;
    if (!motion.dragging) {
      const far = Math.hypot(x - finger.startX, y - finger.startY);
      if (fingers.size === 1 && far < dragThreshold) return;
      startDrag();
    }
    if (fingers.size === 1) {
      motion.drag(grab, x, y, dx, dy);
      const now = performance.now();
      const span = now - last.t;
      if (span > 6) {
        const { lat, lon } = motion.view;
        speed = {
          lat: speed.lat * 0.6 + ((lat - last.lat) / span) * 0.4,
          lon: speed.lon * 0.6 + (wrap(lon - last.lon) / span) * 0.4,
        };
        last = { t: now, lat, lon };
      }
    } else if (fingers.size === 2) {
      const at = middle();
      motion.pinch(
        (spread.height * spread.distance) / at.distance,
        grab,
        at.x,
        at.y,
      );
    }
    changed();
  };

  const pick = (x: number, y: number, mouse: boolean) => {
    const now = performance.now();
    const twice =
      now - click.t < doubleClick && Math.hypot(x - click.x, y - click.y) < 24;
    click = { t: twice ? 0 : now, x, y };
    window.clearTimeout(delayed);
    if (twice) {
      explore(true);
      motion.zoomBy(0.35, x, y, true);
      changed();
      return;
    }
    const cell = motion.cellAt(x, y);
    if (!cell) return;
    if (motion.reduced && mouse) {
      delayed = window.setTimeout(() => open(cell), doubleClick);
    } else {
      open(cell);
    }
  };

  const up = (event: PointerEvent) => {
    const finger = fingers.get(event.pointerId);
    if (!finger) return;
    fingers.delete(event.pointerId);
    speed = performance.now() - last.t > 90 ? { lat: 0, lon: 0 } : speed;
    if (fingers.size > 0) {
      const [rest] = fingers.values();
      grab = motion.placeAt(rest.x, rest.y);
      speed = { lat: 0, lon: 0 };
      last = { ...last, t: performance.now() };
      return;
    }
    motion.pressed = false;
    if (motion.dragging) {
      motion.dragging = false;
      motion.throw(speed.lat, speed.lon);
      grabbing(false);
      if (event.pointerType === "mouse" && !inside(event)) explore(false);
    } else if (event.type === "pointerup") {
      pick(finger.x, finger.y, event.pointerType === "mouse");
    }
    changed();
  };

  const inside = (event: MouseEvent) => {
    const box = stage.getBoundingClientRect();
    return (
      event.clientX >= box.left &&
      event.clientX < box.right &&
      event.clientY >= box.top &&
      event.clientY < box.bottom
    );
  };

  const guard = (event: WheelEvent) => {
    if (gesture.zoom && event.cancelable) event.preventDefault();
  };
  const track = (event: WheelEvent) => {
    const now = performance.now();
    const modifier = event.ctrlKey || event.metaKey || event.altKey;
    if (now - gesture.t > gestureGap || (modifier && !gesture.modifier)) {
      const over = stage.contains(event.target as Node);
      const outwards = event.deltaY > 0;
      const free = motion.atWidest ? exploring && !outwards : !motion.opening;
      const zoom = over && (modifier || (free && !event.shiftKey));
      if (over && !zoom) explore(false);
      gesture = { zoom, modifier, t: now };
      window.removeEventListener("wheel", guard);
      if (zoom) window.addEventListener("wheel", guard, { passive: false });
    }
    gesture.t = now;
  };
  const wheel = (event: WheelEvent) => {
    if (!gesture.zoom) return;
    if (event.cancelable) event.preventDefault();
    const unit = [1, 16, stage.clientHeight][event.deltaMode] ?? 1;
    const fine = event.ctrlKey && Math.abs(event.deltaY) < 40 ? 0.01 : 0.0018;
    const amount = Math.max(-0.45, Math.min(0.45, event.deltaY * unit * fine));
    if (amount === 0) return;
    const { x, y } = point(event);
    motion.zoomBy(Math.exp(amount), x, y);
    changed();
  };

  let pinched = 1;
  const safariPinch = (event: Event) => {
    if (fingers.size > 0) return;
    event.preventDefault();
    const { scale } = event as SafariPinch;
    if (event.type === "gesturechange") {
      const { x, y } = point(event as SafariPinch);
      motion.zoomBy(pinched / scale, x, y);
      changed();
    }
    pinched = scale;
  };

  const twoFingers = (event: TouchEvent) => {
    if (event.touches.length > 1 && event.cancelable) event.preventDefault();
  };

  canvas.addEventListener("pointerdown", down, { signal });
  canvas.addEventListener("pointermove", move, { signal });
  canvas.addEventListener("pointerup", up, { signal });
  canvas.addEventListener("pointercancel", up, { signal });
  canvas.addEventListener("touchstart", twoFingers, { signal, passive: false });
  canvas.addEventListener("touchmove", twoFingers, { signal, passive: false });
  stage.addEventListener("gesturestart", safariPinch, { signal });
  stage.addEventListener("gesturechange", safariPinch, { signal });
  window.addEventListener("wheel", track, {
    signal,
    passive: true,
    capture: true,
  });
  stage.addEventListener("wheel", wheel, { signal, passive: false });
  stage.addEventListener(
    "pointerleave",
    (event) => {
      if (event.pointerType === "mouse" && !motion.dragging) explore(false);
    },
    { signal },
  );
  stage.addEventListener(
    "focusout",
    (event) => {
      const next = event.relatedTarget;
      if (next instanceof Node && !stage.contains(next)) explore(false);
    },
    { signal },
  );
  document.addEventListener(
    "pointerdown",
    (event) => {
      delete stage.dataset.tabbing;
      if (!stage.contains(event.target as Node)) explore(false);
    },
    { signal, capture: true },
  );
  document.addEventListener(
    "keydown",
    (event) => {
      const { target } = event;
      if (event.key === "Tab") stage.dataset.tabbing = "";
      const here = target === document.body || stage.contains(target as Node);
      if (event.key !== "Escape" || !here) return;
      if (motion.opened) {
        motion.close(performance.now());
        delete stage.dataset.tabbing;
        canvas.focus({ preventScroll: true });
        changed();
      } else {
        explore(false);
      }
    },
    { signal },
  );

  return {
    explore,
    open,
    stop() {
      window.clearTimeout(delayed);
      window.removeEventListener("wheel", guard);
      off.abort();
    },
  };
}
