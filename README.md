# Workbench

Workbench is a Rust port of [T3 Code](https://github.com/pingdotgg/t3code). Its specification is the [pinned upstream source](https://github.com/pingdotgg/t3code/tree/2d4fe89052d351bc99153ba25b3adf5bd1ad082e). Progress toward matching the upstream screens, endpoints, adapters, and behavior is recorded in [PARITY.md](PARITY.md).

## Status

The chrome is at parity: all 25 catalogued elements of the T3 Code window are
matched against T3's own captures, down to the pixel, including the top bar, the
sidebar, the composer, the message cards and their footers, the usage, issues
and pull-request pages, and the right panel's tab strip. That is the shell, not
the product.

Behind it are 18 functional units. Three run end to end today: threads (create,
list, open, archive, pin, queue, cancel), the composer, and the files panel
(browse, open, edit, save with a dirty check). Most of the rest are partial - the
server route and the panel exist, but the behaviour has not been driven end to
end - and worktrees, MCP and skills, voice, scheduled tasks, device access, i18n
coverage and desktop packaging are absent or server-only.
[FUNCTIONAL-UNITS.md](scripts/parity/FUNCTIONAL-UNITS.md) records every unit with
its state and the evidence for it.

Four T3 surfaces are queued build work rather than omissions: side chat (a second
conversation per thread), subagents (the engine records runs and steps, not
subagents), device pairing (the server has the tables; the panel and a device to
pair are missing) and the embedded browser (needs a browser engine in the
desktop).

## Run locally

Install Rust 1.89 or newer, a system C compiler, and any provider CLI you want to use. Git is required for worktrees and source-control operations.

```sh
cargo run --locked -- doctor
cargo run --locked -- serve
```

Open `http://127.0.0.1:7878`. Register a project, choose a provider, and start a thread. Enter a branch name to put that thread in a separate Git worktree.

The CLI supports the same project, thread, prompt and run state as the browser.

```sh
workbench add-project /path/to/project
workbench new-thread 1 "Review the build" --provider codex
workbench send 1 "Summarize how this project is built."
workbench show 1
```

The native desktop client runs alongside the server.

```sh
cargo run --locked --features desktop --bin workbench-desktop
```

On Linux, run `workbench service install` to start an authenticated background server under your user’s systemd manager. Choose a workspace with `--data-dir` and use `workbench service status`, `restart`, or `uninstall` for that same data directory. Uninstalling removes the service unit and keeps the workspace data.

Build a desktop installer with `scripts/package-desktop.sh FORMAT OUTPUT_DIR`.
On Linux, use `appimage` with `appimagetool` on `PATH` (or set `APPIMAGETOOL`) or use `deb` with `dpkg-deb`.
On macOS, use `dmg` with the Xcode command-line tools. For Windows, use `nsis` with `makensis`.
To package binaries you already built, pass their directory as the third argument. Each package installs the native desktop client and its local server together.

The touch-first native client uses the same server and can sign in with a pairing code. The [mobile build instructions](mobile/README.md) cover running the client on a development machine and packaging it for Android and iOS. The mobile client currently covers projects, threads, prompts, cancellation, approval decisions, archived threads, usage counts, workflow definitions, per-thread diffs/files/one-shot terminal/pull requests, and a settings summary.

## Language

The web, desktop and mobile clients are localized into the same 11 locales as upstream T3 Code: English, Deutsch, Español, Français, 日本語, 한국어, Polski, Português (Brasil), Русский, Svenska and 中文（简体）. The message catalogs in [assets/i18n](assets/i18n/UPSTREAM-NOTICE.txt) are adapted from the upstream MIT translation files (see the included upstream notice).

Switching is immediate in every client. In the browser, open **Settings → General → Language**; the choice is kept in a `workbench_language` cookie for that browser and mirrored into the server settings store, so other clients without their own choice follow it. **System default** follows the browser `Accept-Language` list (web) or the host locales (native clients). The desktop client also accepts `--language <locale>` / `WORKBENCH_LANGUAGE` and otherwise remembers its choice in `<data-dir>/language`; the mobile client keeps its choice in its app-private profile and mirrors it to the server when connected. Coverage is partial: the workspace shell, settings navigation, General/Appearance pages and composer prompts are localized, while panel pages, some settings body copy and Intl date/number formatting remain English for now — see [PARITY.md](PARITY.md) §10.

Set `WORKBENCH_URL` and `WORKBENCH_TOKEN_FILE` when connecting to a different authenticated server. The default data directory follows the operating system's application-data convention. Set `WORKBENCH_DATA_DIR` to choose a directory.

To bring over projects and transcripts from an existing T3 Code SQLite backup, import it while the Workbench server is stopped.

```sh
workbench import-t3 /path/to/statev2.sqlite
```

Workbench reads the source database in read-only mode. Imported threads start a fresh provider session on their next turn and carry recent transcript context into that session.

## Providers and delegation

- Codex, Claude Code, OpenCode, Pi, Kiro, Muse Code, and fx use their locally installed CLIs and account configuration. `workbench doctor` checks which executables are available.
- Select **Codex with approvals** for streaming turns with one-time command and patch decisions in the browser or desktop client.
- Set `WORKBENCH_ACP_COMMAND` to an ACP v1 executable and, optionally, `WORKBENCH_ACP_ARGS` to a JSON array of arguments. ACP v1 agents choose their model through their own configuration.
- OpenCode delegation defaults to `opencode/muse-ember-1.1-free`. A delegation has its own transcript, provider session, and link back to the parent. Choose a worktree branch when a child needs an independent checkout.
- Codex uses its read-only or workspace-write sandbox. The other adapters use their provider's permission controls. Provider access and login stay on the host.
- Prompts queued behind a successful turn start in order. A cancelled or failed turn leaves queued prompts available to resume or remove. Schedules run on the host and persist across restarts.
- Workflow definitions are TypeScript files in the data directory's `workflows` folder (override with `WORKBENCH_WORKFLOWS_DIR`, or upstream's `T3CODE_WORKFLOWS`). Turn workflows on under **Settings → Labs → Workflows**, then write files with top-level `T3.workflow(...)` calls. The server checks and lists them at `/workflows` — a file that does not check keeps its last good version listed — but does not execute runs yet, so agent steps, questions, and schedule, webhook, or opened-item triggers do not fire.

