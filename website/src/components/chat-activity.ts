import { period, smooth } from "@/components/chat-camera";
import type { Layout } from "@/components/chat-layout";
import { slotSeconds } from "@/components/chat-transcripts";

const turn = 2 * Math.PI;
const beats = 256;

export function activity(u: number, v: number, time: number) {
  const beat = (cycles: number) => (time * turn * cycles) / period;
  const lon = u * turn;
  const lat = (v - 0.5) * Math.PI;
  const region =
    0.5 +
    0.25 * Math.sin(9 * lon + 3 * Math.sin(7 * lat)) +
    0.25 * Math.sin(13 * lat + 2 * Math.sin(5 * lon));
  const day = 0.5 + 0.5 * Math.sin(lon - 1.1 * Math.sin(lat) + 2 - beat(3));
  const a = 0.5 + 0.5 * Math.sin(3 * lon + 5 * lat + 2 * region - beat(29));
  const b = 0.5 + 0.5 * Math.sin(2 * lon - 8 * lat + 3 * region + 2 + beat(23));
  const fronts = a ** 7 + b ** 7;
  return Math.min(1, 0.35 + region * (0.25 + 0.4 * day) + 0.6 * fronts);
}

export function workOf(layouts: Layout[]) {
  const work = new Float32Array(layouts.length * beats);
  for (const [chat, layout] of layouts.entries()) {
    for (let beat = 0; beat < beats; beat++) {
      const seconds = ((beat + 0.5) / beats) * slotSeconds;
      const now = layout.findLast((item) => item.start <= seconds) ?? layout[0];
      const typing = now.kind === "user" && seconds < now.shown;
      const working = now.kind !== "user" && seconds < now.end;
      const rest = Math.exp((now.end - seconds) / 1.1);
      work[chat * beats + beat] = typing ? 0.2 : working ? 0.75 : rest;
    }
  }
  return work;
}

export function tintOf(
  work: Float32Array,
  chat: number,
  share: number,
  lit: number,
  wide: number,
) {
  const busy = work[chat * beats + Math.floor(share * beats)];
  return (1 - smooth(40, 150, wide)) * busy * (0.05 + 0.3 * lit);
}
