import assert from "node:assert/strict";
import { once } from "node:events";
import { createConnection, createServer, type Socket } from "node:net";
import { PassThrough, Writable } from "node:stream";
import { test } from "node:test";
import {
  BorrilError,
  BorrilNotFoundError,
  BorrilPermissionError,
  BorrilTimeoutError,
  BorrilValueError,
  encodeFrame,
  MAX_FRAME_BYTES,
  readFrame,
  WireError,
  writeFrame,
} from "../src/wire.ts";

function frame(body: string | Uint8Array): Buffer {
  const bytes = Buffer.from(body as string);
  const header = Buffer.alloc(4);
  header.writeUInt32BE(bytes.length);
  return Buffer.concat([header, bytes]);
}

function feed(...chunks: Uint8Array[]): PassThrough {
  const stream = new PassThrough();
  for (const chunk of chunks) stream.write(chunk);
  stream.end();
  return stream;
}

const later = () => new Promise((resolve) => setImmediate(resolve));

test("every error is a BorrilError with its own name", () => {
  for (const [type, name] of [
    [BorrilError, "BorrilError"],
    [BorrilValueError, "BorrilValueError"],
    [BorrilPermissionError, "BorrilPermissionError"],
    [BorrilTimeoutError, "BorrilTimeoutError"],
    [BorrilNotFoundError, "BorrilNotFoundError"],
    [WireError, "WireError"],
  ] as const) {
    const cause = new Error("cause");
    const error = new type("message", { cause });
    assert.ok(error instanceof BorrilError);
    assert.equal(error.name, name);
    assert.equal(error.message, "message");
    assert.equal(error.cause, cause);
  }
});

test("a frame is a big-endian length and compact JSON", () => {
  const encoded = encodeFrame({ v: "café", n: [1, null], skipped: undefined });
  const body = '{"v":"café","n":[1,null]}';
  assert.equal(encoded.readUInt32BE(0), Buffer.byteLength(body));
  assert.equal(encoded.subarray(4).toString("utf8"), body);
});

test("values JSON cannot carry are refused", () => {
  const cycle: Record<string, unknown> = {};
  cycle.self = cycle;
  for (const value of [Number.NaN, Infinity, -Infinity, "file-\udcff.txt", 1n, cycle]) {
    assert.throws(() => encodeFrame({ v: [value] }), WireError);
  }
  assert.throws(() => encodeFrame({ "key-\ud800": 1 }), WireError);
  assert.equal(encodeFrame({ v: "😀" }).subarray(4).toString("utf8"), '{"v":"😀"}');
});

test("an oversized body is refused before it is sent", () => {
  assert.throws(
    () => encodeFrame({ v: "x".repeat(MAX_FRAME_BYTES) }),
    /outbound frame length 16777224 exceeds max 16777216 bytes/,
  );
});

test("many frames in one chunk are read one at a time", async () => {
  const stream = feed(Buffer.concat([frame('{"a":1}'), frame('{"b":"é"}'), frame("{}")]));
  assert.deepEqual(await readFrame(stream), { a: 1 });
  assert.deepEqual(await readFrame(stream), { b: "é" });
  assert.deepEqual(await readFrame(stream), {});
  assert.equal(await readFrame(stream), null);
  assert.equal(await readFrame(stream), null);
});

test("a frame split into single bytes is put together again", async () => {
  const stream = new PassThrough();
  const bytes = Buffer.concat([frame('{"text":"héllo 😀"}'), frame('{"next":true}')]);
  const reading = (async () => [await readFrame(stream), await readFrame(stream)])();
  for (const byte of bytes) {
    stream.write(Uint8Array.of(byte));
    await later();
  }
  assert.deepEqual(await reading, [{ text: "héllo 😀" }, { next: true }]);
  stream.end();
  assert.equal(await readFrame(stream), null);
});

test("frames up to the largest size pass through a socket with backpressure", async () => {
  const server = createServer();
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const address = server.address();
  assert.ok(address !== null && typeof address === "object");
  const accepted = once(server, "connection") as Promise<[Socket]>;
  const client = createConnection(address.port, "127.0.0.1");
  const [peer] = await accepted;
  try {
    const big = "x".repeat(MAX_FRAME_BYTES - 16);
    const payloads = [{ v: big }, { n: 1 }, { v: big.slice(0, 3_000_000) }, { n: 2 }];
    const writing = Promise.all(payloads.map((payload) => writeFrame(client, payload)));
    for (const payload of payloads) assert.deepEqual(await readFrame(peer), payload);
    await writing;
    client.end();
    assert.equal(await readFrame(peer), null);
  } finally {
    client.destroy();
    peer.destroy();
    server.close();
  }
});

test("a stream that ends mid-frame is truncated, not finished", async () => {
  await assert.rejects(readFrame(feed(Uint8Array.of(0))), {
    name: "WireError",
    message: "unexpected EOF reading frame length header",
  });
  await assert.rejects(readFrame(feed(Uint8Array.of(0, 0, 0))), /length header/);
  await assert.rejects(readFrame(feed(Uint8Array.of(0, 0, 0, 5))), /reading frame body/);
  await assert.rejects(readFrame(feed(frame('{"a":1}').subarray(0, 9))), {
    name: "WireError",
    message: "unexpected EOF reading frame body",
  });
  assert.equal(await readFrame(feed()), null);
});

