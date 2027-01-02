# Parity checklist

The number Main reports to the owner is **done elements over catalogued
elements**, with the per-unit split underneath so a number moving backwards is
visible. An element is `done` only when both states have been captured and
verified against T3 — drawn is not done, and wired-but-unverified is not done.

**Coverage caveat:** only the units below that are marked *catalogued* have their
elements listed. Units marked *not catalogued* are open in full and are **not**
in the denominator, so the percentage is over catalogued elements only. The
coverage line is the honest companion number: it says how much of the screen set
this percentage actually speaks for.

Units: the 17 reference screens plus the shared chrome they sit on. Frame names
in `/downloads/t3ref` map onto them; a few screens have two frames (for example
`11-browser` / `11-palette`, `12-devices` / `12-local-folder`, `14-projects` /
`14-after-add`, `16-worktrees` / `16-after-send`), which is why the frame count
is larger than the unit count.

## Coverage

- Units catalogued: 1 of 18
- Elements catalogued: 14
- Elements done: 10 in the inherited tally. Run 12 updates the open evidence
  below. Under the current sizing/ink baseline, any new table layout build
  reopens the existing cell-wrapping and collapsed-wash evidence; re-take it
  before calling either done. The prior assistant footer evidence remains
  reopened because it silently relied on a T3 hover frame.
- Three-width card geometry/inset verified: 502.4 / 588.8 / 588.8 at
  980 / 1100 / 1440, y76 and h230 throughout, 52px header plus 24px inset.
  Full visual table row is still open: no horizontal edge mask/copy control,
  ~4px bottom delta, remaining rendered glyph differences. Do not treat the
  equal 617.8px content width or matched drag as evidence for all of those.

## Unit 1 — Transcript / thread view (catalogued)

Reference frames: `s02-thread-default`, `f01-footer-default`,
`f02-assistant-hover`, `f03-assistant-icons-hover`, `f04-user-icons-hover`,
`wide-t3-table2`, `wide6-collapsed`, `wide6-expanded`.

