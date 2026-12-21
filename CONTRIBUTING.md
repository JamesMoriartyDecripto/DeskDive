# Contributing to DeskDive

DeskDive is built around a small core (~10-14 MB single native binary across macOS, Windows, and Linux) and fast iteration. Because the primary maintainer's workstation runs Linux X11, community contributions across macOS, Windows, Wayland compositors, and local model setups are essential. See [`GOVERNANCE.md`](GOVERNANCE.md) for priority platform areas and the path to becoming a Triage Collaborator or Platform Maintainer.

DeskDive follows a **two-track contribution model: small focused PRs merged directly, and large or core-area proposals consolidated per release**: narrow, verified fixes are lightweight to open and merge directly, while larger features and core-area changes are queued by default for batch architectural consolidation in an upcoming release so the codebase stays cohesive and contributors do not spend time repeatedly rebasing. Safety, licensing, binary-size, and verification standards before merge remain strict.

## Before opening a pull request

### Track 1: Direct PRs (welcome and merged directly)

You do not need prior issue approval before opening a PR for:

- Narrow bug fixes with clear reproduction steps and verification
- Localized macOS, Windows, or Linux Wayland (Hyprland, KDE Plasma, GNOME) bug fixes
- Focused, single-concern performance or diagnostics fixes with tests
- Small model adapter or routing fixes and tests
- Lightweight host adapters and accurate documentation updates or typo fixes

### Track 2: Large features and core-area changes (queued for consolidation by default)

For any of the following, please open a concise Issue, concrete hardware reproduction, or lightweight prototype first rather than investing in a full pull request:

- New display, input, or audio backends
- Changes to core traits ([`DesktopBackend`](src/desktop/mod.rs), [`Overlay`](src/overlay/mod.rs), [`AudioBackend`](src/audio/mod.rs), [`Brain` / `Motor` / `Verify`](src/models/mod.rs))
- Changes touching safety gates (physical takeover, `Confirm`, or fail-closed defaults)
- Changes to the core control state machine (`src/control/`), `src/session.rs`, `src/mcp.rs`, or IPC protocol compatibility
- Cross-platform refactors or large new features (`size/L`, over 400 non-lockfile lines)
- Work overlapping multiple open proposals in the same module
- New dependencies that meaningfully grow the ~10-14 MB release binary

Large external feature PRs carry long-term architectural and maintenance costs, so by default they are not merged directly one by one. Instead, they are labeled `queued-for-consolidation` and paused without requiring repeated rebases. When related proposals accumulate for an upcoming release, maintainers design them cohesively from the top-level architecture and absorb them together. Every incorporated issue, reproduction, prototype, or PR keeps contributor attribution via `Co-authored-by` trailers, linked issues and PRs, and release-notes credit.

Maintainers retain an `accepted` exception to merge pre-aligned or verified platform contributions directly when that keeps the architecture clean.

### Keep no more than 3 open PRs at a time

To keep review bandwidth fair and avoid branches going stale against `main`, keep no more than **3 open PRs** at a time per contributor. See an open PR through before opening another batch.

### Label guide

- **`bug`**, **`help wanted`**, **`accepted`**: open for focused direct PRs.
- **`queued-for-consolidation`**, **`needs-design-alignment`**, **`deferred`**: queued for architectural consolidation or paused pending design alignment. Please do not open duplicate large PRs for these topics or rebase repeatedly while they wait.

### Usually not merged

We typically do not merge:

- Untested non-trivial changes
- Sweeping style-only or "readability" rewrites that do not fix behavior or performance
- Unaligned giant refactors or multi-topic PR bundles
- Changes that conflict with the ~10-14 MB single-binary footprint or fail-closed safety invariants
- Code or claims the submitter cannot explain or verify
- Unsolicited badge-only edits or drive-by repo-wide formatting sweeps

### Questions and setup help

