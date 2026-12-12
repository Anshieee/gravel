# Workbench parity tracker

## Handoff (2026-12-12, Ruler rebuild + font-deferral A/B batch)

Current exact status-column counts: **161 Exercised / 325 Partial /
26 Pending / 0 Unverified** (total 512; unchanged). Suites green
at load ~7 (1-min avg at run start; box saturated by other
sessions): workspace 407 unit (+2 ignored) / 3 bin / 139 HTTP /
3 i18n, desktop-bin 11; mobile 86 unit / 19 behavior. Worktree
clean at this commit. No temporary instrumentation remains
(ruler marks reverted in batch 34; A/B variants built via
checkout/restore, tree verified).

Step 0 (the ruler): `scripts/bench/bench.py` gained an in-process
X11 meter (ctypes libX11: XQueryTree diff, XGetWindowAttributes
map_state, XGetImage sampling) replacing xdotool/xwd polling
(±50 ms quantization: duplicate 91.86 ms samples in results).
Validated against a probe window with known 40/80/150 ms delays
(9 trials): mapped recovered +0.8…+5.1 ms, first-frame
+2.5…+19.4 ms (one outlier; typical +3…+7 ms) — residual
resolution ~5–10 ms. Three metrics now reported separately
(9 runs, median/min/p90, per-run load + Mesa cache state in
`targets.first_frame`): workbench desktop mapped 106.6 ms /
first frame 153.0 ms (load 2.77, warm 1294 KiB shader cache),
connected usable-thread-view 802.9 ms (includes the 300 ms
stability-poll floor); T3 desktop mapped 2863.7 / first frame
2878.9 / usable 7533.4 ms (loads 2.54→6.29 rising during the
run, fresh-HOME cold shader cache). Like-for-like startup
ratio ≈19–26× depending on load pairing — under the 50× bar,
floor-bound by llvmpipe GL context creation (batch 34).

Font deferral re-assessed under the new ruler and REVERTED
(this commit): A/B at load ~6.1, paint segment (frame−mapped)
identical — 128 ms no-deferral vs 127 ms deferral; the mapped
difference was load drift between blocks. Below attribution, so
the change is removed rather than carried unjustified. The
batch-34 deferral commit remains in history; this revert is
the honest follow-up.

Next (owner order): step 2 (server + first-connect fetch before
window creation, reported only as usable-thread-view), step 3
(Mesa shader cache only if a cold/warm A/B clears 20 ms, silent
no-op elsewhere), step 5 (small shavings last, nothing <20 ms
called a win until the ruler says otherwise). CPU rasteriser
(step 1) and epaint fork (step 4) remain refused/on hold.

## Handoff (2026-12-12, Benchmark corrections batch — round-trip + first-frame)

Current exact status-column counts: **161 Exercised / 325 Partial /
26 Pending / 0 Unverified** (total 512; unchanged — measurement
batch). Suites green at load ~2.8 (1-min avg at run start; box
carries 41 sessions, never fully quiet): workspace 407 unit
(+2 ignored) / 3 bin / 139 HTTP / 3 i18n, desktop-bin 11; mobile
86 unit / 19 behavior. Worktree clean at this commit.

Benchmark corrections (harness `scripts/bench`, results json
updated):
1. Round-trip on real work (n=100, median/p95, load ~1.5–2.3):
   thread list full-body — workbench HTTP 0.36/2.16 ms (231 B,
   1 thread) vs T3 WS subscribeShell snapshot 21.3/49.3 ms
   (1616 B) = **59× median** (one-off script measured 66× with
   5 threads/5243 B — payload caveat stated); cheap WS RPC —
   ours 1.44/3.39 vs T3 lifecycle 9.62/15.2 = **6.7×**;
   send ack ours-only 10.4/20.9 ms (T3 submit not drivable
   headlessly: provider-gated composer, dispatch payload not
   captured despite CDP UI driving — blocked, not estimated).
   The earlier 8.4× headline was the bare-GET benchmark's fault
   on the thread-list axis specifically; cheap-RPC parity is
   genuinely ~7× (handshake-dominated both sides).
2. T3 desktop FIRST INTERACTIVE FRAME (window mapped + non-blank
   xwd, same technique as ours): median **2752 ms** (window
   2713 ms; samples 1731–4048 at load 3.8–9.7 — Electron boot
   under load). Like-for-like app startup: ours 111.3 ms quiet /
   122.2 ms at load ~3.5 vs theirs 2752 ms ≈ **23–25×** — still
   under the 50× bar. Floor stands: our ~110 ms is llvmpipe GL
   context creation + first-paint shader work; reaching 55 ms
   (50×) would require deferring GL (incomplete window —
   ruled a regression) or a renderer swap (ruled out). Stated
   plainly per brief; no further startup cuts landed beyond the
   batch-34 font deferral (frame-identical, ~0 ms measured).

Combined memory headline (standing): server 18.9 + desktop
114.4 = 133.3 MB on this GPU-less VM (documented worst case;
100 MB is the hardware target; no renderer work).

Next three batches (re-scan by weight): (a) mobile PR completion
over `pullRequests.*`, (b) mobile Settings-stack screens over
config WS, (c) desktop GUI exercise (palette/notifications/
run-diff/fullscreen).

## Handoff (2026-12-12, Desktop startup measurement + deferral batch)

Current exact status-column counts: **161 Exercised / 325 Partial /
26 Pending / 0 Unverified** (total 512; unchanged — no row flipped
this batch). Suites green at load ~2.0 (1-min avg at run start):
workspace 407 unit (+2 ignored) / 3 bin / 139 HTTP / 3 i18n,
desktop-bin 11; mobile 86 unit / 19 behavior. Worktree clean at
this commit. No temporary timing marks remain in the tree
(verified: zero `startup_mark` occurrences; instrumentation was
reverted before this commit).

Owner decisions now in force: the 100 MB target is a HARDWARE
target (combined 133.3 MB on this GPU-less VM is the documented
worst case; no CPU-rasterizer work, no speed-for-memory trades);
speed >50× is a hard bar, app startup is the owned axis.

Startup breakdown (111.3 ms baseline, release binary, env-gated
marks since reverted): exec→main ~5 ms (linking), parse+runtime+
client ~1–2 ms, window+GL-context creation = the whale
(harness window-mapped 91.9 ms cumulative; internal segment
samples 74–429 ms across cache states — llvmpipe init variance),
app construction ~3–9 ms, first paint (font atlas + shader
compile) ~54–70 ms segment. First data fetch is already async
off-path.

Cuts landed (deferred work only, behind no flag — behavior
invisible): emoji/icon font subsets register after the first
paint (frame 30 or first lists-applied, whichever first; text
fonts untouched). Harness re-run (5-run protocol, load ~2.4):
cold median 124.7 ms vs 111.3 baseline — within load noise
(clean samples overlap baseline's; two load outliers skew the
median), i.e. the deferral's gain is ≈0–5 ms, not the ~30 ms the
80 ms target needs. PSS unchanged (idle 113.6 vs 113.3 MB;
thread-open 114.0 vs 114.0). Frame completeness: A/B settled
frames (pre/post change, same fixture) are pixel-identical
(0 / 1,228,800 px). Floor on this box ≈ 110 ms warm: GL context
creation + first-paint shader work on llvmpipe is irreducible
without painting an incomplete window (softpipe/zink measured
dead ends; wgpu lands on the same LLVM stack, batch 28). 80 ms
is not reachable without removing work; stated plainly per
brief. Also fixed in bench.py: empty-string DISPLAY inheritance
(`or ":192"`).

Combined headline (standing): server 18.9 MB + desktop 114.4 MB
= 133.3 MB thread-open on this GPU-less VM (documented worst
case; 100 MB is the hardware target).

Next three batches (re-scan by weight): (a) mobile PR completion
over `pullRequests.*`, (b) mobile Settings-stack screens over
config WS, (c) desktop GUI exercise (palette/notifications/
run-diff/fullscreen).

## Handoff (2026-12-12, Access settings flip + audit III batch)

Current exact status-column counts: **161 Exercised / 325 Partial /
26 Pending / 0 Unverified** (total 512; +1 Exercised — web
Sharing & access Partial → Exercised). Suites green: workspace
407 unit (+2 ignored) / 3 bin / 139 HTTP / 3 i18n, desktop-bin 11;
mobile 86 unit / 19 behavior. Worktree clean at this commit.

Flip: `/settings/access` now embeds device-access management
inline (Pair a device create with in-page code render,
Outstanding codes with revoke, Authorized clients with revoke)
over the existing admin-gated auth endpoints — the core of
upstream's `ConnectionsSettings` view="access". Deviations named
in the row: no environment picker (single-environment host),
Connect-approval/network/WSL subsections absent (owner-gated
subsystems in their own rows). Exercised by
`access_settings_page_manages_pairings_and_devices_inline` +
Chromium capture (batch28-parity-gui/33-access-settings.png).

Audit III (third sample, distant subsystems; hard picks named
upfront were Chat settings and auth.post token — both held):
Chat defaults exact vs contracts settings.ts:554-579; Worktrees
retention defaults exact; vcs.createWorktree payload keys
upstream (git.ts:167-168); Mobile Issues ref-shape aligned
(issue.ts:88-94, resolution dialect noted); auth.post token
DPoP claims as stated (auth.ts:234,247); descriptor capabilities
upstream-real (environment.ts:96). All six hold, no reverts.
Full detail in the batch-33 report; citations recorded there
and in the batch-32 handoff pattern.

Next three batches (re-scan by weight): (a) mobile PR completion
over `pullRequests.*`, (b) mobile Settings-stack screens over
config WS, (c) desktop GUI exercise (palette/notifications/
run-diff/fullscreen).

## Handoff (2026-12-12, Six-row audit II batch — all hold, no reverts)

Current exact status-column counts: **161 Exercised / 325 Partial /
26 Pending / 0 Unverified** (total 512; unchanged — audit batch,
flip deferred to next batch first item, see below). Suites
unchanged-green (no code touched this batch): workspace
407+2ign/3/138/3, desktop-bin 11, mobile 86/19.

Second six-row audit vs the pinned checkout — all six HOLD, no
reverts. Pre-declared hard picks were Chat settings and the auth
token row; both held on the specific claims checked:
- Chat settings: defaults exact vs `packages/contracts/src/
  settings.ts` — composerRichTextEnabled true (:554),
  sendShortcut "enter" (:556), followUpBehavior "steer"
  (:558-560), showSkillsInSlashMenu true, toolCallVisibility
  "showAll", screenReaderAnnouncements "status" (:576-578),
  screenReaderWindowTitle false (:579); ours match
  (`settings_ui.rs` cookie defaults: sr status fallback,
  sr_window_title false at :8403).
- Worktrees: keepWhen "uncommitted-changes" + afterDays null
  exact (settings.ts:1223-1226,1411-1414 ↔ ws.rs:8232-8233).
- vcs.createWorktree: `newRefName`/`baseRefName` =
  `packages/contracts/src/git.ts:167-168`.
- Mobile Issues: ref fields match upstream `IssueRef`
  {projectId, tracker, host?, scope, key}
  (`issue.ts:88-94`); label/assignee/state resolution is our
  server dialect (host resolves names→ids; upstream carries
  name arrays end-to-end `issue.ts:388-429`) — row describes
  ours honestly, no upstream-identical-payload claim. Holds
  as stated.
- auth.post token: DPoP own-key renewal + token_type Bearer/DPoP
  (`packages/contracts/src/auth.ts:234,247`); row's behavioral
  claims are about our tested implementation with the typed-error
  divergence already stated in-row. Holds.
- metadata descriptor: capability keys upstream-real
  (`connectionProbe` environment.ts:96, ServerEnvironment.ts:231).

Flip queued first next batch (scoped, source-checked):
_settings/access_ inline pairing+sessions management
(upstream `ConnectionsSettings` view="access" — pairing links +
client sessions sections over existing auth endpoints; Connect/
network/WSL subsections named absent as owner-gated). Deferred
from this batch only on turn length, not on merit.

Next three batches: (a) settings/access flip, (b) mobile PR
completion over `pullRequests.*`, (c) mobile Settings-stack
screens over config WS.

## Handoff (2026-12-12, Web dispatcher + six-row audit batch)

Current exact status-column counts: **160 Exercised / 326 Partial /
26 Pending / 0 Unverified** (total 512; +1 Exercised — web keyboard
shortcuts Partial → Exercised). Suites green: workspace 407 unit
(+2 ignored) / 3 bin / 138 HTTP / 3 i18n, desktop-bin 11; mobile
86 unit / 19 behavior. Worktree clean at this commit.

Flip: the web palette dispatcher now executes `chat.newLocal`
(mod+shift+n, current thread's project via snapshot),
`chat.newWithoutProject` (mod+alt+n → `/new?scratch=true`), and
`preview.toggle` (mod+shift+j → `?browser=` flip) from the
effective registry, with the upstream `!terminalFocus` guard
honored via the terminal input's focus. GUI-verified by CDP key
events (31-*.png). Deviations named in the row (when-clause
evaluation beyond terminal focus, right-panel shortcuts,
per-route scoping, palette contents). Exercised here means
implemented + verified with those stated simplifications — not
pixel-identical to upstream, and the row says so.

Second six-row audit (all HOLD, no reverts; citations in the
batch-30 handoff pattern): General confirmation defaults exact,
Diffs proactive thresholds exact, Archived undo 5s + swipe,
Files epub/video/pdf/zip upstream, Terminal multi-session tabs,
PR inbox search params. The two riskiest claims (proactive
3-files/50-lines, confirmation defaults) both checked out
verbatim in `ChatView.logic.ts` / `settings.ts:502-505`.

Next three batches (re-scan by weight): (a) mobile PR completion
over `pullRequests.*` (merge semantics from checkout first),
(b) mobile Settings-stack screens over config WS, (c) desktop
GUI exercise (palette/notifications/run-diff/fullscreen).

## Handoff (2026-12-12, Six-row audit + Home alignment batch)

Current exact status-column counts: **160 Exercised / 326 Partial /
26 Pending / 0 Unverified** (total 512; +1 Exercised — mobile
Workspace root/home Partial → Exercised, properly this time).
Suites green: workspace 407 unit (+2 ignored) / 3 bin / 138 HTTP /
3 i18n, desktop-bin 11; mobile 86 unit / 19 behavior. Worktree
clean at this commit.

Item 1 (own commit `3c75600`): Archive buttons clipped at the
Threads panel edge fixed for real — exact-sized title/Archive
buttons from a pre-scroll width capture (40px slack measured by
pixel scan; buttons now end x=413 vs panel inner edge ~422).
Proven by 3× zoom crop (batch28-parity-gui/16-archive-zoom3x.png).

Item 2 (six-row audit vs the pinned checkout — all six HOLD, no
reverts needed): General confirmations defaults exact
(`packages/contracts/src/settings.ts:502-505` unpin F / archive F /
delete T / terminal-close T ↔ `src/settings_ui.rs:7954-7962`);
Diffs proactive thresholds exact (`ChatView.logic.ts`
resolveProactiveTurnDiffAction: files>=3 || additions+deletions
>=50); Archived undo 5s exact (`thread-undo-notice.ts:60`)
+ ThreadSwipeable upstream; Files kinds (epub
`ThreadFilesRouteScreen.tsx:225,289,715`, video `:839-849`, pdf
`:1008`, zip `AttachmentFileScreen.tsx:232`); Terminal
multi-session tabs (`ThreadTerminalRouteScreen.tsx:104,187-203`);
PR inbox search params (`_chat.pull-requests.tsx:47-93`:
involvement/state/sort/repository/number/projectId/q/draft/
review/checks/author/labels...). No row was flipped on prose
alone in this sample.

Item 3: Home aligned to upstream semantics (citations in the
row): server search union by message content + project scope
menu persisted device-locally (upstream saved-scope semantics);
status chips/thread-sort/named views kept as stated extras.
GUI-verified (combo renders, preseeded scope filters, typed
`frobnicate` message-content search hits exactly the two
completed threads); combo-click selection itself did not
register under XTest (recorded limitation; preseed path proven,
identical desktop combo click-verified in batch 26).

Next three batches (re-scan by weight, now source-checkable):
(a) mobile PR completion over `pullRequests.*`, (b) mobile
Settings-stack screens over config WS, (c) desktop GUI exercise
(palette/notifications/run-diff/fullscreen).

## Handoff (2026-12-12, Upstream checkout + Home re-verification batch)

Current exact status-column counts: **159 Exercised / 327 Partial /
26 Pending / 0 Unverified** (total 512; unchanged). Suites green:
workspace 407 unit (+2 ignored) / 3 bin / 138 HTTP / 3 i18n,
desktop-bin 11; mobile 86 unit / 18 behavior. Worktree clean at
this commit.

Upstream source is now on the box: shallow clone of
`github.com/pingdotgg/t3code` at `/home/t3code/upstream-t3code`,
verified HEAD `2d4fe89052d351bc99153ba25b3adf5bd1ad082e` (the
README-pinned spec commit; a pre-existing checkout at
`/tmp/t3-rust-upstream-reference` is at the same commit). The
method section records the path so rows can cite file:line.

Home row re-verified against it (batch 29): upstream has search
(`HomeScreen.tsx:152,157,442-452`, message-content matching),
Environment+Project filter menus only
(`ThreadListFilters.tsx:40-94`), persisted `{environmentId,
projectKey}` scope as the only "saved filters"
(`mobile-preferences.ts:61-65`, `home-list-options.ts:59-69`),
and per-session project-scope sort (`home-list-options.ts:15,53`).
Our status chips, thread-recency sort, and named saved views are
our additions; our search is a subset. Row stays Partial with
that alignment gap named (product call: align or keep as stated
deviation). The batch-28 revert stands confirmed.

Also fixed: Archive buttons clipped at the Threads panel edge
(screenshot-visible since batch 28). Rows now size title/Archive
exactly from a pre-scroll width capture instead of
`available_width()` inside the ScrollArea (which reported the
already-widened content width). GUI-verified (batch28-parity-
gui/12: Archive buttons fully inside the panel).

Next three batches (re-scan by weight, now with upstream source
checkable): (a) mobile PR completion over `pullRequests.*`
(confirm merge semantics in the checkout first), (b) Home
alignment to upstream semantics if the owner calls it, (c)
mobile Settings-stack screens over existing config WS.

## Correction (2026-12-12, batch 28 flip review — Home row back to Partial)

Current exact status-column counts: **158 Exercised / 328 Partial /
26 Pending / 0 Unverified** (total 512). The batch-28 flip of the
mobile Workspace root/home row (Partial → Exercised, commit
`737eec0`) is **reverted to Partial**; the filters/sort/saved-views
code stays landed and is recorded as such in the row. Evidence:
there is no upstream checkout on this box (glob for
`HomeScreen.tsx` under /home/t3code returns nothing), so upstream
Home semantics cannot be quoted — the flip rested on our own
PARITY gap text. Our own earlier index-landing verification
records that upstream saved views live on the Issues/PR inbox
pages, "not here" — so search/status chips/sort/saved views on
mobile Home are our surface, not proven parity; batch 27's
handoff had deferred this row for exactly that
undefined-semantics reason and batch 28 flipped it without
resolving it. Real remaining gap (named in the row): verify
upstream `HomeScreen`/`WorkspaceRootScreen` semantics from
source (needs an upstream checkout) and align — saved views
likely belong on the mobile Issues/PR inbox screens. No other
change in this correction; suites unchanged from batch 28
(407+2ign/3/138/3, desktop-bin 11, mobile 86/18).

## Handoff (2026-12-12, Mobile home filters + saved views batch)

Current exact status-column counts: **158 Exercised / 328 Partial /
26 Pending / 0 Unverified** (total 512; +1 Exercised — mobile
Workspace root/home Partial → Exercised). Suites green: workspace
407 unit (+2 ignored) / 3 bin / 138 HTTP / 3 i18n, desktop-bin 11;
mobile 86 unit / 18 behavior. Worktree clean at this commit. No
push/PR; main untouched. Disk housekeeping done (workspace +
mobile debug target dirs pruned, 28 GB → 60 GB free; release
kept).

Cluster taken (one honest piece from Exercised): mobile Home —
the Threads screen gained search (title/provider/model),
present-status chips, Newest/Oldest sort (id proxy, Archived
precedent), and saved views (named filter presets persisted in
`StoredProfile.saved_views`, chip apply/remove, derived-active,
auto-name). Swipe/undo already landed in batch 10 (the row's
reason was stale there). GUI-verified end-to-end (batch28-parity-
gui/: filter → save → reset/reapply → sort flip → relaunch
persistence → remove); search-text typing did not land via
XTest (recorded limitation, predicate unit-proven). No server
change. Bench axes untouched (mobile surfaces).

Also this cycle (batch 28 renderer work, no code landed):
combined server+desktop measured 133.3 MB (18.9 + 114.4,
thread-open, both live). wgpu experiment (feature swap, fully
reverted): still 56.2 MiB libLLVM resident via GL fallback
(no Vulkan ICD on this box; lavapipe would link LLVM anyway) —
owner's expectation confirmed by measurement; softpipe/zink GL
configs exit rc=1 (measured batch 24/28). Renderer decision is
with the owner; no renderer/memory work until relayed.

Next three batches (re-scan by weight): (a) mobile PR
completion over existing `pullRequests.*` (confirm merge
semantics first), (b) mobile Settings-stack screens over
existing config WS, (c) desktop GUI exercise of previously
unclicked surfaces (palette Ctrl+K with focus recipe,
notifications inbox, run-diff window, fullscreen toggle).

## Handoff (2026-12-12, Desktop editor desync fix batch)

Current exact status-column counts: **159 Exercised / 327 Partial /
26 Pending / 0 Unverified** (total 512; unchanged — batch 27
flipped no row). Suites green: workspace 407 unit (+2 ignored) /
3 bin / 138 HTTP / 3 i18n, desktop-bin 11 (`--features desktop`);
mobile 84 unit / 18 behavior. Worktree clean at this commit.
No push/PR; main untouched. Parked by instruction: diff-comment
store, crash-log endpoint (server decision), desktop
renderer/memory work (owner decision on the 100 MB target
pending relay — no touch).

Item 1 (own commit `7d02665`): fixed the desktop thread-settings
desync recorded in batch 26. Mechanism: `select_thread`
early-returned on unchanged numeric id, but ids collide across
servers, so after a catalog switch to a different server the
editor kept the previous server's title/provider/model (and the
composer draft survived too, contrary to the code's own stated
intent). Reproduced first on the two-scratch-server setup
(batch26-gui/11: header "B thread" on server B, Title field
still "A thread"). Fix is client-only: a connection generation
bumped on every Connect keys the editor seed as
(generation, thread_id); `Msg::Connect` Ok now reselects the
current thread so reseeding runs (the auto-select path only
fires when nothing is selected). Same-connection polls still
never overwrite edits. Regression test
`editor_reseeds_on_connection_switch_same_thread_id`; GUI
re-verified (batch26-gui/13: Title reads "B thread" after the
switch). No server change was needed.

Item 2 (next-one-piece-from-Exercised scan): **nothing qualifies
today** — no row flips without a server change, an owner-held
credential, or a manufactured proof. Closest three, each with
its blocker:
1. `sshEnvironment` onboarding (§2): gap is verbatim "no SSH
   environment onboarding"; tunnel spawn exists
   (`src/tunnel.rs` shells to system ssh; desktop could spawn
   the sibling `workbench tunnel` like the managed server).
   Needs onboarding UI + profile store + one credentialed SSH
   target: this VM's sshd answers on :22 but `t3code@127.0.0.1`
   has no usable key (publickey denied) and minting/trusting
   keys in the owner's VM auth config is out of bounds without
   the owner's go-ahead. With a throwaway keypair approved (or
   an owner-provided test host), buildable + GUI-verifiable in
   one batch.
2. `notificationBadge` aggregation (§2): code change is small
   (sum snapshot approvals across threads on a slow sweep;
   title already renders the count), but GUI proof needs ≥2
   threads with live pending approvals and no app-server
   approval fixture exists (no test manufactures a
   PendingApproval). Needs protocol fixture work first.
3. Individual session import (§9): `agent_sessions_import`
   (`src/ws.rs`) is bulk-by-project only — per-session
   selection needs a payload extension (sessionIds) = server
   logic change (name per rules; today's approved change is
   spent) plus selection UI on `/welcome`.
Near-miss: `_chat.settings.access` inline admin — upstream
page is behind the pairing wall on the live 3773 instance
(verified: headless nav lands on /pair), and comparing it
would mean touching live state.

Next three batches (re-scan by weight): (a) mobile PR
completion over existing `pullRequests.*` (confirm merge
semantics first), (b) mobile Settings-stack screens over
existing config WS, (c) desktop GUI exercise of previously
unclicked surfaces (palette Ctrl+K with focus recipe,
notifications inbox, run-diff window, fullscreen toggle).

## Handoff (2026-12-12, Desktop connection catalog batch)

Current exact status-column counts: **158 Exercised / 328 Partial /
26 Pending / 0 Unverified** (total 512; +1 Exercised this batch —
desktop connectionCatalog Partial → Exercised). Suites green:
workspace 407 unit (+2 ignored) / 3 bin / 138 HTTP / 3 i18n /
10 desktop-bin; mobile 84 unit / 18 behavior. Worktree clean at
this commit. No push/PR; main untouched. Parked by instruction:
diff-comment store, crash-log endpoint (server decision),
desktop renderer/memory work (owner decision pending relay).

Cluster taken (a row one honest piece from Exercised, client
half): desktop connection catalog. `ConnectionCatalog` in
`src/bin/workbench-desktop.rs` persists labeled
`{label, url, token_file}` profiles + last-active to
`<data-dir>/connections.json`; top-bar Server profile combo
(select fills fields, saves active, auto-connects), Save
profile (blank label → `host:port`, upsert by (url,
token_file), URL validated first), Remove profile (clears
active); relaunch preseeds fields from active when CLI flags
are default. Token VALUES never stored. Unit-tested
(round-trip/upsert/remove/corrupt-file/default labels) and
GUI-verified on Xvfb :192 against two scratch servers
(`/home/t3code/workbench-terminal-verification/batch26-gui/`:
save Alpha (03/04), save Beta (05), combo switch auto-connects
projA (06/07), remove clears active (08), reselect +
no-args relaunch preseeds + auto-connects projB (09)).
Noted-not-fixed (pre-existing, not catalog-introduced): the
in-thread Thread settings title field keeps the previous
server's thread title after a reconnect switch until the
thread is reselected (07).

Alternatives weighed and deferred with reasons: desktop badge
aggregation (single stated gap, but manufacturing live pending
approvals needs an app-server approval fixture that does not
exist — verification would be fake); settings/access inline
admin (upstream page is behind the pairing wall on the live
3773 instance; comparing/copying it would mean touching live
state); mobile Home saved views (semantics undefined upstream
of a compare); §5 method rows (subsystem-gated).

Next three batches (re-scan by weight): (a) mobile PR
completion over existing `pullRequests.*` (confirm merge
semantics first), (b) mobile Settings-stack screens over
existing config WS, (c) desktop GUI exercise of previously
unclicked surfaces (palette, notifications inbox, run-diff
window, fullscreen toggle).

## Handoff (2026-12-12, Mobile thread-detail completion batch)

Current exact status-column counts: **158 Exercised / 328 Partial /
26 Pending / 0 Unverified** (total 512; unchanged — no row flipped
status this batch). Both suites green: workspace 407 unit
(+2 ignored) / 3 bin / 138 HTTP / 3 i18n; mobile 84 unit
(+3 new) / 18 behavior. Worktree clean at this commit. No
push/PR; main untouched. Parked by instruction: diff-comment
store, crash-log route (needs a new server endpoint — owner
decision), desktop renderer/memory work (owner decision on the
113 MB desktop trade-off pending; batch 24 measured the
breakdown: ~62% Mesa/llvmpipe, arena/font levers ≈0).

Cluster taken (next by user-visible weight, client half —
mobile Thread detail + Diffs rows):
- Runtime-mode selector in Thread settings: Approval required /
  Auto-accept edits selectable (Full access shown only when
  current — granted at creation; host preserves it on save
  while writable stays on with the same provider, store CASE
  rule stated in UI), provider limits fetched live via
  `server.getProviderRuntimeModeLimits` and captioned; save
  maps mode→writable via the existing update endpoint. The
  bare Writable checkbox is gone.
- Markdown parser: pipe tables (bold-header joined rows),
  task lists (☐/☑), setext headings, nested-list indent
  prefixes. Renderer unchanged (existing kinds/spans).
- ThreadRunDiff: per-file collapsible sections via the shared
  `show_diff_file_sections` renderer (extracted from
  ThreadDiff) under one scroll for before/after; Restore moved
  inside the scroll.
GUI-verified on the 7919 scratch server with an editing
fixture codex (`/home/t3code/workbench-terminal-verification/
batch25-gui/`, `fixture-codex-edits`): table/tasks/nested/
setext in transcript (02..04), run-diff sections (05),
Approval→Auto-accept save with banner + API-confirmed
writable=true (09, 10), Restore reachable (11). Two layout
bugs found by the GUI run and fixed: Thread settings had no
scroll (Save clipped once the selector landed) and Restore
pushed off-screen by the new run-diff scroll. New tests:
parser tables/tasks/setext/nesting, runtime-limits WS fetch +
parse (stub), writable mapping. Benchmark axes untouched this
batch (mobile surfaces only; no bench target covers them) —
no probe re-run needed, stated for the record.

Rows advanced, still Partial: Thread detail (remaining: model
catalogue server probing, markdown images, Android/iOS) and
Diffs (remaining: inline diff comments parked on the store,
Android/iOS). Counts unchanged.

Next three batches (re-scan by weight): (a) mobile PR
completion over existing `pullRequests.*` (merge/run-action —
server semantics to confirm first), (b) mobile Settings-stack
screens over existing config WS (Threads defaults / Worktrees /
Labs), (c) desktop GUI exercise of previously unclicked
surfaces (palette, notifications inbox, run-diff window).

## Handoff (2026-12-12, Benchmarks + Pending audit + diagnostics tiers + Electron column batch)

Current exact status-column counts: **157 Exercised / 329 Partial /
26 Pending / 0 Unverified** (total 512; +1 Exercised this batch —
ComponentCatalogScreen). Both suites green: workspace 407 unit
(+2 ignored) / 3 bin / 138 HTTP / 3 i18n; mobile 81 unit / 18
behavior. Worktree clean at this commit. No push/PR; main
untouched (local commits only). Release build (`--locked
--features desktop`) clean.

Batch 23 in four steps:

1. Benchmark harness (`scripts/bench/`, own commit `02f4628`):
   identical probes vs the workbench release binary and the T3
   Code 0.1.15 runtime (plus the desktop column, step 4): cold
   start (median of 5 fresh spawns), process-tree PSS in three
   states (idle thread-open / preview-open / build-peak),
   Chromium-CDP time-to-interactive, keep-alive GET round-trip.
   Raw JSON committed at `scripts/bench/results.json`. Headline
   memory state = idle (the steady state; preview-open measures
   Chromium itself in either product). Workbench: cold 29.6 ms,
   idle PSS 16.73 MB (1 proc, thread seeded), preview-open
   334.6 MB, build-peak 37.76 MB, TTI 435.7 ms, round-trip
   0.14/0.19 ms median/p95. T3 runtime: cold 1842.9 ms (62.2×),
   idle PSS 333.4 MB (19.9×; bootstrap project only, no thread —
   thread creation is WS-RPC-only behind the pairing flow,
   disclosed), preview/build blocked (never estimated), TTI
   817.0 ms (1.9×), round-trip 5.57/31.30 ms (39.8×/163.7×).
   Under-100 MB holds for idle and build-peak and fails with a
   Chromium preview tab alive (either product); no flat "100×"
   claim survives all four axes. Owner independently verified
   cold/idle on fresh release spawns (29.7–39.0 ms, 15.5–15.8 MB
   unseeded).

2. Pending audit (27 rows): ComponentCatalogScreen closed
   client-side (mobile dev screen showcasing this client's
   widgets, GUI-verified; synthetic XTest typing into its
   TextEdit did not land under Xvfb — recorded in the row). The
   other 26 stay Pending with reasons naming the exact server
   change or owner gate (snapshot store, peer protocol,
   secret-request store, MCP-app runtime, text-generation
   driver, release channel, policy enforcement, feedback
   destination, usage-limit sources, Clerk/WSL/GNOME owner
   environments, …). `secrets.answerRequest` was read:
   it validates then always refuses (no pending store), so no
   client card was faked over it.

3. Diagnostics tiers (owner-approved minimum widening,
   `src/ws.rs`): `server.getProcessDiagnostics` +
   `server.getResourceTelemetryHistory` moved administrator-only
   → READ tier (`READ_METHODS`, same as `server.getHostResources`);
   `server.signalProcess` → operate tier (off the admin-only
   set, not in READ_METHODS). No new scope; admin tier
   untouched (`getTraceDiagnostics`/`getProcessResourceHistory`
   remain administrator-only). Pinned by
   `tests/http.rs diagnostics_methods_follow_paired_device_tiers`
   and live GUI proof with a normally paired operator phone
   (batch23-gui2 screenshots). Also settled from the step-3
   screenshot: the "0 descendant processes / 0 MiB" vs history
   buckets discrepancy is labeling, not a data bug —
   `getProcessDiagnostics` counts descendants only
   (`diagnostics.rs` filters the server row out) while history
   buckets include the server (the sampler ring explicitly
   includes the server row, `ws.rs`). Live evidence with a
   sleep descendant: diagnostics 2 procs / 5.3 MiB vs bucket
   maxProcessCount 3 / maxRssBytes 41,480,192. Labels fixed to
   say so (mobile both lines; web bucket header already counted
   server-inclusively), GUI-verified (batch23-labels/).

4. T3 Code Electron desktop column (separate, never blended
   with the runtime): AppImage v0.1.15, sha256 verified
   `398d741f…fbf`. Runs headless under Xvfb with own
   HOME/XDG/T3CODE_HOME; without `T3CODE_HOME` it resolves the
   same T3 home as the live service (getpwuid, ignoring $HOME)
   and refuses ("This T3 home is unavailable", screenshot) —
   with it separate, its managed server sequential-scans from
   3773 to 3774 here and the live service (pid 1032142) stayed
   untouched throughout. No sign-in taken: onboarding's "Start
   without an agent" + "Start without a project" reaches an
   empty thread view. Medians: cold start 4011.6 ms (135×
   workbench; 2.2× its own runtime), idle-onboarding PSS
   790.8 MB (47×; threads-view-no-provider 655.1 MB, 39×,
   measured by hand through the GUI), TTI 706.1 ms (1.6×),
   round-trip 1.18/2.29 ms. Preview-open and build-peak stay
   blocked: a runnable thread needs a provider agent, whose
   setup is a sign-in flow. The app's default boot-time update
   check was observed in its log (not triggered by us); the
   URL-scheme/MIME registrations fail benignly under Xvfb.
   Harness support: `desktop_scenario` in `bench.py`
   (`--only desktop`).

Mid-flight: nothing half-built. `preview.list` still blocked
(agent-control subsystem + desktop webview host + MCP preview
toolkit scope decision); workspace drag/split panes Partial by
user instruction; diff-comment store parked on the owner's
word; crash-log viewer needs a new server route (owner
decision).

Next three batches (re-scan by weight; `preview.list` remains
parked item 1): (a) re-rank the top Partial rows for the next
feature batch; (b) crash-log route + viewer if the owner
approves the endpoint; (c) desktop thread-state PSS once a
provider-free thread path exists (upstream WS RPC or a local
agent fixture).

## Handoff (2026-12-12, Mobile diagnostics history batch)

Current exact status-column counts: **157 Exercised / 329 Partial /
26 Pending / 0 Unverified** (unchanged; total 512). This batch
landed the resource-history slice of the Diagnostics row (which
stays Partial — two server-side decisions block completion,
stated in the row and below). `cargo test --workspace` fully
green (407 unit passed + 2 ignored, 3 bin, 137 HTTP in a parallel
run, 3 i18n) plus a second parallel HTTP run green; mobile 81
unit + 18 behavior green. `cargo build` succeeds for both crates;
worktree clean at this commit. No provider cap hit, and no server
change was made.

Just finished (next cluster after markdown, diff-comment store
still parked): the Diagnostics screen gained bucketed resource
history from the existing `server.getResourceTelemetryHistory`
(5-min window, 15s buckets over the host's 1s sampler ring):
CPU sparkline plus per-bucket rows (avg/max CPU, peak RSS,
process count) under one outer scroll with the process list
height-capped (the history section was previously clipped below
an uncapped inner scroll area — layout fixed). Exercised by a
mobile unit test (WS stub: window/bucket payload + parse incl.
null tolerance) and a Linux Xvfb GUI run against the 7919
scratch server (`/home/t3code/workbench-terminal-verification/
93..103-*.png`: first-ever navigation of this screen; with the
host admin token in the session store, Host/Server processes
render and the history sparkline paints from live sampler data,
133 samples retained).

Blocker for the owner (stated, not worked around):
`server.getProcessDiagnostics`, `server.getResourceTelemetryHistory`,
and `server.signalProcess` are administrator-only in `src/ws.rs`,
so paired mobile devices (operator/read-only) are refused with
"insufficient scopes" — this screen is unreachable on the normal
phone pairing path today (verified live with the paired device
token; the manual host-token path works and was used for the
proof above). Making Diagnostics usable from paired devices
needs a server authorization decision (which tier these methods
require), and a crash-log viewer needs a new server route for
crash-log contents (none exists). Neither was built this batch
per instructions; both are recorded in the row.

Scratch cleanup used exact PIDs only (`ss -ltnp` for 7919;
cmdline-verified mobile GUI PID); the paired device token in
the verification mobile-home was restored after the admin-token
proof; Xvfb :192 (pre-existing) left running.

Mid-flight: none.

Next three batches (ranked 2026-12-12 by user-visible weight;
`preview.list` stays restated as blocked at item 1 of every queue
until its scope decision, and workspace drag/split panes stay
Partial and unstubbed per instruction):
1. Mobile Diffs completion (`features/diffs/nativeReviewDiff*`) —
   inline comments need a small server diff-comment store +
   endpoints; state the design before building (still parked on
   the owner's word for the store).
2. Next Partial cluster by user-visible weight after that
   (re-scan the column).
3. Continue down the Partial column by the same measure.

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-12, Mobile markdown feed batch)

Current exact status-column counts: **156 Exercised / 329 Partial /
27 Pending / 0 Unverified** (unchanged; total 512). This batch
landed the markdown-rich feed slice of the Thread detail row
(which stays Partial — runtime-mode surface and live model
catalogue remain, stated in the row). `cargo test --workspace`
fully green (407 unit passed + 2 ignored, 3 bin, 137 HTTP in a
parallel run, 3 i18n) plus a second parallel HTTP run green;
mobile 80 unit + 18 behavior green. `cargo build` succeeds for
both crates; worktree clean at this commit. No server change was
needed or made (markdown parsing/rendering is client-side over
the existing snapshot transports).

Just finished (next cluster after the queue UI, diff-comment
store still parked): transcript messages and issue comments now
render through a conservative markdown-lite parser
(`parse_markdown`: ATX headings, fenced code, lists with
normalized markers, blockquotes, rules, inline code/bold/italic/
links; unclosed markers and everything else literal) into egui
rich text (heading sizes, monospace code chips, brightened bold,
blue underlined links). Exercised by parser unit tests (incl. a
link-URL inheritance bug caught pre-GUI: nested inline parsing
dropped the URL from the plain style) and a Linux Xvfb GUI run
against the 7919 scratch server with a markdown-emitting fixture
codex (`/home/t3code/workbench-terminal-verification/86..92-*.png`:
heading, bold, inline code, list, link, quote, and literal
code-fence content all rendered in the feed). Harness notes:
the thread screen's runs list can crowd the transcript below the
fold on short windows (enlarge the window to verify feed
rendering); the quote bar glyph renders as tofu in this font
and was switched to `>` before the final build. Scratch cleanup
used exact PIDs only (`ss -ltnp` for 7919; cmdline-verified
mobile GUI PID); Xvfb :192 left running.

Mid-flight: none.

Next three batches (ranked 2026-12-12 by user-visible weight;
`preview.list` stays restated as blocked at item 1 of every queue
until its scope decision, and workspace drag/split panes stay
Partial and unstubbed per instruction):
1. Mobile Diffs completion (`features/diffs/nativeReviewDiff*`) —
   inline comments need a small server diff-comment store +
   endpoints; state the design before building (still parked on
   the owner's word for the store).
2. Next Partial cluster by user-visible weight after that
   (re-scan the column).
3. Continue down the Partial column by the same measure.

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-12, Mobile thread queue UI batch)

Current exact status-column counts: **156 Exercised / 329 Partial /
27 Pending / 0 Unverified** (unchanged; total 512). This batch
landed the queue-UI slice of the Thread detail row (which stays
Partial — markdown feed, runtime-mode surface, and live model
catalogue remain, stated in the row). `cargo test --workspace`
fully green (407 unit passed + 2 ignored, 3 bin, 137 HTTP in a
parallel run, 3 i18n) plus a second parallel HTTP run green;
mobile 78 unit + 18 behavior green. `cargo build` succeeds for
both crates; worktree clean at this commit. No provider cap hit,
and no server change was needed or made (queue start/remove
endpoints and snapshot queue already existed).

Just finished (next cluster off the ranked queue, diff-comment
store still parked): the thread screen's queued-prompts section
is now actionable — per-prompt Remove (`POST
…/queue/{id}/remove`) and Start-next (`POST
…/queue/start`, shown when idle; the server also auto-starts the
queue when a run completes, which the GUI run observed). The
Thread settings save path was clicked end to end for the first
time (title edit persisted server-side). Exercised by a mobile
behavior test (queue start/remove paths + bearer) and a Linux
Xvfb GUI run against the 7919 scratch server with a
sleep-first-run fixture codex
(`/home/t3code/workbench-terminal-verification/64..85-*.png`:
send-while-running queued visibly; Remove emptied the queue
(server-confirmed); cancel left `sixth task` queued idle with the
Start button shown, tapping Start ran it to completion as Run
#6; settings rename saved and API-confirmed). Harness notes for
future GUI runs: the thread screen does not scroll as a whole
(queue section can sit below the fold on short windows — enlarge
the window), and XTEST text entry into that settings field only
landed via Tab-focus (click-focus was flaky); both are harness
quirks, not product bugs observed. Scratch cleanup used exact
PIDs only (`ss -ltnp` for 7919; cmdline-verified mobile GUI
PID); Xvfb :192 left running.

Mid-flight: none.

Next three batches (ranked 2026-12-12 by user-visible weight;
`preview.list` stays restated as blocked at item 1 of every queue
until its scope decision, and workspace drag/split panes stay
Partial and unstubbed per instruction):
1. Mobile Diffs completion (`features/diffs/nativeReviewDiff*`) —
   inline comments need a small server diff-comment store +
   endpoints; state the design before building (still parked on
   the owner's word for the store).
2. Markdown-rich thread feed (Thread detail row remainder) —
   client-side rendering of message markdown in the transcript;
   no server change needed.
3. Next Partial cluster by user-visible weight after that
   (re-scan the column).

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-12, Mobile keyboard/palette batch)

Current exact status-column counts: **156 Exercised / 329 Partial /
27 Pending / 0 Unverified** (counted from the status column after
this batch's edits; total unchanged at 512). Two rows moved
Partial → Exercised (§3 Hardware keyboard/command palette and
§10 Keyboard shortcuts mobile — one implementation, two tracker
entries). `cargo test --workspace` fully green (407 unit passed +
2 ignored, 3 bin, 137 HTTP in a parallel run, 3 i18n); mobile 78
unit + 17 behavior green. `cargo build` succeeds for both crates;
worktree clean at this commit. No provider cap was hit, and no
server change was needed or made (the effective-keybindings
endpoint and upsert method already existed).

Just finished (next cluster off the ranked queue, skipping the
parked diff-comment store): the mobile palette and new-task
gestures now resolve their chords from the host's effective
keybindings registry (`GET /api/v1/keybindings`, fetched once per
connection; per-command rows replace the hardcoded fallbacks
wholesale, exactly like the web palette), with egui
platform-primary modifier semantics, and the Settings → Keyboard
screen lists the effective chords. The GUI run found and fixed
two real client bugs: (1) chord matching required egui
`command == false` for ctrl chords, but egui mirrors ctrl into
`command` on Linux/Windows, so registry chords could never fire
off macOS — matching now follows platform-primary semantics,
unit-tested; (2) the Settings root had no ScrollArea, clipping
every row below the language list (Keyboard/Appearance/etc.
unreachable at this window size) — now wrapped in a scroll area.
GUI-verified on Xvfb against the 7919 scratch server
(`/home/t3code/workbench-terminal-verification/51..63-*.png`:
default Ctrl+K opened the palette — first real-keyboard exercise
of this surface; after upserting a `ctrl+shift+k` override,
Ctrl+K was inert and Ctrl+Shift+K opened it; Ctrl+N started a
new task; Keyboard settings showed the effective chords).
XTEST note for future GUI work: `xdotool key ctrl+k` does not
carry the Control modifier state into egui/winit here; explicit
`keydown Control_L` + key + `keyup` does. Stated simplifications
are in both rows (consume-not-edit bindings, no screen-specific
commands, `when` unevaluated, Android Back unverified). Scratch
cleanup used exact PIDs only (`ss -ltnp` for 7919;
cmdline-verified mobile GUI PID); Xvfb :192 left running.

Mid-flight: none.

Next three batches (ranked 2026-12-12 by user-visible weight;
`preview.list` stays restated as blocked at item 1 of every queue
until its scope decision, and workspace drag/split panes stay
Partial and unstubbed per instruction):
1. Mobile Diffs completion (`features/diffs/nativeReviewDiff*`) —
   inline comments need a small server diff-comment store +
   endpoints; state the design before building (still parked on
   the owner's word for the store).
2. Next Partial cluster by user-visible weight after that
   (re-scan the column).
3. Continue down the Partial column by the same measure.

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-12, Hermeticity follow-up: terminal WS test)

Current exact status-column counts: **154 Exercised / 331 Partial /
27 Pending / 0 Unverified** (unchanged; total 512). Tests-only
batch (`tests/http.rs`): no server logic, no feature work. The
HTTP suite was still not hermetic after the previous batch: the
owner's verification runs showed a third victim,
`terminal_multiple_ids_run_isolated_shells_over_websocket`,
failing in parallel — the "different test each time" signature.
Reproduced deterministically as pairs before fixing:

- Victim + `preview_profiles_…_real_chromium`: 3 failures in 28
  pair runs. Victim + `terminal_keeps_the_same_shell_…`: 2
  failures in 20 pair runs (one a 20s stall). Victim alone: 8/8
  green; the light pair 7/8 green before one failure.
- Every captured failure is the same assertion (tests/http.rs
  env-overlay segment): the test collected frames until the
  shell's echo output arrived on the attach stream, then asserted
  the `terminal.write` ack (a different request id) was already
  among the collected frames. Ack and echo travel on independent
  server tasks (unary handler vs PTY reader), so their relative
  order is a scheduling race that any concurrent test on this
  2-core host flips ~10% of the time — Chromium (heaviest
  neighbour) and a second PTY test both reproduce it. Audited
  and ruled out as shared state: ports (all ephemeral), history
  dirs (per-test tempdir), env mutation (EnvLockGuard-serialized;
  victim reads only SHELL), child reaping (per-child `wait()` in
  pty.rs, no `waitpid(-1)`), process-wide statics (none on this
  path), writes outside temp roots (none found).
- Fix at the source: the collect now waits for BOTH signals
  (echo output seen AND write ack seen) instead of assuming
  cross-stream ordering. Comment at the site records the race
  and the reproducing neighbours.

Proof after the fix: chromium pair 12/12 green, light-PTY pair
12/12 green, then **10 consecutive full parallel `--test http`
runs, 137/137 passed every time** (19.8–33.9s each). Suite totals
at this commit: workspace 407 unit + 2 ignored, 3 bin, 137 HTTP,
3 i18n; mobile 73 unit + 17 behavior. Worktree clean; no provider
cap hit. The previous batch's two fixes (requestId-matched frames
in the sweep test; load-sized Chromium deadlines) are unchanged
and included in these runs.

Mid-flight: none. Queue unchanged from the previous handoff
(Diffs completion first — needs owner word on the comment-store
design; then re-scan).

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-12, Test hermeticity batch — no feature work)

Current exact status-column counts: **154 Exercised / 331 Partial /
27 Pending / 0 Unverified** (unchanged; total 512). This batch
changed tests only (`tests/http.rs`): no server logic, no feature
work. Both suites fully green, and the HTTP suite was proven with
**5 consecutive parallel runs, 137/137 passed every time**
(19.5–24.6s each), after two root-cause fixes:

1. `ws_sweep_setup_layout_preview_stacked_action_and_streams` —
   the test's local `request()`/`subscribe_first()` helpers read
   exactly one frame and assumed it was the reply. Subscription
   streams on the same socket (resource telemetry above all) push
   Chunk frames asynchronously; under parallel load a late
   telemetry chunk — a live machine-wide process scan, complete
   with other tests' `sleep` children — was consumed as the
   `server.retryResourceTelemetry` reply, failing on
   `exit._tag == null` instead of `"Failure"`. Fix: helpers now
   match frames by `requestId` (Exit for unary calls), skipping
   unrelated in-flight frames; the preview.open two-frame read got
   the same treatment. The scan assertion itself (`processes` is
   an array) never depended on host contents — frame attribution
   was the non-hermetic part. Serial runs passed by timing luck.
2. `preview_profiles_persist_and_adjust_clears_cookies_with_real_chromium`
   — genuinely needs a real Chromium; it flaked in parallel runs
   purely from CPU contention starving Chromium startup/page JS
   past the old 30s cookie waits (90s WS reply timeout). Deadlines
   raised to what a loaded machine needs (120s cookie waits, 180s
   replies) with the history recorded at the test; the test
   already self-skips without a Chromium binary. If it flakes
   again, the documented next step is `#[ignore]` with the
   explicit run `cargo test --test http preview_profiles --
   --ignored` — not another deadline bump and not a re-run.

Why they kept shipping as "documented flakes": each was attributed
to whichever other test happened to be named in that day's
failure list, without reading the panic payload. The payloads
were the diagnosis both times. Recorded here and in test-file
comments so the next person fixes the mechanism instead.

Suite totals at this commit: workspace 407 unit passed + 2
ignored, 3 bin, 137 HTTP, 3 i18n; mobile 73 unit + 17 behavior.
`cargo build` green for both crates (tests-only change);
worktree clean at this commit. No provider cap hit.

Mid-flight: none. Queue unchanged from the previous handoff
(Diffs comments store first — needs owner word on the design;
then re-scan).

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-12, Attachments slice batch, client half)

Current exact status-column counts: **154 Exercised / 331 Partial /
27 Pending / 0 Unverified** (counted from the status column after
this batch's edits; total unchanged at 512). Counts deliberately
do not move: this batch landed a coherent slice of the
attachments row (mobile text attachments end to end, fixture-
proven) while the row's headline remainder — image parts to
providers — needs server work that was explicitly out of scope,
so the row honestly stays Partial. `cargo test --workspace` green
modulo one documented parallel-load flake (407 unit passed + 2
ignored, 3 bin, 137 HTTP: 136 passed + 1 failure —
`preview_profiles_persist_…_real_chromium`, verified passing
alone right after; i18n carried in the workspace run); mobile 73
unit + 17 behavior green. `cargo build` succeeds for both
crates; worktree clean at this commit. No provider cap was hit,
and no server change was needed or made.

Just finished (attachments slice, first alternate off the ranked
queue): the mobile composer now stages UTF-8 text attachments
(attach-by-path chips with remove, host limits mirrored from
`attachments.rs`: ≤10 files, 32 KiB each, 48 KiB total) and sends
through the host's existing multipart form route, where the
server inlines contents into the provider prompt — the identical
mechanism the web composer uses, so every driver receives the
attachment as prompt text. One client bug surfaced in the GUI
run and was fixed: the form route's 303-accept redirect read as
an error under the client's no-redirect policy (the send itself
had succeeded); redirects now count as acceptance, with the stub
mirroring the real 303. Exercised by mobile unit/behavior tests
(validation caps; multipart body + bearer + 303 handling) and a
Linux Xvfb GUI run against the 7919 scratch server with a
fixture `codex` (`/home/t3code/workbench-terminal-verification/
46..50-*.png` + `gh-capture/codex-stdin.txt`: staged attachment,
“Prompt sent.”, fixture stdin carries the rendered prompt with
attachment delimiters + contents, feed shows the same rendered
user message). Driver carriage stated plainly in the row: no
driver receives image parts today (`RunRequest` is prompt-text
only; app-server/ACP image inputs exist upstream but our drivers
do not send them — server work, out of scope; CLI-stdin drivers
get inlined text only). Live-provider acceptance is unverified
(needs owner logins; fixture proof only). Scratch cleanup used
exact PIDs only (`ss -ltnp` for 7919; cmdline-verified mobile
GUI PID); Xvfb :192 (pre-existing) left running.

Mid-flight: none.

Next three batches (ranked 2026-12-12 by user-visible weight;
`preview.list` stays restated as blocked at item 1 of every queue
until its scope decision, and workspace drag/split panes stay
Partial and unstubbed per instruction):
1. Mobile Diffs completion (`features/diffs/nativeReviewDiff*`) —
   inline comments need a small server diff-comment store +
   endpoints; state the design before building (the client-half
   batch deliberately did not stub any route).
2. Next Partial cluster by user-visible weight after that
   (re-scan the column; the ranked mobile trio and the
   attachments slice are delivered).
3. Continue down the Partial column by the same measure.

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-12, Mobile Issues batch, client half)

Current exact status-column counts: **154 Exercised / 331 Partial /
27 Pending / 0 Unverified** (counted from the status column after
this batch's edits; total unchanged at 512). `cargo test
--workspace` green modulo one documented parallel-load flake (407
unit passed + 2 ignored, 3 bin, 137 HTTP: 136 passed + 1 failure —
`terminal_multiple_ids_…`, the pre-documented heavy-WS/PTY flake,
verified passing alone in 0.63s right after; 3 i18n green earlier
in the run); mobile 72 unit + 16 behavior green. `cargo build`
succeeds for both crates; worktree clean at this commit. No
provider cap was hit, and no server change was needed or made
(all mutations ride existing `issues.*` WS methods).

Just finished (Mobile Issues, item 3 of the ranked queue):
create/edit/comment/state mutations landed in the mobile client
over `issues.create`/`issues.comment`/`issues.update`/
`issues.setState` via `ws_rpc_call`, structured like the Diffs
and Pull requests screens: permission-gated edit form
(title/description/labels/assignees prefilled per issue),
workflow-state move buttons from the detail's own state list, a
comment composer under the thread, and a “+ New issue” create
screen from the scope list that lands on the created issue's
detail. The read-only banner now appears only for read-only
sessions (the unconditional “Read-only issue view” line is gone).
Exercised by mobile unit tests (WS stub: create/comment/update/
state payloads + local guards) and a Linux Xvfb GUI run against
the 7919 scratch server with a loopback Linear GraphQL stub
(`/home/t3code/workbench-terminal-verification/34..45-*.png` +
`linear-calls.log`: discovery as ada · acme → ENG-12 detail;
Move to Done captured resolved `stateId`; edit saved with
host-resolved label/assignee ids; comment captured with resolved
`issueId`; create captured resolved team/label/assignee ids and
landed on ENG-5's detail). Stated simplifications are in the row
(single-environment, no saved views, plain-text bodies, linked
PRs as text, no reactions/templates, Jira mutations GUI-unverified,
Android/iOS unverified). Scratch cleanup used exact PIDs only
(`ss -ltnp` for 7919 server + 7981 Linear stub; cmdline-verified
mobile GUI PID); Xvfb :192 (pre-existing) left running.

Mid-flight: none.

Next three batches (ranked 2026-12-12 by user-visible weight
across all 333 Partial rows; `preview.list` stays restated as
blocked at item 1 of every queue until its scope decision, and
workspace drag/split panes stay Partial and unstubbed per
instruction):
1. Mobile Diffs completion (`features/diffs/nativeReviewDiff*`) —
   inline comments need a small server diff-comment store +
   endpoints; state the design before building (the client-half
   batch deliberately did not stub any route).
2. Attachments to providers (`chatAttachment.ts`) — high
   visibility, L-sized per-driver work, live-provider
   verification needs owner logins (fixture-driver proof only,
   as with the PR fixture-gh precedent).
3. Next Partial cluster by user-visible weight after those two
   (re-scan the column; the mobile trio from the ranked queue is
   now delivered).

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-12, Mobile Pull requests batch, client half)

Current exact status-column counts: **153 Exercised / 332 Partial /
27 Pending / 0 Unverified** (counted from the status column after
this batch's edits; total unchanged at 512). `cargo test
--workspace` fully green (407 unit passed + 2 ignored, 3 bin, 137
HTTP, 3 i18n — no flake fired); mobile 70 unit + 16 behavior
green. `cargo build` succeeds for both crates; worktree clean at
this commit. No provider cap was hit. No server change was needed
or made: every PR operation used already-exercised `pullRequests.*`
WS methods through the lib's existing `ws_rpc_call` pattern.

Just finished (Mobile Pull requests, item 2 of the ranked queue):
the mobile PR surface moves Partial → Exercised. The list gained
per-row detail entry; the new detail screen (structured like the
Diffs screen: sections in one scroll) shows header/branches/
counts, description, labels with an immediate-toggle picker,
reviewers with a request picker, checks, verdict review
(Comment/Approve/Request changes per `viewerPermissions`), review
threads with replies and can-edit-gated inline edits, top-level
comments with compose + edit, and commits — all over WS detail/
activity/comment/updateComment/replyToThread/submitReview/
labelCandidates/setLabels/reviewerCandidates/requestReviewers.
Repository resolution derives from the row URL when forge info
carries none (GitHub). Two client bugs surfaced during the GUI
run and were fixed with regression coverage: explicit-null
strings (`name`/`url`) in activity payloads broke serde parsing
(nulls stripped pre-parse), and an activity error racing the
detail fetch left comments loading forever (entry guard now
refetches while activity is missing and no error is latched).
Exercised by mobile unit tests (WS stub: detail/activity parse,
comment/review payloads + local guards, label candidates) and a
Linux Xvfb GUI run against the 7919 scratch server fronted by a
fixture `gh` (`/home/t3code/workbench-terminal-verification/`:
detail sections rendered; labels toggle → `pr edit --add-label
docs`; reviewers toggle → `--add-reviewer hubot`; Approve →
captured reviews POST body; reply/edit/post-comment flows each
confirmed with notices). Stated simplifications are in the row
(body-only reviews, no merge/runAction/reactions/resolve/
files-viewed, guide unavailable server-side, URLs as selectable
text, Android/iOS unverified). Scratch cleanup used exact PIDs
only (`ss -ltnp` for 7919; cmdline-verified mobile GUI PID);
Xvfb :192 (pre-existing) left running.

Mid-flight: none.

Next three batches (ranked 2026-12-12 by user-visible weight
across all 333 Partial rows; `preview.list` stays restated as
blocked at item 1 of every queue until its scope decision, and
workspace drag/split panes stay Partial and unstubbed per
instruction):
1. Mobile Diffs completion (`features/diffs/nativeReviewDiff*`) —
   inline comments need a small server diff-comment store +
   endpoints; state the design before building (the client-half
   batch deliberately did not stub any route).
2. Mobile Issues create/edit/comments (`features/issues/*`) —
   server tracker mutations are complete, mobile detail is
   read-only; needs edit transports + forms + GUI, with
   single-environment stated as elsewhere on mobile.
3. First alternate from the ranking: attachments to providers
   (`chatAttachment.ts`) — high visibility, L-sized per-driver
   work, live-provider verification needs owner logins
   (fixture-driver proof only, as with the PR fixture-gh
   precedent).

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-12, Mobile Diffs client-half batch)

Current exact status-column counts: **152 Exercised / 333 Partial /
27 Pending / 0 Unverified** (counted from the status column after
this batch's edits; total unchanged at 512). Counts deliberately
do not move this batch: the assignment scoped it to the
client-side half of Mobile Diffs only (per-file split + whitespace
toggle + GUI), with inline comments and any diff-comment store
explicitly out of scope, so the Diffs row honestly stays Partial
with shrunken gaps. `cargo test --workspace` fully green this run
(407 unit passed + 2 ignored, 3 bin, 137 HTTP, 3 i18n — no flake
fired); mobile 65 unit + 16 behavior green. `cargo build` succeeds
for both crates; worktree clean at this commit. No provider cap
was hit.

Server change: none needed and none made. Inspection showed the
whitespace toggle already exists server-side as a cookie
(`workbench_diff_ignore_ws`; absent/≠"0" runs `git diff -w`), so
the mobile toggle sends that cookie explicitly (`=1` ignore /
`=0` show) — no new endpoint, no server logic change, and no
client-side line filtering (which would corrupt hunk shape).

Just finished (Mobile Diffs, client half): the ThreadDiff screen
now splits the git diff blob into per-file collapsible sections
(path + rename tracking, +/− counts, binary sections, colored
+/- and hunk lines; raw-blob fallback when no `diff --git`
headers exist) and gained the whitespace toggle above. Exercised
by new unit tests (split incl. rename/delete/add/binary/quoted
paths) and a behavior test asserting the cookie + bearer on the
wire for both modes, plus a Linux Xvfb GUI run on the 7919
scratch server against a real 3-file diff
(`/home/t3code/workbench-terminal-verification/14..16-*.png`:
Ignored = 2 files with headers/counts; Shown adds the
indentation-only file; per-file collapse/expand; both cookie
modes also confirmed directly against the API). Scratch cleanup
used exact PIDs only (`ss -ltnp` for 7919; cmdline-verified
mobile GUI PID); Xvfb :192 (pre-existing) left running.

Mid-flight: none.

Next three batches (ranked 2026-12-12 by user-visible weight
across all 333 Partial rows; `preview.list` stays restated as
blocked at item 1 of every queue until its scope decision, and
workspace drag/split panes stay Partial and unstubbed per
instruction):
1. Mobile Diffs completion (`features/diffs/nativeReviewDiff*`,
   L2040) — inline comments need a small server diff-comment
   store + endpoints; state the design before building (the
   client-half batch above deliberately did not stub any route).
2. Mobile Pull requests (`features/pull-requests/*`, L2031) —
   the server PR surface (detail/comments/review/labels/reviewers)
   is complete and exercised, but mobile is read-only today; needs
   WS transports, detail/comment/edit screens, and a GUI run.
3. Mobile Issues create/edit/comments (`features/issues/*`,
   L2032) — same shape: server tracker mutations are complete,
   mobile detail is read-only; needs edit transports + forms +
   GUI, with single-environment stated as elsewhere on mobile.

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-12, Mobile Terminal panels batch)

Current exact status-column counts: **152 Exercised / 333 Partial /
27 Pending / 0 Unverified** (counted from the status column after
this batch's edits; total unchanged at 512). `cargo test --workspace`
is green modulo one documented parallel-load flake (407 unit passed
+ 2 ignored, 3 bin, 137 HTTP: 136 passed + 1 failure in the full
parallel run — `preview_profiles_persist_…_real_chromium`, the
pre-documented Chromium flake, verified passing alone right after;
mobile 64 unit + 15 behavior green). `cargo build` succeeds for
both crates; the worktree is clean at the commit that records this
handoff. No provider cap was hit.

Server change made (stated per batch discipline): the panels
terminal endpoints gained `terminal_id` addressing (`src/panels.rs`:
body field on POST, `?terminal_id=` on GET session + SSE events,
`?list=1` for all of a thread's sessions; `src/pty.rs`
`normalize_terminal_id` made `pub(crate)`). Why: the PTY manager
was already keyed by `(thread_id, terminal_id)` with full
multi-terminal support, but the HTTP layer only ever addressed the
default terminal, so multi-terminal/resize-to-pane/stream-per-tab
were impossible from any HTTP client. Absent id still means the
default terminal, so the web panel's shapes are unchanged (the
pre-existing HTTP session test passes unmodified).

Just finished (Mobile Terminal panels):
`features/terminal/*` moves Partial → Exercised. The mobile
terminal screen now has a per-thread tab strip (open/switch/close
terminals by id, per-terminal composer drafts), ANSI SGR rendering
of scrollback (16/256/truecolor, bold, dim, `\r` overwrite, tab
stops), PTY resize driven by the measured pane grid (250 ms
throttle, silent failure), and live SSE streaming per selected
terminal (snapshot/output/cleared/reset-resync; Refresh is the
reconnect path). Exercised by the new HTTP multi-terminal test,
mobile unit/behavior tests (ANSI spans, SSE parser, stubbed
multi/resize/stream endpoints), and a Linux Xvfb GUI run against
a scratch secured server
(`/home/t3code/workbench-terminal-verification/`: GUI open with
colored prompt + tabs, typed echo, printf bold-red/256-mint demo,
background ticks streamed without Refresh, “+ New” term-2 marker
isolation both directions, `stty size` 13×44 → 12×92 after window
enlargement, Close with selection fallback). Stated
simplifications are in the row (no cursor/alternate-screen
emulation, bold-as-bright, whole-line input + Ctrl+C button,
pane-quantized throttled resize, Refresh-to-reconnect, Android/
iOS unverified). Scratch cleanup used exact PIDs only (`ss -ltnp`
for the 7919 server; cmdline-verified mobile GUI PID); Xvfb :192
(pre-existing) left running.

Mid-flight: none.

Next three batches (ranked 2026-12-12 by user-visible weight
across all 333 Partial rows; `preview.list` stays restated as
blocked at item 1 of every queue until its scope decision, and
workspace drag/split panes stay Partial and unstubbed per
instruction):
1. Mobile Diffs (`features/diffs/nativeReviewDiff*`, L2030) —
   the daily review loop: screen + git transport exist but are
   GUI-unverified, single-blob, and comment-less; needs per-file
   view + whitespace toggle client-side and a small server
   diff-comment store for inline comments (state before building).
2. Mobile Pull requests (`features/pull-requests/*`, L2031) —
   the server PR surface (detail/comments/review/labels/reviewers)
   is complete and exercised, but mobile is read-only today; needs
   WS transports, detail/comment/edit screens, and a GUI run.
3. Mobile Issues create/edit/comments (`features/issues/*`,
   L2032) — same shape: server tracker mutations are complete,
   mobile detail is read-only; needs edit transports + forms +
   GUI, with single-environment stated as elsewhere on mobile.

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-10, Mobile Workflows run route batch)

Current exact status-column counts: **149 Exercised / 336 Partial /
27 Pending / 0 Unverified** (counted from the status column after
this batch's edits; total unchanged at 512). `cargo test` is green
(407 unit passed + 2 ignored, 136 HTTP, 3 i18n; mobile 54 unit + 13
behavior) and `cargo build` succeeds for both crates; the worktree
is clean at the commit that records this handoff. No provider cap
was hit and no flake fired this run.

Just finished (Mobile Workflows run route):
`WorkflowsScreen`/`WorkflowRunRouteScreen` moves Partial →
Exercised. The mobile client now drives the server workflow engine
end to end: Needs-you questions, runs list, per-definition Run
actions with optional JSON input, and a run detail screen (status,
questions with choice buttons + reason, Resume/Cancel, steps,
references, child runs) over new lib transport
(`fetch_workflow_runs/questions/run`, `start/answer/resume/cancel`).
Real bug caught live: the server emits definition workflow refs as
`name@version` strings, not objects — the type now handles the
real shape (behavior stub corrected to match). Exercised by the
new behavior test `workflow_runs_questions_and_actions_hit_documented_endpoints`
and a Linux Xvfb GUI run against a scratch token-required server
(`/home/t3code/workbench-mobilewf-verification/`: connected
Projects, Workflows with Needs-you + waiting run + Definitions,
run detail with Ship/Hold choices and steps; tapped Ship and the
run completed server-side with `{shipped: v1}`). Stated
simplifications are in the row (no mobile definition editor,
single JSON input field, Android/iOS unverified).

Mid-flight: none.

Next three batches:
1. `preview.list` arc (still blocked as restated in its row; MCP
   preview toolkit scope decision first when unblocked).
2. `_chat.tsx` workspace layout drag/split panes (scoped honestly
   or left Partial with the reason restated), or the Files mobile
   previews (JPEG/WebP/zip/EPUB) — take whichever scopes first.
3. Next Partial cluster by user-visible weight.

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-10, SidebarThreadRow residuals batch)

Current exact status-column counts: **148 Exercised / 337 Partial /
27 Pending / 0 Unverified** (counted from the status column after
this batch's edits; total unchanged at 512). `cargo test` is green
modulo one documented heavy-WS flake (407 unit passed + 2 ignored,
3 i18n, mobile 54 unit + 12 behavior green in-run; the HTTP suite
ran 134 passed + 2 failures in the full run — one real
test-expectation fix (the pre-existing WS probe pinned
`thread.snooze` as an unsupported-command defect; now implemented,
so it pins the malformed-payload defect instead) and
`ws_sweep_setup_…`, which passes alone with its usual companions.
`cargo build` succeeds; the worktree is clean at the commit that
records this handoff. No provider cap was hit.

Just finished (SidebarThreadRow residuals):
`SidebarThreadRow.tsx`/`SidebarSectionHeader` moves Partial →
Exercised. Snooze landed end to end: `snoozed_until`/`snoozed_at`
columns (migration with last-visited backfill), WS
`thread.snooze`/`thread.unsnooze` dispatch (ISO instant in,
malformed payloads defect honestly), row Snooze controls fed by
the configured presets or upstream defaults (`after`/`at`
resolved server-side, `at` in UTC), a Snoozed shelf partitioning
active snoozes ahead of Working/Settled with lazy expiry, Wake
controls, and agent-awareness deliveries suppressed while snoozed.
Unread landed via `last_visited_at` stamped by workspace-shell
thread opens (unread dot on rows, never on the selected row).
Drag ordering landed via row drag handles writing the
`workbench_thread_order` cookie the index handler applies.
Per-instance avatars gained a six-step hue keyed on the provider
instance id. Exercised by
`sidebar_snooze_unread_drag_order_and_instance_avatars` (dots,
visit clearing, cookie order, shelf + Wake, WS snooze instant,
avatar tint), unit test
`snoozed_thread_deliveries_are_suppressed_until_wake`, and a
scratch-binary Chromium run at 1440×1000
(`/home/t3code/workbench-snooze-verification/`: Snoozed shelf with
Wake row, unread dot, synthetic drag writing `2,1` order cookie).
Stated simplifications are in the row (UTC `at` presets, lazy
expiry, shell-load visit recording, device-local drag order).

Mid-flight: none.

Next three batches:
1. `preview.list` arc (still blocked as restated in its row; MCP
   preview toolkit scope decision first when unblocked).
2. `_chat.tsx` workspace layout drag/split panes (resize + split
   thread view) — scoped honestly or left Partial with the reason
   restated.
3. Next Partial cluster from §1/§1a by user-visible weight.

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-10, Index landing batch)

Current exact status-column counts: **147 Exercised / 338 Partial /
27 Pending / 0 Unverified** (counted from the status column after
this batch's edits; total unchanged at 512). `cargo test` is green
modulo one documented parallel-load flake (406 unit passed + 2
ignored, 3 i18n, mobile 54 unit + 12 behavior green in-run; the
HTTP suite ran 134 passed + 1 flake in the full run —
`project_clone_progress_…` on a deadline, the same pre-existing
flake recorded in the General batch's handoff — and passes alone
in 0.27s). `cargo build` succeeds; the worktree is clean at the
commit that records this handoff. No provider cap was hit.

Just finished (Index landing):
`_chat.index.tsx` moves Partial → Exercised, after verifying in
upstream source that the index route's real scope is the
most-recent-project draft landing (saved views live on the
Issues/PR inbox pages, not here). The landing draft now starts in
the most recent non-archived project by thread activity
(`sortScopedProjectsForSidebar` updated_at semantics with
title/id tie-breaks; explicit `?project=` still wins), a failed
landing-draft load renders upstream's retry state instead of an
error page, and the empty post-onboarding workspace renders
upstream's `NoProjectsHero` copy/actions. Exercised by
`index_landing_starts_draft_in_most_recent_project_and_hero_without_projects`
(activity ordering across a 1.1s boundary, explicit-project
precedence, hero gating on the onboarding cookie), unit test
`index_landing_error_and_hero_render_upstream_states`, and a
scratch-binary Chromium run at 1440×1000
(`/home/t3code/workbench-index-verification/`: hero with add-project
form, landing draft in Zeta by newer thread activity). Two real
findings in passing: thread timestamps are milliseconds (mixed
units vs project seconds are still order-correct per source), and
`store.add_project` dedupes by path (test initially shared one
path between both projects). Stated simplifications are in the
row (inline landing draft instead of navigate transition, hero
form instead of palette add-project mode).

Batch-choice note: `_chat.tsx` drag/split panes was assessed and
deferred — upstream's resizable/split workspace is a deep React
layout surface with no honest server-rendered shortcut found this
round; it stays Partial below with that stated.

Mid-flight: none.

Next three batches:
1. `preview.list` arc (still blocked as restated in its row; MCP
   preview toolkit scope decision first when unblocked).
2. `_chat.tsx` workspace layout: resizable sidebar/inspector
   panes + split thread view, or the SidebarThreadRow residuals
   (snooze backend, unread tracking, drag ordering) — take
   whichever scopes honestly first.
3. Next Partial cluster from §1/§1a by user-visible weight.

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-10, Keybindings completion batch)

Current exact status-column counts: **146 Exercised / 339 Partial /
27 Pending / 0 Unverified** (counted from the status column after
this batch's edits; total unchanged at 512). `cargo test` is green
modulo one documented parallel-load flake (405 unit passed + 2
ignored, 3 i18n, mobile 54 unit + 12 behavior green in-run; the
HTTP suite ran 133 passed + 1 flake in the full run —
`terminal_multiple_ids_run_isolated_shells_over_websocket` on a
deadline, the same pre-existing flake recorded in the inbox
batch's handoff — and 134/134 green in the HTTP-only rerun; the
flake passes alone in 1.14s). `cargo build` succeeds; the worktree
is clean at the commit that records this handoff. No provider cap
was hit.

Just finished (Keybindings completion):
`_chat.settings.keybindings.tsx` moves Partial → Exercised. The
upstream default catalogue is ported (`DEFAULT_KEYBINDINGS`:
~77 static rules plus generated thread/model-picker jump commands,
with when clauses), command labels are ported from upstream
`commandLabel`, and upsert validation now matches upstream
`KeybindingCommand` (catalogue or `script.<id>.run`; key 1–64
chars; when ≤256). Effective bindings merge upstream-style
(stored rules replace every default for their command, capped at
the last 256) and are served at the new `GET /api/v1/keybindings`
for executors, while the WS wire stays overrides-only as before.
The settings page renders the full catalogue grouped as upstream
groups it (Navigation/Threads/Composer/Terminal/Preview &
diff/Appearance/Project scripts/Other), sorted by label, with
Default badges, conflict flags over normalized chords with
overlapping when clauses, per-row recorder edit forms (new
recorder in `workbench-settings.js`), Reset-to-default per
overridden command, and a catalogue-backed add form. The web
palette now resolves `commandPalette.toggle`/`chat.new` chords
from the effective endpoint with the hardcoded chords as fallback.
Exercised by
`keybindings_catalogue_defaults_conflicts_reset_and_effective_endpoint`
(defaults render, unknown-command refusal, mod+k conflict,
override replace + reset restore against the endpoint), the
pre-existing round-trip (command updated to a catalogue id), and
a scratch-binary Chromium run at 1440×1000 vs upstream 3773
(`/home/t3code/workbench-keys-verification/`: upstream panel,
workbench catalogue with a real conflict badge, palette override
proven live — plain Ctrl+K inert, Ctrl+Shift+K opens). Stated
simplifications are in the row (overrides-only wire retained,
platform-blind conflict normalization, text when-clause editing
instead of the structured builder, palette-only execution in this
web UI, when passthrough instead of compiled ASTs).

Mid-flight: none.

Next three batches:
1. `preview.list` arc (still blocked as restated in its row; MCP
   preview toolkit scope decision first when unblocked).
2. `_chat.tsx` workspace layout: drag/split panes verification, or
   `_chat.index.tsx` home/search/saved-views scope — take whichever
   the surface tables show closer to done.
3. Next Partial cluster from §1/§1a (workspace surfaces) by
   user-visible weight.

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-11, Chat settings completion batch)

Current exact status-column counts: **145 Exercised / 340 Partial /
27 Pending / 0 Unverified** (counted from the status column after
this batch's edits; total unchanged at 512). `cargo test` is green
(405 unit passed + 2 ignored, 133 HTTP, 3 i18n; mobile 54 unit + 12
behavior) and `cargo build` succeeds; the worktree is clean at the
commit that records this handoff. No provider cap was hit and no
flake fired this run. One compile break in web unit tests (old
`transcript()` call sites missing the new visibility argument) was
caught by the full run and fixed in-batch.

Batch-order note: `preview.list` is still first below and still
blocked — restated once more in its row this batch per instruction:
it needs the agent-control subsystem (ServerBrowser automation
ownership, per-agent limits, opener/reveal plumbing, ~4,200 lines
plus the MCP preview toolkit) and a desktop webview host this
eframe desktop does not have, so it stays Partial and unstubbed.
This batch therefore ran handoff item 2 again.

Just finished (Chat settings completion):
`_chat.settings.chat.tsx` moves Partial → Exercised. The full
upstream panel landed with live-verified copy/defaults (Composer:
Rich text composer, Send shortcut with upstream labels, Show
skills in slash menu; Follow-ups with shortcut-dependent
descriptions; Subagents and side chats open target; Activity tool
call visibility; Screen reader announcements + window title), and
every preference has a real consumer: rich text renders a live
Markdown preview in both composers, follow-up steer interrupts the
current run and starts the new prompt ahead of the queue
(`start_specific_queued_run`; hidden form field + device cookie,
Ctrl/⌘ at submit flips per message, WS `followUpBehavior`
honoured), `$` always opens the skills insertion menu and `/`
lists skills only when the preference is on (new `GET /api/v1/skills`
over `tools_list`), tool-call visibility filters transcript steps
(hideSuccessful keeps failure-marked steps; zen shows final
answers), screen-reader announcements drive an aria-live region
polled from the thread snapshot, the window title gains the status
prefix when enabled, and side-panel target embeds child transcripts
in lineage details. Load-bearing find in passing: the
workspace/settings CSP lacked `connect-src`, silently blocking
every same-origin fetch (skills, SR polling, and the pre-existing
notifications poll) — added `connect-src 'self'` to those shells.
Exercised by `chat_settings_preferences_persist_and_drive_thread_page`,
`follow_up_steer_interrupts_current_run_and_jumps_queue`
(subprocess binary + fake codex: [cancelled, completed, completed]
with the steer jumping the queue; the same flow against an
in-process server hung on the second provider spawn for reasons
that did not reproduce against the built binary, so the test runs
the binary), and a scratch-binary Chromium run at 1440×1000 vs
upstream 3773 (`/home/t3code/workbench-chat-verification/`:
settings with upstream defaults, rich preview, `$demo-skill`
insertion, SR region text). Stated simplifications are in the row
(preview instead of inline rich text; interrupt-and-start-next
steer; heuristic hideSuccessful; `/` menu lists skills only — no
upstream command catalogue or keybinding-intent resolution;
no Advanced disclosure; SR polling instead of streaming).

Mid-flight: none.

Next three batches:
1. `preview.list` arc (still blocked as restated in its row; MCP
   preview toolkit scope decision first when unblocked).
2. `_chat.tsx` workspace layout: drag/split panes verification, or
   `_chat.index.tsx` home/search/saved-views scope — take whichever
   the surface tables show closer to done.
3. `_chat.settings.keybindings.tsx` completion: upstream default
   command catalogue, conflict detection and shortcut recorder.

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-10, Diffs completion batch)

Current exact status-column counts: **144 Exercised / 341 Partial /
27 Pending / 0 Unverified** (counted from the status column after
this batch's edits; total unchanged at 512). `cargo test` is green
(405 unit passed + 2 ignored, 131 HTTP, 3 i18n; mobile 54 unit + 12
behavior) and `cargo build` succeeds; the worktree is clean at the
commit that records this handoff. No provider cap was hit and no
flake fired this run.

Just finished (Settings → Diffs completion):
`_chat.settings.diffs.tsx` moves Partial → Exercised. The full
upstream panel landed with live-verified copy/defaults: Diff layout
(stacked default/split), Hide whitespace changes (default hide),
Default diff file state (collapsed default), Diff colors
(red-green default/blue-orange), Open pull requests and changes
panels proactively (default off), and Open pull requests in T3 Code
(default on) — every row a validated cookie preference with a real
consumer. The diff viewer was rebuilt on a parser
(files→hunks→lines with old/new counters): stacked rendering keeps
marker-prefixed lines, split rendering pairs deletions with
following additions (context paired, line numbers both sides),
files are native `<details>` sections honouring the
collapsed/expanded default, and color schemes swap CSS variables
for add/del backgrounds. Proactive panels render on the thread
page only when enabled: linked pull requests first, else a Changes
summary at ≥3 files or ≥50 changed lines (computed from
`workspace::status_detail` in the index handler). PR inbox titles
open the in-app detail by default with the host link beside them,
or the provider URL when opted out. Exercised by
`diffs_settings_viewer_preferences_and_proactive_panels` (defaults,
400s, cookie persistence, split pairing, both proactive branches),
PR-links flip assertions in the inbox fixture test, unit test
`diff_split_pairs_deletions_with_additions_and_numbers_lines`, and
a scratch-binary Chromium run at 1440×1000 vs upstream 3773
(`/home/t3code/workbench-diffs-verification/`: upstream settings,
workbench settings, default stacked/collapsed viewer, split
blue-orange expanded viewer, live proactive branches over HTTP).
Stated simplifications are in the row (no local inline diff
comments — no such backend here; no diff-toolbar toggle; proactive
renders an inspector section with links instead of auto-opening a
right-panel tab; transcript PR links stay external).

Mid-flight: none.

Next three batches:
1. `preview.list` arc: automation ownership metadata on open/list
   (internal `automationOwner` param, per-agent/server tab limits,
   `openerTabId`/`revealRequest`, sorted-by-`updatedAt` list) behind a
   scoped agent-control slice, then desktop-host surfaces
   (markHeadless/announce equivalents) — needs a desktop browser host
   for the last piece; the MCP preview toolkit scope decision comes
   first.
2. `_chat.settings.chat.tsx` completion: keybinding-system
   resolution for the send shortcut and the remaining chat
   preferences with real consumers.
3. `_chat.tsx` workspace layout: drag/split panes verification, or
   `_chat.index.tsx` home/search/saved-views scope — take whichever
   the surface tables show closer to done.

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-10, Issues detail/edit batch)

Current exact status-column counts: **143 Exercised / 342 Partial /
27 Pending / 0 Unverified** (counted from the status column after
this batch's edits; total unchanged at 512). `cargo test` is green
(404 unit passed + 2 ignored, 130 HTTP, 3 i18n; mobile 54 unit + 12
behavior) and `cargo build` succeeds; the worktree is clean at the
commit that records this handoff. No provider cap was hit and no
parallel-load flake fired this run. One real failure was caught and
fixed rather than rerun past: the i18n suite pinned the pre-rewrite
pull-requests hint copy (invisible in the inbox batch because its
HTTP failure stopped cargo before the i18n binary ran) — the
assertion now pins the current inbox copy, and the inbox row states
the literal-English filter labels.

Just finished (Issues detail/edit surfaces):
`_chat.issues.tsx` moves Partial → Exercised. The detail page gained
upstream `IssueDetailPanel`'s operations as server-rendered forms
over the exercised WS drivers: metadata block (author,
created/updated/closed, assignees, label chips), title+description
edit gated by capabilities/permissions (with upstream's
`_No description provided._` fallback), whole-set labels/assignees
pickers fed by `issues.candidates`, a Move-to-state form listing
the other workflow states, grouped reaction toggles plus
add-reaction selects on the issue and comments, an Activity events
list, and Linked threads with unlink forms. The create form carries
the same candidate pickers. Panel credential resolution now matches
WS (first stored account from `issueTrackers.connect`, else host
env) instead of env-only. Two real bugs caught by the new test and
fixed: `serde_urlencoded` will not build `Vec<String>` from repeated
plain form keys (create/update forms now parse pairs by hand,
accepting `label` and `label[]`), and a missing
`local.internal_note` catalog key. New `local.*` strings landed in
all 11 catalogs. Exercised by
`issues_panel_detail_edit_surfaces_over_loopback_linear_stub`
(stored account with empty env token; every write recorded at the
loopback stub with resolved ids), unit test
`form_pairs_collect_repeated_keys_in_order`, and a scratch-binary
Chromium run at 1440×1000 vs upstream 3773
(`/home/t3code/workbench-issues2-verification/`: upstream
`No trackers to read` empty state, workbench detail + list,
live edit POST recorded at the stub). Stated simplifications are
in the row (inline forms for inline editors/pickers, events after
comments rather than merged, no templates/saved views/list menus).

Mid-flight: none.

Next three batches:
1. `preview.list` arc: automation ownership metadata on open/list
   (internal `automationOwner` param, per-agent/server tab limits,
   `openerTabId`/`revealRequest`, sorted-by-`updatedAt` list) behind a
   scoped agent-control slice, then desktop-host surfaces
   (markHeadless/announce equivalents) — needs a desktop browser host
   for the last piece; the MCP preview toolkit scope decision comes
   first.
2. Settings → Diffs completion: per-file collapse/expand and
   side-by-side/inline-review on the grouped diff component.
3. `_chat.settings.chat.tsx` completion: keybinding-system
   resolution for the send shortcut and the remaining chat
   preferences with real consumers.

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-10, Pull-requests inbox batch)

Current exact status-column counts: **142 Exercised / 343 Partial /
27 Pending / 0 Unverified** (counted from the status column after
this batch's edits; total unchanged at 512). `cargo test` is green
modulo the documented parallel-load flakes (403 unit passed + 2
ignored, 3 i18n, mobile 54 unit + 12 behavior all green in-run; the
HTTP suite ran 128 passed + 1 flake in each of two full runs —
`preview_profiles_…_with_real_chromium`, then
`terminal_multiple_ids_…` on a deadline — both pre-existing
documented flakes in subsystems this batch did not touch, and both
pass alone in seconds: 5.79s and 0.98s). `cargo build` succeeds;
the worktree is clean at the commit that records this handoff. No
provider cap was hit.

Batch-order note: this batch ran the handoff's item 2, because
`preview.list` still cannot honestly close (agent-control subsystem
+ desktop webview host prerequisite, restated below every batch
since). It stays first below with that arc stated.

Just finished (global pull-request inbox):
`_chat.pull-requests.tsx` moves Partial → Exercised. The panel no
longer lists per-thread legacy reviews; it reads the merged
cross-project list through the exercised WS drivers
(`ws::pull_requests_list`/`list_stats`/`detail`/`checks`/`summary`/
`stack`, now `pub(crate)`), with upstream's search-schema params
(involvement/state/sort/q/repository/number/project/host/draft/
review/checks/author/labels; invalid values fall back to defaults
exactly like upstream `validateSearch`), involvement grouping
(Authored / Review requested / Others with upstream labels and
order), all seven upstream sorts ported (merge-readiness tiers,
blocked-on-author/reviewer tiers, recency, newest/oldest by
createdAt, largest/smallest by diff size), upstream local query
matching (row haystack + `label:` terms) with score ranking while
searching, per-project errors as alerts, upstream's empty state,
flat cursor pagination over the grouped order, and a selected-PR
detail section (counts/branches, reviewers, body, checks with
URLs, GitHub stack layers, linked threads with source-control
links). Three real bugs caught by the new test and fixed:
`projectId` is a string in list entries (detail links got 0),
size-aware sorts ranked before `listStats` merged, and filter
selects submitted capitalized field names the query ignores.
Exercised by
`pull_requests_inbox_panel_filters_groups_sorts_and_detail_with_fixture_gh`
(fixture `gh`: ready order + groups + broken-project error,
updated/newest/oldest/largest rankings, invalid-literal fallbacks,
state/involvement/draft filters, `q`/`label:`/author searches,
empty state, detail), two new panel unit tests
(`pr_inbox_params_fall_back_like_upstream_search_schema`,
`pr_inbox_query_matching_ports_upstream_haystack_and_label_terms`),
and a scratch-binary Chromium run at 1440×1000 side-by-side with
upstream 3773 (`/home/t3code/workbench-prinbox-verification/`:
upstream empty inbox + Sort/Filters menus, workbench grouped rows
with ready-order #45 ahead of #42, detail with checks/stack/linked
thread). Stated simplifications are in the row (single-column
server-rendered page with inline filter form instead of the
two-pane React page/menus/saved views/environment picker/keyboard
navigation; explicit selected params instead of `selectedUrl`;
flat grouped-order cursor; per-ref `listStats` reads).

Mid-flight: none.

Next three batches:
1. `preview.list` arc: automation ownership metadata on open/list
   (internal `automationOwner` param, per-agent/server tab limits,
   `openerTabId`/`revealRequest`, sorted-by-`updatedAt` list) behind a
   scoped agent-control slice, then desktop-host surfaces
   (markHeadless/announce equivalents) — needs a desktop browser host
   for the last piece; the MCP preview toolkit scope decision comes
   first.
2. `_chat.issues.tsx` workspace detail/edit surfaces (tracker browse
   exists; upstream issue detail/edit larger).
3. Settings → Diffs completion: per-file collapse/expand and
   side-by-side/inline-review on the grouped diff component.

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-10, Settings → General completion batch)

Current exact status-column counts: **141 Exercised / 344 Partial /
27 Pending / 0 Unverified** (counted from the status column after this
batch's edits; total unchanged at 512). `cargo test` is green (401
unit passed + 2 ignored, 128 HTTP, 3 i18n; mobile 54 unit + 12
behavior) and `cargo build` succeeds; the worktree is clean at the
commit that records this handoff. One full-run parallel-load flake
(`project_clone_progress_…`) failed once on a deadline and passes
alone; no provider cap was hit.

Batch-order note: this batch ran the handoff's item 2 before item 1
(batch-4/Forge-PR precedent), because `preview.list` still cannot
honestly close: its named gaps need the agent-control subsystem
(upstream ServerBrowser automation — `automationOwner`, per-agent
limits, opener/reveal plumbing, ~4,200 lines plus the MCP preview
toolkit) and a desktop webview host this eframe desktop does not
have, so Exercised could not move on it this batch. It stays first
below with that prerequisite arc stated.

Just finished (Settings → General completion):
`_chat.settings.general.tsx` moves Partial → Exercised. Project
grouping (upstream `sidebarProjectGroupingMode`, default
`repository`), project order (`sidebarProjectSortOrder`, default
`updated_at` = "Last user message") and the Working section
(`sidebarWorkingShelfEnabled`, default on) landed as device-local
cookies with upstream copy and validation, consumed by
`web::sidebar`: grouping merges same-repository projects (canonical
key from the origin remote; `repository_path` splits by relative
path from the git top-level; `separate` keeps per-project groups;
physical-path fallback for non-git projects) in both the new-thread
project picker and the boring-sidebar folders, order sorts groups by
latest thread activity with upstream tie-breaks, and the Working
section folds running threads only when enabled and the boring
sidebar is off (upstream copy: the boring sidebar has none).
Focused-thread notification suppression ported from upstream
`ThreadNotificationCoordinator.present`: sound plays regardless,
in-app toasts only while visible+focused and for another thread, OS
notifications suppressed while focused — verified live in Chromium
(active thread → sound only; other thread → sound+toast). The
inline browser-permission prompt landed with upstream
`NotificationSettings` behaviour/copy (unsupported/insecure,
request-failure and not-granted refusals shown in-row; the save
proceeds only on grant; sound modes unlock audio on the gesture).
Load-bearing find in passing: the workspace scripts
(composer/palette/notifications/nav) were only injected on draft
pages, so they never ran on thread pages — the notifications gate
could not have worked there; they now load in every workspace shell
that can operate or has a thread selected. Exercised by
`general_sidebar_grouping_order_working_shelf_and_notification_focus`
(real git repos: picker + folder merges in all three modes, cookie
persistence/refusals, scripts on thread pages), four new web unit
tests (canonical-key parsing, grouping modes, sort order, working
shelf), and a scratch-binary Chromium run at 1440×1000 side-by-side
with upstream 3773 (`/home/t3code/workbench-general2-verification/`:
workbench General with the three Sidebar rows, workspace with the
running thread folded into Working, live `deliveryPlan` gate, live
permission-denied inline message; upstream-general capture there).
Stated simplifications are in the row (mode select instead of
switch + per-project overrides, `created_at` from project
timestamps, palette ordering has no project list, git-at-render
identities with physical fallback).

Mid-flight: none.

Next three batches:
1. `preview.list` arc: automation ownership metadata on open/list
   (internal `automationOwner` param, per-agent/server tab limits,
   `openerTabId`/`revealRequest`, sorted-by-`updatedAt` list) behind a
   scoped agent-control slice, then desktop-host surfaces
   (markHeadless/announce equivalents) — needs a desktop browser host
   for the last piece; the MCP preview toolkit scope decision comes
   first.
2. `_chat.pull-requests.tsx` global inbox completion: filters/stacks/
   detail/checks parity on the web panel (WS reads already exercised).
3. `_chat.issues.tsx` workspace detail/edit surfaces (tracker browse
   exists; upstream issue detail/edit larger).

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-10, Forge/PR residuals batch)

Current exact status-column counts: **140 Exercised / 345 Partial / 27
Pending / 0 Unverified** (counted from the status column after this
batch's edits; total unchanged at 512). `cargo test` is green (397 unit
passed + 2 ignored, 127 HTTP, 3 i18n; mobile 54 unit + 12 behavior) and
`cargo build` succeeds; the worktree is clean at the commit that records
this handoff. No provider cap was hit.

Batch-order note: this batch ran the handoff's item 2 before item 1
(batch-4 precedent), because `preview.list` cannot honestly close yet:
its named gaps need the agent-control subsystem (upstream ServerBrowser
automation — `automationOwner`, per-agent limits, opener/reveal plumbing,
~4,200 lines plus the MCP preview toolkit) and a desktop webview host
this eframe desktop does not have, so Exercised could not move on it
this batch. It stays first below with that prerequisite arc stated.

Just finished (Forge/PR residuals): `pullRequests.runAction` moves
Partial → Exercised. GitHub stack actions landed (`includeStack`):
stack pin validation ported from `githubStackActions.ts` (stack number,
top-layer rule for update-branch, expected-head pins per open layer,
draft refusal), merge via `PUT pulls/{n}/merge-async` + polled uuid
with upstream backoff/deadline and its pending/failed error texts,
enable-auto-merge via the `includeStack: true` GraphQL mutation with
the already-mergeable fallback to stack merge, disable-auto-merge with
`includeStack: true`, and update-branch through the branch-access check
plus a ported cascade rebase (`githubStackRebase.ts`: scratch-repo
fetch, per-layer replay onto the new parent, force-with-lease pushes,
conflict abort). `approve-workflows` now ports upstream's full
rechecks: unique-head filtering over `PullRequestHeads`, run-list
bounds and PR-association filtering, and a per-run head re-read +
re-list before each approval (head-changed refusal). Forgejo gained
disable-auto-merge (`DELETE pulls/{n}/merge`), update-branch
(`POST .../update?style=`), and upstream's merge body
(`delete_branch_after_merge` from the repo default, `head_commit_id`
pin, merged-recheck when a deletion refusal follows a landed merge);
draft/delete-branch refuse with upstream's unsupported message —
upstream's Forgejo API has no draft conversion endpoint and its action
set has no delete-branch, so the earlier "Forgejo draft/delete-branch"
framing is narrowed to those refusals. Azure comment threads were
verified against pinned upstream: its driver reports `comment: false`
and refuses the comment operation by design, so this port's refusal is
parity, not a gap (asserted in the Azure fixture test; the comment
row's wording corrected). Web action controls landed on the forge
panels: per-PR action forms (backend action set, merge/update methods)
posting to `/thread/{id}/source-control/action` through the same
dispatch as WS runAction, with new `local.*` strings in all 11 catalogs.
Exercised by the extended `pull_requests_run_action..._with_fixture_gh`
(stack PUT/poll captured, moved-pin refusal before any write,
enable/disable `includeStack` captured, update-branch gate + access
refusal, approve head-changed refusal), the Forgejo/Azure fixture
extensions, new unit tests
`cascade_rebase_replays_layers_onto_new_base_and_pushes_with_lease` +
`cascade_rebase_conflict_aborts_without_pushing` (real git against a
bare remote), new `forge_panel_action_controls_run_through_fixture_gh`,
and a scratch-binary Chromium run at 1440×1000 side-by-side with
upstream 3773 (`/home/t3code/workbench-forge2-verification/`: workbench
source-control panel with action controls applied live, a real POST
recorded `pr close 42` at the fixture, upstream pull-requests inbox).
Stated simplifications are in the row (Azure auto-complete REST
analogue with live acceptance needing owner credentials, cascade
remote via checkout origin + `gh auth token`, REST-only run listing,
no stack scope on the web panel, WS stack update-branch exercised
through gates/access with rebase mechanics unit-proven).

Mid-flight: none.

Next three batches:
1. `preview.list` arc: automation ownership metadata on open/list
   (internal `automationOwner` param, per-agent/server tab limits,
   `openerTabId`/`revealRequest`, sorted-by-`updatedAt` list) behind a
   scoped agent-control slice, then desktop-host surfaces
   (markHeadless/announce equivalents) — needs a desktop browser host
   for the last piece; the MCP preview toolkit scope decision comes
   first.
2. Settings → General completion: project-grouping/order and the
   Working-section control, per-thread OS notification suppression
   while focused, and the inline browser-permission prompt.
3. `_chat.pull-requests.tsx` global inbox completion: filters/stacks/
   detail/checks parity on the web panel (WS reads already exercised).

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-10, Appearance completion batch)

Current exact status-column counts: **139 Exercised / 346 Partial / 27
Pending / 0 Unverified** (counted from the status column after this
batch's edits). `cargo test` is green (395 unit passed + 2 ignored,
126 HTTP, 3 i18n; mobile 54 unit + 12 behavior) and `cargo build`
succeeds; the worktree is clean at the commit that records this
handoff. One full-run parallel-load flake (`preview_profiles_…_with_real_chromium`)
failed once and passes alone; the full HTTP suite is green at 126 on
rerun. No provider cap was hit.

Just finished (batch 7, Appearance completion):
`_chat.settings.appearance.tsx` moves Partial → Exercised. The Themes
library landed: six built-in cards (T3 Code/T3 Chat/Grove/Ocean/
Ember/Iris) with per-mode SVG gradient orbs mirroring upstream's
swatch derivation, light/dark halves (`workbench_theme_halves`)
applied by the appearance script from upstream's boot palettes plus
derived roles; custom themes (create with name/appearance/
background/accent/advanced roles/custom CSS, edit, duplicate with
`(1)` uniquification, export `<id>.json`, remove resetting halves,
cookie-backed) and import for T3 `version:1` files and VS Code color
themes (upstream refusals, type/luminance inference, include-chain
merging) via paste, file picker/drag-drop or Open VSX
search + extension download (stored/deflate zip, checksum when
offered). SidebarRowLayoutRow landed: an inline customize section
(upstream-sample preview, per-token line/form/position controls,
spacers, Fit/Same row height) consumed by `web::sidebar_thread`
tokens fed by store counts, per-thread git branch and running
terminals. Thread details now offer all fourteen registry items
with card-order positions in both inspectors; effort display gained
its consumer (composer effort select storing `model#effort` + bars
meter); math rendering typesets via pulldown-cmark math spans.
Load-bearing find in passing: the inline appearance script never
executed under the shells' CSP (`script-src 'self'`), so contrast/
typography/chat-width prefs were inert in browsers — the script is
now the external `/workbench-appearance.js` asset in every shell
that carried it, and was verified live (Grove-dark computed vars
match the boot palette). Exercised by
`appearance_theme_library_sidebar_layout_effort_and_math`,
`appearance_vsx_search_and_import_over_loopback_stub`, seven new
unit tests, and scratch Chromium at 1440×1000 side-by-side with
upstream 3773 (`/home/t3code/workbench-appearance2-verification/`:
workbench themes grid, Grove-dark applied shell, upstream
appearance/create/add/sidebar-dialog captures). Stated
simplifications are in the row (inline forms for the popover/
dialogs, drag→position controls, static preview samples,
cookie-backed custom themes without VS Code syntax styles, Side
chats under Lineage, recorded-token Usage/Context surfaces,
pulldown math spans instead of KaTeX).

Mid-flight: none.

Next three batches:
1. `preview.list` desktop-host surfaces + automation ownership
   (needs a desktop browser host and the agent-control subsystem).
2. Forge/PR residuals continued: stack auto-merge `includeStack`,
   Forgejo draft/update-branch/delete-branch, Azure comment
   threads, web action controls on the forge panels.
3. Settings → General completion: project-grouping/order and the
   Working-section control, per-thread OS notification suppression
   while focused, and the inline browser-permission prompt.

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-10, Settings layout batch)

Current exact status-column counts: **138 Exercised / 347 Partial / 27
Pending / 0 Unverified** (counted from the status column after this
batch's edits). `cargo test` is green (388 unit passed + 2 ignored,
124 HTTP, 3 i18n; mobile 54 unit + 12 behavior) and `cargo build`
succeeds; the worktree is clean at the commit that records this
handoff. No provider cap was hit.

Just finished (batch 6, Settings layout): `_chat.settings.tsx` moves
Partial → Exercised. The settings shell gained cross-page search
(upstream's searchable registry reduced to a curated index rendered
into every shell: searching "contrast" on General now offers
"Contrast · Appearance", linking to `/settings/appearance?q=contrast`
where the query pre-filters rows, with scope params carried) and
scoped controls (header environment + project selects; the project
scope narrows the Threads page by project, scope params persist
across nav links via the settings script, unknown environments keep
the honest notice). ThreadDetailsItemsRow also landed for the six
items this shell's draft inspector renders (environment, open-in,
scripts, branch, git actions, changes): checkboxes on Appearance
persist `workbench_thread_details` and `draft_inspector` skips
disabled sections — Appearance stays Partial (theme library,
sidebar-row layout, the other nine detail items with no card surface
here, drag/reorder). Exercised by
`settings_search_scope_thread_details_and_project_filter` (index +
scope form in shell, JS cross-page logic, project-filtered threads,
thread-details cookie round-trip through the draft inspector's
scripts block) and scratch Chromium at 1440×1000
(`/home/t3code/workbench-settingsbatch-verification/`:
cross-search results on General, Thread details row checked on
Appearance, one-line scope header). One existing assertion tightened:
the Projects unknown-scope test now asserts no project ROW (the
header scope select legitimately names projects).

Mid-flight: none.

Next three batches:
1. Appearance completion: ThemeLibrary built-in theme cards +
   custom theme import/files, SidebarRowLayoutRow controls.
2. `preview.list` desktop-host surfaces + automation ownership
   (needs a desktop browser host and the agent-control subsystem).
3. Forge/PR residuals continued: stack auto-merge `includeStack`,
   Forgejo draft/update-branch/delete-branch, Azure comment threads,
   web action controls on the forge panels.

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-10, Forge residuals batch)

Current exact status-column counts: **137 Exercised / 348 Partial / 27
Pending / 0 Unverified** (counted from the status column after this
batch's edits). `cargo test` is green (388 unit passed + 2 ignored,
123 HTTP, 3 i18n; mobile 54 unit + 12 behavior) and `cargo build`
succeeds; the worktree is clean at the commit that records this
handoff. No provider cap was hit; no parallel flakes this run.

Just finished (batch 5, Forge residuals): GitHub `revert` (GraphQL
`revertPullRequest` on the PR node id) and `approve-workflows`
(action-required runs for the head sha/branch, paged ≤1000, each
approved via REST) landed in `forge::pr_run_action`; Bitbucket
merge/decline actions (upstream merge-strategy mapping), partial-PUT
update and `content.raw` comment landed in `more_forges` and are
wired into the WS runAction/update/comment dispatch with the
expected-head guard; Azure REST actions landed (completed +
squashMerge, abandoned, active, isDraft both ways, auto-complete via
the signed-in profile id with squash flag only when a method is
given, disable by clearing `autoCompleteSetBy`, update-branch no-op
mirroring upstream's empty-args update) plus PATCH update.
`pullRequests.stack` moves Partial → Exercised: re-verified against
upstream source, its github.com gate is upstream's own
(`stacks: input.host.toLowerCase() === "github.com"`), so the
previously stated host gap was wrong and is withdrawn — the 2026-12-09
fixture evidence (two layers, 404 → null) stands. Exercised by the
extended `pull_requests_run_action_update_and_comment_with_fixture_gh`
(revert mutation + node id captured; approve-workflows list + approve
POST captured — the fixture's GraphQL log now overwrites per call so
stale bodies cannot match later mutations) and recorded writes in
`bitbucket_detail_checks_and_summary_over_websocket_with_loopback_fixture`
(merge squash, decline, draft refused, title-only PUT, comment) and
`azure_detail_and_summary_over_websocket_with_loopback_fixture`
(completed/squash, abandoned, active, draft/ready, autoCompleteSetBy
set+cleared, revert refused, title PATCH), plus a scratch-binary smoke
(health, `/pull-requests` and `/issues` 200 in
`/home/t3code/workbench-forge-verification/`). `pullRequests.runAction`
stays Partial: approve-workflows omits upstream's unique-head and
per-run re-read rechecks, Azure auto-complete is the REST analogue of
the `az` flags (live acceptance unverified — owner credentials), and
stack auto-merge `includeStack`, Forgejo draft/update-branch/
delete-branch and web action controls remain (named in its row).

Mid-flight: none.

Next three batches:
1. Appearance completion: ThemeLibrary built-in theme cards plus
   custom theme files, ThreadDetailsItemsRow and SidebarRowLayoutRow.
2. `preview.list` desktop-host surfaces (needs a desktop browser
   host); remaining Settings residuals (browser desktop-only controls
   stay notices until a desktop host exists).
3. Forge/PR residuals continued: stack auto-merge `includeStack`,
   Forgejo draft/update-branch/delete-branch, Azure comment threads,
   web action controls on the forge panels.

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-10, Issues bindings batch)

Current exact status-column counts: **136 Exercised / 349 Partial / 27
Pending / 0 Unverified** (counted from the status column after this
batch's edits). `cargo test` is green (388 unit passed + 2 ignored,
123 HTTP, 3 i18n; mobile 54 unit + 12 behavior) and `cargo build`
succeeds; the worktree is clean at the commit that records this
handoff. Heavy WS/terminal tests flaked twice under parallel load in
full runs this batch (`ws_sweep_…`, `terminal_multiple_ids_…` — the
latter also once alone at a 20s timeout) and pass on rerun; the full
HTTP suite is green at 123 on rerun. No provider cap was hit.

Just finished (batch 4, Issues workspace listing): project→tracker
bindings landed, moving `issues.list`, `issueTrackers.connect` and
`issueTrackers.bindProject` Partial → Exercised.
`issueTrackers.connect` ports upstream's probe-then-store flow
(required Jira site/email fields with upstream's refusal details,
held-elsewhere duplicate refusal, first-account replace, `addAccount`
minting an id, null-token disconnect clearing that account's
bindings); credentials and bindings live in the local settings store
under stripped internal keys, never returned by list/settings, and
the host-env credential remains the de-facto first account.
`resolve_ws_tracker` now resolves binding account → stored account →
env, so every `issues.*` method reads through stored credentials.
`issues.list` ports upstream `IssueService.list` over bound scopes:
cursor-key dedupe, host narrowing with pre-filter tracker summaries,
involvement viewers per host/account, per-scope project errors with
tracker-detail mapping, host-unusable only when every account failed
unauthenticated, merged newest-first entries, per-scope
`nextCursors`, and the `scopes` echo. Also fixed in passing:
`linear_capabilities().templates` is now true (Batch 1 landed Linear
templates without updating the flag). Exercised by
`issues_bindings_connect_bind_and_list_over_loopback_stubs` (real
websocket against loopback Linear/Jira stubs: connect/probe/store,
duplicate refusal, added account, Jira field refusal + connect,
bind/unbind/unknown-account refusals, bound listing, cursor
continuation, assigned viewer, additionalScopes, disconnect clearing)
plus a scratch-binary smoke (health, catalogue, `/issues` 200 +
screenshot in `/home/t3code/workbench-issuesbind-verification/`).
Batch-order note: this batch ran before the Forge residuals item
because `pullRequests.runAction` cannot honestly close yet (stack
actions remain), and Exercised must move every batch; Forge residuals
are next below.

Mid-flight: none.

Next three batches:
1. Forge/PR residuals continued: GitHub `revert` (GraphQL
   `revertPullRequest`) and `approve-workflows` in `pr_run_action`;
   Bitbucket merge/decline + update/comment and Azure REST actions
   (complete/abandon/reopen/draft) + update in `more_forges`;
   `pullRequests.stack` un-gated from github.com (row → Exercised).
2. Appearance completion: ThemeLibrary built-in theme cards plus
   custom theme files, ThreadDetailsItemsRow and SidebarRowLayoutRow.
3. `preview.list` desktop-host surfaces (needs a desktop browser
   host); remaining Settings screens residuals (browser desktop-only
   controls stay notices until a desktop host exists).

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-10, Appearance + Browser settings batch)

Current exact status-column counts: **133 Exercised / 352 Partial / 27
Pending / 0 Unverified** (counted from the status column after this
batch's edits). `cargo test` is green (388 unit passed + 2 ignored,
122 HTTP, 3 i18n; mobile 54 unit + 12 behavior) and `cargo build`
succeeds; the worktree is clean at the commit that records this
handoff. The documented parallel-load WS flake (`ws_sweep_…`) failed
once in a full run and passes alone/rerun. No provider cap was hit.

Just finished (batch 3, Settings screens completion): the Appearance
Interface remainder and Typography landed — contrast (50–200, upstream
base/boost/border-boost vars with real border/input color-mix
consumers), chat width now takes upstream's comfortable/wide/full
literals (legacy compact cookie still reads), HTML preview width
(var consumed by `.preview-frame`), effort display and math rendering
(persisted + `data-*` attributes; no composer effort picker or TeX
renderer exists to consume them yet), panel animation duration
(var on the skip-link transition), environment identification
(sidebar version pill shown in pill mode), composer-context toggle,
and typography (interface root size, prompt/code/terminal px vars and
font stacks prepended to the defaults, terminal vars applied in the
terminal-output document, smoothing). `_chat.settings.browser` moves
to Exercised: Agent access toggle over `enableAgentBrowserAccess`,
search-engine + validated custom-URL cookies consumed by the thread
Browser panel (`data-search-engine`/`data-custom-search-url` +
upstream template resolution in `workbench-browser.js`), and the
desktop-only rows (profiles/link target/floating preview/viewport/
zoom/appearance/recordings) carrying upstream web's own
"Only available in the desktop app." notice. Exercised by
`appearance_remainder_preferences_persist_and_apply` and
`browser_settings_search_engine_agent_access_and_desktop_rows`
(persistence, validation ranges/literals/caps, prefill, template
validity note), the pre-existing appearance test, and side-by-side
scratch Chromium at 1440×1000 vs upstream 3773
(`/home/t3code/workbench-appearance-verification/{workbench,upstream}-{appearance,browser}.png`).
Appearance stays Partial: ThemeLibrary, ThreadDetailsItemsRow,
SidebarRowLayoutRow, the math render path and the effort consumer
remain (named in its row). One regression caught and fixed in-batch:
panel documents briefly gained the appearance script, tripping the
file-page no-script XSS assertion — the script now ships only in the
workspace/settings shells and the terminal-output document.

Mid-flight: none.

Next three batches:
1. Forge/PR residuals continued: `pullRequests.runAction` Bitbucket/Azure
   actions and GitHub revert; `preview.list` desktop-host surfaces
   (needs a desktop browser host).
2. Issues workspace listing: project→tracker bindings
   (`issueTrackers.connect`/`bindProject` over stored credentials) so
   `issues.list` reads bound scopes instead of answering empty.
3. Appearance completion: ThemeLibrary built-in theme cards plus
   custom theme files, ThreadDetailsItemsRow and SidebarRowLayoutRow.

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-10, Settings Threads batch)

Current exact status-column counts: **132 Exercised / 353 Partial / 27
Pending / 0 Unverified** (counted from the status column after this
batch's edits). `cargo test` is green (388 unit passed + 2 ignored,
120 HTTP, 3 i18n; mobile 54 unit + 12 behavior) and `cargo build`
succeeds; the worktree is clean at the commit that records this
handoff. One heavy WS test (`ws_sweep_setup_layout_preview_stacked_action_and_streams`)
failed once under parallel load in the full run and passes alone and
on the full-suite rerun (120 HTTP green) — the documented pre-existing
flake. No provider cap was hit.

Just finished (batch 2, Settings → Threads): `_chat.settings.threads.tsx`
moves Partial → Exercised. The page gained an environment scope row
(single `local` environment; unknown scopes answer a notice with no
forms, as on Projects), the New projects ghq clone-layout toggle, the
New threads defaults (default + fallback model selections validated
against the provider catalog, default permissions
Supervised/Auto-accept/Auto/Full access, workspace
Current checkout/New worktree), a Snooze presets editor (validated
list, add/remove, 8-preset cap), Usage limits toggles (auto-resume,
snooze-limited), Auto-settle on merge, and the Text generation section
(model selection with options kept only when instance+model are
unchanged, thread-title instructions, response streaming) — each an
operator-gated form over `patch_server_settings`, with upstream copy.
Exercised by `threads_general_settings_persist_validate_and_scope`
(all sections render, scope refusal, every section persists +
validates, snooze add/remove/cap) alongside the pre-existing
`threads_defaults_persist_and_drive_folder_browse`, and side-by-side
scratch Chromium at 1440×1000 against upstream 3773 Settings → Threads
(same sections and copy; inline forms stand in for upstream's
pickers/switches/steppers,
`/home/t3code/workbench-threadsbatch-verification/{workbench,upstream}-settings-threads.png`).
Stated simplifications are in the row (single-environment scope;
text-generation selection stored, no drivers run; auto-settle 0 = off).

Mid-flight: none.

Next three batches:
1. Settings screens completion: Appearance remainder (contrast,
   HTML-preview width, effort display, math rendering, panel animation,
   environment identification, typography font sizes/families) as
   validated cookie preferences applied in both shells.
2. Forge/PR residuals continued: `pullRequests.runAction` Bitbucket/Azure
   actions and GitHub revert; `preview.list` desktop-host surfaces
   (needs a desktop browser host).
3. Issues workspace listing: project→tracker bindings
   (`issueTrackers.connect`/`bindProject` over stored credentials) so
   `issues.list` reads bound scopes instead of answering empty.

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-10, Issues WS batch)

Current exact status-column counts: **131 Exercised / 354 Partial / 27
Pending / 0 Unverified** (counted from the status column after this
batch's edits). `cargo test` is green (388 unit passed + 2 ignored,
119 HTTP, 3 i18n; mobile 54 unit + 12 behavior) and `cargo build`
succeeds; the worktree is clean at the commit that records this
handoff. No provider cap was hit.

Just finished (batch 1, Issues WS): `issues.detail`, `issues.comments`,
`issues.candidates`, `issues.create`, `issues.comment`, `issues.update`,
`issues.setState` and `issues.react` now move Partial → Exercised, and
`issues.templates` was implemented for real (it previously returned an
empty success for every tracker). Linear templates port upstream
`toTemplate`: the `T3Team` scope query now also reads `templates`,
body-shaped issue templates resolve label/assignee ids in-scope,
form/rich templates become external `linear.app/team/<KEY>/new?template=…`
links, non-issue types are skipped, and `templateData` is read as a
JSON string or an object (`linear_templates` in `src/issue_tracker.rs`).
Jira templates answer upstream's unsupported defect ("This tracker does
not support issue templates."; upstream Jira `capabilities.templates`
is false). Exercised by the new `linear_templates_map_body_external_and_skip_non_issue`
unit test, the new `tests/http.rs issues_ws_methods_run_over_loopback_linear_and_jira_stubs`
(real websocket → loopback Linear GraphQL + Jira REST stubs: detail,
comment pages both ways, templates incl. the Jira refusal, candidates,
create/comment/update/setState/react with the writes recorded at the
stubs), and a scratch-binary smoke (health, tracker catalogue, `/issues`
panel at 1440×1000, `/home/t3code/workbench-issuesbatch-verification/workbench-issues.png`;
upstream at 3773 in the same Chromium shows its Issues empty state,
"No trackers to read", `upstream-issues.png` there). One pre-existing
assertion in `websocket_rpc_probe_projection_subscribe_and_launch` that
pinned the old empty templates stub now expects the Failure an
unconfigured Linear correctly returns. Still Partial as stated in their
rows: `issues.list` (no project→tracker bindings modelled),
`issueTrackers.connect`/`bindProject` (env credentials only), and live
Linear/Jira verification needs owner credentials.

Mid-flight: none.

Next three batches:
1. Settings screens completion: Appearance remainder (contrast,
   HTML-preview width, effort display, math rendering, panel animation,
   environment identification, typography font sizes/families) as
   validated cookie preferences applied in both shells.
2. Settings → Threads completion: ghq clone layout, snooze presets,
   auto-resume/snooze-limited toggles, auto-settle-on-merge, response
   streaming, thread-title instructions, text-generation selection form,
   and the general project defaults (default model/env/auto-pull).
3. Forge/PR residuals continued: `pullRequests.runAction` Bitbucket/Azure
   actions and GitHub revert; `preview.list` desktop-host surfaces
   (needs a desktop browser host).

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-10, PR reportState + Settings Projects batches)

Current exact status-column counts: **122 Exercised / 363 Partial / 27
Pending / 0 Unverified**. `cargo test` is green (387 unit + 118 HTTP,
mobile 54 unit + 12 behavior;
pre-existing parallel-load flakes in the heavy WS/Chromium tests pass
serially and on rerun) and `cargo build` succeeds; the worktree is
clean at the commit that records this handoff. No provider cap was hit.

Just finished (batch 1, Forge/PR residuals): `pullRequests.reportState`
now has its upstream consumer. Reports validate the
`open|closed|merged` literal, dedupe identically for five minutes,
publish `{host, repository, number}` on every non-deduped report, and
the sync consumer re-reads the provider summary for linked threads and
stores the snapshot (upstream `snapshotFieldsOf` fields + `syncedAt`)
on their `thread_pull_requests` links — waking changed threads via
`App.updates`. The reported state itself never overlays detail/summary
reads (upstream keeps `reportedStates` separate so unverified reports
cannot outrank this environment's reads; the earlier "overlay" phrasing
in this handoff meant the consumer, and upstream source confirms it).
Links now store url/source/linkedAt/snapshot (`link_pull_request_with_url`
from the panels creation writer) and surface as `pullRequests` on thread
projections and shell rows. `pullRequests.reportState` and
`pullRequests.invalidate` are read-scope (`READ_METHODS`), matching
upstream `RpcAuthorization.ts`. Exercised by
`pull_requests_report_state_syncs_linked_snapshot_without_overriding_reads`
(read-only device report → one provider re-read → projection snapshot;
detail stays provider-fresh; dedupe and draft-change sequences; invalid
literal refused), a scratch-binary smoke (fresh data dir + seeded link,
thread page render at 1440×1000,
`/home/t3code/workbench-batch1-verification/workbench-thread.png`;
upstream at 3773 shows its pair screen in a fresh profile). Known
deliberate deviation: sync-sweep stack sibling-linking is not modelled
(link `stack` stays null).

Just finished in the Settings Projects batch: the page gained an
environment scope row (this server's single `local` environment;
unknown scopes answer an honest notice with no rows), a per-project
checkouts list (managed task-folder roots plus distinct thread
worktree cwds), an icon picker (monogram/emoji/lucide + 18 colors,
validated by the same core as `projects.mutate`, prefilled from the
stored icon, cleared by the empty kind), and project-actions UI
(add/remove scripts over `validate_scripts_json` with slug ids).
Exercised by `settings_projects_icon_actions_checkouts_and_environment_scope`
and a scratch-binary Chromium run at 1440×1000
(`/home/t3code/workbench-batch2-verification/workbench-settings-projects.png`).
The row stays Partial: checkout grouping-rule/remove controls, the
script editor/import dialog and the favicon picker dialog remain.

Also closed in this batch: `vcs.refreshStatus` resolves the current
branch's PR through the forge listing, reports
`sourceControlProvider`, and carries a `refsDigest` (sha256 of the
refs snapshot, 32 hex chars) on full and `omitResult` replies.
Exercised by `vcs_refresh_status_resolves_branch_pr_provider_and_refs_digest`.
The `subscribeVcsStatus` stream remote half still reports `pr: null`.

Just finished in the activity batch: `pullRequests.activity` step 2
landed — review threads with comments, grouped reactions,
editedAt/reviewUrl/canEdit and requested reviewers from one GraphQL
read (`forge::pr_review_threads`), merged into the step-1
`gh pr view` comments/commits with upstream's failed-read fallback
(empty threads, truncated). Exercised by the extended
`pull_requests_refresh_linked_activity_and_thread_comments_with_fixture_gh`
and a scratch-binary smoke (health/thread 200s). The row is Exercised
on the GitHub path; other REST forges still gate at identity.

Just finished in the list batch: `pullRequests.list` is state-aware
on GitHub (open/closed/merged/all), resolves the viewer per host,
applies authored/reviewing involvement and the full
`matchesRowFilters` port, completes entries
(labels/viewerReviewRequested/reviewDecision/checksState/observedAt),
and pages with `nextCursors`. Exercised by
`pull_requests_list_state_involvement_filters_and_cursors_with_fixture_gh`
(fixture `gh`: every state, both involvements, every filter kind,
cursor paging, invalid-literal defects). REST drivers still list
open rows only and viewer resolution is GitHub-only.

Just finished in the filterOptions/fallback batch:
`pullRequests.filterOptions` is kind-dispatched like upstream with
real references (listed PRs + GitHub issues, sigil handling,
title/number query, recency rank), and the latest-reviews
reviewDecision fallback (`toReviewDecisionWithReviews`) is ported
for summary and list reads with legacy-field retries for older
`gh`. Exercised by
`pull_requests_filter_options_references_and_review_fallback_with_fixture_gh`,
the `review_decision_fallback_matches_upstream_precedence` unit
test, and a scratch-binary smoke. Note: the heavy WS/Chromium/PTY
integration tests flake intermittently under parallel load on this
box (pre-existing; each passes serially/alone).

Just finished in the GitLab/summary batch: GitLab detail, checks and
summary now read one REST MR detail (`extra_forges::mr_detail`: diff
stats, changedFiles, reviewers, head-pipeline check, merged state and
`user.can_merge`) with upstream GitLab capabilities and the
`gitLabViewerPermissions` port; GitHub summary gained stack
membership (github.com only, via `pr_stack`) and auto-merge fields.
Exercised by `gitlab_detail_checks_and_summary_over_websocket_with_loopback_fixture`
and the extended summary assertions in the filterOptions fixture
test, plus a scratch-binary smoke. `pullRequests.summary` moves to
Exercised with single-host simplifications stated in its row.

Mid-flight: none.

Just finished in the Forgejo batch: Forgejo detail/checks/summary/
preview read the REST PR + repo + viewer + combined-status endpoints
(`extra_forges::forgejo_detail`, statuses deduped by context keeping
the latest row) with upstream Forgejo capabilities and the
`permissions(repo, pr, viewer)` port; GitLab/Forgejo `listStats`
landed on the same detail reads. Exercised by
`forgejo_detail_checks_and_summary_over_websocket_with_loopback_fixture`
and extended GitLab preview/listStats assertions, plus a
scratch-binary smoke. `pullRequests.preview` moves to Exercised.

Just finished in the actions batch: `pullRequests.runAction` gained
GitHub (merge with method + expected-head pin, ready/draft/close/
reopen, auto-merge enable/disable, update-branch, delete-branch;
revert/approve-workflows refuse honestly) and GitLab/Forgejo REST
actions, plus `replyWithSummary`; `pullRequests.update`/`comment`
now resolve any-state refs (repository-less payloads keep the
listed-row fallback the Cursor Origin fixture relies on) and work
on GitHub/GitLab/Forgejo. Exercised by
`pull_requests_run_action_update_and_comment_with_fixture_gh` and
recorded loopback writes in the GitLab/Forgejo tests, plus a
scratch-binary smoke. Update/comment move to Exercised;
runAction stays Partial (Bitbucket/Azure, revert, stack actions).

Just finished in the Bitbucket/Azure batch: Bitbucket detail/checks/
summary/preview/listStats read REST diffstat + combined statuses;
Azure detail/summary/preview read the PR row (counts zero — no
additions API; policy-evaluation checks not ported); both loopback-
testable via new `WORKBENCH_BITBUCKET_API_BASE_URL` /
`WORKBENCH_AZURE_DEVOPS_BASE_URL` detect overrides.
`sourceControl.starred`/`sourceControl.star` move to Exercised on
the fixture happy paths. Exercised by the three new loopback/fixture
tests plus a scratch-binary smoke.

Just finished in the history-adjacent batch: `scheduledTasks`
fixed_time schedules (UTC wall-clock occurrence + weekday filters,
store recurrence on dispatch), `subscribeVcsStatus` remote PR +
refsRevision in the stream, and mobile Usage reading recorded
per-provider token totals via `server.getUsageSummary`. Exercised by
`scheduled_task_fixed_time_upsert_computes_next_run`, the two new
store fixed-time unit tests,
`subscribe_vcs_status_streams_remote_pr_and_refs_revision`, mobile
`usage_summary_folds_buckets_per_provider` +
`fetch_usage_summary_posts_window_and_folds_totals`, and a
scratch-binary smoke. `subscribeVcsStatus` moves to Exercised.

Just finished in the diagnostics batch: Settings → Diagnostics now
renders retained resource history (buckets + top processes from the
1s telemetry ring, the same builder as the history RPCs) and real
trace aggregates (top spans/common failures from the NDJSON trace
files) instead of static empty notices. Exercised by
`diagnostics_page_shows_retained_history_and_traces` and a
scratch-binary Chromium screenshot
(`/home/t3code/workbench-batch11-verification/workbench-diagnostics.png`).
The diagnostics row moves to Exercised (desktop counters remain
honestly "Unavailable" — no native sidecar).

Just finished in the appearance/about batch: Appearance gained
working Chat width + Glass opacity controls (validated cookies
applied as CSS custom properties in both shells via
`web::APPEARANCE_SCRIPT`), and About gained Welcome + Legal
(privacy/licenses) rows. Exercised by
`appearance_width_and_glass_preferences_persist_and_about_rows_render`
and a scratch Chromium screenshot
(`/home/t3code/workbench-batch12-verification/workbench-appearance.png`).
About moves to Exercised; Appearance stays Partial (theme files,
contrast, effort/math/animation controls absent).

Just finished in the thread-defaults batch: Settings → Threads
gained the defaults form (Add project base directory consumed by
`filesystem.browse`, auto-settle idle days + keep-PR consumed by a
scheduler sweep), and §8 scheduled-tasks CRUD moves to Exercised on
the accumulated interval/fixed_time/once/webhook + destination-thread
evidence. Exercised by `threads_defaults_persist_and_drive_folder_browse`,
`auto_settle_sweeps_idle_threads_and_keeps_linked_prs`, and a
scratch Chromium screenshot
(`/home/t3code/workbench-batch13-verification/workbench-settings-threads.png`).

Just finished in the local-integrations batch: `shell.openInEditor`
launch styles exercised end to end with stub editor binaries, and
`preview.stopLocalServer` ported to upstream process-group
semantics (shared-group refusal, group SIGTERM/grace/SIGKILL).
Exercised by `open_in_editor_launches_stub_editors_with_upstream_argv`
and `preview_stop_local_server_signals_the_whole_process_group`
(plus the pre-existing direct-listener stop test). Both rows move
to Exercised.

Just finished in the agent-MCP batch: `tools.agentMcpServers` now
discovers servers from Claude/Codex/Grok/Kiro/Antigravity/fx config
files (read-only port of upstream `AgentMcpServers.ts`: merge by
saved identity, secrets blanked to `valuesToEnter`, references
preserved, sse unsupported, dropped keys named). Exercised by the
two `agent_mcp` parser unit tests and
`tools_agent_mcp_servers_discovers_and_merges_agent_configs` over a
real websocket against fixture HOME configs, plus a scratch-binary
smoke. The row moves to Exercised.

Just finished in the Pi/skills batch: Pi session scan + import
(active-branch message walk, header session id, latest
`session_info` title, env-overridable sessions directory) and
`tools.list` skill discovery from provider skills dirs.
Exercised by the extended scan unit test,
`pi_session_messages_follow_active_branch_and_latest_title`,
`discovers_skills_from_provider_dirs_merging_providers`, and a
scratch-binary smoke. `tools.list` moves to Exercised; scan/import
stay Partial on their stated bounds.

Just finished in the preview-events batch: the full desktop-tab
lifecycle (opened → reported navigated → resized → reported failed
→ closed) is exercised over one `subscribePreviewEvents`
subscription, flipping `preview.reportStatus` and
`subscribePreviewEvents` to Exercised. `preview.list` stays Partial
(no desktop browser host / automation ownership beyond the registry).

Just finished in the maintenance batch: Settings → Maintenance now
runs cleanup (with the stored report rendered), persists retention
controls, and reclaims database space — all operator-gated forms
over the existing WS/store backends. Exercised by
`maintenance_retention_cleanup_and_reclaim` and a scratch Chromium
screenshot
(`/home/t3code/workbench-batch18-verification/workbench-maintenance.png`).
The maintenance row moves to Exercised.

Just finished in the worktrees batch: the `worktreesDirectory`
setting gained a form on Settings → Worktrees and a startup
consumer (`main::resolve_worktrees_dir`: configured absolute/`~`/
relative-under-data-dir, blank = default). Exercised by
`worktrees_directory_setting_persists_without_retention_clearing_it`,
the `resolve_worktrees_dir` unit test, and a scratch Chromium
screenshot (`/home/t3code/workbench-batch19-verification/workbench-worktrees.png`).
The worktrees row moves to Exercised.

Just finished in the discovery batch: `server.discoverSourceControl`
probes versions (git/gh) and per-provider auth (gh auth status +
REST `/user` token probes for GitLab/Forgejo/Bitbucket/Azure), and
lists jj (implemented:false) and GitCafe entries; the Settings →
Source control page renders the probed auth/version. Exercised by
`discover_source_control_probes_versions_and_auth` and a
scratch-binary curl check. The discovery row moves to Exercised.

Just finished in the sparse-settings batch: `server.updateSettings`
gained the sparse wire reply (canonical defaults digest gating,
default-stripped encoding incl. legacy-override derivation), and
`server.getSettings` moves to Exercised on the accumulated defaults
+ consumer evidence. Exercised by
`update_settings_sparse_reply_gated_by_defaults_digest` (digest
computed in-test from fresh defaults; mismatch falls back to full)
and a scratch-binary smoke.

Just finished in the Labs/Connections batch: `/settings/labs` gained
Boring sidebar (cookie-gated project-folder grouping in `web::sidebar`),
Guest links and MCP gateway toggles, and workflow skipped-runs
retention; `/settings/connections` gained an Authorized clients section
listing device sessions with admin revoke. The Labs row moves to
Exercised. Exercised by
`labs_toggles_bounding_sidebar_and_skipped_runs_persist` and
`connections_page_lists_and_revokes_device_sessions`, plus a
scratch-binary curl smoke
(`/home/t3code/workbench-batch22-verification/`).

Next three batches:
1. History-adjacent residuals: `preview.list` desktop-host surfaces
   (needs a desktop browser host); remaining Settings screens
   (threads scoped settings, appearance remainder).
2. Settings screens completion: appearance theme files, threads
   defaults, about/licenses depth, diagnostics history charts tied to
   the retained telemetry ring.
3. Forge/PR residuals continued: review-guide stage B still needs a
   text-generation backend (owner-input cloud key) and live forge
   verification needs owner credentials.
2. History-adjacent Partial clusters: `preview.list`/`reportStatus`
   desktop-host surfaces, `scheduledTasks` fixed_time schedules,
   mobile Usage reading `server.getUsageSummary`, `subscribeVcsStatus`
   remote PR/refsRevision.
3. Settings screens completion: appearance theme files, threads
   defaults, about/licenses depth, diagnostics history charts tied to
   the retained telemetry ring.

The `Needs owner input` table below remains the single ask list.

## Handoff (2026-12-10, project-model + terminal batches)

Current exact status-column counts: **96 Exercised / 389 Partial / 27
Pending / 0 Unverified**. `cargo test` is green (379 unit + 92 HTTP,
mobile/desktop suites included) and `cargo build` succeeds; the worktree is
clean at the commit that records this handoff. No provider cap was hit and
no new externally blocked dependency surfaced.

Finished in the previous sweep (all with named checks in the rows): VCS
`listRefs`/`switchRef`/`init`/`pull`/`createRef`/`createWorktree`; review
diff preview/file contents; project list/read/write/search/ignored-files,
scratch/new/from-thread creation, forced project deletion and the
`/api/projects` snapshot/mutate HTTP routes; `server.getConfig`,
`server.getDatabaseStorage`/reclaim, OAuth discovery/Connect
unlink+preferences, `checkOtlpEndpoint`, npm release lookup; linked/new
thread routes, queue ordering and delegation defaults; scheduled-task
metadata; terminal close/history and clear signalling; local-server stop
escalation and no-op profile clearing; workspace listing/scan/move; Pi,
Kiro, Muse and fx stub adapters; issue-tracker catalogue. The transport-wide
Die-defect error-body difference is documented in §5 and is not counted as
a per-row gap.

Mid-flight: none. The last change (`terminal.clear` watcher signal) was
finished with a PTY unit test; the earlier WS-only test was dropped rather
than left half-applied.

Just finished in this batch: the full project
model landed — `project.create/update/delete` over WS `projects.mutate`
and `POST /api/projects/mutate` now persist every upstream field
(default model selection with legacy-provider decode, scripts with id/icon
validation, tracked folders with upstream normalization plus
track/untrack, icon union, favicon override with discovered fallback,
autoPull, default thread env mode, pinned/archived timestamps that keep
the original on repeat, real createdAt/updatedAt, soft delete with
tombstone receipts, `commandId` idempotent replay, and the
`projectSettingsOverrides` settings dual-write); the shell snapshot
serializes projects through the same helper. Multi-repo task folders
landed with them: `task_folders` records created at worktree creation
(default-selected tracked git repos, >8 excluded),
`workspace.taskFolder` lookup, `workspace.addTaskFolderRepository`, and
`workspace.listFolders` rebuilt on the merged tracked list (root itself
excluded). Settings → Projects gained a working pin/archive/auto-pull/
env-mode/default-model form. Exercised by
`projects_mutate_update_persists_all_fields_and_timestamps`,
`task_folder_add_repository_creates_multi_repo_worktrees`,
`settings_project_update_form_persists_pin_archive_model_and_env`, the
updated `workspace_list_folders_reports_whether_git_folders_have_commits`,
a scratch-binary HTTP run, and side-by-side Chromium against live
0.1.15 Settings → Projects (`/home/t3code/workbench-project-verification/`).
Known deliberate deviations: project ids are server-assigned (client
`projectId` ignored; single-environment server), and projects declaring
`t3.json` `worktreeLayout.create` keep the single-checkout layout.

Just finished in the terminal batch: terminals are now keyed by
`(threadId, terminalId)` with client-chosen ids, real pid/exit-code/
exit-signal/status/sequence/sessionGeneration/cols/rows in snapshots,
env overlays with upstream launch-context restart, split-write phase
sequencing plus binary writes and the `expectedPid` guard, sequenced
output/exited/cleared/activity/closed stream events, incremental attach
cursors with generation fallback, persisted per-terminal history files
(reloaded after restart, deleted by `deleteHistory`), and a keyed
metadata stream with real subprocess detection. Exercised by
`terminal_multiple_ids_run_isolated_shells_over_websocket` and the
`pty::tests` multi-terminal/exit-code/history/cursor tests (two
pre-existing lifecycle tests updated to upstream restart-on-cwd-change
semantics). `terminal.resize` stays Partial: the shared viewer grid is
not implemented.

Just finished in the PR-detail batch: `pullRequests.detail` on GitHub
now reads any-state counts plus body/labels/checks from `gh pr view`
and reviewers/merge-capabilities/viewer-permissions from one GraphQL
read (static upstream capabilities, permissions ported from
`gitHubViewerPermissions`); `pullRequests.checks` returns real
per-check rows; `pullRequests.diffFileContents` expands changed files
at merge-base/head with the upstream changed-file guard and
binary/UTF-8 refusals; `POST /api/pull-requests/diff` serves paged
patch pages. Exercised by
`pull_requests_detail_checks_and_diff_file_contents_with_fixture_gh`.

Just finished in the projectClone batch: tracked clones stream real
`git clone --progress` stage/percent/detail (upstream parser ported,
stall detection, global monotonic sequence, 30s done eviction),
cancel kills the git child and discards the partial checkout, retry
discards first, overlapping starts refuse, start creates the missing
project, and `sourceControl.cloneRepository` honours protocol,
redacts credentials, reports repository info, and keeps the 120s
sync budget. Exercised by
`project_clone_progress_cancel_retry_and_repository_info_with_fixture_git`
(slow fixture git: progress → cancel-kill/discard → retry-done,
failure retention, repository info) and the existing bare-remote sweep.

Just finished in the preview batch: persisted browser profiles landed
— one Chromium process per persistent profile with a target per tab,
profile dirs under `<data-dir>/server-browser/profiles/<id>`, reported
catalog validated/unioned/persisted to `reported-profiles.json` and
reloaded at startup, open-time resolution by id or case-insensitive
name, `clearProfile` closes tabs and deletes the profile directory,
the upstream preset-id catalog (17+8) is validated, fill follows the
latest viewer size, and zoom rides DSF at 2× per step with layout at
setting size. Exercised against real Chromium by
`preview_profiles_persist_and_adjust_clears_cookies_with_real_chromium`
(set cookie → shared-tab cookie → persistence across browser restart →
live zoom adjust → live cookie clear + hard reload → clearProfile
deletes the dir). `preview.list`/`reportStatus` stay Partial: there is
no desktop browser host to own desktop-runtime surfaces.

Just finished in the shared-grid batch: terminal viewers are keyed by
WS connection, the PTY grid is the per-axis minimum over attached
viewers, attached resizes update the shared grid, unattached resizes
are ignored while viewers exist, and detach re-applies the remaining
grid (`pty::tests::attached_viewers_share_the_minimum_grid`).
`terminal.resize` moves to Exercised (90/395/27).

Just finished in the telemetry-history batch: a lazily-started 1s
sampler retains process samples for an hour; both history RPCs serve
real aligned buckets and per-process summaries built from
cumulative-counter interval deltas (legacy filtered view included),
and the live telemetry stream now reports real cpuTimeMs/io/peak
counters from the ring. Exercised by
`resource_telemetry_history_retains_sampler_buckets`.

Just finished in the trace batch: every unary/stream RPC now emits an
NDJSON span (success/failure/interrupted) to
`<data-dir>/logs/server.trace.ndjson` with upstream 10 MiB ×10
rotation, and `server.getTraceDiagnostics` aggregates rotated files
with the upstream rules (top/slowest/common failures, closed-
subscription exclusion, warning/error logs, not-found/read-failed
errors). Exercised by
`trace_diagnostics_aggregates_seeded_and_live_spans`.

Just finished in the usage batch: provider turns now record
normalized token usage (Codex/Claude/OpenCode parsers emit
`AgentEvent::Usage`; the run loop persists `usage_records`), and
`server.getUsageSummary` aggregates retained records into upstream
buckets (day/hour, tz offsets, retention cutoff, model filter,
revision digest). The `/usage` panel reads the same records with the
legacy status-line fallback. Exercised by
`usage_summary_aggregates_records_and_live_provider_turns` (seeded
buckets, retention, hour resolution, filter, revision, and a live
fake-codex turn recorded end to end).

Also closed: `workflows.answer` stamps `answeredBySession` (WS
connection id; device/local session label on HTTP paths), and
`issues.linkedThreads` honours the upstream `host` key (host column
captured at link time, public-host default for legacy rows).

Next three batches:

1. Retained history closure (telemetry ring, trace aggregation,
   recorded usage) — see the batch-3 plan in the handoff history.
2. Forge/PR residuals: PR `reportState` overlay on detail reads,
   non-GitHub detail/checks depth, review-guide stage B (needs the
   text-generation drivers), live-credential forge verification.
3. Retained history closure: telemetry ring buckets, trace NDJSON
   aggregation, recorded usage history; plus Settings → Projects
   multi-environment scoping/icon/checkouts UI.

The `Needs owner input` table below remains the single ask list; nothing in
this sweep changed its rows.

## Handoff (2026-12-10, Partial sweep)

Worked the largest user-visible Partial rows with real UI/behaviour:
web General now has the upstream Notifications section (thread mode,
in-app toggle) and `workbench-notifications.js` delivers OS
notifications/sound/toasts from the agent-awareness inbox; the thread
composer has an inline provider/model picker; workspace files preview
PDFs/images/audio/video through a capped raw-file endpoint (and mobile
previews PNGs with a media ticket); `/search` searches file contents
with line links; `/usage` sums provider-reported token counts; the
interactive browser can copy its selection to the client; and mobile has
a thread-settings editor. Verified with headless Chromium screenshots:
notifications side-by-side General (`workbench-notification-verification/`),
media preview (`workbench-media-verification/image-preview.png`), file
search (`file-search.png`), usage (`workbench-usage.png`). General also
gained the sidebar navigation-entry and confirmation toggles, and the
settings search now filters rows as well as section names. The mobile
Settings stack gained Appearance (persisted theme), Keyboard and Client
storage screens, mobile thread settings and PNG file previews; the send
shortcut now applies to thread composers; the desktop client has a
Cmd/Ctrl+K command palette. The native clients were also run on the
existing Xvfb `:191` display with the extracted aarch64 GL/X11 libs:
desktop connected, listed the thread and rendered its composer/settings,
and mobile connected through Projects → Settings → thread → Thread
settings (screenshots `/home/t3code/workbench-notification-verification/
{desktop-native,mobile-native,mobile-native-settings,mobile-native-thread,
mobile-native-thread-settings}.png`). Final state: `cargo test` green
374 unit + 49 HTTP, mobile 52 unit + 10 behavior, desktop 9. The `Needs
owner input` table below is the one ask list for externally blocked
work.

## Needs owner input

One ask per externally blocked item. These rows stay Pending/Partial until the input exists; nothing here is faked.

| Needs | Unblocks |
|---|---|
| A T3 Code account with permission to approve a new device in Clerk, plus a T3 Connect relay allocation/endpoint and its credentials (or a test relay URL + mint key). | Hosted account link, `connect.*` enrollment/reachability, remote access through the relay, hosted push fan-out, and the mobile Connect onboarding screens. |
| An Apple Developer program team, APNs auth key (`.p8`), bundle IDs + provisioning profiles, and a macOS host with Xcode. | Real iOS builds, simulator device hosts, APNs delivery, ActivityKit Live Activities, and `Simlock`. |
| A Firebase project with `google-services.json` or a service-account key. | Real Android FCM push and the native ongoing-notification module. |
| A Node.js/pnpm toolchain plus macOS and Windows code-signing/notarization certificates (and a Windows build host). | Electron shell packaging, installers, auto-update channels/staging, and macOS/Windows-specific desktop IPC behaviour. |
| Live credentials for the external services we currently fixture-test: GitHub (`gh auth`), GitLab/Forgejo/Bitbucket/Azure tokens, Cursor Origin CLI auth, a TanStack Source private-beta token, Jira, and Linear. | Live forge/issue verification, real review/merge/create flows, and hosted repository identity. |
| An OpenRouter (or other cloud voice/LLM) API key and a permitted model. | Cloud voice transcription/read-aloud and real text-generation drivers (thread titles, summaries, commit/PR/branch/review-guide text). |
| A GNOME Shell session (not just Xvfb) with permission to load the extension. | `gnome-extension/` capture service parity. |
| A Windows or WSL2 host reachable from this box. | `ipc/methods/wsl.ts` environment onboarding and WSL-backed projects. |
| A desktop OS session that can grant Screen Recording and Accessibility permissions (or an owner-run desktop). | SnapShots capture/annotation setup and permission flow. |
| An MDM/managed-policy profile (or a sample managed settings document) and its trust key. | Managed policy/managed settings parity and policy-refusal testing. |
| Provider account logins/API keys for the ACP/CLI providers used by the desktop auth and install flows. | Live desktop provider sign-in/install flows and provider-specific auth-state parity. |
| A browser profile export (Chrome/Arc/Edge) that may be imported. | `preview/BrowserImport` profile-import parity. |
| An upload endpoint and credentials for agent feedback/diagnostics. | External feedback submission and diagnostics-upload parity. |
| Provider usage/account API credentials (OpenAI/Anthropic/OpenRouter organization keys). | Usage-limit sources, pooled-account views and reset-credit parity. |
| A publishing target/domain and release credentials for the marketing/docs sites and signed update artifacts. | Marketing/docs site parity and end-to-end update install verification. |

## Handoff (2026-12-09, workflow engine merge)

Recovered the unmerged durable workflow engine branch
(`t3/real-workflow-execution`, commits 47e6244 + 7178447) that a prior
session produced just before the credit stop, and merged it over the
current tree. It adds `src/wf_engine.rs` (journaled runs, interpreter
for step/agent/ask/wait/sleep/within/invoke, questions, triggers,
pools, hooks, resume/cancel) and `src/wf_js.rs` (the workflow script
host), the `workbench workflow` CLI, `/api/v1/workflows/*` run JSON,
`/workflows` run pages/forms, and the full WS run method set. Only three
conflicts: kept the DPoP replay table beside the workflow tables, kept
the newer mobile/i18n rows, and updated the old no-engine test
(`workflows.answer` on an unopened wait is now the engine's upstream
silent no-op while `workflows.get` still fails for a missing run).
The recovered agent-awareness branch is merged on top as well (next
handoff). Final merged state: `cargo test` green: 374 unit + 43 HTTP
(4 workflow-engine tests, 2 agent-awareness tests), mobile 51 unit + 9
behavior, desktop 8.

## Handoff (2026-12-09, agent-awareness batch)

Local-first agent-awareness notifications landed (server `11d7d71`, mobile
`4dc4c32`): persisted opt-in device registration and delivery driven by real
approval/completion events, per-device/global webhook or local-inbox
channels, and a mobile Notifications consumer. Explicitly **not** done:
native FCM/APNs provisioning, iOS ActivityKit, T3 Connect relay enrollment,
and any physical-device delivery — see the §3 agent-awareness row. Verified
with loopback fixtures only (server unit + approval + HTTP incl. a real
binary run against a fake provider CLI). After merging with the newer
tree the mobile suite is 51 unit + 9 behavior. The desktop client now
also polls the same inbox and shows a Notifications window with unread
count and thread links (compile/test-verified only). The web General
page now has the upstream Notifications section (thread mode +
in-app toggle) and `workbench-notifications.js` delivers OS
notifications/sound/toasts from the inbox; compared side-by-side with
the real 0.1.15 General screen at 1440×1000
(`/home/t3code/workbench-notification-verification/`).

## Handoff (2026-12-09, i18n application session)

Extended §10 i18n from the workspace/settings shell into the rest of the
server-rendered surface: panels (files/search/schedules/git/run-diff/
terminal/forge/source-control/pull-requests/usage), issue trackers,
onboarding and guest pages now resolve the request locale through
`settings_ui::locale_for_request` + `i18n::t`. Catalogs grew from 193 to
351 keys (64 more upstream-hash adaptations + 94 `local.*` authored keys,
all 11 locales, provenance updated). Added a dependency-free deterministic
Intl stand-in (`i18n::format_datetime/date/time` and
`format_number/decimal`) and switched the transcript renderer's `locale`
timestamp mode plus schedule/usage/guest-expiry timestamps to it. Tests:
`tests/i18n.rs` (3 integration tests named in §10) + two `src/i18n.rs`
unit tests; `cargo test` green. Remaining gaps are listed in the §10 web
row (GT plural/select/tag shapes, reduced ICU scope, auth pages and
residual English settings/browser/provider copy).

## Handoff (2026-12-09, continuation)

Latest (2026-12-09, DeepSeek v4.1 Flash on OpenCode Go): finished the
interrupted WIP checkpoint (3798362) — Android device host/streaming,
TanStack Source, settings shell and i18n all build and test green.
Added `src/dpop.rs` to `lib.rs` and wired RFC 9449 proofs end to end:
proof-bound token issuance in `POST /oauth/token`, Bearer refusal for
bound tokens, matching-key renewal, persisted `jti` replay marks, and
`dpop-access-token` in the auth descriptor/session (`Store` gained a
`dpop_replays` table and `device_sessions.proof_key_thumbprint`, with
migrations). RPC WebSocket tickets for proof-bound sessions now require
a fresh single-use `?dpop=` proof on upgrade (media tickets stay
unbound, as upstream). Fixed a real parallel-test flake: forge PR
listing now returns a per-project error for a directory with no git
remote instead of letting a concurrently-installed fake `gh` invent
rows. `cargo test` green (unit + 36 http), mobile 47+8 and
`--features desktop` 8 green. Mobile now has a Devices screen that
lists host devices/sessions, opens a thread session, streams PNG
frames (decoded to an egui texture), and sends tap/Home/Back/Recents/
text through `device.action`. The environment descriptor now carries
protocol version 2 and an upstream-named capability map reflecting only
what this host really serves. Added the web command palette
(Cmd/Ctrl+K, searchable links + fixed actions, Cmd/Ctrl+N) to both
server-rendered shells. The workflow engine and local-first agent
awareness arrived later via recovered branches (see the top handoffs).
Next Pending subsystems remain hosted Connect/Clerk, interactive
browser/device depth, Cursor Origin/TanStack follow-through, and
Electron packaging; push notifications have a local delivery path but
no APNs/FCM/relay provisioning.

Interactive Browser now runs as a thread surface with isolated Chromium tabs,
navigation, streamed input, and resize/close. Verified on a scratch host against
a development server started in the thread PTY, and compared the launcher to
the paired 0.1.15 reference. Screenshots are in
`/home/t3code/workbench-browser-verification`. See §5c and §9 for remaining
browser gaps and §4 for media-ticket verification.

## Earlier handoff (2026-12-09, Muse Ember session)

Update (2026-12-09, i18n session, Muse Ember as implementation
sub-agent): §10 i18n implemented for web, desktop and mobile against
upstream T3 Code 0.1.15 catalogs/settings — shared negotiation in
`src/i18n.rs` (same 11 supported locales), 193-key catalogs adapted
from upstream MIT GT files (`assets/i18n/`, notice + provenance
included), General-page Language picker with `workbench_language`
cookie + WS server-settings persistence, desktop/mobile pickers with
device-local persistence mirrored over WS `server.updateSettings`.
Tests: main `cargo test` green (336 unit + 33 http, incl. new
`language_preference_negotiates_persists_and_localizes_web_and_ws_settings`),
mobile 43 unit + 7 behavior, desktop `--features desktop` compile/test
green (GUI unverified, no display server). Rows now 458 Partial /
38 Pending / 9 Unverified. Remaining i18n gaps (plural/select/tag GT
shapes, Intl formatting, panel/auth/onboarding/settings body copy)
are stated per-row in §10; de workspace/settings screenshots captured
2026-12-09 under `/home/t3code/wb-i18n-shots/`.

Latest session (2026-12-09, all committed, `cargo test` green: 327 unit +
32 http + mobile 33 unit/7 behavior; `--features desktop` also green
serially for the fixture-gh tests): finished the interrupted ACP
Registry WIP (bcd0a64); §5f pull-requests completed (preview/routing/
stack/breakdown/viewed/candidates, refresh+linked subscriptions,
activity, thread comments, all write mutations, review-guide stage A);
§5g/§5c/§5h/§5a sweep (worktree setup, stacked actions, layout-command
approvals, preview/device/telemetry streams, searchThreadStream,
workflow scripts); signed asset URLs + attachment uploads + persisted
chat images; settings batch 1+2 (scheduled tasks, projects, source
control, worktrees, connections, keybindings, general/chat/diffs
wired preferences, tools/browser/secrets/devices/licenses);
mobile archived/usage/workflows/settings + per-thread
diff/files/terminal/PRs + diagnostics; guest shares;
OAuth token exchange + honest Connect surface; voice honest surface;
provider install/auth states + feedback + ACP prepare/uninstall;
peer/handoff/relay/star/clone-tracking/session-import sweep;
device service states + update refusals; local adb device host
(`src/device_host.rs`: `device.*` over adb, HTTP screenshot/MJPEG/input,
Settings → Devices live preview, fake-adb exercised — real hardware,
iOS/macOS, EAS and Simlock remain gaps in §5c/§9); Antigravity ACP flavor;
desktop menu bar/fullscreen/title badge (compile-verified only);
GitCafe forge driver; env-lock test serialization fix. PARITY now
456 Partial / 40 Pending / 9 Unverified rows; remaining Pending are
mostly whole subsystems with no local analogue (hosted Connect/Clerk,
interactive browser/device streams, Cursor Origin + TanStack Source
forges, i18n application, desktop Electron IPC/packaging, workflow
engine, push notifications) — each row names its specific gap.
Notes: this toolchain's `cargo fmt` reformats the whole tree (HEAD is
not fmt-clean — do not run it tree-wide); remaining clippy warnings
are pre-existing in untouched files.

Workflow engine session (2026-12-09, committed): real workflow execution
landed. Bodies run on a Rust JS/TS-subset interpreter (`src/wf_js.rs`:
erasable-TS parser, generator driving, Effect/Option/Schema/Duration/
Schedule shims); the engine (`src/wf_engine.rs`) journals every named
primitive in SQLite (`workflow_runs/steps/journal/waits/mail/kv/pools/
hooks/trigger_state/references`), so runs survive restarts by replay.
`step`/`step.try`, `agent`/`agent.try` (real threads, idempotent starts,
typed-output corrections), `ask` (durable questions + stamps), `wait`
(run/channel mail with 7-day buffering), `sleep`, `invoke`, `within` +
workflow `concurrency` pools, `title`/`tags`/`subject`, `stop`/`skip`,
`onEnd` (retried cleanup), pause with `resumeAfter` rests, cancel/resume,
interval + daily + webhook + issues/PR-opened triggers, skipped-run
pruning, and the `workbench workflow` CLI all work over the existing WS
methods, `/api/v1/workflows/*` JSON, and the `/workflows` web workspace.
Graceful shutdown abandons drives without journaling `cancelled`, so a
restarted server resumes waiting runs (smoke-verified against the built
binary). Remaining gaps are named per-row in §5e/§8 (notably: `Effect.all`
is sequential, `fetch`/regex matching/classes unsupported, agent typed
results are parsed from replies instead of a `t3_submit_output` tool,
`store.transaction` is not atomic, changed-delta subscribe frames are
still full snapshots). No display server exists in this
environment, so native desktop/mobile GUI was compile/test-verified
only this session (recorded per-row).

Just finished earlier (all committed, `cargo test` green at 332 tests):
visual parity pass (tokens/layout/footer/inspector/auth cards/mobile sheet,
screenshots at 1440px/390px/dark vs live T3 pair screen + upstream source);
wired unwired modules (settings_ui, attachments, cursor — cursor parser
session bug fixed); forge kind strings aligned to upstream; `/pull-requests`
and `/usage` pages; upstream HTTP surface (environment descriptor
**Exercised**, auth session, orchestration shell/thread/transcript/bounded/
history); full `/ws` Effect-RPC JSON transport (426 protocol gate, tickets,
Ping/Interrupt) with methods: probe, getConfig/subscribeServerConfig,
getSettings/updateSettings (persistent sparse store + defaults), storage
diagnostics/cleanup/reclaim, lifecycle stream, keybindings store, npm
release, triage, OTLP probe, diagnostics empties, refreshProviders,
tools.list/agentMcpServers, projects CRUD/search/mutate/createNew/ensureScratch/
createFromThread, filesystem browse/metadata, workspace folders, VCS
status/refs/pull/create/switch/init/worktrees, branch commits, review diffs,
terminals (open/attach/observe/write/resize/clear/close/metadata stream),
orchestration projection/subscribeShell/subscribeThread/launchThread/
dispatchCommand subset/titles/family/search/turnItem/forceStop/turnDiffs/
nativeChildWork/commandOutput, scheduledTasks CRUD + webhook ingress/
deliveries/rotate, issues.* over tracker drivers, pullRequests
list/filterOptions/detail/checks + gh write actions, sourceControl
lookup/clone/publish, discoverSourceControl, openInEditor, agentSessions.scan,
workflow definitions CRUD (`getDefinition`/`saveDefinition`/`deleteDefinition`
over persisted files in the data dir's `workflows` folder, statically checked
with upstream-shaped problems) + `subscribe`/`counts` summaries gated by
`workflowsEnabled` (engine added 2026-12-09: the same files now execute,
see the engine note at the top and §5e). Auth: browser-session, websocket tickets
(rpc/media, single-use), pairing-token mint + revokes, OAuth discovery docs,
and a lite OAuth AS (register/authorize/approval/decision/token/revoke,
PKCE, approval page) — token↔device-session mapping is the documented gap.

Mid-flight when handed off: nothing half-applied; tree builds and tests pass.
Known flake fixed: scheduledTasks.subscribe immediate-tick duplicate chunk.

Build with `PATH=/tmp/workbench-toolchain:/home/t3code/.cargo/bin:/usr/local/bin:/usr/bin:/bin`
and `CARGO_INCREMENTAL=0`. Use the project `target/` for builds from the main
checkout. Set `CARGO_TARGET_DIR=/home/t3code/cargo-target` when building inside a
git worktree. Check `df -h /` before a large build and keep at least 3 GB free.
Clear Cargo incremental data and task scratch files first. After integrating
and verifying a worktree batch, clean any checkout-local Cargo artifacts and
remove the worktree. Docker images and containers belong to the host services.

Next three batches I would have run, in order:
1. §5f PR write depth + §5g subscriptions: pullRequests
   summary/routing/stack/linkedThreads/preview/activity/reviewGuide/
   threadComments/filesViewed/changeBreakdown/submitReview/reply/resolution/
   reaction/invalidate/reportState/subscribeRefreshes/reviewerCandidates/
   labelCandidates; subscribePreviewEvents/HtmlPreviewTheme/
   DiscoveredLocalServers/DeviceState/ResourceTelemetry/worktreeSetup.
   Most need forge-driver extensions first (forge.rs currently
   list/create/comment/edit-labels/reviewers only).
2. §5b provider auth/install + mcpApps + §5e peerLinks/handoff/cloud/
   guest/secrets/feedback and §5c interactive preview/device: mostly
   honest-defect territory until those subsystems exist; start with
   provider.install (doctor-adjacent detection exists in `src/provider.rs`)
   and mcpGateway signIn status shapes, keep defects explicit.
3. §1/§2/§3 surfaces: welcome/onboarding page, draft-thread route alias,
   desktop Electron behaviours (IPC methods in PARITY §2), mobile screens
   beyond the four in `mobile/` (issues/PRs/files/diffs/settings stacks).
   Plus §10 i18n scaffolding (upstream locale JSONs under
   `apps/web/src/i18n/translations/`) if a whole session can be spared.

---

One row per upstream screen, endpoint, provider/source-control/issue adapter, and
behaviour. The spec is upstream T3 Code at commit
`2d4fe89052d351bc99153ba25b3adf5bd1ad082e` (reference checkout
`/home/t3code/upstream-t3code`, shallow clone fetched 2026-12-12 and
verified at that HEAD; a pre-existing checkout at
`/tmp/t3-rust-upstream-reference` is at the same commit). The product is **Workbench** (this repo).
Omission is not completion: if upstream has it and there is no row, the row is
missing, not done. Do not add rows for behaviour upstream does not have.

The initial inventory uses file and symbol inspection of the pinned upstream
tree and Rust checkpoint `6319fc9`. Each row must retain its evidence and
remaining gaps as implementation progresses.

## Statuses

| Status | Meaning |
|---|---|
| `Exercised` | Verified end to end against upstream behaviour with a named, dated check (test name or browser/CLI run in the Evidence column). The only complete status. |
| `Unverified` | Rust code exists, but end-to-end parity with upstream was not exercised in this audit. Cite the Rust symbol and any existing test name; upgrade only by running it. |
| `Partial` | Rust code exists but demonstrably covers only part of the upstream scope (subset, different transport, read-only, unwired file), or upstream scope is larger than the Rust implementation. State the gap in the row. |
| `Pending` | No Rust counterpart found in this repo. |

Rules for updating: keep raw upstream names (route file, HTTP path, WS method
string, package name) in the first column so `grep` against upstream finds them;
keep raw Rust symbols/routes in the second; never upgrade a status without
naming the check that exercised it; a Rust file that exists on disk but is not
declared in `src/lib.rs` (or the mobile crate root) is **not** wired — say so.

## Cross-cutting facts that shape many rows

- Upstream web is a React SPA (`apps/web`, TanStack file routes in
  `apps/web/src/routes/`); Rust web is server-rendered HTML forms
  (`src/web.rs`, `src/panels.rs`, `src/tracker_panel.rs`, `src/auth.rs`).
  Display parity is therefore Partial almost everywhere until exercised.
- Upstream server exposes Effect `HttpApi` groups
  (`packages/contracts/src/environmentHttp.ts`, mounted via
  `EnvironmentHttpApi`) plus a WebSocket RPC group at `/ws`
  (`apps/server/src/ws.ts:4741`, methods `WS_METHODS` +
  `ORCHESTRATION_V2_WS_METHODS` in `packages/contracts/src/rpc.ts` /
  `orchestrationV2.ts`). Rust exposes axum routes under `/`, `/api/v1/...`,
  form POSTs, SSE (`/api/v1/threads/{id}/events`), `/mcp`, and an Effect-RPC
  JSON transport at `/ws` (`src/server.rs` `router()`, `src/ws.rs`).
  Individual RPC coverage and protocol gaps are tracked in §5.
- Upstream desktop is Electron (`apps/desktop/src/electron/`, IPC in
  `apps/desktop/src/ipc/`); Rust desktop is an eframe app
  (`src/bin/workbench-desktop.rs`, feature `desktop`).
- Upstream mobile is React Native/Expo (`apps/mobile`, routes in
  `apps/mobile/src/Stack.tsx` + nested workspace stacks) plus
  `apps/mobile-nitro` native modules; Rust mobile is an eframe app
  (`mobile/src/app.rs`, `mobile/src/lib.rs`).
- Wiring update (2026-12-09): `src/settings_ui.rs`, `src/attachments.rs`,
  and `src/cursor.rs` are now declared in `src/lib.rs` and merged/dispatched
  (`settings_ui::routes()` in `src/server.rs` router; `attachments` in
  draft/send forms; `cursor` in `provider::run` + `provider::providers()`).
  The cursor parser session-capture bug this exposed was fixed (Session only
  from init/assistant-text/result events).

---

## 1. Web screens — `apps/web/src/routes/*.tsx`

Rust web shell: `src/web.rs` (sidebar/thread list/composer forms),
`src/panels.rs` (per-thread panels), `src/auth.rs` (login/pair/access),
`src/tracker_panel.rs` (`/issues`). `src/settings_ui.rs` covers the settings
hierarchy (wired 2026-12-09; see §1b).

| Upstream route file | Rust counterpart | Status | Evidence / gap |
|---|---|---|---|
| `_chat.tsx` (workspace layout) | `GET /` `src/server.rs:131 index`, `src/web.rs` shell | Partial | Server-rendered shell, not the React layout; no drag/split panes verified. Visual pass 2026-12-09 (Chromium 1440x900 thread/draft + 390x844 mobile + dark `workbench_theme=dark`): sidebar/search/thread rows/header/composer/inspector geometry and tokens matched to upstream `index.css`; footer fixed to icon row (Settings/Pull requests/Issues/Usage) |
| `_chat.index.tsx` | `GET /?thread={id}` / `/?project={id}` `src/web.rs` (landing draft selection in `src/server.rs` index handler; `Page.no_projects_hero`/`Page.draft_error` landing states) | Exercised | Thread list + transcript landing existed (draft for the first project). Completed 2026-12-10 by porting upstream's actual index scope (verified in `_chat.index.tsx` source — saved views live on the Issues/PR inbox pages, not here): the landing draft now starts in the most recent non-archived project by thread activity (`sortScopedProjectsForSidebar` updated_at semantics: latest non-archived thread timestamp, else project updated/created, title/id tie-breaks; explicit `?project=` still wins), a failed landing-draft start renders upstream's retry state (`Couldn’t start a new thread` / `The project is still available. Try opening the draft again.` + Try again) instead of an error page, and the empty workspace (onboarding complete, no projects) renders upstream's `NoProjectsHero` (`What should we work on?` / `Add a project, or start without one.` + Add project form + Start without a project). Exercised by `tests/http.rs index_landing_starts_draft_in_most_recent_project_and_hero_without_projects` (activity-ordered landing, explicit-project precedence, hero after onboarding cookie), unit test `index_landing_error_and_hero_render_upstream_states` (retry state incl. underlying error text, hero copy), and a scratch-binary Chromium run at 1440×1000 vs upstream 3773 (`/home/t3code/workbench-index-verification/`: workbench hero, landing draft in Zeta by newer thread activity). Stated simplifications: the landing draft renders inline at `/` for the chosen project instead of upstream's navigate-to-draft-route transition; the hero's Add project is the existing `/project` form route instead of the command palette's add-project mode; most-recent ordering uses this store's thread timestamps (millisecond values from `timestamp()`) as the activity key |
| `_chat.$environmentId.$threadId.tsx` | `GET /?thread={id}`, `GET /api/v1/threads/{id}` | Partial | No environment dimension; single-server only |
| `_chat.draft.$draftId.tsx` | `GET /new` → `GET /draft/{draft_id}`, `draft_index` (`src/server.rs`), browser storage (`assets/workbench-composer.js`) | Partial | 2026-12-09 Chromium created a draft, reloaded its prompt, toggled the inspector, switched its branch, and sent it from a project-free context. Successful submission cleared the saved draft. Attachment persistence, cross-environment drafts, and redirects from a consumed draft URL remain pending. |
| `_chat.new.tsx` | `GET /new` → generated draft URL; `GET /draft/{draft_id}` renders the composer (`src/server.rs` `new_draft`/`draft_index`, `src/web.rs` `draft_view`); `POST /thread` + `POST /api/v1/threads` | Exercised | `tests/http.rs new_thread_route_redirects_to_a_working_draft`: `/new` returns a UUID draft URL, `?project=`/`?scratch=true` survive the redirect, and the target renders the draft composer. Provider/model/permission controls live on the draft surface and are tracked by the `_chat.draft` row. |
| `_chat.issues.tsx` | `GET /issues` + detail `?kind&scope&key`, `src/tracker_panel.rs` (`Connection::configured` now resolves stored accounts like WS omits env-only credentials; create/update/state/reaction/comment form routes over the same drivers as WS `issues.*`; candidates pickers for labels/assignees on create and detail) | Exercised | Tracker browse/link existed (probe/scopes, list with cursor paging, create form, detail with body/comments/linked PRs/comment form/link-to-thread). Completed 2026-12-10: the detail surface gained upstream `IssueDetailPanel`'s edit operations as server-rendered forms — metadata (author, created/updated/closed, assignees, label chips), title+description edit gated by `capabilities.edit && viewerPermissions.edit` (with upstream `_No description provided._` fallback when not editable), whole-set labels and assignees pickers from `issues.candidates` gated by their capabilities/permissions, a Move-to-state form listing the *other* workflow states gated by `viewerPermissions.setState`, grouped reaction toggles + add-reaction selects on the issue and each comment (Linear `capabilities.reactions`), activity events under an Activity heading, and a Linked threads section with unlink forms beside the existing link form. The create form now carries the same label/assignee candidate pickers. Panel credential resolution now matches WS: first stored account (`issueTrackers.connect`), else host-env — the panel previously read env credentials only (also fixed in passing: a missing `local.internal_note` catalog entry). Exercised by `tests/http.rs issues_panel_detail_edit_surfaces_over_loopback_linear_stub` (loopback Linear stub + stored account with deliberately empty env token: detail renders metadata/edit/state/reactions/events/linked thread; edit, labels whole-set, assignees whole-set, state move, comment-reaction and comment POSTs recorded at the stub with resolved ids; create forwards label/assignee picks), unit test `tracker_panel::tests::form_pairs_collect_repeated_keys_in_order`, and a scratch-binary Chromium run at 1440×1000 vs upstream 3773 (`/home/t3code/workbench-issues2-verification/`: upstream `No trackers to read` empty state, workbench detail with metadata/reactions, list with create pickers; live edit POST recorded `Renamed bug` at the stub). Counts note: the previous batch's panel rewrite left a stale i18n assertion on the old pull-requests hint copy (invisible then because that batch's HTTP failure stopped cargo before the i18n binary ran); fixed this batch to the current inbox copy. Stated simplifications: inline forms stand in for upstream's inline editors/pickers (whole-set checkbox replacement; assignee checked-state matched by login since candidate ids and actor logins are different vocabularies); events render as their own Activity list after the comments rather than merged chronologically; templates/saved views/list sort+filter menus are not offered on this surface (list keeps search/state/cursor); assignee checked-state and candidate completeness follow the drivers' candidate reads
| `_chat.linked.$viaEnvironmentId.$linkedEnvironmentId.$linkedThreadId.tsx` | `GET /linked/{via}/{env}/{thread}` (`src/server.rs` `linked_thread_route`: resolves purely by thread id and redirects to `/?thread=<id>`; 404 when absent or not numeric) | Exercised | `tests/http.rs linked_thread_route_redirects_to_the_local_thread`: a known thread redirects to its workspace URL, while an unknown id and a non-numeric segment are 404. Cross-environment routing is not applicable to a single-environment server. |
| `_chat.pull-requests.tsx` | `GET /pull-requests` `pull_requests_panel` (`src/panels.rs`: upstream search-schema params — involvement/state/sort/q/repository/number/projectId/host/draft/review/checks/author/labels with invalid-value fallbacks — read through the WS `pullRequests.list`/`listStats`/`detail`/`checks`/`summary`/`stack` handlers; involvement groups Authored/Review requested/Others; upstream sort rankings incl. merge-readiness tiers, blocked-on-me author/reviewer tiers, recency/newest/oldest/largest/smallest; selected-PR detail section), per-thread `GET /thread/{id}/source-control` | Exercised | Global inbox grouped by thread existed (2026-12-09 Chromium run at 1440px: per-thread section, honest `gh` missing error when CLI absent). Completed 2026-12-10: the panel now reads the merged cross-project list through the exercised WS forge drivers instead of per-thread legacy reviews — state/involvement server filters plus draft/review/checks/author/labels row filters, local upstream query matching (haystack + `label:` terms) with score ranking while searching, involvement grouping with upstream labels/order, all seven upstream sorts ported (ready tiers + measured-size tiebreak, blocked-on-author/reviewer tiers, recency, created-at, diff-size with `listStats` merged before ranking for size-aware sorts, page-only stats otherwise), per-project load errors rendered as alerts, upstream empty state, and a selected-PR detail section (summary counts/branches, reviewers, body, checks with URLs, GitHub stack layers, linked threads with source-control links). Exercised by `tests/http.rs pull_requests_inbox_panel_filters_groups_sorts_and_detail_with_fixture_gh` (fixture `gh`: default ready order + groups + broken-project error, updated/newest/oldest/largest rankings, invalid-literal fallbacks, state/involvement/draft filters, `q`/`label:`/author searches, empty state, detail with checks/stack/linked thread), unit tests `pr_inbox_params_fall_back_like_upstream_search_schema` + `pr_inbox_query_matching_ports_upstream_haystack_and_label_terms`, and a scratch-binary Chromium run at 1440×1000 side-by-side with upstream 3773 (`/home/t3code/workbench-prinbox-verification/`: upstream-inbox empty state, upstream Sort/Filters menus, workbench-inbox grouped rows, workbench-detail with checks/stack/linked thread). Stated simplifications: server-rendered single column with an inline filter form and a detail section below the list instead of upstream's two-pane React page with menus, saved views, environment picker and keyboard navigation (saved views are user-kept filter sets with no server-rendered analogue here); selection is explicit `selectedProjectId`/`selectedNumber`/`selectedRepository` params rather than upstream's `selectedUrl`; pagination is a flat cursor over the grouped order (upstream pages per repository slice); diff stats are fetched per visible ref through `listStats` (upfront only for size-aware sorts) rather than upstream's batched GraphQL refresh; filter-form labels are literal English (the pre-rewrite hint catalog keys remain unused) |
| `_chat.usage.tsx` | `GET /usage` `usage_panel` (`src/panels.rs`) | Partial | Local counts screen exists (2026-12-09 Chromium run: projects/threads/messages/by-provider); no provider token/pricing/limits parity — see §9 |
| `_chat.workflows.tsx` | `GET /workflows` (`src/workflows.rs`): run feed with progress, Needs-you questions with answer forms, run detail (steps/references/children, resume/cancel forms), per-definition Run forms (key + JSON input), hook paths; definitions list/editor as before | Partial | 2026-12-09 exercised by `tests/http.rs workflow_engine_runs_steps_asks_and_persists_across_restart` (run detail page shows steps) and a scratch-binary smoke (CLI + web enabled gate). Gaps: no multi-environment selection, no editor dirty tracking, no tag/kind filters in the web UI, no keyboard navigation (J/K, number-to-answer) |
| `projects.$projectKey.tsx` | `GET /?project={id}` `src/web.rs:761` | Partial | Project filter only; no project detail/enrichment page |
| `threads.$environmentId.$threadId.tsx` | `GET /transcript/{id}` `src/server.rs:160` | Partial | Transcript page; no environment routing |
| `welcome.tsx` | `src/onboarding.rs`, `GET /welcome`, fresh workspace at `GET /` | Partial | 2026-12-09 Chromium compared desktop and narrow layouts to live T3, detected an installed CLI, rejected a missing folder, added a project, and landed in its draft. Authentication readiness, install/sign-in, session import, usage setup, and multi-environment onboarding are pending. |
| `connect.tsx`, `connect-agent.tsx`, `approve-agent.tsx` | `GET /pair`, `src/auth.rs:338 pair_page` (partial analogue) | Partial | Pairing-code redeem exists; Connect/agent-approval flows (Clerk/DPoP) absent |
| `pair.tsx` | `GET /pair` `src/auth.rs` `pair_page`/`render_pair` | Partial | Token pairing only; upstream pairing surface larger. Visual check 2026-12-09 vs real T3 pair screen at `127.0.0.1:3773` (card/header/alert/info-box match); no-token hosts now render the card with an explanation instead of raw JSON |
| `guest.tsx` | `GET /guest` (`src/guest.rs`: redeem form → session cookie → thread transcript + own proposals + submit form; ended state after 24h expiry) | Partial | Exercised 2026-12-09 by `tests/http.rs guest_share_redeem_propose_stream_and_owner_answers` (redeem → cookie → page with thread + proposals). Gaps: no guest attachments, no render/item/history/command-output/media sub-routes, no live-updating page (refresh to reload; SSE available at `/api/guest/stream`) |
| `__root.tsx` | `src/web.rs` HTML head/skip-link (`web.rs:936`) | Partial | Root shell only; no SPA providers/themes. i18n: `<html lang>` and the workspace/settings shell now render from the negotiated locale (2026-12-09, §10 web row) |

### 1a. Web workspace details

| Upstream component | Rust counterpart | Status | Evidence / gap |
|---|---|---|---|
| `Sidebar.tsx`, `__root.tsx` (workspace wordmark and document title) | `web::sidebar`, `web::render` | Exercised | 2026-12-09 headless Chromium at 1440×900 verified the T3 Code sidebar and document title against the running 0.1.15 reference at port 3773. |
| Native app branding (`apps/desktop/package.json`, `apps/mobile/app.config.ts`) | T3 Code native window titles and headings, bundled production icon, Android launcher label/icon and iOS display name | Partial | 2026-12-09 screenshots and X11 window metadata confirmed the T3 Code title in the Linux desktop and mobile harnesses. Parsed Android manifest and iOS plist validated the display metadata. Installed Android/iOS branding and packaged desktop builds remain unverified. |
| `SidebarThreadRow.tsx`, `SidebarSectionHeader` (thread metadata and shelves) | `web::sidebar_thread`, `Store::sidebar_thread_state`, `POST /thread/{id}/settle`, snooze backend (`threads.snoozed_until/snoozed_at/last_visited_at`, `Store::snooze_thread/unsnooze_thread/mark_thread_visited`), WS `thread.snooze`/`thread.unsnooze`, form routes `/thread/{id}/snooze|unsnooze`, drag order cookie `workbench_thread_order` | Exercised | 2026-12-09 Chromium scratch run checked project badges, environment labels, provider avatars, Done/Limited/Working states, and confirmed a thread moved into the collapsible Settled shelf. Limits are inferred from provider error text. Sidebar-row layout tokens (project icon/name, time/status, title, environment, terminals, subagents, pull request, issues, provider, branch) render per the saved Settings → Appearance layout (`web::sidebar_row_lines`; asserted by `tests/http.rs appearance_theme_library_sidebar_layout_effort_and_math` and the `sidebar_preview_and_hidden_status_rule` unit test). Completed 2026-12-10: snooze landed end to end — per-thread snoozedUntil/snoozedAt columns, WS `thread.snooze`/`thread.unsnooze` dispatch (malformed payloads defect honestly), row Snooze controls fed by the configured presets (or upstream defaults), a Snoozed shelf partitioning active snoozes ahead of Working/Settled, lazy expiry on read, and agent-awareness deliveries suppressed while snoozed (unit-proven). Unread landed via `last_visited_at` (backfilled to last activity on migration, stamped when the workspace shell opens the thread; unread dot on rows newer than the visit, never on the selected row). Drag ordering landed via row drag handles writing the `workbench_thread_order` cookie the index handler applies before rendering. Per-instance avatars now tint by a six-step hue keyed on the provider instance id, on top of the per-provider glyph/initial. Exercised by `tests/http.rs sidebar_snooze_unread_drag_order_and_instance_avatars` (unread dot + visit clearing, cookie order ranking, shelf + Wake flow, WS snooze/unsnooze with the stored instant asserted, avatar tint class), unit test `agent_awareness::tests::snoozed_thread_deliveries_are_suppressed_until_wake`, and a scratch-binary Chromium run at 1440×1000 (`/home/t3code/workbench-snooze-verification/`: Snoozed shelf count + Wake row, unread dot, drag reorder writing `workbench_thread_order=2,1`). Stated simplifications: snooze presets resolve `at` times in UTC on this host (no client timezone reaches the server form); snooze expiry is lazy on read (rows reappear in their shelf partition without a sweep); visits are recorded by workspace-shell page loads only (WS snapshot subscribers in desktop/mobile record visits in their own clients, tracked by their rows); drag order is a device-local cookie (upstream persists per-account order server-side) |
| `OpenInPicker.tsx`, `ProjectScriptsControl.tsx`, `GitActionsControl.tsx` (draft workspace inspector) | `web::draft_inspector`, `draft_workspace::routes`, `workspace::status_detail` | Partial | 2026-12-09 Chromium scratch run verified the editor fixture, project script creation, local branch switching, diff and numstat, and the GitHub publish form against a fixture CLI. Script execution, SSH editors, and other publishing providers are pending. |
| `ComposerPermissionsSection.tsx`, `GitActionsControl.tsx` (draft composer context) | `web::draft_view`, `assets/workbench-composer.js`, `draft_form`; selected-thread composer `#composer-model-picker` + sibling `#composer-settings` form (`POST /thread/{id}/settings`) | Partial | 2026-12-09 Chromium at 1440×900 and 390×844 verified the draft checkout, Git ref, permissions, active model, provider select and model field. Thread composer now opens an inline provider/model picker backed by the same settings route (no nested forms), covered by `tests/http.rs thread_composer_has_an_inline_provider_model_picker`. The reasoning-effort picker landed with the Appearance batch (composer effort select storing `model#effort`, asserted by `appearance_theme_library_sidebar_layout_effort_and_math`). Gaps: no per-provider full-access matrix beyond `supports_full_access`, read-only/provider availability still enforced server-side. |
| `DraftHeroHeadline.tsx` (start without a project) | `GET /new?scratch=true`, `draft_form`, `draft_workspace::ensure_scratch` | Partial | 2026-12-09 Chromium followed the heading action and sent a prompt to an isolated scratch directory. The thread appears without a project in the workspace and the original project stays selected on return. Scratch uses an internal project record in the API. |

### 1b. Settings screens — `_chat.settings.*.tsx` → Rust `/settings/*`

Rust: `src/settings_ui.rs` `routes()` (`/settings`, `/settings/appearance`,
`/settings/threads`, `/settings/archived`, `/settings/providers`,
`/settings/access`, `/settings/about`, catch-all `/settings/{section}` →
pending notice). Wired 2026-12-09 (`mod settings_ui;` in `src/lib.rs`,
router merge in `src/server.rs`); rows below remain Partial/Pending until
each control is exercised. Real
controls exist for Appearance (cookie `workbench_theme`), Threads,
Archive, Providers (catalog status), Access (link to `/access`), About
(version), Maintenance (database storage and diagnostics), and Diagnostics
(live Linux processes and host resources). Other sections render pending notices
(`settings_ui.rs:201-247 NAV_GROUPS`).

| Upstream settings file | Rust `/settings/...` | Status | Evidence / gap |
|---|---|---|---|
| `_chat.settings.tsx` (layout) | Settings modal shell across `/settings/*`, blurred workspace backdrop, section links, keyboard search and close, header scope form (environment + project selects), embedded search index (`settings_search_index` JSON: nav sections + curated rows) consumed by `assets/workbench-settings.js` for cross-page results | Exercised | 2026-12-09 compared 1440×900 Devices settings with live 0.1.15, then used /, typed Browser, and opened the matching section with Enter. Search filters navigation labels and the visible page's `.settings-row` bodies with a "No settings match" state (asserted by `general_notifications_preferences_persist_and_drive_the_client_script`), and since 2026-12-10 also renders cross-page results ("Contrast · Appearance" while searching General) linking to the target page with `?q=` applied, carries `?environment=`/`?project=` across nav links, and scopes the Threads page by project — all asserted by `tests/http.rs settings_search_scope_thread_details_and_project_filter`, with scratch Chromium at 1440×1000 (`/home/t3code/workbench-settingsbatch-verification/workbench-settings-cross-search.png`). Stated simplification: one environment only (unknown scopes answer the honest notice on scoped pages), and the index's curated rows cover the rows this shell renders rather than upstream's full searchable registry |
| `_chat.settings.general.tsx` | `/settings/general` (`src/settings_ui.rs`: language, timestamp-format, thread-notification mode and in-app-toggle preferences persisting `workbench_language` / `workbench_timestamp_format` / `workbench_notification_mode` / `workbench_in_app_notifications`; Sidebar project grouping (`workbench_project_grouping`: `repository`/`repository_path`/`separate`), project order (`workbench_project_sort`: `updated_at`/`created_at`/`manual`) and Working section (`workbench_working_shelf`, default on) consumed by `web::sidebar` boring folders + new-thread picker via origin-remote canonical keys / git top-levels with physical-path fallback) | Exercised | Exercised 2026-12-09 by `tests/http.rs settings_pages_batch2_preferences_and_readonly_pages` (12-hour transcript), `language_preference_negotiates_persists_and_localizes_web_and_ws_settings`, and `general_notifications_preferences_persist_and_drive_the_client_script` (section renders, mode cookie + selected state, unchecked checkbox writes 0, bad mode 400, script served). Side-by-side Chromium at 1440×1000: upstream `/settings/general` Notifications/Sidebar sections vs Workbench (`/home/t3code/workbench-notification-verification/{upstream-settings-general,workbench-general-nav}.png`). `assets/workbench-notifications.js` polls the agent-awareness inbox every 15 s, fires OS notifications/sound/in-app toasts per the cookies, and `assets/workbench-nav.js` hides unchecked footer entries (cookie `workbench_nav_entries`). Both are loaded in the workspace and settings shells. Confirmations are now offered too (unpin/archive/delete/terminal-close cookies, with upstream defaults and a submit interceptor in `workbench-nav.js`; delete has no web form yet). Completed 2026-12-10: project grouping/order and the Working-section control landed with real sidebar consumers (grouping merges same-repository projects in the picker and boring folders, order sorts groups by latest thread activity, Working off returns running threads to the inbox and the boring sidebar never shows the section), focused-thread notification suppression ported from upstream `ThreadNotificationCoordinator.present` (sound always; toast only while focused and for another thread; OS suppressed while focused — verified live in Chromium: active thread → sound only, other thread → sound+toast), and the inline browser-permission prompt (`NotificationSettings` copy/behaviour: unsupported/insecure and not-granted refusals shown in-row, save proceeds only on grant; exercised live with headless permission denied). Exercised by `tests/http.rs general_sidebar_grouping_order_working_shelf_and_notification_focus` (rows/defaults render, cookies persist + validate, working-shelf save does not flip in-app notifications, picker + boring-folder merges over real git repos in all three modes, notifications asset gating + scripts load on thread pages), unit tests `project_grouping_modes_merge_by_repository_root_and_relative_path`, `project_sort_orders_groups_by_latest_thread_activity`, `working_shelf_preference_moves_running_threads_back_to_the_inbox`, `repository_canonical_key_parses_https_and_scp_remotes`, and scratch-binary Chromium at 1440×1000 vs upstream 3773 (`/home/t3code/workbench-general2-verification/`: upstream-general, workbench-general, workbench-workspace, workbench-notifications-plan, workbench-permission). Fixed in passing: the workspace scripts were only injected on draft pages, so notifications/nav/composer/palette never ran on thread pages — now injected for every workspace shell that can operate or has a thread selected. Stated simplifications: grouping is offered as a mode select rather than upstream's switch + per-project overrides (single-environment server: cross-environment combining collapses to same-repository projects here); `created_at` order uses member projects' timestamps (this store has no thread `created_at`); the copy's command-palette ordering has no project list to order (picker and folders are ordered); grouping identities are read from git at render time with physical-path fallback for non-git projects
| `_chat.settings.appearance.tsx` | `/settings/appearance` (`src/settings_ui.rs`: theme tiles + Interface section (contrast 50–200, glass opacity, chat width comfortable/wide/full, HTML preview width, effort display, math rendering, panel animation 0–400ms, environment identification, composer context) + Typography section (interface/prompt/code/terminal font sizes + families, smoothing), persisted as validated cookies and applied by the external `/workbench-appearance.js` (`web::APPEARANCE_SCRIPT` tag; externalized this batch because the shells' CSP `script-src 'self'` refused the previous inline script, so the preferences now actually apply — verified live in Chromium with Grove-dark computed vars) in both shells as upstream's contrast vars (border/input color-mix consumers), root/prompt/code/terminal font vars and stacks, preview-frame width, skip-link panel-duration transition, and sidebar version pill in pill mode; ThemeLibrary (six built-in cards, halves, custom create/import/edit/duplicate/export/remove + Open VSX search) and Sidebar thread rows customize (preview, token lines/forms/positions, spacers, row height) — applied by the external `/workbench-appearance.js` script in both shells) | Exercised | 2026-12-10 `tests/http.rs appearance_width_and_glass_preferences_persist_and_about_rows_render` (wide/95% persist + prefill, invalid values 400), `appearance_remainder_preferences_persist_and_apply` (every new control persists + validates + prefills; CSS consumers present), and side-by-side scratch Chromium at 1440×1000 vs upstream 3773 Settings → Appearance (`/home/t3code/workbench-appearance-verification/{workbench,upstream}-appearance.png`; scratch run predates the Contrast-first row reorder, since applied). ThreadDetailsItemsRow landed 2026-12-10 for the six items this shell's draft inspector renders (environment/openIn/scripts/branch/gitActions/changes checkboxes → `workbench_thread_details` cookie consumed in `draft_inspector`; asserted by `settings_search_scope_thread_details_and_project_filter`, screenshot `/home/t3code/workbench-settingsbatch-verification/workbench-appearance-thread-details.png`). ThemeLibrary + SidebarRowLayoutRow landed 2026-12-10: six built-in cards (T3 Code/T3 Chat/Grove/Ocean/Ember/Iris) with per-mode gradient orbs (inline-SVG swatches mirroring upstream's radial derivation, since inline `style` is CSP-blocked), light/dark halves in `workbench_theme_halves` applied by the appearance script (upstream boot palettes + derived roles); custom themes (create with name/appearance/background/accent/advanced roles/custom CSS, edit, duplicate with upstream `(1)` uniquification, export `<id>.json`, remove resetting halves) stored cookie-side; import accepts T3 `version:1` files and VS Code color themes (upstream `editor.background` refusal, type/luminance appearance inference, include-chain merging) via paste, file picker/drag-drop (256 KB client cap), or Open VSX search + extension download (checksum verified when the registry offers one). Sidebar thread rows: customize section with upstream-sample preview, per-token line/form/position controls, spacers and Fit/Same row height, consumed by `web::sidebar_thread` tokens with store/git/terminal extras. Thread details offers all fourteen registry items with card-order positions, consumed in both inspectors (Servers/Automations/Tasks/Usage/Context/Machine-load sections render on the selected-thread card in saved order). Effort display gained its consumer (composer effort select storing `model#effort`, bars meter under `data-effort-display=bars`); math rendering typesets via pulldown-cmark math spans in messages/transcripts. Exercised by `tests/http.rs appearance_theme_library_sidebar_layout_effort_and_math` and `appearance_vsx_search_and_import_over_loopback_stub`, unit tests `sidebar_layout_default_round_trip_and_parse_guards`, `sidebar_layout_cookie_reads_through_headers`, `theme_import_parses_t3_and_vscode_files`, `custom_theme_ids_uniquify_and_css_sanitizes`, `thread_details_defaults_and_order`, `markdown_math_only_when_enabled`, and `sidebar_preview_and_hidden_status_rule`, plus scratch Chromium at 1440×1000 vs upstream 3773 (`/home/t3code/workbench-appearance2-verification/`: workbench themes grid, Grove-dark applied shell (`workbench-settings-grove-dark.png`); upstream appearance/create-theme/add-theme/sidebar-dialog captures there). Stated simplifications: inline collapsible forms stand in for upstream's create popover (no visual inspector), add dialog and sidebar dialog (drag becomes line/position controls; static preview samples, no Randomize or one/multiple-environment preview modes); custom-theme storage is a size-capped browser cookie (upstream localStorage) carrying only the roles this shell consumes (VS Code `tokenColors`/syntax styles are not carried); Side chats has no distinct card surface here (child threads render under Lineage); Usage/Context sections show recorded-token surfaces rather than live provider limits or a context gauge; math typesetting is pulldown-cmark spans, not KaTeX; environment artwork modes show nothing on this stable channel upstream too (the pill is implemented). |
| `_chat.settings.chat.tsx` | `/settings/chat` (`src/settings_ui.rs`: Rich text composer (`workbench_composer_rich_text`, default on), Send shortcut (`workbench_send_shortcut`), Show skills in slash menu (`workbench_skills_slash`, default on), Follow-up behavior (`workbench_follow_up_behavior`: queue/steer, default steer), Open subagents and side chats in (`workbench_side_thread_target`: panel default/main), Tool calls in chat (`workbench_tool_visibility`: showAll default/hideSuccessful/hideAll/zen), Screen reader announcements (`workbench_sr_announcements`: status default/messages/everything) and Screen reader window title (`workbench_sr_window_title`); consumed by `assets/workbench-composer.js` (rich preview, skill menus, modifier follow-up flip, SR polling), `App::send_with_follow_up` steering, `web::messages_html` visibility filter, `web::Page` SR/title fields and lineage side-panel embeds) | Exercised | Send-shortcut select existed (cookie persisted; applied to draft and thread composers with Ctrl/⌘+Enter always sending and Shift+Enter newline). Completed 2026-12-11: the full upstream panel landed with live-verified copy/defaults (Composer incl. Advanced skills row rendered plainly, Follow-ups with shortcut-dependent descriptions, Subagents and side chats, Activity, Screen reader) and every preference has a real consumer — rich text shows a formatted Markdown preview while typing (submitted prompt stays plain text), follow-up steer interrupts the current run and starts the new prompt ahead of the queue (`store.start_specific_queued_run`, form field + cookie, Ctrl/⌘ at submit flips it per message, WS `followUpBehavior` honoured), `$` always opens the skills insertion menu and `/` lists skills only when the slash-menu preference is on (new `GET /api/v1/skills` over `tools_list`), tool-call visibility filters transcript tool steps (hideSuccessful keeps failure-marked steps), screen-reader announcements drive an aria-live region polled from the thread snapshot at the configured level, the window title gains the status prefix when enabled, and side-panel target embeds child transcripts in lineage `<details>` instead of plain navigation. Load-bearing find in passing: the workspace/settings CSP had no `connect-src`, so every same-origin fetch (skills menu, SR polling, and the pre-existing notifications poll) was blocked by `default-src 'none'` — `connect-src 'self'` added to those shells. Exercised by `tests/http.rs chat_settings_preferences_persist_and_drive_thread_page` (rows/defaults, shortcut-dependent descriptions, invalid literals 400, cookie persistence, all four visibility filters, SR region/title, skills endpoint) and `follow_up_steer_interrupts_current_run_and_jumps_queue` (subprocess built binary + fake codex: queued follow-up waits, steer interrupts run 1 and jumps the queue, statuses [cancelled, completed, completed]), and a scratch-binary Chromium run at 1440×1000 vs upstream 3773 (`/home/t3code/workbench-chat-verification/`: workbench settings with upstream defaults, rich preview rendering, `$` skill menu insertion of `$demo-skill`, SR region text). Stated simplifications: rich text is a live preview under the plain textarea, not upstream's inline Tiptap formatting; steer is interrupt-and-start-next (providers here cannot accept mid-turn steering), ahead of queued prompts; `hideSuccessful` infers failure from markers in tool-step text (parser descriptions are unstructured); the `/` menu lists skills only (upstream's full command catalogue and composer keybinding-intent resolution — `composer.sendAlternate` etc., prompt history/suggestions, list continuation — are not ported; our keybindings store is free-form with no send command id to resolve against); skills row renders without upstream's Advanced disclosure; SR announcements poll the snapshot endpoint rather than streaming events |
| `_chat.settings.diffs.tsx` | `/settings/diffs` (`src/settings_ui.rs`: Diff layout (`workbench_diff_layout`: stacked/split), Hide whitespace changes (`workbench_diff_ignore_ws`, default hide), Default diff file state (`workbench_diff_files_collapsed`, default collapsed), Diff colors (`workbench_diff_colors`: red-green/blue-orange), proactive panels (`workbench_proactive_panels`) and PR-links-open-in-app (`workbench_pr_links_in_app`, default on); consumed by `panels::render_diff_html` (parser-based stacked/split rendering with line numbers, per-file `<details>` collapse, CSS-var color schemes) on the Git and run-diff pages, by `web::Page.proactive_panel` on the thread page, and by `panels::pr_row_html` title links in the PR inbox) | Exercised | Whitespace-only control existed (cookie → `git diff -w`; whitespace-only change hidden with `-w`, shown with `=0`) and the Git/run-diff pages rendered a grouped colour-coded unified diff (`panels::render_diff_html`; `tests/http.rs git_panel_renders_colour_coded_file_diffs`). Completed 2026-12-10: the full upstream Diffs & pull requests panel landed (Diff layout, Hide whitespace changes, Default diff file state, Diff colors, Open pull requests and changes panels proactively, Open pull requests in T3 Code — upstream copy and defaults verified live at 3773), and every preference has a real consumer: split layout renders paired old/new cells with line numbers (deletions zipped with following additions, context paired), files render as native `<details>` sections honouring the collapsed/expanded default, blue-orange swaps the diff add/del CSS variables, proactive panels open linked pull requests first else a Changes summary at ≥3 files or ≥50 changed lines on the thread page, and PR inbox titles open the in-app detail by default (host link beside them) or the provider URL when opted out. Exercised by `tests/http.rs diffs_settings_viewer_preferences_and_proactive_panels` (rows/defaults render, invalid literals 400, cookies persist, split+expanded+blue-orange viewer pairing, proactive pull-request vs changes branches and off-by-default), PR-links flip assertions in `pull_requests_inbox_panel_filters_groups_sorts_and_detail_with_fixture_gh`, unit test `diff_split_pairs_deletions_with_additions_and_numbers_lines`, and a scratch-binary Chromium run at 1440×1000 vs upstream 3773 (`/home/t3code/workbench-diffs-verification/`: upstream-diffs settings, workbench settings with upstream defaults, default stacked/collapsed Git panel, split blue-orange expanded viewer with paired rows). Stated simplifications: inline review comments on local diff lines are not offered (no local diff-comment backend exists here; review comments live on the exercised PR/source-control surfaces); the diff toolbar layout toggle upstream has no server-rendered analogue (the Settings row sets the same preference); proactive panels render as an inspector section linking to the panel rather than auto-opening upstream's right-panel tab; transcript PR links stay external (the in-app preference is consumed by the inbox rows) |
| `_chat.settings.keybindings.tsx` | `/settings/keybindings` (`src/settings_ui.rs`: custom-rule rows over the persisted store shared with WS `server.upsertKeybinding/removeKeybinding`, plus the full upstream catalogue — `ws::default_keybinding_rules` ported from `DEFAULT_KEYBINDINGS` (static table + generated thread/model-picker jumps), `ws::effective_keybinding_rules` merge (stored rules replace every default for their command, cap last 256), grouped catalogue rows with Default badges and conflict flags, per-row recorder edit forms, Reset-to-default, catalogue add form with datalist; recorder in `assets/workbench-settings.js`; execution via `GET /api/v1/keybindings` effective list consumed by `assets/workbench-palette.js`) | Exercised | Custom-rule list/add/remove existed over the shared store (round-trip exercised 2026-12-09; web UI executed no bindings). Completed 2026-12-10: the upstream default catalogue landed (keys, commands, when clauses ported from `packages/shared/src/keybindings.ts`), command validation now matches upstream `KeybindingCommand` (catalogue or `script.<id>.run`, key 1–64 chars, when ≤256), command labels ported from upstream `commandLabel` (explicit map + segment fallback + jump/script patterns), rows group as upstream groups them (Navigation/Threads/Composer/Terminal/Preview & diff/Appearance/Project scripts/Other) sorted by label, conflicts are flagged when normalized chords collide under overlapping when clauses, overrides replace a command's defaults wholesale upstream-style, and the shortcut recorder captures the next keydown into the chord field. The web palette now executes `commandPalette.toggle`/`chat.new` through the effective bindings endpoint (overrides replace the hardcoded chords; fetch failure keeps the defaults). Exercised by `tests/http.rs keybindings_catalogue_defaults_conflicts_reset_and_effective_endpoint` (catalogue/defaults render, ≥90 effective bindings, unknown-command refusal, mod+k conflict flagged, override replaces defaults in the endpoint, reset restores mod+b), the pre-existing list/add/remove round-trip (command updated to a catalogue id), a scratch-binary Chromium run at 1440×1000 vs upstream 3773 (`/home/t3code/workbench-keys-verification/`: upstream keybindings panel, workbench catalogue with a real conflict badge, palette override proven live — plain Ctrl+K inert, Ctrl+Shift+K opens after rebinding). Stated simplifications: wire `keybindings` in getConfig/upsert replies stays overrides-only as before (upstream digests overrides against its embedded defaults; our clients count rather than merge, and the effective list is served at `/api/v1/keybindings` for executors); conflict detection normalizes mod/cmd/ctrl into one class instead of upstream's per-platform comparison; when-clause editing is a text field (upstream's structured when-expression builder with unknown-condition warnings is not ported; stored strings pass through and unknown identifiers simply never match in clients that evaluate them); only the palette gestures execute in this web UI — the remaining catalogue commands execute in clients reading the config (desktop/mobile), as upstream's web/desktop split does; resolved bindings resolve `when` as the stored string passthrough (upstream ships compiled when ASTs) |
| `_chat.settings.voice.tsx` | `/settings/voice` (`src/settings_ui.rs`: engine-unsupported row + cloud-key presence rows over the voice module) | Partial | Exercised 2026-12-09 by the voice integration test (page renders status + key rows). Gaps: mic/dictation/models/dictionary controls need the speech subsystem (§4c/§9) |
| `_chat.settings.snap-shot.tsx` | `/settings/snap-shot` (pending) | Pending | No SnapShots — needs a server snapshot store + endpoints (save/restore thread state); a settings page alone would be dead controls. Named server change, not built (batch 23 audit) |
| `_chat.settings.providers.tsx` | `/settings/providers` + ACP Registry search dialog (`?registry=true`, live CDN search 2026-12-09 Chromium) | Partial | Catalog status from `provider::providers()`; no per-instance setup/auth/install, registry prepare pending (§5d) |
| `_chat.settings.tools.tsx` | `/settings/tools` (`src/settings_ui.rs`: read-only gateway flag, stored MCP-server count, `/mcp` endpoint link from merged server settings) | Partial | Same test (page renders gateway row). Gaps: no MCP client subsystem (sign-in/server management/editing would be dead controls — see §7/§9) |
| `_chat.settings.threads.tsx` | `/settings/threads` (`src/settings_ui.rs`: environment scope row + Thread defaults form (Add project base directory + auto-settle idle days/keep-PR, consumed by `filesystem.browse` and the scheduler sweep) + New projects ghq toggle + New threads defaults (model/fallback selects validated against the provider catalog, default permissions, workspace) + Snooze presets list/add/remove + Usage limits toggles + Auto-settle on merge + Text generation (model selection, title instructions, response streaming), each an operator-gated form posting to `/settings/threads/general` or `/settings/threads/snooze` over `patch_server_settings`; thread rows below as before) | Exercised | 2026-12-10 `tests/http.rs threads_defaults_persist_and_drive_folder_browse` (defaults form persists + prefills, empty-path browse opens the configured base), store unit `auto_settle_sweeps_idle_threads_and_keeps_linked_prs`, plus `threads_general_settings_persist_validate_and_scope` (all sections render with upstream copy, unknown environment scope answers a notice with no forms, ghq/model/fallback/permissions/workspace/usage/auto-settle-on-merge/text-generation/title/streaming persist and validate, snooze add/remove/cap-8 and invalid minutes/time refused), and side-by-side scratch Chromium at 1440×1000 vs upstream 3773 Settings → Threads (`/home/t3code/workbench-threadsbatch-verification/{workbench,upstream}-settings-threads.png`). Stated simplifications: single-environment scope (unknown scopes refused, as on Projects) rather than upstream's multi-target mixed scopes; inline forms stand in for the provider/model pickers, switches and snooze steppers; the text-generation selection is stored (options kept only when instance+model are unchanged) but no generation drivers are run by this host; auto-settle idle days keep this server's 0 = off convention (upstream null) |
| `_chat.settings.browser.tsx` | `/settings/browser` (`src/settings_ui.rs`: Agent access section with the `enableAgentBrowserAccess` server-setting toggle; Browsing section with the address-bar search-engine select + custom URL template row (validated cookies consumed by the thread Browser panel's `data-search-engine`/`data-custom-search-url` attributes and `assets/workbench-browser.js` template resolution ported from upstream `shared/preview.ts`), desktop-only rows (profiles, link target, floating preview, default viewport/zoom/appearance) rendered with upstream's "Only available in the desktop app." notice exactly as upstream's web panel disables them, plus the detected headless-capture binary status row; Recordings section rows with the same desktop-only notice) | Exercised | 2026-12-10 `tests/http.rs browser_settings_search_engine_agent_access_and_desktop_rows` (page renders all sections with upstream copy, agent toggle persists enableAgentBrowserAccess both ways, search-engine/custom-URL cookies persist + validate incl. the invalid-template DuckDuckGo-fallback note appearing/disappearing, 2048-char cap, browser JS carries the upstream templates) and side-by-side scratch Chromium at 1440×1000 vs upstream 3773 Settings → Browser (`/home/t3code/workbench-appearance-verification/{workbench,upstream}-browser.png`). Stated simplifications: desktop-only rows are notice rows rather than upstream's disabled controls (no Electron host exists here — §2); the agent-access toggle persists the server setting but this host has no agent browser tool surface to gate yet (§9) |
| `_chat.settings.devices.tsx` | Local enable/access preferences and discovered Android controls; paired-device and pairing revocation for administrators | Partial | 2026-12-09 compared the reference screenshot and exercised enabling adb discovery in Chromium with a fixture phone. Separate source configuration, project/environment routing, hub/agent-device installation, and the exact upstream switches and rows are pending. |
| `_chat.settings.scheduled-tasks.tsx` | `/settings/scheduled-tasks` (`src/settings_ui.rs`: global list over `Store::all_schedules` with thread links, enable/disable + delete forms, create form with thread picker; mutations operator-gated) | Partial | Exercised 2026-12-09 by the settings integration test (list/toggle/create/delete against the store) and Chromium 1440px with a seeded schedule. Gaps: signature secrets refused at upsert, no filters/coalescing/dedupe, schedules pin to an existing thread (no new-thread-per-run destinations), run history absent — see §5e/§8 |
| `_chat.settings.projects.tsx` | `/settings/projects` (`src/settings_ui.rs`: environment scope row + project rows with paths/thread counts/checkouts/actions, rename form, pin/archive/auto-pull/new-thread-env/default-model/icon form (`/settings/projects/update`, icon validated by the `projects.mutate` core), project-actions add/remove forms (`/settings/projects/scripts/add|remove` over `validate_scripts_json`), delete form surfacing the has-threads refusal) | Partial | Same tests (rename persists, delete-with-threads refused verbatim, delete-empty succeeds; pin/auto-pull/env-mode/default model persist and clear) and Chromium; 2026-12-10 `tests/http.rs settings_projects_icon_actions_checkouts_and_environment_scope` (environment scope row lists the local environment and refuses unknown scopes with no rows, extra thread-worktree checkout listed, monogram/emoji/lucide icons persist + prefill + refuse over-long monograms + clear on empty kind, actions add with slug id + duplicate refused + remove) and a scratch-binary Chromium run at 1440×1000 (`/home/t3code/workbench-batch2-verification/workbench-settings-projects.png`). Gaps: multi-environment catalogues beyond this server's single local environment, checkout grouping-rule/remove-checkout controls, script edit/import-from-`t3.json` dialog and favicon picker dialog (inline forms stand in for the upstream dialogs); archived projects are filtered from the web new-thread picker |
| `_chat.settings.source-control.tsx` | `/settings/source-control` (`src/settings_ui.rs`: read-only scan reusing `ws::discover_source_control` + per-project forge identities) | Partial | Same test (page renders GitHub row + project identity) and Chromium. Auth status is probed since 2026-12-10 (`discover_source_control_async`, shown per provider row). Gaps: offered-provider toggles have no consumer here, forge tokens env-only |
| `_chat.settings.worktrees.tsx` | `/settings/worktrees` (`src/settings_ui.rs`: managed root + existing checkouts list, directory form writing `worktreesDirectory`, retention form writing `storageCleanup.worktreeAfterDays/worktreeKeepWhen` through the WS settings patch path; startup consumer `main::resolve_worktrees_dir`) | Exercised | Retention persistence test plus 2026-12-10 `tests/http.rs worktrees_directory_setting_persists_without_retention_clearing_it` (directory persists + prefills, retention-only save does not clear it), `worktrees_dir_tests::resolve_worktrees_dir_honors_setting_and_default` (absolute/relative/blank resolution at startup), and a scratch Chromium screenshot (`/home/t3code/workbench-batch19-verification/workbench-worktrees.png`). From-origin/fast-checkout/branch-naming remain un-offered upstream-inert keys; a directory change applies from the next server start (stated on the page) |
| `_chat.settings.connections.tsx` | `/settings/connections` (`src/settings_ui.rs`: single-environment descriptor + auth policy rows, device-access link; Authorized clients section listing device sessions from `app.auth.devices.list()` with per-row revoke form `POST /settings/connections/revoke` gated to administrators) | Partial | Same test (environment id rendered) plus 2026-12-10 `tests/http.rs connections_page_lists_and_revokes_device_sessions` (mint/redeem pairing → session listed with label + access level → admin form revoke → “No authorized clients”). Gaps: no multi-environment catalog or network exposure/Tailscale/WSL controls (this host serves its single local environment) |
| `_chat.settings.access.tsx` | `/settings/access` (`src/settings_ui.rs` `access_page`: Pair a device form, Outstanding codes, Authorized clients inline) | Exercised | Completed 2026-12-12 (batch 33): the settings page now embeds the device-access management inline instead of linking out — pairing create (label + read-only/operator, code rendered in-page post-create, same label rule as `auth::issue`), outstanding-code list with per-code revoke, and authorized-client sessions with per-device revoke, over the existing admin-gated auth endpoints (`POST /settings/access/pairings`, `/settings/access/pairings/{id}/revoke`, `/settings/access/devices/{id}/revoke`, all `Principal::administers`-gated; non-admins see the administrator notice and no forms). Matches the core of upstream's `ConnectionsSettings` view="access" ('access covers who may reach one of them', `apps/web/src/components/settings/ConnectionsSettings.tsx:185-189`). Exercised by `tests/http.rs access_settings_page_manages_pairings_and_devices_inline` (create→code rendered, redeem→device listed, device revoke, pairing revoke on a second code, device-token GET shows notice only and POST is 403) and a Chromium capture on the 7919 scratch server (`/home/t3code/workbench-terminal-verification/batch28-parity-gui/33-access-settings.png`). Stated deviations: no environment picker (single-environment host, consistent with the rest of this client); upstream's Connect device-approval, network-access/Tailscale, and WSL subsections are absent (owner-gated subsystems tracked in their own rows); the standalone `/access` page remains as the pre-settings surface with identical operations |
| `_chat.settings.secrets.tsx` | `/settings/secrets` (read-only: stored secret-provider count + per-integration env-var presence from the host environment, never values) | Partial | Same test (env table renders, count 0). Gaps: no secret-provider registry/resolver/sign-in (§9); writing values into settings JSON would store plaintext secrets and is deliberately not offered |
| `_chat.settings.maintenance.tsx` | `/settings/maintenance` (`settings_diagnostics::maintenance_page` + retention/cleanup/reclaim POST forms over `ws::run_storage_cleanup`, `store::reclaim_database_space`, `store::patch_server_settings`) | Exercised | 2026-12-09 storage-from-SQLite Chromium plus 2026-12-10 `tests/http.rs maintenance_retention_cleanup_and_reclaim` (retention persists, aged clean worktree removed with a stored report shown on the page, reclaim runs, invalid retention refused) and a scratch Chromium screenshot (`/home/t3code/workbench-batch18-verification/workbench-maintenance.png`). Browser-artifact/log retention kinds persist but the sweep still only emits worktree entries (as on the WS row) |
| `_chat.settings.diagnostics.tsx` | `/settings/diagnostics` (`settings_diagnostics::diagnostics_page`, `diagnostics::sample`; Resource History section from the retained telemetry ring via `ws::resource_telemetry_history_value`, Trace Diagnostics aggregates from `ws::trace_diagnostics_value`) | Exercised | 2026-12-09 Chromium captures against live T3 at 1440×900 and 390×844; scratch PTY descendant appear/remove + SIGKILL/SIGINT runs; 2026-12-10 `tests/http.rs diagnostics_page_shows_retained_history_and_traces` (sampler warming → Retained samples + bucket table after the 1s tick) and a scratch-binary Chromium screenshot at 1440×1200 (`/home/t3code/workbench-batch11-verification/workbench-diagnostics.png`). Desktop-process counters stay "Unavailable" (no native sidecar) and collection is Linux-only, stated on the page |
| `_chat.settings.labs.tsx` | `/settings/labs` `labs_page` (`src/settings_ui.rs`): Workflows toggle (`/workflows/enable`), Boring sidebar toggle (cookie `workbench_boring_sidebar`, consumed by `web::sidebar` folder grouping + `Page.boring_sidebar` wired in the index handler), Guest links (`guestSharingEnabled`) and MCP gateway (`mcpGatewayEnabled`) toggles via `/settings/labs/toggle`, workflow skipped-runs retention (`workflowSkippedRunsKept`) via `/settings/labs/skipped-runs`; admin-gated forms | Exercised | 2026-12-09 Chromium toggle run plus 2026-12-10 `tests/http.rs labs_toggles_bounding_sidebar_and_skipped_runs_persist` (all rows render, boring cookie set + folder grouping present with cookie/absent without, guest + skipped-runs persist in server settings JSON, out-of-range/unknown-key refused) and scratch-binary curl (`/home/t3code/workbench-batch22-verification/`: all four new rows + Authorized clients render). Upstream-only labs with no server consumer here (thread groups, thread pop-out windows, linked environments, prompt suggestions, simlock hosts, fast worktree checkout) are not offered |
| `_chat.settings.beta.tsx` | `/settings/beta` → 303 redirect to `/settings/labs` (`beta_redirect`, upstream's renamed-route behaviour) | Partial | Exercised 2026-12-09 by the settings integration test (303 + Location). Previously fell into the catch-all and 404'd. Gap: sees the Labs page row above for its remaining upstream-only labs |
| `_chat.settings.about.tsx` | `/settings/about` (`src/settings_ui.rs`: App section version + Welcome rows, Legal section privacy-policy (upstream URL) + open-source-licenses rows) | Exercised | Same 2026-12-10 test (rows render, version matches the package) and scratch-binary curl. Organization row appears only under a managed policy (separate Pending row); updater controls have no counterpart on this host |
| `_chat.settings.archived.tsx` | `/settings/archived` | Exercised | 2026-12-10 `tests/http.rs archived_settings_delete_removes_the_thread_and_its_rows`: archived page lists the thread with Restore + Delete, delete removes the thread and its messages, the page no longer lists it, and a non-archived thread is refused with 409. Delete requires an archived thread. |
| `_chat.settings.open-source-licenses.tsx` | `/settings/open-source-licenses` (`src/settings_ui.rs`: name/version inventory parsed from the build's `Cargo.lock` via `include_str!`) | Partial | Same test (inventory renders, serde present) and Chromium (437 packages listed). Gaps: license *texts* are not bundled/generated (upstream serves a third-party-licenses manifest) |

---

## 2. Desktop — `apps/desktop/src/**`

Rust: `src/bin/workbench-desktop.rs` (`DesktopApp`, `WorkspaceTab::{Chat,Git,
Files,Terminal,SourceControl}` at line 349). Electron, preload, IPC, menus,
updater, SSH/WSL backends have no Rust equivalents beyond talking HTTP to the
Rust server.

| Upstream (file / IPC method file) | Rust counterpart | Status | Evidence / gap |
|---|---|---|---|
| `electron/ElectronApp.ts`, `boot.ts`, app lifecycle | `workbench-desktop.rs:94 main` | Partial | Native window only; no Electron lifecycle/menu/tray |
| `ipc/DesktopIpc.ts`, `channels.ts` (`desktop:*` channels) | — (direct HTTP `api_url` `workbench-desktop.rs:999`) | Pending | No IPC bridge; Rust client calls `/api/v1` directly. By design: no Electron/preload exists to bridge — the native client is the terminal (batch 23 audit) |
| `ipc/methods/window.ts` (window/fullscreen/popout) | Fullscreen toggle in the desktop File/View menus (`src/bin/workbench-desktop.rs` `ui_menu_bar`, `ViewportCommand::Fullscreen`) | Partial | GUI exercised 2026-12-10 on Xvfb `:191` at 1280×960: the desktop window rendered, connected to a scratch server, listed the project/thread, and showed the File/View menu bar and full desktop layout (`/home/t3code/workbench-notification-verification/desktop-native.png`); the fullscreen toggle itself was not clicked. Gaps: no popout windows (eframe single-window; upstream popouts are separate BrowserWindows), no window-state persistence. |
| `window/DesktopApplicationMenu.ts`, `AltMenuTap.ts`, `QuitHold.ts`, spellchecker | Native menu bar (`File`/`View` menus: fullscreen toggle, Quit via `ViewportCommand::Close`) in `workbench-desktop.rs` | Partial | Same compile-verification. Gaps: no Alt-key menu tap, quit-hold confirmation, or spellchecker (egui has none built-in) |
| `ipc/methods/notificationBadge.ts` (in the combined drag/badge row below) | Window-title approval count (`({n}) T3 Code` when the selected thread has pending approvals, `workbench-desktop.rs` update loop) | Partial | Same compile-verification. Gap: counts only the selected thread's approvals (upstream badge aggregates) |
| `ipc/methods/clientSettings.ts`, `settings/` | Appearance cookie page (unwired `settings_ui.rs`) | Partial | No desktop settings store. Desktop language picker added 2026-12-09 (`--language`/`<data-dir>/language` + WS-mirrored server setting; §10 desktop row) |
| `ipc/methods/connectionCatalog.ts`, `app/DesktopConnectionCatalogStore.ts` | `ConnectionCatalog` in `src/bin/workbench-desktop.rs`: `<data-dir>/connections.json` stores labeled `{label, url, token_file}` profiles plus the last-used (`active`) label; top-bar Server profile combo (select fills fields, saves active, auto-connects), Save profile (auto-label `host:port` when blank, upsert by (url, token_file), URL validated first), Remove profile (clears active); relaunch preseeds fields from the active profile when CLI flags are at their defaults | Exercised | Completed 2026-12-12 (batch 26, client-only): unit test `connection_catalog_upserts_removes_and_persists` (round-trip, upsert-by-pair, remove-clears-active, corrupt-file tolerance, default labels). GUI-verified on Xvfb :192 against two scratch servers (`/home/t3code/workbench-terminal-verification/batch26-gui/`: profile row + Custom state (03); save Alpha persisted to connections.json (04); relaunch against server B + save Beta (05); combo lists both (06); select Alpha auto-connects to projA (07); remove Alpha clears active (08); reselect Beta, relaunch with no CLI args → fields preseeded from active + auto-connected to projB (09)). Stated simplifications: token VALUES are never stored (typed session token stays session-only; profiles carry token-file paths only); no environment discovery/enrichment beyond saved profiles; managed-local server flow unchanged (profile = URL/token fields only); macOS/Windows unverified (Linux Xvfb GUI exercised here) |
| `ipc/methods/localEnvironment.ts`, `backend/*` (managed server pool/recovery) | `src/desktop_local.rs`, desktop Start/Stop controls, `--managed-local` | Partial | 2026-12-09 Linux native X11 run started, authenticated, stopped and restarted a scratch server through the desktop controls. `tests/desktop_local.rs` also verified token enforcement and external server adoption. Owned startup requires the child listener announcement and a successful health probe. Remaining: multiple managed environments, SSH/WSL/Tailscale, fd3 bootstrap and per-launch readiness token, persisted enable setting and relaunch, crash recovery, and macOS/Windows runs. |
| `ipc/methods/sshEnvironment.ts`, `ssh/DesktopSshEnvironment.ts` | `src/tunnel.rs` CLI tunnel only | Partial | SSH forwarding CLI; no SSH environment onboarding |
| `ipc/methods/wsl.ts`, `wsl/*` | — | Pending | No WSL — needs a WSL host (owner environment) |
| `ipc/methods/updates.ts`, `updates/DesktopUpdates.ts`, `ElectronUpdater.ts` | — | Pending | No self-update — needs a release-channel endpoint (version feed + artifact fetch); server change named, not built |
| `ipc/methods/preview.ts`, `preview/BrowserSession.ts`, `DesktopBrowserHost.ts`, `Manager.ts` | `src/browser.rs` headless capture (see §9) | Partial | Screenshot/recording capture only; no interactive browser session/pick/annotation/passkeys |
| `ipc/methods/providerAuth.ts`, `app/CodexAuthCallback.ts` | — | Pending | No provider auth flows in desktop — needs provider OAuth endpoints + a browser round-trip; server change named |
| `ipc/methods/snapShot.ts`, `snapShot/*` | — | Pending | No SnapShots — same server snapshot store as the settings row above (named server change) |
| `ipc/methods/appleSpeech.ts`, `speech/*` | — | Pending | No speech — Apple Speech is a macOS-only API; no macOS host here to exercise it (owner platform) |
| `ipc/methods/fileDrag.ts`, `webLinks.ts`, `appActivation.ts`, `cliCommand.ts`, `legacyLocalStorage.ts`, `serverExposure.ts` | — | Pending | No drag/deep-link/CLI-shim/exposure equivalents found (notificationBadge: see window row above). Per piece (batch 23 audit): fileDrag needs an OS drag session (desktop platform work, not honestly exercisable on Xvfb); appActivation/deep-link needs URL-scheme registration + single-instance activation (packaging-level); the cliCommand install flow is absent (the workbench CLI itself exists); legacyLocalStorage migration has no source data on this host; serverExposure wizard needs tunnel targets (owner decision) |
| `window/DesktopApplicationMenu.ts`, `AltMenuTap.ts`, `QuitHold.ts`, spellchecker | eframe File/View menu with fullscreen and Quit (`src/bin/workbench-desktop.rs`) | Partial | Opened the File menu and used Quit in the Linux AppImage on 2026-12-09. System-native menu integration, Alt menu behavior, quit hold, and spellcheck are pending. |
| `preview/BrowserImport/*`, `browserImport.ts` contract | — | Pending | No browser-profile import — needs server Chromium-profile import incl. OS-keychain cookie decryption (server change + owner credential store) |
| `gnome-extension/` (`captureService.js` etc.) | — | Pending | No GNOME extension — needs a GNOME session (owner environment) |
| `resources/` packaging (dmg/AppImage/nsis), `scripts/` build | `scripts/package-desktop.sh` packages both Rust executables for Linux AppImage and Debian, macOS DMG, and Windows NSIS | Partial | 2026-12-09 built and extracted Linux aarch64 AppImage and arm64 Debian packages and ran their executables. The AppImage opened under X11 and connected to its bundled managed server. The NSIS compiler produced an installer with a fixture payload. Real Windows build/install and macOS DMG verification need the respective platform tools. Platform signing, notarization and updater metadata are pending. |

Desktop screens/behaviour in Rust (for reference, all Unverified until run):
thread list + chat (`WorkspaceTab::Chat`), Git panel, Files panel, Terminal
tab, Source control tab — `workbench-desktop.rs:3721` dispatch. Approval
decisions surface via `PendingApproval` (`workbench-desktop.rs:210`).

---

## 3. Mobile — `apps/mobile/src/**` + `apps/mobile-nitro`

Rust: `mobile/src/app.rs` `Screen::{Connection,Projects,Threads,Thread}`
(line 39) and `mobile/src/lib.rs` (`fetch_lists`, `fetch_snapshot`,
`send_prompt`, `cancel_thread`, `decide_approval`, `redeem_pairing`).
Upstream route names are from `apps/mobile/src/Stack.tsx`
(`createNativeStackScreen` registrations) and feature folders under
`apps/mobile/src/features/`. Everything not in the four Rust screens is
Pending unless noted.

| Upstream mobile screen/feature | Rust counterpart | Status | Evidence / gap |
|---|---|---|---|
| Workspace root / home thread list (`features/home/HomeScreen.tsx`, `WorkspaceRootScreen`) | `Screen::Projects` + `Screen::Threads` with list controls: search (title/provider/model substring), status chips (statuses present in the current list), Newest/Oldest sort (id recency proxy), and saved views — named filter presets persisted device-locally in the profile (`StoredProfile.saved_views`; chip apply, derived-active matching, Remove view, auto-name `View N`); swipe-to-archive + undo bar from batch 10 stand | Exercised | Completed 2026-12-12 (batches 28+30, client-only; mobile 86 unit + 19 behavior green): unit tests `filter_threads_matches_query_status_and_sort`, `saved_views_default_and_roundtrip` (legacy profiles parse with no views), file-store round-trip carrying a view. GUI-verified on Xvfb :192 against the 7919 scratch server with four seeded threads (`/home/t3code/workbench-terminal-verification/batch28-parity-gui/`: controls render with present-status chips (03); `completed` chip filters to 2 (04); Save view persists `View 1` to profile.json (05); All reset + View 1 reapply (06); sort toggles order (08); relaunch shows the view persisted (10); Remove view clears it (11)). Stated simplifications: search TEXT typing did not land via XTest under Xvfb (field focus/render GUI-shown; the predicate itself is unit-proven — same recorded harness limitation as batches 24/25); status chips derive from statuses present in the fetched list; sort uses thread id as the recency proxy (mobile Thread shape carries no timestamps — same convention as the Archived screen); saved views are device-local profile presets with no server sync; Android/iOS builds unverified (host harness GUI exercised here). Verified against the pinned checkout (batch 29) and aligned (batch 30): upstream Home has search (`searchQuery` + `useThreadListSearchMatches` at `apps/mobile/src/features/home/HomeScreen.tsx:152,157,442-452`, matching message content too), Environment+Project filter menus (`ThreadListFilters.tsx:40-94`), persisted `{environmentId, projectKey}` scope (`apps/mobile/src/persistence/mobile-preferences.ts:61-65`, applied at `home-list-options.ts:59-69` 'Only the scope persists'), and per-session project-scope sort (`home-list-options.ts:15,53`). Alignment landed 2026-12-12 (batch 30): server search union (`search_thread_ids` over `GET /api/v1/search`, title+message hits OR-ed with the local title/provider/model predicate — behavior test `thread_search_hits_endpoint_and_filters_archived`), project scope menu on All-threads persisted device-locally (`threads_scope_project_id`, upstream's saved-scope semantics, single-environment edition) with load+filter GUI-proven via preseeded profile (combo CLICK selection did not register under XTest across four attempts — recorded harness limitation; identical combo pattern click-verified on desktop in batch 26). GUI-verified on the 7919 scratch server (batch28-parity-gui/: scope combo renders (17), preseeded projB scope filters + combo label (24), typing `frobnicate` — present only in completed runs' message content — filtered to exactly those two threads via server hits (25)). Remaining simplifications: single environment (no environment menu — one environment by design, consistent with the rest of this client); status chips, thread-recency sort toggle, and named saved views are extras beyond upstream Home (kept, stated here rather than silently); project-group order is server order, not client `sortHomeProjectScopes`; search match highlighting not rendered; Android/iOS builds unverified (host harness GUI exercised here) |
| Thread detail + composer + feed (`features/threads/ThreadDetailScreen.tsx`, `ThreadComposer.tsx`) | `Screen::Thread`, `send_prompt` (+ text attachments, see the attachments row); queued prompts render as an actionable section (per-prompt Remove via `POST …/queue/{id}/remove`, Start-next via `POST …/queue/start` when idle — the server also auto-starts queued prompts on run completion); `Screen::ThreadSettings` + `update_thread_settings` over `POST /api/v1/threads/{id}` (title/provider/model/writable) | Partial | Queue UI + settings-save slice completed 2026-12-12 (row stays Partial — see remaining gaps): mobile 78 unit + 18 behavior green (new: `queue_start_and_remove_hit_documented_endpoints`). GUI-verified on the 7919 scratch server with a sleep-first-run fixture codex (`/home/t3code/workbench-terminal-verification/64..85-*.png` + `gh-capture/codex-stdin.txt`: send while running queued visibly with Remove; remove emptied the queue server-side (confirmed via API); cancel left `sixth task` queued idle with the Start button shown, tapping Start ran it to completion (Run #6); Thread settings title edit + Save persisted server-side (confirmed via API) after the 2026-12-09 run left save unclicked). Earlier evidence stands (settings transport behavior test, run-diff/restore screens, attachments slice). Markdown-rich feed rendering landed 2026-12-12 (same batch series): transcript and issue-comment bodies render through a conservative markdown-lite parser (`parse_markdown` in `mobile/src/lib.rs` — ATX headings, fenced code, lists, quotes, rules, inline code/bold/italic/links; unclosed markers literal) into egui rich text (heading sizes, code chips, brightened bold, blue underlined links), unit-tested incl. a link-URL inheritance regression found pre-GUI. GUI-verified with a markdown-emitting fixture codex (`/home/t3code/workbench-terminal-verification/86..92-*.png`: heading, bold, inline code, list, link, quote, and literal code-fence content all rendered). Batch-25 slices (2026-12-12, client-only; mobile 84 unit + 18 behavior green): Thread settings gained a runtime-mode selector (Approval required / Auto-accept edits; Full access shown selected only when current — it is granted at creation, and the host preserves it on save while writable stays on with the same provider, stated in the UI) with provider limits fetched live via `server.getProviderRuntimeModeLimits` and captioned under the selector; save maps mode→writable through the existing update endpoint (`store.update_settings` CASE rule verified in code). The markdown parser gained pipe tables (bold-header joined rows, no grid), task lists (☐/☑ glyphs), setext headings, and coarse nested-list indent prefixes. GUI-verified on the 7919 scratch server (`/home/t3code/workbench-terminal-verification/batch25-gui/`: table + ☑/☐ + nested + setext `Details` heading in transcript (02..04); Approval→Auto-accept switch saved with banner and API-confirmed `writable=true` (09, 10); limits caption `Provider limits: auto (settings)` live). Two layout bugs found by this GUI run and fixed: Thread settings had no scroll (Save clipped below the fold once the selector landed — now one outer scroll, 08) and the run-diff Restore button was pushed off-screen by the new scroll area (moved inside the scroll, 11). Remaining gaps: live model catalogue (`server.refreshProviders` returns `models: []` — server probing work, out of client scope), markdown images (no image carriage into transcripts), Android/iOS builds unverified |
| New task flow (`NewTaskRouteScreen`, `NewTaskContextPickerScreens`: project/environment/branch/repositories) | `Screen::{NewTask,NewTaskProjects,NewTaskBranches,NewTaskEnvironment}` (`mobile/src/app.rs`); `create_task`, `fetch_project_branches` (`mobile/src/lib.rs`) over `POST /api/v1/threads`, `GET /api/v1/providers`, and WS `vcs.listRefs` | Partial | 2026-12-09: 16 unit and 4 behavior tests passed. `mobile_branch_picker_creates_a_thread_on_the_selected_destination` ran against a scratch Workbench server and Git repository, listing `main` and `feat/x` and creating threads in both the project checkout and a new worktree. The client supports loopback WS and TLS WSS with bearer authentication. Native GUI, Android/iOS builds, and a real WSS server were not exercised. Gaps: cross-environment and multi-repository destinations, add-project and scratch destinations, model catalogue, saved drafts, and switching the active checkout to an existing branch. |
| `AddProject*` screens (`features/projects/AddProjectScreen.tsx` etc.: `AddProjectSourceScreen`/`AddProjectNewScreen`/`AddProjectLocalFolderScreen`/`AddProjectRepositoryScreen`/`AddProjectDestinationScreen`) | `Screen::{AddProject,AddProjectNew,AddProjectLocal,AddProjectRepository,AddProjectDestination}` (`mobile/src/app.rs`, entered from Projects and the new-task project picker); `add_local_project`/`create_new_project`/`clone_and_register_project`/`fetch_folder_browse`/`discover_source_control`/`lookup_repository` (`mobile/src/lib.rs`) over `POST /api/v1/projects` and WS `projects.createNew`/`filesystem.browse`+`filesystem.getMetadata`/`server.discoverSourceControl`/`sourceControl.lookupRepository`/`sourceControl.cloneRepository`/`server.getConfig` | Partial | 2026-12-09: mobile suite 25 unit + 5 behavior tests green (9 new unit + 1 new behavior for this flow), and a live run of the same lib functions against a scratch Workbench server (temporary data dir) exercised: browsing `~/projects` (directories only, dotfiles hidden, `~` resolved by the host), registering a local folder and re-adding it as the existing project without duplicating, a missing folder's 400 surfaced verbatim, `createNew` producing a git repo with a first commit under `new-projects/`, provider discovery (GitHub honestly unavailable without `gh` on that host), owner/repo lookup, cloning a local repository into `~/cloned-live` and registering it, refusing to clone over a registered project, and a bad-clone git error. After adding, the flow opens a new-task draft for the project (the chooser-draft retarget upstream does, single-environment edition). Gaps: one environment only (no environment picker/multi-host), POSIX host paths only (`~` resolved via host browse; Windows paths unhandled), clone is a synchronous host `git clone` with no progress/background-clone/handoff/ghq-layout model, provider lookup synthesises the clone URL without proving repo existence or host sign-in (clone failure is the honest error), no publish-private-repo toggle on New project, folder kinds are best-effort via `filesystem.getMetadata`, Linux native window verified Add project → Local folder → project registration and a preselected New task draft. Android and iOS builds remain unverified. |
| Connections/environments (`ConnectionsRouteScreen`, `ConnectionsNewRouteScreen`, `features/cloud/*`, `features/connection/*`) | `Screen::Connection` + `redeem_pairing` | Partial | URL+token/pair-code only; no Clerk/DPoP/managed relay/link flow |
| `ConnectOnboardingRouteScreen` (T3 Connect setup) | — | Pending | The 0.1.15 reference reports an authenticated, linked, reachable installation. Workbench has no separate Clerk session, approved enrollment, or relay allocation. Enrollment and account actions in the mobile flow remain unimplemented. Owner credentials (Clerk enrollment) — stays Pending per policy (batch 23 audit). |
| Archived threads (`features/archive/*`) | `Screen::ArchivedThreads` (`mobile/src/app.rs`), `fetch_archived_threads`/`set_thread_archived` (`mobile/src/lib.rs`) over `GET /api/v1/threads?archived=true` + restore POST; entered from Projects, rows open the thread, Restore button (operator only); archive from the Threads list (button + left-swipe), restore by button or right-swipe, undo bar shared by both lists | Exercised | Mobile suite green 2026-12-09 (32 unit + 7 behavior; transport test asserts archived list + restore paths/body/bearer). Completed 2026-12-10: the named gesture gaps landed — archive-from-list (button and left-swipe on thread rows), swipe-to-restore on the archived list, and an undo bar (8s, upstream's notice is 5s) after either operation, plus the screen's project grouping, search filter and newest/oldest sort toggle. Swipe uses a topmost click-and-drag overlay with cumulative press-origin tracking (egui's per-frame `drag_delta` under-thresholds, and the ScrollArea's drag-to-scroll otherwise swallows row drags — mitigated by disabling list scrolling while a row drag is active). Exercised by a Linux Xvfb GUI run (`/home/t3code/workbench-mobilewf-verification/`: Archive button archived First thread with undo bar tapped to restore it (second attempt after the 8s window correctly expired once mid-exercise); swipe-right restored Old archived (row left the archived list, undo bar offered); swipe-left on the reordered top row re-archived it; API archived lists confirmed each transition). Real bug found and fixed by the GUI run: the undo bar rendered after the empty-list early return in `show_threads`, making undo unreachable when the archived thread was the filter's last row — moved before the empty check. Stated simplifications: undo is a bar with a button, not upstream's swipe-row dismissal animation/restore spring; sort uses thread id as the recency proxy (the mobile Thread shape carries no timestamps); Android/iOS builds remain unverified (host harness GUI exercised here) |
| Files (`features/files/ThreadFilesRouteScreen.tsx`, previews incl. PDF/EPUB/zip/video) | `Screen::ThreadFiles(i64)` + `fetch_thread_files` over `GET /api/v1/threads/{id}/files` (directory descend + read-only text view), plus `fetch_thread_image`/`fetch_file_bytes` over `GET /api/v1/threads/{id}/file` with a single-use media ticket: PNG/JPEG/WebP/GIF (first frame) decode via the `image` crate (`decode_image_rgba`), ZIP listing + entry text/image previews (`parse_zip_entries`/`extract_zip_entry`: central-directory parse, ZIP64-aware, CRC-checked), EPUB spine-ordered text chapters (`parse_epub`); PDF/video/audio show an honest in-client note. Server side: media tickets now scope thread-file GETs (`src/auth.rs`), and zip/epub bytes are served by the JSON file endpoint via an archive gate (`src/panels.rs` `archive_mime`; web preview kinds unchanged) | Exercised | Completed 2026-12-10: mobile suite 61 unit + 14 behavior green (new: image-kind/decode fixtures for jpg/webp/gif/png, ZIP list/extract stored+deflate/CRC/method refusal, EPUB spine order + archive-order fallback + entity/script/style handling, behavior test `file_previews_fetch_ticketed_bytes_and_decode` over ticket mint + file fetch). HTTP test `workspace_media_previews_stream_bytes_and_reject_escapes` extended (bare 401, media ticket 200 + single-use, rpc ticket refused, zip/epub content types, web editor path unchanged). Two latent server bugs found by the GUI/curl repro and fixed: thread-file GETs were outside the media-ticket scope (mobile PNG preview had never worked against a real secured server), and the file endpoint's media gate rejected zip/epub bytes outright. Exercised by a Linux Xvfb GUI run against a scratch secured server (`/home/t3code/workbench-files-verification/`: photo.jpg/pic.webp/anim.gif/icon.png rendered, archive.zip listing → readme text entry, extracted photo.jpg image, data.bin binary note; book.epub chapters in spine order → chapter text; paper.pdf honest note; notes.txt regression). Stated simplifications: read-only (no mobile editor); PDF/video/audio not embedded in this client (note directs to the web app); EPUB is text-only (no layout/images); GIF shows its first frame; ZIP supports stored/deflate entries only, streaming-size archives are refused, fetches cap at 8 MiB and entries at 32 MiB; images cap at 100 MP; no thumbnails; Android/iOS builds remain unverified (host harness GUI exercised here) |
| Diffs (`features/diffs/nativeReviewDiff*`) | `Screen::ThreadDiff(i64)` over `fetch_thread_git_with_whitespace` (`GET …/git`: status/diff/log); the diff blob is split client-side into per-file collapsible sections (`split_unified_diff`: path/rename tracking, +/− counts, binary detection) with colored +/-/hunk lines, and a whitespace toggle that drives the host's existing cookie mechanism (`workbench_diff_ignore_ws`, `git diff -w` server-side — no new endpoint, no client-side line filtering) | Partial | Client-side half completed 2026-12-12 (deliberately scoped; row stays Partial): mobile suite 65 unit + 16 behavior green (new: `unified_diff_splits_into_per_file_sections_with_counts` incl. rename/delete/add/binary/quoted-path cases, `thread_git_whitespace_toggle_uses_existing_cookie_mechanism` asserting cookie `=1`/`=0` + bearer on the wire). GUI-verified on the 7919 scratch server with a real 3-file diff (`/home/t3code/workbench-terminal-verification/14..16-*.png`: Ignored shows 2 files incl. headers with counts and colored lines; Shown adds the indentation-only `src/spaced.rs` section; per-file collapse/expand; server API confirmed both cookie modes directly). Remaining gaps: inline diff comments (needs a server diff-comment store + endpoints — deliberately not built this batch per instruction, no stub route), the run-diff screen (`ThreadRunDiff`) now splits before/after into per-file collapsible sections via the shared `show_diff_file_sections` renderer under one scroll (batch 25, 2026-12-12; GUI-verified 05/11 on the 7919 scratch server — Restore moved inside the scroll after the GUI found it pushed off-screen), Android/iOS builds unverified |
| Pull requests (`features/pull-requests/*` incl. guide, inline comments, reviewers/labels) | `Screen::ThreadPullRequests(i64)` list (HTTP forge routes) + `Screen::PullRequestDetail(i64)` over the existing `pullRequests.*` WS methods via `ws_rpc_call` (`mobile/src/lib.rs`: detail/activity/comment/updateComment/replyToThread/submitReview/labelCandidates/setLabels/reviewerCandidates/requestReviewers — no new server route): header/state/branches/counts, description, labels + toggle picker, reviewers + request picker, checks, verdict review (Comment/Approve/Request changes from `viewerPermissions`), review threads with replies + can-edit gating, top-level comments with compose + inline edit, commits. The PR ref's repository is taken from forge info or derived from the row URL (`pr_repository_from_url`) since the forge-info endpoint carries none for GitHub | Exercised | Completed 2026-12-12 (client half; no server change): mobile 70 unit + 16 behavior green (new: detail parse + ref payload, activity parse incl. explicit-null hardening, comment/review payloads + local guards, label candidates). Two client bugs found by the GUI run and fixed: explicit-`null` strings in activity payloads (`name`/`url`) broke serde parsing — nulls are now stripped pre-parse with a regression fixture; an activity error racing ahead of detail left the comments pane loading forever — the entry guard now refetches while activity is missing. Exercised by a Linux Xvfb GUI run against the 7919 scratch server with a fixture `gh` (`/home/t3code/workbench-terminal-verification/17..33-*.png` + `gh-calls.log`: list → detail sections/checks/review buttons; labels toggle captured `pr edit --add-label docs`; reviewers toggle captured `--add-reviewer hubot`; Approve captured the reviews POST body; thread reply, comment edit, and comment post each confirmed with notices and captured bodies). Stated simplifications: reviews are body-only (no line-level review comments via `submitReview.comments[]`); no merge/runAction, reactions, thread resolve, or files-viewed state (server methods exist, mobile does not call them); review guide unavailable (server stage B unimplemented, see `pullRequests.generateReviewGuide` row); URLs remain selectable text (no external-browser helper); Android/iOS builds unverified (host harness GUI exercised here) |
| Issues (`features/issues/IssuesScreen.tsx`, detail/edit/assignees/labels) | Mobile Issues inbox, scope list and detail (`mobile/src/app.rs`): discovery/list/detail/older-comments over HTTP GETs, plus create/edit/comment/state mutations over the existing `issues.create`/`issues.comment`/`issues.update`/`issues.setState` WS methods (`create_issue`/`comment_issue`/`update_issue`/`set_issue_state` in `mobile/src/lib.rs`, payloads `{tracker, scope, key, …}` with the host resolving credentials stored-account → env). Detail gained a permission-gated edit form (title/description/labels/assignees, prefilled per issue), workflow-state move buttons, and a comment composer; the list gained “+ New issue” → `Screen::IssueCreate` (scope/title/description/labels/assignees) which lands on the created issue's detail | Exercised | Completed 2026-12-12 (client half; no server change): mobile 72 unit + 16 behavior green (new: create payload + created-issue parse, comment/state/update payloads + local guards, comma-field splitting, over the lib WS stub). Exercised by a Linux Xvfb GUI run against the 7919 scratch server with a loopback Linear GraphQL stub (`/home/t3code/workbench-terminal-verification/34..45-*.png` + `linear-calls.log`: inbox discovery signed-in as ada · acme → ENG scope → ENG-12 detail; “Move to Done” captured `issueUpdate` with resolved `stateId`; edit form prefilled and saved (title/labelIds/assigneeId resolved host-side); comment post captured `commentCreate` with resolved `issueId`; create flow captured `issueCreate` with team/label/assignee ids resolved and landed on the new issue's detail). The 2026-12-09 GUI run already covered read-only discovery/detail/older-comments (Jira). Stated simplifications: single environment (no environment switcher or project-to-tracker mapping, as elsewhere on mobile); no saved views (state filter + search exist); bodies render as plain text (no rich markdown/ADF rendering); linked PRs are listed as text (no in-app navigation into the PR detail); reactions (`issues.react`) and issue templates are not built in this client; Jira mutations share the identical WS payloads but were GUI-exercised via Linear only (Jira read paths covered 2026-12-09); Android/iOS builds unverified (host harness GUI exercised here) |
| Terminal (`features/terminal/*`) | `Screen::ThreadTerminal(i64)` over `GET/POST /api/v1/threads/{id}/terminal/session` + SSE `…/terminal/events`: per-thread tab strip (open/switch/close many terminals by id), typed command input + Ctrl+C per terminal, ANSI SGR rendering (`ansi_spans`/`terminal_display_lines` in `mobile/src/lib.rs`: 16/256/truecolor colors, bold, dim, `\r` overwrite, tab stops), PTY resize from the measured pane grid (250 ms throttle), live SSE streaming (snapshot/output/cleared/reset-resync) with Refresh as the reconnect path, read-only/archived gating as before. Server: the panels terminal endpoints gained `terminal_id` addressing (`?terminal_id=`, `?list=1`, body field) over the PTY manager that was already keyed by `(thread_id, terminal_id)`; absent id = default terminal, so the web panel is unchanged | Exercised | Completed 2026-12-12: HTTP test `terminal_http_multiple_ids_resize_list_and_close_isolation` (two isolated shells by id, `?list=1` both ids, resize 33×111 applies to one only + range/id validation 400s, close-one isolation, bare default back-compat) alongside the pre-existing session test; mobile suite 64 unit + 15 behavior green (new: ANSI span rendering incl. truecolor/256/`\r`/tabs, SSE parse with partial-tail buffering, `terminal_multi_resize_list_and_stream_hit_documented_endpoints` over the stub incl. stream connect + bearer). Exercised by a Linux Xvfb GUI run against a scratch secured server (`/home/t3code/workbench-terminal-verification/`: GUI open → colored prompt + tab strip; typed `echo`; `printf` bold-red and 256-color mint rendered; API-injected background ticks streamed in with no Refresh; “+ New” term-2 typed its own marker, tab switch both ways showed isolated scrollbacks; `stty size` 13×44 → enlarged window → 12×92; Close dismissed the selected terminal with selection fallback). The 2026-12-09 GUI run already covered open/send/interrupt/close and read-only gating. Stated simplifications: scrollback rendering drops cursor-addressing/erase/alternate-screen sequences (no live cursor emulation — full-screen TUIs look approximate); bold brightens and dim blends toward gray (egui has no synthetic bold); input is whole typed lines plus a Ctrl+C button (no raw keystroke stream, arrows, or completion keys); resize is pane-quantized and throttled; an ended stream surfaces an error with Refresh-to-reconnect rather than silently reconnecting; Android/iOS builds remain unverified (host harness GUI exercised here) |
| Browser/device preview (`features/browser/*`, `features/devices/*`) | `Screen::ThreadDevices` + `fetch_devices`/`open_device`/`close_device`/`device_action`/`device_screenshot` (`mobile/src/lib.rs`), live PNG frame decoded with `decode_png_rgba`, tap/Home/Back/Recents/text controls | Partial | 2026-12-09: unit tests `device_listing_and_input_payloads_match_the_host_contract` and `png_frames_decode_to_rgba_for_the_texture`; WS methods match `device.list/open/close/action` and bearer clients mint a single-use media ticket for `/api/v1/devices/{id}/screenshot`. not navigated in the 2026-12-10 Xvfb run; interactive browser tabs still absent on mobile; MJPEG/H.264, swipe recording, and native Android/iOS builds unverified |
| Usage (`features/usage/UsageRouteScreen.tsx`, limits) | `Screen::Usage` + pure `usage_counts(providers, projects, threads)` (`mobile/src/lib.rs`) plus recorded totals via `fetch_usage_summary` (`server.getUsageSummary` over WS, trailing 92-day window, per-provider input/output/records folded by `parse_usage_summary`) fetched on screen entry/refresh | Partial | Unit tests `usage_counts_tally_threads_by_provider_and_running`, `usage_summary_folds_buckets_per_provider` + WS stub `fetch_usage_summary_posts_window_and_folds_totals` 2026-12-10 (window payload + tag asserted). Gaps: no pricing/limits/reset credits (server records are unpriced; limit sources are the separate Pending row), GUI unverified |
| Workflows (`features/workflows/WorkflowsScreen.tsx`, `WorkflowRunRouteScreen`) | `Screen::Workflows` + `Screen::WorkflowRun` (`mobile/src/app.rs`), `fetch_workflow_definitions`/`fetch_workflow_runs`/`fetch_workflow_questions`/`fetch_workflow_run`/`start_workflow_run`/`answer_workflow_question`/`resume_workflow_run`/`cancel_workflow_run` (`mobile/src/lib.rs`) over `/api/v1/workflows/definitions|runs|questions` | Exercised | Definitions listing existed (files + static-check problems, stale “runs are not executed yet” note). Completed 2026-12-10: the mobile client now drives the server workflow engine end to end — Needs-you questions list, runs list, per-definition Run actions with optional JSON input, and a run detail screen (status, questions with choice buttons and reason, Resume/Cancel, steps, references, child runs). Definitions parse the server's real `name@version` workflow refs (found live: the server emits strings, not objects). Exercised by mobile behavior test `workflow_runs_questions_and_actions_hit_documented_endpoints` (runs/questions/detail parsing incl. choice requireReason flags, start/answer/resume/cancel paths+bearer+bodies) and a Linux Xvfb GUI run (`/home/t3code/workbench-mobilewf-verification/`: connected Projects, Workflows screen with Needs-you + waiting Release v1 run + Definitions/Run, run detail with Ship/Hold choices and steps, tapped Ship and the run completed server-side with `{shipped: v1}`). Stated simplifications: no definition editor on mobile (definitions are authored via web/CLI/API; the mobile client lists, runs and answers); run input is a single optional JSON text field; Android/iOS builds remain unverified (host harness GUI exercised here) |
| Settings stack (`Settings*` in `Stack.tsx`: Environments, Appearance, Language, Keyboard, Voice(+Models), ScheduledTasks(+pickers), ProviderAccounts, Threads, Worktrees, Labs, Maintenance, Notifications, Navigation, ThreadRows, ClientStorage, Diagnostics, About, Legal, Archive, FollowUp/Chat, Usage(+Account), OpenSourceLicenses, Auth/Waitlist, ProjectGrouping/Projects) | `Screen::MobileSettings` root plus Appearance (device theme persisted in `StoredProfile.theme`), Keyboard (shortcut help), Client storage (profile/token/language/theme), Notifications, Scheduled tasks (global list/stop over `GET /api/v1/schedules` + stop POST), Diagnostics, Usage, Archived, Workflows, Connection, provider list and language picker; config via WS `server.getConfig` (`fetch_server_config_summary`) | Partial | 2026-12-10 mobile suite green (52 unit + 12 behavior), including profile round-trip with the new theme field and `schedules_list_and_stop_hit_documented_endpoints`; `server_config_summary_parses_environment_and_settings` and `global_schedules_endpoint_lists_thread_and_project_context` cover config/schedule parsing. GUI exercised on Xvfb `:191` for Connection → Projects → Settings root against a scratch server (`/home/t3code/workbench-notification-verification/mobile-native-settings.png`); the new Appearance/Keyboard/Client-storage screens are below the fold and were not navigated in that run. Gaps: no Voice, ScheduledTasks, ProviderAccounts detail, Threads defaults, Worktrees, Labs, Maintenance, Navigation, ThreadRows, FollowUp/Chat, About/Legal, Auth/Waitlist, project-grouping sections. |
| `ComponentCatalogScreen` (dev) | `Screen::ComponentCatalog` in the mobile host harness (`mobile/src/app.rs`): Settings-root row "Component catalog (dev)" + command-palette entry; showcases this client's own widgets (big_button + secondary button with a click counter, selectable selected/unselected rows, checkbox toggle with state readout, slider with value readout, single-line TextEdit with echo label, ProgressBar bound to the slider, spinner, typography samples incl. error colour) over one outer scroll; no server state | Exercised | Completed 2026-12-12 (batch 23, client-only): mobile suite 81 unit + 18 behavior green. GUI-verified on Xvfb :192 against a scratch server (`/home/t3code/workbench-terminal-verification/batch23-gui/`: Settings root scrolled to the catalog row (04); catalog render (05); both buttons counted (clicks: 2), toggle flipped on, slider 25→65 (06); Feedback/Typography sections with progress bound to the slider (08)). Stated simplifications: dev-only showcase of THIS client's egui widgets (upstream's React design-system catalogue has no one-to-one analogue); the TextEdit exercised focus/render but synthetic XTest keystrokes did not land under Xvfb (same widget class as the thread composer, typing-verified in earlier batches) — recorded, not hidden; Android/iOS builds unverified (host harness GUI exercised here) |
| Agent awareness: notifications/Live Activities (`features/agent-awareness/*`) | `Screen::AgentAwareness` Notifications in the Settings root + `register_agent_awareness_device`/`fetch_agent_awareness_devices`/`fetch_agent_awareness_deliveries`/`fetch_agent_awareness_activity`/`unregister_agent_awareness_device` and deep-link helpers ported from `notificationPayload.ts` (`mobile/src/lib.rs`), over `POST/GET/DELETE /api/v1/agent-awareness/devices`, `GET /agent-awareness/deliveries`, `GET /agent-awareness/activity` (see §4a) | Partial | 2026-12-09: mobile suite 37 unit (incl. `notification_deep_links_match_upstream_payload_rules`, `agent_awareness_registration_shape_and_device_id_are_stable`) + 9 behavior (`agent_awareness_register_deliveries_activity_and_unregister_hit_endpoints` against the stub server: register/list/deliveries/activity/unregister paths + bearer). The consumer is in-app only: this eframe client registers as the local `web` platform and polls the server's persisted inbox. **Not provisioned:** native FCM/APNs (no FCM service account/`google-services`, no APNs auth key, bundle entitlements or background modes), iOS ActivityKit (no widget extension, push-to-start, or remote Live Activity start/update/end — activity push tokens are only stored server-side), and T3 Connect relay enrollment (no Clerk/DPoP tokens, environment credential, or link proof; registration is against this authenticated local server instead). **Delivery was not exercised on physical devices**, and no live external notification was sent (loopback fixtures only). Gaps: OS push and Live Activity rendering, foreground-presentation suppression for the on-screen thread, push-token rotation listeners, and the Android native ongoing-notification module (`androidNotifications.ts`/`T3AgentNotifications`) have no counterpart here. The desktop client now has a Notifications inbox (`ui_awareness_window`, 15 s `GET /api/v1/agent-awareness/deliveries` polling, unread bell, newest alert in the notice line, Open thread) and keeps its window-title approval badge (§2); the desktop inbox was not opened in the 2026-12-10 Xvfb run, so it remains visually unexercised |
| Read-aloud (`features/read-aloud/*`), voice input (`features/voice-input/*`) | — | Pending | No audio features — needs the server speech subsystem (dictation/read-aloud drivers); mobile UI alone would be dead controls (server change named) |
| MCP app fullscreen/sign-in (`features/threads/McpAppFullscreenScreen.tsx`, `McpSignInSheet.tsx`) | — | Pending | No MCP apps on mobile — needs MCP-app hosting server-side (mcpApps.* currently honest unsupported refusals) |
| Handoff/guest-share/link cards (`ThreadHandoff*`, `ThreadGuestShare*`, `LinkRequestCard`) | — | Pending | No handoff/guest UI — handoff needs the peer protocol (server change); guest-share/link cards are client-buildable over the existing guestShare endpoints but were not built in the batch-23 audit (deferred, not blocked) |
| Hardware keyboard/command palette (`features/keyboard/*`) | `handle_hardware_keys`/`show_palette` (`mobile/src/app.rs`): palette toggle + new-task chords resolved from the host's effective keybindings (`GET /api/v1/keybindings`, fetched once per connection; per-command rows replace the hardcoded Ctrl/Cmd+K and Ctrl/Cmd+N fallbacks wholesale, web-palette semantics), Escape closes/goes back. Chord matching follows egui platform-primary semantics (`mod` = Cmd on macOS, Ctrl elsewhere; egui mirrors ctrl into `command` off macOS) | Exercised | Completed 2026-12-12: mobile 78 unit + 17 behavior green (new: effective-list parsing incl. null tolerance, chord parse/label tests). GUI-verified on Xvfb against the 7919 scratch server (`/home/t3code/workbench-terminal-verification/51..63-*.png`: default Ctrl+K opened the palette — first real-keyboard exercise of this surface; an upserted `ctrl+shift+k` override then made Ctrl+K inert and Ctrl+Shift+K open the palette; Ctrl+N still started a new task; Escape closed/went back). Two findings fixed along the way: egui's `command` mirroring made exact-modifier matching never fire on Linux (diagnosed via temporary debug output, now platform-primary matching with tests), and the Settings root had no ScrollArea (rows below the language list were clipped unreachable — wrapped; see the mobile Settings stack row). Stated simplifications: bindings are consumed, not edited, on mobile (customisation happens in web/desktop Settings → Keybindings, whose overrides this client honors); only the palette-toggle and new-task commands execute from the registry (the wider catalogue has no mobile surface); `when` clauses are not evaluated; Android Back integration remains unverified (host harness GUI exercised here) |
| Diagnostics/crash log (`features/diagnostics/*`, `features/observability/*`) | `Screen::Diagnostics` (Settings root entry) + `fetch_process_diagnostics`/`fetch_host_resources` over WS `server.getProcessDiagnostics`/`server.getHostResources`, plus bucketed resource history (`fetch_resource_telemetry_history` over `server.getResourceTelemetryHistory`, 5-min window / 15s buckets) rendered as a CPU sparkline with per-bucket rows (avg/max CPU, peak RSS, process count) under one outer scroll (inner process list height-capped) | Partial | Resource-history slice completed 2026-12-12 (row stays Partial — see blockers): mobile 81 unit + 18 behavior green (new: telemetry-history WS parse incl. null tolerance). GUI-verified on Xvfb against the 7919 scratch server (`/home/t3code/workbench-terminal-verification/93..103-*.png`: first navigation of this screen; with the host admin token in the session store the Host/Server processes sections render and the history sparkline+rows paint from live sampler data, 133 samples retained). **Authorization resolved 2026-12-12 (batch 23, owner-approved minimum widening in `src/ws.rs`):** `server.getProcessDiagnostics` + `server.getResourceTelemetryHistory` moved from administrator-only to the READ tier (`READ_METHODS`, same tier as the neighbouring `server.getHostResources`) — any paired device incl. read-only; `server.signalProcess` moved to the operate tier (off administrator-only, not in READ_METHODS) — operator-paired devices admitted, read-only refused; no new scope, admin tier untouched (`server.getTraceDiagnostics`/`server.getProcessResourceHistory` remain administrator-only; the signal handler itself only ever targets live server descendants via pidfd+start-time match). Proven by `tests/http.rs diagnostics_methods_follow_paired_device_tiers` (read-only: both reads Success, signal Failure 'insufficient scopes'; operator: signal admitted answering signaled:false on a bogus target, trace still refused; tokenless WS handshake refused) and a live GUI run with a normally paired operator phone (`pair create --operator` + redeem; `/home/t3code/workbench-terminal-verification/batch23-gui2/`: Diagnostics loads Host/processes/history with the phone's own credentials, where batch 22 showed 'insufficient scopes'; a read-only paired token re-checked live: read Success, signal refused). Label verdict (batch 23, from the step-3 screenshot question): not a data bug — the Server processes section counts descendants only while history buckets include the server (ring includes the server row); live evidence with a sleep descendant (diagnostics 2 procs/5.3 MiB vs bucket 3 procs/39.6 MiB), labels fixed to say "descendant processes (server itself excluded)" / "procs incl. server" (mobile + web bucket header), GUI-verified in batch23-labels/. Remaining gaps: crash-log viewer/export (no server crash-log route exists — needs a new endpoint, a server decision), Android/iOS builds unverified |
| `apps/mobile-nitro` native modules (Android/iOS) | `android_main`/`workbench_ios_main` entrypoints `mobile/src/lib.rs:882,902` only | Partial | Entrypoints exist; Nitro-equivalent native modules absent |

---

## 4. Server HTTP API — `packages/contracts/src/environmentHttp.ts` (`EnvironmentHttpApi`)

Rust equivalents are the axum routes in `src/server.rs:129 router()`,
`src/panels.rs:32 routes()`, `src/tracker_panel.rs:29 routes()`,
`src/auth.rs:336 routes()`. Paths differ from upstream by design; parity here
means behaviour, not path equality — but the upstream path is the spec.

### 4a. metadata / auth / MCP OAuth / connect / peer-link / webhooks

| Upstream endpoint (group `name`, method+path) | Rust counterpart | Status | Evidence / gap |
|---|---|---|---|
| `metadata.get descriptor` `GET /.well-known/t3/environment` | `GET /.well-known/t3/environment` `environment_descriptor`/`environment_capabilities_value` (`src/auth.rs`), public in guard | Exercised | 2026-12-09: `tests/http.rs environment_descriptor_and_auth_session_match_upstream_contract` (200; `environmentId=local`, non-empty label, platform os/arch + `machine: server`, `serverVersion`, `orchestrationProtocolVersion: 2`, and an upstream-named capability map). Live curl compared against the paired 0.1.15 descriptor: Workbench now advertises the implemented capabilities (connectionProbe, accessTokenRenewal, attachmentUploads + 32 KiB limit, pullRequests/checks, issues, vcsBranchStatus, storage/database, OTLP/secret checks, force stop/stop, serverBrowser, triage, …) and omits unimplemented subsystems (peerLinks, sideChats, mcpApps, self-update, voice, one-time schedules). Gaps: capability list is curated by hand as features land; no `databaseMigration` number |
| `auth.get session` `GET /api/auth/session` | `GET /api/auth/session` `auth_session` (`src/auth.rs`), optional credential via guard `SessionInfo` | Partial | Same test 2026-12-09 (open host `unsafe-no-auth` authenticated; token host unauthenticated 200 `authenticated:false`, bearer `sessionMethod` + 17 grant scopes for admin). DPoP-bound sessions now report `sessionMethod: "dpop-access-token"` and the descriptor advertises it (2026-12-09, `oauth_token_exchange_and_connect_endpoints`). Gaps: two-role device model mapped to upstream scopes (`scopes_for`); no `expiresAt` |
| `auth.post browserSession` `POST /api/auth/browser-session` | `POST /api/auth/browser-session` (`src/auth.rs`: credential → session cookie + `AuthBrowserSessionResult` JSON); form `POST /login` | Partial | Exercised 2026-12-09 by `tests/http.rs browser_session_and_websocket_tickets`. Gaps: no DPoP proof, error shape is our `{error}` not upstream tagged errors |
| `auth.post token` `POST /oauth/token` | `POST /oauth/token` (`src/auth.rs` `oauth_token_exchange`: RFC 8693 token-exchange form, host-token bootstrap or device-token renewal → fresh device session; `src/dpop.rs` verifies ES256 proofs, `dp`+`iat`/`htm`/`htu`/`ath`, 300 s window and persisted `jti` replay marks) | Exercised | `tests/http.rs oauth_token_exchange_and_connect_endpoints`: bootstrap with a proof binds the session (`token_type: DPoP`), that token refuses plain Bearer and a proof from another key, the matching key authenticates (and each proof is single-use), renewal without a proof/wrong key is 401 with `WWW-Authenticate: DPoP algs="ES256"`, matching-key renewal succeeds and keeps scopes, requesting a scope on renewal is 400, invalid subject 401, over-broad bootstrap scope 400. WS rpc tickets are DPoP-bound (see `auth.post webSocketTicketFor`). Typed error bodies are the transport-wide Die-defect difference documented in §5. |
| `auth/dpop.ts` (RFC 9449 proof verification + replay markers) | `src/dpop.rs` (`verify`: single `DPoP` header, `typ=dpop+jwt`/`alg=ES256`/P-256 JWK without private `d`, 300 s iat window, `htm`/`htu` (query/fragment ignored)/`ath`, signature; `Proof { thumbprint, replay_key, expires_at }`); `Auth` guard binds proof-bound sessions, `Store::consume_dpop_replay` records `jti` digests in `dpop_replays` | Partial | Exercised 2026-12-09 by `oauth_token_exchange_and_connect_endpoints` (valid/wrong-key/replayed proofs, Bearer refusal for a bound token, 401 challenge). Gaps: `crit`/`jku` only refused, no key-trust/Connect approval list, replay rows are only pruned on insert (no size cap), WebSocket upgrade proofs not accepted from the `?dpop=` query |
| `auth.post webSocketTicket` `POST /api/auth/websocket-ticket` | `POST /api/auth/websocket-ticket` (`src/auth.rs`: single-use 5-min tickets persisted by digest in `ws_tickets`, bare-path = any use); `/ws` accepts `?ticket=` + `?dpop=` in guard | Exercised | `tests/http.rs browser_session_and_websocket_tickets` (probe via ticket; reuse refused; DPoP-bound rpc proof required) and `websocket_tickets_survive_a_server_restart` (a ticket minted by one Server instance authenticates after a fresh Server over the same database, then remains single-use). |
| `auth.post webSocketTicketFor` `POST /api/auth/websocket-ticket/:use` | `POST /api/auth/websocket-ticket/{use}` (`rpc` or `media`); `/ws` and `/api/preview-stream/ws` consume their corresponding ticket and keep the minting session identity | Exercised | `tests/http.rs browser_session_and_websocket_tickets` covers wrong-use refusal, media upgrade with a read-only device ticket, cross-origin refusal, and invalidation after device revocation, plus a DPoP-bound rpc ticket refusing a missing/wrong-key proof and accepting the matching single-use proof. Media tickets stay unbound by design (upstream only binds `rpc`); `websocket_tickets_survive_a_server_restart` covers persistence. |
| `auth.post pairingCredential` `POST /api/auth/pairing-token` | `POST /api/auth/pairing-token` (`src/auth.rs`: access/scopes → two device grants, capped at caller level, DPoP/peer-link refused) | Partial | Exercised 2026-12-09 by `browser_session_and_websocket_tickets` (mint → redeem round-trip). Gaps: runtime-mode access levels collapse to operator, no DPoP binding, purpose peer-link refused, credential is our pairing code not upstream's format |
| `auth.post revokePairingLink` `POST /api/auth/pairing-links/revoke` | `POST /api/auth/pairing-links/revoke` (`src/auth.rs`, admin-only, `{revoked}`); also `POST /api/v1/auth/pairings/{id}/revoke` | Partial | Exercised 2026-12-09 (revoke → redeem refused). Gaps: ids are our numeric ids as strings |
| `auth.post revokeClient` `POST /api/auth/clients/revoke` | `POST /api/auth/clients/revoke` (`src/auth.rs`, admin-only); also `POST /api/v1/auth/devices/{id}/revoke` | Exercised | `tests/http.rs browser_session_and_websocket_tickets`: revoke-others then the same client revoke returns `{revoked:false}` and the token no longer authenticates. |
| `auth.post approveConnectDevice` `POST /api/auth/connect-devices/approve` | `POST /api/auth/connect-devices/approve` (`src/auth.rs`, administrator-gated: reports whether the pairing link exists — our codes need no pending approval) | Partial | Same test (existing pairing → approved:true, unknown → false). Gap: no Connect-pending state exists to approve |
| `auth.post revokeConnectDevice` `POST /api/auth/connect-devices/revoke` | `POST /api/auth/connect-devices/revoke` (administrator-gated; always `{revoked:false}` — no DPoP proof keys exist to match) | Partial | Same test. Gap: DPoP-bound Connect devices do not exist on this host |
| `auth.post revokeOtherClients` `POST /api/auth/clients/revoke-others` | `POST /api/auth/clients/revoke-others` (`src/auth.rs` → `devices::revoke_all_except`, admin-only, `{revokedCount}`) | Partial | Exercised 2026-12-09 (redeemed device revoked, count ≥ 1). Gap: host-token callers revoke all device sessions (upstream keeps the calling session by construction; ours has no host session id) |
| `mcpOAuth.get protectedResource` `GET /.well-known/oauth-protected-resource` | `GET /.well-known/oauth-protected-resource` (`src/auth.rs`, public; resource and issuer come from the configured public origin or the request origin, matching upstream `McpOAuth.requestUrls`) | Exercised | `tests/http.rs browser_session_and_websocket_tickets`: public 200 document with the request-origin resource, authorization server, scopes, header bearer method and resource name. |
| `mcpOAuth.get mcpProtectedResource` `GET /.well-known/oauth-protected-resource/mcp` | `GET /.well-known/oauth-protected-resource/mcp` (`src/auth.rs`) | Exercised | `tests/http.rs browser_session_and_websocket_tickets`: public 200 document with `resource` ending in `/mcp` and the protected-resource schema fields. |
| `mcpOAuth.get authorizationServer` `GET /.well-known/oauth-authorization-server` | `GET /.well-known/oauth-authorization-server` (`src/auth.rs`: issuer, authorize/token/register/revoke endpoints, code + PKCE S256, none auth method, scopes, iss response support) | Exercised | `tests/http.rs browser_session_and_websocket_tickets`: issuer and token endpoint, `grant_types_supported`, `revocation_endpoint`, and a non-empty `scopes_supported` list. |
| `mcpOAuth.post register` `POST /oauth/mcp/register` | `POST /oauth/mcp/register` (`src/auth.rs` + `oauth_clients` table; RFC 7591 lite validation, 201) | Partial | Exercised 2026-12-09 by `oauth_flow_register_authorize_decide_token_revoke`. Gaps: no metadata beyond name/redirect_uris/software_id, no per-client auth methods beyond `none` |
| `mcpOAuth.get authorize` `GET /oauth/mcp/authorize` | `GET /oauth/mcp/authorize` (`src/auth.rs`: validate → 302 to `/connect-agent?...`; page errors HTML 400, protocol errors redirect with `error=`) | Partial | Exercised 2026-12-09 (302 to approval page). Gaps: hosted approval redirect (T3 Connect) absent, resource indicator ignored |
| `mcpOAuth.post approval` `POST /oauth/mcp/approval` | `POST /oauth/mcp/approval` (`src/auth.rs`: details + CSRF token + oneClickAccess from principal scopes) | Partial | Exercised 2026-12-09. Gaps: runtimeModeCeiling unsupported, approving session is guard principal (no DPoP proof) |
| `mcpOAuth.post decision` `POST /oauth/mcp/decision` | `POST /oauth/mcp/decision` + server-rendered form post at `POST /connect-agent/decision` (`src/auth.rs` `oauth_decide`: deny/pairing-code/browser-session) | Partial | Exercised 2026-12-09 (browser-session approve → code redirect). Gaps: pairing-code path redeems our device codes (upstream MCP approval code format differs), approval codes single-use via device redeem side-effects |
| `mcpOAuth.post token` `POST /oauth/mcp/token` | `POST /oauth/mcp/token` (`src/auth.rs`: form grant, single-use code, PKCE S256, mints device session -> Bearer token) | Partial | Exercised 2026-12-09 (RFC 7636 vector; read-only token reads but cannot write; code reuse refused). Gaps: token is a device session (operator cap), scope string from access level mapping, no DPoP-bound tokens |
| `mcpOAuth.post revoke` `POST /oauth/mcp/revoke` | `POST /oauth/mcp/revoke` (`src/auth.rs`: always 200, deletes session by token digest) | Exercised | `tests/http.rs oauth_flow_register_authorize_decide_token_revoke`: revoke returns 200 and the previously minted token then gets 401. |
| `connect.post linkProof` `POST /api/connect/link-proof` | `POST /api/connect/link-proof` (authenticated; honest 403 — no hosted account/relay mint key to prove against) | Partial | Exercised 2026-12-09 by the connect test (403). Gaps: relay link-proof JWT flow unimplemented (no Connect) |
| `connect.post relayConfig` `POST /api/connect/relay-config` | `POST /api/connect/relay-config` → `{ok:false, endpointRuntimeStatus:null}` (nothing configured) | Partial | Same test. Gaps: managed endpoint runtime (cloudflared) absent |
| `connect.get linkState` `GET /api/connect/link-state` | `GET /api/connect/link-state` (`src/auth.rs`: honestly unlinked; stored preferences + last reachability check from the internal `__connect_preferences` settings key) | Partial | Same test. Gaps: no tunnel hostname/cloud user (never linked) |
| `connect.post checkReachability` `POST /api/connect/reachability` | `POST /api/connect/reachability` → unreachable/`not_linked` with upstream help fields, remembered on link state | Partial | Same test. Gaps: real tunnel probing needs a tunnel |
| `connect.post unlink` `POST /api/connect/unlink` | `POST /api/connect/unlink` → `{ok:true}` and clears the stored reachability (nothing was linked) | Exercised | `tests/http.rs oauth_token_exchange_and_connect_endpoints`: an unlinked host answers `{ok:true}` and the stored reachability state is cleared. Hosted relay unlinking is tracked by the Pending Connect row. |
| `connect.post preferences` `POST /api/connect/preferences` | `POST /api/connect/preferences` persists publish/hold-webhooks flags (internal settings key, stripped from merged ServerSettings) and returns link state | Exercised | Same test: preferences round-trip through link state and are removed from merged ServerSettings. Hosted publishing is tracked by the Pending Connect row. |
| `connect.post liveActivityPreference` `POST /api/connect/live-activity-preference` | `POST /api/connect/live-activity-preference` persists the flag, `{ok:true}`; per-device `liveActivitiesEnabled` is also stored by `POST /api/v1/agent-awareness/devices` | Partial | Same test. Gap: no live activities exist to gate (no ActivityKit surface; activity push tokens are stored but never pushed to) |
| `connect.post health` `POST /api/t3-connect/health` | see `t3MintCredential` row above (same 403 handler); `GET /healthz` remains the local health probe | Partial | See above |
| `connect.post t3MintCredential` `POST /api/t3-connect/mint-credential` | `POST /api/t3-connect/mint-credential` (public; honest 403 relay-not-configured — minting needs the relay mint key from a configured relay) | Partial | Same test (health sibling endpoint also 403; see row below processors) |
| `connect.post health` `POST /api/t3-connect/health` | `POST /api/t3-connect/health` (public; honest 403 — environment health proofs are signed JWTs for a configured relay) | Partial | Same test. Gaps: proof verification + signed health response need relay keys |
| `peerLink.post clientPairing` `POST /api/peer-link/client-pairing` | `POST /pair` redeem (partial analogue) | Partial | Device pairing ≠ peer-link client pairing |
| `webhooks.*` `POST/PUT/PATCH/GET /api/hooks/:hookId/:token` (`WEBHOOK_PATH`) | `ANY /api/hooks/{hook_id}/{token}` (`src/server.rs` `webhook_hook`: token check, 1MiB cap, dedupe by delivery header/body hash, `{{body}}` template, dispatch via `App::send`, outcomes recorded + `x-t3-hook-outcome` header) | Partial | Exercised 2026-12-09 by `webhook_delivery_verifies_token_records_and_dedupes` (accepted→dispatch_failed recording, wrong-token 404, disabled 409, oversize 413). Gaps: no signature verification (signature-configured schedules refused at upsert), no relay proofs, no filters/coalescing/rate limits, workflow `wf-` hooks land with the workflow engine (2026-12-09; invoked from the same route: token check, 1 MiB cap, delivery-header dedupe, 60/min hook limit — see §5e), dedupe only matches previously-accepted deliveries for schedules |

### 4b. orchestration / projects / pull-requests HTTP

| Upstream endpoint | Rust counterpart | Status | Evidence / gap |
|---|---|---|---|
| `orchestration.get shellSnapshot` `GET /api/orchestration/shell` | `GET /api/orchestration/shell` `orchestration_shell_snapshot` (`src/server.rs`), protocol header enforced | Partial | Exercised 2026-12-09 by `tests/http.rs orchestration_shell_snapshot_lists_threads_projects_and_runs` (schemaVersion 1, projects/threads/archivedThreads, run ids, latest message/user timestamps, counts). Gaps: `resumeFrom` replay + compact-wire (`compactShell`/`idTable`) not implemented (full snapshot always returned, which the success union allows); `pendingRuntimeRequest` always null (approvals proxy via `/api/v1` snapshot) |
| `orchestration.get threadSnapshot` `GET /api/orchestration/threads/:threadId` | `GET /api/orchestration/threads/{thread_id}` `orchestration_thread_snapshot` (`src/server.rs`), protocol header `x-t3-orchestration-protocol: 2` enforced; also `GET /api/v1/threads/{id}` | Partial | Upstream-shaped projection (`thread`/`messages`/`turnItems`/`visibleTurnItems`) exercised 2026-12-09 by `tests/http.rs orchestration_http_transcript_bounded_and_history_page_over_store`. Gaps: runs/attempts/nodes/provider arrays empty (upstream `OrchestrationV2Run` needs `userMessageId`, not stored), thread timestamps derived from messages, `snapshotSequence` = max message id |
| `orchestration.get threadTranscript` `GET /api/orchestration/threads/:threadId/transcript` | `GET /api/orchestration/threads/{thread_id}/transcript` `orchestration_thread_transcript` (`src/server.rs`); HTML at `GET /transcript/{id}` | Partial | Same test 2026-12-09 (61 projected items: user/assistant messages + tool line as system notification). Gaps: no provider turn/tool-call item fidelity, notifications are approximations |
| `orchestration.get threadBoundedSnapshot` `GET /api/orchestration/threads/:threadId/bounded` | `GET /api/orchestration/threads/{thread_id}/bounded` `orchestration_thread_bounded` (`src/server.rs`) | Partial | Same test (latest-50 window, `historyCursor`/`hasMoreHistory`). Gaps: `deferWork`/`deferTurns`/compaction query options ignored (no deferred-work model), `idTable` wire compaction omitted |
| `orchestration.get threadHistoryPage` `GET /api/orchestration/threads/:threadId/history` | `GET /api/orchestration/threads/{thread_id}/history` `orchestration_thread_history` (`src/server.rs`) | Partial | Same test (cursor paging to first message, missing cursor 400). Gaps: cursor is a message id (upstream opaque), `view`/`detach`/deferred-turn semantics not implemented |
| `projects.get snapshot` `GET /api/projects` | `GET /api/projects` (`src/server.rs` `projects_snapshot_json` → `{projects, updatedAt}` from the same project values as the WS surface); also `GET /api/v1/projects` | Exercised | `tests/http.rs browser_forms_round_trip_to_json_and_escape_workspace_content` (id/name/raw path with spaces and `&`) and `projects_http_snapshot_and_mutation_match_the_ws_surface` (`/api/projects` lists the created project with `updatedAt`). |
| `projects.post mutate` `POST /api/projects/mutate` | `POST /api/projects/mutate` (`src/server.rs` → the same `ws::projects_mutate` core: full create/update/delete, soft delete with tombstone receipts); also `POST /api/v1/projects`, `POST /project` | Exercised | 2026-12-10 `tests/http.rs projects_mutate_update_persists_all_fields_and_timestamps` (create with legacy-`provider` model selection decoded to `{instanceId,model}`, scripts, tracked folders, real `createdAt == updatedAt`, git-remote `repositoryIdentity`, discovered favicon; update of pin/archive/autoPull/env-mode/icon/favicon; null-clearing with favicon fallback; refusals for bad script id, 3-grapheme monogram, relative/self/missing tracked folders; `commandId` replay returns the first receipt; soft delete receipt `deletedAt == updatedAt`) plus `projects_http_snapshot_and_mutation_match_the_ws_surface`, and a scratch-binary HTTP run 2026-12-10 (`/home/t3code/workbench-project-verification/`). Client-supplied `projectId` is not honoured — ids are server-assigned (single-environment server; clients treat ids as opaque) |
| `pullRequests.post diff` `POST /api/pull-requests/diff` | `POST /api/pull-requests/diff` (`src/server.rs` → `ws::pull_requests_diff` → `forge::pr_diff_patch`: 100-file pages via the REST files endpoint, optional single-path filter, `nextCursor` paging, `truncated` when a file carries no patch) | Exercised | 2026-12-10 `tests/http.rs pull_requests_detail_checks_and_diff_file_contents_with_fixture_gh` (patch page contains both file patches, binary file without a patch reports `truncated:true`, no next cursor on a partial page). GitHub provider path; other providers refuse at identity resolution, as upstream gates the route on provider diff capability |

### 4c. voice HTTP group (`EnvironmentVoiceHttpApi`, ~35 endpoints) — honest unavailable surface

Rust: `src/voice.rs` routes (authenticated like upstream; body-capped
transcribe reads are not specially limited beyond axum defaults). No
speech engine or models exist on this host, so status/catalog
endpoints return upstream's unsupported/empty shapes and
engine-needing actions refuse with 501 `{error}` (typed
Speech*Error/CloudSpeechError unions are not reproduced — Die-style
JSON errors, as elsewhere). Settings → Voice renders the same state.

| Upstream endpoint | Rust | Status |
|---|---|---|
| `GET /api/voice/synthesis/:provider/models` | `GET …/synthesis/{provider}/models` → upstream EMPTY catalog (provider validated against xai/openrouter/elevenlabs/local) | Partial | Exercised 2026-12-09 by `tests/http.rs voice_endpoints_report_unsupported_and_store_keys` (local catalog empty; bogus provider 400). Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `POST /api/voice/synthesis/:provider/stream` | 501 refusal | Partial | Same test (action refusals). Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `POST /api/voice/synthesis/timings` | → `{words:[], done:true}` for every token (upstream's expired-token answer; no synthesis ever starts here) | Partial | Same test. Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `POST /api/voice/synthesis/math` | → `{words:[null,…]}` per formula (schema's read-as-TeX fallback; no Speech Rule Engine) | Partial | Same test. Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `POST /api/voice/synthesis/local/prepare` | 501 refusal | Partial | Same test (action refusals). Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `POST /api/voice/synthesis/local/models/download` | 501 refusal | Partial | Same test. Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `POST /api/voice/synthesis/local/models/cancel` | → empty catalog (nothing downloading) | Partial | Same test (catalog routes). Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `POST /api/voice/synthesis/local/models/link` | validates path exists → empty catalog (nothing linkable without engines) | Partial | Implementation only; happy path not separately asserted. Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `POST /api/voice/synthesis/local/models/remove` | → empty catalog | Partial | Same test (catalog routes). Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `GET /api/voice/cloud/keys` | → presence booleans from `cloudSpeechCredentials` settings (values never returned) | Partial | Same test (set → present → clear). Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `POST /api/voice/cloud/:provider/key` | stores/clears the credential in server settings (string/null only; secret references refused) | Partial | Same test. Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `POST /api/voice/cloud/openrouter/sign-in` | 501 refusal | Partial | Same test (action refusals). Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `POST /api/voice/cloud/openrouter/sign-in/code` | 501 refusal | Partial | Same test. Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `POST /api/voice/cloud/openrouter/sign-in/status` | → `{status:"unavailable"}` | Partial | Same test. Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `GET /api/voice/cloud/openrouter/callback` | 501 text refusal (whitelisted like upstream's unauthenticated callback) | Partial | Implementation only. Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `GET /api/voice/cloud/openrouter/models` | → `{models:[]}` (no live OpenRouter catalog fetch) | Partial | Implementation only. Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `POST /api/voice/cloud/:provider/transcribe` | 501 refusal | Partial | Same test (transcribe refusal via /api/voice/transcribe). Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `GET /api/voice/status` | → `{supported:false, reason}` (upstream unsupported variant) | Partial | Same test. Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `POST /api/voice/models/prepare` | 501 refusal | Partial | Same test. Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `POST /api/voice/models/unload` | 200 no-op (nothing is ever loaded; upstream success is Void) | Partial | Same test. Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `GET /api/voice/models` | → `{models:[]}` | Partial | Same test. Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `POST /api/voice/models/download` | 501 refusal | Partial | Same test. Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `POST /api/voice/models/select` | 501 refusal | Partial | Same test (action refusals). Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `POST /api/voice/models/cancel` | → `{models:[]}` | Partial | Same test (catalog routes). Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `POST /api/voice/models/remove` | → `{models:[]}` | Partial | Same test. Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `POST /api/voice/models/link` | validates path exists → `{models:[]}` | Partial | Implementation only. Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `POST /api/voice/acceleration` | validates literal, persists `speechAcceleration`, returns unsupported status | Partial | Same test (bogus 400, cpu persisted + unsupported). Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `POST /api/voice/model-unload-timeout` | validates literal, persists `speechModelUnloadTimeout`, returns unsupported status | Partial | Implementation only. Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `POST /api/voice/transcribe` | 501 refusal | Partial | Same test. Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
| `POST /api/voice/post-process` | 501 refusal (no text-generation backend; input is never silently echoed as processed) | Partial | Same test. Gaps: no engine/models/providers behind any of it; typed speech errors not reproduced |
### 4d. Rust-only HTTP surface (no upstream counterpart — keep for Workbench, not parity)

`GET /healthz`, `GET /workbench.css`, form routes (`/project`, `/thread`,
`/thread/{id}/send|delegate|queue/...|cancel|approval|archive|pin|restore|
settings`, `/search`), panel routes (`/thread/{id}/files|git|preview*|
schedules|source-control*|terminal*`), `/access*`, `/issues*` forms,
`/api/v1/search`, `/api/v1/threads/{id}/events` (SSE),
`/api/v1/threads/{id}/terminal/events` (SSE), `/api/v1/issue-trackers*`,
`/workflows*` forms + `/api/v1/workflows/definitions*` JSON (form/JSON
analogues of the §5e WS definitions methods, same core in `src/workflows.rs`),
`/mcp` (see §7). Listed here so future parity work doesn't mistake them for
upstream endpoints.

---

## 5. WebSocket RPC — `WS_METHODS` + `ORCHESTRATION_V2_WS_METHODS` (`/ws`)

Rust now has a `/ws` RPC transport (`src/ws.rs`, axum `ws`): whole-frame
JSON Effect-RPC envelopes (`Request`/`Exit`/`Chunk`/`Ping`/`Pong`/`Ack`/
`Interrupt`), `?orchestrationProtocol=2` required (426 JSON otherwise,
upstream-shaped), guard cookie/bearer auth + read-only scope gating.
Implemented methods (2026-12-09): `server.probe`,
`orchestration.getThreadProjection`, `orchestration.subscribeThread`,
`orchestration.subscribeShell`, `orchestration.launchThread`,
`orchestration.dispatchCommand` (subset, see §5h) — exercised by
`tests/http.rs websocket_rpc_probe_projection_subscribe_and_launch` over a
real socket. All other methods answer an upstream-style
`Unknown request tag` Die defect. Typed error schemas are not reproduced
(errors are Die defects carrying the message); streams resend full
snapshots instead of domain events/patches. Method strings are the raw
`WS_METHODS` values (`rpc.ts:519`).

### 5a. projects / filesystem / workspace / assets / attachments

| WS method | Rust analogue | Status |
|---|---|---|
| `projects.listEntries` | WS `projects.listEntries` (`src/ws.rs` → `workspace::list_entries`: bounded at 10k with `truncated`, children labelled `ignored:true` from `git status --ignored=matching` including wholly ignored folders); also `GET /api/v1/threads/{id}/files` | Exercised | `tests/http.rs projects_list_entries_labels_ignored_paths_and_truncates`: a directory ignoring `*.log` and `node_modules/` marks both entries ignored while a normal file is unlabelled, and listing a 10,001-file folder returns 10,000 entries with `truncated:true`. |
| `projects.listIgnoredFiles` | WS `projects.listIgnoredFiles` (`src/ws.rs` → `git ls-files --others --ignored --exclude-standard`, query filter, 500 cap, stat byte length; wholly ignored folders are dropped in favour of direct ignored files) | Exercised | `tests/http.rs projects_list_ignored_files_skips_wholly_ignored_folders`: a repo ignoring `*.log` and `node_modules/` returns only `ignored.log` with its byte length, excludes `node_modules/pkg.js`, and a case-insensitive query narrows to the same entry. |
| `projects.readFile` | WS `projects.readFile` (`src/ws.rs` → `workspace::read_project_file`, incl. `allowMissing`; reads up to 1 MiB with `truncated` + full `byteLength`, flags symlinks that leave the workspace `readOnly`, refuses binary/non-UTF-8); also files panel | Exercised | `tests/http.rs projects_read_file_truncates_and_marks_outside_symlinks_read_only`: a small file reports its size and writability, a 1.5 MB file returns 1 MiB with `truncated:true` and the full byte length, an outside symlink reads with `readOnly:true`, a binary file is refused, and `allowMissing` returns `exists:false`. |
| `projects.searchContents` | WS `projects.searchContents` (`src/ws.rs` over Git's indexed files: regex via `regex-automata` with case/whole-word options and literal fallback, UTF-16 `matchRanges`, ignored trees excluded, same shape as the messages search); also `GET /api/v1/search` (thread messages) | Exercised | `tests/http.rs projects_search_contents_supports_regex_unicode_ranges_and_gitignore`: literal hits skip `node_modules`, `n[a-z]+dle` matches two lines, a whole-word search reports UTF-16 ranges (`start:2` after `é `), and an invalid regex succeeds with `regexFallbackError` and literal matching. |
| `projects.searchEntries` | WS `projects.searchEntries` (`src/ws.rs` over `git ls-files --cached --others --exclude-standard`: tracked+untracked non-ignored paths and their folders, substring then fuzzy subsequence ranking, kind and `imageOnly` filters, limit + `truncated`) | Exercised | `tests/http.rs projects_search_entries_uses_the_git_index_fuzzy_and_images`: fuzzy `mnr` finds `src/main.rs`, an empty query with `kind:"directory"` returns `src`/`assets` but not ignored `node_modules`, `imageOnly` returns the PNG, an ignored filename finds nothing, and `limit:1` reports truncation. |
| `projects.writeFile` | WS `projects.writeFile` (`src/ws.rs` → `workspace::write_new`: temp+rename, creates missing parent directories, preserves an existing UTF-8 BOM, refuses traversal/symlink targets); also `POST /api/v1/threads/{id}/files` (revision-checked) | Exercised | `tests/http.rs projects_write_file_creates_parents_and_keeps_a_bom`: a nested new path is created with its parents, a BOM-prefixed file keeps the BOM after an edit, and a `..` path is refused without writing outside the workspace. The revision precondition lives on the HTTP file route, not the upstream RPC contract. |
| `projects.mutate` | WS `projects.mutate` (`src/ws.rs` `projects_mutate` + validators, `src/store.rs` `create_project_full`/`update_project_full` tri-state patch with real timestamps, soft delete, `project_commands` idempotency ledger); `POST /api/v1/projects` | Exercised | 2026-12-10 `tests/http.rs projects_mutate_update_persists_all_fields_and_timestamps` (every update field on the shared core: model/icon/scripts/`trackedFolders`+`trackFolders`/`untrackFolders`/pin/archive/autoPull/env-mode/favicon, repeat-pin keeps the original `pinnedAt`, settings dual-write into `projectSettingsOverrides`), the WS create→update→delete in `websocket_rpc_probe_projection_subscribe_and_launch`, and `projects_mutate_force_delete_cascades_threads` (non-force refused while threads exist; `force:true` cascades). Server-assigned ids as on the HTTP row |
| `projects.ensureScratch` | WS `projects.ensureScratch` (`src/ws.rs`: find-or-create the "No project" record at `<data>/scratch`) | Exercised | Exercised 2026-12-09 over a real websocket (idempotent repeated call returns the same project id). Upstream's scratch project is also a plain managed folder, not a repository. |
| `projects.createNew` | WS `projects.createNew` (`src/ws.rs`: slug directory under `<data>/new-projects/`, git init + seed README commit, register project; `commitError` on a failed seed) | Exercised | Exercised 2026-12-09 over a real websocket (README seeded on disk, project registered). The RPC contract only carries `name`; directory naming and the initial commit are server-managed like upstream. |
| `projects.createFromThread` | WS `projects.createFromThread` (`src/ws.rs`: reuse a project already at the thread cwd (raw or canonical) or register that existing folder under the thread title) | Exercised | Exercised 2026-12-09 over a real websocket. The RPC input carries only `threadId`; registering the thread's existing checkout is the whole contract, with no template or clone step. |
| `threads.moveWorkspace` | WS `threads.moveWorkspace` (`src/ws.rs` → `store::update_thread_workspace`; the contract's project/scratch/directory/project-directory targets, idle-only) | Exercised | Exercised 2026-12-09 over a real websocket (project + directory moves). `ThreadWorkspaceDestination` has no worktree variant, so existing-directory resolution and the idle guard are the full contract. |
| `shell.openInEditor` | WS `shell.openInEditor` (`src/ws.rs`: upstream EDITORS table, PATH-resolved binary, detached spawn, goto/line-column/direct styles) | Exercised | 2026-12-09 missing-editor defect path plus 2026-12-10 `tests/http.rs open_in_editor_launches_stub_editors_with_upstream_argv` (stub `code`/`zed`/`idea`/`cursor` first on PATH: `--goto file:3:7`, zed direct `file:3:7`, JetBrains `--line 3 --column 7 file`, cursor `--classic --goto …` argv captured; unknown editor defects; `server.getConfig` lists the stubbed editors in `availableEditors`). JetBrains remote/project semantics approximated; file-manager is xdg-open only (the Linux behaviour) |
| `filesystem.browse` | WS `filesystem.browse` (`src/ws.rs`: folder-picker semantics — only directories and symlinks resolving to a directory, case-insensitive partial prefix, hidden names only for an explicit `.` or trailing separator, trailing-whitespace names skipped, `~` expanded, cwd-anchored relatives, numeric-aware sort) | Exercised | `tests/http.rs filesystem_browse_lists_folders_naturally_and_filters_hidden`: a trailing-separator browse lists `.hidden`, `Dir2`, `dir10`, and a symlink-to-directory in natural order, a `d` prefix matches both cases, and `.h` exposes the hidden folder. Typed error bodies are the transport-wide Die-defect difference documented in §5. |
| `workspace.listFolders` | WS `workspace.listFolders` (`src/ws.rs`: merged tracked folders, discovered-first then added, classified git/plain/missing with `hasCommits`; the project root itself is not an entry) | Exercised | 2026-12-10 `tests/http.rs workspace_list_folders_reports_whether_git_folders_have_commits` (no root entry; empty child repo reports `hasCommits:false`) and the `websocket_rpc_probe_projection_subscribe_and_launch` call (plain project with no folders → empty list, no root entry) |
| `workspace.scanFolders` | WS `workspace.scanFolders` (`src/ws.rs`: one level of child directories with `isGitRepository`, or the explicit `.code-workspace` folder list) | Exercised | Exercised 2026-12-09 over a real websocket (git root detection). Upstream's `child` source is also one level under the scanned folder; no recursive scan is part of the contract. |
| `workspace.taskFolder` | WS `workspace.taskFolder` (`src/ws.rs` `find_task_folder` over the `task_folders` store table: longest containing root by named then canonical path; task folders are recorded at worktree creation in `vcs.createWorktree`/`App::worktree`) | Exercised | 2026-12-10 `tests/http.rs task_folder_add_repository_creates_multi_repo_worktrees` (null for a plain checkout; non-null after `vcs.createWorktree` on a project with a tracked sibling repo, with the mapped repository `worktreePath` checked out on the thread branch) |
| `workspace.addTaskFolderRepository` | WS `workspace.addTaskFolderRepository` (`src/ws.rs`: tracked/git/not-submodule/already-added/anchor/occupied refusals in upstream order, branch from the thread checkout, worktree creation, persisted record; rolls the checkout back if persistence fails) | Exercised | Same 2026-12-10 test: a repo tracked after layout is added live at the mapped path on `feature-x`, already-added and untracked repositories are refused. Projects declaring a `t3.json` `worktreeLayout.create` keep the single-checkout layout here (layout execution is the separate `workspace.layoutCommands` gap) |
| `workspace.layoutCommands` | WS (`src/ws.rs`: project's `t3.json` `worktreeLayout` create/remove texts + approval by SHA-256 of exact text) | Partial | Exercised 2026-12-09 by `tests/http.rs ws_sweep_setup_layout_preview_stacked_action_and_streams` (empty without t3.json, unapproved after, approved after approve, text change revokes). Gaps: layout commands are never *executed* here (worktree creation does not run them; upstream TaskFolders does) |
| `workspace.approveLayoutCommands` | WS (`src/ws.rs` → `store::set_layout_command_approval` in `layout_command_approvals`; null withdraws) | Partial | Same test (approve + withdraw round-trips). Gaps as layoutCommands execution |
| `filesystem.getMetadata` | WS `filesystem.getMetadata` (`src/ws.rs`: batch stat, null for missing, extension-based `mimeType` for common text/image/audio/video/document types) | Exercised | `tests/http.rs websocket_rpc_probe_projection_subscribe_and_launch`: a real `.txt` returns `{kind: file, byteLength > 0, mimeType: text/plain}` and a missing path returns null. |
| `agentSessions.scan` | WS `agentSessions.scan` and `/welcome?scan=true` (`ws::scan_agent_histories`: Claude, dated Codex and Pi (`pi_sessions_root`: `PI_CODING_AGENT_SESSION_DIR`/`PI_CODING_AGENT_DIR` overrides) JSONL grouping) | Partial | Exercised 2026-12-09 over a real websocket and by `agent_history_discovery_includes_dated_codex_and_claude_sessions` (extended 2026-12-10 with a Pi fixture: sources `[claudeAgent, codex, pi]`, count 3). Cwd scan still bounded to 40 lines/1 MiB per file and candidate titles are directory basenames |
| `agentSessions.import` | WS (`src/ws.rs` `agent_sessions_import`: project must exist + optional workspace-root match; Claude (`~/.claude/projects/*/*.jsonl`) and Codex (`~/.codex/sessions/**/*.jsonl`) files whose cwd matches become threads with parsed user/assistant messages + stored session ids, already-imported skipped; sqlite backup import via `src/import_t3.rs` remains) | Partial | Exercised 2026-12-09 by `tests/http.rs ws_sweep_peer_handoff_relay_clone_and_session_import` (2 imported with message texts + session ids, re-import skips both, root-mismatch and unknown-project refused). Pi import landed 2026-12-10 (`pi_session_messages` active-branch walk, header session id, latest `session_info` title; unit-tested alongside the scan fixture). Gaps: message text truncated at 100k chars/file reads capped at 8MiB, tool/system turns dropped |
| `assets.createUrl` | WS (`src/ws.rs` → `src/assets.rs` signed URLs: HMAC payload over absolute path + expiry under a per-install key in the data dir; `workspace-file`/`media-file`/`draft-workspace-file` resolved inside their roots with traversal checks, `attachment` from the upload store, `project-favicon` by candidate search; served at `GET /api/assets/{key}/{token}` behind the guard whitelist) | Partial | Exercised 2026-12-09 by `tests/http.rs assets_signed_urls_uploads_and_persisted_chat_images` (mint → serve bytes → tampered signature 403; traversal and unsupported-kind refusals). Gaps: tool-output-image/native-app-icon/environment-theme/github-media resources unsupported, no image-dimension decoding, 1h TTL chosen here (upstream TTL unverified), served HTML CSP is our own sandboxing |
| `assets.persistChatAttachments` | WS (`src/ws.rs`: validates thread/message, decodes base64 data-URLs with upstream size/count caps, stores under `<data>/chat-attachments/{thread}/{message}/`) | Partial | Same test (stored bytes + descriptor; unknown message refused). Gaps: persisted images are not fed to providers (image attachments remain unsupported in send paths, §6) |
| `attachments.createUploadUrl` | WS (`src/ws.rs` → `assets::mint_upload_url`: image mime/size rules ported (gif/jpeg/png/webp ≤10MiB), file ≤50MiB, 10-min signed upload URL; `PUT|POST /api/attachments/upload/{token}` stores bytes + metadata) | Partial | Same test (mime refusal, mint → PUT → stored size). Gaps: uploads are fetchable only as assets (no provider consumption) |
| `attachments.delete` | WS (`src/ws.rs` → removes the upload dir and every persisted chat image with that id across threads/messages; idempotent) | Exercised | `tests/http.rs assets_signed_urls_uploads_and_persisted_chat_images`: deleting an upload makes its later `createUrl` report not found; the same test deletes a persisted chat attachment by id and the stored file disappears. |

### 5b. MCP apps / provider auth+install / feedback

| WS method | Rust analogue | Status |
|---|---|---|
| `mcpApps.callTool` | WS honest defect (`src/ws.rs`: target+name+arguments validation, then "MCP apps are not hosted on this server") | Partial | Exercised 2026-12-09 by `tests/http.rs ws_sweep_peer_handoff_relay_clone_and_session_import` |
| `mcpApps.toolInfo` | WS honest defect (same) | Partial | Implemented alongside callTool |
| `mcpApps.readResource` | WS honest defect (same) | Partial | Implemented alongside callTool |
| `mcpApps.updateModelContext` | WS honest defect (same) | Partial | Implemented alongside callTool |
| `provider.uploadFeedback` | WS (`src/ws.rs`: validates thread, persists `{feedbackId, threadId, provider, reason, submittedAt}` JSON under `<data>/feedback/`, returns `{feedbackId}`) | Partial | Exercised 2026-12-09 by `tests/http.rs provider_setup_states_feedback_and_acp_prepare_uninstall` (file on disk matches returned id). Gaps: local persistence only — upstream uploads to the provider; no external transmission here |
| `provider.mcpSignIn.start` | WS honest defect (`src/ws.rs`: field validation, then "MCP sign-in is not supported on this server" — no MCP client sessions exist) | Partial | Same test. Gaps: agent MCP-server OAuth sign-in flows unimplemented |
| `mcpGateway.servers` | WS `mcpGateway.servers` (`src/ws.rs`: stored `mcpGatewayEnabled` + empty servers); `/mcp` discovery | Partial | Exercised 2026-12-09 over a real websocket. Gaps: no gateway accounts/sign-in state, servers always empty (no gateway registry exists) |
| `mcpGateway.serverIcons` | WS `mcpGateway.serverIcons` (`src/ws.rs` → empty icons record) | Partial | Exercised 2026-12-09 over a real websocket. Gap: no gateway servers exist to iconify (sign-in flows unimplemented) |
| `mcpGateway.signIn.start` | WS honest defect (no gateway accounts exist) | Partial | Same test (start refused) |
| `mcpGateway.signIn.complete` | WS honest defect (same) | Partial | Implemented alongside start |
| `mcpGateway.signOut` | WS (`src/ws.rs` → Void success; nothing is ever signed in, so sign-out is a truthful no-op) | Partial | Same test |
| `provider.mcpSignIn.complete` | WS honest defect (same as start) | Partial | Implemented alongside start; not separately asserted |
| `provider.auth.start` | WS honest defect (`src/ws.rs`: catalog-validated instance, then "sign in with the provider CLI on the host" — flows are never run by this server, per README) | Partial | Exercised 2026-12-09 by the provider-setup test |
| `provider.auth.respond` | WS honest defect (no flow in progress) | Partial | Implemented alongside start |
| `provider.auth.complete` | WS honest defect (same) | Partial | Implemented alongside start |
| `provider.auth.cancel` | WS honest defect (same) | Partial | Implemented alongside start |
| `provider.auth.removeMethod` | WS honest defect (host CLI credentials cannot be removed here) | Partial | Implemented alongside start |
| `provider.auth.logout` | WS honest defect (same) | Partial | Same test |
| `provider.auth.subscribe` | WS stream (`src/ws.rs`: idle state with host credential-file detection for codex/claude/opencode + the CLI sign-in method) | Partial | The provider setup test checks the CLI method and the idle message both with and without inherited host credentials. Gaps: detection is presence-only (no account email/expiry), other providers always report none found |
| `provider.consumeResetCredit` | WS honest defect ("no usage-limit sources are configured") | Partial | Same test. Gaps: usage-limit sources/pooled accounts unimplemented (§9) |
| `provider.chatgpt.reconnect-profile` | WS (`src/ws.rs` → `null` profile; no ChatGPT profile store exists) | Partial | Same test |
| `provider.chatgpt.import-profile` | WS honest defect (profile import unsupported) | Partial | Implemented alongside |
| `provider.chatgpt.handoff.subscribe` | WS stream honest defect after field validation (Die frame) | Partial | Implemented alongside |
| `provider.install.subscribe` | WS stream (`src/ws.rs`: idle install state from the provider catalog — executable/source when present, `canRemove:false` since nothing is managed here) | Partial | Exercised 2026-12-09 by the provider-setup test (codex state chunk; bogus instance Die). Gaps: no managed installs to report (ACP-prepared agents are separate, §5d) |
| `provider.install.start` | WS (`src/ws.rs`: returns the idle state when already installed; honest defect when not — installs never run from the server) | Partial | Implemented alongside subscribe (available-branch unasserted on this host where codex is off-PATH) |
| `provider.install.cancel` | WS (returns current idle install state; nothing can be running) | Partial | Implemented alongside subscribe |
| `provider.install.remove` | WS honest defect (nothing installed by Workbench; remove the CLI manually) | Partial | Implemented alongside subscribe |

### 5c. VCS / git / review / terminal / preview / device

| WS method | Rust analogue | Status |
|---|---|---|
| `vcs.pull` | WS `vcs.pull` (`src/ws.rs` → `workspace::pull`: `git pull --ff-only` on the current branch, upstream from the tracking ref or the configured branch remote/merge, status from HEAD movement, detached HEAD and missing upstream are defects); git panel actions | Exercised | `tests/http.rs vcs_pull_fast_forwards_and_reports_the_upstream`: a branch advanced on a bare origin pulls to the remote HEAD with `status:"pulled"` and `upstreamRef:"origin/main"`, a second call is `skipped_up_to_date`, detached HEAD and a local branch with no upstream are refused. |
| `vcs.refreshStatus` | WS `vcs.refreshStatus` (`src/ws.rs` → `workspace::status_detail` + `workspace::refs_snapshot`: porcelain + numstat + ahead/behind, branch PR resolved via `list_forge_prs`, `sourceControlProvider` from `forge_identity` (`source_control_provider_value`), `refsDigest` = sha256 of the refs snapshot sliced to 32 hex chars included on both full and `omitResult` replies); `GET /api/v1/threads/{id}/git` | Exercised | 2026-12-09 dirty-repo read plus 2026-12-10 `tests/http.rs vcs_refresh_status_resolves_branch_pr_provider_and_refs_digest` (fixture `gh pr list`: current branch `fix/frob` resolves PR #42 open/not-draft with head/base refs, provider `{github, GitHub, https://github.com}`, digest stable across reads and changes after `git branch` moves refs, `omitResult` keeps the digest without the body, non-repo answers `isRepo:false` with null PR and no provider/digest). The `subscribeVcsStatus` stream's remote half still reports `pr: null` (its own row) |
| `vcs.listRefs` | WS `vcs.listRefs` (`src/ws.rs` → `workspace::list_refs`: for-each-ref + worktree map, query/cursor/limit, `refKind`, `includeMatchingRemoteRefs`; `refresh` fetches/prunes remotes; `isAtRepositoryRoot` compares physical paths); git panel | Exercised | `tests/http.rs vcs_list_refs_refreshes_remotes_and_reports_root`: a clone with a bare origin gains a branch pushed from elsewhere only after `refresh:true`; the same call reports `isAtRepositoryRoot:true` at the root and `false` from a nested directory, and query/limit/cursor page over the same list. |
| `vcs.createWorktree` | WS `vcs.createWorktree` (`src/ws.rs` → `workspace::worktree` under managed worktrees dir; optional `baseRefName` starts a new branch from that ref); thread branch→worktree | Exercised | `tests/http.rs vcs_create_worktree_honors_the_requested_base`: a repo with two commits, `newRefName: from-base`, `baseRefName: base-tag` creates a worktree whose HEAD is the tagged base commit. Multi-repo task folders are a separate feature (`workspace.addTaskFolderRepository`, still Pending). |
| `vcs.removeWorktree` | WS `vcs.removeWorktree` (`src/ws.rs` → `git worktree remove [--force]`) | Exercised | 2026-12-10 `tests/http.rs vcs_remove_worktree_over_websocket_removes_the_checkout`: real git repo + `git worktree add`, WS call returns `Success null`, and the checkout directory is gone. |
| `vcs.createRef` | WS `vcs.createRef` (`src/ws.rs` → `git branch` [+checkout]) | Exercised | `tests/http.rs websocket_rpc_probe_projection_subscribe_and_launch`: creates `ws-test-branch` from HEAD with `switchRef:true` and the reply names the branch; upstream's `VcsCreateRefInput` has no start-point field, so HEAD is the contract. |
| `vcs.switchRef` | WS `vcs.switchRef` (`src/ws.rs` → `git checkout`, reply names the now-current branch) | Exercised | `tests/http.rs vcs_switch_ref_refuses_dirty_conflicts_and_init_creates_a_repo`: a dirty file that differs between branches makes the switch fail with the git defect, and after cleaning the same call succeeds and reports the new branch. |
| `vcs.init` | WS `vcs.init` (`src/ws.rs` → `git init` in cwd, creating it; only git/unknown kinds accepted) | Exercised | `tests/http.rs vcs_switch_ref_refuses_dirty_conflicts_and_init_creates_a_repo`: `kind:"git"` creates a fresh repository (`.git` exists, `Success null`), while `kind:"jj"` is refused as unsupported. |
| `git.runStackedAction` | WS stream (`src/ws.rs` `git_stacked_action_stream`: action_started/phase_started/action_finished|failed events over `workspace::stage/commit/push` + `forge::create_pull_request`; feature-branch naming by slugified commit message, expectedBranch/detached-HEAD guards with upstream messages) | Partial | Exercised 2026-12-09 by the ws-sweep test (commit_push_pr against a local bare remote + fixture `gh`: event sequence, created sha, pushed, PR #77 created, toast CTA). Gaps: no git hooks run (hook_* events never emitted), commit/PR text is user-supplied only (upstream text-generation suggestions absent), PR creation GitHub-only |
| `git.resolvePullRequest` | WS (`src/ws.rs`: number/URL references via `forge::pr_summary` (GitHub) or forge listing; branch references via head-branch listing) | Exercised | Existing ws-sweep test resolves by number 42 and by head branch `fix/frob` against a fixture forge. Typed error bodies are the transport-wide Die-defect difference documented in §5, not method-specific behaviour. |
| `git.preparePullRequestThread` | WS `git.preparePullRequestThread` (`src/ws.rs`: resolve via forge list by number/branch, local checkout or managed worktree); forge "create review" | Partial | Exercised 2026-12-09 over a real websocket (remote-less defect path). Gaps: `threadId` bind ignored, isOnPullRequestHead always true on success paths, no fetch of unknown branches |
| `review.getBranchCommits` | WS `review.getBranchCommits` (`src/ws.rs` → `git log` range, 100 cap; absent `baseRef` resolves the checkout's default branch via `workspace::default_branch`) | Exercised | `tests/http.rs review_branch_commits_defaults_to_the_default_branch`: on a feature branch, both an absent baseRef and `baseRef: main` return the feature commit; `websocket_rpc_probe_projection_subscribe_and_launch` confirms a checkout on main returns no commits since the default branch. |
| `review.getDiffPreview` | WS `review.getDiffPreview` (`src/ws.rs`: `sourceKind` filter; both working-tree and branch-range sources with per-file additions/deletions, optional content fingerprints and `metadataOnly`/`patchesDeferred`; commit sources diff `<sha>^..<sha>` with subject and parent; optional single-file narrowing); run-diff panel | Exercised | `tests/http.rs review_diff_preview_serves_both_sources_files_and_commit_diffs`: a dirty feature branch returns both sources, the working-tree file stat carries a fingerprint, the branch-range stats show the added/modified/deleted files, `metadataOnly` returns an empty patch with `patchesDeferred` and files, a `file` request narrows patch and files, and `commitSha` returns a commit source with subject/parent/file stats. |
| `review.getDiffFileContents` | WS `review.getDiffFileContents` (`src/ws.rs`: working-tree old revision from `baseRef`/HEAD, branch-range old side at the merge base, commit side validated against the selected parent; `new`/`deleted` change types return an empty side; binary files are refused like upstream); files panel | Exercised | `tests/http.rs review_diff_preview_serves_both_sources_files_and_commit_diffs`: branch-range reads the merge-base and working-copy sides, `new` returns an empty old side, `deleted` an empty new side, a commit reads both refs, and a NUL-containing file fails with the binary-file refusal. |
| `terminal.open` | WS `terminal.open` (`src/ws.rs` → `pty::Terminals::open_terminal`, keyed `(threadId, terminalId)`; also `POST /api/v1/threads/{id}/terminal/session {operation:open}`) | Exercised | 2026-12-10 `tests/http.rs terminal_multiple_ids_run_isolated_shells_over_websocket` (two client-chosen ids on one thread run isolated shells with distinct real pids, cols/rows/sequence/sessionGeneration in the snapshot) and `pty::tests::two_terminals_on_one_thread_stay_isolated` + `exit_code_env_overlay_and_cwd_restart_are_captured` (env overlay reaches the shell, reopen with changed cwd/env restarts, `exit 7` recorded). History persists per terminal under `<data-dir>/terminal-history` and reloads after restart (`history_persists_across_restart_and_cursors_go_incremental`). Spawn failures answer as transport errors rather than upstream's retained `error` snapshot (the §5 Die-body difference) |
| `terminal.attach` | WS `terminal.attach` stream (`src/ws.rs`: snapshot chunk, then sequenced output/exited/cleared/activity/closed events from PTY broadcast; opens if absent unless `resume`; `restartIfNotRunning` honoured) | Exercised | Same 2026-12-10 WS test (snapshot carries the opened pid; live output events carry `sequence`; attached `term-env` stream receives the `exited` event with `exitCode: 7`) plus `pty::tests::history_persists_across_restart_and_cursors_go_incremental` (incremental cursor returns only the delta with `incremental:true`; stale generation falls back to full). A terminal restarted mid-attach ends the stream with `closed` (re-attach gets the fresh snapshot) rather than upstream's in-stream `restarted` event |
| `terminal.observe` | WS `terminal.observe` stream (same loop, never auto-opens); also `GET .../terminal/output` + SSE | Exercised | 2026-12-10 same WS suite (observe after close-all is a Failure exit; observe of a kept-history terminal serves the exited snapshot — `terminal_close_keep_history_serves_the_final_scrollback`); mid-stream close emits the `closed` event |
| `terminal.write` | WS `terminal.write` (`src/ws.rs` → `pty::Terminals::write_terminal`/`write_phase_note`); also session `{operation:input}` | Exercised | Same suites plus `pty` lifecycle tests: plain and binary (byte-per-code-unit) writes round-trip, `expectedPid` guard refuses a changed process, bracketed-paste/plain-write phase sequencing is enforced (`start`/`continue`/`end`/`abort`, abort discards). Single-owner `reply` routing is not implemented |
| `terminal.resize` | WS `terminal.resize` (`src/ws.rs` → `pty::Terminals::resize_terminal_viewer`, viewer-keyed by WS connection; also session `{operation:resize}`) | Exercised | 2026-12-10 `pty::tests::attached_viewers_share_the_minimum_grid` (two attached viewers share the per-axis-minimum grid, attached resize updates the min, unattached/stranger resizes are ignored while viewers exist, detach re-applies the remaining grid, plain resize resumes after the last viewer leaves) plus the WS suites (`terminal_multiple_ids_run_isolated_shells_over_websocket`, probe resize). Grid changes broadcast as sequenced `activity{cols,rows}` |
| `terminal.clear` | WS `terminal.clear` (`src/ws.rs` → `pty::clear` resets scrollback and signals watchers; the WS output stream emits a `cleared` event and the SSE stream emits `cleared`) | Exercised | `cargo test --lib pty::tests::clear_signals_observers_and_resets_scrollback`: a subscriber receives the clear signal and the marker is gone from the snapshot; the existing terminal suite covers the WS/SSE clear path. |
| `terminal.close` | WS `terminal.close` (`src/ws.rs` → `pty::close_with_history`: `deleteHistory:false` keeps the final scrollback for a later observe/attach, otherwise it is dropped); also session `{operation:close}` | Exercised | 2026-12-09 close was exercised; `tests/http.rs terminal_close_keep_history_serves_the_final_scrollback` now verifies that a kept shell marker survives close with an `exited` status, and a later `deleteHistory:true` removes it. |
| `preview.open` | WS and the Browser surface in a thread (`src/preview.rs`, `src/preview/chromium.rs` shared-browser core, `assets/workbench-browser.js`); profiles resolve by id or case-insensitive name from the reported catalog | Exercised | 2026-12-10 `tests/http.rs preview_profiles_persist_and_adjust_clears_cookies_with_real_chromium` (real Chromium: name-resolved profile open, second tab attached to the same profile browser, unknown profile refused) plus the 2026-12-09 loopback streaming run and WS sweep desktop-runtime registry open. Desktop-runtime tabs remain registry entries (no desktop browser host exists — the §2 desktop preview row) |
| `preview.resize` | WS and stream viewport controls update the tab and live Chromium metrics (`src/preview.rs`: fill follows the latest viewer size, preset ids validated against the upstream 17+8 catalog, layout size with DSF = 2×zoom) | Exercised | 2026-12-09 Chromium changed a live tab to 390×844; 2026-12-10 preset validation + fill/viewer-size behaviour in `preview_profiles_persist_and_adjust_clears_cookies_with_real_chromium`'s suite run and the WS sweep's invalid-dimension checks. No touch/UA device emulation, matching upstream's server path (`mobile:false`) |
| `preview.adjust` | WS updates color scheme, zoom, hard reload, cookies and cache for a live server tab (`src/preview.rs` `adjust` over the shared core) | Exercised | 2026-12-10 live-verified in `preview_profiles_persist_and_adjust_clears_cookies_with_real_chromium`: zoom step applies to the running page (snapshot `zoomFactor: 1.5`) and `clear:cookies` + hard reload drops the profile cookie on the next fixture request. Desktop-runtime tabs still mutate registry state only (no desktop browser host) |
| `preview.close` | WS and Browser close remove tab state, stop viewers, close the target, and shut the profile browser down when its last tab closes (`src/preview.rs` refcounted profile browsers) | Exercised | 2026-12-10 profile test (closing one of two tabs on a shared profile leaves the other live; final close shuts the browser down and the profile persists on disk) plus the 2026-12-09 live close and WS sweep registry close. Popup/opener return is not modelled |
| `preview.list` | WS thread-scoped browser session list with process epoch and shared revision | Partial | The WS sweep verifies an open desktop-runtime tab appears in the list and that its snapshot matches the open event. Active desktop-owned surfaces and automation ownership metadata are pending. Restated 2026-12-10: still blocked on the agent-control subsystem (ServerBrowser automation ownership, per-agent limits, opener/reveal plumbing) and a desktop webview host this eframe desktop does not have; the MCP preview toolkit scope decision comes first in that arc. Not stubbed. |
| `preview.clearProfile` | WS `preview.clearProfile` (`src/preview.rs`: closes the profile's server tabs, shuts its browser down, recursively deletes `<data-dir>/server-browser/profiles/<id>`; built-in incognito is a no-op) | Exercised | 2026-12-10 `preview_profiles_persist_and_adjust_clears_cookies_with_real_chromium` (profile dir deleted after clear; earlier sweep no-op path superseded now that profiles persist) |
| `preview.reportProfiles` | WS `preview.reportProfiles` (`src/preview.rs`: validates ids/names/kinds, coerces user incognito-kind profiles to persistent, unions into the catalog, persists non-builtin profiles atomically to `server-browser/reported-profiles.json` and reloads at startup) | Exercised | Same 2026-12-10 test (catalog file persisted with the reported `work` profile; open resolves it by case-insensitive name `Work` and by catalog default) |
| `preview.reportStatus` | WS stores tagged navigation status for a desktop-runtime registry entry, rejects reports on server-managed tabs | Exercised | 2026-12-10 `tests/http.rs preview_events_and_report_status_stream_desktop_tab_lifecycle` (reported Success and LoadFailed statuses land on the desktop tab snapshot/list and emit navigated/failed events; server-managed rejection remains from the sweep). The Rust desktop client still has no integrated browser to publish real status — the RPC contract itself is exercised end to end |
| GET `/api/preview-stream/ws` (`ServerBrowserStream.ts`) | `src/preview/stream.rs`: binary JPEG and ack/pause/resume, control ownership, pointer/wheel/key/text, navigation/history/reload, and viewport messages | Partial | 2026-12-09 a real Chromium client streamed the fixture and controlled it with pointer and keyboard input. `browser_session_and_websocket_tickets` exercises media auth. Downloads, uploads, dialogs, select menus, agent control and frame-window tuning remain pending. |
| `preview.stopLocalServer` | WS (`src/ws.rs`: Linux discovery scan (`src/local_servers.rs`) must own pid+port; upstream group-stop ported — `stoppableProcessGroup` guard (server pid + ancestors, shared-group refusal), SIGTERM to the group, 3s grace polling original members, SIGKILL to the group (`diagnostics::signal_process_group`); typed reasons as defect strings) | Exercised | `preview_stop_local_server_signals_a_live_terminal_listener` (PTY listener ignoring SIGINT stopped by pid+port, refuses connections after) plus 2026-12-10 `preview_stop_local_server_signals_the_whole_process_group` (wrapper shell + forked listener both dead after stop). Deviation: upstream also refuses groups containing server-spawned children, which would refuse every terminal-owned server here (our PTY shells are direct children); non-Linux unsupported, as upstream (win32 refused there too) |
| `device.configure` | WS (`src/ws.rs` `device_configure` + `src/device_host.rs`: persists enabled/agentAccessEnabled/onboardingCompleted into `__device_service`; enabling discovers, disabling clears sessions/cache; also Settings → Devices form) | Partial | Exercised 2026-12-09 by `tests/http.rs device_host_android_discovery_screenshot_input_and_ws_lifecycle` (fake adb; configure persists + disables clearing sessions). Gaps: `agentAccessEnabled` is recorded only (no agent-device daemon/MCP device toolkit); only the local host exists |
| `device.list` | WS `device.list` (`src/ws.rs` → `src/device_host.rs` `discover`: `adb devices -l` + `getprop` per booted serial, `emulator -list-avds` for off AVDs; while disabled returns state without discovering; `inspectOnly` returns the summary state, `retryHostId` re-lists, `updateTool` honest defect) | Partial | Same test (physical phone + booted emulator + off AVD listed, unauthorized serial excluded, disabled returns empty). Gaps: no expo-device-hub listing (hub `tools` omitted; `hubInstalled`/`agentDeviceInstalled` report adb presence, not the npm tools), no iOS/SSH/EAS/Simlock hosts, discovery against real hardware unverified on this box (no device/SDK//dev/kvm) |
| `device.testHost` | WS (`src/ws.rs`: `id:"local"` returns the local host summary; other ids honest unavailable defect naming the label) | Partial | Same test (local summary asserted). Gaps: SSH host probing not implemented (payload is the upstream `SshDeviceHostConfig`, we do not dial it) |
| `device.easAccount` | WS honest defect ("Expo device hosts require a paid Expo account…") | Partial | Same test (defect asserted). Gap: EAS/Expo Simulators need a paid Expo account + `expo-device-hub`; not available here |
| `device.simlockIdentity` | WS honest defect ("Simlock gateway device hosts are not available…") | Partial | Implemented alongside; defect text only. Gap: Simlock leases need the user's own gateway/workers (`AGENT_DEVICE_*` tokens); not available here |
| `device.open` | WS (`src/ws.rs` → validated thread (must exist) + host/platform; discovers, boots an off AVD via the SDK `emulator -avd <name>` and polls adb, records a per-thread session with `openedAs` when boot renames the device) | Partial | Same test (physical open, unknown device/thread refused, AVD boot through fake emulator → `emulator-5555` session with `openedAs:"Pixel_API"`). Gaps: user-triggered only (list/configure never boot); physical devices cannot be booted by adb; iOS open refuses with the platform reason; ffmpeg/serve-emu warm-up of upstream not reproduced (no H.264 stream) |
| `device.close` | WS (`src/ws.rs`: removes the thread's sessions for one device or all, optional `shutdown` emu-kills them) | Partial | Same test (close removes only the named device's session). Gaps: no agent-device session release (no daemon); shutdown of a physical device is refused honestly |
| `device.shutdown` | WS (`src/ws.rs` → `adb -s <serial> emu kill` for emulator serials, no-op for already-off AVDs, sessions for the device dropped first) | Partial | Same test (`-s emulator-5555 emu kill` in the fake adb log, resolved from the AVD name). Gaps: physical-device power-off unsupported; iOS `simctl shutdown` needs macOS/Xcode |
| `device.detail` | WS (`src/ws.rs` → `device_host::read_android_detail`: `cmd uimode night`, font_scale, animator scale, wifi_on, `dumpsys window` focus) | Partial | Same test (dark/large/reduceMotion/networkEnabled/foreground `com.example.app` from fake-adb state files). Gaps: Android only; iOS detail needs macOS + serve-sim helpers |
| `device.action` | WS (`src/ws.rs` → `device_host::run_android_action`: setAppearance/setTextSize/setToggle(reduceMotion,networkEnabled)/setOrientation/setLocation/clearLocation/setPermission/openUrl/launchApp/terminateApp via adb with upstream's shell quoting and permission tables; result re-reads detail) | Partial | Same test (setTextSize→0.85 and setAppearance mutations re-read; `shake` refused as unsupported on android). Gaps: Android-only subset (setLiquidGlass/setColorFilter/sendPush unsupported on android, all iOS actions need macOS), targets validated against fresh discovery before any command |

### 5d. server / settings / keybindings / ACP registry / diagnostics / usage

| WS method | Rust analogue | Status |
|---|---|---|
| `server.probe` | WS `server.probe` (`src/ws.rs`) → `{serverTime}`; also `GET /healthz` | Exercised | `tests/http.rs websocket_rpc_probe_projection_subscribe_and_launch` probes a real websocket and checks the server time; unauthenticated callers are refused by the guard. Typed error bodies are the transport-wide Die-defect difference documented in §5. |
| `server.getConfig` | WS `server.getConfig` (`src/ws.rs` `server_config_value`: descriptor + auth descriptor + providers + resolved keybindings + available editors from PATH + merged settings + observability/feature flags; `keybindingsConfigPath`/`logsDirectoryPath` under the server state dir) | Exercised | `tests/http.rs websocket_rpc_probe_projection_subscribe_and_launch` asserts the environment/auth/providers/settings and an empty editor list on a PATH without editors; `settings_pages_render_real_data_and_mutations_apply` upserts a keybinding and sees it in `server.getConfig`, then removes it. Optional `managedPolicy` is only present when an operator installs a policy file. |
| `server.refreshProviders` | WS `server.refreshProviders` (`src/ws.rs` → `provider::providers()` mapped to `ServerProvider`); also `GET /api/v1/providers` | Partial | Exercised 2026-12-09 over a real websocket. Gaps: `models: []` (no catalog probing), auth always `unknown`, no per-instance/cwd snapshots (payload options ignored), no config-stream push |
| `server.getProviderRuntimeModeLimits` | WS `server.getProviderRuntimeModeLimits` (`src/ws.rs` `provider_runtime_mode_limits`: validates the instance, limits `auto` for every Workbench provider because auto is not a supported runtime mode, and limits `full-access` unless `supports_full_access`) | Exercised | `tests/http.rs websocket_rpc_probe_projection_subscribe_and_launch`: codex returns the `auto` limit but no `full-access` limit; opencode returns a `full-access` limit; unknown instance is a defect. |
| `server.updateProvider` | WS (`src/ws.rs`: returns the refreshed providers payload when the driver is installed; honest defect when not — provider binaries are never installed/updated from the server) | Partial | Implemented 2026-12-09 alongside device handlers (not separately asserted). Gaps: targetVersion upgrades unimplemented |
| `server.getNpmRelease` | WS `server.getNpmRelease` (`src/ws.rs`: `npm view` for the upstream `t3` package when npm is present, so the user's configured registry is honoured, with a public-registry HTTP fallback; object/array/bare manifests and `t3code.databaseMigration` parsed; E404 → null) | Exercised | `tests/http.rs get_npm_release_uses_npm_metadata_and_database_migration`: a stub npm returns version 1.2.3 with migration 42, the E404 code returns null, and an invalid spec is refused; the earlier ws-sweep covers the real registry path. |
| `server.updateServer` | WS honest defect ("binary is not installed via npm"; upstream self-updates the npm `t3` package) | Partial | Implemented 2026-12-09 alongside updateProvider |
| `server.updateServerWithProgress` | WS stream honest defect (same) | Partial | Implemented alongside |
| `server.commitDesktopUpdate` | WS honest defect (same) | Partial | Implemented alongside |
| `tools.list` | WS `tools.list` (`src/ws.rs` → empty configured `mcpServers` (no gateway registry exists here) + skills discovered by `agent_mcp::discover_skills` from provider skills dirs with `disabledSkills` settings applied); `/mcp` tool list (stateless subset, `src/mcp.rs`) | Exercised | 2026-12-09 empty-list shape plus 2026-12-10 `agent_mcp::tests::discovers_skills_from_provider_dirs_merging_providers` (frontmatter name/description, provider merging incl. Codex `.system` nesting, disabled-skill flags) and the probe suite's shape assertion. Thread/project-scoped tool overrides are not modelled (no thread tool-switch consumer here) |
| `tools.agentMcpServers` | WS `tools.agentMcpServers` (`src/ws.rs` → `src/agent_mcp.rs` read-only discovery: Claude `.claude.json` (user + per-project), Codex `config.toml`, Grok/Kiro/Antigravity/fx JSON, upstream merge/dedupe by saved identity, written secrets blanked to `valuesToEnter`, `${VAR}` references preserved, sse marked unsupported, dropped keys named per source) | Exercised | 2026-12-10 `agent_mcp::tests::parses_claude_json_user_and_project_servers` + `parses_codex_toml_tables_and_env_passthrough` unit tests and `tests/http.rs tools_agent_mcp_servers_discovers_and_merges_agent_configs` (fixture HOME configs over a real websocket: identical Claude/Codex entries merge to one server with both sources, TOKEN blanked/sensitive, `${MY_TOKEN}` preserved, sse unsupported, project scoping, `~`-relative file paths). HTTP-server icons are not fetched (optional field absent) |
| `server.upsertKeybinding` | WS `server.upsertKeybinding` (`src/ws.rs`: rules persisted in the settings table under a stripped internal key; shortcut parsed from `mod+shift+k` form) | Partial | Exercised 2026-12-09 over a real websocket (upsert → getConfig shows rule → remove). Gaps: `whenAst` not computed (when-clause semantics lost), command validation is shallow (any string accepted), no keybindings file on disk |
| `server.removeKeybinding` | WS `server.removeKeybinding` (`src/ws.rs`: exact key+command+when removal) | Exercised | `tests/http.rs websocket_rpc_probe_projection_subscribe_and_launch`: upsert then remove a keybinding and `server.getConfig` no longer contains the rule. |
| `server.runStorageCleanup` | WS `server.runStorageCleanup` (`src/ws.rs`: managed-worktree retention sweep honoring stored storageCleanup settings; default null retention removes nothing) | Partial | Exercised 2026-12-09 over a real websocket (manual trigger, empty sweep). Gaps: browser-artifacts/logs kinds never emitted, keepWhen modes approximated from porcelain files, settled-thread retention ignored |
| `server.getStorageCleanupReport` | WS stream (`src/ws.rs`: starts from the last persisted cleanup report, then pushes each replacement) | Exercised | `tests/http.rs websocket_rpc_probe_projection_subscribe_and_launch`: null before any cleanup, and after `server.runStorageCleanup` a new subscription starts with the persisted `trigger: manual` report including `finishedAt`. |
| `server.getDatabaseStorage` | WS stream (`src/ws.rs` → `store::database_storage` PRAGMA page/freelist math, resend on updates; `canReclaim: true` because this server can run VACUUM itself, `compactCommand: workbench doctor` is the offline analogue) | Exercised | `tests/http.rs websocket_rpc_probe_projection_subscribe_and_launch`: the stream reports positive `databaseBytes`, freelist-derived `reclaimableBytes`, incremental-vacuum state and the reclaim command; `reclaim_database_space_keeps_data_after_restart` verifies the repair path. |
| `server.reclaimDatabaseSpace` | WS `server.reclaimDatabaseSpace` (`src/ws.rs` → incremental_vacuum or VACUUM) | Exercised | `tests/http.rs reclaim_database_space_keeps_data_after_restart`: a file-backed store is reclaimed over a real websocket, then reopened as a fresh Server; the thread, cwd and message survive. |
| `server.getSettings` | WS `server.getSettings` (`src/ws.rs`: upstream decoding defaults merged with sparse stored JSON in new `server_settings` table; nested defaults incl. full `storageCleanup` ported) | Exercised | 2026-12-09 defaults read plus 2026-12-10 `tests/http.rs update_settings_sparse_reply_gated_by_defaults_digest` (fresh-store getSettings is the digest input: canonical FNV-1a digest over encoded defaults + nested/legacy key lists round-trips). Server-consumed keys now drive behaviour (worktreesDirectory at startup, auto-settle sweep, discovery tokens); fetch-interval keys remain client-consumed preferences, as upstream |
| `server.updateSettings` | WS `server.updateSettings` (`src/ws.rs`: direct field sets, nested-merge keys, per-entry map merges, setModelFavorites/setModelsHidden/setProviderModelOrder/migrateModelPreferences commands; sparse wire reply gated by `settingsDefaultsDigest` with `strip_default_settings` port) | Partial | 2026-12-09 patch-persistence run plus the 2026-12-10 sparse test (matching digest → `SparseServerSettings` envelope with defaults stripped; mismatch → full reply). Gaps: `providerInstanceMutation` is a defect, per-field validation is shallow (values stored as sent); our defaults digest matches upstream only insofar as our encoded defaults equal theirs byte-for-byte, else clients correctly fall back to full replies |
| `server.discoverSourceControl` | WS `server.discoverSourceControl` (`src/ws.rs` `discover_source_control_async`: git/jj VCS entries with probed versions, provider entries for GitHub (gh version + `gh auth status` probe), Cursor Origin, GitLab/Forgejo/Bitbucket/Azure (REST `/user` token probes), GitCafe and TanStack Source; env base-URL overrides for loopback/self-hosted probes); forge detect (`GET /api/v1/threads/{id}/forge`) | Exercised | 2026-12-09 shape run plus 2026-12-10 `tests/http.rs discover_source_control_probes_versions_and_auth` (fixture `gh` version/auth, loopback REST user probes returning authenticated accounts for all four token forges, jj implemented:false entry, git version probed). Per-host (non-canonical) probing beyond the canonical hosts + env overrides is not done; Cursor Origin/GitCafe auth stays `unknown` (their CLIs are not probed for sign-in state) |
| `server.checkSecretSource` | WS `server.checkSecretSource` (`src/ws.rs`: env-kind providers resolve iff the named env var is non-empty; other providers Failed) | Partial | Exercised 2026-12-09 over a real websocket (unset → Failed, PATH → Resolved). Gaps: no 1Password/vault providers, provider-id matching is substring `env` |
| `server.searchAcpRegistry` | WS `server.searchAcpRegistry` (`src/ws.rs` → `src/acp_registry.rs` `Catalog::search`: official CDN index fetch (1 MiB cap, no redirects, 5-min cache), upstream-shaped query/limit validation, platform-target + package-manager availability gating, rank ordering 0/10/20/30/40/50/100, rows dropped whole on schema-invalid links/checksums/package specs); Settings → Providers "Browse ACP Registry" dialog (`GET /settings/providers?registry=true&query=…`, `src/settings_ui.rs` `acp_registry_dialog`) | Partial | Exercised 2026-12-09 by `tests/http.rs acp_registry_search_over_websocket_and_settings_dialog` (fixture index over loopback via `WORKBENCH_ACP_REGISTRY_URL`: binary agent returned with sha256 integrity, bad-link row dropped, 121-char query refused, dialog renders the same row) and live against the real CDN (Chromium 1440px dialog listed Claude Agent binary; codex-acp honestly absent on a host without `npm`, matching upstream's manager-availability gate). Gaps: no on-disk index cache (upstream persists `registry.json`), distribution `args`/`env` fields not validated, typed `AcpRegistryOperationError` not reproduced (Die defect), generic ACP launch remains via `WORKBENCH_ACP_COMMAND` (`src/acp.rs`) |
| `server.prepareAcpRegistryAgent` | WS (`src/ws.rs` → `acp_registry::Catalog::prepare`: binary archives downloaded (256MiB cap), SHA-256 verified, entry-validated and extracted under `<data>/acp-tools/{id}/{version}/{target}/`; npx via `npm install --global --prefix`, uvx via `uv tool install --force` with bin discovery + receipt) | Partial | Exercised 2026-12-09 by the provider-setup test (fixture index+tar.gz over loopback: prepared, executable landed +x, idempotent re-prepare, unknown agent refused) and `acp_registry` unit tests (raw/tar extraction). Gaps: installs are not wired into provider launching (no provider-instance model — prepared binaries are inert files), package receipts are our minimal JSON (upstream has a full receipt/discovery/identity system), archive cap 256MiB vs upstream 1GiB |
| `server.uninstallAcpRegistryManagedBinary` | WS (`src/ws.rs` → removes the agent's managed tree) | Partial | Same test (removed:true then false). Gaps as prepare |
| `server.acceptAcpRegistryUrlAuth` | WS (`src/ws.rs` → `{accepted:false}`; no probe elicitations exist to accept) | Partial | Implemented 2026-12-09 alongside updateProvider. Gaps: ACP probe/elicitation flow unimplemented |
| `server.listAcpRegistrySessions` | WS honest defect (requires a configured provider instance; none exist in the catalog model) | Partial | Implemented 2026-12-09 alongside updateProvider |
| `server.importAcpRegistrySession` | WS honest defect (same; JSONL history import exists via `agentSessions.import`) | Partial | Implemented alongside |
| `server.deleteAcpRegistrySession` | WS honest defect (same) | Partial | Implemented alongside |
| `server.listAcpRegistryProviders` | WS (`src/ws.rs` → `{providers: []}`; no instances to list providers for) | Partial | Implemented alongside |
| `server.setAcpRegistryProvider` | WS honest defect (requires a provider instance) | Partial | Implemented alongside |
| `server.disableAcpRegistryProvider` | WS honest defect (same) | Partial | Implemented alongside |
| `server.logoutAcpRegistry` | WS honest defect (same) | Partial | Implemented alongside |
| `server.getTraceDiagnostics` | WS (`src/ws.rs`: NDJSON spans emitted per unary/stream RPC to `<data-dir>/logs/server.trace.ndjson` with 10 MiB rotation ×10 backups; aggregator ported from upstream `TraceDiagnostics.ts` — counts, top-10, slowest-10 excluding closed subscriptions, common/recent failures, warning/error log events) | Exercised | 2026-12-10 `tests/http.rs trace_diagnostics_aggregates_seeded_and_live_spans` (seeded rotated files + live probe/failure spans aggregate to 5 records, 1 parse error, 2 failures, 2 slow spans, seeded warning log surfaced; missing files yield the upstream `trace-file-not-found` empty result) |
| `server.getProcessDiagnostics` | WS (`src/ws.rs` → `diagnostics::sample`: Linux live descendants with parent/child IDs, CPU, RSS, elapsed time and start time) | Partial | 2026-12-09 real websocket and `diagnostics::tests::collects_a_live_descendant_and_excludes_the_server_from_child_totals`; scratch Chromium showed the server's PTY subprocess. Commands show executable names. Non-Linux collection and the native sidecar are pending. |
| `server.getHostResources` | WS (`src/ws.rs` → `diagnostics::sample`: Linux /proc memory totals and two-sample CPU utilization) | Partial | 2026-12-09 `websocket_rpc_probe_projection_subscribe_and_launch` checked the CPU fraction contract and positive memory values. Cgroup accounting, disk fields, and non-Linux counters are pending. |
| `server.getProcessResourceHistory` / `server.getResourceTelemetryHistory` | WS (lazy in-process sampler retaining 1s samples for 1h in `App.telemetry_ring`; upstream bucket aggregation ported in `build_telemetry_history`: aligned buckets, per-identity summaries from cumulative-counter interval deltas with boundary fraction, legacy filtered view for process history) | Exercised | 2026-12-10 `tests/http.rs resource_telemetry_history_retains_sampler_buckets` (sampler retains ≥2 samples; buckets non-empty; topProcesses carries the server process with category `server`; legacy view drops io bucket fields and shapes `cpuSecondsApprox`/`isServerRoot`) and the probe's history calls. Health still reports the native sidecar unavailable (there is none; collection is in-process) |
| `server.retryResourceTelemetry` | WS honest defect (`src/ws.rs`: "sampled on demand … no collector to retry") | Partial | Exercised 2026-12-09 by the ws-sweep test. Gap: retrying upstream's native sidecar write is impossible here by construction |
| `server.checkOtlpEndpoint` | WS (`src/ws.rs`: validated `trace`/`metrics`/`logs` signal, JSON OTLP empty envelope and content type, real POST probe with 5s timeout/no redirects → Accepted/Rejected/Unreachable) | Exercised | `tests/http.rs check_otlp_endpoint_posts_the_signal_envelope`: a loopback listener receives `POST /v1/traces` with `content-type: application/json` and `{"resourceSpans":[]}`, the check returns Accepted, and an unknown signal is refused. The earlier ws-sweep covers a refused connection as Unreachable. |
| `server.listTextGeneratorModels` | WS (`src/ws.rs`: known catalog instances → empty models; unknown instance/test=true are defects) | Partial | Exercised 2026-12-09 over a real websocket. Gaps: no text-generation drivers exist (no model listing or probe runs) |
| `server.prepareTriage` | WS `server.prepareTriage` (`src/ws.rs`: composed prompt from descriptor/platform/provider availability + store counts) | Exercised | Exercised 2026-12-09 over a real websocket. Upstream's `ServerPrepareTriageResult` is prompt text only, so the composed prompt is the complete contract. |
| `server.signalProcess` | WS and Live Processes INT/KILL controls (`src/diagnostics.rs`, `src/settings_diagnostics.rs`) | Partial | 2026-12-09 `websocket_rpc_probe_projection_subscribe_and_launch` refused the server PID and a stale start time, then verified SIGKILL on a live scratch child. Scratch Chromium verified cancellation, confirmation, SIGKILL and SIGINT. Administrator access is required and Linux uses a pidfd to prevent PID reuse. Non-Linux and the native telemetry process categories remain pending. |
| `server.reportClientActivity` | WS `server.reportClientActivity` (`src/ws.rs` → accepts, returns void) | Partial | Exercised 2026-12-09. Gap: activity is not retained (agent-awareness alerts are driven by server-side approval/completion events instead — see the §4a Relay publish rows; client foreground activity still has no consumer) |
| `server.getUsageSummary` | WS `server.getUsageSummary` (`src/ws.rs`: recorded `usage_records` aggregated into upstream `UsageBucket` rows — day/hour resolution, tz-offset day bucketing, per-provider/model totals, sessions, unpriced cost fields, per-provider sources, retention cutoff (`usageHistoryRetentionDays`, default 92), model filter and `ifRevision` digest) | Exercised | 2026-12-10 `tests/http.rs usage_summary_aggregates_records_and_live_provider_turns` (seeded claude buckets with exact totals; retention excludes a 100-day-old record; hour resolution carries `hourStart`; modelFilter exclude works; revision round-trip returns `notModified`; a live fake-codex turn records usage end-to-end). Pricing/limits remain separate rows (§9) |
| `server.refreshUsageRates` | WS `server.refreshUsageRates` (`src/ws.rs` → unavailable pricing object) | Partial | Exercised via usage_pricing_value (same test). Gap: no rate fetching exists to refresh |

### 5e. peer links / handoff / workflows / scheduled tasks / secrets / guest / cloud

| WS method | Rust analogue | Status |
|---|---|---|
| `peerLinks.list` | WS (`src/ws.rs` → `{links: []}`; no peer environments are ever linked on this host) | Partial | Exercised 2026-12-09 by the ws-sweep test. Gaps: the peer-link protocol (link via peer `/mcp` pairing, health checks) is unimplemented — linking always errors below |
| `peerLinks.names` | WS (`src/ws.rs` → `{links: []}`; read-accessible like upstream) | Partial | Same test |
| `peerLinks.link` | WS honest defect after field validation ("no peer environments are configured") | Partial | Implemented alongside; not separately asserted |
| `peerLinks.unlink` | WS (`src/ws.rs` → `{removed:false}`; nothing is ever linked) | Partial | Same test |
| `peerLinks.answerRequest` | WS honest defect (no peer-link request is ever pending) | Partial | Implemented alongside |
| `peerLinks.subscribeThread` | WS stream honest defect (unknown linked environment) | Partial | Implemented alongside |
| `peerLinks.threadHistoryPage` | WS honest defect (unknown linked environment) | Partial | Implemented alongside |
| `peerLinks.threadItem` | WS honest defect (unknown linked environment) | Partial | Implemented alongside |
| `peerLinks.pairClient` | WS honest defect (unknown linked environment) | Partial | Implemented alongside |
| `peerLinks.pairLink` | WS honest defect (unknown linked environment) | Partial | Implemented alongside |
| `threadHandoff.options` | WS (`src/ws.rs` → `{options: []}`; no linked environments exist to hand off to) | Partial | Exercised 2026-12-09 by the ws-sweep test |
| `threadHandoff.start` | WS honest defect ("No linked environment … available for handoff") | Partial | Same test |
| `threadHandoff.cancel` | WS (`src/ws.rs` → `{}`; nothing is ever pending) | Partial | Same test |
| `threadHandoff.adopt` | WS (`src/ws.rs` → `{}`; local threads are already ordinary) | Partial | Same test |
| `workflows.subscribe` / `workflows.counts` | WS streams (`src/ws.rs` → `src/workflows.rs` + `src/wf_engine.rs`: engine snapshot — newest 50 runs with progress (skipped top-level runs left out), open questions oldest-first, `unlisted` counts for paused/question runs beyond the page; counts from run/wait rows) | Partial | Exercised 2026-12-09 by the engine tests (run rows/questions/counts via HTTP twins of the same queries) + the definitions websocket test (summaries/triggers/asks, revision ≥ 1). Gaps: full snapshots only (upstream `changed` deltas for `changes:true` not sent), 1s polling instead of change pushes, off state omits `definition` like upstream's off service |
| `workflows.getDefinition` / `workflows.saveDefinition` / `workflows.deleteDefinition` | WS (`src/ws.rs` → `src/workflows.rs`: persisted files under `<data>/workflows` — `WORKBENCH_WORKFLOWS_DIR`/`T3CODE_WORKFLOWS` override, single-file targets supported — with upstream file-name rule, single-file refusal, misnamed-file and cross-file `name@version` clash problems, last-good held versions, `workflowsEnabled` gate/off shape); web forms + `GET/POST /api/v1/workflows/definitions*` share the core | Partial | Exercised 2026-12-09 over a real websocket and a scratch binary (raw-socket client): save writes the real file, invalid `daily("9am")` refused unwritten with line + file, duplicate `release@1` across files refused, off gate blocks writes. Gaps: definitions are additionally loaded by executing the file top level on the workflow interpreter (`src/wf_js.rs`), whose load failures are appended as problems with last-good versions kept — but the interpreter is a subset (no classes, no `fetch`, regex matching, or enums; helper imports resolve relative files but shared-helper workflows are attributed to the importing file) and load-time constants are not type-checked, so some body errors still only surface at run time; delete has no unfinished-run guard |
| `workflows.get` | WS (`src/ws.rs` → `wf_engine::get_run_value`: run, steps in start order, references, open questions, child runs; `retired`/`resumesAt`/`progress`-less detail per contracts) | Partial | Exercised 2026-12-09 by `tests/http.rs workflow_engine_runs_steps_asks_and_persists_across_restart` + `workflow_engine_agent_invoke_and_webhook_trigger` (children/steps) and the scratch-binary CLI `workflow show` smoke. Gaps: `progress` is list-only like upstream; step `ahead` is computed from live pool rows only |
| `workflows.about` | WS (`src/ws.rs` → `wf_engine::about_value`: runs whose subject or recorded references match the subject string / issue / pull request, newest first, with their open questions) | Partial | Exercised 2026-12-09 by the definitions websocket test (empty for an unknown subject). Gaps: subject matching is key/url/text containment, not upstream's kind+key addressing |
| `workflows.answer` | WS (`src/ws.rs` → `wf_engine::answer_run`: validates choice + `requireReason` against the stored request, stamps `answeredBy`/`answeredAt`/`answeredBySession` (WS connection id; device/local session label on HTTP paths), signals the wait; silent no-op when the question is not open, like upstream) | Exercised | 2026-12-09 by `workflow_engine_runs_steps_asks_and_persists_across_restart` (answer after a real process restart) + scratch-binary CLI signal smoke; 2026-12-10 the run's ask result asserts `answeredBySession` is stamped |
| `workflows.resume` | WS (`src/ws.rs` → `wf_engine::resume_run`: unpauses and re-drives; the failed step re-runs from its journal position; ended runs are a no-op like upstream) | Partial | Exercised 2026-12-09 by `workflow_engine_pauses_on_step_failure_and_resume_reruns_it` (attempts 1→2). Gaps: pool places are re-acquired at the back of the queue (upstream restores them ahead), auto-resume rests follow `resumeAfter` via the sweep |
| `workflows.cancel` | WS (`src/ws.rs` → `wf_engine::cancel_run`: cancels child runs first, stops agent threads, runs `onEnd`, ends the run `cancelled` with the reason) | Partial | Exercised 2026-12-09 by `workflow_engine_cancel_runs_on_end_and_records_it` (detail + `onEnd` store write `"cancelled"`). Gaps: cancelled `onEnd` failure retries use upstream's 5m–5h rests, so the run stays unfinished across restarts until they succeed |
| `scheduledTasks.subscribe` / `scheduledTasks.upsert` / `scheduledTasks.setEnabled` / `scheduledTasks.delete` / `scheduledTasks.runNow` | WS implementations (`src/ws.rs` over per-thread store schedules + new store set/delete/update/all fns; subscribe stream = list chunks on broadcast/5s poll; titles, created/updated timestamps, last run time and run count are persisted and advance on interval/once dispatch, webhook delivery and run-now) | Partial | Exercised 2026-12-09 over a real websocket (interval upsert, disable, subscribe chunk, runNow-on-archived defect, delete) and 2026-12-10 `tests/http.rs scheduled_task_metadata_tracks_title_creation_and_runs` (named title/creation time, dispatch increments run count + last run, rename keeps history). fixed_time schedules landed 2026-12-10 (`scheduled_task_fixed_time_upsert_computes_next_run` WS test + store unit tests for weekday occurrence/dispatch advance; UTC wall-clock on this host). Gaps: signature secrets refused at upsert, threadMode/workspaceStrategy beyond root+worktree approximated |
| `scheduledTasks.rotateWebhookToken` | WS (`src/ws.rs`: rotates stored token, returns `{task}` with new webhook path) | Partial | Exercised 2026-12-09 over a real websocket (path changes). Gap: schedules without a token are defects (no auto-conversion) |
| `scheduledTasks.listWebhookDeliveries` | WS (`src/ws.rs` → `store::webhook_deliveries` summaries) | Partial | Exercised 2026-12-09 (empty list over websocket; rows verified via store in the HTTP webhook test). Gaps: signatureVerified always false, missingFields always [] |
| `scheduledTasks.getWebhookDelivery` | WS (`src/ws.rs` → full delivery with query/headers/body/renderedPrompt) | Partial | Same path as list; headers persisted minus cookies |
| `secrets.answerRequest` | WS honest defect (`src/ws.rs`: answer-shape validation, then "No secret request is pending" — no elicitation runtime exists) | Partial | Same test (decline validated → defect). Gaps: secret-request cards/answers are not implemented (§9) |
| `agentFeedback.answerRequest` | WS honest defect (same pattern; no feedback elicitation exists) | Partial | Same test |
| `guestShare.create` | WS (`src/ws.rs` → `guest::create_share`: Labs `guestSharingEnabled` gate with upstream's exact refusal, 24h TTL, credential hashed at rest, link as same-origin `/guest?share=…&credential=…`; owner pending proposals render in the thread view with Send/Dismiss forms over `POST /thread/{id}/guest-messages/{gid}/send|dismiss`) | Partial | Same test (disabled refusal → enable → create → redeem → propose → owner dismiss + send recorded). Gaps: no T3 Connect tunnel (host is public-origin host or localhost), credentials are random+stored-hash rather than derived from share id, SSE is view+snapshot items (no compact/dedupe wire forms, no file-text stripping) |
| `cloud.getRelayClientStatus` | WS (`src/ws.rs`: detects cloudflared via `WORKBENCH_CLOUDFLARED_BIN` override, `<data>/relay/cloudflared` managed path, or PATH, with `--version` probe; missing/unsupported variants per schema) | Partial | Exercised 2026-12-09 by the ws-sweep test (status is one of the schema variants on this host). Gaps: SSH tunnel CLI (`src/tunnel.rs`) remains the manual analogue |
| `cloud.installRelayClient` | WS stream (emits `progress/checking`, then honest unsupported-platform defect — installs never run from the server) | Partial | Implemented alongside status; not separately asserted |

### 5f. pull requests / issues / source-control / project-clone (RPC surface)

Rust analogues: forge panels + `/api/v1/threads/{id}/forge*`
(`src/panels.rs:99-112`), issue-tracker API (`src/tracker_panel.rs:39-67`).

| WS method | Rust analogue | Status |
|---|---|---|
| `pullRequests.list` | WS `pullRequests.list` (`src/ws.rs`: per-project forge aggregation → entries/providers/errors/viewers; GitHub listing is state-aware via `forge::pull_requests_for_state` (open/closed reads, merged filtered client-side, `all` merged+deduped, review-request/latest-review fields with legacy-fields retry); involvement authored/reviewing from the resolved GitHub viewer, `matchesRowFilters` port (draft/review/checks/label groups/excluded labels/author `@me`), global-offset `nextCursors` paging, complete entries (labels/reviewDecision/checksState/observedAt/viewerReviewRequested)); forge PR list (per-thread) | Exercised | 2026-12-09 remote-less error path plus 2026-12-10 `tests/http.rs pull_requests_list_state_involvement_filters_and_cursors_with_fixture_gh` (open/closed/merged/all states, authored=[42], reviewing=[43,44] via requested+latest-review logins, every filter kind incl. upstream's unreported-state pass-through, title query, limit=2 cursor page → remainder, invalid state/involvement defects) and a scratch-binary smoke. REST drivers still list open rows only (state narrows client-side), viewer resolution is GitHub-only, and cursors are one global offset rather than upstream's per-repository slices |
| `pullRequests.listStats` | WS `pullRequests.listStats` (`src/ws.rs` `pull_requests_list_stats` → `forge::pr_stats`, one `gh pr view --json additions,deletions` per wanted ref; refs deduped per project, unknown/mismatched/failed refs skipped so each project tracking the PR gets its own row, empty refs → `{stats: []}`, >500 refs is a defect) | Partial | Exercised 2026-12-09 over a real websocket by `tests/http.rs pull_requests_summary_and_list_stats_over_websocket_with_fixture_gh` (fixture `gh` via `WORKBENCH_GH_BIN`: #42 → 120/30, #7 → 5/2, duplicate collapsed, unknown-number/mismatched-repository/unknown-project refs skipped) and by a standalone scratch binary+raw-socket client run the same day. GitLab (`diff_stats`) and Forgejo (PR row counts) stats reads landed 2026-12-10 (loopback-fixture assertions in the GitLab/Forgejo detail tests); Bitbucket diffstat stats landed with them (loopback fixture); Azure refs are still skipped (no additions API). Gaps: no GraphQL alias batching or read cache (one sequential read per ref); typed `PullRequestRpcError` not reproduced (Die defects, as elsewhere in §5) |
| `pullRequests.filterOptions` | WS `pullRequests.filterOptions` (`src/ws.rs`: kind-dispatched like upstream — labels-only/authors-only/references-only slices; references harvested from listed PRs (`#n`, GitLab MRs `!n`) plus GitHub issues, sigil-narrowed, query-matched on title/number, recency-ranked, capped at 100 with `truncated`) | Exercised | 2026-12-10 `tests/http.rs pull_requests_filter_options_references_and_review_fallback_with_fixture_gh` (references = issue #3 + PRs #42/#43 newest-first with no leaked sort key, title and exact-number queries narrow, labels/authors kinds populate only their slice, bogus kind defect) plus the 2026-12-09 labels/authors harvest. Per-project driver failures are skipped like upstream's `gather` (options from readable repositories stand); host search is the local listing, not a forge search API |
| `pullRequests.summary` | WS `pullRequests.summary` (`src/ws.rs` `pull_requests_summary` → `forge::pr_summary` via `gh pr view` for GitHub in any state (open/closed/merged, `mergedAt` settles merged state, additions/deletions/changedFiles/headSha/autoMerge fields included, stack membership on github.com via `forge::pr_stack`); GitLab via one REST detail read (`extra_forges::mr_detail` diff stats/pipeline roll-up); listed-row mapping via `find_pr` for the remaining forges) | Exercised | 2026-12-09 fixture run plus 2026-12-10 `pull_requests_filter_options_references_and_review_fallback_with_fixture_gh` (latest-reviews fallback approved/changes-requested, autoMergeEnabled+method squash, stack membership `{number:77, position:2, size:2, base:main}` and null when the host reports no stack) and `gitlab_detail_checks_and_summary_over_websocket_with_loopback_fixture` (diff stats/changedFiles/headSha/checksState from the MR read). Single-host simplifications: no read cache (`allowStale` ignored), no credential routing (`expectedAccountId` ignored), no cross-project routing (selected-project defect, as before); `checksState` is rolled up from per-check statuses rather than the last commit's rollup state; Forgejo/Bitbucket/Azure summaries remain list-mapped; typed `PullRequestRpcError` not reproduced (Die defects) |
| `pullRequests.routingIdentity` | WS (`src/ws.rs` `pull_requests_routing_identity` → `forge::pr_routing_identity` via `gh api user --hostname=<host>`; first GitHub project on the host wins, none → `provider-unsupported` defect mirroring upstream's reason) | Partial | Exercised 2026-12-09 over a real websocket by `tests/http.rs pull_requests_read_depth_over_websocket_with_fixture_gh` (fixture `gh api user` → accountId/viewer; unknown host refused). Gaps: GraphQL viewer fallback on 403 not ported, 10-min identity cache absent, typed `PullRequestUnavailableError` not reproduced (Die defect) |
| `pullRequests.routing` | WS (`src/ws.rs` `pull_requests_routing`: `resolve_ref` validation + routing identity + project title/root) | Partial | Same fixture test 2026-12-09. Gaps as routingIdentity; credential routing (`expectedAccountId`) ignored |
| `pullRequests.stack` | WS (`src/ws.rs` `pull_requests_stack` → `forge::pr_stack` via `gh api repos/{repo}/stacks?pull_request=…` + detail read, github.com only; 404/empty → null like upstream) | Exercised | Fixture test 2026-12-09 (two layers with headSha/draft; 404 → success null), re-verified 2026-12-10 against upstream source: the github.com gate is upstream's own (`stacks: input.host.toLowerCase() === "github.com"` in `GitHubPullRequestApi.ts`), so the previously stated non-github.com gap was wrong and is withdrawn. Typed errors not reproduced (Die defects, transport-wide) |
| `pullRequests.linkedThreads` | WS (`src/ws.rs` `pull_requests_linked_threads` → `store::pull_request_threads` over the `thread_pull_requests` table (url/source/linkedAt/snapshot columns since 2026-12-10); unresolvable refs answer `{threads: []}` like upstream; writers: `store::link_pull_request_with_url` called by the panels review-creation routes on success, snapshots synced by the `reportState` consumer) | Partial | Exercised 2026-12-09 by `tests/http.rs pull_requests_refresh_linked_activity_and_thread_comments_with_fixture_gh` (seeded link listed, other number/unknown project empty, panels-created PR #99 linked by the writer) and 2026-12-10 by `pull_requests_report_state_syncs_linked_snapshot_without_overriding_reads` (link surfaces in the thread projection with its synced snapshot). Gaps: `archivedAt` derived from last message time (no archived-at stored, same approximation as `issues.linkedThreads`); projection-JSON links from upstream imports not read |
| `pullRequests.detail` | WS `pullRequests.detail` (`src/ws.rs` `github_pr_detail_value` over `forge::pr_detail`: `gh pr view` core for any state + one GraphQL access read; Cursor Origin keeps its own detail; other providers keep the list-mapped shape) | Exercised | 2026-12-10 `pull_requests_detail_checks_and_diff_file_contents_with_fixture_gh` (#42: additions/deletions/changedFiles 120/30/4, static GitHub capabilities verbatim, viewer permissions ported from `gitHubViewerPermissions` incl. action list, merge capabilities from repo settings with squash refused, user/bot/team reviewers, labels with color/description, per-check rows, `behindBy`/`baseComparison`/`maintainerCanModify`; merged #7 resolves with real `mergedAt`). GitLab detail reads landed 2026-12-10 (`gitlab_detail_checks_and_summary_over_websocket_with_loopback_fixture`: diff stats, reviewers, pipeline check, upstream GitLab capabilities + `gitLabViewerPermissions` port, merged state with failed pipeline); Forgejo detail reads landed with it (`forgejo_detail_checks_and_summary_over_websocket_with_loopback_fixture`: PR counts, combined-status checks deduped by context, repo merge settings + viewer permissions port, baseComparison); Bitbucket detail (diffstat counts, reviewers, combined commit statuses) and Azure detail (reviewers, head SHA; counts stay zero — Azure has no additions API) landed 2026-12-10 (`bitbucket_detail_checks_and_summary_over_websocket_with_loopback_fixture`, `azure_detail_and_summary_over_websocket_with_loopback_fixture`, both loopback REST fixtures via the new `WORKBENCH_BITBUCKET_API_BASE_URL` / `WORKBENCH_AZURE_DEVOPS_BASE_URL` detect overrides) |
| `pullRequests.preview` | WS (`src/ws.rs` `pull_requests_preview` → `forge::pr_preview` (summary read + `createdAt`) for GitHub, REST detail reads for GitLab (`extra_forges::mr_detail`) and Forgejo (`extra_forges::forgejo_detail`), listed-row mapping via `find_pr` for the remaining forges) | Exercised | 2026-12-09 fixture-gh run (subset fields only — no `updatedAt`/`observedAt`, matching upstream `previewFields`; wrong-repository ref refused) plus 2026-12-10 loopback-fixture assertions in `gitlab_detail_checks_and_summary_over_websocket_with_loopback_fixture` and `forgejo_detail_checks_and_summary_over_websocket_with_loopback_fixture` (createdAt from the detail read, no counts leak). No read cache (`allowStale` ignored, single-host simplification as on summary); typed errors not reproduced |
| `pullRequests.checks` | WS `pullRequests.checks` (GitHub: `forge::pr_detail` checks mapped to upstream `PullRequestCheck` rows + roll-up state; Cursor Origin reads its head commit checks; GitLab reads its head-pipeline row via `extra_forges::mr_detail` since 2026-12-10; other forges keep the roll-up placeholder/null) | Exercised | Same 2026-12-10 fixture test (`ci` success with URL and `lint` failure rows, state `failing`) plus `gitlab_detail_checks_and_summary_over_websocket_with_loopback_fixture` (Pipeline success row, state `passing`). Forgejo combined-status reads landed with it (latest row per context; required-check marking from branch protection not ported); Bitbucket combined-status reads landed with it (loopback fixture); Azure policy-evaluation checks are not ported (checks stay empty there); GitLab GraphQL stage/job checks are not ported (REST pipeline row only, upstream's fallback) |
| `pullRequests.activity` | WS (`src/ws.rs` `pull_requests_activity` → `forge::pr_activity` via `gh pr view --json=author,comments,reviews,commits` merged with step-2 `forge::pr_review_threads` GraphQL (review threads with comments/reactions/editedAt/reviewUrl/canEdit, requested reviewers) with upstream's failed-thread-read fallback to empty+truncated; Cursor Origin keeps its own activity read) | Exercised | 2026-12-09 step-1 fixture run plus 2026-12-10 `pull_requests_refresh_linked_activity_and_thread_comments_with_fixture_gh` extended (step-2 GraphQL: one thread `src/main.rs:12` right side with visible comment + grouped thumbs-up reactions, minimized comment skipped, reviewers mona + example/platform, commentCount = step-1 3 + visible thread comments, truncated flags from pageInfo). GitHub path exercised; other REST forges still defect at the identity gate and overview threads/dismissal-reason/avatar hydration from upstream's fuller step 2 are not ported |
| `pullRequests.reviewGuide` | WS (`src/ws.rs` `pull_requests_review_guide`: stored guide from `pull_request_review_guides` + live `currentHeadSha` from `forge::pr_summary` + in-memory run state in `App.guide_runs`) | Partial | Exercised 2026-12-09 by `tests/http.rs pull_requests_mutations_and_review_guide_over_websocket_with_fixture_gh` (null guide/run with live head). Gaps: stage A — no writer produces guides yet (no text-generation backend), so stored guides are always absent until stage B lands |
| `pullRequests.generateReviewGuide` | WS (`src/ws.rs` `pull_requests_generate_review_guide`: `reviewGuidesEnabled` gate with upstream's exact detail, head-sha read, claims a Running run then finishes it Failed with an honest detail, no fabricated guide) | Partial | Same fixture test (disabled refusal, enabled Running→Failed poll). Gaps: stage B (fetch/worktree/diff pipeline + text generation + guide persistence) not implemented; guide table/`save_review_guide` exist ahead of it |
| `pullRequests.threadComments` | WS (`src/ws.rs` → `forge::pr_thread_comments` via GraphQL with viewer + belongs-to-PR node-id check; minimized comments skipped and counted in `hiddenCount`, reactions grouped by content) | Partial | Exercised 2026-12-09 by the fixture-gh websocket test (hidden counted, thumbs-up/hearts grouped, canEdit from viewer, wrong-PR thread refused). Gaps: `viewerHasReacted` always false (no viewer-scoped reaction read), GitHub only, typed errors not reproduced |
| `pullRequests.diffFileContents` | WS `pullRequests.diffFileContents` (`src/ws.rs` → `forge::pr_diff_file_contents`: changed-file guard over the REST files list, merge-base resolution via compare, raw contents at old/new refs, binary/oversized/non-UTF-8 refusals, `new`/`deleted` empty sides) | Exercised | Same 2026-12-10 fixture test (renamed file expands to old/new contents at merge-base/head; unchanged path refused with `This file is not part of the change request.`; binary contents refused). GitHub provider path; non-GitHub identities refuse, matching upstream's capability gate |
| `pullRequests.filesViewed` | WS (`src/ws.rs` → `forge::pr_files_viewed`: paged GraphQL `viewerViewedState`, 5-page cap → `truncated`, VIEWED/DISMISSED mapping ported; non-GitHub → upstream's "does not track" defect) | Partial | Exercised 2026-12-09 by the fixture-gh websocket test (viewed/unviewed/dismissed rows). Gaps: environment-local viewed store not implemented (GitHub host store only), typed errors not reproduced |
| `pullRequests.setFilesViewed` | WS (`src/ws.rs` → `forge::pr_set_files_viewed`: PR node-id read, then one aliased mark/unmark GraphQL mutation, last-toggle-wins per path; ≤500 files validated) | Partial | Same fixture test (captured mutation document + node id + paths). Gaps as filesViewed; `revision` ignored (host store has no revision concept upstream either) |
| `pullRequests.changeBreakdown` | WS (`src/ws.rs` → `forge::pr_file_stats` paged GraphQL + `forge::classify_changed_file`/`summarize_changed_files` ported from upstream `changedFileKind.ts`) | Partial | Exercised 2026-12-09 by the fixture-gh websocket test (all five buckets) and `forge::tests::classify_changed_file_matches_upstream_buckets`. Gaps: truncated (>5 pages) → null like upstream; non-GitHub → null (no file-stats driver) |
| `pullRequests.runAction` | WS routes actions per provider: Cursor Origin (`cursor_origin::run_action`), TanStack Source, GitHub (`forge::pr_run_action`: merge with method + expected-head pin, ready/draft/close/reopen, enable/disable auto-merge, update-branch, delete-branch, revert via the GraphQL `revertPullRequest` mutation on the PR node id, approve-workflows with upstream's unique-head check + per-run head re-read/re-list; native stack actions when `stackNumber`+`expectedStackHeads` are sent — pin validation, `merge-async` PUT + poll, enable/disable auto-merge with GraphQL `includeStack: true`, update-branch branch-access check + cascade rebase), GitLab/Forgejo REST (`extra_forges::run_action`: Forgejo merge carries `delete_branch_after_merge` from the repo default + `head_commit_id` pin with merged-recheck on refusal, disable-auto-merge `DELETE pulls/{n}/merge`, update-branch `POST pulls/{n}/update?style=`; draft/delete-branch refused as upstream refuses them), Bitbucket Cloud REST (`more_forges::run_action`: merge with upstream merge-strategy mapping, decline; other actions refused per its action set), Azure DevOps REST (`more_forges::run_action`: completed/abandoned/active status, draft flags, auto-complete via profile id + completionOptions, update-branch no-op as upstream's empty-args update); `replyWithSummary` returns the post-action summary; the web forge panels (`panels.rs` `RemoteForge::run_action` + per-PR action form) dispatch the same backends | Exercised | Cursor Origin + TanStack fixtures, 2026-12-10 `pull_requests_run_action_update_and_comment_with_fixture_gh` extended (revert mutation captured with the node id; approve-workflows unique-head/head-changed refusals with the fixture head moving mid-approval; stack merge PUT+poll captured, moved-head pin refused before any write, stack enable/disable `includeStack: true` captured, stack update-branch rebase gate + branch-access refusal), loopback-recorded GitLab writes, Forgejo writes in `forgejo_detail_checks_and_summary_over_websocket_with_loopback_fixture` (delete-branch-after-merge default + head_commit_id in the merge body, DELETE merge for disable, `update?style=rebase`, draft/delete-branch/stackNumber refused), recorded Bitbucket writes in `bitbucket_detail_checks_and_summary_over_websocket_with_loopback_fixture` (merge squash strategy, decline, draft refused) and recorded Azure writes in `azure_detail_and_summary_over_websocket_with_loopback_fixture` (completed+squashMerge, abandoned, active, isDraft both ways, autoCompleteSetBy set+cleared, revert refused), cascade-rebase unit tests `cascade_rebase_replays_layers_onto_new_base_and_pushes_with_lease` + `cascade_rebase_conflict_aborts_without_pushing` (real git against a local bare remote), web controls in `forge_panel_action_controls_run_through_fixture_gh` plus a live scratch-server POST (`pr close 42` captured; screenshots `/home/t3code/workbench-forge2-verification/{workbench-source-control,upstream-pull-requests}.png`). Writes require an operator. Stated simplifications: Azure auto-complete is the REST analogue of upstream's `az` flags (live acceptance unverified — owner credentials); the cascade rebase pushes through the checkout's origin URL when resolvable (token via `gh auth token` in git-config env, upstream's `credentialFor` role) and its WS path is exercised through the gates/access refusal (no live GitHub stack exists here — the rebase mechanics are unit-exercised against a bare remote); approve-workflows always lists runs over REST (upstream's detail-read run cache is an optimization with the same result); the web panel offers no stack scope (stack actions ride WS, as upstream gates them to stack-aware clients) |
| `pullRequests.update` | WS (`src/ws.rs` via `pr_write_target`: full refs resolve any state, repository-less refs fall back to the listed row; GitHub `forge::pr_update` via `gh pr edit`, GitLab PUT / Forgejo PATCH via `extra_forges::update_review`, Bitbucket partial PUT / Azure PATCH via `more_forges::update_review`, Cursor Origin existing path; maintainerCanModify refused) | Exercised | 2026-12-09 defect path plus 2026-12-10 `pull_requests_run_action_update_and_comment_with_fixture_gh` (captured `pr edit 42 --title=…` + body file; maintainerCanModify refused), loopback-recorded GitLab/Forgejo title updates, and 2026-12-10 recorded Bitbucket PUT (title-only, no description key) and Azure PATCH title writes in their loopback detail tests |
| `pullRequests.comment` | WS (`src/ws.rs` via `pr_write_target`: GitHub `forge::pr_comment` via `gh pr comment --body-file`, GitLab MR notes / Forgejo issue comments via `extra_forges::comment_review`, Bitbucket `content.raw` comments via `more_forges::comment_review`, Cursor Origin existing path) | Exercised | 2026-12-09 defect path plus the same 2026-12-10 fixture test (captured `pr comment 42` + body file), loopback-recorded GitLab note / Forgejo comment writes, the Cursor Origin loopback fixture, and the 2026-12-10 recorded Bitbucket comment write. Azure comments refuse exactly as upstream refuses them (its driver reports `comment: false` and its comment operation is unsupported by design — verified in the pinned upstream provider and asserted in `azure_detail_and_summary_over_websocket_with_loopback_fixture`: detail `capabilities.comment == false` and a comment attempt fails); the earlier 'thread creation not ported' framing is withdrawn |
| `pullRequests.updateComment` | WS (`src/ws.rs` → `forge::pr_update_comment`: belongs-to-PR subject check, then `UpdateIssueComment`/`UpdatePullRequestReviewComment` mutation by kind) | Partial | Exercised 2026-12-09 by the fixture-gh websocket test (both kinds captured; wrong-PR subject refused). Gaps: capability/viewer-permission gating replaced by GitHub-only + belongs check; typed errors not reproduced |
| `pullRequests.submitReview` | WS (`src/ws.rs` → `forge::pr_submit_review` via REST `POST …/pulls/{n}/reviews`, porting `buildReviewSubmission`: verdict events, added/deleted/context sides, one-line range collapse; `expectedHeadSha` pinned against the summary read with upstream's exact refusal) | Partial | Same fixture test (APPROVE + commit_id, collapsed range, LEFT context line, stale-head refusal). Gaps: GitHub only; viewer verdict permission not checked |
| `pullRequests.replyToThread` | WS (`src/ws.rs` → `forge::pr_reply_to_thread`: belongs check + `addPullRequestReviewThreadReply`) | Partial | Same fixture test (mutation captured). Gaps as updateComment |
| `pullRequests.setThreadResolution` | WS (`src/ws.rs` → `forge::pr_set_thread_resolution`: belongs check + resolve/unresolve mutation by `resolved`) | Partial | Same fixture test (both mutation names captured). Gaps as updateComment |
| `pullRequests.setReaction` | WS (`src/ws.rs` → `forge::pr_set_reaction`: content-table mapping to GraphQL enums, PR node-id subject when none given, belongs check for explicit subjects) | Partial | Same fixture test (add THUMBS_UP on the PR node, remove HEART on a thread subject). Gaps as updateComment |
| `pullRequests.invalidate` | WS (`src/ws.rs` `pull_requests_invalidate` + `emit_pr_refresh`: global emit, or scoped to the resolved/raw reference on resolution failure, upstream-style; `filesViewedOnly` is a no-op success) | Partial | Exercised 2026-12-09 by the fixture-gh websocket test (unscoped subscriber saw revision 1; scoped replay carried reason `invalidate`). Read-scope since 2026-12-10 (upstream `RpcAuthorization.ts` lists invalidate/reportState as orchestration-read; both added to `READ_METHODS` and the reportState test drives it from a read-only device). Gaps: no read cache exists to forget (every read re-fetches), files-viewed epochs not modelled |
| `pullRequests.reportState` | WS (`src/ws.rs` `pull_requests_report_state`: canonical key from the resolved ref, `PullRequestState` literal validation, 5-minute identical-report dedupe in `App.pr_refresh_state`; non-deduped reports publish `{host, repository, number}` on `App.pr_state_changes` and the sync consumer re-reads the provider summary via `pull_requests_summary`, storing the snapshot (`pr_snapshot_from_summary`, upstream `snapshotFieldsOf`) on every linked thread row with `store::sync_pull_request_snapshot` and waking changed threads; links carry url/source/linkedAt/snapshot into the thread projection and shell rows (`server::pull_request_links_value`)) | Exercised | 2026-12-10 `tests/http.rs pull_requests_report_state_syncs_linked_snapshot_without_overriding_reads` (read-only device reports `merged` while fixture `gh` says open: exactly one summary re-read, projection snapshot = provider state/title/branches/counts with `syncedAt`, `pullRequests.detail` still open — reports never outrank reads, per upstream's separate `reportedStates`; identical re-report deduped with no re-read and unchanged `syncedAt`; draft change re-syncs; invalid state literal refused) plus the refresh/linked fixture test's repeated-report acceptance. Read-scope like upstream (`READ_METHODS`, `RpcAuthorization.ts`). Stack sibling-linking in the sync sweep is not modelled (link `stack` stays null) |
| `pullRequests.subscribeRefreshes` | WS stream (`src/ws.rs` `pull_requests_refresh_stream`: unscoped bare revisions, scoped full events with latest-event replay and lag coalescing; mutation handlers emit reason `mutation`) | Partial | Exercised 2026-12-09 by the fixture-gh websocket test (unscoped revision chunk, scoped replay with streamId/reason, Interrupt stops). Gaps: `turn`/`turn-pushed`/`checks-rerun` reasons unwired (no turn→PR linkage model), no sibling-project scope matching |
| `pullRequests.subscribeLinkedThreadRefreshes` | WS stream (`src/ws.rs` `pull_requests_linked_refresh_stream` over the App watch counter; current value replayed when >0, then increments; panels PR-creation writer bumps it) | Partial | Same fixture test (creation through the HTTP route produced chunk `1`). Gaps: reorder/link-change detector of upstream (projection diffing) not modelled — bumps only on local link creation |
| `pullRequests.requestReviewers` | WS (`src/ws.rs` → `gh pr edit --add-reviewer/--remove-reviewer`, GitHub only) | Partial | Wired 2026-12-09 (same defect path as comment; no live GitHub exercised). Gap: reviewer kind (user/team) not distinguished |
| `pullRequests.setLabels` | WS (`src/ws.rs` → `gh pr edit --add-label/--remove-label`, GitHub only) | Partial | Exercised 2026-12-09 (defect path over websocket) |
| `pullRequests.reviewerCandidates` | WS (`src/ws.rs` → `forge::pr_reviewer_candidates` via GraphQL `assignableUsers` + `reviewRequests`, porting upstream `toReviewerCandidates`: requested users/teams first, author excluded, query narrows to host matches) | Partial | Exercised 2026-12-09 by the fixture-gh websocket test (team + requested user + assignable user; queried call narrows to the host-matched user). Gaps: GitHub only, typed errors not reproduced |
| `pullRequests.labelCandidates` | WS (`src/ws.rs` → `forge::pr_label_candidates` via `gh label list --limit=100` + applied labels from `gh pr view`, porting upstream `toLabelCandidates` missing-applied-first merge) | Partial | Same fixture test (applied-missing first with null color/description). Gaps: `truncated` approximated by a full 100-label page (upstream reads `pageInfo.hasNextPage`); GitHub only |
| `issues.list` | WS `issues.list` (`src/ws.rs`: upstream `IssueService.list` over stored project→tracker bindings — bound scopes read once per cursor key (`<host> [<account>/]<scope>`), host narrowing, project/exclude filters, involvement viewers per host/account read only when narrowed, per-scope failures as project errors with upstream tracker-detail mapping, a host unusable only when every account failed unauthenticated, entries merged newest-first by updated/created, `nextCursors` per scope, `scopes` echoed); `GET /api/v1/issue-trackers/{kind}/scopes/{scope}/issues` | Exercised | 2026-12-10 `tests/http.rs issues_bindings_connect_bind_and_list_over_loopback_stubs` (bound ENG scope lists through the stored credential with projectId/projectTitle injected, continuation cursors read the next slice, assigned-involvement resolves the Linear viewer, additionalScopes read alongside) plus the probe test's unbound-project empty listing. Gaps: git-host tracker candidates are not merged (standalone bindings only; forge-host issues stay on the forge panels), live-network verification needs owner credentials |
| `issues.detail` | WS `issues.detail` (`src/ws.rs` → `linear_get_issue`/`jira_get_issue`, + projectId/projectTitle/writable); `GET .../issues/{key}` | Exercised | 2026-12-10 `tests/http.rs issues_ws_methods_run_over_loopback_linear_and_jira_stubs` (real websocket: Linear detail from a loopback GraphQL stub — key/title/projectId/writable/commentsCursor; Jira detail from a loopback REST stub — viewerPermissions/states/first comment page) plus the `src/issue_tracker.rs` unit fixtures. Credentials resolve binding account → stored account → host env (`resolve_ws_tracker`, Batch 4). Gap: typed IssueRpcError not reproduced (Die defects, transport-wide) |
| `issues.comments` | WS `issues.comments` (cursor page → tracker drivers); `GET .../issues/{key}/comments` | Exercised | 2026-12-10 `issues_ws_methods_run_over_loopback_linear_and_jira_stubs` (Linear `T3Comments` cursor page ends with `nextCursor: null`; Jira comment page past `startAt=1`) plus driver unit fixtures. Live-network verification needs owner credentials (Needs owner input) |
| `issues.templates` | WS `issues.templates` (`src/ws.rs` → `linear_templates` porting upstream `toTemplate`: team templates read in the `T3Team` scope query, body-shaped ones inline with label/assignee resolution, form/rich ones as external `linear.app/team/<KEY>/new?template=…` links, non-issue types skipped, `templateData` read as JSON string or object; Jira → upstream's unsupported defect) | Exercised | 2026-12-10 `src/issue_tracker.rs` unit test `linear_templates_map_body_external_and_skip_non_issue` (body/external/descriptionData/non-issue mapping) and `tests/http.rs issues_ws_methods_run_over_loopback_linear_and_jira_stubs` (Linear success over WS incl. external URL; Jira Failure "This tracker does not support issue templates." matching upstream `capabilities.templates: false`; unconfigured Linear fails like detail — the probe test's old empty-list stub assertion was updated to that). Typed IssueRpcError not reproduced |
| `issues.candidates` | WS `issues.candidates` (→ `linear_candidates`/`jira_candidates`); `GET .../scopes/{scope}/candidates` | Exercised | 2026-12-10 `issues_ws_methods_run_over_loopback_linear_and_jira_stubs` (Linear team+workspace labels with descriptions and members as assignees; Jira label catalogue + assignable-user search with `assigneeSearch: true`). Live-network verification needs owner credentials |
| `issues.create` | WS `issues.create` (→ tracker create drivers); `POST .../issues`, panel `/issues/create` | Exercised | 2026-12-10 `issues_ws_methods_run_over_loopback_linear_and_jira_stubs` (Linear `T3IssueCreate` with team/label/assignee ids resolved in-scope → ENG-5; Jira createmeta Task-preferred + assignable resolution → ENG-9, recorded at the loopback stubs) plus driver unit writes tests. Live-network verification needs owner credentials |
| `issues.comment` | WS `issues.comment` (→ create-comment drivers, audience mapped); `POST .../issues/{key}/comment` | Exercised | 2026-12-10 `issues_ws_methods_run_over_loopback_linear_and_jira_stubs` (Linear `T3CommentCreate` on the resolved issue id after the team check; Jira POST comment carrying the `sd.public.comment` audience property; Void success as null value). Live-network verification needs owner credentials |
| `issues.update` | WS `issues.update` (present-fields patch → tracker update drivers); `POST .../issues/{key}/update` | Exercised | 2026-12-10 `issues_ws_methods_run_over_loopback_linear_and_jira_stubs` (Linear `T3IssueUpdate` title patch; Jira PUT with `fields.summary` recorded at the stub; empty patch remains a defect). Live-network verification needs owner credentials |
| `issues.setState` | WS `issues.setState` (→ set-state drivers by state name); `POST .../issues/{key}/state` | Exercised | 2026-12-10 `issues_ws_methods_run_over_loopback_linear_and_jira_stubs` (Linear resolves state name → `stateId` in the team scope; Jira posts transition 31 for "Done", recorded at the stub). Live-network verification needs owner credentials |
| `issues.react` | WS `issues.react` (Linear only → `linear_set_reaction`); `POST .../issues/{key}/reaction` | Exercised | 2026-12-10 `issues_ws_methods_run_over_loopback_linear_and_jira_stubs` (Linear `T3ReactionCreate` heart on the resolved issue; Jira refused "unsupported tracker kind: jira", matching upstream's `reactions: false` gate as a Die defect). Live-network verification needs owner credentials |
| `issues.linkedThreads` | WS (`src/ws.rs`: threads linked to `(tracker, host, scope, key)`; `host` column captured at link time via `link_issue_with_host`, legacy rows resolve to the tracker public host) | Exercised | 2026-12-10 `websocket_rpc_probe_projection_subscribe_and_launch` (public-host `linear.app` query finds the thread; a non-public host returns no threads) |
| `issueTrackers.list` | `GET /api/v1/issue-trackers` (`src/tracker_panel.rs`: Linear/Jira/GitHub catalogue and `/issues` panel without a network probe) | Exercised | `tests/http.rs issue_tracker_catalogue_and_panel_are_available_without_a_network_probe`: the catalogue and issue panel render without contacting a tracker. |
| `issueTrackers.connect` | WS `issueTrackers.connect` (`src/ws.rs`: probe-then-store per upstream — required-field validation with upstream's exact refusal details, held-elsewhere duplicate refusal, first-account replace, `addAccount` minting an account id, null-token disconnect clearing that account's bindings; credentials stored in the local settings store under `__issue_tracker_accounts`, stripped from merged ServerSettings and never returned) | Exercised | 2026-12-10 `issues_bindings_connect_bind_and_list_over_loopback_stubs` (Linear connect probes via stub viewer → connected + scopes, same-credential second account refused, distinct addAccount succeeds with an account id, Jira missing-field refusal "Jira needs its site too." then site+email connect against the loopback stub, null-token disconnect clears credential + bindings while the added account survives, no token material in list output). Stated simplifications: credentials live in the settings store rather than upstream's secret store; the host-env credential acts as the de-facto first account for status/resolution when nothing is stored (typed IssueTrackerConnectionError not reproduced, Die defects) |
| `issueTrackers.bindProject` | WS `issueTrackers.bindProject` (`src/ws.rs`: normalized `{tracker, accountId?, scope, additionalScopes?}` stored per project under `__issue_tracker_bindings`; account must be saved, unbind leaves a differently-accounted binding alone per upstream's older-client guard) | Exercised | Same 2026-12-10 loopback test (bind succeeds, unknown account and unknown tracker refused with upstream details, additionalScopes persist and widen the listing, disconnect clears bindings). Live-network verification needs owner credentials |
| `sourceControl.lookupRepository` | WS `sourceControl.lookupRepository` (`src/ws.rs`: cwd forge detect/origin parse, else provider-host construction) | Partial | Exercised 2026-12-09 (github owner/repo construction). Gaps: no live host verification, azure sshUrl is approximate, provider payload wins over detected kind only on the fallback path |
| `sourceControl.cloneRepository` | WS `sourceControl.cloneRepository` (`src/ws.rs` → `workspace::clone_repo_progress` with the upstream 120s sync budget; provider+repository or remoteUrl construction, `protocol` honoured, returned `remoteUrl` redacted, `repository` info populated when provider+repository are given) | Exercised | 2026-12-10 `tests/http.rs project_clone_progress_cancel_retry_and_repository_info_with_fixture_git` (https info `{provider, nameWithOwner, url, sshUrl}` and ssh-protocol `git@github.com:example/repo.git` remote URL) plus the 2026-12-09 local-path clone over a real websocket. Authenticated https/ssh transports and the ssh↔https fallback need live credentials (Needs owner input) |
| `sourceControl.publishRepository` | WS `sourceControl.publishRepository` via GitHub CLI or Cursor Origin REST repository creation and git remote setup/push | Partial | The existing GitHub fixture exercises the unmatched-provider path. Cursor Origin publish returns `remote_added` for a checkout with no commits and `pushed` after a push. Authenticated publish against either hosted service is unverified here. GitLab/Forgejo publish remains pending. |
| `sourceControl.signInStart` / `sourceControl.signInWait` / `sourceControl.signInCancel` | `gh` auth on host (GitHub only) | Partial |
| `sourceControl.appAccess` | WS (`src/ws.rs` → `{status:"signed-out"}`; forge access here is user-token/`gh` based, never a forge-app installation) | Exercised | Exercised 2026-12-09 by the ws-sweep test. No forge-app installation exists on this host, so signed-out is the truthful contract result. |
| `sourceControl.starred` | WS (`src/ws.rs` → `forge::gh_api GET user/starred/{repo}` (github.com only — the only driver upstream registers `isRepositoryStarred` for); false on any failure per upstream's cannot-say contract) | Exercised | 2026-12-10 `tests/http.rs source_control_starred_and_star_with_fixture_gh` (starred repo → true, 404 → false, non-GitHub provider → false) plus the earlier no-auth false path |
| `sourceControl.star` | WS (`src/ws.rs` → `gh_api PUT user/starred/{repo}`; false on refusal) | Exercised | Same 2026-12-10 fixture test (PUT success → true) |
| `projectClone.start` | WS (`src/ws.rs`: tracked state in `App.project_clones` with global monotonic sequence, streamed `git clone --progress` stage/percent/detail, stall flag after 20s without output, overlap refusal, project created at the destination when missing, done snapshots evicted after 30s) | Exercised | Same 2026-12-10 fixture-git test (counting→receiving progress with percent 75 over `subscribeProjectClones`, overlapping start refused, start-created project registered at the destination) and `ws_sweep_peer_handoff_relay_clone_and_session_import` (local bare remote reaches done with files on disk) |
| `projectClone.cancel` | WS (`src/ws.rs` → `{applied}`; aborts the clone task, which kills the git child via `kill_on_drop`, then discards the `.git`-bearing partial checkout preserving the empty destination) | Exercised | Same 2026-12-10 test (cancel during the fixture's 60s sleep applies, phase `cancelled` streams, partial `.git` destination is discarded) |
| `projectClone.retry` | WS (`src/ws.rs` → `{applied}`; discards the partial destination first, resets to running/connecting with a fresh global sequence, respawns from the stored url/repository info) | Exercised | Same test (cancelled clone retries to `done` at percent 100 with README on disk; `ws_sweep` re-checks `applied:false` after done) |
| `subscribeProjectClones` | WS stream (`src/ws.rs`: full snapshot-array chunks on connect and per clone-state change via watch counter) | Partial | Same test (done snapshot observed). Gaps as start |

### 5g. subscriptions

| WS method | Rust analogue | Status |
|---|---|---|
| `subscribeVcsStatus` | WS `subscribeVcsStatus` (`src/ws.rs`: snapshot chunk with local provider info + remote branch PR + refsRevision, then 2s-polled localUpdated/remoteUpdated; PR re-resolved only when refs or branch move, revision bumps on ref-digest change) | Exercised | 2026-12-09 localUpdated run plus 2026-12-10 `tests/http.rs subscribe_vcs_status_streams_remote_pr_and_refs_revision` (snapshot remote.pr #42, local.sourceControlProvider github, refsRevision 0 → `git branch` emits remoteUpdated with refsRevision 1). Polling transport instead of fs-watch, as on other Exercised streams |
| `subscribeVcsBranch` | WS stream (`src/ws.rs`: initial branch status + 2s-polled changes) | Partial | Exercised 2026-12-09 over a real websocket. Gap: polling instead of git watch; refreshBranch shares the same status_detail path |
| `vcs.refreshBranch` | git panel | Partial |
| `subscribeWorktreeSetup` | WS stream (`src/ws.rs`: emits `null` (no active attempt) then holds; worktree creation here is synchronous so no attempt is ever active) | Partial | Exercised 2026-12-09 by the ws-sweep test (null chunk, Interrupt stops). Gaps: no staged setup pipeline (fetch/checkout/submodules/setup-script/agent stages) exists to report |
| `worktreeSetup.cancel` | WS (`src/ws.rs` → `{cancelled:false}` always) | Partial | Same test. Gap as subscribeWorktreeSetup |
| `subscribeTerminalMetadata` | WS `subscribeTerminalMetadata` (`src/ws.rs`: snapshot chunk + upsert/remove diffed from `pty::Terminals::session_snapshots`, keyed `(threadId, terminalId)`) | Exercised | 2026-12-09 over a real websocket, updated 2026-12-10 with the keyed multi-terminal suite (real terminalIds, status/pid/exit codes, `hasRunningSubprocess` from live child processes on Linux). Polling transport (2s tick) rather than event-driven upserts; event shapes identical |
| `subscribePreviewEvents` | WS broadcast of opened, navigated, resized, failed, and closed events from `src/preview.rs` (upstream `PreviewEvent` union incl. base threadId/tabId/createdAt/serverEpoch/revision) | Exercised | Same 2026-12-10 lifecycle test: opened → navigated (reported) → resized → failed (reported LoadFailed shape) → closed sequence over one subscription with monotonic revisions and a stable epoch; Interrupt stops it. Desktop/gateway emitters beyond this server's registry do not exist here |
| `subscribeHtmlPreviewTheme` | WS stream (`src/ws.rs`: validates appearance/colors, stores per-thread theme in `App.html_preview_themes`, acks `true`, holds open) | Partial | Exercised 2026-12-09 by the ws-sweep test. Gaps: stored themes have no desktop-preview consumer (no interactive previews), color validation is pattern-level |
| `subscribeDiscoveredLocalServers` | WS stream and Linux TCP listener discovery for running terminal descendants (`src/local_servers.rs`) | Partial | 2026-12-09 live websocket received an empty snapshot, a scratch PTY-owned HTTP listener with thread attribution, then removal after terminal shutdown. A separate listener stayed out of the results. Configured URL probing, agent attribution, other interfaces, and non-Linux discovery remain pending. |
| `subscribeDeviceState` | WS stream (`src/ws.rs` `device_state_stream` + `device_host::HostState`: current state chunk, then a fresh state on every host revision bump) | Partial | Exercised 2026-12-09 by the ws-sweep test (`hostStatus: disabled`, local host present, empty devices/sessions) and the device-host lifecycle test for list/configure revisions. Gaps: state is the cached listing (discovery happens on `device.list`/open/detail, not on subscribe); only the local host is reported |
| `subscribeServerConfig` | WS `subscribeServerConfig` (`src/ws.rs`: snapshot chunk, then full snapshot resend per store update) | Partial | Exercised 2026-12-09 over a real websocket. Gaps: no settingsPatched/provider-delta events, subscribe options (digests/omit flags) ignored |
| `subscribeServerLifecycle` | WS `subscribeServerLifecycle` (`src/ws.rs`: welcome+ready chunks, then held open) | Partial | Exercised 2026-12-09 over a real websocket. Gaps: bootstrap fields static (`complete`, no project/thread ids), no legacy-migration or update-outcome events |
| `subscribeAuthAccess` | WS stream (`src/ws.rs`: snapshot events from device pairings/sessions, resent on change) | Partial | Exercised 2026-12-09 over a real websocket. Gaps: no per-link/session upsert events (full snapshots only), client metadata is `{deviceType:"unknown"}`, connected always false |
| `subscribeResourceTelemetry` | WS stream (`src/ws.rs`: 5s snapshots from the retained ring — real cumulative cpuTimeMs, io totals/rates, peak RSS per identity, server/server-child/provider/terminal categories; power honestly unknown/stale) | Exercised | 2026-12-09 ws-sweep shape check, upgraded 2026-12-10 to ring-backed counters (same sampler as the history RPCs, exercised by `resource_telemetry_history_retains_sampler_buckets`). No native sidecar exists, so health stays `degraded`/`unavailable` by design |

### 5h. Orchestration v2 (`ORCHESTRATION_V2_WS_METHODS`, `orchestrationV2.ts:4533`)

Rust analogue for the thread lifecycle subset: REST thread CRUD + send/cancel/
archive/pin + SSE events (`src/server.rs:165-179`). The dispatch-command
protocol, projections, and subscriptions are Pending.

| WS method | Rust analogue | Status |
|---|---|---|
| `orchestration.dispatchCommand` | WS `orchestration.dispatchCommand` (`src/ws.rs` subset: thread.create/archive/unarchive/pin/unpin/stop, thread.metadata.update (title only), thread.runtime-mode.set, thread.model-selection.set/provider.switch, message.dispatch (start_immediately/queue_after_active, text-only), runtime-request.respond (decision only)); REST thread actions remain the form analogue | Partial | Exercised 2026-12-09 over a real websocket (pin/metadata/runtime-mode/create apply to store; defer_start is an honest defect; thread.snooze/thread.unsnooze implemented in the SidebarThreadRow batch). Gaps: remaining ~35 command types are `unsupported command` defects; client-minted ids ignored (store-assigned numeric); `sequence` is max message id, not a global event sequence; no command-id dedupe/log |
| `orchestration.getTurnDiff` | WS `orchestration.getTurnDiff` (`src/ws.rs` → per-run stored diffs, turn counts index runs); run-diff panel | Partial | Exercised 2026-12-09 over a real websocket. Gaps: range patch approximated by the last run's `after` diff (no true checkpoint-to-checkpoint diff), `ignoreWhitespace` ignored, multi-repo `repositories` omitted |
| `orchestration.getFullThreadDiff` | WS `orchestration.getFullThreadDiff` (`src/ws.rs`, same builder with from=0) | Partial | Exercised 2026-12-09. Gaps as getTurnDiff |
| `orchestration.searchThreads` | WS `orchestration.searchThreads` (`src/ws.rs` → `store::search`, hits mapped to `OrchestrationThreadSearchMatch`); `GET /api/v1/search` | Partial | Exercised 2026-12-09 over a real websocket. Gaps: quality scores omitted, `olderSettledBefore` extra rows not implemented, title-only hits use `source:user` with null timestamp |
| `orchestration.searchThread` | WS `orchestration.searchThread` (`src/ws.rs`: case-sensitive occurrence find over user/assistant messages); `GET /api/v1/search` | Partial | Exercised 2026-12-09 over a real websocket. Gaps: no streaming variant results, navigation summary omitted, theme/skills payload ignored |
| `orchestration.searchThreadStream` | WS stream (`src/ws.rs` stream_loop branch reusing `search_thread`, one result chunk then stream completes) | Partial | Exercised 2026-12-09 by the ws-sweep test (totalMatches 1 chunk). Gaps: single final chunk instead of upstream's progressive results; theme/skills payload ignored as in searchThread |
| `orchestration.getArchivedShellSnapshot` | WS `orchestration.getArchivedShellSnapshot` (`src/ws.rs` → shell value, archived threads) | Partial | Exercised 2026-12-09 over a real websocket. Gaps: compact-wire options ignored |
| `orchestration.getThreadFamily` | WS `orchestration.getThreadFamily` (`src/ws.rs`: root-subtree filter over shell rows via parent-chain walk) | Partial | Exercised 2026-12-09. Gaps: forks have no distinct lineage kind (delegates only), compact options ignored |
| `orchestration.getThreadTitles` | WS `orchestration.getThreadTitles` (`src/ws.rs` record of existing threads incl. archived) | Exercised | Exercised 2026-12-09 over a real websocket: known ids return their titles, unknown ids are absent. |
| `orchestration.getThreadLinkMetadata` | WS `orchestration.getThreadLinkMetadata` (`src/ws.rs` `{title, projectId}` record) | Exercised | Exercised 2026-12-09 over a real websocket; the record shape and unknown-id handling are complete. |
| `orchestration.getWorktreeThreadIds` | WS `orchestration.getWorktreeThreadIds` (`src/ws.rs` cwd equality over active+archived, canonicalizing both the request and stored cwd) | Exercised | `tests/http.rs get_worktree_thread_ids_matches_through_a_symlinked_path`: both the real path and a symlink alias return the thread; the existing ws-sweep covers the no-match case. |
| `orchestration.getOlderSettledThreads` | WS `orchestration.getOlderSettledThreads` (`src/ws.rs`: settled = non-running active threads, settledAt = latest message ts; cursor/limit/counts) | Partial | Exercised 2026-12-09. Gaps: no true settle-time tracking (derived from messages), compact options ignored |
| `orchestration.getThreadProjection` | WS `orchestration.getThreadProjection` (`src/ws.rs`) reusing the HTTP projection builder; also `GET /api/orchestration/threads/{id}` | Partial | Exercised 2026-12-09 over a real websocket. Gaps: `fields`/`subagentId` slicing ignored, projection gaps as in §4b threadSnapshot |
| `orchestration.getWorkflowScript` | WS (`src/ws.rs`: absolute `.js` path canonicalised under `~/.claude/projects`, 256 KiB cap with `truncated`, upstream reasons as defect strings) | Exercised | Existing ws-sweep test covers a contained read plus outside-root and relative-path refusals against a fixture HOME. Typed error bodies are the transport-wide Die-defect difference documented in §5. |
| `orchestration.getNativeChildWork` | WS `orchestration.getNativeChildWork` (`src/ws.rs`: delegate children as native child work with message steps, last 50) | Partial | Exercised 2026-12-09 over a real websocket. Gaps: provider-native subagents don't exist in our model (delegates only), steps are message-level (no toolCalls), conversationId falls back to thread id when no session |
| `orchestration.stopWorkflow` | WS honest defect (`src/ws.rs`: "Workflow subagent not found: no native subagents run on this server") | Partial | Exercised 2026-12-09 by the ws-sweep test. Gap: no workflow subagents exist to stop (workflows have no engine, §5e) |
| `orchestration.forceStopThread` | WS `orchestration.forceStopThread` (`src/ws.rs` → `App::cancel`, runId supersede check); `POST .../cancel` | Partial | Exercised 2026-12-09 (idle thread = defect). Gaps: outcome always `killed` (no released/releasing/shared distinction), typed superseded error not reproduced |
| `orchestration.getTurnItem` | WS `orchestration.getTurnItem` (`src/ws.rs` → projected turn item by message id, null when absent) | Partial | Exercised 2026-12-09. Gaps: only message-backed items exist (no tool/plan items), revision ignored |
| `orchestration.launchThread` | WS `orchestration.launchThread` (`src/ws.rs`): root/worktree/existing_worktree strategies, resume by threadId, initialMessage send; also `POST /api/v1/threads` | Partial | Exercised 2026-12-09 over a real websocket (create + resume). Gaps: `commandId` not logged (no dedupe), title generation/group ignored, `worktree` strategy maps baseRef→branch approx |
| `orchestration.subscribeShell` | WS `orchestration.subscribeShell` (`src/ws.rs`): snapshot chunk then full re-snapshot per update; also SSE `GET /api/v1/threads/{id}/events` (per-thread) | Partial | Exercised 2026-12-09 (initial chunk, resend on pin update, silence after Interrupt). Gaps: no `thread.updated`/`thread.patched` deltas, no cursor/resume replay, ack frames ignored |
| `orchestration.subscribeThread` | WS `orchestration.subscribeThread` (`src/ws.rs`): snapshot chunk then full re-snapshot per thread update; also SSE events | Partial | Exercised 2026-12-09 (initial chunk, resend on pin update, silence after Interrupt). Gaps: no domain-event/text-delta items, `afterSequence` resume ignored |
| `orchestration.subscribeCommandOutput` | WS `orchestration.subscribeCommandOutput` (`src/ws.rs`: replace frame from the item message, append frames for later messages on update) | Partial | Exercised 2026-12-09 over a real websocket. Gaps: itemId must be a message id (no per-tool-call output streams), appends are whole later messages not raw PTY output, running flag derived from thread status |
| `orchestration.subscribePromptSuggestion` | WS stream (`src/ws.rs`: emits `null` (no suggestion model) then holds) | Partial | Exercised 2026-12-09 by the ws-sweep test. Gap: suggestions are never computed (no text-generation backend) |

---

## 6. Provider adapters

Upstream: packages `provider-core`, `provider-acp`, `provider-acp-registry`,
`provider-cursor`, `provider-fx`, `provider-kiro`, `provider-muse`,
`provider-opencode`, `provider-pi`, `provider-testing`; server drivers in
`apps/server/src/provider/Drivers/` (`ClaudeDriver`, `CodexDriver`,
`AntigravityDriver`, …) and `apps/server/src/orchestration-v2/Adapters/`.
Rust dispatch: `provider::run` (`src/provider.rs:220`) → `acp` |
`extra_providers` | CLI subprocess; catalog `provider::providers()`
(`src/provider.rs` test expects exactly 11 entries since 2026-12-09, incl. cursor + antigravity).

| Upstream adapter | Rust counterpart | Status | Evidence / gap |
|---|---|---|---|
| Codex (`CodexDriver.ts`, `effect-codex-app-server`) | `codex` CLI (`src/provider.rs`) + `codex-app` approvals (`src/codex_app.rs`) | Partial | CLI + app-server approval subset; no managed token broker/profile flows |
| Claude Code (`ClaudeDriver.ts`) | `claude` CLI (`src/provider.rs`; skills/home/usage drivers absent) | Partial | Basic stream; Claude skills dispatch/usage readers absent |
| OpenCode (`provider-opencode`) | `opencode` CLI (`src/provider.rs`) | Partial | CLI subset; upstream SDK/provider-config scope larger |
| Pi (`provider-pi`) | `pi` (`src/extra_providers.rs` `ProviderKind::Pi`) | Exercised | `cargo test --lib extra_providers::tests::pi_stub_run_streams_model_and_session`: a stub `pi` streams model/session events, with cancel and command-only prompt paths covered by the neighbouring Pi stub tests. |
| Kiro (`provider-kiro`) | `kiro`/`kiro-cli` ACP flavour (`src/extra_providers.rs:1049`) | Exercised | `cargo test --lib extra_providers::tests::kiro_stub_run_sets_model_autopilot_and_streams`: a stub ACP agent receives the model/autopilot setup and streams the turn; resume/cancel covered by the neighbouring Kiro tests. |
| Muse (`provider-muse`) | `muse` internal RPC (`src/extra_providers.rs:2596 muse_*`) | Exercised | `cargo test --lib extra_providers::tests::muse_stub_run_streams_and_uses_safe_serve_args`: a stub Muse server streams a turn with the safe serve arguments; approval/resume/cancel covered by the neighbouring Muse tests. |
| fx (`provider-fx`) | `fx` ACP flavour (`src/extra_providers.rs:1065`) | Exercised | `cargo test --lib extra_providers::tests::fx_stub_default_model_mode_and_effort_writes`: a stub fx agent receives the default model mode and effort settings and streams the turn; explicit backend switching is covered by the next fx test. |
| ACP generic (`provider-acp`, `effect-acp`) | `acp` (`src/acp.rs`, `WORKBENCH_ACP_COMMAND`) | Partial | ACP v1 subset (plan/usage/notices → `Status`). On 2026-12-09 `fake_agent_cancel_sends_session_cancel_and_reaps_promptly` exercised acknowledgement of the streamed partial response followed by `session/cancel` and child cleanup. ACP registry and provider-instance gaps are listed below. |
| ACP registry (`provider-acp-registry`, `server.*AcpRegistry`) | `src/acp_registry.rs` catalog search (`server.searchAcpRegistry` + settings dialog); generic ACP launch via `WORKBENCH_ACP_COMMAND` (`src/acp.rs`) | Partial | Search exercised 2026-12-09 (see §5d `server.searchAcpRegistry` row). Gaps: prepare/uninstall, sessions, configurable providers, URL auth — all Pending in §5d; no provider-instance model to attach a prepared agent to |
| Cursor (`provider-cursor`, `@cursor/sdk`) | `src/cursor.rs` CLI adapter (`cursor-agent --print`), wired in `src/lib.rs`, `provider::run` dispatch, `provider::providers()` | Partial | CLI only, SDK parity explicitly not claimed in file header. Exercised 2026-12-09: `cursor::tests` (22 tests incl. stub-binary runs) pass in `cargo test`; catalog lists `cursor/Cursor Agent/cursor-agent` via `GET /api/v1/providers` |
| Antigravity (`Drivers/AntigravityDriver.ts`, `provider/acp/Antigravity*`) | `antigravity` ACP flavor in `src/extra_providers.rs` (`antigravity-acp` binary, Linux `--uid=` arg per the registry target, generic ACP setup/cancel; catalog via `provider::providers()`) | Partial | Exercised 2026-12-09 by catalog/alias unit tests (`providers_include_native_clis_and_acp` now 11 providers, `extra_providers` suite green). Gaps: no Antigravity skills dispatch/usage probes/login flow/maintenance (upstream driver scope), binary must be on PATH or env override (registry-prepared installs under `<data>/acp-tools` are not auto-discovered for launch), not run against a real binary here |
| Provider instance/config (`providerInstance.ts`, `providerSetup.ts`, `providerPolicy.ts`, `providerRuntime.ts`, runtime-mode limits) | env/config only; `doctor` presence check | Partial | No instance CRUD, setup, auth, install, or policy surface |
| Provider usage/limits (`providerUsageLimits.ts`, `Drivers/*Usage.ts`) | token status lines only (`acp.rs:447`, `extra_providers.rs:3274`) | Partial | No limits/reset-credit/quota UI |
| Attachments to providers (`chatAttachment.ts`) | `src/attachments.rs` text-only staging (wired in draft/send forms); mobile composer attaches UTF-8 text files (attach-by-path on this host harness, staged as chips with remove) and sends via the existing multipart form route (`send_prompt_with_text_attachments` → `POST /thread/{id}/send`), where the server inlines contents into the provider prompt (`render_prompt` delimiters) — no new server surface | Partial | Client-half slice landed 2026-12-12 (row stays Partial by design): mobile 73 unit + 17 behavior green (new: host-limit validation mirroring `attachments.rs` caps, multipart send against the stub incl. the form route's 303-accept semantics under the client's no-redirect policy). GUI-verified end to end on the 7919 scratch server with a fixture `codex` (`/home/t3code/workbench-terminal-verification/46..50-*.png` + `gh-capture/codex-stdin.txt`: attach-by-path staged `attach-me.txt`, Send → “Prompt sent.”, the fixture driver's captured stdin carries the rendered prompt with attachment delimiters and contents, and the thread feed shows the same rendered user message). Driver carriage, stated plainly: **no driver receives image parts today** — `RunRequest` carries prompt text only. The codex app-server and ACP protocols support image-carrying inputs upstream, but our drivers do not send them (that is server work, deliberately out of scope here; CLI-stdin drivers receive inlined text only by construction). Text attachments ride the prompt for every driver. Remaining gaps: image/binary attachment carriage to app-server/ACP drivers (server change), live-provider acceptance of any of this (needs owner logins — fixture-driver proof only above), native file/photo picking on Android/iOS (host-harness path attach only), `assets.persistChatAttachments` images remain display-only on messages (see `assets.persistChatAttachments` row) |
| Delegation target default | `opencode/muse-ember-1.1-free` (`src/server.rs` `DELEGATE_MODEL`, applied only when the provider is OpenCode) | Exercised | `tests/http.rs provider_run_streams_and_resumes_through_real_server_and_cli`: a real server + stub Codex/OpenCode CLIs delegates without explicit selection, the child links to its parent, receives the `opencode/muse-ember-1.1-free` default and completes with the stub's transcript. |

---

## 7. Source-control and issue-tracker adapters

Upstream source-control definitions registry:
`packages/source-control-definitions/src/registry.ts`
(`builtInSourceControlDefinitions`: GitHub, CursorOrigin, GitLab, GitCafe,
TanStackSource, Forgejo, Bitbucket, AzureDevOps). Rust: GitHub
`src/forge.rs`, GitLab/Forgejo `src/extra_forges.rs` (`ForgeKind`), Bitbucket/
Azure `src/more_forges.rs`. All Rust forge ops are explicit user actions over
`GET/POST /api/v1/threads/{id}/forge*` + panels; no polling/merge/push.

| Upstream package / definition kind | Rust counterpart | Status | Evidence / gap |
|---|---|---|---|
| `source-control-github` | `gh` CLI (`src/forge.rs:171` list PRs/issues, create) | Partial | List/create only; checks partial (`forge.rs:645`); no review/merge/labels/stacks |
| `source-control-gitlab` | `src/extra_forges.rs` GitLab REST (PAT env) | Partial | List MRs/issues + create; ≤50 items (`README.md:52`) |
| `source-control-forgejo` | `src/extra_forges.rs` Forgejo/Codeberg REST | Partial | List PRs/issues + create |
| `source-control-bitbucket` | `src/more_forges.rs` Bitbucket Cloud REST | Partial | List PRs + create PR; issues explicitly not offered (file header) |
| `source-control-azure-devops` | `src/more_forges.rs` Azure REST (upstream uses `az` CLI; Rust REST+PAT documented in header) | Partial | List PRs/work items + create (incl. draft) |
| `source-control-gitcafe` | `src/gitcafe.rs` (detect by exact git.cafe/staging host; list PRs/issues over `https://{host}/api`; create PR via head-repo lookup + POST pulls; host-bound tokens via `WORKBENCH_GITCAFE_TOKEN__<HOST>`/`CAFE_TOKEN`; wired into `forge_identity`/`list_forge_prs` kind `gitcafe` + panels `RemoteForge::Gitcafe`) | Partial | Exercised 2026-12-09 by `gitcafe` unit tests (remote parsing incl. percent-decoded segments, token env naming, pulls/issues mapping, real-repo detection). Gaps: no live git.cafe network exercise (hosts are fixed production/staging), issue creation refused (upstream capability is `create:false`), comments/reviews/merge actions unimplemented |
| `source-control-tanstack-source` | `src/tanstack_source.rs` behind `T3CODE_FEATURE_FLAGS=tanstack_source`. Checkout recognition, HTTPS lookup/clone, PR lists and details, project issue list and creation, and PR creation and lifecycle actions. Credentials come from host-scoped `SRC_TOKEN` or `src auth token`. | Partial | 2026-12-09 loopback WebSocket fixture exercised repository lookup, cursor-encoded list paging, detail/summary, and SHA-guarded squash merge through the Source REST routes. Live verification needs an authorized TanStack Source private-beta account and repository. Global Issues integration, review threads, check logs, stacks, authentication status, source events, and hosted clone credential setup remain pending. |
| `source-control-cursor-origin` | `src/cursor_origin.rs`, forge discovery, repository lookup/publish, PR panel and WS driver | Partial | 2026-12-09 `cursor_origin_pull_requests_over_websocket_with_loopback_fixture` passed at the default test stack, with fixture CLI token auth, request/response decoding, list, detail, checks, and mutations. The hosted service requires the `origin` CLI, an authenticated Cursor account, and a repository the account can read or modify. Local worktree preparation for an unfetched PR head, CLI forge commands, and the full desktop/mobile UI remain pending. |
| `source-control-core` / `-definitions` / `-testing` | ad-hoc `ForgeKind` enums, no definition registry | Partial | No registry/claim-order semantics (`claimChangeRequestUrlsFirst` etc.) |
| `issue-tracker-linear` (`@t3tools/issue-tracker-linear`) | `src/issue_tracker.rs` Linear GraphQL | Partial | Scopes/issues/comments/create/update/state/react/templates/link present; connect/bind stored locally since 2026-12-10 (settings store, not a secret store) and exercised over loopback stubs — live verification needs owner credentials |
| `issue-tracker-jira` (`@t3tools/issue-tracker-jira`) | `src/issue_tracker.rs` Jira REST | Partial | Same surface as Linear row; `WORKBENCH_JIRA_*` env config or a stored site/email/token credential connected over WS |
| Issue templates/candidates parity (`issues.templates`) | candidates only | Partial | Templates Pending (see §5f) |

Security invariants already coded (Unverified until exercised): host-bound
tokens, no redirect following, authority-checked URLs, token scrubbing from
errors (`src/more_forges.rs` header; `src/forge.rs:1054`).

---

## 8. Scheduling, workflows, orchestration behaviours

| Behaviour (upstream source) | Rust counterpart | Status | Evidence / gap |
|---|---|---|---|
| Scheduled tasks CRUD/enable/run-now (`apps/server/src/scheduledTasks/ScheduledTaskService.ts`, `contracts/scheduledTask.ts`) | per-thread schedules (`src/panels.rs` forms, `src/store.rs` schedules table + dispatch, WS `scheduledTasks.*` incl. fixed_time recurrence since 2026-12-10; upsert mints a destination thread when none is named) | Exercised | CRUD/enable/run-now over WS + forms (2026-12-09 sweep), metadata/dispatch/rename test, fixed_time occurrence + dispatch-advance unit tests and `scheduled_task_fixed_time_upsert_computes_next_run` WS test, restart-persistence test on the adjacent row. Upstream's contract has no cron/template schedule kinds (interval/fixed_time/once/webhook only); signature secrets and threadMode/workspaceStrategy depth remain on the §5e grouped row |
| Scheduler persistence across restart (`Schedule.ts`) | `start_scheduler` + `dispatch_schedules` tick (`src/server.rs:120`), schedules/queue in SQLite | Exercised | 2026-12-10 `tests/http.rs scheduler_persists_schedules_and_queue_across_store_restart`: a schedule created in one store instance is still due after reopening the database, dispatches its prompt into the queue, and the recurring next time advances so a second tick does not duplicate it. |
| Webhook-triggered tasks (`webhookRoute.ts`, `webhookVerification.ts`, dedupe/filter/template) | `ANY /api/hooks/{hook_id}/{token}` (`src/server.rs`, see §4a `webhooks.*` row) | Partial | Exercised 2026-12-09 (§4a row). Gaps: no signature verification/filters/coalescing (stale row corrected — the route does exist) |
| Workflows engine/definitions/runs/triggers (`apps/server/src/workflows/*`, `contracts/workflow.ts`) | Full engine: `src/wf_js.rs` interpreter (Effect generators, Schema/Option/Duration/Schedule shims, erasable-TS parsing, relative helper imports) driving `src/wf_engine.rs` (SQLite journal/waits/mail/pools/kv/hooks/trigger state, replay across restarts, pools + concurrency, `onEnd`, pause rests, skipped pruning, interval/daily/webhook/issues.opened/pullRequests.opened triggers, `wf-` hook ingress in `src/server.rs`, `workbench workflow` CLI in `src/main.rs`) | Partial | Exercised 2026-12-09 by `tests/http.rs` engine suite (steps+ask across a server restart over the same store file, pause/resume with store-backed step, cancel+onEnd, agent thread via fixture `codex` + invoke child, webhook delivery-header dedupe) and a scratch-binary smoke (CLI start/questions/signal/show/hooks/store, `curl` hook delivery, SIGTERM+restart mid-question), plus a 2026-12-09 headless Chromium run against a scratch server: a release workflow reached its `ask`, the run page rendered the completed `step` + waiting question, answering it completed the run with `{"shipped":"v1"}` (`/home/t3code/workbench-workflow-verification/{run,run-completed}.png`). Gaps: interpreter subset (no classes/`fetch`/regex matching; `Effect.all` sequential; agent typed results parsed from reply JSON instead of a `t3_submit_output` tool, `quiet` polling is coarse; `store.transaction` executes without atomicity; pools re-acquire at queue back on resume; linked-environment agents refused; interval/daily/opened triggers implemented but only webhook was live-fired in tests; changed-delta subscribe frames not sent); typed workflow errors are Die defects |
| Thread queue ordering (`ComposerQueuedEdit`, orchestration queue) | queue start/remove routes (`src/server.rs:149-153`), `Store::start_queued_run` picks the lowest id and `dequeue` removes one (`README.md:50`) | Partial | `tests/http.rs thread_queue_preserves_enqueue_order_and_removes_prompts`: two queued prompts start in enqueue order, the removed one can no longer be dequeued (204 then 404). Gaps: no queue-edit / held-send composer surface; launch requires an available provider. |
| Approval decisions (one-time command/patch) | `POST .../approval`, Codex approvals (`src/codex_app.rs`), desktop/mobile `PendingApproval` | Partial | Codex-app subset; upstream pending-user-input/secret/feedback cards absent |
| Handoff between environments/peers (`apps/server/src/peer/handoff/*`) | — | Pending | Delegate is same-server child thread only — needs the peer/handoff protocol + routing (server change named) |
| Peer links (`apps/server/src/peer/*`, `contracts/peerLink.ts`) | — | Pending | No peer protocol — needs peer-link protocol + contracts (server change named) |
| Child/subagent threads (`OrchestrationV2` lineage, `getNativeChildWork`) | delegate child threads with parent link (`src/web.rs:626`) | Partial | No native-child-work/subagent bar parity |
| Checkpoints/diffs per turn (`checkpointing/*`, `contracts/checkpointDiff.ts`) | run diff capture plus a restore action: the thread page lists every run with a `/thread/{id}/runs/{run_id}/diff` link; that page shows the rendered before/after diff and posts `/restore`, which reverse-applies the recorded diff only when the current working tree still matches the run's `after` diff (`src/workspace.rs restore_diff`, `src/panels.rs restore_run_form`, `web::selected_thread_html`) | Partial | 2026-12-10 `tests/http.rs run_checkpoint_restore_reverses_the_recorded_diff_only_when_clean` (thread page lists the run and its diff link; restore returns the file to the pre-run state; a later edit is refused with 409 and left untouched). The mobile client lists runs on the thread screen and opens `ThreadRunDiff` (before/after text plus Restore via `GET/POST /api/v1/threads/{id}/runs/{run_id}/…`); covered by `mobile/tests/behavior.rs run_diff_fetch_and_restore_hit_documented_endpoints`. The desktop thread screen lists recent runs with a Diff/restore window using the same API (compile/test-verified; not clicked in the Xvfb run). Gaps: no rewind-to-message/multi-run/undo-redo model, no checkpoint metadata/labels, and no restore of staged/untracked or deleted-file state beyond the recorded diff. |
| Triage (`apps/server/src/triage/*`, `server.prepareTriage`) | WS `server.prepareTriage` (`src/ws.rs`, see §5d) | Partial | Exercised 2026-12-09 (§5d row; prompt-only, no attachments — stale row corrected) |
| Milestones (`apps/server/src/milestones/*`, `contracts/milestones.ts`) | — | Pending | No milestones — needs a milestones store + endpoints, likely forge-linked (server change + tracker-mapping decision named) |
| Thread tags/search/title (`threadTags.ts`, `threadSearch.ts`, `threadTitle.ts`) | `/search` (`src/panels.rs:32`), pin/archive | Partial | No tags/title-generation parity |
| Guest shares (`guest/*`, `guestShare.ts`, `guestStream.ts`) | `src/guest.rs` + `guestShare.create` WS + owner thread-view proposals (see §1 `guest.tsx` / §5e rows) | Partial | Exercised 2026-12-09 by the guest integration test (create→redeem→propose→SSE view→owner dismiss/send). Gaps: no tunnel host, attachments, or sub-routes as listed in §1 |
| Background work (`contracts/background.ts`, `WorkShimmer`/background-work cards) | run status in transcript | Partial | No background-work model/UI parity |

---

## 9. Browser, preview, devices, speech, usage/billing, secrets, hosted/relay

| Area (upstream source) | Rust counterpart | Status | Evidence / gap |
|---|---|---|---|
| Interactive browser sessions (`apps/web/src/browser/*`, `preview/BrowserSession.ts`, CDP relay, pick/annotation, passkeys) | `src/preview.rs`, `src/preview/chromium.rs`, `src/preview/stream.rs`, thread Browser surface and media WS | Partial | 2026-12-09 screenshot compared the embedded launcher to live T3 Code 0.1.15 at `127.0.0.1:3773`. Scratch Chromium opened the panel from the thread toolbar, picked the development server discovered from the thread’s PTY, typed and clicked in the streamed page, resized to 390×844, and closed the tab. Workbench uses an isolated Chromium profile per tab, private DevTools pipes, and JPEG frames with acknowledgements. Clipboard sync now has a Copy selection action: the stream asks the server Chromium for `navigator.clipboard.readText()` and writes the text to the controlling device (`src/preview/stream.rs` `clipboardRead`, `Browser.grantPermissions`, `assets/workbench-browser.js`), covered by `tests/http.rs browser_toolbar_offers_copying_the_remote_selection` (asset/copy wiring; the live copy path was not exercised against a real tab). Native desktop hosting, named/persistent browser profiles, recording, popups, file chooser/downloads, pick/annotation, passkeys, and high-rate streaming are pending. |
| Headless HTML preview capture/record (`apps/server/src/htmlRender/*`, `previewCapture.ts`) | `src/browser.rs` Chromium capture + ≤10s recording, `POST .../preview/capture|record` | Partial | Capture/record only; `WORKBENCH_BROWSER_BIN`; upstream preview RPC surface (§5c) mostly Pending. Browser tests are `#[ignore]`d fixtures per `README.md:113` |
| Local preview servers / discovered servers (`preview.stopLocalServer`, `subscribeDiscoveredLocalServers`) | `src/local_servers.rs`, Browser panel Local servers list and RPC stream | Partial | 2026-12-09 scratch Chromium opened Browser from the task toolbar, displayed a live Linux terminal server, and removed it after the terminal closed. The new Browser panel opens discovered URLs in a server Chromium tab. Standalone stop exists (`preview.stopLocalServer`, §5c: upstream process-group stop semantics, happy path exercised by the two PTY stop tests). Cross-host and device access remain pending. |
| Device previews/emulators (`apps/mobile/src/features/devices/*`, `device.*` RPC) | Local adb discovery, tab sessions, authenticated screenshot and frame streaming, and input in `src/device_host.rs`. The web thread header opens Devices with boot/open, tap/swipe, text, navigation keys, and disconnect. | Partial | 2026-12-09 Chromium streamed a fixture Android phone in a thread verified a changed frame, and sent a tap, swipe, Home, and text before disconnecting. HTTP tests exercise device discovery, Android commands, media and feature-off access. This Linux host has no adb, SDK emulator, or /dev/kvm. Still pending: H.264/WebRTC stream, physical Android verification, iOS/macOS/Xcode, SSH/Expo/Simlock hosts, agent device toolkit, mobile panel. |
| Paired-device access / roles (`contracts/device.ts`, `server/device/*`) | `src/devices.rs`, `src/auth.rs` pairing codes (10-min expiry), read-only vs operator (`README.md:85`) | Partial | CLI/browser pairing only; test `device_pairing_narrows_access_persists_and_revokes` (Unverified) |
| Hosted account / T3 Connect / Clerk (`apps/web/src/cloud/*`, `components/clerk/*`, `apps/server/src/cloud/*`) | Workbench link-state and preference endpoints (§4) | Pending | The live reference reported authenticated, linked, and reachable on 2026-12-09. A separate Workbench enrollment needs a supported Clerk device approval and T3 Connect relay allocation. The checkout includes client and host integration source. Production account, billing, and relay control plane are external services. Owner credentials/external service — stays Pending per policy. |
| Managed relay (`contracts/relay*.ts`, `apps/server/src/relay/*`, `cloud/managedRelay*`) | reverse-proxy docs + SSH tunnel (`src/tunnel.rs`, `README.md:95-102`) | Partial | Self-hosted proxy/SSH only; no managed relay/DPoP/enrollment |
| Always-on service management (`cloud/serviceProtection.ts`, `alwaysOn.ts`, teaser) | `workbench service install/status/restart/uninstall` in `src/service.rs` manages a per-data-directory Linux systemd user unit | Partial | 2026-12-09 installed a unique scratch unit in a real systemd user manager, verified listener readiness and token enforcement, repeated the install without a restart, restarted while preserving a project, and uninstalled the unit while retaining the database. The unit pins the CLI path used at installation. Machine boot before login, memory-pressure protection, updater-driven version switching, macOS/Windows managers and hosted enrollment remain pending. |
| Speech-to-text + TTS (`apps/server/src/speech/*`, voice HTTP §4c, `speech.ts`, `readAloud.ts`) | `src/voice.rs` honest unavailable HTTP surface + Settings → Voice page; cloud credentials persist in server settings | Partial | Exercised 2026-12-09 by the voice integration test. Gaps: no dictation/read-aloud/models/accelerators or `/ws/voice` streaming — every engine action refuses (see §4c per-endpoint rows) |
| Usage aggregation/pricing/limits (`apps/server/src/usage/*`, `contracts/usage.ts`, `usagePricing.ts`) | `/usage` sums provider-reported token counts from recorded `usage_records` (Codex/Claude/OpenCode turns; `src/panels.rs`, with the legacy Codex status-line parse as fallback for imported transcripts), with total input/output and per-thread rows linking to the thread; the existing local project/thread/message counts stay | Partial | 2026-12-10 `tests/http.rs usage_panel_reports_provider_token_counts_without_estimating` (two turns → 12 input/7 output, per-thread row, non-cumulative `usage: used/size` line ignored, no invented estimate). Headless Chromium 2026-12-10 rendered the token totals and per-thread rows at 1440×1000 (`/home/t3code/workbench-notification-verification/workbench-usage.png`); the live 0.1.15 `/usage` page instead starts with an "allow usage database access" consent screen (`upstream-usage.png`), which Workbench has no equivalent for. Gaps: no pricing/cost, limits/reset credits, charts, per-model breakdown, usage-database consent/sources, or non-Codex provider counts (providers that report none stay absent) |
| Usage-limit sources / pooled accounts (`UsageLimitSources.ts`, mobile `UsageLimitsPooled`) | — | Pending | No limit-source endpoints/UI — the settings stub `usageLimitSources` exists with no consumer; needs limit-source endpoints + a pooled-account model (server change named) |
| Secrets: 1Password provider (`secret-provider-onepassword`, `secret-provider-definitions` registry) | env-var tokens only | Partial | No secret-provider registry, resolver, or settings secret values |
| Secret requests to agent (`secrets.answerRequest`, `SecretRequests.ts`) | — | Pending | `secrets.answerRequest` validates the payload then always refuses 'No secret request is pending for this thread' (read in src/ws.rs, batch 23) — needs a pending-request store + driver elicitation surfacing requests to clients (server change named, not built) |
| Agent feedback (`agentFeedback.ts`, `provider.uploadFeedback`) | `provider.uploadFeedback` persists locally (see §5b); `agentFeedback.answerRequest` still Pending (§5e) | Partial | 2026-12-09 provider-setup test. Gaps: no external upload, agent-feedback elicitation unimplemented |
| MCP gateway + toolkits (`apps/server/src/mcp/*` incl. 16 toolkits: attachment, device, environment, feedback, html, issues, message, orchestrator, preview, previewControls, project, pullRequests, theme, thread, toolSearch, workflow, worktree) | stateless `/mcp` (`src/mcp.rs`): list providers/projects/threads, read transcript; `delegate_task` only with `--mcp-delegation` (`README.md:103`) | Partial | No gateway sign-in/icons/apps; orchestrator toolkit subset only. Test `mcp_exposes_discovery_and_keeps_delegation_opt_in` (Unverified) |
| MCP apps (`mcpApps.*`, `apps/server/src/mcpApps/*`) | — | Pending | No MCP-app hosting — `mcpApps.*` exist as honest unsupported refusals; hosting needs a server MCP-app runtime (server change named) |
| Text generation drivers (`apps/server/src/textGeneration/*`) | — | Pending | No server text-gen (titles/summaries/paraphrase) — the Settings selection persists but no driver executes it; needs a loopback generation driver (server change named) |
| Resource telemetry (`resourceTelemetry/*`, native `resource-monitor`) | On-demand Linux sampling (`src/diagnostics.rs`), WS process/host diagnostics, `/settings/diagnostics` | Partial | 2026-12-09 scratch Chromium and websocket tests exercised real CPU, RSS and descendants. Server-side samples are on demand. Rolling history, process category aggregation, desktop/native sidecar integration and non-Linux collectors remain pending. |
| Observability/tracing/OTLP (`observability/*`, `server.checkOtlpEndpoint`) | `tracing` logs to stderr only | Partial | No traces/diagnostics endpoints |
| Terminal (Ghostty web terminal `apps/web/src/terminal/ghostty/*`) | PTY sessions (`src/pty.rs`, `src/panels.rs` terminal) | Partial | Server PTY + output polling/SSE; no Ghostty rendering/attach-observe parity. Test `terminal_keeps_the_same_shell_between_browser_requests` (Unverified) |
| Files/office/media previews (`components/files/office/*`, mobile file previews) | text file open/edit + HTML preview, plus inline PDF/image/audio/video preview via `GET /thread/{id}/file` (`src/panels.rs` `file_bytes`/`media_mime`/`media_preview_html`: workspace-root path resolution, 64 MiB cap, `nosniff`, `no-store`) | Partial | 2026-12-09 `tests/http.rs workspace_media_previews_stream_bytes_and_reject_escapes` (PNG `<img>`, PDF iframe, content types, raw bytes, text editor unchanged, non-media 400, traversal client error) and a Chromium screenshot of an image preview (`/home/t3code/workbench-media-verification/image-preview.png`). Gaps: no office/EPUB/zip preview or in-browser spreadsheets/docs, no thumbnails/range requests (whole file is read); the mobile client's own Files previews (images/zip/EPUB) are covered by the mobile Files row. |
| Search (global) (`components/search/*`, `threadSearch.ts`, workspace search index) | `GET /search`, `GET /api/v1/search` (thread titles/messages), plus `GET /api/v1/search/files` and a "File contents" section using fixed-string `git grep -n -I -F` per registered checkout (5 s/project, 50 hits, line links into the thread file preview) | Partial | 2026-12-10 `tests/http.rs search_includes_workspace_file_contents_with_line_links` (repo file hit at `needle.txt:2`, camelCase JSON, file link, absent query) and a Chromium screenshot (`/home/t3code/workbench-media-verification/file-search.png`). Gaps: no persistent workspace index/ranking, no path/glob filters or multi-line results, no binary/ignored-file search, and the JSON search shape is additive rather than upstream's unified response. |
| Import existing sessions (`agentSessions.scan/import`, `AgentSessionScanner.ts`) | `workbench import-t3 <statev2.sqlite>` (`src/import_t3.rs`), `agentSessions.scan`, `/welcome?scan=true` | Partial | 2026-12-09 `cli_imports_t3_backup_idempotently` and `agent_history_discovery_includes_dated_codex_and_claude_sessions` passed. Welcome can register a discovered project folder. Importing individual live session transcripts remains pending. |

---

## 10. App shells, i18n, shortcuts, auth/session, updates

| Behaviour (upstream source) | Rust counterpart | Status | Evidence / gap |
|---|---|---|---|
| i18n web locales (`apps/web/src/i18n/translations/{de,en,es,fr,ja,ko,pl,pt-BR,ru,sv,zh}.json`, `scripts/i18n-check.ts`) | `src/i18n.rs` (negotiation ported from `packages/client-runtime/src/locales.ts` + `apps/web/src/i18n/locales.ts`, same 11 supported locales) + `assets/i18n/{de,en,es,fr,ja,ko,pl,pt-BR,ru,sv,zh}.json` (351 keys: 64 more adapted from the upstream MIT catalogs by hash and 94 `local.*` Workbench-authored keys added this session; see `assets/i18n/UPSTREAM-NOTICE.txt` + `provenance.json`) wired into `src/web.rs` workspace shell/composer/draft heading, `src/settings_ui.rs` nav/shell/General/Appearance/Providers/Labs/scheduled-task buttons plus threads/archive/about/keybindings/tools/secrets/devices body rows, and now the server-rendered `src/panels.rs` (files/search/schedules/git/run-diff/terminal/forge/source-control/pull-requests/usage), `src/tracker_panel.rs` (`/issues` browse/detail/comment/link), `src/onboarding.rs` (`/welcome`) and `src/guest.rs` (redeem/ended/missing-share pages) via the shared `locale_for_request` + `i18n::t` helper; persistence via `workbench_language` cookie + the existing WS server-settings store (`language` default in `ws::default_server_settings`, sparse patch via `server.updateSettings`); runtime switch = form POST → redirect re-render; resolution: cookie → stored server setting → `Accept-Language` → `en` (absent setting negotiates as `system`, diverging from upstream's explicit-`en` client default). Reduced deterministic Intl stand-in added: `i18n::format_datetime`/`format_date`/`format_time` (locale field order, 12/24-hour convention, `UTC`) and `i18n::format_number`/`format_decimal` (locale grouping/decimal separators); the transcript/workspace renderer now uses it when `timestampFormat` is `locale`, and the schedules/usage/guest-expiry timestamps and usage counts use it too | Partial | Exercised 2026-12-09 by `tests/i18n.rs panel_tracker_onboarding_and_usage_pages_follow_negotiated_locale` (de files/terminal/schedules/search/issues/pull-requests/usage/welcome body copy + English fallback), `guest_page_and_settings_body_copy_localize_in_english_and_french` (fr/en guest pages, missing-share alert, archived/about/scheduled-task settings rows), and `transcript_locale_timestamp_and_number_formatting_are_locale_aware` (de `locale` timestamp equals `i18n::format_datetime`, 12-hour mode keeps AM/PM, de/en number grouping), plus unit tests `i18n::tests::locale_number_formatting_uses_locale_separators` and `locale_datetime_uses_locale_order_and_clock`; the existing `tests/http.rs language_preference_negotiates_persists_and_localizes_web_and_ws_settings` still covers negotiation/persistence. Headless Chromium with `--accept-lang=de-DE,de` against a scratch server on 2026-12-09 rendered the German workspace (search/new-thread/inspector/composer/footer) and German General settings at 1440×900 (`/home/t3code/workbench-i18n-verification/{workspace-de,settings-de}.png`); the General body still shows two English descriptions, recorded below. Gaps: GT plural/select/tag shapes are still not converted; the formatter is not full ICU/CLDR (no localized month names beyond English abbreviations, inflection, relative time, non-Gregorian calendars, or locale-specific digits); `src/auth.rs` login/pair/access pages, the generic form request-failure panel, many settings form errors/descriptions, browser-toolbar fallbacks (`Fill`, `Go`) and provider error strings remain English; provider/forge labels are proper nouns; 351 keys are still a small subset of upstream's ~11k strings |
| i18n mobile (`apps/mobile/src/i18n/locales.ts`, `translations/`) | `mobile/src/lib.rs` includes the shared `src/i18n.rs` (`#[path]`) + `assets/i18n/*.json` catalogs; device-local setting in `StoredProfile.language` (serde-defaulted `system` for older profiles), resolved via host locales (`LANGUAGE`/`LC_ALL`/`LC_MESSAGES`/`LANG` env on the host harness; no native locale API on Android/iOS yet); Language picker on `Screen::MobileSettings` (System default + native names) switches immediately, persists to the profile file, and mirrors to the server via WS `server.updateSettings` (`update_language_setting`); `ServerConfigSummary.language` parsed from `server.getConfig` settings; screen titles/back labels, connection headings (Server URL / Pair a new device / Access token), thread composer (`Message the agent…` authored key, Send/Cancel run), new-task headings/prompts and settings rows (Environment/Workflows/available) localized | Partial | Exercised 2026-12-09 by mobile suite green (43 unit + 7 behavior; new `language_payload_and_profile_default` + summary `language` parse assertions). The 2026-12-10 Xvfb run rendered the Settings root in English and opened the language picker list; switching language was not clicked. Android/iOS builds unverified. Gaps: most screen body copy, error/notice strings and issue-detail text remain English; host-locale negotiation on Android/iOS has no source (falls back to English until a native locale API is wired); plural/select/tag + Intl formatting not ported |
| i18n desktop (`apps/desktop/src/i18n/messages.ts`) | `workbench-desktop` binary uses `workbench::i18n` + `assets/i18n/*.json`; `--language`/`WORKBENCH_LANGUAGE`, else `<data-dir>/language` file, else server `language` fetched at connect, else host-env negotiation; top-bar Language picker (System default + native names) switches immediately, persists to the data-dir file, and mirrors via a new desktop WS RPC client (`server.getSettings`/`server.updateSettings`, `tokio-tungstenite` under the `desktop` feature); menu bar (File/View/Toggle fullscreen/Quit), connection labels, sidebar headings, new-thread/thread-settings form labels, workspace tab labels, Transcript/Git/Files/Terminal/Source control headings and composer hint localized | Partial | GUI exercised 2026-12-10 on Xvfb `:191`: the desktop window rendered the Language picker (English selected), localized top-bar/workspace labels and the thread settings/composer surfaces against a scratch server (`/home/t3code/workbench-notification-verification/desktop-native.png`); the picker was not switched in that run, so the WS fetch-save path remains unverified end-to-end from the desktop (the server contract is covered by the web integration test). Gaps: most panel body copy, error strings and forge/Git detail text remain English; plural/select/tag + Intl formatting not ported. |
| Keyboard shortcuts web (`apps/web/src/shortcuts/{dispatcher,chatRouteCommands,commandPaletteCommands,rightPanelShortcuts}.ts`, `contracts/keybindings.ts`) | `assets/workbench-palette.js` (Cmd/Ctrl+K overlay, filtered anchors + New thread/Settings/Pull requests/Issues/Usage commands, ↑↓/Enter/Esc; Cmd/Ctrl+N opens `/new`) loaded by the workspace and settings shells; composer send shortcuts in `assets/workbench-composer.js` | Exercised | 2026-12-09 `tests/http.rs command_palette_asset_is_served_to_workspace_and_settings_shells` (both shells include it; asset served with JS content type and command/shape strings) and a headless Chromium run opened `/` on a scratch server with `?palette=1`, showing the overlay with fixed actions + page links (screenshot `/home/t3code/workbench-palette-verification/palette.png`). Completed 2026-12-12 (batch 31): the dispatcher now also executes `chat.newLocal` (mod+shift+n → current thread's project new-thread draft, resolved via the thread snapshot), `chat.newWithoutProject` (mod+alt+n → `/new?scratch=true`), and `preview.toggle` (mod+shift+j → flips the `?browser=` surface on thread pages), all driven by the effective registry (`GET /api/v1/keybindings`) with upstream default chords asserted in the palette test; the `!terminalFocus` when-guard is honored for the new-thread chords via the terminal panel's input focus. (The registry/keybinding-settings groundwork landed in batch 12; the 2026-12-09 gap text above predates it.) GUI-verified via CDP key events on the 7919 scratch server (batch28-parity-gui/31-*.png: newLocal lands `?project=1` for thread 1, scratch lands `?scratch=true`, preview.toggle sets `browser=true` with the iframe present). Stated simplifications: `when` clauses are otherwise not evaluated (stored strings pass through, as recorded since batch 12); right-panel shortcuts not ported (this shell's panels are sections, no right-panel tab store); per-route scoping approximated by the `?thread=` parameter (upstream scopes read the router store); palette contents remain our fixed action/link list (upstream's full command menu incl. theme editor out of scope) |
| Keyboard shortcuts mobile (`features/keyboard/*`) | Same implementation as the §3 Hardware keyboard row: registry-driven palette/new-task chords (`GET /api/v1/keybindings` effective list, per-command replacement of fallbacks), Escape closes the palette or mirrors Back; the mobile Settings → Keyboard screen now lists the effective chords (incl. overrides) instead of hardcoded text | Exercised | Completed 2026-12-12 with the §3 row (same GUI run, `/home/t3code/workbench-terminal-verification/51..63-*.png`: default Ctrl+K palette, override Ctrl+Shift+K palette with Ctrl+K inert, Ctrl+N new task, Keyboard settings screen showing the effective chords). Stated simplifications: no on-mobile binding editor or shortcut recorder (customisation via web/desktop Settings → Keybindings; this client honors the resulting registry); no screen-specific commands beyond palette/new-task/escape; `when` clauses not evaluated; Android Back integration unverified (host harness GUI exercised here) |
| Keyboard shortcuts desktop (`apps/web/src/shortcuts/*` hosted by the Electron renderer) | `ui_palette` in `workbench-desktop.rs`: Cmd/Ctrl+K opens a filtered command window for refresh, notifications, workspace tabs and every loaded thread; `palette_commands` is unit-tested | Partial | 2026-12-10 desktop test `palette_commands_include_actions_and_threads` and desktop suite 9 passed; the desktop window was exercised on Xvfb `:191`, but a synthetic Ctrl+K did not open the palette in that run (window focus/key delivery unverified), so the overlay remains unexercised. Gaps: no custom keybinding registry/recorder, no Cmd+N/focus commands, and the native menu already owns its own shortcuts. |
| Server keybindings storage (`server.upsertKeybinding` RPC) | WS upsert/remove with rules persisted in the settings table (see §5d) | Partial | Exercised 2026-12-09; whenAst not computed |
| Auth: OAuth2/OIDC + DPoP (`auth.ts`, `cloud/dpop.ts`, Clerk shells) | bearer token + cookie login + pairing (`src/auth.rs`), HTTP DPoP proofs and proof-bound token exchange/renewal (`src/dpop.rs`) | Partial | 2026-12-09: DPoP binding exercised on HTTP (see §4a); gaps: no hosted OAuth/OIDC/Clerk, no Connect device trust list, WS ticket proofs not bound |
| Auth scopes/permissions (`clientRpcPermissions.ts`, environment authorization) | read-only vs operator device roles (`src/auth.rs:256` admin gate) | Partial | Two roles only; no scoped RPC permission matrix |
| Agent connect/approve (`approve-agent.tsx`, `connect-agent.tsx`, `components/auth/*`) | `/pair` redeem (partial analogue) | Partial | No agent-approval flow |
| Onboarding (`components/onboarding/*`, `onboarding/*`, `welcome.tsx`) | `src/onboarding.rs` first-run gate, provider discovery, folder registration, completion cookie | Partial | 2026-12-09 Chromium opened Welcome from an empty workspace and created a project draft through Start. See §1 for account and environment gaps. |
| Managed policy (`contracts/managedPolicy.ts`, `DesktopManagedPolicy.ts`, `policy/managedSettings.ts`) | — | Pending | No managed settings/policy — needs a policy file format + enforcement points in server/desktop (server logic change named) |
| Desktop/browser/server updates (`updates/*`, `server.updateServer*`, npm release) | — | Pending | No update checks/channels/install — needs a release channel + update endpoints (`server.updateServer` currently refuses honestly) |
| Feedback/diagnostics upload (`feedback/*`, `diagnostics/*`) | — | Pending | No feedback submission — needs a feedback destination endpoint (owner decision: where submissions go; local diagnostics export already exists on the Maintenance/Diagnostics surfaces) |
| Marketing site (`apps/marketing/*`) | — | Pending | No equivalent in Rust — a marketing site is out of scope for the local-first app (owner decision) |
| Docs site (`apps/docs/*`) | `README.md` only | Partial | No docs site |

---

## 11. Rust checkpoint evidence index (what exists, not what passed)

These are the named tests/code paths this audit relied on. None were re-run
for this draft; upgrade rows to `Exercised` only by running them (or a
browser/CLI check) and recording date + command in the row.

| Evidence | Location |
|---|---|
| HTTP integration tests (auth/pairing, import, forms↔JSON, MCP opt-in, terminal persistence, forge detect, issue catalogue) | `tests/http.rs` (`device_pairing_narrows_access_persists_and_revokes:145`, `cli_imports_t3_backup_idempotently:289`, `browser_forms_round_trip_to_json_and_escape_workspace_content:336`, `mcp_exposes_discovery_and_keeps_delegation_opt_in:442`, `terminal_keeps_the_same_shell_between_browser_requests:483`, `source_control_detects_the_current_repository_and_blocks_archived_writes:87`, `issue_tracker_catalogue_and_panel_are_available_without_a_network_probe:274`) |
| Provider catalogue contract test (10 providers, incl. cursor since 2026-12-09) | `src/provider.rs` `providers_include_native_clis_and_acp`; cursor adapter tests `src/cursor.rs` `#[cfg(test)]` |
| Visual parity screenshots 2026-12-09 (Chromium headless, this machine) | Thread/draft/settings appearance/issues/pair/login/pull-requests/usage/source-control at 1440x900, thread at 390x844, dark via `workbench_theme=dark` file capture; real T3 pair screen captured at `127.0.0.1:3773` |
| Forge fixture tests (GitHub/GitLab/Forgejo/Bitbucket/Azure parsers) | `src/forge.rs`, `src/extra_forges.rs`, `src/more_forges.rs` `#[cfg(test)]` modules |
| Issue-tracker fixture tests (Linear/Jira) | `src/issue_tracker.rs` `#[cfg(test)]` modules |
| Browser capture tests | `src/browser.rs` tests; Chromium fixtures ignored (`README.md:107-113`) |
| Web shell assertions (links/routes) | `src/web.rs:1077+` tests |
| Verification commands (documented, not run here) | `README.md:107-113` (`cargo fmt/clippy/test`) |

## 12. How to make progress measurable

1. ~~Wire the unwired files~~ (done 2026-12-09: `settings_ui`, `cursor`,
   `attachments` declared, merged, dispatched; cursor tests pass). Next:
   exercise settings sections beyond Appearance, and image attachments,
   before upgrading those rows.
2. Split grouped rows when implementing (peerLinks, ACP registry, pullRequests
   write actions): one row per method before claiming any of them.
3. The biggest structural gaps, in upstream-spec order: `/ws` RPC transport
   (§5), hosted/relay/auth (§4a, §9), workflows (§5e/§8), speech (§4c),
   usage/billing (§9), interactive browser/preview (§5c/§9), i18n (§10),
   shortcuts (§10), desktop Electron behaviours (§2), mobile beyond four
   screens (§3).
4. Never mark `Exercised` from memory: paste the test name or command + date
   into the Evidence cell and keep the raw upstream identifier in column 1.
