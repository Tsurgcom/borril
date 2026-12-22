import {
  bareRows,
  coastWidth,
  dotGap,
  period,
  phoneHeight,
  phoneWidth,
  pitchX,
  pitchY,
  radius,
  rowAngle,
  rowCount,
} from "@/components/chat-camera";
import { smallestCell } from "@/components/chat-crowd";
import { steps, tile } from "@/components/chat-tiles";
import { slotSeconds } from "@/components/chat-transcripts";

const number = (value: number) =>
  Number.isInteger(value) ? `${value}.0` : `${value}`;

export const shared = `#version 300 es
precision highp float;
precision highp int;
precision highp sampler2D;

const float PI = 3.14159265358979;
const float R = ${number(radius)};
const float WIDTH = ${number(2 * Math.PI * radius)};
const float ROW_ANGLE = ${number(rowAngle)};
const int ROWS = ${rowCount};
const vec2 PITCH = vec2(${number(pitchX)}, ${number(pitchY)});
const vec2 PHONE = vec2(${number(phoneWidth)}, ${number(phoneHeight)});
const float DOT_GAP = ${number(dotGap)};
const float SLOT =${number(slotSeconds)};
const float PERIOD = ${number(period)};
const float TILE = ${number(tile)};
const int STEPS = ${steps};
const int BARE = ${bareRows};
const float COAST = ${number(coastWidth)};

layout(std140) uniform Scene {
  vec3 uForward;
  float uUnit;
  vec3 uRight;
  float uScale;
  vec3 uUp;
  float uTime;
  vec3 uPos;
  float uReach;
  vec3 uEye;
  float uFade;
  vec3 uLat;
  float uFront;
  vec3 uHomeAt;
  float uPop;
  vec3 uMark;
  float uDim;
  vec2 uRowAt;
  vec2 uTurn;
  vec2 uMiddle;
  vec2 uRes;
  vec2 uHome;
  vec2 uFocus;
};

layout(std140) uniform Palette {
  vec3 uBg;
  vec3 uSea;
  vec3 uCoast;
  vec3 uShine;
  vec3 uShade;
  vec3 uCard;
  vec3 uLine;
  vec3 uPrimary;
  vec3 uPrimaryFg;
  vec3 uSecondary;
  vec3 uSecondaryFg;
  vec3 uMuted;
};

float arrived(float away, float order) {
  return clamp((uFront - away) / (0.3 * uFront) - order, 0.0, 1.0);
}

float beat(float cycles) {
  return uTime * 2.0 * PI * cycles / PERIOD;
}
`;

export const painted = `${shared}
out vec4 outColor;

float border() {
  float edge = min(gl_FragCoord.y, uRes.y - gl_FragCoord.y) / (80.0 * uScale);
  return smoothstep(0.0, 1.0, edge);
}
`;

export const corner = "vec2(gl_VertexID & 1, (gl_VertexID >> 1) & 1)";

export const cells = `
uniform sampler2D uRows;

int cellsIn(int row) {
  return int(texelFetch(uRows, ivec2(clamp(row, 0, ROWS - 1), 0), 0).r + 0.5);
}

float hash(int row, int col) {
  uint h = (uint(row) * 0x9E3779B1u) ^ (uint(col) * 0x85EBCA77u);
  h ^= h >> 15;
  h *= 0x2C1B3C6Du;
  h ^= h >> 12;
  h *= 0x297A2D39u;
  h ^= h >> 15;
  return float(h >> 8) / 16777216.0;
}

vec2 spot(float h, float g, float lit) {
  float pulse = 0.5 + 0.5 * sin(beat(floor(24.0 + 90.0 * g)) + h * 40.0);
  float on = smoothstep(h * 0.95, h * 0.95 + 0.22, lit);
  float glow = on * (0.35 + 0.65 * pulse) * (0.5 + 0.5 * g);
  return vec2(DOT_GAP * uScale * (0.17 + 0.28 * glow), 0.4 + 0.6 * glow);
}
`;

