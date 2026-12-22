import { type Kit, makeKit } from "@/components/chat-kit";
import { readPalette } from "@/components/chat-palette";
import { Planet } from "@/components/chat-planet";
import type { Globe } from "@/components/chat-scene";
import { Sketch, type SketchEvents } from "@/components/chat-sketch";
import type { Work } from "@/components/chat-work";

const drawnInSoftware = /swiftshader|llvmpipe|softpipe|software|basic render/i;

function inSoftware(gl: WebGL2RenderingContext) {
  const about = gl.getExtension("WEBGL_debug_renderer_info");
  const name = about ? about.UNMASKED_RENDERER_WEBGL : gl.RENDERER;
  return drawnInSoftware.test(gl.getParameter(name));
}

export function* setUp(
  node: HTMLElement,
  canvas: HTMLCanvasElement,
  known: Kit | null,
  plain: boolean,
  events: SketchEvents,
): Work<{ kit: Kit; globe: Globe }> {
  const palette = readPalette(node);
  const gl = plain
    ? null
    : canvas.getContext("webgl2", {
        antialias: false,
        depth: false,
        stencil: false,
        powerPreference: "low-power",
        failIfMajorPerformanceCaveat: true,
      });
  yield;
  if (gl) {
    const fence = gl.fenceSync(gl.SYNC_GPU_COMMANDS_COMPLETE, 0);
    gl.flush();
    const kit = known ?? (yield* makeKit(node));
    const pending = () =>
      fence && gl.getSyncParameter(fence, gl.SYNC_STATUS) === gl.UNSIGNALED;
    while (pending()) yield 16;
    if (inSoftware(gl)) throw new Error("WebGL runs in software");
    yield;
    const planet = new Planet(gl, palette);
    planet.compile();
    yield;
    yield* planet.prepare(kit);
    return { kit, globe: planet };
  }
  const ctx = canvas.getContext("2d");
  if (!ctx) throw new Error("2d");
  const kit = known ?? (yield* makeKit(node));
  const sketch = new Sketch(ctx, kit, palette, events);
  yield* sketch.prepare();
  return { kit, globe: sketch };
}