Use the Git panel to inspect the working tree, view the diffs captured around a run, and stage, commit, or push changes. The Source control panel detects the checkout's forge and can list and create issues and pull or merge requests. Push the topic branch before creating a review. GitHub uses an authenticated `gh` installation on the host. GitLab and Forgejo use personal access tokens and return up to 50 open items per list.

- Set `GITLAB_TOKEN` for gitlab.com or `CODEBERG_TOKEN` for codeberg.org. For a self-hosted instance, use `WORKBENCH_GITLAB_TOKEN__GITLAB_EXAMPLE_COM` or `WORKBENCH_FORGEJO_TOKEN__FORGEJO_EXAMPLE_COM`, substituting your host in uppercase and replacing punctuation with underscores. Include the port if the host has one.
- If a self-hosted forge uses a custom domain, add it to `WORKBENCH_GITLAB_HOSTS` or `WORKBENCH_FORGEJO_HOSTS`. Set `WORKBENCH_GITLAB_BASE_URL` or `WORKBENCH_FORGEJO_BASE_URL` when its web application uses a path prefix or a different port.

The Files panel opens and edits text files and previews HTML. With Chrome or Chromium installed on the host, the preview can export a PNG or a playable HTML recording of up to 10 seconds. Set `WORKBENCH_BROWSER_BIN` to select the browser executable. Capture uses an isolated profile with network access disabled. The recording replays frames sampled from the HTML and its timers.

~~~sh
workbench forge 1 reviews
workbench preview 1 demo.html --out preview.png
workbench preview 1 demo.html --duration-ms 3000 --out recording.html
~~~

The Terminal panel runs one-off commands and persistent shell sessions.

