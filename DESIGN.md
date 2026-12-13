# dbunk design

The single design reference for the native app (`apps/native`). It starts from
the [native redesign mock](https://github.com/imran-vz/dbunk/blob/40f5b86ad687c078e0832e5228411601216f81b8/plans/mocks/native-redesign/index.html) (Plan 031)
and covers every surface: the workspace shell, documents, tools, and full-window
pages such as credential setup, the connection form and managed servers.

The older Tauri/React design documents were removed; they remain in git
history at `40f5b86` under `designs/`.

Code is the source of truth for values: tokens live in
[`apps/native/src/style.rs`](apps/native/src/style.rs) and shared components in
[`apps/native/src/ui.rs`](apps/native/src/ui.rs). Views take colours, sizes and
motion from there, never from literals.

## 1. Direction

A compact instrument panel. Graphite surfaces, 12 pt sans for chrome, data in
monospace, and **one loud signal**: the environment colour that frames the
window. Everything else stays quiet so that signal is never missed.

- Density first: chrome exists to be ignored; vertical space belongs to data.
- One object per job. One list row, one exclusive-choice control, one primary
  button, one environment tag, one table, one property list, one empty state.
  A view never builds a parallel primitive; if one is missing it is added to
  `ui.rs`.
- Hierarchy comes from size, weight and three text steps (`text`, `dim`,
  `faint`), with `faint` reserved for disabled text, placeholders and
  decorative glyphs.
- One theme everywhere. A page that is not part of the workspace (setup,
  unlock, connection editor, managed servers) uses the same surfaces, type,
  controls and motion as the workspace.
- Predictable: nothing changes shape on its own; widths do not jump when a
  row is hovered or a tab gains focus; motion only confirms what the user
  just did.

## 2. Tokens

All tokens live in [`style.rs`](apps/native/src/style.rs). Views never use
raw `px(n)` for spacing, height or radius; a layout-specific width (a 420 pt
column) may stay as a named constant in its file.

### Colour

| Token | Hex | Use |
| --- | --- | --- |
| `bg` | `#0c0d0f` | Window, documents, input wells, text on solid fills (`on_accent`) |
| `panel` | `#111316` | Sidebar, tab bar, status bar, cards, popovers, dialogs |
| `raised` | `#171a1e` | Secondary buttons, selected segment, unfocused selection, tooltips |
| `hover` | `#1d2126` | Hover fill |
| `pressed` | `#0f1114` | Control held down |
| `select` | `#22324a` | Selected row in the focused pane, selected tab |
| `line` | `#24282e` | Borders and dividers |
| `line_soft` | `#1b1e22` | Inner dividers, table and grid rules |
| `text` | `#cdd2d9` | Primary text |
| `dim` | `#949ca6` | Every informative secondary text: labels, metadata, counts, column types, footers, hints |
| `faint` | `#6e7682` | Disabled text, placeholders, decorative glyphs only |
| `accent` | `#6aa6ff` | Solid primary button, focus ring, selected cell, checked boxes |
| `ok` / `warn` / `bad` | `#3fb950` / `#d29922` / `#f85149` | Status |

Contrast (enforced by `style.rs` tests): `text` ≥ 7:1 and `dim` ≥ 4.5:1 on
`bg`, `panel`, `raised` and `select`; `faint` about 4:1 on `panel`, so
nothing a reader needs is `faint`.

Derived: `focus_ring` (accent at 60 %), `accent_hover` (`#82b4ff`, solid
primary on hover), `on_accent` (`bg`, text on solid accent or `bad`),
`primary_fill`/`primary_line`/`primary_text` (accent at 15 % / 45 %, the
toolbar primary tint and key chips), `bad_fill`/`bad_line`/`bad_text` for
errors and destructive menu rows, `ok_fill` for success notes, `warn_fill`
(warn at 11 %) for confirmations and policy notes, `row_hover` for grid and
table rows.

Data colours in grids: numbers `#b7c6da` and booleans `#c9bddd` (low
saturation, close to `text`, so identifiers lead the eye), `NULL` faint
italic, empty strings a faint `''`.

Staged grid edits:

| Token | Value | Use |
| --- | --- | --- |
| `edited_fill` | `warn` at 14 % (`#d2992224`) | Edited cells (with `warn` text) and every cell of an inserted row |
| `deleted_fill` | `bad` at 10 % (`#f851491a`) | Rows staged for deletion, with faint strikethrough text |

A change excluded from review shows the same tint at half alpha. The change
named by the last apply failure gets a 1 pt `bad_line` row outline.

Object kinds in sidebar trees (`style::kind_icon`); containers (databases,
schemas, groups) stay `dim`:

| Token | Hex | Use |
| --- | --- | --- |
| `kind_table` | `#6aa6ff` (`accent`) | Tables |
| `kind_view` | `#b392f0` | Views |
| `kind_materialized` | `#d2a8ff` | Materialized views |
| `kind_type` | `#79c0ff` | Types, domains, dictionaries, foreign tables, triggers |
| `kind_routine` | `#56d4dd` | Functions, procedures, aggregates |

Engines show their logo (`style::engine_logo`, 14 pt) or a colour badge
(`style::engine_badge`): PG `#6c9bd2`, MY `#e6a23c`, CH `#f4d03f`, RD
`#e5534b`, SQ `#8bb8a8`. `ui::engine_mark` picks the right one.

### Environment signal

| Environment | Colour | Tag (`env_short`) | Name (`env_name`) |
| --- | --- | --- | --- |
| Development | `#3fb950` | DEV | Development |
| Test / local | `#8a929c` | TEST | Test |
| Staging | `#d29922` | STAGE | Staging |
| Production | `#f85149` | PROD | Production |

The product's signature, kept on purpose:

- A 2 pt window frame and the 2 pt bar on the active tab in the current
  connection's colour.
- A ~4 % wash (`style::env_wash`) on **chrome only**: sidebar, tab bar and
  status bar. Documents, grids, editors and dialogs stay neutral `bg` and
  `panel`, so data colours never shift with the environment.
- `ui::env_tag(env)`: filled in the environment colour, `R_SM`, 10 pt
  semibold uppercase short name in dark text. Used in the status bar, dialog
  headers, sidebar group headers (as `env_dot` + full name) and palette rows.
  Everywhere else the full name is written out ("Production", "Staging").
- Production adds a strip under the tab bar: the sentence in `text`, its
  icon in `bad`.

With no connection the signal is neutral `faint`. `style::env_label` keeps
the old short names (Dev, Stage) only for existing element ids and AX names.

### Type

| Token | pt | Role |
| --- | --- | --- |
| `FONT` | 12 | Body, labels, buttons, tree rows, menus (`text_sm`) |
| `FONT_SMALL` | 11 | Metadata, captions, footers, table headers |
| `FONT_DATA` | 12 mono | Grid cells, SQL, results |
| `FONT_HEADING` | 13 semibold | Section headings in pages and tool documents, dialog titles, empty-state titles |
| `FONT_TITLE` | 17 semibold | Page titles |

`REM` is set so `text_sm()` is 12 pt; `text_xs()` is about 10.3 pt, so set
small text with `text_size(px(FONT_SMALL))`. Icons are 12 pt (`ICON`), empty
state icons 24 pt (`ICON_LARGE`).

Section headings are **sentence case**, never uppercase, no letter spacing.
Full-window pages may put a soft rule under a section heading (`ui::section`);
tool documents use `ui::heading` without a rule. A heading's count is `dim`.

**Monospace rule.** `MONO` (`.ZedMono`) only for cell values, SQL,
identifiers shown as data (table and column names inside data rows), hosts
and ports, and durations or counts inside data rows. Never for button
labels, chips and badges, status sentences, toolbars, footers, the status
bar, the engine name or menu text. Wrap data inside sans chrome with
`ui::mono(text)`.

### Spacing

| Token | pt |
| --- | --- |
| `S1` | 2 |
| `S2` | 4 |
| `S3` | 6 |
| `S4` | 8 |
| `S5` | 12 |
| `S6` | 16 |
| `S7` | 24 |

Toolbars and footers are inset `S4` (`INSET_BAR`); tool and page content is
inset `S6` (`INSET_CONTENT`). A tool form is one column of at most 720 pt
(`TOOL_COLUMN`); paired source/target fields are two equal columns.

### Heights

| Token | pt | Use |
| --- | --- | --- |
| `ROW` | 24 | Sidebar connections, tree, menus, palette, lists, console |
| `GRID_ROW` | 22 | Data grids, result grids, structure and data tables, property rows |
| `CONTROL` | 24 | Every toolbar button, chip, select, segment group and toolbar field (`TOOL` is its old name) |
| `FIELD` | 28 | Form fields and page and dialog buttons |
| `TOOLBAR` | 34 | Document toolbars and tool headers |
| `FOOTER` | 26 | Document footers |
| `STATUS` | 26 | Status bar |
| `BAR` | 38 | Title row and tab bar |
| `SIDEBAR` | 248 | Default sidebar width |

### Radii

| Token | pt | Use |
| --- | --- | --- |
| `R_SM` | 4 | Rows, tool buttons, chips, badges, checkboxes, tags |
| `R_MD` | 6 | Fields, page buttons, cards, banners, segment groups on pages |
| `R_LG` | 10 | Popovers, menus, palette, dialogs |

## 3. Layout

```
┌ sidebar (248) ──────┬ tab bar (38): tabs · ⌄ · + · Tools ─────────┐
│ ●●● ▢ Billing ▾     │ [production strip]                           │
│ 🔍 Search   + ⏷     │                                              │
│ ● Development       │ document: toolbar (34)                        │
│  PG billing-dev  db │           content                            │
│ Objects             │           footer (26)                         │
│  tree               │ [error strip]                                 │
├─────────────────────┴ status bar (26) ───────────────────────────────┤
```

- **Sidebar**: traffic lights, sidebar toggle and the project switcher as a
  borderless title ("Billing ▾", `FONT` semibold, ellipsized) on row 1. The
  switcher leads with the project's mark (dbunk's "d", the project initial
  on a palette colour, or a picture scaled to a 64 px PNG, chosen from
  "Project icon…" in the projects menu) with the current environment's dot;
  search, new connection (`+`) and the environment filter (a popover of
  check items) on row 2; connections grouped by environment (`env_dot` + full
  name), sized to their content up to ~40 % of the sidebar; the object tree
  follows directly.
