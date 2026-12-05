---
name: Repomon desktop
description: The incumbent visual system for operating coding agents and reading their output.
colors:
  background: "var(--background)"
  foreground: "var(--foreground)"
  surface: "var(--surface)"
  raised: "var(--raised)"
  line: "var(--line)"
  muted: "var(--muted)"
  signal: "var(--signal)"
  attention: "var(--attention)"
  fault: "var(--fault)"
typography:
  body:
    fontFamily: "var(--font-sans)"
    fontSize: "13px"
    lineHeight: 1.45
  title:
    fontFamily: "var(--font-sans)"
    fontSize: "12px"
    fontWeight: 600
  transcript:
    fontFamily: "var(--font-sans)"
    fontSize: "13px"
    lineHeight: 1.7
  metadata:
    fontFamily: "var(--font-mono)"
    fontSize: "10px"
    lineHeight: 1.5
  caption:
    fontFamily: "var(--font-sans)"
    fontSize: "11px"
    lineHeight: 1.5
components:
  button-primary:
    backgroundColor: "{colors.signal}"
    textColor: "{colors.background}"
  button-secondary:
    backgroundColor: "{colors.surface}"
    textColor: "{colors.foreground}"
  reply-field:
    backgroundColor: "{colors.surface}"
    textColor: "{colors.foreground}"
  view-toggle:
    backgroundColor: "{colors.raised}"
  status-chip:
    textColor: "{colors.signal}"
  settings-card:
    textColor: "{colors.foreground}"
  settings-field:
    backgroundColor: "{colors.surface}"
    textColor: "{colors.foreground}"
---

# Design System: Repomon desktop

## Overview

**Creative North Star: "Order carries attention"**

Repomon keeps agent work in a dense, quiet desktop workspace. Home and Settings prioritize operating the fleet; Conversation gives assistant prose a continuous reading track, contains human turns on the right, and collects work behind one disclosure per turn. Wide panes earn repository context while reading widths stay bounded. The incumbent chrome, repo-leading strips, and transcript ledger remain authoritative.

Authority: [PRODUCT.md](PRODUCT.md), [index.css](src/index.css), the built HomeScreen, ConversationPane, ConversationContext, TerminalPane, SettingsModal, [conversation.css](src/components/conversation.css), and controls. The approved reference paths are recorded in PRODUCT.md. This is a record of the incumbent system, not a replacement visual direction.

**Key Characteristics:**

- Semantic theme colors and existing SVG controls.
- Compact operational rows with explicit state words.
- Assistant-led prose, grouped work, and a unified attachment composer.
- Useful wide context with compact pane fallbacks.

## Colors

The frontmatter references the live CSS properties so every existing theme and operator customization remains authoritative. Resolve their actual HSL values from index.css; do not freeze light-theme values into new components. index.css ships six themes (light, dark, midnight, nord, dracula, sepia) over the same nine semantic tokens, plus tokens with a single owner each: `--brand-ink` and `--brand-swatch` for the mark, `--chart-1` to `--chart-6` for usage charts, `--pane-accent-1` to `--pane-accent-8` for multitasking stripes, and the sixteen `--ansi-*` terminal colors. The required visual checks cover light and dark; a token change must still pass `qa/contrast.mjs` in all six.

Primary: `signal` marks active work, enabled actions, and keyboard focus. `attention` marks a pending decision; `fault` identifies failed actions and errors. These are semantic roles, not interchangeable decoration.

Neutral: `background` grounds the workspace, `surface` holds controls and pane chrome, `raised` distinguishes inset or hovered areas, `line` separates rows, `foreground` carries content, and `muted` carries secondary metadata. Existing pane accents and terminal ANSI colors remain owned by their source tokens.

