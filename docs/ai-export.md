# Export for AI

The `.jsonl` export of a whole conversation search result set, and why its schema is shaped the way it is — and, at the end, the Content tab's export of Articles and Dialogs.

_Split out of `CLAUDE.md`. Read this before changing anything it covers._

---

The Conversations toolbar's **Export for AI** button writes the *entire current search result set* (not just the visible page — the export SQL has no `LIMIT`) to a `.jsonl` file, one JSON object per session, for pasting into an LLM or analysing with a script.

- Takes the same `GetSessionsArgs` as `get_sessions`, so the export is exactly what the user is looking at. The renderer reuses `lastConvSearchArgs`.
- **Schema v6 is header + body, and that split is the point** (v7 added `tags_included` — see "Context and metadata" below). `write_ai_export` emits one `record_type: "export_header"` line (`schema_version`, `exported_at`, `session_count`, `search_context`, `interaction_scope`, `legend`) followed by one `record_type: "session"` line per conversation (`session_index`, `session`, `feedback_targets`, `chat_trace`). Everything constant lives in the header — v3 repeated `schema_version`/`exported_at`/the whole `search_context` on every line, which on a few thousand sessions is a lot of tokens spent saying the same thing, and it invited a model to over-weight the filter metadata. Don't move them back.
- **v6 is v5 with a query language.** `search_context` lost `queryIds`, `queryIdsOnly`, `queryIdType` and `entityFilters` — the search bar is one boolean expression now and its `query` string says all four — and the `legend` gained a `query` entry spelling that grammar out. A file whose filter is `dn-6391 AND NOT entity:camper` and whose legend does not say what `AND NOT` or `entity:` mean is misleading to the model reading it; see `docs/search.md` → "The search bar is one expression".
  - `session_count` in the header + contiguous `session_index` from 0 is how a reader detects a truncated file. `session_index: 0` survives `prune_empty_json` because numbers are never "empty" — don't switch it to a string.
  - The `legend` documents every field a cold reader would otherwise guess at (the `recognition_quality` 0–100 scale, what `dialogs[].status: "End"` means, how certain a `target_resolution` is, that missing keys mean "no value"). It costs ~200 tokens once. If you add a field to a turn, add a legend line for it.
- `chat_trace` is `compact_turn` per interaction in `log_id` order; `feedback_targets` pre-resolves each thumbs up/down to the answer it was about (via `originatingInteractionId`, falling back to the previous bot output — `feedback.target_resolution` records which, so a reader knows whether the join is certain or inferred).
- **The compaction is deliberate.** `compact_turn`/`compact_triggered_content`/`compact_entity_matches` keep only the fields that explain *why* an answer was given (recognition type/quality, triggered articles + dialog nodes, entity matches) and drop raw passthrough noise (`contexts`, `pages`, `faqsFound`, raw `articles`/`recognitionDetails`). `strip_html_text` flattens answer HTML and `prune_empty_json` removes empty keys, so the file carries signal rather than schema. `compact_turn_keeps_fix_signals_and_drops_noisy_raw_fields` pins this — don't reintroduce raw columns.
- `is_feedback_target` is written **only when true**. It used to be the one field exempt from pruning, so `false` appeared on every turn to convey nothing — and `feedback_targets` already enumerates them.
- **`turn_kind`, not `role`.** A CAI row usually holds a question *and* its answer, so the old `role: "user" | "assistant" | "turn"` looked like the chat-message convention while mostly meaning "both". Values are self-describing: `user_and_bot` (the common case) / `user_only` / `bot_only` / `feedback` / `system`.
- **Exported timestamps carry an explicit `Z`** via `utc_iso`. The DB stores naive UTC by design (see the import notes above), but an unmarked `2026-03-25T09:30:22` reads as local time to anything consuming the file. `now_iso` already marks itself.
- **The wait is reported, not just disabled.** The whole export is one long `invoke`, and on a few thousand conversations it runs for seconds with nothing on screen moving — a greyed-out button does not distinguish "working" from "stuck". `AI_EXPORT_PROGRESS_EVENT` marks the two phase boundaries and the renderer turns them into a `.import-toast.progress` — a **non-dismissing** toast with a spinner, since a toast that disappears after six seconds while the work continues is exactly the "did it stop?" question it exists to answer. `clearProgressToast()` removes only that class, so it is safe in a `finally` that runs after a result toast was already shown.
  - The toast is raised **by the events, not by the click**, so nothing appears while the save dialog is still waiting on the user — at that point no work has started. The button's own spinner covers that stretch.
