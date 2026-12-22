import { smallestCell } from "@/components/chat-crowd";
import {
  activity,
  cells,
  corner,
  painted,
  shared,
} from "@/components/chat-shader";

const layout = `
const float LINE = 21.0;
const float LOG_TOP = 60.0;
const float LOG_BOTTOM = 556.0;
const float FIELD_TOP = 568.0;
const float FIELD_Y = 588.0;
const float SEND_X = 304.0;

uniform sampler2D uEvents;

vec4 item(int chat, int i, int part) {
  return texelFetch(uEvents, ivec2(i * 4 + part, chat), 0);
}

float writtenHeight(float rows, float progress) {
  float at = progress * rows;
  float line = min(rows - 1.0, floor(at));
  float grow = line + 1.0 < rows ? smoothstep(0.75, 1.0, at - line) : 0.0;
  return 18.0 + LINE * (line + 1.0 + grow);
}

float written(vec4 when, float s) {
  return clamp((s - when.y) / max(when.w - when.y, 1e-3), 0.0, 1.0);
}
`;

const passed = (way: "in" | "out") => `
${way} vec2 q;
${way} vec4 vFade;
flat ${way} ivec4 vItem;
flat ${way} vec4 vLog;
flat ${way} vec4 vLook;
flat ${way} vec4 vFoot;
flat ${way} vec4 vTone;
flat ${way} vec4 vDot;
flat ${way} float vShown;
`;

export const near = { from: 0.52, to: 0.64 };

