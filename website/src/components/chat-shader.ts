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
  float lon = turn * 2.0 * PI;
  float region = 0.5 + 0.25 * sin(9.0 * lon + 3.0 * sin(7.0 * lat)) + 0.25 * sin(13.0 * lat + 2.0 * sin(5.0 * lon));
  float day = 0.5 + 0.5 * sin(lon - 1.1 * sin(lat) + 2.0 - beat(3.0));
  float a = 0.5 + 0.5 * sin(3.0 * lon + 5.0 * lat + 2.0 * region - beat(29.0));
  float b = 0.5 + 0.5 * sin(2.0 * lon - 8.0 * lat + 3.0 * region + 2.0 + beat(23.0));
  float fronts = pow(a, 7.0) + pow(b, 7.0);
  return clamp(0.12 + region * (0.25 + 0.4 * day) + 0.6 * fronts, 0.0, 1.0);
}

bool standing(int row, int col, int cells) {
  ivec2 size = textureSize(uLand, 0);
  ivec2 at = ivec2(((2 * col + 1) * size.x) / (2 * cells), ((2 * row + 1) * size.y) / (2 * uRowCount));
  return texelFetch(uLand, at, 0).r > 0.5;
}

float arrived(float away, float order) {
  return clamp((uFront - away) / (0.3 * uFront) - order, 0.0, 1.0);
}
`;

const chat = `
const float LINE = 21.0;
const float LOG_TOP = 60.0;
const float LOG_BOTTOM = 556.0;
const float FIELD_TOP = 568.0;
const float FIELD_Y = 588.0;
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

