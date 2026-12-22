import {
  type Atlas,
  lookupSeconds,
  lookupUnits,
  previewMargin,
  previewWidth,
} from "@/components/chat-atlas";
import {
  type Cell,
  cellsInRow,
  type Frame,
  period,
  phoneHeight,
  phoneWidth,
  pitchX,
  pitchY,
  radius,
  rowAngle,
  rowCount,
  smooth,
  tanHalf,
  type Vec,
} from "@/components/chat-camera";
import { type Land, landHeight, landWidth } from "@/components/chat-land";
import { fragmentSource, vertexSource } from "@/components/chat-shader";
import { slotSeconds } from "@/components/chat-transcripts";

export type Palette = Record<
  | "uBg"
  | "uSea"
  | "uGround"
  | "uRim"
  | "uShine"
  | "uShade"
  | "uCard"
  | "uLine"
  | "uPrimary"
  | "uPrimaryFg"
  | "uSecondary"
  | "uSecondaryFg"
  | "uMuted",
  Vec
>;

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
    uBg: over(["background"]),
    uSea: over(["background", "primary"], 0.14),
    uGround: over(["background", "primary"], 0.26),
    uRim: over(["background", "primary"], 0.42),
    uShine: bright ? light : dark,
    uShade: bright ? dark : light,
    uCard: over(["card"]),
    uLine: over(["card", "border"]),
    uPrimary: over(["primary"]),
    uPrimaryFg: over(["primary-foreground"]),
    uSecondary: over(["secondary"]),
    uSecondaryFg: over(["secondary-foreground"]),
    uMuted: over(["muted-foreground"]),
  };
}

function compile(gl: WebGL2RenderingContext) {
  const program = gl.createProgram();
  for (const [type, source] of [
    [gl.VERTEX_SHADER, vertexSource],
    [gl.FRAGMENT_SHADER, fragmentSource],
  ] as const) {
    const shader = gl.createShader(type);
    if (!shader) throw new Error("shader");
    gl.shaderSource(shader, source);
    gl.compileShader(shader);
    gl.attachShader(program, shader);
  }
  gl.bindAttribLocation(program, 0, "corner");
  gl.linkProgram(program);
  if (!gl.getProgramParameter(program, gl.LINK_STATUS)) {
    const [, fragment] = gl.getAttachedShaders(program) ?? [];
    throw new Error(
      (fragment && gl.getShaderInfoLog(fragment)) || "Shader did not link",
    );
  }
  return program;
}

export type Scene = {
  frame: Frame;
  middle: { x: number; y: number };
  time: number;
  scale: number;
  home: Cell;
  pop: number;
  front: number;
  focus: Cell;
  dim: number;
};

function fromView({ view }: Frame, { lat, lon }: Cell): Vec {
  const across = Math.cos(lat);
  const turn = lon - view.lon;
  return [across * Math.sin(turn), Math.sin(lat), across * Math.cos(turn)];
}

const inner = (a: Vec, b: Vec) => a[0] * b[0] + a[1] * b[1] + a[2] * b[2];

export class Planet {
  private gl: WebGL2RenderingContext;
  private program: WebGLProgram;
  private places = new Map<string, WebGLUniformLocation | null>();
  private units = 0;

