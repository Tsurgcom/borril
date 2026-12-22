import { type Atlas, buildAtlas } from "@/components/chat-atlas";
import { buildLand, type Land } from "@/components/chat-land";
import {
  type Layout,
  layOut,
  phoneFonts,
  pillWidths,
} from "@/components/chat-layout";
import { readPalette } from "@/components/chat-palette";
import { Planet } from "@/components/chat-planet";
import type { Work } from "@/components/chat-work";

export type Kit = {
  layouts: Layout[];
  pills: number[];
  atlas: Atlas;
  land: Land;
};

export function* makeKit(node: HTMLElement): Work<Kit> {
  const style = getComputedStyle(node);
  const fonts = phoneFonts(
    style.fontFamily,
    style.getPropertyValue("--font-jetbrains").trim() || "monospace",
  );
  const ctx = document.createElement("canvas").getContext("2d");
  if (!ctx) throw new Error("2d");
  const layouts = yield* layOut(ctx, fonts);
  const pills = pillWidths(ctx, fonts);
  yield;
  const atlas = yield* buildAtlas(layouts, pills, fonts);
  yield;
  const land = yield* buildLand();
  return { layouts, pills, atlas, land };
}

export function* setUp(
  node: HTMLElement,
  canvas: HTMLCanvasElement,
  known: Kit | null,
): Work<{ kit: Kit; planet: Planet }> {
  const planet = new Planet(canvas, readPalette(node));
  yield;
  planet.compile();
  yield;
  const kit = known ?? (yield* makeKit(node));
  yield* planet.fill(kit.atlas, kit.land);
  while (!planet.compiled) yield 16;
  yield* planet.prepare(kit.atlas);
  return { kit, planet };
}
