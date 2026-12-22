import { activity, tintOf } from "@/components/chat-activity";
import {
  bareRows,
  cellsInRow,
  coastWidth,
  fromView,
  dotGap as gap,
  hash,
  period,
  phoneHeight,
  phoneWidth,
  pitchX,
  pitchY,
  radius,
  rowCount,
  smooth,
  tanHalf,
  type Vec,
} from "@/components/chat-camera";
import { type Shot, smallestCell } from "@/components/chat-crowd";
import type { Palette } from "@/components/chat-palette";
import { landHeight, landWidth, rowsOf } from "@/components/chat-rows";
import { steps, tile } from "@/components/chat-tiles";
import { slotSeconds, transcripts } from "@/components/chat-transcripts";

const turn = 2 * Math.PI;
const around = turn * radius;
const [U, V, RIM, DEEP, REACHED, LIT, COS, INSIDE] = [0, 1, 2, 3, 4, 5, 6, 7];
const [EAST_X, SOUTH_X, EAST_Y, SOUTH_Y, WIDE, TALL, COARSE] = [
  8, 9, 10, 11, 12, 13, 14,
];
const fields = 15;
const mostPieces = 6;
const livelyCols = 256;
const livelyRows = 128;

export const largestCell = 40;
export const moments = 5;
export const finest = 4;

export type Pixels = { width: number; height: number; data: Uint8ClampedArray };

export type Supplies = {
  mask: Uint8Array;
  faces: Pixels[][];
  work: Float32Array;
  palette: Palette;
};

export type Job = {
  look: Look;
  edge: Uint32Array;
  inside: Uint32Array;
  width: number;
  top: number;
  bottom: number;
  buffer: ArrayBuffer | null;
};

type Box = {
  left: number;
  top: number;
  size: number;
  firstX: number;
  lastX: number;
  firstY: number;
  lastY: number;
};

const clamp = (x: number) => Math.min(1, Math.max(0, x));

export type Look = Shot & { time: number; scale: number };

export class Surface {
  private data = new Uint8ClampedArray(0);
  private width = 1;
  private top = 0;
  private bottom = 1;
  private mask: Uint8Array;
  private faces: Pixels[][];
  private work: Float32Array;
  private ink = new Float64Array(3);
  private row: ReturnType<typeof rowsOf>;
  private grid = new Float64Array((mostPieces + 1) ** 2 * fields);
  private one = new Float64Array(fields);
  private from = new Float64Array(LIT + 1);
  private slope = new Float64Array(LIT + 1);
  private lively = new Float32Array(livelyCols * livelyRows);
  private stirred = Number.NEGATIVE_INFINITY;
  private stirring = 0;
  private crowds: (Float32Array | undefined)[] = [];
  private colors = new Float64Array(15);
  private home: Vec = [0, 0, 1];
  private cellWide = 0;
  private cellTall = 0;
  private stepX = 1;
  private stepY = 1;
  private fineX = 0;
  private fineY = 0;
  private cos = 1;
  private facing = 1;
  private east = [0, 0, 0, 0];

  constructor({ mask, faces, work, palette }: Supplies) {
    const { bg, sea, coast, primary, line } = palette;
    this.mask = mask;
    this.faces = faces;
    this.work = work;
    this.row = rowsOf(mask);
    this.colors.set([...bg, ...sea, ...coast, ...primary, ...line]);
  }

  private stir(time: number) {
    const { lively } = this;
    const all = Math.abs(time - this.stirred) > 1;
    this.stirred = time;
    for (let i = 0; i < (all ? livelyRows : 8); i++) {
      const row = this.stirring;
      this.stirring = (row + 1) % livelyRows;
      const v = (row + 0.5) / livelyRows;
      for (let col = 0; col < livelyCols; col++) {
        const u = (col + 0.5) / livelyCols;
        lively[row * livelyCols + col] = activity(u, v, time);
      }
    }
  }

  private crowd(row: number) {
    const known = this.crowds[row];
    if (known) return known;
    const made = new Float32Array(cellsInRow(row)).fill(-1);
    for (const spot of this.row(row).spots) {
      made[spot >>> 16] = hash(row, spot >>> 16);
    }
    this.crowds[row] = made;
    return made;
  }

