#!/usr/bin/env bash
# Refuse any job on Borril's own runners that did not come from a trusted branch of the repository.
#
# A pull request can edit the workflow it runs, so nothing in a workflow file keeps it off a
# self-hosted runner. The runner itself has to refuse. Copy this file onto each runner host, set
#   ACTIONS_RUNNER_HOOK_JOB_STARTED=/path/to/runner-guard.sh
# in the .env file beside the runner's run.sh, and restart the runner. A non-zero exit fails the
# job before its first step.

set -euo pipefail

refuse() {
	echo "::error::This runner only takes trusted jobs: $1"
	exit 1
}

[ "${GITHUB_REPOSITORY:-}" = Tsurgcom/borril ] || refuse "repository is '${GITHUB_REPOSITORY:-}'"

case "${GITHUB_EVENT_NAME:-}" in
push | schedule | workflow_dispatch | workflow_run | dynamic) ;;
*) refuse "event is '${GITHUB_EVENT_NAME:-}'" ;;
esac

case "${GITHUB_REF:-}" in
refs/heads/master | refs/heads/release) ;;
*) refuse "ref is '${GITHUB_REF:-}'" ;;
esac
