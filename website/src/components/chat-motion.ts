import {
  type Cell,
  cellAt,
  clampLatitude,
  frame,
  globeHeight,
  minHeight,
  type Place,
  phoneClock,
  placeAt,
  radius,
  readingHeight,
  type Stage,
  smooth,
  tanHalf,
  type View,
  wrap,
} from "@/components/chat-camera";
import type { Land } from "@/components/chat-land";
import { makeRoom, type Room } from "@/components/chat-room";
import { slotSeconds, timelines } from "@/components/chat-transcripts";

const exchangeSeconds = 7.5;
const pullSeconds = 10;
const landingSeconds = 0.42;
const driftSpeed = 0.017;
const everywhere = 40;
const slowest = 0.008;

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
const nextQuestion = opening.findIndex(
  (event, i) => i > firstLine && event.kind === "user",
);
const introStart = (opening[firstLine]?.start ?? 0) - 0.15;
const introEnd = (opening[nextQuestion - 1]?.end ?? 4) + 0.9;
const introRate = (introEnd - introStart) / exchangeSeconds;

export const introSeconds = introStart;

function timeAt(home: Cell, seconds: number) {
  let time = slotSeconds + seconds - phoneClock(home, 0).seconds;
  while (phoneClock(home, time).transcript !== 0) time += slotSeconds;
  return time;
}

function glide(u: number) {
  const v = Math.min(1, Math.max(0, u)) ** 0.62;
  return v * v * v * (v * (6 * v - 15) + 10);
}

function settling(seconds: number) {
  const fall = seconds - landingSeconds * 0.7;
  if (fall < 0) return 1 + 0.06 * smooth(0, landingSeconds * 0.7, seconds);
  return 1 + 0.06 * Math.exp(-fall / 0.13) * Math.cos(fall / 0.075);
}

export class Motion {
  home: Cell;
  view: View;
  time: number;
  focus: Cell;
  pop = 1;
  dim = 0;
  opened: Cell | null = null;
  dragging = false;
  pressed = false;
  paused = false;
  room: Room;
  line: "waiting" | "shown" | "gone" = "waiting";
  private stage: Stage = { width: 1, height: 1 };
  private spread = 0;
  private aside = 1;
  private rate = introRate;
  private intro: "wait" | "chat" | "done" = "wait";
  private flight: Flight | null = null;
  private zoom: { height: number; x: number; y: number } | null = null;
  private velocity = { lat: 0, lon: 0 };
  private drift = 0;
  private quietSince = 0;
  private back = 0;
  private wanted: Cell | null = null;
  private land: Land | null = null;

  constructor(
    readonly reduced: boolean,
    private place: Place,
    private readonly onOpen: (cell: Cell) => void,
    private readonly onClose: () => void,
  ) {
    this.home = this.standAt(place);
    this.focus = this.home;
    this.view = { lat: this.home.lat, lon: this.home.lon, height: 1400 };
    this.time = timeAt(this.home, introStart);
    this.room = makeRoom(this.stage, this.stage, true);
    if (reduced) {
      this.intro = "done";
      this.time += 15;
      this.spread = everywhere;
      this.line = "shown";
    }
  }

  private standAt(place: Place) {
    const lat = Math.max(-1.15, Math.min(1.15, place.lat));
    const near = { lat, lon: place.lon };
    return this.land?.nearest(near) ?? cellAt(near);
  }

  settleOn(land: Land) {
    this.land = land;
    this.arrive(this.place);
  }

  arrive(place: Place) {
    this.place = place;
    if (this.intro === "done" && !this.reduced) return;
    const { seconds } = phoneClock(this.home, this.time);
    this.home = this.standAt(place);
    this.focus = this.home;
    this.time = timeAt(this.home, seconds);
    const { lat, lon } = this.reduced ? this.outlook : this.home;
    this.view = { ...this.view, lat, lon };
  }

  private get outlook(): Place {
    return this.land?.outlook(this.home) ?? this.home;
  }

  get widest() {
    return globeHeight(this.room.share);
  }

  get atWidest() {
    return this.view.height > this.widest * 0.99;
  }

  get front() {
    return this.spread >= everywhere
      ? 1e9
      : Math.max(1, this.spread * this.view.height);
  }