  private find(
    { frame, stage, middle, front }: Look,
    x: number,
    y: number,
    into: Float64Array,
    at: number,
  ) {
    const { position, altitude, forward, right, up, view } = frame;
    const k = (2 * tanHalf) / stage.height;
    const across = (x - middle.x) * k;
    const above = (middle.y - y) * k;
    let dx = forward[0] + right[0] * across + up[0] * above;
    let dy = forward[1] + right[1] * across + up[1] * above;
    let dz = forward[2] + right[2] * across + up[2] * above;
    const stretch = Math.sqrt(dx * dx + dy * dy + dz * dz);
    dx /= stretch;
    dy /= stretch;
    dz /= stretch;
    const b = position[0] * dx + position[1] * dy + position[2] * dz;
    const c = altitude * (2 * radius + altitude);
    const gone = b * b - c;
    into[at + INSIDE] =
      b < 0 ? (gone * stretch) / (2 * radius * k * Math.max(-b, 1)) : -1e9;
    const t = c / Math.max(Math.sqrt(Math.max(gone, 0)) - b, 1e-3);
    let nx = position[0] + dx * t;
    let ny = position[1] + dy * t;
    let nz = position[2] + dz * t;
    const long = Math.sqrt(nx * nx + ny * ny + nz * nz);
    nx /= long;
    ny /= long;
    nz /= long;
    const cos = Math.min(1, Math.max(0.02, -(dx * nx + dy * ny + dz * nz)));
    const ring = Math.max(1e-4, Math.sqrt(nx * nx + nz * nz));
    const u = Math.atan2(nx, nz) / turn + view.lon / turn;
    const v = Math.asin(Math.max(-1, Math.min(1, ny))) / Math.PI + 0.5;
    const reach = (k * t) / stretch;
    for (let axis = 0; axis < 2; axis++) {
      const way = axis ? up : right;
      const length = axis ? -reach : reach;
      const slide = ((way[0] * nx + way[1] * ny + way[2] * nz) * length) / cos;
      const sx = way[0] * length + dx * slide;
      const sy = way[1] * length + dy * slide;
      const sz = way[2] * length + dz * slide;
      into[at + EAST_X + axis * 2] = (sx * nz - sz * nx) / ring;
      into[at + SOUTH_X + axis * 2] =
        (sx * ny * nx + sz * ny * nz) / ring - sy * ring;
    }
    const wide = Math.hypot(into[at + EAST_X], into[at + EAST_Y]);
    const tall = Math.hypot(into[at + SOUTH_X], into[at + SOUTH_Y]);
    const { home } = this;
    const away =
      Math.sqrt(
        (nx - home[0]) ** 2 + (ny - home[1]) ** 2 + (nz - home[2]) ** 2,
      ) * radius;
    into[at + U] = u;
    into[at + V] = v;
    into[at + RIM] = (1 - cos) ** 1.6;
    into[at + DEEP] = 1 - smooth(14, 90, pitchX / wide);
    into[at + REACHED] = (front - away) / (0.3 * front);
    const col = Math.floor((u - Math.floor(u)) * livelyCols);
    const row = Math.min(livelyRows - 1, Math.floor(v * livelyRows));
    into[at + LIT] = this.lively[row * livelyCols + col];
    into[at + COS] = cos;
    into[at + WIDE] = wide;
    into[at + TALL] = tall;
    into[at + COARSE] = Math.max(
      (wide / (around * Math.max(ring, 0.35))) * landWidth,
      (tall / (radius * Math.PI)) * landHeight,
    );
  }

  private measure(from: Float64Array, at: number) {
    const { east } = this;
    const v = from[at + V];
    const row = Math.min(rowCount - 1, Math.max(0, Math.floor(v * rowCount)));
    const arc = around / this.crowd(row).length;
    const cos = Math.cos((v - 0.5) * Math.PI);
    const wide = from[at + WIDE];
    const tall = from[at + TALL];
    this.cos = cos;
    this.facing = smooth(0.03, 0.09, from[at + COS]);
    this.cellWide = (arc * cos) / wide;
    this.cellTall = pitchY / tall;
    const levelX = Math.min(4.99, Math.max(0, Math.log2((gap * wide) / arc)));
    const levelY = Math.min(
      4.99,
      Math.max(0, Math.log2((gap * tall) / pitchY)),
    );
    this.stepX = 1 << levelX;
    this.stepY = 1 << levelY;
    this.fineX = levelX % 1;
    this.fineY = levelY % 1;
    for (let i = 0; i < 4; i++) east[i] = from[at + EAST_X + i];
  }

