from __future__ import annotations

import json
import unittest
from datetime import timedelta

from test_borril_uds_e2e import BORRILD_BIN

from borril import (
    Agent,
    BorrilClient,
    BorrilProtocolError,
    BorrilRpcError,
    ClientToken,
    ProviderSpec,
)


class ClientTokenTests(unittest.IsolatedAsyncioTestCase):
    def agent(self) -> Agent:
        return Agent(
            name="support",
            model="scripted/m",
            provider=ProviderSpec.scripted("scripted", ["ok"]),
            borrild_bin=BORRILD_BIN,
        )

    async def test_tokens_are_issued_listed_exported_and_revoked(self) -> None:
        async with self.agent() as agent:
            ada = agent.session("ada")
            bob = agent.session("bob")
            plain = await ada.client_token()
            full = await ada.client_token(
                allow=["read", "approve"],
                show=["tools"],
                ttl=timedelta(minutes=1),
                principal="ada@example.com",
                host_truth={"plan": "pro"},
            )
            other = await bob.client_token(ttl=3600)
            self.assertEqual(len({plain.token, full.token, other.token}), 3)
            self.assertEqual(
                plain.to_json(),
                {"token": plain.token, "expires_at_ms": plain.expires_at_ms},
            )

            listed = {info.token_id: info for info in await ada.client_tokens()}
            self.assertEqual(set(listed), {plain.token_id, full.token_id})
            first = listed[plain.token_id]
            self.assertEqual(first.principal, "ada")
            self.assertEqual(first.allow, ("read", "send"))
            self.assertEqual(first.show, ())
            self.assertEqual(first.expires_at_ms - first.created_at_ms, 900_000)
            second = listed[full.token_id]
            self.assertEqual(second.principal, "ada@example.com")
            self.assertEqual(second.allow, ("read", "approve"))
            self.assertEqual(second.show, ("tools",))
            self.assertEqual(second.expires_at_ms - second.created_at_ms, 60_000)

            export = await ada.export()
            assert export is not None
            self.assertEqual(len(export["client_tokens"]), 2)
            for shown in (repr(listed), json.dumps(export), repr(plain), str(plain)):
                self.assertIn(plain.token_id, shown)
                self.assertNotIn(plain.token, shown)
                self.assertNotIn(plain.token.rsplit("_", 1)[1], shown)

            self.assertEqual(await bob.revoke_client_tokens(plain.token_id), 0)
            self.assertEqual(await ada.revoke_client_tokens(plain.token_id), 1)
            self.assertEqual(await ada.revoke_client_tokens(), 1)
            self.assertEqual(await ada.client_tokens(), [])
            self.assertEqual(len(await bob.client_tokens()), 1)
            await bob.delete()
            self.assertEqual(await bob.client_tokens(), [])

    async def test_a_token_out_of_range_is_refused(self) -> None:
        async with self.agent() as agent:
            ada = agent.session("ada")
            with self.assertRaises(BorrilRpcError):
                await ada.client_token(ttl=59)
            with self.assertRaises(BorrilRpcError):
                await ada.client_token(ttl=timedelta(days=2))
            with self.assertRaises(BorrilRpcError):
                await ada.client_token(allow=[])
            with self.assertRaises(TypeError):
                await ada.client_token(allow="read")  # type: ignore[arg-type]
            with self.assertRaises(ValueError):
                await ada.client_token(ttl=-1)
            with self.assertRaises(BorrilRpcError):
                await agent.client.client_token_issue("nobody", "ada")
            self.assertEqual(await ada.client_tokens(), [])

    async def test_an_old_daemon_is_refused_before_anything_is_sent(self) -> None:
        client = BorrilClient()
        client.negotiated_protocol_version = "0.18"
        for call in (
            client.client_token_issue("support", "ada"),
            client.client_token_list("support", "ada"),
            client.client_token_revoke("support", "ada"),
        ):
            with self.assertRaises(BorrilProtocolError) as refused:
                await call
            self.assertEqual(refused.exception.required, "0.19")

    def test_the_token_is_not_in_its_repr(self) -> None:
        token = ClientToken(token="bct1_id_secret", token_id="id", expires_at_ms=5)
        self.assertEqual(repr(token), "ClientToken(token_id='id', expires_at_ms=5)")
        self.assertNotIn("secret", f"{token} {[token]}")


if __name__ == "__main__":
    unittest.main()
