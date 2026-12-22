import { activity, tintOf, workOf } from "@/components/chat-activity";
import {
  type Cell,
  cellCenter,
  fromView,
  hash,
  inner,
  phoneClock,
  phoneHeight,
  phoneWidth,
  pitchX,
  pitchY,
  radius,
  smooth,
  tanHalf,
  type Vec,
} from "@/components/chat-camera";
import { Crew, type Strip } from "@/components/chat-crew";
import { gather, phonesInView, smallestCell } from "@/components/chat-crowd";
import type { Kit } from "@/components/chat-kit";
import type { Palette } from "@/components/chat-palette";
import {
  borderFade,
  fit,
  markOn,
  type Scene,
  sizeOf,
} from "@/components/chat-scene";
import { drawPhone, ink } from "@/components/chat-sketch-phone";
import { makeSprites } from "@/components/chat-sprites";
import { largestCell, moments, type Pixels } from "@/components/chat-surface";
import { Tiles } from "@/components/chat-tiles";
import { slotSeconds } from "@/components/chat-transcripts";
import { finish, type Work } from "@/components/chat-work";

const readable = 170;
const border = 80;

const clamp = (x: number) => Math.min(1, Math.max(0, x));

function swell(share: number) {
  const k = share - 1;
  return share >= 1 ? 1 : 0.6 + 0.4 * (1 + 2.7 * k ** 3 + 1.7 * k * k);
}

const same = (a: Cell, b: Cell) => a.row === b.row && a.col === b.col;

export type SketchEvents = { failed: () => void; changed: () => void };

export class Sketch {
  readonly power = 19;
  load = 25;
  busy = false;
  private tiles = new Tiles();
  private images: HTMLCanvasElement[] = [];
  private faces: Pixels[][] = [];
  private work: Float32Array;
  private crew: Crew | null = null;
  private stopped = false;

  constructor(
    private readonly ctx: CanvasRenderingContext2D,
    private readonly kit: Kit,
    private palette: Palette,
    private readonly events: SketchEvents,
  ) {
    this.work = workOf(kit.layouts);
  }

  *prepare(): Work<void> {
    const { kit, palette } = this;
    const { images, faces } = yield* makeSprites(kit, palette);
    this.images = images;
    this.faces = faces;
    this.crew ??= new Crew(this.events.failed);
    this.supply();
  }

  private supply() {
    const { crew, kit, faces, work, palette } = this;
    crew?.supply({ mask: kit.land.mask, faces, work, palette });
  }

  setPalette(palette: Palette) {
    this.palette = palette;
    this.supply();
    const wanted = () => !this.stopped && palette === this.palette;
    finish(this.prepare(), wanted).then(this.events.changed);
  }

  dispose() {
    this.stopped = true;
    this.crew?.stop();
  }

  private card(inset = 0) {
    const { ctx } = this;
    const width = phoneWidth - 2 * inset;
    const height = phoneHeight - 2 * inset;
    ctx.beginPath();
    ctx.roundRect(inset, inset, width, height, Math.max(0, 32 - inset));
  }

  private fade({ stage, scale }: Scene, strength: number) {
    if (strength <= 0) return;
    const { ctx, palette } = this;
    const { width, height } = stage;
    ctx.setTransform(scale, 0, 0, scale, 0, 0);
    for (const [from, to] of [
      [0, border],
      [height, height - border],
    ]) {
      const veil = ctx.createLinearGradient(0, from, 0, to);
      for (let i = 0; i <= 8; i++) {
        const alpha = strength * (1 - smooth(0, 1, i / 8));
        veil.addColorStop(i / 8, ink(palette.bg, alpha));
      }
      ctx.fillStyle = veil;
      ctx.fillRect(0, Math.min(from, to), width, border);
    }
  }