| Element | State | Evidence |
| --- | --- | --- |
| User message card, collapsed, clamped with fade | done: the fade now washes (the cut lands mid-row, last body line at rel 168..172, clip 176, T3 167..177) - `t7` vs `t3w8-1100x780`; card 589 x 230 at 1100, and the block spacing is 52/42/32 against T3's 52/42/32. Card position is 24 px lower than T3's (transcript top inset, tracked in HANDOVER) - previously REOPENED: geometry is T3's (589 x 230 at 1100x780, `t5`), clamp 11rem = 176 px and the fade a 28 px mask-derived ramp, both derived from T3's source with its real root font size of 16 (`client-settings.json fontSizeInterface: 16`); label ink 18 px above the card bottom, ink right 1026 against T3's 1025. Still open: the fade has nothing to wash because our fixed table columns end the content 44 px above the cut, so the cut does not land mid-row the way T3's does until the table column rule lands |
| "Show full message" control on the collapsed card | done | `collapse5` |
| Expanded card, content stacked in the column | done | `less2-expanded` |
| Wide table clipped and scrolled inside the card | REOPENED: re-verified clipping on the borderless frame (`t7`, content 624 px in a 561 px lane, clipped at 1032) against `t3w8-1100x780`; the scroll bar drag was proven on `bar7` when the table still carried our own outer border, so the drag needs re-taking on this frame |
| Horizontal scrollbar under a wide table | OPEN: T3's Markdown override leaves opacity 1 at rest. The folded card hides the true table-bottom thumb by clipping it, not by hover. Gravel now paints a six-pixel idle/hover thumb at that true edge, does not disturb any collapsed fade-band pixels, and detects real drag at all three widths. Width, absolute position and wrap geometry still to be rechecked on the final build | `run12-t3-*`, `run12-bar-*`, held/rest and short overflow fixtures |
| Cell wrapping at T3's column widths | Reverified on the wide fixture's region cells and column widths; full visual verdict open. On real captures `ap- / south- / 1` and `eu- / west-1` now match, region inner area 43.36px on both. T3's text-wrap:pretty, glyph shaping and horizontal edge fade still matter elsewhere | `run12-wrap-*`, `run12-ref-geometry-1100.json`, test log `run12-test-shaping2.log` |
| Row hairlines under header and rows | drawn to T3's rule, unverified against T3 | `t7`: row bottom hairlines only, no outer border, none under the last row (the stroke and radius that drew the stray vertical rule are gone) |
| "Show less" placement and both directions | done | `less2-expanded`, `fix-a`, `fix-b` |
| Assistant message body | done | `type1-collapsed` vs `f01`: the same body line is 389 px against T3's 388, "What I did" 77 against 75, paragraph pitch 22, bullet pitch 26/27. Body is 14 px and H3 16 px |
| Assistant footer: copy icon, branch icon, timestamp | CREDITED (run 19) | Hover-revealed with its space always reserved, the way T3 draws it: with the pointer parked in the sidebar the footer band holds no ink at 1100 (0 rows in y555..600), and with the pointer on the assistant message the row appears at y569..581. The glyph is lucide GitFork at size-3 (TimelineAssistantRows.tsx:196), which replaces the reply arrow this row used to draw, next to lucide CopyIcon and the day-aware 12 px clock stamp (12/13 2:01 AM on the fixture message). The footer had in fact never appeared on hover: its body rect was built from two cursor points and came out zero-width, so the hover zone could not contain the pointer. Fixed by taking the right edge from the column. Verified on 8201b298. |
| User footer: timestamp, copy, link glyph | done, day-aware stamp verified (`t9`: 863..918 / 923..932 / 938..961 / 967..982 against T3's 864..917 / 922..931 / 937..960 / 967..982); drawn to T3's pixels, action pending feature: copy wired, link has no message-link feature behind it yet | `foot2-user-hover`, `foot2-user-copy-hover`, `foot2-user-link-hover` vs `f04-user-icons-hover` |
| "Scroll to end" pill, hidden and visible states | done | `pill2-hidden` (at the end, pill absent), `pill2-visible` (scrolled up, pill drawn), `pill2-afterclick` (clicking it scrolls to the end: offset 0.0 -> 200.4 and the pill hides) vs `wide-t3-table2`; 107 x 22 px, centred on the column at 980, 1100 and 1440 (`pill980-visible`, `pill2-visible`, `pill1440-visible`), bottom edge 22-23 px above the composer |
| Wrapped table cell is not cut mid-line | OPEN, truncation fixed and unproven in the pair: the cut was the table's own scroll viewport, 15 px above the card clamp (cell clip `94..255` against a card clip ending at 270, the 15 px being the bar strip 7 + 2 x 4). Floating the bar puts the cell clip on the clamp and the wrapped line now runs 250..259+ (87, 96, 103, 106, 114, 122, 130, 138, 146, 154) with `homelab`, `astra`, `south-`, `worl` whole. Still owed: the ink token (our header is black and body 10 where T3 is 25) and the ramp re-measured row for row on complete lines, both at the three widths | `/tmp/cap/cut11j-noclip`, `/tmp/cap/cut11j-float` |
| Code fence rendering in the transcript | CREDITED (run 20) | The block is T3-shaped instead of a rounded #f3f1f1 panel: fill 254 (its `--code-background`, card 90% over the page), 1 px border at 70% of the border colour, radius 8, a header row with the language in 10 px monospace and a copy control on the right, then the body in 12 px monospace. Syntax colour is T3's own: its light code theme is `pierre-light` (editor background #ffffff, foreground #0a0a0a, 248 token colours), taken from the app bundle at assets/pierre-light-D3X6mB5a.js, converted to a TextMate theme at assets/themes/pierre-light.tmTheme, and loaded by syntect, which is the renderer he chose. Verified at 1100 on 9c9010f7 with a rust fence in the fixture thread, 0 rect-invariant failures. |
| Composer inside the transcript screen | not built as a matched unit | `s05-composer-focus` |

## Unit 2 — Shared chrome (catalogued run 16b; eleven elements, one credited)

Window controls, top bar with project breadcrumb and the four right-hand
actions, sidebar rail and thread list. Frames exist (`our-header`, `our-sidebar`,
`s02-thread-default`) but the elements have not been catalogued or verified.

## Functional units

The behaviour behind the chrome lives in `FUNCTIONAL-UNITS.md` (18 units, with
state and evidence per unit). The chrome catalogue is closed; the units are the
real work.

## Units 3-18 (not catalogued)

`00-onboarding`, `01-main-empty`, `02-settings-general`, `03-appearance`,
`04-chat`, `05-diffs`, `06-keybindings`, `07-voice`, `08-snapshots`,
`09-providers`, `10-threads`, `11-browser`, `11-palette`, `12-devices`,
`12-local-folder`, `13-scheduled-tasks`, `14-projects`, `14-after-add`,
`15-source-control`, `16-worktrees`, `16-after-send`, `21-thread`,
`30-codefence`.

Each is open in full. They are not in the denominator until catalogued, so the
percentage understates the work rather than overstating it.

## Interaction checks (not elements, not in the count)

- Table horizontal scrollbar drags with the mouse: done, offset 140.7 -> 0.0
  under a real mouse drag (`clean-bar-before`, `clean-bar-left`).
- Transcript wheel-scrolls after `scroll_source.drag = false`: done, offset
  144.4 -> 0.0 (`clean-wheel-before`, `clean-wheel-after`). egui implements no
  keyboard scrolling in ScrollArea, so Page_Up is not a check.
- Footer rows: both roles render at T3's measured ink positions, the user
  row appears only while the pointer is over the message or the row itself, and
  only the hovered icon darkens (196,191,191 -> 123,113,113). The copy icon is
  wired to the clipboard; the branch and link icons are drawn and hoverable but
  their actions are not wired (no fork or message-link feature yet).
- The expanded card's table opens at offset 0 on every collapsed -> expanded
  transition (one-shot reset keyed per message), so the table starts where
  T3 starts. The cause of the jump that made it start at the far edge is
  still unnamed; see HANDOVER.md run 3.
- Sidebar search filters as typed and Escape restores the whole list (run 58):
  "Advance" left only "Advance target" under its project group, and Escape
  brought back all four rows with the field's placeholder showing again.
- Every header tab switches content, and each one's body is real rather than a
  stub (run 58): Terminal, Dateien, Diff, Pull Requests, Linked items, Chat and
  Versionskontrolle each produced a different screen, and the Terminal's is the
  no-session state with its command runner, not an empty frame.
- Run diff and checkpoint restore work end to end (run 58). "Diff / restore" on
  a run opens "Run #N diff" with the run's own working-tree patch under both
  "Before this run" and "After this run": a run made while the tree carried an
  uncommitted edit recorded 146 bytes on each side and the window showed that
  patch. "Restore workspace" then reversed the recorded change (the probe line
  was gone from README.md and `git diff HEAD` was empty afterwards) and the
  window closed. A run over a clean tree records an empty diff, which the window
  draws as "No output." - that is honest, not a gap: the tree had nothing to show.

### Named gap: restore leaves no visible confirmation (run 58)

Restore mutates the working tree, and its outcome sentence goes to `self.notice`
(workbench-desktop.rs:9500), which only renders inside Settings -> Local server
(workbench-desktop.rs:11102). So the dialog closes with nothing on screen saying
the workspace changed. T3 reports such actions with a toast; we draw a toast only
for the provider notice. Dependency: a general toast host. Until it exists the
restore stays wired and correct, and this line is the record.

## Functional parity (behaviour, not elements)

The element tables count visual elements. These rows are behaviours that are
missing or narrower than T3, tracked separately so a matched element does not
hide a functional gap.

| Behaviour | State | Note |
| --- | --- | --- |
| Sidebar search scope | NARROWER | Search matches loaded thread titles and project names only. T3 also searches thread message content and remembers recent queries, so a query that appears only in message bodies returns nothing here. |
| `/side` and the side chat pane | MATCHED (run 49) | `/side` in the composer's slash menu POSTs `/threads/{id}/side`, and the side chat opens in T3's right-hand pane beside the thread it was split from (`sideChatPane.ts`): its title, its own transcript from a separate snapshot fetch, its own composer that sends to the side thread, and a close control. The thread list keeps side chats out of the project cards, and a side thread opened on its own still carries "Side chat of <parent>" with a way back. The pane header is T3's `SubagentPaneHeader`: the title, then two icon-xs ghost-muted buttons whose key is also the tooltip - Open in main view (lucide ArrowUpRight) and Close (lucide X) - with no text labels and no button frame. Verified by driving the app: `/side` created thread 5, the pane drew beside thread 1, and a message sent from the pane's composer landed on the side thread (thread 14, parent 1, turn completed); run 50 drove the header controls on the German fixture - the tooltips read "Schliessen" and "In Hauptansicht oeffnen", Open in main view closed the pane and opened the side thread in the main view (thread 20), and Close closed the pane with the parent still in view. |
| Paperclip opens the OS file dialog | PARTIAL (run 49) | The paperclip opens the real GTK chooser on a worker thread and the window keeps painting behind it, which is T3's behaviour (`dialog.showOpenDialog`). Two gaps: the click-through itself is unproven on this box because its window manager has no `_NET_ACTIVE_WINDOW`, so a harness cannot focus the chooser and type a path into it; the path-to-staged-chip half is covered by a unit test (`a_chosen_path_becomes_a_staged_attachment`) rather than a driven capture. The workspace listing that used to sit behind the paperclip is still reachable from the `@` menu. |

## Localization (unit 8)

Gravel renders what T3's catalogs key, with upstream's own translations in
all eleven locales (`assets/i18n/*.json`, held at key parity by
`catalogs_have_parity_across_locales`). Where T3 hardcodes English - the
thread view's "Recent runs", "Latest user message" and the run rows'
"Diff / restore" - Gravel draws the same English in every locale, because
that is what T3 draws: those are parity, not gaps, and no key is invented for
them. Wired so far: sidebar search and footer, workspace tab strip, the
working-directory line, thread details (project, provider, access), run and
thread statuses, the composer placeholder, and the side pane's header, hint
and Send. The one strip label still literal is "Linked items", which has no
upstream key either. The side pane's header controls are keyed and drawn as T3
draws them: icon-xs ghost-muted buttons whose key is also the tooltip, Close
(10da7d087cc8511f) and Open in main view (21eea487049664c8).

## Unit 15 - Settings (gap list, run 50)

Read from source: our `SettingsSection::ALL` in `src/bin/workbench-desktop.rs`
against upstream's `apps/web/src/routes/_chat.settings*.tsx`. Upstream has 28
route files but only 25 live pages - `beta`, `storage` and `integrations` are
redirect stubs to `labs`, `maintenance` and `browser`.

| Upstream page | Upstream panel | Gravel today |
| --- | --- | --- |
| general | `GeneralSettingsPanel` | SettingsSection::General |
| appearance | `AppearanceSettingsPanel` | Appearance |
| chat | `ChatSettingsPanel` | Chat |
| keybindings | `KeybindingsSettings` | Keybindings |
| providers | `ProviderSettingsPanel` | Providers |
| projects | `ProjectsSettings` | Projects |
| scheduled-tasks | `ScheduledTasksSettings` | Scheduled tasks |
| access | `ConnectionsSettings` (access scope) | Sharing & access |
| labs | `LabsSettingsPanel` | Labs |
| diagnostics | `DiagnosticsSettings` | Diagnostics |
| archived | `ArchivedThreadsPanel` | Archive |
| about | `AboutSettingsPanel` | About |
| tools | `ToolsSettingsPanel` (MCP servers) | MCP - same surface under a different nav label, and ours also lists skills |
| connections | `ConnectionsSettings` | Connect - only the T3 Connect link and what it can see, no connection rows |
| devices | `DevicesSettingsPanel` | Devices - the device-hub switch writes `enableDeviceSupport` and the agent switch `enableAgentDeviceAccess`; hub readiness, tool versions and the EAS/SimLock host editors need device hosts this build has not got |
| browser | `BrowserSettingsPanel` | Browser - Agent access writes `enableAgentBrowserAccess`; Browsing and Recordings need a browser surface this build has not got |
| diffs | `DiffsSettingsPanel` | Diffs - the whitespace row writes through the server setting |
| maintenance | `MaintenanceSettingsPanel` | Maintenance - Database section reads storage and reclaims it |
| open-source-licenses | `OpenSourceLicenses` | Open source licenses - every crate this build links with its declared license, reached from About, not from the nav (landed run 57) |
| secrets | `SecretsSettings` | gap: Secrets - needs a secret provider configured on the server; this server has none |
| snap-shot | `SnapShotSettings` | gap: Snapshots - upstream drives a macOS screen-capture bridge (permissions, sounds, a shortcut); this build has no capture surface, so the page would be switches over a capture that never happens |
| source-control | `SourceControlSettings` | Source control & issues - Review guides writes `reviewGuidesEnabled`, the flag the server checks before it generates a guide; host tokens come from the server environment and the writing-style and merge-method rows have no consumer |
| threads | `ThreadsSettingsPanel` | Threads - five groups, each writing through `server.updateSettings` |
| voice | `VoiceSettingsPanel` | Voice - the server's transcription status and the cloud speech keys |
| worktrees | `WorktreesSettings` | Worktrees - location, submodules, branch naming, last run on open |

So the settings surface is 23 of upstream's 25 pages, and 2 are named gaps rather than surfaces. Every
page we do have is a real body, not a stub: the smallest is About and the
largest is Providers, and each reads and writes through the routes it shows.
The nav order and labels follow `settingsSearch.ts` where the page is shared.

Two naming divergences to settle rather than record: T3's nav says "Tools" for
the MCP server list, ours says "MCP"; and T3 splits Connections from Devices
while ours folds both into one "Connect" page that only links the account.

This list is source reading, not driven pixels. The next cycle takes the first
missing page that can be real end to end from a route we already call, then
drives it on the fixture before it is called done.

### Open source licenses (landed run 57)

T3's page reads a manifest its web build generates (`/third-party-licenses.json`,
decoded by `@t3tools/shared/thirdPartyLicenses`): a search box, a filtered/total
count, and one collapsible row per dependency with its license text. Upstream
reaches it from About - `SettingsSidebarNav` maps `/settings/open-source-licenses`
to `/settings/about` - so it is not a nav row here either: `SettingsSection::Licenses`
is in the enum and the body dispatch but deliberately absent from `REGISTRY`, and
About's "Licences" line is the link.