vec3 bar(vec3 col, vec2 q, int chat, int count, float glow, float open, vec2 foot, float px, float close, float lod) {
  vec2 p = q - vec2(168.0, 32.0);
  float d = length(p);
  float r = max(20.0, 2.0 * px);
  if (q.y > 80.0 && d > r + px) return col;

  vec2 side = vec2(q.x < 168.0 ? q.x - 32.0 : q.x - 304.0, q.y - 32.0);
  float disc = cover(side, vec2(20.0), 20.0, 0.0, foot);
  if (disc > 0.0) {
    col = mix(col, mix(uLine, uBg, cover(side, vec2(20.0), 20.0, 1.0, foot)), disc);
    float arrow = min(apart(side, vec2(2.5, 5.0), vec2(-2.5, 0.0)), apart(side, vec2(-2.5, 0.0), vec2(2.5, -5.0))) - 0.833;
    float dots = length(vec2(min(abs(side.x), abs(abs(side.x) - 5.833)), side.y)) - 1.667;
    col = mix(col, uSecondaryFg, clamp(0.5 - (q.x < 168.0 ? arrow : dots) / px, 0.0, 1.0) * close);
  }

  vec4 orb = item(chat, count, 1);
  vec4 name = item(chat, count, 2);
  col = mix(col, uPrimary, 0.4 * glow * open * clamp((30.0 - d) / 12.0, 0.0, 1.0));
  float ball = clamp(0.5 - (d - r) / px, 0.0, 1.0) * open;
  if (ball > 0.0) {
    float t = length(p * 20.0 / r - orb.xy) / 34.0;
    vec3 body = t < 0.45
      ? mix(mix(uPrimary, uShine, 0.75), uPrimary, t / 0.45)
      : mix(uPrimary, mix(uPrimary, uShade, orb.z), min(1.0, (t - 0.45) / 0.55));
    float ring = clamp(1.0 - abs(d * 20.0 / r - orb.w) / 1.5, 0.0, 1.0);
    body = mix(body, uShine, 0.45 * ring);
    col = mix(col, mix(uPrimary, body, smoothstep(6.0, 2.0, px)), ball);
  }

  vec2 b = q - vec2(168.0, 57.0);
  vec2 pill = vec2(name.w * 0.5, 11.0);
  float plate = cover(b, pill, 11.0, 0.0, foot) * open * smoothstep(5.0, 2.5, px);
  if (plate > 0.0) {
    vec3 face = mix(uLine, uBg, cover(b, pill, 11.0, 1.0, foot));
    vec2 at = b + pill - vec2(10.0, 1.0);
    if (at.x > -1.0 && at.x < name.z + 1.0 && at.y > 0.0 && at.y < 20.0) {
      face = mix(face, uSecondaryFg, inked(name.xy, at, lod));
    }
    col = mix(col, face, plate);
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
    col = mix(col, mix(far, near, close), open * clamp((q.y - LOG_TOP) / 44.0, 0.0, 1.0));
  }

  float work = when.x < 0.5 ? clamp((s - when.z) / 0.4, 0.0, 1.0) : 1.0 - clamp((s - when.w) / 0.4, 0.0, 1.0);
  col = bar(col, q, chat, count, 0.45 + work * (0.3 + 0.25 * sin(s * 2.4)), open, foot, px, close, lod);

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
float dots(float rowAt, float turn, float away, float lit, vec2 foot, vec4 grad, float cosI) {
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
  if (!standing(row, col, cells)) return 0.0;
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
  float r = gap * (0.17 + 0.28 * glow) * sqrt(keep) * arrived(away, h);
  float spot = clamp(r - length(px) + 0.5, 0.0, 1.0) * min(1.0, r) * (0.4 + 0.6 * glow);
  return mix(0.1 + lit * 0.4, spot, smoothstep(0.03, 0.09, cosI));
}

float pop(float p) {
  float k = p - 1.0;
  return p >= 1.0 ? 1.0 : 0.6 + 0.4 * (1.0 + 2.7 * k * k * k + 1.7 * k * k);
}

void main() {
  float unit = 2.0 * uTanHalf / uRes.y;
  vec2 at = (gl_FragCoord.xy - uMiddle) * unit;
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
  float away = length(n - uHomeAt) * uR;
  float veil = arrived(away, 0.0);
  if (veil <= 0.0 && away > uPhone.y) {
    outColor = vec4(0.0);
    return;
  }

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
  float rowIn = uRowAt.y + (lat - uLat.x) / uRowAngle;
  float turned = atan(n.x, n.z) / (2.0 * PI);
  float turn = fract(turned + uTurn.x + uTurn.y);
  int row = clamp(int(uRowAt.x) + int(floor(rowIn)), 0, uRowCount - 1);
  int cells = cellsIn(row);
  float first = uTurn.x * float(cells);
  float colIn = fract(first) + (uTurn.y + turned) * float(cells);
  int col = (int(floor(first)) + int(floor(colIn)) + 2 * cells) % cells;
  float arc = uWidth * ring / float(cells);
  vec2 p = vec2((fract(colIn) - 0.5) * arc, (0.5 - fract(rowIn)) * uPitch.y);

  vec2 cellPx = vec2(arc, uPitch.y) / foot / uScale;
  float size = min(cellPx.x, cellPx.y);
  float deep = smoothstep(90.0, 14.0, cellPx.x);
  float rim = pow(1.0 - cosI, 1.6);
  vec2 map = vec2(turn, lat / PI + 0.5);
  vec2 texels = vec2(foot.x / (uWidth * max(ring, 0.05)), foot.y / (uR * PI)) * vec2(textureSize(uLand, 0));
  float coarse = max(texels.x, texels.y);
  float level = log2(max(coarse, 1.0));
  float shore = textureLod(uLand, map, level).r;
  shore = clamp((shore - 0.5) / min(coarse, 1.0) + 0.5, 0.0, 1.0);
  bool near = textureLod(uLand, map, level + 3.0).r > 0.0;
  vec3 color = mix(uBg, mix(mix(uBg, uSea, 0.45 + 0.55 * rim), mix(uGround, uRim, rim), shore), deep);

  bool home = ivec2(row, col) == uHome;
  float order = hash(row, col);
  float lit = near ? activity(lat, turn) : 0.0;
  float detail = smoothstep(6.0, 12.0, size);
  float shown = 0.0;
  if (near && detail > 0.0 && (home || standing(row, col, cells))) {
    vec3 middle = n - (east * p.x - north * p.y) / uR;
    float ready = home ? 1.0 : arrived(length(middle - uHomeAt) * uR, order);
    float grown = home ? uPop : pop(ready);
    vec2 q = p / grown + uPhone * 0.5;
    foot /= grown;
    grad /= grown;
    float body = ready > 0.0 ? cover(p / grown, uPhone * 0.5, 32.0, 0.0, foot) * ready : 0.0;
    if (body > 0.0) {
      float clock = uTime + uSlot * order;
      float slot = floor(clock / uSlot);
      int chat = (3 * col + 5 * row + int(slot)) % uChats;
      float px = max(foot.x, foot.y);
      float busy;
      vec3 face = phone(q, chat, clock - slot * uSlot, foot, grad, px, busy);
      float tint = smoothstep(150.0, 40.0, cellPx.x) * busy * (0.05 + 0.3 * lit);
      face = mix(face, uPrimary, tint);
      float edge = home ? 1.0 + smoothstep(220.0, 110.0, cellPx.x) * max(0.0, 2.0 * uScale * px - 1.0) : 1.0;
      face = mix(edge > 1.0 ? uPrimary : uLine, face, cover(p / grown, uPhone * 0.5, 32.0, edge, foot));
      if (ivec2(row, col) != uFocus) face = mix(face, uBg, uDim * smoothstep(40.0, 200.0, cellPx.x));
      shown = body * detail;
      color = mix(color, face, shown);
    }
    foot *= grown;
    grad *= grown;
  }
  float small = 1.0 - smoothstep(9.0, 18.0, size);
  if (near && small > 0.0) {
    color = mix(color, uPrimary, small * dots(uRowAt.x + rowIn, turn, away, min(1.0, lit + 0.3 * rim * rim), foot, grad, cosI));
  }
  color = mix(color, uLine, clamp(1.6 * uScale - inside, 0.0, 1.0) * deep);
  float mark = length(gl_FragCoord.xy - uMark.xy) / uScale;
  color = mix(color, uBg, clamp(8.5 - mark, 0.0, 1.0) * uMark.z);
  color = mix(color, uPrimary, clamp(5.5 - mark, 0.0, 1.0) * uMark.z);
  float border = min(gl_FragCoord.y, uRes.y - gl_FragCoord.y) / (80.0 * uScale);
  float fade = smoothstep(1.0, 1.4, uR / (sqrt(c) * uTanHalf));
  if (home) fade *= veil;
  if (ivec2(row, col) == uFocus) fade *= 1.0 - smoothstep(0.0, 0.6, uDim);
  alpha *= mix(1.0, smoothstep(0.0, 1.0, border), fade);
  outColor = vec4(color, 1.0) * alpha * max(veil, shown);
}
`;

export const fragmentSource = `#version 300 es
precision highp float;
precision highp int;
precision highp sampler2D;
precision mediump sampler2DArray;

uniform vec2 uRes;
uniform vec2 uMiddle;
uniform float uScale;
uniform float uTanHalf;
uniform vec3 uPos;
uniform float uAlt;
uniform vec3 uForward;
uniform vec3 uRight;
uniform vec3 uUp;
uniform vec3 uLat;
uniform vec2 uRowAt;
uniform vec2 uTurn;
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
uniform vec3 uHomeAt;
uniform float uPop;
uniform float uFront;
uniform vec3 uMark;
uniform ivec2 uFocus;
uniform float uDim;
uniform vec3 uPlaceholder;
uniform sampler2D uText;
uniform sampler2D uEvents;
uniform sampler2D uLookup;
uniform sampler2D uRows;
uniform sampler2D uLand;
uniform sampler2DArray uPreviews;
uniform vec3 uBg;
uniform vec3 uSea;
uniform vec3 uGround;
uniform vec3 uRim;
uniform vec3 uShine;
uniform vec3 uShade;
uniform vec3 uCard;
uniform vec3 uLine;
uniform vec3 uPrimary;
uniform vec3 uPrimaryFg;
uniform vec3 uSecondary;
uniform vec3 uSecondaryFg;
uniform vec3 uMuted;

out vec4 outColor;
${planet}${chat}${main}`;
