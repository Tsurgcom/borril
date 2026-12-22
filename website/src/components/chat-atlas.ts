import { timelines } from "@/components/chat-transcripts";

export const atlasScale = 2;
export const lineHeight = 15 * 1.375;
export const textMax = 0.85 * 302 - 26;
export const eventTexels = 4;
export const maxEvents = 10;

const atlasWidth = 2048;
const pad = 6;

export type Atlas = {
  pixels: Uint8Array;
  width: number;
  height: number;
  data: Float32Array;
  dataWidth: number;
  dataHeight: number;
  placeholder: [number, number, number];
};

type Block = { lines: string[]; font: string; lh: number; width: number };

function wrap(ctx: CanvasRenderingContext2D, text: string, max: number) {
  const words = text.split(" ");
  const lines: string[] = [];
  let line = "";
  for (const word of words) {
    const next = line ? `${line} ${word}` : word;
    if (line && ctx.measureText(next).width > max) {
      lines.push(line);
      line = word;
    } else {
      line = next;
    }
  }
  if (line) lines.push(line);
  return lines;
}

export function buildAtlas(sans: string, mono: string): Atlas {
  const measure = document.createElement("canvas").getContext("2d");
  if (!measure) throw new Error("2d");
  const bubbleFont = `15px ${sans}`;
  const toolFont = `13px ${mono}`;
  const inputFont = `14px ${sans}`;
  const width = (font: string, text: string) => {
    measure.font = font;
    return measure.measureText(text).width;
  };
  const blocks: Block[] = [];
  const place: [number, number][] = [];
  let x = 0;
  let y = 0;
  let shelf = 0;
  const add = (block: Block) => {
    const w = Math.ceil(block.width * atlasScale) + pad * 2;
    const h = Math.ceil(block.lines.length * block.lh * atlasScale) + pad * 2;
    if (x + w > atlasWidth) {
      x = 0;
      y += shelf;
      shelf = 0;
    }
    place.push([x + pad, y + pad]);
    blocks.push(block);
    x += w;
    shelf = Math.max(shelf, h);
    return blocks.length - 1;
  };

  const dataWidth = 1 + maxEvents * eventTexels;
  const data = new Float32Array(dataWidth * timelines.length * 4);
  const records: { index: number; input: number; texel: number }[] = [];

  timelines.forEach((timeline, row) => {
    const base = row * dataWidth * 4;
    const events = timeline.events.slice(0, maxEvents);
    data.set([events.length, timeline.fadeAt, 0, 0], base);
    let top = 0;
    events.forEach((event, i) => {
      const at = base + (1 + i * eventTexels) * 4;
      const kind = event.kind === "user" ? 0 : event.kind === "tool" ? 1 : 2;
      let block: Block;
      let x0: number;
      let w: number;
      let h: number;
      if (kind === 1) {
        block = {
          lines: [event.text],
          font: toolFont,
          lh: 20,
          width: width(toolFont, event.text),
        };
        x0 = 21;
        w = 24 + block.width;
        h = 20;
      } else {
        measure.font = bubbleFont;
        const lines = wrap(measure, event.text, textMax);
        const tw = Math.max(
          ...lines.map((line) => measure.measureText(line).width),
        );
        block = { lines, font: bubbleFont, lh: lineHeight, width: tw };
        w = Math.ceil(tw) + 26;
        h = lines.length * lineHeight + 18;
        x0 = kind === 0 ? 319 - w : 17;
      }
      const index = add(block);
      let input = -1;
      if (kind === 0) {
        input = add({
          lines: [event.text],
          font: inputFont,
          lh: 20,
          width: width(inputFont, event.text),
        });
      }
      data.set([kind, event.start, event.shown, event.end], at);
      data.set([x0, top, w, h], at + 4);
      data.set([block.lines.length, 0, 0, block.width], at + 8);
      records.push({ index, input, texel: at });
      top += h + 16;
    });
  });
  const placeholderIndex = add({
    lines: ["Write a message"],
    font: inputFont,
    lh: 20,
    width: width(inputFont, "Write a message"),
  });
  const height = y + shelf;

  const canvas = document.createElement("canvas");
  canvas.width = atlasWidth;
  canvas.height = height;
  const ctx = canvas.getContext("2d", { willReadFrequently: true });
  if (!ctx) throw new Error("2d");
  ctx.fillStyle = "#fff";
  blocks.forEach((block, i) => {
    const [bx, by] = place[i] ?? [0, 0];
    ctx.font = block.font;
    const m = ctx.measureText("Hg");
    const ascent = m.fontBoundingBoxAscent;
    const descent = m.fontBoundingBoxDescent;
    const half = (block.lh - ascent - descent) / 2;
    ctx.save();
    ctx.translate(bx, by);
    ctx.scale(atlasScale, atlasScale);
    block.lines.forEach((line, n) => {
      ctx.fillText(line, 0, n * block.lh + half + ascent);
    });
    ctx.restore();
  });
  const rgba = ctx.getImageData(0, 0, atlasWidth, height).data;
  const pixels = new Uint8Array(atlasWidth * height);
  for (let i = 0; i < pixels.length; i++) pixels[i] = rgba[i * 4 + 3] ?? 0;

  for (const { index, input, texel } of records) {
    const [ax, ay] = place[index] ?? [0, 0];
    data[texel + 9] = ax;
    data[texel + 10] = ay;
    if (input >= 0) {
      const [ix, iy] = place[input] ?? [0, 0];
      data.set([ix, iy, blocks[input]?.width ?? 0, 0], texel + 12);
    }
  }
  const [px, py] = place[placeholderIndex] ?? [0, 0];
  return {
    pixels,
    width: atlasWidth,
    height,
    data,
    dataWidth,
    dataHeight: timelines.length,
    placeholder: [px, py, blocks[placeholderIndex]?.width ?? 0],
  };
}
