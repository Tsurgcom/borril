import type { Vec } from "@/components/chat-camera";

export const tones = [
  "bg",
  "sea",
  "ground",
  "rim",
  "shine",
  "shade",
  "card",
  "line",
  "primary",
  "primaryFg",
  "secondary",
  "secondaryFg",
  "muted",
] as const;

export type Palette = Record<(typeof tones)[number], Vec>;

export function readPalette(node: HTMLElement): Palette {
  const style = getComputedStyle(node);
  const canvas = document.createElement("canvas");
  canvas.width = 1;
  canvas.height = 1;
  const ctx = canvas.getContext("2d", { willReadFrequently: true });
  if (!ctx) throw new Error("2d");
  const over = (names: string[], strength = 1): Vec => {
    ctx.clearRect(0, 0, 1, 1);
    for (const [i, name] of names.entries()) {
      ctx.globalAlpha = i === 0 ? 1 : strength;
      ctx.fillStyle = style.getPropertyValue(`--color-fd-${name}`).trim();
      ctx.fillRect(0, 0, 1, 1);
    }
    const [r = 0, g = 0, b = 0] = ctx.getImageData(0, 0, 1, 1).data;
    return [r / 255, g / 255, b / 255];
  };
  const [light, dark] = [["background"], ["foreground"]].map((name) =>
    over(name),
  );
  const bright = light[1] > dark[1];
  return {
    bg: over(["background"]),
    sea: over(["background", "primary"], 0.14),
    ground: over(["background", "primary"], 0.26),
    rim: over(["background", "primary"], 0.42),
    shine: bright ? light : dark,
    shade: bright ? dark : light,
    card: over(["card"]),
    line: over(["card", "border"]),
    primary: over(["primary"]),
    primaryFg: over(["primary-foreground"]),
    secondary: over(["secondary"]),
    secondaryFg: over(["secondary-foreground"]),
    muted: over(["muted-foreground"]),
  };
}
