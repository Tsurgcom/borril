export const vertexSource = `#version 300 es
in vec2 corner;
void main() {
  gl_Position = vec4(corner, 0.0, 1.0);
}
`;

const planet = `
const float PI = 3.14159265358979;

int cellsIn(int row) {
  return int(texelFetch(uRows, ivec2(clamp(row, 0, uRowCount - 1), 0), 0).r + 0.5);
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

float beat(float cycles) {
  return uTime * 2.0 * PI * cycles / uPeriod;
}

float activity(float lat, float turn) {
  float land = textureLod(uMap, vec2(turn, lat / PI + 0.5), 0.0).r;
  float lon = turn * 2.0 * PI;
  float day = 0.5 + 0.5 * sin(lon - 1.1 * sin(lat) + 2.0 - beat(3.0));
  float a = 0.5 + 0.5 * sin(3.0 * lon + 5.0 * lat + 4.0 * land - beat(29.0));
  float b = 0.5 + 0.5 * sin(2.0 * lon - 8.0 * lat + 5.0 * land + 2.0 + beat(23.0));
  float fronts = pow(a, 9.0) + pow(b, 9.0);
  return clamp(0.08 + land * (0.5 + 0.55 * day) + fronts * (0.16 + 0.6 * land), 0.0, 1.0);
}
`;

