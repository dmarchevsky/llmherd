# web-dashboard Specification

## Purpose

The operator's dashboard at `/ui`: how it is gated, what it edits live (settings, backends, model policy), what the Usage page totals, how the Overview shows a conversation, and how the Logs window and Activity history behave across restarts.

## Where it lives

`src/web.rs` serves the page and its JSON under `/ui` and `/ui/api/*`; `src/web/overview.rs` builds the Overview payload and `src/web/` holds the single-page app (`index.html`, `app.js`, `app.css`, `demo.js` for `?demo`). The queue level a mark shows is decided in `src/dispatcher.rs` and pinned through the operator endpoint in `src/web.rs`.

## Requirements

### Requirement: The dashboard is off until a credential exists

The web UI SHALL be disabled unless a password or `password_hash` is configured (file or `LLMHERD_UI_PASSWORD`); sign-in at `/ui/login` sets an in-memory session cookie, HTTP basic with the same credentials is accepted by scripts under `/ui/api/*`, and more than 10 failed sign-ins within 10 minutes SHALL answer `429` until the window passes. A `password_hash` wins over any plaintext password.

#### Scenario: Anonymous API is refused, login page answers

- **WHEN** a dashboard password is configured and an anonymous client hits `/ui/api/*` and then `/ui/login`
- **THEN** the API answers `401` and the login page answers `200`

#### Scenario: Password brute force slows down

- **WHEN** more than ten sign-in attempts fail within ten minutes
- **THEN** further attempts get `429` until the window passes

### Requirement: Settings page edits appconf.yaml live

The Settings page SHALL rewrite `appconf.yaml` on save (previous version kept as `.bak`, undo restores it), show each value's source with command-line/env values locked and a default-removal action, keep startup-only settings visibly restart-pending, and changing the admin password SHALL store an argon2id hash that wins over plaintext and signs other sessions out.

#### Scenario: Live keys take effect without restart

- **WHEN** metrics token, aliases or timeout limits are changed in Settings
- **THEN** they apply immediately while restart-only settings report pending

### Requirement: Backends page edits the backend list

The Backends page SHALL add backends by probing them first, disable a backend so new requests stop at once (running ones finish), remove as disable-plus-drop-at-restart, carry names and the per-backend log-capture switch into the saved file, and render read-only when backends came from `--backend-urls`.

#### Scenario: Disable stops new work

- **WHEN** a backend is disabled from the page
- **THEN** no new request is routed to it while in-flight requests complete

### Requirement: Model filtering rules serve or hide

Model policy SHALL be case-insensitive glob rules (per-all or per-backend) where hide rules always win, an allow mode honors only allow rules while rules of the other kind are kept across mode switches, a hidden model is left out of the merged listings and a request naming it gets an immediate `404 model not found`, and exact-name toggles from the model list add or remove single rules.

#### Scenario: Hidden model cannot be reached by alias spelling

- **WHEN** `llama3:latest` is hidden and a request asks for `llama3`
- **THEN** routing-matched visibility applies and the request is refused

### Requirement: The Logs window is time-bounded and journaled

The Logs list SHALL return the whole requested time window (no row-count limit), answer unmodified windows with `etag`/`304`, keep live rows over a journal that restores history after a restart (journalled rows only offer logs their files can still open), and keep log sequence numbers stable across in-memory eviction.

#### Scenario: Restart does not blank the panel

- **WHEN** the proxy restarts and the Logs page opens
- **THEN** retained journal history is listed and restorable rows still open their conversations

### Requirement: The Usage page totals tokens by grouping, filters and period

The dashboard SHALL have a Usage page that totals tokens for a chosen period — rolling last 24 h, current week (from Monday 00:00), current calendar month, all-time, or a custom date range — grouping rows by client, client + key label, model, backend or day, with client, model and backend filters that combine with the grouping. The page SHALL call the queue identity `client`, the word the rest of the dashboard uses; the endpoint keeps its `user` and `userkey` grouping names.

