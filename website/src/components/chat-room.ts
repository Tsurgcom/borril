import { phoneHeight, phoneWidth, type Stage } from "@/components/chat-camera";

const edge = 12;
const side = 20;
const controls = 64;
const pageWidth = 1232;
const besideGap = 64;
const aboveGap = 40;
const farSide = 40;

export const sideControls = "(min-width: 40rem) and (max-height: 49.99rem)";

type Spot = { x: number; y: number };

export type Room = {
  phone: Spot & { scale: number };
  globe: Spot;
  aside: Spot;
  share: number;
  line: { left: number; top: number } | null;
};

export function makeRoom(
  { width, height }: Stage,
  line: Stage,
  bottomFree: boolean,
): Room {
  const under = bottomFree ? edge : controls;
  const tall = height - edge - under;
  const scale = Math.min(1, tall / phoneHeight, (width - 40) / phoneWidth);
  const [halfWide, halfTall] = [phoneWidth, phoneHeight].map(
    (size) => (size * scale) / 2,
  );
  const phone = {
    x: Math.round(width / 2 - halfWide) + halfWide,
    y: Math.round(edge + tall / 2 - halfTall) + halfTall,
    scale,
  };

  const free = height - side - controls;
  const size = Math.min(width - 2 * side, free);
  const globe = { x: width / 2, y: side + free / 2 };
  const room = { phone, globe, share: size / height };

  const left = Math.max(24, (width - pageWidth) / 2);
  const x = Math.max(width / 2, left + line.width + besideGap + size / 2);
  if (x + size / 2 <= width - farSide) {
    const top = globe.y - line.height / 2;
    return { ...room, aside: { x, y: globe.y }, line: { left, top } };
  }
  const spare = free - size - line.height;
  if (spare >= 2 * aboveGap && line.width <= width - 2 * side) {
    const top = side + spare / 2 - aboveGap / 2;
    const y = Math.max(globe.y, top + line.height + aboveGap + size / 2);
    return {
      ...room,
      aside: { x: width / 2, y },
      line: { left: (width - line.width) / 2, top },
    };
  }
  return { ...room, aside: globe, line: null };
}
