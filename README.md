<p align="center"><img src="assets/gravel-logo.png" width="88" alt="Gravel"></p>

# Gravel

A Rust rebuild of [T3 Code](https://github.com/pingdotgg/t3code): the same app and the same screens, rebuilt from scratch in Rust with an egui UI on a CPU rasteriser instead of Electron.

<p align="center"><img src="assets/startup.gif" width="920" alt="T3 Code and Gravel starting up side by side"></p>

<p align="center"><sub>Cold start on the same 2-vCPU ARM VM with software rendering, real time, both apps warm. T3 Code 0.1.16 maps its window at 1.9 s and paints its first screen at 7.1 s, including the backend it bundles. Gravel opens its window at 0.05 s and paints the thread view at 0.18 s; its pane is a client connected to a local server that was already running, so the server is not in that number. T3’s pane is its first-run screen with no agent set up.</sub></p>

## What works today

- Server, CLI and native desktop client in Rust sharing one core, plus a touch-first mobile client for Android and iOS in the same workspace.
- Threads, prompts, runs and cancellation, approval decisions, archived threads, workflow definitions, per-thread diffs, files, a one-shot terminal and pull requests.
- HTTP and WebSocket APIs that follow upstream's contracts, plus the stateless `/mcp` endpoint, SSH tunnels and device pairing.
- Forge and issue-tracker adapters for GitHub, GitLab, Forgejo, Bitbucket, Azure DevOps, Cursor Origin, GitCafe and TanStack Source.
- Transcript rendering: markdown, tables with T3's column rules, code fences, collapsed cards, footers and the scroll-to-end pill, on the shared chrome around them.
- 161 upstream surfaces exercised end to end and 325 partially covered, tracked row by row in [PARITY.md](PARITY.md).

## What's still missing

- Most of the screen set is not yet at pixel parity: 1 of 18 screen units catalogued, 10 of 14 transcript elements verified against T3.
- Hosted T3 Connect relay enrolment and real push (APNs/FCM) are not wired up.
- Forge and provider flows are fixture-tested only; none has run against live accounts.
- Provider sign-in and install flows, usage-limit views, browser-profile import and diagnostics upload are not built.
- The binaries are still named `workbench` and `workbench-desktop`, and packaging is native (AppImage, deb, dmg, nsis) instead of the Electron shell.
- Every open row, and what each one needs, is in [PARITY.md](PARITY.md).

## Build and run

Rust 1.89 or newer, a system C compiler and Git. A provider CLI is needed only to talk to a model.

```sh
# desktop client (the window in the GIF)
cargo build --release --locked --features desktop
./target/release/workbench-desktop

# server and CLI, then the web UI at http://127.0.0.1:7878
cargo build --release --locked
./target/release/workbench serve
```

`--features desktop` is what builds the desktop binary; a plain `cargo build --release` builds the library and server only and still exits 0. Tests and lints:

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
```

The longer usage guide, covering pairing, tunnels, the MCP endpoint and agent notifications, is in [docs/product-readme.md](docs/product-readme.md).

## Credits

Gravel is a rebuild of [T3 Code](https://github.com/pingdotgg/t3code), MIT licensed, Copyright (c) 2026 T3 Tools Inc. The upstream licence is reproduced in [LICENSE-T3CODE](LICENSE-T3CODE) and the attribution notes are in [NOTICE](NOTICE). Gravel's own code is MIT licensed, Copyright (c) 2026 Ansh Chauhan, see [LICENSE](LICENSE). Not affiliated with or endorsed by T3 Tools.