export const phoneVertex = (close: boolean) => `${shared}
layout(location = 0) in uvec2 place;
uniform vec2 uSpan;
uniform float uLookupSeconds;
uniform sampler2D uLookup;
${cells}
${activity}
${layout}
${passed("out")}

float pop(float p) {
  float k = p - 1.0;
  return p >= 1.0 ? 1.0 : 0.6 + 0.4 * (1.0 + 2.7 * k * k * k + 1.7 * k * k);
}

void main() {
  gl_Position = vec4(2.0, 2.0, 2.0, 1.0);
  int row = int(place.x);
  int col = int(place.y);
  float around = float(cellsIn(row));
  float rise = ((float(row) - uRowAt.x) + (0.5 - uRowAt.y)) * ROW_ANGLE;
  float turn = (float(col) + 0.5 - uTurn.x * around) / around - uTurn.y;
  turn -= floor(turn + 0.5);
  float lon = turn * 2.0 * PI;
  float lat = uLat.x + rise;
  vec3 across = vec3(sin(lon), 0.0, cos(lon));
  vec2 up = vec2(sin(lat), cos(lat));
  vec3 n = vec3(up.y * across.x, up.x, up.y * across.z);
  vec3 east = vec3(across.z, 0.0, -across.x);
  vec3 north = vec3(-up.x * across.x, up.y, -up.x * across.z);
  float half1 = sin(rise * 0.5);
  float half2 = sin(lon * 0.5);
  float mid = uLat.x + rise * 0.5;
  vec3 way = R * vec3(
    up.y * across.x,
    2.0 * cos(mid) * half1,
    -2.0 * (sin(mid) * half1 + up.y * half2 * half2)
  ) - uEye;

  float depth = dot(way, uForward);
  vec3 d = normalize(way);
  float cosI = -dot(d, n);
  if (depth <= 0.0 || cosI <= 0.02) return;
  float reach = uUnit * depth;
  vec3 sx = uRight * reach;
  vec3 sy = uUp * reach;
  sx += d * dot(sx, n) / cosI;
  sy += d * dot(sy, n) / cosI;
  vec2 foot = vec2(length(vec2(dot(sx, east), dot(sy, east))), length(vec2(dot(sx, north), dot(sy, north))));
  vec2 cell = vec2(WIDTH * up.y / around, PITCH.y) / foot / uScale;
  float size = min(cell.x, cell.y);
  bool home = vec2(row, col) == uHome;
  float away = length(n - uHomeAt) * R;
  float order = hash(row, col);
  float ready = home ? 1.0 : arrived(away, order);
  float shown = smoothstep(${smallestCell}.0, 12.0, size) * ready;
  float grown = home ? uPop : pop(ready);
  foot /= grown;
  float px = max(foot.x, foot.y);
  float close = smoothstep(${near.from}, ${near.to}, 1.0 / px);
  if (shown <= 0.0 || ${close ? "close <= 0.0" : "close >= 1.0"}) return;

  float clock = uTime + SLOT * order;
  float slot = floor(clock / SLOT);
  float s = clock - slot * SLOT;
  int chats = textureSize(uEvents, 0).y;
  int chat = (3 * col + 5 * row + int(slot)) % chats;
  vec4 look = texelFetch(uLookup, ivec2(int(s / uLookupSeconds), chat), 0) * 255.0;
  int now = int(look.r + 0.5);
  int count = int(look.b + 0.5);
  for (int i = 0; i < 2; i++) {
    if (now + 1 < count && s >= item(chat, now + 1, 0).y) now += 1;
  }
  vec4 when = item(chat, now, 0);
  vec4 where = item(chat, now, 1);
  bool typing = when.x < 0.5 && s < when.z;
  float open = clamp(min(s, SLOT - s) / 0.35, 0.0, 1.0);
  float bottom = where.y + where.w;
  if (when.x > 1.5) bottom = where.y + writtenHeight(item(chat, now, 2).x, written(when, s));
  float enter = 1.0 - clamp((s - when.z) / 0.3, 0.0, 1.0);
  float before = where.y - 16.0;
  float scroll = typing ? before : mix(bottom, before, enter * enter * enter);
  if (typing) bottom = before;
  float busy = typing ? 0.2 : when.x > 0.5 && s < when.w ? 0.75 : exp(-(s - when.w) / 1.1);
  float work = when.x < 0.5 ? clamp((s - when.z) / 0.4, 0.0, 1.0) : 1.0 - clamp((s - when.w) / 0.4, 0.0, 1.0);

  float lit = activity(vec2(uTurn.x + uTurn.y + turn, lat / PI + 0.5));
  float rim = pow(1.0 - cosI, 1.6);
  vec2 one = spot(order, hash(col + 71, row), min(1.0, lit + 0.3 * rim * rim));
  float r = one.x * ready;
  float small = 1.0 - smoothstep(9.0, 18.0, size);

  bool focused = vec2(row, col) == uFocus;
  float ringed = home ? smoothstep(220.0, 110.0, cell.x) * max(0.0, 2.0 * uScale * px - 1.0) : 0.0;
  vItem = ivec4(chat, now, count, typing ? 1 : 0);
  vLog = vec4(scroll, bottom, open, s);
  vLook = vec4(0.45 + work * (0.3 + 0.25 * sin(s * 2.4)), px, max(0.0, log2(2.0 * px)), 1.0 + ringed);
  vec2 off = vec2(dot(way, uRight), dot(way, uUp)) / depth;
  vec2 squeeze = (vec2(dot(east, uRight), dot(east, uUp)) - off * dot(east, uForward)) / reach * (1.0 / up.y - 1.0) * grown;
  vShown = shown;
  vFoot = vec4(foot, ${close ? "shown * close" : "shown * (1.0 - close) / max(1.0 - shown * close, 1e-3)"}, squeeze.x);
  vTone = vec4(
    smoothstep(150.0, 40.0, cell.x) * busy * (0.05 + 0.3 * lit),
    focused ? 0.0 : uDim * smoothstep(40.0, 200.0, cell.x),
    ringed > 0.0 ? 1.0 : home ? -1.0 : 0.0,
    small * min(1.0, r) * one.y
  );
  vDot = vec4(uMiddle + off / uUnit, r + 0.5, squeeze.y);

  vec2 at = ${corner};
  q = vec2(mix(-foot.x, PHONE.x + foot.x, at.x), mix(uSpan.x, uSpan.y, at.y));
  if (q.y <= 0.0) q.y -= foot.y;
  if (q.y >= PHONE.y) q.y += foot.y;
  vec2 p = (q - PHONE * 0.5) * grown;
  vec3 aside = east * p.x - north * p.y;
  vFade = vec4(home ? aside : (n - uHomeAt) * R + aside, uFade * (focused ? 1.0 - smoothstep(0.0, 0.6, uDim) : 1.0));
  way += aside;
  depth = dot(way, uForward);
  vec2 screen = uMiddle * depth + vec2(dot(way, uRight), dot(way, uUp)) / uUnit;
  gl_Position = vec4(screen * 2.0 / uRes - depth, 0.0, depth);
}
`;

