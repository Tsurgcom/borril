import {
  type Fonts,
  type Item,
  type Layout,
  textLine,
  toolLine,
} from "@/components/chat-layout";
import { slotSeconds } from "@/components/chat-transcripts";

const atlasWidth = 2048;
const atlasScale = 2;
const pad = 6;
const maxEvents = 17;
const texels = 4;
const buckets = 256;

export const lookupSeconds = slotSeconds / buckets;
export const lookupUnits = 8;
export const previewScale = 0.5;
export const previewWidth = 168;
export const previewMargin = 16;
export const mapWidth = 512;
export const mapHeight = 256;

type Block = {
  rows: string[];
  font: string;
  line: number;
  width: number;
  x: number;
  y: number;
};

export type Atlas = {
  text: HTMLCanvasElement;
  events: Float32Array;
  eventsWidth: number;
  lookup: Uint8Array;
  lookupWidth: number;
  previews: Uint8Array;
  previewHeight: number;
  count: number;
  placeholder: [number, number, number];
};

function surface(width: number, height: number) {
  const canvas = document.createElement("canvas");
  canvas.width = width;
  canvas.height = height;
  const ctx = canvas.getContext("2d");
  if (!ctx) throw new Error("2d");
  return { canvas, ctx };
}

function drawRows(
  ctx: CanvasRenderingContext2D,
  block: Pick<Block, "rows" | "font" | "line">,
  x: number,
  y: number,
) {
  ctx.font = block.font;
  const metrics = ctx.measureText("Hg");
  const ascent = Math.round(metrics.fontBoundingBoxAscent);
  const descent = Math.round(metrics.fontBoundingBoxDescent);
  const baseline = Math.floor((block.line - ascent - descent) / 2) + ascent;
  for (const [i, row] of block.rows.entries()) {
    ctx.fillText(row, x, y + i * block.line + baseline);
  }
}

function drawPreview(
  ctx: CanvasRenderingContext2D,
  layout: Layout,
  fonts: Fonts,
) {
  for (const item of layout) {
    const tool = item.kind === "tool";
    ctx.fillStyle = item.kind === "user" ? "#f00" : "#0f0";
    if (!tool) {
      ctx.beginPath();
      ctx.roundRect(item.x, item.top, item.width, item.height, 12);
      ctx.fill();
    }
    ctx.fillStyle = tool ? "#0000b0" : "#00f";
    drawRows(
      ctx,
      {
        rows: item.rows,
        font: tool ? fonts.tool : fonts.bubble,
        line: tool ? toolLine : textLine,
      },
      item.x + (tool ? 24 : 13),
      item.top + (tool ? 0 : 9),
    );
    if (tool) {
      ctx.fillStyle = "#c00";
      ctx.fillRect(item.x + 3, item.top + 7, 10, 6);
    }
  }
}