  get middle() {
    const { phone, globe, aside } = this.room;
    const far = smooth(0.1, 0.8, this.view.height / this.widest);
    const x = globe.x + (aside.x - globe.x) * this.aside;
    const y = globe.y + (aside.y - globe.y) * this.aside;
    return {
      x: phone.x + (x - phone.x) * far,
      y: phone.y + (y - phone.y) * far,
    };
  }

  get busy() {
    return (
      this.dragging ||
      !!this.flight ||
      !!this.zoom ||
      (this.intro === "done" && this.spread < everywhere) ||
      (this.line === "gone" && this.aside > 0) ||
      Math.abs(this.velocity.lat) + Math.abs(this.velocity.lon) >
        slowest * this.pixel
    );
  }

  get fading() {
    const settled = this.wanted ? this.dim > 0.61 : this.dim < 0.004;
    return !settled || (!!this.wanted && this.wanted !== this.focus);
  }

  get running() {
    return !this.reduced && !this.paused && this.intro !== "wait";
  }

  get opening() {
    return this.intro !== "done" || !!this.flight?.leaving;
  }

  private get reading() {
    return readingHeight(this.stage.height, this.room.phone.scale);
  }

  pause(on: boolean) {
    this.paused = on;
    if (!on || !this.flight?.leaving) return;
    this.flight = null;
    this.pop = 1;
    this.rate = 1;
  }

  resize(stage: Stage, line: Stage, bottomFree: boolean) {
    const rest = this.atWidest || (this.reduced && this.stage.width === 1);
    this.stage = stage;
    this.room = makeRoom(stage, line, bottomFree);
    if (this.opened || (this.intro !== "done" && !this.flight)) {
      this.view.height = this.reading;
    } else if (rest) {
      this.view.height = this.widest;
    }
    this.view.height = Math.min(this.widest, this.view.height);
    if (this.flight?.leaving) this.flight.to.height = this.widest;
  }

  begin(now: number) {
    if (this.intro !== "wait") return;
    this.intro = "chat";
    this.quietSince = now;
  }

  replay(now: number) {
    this.take();
    const { lat, lon } = this.home;
    this.view = { lat, lon, height: this.reading };
    this.time = timeAt(this.home, introStart);
    this.focus = this.home;
    this.dim = 0;
    this.spread = 0;
    this.aside = 1;
    this.drift = 0;
    this.rate = introRate;
    this.line = "waiting";
    this.intro = "wait";
    this.begin(now);
  }

  touch() {
    this.line = "gone";
  }

  private settle() {
    this.touch();
    if (this.intro === "done") return;
    this.intro = "done";
    this.rate = 1;
  }

  placeAt(x: number, y: number) {
    const { width, height } = this.stage;
    const { middle } = this;
    return placeAt(
      this.view,
      x - middle.x + width / 2,
      y - middle.y + height / 2,
      this.stage,
    );
  }

  private setHeight(height: number) {
    this.view.height = Math.min(
      this.widest,
      Math.max(Math.min(minHeight, this.reading), height),
    );
  }

  private turnTo(lat: number, lon: number) {
    this.view.lat = clampLatitude(lat, this.view.lat);
    this.view.lon = wrap(lon);
  }

  private hold(place: Place, x: number, y: number, most = Math.PI) {
    const { lon } = this.view;
    for (let i = 0; i < 4; i++) {
      const now = this.placeAt(x, y);
      if (!now) return false;
      this.turnTo(
        this.view.lat + place.lat - now.lat,
        this.view.lon + wrap(place.lon - now.lon),
      );
    }
    const turned = wrap(this.view.lon - lon);
    if (Math.abs(turned) > most) {
      this.view.lon = wrap(lon + Math.sign(turned) * most);
    }
    return true;
  }

  private get pixel() {
    const { altitude } = frame(this.view);
    return (altitude * 2 * tanHalf) / this.stage.height / radius;
  }

  private spin(dx: number, dy: number) {
    const k = this.pixel;
    this.turnTo(
      this.view.lat + dy * k,
      this.view.lon - (dx * k) / Math.max(0.3, Math.cos(this.view.lat)),
    );
  }