const chat = `
const float LINE = 21.0;
const float LOG_TOP = 8.0;
const float LOG_BOTTOM = 646.0;
const float FIELD_TOP = 658.0;
const float FIELD_Y = 678.0;
const float SEND_X = 304.0;

vec4 item(int chat, int i, int part) {
  return texelFetch(uEvents, ivec2(i * 4 + part, chat), 0);
}

float cover(vec2 p, vec2 b, float r, float inset, vec2 foot) {
  vec2 q = abs(p) - b + r;
  vec2 g = q.x > 0.0 && q.y > 0.0 ? normalize(q) : (q.x > q.y ? vec2(1.0, 0.0) : vec2(0.0, 1.0));
  float d = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
  return clamp(0.5 - (d + inset) / length(g * foot), 0.0, 1.0);
}

float stroke(vec2 p, vec2 a, vec2 b, float px) {
  vec2 pa = p - a;
  vec2 ba = b - a;
  float d = length(pa - ba * clamp(dot(pa, ba) / dot(ba, ba), 0.0, 1.0));
  return clamp(0.5 - (d - 0.67) / px, 0.0, 1.0);
}

float inked(vec2 origin, vec2 at, float lod) {
  return textureLod(uText, (origin + at * 2.0) / vec2(textureSize(uText, 0)), lod).r;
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

vec3 message(vec3 col, vec2 q, float y, int chat, int last, float s, float px, float lod) {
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
    if (at.x > -1.0 && at.x < ink.w + 1.0 && at.y > 0.0 && at.y < 20.0) {
      col = mix(col, uMuted, inked(ink.yz, at, lod) * a);
    }
    return col;
  }
  float progress = when.x > 1.5 ? written(when, s) : 1.0;
  float h = when.x > 1.5 ? writtenHeight(ink.x, progress) : where.w;
  vec2 b = vec2(where.z, h) * 0.5;
  bool mine = when.x < 0.5;
  vec3 fill = mine ? uPrimary : mix(uLine, uSecondary, cover(p - b, b, 12.0, 1.0, vec2(px)));
  col = mix(col, fill, cover(p - b, b, 12.0, 0.0, vec2(px)) * a);
  vec2 at = p - vec2(13.0, 9.0);
  if (at.x > -1.0 && at.x < ink.w + 1.0 && at.y > 0.0 && at.y < h - 18.0) {
    float row = floor(at.y / LINE);
    float head = progress * ink.x;
    float edge = (head - row) * (ink.w + 24.0);
    float shown = progress >= 1.0 ? 1.0 : clamp((edge - at.x) / 24.0, 0.0, 1.0);
    col = mix(col, mine ? uPrimaryFg : uSecondaryFg, inked(ink.yz, at, lod) * shown * a);
  }
  return col;
}

vec3 phone(vec2 q, int chat, float s, vec2 foot, vec4 grad, float px, out float busy) {
  vec4 look = texelFetch(uLookup, ivec2(int(s / uLookupSeconds), chat), 0) * 255.0;
  int now = int(look.r + 0.5);
  int count = int(look.b + 0.5);
  for (int n = 0; n < 2; n++) {
    if (now + 1 < count && s >= item(chat, now + 1, 0).y) now += 1;
  }
  vec4 when = item(chat, now, 0);
  vec4 where = item(chat, now, 1);
  bool typing = when.x < 0.5 && s < when.z;
  float open = clamp(min(s, uSlot - s) / 0.35, 0.0, 1.0);
  float bottom = where.y + where.w;
  if (when.x > 1.5) bottom = where.y + writtenHeight(item(chat, now, 2).x, written(when, s));
  float enter = 1.0 - clamp((s - when.z) / 0.3, 0.0, 1.0);
  float scroll = typing ? where.y - 16.0 : mix(bottom, where.y - 16.0, enter * enter * enter);
  if (typing) bottom = where.y - 16.0;
  busy = typing ? 0.2 : when.x > 0.5 && s < when.w ? 0.75 : exp(-(s - when.w) / 1.1);

  float close = smoothstep(0.52, 0.64, 1.0 / px);
  float lod = max(0.0, log2(2.0 * px));
  vec3 col = uCard;

  float y = scroll - (LOG_BOTTOM - q.y);
  if (q.y > LOG_TOP && q.y < FIELD_TOP && y > -uMargin && y < bottom + foot.y) {
    vec3 far = col;
    vec3 near = col;
    if (close < 1.0) {
      vec2 size = vec2(336.0, float(textureSize(uPreviews, 0).y) * 2.0);
      vec4 c = textureGrad(uPreviews, vec3(vec2(q.x, y + uMargin) / size, float(chat)), grad.xy / size, grad.zw / size);
      c *= clamp((bottom - y) / foot.y + 0.5, 0.0, 1.0);
      far = mix(far, uSecondary, c.g);
      far = mix(far, uPrimary, c.r);
      far = mix(far, c.r > c.g ? uPrimaryFg : uSecondaryFg, c.b);
    }
    if (close > 0.0) near = message(near, q, y, chat, typing ? now - 1 : now, s, px, lod);
    col = mix(col, mix(far, near, close), open * clamp((q.y - LOG_TOP) / 40.0, 0.0, 1.0));
  }

  vec2 f = q - vec2(168.0, FIELD_Y);
  float field = cover(f, vec2(156.0, 20.0), 20.0, 0.0, foot);
  if (field > 0.0) {
    col = mix(col, mix(uLine, uBg, cover(f, vec2(156.0, 20.0), 20.0, 1.0, foot)), field);
    vec2 b = q - vec2(SEND_X, FIELD_Y);
    float send = cover(b, vec2(16.0), 16.0, 0.0, foot);
    col = mix(col, mix(uBg, uPrimary, typing ? 1.0 : 0.45), send);
    if (close > 0.0) {
      float arrow = max(stroke(b, vec2(0.0, 4.67), vec2(0.0, -4.67), px), max(stroke(b, vec2(0.0, -4.67), vec2(-4.67, 0.0), px), stroke(b, vec2(0.0, -4.67), vec2(4.67, 0.0), px)));
      col = mix(col, mix(uBg, uPrimaryFg, typing ? 1.0 : 0.45), arrow * send * close);
      vec2 at = q - vec2(31.0, FIELD_Y - 10.0);
      if (at.y > 0.0 && at.y < 20.0 && at.x > -1.0 && at.x < 252.0) {
        vec4 draft = item(chat, now, 3);
        float typed = clamp((s - when.y) / max(when.z - when.y - 0.2, 1e-3), 0.0, 1.0) * draft.z;
        float x = at.x + max(0.0, typed - 250.0);
        if (!typing && at.x < uPlaceholder.z) col = mix(col, uMuted, inked(uPlaceholder.xy, at, lod) * close);
        if (typing && x < typed) col = mix(col, uSecondaryFg, inked(draft.xy, vec2(x, at.y), lod) * close);
      }
    }
  }
  return col;
}
`;