- **Tab bar**: one row of tabs, 88–180 pt wide, label ellipsized, each with
  its tool's own icon. The active tab keeps its close button in the row; on
  the others it floats over the end of the label on hover, so a compressed
  tab spends its width on the title and widths never change on hover. The
  active tab scrolls into view on
  activation and resize; when tabs overflow, a `⌄` button lists them all.
  New query (`+`) and the Tools menu sit at the right.
- **Status bar**: `env_tag`, connection name, host in `dim`, console toggle.
  Collapses to a 4 pt environment-coloured line (`⌘J`).
- **Pages** (forms, setup, managed servers) cover the window under a 38 pt
  draggable titlebar strip. Content is one centred column (380 pt unlock,
  420 pt small dialogs, 560 pt credential setup, 640–680 pt editors) with a
  header (title, subtitle, and the close button right-aligned to the column
  on dismissable pages), sections and a footer of actions. Short pages
  centre vertically a little above the optical middle. Long editors
  (connection, bastions) start at the top and keep their message and
  actions in a sticky 52 pt band aligned to the column. Overlays block
  pointer input to the workspace below.

## 4. Components

Shared components live in [`ui.rs`](apps/native/src/ui.rs),
[`ui/tool.rs`](apps/native/src/ui/tool.rs) (re-exported as `ui::*`),
[`ui/popover.rs`](apps/native/src/ui/popover.rs) and
[`ui/dialog.rs`](apps/native/src/ui/dialog.rs). They only style; callers own
focus handles, tab order, listeners and AX actions. A component that sets
`.hover(...)` (list rows, table rows, buttons) cannot take a second hover
style.

