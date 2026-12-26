# Loom UI

Loom is a calm operations workbench for supervising coding sessions. The UI is
a thin client of the REST API: organization, drafts, issue mutations, and
lifecycle state are server-backed so the CLI observes the same system.

Live updates arrive over one connection. Browsers cap HTTP/1.1 at six
connections per origin and an EventSource holds one for its whole life, so a
view that opens its own stream spends a slot the rest of the page needs — past
the cap a `fetch()` never resolves, with no error and nothing in the
server log. Components subscribe to a named topic through `lib/eventStream.ts`
(`layout`, `logs`, `session:{id}`, `chat:{id}`) and it multiplexes them onto a
single `events.stream`. Subscribe and unsubscribe with the component's
keep-alive lifecycle; use `onOpen` to re-snapshot, since a reconnect can leave
a gap.

## App shell and workbench

The desktop rail has stable destinations for **Sessions**, **Channels**,
**Issues**, **Watch**, **Shell**, and **Settings**. Narrow fleet pages use four
bottom destinations plus **More**, which holds Shell and preferences. An open
session makes that bottom edge contextual instead: **Sessions**, **Chat**, and
**Artifacts** are the three durable destinations, followed by **More**. Agent or
Shells, Code Review, Commits, Details, and Scratch live in the bounded More
sheet. The positions stay stable while the session is open, and every switch
preserves its warm pane.

Sessions is organized as shared **Spaces → Groups → Sessions**. **Later** is a
top-level space ahead of the provenance spaces, keeping deferred work out of
each Inbox while preserving one canonical placement. A session has
one canonical placement and one unqualified task label. A group row shows that
label; cross-group smart views qualify it as `Group / Task`. Attention, All, and
History are views over the same placement rather than separate ownership models.

Successful automation is an ordinary session placed in the Ops space. A failed
or incomplete run without a session appears as a typed **Intervention** in
Attention and Ops. The row shows the last launch error and exposes **Clear**,
which archives the attempt while retaining it in History. There is no separate
Automations destination.
GitHub and Slack triggers land in their respective Inbox spaces. Delegated
sessions inherit their parent's placement.

Search, creator scope, moves, ordering, collapse preferences, and placement
defaults all use the session/layout REST APIs. Creator scope can show everyone,
the signed-in operator, Ops work, their union, or other users. Selecting a row
opens the session without changing its group, and returning to the workbench
restores the current view.

The shell polls a compact summary of active sessions. A separate archived count
feeds the History badge and status bar. The count refreshes after fleet changes
and explicit mutations. Opening History requests a page of up to 50 archived
session summaries. Its sort order and creator filter apply before pagination.

The workbench fetches full goal, launch, policy, and runtime context for the
current desktop mailbox cursor, a row disclosure, or a session page. Cursor
changes are debounced, and row disclosure reuses fetched detail. Explicit search
matches goal text on the server. Search results that include archived sessions
display up to 50 rows at a time.

The status, attention, and creator filters and the sort order of the session
list are per-operator preferences: each change is saved on the user, and the
saved values reapply whenever the list is opened without explicit filter query
params, so the view survives navigating into a session and back or a refresh.
A deep link such as `/?status=error` applies for that visit only — it wins
over the saved selections but does not overwrite them.

## Launch

New Session chooses a repository, task, profile, and optional one-launch
overrides. The resolver previews the concrete agent/model/effort/protocol/mode,
policy provenance, capacity, and validation before creation. Profiles are
templates; each runtime launch receives a concrete resolved snapshot. Later
profile or registry edits cannot silently mutate it, while an explicit handoff
can replace it with a newly resolved snapshot.

The composer also accepts bounded Scratch attachments by browse or drag/drop.
Validation and launch errors stay beside the composer without clearing the
task, overrides, or attachments. A successful launch opens the new session.

## Session detail

On desktop, an ACP session leads with **Conversation**, followed by **Shells**,
**Commits**, **Code Review**, and **Artifacts**. A terminal-backed session leads
with **Agent**, followed by **Conversation**, **Commits**, **Code Review**, and
**Artifacts**. There is no Overview tab. Phones open a plain session on Chat and
replace the top tab strip with the contextual bottom bar. Artifacts stays one
tap away; Agent, Code Review, Commits, and ACP Shells remain available from More
without occupying primary navigation.