Local Android devices can be previewed and driven from **Settings → Devices** once device support is turned on there: devices connected through `adb` (or SDK AVDs through the `emulator` binary) are listed with a live screenshot you can tap, plus Home/Back/Recents buttons. The same host backs the `device.*` websocket methods and authenticated HTTP endpoints (`GET /api/v1/devices/{id}/screenshot`, `…/stream.mjpeg`, `POST …/input` for tap/swipe/key/text). Set `WORKBENCH_ADB_BIN`/`WORKBENCH_EMULATOR_BIN` to override the binaries, or install the Android SDK and set `ANDROID_HOME`. iOS simulators (macOS/Xcode), SSH device hosts, Expo EAS simulators, and Simlock gateways are not supported — see [PARITY.md](PARITY.md) §5c/§9.

Open **Issue trackers** for Linear and Jira. Configure the host with `WORKBENCH_LINEAR_TOKEN` for Linear, or `WORKBENCH_JIRA_BASE_URL`, `WORKBENCH_JIRA_EMAIL`, and `WORKBENCH_JIRA_TOKEN` for Jira Cloud. Browse teams and projects, search and read issues, file new issues, post comments, and link issues to threads. The API under `/api/v1/issue-trackers` also supports pagination, workflow state changes, and issue edits.

~~~sh
workbench issues list linear ENG --query build
workbench issues link 1 linear ENG-42
~~~

## Remote access

Workbench listens on loopback by default. To connect from a phone or another computer, reverse proxy the service through HTTPS and preserve the public Host header.

```sh
workbench serve --public-origin https://workbench.example.com
workbench token
```

Use the token to sign in through the browser or send it as an HTTP bearer token. The server stores its token and SQLite state in the data directory. The HTTPS proxy can run on the same device and forward to the default loopback listener.

From a signed-in administrator session, open **Device access** to issue a one-time pairing code or revoke a device. Codes expire after 10 minutes. Read-only devices can browse threads and transcripts. Operator devices can also send prompts and use workspace tools. Open `/pair` on the device to redeem its code.

For a CLI device, create a code on the host and redeem it on the client. The redeem command reads the code from standard input.

~~~sh
workbench pair create "My tablet"
workbench --url https://workbench.example.com pair redeem --out ./tablet-token
workbench --url https://workbench.example.com --token-file ./tablet-token threads
~~~

For private SSH access, start the host with `workbench serve --require-token` and open a client tunnel.

~~~sh
workbench tunnel connect user@workstation --local-port 8787
~~~

Connect to `http://127.0.0.1:8787` while SSH is running. If the workstation must initiate an outbound connection, use `workbench tunnel publish user@relay --remote-port 8787`. A reverse proxy on the relay can forward from HTTPS to loopback port 8787. Start the workstation server with the proxy's public origin for that setup. The SSH host must already be trusted and configured for key-based login.

The stateless MCP endpoint is available at `/mcp` and can list providers, projects, and threads or read a transcript. Start the server with `--mcp-delegation` to enable the authenticated `delegate_task` tool. Thread events are available as a server-sent event stream at `/api/v1/threads/{id}/events`.

## Agent notifications

A device can opt in to agent alerts (approval needed, run completed or failed) by registering itself with `POST /api/v1/agent-awareness/devices` (authenticated; read-only paired devices may register their own opt-in). Registration is off until a device registers, and each device chooses which alert kinds it wants. Alerts are delivered, in order, to the device's `endpointUrl` webhook if it supplied one, else to the operator-configured `WORKBENCH_AGENT_AWARENESS_WEBHOOK_URL` (with `WORKBENCH_AGENT_AWARENESS_WEBHOOK_TOKEN` sent as a bearer token when set) — any HTTPS push bridge can sit behind that URL — else to a persisted local inbox the mobile client's **Notifications** screen polls (`GET /api/v1/agent-awareness/deliveries`, with the live aggregate at `GET /api/v1/agent-awareness/activity`). This build has no APNs/FCM provisioning, iOS Live Activities, or T3 Connect relay enrolment: push tokens recorded at registration are stored but not used to push, which delivery records report honestly as `push_token_registered_provider_not_configured`.

## Verification and scope

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
```

Provider integration tests use local stubs. Git tests use temporary repositories and a local bare remote. Forge API tests use local HTTP fixtures. Run the optional Chromium fixtures with `cargo test --locked browser::tests -- --ignored`.

The [parity checklist](PARITY.md) records verified results and the remaining work for each upstream surface.