  take() {
    this.settle();
    this.flight = null;
    this.zoom = null;
    this.pop = 1;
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
    const ring = Math.max(0.1, Math.cos(this.view.lat));
    const most = (8 * Math.hypot(dx, dy) * this.pixel) / ring;
    if (!place || !this.hold(place, x, y, most)) this.spin(dx, dy);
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
    this.spread = everywhere;
    this.aside = 0;
    this.wanted = this.home;
    this.opened = this.home;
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
    const length = Math.min(3200, 800 + 400 * change + 500 * lift);
    this.flight = { from, to, start: now, length, lift, leaving: false, land };
  }

  private leave(now: number) {
    this.intro = "done";
    this.flight = {
      from: { ...this.view },
      to: { ...this.outlook, height: this.widest },
      start: now,
      length: pullSeconds * 1000,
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
    if (flight.leaving) this.unfold(u);
    if (u < 1) return;
    this.flight = null;
    this.pop = 1;
    flight.land();
  }

  private unfold(u: number) {
    const seconds = u * pullSeconds;
    const growth = smooth(0, 0.7, u - landingSeconds / pullSeconds);
    this.rate = 1 + (introRate - 1) * (1 - smooth(0.1, 0.6, u));
    this.drift = smooth(0.5, 1, u);
    this.pop = settling(seconds);
    this.spread = seconds < landingSeconds ? 0 : 0.3 * 12 ** growth;
    if (u > 0.76 && this.line === "waiting") this.line = "shown";
  }

  step(now: number, dt: number) {
    if (this.running && this.intro !== "wait") {
      this.time += (dt / 1000) * this.rate;
    }
    if (this.intro === "chat" && this.running) {
      const { transcript, seconds } = phoneClock(this.home, this.time);
      if (transcript !== 0 || seconds > introEnd) this.leave(now);
    }
    if (this.flight) this.follow(this.flight, now);
    if (!this.opening && this.spread < everywhere) {
      this.spread = Math.max(0.3, this.spread) * Math.exp(dt / 260);
    }
    if (this.line === "gone" && !this.pressed && this.aside > 0) {
      const next = this.aside * Math.exp(-dt / 320);
      this.aside = next < 0.002 || this.reduced ? 0 : next;
    }

    if (this.zoom) {
      const { height, x, y } = this.zoom;
      const ratio = height / this.view.height;
      const place = this.placeAt(x, y);
      const near = Math.abs(Math.log(ratio)) < 0.004;
      this.setHeight(
        near ? height : this.view.height * ratio ** Math.min(1, dt / 160),
      );
      if (place) this.hold(place, x, y);
      if (near) this.zoom = null;
    }

    if (!this.dragging && !this.flight) {
      const { lat, lon } = this.velocity;
      const decay = Math.exp(-dt / 520);
      const still = Math.abs(lat) + Math.abs(lon) < 1e-8;
      this.turnTo(this.view.lat + lat * dt, this.view.lon + lon * dt);
      this.velocity = still
        ? { lat: 0, lon: 0 }
        : { lat: lat * decay, lon: lon * decay };
    }

    this.wander(now, dt);

    const target = this.wanted ? 0.62 : 0;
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
      !this.pressed &&
      !this.zoom &&
      !this.flight;
    if (!leaving) {
      const target = free && now - this.quietSince > 2500 ? 1 : 0;
      const pace = target ? 2200 : 160;
      this.drift += (target - this.drift) * Math.min(1, dt / pace);
    }
    if (!this.running || this.opened || this.drift < 0.001) return;
    const far = Math.min(1, frame(this.view).altitude / radius / 0.9);
    const lon = (this.drift * driftSpeed * far * dt) / 1000;
    const { flight, view: here } = this;
    const views = !flight
      ? [here]
      : flight.leaving
        ? [flight.from, flight.to]
        : [flight.from];
    for (const view of views) view.lon = wrap(view.lon - lon);
  }

  cellAt(x: number, y: number, reach = 16) {
    const place = this.placeAt(x, y);
    if (!place || !this.land) return null;
    const cell = cellAt(place);
    if (this.spread < 1) {
      const { row, col } = this.home;
      return cell.row === row && cell.col === col ? cell : null;
    }
    if (this.land.standing(cell.row, cell.col)) return cell;
    return this.land.nearest(place, reach * this.pixel);
  }
}
