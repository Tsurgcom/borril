import {
  fromView,
  inner,
  pitchX,
  radius,
  tanHalf,
  type Vec,
} from "@/components/chat-camera";
import { Places, type Shot, smallestCell } from "@/components/chat-crowd";

export const tile = 32;
export const steps = 3;

const tintedBelow = 90;
const mostBend = 0.3;
const poleRing = 0.3;

type Probe = {
  inside: number;
  coarsest: number;
  away: number;
  bend: number;
  across: number;
  ahead: number;
};

export class Tiles {
  readonly edge = new Places();
  readonly dotted = new Places();
  readonly plain = new Places();
  private probes: Probe[] = [];

  private probe(shot: Shot, home: Vec, x: number, y: number, into: Probe) {
    const { position, altitude, forward, right, up } = shot.frame;
    const k = (2 * tanHalf) / shot.stage.height;
    const across = (x - shot.middle.x) * k;
    const above = (shot.middle.y - y) * k;
    const ray: Vec = [
      forward[0] + right[0] * across + up[0] * above,
      forward[1] + right[1] * across + up[1] * above,
      forward[2] + right[2] * across + up[2] * above,
    ];
    const stretch = Math.sqrt(inner(ray, ray));
    const b = inner(position, ray) / stretch;
    const c = altitude * (2 * radius + altitude);
    const gone = b * b - c;
    into.inside = b < 0 ? (gone * stretch) / (2 * radius * k * -b) : -1e9;
    into.coarsest = Number.POSITIVE_INFINITY;
    into.away = 0;
    into.bend = Number.POSITIVE_INFINITY;
    if (gone <= 0 || b >= 0) return;
    const t = c / (Math.sqrt(gone) - b) / stretch;
    const n: Vec = [
      (position[0] + ray[0] * t) / radius,
      (position[1] + ray[1] * t) / radius,
      (position[2] + ray[2] * t) / radius,
    ];
    const facing = Math.max(1e-3, -inner(ray, n) / stretch);
    const slope = Math.sqrt(Math.max(0, 1 - facing * facing)) / facing;
    const along = (t * stretch) / (radius * facing);
    into.bend = ((tile / steps) ** 2 / 8) * k * slope * (2 + along);
    into.coarsest = (t * k) / facing;
    into.across = n[0];
    into.ahead = n[2];
    into.away =
      Math.hypot(n[0] - home[0], n[1] - home[1], n[2] - home[2]) * radius;
  }

  lay(shot: Shot) {
    const { width, height } = shot.stage;
    const { probes } = this;
    for (const tiles of [this.edge, this.dotted, this.plain]) tiles.count = 0;
    const across = Math.ceil(width / tile);
    const down = Math.ceil(height / tile);
    const home = fromView(shot.frame, shot.home);
    const span = across + 1;
    while (probes.length < span * (down + 1)) {
      const empty = { inside: 0, coarsest: 0, away: 0 };
      probes.push({ ...empty, bend: 0, across: 0, ahead: 0 });
    }
    for (let y = 0; y <= down; y++) {
      for (let x = 0; x <= across; x++) {
        this.probe(shot, home, x * tile, y * tile, probes[y * span + x]);
      }
    }
    for (let y = 0; y < down; y++) {
      for (let x = 0; x < across; x++) {
        const tiles = this.sort(shot.front, y * span + x, span);
        tiles?.push(x, y);
      }
    }
  }

  private sort(front: number, at: number, span: number) {
    const { probes } = this;
    let deepest = -1e9;
    let coarsest = 0;
    let closest = Number.POSITIVE_INFINITY;
    let furthest = 0;
    let bend = 0;
    let ring = 1;
    let left = 0;
    let behind = 0;
    for (const corner of [at, at + 1, at + span, at + span + 1]) {
      const probe = probes[corner];
      deepest = Math.max(deepest, probe.inside);
      coarsest = Math.max(coarsest, probe.coarsest);
      closest = Math.min(closest, probe.away);
      furthest = Math.max(furthest, probe.away);
      bend = Math.max(bend, probe.bend);
      ring = Math.min(ring, Math.hypot(probe.across, probe.ahead));
      if (probe.across < 0) left += 1;
      if (probe.ahead < 0) behind += 1;
    }
    if (deepest < -tile * 1.5) return null;
    if (closest * 2 - furthest > front) return null;
    const cell = pitchX / (coarsest * 1.1);
    if (cell > tintedBelow) return null;
    const torn = behind > 0 && left % 4 > 0;
    if (bend > mostBend || ring < poleRing || torn) return this.edge;
    return cell > smallestCell ? this.plain : this.dotted;
  }
}