### States, the same everywhere

- **Hover**: `hover` fill (rows, flat buttons) or a brighter face (solid
  buttons).
- **Pressed**: `ui::press`, the face darkens with a 1 pt inset shadow; solid
  buttons only sink.
- **Focus**: a 2 pt `accent` ring at 60 %, shown only for keyboard focus
  (`.focus_visible`); a pointer click never leaves a ring behind. Never a
  border-colour change, so a focused secondary never looks primary.
  `ui::ring()` is a hollow inset ring and is the default: it suits
  transparent controls (ghost buttons, rows, cards, tabs), whose face a
  drop shadow would flood. `ui::ring_outer()` draws outside the edge and is
  only for opaque solid faces (primary, danger, secondary buttons).
- **Selected row**: `select` in the focused pane, `raised` in an unfocused
  pane (`ui::list_row_fill`).
- **Disabled**: `faint` text, 50 % opacity on filled controls, not
  focusable, AX disabled. A bar does not lead with disabled actions; an
  action that belongs to a later step appears at that step or in the `⋯`
  overflow.

### Rows and lists

- **`list_row(id, selected, focused)`**: the one list row for connections,
  the navigator tree, palette results, catalog sub-nav, menus-like lists and
  history. `ROW` high, inset `S2` from both sides of its list, `S3` padding,
  `R_SM`. The highlight always spans the full row: the row stretches in a
  full-width flex-column parent. `row_label` (flex, ellipsized), `row_meta`
  (right-aligned `dim` metadata at a fixed inset) and `row_actions(width,
  shown)` (a fixed-width trailing slot that appears on hover or selection
  without shifting other content). Connection rows keep only the status dot
  at the end: a selected row shows its actions in the row, and on other rows
  they float over the end of the detail on hover (on the `hover` fill), so
  idle rows have no empty slot.
