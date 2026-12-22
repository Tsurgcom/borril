import { conversations } from "@/components/chat-fleet";

export type Palette = {
  card: string;
  border: string;
  background: string;
  foreground: string;
  muted: string;
  primary: string;
  primaryForeground: string;
  secondary: string;
};

export type Geometry = {
  width: number;
  height: number;
  cx: number;
  cy: number;
  phoneWidth: number;
  phoneHeight: number;
};

export type Camera = {
  scale: number;
  pan: number;
  reveal: number;
  time: number;
};

type Wrapped = {
  askLines: string[];
  askWidths: number[];
  askWidth: number;
  answerLines: string[];
  answerWidths: number[];
  answerWidth: number;
};

type Kind = "ask" | "tool" | "marker" | "answer" | "dots";

type Item = {
  kind: Kind;
  conv: number;
  x: number;
  y: number;
  w: number;
  h: number;
  lines: number;
  frac: number;
  done: boolean;
};

type Slot = {
  x: number;
  y: number;
  alpha: number;
  start: number;
  count: number;
  typing: number;
  conv: number;
};

const lineHeight = 20.625;
const fontSize = 15;
const padX = 16;
const padTop = 20;
const gap = 16;
const inputHeight = 40;
const inputInset = 12;
const radius = 44;
const gutterRatio = 0.3;
const buckets = 8;

function hash(i: number, j: number, salt: number) {
  let h = Math.imul(i, 374761393) ^ Math.imul(j, 668265263) ^ salt;
  h = Math.imul(h ^ (h >>> 13), 1274126177);
  h ^= h >>> 16;
  return (h >>> 0) / 4294967296;
}

export function clamp01(value: number) {
  return Math.min(1, Math.max(0, value));
}

export function pitch(geometry: Geometry) {
  const gutter = geometry.phoneWidth * gutterRatio;
  return {
    x: geometry.phoneWidth + gutter,
    y: geometry.phoneHeight + gutter,
  };
}

export class ChatField {
  private ctx: CanvasRenderingContext2D | null;
  private dpr = 1;
  private geometry: Geometry | null = null;
  private palette: Palette | null = null;
  private family = "sans-serif";
  private mono = "monospace";
  private wrapped: Wrapped[] = [];
  private slots: Slot[] = [];
  private items: Item[] = [];
  private used = 0;
  private itemCount = 0;
  private drawn = false;

  constructor(private canvas: HTMLCanvasElement) {
    this.ctx = canvas.getContext("2d");
  }

  setGeometry(geometry: Geometry) {
    this.geometry = geometry;
    this.dpr = Math.min(window.devicePixelRatio || 1, 2);
    this.canvas.width = Math.round(geometry.width * this.dpr);
    this.canvas.height = Math.round(geometry.height * this.dpr);
    this.drawn = true;
    this.prepare();
  }

  setPalette(palette: Palette) {
    this.palette = palette;
  }

  setFonts(family: string, mono: string) {
    this.family = family;
    this.mono = mono;
    this.prepare();
  }

  private prepare() {
    const ctx = this.ctx;
    const geometry = this.geometry;
    if (!ctx || !geometry) return;
    const inner = (geometry.phoneWidth - padX * 2) * 0.85 - 26;
    ctx.font = `${fontSize}px ${this.family}`;
    const wrap = (text: string) => {
      const lines: string[] = [];
      const widths: number[] = [];
      let line = "";
      for (const word of text.split(" ")) {
        const next = line ? `${line} ${word}` : word;
        if (line && ctx.measureText(next).width > inner) {
          lines.push(line);
          widths.push(ctx.measureText(line).width);
          line = word;
        } else {
          line = next;
        }
      }
      lines.push(line);
      widths.push(ctx.measureText(line).width);
      return { lines, widths, width: Math.max(...widths) + 26 };
    };
    this.wrapped = conversations.map((conversation) => {
      const ask = wrap(conversation.ask);
      const answer = wrap(conversation.answer);
      return {
        askLines: ask.lines,
        askWidths: ask.widths,
        askWidth: ask.width,
        answerLines: answer.lines,
        answerWidths: answer.widths,
        answerWidth: answer.width,
      };
    });
  }

