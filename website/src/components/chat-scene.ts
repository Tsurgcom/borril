import {
  type Cell,
  fromView,
  inner,
  phoneHeight,
  radius,
  smooth,
  tanHalf,
  type Vec,
} from "@/components/chat-camera";
import type { Shot } from "@/components/chat-crowd";
import type { Palette } from "@/components/chat-palette";

export type Scene = Shot & {
  time: number;
  scale: number;
  pop: number;
  focus: Cell;
  dim: number;
};

export type Globe = {
  readonly power: number;
  readonly load: number;
  readonly busy: boolean;
  setPalette: (palette: Palette) => void;
  draw: (scene: Scene) => void | Promise<void>;
  dispose?: () => void;
};

export const sizeOf = ({ stage, scale }: Scene) => ({
  width: Math.max(1, Math.round(stage.width * scale)),
  height: Math.max(1, Math.round(stage.height * scale)),
});

export function fit(canvas: HTMLCanvasElement, scene: Scene) {
  const { width, height } = sizeOf(scene);
  if (canvas.width !== width) canvas.width = width;
  if (canvas.height !== height) canvas.height = height;
}

export function borderFade({ frame }: Scene) {
  const { altitude } = frame;
  const reach = Math.sqrt(altitude * (2 * radius + altitude));
  return smooth(1, 1.4, radius / (reach * tanHalf));
}

export function markOn({ frame, home, middle, stage }: Scene) {
  const at = fromView(frame, home);
  const way: Vec = [
    at[0] * radius - frame.position[0],
    at[1] * radius - frame.position[1],
    at[2] * radius - frame.position[2],
  ];
  const pixel = (2 * tanHalf * inner(way, frame.forward)) / stage.height;
  const facing = -inner(at, way) / Math.hypot(...way);
  const tall = phoneHeight / pixel;
  return {
    x: middle.x + inner(way, frame.right) / pixel,
    y: middle.y - inner(way, frame.up) / pixel,
    shown: smooth(0.02, 0.16, facing) * (1 - smooth(9, 24, tall)),
  };
}