Our manifest is generated from the Rust dependency tree instead of npm:
`scripts/parity/licenses.py` runs `cargo metadata --offline --all-features` and
writes `assets/third-party-licenses.json` - 494 crates, name, version and the
license each one declares - and the page reads it through `include_str!`. The
page shows the search box, the count and the rows. `--all-features` matters:
without it `cargo metadata` resolves default features only and the first
manifest silently missed the 146 desktop crates (egui, winit, the wayland and
x11 stack), which `tests/licenses_manifest.rs` caught on its first run.

That test is the staleness guard: it holds the manifest against `Cargo.lock`, so
a dependency change that is not followed by a regenerate fails the gate with the
missing and extra crates named, instead of the page quietly listing an old tree.

Two honest differences from upstream, recorded rather than papered over: the rows
carry license *identifiers*, not license texts (upstream's manifest bundles the
texts; ours would need every crate's LICENSE file from the registry), and the
rows are one wrapped line rather than a collapsible panel per dependency. The
first row layout was right-aligned and the widest license string was cut at the
window edge - seen in pixels - so the license sits inline after the version now.
Regenerate the manifest with the script when dependencies change.

### Nav order and labels (fixed run 51)

Nav order matches T3's `settingsNavGroups` (five groups; Preferences and More
carry hidden headings). The entries still missing are pages not built yet: Open source licenses, Secrets, Snapshots.

The nav was already drawn in T3's five groups (`settingsSearch.ts`
`ALL_SETTINGS_NAV_GROUPS`), with Preferences and More hiding their headings.
What was wrong: the agents group labelled the tools page "MCP" where T3 says
"Tools" (`settings_mcp` now carries T3's own translation in all eleven
locales); the connections group listed Sharing & access before Connect where T3
lists connections before access; and the More group had About last where T3 has
labs, about, archived. All three are fixed.

Two differences stay, recorded rather than hidden: our Diagnostics page has a
nav row of its own and T3's nav has no diagnostics entry at all (it reaches that
page elsewhere), and our "Connect" page is not T3's "Environments" - it links
the T3 Connect account and shows what that account can see, where T3 lists
connected environments row by row.

### Localization debt in the settings pages (measured, not typed)

`scripts/parity/literal_sweep.py` counts English typed straight into the
settings pages as Rust string literals. It is the half the catalogue check
cannot see: a key that resolves in eleven locales is fine, a sentence that
never reaches a locale renders in English on a German page and no test fails.
Today the sweep reports **29** such literals.

