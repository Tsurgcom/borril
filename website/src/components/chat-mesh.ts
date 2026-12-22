export class Mesh {
  readonly corners: number;
  private held = 0;
  private buffer: WebGLBuffer;

  constructor(
    private readonly gl: WebGL2RenderingContext,
    private readonly across: number,
  ) {
    this.corners = (across + 1) ** 2;
    this.buffer = gl.createBuffer();
  }

  hold(count: number) {
    const { gl, across, corners } = this;
    const size = across * across * 6;
    gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, this.buffer);
    if (count > this.held) {
      this.held = Math.max(256, count * 2);
      const order = new Uint32Array(this.held * size);
      let i = 0;
      for (let copy = 0; copy < this.held; copy++) {
        for (let square = 0; square < across * across; square++) {
          const row = Math.floor(square / across) * (across + 1);
          const at = copy * corners + row + (square % across);
          const below = at + across + 1;
          order[i++] = at;
          order[i++] = below;
          order[i++] = at + 1;
          order[i++] = at + 1;
          order[i++] = below;
          order[i++] = below + 1;
        }
      }
      gl.bufferData(gl.ELEMENT_ARRAY_BUFFER, order, gl.STATIC_DRAW);
    }
    return count * size;
  }
}