const paint = `${painted}
${layout}
uniform sampler2D uText;
${passed("in")}

float cover(vec2 p, vec2 b, float r, float inset, vec2 foot) {
  vec2 q = abs(p) - b + r;
  vec2 g = q.x > 0.0 && q.y > 0.0 ? normalize(q) : (q.x > q.y ? vec2(1.0, 0.0) : vec2(0.0, 1.0));
  float d = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
  return clamp(0.5 - (d + inset) / length(g * foot), 0.0, 1.0);
}

float apart(vec2 p, vec2 a, vec2 b) {
  vec2 pa = p - a;
  vec2 ba = b - a;
  return length(pa - ba * clamp(dot(pa, ba) / dot(ba, ba), 0.0, 1.0));
}

float stroke(vec2 p, vec2 a, vec2 b, float px) {
  return clamp(0.5 - (apart(p, a, b) - 0.67) / px, 0.0, 1.0);
}

float inked(vec2 origin, vec2 at, float lod) {
  return textureLod(uText, (origin + at * 2.0) / vec2(textureSize(uText, 0)), lod).r;
}

float within(vec2 at, vec2 size) {
  vec2 inside = step(vec2(-1.0, 0.0), at) * step(at, size + vec2(1.0, 0.0));
  return inside.x * inside.y;
}

vec4 finish(vec3 face, float body, float inner) {
  face = mix(face, uPrimary, vTone.x);
  face = mix(vTone.z > 0.5 ? uPrimary : uLine, face, inner);
  face = mix(face, uBg, vTone.y);
  vec4 col = vec4(face, 1.0) * body * vFoot.z;
  vec2 dot = gl_FragCoord.xy - vDot.xy + vec2(vFoot.w, vDot.w) * (q.x - 168.0);
  col = mix(col, vec4(uPrimary, 1.0), vTone.w * clamp(vDot.z - length(dot), 0.0, 1.0));
  float reached = arrived(length(vFade.xyz), 0.0);
  float veil = max(reached, body * vShown) * mix(1.0, border(), vFade.w * (vTone.z == 0.0 ? 1.0 : reached));
  return vec4(mix(uBg * col.a, col.rgb, veil), col.a);
}

vec4 rounded(vec3 face) {
  vec2 p = q - PHONE * 0.5;
  return finish(face, cover(p, PHONE * 0.5, 32.0, 0.0, vFoot.xy), cover(p, PHONE * 0.5, 32.0, vLook.w, vFoot.xy));
}
`;

const bar = (close: boolean) => `
vec4 over(vec4 base, vec3 color, float amount) {
  return mix(base, vec4(color, 1.0), amount);
}

vec4 bar(vec4 col) {
  vec2 foot = vFoot.xy;
  float px = vLook.y;
  float open = vLog.z;
  vec2 p = q - vec2(168.0, 32.0);
  float d = length(p);
  float r = ${close ? "20.0" : "max(20.0, 2.0 * px)"};

  vec2 side = vec2(q.x < 168.0 ? q.x - 32.0 : q.x - 304.0, q.y - 32.0);
  float round = length(side) - 20.0;
  float grain = max(length(side / max(length(side), 1e-3) * foot), 1e-3);
  col = over(col, mix(uLine, uBg, clamp(0.5 - (round + 1.0) / grain, 0.0, 1.0)), clamp(0.5 - round / grain, 0.0, 1.0));
  ${
    close
      ? `float arrow = min(apart(side, vec2(2.5, 5.0), vec2(-2.5, 0.0)), apart(side, vec2(-2.5, 0.0), vec2(2.5, -5.0))) - 0.833;
  float dots = length(vec2(min(abs(side.x), abs(abs(side.x) - 5.833)), side.y)) - 1.667;
  col = over(col, uSecondaryFg, clamp(0.5 - (q.x < 168.0 ? arrow : dots) / px, 0.0, 1.0));`
      : ""
  }

  vec4 orb = item(vItem.x, vItem.z, 1);
  vec4 name = item(vItem.x, vItem.z, 2);
  col = over(col, uPrimary, 0.4 * vLook.x * open * clamp((30.0 - d) / 12.0, 0.0, 1.0));
  float ball = clamp(0.5 - (d - r) / px, 0.0, 1.0) * open;
  float t = length(p * 20.0 / r - orb.xy) / 34.0;
  vec3 body = t < 0.45
    ? mix(mix(uPrimary, uShine, 0.75), uPrimary, t / 0.45)
    : mix(uPrimary, mix(uPrimary, uShade, orb.z), min(1.0, (t - 0.45) / 0.55));
  float ring = clamp(1.0 - abs(d * 20.0 / r - orb.w) / 1.5, 0.0, 1.0);
  body = mix(body, uShine, 0.45 * ring);
  col = over(col, ${close ? "body" : "mix(uPrimary, body, smoothstep(6.0, 2.0, px))"}, ball);

  vec2 b = q - vec2(168.0, 57.0);
  vec2 pill = vec2(name.w * 0.5, 11.0);
  float plate = cover(b, pill, 11.0, 0.0, foot) * open${close ? "" : " * smoothstep(5.0, 2.5, px)"};
  vec2 at = b + pill - vec2(10.0, 1.0);
  float ink = inked(name.xy, at, vLook.z) * within(at, vec2(name.z, 20.0));
  vec3 face = mix(mix(uLine, uBg, cover(b, pill, 11.0, 1.0, foot)), uSecondaryFg, ink);
  return over(col, face, plate);
}
`;

