import { buildLand, type Land } from "@/components/chat-land";
import {
  type Fonts,
  type Layout,
  layOut,
  phoneFonts,
  pillWidths,
} from "@/components/chat-layout";
import type { Work } from "@/components/chat-work";

export type Kit = {
  fonts: Fonts;
  layouts: Layout[];
  pills: number[];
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
  const land = yield* buildLand();
  return { fonts, layouts, pills, land };
}