- **`data_table(id, label, columns, rows)`**: sessions, locks, history and
  compare/transfer jobs. `data_table_header` (`GRID_ROW`, `FONT_SMALL`
  semibold `dim`, sentence case), `data_table_row` / `data_table_text_row`
  (`GRID_ROW`, `line_soft` separators, list-row hover and selection) and
  `data_cell`. Columns are `TableColumn::fixed(label, width)` or
  `TableColumn::flex(label)` (the ellipsized last column), optionally
  `.end()` (right-aligned) and `.mono()`; `fit_track` sizes a fixed column
  from its header and a bounded sample of values.
- **Truncation order**: identifiers are cut last. A structure table gives
  each column a shrink weight (`SHRINK_HOLD` for names and short facts,
  `SHRINK_EARLY` for types, `SHRINK_FIRST` for defaults and fill columns),
  so a default expression ellipsizes before a column name does. A grid
  header shows the type hint only when at least five characters of it fit
  beside the full name (`type_hint_fits`); otherwise the tooltip carries the
  type. A menu row's hint gives way before its label.
- **`property_list(pairs)`** / **`property_row(label, value)`**: a 120 pt
  `dim` label column and a `text` value, `GRID_ROW` rows. Admin details, the
  structure Details panel, job details. Raw OIDs and timestamps go behind a
  "Diagnostics" disclosure.

### Documents and tools

- **`toolbar` / `toolbar_strip`**: the `TOOLBAR` document bar, inset `S4`.
  `toolbar_strip` never wraps; secondary actions live in its `⋯` menu.
- **`tool_header(title, context, actions)`**: a tool document's header.
  Title `FONT` semibold; context from `tool_context(engine, name, env)`
  (engine logo, connection display name, `env_tag`; never an id); at most
  four actions right-aligned, the rest in a `⋯` menu.
- **`heading(title)`**: `FONT_HEADING` semibold sentence-case group heading
  in a tool document. **`section_label`** is the inline `FONT` semibold
  heading in a toolbar or card (`Columns 8`).
- **`empty_state(icon, title, body, action)`**: centred 24 pt `faint` icon,
  `FONT_HEADING` title, one `dim` line and one button. First run: "No
  connections yet" + primary "New connection". Tools with nothing loaded
  name their next step ("Load map").
- **Object lists** (the Objects catalog): a `data_table` with a kind icon
  in the Name cell, unquoted names, and schema, kind and comment as their
  own `dim` columns. The exact quoted identity sits in the selection panel,
  not in every row. Actions on the selected row stay in the toolbar with
  icons; drafts and tools that are not row actions go in one "Actions"
  menu (create, change, tools, then destructive rows after a divider). A
  session control (Connect, Cancel) shows only while it applies, and with
  nothing loaded Connect is the `empty_state` action.
- **Rows in a `uniform_list`** are wrapped in a full-width flex column
  (`div().w_full().flex().flex_col().child(row)`); otherwise the row and
  its highlight shrink to the content.
- **Tool forms** (Table copy, CSV transfer): `tool_header`, then a
  scrolling body of `heading` groups with `labelled` fields under each. A
  search or filter well shows its purpose as placeholder text. Actions that
  need a selection or a running job appear with their list, not as a
  disabled row in the header.
- **`info_hint(id, text)`**: an info icon whose tooltip and AX label carry a
  caveat, instead of a paragraph above the work.
- **`status_line`**: the `FOOTER` document footer, sans `FONT_SMALL` `dim`.
  Counts left ("100 of ~2,400 rows"), timing right ("18 ms"); nothing is
  said twice between toolbar, footer and status bar.
