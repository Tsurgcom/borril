import { slotSeconds, transcripts } from "@/components/chat-transcripts";

export const phoneWidth = 336;
export const phoneHeight = 620;
export const pitchX = 368;
export const pitchY = 652;
export const dotGap = 3;
export const rowCount = 1536;
export const bareRows = rowCount / 6;
export const coastWidth = 0.9;
export const radius = (rowCount * pitchY) / Math.PI;
export const rowAngle = Math.PI / rowCount;
export const tanHalf = Math.tan((22 * Math.PI) / 180);
const maxLatitude = 1.5;
export const period = transcripts.length * slotSeconds;

const cellStep = 32;

export function cellsInRow(row: number) {
  const low = -Math.PI / 2 + row * rowAngle;
  const edge = Math.max(Math.abs(low), Math.abs(low + rowAngle));
  const fit = (2 * Math.PI * radius * Math.cos(edge)) / pitchX;
  return Math.max(cellStep, Math.floor(fit / cellStep) * cellStep);
}

export const isBare = (row: number) => row < bareRows || row > rowCount - 4;

export function hash(row: number, col: number) {
  let h = (Math.imul(row, 0x9e3779b1) ^ Math.imul(col, 0x85ebca77)) >>> 0;
  h = (h ^ (h >>> 15)) >>> 0;
  h = Math.imul(h, 0x2c1b3c6d) >>> 0;
  h = (h ^ (h >>> 12)) >>> 0;
  h = Math.imul(h, 0x297a2d39) >>> 0;
  h = (h ^ (h >>> 15)) >>> 0;
  return (h >>> 8) / 16777216;
}

export type Place = { lat: number; lon: number };
export type Cell = Place & { row: number; col: number };

export function cellCenter(row: number, col: number): Cell {
  return {
    row,
    col,
    lat: -Math.PI / 2 + (row + 0.5) * rowAngle,
    lon: ((col + 0.5) / cellsInRow(row)) * 2 * Math.PI,
  };
}

export function cellAt({ lat, lon }: Place): Cell {
  const row = Math.min(
    rowCount - 1,
    Math.max(0, Math.floor((lat + Math.PI / 2) / rowAngle)),
  );
  const cells = cellsInRow(row);
  const turn = (((lon / (2 * Math.PI)) % 1) + 1) % 1;
  return cellCenter(row, Math.floor(turn * cells) % cells);
}

const firstTranscript = (row: number, col: number) =>
  (3 * col + 5 * row) % transcripts.length;

export function phoneClock(cell: Cell, time: number) {
  const total = time + slotSeconds * hash(cell.row, cell.col);
  const slot = Math.floor(total / slotSeconds);
  const count = transcripts.length;
  const index = (firstTranscript(cell.row, cell.col) + slot) % count;
  return {
    transcript: (index + count) % count,
    seconds: total - slot * slotSeconds,
  };
}

export type Vec = [number, number, number];

export const inner = (a: Vec, b: Vec) =>
  a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
const mix = (a: Vec, ka: number, b: Vec, kb: number): Vec => [
  a[0] * ka + b[0] * kb,
  a[1] * ka + b[1] * kb,
  a[2] * ka + b[2] * kb,
];

export function smooth(from: number, to: number, x: number) {
  const k = Math.min(1, Math.max(0, (x - from) / (to - from)));
  return k * k * (3 - 2 * k);
}

export type View = Place & { height: number };

export const minHeight = 860;

export function globeHeight(share: number) {
  return radius * (1 / Math.sin(Math.atan(tanHalf * share)) - 1);
}

export function readingHeight(stageHeight: number, scale: number) {
  return stageHeight / (2 * scale * tanHalf);
}

export type Frame = {
  view: View;
  position: Vec;
  altitude: number;
  forward: Vec;
  right: Vec;
  up: Vec;
};

export function frame(view: View): Frame {
  const { lat, height } = view;
  const far = height / radius;
  const tilt = 0.8 * smooth(0.008, 0.06, far) * (1 - smooth(0.1, 0.9, far));
  const heading = -0.3 * smooth(0.012, 0.07, far) * (1 - smooth(0.2, 1.4, far));
  const normal: Vec = [0, Math.sin(lat), Math.cos(lat)];
  const north: Vec = [0, Math.cos(lat), -Math.sin(lat)];
  const east: Vec = [1, 0, 0];
  const ahead = mix(north, Math.cos(heading), east, Math.sin(heading));
  const right = mix(east, Math.cos(heading), north, -Math.sin(heading));
  const position = mix(
    normal,
    radius + height * Math.cos(tilt),
    ahead,
    -height * Math.sin(tilt),
  );
  const rise = height * Math.cos(tilt);
  const back = height * Math.sin(tilt);
  const length = Math.hypot(...position);
  return {
    view,
    position,
    altitude:
      (2 * radius * rise + rise * rise + back * back) / (length + radius),
    forward: mix(normal, -Math.cos(tilt), ahead, Math.sin(tilt)),
    right,
    up: mix(ahead, Math.cos(tilt), normal, Math.sin(tilt)),
  };
}

export function fromView({ view }: Frame, { lat, lon }: Place): Vec {
  const across = Math.cos(lat);
  const turn = lon - view.lon;
  return [across * Math.sin(turn), Math.sin(lat), across * Math.cos(turn)];
}

export type Stage = { width: number; height: number };

export function placeAt(
  view: View,
  x: number,
  y: number,
  stage: Stage,
): Place | null {
  const f = frame(view);
  const k = (2 * tanHalf) / stage.height;
  const sideways = mix(f.forward, 1, f.right, (x - stage.width / 2) * k);
  const ray = mix(sideways, 1, f.up, (stage.height / 2 - y) * k);
  const size = Math.hypot(...ray);
  const b = inner(f.position, ray) / size;
  const c = f.altitude * (2 * radius + f.altitude);
  const root = b * b - c;
  if (root < 0 || b >= 0) return null;
  const p = mix(f.position, 1, ray, c / (-b + Math.sqrt(root)) / size);
  return {
    lat: Math.asin(Math.max(-1, Math.min(1, p[1] / radius))),
    lon: view.lon + Math.atan2(p[0], p[2]),
  };
}

export function wrap(lon: number) {
  return lon - 2 * Math.PI * Math.floor((lon + Math.PI) / (2 * Math.PI));
}

export function clampLatitude(lat: number, from = 0) {
  const most = Math.max(maxLatitude, Math.abs(from));
  return Math.max(-most, Math.min(most, lat));
}