export function buildAtlas(layouts: Layout[], fonts: Fonts): Atlas {
  const { ctx: ruler } = surface(1, 1);
  const blocks: Block[] = [];
  let x = 0;
  let y = 0;
  let shelf = 0;
  const place = (rows: string[], font: string, line: number, width: number) => {
    const w = Math.ceil(width * atlasScale) + pad * 2;
    const h = Math.ceil(rows.length * line * atlasScale) + pad * 2;
    if (x + w > atlasWidth) {
      x = 0;
      y += shelf;
      shelf = 0;
    }
    const block = { rows, font, line, width, x: x + pad, y: y + pad };
    blocks.push(block);
    x += w;
    shelf = Math.max(shelf, h);
    return block;
  };
  const placeInput = (text: string) => {
    ruler.font = fonts.input;
    return place([text], fonts.input, 20, ruler.measureText(text).width);
  };

  const eventsWidth = maxEvents * texels;
  const events = new Float32Array(eventsWidth * layouts.length * 4);
  const kinds: Item["kind"][] = ["user", "tool", "agent"];
  const tallest = Math.max(
    ...layouts.map((layout) =>
      Math.max(...layout.map((i) => i.top + i.height)),
    ),
  );
  const lookupWidth = Math.max(buckets, Math.ceil(tallest / lookupUnits) + 1);
  const lookup = new Uint8Array(lookupWidth * layouts.length * 4);

  for (const [row, layout] of layouts.entries()) {
    for (const [i, item] of layout.entries()) {
      const tool = item.kind === "tool";
      const text = place(
        item.rows,
        tool ? fonts.tool : fonts.bubble,
        tool ? toolLine : textLine,
        item.textWidth,
      );
      const input = item.kind === "user" ? placeInput(item.text) : null;
      events.set(
        [
          kinds.indexOf(item.kind),
          item.start,
          item.shown,
          item.end,
          item.x,
          item.top,
          item.width,
          item.height,
          item.rows.length,
          text.x,
          text.y,
          item.textWidth,
          input?.x ?? 0,
          input?.y ?? 0,
          input?.width ?? 0,
          0,
        ],
        (row * eventsWidth + i * texels) * 4,
      );
    }
    events[(row * eventsWidth + layout.length * texels) * 4 + 1] = 1e6;
    for (let b = 0; b < lookupWidth; b++) {
      const at = (row * lookupWidth + b) * 4;
      const current = layout.findLastIndex(
        (item) => item.start <= b * lookupSeconds,
      );
      const below = layout.findIndex(
        (item) => item.top + item.height + 1 > b * lookupUnits,
      );
      lookup[at] = Math.max(0, current);
      lookup[at + 1] = below < 0 ? layout.length - 1 : below;
      lookup[at + 2] = layout.length;
    }
  }
  const placeholder = placeInput("Write a message");

  const text = surface(atlasWidth, y + shelf);
  text.ctx.fillRect(0, 0, atlasWidth, y + shelf);
  text.ctx.fillStyle = "#fff";
  for (const block of blocks) {
    text.ctx.setTransform(atlasScale, 0, 0, atlasScale, block.x, block.y);
    drawRows(text.ctx, block, 0, 0);
  }

  const previewHeight =
    Math.ceil(((tallest + 2 * previewMargin) * previewScale) / 16) * 16;
  const previews = surface(previewWidth, previewHeight * layouts.length);
  previews.ctx.fillStyle = "#000";
  previews.ctx.fillRect(0, 0, previewWidth, previewHeight * layouts.length);
  previews.ctx.globalCompositeOperation = "lighter";
  for (const [row, layout] of layouts.entries()) {
    previews.ctx.setTransform(
      previewScale,
      0,
      0,
      previewScale,
      0,
      row * previewHeight + previewMargin * previewScale,
    );
    drawPreview(previews.ctx, layout, fonts);
  }

  return {
    text: text.canvas,
    events,
    eventsWidth,
    lookup,
    lookupWidth,
    previews: new Uint8Array(
      previews.ctx.getImageData(
        0,
        0,
        previewWidth,
        previewHeight * layouts.length,
      ).data.buffer,
    ),
    previewHeight,
    count: layouts.length,
    placeholder: [placeholder.x, placeholder.y, placeholder.width],
  };
}

export function buildMap() {
  const map = new Uint8Array(mapWidth * mapHeight);
  const lattice = (x: number, y: number, z: number) => {
    let h = Math.imul(x, 374761393) ^ Math.imul(y, 668265263);
    h = Math.imul(h ^ Math.imul(z, 2147483647) ^ (h >>> 13), 1274126177);
    return ((h ^ (h >>> 16)) >>> 0) / 4294967296;
  };
  const noise = (x: number, y: number, z: number) => {
    const [i, j, k] = [Math.floor(x), Math.floor(y), Math.floor(z)];
    const ease = (t: number) => t * t * (3 - 2 * t);
    const [u, v, w] = [ease(x - i), ease(y - j), ease(z - k)];
    const line = (b: number, c: number) =>
      lattice(i, b, c) * (1 - u) + lattice(i + 1, b, c) * u;
    const near = line(j, k) * (1 - v) + line(j + 1, k) * v;
    const far = line(j, k + 1) * (1 - v) + line(j + 1, k + 1) * v;
    return near * (1 - w) + far * w;
  };
  for (let row = 0; row < mapHeight; row++) {
    const lat = ((row + 0.5) / mapHeight - 0.5) * Math.PI;
    for (let col = 0; col < mapWidth; col++) {
      const lon = ((col + 0.5) / mapWidth) * 2 * Math.PI;
      const x = Math.cos(lat) * Math.sin(lon) + 5;
      const y = Math.sin(lat) + 5;
      const z = Math.cos(lat) * Math.cos(lon) + 5;
      const land =
        noise(x * 2.1, y * 2.1, z * 2.1) * 0.6 +
        noise(x * 4.7, y * 4.7, z * 4.7) * 0.4;
      const ridge = 1 - Math.abs(2 * noise(x * 7, y * 7, z * 7) - 1);
      const towns = noise(x * 23, y * 23, z * 23);
      const base = Math.min(1, Math.max(0, (land - 0.32) / 0.28));
      const value = base * (0.35 + 0.65 * ridge ** 3) * (0.45 + 1.1 * towns);
      map[row * mapWidth + col] = Math.min(255, Math.max(0, value * 255));
    }
  }
  return map;
}