const field = `
vec3 field(vec3 col) {
  vec2 f = q - vec2(168.0, FIELD_Y);
  float shape = cover(f, vec2(156.0, 20.0), 20.0, 0.0, vFoot.xy);
  vec3 inside = mix(uLine, uBg, cover(f, vec2(156.0, 20.0), 20.0, 1.0, vFoot.xy));
  float send = cover(q - vec2(SEND_X, FIELD_Y), vec2(16.0), 16.0, 0.0, vFoot.xy);
  inside = mix(inside, mix(uBg, uPrimary, vItem.w == 1 ? 1.0 : 0.45), send);
  return mix(col, inside, shape);
}
`;

export const farFragment = `${paint}
precision mediump sampler2DArray;
uniform sampler2DArray uPreviews;
uniform float uMargin;
${bar(false)}
${field}
void main() {
  float y = vLog.x - (LOG_BOTTOM - q.y);
  vec2 size = vec2(PHONE.x, float(textureSize(uPreviews, 0).y) * 2.0);
  vec4 c = texture(uPreviews, vec3(vec2(q.x, y + uMargin) / size, float(vItem.x)));
  c *= clamp((vLog.y - y) / vFoot.y + 0.5, 0.0, 1.0) * step(-uMargin, y) * step(q.y, FIELD_TOP);
  vec3 log = mix(mix(uCard, uSecondary, c.g), uPrimary, c.r);
  log = mix(log, c.r > c.g ? uPrimaryFg : uSecondaryFg, c.b);
  vec3 col = mix(uCard, log, vLog.z * clamp((q.y - LOG_TOP) / 44.0, 0.0, 1.0));
  float px = vLook.y;
  if (q.y < 80.0 || length(q - vec2(168.0, 32.0)) < max(20.0, 2.0 * px) + px) col = bar(vec4(col, 1.0)).rgb;
  if (q.y > FIELD_TOP - px) col = field(col);
  outColor = rounded(col);
}
`;

export const topFragment = `${paint}
${bar(true)}
void main() {
  float base = step(q.y, LOG_TOP);
  vec4 col = bar(vec4(uCard, 1.0) * base);
  vec4 card = rounded(col.rgb / max(col.a, 1e-3));
  outColor = card * col.a;
}
`;