- **Order is: save dialog → query → size warning → write.** The save dialog must stay first so it opens instantly. `suggested_ai_export_name` is the search-term slug alone (`openingstijden.jsonl`, falling back to `conversation-analysis-export.jsonl` for an empty or punctuation-only query) — deliberately derived from nothing but `args`. An earlier version appended the most common `first_user_message`, which forced the full result query to run *before* the dialog and left the user staring at a spinner where they expected an immediate dialog; don't reintroduce a name that depends on the result set.
- Above `AI_EXPORT_LARGE_TOKENS` (from the summed `interaction_count` × `AI_EXPORT_EST_BYTES_PER_TURN`) the user gets a confirm dialog after the query but before the write, because a search can easily match more than any model can read. That pre-estimate is deliberately crude and labelled "very roughly"; the toast afterwards reports **actual** bytes and `estimatedTokens` from the real file size. Query and write are separate `spawn_blocking` phases so the warning can sit between them — the write phase re-locks the DB.
- `search_context` is built once outside the write loop — it is identical for the whole export, so don't rebuild (and re-clone every arg) per session.
- **The output file must stay wrapped in a `BufWriter`.** `serde_json::to_writer` emits many small writes per record; against an unbuffered `fs::File` each one is a syscall. Measured on 5k sessions / 40k turns: 8.5 s unbuffered vs 2.4 s buffered — ~73% of the export was syscall overhead. The remaining ~2.4 s is the per-session query and JSON build, which is the floor without restructuring the read.
- `write_ai_export` is split out of the command and takes `&mut impl Write` specifically so the on-disk format is testable without a save dialog. `exported_jsonl_puts_constants_in_a_header_and_never_repeats_them` asserts the real bytes: header first, no constant repeated on a session line, contiguous indexes, `Z`-marked timestamps, no `is_feedback_target: false`, no `role`.

## Whole conversations, or only the turns that matched

The button opens an options modal before the invoke — it has to, because Rust opens the OS save dialog as the very first thing it does, so anything the user chooses must already be in the args by then.

The one option is `matchedTurnsOnly`, and it changes the per-session query from `WHERE session_uuid = ?1` to that plus `AND log_id IN (SELECT log_id FROM ai_export_matches)`. That table is built from `SessionFilterQuery::match_rows` — the same relation the Insights interactions unit reads, before the search collapses it to one row per conversation with `MIN(match_log_id)`.

- **It is an `AiExportOptions` struct, not a field on `GetSessionsArgs`.** Those args are the Insights scope-cache fingerprint, and an export preference has no business dropping a resolved result set.
- **The temp table is `ai_export_matches`, deliberately not `insight_matches`.** Insights holds its own across calls on the same connection, and an export writing into it would quietly replace the result set a dashboard is drawn from. The non-narrowed path drops the table as well, since the writer decides by table name alone and a previous export's would otherwise still be there.
- **`match_rows == None` means whole conversations, whatever was asked for.** With no query and no pill, every interaction *is* a match, so the option would silently mean "everything" under a label claiming otherwise. The renderer disables it and says why; the backend enforces it regardless, which is what makes the file honest even if the option arrives set some other way.
- **The header states which of the two it is** (`interaction_scope`), with a legend entry. The same search produces two very different files, and a model reading one has no way to tell which without being told — including that under `matched_turns` a `chat_trace` is a *subset* of the conversation, so the turns around a match are simply not there.
- **It changes what is in a conversation, never which conversations there are.** `a_narrowed_export_keeps_every_conversation_and_drops_the_unmatched_turns` pins both halves: a scope that dropped conversations would be a different search wearing an export option's label.
- **`planned_turns` is counted from the match table when narrowed**, rather than summed from `interaction_count` — otherwise the size warning would describe a file several times larger than the one about to be written.

## Context and metadata, when asked for