The sweep's scope is the settings surface, so it understates the debt. Run with
`--rest` it finds **110** more English literals outside it - the thread view's
own copy ("Before this run", "After this run", "Restore workspace", "Cancel
run", "Back to thread"), the sidebar ("Add project", "No threads to show.
Create one below.", "No matching threads", "Settled"), the profile and local
server pages, the pull request and issue panels ("No open pull requests for
this thread.", "Select a thread to see its issues."), and the server status
line. Those are the same two cases as the settings list - T3 has a key for the
row, or the sentence is this build's own - but they have not been sorted into
those two piles yet. That is the i18n unit's real remaining work, and it is
counted here rather than guessed at.

Two batches are converted so far. Fourteen in one pass (Remove profile, Search,
Add project, Settled, Thread title, Pull requests, Issues, Cancel run, Archived
threads, Copy link, and the sign-in hint) and nine lines in the next (Name
(optional) twice, Unlink, Branch, Switch branch, This folder is empty., Save
file, Description twice). Each one is drawn with `self.tr` against an alias in
`provenance.json` that names its upstream id, and the alias carries upstream's
own value in all eleven locales. The outside-settings count fell 110 -> 87.

What stays English, and why: "No output." lives in `ui_code_block`, a free
function with no locale handle, so converting it means threading a locale
through every caller; "Close terminal" collides with an existing alias for a
different upstream key and needs its own name. The other 84 are this build's
own sentences, with no upstream row to borrow.

The rule for closing them, in order: where the row exists in T3, its copy is
already keyed, so the fix is to draw T3's key instead of our sentence; where
the sentence is our own explanation of this build and T3 has no such row, the
fix is to delete the sentence rather than keep English on a translated page.
Eleven are closed so far: the projects, scheduled-tasks and pairing-links
empty states, then Add server, Add instance, Refresh, Processes, Archived, No
archived threads, Daily processed tokens and Totals, each drawn from T3's own
key in all eleven locales. The rest are mostly our own explanations of this
build, which have no upstream row to borrow.

Inventing a key for our own prose is not an option - the catalogue only carries
T3's own translations.

Checked against upstream's `en.json` (run 57): of the 32 that remain, exactly one
is an upstream key word for word - "Add variable" (`68a76cecbc1e0b6d`), now drawn
from the catalogue in all eleven locales instead of typed, which took the sweep
to 32 from 34. The others are either this build's own explanations ("Not linked.
Linking is not available on this host...", "Check reachability") or fragments of
longer upstream sentences, so borrowing a key would put a sentence on screen that
does not mean what the row does. They stay English until either T3 grows the row
or the explanation goes.

Two of them went the other way in run 58: the Connect page's two "Not linked."
sentences said more than T3 does, so the status line now draws T3's own keyed
"Not linked" (`b585750ca136f35d`, eleven locales) instead of a sentence T3 never
writes. What the sentences explained - this host can link but does not, or cannot
link at all - is still on the page in its own rows.

One label followed: the Providers page's "Accounts" heading is T3's
"Signed-in accounts" (`8e3bdf76bd97ef90`), now drawn from the catalogue in all
eleven locales. The rest of the remaining labels were checked against upstream's
source and catalogue and none of them appear there word for word, so they are our
own wording for rows T3 words differently - matching each one is a copy-by-copy
job, not a sweep.

### Settings nav scrolls in place (run 56)

The nav had no scroll area: at an 800 px window the rows below `Verbinden` were
clipped and could not be clicked at all, so Sharing & access, Maintenance,
Labs, About, Archive and Diagnostics were unreachable on a laptop-height
window. T3's own sidebar scrolls its content (`SidebarContent` with
`overflow-x-hidden` in `SettingsSidebarNav.tsx`), with the title above it
staying put, so the nav now sits in a vertical `ScrollArea` under the same
pinned heading. Proved at 650 px: wheeling over the nav brings Freigabe &
Zugriff and Wartung into view and the row opens (screenshot in the run log).

### Diagnostics page (run 56)

T3's diagnostics is a live process table (CPU, PID, CPU time, a sampling
window) with `Server PID`, `CPU` and `PID` column labels; ours is a summary of
facts with labels of our own (Sampled, Descendant processes, Server CPU, Server
memory, Host CPU, Host memory). The shape is a structural divergence and is
recorded as one: closing it means building the table, not renaming rows.

Copy from T3 so far: the `Refresh` action, `Server PID`, and the descendant
empty state (`No live descendant processes found.`). Our description sentence
above the button is deleted, since T3 has no such row.

`scripts/parity/literal_sweep.py` does not see labels assembled as
`("Server PID".into(), value)` tuples; that is how the remaining rows on this
page are drawn, so it undercounts here. The labels are listed above so the
blind spot is not silent.

### Access page (run 56)

T3's page is one section, `Authorized clients` (`ConnectionsSettings.tsx:1491`,
key `a353886ba6693ab7`), holding the pairing links and the client sessions with
their scopes, last connection and revoke actions. Ours splits the same data
into Devices, Pairing links and a create form, which is a structural
divergence, not a copy one.

Copy now from T3: the page sentence (`Inspect pairing links and authorized
clients.`), the empty state (`No pairing links or client sessions.`) and the
create heading (`Create link`). Still ours in English: the `Pairing links`
heading, which only exists because of the split above; it goes when the page is
restructured into T3's single section.

### Threads page (landed run 51, all five groups)

`ThreadsSettingsPanel`'s five groups, each control writing through
`server.updateSettings` with the page re-reading the record:

- New projects: Clone into host folders (`ghqCloneLayout`)
- Snooze presets: the durations the thread menu offers, added and removed here
  (`snoozePresets`, capped at 8, an "In <minutes>" or "At <day> <time>" preset)
- Usage limits: Snooze until limits reset (`snoozeLimitedThreads`), Resume after
  usage limits (`autoResumeLimitedThreads`)
- Auto-settle: Auto-settle merged threads (`sidebarAutoSettleOnMerge`) and the
  idle window in days (`sidebarAutoSettleAfterDays`)
- Text generation: the provider and model that write thread titles
  (`textGenerationModelSelection`) and the title instructions
  (`threadTitleInstructions`)

Preset labels use T3's own wording, including its plural messages: a duration
is drawn from the locale's own `one`/`other` template ("In 1 Stunde", "In 3
Stunden", "In 1 minute"), and a day preset names the day it lands on plus the
time ("Heute Abend 18:00", "Morgen 09:00", "Montag 09:00"), with "Next
<weekday>" when the weekday is today's. The templates come from upstream's
structured plural entries, copied into our catalogs as {count} templates, so the
wording matches T3 rather than approximating it.

Settings rows now draw T3's switch - a rounded track with a round thumb, the
accent fill when on and the input fill when off - instead of a checkbox. T3's
`Switch` is the control every settings row uses, so the shape is part of the
row, not decoration.

### Diffs page (built run 54)

T3's Diffs page has four rows. Ours draws two, the ones with a setting behind
them: "Hide whitespace changes" (`diffIgnoreWhitespace`, which the diff
request reads) and "Default diff file state" (`diffFilesCollapsed`, expanded
or collapsed). Named gaps, not drawn: **Diff layout** (T3 offers stacked and
side by side; this build's panel draws one stacked layout, so a select would
change nothing) and **Diff colors** (one scheme ships here).

### Appearance page (audited run 54)

T3's Appearance is two sections: **Colors & themes** (theme, then the built-in
family picker) and **Interface** (contrast, glass opacity, chat width, HTML
preview width, effort display, math rendering, panel animation duration,
environment identification, composer context, thread details). Ours now draws
both headings in T3's order, with the theme family and the light/dark choice
in the first and the ink and layout controls in the second.

Drawn and real: contrast, glass opacity, panel animation (all three now use
T3's slider shape: output box with its unit first, 6 px rounded rail, primary
fill to the thumb, muted 22% after it, 1 px inset border, 16 px ringed thumb),
chat width, sidebar row layout, effort display, composer context and thread
details items. Each one changes the app rather than storing a flag.

The theme picker is T3's, and stays. T3's own built-in themes are
`T3_CHAT_THEME`, `GROVE_THEME`, `OCEAN_THEME`, `EMBER_THEME` and `IRIS_THEME`
in `@t3tools/shared/themePalettes`, drawn by `ThemeLibrary` in
`ThemeSettings.tsx`; the five chips on this page are those five themes with
their own names, which T3 does not translate either. What T3 has beyond the
chips - artwork, per-theme variants, importing a custom theme file - is not
built here and is a named gap below.

Rows this build had and T3 does not are deleted rather than left in English:
**Type size** (Small / Default / Large) and **Sidebar row layout**
(Comfortable / Compact). T3 has font sizes per surface (`Interface font size`,
`Prompt font size`, `Code font size`, `Terminal font size` in
`TypographySettings.tsx`), not one global scale, and it has no row-layout row
(`SidebarNavigationSettings.tsx` only shows and hides nav entries). Their names
are kept here so nothing looks silently lost and they stay in git history.

Two divergences are kept, and only two, each because the build cannot be
operated without it:

