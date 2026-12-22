import { phoneWidth } from "@/components/chat-camera";
import {
  type Fonts,
  type Item,
  type Layout,
  textLine,
  toolLine,
} from "@/components/chat-layout";
import { orbOf } from "@/components/chat-orb";
import { slotSeconds, transcripts } from "@/components/chat-transcripts";
import type { Work } from "@/components/chat-work";

export const atlasWidth = 2048;
export const textBand = 256;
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

type Block = {
  rows: string[];
  font: string;
  line: number;
  width: number;
  x: number;
  y: number;
};

export type Atlas = {
  text: (top: number) => HTMLCanvasElement;
  textHeight: number;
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
  const ctx = canvas.getContext("2d", { willReadFrequently: true });
  if (!ctx) throw new Error("2d");
  return { canvas, ctx };
}

export function drawRows(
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

export function* buildAtlas(
  layouts: Layout[],
  pills: number[],
  fonts: Fonts,
): Work<Atlas> {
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
    yield;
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
    const agent = transcripts[row].agent;
    ruler.font = fonts.name;
    const wide = ruler.measureText(agent).width;
    const name = place([agent], fonts.name, 20, wide);
    const orb = orbOf(row);
    events.set(
      [
        ...[0, 1e6, 0, 0],
        ...[orb.x, orb.y, orb.depth, orb.ring],
        ...[name.x, name.y, wide, pills[row]],
      ],
      (row * eventsWidth + layout.length * texels) * 4,
    );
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

  const textHeight = y + shelf;
  const text = (top: number) => {
    const { canvas, ctx } = surface(
      atlasWidth,
      Math.min(textBand, textHeight - top),
    );
    ctx.fillRect(0, 0, canvas.width, canvas.height);
    ctx.fillStyle = "#fff";
    for (const block of blocks) {
      const at = block.y - top;
      const tall = block.rows.length * block.line * atlasScale;
      if (at > canvas.height + pad || at + tall < -pad) continue;
      ctx.setTransform(atlasScale, 0, 0, atlasScale, block.x, at);
      drawRows(ctx, block, 0, 0);
    }
    return canvas;
  };

  const previewHeight =
    Math.ceil(((tallest + 2 * previewMargin) * previewScale) / 16) * 16;
  const previewSize = previewWidth * previewHeight * 4;
  const previews = new Uint8Array(previewSize * layouts.length);
  const { ctx } = surface(previewWidth, previewHeight);
  ctx.setTransform(
    ...[previewScale, 0, 0, previewScale],
    ...[0, previewMargin * previewScale],
  );
  for (const [row, layout] of layouts.entries()) {
    ctx.globalCompositeOperation = "source-over";
    ctx.fillStyle = "#000";
    ctx.fillRect(0, -previewMargin, phoneWidth, tallest + 3 * previewMargin);
    ctx.globalCompositeOperation = "lighter";
    drawPreview(ctx, layout, fonts);
    const { data } = ctx.getImageData(0, 0, previewWidth, previewHeight);
    previews.set(data, row * previewSize);
    yield;
  }

  return {
    text,
    textHeight,
    events,
    eventsWidth,
    lookup,
    lookupWidth,
    previews,
    previewHeight,
    count: layouts.length,
    placeholder: [placeholder.x, placeholder.y, placeholder.width],
  };
}