#### Scenario: Combined query sums what it shows

- **WHEN** the operator groups by model, filters one backend, and picks a custom date range
- **THEN** a summary line (in, of which cached, out, total, requests), a bar chart of the grouped entities and a matching table show the per-model totals for that backend and range, and the table's rows sum to the summary

#### Scenario: Quiet period shows zeros

- **WHEN** nothing was served in the selected week
- **THEN** the page renders a zeroed summary and empty tables, not an error

#### Scenario: The page names the identity client

- **WHEN** the operator opens the Usage page
- **THEN** its grouping control, its filter selects, its filter chips and its table header say client, and no control on the page says user

### Requirement: Dashboard shows the all-time token total

The dashboard top bar SHALL show the all-time token total as one figure, refreshed with the normal dashboard poll, and it SHALL equal the "All time" summary on the Usage page.

#### Scenario: The total answers from any page

- **WHEN** any dashboard page is open
- **THEN** the top bar shows the all-time token figure, and it matches the Usage page's "All time" period

### Requirement: The Usage page splits a grouping by day

The Usage page SHALL offer a day split for the client, client + label, model and backend groupings. `GET /ui/api/usage` SHALL answer a `by=day` query with one row per entity per local calendar day and a separate list of per-day totals. The page SHALL show the period in one chart — one bar per entity per day, the five largest entities plus a `rest` bar — and one table whose figures sum to the summary, drawing at most its newest 31 days. An unknown `by` value SHALL answer `400`.

#### Scenario: Tokens per client per day

- **WHEN** the operator groups by client and turns the day split on
- **THEN** one chart shows a group of bars per day — one bar per client, the five largest of the period plus a `rest` bar — and the table lists one row per client per day (client, day, in, cached, out, total, requests)

#### Scenario: A long range draws the newest days

- **WHEN** the split is on for a period longer than 31 days
- **THEN** the chart draws its newest 31 days and its title names that window, while the table still lists every day of the period

#### Scenario: A split under a filter

- **WHEN** the operator filters one model and turns the day split on
- **THEN** the chart and the table hold that model's per-day figures only, and they still sum to the summary

#### Scenario: The day grouping offers no split

- **WHEN** the grouping is day
- **THEN** the page shows no day-split control, because a day split of day adds nothing

#### Scenario: A phone draws the split as rows

- **WHEN** the page is narrower than its phone breakpoint with the split on
- **THEN** the chart draws one row per day with its bars horizontal and that day's total beside the row, holding the same figures as the desktop columns

#### Scenario: The split survives a reload

- **WHEN** the operator turns the split on, reloads the page, and returns to Usage
- **THEN** the grouping and the split come back as they were left

### Requirement: A day split keeps its answer bounded

The day split SHALL return at most 500 entity-day rows, biggest first, and the table SHALL say in one line when rows were left out. The summary and the per-day totals SHALL count every token in the period whatever the returned row list holds.

#### Scenario: A long split range lists the biggest pairs

- **WHEN** a period holds more than 500 entity-day rows
- **THEN** the table lists the 500 largest and one line says the rest is left out of the list only

#### Scenario: A bounded list still sums on the chart

- **WHEN** the returned row list is truncated
- **THEN** the per-day totals add up to the summary total

### Requirement: The Overview marks a conversation's priority beside its name

The Overview SHALL show a conversation's priority mark before its name — after the client swatch in a Requests lane label, and immediately before the session name in a Now conversation header — so a long name clips on the right instead of pushing the mark out of the column. A mark that is a control keeps its click action where it moves. A request that belongs to no session carries no mark.

#### Scenario: A long name keeps its mark

- **WHEN** a lane's client or session name is too long for the label column
- **THEN** the mark still shows at the left of the name and the name is the thing clipped at the right edge

#### Scenario: The header mark still cycles

