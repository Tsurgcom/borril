# CI and releases

## One trunk and one release branch

**Decision.** `master` takes all work and every pull request, and each push to it runs CI. Every night the newest commit that passed is published as a pre-release, the `nightly` channel of the installer and `borril upgrade`; a night without a new commit publishes nothing. `release` holds what users have: it only fast-forwards to a commit of `master`, and a push to it publishes that version. There is no integration branch between the two.

**Why.** GitHub points pull requests at the default branch, so contributors land in the right place without being told. A separate `dev` branch had ended up as a second copy of `master` that somebody had to keep in step. `release` stays a branch instead of a tag because the installer on borril.com serves its script from there, so users get the script that belongs to the published version. A pre-release for every push would fill the release list and rebuild every platform several times a day.

**Consequences.** `master` has to stay fit for a nightly, so risky work waits on its own branch. A fix that testers need sooner takes a manual run of the workflow. A push to `release` without a new version number stops at the first job.

**Code.** [.github/workflows/release.yml](../../.github/workflows/release.yml), [.github/workflows/nightly.yml](../../.github/workflows/nightly.yml), [website/src/lib/shared.ts](../../website/src/lib/shared.ts)

## Everything runs on hosted runners while the repository is public

**Decision.** Pull requests, pushes to `master`, nightly builds and production releases all run on GitHub's standard hosted runners. No workflow needs a machine of ours. If the repository goes private again, pushes to `master` and nightly builds move to the self-hosted runners by themselves and pull requests run nothing. A runner host then also runs `runner-guard.sh` before every job, which refuses any event but a push, schedule, manual run or follow-up run on `master` or `release`.

**Why.** Hosted runners are free for public repositories and billed for private ones past a monthly allowance. Each job gets a fresh machine, so nothing from an earlier job can reach a release. A pull request from a fork runs the workflow file it carries, so it can ask for any runner label whatever `runs-on` says in `master`; on a persistent machine that is a stranger's shell. GitHub restricts self-hosted runners by workflow only for organizations, so the safest runner on a public repository is none.

**Consequences.** `runs-on` in the shared workflows is an expression on `github.event.repository.private`, so changing the visibility moves the jobs without a commit; `release.yml` names the hosted runner directly. Release builds start without a Docker layer cache and are slower. Keep self-hosted runners unregistered while the repository is public.

**Code.** [.github/workflows/ci.yml](../../.github/workflows/ci.yml), [.github/workflows/nightly.yml](../../.github/workflows/nightly.yml), [.github/workflows/release.yml](../../.github/workflows/release.yml), [.github/actions/rust-job/action.yml](../../.github/actions/rust-job/action.yml), [.github/scripts/runner-guard.sh](../../.github/scripts/runner-guard.sh)

## Nightly tags are pre-releases of the next patch

**Decision.** A nightly build of a commit is tagged `v<major>.<minor>.<patch+1>-nightly.<sha7>`, where the version is the one `Cargo.toml` carries at that commit: `v0.3.1-nightly.1d40d00` is commit `1d40d00`, built after `0.3.0`. The tag depends only on the commit, so the workflow can tell whether a commit is already published. Nightlies are ordered by publication date, not by their tags.

**Why.** The first scheme, `v<major>.<minor>.<sha7>`, read as a patch release whenever the hash started with digits: `v0.3.1d40d00` looked like `0.3.1`. A semver pre-release of the next patch can't be mistaken for a release, and it sorts after the release it was built on and before the next one. `v0.3.0-nightly.…` would sort before `0.3.0`, which it follows.

**Consequences.** In the short window between the commit that bumps the version and the release of that version, a nightly names the patch after it. Pruning and the installer's nightly channel also accept the old format, so that the published old-format nightlies still install until pruning removes them. An installer from `0.3.0` only knows the old format: once pruning has removed every old-format nightly, its `--channel nightly` finds no build until it is upgraded to a later release. `check-versions.sh` checks that `install.sh` accepts every tag `github-release.sh` makes.

**Code.** [.github/scripts/github-release.sh](../../.github/scripts/github-release.sh), [scripts/install.sh](../../scripts/install.sh), [.github/scripts/check-versions.sh](../../.github/scripts/check-versions.sh)
