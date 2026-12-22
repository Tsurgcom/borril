import { phoneHeight, phoneWidth } from "@/components/chat-camera";
import type { Palette } from "@/components/chat-palette";
import { drawPhone, ink, type Written } from "@/components/chat-sketch-phone";
import { finest, moments, type Pixels } from "@/components/chat-surface";
import { slotSeconds, transcripts } from "@/components/chat-transcripts";
import type { Work } from "@/components/chat-work";

const levels = 4;

export type Sprites = { images: HTMLCanvasElement[]; faces: Pixels[][] };

function sheet(scale: number, often: boolean) {
  const canvas = document.createElement("canvas");
  canvas.width = Math.ceil(phoneWidth * scale);
  canvas.height = Math.ceil(phoneHeight * scale);
  const ctx = canvas.getContext("2d", { willReadFrequently: often });
  if (!ctx) throw new Error("2d");
  ctx.imageSmoothingQuality = "high";
  return { canvas, ctx };
}

function shrink(image: HTMLCanvasElement, palette: Palette) {
  const face: Pixels[] = [];
  let from = image;
  for (let level = 0; level < levels; level++) {
    const units = finest << level;
    const { canvas, ctx } = sheet(1 / units, true);
    const { width, height } = canvas;
    ctx.drawImage(from, 0, 0, width, height);
    from = canvas;
    if (units > 10) {
      ctx.fillStyle = ink(palette.primary);
      ctx.beginPath();
      ctx.arc(phoneWidth / 2 / units, 32 / units, 2, 0, 2 * Math.PI);
      ctx.fill();
    }
    ctx.globalCompositeOperation = "destination-over";
    ctx.fillStyle = ink(palette.card);
    ctx.fillRect(0, 0, width, height);
    const { data } = ctx.getImageData(0, 0, width, height);
    face.push({ width, height, data });
  }
  return face;
}

export function* makeSprites(
  written: Written,
  palette: Palette,
): Work<Sprites> {
  const made: Sprites = { images: [], faces: [] };
  for (let i = 0; i < transcripts.length * moments; i++) {
    const { canvas, ctx } = sheet(0.5, false);
    const moment = ((i % moments) + 0.75) / moments;
    ctx.scale(0.5, 0.5);
    drawPhone(
      ctx,
      palette,
      written,
      Math.floor(i / moments),
      moment * slotSeconds,
    );
    made.images.push(canvas);
    yield;
    made.faces.push(shrink(canvas, palette));
    yield;
  }
  return made;
}