  private dot(
    u: number,
    v: number,
    reached: number,
    bright: number,
    { time, scale }: Look,
  ) {
    const { stepX, stepY, east } = this;
    const rowAt = v * rowCount - 0.5;
    const j = Math.max(0, Math.floor(rowAt / stepY + 0.5));
    const crowd = this.crowd(Math.min(j * stepY, rowCount - 1));
    const cells = crowd.length;
    const colAt = u * cells - 0.5;
    const k = Math.floor(colAt / stepX + 0.5);
    const h = crowd[(k * stepX) % cells];
    if (h < 0) return 0;
    const offX = ((colAt - k * stepX) * around) / cells;
    const offY = -(rowAt - j * stepY) * pitchY;
    const [eastX, southX, eastY, southY] = east;
    const size = Math.abs(eastX * southY - southX * eastY) + 1e-6;
    const x = (offX * southY - offY * eastY) / size;
    const y = (offY * eastX - offX * southX) / size;
    const flat = x * x + y * y;
    if (flat > 9) return 0;
    const g = (h * 7919) % 1;
    const beat = (time * turn * Math.floor(24 + 90 * g)) / period;
    const pulse = 0.5 + 0.5 * Math.sin(beat + h * 40);
    const on = smooth(h * 0.95, h * 0.95 + 0.22, bright);
    const glow = on * (0.35 + 0.65 * pulse) * (0.5 + 0.5 * g);
    const keepX = k & 1 ? 1 - this.fineX : 1;
    const keepY = j & 1 ? 1 - this.fineY : 1;
    const r =
      gap *
      scale *
      (0.17 + 0.28 * glow) *
      Math.sqrt(keepX * keepY) *
      clamp(reached - h);
    const edge = clamp(r - Math.sqrt(flat) * scale + 0.5);
    return edge * Math.min(1, r) * (0.4 + 0.6 * glow);
  }

  private phone(
    u: number,
    v: number,
    lit: number,
    reached: number,
    look: Look,
  ) {
    const { cellWide, cellTall, colors, ink } = this;
    const rowAt = v * rowCount;
    const row = Math.min(rowCount - 1, Math.floor(rowAt));
    const crowd = this.crowd(row);
    const colAt = u * crowd.length;
    const col = Math.floor(colAt);
    const h = crowd[col];
    if (h < 0 || reached <= h) return 0;
    const wide = (around / crowd.length) * this.cos;
    const x = (colAt - col - 0.5) * wide;
    const y = (row + 0.5 - rowAt) * pitchY;
    const footX = wide / (cellWide * look.scale);
    const footY = pitchY / (cellTall * look.scale);
    const outX = Math.abs(x) - phoneWidth / 2;
    const outY = Math.abs(y) - phoneHeight / 2;
    let body = clamp(0.5 - outX / footX) * clamp(0.5 - outY / footY);
    if (body <= 0) return 0;
    if (outX > -32 && outY > -32) {
      const corner = Math.sqrt((outX + 32) ** 2 + (outY + 32) ** 2) - 32;
      body = Math.min(body, clamp(0.5 - corner / Math.max(footX, footY)));
    }

    const clock = look.time / slotSeconds + h;
    const slot = Math.floor(clock);
    const share = clock - slot;
    const chat = (3 * col + 5 * row + slot) % transcripts.length;
    const levels = this.faces[chat * moments + Math.floor(share * moments)];
    const foot = Math.max(footX, footY) / finest;
    const level = foot < 1.3 ? 0 : foot < 2.6 ? 1 : foot < 5.2 ? 2 : 3;
    const { width, height, data } = levels[level];
    const units = finest << level;
    const faceX = (x + phoneWidth / 2) / units - 0.5;
    const faceY = (y + phoneHeight / 2) / units - 0.5;
    const left = Math.min(width - 2, Math.max(0, Math.floor(faceX)));
    const top = Math.min(height - 2, Math.max(0, Math.floor(faceY)));
    const fx = clamp(faceX - left);
    const fy = clamp(faceY - top);
    const at = (top * width + left) * 4;
    const under = at + width * 4;
    const tint = tintOf(this.work, chat, share, lit, cellWide);
    for (let i = 0; i < 3; i++) {
      const upper = data[at + i] + (data[at + 4 + i] - data[at + i]) * fx;
      const lower =
        data[under + i] + (data[under + 4 + i] - data[under + i]) * fx;
      const face = (upper + (lower - upper) * fy) / 255;
      ink[i] = face + (colors[9 + i] - face) * tint;
    }
    const size = Math.min(cellWide, cellTall);
    return body * smooth(smallestCell, 12, size) * clamp(reached - h);
  }

