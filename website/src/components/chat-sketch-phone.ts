import { drawRows } from "@/components/chat-atlas";
import { phoneHeight, phoneWidth, type Vec } from "@/components/chat-camera";
import {
  type Fonts,
  type Layout,
  type PhoneState,
  phoneState,
  textLine,
  toolLine,
} from "@/components/chat-layout";
import { orbOf } from "@/components/chat-orb";
import type { Palette } from "@/components/chat-palette";
import { transcripts } from "@/components/chat-transcripts";

export type Written = { layouts: Layout[]; pills: number[]; fonts: Fonts };

const logTop = 60;
const logBottom = 556;
const fieldTop = 568;
const fieldMiddle = 588;
const middle = phoneWidth / 2;

export const ink = ([r, g, b]: Vec, alpha = 1) =>
  `rgb(${r * 255} ${g * 255} ${b * 255} / ${alpha})`;

const between = (a: Vec, b: Vec, share: number): Vec => [
  a[0] + (b[0] - a[0]) * share,
  a[1] + (b[1] - a[1]) * share,
  a[2] + (b[2] - a[2]) * share,
];

function disc(ctx: CanvasRenderingContext2D, x: number, y: number, r: number) {
  ctx.beginPath();
  ctx.arc(x, y, r, 0, 2 * Math.PI);
  ctx.fill();
}

function trace(ctx: CanvasRenderingContext2D, points: number[]) {
  ctx.lineWidth = 1.34;
  ctx.beginPath();
  for (let i = 0; i < points.length; i += 2) {
    ctx.lineTo(points[i], points[i + 1]);
  }
  ctx.stroke();
}

function plate(
  ctx: CanvasRenderingContext2D,
  [x, y, width, height, round]: number[],
) {
  ctx.beginPath();
  ctx.roundRect(x, y, width, height, round);
  ctx.fill();
  ctx.beginPath();
  ctx.roundRect(x + 0.5, y + 0.5, width - 1, height - 1, round - 0.5);
  ctx.lineWidth = 1;
  ctx.stroke();
}

function drawLog(
  ctx: CanvasRenderingContext2D,
  tones: Palette,
  layout: Layout,
  state: PhoneState,
  fonts: Fonts,
) {
  const last = state.shown.at(-1);
  if (!last) return;
  const final = layout[last.id];
  const bottom = final.top + (last.height ?? final.height) - state.shift;
  for (const shown of state.shown) {
    const item = layout[shown.id];
    const tall = shown.height ?? item.height;
    const y = logBottom - bottom + item.top;
    if (y + tall < logTop) continue;
    const mine = item.kind === "user";
    const tool = item.kind === "tool";
    ctx.globalAlpha = state.opacity * shown.opacity;
    if (tool) {
      ctx.strokeStyle = ink(shown.done ? tones.primary : tones.muted);
      const [x, at] = [item.x + 8, y + 10];
      if (shown.done) {
        trace(ctx, [x - 5.3, at, x - 2, at + 3.3, x + 5.3, at - 4]);
      } else {
        ctx.beginPath();
        ctx.arc(x, at, 6, 0, 1.56 * Math.PI);
        ctx.stroke();
      }
    } else {
      ctx.fillStyle = ink(mine ? tones.primary : tones.secondary);
      ctx.strokeStyle = ink(mine ? tones.primary : tones.line);
      plate(ctx, [item.x, y, item.width, tall, 12]);
    }
    let left = shown.text.length;
    const rows: string[] = [];
    for (const row of item.rows) {
      if (left <= 0) break;
      rows.push(row.slice(0, left));
      left -= row.length + 1;
    }
    ctx.fillStyle = ink(
      tool ? tones.muted : mine ? tones.primaryFg : tones.secondaryFg,
    );
    const block = {
      rows,
      font: tool ? fonts.tool : fonts.bubble,
      line: tool ? toolLine : textLine,
    };
    drawRows(ctx, block, item.x + (tool ? 24 : 13), y + (tool ? 0 : 9));
  }
  ctx.globalAlpha = 1;
}