test("zero and oversized lengths are refused", async () => {
  await assert.rejects(readFrame(feed(Uint8Array.of(0, 0, 0, 0))), /empty zero-length frame/);
  await assert.rejects(
    readFrame(feed(Uint8Array.of(1, 0, 0, 1))),
    /frame length 16777217 exceeds max 16777216 bytes/,
  );
});

test("a body that is not a UTF-8 JSON object is refused", async () => {
  for (const body of [Uint8Array.of(0xff), "{not json", "\ufeff{}"]) {
    await assert.rejects(readFrame(feed(frame(body))), {
      name: "WireError",
      message: /^invalid frame body: /,
    });
  }
  for (const [body, type] of [
    ["[1]", "array"],
    ["null", "null"],
    ["3", "number"],
    ['"x"', "string"],
  ] as const) {
    await assert.rejects(readFrame(feed(frame(body))), {
      name: "WireError",
      message: `invalid frame body: expected a JSON object, got ${type}`,
    });
  }
});

test("a stalled frame times out, an idle stream does not", async () => {
  const stream = new PassThrough();
  const reading = readFrame(stream, { bodyTimeoutMs: 20 });
  await new Promise((resolve) => setTimeout(resolve, 60));
  stream.write(frame('{"a":1}'));
  assert.deepEqual(await reading, { a: 1 });

  for (const partial of [Uint8Array.of(0), Uint8Array.of(0, 0, 0, 9, 1, 2)]) {
    const stalled = new PassThrough();
    stalled.write(partial);
    await assert.rejects(readFrame(stalled, { bodyTimeoutMs: 20 }), {
      name: "WireError",
      message: "timed out reading frame body",
    });
  }
});

test("without a body timeout a slow frame is awaited", async () => {
  const stream = new PassThrough();
  const bytes = frame('{"a":1}');
  stream.write(bytes.subarray(0, 6));
  const reading = readFrame(stream, { bodyTimeoutMs: null });
  await new Promise((resolve) => setTimeout(resolve, 30));
  stream.write(bytes.subarray(6));
  assert.deepEqual(await reading, { a: 1 });
});

test("a broken stream rejects with its error and a closed one ends", async () => {
  const broken = new PassThrough();
  const reading = readFrame(broken);
  await later();
  broken.destroy(new Error("reset by peer"));
  await assert.rejects(reading, /reset by peer/);
  await assert.rejects(readFrame(broken), /reset by peer/);

  const closed = new PassThrough();
  const waiting = readFrame(closed);
  await later();
  closed.destroy();
  assert.equal(await waiting, null);
});

test("two reads at once are refused", async () => {
  const stream = new PassThrough();
  const first = readFrame(stream);
  await assert.rejects(readFrame(stream), BorrilError);
  stream.end(frame('{"a":1}'));
  assert.deepEqual(await first, { a: 1 });
});

test("writes wait for room and keep their order", async () => {
  const seen: Buffer[] = [];
  const pending: (() => void)[] = [];
  const slow = new Writable({
    highWaterMark: 8,
    write(chunk: Buffer, _encoding, done) {
      seen.push(chunk);
      pending.push(done);
    },
  });
  const settled: number[] = [];
  const writes = Array.from({ length: 20 }, (_, n) =>
    writeFrame(slow, { n }).then(() => settled.push(n)),
  );
  await later();
  assert.equal(seen.length, 1);
  assert.deepEqual(settled, []);
  while (settled.length < 20) {
    pending.shift()?.();
    await later();
  }
  await Promise.all(writes);
  assert.deepEqual(
    seen.map((bytes) => JSON.parse(bytes.subarray(4).toString()).n),
    Array.from({ length: 20 }, (_, n) => n),
  );
});

test("a payload that cannot be sent leaves the stream usable", async () => {
  const stream = new PassThrough();
  await assert.rejects(writeFrame(stream, { v: Number.NaN }), WireError);
  await writeFrame(stream, { v: 1 });
  assert.deepEqual(await readFrame(stream), { v: 1 });
});

test("writing to a stream that closes rejects every waiting write", async () => {
  const stuck = new Writable({ highWaterMark: 1, write() {} });
  stuck.on("error", () => {});
  const writes = [writeFrame(stuck, { n: 1 }), writeFrame(stuck, { n: 2 })];
  const results = Promise.allSettled(writes);
  await later();
  stuck.destroy(new Error("broken pipe"));
  for (const result of await results) {
    assert.equal(result.status, "rejected");
    assert.match(String(result.reason), /broken pipe/);
    assert.ok(!(result.reason instanceof WireError));
  }
  const closed = new PassThrough();
  closed.destroy();
  await assert.rejects(writeFrame(closed, {}), { name: "BorrilError", message: "Connection lost" });
});
