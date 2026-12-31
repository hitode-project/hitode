# Maintaining

This page is for maintainers and the agents working for them. It adds to [CONTRIBUTING.md](../CONTRIBUTING.md) and does not relax it. Whether an agent works for a maintainer is a local setting, never part of the repository.

## Who counts as working for a maintainer

An agent works for a maintainer when `git config --get hitode.maintainer` prints `true` in its clone. The maintainer sets this once per clone; it is local and never committed. Other grants still come from the maintainer's own words or local agent configuration.

## Workspace

- The main checkout tracks master and only fast-forwards with `git pull --ff-only`. Nobody develops there or leaves uncommitted changes in it.
- Task worktrees sit beside the repository in `adv-host-wt/<task>`, or in the agent tool's default worktree folder. Keep a tool's forced branch prefix, such as `codex/`.

## Integrating a branch

Master takes changes only through pull requests, which must pass the checks its branch protection lists. A pull request runs two macOS jobs and may merge while behind master; nothing reruns after a merge. When it conflicts with master, rebase the branch and push with `--force-with-lease`; `gh pr update-branch` writes a merge commit the privacy scan rejects.

1. Commit in the worktree.
2. Complete the [pre-push checks](../CONTRIBUTING.md#verifying-a-change).
3. Push the branch, open a pull request with `gh pr create`, and turn on auto-merge with `gh pr merge --auto --merge`.
4. When CI fails, fix it on the same branch. After the merge, delete the branch and worktree, and fast-forward the main checkout.

Merge master into open branches as soon as fixes there pass, so long-running branches do not drift.

## Pull requests

Agents working for a maintainer open pull requests and turn on auto-merge, so their own merge once CI is green. Changes to rules, the layering or a public interface wait for a maintainer's review, unless that maintainer asked for the change.

## Releasing

1. Merge a version pull request that bumps the workspace, launcher and Apple project versions. [The tag-release workflow](../.github/workflows/tag-release.yml) creates `vX.Y.Z` on the merge commit when the tag does not exist yet and dispatches [the release workflow](../.github/workflows/release.yml) on that tag (pushing a `vX.Y.Z` tag manually triggers the same release workflow).
2. [The release workflow](../.github/workflows/release.yml) builds the macOS DMG and in-app update archive (`.app.tar.gz`), both iOS IPAs (ad-hoc signed with the app's entitlements, plus a TrollStore one), the Android APK, and the Windows x64 NSIS installer and portable ZIP on GitHub's machines. macOS, iOS and Android packages include the Wine build that [wine.json](../tools/release/wine.json) pins. Each platform builds independently. Android and macOS sign their own artifacts in the `release` environment as soon as their respective builds pass. Approve each signing job if the environment requires it. The iOS build signs both IPAs itself.
3. Download finished packages from the workflow run even if another platform is queued or failed. The draft waits for all platforms and includes the license texts, Wine source and `SHA256SUMS.txt`. Test its files on devices, write the Changes lines and publish it.

To build one platform independently, dispatch `release.yml` on the version tag (or a branch/commit ref for test builds), enter that same ref and select `android`, `ios`, `macos` or `windows`. A single-platform run uploads its artifacts without creating a draft.

A tag with a suffix, such as `v0.2.3-ci.1`, runs the same workflow as a trial; delete its tag and draft afterwards. A `*-android*` tag skips the automatic tag push so a manual `workflow_dispatch` with `platform=android` can build and sign only the Android APK as an artifact without creating a draft release. A new Wine build goes into a new `wine-dist-*` release in `hitode-project/hitode-wine` and into `wine.json`.