const main = `
float dots(float rowAt, float turn, float lit, vec2 foot, vec4 grad, float cosI) {
  float gap = 4.8 * uScale;
  float row0 = clamp(floor(rowAt), 0.0, float(uRowCount - 1));
  float arc0 = uWidth / float(cellsIn(int(row0)));
  float levelX = clamp(log2(gap * foot.x / arc0), 0.0, 4.99);
  float levelY = clamp(log2(gap * foot.y / uPitch.y), 0.0, 4.99);
  vec2 size = exp2(floor(vec2(levelX, levelY)));
  float j = max(0.0, floor((rowAt - 0.5) / size.y + 0.5));
  int row = min(int(j * size.y), uRowCount - 1);
  int cells = cellsIn(row);
  float colAt = turn * float(cells);
  float k = floor((colAt - 0.5) / size.x + 0.5);
  int col = int(k * size.x);
  col = col >= cells ? col - cells : col;
  vec2 off = vec2((colAt - 0.5 - k * size.x) * uWidth / float(cells), -(rowAt - 0.5 - j * size.y) * uPitch.y);
  float det = grad.x * grad.w - grad.y * grad.z;
  vec2 px = vec2(off.x * grad.w - off.y * grad.z, off.y * grad.x - off.x * grad.y) / (abs(det) + 1e-6);
  float keep = 1.0;
  if (mod(k, 2.0) > 0.5) keep *= 1.0 - fract(levelX);
  if (mod(j, 2.0) > 0.5) keep *= 1.0 - fract(levelY);
  float h = hash(row, col);
  float g = hash(col + 71, row);
  float pulse = 0.5 + 0.5 * sin(beat(floor(24.0 + 90.0 * g)) + h * 40.0);
  float on = smoothstep(h * 0.95, h * 0.95 + 0.22, lit);
  float glow = on * (0.35 + 0.65 * pulse) * (0.5 + 0.5 * g);
  float r = gap * (0.13 + 0.3 * glow) * sqrt(keep);
  float spot = clamp(r - length(px) + 0.5, 0.0, 1.0) * min(1.0, r) * (0.3 + 0.7 * glow);
  return mix(0.1 + lit * 0.4, spot, smoothstep(0.03, 0.09, cosI));
}

void main() {
  float unit = 2.0 * uTanHalf / uRes.y;
  vec2 at = (gl_FragCoord.xy - 0.5 * uRes) * unit;
  vec3 ray = uForward + uRight * at.x + uUp * at.y;
  float stretch = length(ray);
  vec3 d = ray / stretch;
  float b = dot(uPos, d);
  float c = uAlt * (2.0 * uR + uAlt);
  float inside = (b * b - c) * stretch / (2.0 * uR * unit * max(-b, 1.0));
  float alpha = b < 0.0 ? clamp(0.5 + inside, 0.0, 1.0) : 0.0;
  if (alpha <= 0.0) {
    outColor = vec4(0.0);
    return;
  }
  float t = c / max(sqrt(max(b * b - c, 0.0)) - b, 1e-3);
  vec3 n = normalize(uPos + d * t);
  float cosI = clamp(-dot(d, n), 0.02, 1.0);

  vec3 east = normalize(vec3(n.z, 0.0, -n.x));
  vec3 north = cross(n, east);
  float reach = unit * t / stretch;
  vec3 sx = uRight * reach;
  vec3 sy = uUp * -reach;
  sx += d * dot(sx, n) / cosI;
  sy += d * dot(sy, n) / cosI;
  vec4 grad = vec4(dot(sx, east), -dot(sx, north), dot(sy, east), -dot(sy, north));
  vec2 foot = vec2(length(grad.xz), length(grad.yw));

  float ring = length(n.xz);
  float lat = uLat.x + asin(clamp(n.y * uLat.z - ring * uLat.y, -1.0, 1.0));
  float rowAt = uRowAt + (lat - uLat.x) / uRowAngle;
  float turn = fract(atan(n.x, n.z) / (2.0 * PI) + uTurn);
  int row = clamp(int(floor(rowAt)), 0, uRowCount - 1);
  int cells = cellsIn(row);
  float colAt = turn * float(cells);
  int col = min(int(floor(colAt)), cells - 1);
  float arc = uWidth * ring / float(cells);
  vec2 q = vec2((colAt - float(col) - 0.5) * arc, (0.5 - fract(rowAt)) * uPitch.y) + uPhone * 0.5;

  vec2 cellPx = vec2(arc, uPitch.y) / foot / uScale;
  float size = min(cellPx.x, cellPx.y);
  float lit = activity(lat, turn);
  float deep = smoothstep(90.0, 14.0, cellPx.x);
  float rim = pow(1.0 - cosI, 1.6);
  vec3 ground = mix(uBg, uGround, deep * (0.3 + 0.7 * rim));
  float detail = smoothstep(3.5, 8.0, size);
  vec3 color = ground;
  if (detail > 0.0) {
    float body = cover(q - uPhone * 0.5, uPhone * 0.5, 32.0, 0.0, foot);
    if (body > 0.0) {
      float clock = uTime + uSlot * hash(row, col);
      float slot = floor(clock / uSlot);
      int chat = (3 * col + 5 * row + int(slot)) % uChats;
      float px = max(foot.x, foot.y);
      float busy;
      vec3 face = phone(q, chat, clock - slot * uSlot, foot, grad, px, busy);
      float tint = smoothstep(150.0, 40.0, cellPx.x) * busy * (0.05 + 0.3 * lit);
      face = mix(face, uPrimary, tint);
      face = mix(uLine, face, cover(q - uPhone * 0.5, uPhone * 0.5, 32.0, 1.0, foot));
      if (ivec2(row, col) != uHome) face = mix(face, uBg, uDim * smoothstep(40.0, 200.0, cellPx.x));
      color = mix(ground, face, body * detail);
    }
  }
  float small = 1.0 - smoothstep(6.0, 15.0, size);
  if (small > 0.0) color = mix(color, uPrimary, small * dots(rowAt, turn, min(1.0, lit + 0.4 * rim * rim), foot, grad, cosI));
  color = mix(color, uLine, clamp(1.6 * uScale - inside, 0.0, 1.0) * deep);
  outColor = vec4(color * alpha, alpha);
}
`;