export const logFragment = `${paint}
uniform float uLookupUnits;
uniform sampler2D uLookup;

vec3 message(vec3 col, float y, int last) {
  int chat = vItem.x;
  float s = vLog.w;
  float px = vLook.y;
  float lod = vLook.z;
  int i = int(texelFetch(uLookup, ivec2(int(max(y, 0.0) / uLookupUnits), chat), 0).g * 255.0 + 0.5);
  vec4 where = item(chat, i, 1);
  if (y > where.y + where.w + 1.0) {
    i += 1;
    where = item(chat, i, 1);
  }
  if (i > last) return col;
  vec4 when = item(chat, i, 0);
  vec4 ink = item(chat, i, 2);
  vec2 p = vec2(q.x - where.x, y - where.y);
  float a = clamp((s - when.z) / 0.3, 0.0, 1.0);
  if (when.x > 0.5 && when.x < 1.5) {
    vec2 c = p - vec2(8.0, 10.0);
    if (s >= when.w) {
      float tick = max(stroke(c, vec2(-5.33, 0.0), vec2(-2.0, 3.33), px), stroke(c, vec2(-2.0, 3.33), vec2(5.33, -4.0), px));
      col = mix(col, uPrimary, tick * a);
    } else {
      float ring = clamp(0.5 - (abs(length(c) - 6.0) - 0.7) / px, 0.0, 1.0);
      float turn = fract((atan(c.y, c.x) - s * 6.2832) / (2.0 * PI));
      col = mix(col, uMuted, ring * step(0.22, turn) * a);
    }
    vec2 at = p - vec2(24.0, 0.0);
    return mix(col, uMuted, inked(ink.yz, at, lod) * within(at, vec2(ink.w, 20.0)) * a);
  }
  float progress = when.x > 1.5 ? written(when, s) : 1.0;
  float h = when.x > 1.5 ? writtenHeight(ink.x, progress) : where.w;
  vec2 b = vec2(where.z, h) * 0.5;
  bool mine = when.x < 0.5;
  vec3 fill = mine ? uPrimary : mix(uLine, uSecondary, cover(p - b, b, 12.0, 1.0, vec2(px)));
  vec2 at = p - vec2(13.0, 9.0);
  float line = floor(at.y / LINE);
  float edge = (progress * ink.x - line) * (ink.w + 24.0);
  float shown = progress >= 1.0 ? 1.0 : clamp((edge - at.x) / 24.0, 0.0, 1.0);
  shown *= within(at, vec2(ink.w, h - 18.0));
  fill = mix(fill, mine ? uPrimaryFg : uSecondaryFg, inked(ink.yz, at, lod) * shown);
  return mix(col, fill, cover(p - b, b, 12.0, 0.0, vec2(px)) * a);
}

void main() {
  float y = vLog.x - (LOG_BOTTOM - q.y);
  vec3 text = y < vLog.y + vFoot.y ? message(uCard, y, vItem.y - vItem.w) : uCard;
  vec3 col = mix(uCard, text, vLog.z * clamp((q.y - LOG_TOP) / 44.0, 0.0, 1.0));
  float side = abs(q.x - 168.0) - 168.0;
  outColor = finish(col, clamp(0.5 - side / vFoot.x, 0.0, 1.0), clamp(0.5 - (side + vLook.w) / vFoot.x, 0.0, 1.0));
}
`;

export const bottomFragment = `${paint}
uniform vec3 uPlaceholder;
${field}
void main() {
  bool typing = vItem.w == 1;
  float px = vLook.y;
  vec3 col = field(uCard);
  vec2 b = q - vec2(SEND_X, FIELD_Y);
  float send = cover(b, vec2(16.0), 16.0, 0.0, vFoot.xy);
  float arrow = max(stroke(b, vec2(0.0, 4.67), vec2(0.0, -4.67), px), max(stroke(b, vec2(0.0, -4.67), vec2(-4.67, 0.0), px), stroke(b, vec2(0.0, -4.67), vec2(4.67, 0.0), px)));
  col = mix(col, mix(uBg, uPrimaryFg, typing ? 1.0 : 0.45), arrow * send);

  vec2 at = q - vec2(31.0, FIELD_Y - 10.0);
  float ink;
  if (typing) {
    vec4 when = item(vItem.x, vItem.y, 0);
    vec4 draft = item(vItem.x, vItem.y, 3);
    float typed = clamp((vLog.w - when.y) / max(when.z - when.y - 0.2, 1e-3), 0.0, 1.0) * draft.z;
    float x = at.x + max(0.0, typed - 250.0);
    ink = inked(draft.xy, vec2(x, at.y), vLook.z) * step(x, typed);
  } else {
    ink = inked(uPlaceholder.xy, at, vLook.z) * step(at.x, uPlaceholder.z);
  }
  ink *= within(at, vec2(251.0, 20.0));
  outColor = rounded(mix(col, typing ? uSecondaryFg : uMuted, ink));
}
`;
