# CLAUDE.md

## Project overview

Tauri desktop dashboard for inspecting and navigating CM.com Conversational AI Cloud content exports. Reads two JSON files from a user-selected folder and renders a searchable, filterable UI in a single window.

**Stack:** Tauri v2 (Rust backend + vanilla JS frontend), vanilla JS, no bundler, no framework.

Keep changes simple, scoped, and in line with the current architecture. Avoid unnecessary abstraction or complexity.

Libraries may be used, but must be vendored locally (e.g. `frontend/vendor/`) so the app works fully offline. Never load dependencies from a CDN.

**CM.com Analytics API:** `CM_Analytics_API_SOP.md` (gitignored, local-only) is the single source of truth for the Analytics API — OAuth2 token generation, the interactions endpoint, and its limits. The client lives in `src-tauri/src/analytics_api.rs`; consult the SOP before changing it. See `docs/import.md`.

---

## Where the details live

`CLAUDE.md` is loaded in full at the start of every session, so it holds only
what is true of the whole app: the architecture, the command surface, the
terminology and the conventions. The reasoning behind each **feature** — which
is where the bugs and the load-bearing decisions are — lives in `docs/`, one
file per area.

**Read the matching doc before changing anything it covers.** These are not
background reading: each one records decisions that were arrived at by
measurement or by a bug, and several of them exist because the obvious
implementation was tried first and was wrong.

| Doc | Read it before touching |
| --- | --- |
| `docs/search.md` | content search, conversations search (`build_session_filter_query`, `date_span`), the Context · Metadata tag filters, entity cross-references |
| `docs/insights.md` | the Insights dashboard — the chooser, the two units, the charts, the scope cache, the copy formats |
| `docs/import.md` | the conversation data modal, the Analytics API client, import performance, day coverage, the shared calendar |
| `docs/collections.md` | Collections, the export algorithm, smart filters, the Article/Dialog info modals |
| `docs/chat-rendering.md` | `parseCmOutput`, chat turns, redacted values, per-message metadata |
| `docs/loading-states.md` | spinners, `gateLoading`, `yieldToPaint`, modal resize, entrance motion, waiting for the database to open (`convDbOpen`) |
| `docs/settings-and-updates.md` | the settings backup file, and the portable-exe self-update |
| `docs/ai-export.md` | `export_conversations_for_ai` and its `.jsonl` schema |
| `docs/gap.md` | the GAP analysis view, fixed marks, `save_export_xlsx` and `xlsx.rs` |
| `docs/export-files.md` | what counts as an older export file, and the offer to delete it |
| `docs/tools.md` | the Advanced tools modal, Convert IDs to links (`parseIdRefs`), Check links (`check_urls`) |

A rule that belongs to one feature belongs in that feature's doc. A rule that
would change how you write *any* part of this app belongs here.

---

## File structure

```
src-tauri/
  src/
    lib.rs          — Tauri commands for content data, links, updates, and Conversations DB features
    main.rs         — Entry point, calls lib::run()
    analytics_api.rs — Analytics API client: config storage, OAuth2 token cache,
                       one-request-at-a-time fetch, CSV validation, temp files
    self_update.rs  — Portable-exe self-update: install-kind detection, the
                      rename swap and its rollback, stale-backup cleanup
    xlsx.rs         — Minimal one-sheet .xlsx writer over the `zip` crate
    screen_color.rs — The Insights pipette on macOS (NSColorSampler) and its stuck-overlay rescue
  tauri.conf.json   — App config, window setup, frontendDist: ../frontend, updater pubkey
  Cargo.toml        — Rust dependencies (tauri, serde, reqwest, notify, tauri-plugin-opener, tauri-plugin-dialog, tauri-plugin-updater)
  capabilities/
    default.json    — Capability grants: core:default, opener:default, dialog:default
frontend/
  index.html        — Entire renderer: HTML + embedded <style> + embedded <script>
  search-worker.js  — Worker-side content/entity filtering, sorting, and search matching
  tests/
    extract.js      — pulls named functions out of index.html so tests run the real source
    collections.test.js, export-integrity.test.js,
    conv-search.test.js, update-modal.test.js, content-expr.test.js,
    settings-backup.test.js, metadata-filter.test.js, context-filter.test.js,
    msg-meta-place.test.js, loading-gate.test.js,
    insights.test.js, entity-search.test.js,
    db-migration-progress.test.js, db-open.test.js, search-bubbles.test.js,
    share-content-order.test.js, gap-sort.test.js, gap-fix.test.js, gap-fb.test.js,
    gap-session-cache.test.js, content-refs.test.js, dialog-search.test.js,
    search-match-count.test.js, share-content-nodes.test.js,
    share-content-links.test.js, saved-searches.test.js,
    unreachable-search.test.js, modal-tags.test.js,
    dialog-flow.test.js, expr-group.test.js, entity-condense.test.js,
    link-search.test.js, import-progress.test.js, old-exports.test.js,
    id-links.test.js, cal-presets.test.js, url-check.test.js
                                                     — `npm run test:frontend`
package.json        — scripts: tauri dev / tauri build / test:frontend
docs/               — the per-feature reference; see `Where the details live`
```

Data files (read-only, never committed, placed in a user-selected folder):

- `*ArticlesExport*.json` — matched by pattern `"ArticlesExport"`
- `*DialogsExport*.json` — matched by pattern `"DialogsExport"`
- `*EntitiesExport*.csv` — matched when present for Entities enrichment/search

---

## Tauri security rules

- The renderer has no direct Node or filesystem access — all backend calls go through Tauri commands via `window.__TAURI__.core.invoke()`.
- `withGlobalTauri: true` is set in `tauri.conf.json`, making `window.__TAURI__` available.
- `open_url` only calls `opener::open_url` after validating the URL starts with `https://` or `http://`.
- Never add new Tauri commands without validating input on the Rust side.
- Keep capability grants in `capabilities/default.json` minimal.

---

## Tauri commands (Rust → JS)

