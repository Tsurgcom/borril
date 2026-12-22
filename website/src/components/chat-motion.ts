import {
  type Cell,
  cellAt,
  clampLatitude,
  frame,
  homeCell,
  maxHeight,
  minHeight,
  type Place,
  phoneClock,
  phoneHeight,
  phoneWidth,
  placeAt,
  radius,
  readingHeight,
  type Stage,
  smooth,
  tanHalf,
  type View,
  wrap,
} from "@/components/chat-camera";
import { slotSeconds, timelines } from "@/components/chat-transcripts";

type Flight = {
  from: View;
  to: View;
  start: number;
  length: number;
  lift: number;
  leaving: boolean;
  land: () => void;
};

const opening = timelines[0] ?? [];
const firstLine = opening.findIndex((event) => event.start >= 0);
const firstAnswer = opening.findIndex(
  (event, i) => i > firstLine && event.kind === "agent",
);
const introStart = (opening[firstLine]?.start ?? 0) - 0.15;
const introEnd = (opening[firstAnswer]?.end ?? 4) + 0.3;
const introRate = 2.3;
const pullLength = 4800;

export const introSeconds = introStart;

const startTime = (() => {
  let time = slotSeconds + introStart - phoneClock(homeCell, 0).seconds;
  while (phoneClock(homeCell, time).transcript !== 0) time += slotSeconds;
  return time;
})();

function glide(u: number) {
  const v = Math.min(1, Math.max(0, u)) ** 0.7;
  return v * v * v * (v * (6 * v - 15) + 10);
}

export class Motion {
  view: View = { lat: homeCell.lat, lon: homeCell.lon, height: 1400 };
  time = startTime;
  focus: Cell = homeCell;
  dim = 0.78;
  opened: Cell | null = null;
  dragging = false;
  paused = false;
  scale = 1;
  private rate = introRate;
  private intro: "wait" | "chat" | "done" = "wait";
  private flight: Flight | null = null;
  private zoom: { height: number; x: number; y: number } | null = null;
  private velocity = { lat: 0, lon: 0 };
  private drift = 0;
  private quietSince = 0;
  private back = 0;
  private wanted: Cell | null = homeCell;
  private stage: Stage = { width: 1, height: 1 };

  constructor(
    readonly reduced: boolean,
    private readonly onOpen: (cell: Cell) => void,
    private readonly onClose: () => void,
  ) {
    if (reduced) {
      this.intro = "done";
      this.time += 15;
      this.dim = 0;
      this.wanted = null;
    }
  }

  get widest() {
    return maxHeight(this.stage.width / this.stage.height);
  }

  get atWidest() {
    return this.view.height > this.widest * 0.99;
  }

  get busy() {
    return (
      this.dragging ||
      !!this.flight ||
      !!this.zoom ||
      Math.abs(this.velocity.lat) + Math.abs(this.velocity.lon) > 1e-8
    );
  }

  get fading() {
    const settled = this.wanted ? this.dim > 0.61 : this.dim < 0.004;
    return !settled || (!!this.wanted && this.wanted !== this.focus);
  }

  get running() {
    return !this.reduced && !this.paused;
  }

  private get reading() {
    return readingHeight(this.stage.height, this.scale);
  }

  private get cruise() {
    const aspect = Math.min(1, this.stage.width / this.stage.height);
    return (radius * 0.082) / aspect ** 0.7;
  }

  pause(on: boolean) {
    this.paused = on;
    if (!on || !this.flight?.leaving) return;
    this.flight = null;
    this.rate = 1;
  }

  resize(stage: Stage) {
    const first = this.stage.width === 1;
    this.stage = stage;
    this.scale = Math.min(
      1,
      (stage.height - 136) / phoneHeight,
      (stage.width - 40) / phoneWidth,
    );
    if (this.opened || (this.intro !== "done" && !this.flight)) {
      this.view.height = this.reading;
    } else if (this.reduced && first) {
      this.view.height = this.cruise;
    }
    this.view.height = Math.min(this.widest, this.view.height);
  }

  begin(now: number) {
    if (this.intro !== "wait") return;
    this.intro = "chat";
    this.quietSince = now;
  }

  settle() {
    if (this.intro === "done") return;
    this.intro = "done";
    this.rate = 1;
    this.wanted = null;
  }