- **Design** (Light / Dark / System). T3 folds the light and dark variants into
  its theme picker; with our family picker gone, this is the only control that
  switches the app out of following the desktop, so deleting it would take away
  dark mode rather than a decoration. Recorded, not translated, because the row
  is ours.
- **Language**. The only way to set the interface language from inside the app;
  the command line and environment also set it, but a reader in the app has
  nothing else.

Named gaps with no surface behind them, so no control is drawn: HTML preview
width (this build renders no HTML in a message) and math rendering (no TeX
layout engine).

### Maintenance page (landed run 52)

T3's `MaintenanceSettingsPanel` is not storage retention - that belongs to its
Worktrees page - it is Updates, Background activity and Diagnostics. Landed,
each row writing one setting the server already stores:

- Updates: Continue threads after restarts (`continueThreadsAfterServerUpdate`)
- Background activity: Keep awake while agents work (`keepAwakeWhileAgentsWork`)

Driven on the German fixture: the page reads "Wartung" with the groups "Updates"
and "Hintergrundaktivität", and clicking the keep-awake switch took the server's
`keepAwakeWhileAgentsWork` from true to false.

The Updates group's third row is drawn too, and its control is a check rather
than T3's switch. T3's "Check provider versions" turns automatic version checks
on and off; this server has no setting for automatic checking, but it does
expose the check itself (`server.refreshProviders`), so the row runs that check
and prints the server's own `checkedAt` answer beside it. Driving it on the
German fixture turned "Anbieterversionen prüfen" into a check whose result reads
2026-12-29T16:20:49Z. Diagnostics is a nav row of its own here, which is where
T3's Maintenance sends you.

Note for the next page: our server's own web settings UI keeps storage cleanup
and worktree retention under `/settings/maintenance`, but T3 keeps them on its
Worktrees page, so that is where they belong when that page is ported - not a
second copy under Maintenance.

### Worktrees page (started run 53)

T3's `WorktreesSettingsPanel` has three groups: Creation (worktrees directory,
start from remote, submodules), Branches (branch naming) and Cleanup (worktree
retention and storage cleanup, from `StorageSettings.tsx`). The page exists now
in the Code group of the nav, with the Creation group's first row landed:

- Start new worktrees from remote by default (`newWorktreesStartFromOrigin`)

Driven on the German fixture: the page reads "Worktrees" with the group
"Erstellung", and clicking the switch took the server's
`newWorktreesStartFromOrigin` from true to false.

The Cleanup group is in too, from T3's `StorageSettings.tsx` rows: the Worktrees,
Rotated logs and Browser artifacts retention days, saved together into
`storageCleanup`, plus "Delete now", which runs `server.runStorageCleanup` and
prints the report's removed count and freed bytes beside the button. Driven on
the German fixture: the section reads "Bereinigung" with the three day fields,
and Delete now ran the cleanup. The report is drawn the way T3 draws it: a
count line (removed, kept, failed, freed) and then one row per entry with its
outcome, path, reason and size. With a seeded worktree directory the page read
"Letzte Ausführung · 0 · 1 · 0 · 0 B" and "kept ·
/tmp/run43/server/worktrees/proj/wt-probe · retention not configured · 6 B".

Still to wire on this page, each with a field the server already stores: the
worktrees directory (`worktreesDirectory`), submodules (`worktreeSubmodules`),
branch naming (`branchNamingMode`, `branchNamePrefix`,
`branchNameInstructions`), the remaining cleanup fields
(`worktreeSettledAfterDays`, `worktreeKeepWhen`), and
`server.reclaimDatabaseSpace` with `server.getDatabaseStorage` and
`server.getStorageCleanupReport` for the database figures. T3's last-run list also groups by
machine; this build shows one server's report, which is what it has.

## Known divergences we are choosing, not missing

Tracked in `T3-QUIRKS.md`: the collapsed card's bleed past the card edge (we
match it on purpose), and the fixed-width table columns (a divergence from T3's
content-driven layout until the three-width captures are done).

Found while measuring, still open (numbers, not impressions):

- Closed by run 7: the assistant body's block gaps. Body ink to heading ink is
  now 29 against T3's 29 and heading ink to first bullet 21 against 21, from
  +2 px above the heading and -3 px below it (`type2-collapsed` vs `f01`).
- Closed by run 7: the bullet marker. The bullet takes a 4 px leading space
  with the 4 px returned as one more space after the glyph, and the pair now
  matches T3 exactly: marker ink 318..322 in both, item text starting at 334
  against T3's 335 (`type3-collapsed` vs `f01`). Ordered markers were not
  measured and keep their 8 px.
- The timestamp font metric: T3's "5:33 PM" is 47 px in the assistant row and
  48 in the user row, ours 44..46 at Inter 12 px. Under 2 px, unresolved.
- The collapsed card's clamp height: SETTLED BY SOURCE, and the 230 was the
  real card. From the public T3 Code repo (MIT, cloned read-only to /tmp/t3src,
  never into this tree): the fold is `max-h-44` = **11rem**, fixed, with
  `overflow-hidden` (apps/web/src/components/chat/TimelineUserMessageRow.tsx
  :1375); the fade is a CSS **mask** over the last `1.75rem` (28 px),
  `linear-gradient(to bottom, black calc(100% - 1.75rem), transparent)`
  (lines 1348-1350, applied at 1385); and the card only folds when the
  unclipped content is at least **2 x 11rem** tall (useTallEnoughToFold.ts,
  "opening a fold always at least doubles what is on screen"). The height
  cannot vary with the window. Run 9 corrected the arithmetic: the root font
  size is 16 (T3 sets it from the interface size setting and the fixture has
  16), so the clamp is 176 px and the card is 12 + 176 + 6 + 24 + 12 = 230 px,
  which every one of T3's eight-column frames measures at every width. The
  earlier 160 px readings were not the clamp. Re-implement these rules
  in our own code; the frames still have to prove them once the toast is out
  of the way.

Closed by run 7: the transcript column is now derived from the window instead
of being a fixed 733 px, so at 980x720 the card sits at 383..971 inside the
window and the body wraps instead of being clipped (`col-980b` against the
broken `col-980`). Also closed by run 7: the "Scroll to end" pill, built and
verified in both states plus its click.

Closed by run 6: the collapsed card's clamp (160 px, was 129) and the markdown
type size (14 px body, 16 px H3). `bar7`'s scrollbar comparison was re-taken
after the column moved 17 px left: `bar9-bar-before`, `bar9-bar-right`,
`bar9-bar-left`, offset 0.0 -> 146.8 -> 0.0, `vx0=471`, zero
RECT-INVARIANT-FAIL.

## Capture caveat: our own toast

Our app draws a card-coloured toast ("Codex is not set up on ...") over the
first card's top 51 px, exactly like T3's. Frames `t7`, `t9`, `t10` and
`ours-1100` show the card starting at y 151 and a reader would conclude the
transcript inset is 75 px; the card's real top is 100, which is what the
transcript probe prints (`view=264.0,100.0`). Both harnesses now dismiss the
toast by finding its close glyph and refuse to capture while the orange button
is still on screen, so no future frame can measure short this way.


### Run 12 revalidation scope

