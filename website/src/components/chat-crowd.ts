import {
  type Cell,
  type Frame,
  fromView,
  inner,
  phoneHeight,
  pitchX,
  radius,
  rowAngle,
  rowCount,
  type Stage,
  tanHalf,
  type Vec,
} from "@/components/chat-camera";
import type { Land } from "@/components/chat-land";

export type Shot = {
  frame: Frame;
  stage: Stage;
  middle: { x: number; y: number };
  front: number;
  home: Cell;
};

export const smallestCell = 6;
const margin = phoneHeight * 0.6;
const turn = 2 * Math.PI;

export class Places {
  count = 0;
  spots = new Uint32Array(2048);

  private grow(extra: number) {
    const from = this.count;
    this.count += extra;
    if (this.count > this.spots.length) {
      const wider = new Uint32Array(this.count * 2);
      wider.set(this.spots);
      this.spots = wider;
    }
    return from;
  }

  add(spots: Uint32Array) {
    const at = this.grow(spots.length);
    this.spots.set(spots, at);
  }

  push(a: number, b: number) {
    const at = this.grow(1);
    this.spots[at] = a | (b << 16);
  }
}

function firstFrom(spots: Uint32Array, col: number) {
  let low = 0;
  let high = spots.length;
  while (low < high) {
    const middle = (low + high) >> 1;
    if (spots[middle] >>> 16 < col) low = middle + 1;
    else high = middle;
  }
  return low;
}

type Side = { x: number; y: number; z: number; least: number };

function sides({ frame, stage, middle, front, home }: Shot): Side[] {
  const { position, forward, right, up } = frame;
  const k = (2 * tanHalf) / stage.height;
  const side = (by: Vec, across: number, ahead: number, least = 0) => {
    const [x, y, z] = by.map((v, i) => v * across + forward[i] * ahead);
    const spare = margin * Math.hypot(x, y, z);
    const from = x * position[0] + y * position[1] + z * position[2];
    return { x, y, z, least: least + from - spare };
  };
  const furthest = (pitchX * 1.1) / smallestCell / k;
  const all = [
    { x: position[0], y: position[1], z: position[2], least: radius * radius },
    side(right, 0, -1, -furthest),
    side(up, 1, (stage.height - middle.y) * k),
    side(up, -1, middle.y * k),
    side(right, 1, middle.x * k),
    side(right, -1, (stage.width - middle.x) * k),
  ];
  if (front < radius) {
    const [x, y, z] = fromView(frame, home);
    const reach = (front + margin) / radius;
    all.push({ x, y, z, least: radius * (1 - (reach * reach) / 2) });
  }
  return all;
}

export function phonesInView(shot: Shot) {
  const k = (2 * tanHalf) / shot.stage.height;
  return shot.frame.altitude * k < pitchX / smallestCell;
}

export function gather(
  shot: Shot,
  land: Land,
  each: (spots: Uint32Array, nearest: number, widest: number) => void,
) {
  const { frame, stage } = shot;
  const { view, position, forward } = frame;
  const k = (2 * tanHalf) / stage.height;
  const walls = sides(shot);
  const away = Math.acos(radius / Math.hypot(...position));
  const middleRow = Math.floor((view.lat + Math.PI / 2) / rowAngle);
  const reach = Math.ceil(away / rowAngle) + 1;
  const lastRow = Math.min(rowCount - 1, middleRow + reach);

  for (let row = Math.max(0, middleRow - reach); row <= lastRow; row++) {
    const lat = -Math.PI / 2 + (row + 0.5) * rowAngle;
    const high = radius * Math.sin(lat);
    const ring = radius * Math.cos(lat);
    let low = -Math.PI;
    let top = Math.PI;
    for (const { x, y, z, least } of walls) {
      const wave = Math.hypot(x, z) * ring;
      const need = least - y * high;
      if (need > wave) {
        top = low - 1;
        break;
      }
      if (need <= -wave) continue;
      const wide = Math.acos(need / wave);
      let centre = Math.atan2(x, z);
      centre += Math.round(((low + top) / 2 - centre) / turn) * turn;
      const from = centre - wide;
      const to = centre + wide;
      if (from + turn <= top || to - turn >= low) continue;
      low = Math.max(low, from);
      top = Math.min(top, to);
      if (top < low) break;
    }
    if (top < low) continue;

    let nearest = Number.POSITIVE_INFINITY;
    let widest = 0;
    for (const lon of [low, (low + top) / 2, top]) {
      const at: Vec = [ring * Math.sin(lon), high, ring * Math.cos(lon)];
      const way: Vec = [
        at[0] - position[0],
        at[1] - position[1],
        at[2] - position[2],
      ];
      const foot = Math.max(0, inner(way, forward)) * k;
      const facing = -inner(way, at) / radius / Math.hypot(...way);
      nearest = Math.min(nearest, foot);
      widest = Math.max(widest, foot / Math.max(0.02, facing));
    }

    const { cells, spots } = land.row(row);
    const first = ((low + view.lon) / turn) * cells - 0.5;
    const last = ((top + view.lon) / turn) * cells - 0.5;
    if (last - first >= cells) {
      each(spots, nearest, widest);
      continue;
    }
    const lap = Math.floor(first / cells) * cells;
    const between = (from: number, to: number) => {
      const start = firstFrom(spots, from);
      const end = firstFrom(spots, to + 1);
      if (end > start) each(spots.subarray(start, end), nearest, widest);
    };
    const to = Math.ceil(last) - lap;
    between(Math.floor(first) - lap, to);
    if (to >= cells) between(0, to - cells);
  }
}
