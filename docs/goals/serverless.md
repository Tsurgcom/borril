# Serverless and many hosts

Target: release 0.4.

## Goal

An app that runs as many short-lived or identical processes, such as serverless functions or web replicas, uses Borril like any other app.

- **Many hosts for one agent.** Several SDK processes register the same agent and tools with a daemon. A tool call goes to any host that has the tool, and moves to another when that host leaves. Hosts with different definitions of one agent are told apart by the definition, as during a rolling deploy.
- **Tools without a standing connection.** A function that is asleep can't hold a socket open. Let an agent register a tool as an HTTP endpoint the daemon calls with a signed request, so the platform wakes the function.
- **Turns that outlive the request.** A function starts a turn and returns. The turn goes on in the daemon, and any later request reads its events by cursor.
- **Remote connections.** SDKs reach a daemon on another machine over an authenticated, encrypted transport, besides stdio and the local socket.

## Why

Today one process registers an agent's tools, because a tool call has to go back to the process that has the code. That is safe, but it rules out a web app with two replicas, a rolling deploy without a gap, and every serverless platform.

## Done when

- Two processes serve one agent, and killing either during a tool call ends in one recorded result or the usual reconciliation, never two silent runs.
- An example deployed to a serverless platform answers, waits for an approval for longer than a function may live, and finishes.
- Connections from another machine without a valid credential are refused in tests.