Use [GitHub Discussions](https://github.com/lymvista/DeskDive/discussions) for installation questions, routing configs, and local model setups instead of opening an issue.

Community expectations are in the [Code of Conduct](CODE_OF_CONDUCT.md). Supported keyboard/contrast behaviors and known barriers are documented in the [Accessibility Statement](ACCESSIBILITY.md).

## Your first pull request

DeskDive uses the fork-and-pull-request workflow: submit changes from your own fork, then open a pull request against `main`. Work on one issue at a time: one branch and one pull request per issue.

### 1. Fork, clone, and add upstream

Fork [DeskDive](https://github.com/lymvista/DeskDive) and clone your fork, then track the original repository as `upstream`:

```sh
git clone https://github.com/<your-username>/DeskDive.git
cd DeskDive
git remote add upstream https://github.com/lymvista/DeskDive.git
git fetch upstream
```

### 2. Branch, verify, and push

Branch from the latest `upstream/main`, run the relevant checks from [Verification](#verification), then push:

```sh
git switch -c fix-123-hud-scale upstream/main
git push -u origin fix-123-hud-scale
```

If `upstream/main` moves while you work, `git fetch upstream` and `git rebase upstream/main` before pushing again.

### 3. Open the pull request, then resync

Open a pull request from your fork's branch to `lymvista/DeskDive` on `main`, completing the [pull request template](.github/PULL_REQUEST_TEMPLATE.md). After it merges, refresh `main` before starting the next issue:

```sh
git switch main
git pull upstream main --ff-only
git push origin main
```

**Windows:** These commands work in PowerShell. Use `scripts/install.ps1` when installing.

## AI-assisted contributions

**AI-assisted and AI-written code is welcome.** DeskDive evaluates contributions by working behavior, narrow scope, and verification results, not by which editor or model helped write the patch.

Every PR using AI tools must meet the same standards:

1. Keep the change focused on a single concern (and submit an Issue, reproduction, or lightweight prototype first for large features or core-area changes).
2. Submit a working, verified change: include automated checks plus real hardware testing or a concrete before/after reproduction where applicable, rather than relying on maintainers for multi-round debugging.
3. Write your PR description and review replies in your own words rather than pasting raw AI-generated commentary, and briefly note the tool or model used and what was tested in the PR template.

Autonomous unreviewed agent PRs, untested PRs (whether human- or AI-written), or diffs padded with unrelated defensive refactors may be closed without review.

## Review cadence and community testing

- DeskDive reviews and merges focused Track 1 PRs on a regular cadence prioritized by milestone and impact, especially verified real-hardware platform fixes.
- Passing CI and local tests are the entry floor for review, not the merge bar by themselves; every PR is also checked for architectural fit, fail-closed defaults, scope discipline, accurate docs/disclosures, and effective regression tests.
- Keep diffs small and focused; split structural refactors from behavior changes so reviews converge cleanly.
- Keep no more than 3 open PRs at a time per contributor, and avoid stacking overlapping PRs in review.
- Reviews aim for clean, verifiable convergence on a small diff. If a PR remains unverified, keeps growing across revisions, or turns into an extended debugging loop without converging, maintainers may close it, ask to split it, or absorb the underlying need into a release consolidation (crediting contributors via `Co-authored-by` and release notes).
- Large diffs (`size/L`), dependency changes, new backends, or edits to core trait, safety-gate, `src/session.rs`, `src/mcp.rs`, or workflow files opened without an `accepted` Issue may be labeled `queued-for-consolidation` by default (maintainers can add `accepted` directly for pre-aligned or focused exceptions).
- Real-machine testing on open PRs (especially macOS, Wayland compositors, and multi-monitor Windows) is welcome in PR comments and directly helps unblock merges.
- PRs with missing verification, failing CI, or merge conflicts may be labeled `needs-info` until updated (auto-closed after **30 days** of inactivity, and always reopenable).
- Valid work targeting an upcoming milestone may be labeled `deferred` or `queued-for-consolidation` while the current milestone settles.

## Architecture

- Implement desktop, HUD, and audio changes behind [`DesktopBackend`](src/desktop/mod.rs),
  [`Overlay`](src/overlay/mod.rs), and [`AudioBackend`](src/audio/mod.rs).
  Keep model adapters behind [`Brain`, `Motor`, and `Verify`](src/models/mod.rs).
- Reuse existing trait hooks and helpers before adding new trait methods or
  parallel capability flags.
- Keep `src/control/` free of OS windowing or pixel FFI and subprocess output
  parsing. Offload blocking OS or subprocess calls with `spawn_blocking`.
- Keep platform code in target-specific modules. Gate Wayland and compositor
  support behind `--features wayland`. Report unsupported capabilities in
  `Capabilities` and `deskdive doctor`.
- Keep IPC messages and cross-surface action schemas backwards-compatible, or
  explicitly negotiate capabilities so older daemons do not silently ignore new
  fields.
- Keep the default release build near 10-14 MB as a single binary across
  macOS, Windows, and Linux. Record the release-size impact of new dependencies
  in the PR.

## Safety and protocols

- Physical mouse or keyboard input must let the user take over immediately.
  HUD `Stop` and double-Escape must release held inputs. Leave `input_injection`
  unavailable on backends that cannot demonstrate both guarantees.
- Capability hooks for confirmation, input, and capture exclusion must default
  fail-closed (`false` or `Unavailable`). Any opt-out must be explicit and
  scoped rather than silently enabled by default.
- Destructive actions require a physical click on `Confirm` in the local HUD.
  MCP requests, model output, and synthetic input must never bypass this gate.
- Exclude the HUD from screenshots and restore it after capture, including on
  error or cancellation.
- Keep docs, `deskdive.example.toml`, and privacy or local-first disclosures
  accurate for actual runtime defaults, model roles, and remote endpoints.
- `deskdive mcp` owns stdin and stdout. Write only newline-delimited JSON-RPC
  to stdout, send diagnostics to stderr, and never prompt on a TTY.
- External command backends are opt-in through validated local TOML. Pass
  arguments as argv arrays and forbid `sh -c` interpolation. Bound execution
  time, reap child processes, and use environment variable names for credentials.

## Verification

Use Rust 1.89 or newer. Run these checks for your platform before submitting:

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
sh -n scripts/install.sh
```

On Linux, use Xvfb for the tests and check the Wayland feature build as well:

```sh
cargo clippy --locked --all-targets --features wayland -- -D warnings
xvfb-run -a cargo test --locked
xvfb-run -a cargo test --locked --features wayland
```

Write regression tests that fail on pre-fix code and mirror real OS metadata when testing platform behavior. For OS-only test files with platform-specific imports or helpers, put `#![cfg(target_os = "...")]` at the crate root. In CLI tests, clear inherited environment variables that can change behavior (for example, `DESKDIVE_SESSION`). Keep revisions focused on the fix without accumulating unrelated refactors or dead helpers.

Report the OS, hardware or compositor, and observed before/after results for real desktop testing. Include exact commands and results for automated tests, builds, and lints, and state clearly what remains unverified. Never commit API keys, model weights, virtual environments, or private screen recordings.

## Licensing

Contributions are licensed under `MIT OR Apache-2.0`. Keep direct and transitive
dependencies compatible with both licenses and exclude GPL and AGPL dependencies.
The core binary must run without Python or Node.js.