| Command               | JS call via `window.backend` | Description |
| --------------------- | -------------------------------- | ----------- |
| `get_data`            | `getData(selectedFolder)`        | Returns content data: articles, dialogs, tDialogs, entities, conversation/context vars, files, sourceFiles, dataSource |
| `open_url`            | `openUrl(url)`                   | Opens a URL with `opener::open_url` (https/http only) |
| `open_preview_window` | `openPreviewWindow(url)`         | Opens a validated URL in an in-app preview window |
| `select_data_folder`  | `selectDataFolder()`             | Opens a native folder picker, returns `{ ok, canceled, path }` |
| `delete_old_exports`  | `deleteOldExports(filenames)`    | Moves superseded export files in the watched folder to the Trash or Recycle Bin, returns `{ deleted, failed: [{filename, error}] }`. Takes names, never paths; only a name that is an older version right now is removed. `get_data` lists the candidates in `dataSource.oldExports`. See `docs/export-files.md` |
| `check_for_updates`   | `checkForUpdates()`              | Reads the release's `latest.json` through `tauri-plugin-updater`, returns `{ status, version, message, notes, canSelfUpdate, mode, blockedReason }`. See `docs/settings-and-updates.md` → "Self-update" |
| `install_update`      | `installUpdate()`                | Downloads the verified artifact, installs it, restarts. Portable Windows copies swap their own `.exe`; everything else uses the plugin's installer |
| `get_version`         | `getVersion()`                   | Returns the app version string from `package_info()` |
| `save_collection_export` | `saveCollectionExport(defaultName, content)` | Opens a native Save dialog (`.json` filter, defaulted filename) and writes `content` to the chosen path, returns `{ ok, canceled, path }`. A wrapper over `save_with_dialog` |
| `save_collection_folder_export` | `saveCollectionFolderExport(files)` | Folder picker, then writes each `{name, content}` as `<name>.json` inside it — names sanitised and de-duplicated in Rust, never paths. Returns `{ ok, canceled, path, written, overwritten }`. See `docs/collections.md` → "Folders and linked collections" |
| `check_urls`          | `checkUrls(urls)`                | Up to 64 http(s) URLs: GET, redirects followed by hand (each hop's status kept), 8 at a time, 15 s timeout, an HTML page's `<title>` read from its first 32 KB. Returns `[{url, status, finalUrl, redirects, title, error, elapsedMs}]` in input order. See `docs/tools.md` → "Check links" |
| `save_export_text`    | `saveExportText(defaultName, format, content)` | The same, for any format in `export_format` (`svg` `csv` `tsv` `html` `md` `txt` `json` `jsonl`). An unknown format is an `Err` *before* the dialog opens |
| `save_export_bytes`   | `saveExportBytes(defaultName, format, content)` | The binary half — `content` is a plain number array taken as `Vec<u8>`. Used for the 2× chart PNG; see `docs/insights.md` → "Saving to a file" |
| `save_export_xlsx`    | `saveExportXlsx(defaultName, sheet)` | Builds a one-sheet `.xlsx` (`xlsx.rs`) from `{name, headers, rows: [{cells, highlight}], widths}` and saves it through the same dialog. Cells are strings, numbers or null |
| `get_gap_interactions` | `getGapInteractions({fromUtc, toUtc, threshold})` | The low- and zero-recognition interactions of a UTC range, newest first, each with its fixed mark — `{rows, truncated}`. See `docs/gap.md` |
| `get_gap_feedback`    | `getGapFeedback({fromUtc, toUtc})` | The answers rated in a UTC range, each once with its latest rating as `score` and its `fixedAt` mark — `{rows, truncated}`. The GAP Feedback mode groups them. See `docs/gap.md` → "Feedback" and "Fixed marks in Feedback" |
| `get_gap_genai`       | `getGapGenAi({fromUtc, toUtc})` | Every GenAI question and answer of a UTC range, newest first — the GenAI pill's predicate — with `faqsFound` and the answer's worst rating. See `docs/gap.md` → "GenAI" |
| `set_gap_fixed`       | `setGapFixed(logIds, fixed, note?)` | Marks or unmarks interactions as fixed in `gap_fixed`; returns the stored timestamp |
| `pick_screen_color`   | `pickScreenColor()`              | macOS only: opens AppKit's `NSColorSampler` and returns the picked colour as sRGB `#rrggbb`, or `null` on Esc; ends the system sampler helper if its overlay outstays the pick. `Err("unsupported")` elsewhere — Windows uses the webview's `EyeDropper`. See `docs/insights.md` → "Insights settings" |
| `export_settings_backup` | `exportSettingsBackup(defaultName, payload)` | Merges the Analytics API credentials into the renderer's payload and writes the backup (`0600`). See `docs/settings-and-updates.md` → "Settings backup" |
| `import_settings_backup` | `importSettingsBackup()`          | Picks a backup, restores the Analytics API credentials from it, returns everything else — `{ ok, canceled, settings, appVersion, schemaVersion, analyticsRestored }` |

| `get_analytics_config`     | `getAnalyticsConfig()`            | Analytics API settings **without the client secret** — returns `hasSecret` only |
| `save_analytics_config`    | `saveAnalyticsConfig(args)`       | Writes `analytics-api.json` to the app data dir (`0600`); a blank secret keeps the stored one |
| `test_analytics_connection`| `testAnalyticsConnection()`       | Requests an OAuth2 token only, returns `{ ok, message, trace }` |
| `fetch_analytics_window`   | `fetchAnalyticsWindow(startUtc, endUtc)` | Downloads one window to a temp CSV, returns `{ tempPath, delimiter, rowCount, bytes, durationMs, trace }`; rejects with `{ kind, message, retryable, trace }`. The `trace` is a step-by-step account carried on both outcomes — see `docs/import.md` → "Diagnosing a failed import" |
| `cleanup_analytics_temp`   | `cleanupAnalyticsTemp(paths?)`    | Deletes the given temp CSVs, or sweeps the whole temp dir when called with no argument |
| `delete_interactions_between` | `deleteInteractionsBetween(ranges)` | Deletes the rows inside `[{fromUtc, toUtc}]` (days of the display timezone, as instants) with their satellites, and forgets only the request-coverage hours wholly inside. Stored data's delete; `delete_interactions_by_dates` is kept but unused |
| `get_db_hour_coverage`     | `getDbHourCoverage(sinceDate?)`   | Per UTC day, a bitmask of the 24 hours the day is **covered** for — the hours API windows fetched whole and settled (2 h after the hour) for a day with a request record, else the hours holding interactions. Distinguishes a partially imported day from a complete one. `sinceDate` bounds an otherwise full-table aggregate against `idx_timestamp`; the Import modal passes the retention floor, Manage Database omits it because its calendar browses everything stored |
| `record_imported_window`   | `recordImportedWindow(startUtc, endUtc)` | Marks the UTC hours a successfully imported API window covered **whole and settled** — not an hour it only touches, nor one that ended under 2 h before the fetch. Called once per downloaded window, *after* its rows are in. See `docs/import.md` → "Coverage: asked-for vs present" |
| `begin_import_run`         | `beginImportRun()`                | Opens an import run: resets the touched-session set, sets the `pending_finalize` crash marker, raises `wal_autocheckpoint` |
| `finalize_import_run`      | `finalizeImportRun()`             | Closes a run: scoped summary rebuild, WAL restore — once, instead of once per file. Safe no-op when no run is open. It does **not** purge |
| `purge_expired_data`       | `purgeExpiredData(maxAgeDays)`    | The retention purge and its scoped summary rebuild, in one transaction, returning `{ purged, durationMs }`. Run by `convDbOpen` right after every open — at launch, in practice — never at the end of an import. Runs on a connection of its own (`purge_beside`), so reads carry on; writes wait for it in `lock_for_write`. See `docs/import.md` → "The retention purge runs at launch, beside the reads" |
| `compact_database`         | `compactDatabase()`               | Merges the search index (FTS `'optimize'`, the only place it runs) and refreshes planner statistics (`ANALYZE`, which otherwise runs only when the database has grown fourfold since last measured — see `docs/import.md` → "Statistics follow the database's size"), then `VACUUM`s the database, returning pages freed by deletions and schema migrations to the filesystem. Returns `{ bytesBefore, bytesAfter, durationMs }` |
| `get_conversation_insights` | `getConversationInsights(args, unit, sections)` | Volume comes back as `dayHours` — one row per UTC day per UTC hour — which the renderer folds into the day series, the hour histogram and the heatmap *in the display timezone*. No SQL here knows what a timezone is. The Insights aggregates for the **sections that were asked for**, over the **same `GetSessionsArgs`** `get_sessions` takes. `unit` is `"conversations"` (default) or `"interactions"` — see `docs/insights.md` → "The two readings"; `sections` is `{volume, quality, content}` — see `docs/insights.md` → "The chooser". Never the two tag sections. Returns `null` when the read was cancelled |
| `release_insight_scope` | `releaseInsightScope()`         | Frees the resolved result set the Insights temp tables hold. Called when the modal closes — see `docs/insights.md` → "The result set is resolved once, not once per read" |
| `get_insight_tags`    | `getInsightTags(args, unit, keys)` | The Context and Metadata sections, read *after* the dashboard paints — see `docs/insights.md` → "Why it is two reads, not one". `keys` is `{context, metadata, contextOn, metadataOn}` — which key each section is charting, and whether it was asked for at all |
| `get_insight_tag_values` | `getInsightTagValues(args, unit, kind, name)` | One tag key's values, for switching the Context or Metadata chart |
| `get_insight_segments` | `getInsightSegments(args, unit, breakdowns, withKeys, totalOnly)` | The Segments table: a Total row plus one block per breakdown, each row carrying feedback volume, positive share, recognition rate, recognition quality and interaction count. `breakdowns` is a list of `{kind, name}` where `kind` is `"culture"` \| `"context"` \| `"metadata"`. Counts as CM.com's dashboards do, in both readings — the interactions inside the date range, each under its own context, latest rating per answer, CM.com's recognition definitions; see `docs/insights.md` → "Counted as CM.com counts". `unit` is passed only to keep the scope cache aligned. `withKeys` (default true) also returns the context/metadata keys this result set has, for the picker — they are the fixed cost of the call and describe the result set rather than the breakdowns, so the renderer reads them once per payload. See `docs/insights.md` → "The Segments table" |
| `get_insight_compare` | `getInsightCompare(args, unit, split, outcomes, withKeys)` | The Compare table: the result split by `split` (`{kind, name}`, `kind` `"context"` \| `"metadata"` \| `"culture"`, or `"none"` for the key lists alone), and per slice how many conversations had each outcome (`[{query?, filter?}]`, at most six, each a search of its own met against the resolved result set). Returns `{total, rows, mixed, notSet, foldedValues, foldedConversations, contextKeys, metadataKeys}`, every row `{label, conversations, hits[]}`. Conversations in both readings. See `docs/insights.md` → "Compare" |
| `get_insight_compare_trend` | `getInsightCompareTrend(args, unit, split, outcomes)` | The Compare line graph's data, read only when the user asks for it: per UTC hour (`YYYY-MM-DDTHH` of the conversation's start) × compared value (case-folded), `{hour, value, conversations, hits[]}`. Conversations with several values are left out. The renderer folds hours into display-timezone days. See `docs/insights.md` → "Compare over time, on request" |
| `get_search_feedback` | `getSearchFeedback(args)`         | `{ rated, positive }` — of the answers a Conversations search **matched**, across every result, how many were rated and how many got a thumbs up (latest rating counts). Equal to the Insights interactions reading's Positive feedback tile, read in one query without its temp tables. `null` when cancelled. See `docs/search.md` → "The positive share beside the count" |
| `cancel_db_query`     | `cancelDbQuery()`                | Interrupts whatever the conversations database is running — a session search or an Insights read. A no-op when nothing is running |

