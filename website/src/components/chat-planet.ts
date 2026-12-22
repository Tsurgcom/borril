import {
  type Atlas,
  lookupSeconds,
  lookupUnits,
  previewMargin,
} from "@/components/chat-atlas";
import {
  type Cell,
  fromView,
  inner,
  period,
  phoneHeight,
  phoneWidth,
  radius,
  rowAngle,
  smooth,
  tanHalf,
  type Vec,
} from "@/components/chat-camera";
import {
  gather,
  Places,
  phonesInView,
  type Shot,
} from "@/components/chat-crowd";
import type { Land } from "@/components/chat-land";
import { Mesh } from "@/components/chat-mesh";
import { type Palette, tones } from "@/components/chat-palette";
import {
  edgeFragment,
  innerFragment,
  markFragment,
  markVertex,
  surfaceVertex,
} from "@/components/chat-shader";
import {
  bottomFragment,
  farFragment,
  logFragment,
  near,
  phoneVertex,
  topFragment,
} from "@/components/chat-shader-phone";
import { loadTextures, textureNames } from "@/components/chat-textures";
import { steps, Tiles } from "@/components/chat-tiles";
import type { Work } from "@/components/chat-work";

export type Scene = Shot & {
  time: number;
  scale: number;
  pop: number;
  focus: Cell;
  dim: number;
};

const sources = {
  log: [phoneVertex(true), logFragment],
  top: [phoneVertex(true), topFragment],
  bottom: [phoneVertex(true), bottomFragment],
  far: [phoneVertex(false), farFragment],
  edge: [surfaceVertex(false), edgeFragment],
  dotted: [surfaceVertex(true), innerFragment(true)],
  plain: [surfaceVertex(true), innerFragment(false)],
  mark: [markVertex, markFragment],
} as const;

type Name = keyof typeof sources;

const names = Object.keys(sources) as Name[];

const spans: Partial<Record<Name, [number, number]>> = {
  far: [0, phoneHeight],
  log: [60, 568],
  top: [0, 70],
  bottom: [568, phoneHeight],
};

const cost = {
  shown: 1.9e-5,
  edge: 0.052,
  dotted: 0.03,
  plain: 0.013,
  far: 2.8e-5,
  near: 1.5e-5,
};

type Layer = { places: Places; mesh: Mesh; programs: Name[] };

const drawnInSoftware = /swiftshader|llvmpipe|softpipe|software|basic render/i;

function compile(gl: WebGL2RenderingContext, name: Name) {
  const program = gl.createProgram();
  const [vertex, fragment] = sources[name];
  for (const [type, source] of [
    [gl.VERTEX_SHADER, vertex],
    [gl.FRAGMENT_SHADER, fragment],
  ] as const) {
    const shader = gl.createShader(type);
    if (!shader) throw new Error("shader");
    gl.shaderSource(shader, source);
    gl.compileShader(shader);
    gl.attachShader(program, shader);
  }
  gl.linkProgram(program);
  return program;
}

function markOn(
  { frame, home, middle, scale, stage }: Scene,
  height: number,
): Vec {
  const at = fromView(frame, home);
  const way: Vec = [
    at[0] * radius - frame.position[0],
    at[1] * radius - frame.position[1],
    at[2] * radius - frame.position[2],
  ];
  const pixel = (2 * tanHalf * inner(way, frame.forward)) / stage.height;
  const facing = -inner(at, way) / Math.hypot(...way);
  const tall = phoneHeight / pixel;
  return [
    (middle.x + inner(way, frame.right) / pixel) * scale,
    height + (inner(way, frame.up) / pixel - middle.y) * scale,
    smooth(0.02, 0.16, facing) * (1 - smooth(9, 24, tall)),
  ];
}

export class Planet {
  software = false;
  load = 25;
  private gl: WebGL2RenderingContext;
  private programs = new Map<Name, WebGLProgram>();
  private patient: KHR_parallel_shader_compile | null;
  private land: Land | null = null;
  private tiles = new Tiles();
  private far = new Places();
  private near = new Places();
  private sent = new Uint32Array(0);
  private grid: Mesh;
  private quad: Mesh;
  private scene = new Float32Array(44);
  private sceneBuffer: WebGLBuffer;
  private paletteBuffer: WebGLBuffer;

