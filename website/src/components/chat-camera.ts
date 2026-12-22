import { slotSeconds, transcripts } from "@/components/chat-transcripts";

export const phoneWidth = 336;
export const phoneHeight = (336 * 19) / 9;
export const pitchX = 400;
export const pitchY = 773;
export const bandRows = 4;
export const rowCount = 676;
export const radius = (rowCount * pitchY) / Math.PI;
export const rowAngle = Math.PI / rowCount;
export const fovY = (40 * Math.PI) / 180;
export const transcriptCount = transcripts.length;
export const period = transcriptCount * slotSeconds;

export function bandCells(row: number) {
  const band = Math.floor(row / bandRows);
  const low = -Math.PI / 2 + band * bandRows * rowAngle;
  const high = low + bandRows * rowAngle;
  const edge = Math.max(Math.abs(low), Math.abs(high));
  return Math.max(
    1,
    Math.floor((2 * Math.PI * radius * Math.cos(edge)) / pitchX),
  );
}

export const phoneCount = (() => {
  let total = 0;
  for (let row = 0; row < rowCount; row++) total += bandCells(row);
  return total;
})();

export function hash(row: number, col: number) {
  let h = (Math.imul(row, 0x9e3779b1) ^ Math.imul(col, 0x85ebca77)) >>> 0;
  h = (h ^ (h >>> 15)) >>> 0;
  h = Math.imul(h, 0x2c1b3c6d) >>> 0;
  h = (h ^ (h >>> 12)) >>> 0;
  h = Math.imul(h, 0x297a2d39) >>> 0;
  h = (h ^ (h >>> 15)) >>> 0;
  return (h >>> 8) / 16777216;
}

export function direction(lat: number, lon: number): Vec {
  const c = Math.cos(lat);
  return [c * Math.sin(lon), Math.sin(lat), c * Math.cos(lon)];
}

export function field(d: Vec) {
  return (
    0.5 +
    0.25 * Math.sin(9 * d[0] + 4 * d[1] + 1.3) +
    0.25 * Math.sin(7 * d[2] - 5 * d[1] + 0.4)
  );
}

export type Cell = { row: number; col: number; lat: number; lon: number };

export function cellAt(lat: number, lon: number): Cell | null {
  const rowCoord = (lat + Math.PI / 2) / rowAngle;
  const row = Math.floor(rowCoord);
  if (row < 0 || row >= rowCount) return null;
  const n = bandCells(row);
  const turn = (((lon / (2 * Math.PI)) % 1) + 1) % 1;
  const col = Math.floor(turn * n) % n;
  return cellCenter(row, col);
}

export function cellCenter(row: number, col: number): Cell {
  const n = bandCells(row);
  return {
    row,
    col,
    lat: -Math.PI / 2 + (row + 0.5) * rowAngle,
    lon: ((col + 0.5) / n) * 2 * Math.PI,
  };
}

export function phoneClock(cell: Cell, time: number) {
  const offset =
    slotSeconds *
    (0.6 * hash(cell.row, cell.col) +
      0.4 * field(direction(cell.lat, cell.lon)));
  const total = (time + offset) / slotSeconds;
  const slot = Math.floor(total);
  const base = (3 * cell.col + 7 * cell.row) % transcriptCount;
  const transcript =
    (((base + slot) % transcriptCount) + transcriptCount) % transcriptCount;
  return { transcript, phase: total - slot, offset };
}

export type Vec = [number, number, number];

const dot = (a: Vec, b: Vec) => a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
const add = (a: Vec, b: Vec, k = 1): Vec => [
  a[0] + b[0] * k,
  a[1] + b[1] * k,
  a[2] + b[2] * k,
];
const scale = (a: Vec, k: number): Vec => [a[0] * k, a[1] * k, a[2] * k];
const normalize = (a: Vec) => scale(a, 1 / Math.hypot(a[0], a[1], a[2]));

export type View = { lat: number; lon: number; height: number; tilt: number };

export function smooth(a: number, b: number, x: number) {
  const k = Math.min(1, Math.max(0, (x - a) / (b - a)));
  return k * k * (3 - 2 * k);
}

export function naturalTilt(height: number) {
  const h = height / radius;
  return 0.95 * smooth(0.012, 0.05, h) * (1 - smooth(0.18, 0.9, h));
}

export const minHeight = 520;

export function maxHeight(aspect: number) {
  const half = Math.min(fovY / 2, Math.atan(Math.tan(fovY / 2) * aspect));
  return radius * (1 / Math.sin(half * 0.8) - 1);
}

export type Frame = {
  position: Vec;
  altitude: number;
  forward: Vec;
  right: Vec;
  up: Vec;
};

export function frame(view: View): Frame {
  const { lat, lon, height, tilt } = view;
  const n = direction(lat, lon);
  const east: Vec = [Math.cos(lon), 0, -Math.sin(lon)];
  const north: Vec = [
    -Math.sin(lat) * Math.sin(lon),
    Math.cos(lat),
    -Math.sin(lat) * Math.cos(lon),
  ];
  const offset = add(
    scale(n, height * Math.cos(tilt)),
    north,
    -height * Math.sin(tilt),
  );
  const position = add(scale(n, radius), offset);
  const length = Math.hypot(position[0], position[1], position[2]);
  return {
    position,
    altitude: length - radius,
    forward: normalize(scale(offset, -1)),
    right: east,
    up: add(scale(north, Math.cos(tilt)), n, Math.sin(tilt)),
  };
}

export function ray(f: Frame, x: number, y: number, aspect: number): Vec {
  const k = Math.tan(fovY / 2);
  return normalize(add(add(f.forward, f.right, x * k * aspect), f.up, y * k));
}

export function hit(f: Frame, d: Vec) {
  const b = dot(f.position, d);
  const c = f.altitude * (2 * radius + f.altitude);
  const disc = b * b - c;
  if (disc < 0 || b >= 0) return null;
  const t = c / (-b + Math.sqrt(disc));
  const p = add(f.position, d, t);
  return {
    lat: Math.asin(Math.max(-1, Math.min(1, p[1] / radius))),
    lon: Math.atan2(p[0], p[2]),
  };
}

export function pixelsPerUnit(view: View, stageHeight: number) {
  return stageHeight / (2 * view.height * Math.tan(fovY / 2));
}

export function wrap(lon: number) {
  return lon - 2 * Math.PI * Math.floor((lon + Math.PI) / (2 * Math.PI));
}
