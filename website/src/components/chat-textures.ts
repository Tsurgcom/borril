import {
  type Atlas,
  atlasWidth,
  previewWidth,
  textBand,
} from "@/components/chat-atlas";
import { cellsInRow, rowCount } from "@/components/chat-camera";
import type { Land } from "@/components/chat-land";
import { landHeight, landWidth } from "@/components/chat-rows";
import type { Work } from "@/components/chat-work";

export const textureNames = [
  "uText",
  "uPreviews",
  "uEvents",
  "uLookup",
  "uRows",
  "uLand",
];

type Image = {
  format: [number, number, number];
  width: number;
  height: number;
  pixels: ArrayBufferView;
};

export function* loadTextures(
  gl: WebGL2RenderingContext,
  atlas: Atlas,
  land: Land,
): Work<void> {
  const flat = gl.TEXTURE_2D;
  const layers = gl.TEXTURE_2D_ARRAY;
  const byte = gl.UNSIGNED_BYTE;
  gl.pixelStorei(gl.UNPACK_ALIGNMENT, 1);

  const bind = (name: string, target: number, smooth: boolean) => {
    gl.activeTexture(gl.TEXTURE0 + textureNames.indexOf(name));
    gl.bindTexture(target, gl.createTexture());
    const filter = smooth ? gl.LINEAR : gl.NEAREST;
    gl.texParameteri(target, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
    gl.texParameteri(target, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
    gl.texParameteri(target, gl.TEXTURE_MIN_FILTER, filter);
    gl.texParameteri(target, gl.TEXTURE_MAG_FILTER, filter);
  };
  const shrink = (target: number) => {
    gl.generateMipmap(target);
    gl.texParameteri(target, gl.TEXTURE_MIN_FILTER, gl.LINEAR_MIPMAP_LINEAR);
  };
  const table = (name: string, { format, width, height, pixels }: Image) => {
    const [inside, outside, type] = format;
    bind(name, flat, false);
    gl.texImage2D(flat, 0, inside, width, height, 0, outside, type, pixels);
  };

  bind("uText", flat, true);
  const { textHeight } = atlas;
  const levels = Math.floor(Math.log2(Math.max(atlasWidth, textHeight))) + 1;
  gl.texStorage2D(flat, levels, gl.R8, atlasWidth, textHeight);
  for (let top = 0; top < textHeight; top += textBand) {
    gl.texSubImage2D(flat, 0, 0, top, gl.RED, byte, atlas.text(top));
    yield;
  }
  shrink(flat);
  yield;

  bind("uPreviews", layers, true);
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
  shrink(layers);
  const sharp = gl.getExtension("EXT_texture_filter_anisotropic");
  if (sharp) gl.texParameterf(layers, sharp.TEXTURE_MAX_ANISOTROPY_EXT, 4);
  yield;

  bind("uLand", flat, true);
  gl.texParameteri(flat, gl.TEXTURE_WRAP_S, gl.REPEAT);
  gl.texImage2D(
    flat,
    0,
    gl.R8,
    landWidth,
    landHeight,
    0,
    gl.RED,
    byte,
    land.mask,
  );
  shrink(flat);
  yield;

  table("uEvents", {
    format: [gl.RGBA32F, gl.RGBA, gl.FLOAT],
    width: atlas.eventsWidth,
    height: atlas.count,
    pixels: atlas.events,
  });
  table("uLookup", {
    format: [gl.RGBA8, gl.RGBA, byte],
    width: atlas.lookupWidth,
    height: atlas.count,
    pixels: atlas.lookup,
  });
  table("uRows", {
    format: [gl.R32F, gl.RED, gl.FLOAT],
    width: rowCount,
    height: 1,
    pixels: Float32Array.from({ length: rowCount }, (_, row) =>
      cellsInRow(row),
    ),
  });
}
