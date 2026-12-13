# First embeddable agent

## Goal

A developer installs Borril, picks the personal or work preset, attaches a typed tool and gets a verified result, in Rust or Python, in minutes.

- Package the daemon and the SDKs so they install cleanly.
- Make the presets resolve to the same definition in Rust, Python and the daemon.
- Ship a small CLI with `doctor` (show the effective configuration, without secrets) and `run` (explicit config, database path, model and durable ID, with a stable exit status).
- Provide offline and live-provider quickstarts.

## Why

Nobody evaluates a harness they can't get running. Preset parity matters because a team prototyping in Python and shipping in Rust must get the same agent.

## Done when

- On a clean supported machine, p90 time from install to an offline turn is five minutes or less.
- CI installs the packaged builds and verifies a stored personal turn and a separately graded work artifact.
- A live turn runs through Borril from each SDK.
