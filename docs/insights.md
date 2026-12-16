# Insights

Reading a conversation search as distributions: the chooser, the two units, the charts and the copy formats.

_Split out of `CLAUDE.md`. Read this before changing anything it covers._

---

The Conversations view answers "which conversations match?", fifty rows at a
time. **Insights** answers "what is in all of them?" — the same result set read
as distributions. Every one of its reads takes the *same* `GetSessionsArgs` as
`get_sessions`, and the renderer passes `lastConvSearchArgs`, so the headline
count and the count above the session list are the same number by construction;
there is no second notion of "the current results" that can drift.

It **opens on a chooser and reads nothing** until asked — see `The chooser`.
What it then reads comes back in two reads, reuses a result set it has already
resolved, and can be stopped part-way — see `Why it is two reads, not one`,
`The result set is resolved once, not once per read`, and `Cancelling`.

It is called **Insights**, not Analytics — "Analytics API" already names the
import source, and reusing the word would make two unrelated things share a name.

## The two readings

One result set, two units, chosen by the header's segmented control:
**Conversations** (the default) and **Interactions**.

A conversation is several turns and a search usually matches one of them, so
counting conversations was really answering *"at what hour did conversations
containing a match start?"*. Counting the matching turns themselves is a
different — often sharper — question, and the two must never be mistaken for
each other. That is the whole design constraint here.

- **The unit is a reading of one result set, never a second filter.**
  `session_count` is identical in both, which
  `the_interactions_unit_counts_matching_turns_not_the_conversations_holding_them`
  asserts. The sidebar's count stays the headline count in conversations mode
  and stays visible as its own tile in interactions mode.
- **The matching turns come from the search's own relation, before it is
  collapsed.** `build_session_filter_query` already produced
  `(session_uuid, match_log_id)` per matching interaction and then threw all but
  one away with `MIN(match_log_id) GROUP BY session_uuid`. `SessionFilterQuery.
  match_rows` carries the pre-collapse relation; nothing on the hot search path
  changed, and the same positional parameters are simply referenced twice.
  A feedback or recognition pill with no query narrows turns too — their CTEs
  are already exactly "the rows that satisfied it".
- **With no query and no pill, every interaction is a match**, and
  `matches_are_narrowed` is false so the labelling stops saying "matching". The
  mode is still worth having there — it counts interactions instead of
  conversations — but claiming a turn was singled out would be a lie.
- **`insight_matches` is `log_id`-keyed with `INSERT OR IGNORE`.** Several OR
  groups of one search can match the same row; the primary key dedupes it
  instead of counting it twice. It is only built in interactions mode, and
  dropped with `insight_sessions` at the end of the call.
- **`IS_GENAI_ROW` / `IS_ZERO_RECOG_ROW` / `IS_SCORED_ROW` are written once**
  and mirror `session_summary_insert_sql`. Two spellings of "is this turn a
  zero-recognition turn?" is exactly how a tile and a chart on one screen come
  to disagree about the same rows.
- **`insWords(d)` is the single source of the nouns.** Every card note, tooltip,
  table header, tile label, hero label and both exports read `noun`/`subject`
  from it, so a chart drawn in one reading and labelled in the other is not
  expressible. `every card, tile and tooltip in one reading names that reading`
  pins it, and the copied TSV's column header names the unit too — a bare number
  in a spreadsheet cell has no other way to say which reading it came from.
- **Switching never re-derives — but it does not re-read either.** Nearly every
  aggregate is a different query in the other reading, and deriving one reading
  from the other in the renderer is precisely how a chart and its own label come
  to disagree. That rule is untouched. What changed is that the answer to the
  reading you switched *away* from does not go stale while you look at the
  other one, so it is kept — see `Switching the unit is a redraw`. `insLoadSeq`
  still discards a stale answer if the user toggles twice quickly.
- **The selected Context/Metadata key survives the switch**, so the two readings
  of one key can be compared in two clicks.

**One card is conversation-only, and the body says so rather than hiding it.**
*Opening questions* — a property of the conversation with no per-turn reading at
all. *Feedback* used to be the second: it was read from per-conversation flags,
and a per-turn reading of those would have said "43% of my matching turns got a
thumbs down" when it was 43% of their conversations. It is counted per answer
now (see `Feedback, per answer`), which is a per-turn fact, so it reads in both.

**One card keeps its own unit in both readings.** *Conversation length* bins
conversations either way; what changes is what is being binned — every turn, or
only the matching ones — so it is retitled *"Matching interactions per
conversation"* rather than dropped, and its note and tooltips say "conversations"
so its axis can never be read as the toggle's unit.

**Context and metadata are recorded per conversation, not per turn**
(`context_index`/`metadata_index` are keyed by `session_uuid` with no `log_id`),
so in interactions mode a turn is counted under the value *its conversation*
carried. There is no per-turn context to count instead; the card's note says so
in those words, which is the difference between a caveat and a wrong number.

## Reading this in your own timezone

The database stores naive UTC by design. Everything on this screen used to be
read that way too, while the session list and the chat bubbles beside it were
formatted in a hardcoded `Europe/Amsterdam` — so one timestamp appeared on two
different days either side of midnight, in one window.

There is now **one display timezone** (`cm-display-timezone`, `""` meaning
follow the system), and it drives the chat and session timestamps, the Insights
day and hour buckets, the conversation date filter, Analysis, and — since they
became local too — the Import and Stored data calendars (`docs/import.md` →
"Calendars are in your timezone; storage and requests are UTC").

**It is named as a clock, with its offset** (`insZoneTimeLabel`): "Amsterdam
time (UTC+2)", never "Days in Amsterdam", which read like a place. The offset is
the one over the span shown — a range across a DST change carries both,
"UTC+1/+2" — so it is never the fixed offset that is wrong half the year.
`insZoneLabel` stays the bare place name, and the test that pins it still holds.

**The timezone never crosses the bridge, and no SQL mentions one.** The backend
returns `day_hours`: one row per UTC day per UTC hour. `insTimeSeries` folds it
into the day series, the hour histogram and the heatmap, shifting each cell by
its own offset.

- **It cannot be done in SQL.** The bundled SQLite has `'utc'` and `'localtime'`
  and no IANA zones at all, and `'localtime'` is the *host's* zone, which is the
  chosen one only by coincidence.
- **A fixed `±HH:MM` offset is wrong for exactly the query it would serve.**
  Volume's whole point is weeks to a year, and one offset applied across a DST
  boundary puts half the rows in the wrong hour — silently, plausibly, and with
  nothing on the chart to show it. `a spring-forward day loses its missing hour`
  and `an autumn-back day counts the hour that happened twice` pin both ends.
- **It costs a query rather than adding one.** `by_day` and `hour_weekday` were
  two statements; they are one `GROUP BY substr(ts,1,10), substr(ts,12,2)` with
  no `strftime` at all. Measured with `perf::insights_cost` against a real
  149,761-interaction / 18,337-conversation database, best-of-three per phase:

  | | `by_day` + `hour_weekday` | `day_hours` |
  | --- | --- | --- |
  | no filter, conversations | 9.0 ms | **5.6 ms** |
  | no filter, interactions | 135.4 ms | **66.5 ms** |
  | a search term, conversations | 0.9 ms | **0.5 ms** |
  | a search term, interactions | 24.3 ms | **14.0 ms** |
  | zero-recognition pill, conversations | 0.9 ms | **0.6 ms** |
  | zero-recognition pill, interactions | 24.7 ms | **14.5 ms** |

  Roughly half in every case. **Only this phase is comparable between the two
  runs** — untouched phases swung 4-6x in both directions across them
  (`headline` 1516 ms against 260 ms, `recognition_types` 166 ms against
  656 ms), so the harness's `all` and `one section` totals say nothing here.
  That is the noise the harness takes best-of-three to survive, and the reason
  a claim about this change has to be made per phase. A year is 366 rows of 24 numbers, ~40 KB — an order of
  magnitude less than the dashboard copy already puts on the clipboard, where
  one object per hour would repeat the date 8,784 times.
- **The offset is resolved per `(zone, day)`, not per bucket.** It is read at
  `00:00Z` and `23:00Z`, and on the 363 days a year those agree every hour of
  the day reuses the answer. A full year costs ~750 `formatToParts` calls.
- **The shifted instant is read back with `getUTC*` only.** The offset has
  already been applied; a second host-local shift on top of it is exactly the
  bug `docs/import.md` warns about.
- **The badge names a city, never an offset.** `timeZoneName: "short"` yields
  `GMT+2` half the year and `GMT+1` the other half, and a chart aggregating a
  year has no single correct offset to print.
- **The date filter's bounds are shifted in the renderer, never in SQL.**
  `build_session_filter_query` still compares `s.last_ts >= ?` against a bare
  column, which is what makes it an `idx_timestamp` range scan; wrapping the
  column would make the predicate non-sargable *and* still could not express a
  zone. `insZoneStampToUtc` resolves in two passes — guess at the naive instant,
  re-read at the corrected one — so a bound landing on a clock change takes the
  offset in force *at the bound*.
  - `insZoneDayOf` is its inverse, and is why the dates chip can still name the
    day that was clicked after the bound has been shifted off it.
  - The picker's `convDateMin`/`convDateMax` are widened by a day at each end,
    because they arrive as UTC days. Widening is the safe direction: a pickable
    day with nothing in it returns nothing, where narrowing makes a day that
    does have data unselectable.
  - **The timezone is deliberately not in `GetSessionsArgs`.**
    `insight_scope_sig` is `serde_json::to_string(args)`, so a field there would
    drop the resolved result set — re-running an FTS match and an entity scan to
    answer a question about *display*. `date_from`/`date_to` do change value and
    are already in the fingerprint, which is right: a different bound is a
    different result set.
- **The hour axis says `Hour (Amsterdam)`, and that is a label rather than a
  disclaimer.** A copied chart image is an SVG on its own in someone's email
  with no header above it, and an axis reading `09` with nothing to say what
  that means is ambiguous in a way a date is not. The copied table's column
  header follows it for the same reason.
- **Both exports keep one line each** — the report's own header and footer —
  since neither travels with the badge.
- `the timezone is a header badge, not a caption on every chart` asserts it over
  every real card in both readings, and asserts the hour axis still names the
  zone it was drawn in, so it cannot pass by the disclaimer having been deleted
  outright.

## The Context and Metadata key picker

Around forty keys of each on a real export. As a chip per key that was four
wrapped rows of buttons standing between the section heading and its only chart
— so the chart the section exists for started below the fold.

One button naming the current key, with the rest behind `#insKeyPop`: a
searchable list where each row carries the key's coverage **and** its distinct
value count, because a key set on four conversations and a key with eight
hundred values are both dead ends and neither is visible from a name.

- **Bounded by `#insBody`, not by the window**, and that is the rule rather than
  a refinement. At a fixed height it flipped above a button in the lower half of
  the modal and came down over the header — on top of Copy dashboard and the
  close button, which it must never cover. The body's rect is also a real rect
  in the moments when `window.innerHeight` reads 0.
- **It opens downward unless there is an actual shortage of room**, and its
  height follows the space available down to `INS_KEYPOP_MIN_H`.
- **It closes on scroll rather than following the button.** Unlike the
  message-metadata bubble this is a menu, not an annotation of the thing it
  points at, so there is nothing to keep it beside.