- **`error_strip` / `error_banner`**: warning icon, red wash, `R_MD`, AX
  alert, shakes once per error.
- **Messages** have a tone: error (banner, shakes), success (`ok`, check
  icon), info (`dim`, info icon). Live region polite.

### Buttons and controls

- **`tool_button`**: `CONTROL` flat toolbar button, label `dim`, `text` on
  hover. Repeated actions prefer **`icon_button`** (`CONTROL` square; its
  label is the AX name and tooltip). A trigger that opens a menu is an
  **`icon_menu_button`**: it stays pressed while open and drops its tooltip
  then, so the tip never covers the menu. `tool_button(primary = true)` is legacy;
  a toolbar's primary action is **`tool_button_accent`** (accent tint,
  optional shortcut), at most one per bar.
- **`button(variant)`**: `FIELD` page and dialog button, `R_MD`, `S5`
  padding.
  - Primary: solid `accent`, dark `on_accent` text, no border. At most one
    per view (Save, Unlock, Continue, Apply 2 changes).
  - Secondary: `raised`, `line` border, 1 pt drop shadow.
  - Ghost: no fill until hovered; Cancel, Back, quiet links.
  - Danger: solid `bad`, dark text; the confirming action of a destructive
    flow only.
- **Exclusive choice** is always a **`segment_group`** of **`segment`**s
  (`CONTROL`, bordered container, selected segment `raised` + `text`). On
  full-window pages the same group is `FIELD` high (`forms::render::chip`
  inside `chip_row`); environment segments carry their colour dot. No
  free-floating rows of pressed buttons. Many options, or a value that
  needs its current state shown in a toolbar, use a select.
- **On/off options** are `check_box` rows (12 pt box, checked = solid
  `accent` with a dark check), never "Name: true/false" buttons and never
  pressed chips. `tri_check_box(CheckState)` adds the mixed state for
  select-all headers.
- **`choice_card`**: icon tile, title, optional quiet `badge`
  ("Recommended"), body. For decisions that need explanation (credential
  storage).
- **Fields**: `labelled(label, input_well(error, focused), note)`. Label
  above in `FONT` `dim`; a visible `FIELD` well on `bg` with an `S4` inset
  and a 1 pt `accent` edge while focused; hint in `dim` or error in
  `bad_text` underneath, and the border turns `bad_line`. A file chooser is
  an `icon_button` inside the well. `input_frame(error)` is the
  focus-unaware form; `field()` is the `CONTROL` well for toolbars.
- **Select** (`popover::select_trigger`): `CONTROL` field-styled button
  showing the current value and a chevron; `accent` border while open; AX
  button with expanded state and value. Its list is a popover menu.
- **`badge`**: sans `FONT_SMALL` `dim` tag with a line border (`Table`,
  `read-only`). **`key_chip`**: the one key style (PK, FK, unique,
  identity), `primary_fill` with `accent` semibold. **`count_badge`**: a
  pill beside Filter, Sort or Columns.
- **Tooltip**: raised panel, `R_MD`, line border, `FONT`; shows after
  450 ms. Every icon-only button has one, including its shortcut.

### Popovers, menus and dialogs

- **Popovers** (`ui::popover`; palette, menus, selects): `panel`, `R_LG`,
  line border, large shadow, `S2` vertical padding. They paint in a
  deferred layer anchored under their trigger (`probe` records its bounds),
  stay 8 pt inside the window and close on a click outside, which still
  goes through.
- **Menu rows** (`item`, `check_item`, `danger_item`): `ROW` 24 pt, inset
  `S2` so the highlight is an `R_SM` pill, at least 180 pt wide. A menu has
  an icon on every row or on none (`icons_consistent`). Trailing hints
  (shortcuts) are sans `dim`. Groups are separated by `divider`, optionally
  titled by a sentence-case `heading`. Destructive rows ("Delete…") use
  `danger_item` (`bad_text`) in their own group at the bottom. Keyboard:
  up/down wrap, home/end, enter or space activate, escape closes
  (`MenuNav`).
- **Dialogs** (`ui::dialog`): in-document modals over an occluding 45 %
  black backdrop that dims the whole window except the environment frame.
  Panel as popovers, AX modal dialog, at most 80 % of the window height;
  40 pt header (`FONT_HEADING` title, `env_tag` trailing), scrolling body
  inset `S6`, 48 pt footer with `FIELD` buttons right-aligned. Cancel keeps
  the default focus and looks secondary. Write reviews open with
  `env_notice`: a 2 pt bar in the environment colour beside the policy
  text, with the `warn_fill` wash when typed confirmation is required.
