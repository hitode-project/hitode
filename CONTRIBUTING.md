# Contributing

Thank you for helping. If anything here is unclear, open an issue and ask.

## Getting started

You need Rust stable, Python 3, and CMake for the differential tests. [docs/building.md](docs/building.md) covers video, the launcher and each platform.

```sh
python3 tools/check.py --install-hook   # checks formatting, privacy, layering and specs before each commit
python3 tools/check.py --fix            # applies formatting and regenerates generated tables
python3 tools/check.py --affected       # optional: also tests every downstream crate, for batched changes
python3 tools/check.py --ci             # optional local workspace checks, including Clippy
python3 tools/lint.py ios android       # Clippy for the mobile targets, which CI does not build
python3 tools/smoke.py                  # headless smoke of your games, listed in $ADV_SAMPLES/smoke.json
python3 tools/env.py android -- cargo …  # any command in a platform's toolchain environment
cargo run -p adv-run --release -- --audio path/to/game.exe   # the code page is detected; --codepage 932|936 overrides
```

Bring your own games and keep them anywhere outside the repository. Tools find them through the `ADV_SAMPLES` environment variable.

## Making a change

- In most cases, keep a change small and about one thing. Open an issue first for a large change, a new dependency, a new crate or a change to the layering.
- Format with `cargo fmt`. Files under `data/abi/` are generated; do not format them by hand.
- Stage files by name. When the pre-commit check stops a commit, fix what it reports (`check.py --fix` handles formatting and generated tables); never bypass it with `--no-verify`.
- Write commit messages in English as `type(scope): summary`, with a body that says why.
- Name branches `<type>/<topic>`, with type one of `feat`, `fix`, `perf`, `docs`, `tools` and `debug`.

## Verifying a change

- **While working**, run the tests that exercise the change. Use a [test name or module filter](docs/building.md#tests).
- **Before pushing Rust changes**, run `cargo test -p CRATE` and `cargo clippy -p CRATE --all-targets --locked -- -D warnings` for each crate you changed.
- **Before any push**, run every test you added or changed. For cross-platform changes, test each affected backend available locally.
- For public interface changes, run `cargo check --all-targets -p CONSUMER` for each consumer. Test a consumer when its behavior should change.
- For documentation alone, run `git diff --check` and `python3 tools/docs/check_docs.py`. For specs, also run `python3 tools/spec/check_spec.py`. No application build or Rust tests are needed.
- Reuse passing results while the relevant code, dependencies and test conditions are unchanged.

The pre-commit hook still applies. CI covers the workspace build, lint and tests. Reserve `--affected`, `cargo test-full` and the full sample matrix for [batched changes and baseline updates](docs/building.md#tests).

### Evidence

- Existing behavior does not change by accident. CI judges every change by the latest master build's [scenarios](docs/spec/README.md#scenarios). A change that means to alter pinned behavior ships a scenario that fails on master and passes with the change. `python3 tools/scenarios/run.py run --adv-run BIN --wine DIST` shows what a build keeps.
- When a regression slips through, add a scenario that catches it, so the same kind cannot pass again.
- Report compatibility separately for each engine and entry path. A game's compatibility adaptation counts as initially complete if and only if it plays normally through at least one full chapter (or longer), audio and video (if any) play normally, and menus, controls, and save/load interactions work properly.
- Implement APIs to behave as Windows does. Establish that behavior from real calls, measurements on Windows or Microsoft's documentation. For Wine changes, follow [WINE-SRC-9](docs/spec/wine.md#wine-src-9-host-code-or-a-wine-patch).
- Back a speed claim with its mechanism and with counts that do not depend on machine load, such as retired instructions, host calls, work per frame or generated code bytes. Timing two builds against each other is not evidence.

## Switches

Merged changes should be on by default, unless agreed to be an optional interactive feature. We don't merge off-by-default non-interactive features, experiments, or options—the only exceptions are comparison, diagnostic, and fixture switches, as described in [docs/configuration.md](docs/configuration.md). Turning a change on by default requires evidence of benefit and no growth in the known-failure list. If a change isn't ready to be on, remove it, or hold off on merging and note what evidence is still missing.

## Documentation

- Do not add documents, reports or plans. Measurements belong in commit messages, pull requests and your local `target/` folder.
- Docs describe what is and why. When code changes something a doc describes, change that doc in the same commit, and delete what is out of date.
- A commit that changes a rule updates its entry in [docs/spec/](docs/spec/README.md); tests cite the rules they check with `// spec: ID`.
- New terms go in [docs/glossary.md](docs/glossary.md), and new switches in [docs/configuration.md](docs/configuration.md).

## Using AI agents

You are welcome to work with AI agents. Code and messages sent from your account are yours, so write your own replies in issues and reviews. [AGENTS.md](AGENTS.md) is for the agents, and most agent tools read it on their own.

## Content boundaries

- Any system behavior a game needs to run normally may be implemented, including disc drives and CD audio, following the levels in [PERS-SCOPE-1](docs/spec/personality.md).
- Never commit game assets, screenshots, traces or dumps, guest code bytes, disassembly or guest instruction addresses, or a game's shader bytecode and effect files.
- Never commit or provide patches or tools that break DRM or unpack protected programs. Research that needs it stays private and local.
- Protected programs (Themida, VMProtect and similar) work only through faithful Windows and CPU behavior. Do not special-case a protector or skip or fake its integrity, anti-debugging or license checks.
- Unpacked code, memory images and protector analysis stay local. A program that needs faked hardware, a clock off real time, or more than its time box is unsupported.
- No local paths, user names or personal email addresses. `tools/privacy/scan.py` checks for them; put extra terms such as game names in the uncommitted `.privacy-terms` file.

## License

Contributions are accepted under [GPL-3.0-or-later](COPYING).
