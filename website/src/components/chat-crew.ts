import type { Look, Supplies } from "@/components/chat-surface";
import { type Tiles, tile } from "@/components/chat-tiles";

const effort = { edge: 2, dotted: 1.5, plain: 1 };

export type Strip = { image: ImageData; top: number };

type Done = { buffer: ArrayBuffer; ms: number };
type Hand = { worker: Worker; buffer: ArrayBuffer | null };

export class Crew {
  private hands: Hand[];

  constructor(failed: () => void) {
    const spare = (navigator.hardwareConcurrency || 2) - 1;
    const count = Math.min(3, Math.max(1, spare));
    this.hands = Array.from({ length: count }, () => {
      const worker = new Worker(new URL("./chat-painter.ts", import.meta.url), {
        type: "module",
      });
      worker.onerror = failed;
      return { worker, buffer: null };
    });
  }

  supply(supplies: Supplies) {
    for (const { worker } of this.hands) worker.postMessage(supplies);
  }

  private shares(tiles: Tiles, rows: number) {
    const weights = new Float64Array(rows);
    let total = 0;
    for (const kind of ["edge", "dotted", "plain"] as const) {
      const { spots, count } = tiles[kind];
      for (let i = 0; i < count; i++) weights[spots[i] >>> 16] += effort[kind];
      total += count * effort[kind];
    }
    const ends: number[] = [];
    let sum = 0;
    for (let row = 0; row < rows; row++) {
      sum += weights[row];
      const wanted = (total * (ends.length + 1)) / this.hands.length;
      if (sum >= wanted - 1e-6) ends.push(row + 1);
    }
    return ends;
  }

  async paint(look: Look, tiles: Tiles, width: number, height: number) {
    const rows = Math.ceil(look.stage.height / tile);
    const line = (row: number) =>
      Math.min(height, Math.ceil(row * tile * look.scale - 0.5));
    let first = 0;
    let slowest = 0;
    const strips = this.shares(tiles, rows).map(async (end, i) => {
      const [from, hand] = [first, this.hands[i]];
      first = end;
      const pick = (...kinds: ("edge" | "dotted" | "plain")[]) =>
        Uint32Array.from(
          kinds.flatMap((kind) => {
            const { spots, count } = tiles[kind];
            return Array.from(spots.subarray(0, count)).filter(
              (spot) => spot >>> 16 >= from && spot >>> 16 < end,
            );
          }),
        );
      const [top, bottom] = [line(from), line(end)];
      if (bottom <= top) return null;
      const { buffer, worker } = hand;
      const job = {
        look,
        edge: pick("edge"),
        inside: pick("plain", "dotted"),
        ...{ width, top, bottom, buffer },
      };
      const done = await new Promise<Done>((resolve) => {
        worker.onmessage = ({ data }: MessageEvent<Done>) => resolve(data);
        worker.postMessage(job, buffer ? [buffer] : []);
      });
      hand.buffer = done.buffer;
      slowest = Math.max(slowest, done.ms);
      const pixels = new Uint8ClampedArray(done.buffer);
      return { image: new ImageData(pixels, width), top };
    });
    const made = await Promise.all(strips);
    const ready = made.filter((strip): strip is Strip => !!strip);
    return { strips: ready, ms: slowest };
  }

  stop() {
    for (const { worker } of this.hands) worker.terminate();
  }
}