  constructor(
    readonly canvas: HTMLCanvasElement,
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
    this.patient = gl.getExtension("KHR_parallel_shader_compile");
    this.sceneBuffer = this.uniforms(0, this.scene.byteLength);
    this.paletteBuffer = this.uniforms(1, tones.length * 16);
    this.grid = new Mesh(gl, steps);
    this.quad = new Mesh(gl, 1);
    gl.bindBuffer(gl.ARRAY_BUFFER, gl.createBuffer());
    gl.enableVertexAttribArray(0);
    gl.blendFunc(gl.ONE, gl.ONE_MINUS_SRC_ALPHA);
    this.setPalette(palette);
  }

  compile() {
    for (const name of names) this.programs.set(name, compile(this.gl, name));
  }

  *fill(atlas: Atlas, land: Land): Work<void> {
    yield* loadTextures(this.gl, atlas, land);
    this.land = land;
  }

  get compiled() {
    const { gl, patient } = this;
    if (!patient || gl.isContextLost()) return true;
    return [...this.programs.values()].every((program) =>
      gl.getProgramParameter(program, patient.COMPLETION_STATUS_KHR),
    );
  }

  *prepare(atlas: Atlas): Work<void> {
    const { gl } = this;
    const about = gl.getExtension("WEBGL_debug_renderer_info");
    const renderer = gl.getParameter(
      about ? about.UNMASKED_RENDERER_WEBGL : gl.RENDERER,
    );
    this.software = drawnInSoftware.test(renderer);
    for (const [name, program] of this.programs) {
      if (!gl.getProgramParameter(program, gl.LINK_STATUS)) {
        const logs = (gl.getAttachedShaders(program) ?? []).map((shader) =>
          gl.getShaderInfoLog(shader),
        );
        throw new Error(logs.join("\n") || "Shader did not link");
      }
      // biome-ignore lint/correctness/useHookAtTopLevel: a WebGL call
      gl.useProgram(program);
      for (const [i, block] of ["Scene", "Palette"].entries()) {
        const index = gl.getUniformBlockIndex(program, block);
        if (index !== gl.INVALID_INDEX) {
          gl.uniformBlockBinding(program, index, i);
        }
      }
      const at = (uniform: string) => gl.getUniformLocation(program, uniform);
      for (const [unit, texture] of textureNames.entries()) {
        gl.uniform1i(at(texture), unit);
      }
      gl.uniform2f(at("uSpan"), ...(spans[name] ?? [0, 0]));
      gl.uniform1f(at("uLookupSeconds"), lookupSeconds);
      gl.uniform1f(at("uLookupUnits"), lookupUnits);
      gl.uniform1f(at("uMargin"), previewMargin);
      gl.uniform3f(at("uPlaceholder"), ...atlas.placeholder);
      yield;
    }
  }

  private uniforms(binding: number, size: number) {
    const { gl } = this;
    const buffer = gl.createBuffer();
    gl.bindBufferBase(gl.UNIFORM_BUFFER, binding, buffer);
    gl.bufferData(gl.UNIFORM_BUFFER, size, gl.DYNAMIC_DRAW);
    return buffer;
  }

  setPalette(palette: Palette) {
    const { gl } = this;
    const colors = tones.flatMap((tone) => [...palette[tone], 0]);
    gl.bindBuffer(gl.UNIFORM_BUFFER, this.paletteBuffer);
    gl.bufferSubData(gl.UNIFORM_BUFFER, 0, new Float32Array(colors));
  }