  clear() {
    const ctx = this.ctx;
    if (!ctx || !this.drawn) return;
    ctx.setTransform(1, 0, 0, 1, 0, 0);
    ctx.clearRect(0, 0, this.canvas.width, this.canvas.height);
    this.drawn = false;
  }

  private item(): Item {
    let item = this.items[this.itemCount];
    if (!item) {
      item = {
        kind: "ask",
        conv: 0,
        x: 0,
        y: 0,
        w: 0,
        h: 0,
        lines: 0,
        frac: 1,
        done: true,
      };
      this.items.push(item);
    }
    this.itemCount += 1;
    return item;
  }

  private slot(): Slot {
    let slot = this.slots[this.used];
    if (!slot) {
      slot = { x: 0, y: 0, alpha: 0, start: 0, count: 0, typing: 0, conv: 0 };
      this.slots.push(slot);
    }
    this.used += 1;
    return slot;
  }

  private place(
    kind: Kind,
    conv: number,
    bottom: number,
    lines: number,
    frac: number,
    done: boolean,
  ) {
    const geometry = this.geometry;
    const wrapped = this.wrapped[conv];
    if (!geometry || !wrapped) return bottom;
    let w = 0;
    let h = 0;
    let x = padX;
    if (kind === "ask") {
      w = wrapped.askWidth;
      h = wrapped.askLines.length * lineHeight + 18;
      x = geometry.phoneWidth - padX - w;
    } else if (kind === "answer") {
      w = wrapped.answerWidth;
      h = lines * lineHeight + 18;
    } else if (kind === "tool") {
      w = geometry.phoneWidth - padX * 2;
      h = 20;
    } else if (kind === "marker") {
      w = geometry.phoneWidth - padX * 2;
      h = 28;
    } else {
      w = 58;
      h = 38;
    }
    const y = bottom - h;
    if (y < padTop - 4) return -1;
    const item = this.item();
    item.kind = kind;
    item.conv = conv;
    item.x = x;
    item.y = y;
    item.w = w;
    item.h = h;
    item.lines = lines;
    item.frac = frac;
    item.done = done;
    return y - gap;
  }

  private fill(slot: Slot, i: number, j: number, time: number) {
    const geometry = this.geometry;
    if (!geometry) return;
    const count = conversations.length;
    const period = 11000 + hash(i, j, 2) * 9000;
    const local = time + hash(i, j, 3) * 400000;
    const cycle = Math.floor(local / period);
    const u = (local - cycle * period) / period;
    const base = Math.floor(hash(i, j, 1) * count);
    const conv = (n: number) => (((base + n * 7) % count) + count) % count;
    const restart = (n: number) => hash(i, j, 40 + n) < 0.16;
    const earlier = (n: number) => hash(i, j, 90 + n) < 0.4;
    const answerLines = (n: number) =>
      this.wrapped[conv(n)]?.answerLines.length ?? 1;

    slot.start = this.itemCount;
    slot.typing = 0;
    slot.conv = conv(cycle);
    let bottom = geometry.phoneHeight - inputInset - inputHeight - gap;

    const full = (n: number) => {
      const c = conv(n);
      bottom = this.place("answer", c, bottom, answerLines(n), 1, true);
      if (bottom < 0) return;
      if (restart(n)) {
        bottom = this.place("marker", c, bottom, 0, 1, true);
        if (bottom < 0) return;
      }
      bottom = this.place("tool", c, bottom, 0, 1, true);
      if (bottom < 0) return;
      bottom = this.place("ask", c, bottom, 0, 1, true);
    };

    const c = conv(cycle);
    if (u < 0.34) {
      if (u >= 0.16) slot.typing = (u - 0.16) / 0.18;
      full(cycle - 1);
      if (bottom >= 0 && earlier(cycle - 1)) full(cycle - 2);
    } else {
      const answering = u >= 0.7;
      const toolDone = u >= 0.62;
      if (u >= 0.8) {
        bottom = this.place("answer", c, bottom, answerLines(cycle), 1, true);
      } else if (answering) {
        const frac = (u - 0.7) / 0.1;
        const total = answerLines(cycle);
        const shown = Math.max(1, Math.ceil(frac * total));
        bottom = this.place("answer", c, bottom, shown, frac, false);
      } else if (toolDone) {
        bottom = this.place("dots", c, bottom, 0, 1, false);
      }
      if (bottom >= 0 && restart(cycle) && u >= 0.48) {
        bottom = this.place("marker", c, bottom, 0, 1, u >= 0.54);
      }
      if (bottom >= 0 && u >= 0.38) {
        bottom = this.place("tool", c, bottom, 0, 1, toolDone);
      }
      if (bottom >= 0) bottom = this.place("ask", c, bottom, 0, 1, true);
      if (bottom >= 0 && earlier(cycle)) full(cycle - 1);
    }
    slot.count = this.itemCount - slot.start;
  }