  constructor(
    readonly canvas: HTMLCanvasElement,
    atlas: Atlas,
    land: Land,
    palette: Palette,
  ) {
    const gl = canvas.getContext("webgl2", {
      antialias: false,
      depth: false,
      stencil: false,
      powerPreference: "low-power",
    });
    if (!gl) throw new Error("WebGL2 is not available");
    this.gl = gl;
    this.program = compile(gl);
    // biome-ignore lint/correctness/useHookAtTopLevel: a WebGL call
    gl.useProgram(this.program);
    gl.bindBuffer(gl.ARRAY_BUFFER, gl.createBuffer());
    gl.bufferData(
      gl.ARRAY_BUFFER,
      new Float32Array([-1, -1, 3, -1, -1, 3]),
      gl.STATIC_DRAW,
    );
    gl.enableVertexAttribArray(0);
    gl.vertexAttribPointer(0, 2, gl.FLOAT, false, 0, 0);
    this.upload(atlas, land);
    gl.uniform1f(this.at("uR"), radius);
    gl.uniform1f(this.at("uWidth"), 2 * Math.PI * radius);
    gl.uniform1f(this.at("uRowAngle"), rowAngle);
    gl.uniform1i(this.at("uRowCount"), rowCount);
    gl.uniform2f(this.at("uPitch"), pitchX, pitchY);
    gl.uniform2f(this.at("uPhone"), phoneWidth, phoneHeight);
    gl.uniform1f(this.at("uSlot"), slotSeconds);
    gl.uniform1f(this.at("uPeriod"), period);
    gl.uniform1i(this.at("uChats"), atlas.count);
    gl.uniform1f(this.at("uTanHalf"), tanHalf);
    gl.uniform1f(this.at("uLookupSeconds"), lookupSeconds);
    gl.uniform1f(this.at("uLookupUnits"), lookupUnits);
    gl.uniform1f(this.at("uMargin"), previewMargin);
    gl.uniform3f(this.at("uPlaceholder"), ...atlas.placeholder);
    this.setPalette(palette);
  }

  private at(name: string) {
    let place = this.places.get(name);
    if (place === undefined) {
      place = this.gl.getUniformLocation(this.program, name);
      this.places.set(name, place);
    }
    return place;
  }

