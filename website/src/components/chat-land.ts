import {
  type Cell,
  cellCenter,
  cellsInRow,
  type Place,
  rowAngle,
  rowCount,
} from "@/components/chat-camera";
import { rings } from "@/components/chat-land.json";

export const landWidth = 2048;
export const landHeight = 1024;

export type Land = {
  mask: Uint8Array;
  standing: (row: number, col: number) => boolean;
  nearest: (place: Place, limit?: number) => Cell | null;
  outlook: (place: Place) => Place;
};

function corners(ring: string) {
  const points: [number, number][] = [];
  const at = [0, 0];
  let axis = 0;
  let value = 0;
  let shift = 0;
  for (const letter of ring) {
    const bits = letter.charCodeAt(0) - 63;
    value |= (bits & 31) << shift;
    shift += 5;
    if (bits >= 32) continue;
    at[axis] += value & 1 ? ~(value >> 1) : value >> 1;
    if (axis === 1) points.push([at[0] / 10, at[1] / 10]);
    axis = 1 - axis;
    value = 0;
    shift = 0;
  }
  return points;
}

function drawMask() {
  const mask = new Uint8Array(landWidth * landHeight);
  const canvas = document.createElement("canvas");
  canvas.width = landWidth;
  canvas.height = landHeight;
  const ctx = canvas.getContext("2d", { willReadFrequently: true });
  if (!ctx) return mask;
  ctx.beginPath();
  for (const ring of rings) {
    for (const shift of [0, landWidth]) {
      const points = corners(ring).map(([lon, lat]) => [
        (lon / 360) * landWidth + shift,
        (lat / 180 + 0.5) * landHeight,
      ]);
      let [x, y] = points[points.length - 1];
      for (const [i, [nextX, nextY]] of [...points, points[0]].entries()) {
        const middle = [(x + nextX) / 2, (y + nextY) / 2] as const;
        if (i === 0) ctx.moveTo(...middle);
        else ctx.quadraticCurveTo(x, y, ...middle);
        [x, y] = [nextX, nextY];
      }
      ctx.closePath();
    }
  }
  ctx.fill("evenodd");
  const { data } = ctx.getImageData(0, 0, landWidth, landHeight);
  for (let i = 0; i < mask.length; i++) mask[i] = data[i * 4 + 3];
  return mask;
}

function apart(a: Place, b: Place) {
  const lat = Math.sin((a.lat - b.lat) / 2);
  const lon = Math.sin((a.lon - b.lon) / 2);
  const chord = lat * lat + Math.cos(a.lat) * Math.cos(b.lat) * lon * lon;
  return 2 * Math.asin(Math.min(1, Math.sqrt(chord)));
}

export function buildLand(): Land {
  const mask = drawMask();

  const standing = (row: number, col: number) => {
    const x = Math.floor(((2 * col + 1) * landWidth) / (2 * cellsInRow(row)));
    const y = Math.floor(((2 * row + 1) * landHeight) / (2 * rowCount));
    return mask[y * landWidth + x] > 127;
  };

  const nearest = (place: Place, limit = Math.PI) => {
    const middle = Math.floor((place.lat + Math.PI / 2) / rowAngle);
    const turn = place.lon / (2 * Math.PI);
    let best: Cell | null = null;
    let distance = limit;
    const tryRow = (row: number) => {
      const cells = cellsInRow(row);
      const start = Math.floor((turn - Math.floor(turn)) * cells);
      for (let step = 0; step <= cells / 2; step++) {
        let within = false;
        for (const side of step ? [start + step, start - step] : [start]) {
          const cell = cellCenter(row, (side + cells) % cells);
          const far = apart(place, cell);
          if (far >= distance) continue;
          within = true;
          if (!standing(row, cell.col)) continue;
          best = cell;
          distance = far;
        }
        if (!within) return;
      }
    };
    for (let away = 0; (away - 1) * rowAngle < distance; away++) {
      for (const row of away ? [middle + away, middle - away] : [middle]) {
        if (row >= 0 && row < rowCount) tryRow(row);
      }
      if (away > rowCount) break;
    }
    return best;
  };

  const outlook = (place: Place) => {
    const samples: { place: Place; weight: number }[] = [];
    for (let row = 16; row < landHeight; row += 32) {
      const lat = (row / landHeight - 0.5) * Math.PI;
      for (let col = 16; col < landWidth; col += 32) {
        if (mask[row * landWidth + col] < 128) continue;
        const lon = (col / landWidth) * 2 * Math.PI;
        samples.push({ place: { lat, lon }, weight: Math.cos(lat) });
      }
    }
    let best = place;
    let most = 0;
    for (let north = -0.4; north <= 0.4; north += 0.1) {
      for (let east = -0.6; east <= 0.6; east += 0.1) {
        const lat = place.lat * 0.6 + north * 0.6;
        const view = { lat, lon: place.lon + east };
        const turned = apart(place, view);
        if (turned > 0.75) continue;
        let seen = 0;
        for (const sample of samples) {
          const facing = Math.cos(apart(view, sample.place));
          if (facing > 0.2) seen += facing * sample.weight;
        }
        const value = seen * (1 - 0.6 * turned * turned) - 12 * lat * lat;
        if (value <= most) continue;
        most = value;
        best = view;
      }
    }
    return best;
  };

  return { mask, standing, nearest, outlook };
}