export const activity = `
float activity(vec2 map) {
  float lon = map.x * 2.0 * PI;
  float lat = (map.y - 0.5) * PI;
  float region = 0.5 + 0.25 * sin(9.0 * lon + 3.0 * sin(7.0 * lat)) + 0.25 * sin(13.0 * lat + 2.0 * sin(5.0 * lon));
  float day = 0.5 + 0.5 * sin(lon - 1.1 * sin(lat) + 2.0 - beat(3.0));
  float a = 0.5 + 0.5 * sin(3.0 * lon + 5.0 * lat + 2.0 * region - beat(29.0));
  float b = 0.5 + 0.5 * sin(2.0 * lon - 8.0 * lat + 3.0 * region + 2.0 + beat(23.0));
  float fronts = pow(a, 7.0) + pow(b, 7.0);
  return clamp(0.35 + region * (0.25 + 0.4 * day) + 0.6 * fronts, 0.0, 1.0);
}
`;

const passed = (way: "in" | "out" | "") => `
${way} vec2 vMap;
${way} vec2 vFoot;
${way} vec4 vGrad;
${way} vec4 vShade;
${way} float vAway;
`;

const find = `
uniform sampler2D uLand;
float inside;
float cosI;

float find(vec2 pixel) {
  vec2 at = (pixel - uMiddle) * uUnit;
  vec3 ray = uForward + uRight * at.x + uUp * at.y;
  float stretch = length(ray);
  vec3 d = ray / stretch;
  float b = dot(uPos, d);
  float gone = b * b - uReach;
  inside = gone * stretch / (2.0 * R * uUnit * max(-b, 1.0));
  float t = uReach / max(sqrt(max(gone, 0.0)) - b, 1e-3);
  vec3 n = normalize(uPos + d * t);
  cosI = clamp(-dot(d, n), 0.02, 1.0);
  vAway = length(n - uHomeAt) * R;

  float ring = max(length(n.xz), 1e-4);
  vec3 east = vec3(n.z, 0.0, -n.x) / ring;
  vec3 north = cross(n, east);
  float reach = uUnit * t / stretch;
  vec3 sx = uRight * reach;
  vec3 sy = uUp * -reach;
  sx += d * dot(sx, n) / cosI;
  sy += d * dot(sy, n) / cosI;
  vGrad = vec4(dot(sx, east), -dot(sx, north), dot(sy, east), -dot(sy, north));
  vFoot = vec2(length(vGrad.xz), length(vGrad.yw));

  float lat = uLat.x + asin(clamp(n.y * uLat.z - ring * uLat.y, -1.0, 1.0));
  vMap = vec2(atan(n.x, n.z) / (2.0 * PI) + uTurn.x + uTurn.y, lat / PI + 0.5);
  vec2 texels = vec2(vFoot.x / (WIDTH * max(ring, 0.35)), vFoot.y / (R * PI)) * vec2(textureSize(uLand, 0));
  float coarse = max(texels.x, texels.y);
  float deep = smoothstep(90.0, 14.0, PITCH.x / (vFoot.x * uScale));
  vShade = vec4(deep, pow(1.0 - cosI, 1.6), log2(max(coarse, 1.0)), min(coarse, 1.0));
  return b < 0.0 ? clamp(0.5 + inside, 0.0, 1.0) : 0.0;
}
`;

const surface = `
vec3 surface() {
  float rim = vShade.y;
  float shore = textureLod(uLand, vMap, vShade.z).r;
  float wide = min(COAST * uScale, 0.5 / vShade.w);
  float coast = 1.0 - smoothstep(0.4 * wide, wide, abs(shore - 0.5) / vShade.w);
  return mix(uBg, mix(mix(uBg, uSea, 0.45 + 0.55 * rim), uCoast, coast), vShade.x);
}

vec4 finish(vec3 color) {
  return vec4(color, 1.0) * arrived(vAway, 0.0) * mix(1.0, border(), uFade);
}
`;