`get_entity_options` returns every entity the imported conversations have triggered — `{name, entityId, count}` — feeding both the conversation search bar's type-ahead and the only entity ids this app has (the EntitiesExport CSV carries none). See `docs/search.md` → "An entity is a leaf, not a filter".

There are also Conversations DB commands exposed through `window.backend` for importing CSV interaction logs, selecting/opening a SQLite database, searching sessions, loading chat interactions, context and metadata options (`get_context_options` / `get_metadata_options`, both thin wrappers over `tag_options`), daily stats, deleting imported dates, and managing flagged conversations/folders. Keep conversation search separate from content search.

`import_interactions_csv(filePath, delimiter?, deferFinalize?)` takes an optional single-character `delimiter`, defaulting to `|` (the portal export format). The Analytics API path sniffs the delimiter from the response header and passes it through; the manual path omits it. `deferFinalize` defaults to false; both real callers pass `true` and bracket their loop with `begin_import_run` / `finalize_import_run` — see `docs/import.md`.

`export_conversations_for_ai(args, options)` writes the current result set as `.jsonl`. `options.matchedTurnsOnly` narrows each conversation to the turns the search matched, reusing `SessionFilterQuery::match_rows`; `options.includeContexts` / `options.includeMetadata` add each turn's context variables and answer metadata; it is a struct of its own rather than a field on `GetSessionsArgs`, which is the Insights scope-cache fingerprint. Its schema and the reasoning behind it are in `docs/ai-export.md`.

## Events (Rust → renderer)

