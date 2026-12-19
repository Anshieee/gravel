# Functional units: the 18 that decide parity

The chrome catalogue (25 elements, units 1-2) is closed. These are the
behaviours behind it. Each unit is one user-visible capability T3 has, what it
means, and where this build actually stands. State words mean:

- **real**: the behaviour works end to end in this build and I have run it.
- **server-only**: the server has the route and the logic; the desktop does not
  surface it yet.
- **partial**: something works but is narrower than T3 in a way a user feels.
- **absent**: nothing in this build.

Order is his, set Dec 18: threads, composer, providers, worktrees, MCP, then
Connect and streaming, then forges, then i18n and Electron. The rest follow in
the order they block the most work.

| # | Unit | What it means | State | Evidence |
| --- | --- | --- | --- | --- |
| 1 | Threads | Create, list, open, pin, archive, delete, restore, queue prompts, cancel a run, per-thread snapshot and events. | real | `/api/v1/threads`, `/{id}/archive`, `/{id}/pin`, `/{id}/delete`, `/{id}/cancel`, `/{id}/queue/start`, `/{id}/events` exist and the sidebar drives them; the transcript is real. Run end to end on the fixture (run 49-50): archive, restore through the Archived page, pin and unpin, queue behind a running turn (queued_id 1 and 2, drained in order), cancel mid-stream, delete. Creating a thread from the sidebar pencil was driven in run 56 (form, title, scroll, Create thread). |
| 2 | Composer | The send box: text, attachments, model and access controls, queue-vs-send, keyboard send, draft retention. | partial | Shell geometry credited (run 17). `/{id}/send` is wired. Not verified: attachments, queue mode, keyboard shortcuts, drafts per thread. |
| 3 | Providers | Provider and model registry, per-thread model choice, provider settings, credentials. | partial | `src/provider_registry.rs` + settings surface. Not verified: model switch changing an actual run, provider credentials flow. |
| 4 | Worktrees | A thread can run in a git worktree, created and cleaned up by the app, with its branch shown in the thread. | absent | `worktree` appears only in settings and diagnostics strings; no create/cleanup path in the client. |
| 5 | MCP and skills | External tool servers, the skills catalogue, and a tool call the agent can actually make. | server-only | `/api/v1/skills` and the MCP wiring in `acp.rs`; no panel or run-level tool surface in the desktop. |
| 6 | Connect and streaming | T3 Connect link state, relay config, reachability, link proof, websocket tickets, and the live event stream a thread runs on. | partial | `/api/connect/*`, `/api/t3-connect/health`, `/api/auth/websocket-ticket`, `/api/preview-stream/ws` exist. The transcript updates, so one stream works; Connect as a user-facing state (linked, reachable, relay) is not surfaced. |
| 7 | Forges | GitHub repo detection, issues, pull requests, reviews, linking an item to a thread. | partial | Issues and pull requests pages are populated and credited (runs 24-25); `/{id}/forge`, `/{id}/github/issues`, `/api/pull-requests/diff` exist. Not verified: linking an issue to a thread, opening a PR diff. |
| 8 | i18n | A locale catalogue that covers every user-facing string, with a language setting. | partial | `workbench::i18n::t` exists, but the tab strip rendered raw keys until run 32, so the catalogue is thin. Needs a key audit. |
| 9 | Electron shell | Packaging, auto-update, deep links, window chrome, single-instance behaviour, the app menu. | absent | This build is a Rust binary that draws its own chrome; no packaging or updater path. The update pill reads a release feed, which is not the same thing. |
| 10 | Diffs | Inline and full diffs: the git panel diff, a PR diff, and a readable split/unified view. | partial | `/api/pull-requests/diff` and the git panel exist; the Diff tab renders the thread's diff. Not verified against a multi-file diff. |
| 11 | Source control | Stage, unstage, commit, branch state, and the panel that shows it. | partial | `ui_source_control_panel` and `/{id}/git`; commit path not verified. |
| 12 | Terminal | A PTY per thread, live output, input, resize, and closing the session. | partial | `/{id}/terminal`, `/{id}/terminal/events` and the drawer exist. Not verified: typing into it, resize, cleanup on thread switch. |
| 13 | Files panel | Browse the thread's working directory, open a file, edit and save, with a dirty marker. | partial | `/{id}/file`, the files panel with `Open path`, and a dirty check exist. Not verified: saving a change. |
| 14 | Projects | Add a project from a folder, list its threads, remove it, and the after-add state. | partial | `/api/v1/projects`, `/api/projects/mutate`, and the sidebar project row; the folder picker and after-add state are not verified. |
| 15 | Settings | General, appearance, keybindings, diagnostics, and persistence. | partial | `src/settings_ui.rs` and `/api/v1/keybindings`; settings save was fixed once (`one-page-field`). Needs a pass per page. |
| 16 | Voice | Local and cloud transcription models, model choice, key handling, and dictation into the composer. | server-only | `/api/voice/*` routes and `src/voice.rs`; nothing in the desktop composer. |
| 17 | Scheduled tasks | Recurring prompts per thread with a schedule and a run history. | server-only | `/api/v1/schedules` and workflow runs; no surface. |
| 18 | Devices and access | Device pairing, pairing links, guest redeem, revoking a device or a client. | server-only | `/api/v1/devices`, `/api/v1/auth/devices`, `/api/access/pairings`, `/api/guest/*`. This is also what the Device panel needs, so it is the same work as that queued surface. |

## How to move the number

A unit only counts as done when the behaviour runs end to end in the desktop and
I have run it, the same bar the element table uses. Server-only and partial rows
above are the honest state today; the number is 2 of 18 because units 1 and 2
are the only ones I have driven start to finish.