const dots = `
${cells}
in float vLit;

bool standing(int row, int col, int cells) {
  if (row < BARE) return false;
  vec2 share = vec2(col * 2 + 1, row * 2 + 1) / vec2(cells * 2, ROWS * 2);
  return texelFetch(uLand, ivec2(share * vec2(textureSize(uLand, 0)) + 2e-4), 0).r > 0.5;
}

float dots(float cosI) {
  vec2 map = vec2(fract(vMap.x), vMap.y);
  vec2 foot = vFoot;
  vec4 grad = vGrad;
  float gap = DOT_GAP * uScale;
  float rowAt = map.y * float(ROWS);
  float arc = WIDTH / float(cellsIn(int(rowAt)));
  vec2 cell = vec2(arc * cos((map.y - 0.5) * PI), PITCH.y) / (foot * uScale);
  if (min(cell.x, cell.y) > ${number(smallestCell)}) return 0.0;
  vec2 level = clamp(log2(gap * foot / vec2(arc, PITCH.y)), 0.0, 4.99);
  vec2 size = exp2(floor(level));
  float j = max(0.0, floor((rowAt - 0.5) / size.y + 0.5));
  int row = min(int(j * size.y), ROWS - 1);
  int cells = cellsIn(row);
  float colAt = map.x * float(cells);
  float k = floor((colAt - 0.5) / size.x + 0.5);
  int col = int(k * size.x);
  col = col >= cells ? col - cells : col;
  if (!standing(row, col, cells)) return 0.0;
  vec2 off = vec2((colAt - 0.5 - k * size.x) * WIDTH / float(cells), -(rowAt - 0.5 - j * size.y) * PITCH.y);
  float det = grad.x * grad.w - grad.y * grad.z;
  vec2 px = vec2(off.x * grad.w - off.y * grad.z, off.y * grad.x - off.x * grad.y) / (abs(det) + 1e-6);
  vec2 keep = 1.0 - step(0.25, fract(vec2(k, j) * 0.5)) * fract(level);
  float lit = min(1.0, vLit + 0.3 * vShade.y * vShade.y);
  float h = hash(row, col);
  vec2 one = spot(h, hash(col + 71, row), lit);
  float r = one.x * sqrt(keep.x * keep.y) * arrived(vAway, h);
  float ink = clamp(r - length(px) + 0.5, 0.0, 1.0) * min(1.0, r) * one.y;
  return mix(0.1 + lit * 0.4, ink, smoothstep(0.03, 0.09, cosI));
}
`;

export const surfaceVertex = (through: boolean) => `${shared}
layout(location = 0) in uvec2 tile;
out float vLit;
${passed(through ? "out" : "")}
${find}
${activity}
void main() {
  int id = gl_VertexID % ((STEPS + 1) * (STEPS + 1));
  ivec2 at = ivec2(id % (STEPS + 1), id / (STEPS + 1));
  vec2 p = (vec2(tile) + vec2(at) / float(STEPS)) * TILE * uScale;
  vec2 pixel = vec2(p.x, uRes.y - p.y);
  gl_Position = vec4(pixel * 2.0 / uRes - 1.0, 0.0, 1.0);
  find(pixel);
  vLit = activity(vMap);
}
`;

export const edgeFragment = `${painted}
${passed("")}
${find}
${surface}
${dots}
void main() {
  float alpha = find(gl_FragCoord.xy);
  vec3 color = mix(surface(), uPrimary, dots(cosI));
  color = mix(color, uLine, clamp(1.6 * uScale - inside, 0.0, 1.0) * vShade.x);
  outColor = finish(color) * alpha;
}
`;

export const innerFragment = (dotted: boolean) => `${painted}
uniform sampler2D uLand;
${passed("in")}
${surface}
${dotted ? dots : ""}
void main() {
  vec3 color = surface();
  ${dotted ? "color = mix(color, uPrimary, dots(1.0));" : ""}
  outColor = finish(color);
}
`;

export const markVertex = `${shared}
out vec2 vAt;
void main() {
  vAt = (${corner} * 2.0 - 1.0) * 9.5;
  vec2 p = (uMark.xy + vAt * uScale) / uRes;
  gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0);
}
`;

export const markFragment = `${painted}
in vec2 vAt;
void main() {
  float mark = length(vAt);
  vec3 color = mix(uBg, uPrimary, clamp(5.5 - mark, 0.0, 1.0));
  float shown = clamp(8.5 - mark, 0.0, 1.0) * uMark.z;
  outColor = vec4(color, 1.0) * shown * mix(1.0, border(), uFade);
}
`;