  draw(camera: Camera) {
    const ctx = this.ctx;
    const geometry = this.geometry;
    const palette = this.palette;
    if (!ctx || !geometry || !palette || !this.wrapped.length) return;
    const { scale: s, pan, reveal, time } = camera;
    const { width, height, cx, cy, phoneWidth: W, phoneHeight: H } = geometry;
    ctx.setTransform(this.dpr, 0, 0, this.dpr, 0, 0);
    ctx.clearRect(0, 0, width, height);
    this.drawn = true;
    if (reveal <= 0) return;

    const step = pitch(geometry);
    const sx = step.x * s;
    const sy = step.y * s;
    const originX = cx - pan * s;
    const reach = Math.hypot(width, height) / sx;
    const iMin = Math.floor((-originX - (W * s) / 2) / sx);
    const iMax = Math.ceil((width - originX + (W * s) / 2) / sx);
    const jMin = Math.floor((-cy - (H * s) / 2) / sy);
    const jMax = Math.ceil((height - cy + (H * s) / 2) / sy);

    this.used = 0;
    this.itemCount = 0;
    for (let j = jMin; j <= jMax; j++) {
      for (let i = iMin; i <= iMax; i++) {
        if (i === 0 && j === 0) continue;
        const distance = Math.hypot(i, (j * step.y) / step.x);
        const start =
          (0.62 * Math.log(Math.max(distance, 1))) /
            Math.log(Math.max(reach, 2)) +
          hash(i, j, 9) * 0.06;
        const alpha = clamp01((reveal - start) / 0.22);
        if (alpha <= 0) continue;
        const slot = this.slot();
        slot.x = originX + i * sx - (W * s) / 2;
        slot.y = cy + j * sy - (H * s) / 2;
        slot.alpha = alpha * alpha * (3 - 2 * alpha);
        this.fill(slot, i, j, time);
      }
    }

    const px = W * s;
    const detail = clamp01((px - 90) / 50);
    const bars = px >= 34;
    const hair = Math.max(1, 1 / this.dpr);

    for (let b = 1; b <= buckets; b++) {
      const low = (b - 1) / buckets;
      const high = b / buckets;
      let any = false;
      for (let k = 0; k < this.used; k++) {
        const slot = this.slots[k];
        if (slot && slot.alpha > low && slot.alpha <= high) {
          any = true;
          break;
        }
      }
      if (!any) continue;
      const inBucket = (slot: Slot) => slot.alpha > low && slot.alpha <= high;
      const each = (fn: (slot: Slot) => void) => {
        for (let k = 0; k < this.used; k++) {
          const slot = this.slots[k];
          if (slot && inBucket(slot)) fn(slot);
        }
      };
      const eachItem = (fn: (slot: Slot, item: Item) => void) => {
        each((slot) => {
          for (let n = slot.start; n < slot.start + slot.count; n++) {
            const item = this.items[n];
            if (item) fn(slot, item);
          }
        });
      };
      const alpha = high;

      ctx.globalAlpha = alpha;
      ctx.beginPath();
      each((slot) => ctx.roundRect(slot.x, slot.y, px, H * s, radius * s));
      ctx.fillStyle = palette.card;
      ctx.fill();
      ctx.lineWidth = hair;
      ctx.strokeStyle = palette.border;
      ctx.stroke();

      const inputY = H - inputInset - inputHeight;
      ctx.beginPath();
      each((slot) =>
        ctx.roundRect(
          slot.x + inputInset * s,
          slot.y + inputY * s,
          (W - inputInset * 2) * s,
          inputHeight * s,
          20 * s,
        ),
      );
      ctx.fillStyle = palette.background;
      ctx.fill();
      if (bars) ctx.stroke();

      const sendX = W - inputInset - 5 - 32;
      const sendY = inputY + 4;
      for (const active of [true, false]) {
        ctx.globalAlpha = alpha * (active ? 1 : 0.5);
        ctx.beginPath();
        each((slot) => {
          if (slot.typing > 0 !== active) return;
          ctx.roundRect(
            slot.x + sendX * s,
            slot.y + sendY * s,
            32 * s,
            32 * s,
            16 * s,
          );
        });
        ctx.fillStyle = palette.primary;
        ctx.fill();
      }
      ctx.globalAlpha = alpha;

      ctx.beginPath();
      eachItem((slot, item) => {
        if (item.kind !== "ask") return;
        ctx.roundRect(
          slot.x + item.x * s,
          slot.y + item.y * s,
          item.w * s,
          Math.max(item.h * s, 1),
          12 * s,
        );
      });
      ctx.fillStyle = palette.primary;
      ctx.globalAlpha = alpha * (0.55 + 0.45 * detail);
      ctx.fill();
      ctx.globalAlpha = alpha;

      ctx.beginPath();
      eachItem((slot, item) => {
        if (item.kind !== "answer" && item.kind !== "dots") return;
        ctx.roundRect(
          slot.x + item.x * s,
          slot.y + item.y * s,
          item.w * s,
          Math.max(item.h * s, 1),
          12 * s,
        );
      });
      ctx.fillStyle = palette.secondary;
      ctx.fill();
      if (bars) {
        ctx.strokeStyle = palette.border;
        ctx.stroke();
      }

      for (const done of [true, false]) {
        ctx.beginPath();
        eachItem((slot, item) => {
          if (item.kind !== "tool" || item.done !== done) return;
          const r = Math.max(4 * s, 0.6);
          ctx.moveTo(
            slot.x + (item.x + 12) * s + r,
            slot.y + (item.y + 10) * s,
          );
          ctx.arc(
            slot.x + (item.x + 12) * s,
            slot.y + (item.y + 10) * s,
            r,
            0,
            Math.PI * 2,
          );
        });
        ctx.fillStyle = done ? palette.primary : palette.muted;
        ctx.fill();
      }

      ctx.beginPath();
      eachItem((slot, item) => {
        if (item.kind !== "marker") return;
        const y = slot.y + (item.y + 14) * s;
        ctx.rect(slot.x + item.x * s, y, item.w * s * 0.3, hair);
        ctx.rect(
          slot.x + (item.x + item.w * 0.7) * s,
          y,
          item.w * s * 0.3,
          hair,
        );
      });
      ctx.fillStyle = palette.muted;
      ctx.globalAlpha = alpha * 0.5;
      ctx.fill();
      ctx.globalAlpha = alpha;

      if (!bars) continue;

      const barAlpha = 1 - detail;
      if (barAlpha > 0) {
        const barH = Math.max(8 * s, 1);
        const lineBars = (kind: "ask" | "answer", color: string, a: number) => {
          ctx.beginPath();
          eachItem((slot, item) => {
            if (item.kind !== kind) return;
            const wrapped = this.wrapped[item.conv];
            if (!wrapped) return;
            const widths =
              kind === "ask" ? wrapped.askWidths : wrapped.answerWidths;
            const n = kind === "ask" ? widths.length : item.lines;
            for (let l = 0; l < n; l++) {
              let lw = widths[l] ?? 0;
              if (!item.done && l === n - 1) {
                lw *= clamp01(item.frac * widths.length - l);
              }
              ctx.rect(
                slot.x + (item.x + 13) * s,
                slot.y + (item.y + 9 + l * lineHeight + 6) * s,
                lw * s,
                barH,
              );
            }
          });
          ctx.fillStyle = color;
          ctx.globalAlpha = alpha * barAlpha * a;
          ctx.fill();
        };
        lineBars("ask", palette.primaryForeground, 0.6);
        lineBars("answer", palette.foreground, 0.35);
        ctx.beginPath();
        eachItem((slot, item) => {
          if (item.kind !== "tool") return;
          const tool = conversations[item.conv]?.tool ?? "";
          ctx.rect(
            slot.x + (item.x + 28) * s,
            slot.y + (item.y + 6) * s,
            tool.length * 7.8 * s,
            barH,
          );
        });
        each((slot) => {
          if (!slot.typing) return;
          const ask = conversations[slot.conv]?.ask ?? "";
          ctx.rect(
            slot.x + (inputInset + 13) * s,
            slot.y + (inputY + 16) * s,
            Math.min(ask.length * 7.4 * slot.typing, W - 110) * s,
            barH,
          );
        });
        ctx.fillStyle = palette.muted;
        ctx.globalAlpha = alpha * barAlpha * 0.5;
        ctx.fill();
        ctx.globalAlpha = alpha;
      }

      if (detail <= 0) continue;
      ctx.globalAlpha = alpha * detail;
      ctx.textBaseline = "middle";
      const body = `${fontSize * s}px ${this.family}`;
      const small = `${13 * s}px ${this.mono}`;
      eachItem((slot, item) => {
        const wrapped = this.wrapped[item.conv];
        const conversation = conversations[item.conv];
        if (!wrapped || !conversation) return;
        const x = slot.x + (item.x + 13) * s;
        const top = slot.y + (item.y + 9 + lineHeight / 2) * s;
        if (item.kind === "ask" || item.kind === "answer") {
          ctx.font = body;
          ctx.fillStyle =
            item.kind === "ask"
              ? palette.primaryForeground
              : palette.foreground;
          const lines =
            item.kind === "ask" ? wrapped.askLines : wrapped.answerLines;
          const n = item.kind === "ask" ? lines.length : item.lines;
          for (let l = 0; l < n; l++) {
            let text = lines[l] ?? "";
            if (!item.done && l === n - 1) {
              const part = clamp01(item.frac * lines.length - l);
              text = text.slice(0, Math.ceil(text.length * part));
            }
            ctx.fillText(text, x, top + l * lineHeight * s);
          }
        } else if (item.kind === "tool") {
          ctx.font = small;
          ctx.fillStyle = palette.muted;
          ctx.fillText(
            conversation.tool,
            slot.x + (item.x + 28) * s,
            slot.y + (item.y + 10) * s,
          );
        } else if (item.kind === "marker") {
          ctx.font = `${14 * s}px ${this.family}`;
          ctx.fillStyle = palette.muted;
          ctx.textAlign = "center";
          ctx.fillText(
            item.done ? "Server restarted" : "Server restarting",
            slot.x + (W / 2) * s,
            slot.y + (item.y + 14) * s,
          );
          ctx.textAlign = "left";
        } else {
          ctx.fillStyle = palette.muted;
          ctx.beginPath();
          for (let d = 0; d < 3; d++) {
            const lift = Math.max(0, Math.sin(time / 180 - d * 0.9)) * 3;
            const dx = slot.x + (item.x + 17 + d * 12) * s;
            const dy = slot.y + (item.y + 19 - lift) * s;
            ctx.moveTo(dx + 3 * s, dy);
            ctx.arc(dx, dy, 3 * s, 0, Math.PI * 2);
          }
          ctx.fill();
        }
      });
      each((slot) => {
        const conversation = conversations[slot.conv];
        if (!conversation) return;
        ctx.font = body;
        const x = slot.x + (inputInset + 13) * s;
        const y = slot.y + (inputY + inputHeight / 2) * s;
        if (slot.typing > 0) {
          ctx.fillStyle = palette.foreground;
          const text = conversation.ask.slice(
            0,
            Math.ceil(conversation.ask.length * slot.typing),
          );
          ctx.save();
          ctx.beginPath();
          ctx.rect(x, y - 12 * s, (W - 100) * s, 24 * s);
          ctx.clip();
          const measured = ctx.measureText(text).width;
          const over = Math.max(0, measured - (W - 100) * s);
          ctx.fillText(text, x - over, y);
          ctx.restore();
        } else {
          ctx.fillStyle = palette.muted;
          ctx.fillText("Write a message", x, y);
        }
      });
      ctx.globalAlpha = alpha;
    }
    ctx.globalAlpha = 1;
  }
}
