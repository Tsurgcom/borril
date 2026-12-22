import type { Atlas } from "@/components/chat-atlas";
import {
  bandCells,
  bandRows,
  direction,
  type Frame,
  fovY,
  period,
  phoneHeight,
  phoneWidth,
  pitchX,
  pitchY,
  radius,
  rowAngle,
  rowCount,
  transcriptCount,
} from "@/components/chat-camera";
import { fragmentSource, vertexSource } from "@/components/chat-shader";
import { slotSeconds } from "@/components/chat-transcripts";

export type Palette = Record<
  | "bg"
  | "card"
  | "border"
  | "primary"
  | "primaryFg"
  | "secondary"
  | "secondaryFg"
  | "muted",
  [number, number, number]
>;

function rgba(ctx: CanvasRenderingContext2D, value: string) {
  ctx.clearRect(0, 0, 1, 1);
  ctx.fillStyle = "#000";
  ctx.fillStyle = value;
  ctx.fillRect(0, 0, 1, 1);
  const [r = 0, g = 0, b = 0, a = 255] = ctx.getImageData(0, 0, 1, 1).data;
  return [r / 255, g / 255, b / 255, a / 255] as const;
}

export function readPalette(node: HTMLElement): Palette {
  const style = getComputedStyle(node);
  const ctx = document
    .createElement("canvas")
    .getContext("2d", { willReadFrequently: true });
  const token = (name: string) => {
    const value = style.getPropertyValue(`--color-fd-${name}`).trim();
    return ctx ? rgba(ctx, value) : ([0.5, 0.5, 0.5, 1] as const);
  };
  const solid = (name: string): [number, number, number] => {
    const [r, g, b] = token(name);
    return [r, g, b];
  };
  const card = solid("card");
  const [br, bg, bb, ba] = token("border");
  return {
    bg: solid("background"),
    card,
    border: [
      card[0] + (br - card[0]) * ba,
      card[1] + (bg - card[1]) * ba,
      card[2] + (bb - card[2]) * ba,
    ],
    primary: solid("primary"),
    primaryFg: solid("primary-foreground"),
    secondary: solid("secondary"),
    secondaryFg: solid("secondary-foreground"),
    muted: solid("muted-foreground"),
  };
}

function compile(gl: WebGL2RenderingContext, type: number, source: string) {
  const shader = gl.createShader(type);
  if (!shader) throw new Error("shader");
  gl.shaderSource(shader, source);
  gl.compileShader(shader);
  if (!gl.getShaderParameter(shader, gl.COMPILE_STATUS)) {
    throw new Error(gl.getShaderInfoLog(shader) ?? "shader");
  }
  return shader;
}

export type Reveal = { lat: number; lon: number; angle: number };

export class Planet {
  private gl: WebGL2RenderingContext;
  private program: WebGLProgram;
  private uniforms = new Map<string, WebGLUniformLocation | null>();
  private atlasSize: [number, number] = [1, 1];
  private placeholder: [number, number, number] = [0, 0, 0];
  private palette: Palette | null = null;

  constructor(readonly canvas: HTMLCanvasElement) {
    const gl = canvas.getContext("webgl2", {
      antialias: false,
      depth: false,
      stencil: false,
      premultipliedAlpha: true,
      alpha: true,
      powerPreference: "low-power",
    });
    if (!gl) throw new Error("webgl2");
    this.gl = gl;
    const program = gl.createProgram();
    gl.attachShader(program, compile(gl, gl.VERTEX_SHADER, vertexSource));
    gl.attachShader(program, compile(gl, gl.FRAGMENT_SHADER, fragmentSource));
    gl.bindAttribLocation(program, 0, "corner");
    gl.linkProgram(program);
    if (!gl.getProgramParameter(program, gl.LINK_STATUS)) {
      throw new Error(gl.getProgramInfoLog(program) ?? "link");
    }
    this.program = program;
    this.activate();
    const buffer = gl.createBuffer();
    gl.bindBuffer(gl.ARRAY_BUFFER, buffer);
    gl.bufferData(
      gl.ARRAY_BUFFER,
      new Float32Array([-1, -1, 3, -1, -1, 3]),
      gl.STATIC_DRAW,
    );
    gl.enableVertexAttribArray(0);
    gl.vertexAttribPointer(0, 2, gl.FLOAT, false, 0, 0);

    const bands = new Float32Array(Math.ceil(rowCount / bandRows));
    for (let i = 0; i < bands.length; i++) bands[i] = bandCells(i * bandRows);
    this.texture(2, "uBands", () => {
      gl.texImage2D(
        gl.TEXTURE_2D,
        0,
        gl.R32F,
        bands.length,
        1,
        0,
        gl.RED,
        gl.FLOAT,
        bands,
      );
    });
    gl.uniform1f(this.at("uR"), radius);
    gl.uniform1f(this.at("uRowAngle"), rowAngle);
    gl.uniform1i(this.at("uRows"), rowCount);
    gl.uniform1i(this.at("uBandRows"), bandRows);
    gl.uniform2f(this.at("uPitch"), pitchX, pitchY);
    gl.uniform2f(this.at("uPhone"), phoneWidth, phoneHeight);
    gl.uniform1f(this.at("uSlot"), slotSeconds);
    gl.uniform1f(this.at("uPeriod"), period);
    gl.uniform1i(this.at("uCount"), transcriptCount);
    gl.uniform1f(this.at("uTanHalf"), Math.tan(fovY / 2));
  }