  private setScene(scene: Scene, mark: Vec) {
    const { gl } = this;
    const { frame, middle, time, scale, home, pop, front, focus, dim } = scene;
    const { position, altitude, forward, right, up } = frame;
    const { lat, lon } = frame.view;
    const reach = altitude * (2 * radius + altitude);
    const rowAt = (lat + Math.PI / 2) / rowAngle;
    const row = Math.floor(rowAt);
    const turn = lon / (2 * Math.PI) - Math.floor(lon / (2 * Math.PI));
    const coarse = Math.floor(turn * 4096) / 4096;
    const { width, height } = this.canvas;
    const eye: Vec = [
      position[0],
      position[1] - radius * Math.sin(lat),
      position[2] - radius * Math.cos(lat),
    ];
    const fade = smooth(1, 1.4, radius / (Math.sqrt(reach) * tanHalf));
    this.scene.set([
      ...[...forward, (2 * tanHalf) / height],
      ...[...right, scale],
      ...[...up, time % period],
      ...[...position, reach],
      ...[...eye, fade],
      ...[lat, Math.sin(lat), Math.cos(lat), front],
      ...[...fromView(frame, home), pop],
      ...[...mark, dim],
      ...[row, rowAt - row, coarse, turn - coarse],
      ...[middle.x * scale, height - middle.y * scale],
      ...[width, height],
      ...[home.row, home.col, focus.row, focus.col],
    ]);
    gl.bindBuffer(gl.UNIFORM_BUFFER, this.sceneBuffer);
    gl.bufferSubData(gl.UNIFORM_BUFFER, 0, this.scene);
  }

  private use(name: Name) {
    const program = this.programs.get(name);
    // biome-ignore lint/correctness/useHookAtTopLevel: a WebGL call
    if (program) this.gl.useProgram(program);
  }

  private send(layers: Layer[]) {
    const { gl } = this;
    const total = layers.reduce(
      (sum, { places, mesh }) => sum + places.count * mesh.corners,
      0,
    );
    if (total > this.sent.length) this.sent = new Uint32Array(total * 2);
    const { sent } = this;
    let at = 0;
    for (const { places, mesh } of layers) {
      const { spots, count } = places;
      for (let i = 0; i < count; i++) {
        for (let n = 0; n < mesh.corners; n++) sent[at++] = spots[i];
      }
    }
    gl.bufferData(gl.ARRAY_BUFFER, sent.subarray(0, total), gl.DYNAMIC_DRAW);
  }

  private crowd(scene: Scene, land: Land) {
    const { far, near: close, tiles } = this;
    const { scale, stage } = scene;
    let covered = 0;
    far.count = 0;
    close.count = 0;
    if (phonesInView(scene)) {
      gather(scene, land, (spots, nearest, widest) => {
        covered += (spots.length * phoneWidth * phoneHeight) / nearest / widest;
        if (nearest * 0.9 * near.from < scale) close.add(spots);
        if (widest * 1.8 * near.to > scale) far.add(spots);
      });
    }
    const area = stage.width * stage.height;
    const most = 0.76 * area;
    const each = far.count > close.count ? cost.far : cost.near;
    this.load =
      area * cost.shown +
      tiles.edge.count * cost.edge +
      tiles.dotted.count * cost.dotted +
      tiles.plain.count * cost.plain +
      Math.min(most, covered) * each;
  }

  draw(scene: Scene) {
    const { gl, canvas, tiles, land, grid, quad } = this;
    if (!land || gl.isContextLost()) return;
    const mark = markOn(scene, canvas.height);
    this.setScene(scene, mark);
    tiles.lay(scene);
    this.crowd(scene, land);

    const layers: Layer[] = [
      { places: tiles.edge, mesh: grid, programs: ["edge"] },
      { places: tiles.plain, mesh: grid, programs: ["plain"] },
      { places: tiles.dotted, mesh: grid, programs: ["dotted"] },
      { places: this.far, mesh: quad, programs: ["far"] },
      { places: this.near, mesh: quad, programs: ["log", "top", "bottom"] },
    ];
    this.send(layers);
    gl.viewport(0, 0, canvas.width, canvas.height);
    gl.clear(gl.COLOR_BUFFER_BIT);
    gl.disable(gl.BLEND);
    let start = 0;
    for (const { places, mesh, programs } of layers) {
      if (mesh === quad) gl.enable(gl.BLEND);
      if (!places.count) continue;
      const size = mesh.hold(places.count);
      gl.vertexAttribIPointer(0, 2, gl.UNSIGNED_SHORT, 0, start);
      start += places.count * mesh.corners * 4;
      for (const name of programs) {
        this.use(name);
        gl.drawElements(gl.TRIANGLES, size, gl.UNSIGNED_INT, 0);
      }
    }
    if (mark[2] > 0) {
      this.use("mark");
      gl.drawArrays(gl.TRIANGLE_STRIP, 0, 4);
    }
  }
}