- **Typed confirm** (`ui::confirm::TypedConfirm`): a labelled field, "Type
  confirm to apply". Apply unlocks only on the exact lower-case word
  (surrounding whitespace ignored); Enter submits once it matches. Created
  empty for every review and never reused.

## 4a. Copy

- **Sentence case** everywhere: headings, buttons, menu items, labels
  ("Safe mode", not "Safe Mode").
- **Buttons are verb + object**, short: "Cancel query", "End session",
  "Export results", "Apply 2 changes".
- **No internals in resting UI.** No UUIDs, OIDs, byte limits, retention
  rules or internal invariants. Put them in a Details panel, a
  "Diagnostics" disclosure or an `info_hint`.
- **Timestamps** read as local `19:01:58` (today) or `Nov 21, 19:01`, with
  the full value in a tooltip. Capture times read "Updated 19:01".
- **Loaded, not retained.** "Export results"; "Export loaded rows" only
  when the result is partial. Show returned versus loaded counts only when
  they differ.
- **Booleans are checkboxes**, not "Name: true".
- **Pluralise**: "1 record", "2 records".
- **Names over ids**: a connection is its display name with its engine and
  environment, never its id.
- **One idea per sentence**, in `dim` under the control it qualifies, not in
  a paragraph above the work.
- **Accessible labels do not change** when visible copy does: scripts
  (`tools/ui-council/scenarios.json`, `tools/measure`) address controls by
  their AX names. Where the visible text must differ, set the AX label
  separately.

## 5. Motion

Minimal and fast. Motion confirms an action or draws attention to an error;
it never decorates. No sliding pages, no scaling, no overshoot. GPUI skips all
of it when macOS "Reduce motion" is on.

| What | How | Token |
| --- | --- | --- |
| Press | Face darkens to `pressed` with a 1 pt inset shadow while held (solid buttons only sink); layout never moves | `ui::press` |
| Page / document / popover entrance | Opacity 0→1 and a 4 px rise, ease-out, once per page id | `APPEAR_MS` 160, `APPEAR_RISE` 4 |
| Error | Three damped horizontal swings of at most 3 px, replayed for each new or repeated error | `SHAKE_MS` 320, `SHAKE_PX` 3 |
| Tooltip | Opacity only | `TOOLTIP_MS` 120 |
| Sidebar hide/show | Width follows a critically damped spring (no bounce); content is clipped, not reflowed; the tab bar inset springs in step | `SIDEBAR_SPRING` (420, 41, 1), ~0.3 s |

Rules: animate opacity, small offsets and widths only. Key entrance animations
by the page or document id so switching replays them; key shakes by an error
sequence so a repeated identical error still moves.

## 6. Feedback and validation

- Every click gives immediate feedback (press depth), then a result: a closed
  page, a success note, or an error that shakes.
- Forms validate inline. Errors appear after the first Save or Test and then
  follow typing live. The summary names the single problem, or "Fix the N
  highlighted fields". The backend still validates everything.
- Busy pages show "Working…" in the footer and make fields read-only.
- A blocked action always says why, in the error strip, instead of silently
  doing nothing.

## 7. Credential storage

Same three modes as before the native migration:

1. **Encrypted SQLite** (recommended, default): passwords encrypted with an app
   password entered once per session. Setting it needs the password twice and
   an acknowledgement that it cannot be recovered.
2. **OS keychain**: macOS keychain, no app password.
3. **Unencrypted SQLite**: plain text; needs an acknowledgement.

Only Encrypted SQLite takes a password; the backend refuses a password sent
with another mode. Setup, unlock and recovery are full-window gates that
cannot be dismissed until storage is ready. Unlock offers "Forgot password?",
which leads to a red confirmation before credential storage is reset.

## 8. Keyboard and accessibility

- Every control is reachable by Tab, shows the focus ring on keyboard focus
  (`ui::ring`, or `ui::ring_outer` on a solid face) and has an AX role and
  label; toggles report their state.
- Escape dismisses a dismissable page; gates ignore it.
- Shortcuts: `⌘K` palette, `⌘O` open table, `⌘P` switch project (Projects
  menu), `⌘⇧C` focus connection search, `⌘T` new query, `⌘W` close tab, `⌘\`
  sidebar, `⌘J` status bar, `⌘,` credentials.