  private bind(name: string, target: number, smooth: boolean) {
    const gl = this.gl;
    gl.activeTexture(gl.TEXTURE0 + this.units);
    gl.bindTexture(target, gl.createTexture());
    gl.uniform1i(this.at(name), this.units);
    this.units += 1;
    const filter = smooth ? gl.LINEAR : gl.NEAREST;
    gl.texParameteri(target, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
    gl.texParameteri(target, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
    gl.texParameteri(target, gl.TEXTURE_MIN_FILTER, filter);
    gl.texParameteri(target, gl.TEXTURE_MAG_FILTER, filter);
  }

  private upload(atlas: Atlas, land: Land) {
    const gl = this.gl;
    const flat = gl.TEXTURE_2D;
    const layers = gl.TEXTURE_2D_ARRAY;
    const byte = gl.UNSIGNED_BYTE;
    gl.pixelStorei(gl.UNPACK_ALIGNMENT, 1);

    this.bind("uText", flat, true);
    gl.texImage2D(flat, 0, gl.R8, gl.RED, byte, atlas.text);
    gl.generateMipmap(flat);
    gl.texParameteri(flat, gl.TEXTURE_MIN_FILTER, gl.LINEAR_MIPMAP_LINEAR);

    this.bind("uPreviews", layers, true);
    gl.texImage3D(
      layers,
      0,
      gl.RGBA8,
      previewWidth,
      atlas.previewHeight,
      atlas.count,
      0,
      gl.RGBA,
      byte,
      atlas.previews,
    );
    gl.generateMipmap(layers);
    gl.texParameteri(layers, gl.TEXTURE_MIN_FILTER, gl.LINEAR_MIPMAP_LINEAR);
    const sharp = gl.getExtension("EXT_texture_filter_anisotropic");
    if (sharp) {
      const most = gl.getParameter(sharp.MAX_TEXTURE_MAX_ANISOTROPY_EXT);
      gl.texParameterf(
        layers,
        sharp.TEXTURE_MAX_ANISOTROPY_EXT,
        Math.min(4, most),
      );
    }

    const data = (
      name: string,
      format: [number, number, number],
      width: number,
      height: number,
      pixels: ArrayBufferView,
      smooth = false,
    ) => {
      this.bind(name, flat, smooth);
      const [inside, outside, type] = format;
      gl.texImage2D(flat, 0, inside, width, height, 0, outside, type, pixels);
    };
    const rows = Float32Array.from({ length: rowCount }, (_, row) =>
      cellsInRow(row),
    );
    data(
      "uEvents",
      [gl.RGBA32F, gl.RGBA, gl.FLOAT],
      atlas.eventsWidth,
      atlas.count,
      atlas.events,
    );
    data(
      "uLookup",
      [gl.RGBA8, gl.RGBA, byte],
      atlas.lookupWidth,
      atlas.count,
      atlas.lookup,
    );
    data("uRows", [gl.R32F, gl.RED, gl.FLOAT], rowCount, 1, rows);
    data(
      "uLand",
      [gl.R8, gl.RED, byte],
      landWidth,
      landHeight,
      land.mask,
      true,
    );
    gl.generateMipmap(flat);
    gl.texParameteri(flat, gl.TEXTURE_MIN_FILTER, gl.LINEAR_MIPMAP_LINEAR);
    gl.texParameteri(flat, gl.TEXTURE_WRAP_S, gl.REPEAT);
  }

  private mark({ frame, home, middle, scale }: Scene): Vec {
    const { height } = this.canvas;
    const at = fromView(frame, home);
    const way: Vec = [
      at[0] * radius - frame.position[0],
      at[1] * radius - frame.position[1],
      at[2] * radius - frame.position[2],
    ];
    const depth = inner(way, frame.forward);
    const pixel = (2 * tanHalf * depth) / height;
    const facing = -inner(at, way) / Math.hypot(...way);
    const tall = phoneHeight / pixel / scale;
    return [
      middle.x * scale + inner(way, frame.right) / pixel,
      height - middle.y * scale + inner(way, frame.up) / pixel,
      smooth(0.02, 0.16, facing) * (1 - smooth(9, 24, tall)),
    ];
  }

  setPalette(palette: Palette) {
    for (const [name, color] of Object.entries(palette)) {
      this.gl.uniform3f(this.at(name), ...color);
    }
  }

  draw(scene: Scene) {
    const { frame, middle, time, scale, home, pop, front, focus, dim } = scene;
    const gl = this.gl;
    if (gl.isContextLost()) return;
    const { width, height } = this.canvas;
    const { lat, lon } = frame.view;
    gl.viewport(0, 0, width, height);
    gl.uniform2f(this.at("uRes"), width, height);
    gl.uniform1f(this.at("uScale"), scale);
    gl.uniform3f(this.at("uPos"), ...frame.position);
    gl.uniform1f(this.at("uAlt"), frame.altitude);
    gl.uniform3f(this.at("uForward"), ...frame.forward);
    gl.uniform3f(this.at("uRight"), ...frame.right);
    gl.uniform3f(this.at("uUp"), ...frame.up);
    gl.uniform3f(this.at("uLat"), lat, Math.sin(lat), Math.cos(lat));
    const rowAt = (lat + Math.PI / 2) / rowAngle;
    const row = Math.floor(rowAt);
    gl.uniform2f(this.at("uRowAt"), row, rowAt - row);
    const turn = lon / (2 * Math.PI) - Math.floor(lon / (2 * Math.PI));
    const coarse = Math.floor(turn * 4096) / 4096;
    gl.uniform2f(this.at("uTurn"), coarse, turn - coarse);
    gl.uniform2f(
      this.at("uMiddle"),
      middle.x * scale,
      height - middle.y * scale,
    );
    gl.uniform1f(this.at("uTime"), time % period);
    gl.uniform2i(this.at("uHome"), home.row, home.col);
    gl.uniform3f(this.at("uHomeAt"), ...fromView(frame, home));
    gl.uniform1f(this.at("uPop"), pop);
    gl.uniform1f(this.at("uFront"), front);
    gl.uniform3f(this.at("uMark"), ...this.mark(scene));
    gl.uniform2i(this.at("uFocus"), focus.row, focus.col);
    gl.uniform1f(this.at("uDim"), dim);
    gl.drawArrays(gl.TRIANGLES, 0, 3);
  }
}