  private activate() {
    const select = "useProgram" as const;
    this.gl[select](this.program);
  }

  private at(name: string) {
    if (!this.uniforms.has(name)) {
      this.uniforms.set(name, this.gl.getUniformLocation(this.program, name));
    }
    return this.uniforms.get(name) ?? null;
  }

  private texture(unit: number, name: string, upload: () => void, mip = false) {
    const gl = this.gl;
    gl.activeTexture(gl.TEXTURE0 + unit);
    gl.bindTexture(gl.TEXTURE_2D, gl.createTexture());
    gl.pixelStorei(gl.UNPACK_ALIGNMENT, 1);
    upload();
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
    gl.texParameteri(
      gl.TEXTURE_2D,
      gl.TEXTURE_MIN_FILTER,
      mip ? gl.LINEAR_MIPMAP_LINEAR : gl.NEAREST,
    );
    gl.texParameteri(
      gl.TEXTURE_2D,
      gl.TEXTURE_MAG_FILTER,
      mip ? gl.LINEAR : gl.NEAREST,
    );
    if (mip) gl.generateMipmap(gl.TEXTURE_2D);
    gl.uniform1i(this.at(name), unit);
  }

  setAtlas(atlas: Atlas) {
    const gl = this.gl;
    this.texture(
      0,
      "uAtlas",
      () => {
        gl.texImage2D(
          gl.TEXTURE_2D,
          0,
          gl.R8,
          atlas.width,
          atlas.height,
          0,
          gl.RED,
          gl.UNSIGNED_BYTE,
          atlas.pixels,
        );
      },
      true,
    );
    this.texture(1, "uData", () => {
      gl.texImage2D(
        gl.TEXTURE_2D,
        0,
        gl.RGBA32F,
        atlas.dataWidth,
        atlas.dataHeight,
        0,
        gl.RGBA,
        gl.FLOAT,
        atlas.data,
      );
    });
    this.atlasSize = [atlas.width, atlas.height];
    this.placeholder = atlas.placeholder;
  }

  setPalette(palette: Palette) {
    this.palette = palette;
  }

  get lost() {
    return this.gl.isContextLost();
  }

  draw(f: Frame, time: number, reveal: Reveal) {
    const gl = this.gl;
    const { width, height } = this.canvas;
    gl.viewport(0, 0, width, height);
    this.activate();
    gl.uniform2f(this.at("uRes"), width, height);
    gl.uniform1f(this.at("uAspect"), width / height);
    gl.uniform3f(this.at("uPos"), ...f.position);
    gl.uniform1f(this.at("uAlt"), f.altitude);
    gl.uniform3f(this.at("uForward"), ...f.forward);
    gl.uniform3f(this.at("uRight"), ...f.right);
    gl.uniform3f(this.at("uUp"), ...f.up);
    gl.uniform1f(this.at("uTime"), ((time % period) + period) % period);
    gl.uniform4f(
      this.at("uReveal"),
      ...direction(reveal.lat, reveal.lon),
      reveal.angle >= Math.PI ? 4 : 2 * Math.sin(reveal.angle / 2),
    );
    gl.uniform2f(this.at("uAtlasSize"), ...this.atlasSize);
    gl.uniform3f(this.at("uPlaceholder"), ...this.placeholder);
    const p = this.palette;
    if (p) {
      gl.uniform3f(this.at("uBg"), ...p.bg);
      gl.uniform3f(this.at("uCard"), ...p.card);
      gl.uniform3f(this.at("uBorder"), ...p.border);
      gl.uniform3f(this.at("uPrimary"), ...p.primary);
      gl.uniform3f(this.at("uPrimaryFg"), ...p.primaryFg);
      gl.uniform3f(this.at("uSecondary"), ...p.secondary);
      gl.uniform3f(this.at("uSecondaryFg"), ...p.secondaryFg);
      gl.uniform3f(this.at("uMuted"), ...p.muted);
    }
    gl.clearColor(0, 0, 0, 0);
    gl.clear(gl.COLOR_BUFFER_BIT);
    gl.drawArrays(gl.TRIANGLES, 0, 3);
  }
}
