/**
 * A host that connects to a daemon you run yourself, with your own models.
 *
 * The daemon accepts one host connection at a time: extra agents in that host
 * process share its connection with `client`, and other processes connect as
 * `role: "client"` or as observers. A second host connection is refused unless
 * it passes `takeover: true`. The daemon's `--models` file adds providers and
 * models to the built-in catalog; `borril.models.example.json` adds a vLLM
 * server on localhost, and `VLLM_URL` in the daemon's environment points it
 * elsewhere. The daemon owns the database, so conversations outlive every
 * client that connects.
 *
 *     mkdir -p ~/.cache/borril
 *     target/debug/borrild --socket ~/.cache/borril/borril.sock --db borril.db \
 *         --models sdk/python/examples/borril.models.example.json
 *
 * Then, in another terminal:
 *
 *     node sdk/typescript/examples/05-shared-daemon.ts
 */

import { homedir } from "node:os";
import { join } from "node:path";
import { Agent } from "borril";

export const agent = new Agent({
  name: "local-coder",
  model: "local_vllm/qwen3-coder-32b",
  instructions: "You are a terse coding assistant. Answer with code first.",
  socket: process.env.BORRIL_SOCKET ?? join(homedir(), ".cache/borril/borril.sock"),
});

if (process.argv[1] === import.meta.filename) {
  await agent.repl({ session: "me" });
  await agent.close();
}
