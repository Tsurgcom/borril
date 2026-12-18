# Isolation and execution environments

## Goal

Tools act only within what the current workspace is allowed to touch.

- Bind resource reads, tool calls, artifacts, approvals and cancellation to a workspace identity, and check the current grant at execution time so a revocation applies to turns already running.
- Enforce file and network permissions at the tool execution boundary.
- Offer opt-in execution environments behind one setting: `sandbox = true` for an isolated worker, and later `desktop = true` for a desktop-capable one. Both use one backend contract for leasing, cancellation, snapshots, tool grants and artifact access, and allocate on demand.
- Ship a work profile with scoped file read, search, patch and test execution.

## Why

A daemon that serves one developer still runs agents against real repositories and shared machines, and a product serving many users cannot put every connection and workspace in one local trust domain where each can reach the others' data. Workspace-scoped grants and checked execution boundaries are needed before either can be trusted with more than a single local user.

## Done when

- The work profile completes a fixture task, is denied writes outside its workspace, and survives a restart through the CLI.
- Cross-workspace reads and calls are denied in tests.
- An environment that can't be provisioned fails with an actionable error, and stale leases are cleaned up.
