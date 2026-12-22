export const vertexSource = `#version 300 es
in vec2 corner;
void main() {
  gl_Position = vec4(corner, 0.0, 1.0);
}
`;

export const fragmentSource = `#version 300 es
precision highp float;
precision highp int;
precision highp sampler2D;

uniform vec2 uRes;
uniform float uAspect;
uniform float uTanHalf;
uniform vec3 uPos;
uniform float uAlt;
uniform vec3 uForward;
uniform vec3 uRight;
uniform vec3 uUp;
uniform float uR;
uniform float uRowAngle;
uniform int uRows;
uniform int uBandRows;
uniform vec2 uPitch;
uniform vec2 uPhone;
uniform float uTime;
uniform float uSlot;
uniform float uPeriod;
uniform int uCount;
uniform vec4 uReveal;
uniform sampler2D uAtlas;
uniform vec2 uAtlasSize;
uniform sampler2D uData;
uniform sampler2D uBands;
uniform vec3 uPlaceholder;
uniform vec3 uBg;
uniform vec3 uCard;
uniform vec3 uBorder;
uniform vec3 uPrimary;
uniform vec3 uPrimaryFg;
uniform vec3 uSecondary;
uniform vec3 uSecondaryFg;
uniform vec3 uMuted;

out vec4 outColor;

const float PI = 3.14159265358979;
const float LH = 20.625;
const float LOG_TOP = 32.0;
const float LOG_BOTTOM = 645.3333;
const float FIELD_Y = 677.3333;

float box(vec2 p, vec2 b, float r) {
  vec2 q = abs(p) - b + r;
  return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
}

float cover(float d, float w) {
  return clamp(0.5 - d / w, 0.0, 1.0);
}

float segment(vec2 p, vec2 a, vec2 b) {
  vec2 pa = p - a;
  vec2 ba = b - a;
  float h = clamp(dot(pa, ba) / dot(ba, ba), 0.0, 1.0);
  return length(pa - ba * h);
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

float fieldOf(vec3 d) {
  return 0.5 + 0.25 * sin(9.0 * d.x + 4.0 * d.y + 1.3) + 0.25 * sin(7.0 * d.z - 5.0 * d.y + 0.4);
}

float wavePart(vec3 d, vec3 k, float cycles, float footprint) {
  float fade = clamp(1.0 - footprint * length(k) * 0.6, 0.0, 1.0);
  return fade * sin(dot(d, k) - uTime * 2.0 * PI * cycles / uPeriod);
}

float waveOf(vec3 d, float footprint) {
  float a = wavePart(d, vec3(17.0, 8.0, -12.0), 40.0, footprint);
  float b = wavePart(d, vec3(-9.0, 14.0, 21.0), -28.0, footprint);
  float c = wavePart(d, vec3(37.0, -29.0, 11.0), 56.0, footprint);
  return clamp(0.5 + 0.3 * a + 0.25 * b + 0.2 * c, 0.0, 1.0);
}

float blink(int seed, int col, float density) {
  float h = hash(seed, col);
  float k = uTime * 168.0 / uPeriod + h * 64.0;
  float tick = floor(k);
  float now = step(hash(seed + int(tick) * 131, col + 17), density);
  float next = step(hash(seed + int(tick + 1.0) * 131, col + 17), density);
  return mix(now, next, smoothstep(0.75, 1.0, fract(k)));
}

float block(float rowCoord, float colCoord, float level, float cellPx, float density) {
  float size = exp2(level);
  vec2 g = vec2(colCoord, rowCoord) / size;
  vec2 id = floor(g);
  vec2 f = abs(fract(g) - 0.5);
  float px = size * cellPx;
  float cov = clamp(0.5 - (max(f.x, f.y) - 0.3) * px, 0.0, 1.0);
  return blink(int(id.y) + int(level) * 7919, int(id.x), density) * cov;
}

float speckle(float rowCoord, float colCoord, float cellPx, float density) {
  float level = max(0.0, log2(3.0 / max(cellPx, 1e-4)));
  float l0 = floor(level);
  float a = block(rowCoord, colCoord, l0, cellPx, density);
  float b = block(rowCoord, colCoord, l0 + 1.0, cellPx, density);
  return mix(a, b, level - l0);
}

vec4 ev(int t, int i, int part) {
  return texelFetch(uData, ivec2(1 + i * 4 + part, t), 0);
}

float easeOut(float x) {
  float k = clamp(x, 0.0, 1.0);
  return 1.0 - (1.0 - k) * (1.0 - k) * (1.0 - k);
}

float text(vec2 origin, vec2 at, float lod) {
  vec2 uv = (origin + at * 2.0) / uAtlasSize;
  return textureLod(uAtlas, uv, lod).r;
}

vec3 phone(vec2 q, int t, float phase, float pw, float content) {
  float lod = max(0.0, log2(2.0 * pw));
  vec2 c = uPhone * 0.5;
  float outer = box(q - c, c, 32.0);
  vec3 col = mix(uBorder, uCard, cover(outer + 1.0, pw));
  if (content <= 0.0) return col;

  vec4 head = texelFetch(uData, ivec2(0, t), 0);
  int count = int(head.x);
  float fade = head.y;
  float op = phase < fade ? 1.0 : clamp(1.0 - (phase - fade) * uSlot / 0.35, 0.0, 1.0);
  op *= content;

  vec2 fq = q - vec2(168.0, FIELD_Y);
  float fd = box(fq, vec2(156.0, 20.0), 20.0);
  vec3 fieldCol = mix(uBorder, uBg, cover(fd + 1.0, pw));
  col = mix(col, fieldCol, cover(fd, pw));

  float typing = -1.0;
  vec4 typed = vec4(0.0);
  float bottom = 0.0;
  float scroll = 0.0;
  int last = -1;
  for (int i = 0; i < 10; i++) {
    if (i >= count) break;
    vec4 e0 = ev(t, i, 0);
    vec4 e1 = ev(t, i, 1);
    if (phase < e0.y) break;
    if (e0.x < 0.5 && phase < e0.z) {
      typing = clamp((phase - e0.y) / max(e0.z - e0.y - 0.2 / uSlot, 1e-4), 0.0, 1.0);
      typed = ev(t, i, 3);
      break;
    }
    float appear = e0.x < 0.5 ? e0.z : e0.y;
    float h = e1.w;
    if (e0.x > 1.5) {
      float lines = ev(t, i, 2).x;
      float p = clamp((phase - e0.y) / max(e0.w - e0.y, 1e-4), 0.0, 1.0);
      h = 18.0 + LH * clamp(lines * p, 1.0, lines);
    }
    float k = easeOut((phase - appear) * uSlot / 0.3);
    float target = e1.y + h;
    scroll = mix(bottom, target, k);
    bottom = e1.y + e1.w + 16.0;
    last = i;
  }

  float sendOn = typing >= 0.0 ? 1.0 : 0.45;
  float sd = length(q - vec2(304.0, FIELD_Y)) - 16.0;
  col = mix(col, mix(uBg, uPrimary, sendOn * op + (1.0 - op) * 0.45), cover(sd, pw));
  vec2 aq = q - vec2(304.0, FIELD_Y);
  float arrow = min(segment(aq, vec2(0.0, 5.5), vec2(0.0, -5.5)), min(segment(aq, vec2(0.0, -5.5), vec2(-4.5, -1.0)), segment(aq, vec2(0.0, -5.5), vec2(4.5, -1.0))));
  col = mix(col, uPrimaryFg, cover(arrow - 1.0, pw) * cover(sd, pw));

  vec2 tq = q - vec2(31.0, FIELD_Y - 10.0);
  if (tq.y >= 0.0 && tq.y < 20.0 && tq.x >= 0.0 && tq.x < 255.0) {
    if (typing >= 0.0 && op > 0.0) {
      float shown = typed.z * typing;
      float startX = max(0.0, shown - 252.0);
      float x = tq.x + startX;
      if (x < shown) col = mix(col, uSecondaryFg, text(typed.xy, vec2(x, tq.y), lod) * op);
    } else if (tq.x < uPlaceholder.z) {
      col = mix(col, uMuted, text(uPlaceholder.xy, tq, lod) * 0.9);
    }
  }

  if (q.y < LOG_TOP || q.y > LOG_BOTTOM || last < 0 || op <= 0.0) return col;
  float cy = scroll - (LOG_BOTTOM - q.y);
  for (int i = 0; i < 10; i++) {
    if (i > last) break;
    vec4 e1 = ev(t, i, 1);
    if (cy < e1.y - 2.0 || cy > e1.y + e1.w + 2.0) continue;
    vec4 e0 = ev(t, i, 0);
    vec4 e2 = ev(t, i, 2);
    float appear = e0.x < 0.5 ? e0.z : e0.y;
    float a = clamp((phase - appear) * uSlot / 0.25, 0.0, 1.0) * op;
    vec2 local = vec2(q.x - e1.x, cy - e1.y);
    if (e0.x > 0.5 && e0.x < 1.5) {
      bool done = phase >= e0.w;
      vec2 iq = local - vec2(8.0, 10.0);
      float icon;
      vec3 iconCol;
      if (done) {
        icon = min(segment(iq, vec2(-5.0, 0.5), vec2(-1.5, 4.0)), segment(iq, vec2(-1.5, 4.0), vec2(5.5, -4.0))) - 1.0;
        iconCol = uPrimary;
      } else {
        float r = abs(length(iq) - 6.0) - 1.0;
        float ang = atan(iq.y, iq.x) + phase * uSlot * 6.0;
        float gap = step(fract(ang / (2.0 * PI)), 0.22);
        icon = r + gap * 10.0;
        iconCol = uMuted;
      }
      col = mix(col, iconCol, cover(icon, pw) * a);
      vec2 tl = local - vec2(24.0, 0.0);
      if (tl.x >= 0.0 && tl.x < e2.w && tl.y >= 0.0 && tl.y < 20.0) {
        col = mix(col, uMuted, text(e2.yz, tl, lod) * a);
      }
      continue;
    }
    float h = e1.w;
    float reveal = 1e6;
    if (e0.x > 1.5) {
      float p = clamp((phase - e0.y) / max(e0.w - e0.y, 1e-4), 0.0, 1.0);
      float lines = e2.x * p;
      h = 18.0 + LH * clamp(lines, 1.0, e2.x);
      reveal = lines;
    }
    float bd = box(local - vec2(e1.z, h) * 0.5, vec2(e1.z, h) * 0.5, 12.0);
    vec3 fill = e0.x < 0.5 ? uPrimary : uSecondary;
    vec3 ink = e0.x < 0.5 ? uPrimaryFg : uSecondaryFg;
    vec3 bubble = e0.x < 0.5 ? fill : mix(uBorder, fill, cover(bd + 1.0, pw));
    col = mix(col, bubble, cover(bd, pw) * a);
    vec2 tl = local - vec2(13.0, 9.0);
    if (tl.x >= 0.0 && tl.x < e2.w + 1.0 && tl.y >= 0.0 && tl.y < h - 18.0) {
      float line = floor(tl.y / LH);
      float shown = 1.0;
      if (line > floor(reveal)) shown = 0.0;
      else if (line == floor(reveal)) shown = step(tl.x, fract(reveal) * (e2.w + 4.0));
      col = mix(col, ink, text(e2.yz, tl, lod) * a * shown);
    }
  }
  return col;
}

void main() {
  vec2 ndc = gl_FragCoord.xy / uRes * 2.0 - 1.0;
  vec3 d = normalize(uForward + uRight * (ndc.x * uTanHalf * uAspect) + uUp * (ndc.y * uTanHalf));
  float pixelAngle = 2.0 * uTanHalf / uRes.y;
  float dist = length(uPos);
  float angle = acos(clamp(dot(d, -uPos / dist), -1.0, 1.0));
  float limb = asin(clamp(uR / dist, 0.0, 1.0));
  float alpha = clamp(0.5 - (angle - limb) / pixelAngle, 0.0, 1.0);
  if (alpha <= 0.0) {
    outColor = vec4(0.0);
    return;
  }
  float b = dot(uPos, d);
  float c = uAlt * (2.0 * uR + uAlt);
  float disc = max(b * b - c, 0.0);
  float t = c / max(-b + sqrt(disc), 1e-3);
  vec3 p = uPos + d * t;
  vec3 n = normalize(p);
  float cosI = clamp(-dot(d, n), 0.02, 1.0);
  float pwMin = t * pixelAngle;
  float pwMax = pwMin / cosI;

  float lat = asin(clamp(n.y, -1.0, 1.0));
  float lon = atan(n.x, n.z);
  if (lon < 0.0) lon += 2.0 * PI;
  float rowCoord = (lat + 0.5 * PI) / uRowAngle;
  int row = clamp(int(floor(rowCoord)), 0, uRows - 1);
  int cells = int(texelFetch(uBands, ivec2(row / uBandRows, 0), 0).r);
  float colCoord = lon / (2.0 * PI) * float(cells);
  int col = int(floor(colCoord)) % cells;
  float arc = 2.0 * PI * uR * cos(lat) / float(cells);
  vec2 q = vec2((fract(colCoord) - 0.5) * arc + uPhone.x * 0.5, (1.0 - fract(rowCoord)) * uPitch.y - (uPitch.y - uPhone.y) * 0.5);

  float revealDist = distance(n, uReveal.xyz);
  float lit = smoothstep(uReveal.w, uReveal.w * 0.7, revealDist);
  float cellPx = uPitch.x / pwMax;
  float fill = uPhone.x * uPhone.y / (uPitch.x * uPitch.y);
  float wave = waveOf(n, pwMax / uR);
  float density = (0.1 + 0.55 * wave * wave) * lit;
  float speck = speckle(rowCoord, colCoord, cellPx, density);
  vec3 tile = mix(mix(uCard, uBorder, 0.35), mix(uCard, uPrimary, 0.75), speck);
  vec3 far = mix(uBg, tile, fill);

  float detail = smoothstep(2.0, 6.0, cellPx);
  vec3 color = far;
  if (detail > 0.0) {
    float latC = -0.5 * PI + (float(row) + 0.5) * uRowAngle;
    float lonC = (float(col) + 0.5) / float(cells) * 2.0 * PI;
    vec3 dc = vec3(cos(latC) * sin(lonC), sin(latC), cos(latC) * cos(lonC));
    float offset = uSlot * (0.6 * hash(row, col) + 0.4 * fieldOf(dc));
    float total = (uTime + offset) / uSlot;
    float slot = floor(total);
    int base = (3 * col + 7 * row) % uCount;
    int tr = (base + int(slot)) % uCount;
    float phase = total - slot;
    float aa = mix(pwMin, pwMax, 0.5);
    float body = box(q - uPhone * 0.5, uPhone * 0.5, 32.0);
    float bodyCov = cover(body, aa);
    vec3 near = uBg;
    if (bodyCov > 0.0) {
      float cellLit = smoothstep(uReveal.w, uReveal.w * 0.9, distance(dc, uReveal.xyz));
      float zoom = smoothstep(14.0, 30.0, cellPx);
      vec3 ph = phone(q, tr, phase, aa, zoom * cellLit);
      float busy = blink(row, col, density / max(lit, 1e-3) * cellLit);
      ph = mix(ph, mix(uCard, uPrimary, 0.45), busy * (1.0 - zoom));
      ph = mix(mix(uCard, uBorder, 0.25), ph, 0.35 + 0.65 * cellLit);
      near = mix(uBg, ph, bodyCov);
    }
    color = mix(far, near, detail);
  }
  color = mix(color, uBg, smoothstep(0.3, 0.0, cosI) * 0.3);
  float edge = (limb - angle) / pixelAngle;
  color = mix(color, uBorder, clamp(1.5 - edge, 0.0, 1.0) * 0.9);
  outColor = vec4(color * alpha, alpha);
}
`;