  private phone(scene: Scene, cell: Cell) {
    const { ctx, palette } = this;
    const { frame, stage, middle, scale, front, time } = scene;
    const { position, forward, right, up } = frame;
    const n = fromView(frame, cell);
    const ring = Math.cos(cell.lat);
    const east: Vec = [n[2] / ring, 0, -n[0] / ring];
    const south: Vec = [-n[1] * east[2], -ring, n[1] * east[0]];
    const way: Vec = [
      n[0] * radius - position[0],
      n[1] * radius - position[1],
      n[2] * radius - position[2],
    ];
    const depth = inner(way, forward);
    if (depth <= 0 || inner(way, n) > -0.02 * Math.hypot(...way)) {
      return false;
    }
    const unit = (depth * 2 * tanHalf) / stage.height;
    const x = inner(way, right) / depth;
    const y = inner(way, up) / depth;
    const project = (by: Vec) => {
      const ahead = inner(by, forward);
      return [
        (inner(by, right) - x * ahead) / unit,
        (y * ahead - inner(by, up)) / unit,
      ];
    };
    const [acrossX, acrossY] = project(east);
    const [downX, downY] = project(south);
    const wide = pitchX * Math.hypot(acrossX, acrossY);
    const home = same(cell, scene.home);
    if (wide < largestCell && !home) return false;

    const size = Math.min(wide, pitchY * Math.hypot(downX, downY));
    const from = fromView(frame, scene.home);
    const away =
      Math.hypot(n[0] - from[0], n[1] - from[1], n[2] - from[2]) * radius;
    const reached = (front - away) / (0.3 * front);
    const order = hash(cell.row, cell.col);
    const ready = home ? 1 : clamp(reached - order);
    const shown = smooth(smallestCell, 12, size) * ready;
    if (shown <= 0) return false;
    const strength = shown * Math.max(clamp(reached), shown);
    const grown = (home ? scene.pop : swell(ready)) * scale;
    const dim = same(cell, scene.focus) ? 0 : scene.dim * smooth(40, 200, wide);

    ctx.setTransform(
      acrossX * grown,
      acrossY * grown,
      downX * grown,
      downY * grown,
      (middle.x + (x * depth) / unit) * scale,
      (middle.y - (y * depth) / unit) * scale,
    );
    ctx.translate(-phoneWidth / 2, -phoneHeight / 2);
    const { transcript, seconds } = phoneClock(cell, time);
    const at = cell.lat / Math.PI + 0.5;
    let veil = dim;
    if (wide >= readable) {
      drawPhone(ctx, palette, this.kit, transcript, seconds);
      veil = 1 - strength * (1 - dim);
    } else {
      const moment = Math.floor((seconds / slotSeconds) * moments);
      const image = this.images[transcript * moments + moment];
      ctx.globalAlpha = strength;
      ctx.imageSmoothingQuality = "medium";
      ctx.drawImage(image, 0, 0, phoneWidth, phoneHeight);
      const lit = activity(cell.lon / (2 * Math.PI), at, time);
      const share = seconds / slotSeconds;
      const tint = tintOf(this.work, transcript, share, lit, wide);
      if (tint > 0.004) {
        this.card();
        ctx.fillStyle = ink(palette.primary, tint);
        ctx.fill();
      }
      ctx.globalAlpha = 1;
    }
    const marked = home ? 1 - smooth(110, 220, wide) : 0;
    if (marked > 0) {
      const thick = 1 + marked * Math.max(0, (2 * pitchX) / wide - 1);
      this.card(thick / 2);
      ctx.strokeStyle = ink(palette.primary);
      ctx.lineWidth = thick;
      ctx.stroke();
    }
    if (veil > 0.004) {
      this.card();
      ctx.fillStyle = ink(palette.bg, veil);
      ctx.fill();
    }
    return true;
  }

  private special(scene: Scene, cell: Cell, fade: number) {
    if (!this.phone(scene, cell) || fade <= 0) return;
    const { ctx } = this;
    ctx.save();
    this.card();
    ctx.clip();
    this.fade(scene, fade);
    ctx.restore();
  }

  async draw(scene: Scene) {
    const { tiles, crew } = this;
    if (this.busy || !crew) return;
    tiles.lay(scene);
    if (tiles.edge.count + tiles.dotted.count + tiles.plain.count === 0) {
      this.compose(scene, []);
      return;
    }
    const { frame, stage, middle, front, home, time, scale } = scene;
    const look = { frame, stage, middle, front, home, time, scale };
    const { width, height } = sizeOf(scene);
    this.busy = true;
    const { strips, ms } = await crew.paint(look, tiles, width, height);
    this.busy = false;
    if (this.stopped) return;
    const load = ms / scale ** 2;
    this.load += (load - this.load) * (load > this.load ? 0.4 : 0.2);
    this.compose(scene, strips);
  }

  private compose(scene: Scene, strips: Strip[]) {
    const { ctx, palette } = this;
    const { scale, front, home, focus, dim } = scene;
    fit(ctx.canvas, scene);
    ctx.setTransform(1, 0, 0, 1, 0, 0);
    ctx.clearRect(0, 0, ctx.canvas.width, ctx.canvas.height);
    for (const { image, top } of strips) ctx.putImageData(image, 0, top);

    if (phonesInView(scene)) {
      gather(scene, this.kit.land, (spots, nearest) => {
        if (pitchX / nearest < largestCell) return;
        for (const spot of spots) {
          const cell = cellCenter(spot & 0xffff, spot >>> 16);
          if (!same(cell, home) && !same(cell, focus)) this.phone(scene, cell);
        }
      });
    }
    const fade = borderFade(scene);
    this.fade(scene, fade);
    const near = clamp((front - phoneHeight / 2) / (0.3 * front));
    this.special(scene, home, fade * near);
    if (!same(home, focus)) {
      this.special(scene, focus, fade * (1 - smooth(0, 0.6, dim)));
    }

    const mark = markOn(scene);
    if (mark.shown > 0) {
      ctx.setTransform(scale, 0, 0, scale, 0, 0);
      ctx.globalAlpha = mark.shown;
      for (const [size, tone] of [
        [8, palette.bg],
        [5, palette.primary],
      ] as const) {
        ctx.beginPath();
        ctx.arc(mark.x, mark.y, size, 0, 2 * Math.PI);
        ctx.fillStyle = ink(tone);
        ctx.fill();
      }
      ctx.globalAlpha = 1;
    }
  }
}