- **WHEN** the operator clicks the mark in a conversation header
- **THEN** the level advances normal -> high -> top -> low as before, and the mark shown is the new level

#### Scenario: A session-less request carries nothing

- **WHEN** a row on the Overview belongs to no session
- **THEN** its name shows no priority mark

### Requirement: Priority levels read without colour

Each priority level SHALL carry its own shape as well as its own colour: `low` a chevron pointing down, `normal` a flat bar, `high` one chevron pointing up, `top` two stacked chevrons. The mark SHALL be drawn rather than taken from a font, so no viewer's font is required, and it SHALL keep at least 3:1 against the panel it stands on in both themes. The Filters list SHALL show a level the same shape the Overview shows for it.

#### Scenario: Four levels, four shapes

- **WHEN** the Overview shows conversations at all four levels side by side
- **THEN** each level's mark is a different shape, and the level is told without reading its colour

#### Scenario: The default level is visible

- **WHEN** a session has no priority yet and the page is open in either theme
- **THEN** its mark is drawn in the muted token and stays legible against the panel, in the lane and in the header alike

#### Scenario: The filter list agrees with the board

- **WHEN** the operator opens Filters and looks at the priority list
- **THEN** each level there carries the same shape the Overview draws for it

### Requirement: Shared components render as Primer Product UI

The dashboard's shared components — buttons, form controls, panels, tables, status labels, counters, toasts and dialogs — SHALL render with Primer Product UI styles. The neutral surface, text and border colours and the light and dark themes SHALL come from Primer colour tokens, with the dark theme following the system automatically. App-specific hues that carry queue meaning (stage colours, client identity swatches, priority colours) are exempt and keep their own tokens beside the Primer ones.

#### Scenario: The dark theme follows the system

- **WHEN** the operating system switches between light and dark
- **THEN** the dashboard follows without a reload or a stored choice

#### Scenario: The look is self-hosted

- **WHEN** the dashboard is opened with no internet access
- **THEN** it renders complete — no component or style is fetched from outside the proxy

#### Scenario: Priority still reads without colour

- **WHEN** a priority mark is shown
- **THEN** it carries its icon and word, not colour alone

### Requirement: Interface icons are Octicons

Every interface icon — navigation, buttons, disclosure and fold controls, status dots, error marks and priority stars — SHALL be an inline Octicon SVG, not a text glyph. Icons SHALL come from the vendored icon set at 16 px and take the current text colour.

#### Scenario: No glyph fallback boxes

- **WHEN** the dashboard renders on a system with a sparse icon font
- **THEN** every icon still draws, because each one is inline SVG

#### Scenario: Control icons match their label

- **WHEN** a button shows an icon and text (Filters, Reload config, fold and unfold)
- **THEN** the icon is the Octicon for that action and sits inline with the text

### Requirement: The brand mark is the llmherd illustration

The favicon, the home-screen icon and the sidebar brand SHALL show the llmherd illustration (the sheep-and-corgi mark from `docs/llmherd.png`) with its background removed, shipped inside the binary like every other asset. (added mid-stage)

#### Scenario: The tab and the sidebar show the herd

- **WHEN** the dashboard is opened in a browser
- **THEN** the tab icon and the sidebar brand draw the illustration, not a text glyph

### Requirement: Primer and Octicons ship with the binary

The compiled Primer stylesheet with its colour tokens, and the Octicon path data for the icons in use, SHALL be vendored in the repository at a pinned upstream version and served by the proxy itself as static assets. A committed script SHALL regenerate them from the pinned packages.

#### Scenario: A fresh checkout renders without a build

- **WHEN** the proxy is built from a fresh clone with no npm install
- **THEN** the dashboard renders with Primer styles and Octicons from the checked-in files

#### Scenario: The vendored versions are recorded

- **WHEN** someone asks which Primer and Octicons versions ship
- **THEN** the regen script names the pinned package versions
