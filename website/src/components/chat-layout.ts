import {
  type Event,
  enterSeconds,
  fadeSeconds,
  slotSeconds,
  timelines,
  transcripts,
} from "@/components/chat-transcripts";
import type { Work } from "@/components/chat-work";

export const textLine = 21;
export const toolLine = 20;
export const messageGap = 16;
const bubblePadding = 18;
const textMax = 0.85 * 302 - 26;

export type Fonts = Record<"bubble" | "tool" | "input" | "name", string>;

export type Item = Event & {
  rows: string[];
  textWidth: number;
  x: number;
  top: number;
  width: number;
  height: number;
};

export type Layout = Item[];

export function phoneFonts(sans: string, mono: string): Fonts {
  return {
    bubble: `15px ${sans}`,
    tool: `13px ${mono}`,
    input: `14px ${sans}`,
    name: `500 13px ${sans}`,
  };
}

export function pillWidths(ctx: CanvasRenderingContext2D, fonts: Fonts) {
  ctx.font = fonts.name;
  return transcripts.map(
    ({ agent }) => 2 * Math.ceil(ctx.measureText(agent).width / 2 + 10),
  );
}

function wrapText(ctx: CanvasRenderingContext2D, text: string) {
  const rows: string[] = [];
  let row = "";
  for (const word of text.split(" ")) {
    const next = row ? `${row} ${word}` : word;
    if (row && ctx.measureText(next).width > textMax) {
      rows.push(row);
      row = word;
    } else {
      row = next;
    }
  }
  return [...rows, row];
}

export function* layOut(
  ctx: CanvasRenderingContext2D,
  fonts: Fonts,
): Work<Layout[]> {
  const layouts: Layout[] = [];
  for (const events of timelines) {
    yield;
    let top = 0;
    const layout = events.map((event) => {
      const tool = event.kind === "tool";
      ctx.font = tool ? fonts.tool : fonts.bubble;
      const rows = tool ? [event.text] : wrapText(ctx, event.text);
      const textWidth = Math.max(
        ...rows.map((row) => ctx.measureText(row).width),
      );
      const width = tool ? 24 + textWidth : Math.ceil(textWidth) + 26;
      const height = tool ? toolLine : rows.length * textLine + bubblePadding;
      const x = tool ? 21 : event.kind === "user" ? 319 - width : 17;
      const item = { ...event, rows, textWidth, x, top, width, height };
      top += height + messageGap;
      return item;
    });
    layouts.push(layout);
  }
  return layouts;
}

export type Shown = {
  id: number;
  kind: Event["kind"];
  text: string;
  rest: string;
  done: boolean;
  opacity: number;
  width?: number;
  height?: number;
};

export type PhoneState = {
  shown: Shown[];
  typing: string;
  opacity: number;
  shift: number;
  glow: number;
};

const clamp = (x: number) => Math.min(1, Math.max(0, x));

function written(item: Item | Event, progress: number) {
  if (progress >= 1) return item.text.length;
  const rows = "rows" in item ? item.rows : [item.text];
  const line = Math.floor(progress * rows.length);
  const before = rows.slice(0, line).join(" ").length + (line ? 1 : 0);
  const cut = before + (progress * rows.length - line) * rows[line].length;
  const space = item.text.indexOf(" ", Math.floor(cut));
  return space < 0 ? item.text.length : space;
}

function writtenHeight(rows: number, progress: number) {
  const at = clamp(progress) * rows;
  const line = Math.min(rows - 1, Math.floor(at));
  const k = line + 1 < rows ? clamp((at - line - 0.75) / 0.25) : 0;
  return bubblePadding + textLine * (line + 1 + k * k * (3 - 2 * k));
}

export function phoneState(
  index: number,
  seconds: number,
  layouts: Layout[] | null,
): PhoneState {
  const items: (Item | Event)[] = layouts?.[index] ?? [
    ...(timelines[index] ?? []),
  ];
  const shown: Shown[] = [];
  let typing = "";
  let shift = 0;
  let work = 0;
  for (const [id, item] of items.entries()) {
    if (seconds < item.start) break;
    work =
      item.kind === "user"
        ? clamp((seconds - item.shown) / 0.4)
        : 1 - clamp((seconds - item.end) / 0.4);
    if (seconds < item.shown) {
      const span = item.shown - item.start - 0.2;
      const k = clamp((seconds - item.start) / span);
      typing = item.text.slice(0, Math.ceil(item.text.length * k));
      break;
    }
    const progress =
      item.kind === "agent"
        ? clamp((seconds - item.start) / (item.end - item.start))
        : 1;
    const cut = written(item, progress);
    const measured = "rows" in item;
    const height =
      measured && item.kind === "agent"
        ? writtenHeight(item.rows.length, progress)
        : measured
          ? item.height
          : undefined;
    const entered = clamp((seconds - item.shown) / enterSeconds);
    shift = ((height ?? 0) + messageGap) * (1 - entered) ** 3;
    shown.push({
      id,
      kind: item.kind,
      text: item.text.slice(0, cut),
      rest: item.text.slice(cut),
      done: seconds >= item.end,
      opacity: entered,
      width: measured ? item.width : undefined,
      height,
    });
  }
  return {
    shown,
    typing,
    shift,
    glow:
      Math.round((0.45 + work * (0.3 + 0.25 * Math.sin(seconds * 2.4))) * 100) /
      100,
    opacity: Math.min(
      clamp(seconds / fadeSeconds),
      clamp((slotSeconds - seconds) / fadeSeconds),
    ),
  };
}