  placeAt(x: number, y: number) {
    return placeAt(this.view, x, y, this.stage);
  }

  private setHeight(height: number) {
    this.view.height = Math.min(
      this.widest,
      Math.max(Math.min(minHeight, this.reading), height),
    );
  }

  private hold(place: Place, x: number, y: number) {
    for (let i = 0; i < 4; i++) {
      const now = this.placeAt(x, y);
      if (!now) return false;
      this.view.lat = clampLatitude(this.view.lat + place.lat - now.lat);
      this.view.lon = wrap(this.view.lon + wrap(place.lon - now.lon));
    }
    return true;
  }

  private spin(dx: number, dy: number) {
    const k =
      (frame(this.view).altitude * 2 * tanHalf) / this.stage.height / radius;
    this.view.lat = clampLatitude(this.view.lat + dy * k);
    this.view.lon = wrap(
      this.view.lon - (dx * k) / Math.max(0.3, Math.cos(this.view.lat)),
    );
  }

  take() {
    this.settle();
    this.flight = null;
    this.zoom = null;
    this.velocity = { lat: 0, lon: 0 };
    this.quietSince = performance.now();
    this.release();
  }

  private release() {
    this.wanted = null;
    if (!this.opened) return;
    this.opened = null;
    this.onClose();
  }

  drag(place: Place | null, x: number, y: number, dx: number, dy: number) {
    if (!place || !this.hold(place, x, y)) this.spin(dx, dy);
    this.quietSince = performance.now();
  }

  throw(lat: number, lon: number) {
    if (this.reduced) return;
    const most = (0.004 * this.view.height) / radius;
    const speed = Math.hypot(lat, lon * Math.cos(this.view.lat));
    const k = speed > most ? most / speed : 1;
    this.velocity = { lat: lat * k, lon: lon * k };
  }

  stop() {
    this.velocity = { lat: 0, lon: 0 };
    this.zoom = null;
    if (this.flight && !this.flight.leaving) this.flight = null;
  }

  zoomBy(factor: number, x: number, y: number, eased = false) {
    const from = this.zoom?.height ?? this.view.height;
    this.take();
    if (eased && !this.reduced) {
      const least = Math.min(minHeight, this.reading);
      const height = Math.min(this.widest, Math.max(least, from * factor));
      this.zoom = { height, x, y };
      return;
    }
    const place = this.placeAt(x, y);
    this.setHeight(this.view.height * factor);
    if (place) this.hold(place, x, y);
  }

  pinch(height: number, place: Place | null, x: number, y: number) {
    this.setHeight(height);
    if (place) this.hold(place, x, y);
    this.quietSince = performance.now();
  }

  open(cell: Cell, now: number) {
    const height = this.opened ? this.back : this.view.height;
    this.take();
    this.back = height;
    this.wanted = cell;
    this.fly(
      { lat: cell.lat, lon: cell.lon, height: this.reading },
      now,
      () => {
        this.opened = cell;
        this.focus = cell;
        this.onOpen(cell);
      },
    );
  }

  openHome() {
    this.settle();
    this.wanted = homeCell;
    this.opened = homeCell;
  }

  close(now: number) {
    const cell = this.opened;
    if (!cell) return;
    this.release();
    this.quietSince = now;
    if (this.back > this.view.height * 1.3) {
      this.fly({ lat: cell.lat, lon: cell.lon, height: this.back }, now);
    }
  }

  private fly(to: View, now: number, land = () => {}) {
    const from = { ...this.view };
    const turn = wrap(to.lon - from.lon);
    const cos =
      Math.sin(from.lat) * Math.sin(to.lat) +
      Math.cos(from.lat) * Math.cos(to.lat) * Math.cos(turn);
    const distance = Math.acos(Math.min(1, cos)) * radius;
    const high = Math.max(from.height, to.height);
    const lift = Math.max(0, Math.log((distance * 0.8) / high));
    const change = Math.abs(Math.log(from.height / to.height));
    const still = change < 0.02 && distance < 4;
    if (this.reduced || still) {
      this.view = { ...to };
      land();
      return;
    }
    const length = Math.min(2400, 650 + 330 * change + 450 * lift);
    this.flight = { from, to, start: now, length, lift, leaving: false, land };
  }