The table-shaped layout experiment touches the collapsed card/clamp and full
line wash, full-message label when its neighboring content moves, expanded
stack, wide-table clipping/scrollbar, cell wrapping, hairlines and the wrapped
line. Those need fresh evidence. When shaped layout reaches non-table text,
reopen the text-bearing assistant message body, both role footers (including
user's time/copy/link placement), full/less label geometry and the pill's text;
buttons/wheel logic and pixel evidence about a specific old build are separate.
Current egui paint still lacks OpenType run shaping; measure wraps with a
shaper, and don't claim identical glyph positions from identical line breaks.

## Unit 2 — Shared chrome (catalogued run 16b)

Reference: T3's own token block, `apps/web/src/index.css:104-160`
(`--workspace-topbar-height: 52px`, `--workspace-titlebar-control-size: 2rem`,
`--workspace-titlebar-control-gap: 0.75rem`, `--workspace-controls-right: 0.75rem`,
`--control-radius: 0.5rem`, `--sidebar-content-inset: 0.5rem`,
`--sidebar-row-content-inset: 0.625rem`, `--chat-content-max-width: 46rem`),
measured against `t3w8-{980,1100,1440}` and
`run16-focus-{980,1100,1440}-expanded-rest`. Eleven elements.

| Element | State | Evidence |
| --- | --- | --- |
| Sidebar rail: width, right border, surfaces | CREDITED | 1px border at x=255, colour 231/228/228, present in both at 980/1100/1440 (column runs 420/480/500 px); sidebar surface 249/249/249 and page 252/252/252 in both. Our earlier note that T3 had no border was wrong: a single-row sample missed it, the column scan finds it |
| Top bar frame: height and bottom border | CREDITED (run 17) | T3 is 52 px with no bottom border (`--workspace-topbar-height: 52px`, no border-b in WorkspacePageHeader or its container, no hairline in y 0..90 of the 1100/1440 captures). Ours had two: our own hline in `ui_header` and egui's panel separator, which draws from `visuals.widgets.noninteractive.bg_stroke` (egui-0.34.3 `containers/panel.rs:304,731-737`) and is on by default. Both removed (`show_separator_line(false)` on the top bar). After: row 51 is page colour, no full-width hairline anywhere in y 0..90, sidebar border at x=255 unchanged, table viewport still 469.2..1034 y 122..479.8, drag 0 -> 53.0 |
| Sidebar top cluster: toggle, app title, back/forward | CREDITED (run 17, thread workspace) | At 1100x780 the sidebar toggle, title, back and forward appear at the reference positions. A real click hides and restores the 256px rail; a separate two-thread fixture verified select, Back and Forward with the breadcrumb and transcript both updating. This pass covers thread selection history within a connection, not navigation into unbuilt views. The title string reads "Gravel" rather than T3's "T3 Code" by Ansh's rename decision; its box and position are unchanged. |
| Sidebar search field with folder and compose icons | CREDITED (run 17) | At 1100 the folder/compose icons are ink-identical to the reference (x205..240, y68..82). The "Search" hint now matches the reference box (x40..84 against x40..85, same y71..81) and the magnifier shares the reference x range (17..30), 1px higher with a slightly heavier stroke. A click focuses the field; typing filters the thread list and shows "No matching threads" on a miss; Escape clears the query and keeps focus; ArrowUp/ArrowDown move the highlight; Enter opens the highlighted thread (verified by the breadcrumb changing from "proj / Markdown parity" to "proj / Sidebar history fixture"). Search scope is tracked on the functional list below. |
| Sidebar project row and thread row | CREDITED (run 18, selection fixed run 20) | The sidebar head is one white card with a hairline edge holding the project row and the thread rows. Card top lands on y103 at 1100 in both frames. Project row: 16x16 avatar tile at x18..33, y111..126 against the reference x18..33, y112..127 (1 px high), initials in the accent colour on the peach tile, name at 14 px, project age right-aligned (6d, from the newest thread timestamp); the add-project control replaces the age only while the row is hovered. Thread rows: title, then a cloud mark and the environment label, model mark at the right edge, 46 px pitch, no section heading or counter above the list. Run 20 fixed the selection: the open row is the row fill white plus a 1 px inset ring at 70% of the sidebar border, rounded 6 (SidebarThreadRow.tsx:1185-1190), not the grey chip it used to paint; hover on an unselected row is zinc-25. Verified at 1100 on 064fa9fc. |
| Sidebar footer: settled count and icon row | CREDITED (run 27) | Settled row on the reference geometry (label ink x18..57 on y707..715, count right-aligned to x216, chevron x228..232), with a real count from the server settlement table and a working shelf. Utility row holds all four entries in T3s measured slots: pull requests 23.5, issues 59.5, usage 95.5, update pill 131.5. Usage opens a populated page (23.9M total, provider shares, five chart columns, Limits note, Totals) from `/api/v1/usage/summary`; issues and pull requests open populated lists of the real pingdotgg/t3code issues and reviews; the pill appears only when the server says this build is behind its release feed and opens the release when clicked. Verified at 1100 on 25230144: with `WORKBENCH_UPDATE_FEED` pointing at a fake v9.9.9 release the pill draws at 131.5 with the gear shifted to 167.5, and with the default feed (the repo has no releases) the pill is absent and the gear sits at 131.5. Page switching is one `WorkspacePage` field, which is what stopped one page rendering another. |
| Top bar breadcrumb position | CREDITED (run 17, position only) | At 980/1100/1440, Gravel now puts the breadcrumb in the workspace column using the 20 px desktop gutter after the 256 px sidebar. Project ink is x 297..320, slash 334..337, and thread title 352..463 in both; Gravel text is 1 px lower. The project tile occupies the same 14 px slot but the fallback mark differs in colour and shape. Custom project favicons and breadcrumb actions are not covered by this position check. Verified on 0f4cdf78. |
| Top bar right-hand actions | PARTIAL (run 17) | Panel glyphs measured x 889..902, 921..934 and 953..966 at 1100, matching reference positions and 32px pitch. Clicks toggle a details popover, terminal drawer and workspace panel. Existing Gravel panel content is not equivalent to T3; do not count this row. |
| Composer shell | CREDITED (run 17) | Geometry verified on 9e26847b at 1100x780 against the T3 frame: card 648..759, height 112, 20 px under it, placeholder ink 21..35 px below the card's top border, toolbar ink bottom 94 px below it, and no line above the card. T3 reads the same on all five numbers, except its toolbar ink starts at 79 against our 77 because our icons are 2 px heavier. That took three fixes: card top padding 14->19, the gap above the toolbar row 4->14, and egui's panel separator switched off on the composer panel (it painted the line 6 px above the card). Border colour also matches now: 234/234/234 on the top and bottom edge at 1100x780 in both, after replacing `pal.hairline` with a neutral stroke from T3's own token `--chat-composer-outline: rgb(0 0 0 / 8%)` (ComposerSurface.tsx:14), which composites to alpha 18 over the page. Verified on fb41c89b. |
| Composer contents: placeholder, model chip, mic, send | CREDITED (run 17) | At 980, 1100 and 1440 every piece is within 1px of the reference. Placeholder ink is 269px against 269px with the same left edge (x331 at 1100, x325 at 980, x496 at 1440), 1px lower. Paperclip is identical (x326..339 at 1100, x320..333 at 980, x496..509 at 1440). Model mark, name, Unavailable pill, mic and send run x782..797, 805..880, 888..952, 978..987, 1015..1025 against the reference x783..798, 806..881, 888..951, 977..988, 1016..1025; the same 1px relationship holds at the other two widths. The pill is 16px tall in both and uses T3's rule for when it appears. Residual: those 1px offsets and a slightly darker model mark than T3's. |
| Window controls: min, max, close | CREDITED (run 17, openbox) | Three 24px circles at 37px pitch, ink (1000,14)-(1089,37) against the reference (1000,14)-(1089,37). The connected workspace turns system decorations off (`_MOTIF_WM_HINTS` = flags 2, decorations 0) and hands the empty header strip to a drag region. Verified under openbox 3.6.1 on the capture display: dragging the strip moved the window (319,187) -> (429,253); double click maximised to the full screen (1920x1200 at 0,0) and a second double click restored 1100x780 at the original position; the minimise control put the window in IconicState and it returned to NormalState when remapped; close ends the process with status 0. The frame under the WM is pixel-identical to the same build without one. These are requests to a window manager, so the result is WM-mediated and was measured on openbox, not mangowm. |

Reading of the unit: four of the eleven are missing features rather than
mis-measurements (top cluster, search, footer, window controls), and the
breadcrumb sits in the wrong column. That is a scope question as much as a
parity one, and it is recorded here rather than decided.

### Settings copy divergences kept on purpose (run 48)

T3 has no thread-settings surface anywhere in `apps/web/src`, so the editor
dialog this build opens from a thread has no upstream row to copy: its heading
("Thread settings"), its commit button ("Save settings"), its running guard
("Wait for the run to finish before saving settings.") and its "Writable
workspace" checkbox are ours. The dialog is load-bearing (it is how a thread's
title, model, provider and workspace mode are changed), so it stays and its
labels stay English rather than inventing locale keys for our own prose. They
are counted by `literal_sweep.py` on purpose: the sweep should keep showing
them until a T3 surface exists to copy.

