# Changelog

Notable changes to Borril, grouped by what they mean for you. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Before 1.0, a minor release (`0.x.0`) can include breaking changes; they are listed under **Changed** or **Removed**. [Releases and stability](https://borril.com/docs/reference/releases) explains what is versioned.

## [Unreleased]

### Added

- `provider-soup enable` starts provider-soup now and whenever you log in, and `provider-soup disable` undoes both. `borril` uses the one that is running. Update provider-soup to get this.
- `provider-soup completions SHELL` prints a completion script, and provider-soup's installer sets up Tab completion for bash and fish.

### Changed

- provider-soup keeps your providers' keys in the operating system's keychain, and in a file only you can read when there is no keychain. The new version moves the keys you already saved when it starts. Update provider-soup to get this.

### Fixed

- OpenCode Go works through provider-soup again. It refuses requests without a session ID (`MissingSessionID`), and provider-soup now sends one for each conversation. Update provider-soup to get this. `borril` tells it which conversation a request belongs to, so the ID stays the same after a compaction.

## [0.4.0] - 2026-12-24

### Added

- macOS builds, for Apple silicon and Intel, on macOS 12 and later. The installer, the PyPI and npm packages and `borril upgrade` pick the right one. macOS support is experimental.
- provider-soup, a separate local program that serves OpenAI Chat, OpenAI Responses, Anthropic and Gemini requests and passes them to any provider it has a folder for, converting between the formats. `borril connect`, `/connect` and the first run offer it, and its models appear as `soup/PROVIDER/MODEL` with the prices it reports. It listens on a Unix socket only its user can open; its web dashboard is optional.
- The npm packages are published by the release workflow, with the other release files.
- `borrild --listen IP:PORT` serves the protocol over TCP with TLS, and a connection must present the daemon's auth token in its first `host.hello`. Plaintext TCP is allowed only on loopback, with `--listen-plaintext`. The SDKs connect with `BorrilClient.connect_tcp` / `connectTcp` or `Agent(address=...)`, and the compose example connects the app container this way.
- Host pools: with `pool="web"` on `Agent` or `BorrilClient` (`pool: "web"` in TypeScript), every worker process of a web app (`gunicorn -w 4`, `node:cluster`, several pods) hosts the agent on one daemon. Each tool call, gate, hook and reply callback goes to the live member with the fewest calls in flight, a call held by a member that exits fails as with one host, and a member whose tools, agents or hooks differ is refused with an error naming the difference, unless it joins with `takeover` for a rolling deploy. Without a pool, a second host still fails with `-32005`. `daemon.stats` lists each pool's members.

### Changed

- Nightly builds are tagged `v<next patch>-nightly.<commit>`, such as `v0.3.1-nightly.1d40d00`, instead of `v0.3.1d40d00`, which read like release `0.3.1`. `--release` and `--channel nightly` accept both formats. The installer of `0.3.0` only knows the old format: once the old nightlies are pruned, upgrade past `0.3.0` to keep using `--channel nightly`.
- A model price without a cache price counts cached tokens at the input price, in costs, spend limits and the production profile, including prices sent to `borrild`.
- Calls to loopback addresses no longer go through an HTTP proxy.
- Rust: `ToolRegistrationMeta` has a new public field, `recovery`. Code that lists every field needs `recovery: Recovery::default()` or `..Default::default()`.
- A `borrild` 0.3.0 ignores the `recovery` setting of a tool registered by a 0.4.0 SDK, without an error. Upgrade a shared daemon before you use it.

### Fixed

- A turn interrupted by a restart resumes when every tool call it recorded has a stored result, instead of ending with `RecoveryRequired`. For a call without one, a tool can declare `recovery`: `rerun` runs it again and `report` tells the model it may have run.
- In the CLI, a message the running turn can't take is queued for after it, instead of asking you to send it again.
- `uninstall.sh --purge` deletes the provider keys in the system keychain, and names any key it could not delete.
- Restoring files after an undo no longer deletes a file over the checkpoint size limit when the file appeared while a snapshot was being taken.
- In both SDKs, a turn that ends just as its stream reaches the idle timeout delivers its last events instead of raising a timeout.

## [0.3.0] - 2026-12-23

First release under the `0.x` numbering, for Linux. It supersedes the development builds tagged `1.0` to `1.1.2`. macOS builds follow in 0.4.0.

[Unreleased]: https://github.com/Tsurgcom/borril/compare/v0.4.0...HEAD
[0.4.0]: https://github.com/Tsurgcom/borril/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/Tsurgcom/borril/releases/tag/v0.3.0
