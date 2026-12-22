import { cellsInRow, isBare, rowCount } from "@/components/chat-camera";

export const landWidth = 2048;
export const landHeight = 1024;

export type Row = { cells: number; spots: Uint32Array };

export function rowsOf(mask: Uint8Array) {
  const rows: (Row | undefined)[] = [];
  return (index: number) => {
    const known = rows[index];
    if (known) return known;
    const cells = cellsInRow(index);
    const line =
      Math.floor(((2 * index + 1) * landHeight) / (2 * rowCount)) * landWidth;
    const spots = new Uint32Array(cells);
    let size = 0;
    for (let col = 0; col < cells && !isBare(index); col++) {
      const x = Math.floor(((2 * col + 1) * landWidth) / (2 * cells));
      if (mask[line + x] > 127) spots[size++] = index | (col << 16);
    }
    const made = { cells, spots: spots.slice(0, size) };
    rows[index] = made;
    return made;
  };
}