A session whose profile names a doc artifact (`doc_artifact`) gets a leading
**Doc** tab on desktop once its agent writes that artifact. The page opens on
Doc when the doc exists as it loads, unless the person already chose a tab; a
doc written during a visit only adds the tab. The tab shows only that artifact,
with its revisions, source editing, and comments; the artifact stays in
**Artifacts** too. See [the session doc](artifacts.md#the-session-doc).

Conversation is the durable operator/agent exchange. Mid-turn composer feedback
stops the current turn and starts as the next turn, so it cannot sit behind work
the model selected concurrently. Unseen queued text can still be retracted into
the composer for editing without rewriting already-dispatched history, or
promoted with **Stop & send**. User feedback and agent updates share one queue
and the same **Stop & send** / **Send now** action. Queued feedback and
ordinary agent updates carry an automatic delivery deadline and show its
countdown; **Cancel auto-send** drops the deadline so the input waits for the
next turn. Debug updates and doc-edit notices wait for the next turn.
Forcing an update preserves its sender and leaves other queued feedback intact.
Permission requests and runtime controls stay in
the conversation that produced them; elapsed quiet time is evidence, not an
automatic “stuck” verdict.

An agent question (`elicitation/create`) renders inline as an **ElicitationCard**
in the same interactive family as the permission card: amber left rule and soft
wash while open, plain-text prompt (URLs are never auto-linked in form mode),
and a form derived from the question's schema — radio groups for short
single-selects, a dropdown past five options, checkboxes for booleans and
multi-selects, typed inputs for strings, numbers, and dates. Client-side
validation mirrors the server's, so a rejected submit keeps every typed value
and marks the offending fields. Out-of-subset fields explain themselves and
leave **Decline** / **Dismiss** as the answer. A settled question collapses to
a one-line receipt naming the chosen options, who answered, and when. While a
question is open the live status reads **Waiting for your answer**, the session
carries the loud `question` attention tag, and automatic input delivery holds
— no steering or auto-interrupt perturbs the turn until the operator answers
or stops it themselves.

Loom loads earlier journal pages until it reaches dialogue or the beginning of
the conversation. ACP tool runs stay collapsed by default and show counts for
actions, previews, and failures. Open a run to see its ordered reasoning and tool
calls. Each failed call shows its error ahead of the command and output when
opened. During a live turn, the status shows the newest tool's command or
target and its state. The tool stays visible after completion until another
call starts or the turn ends. Progress within one turn keeps its order without
repeating the Agent heading.

The composer starts at two lines and grows with the draft. **Settings** groups
agent-owned model, effort, permissions, and other runtime controls. The current
model, full-access permissions, and pending permission changes remain visible
on the toolbar where space permits. Attachments can be added with **Attach** or
by dropping files anywhere on the composer. Drafts, attachments, queueing, and
interruption controls remain available while settings change. The optional
**Context** rail links to images and failed actions in the turn being read,
alongside turns and the plan. On phones, following one of these links closes the
rail and focuses the selected action or thumbnail.

Images and text returned by single-file reads stay visible as labeled thumbnails
beneath their activity run. Scroll the row sideways to see more previews when
space is limited. Select a thumbnail to open its viewer. Images start fitted to
the available width and can be inspected at **Actual size**. Closing the viewer
returns focus to the thumbnail. Previews use tool results preserved in the
journal, so they survive a reload or changes to the original file.
For local image resource links, Loom captures supported raster images up to
10 MiB from the session worktree or the system temporary directory at tool
completion. If capture fails, the tool detail explains why a preview is unavailable.

Inline images in agent-authored Markdown resolve through Loom rather than the
browser: a worktree path — relative or absolute — is served by the session's
image endpoint when — and only when — it names a file inside the session's own
worktree, in a supported raster format by magic bytes, and `artifact:<name>`
reads the artifact store. A source Loom cannot serve (a path outside the
worktree, a file that is already gone) degrades to a card naming the path
instead of the browser's broken-image icon, with a retry for the common case
of an agent writing the image after the message that embeds it. Ephemeral
chat images belong in the session's `.agents/scratch/` directory, which
exists and is gitignored from launch: write `shot.png` there with any tool
and embed it as `![alt](.agents/scratch/shot.png)` — it renders inline,
stays out of code review, and is torn down with the session's worktree. The
sibling `scratch/` directory is the user's slot: the reference files attached
to a session, budgeted, listed with the composer, and readable by the agent.
The two are kept apart by convention — nothing stops a misbehaving agent from
writing in either, but everything loom teaches and serves treats them as
separate.

An in-place model handoff pauses conversation input and shows the server-owned
handoff stage until the incoming provider is ready. The same transition appears
in the session header and fleet, so leaving the open Details popover does not
hide a transfer that is still running.

**Commits** lists the session's branch commits over its merge-base — subject,
short sha, author, and age, with the full message unfolding on request and a
notice when the listing is bounded. Each commit offers **Review this commit**,
which opens the Code Review tab scoped to that commit's own changes.

**Code Review** is the change-set review workspace. A header scope picker
chooses the lens — all changes (the default), unstaged edits, or one specific
commit — with a banner and one-click return whenever a non-default lens is
active, and a Split / Unified toggle remembered as an operator preference. The
delivered overall notes read at the top as a round-by-round history; a file rail
on the left carries each file's counts, generated marker, and pending-comment
badge while scroll-spy highlights the file under the viewport; and the diff
canvas on the right lazy-mounts per file so even enormous diffs open fast.
Every rendered line is syntax-highlighted with intra-line word-diff emphasis,
and hidden context expands on demand above, below, or across any gap —
including loading a truncated file's full diff in one click.

Anchored feedback works the same in both layouts: a per-line `+` control or a
drag across a line range on either side opens a *new* composer each time —
several can sit open at once, each holding its own text — and saving turns the
text into a pending comment under its lines. Thread cards render under their
anchored lines; folded threads collapse into one count marker; the floating
wayfinding pill steps through every unresolved thread, and the submission tray
at the bottom manifests every pending word on the subject from every scope,
carries the single overall-note composer, previews the exact message a submit
would deliver, warns when open composers hold unsaved text a submit would leave
out, and offers discard behind a confirmation that names what is lost.

Comments belong to their content, not their lens: one review envelope per
reviewer and subject, so words drafted against one commit join the same draft
the all-changes view shows, and one submit — from any scope — sends the whole
pending set as the next round. A comment whose lines drifted is marked stale
and can be re-anchored by picking a fresh range; a comment whose lines left the
view persists in a strip under its file or the bottom off-diff section, never
disappearing. The surface stays live over the session's event stream: a
review, reply, resolution, or new commit appears without a manual refresh, a
reconnect or tab return re-snapshots, and a refresh that changed nothing is
invisible — scroll, open threads, and typed composer text all survive.

On an artifact with no review in progress, **Comment** sends a single comment
to the agent at once, as a review of its own (`reviews.send`, which creates,
fills, and submits it in one transaction), and **Start a review** keeps it
pending instead. Once a review is in progress, new comments join it.

Draft text that has not yet been saved stays local to its editor. Navigation or
layout changes that would discard it are stopped with a focused save-or-cancel
choice. Submitted review history is immutable apart from comment resolution and
delivery retry.

The session header keeps current state and frequent destinations visible. On a
phone it reduces to the task label, live state, and at most one current status
line; the single Sessions button owns navigation back to the fleet, while
Details and GitHub association controls move into More. On desktop,
a linked GitHub issue or pull request opens directly from its labelled pill;
reassociation is an adjacent secondary action, and an empty pill remains a
discoverable setup action.

The session's **notes** — a user-owned free-form memo, edited from the
dashboard and not part of the agent's prompt or runtime context — is one
always-visible editable text box: in the Sessions side pane, under TASK, and
in the session page's Details popover, just above the Artifacts links. Edits
autosave, with only an all-blank box clearing the memo.

**Details** is a popover, not a work tab. It owns task and launch metadata,
status history, lifecycle actions, handoff, and auto-archive policy. The
embedded editor is an optional **Advanced → Open editor** escape hatch. The
Details popover becomes a bounded bottom sheet on phones. Split panels open
beside the work area on wide screens; phone review uses one full-width surface
and keeps the session pane warm behind it instead of squeezing two permanent
panes into the viewport.

Archive stops the runtime and removes the worktree while preserving the branch,
conversation, placement, artifacts, and Loom history. Remove deletes the
session, runtime, worktree, Git branch, and Loom history and returns claimed
issues to the backlog.

## Issues and Scratch

Issues is the server-backed repo board. Selection is stable by issue ID across
filtering and pagination. Close, reopen, tag, untag, and delete apply as one
validated bulk action: if any ID or precondition is invalid, none of the
selected issues changes.

Scratch is inbound reference material, kept out of Git. Launch-time staging and
the live composer's Attach control or drop target share the server's file-count,
per-file, total-size, and filename validation. A session shows one attachment
inline on a wide tab row; larger desktop collections use a bounded menu. Phones
place the Scratch view in the session's More sheet, where long collections
expand within the bounded sheet instead of competing with the task label or
work-surface navigation. The composer scopes an upload to the session it
belongs to, so a cached session cannot consume files intended for another.

## Confirmation and feedback

Consequential fleet or lifecycle actions use the shared focus-managed
confirmation dialog, with the exact target, scope, pending state, and retryable
failure visible in the application. Contextual draft/comment actions use an
inline confirmation when a modal interruption would be disproportionate. The
SPA does not delegate confirmation to native browser prompts.

Status, selection, destructive intent, and failures are expressed with text as
well as color. Controls have visible focus and accessible names. Narrow layouts
retain the same routes and actions; work surfaces may replace one another, but
lifecycle, review, and confirmation semantics do not change.

## Keyboard command model

Loom's operator chrome is keyboard-first. Global navigation uses discoverable
`g …` chords, `?` opens the commands available in the current view, and the
status bar shows a short context-sensitive key legend. Sessions behaves like a
mailbox: `j`/`k` move a stable row cursor, `Enter` opens it, `/` focuses search,
`x` or `Space` changes bulk selection, and `o` toggles disclosure.

Inside a session, `b` or `Escape` returns to the preserved Sessions mailbox.
Editable controls, dialogs, menus, and the live terminal own their keystrokes,
so typing `b` or sending terminal Escape never triggers navigation. The bottom
line advertises `b back to sessions` and `?` remains the complete contextual
help. Number keys `1`…`N` jump directly to the visible work surfaces in tab
order (for a terminal session: Agent, Conversation, Commits, Code Review,
Artifacts — with a leading Doc tab when one exists; an ACP session leads with
Conversation and Shells instead of Agent); `[` and `]` move between them.

The application owns one prioritized command registry rather than view-local
window listeners. Kept-alive routes register commands only while active, and
transient surfaces get first refusal. Character commands never capture typing
from form controls, contenteditable regions, dialogs, menus, or xterm. The row
cursor uses stable session identity and roving focus; it is deliberately
separate from checkbox selection.

## Visual system

The default presentation is a dense dark terminal workbench, not a separate
themed component tree. On desktop, Sessions is a mailbox split: the compact
fleet remains on the left while a sticky inspector follows the keyboard cursor
on the right. Narrow layouts omit that inspector and keep the same rows,
disclosure, and routes.

Operator chrome, command hints, mailbox rows, paths, identifiers, timestamps,
and structured data use monospace; human conversation and documents retain
readable prose faces. Near-black planes, ruled rows, cursor gutters, borders,
and spacing establish hierarchy before cards or shadows do. Phosphor green is
reserved for commands, live focus, and healthy state; amber and red retain
attention and blocked meaning.

The bottom status line also follows the active session—the mailbox cursor on
Sessions or the route on session detail—and exposes its linked GitHub PR and
issue. PR review, CI, and conflict signals reuse the same semantic colors as the
full GitHub panel and the same fleet snapshot, without another request.

Terminal density and split-pane structure are attached to the existing
components through shared tokens and a small inspector component. Light mode
overrides the same semantic tokens, so it remains an explicit preference rather
than a second implementation. Loading, empty, error, and disabled states keep
the resolved layout stable.