  private shade(
    index: number,
    long: number,
    v: number,
    rim: number,
    deep: number,
    reached: number,
    lit: number,
    coarse: number,
    alpha: number,
    look: Look,
  ) {
    if (reached <= 0) return;
    const { mask, colors, data } = this;
    const u = long - Math.floor(long);
    const x = u * landWidth - 0.5;
    const y = Math.min(landHeight - 1.001, Math.max(0, v * landHeight - 0.5));
    const left = Math.floor(x);
    const top = Math.floor(y);
    const fx = x - left;
    const line = top * landWidth;
    const a = line + (left & (landWidth - 1));
    const b = line + ((left + 1) & (landWidth - 1));
    const upper = mask[a] + (mask[b] - mask[a]) * fx;
    const under =
      mask[a + landWidth] + (mask[b + landWidth] - mask[a + landWidth]) * fx;
    const land = (upper + (under - upper) * (y - top)) / 255;
    const sharp = Math.min(coarse, 1);
    const thick = Math.min(coastWidth * look.scale, 0.5 / sharp);
    const off = Math.abs(land - 0.5) / sharp;
    const coast =
      off < thick ? deep * (1 - smooth(0.4 * thick, thick, off)) : 0;
    const sea = (0.45 + 0.55 * rim) * (deep - coast);
    const none = 1 - sea - coast;
    let red = colors[0] * none + colors[3] * sea + colors[6] * coast;
    let green = colors[1] * none + colors[4] * sea + colors[7] * coast;
    let blue = colors[2] * none + colors[5] * sea + colors[8] * coast;

    const size = Math.min(this.cellWide, this.cellTall);
    if (size > smallestCell && this.cellWide < largestCell * 1.25) {
      const shown = this.phone(u, v, lit, reached, look);
      if (shown > 0) {
        const { ink } = this;
        red += (ink[0] - red) * shown;
        green += (ink[1] - green) * shown;
        blue += (ink[2] - blue) * shown;
      }
    }
    if (land > 0 && size < 18 && v * rowCount > bareRows) {
      const bright = Math.min(1, lit + 0.3 * rim * rim);
      const drawn = this.dot(u, v, reached, bright, look);
      const flat = size < smallestCell ? 0.1 + lit * 0.4 : 0;
      const { facing } = this;
      const share =
        (flat * (1 - facing) + drawn * facing) * (1 - smooth(9, 18, size));
      red += (colors[9] - red) * share;
      green += (colors[10] - green) * share;
      blue += (colors[11] - blue) * share;
    }
    const at = index * 4;
    data[at] = red * 255;
    data[at + 1] = green * 255;
    data[at + 2] = blue * 255;
    data[at + 3] = alpha * Math.min(reached, 1) * 255;
  }

  private exact(look: Look, { firstX, lastX, firstY, lastY }: Box) {
    const { scale } = look;
    const { one, colors, data } = this;
    for (let y = firstY; y < lastY; y++) {
      const line = (y - this.top) * this.width;
      for (let x = firstX; x < lastX; x++) {
        this.find(look, (x + 0.5) / scale, (y + 0.5) / scale, one, 0);
        const inside = one[INSIDE] * scale;
        if (inside <= -0.5) continue;
        this.measure(one, 0);
        this.shade(
          line + x,
          one[U],
          one[V],
          one[RIM],
          one[DEEP],
          one[REACHED],
          one[LIT],
          one[COARSE] / scale,
          clamp(0.5 + inside),
          look,
        );
        const limb = clamp(1.6 * scale - inside) * one[DEEP];
        for (let i = 0; i < 3; i++) {
          const at = (line + x) * 4 + i;
          data[at] += (colors[12 + i] * 255 - data[at]) * limb;
        }
      }
    }
  }

