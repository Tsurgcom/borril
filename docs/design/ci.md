# CI and releases

## Pull requests never reach our own runners

**Decision.** Everything except a production release runs on GitHub's hosted runners once the repository is public: pull requests, pushes to `master` and master pre-releases. Only `release.yml`, on the `release` branch, and the weekly prune of its build cache ask for the self-hosted runners. While the repository is private, pushes to `master` and pre-releases use the self-hosted runners and pull requests run nothing. Each runner host also runs `runner-guard.sh` before every job and refuses any event but a push, schedule, manual run or follow-up run on `master` or `release`.

**Why.** Hosted runners are free for public repositories and billed for private ones past a monthly allowance. A pull request from a fork runs the workflow file it carries, so it can ask for any runner label whatever `runs-on` says in `master`. On a persistent machine that is a stranger's shell beside the release credentials. GitHub restricts self-hosted runners by workflow only for organizations, so the check has to live on the host.

**Consequences.** `runs-on` in the shared workflows is an expression on `github.event.repository.private`, so publishing the repository moves the jobs without a commit. The first hosted runs have an empty cargo cache and are slow. A release still depends on our own machines being up. A runner host without the guard is open to pull requests, so install it before the repository goes public.

**Code.** [.github/workflows/ci.yml](../../.github/workflows/ci.yml), [.github/workflows/prerelease.yml](../../.github/workflows/prerelease.yml), [.github/workflows/release.yml](../../.github/workflows/release.yml), [.github/actions/rust-job/action.yml](../../.github/actions/rust-job/action.yml), [.github/scripts/runner-guard.sh](../../.github/scripts/runner-guard.sh)
