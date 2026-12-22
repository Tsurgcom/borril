// Runs a fleet of Pi Durable conversations in one Node.js process on the workload of
// `fleet_host`, for `fleet.py`. Storage is SQLite and `bash` runs without a sandbox.
//
// Copy it to a directory of its own first, for example target/bench-js:
//
//   npm install --ignore-scripts @earendil-works/pi-durable@1.11.0
//   node pi_durable_fleet.mjs --agents 100 --dir <dir> --base-url <url>

import { appendFileSync, mkdirSync } from "node:fs";
import { join } from "node:path";
import { BACKGROUND_CONTEXT as context } from "@earendil-works/chord/context";
import { createModels } from "@earendil-works/pi-ai/models";
import { openaiProvider } from "@earendil-works/pi-ai/providers/openai";
import { createRegistry, Harness } from "@earendil-works/pi-durable";
import { NodeExecutionEnv } from "@earendil-works/pi-durable/env/node";
import { openNodeSqliteStorage } from "@earendil-works/pi-durable/storage/sqlite/node";
import { CodingTools } from "@earendil-works/pi-durable/tools";

const options = {};
for (let i = 2; i < process.argv.length; i += 2) options[process.argv[i].slice(2)] = process.argv[i + 1];
const agents = Number(options.agents ?? 1);
const seconds = Number(options.seconds ?? 30);
const ramp = Number(options["ramp-s"] ?? 5);
const fillTurns = Number(options["fill-turns"] ?? 0);
const contextWindow = Number(options.window ?? 0);

process.env.OPENAI_API_KEY = "x";
const provider = openaiProvider();
const listed = provider.getModels.bind(provider);
provider.getModels = (...args) => listed(...args).map((model) => ({
	...model,
	baseUrl: options["base-url"],
	contextWindow: contextWindow || model.contextWindow,
}));
const models = createModels();
models.setProvider(provider);
const registry = createRegistry();
registry.install(CodingTools);

const harness = await Harness.open(
	await openNodeSqliteStorage(join(options.dir, "pi.sqlite")),
	{ models, registry, env: ({ cwd }) => new NodeExecutionEnv({ cwd: cwd ?? options.dir }) },
	context,
);
const FILL_MESSAGE = "Write 25000 tokens of notes.";
const MESSAGE = "Add the notes file, list the open todos in it and check the total.";
const sleep = (ms) => new Promise((done) => setTimeout(done, ms));
const started = performance.now();
const until = started + seconds * 1000;
const latencies = [];
const failures = {};

async function user(n) {
	await sleep((ramp * 1000 * n) / agents);
	const cwd = join(options.dir, `work-${n}`);
	mkdirSync(cwd, { recursive: true });
	const conversation = await harness.createConversation(
		{ ownership: { kind: "ownerless" }, agent: { model: { provider: "openai", modelId: "gpt-5.5" }, cwd } },
		context,
	);
	let deadline = until;
	for (let turn = 0; turn < fillTurns || performance.now() < deadline; turn++) {
		const fill = turn < fillTurns;
		const sent = performance.now();
		const submission = await conversation.submit({ type: "input", content: fill ? FILL_MESSAGE : MESSAGE }, context);
		const settled = await submission.wait(context);
		const ended = performance.now();
		if (options["turns-log"]) {
			const failure = settled.status === "done" ? null : settled;
			const at = (time) => performance.timeOrigin + time;
			const line = { agent: n, turn, fill, sent_ms: at(sent), ended_ms: at(ended), failure };
			appendFileSync(options["turns-log"], `${JSON.stringify(line)}\n`);
		}
		if (turn + 1 === fillTurns) deadline = ended + seconds * 1000;
		if (settled.status === "done") {
			if (!fill) latencies.push(ended - sent);
		} else {
			const why = JSON.stringify(settled).slice(0, 200);
			failures[why] = (failures[why] ?? 0) + 1;
		}
	}
}

await Promise.all(
	Array.from({ length: agents }, (_, n) =>
		user(n).catch((error) => {
			const why = String(error?.stack ?? error).slice(0, 300);
			failures[why] = (failures[why] ?? 0) + 1;
		}),
	),
);
const elapsed = (performance.now() - started) / 1000;
latencies.sort((a, b) => a - b);
const at = (share) => Math.round(latencies[Math.min(latencies.length - 1, Math.floor(latencies.length * share))] ?? 0);
console.log(
	JSON.stringify({
		agents,
		mode: "pi-durable",
		elapsed_s: Math.round(elapsed),
		turns: latencies.length,
		turns_per_s: Math.round((latencies.length / elapsed) * 10) / 10,
		failures,
		turn_ms: { p50: at(0.5), p95: at(0.95), p99: at(0.99) },
	}),
);
await harness.close(context);
process.exit(0);
