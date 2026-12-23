# CI and releases

## One trunk and one release branch

**Decision.** `master` takes all work and every pull request, and each push to it runs CI. Every night the newest commit that passed is published as a pre-release, the `nightly` channel of the installer and `borril upgrade`; a night without a new commit publishes nothing. `release` holds what users have: it only fast-forwards to a commit of `master`, and a push to it publishes that version. There is no integration branch between the two.

**Why.** GitHub points pull requests at the default branch, so contributors land in the right place without being told. A separate `dev` branch had ended up as a second copy of `master` that somebody had to keep in step. `release` stays a branch instead of a tag because the installer on borril.com serves its script from there, so users get the script that belongs to the published version. A pre-release for every push would fill the release list and rebuild every platform several times a day.

**Consequences.** `master` has to stay fit for a nightly, so risky work waits on its own branch. A fix that testers need sooner takes a manual run of the workflow. A push to `release` without a new version number stops at the first job.

**Code.** [.github/workflows/release.yml](../../.github/workflows/release.yml), [.github/workflows/nightly.yml](../../.github/workflows/nightly.yml), [website/src/lib/shared.ts](../../website/src/lib/shared.ts)

## Pull requests never reach our own runners

**Decision.** Everything except a production release runs on GitHub's hosted runners once the repository is public: pull requests, pushes to `master` and nightly builds. Only `release.yml`, on the `release` branch and apart from its CI and macOS jobs, and the weekly prune of its build cache ask for the self-hosted runners. While the repository is private, pushes to `master` and nightly builds use the self-hosted runners and pull requests run nothing. Each runner host also runs `runner-guard.sh` before every job and refuses any event but a push, schedule, manual run or follow-up run on `master` or `release`.

**Why.** Hosted runners are free for public repositories and billed for private ones past a monthly allowance. A pull request from a fork runs the workflow file it carries, so it can ask for any runner label whatever `runs-on` says in `master`. On a persistent machine that is a stranger's shell beside the release credentials. GitHub restricts self-hosted runners by workflow only for organizations, so the check has to live on the host.

**Consequences.** `runs-on` in the shared workflows is an expression on `github.event.repository.private`, so publishing the repository moves the jobs without a commit. The first hosted runs have an empty cargo cache and are slow. A release still depends on our own machines being up. A runner host without the guard is open to pull requests, so install it before the repository goes public.

**Code.** [.github/workflows/ci.yml](../../.github/workflows/ci.yml), [.github/workflows/nightly.yml](../../.github/workflows/nightly.yml), [.github/workflows/release.yml](../../.github/workflows/release.yml), [.github/actions/rust-job/action.yml](../../.github/actions/rust-job/action.yml), [.github/scripts/runner-guard.sh](../../.github/scripts/runner-guard.sh)