export const fragmentSource = `#version 300 es
precision highp float;
precision highp int;
precision highp sampler2D;
precision mediump sampler2DArray;

uniform vec2 uRes;
uniform float uScale;
uniform float uTanHalf;
uniform vec3 uPos;
uniform float uAlt;
uniform vec3 uForward;
uniform vec3 uRight;
uniform vec3 uUp;
uniform vec3 uLat;
uniform float uRowAt;
uniform float uTurn;
uniform float uR;
uniform float uWidth;
uniform float uRowAngle;
uniform int uRowCount;
uniform vec2 uPitch;
uniform vec2 uPhone;
uniform float uTime;
uniform float uPeriod;
uniform float uSlot;
uniform int uChats;
uniform float uLookupSeconds;
uniform float uLookupUnits;
uniform float uMargin;
uniform ivec2 uHome;
uniform float uDim;
uniform vec3 uPlaceholder;
uniform sampler2D uText;
uniform sampler2D uEvents;
uniform sampler2D uLookup;
uniform sampler2D uRows;
uniform sampler2D uMap;
uniform sampler2DArray uPreviews;
uniform vec3 uBg;
uniform vec3 uGround;
uniform vec3 uCard;
uniform vec3 uLine;
uniform vec3 uPrimary;
uniform vec3 uPrimaryFg;
uniform vec3 uSecondary;
uniform vec3 uSecondaryFg;
uniform vec3 uMuted;

out vec4 outColor;
${planet}${chat}${main}`;