| Event                 | Payload              | Description |
| --------------------- | -------------------- | ----------- |
| `data-folder-updated` | `{ reason, folder }` | Emitted by `notify` file watcher once the folder settles after export files change — see `One drop, one notification` |
| `ai-export-progress`  | `{ phase, sessionCount?, interactionCount? }` | Phase boundaries inside `export_conversations_for_ai` — `"querying"` once the save dialog is answered, `"writing"` once the result set is known |
| `update-progress`     | `{ phase, downloaded, total? }` | Download/install progress for `install_update`. `total` is absent when the server sends no `Content-Length` |
| `db-migrating`        | `{ phase, done? }`   | Phase updates for the one-time migrations `open_db` runs — `"answerIndex"`, `"contexts"` (with a running row count), `"compacting"`, `"summary"` (recounting interactions as answers — see `docs/insights.md` → "Interactions are answers"), `"searchIndex"` (the search's id, rating and rating-origin indexes — see `docs/search.md` → "A date range bounds the ids"), `"statistics"` (`ANALYZE`, when the database has grown fourfold since last measured — relabels the opening pill, never the update card). Silent on every open that has nothing to migrate. See `docs/import.md` |

### One drop, one notification

The renderer answers `data-folder-updated` by opening a modal, so every extra event is a dialog the user has to dismiss again. An export drop is two or three files and each file reaches the watcher as several events — a create, one or more writes as the bytes land, then a metadata update — so the event stream has to be collapsed before it is emitted.

**It is a trailing-edge debounce, not a throttle, and that is the fix.** The old rule reported the *first* event immediately and then ignored everything for 700 ms — which meant a drop still being written produced a fresh notification every 700 ms for as long as it took. Now the watcher records the burst and a settle thread reports once the folder has been quiet for `WATCH_QUIET_PERIOD`.

- **`WATCH_MAX_WAIT` is the safety valve.** Each write pushes `last_seen` forward, so a folder that never goes quiet — a slow copy over a network share — would wait for silence forever. Reporting late beats never reporting; `a_folder_that_never_goes_quiet_still_reports` pins it.
- **`state.pending` doubles as "is a settle thread running?"**, which is what stops a stream of events spawning a thread each. The thread clears it under the same lock that decided to report, so a write landing at that instant starts a fresh burst instead of being folded into one already on its way out.
- **`generation` is bumped on every `configure_folder_watch`.** Without it, a settle thread left over from the previous folder would wake up, find the *new* folder's pending burst, and announce a change against the wrong directory.
- `burst_has_settled` is split out of the closure so the rule is testable; `notifications_for` in the tests replays a scripted event stream through both halves. `one_export_drop_is_one_notification` uses a realistic burst and returns 3 under the old throttle, so it is not vacuous — and `two_separate_drops_are_two_notifications` is its counterweight, since a debounce that swallowed the second drop would have replaced spam with silence.

---

## Frontend bridge (`index.html`)

`window.backend` is the renderer's sole interface to Rust. At startup, a shim in `index.html` wraps Tauri's `invoke` behind it:

```js
const invoke = window.__TAURI__?.core?.invoke
const listen = window.__TAURI__?.event?.listen
window.backend = {
  getData: (selectedFolder) =>
    invoke("get_data", { args: { selected_folder: selectedFolder || null } }),
  openUrl: (url) => invoke("open_url", { url }),
  openPreviewWindow: (url) => invoke("open_preview_window", { url }),
  selectDataFolder: () => invoke("select_data_folder"),
  onDataFolderUpdated: (handler) =>
    listen ? listen("data-folder-updated", handler) : Promise.resolve(() => {}),
  onDbMigrating: (handler) =>
    listen ? listen("db-migrating", handler) : Promise.resolve(() => {}),
  checkForUpdates: () => invoke("check_for_updates"),
  getVersion: () => invoke("get_version"),
  saveCollectionExport: (defaultName, content) =>
    invoke("save_collection_export", { defaultName, content }),
  fetchAnalyticsWindow: (startUtc, endUtc) =>
    invoke("fetch_analytics_window", { args: { startUtc, endUtc } }),
  // Conversations DB and Analytics API commands are also mapped here; keep them behind
  // window.backend rather than adding direct renderer filesystem access.
}
```

---

## Data schemas

### ArticlesExport (`data.articles[]`)

```js
{
  Id: number,
  Culture: string,
  Questions: [{ Text: string, IsFaq: boolean }],
  Outputs: [{
    Type: "Answer" | "DialogStart" | "TDialogStart",
    Text: string,           // present on Answer
    DialogId: number,       // present on DialogStart
    TDialogId: number,      // present on TDialogStart
    DialogStartNodeId: number,
    Links: [],
    Images: [],
    Videos: []
  }],
  Categories: []
}
```

### DialogsExport (`data.dialogs[]`)

```js
{
  id: number,
  name: string,
  description: string,
  versionId: string,
  nodes: [{
    id: number,
    type: "Recognition" | "Output",
    name: string,
    output: { items: [{ type: "Answer" | "DialogStart" | "TDialogStart", data: { text, dialogId, tDialogId, entryPointId } }] },
    links: [{ childNodeId: number, condition: { data: { questions: [{ text }], isFallback: boolean } } }]
  }]
}
```

### tDialogs (`data.tDialogs[]`)

```js
{ id: number, name: string }
```

~66 items total. These are **Transactional Dialogs** — always use this term in the UI; never "Transfer Dialog".

---

## CM.com URL patterns

Base URL constant in `index.html`:

```js
const CM_DEFAULT_URL = ""
```

Deep-link patterns:

- Article: `{baseUrl}/articles/{id}`
- Dialog: `{baseUrl}/dialogs/{id}`
- Dialog node: `{baseUrl}/dialogs/{dialogId}?currentNode={nodeId}`

`cmBaseUrl` is read from `localStorage["cm-base-url"]` or falls back to `CM_DEFAULT_URL` (empty string). CM.com links are only rendered when a context URL has been configured in Settings.

---

## Renderer architecture (`index.html`)

Single `<script>` block at the bottom. No modules. Most renderer state is module-level `let`. Content/entity filtering and sorting run in `frontend/search-worker.js`; the renderer receives Int32Array index buffers and resolves only the visible page of items.

### State variables

```js
let gQuery = ""                    // current search query string
let searchCase = false             // Aa toggle
let searchWord = false             // \b toggle
let searchRegex = false            // .* toggle
let searchContent = false          // ¬T toggle — when true, search responses only
let searchExcludeNonDefault = false // ND toggle — excludes non-default response matches only when a query is active
let allFilterPill = "all"          // filter in All Results tab
let aFilter = "all"                // filter in Articles tab
let dFilter = "all"                // filter in Dialogs tab
let allSort, aSort, dSort          // persisted content sort choices
let allPage, aPage, dPage          // current pagination pages
let allArticles = []               // raw article data
let allDialogsCombined = []        // dialogs only (no tDialogs)
let allCombinedItems = []          // articles + dialogs + tDialogs merged (each with _kind)
let filteredAll, filteredArticles, filteredDialogs // Int32Array result indexes
let allEntities = []
let filteredEntities               // Int32Array entity result indexes
let matchingEntityNames = new Set() // entity names matched by current search query
let dialogMap = new Map()          // id → dialog object
let tDialogMap = new Map()         // id → tDialog object
let articleMap = new Map()         // id → article object
let cmBaseUrl                      // CM.com context URL
let haloBaseUrl                    // HALO/other context URL for conversation links
let openMode                       // "popup" | "browser"
let otherOpenMode                  // "popup" | "browser"
let collectionSelectMode = false   // Content-tab multi-select toggle
let collectionSelection = new Set() // stable keys: "article:<Id>" | "dialog:<id>"
let cmCollections = loadCollections()      // in-memory mirror of localStorage "cm-collections"
let cmExportFilters = loadExportFilters()  // in-memory mirror of localStorage "cm-export-filters"
```

### Key functions

| Function                          | Purpose |
| --------------------------------- | ------- |
| `pruneUnreachable(articles, dialogs)` | Drops every output that is not the default and has no context condition, as the export loads — the one place the app ignores unreachable content. Skipped when `cm-show-unreachable` is on. What it drops is kept on a non-enumerable `_pruned`, read only by Check links |
| `buildSearchRegex(q)`             | Renderer highlight regex builder; worker has the authoritative search compiler |
| `hl(text, q)`                     | HTML-escapes text and wraps matches in `<mark>` |
| `esc(s)`                          | HTML-escapes a string (use for all dynamic content inserted into innerHTML) |
| `strip(t)`                        | Strips HTML tags from text |
| `aKind(a)`                        | Returns `"dialog"`, `"tdialog"`, or `"plain"` for an article based on Outputs |
| `triggerSearch()`                 | Sends the current query, filters, toggles, context filters, and sort choices to `search-worker.js` |
| `handleSearchResults(msg)`        | Receives worker result index arrays, updates counts/pagination, and lazily renders the active tab |
| `cmLink(type, id)`                | Returns an `<a class="action-link">` HTML string; `type` is `"article"` or `"dialog"` |
| `articleDialogLinkBadges(links)`  | Renders clickable Dialog Link/Transactional Dialog chips for article cards |
| `dialogLinkedArticles(item)`      | Finds Articles that link to a Dialog for card/export relationship displays |
| `renderArticleCard(art, q)`       | Full article card HTML with badges, expandable questions, output section |
| `_applyResponseClamps(container)` | Adds the fade + "Show full response" toggle to any overflowing `.response-box` in an info modal |
| `_linkedFromSectionHtml(kind, id)`| "Linked from Articles" — which Articles route into this Dialog / Transactional Dialog |
| `renderDialogCard(item, q)`       | Full dialog/tDialog card HTML with expandable node list |
| `renderNodeHtml(node, dialog, q)` | Individual node HTML: Recognition/Output badge, answer, user options, routing |
| `applyAllFilters()`               | Lightweight wrapper that triggers worker search for All Results |
| `applyArticleFilters()`           | Lightweight wrapper that triggers worker search for Articles |
| `applyDialogFilters()`            | Lightweight wrapper that triggers worker search for Dialogs |
| `applyEntityFilters()`            | Lightweight wrapper that triggers worker search for Entities |
| `jumpToDialog(id, isTDialog)`     | Switches to Dialogs tab, sets search to the ID, scrolls to and opens the matching card |
| `openExportModal()`               | Opens Share Content using the current active tab's filtered items; resets the per-open filter/removals |
| `getExportItemsForCurrentView()`  | The set that is rendered **and** copied — tab results minus removals, minus the modal's filter |
| `_renderExportBody()`             | Single entry point for re-rendering Share Content: list/table/grouped + counts + footer |
| `_renderExportGrouped(items)`     | Groups Share Content by Articles, Dialogs, Transactional Dialogs, sorted by id |
| `_exportItemLinks(raw, kind)`     | Share Content's linked content: an Article's Dialog Links, a Dialog's nodes that show an Article or start a Dialog — `{kind, id, token, title, url, contextual, via}` |
| `buildItemUrl(kind, id)`          | Returns full CM.com URL for an item |
| `toggleContentSelectMode()`       | Toggles Collections multi-select on the Content tab, re-rendering the active panel with/without checkboxes |
| `buildCollectionExportRows(collection)` | Walks a collection's items, applies reachability + smart-filter exclusion, returns `{ rows, excludedCount, totalCandidates }` |
| `openCollectionsModal()`          | Opens the Collections modal (sidebar of collections + Smart filters, detail pane per collection) |
| `exportCollection(collectionId)`  | Builds export rows for a collection and saves them to a JSON file via `saveCollectionExport` |

### Rendering pipeline

1. Data loads via `window.backend.getData(dataFolderPath)`
2. Maps (`dialogMap`, `tDialogMap`) populated
3. Combined item arrays assembled (each item gets `._kind = "article" | "dialog" | "tdialog"`)
4. Data is posted to `search-worker.js`, which precomputes indexed answer/node/entity search fields
5. `triggerSearch()` asks the worker for filtered/sorted Int32Array indexes
6. The active panel renders its paginated slice using `renderArticleCard`, `renderDialogCard`, or `renderEntityCard`; inactive tabs are marked dirty and render lazily

### Pagination

- Page size: `PAGE_SIZE = 50`
- `pagHtml(cur, total, callbackName)` renders numbered page buttons
- Pagination links use `onclick="goAllPage(n)"` etc. (inline handlers, intentional)

---

## Search types

Three distinct search types:

1. **Content search** — searches Dialogs and Articles and their content. Main search bar under the Content tab. It takes the same chips as the Conversations bar (text, ids, entities, `ctx:` / `meta:` tags, and / or / not, brackets), evaluated per item by the worker; see `docs/search.md` → "The Content bar takes the same chips".
2. **Conversations search** — searches conversations and their context (e.g. filter by context). Can be very resource-intensive; use debounce, lazy loading, worker offloading, and only load necessary data when the user presses the search button or Enter. The search bar is **one boolean expression** over text, entities, Articles, Dialogs and their nodes, joined by AND / OR / AND NOT and grouped with brackets; it travels in the `query` string and `parse_search_expr` in `lib.rs` reads it. See `docs/search.md` → "The search bar is one expression".
3. **Chat search** — searches within a single chat. A chat is first found and opened via Conversations search; Chat search then operates within that opened conversation.

The semantics of all three — and of the Context · Metadata tag filters that
compose with them — are in **`docs/search.md`**. That file is the authority;
nothing about search inclusion should be inferred from the renderer.

## UI structure

The orientation map for the whole window. It says what is on screen and where;
*why* each part behaves as it does is in that area's doc — see
`Where the details live`.

```
<header>
  brand | view switch: Content · Conversations · Flagged · Analysis (was GAP) |
  "Opening database…" pill while the conversations database opens | file tags |
  Refresh | Advanced tools (wrench) | Settings (gear) | on Content only: Share Content · Collections |
  Data (opens #convDataModal), on every view and always rightmost. The Content
  pair's entrance plays and the rest slide aside (`headerSlide`)

<div.global-search-bar>
  chip field (#contentTokens + input, #contentSuggest type-ahead) |
  [( )] [Aa] [\b] [.*] [¬T] [ND] [Ref] | tag filter button (Context · Metadata) |
  ☆ saved searches (docs/search.md → "Saved searches")
    Ref off (default): a Dialog matches on its own content, never on the
    Articles its nodes reference nor the buttons that lead to them —
    docs/search.md → "References are not a Dialog's content"

<div.tab-bar>
  All Results (sub-stats: art · dlg · t.dlg)
  | Articles (sub-stats: resp · dlg-lnk)
  | Dialogs (sub-stats: dlg · t.dlg · nodes · recog)
  | Entities (sub-stats: entities · words)

<div.content-select-bar>
  selection count | Select page / Select all / Clear | + Add to Collection popover | Select mode toggle

<div#panel-all>
  filter pills (All / Articles / Dialogs / Transactional Dialogs)
  item list | pagination

<div#panel-articles>
  filter pills (All / Has response / Dialog link)
  item list | pagination

<div#panel-dialogs>
  filter pills (All / Dialogs / Transactional Dialogs / Has responses)
  item list | pagination

<div#panel-entities>
  filter pills (All / Used in Articles / Used in Dialogs)
  entity list (words · Used by Articles/Dialogs · 💬 Conversations) | pagination

<div.conv-toolbar>
  Insights (opens #insightsModal) | Export for AI

<div#view-gap>   (header Analysis button — see docs/gap.md)
  toolbar: Recognition | Feedback | GenAI switch · range button → the shared two-month day calendar (display
           timezone) with the shared quick ranges (CAL_PRESETS) ·
           threshold (from Settings) · Filters bubble (All/Low/Zero ·
           Any/Open/Fixed, with a count of those on) · text filter · count ·
           Export .xlsx
  left:    windowed list — Question · Response · Recognition · When · ✓ fixed
           (sortable headers; ↑↓ move, F toggles fixed, C copies)
  right:   header (language badge — translation language, else culture ·
           when · score · Mark fixed · Mark all N fixed ·
           Copy question · Open in Conversations) · the question's words as
           copy chips · the conversation, read-only, the row's turn marked ·
           "Fix this": unknown words (Copy · Add to entity… → closest
           entities, the word copied, the entity opened) · recognised as
           (Edit entity) · answered by (Edit Article/Dialog) · Articles using
           these entities · what they asked next — every line with Edit ↗ and
           copy-link; typing in its search box finds entities instead
  Feedback mode (same range): View dropdown (Per answer / Per Article · Dialog /
           All ratings) · Filters bubble (Any/Open/Fixed · at least N ratings · thumbs
           down at least N%; All ratings: All / thumbs up / thumbs down) · filter · count · Export .xlsx
  left:    Article / Dialog · rated · thumbs down · positive share (bar) ·
           ✓ fixed (every thumbs down fixed; F toggles), lowest first, sortable
  right:   the item (Mark fixed · Edit ↗ · Thumbs down in Conversations) ·
           its rated questions, thumbs down first, each thumbs down with its
           own ✓ · the conversation, rated answer marked
  All ratings: left Question · Response · Rating · When · ✓ (windowed, sortable);
           right header (language · when · rating · Mark fixed · Open in Halo
           Studio · Copy question · Open in Conversations) · the Response
           formatted + Answered by · the conversation, rated answer marked
  GenAI mode (same range): filter · count · Export .xlsx
  left:    Question · GenAI answer · When (windowed)
  right:   header (language · when · interaction type as logged · Open in
           Halo Studio · Copy question · Open in Conversations) ·
           the answer formatted + source Articles · the conversation, turn marked
  every Analysis conversation: a floating "Select turns" → the selection
           bubble (N selected · All / None · Copy · Flag · ✕) — the same bubble
           Conversations and Flagged use; Export .xlsx is named
           "<Analysis> analysis <date range>"

<div#insightsModal>
  header row 1: hero count + what it counts | Conversations / Interactions
                toggle | Choose data | ⚙ Insights settings | Export | ✕
  header row 2: what the slice holds | Dates chip — a button: the shared
                calendar, from/until hours and quick ranges, re-reads the dashboard, the search
                keeps its dates | chips describing the search | one quiet UTC badge
  body, on open — the chooser, and nothing is read until it is answered:
    what the current search matched
    Count: Conversations / Interactions, each with what it means
    Sections: Volume · Quality · Context · Metadata · Content · Compare · Segments, each
              with what it answers and what it costs (fast / medium / slower)
    Build N sections
  body, once built (one scrolling canvas, not tabs; section headings are sticky):
    stat tiles (conversations · interactions · median length · positive
                feedback · answers rated · GenAI · zero recognition ·
                under threshold)
    Volume   — per day · by hour (UTC) · day × hour heatmap · length
    Quality  — lowest recognition score · positive feedback (per answer:
               share of rated answers that were positive, and share of
               answers rated) · how the answer was found · Dialog outcome
    Context  — one key button (searchable picker) + its values
    Metadata — one key button (searchable picker) + its values
    Content  — entities · opening questions (conversations only) ·
               Articles · Dialogs · Dialog nodes · cultures
    Compare  — "Split by <key>" (single picker over Culture · context ·
               metadata keys) · a chip per outcome (pill, tag value or any
               search expression) · Add an outcome; then one table: per value
               conversations · per outcome had it / % / vs baseline (pp, 95%
               interval) / p, Several values and Not set rows, "make baseline"
               on hover, and a verdict line per comparison; Line graph (on
               request only) adds a chart per outcome, a line per value per
               day, drawn in the export palette
    Segments — one full-width table, not a chart: a chip per breakdown and a
               searchable multi-select picker over Culture · context keys ·
               metadata keys, "Filters apply to: every row · Total row only",
               "Days: <zone> time · UTC, as CM.com",
               then Total + one block of rows per breakdown,
               columns feedback interactions · positive feedback ·
               recognition rate · recognition quality · interactions ·
               conversations. Counted as CM.com counts (interactions in the
               range, each under its own context), in both readings
               a presets row (chip per saved setup · Save setup… · Update)
               Edit layout — every line draggable by its handle, renameable in
               place and removable; + Heading · + Subtotal (sums the rows above
               it, back to the last heading) · + Blank line · Restore removed ·
               Reset arrangement. A row the range has no data for is kept and
               dashed; a value new since the arrangement was saved is appended
               and marked
    Not loaded — one button per section left out, to add it in place
  every card: title · what it counts · Export (a table card offers its
              numbers only — there is no picture of one)
  while reading: a Cancel button under the spinner; the unit toggle stays live

<div#insSettingsModal>   (from the Insights header gear)
  controls: export colours (background · text · Swap · accents, draggable ·
            status colours · Reset) | export language | labels (dates · hours ·
            values on marks · weekday · weekend) | caption parts | chart type
            per card
  sample:   two charts drawn exactly as an export would be

<div.conv-sidebar-header>
  [( )] | expression field | search submit | [.*] | [U] [B]
    U / B: which side a text chip reads (one is always on; entity: chips
    match the user's turn whatever they say). The opened chat follows them
    the field is one boolean expression, read strictly left to right:
    chips for text, entities, Articles, Dialogs, nodes and context /
    metadata values (ctx:"k"="v" · meta:"k"="v"), an operator chip
    between each pair (click cycles and / or / and not), and bracket pairs
    drawn as one nested band. A dashed, faint leading "not" toggle excludes
    the whole search. Committing puts what is typed into a chip.
    a Dialog chip carries a ▾ and opens its node list in place — the same
    popover, anchored under the chip, "whole dialog" first
    typing opens #convSuggest under it — badge · name (typed run marked) ·
    id or conversation count; ↑↓ select, Tab adds, Enter searches until a
    row is selected, Esc closes, Backspace on an empty field eats the last chip
    [( )] opens a group, or closes the one that is open (disabled under .*);
    with chips selected (Shift-click, or ←/→ to walk the chips from an empty
    input and Shift+←/→ to stretch) it reads (…) and wraps them; what is typed
    next is added after the selection (inside a group, if that is where it is);
    Alt+←/→ moves the selection, into and out of groups — clicking a bracket
    removes its group, keeping the chips
  date range button | tag filter button (Context · Metadata) | ☆ saved searches
  filter pills (GenAI / Feedback · thumbs up · thumbs down / Low % / Zero %) |
    N results · thumbs up N% positive (the matching answers' ratings, all results)

<div#settingsModal>
  header: Settings | Backup… (opens #settingsBackupModal) | ✕
  Content tab: CM.com Context URL input, Open CM.com links radio (popup / browser),
               Show unreachable content (off: the whole app ignores them, with the count)
  Conversations tab: connected database + "Manage database…",
                     Halo Studio URL, low recognition threshold, hidden metadata
                     rules, chat copy format,
                     Analytics API (client ID / secret / customer key / project key /
                     culture / environment / activeSessionOnly / Test connection)

<div#settingsBackupModal>
  what the file does and does not contain
  amber warning: the file holds live credentials, treat it as a password
  Export settings / Import settings | status line

<div#dbUpgradeCard>   (top right, only while a one-time migration runs after an update —
                      docs/loading-states.md → "The one-time update")
  what is happening and that it runs once per database | current step · elapsed |
  what waits meanwhile → "Database updated · Done in m:ss", fades after 6 s

<div#oldExportsModal>   (after a load that finds older export files — docs/export-files.md)
  per kind: what is kept | the older files, each with its date and size |
  Not now | Delete N files

<div#toolsModal>   (the header's wrench button — docs/tools.md)
  a list of tools | the open tool
  Convert IDs to links: text field | result, live, IDs as links |
    Copy as Markdown · Copy with links | the IDs found, by type and title
  Check links: N addresses · images · pages | Copy ▾ (Problems / Moved / What's shown ×
    Table with links / Markdown / Spreadsheet / CSV) ·
    Check all links / Check N shown (Stop) |
    progress | All / Problems / Broken / Restricted / Moved / OK / Not checked ·
    Any type / Images / Pages · filter | rows: status · type · URL (→ final) · used in

<div#missingDaysModal>   (once a day at launch, Analytics API set up — docs/import.md
                         → "The daily missing-days check")
  N days missing or partly imported, between … and … | Not now | Import N days

<div#convDataModal>
  header: "Conversation data" | connected database filename (green) | ✕
  Import / Stored data / Database tabs
    — the last two are disabled while an import is running
  Import:  Source tabs (Analytics API / CSV file)
    Setup:   From + To date fields (click to choose which end you're picking) and
             time inputs | Now shortcut — in the display timezone, as the legend
             states; requests go out in UTC, one or two windows per day
             always-visible two-month calendar — green outline = fully imported,
             orange outline = partly imported
             summary (N days · M fully imported · K to download, UTC request window)
             "Skip days already imported in full" checkbox
    Running: current operation | progress bar | "N of M days completed"
             per-day list with status chips
             collapsible Details log with a Copy log button
             Cancel import — or, when stopped, Retry/Resume from <date>
    CSV:     what an Interaction Log CSV is | How to export the Interaction Log?
  Stored data: interactions · days stored · date range
             legend | same two-month calendar as Import, range picked in red
             quick actions (Older than retention Nd / Everything stored /
                            Clear / Jump to latest data)
             readout of exactly what Delete removes
             scrolling list of the affected days | confirm zone
  Database:  Create new / Open existing | path | retention days |
             Compact database (VACUUM)

<div#exportModal>
  header: "N items from <tab>" | query chip | amber chip when no CM.com URL set
  List / Grouped / Table tabs | one-line description of what the view produces
  toolbar: filter input | "N of M" | Restore N removed items
  toolbar: … | Linked content: Matching only (default) · Complete overview · Off
  rows: id · type badge · title · matched responses
        · Matching only: → links out (Dialog Links / Transactional Dialogs / Articles, as chips)
        · Complete overview: ← linked from (Articles / Dialog nodes, as chips)
        · Copy link · remove (✕ on hover)
  footer: Copy N links / Copy table (N rows) | Copy as plain text |
          Export for AI… (#contentAiModal: Markdown or JSON Lines, the same
          set — docs/ai-export.md → "Content") | feedback

<div#collectionsModal>
  sidebar: + New collection · + Folder | each folder (caret · name · count) with its
           collections under it (a linked one shows "linked ×N"), then
           "Not in a folder" | one row per collection (smart · N items · N rows)
           | pinned "Smart filters" entry with enabled-pattern count
  detail (per folder): name · N collections · N rows | Rename / Delete / Export all
           (one .json per collection into a chosen folder) | its collections, ✕ unlink |
           + Add a collection…
  detail (per collection): name · counts · folder chips (✕ unlink, + Add to folder…)
                           | Rename / Delete / Export JSON
    Rules          — Keyword / Entity + value (Entity type-ahead) · Add rule ·
                     match any / every rule · N items by rule · each rule with
                     its own match count, ✕
    Export preview — search + trigger chips and response text per row, ✕ to
                     hand-remove a response from the export
    Items          — All items / Held out pills, search (name *and* response
                     text), kind badge, name, N rows, Hold out / Restore,
                     ✕ remove; notes for 0-row/stale items
    Filtered out   — search (incl. reason), excluded rows with the chip that
                     removed them — pattern (orange) / rule (muted) / by hand
                     (accent, with Restore)
    Filters        — which global smart filters apply to this collection, each
                     with the rows it removes here and an Applied toggle
  detail (Smart filters): live "removing N rows across M collections" summary,
    reachability rule checkbox + its own live impact count,
    "Write triggers as" (Phrases · User words · Entity names · Every phrase)
    with the median trigger length, Dialog button context + its cap,
    field selector (Entity/Content/Context) + pattern + regex add row,
    list with Field/Regex/Enabled toggles
  empty state: what a collection is, and the three steps to make one
```

Content result relationship displays:

- Article cards show clickable Dialog Link / Transactional Dialog chips inline; avoid separate "Directs to ..." text when the target can be part of the chip.
- Dialog cards can show "Uses articles" relationship rows with clickable `qa-...` chips.
- Share Content `Grouped` view always groups by Articles, Dialogs, Transactional Dialogs, then sorts by id. What an item links to is shown in every view by Linked content (below), not by Grouped.

### Share Content modal

Mirrors the active tab's current result set, then lets you refine *what gets shared* without touching the search behind it.

- **`getExportItemsForCurrentView()` is the only set that matters.** Rendering and all three copy actions read it, so the list on screen and the text on the clipboard cannot disagree. It applies `_exportDropped` (per-row ✕) and `_exportFilter` (the modal's own filter box) on top of `getActiveExportItems()`. Both reset on every open — the modal always *starts* as an honest mirror of the tab.
- **The primary button names its own count** (`Copy 5 links`, `Copy table (5 rows)`). Once a filter or a removal can shrink the set, "Copy all as links" is a claim the button can't back up.
- **Every view is in number order**: Articles, then Dialogs, then Transactional Dialogs, each by id (`groupedExportItems`, applied in `getExportItemsForCurrentView`, so the clipboard follows). A shared list is looked up by its numbers, not by search rank.
- **Each view gets a one-line description** (`EXPORT_VIEW_HINTS`): what lands on the clipboard is not inferable from the word.
- **Linked content is a choice in the toolbar — Matching only (default), Complete overview, Off** (`_exportLinkMode`, `cm-share-linked`; `_exportWithLinkMode` sets each row's `links`). *Matching only*, below: where each row links **out** to, when that place matches the search too — the worklist of places to edit. *Complete overview*: everything that links **into** each row (`_exportIncomingIndex`, `_exportItemLinks` turned round, built once per export in ~15 ms) — every Article whose Dialog Link opens it, every Dialog **node** that starts it or shows it, with that node's own `dn-D-N` link, because the node is what has to change. It keeps them **whether or not they match the search**: an Article routing into a Dialog depends on it even if it never names the subject, so to change that Dialog or to take it out, every one of them has to be looked at. It was first called "To remove"; that is one use of it, not the only one. It leaves out only what is a row already — an Article row, a Dialog row listed whole, or a Dialog row that lists that very node; a Dialog row listing other nodes still gets the node named. Copies write `← id → title`; Export for AI a `linked_from` list. Matching only: Every item carries `links` (`_exportItemLinks`): an Article's DialogStart / TDialogStart outputs, a Dialog's nodes that show an Article (`kbaIdReference`) or start a Dialog or a Transactional Dialog — once per target, the nodes it is reached from in `via`, a Dialog starting itself left out. An unreachable route is no link: unless Settings shows them, unreachable outputs are pruned as the export loads and never reach this (docs/search.md). `contextual` marks a link no default output reaches, which is what tells "this Article *is* a Dialog Link" apart from "this Article starts that Dialog for one context": 1,201 Articles of the real export link by default, 83 only by context. Off, `getExportItemsForCurrentView` empties `links`, so no copy can carry one. On screen it is a line per kind under the row, the targets as chips (dashed when contextual, the nodes in the tooltip). **A copy writes a link as its id and title and nothing else**, the shape of a row — an indented `→ dn-N → name` line in Copy links; `→ dn-N` · name · (empty) · url in plain text, the columns of a node line; a row in the table, so it keeps three columns. "Dialog Link", "contextual" and "from <node>" are for the screen: in a pasted overview they were noise around the two things the reader acts on. Export for AI keeps them, in a `links_to` list (docs/ai-export.md). **A Dialog matched node by node brings the links of its matched nodes only** (`_exportLinksOfMatchedNodes`, through each link's `from`): the rest of the Dialog is not what was searched for, and a node removed by hand takes its links with it. A Dialog matched as a whole — by its name, its id, or with no search — has no matched nodes and keeps every link. An Article's links are its own outputs, like its Responses, and always stay. **The share is a worklist, so a link has to be a place to edit too** (`_exportWithoutListedLinks`, after the filter and the removals). The use: something about Albert Heijn changes, and every Article and Dialog that mentions it has to be checked — once each. So a link stays only when its target **matches the search itself** (`contentMatched`, every item the worker's `_mc` passed, sent as `matchedIdx` before any tab's pill narrows it; null with no search, when everything matches) **and is not a row of the share already**. A Dialog that never mentions the search is nothing to edit; one listed as a row would be listed twice. On the real export, "albert heijn" in All Results is 57 rows and no link line at all; in the Articles tab, 16 Articles each name the Albert Heijn Dialog they route into. The listed-already kind is noted on screen ("+N linked items already in this share", targets in the tooltip), never copied; removing the row brings its link back. An earlier rule kept every link and only de-duplicated; on "parkeren" that still listed "Werken bij de Efteling", "Klacht - Schade" and "Essent", which is what made the copy useless as a worklist. This replaced Grouped's Dialog → Article relation column, which showed one of the three link kinds, in one view, instead of the Response.
- **A type badge sits on every row** because `dn-` prefixes both Dialogs and Transactional Dialogs: in the flat List view the ID alone could not tell them apart. In the Table view the badge rides inside the ID cell rather than taking a fourth column, so `_copyExportTable`'s clipboard output keeps its original three columns.
- **An unset `cmBaseUrl` is stated, not implied.** Without it every "link" copy silently degrades to plain IDs; the header shows an amber chip that opens Settings.
- `_exportRowHtml` is shared by List and Grouped. They were near-identical copies before, which is how a relation column once drifted into one and not the other.
- **A Dialog carries the nodes the search matched, each with its own link** (`item.nodes`, from `_exportMatchedNodes`): `dn-D-N` → `…/dialogs/D?currentNode=N` (`buildNodeUrl`). A shared Dialog is dozens of nodes; the person it is sent to needs the one to open. On screen they are lines under the row; in Copy links an indented `↳` line each; in plain text a line each with every column kept; in the table a row each, so it keeps three columns. The footer counts them (`Copy 36 links + 72 nodes`, `Copy table (221 rows)`). **A node has its own ✕** (`_exportDroppedNodes`, by `dn-D-N` token, per open like `_exportDropped`), applied in `getExportItemsForCurrentView` by `_exportWithoutDroppedNodes` — a copy, since the node list is shared with `_exportNodesCache`. A Dialog whose every matched node is removed stays a result ("all 2 matched nodes removed"); Restore brings back items and nodes together. Only the nodes the worker counted — by words, `ctx:` / `meta:` chips or the panel; a node found by a tag says which value it carries — see `docs/search.md` → "A card says how much of it matched".
- **An Article's "matched responses" are the ones the search counted**, contextual ones marked `(contextual)`, else the entities it matched on. `_getMatchedResponses` used to read `_answerItems` / `_searchNodes`, which exist only inside the worker, so it had always shown the default Response plus "(matched on: entity)".
- The copy formats themselves are otherwise untouched: rich-HTML links (with grouped `<strong>` section headers), TSV plain text, and the HTML+TSV table.

---

## Terminology (CM.com Conversational AI Cloud)

Always use these terms in the UI:

| Use                  | Never use                   |
| -------------------- | --------------------------- |
| Article              | Knowledge Base Item         |
| Entities             | Questions, Training Phrases |
| Response             | Answer Output               |
| Dialog               | Flow                        |
| Transactional Dialog | Transfer Dialog, tDialog    |
| Recognition Node     | Recognition                 |
| Output Node          | Output                      |
| Dialog Link          | DialogStart                 |
| CM.com Context URL   | Base URL                    |

---

## localStorage keys

| Key                        | Value |
| -------------------------- | ----- |
| `cm-base-url`              | CM.com context URL override (string) |
| `halo-base-url`            | HALO/other context URL override (string) |
| `cm-open-mode`             | `"popup"` or `"browser"` |
| `cm-other-open-mode`       | `"popup"` or `"browser"` |
| `cm-dismissed-version`     | Last update version the user dismissed |
| `cm-data-folder`           | Last selected content export folder |
| `cm-sort-all`              | All Results sort choice |
| `cm-sort-articles`         | Articles sort choice |
| `cm-sort-dialogs`          | Dialogs sort choice |
| `cm-flow-direction`        | Dialog graph layout direction |
| `cm-view`                  | Last selected main view: `content` · `conversations` · `flagged` · `gap` |
| `cm-gap-sort`              | JSON `{key, dir}` — the GAP list's sort column (`time` · `recognition` · `question` · `response`) and direction (`1` / `-1`). Read field by field; anything else falls back to newest first |
| `cm-conv-db-path`          | Last selected conversations database (`CONV_DB_STORAGE_KEY`) |
| `conv-low-recog-threshold` | Low recognition threshold |
| `cm-metadata-hidden`       | JSON array of rule strings — metadata keys (`key`) or values (`key = value`, `*` wildcard) left out of every metadata picker. Display only; see `docs/search.md` → "Hidden metadata" |
| `cm-display-timezone`      | IANA zone every date in the app is read in — chat, session list, date filter, Insights, Analysis, and the Import and Stored data calendars. `""` or absent means follow the system. Storage and API requests stay UTC — see `docs/import.md` → "Calendars are in your timezone; storage and requests are UTC" |
| `conv-data-retention-days` | Retention window in days — applied by the purge that runs each time the database opens |
| `cm-missing-days-checked`  | The display-timezone day (`YYYY-MM-DD`) the launch check for missing import days last ran. It runs once a day, whatever the answer |
| `chat-copy-format`         | Chat copy format preference |
| `cm-collections`           | JSON array of `{ id, name, itemKeys, createdAt, updatedAt }`, plus optional `excludedItemKeys`, `excludedContent` and `disabledFilterIds` curation lists (all default `[]`), and optional `rules` (`[{kind: "keyword"\|"entity", value}]`) with `ruleMatch` (`"any"` default \| `"all"`) — see `docs/collections.md` → "Smart collections: rules" |
| `cm-url-skip-unreachable`  | `"0"` to list Check links addresses that only appear in unreachable content; anything else, including absent, skips them. The tool's own choice — independent of `cm-show-unreachable` |
| `cm-url-checks`            | JSON array of Check links answers `{url, status, finalUrl, redirects, title, error, checkedAt}`, newest 6000 kept. A cache, left out of the settings backup — see `docs/tools.md` → "Check links" |
| `cm-collection-folders`    | JSON array of `{ id, name, collectionIds, createdAt }` — Collections folders. Ids, not copies: one collection may be in several folders. Read entry by entry |
| `cm-show-unreachable`      | `"1"` to load the content export with its unreachable outputs (not the default, no context condition); anything else, including absent, prunes them as it loads, so the whole app ignores them (`pruneUnreachable`). See `docs/search.md` → "Unreachable content is ignored by the whole app" |
| `cm-share-linked`          | Share Content's Linked content: `"0"` off, `"complete"` everything that links into each row (Complete overview), anything else including absent what each row links out to that matches (Matching only) |
| `cm-saved-searches`        | JSON array of `{id, view, name, state, savedAt}` — saved searches, `view` `"content"` or `"conversations"`. `state` is that bar's chips, toggles, tag filters and (Conversations) U/B and pill — never dates. Read entry by entry; see `docs/search.md` → "Saved searches" |
| `cm-export-keep-unreachable` | `"1"` to export non-default responses that have no context (or context `"any"`); anything else, including absent, keeps the default reachability rule on |
| `cm-insights-unit`         | `"interactions"` to open Insights counting matching interactions; anything else, including absent, counts conversations |
| `cm-insights-export-caption` | `"0"` to leave the caption off an exported chart image; anything else, including absent, includes it |
| `cm-insights-export-palette` | JSON `{surface, ink, accents[], good, warning, critical}` — the export palette. Absent means the built-in export theme. Read key by key; a non-hex value is dropped. See `docs/insights.md` → "Insights settings" |
| `cm-insights-export-lang`  | `"de"` or `"nl"` to write exports in German or Dutch; absent means English. The screen stays English |
| `cm-insights-export-options` | JSON — label options (`dateFmt`, `hourFmt`, `valueLabels`, `weekdayTicks`, `weekend`) and caption parts (`capTitle`, `capNote`, `capSearch`, `capUnit`, `capZone`). Label options apply on screen too |
| `cm-insights-chart-types`  | JSON `{cardId: kind}` — the chart type chosen per Insights card, limited to what `INS_CHART_KINDS` allows for that card |
| `cm-insights-sections`     | JSON `{volume, quality, context, metadata, content, segments}` — which sections the Insights chooser opens pre-selected. Read key by key, so an older or hand-edited file cannot introduce one; all-false falls back to the default |
| `cm-insights-segment-layout` | JSON `{entries, dropped}` — the Segments table as an ordered list of lines (`{t:"total"\|"row"\|"head"\|"gap"\|"sum", id?, gid?, label?}`) plus the row ids removed by hand. Absent means "follow the breakdowns", which is a real state and not an empty object. Read entry by entry |
| `cm-insights-segment-presets` | JSON array of `{id, name, breakdowns, layout}` — saved Segments setups. Holds the breakdowns and the arrangement, never a date range: a preset is applied to whatever the current search covers. See `docs/insights.md` → "A preset is the setup, never the dates" |
| `cm-insights-segment-total-only` | `"1"` to apply the search's filters to the Segments **Total** row only, the breakdown rows counting every conversation in the date range; anything else, including absent, filters every row. See `docs/insights.md` → "Filters on the Total row only" |
| `cm-insights-segment-utc-days` | `"1"` to read the Segments table's date range as UTC days, as CM.com's dashboards do, while the rest of the app stays in the display timezone; anything else, including absent, uses the display timezone. See `docs/insights.md` → "UTC days" |
| `cm-insights-segments`     | JSON array of `{kind, name}` (`kind`: `"culture"` \| `"context"` \| `"metadata"`) — which slices the Insights Segments table compares. Read entry by entry, so a hand-edited file cannot introduce an unknown kind or a duplicate row. An empty array is a legitimate state: the Total row alone is still an answer |
| `cm-insights-compare`      | JSON `{split, outcomes, base}` — the Insights Compare setup: `split` `{kind, name}` or null, `outcomes` `[{query, filter, label}]` (at most six; `filter` one of the Conversations pills), `base` the baseline value's label. Read field by field (`insCmpLoad`). See `docs/insights.md` → "Compare" |
| `cm-export-filters`        | JSON array of `{ id, field, pattern, isRegex, enabled }` (`field`: `"entity"` \| `"content"` \| `"sentence"` \| `"context"`, missing = `"entity"`) — global smart-exclusion patterns for Collections export. `"sentence"` cuts only the matching sentence; see `docs/collections.md` |
| `cm-condense-entities`     | `"0"` to show trigger phrases verbatim on the Article cards and in the Article info modal; anything else, including absent, condenses them into the unique Entities they are made of. No longer decides the Collections export. See `docs/collections.md` → "Condensed Entities on Article cards" |
| `cm-trigger-style`         | How the Collections export writes triggers: `"phrases"` (the fewest phrases holding every Entity), `"words"`, `"names"` (Entity names) or `"all"` (every phrase). Absent means `"all"` if `cm-condense-entities` is `"0"`, else `"phrases"`. See `docs/collections.md` → "Trigger styles" |
| `cm-dialog-context`        | `"0"` to trigger a response reached by a Dialog button with the button alone; anything else, including absent, adds the Entities of the Articles that lead into the Dialog and the buttons tapped. See `docs/collections.md` → "Dialog button context" |
| `cm-dialog-context-cap`    | How many Entities that context may add to one row, 1–200; absent or invalid means 30 |

Analytics API credentials are deliberately **not** in localStorage — they live in `app_data_dir()/analytics-api.json`, written by Rust with `0600` perms, so the client secret never reaches the renderer. A settings backup does export them, and still does not break that rule; see `docs/settings-and-updates.md` → "Settings backup".

Example `cm-base-url` value: `https://www.cm.com/en-gb/app/aicloud/dbd80c7c-e9b1-44d2-9762-fb5ad1664b7f/Efteling/EFTELING/nl/`

---

## GitHub repository

GitHub account: **WithoutWout** (not `wouttonio`)
Repository: `WithoutWout/cm-conversation-dashboard`
Release URL pattern: `https://github.com/WithoutWout/cm-conversation-dashboard/releases/latest`

- Always use `WithoutWout` as the GitHub username, never `wouttonio`.
- `check_for_updates` reads `releases/latest/download/latest.json`, not the GitHub API — see `docs/settings-and-updates.md` → "Self-update".

---

## Coding conventions

- All HTML built via string concatenation — always use `esc()` for any dynamic value.
- CSS variables for theming: `--bg`, `--surface`, `--surface2`, `--border`, `--text`, `--muted`, `--accent`, `--green`, `--blue`, `--orange`, `--red`, `--teal`.
- Internal identifiers (`_kind`, `tDialogMap`, `b-tdialog`, CSS class `type-tdialog`) use the short `tdialog`/`tDialog` form — only the user-facing label says "Transactional Dialog".
- Use `querySelector` / `getElementById` for DOM access; event delegation where multiple dynamic elements share a handler.
- `buildSearchRegex` is the single source of truth for search logic — do not duplicate regex construction elsewhere.
- Inline `onclick="..."` attributes are used intentionally for dynamically rendered cards (no event listener cleanup needed in this app).
- Rust commands use `snake_case`; the JS shim maps them to `camelCase` on `window.backend`.

### Icons

**No emoji in the UI.** They are drawn by the platform's own font, so they arrive
in someone else's colour, weight and metrics — full-colour glyphs in a monochrome
UI, resizable only through `font-size`. All 63 of them were replaced by the
`.icon-sprite` at the top of `<body>`: 23 `<symbol>`s, each drawn with
`<svg class=ui-icon><use href=#i-name /></svg>`.

- **The sprite exists because this app builds HTML by string concatenation.** One
  `<symbol>` definition serves both the static markup and the ~50 call sites
  inside JS string literals; pasting paths at each site was the alternative.
- **Those `<use>` references are deliberately written without attribute quotes.**
  They sit inside JS strings of all three kinds (`'…'`, `"…"`, `` `…` ``), and an
  unquoted attribute value is the only spelling that needs no escaping in every
  one of them. It is valid HTML5 — don't "fix" the missing quotes.
- **`1em` + `currentColor`, never a `font-size`.** An icon inherits the size and
  colour of the text beside it, which is what keeps it correct inside the accent,
  green and orange states that recolour their containers.
- **Weight must match the ~93 Feather-style icons already inline in the file.**
  Those use a 24 grid at `stroke-width: 2`; the sprite uses a 16 grid at `1.35`.
  Same ratio, so the two sets sit together without a seam — keep it if you add one.
- **`#i-gear` is the exception on a 24 grid**, because it is literally the header
  Settings button's path: the gear in "click Settings ⚙ to configure" has to *be*
  that button, not merely resemble it. It sets `stroke-width` locally.
- **Typographic characters are deliberately left alone**: `✕ ✓ → ← ↑ ↓ ↗ ‹ › ▾ ▶`.
  They render identically everywhere, carry no colour of their own, and some (`→`
  especially) end up inside text this app copies to the clipboard, where an
  `<svg>` would simply be lost.
- Verify additions by rendering every symbol and checking `getBBox()` is non-zero
  — a wrong id or a malformed path draws nothing at all, silently.