Two checkboxes under **Also include** — `includeContexts` and
`includeMetadata` on `AiExportOptions` (`AiExportTags` inside the writer) — add
the tags a conversation carried, so a model can use them where a question
needs them ("do app users ask this more than web users?", "which topic did the
failing answers belong to?"). Both are off by default and remembered for the
session only; they mean the same for every search, unlike the scope.

- **A turn's `contexts` is `{name: value}`, written where it changes.** CM.com
  repeats the whole context set on every turn, and it barely changes within a
  conversation — repeating it would mostly be tokens saying nothing new. It is
  written on the first turn that has one and again on a turn where the set
  differs, always as the whole set, so a reader never has to merge. A turn
  with no context at all (a feedback row, typically) neither writes nor resets
  it — otherwise the next turn would re-send an unchanged set.
- **A turn's `metadata` is the answer's `OutputMetadata` as `{key: value}`**,
  read by `metadata_index_rows` — the same reader the `meta:` filter is built
  on, so the keys are spelled as the query spells them (nested values
  flattened to `key.sub`) and the per-message ids and clocks
  (`META_EXCLUDED_KEYS`) are left out. Written on every turn that has any:
  it is a fact about that answer, not about the conversation.
- **The header's `tags_included` says which were exported — `{contexts, metadata}` as booleans, so it survives `prune_empty_json` even with both off.**
  Without it a turn with no `contexts` could mean "no context" or "not
  exported". The legend gains a `contexts` / `metadata` line only when the set
  is in the file. This is why the schema went to **v7**.
- The columns are read only when asked for (`''` otherwise): the context is a
  `context_blobs` lookup per row, and neither column is small.
- Empty values are dropped, as everywhere in this file.
- `tags_are_exported_only_when_asked_and_contexts_only_where_they_change`
  pins all of the above.
- The hidden-metadata rules in Settings are not applied: they are display
  only (`docs/search.md` → "Hidden metadata").

## Content: Share Content → Export for AI

The Content side has its own export, built entirely in the renderer
(`buildContentAiExport`): the content export is already in memory, so there is
no query to run and nothing for Rust to do beyond the save dialog
(`save_export_text`, which gained `jsonl`).

- **It exports `getExportItemsForCurrentView()`** — the Share Content list, so
  the tab's search and filters, minus the modal's filter box and the rows
  removed by hand. It is a button in that modal's footer for that reason: the
  modal is where the set is shown and refined, and an export that took a
  different set than the one on screen would be the drift Share Content was
  rebuilt to prevent.
- **Two formats, chosen in a small modal before the dialog opens** (the dialog
  has one filter per call): Markdown for pasting into a chat, JSON Lines for a
  script. Both carry the same header — `schema_version`, counts,
  `search_context` (query, pill, toggles incl. `include_referenced_articles`,
  context/metadata filters, the Share filter and the removed count) and a
  `legend` — once, as the conversation export does.
- **Every item is written whole**: an Article's questions, resolved entities
  (`getEntityForChip`, the card's rule), every Response with `default`, its
  `context`, `unreachable` and metadata, and its routes; a Dialog's nodes with
  their Responses, routes and `next` steps (`user_says`, `fallback`, `jump`,
  `always`, `condition`). Response text goes through `stripDisplay`, so links
  read `[label](url)` and variables `[name]`.
- **A reference node says `shows_article: "qa-N — title"` and is not
  inlined** — the same rule as the search: the Article is not the Dialog's
  content, and it is its own record when it is in the set.
- **`links_to` gathers an item's links in one list** beside its url, when
  Share Content's *Linked content* is on: the same `item.links` the rows and
  copies show — `to`, `kind`, `name`, `contextual`, `from_nodes`. The routes
  and `shows_article` lines still say it node by node; `links_to` is the
  answer to "where does this lead" without reading every node. Markdown
  writes it as a **Links to** list. With *Complete overview* the same place holds
  `linked_from` instead — `from` (`qa-N` or a node's `dn-D-N`), `kind`
  (`article` · `dialog_node`), `name`, `contextual` — written as **Linked
  from**. `search_context.linked_content` says which ("matching only" ·
  "complete overview"). Adding the key did not bump `CONTENT_AI_SCHEMA_VERSION`: absent keys
  already mean "no value".
- `_aiPrune` drops empty values, so an absent key means "no value" and the
  legend says so.
