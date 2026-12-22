import { phoneHeight, phoneWidth, type Stage } from "@/components/chat-camera";

const edge = 12;
const side = 20;
const controls = 64;
const pageWidth = 1232;
const besideGap = 64;
const aboveGap = 28;
const airy = 1.5;
const leastBeside = 260;
const leastBelow = 200;

export const sideControls = "(min-width: 40rem) and (max-height: 49.99rem)";

type Spot = { x: number; y: number };

export type Room = {
  phone: Spot & { scale: number };
  globe: Spot;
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
  const wide = width - 2 * side;
  const y = side + free / 2;

  const left = Math.max(24, (width - pageWidth) / 2);
  const start = left + line.width + besideGap;
  const beside = Math.max(leastBeside, free / airy);
  if (start + beside <= width - left) {
    return {
      phone,
      globe: { x: (start + width - left) / 2, y },
      share: beside / height,
      line: { left, top: y - line.height / 2 },
    };
  }
  const below = Math.min(wide, free / airy, free - line.height - aboveGap);
  if (below >= leastBelow && line.width <= wide) {
    const top = side + (free - line.height - aboveGap - below) / 2;
    return {
      phone,
      globe: { x: width / 2, y: top + line.height + aboveGap + below / 2 },
      share: below / height,
      line: { left: (width - line.width) / 2, top },
    };
  }
  const size = Math.min(wide, free);
  return {
    phone,
    globe: { x: width / 2, y },
    share: size / height,
    line: null,
  };
}