  private leave(now: number) {
    this.intro = "done";
    this.wanted = null;
    const { lat, lon } = this.view;
    this.flight = {
      from: { ...this.view },
      to: { lat: lat + 0.03, lon: lon - 0.03, height: this.cruise },
      start: now,
      length: pullLength,
      lift: 0,
      leaving: true,
      land: () => {},
    };
  }

  private follow(flight: Flight, now: number) {
    const u = (now - flight.start) / flight.length;
    const { from, to } = flight;
    const k = flight.leaving ? glide(u) : smooth(0, 1, u);
    const base = from.height * (to.height / from.height) ** k;
    const change = to.height - from.height;
    const travel =
      Math.abs(change) > 0.2 * from.height ? (base - from.height) / change : k;
    this.view.lat = from.lat + (to.lat - from.lat) * travel;
    this.view.lon = wrap(from.lon + wrap(to.lon - from.lon) * travel);
    this.view.height = base * Math.exp(4 * flight.lift * k * (1 - k));
    if (flight.leaving) {
      this.rate = 1 + (introRate - 1) * (1 - smooth(0.1, 0.8, u));
      this.drift = smooth(0.35, 1, u);
    }
    if (u >= 1) {
      this.flight = null;
      flight.land();
    }
  }

  step(now: number, dt: number) {
    if (this.running && this.intro !== "wait") {
      this.time += (dt / 1000) * this.rate;
    }
    if (this.intro === "chat" && this.running) {
      const { transcript, seconds } = phoneClock(homeCell, this.time);
      if (transcript !== 0 || seconds > introEnd) this.leave(now);
    }
    if (this.flight) this.follow(this.flight, now);

    if (this.zoom) {
      const { height, x, y } = this.zoom;
      const ratio = height / this.view.height;
      const place = this.placeAt(x, y);
      const near = Math.abs(Math.log(ratio)) < 0.004;
      this.setHeight(
        near ? height : this.view.height * ratio ** Math.min(1, dt / 120),
      );
      if (place) this.hold(place, x, y);
      if (near) this.zoom = null;
    }

    if (!this.dragging && !this.flight) {
      const decay = Math.exp(-dt / 520);
      this.view.lat = clampLatitude(this.view.lat + this.velocity.lat * dt);
      this.view.lon = wrap(this.view.lon + this.velocity.lon * dt);
      this.velocity.lat *= decay;
      this.velocity.lon *= decay;
      if (Math.abs(this.velocity.lat) + Math.abs(this.velocity.lon) < 1e-8) {
        this.velocity = { lat: 0, lon: 0 };
      }
    }

    this.wander(now, dt);

    const target = this.wanted ? (this.intro === "done" ? 0.62 : 0.78) : 0;
    const moved = this.wanted && this.wanted !== this.focus;
    this.dim += ((moved ? 0 : target) - this.dim) * Math.min(1, dt / 170);
    if (moved && this.dim < 0.04) this.focus = this.wanted ?? this.focus;
  }

  private wander(now: number, dt: number) {
    const leaving = this.flight?.leaving;
    const free =
      this.running &&
      this.intro === "done" &&
      !this.opened &&
      !this.dragging &&
      !this.zoom &&
      !this.flight;
    if (!leaving) {
      const target = free && now - this.quietSince > 2500 ? 1 : 0;
      const pace = target ? 2200 : 160;
      this.drift += (target - this.drift) * Math.min(1, dt / pace);
    }
    if (!this.running || this.opened || this.drift < 0.001) return;
    const speed = 0.05 * Math.min(frame(this.view).altitude, radius * 0.9);
    const angle = (this.drift * speed * dt) / 1000 / radius;
    const north = Math.min(1, Math.max(0, (0.8 - this.view.lat) / 0.5));
    const lat = angle * 0.9 * north;
    const lon = (-angle * (1 - 0.55 * north)) / Math.cos(this.view.lat);
    const { flight, view: here } = this;
    const views = !flight
      ? [here]
      : flight.leaving
        ? [flight.from, flight.to]
        : [flight.from];
    for (const view of views) {
      view.lat = clampLatitude(view.lat + lat);
      view.lon = wrap(view.lon + lon);
    }
  }

  cellAt(x: number, y: number) {
    const place = this.placeAt(x, y);
    return place && cellAt(place);
  }
}
