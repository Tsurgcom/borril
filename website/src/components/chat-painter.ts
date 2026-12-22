import { type Job, type Supplies, Surface } from "@/components/chat-surface";

let surface: Surface | null = null;

self.onmessage = ({ data }: MessageEvent<Supplies | Job>) => {
  if ("mask" in data) {
    surface = new Surface(data);
    return;
  }
  if (!surface) return;
  const from = performance.now();
  const { buffer } = surface.paint(data);
  const ms = performance.now() - from;
  self.postMessage({ buffer, ms }, { transfer: [buffer] });
};
