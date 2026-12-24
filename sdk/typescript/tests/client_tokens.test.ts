import assert from "node:assert/strict";
import { test } from "node:test";
import { inspect } from "node:util";
import {
  BorrilRpcError,
  BorrilValueError,
  type ClientPermission,
  ClientToken,
} from "../src/index.ts";
import { scriptedAgent } from "./support/daemon.ts";

test("tokens are issued, listed, exported and revoked", async (t) => {
  const agent = await scriptedAgent(t, ["ok"]);
  const ada = agent.session("ada");
  const bob = agent.session("bob");
  const plain = await ada.clientToken();
  const full = await ada.clientToken({
    allow: ["read", "approve"],
    show: ["tools"],
    ttl: "1m",
    principal: "ada@example.com",
    hostTruth: { plan: "pro" },
  });
  await bob.clientToken({ ttl: 3_600_000 });
  assert.notEqual(plain.token, full.token);
  assert.deepEqual(JSON.parse(JSON.stringify(plain)), {
    token: plain.token,
    expires_at_ms: plain.expiresAtMs,
  });

  const listed = await ada.clientTokens();
  assert.equal(listed.length, 2);
  const first = listed.find(({ tokenId }) => tokenId === plain.tokenId);
  assert.ok(first);
  assert.equal(first.principal, "ada");
  assert.deepEqual(first.allow, ["read", "send"]);
  assert.deepEqual(first.show, []);
  assert.equal(first.expiresAtMs - first.createdAtMs, 900_000);
  const second = listed.find(({ tokenId }) => tokenId === full.tokenId);
  assert.ok(second);
  assert.equal(second.principal, "ada@example.com");
  assert.deepEqual(second.allow, ["read", "approve"]);
  assert.deepEqual(second.show, ["tools"]);
  assert.equal(second.expiresAtMs - second.createdAtMs, 60_000);

  const exported = await ada.export();
  assert.ok(exported);
  assert.deepEqual(exported.clientTokens, listed);
  const secret = plain.token.split("_").at(-1) ?? "";
  assert.ok(secret.length >= 32);
  for (const shown of [JSON.stringify(listed), JSON.stringify(exported), inspect(plain)]) {
    assert.ok(shown.includes(plain.tokenId));
    assert.ok(!shown.includes(secret));
  }

  assert.equal(await bob.revokeClientTokens(plain.tokenId), 0);
  assert.equal(await ada.revokeClientTokens(plain.tokenId), 1);
  assert.equal(await ada.revokeClientTokens(), 1);
  assert.deepEqual(await ada.clientTokens(), []);
  assert.equal((await bob.clientTokens()).length, 1);
  await bob.delete();
  assert.deepEqual(await bob.clientTokens(), []);
});

test("a token out of range is refused", async (t) => {
  const agent = await scriptedAgent(t, ["ok"]);
  const ada = agent.session("ada");
  await assert.rejects(ada.clientToken({ ttl: 59_999 }), BorrilRpcError);
  await assert.rejects(ada.clientToken({ ttl: "25h" }), BorrilRpcError);
  await assert.rejects(ada.clientToken({ allow: [] }), BorrilRpcError);
  await assert.rejects(ada.clientToken({ ttl: -1 }), BorrilValueError);
  const text = "read" as unknown as ClientPermission[];
  await assert.rejects(ada.clientToken({ allow: text }), TypeError);
  await assert.rejects(agent.client.clientTokenIssue("nobody", "ada"), BorrilRpcError);
  assert.deepEqual(await ada.clientTokens(), []);
});

test("logging a token doesn't show it", () => {
  const token = new ClientToken({ token: "bct1_id_secret", tokenId: "id", expiresAtMs: 5 });
  assert.equal(inspect(token), "ClientToken('id', expiresAtMs: 5)");
  assert.doesNotMatch(inspect({ nested: [token] }, { depth: 5 }), /secret/);
});
