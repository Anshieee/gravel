# Handover

## Run 48 (Dec 26): the queued prompt answers to the chord

**Upstream's rule, from its own source.** `ctrl+shift+enter` is bound to
`thread.steerQueuedMessage` ("Queue: Send First Queued Message" in the
keybindings page), and `ChatView.tsx` hands it to the queued-runs control's
`steerNext`. `composer-logic.ts` explains the rest: `useChatShortcuts` consumes
that command whenever a queued message exists, so the composer's own table only
reaches its normal paths when the queue is empty.

**What this build had.** `composer::intent` returned `None` for every Shift
chord unless the send shortcut needed the modifier, with a comment saying the
queued-message chord had no surface here. The queue itself was there - the
thread menu lists queued prompts, `Run next queued prompt` starts one, each row
can be removed - but the keyboard path did not reach it.

**What it does now.** `intent` takes `queued` and returns `SteerQueued` for
`Mod+Shift+Enter` when plain Enter sends and a prompt is waiting.
`steer_first_queued` then acts on the first queued prompt rather than on the
editor's text: a live run takes it through the same multipart route the
composer's own steer uses (`follow_up_behavior=steer`), an idle thread starts it
through the queue's `start` route, and either way the queued copy is removed so
the queue cannot send it twice. The editor keeps what it holds; only the newline
egui adds for the chord is dropped.

**Driven on Dec 28, and the drive found the gate.** The chord was first wired
inside the composer's existing `can_send` block, which requires text in the
editor - and the state the chord exists for is an empty editor right after a
prompt was queued. The probe showed only two key events for a three-chord drive
and the queue kept its prompt. The chord is now decided before that gate, on
`enter_pressed && composer_edit_focused && modifier && shift` alone, and only
acts when a queued prompt exists.

Driven on thread 1 of 54760 with `GRAVEL_SEND_PROBE=1`: plain Enter sent
(`intent=Some(Foreground)`, `running=false`), Ctrl+Enter on the live run queued
(`intent=Some(Alternate)`, `steer=false`), then Ctrl+Shift+Enter with an empty
composer took the queued prompt: the server's queue came back `[]`, run 19
`cancelled`, run 20 `running`, and the transcript carries the queued text as a
sent bubble. The suite has not run since the gate fix - that is the next step
before the commit.

## Run 47 (Dec 23, ~04:00 UTC): an open control keeps its page, and the ring says it is open

**The dark slab was one unset field.** egui paints an open widget's frame from
`widgets.open.weak_bg_fill` and its label from `widgets.open.fg_stroke`. The
theme set `bg_fill`, `bg_stroke`, `fg_stroke` and `corner_radius` on `open` and
never touched `weak_bg_fill`, so the fill fell back to the framework default
while the label stayed the palette's ink: a black box with no readable text.
That is what the Send shortcut trigger showed while its popup was open
(`r46b-step04-popup.png`).

**The fix is the fill plus the ring, not the fill alone.** Upstream's
`selectTriggerVariants` default variant keeps `bg-background` and moves only a
`focus-visible:ring-[3px] ring-inset` in `ring-ring/24`; `--ring` resolves to
`--app-theme-focus`, which `themePalette.ts` fills from the accent. So:

* `t3_theme::apply` now sets `open.weak_bg_fill = p.page`, `open.expansion = 0`
  and leaves the hairline stroke, which is upstream's `border-input` on a page.
* `t3_theme::focus_ring` returns the accent at 24%, 3 px wide.
* `t3_select` (in `workbench-desktop.rs`) is now the only way the app builds a
  combo box: it wraps `ComboBox`, reads the popup's open state back through the
  same id egui builds, and paints the ring inset on the trigger's own rect while
  the popup is open or the trigger holds focus. All eight combo boxes go through
  it (Send shortcut, Follow-ups, Language, Server profile, the provider picker,
  the two scheduled-task rows, pairing access).

**Driven** (Settings > Chat, 1200x800, `click.py --home-root`): with the Send
shortcut popup open the trigger reads `Enter` on the page fill inside a 3 px
accent ring, and the three options sit under it; picking `Ctrl + Enter always`
closes the popup with the same fill and a hairline border; the Follow-ups popup
opens the same way around `Steer`. Screenshots `r47a-step06-s3.png` and
`r47b-step08-b3.png`.

**The `@` menu walks the tree now.** It used to list the thread's root and
stop there: directories were filtered out, so a file in a subfolder could not
be mentioned at all. `Command::Files` carries a `path` now, `get_file_entries`
asks the route for it (the route always took one), and the menu splits the
typed token at its last `/`: everything up to and including that slash is the
directory to list, the rest filters names. Directories are drawn with a
trailing slash, picking one writes `@<dir>/` back into the composer and hands
focus to the editor so the next level is listed at once, and picking a file
writes `@<path> ` as before. Names starting with `.` are left out, which is why
`.git` does not appear beside `src/`. Driven on thread 1 of 54760 with a
`src/` added to its workspace: `@` lists `src/` beside the three files,
`@src/` lists `src/lib.rs` and `src/main.rs`, clicking `src/` leaves the
composer at `@src/` with that list under it, and clicking `src/lib.rs` leaves
`@src/lib.rs`. Screenshots `r47d-step06-u2.png`, `r47f-step05-w1.png`,
`r47f-step07-w2.png`.

**The same state is shared.** `widgets.open` is also what egui's menu buttons
paint with while their menu is open (`egui/src/menu.rs`), so the File/View menu
buttons and the five chevron menu buttons (`chevron_menu_button`: model, access,
effort and the two nav pickers) were drawing the same dark slab and now keep the
page fill. None of them had a ring before this and none has one now: upstream's
`ghost` variant, which those triggers are, rings at 2 px on focus only, and the
open ghost trigger takes `bg-accent` rather than the page. That difference is
noted here rather than guessed at.

## Run 46 (Dec 23, ~03:50 UTC): the shortcut question settled, and Connect says what it does

**Picking the send shortcut by clicking the dropdown is not a stale read.** Three
drives picked `Ctrl + Enter always` through Settings > Chat in the session they
then typed in, and the composer's own probe read the new value the moment the
click landed: plain Enter came out `shortcut=mod-enter modifier=false
intent=None` (it broke the line, nothing sent) and Ctrl+Enter came out
`modifier=true intent=Some(Foreground)` and sent (`click path three`, `probe
decision`, `fast chord` on thread 1 of 54760, each steering the live run as
`behavior=steer alternate=false running=true steer=true`). The page's own
Follow-ups sentence flipped to `Ctrl + Shift + Enter` in the same frame, and
`$XDG_DATA_HOME/workbench/desktop-settings.json` holds `mod-enter` afterwards.

**Why one earlier attempt did not send, and what now makes that attributable.**
Two harness facts, both fixed in `scripts/parity/click.py`:

* `click:"Ctrl + Enter always"` used to crash the driver: a `+` in a step is the
  click-offset syntax, so the label's own plus was read as `+ Enter always` and
  the float parse threw. The suffix now counts as an offset only when it parses
  as `dx,dy`.
* `xdotool key ctrl+Return` presses and releases both keys in one batch. A slow
  frame can process the pair together and see Enter with Ctrl already up, and
  the app then correctly reads a plain Enter - under `mod-enter` that is a
  newline, not a send. Run 45's failing drive ran while the test suite was
  compiling on the same two cores, which is exactly when frames get that slow.
  The driver now has `slowkey:ctrl+Return`, which holds the modifier across two
  frames, and both chords are used deliberately: the fast one to reproduce the
  artifact, the slow one to drive the behaviour.

**The probe names the decision.** Under `GRAVEL_SEND_PROBE` the key handler now
prints `key probe: shortcut=<mode> modifier=<m> shift=<s> alt=<a>
running=<r> intent=<i>` before it acts, so a future "did not send" is a line of
evidence rather than an anecdote.

**`click.py --home-root`** pins one HOME/XDG tree across runs (the launch root is
printed either way). Without it a setting picked in the UI dies with the run,
because each run gets a fresh tempdir - which is why run 45 had to seed the file
before launch. `log:probe` and `log:evt` now filter the app's stderr by kind.

**Connect and streaming (unit 6) told a lie, now corrected.** The Live updates
panel said "Threads update by polling the thread snapshot... this build does
not [run a stream]", which stopped being true when the client began subscribing
to `GET /api/v1/threads/{id}/events`. It now reports the transport the open
thread is actually on - `Live event stream attached to the open thread, as T3
holds one; the snapshot poll is the watchdog after 12s of silence` - or the
reconnect countdown with the poll covering the gap, or "no thread is open".
Driven with thread 1 open and the page captured.

**Re-stamp: 9 of 18, unchanged.** Composer (2) stays partial - every behaviour in
its row is driven, but five named T3 behaviours have no surface here and two of
those are structural (send-and-advance-to-next-thread, the queued-message
chord). Connect and streaming (6) stays partial for the hosted-account link.
Partial: 2, 3, 5, 6, 8, 15. Server-only: 16. Absent: 9.

## Run 45 (Dec 23, ~03:20 UTC): the transcript fix lands, the composer driven

**Committed: the transcript fix.** The full suite went green on the tree run 44
left (lib, bin and integration targets, one command:
`cargo test --profile dev-fast --features desktop --lib --tests`). Before that
one of `assistant_text`'s own vectors was still red - `body\n`★ Insight ───`\tbody`
- and the vector was wrong, not the port: upstream's second alternative ends
`[ \t]*(?![^\r\n])`, so a tab may follow the closing backtick only when the line
ends there. The vector now ends the line and the false case is pinned beside it.

**Driven: Follow-ups set to Queue, and the flip in both directions.** Settings >
Chat's Follow-ups dropdown switched to Queue in the session (the description
under it changes with the send shortcut, as upstream's copy does). Against
thread #1 on 54760 with the fixture's 40-second agent: plain Enter on a live run
queued (`Queued prompts (1)`, `queued by enter`, run #4 untouched), then
Ctrl+Enter cancelled run #4 (`cancelled` + `Run cancelled.`) and started #5.
Server-side the same sequence reads queue `[{"id":3,"prompt":"queued by
enter"}]`, runs `(4, cancelled)`, `(5, running)`.

**Driven: the paperclip.** `clickicon:attach` (the app's own `RECT attach` hook)
opens the thread workspace's file list; picking `README.md` staged the chip
`README.md · 10 B` with its own remove control, and picking a 64 px PNG staged
it beside the chip as a thumbnail with its own remove control. The chip drive
needed one harness change: `click.py` only read `RECT icon-<label>`, so the
paperclip and send arrow had no name to click; its pattern now reads both forms.

**Re-shot: the two-turn frame** (`run45h-step10`). The user's two-line prompt
now draws as two lines in their bubble, the interrupted row ends in the
`cancelled` badge with `Run cancelled.` as a muted caption under it, and the
badge sits 6 px under the row rather than 20. The assistant echo still reads as
one line, which is what T3 does with soft breaks.

**Driven: the modifier-shortcut mode and its own flip.** With Settings > Chat's
Send shortcut set to `Ctrl + Enter always`, plain Enter inserts a newline and
Ctrl+Enter sends; on a live run Ctrl+Enter steered it (the app's own probe read
`alternate=false running=true steer=true`) and Ctrl+Shift+Enter flipped to a
queue (`alternate=true running=true steer=false`), leaving the run untouched:
`Queued prompts (1)`, queue `[{"id":7,"prompt":"flip by ctrl shift enter"}]`.

One harness fact the drives turned up: `click.py` gives every run a fresh
HOME/XDG tree, so a shortcut picked in Settings does not survive into the next
launch and a second run starts back on `enter`. The drive therefore writes
`send_shortcut` into `$XDG_DATA_HOME/workbench/desktop-settings.json` (the real
HOME's file is `/home/t3code/.local/share/workbench/desktop-settings.json`)
before launching. In the session where the shortcut was picked by clicking the
dropdown, Ctrl+Enter did not send; with the same value loaded at launch it does,
so the click path is worth one more look before it is called a defect.

`GRAVEL_SEND_PROBE=1` is the fastest read on any of this: it prints the app's
own follow-up decision on every send.


## Run 44 (Dec 23, ~02:30 UTC): the composer flip lands, and a turn reads as a turn

**The composer commit is in** (`be1de2a`), after the full suite went green on
the work run 43 left uncommitted: 463 lib tests (2 ignored), 3 main, 142 http,
3 i18n. `src/composer.rs` ports upstream's two submission functions and the
dispatch-mode resolver with their own tables, and the desktop wires them: the
send chord, the flip, Ctrl-click on Send, and T3's copy in Settings > Chat and
the Send tooltip.

**A user's own line break was being thrown away.** `t3_markdown` had one rule
for every caller, so a soft break in markdown always became a space, which is
what T3 does for assistant text - `ChatMarkdown` defaults `lineBreaks` to
false and only `shouldPreserveAssistantLineBreaks` (a `★ Insight` line) turns
it on for an assistant row. But `TimelineUserMessageRow.tsx:1449` passes
`lineBreaks` unconditionally, so a prompt typed as two lines shows as two
lines in T3 and showed as one here. `t3_markdown` now takes the flag, user
messages pass true, assistant messages pass
`assistant_text::preserves_line_breaks` (upstream's regex, ported with its own
tests), and everything else keeps markdown's rule.

**A run's status now reads as a status.** T3 draws an interrupted item's state
as `AssistantStatusBadge` (`TimelineAssistantRows.tsx:326`): rounded-full,
hairline border, `px-1.5 py-0.5`, mono at the smallest size, muted, `mt-1.5`
under the row. This build printed status rows as bare monospace lines with the
same 20 px message gap above and below, so "cancelled" and "Run cancelled."
read as two more lines of the message. Status words now draw as that badge, a
status sentence draws as muted caption text, and a work row that follows a
message takes 6 px instead of 20 so the badge sits under what it describes.

Not driven this run, and it is the next run's first job: the three composer
drives run 43 listed (Follow-ups switched to Queue with Ctrl+Enter steering
the other way, the paperclip's text-file chip, image staging, and
Ctrl+Shift+Enter under a modifier shortcut) and the re-shot two-turn frame.
The transcript change above compiles with `--features desktop` (green) and is
uncommitted: the full suite is not green yet. Its first run was red on two of
`assistant_text`s own test vectors, both asserting cases upstream does not match
(a colon straight after the insight marker, and a marker line with trailing
spaces); both vectors are corrected in the tree, so the next run runs the suite
and commits. No frame has been shot of the transcript change yet.

## Run 31 (Dec 23, ~21:40 UTC): the suite runs again, a clean fixture, and Settings > MCP

**The full suite ran for the first time since the provider-auth work**: 437 lib
tests (2 ignored), 16 i18n, 3 desktop-local and 139 http. Five http tests failed
and every one was a stale test rather than the code. Four asserted the old name
in strings the app has carried since the rename to Gravel - the default theme
card's label, the agent-awareness aggregate title, the thread page's `<title>`
suffix, the PR-links setting's copy and the theme-file hint - and one asserted
the old provider-auth contract (a single `cli` method, a `start` that always
refused, a message saying credentials were or were not found). The four string
tests now assert what the pages say; the auth one drives the contract runs 28-30
built: the methods are the provider's own (`chatgpt`, `apiKey`), the state is
`idle` with the account's own line, and a method the provider does not offer is
refused by name. It no longer asks `provider.auth.start` for a real flow, which
would run the host's own CLI inside a test.

**Compiling the bin's tests found a defect nothing had run into**: the desktop's
`palette_commands_include_actions_and_threads` did not compile, because the
client-side `Thread` gained `pinned`, `created_at`, `archived_at` and
`updated_at` and the test's struct literal was never brought along. The bin's
test target had not been built since. The literal now carries all four.

**A rename miss the desktop still showed**: the project-removal confirmation
read "Those threads and any archived threads are deleted from T3 Code." It says
Gravel now, like every other string on that page.

**The fixture is clean.** Threads #1 ("acct-b 401") and #2 ("run30 account
picker") were archived and then deleted through the API - the server refuses a
delete before an archive, which is T3's own rule - and the throwaway accounts
`codex-b` and `codex-tmp` were removed from `providerInstances`. What is left is
what a fresh user has: project `proj`, no threads, no provider instances, no
schedules, no devices. Left alone because they sit outside the data directory:
`/tmp/gravel23/homeB` and the `codex-b` home under
`.local/share/gravel-parity/run23`.

**Settings > MCP exists (unit 5's first surface).** A new route,
`GET /api/v1/mcp/servers`, serves `agent_mcp::list_servers()` - the same merge
the websocket's `tools.agentMcpServers` answers with, reading `.mcp.json`,
`.claude.json` and Codex's `config.toml` - and a new settings section under
Agents draws it: each server with its transport and the config files it came
from, an honest empty state when the machine has none, and below it the skill
catalogue the composer's `$` menu reads, with a toggle per skill that writes the
server's `disabledSkills` setting. Driven on the fresh fixture: the page drew
"MCP servers / No MCP servers are configured for the agents on this host." and
six skills; unchecking `create-statusline` wrote
`disabledSkills: ["create-statusline"]` and `GET /api/v1/skills` came back with
that skill `enabled: false`, which is the state the composer's `$` menu filters
on. The setting was cleared again after the capture, so the fixture is as it was.

Not built, and named rather than faked: adding or editing a server from the app
(this build reads the agents' config files and does not write them), and a tool
call the agent can actually make - codex is signed out on this host, so no run
can carry one.

## Run 23 (Dec 23, ~00:50 UTC): the catalogue is the CLI's, and the wizard can configure an account

**The provider catalogue is now probed at runtime, which was the last named
catalogue gap.** `codex debug models` renders Codex's own catalogue as JSON;
the server asks the installed CLI (ten-second timeout, five-minute cache, one
fork per five minutes rather than one per snapshot) and serves the models it
lists, filtered to `visibility: "list"` and ordered by the CLI's own priority,
the first marked default. Claude and OpenCode stay on the identifiers T3's
contracts name - neither binary is installed here, so a probe for them would be
code nobody has seen answer. Each provider's payload now carries `modelsSource`
(`cli`, `contract` or `none`) so a contract list that has drifted is visible
rather than silent.

Driven against a fresh data dir and the real installed Codex 0.175.0:
`GET /api/v1/providers` returned `codex` with `modelsSource: "cli"` and nine
listed models - `gpt-6.3-astra` (default), `gpt-6.2-sol`, `gpt-6.2-astra`,
`gpt-6.1-terra`, `gpt-6.1-sol`, `gpt-6-astra`, `gpt-6-sol`, `gpt-6-luna`,
`gpt-5.6-luna` - where the build used to serve seven hand-typed slugs that
included `gpt-5.4` and `gpt-5.3-codex`, neither of which this CLI lists. The
same payload reported the CLI's own line for the default account:
`Logged in using ChatGPT`. `claude` and `opencode` came back `contract`,
`acp` and the harness providers `none`. Unit tests cover the parser (listed-only,
priority order, first is default) and the contract fallback.

**The Add provider wizard can now give an instance its own environment**, which
is what a second account actually is. The Identity step gained an Environment
section - name/value rows with add and remove, validated with the server's own
rule (a variable name this layer can pass on, a value to pass, no duplicates) -
and `Add instance` sends them as the instance's `environment`. Before this the
wizard created instances with a driver and a label only, so a "second account"
made through the UI was the default account under another name: there was no
way to give it a `CODEX_HOME` at all. The Account step's wording for a driver
with no configuration lost a stray run of spaces while it was there.

**Not driven yet, and the reason:** the wizard's new Environment rows and the
account-bound run that follows them were not walked through the desktop in this
run. Reaching Settings > Providers hit a defect: at 1100x780, with one project
and no thread selected, the sidebar's Settings icon (centre 131.5, `rect.top()
+ 56`) does not respond to a click, while the compose icon beside it does. Four
clicks across three runs, one with a hover first and one with a repeated click,
produced byte-identical frames. The handler looks right on the page
(`live: true`, `self.page = WorkspacePage::Settings`), so the next run should
check the utility row's hit rects rather than the page. Until Settings opens,
Providers cannot be reached in the UI at all, so the unit stays partial and
nothing was credited.

## VM image driver (Dec 22–23, after d109147)

The desktop paperclip opens the workspace list and now stages real PNG/JPEG
bytes, not a filename or a pasted block. A thumbnail is drawn in the composer;
its remove control removes the bytes too. Image bytes are separate from text
through multipart parsing, the queue, and SQLite. Multipart text attachments
keep their old prompt delimiters. The desktop receives image metadata in the
snapshot and fetches bytes separately on the authenticated, thread-scoped route.

Driven on the Oracle VM (`--profile dev-fast --features desktop`) with a clean
loopback fixture and the installed Codex 0.175.0, not `WORKBENCH_FAKE_AGENT`:

- Desktop thread 4: clicked paperclip, selected `fixture-stripes.png`, saw the
  staged image, entered text, clicked Send, saw the image above the text and
  the composer clear. Exactly one run completed. Switching away and back kept
  an unsent image only in its own thread; clicking its remove control cleared
  it. The installed CLI posted a
  Responses `input_image` with the same SHA-256 as the upload. The local
  fixture's reply reports byte receipt; it is not an inference result.
- Codex App Server thread 2: posted the PNG to the normal multipart form;
  `turn/start` carried typed image input and the actual Codex App Server sent
  the same bytes to the test endpoint as an `input_image`.
- Thread 3: sent a JPEG while a text-only turn was running. Observed it queued,
  then both runs completed. The JPEG matched at the provider boundary after
  `codex exec resume` and at the authenticated transcript image route. No
  credential returned 401. Pairing its message ID with the wrong thread returned
  404. Snapshots carry only the filename and position, not the bytes.
- The first click-through found a duplicate-send trap: the form had committed
  but the desktop rejected the successful 303 and left the sent prompt and
  image in the composer. The client now accepts only a 303 back to the specific
  thread, not a redirect to login. The next drive showed the empty composer.

Focused tests passed: all 18 composer-form tests, all 7 Store unit tests, all
27 Codex App adapter tests, and the image-filtered unit run (6, overlapping).
The malformed-image and empty-prompt POSTs also returned 400 in the fixture
without adding another run.

Evidence: `staged-final.png`, `sent-final.png` and `picker-final.png` under
`~/.local/share/gravel-parity/vm-image-driver/` on the VM. The screenshot of a
single sent image uses the upstream 12rem height and aspect-fit treatment; no
matched T3 frame for this path was captured in this run. The local Responses
fixture can be restarted with `scripts/parity/image-transport-fixture.py`.

Gaps, not claimed: hosted model image interpretation; image-only sends (Codex
CLI rejects an empty stdin prompt); other adapters; assistant-generated images;
T3's broader file formats/limits, local native chooser and clipboard, draft
image storage across desktop restarts, click-to-enlarge and multi-image collage
parity. This is a proven outbound Codex slice, not a completed Composer unit.

The immediately preceding provider wizard (d109147) proves navigation, per-account
instance creation, and the Accounts list rendering the probe's own sign-in
status. It used a status stub and does not prove a real sign-in or distinct
live account execution from the wizard. The Provider unit remains partial.

## Run 60 (Dec 21, midday): a first hour with the installed app, and the two dead ends in it

The tarball was unpacked and installed the way a person would: `dist/gravel-0.1.0-aarch64-linux.tar.gz`,
`install.sh --prefix`, a throwaway XDG dir, then the installed binary with a data directory
that had never been used. Three things showed up, in the order a new user meets them.

**The archive carries no server.** `bin/` holds `gravel` alone, and the desktop entry was
`Exec=gravel %u`. The client's managed local server is spawned from a sibling of its own
executable or from `PATH`, so an installed app had nothing to talk to: it points at
`127.0.0.1:7878` and never starts anything there. `install.sh` now installs `workbench`
when it sits beside the client, says what to do when it does not, and prints which server it
installed; the entry is `Exec=gravel --managed-local %u`, so a launched app owns its server.
Verified by installing into a throwaway prefix: both binaries land in `bin/` and the entry
reads `Exec=gravel --managed-local %u`.

**A fresh install could not add a project.** With no projects, the sidebar's per-project
loop never runs, and the Add project form was drawn inside that loop: the folder button
toggled a form that had nowhere to draw, and New thread answered "Add a project first."
with nothing to click. A new user was stuck on an empty shell. The form now also draws when
there are no projects - and it has to sit outside the thread-form branch to do so; the first
attempt put it inside that branch and still drew nothing, which the capture caught before
it was committed. The New thread line also names the folder button now. Run 472 shows the
form open on a clean data directory.

**The managed server outlives its client.** Start a client, quit it, start another with a
different data directory: the app finds the first server on 7878, adopts it as "external;
not owned, will not be stopped", and gets a 401 from the token it does not have. Fixed in
run 59: when a managed start adopts a server it did not spawn and Connect comes back 401,
the app moves to a port derived from its own data directory (8800-8999, so a restart lands
on the same one) and runs its own server there. Driven with two data directories: the
second app connected on 8827 instead of sitting on the 401. The first server is still left
running, unowned, when its client quits - stopping it is a separate gap.

Walked in this pass, on the installed tarball with a never-used data directory: clean start,
add project, create thread, a real codex run (prompt answered "ready", turn completed,
15799 in / 5 out tokens), the one-off command box, the interactive terminal (Running, live
prompt in the project directory), attaching a file (the paperclip opens the thread
workspace's own file list, and picking README.md staged a "README.md . 53 B" chip in the
composer), and quitting and reopening the app (relaunched on the same data directory, back
on the same thread with the transcript intact).

Provider stderr no longer prints in the transcript. Each adapter forwards a provider's
stderr as capped `stderr: ...` status rows; the timeline now skips those and keeps the
status rows that carry meaning (turn started, turn completed with token counts). The rows
are still stored, so a run log can read them later - hiding them at render is the display
half of the fix, and giving them their own log surface is the other half.

`GRAVEL_RECT_LOG=1` prints the composer paperclip's rectangle in window pixels to stderr.
The capture harness uses it to click the control instead of guessing where the glyph drew,
after three guessed clicks landed in the editor instead of the paperclip.

An attachment now reaches the agent: the chip staged, the prompt went out with the file, and
the transcript of that turn shows the file's text carried inside the user message - codex
answered "OK" with 31657 input tokens against 15799 for the same prompt without the file.
Run 2 completed in eight seconds.

The transcript used to print the attachment wrapper into the user's bubble - "--- attached
text file 1 of 1: README.md ---", then the file's text, then the end marker. That was the
wire format showing through. The bubble now carries the prompt and a chip per file
("README.md . 53 B"), the way T3 marks an attachment on the message; the file's contents are
no longer pasted into the conversation. `split_attached_files` pulls the blocks out of the
message text and `attached_file_chips` draws one chip each, in both the collapsed and the
expanded card.

The send that carried the file went through the server's own form route (`POST
/thread/{id}/send`, multipart, the same route the desktop posts to), because the capture
harness kept losing the GUI's coordinate space between clicks. The composer in the app was
left holding the staged chip and the typed prompt with the send button enabled, so the only
step never exercised by a mouse is that final click on the send arrow.

## Run 59 (Dec 21, midday): the settings surface in German, and codex-app answers too

`codex-app` (Codex with approvals) runs the same `codex` binary, so it shares the same
sign-in. It is in the status table now, and the Providers page reads `Signed in · Logged in
using ChatGPT` on both Codex rows (run 460).

The settings surface answers in the app's language instead of only the shell doing so.
Settings sections carry a catalog id (`settings_general`, `settings_appearance`,
`settings_chat`, `settings_keybindings`, `settings_providers`, `settings_projects`,
`settings_scheduled_tasks`, `connect`, `settings_sharing_access`, `settings_labs`,
`settings_diagnostics`, `settings_archive`), and the nav row, the page heading and the nav
group headings (`nav_preferences`, `nav_agents`, `nav_code`, `nav_connections`, `nav_more`)
all read through `workbench::i18n::t`, as do both "Settings" titles. One id per section
means the nav and the heading cannot drift apart.

Driven, not assumed: the same build with `WORKBENCH_LANGUAGE=de` reads Einstellungen,
Allgemein, Darstellung, Tastenkürzel, Agenten, Anbieter, Geplante Aufgaben, Projekte,
Verbindungen, Freigabe & Zugriff, Verbinden, Diagnose, Archivieren (run 461); with no
language override the same surface is English (run 460).

Still English, named rather than glossed: settings row titles and descriptions (the body
copy inside each page), the Archive page heading (drawn outside `ui_settings_archive`), and
Intl date/number formatting. T3's screen-reader announcement rows stay unbuilt on purpose:
with no screen reader behind them they would be the same empty control in a different
costume.

## Run 58 (Dec 21, midday): the Providers page asks each CLI who it is

T3's provider sign-in is a managed account flow - `AddCodexAccountDialog` creates a Codex
instance and the setup panel runs the driver's own login. This layer has no account store
and holds no token, so the honest equivalent is not a key field: it is asking the CLI the
question the CLI already answers about itself. `providers_json_with_auth` runs each
provider's status command (`codex login status`), five-second timeout, on the same request
that serves `/api/v1/providers`, and attaches what came back.

The page now says it: under Codex, `Signed in · Logged in using ChatGPT`. A provider that
is not installed, or has no status command in the table, reports `unknown` and draws no
line at all rather than guessing "signed out".

That line is live, not a constant. Same binary, same data directory, one environment
variable changed between two runs: with the normal environment the page reads
`Signed in · Logged in using ChatGPT` (run 458); with `CODEX_HOME` pointed at an empty
directory the CLI answers `Not logged in` and the page reads `Not signed in · Not logged
in` (run 459). The server was restarted normally afterwards.

Named gaps: `codex-app` (Codex with approvals) runs the same `codex` binary and shares its
sign-in, but it is not in the status table yet, so it draws no line. T3's multiple-account
wizard is not built, and there is deliberately no key field and no button that does
nothing.

## Run 57 (Dec 21, late morning): T3's Chat page, and the two rows that change the thread

Settings > Chat now carries T3's own rows, with T3's descriptions: Send shortcut (Enter /
Modifier+Enter), Follow-ups (Steer / Queue), Composer > Skills in the / menu, and Activity
> Show all / Hide all. The first two were already wired; the last two are new and both
change what the thread shows, so both were driven rather than drawn.

**Show all / Hide all** is a real filter. Run 455 (default `show_all`) scrolled thread 1 to
the `cancel pass` exchange and the monospace `Run cancelled.` status row sat under the
agent's reply. Run 457 clicked Hide all, backed out of Settings, scrolled to the same
exchange: the reply and the following `second` prompt are still there, the status row is
gone. The setting persisted as `toolCallVisibility: hide_all` in the desktop settings file.

**Skills in the / menu** is off by default, as in T3. With it off (run 450) `/` lists only
`/model` and `/clear`. With it on (run 457) `/` lists `/model`, `/clear`, then the
installed skills with `$` in front - `$create-statusline`, `$imagegen`, `$openai-docs`,
`$review-agent`, `$skill-creator`, `$skill-installer` - each with its description, and
picking one writes `$name ` into the composer. One fix fell out of driving it: the skill
list is fetched by the `$` menu, so opening `/` first showed an empty list until the `/`
menu started asking for the fetch itself.

Two gaps, named rather than dressed up: T3 has four tool-call modes - Show all, Hide
successful, Hide all, Zen - and this build has two, Show all and Hide all. The description
under the row says so on the page. T3's screen-reader announcement rows are not built.

The parity harness also learned to scroll up: `wheel:-N` sends wheel-up, so a frame can be
taken of any part of a long transcript instead of only the tail.

## Run 56 (Dec 21, morning): the delivery that was not arriving, and the four rows it unblocks

Run 55 held four notification rows back because no delivery ever appeared. The dispatch
was instrumented - `eprintln!` at `spawn_notification`, at the top of `deliver`, per
registered device, and after the insert - the server binary rebuilt and restarted on the
same data directory, and one run driven to completion.

What the log said:

    aware: spawn thread=1 phase=completed has_runtime=true
    aware: deliver thread=1 phase=completed
    aware: 1 devices registered
    aware: device gravel-desktop inserted=true status=delivered

So the whole path works: the fake agent's completion goes through `run_agent`, the same
hook a real run takes, the device registered in run 55 is picked up, and the delivery row
is written (`id 1`, `channel: inbox`, `status: delivered`, `headline: Agent finished`,
`deviceId: gravel-desktop`). The earlier zero was a measurement, not a fault: the first
check ran while the fake agent's 15-second pauses were still playing out, so the run had
not completed and nothing had been dispatched yet. Worth remembering as a fixture fact -
a fake-agent turn takes 45 seconds, not the moment the prompt is sent.

With the delivery proven, the four per-event rows are back on Settings > General:
Approval needed, Waiting for input, Agent finished, Agent failed, each with T3's
description. They are not display filters: a change re-registers this desktop, the server
stores the preferences per device, and `phase_enabled` decides what it will deliver.

And the switch stops what it says it stops: with `Agent finished` on, a completed run
created delivery 1 for `gravel-desktop`; switching the row off re-registered the device
(the server then read `notifyOnCompletion: false`), a second prompt was sent, run 61
completed, and the deliveries route still held exactly that one row (run 448). Same
action, one delivery, then none.

The instrumentation is out of the tree again - it did its job and it does not belong in a
shipped build.
## Run 55 (Dec 21, morning): the desktop registers as an awareness device, and why the four rows are not drawn

The server already carries T3's whole notification model: `AwarenessPreferences` with
`notify_on_approval` / `input` / `completion` / `failure`, `phase_enabled` filtering a
delivery by phase, a delivery row per device, and `POST /api/v1/agent-awareness/devices`
to register one. The desktop showed a single master toggle and had never registered
itself as a device at all.

That part is done: the desktop registers as `gravel-desktop` on connect and again
whenever a preference changes, and its inbox now keeps only its own device's rows. The
registration is a server-side fact, checked at the route: `GET
/api/v1/agent-awareness/devices` returns the row with all four preferences and the
master switch (run 444).

The four per-event rows are **not** drawn, and the reason is the interesting part. With
the device registered and a run driven to completion, the deliveries route returned
zero rows - not just for this device, none at all. The completion path is there
(`server.rs` maps a `completed` run status to `Phase::Completed` and calls
`spawn_notification`), `phase_enabled` would pass, `activity_state_for` has everything it
needs for this thread, and the delivery still does not appear. Something in
`spawn_notification` → `deliver` is not landing, and finding it needs the lib rebuilt
(15-25 minutes) with the dispatch instrumented.

So the rows wait. Four switches over a filter that nothing passes through would be
exactly the muted-control defect this pass keeps refusing: a control that stores a value
and changes nothing a person can see. The plumbing they will sit on is in place, and the
sentence in the page says so.
## Run 54 (Dec 21, morning): Settings > Providers, the first page a fresh install needs

Unit 3's picker existed; the place a person goes to see what a provider *is* and whether
it will run did not. Settings > Agents now has **Providers**, above Scheduled tasks.

Each provider gets a card with its label, its id, whether the server found it
(`Installed` / `Not installed`), the command it looks for, and the model slugs it
serves. All of it is the server's own `/api/v1/providers` payload - `available` is
already computed there by resolving the command on PATH - so nothing on the page is a
claim the server did not make. On this box that reads Codex, OpenCode and Codex with
approvals as installed, Claude Code, ACP agent, Cursor Agent, Pi and the rest as not.

Two phrasing decisions worth keeping: `Installed` is plain ink, not the accent, because
the accent beside muted grey rows reads as a warning rather than a positive; and the
line says `command: …` rather than "on PATH", because one provider is found through a
variable (`WORKBENCH_ACP_COMMAND`) and "on PATH" would be a promise the page cannot keep
for it.

What the page does not do, and T3 does: a sign-in action per provider and a connection
probe afterwards. This build's providers are the vendor's own CLIs, which sign
themselves in outside the app, so the page says that in a sentence instead of drawing a
key field with nothing behind it. The catalogue difference already recorded stands too:
T3 probes each CLI for its model list, this layer serves the contract constants.
## Run 53 (Dec 21, morning): the paperclip, and where an attachment can come from

Attachments could only arrive by dropping a file on the window, which needs a file
manager open beside the app and cannot be done at all on a machine where the user has
no way to drag. T3 puts a paperclip in the composer footer; this build left that slot
empty on purpose, with a note saying the glyph returns when there is an upload path.

The paperclip is there now, and it opens the thread's own workspace - the same listing
the Files tab and the `@` menu read - because this build has no native file dialog.
Picking a file fetches its text through the Files route and stages it through the same
limit checks a drop goes through: one helper, `stage_composer_attachment`, so the two
paths cannot drift apart.

Driven (runs 438 and 439): clicking the paperclip opens the picker with the thread
workspace's `README.md`, and picking it puts `README.md · 88 B ×` above the composer
with its remove control.

One defect on the way, worth keeping: the first build's picker closed on the same frame
it opened, because the click that opened it was also read as a click outside it. The
picker now ignores outside clicks on the frame it opens (`composer_attach_armed`).

The whole path is proven, not just the chip: after picking README.md, typing a prompt
and pressing send, the thread's own snapshot carries the prompt `Summarise` and two
`attached text file` markers with the file's name (run 441). So the picker stages
through the same multipart form the browser composer posts.

Still open in this unit: images. The server refuses them outright
(`attachments.rs` `SUPPORTS_IMAGE_ATTACHMENTS = false`) and says why, so nothing is
silently dropped - but it is not a flag to flip. Everything downstream is text:
`TextAttachment` holds a UTF-8 body, `into_prompt` renders `--- attached text file ---`
blocks into the prompt string, and the provider receives that string. Images need a
binary attachment type carried separately to the provider (a base64 image part or a
file the CLI can open), storage for the bytes, and a decision about what a model that
cannot see images should do with one. That is a lib-side change with its own run, and
the fake agent cannot prove it end to end.
## Run 52 (Dec 21, morning): all five families, both appearances

The Theme row was one palette in two modes. T3 ships five built-in families - T3 Chat,
Grove, Ocean, Ember, Iris - each with a light and a dark variant, and all ten are now
in the build, generated from `packages/shared/src/themePalettes.ts` rather than typed
by hand: the same eighteen roles the palette uses, read out of each family's `colors`
block and its `variants.dark` block, converted from OKLCH to sRGB.

`t3_theme::palette()` picks family and mode from two atomics, so every one of the
existing `palette()` call sites follows without a change. Appearance gained a **Theme
family** row above the Theme row, with T3's five labels; the choice is stored in the
settings file next to the mode.

Driven: Ocean light (run 426), Ember light (run 427) and Ember dark (run 435), each
repainting the whole window and each leaving `"theme_family": "…"` with the matching
mode in the settings file. The contrast row keeps working on every family, since it
still applies on top of whichever base palette is selected.

One thing the driving cost, worth keeping: I could not hit the Theme row's buttons by
measuring the capture, and three runs of clicks at the coordinates the frame suggested
did nothing. Printing the widget's own rect under `WB_THEME_DEBUG=1` showed it at
y 681-709 when the frame put it at 652 - the capture is scaled, and after a new row is
inserted above, the scaled measurement drifts further than the button is tall. Ask the
widget where it is instead of measuring a picture of it.

Not built: a custom theme (T3 lets a user define their own palette), and the family
picker's per-family swatch preview.
## Run 51 (Dec 21, morning): System mode, and it follows the desktop while it runs

The Theme row's third option is System, and it means it: the app asks the desktop what
it is set to, and keeps asking, so changing the desktop's appearance repaints the open
window without a relaunch.

Where the answer comes from, in order: `WORKBENCH_SYSTEM_THEME` (a literal `dark` or
`light`), then `WORKBENCH_SYSTEM_THEME_FILE` (a file holding one of those words), then
the freedesktop colour-scheme through `gsettings get org.gnome.desktop.interface
color-scheme`, then whether `gtk-theme` is a dark theme, and light if none of them
answers. The two environment hooks exist because the software-rendered build has no
windowing toolkit handing it a theme, and because the capture box reports `default`.

The poll is every five seconds, not every frame: reading the preference spawns
`gsettings`, and an idle window should not spawn a process sixty times a second. The
window asks for a repaint at the same interval so the check actually happens when
nothing else is going on.

Driven (runs 424 and 425): with System selected and the preference reporting dark the
app opens dark; the preference was then flipped to light from outside the app mid-run,
and a later capture of the same session shows the whole window light with System still
selected - no click, no relaunch. `WB_THEME_DEBUG=1` prints `theme: system reports
dark=…` on each re-read, which is how that was checked rather than assumed, and the
capture harness now passes those lines through with the stream log.

Not built: the other four families (grove, ocean, ember, iris). T3 has five; this build
has one in three modes.
## Run 50 (Dec 21, morning): dark mode, from T3's own palette

Appearance said "Light. The dark theme is not built in this version." It now has a
**Theme** row with Light and Dark, and Dark is T3's own dark palette, not a hand-picked
one: `packages/shared/src/themePalettes.ts` in the upstream checkout carries
`variants.dark` for the `t3-chat` family as 61 OKLCH roles, and `t3_theme::DARK` is the
same eleven roles the light palette was measured from - canvas, sidebar, surfaceRaised,
messageSurface, surface, border, text, textMuted, accent, accentForeground, and the
hover/pressed/active controls - converted to sRGB. The conversion is in the run notes;
the values are T3's.

Driven (run 416): clicking Dark repaints the whole app - page, sidebar, project cards,
transcript, user bubbles, composer, tab row - and switching back to Light restores it.
The mode is stored in the settings file and applied before anything draws.

Three things had to follow the palette, and did:

- The sidebar's selected row and the project cards were painted `Color32::WHITE`
  literally, so dark mode showed white cards with white text (run 415). They now use
  `row_active`, `row_active_ring` and `card`.
- The accent button's hover fill and egui's widget hover/pressed fills were light
  literals; they are palette fields now (`accent_hover`, `hover`, `active`).
- `palette()`'s contrast maths was anchored to `LIGHT`; it now takes the base from
  whichever mode is active, so the Contrast row still works in dark.

Markdown table ink follows `palette().text` rather than a light-only constant (the two
are the same value in light: 0x18181b).

The tab strip followed too: its selected pill was a literal 232,231,230 and a grey
hover, and the page fill and disabled send button had their own light literals. They are
`tab_active`, `tab_active_hover`, `page` and `chip` now, so nothing on the thread screen
stays light in dark mode (run 417).

The mode is written to `desktop-settings.json`; a run that clicked Dark left
`"theme_mode": "dark"` there, which is the persistence check the capture harness cannot
show on its own (each run gets a fresh data directory).

Not built, and named: the other four families (grove, ocean, ember, iris) and a System
mode that follows the OS. T3 has both; this build has one family in two appearances.
## Run 49 (Dec 21, morning): the type scale is named, and it proves itself a no-op

Every text size in the desktop was a literal at its call site - 175 `.size(...)`
calls, 154 of them numbers, spread over eight distinct values (12.0 x55, 13.0 x29,
12.5 x29, 11.5 x20, 11.0 x11, 14.0 x8, 15.0 and 10.0 once each). That is why a
type-size control could not be honest: a setting would have had nothing to move.

`t3_theme::type_scale` now names the eight sizes - MICRO, CAPTION, LABEL, SMALL,
META, BODY, LEAD, TITLE - and all 154 literals point at those names. Colours went
through the same indirection earlier (`palette()` at 65 sites), which is what made
contrast and glass possible; type now matches it.

The change is provably invisible: the Appearance page was captured before and after
(runs 411 and 412) and the two frames are byte-identical, sha256 `2e027cbf...`. Same
pixels, one table instead of 154 numbers.

What this unlocks, and what is still to do: the type-size row on Appearance now has
a single place to multiply, so it is one visible change rather than 154 silent ones.
Not done yet - no setting reads the scale, and the sizes are still `const` rather
than runtime values, so the setting needs the table to become a function of the
stored preference before the control appears.
The setting that reads it is now there too: Appearance has a **Type size** row
(Small / Default / Large, 90/100/110 percent), the scale is held as an atomic
thousandths value in `t3_theme`, applied once per frame before anything draws, and
`bold()`/`medium()` scale with it so headings move too. Driven in run 414: clicking
Large grows every label, helper line and the sidebar text on the page.

Two things worth keeping from the wiring. The settings file is serde JSON read with
`unwrap_or_default()`, so adding a field would have made every existing settings file
fail to parse and silently reset - `load()` now fills fields this build added and reads
the rest back as written. And the row first landed in the wrong struct: `keybindings_*`
lives on the app struct, not on `DesktopSettings`, which is why the build caught it as
"no field on DesktopSettings" rather than as a typo.

## Run 48 (Dec 21, morning): the Keybindings page reads like a keybindings page

The page listed the server's table as raw ids in one flat column - `sidebar.toggle`,
`terminal.split` - which answers "what is bound" for someone who already knows the
app's internals and for nobody else.

It now renders the table the way T3 does: grouped (Navigation, Threads, Composer,
Terminal, Preview & diff, Appearance, Project scripts, Other), sorted by label within
each group, with a human label per command instead of its id, the chord in monospace,
and the when clause as a muted chip. A search field at the top filters on label or id;
typing `term` leaves the Terminal group alone (run 410).

Two honest details came out of it. Rows whose command this client does not act on now
say "not wired in this build" instead of looking like a binding that works - the list
of wired commands is one function, `shortcut_is_wired`, and it is the same set the
dispatcher runs. And the table legitimately serves the same command twice, once for
macOS and once for everything else (`Next terminal` is `Cmd+Shift+]` under `isMac` and
`Ctrl+Alt+]` under `!isMac`); the when chip is what tells them apart, which is why it
is shown even when it is short.

Still absent, and T3 has them: the per-row recorder, reset-to-default on an overridden
command, Default badges, and conflict flags over normalized chords. The overrides wire
is overrides-only, so a recorder needs the server side first.
## Run 47 (Dec 21, morning): the shortcuts come from the server's table

The desktop read no keybindings at all: every command in the app was a button or a
menu item, and the keys T3 binds to them did nothing. It now fetches the server's
`GET /api/v1/keybindings` table once it is connected and matches this frame's
key presses against it - key plus `modKey`, with shift and alt as the table spells
them - so the bindings are whatever the server says they are rather than a second
list compiled into the client.

Wired, and driven: `ctrl+b` hides and shows the sidebar, `ctrl+j` opens the Terminal
tab, `ctrl+d` opens the Diff tab. Runs 407 and 408 captured all three, plus the
workspace focus commands and history back/forward.

One thing the driving caught: `ctrl+d` did nothing on the first build. The table
binds `terminal.split` and `diff.toggle` to the same key, and the client took the
first row that matched - the terminal's - and ignored it, because a terminal split
is not a surface here. It now picks by context: the terminal's own commands win
while the terminal is showing, everything else wins elsewhere. That is T3's rule,
one level simpler.

Still ignored, because the surface they act on does not exist yet: the right panel
and preview toggles, dictation, terminal split, and terminal new/close. They stay
in the table and do nothing, which is the same as before this run, and they are
named here rather than half-wired.
## Run 46 (Dec 21, morning): the installer, and the archive a user would actually get

`packaging/package.sh` builds the release archive - `dist/gravel-<version>-<arch>-<os>.tar.gz`,
with `bin/gravel`, the desktop entry, the icon, `install.sh` and the README inside - and
`install.sh` now works from either an unpacked archive or the checkout, finding the binary,
the entry and the icon in whichever layout it is sitting in.

Driven the way a user would meet it: the archive was unpacked into an empty directory, its own
`install.sh` was run with a clean `HOME` and XDG directories, and it wrote the four paths and
the `mimeapps.list` section. The installed binary then opened its window, and
`gio open gravel://thread/1` - the browser's path through the desktop entry - forwarded to that
running instance: "Gravel is already running; opened thread 1 in it.", the window logged the
open and the raise, and exactly one instance was left running.

The archive is 12 MB for a 32 MB binary, packaged from the dev-fast build for this test; a
release build is the same script with `--bin target/release/gravel`, which is its default.
`dist/` is git-ignored: the archive is a build product, not a source file.

What this leaves in unit 9, stated plainly: Linux packaging and its installer are real and
driven; Windows and macOS packaging, their scheme registration, code signing, and an
auto-update path are not, and the update pill still only reads a release feed.
## Run 45 (Dec 21, morning): packaging, and the scheme a browser can actually reach

`packaging/` now carries what a desktop needs: `gravel.desktop` (with
`MimeType=x-scheme-handler/gravel;x-scheme-handler/t3code;`, `Exec=gravel %u`,
`StartupWMClass=workbench-desktop`), `install.sh`, and a README. The script installs the
binary into `~/.local/bin`, the entry into `~/.local/share/applications`, the icon into the
hicolor theme, and registers both schemes as the default handler - through `xdg-mime` when it
is there, and by writing the `[Default Applications]` section of `mimeapps.list` when it is
not, which is the same thing done by hand. Everything follows `XDG_DATA_HOME` and
`XDG_CONFIG_HOME`, so it can be installed into a prefix and tested without touching the real
session.

One real gap came out of the first attempt: `gio open gravel://thread/1` found the entry,
launched it, and the app refused the argument with "unexpected argument". A desktop hands a
link over as a positional `%u`, not as `--open`, so the CLI now takes the link positionally
too and treats it exactly like `--open`.

Driven end to end (run 45): the install wrote all four paths and the `mimeapps.list` section;
with one instance running from the default data directory, `gio open gravel://thread/1` - the
call a browser makes through the desktop's scheme handler - printed "Gravel is already
running; opened thread 1 in it.", exited, left exactly one instance running, and that
instance logged the message, opened thread 1 and raised itself.

Worth knowing: `gio mime x-scheme-handler/gravel` still answers "No default applications"
even though `gio open` resolves and launches correctly. The query reads the desktop database,
which `update-desktop-database` builds and this box does not have; the launch path reads
`mimeapps.list` directly. On a normal desktop the script's `update-desktop-database` call
covers it.

Not done, and honestly out of reach here: a distributable archive, Windows and macOS
packaging (the entry is Linux-only), code signing, and a macOS `CFBundleURLTypes` or Windows
registry equivalent of the scheme registration.
## Run 44 (Dec 21, morning): deep links, through the instance socket

`gravel --open gravel://thread/3` (also `t3code://thread/3`, a bare `thread/3`, and the
`WORKBENCH_OPEN` environment variable) opens that thread. With no instance running the app
starts on it; with one already running the link travels down the same `instance.sock` the
single-instance work introduced, and the open window switches thread and comes forward while
the second process prints which thread it opened and exits.

The protocol is one line of text on the socket - `raise` or `open <id>` - so the two
behaviours share one path. A link arriving while the app runs is applied on the next frame
through the same `select_thread` a sidebar click uses, so drafts, history and the workspace
tabs behave exactly as they do for a click.

Driven (run 44): a cold launch with `--open gravel://thread/3` logged `instance: opening
thread 3`; a second launch with `--open t3code://thread/1` printed "Gravel is already running;
opened thread 1 in it.", exited 0, and the running window logged the message, opened thread 1
and raised itself - the screenshot shows Thread #1 "Markdown parity" in the window that had
been on thread 3.

One bug worth keeping: the socket read used a zero-filled buffer as the whole message, so
`open 1` arrived as `open 1` followed by NULs. The id failed to parse while the raise still
happened, which looked like a link that half-worked. Only the bytes actually read are used now.

What is not done, and would be needed for real OS-level links: registering the URL scheme
with the desktop (a `.desktop` entry or Windows registry key) so a `gravel://` link in a
browser reaches the binary at all. The app side of the link is complete; the OS side belongs
with packaging.
## Run 43 (Dec 21, early): one instance per data directory

T3's shell is a single instance: a second launch brings the open window forward instead of
starting a second copy over the same data. This build opened a second full window, with its
own streams, over the same settings file.

The data directory now holds an `instance.sock` Unix socket. The first launch binds it and
listens; a later launch connects, writes `raise`, prints that Gravel is already running and
exits. The listening process turns the message into a focus request for its window. A stale
socket from a crash is removed before binding, a lost race between the connect and the bind
is retried as a connect, and a directory that cannot be claimed at all lets the app run
rather than refusing to start.

One bug on the way, worth keeping: the listener set the flag but nothing asked the window for
a frame, so on an idle window the request sat there indefinitely. The listener now keeps the
egui context and requests a repaint with the flag.

Driven: instance A opened and was the active window; minimising it moved focus away; a second
launch of the same data directory printed "Gravel is already running; asked the open window
to come forward", exited 0, added no window, and focus came back to A (run 43).

Unit 9 still has no packaging, installer or deep links, so the row stays partial.
## Run 42 (Dec 21, early): the window reopens at the size it was closed at

T3's desktop shell restores its window; this build opened at a fixed 1280x800 every launch,
whatever the screen and whatever the user had resized it to. That is a papercut every
session, so it came before the rest of unit 9.

`DesktopSettings` now carries `window_width`, `window_height` and `window_maximized`. The
window is built at the saved size (with the minimum enforced), the live size is written back
at most once a second when it changes, and a maximised window records that it was maximised
without overwriting the size it returns to.

Two things this needed, both worth keeping. `viewport().inner_rect` is always empty in this
software backend, so the size has to come from `screen_rect`, which does follow a resize
(1280x800 became 1000x700 in the log the moment xdotool resized the window). And a resize
does not necessarily ask for another frame, so the save would have waited for an unrelated
repaint; the app now asks for one while a change is pending.

Driven with two launches on the same data directory: the first opened at 1280x800, was
resized to 1000x700, and the settings file then held `window_width: 1000.0`,
`window_height: 700.0`; a second launch with nothing else running opened at 1000x700.

Unit 9 is still mostly absent - packaging, an installer, deep links and single-instance
behaviour are untouched, and the update pill still reads a release feed without installing
anything - so the row stays partial rather than real.
## Run 41 (Dec 21, early): the composer's `/` menu, and the placeholder is honest

The last of the three menus the placeholder promises. Typing `/` at the start of the prompt
lists the commands this build can actually carry out, and picking one does it: `/model` opens
the composer's own model picker, `/clear` empties the prompt. Only those two are listed,
because they are the only ones with something behind them here - T3 also lists provider slash
commands (this build's provider payload carries none) and `/side`, and neither has a surface,
so they are a named gap rather than rows that would do nothing.

Driven: `/` in thread 1 listed `/model` ("Choose the model this thread runs on.") and
`/clear` ("Clear the prompt.") (run406), and picking `/model` opened the Model window with
the provider, the model list, the effort row and Apply/Cancel, leaving the composer empty.

A `/` only counts at the start of the prompt, the way T3 treats a slash command: a `/` inside
a sentence is a path, not a command. The three menus share one rule for which is open - the
last marker typed wins - so `@`, `$` and `/` never stack.

With this, the composer's placeholder is honest: all three of `@ files`, `$ skills` and
`/ commands` open something real. The gaps that remain in each are named in HANDOVER and in
the unit table: `@` lists the working directory's root rather than searching the tree, and
`/` offers two commands where T3 offers more.

## Run 40 (Dec 21, early): the composer's `@` menu, on the thread's own files

The second of the placeholder's three menus. Typing `@` lists the thread's working
directory through the same route the Files tab reads (`GET /threads/{id}/files`, a listing
rather than a file), filtered by whatever follows the `@`, and picking one writes `@path`
into the prompt. The list is read once per thread and refreshed when the thread changes.

Driven: `@` in thread 1 listed `README.md`, the only file in that fixture's root, and
clicking it left `@README.md` in the composer (run404, run405).

Named gap: the list is the working directory's root, not a recursive search - T3 searches
the tree - and directories are not offered as a way to descend. Both are worth doing when
the menu earns more than its root listing; the route already takes a path, so descending is
a click handler away.

The `$` and `@` menus share one rule for when they are open, so only one is up at a time:
whichever marker was typed last wins.

## Run 39 (Dec 21, early): the composer's `$` menu, on the server's own skill list

The composer's placeholder has promised `@ files, $ skills, / commands` since the composer
was built, and none of the three opened anything - a hint advertising controls that were not
there. `$` now does: typing `$` in the composer lists the skills the server already serves
(`GET /api/v1/skills`), filtered by whatever is typed after the `$`, and picking one writes
`$name` into the prompt. The list is the server's, so it shows the real catalogue with each
skill's own description, and only the skills the server reports as enabled.

Two defects found while driving it, both worth keeping. The menu was first placed with
`Area::pivot`, which moves what is painted without moving where the rows are laid out, so the
first frame's rows were not where they looked; the top-left is computed from the row count
instead. And gating the menu on the editor having focus closed it on the very frame a click
arrived, because a click anywhere else clears focus first - the menu now stays up while the
pointer is over it, which is what made selection work at all.

Driven: `$` in thread 1's composer listed $create-statusline, $imagegen, $openai-docs,
$review-agent, $skill-creator and $skill-installer with their descriptions (run397), and
clicking $review-agent left `$review-agent` in the composer (run403).

Still open, named rather than faked: `@` files and `/` commands in that same hint have no menu
yet, so the placeholder is still ahead of two of its three promises.

## Run 38 (Dec 21, early): the terminal streams too

The terminal had the same arrangement as the transcript and the same gap. The server serves
`GET /api/v1/threads/{id}/terminal/events` (panels.rs:149, handler at :1803): a snapshot on
connect, then a chunk of raw output per write, with `cleared` and `reset` events asking for
a resync. The client polled `POST /threads/{id}/terminal` every two seconds and never opened
it.

It subscribes now. `SubscribeTerminal` reuses the reader's shape: chunks are buffered and cut
on the blank line that ends an event, `snapshot` is parsed into the same
`TerminalSnapshotData` the poll produced, `output` is fed straight into the terminal grid's
parser through a new `TerminalGrid::feed` (which also grows `seen`, so a later full-text sync
continues from the right place instead of starting over), and `cleared` or `reset` triggers
one resync fetch. The route carries `STREAM_REQUEST_TIMEOUT`, so the thirty second cut that
bit the transcript cannot happen here. Polling is the watchdog - twelve seconds of silence -
and the fallback, and leaving the Terminal tab bumps a generation counter that stops the
stream.

Driven (run394): a new terminal in thread 1, then
`for i in 1 2 3; do echo tick $i; sleep 1; done`. The frames show `tick 1` and `tick 2`
appearing while the shell is still running, and the stream log reports one `output` event per
write. Worth keeping: the terminal's panel is still a text view with a grid behind it, so a
command that clears the screen or moves the cursor is drawn by the grid, and the poll and the
stream feed that same grid.

## Run 37 (Dec 21, early): the transcript streams instead of polling

Correction to an earlier note in this file: the server has had a thread event stream all
along - `GET /api/v1/threads/{id}/events` (server.rs:382), SSE, subscribing to the app's
broadcast of thread ids, one `snapshot` event on connect and one per store mutation for that
thread, with keep-alive. Nothing on the server side needed writing. What was missing was the
client: it polled every 2 s while a thread ran and every 5 s idle, and never opened the
route.

The client opens it now. `Command::Subscribe` is handled before the one-message command
match, because it reports many times: `stream_thread_events` reads the SSE body a chunk at a
time, cuts it on the blank line that ends an event, and posts each snapshot through the same
`Msg::Snapshot` the polling fetch produced, so every consumer of a snapshot is unchanged.
Polling became the watchdog: while the stream is open the timer only fires after 12 s of
silence, a closed stream puts the row back on the poll interval and retries after 10 s, and a
generation counter stops the stream for a thread the user has left.

Driven: run390 delivered `messages=37` and `38` with `status=running` as the transcript
updated, then showed the first real defect - `operation timed out` at about thirty seconds,
because reqwest's client-wide 30 second timeout applies to the whole response body. A
per-request timeout replaces it on this route (six hours; the server's keep-alive is what
detects a dead connection). Run391 then ran 56 seconds with the stream open throughout: two
streamed snapshots and a single watchdog poll, and no closure.

Worth knowing for the next unit-6 piece: the same client-wide timeout would cut the
terminal's SSE stream too, if anything ever reads it; nothing does yet, the terminal still
polls.
## Run 36 (Dec 21, early): General's project order row, driven

General > Sidebar carries T3's Project order row (Manual / Created at / Last user
message) with T3's own sentence, and it moves the sidebar's project cards rather than
storing a value. Manual keeps the order the cards were dragged into; the two timestamp
orders sort the cards newest first with ties broken by name, which is how T3's
`sortProjectsByActivity` does it. `Last user message` reads each project's newest
non-archived thread and falls back to the project's own `updated_at` when it has none.

Driven on the fixture's three projects, whose manual order is proj, forge-fixture,
scratch-removal: Created at put scratch-removal on top and proj at the bottom (run386),
and Last user message put proj back on top because its thread was the most recently
active (run387). The cards reorder on the settings page and stay that way after leaving
it.

Two things worth keeping. `GET /api/v1/projects` has always carried `created_at` and
`updated_at`; the client's `Project` struct simply did not read them, so this row needed
no server change. And dragging a card while a timestamp order is in force switches the row
back to Manual and saves the new order - otherwise the sort would put the card straight
back and the drag would read as broken.

One defect fixed on the way, because it was the first thing visible on the page: the three
menu buttons (Time format, Project order, Navigation entries) drew the text chevron with
`\u{25be}`, and egui's bundled font has no glyph for it, so each showed a hollow box where
T3 draws a Lucide chevron-down. They now paint the chevron themselves - 8 px wide, 4 px
tall, 1.4 px stroke, in the muted ink - which reads like T3's stroke chevron and sits
inside the button border (run388; the Language combo beside them keeps egui's own filled
triangle, so the two shapes differ slightly and both are visible on the same page).

That triangle turned out to be a ComboBox, and a note further down the page already said
this build's ComboBox popups do not open on a click. The Language row is now a chevron
menu button too: the page has one chevron shape, and the language list opens - System
default, English, Deutsch, Espanol, Francais, Polski, Portugues (Brasil), Russkij,
Svenska (run389). Two honest caveats from that frame: several native language names draw
as boxes because the bundled font has no CJK or Devanagari glyphs, and the run's follow-up
click landed on the row below the menu, so no language was actually applied that run - the
save path (`apply_language`) is the same code the ComboBox used.

## Run 35 (Dec 20, late): General's time format row, driven

General > Display carries T3's Time format row under Language: a menu button reading
System default, with System default / 12-hour / 24-hour, and T3's own sentence
("System default follows your browser or OS clock preference."). The choice reaches the
message footer's stamp through the same `format_clock` the transcript already used for
`5:33 PM`.

Driven inside one session (run384): hovering the `second` bubble in Thread #1 shows
`yesterday at 8:28 AM`; picking 24-hour in General, coming back and hovering the same
bubble shows `yesterday at 08:28`. The value is saved to `desktop-settings.json` on the
click, like every other row on the page, so it survives a restart. The parity harness
gives each run a fresh HOME and XDG dirs, which is why a before-and-after like this has to
be captured in a single run - a setting read back in a later run would be the default
again and look broken.

Two things to know about the row. The button's glyph is the text chevron `▾`, and egui's
bundled font has no glyph for it, so it draws a small box where T3 draws a Lucide
chevron-down - the same box the Navigation entries button beside it draws. Cosmetic, and
worth a drawn icon the next time icons are touched. And the format only reaches the
transcript's footer stamp and day-aware dates; the Recent runs table keeps its fixed
`2026-12-19 08:45:36 UTC` form, which is a separate format in T3 too.

## Run 34 (Dec 20, late): glass opacity on the floating surfaces

Appearance has T3's glass opacity row: slider 40..100, default 80, T3's wording
("Higher values make menus, dialogs, and the composer more solid."). The value is
applied where the theme builds the window fill, so it reaches every floating
window this build draws - the run diff, Commands, Notifications, the model picker,
Remove project, Thread details - and leaves the page and the sidebar opaque, which
is what T3 does too.

Driven: the run diff window opened over the sidebar at 40 lets the sidebar rows
show through noticeably more than the same window at 80 (run378 against run379).
The difference is real but subtle, because the only floating surface in this build
that overlaps dense content is that window; T3's dialogs sit over the transcript,
where translucency is much easier to see. Worth knowing before calling the setting
finished: it is honest, but the surface it has to work on is thin.

Appearance now has nine of T3's eighteen controls, all driven: contrast, glass
opacity, panel animation duration, theme, chat width, sidebar row layout, effort
display, thread details, composer context strip. The other nine: HTML preview width
and render math need features, environment identification needs artwork, and the
rest are T3's typography and theme-picker rows.

## Run 33 (Dec 20, late): two Appearance rows that need a feature first

Checked both before building, and both fail the thin-surface test, so neither was
drawn:

**HTML preview width** ("Let HTML previews in a chat grow wider than its messages,
which stay centered"). T3 renders a fenced ```html block in a message as a preview
surface - `HtmlPreview` in apps/web/src/components/chat/ChatCanvas.tsx - inside a
sandboxed frame. This build has no HTML renderer at all: grep for html in the
desktop binary finds nothing that draws a page. A width setting would widen
nothing. The setting needs an HTML surface first, and that is a renderer or an
embedded webview, not a settings row.

**Render math** ("Typeset LaTeX math, such as $x^2$ or \[x^2\], in messages and
Markdown previews. The composer keeps TeX source editable."). This build's
Markdown renders text only, and there is no TeX layout engine in the binary. A
setting that toggles nothing is the muted-glyph defect; the surface has to exist
first.

Both are named on row 15 as gaps, in the same class as provider credentials,
environment identification and the guest's proposed messages: real T3 features
whose setting cannot honestly exist before the thing it configures.

Appearance stands at eight driven controls out of eighteen; of the remaining ten,
these two need features, environment identification needs artwork this build does
not ship, and glass opacity is the next one that can be done as a row - it needs
alpha on the surfaces the composer and popups are painted from.

## Run 32 (Dec 20, night): panel animation duration, proved by a burst capture

Appearance has T3's panel animation row: a slider 0..400 ms in steps of 25, with a
"N ms" readout and T3's description ("Set how fast panels open and close.").
Default 0, which is T3's default. The value goes into egui's `style.animation_time`
every frame, and the thread menu's fade is computed from it, so the setting changes
how fast a panel opens rather than storing a number.

Two things had to be learned to prove it. egui's own menus do not animate at all,
and `ctx.animate_bool_with_time` initialises to its target, so it never showed a
ramp: the fade is computed from `ctx.input(|i| i.time)` against the moment the menu
opened, and repaints are requested while it runs. A probe that forced
`ui.multiply_opacity(0.35)` showed the opacity path does reach the menu, which is
what ruled the widget out and pointed at the animation value.

Proof, with the harness's `burst:x,y` step (click, then three shots 0 ms, 120 ms
and 200 ms apart):

- at 225 ms the three frames are all different - no menu, a partly faded menu, then
  the full menu (run375: a 23e9be, b c08c22, c fed605)
- at 0 ms the last two frames are byte-identical, because the menu is simply there
  (run376: b and c both fed605)

Comparing hashes is the cheap version of the two-screenshot idea; it needs no image
diffing and the answer is binary.

Appearance now has eight of T3's eighteen controls driven:
contrast, panel animation duration, theme, chat width, sidebar row layout, effort
display, thread details, composer context strip.

## Run 31 (Dec 20, night): contrast moves the palette itself

Appearance opens with T3's first row: a Contrast slider, 0..100, neutral at 50,
with T3's description ("Adjust the contrast of colors and borders across the
interface."). It is not a stored flag: `t3_theme::palette()` builds the light
palette from the current contrast, deepening ink and hairlines above neutral and
fading them below, so borders and muted text change across every screen at once.
Every `t3_theme::LIGHT` in the desktop binary now reads `t3_theme::palette()`
(62 sites), and the saved value is pushed into the palette before the first frame
so a restored slider position is honoured without being touched.

Driven: the slider takes a value (80 after a click at the track's right end) and
the thread page's hairlines and muted ink are visibly darker than the same page at
50 (run360 at 50, run361 step 4 at 80, step 6 back on the thread).

Still open in Appearance: glass opacity, HTML preview width, render math, panel
animation duration, environment identification. Glass opacity needs alpha on the
surfaces the composer and popups are painted from, which is a real change to the
palette rather than a slider over an existing value, so it is its own run.
Environment identification is about Dev/Nightly artwork in the sidebar header, and
this build ships no such artwork: T3's modes are artwork / nightly-artwork /
dev-artwork / pill / none, and four of those five would draw nothing here. Named
as a gap rather than faked with a pill.

The binary is a three minute build even when `src/t3_theme.rs` changes - the theme
is a module of the bin crate, not of the workbench library - so contrast and glass
opacity did not need batching after all.

## Run 30 (Dec 20, night): composer context strip

Appearance gained T3's `persistComposerContextStrip` row, in T3's own Advanced
section, with T3's wording: "Keep composer context visible in active threads" and
"Keep branch and worktree controls below the composer after a thread starts." Off
by default, which is T3's default.

Its effect is on the thread page, not in Settings: with it on, a thread that has at
least one run carries a muted line under the composer - "Worktree: master .
/tmp/forge-fixture" for the fixture's thread - so the place a prompt will run is
visible where the prompt is written. A thread with no runs draws nothing.

Driven in one process: on, the strip appears under the composer (run356); toggled
off again, the composer has nothing beneath it (run358 step 10). Note that each
harness run starts from a fresh data dir, so a setting has to be turned on and
then off inside a single run for both states to be captured - run357 tried to
uncheck a value that had never been set in that process.

Appearance now carries six of T3's eighteen controls: theme, chat width, sidebar
row layout, effort display, thread details, composer context strip.

## Run 29 (Dec 20, late): the Navigation entries row, and a coordinate trap worth remembering

General gained T3's Navigation entries row: the section heading, the label, a
button reading "3 of 3 on", T3's description ("Choose which links appear in the
sidebar. Settings always stays visible. Saved on this device.") and a "Show all"
reset once anything is hidden. The footer honours `hidden_nav_entries`, so this
row was the last piece of the feature.

Driven: the menu opens with Pull requests, Issues and Usage checked; unchecking
Usage and leaving Settings removes its glyph from the footer's third slot, which
is empty afterwards (run351 opened the menu, run352 shows the footer with two
entry glyphs and the gear).

The trap that cost an hour: the harness clicks in window pixels, but the frames
read back are 1337x859 for a 1400x900 window, so a coordinate read off a frame
lands about 4.7% short. Wide targets absorb that - the 186 px settings rows and
the thread rows always took the click - while a checkbox box, a dropdown button
and a combo arrow do not. Runs 341-349 concluded that General's widgets were
inert and that a regression had landed since the morning's confirmations drive.
Neither was true: every one of those clicks was a few pixels off, and clicking
the same targets at frame x 1.047 works first time (run351 toggled the
notifications checkbox off and opened the menu). Convert a frame coordinate
before using it; do not conclude a widget is dead until the click is aimed
correctly.

`WB_NAVROW_DEBUG=1` still prints when the notifications checkbox changes and what
the nav menu's response reports each frame. The harness also gained `move:x,y` and
`drag:x1,y1,x2,y2` steps in these runs.

The fixture's chat width was left on Wide by run348.

## Run 28 (Dec 20, night): project cards reorder by dragging

T3 keeps the sidebar project order in its UI state store as `projectOrder`, a list
of project keys, and sets it by dragging a project row - it is not a settings
toggle there either, so it is not one here. The card head is a drag handle
(`Sense::click_and_drag`), the dragged card shows a grabbing cursor, and a drop over
another card moves the dragged project to that card's place. The order is saved in
the desktop settings as `project_order` and applied when the cards are built; a
project missing from the list sits after the ones that are, so a new project
appears at the bottom rather than vanishing.

Driven: dragging `scratch-removal` above `proj` put its card and its thread first,
then `proj` with Markdown parity, then the head-only `forge-fixture` card (run332).

The harness gained a `drag:x1,y1,x2,y2` step for this - press, eight interpolated
moves, release - so a future drag control can be driven instead of hand-checked.

Still absent on the sidebar: T3's navigation entry list.

## Run 27 (Dec 20, evening): the sidebar is a workspace, not a project viewer

The sidebar drew one white card around every project's threads and built its head
from `projects.first()`. A second project was invisible: its threads appeared as
loose rows under the first project's name. It now draws one card per project - the
head (avatar, name, age, the hover "+") and then that project's own threads - and
a thread whose project is no longer listed gets a headless card of its own instead
of disappearing. The add-project form still opens inside the first card, the
empty-search label and the Settled shelf are drawn once, by the last card, and the
click is collected across all cards before the thread opens.

Driven with three projects in the fixture: `proj` with Markdown parity,
`forge-fixture` as a head-only card, `scratch-removal` with Removal scratch.
Clicking the row inside the third card opened Thread #4 (run330, run331).

Still open on the sidebar: ordering is server order with no setting behind it, and
T3's navigation entry list is absent.

## Run 26 (Dec 20): the header says only what the setting allows

Appearance gained T3's Thread details items: Project, Provider and model, and
Read-only or writable. Unchecking one removes that fact from the line under a
thread's title - with Provider and model off the header read `Thread #1 completed
Project: proj Read-only`, where the same thread had carried `Provider: codex
(gpt-5.6-terra)` (run321 against run313). The thread's own status and id stay,
because they are the row's identity rather than one of its details.

Appearance now carries five of T3's eighteen controls: theme, chat width, sidebar
row layout, effort display, thread details. The rest still have no setting or
surface behind them, and the sidebar's navigation entries and project ordering
need sidebar work (multiple project cards, a configurable entry list) before
either can be a setting at all.

## Run 25 (Dec 20): effort on the chip, label or bars

Appearance gained T3's Effort display control. It changes what the composer chip
says about the thread's own `model#effort`: with Label the chip reads `· medium`
after the model name (run313); with Bars the same chip draws three small bars with
the first two filled for medium (run312). A thread without an effort shows neither,
because the value comes from the thread rather than from a default.

T3's sidebar navigation entries and project ordering were checked against this
build and deliberately not drawn: the sidebar renders a single project card and
has no configurable entry list, so neither setting has anything to change yet.
That is a gap in the sidebar, not in Settings.

Appearance now carries four of T3's eighteen controls: theme, chat width, sidebar
row layout, effort display.

## Run 24 (Dec 20): a settings control whose effect is the sidebar itself

Appearance gained T3's Sidebar row layout control - Comfortable or Compact - and
Compact does what it says to the sidebar: the environment line and the cloud mark
go, and each thread row tightens from 40 px to 28 (driven in run301 against the
same sidebar at Comfortable in run300). It is stored on the desktop settings, so
it survives a restart like the chat width beside it.

That makes three of T3's eighteen Appearance controls real here (theme, chat
width, sidebar row layout). The other fifteen - contrast, glass opacity, diff
colour scheme, HTML preview width, thread detail items, effort display, math
rendering, panel animations, environment identification, four font families with
their smoothing, word wrap - have no setting or surface behind them yet and are
not drawn.

## Run 23 (Dec 20): what T3's settings have that this build does not

The per-page pass produced two things: General's Confirmations section (built and
driven) and this inventory, which is worth as much - the pages T3 has and this
build does not are now written into row 15 instead of being discovered later:
Snooze, Usage limits, Auto-settle, Text generation, Updates, Background activity,
About, Legal, Diffs, Pull requests, New projects, plus the storage and
project-defaults pages. T3's Appearance alone carries eighteen controls where
this build carries two.

None of them can be backed yet - the setting has no server field, or the surface
it describes does not exist - so none is drawn. That is the rule the pass settled
on: every control drawn acts on something real, and what could not be built is
named in a sentence (dark mode, guest message approval, provider credentials).

## Run 22 (Dec 20): the settings pass starts at General, and confirms before it archives

General gained T3's Confirmations section between Notifications and Display, with
T3's two rows and T3's own descriptions. They are not stored flags: with Archive
confirmation on, the thread menu's archive button becomes `Confirm archive` on
the first click and only the second click archives - driven in run291, and the
thread's own `archived` came back true afterwards. The unpin row shares that code
path; only the archive half was driven.

What T3 has on these two pages and this build does not, recorded instead of
drawn as dead rows: General's Sidebar section (project grouping, sidebar
navigation) and its per-event notification rows; on Chat, the Composer, Side
threads, Activity and Screen reader sections. None of them has a setting or a
behaviour behind it here yet, so none of them is drawn.

## Run 21 (Dec 20): queue or steer, proven by what the server does with the send

Settings > Chat carries T3's Follow-ups section - Queue or Steer, T3's own
description, default Steer - and the choice now reaches the server: a send that
arrives while the agent is running either queues behind the run or cancels it and
starts the new prompt.

Driven both ways on the same thread, differing only by that control:

- Steer: sending during run 48 cancelled it and started the next one; the same
  again cancelled run 49 (runs 280-282).
- Queue: two sends during run 51 both sat in the queue, run untouched (run285).

Getting there needed two fixes, both real:

- The client decided "is this thread running" from the polled snapshot, which
  lags the send it just made, so a steer sent moments after a prompt was queued
  instead. It now keeps a local "just sent to this thread" mark, cleared only by
  a snapshot that reports a finished run - clearing on an idle poll would have
  the same bug back.
- The fake agent's run lasted 4.5 seconds, shorter than the capture harness needs
  to type and click two sends, so the difference could not be observed at all.
  `WORKBENCH_FAKE_AGENT_PAUSE_MS` (fixture-only, behind the same
  `WORKBENCH_FAKE_AGENT=1` gate) stretches it; the drive used 15000.

Still open in the composer, named in the row: T3's modifier flip (the opposite
modifier does the other thing for one message) is not wired, attachments arrive
by dropping a file because this build has no native file dialog, and images are
not staged because the server refuses them.

## Run 20 (Dec 20): composer attachments, and why there is no paperclip

A file dropped on the window becomes a composer chip with its own remove control,
and sending posts the multipart form the browser composer uses - `POST
/thread/{id}/send` with a `prompt` field and one part per file - rather than the
JSON route, which takes text only. Proven at the server, not at the chip: after
the send, the thread's own snapshot read `Summarise_this_file` followed by
`--- attached text file 1 of 1: drop-probe.txt ---`, the file's two lines, and
the closing marker.

The body is written by hand because reqwest is built without its `multipart`
feature and turning it on would rebuild the shared lib for one request shape; a
few hundred bytes of boundary string is cheaper than that.

Limits are the server's, checked before the request so nothing is sent to be
rejected: 10 files, 32 KiB each, 48 KiB in total, UTF-8 text only. Images are
refused by the server itself (`SUPPORTS_IMAGE_ATTACHMENTS = false`), so a PNG is
rejected with a sentence rather than silently dropped.

No paperclip, deliberately. This build has no native file dialog, and a
paperclip that cannot open one is the muted-glyph defect again. Attachments
arrive by dropping a file on the window, which is also how T3 takes them; the
glyph comes back the day a picker exists.

For driving only: `GRAVEL_DROP_TEST=<path>` stages one file through the same path
a drop takes, because the capture harness cannot simulate a window-manager drop.
It is inert unless set.

## Run 19 (Dec 20): guest links end to end, and the switch that turns them on

Unit 18 closes on a guest flow driven through the app rather than around it.
Settings > Labs carries T3's own Guest links row over the `guestSharingEnabled`
setting the server already gated every guest route on; the thread menu's Share
with a guest mints the share over a new HTTP route (the websocket-only
`guestShare.create` was unreachable for this client) and draws the link with a
Copy control; the guest side then redeems that exact link - invite form, 303
with the per-share cookie, and a guest view showing the thread title, the guest's
name and its message box.

What a guest cannot do yet: hand work to the owner. T3 lists a guest's proposed
messages in the thread with Send and Dismiss, and this build has no surface for
them, so a guest can watch and submit while the owner cannot act on it. That is
thread-view work, named in FUNCTIONAL-UNITS row 18 so it is not read as done.

Server additions this run, both type-checked before commit: `POST
/api/v1/threads/{id}/guest-share` (the HTTP twin of the websocket method, same
`guestSharingEnabled` gate, credential in the link once because only its hash is
stored) and `GET`/`POST /api/v1/settings` (the merged settings, and a one-pair
write so a toggle never has to hold the whole blob).

## Run 18 (Dec 20): Connect is a page now, and what it says about streaming

Settings > Connect draws what T3 Connect can actually see of this environment,
from the server's own answers rather than from a client-side guess. Driven:
`Check reachability` posts to `/api/connect/reachability` and the page shows the
reply - `unreachable - checked 2026-12-20T06:23:26Z`, cause `not_linked`, the
"No hosted account is configured on this host" hint and its fix line. The two
preferences are wired to `POST /api/connect/preferences`; clicking Publish agent
activity turned `publishAgentActivity` true in the server's link-state, and the
checkbox reads back checked from the server on the next load, so it cannot show
a state the server does not hold.

The page does not offer a Link button. This host has no hosted account to link
to, and a button that cannot work is the same defect as a muted glyph: the page
says linking is unavailable here, and why.

Streaming, named honestly: the client runs no websocket and no event stream. It
polls the thread snapshot, so the page reports that - connected to the origin,
seconds since the last snapshot - and says T3 runs threads on a live stream while
this build does not. The server has no thread event stream route either (only
`/api/auth/websocket-ticket` and the preview stream), so unit 6 stays `partial`:
Connect state is surfaced, the streaming half is not built.

## Run 17 (Dec 20): the Appearance page, and a settings page you can leave

Settings gained T3's Appearance page (`AppearanceSettingsPanel.tsx`) with the two
controls this build can honestly carry: Theme, which says what is true rather
than offering a dark mode that does not exist ("Light. The dark theme is not
built in this version."), and Chat width, Comfortable or Wide, which sets the
transcript lane. It is stored as `chat_width` on `DesktopSettings` next to the
notification and draft flags, so it survives a restart like the rest.

Both lanes were measured rather than assumed, because a chip that lights up is
not a layout that moves. At a 1400 px window, Comfortable holds the transcript
at T3's 733 px lane (message card x 607-1196, scroll content 932 px); clicking
Wide moves the highlight, saves the value, and the lane opens to 980 px (card x
534-1318, content 1054 px). The earlier attempt looked like it did nothing
because the 733 px lane already fits inside the panel at 1100 px - there was no
room for the change to show.

Two navigation bugs found by driving it, both fixed:

- Picking a thread in the sidebar from any full page (Settings, Usage, Issues,
  Pulls, Archive) changed the selection but left the page open, so the app
  looked stuck on Settings. `select_thread` now returns to the thread first.
- The Settings page was the only full page without the back arrow the others
  carry. It has one now, at the same place.

Settings now draws nine pages in T3's own nav order. Unit 15 stays `partial`: the
per-page pass against T3 is still owed, and dark mode is still absent.

## Run 16 (Dec 20): source control becomes a unit, and the build trap that cost a night

Unit 11 is closed in `scripts/parity/FUNCTIONAL-UNITS.md` at `real`, driven in
the app rather than by curl: stage, commit, push, unstage, list branches and
switch branch were each clicked and each left its evidence in the fixture repo
`/tmp/forge-fixture` (`M  README.md` -> ` M`, `1f7b9e6` on the bare remote at
`/tmp/fixture-remote.git`, `## parity-probe` after the switch).

What that batch added, all behind one lib rebuild:

- `Unstage path` next to `Stage path`, backed by `src/workspace.rs::unstage`
  (`git restore --staged`) and `GitOperation::Unstage` in `src/panels.rs`.
- A `Branch` row with `Switch branch` and `List branches`, backed by
  `src/workspace.rs::switch_branch` / `branches` and
  `GitOperation::Switch` / `GitOperation::Branches`.
- `send_upstream_request` and `pull_requests_diff` for the PR diff surface, and
  `ui_diff_block` to draw a multi-file patch.

Build lesson, written down because it cost a whole run: one target directory per
feature set (`CARGO_TARGET_DIR=target-server` for the server-only half), never
`SIGSTOP` a build to serialise two of them (a stopped cargo keeps the lock, so
the other one just waits and looks slow), and never kill-and-restart (the orphan
`rustc` keeps competing for the same cores). `CARGO_BUILD_JOBS=2` on this box.

Fixture rule that keeps fake data out of product code: the forge answers come
from `/tmp/fakebin/gh` on `PATH` plus `WORKBENCH_FAKE_AGENT=1`, never from a
branch inside the workbench. A canned PR patch was committed (`002d781`) and
reverted for exactly that reason.

Second batch in the same night, one lib build for two units:

- **Unit 14, project removal.** T3's Projects > Danger row, its description
  word for word, and its confirm message built from T3's own `planProjectRemoval`
  (`Remove project "<name>" and delete its N threads?`, `Path: ...`, the
  provider-sessions line, `This action cannot be undone.`). The button only
  opens the confirm; the delete is `DELETE /api/v1/projects/{id}` ->
  `store.delete_project_forced`, which is T3's `project.delete` with
  `force: true`, so the entry and its threads go and the files on disk stay.
  Driven in run160: project 3 and thread 4 disappeared from both the API and
  the app, and the selection fell back to a surviving thread.
- **Settings nav groups.** The desktop nav now uses T3's own five groups and
  order (`settingsSearch.ts` `ALL_SETTINGS_NAV_GROUPS`): Preferences and More
  hide their headings and are set apart by space alone, Code shows its heading,
  and a group with no page in this build draws nothing rather than an empty
  heading. Diagnostics sits in More because T3's nav highlights Maintenance
  when you are on `/settings/diagnostics`.

Scheduled tasks (unit 17) closed later the same night. The lesson worth keeping:
`scheduled_dispatches` cannot serve as a run history, because the row cascades
away with the queued prompt the moment it is consumed - a schedule with one run
still reported that it had never run. Runs now go into their own `schedule_runs`
table at dispatch time, written inside the same transaction, and
`GET /api/v1/schedules/{id}/runs` reads it back. Create and pause came from the
page itself (thread + interval + prompt, then `Pause`), and a one-off correctly
ends up paused with its `Pause` control gone.

Still open on Settings (unit 15): the per-page pass T3 does over General, Chat,
Diffs, Keybindings and Diagnostics is not done, and the Appearance page (added in
run 17) covers only theme and chat width of what T3's page carries.

Open next: scheduled tasks and devices panels.


## Run 10 (Dec 13): the table column rule lands, and the outer border goes

Binary `d7432ffd2811`, `/tmp/cap/bin.sha` written after `Finished`, zero
RECT-INVARIANT-FAIL on all three widths.

**The table is now laid out the way the browser lays it out.** One build
carried the column rule and the border fix. The rule is Main's, and it is what
the CSS in `index.css:2460-2501` actually does: every column gets its natural
(single-line) width, every column has a longest-word floor, and when the
natural sum exceeds the lane the deficit is distributed in proportion to
`natural - floor` and clamped at the floor. Implementation notes that cost the
previous attempt:

- The width is enforced by `allocate_exact_size` per cell and the galley is
  painted by hand. Nothing goes through `Grid`, and there is no `Frame` inside
  the table at all, so neither `set_max_width` nor `max_col_width` is in the
  path any more.
- Padding is T3's, not symmetric: 0.45rem block (0.55rem on `thead`), 0.75rem
  inline, and the first cell's inline-start and the last cell's inline-end
  padding dropped.
- The floor breaks at whitespace **and after hyphens**, the way CSS does, so
  `ansh-a1-homelab-staging` has a floor of `homelab-`, not of the whole host
  name. egui only breaks at whitespace, so a cell whose longest word does not
  fit its column gets `wrap.break_anywhere = true`; without it the word bled
  into the next cell (the old 110 px box drew `ansh-a1-homelab` as one run).
- `WB_TABLE_COL_DEBUG=1` prints the lane, the table width, and the natural,
  floor and final width vectors next to every cell rect, so a capture can be
  checked against the arithmetic instead of trusted.

At 1100x780 the computed vector is `[94.9, 79.5, 69.1, 67.4, 76.1, 76.1,
63.8, 97.3]`, table 624 px in a 561 px lane, so the table is wider than the
lane and clips exactly as T3's does. T3's own column widths off
`t3w8-1100x780` (cell text starts 470/579/660/729/796/870/943/1006) are
`[97, 81, 69, 67, 74, 73, 63, ...]`: every column within 3 px, every text start
within 5 px (ours 471/579/658/727/795/871/946/1011).

**The outer border is gone.** The table's `egui::Frame` had a
`t3_theme::hairline` stroke and a corner radius of 8, which drew a rounded
rectangle around the table that T3 does not have. With the rewrite the table
has no frame at all: only the row bottom hairlines, and none under the last
row. The stray vertical rule down the table's left edge in the old frames was
that stroke.

**Block spacing, re-measured on the clean frame** (card bottom to the next
message's first body ink, body ink to heading ink, heading ink to first
bullet):

| | T3 `t3w8-1100x780` | ours before | ours now |
| --- | --- | --- | --- |
| card bottom -> body ink | 52 | 48 | 52 |
| body ink -> heading ink | 42 | 43 | 43 |
| heading ink -> first bullet | 32 | 31 | 31 |

The message gap went 16 -> 20 for the first row. The other two are 1 px out in
opposite directions, which is the recorded sub-2px class; left alone.

**The fade now washes.** With the columns wrapping, the cut lands mid-row: the
last body line sits at rel 168..172 of the card and the clip at 176, so the
28 px mask ramp has ink to wash. T3's equivalent band is rel 167..177.

**Three widths, and a reference problem.** Card frames measured on the same
fixture (bubble colour, mid-row run):

| window | ours | T3 frame |
| --- | --- | --- |
| 980x720 | 383..971 x 115..290, 589 x 176 | 430..931 x 138..297, 502 x 160 |
| 1100x780 | 457..1045 x 100..329, 589 x 230 | 457..1045 x 76..305, 589 x 230 |
| 1440x900 | 457..1045 x 100..329, 589 x 230 | 527..1115 x 138..297, 589 x 160 |

**`t3w8-980x720` and `t3w8-1440x900` cannot serve as matched evidence.** The
980 frame still carries the "Codex is not signed in" toast across the top of
the card (the card-coloured trap again), which is what makes its card read
502 x 160, and the 1440 frame reads 589 x 160 for the same reason: it is not
the same card state as `t3w8-1100x780`, which is the only one that matches the
source-derived 12 + 176 + 42 = 230. Those two need re-capturing with the toast
dismissed before the three-width row can close.

**Also open, found here:** our card sits 24 px lower than T3's at 1100 (ours
100..329, T3 76..305) with the same size, so the difference is the transcript's
top inset, not the card. And at 1440 our column does not move (card 457..1045)
while T3's frame puts it at 527..1115 - unverified as real until that frame is
re-captured, since it is the contaminated one.

## Run 10b (Dec 13): the footer timestamp is day-aware, from T3's source

Binary `2f06fc47c5c7`, `/tmp/cap/bin.sha` written after `Finished`, zero
RECT-INVARIANT-FAIL.

**The rule, read not guessed.** `apps/web/src/timestampFormat.ts:271-291`
(`formatDayAwareTimestamp`): the bare time when `dayDiff <= 0` (today, and
anything not in the past); `yesterday at 5:33 PM` when `dayDiff === 1`; for
anything older the numeric date plus the time, with the year only when it
differs from today's (`numericDateOptions` / `numericDateWithYearOptions` at
`:222-226`, so `12/11 5:33 PM` and `12/11/2025 5:33 PM`). Implemented in
`format_clock`, with `civil_from_days` (Hinnant) so no calendar crate is
needed; the day arithmetic is on epoch days, the same clock the bare time
already used.

**Verified in one frame, both branches** (`t9` vs `t3w8-1100x780`): the user
card's footer reads `yesterday at 5:33 PM` with its word runs at
863..918 / 923..932 / 938..961 / 967..982 against T3's
864..917 / 922..931 / 937..960 / 967..982, and the assistant footer stays the
bare time (ours 379..397 + 402..419, T3's 379..425).

**Fixture note for the next run:** the pair only shows both branches because
the seeded assistant message was re-stamped to "now" (`messages.id = 2`) to
match T3's own fixture, whose assistant reply is from today while its user
message is from yesterday. A capture taken on a later day will read
`yesterday at ...` in both footers again; re-stamp that row before pairing.

## Run 10c (Dec 13): the clock is host-local, and what that answered

Binary `9cc78ceb0bcd`, `/tmp/cap/bin.sha` written after `Finished`, zero
RECT-INVARIANT-FAIL.

Main spotted the assistant footer reading `1:16 AM` for a message stamped at
06:47 IST and asked which side was wrong. Answer: neither the fixture nor the
store. `messages.created_at` holds epoch seconds, which carry no zone, and the
re-stamp wrote a correct epoch. The display was UTC because `format_clock` took
`ts.rem_euclid(86_400)`, which is UTC time-of-day, while T3 formats through
`Intl.DateTimeFormat` with no `timeZone` override
(`apps/web/src/timestampFormat.ts:236-269`), i.e. the host's zone. This VM runs
`Etc/UTC`, so the two agreed here and the pair matched - but on Ansh's IST
machine the old code would have been 5.5 hours off, which is a functional bug,
not a fixture one.

Fixed: `format_clock` now takes the wall clock and the calendar day from
`libc::localtime_r` (`local_parts`), with `days_from_civil` for the day index,
so the day-aware rule and the time come from the same zone. On this host the
output is byte-identical to before (`t10`: user footer still
863..918 / 923..932 / 938..961 / 967..982, assistant still the bare time at
379..397 + 402..419), so the matched pair stands; the change is what makes it
right on a non-UTC machine.

**Owed, and first next run:** seed the fixture's stamps relative to now instead
of hardcoding them - user message at yesterday 17:33 local, assistant reply at
now - so no capture needs a manual `update messages set created_at`. Our side is
the server's `messages` table (the row ids 1 and 2 in `/tmp/popdata`), T3's side
is `/tmp/t3ref/prep8.py`, and both should derive their stamps the same way.

## Caution: a UTC host hides zone bugs

Every capture in this project is taken on a machine whose timezone is
`Etc/UTC`. A formatter that renders UTC as if it were local therefore matches
T3's frames exactly and is still wrong on the owner's IST machine - that is
exactly what `rem_euclid(86_400)` did until run 10c, and the matching frame was
no evidence at all. **A matching timestamp frame does not prove the time
formatting is correct.** Any future timestamp, date or duration work has to be
checked against a non-UTC zone as well (run the binary with `TZ=Asia/Kolkata`
and compare the same message), and the rule read from T3's source, not the
frame, is what settles it.

## Rules read from T3's source, one line each (file:line -> rule)

- `apps/web/src/appearanceFonts.ts:101` -> the root font size is the interface
  size setting, `clampInterfaceFontSize(sizeInterface)` px, 12..20, default 16;
  the fixture carries 16, so rem = 16 px.
- `apps/web/src/components/chat/TimelineUserMessageRow.tsx:1375` -> the
  collapsed body is `max-h-44 overflow-hidden` = 11rem = 176 px.
- `TimelineUserMessageRow.tsx:1348-1350`, applied at `:1385` -> the fade is a
  CSS mask, `linear-gradient(to bottom, black calc(100% - 1.75rem),
  transparent)` = the last 1.75rem = 28 px of the clipped box.
- `apps/web/src/components/chat/useTallEnoughToFold.ts` -> fold only when the
  unclipped content is >= `11 * 2 * remPx` = 352 px.
- `TimelineUserMessageRow.tsx:1410` -> the control row is `mt-1.5` (6 px) below
  the body, right-aligned, an xs ghost-muted button (24 px tall).
- `apps/web/src/components/chat/TimelineUserMessageRow.tsx:1128` -> the bubble
  padding is `p-3` = 12 px on every side (the folded variant at `:1096`).
- `apps/web/src/timestampFormat.ts:236-269` -> the stamp's zone is the
  host's: `formatTime` ends at `Intl.DateTimeFormat` with no `timeZone`
  override, so a stored epoch must be rendered through `localtime_r`, not
  through UTC time-of-day.
- `apps/web/src/timestampFormat.ts:271-291` -> the message timestamp is
  day-aware: bare time for today, `yesterday at 5:33 PM` for the previous
  calendar day, numeric date + time for anything older, the year only when
  it differs from today's (`:222-226`).
- `apps/web/src/index.css:2460-2501` -> the markdown table: `width:100%;
  border-collapse:collapse; overflow-wrap:normal; word-break:normal;
  font-size:0.875rem`; cells `padding:0.45rem 0.75rem; vertical-align:top`,
  first cell's inline-start and last cell's inline-end padding dropped;
  `thead th` padding-block 0.55rem, weight 600; every cell `max-width:24rem`.
  No outer border on the table itself, only row bottom borders.

## Run 9 (Dec 13): the mask, the real clamp and the fold threshold, all from T3's source

Binary `55f88e45b1cd`, `/tmp/cap/bin.sha` written after `Finished`, zero
RECT-INVARIANT-FAIL on both captures.

**The 160 px card was the mistake, not the 230.** T3's root font size is not
16 by assumption: `apps/web/src/appearanceFonts.ts:101` sets
`root.style.fontSize` from the interface size preference, and the fixture's
`client-settings.json` carries `fontSizeInterface: 16`, so rem = 16 px and the
clamp is 11rem = **176 px**, not 160. T3's collapsed card is therefore
12 (p-3) + 176 + 6 (mt-1.5) + 24 (the control row) + 12 = **230 px**, which is
what all three of its eight-column frames measure at every width
(`t3w8-1100x780` 76..305, `t3w8f-1100x720` 68..297, `t3w8-1440x900` 68..297,
each 589 wide). The earlier "230 was the toast" reading was wrong: the card
colour band is continuous there and the toast was dismissed before the shot.

**The mask, not a band.** T3 masks the clipped body:
`linear-gradient(to bottom, black calc(100% - 1.75rem), transparent)`
(TimelineUserMessageRow.tsx:1348-1350, applied at 1385) over the box that is
`max-h-44 overflow-hidden`. So the content's alpha ramps linearly from 1 at
clip-28 to 0 at the clip edge, and the fade is 28 px (1.75rem at the 16 px
root), not 14. Our overlay now paints the inverse: card colour over the
content, alpha 0 at clip-28 rising to 1 at the clip, 28 one-pixel steps. The
clip is content_top + 176 and the card's bottom is 42 px below it
(6 + 24 + 12), so the fade ends exactly where the content is cut.

**Measured on `t5` (1100x780, toast dismissed by its orange button):** card
frame `[[457,100]-[1046,330]]` = 589 x 230, exactly T3's; label ink 301..312
with the card ending at 330, so ink bottom 18 px above the edge (T3 17-18) and
ink right 1026 (T3 1025). The fade band is drawn 260..288 but has nothing to
wash in this frame: our fixed table columns leave the last row ending at 244,
44 px above the cut, so the table column rule is now the thing that makes the
fade read. T3's own cut lands mid-row for the same reason its columns are
content-driven.

**The fold threshold.** `useTallEnoughToFold.ts` folds only when the unclipped
content is at least `11 * 2 * remPx` = **352 px**. Implemented, with the height
cached per message (keyed by text length) because the decision needs the
unclipped height and the clip has to be chosen before drawing; the first frame
a message is seen draws it open, which is never a lie about its content.
Proven with a fixture message that measures `full_h=268` - taller than the 176
fold, shorter than twice it: `mid` has a 292 px card (316..608) with its ink
ending at 578 and **no "Show full message"**. The 411 px fixture message still
folds (`t5`).

**Block spacing one-liners**, from Main's numbers: heading +1 above (8 -> 9),
-1 below (-3 -> -4), and the message gap 18 -> 16 (card bottom to the next
message's first body ink 51 -> 49). Re-measure against `t3w8-1100x780` on the
next clean frame.

**Still owed, in order:** the table column rule
**Table column rule: attempted and REVERTED, with the reason.** The rule is
read and in this file above (T3's `.chat-markdown table` + `th, td` rules:
auto layout, 100% width, min = longest word, max = the cell's single-line
width capped at 24rem, 12 px inline padding with the outer edges flush,
7.2 px block padding, 14 px cell type). The first implementation computed
those widths from the cell galleys and replaced the fixed `COL_TEXT_W`, but
the frame rendered with columns much wider than the computed widths and the
cells did not wrap: `ui.set_max_width(wrap_w)` inside a `Frame` inside an
`egui::Grid` does not cap the column, and with the widths handed to the grid
the first column swallowed the lane. The fixed-width build is restored
untouched rather than shipping a half-landed state. Next attempt: enforce the
column width with a real fixed-size child (`ui.allocate_ui_with_layout` on a
`vec2(wrap_w, 0.0)` rect, or `ui.set_width(wrap_w)` plus a `Grid` with
`max_col_width`), and print the computed `text_w` vector next to the measured
cell rects before trusting a capture. Note also that T3's table is *narrower*
than the lane at 1100 in its own frame (its cells wrap), so a correct
implementation must land on wrapping, not on filling.

_Original note:_ the table column rule (T3's is
`.chat-markdown table { width: 100%; border-collapse: collapse;
overflow-wrap: normal; word-break: normal; font-size: 0.875rem }` with
`th, td { padding: 0.45rem 0.75rem; vertical-align: top }`, outer cells flush
(no inline padding on first/last), `thead th` padding-block 0.55rem and
weight 600, and `max-width: 24rem` per cell - i.e. browser auto table layout
sized by content and filling the lane, which is what our fixed
`COL_TEXT_W` array is not), then the three-width verification at 980x720,
1100x780 and 1440x900 with a matched T3 capture at the same fixture and
scroll position.

## Run 8 addendum: the clamp is 11rem, read from T3's own source

The fold is not viewport- or content-relative. `max-h-44` = 11rem with
`overflow-hidden` on the collapsed body, a `1.75rem` CSS mask for the fade, and
a fold that only appears when the unclipped content is >= 2 x 11rem - file and
line references are in PARITY-CHECKLIST.md. The 230 px card measured at
1100x780 was the card-coloured toast merged into the card band; 1100x720 with
the same fixture reads 160 px like 980x720. T3's source is cloned read-only at
/tmp/t3src on the VM, outside this repo, for the table column rules too;
re-implement, do not copy.

## Run 8 (Dec 13): the fade and label off the label's rect, and what T3's clamp really is

Binary `87dc1dcbec46`, `/tmp/cap/bin.sha` written after `Finished`, zero
RECT-INVARIANT-FAIL on every capture. Tree clean at the commit below.

**The collapsed card's fade and label, rebuilt as Main steered.** The content
is now clipped where the fade ends rather than at the card's bottom, and both
the clip and the fade derive from the label's own rect:

- card inner height 140 (`CLAMP - 20`) is what the frame allocates, so the card
  stays 160 px; the content clip is a second number, `card_bottom - 17 -
  label_height - 12` = 106 px, which is where T3 cuts (f01: content top 148,
  cut 250, card bottom 298).
- the label box sits 17 px above the card's bottom and 19 px inside its right
  edge, so its ink lands 18 px above the edge and 20 px inside it - T3's 18 and
  20 (f01 ink 269..280 in a card ending at 298, ink right 1025 in a card ending
  at 1045).
- the fade is 14 px in 14 steps ending on the clip edge at full card colour,
  not 44 px ending at the card's bottom. T3's ramp is short: its cut row is 2 px
  into its glyphs at 27 % wash and reaches card colour about 5 px below the cut.

Measured on `type4-collapsed` against `f01`: label ink 231..242 with the card
ending at 260 (ink bottom 18 px above the edge, T3 18), ink right 1026 against
T3's 1025, clip y 216 = label box top - 12.

**The clamp height is not 160, and that is the real reason the fade did not
read.** T3 re-captured with the eight-column fixture at 1100x780
(`t3w8-1100x780`, toast dismissed): the collapsed card is **230 px** tall
(76..305) with its label ink at 277..288 and its content cut at 230, against
160 px (138..297) on f01's two-column fixture at the same window size. So T3's
collapsed height is content-dependent. With our 160 px clamp and this fixture
the cut lands in a table row gap, so the fade has nothing to wash and the card
reads as a clean cut with 40 px of clear card - structurally right, visually
not T3's. Two candidate rules fit the two points (40 % of the rendered message
height; a viewport-relative cap); the 980 and 1440 captures that would separate
them are not clean yet.

**T3 capture harness, learned the hard way.** The "Codex is not signed in on
ansh-a1-homelab" toast is *card-coloured* (237,235,235), so it is invisible to
a white-box or card-colour scan and it covers the card's top. Detect it by its
orange button (216,78,27) and click its close X (toast right edge - 30, toast
top + 17). At 1440x900 on this Xvfb the Electron window comes up 1356x847 and
opens the right-hand project panel, so a 1440 capture needs the panel closed
before it can be paired. `/tmp/t3ref/prep8.py /tmp/t3ref/state10` writes the
eight-column fixture into a copy of `state3`; delete `state10/cfg/t3code-v2/
IndexedDB` after it or T3 shows the old text.

**The line-box offset Main asked for: measured, and there is none.** On the
same line (`f01` body line 1 at 349..362 against ours at 310..323, both 14 px
of ink) the ink's centre of mass sits 6.27 px below the ink top in T3 and
6.25 px in ours, and the best whole-pixel alignment of the two line bands is
dy=0, dx=0 or 1 (mean channel difference 17.8 either way). So the glyphs do not
sit at a different height inside the line box; the residual 6.8 % disagreement
is glyph rasterisation plus about half a pixel of horizontal sub-pixel offset.
Region numbers stay the proof and the overlay stays labelled an alignment check.
What does differ by 1-2 px is block spacing, not leading: card bottom to first
body ink is 51 px in T3 against 49 ours, body ink to heading ink 41 against 42,
heading to first bullet 33 against 32.

**Harness tidy.** `capcard.py` now derives the expand click from the card rect
the probe prints instead of the per-width literals: (x1 - 71, y1 - 24) is the
centre of "Show full message" for the collapsed geometry, with CX/CY kept as the
fallback. egui prints a Rect as `[[x y] - [x y]]` - no commas and spaces around
the dash - which is the format the parser takes.

Written at the end of run 2. Read this first, then
`scripts/parity/PARITY-CHECKLIST.md` (the number that gets reported), then
`scripts/parity/TABLE-SCROLL.md`.

## Where things are

- Repo `/home/t3code/.t3/projects/t3-rust`, branch `parity/theme-v1`, nothing
  pushed, no PR, local main untouched. Tree clean at `1939c6e`.
- App binary: `target/release/workbench-desktop`, built with
  `--features desktop --bin workbench-desktop`.
- Fixture: server `target/release/workbench serve --data-dir /tmp/popdata
  --listen 127.0.0.1:54499`; desktop `--data-dir /tmp/popdesk --url
  http://127.0.0.1:54499 --token-file /tmp/popdesk/access-token`.
- Xvfb `:192` is already running; run capture scripts with `DISPLAY=:192` in
  the environment of the python process itself, or `X11Meter()` fails.
- T3 reference: AppImage extracted at `/tmp/t3asar`, state fixtures under
  `/tmp/stateW`, frames in `/downloads/t3ref`.
- Capture helpers on the VM in `/tmp/t3ref`: `barcap.py` (expands, prints the
  table probe), `clickcap.py` (expands then clicks given coordinates, 150 ms
  hold), `dbgcap.py` (run 2: same shape, prints the probe categories from the
  app's stderr), `shot8.py` (T3), `prep8.py` (T3 payload rewrite), `ourcap.py`.

## Run 2: three bugs behind "Show less does not collapse"

In the order they were found, each proven before the next was touched.

1. **The transcript ScrollArea stole the press as a drag.** Raw
   `WindowEvent::MouseInput` does arrive at the backend event loop and
   `pointer.any_pressed()`/`any_click()` are true at the top of the app on the
   press and release frames, so the winit-to-egui path was never at fault.
   What took the press was the transcript scroll area's content-drag
   background: on the press frame `dragged_id` named it, egui's hover set
   became exactly `{that widget}` (egui hovers only the clicked/dragged widget
   while a press is live), and the release's click was attributed to it.
   Fix: `scroll_source(ScrollSource { drag: false, ..Default::default() })` on
   the `transcript` scroll area. T3's transcript is a web view and never
   drag-scrolls, so this is parity, not a workaround.
2. **The table's horizontal ScrollArea had an inverted rect, and my first fix
   made it infinite.** Cause: the transcript's vertical ScrollArea bounds its
   content ui by the viewport height, so `ui.available_height()` goes negative
   once the card is taller than that, and `ScrollArea::show` subtracts the bar
   width from a negative height, giving `[[488,148]-[1038,134]]`. Handing the
   table an infinite `max_rect` produced `[[488,0]-[1038,inf]]`, i.e. a second
   thief created by the fix. Final fix: the height is the table's own measured
   content, cached one frame in `ui.data` under
   `Id::new(("t3_tbl_h", table.len(), ui.id()))` with 420.0 until the first
   measurement lands. Rect is now finite and inside the window, e.g.
   `[[488,144]-[1038,441]]` with content 292 and a 15 px bar.
3. **The click arrived but the toggle was swallowed.** The expanded branch
   returned the click through `frame.inner`, and `frame.inner` means "this card
   still needs expanding", so the collapsed overlay (fade plus "Show full
   message") painted over the expanded card and `toggle` was never set. It now
   sets `toggle` directly and returns `false`. Symptom to recognise elsewhere:
   `clicked=true` on the widget with the state unchanged.

## Harness rules that must survive

- **Freshness gate:** `barcap.py` and `clickcap.py` compare the running
  binary's hash against `/tmp/cap/bin.sha` and refuse to capture on a
  mismatch. Write that file only after a build reports `Finished`.
- **RECT-INVARIANT-FAIL:** the table probe now fails loudly when the height it
  actually used is non-finite, non-positive, taller than the window, or when
  the reported rect's origin is not finite. An inverted or unbounded rect has
  cost two runs; it must never pass silently. A capture that prints this line
  is not evidence.
- **Probe rule:** log on press, down, release, click and hover. A probe that
  only prints on hovered frames will always miss the frame where hover flips
  false, which is the frame that matters. Run 1 lost a build to this.
- **Build pattern:** `setsid nohup cargo build ... > /tmp/build9.log 2>&1 <
  /dev/null &` from a script run with `sudo -u t3code bash /tmp/b.sh` (cargo is
  not on the plain PATH), sleep ~12 s, poll in a later call. A bin build is
  about 2 minutes; the full crate about 4. No tmux or screen on the VM.
- Edit `src/bin/workbench-desktop.rs` by reading the block first and replacing
  exact text; the helper scripts used in run 2 assert the anchor occurs
  exactly once before writing.
- `eprintln!` in `vendor/egui_software_backend` needs `std::eprintln!`.

## egui 0.34.3 facts that cost time (citations)

- Content-drag background exists only when `scroll_source.drag` is true:
  `containers/scroll_area.rs:807`.
- Scroll bar drag sense is gated on `scroll_source.scroll_bar` (line 1289), the
  wheel on `mouse_wheel` (1187), and `ScrollSource::default()` is `ALL`, so
  `drag: false` alone leaves the bar and the wheel working. Keyboard scrolling
  is not implemented by ScrollArea at all.
- `Ui::interact` registers `interact_rect = self.clip_rect().intersect(rect)`,
  and `hit_test` drops any widget whose `interact_rect` is negative or NaN
  (`hit_test.rs`), so an inverted rect silently removes a widget from hit
  testing rather than misplacing it.
- Hovered set while a press is live is only the clicked/dragged widget
  (`interaction.rs`).
- `Response::clicked` requires `interact_widgets.clicked == Some(id)`, which is
  set on release from `potential_click_id`, which is `hits.click` at press.

## Verified, with the frame that proves it

- Collapsed card, clamp, fade, "Show full message": `collapse5`.
- Expanded card stacking inside the column: `less2-expanded`.
- "Show less" placement and both directions: `less2-expanded`, `fix-a`,
  `fix-b`. Two clicks in one run, `toggle fired for [1]` at the expand and
  again at the collapse, zero "show less" frames after the collapse, on
  binary `5a88261eece5` with the hash gate passing, two runs.
- Table height finite and content-derived: `fix-a`, `fix-b` plus the probe
  (`viewport=[[488,144]-[1038,441]] content=[690.7 292.0]`, no invariant fail).
- Wide table clipped and scrolled inside the card: `bar7` vs `wide-t3-table2`.
- Horizontal scrollbar under the table matches T3's measured thumb
  (169,162,162), track (237,235,235), 7 px tall, 4 px inset: `bar7`.
- Cell wrapping at fixed per-column widths (110, 85, 85, 85, 60, 60, 55, 90):
  `bar7`, and `expand-control.png` for the full 0.044 and 0.052.
- Colour order gate: `ourcap.py` refuses frames whose accent is red/blue
  swapped.

## Owed first, then open

- **Owed regression frames** for the drag fix: one capture with the table's
  horizontal bar dragged by the mouse, one wheel-scrolled transcript frame.
  Source says both still work (citations above) but they are not yet captured,
  so this is not closed.
- Row hairlines: drawn, not yet verified against T3.
- Assistant message body; both footer rows (assistant left-aligned copy then
  branch then timestamp; user right-aligned timestamp then copy then link) with
  the real per-role icons; the "Scroll to end" pill in both states; code fence;
  the composer as a matched element.
- Content-driven table column widths: captures at 980x720 and 1440x900 not
  taken; the current widths are fixed pixels and that is a known divergence.
- Everything outside the transcript unit is uncatalogued and open in full.

## Facts that cost time to learn, do not re-derive

- egui paints the scroll handle from `visuals.widgets.inactive.fg_stroke.color`
  unless `ScrollStyle.foreground_color` is false, in which case it uses
  `bg_fill`. The trough is `visuals.extreme_bg_color`.
- Inside a horizontal layout egui defaults labels to `TextWrapMode::Extend`,
  which discards any wrap width set on the job. Cells need
  `wrap_mode(TextWrapMode::Wrap)` plus a bounded width.
- **Layout inheritance rule:** the bubble frame is created inside
  `ui.horizontal`, so its content ui inherits a horizontal layout. Nothing may
  be drawn on that frame ui directly. Three bugs have come from this.
- T3 fixture gotchas: it reads `orchestration_events.payload_json` plus an
  IndexedDB cache, so delete `<profile>/cfg/t3code-v2/IndexedDB` after editing
  or the old text still shows. The projection tables do nothing. Kill stale T3
  processes first.
- The collapsed card's bleed past the card edge is matched on purpose; see
  `T3-QUIRKS.md`.

## Commits on this branch, run 2

- `e3c7c6f` Fix Show less, the transcript's drag-steal and the inverted table
  rect (all three bugs above, plus the RECT-INVARIANT-FAIL gate).
- `1939c6e` Checklist: Show less is done in both directions.

Run 1's batch: `7773d24`, `688305d`, `0142cf2`, `01d867d`, `da91d84`,
`1a43a0f`, `af8f0a4`, `ce7f978`, `842d8c3`, `71f8507`, `e160a3e`.

## Reporting

Every report to Main carries done over catalogued elements, the unit count
beside it (7 of 14 elements inside 1 of 18 units is 50% of that screen and
about 3% of visual parity overall), and the uncatalogued units kept out of the
denominator. Update `PARITY-CHECKLIST.md` in the same commit as the work.

## Run 3 (Dec 13): the two owed regression frames, and a new open bug

Probes added, both behind env vars, both cheap to keep:

- `WB_TABLE_BAR_DEBUG` now prints numbers (`vx0= vy0= vx1= vy1= content=
  off=`) instead of `Rect` debug output, including the scroll area's
  `state.offset`. Parse those; the `Rect` form was unparseable.
- `WB_SCROLL_DEBUG` prints the transcript's `off=`, content size and viewport
  every frame. This is the probe the "Scroll to end" pill will need: the pill
  is visible exactly when the transcript offset is below its maximum.

Regression checks, both now captured (1100x780, hash gate passing on
`27fab3f90eed`, zero RECT-INVARIANT-FAIL):

- **Table horizontal bar drags with the mouse**: the probe reports the offset
  going 140.7 -> 0.0 under a mouse drag; `clean-bar-before` (table at the far
  right, thumb right) and `clean-bar-left` (first columns, thumb left) are the
  clean frames. Dragged right then left, both directions.
- **Transcript wheel-scrolls** after `scroll_source.drag = false`: offset
  144.4 -> 0.0 on five wheel-up clicks; `clean-wheel-before` /
  `clean-wheel-after`. Keyboard scrolling is *not* provided by egui's
  ScrollArea at all (no implementation), so `Page_Up` moves nothing - do not
  count it as a regression.

Two changes went in and stayed:

- The table's ScrollArea also gets `scroll_source { drag: false }`. A web
  table does not drag-scroll, and the bar and wheel are verified above, so
  this is parity rather than a workaround.
- Nothing else: a `Label::selectable(false)` experiment on the cells was
  reverted, because it did not fix the bug below.

**Fixed (same run, after Main's steer):** the table now opens at offset 0.
A per-message `t3_expanded_seen` flag (cleared while the card is collapsed)
arms a one-shot `t3_tbl_reset` on the first frame of every collapsed ->
expanded transition, and the table's scroll area consumes it with
`scroll_offset(Vec2::ZERO)` on that frame only, so a table the user has
already scrolled is not disturbed. Verified on binary `57ccf3d265e5`: after
the expand click the offset is 0.0 (was 140.7), the bar still drags 0.0 ->
140.7 -> 0.0 and the wheel still scrolls the transcript 144.4 -> 0.0, zero
RECT-INVARIANT-FAIL. The underlying cause of the jump is still unnamed; this
is the parity behaviour plus a symptom fix.

**Was open, reproducible:** when the card is expanded by the
click at (968,262), the table's horizontal offset jumps to its maximum
(140.7) on the press/release frame, with the content size and inner rect
unchanged, so the table lands showing its right-hand columns. T3 starts at 0.
Ruled out by experiment: the transcript's drag background (off), the table's
own content drag (off), selectable cell labels (off). The jump is one frame
and input-driven, so the next step is to print, on the frame the offset
changes, `state.offset_target`, `state.vel`, the pointer's press/release
state and `interact_pos`, plus the bar's interact rect - the suspicion is the
bar's hit rect, since egui's scroll bar remaps the handle to any click on it.

Captures: `/tmp/cap/clean-bar-{before,left}.png`,
`/tmp/cap/clean-wheel-{before,after}.png`; probe runs by
`DISPLAY=:192 python3 /tmp/t3ref/reg.py probe`.

## Next run: footers first

scripts/parity/FOOTERS.md now carries the assistant and user footer
measurements off T3 (glyph runs, gaps, colours, row heights) and the three
lucide icons to add. Main's steer: park the table-jump cause, and bundle the
one-line toggle-on-release test into the next probe build instead of spending
one on it.

## Run 4 (Dec 13): both footer rows, and the column they hang off

Tree clean at the commit below, nothing pushed. Binary `6e5f00b6ca8d`,
`/tmp/cap/bin.sha` rewritten after the build reported Finished.

Built, to T3's measured pixels (`scripts/parity/FOOTERS.md`, which carries the
corrections this run measured):

- **Assistant footer** (copy, branch, clock) always visible, left-aligned to the
  column: copy ink 320..331, branch 353..362, clock 379..424 against T3's
  320..331, 353..362, 379..425.
- **User footer** (clock, copy, link) hover-revealed with its space always
  reserved, right-aligned off the bubble: copy 998..1009 exact, link
  1023..1035 (T3 1024..1035), clock ends 983 as T3's does.
- Three lucide icons added for real: `copy`, `link`, `reply`. The branch glyph
  is `reply`, not `corner-up-left`: measured ink 10 x 7 px, and `reply`'s
  16 x 11 units at the 0.545 scale T3 uses is 9.8 x 7.1. The icon box is
  13.1 px, not 14.4 - measured ink includes the stroke.
- Resting icon colour is the plateau (196,191,191), hover is (123,113,113); the
  earlier "darkest pixel" figures were anti-aliasing samples.

Column corrections that came with it, because the footer's x positions only mean
something once the column is right: `TRANSCRIPT_INSET` 55 -> 49 (T3's body ink
starts at 314, so the text origin is 313 and our viewport edge is 264) and the
user card 578 -> 589 wide. The card is now 457..1045, exactly T3's.

**Ride-alongs.** The footer icons were the watch point for the wrong-widget
symptom: neither copy nor link needed a second click, and only the hovered icon
darkens, so that class has not reappeared. `WB_NO_RESET=1` was added so a probe
run can see the raw table offset an expansion leaves behind. The toggle-on-
release experiment from FOOTERS.md was **not** run, because egui already fires
`clicked()` on release (`potential_click_id` is set on press, the click is
attributed on release - see the citations above), so "fire the toggle on press"
does not describe this code and the experiment would test nothing. The parked
cause stays parked.

**Found while measuring, not fixed** (both recorded in PARITY-CHECKLIST.md):

- The collapsed card is 129 px tall where T3 clamps at 160; our collapsed
  content measures 109 px, so the clamp never engages. Re-check the "collapsed
  card" element.
- The assistant body's block spacing is short of T3: first line to heading is
  35 px against 41, last bullet to the paragraph 26 against 34, while paragraph
  line pitch (22) and bullet pitch (26/27) match.
- Font metric: T3's "5:33 PM" is 47 px in the assistant row and 48 in the user
  row; ours is 46 in both at Inter 12 px. Under 2 px, unresolved.

**Next**: the Scroll to end pill in both states on the existing `WB_SCROLL_DEBUG`
probe, then the three-width column captures, then the body block spacing above
(it is the same markdown path, so it is cheap while the transcript is open).

## Run 7 (Dec 13): the column shrinks, and the Scroll to end pill

Binary `8a64421b33ce` (tree clean at the commit below, `/tmp/cap/bin.sha`
rewritten after the build reported Finished, zero RECT-INVARIANT-FAIL on every
capture).

**The 980 px bug.** The transcript column was `set_max_width(COMPOSER_WIDTH)`, a
constant 733, so at a 980 px window the column kept 733, the card kept its
589 px at x=457 and ran past the right edge with the body text clipped rather
than wrapped (`col-980`). The column width is now
`COMPOSER_WIDTH.min(panel_width - TRANSCRIPT_INSET)` computed before the scroll
area, and the card and the table follow it because they are sized off it. After:
`col-980b` has the card at 383..971 inside a 980 px window with the body
wrapped, and 1100 and 1440 are unchanged (card 457..1045, column capped at 733).
The table's per-column widths are still the fixed pixels measured at 1100, so
the content-driven column rule is still owed; the column itself now follows the
window, which is what the fixed widths were blocking on.

**The "Scroll to end" pill**, built to `PILL.md`: 107 x 22 px, radius 11,
centred on the column, bottom edge 22 px above the composer, page-colour fill,
hairline border, soft shadow, chevron-down then the label at the 12 px medium
face. Visible exactly while `offset < content - viewport - 1`. Clicking it
scrolls to the end (offset 0.0 -> 200.4, pill hides). Two mechanics worth
knowing: the click can only be known after the scroll area has been laid out, so
it stores the maximum offset in `ui.data` and the next frame's ScrollArea
consumes it with `vertical_scroll_offset`; and the composer's rect is published
to `ui.data` in `ui_composer` and read a frame later by the transcript, which is
laid out first. Captures: `pill2-hidden`, `pill2-visible`, `pill2-afterclick`,
`pill980-visible`, `pill1440-visible`.

**Fixed, last build of the run (`cf76ab7144e9`):** the heading's block gaps.
+2 px above the heading and -3 px below it land both on T3's numbers: body ink
to heading ink 29 against 29, heading ink to first bullet 21 against 21, bullet
pitch 26/27 unchanged (`type2-collapsed` vs `f01`).

**Fixed too (`328d8f6751c3`):** the bullet marker. It takes a 4 px leading space
with the 4 px returned as one more space after the glyph, so the glyph lands on
T3's 318..322 and the item text stays at 334 against T3's 335 - the marker and
the text do not share one indent, so no hanging indent was needed. Ordered
markers were not measured and keep their 8 px.

**Was measured for the next run.** Bullet markers: T3 marker ink 318..322 with the
text at 335 (17 px gap); ours was 322..326 with the text at 334 (12 px gap), so the
text start already matched and only the glyph was 4 px right. Heading block gaps:
body ink to heading ink 27 against T3's 29, heading ink to first bullet 24
against 21, with heading ink 12 px tall in both, so the line boxes are equal and
the margins are what differ: about +2 px before the heading and -3 px after it.

Harness: `/tmp/pillcap.py TAG W H [CY EX EY]` takes the hidden, visible and
after-click frames and prints the pill probe; EX/EY are the expand click for
that window size (980,244 at 1100x780; 910,244 at 980x720).

**Reopened at the end of run 7, do this first:** the collapsed card's fade. The
clamp is right (160 px) but the fade does not read like T3's: T3's last table row
washes out into the card with "Show full message" in clear padding below the
fade, ours keeps the row at full strength with the label on the cut
(`/downloads/parity/fade-compare.png`, T3 top). Measured since, and it corrects
the first guess: the fade IS painted and does ramp (darkest ink 18 -> 10 -> 30 ->
50 -> 71 -> 91 over y 212..232), so paint order and the clip rect are both fine.
What differs is where the label sits and where the band ends: our label ink is
11 px above the card's bottom edge and the fade runs into it; T3's label ink is
19 px above the edge with about 50 px of clear card between the washed row and
the label. Fix the label's offset from the card bottom and end the fade above it,
not at the bottom. Also owed: T3 re-captured with the current eight-column
fixture at the same scroll position, because the reference frame `wide-t3-collapsed`
carries a two-column "col a / col b" table and a matched capture cannot pair two
different fixtures. The pixel-diff metric needs two numbers, any disagreement and
the structural one, and it is dominated by 1-2 px vertical misalignment, so the
region numbers stay the proof.

## Run 6 (Dec 13): the markdown type size, and the clamp that finally engages

Two changes, one build, binary `e57948682d58` (sha written to `/tmp/cap/bin.sha`
after the build reported Finished).

**Markdown type is now T3's.** Body 13 -> 14 px, H3 14.5 -> 16 (H1 20.5, H2
17.5 scale with it), and the bold threshold and the heading reset moved with
them. The line-height rule was keyed on `size > 13.6`, which the new 14 px body
would have tripped and given a 20.3 px pitch; it is now `size > 15.0` so the
body keeps T3's measured 22 px pitch. Measured on `type1-collapsed` against
`f01`: the same body line 389 px against T3's 388, "What I did" 77 against 75,
paragraph pitch 22, bullet pitch 26/27. This was the change Main asked for
first because it moves every text-dependent measurement.

**The collapsed clamp engages, at T3's 160 px.** Cause, named by the probe Main
asked for: the frame's content ui was only 8 px tall. With `WB_CARD_DEBUG` the
probe now prints, inside the frame closure, `frame_ui_max=[[471,110]-[1032,118]]
frame_ui_avail_h=8.0` - the bubble frame was created straight on the horizontal
row, so its content ui inherited that row's height and both `set_min_height` and
`allocate_rect` were fighting a bound of 8 px. Fix: the frame now hangs off its
own `ui.vertical` child inside the horizontal row, the way the expanded path
gives its content a vertical parent. After: `frame_ui_min` grows to the clamp,
`card frame rect: rect=[[457,100]-[1046,260]]` - 160 px tall, the whole card
including padding. The content clamp is `CLAMP - 20` (140 px), because T3's 160
is the card, not the text box; using 160 as the content clamp would have made
the card 180.

Still open after this run, with numbers: the assistant body's block gaps (body
ink to heading 27 vs T3's 29, heading to first bullet 24 vs 21, probably the
heading's 1.45x line height), and bullet markers 5 px right of T3's.

**Measured for the next run, not built:** `scripts/parity/PILL.md` carries the
"Scroll to end" pill off `/tmp/cap/wide-t3-table2.png` - 107 x 22 px, radius 11,
centred on the transcript column, bottom 22 px above the composer, page-colour
fill with a hairline border and a soft shadow, chevron-down then the label at
the 12 px medium face, ink (27,24,24). The visibility rule is
`offset.y < content - viewport - 1`, which `WB_SCROLL_DEBUG` already prints.

**Three-width captures taken** on `e57948682d58`: `/tmp/cap/col-980.png`
(980x720) and `/tmp/cap/col-1440.png` (1440x900), plus the 1100x780 pair
`type1-collapsed` / `type1-expanded`. The table's column widths are still the
fixed pixels measured at 1100, so these frames document a known divergence
rather than closing it.

## Run 5 (Dec 13): the collapsed clamp, and what it taught

**The clamp still does not engage, and this run's two attempts are recorded so
the next one does not repeat them.** Measured with `WB_CARD_DEBUG=1` (added
this run): the collapsed content is `full_h=411.0` against `clamp=160.0`, and
the card still renders 129 px (rows 151..279, T3 138..297).

- Attempt 1: measure in room. The child was created with `max_rect` height
  `CLAMP * 8` and the clip kept at the clamp. Before: `full_h` came back 109
  (the clip had already cut what the table inside reported). After: 411, so the
  measurement is now honest - and the card did not change.
- Attempt 2: `ui.set_min_height(full_height.min(CLAMP))` before the existing
  `allocate_rect` of the same height. No change either.

So the frame's height is not coming from the content ui's `min_rect` the way
`Frame::show` implies, or the allocation is being intersected with a small
`max_rect` on the frame's content ui. Next step is to print, inside the frame
closure, `ui.max_rect()`, `ui.available_height()`, `ui.min_rect()` before and
after the allocation, plus `frame.response.rect` - one probe, one build. The
frame is created inside `ui.horizontal`, which is the layout-inheritance rule
in this file's handover; that is the first thing to suspect.

**Fixed and verified this run:** the markdown block spacing. Paragraph -> heading
was 22 px of ink against T3's 28 and list -> paragraph 13 against 21; adding
6 px before a heading and 8 px after a list lands both on 28 and 21, with
paragraph pitch 22 and bullet pitch 26/27 unchanged (`clamp-b` vs `f01`).

**Found:** the markdown text is ~7% smaller than T3's. The same body line is
362 px against 388 and the heading 69 against 76, so T3 is at 14 px body and
about 16 px H3 where `t3_markdown` runs 13 and 14.5. That is a two-line change
in the block sizes, but it moves every text-dependent measurement (table cell
widths, card content height, the footer's 17 px gap), so it wants its own build
and a full re-capture.

**Not done this run:** re-taking `bar7`'s scrollbar comparison after the column
moved 17 px left. It is still the next cheap item, and the element stays in the
done list only until that frame is re-taken.

## Run 11 (Dec 13): the fixture seed, and T3's card is 230 at every width

Binary unchanged (`9cc78ceb0bcd`, `/tmp/cap/bin.sha` current) - this run landed
harness and fixture work, no product code yet.

**The fixture seed, both sides from one clock.** `scripts/parity/seed_fixture.py`
seeds our server's `messages` rows (user = yesterday 17:33 **local**, assistant =
now) and `/tmp/t3ref/prep8.py` does the same for T3's `statev2.sqlite`
(`orchestration_events.occurred_at` plus every ISO stamp in the payload and in
the rows that name those messages), and now also deletes
`<state>/cfg/t3code-v2/IndexedDB` itself. Both derive the pair from
`time.localtime`, so the frame is honest on an IST machine as well as this UTC
host. Proof it works: T3's user footer reads `yesterday at 5:33 PM` while its
assistant footer reads the bare time, in the same frame, with no manual
`update messages set created_at` anywhere.

**T3 re-captured at 980x720 and 1440x900, toast genuinely gone.** The brief's
toast coordinate (`button-right + 20`, `button-centre-y`) does not hit the X:
measured on the pre frame, the orange button spans y 101..124 (centre 112) and
the X glyph is at y 85..92, i.e. **button-centre-y - 24**. Clicking the centre
y leaves the toast up and the card reads short - which is exactly the 160 px
that made the three-width row look impossible. `t3cap.py` now clicks
`(button_right + 20, button_centre_y - 24)`, re-grabs, and retries at -20 if the
orange is still there; both frames report `dismissed` and carry 0 orange pixels.

**The 1440 right-hand panel closes at (1232, 32)** - the first of the three
header icons (the thread-details toggle, the highlighted one). With it closed
the card sits at 627..1215 and the window is a real 1440.

**Card geometry, all three widths, same fixture, toast gone:**

| window | T3 card | ours | note |
| --- | --- | --- | --- |
| 980x720 | 430..931 x 76..305, **502 x 230** | 383..971 x 100..329, **589 x 230** | width diverges |
| 1100x780 | 457..1045 x 76..305, **589 x 230** | 457..1045 x 100..329, **589 x 230** | 24 px lower |
| 1440x900 | 627..1215 x 76..305, **589 x 230** | 457..1045 x 100..329, **589 x 230** | lane does not move |

So the clamp was never width-dependent: the card is 230 at every width and the
160 readings were the toast. The three-width row is still open for two other
reasons, both now measured and both read from source:

- **The card is 80 % of the lane.** `TimelineUserMessageRow.tsx:435`
  (`max-w-[80%] rounded-2xl bg-message`). At 980 the lane is 620 (panel 716
  minus the 48 px inline padding on each side) so the card is 502; ours is a
  fixed 589 at every width.
- **The lane is centred and capped.** `index.css:1051-1057`
  (`.chat-content-lane { margin-inline: auto; width: 100%; max-width: 46rem }`,
  and `--chat-content-max-width: 46rem` at `:143`) inside a scroll container
  whose inline padding is 48 px above 640 px wide (`index.css:2815-2852`).
  46rem = 736 px. At 1100: 264 + 48 + 2 = 314, which is T3's body ink at 314
  exactly. At 1440 the lane is 481..1217, so the card's right edge follows the
  lane's right edge and the column moves right; ours is pinned to the panel's
  left edge, 170 px off.

**The 24 px inset, named.** Our transcript probe prints
`view=264.0,100.0-...` at all three widths, and our card's top is 100: we add
no top padding and the scroll area itself starts at 100. The header's hairline
is at y 56, so 44 px of chrome sits between the header and the transcript - the
right-aligned `...` thread-actions row in `ui_central` (plus item spacing).
T3's content top is 76: its header ends around 52 and the timeline adds
`TIMELINE_LIST_HEADER` = `h-3 sm:h-4` (16 px, `MessagesTimeline.tsx:187`) plus
the user row's `pt-1 sm:pt-2` (8 px, `:1436`) = 24. So the fix is two-sided:
stop the actions row consuming height above the scroll area, then add T3's
24 px inside the content. Removing the row alone would leave us 24 px too high.

**Our own app has the same card-coloured toast trap.** A fresh capture at
1100 shows "Codex is not set up on ansh-a1-homelab" drawn over the card's top
51 px (card reads 151..329 instead of 100..329). Any capture of ours has to
dismiss it the same way or the card measures short on our side too.

**Harness facts that cost time:**
- `pkill -f T3-Code-arm64` inside a `t3 '...'` one-liner kills the invoking
  shell, because the pattern matches that shell's own command line. Kill T3
  from a script (prep8.py does) or not at all.
- `lib.launch` needs `DISPLAY=:192` in the *python* process environment, not
  just in the child's: `X11Meter()` reads `os.environ` and raises
  `XOpenDisplay failed` without it.
- T3's assistant footer is absent in these frames while ours is always drawn;
  recorded as an observation to check, not yet a claim.

## Run 11c (Dec 13): lane, 80% bubble, inset and hover footer land; pair at 1100

Binary `ef27a5170e57`, `/tmp/cap/bin.sha` rewritten after `Finished`, zero
RECT-INVARIANT-FAIL at 1100 and 1440.

**What the build changed** (each rule read from T3's source; file:line in the
rules block above): the content lane is `min(panel_w - 88, 736)` and centred;
the user bubble is 80 % of the lane; the `...` thread-actions control is an
overlay in the transcript's top-right corner instead of a row above it, and the
central panel's default 10 px top margin is gone; T3's 24 px timeline top pad
sits inside the content; and the assistant footer is hover-revealed like the
user row (`TimelineAssistantRows.tsx:244`).

**Measured, ours against `t3w8-1100x780`** (same fixture, same scroll position,
pointer parked at 700,300 on both sides so the hover-revealed user footer is in
the same state):

| region | T3 | ours | delta |
| --- | --- | --- | --- |
| user card | 457..1045 x 76..305 (589x230) | 457..1045 x 82..311 (589x230) | x and width exact, **+6 y** |
| user footer ink | 863..1035, y 316..328 | 863..1035, y 323..334 | x exact, +7 y |
| assistant line 1 | 315..703, y 357..370 | 311..701, y 364..377 | -4 x, +7 y |
| "What I did" | 314..390, y 398..410 | 310..387, y 407..418 | -4 x, +9 y |
| first bullet | 318..423, y 431..444 | 315..419, y 438..451 | -3 x, +7 y |
| closing line | 318..428, y 484..494 | 315..424, y 490..500 | -3 x, +6 y |

**At 1440 the card is 627..1215 x 82..311** against T3's 627..1215 x 76..305:
the lane now moves with the window, which is what the 1440 row was missing.

**Still open, with the cause named:** the uniform **+6 px** vertical offset is
our header. The transcript viewport's top is 58 in our probe and T3's content
top is 76 with a 24 px pad, so T3's header ends at 52 and ours at 58. That is a
chrome height, not a transcript inset - it belongs with Unit 2's top bar, and
the inset element itself is now correct in both halves (actions row out, 24 px
pad in).

**980 is still open for two separate reasons.** Our lane there is 496 against
T3's 502 (the 88 px of inline padding should be 88 at every width; at 980 it
lands 3 px narrow on each side), and our own toast would not dismiss at that
width - the harness found the toast's text instead of its X and refused to
write the frame rather than measure it short. Both are next run's first items,
and the refusal is the harness working as intended.

**Tofu caught in the pair.** The first build of the overlay control painted
`\u{22ef}` as a box: that glyph is not in the software backend's font. It is
now ASCII `...`. Caught by looking at the composed pair, not by the probe.

## Run 11d (Dec 13): what the pair showed that the probe did not

Composed the 1100 pair (T3 above, Gravel below, same fixture, same scroll,
pointer parked at 700,300 on both) and read the ink bands inside the card:

- T3: 93..106, 134..148, 158..171, 183..190, 220..233, 243..253, then the
  "Show full message" label at 277..288.
- Ours (after removing the uniform +6 px header offset): 91..104, 134..147,
  156..169, 181..188, a 1 px hairline at 211, 222..235, 244..248, label
  277..288.

So the label and the clip land on the same rows on both sides, but our last
visible band is 5 px of glyph tops where T3's is a full 11 px line: **our table
rows sit about 5-10 px tighter than T3's**, so the third data row shows a sliver
in our collapsed card where T3 has already faded out. Not measured yet, not
patched: the next run measures T3's header row and one body row against ours
before touching any padding, because if the pitch is wrong the collapsed-card
element (marked done on the fade washing) reopens with it.

Also from the pair: the first build's overlay control painted `\u{22ef}` as a
box (glyph missing from the software backend's font); it is ASCII `...` now.
Nothing in the probe output would have caught that - only the composed image.

## Run 11e (Dec 13): the wrapped cell line is cut mid-glyph, and what is NOT yet known

Seen first by Main in the 1100 pair and the 1440 frame, then in an 8x crop: the
first table cell's second line (`homelab`, and every other wrapped cell in the
row - `astra`, `south-`, `worl`) shows about five rows of eleven and then flat
card colour. T3's own crop shows the same line complete, washed but legible.

Recorded as its own checklist element, not folded into the collapsed card: a
card can have the right height and the right fade and still cut a line in half.

**What is established:** the wrapped line's *first* line of ink sits on T3's
rows (band comparison inside the card, ours shifted by the uniform 6 px header
offset: T3 93..106, 134..148, 158..171, 183..190 against ours 91..104,
134..147, 156..169, 181..188), so this is not row spacing and no padding change
will move it. The "Show full message" label lands on the same rows on both
sides (277..288).

**Two candidate mechanisms, and neither is proven yet:**

1. A clip on the cell or the row. Our table's horizontal scroll area is bounded
   by `tbl_h + 20.0`, where `tbl_h` is *last frame's* measured content height
   (`ui.data` under `("t3_tbl_h", table.len(), ui.id())`, default 420) - so a
   row that grows between frames can be clipped by a stale bound. First thing
   to print: the table's measured height, the bound it was given, and the row's
   allocated rect on the frame the line is cut.
2. The 28 px fade ramp. Its end is `bubble.bottom() - 42.0` (`:5832`), which is
   content top + 176 for a 230 px card, and `fade_h` is 28 (`:5833`) - both
   correct against T3's `max-h-44` plus the 1.75rem mask. If the cut is the
   ramp, the pixel at the cut row reads as a wash, not as background.

**The measurement that settles it:** on the cut frame, print the cell's
allocated rect, the table's `tbl_bound`, and the painted alpha ramp's y range,
then compare the pixel at the cut row against the card colour. T3's side needs
the same question answered in the source first: whether its body row grows to
fit a wrapped cell or sets a height with overflow visible.

**The probe did not fire, and that is the finding.** With the new prints in and
a fresh binary (`2fd62cd53d80`), a 1100 capture logged 2916 `card probe`, 2916
`table bar probe` and 2916 `transcript probe` lines and **zero `cell probe` or
`table bound probe` lines**. So the table drawn inside the collapsed card is
not produced by the cell loop at `workbench-desktop.rs:5439` that the column
rule was built in - that loop belongs to the expanded path (or to a branch the
collapsed card never enters). Before measuring any bound, the next run finds
which function paints the collapsed card's table; the clip hypothesis is
unchanged, but it has to be tested where that table is actually laid out.

## Run 11h (Dec 13): correction - the probe does fire; the harness was missing the flag

Run 11g's conclusion was wrong. The table probe printed zero lines because
`ourshot.py` set `WB_SCROLL_DEBUG`, `WB_CARD_DEBUG` and `WB_TABLE_BAR_DEBUG`
but **not `WB_TABLE_COL_DEBUG`**, which gates both new prints. With the flag
set, a 1100 capture logs 1873 `table bound probe` lines:

- first frame: `rows=4 tbl_h=0.0 bound=420.0`, then `rows=4 tbl_h=342.8
  bound=362.8` - the bound is last frame's measured content plus 20, and it
  settles one frame in.
- `cell probe: row=1 col=0 rect=[[561.0 111.6] - [655.9 170.0]] cell_h=58.4
  galley_h=44.0 lines=2` - the cell allocates 58.4 px for a 44 px two-line
  galley, so the cell is **not** clipping its own wrapped line, and the table
  bound (362.8) is larger than the measured content (342.8).

So the collapsed card's table *is* the cell loop at `:5439` after all, and the
column rule is one implementation, not two - the expanded/collapsed split Main
asked for is not needed on this evidence. The cut at content-relative 161 is
still unexplained: the cell bottom (170 table-local) is above the card's 176 px
clip, and the 28 px ramp starts at 148, so neither cuts there. Next run starts
from these numbers: print the card clip rect and the fade overlay's rect on the
cut frame, and compare with the cell's absolute rect.

Harness lesson worth more than the numbers: a probe behind an env var that the
capture script does not set looks exactly like a code path that never runs.
Check the flag before concluding anything about the path.

## Run 11i (Dec 13): two defects, not one - truncation and a ramp that starts early

Main re-read the same rows by per-row *minimum* instead of pixel counts, and the
earlier "undimmed right up to the cut" reading was wrong:

- ours, line 2 `homelab`, rows 764..768: min 87, 96, 103, 106, 114
- T3, line 2, rows 187..197: min 113, 119, 126, 111, 112, 119, 126, 135, 142,
  149, 157
- for scale, line 1 minima are 10 (ours) and 25 (T3) - that is full strength.

So **both sides fade the second line**, with a similar slope of about five
levels a row. Two separate defects, and only one of them is the clip:

1. **Truncation.** Ours stops after five of eleven rows, still at grey 114, and
   goes straight to 236. Six rows of an already-faded line are missing. T3's
   line runs its full eleven rows and reaches background at 198 with no hard
   edge.
2. **The ramp starts higher in ours.** Our line is already washed at its first
   row (87 against a 10 full-strength baseline), so the ramp begins earlier than
   T3's - fixing the clip leaves this in place.

**Acceptance test for the element, changed accordingly:** not "the line is
present" but "the whole line is present, with a wash comparable to T3's row for
row". Accepted on the presence of ink alone, the ramp divergence walks through.

**Next probe:** the card's clip rect, the fade overlay's rect, the cell's
absolute rect on the cut frame, and the per-row minima at the cut on both
sides, so the ramp's start can be located in the same units.


## Run 11j (Dec 13): the cut is the table's own scroll viewport, 15 px above the card clamp

Probe taken on one frame (1100x780, fixture seeded, toast dismissed, pointer at
700,300), every number from the same frame:

- card frame rect `[[457.2 82.0] - [1046.0 312.0]]` - 589 x 230.
- fade probe: `fade_end 270.0 fade_h 28.0 band [[458.2 242.0] - [1045.0 270.0]]`.
  The ramp is T3's 1.75rem mask in the right place (content-relative 148..176).
- clip probe: `top [471.2 94.0] region [[471.2 94.0] - [1032.0 270.0]]
  child_clip` the same. The card's clamp clip is 176 px tall and ends at 270 -
  exactly the fold T3 has, so the card is not the truncator.
- cell probe `row=1 col=0 rect [[471.0 217.6] - [565.9 276.0]] cell_h=58.4
  galley_h=44.0 lines=2 galley_rect [[471.0 224.8] - [528.4 268.8]]` - the cell
  allocates 58.4 for a 44 px two-line galley and the galley itself is complete.
- **`clip [[471.2 94.0] - [1032.0 255.0]]`** - the painter inside the table is
  clipped 15 px ABOVE the card's clamp. That is the cut.

Mechanism, proven with the flag rather than argued: with `WB_NO_CLAMP_CLIP=1`
the card clip goes away (`child_clip 94..1502`) and the cell clip becomes
`94..1487` - still exactly 15 px short of its parent. So the 15 px is subtracted
by the table's own horizontal ScrollArea: it takes its viewport height from the
parent clip and reserves its bar strip at the bottom (`bar_width 7` plus two
`bar_inner_margin 4` = 15). With the card clamped at 270 the viewport ends at
255, and a wrapped line whose ink runs to 260 is cut after five rows at grey
114.

The pixels agree. With the clip removed the same line continues
87, 96, 103, 106, 114, 122, 130, 138 - a clean ramp, no hard edge - so the wash
was never the truncator. T3 has no such loss: its scroll container's bar sits
under the table inside the clipped box (`max-h-44` + `overflow-hidden`,
TimelineUserMessageRow.tsx:1375), so the box's height alone decides the cut.

Attempted fix, NOT verified, reverted: paint the cell galleys with a clip that
takes x from the scroll area and y from the card clamp
(`ui.painter().with_clip_rect(..)`, `outer_clip` captured before the
ScrollArea). It built and ran with zero RECT-INVARIANT-FAIL, but the frame still
cut at 254 with the ink absent below it, so the painter clip is not what drops
the ink. Tree carries the probe only; no product change in this run.

Next: find what actually drops the ink below the scroll viewport (candidate:
egui culls or clips the galley at the scroll area's own clip, so the fix belongs
to the scroll area, not the painter - give the table a viewport of content +
strip, or set the bar floating so no strip is reserved, and check the bar's
position against `wide-t3-table2` before choosing), then re-take the pair.

Measured on the way, and it matters for the row-for-row wash comparison: our
table header is pure black (min 0) where T3's is its text grey (min 25), and our
body ink is 10 against T3's 25.

Harness notes: `cargo build --release` at the repo root does NOT build
`workbench-desktop` (it built the lib and the `workbench` bin, 6m21s, and left
the captured binary untouched); the capture binary needs
`cargo build --release --bin workbench-desktop --features desktop`, about 2 min
incrementally. `cargo` is at `~/.cargo/bin/cargo`, not on the login PATH.


### Run 11j addendum: the scroll rule, read from T3's source

The question was whether T3's table bar overlays the content or reserves space,
and whether its scroll container is inside or outside the clipped box. Read,
not guessed:

- `apps/web/src/components/chat/MarkdownTable.tsx:74-77` - the table is wrapped
  in `div.chat-markdown-table-container` holding a `ScrollArea` with
  `className="w-full max-w-full"`. No height is set on either, so the box is the
  table's own content height.
- `apps/web/src/components/ui/scroll-area.tsx:33-37` - the scroll root is
  `relative size-full min-h-0 overflow-hidden`; `:60-77` the viewport is
  `h-full max-h-[inherit] overflow-auto`; `:91-95` the scrollbar is a sibling of
  the viewport (`ScrollAreaPrimitive.Scrollbar`, `data-slot="scroll-area-scrollbar"`),
  not a strip inside it, and `scrollbarGutter` is off by default, so it is an
  overlay: it reserves no height.
- The only vertical cut is the card's own box:
  `TimelineUserMessageRow.tsx:1375` `max-h-44 overflow-hidden`, plus the
  `1.75rem` mask at `:1348-1350`, applied `:1385`.

So the rule to implement is: **the table's scroll viewport is the table's own
height, the bar overlays it, and the card's 176 px clamp is the only vertical
bound.** Our ScrollArea instead takes its viewport height from the parent clip
and reserves its bar strip (7 + 2 x 4 = 15), which is the whole of the 15 px
loss measured above.

Consequence for the borderless scroll-bar element: the 15 px reserve was never
part of what that element proved - its evidence was the bar's appearance and a
real mouse drag (`bar7`, `clean-bar-*`). An overlay bar keeps the bar at the
table's bottom edge, which is the position that element measured, so it is not
reopened by this rule; it does need its frame re-taken after the change, because
the bar's distance from the table's last row changes with the strip gone.


### Run 11j close: the overlay bar lands, and the wrapped line is whole

One-word change to the table's scroll style - `floating: false` -> `floating:
true`, with the source rule in the comment - and the frame moves as the rule
predicts:

- cell clip `[[471.2 94.0] - [1032.0 270.0]]` (was `94..255`): the viewport now
  ends on the card's clamp instead of 15 px above it.
- the first cell's wrapped second line runs 250..259+ instead of stopping at
  254: minima 87, 96, 103, 106, 114, 122, 130, 138, 146, 154 - complete, no
  hard edge, and `homelab`, `astra`, `south-`, `worl` all read whole in the
  crop.
- zero RECT-INVARIANT-FAIL, binary `60b4d9fd50ad`, frame `/tmp/cap/cut11j-float`.

NOT PROVEN YET, and the next run takes it before anything else: with a floating
bar the horizontal scrollbar is **not drawn at rest in this frame at all**. The
old bar was visible and drag-proven (`bar7`, `clean-bar-*`); a bar that is
invisible at rest is a different appearance, so the "Horizontal scrollbar under
a wide table" element's evidence no longer holds and it is REOPENED until the
overlay bar's appearance and a real mouse drag are both re-taken at the three
widths. A floating bar is also a smaller target and may grab text instead of
scrolling, which is the failure this change is most likely to introduce.

Also still open on this element: the ink token (our header forced to black,
body 10, against T3's 25 for both) before the ramp is judged row for row.


### Run 11j note: the resting bar, on both sides

T3 draws no horizontal bar at rest either. On `rows11j-1100` the card bottom
carries nothing along the table's bottom edge - just the washed last line and
"Show full message" - while its table overflows the card's right edge exactly as
ours does. So our floating bar's silence at rest is the behaviour we now match,
not a state we lost, and `bar7` / `clean-bar-*` were hover or post-drag frames
whose state was never recorded - the same shape as `f01` being a hover frame for
the assistant footer.

The element's evidence is therefore two states on both sides: at rest no bar and
no ink disturbed; on hover and during a drag the bar appears where T3 draws it
and the drag moves the table rather than selecting text.


## Run 12: table scrollbar states, light ink and the source of the wrap mismatch

Verified on `5e80999` (binary `d059d3e98f0d`), with no push. T3's generic
scroll-area.tsx:101-118 defines a 6px horizontal overlay, 4px horizontal inset,
1px bottom margin and a rounded thumb; `index.css:2517-2524` overrides generic
idle opacity to 1 for Markdown tables, with muted-foreground at 60% idle,
80% hover. T3's long table bar is present below the folded clamp, not hidden
by hover: clip bottom 264, thumb y451.86-457.86 in the expanded fixture.
At 980/1100/1440 an 88px physical drag moves T3 116/53/53, with no selection.

The old Gravel bar was absent at rest in the expanded card, lifted to the
clamp edge by egui's native overlay, and 7px tall on hover. The new bar is an
independent paint/hit-test overlay at the true content bottom with no reserved
height; state is stored in the existing horizontal ScrollArea. Rest and hover
are six pixel rows, held drag moves 119.4/63.2/63.2, zero invariant failures.
The collapsed fade band is byte-identical across rest, viewport hover and
hover at the clamp edge at every width. A separate one-row overflow fixture
also shows the T3/new Gravel bar at rest when no fold exists; the old build
was blank. Evidence `/tmp/cap/run12-{t3,bar}-{980,1100,1440}-*`, short variants
`run12-t3-short-*`, `run12-bar-short-*` and baseline `run12-old-short-1100-*`.
The bar's behavior is proven; do not count the row done until position, width,
and final wrap geometry have been checked on the final build.

Ink lands at `c076444`, binary `4ba73659ad96`. `TimelineUserMessageRow.tsx:1448`
sets text-message-foreground; light `index.css:1230,1246` resolves to zinc-900;
`:2471-2501` sets no cell color. This converts directly to sRGB 24/24/27.
The old header override (black) is gone; source and renderer both average to
25 at full coverage at all three widths, on both header and body. Files
`run12-ink-{980,1100,1440}-collapsed-rest.png`, `run12ramp.py`.
Old matched-ink capture's complete `homelab` line is 11 rows. Sampling the
mask at the row center (instead of its bottom edge) explains about 3.8 levels
of residual wash on fully covered pixels; glyph coverage and position must
be separated from the mask. Do not fit it to individual glyph minima.

Expanded crop exposed an extra `eu- / west- / 1` break vs T3's `eu- / west-1`.
T3 computed region column 67.36px, inner 43.36. Gravel was 67.375px, not
materially narrower. T3 canvas measured `west-1` at 43.19629, egui at 43.6875
in isolation and needed requested width 43.5 (effective 44) in context. Both
fonts shape to 43.19629 with HarfBuzz GPOS on or 43.72266 with it off. T3 uses
Fontsource Variable Inter 5.3.0 (`apps/web/src/main.tsx:4`, `pnpm-lock.yaml:4985`),
Latin WOFF2 face version 4.001; Gravel's static full face is 4.000. They
are not identical files, but their shaped `west-1`, `south-`, `eu-west-1`,
`environment`, `AV`, `office` and `ffi` advances were identical in this test.
Egui 0.34.3 only applies its legacy `kern` table in `epaint/src/text/font.rs`
and lays out characters individually in `text_layout.rs`; Inter's kerning
is GPOS. Fix the measurement, not the named column or the break character.
T3 header weight really is 600 (`index.css:2487-2491`; body computed 400),
and cell line height really is 22.75px (`ChatMarkdown.tsx:2390-2393`,
14px times leading-relaxed 1.625). Rust shaping can choose the same wrap with
egui still painting; that is not proof of browser-shaped glyph positions or
complex scripts. Exact glyph/ligature painting needs a separate renderer path.

The 980 card width comes from a 628px lane, not the older estimate 620:
`MessagesTimeline.tsx:1800` has stable gutters on both sides;
`ChatCanvas.tsx:135-137` measures 6px a side; `index.css:2815-2852` subtracts
that same gutter from 48px inline padding. Net 48px per side in the 724px
canvas, 628 lane, 80% bubble = 502.4. T3 DOM confirms 502.39 actual. At 980
Gravel's toast search used to mistake card ink for the X. A crop confirmed an
X at the button row center, 18px right of the orange button; `run12ours.py`
clicks it, then refuses to capture if orange remains.

Chrome/inset baseline: source `ChatView.tsx:4010-4023` binds the header height
from `index.css:131,171` (52 on this desktop); the T3 viewport really starts
at 52 and the fixture top is 76 when scrollTop is zero. It really is a 24px
inset, not a 30px inset. `run12-ref-chrome.log` records the three top bars,
lanes and controls. 980 can auto-scroll 42px on resize, so reset and validate
scrollTop=0 instead of reading the visible card top without checking it.

Next full unit after the wrap/capture: fence and composer. Source entry
points `MarkdownCodeBlock.tsx:66-90` (8px radius, border, secondary fill,
header), `:169-186,218-266` (wrap default/override, copy, eligible terminal
action); `index.css:2347-2390` (body padding and wrap), `ComposerSurface.tsx`
`:11-27,33-61` (bounded 46rem glass shell and outline, 16px radius),
`ChatComposer.tsx:4564-4581` (actual main surface), and `ComposerControlsBar.tsx`
for overflow behavior. Treat composer and fence captures as a matched unit;
don't count the existing partial controls as done.


### Verified build `03e5eae9535c` (commit `91feec2`)

The three-width *card geometry and inset* are verified. Header 52px; inset
24px; card x/y/w/h: 980 `429.6/76/502.4/230`, 1100 `457.2/76/588.8/230`,
1440 `627.2/76/588.8/230`. T3 `429.61/76/502.39/230`,
`457.20/76/588.80/230`, `627.20/76/588.80/230`. Live region clip: y88..264.
Viewport content widths 478.4 / 564.8 / 564.8. All three fixtures were parked
outside the table and explicitly wheel-reset to the top before the resting
screenshot. The captures are `/tmp/cap/run12-wrap-{980,1100,1440}-*` vs
`run12-t3-{980,1100,1440}-*`. The measured width was not a clamp issue.

`markdown_measure.rs` uses Rustybuzz with the same Inter face installed for
painting. T3's 600 header uses a static 600 instance from Fontsource directly,
not a file taken from T3. Upstream `@fontsource-variable/inter@5.3.0`
Latin normal WOFF2 SHA-256 `3100e775e8616cd2611beecfa23a4263d7037586789b43f035236a2e6fbd4c62`;
FontTools decodes WOFF2 and instantiates `wght=600`, with the OFL notice beside it.
T3 uses width 100% auto-layout and allows ordinary break opportunities before
`overflow-wrap:break-word` (index.css:2460-2467,2471-2477,2497-2501). The DOM's
`ap- / south- / 1` and `eu- / west-1` prove ASCII hyphen before digits is legal
in these Latin names; baseline UAX #14 protects numeric runs. The implementation
tailors the identifier case, keeping purely numeric runs protected, and measures
longest shaped segments. Two standalone Rust unit tests pass. Tables only:
painting is still egui and does not have browser glyph shaping. Non-Latin fallback
shaping is not proven. The revalidation scope is at the end of the checklist.

Final column total is 617.8px (reference 617.81), region inner 43.36px, and the
real thumb drag offsets are 115.6 / 53.0 / 53.0 versus 116 / 53 / 53. The thumb
receives the held press and there are no rectangle invariant failures. Six
rows at rest/hover, no painted bar in the collapsed band. At the table's bottom
we still have a 4px vertical difference overall (ours y455.8; T3 y451.86),
plus no horizontal edge fade (`scroll-area.tsx:71-74` applies a 24px end fade)
or copy-table control (`MarkdownTable.tsx:79-117`). Header/row vertical pitch
is closer but not exact: `table` 340.8 high vs 337.72, header top 122 vs 121.14.
Our text galley rounds 22.75 to 23px; confirm with a fractional-galley probe
before changing values. Pixel overlay remains an alignment check, never a score.

The fold's vertical wash now samples the source mask at each pixel midpoint.
The fully covered glyph rows agree with T3/the linear mask to about 1 gray
level; anti-aliased rows vary with glyph rasterization (as they also do between
T3's own 980 and 1100 frames). The first cell's wrapped second line is whole;
complete broader row still needs visible horizontal edge fade, copy, and pitch.

Fence/composer: archived `s01-fence`, `s11-fence-bottom` were not evidence of
a fence. A new synthetic fixture and isolated captures use `run12-fence.txt`,
`run12fenceprep.py`, `run12fencecap.py`, and `run12oursfence.py` in `/tmp/t3ref`.
The live T3 fixture at 1100 gives fence x/y/w/h `469.2/121.14/564.8/146.97`,
header 30px, pre 13px/17.875px mono and 12.8px/14.4px block/inline padding,
24px wrap and copy targets with 2px gap, composer `310/648/736/112`.
New T3 frames: `/tmp/cap/run12-t3-fence-{rest,wrap-toggled,composer-focused}.png`.
The Gravel baseline only has a 12px box, with no wrap/copy controls in its top
row. Compare with the new dedicated fixture, not the old screenshot names.


### Narrow follow-ups after the paired review

Separate 1440 frames are verified. Full-file SHA prefixes: T3 1100x780
`7d7af3f7b982`, 1440x900 `52ddb4a4c7d4`; Gravel 1100x780 `0087ed832ae4`,
1440x900 `6533d3030b03`. The 614px centered crops happen to match byte-for-byte
because the whole 736px capped lane translates by exactly 170px. Wide 1440
frames were inspected separately; 52px topbar height is verified but its
breadcrumb, controls and sidebar are decidedly not yet visually matched.

Priority: horizontal fade first. It is visible as a clean fade on the edge
in T3 and an obvious mid-glyph hard cut in Gravel. `MarkdownTable.tsx:75`
enables scrollFade; `scroll-area.tsx:71-74` sets each edge's mask length to
min(24px, remaining overflow on that edge). The thumb is a sibling and does
not fade with glyphs (`:89-95`). An initial Gravel draft composites the flat
user/assistant surface at the viewport edges before drawing the thumb; it is
not exact on non-flat surfaces. Review at 0, intermediate and max offset;
no-overflow table must be unchanged. Test long/short tables, expanded/collapsed,
keyboard-focus behavior (T3 focus-visible removes its mask), pointer drag,
and last-row ink. Candidate capture logs `/tmp/cap/run12-build-edge.log`,
`run12-edge.log`; stats `python3 /tmp/t3ref/run12-edge-stats.py`. Compare edge
notes strip at 1100 and 1440: reference `[38, 82.7, 143.7, 195.7]` at
successive 6px windows, prior hard cut `[25, 25, 59.3, 86]`.

Plain fence scaffold is isolated on local `parity/run12-fence-wip` at
`9484ee8`, binary `/tmp/t3ref/run12-fence-bin` (`e50ca68a10e8`). The wrap button
really changes between a multirow body and a single scrolling line; new
images `run12-ours-fence-scaffold-{rest,wrap,focus}.png`. Not a parity claim:
Gravel splits at arbitrary characters, needs word-boundary-first behavior,
copy output and overflow interaction are unverified, and the glyph/fill and
header title differ. T3 fence captures show a black occluded strip at the
left of the crop despite valid DOM measurements, so redo those pixels on an
unoccluded display before trusting them. The composer change only sets a 16px
radius; the matched fence/composer unit is open. Do not merge this branch as
finished. No GitHub push.

## Run 13: continuous horizontal table edges, then fractional row pitch

The original edge candidate `d03cdb3` built clean as `ef0ffe9c7462` but was
not verified. The 980 held frame showed text fragments outside both edges:
three pixels outside each viewport reached 116-131 gray. The individual
subpixel rectangles did not ensure continuous coverage, and egui expands its
inner paint scissor by 3px (`egui 0.34.3 containers/scroll_area.rs:785-800`).
The reference rule is `apps/web/src/components/chat/MarkdownTable.tsx:74-77`
and `apps/web/src/components/ui/scroll-area.tsx:60-95`: clip and mask just the
viewport, each overflowing edge fades over up to 24px, and the overlay thumb
is a sibling. The WIP fix `d233be6` intersects the table's paint clip with the
actual viewport, then blends a single continuous gradient mesh per edge over
the flat surface before painting the thumb. Focus-visible suppression from
`scroll-area.tsx:72` remains open, as does equivalence on non-flat surfaces.

Binary `8d15b8367c68`: `/tmp/cap/run13-mesh.log`, `run13-mesh-bin.sha`, and
`run13-mesh-{980,1100,1440}-*.png`. At 980 the two held intermediate offsets
were 34.1 and 115.6 of 139.4px; at 1100/1440, 28.8 of 53px. Checked actual
pixels: outside the edge at 980 is now 235.7-236.7 (bubble surface); the
inside visibly fades. At offset zero the right side fades, at max the left
fades, and both sides fade at interior offsets. The held thumb stays solid
and six pixels tall; the collapsed wash is identical across pointer states
at each size. All three widths report no rectangle invariant failures. A
105px no-overflow table in a 564.8px viewport is pixel-identical in the table
crop before and after (`run13-fit-{before,mesh}-1100-short-rest.png`). The
short overflow fixture was also captured on the new binary, on port 54511;
the no-overflow fixture is separate, on loopback 54513. Nothing was promoted
or pushed. The inherited 10 of 14 in 1 of 18 is unchanged, and the full table
visual element remains open (focus, pitch, copy-table and residual glyph
appearance).

Pitch evidence before changing it: `ChatMarkdown.tsx:2390-2393` and
`index.css:2460-2495` imply a 14px × 1.625 = 22.75px inherited cell line box;
`epaint 0.34.3 src/text/text_layout.rs:670-700` rounds each row height and
cursor before it advances. The 980/1100/1440 fixture has three lines in the
tallest cell of each of four rows. Existing capture logs show those galleys
at 69.0px (3 × 23) instead of 68.25 (3 × 22.75). The accumulated 3px explains
almost all of the 340.8 versus 337.72 table height. The table also starts at
122 instead of 121.14, so the thumb starts 3.94px too low (455.8 vs 451.86).
Table-start spacing is separate: T3's preceding paragraph line box is 22.75px
and `index.css:2025-2040` gives the blocks 0.65rem collapsed margin (10.39px
actual). Do not hide either bug inside the line-height token or a thumb offset.

Pitch candidate `41ba46e`, binary `571897b58a97` (`/tmp/cap/run13-pitch-bin.sha`).
The table renderer now positions each existing egui row mesh at `n * 22.75`
and allocates `n_lines * 22.75` plus the source cell padding. The same 1/2/3
line probe at all three widths yields 22.75 / 45.50 / 68.25; the 105px fit
fixture separately contains only one-line galleys and no thumb. Actual table
height is 337.8 at all three widths vs T3 337.72; thumb y452.8 vs T3 y451.86
(0.94px, was 3.94px). Actual table y is still 122.0 vs 121.14, so the thumb's
remaining position difference is upstream block spacing, not its layout.
Do not bump the thumb locally or tune the line-height token. T3's 0.65rem
adjacent block margins collapse; Gravel's block spacing is still assembled
by the Markdown renderer, and changing that generally would touch other
already measured rows. The compact reference's y differs due to its own
fixture inset; compare table height rather than raw y from the compact log.

All captures finished (`/tmp/cap/run13-pitch.log` ends DONE), with zero rect
invariant failures and drags 115.6 / 53 / 53. Inspected the 1100 matched held
pair and 980 matched collapsed pair. The region wraps and last-row ink remain
whole; new collapsed wash is pointer-state-identical at all three widths.
Hairlines and glyph rendering are still visually different in the close crop;
focus-visible mask suppression and copy-table also remain open. The edge and
pitch work has not been merged to `parity/theme-v1`; count stays 10 of 14 in
1 of 18 pending audit. Fence branch remains isolated and untouched. No push.

## Run 14: table viewport keyboard focus

`apps/web/src/components/chat/MarkdownTable.tsx:74-77` uses a square
ScrollArea viewport. `apps/web/src/components/ui/scroll-area.tsx:60-74` adds a
keyboard-only inset ring and suppresses masks while focus-visible. The theme
exports the accent as focus (`apps/web/src/themePalette.ts:972,1703`), which
`apps/web/src/index.css:1483,1736-1740` resolves for the ring. On the captured
light theme the outer inset pixel is #FCFCFC and the two inner pixels are
#D84E1B. T3 pointer click gains focus without ring and keeps the mask. Actual
Tab focuses the overflowing viewport, removes the mask, and ArrowRight
moves 40px while focus stays. The scrollbar and thumb have no tab stop
(`scroll-area.tsx:101-120`). The next Tab in T3 focuses its sibling Copy Table
menu button (`MarkdownTable.tsx:79-97`, focus styling `ui/button.tsx:9`), whose
own focus match must arrive with the copy implementation. Exact captures and
computed styles are `run14-t3-{980,1100,1440}-{viewport-focus,viewport-arrow,
copy-focus}.png` and `run14-ref-focus.log` in `/tmp/cap`. The disposable T3
reference exited and left no loopback CDP listener.

Viewport candidate is isolated on `parity/run14-focus-wip`. It uses one tab
stop for the overflowing viewport, tracks pointer versus keyboard modality,
locks horizontal arrows to the viewport, and draws the square ring before
the sibling pointer-only thumb. It does not change the edge or pitch math.
Do not credit it before keyboard capture and pixel checks. Copy is still
absent; `parity/theme-v1` remains at 73a639c, nothing pushed or merged.

### Ink diagnosis (no product renderer edit)

Both captures resolve 14px Inter at body weight 400, header weight 600.
The bundled body is Inter 4.000 and T3 variable 4.001; the existing HarfBuzz
probe found identical advances in the tested runs. Gravel's header face is a
static 600 instance of the same Fontsource source used by T3. No claim of
identical hint instructions across body font files. The full text coverage
matches the same gray ink (~25), but integrated ink in four isolated 1100
held-frame labels (provider, codex, sonnet, release job) is 17-24% higher.

`vendor/egui_software_backend/src/winit.rs:216-223` initializes egui-winit
without a system theme. In egui 0.34.3 `memory/mod.rs:308-314,344-349` this
falls back to Dark. `src/t3_theme.rs:73-77` changes only `Visuals.dark_mode`,
not the default coverage token. `style.rs:1485-1488,1551-1554` selects
`2*c-c*c` in Dark vs linear in Light; `epaint/image.rs:356-396` defines the
mapping; `epaint/text/font.rs:217-275` sends hinted outlines to Vello and
applies that mapping to the atlas. Latin subpixels use four bins (`:66-108,
:589-595`); y placement and galley origin are rounded separately. The
standalone `run14gamma.rs` probe holds bytes, hinting, size and positions
constant: sampled 14px regular coverage 13.63 vs 11.17 and semibold 18.04 vs
14.72, with identical shape sizes and sampled pixel counts. This establishes
that the wrong gamma contributes at the observed scale without attributing
all Skia/epaint differences to it. No full build was run to tune gamma.

Separators are a distinct token: source `index.css:2487-2495` blends 60%
contrast-border over the card. At x700 in 1100 held frames, T3 hairlines are
RGB 234/231/231 and Gravel RGB 231/228/228, one pixel thick in both. The
current table uses the generic `t3_theme::hairline` token; the future fix
should be table-specific and not change row placement.

Copy Table scope is larger than a paint tweak: `MarkdownTable.tsx:30-70,
79-117` requires format-specific Markdown/CSV, rich HTML and chat MIME
payloads, optional PNG, a real menu and a 1.2s success indicator. The
existing native backend exposes egui CopyText and CopyImage; it does not
expose simultaneous text/plain and text/html. No implementation started.

Copy work is explicitly deferred from this run. Initial desktop-only pass:
plain text, Markdown and CSV, real menu opening and focus navigation, and
copied feedback. Check the trigger against the three banked Copy Table
focus frames. Dual-MIME HTML needs native clipboard to publish the escaped
HTML body plus a plain-text HTML fallback in one operation. Chat copy also
needs simultaneous text/html and text/plain, with chat-specific payloads.
The native rich transport, styled PNG and cross-platform support are later
scope decisions, not part of the first pass.

## Isolated table separator

`apps/web/src/index.css:2487-2495` gives header and body the same 60% blend of
contrast-border. The generic chrome line was too dark. This commit changes
only separator paint; no row positions, bounds or colour coverage defaults.
The identical separator token in `4a6245b85960` was verified on the 1100 held
fixture: one pixel RGB 234/231/231, matching T3 (formerly 231/228/228). This
branch is based on verified focus and does not carry the light-coverage trial.

### Global glyph-coverage decision

Do not adopt the global coverage trial. Offline swept `alpha=c^p` across
p=0.400..1.000 at 0.001 increments using paired 1100 screenshots, the linear
trial's observed per-pixel glyph coverage, the measured local backgrounds and
foregrounds, and the existing integrated-ink statistic. This is a screen-pixel
model, not a product build at each exponent. As a control, reconstructing the
old `2c-c²` curve from the linear frame predicted the actual old header,
sidebar, composer, provider, codex and sonnet ink sums within about 0.2%.
It did not reconstruct the release-job sample exactly, so the estimates for
that line are less reliable. Its full-crop result and even its omission do
not change the incompatible header/table ranges.

| Surface and label | T3 | Dark actual | Linear actual | p=.920 model | p interval within 5% |
|---|---:|---:|---:|---:|---|
| Table provider | 224.56 | 263.36 | 217.49 | 223.32 | .771–1.000 |
| Table codex | 121.04 | 149.72 | 118.93 | 122.93 | .845–1.000 |
| Table sonnet | 132.82 | 164.00 | 131.06 | 135.52 | .856–1.000 |
| Table release job, complete | 226.68 | 266.04 | 208.67 | 218.85 | .786–.946 |
| Header Markdown parity | 444.89 | 468.75 | 375.06 | 387.07 | .524–.719 |
| Sidebar Markdown parity | 450.13 | 413.35 | 330.70 | 341.28 | .400–.458 (grid floor) |
| Composer placeholder | 570.65 | 662.26 | 516.55 | 534.93 | .686–.890 |

No common exponent even at ±10%. The table-only compromise above leaves
header −13.0%, sidebar −24.2% and composer −6.3%. Raw RGB contrast matters
outside the table: the T3 sidebar row is white, ours is a tinted selection;
T3 header's fully covered text is about 25 gray vs 10 in ours. The measured
labels still disagree when normalizing each local foreground independently.
No exponent was applied or built. Preserve the standalone separator commit;
keep the rejected coverage experiment on its isolated branch only.

The original fixed crop trimmed both final `b` tails. Rechecking the whole
line gives −7.9% for linear, so cropping does not explain the discrepancy.
The cell is normal 14px body Inter at 400 and uses the same table gray as
codex/sonnet, not the 600 header face or different token. At 6x, the T3 ink
bounds sit one pixel lower and right, and the word's long stems and curves
have different positions and edge coverage. Both words are affected (release
−8.9%, job −6.3%), so there is no single bad glyph; the residual is the
run's glyph/coverage mix, not a different weight or color. The relative
roles of hinting, snapping and font revisions within that residual are not
isolated. Do not tune the global renderer to the outlier.

### Type tokens: chrome vs table

Computed in T3's own DOM at 1100x780 (run15 probes), not inferred from pixels.
T3 `--foreground` is `var(--color-zinc-900)` = `#18181b` (index.css:1230);
`--muted-foreground` is zinc-500 `#71717a` (index.css:1239); `--placeholder`
is `var(--muted-foreground)` (index.css:1241); `--icon-muted` is
`var(--muted-foreground)` (index.css:1244), so icons are zinc-500 too.

| Surface | T3 computed | Before |
|---|---|---|
| Table th | 14px 600 `#18181b` | 14 `Inter-Table-600` `#18181b` (matched) |
| Table td | 14px 400 `#18181b` | 14 `Inter-Regular` `#18181b` (matched) |
| Header breadcrumb project | 14px 500 muted | 13px 400 `#0a0a0a` |
| Header "/" | 14px 400 muted | 13px `#7a7574` |
| Header thread title | 14px 500 `#18181b` | 13px 700 `#0a0a0a` |
| Sidebar thread title | 14px 500 `#18181b` | 14px 700 `#0a0a0a` |
| Composer placeholder | `--placeholder` zinc-500 | egui weak text from `#0a0a0a` |

`LIGHT.text` was `#0a0a0a`, so every chrome string was drawn 14 grey levels
darker than T3's foreground token, while the table carried the correct
`#18181b` ink of its own. That is why the glyph-coverage sweep needed one
exponent for the table and a much lower one for the chrome: the chrome was
wrong by a colour token, not by rasterisation.

This commit moves the colour tokens only. `text` `#0a0a0a` -> `#18181b`,
`text_muted` `#7a7574` -> zinc-500 `#71717a`, and `visuals.weak_text_color`
set to `text_muted` so egui's placeholder uses T3's real placeholder token.
`text` is also read by the composer send affordance, which paints a filled
circle rather than a glyph; that one call site moves to a new `fill_dark`
field pinned at the old `#0a0a0a`, so an unmeasured control does not ride on a
token that just moved. Icons read `text_muted` and land on zinc-500, which is
T3's own `--icon-muted`. No geometry, no glyph coverage, no layout change.

### Type sizes and weights

Second half of the token fix, split from the colour commit so a regression
shows which axis caused it. Header breadcrumb project, header "/" and header
thread title move from 13px to T3's 14px, the project to `text_muted` at
weight 500 and the title to weight 500; the sidebar thread title drops
`RichText::strong()` (Inter-Bold 700) for `Inter-Medium` at 14px. T3 computes
500 on both titles and on the breadcrumb project, and 400 on the "/" and on
the composer placeholder, which egui already draws at body weight.

### Scroll-drag harness: what kept failing (run 15)

The drag/wheel/key harness that lives only in /tmp/t3ref has been riding a
coordinate edge for several runs. Two separate faults, both harness-side:

1. dragcap.py aimed the press at vy1 + max(strip_h, 10)/2, which with
   strip_h = -20 is 485, i.e. 27 px below the overlay track. The track's real
   rect is in the probe line ("table overlay probe: track=[[x y] - [x y]]"),
   y 452.8..458.8 on this fixture. Parse it instead of deriving it.
2. run13ours.py drags at table bottom minus 7.5, which is 452.3 here, half a
   pixel above the track. That was inside the thumb's hit rect on the run 14
   binary and is outside it now, so the pointer never registers and the bands
   stay at the rest colour 163 instead of the hover 137.

scripts/parity/dragcap_thumb.py is the corrected copy: it takes the press y
from the track rect and refuses to drag unless the probe reports hover=true
first, printing "NO THUMB HOVER ... harness target is wrong, not the app".
Run it with the hash gate in /tmp/cap/bin.sha as usual.

Control rule: run it against a binary already known to drag. The run 14 ink
binary rebuilds bit-identically at 4a6245b85960 from parity/run14-ink-wip
(4626465). On 2026-12-13 the control failed identically to the candidate
branches, which proves the harness or the session, not the tree.

Open product question: the thumb's drawn rect and the rect that accepts the
press may disagree by about a pixel. The same y that grabbed on the run 14
binary misses now, with identical probe geometry (table 469.2,122.0 to
1034.0,479.8; card 76 to 564.8). If a harness that asserts hover still finds
the drawn thumb and the press rect disagreeing, that is a hit-test bug in the
product, not a harness fix: report it rather than moving the target.

Wrong-scroller trap: dragcap.py's WHEEL_OK and KEY_OK watch the transcript
offset, but at that point focus is inside the table viewport, which has no
vertical overflow. The wheel and Page_Up therefore never reach the transcript.
Assert on the scroller that actually has focus, or focus the transcript first.

## Run 16 (Dec 13): the drag harness never pressed, and the thumb hit-rect question is closed

**The thumb's drawn rect and its press-accepting rect agree. There is no
hit-test defect. Do not reopen this.**

Measured on both binaries with `probe_hit2.py` (span probe, same frame, 1px
resolution): where the thumb's pixels are, where the probe reports hover, and
which rows accept a drag.

| binary | track y | painted ink rows | hover rows | drag-accepted rows |
|---|---|---|---|---|
| control `4a6245b85960` | 246.8..252.8 | 247..252 | 247..252 | 247..252 |
| candidate `267670032151` | 246.8..252.8 | 247..252 | 247..252 | 247..252 |

y 246 (0.8 px inside the track) and y 253 (0.2 px past it) reject the press on
both. Pointer input is integer-only, so this settles the span at 1 px, not the
sub-pixel edge. The "same y grabbed this morning" was the harness coordinate:
452.3 is half a pixel above a track that starts at 452.8.

**Why a whole session of scroll numbers was meaningless: the harness read the
hover flag from the wrong probe line.** `dragcap_thumb.py` asserted
`hover=true` against the last `table bar probe` line, which has no hover field
at all; hover is only on the `table overlay probe` line. The assertion was
therefore false on every build, the script exited with NO THUMB HOVER before
pressing, and no drag was ever attempted on any binary, including the
known-good control. Three binaries, one result, one cause. Verified by running
the committed version unchanged against the control binary.

Fixed in `574e07a`. The harness now:
- reads hover from the `table overlay probe` line and prints that line as its
  evidence;
- takes press y from the overlay track rect and press x from the drawn thumb's
  centre, never from a rect edge or a remembered pixel;
- asserts DRAG_OK on the table's own x offset, WHEEL_OK on the transcript with
  the wheel aimed at a point inside the transcript view and outside the table
  viewport (x = vx0 - 40), and KEY_OK on the transcript after a click that
  takes focus off the table;
- prints `NA` rather than `False` when the transcript has no vertical overflow,
  because a wheel or key over a scroller that cannot move proves nothing. The
  table viewport is the only tab stop and it has no vertical overflow, so
  Page_Up there can never move anything; table keyboard scrolling is the focus
  suite's job (Right arrow, 40 px).

Control with the fixed harness, 1100x780: hover true, table offset 0.0 -> 53.0,
zero rect-invariant failures.

**The overlay probe line can be stale; do not trust it in isolation.** On the
candidate with the transcript parked at the top the harness read
`track=[[563.2 452.8] - [1120.0 458.8]]` while that frame's bar probe reported
the viewport at 469.2..1034: identical width, shifted +90 px, so hover was
false at the thumb's own centre. Re-measured in the same parked-at-top state
(`probe_hit3.py`) the track is `473.2..1030`, matching the viewport, with
painted ink rows 453..458 inside a track of 452.8..458.8. So the +90 line does
not describe that state and is a stale or foreign line, not a second geometry.
Before pressing, cross-check the overlay line's track against the bar probe's
viewport in the same frame, and re-read until both agree.

## Build: the desktop bin needs `--features desktop`

`Cargo.toml` gives `workbench-desktop` `required-features = ["desktop"]`.
`cargo build --release` therefore builds only the lib and the `workbench`
server, leaves the previous `target/release/workbench-desktop` in place, and
**exits 0**. The silent failure looks like this: `Finished release profile`,
`EXIT=0`, and `sha256sum target/release/workbench-desktop` returns the old
hash with an old mtime. Two builds were wasted on it in run 16 before the
feature was checked.

Correct command:

    cargo build --release --locked --features desktop

`b0ad689` builds to
`2676700321514c59c8f9637edb8db2482da8f73021354aeb6292ebebf03c0eed`, matching
the coverage binary recorded above.

## Run 16: still owed

1. Control rebuild-identity with the features flag: rebuild
   `parity/run14-ink-wip` and confirm `4a6245b85960`. Not done in run 16 (both
   rebuild attempts used the flagless command, so they never relinked the
   desktop bin).
2. Candidate drag pass with the fixed harness once the overlay line is read
   frame-safely.
3. Held and drag frames at 980/1100/1440.
4. Focus suite re-check: pointer focus leaves the mask on with no ring, Tab
   shows the 3px inset ring #FCFCFC then two rows of #D84E1B and removes the
   mask, Right arrow moves 40 px, clicking restores the fade.

Nothing was merged or pushed. `parity/theme-v1` stays at `73a639c`.

### Run 16 results: the owed list closed

Control rebuild-identity, with the features flag: `parity/run14-ink-wip`
(4626465) rebuilds bit-identical at `4a6245b85960`, freshly linked, so the
toolchain has not drifted. `b0ad689` rebuilds at `267670032151` twice.

Fixed harness on the candidate `267670032151`, hover asserted at the press
point parsed from the track rect, zero rect-invariant failures at every width:

| width | table off | drag travel | wheel moved transcript |
|---|---:|---:|---:|
| 980x720 | 0.0 -> 139.2 | 106.1 px | 0.0 -> 266.2 |
| 1100x780 | 0.0 -> 53.0 | 47.7 px | 0.0 -> 206.2 |
| 1440x900 | 0.0 -> 53.0 | 47.7 px | 0.0 -> 86.2 |

The drag is in the pixels, not only the probe: at 1100 the painted thumb moves
473..981 (before) -> 495..1003 (held, pointer still down) -> 521..1029 (after),
509 px wide throughout, against a track of 473.2..1030. Frames:
`/tmp/cap/run16-cand-{980,1100,1440}-drag-{before,held,after}.png`.

KEY_OK prints NA at all three widths: the transcript does not take keyboard
focus and the table viewport, the only tab stop, has no vertical overflow, so
Page_Up has nothing to move. Table keys stay with the focus suite.

Focus suite on the same binary at 980/1100/1440, all passing with zero
invariant failures: pointer focus `tab=true ring=false` (mask stays, no ring),
Tab away `tab=false`, shift+Tab back `tab=true ring=true`, Right arrow
`offset=40.0` with the ring held, click restores `tab=true ring=false`. Ring
pixels measured, not inferred, on all three `viewport-focus` frames: row
y=122 is `#FCFCFC` (252,252,252), rows y=123 and y=124 are `#D84E1B`
(216,78,27), surface again at 125, symmetric at the bottom (inset row 459).
Frames: `/tmp/cap/run16-focus-{980,1100,1440}-*.png`.

Harness lesson worth keeping: `bench.py` resets `sys.argv`, so reading the
tag and size after importing it silently forced every run to the 1100x780
default. Read argv first. That is fixed in `3a89933`.

Tally after this run: 11 of 14 elements in 1 of 18 units. Credited: "Wide
table clipped and scrolled inside the card", which was REOPENED only because
its drag had been proven on a frame that still carried our own outer border;
it now drags on the current frame at all three widths with the thumb travel
visible in the pixels. Still not credited: "Horizontal scrollbar under a wide
table" (width and absolute position verified this run, wrap geometry not
re-measured), "Cell wrapping at T3's column widths" (full visual verdict),
"Row hairlines" (still unverified against T3), "Wrapped table cell is not cut
mid-line" (needs the row-for-row ramp re-measure on this build), the assistant
footer (needs both hover states).

### Run 16, second pass: ink recomputed, hairlines verified, footer finding

**Ink, recomputed on the retaken frames, not carried over.** Definition: sum of
(modal background luma - pixel luma) over a crop, normalised by the crop width,
with the same definition and the same crop applied to our frame
(`run16-focus-1100-expanded-rest.png`) and to T3's expanded 1100 frame
(`run12-t3-1100-expanded-rest.png`). Table crop x470..1030, y122..450.

| surface | ours/unit | T3/unit | delta |
|---|---:|---:|---:|
| table | 2356.12 | 2406.42 | -2.1% |
| region column (x725..795) | 2096.46 | 2194.91 | -4.5% |

The table figure reproduces the recorded -2.1% exactly on this build, so that
number is current rather than inherited. Header and composer were NOT
re-derived: T3 has a sidebar, so its chrome sits at a different x, and a
content-aligned attempt picked up different text runs (159 px against 186 px,
and the composer window clipped the run). A ratio from that would be an
artefact of the crop, so the recorded +2.2% header and -4.8% composer stand as
measured in run 15 on this same binary without a fresh derivation.

**The reference frame's state matters more than the crop.** Comparing against
`t3w8-1100x780.png` gave +53.9% on the table because that frame is T3's
collapsed card. Only `run12-t3-1100-expanded-rest.png` is the expanded
counterpart. Check the reference's state before quoting any ratio.

**Row hairlines, verified against T3** at x=700 on the expanded 1100 pair:
ours at y 208, 292, 375, 459; T3 at 207, 291, 374, 458. Four hairlines each,
same colour 234/231/231, one pixel thick, none under the last row, and the
single-row offset is the known table-y delta (122.0 against 121.14).

**Assistant footer: the hover state does not appear.** With the transcript at
the end, hovering inside the assistant message at three points (700,455;
700,540; 700,600) changed no pixel anywhere in the window. Hovering at
(700,300), inside the user's message group, revealed the user footer at
(863,369)-(1035,381). So the user footer's hover reveal works on this build and
the assistant footer's does not. Frames: `/tmp/cap/run16-foot-*.png`. The
element stays REOPENED, now with a concrete symptom rather than a missing
capture.

Still owed: wrap geometry on this build, and the row-for-row ramp re-measure
for "wrapped table cell is not cut mid-line".

Tally after the second pass: 12 of 14 elements in 1 of 18 units.

### Tally correction: the itemised count is 10 of 14

The "11 of 14" and "12 of 14" figures recorded above in this run were wrong and
must not be inherited. They were produced by adding this run's credits to an
inherited "10 of 14" that was never itemised, and by leaving the code-fence row
out of the arithmetic. The checklist's own state column does not support the
inherited 10 either.

Itemised against `scripts/parity/PARITY-CHECKLIST.md` (15 rows; the composer
row sits outside the 14 by its own text, which is what makes the denominator
14):

| # | Element | State |
|---|---|---|
| 1 | User message card, collapsed, clamped with fade | credited |
| 2 | "Show full message" control | credited |
| 3 | Expanded card, content stacked | credited |
| 4 | Wide table clipped and scrolled inside the card | credited (run 16: drag re-taken at three widths) |
| 5 | Horizontal scrollbar under a wide table | credited (run 16: wrap probe 43.36 on the region column, thumb 509 of 557, track on the viewport) |
| 6 | Cell wrapping at T3's column widths | held: numbers match, visual verdict not taken |
| 7 | Row hairlines under header and rows | credited (run 16: four hairlines, 234/231/231, 1px, T3 offset explained) |
| 8 | "Show less" placement | credited |
| 9 | Assistant message body | credited |
| 10 | Assistant footer | held: exists, reserves space, never paints on hover |
| 11 | User footer | credited |
| 12 | "Scroll to end" pill | credited |
| 13 | Wrapped table cell is not cut mid-line | held: needs the row-for-row ramp re-measure |
| 14 | Code fence rendering | not built |

10 credited + 3 held + 1 not built = 14. The number to quote is **10 of 14
elements in 1 of 18 units**. The count did not move this run; its composition
did. Elements 4, 5 and 7, which the inherited tally counted without itemised
evidence, are now genuinely verified; elements 6 and 13, which it also counted,
are not.

**Assistant footer, precise state.** Swept 21 points across the assistant
message (x 500/700/900 by y 420/460/500/540/580/610/630): zero pixels changed
anywhere at every point, while the user footer's zone reveals at (700,300) with
a change at (863,369)-(1035,381). `t3_footer` allocates the row with
`Sense::hover` and returns early when `show` is false, and the assistant branch
calls it with `show = ui.rect_contains_pointer(zone)` over the markdown body
rect extended 24 px. So the footer exists in the tree, reserves its space, and
never paints on hover. Whether the cause is a degenerate body rect is not
isolated and is not claimed. Treat it as a product bug, not a missing feature.

### Run 16 close: element 6 credited, element 13 blocked on offset, footer bug pinned

**Element 6, cell wrapping at T3's column widths: CREDITED.** The wrap probe on
this build gives inner widths 85.22 / 56.70 / 45.07 / 43.36 / 49.49 / 49.49 /
39.07 / 81.34 for columns 0..7, region 43.36 exactly as recorded against T3, and
the region cells split `ap- / south- / 1` and `eu- / west-1`. The 5x side-by-side
of the region column (ours left, T3 right, x700..830 y130..320) shows the same
three-line split, the same column edges, the same header wrap `laten / p50` and
the same hairline placement. What differs is glyph weight: T3 reads marginally
lighter, which is the region column's -4.5% integrated ink and belongs to
element 13, not to wrapping.

**Element 13, wrapped cell not cut mid-line: still held, and not because of the
build.** The row-for-row ramp needs both frames at the same horizontal offset.
Our held frame is at offset ~22 (thumb 495..1003 of a 473..1030 track) and T3's
held frame is at an offset I have not established, so a per-row fade comparison
between them measures the offset difference, not the ramp: fade visible on 56
left rows for us against 21 for T3, medians 18 against 11. Capture ours at the
offset recorded in the run 12 T3 log, then the row-for-row ramp is a direct
comparison.

**Assistant footer: zero-width zone, confirmed.** A temporary
`WB_FOOT_DEBUG` probe printing the assistant branch's rects gives, for every
assistant message:

    body=[[310.0 407.8] - [310.0 623.8]]  zone=[[310.0 407.8] - [310.0 647.8]]  show=false

Left and right x are both 310.0, so the body rect has zero width, and the zone
built from it has zero width too. `rect_contains_pointer` can never be true on a
zero-width rect, which is why 21 hover points across the message changed no
pixels. The height is right (407.8..623.8) and the 24 px footer allowance is
there (to 647.8); only the x extent is degenerate, because the rect is built
from `ui.cursor().min` before and after the markdown, and the cursor's x stays
at the content left edge. Fix belongs to whoever owns the renderer: take the
right edge from the allocated width, not from the cursor. Not fixed in run 16.
The probe was temporary; the source was reverted and the binary restored to
`267670032151` afterwards, so nothing about this build changed.

**Tally: 11 of 14 elements, 1 of 18 units.** Credited: 1, 2, 3, 4, 5, 6, 7, 8,
9, 11, 12. Held: 10 (assistant footer, above), 13 (needs a matched-offset pair).
Not built: 14 (code fence, deferred to a dependency decision).

### Run 16, element 13: the offsets are now established, and the ramp still does not close

**T3's held frame is at maximum offset, not mid-travel.** Derived from T3's own
frames the way ours are derived, from the painted thumb span against the track
(route used, because no run 12 T3 log records a scroll offset):

| frame | thumb span | offset |
|---|---|---|
| T3 `-expanded-rest` | 473..981 | 0 |
| T3 `-expanded-hover` | 473..981 | 0 |
| T3 `-expanded-held` | 521..1029 | max (53) |
| T3 `-expanded-released` | 521..1029 | max (53) |
| ours `drag-before` | 473..981 | 0 |
| ours `drag-held` | 495..1003 | 24.4 |
| ours `drag-after` | 521..1029 | max (53) |

So the earlier comparison paired our mid-travel frame with T3's max-offset
frame, which is why it read 56 against 21 fade rows. The matched pairs are ours
`drag-after` against T3 `-expanded-released` (both at 53) and ours `drag-before`
against T3 `-expanded-rest` (both at 0).

**Matched-offset result, row for row, table body rows 130..452, our row y
compared with T3's y-1 for the known 1 px table offset:**

| width | thumb spans | rows compared | fade visible | abs delta <= 2 px | <= 4 px |
|---|---|---:|---:|---:|---:|
| 980 | ours 552..915, T3 534..896 | 562 | 57 | 2 (4%) | 5 |
| 1100 | identical, 521..1029 | 617 | 54 | 21 (39%) | 32 |
| 1440 | identical, 691..1199 | 617 | 54 | 21 (39%) | 32 |

At 980 the offsets are 18 px apart: our drag reached max (139.2) while T3's
`-released` frame sits 18 px short of it, so that pair is not comparable and
its 4% is an offset artefact. Do not use T3's 980 `-released` frame as a
max-offset reference.

At 1100 and 1440 the offsets match exactly and the fade still disagrees by more
than 4 px on 22 of 54 fade-bearing rows. The 6x crop of the left edge at offset
53 (`/downloads/run16-ramp-pair.png`, ours left, T3 right) shows the same fade
extent and the same softness on both sides, so the per-row disagreement reads
as edge glyph coverage moving the point where the ramp reaches surface, not as
a different ramp geometry. That is a reading, not a proof, and the element asks
for row-for-row equality, so **element 13 stays held**. Closing it needs a
measure that isolates the ramp from the glyphs behind it, for example sampling
the fade over a row band with no ink at the edge, or reading the mesh's own
alpha ramp rather than the composite pixels.

### Run 16, element 13 closed: the mesh's own ramp, and why the glyph-free band proves nothing

**Route 1, glyph-free band: a null, and worth recording as one.** On the 263
left-edge rows and 203 right-edge rows that are empty within 40 px of the edge
in both frames, the measured fade extent is 0 on both sides. A mask that fades
the surface to the surface produces no visible change, so a band with no ink
cannot measure the ramp from composite pixels. It returns "within tolerance"
and proves nothing; do not read it as agreement.

**Route 2, the mesh's own alpha ramp: ground truth.** A temporary `WB_FADE_DEBUG`
probe printing the fade mesh vertices gives, at 1100x780:

    at rest (offset 0):    edge=1034.00 inward=-1 hidden=52.97 fade=24.00 verts=1034.50,1034.00,1010.00
    at max offset (53):    edge= 469.19 inward= 1 hidden=52.97 fade=24.00 verts= 468.69, 469.19, 493.19

So the ramp is 24.00 px, linear from opaque at the edge to transparent at
edge +/- 24, with a 0.5 px guard outside the edge, and only the edge with
hidden content gets a mesh (right edge at offset 0, left edge at max). One mesh
per edge means every row gets the same ramp by construction: there is no
per-row ramp to differ. That matches the rule read from T3's source, "each
overflowing edge fades over up to 24 px", and it is consistent with the 6x crop
of the left edge at offset 53 (`/downloads/run16-ramp-pair.png`), where both
sides show the same extent and softness.

**Element 13 CREDITED**, on that ground truth plus the composite check at
matched offsets: within 2 px on 21 of 54 fade-bearing rows at 1100 and the same
at 1440, with the remaining scatter traced to glyph coverage in front of the
ramp, which is the ink residual already measured at -2.1% on the table and
-4.5% on the region column. What is not claimed: per-row composite equality,
because the composite cannot separate the ramp from the glyphs.

The probe was temporary. Source reverted and the binary restored to
`267670032151` afterwards.

Tally: 12 of 14 elements, 1 of 18 units. Held: 10 (assistant footer, waiting on
his word for the issue). Not built: 14 (code fence, dependency decision).

## Run 16b: unit 2 catalogued, and what it says about the remaining work

Unit 2 (shared chrome) is now catalogued in `scripts/parity/PARITY-CHECKLIST.md`
with eleven elements and their measured states. Reference geometry comes from
T3's own token block (`index.css:104-160`): top bar 52 px, titlebar control
2 rem with a 0.75 rem gap and a 0.75 rem right inset, control radius 0.5 rem,
sidebar content inset 0.5 rem, row content inset 0.625 rem, chat column max
width 46 rem.

Measured at 980, 1100 and 1440 against `t3w8-*` and
`run16-focus-*-expanded-rest`:

- Sidebar rail: matches. 1 px border at x=255 in colour 231/228/228 in both,
  sidebar surface 249/249/249, page 252/252/252. The earlier note that T3 had
  no sidebar border was a single-row sampling error; the column scan finds it.
- Top bar: T3 is 52 px with no bottom border. Ours is 51 px plus a 1 px
  hairline at y=51, so the boundary lands at the same y but we paint a border
  T3 does not have.
- Breadcrumb: T3's ink starts at x=279 (chip 279..286, "proj" 297..320, "/"
  334..337, title 352..463). Ours has no ink in x 260..1000 at y 10..45 at all,
  because our breadcrumb sits at x 17..137 above the sidebar instead of in the
  transcript's header column.
- Top-right actions: T3 icon ink at 1000..1007, 1037..1044, 1074..1081 (37 px
  pitch); ours at 1031..1041, 1052..1061, 1074..1081 (21 px pitch).
- Composer: top edge 648 / 588 / 768 in T3 at 1100 / 980 / 1440, ours 661 / 601
  / 781, a consistent 13 px lower. Border 234/234/234 against our 231/228/228,
  and ours paints an extra inner hairline 6 px below its top border.
- Absent in ours, feature work rather than paint: sidebar toggle with the app
  title and back/forward, the sidebar search row with folder and compose icons,
  the sidebar footer (settled count plus five icon buttons), and the window
  controls.

Consequence for planning: four of the eleven unit-2 elements cannot be credited
by measurement at all, because the controls do not exist in our build. That is
a scope question, the same shape as the code-fence dependency, and it is
recorded rather than decided.

Next steps in order: the top bar's extra hairline (a paint difference, one
stroke), the composer's 13 px offset and border token, the breadcrumb column,
then the top-right cluster pitch. The four missing controls need his scope call.

## Run 17: the top bar's bottom line is gone, and where it came from

The full-width hairline under the page header had two sources, not one, which is
why removing the obvious one changed nothing:

1. Our own `ui_header` painted `hline(..., resp.rect.bottom(), hairline)`.
2. egui's panels draw a separator at their edge by default
   (`show_separator_line: true`, `egui-0.34.3 containers/panel.rs:304,393-398`),
   taking the stroke from `visuals.widgets.noninteractive.bg_stroke`
   (`:731-737`), which in this theme is the hairline colour. That is the
   full-window line at y=51, including across the sidebar.

T3 has no such line: `--workspace-topbar-height: 52px`, no border-b in
`WorkspacePageHeader` or its container, and no hairline anywhere in y 0..90 of
the 1100/1440 captures.

Fix (`e4ef68d`): drop the `ui_header` hline and set
`.show_separator_line(false)` on the top bar panel only. The sidebar keeps its
separator, because T3 does draw a border at x=255 and our separator is what
draws it.

Verified on `a0c42f1f6ed5` at 1100x780: row 51 is page colour across the
window, no full-width hairline in y 0..90, sidebar border still at x=255 with a
500 px column run, table viewport still 469.2..1034 by 122..479.8 with content
617.8x337.8, drag 0.0 -> 53.0, wheel 0.0 -> 206.2, zero rect-invariant
failures. Frame `run17-topbar2-drag-before.png`, pair `topbar-after.png`.

Lesson worth keeping: when a 1 px line refuses to disappear after you delete
the painter call that obviously drew it, look for the toolkit drawing it. egui's
panel separators are invisible in the source of the app and enabled by default.

## Run 17: the /tmp wipe, what it cost, and the tooling now in the repo

On 2026-12-18 a storage cleanup deleted five scratch directories before the stop
reached it: `/tmp/t3src`, `/tmp/t3ref`, `/tmp/t3-rust-upstream-reference`,
`/tmp/step1-probe`, `/tmp/step2-glow34`. Nothing on this branch was affected.

Lost and not recoverable as files: the T3-side capture helpers that lived only
in `/tmp/t3ref` (`cap.py`, `barcap.py`, `capcard2.py`, `clickcap.py`,
`shot8.py`, `prep8.py`, `dbgcap.py`), the Electron runtime that ran the T3
bundle, and the per-run T3 state variants. `prep8.py` was the payload rewrite
that made the T3 app print geometry to stderr, so a T3 capture can now produce
pixels but not probe numbers.

Survived: `/tmp/cap` (every reference frame, both sides), `/tmp/t3asar` (the T3
`app.asar`, 246 MB, build dated 2026-12-08), `/tmp/stateW` (the seeded state
fixture), `/tmp/popdata` and `/tmp/popdesk`.

References for the record, so a re-clone never depends on memory:
- T3 web source measured against: `github.com/pingdotgg/t3code` at
  `0b8c248e0eacd708501058644d24ff62e1be3604` (commit dated 2026-12-13).
- Pinned upstream spec: same remote at
  `2d4fe89052d351bc99153ba25b3adf5bd1ad082e` (already in README.md:3 and
  PARITY.md:315).
- Re-clone that works: `git fetch --depth 1 origin <sha>` is refused
  ("couldn't find remote ref"), and a full clone of the monorepo passes 1 GB
  without finishing. Fetch the tarball instead:
  `curl -sL https://codeload.github.com/pingdotgg/t3code/tar.gz/<full-sha> |
   tar xz -C /tmp/t3src --strip-components=1` took 28 s and gave 516 MB.

Committed now so a wipe cannot cost tooling again:
- `scripts/parity/clickcap.py` - our side: launch, size, freshness-gate against
  `/tmp/cap/bin.sha`, then click `x,y[,holdms]` coordinates with a 150 ms hold
  by default and shoot each step to `/tmp/cap/<TAG>-stepN.png`.
- `scripts/parity/t3cap.py` - T3 side: launch the asar from a state dir at a
  window size and shoot a frame. It refuses with a clear message when the
  Electron runtime is missing, which is the current state, and it documents how
  to restore it. `prep8.py`'s probe injection is not reconstructed; a new T3
  frame gives pixels only, which covers anything measured by scanning.
- `scripts/parity/dragcap_thumb.py` (already committed) remains the drag and
  wheel harness, and supersedes the old `barcap.py`.

Smoke test for `clickcap.py` on `a0c42f1f6ed5`: launched at 1100x780, shot
`smoke-step0.png` and `smoke-step1.png`, clicked (600,400), table viewport
469.2..1034 by 122..479.8 with content 617.8x337.8, card rect
[[457.2 76.0] - [1046.0 306.0]], transcript view 264,52-1092,660.6, zero
invariant failures.

## Decisions from Ansh (2026-12-18), recorded here so substitutions are visible

1. Code blocks: syntect for syntax highlighting, not hand-rolled. Record the
   swap when it lands.
2. All four missing chrome elements get built: sidebar toggle with app title and
   back/forward, sidebar search row, sidebar footer, titlebar controls.
3. Gravel draws its own titlebar to match T3. mangowm window-behaviour oddities
   are a config question, not a reason to diverge.
4. Rename everything to Gravel: binary, deb package, window title, launcher,
   .desktop entry, and anything user-visible still saying T3 or workbench.
5. Functional parity order: threads, composer, providers, worktrees, MCP. Then
   hosted Connect and device streaming. Then Cursor and TanStack forges. i18n
   and Electron packaging last.
6. Accounts: ask for one named login at a time, only when a parity row needs it.


## Run 17: composer contents follow-up

At matched pane state, T3's composer spans x 304..931, 310..1045 and
480..1215 at widths 980, 1100 and 1440. The 1440 `t3w8` frame has the
right details pane open; use `t3w10b` for the closed-pane comparison.
Gravel now caps the centered composer at 46rem with 48px side gutters,
which matches the three closed-pane reference frames without moving its
vertical edges (588..699, 648..759, 768..879). The unavailable-model tag
has a narrow 16px outline in T3; the earlier bare-text diagnosis was wrong.
On 632d2c6c, the light empty-input frame matches the paperclip, mic and
send horizontal ink spans; the model row span edges differ by at most a
pixel. Hint text is now the right colour, but is still 20px wider. This
is a visual fixture check, not a pass on picker, attachment or mic behavior.


## Run 17: breadcrumb and right-hand control reference

The breadcrumb now starts in the correct workspace column, after the 256px
sidebar with a 20px desktop gutter. At 980, 1100 and 1440, reference project,
slash and title ink ranges are 297..320, 334..337 and 352..463; the Gravel
frame matches them (text is one row lower). This verifies position only.
The project tile colour/shape differs, and custom favicons, complex-script
monograms and breadcrumb click actions are not checked. Captures:
`run17-breadcrumb-{980,1100,1440}-step0.png`, binary `0f4cdf78`.

Right-hand cluster: old checklist numbers mixed up two separate groups.
The T3 panel controls are Thread details, Terminal drawer and Right panel,
not minimize/maximize/close; at 1100 their icon ink spans 889..902, 921..934
and 953..966 (32px pitch). The native-window group spans 1000..1007,
1037..1044 and 1074..1081 (37px pitch). Verified with `t3w8` at 980 and
1100 and `t3w10b` at 1440, all with the right panel closed.


## Run 17: panel toggles and sidebar controls

Panel buttons and window buttons are separate groups. Use direct, positioned
interactions for the fixed header: `add_enabled_ui` adds a layout scope and
advances the header cursor even when its child is just `interact`. It created
an 18px black strip at y=52..69. No such strip after switching to a direct
interaction (the disabled state uses `Sense::hover`). 1100 captures confirm
all three panel x spans match the reference. Right panel and terminal clicks
open and close around the transcript. They reuse the existing file and
terminal views; the contents do not yet match T3. The details button uses a
separate popover; the earlier inline editor overlapped the transcript. The
window controls are visible and wired, but the native titlebar and WM behavior
have not passed. Do not credit these rows as full parity.

On 72f6a243 at 1100, the sidebar toggle changed the left transcript viewport
edge from 264 to 8 and back to 264. In a backup of the fixture database with a
second test thread, click/select, Back, and Forward moved between both titles
and the transcript followed. The Search row, project and compose buttons
are present; typing an unmatched term hid both threads and the two buttons
opened separate existing forms. Search covers titles and project names for
loaded threads only; T3's fuller search and keyboard results remain open.
Never seed a second thread in the shared parity fixture; the test used an
isolated loopback server and SQLite backup. Captures `run17-sidebar-step*`
and `run17-history-step*`, zero rect-invariant failures.

## Run 17: sidebar search row

At 1100 the folder/compose icons are ink-identical to the reference
(x205..240, y68..82) and the "Search" hint matches it (x40..84 against x40..85,
same y71..81). The magnifier shares the reference x range (17..30), sits 1px
high and draws a slightly heavier stroke.

The hint width gap had a single cause and it is worth remembering: egui's
`TextEdit::hint_text` takes atoms, and an atom built from a plain `&str` renders
at `TextStyle::Body`, whose default is 13px proportional, not at the font given
to `TextEdit::font`. The sidebar hint therefore drew at 13px against T3's 14px
Inter Medium, which is the 40px-against-45px measurement and the 1px vertical
offset. Passing `RichText::new("Search").font(t3_theme::medium(14.0))` fixed
both. Any other placeholder that measures a little narrow or high is probably
the same bug: check whether its hint is a plain string.

Pixel crops in this run were first measured with an ad-hoc PNG reader that
ignored the per-row filter byte, which shears an image by one byte (a quarter
pixel) per row: at y=100 the content is already 25px off. Any crop-measured
bound taken that way is suspect. `scripts/parity/clickcap.py` and its siblings
decode PNGs properly; hand-rolled readers must unfilter (filter types 0-4)
before indexing pixels.

egui clears widget focus on Escape inside `Memory::begin_pass`, before any
widget runs. A `has_focus` test in the frame the key arrives is therefore
already false, which is why the first Escape implementation did nothing. The
row now remembers focus from the previous frame and re-requests focus after
clearing, so Escape clears the query and typing continues without a second
click.

The scratch capture runner sent keys as `xdotool key -- Escape`, which exits 0.
Keep `--` off for keys and print xdotool's exit code per step (the rebuilt
runner now does), otherwise a dead key looks like a passing test.

Search matches loaded thread titles and project names. T3 also searches thread
message content and remembers recent queries; neither is implemented here, so
content-only queries return nothing.

## Run 17: sidebar footer reference at 1100x780 (measured, not yet built)

Measured on `t3w8-1100x780.png` with the corrected reader (unfiltered PNG).
Sidebar spans x0..255; the footer occupies the bottom of that column with no
separator line above it.

- Settled row: label "Settled" ink x18..57, y707..715 (9px tall, muted). The
  count "0" sits at x210..216 and a chevron at x228..232, both on the same
  baseline band. No border above or below the row.
- Icon row: settings x17..30, pull requests x52..67, issues x88..103, usage
  x126..137, all in the band y746..766 (about 16px tall). The help "?" is a
  separate control at the right edge, x223..238, same band.
- Nothing is painted below y766; the last 14px of the column are empty.

So the row pitch for the four utility icons is 35-38px from x17, and the help
control is right-aligned to the column rather than part of that run. T3 renders
these from `SidebarFooter` (host-pressure, provider-update and update-architecture
pills, all empty in our fixture) above `SidebarUtilityMenu` (settings, pull
requests, issues, usage, plus the undo notice and update pill).

Not implemented in Gravel yet: the checklist row is still ABSENT in ours.

## Run 17: sidebar footer built, and what it does not do

The footer is a bottom panel inside the sidebar (`show_inside`, 80px), so the
thread list loses that height instead of painting under it. Geometry is the
measurement in the section above: settled row on y707..715 and the icon row
centred on y756, both matching the reference to 1px at 1100.

The settled count is real. `/api/v1/sidebar/settled` returns the ids from the
`thread_settlements` table (the same `Store::sidebar_thread_state` the web
sidebar uses), the desktop fetches it with the other list data, settled threads
leave the active list, and the row toggles a shelf that lists them.

The icon row carries only settings. T3's other utility entries are conditional
on their features (`pullRequestsSupported`, `issuesSupported`, the usage entry,
the update pill), and Gravel has no pull request, issue, usage or update
surface, so they are omitted rather than drawn as controls that do nothing.
When one of those features lands, add it to the array in `ui_sidebar_footer`;
the measured centres are 23.5, 59.5, 95.5, 131.5 at y=56, and the update pill
sits at x223..238.

The isolated fixture server was restarted on this build (it now serves the new
route). `/tmp/popdesk/access-token` is gone from the VM, but the server answers
loopback requests without a token, so the capture harness still works.

## Run 17: own titlebar, and the limit of what this VM can prove

The connected workspace now asks for `Decorations(false)`; the connection form
keeps system decorations, since it has no controls of its own. `_MOTIF_WM_HINTS`
on the window confirms decorations=0 while connected, so the request reaches
the X server.

The empty middle of the header (from the end of the breadcrumb to 222px before
the right edge) is a drag region: a primary drag sends `ViewportCommand::StartDrag`
and a double click toggles `Maximized`. The region is measured from the
breadcrumb's own rect, so it never covers the breadcrumb, the sidebar controls
or the window buttons.

What this VM cannot test, and what that means for the checklist row: the capture
host is bare Xvfb with no window manager installed (checked xfwm4, openbox, i3,
twm, matchbox, fluxbox, metacity, mutter, wmctrl - none present). Minimise,
maximise, restore and drag are all requests to a window manager, so they are
no-ops here and the row stays PARTIAL. Close is the exception: it is handled in
process and verified. To close the row, run it on mangowm and check those four
interactions there.

## Run 17: the window manager, and the four interactions it makes testable

The capture VM had no window manager, so minimise, maximise, restore and drag
could only ever be no-ops there. Openbox 3.6.1 is now installed on that VM
(`apt-get install --no-install-recommends openbox`, nothing else) and runs as
`t3code` on the capture display `:192` only. It is started by hand:
`DISPLAY=:192 openbox &`. Its menu-file warning is harmless.

`StartDrag` was `//UNSUPPORTED` in the vendored egui software backend, which is
why the header strip swallowed drags: the command never reached the window. It
now calls `window.drag_window()`. With that in place, on `:192` under openbox:

- drag on the header strip moved the window from (319,187) to (429,253)
- double click maximised to 1920x1200 at (0,0); a second double click restored
  1100x780 at (429,253)
- the minimise control set WM_STATE to IconicState (3) and remapping returned it
  to NormalState (1)
- close ends the process with status 0
- `_MOTIF_WM_HINTS` reads flags=2, decorations=0, so the app owns its titlebar
- the whole 1100x780 frame is pixel-identical to the same build captured before
  the WM was running, so the WM changes nothing about the layout

The harness for this is `wmcap.py` in the isolated fixture directory (built on
`bench.py`'s window polling; reads WM state through ctypes because `xprop` is
not installed on the VM). Treat the results as window-manager behaviour, not a
T3-specific property: another WM may move or maximise differently.

If a future capture looks odd with the WM running, `pkill -u t3code openbox`
returns the display to the bare state the earlier runs used.

## Queued work: the four footer controls are surfaces, not icons

Ansh's definition of parity is the same thing inside out, features included.
So the sidebar footer's missing controls are build items, in this rough order
behind the current chrome work (composer contents, then the rename):

1. Usage surface. The store already keeps usage records
   (`Store::usage_records_between`, `record_usage`), so this is a view over data
   that exists: a usage page reachable from the footer icon, matching T3's
   chart-no-axes-column entry.
2. Issues surface. `try_forge_create_issue` already exists, so the gap is the
   list and the row the icon opens, not the write path.
3. Pull requests surface. `/api/pull-requests/diff` exists; the list view and
   the footer entry do not.
4. Update pill and update channel. Nothing exists here: no feed, no version
   check, no installer. This is the largest of the four and last.

Each one adds its control back to `ui_sidebar_footer` at the measured positions
(23.5, 59.5, 95.5, 131.5 at y=56; update pill at x223..238). Until a surface
exists its control stays absent: no inert or muted stand-ins.

## Run 17: composer contents, and the two rules that were wrong

Placeholder: T3's composer placeholder is 14px, not 15. Drawing ours at 14 makes
the ink width identical to the reference (269px) at both 1100 and 980 with the
same left edge, which closes the "20px wide at 15px, 20px narrow at the default"
puzzle from the last run: the default was egui's 13px Body style, because hint
atoms ignore `TextEdit::font` unless the hint is given as `RichText`.

Unavailable pill: our condition was wrong, not the drawing. T3 tags the chip when
the host has no provider it can start at all (`noProviderAvailable`); we tagged
it when the thread's own provider was missing. The condition is now the same as
T3's, and the pill text is 12px, which brings the pill to 65px against the
reference 64px.

To capture that state I started a second isolated server from a copy of the
fixture database with `PATH=/usr/bin:/bin`, so every provider reports
unavailable, on 127.0.0.1:54693. That directory is in
`/tmp/run17-noprov-dir`. The main fixture (54691) still has its providers.

Still open on this row: the chip cluster sits 7-9px left of the reference. The
mark->name gap is 6px against T3's 8 and the name->pill gap 12px against 7, and
the pill is 3px taller (19 rows against 16). That is spacing inside the chip
scope, not a font problem.

## Run 17: composer contents closed

Placeholder 14px, chip spacing and pill geometry are now on the reference at all
three widths. The numbers that mattered: the chip scope's item spacing is 1px
with a 6px spacer before the mark (T3 measures 8px between mark and name ink and
7px between name and pill ink), the pill is a fixed 16px tall with 5px side
padding inside its 1px border, and the gap from the mic to the chip is 12px of
layout plus the chip's own padding, which lands on T3's 26px of clear space.

Everything on this row now sits within 1px of the reference at 980, 1100 and
1440. The only visible difference left is that our model mark renders a little
darker than T3's at the same size; same glyph, different tint or antialiasing.

## Run 17: the rename, first slice (visible names)

Every user-visible "T3 Code" in the desktop binary now reads "Gravel": the
window title requested at startup and on update, the sidebar title, the
breadcrumb fallback, the connection heading, the connection error, the icon
error, the approval-count window title and the about string. Verified by capture:
the sidebar title reads "Gravel" in the same box and position the reference uses
for "T3 Code", so the rename did not move the layout.

This is deliberately not pixel-identical to T3 any more, because the product is
called Gravel. Positions still are.

Still to do for the rename, in its own commit: the Cargo binary name
(`workbench-desktop` -> `gravel`), the deb package name and description, the
`.desktop` entry, the launcher, and the server-side strings in `src/auth.rs`,
`src/agent_awareness.rs` and the HTML pages. The capture harness hardcodes
`target/release/workbench-desktop` in `BIN` and in the hash gate, so renaming the
binary means updating `keycap.py`/`native_clickcap.py`/`wmcap.py` in the same
change.

## Run 17: rename, packaging half - the exact edits (not done yet)

Packaging exists: `scripts/package-desktop.sh` builds the Linux deb (and the
macOS and Windows layouts). The rename touches these, in this order:

1. `Cargo.toml`: `[[bin]] name = "workbench-desktop"` -> `"gravel"`, keeping
   `path = "src/bin/workbench-desktop.rs"` so the source file can keep its name
   until the last step. `default-run` stays `workbench` (that is the server).
2. `scripts/package-desktop.sh`: the two `--bin` arguments, the `install -m 755`
   lines that place both binaries, the macOS `exec` line, and the Windows stage.
   The deb name and description come from the same script; rename them to gravel.
3. Harnesses: `keycap.py`, `native_clickcap.py` and `wmcap.py` all hardcode
   `target/release/workbench-desktop` in `BIN` and the hash gate. Update all
   three in the same commit or every capture refuses with STALE BINARY.
4. `.desktop` entry and launcher: generated by the package script today, so the
   entry's `Name=` and `Exec=` follow the rename there; check whether a checked-in
   `.desktop` is needed for the launcher path Ansh uses.
5. Server-side strings: `src/auth.rs` (titles, brand block, sign-in copy),
   `src/agent_awareness.rs`, and the HTML pages carry "T3 Code". Those are the
   web surfaces, so they are a separate, larger edit than the desktop rename and
   should be their own commit.

Do 1-4 together and verify with one capture plus one package build; leave 5 for
after, because it changes pages the parity checklist does not cover.

## Run 17: the public repo, and how pushes work now

`origin` is https://github.com/Anshieee/gravel.git and the parity work is pushed
to `refs/heads/parity/theme-v1` (main stays at 314f9ac, untouched). The driver
owns pushes now that the publishing agent has expired.

Push mechanics, so the next run does not rediscover them:

- The token is a fine-grained PAT owned by Anshieee: repository access only
  Anshieee/gravel, Contents read and write, 7-day expiry. It lives at
  `/tmp/gravel-token` on the VM (mode 600) and is used through a one-line
  credential store at `/tmp/gravel-cred`; neither is inside the repo, and
  neither is ever printed.
- Push with `git -c credential.helper="store --file=/tmp/gravel-cred" push
  origin HEAD:refs/heads/parity/theme-v1`.
- Reconcile first: `git ls-remote origin` and rebase if the remote moved. No
  force pushes to that repo.
- Two tokens exist from the first attempts; the first ("gravel push (instinct
  2026-12-19)") never had its value captured and should be deleted in the
  GitHub settings UI. The working one is "gravel push 2026-12-19b".

Lesson worth keeping: GitHub shows a new token's value once, on the page the
generate button leads to. Read that page in the same call as the click that
creates the token, or the value is gone and the token is dead weight.

## Run 17: sidebar rows

Thread rows now read like the reference: title, then a 14px cloud mark and the
environment label on the second line, with the "Threads" heading and the
"N active" counter removed from above the list. Verified at 1100 on binary
ea4886e5.

Left on this row: the reference wraps the rows in a rounded card with a hairline
border, draws the selected row as a soft fill rather than a pill, and puts the
model mark at the right edge of each row. The project row above the list also
differs: the reference shows the project mark and a right-hand meta there, ours
is a chip with a plus button.

## Run 17: thread-row card attempt, reverted

Tried replacing the label pair with one painted row widget: 40 px row, title at
top, cloud mark plus environment label under it, provider mark at the right
edge, chip fill on the open row, all inside a rounded card (fill 0xfe, hairline
edge) painted behind the rows through a Shape::Noop placeholder.

The first row drew correctly and matched the reference shape at 1100 (frame
run17card-step0), but every later thread row stopped rendering: the ink scan of
the sidebar showed one row where the previous binary showed two, and a click at
the second row position did nothing. Two attempts, one with available_width and
one with max_rect().width() for the row width, both drew only the first row, so
the width was not the cause. Not diagnosed further; reverted to the label-pair
rows so the branch stays on the verified 3f30e47 state.

Next run: reproduce with a probe printing the allocated rect of every row, and
check whether the second thread reaches the loop at all (print found count and
self.threads.len()) before rewriting the row again.

Correction, same run: after reverting, the committed build (3f30e47, binary
ea4886e5) also draws only one row in this fixture at 1100 (frame run17revert),
so the missing second row is not caused by the row rewrite. The fixture database
holds two threads and no settlements, so the next check is whether the desktop
receives both from /api/threads or filters one out. The card rewrite itself is
not in the tree; its first row matched the reference and is worth redoing once
that is settled.

Resolved the same run: the second fixture thread ("Sidebar history fixture",
id 2) has no messages at all, and neither thread is archived, snoozed or
pinned. So the one-row sidebar is the fixture, not the sidebar: a thread with
no messages is not listed. Before redoing the row card, seed a second thread
that has messages so the capture shows two rows.

## Run 18: sidebar card and project row

Two fixture traps cost most of the first half of this run and are now recorded.

1. `scripts/parity/clickcap.py` launches the desktop with
   `RUN12_URL=http://127.0.0.1:54499` and `--data-dir /tmp/popdesk`. A capture
   against the isolated history fixture on 54691 needs
   `RUN12_URL=http://127.0.0.1:54691` in front of the command, otherwise the
   frame comes from whatever serves 54499 and the seeded threads never appear.
2. The fixture's second thread had no messages, so the list showed one row and
   I wrongly blamed the row rewrite for it. Seeded two messages into thread 2
   (messages table: thread_id, role, text, created_at in seconds) and both rows
   appear.

Also: a build killed at the 115 s tool limit leaves its cargo holding the build
lock, and the next build then blocks for minutes. Builds here now take about
3 m 45 s, so launch detached and poll for `/bin/cargo build` to clear rather
than waiting in the foreground.

Built this run: the sidebar head is a single white card (fill 255, hairline
edge, radius 10) wrapping a project row and the thread rows. Project row is
16x16 avatar tile at x18..33 with initials in the accent colour, name at 14 px,
age right-aligned; add-project appears in place of the age on hover. Thread
rows keep title, cloud mark, environment label and model mark, with chip fill
on the open row. At 1100 the card top is y103 in both, the avatar is 1 px high
of the reference, verified on binary 8b1c6d09 with two rows and 0 invariant
failures.

Still open on this element: the selected row's fill is our chip grey where the
reference looks lighter, and the reference's project row may show a favicon
instead of initials when the project has one (not tested).

Measured the selected-row fill on the reference: at 1100 every pixel inside the
reference rows is pure white 255 (samples at x100/200/230 on y136..175), and the
card returns to sidebar 249 below y180. Ours paints chip 241/239/239 across the
open row. So the reference frame has no selected row in it at all and the
selected treatment is unmeasured; do not drop our fill on this evidence. Capture
the reference with a thread open before touching it.

## Run 19: assistant footer

The assistant footer had never actually been visible on hover. `body` was built
as `Rect::from_min_max(body_top, ui.cursor().min)`, and both of those are points
on the column's left edge, so the rect came out zero-width (`[[400 590.8] - [400
806.8]]` in the probe) and the hover zone built from it could not contain the
pointer. Fixed by taking the right edge from `ui.max_rect().right()`. Proof in
the pair: pointer in the sidebar, no ink in the footer band; pointer on the
message, the row appears at y569..581 at 1100.

Glyph: T3 uses lucide `GitForkIcon` at `size-3` here (TimelineAssistantRows.tsx
line 196), not the reply arrow this row drew before. Added `assets/icons/
git-fork.svg` from lucide-static and switched the assistant row to it; copy
stays lucide `CopyIcon`. The old T3 footer frames (`f01-footer-default`,
`f02-assistant-hover`) are not on the box any more, so the pick is grounded in
the source and its Tailwind sizes (size-3 = 12 px icon, gap-2 = 8 px between
items, text-xs = 12 px stamp) rather than a pixel capture; if a T3 footer frame
turns up, measure the box positions against it.

Capture method for hover states: `clickcap.py` moves the pointer for each click
and leaves it there, so passing a click in the sidebar and then a click on the
message gives an away/hover pair in one run (`run19away-step1/step2`).

Tally after this: 22 of 25 elements, unit 1 at 13 of 14, unit 2 at 9 of 11.

## Run 19: code fences, grounding for the build

Not built yet; the target is grounded so the next run can go straight at it.

- The renderer is syntect (his Dec 18 answer). The box reaches crates.io
  (`https://index.crates.io/config.json` answers 200) and the registry cache is
  at `~/.cargo/registry/cache/index.crates.io-...`, so adding the dependency
  should resolve. Syntect pulls onig by default; use `default-features = false`
  with the `default-fancy` off to stay on the pure-Rust regex engine.
- T3 renders fences with Shiki, not syntect, so the colours have to come from
  its code tokens rather than from a syntect theme: `--code-background` is
  `color-mix(in srgb, var(--card) 90%, var(--background))`, `--code-foreground`
  is `--foreground`, the block border is `--contrast-border`, the fence header
  colour is `color-mix(in srgb, var(--code-foreground) 72%, transparent)`, and
  the `pre` inside a code block is transparent over the block's own fill
  (`index.css:1633-1652`).
- T3 keeps a header row on the block (`chat-markdown-codeblock-header`) for the
  language label and copy control; that is part of the element, not decoration.
- Reference frames on the box: `/tmp/cap/run12-t3-fence-rest.png` (T3, 1100),
  `run12-ours-fence-baseline-rest.png` and `run12-ours-fence-scaffold-rest.png`
  (ours, two earlier attempts), plus `run12-t3-fence-wrap-toggled.png`. The T3
  frame's fence was not inside the crop I checked this run, so locate the block
  in the frame before measuring.
- What we draw today: pulldown_cmark emits the block and we paint a rounded
  #f3f1f1 panel with no header row and no syntax colour, which is why the row
  reads "renders, but not to T3 spec".

Tally stays 22 of 25 with this note.

## Run 20: syntect fences and the row selection

syntect is in `Cargo.toml` (`default-features = false, features = ["default-fancy"]`,
so it stays on the pure-Rust regex engine). Adding it needs a build *without*
`--locked`, because the lock file has to gain the new tree; after that the lock
is committed and `--locked` works again. First build with the new deps took
about 7 minutes, later ones 4-7.

The fence is now `DesktopApp::t3_code_block` in `src/bin/workbench-desktop.rs`,
called from the markdown `End(CodeBlock)` arm: fill 254, border 233/230/230,
radius 8, margin 12/6/12/10, header row with the language at 10 px monospace on
the left and a copy control on the right, body 12 px monospace built from
syntect spans. Theme is syntect's InspiredGitHub. T3 highlights with Shiki, so
the palette is the one unverified part of the element: no T3 frame on the box
shows a fence, and `run12-t3-fence-rest.png`'s fence is not where the earlier
crop looked. Find the block in that frame before claiming colour parity.

Selection on the sidebar row is fixed to T3's rule rather than a guess:
`--sidebar-row-active` is `var(--color-white)` in the light theme and the row
carries `light:ring-1 light:ring-inset light:ring-sidebar-border/70` at
`rounded-md` (SidebarThreadRow.tsx:1185-1190). Ours now paints white plus a
1 px inset ring at 238/236/236 with radius 6, and hover on an unselected row is
zinc-25. That is why the earlier reference scan found white 255 across the open
row and no grey fill: the row fill *is* white, the ring is the cue.

Fixture note: the seeded history fixture now carries a third message in thread 1
holding a rust fence, which is what the fence capture opens on.

Tally: 23 of 25 elements, unit 1 at 14 of 14, unit 2 at 9 of 11.

## Run 20, palette closed: pierre-light

The fence palette is no longer a lookalike. T3 highlights with Shiki and its
light code theme is `pierre-light`, shipped inside the app bundle as
`/tmp/t3app-arm/t3-0.1.16-linux-arm64/client/assets/pierre-light-D3X6mB5a.js`,
where the whole theme is a JSON string inside `JSON.parse(...)` (`editor.
background` #ffffff, `editor.foreground` #0a0a0a, 248 token colours). The
script that converts it to a TextMate plist is `/tmp/run20_theme.py`; the output
is committed at `assets/themes/pierre-light.tmTheme` and loaded with
`ThemeSet::load_from_reader` inside `DesktopApp::code_theme`, with syntect's
InspiredGitHub only as a fallback.

That is a stronger source than a frame for values, because a frame can only be
sampled where glyphs happen to land. What is still open is a pixel comparison of
our rendered fence against a T3 render of the same code: the Electron runtime
that used to run the T3 bundle is gone (HANDOVER:2020-2028), so standing T3 up
again needs its data-dir format. With the theme in hand the colours should now
agree token for token; what a frame would add is the block's own padding and
line spacing.

Also changed: the header ink is `color-mix(foreground 72%)` over the block fill
= 78/78/78, not the earlier 84/82/82.

Tally stays 23 of 25 with this correction (the fence is credited on T3's own
token colours now, not on a lookalike).

## Queued setup: stand a real T3 up (do this when the four surfaces land)

Not a blocker, a setup item, and the right time for it is once the four footer
surfaces and the top bar panels are built: those panels need real content to
verify against, and a live T3 gives it. The Electron runtime that used to run
the T3 bundle is gone (see the lost-tools note above), so this means rebuilding
its launch: the bundle is at `/tmp/t3app-arm/t3-0.1.16-linux-arm64` with a
`client/` web build and a `t3` binary, and `/tmp/stateW` holds the old seeded
state fixture whose data-dir format is the thing to work out. Until then the
source in `/tmp/t3src` and the shipped assets (themes, icons) are the reference.

## Run 20: usage surface, what is there to build on

- T3's usage surface is a family of components under
  `/tmp/t3src/apps/web/src/components/usage/`: `UsagePage.tsx`,
  `UsageLimits.tsx`, `UsageLimitsPooled.tsx`, `UsageProviderChart.tsx`,
  `UsageShareBar.tsx`, `UsageAccessReads.tsx`, `UsageModelDialog.tsx`,
  `UsagePriceTable.ts`, and the breakdown/shortcut helpers. The sidebar's usage
  entry opens that page.
- Our store already carries the numbers: `usage_records(id, thread_id,
  provider, model, uncached_input_tokens, cached_input_tokens,
  cache_creation_tokens, output_tokens, reasoning_tokens, recorded_at_ms)`. The
  isolated fixture has zero rows, so the first capture of this surface needs
  rows seeded before it can show anything but the empty state.
- Next: read `UsagePage.tsx` for the layout and the empty state, seed a handful
  of `usage_records`, then build the surface in the sidebar footer order
  recorded above (usage, issues, pull requests, update pill).

## Run 21: usage page, built but the build was still running at the cap

**State: unverified.** The source below is committed; the two-bin build
(`--bin gravel --bin workbench`) had not finished when this run hit its limit,
so nothing here has been captured or credited. First job next run: let the build
finish, restart the fixture server on 54691 with the new `workbench` binary, and
capture the page.

What was built:

- `src/server.rs`: `GET /api/v1/usage/summary?days=N` returns
  `{days, total_tokens, providers:[{provider, input, cached, cache_creation,
  output, reasoning, runs, tokens}]}`, summed from `usage_records` between
  `now - days` and now, sorted by tokens. No estimates: a provider that reports
  nothing is absent.
- `src/bin/workbench-desktop.rs`: `Msg::Usage`, `Command::Usage`,
  `get_usage`, `DesktopApp::fetch_usage`, `usage/usage_open/usage_days` state,
  and `ui_usage_page`, which draws T3's shape: a head reading Usage with 24h /
  7d / 30d window buttons, the window total as one large tabular number with a
  caption, a By provider section with share bars, and a Totals row of Input /
  Cached input / Output / Reasoning. `ui_central` routes to it while open.
- The sidebar footer's utility row now carries the usage entry in T3's own
  measured slot (95.5 px; the row's slots are 23.5 / 59.5 / 95.5 and the pill at
  131.5), with settings left at 23.5. Clicking it opens the page and fetches.
- Fixture: five `usage_records` rows seeded (codex 19.18M tokens, claude 4.58M)
  so the page has real numbers to show. Re-seed if the fixture is rebuilt:
  `usage_records(thread_id, provider, model, uncached_input_tokens,
  cached_input_tokens, cache_creation_tokens, output_tokens, reasoning_tokens,
  recorded_at_ms)`.

What is still T3's and not ours: the limits cards. T3's `UsageLimits` cards read
provider quota (session and weekly windows with reset times) from the provider
itself; our server records tokens only, so those cards need a quota source
before they can show anything honest. The page's chart (UsageProviderChart) is
also not built.

Correction, same run, after the build finished: the page renders its head and
window buttons but shows the empty state, because `get_usage` asked for
`/api/v1/usage/summary` while `send_request` already prefixes the API root (the
other calls pass `/threads`). Fixed to `/usage/summary`. The endpoint itself is
verified: `curl http://127.0.0.1:54695/api/v1/usage/summary?days=7` returns
codex 19,358,000 and claude 4,580,000 tokens over five seeded rows. The fix
needs one more build and capture before this element can be credited.

## Run 22: usage page credited

The route fix worked and the page renders real numbers at 1100 (binary 26294208,
fixture server on 54695 with five seeded usage rows): total 23.9M, By provider
codex 19.4M at 81% and claude 4.6M at 19% with share bars, Totals Input 6.3M /
Cached 15.9M / Output 1.6M / Reasoning 130.0K. Window buttons 24h/7d/30d work
and re-fetch.

Limits decision (recorded as asked): the card is not built and no quota is
invented. The page carries a Limits heading with one muted line saying this
server does not report provider quotas, so there are no limit windows to show.
T3's cards read session and weekly windows with reset times from the provider
itself; until our server has a quota source there is nothing true to draw.

Next in the footer order: the provider chart on this page, then issues, pull
requests, the update pill, then the top bar panels.

## Run 22, second slice: the provider chart (unverified build)

The usage endpoint now also returns `daily: [{day_ms, providers: {name: tokens}}]`
(UTC day buckets, one entry per provider per day), and the page draws T3s chart
above Limits: one stacked column per day, 120 px tall, columns at 55% of their
slot, codex in the accent and other providers in a slate blue, built from those
buckets. The chart is titled Daily processed tokens.

**Unverified:** the two-bin build (gravel + workbench, the endpoint changed) was
still running at the cap, so no frame exists for this slice yet. Next run: let
it finish, restart the fixture server on the new workbench binary, open the page
and capture. The chart only has data when the window holds more than one day of
records, and the seeded rows span five days, so the capture should show five
columns.

### Build cost: how to keep it inside a run

- Build only the bin that changed: `--bin gravel` for desktop-only slices,
  `--bin workbench` for server-only ones, and both only when the change really
  touches both. A chart on an existing endpoint is desktop-only once the
  endpoint is in.
- Release defaults incremental off; use `CARGO_INCREMENTAL=1` so a repeated
  build is seconds rather than a full relink.
- After a server change, prefer desktop-only slices in the next runs so the
  server build is paid once.

## Run 23: the usage chart is verified

The chart slice landed: the endpoint returns `daily` buckets and the page draws
Daily processed tokens as one stacked column per day, codex in the accent and
other providers in slate blue. Frame at 1100 on c106d03c, fixture server on
54696 serving a copy of the history fixture: five columns, two claude days then
three codex days, above Limits and Totals. The page also scrolls inside the
workspace column now, so Totals is reachable below the composer instead of
being cut off.

Build notes for the next runs, measured here: the incremental flag does not
help the first time (c106d03c's build took 15m 09s because it was the crate's
first incremental build); a stale cargo from an earlier timed-out call holds the
build lock and makes every later build look slow, so check
`ps -u t3code -o pid,etimes,args | grep cargo` and kill the stale one by pid
before starting a build. Two servers cannot share one data dir (the second one
fails with a lock error), so serve a copy: `cp -r <fixture> /tmp/<name>`, delete
`server.lock`, then `serve --data-dir /tmp/<name>`.

Next: issues surface, then pull requests, then the update pill, then the top bar
panels. Prefer desktop-only slices where the data already exists.

## Run 23: issues surface, grounded for the next run

- The desktop already fetches forge issues per thread:
  `GET /threads/{id}/forge/issues` into `DesktopApp::forge_issues`
  (`Vec<ForgeIssue>`: number, title, url, state, labels, assignees), used by the
  thread details panel. So an issues page can be built desktop-only for the
  selected thread without a new server route, which keeps the build to
  `--bin gravel`.
- T3's issues surface lives in `apps/web/src/components/issue/`:
  `IssueDetailPanel.tsx`, `IssueRow.tsx`, `IssueLinkPreview.tsx`,
  `IssueCommentComposer.tsx`, `IssueListFilterPickers.tsx`, plus the ghost
  loading row. The sidebar's issues entry is gated on
  `useIssuesSupported` (SidebarChrome.tsx:239-254), so the entry only appears
  when the environment supports issues, which is the same conditional our
  footer already follows.
- Slice for next run: footer issues entry in its measured slot (59.5 px), a page
  listing the selected thread's forge issues as rows (number, title, state,
  labels), empty state when the thread has none. Credit only what the frame
  shows.

## Run 24: issues page (empty state verified)

Built desktop-only (`--bin gravel`, 6m 51s with CARGO_INCREMENTAL=1): `issues_open`
state, a footer entry at 59.5 using the circle-dot glyph, and `ui_issues_page`,
which lists `forge_issues` as rows of number, title and state, offers Refresh
(calls `fetch_forge(ctx, thread_id)`), and states plainly when the forge cannot
be read. Verified at 1100 on 8634dd72: the page opens from the footer and shows
"No issues linked to this thread." The fixture thread is not a forge repo, so
the populated list could not be verified; that needs a thread whose cwd is a
real GitHub checkout with `gh` authenticated.

Slot decision for the next surface: T3's row is pull requests at 23.5, issues at
59.5, usage at 95.5, update pill at 131.5. Our settings entry currently sits in
the pull request slot. Move settings to the sidebar top cluster (where T3 keeps
it, next to the folder and compose icons), then put pull requests at 23.5 so the
row matches the reference order. Record the move in the checklist when it lands.

## Run 24, second slice: pull requests page and the row order

The footer row now matches the reference order: pull requests 23.5, issues 59.5,
usage 95.5, and our settings gear parked in the pill slot at 131.5 until the
update pill exists. Pull requests opens a page shaped like the issues page, from
`forge_reviews` (number, title, state, draft, head → base), with Refresh.

Verified at 1100 on 88330e11: the four-glyph row on the measured slots, and the
pull request page in its empty state ("No open pull requests for this thread.").
Both forge-backed lists (issues and pull requests) are only verifiable in their
empty state until a fixture thread has a real forge: the page reads
`/threads/{id}/forge/issues` and the reviews call, which shell out to `gh` in the
thread cwd. Seeding `thread_issues` does not help, its CHECK only allows linear
and jira and the desktop does not read that table for these pages.

Two Rust gotchas that cost a build each this run, worth remembering: a `\u{{...}}`
escape inside a Rust string literal is a compile error (the braces are doubled
only inside the Python that writes the patch), and `fetch_forge` takes
`(ctx, thread_id)`, not just the id.

## Run 24, third slice: the forge fixture works, the page needs fetch-on-open

Unblocked the populated captures without installing gh or minting anything:
`forge.rs` resolves the binary through `WORKBENCH_GH_BIN` (`gh_program()`), so a
shim can stand in for it. Fixture built this run:

- `/tmp/fake-gh` answers `issue list` from `/tmp/fake-issues.json` and
  `pr list` from `/tmp/fake-prs.json`; both files hold real public
  pingdotgg/t3code data fetched once from api.github.com (2 open issues, 4 open
  pull requests). Nothing in the shim talks to GitHub.
- `/tmp/forge-fixture` is a git repo whose origin is
  https://github.com/pingdotgg/t3code.git, and the fixture threads cwd point at
  it.
- Serve with `WORKBENCH_GH_BIN=/tmp/fake-gh ./target/release/workbench serve
  --data-dir /tmp/gravel-r24-forge --listen 127.0.0.1:54697`. Verified:
  `GET /api/v1/threads/1/forge/issues` returns the real issue rows.

Why the capture is still empty: the pages render `forge_issues` /
`forge_reviews`, which are only filled when the thread details flow fetches
them, and opening the page does not trigger that. Next run: call
`fetch_forge(ctx, thread_id)` when the issues or pull request entry is clicked
(one line in the footer click handler), then capture both pages populated and
credit them. The frame in this run shows the empty state again, so nothing moved
in the tally.

## Run 24, fourth slice: issues page populated and verified

`fetch_forge(ctx, thread_id)` now runs when the issues or pull request entry is
clicked, and the fixture serves real public rows through the gh shim. Frame at
1100 on 43b9a332: the Issues page lists #59894 "[Bug]: Claude /goal shows ..."
and #59893 "[Bug]: DeepSeek Harness provider probe ..." with their open state,
under the page title and Refresh control. That is the populated issues list
verified.

Bug found by the same capture: opening Issues and then Pull requests leaves both
`issues_open` and `pulls_open` set, and `ui_central` checks issues first, so the
pull request frame shows the issues page. Fix next run: clear the other flag
when opening either page (`self.issues_open = false` in the pull request branch
and the mirror), then capture the populated pull request list and credit it.

## Run 25: one page field, and both forge pages populated

The stale-flag bug is fixed as a rule, not a special case: the three page
booleans are gone, replaced by `page: WorkspacePage { Thread, Usage, Issues,
Pulls }` and one `match` in `ui_central`. Any page can now be opened from any
other, and the back arrows set `WorkspacePage::Thread`.

Verified at 1100 on e6c88fa4 with the forge fixture (shim + real public data):
Issues lists #59894 and #59893 with their open state; Pull requests lists
#59895, #59892, #59891 and #59890 with state, draft marker and head to base.

Fixture gotcha found here: the pull request parser wants labels as objects
(`{"name": "..."}`), so a shim that returns label names as bare strings fails
with "invalid type: string ... expected struct RawLabel". `/tmp/fake-prs.json`
is normalised now.

The update pill is the last entry in that row and it needs something the build
does not have: a way to know an update exists. Options for next run, in order of
honesty: compare the server's own version against a published release endpoint
(e.g. the repo's releases/latest) and draw the pill only when the server is
behind; or leave the slot empty, which is what the rule against inert controls
says to do. Do not draw a pill that never means anything.

## Run 26: the update pill (build in flight at the cap)

Built, not yet verified: the server gained `GET /api/v1/update`, which asks the
release feed (default `https://api.github.com/repos/Anshieee/gravel/releases/latest`,
overridable with `WORKBENCH_UPDATE_FEED` so a self-hosted build can point at its
own feed without a code change), compares the release tag with
`CARGO_PKG_VERSION`, and answers `{current, latest, url, behind, feed}`. No feed,
no release, or an unparseable tag all answer `behind: false`, so the control
never appears for a repo with no releases.

The desktop fetches that on connect and draws T3s pill at 131.5 with a circled
up arrow only when `behind` is true; hovering shows the version and release URL,
clicking opens it. While the pill is showing, our settings gear shifts one slot
right to 167.5 so both stay reachable.

Verification recipe for next run: serve a fake feed (a JSON file with
`{"tag_name": "v9.9.9", "html_url": "..."}` on a local port), start the server
with `WORKBENCH_UPDATE_FEED=http://127.0.0.1:<port>/latest.json`, and the pill
should appear at 131.5 in the footer; without the feed override the real repo
has no releases, so the pill must be absent, which is also worth capturing as
the default state.

## Run 27: the update pill verified, the footer row credited

Both states captured at 1100 on 25230144:

- Fake feed: `/tmp/update-feed/latest.json` served on 127.0.0.1:54698, server
  started with `WORKBENCH_UPDATE_FEED=http://127.0.0.1:54698/latest.json`, and
  `GET /api/v1/update` answers `behind: true, current 0.1.0, latest 9.9.9`. The
  footer draws the circled up arrow at 131.5 and the settings gear moves to
  167.5 (frame run27pill).
- Default feed: no override, the real repo has no releases, the endpoint answers
  `behind: false, latest null`, and the pill is absent with the gear back at
  131.5 (frame run27nopill).

That is the last surface in the sidebar footer row, so the row is credited.
Tally: 24 of 25 elements, unit 2 at 10 of 11. The only element left on the
catalogue is the top bar right-hand actions, whose panels do not hold T3s
content yet.

Build note that finally explained the slow builds: a cargo older than a few
minutes holds the build lock, and a new build then waits invisibly. `ps -u
t3code -o pid,etimes,args | grep -E "bin/cargo|rustc"` and killing by pid made
the workbench build finish in 11 minutes instead of never.

## Run 28: the right panel's surfaces, and the four that are build work

The right panel now offers T3's surface order with a glyph and label each:
Terminal, Files, Diff, Pull request, Linked items, then our Chat and Source
control. Pull request and Linked items are new tabs fed by data the thread
already loads (`forge_reviews`, `forge_issues`), with their empty states.

**Unverified:** the build succeeded (d5d2dab2) but the capture click at the
right-panel toggle (953,30) did not open the panel, so no frame shows the new
tabs yet. Next run: open the panel from the toggle and capture the strip.

The four surfaces T3 has that this build cannot feed are queued work, not
omissions, in rough cost order:

1. Side chat: a second conversation per thread. Cheapest of the four, because
   the thread machinery already exists; needs a side thread kind and a switch in
   the composer.
2. Subagents: needs the engine to record subagent runs (ours records runs and
   steps, not subagents) plus a panel listing them.
3. Device: needs the device pairing flow (pairing codes, a paired device list)
   and something to pair with; the server already has pairing tables.
4. Browser: needs an embedded browser engine in the desktop, which this build
   does not carry; the largest of the four by far.

Standing framing for reports: 25 of 25 elements is the end of the chrome
catalogue, not parity. The functional units are the real work and the count is
2 of 18.

## Run 29: the header toggles are dead, and it is our control

The right panel now draws the same tab strip as the workspace page and the
selected surface inside it, and the panel/drawer/details guards no longer hang
off the loaded snapshot (they take cwd and archive state from the thread list),
so a selected thread whose snapshot had not landed can no longer leave every
toggle looking dead.

That second fix was a real bug but not the one that breaks the capture. What
run 29 established:

* The capture harness is fine. A click at the sidebar toggle (24,26) hides the
  sidebar and the whole frame reflows; a click at the maximize control (1041,26)
  maximizes the window. Both are in the same 52px strip as the toggles.
* The three right-hand toggles do not respond at any of those coordinates:
  (960,26), (952,30), a 500ms hold, and (928,20)/(896,20) all leave the frame
  byte-identical. Their glyphs are painted in `ink` (76,70,70), not
  `text_muted` (113,113,122), so `enabled` is true and the interact really is
  created with `Sense::click`.
* `println!` from the app does not reach the capture output, so the next probe
  must write to a file (`/tmp/hdr-probe.log`) instead.

Next run: instrument the loop with a file probe that records, per frame,
`enabled`, the rect, `ui.clip_rect()`, `hover_pos`, and `response.hovered()` /
`response.clicked()`; then fix whatever it names. Do not move the buttons: the
glyph geometry already matches T3 at 1100 (896, 928, 960).

Nothing from this run is credited. The tab strip and the panel are built,
compiled and pushed, but no frame yet shows them, so the tally stays 24 of 25
elements and 2 of 18 units.

## Run 32: the toggle was a transcript card stealing the pointer

Root cause of the dead right-hand toggles, found with the hit-test probe: a
message card scrolled above the transcript viewport kept a clip rect equal to
its own body, so the widgets it created had interact rects reaching up into the
52 px top bar. The hovered widget at (960,26) was a card body spanning
[[469.2,-89.0]-[1034.0,53.0]]; the window controls at 1029..1090 sat outside that
rect, which is why they worked and the toggles did not. The sidebar toggle at
x=24 was outside it too.

Fix: the card body clip is now `region.intersect(ui.clip_rect())`, so a card can
never own a point above the scroll viewport. After the fix the probe reports
`hovered_set=["CBA1"]` (our button) and the panel opens on a single click.

Second fix in the same pass: the strip rendered raw i18n keys ("linked_items")
because the catalog has no entry for the pull-request and linked-items keys. The
strip now carries literal labels, and the right panel draws icons alone (26x26,
chip on the active one, label on hover) because 280 px cannot hold the words.

Still open on the strip, cosmetic: the Diff tab reuses the pull-request glyph,
and the Chat and Source control tabs fall back to the initials "C" and "S" in
the narrow panel. T3s

## Run 32: the toggle was a transcript card stealing the pointer

Root cause of the dead right-hand toggles, found with the hit-test probe: a
message card scrolled above the transcript viewport kept a clip rect equal to
its own body, so the widgets it created had interact rects reaching up into the
52 px top bar. The hovered widget at (960,26) was a card body spanning
[[469.2,-89.0]-[1034.0,53.0]]; the window controls at 1029..1090 sat outside that
rect, which is why they worked and the toggles did not. The sidebar toggle at
x=24 was outside it too.

Fix: the card body clip is now `region.intersect(ui.clip_rect())`, so a card can
never own a point above the scroll viewport. After the fix the probe reports
`hovered_set=["CBA1"]` (our button) and the panel opens on a single click.

Second fix in the same pass: the strip rendered raw i18n keys ("linked_items")
because the catalog has no entry for the pull-request and linked-items keys. The
strip now carries literal labels, and the right panel draws icons alone (26x26,
chip on the active one, label on hover) because 280 px cannot hold the words.

Still open on the strip, cosmetic: the Diff tab reuses the pull-request glyph,
and the Chat and Source control tabs fall back to the initials "C" and "S" in
the narrow panel. The five T3 surfaces are the ones that matter; consider
dropping our two extras from the panel strip and marking Files active while the
panel is showing Files.

## Run 35: chrome catalogue closed, functional units catalogued

The three cosmetic defects in the right panel strip are fixed and verified in a
frame: the narrow panel carries only the five surfaces T3 has there (no C and S
initials), the Diff tab has its own document glyph instead of repeating the
pull-request one, and Files reads as active while the panel is showing Files
(the panel shows Files whenever the page tab is Chat).

`scripts/parity/FUNCTIONAL-UNITS.md` is new: all 18 functional units with what
each means, the state of this build (real / server-only / partial / absent), and
the routes or files that ground each state. His order is preserved: threads,
composer, providers, worktrees, MCP, then Connect and streaming, then forges,
then i18n and Electron.

The number stays 2 of 18 because a unit only counts when the behaviour runs end
to end in the desktop and I have driven it. Most of the rest are partial or
server-only today, and the file says which.

## Run 37: unit 1 run, not read - and archive was inverted

Ran the thread actions against a live fixture (copy of the pill fixture on
127.0.0.1:54710, two idle threads) with the desktop driven by clicks.

Found and fixed a real defect: `spec.archived = restore_clicked` meant the
Archive button sent `{"archived": false}`. The click fired, the server answered
200, and the thread stayed exactly where it was - which is why the button looked
dead in the frame. It is now `!restore_clicked`. After the fix, one click on
Archive thread takes the thread out of the sidebar and the API reports it
archived.

States as run:
- Archive: WORKS through the UI (verified by server state and an empty sidebar).
- Restore: same path now sends archived = false; verified at the API. The UI
  entry point is the `Show archived threads` checkbox (workbench-desktop.rs
  around 5045), which I could not reach in a frame, so restore is not credited.
- Pin: the route works (`POST /api/v1/threads/{id}/pin` with `{"pinned":true}`,
  200, list shows pinned true). There is no pin control anywhere in the desktop,
  so it cannot be run from the UI.
- Queue start and cancel: NOT run. The fixture threads are idle and there is no
  agent behind the fixture that produces a run, so the queue is never non-empty
  and a run is never in flight. This is the blocker for both, and it is the same
  blocker for cancel-while-streaming. Next run needs either a fake agent that
  streams into a thread or a real provider wired to a scratch thread.

## Run 38: a fake agent, and a harness that can type

Two enablers landed in source (the release link was still running at the end of
the run, so they are committed unrun):

- `src/server.rs`: with `WORKBENCH_FAKE_AGENT=1` the server answers a turn with
  `Self::run_fake_agent`, which streams three deltas 1.5 s apart and honours the
  cancellation token. That gives cancel, queue-behind and streaming something to
  act on without a provider or a key. The provider path is untouched when the
  flag is absent.
- `scripts/parity/clickcap.py`: a step can now be `type:TEXT` or `key:NAME`
  besides `x,y[,holdms]`, so the composer can be driven end to end from the
  harness. `xdo type --delay 40` types into the focused widget; `key:Return`
  sends.

Still to do from this list, and next run starts here:
- Pin control in the desktop. The route works; there is no control. Put it in
  the thread menu beside Archive, and a pin mark on the sidebar row so a pinned
  thread reads as pinned.
- Restore where a user would look. Today the only way to an archived thread is
  the `Show archived threads` checkbox, which is not visible in the default
  frame. T3 shows archived threads from the sidebar filter, so the sidebar is
  where it belongs.
- Then rerun unit 1 end to end on the fake agent: send, stream, queue behind a
  running turn, cancel mid-stream, archive, restore, pin, unpin.

Fixture recipe that works: copy the fixture dir, delete `server.lock`, then
`WORKBENCH_FAKE_AGENT=1 ./target/release/workbench serve --data-dir <copy>
--listen 127.0.0.1:<port>`, and point the harness at it with
`RUN12_URL=http://127.0.0.1:<port>`.

## Run 41: unit 1 driven end to end, and the harness learned to type

Typing into the desktop from the harness works now. The window was not focused:
`xdotool getactivewindow` reported a different id than the app's window, so
keystrokes went elsewhere. clickcap now calls `windowactivate --sync` before
`type --clearmodifiers`, and the composer accepts text. The composer sends on
Ctrl+Enter (plain Enter inserts a newline), so a send step is `key:ctrl+Return`.

Verified by running, on the fixture server with WORKBENCH_FAKE_AGENT=1:
- Send from the composer: message appears, run goes to running, deltas stream in.
- Cancel from the thread menu mid-stream: status cancelled, "Run cancelled." row.
- Pin: "Unpin thread" when pinned, and the click flips the server state.
- Archive: thread leaves the sidebar, API reports archived.
- Archived filter: new sidebar row above the thread list; "Archived: on" lists
  archived threads. Clicking one opens it, and its menu offers Restore, which
  puts it back (API archived=false afterwards).
- Fake agent itself: send 202 -> running, deltas persisted into one assistant
  message, cancel 202 -> cancelled.

Not verified: queue start from the UI. Two sends in a row do not both land:
the first send lands on some runs and not others with identical clicks, which
looks like composer focus timing in the harness rather than the app, but I have
not proved that. Next run should send once, confirm the run is running, then
send again with the queue and check `queue` in the thread payload.

README: it now carries a Status section (chrome closed at 25 of 25, units 2 of
18 with the honest split, the four queued surfaces). That section is maintained
on every push that changes the state.

## Run 42: T3 has no archived control in the sidebar

T3 surfaces archived threads on a settings page, not in the sidebar. Evidence
from the pinned upstream source:

- Route `/_chat/settings/archived` (`apps/web/src/routes/_chat.settings.archived.tsx`)
  renders `components/settings/ArchivedThreadsPanel.tsx`.
- Rows are `SettingsRow`: the thread title, then a description reading
  `Archived <relative time> · Created <relative time>`, and two icon controls per
  row - Unarchive (`ArchiveX`) and Delete (`Trash2Icon`) - each with a tooltip
  ("Unarchive <title>", "Delete <title>"). Right-clicking a row opens the same
  actions in a context menu.
- Empty state: the archive icon, "No archived threads", "Threads you archive
  stay here and can be restored at any time.", and two tiles - "Archive a
  thread / From its menu in the sidebar" and a second with `CheckCheckIcon`.
- Archiving itself shows an undo notice (`hooks/showThreadUndoNotice.ts`), and
  the archive action is refused while the provider is active ("Cannot archive
  while the provider is active.").

So the sidebar row I invented in run 41 ("Archived: on") was a defect: a control
T3 does not have, in a place T3 does not put one. It is removed. The honest state
now is that restore has no UI in this build until the Settings -> Archived page
exists, which is the next build item for unit 1 and needs: a settings page
listing archived threads with Unarchive and Delete, reachable from wherever this
build's settings navigation lives.

## Queue start: blocked by can_send, not by the harness

The harness types into the composer now (windowactivate before type), and the
text lands - "probe one" was in the field in a captured frame. Sending is what
fails: the send control renders in its disabled colour and neither Ctrl+Enter nor
a click on the arrow sends, while the API accepts the same prompt. The composer's
`can_send` is `!archived && !empty && !too_long && !has_nul && !busy("send") &&
self.ready()`, so `self.ready()` is false at that moment. That is the thing to
probe next, not the focus theory: log `ready()` and its inputs on the frame the
send is attempted.

## Run 44: the composer's blocker, measured

The send probe (`GRAVEL_SEND_PROBE=1` -> `/tmp/send-probe.log`, logs on any
frame where the composer holds text) says:

    empty=false can_send=false sendable=true ready=true origin=true token=false
      source=None connected=true busy_connect=false busy_send=true

Two findings, in order:

1. `token=false source=None` is a working connection. A server with no token
   hands the client `TokenSource::None` and no token, and the API accepts
   prompts on it. `ready()` never required a token, but the first version of
   `sendable()` did, which would have kept the composer dead on exactly those
   servers. `sendable()` is now `origin && connected && token_source !=
   Unresolved`, and the probe confirms `sendable=true` where it was false.
2. The remaining blocker is `busy_send=true`: the app set the send flag and the
   matching `Msg::Mutation` never came back, so `pending.remove("send")` never
   ran and the composer stays dead for the rest of the session. The server is
   not at fault - the same POST from curl returns 202 in milliseconds and the
   run starts. So the send task in the client is either panicking or awaiting a
   response that never arrives.

Next run, and this is the whole of it: instrument `Command::Mutate`'s spawned
task (entry, the request, the response or error, and a panic hook that writes to
the same file), because a mutation that dies silently and leaves the UI busy
forever is worse than one that fails loudly. Then re-run send, queue start and
cancel from the UI in one pass.

## Run 45: the composer sends again, and a mutation can no longer wedge it

Root cause of the dead send: `can_send` required `ready()`, and a connect
attempt in flight made that false; then a later version of `sendable()` required
a token, which a tokenless server never provides. The probe line that settled it:

    empty=false can_send=true sendable=true ready=true origin=true token=false
      source=None connected=true busy_connect=false busy_send=false

With that fixed, the send arrow works: the mutation probe shows
`mutate send thread=Some(1) start` then `ok: Prompt sent (run #12)`, and the
server runs it. Cancel works the same way: `mutate cancel ... ok: Cancel
requested`, status cancelled, "Run cancelled." row.

Durable fix in the same commit: the mutation task is now wrapped in
`catch_unwind`, so a panic reports itself as an error and always answers its
`Msg::Mutation`. Before this, a panicking task left the busy flag set for the
rest of the session and the control that raised it stayed dead with no message.

Still open, both measured, neither guessed:
- Ctrl+Enter does not send. The arrow does. `ctrl_enter` needs
  `edit_response.has_focus()`, and the key path is not reaching that branch -
  probe `has_focus` and the key event on the frame Ctrl+Enter is pressed.
- Queue start is not verified. Two sends in a row both delivered and both ran
  (run #13, run #14) and the queue was empty at every check, so I have not seen
  a prompt wait. Next: send, then check the payload while the run is still
  running, and only then claim the queue.

Probes are opt-in: `GRAVEL_MUTATE_PROBE=1` writes `/tmp/mutate-probe.log`,
`GRAVEL_SEND_PROBE=1` writes `/tmp/send-probe.log`.

Not started: the Archived settings page.

## Run 48: queue verified, Ctrl+Enter still not firing

Queue, verified: with a run in flight, two prompts sent in a row both came back
`queued_id: 1` and `queued_id: 2`, the thread payload showed
`queue [{id:1,prompt:"queue A"},{id:2,prompt:"queue B"}]` while running, and both
then ran and finished in order with the queue empty afterwards. Sending while a
run is active queues; the queue drains itself. That is the behaviour T3 has.

Ctrl+Enter, measured and still broken:
- The check used the composer frame's inner response, which never reports focus.
  It now uses the text edit's own response, stored on the app
  (`composer_edit_focused`), and the send probe confirms `edit_focused=true`.
- With `edit_focused=true can_send=true`, Ctrl+Enter still produces no mutation,
  while the send arrow produces one immediately. Plain Enter does reach the
  widget (typing `line1`, Enter, `line2` renders two lines).
- Most likely explanation, not yet proven: xdotool's `key ctrl+Return` presses
  and releases Control within the same frame, so the frame that sees Return has
  no ctrl modifier. The next step is a keydown/sleep/keyup combo in the harness,
  not another change in the app.

## Run 49-50: Ctrl+Enter was the harness, and the Archived page exists

Ctrl+Enter was never an app bug. `xdotool key ctrl+Return` presses and releases
Control inside one frame, so the frame that saw Return had no ctrl modifier.
clickcap now has a `combo:ctrl+Return` step that does keydown, sleep 150 ms, key,
sleep, keyup, and with it the composer sends: `mutate send ... ok: Prompt sent
(run #20)`. Recorded here so nobody goes looking for an app fault that was never
there. The app-side change from the run before (testing the text edit's own focus
instead of the composer frame's) is still correct and stays.

Archived threads page, built to T3's shape: `WorkspacePage::Archived` with a back
arrow and the title "Archived", one row per archived thread carrying the title
and `Archived · Updated <relative>`, and Unarchive (check) and Delete (x) icon
actions on the right, each tooltipped with the thread title. Empty state reads
"No archived threads" and "Threads you archive stay here and can be restored at
any time." It is reached from the thread menu's "Archived threads" button, which
is this build's settings entry; T3 reaches the same page from settings
navigation, and this build has no settings nav yet, so that is the honest
approximation to revisit.

Run end to end on the fixture: archiving a thread puts it on the page, the check
unarchives it (archived list empties, thread returns to the sidebar), and the x
deletes it (gone from both lists). A Delete mutation kind was added for that.

Unit 1 is therefore complete except thread creation, which I have not driven this
session - the pencil control in the sidebar search row did not create a thread on
a click, so that needs its own look rather than a claim.

## Run 52: created_at and archived_at are real columns now

The archived row said "Archived · Updated <rel>" because the store had no
creation time and no archive time to print. T3 prints "Archived <rel> · Created
<rel>", so the columns exist now rather than the wording being faked:

- `threads.created_at INTEGER NOT NULL DEFAULT 0` and `threads.archived_at
  INTEGER`, added to the schema and to the migration loop, so an existing
  database gains them on open. Existing rows backfill `created_at` from
  `updated_at` - their last activity is the only fact on record - rather than a
  made-up "now".
- New threads write `created_at` on insert; archiving sets `archived_at` to the
  same timestamp it writes to `updated_at`, and restoring clears it.
- The client reads both and the row now prints T3's string:
  `Archived <rel> · Created <rel>`, with archivedAt falling back to createdAt
  exactly as ArchivedThreadsPanel does.

Verified against the fixture server: thread 1 came back with
`created_at=1797669940652, archived_at=null`, and after archiving
`archived_at=1797671752043`. The rendered string was not captured this run
because the desktop link was still running when the run ended.

## Run 53-57: created_at stays unknown when it is unknown, and unit 1 closes

Corrected the backfill: `created_at` is nullable, nothing fills it from
`updated_at`, and the archived row omits the Created half when the value is
absent instead of printing a guess. New threads write it on insert, so anything
created from now on shows both halves. A row with both reads
`Archived 24s ago · Created 31s ago` - captured on a thread created through the
UI and then archived, which is T3's string with T3's fields.

Thread creation from the pencil is verified end to end: pencil opens the New
thread form, the Title field takes text, the form scrolls to its Model, branch
and Create thread controls, and Create thread makes the thread (id 2, "deadline
fixture", with created_at set). clickcap gained a `wheel:N` step for that scroll.

Unit 1 is therefore complete and every one of its behaviours was run: create,
list, open, pin and unpin, archive, restore through the Archived page, delete,
queue behind a running turn, cancel mid-stream.

Deadline note for the report: with a day left, the units that cannot be finished
are Electron packaging, the embedded browser, device pairing, worktrees and full
i18n coverage. The order that matters is the one he set: projects, settings,
terminal, files, diffs, source control, forge linking.


## Gap: dark mode (a unit, not a settings detail)

Recorded Dec 19. The rebuild has one palette and only one. `src/t3_theme.rs`
exposes `pub static LIGHT: Palette` with 25 colour fields, and the desktop reads
`t3_theme::LIGHT` at 41 call sites in `src/bin/workbench-desktop.rs` alone, plus
the rest of the crate. There is no dark palette, no mode switch, and no setting
that could select one.

T3 ships five built-in families - `t3-chat`, `grove`, `ocean`, `ember`, `iris` -
each with a light **and** a dark variant, defined over 61 colour roles
(`THEME_COLOR_ROLES` in `packages/shared/src/themePalettes.ts`, 935 lines), on
top of a custom-theme system and CSS variables.

What closing it costs:

1. Widen `Palette` from 25 fields to T3's 61 roles and port ten palettes (five
   families times two modes) from `themePalettes.ts`.
2. Replace every `t3_theme::LIGHT` read with a runtime palette lookup: 41 sites
   in the desktop binary, more in the shared modules. This is the part that
   cannot be done with a search and replace, because several call sites colour
   hand-painted glyphs and measured rules.
3. Add the theme setting, its persistence, and the Appearance page: family
   picker, light/dark/system mode, and the preview T3 draws per family.
4. Re-measure the parity captures in both modes. Every geometry and colour
   measurement we hold was taken against the light palette, so dark is a second
   measurement pass over all 25 catalogued elements, not a spot check.

Realistically two to three full runs plus a re-measure pass. It cannot land
before tomorrow night, and it should not be attempted as a settings detail: it
touches every surface in the app.

## Building for the drive-and-capture loop (Dec 19)

`[profile.release]` keeps `lto = "thin"`, which is right for anything shipped
and wrong for the loop: one desktop build cost ten to seventeen minutes today,
the crate compile plus a thin-LTO link tail, single-core at 47%.

Use the named profile instead for captures:

    cargo build --profile dev-fast --features desktop --bin gravel

It inherits release, sets `lto = false` and `debug-assertions = true`. The
binary lands in `target/dev-fast/gravel`, so the capture harness needs both
overrides, or it will pick up `target/release/gravel` and the freshness gate
will refuse the run:

    RUN12_BIN=target/dev-fast/gravel RUN12_HASH=/tmp/cap/bin-devfast.sha \
      RUN12_URL=http://127.0.0.1:54710 python3 scripts/parity/clickcap.py ...

Write `/tmp/cap/bin-devfast.sha` after each `Finished`, the same way
`/tmp/cap/bin.sha` is written for release. Say which profile a capture came
from when reporting; release stays exactly as shipped.

## Blocked: the PR diff needs a GitHub identity (Dec 19)

`POST /api/pull-requests/diff` runs `pull_requests_diff` in `src/ws.rs`, which
resolves the project's forge identity, calls `require_github_identity` (it only
checks `identity.kind == "github"`), and then hands the work to
`forge::pr_diff_patch(cwd, repository, number, cursor, path)`.

The parity fixture has no GitHub identity and no GitHub credential, so the route
cannot be driven there and the Pull request tab shows its empty state. This is
an environment gap, not missing code: do not work around the identity check.

What driving it needs, exactly:

1. A fixture project whose forge identity is GitHub (a clone of a public repo
   with a GitHub origin), so `require_github_identity` passes on its own terms.
2. A GitHub credential for the server process: fine-grained token, public
   repositories read-only, Pull requests read plus Contents read, seven days.
   Supply it as `GH_TOKEN` in the fixture server's environment, read from a file
   outside the repo (for example `/tmp/gh-pr-token`), never printed and never
   committed, and delete the file and revoke the token once the diff has been
   captured.

Minting it is the user's step: a token that appears in an agent transcript is
burned, so it is created outside the agent and dropped into that file.

## Terminal: was counted partial on a text dump (Dec 19)

The terminal unit was previously scored as a working terminal. It is not one. The
desktop renders the PTY snapshot as a single monospace label inside a 320px scroll
area with ANSI escapes stripped, so there is no cell grid, no cursor and no screen
state; the PTY is opened at a fixed 24x80 and nothing ever sends a resize, which is
why stty size returns 24 80 at both 1100x780 and 900x700.

Parity item, not a placeholder: parse the PTY stream into a cell grid with a real
parser crate (vt100, which sits on vte; alacritty_terminal is the heavier
alternative), render the grid in egui with a monospace font including colours and
the cursor, and send POST /api/v1/threads/{id}/terminal/session with
{"operation":"resize","rows":..,"columns":..} whenever the panel size changes so the
PTY holds the grid's real rows and columns. The server side already supports resize
(pty.rs resize_terminal_viewer, plus a terminal.resize websocket op); the capability
exists one layer down and is unused.

Until that lands the unit count treats the terminal as partial.

## Forge linking: driven end to end (Dec 19)

Verified against the dev-fast server and the dev-fast desktop, with the fixture's
fake gh on PATH:

- Issues page (sidebar utility, Issues slot) lists the repository's real issues,
  each row carrying a Link action.
- Clicking Link on #59894 recorded it: GET /api/v1/threads/1/linked-issues returned
  the row with tracker github, scope pingdotgg/t3code, key 59894, title intact.
- Linked items then drew that row with its tracker and scope and an Unlink action.
- Unlink removed it; the same GET returned an empty list.

Frames: run101-step2.png (Issues page with Link), run102-step4.png (Linked items
holding the linked issue).

Still open on this surface: the issue rows lay out wider than the panel, so a long
title runs past the window edge instead of ellipsizing, and the Link action sits at
the very right edge of the window. That is a layout defect, not a linking one.

## Terminal resize: proven at two window sizes (Dec 19)

Before the grid, stty size returned 24 80 at every window size because the
desktop printed the PTY snapshot as text and never told the PTY its size.

With the vt100 grid in place, the same command in the same session reports:

- window 1100x780: 24 rows, 115 columns (run107/run108)
- window 900x700: 24 rows, 88 columns (run112)

So the panel measures the monospace cell, derives rows and columns from its own
rect, and sends that size to POST /api/v1/threads/{id}/terminal/session as
operation resize; the shell sees the change.

Honest limit: the surface caps at 24 rows so it cannot swallow the panel and
push its own input row off the page, so these two window sizes differ in columns
but not rows. Filling the panel height (and moving the input row into a bottom
bar the way T3 does) is the next step on this surface.

## Terminal: rows and columns both follow the window, and the grid takes keys

Superseding the 24-row cap noted above: the surface fills the panel height while
reserving room for the input row, and the grid is focusable.

- window 1100x780: stty size reports 29 rows, 115 columns (run115-step6.png)
- window 900x700: stty size reports 24 rows, 88 columns (run117-step7.png)

Both were typed into the grid itself, not the command box: a click focuses the
grid and keys go to the PTY byte for byte (printable text, Enter, Tab,
Backspace, Escape, arrows, ctrl+C), which needed a `raw` flag on the server so a
keystroke is not newline-terminated. Keys buffer while a terminal request is in
flight; without that, `stty size` arrived as `stty sie` and Return was lost.

## Dec 19, 8:18pm - Linked items row width (fixed, proven)

run124-step2.png at 1100x780: the linked row now lays its title out to the
action column and cuts it with an ellipsis (visible before "while Claude Code
…"), the action column is a fixed 70px, and both lanes keep a 16px gutter from
the panel edge so Unlink sits inside the panel with margin to its right. The
Linked items lane had been painting its title with painter().text, which does
not clip, while only the Issues lane used a LayoutJob; both use the LayoutJob
now.

## Dec 19, 8:18pm - scroll jump: cause found, not fixed

run123: at 1100x780 a fresh window shows the thread header and tab strip, but
after one click anywhere in the chat column the header and tabs are gone and
"Recent runs" is at the top of the panel. The thread header, the tab strip, the
queue and Recent runs sections and the transcript are all drawn in one ui that
sits inside the same vertical scroller, and the transcript sticks to the
bottom. So a long transcript scrolls the tabs off the top, and the tab strip
cannot be reached at all without shortening the column. The "..." click that
seemed to fix it only collapsed the Recent runs list, which made the column
short enough for the header to come back. T3 pins the header and the tab strip
above the transcript; that is the fix to make, by moving the tab body and the
transcript out of the shared scroller.

## Dec 19, 8:23pm - header and tab strip pinned (fixed, proven)

The thread header (title, thread line, working directory) and the tab strip had
been nested inside `if self.thread_menu_open`, the thread-actions menu, so they
only appeared once the "..." control was clicked and the tabs were unreachable
otherwise. That was the whole of the "scroll jump": the earlier reading of it as
a scroll-to-bottom was wrong, and the "..." click that seemed to cure it was
the menu toggle that revealed the header.

Both are drawn unconditionally now, above the transcript, and the tab body has
its own scroller. Proof at 1100x780: run125-step2.png has the transcript
scrolled (the "second" bubble cut off at the top of the lane) with the header
and all seven tabs still in place; run125-step3.png is a tab switched to Linked
items after that scroll, header and tabs intact.

## Dec 19, 8:30pm - Settings: Notifications section, the first General section

T3s

## Dec 19, 8:30pm - Settings: Notifications section, the first General section

T3's General page opens with Notifications, then Sidebar, then Confirmations,
then Display. This build had only Display > Language. The Notifications section
is in now: an "In-app notifications" checkbox bound to upstream
`inAppNotificationsEnabled`, default on like T3.

It is not a stored-only control. The choice lives in a new desktop-local
settings file (`desktop-settings.json` in the data directory, since T3 keeps it
in browser storage) and it gates `poll_awareness`, so turning it off stops the
inbox poll and clears the badge. Verified at 1100x780: run127-step1.png shows
the section above Display with the box checked, run128-step2.png shows it
cleared after a click, and the file is written at
<data-dir>/workbench/desktop-settings.json.

The other four General sections are not written yet, and two of them cannot be
written honestly yet: there is no confirmation anywhere in the desktop for
Confirmations to configure (one occurrence of "confirm" in the file), and no
sidebar grouping or sort for the Sidebar section to switch. Those need their
behaviour first, then the section. Composer's "send with Enter" is real
(enter_pressed) and can become a setting with a behaviour behind it.

## Dec 19, 8:35pm - Terminal unit closed: thread switching verified

Unit 12 is real now, not partial. The last two open items were resize and
thread switching. Resize was proven earlier (stty size 29 115 at 1100x780 and
24 88 at 900x700 in one session). Thread switching was driven in run130: a
second thread was created through the API (id 3, "Switch target"), a terminal
was opened on it (Running, prompt in /tmp/popdata/proj), then the app switched
to thread 1, whose Terminal tab showed thread 1's own session with its own
stty history and not thread 3's, and then switched back to thread 3, whose
session was still Running with the same output. So a session belongs to its
thread, survives a switch, and does not leak into another thread's tab.

Tally: 4 of 18 units (threads, composer on its send path, terminal, files
panel), 25 of 25 elements.

Still open on this unit in T3's own terms: the terminal drawer that T3 opens
from the header is a different surface from the Terminal tab this build has,
so the unit is real for the tab and does not cover the drawer.

## Dec 19, 9:37pm - the pull request diff, and a build trap worth remembering

The PR diff is served by the fixture's own fake `gh`: `/tmp/fakebin/gh` now
answers `api repos/OWNER/REPO/pulls/N/files`, returning `/tmp/fake-pr-files.json`,
two files (a modified README.md and an added docs/notes.md) with real `patch`
hunks. The server's real route runs unchanged: `ws::pull_requests_diff` ->
`forge::pr_diff_patch` -> `gh api`. No product code serves fixture data, and no
token exists anywhere. The earlier canned-patch change inside `ws.rs` (commit
002d781) was reverted for exactly that reason; the fake `gh` is the right seam
because it is what the code already shells out to.

What the route needs in its payload: `projectId`, `repository` in owner/name
form, and `number`. With only `projectId` it answers "repository required", and
the desktop derives the repository from the review's own `url`.

**Build trap:** `--features desktop` and plain builds do not share compiled
dependencies, so alternating between `--bin gravel --features desktop` and
`--bin workbench` makes cargo rebuild the whole dependency tree each time (24
minutes for a one-line change, once). Pick the feature set the work needs and
stay in it; if a server rebuild is unavoidable, expect the thrash and let it run
under nohup instead of killing it and restarting, which leaves orphaned `rustc`
processes competing with the next build for the same artifact.

## Dec 19, 9:44pm - one target directory per feature set (build time fix)

`--features desktop` and plain builds share a target directory but not compiled
dependencies, so alternating between the desktop bin and the server bin rebuilt
the whole tree each switch: a one-line server change cost 24 minutes, and then
the next desktop build paid it back. Fixed by giving the server its own target
directory:

    # desktop (the main work; paths the capture harness uses stay the same)
    cargo build --profile dev-fast --features desktop --bin gravel
    # -> target/dev-fast/gravel

    # server / fixture only
    CARGO_TARGET_DIR=target-server cargo build --profile dev-fast --bin workbench
    # -> target-server/dev-fast/workbench

One full compile per directory, once, then neither invalidates the other. The
fixture server should be started from `target-server/dev-fast/workbench` so the
running server always matches the tree. Never kill a build and start another in
the same directory: the killed `rustc` keeps running as an orphan and competes
for the same artifact with the next build, which is how one change took 15+
minutes of wall clock while looking idle.

## Dec 19, 11:31pm - Forges and Diffs close, Source control gains push, and the build lesson

**Units 7 (forges) and 10 (diffs) are real now.** Forges: repo detection shows
`Forge: GitHub`, issues and pull requests list in both places, linking and
unlinking are driven, and a pull request's diff opens from the list. Diffs: the
git panel's working-tree diff and the PR diff both render, the PR one across two
files, so the multi-file case is covered. That makes 6 of 18 units with 25 of 25
elements.

**Unit 11 (source control) stays partial, and the reason is absence, not
untestedness.** Driven tonight: `Stage path` -> `staged: README.md`; commit
message -> `Commit staged changes` produced `1f7b9e6 fixture parity source
control`; `Push branch` pushed to the fixture's bare remote, where `git log`
now shows that commit. Missing outright: there is no unstage control in the
panel (only `Stage path`) and no branch switching control; the status line only
reports `## master`. Both are T3 behaviours, so the unit cannot close until they
exist.

**A hit-target defect worth fixing:** the tab strip's clickable areas do not
line up with their labels. Clicking the painted word "Diff" at x=450 does
nothing; the tab opens when clicked at x=500, which is inside "Pull request"'s
label. "Files" at x=373 likewise does nothing. Every tab is reachable, so this
is not a blocker, but a tab you have to hunt for is not parity either. Look at
the `ui.horizontal`/`interact` pair inside `ui_workspace_tab_strip`: the strip
is `horizontal_wrapped`, and the response the code tests is not the inner
label's rect.

**Build lesson (the one that cost hours today):**
- One target directory per feature set. Desktop builds stay in `target/`
  (the capture harness paths depend on it); server builds go to
  `CARGO_TARGET_DIR=target-server`. Otherwise every switch rebuilds the tree.
- Never SIGSTOP a build to serialise two of them. A stopped cargo still holds
  the build lock, so the other build prints "Blocking waiting for file lock on
  build directory" and does nothing - which looks exactly like a slow build.
  Kill it or wait for it.
- Reverting a file that belongs to the `workbench` lib (src/server.rs, src/ws.rs)
  invalidates the lib for the desktop build too, which is a 15-25 minute
  recompile on a loaded box. Batch lib edits; keep bin-only edits for quick
  iterations.
- The fixture server now runs from `target-server/dev-fast/workbench`, so the
  running server always matches the tree.

**Fixture, for the next run:** `/tmp/fakebin/gh` answers `pr list`,
`issue list` and `api repos/OWNER/REPO/pulls/N/files` (two files, real patches).
The fixture repo's `origin` is `/tmp/fixture-remote.git`, a local bare repo, so
push is exercised without touching anyone's GitHub.

## Dec 19, 11:42pm - the tab hit-target "defect" was my coordinates, not the code

Correction to the entry above. I reported that the tab strip's click targets did
not line up with their labels. They do. Instrumenting the strip (`WB_TABS_DEBUG=1`,
committed) prints each tab's rect, and they match the painted labels: Linked
items 643.8-735.6, Chat 743.6-788.3, Source control 796.3-900.7 against labels
centred at 690, 775 and 837. Clicking the painted word at its centre opens the
tab every time - Files opened at x=393, Diff at x=500. My failing clicks were
15-25 px left of each label's rect, and a selectable label's rect starts at its
own text, so a click on the gap before it does nothing. No code change is
warranted; the lesson is to click label centres, not estimates.

## Dec 19, 11:42pm - what unit 11 needs, precisely

Unstage and branch switching are server work, not just client controls. The
client already posts `{"operation": "stage" | "commit" | "push", "value": …}` to
`/api/v1/threads/{id}/git`, and the handler is `git_action` in `src/panels.rs`
(route registered at `src/panels.rs:117`). So the next run adds:

- `unstage`: `git reset -- <path>` (or `git restore --staged <path>`), value is
  the path, output like stage's.
- `checkout` / `switch`: `git switch <branch>` with the branch as value, and a
  branch list to pick from (the git status output already reports `## master`,
  so the current branch is known; a list needs `git branch --format=%(refname:short)`).

Then the client side: an `Unstage path` button beside `Stage path` reusing the
same text field, and a branch row with a combo plus `Switch`. Drive both and show
the effect in the working tree status.

**Batch it with project removal (unit 14), which is also server work**
(`DELETE` on a project, plus the sidebar control), because any change under
`src/` rebuilds the `workbench` lib for the desktop too: 15-25 minutes on a
loaded box. One lib edit, one server build into `target-server`, one desktop
build, then drive all of it.


## Dec 20, 5:10am - the composer's inert glyphs come out, and what the unit still lacks

The composer footer drew T3's paperclip and dictation mic as muted glyphs with
nothing behind them: attachments have no client upload path at all, and voice is
server-only. A muted control that does nothing reads as broken, not unfinished,
so both glyphs are gone. The slots stay: 18 px on the left for the paperclip and
16 px before the model chip for the mic, so the send arrow and the chip sit where
the measurements put them. The paperclip comes back with the upload path
(`attachments::prompt_from_request` already exists server-side) and the mic with
unit 16's dictation. Nothing was dropped by accident - check the commit that
removed them before adding either back.

Composer, what is actually driven: send arrow, plain Enter send, Mod+Enter send,
Shift+Enter newline, per-thread drafts that park on a switch and come back, the
Chat settings page with T3's three send-shortcut modes, and queue-vs-send (two
prompts queued during a run, drained in order). What it still lacks is
attachments and T3's follow-up/steer mode.

## Dec 20, 6:35am - per-thread model choice is driven, and the chip opens a picker

Unit 3 was counted partial with nothing behind it. Two things are now real.

The registry read: `/api/v1/providers` is fetched on start and the provider rows show
each provider's availability with the host's own `(unavailable)` tag - Codex,
OpenCode and Codex-with-approvals available on this box, Claude, ACP, Cursor, Pi,
Kiro, Muse, fx and Google Antigravity not (runs 192, 195).

Per-thread model choice, end to end: the header `...` editor set thread 3's model to
`gpt-5.4`; the thread payload came back `provider: codex, model: gpt-5.4`, the header
line read `Provider: codex (gpt-5.4)`, the composer chip read `gpt-5.4`, and the next
prompt ran as run 28 under those settings (run 193). The composer chip was inert
before; it now opens a Model window that lists the providers with their availability,
carries the model identifier, and applies through the same `/api/v1/threads/{id}`
settings call the header editor uses. Choosing `gpt-5.3-codex` there moved the header
and the chip (runs 195, 196). Changing provider clears the model, because an
identifier from the old provider means nothing to the new one.

What it still is not: T3's picker is a menu that reads a model catalogue from the
server, with a per-model effort column; here the model is a free-text identifier and
the window is a plain egui window, not T3's menu. The server does accept an
`model#effort` suffix, so the effort column can land on top of this without a schema
change. Provider settings and credentials screens are still absent.

One build trap worth keeping: `cargo build --target-dir target/dev-fast` from the repo
root produced `target/dev-fast/dev-fast/gravel`, not `target/dev-fast/gravel`. The
harness was launching the stale binary and the first capture still showed the removed
glyphs. Pass an absolute `--target-dir` and check the binary's mtime before trusting a
capture.

## Dec 20, 6:50am - the effort column is driven, and upstream has no models endpoint

Effort, end to end: the Model window now carries T3's reasoning levels as a column under
the model field - Default, Low, Medium, High, Extra high, the four levels the server's
`effort` field accepts. Choosing Medium applied through `/api/v1/threads/{id}` and the
thread payload came back `gpt-5.3-codex#medium` (run 198). Reopening the picker shows
Medium selected, and the header line and the composer chip both show `gpt-5.3-codex`,
not the raw `#medium` suffix (run 199). The suffix is stripped for display in two places,
so a future change to the display has to keep both in step.

The upstream question, answered from T3's own source: there is no models endpoint. Each
provider's status payload carries the catalogue as `models: ServerProviderModel[]` -
slug, name, shortName, aliases, badge, isCustom, isDefault, capabilities - with
`subProviders` for grouping (fx's backends) and `optionDescriptors` for effort
(`packages/contracts/src/server.ts:328-337`; built by
`packages/provider-core/src/server/ModelCatalog.ts`; per-provider catalogues live in
`packages/provider-kiro/src/server/status.ts` and its siblings). The picker asks the
server for the provider status on every open, so "newly released models" arrive through
that same payload.

That is the shape to match here: add a `models` array to `/api/v1/providers` with slug
and name, and have the picker list it instead of a free-text field. Until then the model
stays free text, which is a recorded limit, not a guess.

## Dec 20, 6:55am - the provider payload carries a models array

`/api/v1/providers` now serves `models: [{slug, name, isDefault}]` per provider, the
same field name and shape T3's provider status uses
(`packages/contracts/src/server.ts:334`). The list is not invented: it is the set of
identifiers T3's contracts name for each provider - codex `gpt-6.3-astra` (default),
`gpt-6-astra`, `gpt-5.6-sol`, `gpt-5.6-terra`, `gpt-5.4`, `gpt-5.3-codex`,
`gpt-5.3-codex-spark`; claude `claude-opus-5-5` (default), `claude-haiku-5-5`,
`claude-sonnet-4-6`, `claude-opus-4-6`; opencode `openai/gpt-5` (default). Every other
provider reports an empty array, and the picker says so rather than filling the gap.

The difference from upstream, recorded: T3 asks each provider CLI for its catalogue at
runtime and refreshes it in the background, so a newly released model appears without a
release. This layer has no probe, so the list is the contract constants; adding a probe
is what closes that gap.

The desktop picker lists the served models as selectable rows (default marked) and keeps
the text field below for an identifier the list does not carry. The effort column sits
under it unchanged.

## Dec 20, 8:00am - the picker reads the served catalogue, and the window fits

The fixture now runs the rebuilt server (`target-server/dev-fast/workbench`, same data dir
and token). `/api/v1/providers` returns seven codex models, four claude models and one
opencode model, each list with its default marked, and empty arrays for every provider
whose models this layer cannot name.

Driven end to end: the Model window lists the served models, choosing `gpt-5.6-terra`
moved the header to `Provider: codex (gpt-5.6-terra)`, the composer chip to
`gpt-5.6-terra`, and the stored thread to `codex` / `gpt-5.6-terra#medium`; the next
prompt ran as run 30 under those settings (runs 200-203).

One defect found and fixed on the way: with eleven providers drawn as rows the window was
taller than the screen and its title went off the top edge. The provider list is a
dropdown now, as T3's menu is, and the whole window fits with the model list, the custom
identifier field, the effort column and the buttons visible at once (run 203).

What still keeps unit 3 partial is not the picker: provider credential and setup screens
do not exist here, and T3 has them. The catalogue difference stands too - T3 probes each
CLI at runtime, this layer serves the contract constants.

## Dec 20, 9:35am - a worktree thread is created in the app, and its directory goes with it

The create path was blocked by the sidebar, not the server: with eleven providers drawn as
rows, the new-thread form's branch field and Create button sat below the bottom of the
sidebar and could not be reached. The provider list scrolls inside a fixed height now, and
the rest of the form stays visible.

Driven (run 216, 1100x1000 frame): project `forge-fixture`, title `Worktree fixture`,
branch `wt-fixture`. Thread 5 came back with `cwd /tmp/gravel-r38/worktrees/2/a601728d...`,
the directory holds the checkout and `git rev-parse --abbrev-ref HEAD` there says
`wt-fixture`.

Cleanup, driven: archiving and deleting thread 5 removed that directory and left
`worktrees/2` empty. The guard is in the code: only a path under the managed worktrees root
is removed, so a thread whose working directory is the project itself can never take the
project with it.

Two things still missing for the unit: T3 shows the worktree's branch in the thread, and
here it is only the working-directory path; and the delete was driven through
`POST /api/v1/threads/{id}/delete`, the endpoint the Archived page calls, rather than by
clicking that page for a worktree thread.

A note for the next attempt at this form: the sidebar's project and provider rows are
`selectable_label`s, so a click has to land on the text (x about 30), not on the empty
space to its right, or nothing is selected and the thread is created in the default
project - which fails silently when that project is not a git repository.

## Dec 20, 10:36am - Worktrees closes: branch in the header, delete from the Archived page

Three pieces, each driven.

The header names the worktree's branch. The Chat header reads `Working directory:
/tmp/gravel-r38/worktrees/2/12dbf5... · Worktree: wt-header`. The branch comes from the
git view's `## <branch>` status line, and the line only appears when the thread's working
directory is not the project's own path - a plain thread says nothing extra. A detached
HEAD has no branch to name, so it shows nothing rather than a placeholder (run 217).

Deleting from the Archived page now works, and it removes the worktree. Archiving from the
thread menu and clicking the row's delete icon took the thread and its worktree directory
with it, leaving the project's worktree root empty (runs 218-221).

The reason the Archived page had been empty is worth remembering: the thread list omits
archived threads unless the request asks for them (`show_archived`), and only the thread
menu's "Archived threads" button set that flag. Reaching the page through Settings > Archive
left it unset, so the page read "No archived threads" however many there were. Selecting
Archive in the settings nav now sets the flag and refetches.

Unit 4 is real: 9 of 18.

## Dec 21, 2:25pm - The first hour, driven end to end on the installed tarball

Everything below was driven through the GUI against a fresh data dir
(`/tmp/firstrun-dataB`) and the scratch project `/tmp/firstrun-proj`, not posted to the
routes by hand: install the tarball, start with no data dir, add the project, create a
thread, run a real codex turn ("ready", 15799 input / 5 output tokens), run a one-off
command, open an interactive terminal (state Running, live prompt), attach README.md with
the paperclip, type the prompt, click the send arrow, quit, reopen (same thread, transcript
intact).

Two things this walk changed:

- The provider's stderr no longer reaches the transcript as chat. It used to arrive as
  `stderr: ...` status rows and read like wire format leaking into a first run. The rows
  are hidden now, and shown only for a turn that failed, where they are the only
  explanation the user gets.
- An attached file shows as a chip on the user's bubble (`README.md · 53 B`) instead of its
  pasted contents. The server still stores the prompt with the file's text inlined; the
  desktop splits that back out at render time (`split_attached_files` /
  `attached_file_chips`).

Both the paperclip and the send arrow print their own rect when `GRAVEL_RECT_LOG=1` is set
(`RECT attach|send x= y= w= h= ppp=` on stderr, which the launch script writes to
`/tmp/firstrun/app.log`). Drive clicks from those rects, not from the picture: the captures
are scaled, and a click placed by eye lands on whatever row happens to be under that point.
Run the click and the typing in ONE script: the first click of a fresh script after a focus
change can land on the previously focused widget, which is what made the send arrow look
dead for several runs when it was fine.

## Dec 21, 2:25pm - Open: a failed run explains nothing, and the stderr is lost

A real codex turn failed once with `codex exited with exit status: 101` (Run #3). Three
identical sends afterwards succeeded, so it was a transient codex crash, not the install.
But the failure left no diagnostic anywhere: the transcript said only the exit status, the
`runs` table is `id/thread_id/status/started_at/ended_at`, there is no log file in the data
dir, and the app writes no tracing output. `HANDOVER` is the only place the shape of it
survives.

It reproduces without codex: launch the app with
`T3_CODEX_BIN=/tmp/fakebin/codex-fail`, where that script prints one line to stderr and
exits 101. The run fails with the same bare message. The stderr capture that should supply
the reason looks correct on the page - `drain_stderr` reads to EOF and keeps a bounded tail,
`finish_stderr` waits 2s for it, and the bail at `provider.rs:615` appends
`; stderr: <tail>` when the tail is not empty - so the tail is arriving empty for a process
that wrote one line and exited. Find out why before adding a second capture path: the next
unit is to keep that tail with the run (`runs` has no column for it yet) and show it under
the failed turn, which is what the display half in `workbench-desktop.rs` already expects.

Related, and worth a line of its own: pointing `T3_CODEX_BIN` at a binary that fails
*slowly* (prints, sleeps 2s, exits 101) does not fail the run at all - the app fell back to
`codex` on PATH and the turn completed (79309 input tokens). A configured provider binary
is being silently swapped when it does not answer quickly. That is a second way a run can
say nothing about what it actually used.

## Dec 21, 2:52pm - Answered: the stderr was never lost, the server was old

The open question above has a cause, and it is not the stderr capture. The provider's
stderr was arriving fine; the process that failed was an *old server binary*. The app
started at 2:14pm was talking to a `workbench` built at 11:31am, which predates the change
that appends `; stderr: <tail>` to a failed turn's error. So the app's own display code was
new and the thing that produced the message was not, and the message read as if the reason
had been thrown away.

Rebuilding both binaries and restarting the server made the same forced failure explain
itself on the first try:

```
codex exited with exit status: 101; stderr: error: failed to start app-server: provider credentials missing
```

A failed turn now shows that line once. The per-line `stderr:` rows are hidden when the
turn's own error line already carries the tail, because otherwise the same sentence appears
twice (run 528 showed both, run 530 after the change showed one). On a turn that succeeds,
stderr stays out of the transcript entirely.

The real gap this exposed is the one already named in this file: a managed server outlives
its client, and a later app adopts it. That is not only a 401 hazard - it means the app can
run against code older than itself, and everything the app was tested for can be silently
absent in the thing that actually does the work. Any result read off a walk is only as new
as the server it talked to. Restart the server as part of a walk after rebuilding, and when
a behaviour looks wrong, check the server binary's mtime before reading the source.

The diagnostic that settled it was four env-gated `eprintln!`s in `provider.rs`
(`GRAVEL_STDERR_DEBUG=1` prints drain start, each line's length, the tail size at EOF, and
the tail size at the non-zero exit). They did their job and were reverted; if this class of
question comes up again, that is the shape to reach for, and the server's stderr has to be
redirected to a file because the app does not capture it.

## Dec 21, 3:23pm - The orphan server: clean quit was fine, the kill case is not

Correcting an earlier entry in this file: a *clean* quit already stopped its server. `Drop`
for `ManagedLocalServer` sends SIGTERM, and closing the window took the server down with it
(run 535: one server while the app ran, none after the window closed). What left orphans was
my own harness killing the app with a signal, which skips every destructor - so the 11:49am
note overstated the gap.

The gap that is real: SIGKILL the app and the server stays on the port. The fix in progress
is for the server to watch its client. The desktop passes `WORKBENCH_PARENT_PID` and
`WORKBENCH_PARENT_COMM` when it starts a managed server; the server polls every 2s, treats a
missing pid *or* a pid whose `/proc/<pid>/comm` no longer matches as a dead client, and
exits. The pid alone is not enough because pids are reused - the first version used only the
pid and the reused number read as a living parent.

Status: the watchdog works when driven by hand (a server started with a parent pid that then
dies exits within 2s and logs "desktop client exited; stopping managed server"), and it does
**not** fire for a server started by the app. Checked on the failing server: it is the fresh
binary, its environment carries the right pid and comm, the parent pid is genuinely gone
(`kill -0` says no such process), and it is still listening a minute later. So the difference
is in how the app starts it, not in the check. That is the next thing to look at - start with
whether the app's spawn path reaches `serve()` at all, and whether the thread is created:
`ls /proc/<pid>/task` plus a `eprintln!` at the top of `watch_parent_process` in a debug build
settles both in one run.

## Dec 21, 4:15pm - Closed: the server now goes when its client goes

The open question in the entry above is answered, and the answer was in the exit path, not
in the watch.

The watchdog did run in the app-spawned server - an env-gated file log proved it, with one
poll line every 2s and `alive=false` on the poll after the app was killed. It then stayed
alive anyway. The same server started by hand with a *live* stderr reader exited correctly,
so the difference was the pipe: the app captures the server's stderr, and when the app dies
that pipe has no reader. The exit path logged `tracing::warn!` to that dead pipe and then
called `std::process::exit(0)`, and the process never left. Reproduced without the app at
all: run the server with `2>&1 | head -1`, kill its parent, and it hangs with `alive=false`
already written. `_exit(0)` instead of `exit(0)` closes it - there is nothing to flush and
nobody left to read it, and the ordinary exit path can block on a stdio lock while another
thread is mid-write.

Verified both ways on the installed binary, each on a fresh data dir: SIGKILL the app and
its server is gone within a poll or two (workbench count 1 -> 0); close the window and the
server is gone too, as before.

How it works, for the next reader: the desktop passes `WORKBENCH_PARENT_PID` and
`WORKBENCH_PARENT_COMM` when it starts a managed server. The server polls every 2s and treats
a missing pid, or a pid whose `/proc/<pid>/comm` no longer matches, as a dead client. The
comm check is not decoration - the first version used the pid alone and a reused pid read as
a living parent. A server started by hand has neither variable and is left alone, which is
what you want when the server is the point. The watch is `#[cfg(unix)]`: on Windows the drop
path is still the whole story, and a Windows build would need a job object.

Nothing to do with the desktop's own quit path: that already worked, through `Drop` on
`ManagedLocalServer`.

## Dec 21, 6:10pm - Settings opens without a thread

The settings icon was drawn in the sidebar utility row but `settings_live` was tied to
`selected_thread`, so on a fresh data dir - no project, no thread, exactly the state a person
is in after installing - the gear was there and clicking it did nothing. It is live whenever
the row is drawn now, and driven: fresh data dir, no thread, click the gear, the Settings
page opens on General (run 564).

The same frame shows the server line from the entry below, on a fresh install:
`Server workbench 0.1.0 · pid 884924 · built 11m ago · older than this app (built 1m ago)`,
with the binary path under it. That warning was accurate - the app had just been rebuilt and
the server had not.

For the next person driving this: the settings icon prints its rect under `GRAVEL_RECT_LOG`
(`RECT icon-Settings x=118.5 y=863.0 w=26.0 h=26.0`), so it can be clicked from the widget
rather than from the picture, the same way the paperclip and the send arrow are. And a first
click in a fresh script run can be swallowed after a focus change - click something harmless
first, then the target.

## Dec 21, 6:52pm - The first-run row: two pages that claimed a thread that was not open

Walked the other three sidebar icons in a window with no project and no thread, the state a
person is in after installing.

Usage was honest: "No usage recorded in this window." is true with no thread.

Pull requests and Issues were not. Both said "No open pull requests for this thread." and "No
issues linked to this thread." with no thread open - a statement about something that does not
exist - and both drew a live `Refresh` whose click was gated on `selected_thread`, so it
looked pressable and did nothing. They now say "Select a thread to see its pull requests." /
"...its issues.", and `Refresh` is not drawn at all when no thread is open (runs 570-571).

Back and Forward in the title row were already right: they are gated on the thread history
index, so they are inert until there is history to move through. The top-left button that
looks like a menu is the sidebar toggle, and it works.

The general rule this keeps proving: a control whose effect depends on a selection must
either say so or not be drawn. Inert-with-a-tooltip is not enough on a first run, because
nothing on screen tells the person what they are missing.

## Dec 21, 7:34pm - The connection screen: the main pane was inviting a thread that could not exist

Audited the screen a person lands on when nothing is connected. Most of it held up: Start
local server is genuinely disabled while the Managed local server box is unticked, Stop local
server is disabled with nothing running, and Remove profile is disabled until a profile
exists. Save profile with an empty label does the sensible thing and names the profile after
the URL (`127.0.0.1:7878`), which then enables Remove profile.

What was wrong was the main pane. With no connection it said "Select a thread - Choose a
thread in the sidebar to read its transcript and send prompts, or create a new thread to get
started", while the sidebar was empty and no thread could be created. It now says "Not
connected - Set the server URL and token above, then Connect." whenever there is a connection
error, and keeps the select-a-thread copy for the case it describes: connected, with no
thread open (conn4 and connected-empty).

The predicate took two tries: the reach-the-server failure is stored in `error`, not
`connect_error`, so the first version changed nothing and looked like it had not been applied.

Note for anyone driving this screen: it is the one place with a real menu bar (File, View),
because it draws its own top panel; the connected window's top-left button is the sidebar
toggle, not a menu.

## Dec 21, 8:15pm - The new-thread and Add-project forms on a clean install

Last of the first-run surfaces: the two sidebar forms, driven on a fresh data dir
(`/tmp/clean-A`) with no project and no thread.

**Add project** (folder icon, top of the sidebar) opens, and its "Add project" button is
correctly disabled while the path is empty - clicking it does nothing because it is not
live, not because it is a dead control (`add_enabled(can_add, ...)` where `can_add`
requires a non-empty trimmed path). One real defect: the name field's hint was
"Name (optional - defaults to the folder name)" in a sidebar narrower than that sentence,
so it rendered cut mid-word as "defaults to the folde...". It now reads "Name (optional)".

**New thread** (compose icon) said the right thing - "Add a project first: the folder
button at the top of the sidebar opens the form." - and then drew the entire form anyway:
title field, provider chips, model field, Writable workspace toggle, branch field and a
Create thread button that could never enable, because `can_create` needs a project. That
is the same defect as an inert control, one step quieter: a screen of fields inviting work
that cannot be completed. The form now stops at the sentence when there are no projects
(`if !self.projects.is_empty()` around the body); the sentence is the whole form.

Driven after the change: `fix2-s3.png` (new thread: heading, Project, the sentence,
nothing else) and `fix2-addproject.png` (Add project with the shortened hint).

What is still not credited on these two forms: the Add project form has no folder picker,
only a typed absolute path (T3 has a native picker); a path that is not a directory and a
path that is already a project are rejected only after the request, with the error landing
where the form cannot show it.

## Provider instances, run half (Dec 21, 9:33pm UTC)

A thread's provider string now names a provider instance when the store has one
under that id, and a driver otherwise - T3's `defaultInstanceIdForDriver`, so a
second account needs no schema change. `provider_instances::resolve` returns the
driver plus that instance's readable environment, and `RunRequest::env` carries it
to the spawned process, so `codex-b` really runs with its own `CODEX_HOME`.

Proved on a fresh data dir: a thread created with provider `codex-b` (the same
codex binary on an empty `CODEX_HOME`) ran as that unauthenticated account and
failed with 401 Missing bearer; the same thread switched to `codex` answered
"ready", with no second-home environment in its rows.

Still missing, in order: a screen that offers an instance (the wizard), so a
person can pick a second account without the API; the per-instance auth line on
that screen; and T3's rule that an instance may not shadow a driver id.

## Dec 23, 3:45am - The new-thread account list: no cut rows, no names past the panel

The picker pass run 31 deferred, driven with four codex accounts (one named
"work - acme corp (chatgpt business)") and opencode with a single account, at
1100x780.

What the old list did, in a shot: an account name ran past the sidebar's edge and
was cut mid-word with no sign it had been; the third row was cut through its
middle by the fixed 84 px box; and the Model label sat hard against the cut
text. It did scroll, but nothing said so.

What it does now: each row is a full-width target whose name elides with an
ellipsis and whose id keeps its width at the far end of the row (the id is what
the thread stores, so it does not give way to the name); a name that elided
carries the full text as its hover text. The box around the list is gone: the
sidebar's own scroll reaches every row, so nothing is ever cut through, and the
Model label keeps its normal spacing after the last row. Clicking a row still
moves the selection - driven, the pill moved from Codex to OpenCode.

The numbers behind "the box cut a row": inside a ScrollArea the rows were laid
out at a 26 px pitch while the same rows outside it are 29.7 px apart, so a box
sized from the outer spacing always ended part-way into a row. Rather than chase
that pitch, the box went away.

Fixture left clean: no threads, no provider instances, project proj only.

## MCP servers, write half (Dec 23, run 33)

Settings > MCP now edits the environment's own servers, the way T3 does it:
they live in the server settings record `mcpServers` (`{enabled, transport}`,
transport either `{type: "stdio", command, args, env}` or
`{type: "http", url, headers}`, variables as `{name, value, sensitive}` rows),
not in any file on disk. Upstream's `AgentMcpServers.ts` is read-only on
purpose ("T3 never writes a provider's config"), and its own servers are
settings, so a `.mcp.json` write would have been a difference, not parity.

- `src/mcp_config.rs`: T3's `McpServerName` rules (lowercase start, `[a-z0-9_-]`,
  48 chars, `t3-code` reserved), transport checks, the row summary
  (`command args...` or the URL), `configured()` for the page, and `apply()`
  which sets or (`null`) removes one server in a settings record.
- `POST /api/v1/mcp/servers` `{name, config}` writes it; `config: null` removes.
  Answers the list read back from the store. `GET /api/v1/mcp/servers` now
  sends `configured` beside the agent-file `servers`.
- Desktop: the page's first section is the environment's servers with
  `Add server`, per-row `Edit` and a two-click `Remove`; the form is T3's
  `McpServerDialog` (name, stdio/http, command, one argument per line, env or
  header rows with a `secret` switch). A rename stores the new name and then
  removes the old one. The agent-file list stays read-only below it.

Driven (1100x780, server /tmp/gravel23): Add server with command `npx`, args
`@modelcontextprotocol/server-filesystem` and `/tmp`, saved from the form; the
store then held `mcpServers.files` in the shape above and the list drew
`npx @modelcontextprotocol/server-filesystem /tmp`. Edit changed the command to
`node` (store and list both read `node @modelcontextprotocol/...`), and Remove
(two clicks) emptied the record back to `{}` with the page's empty state.
By API, on the same server: an http server with a header reference stored and
listed (`summary` = its URL), an invalid name answered 400, and removing it
left `mcpServers: {}`.

Not built, and not to be claimed: a saved server does not reach a run. The
provider session path still sends `mcpServers: []` (T3 hands its settings
servers to each session), so a live tool call needs that plus a signed-in
provider; codex is signed out on this host. There is no secret store here
either: a `sensitive` value is stored in the settings row as typed, where T3
moves it behind its vault. The http transport was proved through the route, not
by hand in the form.

## A saved server reaches a session (Dec 23, run 34)

**What changed.** `RunRequest` carries `mcp_servers` now: the environment's
servers in the shape upstream sends over ACP (`acpUserMcpServers` in
`packages/provider-acp/src/server/adapter.ts`). Enabled servers only, sorted by
name; stdio as `{name, command, args, env}` with no `type`, http as
`{type: "http", name, url, headers}`; every variable a `{name, value}` pair; a
value that is redacted and empty dropped (upstream's `mcpServerVariableRecord`);
a bare command resolved on the agent's PATH, with the server's own variables
able to move it, falling back to the text as typed (upstream's
`resolveExecutable`). `mcp_config::session_servers` builds that list,
`server.rs::run_request` reads the merged settings at the run so a server saved
a moment ago reaches the next turn (a settings record that cannot be read
refuses the send rather than running without the user's tools), and `acp.rs`
sends the list in `session/new` and `session/load` where it sent `[]`.

**What proves it, and what does not.** Unit tests cover the payload builder
(`mcp_config`: sorting, enabled-only, stdio/http shapes, redacted-empty dropped,
PATH resolution) and the ACP request builder (`acp`:
`session_params_use_absolute_cwd_and_carry_the_servers`). What is not yet
captured is the wire: no run has been driven against a fake ACP agent that logs
the `session/new` params it received, so "the session actually got them" rests
on the builders and the read at `run_request`, not on a captured frame. That
capture is the first thing to do next - the fake agent in `acp.rs`'s tests
already logs every frame, and the same script run under a real server would
prove the whole path.

**Where the servers still do not reach.** Only the generic ACP adapter carries
them. `extra_providers.rs` (kiro, fx, antigravity, pi, muse) has its own ACP
client and still sends `mcpServers: []`; the codex, claude and opencode drivers
have no MCP injection at all, where upstream hands servers to each of them its
own way (Claude through the SDK's `mcpServers`, Codex through its config). The
websocket `tools.list` still answers an empty gateway list. A live tool call
also needs a signed-in provider, and codex is signed out on this host.

## The sensitive value has no secret store here (named gap)

**Upstream.** A `sensitive` MCP variable never sits in `settings.json`. The row
keeps `{value: "", valueRedacted: true}` and the value lives in
`<state>/secrets/<name>.bin` - directory 0700, file 0600, written to a temp
file and renamed (`apps/server/src/auth/ServerSecretStore.ts`). The name is
derived from where the server lives and which variable it is
(`mcp-<env|project-<b64 id>>-<b64 server>-<env|header|oauth>-<b64 variable>`,
`mcpServerSecretName` in `apps/server/src/mcpServerSecrets.ts`). Every client
read passes through `redactMcpServerSecrets`, and session preparation
materialises the value (`materializeSettingsSecrets`), so the provider session
gets the real value in its env or headers while the settings file, the settings
API and the UI only ever see the redacted row. Sending a redacted row back keeps
the stored secret; a rename carries `storedAs` so the value moves with it.

**Here.** There is no secret store, so a `sensitive` switch is a label, not a
protection: `POST /api/v1/mcp/servers` stores the value as typed in the settings
record, `GET /api/v1/settings` and `GET /api/v1/mcp/servers` return it in clear,
the dialog shows it, and `session_servers` passes it as typed. Anything that can
read the settings - a client of this server, a paired device, a copy of the data
directory - sees the value. That is the difference: upstream's row is a pointer,
this build's row is the secret.

**What it would take.** (1) A file store: one file per secret under
`<data dir>/secrets`, dir 0700, file 0600, temp-and-rename, named from (owner,
server, variable kind, variable name) the way upstream names it. (2) Redaction
on every read - `configured()`, the settings GET, the page - blanking a
sensitive value and setting `valueRedacted`, with a "stored" placeholder in the
dialog. (3) `apply()` treating `{value: "", valueRedacted: true}` as
keep-the-stored-secret, and moving the value on a rename (`storedAs`).
(4) Materialisation inside `session_servers`, dropping a value that is not in
the store (that rule is already there). (5) Tests: a sensitive value never
appears in a settings read, and the session payload carries it. This build
already has the redaction convention for provider instances
(`provider_instances::environment_of` blanks values on the way out and drops a
reference it cannot read); the store itself is the new piece, and nothing else
here depends on it.

## The session gets the servers, and two drivers carry them (Dec 23, run 35)

**Captured frame.** Built HEAD (`dev-fast`) and served it on a fresh data dir
with `WORKBENCH_ACP_COMMAND=python3` and `WORKBENCH_ACP_ARGS` pointing at the
same fake agent `acp.rs`'s tests use, which logs every frame it receives.
Project created, two servers saved through `POST /api/v1/mcp/servers` (stdio
with args and an env var; http with two headers, one marked sensitive), a thread
on provider `acp`, one prompt through `POST /api/v1/threads/1/send`. The agent
logged `initialize`, `session/new`, `session/prompt`, and the `session/new`
params carried `mcpServers` with both servers: stdio untyped
(`name/command/args/env`), http typed (`type: "http", name, url, headers`),
variables as `{name, value}` pairs. So "the session got them" is a capture now,
not a builder test. Scratch that made it: `/tmp/p35/capture.sh` (steps) and
`/tmp/p35/received.jsonl` (frames), on the VM, disposable.

**What the frame does not show.** The sensitive-marked header is in the frame in
clear. The redaction rule that exists (`mcp_config::variable_pairs` drops a
variable marked redacted with an empty value) cannot fire from the app because
there is no secret store: the write path stores a sensitive value as typed and
refuses a sensitive row with an empty value. The capture proves the transport,
not redaction; the store described in the previous section is still the missing
piece, and until it exists a `sensitive` switch is a label.

**Codex and Claude carry the environment's servers.** `provider.rs` gained
`insert_mcp_args`, which adds the provider's own flags ahead of the `--` that
ends option parsing. Codex gets one `-c mcp_servers={...}` table (one entry per
server: `command/args/env`, or `url/http_headers`); Claude gets `--mcp-config`
with the `{"mcpServers": {...}}` map (`type: "stdio"` with `command/args/env`,
`type: "http"` with `url/headers`). Both follow upstream's builders
(`codexUserMcpServers` in `apps/server/src/orchestration-v2/Adapters/
CodexAdapter.ts`, `claudeUserMcpServers` in `ClaudeAdapter.ts`), and neither
writes the provider's config file. Three unit tests cover the two payloads and
the empty case. Not driven live: codex is signed out on this host and claude is
not installed, so the proof is the argv the tests pin.

**What is left, and why.** OpenCode has no flag to carry servers: upstream
registers them through the OpenCode app's own MCP API at runtime
(`client.mcp.add` in `packages/provider-opencode/src/server/v2/adapter.ts`), so a
one-shot `opencode run` has nothing to attach them to and nothing was invented.
`extra_providers.rs`'s `[]` is upstream-faithful for kiro, fx and antigravity
(provider-kiro and provider-fx never pass servers; `AntigravityDriver.ts` passes
`mcpServers: []` at both its session and text-generation runtimes), and pi and
muse receive T3's own gateway server rather than the user's (`provider-muse`
builds `mcpServers["t3-code"]` as streamableHttp at the session endpoint;
`provider-pi`'s extension connects to the same gateway). Those five can only
carry the user's servers once this build has a gateway.

**tools.list answers the servers.** Upstream returns
`{mcpServers: [{name, summary, definedBy, settingsEnabled, enabled}], skills:
[{name, description?, providers, settingsEnabled, enabled}]}`
(`apps/server/src/ws.ts` plus `listAgentTools` in
`apps/server/src/mcp/resolveAgentTools.ts`). The websocket method now answers the
environment's servers from the settings store in that shape (`definedBy` always
`"settings"`, both switches the stored `enabled`, `summary` the command line or
URL and never a secret) and the same skills as before. Project-level and
per-thread server overrides do not exist here, so there is no `"project"` value
and the thread input is ignored.

Suite after the last edit: 441 lib (439 passed, 2 ignored), 3 i18n, 140 http, 3
desktop-local - all green, run as `cargo test --profile dev-fast --lib --tests`.
Plain `cargo test` also builds `examples/table_scroll.rs`, which needs
`--features desktop` and fails without it; that is pre-existing and unrelated.

## The sensitive value has a store (Dec 23, run 36)

**What changed.** A `sensitive` MCP variable no longer sits in the settings
record. `src/mcp_secrets.rs` is the store upstream has: `<data dir>/secrets`,
directory 0700, one file per value at 0600, written to a temp file in the same
directory and renamed, named the way upstream's `mcpServerSecretName` names it
(`mcp-env-<b64 server>-<env|header>-<b64 variable>`, base64url, no padding).
`mcp_config::apply` takes the value out of the row and leaves
`{ "value": "", "sensitive": true, "valueRedacted": true }`; `redact_secrets`
runs on every merged settings read, so `GET /api/v1/settings`,
`GET /api/v1/mcp/servers`, the settings page and the generic settings route
never carry the value; `session_servers` materialises it from the store and
drops a redacted row whose file is gone rather than sending an empty token. A
row that comes back empty with the redacted mark keeps the stored value (the
trap run 27 hit on provider instances), a rename carries `storedAs` so the value
moves with it, and removing a server removes its files. The generic
`POST /api/v1/settings` route with `mcpServers` goes through the same
extraction, so it is not a way around the store.

**The capture.** The same fake agent as run 35, under a real server on a fresh
data dir: a stdio server and an http server whose `Authorization` header was
saved sensitive through `POST /api/v1/mcp/servers`. `GET /api/v1/settings` and
`GET /api/v1/mcp/servers` both show `value: ""` with `valueRedacted: true`, and
neither body contains the value; the file is `0600` under `secrets/`; and the
`session/new` the agent logged carries `{"name": "Authorization", "value":
"Bearer sk-live-2f9c41"}`. Steps and frames: `/tmp/p36/capture.sh` and
`/tmp/p36/received.jsonl` on the VM, disposable.

**Left.** The settings page still shows an empty field rather than a "stored"
placeholder for a redacted value; project-scoped servers (the
`project-<b64 id>` owner segment) do not exist here, so the owner segment is
always `env`; and the other drivers still inject nothing (previous section).

Suite after the last edit: 448 lib passed (2 ignored), 3 main, 0 desktop-local, 141 http, 3 i18n - all green via `cargo test --profile dev-fast --lib --tests`.

## Run 37: a saved secret reads as stored, and worktrees designed

**A sensitive value in Settings > MCP no longer looks lost.** The read path was
already right - the settings row comes back as `{"value":"","sensitive":true,
"valueRedacted":true}` - but the dialog drew that as an empty field, so a person
reopening a server could not tell a stored secret from a cleared one. T3's own
dialog does three things here (`McpServerDialog.tsx`, `keepsSavedValue` in
`mcpServerForm.logic.ts`), and this build now does the same:

- the value field's placeholder reads "Saved. Type to replace it." while the
  environment holds the value (it is "value" otherwise);
- the field is masked (`TextEdit::password`) whenever the row is sensitive, which
  a redacted row always is;
- the "secret" checkbox is disabled while the saved value is untouched - typing a
  new value is what makes the row plain text again.

The draft type moved into the lib (`mcp_config::VariableDraft`, `variable_drafts`,
`variables_json`, `variable_problem`) so the form and the server share one rule and
the rule is unit-tested rather than only clickable: a kept secret goes back as the
empty redacted row, a typed value replaces it, and a renamed variable carries its
value through `storedAs: {server, variable}` (upstream's shape; the server now
honours it per row, not only per server rename). A save is refused client-side for
what upstream refuses: a missing or duplicate variable name, and a sensitive value
with nothing typed and nothing stored. A new row is sensitive by default, as T3's
`newVariableDraft` is.

**Not driven through the window this run.** The click harness these runs used
(`scripts/parity/clickcap.py`) is not in the repo any more, and it was the thing
that turned a label into a rectangle to click; the only rect hooks left in the
binary are the sidebar utility icons and the paperclip. So what is proven here is
the rule and the wire, not pixels: four lib tests pin that a redacted row reads as
saved, that a typed value replaces it in the store, that a renamed variable carries
its value, and that the form refuses what upstream refuses; run 36's http test
still pins that an empty redacted row written back keeps the stored secret. The
window proof is owed. Rebuilding a click driver is worth doing once, properly,
before the next UI-shaped unit rather than improvising one mid-run.

**Worktrees (functional unit 4): what upstream does.** Read from
`/tmp/t3src/apps/server/src`: a thread carries `worktreePath: string | null` and an
environment mode (`local` or `worktree`, default from `defaultThreadEnvMode` in
server settings). Managed worktrees live under `<base>/worktrees` (overridable by
a `worktreesDirectory` setting, absolute and never a filesystem root, with
`previousWorktreesDirectories` remembered), laid out as managed folder / repo /
branch. The server treats a client-supplied worktree path as untrusted and only
recreates one matching that layout (`makeIsManagedWorktreePath`). A turn whose
worktree has gone missing recreates it before starting, then runs the project's
setup script once per worktree and reports "Setup script exited with N in
'<path>'" when it fails; `WorktreeBranchSync` keeps the branch current, and removal
goes through `removeLinkedWorktree` (a linked-worktree check, a 5 minute timeout,
and a child process for deleting a huge `node_modules`). Storage cleanup keeps a
worktree while its thread is running.

**What this build will do next run** (not started, so nothing half-built): a thread
created on a new branch gets `<data dir>/worktrees/<project>/<branch>` made with
`git worktree add -b <branch> <path>`, the thread's session `cwd` becomes that
path, `GET /api/v1/threads/<id>` reports it, and deleting the thread removes the
worktree only when it is a linked worktree of the project and clean. Branch naming,
the project/`local` mode switch and the setup script follow upstream's shape.

**Gateway-backed drivers are their own unit.** `opencode`, `pi` and `muse` inject
nothing because upstream hands those three the servers through T3's own gateway
rather than argv or a config file; nothing truthful can be sent until that gateway
exists here. `kiro`, `fx` and `antigravity` get nothing from upstream either, so
this build's empty list already matches them. Codex and claude are done (argv
flags, three unit tests). The remaining work is one unit: build the gateway path,
then wire all three at once.

## The click driver is back, and where it still stops (Dec 23, run 38)

`scripts/parity/click.py` (commit 4bd0ce1) is the driver the last two runs
missed: it grabs the window, OCRs it (tesseract, installed on the VM 2026-12-23),
finds a label's box and clicks its centre. Icons come from the app's own
`RECT icon-<label>` hook under `GRAVEL_RECT_LOG=1`. Text goes to xdotool on
stdin (`type --file -`), which is the fix for the `-y` that run 33 lost to option
parsing. Steps: `shot:`, `click:LABEL[@n][~][+dx,dy]`, `clickicon:Name`,
`clickat:x,y`, `type:`, `key:`, `wheel:`, `move:`, `sleep:`, `expect:`, `rect:`,
`log:`.

**Proven.** On the 5fd398a build: `clickicon:Settings` opened Settings, `click:MCP`
opened the MCP section, `click:"Add server"` opened the dialog, all by label
(`/tmp/cap/mcp8-*.png`). Typing lands on :193.

**Where it stops, measured.** :192 has an Openbox WM whose 1x1 window holds the
X focus; `windowfocus` and `windowactivate` do not move it, so clicks land and
keystrokes vanish. Use `Xvfb :193 -screen 0 1280x900x24` (no WM) for typing.
Two more limits: `xdotool type` does not turn a newline into Return (send
`key:Return` between argument lines), and a field is best focused by clicking its
hint text (`click:files`, `click:npx`) rather than a label + offset.

**Next run, in this order.** (1) Finish the save on :193: `clickicon:Settings
click:MCP click:"Add server" click:files type:clicktest click:npx type:npx
click:Arguments+0,45 type:"-y" key:Return type:"@modelcontextprotocol/server-filesystem"
key:Return type:"/tmp/gravel23/proj" click:"Add server" shot:saved`, then read
`GET /api/v1/mcp/servers` to confirm the saved args still carry `-y`. (2) The
secret pair: on the same form `click:"Add variable"`, type a name, click the value
field, type a value, leave "secret" checked, save; then `click:Edit` and shoot the
row that now reads "Saved. Type to replace it." - that pair is the before/after.

**Worktrees (unit 4) were not started this run.** The upstream shape and the plan
are the two sections above and stand unchanged. What is already in the tree:
`add_thread`/`delegate` take `branch` and call `Server::worktree`
(`<data dir>/worktrees/<project id>/<random hex>`, `git worktree add -b`), and
`delete_thread` removes it with `git worktree remove --force`. What upstream has
and this does not: the managed `<root>/<repo>/<branch>` layout, reuse when a second
thread asks for the same branch, recreate-before-a-turn when the folder is gone,
the project's `runOnWorktreeCreate` script once per worktree (env
`T3CODE_PROJECT_ROOT` / `T3CODE_WORKTREE_PATH`), `worktreePath` on the thread
record, and removal only for a linked worktree, after a clean check, with a
timeout. `resolve_worktrees_dir` in main.rs already resolves the setting and has
tests but has no callers yet.

## Run 39 (Dec 23, ~01:20 UTC): the dialog's own rule, a multi-line driver, and worktrees

**The 400 was an empty field, not a late commit.** The two frames settle it:
on :192 (`mcp8-step05`) the Name, Command and Arguments boxes show "files",
"npx" and the three-line hint in the placeholder grey, with no focus ring, and
the three shots either side of the typing are byte-identical - nothing was
typed. On :193 (`t193-step05`) the Name box shows "clicktest" in the text
colour inside a focus ring. egui's `TextEdit` writes into the bound
`form.name` during the same frame's draw, and the button is evaluated after
that draw, so the submit reads exactly what the field shows; there is no
focus-loss buffer and no second variable. What was missing is the rule: the
dialog sent a nameless server and printed the server's raw 400. It now checks
the name with `mcp_config::name_problem` (the server's own rule, now `pub`)
before it sends, so "A server needs a name." appears at the field and no
request leaves.

**Other forms checked.** Settings > Edit account (stores its draft back each
frame before saving; no field read is stale), the Add provider wizard
(`validate_instance_id` and `environment_error` already refuse before it
posts), the MCP dialog (the only one that posted a field it never validated).
The composer's Enter path is the only `lost_focus` in the desktop and it is
not a dialog submit.

**Driver.** `type:` splits its text on newlines and presses Return between
lines, so one step fills a multi-line field; `--ocr-min-conf` was added
because a field's placeholder is low contrast (tesseract never read "npx" at
30). Both are documented in the script.

**Proven by pixels on :193** (`/tmp/cap/mcp11-*`): Settings > MCP > Add server,
name `clicktest`, command `npx`, three argument lines, one variable
`DEMO_TOKEN` typed with "secret" on, then Add server. The dialog closed, the
row drew, and `GET /api/v1/mcp/servers` answers
`summary: "npx -y @modelcontextprotocol/server-filesystem /tmp"` with
`args: ["-y","@modelcontextprotocol/server-filesystem","/tmp"]` - the three
separate arguments the newline fix was for.

**Open hole found while proving it.** `GET /api/v1/settings` returns that
sensitive variable's value in clear (`"value": "tok-123"`, `sensitive: true`)
and no secret file appears under the data dir. Run 37's redaction therefore
does not hold on this path: either `store_secrets` keeps the value when the
store write fails, or the settings read materialises it again. That is the
next run's first job, and until it is closed the settings page is not safe to
call secret-safe.

**Unit 4, worktrees: built.** A thread on a branch gets
`<root>/<repo>/<branch>` (upstream's managed layout, `repo` = the project
folder's name), and a second thread asking for the same branch reuses the
worktree that is there instead of failing on a second checkout. `git worktree
prune` runs before an add, so a folder deleted by hand can be laid out again at
the same path; a turn whose managed worktree is gone recreates it first and
runs the project's `runOnWorktreeCreate` scripts once with
`T3CODE_PROJECT_ROOT` and `T3CODE_WORKTREE_PATH`, failing with upstream's line
"Setup script exited with N in '<path>'". Deletion removes only a linked
worktree of the project, only in the managed layout, only when it is clean,
with a five-minute timeout; a dirty one is kept and logged. `worktreePath` on
the thread record was already right. Three tests pin the layout and reuse, the
setup script plus recreate, and the removal rules.

## Run 41-42 (Dec 23, 01:40-02:30 UTC): one write path, four proofs, and the shared-branch rule

**One write path (commit c1f5cb8, 7 files +144/-51).** The settings RPC behind
the settings page merged a patch straight into the stored blob, so a sensitive
MCP value written that way landed with no secret store behind it; the leak seen
in situ was worse still, because the fixture's server had been started from a
build older than the store and had no redaction at all. Every writer of the
record now goes through `ws::save_server_settings` (the `server.updateSettings`
RPC, the HTTP settings and MCP routes, the settings page, provider instances,
workflows, keybindings, the cleanup report, the device service), so the ingest
gate runs first and no route can carry a value into the blob.
`ingest_settings` drops a removed server's secrets instead of orphaning them -
and that exposed a latent 400: removal refused a name the new record no longer
held.

**The four proofs (`/tmp/proof42.sh`):** the save reply carries no value and the
row reads back `valueRedacted`; `GET /api/v1/settings` and
`GET /api/v1/mcp/servers` carry the value nowhere; the `server_settings` blob
holds no value while `/tmp/p40/server/secrets/mcp-env-...-QXV0aG9yaXphdGlvbg.bin`
is 0600 and holds `Bearer sk-run40-proof`; the `session/new` frame the fake agent
receives carries `Authorization: Bearer sk-run40-proof`. Pixels on :193:
`/tmp/cap/sec5-step13-typed.png` (Add MCP server, DEMO_TOKEN masked) and
`/tmp/cap/sec6-step05-savedfield.png` (Settings > MCP > Edit, "Saved. Type to
replace it.").

The staged `/tmp/proof40.sh` could not run: its token was 32 base64 characters
where `main.rs` wants 64 hex, and `WORKBENCH_ACP_COMMAND` is one argv[0] with no
shell, so the fake agent needs `WORKBENCH_ACP_COMMAND=/usr/bin/python3` with
`WORKBENCH_ACP_ARGS` as a JSON array.

**Worktrees (commit 0709003), and the shared-branch answer.** A thread on a
branch gets `<root>/<repo>/<branch>`; a second thread on the same branch reuses
it; a turn whose worktree is gone recreates it and runs the project's
`runOnWorktreeCreate` scripts; deletion removes only a clean linked worktree in
the managed layout, with a five-minute timeout. Run 41 left one behaviour open:
deleting one of two threads on a branch removed the worktree the other thread
was still on. Upstream keeps it. `getOrphanedWorktreePathForThread`
(`/tmp/t3src/apps/web/src/worktreeCleanup.ts`) answers a path only when no other
thread and no project checkout is on or inside it, and the delete dialog says
"This thread is the only one linked to this worktree"; the server's own
`thread.delete` never touches the worktree (`ThreadDeletion.ts` has no worktree
reference), and storage cleanup keeps a folder "shared by N threads". Recreate
before a turn is the separate net for a worktree that goes missing. So
`remove_managed_worktree` now keeps a worktree another thread, or a project
checkout, occupies, and
`deleting_one_of_two_threads_on_a_branch_keeps_their_worktree` pins it: with two
threads on one branch, deleting the first leaves the folder, and the last one
takes it.

**Fixture healed.** The 54733 fixture's `leakcheck` row was written before the
gate. Restarted on the new binary and written once through
`POST /api/v1/mcp/servers` with its own config, the row reads back
`valueRedacted`, its secret lives in a 0600 file under
`/tmp/gravel23/server/secrets/`, and `GET /api/v1/mcp/servers` no longer answers
`tok-123`. The proof, pixel and worktree servers (54740, 54745, 54746) and their
`/tmp/p40`, `/tmp/p43`, `/tmp/p44` data dirs are gone.