function drawBar(
  ctx: CanvasRenderingContext2D,
  tones: Palette,
  chat: number,
  state: PhoneState,
  { pills, fonts }: Written,
) {
  ctx.fillStyle = ink(tones.bg);
  ctx.strokeStyle = ink(tones.line);
  for (const x of [32, phoneWidth - 32]) plate(ctx, [x - 20, 12, 40, 40, 20]);
  ctx.strokeStyle = ink(tones.secondaryFg);
  trace(ctx, [34.5, 37, 29.5, 32, 34.5, 27]);
  ctx.fillStyle = ink(tones.secondaryFg);
  for (const x of [-5.8, 0, 5.8]) disc(ctx, phoneWidth - 32 + x, 32, 1.67);

  ctx.globalAlpha = state.opacity;
  const glow = ctx.createRadialGradient(middle, 32, 18, middle, 32, 30);
  glow.addColorStop(0, ink(tones.primary, 0.4 * state.glow));
  glow.addColorStop(1, ink(tones.primary, 0));
  ctx.fillStyle = glow;
  disc(ctx, middle, 32, 30);
  const { x, y, depth, ring } = orbOf(chat);
  const at = [middle + x, 32 + y] as const;
  const body = ctx.createRadialGradient(...at, 0, ...at, 34);
  body.addColorStop(0, ink(between(tones.primary, tones.shine, 0.75)));
  body.addColorStop(0.45, ink(tones.primary));
  body.addColorStop(1, ink(between(tones.primary, tones.shade, depth)));
  ctx.fillStyle = body;
  disc(ctx, middle, 32, 20);
  ctx.strokeStyle = ink(tones.shine, 0.45);
  ctx.lineWidth = 1.5;
  ctx.beginPath();
  ctx.arc(middle, 32, ring, 0, 2 * Math.PI);
  ctx.stroke();

  const wide = pills[chat];
  ctx.fillStyle = ink(tones.bg);
  ctx.strokeStyle = ink(tones.line);
  plate(ctx, [middle - wide / 2, 46, wide, 22, 11]);
  ctx.fillStyle = ink(tones.secondaryFg);
  const name = { rows: [transcripts[chat].agent], font: fonts.name, line: 20 };
  drawRows(ctx, name, middle - wide / 2 + 10, 47);
  ctx.globalAlpha = 1;
}

function drawField(
  ctx: CanvasRenderingContext2D,
  tones: Palette,
  typing: string,
  fonts: Fonts,
) {
  ctx.fillStyle = ink(tones.bg);
  ctx.strokeStyle = ink(tones.line);
  plate(ctx, [12, fieldTop, phoneWidth - 24, 40, 20]);
  const send = phoneWidth - 32;
  const share = typing ? 1 : 0.45;
  ctx.fillStyle = ink(between(tones.bg, tones.primary, share));
  disc(ctx, send, fieldMiddle, 16);
  ctx.strokeStyle = ink(between(tones.bg, tones.primaryFg, share));
  trace(ctx, [send, fieldMiddle + 4.7, send, fieldMiddle - 4.7]);
  trace(ctx, [
    ...[send - 4.7, fieldMiddle],
    ...[send, fieldMiddle - 4.7],
    ...[send + 4.7, fieldMiddle],
  ]);
  ctx.save();
  ctx.beginPath();
  ctx.rect(30, fieldTop, 252, 40);
  ctx.clip();
  ctx.font = fonts.input;
  const beyond = Math.max(0, ctx.measureText(typing).width - 250);
  ctx.fillStyle = ink(typing ? tones.secondaryFg : tones.muted);
  const text = {
    rows: [typing || "Write a message"],
    font: fonts.input,
    line: 20,
  };
  drawRows(ctx, text, 31 - beyond, fieldMiddle - 10);
  ctx.restore();
}

export function drawPhone(
  ctx: CanvasRenderingContext2D,
  tones: Palette,
  written: Written,
  chat: number,
  seconds: number,
) {
  const { layouts, fonts } = written;
  const state = phoneState(chat, seconds, layouts);
  ctx.save();
  ctx.beginPath();
  ctx.roundRect(0, 0, phoneWidth, phoneHeight, 32);
  ctx.fillStyle = ink(tones.card);
  ctx.fill();
  ctx.save();
  ctx.clip();
  ctx.beginPath();
  ctx.rect(0, logTop, phoneWidth, fieldTop - logTop);
  ctx.clip();
  drawLog(ctx, tones, layouts[chat], state, fonts);
  const veil = ctx.createLinearGradient(0, logTop, 0, logTop + 44);
  veil.addColorStop(0, ink(tones.card));
  veil.addColorStop(1, ink(tones.card, 0));
  ctx.fillStyle = veil;
  ctx.fillRect(0, logTop, phoneWidth, 44);
  ctx.restore();
  drawBar(ctx, tones, chat, state, written);
  drawField(ctx, tones, state.typing, fonts);
  ctx.beginPath();
  ctx.roundRect(0.5, 0.5, phoneWidth - 1, phoneHeight - 1, 31.5);
  ctx.strokeStyle = ink(tones.line);
  ctx.lineWidth = 1;
  ctx.stroke();
  ctx.restore();
}