  private patch(look: Look, box: Box, a: number, below: number) {
    const { grid, from, slope } = this;
    const { scale } = look;
    const [b, c, d] = [a + fields, below, below + fields];
    const span = box.size * scale;
    this.measure(grid, a);
    const coarse = grid[a + COARSE] / scale;
    const start = (box.firstX + 0.5) / span - box.left / box.size;
    for (let y = box.firstY; y < box.lastY; y++) {
      const line = (y - this.top) * this.width;
      const fy = (y + 0.5) / span - box.top / box.size;
      for (let i = 0; i <= LIT; i++) {
        const west = grid[a + i] + (grid[c + i] - grid[a + i]) * fy;
        const east = grid[b + i] + (grid[d + i] - grid[b + i]) * fy;
        from[i] = west;
        slope[i] = east - west;
      }
      for (let x = box.firstX; x < box.lastX; x++) {
        const fx = start + (x - box.firstX) / span;
        this.shade(
          line + x,
          from[U] + slope[U] * fx,
          from[V] + slope[V] * fx,
          from[RIM] + slope[RIM] * fx,
          from[DEEP] + slope[DEEP] * fx,
          from[REACHED] + slope[REACHED] * fx,
          from[LIT] + slope[LIT] * fx,
          coarse,
          1,
          look,
        );
      }
    }
  }

  private kind(a: number, below: number, size: number) {
    const { grid } = this;
    let [west, east] = [1e9, -1e9];
    let [least, most] = [1e9, -1e9];
    for (const at of [a, a + fields, below, below + fields]) {
      least = Math.min(least, grid[at + INSIDE]);
      most = Math.max(most, grid[at + INSIDE]);
      west = Math.min(west, grid[at + U]);
      east = Math.max(east, grid[at + U]);
    }
    if (most < -size) return "outside";
    return least < 2 || east - west > 0.1 ? "exact" : "smooth";
  }

  private cover(look: Look, spot: number, pieces: number, careful: boolean) {
    const { width, bottom } = this;
    const { scale } = look;
    const size = tile / pieces;
    const line = (pieces + 1) * fields;
    const [across, down] = [(spot & 0xffff) * tile, (spot >>> 16) * tile];
    for (let row = 0; row <= pieces; row++) {
      for (let col = 0; col <= pieces; col++) {
        const at = row * line + col * fields;
        this.find(look, across + col * size, down + row * size, this.grid, at);
      }
    }
    for (let row = 0; row < pieces; row++) {
      for (let col = 0; col < pieces; col++) {
        const left = across + col * size;
        const top = down + row * size;
        const box = {
          left,
          top,
          size,
          firstX: Math.ceil(left * scale - 0.5),
          lastX: Math.min(width, Math.ceil((left + size) * scale - 0.5)),
          firstY: Math.ceil(top * scale - 0.5),
          lastY: Math.min(bottom, Math.ceil((top + size) * scale - 0.5)),
        };
        const a = row * line + col * fields;
        const kind = careful ? this.kind(a, a + line, size) : "smooth";
        if (kind === "exact") this.exact(look, box);
        if (kind === "smooth") this.patch(look, box, a, a + line);
      }
    }
  }

  paint({ look, edge, inside, width, top, bottom, buffer }: Job) {
    const size = width * (bottom - top) * 4;
    const known = buffer?.byteLength === size ? buffer : null;
    this.data = new Uint8ClampedArray(known ?? new ArrayBuffer(size));
    if (known) this.data.fill(0);
    this.width = width;
    this.top = top;
    this.bottom = bottom;
    this.home = fromView(look.frame, look.home);
    this.stir(look.time);
    const fitting = Math.round((tile * look.scale) / 6);
    const pieces = Math.min(mostPieces, Math.max(steps, fitting));
    for (const spot of edge) this.cover(look, spot, pieces, true);
    for (const spot of inside) this.cover(look, spot, steps, false);
    return this.data;
  }
}