- **`.ins-keypop[hidden]` needs its own rule** — `display: flex` beats the
  `hidden` attribute's UA `display: none`, so without it the popover floats over
  the charts from the moment the modal opens.
- Escape closes the picker before the modal, so one press dismisses one thing.

## The screen it is given

Insights is deliberately the largest surface in the app —
`min(2100px, 97vw)` × `96vh`, where every other modal is sized to its content.
Sixteen charts at a fixed 480px each: every 480px of width is another column and
every 100px of height is another chart row read without scrolling, so capping it
at a comfortable dialog size spent the window on backdrop.

**The section headings are sticky, and making that work is one rule about the
scroll container, not a style choice.** `.ins-body` carries **no top padding**,
because WebKit resolves a sticky `top: 0` against the scrollport's *content*
box: a `padding-top` parks the stuck heading that far down the pane and leaves a
band above it that the cards scroll through in full view — a strip of chart
above the heading with nothing to explain it. Measured at exactly the 16px the
padding was, with 4 of 9 probe points across the pane hitting a card. The space
now lives on `.ins-tiles` instead.

The heading is **full-bleed** to match: negative side margins carry its opaque
background out over the body's side padding, so nothing can pass beside it
either. With both, every probe point from the top of the scrollport down to the
heading's bottom hits the heading, at every scroll position.

## Why the charts are hand-built SVG

Because the deliverable is a picture on someone's clipboard, not a picture on
this screen. A charting library draws to a canvas or to DOM wired to a
stylesheet; either way, getting a clean 2× PNG out means re-rendering it
somewhere else and hoping it matches. An SVG string with every colour, size and
font written into the attributes **is** the export: rasterising it is
`new Image()` plus `drawImage`, and the same builder can be asked for the
*light* variant an email actually wants without touching the one on screen. It
also satisfies the vendored/offline rule trivially.

- **`insRenderChart(spec, theme)` is the only entry point**, so a card can be
  asked for its screen form and its export form by changing one argument.
  `insColumnChart` / `insBarChart` / `insStackChart` / `insHeatmap` /
  `insAreaChart` are pure string builders with no DOM access, which is what lets
  `frontend/tests/insights.test.js` run them under Node.
- **No mark carries a class, and no chart references anything external.** That
  is the property the whole copy feature rests on: a chart that needs a
  stylesheet renders as a blank box inside an `<img>`, and it does so only after
  it has been pasted somewhere. `an exported chart depends on nothing outside
  itself` asserts it — no `class=`, no `<style>`, no `url(`/`href=`, a colour on
  every element and a font on every `<text>`.
- **`INS_FONT` is deliberately not the app's `-apple-system` stack.** An exported
  SVG is rasterised inside an `<img>`, where the font resolves against whatever
  the renderer can see, and the PNG then lands on machines that are not this one.
  Helvetica and Arial resolve everywhere.
- **Text is measured before it is drawn** (`insTextWidth` / `insFitText`, an
  average-glyph-width estimate). A clipped label is worse than a shorter one —
  `Stoppen_Faciliteitenkaart` and `Stoppen_Faciliteitenpas` differ in exactly the
  part that gets cut. Long labels get an ellipsis, and the full text stays in the
  tooltip and the copied table. The bar chart's tip-label gutter is measured from
  the widest label it will actually draw: `3,140 · 50%` is half again as wide as
  `3,140`, and a fixed reservation put the longest one past the right edge, where
  nothing crops it — it is simply gone.
- **`assertInsideCanvas` runs over every real card**, marks and labels alike.

## The two palettes

Two themes, not one flipped. `INS_THEME_EXPORT` is the one that matters most: a
dark-surfaced chart pasted into Gmail is a black box in the middle of a white
message. Both were validated as categorical/sequential sets against the surface
they are actually drawn on (`#21253a` on screen, `#ffffff` in an email) — every
mark clears 3:1, and the four status steps are the reserved good→critical scale,
never used for series identity.

- **Almost every chart here is one series**, so it takes the single accent hue.
  Colouring nominal bars by their value would spend the identity channel
  re-encoding what bar length already shows.
- **Recognition bands wear status colours** (`Zero` → critical, `Under 40%` →
  serious, `40–69%` → warning, `70–100%` → good) because the band *means*
  good-to-bad, and each one carries its label.
- **The heatmap is sequential — one hue, light→dark — and `ramp[0]` is a bare
  tint off the surface, not the surface itself.** An hour with nothing in it has
  to read as empty *and* still be a cell, or the grid dissolves wherever the data
  is quiet and "no conversations" becomes indistinguishable from "no square
  here". It is deliberately un-blue so it can never be read as the bottom of the
  value scale, and the scale legend keys it along with every other step.

## Insights settings

A gear button in the Insights header opens `#insSettingsModal`: the export
palette, the export language, labels, caption parts and each card's chart type,
with a live sample on the right drawn exactly as an export would be. It is not
in the app's Settings because none of it applies anywhere else, and the sample
only makes sense next to the dashboard it previews. Every control commits on
change and redraws the dashboard behind the modal.

### The palette is chosen, the rest of the theme is derived

`cm-insights-export-palette` holds a background, a text colour, an ordered list
of up to eight accents and the three status colours. `insExportTheme()` derives
everything else — gridlines, axis, secondary ink, the weekend wash, the heatmap
ramp — by mixing those, so a dark brand background produces light gridlines
without anyone choosing them.

- **The default palette returns `INS_THEME_EXPORT` itself**, not a derivation
  that is only close to it. The hand-tuned steps are validated; a near miss
  would have moved every existing export the day this shipped.
- **Colours are parsed by the browser.** `insParseColor` sets a sentinel on a
  canvas context's `fillStyle`, then the typed value, and reads back what
  survived — so `#abc`, `rgb()`, `hsl()`, `12, 34, 56` and colour names all
  work, and anything else is rejected with a red border instead of stored.
