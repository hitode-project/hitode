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
cargo test -p adv-cpu                   # test the crates you changed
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

Locally, check what you changed. CI covers downstream crates and the workspace on every pull request, so neither is required before pushing.

- While working, run only the tests that exercise the change.
- Before pushing, run Clippy and the tests of the crates you changed, including every test you added or changed. For example, use `cargo clippy -p adv-cpu --all-targets --locked -- -D warnings` and `cargo test -p adv-cpu`. For cross-platform changes, test each affected backend available locally.
- When a public interface changes, run `cargo check --all-targets` on the crates that use it. Test a downstream crate only when the change is meant to alter its behavior.
- `python3 tools/check.py --affected` tests every downstream crate, which for a low-level crate is most of the workspace. Keep it for [batched changes](docs/building.md#tests).
- Reuse a passing result only when the relevant code, dependencies and test conditions are unchanged.
- CI runs the workspace-wide build, lint checks and tests. You can also run the build and lint checks locally with `python3 tools/check.py --ci`.
- Existing behavior does not change by accident. CI judges every change by the latest master build's [scenarios](docs/spec/README.md#scenarios). A change that means to alter pinned behavior ships a scenario that fails on master and passes with the change. `python3 tools/scenarios/run.py run --adv-run BIN --wine DIST` shows what a build keeps.
- When a regression slips through, add a scenario that catches it, so the same kind cannot pass again.
- The full workspace suite (`cargo test-full`) and the full sample matrix are for batched changes and baseline updates.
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