**Muted text is never dimmed further.** `--muted` clears 4.5:1 on every ground with no headroom, so an alpha variant such as `text-muted/70` fails on some ground in some theme (3.07:1 measured on the sidebar's old branch line). Secondary text uses `text-muted` at full strength, placeholders included. `qa/contrast.mjs` counts the alpha-dimmed uses that remain in older components and fails if one returns to a component on its cleared list. Tinted state badges mix their tint into `--surface`, not into whatever is behind them, so the word keeps its contrast on a selected row.

**The Zero Urgency Rule.** When a synced fleet has lanes and none needs attention, show the quiet summary and retain the recessed separator. Do not manufacture an urgent row.

## Typography

Use the existing `--font-sans` system stack for interface text and transcript prose, and `--font-mono` for branches, timestamps, model metadata, tool output, and terminal content. No display scale is introduced.

The steps are 10px (metadata, state badges), 11px (caption, toolbar and strip text), 12px (titles, controls, Settings headings), 13px (body and transcript) and 14px (accepted Home headlines). Older components still carry sizes between the steps (9, 9.5, 10.5 and one 15px); they are debt to retire toward the nearest step, not steps to reuse.

Controls speak in one voice: sentence-case sans. The small Select and the Panes button used uppercase mono beside sentence-case neighbours; they now match them. Uppercase mono is kept for `.section-label` (field labels and rail headers), state badges and the connection pill. Inside Settings, a section title uses `.settings-heading` (12px semibold, foreground), one step above the `.section-label` field labels beneath it. Button labels are sentence case ("Create lane", "Spawn agent").

Pane titles and controls are compact; repository names use semibold text, accepted home headlines use the slightly larger body treatment, and branch fallbacks use muted mono. Transcript prose has more line spacing than operational chrome. The ledger gutter stacks time above a short speaker label; message model metadata is available in the speaker tooltip. The latest observed model appears in the composer. Its button opens the agent's native model controls in the same mounted terminal, with Back to chat returning to the preserved draft and transcript.

A muted sans caption step (11px) sits between metadata and body for compact secondary chrome that is not mono: the Latest output pill, the pagination boundary labels, the composer's observed agent/model name, and attachment chip filenames. These predate the conversation layout rework and stay as-is rather than moving to the body or metadata step, since either would change their established, still-correct visual weight.

**The Identity Rule.** Home leads with the repository, then the accepted headline or branch fallback. Repeated repository/title pairs retain the lane identifier.

## Layout

Home fills its available pane. At a pane width of (960px), its recent-lane area becomes two compact columns; at (1200px) a context rail (320px) for repositories, changed lanes, and pull requests joins them. The two columns arrive first because a pane that wide would otherwise leave most of each row empty. The attention area stays above the lane grid. Each wide lane strip stacks repository above headline or branch, retaining explicit state and age; its padding is (12px 24px). Below (960px), lanes use a single column, and below (1200px) pull requests stay inline. Ordinary single-column strips use vertical padding (10px), with extra room for an inline blocking question. The existing viewport adjustment at (1100px) narrows repository and state columns. Home's sections (Needs you, Recent lanes, Pull requests) open with the context rail's heading voice: sentence case, 12px semibold, a mono count.

An attention row whose prompt offers one to three choices shows them as buttons on the question line, the first as the primary action, with the 1 to 3 keys answering a focused row. A free-text question, or a longer list, offers Open instead. The first line of the dialog body (the command or file being approved) sits beside the question so the decision can be made without opening the lane. Choices too long to seat beside the question take a line of their own below a pane width of (1280px). After an answer the row leaves on `--motion-snap`, the section header says what was answered, and focus moves to the next answerable row.

Before the first fleet snapshot Home shows skeleton strips and a disabled task field, never zero counts. An unreachable daemon and an empty fleet each get the shared empty block: a 32px icon tile, a 13px semibold title, one 12px sentence, an exact error in 10px mono when there is one, and at most two actions.

Conversation keeps the existing app tabs and pane header. Terminal/Chat is the primary segmented control; transcript detail remains subordinate. Assistant prose and the composer share a centered body track capped at (760px). Both sides reserve a metadata gutter (68px) and gap (16px), inside outer padding (24px), for an overall maximum of (976px). Agent/time sits in the left gutter; user/time sits in the right gutter. Human bubbles align to the body track's right edge and remain capped at (90%) of its width. Tool disclosures use that same body track.

At a Conversation pane width of (1200px), the existing context rail (320px) shows environment, changes, files, agents, and pull requests. Below that threshold, compact repository context sits above the composer. At pane widths up to (800px), outer padding becomes (16px), gutters (44px), and gaps (12px). At widths up to (480px), those become (8px), (32px), and (8px), while metadata retains its (10px) size. These are container queries for split panes. Pending inputs sit above the composer in compact, right-aligned bubbles, with a scrollable queue capped at (160px); their labels remain outside the body track.

A conversation with nothing in it centres the shared empty block. The Latest output pill shows only when the transcript overflows its viewport; a transcript that fits has nothing to jump to. After a decision is answered in Chat, one line says what was answered and what is left: another agent waiting in the same lane first, then the next lane that needs the operator, otherwise that nothing else does. It stays for 8 seconds and takes focus only when the answered option had it.

The app grid has four rows: the title bar (35px), the degraded-daemon strip (its own height, zero when there is nothing to report), the workspace, and the connection rail. The viewport breakpoints are 480, 800, 1100, 1280 and 1600px wide and 720px tall; `index.css.test.ts` holds that set fixed, so anything narrower in scope uses a container query (Home, Chat, and the strip's own `connection-strip` container).

The footer remains outside the scrollable ledger. Its context or pending-decision strip and unified composer align to the shared body width cap (760px). An Open live terminal action leads to the mounted emulator; Chat chrome contains no raw terminal tail. Settings retains its centered modal, independently scrolling body, sticky section tabs, and persistent footer. It is (56rem) wide so the nine tabs and the search field share one row, and (70rem) on the Usage tab for the ledger table. Short windows constrain modal height rather than hiding actions. The existing multi-pane layout and app tabs are preserved.

**The Context Width Rule.** Spend wide pane space on compact lane columns and repository context while retaining a bounded transcript and composer.

## Elevation & Depth

Home strips and transcript rows use tonal surfaces and fine rules. Existing settings cards, menus, and modal shells retain their established depth; this is not an app-wide ban on shadows. Menu and modal shadows use `--shadow`; their exact recipes and focus treatments live in the sidecar, with a third recipe for toasts. A few older surfaces still use Tailwind's stock `shadow-lg` and `shadow-2xl`; move them to a sidecar recipe when touched.

## Motion

index.css names the whole vocabulary: `--motion-tap` (110ms) for hover and press feedback, `--motion-snap` (310ms) and `--motion-play` (640ms) for springs, each with its `--ease-*` curve. Every transition names a pair from that set; no bare millisecond literals. Surfaces that appear on their own enter with `surface-in-down` (the strip, from the edge it hangs off) or `surface-in-up` (toasts and dialogs), both on `--motion-snap`. Leaving is immediate. Reduced-motion preferences collapse animation and transition duration through the existing global rule.

## Shapes

Keep the flat strip and ledger geometry. Reuse small rounded controls, larger rounded settings cards and modal shells, and the existing pill switch. Assistant prose stays on the plain ledger ground. Human turns use a small rounded raised containment; malformed output and disclosed work use inset surface panels. These retain the compact geometry rather than inheriting settings-card silhouettes. Borders use `--line`; focus and semantic state can change the boundary color.

## Components

- **Buttons and fields:** retain the existing primary signal action, bordered surface action, and quiet icon action. Hover clarifies the surface or foreground; keyboard focus uses the signal boundary. Disabled actions remain visibly disabled. Settings fields keep their labels and compact dimensions.
- **View and detail controls:** Terminal/Chat is a full pill (`.view-toggle`) whose selection is two spring-driven blobs merged by an SVG filter (`#repomon-liquid`, defined once in index.html), with `aria-pressed` on each option. A pane that is mounted but hidden drops the filtered layer: left in, it rasterised over the visible pane's switch. Transcript detail uses the existing frameless Select, with a muted trigger, keyboard selection, and a portaled listbox that escapes terminal stacking contexts. Unsupported agent defaults remain disabled with the visible Terminal only explanation. Changing representation preserves the mounted session.
- **Home strips:** the whole row is a keyboard-focusable action. Use existing state icons with explicit words, truncate long secondary identity without losing the repository, and retain the inline attention question and recessed separator. Keyboard navigation follows the visible lane-grid arrangement.
- **Transcript ledger and turn work:** prose and raw fallback share the body track. A user message or turn-start boundary begins a work group; tool calls and selected status notices share one expandable work row. Summary and Normal keep work collapsed by default; Verbose opens it. A closed work row still names failed tools and selected limit notices. Disclosed tools retain raw results or the existing diff renderer. Partial transcript output has the visible Writing state; fallback entries do not. Live pane output starts collapsed under Terminal excerpt with a line count, and malformed entries start collapsed under Unformatted entry. Expanding either reveals the preserved monospace content in a scrollable panel capped at (160px), independent of the transcript detail setting.
- **Turn notice selection:** absent an explicit per-agent override, Summary shows no notices, Normal selects rate and usage limits, and Verbose selects all five notice kinds: turn started, turn finished, turn cost, rate limit, and usage limit. Settings displays Follow detail level until a custom list is chosen. That list, stored under `agent_status_rows` through Config/config.set, overrides notice selection at every detail level; it does not change disclosure defaults. Notices appear inside work details, and daemon cost text appears there once without a second amount synthesized from metadata. The daemon's periodic token-count bookkeeping status (`turn_usage`, "Usage recorded") is not one of the five notice kinds and is never selectable or shown at any detail level; it is bookkeeping, not conversation, and cost already surfaces through turn cost. A turn whose only work items are bookkeeping rows discloses nothing at all, not an empty work row.
- **Shared attachments and previews:** composer and transcript reuse one typed filename chip with an existing file/image icon and visible extension or File label. Full attachment paths appear only in tooltips, including on numbered image references. Transcript image previews load actual local files through the native allow-preview command and asset protocol; they sit above message text, align right for human turns, and preserve aspect ratio within (240px × 160px). Inline [Image #N] markers connect prose to previews. Missing, unreadable, or still-loading images retain a filename/type chip; non-images use that chip directly. Only valid standalone attachment-delivery lines receive this treatment; fenced examples and malformed lines remain text.
- **Unified attachment composer:** the text field rests at (40px) and grows or shrinks with its content up to (160px), returning to its compact height after a successful send. Below the field, plus and removable typed file chips form the leading group; the observed model control and send form the trailing group. Removable chips occupy (28px) in height, wrap beside plus, and truncate long filenames. Focus changes the whole composer boundary to signal. The keyboard hint sits below the surface and appears only while focus is within the composer; attachment-saving feedback also makes that line visible. Enter sends and Shift+Enter adds a line. The native picker supplies existing file paths; pasted attachment bytes are saved in application data before their paths are added to the prompt. Failed sends preserve draft and attachments. Attachment errors remain visible. Model selection opens the agent's native controls. Slash commands open that same mounted terminal without creating a pending chat message. Its own keyboard, search, and multi-step menus remain available; Back to chat preserves the draft and history. OpenCode uses its native /models command. No model catalog is hard-coded in the chat.
- **Pending decision:** an attention-colored top rule introduces the question and any command/body alongside wrapping choices. This replaces the ordinary context/terminal action strip. The composer remains visible with Answer the prompt first until the decision is answered.
- **Empty states:** panels use `controls/EmptyState`: a quiet 32px icon tile, a 12px semibold title, one 11px sentence, and at most a couple of actions. A cell that a split or an odd grid leaves over uses the same shape with Spawn agent and Open shell. Home and the Chat zero state use the full-pane form of the same idea (`.empty-block`), one type step larger because it has the whole pane to itself.
- **Fleet sidebar rows:** two lines. The first carries the name and the state badge. The second carries the branch, tail-truncated, when it differs from the name; when the name already is the branch it names the agent and how recently the lane moved instead of repeating it. Any active filter drops repository groups with no match, and the empty result offers Clear filter. The lane menu opens on right-click and on Shift+F10 or the menu key. New lane is always visible in a repository header.
- **Top bar and pane toolbar:** the nine destinations stay in chord order (mod+1 to mod+9), so position doubles as the shortcut. The open one carries a filled pill at a constant weight; one hairline sets Settings apart. Each agent tab carries its own state dot, with the state word as tooltip and for assistive tech.
- **Toasts:** bottom left, inside the fleet column, so they cover neither the pane toolbar nor the composer's send button. A plain title, the message, the raw text in mono when it differs, a close button; they leave after eight seconds unless hovered or focused.
- **Settings and icons:** keep the existing modal, horizontal section tabs, cards, Select, Switch, and ColorField. Every toggle carries a one-line description of what it does or costs, tied to the switch with `aria-describedby`. A search field beside the tabs finds a setting by its label across all tabs and jumps to it. SVG paths come from the incumbent icon library and inherit current color; controls supply accessible names. Reuse these components rather than restyling each instance.

## Degraded states

The daemon can be starting, slow, unreachable or stopped, and a busy machine makes all four ordinary. The rule is that the app says so in one place and never presents an old or missing answer as the truth.

- **One report.** A strip between the title bar and the workspace is the only place a degraded daemon is announced. It is a row of the layout, never an overlay: it takes its own height and covers nothing. It states what is happening, how old the fleet on screen is ("Showing the fleet as of 14:32"), and that agents keep running in tmux. A second line appears only when a failure carries a message, a hint, and the Show log and Copy diagnostics actions. It is a polite status; only a stopped daemon is an alert and uses fault color. On recovery it says "Reconnected." for two seconds and leaves.
- **When it shows.** `retrying` and `stopped` at once (the native supervisor reaches them only after several failed probes). `starting` and `connecting` after five continuous seconds. A live connection whose fleet loads have failed twice in a row is "slow"; before the first snapshot one failure is enough.
- **Stale is marked.** While the strip is up, `.mission-grid` carries `data-connection="stale"`: status dots lose their fill and halo, state badges go neutral with a dashed edge, and the fleet header reads "7 lanes · as of 14:32". A single row the daemon stopped reporting (`data-stale`, held by `stores/fleetRetention.ts`) gets the same treatment. State words stay, at full muted contrast.
- **No false empty states.** Before the first successful snapshot nobody knows whether there are repositories. The sidebar shows placeholder rows, then "Can't reach the daemon yet" with the log and System health. It never shows "No repositories yet" or counts of zero.
- **Your place is kept.** A lane, agent or shell that one snapshot omits is held. If the lane in view is finally dropped, the selection goes Home with one line saying which lane stopped being reported. It never moves to another lane.
- **The rail agrees with the screen.** The connection rail is one line: the phase (Connected, Connecting, Starting daemon, Reconnecting, Daemon stopped) and, only when the daemon reported them, counts, uptime and versions.
- **Failures are not toasts.** A failed fleet load feeds the strip. Toasts are for an action the operator took that did not work.

## Do's and Don'ts

### Do:

- Do reuse the existing CSS custom properties, control components, and SVG icon library.
- Do keep state words visible alongside color and preserve focus, selected, and disabled states.
- Do retain the existing app tabs and mounted Terminal/Chat session when changing views.
- Do check light and dark themes at 1040x680, 1440x900, and 2000x1000.
- Do say what a degraded daemon is doing in the strip, mark old state as old, and keep the operator where they were.

### Don't:

- Don't introduce a new palette, font system, decorative assets, emoji, or glyph icons.
- Don't dim `--muted` with alpha, show an empty state before the first sync, cover controls with a status overlay, or move the selection to a lane the operator did not choose.
- Don't depend on a rich headline, model label, timestamp, or valid Markdown for readable identity and content.
- Don't replace useful wide-pane context with longer prose or a full-width reply action.
- Don't give routine turn notices separate transcript rows or duplicate the daemon's cost text.
- Don't invent model choices; open the current agent's native model controls.
- Don't present a terminal excerpt as assistant prose or label fallback output Writing.
- Don't expose full attachment paths as message content or replace a failed preview with an empty image frame.
