# Direct clients

Target: release 0.4.

## Goal

A browser or mobile app talks to its agent directly, without the developer writing a relay for messages, streaming and approvals.

- **Client tokens.** The app's backend issues a short-lived token for one user and agent. It can be limited to reading, sending or answering approvals, and can be revoked.
- **Client transport.** The daemon accepts these tokens over HTTP with server-sent events, or over WebSocket, on a listener that is off by default and separate from the host's.
- **Small client library.** A TypeScript package for browsers streams replies, reconnects by cursor, sends messages and answers approvals. It holds no agent definitions, tools or model keys.
- **Less code on the server.** An app that needs no logic of its own around a message writes one line to issue a token instead of routes for sending, streaming, reconnecting and approving.

## Why

Every web app built on Borril writes the same relay today: a route to send, a route to stream, reconnect handling and an approval endpoint. It is the largest piece of boilerplate, and getting authorization or reconnection wrong in it is easy.

## Done when

- The web app guide needs a token route and the client library, and no other server code for chat.
- A token for one user can't read, message or approve anything of another user, or do more than its scope, in tests.
- A client that loses its connection in the middle of a reply continues without a gap or repeated text.