- **Accents reorder by a mousemove loop, never HTML5 drag** (see "The
  arrangement" for why the native gesture cannot work here), plus ← → buttons.
  The target is the chip whose centre is nearest the pointer, because the chips
  wrap and a one-axis rule picks the wrong one on the second line.
- **Every colour a spec carries is a token** (`"good"`, `"critical"`,
  `"surface"`), resolved by the builder against the palette it draws in. Before
  this, `insFeedbackSpec` and the recognition card resolved colours at build
  time — in the *screen* palette — and those hex values rode into every export.
  Harmless while the two palettes shared status hues; a custom palette would
  simply not have recoloured them. `a custom export palette recolours every
  mark, and leaks nothing from the screen` pins it.
- The emailed report's inline colours come from the same theme.
- **The pipette beside every colour samples the whole screen**, so a brand
  colour can be taken from a logo in any other window. One button, two routes:
  Windows runs WebView2, which is Chromium and has the `EyeDropper` API, so the
  renderer samples by itself; WKWebView on macOS has no `EyeDropper`, so there
  the button calls `pick_screen_color`, which opens AppKit's `NSColorSampler`
  (`src-tauri/src/screen_color.rs`) — the system Colours panel's own loupe,
  needing no Screen Recording permission. The colour is converted to sRGB
  before it becomes hex, because on a P3 display the sampler answers in the
  display's space. Esc is a cancel on both routes and changes nothing. One pick
  at a time, in the renderer and in Rust.
- **After every macOS pick, the app checks the sampler actually left.** On
  macOS 27.0 a pick from this app delivered its colour and then left the
  system's `ColorSampler.xpc` overlay up: a full-screen window that swallowed
  every click, hover and scroll on the Mac — even after the app quit — until
  that helper was killed. TextEdit's pipette on the same machine closes
  cleanly; the cause was not found. So `rescue_stuck_overlay` reads the
  on-screen window list 0.6 s and 1.5 s after the handler, and if windows owned
  by `ColorSampler` are still there it ends that helper (never this app, never
  pid 1) and logs a warning. launchd starts it again on the next pick.
  With the sampler held in `ACTIVE` for the whole session, a pick by hand has
  since closed on its own without the rescue firing, so the rescue is a safety
  net, not the fix — but whether holding the sampler is what fixed it is not
  proven. Two things are: `tauri dev` restarting the app mid-pick (any Rust
  edit does it) orphans the overlay beyond any rescue, and synthetic clicks
  cannot test any of this — in a plain AppKit program they did not reliably
  complete a pick either, so it is checked by hand.
- **The modal's body scrolls, not the box.** It is a flex column with the body
  `overflow-y: auto; min-height: 0`; without that the `90vh` cap let the
  controls spill below the window, where the fixed overlay could not reach
  them. The export modal has the same rule.

### Export language

English, German or Dutch, for exports only (`cm-insights-export-lang`). The
screen stays English.

- **The English phrase is the key** (`insT("Conversations per day")`), so an
  untranslated phrase degrades to English rather than to a key name, and the
  code still reads as its text. Dynamic phrases carry `{slots}`, and
  `every translated phrase exists in both languages` checks that German and
  Dutch cover the same phrases and keep every slot.
- **An export builds its cards again in its language** (`insWithLang(lang, …)`
  around `insBuildCards`) rather than translating the screen's cards. That is
  what keeps a label that doubles as a key working: the recognition band's
  status tone is decided from `Zero` before the label becomes `Null`.
- **`insWithLang` must never span an `await`** — the language is module state,
  and whatever the event loop ran next would render in German. The HTML report
  resolves every string up front and passes `lang` to `insT` explicitly.
- Numbers, percentages, weekdays and month names follow the language
  (`1.284`, `8,2 %`, `Mo`).

### Labels and chart types

`cm-insights-export-options` holds how labels read — date format, hour format,
day-of-week on day ticks, weekend shading, values on marks — plus the caption
parts. **These apply on screen as well**: they are how the data is presented,
not a property of one file.

`cm-insights-chart-types` holds a kind per card id. `INS_CHART_KINDS` lists
what each card may take, and only honest forms are offered: a line needs an
ordered axis (days, hours), a donut or 100% bar needs parts of one whole. The
heatmap and the Segments table are what they are.

- **A donut or 100% bar folds past eight parts into one counted "Other (N)"**
  (`insFoldSlices`). Past eight the colours stop being tellable apart. An ordered
  scale that fits keeps its order.
- **Bars turned into columns tilt their names**, or a name under a column is cut
  to a few letters. A tilted first label hangs left of its column, so
  `insColumnChart` widens its left padding for it; `assertInsideCanvas` measures
  a rotated label by its horizontal extent (length × cos 40°).

## Numbers that had to be got right

- **A GenAI answer is logged in one of two ways, and both count.** A question
  the recognizer hands to GenAI is a `QA` row with `recognition_type =
  'GenerativeAI'`; a follow-up asked inside the GenAI conversation is a row of
  its own, `main_interaction_type = 'GenerativeAI'`, that never passes the
  recognizer and has **no** recognition type (933 and 910 of them on the
  reference database). *How the answer was found* used to count only rows with
  a recognition type, so it dropped the second kind and showed GenAI at 3.3% of
  typed questions where it was 6.3%; it now files a `GenerativeAI` row under
  GenerativeAI. Dialog steps and FAQ clicks are choices, not typed questions,
  and stay out of that chart. **The GenAI tile is that bar's own share** —
  `genai_answers / typed_questions`, taken from the same grouped read
  (fetched in full, then cut to the top N for the chart) — so the headline and
  the chart show one GenAI percentage. It used to be the share of
  conversations with any GenAI answer (5.7% beside the chart's 6.3%, which read
  as a contradiction); that conversation count survives as the tile's sub-line.
  Read with Quality, so without it there is no GenAI tile rather than a 0%.
  The chart's percentages are out of `typed_questions` in **both** readings: in
  the interactions reading they used to be out of every matching answer, which
  put the GenAI bar at 1.7% beside the tile's 6.3%.
- **Feedback, per answer.** What people report is two numbers: the share of
  the ratings that was positive, and the share of the answers that got a rating.
  Both are about answers, so the Feedback card, its note and the two tiles
  (*Positive feedback*, *Answers rated*) are counted per answer
  (`answer_count`, `rated_answers`, `positive_answers`, read with Quality).
  - **A rating is never stored on the answer.** In the Interaction Log it is an
    interaction of its own, type `Feedback`, naming the answer through
    `feedback_info.originatingInteractionId` — on the reference database all
    3,325 ratings were, one per answer, never an answer rated both ways. An
    answer counts as rated exactly when a rating names it; an older row with the
    score on the answer itself is its own origin. Ratings are gathered from the
    matched *conversations*, because a rating is rarely the turn a search
    matched, then met against the answers of the reading.
  - **What an answer is** is `IS_ANSWER_ROW`: every row but `Feedback`, `Event`
    and `LinkClick`. The rating rows are not answers, and neither are the
    `Event` rows — the greeting and `show_feedback`, the bot asking for the
    rating. Counting them would put the ratings, and the prompts asking for
    them, in the denominator of "how many answers were rated".
  - **The bar is the rated answers only**, so its green share *is* the
    positive percentage. Unrated answers are not a slice of it: the positive
    share would otherwise shrink every time fewer people bothered to rate. How
    many were rated is in the note and its own tile, where ~3% is a number
    rather than a sliver.
  - **Nothing rated is a dash, never `0%`**, and with Quality not read there
    are no feedback tiles at all rather than a false zero.
  - **`IN (SELECT …)`, not a join.** Nothing indexes `interaction_uuid`; the
    `LEFT JOIN` this was first written as re-searched the ratings per answer and
    took 10.8 s of an 11.2 s read on the 120k bench. The materialized `IN` list
    is ~90–100 ms.
  - The per-conversation flags (`has_pos_feedback`, `has_neg_feedback`,
    `mixed_feedback_sessions`) still exist — the conversation list's feedback
    pills filter on them — and the payload still carries their sums, which the
    dashboard no longer draws.
- **A tag value's share is of the conversations that set the key** (`withKey`),
  not of the whole result. Against the whole result every value of a rarely-set
  key reads as negligible, which is a statement about the key rather than about
  the value. The note states the remainder that never set it.
- **There is deliberately no "Other" bar on a tag chart.** It looks like the
  obvious completion of the chart and it cannot be computed: `context_index` is
  keyed by `(name, value, session_uuid)`, so a conversation whose context changed
  mid-way contributes to two values while counting once toward `withKey` —
  `withKey − shown` then goes *negative*. Found against the real Interaction Log,
  not imagined. How many values were folded away goes in the note, and where the
  bars do add up to more than their denominator the note says so.
- **The weekend is drawn, because nothing in the data says where it is.**
  "Why is Tuesday always low?" cannot be asked of a day series whose days are
  anonymous, and counting columns from a `06-01` tick to find out is not
  reading a chart. `insWeekdayOf` derives it from the `YYYY-MM-DD` label with
  `Date.UTC`, so no host-local offset can turn a Sunday into a Saturday.
  - **A wash behind the column, not a colour on it.** Colouring the bar would
    spend the identity channel on something bar length already shows, and would
    collide with the status scale. The band is a bare tint off the surface —
    the same discipline as `ramp[0]` — and the tick goes to `ink2`.
  - **A datum names a palette token (`"weekend"`), never a colour.** One spec
    object is drawn twice: `insCardHtml` renders it on `#21253a` and
    `insChartCanvas` re-renders *the same object* on `#ffffff`. `insToneOf`
    resolves the name per palette. `insRecogColor`'s literals get away with it
    only because the status hues are deliberately identical in both.
  - **Bands stop at 120 days.** Past that a wash every five pixels is a texture
    over the whole plot, saying less than no band would.
  - **The band and the tick colour both vanish into a spreadsheet**, so the day
    series carries a `Weekday` column in its table twin, and the tooltip names
    the day. `INS_WEEKDAYS` is a constant, not `toLocaleDateString`: two copies
    of one export must not disagree because their readers have different
    locales.
  - **The heatmap needs none of it** — its rows are already named — but it
    still marks where the working week ends: a rule through the label gutter
    above Saturday, and `ink` on the two weekend labels. `ink2` against `muted`
    is three steps, which does not survive the speed at which a row label is
    read.
- **Missing days are filled with zeros.** The query returns only days that have
  conversations, so a quiet week would close up and read as uninterrupted
  activity at a steady rate. `insFillDays` is string arithmetic over the calendar
  dates the buckets were shifted into — no `Date` read with a local offset can
  creep in, which is the discipline that must not be relaxed now that those
  dates are no longer UTC.
- **The heatmap week starts on Monday.** The weekday is now a property of the
  *shifted* day, so it is derived in the renderer from the day key —
  `(getUTCDay() + 6) % 7` — and `strftime('%w')` is gone from the query
  entirely. `the heatmap week still starts on Monday after the shift` pins it.
- **Hours are read as a substring of the stored timestamp**, not through
  `strftime`. The database stores naive UTC by design, so the substring *is* the
  UTC hour and no timezone can be applied to it *in the query*. The invariant
  survives the display timezone, in a different place: the backend still knows
  only UTC, and `insTimeSeries` is the single thing in the stack that knows a
  zone — see `Reading this in your own timezone`.
- **A recognition band is the conversation's worst scored turn**, the same
  measure the Low % and Zero % pills filter on, so a chart and a pill on one
  screen cannot disagree about the same conversation. In the interactions
  reading there is no worst-of to take — the score on the row *is* the answer,
  which is the sharper reading of the two.
- **A card with no data is not rendered.** An axis with no marks reads as a
  rendering fault, not as an empty result.
- **Every tooltip ends in a counted noun** via `insPlural` — `1 conversations`
  reads as a bug in the number rather than in the sentence.

## The Content charts point at what they name

`qa-1234` is an identifier, not an answer to "which Article?" — and the four
"what answered" charts were fifteen bars of them each. The identifiers are
already in the payload, embedded in the bucket label, so nothing new is read:
the label is parsed, looked up in the content export's own maps, and the
resolved name goes into the tooltip while the bar gains a destination.

- **Parsing is split from lookup, and only the parsing is pinned.**
  `insParseContentLabel` is pure — no maps, no DOM — because it is the fragile
  half: `dn-` prefixes a Dialog node and `qa-` an Article, and reading one as
  the other still produces a plausible number. `a bucket label is parsed as the
  thing it actually names` asserts both directions, and that the backend's
  `(unnamed)` / `(unknown)` fallbacks resolve to nothing at all.
- **It is the same parsing the chat bubble already does.** Two readings of
  `dn-` is how one view comes to link somewhere another does not.
- **The maps are reached through `insContentMaps()`, not referenced directly.**
  The Insights block is evaluated on its own under Node, where those globals do
  not exist — and "no content export is loaded" is the same answer, which is the
  normal case when the app is used for conversations alone. A bar that does not
  resolve keeps its bare id and is simply not clickable; it never claims a name
  it does not have.
- **A Dialog id is looked up in both maps**, so a Transactional Dialog gets its
  own destination rather than a dead link into `/dialogs/`.
- **`data-ins-nav` is emitted only under `INS_THEME_SCREEN`.** In an exported
  SVG it would be inert inside an `<img>` and dead weight in a file, and
  `an exported chart depends on nothing outside itself` is easier to keep true
  the fewer things the picture carries. `a destination is drawn for the screen
  and never for an export` pins both halves.
- **One delegated `click` on `#insBody`**, beside the tooltip listener — a
  Content section is four charts of fifteen bars. Following one closes Insights
  and uses the same cross-view idiom the chat bubbles do, `_navReturnView`
  included, so the way back is where it was.

## Exporting

Six forms, all of them the point of the feature rather than a convenience on
the end of it. Two buttons per card became one **Export** button and a modal,
because the useful forms outnumber the room on a card head: a chart is wanted
as a picture, as a vector and as numbers, and any of those may need to be a
file rather than a clipboard write.

- **Scope is the first control in the body** — *This chart* / *Whole dashboard*
  — and that is what keeps the per-card path unconfusing: it never shows a
  dashboard option above the thing that was clicked. The header's Export button
  simply opens the same modal on the other scope.
- **The modal is a sibling of the Insights overlay, not a child.** Nested, the
  Insights backdrop handler and its `.modal-box` transform rules would both
  apply to it as well. `z-index: 420` puts it above the overlay (100) and the
  key picker (410), and below `.import-toast` (500) — the toast has to stay
  visible, because it is what reports a copy having succeeded.
- **Escape extends the existing chain rather than adding a listener.** A second
  `keydown` registered after the Insights one fires *after* it, so Escape would
  close Insights and only then reach a modal that had gone with it. The order is
  key picker → export modal → Insights.
- **SVG goes on the clipboard as *source*, and the button says so.**
  `ClipboardItem` takes `image/png`, `text/plain` and `text/html` and nothing
  else reliably. Saying it on the button is the difference between a feature and
  a bug report.
- **A live preview in the export palette**, so the caption toggle is
  trustworthy: it shows the picture that will actually leave.

### The caption

An exported chart travels alone. A bar reading 43% is alarming or unremarkable
entirely depending on what was searched for, and the header saying so is on a
screen the recipient never saw. One checkbox turns it on or off; which *parts* it
carries (title, note, search, unit, timezone) are chosen in Insights settings,
because a caption going into a slide under its own title wants to drop that
title, and a report going to one team wants to drop the search it already knows.

- **SVG text inside the picture, never HTML around it.** The property this whole
  feature rests on is that a chart depends on nothing outside itself; a caption
  in a stylesheet renders as a blank box, and only after it has been pasted.
- **Absolute coordinates, no `<g transform>`.** `assertInsideCanvas` reads
  absolute `x`/`y` off each mark, and coordinates inside a translated group
  would be measured against the wrong origin.
- **Below the chart, so nothing existing moves.** Every builder lays out from
  `padT`, `plotH` and its row count and never from `h`, so `spec.padBottom`
  simply leaves surface at the bottom — and `insOpen` paints the full height
  from the start, so there is no seam. `a caption grows the chart instead of
  drawing over it` asserts that no mark's `y` changed.
- **The trailing `</svg>` is trimmed and re-closed.** Deterministic, because
  every builder ends with exactly `+ "</svg>"` — which `every chart builder
  closes its own tag exactly once` pins rather than leaving to a comment.
- **Bounded at `INS_CAP_MAX_LINES` per entry and `INS_CAP_MAX_ROWS` overall.**
  A context value can be arbitrarily long, and a caption that grew a chart by
  forty rows would *be* the export. A word too long to wrap is ellipsised
  through `insFitText`, the same rule every label here follows.
- **Built through `insSearchSummary`**, so a captioned chart and a pasted report
  cannot describe different slices — but it prints `c.value`, the trimmed form,
  where the reports print `c.title || c.value`. A caption is read by a person
  looking at a picture and wants the day; the exact bound is a fact about the
  query and belongs in the report.

### Saving to a file

`save_export_text` and `save_export_bytes` sit beside `save_collection_export`,
which is now a one-line wrapper over the same body — two independent
implementations of "open a dialog, force the extension, write" is exactly how
the forced extension comes to differ between them.

- **An unknown format is an error before the dialog opens, never a default.** A
  typo'd format silently writing a `.json` is corruption with a success toast
  over it. `every_export_format_forces_its_own_extension` also pins that no two
  formats claim one extension.
- **PNG bytes cross the bridge as a plain number array**, which serde takes as
  `Vec<u8>`. A 2x chart is 60-150 KB on a user-initiated save; a base64 crate is
  more code and more risk, and a raw-body `Request` cannot carry the filename
  alongside the bytes.
- **Outside Tauri a Save resolves as cancelled rather than throwing**, so the
  modal stays usable for everything that goes to the clipboard.

### The forms themselves

- **`ClipboardItem` is handed a *promise*, never a resolved blob.** WebKit ties
  clipboard writes to the user gesture that started them, and rasterising an
  image outlives a gesture. Constructing the item synchronously in the click
  handler and letting it resolve afterwards is the only form that works in both
  engines.
- **PNG** re-renders the card in `INS_THEME_EXPORT` at 2× — to the clipboard or
  to a file. An image cannot degrade to text, but the numbers can, so a refused
  clipboard write falls back to the chart's table.
- **The table twins are three, not one.** `insChartTsv` is the original and
  pastes into Excel as cells; `insChartCsv` is *not* a tab-to-comma replace,
  because a label containing a comma — `Stoppen, Faciliteitenkaart` is a real
  one — has to be quoted where the tab-separated form never needed to be;
  `insChartMarkdown` escapes `|`, since a pipe inside a cell would end it.
  Every value on this dashboard is reachable without looking at a colour, and
  `every chart has a table twin carrying all of its values` asserts exactly
  that, per card.
- **The dashboard report** writes `text/html` *and* `text/plain`: the HTML carries the
  tiles as a table and every chart as an embedded PNG data URI (measured at
  ~620 KB over 16 charts, built in ~100 ms), the plain text carries every number
  for Slack and for anything that refuses HTML. Mail clients strip `<style>`
  blocks and classes, so every element is styled inline and the layout is
  tables. Both builders take an optional card list, defaulting to everything
  rendered — which is how the modal's section checkboxes narrow them without a
  second builder. The caption does not apply
  here and the modal says so rather than showing a disabled control: the report
  already prints each title and note beside its chart.
- **The progress toast only appears once the work has genuinely been slow**
  (`LOADING_SHOW_DELAY_MS`, the same threshold as `gateLoading`). Sixteen charts
  rasterise in about a tenth of a second, and a toast replaced by the success
  toast inside that window is the flicker every other loading affordance in this
  file exists to avoid.
- **The dates chip names days; the exact bounds are one hover away.** The
  picker always sends `T00:00:00` and `T23:59:59` — the boundaries of the days
  that were clicked, and so the one part of that chip carrying no information,
  twenty-two characters of it in a chip that ellipsises at 340px. `insDayOf` is
  a slice and never `new Date`: those strings are compared to the stored
  timestamp *as strings*, and parsing one into an instant to format it back out
  is how a bound comes to name a different day than the query used. Both reports
  print `c.title || c.value`, since neither travels with a hover.
- **The search description is not decoration.** "43% thumbs down" is alarming or
  unremarkable depending entirely on what was searched for, so `insSearchSummary`
  is in the header, in the HTML report and in the plain-text report — and it
  never returns empty (an unfiltered view says so in words).

## The Segments table

Every other card here is one distribution. **Segments** is several slices of the
same result set read against the same five measures, and it is the one card that
is a table rather than a chart — a feedback count in the thousands, a share, a
rate and a mean score have no axis in common, and putting five of them on one
would be a picture of nothing.

It exists because the report people kept rebuilding by hand in a spreadsheet had
exactly this shape: a Total row, then a block of rows per breakdown, each row
carrying feedback volume, positive share, recognition rate, recognition quality
and interaction count. The dashboard could answer any one of those questions and
none of the comparisons between them.

### Counted as CM.com counts

The table exists to reproduce the report people pull from CM.com's CAIC
dashboards, so it counts by **their** rules — CM.com's knowledge-centre pages
(Management Report, Feedback, Common Slicers) where they are documented, and a
real week where they are not. Against the report for 14–20 Sep 2026 (filter
`nochat = false`, UTC days): feedback **2,457 / 58.49% exact**, recognition rate
92.84% against 92.82%, quality 79.10% against 79.06%, interactions 86,504
against 86,333 (+0.2%); the IT and ZH rows exact in every column.
`segments_match_the_cm_report_for_a_real_week` (`CAI_TEST_DB`) prints the table
beside the report and pins the two exact figures.

- **Interactions inside the date range, not conversations touching it.** The
  conversation date filter selects conversations; this table then counts only
  their interactions inside the range (`interaction_scope_sql`). A conversation
  that ran past midnight — 3% of them run over 12 hours — used to bring 10% of a
  day's interactions in from other days. The Interactions reading's matching
  turns are clipped the same way — to the range and to the context filters — so
  its charts never show a bar outside the range.
- **Context is the interaction's own.** Each interaction stores the context set
  it had at that moment (`contexts_id`); `context_pairs` expands every stored
  set into its `(name, value)` pairs once (backfilled on open, extended as sets
  are interned). The panel's context filters are applied to those per
  interaction, and a Context breakdown puts each interaction under the value
  *it* carried. Counting by the conversation's values made "Channel = web" 13%
  too large. The rollup is keyed by conversation × culture × context set, which
  stays near the size of the session set because the sets are shared.
- **Names and values fold case**, in the per-interaction filter, the breakdown
  and the conversation-level filter alike: one export carries `nochat` *and*
  `noChat`, and matching one spelling halved the table.
- **Interactions** (`CM_INTERACTION_ROW`): every row but Events, LinkClicks and
  Feedback — and not a Dialog an Event started (`Event` among its types). CM.com's
  "Total # of QA, (T-) Dialog, FAQClick and FAQSearch interactions".
- **Feedback is one rating per answer, the latest** (`LATEST_RATING_SELECT`,
  SQLite's bare-column-with-`MAX(log_id)` rule), met against the answers in
  scope whenever it was given. The same rule now drives the Insights feedback
  card, the Analysis Feedback list and the GenAI rating.
- **Recognition rate** is QA interactions not "No Recognition" over all QA
  interactions — intents and GenAI/HALO answers count as recognised.
  **Recognition quality** is the mean over QA recognised by Entity Recognition or
  an Exception Event (100) and unrecognised QA (0), divided by its own count
  (`qualityN`); intents and GenAI have no meaningful quality.
- **Their days are UTC — confirmed per day.** 19 Sep: 324 ratings, 63.58%
  positive on UTC days, exact; on Amsterdam days 63.27%. 15 Sep: 377 ratings,
  58.62%, recognition rate 93.26% on UTC days, all exact; Amsterdam days give
  378. The Segments table's **Days: UTC, as CM.com** switch reads them that
  way without moving the rest of the app — see "UTC days" below.
- **Every breakdown row of the reference report matches on feedback exactly**
  — Web, App, InPark, Verblijf, DuringStay (`activeDuringStay = true`),
  Subscription, Translations, NL (`translation = false`), DE, EN, ES, FR, IT —
  with recognition rate within ~0.05 and quality within ~0.1. Those rows were
  pulled **without** the `nochat` filter the Total row carries (Web + App and NL +
  Translations both sum to 2,512 ratings — the unfiltered total). The table here
  applies one filter set to every row, so reproducing that sheet means reading
  the Total and the breakdowns as two searches.
- **Metadata stays per conversation** — it is carried by answers and CM.com's
  dashboards do not filter on it.
- **A session counts on the day it started** — the column is CM.com's *Active
  sessions*: conversations that started in the range and have an in-scope
  interaction there (`started` in the rollup). An interaction counts on the day
  it happened, so a conversation begun before the range still brings its
  interactions. 19 Sep: 2,003 against 2,008; 15 Sep: 2,080 against 2,090 — it
  was 3% high, 2,070 and 2,152, when every conversation with activity counted.
  The small remainder is this app's own "real user input" rule on every search:
  without it the count is 2,006 and 2,089. Session mode is not a factor — the
  customer's dashboard only has *Public*, and the import already asks for
  Production with `activeSessionOnly`. `a_session_counts_on_the_day_it_started`.
- **CM.com's own figures move after the fact.** The reference week read 2,457
  ratings / 86,333 interactions in the report and 2,459 / 86,367 on its
  dashboard days later, with nothing re-imported here. A re-import is the first
  thing to try when feedback is a rating or two short.
- **Rules tested against the week and rejected** (none came closer than each
  interaction's own context): the next or the previous interaction's context,
  a missing value filled from the rest of the conversation, the conversation's
  first or last value, and dropping the real-user-input rule. There are no
  duplicate rows and no context carrying two values of one key.
- **Still open:** interactions within ±0.25% per day (+31 on 19 Sep, −2 on
  15 Sep) — no exclusion rule moves both days the same way, so it reads as a
  data difference; one day's Interactions Export from the portal would name the
  rows. Recognition quality stays ~0.02–0.1 points high. DuringStay's
  interaction count (6,309 in the report against 5,156) is the one row that
  does not fit and may be a different key.

### Filters on the Total row only

The report this table reproduces has a filtered Total (`nochat = false`) above
unfiltered rows — its rows are the whole week. **Filters apply to: every row ·
Total row only** (`cm-insights-segment-total-only`) builds exactly that in one
table: the Total is the search as it stands, and each breakdown row counts every
conversation with real user input in the date range (`range_sessions_sql`),
nothing else. On the reference week it reproduces every row's feedback exactly
under a Total of 2,457 (`segments_match_the_cm_report_for_a_real_week`).

- **The rollup is rebuilt for the rows**, so afterwards it no longer describes
  the search: `conversation_segments_scoped` returns whether it still does, and
  `get_insight_segments` records that rather than `true` — a later read reusing
  it would count the whole range as the search.
- **The picker's key lists are read before the rebuild**: which keys *this
  result* has is a question about the search.
- **With nothing but a date range there is nothing to leave out** and the
  setting changes nothing (`search_is_filtered`); `rowsScope` says `"search"`.
- **The table says which it is**: a line beside the chips on screen, and a
  sentence appended to the card note, which every export carries — a pasted
  table with a Total that is not the sum of its rows must explain itself.

### UTC days

CM.com's dashboards cut days at UTC midnight; this app reads every date in the
display timezone. In Amsterdam the two weeks are two hours apart, and a real
week read 2,455 ratings / 86,569 interactions here against 2,457 / 86,504 on UTC
days — the whole of the difference to the report, which the UTC week matches
exactly. **Days: \<zone\> time · UTC, as CM.com** (`cm-insights-segment-utc-days`)
re-cuts the same calendar days for this table only, so the report can be
rebuilt without switching the whole app to UTC.

- **Entirely in the renderer.** `insSegArgs` reads the picked days back out of
  the search's bounds (`insZoneDayOf`) and hands `get_insight_segments` the same
  search with `T00:00:00` / `T23:59:59` bounds. Nothing in Rust knows.
- **It costs a re-resolve.** Different bounds are a different scope-cache
  fingerprint, so the first UTC read resolves the search again — and the next
  read of another section resolves it back. Cheap for a date-only search; a
  heavy text search pays its resolve twice. A second cache entry would avoid
  it, and is not worth it for one table.
- **Always shown, applied only when it can matter**: a date range, in a zone
  that is not UTC (`insSegUtcMatters`); otherwise its tooltip says why it
  changes nothing. It was hidden in those cases at first and read as missing.
  It is part of `insSegSig`, so switching the zone to UTC with the setting on
  does not re-read a table that would not change.
- **The table says so**: the card note gains "Days are UTC days, as CM.com
  counts them." (translated), which every export carries. The dates chip above
  still names the days that were picked; they are the same days.

Both readings count the same way — that is still the one place this card
ignores the unit toggle, because a report pasted into one spreadsheet column
cannot mean two things.

Culture is grouped by **each turn's own** culture (`interactions.culture`,
falling back to the conversation's when a turn has none). It used to be the
conversation's, to keep every block a set of conversations — but the report this
table is compared against counts per turn, and a real week showed the cost: a
Chinese row of 65 interactions here against 5 in the report, because every turn
of five Chinese conversations was filed under Chinese. So `insight_segment_stats`
has one row per conversation *per culture its turns were in*; context and
metadata join on `session_uuid` and sum all of them, so their rows are
unchanged, and `INSIGHT_SEGMENT_SUMS` counts `COUNT(DISTINCT session_uuid)` so
the split never counts a conversation twice. A conversation that switched
language is under two culture rows, which the block says (`overlapping`) — the
interactions still partition, only the conversation counts overlap.

### Interactions are answers

_Everywhere but the Segments table, which counts CM.com's interactions — see
"Counted as CM.com counts"._

Everywhere this app shows an interaction count, it counts **answers**:
`IS_ANSWER_ROW` (spelled once, through the `answer_row!` macro, and as
`is_answer_type` for rows already in Rust) — every row but `Event`, `Feedback`
and `LinkClick`. Those are the bot's own events (the greeting, the
`show_feedback` prompt), the rating rows and clicks, and on the reference
database they are 27% of the log. Counting them is what put this table at
121,323 interactions for a week the report called 86,333.

- **`session_summary.interaction_count` is answers.** So the conversation list's
  "N interactions", *Median length*, the length chart, the Insights total and
  this table all count the same thing, from one column. A conversation that is
  only a greeting has 0 and gets its own "0" bar on the length chart.
- **Older databases are recounted once on open** (`SESSION_SUMMARY_RULES_VERSION`,
  the `summary` migration phase) and stamped, so it happens once.
- **The interactions reading matches answers only** (`insight_matches` joins
  `interactions` through `IS_ANSWER_ROW`), so its hero, its charts and "of all
  interactions" count what the tile counts, and the bot's events no longer land
  in *Not scored*.
- The Flagged view stores the answer count of a conversation when it is
  flagged; conversations flagged before this keep the count they were given.
- **Not changed, on purpose:** the AI export writes every row of a conversation,
  events included — it is the log, not a count — and its progress says "log
  rows". Its size warning is estimated from the summed `interaction_count`, so it
  now reads roughly a quarter low; it was always labelled "very roughly".

### The four ratios, and their denominators

_Superseded for the Segments table by "Counted as CM.com counts": recognition
is over QA interactions, quality has its own denominator, feedback is the latest
rating. The history below is why the portal's definitions were chased at all._

A header has no room to say which set a percentage is over, and that is the whole
question — "93% recognition" of what? Each is stated in the note instead, since
this table is copied far more often than it is hovered.

| Column | Over |
| --- | --- |
| Positive feedback | the turns that were rated at all |
| Recognition rate | the turns the recognizer *scored* — `recognized + unrecognized`. GenAI answers are in **neither** half |
| Recognition quality | the turns the recognizer *scored*, like the rate — the mean over `recognized + unrecognized`, **zeros included**. That is the portal's definition; the mean over the matched turns only read ~6 points higher (85.57% here against 79.06% in the report for the same week) |

- **`FEEDBACK_ROW` and `FEEDBACK_POS_ROW` are spelled exactly as
  `session_summary_insert_sql` spells them**, both forms of the JSON separator
  and the `NOT LIKE` guard included. Two readings of "did anyone rate this
  turn?" is precisely how this table and the Feedback card would come to
  disagree about the same rows. They are per *turn* where the summary folds them
  into per-conversation flags — the ratings themselves are the number the portal
  reports, and a conversation-level flag cannot produce it.
- **`IS_SCORED_ROW` / `IS_ZERO_RECOG_ROW` are reused, not re-derived**, so the
  recognition rate here and the recognition bands two sections up classify a
  turn identically.
- **A share of nothing is an em dash, never `0%`.** "0% positive" is a claim
  about ratings nobody left, and it lands on exactly the rows people ask about —
  a culture with eight conversations and no feedback at all.
- **Two decimals, always** (`insSegPct`). This is the column someone compares
  against last month's figure, and `insPct`'s rounding to a whole number above
  10% throws away the difference they are looking for.

### How many breakdowns, and what they cost

`INS_SEGMENT_MAX_KEYS` is **40**, and it is a ceiling on work rather than a rule
about readability — the arrangement editor exists precisely so a long table can
be cut down to the rows that are reported. A real export carries around forty
context keys and forty metadata keys, so an unbounded "select all" is a read
nobody intended to start.

Measured with `perf::segments_cost` on the seeded 120k-interaction /
13.3k-conversation database, best-of-three:

| breakdowns | first read | re-read | rows |
| --- | --- | --- | --- |
| 1 | 556 ms | **8 ms** | 1 |
| 8 | 691 ms | **148 ms** | 29 |
| 20 | 858 ms | **313 ms** | 77 |
| 40 | 1121 ms | **588 ms** | 157 |

The rollup itself is 65 ms of that, once. A breakdown is ~15 ms at the margin,
which is why the ceiling is set where a table stops being one anyone reports
from rather than where it gets slow.

**The gap between the two columns is the picker's key lists**, and finding it is
the reason this was measured at all: two scans of the whole join each, ~470 ms of
a 533 ms single-breakdown read — dominating a call whose actual subject cost 8 ms.
They answer a question about the **result set**, not about the breakdowns, so
ticking another key cannot change them.

- **`with_keys` is a parameter, not an inference.** The renderer reads them once
  per payload and carries them forward; a payload for a different search or the
  other unit is a different object and asks again.
- **Which list came back is decided by what was asked for, never by what
  arrived.** An empty key list is also a legitimate answer — a database with no
  context recorded at all — and treating "empty" as "not read" would carry stale
  keys forward on exactly that database.
- **A re-read with a table already on screen says so, and carries a Cancel.**
  The pending line only draws when there is no table at all, which was fine when
  a read was one breakdown and is not when it is forty.

### The rollup is what makes several breakdowns cheap

`insight_segment_stats` is one row per conversation, built by one pass over the
scope's interactions. Every breakdown is then a join of that narrow table against
`context_index` / `metadata_index` — the same idiom `insight_weights` exists for.
Without it, ticking a fourth key is a fourth pass over `interactions`, by far the
largest thing in the file.

- **`quality_sum`, not an average.** An average cannot be re-averaged over a
  group without its weight, and every row of this table is summed into several
  different groups.
- **`segment_stats` is a flag on the scope cache, not a third fingerprint.** The
  rollup is derived from `insight_sessions` alone, so it survives exactly what
  that table survives: a unit switch keeps it, a different search does not.
- **`InsightScopeCache::restamp` is required, and its absence was a real bug.**
  `changes` is `total_changes()`, recorded so an *outside* write invalidates the
  cache. Building the rollup is a write of our own — several thousand rows — so
  without re-reading the counter the very next read (the tag follow-up, fired
  unawaited alongside this one) mistook our own inserts for somebody else's
  import and threw away a result set that was still perfectly good.
  `the_segment_rollup_is_reused_across_breakdowns_and_dropped_on_a_new_search`
  pins both halves.
- **The `unit` is passed through untouched** even though nothing here counts
  turns: it is the scope cache's key, and resolving the same search under the
  other unit would drop the `insight_matches` the dashboard behind this table is
  still using.

### There is no "Other" row, and the note says why

The same reason a tag chart has none: `context_index` is keyed by `(name, value,
session_uuid)`, so a conversation whose context changed mid-way carries two
values of one key and is counted under both. That is correct, and it makes the
rows sum to more than the Total above them — so the group heading says
`some conversations set two values, so these rows overlap` rather than leaving a
table that visibly does not add up. `folded_values` states the tail past
`INSIGHT_SEGMENT_VALUES_PER_KEY` in the same place.

That cap is 50, far above `INSIGHT_TAG_VALUES_PER_NAME`, and for the opposite
reason: that one feeds a chart, where 40 bars communicate nothing. This feeds a
table that is scrolled and pasted, where a missing row is a missing row.

### One table object, five renderings

`insSegmentTable` is pure and decides what the rows are; the screen, the TSV, the
CSV, the Markdown and the mail report are renderings of *that object*. Five walks
of the payload is five places for a figure to drift.

- **Each row carries `cells` and `data`.** They differ only in thousands
  separators — what a reader wants and what a spreadsheet has to parse.
- **`insCardTsv` is how every export path reaches a table card**: the per-card
  menu, the plain-text report, and the clipboard fallback behind a refused image
  write. Four callers each testing `card.table` themselves is how one of them
  comes to paste an empty string.
- **`insTsvToCsv` and `insTsvToMarkdown` are split out of the chart twins**, so
  the RFC 4180 quoting and the `|` escaping are not implemented twice.
  `Stoppen, Faciliteitenkaart` is a real context value, and so is one with a
  pipe in it.
- **A heading row keeps its own line with a blank one above it**, which is
  exactly the shape the hand-built spreadsheet has: the block label in the first
  column and nothing beside it. In Markdown those short rows are padded to the
  header's width, or the pipe table stops rendering as one.
- **The mail report gets a real HTML table, not a rasterised picture of one.**
  Numbers stay selectable and copyable, and it is styled inline throughout like
  everything else in that report.
- **The export palette shows only the Numbers group** — no Image, no Vector, and
  no greyed-out versions of them. There is no picture of this card to export,
  and a disabled "Copy PNG" invites the question it cannot answer.

### The breakdown picker

Chips, not the tag sections' single button: this section's whole point is
comparing several keys at once, and a chip carries its own way out so removing
one does not need the picker. Up to `INS_SEGMENT_MAX_KEYS`, past which it stops
being a table you can read across.

- **One list over all three kinds.** The comparison people actually build mixes
  them — a channel from context, a culture, a flag from metadata — and choosing
  each from a separate control would make the shape of the table an accident of
  where its rows came from.
- **It stays open on a tick**, unlike the single-select picker, which would take
  four openings to build a four-row comparison.
- **Its open state is restored inside `insRenderBody`, not at the call sites.**
  The anchor lives in the body that is replaced, and a re-render also arrives
  from the segments read *finishing* — long after the click that opened the
  popover. Restoring at the click site alone left the button unstyled every time.

### Case is folded: `True` and `true` are one row

Two flows setting one key spell its values differently, and a Segments table
that splits them puts half of a segment on a row nobody reads as the same
thing. `insight_segment_group` groups context and metadata values by
`LOWER(value)` — ASCII only, which is SQLite's `LOWER` and every real case seen
here — and de-duplicates `(session, value)` *after* folding, so a conversation
carrying both spellings counts on its row once. The row is labelled with the
spelling most conversations use.

**Folding is paid only by a key that needs it.** Grouping by `LOWER(value)` costs
a sort the exact grouping does not have — the primary key hands `(name, value)`
over in order — and measured at twice the time per breakdown
(`perf::segments_cost`: 14 → 30 ms at 40 breakdowns). A probe reads the key's
distinct values off the index and checks for two spellings of one value; only
then does the folded query run. With it the measured cost is back to 15.6 ms.

The distinct-value count behind "N more values not shown" is folded the same
way — and is now a count of distinct *values*: it was previously the number of
`(value, conversation)` pairs, which overstated the note on any key with more
conversations than values.

### The arrangement

The natural table is grouped: Total, then a heading and its rows per breakdown.
The report people actually keep is not — it is a flat run of rows in an order
they chose, under labels they chose, with the values they do not report simply
gone. So **the table is an ordered list of lines**, and the grouping is only its
default arrangement.

A line is a data row, a heading, or a blank, and all three are draggable,
renameable and removable. One concept, not three: "exactly the way I had it" is
reachable without a second model of the table.

- **`insSegLayout` is `null` until something is edited**, and that is a real
  state rather than an empty object: it means *follow the data*, so adding a
  breakdown simply works. The first edit freezes what is on screen into a
  layout — which is also what makes an edit undoable by throwing the layout
  away (`insSegResetLayout`).
- **A row is identified by its value, never by its position.** `insSegRowId` is
  `kind ␟ name ␟ value`, joined with a unit separator because a context value
  can legitimately contain `|`, `:` or a comma — `Stoppen, Faciliteitenkaart` is
  a real one. `String.fromCharCode(31)` rather than the character itself, so no
  invisible control byte lives in the source. **The value half is lower-cased**,
  because the backend folds case (below) and labels the row with whichever
  spelling is commoner — which can change between two months. An id built from
  the label would orphan a saved arrangement over a capital letter.
  `insSegNormalizeLayout` folds ids stored before this, and merges two
  spellings saved as two rows into one.
- **A row is named `Key: value`** (`Verblijf: true`, `Culture: nl-NL`) in every
  rendering — the screen quiets the key, the exports carry it whole. Under its
  heading the key is redundant; but a rearranged table, a removed heading or a
  row restored at the bottom leaves a bare `true` that could be any key's. A
  renamed row keeps exactly the name it was given.
- **Removed rows are a list, not a count.** "Restore 3 removed rows" was
  all-or-nothing and did not say which three. The *Removed rows* disclosure —
  shown in and out of Edit layout — lists each as `Key: value` with its
  interaction count, a filter above eight, a Restore per row and Restore all.
  `insSegRestoreRow` puts a row back after the last line of its own breakdown
  when that block is still there, at the end otherwise.
- **A subtotal is a fourth kind of line** (`{t: "sum"}`, *+ Subtotal*): the
  data rows above it back to the nearest heading, total or subtotal — the way a
  spreadsheet's subtotal reads, so it is added at the end and sums the block it
  lands under, and a blank line does not end a block. Its shares are
  re-derived from the **summed counts** (every row carries `feedback`,
  `feedbackPos`, `recognized`, `unrecognized`, `qualitySum`), never averaged —
  the mean of two percentages is not a percentage. Rows with no data add
  nothing, and a subtotal of only such rows is dashes. **Conversations are
  summed as they stand**, so under a key whose rows overlap (the heading says
  so) a subtotal counts a conversation once per row it is in, exactly as the
  rows above it do. *+ Total* appears only when the Total line was removed.
- **Every edit addresses a line by its index and re-renders**, so an index can
  never be stale: there is no moment between an edit and the redraw in which one
  is held.
- **Renaming deliberately does not re-render.** The input the user is typing in
  already shows the new name; replacing it would take the caret with it.
  `insSegSyncBar` repaints the one thing that does have to change — the
  "changed since it was saved" dot above.
- **Lines move on a mousemove loop, not on HTML5 drag-and-drop**, and that is a
  fix rather than a preference. Two independent things break the native gesture
  here, each of them sufficient on its own:
  - **Tauri registers a window-level file-drop handler.** `dragDropEnabled`
    defaults to true, so the drag is taken at the OS level and `dragover` /
    `drop` never reach the webview at all.
  - **WebKit decides whether an element is a drag source *at* mousedown**, so
    setting `draggable` inside the mousedown handler is already too late.
    Setting it permanently is not an option either: it makes the name input in
    the row un-selectable, because dragging a word out of a text field is the
    browser's own gesture and it wins.

  Pointer events depend on neither, and need no change to the window's
  configuration — turning the file-drop handler off to buy a drag would be
  paying for this feature out of an unrelated one.
- **The handle is a focusable button, and the arrow keys move a line.** Both the
  accessible path and the one that cannot be broken by a webview quirk.
- **Dropping onto the lower half of a line means "after it"**, which is the only
  way to reach the very end of the table. `insSegDropIndex` is split out and
  pinned because it is the piece that fails *quietly*: removing the line first
  shifts every index below it, so a downward move that does not compensate lands
  one row late — which still looks like a working drag.
- **A mouseup with no mousemove before it still commits.** A quick flick
  produces exactly that, and a drag that lands on a row and does nothing reads
  as broken.
- **The pane auto-scrolls near its edges**, or a table taller than the modal has
  no way to move a row from one end to the other: the source and the destination
  are never on screen together, and a drag cannot be paused to scroll.

**Verifying a drag needs real mouse events.** Synthetic `DragEvent`s exercise
only the handlers, never the browser's decision to start a drag at all — which
is exactly what was broken, so the first version passed its test and did nothing
in the app. Mouse events have no such gate: dispatching `mousedown` /
`mousemove` / `mouseup` runs the same path a real pointer does.

### A preset is the setup, never the dates

`insSegResolve` marrying a saved arrangement to numbers that just came back is
the whole feature, and each of its three cases is a decision:

| | |
| --- | --- |
| the arrangement has a row, the data does not | **kept**, drawn with dashes, marked *no data* |
| the data has a row, the arrangement does not | **appended at the end**, marked *new* |
| a row was removed by hand | **stays removed** — that is what `dropped` is for |

A report that silently gets shorter when a channel goes quiet is the failure the
first row prevents; dashes rather than zeros, because "no conversations here in
this range" and "zero feedback among the ones there were" are different answers
and a row of zeros claims the second. A new value slotted back into its old block
would be buried in the middle of an order nobody put it in; at the bottom it is
obvious and one drag from wherever it belongs. Both are counted in the line above
the table, in both modes — they are facts about the numbers, not about editing.

**A preset is the breakdowns plus the arrangement, under a name, and deliberately
not the date range.** One that carried its own dates would answer last month's
question every time it was opened, which is precisely what this is for not doing.
Loading one re-reads over whatever the search behind Insights is currently on.

- **Two variables, `insSegPresetId` and `insSegPresetDirty`**, rather than
  comparing the setup to the stored one on every render: that comparison is a
  deep one over forty lines, and "I changed something" is a fact the edit already
  knows.
- **Deleting a preset leaves the table alone.** Only its name is gone — throwing
  away the arrangement it produced as well would make a delete unrecoverable.
- **A name field, not `prompt()`**, which a Tauri webview is entitled to refuse.
- Both stores are read **entry by entry** (`insSegNormalizeLayout`,
  `insSegNormalizePresets`), so a file written by an older build or edited by
  hand cannot introduce a line kind that cannot be drawn or a breakdown kind
  that cannot be read.

### Where it sits

Last in the section order, and full-bleed across the grid (`.ins-grid-wide`).
Seven columns of numbers do not fit a 480px grid cell, and a comparison split
over two rows of the grid is the one thing a comparison must not be — while
above the charts a full-width table would push every one of them below the fold.
The name column absorbs all the slack so the six numeric columns pack together:
distributed evenly they sit a hand's width apart, and comparing a figure with
the one two rows down becomes a saccade rather than a glance.

## The dashboard's own date range

The **Dates** chip in the header is a button (always there; "All dates" when the
search has none). It opens the shared two-month calendar — imported and partly
imported days marked, the shared quick ranges (`CAL_PRESETS`), **All dates**, and
**Search's dates** once the range has been moved — in the display timezone.

- **A new range is a new result set, not a filter on the old one.** `insSetRange`
  replaces `insArgs` (it is never mutated) and recomputes `insArgsSig`, so the
  Rust scope cache and the payload cache follow on their own. A built dashboard
  is read again — the same sections, the same unit; in the chooser nothing is
  read, and the hero count shows "–" until it is built, because the search's
  count no longer describes it.
- **The Conversations search keeps its own dates.** The chip turns accent when
  the dashboard is off the search's dates and says so in its tooltip.
- The calendar stays open on a pick, so it can be adjusted; Escape or a click
  outside closes it, and Escape closes it before it closes Insights.
- Day marking is `calCoverageDay`, shared with the Analysis calendar.
- **Hours.** Under the calendar, *From HH:00 on <day> until HH:00 on <day>*
  (`insCalHoursHtml`): the start is the start of an hour (0–23), the end the hour
  the range runs up to (1–24), stored inclusive as `HH-1:59:59` like every
  other end bound (`insRangeBounds`, read back by `insRangeHours`). Whole days
  are 0 and 24 and are exactly the bounds the Conversations picker writes, so a
  whole-day range still reads as the search's own. Picking other days keeps the
  hours; a quick range or **Whole days** resets them. On a single day an end at
  or before the start is refused with a note rather than swapped. The chip names
  hours only when the range does not run whole days, and so do the export
  captions, which read the same chip. A date-only bound has no hour to read.

## Compare

"Did variant B need live chat less often than variant A?" Segments compares
slices on five fixed measures; **Compare** splits the result by one key and
reads, per slice, the share of its conversations that had an **outcome the user
names** — with the difference from a baseline slice and whether it is more than
chance. It exists because the only route before was two Context reads (with and
without a `meta:` chip) and a division by hand, with nothing to say whether a
two-point gap was noise.

`get_insight_compare(args, unit, split, outcomes, withKeys)` →
`conversation_compare` in `lib.rs`; `insCompareTable` and the rest of the
`insCmp*` block in `index.html`. Its setup is `cm-insights-compare`.

- **Conversations, in both readings.** An A/B variant is assigned to a
  conversation and "needed live chat" is something a conversation did; counting
  turns would weight a long conversation as many. The unit is passed through
  only to keep the scope cache aligned, as Segments does.
- **A slice is the conversations whose *only* value of the key is that one**
  (`context_index` / `metadata_index`, per conversation, values folded with
  `LOWER`, name `COLLATE NOCASE`, as everywhere in Insights). A conversation
  that carried several values is its own row, **Several values**, and is never
  compared: counted under both it would put the same escalation on both sides
  of the comparison. Conversations without the key are **Not set**. Culture is
  the conversation's culture, one per conversation.
- **An outcome is a search of its own**, met against `insight_sessions`: its
  expression and/or pill over the search's date range, with the search's text
  settings (`compare_outcome_args`). The search's other filters are not
  repeated — the intersection already carries them. So `meta:"escalation"="livechat"`
  means "some answer in this conversation carried it", and a text outcome means
  "some turn said it", whatever turn the search itself matched. Pills are
  checked against the Conversations bar's list in Rust; at most six outcomes
  (`INSIGHT_COMPARE_MAX_OUTCOMES`), each one search.
- **The picker offers** the pills, every metadata and context value (the
  Conversations tag filter's own lists, `CTX_KINDS`, loaded on first open), and
  whatever is typed as an expression. Typed text that already looks like a chip
  goes first so Enter takes it; plain words go last so Enter still takes the
  value they filtered to. Rows are picked by index (`insCmpPickRows`) so an
  expression full of quotes never travels through an `onclick`.
- **Before a key is chosen** the read is `split.kind = "none"`: it returns the
  key lists the split picker offers (`insight_segment_keys`, read once per
  payload as Segments does) and every conversation as Not set.
- **Up to 12 values** (`INSIGHT_COMPARE_VALUES`), the rest folded into a
  stated line. A comparison of more slices is a distribution, which the Context
  and Metadata sections draw.
- **Values are in natural order** (`localeCompare`, numeric), not by size — an
  A/B table that put B on top because B was larger this week changes shape
  between weeks. The first value is the baseline until another is chosen
  ("make baseline", on hover); choosing one is arithmetic on the numbers on
  screen, never a read, so it is not in `insCmpSig`.
- **The statistics are in the renderer and pure** (`insCmpStats`): the
  difference in shares with its unpooled 95% interval, and a two-sided
  two-proportion z-test on the pooled share (`insNormCdf`, Abramowitz & Stegun
  7.1.26). **Under five conversations with or without the outcome on either
  side the test is not run** and the cell says "too few" — the normal
  approximation does not hold there, and a printed p-value would read as an
  answer. A difference is bold when p < 0.05, muted otherwise.
- **The verdicts are sentences** ("B · escalation = livechat: 9.00% against
  12.00% for A — 3.00 pp lower, unlikely to be chance (p = 0.029)"). On screen
  they lead the card, one line per outcome and slice with a *Real difference* /
  *Could be chance* / *Too few to tell* badge — the answer before the numbers
  behind it; the card's own note is one line, and the method sits under *How this
  is counted*. In every export they are appended to the note, because a pasted
  table of percentages without them invites reading every gap as real.
- **Several values and Not set are muted and italic**, with a tooltip saying they
  are shown and never compared. In each difference cell the interval is a second,
  smaller line, so the column stays narrow.
- **One table object, every rendering**, as Segments: `insCompareTable` returns
  `{headers, groups, rows, verdicts, base}` in the shape `insTableTsv`,
  `insReportTableHtml` and the export preview already read. On screen each
  outcome's name spans its four columns (`groups`); the flat headers repeat it
  (`escalation = livechat: %`) so a spreadsheet column still says what it is.
- **The table is built from the outcomes it was read with** (`cmp.outcomes`),
  not the chips on screen, so an outcome added while a read is out never labels
  numbers that were not counted for it.

### Compare over time, on request

**Line graph** in the Compare bar draws one chart per outcome: a line per compared
value, the share of its conversations that had the outcome, per day they started.
It is **read only when asked for** and off again on every open
(`insCmpTrendOn`): it is a second read, and most questions are answered by the
table.

- `get_insight_compare_trend` reuses `compare_prepare`, so the lines and the
  table cannot disagree about who is in a slice, and returns one row per **UTC
  hour** × value (`substr(first_ts, 1, 13)`). The renderer folds hours into days
  of the display timezone (`insCmpTrendFold`), as Volume does — no SQL here knows
  a timezone. Several values and Not set are left out, as from every compared row.
- **A day a value had no conversations is a break in its line, never a zero**;
  the axis keeps every calendar day (`insFillDays`), so the gap is visible.
- **Drawn in the export palette on screen too** (`themed` cards render with
  `insExportTheme()` on its own surface), the lines in the palette's accents in
  order. What is on screen is what Copy PNG, Save PNG or SVG produce; the chart
  goes through the ordinary chart export, caption included.
- Its numbers (`insMultiLineTsv`): per day, per value, conversations, how many had
  the outcome, and the share.

### Copy as table

Every table card's export (Segments and Compare) leads with **Copy as table**:
its title, its note and the table as HTML — `insReportTableHtml`, the same table
the dashboard report carries — with the TSV beside it as the plain-text flavour,
so an email, a document or Slack gets a formatted table and a spreadsheet still
gets cells (`insTableClipHtml`, `insExportTableRich`).

## The chooser

Opening Insights used to fire every aggregate at once. On a wide search that is
several seconds in which the modal shows a spinner and nothing else — for
sixteen charts, most of which scroll past unread. It opens on a chooser instead:
what to count, and which of the five sections to build.

Measured on the seeded 120k-interaction / 13.3k-conversation database
(`perf::insights_cost`), the cost of asking for one section rather than all
three read sections:

| | all sections | one section | the same again |
| --- | --- | --- | --- |
| conversations, no filter | 537 ms | **23 ms** | 12 ms |
| conversations, a search term | 599 ms | **88 ms** | 12 ms |
| interactions, no filter | 667 ms | **212 ms** | 139 ms |
| interactions, a search term | 785 ms | **333 ms** | 139 ms |

(The third column is the same read against a result set already resolved — see
`The result set is resolved once, not once per read`. On the search-term row
it is the whole difference between 88 ms and 12 ms.)

- **`INS_SECTIONS` is the single menu**: each section's name, what it answers,
  what it costs, and — for the three the dashboard read covers — which payload
  fields carry it. The renderer filters cards by it, the loading pane names the
  chosen sections from it, and `insAddSection` merges by its `fields`.
  `the chooser and the cards agree on what a section is` pins the two halves
  together: a section renamed on one side and not the other makes every card in
  it silently disappear, with no error and no empty state.
- **Cards are filtered by the choice, not by emptiness.** A section that was not
  read comes back as empty arrays and most of its cards drop out on their own —
  and they are filtered by the choice anyway. **Feedback** was the reason: it
  was built from the always-read headline counters and would have been
  stranded under a heading for a section nobody asked for. It now reads
  Quality's own per-answer fields, so `a section that was not chosen
  contributes no card, not even a derived one` pins that no Quality card and
  no feedback tile appear when Quality was not read.
- **The two tag sections are off by default** and marked *slower*: they are the
  expensive half, and they say nothing until a key is chosen. Volume, Quality
  and Content are on, because between them they answer what people open this
  for.
- **What was left out is offered at the bottom of the dashboard**, not only back
  on the chooser. A section nobody selected is invisible on this screen, and
  "the chart I wanted isn't here" needs an answer on the screen it is missing
  from.
- **Adding a section is not a reload.** `insAddSection` fetches only that
  section and merges its fields into the payload already being drawn — the
  result set is still resolved, so the fetch costs the third column above. A
  reload would re-run every aggregate already on the screen.
- **The chooser means "nothing has been read"**, so `insShowSetup` clears
  `insData`. Keeping it would leave Copy dashboard live over a dashboard that is
  no longer on screen.
- **The header's unit toggle works in both stages**, and in the chooser it is a
  choice rather than a refetch: nothing has been read, so it costs nothing and
  simply redraws.
- **Ticking a box syncs the chooser; it does not re-render it.** `insRenderSetup`
  built the pane and every handler called it again, which replaced the whole
  subtree *and* restarted `.ins-setup`'s 160ms `fade-in` — so one checkbox
  flashed the form it belongs to. `insSyncSetup` writes the four things that
  actually change (the Build button's count, the footer naming the sections, the
  Select all / Select none label, and the row's own state) and falls back to a
  full render when the pane is not the chooser. It leaves a checkbox alone when
  it is already right: writing `checked` back onto the box the user just clicked
  is what interrupts its own tick.
- The selection is remembered in `cm-insights-sections`, read key by key so a
  file written by an older build cannot introduce one and a hand-edited one
  cannot introduce any. All-false falls back to the default — it is not a state
  the chooser can act on.

## Switching the unit is a redraw

`insPayloadCache` holds the payloads read in this modal session, keyed by unit
and by `insArgsSig` — never by which sections were read. A payload missing a
section is not a different answer, it is a partial one, and that distinction is
what turns a switch into a **top-up** rather than a reload.

`insLoad` has three paths, decided by `insCacheDecide` before anything touches
the DOM:

| | what happens |
| --- | --- |
| **hit** | assign, render, `insEnsureTagValues()`. No call, no spinner, no teardown |
| **top-up** | the dashboard stays on screen behind a blur; only the *missing* sections are fetched and merged |
| **miss** | the read as it was, cached on success only |

- **The key is stable, and deliberately still carries the args.**
  `buildConvSessionArgs` is a fixed object literal, `insArgs` is a spread of it
  assigned in exactly one place and never mutated — so `JSON.stringify` is
  constant for a whole modal session. Keeping it in the key costs nothing and
  documents the dependency for the day that stops being true.
- **The other unit's entry is never invalidated by `insAddSection`.** It is
  still a correct answer for the sections it holds, and the top-up path is
  exactly the machinery that fills its gap *if* the user switches. Fetching the
  new section for both units eagerly would spend a read on a dashboard nobody
  is looking at — the behaviour the chooser exists to prevent.
- **`insShowSetup` keeps the cache; `closeConversationInsights` clears it.**
  `insData` is cleared in the chooser so Copy dashboard cannot act on a
  dashboard that is no longer on screen — but a cache entry is not on screen
  and cannot be acted on, and keeping it is what makes "Choose data → Build"
  instant when nothing was actually changed. Clearing on close is **required**:
  the backend's `total_changes()` catch does not extend to the renderer, and an
  import between two opens would otherwise draw a dashboard of rows that no
  longer exist, with nothing on screen to say so. `insDropPayloadCache` is
  called from every write path as well, so they are all greppable.
- **Nothing is cached from a cancelled or failed read.** An interrupt lands
  mid-build and the answer describes nothing.
- **A cached payload already carries its tags**, so `insLoadTags` is skipped on
  a hit. But the *selected key* can have changed since that payload was read,
  and the dashboard read only returns the selected key's values — so
  `insEnsureTagValues` fetches the ones a cached payload has no values for.
  Without it that section sits on "Reading …" for ever, because nothing was
  going to fetch it. `insFetchTagValues` is split out of `insSetTagKey` so
  there is one fetch-guard-cache-redraw path rather than two.
- **A top-up keeps the dashboard on screen, behind a blur.** Not decoration:
  during a top-up the header's unit toggle already reads the *target* unit
  while the cards below still hold the previous one, and this dashboard is
  built around a chart never being readable as the other reading. The blur is
  the honest version of "keep it on screen". It goes through `gateLoading`, so
  a 12 ms top-up paints nothing at all.
- **Cancelling a top-up leaves the dashboard.** `insCancelRead` painting
  "Stopped. Nothing was read." over a dashboard that is still perfectly valid
  would throw away something correct to report something that is not even true
  of the screen. The full-miss path keeps `setPaneLoading`, because there
  genuinely *is* nothing on screen then.

## The result set is resolved once, not once per read

`build_session_filter_query` — an FTS match, an entity scan, a materialized
feedback relation — is most of what an Insights read costs, and every read after
the first asks about the **same search**: another section, another tag key, the
other unit. Re-resolving it for each of those is re-running the search the user
already ran.

So the temp tables stay on the connection and `InsightScopeCache` records what
is in them. On the search-term case above that is **76 ms of an 88 ms read**.

- **Two fingerprints, not one.** The session set and the matching turns
  invalidate on different things: switching the unit rebuilds `insight_matches`
  and `insight_weights` and leaves the expensive `insight_sessions` exactly
  where it is (`keep_sessions`).
- **`total_changes()` is the safety catch**, and it is why no write path in this
  file has to know the cache exists. SQLite's own counter moves on any insert,
  update or delete this connection makes — an import, a deletion, a purge — so
  the fingerprint stops matching on its own. Recorded *after* the tables are
  built, since building them is itself a write. A failed read of the counter can
  never look like a hit: a hit requires `Some` on both sides.
- **Reuse that is too eager is the dangerous half.** A stale hit would chart
  rows that are no longer the result of that search, and the numbers would
  simply be wrong with nothing on screen to say so.
  `a_second_read_of_one_search_reuses_the_resolved_result_set` asserts both
  directions, including that an import ends the reuse.
- **A failed or interrupted read drops the tables *and* clears the cache**, in
  each of the three commands. An interrupt lands mid-build, so what is on the
  connection describes nothing — and a cache still pointing at it would reuse
  half a result set.
- **`release_insight_scope` is memory, not correctness.** The fingerprint would
  have caught a stale set anyway; this hands the pages back when the modal
  closes. `set_db_path` clears the cache too, because the connection the tables
  lived on has gone.

## Why it is two reads, not one

Building fires **`get_conversation_insights`**, and the renderer draws the
answer; **`get_insight_tags`** follows, unawaited, and fills the Context and
Metadata sections in — when they were chosen. Those two sections were more than
half of what a read cost and they draw two charts below the fold, so charging
the whole dashboard for them meant nothing at all appeared until they were
done.

Measured on a seeded 120k-interaction / 13.3k-conversation database
(`perf::insights_cost`), against the single-read version:

| | was | first paint | tags fill in |
| --- | --- | --- | --- |
| conversations, no filter | 1254 ms | **542 ms** | +590 ms |
| interactions, no filter | 4836 ms | **672 ms** | +649 ms |
| interactions, with a search term | 4951 ms | **792 ms** | +770 ms |

- **The two tag sections always render, chart or not** — their key bar is the
  control that gets a chart back, so a section that vanished while its key was
  loading would take the way out with it. `insTagPendingHtml` distinguishes
  *still reading* from *read, and there is nothing*, which both arrive as an
  empty list; `tagsLoaded` is the only thing that tells them apart.
- **Both tables come back in one call**, so the result set is resolved once —
  and, since the dashboard read resolved the same search moments earlier, that
  resolve is now normally a cache hit rather than the 193 ms it used to be with
  a search term.
- **Each table is read only if its section was chosen** (`contextOn` /
  `metadataOn`). A key of `None` means "pick the most-covering one", which is a
  different thing from "do not read this table" — hence the separate flags.
- **`insLoadTags` is guarded three ways** — a newer read (`insLoadSeq`), a
  cancelled read (`null`), and a payload since replaced (`insData !== d`).

## Cancelling

A read holds the conversations connection's lock for its whole duration, so an
Insights read nobody wants any more blocks the next search as well as itself.

- **`cancel_db_query` is the existing session-search interrupt, renamed.** One
  connection behind one mutex means at most one statement is ever in flight, so
  there is nothing to address — a search and an Insights read cannot both be
  running. SQLite makes the call a no-op when nothing is, which is what makes it
  safe to fire on a modal close without racing the query that just finished.
- **An interrupt is an outcome, not a failure.** `insight_err` maps
  `OperationInterrupted` to the `INSIGHTS_CANCELLED` sentinel and the command
  turns that into `Ok(None)` — `null` in the renderer. Reported as an `Err` it
  would have to be recognised by its message to avoid painting a red failure
  over a modal the user is already closing.
- **`insStopRead` does two things and needs both**: the interrupt frees the
  database, and bumping `insLoadSeq` stops the answer painting over whatever
  replaced it whenever it lands. Cancel, closing the modal, and starting a
  second read all go through it.
- **The unit toggle stays live during a read.** The whole point of being able to
  stop one is changing your mind about it; a toggle that goes inert for the
  duration makes you wait out the answer you no longer want.
- **The temp tables are dropped on any non-success**, in the command rather than
  in `conversation_insights`, and the scope cache is cleared with them — an
  interrupt lands mid-build, and they live on a connection that outlives the
  call. A *successful* read deliberately leaves them; see
  `The result set is resolved once, not once per read`.

## The backend

`conversation_insights(conn, &args, unit)` is split out of the command — as
`sessions_page_sql` and `write_ai_export` are — so the queries can be run against
a real `Connection` in a test without a Tauri `State`. `conversation_insights_timed`
is the body, handing back what each step cost; a slow run logs the breakdown
under `target: "insights"` and `perf::insights_cost` prints it.

- **The filtered set is resolved once into a temp table** (`insight_sessions`),
  and every aggregate joins to that. The filter query is genuinely expensive — an
  FTS match, an entity scan, a materialized feedback relation — and there are
  ~15 aggregates; running them against the CTE would re-derive the result set
  once per chart. `resolve_insight_scope` is shared by all three commands. The
  tables now *survive* a successful call on purpose — see
  `The result set is resolved once, not once per read` — and
  `a_second_run_does_not_see_the_first_runs_result_set` pins the rebuild path
  instead: a read that does *not* reuse them must replace their rows, never
  append to them.
- **`insight_weights` is what one conversation is worth**: 1, or the number of
  its turns that matched. Context and metadata are keyed by conversation, so the
  interactions reading joined `insight_matches` — one row per matching turn — to
  a table keyed by session, multiplying the join by each conversation's length
  before the `DISTINCT` collapsed it back. **2.1 s per tag table against 0.34 s
  for the identical answer in conversations mode.** Summing a weight over the
  session set gives the same numbers over a join an order of magnitude smaller.
  - **A table of its own, not a column on `insight_sessions`, and the narrowness
    is the point.** The tag joins read the weight once per joined row — half a
    million times — and a column on `insight_sessions` means decoding a
    ten-column record whose widest field is the conversation's opening message:
    421 ms per table against 357 ms, for the same answer.
- **The four "what answered" charts read `answer_index`, not `interactions`.**
  Which Articles, Dialog nodes, walked Dialogs and exit statuses a result set
  involves are facts that never change once a row is imported, so they are
  lifted out of `article_ids` and `dialog_paths` at import time into a narrow
  table — the third of the same family as `entity_index` and `metadata_index`.
  `answer_index_rows` is the single source of truth for what it holds, called by
  both the import path and the backfill.
  - **The two `json_each` aggregates they replaced were 70-90% of every read.**
    They parsed JSON out of `interactions`, which is 553 MB of an 824 MB
    database on the reference export — hundreds of megabytes read to produce
    fifteen bars.
  - **And the cost did not shrink with the search, it grew.** A resolved temp
    table carries no statistics, so the planner drove from `interactions` and
    probed the scope per row: a search matching 1331 conversations cost
    **4954 ms** where no filter at all cost **461 ms**. Measured end to end on a
    149k-interaction database, the whole read went **6285 ms → 276 ms**
    (conversations) and **6306 ms → 773 ms** (interactions).
  - **Pinning the join order was tried and rejected.** `CROSS JOIN` so the
    resolved table drives is 62x faster narrow and materially *slower* when the
    scope is most of the database — at that point 16k index seeks into a 553 MB
    table lose to one sequential scan. `ANALYZE` on the temp table does not
    settle it either: with real row counts the planner still chose seeks for the
    wide case and got slower. A hint that is wrong half the time is worse than
    no hint, which is why the fix removes the question instead of re-answering
    it.
  - **Four charts, one pass.** An Article, a Dialog node, a Dialog walked
    through and an exit status answer different questions and would put four
    kinds of thing on one axis, so they stay four charts — but they are one
    table now, ranked in one query and split by `insight_split_buckets`. Only
    the kinds the chosen sections render are asked for.
  - **One row per `(log_id, kind, value)`**, so the interactions reading needs
    no `DISTINCT` at all and the conversations reading still counts distinct
    sessions. It costs ~540k rows and 71 MB on the reference database (a 7%
    larger file) and no measurable import time — `perf::import_cost` is
    unchanged within noise.
  - **`answer_index_holds_what_the_json_scans_used_to_compute` is the test the
    change rests on.** It keeps the old SQL and compares it bucket for bucket
    against the new table over the same rows, including the shapes that made the
    old query subtle: a path with no colon, two paths in one cell, a `dn-` id
    that must not read as an Article, and a null path that still contributes its
    status. Replacing a query with a table is only a performance change if the
    table holds the same facts, and a silently narrower index reads as the data
    having changed rather than as a bug.
  - **Deletion has to reach it**, like every other derived table: `purge_old`
    and `delete_interactions_by_dates` both remove its rows.
- **Only the charted key's values are read.** One chart is drawn at a time, and
  reading every key's cost a second full scan of the join to return ~40 keys ×
  12 values per table — 150 ms per table against 23 ms for one key, which
  `idx_ctx_name_session` turns into a range scan. It also stops the cost growing
  with a customer's key count. The renderer asks for another key through
  `get_insight_tag_values` and caches what comes back on the group, so going
  back to a key is free.
- **Per-key coverage dedupes with a `GROUP BY (name, session)`, not a
  `SELECT DISTINCT`** — `idx_ctx_name_session` is `(name, session_uuid)`, so
  grouping in that order is a covering-index scan with nothing to sort, where
  the DISTINCT form built a temp b-tree over the whole join (213 ms against
  377 ms). A conversation whose context changed mid-way legitimately carries two
  values of one key, which is why the dedupe is needed at all.
- **The distinct-value count is a nested `GROUP BY (name, value)` and a count of
  the groups**, not the `COUNT(DISTINCT t.value)` it reads as: the tag table's
  primary key is `(name, value, session_uuid)`, so that order is another ordered
  index walk — 101 ms against 316 ms.
- **Tag values are capped per name** (`INSIGHT_TAG_VALUES_PER_NAME`), for the
  same reason `tag_option_rows` caps them: one key with thousands of values would
  otherwise consume a global budget and leave every other key with nothing.
- **`perf::insights_cost` is the harness**, and every number above came out of
  it rather than off a query plan. Three of the changes tried here were *slower*
  than what they replaced and were reverted; the CLI's planner disagreed with
  the bundled SQLite's twice. `CAI_BENCH_ROWS` sizes the seeded database,
  `CAI_BENCH_KEEP` leaves it behind to shape a candidate query against, and
  `CAI_TEST_DB` points it at a real one.
- `the_aggregates_partition_a_real_interaction_log` runs the real portal CSV
  through the real import and asserts the invariants a wrong join breaks — every
  per-conversation breakdown must add back up to the result set, and the result
  set must equal what `sessions_page_sql` would report as its total. It found
  both of the real bugs above. It runs **both readings**, which is where the
  "what answered" joins change shape from `session_uuid` to `log_id` and a
  mis-keyed one still returns a plausible number. It skips when the sample export
  is not checked out beside the app. Measured: 287 conversations, 2,177
  interactions, 42 context keys, 39 metadata keys — 47 ms.
