import assert from "node:assert/strict";
import { existsSync, statSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { Agent, BorrilRpcError, PermissionMode, Sandbox } from "../src/index.ts";
import {
  BORRILD_BIN,
  bwrapWorks,
  caught,
  mockedAgent,
  startAgent,
  tempDir,
} from "./support/daemon.ts";
import {
  type Block,
  MOCK_MODEL,
  type ModelBody,
  modelServer,
  textReply,
  toolResults,
  toolUse,
} from "./support/model.ts";

const PROBE = "ulimit -St; ulimit -n; grep -c : /proc/net/dev";
const RESULT_HEADER_KEYS = new Set([
  "id",
  "status",
  "exit_code",
  "signal",
  "timed_out",
  "cancelled",
  "sandboxed",
  "running_secs",
]);
const needsBwrap = { skip: !bwrapWorks() };

function bashOutput(body: ModelBody | undefined, callId: string): string[] {
  const content = toolResults(body).get(callId);
  let text =
    typeof content === "string"
      ? content
      : (content as Block[]).map((block) => block.text ?? "").join("");
  if (text.startsWith("<untrusted_data ")) {
    text = text.slice(text.indexOf(">\n") + 2, text.lastIndexOf("\n</untrusted_data>"));
  }
  const lines = text.split("\n");
  if (RESULT_HEADER_KEYS.has(lines[0]?.split(":", 1)[0] ?? "")) lines.shift();
  return lines.join("\n").split(/\s+/).filter(Boolean);
}

test("a networked sandbox needs the operator's flag", async (t) => {
  const server = await modelServer(t, []);
  const agent = new Agent({
    model: MOCK_MODEL,
    plugins: ["sandbox-net"],
    provider: server.provider,
    borrildBin: BORRILD_BIN,
  });
  t.after(() => agent.close());
  const refused = await caught(BorrilRpcError, agent.start());
  assert.match(refused.message, /--sandbox-network/);
  assert.match(refused.message, /Sandbox\(network=True\)/);
});

test("only sandboxed agents have a workspace", async (t) => {
  const { agent } = await mockedAgent(t, []);
  const plain = await caught(BorrilRpcError, agent.session("alice").workspace());
  assert.match(plain.message, /sandbox plugin/);
  const missing = await caught(BorrilRpcError, agent.client.sandboxWorkspace("missing", "alice"));
  assert.match(missing.message, /unknown template/);
});

test("limits reach commands and the network stays off", needsBwrap, async (t) => {
  const { agent, server } = await mockedAgent(
    t,
    [toolUse("toolu_p", "bash", { command: PROBE }), textReply("ok")],
    { plugins: ["sandbox"], sandbox: new Sandbox({ cpuSecs: 3, maxOpenFiles: 200 }) },
  );
  await agent.run("Probe.");
  assert.deepEqual(bashOutput(server.bodies.at(-1), "toolu_p"), ["3", "200", "1"]);
});

test("hosts seed the workspace and mount read-only paths", needsBwrap, async (t) => {
  const project = tempDir(t);
  writeFileSync(join(project, "notes.txt"), "from the project\n");
  const { agent, server } = await mockedAgent(
    t,
    [
      toolUse("toolu_r", "bash", {
        command: `cat seed.txt ${project}/notes.txt; touch ${project}/x 2>&1`,
      }),
      textReply("ok"),
    ],
    { name: "seeded", plugins: ["sandbox"], sandbox: new Sandbox({ readOnlyPaths: [project] }) },
  );
  const session = agent.session("alice");
  const workspace = await session.workspace();
  assert.ok(statSync(workspace).isDirectory());
  assert.equal(await session.workspace(), workspace);
  assert.notEqual(await agent.session("bob").workspace(), workspace);
  writeFileSync(join(workspace, "seed.txt"), "seeded by the host\n");
  await session.run("Read them.");
  const output = bashOutput(server.bodies.at(-1), "toolu_r").join(" ");
  assert.ok(output.includes("seeded by the host"), output);
  assert.ok(output.includes("from the project"), output);
  assert.ok(output.includes("Read-only"), output);
  assert.equal(existsSync(join(project, "x")), false);
});

test("the network flag offers sandbox-net and keeps sandbox offline", needsBwrap, async (t) => {
  const { agent: online, server } = await mockedAgent(
    t,
    [
      toolUse("toolu_on", "bash", { command: PROBE }),
      textReply("online"),
      toolUse("toolu_off", "bash", { command: PROBE }),
      textReply("offline"),
    ],
    {
      plugins: ["sandbox-net"],
      sandbox: new Sandbox({ network: true }),
      permissionMode: PermissionMode.ALLOW_ALL,
    },
  );
  await online.run("Probe.");
  const offline = await startAgent(t, {
    name: "a216",
    plugins: ["sandbox"],
    client: online.client,
  });
  await offline.run("Probe.");
  assert.ok(Number(bashOutput(server.bodies[1], "toolu_on").at(-1)) > 1);
  assert.equal(bashOutput(server.bodies.at(-1), "toolu_off").at(-1), "1");
});