The Labs guest-sharing paragraph keeps one line of our own ("T3 sends guests
through T3 Connect. This build serves the guest page from this host directly.")
because T3's own sentence ends by telling the reader to sign in to T3 Connect,
which this build cannot do. The first sentence is T3's, minus that clause.

The Connect page is a structural divergence, not a copy one: this build shows
one host's transport command, a reachability check and live-update settings,
where T3 lists linked environments ("Loading linked environments…", "No linked
environments", "Reachable", "Not answering right now.") and links them by
pairing code. Its labels ("Transport", "One per line, so an argument can hold a
space.", "Check reachability", "Link state", "Reachability", "Live updates" and
the two "Not linked." sentences) are therefore ours and stay English until the
page is rebuilt to T3's shape. They stay in the sweep count for that reason.

### Named gap: linked environments (peer links)

T3's Connect page lists linked environments and links them by pairing code.
This build cannot: `peerLinks.list` and `peerLinks.names` in `src/ws.rs`
return a hardcoded empty list, `peerLinks.link` returns "Peer linking is not
available on this server", and `peerLinks.unlink` answers `removed: false`.
Nothing stores a link record, so a T3-shaped list would be permanently empty
and its Link button inert. The page therefore keeps the transport form that
does real work (command, reachability check, link state) and this surface is
counted as a gap until the server grows peer-link storage and pairing.

### The rest of the sweep: why it stays English (run 48)

`literal_sweep.py` reports 34 strings after the settings pass. They are not
unfinished translation work; each falls in one of these groups:

- Rows this build has and T3 does not, which the page cannot operate without:
  the thread-settings dialog's labels, the Connect transport form, the
  provider status lines ("Starting the provider's own sign-in…", "Checking the
  account…", "Loading providers… (connect to the server first)", "Remove
  account", "OpenAI API key"), the scheduled-task rows ("Show runs", "This
  task has not run yet."), "By provider" and the Diagnostics rows ("Sampled",
  "Descendant processes", "Server CPU", "Server memory", "Host CPU", "Host
  memory"), and "No diagnostics yet.".
- Our own second sentence where T3's own wording would be false here: the Labs
  guest note and "This provider lists no models; enter an identifier.".
- Data and proper nouns: "Gravel" on About, provider and model ids.
- One line kept on purpose in both places: the editor dialog's running guard.

No key is invented for any of them. A key is added only when upstream has one,
which is why the sweep is the right shape: it shrinks when a row disappears or
T3 grows a key, not when we write our own.

### Linked environments: where this stands (run 48)

Working, and checked against two live servers: a link is created by pairing
(one code, one link), stored with the credential the peer issues, listed with
a live reachability probe, removable, and it carries real data - the peer's
thread list and a thread's history both come back over the link.

The read-only pane exists (`ui_linked_thread_window`). Opened from a row in the
linked environment's thread list, it is headed with the thread's own title and
falls back to "Thread on <label>" (key `39727ba5f67a4a40`), says "Reading from
<label>…" (`969a58ef2619f301`) while the history is in flight, uses
`96049c45cbd5f0e5` for a failed load, and draws an empty timeline for a thread
with no turns the way T3 does. The header is never the machine's label and the
pane carries no subtitle of ours.

The pane draws a turn the way the thread's own timeline does: the user's words
plain, the agent's as markdown, with no author line. The raw `user`/`assistant`
word it used to print was ours, not a row T3 has.

A linked environment's threads are rows in the sidebar's own list, drawn like
any other row: title, the cloud mark and the environment's label underneath, the
same 40 px row with the same hover fill, and clicking one opens the pane. That
is T3's shape - `Sidebar.tsx` builds one list from `connectedEnvironmentIds`
(`useEnvironmentsWithScope`) and `SidebarThreadRow` carries an
`environmentLabel` on a row whose thread is not local - rather than a section of
its own. The sidebar now asks for the links itself on first draw, so the rows do
not depend on the settings page having been opened.

The thread rows that used to sit on the Connect page are deleted:
`LinkedEnvironmentsSettings` never lists a peer's threads, and the sidebar is
the surface that does. The Connect page keeps what T3 keeps there - the link
card with its status, reachability and Forget, and the pairing form.

A linked environment's thread is read the way T3 reads it. Upstream serves it
from the owner at `/api/links/thread/stream`, `/api/links/thread/history` and
`/api/links/thread/item` (`packages/contracts/src/peerLink.ts`,
`PEER_LINK_THREAD_ROUTE_*`), signed in with the link's own session. This host now
serves `/api/links/thread/history` for a peer-link credential and answers with
the same body its own client gets (`snapshotSequence`, `items`, `messages`,
`nextCursor`, `hasMoreHistory`), sharing one implementation with the owner's
route; an absent cursor starts at the newest window, because a linked reader has
no cursor of its own to start from. The desktop reader calls that route now
instead of the peer's owner route.

`/api/links/thread/item` answers too, with the `{ item }` body the owner's own
client gets from `orchestration.getTurnItem`. Both routes take T3's parameter
names (`thread`, and `item` on the item route), and the history route refuses a
read without a cursor exactly as T3's does; this build's reader sends the top of
its message-id space as that cursor, since T3 hands a client an opaque cursor
from the stream snapshot and this build does not serve the stream yet.

`/api/links/thread/stream` answers too: an event stream that opens with the
thread's snapshot and repeats it as the thread changes, kept alive every 15 s,
and refuses a thread this credential cannot read before the stream opens.

Checked live between two hosts on this machine: history answers 200 with the
link's credential and returns the peer's two turns, item answers 200 for one of
them, stream carries the snapshot, and the app's pane draws the turns.

The stream's snapshot now carries what T3's snapshot variant carries:
`kind`, `snapshotSequence`, `projection`, `historyCursor`, `hasMoreHistory` and
`latestLocalTurnOrdinal` (`OrchestrationV2ThreadStreamItem` in
`packages/contracts/src/orchestrationV2.ts`). This host emits the whole thread
in one snapshot, so nothing older is held back and the cursor is the oldest
message - checked live: the stream reports `historyCursor` 1 with
`hasMoreHistory` false, and paging history from that cursor returns nothing
older, which is the honest answer for a two-message thread.

The stream opens the way T3's opens: the snapshot, then `synchronized`, which is
what tells a reader the snapshot is complete and the stream is live
(`ThreadStream.test.ts` expects `[snapshot, { kind: "synchronized" }]`). Checked
live: the first two events are `snapshot` with `historyCursor` 1, then
`synchronized`.

A change on the stream now arrives the way T3 sends it: the pair of
`message.updated` and `turn-item.updated` domain events for each message
(`{kind: "event", sequence, event: {id, threadId, occurredAt, type, payload}}`),
whose payloads are the conversation message and the same turn item the owner's
own client reads, rather than a repeated snapshot. The message carries T3's
three roles only: this build's status, tool and error rows go out as `system`,
because their turn item is already a notification. Checked live, and the check is worth reading
plainly: the stream was opened and three prompts were sent to that thread. The
provider on that host is codex and it is not logged in there, so no provider turn
ran and nothing was billed - each prompt produced a user message and codex's own
"not logged in" notifications, which is why the events came out as `user` and
`system`. The stream opened with `snapshot` then `synchronized`, then
message/turn-item pairs at sequence 1-6. Those fixture rows were removed
afterwards, so the thread is back to its two turns.

Divergences left in this family, all recorded rather than hidden: text-delta
items are not emitted, because this host writes whole messages rather than
provider token streams; the `withRecordIdTable` compact forms (`idTable`,
`compactIds`, `compactTurnItems`, `dedupeBodies`) are not implemented; and this
build's reader still sends the top of its message-id space as the history cursor
instead of taking the cursor from the stream. After those: the handoff routes that answer "Unknown linked environment", and
`peerLinks.pairClient`.

This host now advertises what it can back: `peerLinks` and `linkThreadStream`
in `/.well-known/t3/environment` (checked live on both local servers), while
`linkClientPairing`, `linkPairingForLink` and `linkFence` stay absent, because
this host does not yet authenticate a link session the way upstream does or
fence work a link starts.

The linking side reads the same descriptor when it makes a link, so the record
carries the peer's capabilities beside its credential: checked live by linking
two hosts here, the record came back with the peer's 40 capabilities, including
`peerLinks` and `linkThreadStream` and correctly without `linkClientPairing`.
Nothing consults them yet - that is what `pairClient` will do - and a link made
before this keeps whatever it had until it is made again, since the reachability
probe does not refresh them.

Both directions of that handshake now answer. This host's
`/api/peer-link/client-pairing` takes two callers: a linked environment spending
a pairing code (as before), and a client of a linked environment asking with the
session that link issued it, which is minted a one-time credential - refused
unless that session is full access, as upstream refuses. `peerLinks.pairClient`
and `pairLink` read the link's access and the peer's stored capabilities, ask the
peer with upstream's bodies (`{ scopes, clientLabel }` and `{ scopes: [],
clientLabel, link: { access } }`), and answer upstream's typed results: a
credential, or `unsupported` with `link_access`, `version`, `refused` or
`unreachable`.

Verified live: a link session asking for a client pairing gets a `wbp_`
credential with an expiry, a read-only session is refused 403, and a link records
its access beside the peer's capabilities. Not yet exercised: the caller path
from the app, because no control reaches it yet - the two methods are wired and
compile but nothing in the UI calls them.

The control is deliberately not drawn yet, and it waits on one dependency:
native remote-thread navigation. T3's button exists to open the linked thread on
that machine once the client is paired; this build cannot open a thread on another
host, so the button would either do nothing visible or claim something untrue. It
lands when that navigation does, and not before.

`peerLinks.subscribeThread` follows a linked thread now instead of refusing: it
opens the peer's `/api/links/thread/stream` and forwards the peer's own frames to
the calling client, so a linked thread can stay live. Checked over the socket with
a change made on the peer mid-subscription: the frames came through as
`snapshot`, `synchronized`, then `message.updated` and `turn-item.updated` for the
change, and the fixture rows were removed afterwards.

The desktop pane reads the host's own `/api/links/thread/events` now - a route
that stands in for the peer's stream under this host's auth, so the app follows a
linked thread through the path it already uses for its own
(`GET /api/v1/threads/{id}/events`). The pane opens with the peer's snapshot and
then draws each `message.updated` as it arrives, replacing a turn it already has
rather than repeating it. Checked with a line sent to the peer's thread while the
pane was open: the pane drew it, and the not-logged-in status lines that came with
it, without being reopened, and the fixture rows were removed afterwards.

That needed one dependency change, worth knowing: `reqwest` gained its `stream`
feature so a response body can be read incrementally. The gate builds `--offline`,
so the new crates (`futures-io`, `wasm-streams`) were fetched once into the local
registry; an offline build on a machine without them would fail until they are
fetched there too.

Handing a thread to another machine answers in upstream's shape now, honestly:
`threadHandoff.options` lists one destination per link with the reason it cannot
take the thread, using upstream's own words for a link that is not answering or
is read-only. A reachable full-access link carries this build's own reason -
"Moving a thread to another machine is not built here yet." - because that is
true, and a destination offered without it would promise something this host
cannot do. Checked with a real `threadHandoff.options` call over the socket: one
option came back for the linked machine with that reason. `threadHandoff.start`
still refuses, and it is a named gap rather than a stub to fill in: upstream's
handoff is about 3,700 lines across git packing (`HandoffGit.ts`), the
`t3_thread_import` MCP tool and the import side (`HandoffImport.ts`), none of
which exists here. A start that half-moves a thread would be worse than the
refusal, so it waits on that whole surface.

What `start` does upstream, read from `ThreadHandoff.start`
(`apps/server/src/peer/handoff/ThreadHandoff.ts:993`), so the gap has a spec
rather than a size: it refuses an archived thread, a thread whose `linkOrigin` is
fenced (moving on over a broader link would shed the limit it arrived with), and
a thread already `pending`, `departing` or `departed`. It resolves the project on
the *other* machine (`remoteProject`, kept on the record so a restart lands in the
same one), mints a `handoffId` from a UUID, and then: if a turn is running it
records `pending` with `acceptedAt` and settles when that turn ends; otherwise it
records `departing` and calls `depart` - pack the thread's worktree into a git
bundle (`HandoffGit`), upload it to the peer as a pending attachment, have the
peer's `t3_thread_import` apply it in a new worktree of that project, and only
then write `departed`. `cancel` declines a request, cancels a move waiting on its
turn, or clears a failed one, limited by `handoffId` so a stale dismiss cannot end
a newer move. `adopt` makes a thread that arrived fenced an ordinary thread of
this environment.

This build now refuses in one voice: `handoff_refusal` is shared by
`threadHandoff.options` and `threadHandoff.start`, so a client asking to move a
thread to a linked machine gets that link's own reason - "Moving a thread to
another machine is not built here yet." for a reachable full-access link - and an
environment that really is unknown gets upstream's "That environment is not
linked.", where start previously claimed every environment was unknown. The test
at `tests/http.rs` (the unlinked case) was updated to the new sentence.

What `pairClient` needed, read from upstream rather than guessed
(`apps/server/src/peer/PeerClientPairing.ts`): it is not a stub to fill in
alone. The linking side refuses unless the link's access is `full-access`,
resolves the peer, then requires the peer to advertise `linkClientPairing`
(and `linkPairingForLink` for `pairLink`) in its capabilities before asking;
it answers typed `unsupported` reasons - `link_access`, `unreachable` - instead
of an error. The request bodies are `{ scopes, clientLabel }` for `pairClient`
and `{ scopes: [], clientLabel, link: { access } }` for `pairLink`. This build
advertises no peer capabilities at all, so the honest unit is that handshake
first; until then both methods keep answering "Unknown linked environment" and
the Connect page cannot ask a peer for anything.
