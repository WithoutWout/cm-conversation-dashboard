mod analytics_api;
mod screen_color;
mod self_update;
mod xlsx;

use analytics_api::{AnalyticsConfig, AnalyticsConfigView, AnalyticsState, FetchError, FetchOutcome};
use notify::{Config, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use rusqlite::types::ToSql;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_updater::UpdaterExt;

const WATCH_EVENT_NAME: &str = "data-folder-updated";

/// How long the watcher ignores events about a file this app just moved to the
/// Trash. Without it, accepting "delete the older exports" would be answered by
/// "Export Files Updated — reload?", about a change the user made a second ago
/// and that touches nothing they have loaded. Generous on purpose: it only
/// applies to those exact file names.
const OWN_REMOVAL_WINDOW: Duration = Duration::from_secs(10);

/// Every kind of export file: label, the pattern in its name, its extension.
/// The same three the loader reads, in the order the offer lists them.
const EXPORT_KINDS: [(&str, &str, &str); 3] = [
    ("Articles", "ArticlesExport", "json"),
    ("Dialogs", "DialogsExport", "json"),
    ("Entities", "EntitiesExport", "csv"),
];

/// How quiet the folder has to go before one change is reported.
///
/// A CM.com export drop is two or three files, and every one of them reaches
/// the watcher as several events — a create, one or more writes as the bytes
/// land, then a metadata update. The old rule was a *leading-edge* throttle:
/// report the first event immediately, ignore anything for 700 ms, then report
/// the next one and start again. A single export therefore produced a
/// notification every 700 ms for as long as the files kept being written, and
/// each one reopened a modal the user had just dismissed.
///
/// Waiting for the folder to settle instead means one drop is one notification,
/// however many files and however many writes it took.
const WATCH_QUIET_PERIOD: Duration = Duration::from_millis(900);

/// …but never stay silent longer than this. A folder written to continuously —
/// a slow copy over a network share — would otherwise never settle and never
/// report anything at all, which is a worse failure than reporting twice.
const WATCH_MAX_WAIT: Duration = Duration::from_secs(6);

/// How often the settle thread re-checks. Only ever runs while a burst is in
/// flight, and exits as soon as it has reported one.
const WATCH_POLL_INTERVAL: Duration = Duration::from_millis(150);

/// Download/install progress for [`install_update`]. Replacing the app is the
/// one operation where a silent wait is genuinely alarming.
const UPDATE_PROGRESS_EVENT: &str = "update-progress";

/// Phase updates for [`export_conversations_for_ai`], which is one long await
/// with a save dialog, a full-result query and a file write inside it.
const AI_EXPORT_PROGRESS_EVENT: &str = "ai-export-progress";

/// Phase updates for the one-time migrations [`open_db`] runs.
///
/// Opening a database is normally under a second, so it has never needed to say
/// anything. A database that has not been migrated yet is a different
/// operation: interning the contexts rewrites every row and then VACUUMs, which
/// on an 824 MB / 149k-row database is 19-64 s (warm to cold page cache) of a
/// spinner that otherwise says
/// "Opening database…" and gives no sign of being alive.
const DB_MIGRATION_EVENT: &str = "db-migrating";

/// What a migration is doing, as the renderer needs to hear it.
///
/// Only phases that are actually slow are reported. `Contexts` carries a
/// running count rather than a percentage on purpose: knowing how many rows are
/// left would cost a full scan of the widest column in the database to answer,
/// which is the very thing the migration exists to stop doing. A live count is
/// honest and free; a progress bar would be neither.
#[derive(Clone, Copy)]
enum MigrationPhase {
    /// Building `answer_index` from the interactions already stored.
    AnswerIndex,
    /// Interning `contexts`, with the number of rows moved so far.
    Contexts(i64),
    /// The VACUUM that turns the freed pages back into disk space.
    Compacting,
    /// Rebuilding `session_summary` because the rules it is derived by changed.
    Summary,
    /// Building `idx_log_session`, the id → conversation index search reads.
    SearchIndex,
    /// `ANALYZE`, because the database has outgrown its planner statistics.
    Statistics,
}

impl MigrationPhase {
    fn payload(self) -> serde_json::Value {
        match self {
            Self::AnswerIndex => serde_json::json!({ "phase": "answerIndex" }),
            Self::Contexts(done) => serde_json::json!({ "phase": "contexts", "done": done }),
            Self::Compacting => serde_json::json!({ "phase": "compacting" }),
            Self::Summary => serde_json::json!({ "phase": "summary" }),
            Self::SearchIndex => serde_json::json!({ "phase": "searchIndex" }),
            Self::Statistics => serde_json::json!({ "phase": "statistics" }),
        }
    }
}

/// Where an open reports its migration progress, if anywhere.
///
/// A borrowed closure rather than an `AppHandle`, so `open_db` stays callable
/// from the ~15 tests and the perf harnesses that have no Tauri app to hand —
/// they pass [`NO_MIGRATION_PROGRESS`] and the calls compile away.
type MigrationReporter<'a> = &'a dyn Fn(MigrationPhase);

/// The reporter for every caller that has nowhere to report to.
///
/// Only the tests and the perf harnesses use it — `set_db_path` is the one
/// production caller and it always reports — so a non-test build sees it, and
/// [`open_db`] beside it, as dead.
#[allow(dead_code)]
const NO_MIGRATION_PROGRESS: MigrationReporter<'static> = &|_| {};

/// Rows buffered before an import commits a transaction.
///
/// Each flush is one commit, so this is the commit interval as much as a buffer
/// size. Held down by the fact that the batch owns that many `csv::StringRecord`s
/// at once (~2 MiB per 1000 on real portal data).
const IMPORT_BATCH_ROWS: usize = 5000;

// ── Return types ────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct DataFiles {
    articles: Option<String>,
    dialogs: Option<String>,
    entities: Option<String>,
}

#[derive(Serialize)]
struct SourceFiles {
    articles: Option<String>,
    dialogs: Option<String>,
    entities: Option<String>,
}

#[derive(Serialize)]
struct SourceStatus {
    key: String,
    label: String,
    filename: Option<String>,
    found: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DataSourceInfo {
    selected_folder: Option<String>,
    active_folder: Option<String>,
    using_selected_folder: bool,
    watched_folder: Option<String>,
    missing_sources: Vec<String>,
    statuses: Vec<SourceStatus>,
    /// Superseded export files in this folder — what the renderer offers to
    /// delete. See `docs/export-files.md`.
    old_exports: Vec<OldExport>,
}

/// An export file a newer version of the same export has replaced.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OldExport {
    kind: String,
    filename: String,
    /// The newer file that stays, and that is the one loaded.
    kept_filename: String,
    modified_ms: Option<u64>,
    bytes: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DeleteOldExportsResult {
    deleted: Vec<String>,
    failed: Vec<DeleteOldExportFailure>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DeleteOldExportFailure {
    filename: String,
    error: String,
}

#[derive(Serialize)]
struct AppData {
    articles: serde_json::Value,
    dialogs: serde_json::Value,
    #[serde(rename = "tDialogs")]
    t_dialogs: serde_json::Value,
    entities: serde_json::Value,
    #[serde(rename = "convVars")]
    conv_vars: serde_json::Value,
    #[serde(rename = "ctxVars")]
    ctx_vars: serde_json::Value,
    files: DataFiles,
    #[serde(rename = "sourceFiles")]
    source_files: SourceFiles,
    #[serde(rename = "dataSource")]
    data_source: DataSourceInfo,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateResult {
    status: String,
    version: Option<String>,
    message: Option<String>,
    /// Release notes from `latest.json`, which CI fills from the release body.
    notes: Option<String>,
    /// Whether this copy can replace itself. False sends the UI to the manual
    /// download rather than to a button that cannot finish.
    can_self_update: bool,
    /// `"portable"` or `"managed"` — see `self_update::InstallKind`.
    mode: String,
    blocked_reason: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateProgress {
    /// `"downloading"` or `"installing"`.
    phase: String,
    downloaded: u64,
    /// Absent when the server sends no `Content-Length`.
    total: Option<u64>,
}

#[derive(Serialize)]
struct FolderSelectionResult {
    ok: bool,
    canceled: bool,
    path: Option<String>,
}

#[derive(Serialize, Clone)]
struct FolderWatchEvent {
    reason: String,
    folder: String,
}

#[derive(Deserialize)]
struct GetDataArgs {
    selected_folder: Option<String>,
}

struct SourceDefinition {
    key: &'static str,
    label: &'static str,
    pattern: &'static str,
}

// ── Conversation DB state ───────────────────────────────────────────────────

struct DbState {
    conn: Option<Connection>,
    path: Option<String>,
    /// What the Insights temp tables currently hold — see `InsightScopeCache`.
    /// Lives beside the connection because that is what the tables live on: a
    /// new connection means the tables are gone and the cache with them.
    insight_scope: InsightScopeCache,
}

impl Default for DbState {
    fn default() -> Self {
        Self {
            conn: None,
            path: None,
            insight_scope: InsightScopeCache::default(),
        }
    }
}

type SharedDbState = Arc<Mutex<DbState>>;
type SharedSearchInterrupt = Arc<Mutex<Option<Arc<rusqlite::InterruptHandle>>>>;

// ── Flagged DB state ─────────────────────────────────────────────────────────

struct FlaggedDbState {
    conn: Option<Connection>,
    path: Option<String>,
}

impl Default for FlaggedDbState {
    fn default() -> Self {
        Self {
            conn: None,
            path: None,
        }
    }
}

type SharedFlaggedDb = Arc<Mutex<FlaggedDbState>>;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FlaggedFolder {
    folder_id: i64,
    name: String,
    created_at: String,
    sort_order: i64,
    session_count: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FlaggedSessionSummary {
    flag_id: i64,
    session_uuid: String,
    flagged_at: String,
    source_db_path: String,
    culture: String,
    first_ts: String,
    interaction_count: i64,
    flagged_count: i64,
    folder_id: Option<i64>,
    notes: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FlaggedInteractionRow {
    log_id: i64,
    interaction_uuid: String,
    session_uuid: String,
    timestamp_start: String,
    timestamp_end: String,
    culture: String,
    main_interaction_type: String,
    all_interaction_types: String,
    interaction_value: String,
    output_text: String,
    article_ids: String,
    dialog_paths: String,
    tdialog_status: String,
    recognition_type: String,
    recognition_quality: f64,
    generative_ai_sources: String,
    articles: String,
    faqs_found: String,
    contexts: String,
    pages: String,
    link_click_info: String,
    feedback_info: String,
    output_metadata: String,
    recognition_details: String,
    is_flagged: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ImportResult {
    inserted: i64,
    skipped: i64,
    errors: Vec<String>,
    /// Per-phase wall clock, so the import modal's Details log can show where
    /// the time actually went instead of us guessing at it.
    timings: ImportTimings,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FinalizeResult {
    timings: ImportTimings,
}

/// Wall-clock milliseconds per import phase.
///
/// The tail phases (`summary_ms` and after) are zero on a deferred import —
/// they move to [`finalize_import_run`], which reports them separately. There
/// is no purge phase: the retention purge runs once at launch
/// ([`purge_expired_data`]), not at the end of an import.
#[derive(Serialize, Default, Clone, Copy)]
#[serde(rename_all = "camelCase")]
struct ImportTimings {
    /// CSV parse plus the row loop, including its per-batch commits.
    rows_ms: u64,
    summary_ms: u64,
    /// The planner statistics, on the rare finish that retakes them.
    stats_ms: u64,
    total_ms: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionSummary {
    session_uuid: String,
    first_ts: String,
    last_ts: String,
    interaction_count: i64,
    user_message_preview: String,
    culture: String,
    has_gen_ai: bool,
    has_neg_feedback: bool,
    has_pos_feedback: bool,
    contexts: String, // JSON from most recent interaction that has context data
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ContextOption {
    name: String,
    value: String,
    count: i64,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ContextFilter {
    name: String,
    value: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionsPage {
    sessions: Vec<SessionSummary>,
    total: i64,
    page: i64,
    timing_ms: i64,
    search_mode: String,
}

struct SessionFilterQuery {
    base_where: String,
    search_cte: String,
    filtered_from: String,
    /// The relation producing `(session_uuid, match_log_id)` for **every**
    /// matching interaction, before `search_sessions` collapses it to one row
    /// per conversation with `MIN(match_log_id)`.
    ///
    /// Only Insights reads this, to count matching turns rather than the
    /// conversations holding them. `None` means nothing narrowed the search to
    /// particular interactions — no query and no pill — in which case every
    /// interaction of every matched conversation is a match by default.
    ///
    /// It re-states SQL that `search_cte` already embeds, and deliberately
    /// re-uses the same `?N` placeholders: a positional parameter may be
    /// referenced any number of times, so the caller passes one unchanged
    /// parameter list however many times the relation appears.
    match_rows: Option<String>,
    param_values: Vec<Box<dyn ToSql>>,
    search_mode: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InteractionRow {
    log_id: i64,
    interaction_uuid: String,
    session_uuid: String,
    timestamp_start: String,
    timestamp_end: String,
    culture: String,
    main_interaction_type: String,
    all_interaction_types: String,
    interaction_value: String,
    output_text: String,
    article_ids: String,
    dialog_paths: String,
    tdialog_status: String,
    recognition_type: String,
    recognition_quality: f64,
    generative_ai_sources: String,
    articles: String,
    faqs_found: String,
    contexts: String,
    pages: String,
    link_click_info: String,
    feedback_info: String,
    output_metadata: String,
    recognition_details: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FileDialogResult {
    ok: bool,
    canceled: bool,
    paths: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FileSaveResult {
    ok: bool,
    canceled: bool,
    path: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ConversationAiExportResult {
    ok: bool,
    canceled: bool,
    jsonl_path: Option<String>,
    session_count: i64,
    feedback_count: i64,
    interaction_count: i64,
    bytes: i64,
    /// Rough, from the real byte count — enough to tell whether the file fits a
    /// context window, not a substitute for a tokenizer.
    estimated_tokens: i64,
}

/// A burst of filesystem events being waited out.
///
/// `first_seen` is only there to enforce [`WATCH_MAX_WAIT`]; the decision to
/// report is made off `last_seen`.
#[derive(Clone, Copy)]
struct PendingChange {
    first_seen: Instant,
    last_seen: Instant,
}

struct WatchState {
    watcher: Option<RecommendedWatcher>,
    watched_folder: Option<PathBuf>,
    /// The burst currently being waited out, if any. `Some` exactly while a
    /// settle thread is running — which is what keeps a stream of events from
    /// spawning one thread each.
    pending: Option<PendingChange>,
    /// Bumped every time the watch is reconfigured. A settle thread carries the
    /// generation it was spawned under and reports nothing if it no longer
    /// matches, so a thread left over from the previous folder cannot announce
    /// a change against the new one.
    generation: u64,
    /// File names this app just moved to the Trash, and when — see
    /// [`OWN_REMOVAL_WINDOW`].
    own_removals: Vec<(String, Instant)>,
}

impl Default for WatchState {
    fn default() -> Self {
        Self {
            watcher: None,
            watched_folder: None,
            pending: None,
            generation: 0,
            own_removals: Vec::new(),
        }
    }
}

type SharedWatchState = Arc<Mutex<WatchState>>;

// ── Helpers ─────────────────────────────────────────────────────────────────

fn source_definitions() -> &'static [SourceDefinition] {
    &[
        SourceDefinition {
            key: "articles",
            label: "Articles",
            pattern: "ArticlesExport",
        },
        SourceDefinition {
            key: "dialogs",
            label: "Dialogs",
            pattern: "DialogsExport",
        },
    ]
}

fn resolve_selected_folder(path: &Option<String>) -> Option<PathBuf> {
    path.as_ref()
        .map(PathBuf::from)
        .filter(|folder| folder.is_dir())
}

fn selected_folder_dirs(selected_folder: Option<&Path>) -> Vec<PathBuf> {
    selected_folder
        .map(|folder| vec![folder.to_path_buf()])
        .unwrap_or_default()
}

fn list_matching_files(dir: &Path, pattern: &str) -> Vec<PathBuf> {
    list_matching_files_ext(dir, pattern, "json")
}

fn list_matching_files_ext(dir: &Path, pattern: &str, ext: &str) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let suffix = format!(".{}", ext);
    entries
        .flatten()
        .filter_map(|entry| {
            let file_type = entry.file_type().ok()?;
            if !file_type.is_file() {
                return None;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.contains(pattern) && name.ends_with(suffix.as_str()) {
                Some(entry.path())
            } else {
                None
            }
        })
        .collect()
}

fn find_entities_file(dirs: &[PathBuf]) -> Option<PathBuf> {
    for dir in dirs {
        let mut matches = list_matching_files_ext(dir, "EntitiesExport", "csv");
        matches.sort_by(|left, right| file_sort_key(right).cmp(&file_sort_key(left)));
        if let Some(path) = matches.into_iter().next() {
            return Some(path);
        }
    }
    None
}

fn file_sort_key(path: &Path) -> (SystemTime, String) {
    let modified = fs::metadata(path)
        .and_then(|meta| meta.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let name = path
        .file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    (modified, name)
}

fn newest_matching_file(dir: &Path, pattern: &str) -> Option<PathBuf> {
    let mut matches = list_matching_files(dir, pattern);
    matches.sort_by(|left, right| file_sort_key(right).cmp(&file_sort_key(left)));
    matches.into_iter().next()
}

fn file_name_of(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The date in an export's name: `..._ArticlesExport_2026-03-20.json`. ISO, so
/// two of them compare as strings.
fn export_name_date(name: &str) -> Option<String> {
    let re = regex::Regex::new(r"\d{4}-\d{2}-\d{2}").ok()?;
    re.find(name).map(|found| found.as_str().to_string())
}

/// The file the loader reads for this kind, and the older versions of it.
///
/// Being older by modification time is what makes the loader skip a file, but
/// it is not enough to offer it for deletion, because this ends in a delete:
///
/// - **Same export only.** A folder can hold `..._nl_ArticlesExport_...` and
///   `..._de_ArticlesExport_...`. The text before the pattern names the project
///   and culture, and a file with another one is not a version of this file.
/// - **Never a file whose name says it is newer.** A download or a sync can give
///   an old file a fresh modification time. The loader then reads the old one,
///   and offering to delete the actually newer export would make that permanent.
fn older_versions(dir: &Path, pattern: &str, ext: &str) -> Option<(PathBuf, Vec<PathBuf>)> {
    let mut matches = list_matching_files_ext(dir, pattern, ext);
    matches.sort_by(|left, right| file_sort_key(right).cmp(&file_sort_key(left)));
    let mut files = matches.into_iter();
    let kept = files.next()?;
    let kept_name = file_name_of(&kept);
    let kept_prefix = kept_name.split(pattern).next().unwrap_or_default().to_string();
    let kept_date = export_name_date(&kept_name);
    let older = files
        .filter(|path| {
            let name = file_name_of(path);
            let same_export = name.split(pattern).next() == Some(kept_prefix.as_str());
            let named_newer = matches!(
                (export_name_date(&name), kept_date.as_ref()),
                (Some(date), Some(kept)) if date.as_str() > kept.as_str()
            );
            same_export && !named_newer
        })
        .collect();
    Some((kept, older))
}

/// What can be offered for deletion. `loaded` says whether a kind's newest file
/// actually yielded content: a truncated or corrupt new export loads as empty,
/// and that is the moment the previous version is the only good copy left.
fn old_export_files(dir: &Path, loaded: impl Fn(&str) -> bool) -> Vec<OldExport> {
    let mut out = Vec::new();
    for (kind, pattern, ext) in EXPORT_KINDS {
        if !loaded(kind) {
            continue;
        }
        let Some((kept, older)) = older_versions(dir, pattern, ext) else {
            continue;
        };
        for path in older {
            let meta = fs::metadata(&path).ok();
            out.push(OldExport {
                kind: kind.to_string(),
                filename: file_name_of(&path),
                kept_filename: file_name_of(&kept),
                modified_ms: meta
                    .as_ref()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as u64),
                bytes: meta.map(|m| m.len()).unwrap_or(0),
            });
        }
    }
    out.sort_by(|a, b| {
        let rank = |kind: &str| EXPORT_KINDS.iter().position(|k| k.0 == kind);
        rank(&a.kind)
            .cmp(&rank(&b.kind))
            .then(b.modified_ms.cmp(&a.modified_ms))
    });
    out
}

/// Remove the named files, each only if it is an older version **right now**.
///
/// The names come from the renderer and are never turned into paths: a name is
/// looked up among the older versions read from the folder at this moment, so
/// nothing else can be reached, neither a path nor the file being loaded, and a
/// file that became the newest since the offer was shown is refused.
fn remove_older_exports(
    dir: &Path,
    filenames: &[String],
    remove: impl Fn(&Path) -> Result<(), String>,
) -> DeleteOldExportsResult {
    let removable: HashMap<String, PathBuf> = EXPORT_KINDS
        .iter()
        .filter_map(|(_, pattern, ext)| older_versions(dir, pattern, ext))
        .flat_map(|(_, older)| older)
        .map(|path| (file_name_of(&path), path))
        .collect();
    let mut result = DeleteOldExportsResult {
        deleted: Vec::new(),
        failed: Vec::new(),
    };
    for filename in filenames {
        let outcome = match removable.get(filename) {
            Some(path) => remove(path),
            None => Err("It is no longer an older version of an export.".to_string()),
        };
        match outcome {
            Ok(()) => result.deleted.push(filename.clone()),
            Err(error) => result.failed.push(DeleteOldExportFailure {
                filename: filename.clone(),
                error,
            }),
        }
    }
    result
}

/// To the Trash or Recycle Bin, not gone. On macOS through `NSFileManager`: the
/// crate's default asks Finder through `osascript`, which prompts for permission
/// to control Finder, for a button the user just pressed.
fn move_to_trash(path: &Path) -> Result<(), String> {
    #[allow(unused_mut)]
    let mut trash = trash::TrashContext::default();
    #[cfg(target_os = "macos")]
    {
        use trash::macos::{DeleteMethod, TrashContextExtMacos};
        trash.set_delete_method(DeleteMethod::NsFileManager);
    }
    trash.delete(path).map_err(|e| e.to_string())
}

fn find_source_files(dirs: &[PathBuf]) -> HashMap<&'static str, PathBuf> {
    let mut found = HashMap::new();
    for definition in source_definitions() {
        for dir in dirs {
            if let Some(path) = newest_matching_file(dir, definition.pattern) {
                found.insert(definition.key, path);
                break;
            }
        }
    }
    found
}

/// Lift the `Articles` array out of the export.
///
/// **`take`, never `cloned`.** The parsed document is dropped on the next
/// line, so cloning the subtree copied ~11 MB of `Value` tree for the sole
/// purpose of throwing the original away — measured at 69 ms against 23 ms
/// for the move, on the real export. `take` leaves `Null` behind in a value
/// nothing reads again. The same applies to every extractor below.
fn extract_articles(content: &str) -> serde_json::Value {
    serde_json::from_str::<serde_json::Value>(content)
        .ok()
        .and_then(|mut json| json.get_mut("Articles").map(serde_json::Value::take))
        .unwrap_or(serde_json::Value::Array(vec![]))
}

fn extract_entities(content: &str) -> serde_json::Value {
    // Pipe-delimited CSV with header:
    // Name|Type|Description|Words|WordFixed|WordInBetween|WordOptionPosition|Expression
    let mut lines = content.lines();
    // Skip header row
    let _ = lines.next();
    // Use a Vec to preserve insertion order and a HashMap for O(1) lookup
    let mut ordered: Vec<(String, String, String, Vec<serde_json::Value>)> = Vec::new();
    let mut order_index: HashMap<String, usize> = HashMap::new();
    for line in lines {
        let cols: Vec<&str> = line.splitn(8, '|').collect();
        if cols.len() < 4 {
            continue;
        }
        let name = cols[0].trim().to_string();
        let entity_type = cols[1].trim().to_string();
        // Parsed and kept. It was read and thrown away for as long as this
        // extractor has existed, which made the one field describing what an
        // entity is *for* the one field you could not search.
        let description = cols[2].trim().to_string();
        let words_text = cols[3].trim().to_string();
        if name.is_empty() || words_text.is_empty() {
            continue;
        }
        let word_fixed = cols.get(4).map(|s| s.trim()).unwrap_or("").to_string();
        let word_in_between = cols.get(5).map(|s| s.trim()).unwrap_or("").to_string();
        let word_option_position = cols.get(6).map(|s| s.trim()).unwrap_or("").to_string();
        let expression = cols.get(7).map(|s| s.trim()).unwrap_or("").to_string();
        let word_obj = serde_json::json!({
            "text": words_text,
            "wordFixed": word_fixed,
            "wordInBetween": word_in_between,
            "wordOptionPosition": word_option_position,
            "expression": expression,
        });
        if let Some(&idx) = order_index.get(&name) {
            ordered[idx].3.push(word_obj);
            // One row per word, and only the first carries the description on
            // some exports — so take the first non-empty rather than the first.
            if ordered[idx].2.is_empty() {
                ordered[idx].2 = description;
            }
        } else {
            let idx = ordered.len();
            order_index.insert(name.clone(), idx);
            ordered.push((name, entity_type, description, vec![word_obj]));
        }
    }
    let result: Vec<serde_json::Value> = ordered
        .into_iter()
        .map(|(name, entity_type, description, words)| {
            serde_json::json!({
                "name": name,
                "type": entity_type,
                "description": description,
                "words": words,
            })
        })
        .collect();
    serde_json::Value::Array(result)
}

fn extract_dialogs(
    content: &str,
) -> (
    serde_json::Value,
    serde_json::Value,
    serde_json::Value,
    serde_json::Value,
) {
    // Four subtrees moved out of one parsed document — see `extract_articles`
    // for why none of them is cloned. Each key is taken once and the keys are
    // disjoint, so the borrows never overlap.
    let mut json = serde_json::from_str::<serde_json::Value>(content)
        .unwrap_or_else(|_| serde_json::Value::Object(serde_json::Map::new()));
    let dialogs = json
        .pointer_mut("/dialogs/result")
        .map(serde_json::Value::take)
        .unwrap_or(serde_json::Value::Array(vec![]));
    let t_dialogs = match json.get_mut("tDialogs") {
        Some(value @ serde_json::Value::Array(_)) => value.take(),
        Some(obj) => obj
            .pointer_mut("/result")
            .map(serde_json::Value::take)
            .unwrap_or(serde_json::Value::Array(vec![])),
        None => serde_json::Value::Array(vec![]),
    };
    let conv_vars = json
        .get_mut("conversationVariables")
        .map(serde_json::Value::take)
        .unwrap_or(serde_json::Value::Array(vec![]));
    let ctx_vars = json
        .get_mut("contextVariables")
        .map(serde_json::Value::take)
        .unwrap_or(serde_json::Value::Array(vec![]));
    (dialogs, t_dialogs, conv_vars, ctx_vars)
}

fn emit_watch_event(app: &AppHandle, folder: &Path, reason: &str) {
    let payload = FolderWatchEvent {
        reason: reason.to_string(),
        folder: folder.to_string_lossy().into_owned(),
    };
    let _ = app.emit(WATCH_EVENT_NAME, payload);
}

fn matches_any_source(path: &Path) -> bool {
    let Some(name) = path.file_name().map(|value| value.to_string_lossy()) else {
        return false;
    };
    if name.ends_with(".json")
        && source_definitions()
            .iter()
            .any(|definition| name.contains(definition.pattern))
    {
        return true;
    }
    // Also watch for the optional EntitiesExport CSV
    name.ends_with(".csv") && name.contains("EntitiesExport")
}

/// Is every export file this event mentions one this app just moved to the
/// Trash? Matched on the file name: the watch is one folder, not recursive, and
/// FSEvents may report the path by another spelling (`/tmp`, `/private/tmp`).
fn event_is_own_removal(
    event: &notify::Event,
    own_removals: &[(String, Instant)],
    now: Instant,
) -> bool {
    event
        .paths
        .iter()
        .filter(|path| matches_any_source(path))
        .all(|path| {
            let name = file_name_of(path);
            own_removals.iter().any(|(removed, at)| {
                *removed == name && now.duration_since(*at) < OWN_REMOVAL_WINDOW
            })
        })
}

fn should_emit_for_event(event: &notify::Event) -> bool {
    if !matches!(
        event.kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) | EventKind::Any
    ) {
        return false;
    }
    event.paths.iter().any(|path| matches_any_source(path))
}

/// Has this burst of filesystem events finished, so the one notification it
/// earns can go out?
///
/// Two ways to be done, and they answer different questions. `settled` is the
/// normal one: nothing has touched the folder for [`WATCH_QUIET_PERIOD`], so
/// whatever was being written has landed. `overdue` is the safety valve for a
/// folder that never goes quiet — a slow copy over a network share — where
/// waiting for silence would mean never reporting anything at all.
fn burst_has_settled(pending: PendingChange, now: Instant) -> bool {
    now.duration_since(pending.last_seen) >= WATCH_QUIET_PERIOD
        || now.duration_since(pending.first_seen) >= WATCH_MAX_WAIT
}

fn path_uses_selected_folder(path: &Path, selected_folder: Option<&Path>) -> bool {
    selected_folder
        .and_then(|folder| path.parent().map(|parent| parent == folder))
        .unwrap_or(false)
}

fn configure_folder_watch(
    app: &AppHandle,
    watch_state: &SharedWatchState,
    selected_folder: Option<PathBuf>,
) {
    let mut state = watch_state.lock().expect("watch state lock poisoned");

    state.watcher = None;
    state.watched_folder = None;
    state.pending = None;
    state.own_removals.clear();
    state.generation = state.generation.wrapping_add(1);
    let generation = state.generation;

    let Some(folder) = selected_folder.filter(|path| path.is_dir()) else {
        return;
    };

    let app_handle = app.clone();
    let state_handle = Arc::clone(watch_state);
    let watch_folder = folder.clone();
    let event_folder = folder.clone();

    let watcher_result = RecommendedWatcher::new(
        move |result: notify::Result<notify::Event>| {
            let Ok(event) = result else {
                return;
            };
            if !should_emit_for_event(&event) {
                return;
            }

            let now = Instant::now();
            let mut state = state_handle.lock().expect("watch state lock poisoned");
            if state.generation != generation {
                return;
            }
            if event_is_own_removal(&event, &state.own_removals, now) {
                return;
            }
            match state.pending.as_mut() {
                // A burst is already being waited out — extend it and let the
                // thread that owns it do the reporting.
                Some(pending) => {
                    pending.last_seen = now;
                    return;
                }
                None => {
                    state.pending = Some(PendingChange {
                        first_seen: now,
                        last_seen: now,
                    })
                }
            }
            drop(state);

            let thread_state = Arc::clone(&state_handle);
            let thread_app = app_handle.clone();
            let thread_folder = event_folder.clone();
            std::thread::spawn(move || {
                loop {
                    std::thread::sleep(WATCH_POLL_INTERVAL);
                    let mut state = thread_state.lock().expect("watch state lock poisoned");
                    if state.generation != generation {
                        return;
                    }
                    let Some(pending) = state.pending else {
                        return;
                    };
                    if !burst_has_settled(pending, Instant::now()) {
                        continue;
                    }
                    // Cleared under the same lock that decided to report, so a
                    // write landing right now starts a fresh burst rather than
                    // being folded into one already on its way out.
                    state.pending = None;
                    drop(state);
                    emit_watch_event(&thread_app, &thread_folder, "filesystem-change");
                    return;
                }
            });
        },
        Config::default(),
    );

    let Ok(mut watcher) = watcher_result else {
        return;
    };

    if watcher
        .watch(&watch_folder, RecursiveMode::NonRecursive)
        .is_ok()
    {
        state.watched_folder = Some(watch_folder);
        state.watcher = Some(watcher);
    }
}

// ── Commands ─────────────────────────────────────────────────────────────────

/// Load the content exports from the selected folder.
///
/// **Off the main thread.** A synchronous command runs on the main thread,
/// which on macOS is also the thread WebKit paints on — so for as long as the
/// ~20 MB of export JSON took to parse and serialise, the window could not be
/// moved or resized and the "Loading…" spinner stood still. Measured on the
/// real Efteling export: 130–165 ms in a release build and ~1.2 s under
/// `tauri dev`, on every load and on every reload a folder change triggers.
#[tauri::command]
async fn get_data(
    app: AppHandle,
    watch_state: State<'_, SharedWatchState>,
    args: Option<GetDataArgs>,
) -> Result<AppData, String> {
    let watch_state = watch_state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || load_app_data(&app, &watch_state, args))
        .await
        .map_err(|e| e.to_string())
}

fn load_app_data(
    app: &AppHandle,
    watch_state: &SharedWatchState,
    args: Option<GetDataArgs>,
) -> AppData {
    let selected_folder = args.and_then(|value| value.selected_folder);
    let selected_folder_path = resolve_selected_folder(&selected_folder);
    let dirs = selected_folder_dirs(selected_folder_path.as_deref());
    let source_paths = find_source_files(&dirs);

    let mut articles = serde_json::Value::Array(vec![]);
    let mut dialogs = serde_json::Value::Array(vec![]);
    let mut t_dialogs = serde_json::Value::Array(vec![]);
    let mut entities = serde_json::Value::Array(vec![]);
    let mut conv_vars = serde_json::Value::Array(vec![]);
    let mut ctx_vars = serde_json::Value::Array(vec![]);
    let mut files = DataFiles {
        articles: None,
        dialogs: None,
        entities: None,
    };
    let mut source_files = SourceFiles {
        articles: None,
        dialogs: None,
        entities: None,
    };

    if let Some(path) = source_paths.get("articles") {
        if let Ok(content) = fs::read_to_string(path) {
            articles = extract_articles(&content);
            let filename = path.file_name().map(|n| n.to_string_lossy().into_owned());
            files.articles = filename.clone();
            source_files.articles = filename;
        }
    }

    if let Some(path) = source_paths.get("dialogs") {
        if let Ok(content) = fs::read_to_string(path) {
            let (loaded_dialogs, loaded_t_dialogs, loaded_conv_vars, loaded_ctx_vars) =
                extract_dialogs(&content);
            dialogs = loaded_dialogs;
            t_dialogs = loaded_t_dialogs;
            conv_vars = loaded_conv_vars;
            ctx_vars = loaded_ctx_vars;
            let filename = path.file_name().map(|n| n.to_string_lossy().into_owned());
            files.dialogs = filename.clone();
            source_files.dialogs = filename;
        }
    }

    if let Some(path) = find_entities_file(&dirs) {
        if let Ok(content) = fs::read_to_string(&path) {
            entities = extract_entities(&content);
            let filename = path.file_name().map(|n| n.to_string_lossy().into_owned());
            files.entities = filename.clone();
            source_files.entities = filename;
        }
    }

    let selected_folder_ref = selected_folder_path.as_deref();
    let using_selected_folder = selected_folder_path.is_some()
        && source_paths
            .values()
            .all(|path| path_uses_selected_folder(path, selected_folder_ref));

    let active_folder = selected_folder_path
        .as_ref()
        .map(|path| path.to_string_lossy().into_owned());

    configure_folder_watch(app, watch_state, selected_folder_path.clone());

    let watched_folder = watch_state
        .lock()
        .ok()
        .and_then(|state| state.watched_folder.clone());

    // Deleting works on the watched folder, so nothing is offered without one.
    let has_items = |value: &serde_json::Value| value.as_array().is_some_and(|a| !a.is_empty());
    let old_exports = watched_folder
        .as_deref()
        .map(|folder| {
            old_export_files(folder, |kind| match kind {
                "Articles" => has_items(&articles),
                "Dialogs" => has_items(&dialogs) || has_items(&t_dialogs),
                _ => has_items(&entities),
            })
        })
        .unwrap_or_default();

    let watched_folder = watched_folder.map(|path| path.to_string_lossy().into_owned());

    let statuses = source_definitions()
        .iter()
        .map(|definition| {
            let filename = source_paths.get(definition.key).and_then(|path| {
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            });
            SourceStatus {
                key: definition.key.to_string(),
                label: definition.label.to_string(),
                found: filename.is_some(),
                filename,
            }
        })
        .collect::<Vec<_>>();

    let missing_sources = statuses
        .iter()
        .filter(|status| !status.found)
        .map(|status| status.label.clone())
        .collect::<Vec<_>>();

    AppData {
        articles,
        dialogs,
        t_dialogs,
        entities,
        conv_vars,
        ctx_vars,
        files,
        source_files,
        data_source: DataSourceInfo {
            selected_folder,
            active_folder,
            using_selected_folder,
            watched_folder,
            missing_sources,
            statuses,
            old_exports,
        },
    }
}

/// Move superseded export files to the Trash. Takes file names only; the folder
/// is the one this app is watching, never one the renderer names. See
/// `remove_older_exports` for why the names are safe.
#[tauri::command]
async fn delete_old_exports(
    watch_state: State<'_, SharedWatchState>,
    filenames: Vec<String>,
) -> Result<DeleteOldExportsResult, String> {
    let watch_state = watch_state.inner().clone();
    let folder = watch_state
        .lock()
        .map_err(|e| e.to_string())?
        .watched_folder
        .clone()
        .ok_or("No data folder is being watched.")?;
    tauri::async_runtime::spawn_blocking(move || {
        remove_older_exports(&folder, &filenames, |path| {
            // Marked before the move, or its events could beat the mark.
            if let Ok(mut state) = watch_state.lock() {
                let now = Instant::now();
                state
                    .own_removals
                    .retain(|(_, at)| now.duration_since(*at) < OWN_REMOVAL_WINDOW);
                state.own_removals.push((file_name_of(path), now));
            }
            move_to_trash(path)
        })
    })
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
fn resize_to_available_height(app: tauri::AppHandle, height: f64, y: f64) -> Result<(), String> {
    let win = app
        .get_webview_window("main")
        .ok_or("main window not found")?;
    let scale = win.scale_factor().map_err(|e| e.to_string())?;
    let outer = win.outer_size().map_err(|e| e.to_string())?;
    let inner = win.inner_size().map_err(|e| e.to_string())?;
    let outer_pos = win.outer_position().map_err(|e| e.to_string())?;
    let current_w = outer.width as f64 / scale;
    let current_x = outer_pos.x as f64 / scale;
    // set_size sets the inner (client area) size, not the outer size.
    // Subtract the non-client chrome height (title bar + borders) so the
    // outer frame stays within the available area and does not overlap the taskbar.
    let chrome_h = (outer.height as f64 - inner.height as f64) / scale;
    let inner_h = (height - chrome_h).max(100.0);
    win.set_size(tauri::Size::Logical(tauri::LogicalSize {
        width: current_w,
        height: inner_h,
    }))
    .map_err(|e| e.to_string())?;
    win.set_position(tauri::Position::Logical(tauri::LogicalPosition {
        x: current_x,
        y,
    }))
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn open_url(app: tauri::AppHandle, url: String) {
    use tauri_plugin_opener::OpenerExt;
    if url.starts_with("https://") || url.starts_with("http://") || url.starts_with("tel:") {
        // Spawn in a detached thread so a blocking OS shell call (e.g. Windows
        // ShellExecute waiting on a security policy or UAC prompt) never
        // freezes the Tauri command executor or the UI.
        std::thread::spawn(move || {
            let _ = app.opener().open_url(url, None::<String>);
        });
    }
}

#[tauri::command]
fn open_preview_window(app: tauri::AppHandle, url: String) -> Result<(), String> {
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Err("Invalid URL: only http/https allowed".to_string());
    }
    let parsed: tauri::Url = url
        .parse()
        .map_err(|e: <tauri::Url as std::str::FromStr>::Err| e.to_string())?;
    let label = "url-preview";
    // If a preview window is already open, close it first so we re-open fresh
    if let Some(win) = app.get_webview_window(label) {
        let _ = win.close();
    }
    let truncated;
    let title = if url.len() > 80 {
        truncated = format!("...{}", &url[url.len() - 80..]);
        &truncated
    } else {
        &url
    };
    tauri::WebviewWindowBuilder::new(&app, label, tauri::WebviewUrl::External(parsed))
        .title(title)
        .inner_size(1200.0, 800.0)
        .resizable(true)
        .build()
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
async fn select_data_folder(app: AppHandle) -> FolderSelectionResult {
    use tauri_plugin_dialog::DialogExt;
    use tokio::sync::oneshot;

    let (tx, rx) = oneshot::channel::<Option<PathBuf>>();

    app.dialog().file().pick_folder(move |path| {
        let p: Option<PathBuf> = path.and_then(|folder| folder.into_path().ok());
        let _ = tx.send(p);
    });

    match rx.await.ok().flatten() {
        Some(path) => FolderSelectionResult {
            ok: true,
            canceled: false,
            path: Some(path.to_string_lossy().into_owned()),
        },
        None => FolderSelectionResult {
            ok: false,
            canceled: true,
            path: None,
        },
    }
}

/// Build the updater, asking for the portable artifact when this is a portable
/// copy.
///
/// `self_update::updater_target` returns `Some("windows-portable")` only for a
/// bare `.exe`, which is what routes it to the plain zip in `latest.json`
/// instead of the NSIS setup it cannot run.
fn updater_for(app: &tauri::AppHandle) -> Result<tauri_plugin_updater::Updater, String> {
    let mut builder = app.updater_builder();
    if let Some(target) = self_update::updater_target() {
        builder = builder.target(target);
    }
    builder.build().map_err(|e| e.to_string())
}

/// Why this copy cannot replace itself, if it cannot.
///
/// Answered *before* an update is offered, so the UI can show a working manual
/// download rather than a button that fails halfway through the swap.
fn self_update_blocker() -> Option<String> {
    if cfg!(debug_assertions) {
        return Some("Updates are installed manually in a development build.".into());
    }
    if self_update::install_kind() == self_update::InstallKind::Portable
        && !self_update::exe_dir_writable()
    {
        return Some(format!(
            "This copy is in a folder it cannot write to ({}). Move it somewhere \
             like your Documents folder, or download the new version manually.",
            self_update::current_exe_dir()
                .map(|d| d.display().to_string())
                .unwrap_or_else(|_| "unknown location".into())
        ));
    }
    None
}

#[tauri::command]
async fn check_for_updates(app: tauri::AppHandle) -> UpdateResult {
    let blocker = self_update_blocker();
    let mode = self_update::install_kind().as_str().to_string();

    let base = UpdateResult {
        status: "up-to-date".into(),
        version: None,
        message: None,
        notes: None,
        can_self_update: blocker.is_none(),
        mode,
        blocked_reason: blocker,
    };

    let updater = match updater_for(&app) {
        Ok(u) => u,
        Err(e) => {
            return UpdateResult {
                status: "error".into(),
                message: Some(e),
                ..base
            }
        }
    };

    match updater.check().await {
        Ok(Some(update)) => UpdateResult {
            status: "available".into(),
            version: Some(update.version.clone()),
            notes: update.body.clone(),
            ..base
        },
        Ok(None) => base,
        Err(e) => UpdateResult {
            status: "error".into(),
            message: Some(e.to_string()),
            ..base
        },
    }
}

/// Download and install the pending update, then restart into it.
///
/// The download comes from `tauri-plugin-updater`, which verifies the minisign
/// signature before returning the bytes — see `self_update`'s module docs for
/// why the install half is ours and the download half is not.
#[tauri::command]
async fn install_update(app: tauri::AppHandle) -> Result<(), String> {
    if let Some(reason) = self_update_blocker() {
        return Err(reason);
    }

    let updater = updater_for(&app)?;
    let update = updater
        .check()
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "There is no update to install.".to_string())?;

    let emitter = app.clone();
    let mut downloaded: u64 = 0;
    let bytes = update
        .download(
            move |chunk, total| {
                downloaded += chunk as u64;
                let _ = emitter.emit(
                    UPDATE_PROGRESS_EVENT,
                    UpdateProgress {
                        phase: "downloading".into(),
                        downloaded,
                        total,
                    },
                );
            },
            || {},
        )
        .await
        .map_err(|e| format!("Download failed: {e}"))?;

    let _ = app.emit(
        UPDATE_PROGRESS_EVENT,
        UpdateProgress {
            phase: "installing".into(),
            downloaded: bytes.len() as u64,
            total: Some(bytes.len() as u64),
        },
    );

    match self_update::install_kind() {
        self_update::InstallKind::Portable => {
            let exe = self_update::apply_portable_zip(&bytes)?;
            log::info!(target: "update", "installed {} into {}", update.version, exe.display());
            self_update::relaunch(&app, &exe)
        }
        self_update::InstallKind::Managed => {
            update
                .install(bytes)
                .map_err(|e| format!("Install failed: {e}"))?;
            // Windows never reaches this — its installer exits the app itself.
            app.restart();
        }
    }
}

#[tauri::command]
fn get_version(app: tauri::AppHandle) -> String {
    app.package_info().version.to_string()
}

// ── DB helpers ───────────────────────────────────────────────────────────────

const DB_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS interactions (
    log_id                  INTEGER PRIMARY KEY,
    interaction_uuid        TEXT NOT NULL,
    session_uuid            TEXT NOT NULL,
    timestamp_start         TEXT NOT NULL,
    timestamp_end           TEXT,
    culture                 TEXT,
    main_interaction_type   TEXT,
    all_interaction_types   TEXT,
    interaction_value       TEXT,
    output_text             TEXT,
    article_ids             TEXT,
    dialog_paths            TEXT,
    tdialog_status          TEXT,
    recognition_type        TEXT,
    recognition_quality     REAL,
    generative_ai_sources   TEXT,
    articles                TEXT,
    faqs_found              TEXT,
    contexts                TEXT,
    contexts_id             INTEGER,
    pages                   TEXT,
    link_click_info         TEXT,
    feedback_info           TEXT,
    output_metadata         TEXT,
    recognition_details     TEXT,
    imported_at             INTEGER NOT NULL
);
-- Every index here is maintained on every inserted row, so each one is a tax on
-- import speed. Three former indexes were removed after checking the plans of
-- the queries that were supposed to use them; see DROP_DEAD_INDEXES below.
CREATE INDEX IF NOT EXISTS idx_timestamp     ON interactions(timestamp_start);
CREATE INDEX IF NOT EXISTS idx_session_ts    ON interactions(session_uuid, timestamp_start);
CREATE INDEX IF NOT EXISTS idx_session_log   ON interactions(session_uuid, log_id);
CREATE INDEX IF NOT EXISTS idx_recog_quality ON interactions(recognition_quality) WHERE recognition_quality > 0;
CREATE TABLE IF NOT EXISTS context_index (
    name         TEXT NOT NULL,
    value        TEXT NOT NULL,
    session_uuid TEXT NOT NULL,
    PRIMARY KEY (name, value, session_uuid)
);
CREATE INDEX IF NOT EXISTS idx_ctx_session ON context_index(session_uuid);
CREATE INDEX IF NOT EXISTS idx_ctx_name_session ON context_index(name, session_uuid);
-- The bot-side counterpart of context_index: the `OutputMetadata` key/value
-- pairs an answer carried, lifted out of the JSON at import time.
--
-- A separate table rather than a `kind` column on context_index: adding one
-- would change that table's primary key on every existing database, and the
-- two are read by different filters that must stay independently indexable.
-- Same shape and same two indexes, because the queries are the same shape too.
CREATE TABLE IF NOT EXISTS metadata_index (
    name         TEXT NOT NULL,
    value        TEXT NOT NULL,
    session_uuid TEXT NOT NULL,
    PRIMARY KEY (name, value, session_uuid)
);
CREATE INDEX IF NOT EXISTS idx_meta_session ON metadata_index(session_uuid);
CREATE INDEX IF NOT EXISTS idx_meta_name_session ON metadata_index(name, session_uuid);
-- The entities the recognizer found in a user turn, lifted out of the
-- `recognition_details` JSON so searching for one is a scan of a small narrow
-- table instead of a JSON parse of every interaction in the database.
--
-- Deliberately carries no secondary index: the search is a substring LIKE,
-- which no index can serve, and every extra b-tree here is a per-row tax on
-- import. WITHOUT ROWID keeps it to a single write per entity match.
CREATE TABLE IF NOT EXISTS entity_index (
    log_id       INTEGER NOT NULL,
    session_uuid TEXT NOT NULL,
    entity_id    INTEGER,
    name         TEXT NOT NULL,
    matched      TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (log_id, name)
) WITHOUT ROWID;
-- What an answer came from, lifted out of `article_ids` and `dialog_paths` at
-- import time — the third table of the same family as `entity_index` and
-- `metadata_index`, and for the same reason.
--
-- Every Insights read used to answer "which Articles / Dialogs / nodes / exit
-- statuses does this result set involve?" with `json_each` over the matched
-- rows of `interactions`. That table is by far the largest thing in the file
-- (553 MB of an 824 MB database on the reference export, because `contexts`
-- alone is 173 MB of it), so those two charts were reading hundreds of
-- megabytes to produce fifteen bars — and they were the bulk of every read:
-- `dialog_paths` and `article_ids` together measured 70-90% of the total.
--
-- Worse, the cost did not shrink with the search. The planner has no statistics
-- for the resolved temp table, so it drove from `interactions` and probed the
-- scope per row: a search matching 1331 conversations cost *more* (4954 ms)
-- than no filter at all (461 ms). Pinning the join order with `CROSS JOIN` was
-- measured and rejected — it wins narrow and loses wide, and `ANALYZE` on the
-- temp table does not settle it either. This table removes the question
-- instead. Measured on the same 149k-interaction database: 12.7 s to 51 ms
-- narrow, 14.4 s to 118 ms wide.
--
-- One row per (turn, kind, value), so `COUNT(*)` here is `COUNT(DISTINCT
-- log_id)` there and the interactions reading needs no DISTINCT at all; the
-- conversations reading still counts distinct sessions. `WITHOUT ROWID` keeps
-- it to one write per fact, as `entity_index` does.
--
-- `idx_answer_session` is what the conversations reading joins on; the
-- interactions reading probes the primary key by `log_id`. There is
-- deliberately no index on `(kind, value)` — nothing reads this table that way
-- yet, and every extra b-tree is a per-row tax on import. Add one with the
-- query that needs it (the `#ID` search is the obvious candidate), not before.
CREATE TABLE IF NOT EXISTS answer_index (
    log_id       INTEGER NOT NULL,
    session_uuid TEXT NOT NULL,
    kind         INTEGER NOT NULL,
    value        TEXT NOT NULL,
    PRIMARY KEY (log_id, kind, value)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS idx_answer_session ON answer_index(session_uuid, kind);
-- The session context JSON, stored once per distinct value instead of once per
-- turn.
--
-- `interactions.contexts` was **173 MB of an 824 MB database** — 21% of the
-- whole file — holding only 15,404 distinct values across 149,761 rows. The
-- context of a session barely changes between its turns, and CM.com repeats the
-- whole blob on every one of them; at ~1.2 KB each that is comfortably past
-- SQLite's inline-payload limit, so every row spilled onto overflow pages and
-- every scan of `interactions` paid for them.
--
-- Interning it took `interactions` from 553 MB to 262 MB and the file from
-- 824 MB to 531 MB. Nothing about what the app shows changes: the readers
-- resolve the reference back to the same JSON.
--
-- **The index is on a hash, not on the JSON.** A `UNIQUE` constraint on `json`
-- is the obvious spelling and it costs a second full copy of every blob in the
-- index — measured at **67 MB against 0.18 MB** for the hash index, which is
-- most of the saving given back. Lookup is by hash *and* json, so a collision
-- (or a change to the hash function) can only ever cost a duplicate blob row;
-- it can never return the wrong context. That is what makes a non-cryptographic
-- hash the right tool here.
CREATE TABLE IF NOT EXISTS context_blobs (
    id   INTEGER PRIMARY KEY,
    hash INTEGER NOT NULL,
    json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_context_blobs_hash ON context_blobs(hash);
-- Every (name, value) a stored context set carries, per set. `context_index`
-- answers "did this *conversation* ever carry X"; this answers "did this
-- *interaction* carry X", which is what CM.com's dashboards filter and group
-- on — a conversation that switched from web to app is web for its first turns
-- and app for the rest. Keyed by the set, not the interaction: the sets are
-- deduplicated, so this stays a few hundred thousand narrow rows however many
-- interactions share them. See docs/insights.md → "Counted as CM.com counts".
CREATE TABLE IF NOT EXISTS context_pairs (
    name    TEXT NOT NULL,
    value   TEXT NOT NULL,
    blob_id INTEGER NOT NULL,
    PRIMARY KEY (name, value, blob_id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS idx_context_pairs_blob ON context_pairs(blob_id, name);
CREATE TABLE IF NOT EXISTS session_summary (
    session_uuid                     TEXT PRIMARY KEY,
    first_ts                         TEXT NOT NULL,
    last_ts                          TEXT NOT NULL,
    interaction_count                INTEGER NOT NULL DEFAULT 0,
    culture                          TEXT NOT NULL DEFAULT '',
    first_user_message               TEXT NOT NULL DEFAULT '',
    contexts_snapshot                TEXT NOT NULL DEFAULT '',
    has_real_user_input              INTEGER NOT NULL DEFAULT 0,
    has_gen_ai                       INTEGER NOT NULL DEFAULT 0,
    has_neg_feedback                 INTEGER NOT NULL DEFAULT 0,
    has_pos_feedback                 INTEGER NOT NULL DEFAULT 0,
    min_positive_recognition_quality REAL NOT NULL DEFAULT 0,
    has_zero_recog                   INTEGER NOT NULL DEFAULT 0,
    updated_at                       INTEGER NOT NULL DEFAULT 0,
    last_log_id                      INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_summary_first_ts ON session_summary(first_ts DESC);
CREATE INDEX IF NOT EXISTS idx_summary_real_first ON session_summary(has_real_user_input, first_ts DESC);
CREATE INDEX IF NOT EXISTS idx_summary_genai_first ON session_summary(has_gen_ai, first_ts DESC);
CREATE INDEX IF NOT EXISTS idx_summary_neg_first ON session_summary(has_neg_feedback, first_ts DESC);
CREATE INDEX IF NOT EXISTS idx_summary_pos_first ON session_summary(has_pos_feedback, first_ts DESC);
CREATE INDEX IF NOT EXISTS idx_summary_zero_first ON session_summary(has_zero_recog, first_ts DESC);
CREATE INDEX IF NOT EXISTS idx_summary_recog_first ON session_summary(min_positive_recognition_quality, first_ts DESC);
-- The date span of the conversations a range admits (`date_span`): a session
-- is in range by its *last* timestamp, which no other index leads with.
CREATE INDEX IF NOT EXISTS idx_summary_last_first ON session_summary(last_ts, first_ts);
CREATE TABLE IF NOT EXISTS app_meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
-- Which UTC hours were actually *requested* from the Analytics API, as opposed
-- to which ones happen to hold rows.
--
-- Coverage used to be inferred purely from row presence, which cannot tell
-- "we asked and the API had nothing" apart from "we never asked". An hour with
-- genuinely zero interactions — a quiet night, a maintenance window — then read
-- as a permanent gap: the day never showed as fully imported and was
-- re-downloaded on every run, forever. Recording the window closes that.
--
-- Row presence still counts (see `get_db_hour_coverage`, which returns the
-- union), so manually imported portal CSVs — which have no request window —
-- keep marking the hours they cover exactly as before.
CREATE TABLE IF NOT EXISTS imported_windows (
    day   TEXT PRIMARY KEY,           -- UTC 'YYYY-MM-DD'
    hours INTEGER NOT NULL DEFAULT 0  -- bitmask of the UTC hours 0..23 fetched
);
-- GAP analysis: the low-recognition interactions someone has dealt with.
-- Keyed by the interaction's LogId, which is stable across re-imports; a mark
-- goes when its interaction does (retention purge, deleted days).
CREATE TABLE IF NOT EXISTS gap_fixed (
    log_id       INTEGER PRIMARY KEY,
    session_uuid TEXT NOT NULL DEFAULT '',
    fixed_at     TEXT NOT NULL,
    note         TEXT NOT NULL DEFAULT ''
);
"#;

/// Indexes that cost a b-tree write on every imported row and bought nothing.
///
/// `DB_SCHEMA` uses `CREATE INDEX IF NOT EXISTS`, so removing the lines there
/// only helps databases created from now on — existing files keep paying for
/// them forever unless they are dropped explicitly.
///
/// Verified with `EXPLAIN QUERY PLAN` against the real queries before removal:
/// - `idx_feedback` — every feedback filter is a leading-wildcard
///   `LIKE '%"score"…%'`, which no b-tree can serve, and the planner confirms a
///   full `SCAN`. Its key was the entire feedback JSON blob, making it the
///   widest and most expensive of the set for zero benefit.
/// - `idx_session_uuid` — a strict prefix of `idx_session_ts` and
///   `idx_session_log`; the planner picks one of those for a bare
///   `session_uuid = ?` either way.
/// - `idx_type` — the only equality on `main_interaction_type` is ORed with a
///   `LIKE '%…%'` (which forces a scan of the other branch); every other use is
///   a `!=` or `NOT IN` negation, or wrapped in `COALESCE`. The planner never
///   chose it.
const DROP_DEAD_INDEXES: &str = "\
DROP INDEX IF EXISTS idx_session_uuid;\
DROP INDEX IF EXISTS idx_feedback;\
DROP INDEX IF EXISTS idx_type;";

/// Set for the duration of an import run and cleared by `finalize_import_run`.
///
/// The touched-session table is per-connection and dies with the process, so a
/// run that never finalizes leaves no in-database trace of which sessions went
/// stale. This durable flag is that trace: [`open_db`] sees it and does a full
/// summary rebuild. See [`ensure_session_summary`] for why its own two
/// invariants are not enough on their own.
const META_PENDING_FINALIZE: &str = "pending_finalize";

/// Set once `entity_index` has been backfilled from the `recognition_details`
/// already in the database. Imports maintain it incrementally from then on.
/// How many values one tag name may offer as chips.
///
/// Per name, never global — see `tag_options`. Generous enough that no real key
/// is capped (the largest on the reference export is well under this), so the
/// cap is a guard against a pathological key rather than a routine truncation.
const TAG_VALUES_PER_NAME: i64 = 300;

const META_ENTITY_INDEX_BUILT: &str = "entity_index_built";
const META_METADATA_INDEX_BUILT: &str = "metadata_index_built";

/// Which *rules* the stored `metadata_index` rows were built with.
///
/// This was a bare "have we built it?" flag, which meant the rows a database
/// happened to be indexed with were the rows it kept forever. Two later changes
/// to `metadata_index_rows` — flattening a nested value into `key.subkey`, and
/// dropping `conversation_id` — therefore never reached a database that had
/// already been indexed: it went on showing raw JSON blobs as chips, and went on
/// letting thousands of unique ids crowd out every other key.
///
/// Bump this whenever `metadata_index_rows` starts producing different pairs for
/// the same input. The rebuild clears the table first, because the backfill
/// inserts with `OR IGNORE` and would otherwise leave the old rows in place
/// beside the new ones.
///
/// 1. initial
/// 2. nested values flattened to `key.subkey`; `conversation_id` excluded
/// 3. `CURRENT_DATETIME` excluded — one value per message, so every chip
///    matched exactly one message
const METADATA_INDEX_RULES_VERSION: i64 = 3;

const META_CONTEXTS_INTERNED: &str = "contexts_interned";

/// Which *rules* the stored `contexts_id` references were built with.
///
/// Versioned for the reason [`METADATA_INDEX_RULES_VERSION`] is. Bump it if the
/// set of values considered worth interning changes.
///
/// 1. initial
const CONTEXTS_INTERN_RULES_VERSION: i64 = 1;

/// Set once `context_pairs` holds every stored context set's pairs. New sets
/// add their own as they are interned.
const META_CONTEXT_PAIRS_BUILT: &str = "context_pairs_built";

/// The pairs of the context sets matching `{where}` — read exactly as the
/// `context_index` backfill reads a context, so the two cannot disagree about
/// what a name or a value is.
const CONTEXT_PAIRS_INSERT: &str = "INSERT OR IGNORE INTO context_pairs (name, value, blob_id) \
     SELECT json_extract(c.value, '$.name'), COALESCE(json_extract(c.value, '$.value'), ''), b.id \
     FROM context_blobs b, json_each(b.json) c \
     WHERE json_valid(b.json) AND json_extract(c.value, '$.name') IS NOT NULL \
       AND json_extract(c.value, '$.name') != ''";

/// The expression every reader uses in place of `interactions.contexts`.
///
/// Written once because there are four of them and they must not drift: a
/// reader left on the raw column would silently return an empty context for
/// every migrated row, which reads as "this conversation had no context"
/// rather than as a bug.
///
/// The `COALESCE` fallback to `i.contexts` is deliberate and permanent. The
/// migration nulls the column as it interns each row, so a database part-way
/// through one — interrupted, or one whose migration failed and will be retried
/// on the next open — has some rows in each shape, and both must read
/// correctly. It also means the column can stay where it is: dropping it would
/// rewrite the whole table for no benefit VACUUM does not already give.
///
/// Requires the interactions table to be aliased `i`.
const CONTEXTS_EXPR: &str = "COALESCE((SELECT cb.json FROM context_blobs cb \
     WHERE cb.id = i.contexts_id), i.contexts, '')";

/// FNV-1a over the context JSON, as stored in `context_blobs.hash`.
///
/// Written out rather than taken from `DefaultHasher` because the value is
/// *persisted*: `DefaultHasher`'s output is explicitly not guaranteed stable
/// across Rust releases, so a toolchain upgrade would stop new imports finding
/// the blobs already in the database and quietly start duplicating them. FNV-1a
/// is four lines and fixed forever.
///
/// Truncated to 63 bits so it is always a positive SQLite INTEGER.
fn context_blob_hash(json: &str) -> i64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in json.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (h >> 1) as i64
}

/// Whether a context cell is worth interning at all.
///
/// The three empty spellings are ~1% of rows and would each take a blob row and
/// a reference to say nothing; `CONTEXTS_EXPR` already resolves a null
/// `contexts_id` to `''`, which is what every reader treated them as anyway.
fn contexts_worth_interning(json: &str) -> bool {
    !matches!(json.trim(), "" | "[]" | "null")
}

const META_ANSWER_INDEX_BUILT: &str = "answer_index_built";

const META_SESSION_SUMMARY_RULES: &str = "session_summary_rules";
/// Set once `repair_unsettled_coverage` has cleared the hours the old
/// `h0..=h1` recording claimed before they were complete. Renamed from
/// `coverage_settled` so the per-hour repair runs again on databases the
/// per-day one had already passed.
const META_COVERAGE_SETTLED: &str = "coverage_settled_hourly";
/// Set when an imported row could not be written to the search index, so the
/// next open counts both tables instead of comparing their ends — see
/// [`repair_fts_index`]. Cleared once that full check has run.
const META_VERIFY_ON_OPEN: &str = "verify_on_open";

/// Which *rules* the stored `session_summary` rows were derived with. The
/// summary is a cache, so a change to [`session_summary_insert_sql`] that
/// makes it say something different about the same interactions has to reach
/// databases summarised before it — bump this, and the next open rebuilds.
///
/// 1. `interaction_count` counts answers (`IS_ANSWER_ROW`), not rows
const SESSION_SUMMARY_RULES_VERSION: i64 = 1;

/// Which *rules* the stored `answer_index` rows were built with.
///
/// Versioned from the start rather than a bare "have we built it?" flag, for
/// the reason [`METADATA_INDEX_RULES_VERSION`] records: a plain flag freezes a
/// database at whatever rules it happened to be indexed with, and every later
/// correction silently skips it. Bump this whenever [`answer_index_rows`]
/// starts producing different facts for the same input; the rebuild clears the
/// table first, because the backfill inserts with `OR IGNORE`.
///
/// 1. initial
const ANSWER_INDEX_RULES_VERSION: i64 = 1;

/// An Article the answer came from: `qa-<id>` in `article_ids`.
const ANSWER_KIND_ARTICLE: i64 = 0;
/// A Dialog node the answer came from: `dn-<dialog>-<node>` in `article_ids`.
const ANSWER_KIND_DIALOG_NODE: i64 = 1;
/// A Dialog the conversation walked through: the run before the first colon of
/// a `dialog_paths` value. Deliberately wider than [`ANSWER_KIND_DIALOG_NODE`],
/// which needs the answer to have come *from* one of the Dialog's nodes.
const ANSWER_KIND_DIALOG: i64 = 2;
/// How the conversation left the Dialog it was in: the key beside the path in
/// `dialog_paths` (`EndedOrInProgress`, `DropOut`).
const ANSWER_KIND_DIALOG_STATUS: i64 = 3;

// ── Flagged DB schema ────────────────────────────────────────────────────────

const FLAGGED_DB_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS flagged_folders (
    folder_id   INTEGER PRIMARY KEY AUTOINCREMENT,
    name        TEXT NOT NULL,
    created_at  TEXT NOT NULL,
    sort_order  INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS flagged_sessions (
    flag_id           INTEGER PRIMARY KEY AUTOINCREMENT,
    session_uuid      TEXT NOT NULL,
    flagged_at        TEXT NOT NULL,
    source_db_path    TEXT NOT NULL DEFAULT '',
    culture           TEXT NOT NULL DEFAULT '',
    first_ts          TEXT NOT NULL DEFAULT '',
    interaction_count INTEGER NOT NULL DEFAULT 0,
    folder_id         INTEGER REFERENCES flagged_folders(folder_id) ON DELETE SET NULL,
    notes             TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS flagged_interactions (
    id                    INTEGER PRIMARY KEY AUTOINCREMENT,
    flag_id               INTEGER NOT NULL REFERENCES flagged_sessions(flag_id) ON DELETE CASCADE,
    log_id                INTEGER,
    interaction_uuid      TEXT NOT NULL DEFAULT '',
    session_uuid          TEXT NOT NULL DEFAULT '',
    timestamp_start       TEXT NOT NULL DEFAULT '',
    timestamp_end         TEXT NOT NULL DEFAULT '',
    culture               TEXT NOT NULL DEFAULT '',
    main_interaction_type TEXT NOT NULL DEFAULT '',
    all_interaction_types TEXT NOT NULL DEFAULT '',
    interaction_value     TEXT NOT NULL DEFAULT '',
    output_text           TEXT NOT NULL DEFAULT '',
    article_ids           TEXT NOT NULL DEFAULT '',
    dialog_paths          TEXT NOT NULL DEFAULT '',
    tdialog_status        TEXT NOT NULL DEFAULT '',
    recognition_type      TEXT NOT NULL DEFAULT '',
    recognition_quality   REAL NOT NULL DEFAULT 0.0,
    generative_ai_sources TEXT NOT NULL DEFAULT '',
    articles              TEXT NOT NULL DEFAULT '',
    faqs_found            TEXT NOT NULL DEFAULT '',
    contexts              TEXT NOT NULL DEFAULT '',
    pages                 TEXT NOT NULL DEFAULT '',
    link_click_info       TEXT NOT NULL DEFAULT '',
    feedback_info         TEXT NOT NULL DEFAULT '',
    output_metadata       TEXT NOT NULL DEFAULT '',
    recognition_details   TEXT NOT NULL DEFAULT '',
    is_flagged            INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_fi_flag_id ON flagged_interactions(flag_id);
"#;

// Best-effort performance pragmas. Some pragma setters return a result row,
// so each runs via query_row; a failure only costs speed, never correctness.
fn apply_perf_pragmas(conn: &Connection) {
    // 64 MiB page cache (negative value = KiB units)
    let _ = conn.query_row("PRAGMA cache_size = -65536", [], |_| Ok(()));
    // Keep temp b-trees (CTE materialization, GROUP BY, ORDER BY) in memory
    let _ = conn.query_row("PRAGMA temp_store = MEMORY", [], |_| Ok(()));
    // 256 MiB memory-mapped I/O window for read-heavy scans
    let _ = conn.query_row("PRAGMA mmap_size = 268435456", [], |_| Ok(()));
    // Bound ANALYZE so "PRAGMA optimize" *samples* indexes instead of fully
    // scanning every one of them. The limit defaults to 0 (unlimited), so
    // without this every post-import optimize walked all of interactions'
    // indexes end to end. 400 is SQLite's own recommended value.
    let _ = conn.query_row("PRAGMA analysis_limit = 400", [], |_| Ok(()));
}

fn open_flagged_db(path: &str) -> Result<Connection, String> {
    if let Some(parent) = Path::new(path).parent() {
        let _ = fs::create_dir_all(parent);
    }
    let conn = Connection::open(path).map_err(|e| format!("Cannot open flagged DB: {e}"))?;
    conn.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))
        .map_err(|e| format!("PRAGMA error: {e}"))?;
    conn.execute_batch("PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;")
        .map_err(|e| format!("PRAGMA error: {e}"))?;
    apply_perf_pragmas(&conn);
    conn.execute_batch(FLAGGED_DB_SCHEMA)
        .map_err(|e| format!("Schema error: {e}"))?;
    // Migrations for existing DBs (ignore errors if column already exists)
    let _ = conn.execute_batch("ALTER TABLE flagged_sessions ADD COLUMN folder_id INTEGER REFERENCES flagged_folders(folder_id) ON DELETE SET NULL");
    let _ = conn
        .execute_batch("ALTER TABLE flagged_sessions ADD COLUMN notes TEXT NOT NULL DEFAULT ''");
    Ok(conn)
}

fn now_iso() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let s = secs % 60;
    let m = (secs / 60) % 60;
    let h = (secs / 3600) % 24;
    let mut rem = secs / 86400;
    let mut year = 1970u64;
    loop {
        let in_year: u64 = if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) {
            366
        } else {
            365
        };
        if rem < in_year {
            break;
        }
        rem -= in_year;
        year += 1;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let month_days: [u64; 12] = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let mut month = 1u64;
    for &d in &month_days {
        if rem < d {
            break;
        }
        rem -= d;
        month += 1;
    }
    let day = rem + 1;
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year, month, day, h, m, s
    )
}

// FTS5 schema is kept separate so a missing fts5 module never prevents the DB from opening.
//
// `content = ''` makes this a contentless index: it stores the tokens needed to
// answer a MATCH and nothing else. The previous form was a standalone table,
// which also kept a full second copy of all four columns in
// `interactions_fts_content` — roughly a third of the database file, written
// again on every imported row, and never once read back. Nothing in this crate
// selects an FTS column value or calls snippet()/highlight()/bm25(); every use
// is a MATCH plus a rowid join.
//
// `contentless_delete = 1` (SQLite 3.43+, and 3.45 is bundled) is what keeps
// the plain `DELETE FROM interactions_fts WHERE rowid IN (…)` in purge_old and
// delete_interactions_by_dates working unchanged.
//
// Measured on 200k synthetic rows: 23% faster to insert, 37% smaller on disk,
// and search timings equal or slightly better — including after a large delete,
// where the tombstones a contentless index keeps might have cost something.
// See `fts_bench::contentless_vs_standalone`.
//
// One consequence to keep in mind: inserting a duplicate rowid no longer raises
// a constraint error, it silently double-indexes. That makes the `Ok(1)` gate
// in the import loop load-bearing for index correctness, not just for speed.
const FTS_SCHEMA: &str = r#"
CREATE VIRTUAL TABLE IF NOT EXISTS interactions_fts USING fts5(
    interaction_value,
    output_text,
    article_ids,
    dialog_paths,
    content = '',
    contentless_delete = 1,
    tokenize = 'unicode61 remove_diacritics 1'
);
"#;

/// Marker distinguishing the current FTS schema from the pre-migration one.
///
/// Matched against `sqlite_master.sql`, which preserves the literal option text
/// a virtual table was created with. Deliberately matches the *new* option
/// rather than the absence of an old one: the legacy DDL contains no
/// distinguishing token of its own.
const FTS_CONTENTLESS_MARKER: &str = "contentless_delete";

/// Per-connection temp table listing the sessions an import — and any purge that
/// import triggered — actually touched. Populated during the CSV batches and by
/// [`purge_old`], consumed by [`rebuild_session_summary_touched`].
const TOUCHED_TABLE: &str = "temp.import_touched_sessions";

/// (Re)create an empty touched-session table for a fresh import run.
fn reset_touched_sessions(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(&format!(
        "DROP TABLE IF EXISTS {TOUCHED_TABLE};\
         CREATE TEMP TABLE import_touched_sessions (session_uuid TEXT PRIMARY KEY);"
    ))
    .map_err(|e| format!("Touched-session table error: {e}"))
}

/// Create the touched-session table only if it isn't already there.
///
/// Used by every file in a deferred run, so the set *accumulates* across the
/// whole run and one finalize covers all of it. Deliberately not a reset: the
/// run's earlier files must stay in the set, and leaving the table in place
/// also spares the cached statements a `SQLITE_SCHEMA` re-prepare.
fn ensure_touched_sessions(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS import_touched_sessions (session_uuid TEXT PRIMARY KEY);",
    )
    .map_err(|e| format!("Touched-session table error: {e}"))
}

fn drop_touched_sessions(conn: &Connection) {
    let _ = conn.execute_batch(&format!("DROP TABLE IF EXISTS {TOUCHED_TABLE};"));
}

/// True when the touched-session table exists and holds at least one session.
fn has_touched_sessions(conn: &Connection) -> bool {
    conn.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM {TOUCHED_TABLE})"),
        [],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n != 0)
    .unwrap_or(false)
}

fn set_meta_flag(conn: &Connection, key: &str) {
    let _ = conn.execute(
        "INSERT OR REPLACE INTO app_meta(key, value) VALUES (?1, '1')",
        params![key],
    );
}

fn clear_meta_flag(conn: &Connection, key: &str) {
    let _ = conn.execute("DELETE FROM app_meta WHERE key = ?1", params![key]);
}

fn set_meta_version(conn: &Connection, key: &str, version: i64) {
    let _ = conn.execute(
        "INSERT OR REPLACE INTO app_meta(key, value) VALUES (?1, ?2)",
        params![key, version.to_string()],
    );
}

/// The rules version stored against a backfill flag.
///
/// 0 means never built. The original flag wrote the literal `'1'`, so a database
/// from before versioning reads back as version 1 without needing a migration of
/// its own — which is exactly the "built with the old rules" case.
fn meta_flag_version(conn: &Connection, key: &str) -> i64 {
    conn.query_row(
        "SELECT value FROM app_meta WHERE key = ?1",
        params![key],
        |r| r.get::<_, String>(0),
    )
    .ok()
    .and_then(|v| v.trim().parse::<i64>().ok())
    .unwrap_or(0)
}

fn meta_flag_set(conn: &Connection, key: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM app_meta WHERE key = ?1)",
        params![key],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n != 0)
    .unwrap_or(false)
}

/// [`IS_ANSWER_ROW`] for any table alias — a macro so `session_summary`'s
/// count and every Insights query spell the rule identically.
macro_rules! answer_row {
    ($alias:literal) => {
        concat!(
            "(COALESCE(",
            $alias,
            ".main_interaction_type, '') NOT IN ('Feedback', 'Event', 'LinkClick'))"
        )
    };
}

/// [`IS_ANSWER_ROW`] for a row already read into Rust.
fn is_answer_type(main_interaction_type: &str) -> bool {
    !matches!(main_interaction_type, "Feedback" | "Event" | "LinkClick")
}

/// The `SELECT` that derives one `session_summary` row per session.
///
/// Shared by the full rebuild and the scoped per-import rebuild so the two can
/// never drift apart. `scope` is either empty (every session) or an extra
/// `AND …` clause narrowing it to the sessions an import touched.
fn session_summary_insert_sql(scope: &str) -> String {
    format!(
        r#"
INSERT INTO session_summary (
    session_uuid,
    first_ts,
    last_ts,
    interaction_count,
    culture,
    first_user_message,
    contexts_snapshot,
    has_real_user_input,
    has_gen_ai,
    has_neg_feedback,
    has_pos_feedback,
    min_positive_recognition_quality,
    has_zero_recog,
    updated_at,
    last_log_id
)
SELECT
    s.session_uuid,
    MIN(s.timestamp_start) AS first_ts,
    MAX(COALESCE(NULLIF(s.timestamp_end, ''), s.timestamp_start)) AS last_ts,
    SUM(CASE WHEN {answer} THEN 1 ELSE 0 END) AS interaction_count,
    COALESCE(MIN(NULLIF(s.culture, '')), '') AS culture,
    COALESCE((
        SELECT i2.interaction_value
        FROM interactions i2
        WHERE i2.session_uuid = s.session_uuid
          AND i2.interaction_value != ''
          AND i2.interaction_value NOT LIKE '#%#'
          AND LOWER(i2.interaction_value) != 'continue'
          AND COALESCE(i2.main_interaction_type, '') NOT IN ('Event', 'LinkClick')
        ORDER BY i2.log_id ASC
        LIMIT 1
    ), '') AS first_user_message,
    COALESCE((
        SELECT COALESCE((SELECT cb.json FROM context_blobs cb WHERE cb.id = i3.contexts_id),
                        i3.contexts)
        FROM interactions i3
        WHERE i3.session_uuid = s.session_uuid
          AND (i3.contexts_id IS NOT NULL
               OR (i3.contexts IS NOT NULL
                   AND i3.contexts != ''
                   AND i3.contexts != '[]'
                   AND i3.contexts != 'null'))
        ORDER BY i3.log_id DESC
        LIMIT 1
    ), '') AS contexts_snapshot,
    MAX(CASE
        WHEN s.interaction_value != ''
         AND s.interaction_value NOT LIKE '#%#'
         AND LOWER(s.interaction_value) != 'continue'
         AND COALESCE(s.main_interaction_type, '') NOT IN ('Event', 'LinkClick')
        THEN 1 ELSE 0 END) AS has_real_user_input,
    MAX(CASE
        WHEN s.main_interaction_type = 'GenerativeAI'
          OR s.all_interaction_types LIKE '%GenerativeAI%'
        THEN 1 ELSE 0 END) AS has_gen_ai,
    MAX(CASE
        WHEN s.feedback_info LIKE '%"score": -1%'
          OR s.feedback_info LIKE '%"score":-1%'
        THEN 1 ELSE 0 END) AS has_neg_feedback,
    MAX(CASE
        WHEN (s.feedback_info LIKE '%"score": 1%'
           OR s.feedback_info LIKE '%"score":1%')
          AND s.feedback_info NOT LIKE '%"score": -1%'
          AND s.feedback_info NOT LIKE '%"score":-1%'
        THEN 1 ELSE 0 END) AS has_pos_feedback,
    COALESCE(MIN(CASE
        WHEN s.recognition_quality > 0
         AND COALESCE(s.main_interaction_type, '') != 'GenerativeAI'
         AND COALESCE(s.recognition_type, '') != 'GenerativeAI'
        THEN s.recognition_quality END), 0) AS min_positive_recognition_quality,
    MAX(CASE
        WHEN s.recognition_quality = 0
         AND s.recognition_type IS NOT NULL
         AND s.recognition_type != ''
         AND s.recognition_type != 'GenerativeAI'
         AND COALESCE(s.main_interaction_type, '') != 'GenerativeAI'
        THEN 1 ELSE 0 END) AS has_zero_recog,
    CAST(strftime('%s', 'now') AS INTEGER) AS updated_at,
    MAX(s.log_id) AS last_log_id
FROM interactions s
WHERE s.session_uuid IS NOT NULL AND s.session_uuid != '' {scope}
GROUP BY s.session_uuid;
"#,
        // Answers, not rows: see `IS_ANSWER_ROW`. `interaction_count` is what
        // the conversation list, the median length, the length chart and the
        // Insights total all read, so they all count the same thing.
        answer = answer_row!("s"),
    )
}

/// Recompute `session_summary` for every session in the database.
///
/// Used when opening a database and after bulk deletions that are not scoped to
/// a known set of sessions. Cost is proportional to the whole database, so the
/// import path uses [`rebuild_session_summary_touched`] instead.
fn rebuild_session_summary(conn: &Connection) -> Result<(), String> {
    conn.execute_batch("DELETE FROM session_summary;")
        .map_err(|e| format!("Session summary rebuild error: {e}"))?;
    conn.execute_batch(&session_summary_insert_sql(""))
        .map_err(|e| format!("Session summary rebuild error: {e}"))
}

/// Recompute `session_summary` for only the sessions in [`TOUCHED_TABLE`].
///
/// A session's summary is derived entirely from that session's own rows in
/// `interactions`, so recomputing just the touched sessions is exact — every
/// untouched summary was already correct. Unlike the full rebuild, the cost is
/// proportional to the size of the import rather than to the size of the whole
/// database, which is what keeps import time flat as the database grows.
///
/// Sessions whose rows were all purged are deleted here and produce no group in
/// the re-insert, so they correctly drop out of the summary.
fn rebuild_session_summary_touched(conn: &Connection) -> Result<(), String> {
    conn.execute(
        &format!(
            "DELETE FROM session_summary \
             WHERE session_uuid IN (SELECT session_uuid FROM {TOUCHED_TABLE})"
        ),
        [],
    )
    .map_err(|e| format!("Session summary rebuild error: {e}"))?;
    conn.execute_batch(&session_summary_insert_sql(&format!(
        "AND s.session_uuid IN (SELECT session_uuid FROM {TOUCHED_TABLE})"
    )))
    .map_err(|e| format!("Session summary rebuild error: {e}"))
}

/// Consistency check run on every database open, rebuilding the summary in
/// full when it is out of step with `interactions`.
///
/// **Ordinarily it compares ends, not counts:** the newest interaction's
/// session must have a summary that ends on that very row. That is a handful
/// of index seeks; `COUNT(DISTINCT session_uuid)` over every row was 1.5 s of
/// each open on a full 90-day database. The only writers that can leave the
/// summary behind — an import run and the purge — set
/// [`META_PENDING_FINALIZE`] while they work, and `open_db` rebuilds in full
/// when it finds that still set; it passes `full` then, and the counts run too.
///
/// Neither form catches rows added to already-known sessions below the
/// high-water mark — the flag is what covers that; see [`open_db`].
fn ensure_session_summary(conn: &Connection, full: bool) -> Result<(), String> {
    let max_interaction_log: i64 = conn
        .query_row("SELECT COALESCE(MAX(log_id), 0) FROM interactions", [], |r| r.get(0))
        .unwrap_or(0);
    // The summary of the session holding the newest row. A session_uuid of ''
    // has no summary at all, so the newest row that has one is the probe.
    let newest_summary_log: i64 = conn
        .query_row(
            "SELECT COALESCE(( \
               SELECT s.last_log_id FROM session_summary s \
               WHERE s.session_uuid = ( \
                 SELECT session_uuid FROM interactions \
                 WHERE session_uuid IS NOT NULL AND session_uuid != '' \
                 ORDER BY log_id DESC LIMIT 1)), 0)",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let newest_session_log: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(log_id), 0) FROM interactions \
             WHERE session_uuid IS NOT NULL AND session_uuid != ''",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let mut stale = newest_summary_log != newest_session_log;
    // An emptied database must not keep summaries of what it no longer holds.
    if max_interaction_log == 0 {
        stale |= conn
            .query_row("SELECT EXISTS(SELECT 1 FROM session_summary)", [], |r| r.get::<_, bool>(0))
            .unwrap_or(false);
    }
    if full && !stale {
        let interaction_sessions: i64 = conn
            .query_row(
                "SELECT COUNT(DISTINCT session_uuid) FROM interactions WHERE session_uuid IS NOT NULL AND session_uuid != ''",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let summary_sessions: i64 = conn
            .query_row("SELECT COUNT(*) FROM session_summary", [], |r| r.get(0))
            .unwrap_or(0);
        stale = interaction_sessions != summary_sessions;
    }
    if stale {
        rebuild_session_summary(conn)?;
    }
    Ok(())
}

/// The two session-keyed tag tables. They orphan under exactly the same
/// conditions, so every cleanup path walks both rather than remembering one.
const TAG_TABLES: [&str; 2] = ["context_index", "metadata_index"];

fn cleanup_orphan_contexts(conn: &Connection) {
    for table in TAG_TABLES {
        let _ = conn.execute_batch(&format!(
            "DELETE FROM {table} \
             WHERE session_uuid NOT IN (SELECT DISTINCT session_uuid FROM interactions)"
        ));
    }
}

/// Drop context and metadata rows whose session no longer has any interactions,
/// limited to the sessions in [`TOUCHED_TABLE`].
///
/// Only deletions can orphan such a row, so a purge is the only thing in the
/// import path that needs this — an import on its own strictly adds sessions and
/// can never orphan anything.
///
/// The emptiness test runs once per *session*, inside the subquery, not once
/// per tag row — a session carries dozens of context and metadata rows, and
/// the outer-correlated form asked the same question for each of them.
fn cleanup_orphan_contexts_touched(conn: &Connection) {
    for table in TAG_TABLES {
        let _ = conn.execute(
            &format!(
                "DELETE FROM {table} WHERE session_uuid IN ( \
                   SELECT t.session_uuid FROM {TOUCHED_TABLE} t \
                   WHERE NOT EXISTS ( \
                       SELECT 1 FROM interactions i WHERE i.session_uuid = t.session_uuid))"
            ),
            [],
        );
    }
}

/// Bring the FTS index in step with `interactions`, migrating its schema first
/// if the database still has the old content-storing table.
///
/// Returns true when it actually reindexed, so the caller can tell the user why
/// opening took a while.
///
/// Without `full` it compares the lowest and highest ids of the two tables
/// instead of counting them — milliseconds against ~2.6 s on a full 90-day
/// database. Imports, the purge and every deletion write both tables in one
/// transaction, so they can only part at the ends: a missing or legacy index,
/// rows appended without it, or a purge whose index delete did not land. A row
/// refused in the middle of an import sets [`META_VERIFY_ON_OPEN`], and the
/// next open passes `full`.
fn repair_fts_index(conn: &Connection, full: bool) -> bool {
    // A database written before the contentless migration carries a table that
    // duplicates every indexed column. Drop it and let the count check below
    // rebuild from `interactions`, which is the authoritative copy either way.
    let legacy = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='interactions_fts' \
               AND sql NOT LIKE '%' || ?1 || '%'",
            params![FTS_CONTENTLESS_MARKER],
            |_| Ok(true),
        )
        .unwrap_or(false);
    if legacy {
        // Only drop once the replacement is known to be creatable, so a build
        // without fts5 leaves the working old index alone rather than losing it.
        if conn.execute_batch("DROP TABLE interactions_fts;").is_err() {
            return false;
        }
    }
    if conn.execute_batch(FTS_SCHEMA).is_err() {
        return false;
    }
    if !full {
        let ends = |sql: &str| {
            conn.query_row(sql, [], |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<i64>>(1)?)))
                .ok()
        };
        let rows = ends("SELECT MIN(log_id), MAX(log_id) FROM interactions");
        let index = ends("SELECT MIN(rowid), MAX(rowid) FROM interactions_fts");
        if rows.is_some() && rows == index {
            return false;
        }
    }
    let interaction_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM interactions", [], |r| r.get(0))
        .unwrap_or(0);
    let fts_row_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM interactions_fts", [], |r| r.get(0))
        .unwrap_or(-1);
    if interaction_count != fts_row_count {
        let started = Instant::now();
        let ok = conn
            .execute_batch(
                "DELETE FROM interactions_fts; \
                 INSERT INTO interactions_fts(rowid, interaction_value, output_text, article_ids, dialog_paths) \
                 SELECT log_id, COALESCE(interaction_value,''), COALESCE(output_text,''), \
                        COALESCE(article_ids,''), COALESCE(dialog_paths,'') \
                 FROM interactions",
            )
            .is_ok();
        if ok {
            log::info!(
                target: "import",
                "reindexed {interaction_count} rows for search in {}ms{}",
                started.elapsed().as_millis(),
                if legacy { " (contentless migration)" } else { "" }
            );
        }
        return ok && interaction_count > 0;
    }
    false
}

/// Populate `metadata_index` from every interaction already stored.
///
/// One transaction, streamed rather than collected: a mature database holds
/// hundreds of thousands of rows and the pairs are written as they are read.
/// Returns the number of rows inserted.
fn backfill_metadata_index(conn: &Connection, rebuild: bool) -> Result<i64, rusqlite::Error> {
    let mut rows = 0i64;
    conn.execute_batch("BEGIN")?;
    let result = (|| -> Result<(), rusqlite::Error> {
        if rebuild {
            conn.execute("DELETE FROM metadata_index", [])?;
        }
        let mut read = conn.prepare(
            "SELECT session_uuid, output_metadata FROM interactions \
             WHERE output_metadata IS NOT NULL AND output_metadata != '' \
               AND output_metadata != '[]' AND output_metadata != 'null'",
        )?;
        let mut write = conn.prepare(
            "INSERT OR IGNORE INTO metadata_index(name, value, session_uuid) VALUES (?1, ?2, ?3)",
        )?;
        let mut cursor = read.query([])?;
        while let Some(row) = cursor.next()? {
            let session: String = row.get(0)?;
            if session.is_empty() {
                continue;
            }
            let meta: String = row.get(1)?;
            for (name, value) in metadata_index_rows(&meta) {
                rows += write.execute(params![name, value, session])? as i64;
            }
        }
        Ok(())
    })();
    match result {
        Ok(()) => {
            conn.execute_batch("COMMIT")?;
            Ok(rows)
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

/// Open a conversations database, running any pending migrations.
///
/// The plain form for the callers — tests, perf harnesses — that have no Tauri
/// app to report to. [`open_db_reporting`] is the same function with somewhere
/// to say what it is doing, and is what the app itself calls.
#[allow(dead_code)]
fn open_db(path: &str) -> Result<Connection, String> {
    open_db_reporting(path, NO_MIGRATION_PROGRESS)
}

fn open_db_reporting(path: &str, report: MigrationReporter) -> Result<Connection, String> {
    let conn = Connection::open(path).map_err(|e| format!("Cannot open DB: {e}"))?;
    // PRAGMA journal_mode returns a result row, so it must be run via query_row.
    // PRAGMA synchronous is a pure setter and works via execute_batch.
    conn.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))
        .map_err(|e| format!("PRAGMA error: {e}"))?;
    conn.execute_batch("PRAGMA synchronous=NORMAL;")
        .map_err(|e| format!("PRAGMA error: {e}"))?;
    apply_perf_pragmas(&conn);
    conn.execute_batch(DB_SCHEMA)
        .map_err(|e| format!("Schema error: {e}"))?;
    // Migrate existing databases: drop the indexes that only ever cost import
    // time. Dropping is a page-deallocation, so it is fast and needs no VACUUM
    // to stop the per-insert write cost.
    let _ = conn.execute_batch(DROP_DEAD_INDEXES);
    // Migrate existing databases: add recognition_details column if absent
    let _ = conn.execute_batch("ALTER TABLE interactions ADD COLUMN recognition_details TEXT");
    // Backfill context_index from existing interactions (one-time migration).
    // Uses json_each, but only runs once — subsequent imports maintain the index incrementally.
    // EXISTS, not COUNT(*): only emptiness matters, and counting walked the
    // whole index on every open.
    let ctx_empty = !conn
        .query_row("SELECT EXISTS(SELECT 1 FROM context_index)", [], |r| r.get::<_, bool>(0))
        .unwrap_or(false);
    if ctx_empty {
        conn.execute_batch(
            "INSERT OR IGNORE INTO context_index(name, value, session_uuid) \
             SELECT json_extract(c.value, '$.name'), \
                    json_extract(c.value, '$.value'), \
                    i.session_uuid \
             FROM interactions i, json_each(COALESCE( \
                    (SELECT cb.json FROM context_blobs cb WHERE cb.id = i.contexts_id), \
                    i.contexts)) c \
             WHERE COALESCE( \
                     (SELECT cb.json FROM context_blobs cb WHERE cb.id = i.contexts_id), \
                     i.contexts) NOT IN ('', '[]', 'null') \
               AND COALESCE( \
                     (SELECT cb.json FROM context_blobs cb WHERE cb.id = i.contexts_id), \
                     i.contexts) IS NOT NULL \
               AND json_extract(c.value, '$.name') IS NOT NULL \
               AND json_extract(c.value, '$.name') != ''",
        )
        .ok();
    }

    // Backfill metadata_index from existing interactions (one-time migration).
    //
    // Gated on a meta flag for the same reason as the entity backfill below: a
    // database whose answers carried no metadata would otherwise re-run this
    // whole-table scan on every launch.
    //
    // **Deliberately a Rust pass, not one SQL statement** like the entity
    // backfill beside it. A metadata value can itself be a JSON object, which
    // is expanded into one row per leaf (see `flatten_metadata_entry`), and
    // that is not expressible in SQL with `json_each` — the sub-keys are not
    // known in advance. Routing the migration through the same function the
    // import path uses is also stronger than asserting two implementations
    // agree: there is only one implementation.
    let metadata_rules = meta_flag_version(&conn, META_METADATA_INDEX_BUILT);
    if metadata_rules < METADATA_INDEX_RULES_VERSION {
        let started = Instant::now();
        // A rebuild, not a top-up: the pairs an older version produced for a
        // given row are not a subset of what this version produces, and the
        // backfill inserts with OR IGNORE.
        let rebuild = metadata_rules > 0;
        let built = backfill_metadata_index(&conn, rebuild);
        match built {
            Ok(rows) => {
                log::info!(
                    target: "import",
                    "indexed {rows} output metadata pairs in {}ms (rules v{metadata_rules} -> v{METADATA_INDEX_RULES_VERSION}{})",
                    started.elapsed().as_millis(),
                    if rebuild { ", rebuilt" } else { "" }
                );
                set_meta_version(&conn, META_METADATA_INDEX_BUILT, METADATA_INDEX_RULES_VERSION);
            }
            Err(e) => {
                log::warn!(target: "import", "metadata backfill failed, will retry on next open: {e}");
            }
        }
    }

    // Migrate existing databases: the reference column beside `contexts`.
    let _ = conn.execute_batch("ALTER TABLE interactions ADD COLUMN contexts_id INTEGER");

    // Intern the contexts already in the database.
    //
    // This one is unlike the index backfills beside it: it does not derive a
    // new table from `interactions`, it *rewrites* `interactions`. That is the
    // point — the saving is in the rows it empties, not in the blobs it writes
    // — and it is why the VACUUM below is part of the migration rather than
    // something the user is left to discover in the Database tab. Without it
    // the file is briefly *larger* and nothing measurable improves, which reads
    // as the upgrade having done nothing.
    let contexts_rules = meta_flag_version(&conn, META_CONTEXTS_INTERNED);
    if contexts_rules < CONTEXTS_INTERN_RULES_VERSION {
        let started = Instant::now();
        report(MigrationPhase::Contexts(0));
        match intern_existing_contexts(&conn, report) {
            Ok(moved) => {
                log::info!(
                    target: "import",
                    "interned {moved} session contexts in {}ms (rules v{contexts_rules} -> v{CONTEXTS_INTERN_RULES_VERSION})",
                    started.elapsed().as_millis()
                );
                set_meta_version(&conn, META_CONTEXTS_INTERNED, CONTEXTS_INTERN_RULES_VERSION);
                // Only when rows actually moved: on a fresh or already-migrated
                // database this would be a full file rewrite for nothing.
                // VACUUM cannot run inside a transaction and needs room for a
                // second copy of the file, so a failure here is logged and
                // shrugged off — the database is correct either way, just
                // bigger, and `compact_database` can finish the job later.
                if moved > 0 {
                    report(MigrationPhase::Compacting);
                    let vac = Instant::now();
                    match conn.execute_batch("VACUUM") {
                        Ok(()) => log::info!(
                            target: "import",
                            "compacted after interning in {}ms",
                            vac.elapsed().as_millis()
                        ),
                        Err(e) => log::warn!(
                            target: "import",
                            "interning succeeded but VACUUM did not: {e} — run Compact database to reclaim the space"
                        ),
                    }
                }
            }
            Err(e) => {
                log::warn!(target: "import", "context interning failed, will retry on next open: {e}");
            }
        }
    }

    // Expand every stored context set into `context_pairs`, once. After this
    // the interning above keeps it current. About half a second on a real
    // database (25k sets, 574k pairs), so it rides along with the open.
    if meta_flag_version(&conn, META_CONTEXT_PAIRS_BUILT) < 1 {
        let started = Instant::now();
        match conn.execute_batch(CONTEXT_PAIRS_INSERT) {
            Ok(()) => {
                set_meta_version(&conn, META_CONTEXT_PAIRS_BUILT, 1);
                log::info!(target: "import", "built context_pairs in {}ms", started.elapsed().as_millis());
            }
            Err(e) => log::warn!(target: "import", "context_pairs backfill failed, will retry on next open: {e}"),
        }
    }

    // Backfill answer_index from existing interactions.
    //
    // Versioned rather than a bare flag, and gated on the version rather than
    // on "is the table empty?", for the two reasons the metadata backfill above
    // is: a database whose answers came from nothing would otherwise re-scan
    // the whole table on every launch, and a later correction to
    // `answer_index_rows` has to be able to reach a database already indexed.
    let answer_rules = meta_flag_version(&conn, META_ANSWER_INDEX_BUILT);
    if answer_rules < ANSWER_INDEX_RULES_VERSION {
        let started = Instant::now();
        report(MigrationPhase::AnswerIndex);
        let rebuild = answer_rules > 0;
        match backfill_answer_index(&conn, rebuild) {
            Ok(rows) => {
                log::info!(
                    target: "import",
                    "indexed {rows} answer sources in {}ms (rules v{answer_rules} -> v{ANSWER_INDEX_RULES_VERSION}{})",
                    started.elapsed().as_millis(),
                    if rebuild { ", rebuilt" } else { "" }
                );
                set_meta_version(&conn, META_ANSWER_INDEX_BUILT, ANSWER_INDEX_RULES_VERSION);
            }
            Err(e) => {
                log::warn!(target: "import", "answer backfill failed, will retry on next open: {e}");
            }
        }
    }

    // The id → conversation index every text and id search reads its matches
    // through. Not in the schema batch, because on a database that predates it
    // the build is seconds (9 s on 1.37M rows) and has to say so; created here
    // once, it is then kept by every insert like any other index.
    if !index_exists(&conn, SEARCH_ID_INDEX) {
        let started = Instant::now();
        report(MigrationPhase::SearchIndex);
        match conn.execute_batch(&format!(
            "CREATE INDEX IF NOT EXISTS {SEARCH_ID_INDEX} ON interactions(log_id, session_uuid);"
        )) {
            Ok(()) => log::info!(target: "import", "built {SEARCH_ID_INDEX} in {}ms", started.elapsed().as_millis()),
            Err(e) => log::warn!(target: "import", "{SEARCH_ID_INDEX} failed, will retry on next open: {e}"),
        }
    }
    // Which row a rating is about, by its id within the conversation — the
    // lookup `feedback_origins` and the positive share make for every rating.
    // Without it each read every row of the rated conversation to compare
    // `interaction_uuid`: 6.7 s cold for the thumbs-down pill over 90 days.
    if !index_exists(&conn, SESSION_INTERACTION_INDEX) {
        let started = Instant::now();
        report(MigrationPhase::SearchIndex);
        match conn.execute_batch(&format!(
            "CREATE INDEX IF NOT EXISTS {SESSION_INTERACTION_INDEX} \
             ON interactions(session_uuid, interaction_uuid);"
        )) {
            Ok(()) => log::info!(target: "import", "built {SESSION_INTERACTION_INDEX} in {}ms", started.elapsed().as_millis()),
            Err(e) => log::warn!(target: "import", "{SESSION_INTERACTION_INDEX} failed, will retry on next open: {e}"),
        }
    }
    // The rating rows alone — 2% of interactions — for every query that looks
    // for ratings by conversation (the feedback pills, the positive share,
    // Insights). Without it each read every row of each rated conversation to
    // test `feedback_info`, which sits past the widest columns: 2.4 s cold for
    // one week's ratings on 90 days, 0.2 s through this. Analyzed at once, or
    // the planner has no reason to prefer it; with the statistics it picks it
    // unaided wherever a query states `feedback_info != ''`, which they do.
    if !index_exists(&conn, FEEDBACK_ROWS_INDEX) {
        let started = Instant::now();
        report(MigrationPhase::SearchIndex);
        match conn.execute_batch(&format!(
            "CREATE INDEX IF NOT EXISTS {FEEDBACK_ROWS_INDEX} ON interactions(session_uuid, log_id) \
             WHERE feedback_info != ''; ANALYZE {FEEDBACK_ROWS_INDEX};"
        )) {
            Ok(()) => log::info!(target: "import", "built {FEEDBACK_ROWS_INDEX} in {}ms", started.elapsed().as_millis()),
            Err(e) => log::warn!(target: "import", "{FEEDBACK_ROWS_INDEX} failed, will retry on next open: {e}"),
        }
    }

    // Backfill entity_index from existing interactions (one-time migration).
    //
    // Gated on a meta flag rather than "is the table empty?": a database whose
    // interactions genuinely triggered no entities would re-run this whole-table
    // json_each scan on every launch.
    if !meta_flag_set(&conn, META_ENTITY_INDEX_BUILT) {
        let started = Instant::now();
        let built = conn
            .execute_batch(
                "INSERT OR IGNORE INTO entity_index(log_id, session_uuid, entity_id, name, matched) \
                 SELECT i.log_id, i.session_uuid, \
                        json_extract(e.value, '$.entityId'), \
                        LOWER(TRIM(COALESCE(NULLIF(json_extract(e.value, '$.displayName'), ''), \
                                            json_extract(e.value, '$.name'), ''))), \
                        LOWER(TRIM(COALESCE(json_extract(e.value, '$.match'), ''))) \
                 FROM interactions i, json_each(i.recognition_details, '$.entityMatches') e \
                 WHERE i.recognition_details IS NOT NULL \
                   AND i.recognition_details != '' \
                   AND json_valid(i.recognition_details) \
                   AND json_type(i.recognition_details, '$.entityMatches') = 'array' \
                   AND LOWER(TRIM(COALESCE(NULLIF(json_extract(e.value, '$.displayName'), ''), \
                                           json_extract(e.value, '$.name'), ''))) != ''",
            )
            .is_ok();
        if built {
            let rows: i64 = conn
                .query_row("SELECT COUNT(*) FROM entity_index", [], |r| r.get(0))
                .unwrap_or(0);
            log::info!(
                target: "import",
                "indexed {rows} triggered entities in {}ms",
                started.elapsed().as_millis()
            );
            set_meta_flag(&conn, META_ENTITY_INDEX_BUILT);
        }
    }

    if !meta_flag_set(&conn, META_COVERAGE_SETTLED) {
        match repair_unsettled_coverage(&conn) {
            Ok(n) => {
                if n > 0 {
                    log::info!(target: "import", "cleared unsettled coverage on {n} day(s)");
                }
                set_meta_flag(&conn, META_COVERAGE_SETTLED);
            }
            Err(e) => log::warn!(target: "import", "coverage repair skipped: {e}"),
        }
    }

    // Optional FTS5 and materialized summaries are repairable caches. Checked
    // by their ends on an ordinary open, and counted in full only when
    // something says they may have drifted: a run or purge that never
    // finished, or a row the search index refused. The counts were ~5 s of a
    // 6 s open on a full 90-day database.
    let verify = meta_flag_set(&conn, META_PENDING_FINALIZE) || meta_flag_set(&conn, META_VERIFY_ON_OPEN);
    repair_fts_index(&conn, verify);
    // An import run that never reached its finalize step left session_summary
    // stale. Only a full rebuild can fix it: the touched-session table was
    // per-connection and died with the process that abandoned the run.
    if meta_flag_set(&conn, META_PENDING_FINALIZE) {
        log::warn!(
            target: "import",
            "previous import run did not finalize — rebuilding session_summary in full"
        );
        rebuild_session_summary(&conn)?;
        clear_meta_flag(&conn, META_PENDING_FINALIZE);
    }
    if meta_flag_version(&conn, META_SESSION_SUMMARY_RULES) < SESSION_SUMMARY_RULES_VERSION {
        let started = Instant::now();
        report(MigrationPhase::Summary);
        rebuild_session_summary(&conn)?;
        set_meta_version(&conn, META_SESSION_SUMMARY_RULES, SESSION_SUMMARY_RULES_VERSION);
        log::info!(
            target: "import",
            "re-derived session_summary with rules v{SESSION_SUMMARY_RULES_VERSION} in {}ms",
            started.elapsed().as_millis()
        );
    }
    ensure_session_summary(&conn, verify)?;
    if verify {
        clear_meta_flag(&conn, META_VERIFY_ON_OPEN);
    }
    refresh_planner_stats(&conn, report);
    Ok(conn)
}

/// Take the planner statistics again when the database has outgrown them.
///
/// The gate used to be "does `sqlite_stat1` exist?", and a database created
/// fresh is opened empty: that `ANALYZE` measured nothing, created the table,
/// and so never ran again. `PRAGMA optimize` after each import used to cover
/// for it until v0.27.2 took it out (it re-analyzed whole tables on every
/// import after a launch). A database created since then searched with no
/// statistics at all, and without them SQLite drove the search from the
/// conversations in range — see docs/search.md → "A leaf drives its own
/// search" for what that cost, and docs/import.md → "Statistics follow the
/// database's size" for this rule.
///
/// Now: whenever the conversations have grown fourfold since they were last
/// measured, or never were. A day in or out of 90 does not move that, so it
/// runs a handful of times in a database's life — at its first import, and
/// at each 4× after — and the last one dominates: 12–14 s on 1.65M rows,
/// nearly all I/O, because `analysis_limit` samples the comparisons but every
/// index entry is still counted. Counting `session_summary`
/// to decide is milliseconds. Shrinking never triggers it; proportions,
/// which is what the planner reads, do not change with a purge.
fn refresh_planner_stats(conn: &Connection, report: MigrationReporter<'_>) -> bool {
    // The perf harnesses measure a database *without* statistics this way.
    #[cfg(test)]
    if std::env::var("CAI_NO_ANALYZE").is_ok() {
        return false;
    }
    let sessions: i64 = conn
        .query_row("SELECT COUNT(*) FROM session_summary", [], |r| r.get(0))
        .unwrap_or(0);
    // Nothing to measure yet; analyzing an empty table records nothing.
    if sessions == 0 {
        return false;
    }
    let measured: Option<i64> = conn
        .query_row(
            "SELECT MAX(CAST(stat AS INTEGER)) FROM sqlite_stat1 WHERE tbl = 'session_summary'",
            [],
            |r| r.get(0),
        )
        .ok()
        .flatten();
    if measured.map_or(false, |n| sessions <= n.saturating_mul(4)) {
        return false;
    }
    let started = Instant::now();
    report(MigrationPhase::Statistics);
    match conn.execute_batch("ANALYZE;") {
        Ok(()) => {
            log::info!(
                target: "import",
                "planner statistics taken at {sessions} conversations (were {measured:?}) in {}ms",
                started.elapsed().as_millis()
            );
            true
        }
        Err(e) => {
            log::warn!(target: "import", "ANALYZE failed: {e}");
            false
        }
    }
}

/// Convert MM/DD/YYYY HH:MM:SS to ISO-8601 (YYYY-MM-DDTHH:MM:SS)
///
/// Also normalizes timestamps that already arrive in ISO form. The Analytics
/// API can return `2026-03-25T09:30:22.605Z`; truncating to seconds keeps rows
/// imported from the API byte-identical to rows imported from a portal CSV,
/// which every `DATE(timestamp_start)` and range comparison in this app relies
/// on.
/// Allocating convenience form. The import path uses [`parse_ts_into`] with a
/// reused buffer; this exists so tests can assert on a plain `String`.
#[cfg(test)]
fn parse_ts(s: &str) -> String {
    let mut out = String::new();
    parse_ts_into(s, &mut out);
    out
}

/// [`parse_ts`] writing into a caller-owned buffer.
///
/// Called twice per imported row, so the allocations matter: the old shape
/// built a `Vec<&str>` per `split` plus a `String` per `format!`, four heap
/// allocations per row for what is fixed-width byte shuffling. The buffer is
/// reused across rows and only ever grows once.
fn parse_ts_into(s: &str, out: &mut String) {
    // expected: "03/25/2026 09:30:22"
    let s = s.trim();
    out.clear();
    let b = s.as_bytes();
    if b.len() >= 19 {
        // Portal form: MM/DD/YYYY followed by a space and HH:MM:SS. Every field
        // is fixed width, so index rather than split.
        if b[2] == b'/'
            && b[5] == b'/'
            && b[10] == b' '
            && b[..10]
                .iter()
                .enumerate()
                .all(|(i, c)| i == 2 || i == 5 || c.is_ascii_digit())
        {
            out.push_str(&s[6..10]); // YYYY
            out.push('-');
            out.push_str(&s[0..2]); // MM
            out.push('-');
            out.push_str(&s[3..5]); // DD
            out.push('T');
            // Deliberately the rest of the string, not just 8 bytes: the old
            // `splitn(2, ' ')` kept everything after the space, and some rows
            // carry sub-second or offset text that callers have always seen.
            out.push_str(&s[11..]);
            return;
        }
        // Same shape but not zero-padded ("3/5/2026 09:30:22"). Rare enough not
        // to optimise, but the original accepted it and the output must not
        // change for input this function already handled.
        if let Some((date, time)) = s.split_once(' ') {
            let mut it = date.split('/');
            if let (Some(mm), Some(dd), Some(yyyy), None) =
                (it.next(), it.next(), it.next(), it.next())
            {
                out.push_str(yyyy);
                out.push('-');
                out.push_str(mm);
                out.push('-');
                out.push_str(dd);
                out.push('T');
                out.push_str(time);
                return;
            }
        }
        if is_iso_second_prefix(s) {
            // Normalize the date/time separator to 'T' so a space-separated
            // ISO timestamp stores identically to a 'T'-separated one.
            out.push_str(&s[..10]);
            out.push('T');
            out.push_str(&s[11..19]);
            return;
        }
    }
    out.push_str(s);
}

/// True when the first 19 bytes look exactly like `YYYY-MM-DDTHH:MM:SS`.
fn is_iso_second_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 19 {
        return false;
    }
    let digits = [0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18];
    let dashes = [4, 7];
    let colons = [13, 16];
    digits.iter().all(|&i| b[i].is_ascii_digit())
        && dashes.iter().all(|&i| b[i] == b'-')
        && colons.iter().all(|&i| b[i] == b':')
        && (b[10] == b'T' || b[10] == b' ')
}

/// The retention cutoff as epoch seconds: UTC midnight of the day `max_days`
/// before `now_secs`. Everything before it goes.
///
/// A day boundary, not "now minus N days", because the purge runs on every
/// launch: a cutoff that moved with the clock found a handful of rows that
/// had just aged out on almost every start (4, 6, 25), and deleting even
/// four sets off the summary rebuild and FTS merge — about 1.5 s with the
/// database held. Snapped to a day, only the first launch of a UTC day has
/// anything to remove. It also keeps whole UTC days, which is how the
/// coverage masks and Stored data's "Older than retention" count them.
fn retention_cutoff_secs(now_secs: u64, max_days: u64) -> u64 {
    let raw = now_secs.saturating_sub(max_days * 24 * 3600);
    raw - raw % 86400
}

/// Delete interactions older than `max_days` — see [`retention_cutoff_secs`].
///
/// Records every affected session in [`TOUCHED_TABLE`] rather than rebuilding
/// `session_summary` itself, so one scoped rebuild in the caller covers both the
/// import and the purge instead of running two full rebuilds back to back.
///
/// Callers must have created the touched-session table via
/// [`reset_touched_sessions`] and must run [`rebuild_session_summary_touched`]
/// afterwards when this returns a non-zero count.
fn purge_old(conn: &Connection, max_days: u64) -> i64 {
    let cutoff = {
        use std::time::{SystemTime, UNIX_EPOCH};
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        retention_cutoff_secs(secs, max_days)
    };
    // timestamp_start stored as ISO text "YYYY-MM-DDTHH:MM:SS"
    // We compare against an ISO cutoff string
    let cutoff_dt = {
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(cutoff);
        let secs = cutoff;
        let s_secs = secs % 60;
        let mins = secs / 60 % 60;
        let hrs = secs / 3600 % 24;
        let days_since_epoch = secs / 86400;
        // Simple date calc from epoch
        let mut year = 1970u32;
        let mut rem_days = days_since_epoch as u32;
        loop {
            let days_in_year = if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) {
                366
            } else {
                365
            };
            if rem_days < days_in_year {
                break;
            }
            rem_days -= days_in_year;
            year += 1;
        }
        let month_days: [u32; 12] = [
            31,
            if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) {
                29
            } else {
                28
            },
            31,
            30,
            31,
            30,
            31,
            31,
            30,
            31,
            30,
            31,
        ];
        let mut month = 1u32;
        for &d in &month_days {
            if rem_days < d {
                break;
            }
            rem_days -= d;
            month += 1;
        }
        let day = rem_days + 1;
        let _ = t; // suppress unused
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
            year, month, day, hrs, mins, s_secs
        )
    };
    // Record the sessions about to lose rows *before* they are deleted, so the
    // caller's scoped rebuild covers them. Read from the summary: a session
    // has a row before the cutoff exactly when its `first_ts` — the MIN of
    // its rows' timestamps — is, and `idx_summary_first_ts` answers that in
    // milliseconds. Collecting it from `interactions` fetched every purged
    // row in full for one column: 2 s a day on a full 90-day database. The
    // summary is current here: `open_db` rebuilds it in full when a run or
    // purge was left unfinished, and the purge runs after the open.
    let _ = conn.execute(
        &format!(
            "INSERT OR IGNORE INTO {TOUCHED_TABLE}(session_uuid) \
             SELECT session_uuid FROM session_summary WHERE first_ts < ?1"
        ),
        params![cutoff_dt],
    );
    // Remove stale FTS5 and entity entries before deleting from interactions
    let _ = conn.execute(
        "DELETE FROM interactions_fts WHERE rowid IN \
         (SELECT log_id FROM interactions WHERE timestamp_start < ?1)",
        params![cutoff_dt],
    );
    let _ = conn.execute(
        "DELETE FROM entity_index WHERE log_id IN \
         (SELECT log_id FROM interactions WHERE timestamp_start < ?1)",
        params![cutoff_dt],
    );
    let _ = conn.execute(
        "DELETE FROM gap_fixed WHERE log_id IN \
         (SELECT log_id FROM interactions WHERE timestamp_start < ?1)",
        params![cutoff_dt],
    );
    let _ = conn.execute(
        "DELETE FROM answer_index WHERE log_id IN \
         (SELECT log_id FROM interactions WHERE timestamp_start < ?1)",
        params![cutoff_dt],
    );
    let deleted = conn
        .execute(
            "DELETE FROM interactions WHERE timestamp_start < ?1",
            params![cutoff_dt],
        )
        .unwrap_or(0) as i64;
    // Drop the coverage record for whatever was purged, or those hours would
    // read as "already imported" while holding no rows. The cutoff falls
    // mid-day, so the day it lands in keeps the hours at or after it.
    let cutoff_day = &cutoff_dt[..10];
    let cutoff_hour: u32 = cutoff_dt[11..13].parse().unwrap_or(0);
    let _ = conn.execute(
        "DELETE FROM imported_windows WHERE day < ?1",
        params![cutoff_day],
    );
    if cutoff_hour > 0 {
        let below_cutoff: i64 = (1 << cutoff_hour) - 1;
        let _ = conn.execute(
            "UPDATE imported_windows SET hours = hours & ~?2 WHERE day = ?1",
            params![cutoff_day, below_cutoff],
        );
    }
    if deleted > 0 {
        cleanup_orphan_contexts_touched(conn);
    }
    deleted
}

// ── Conversation Tauri commands ───────────────────────────────────────────────

#[tauri::command]
async fn set_db_path(
    app: AppHandle,
    db_state: State<'_, SharedDbState>,
    search_interrupt: State<'_, SharedSearchInterrupt>,
    path: String,
) -> Result<(), String> {
    let db = db_state.inner().clone();
    let interrupt_state = search_interrupt.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        // Reopening the file a purge is running on would run the open's
        // migrations against its write lock — see `PurgeGate`.
        PURGE_GATE.wait_for(&path);
        // A first open of an unmigrated database is not the sub-second
        // operation the overlay's "Opening database…" implies — see
        // `DB_MIGRATION_EVENT`. Emitting from inside `spawn_blocking` is fine:
        // the work is on this thread, but the event goes out through the app
        // handle rather than through the blocked runtime.
        let interrupt_handle = open_into_state(&db, &path, &|phase| {
            let _ = app.emit(DB_MIGRATION_EVENT, phase.payload());
        })?;
        let mut ih = interrupt_state.lock().map_err(|e| e.to_string())?;
        *ih = Some(interrupt_handle);
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Open `path` and make it the conversations database.
///
/// **Reopening the file that is already open closes the old connection
/// first, and holds the lock until the new one is in.** Otherwise the new
/// connection ran its migrations — writes, some of them a minute long — while
/// the old one was still live and serving commands against the same file. Two
/// connections to one file is exactly how SQLite says "database is locked":
/// the log carries a run of migrations that failed that way and retried on the
/// next open. The renderer now joins a second open of the same path rather
/// than starting one (`convDbOpen`); this is the backend keeping the same
/// promise, whoever calls it. A command arriving meanwhile waits for the lock
/// instead of meeting the old connection.
///
/// A *different* file is opened beside the current one, which stays usable
/// until the swap: two files cannot lock each other, and a failed open of a
/// new file should leave the one that works in place.
fn open_into_state(
    db: &SharedDbState,
    path: &str,
    report: MigrationReporter,
) -> Result<Arc<rusqlite::InterruptHandle>, String> {
    let mut reopening = {
        let mut state = db.lock().map_err(|e| e.to_string())?;
        if state.path.as_deref() == Some(path) {
            state.conn = None;
            state.path = None;
            state.insight_scope = InsightScopeCache::default();
            Some(state)
        } else {
            None
        }
    };
    let conn = open_db_reporting(path, report)?;
    let interrupt_handle = Arc::new(conn.get_interrupt_handle());
    let mut state = match reopening.take() {
        Some(state) => state,
        None => db.lock().map_err(|e| e.to_string())?,
    };
    state.conn = Some(conn);
    state.path = Some(path.to_string());
    // The Insights temp tables lived on the connection that just went away.
    state.insight_scope = InsightScopeCache::default();
    Ok(interrupt_handle)
}

/// Off the main thread for the same reason as every other command that takes
/// the database lock: a long query — an Insights read, an import, a VACUUM —
/// holds it for seconds, and a synchronous command waiting on it would freeze
/// the window (and queue the very `cancel_db_query` that could free it).
#[tauri::command]
async fn get_db_path(db_state: State<'_, SharedDbState>) -> Result<Option<String>, String> {
    let db = db_state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || db.lock().ok().and_then(|s| s.path.clone()))
        .await
        .map_err(|e| e.to_string())
}

/// Interrupt whatever the conversations database is running.
///
/// One connection behind one mutex means at most one statement is ever in
/// flight, so there is nothing to address: a session search and an Insights
/// read cannot both be running. SQLite makes the call a no-op when nothing is
/// running, which is what makes it safe to fire on a modal close without
/// racing the query that just finished.
///
/// It does not take the database lock — it could not; the query holding it is
/// the one being interrupted.
#[tauri::command]
fn cancel_db_query(search_interrupt: State<SharedSearchInterrupt>) -> Result<(), String> {
    if let Some(handle) = search_interrupt.lock().map_err(|e| e.to_string())?.as_ref() {
        handle.interrupt();
    }
    Ok(())
}

#[tauri::command]
async fn select_csv_files(app: AppHandle) -> FileDialogResult {
    use tauri_plugin_dialog::DialogExt;
    use tokio::sync::oneshot;

    let (tx, rx) = oneshot::channel::<Vec<String>>();

    app.dialog()
        .file()
        .add_filter("CSV files", &["csv"])
        .pick_files(move |paths| {
            let result = paths
                .unwrap_or_default()
                .into_iter()
                .filter_map(|p| p.into_path().ok())
                .map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            let _ = tx.send(result);
        });

    match rx.await {
        Ok(paths) if !paths.is_empty() => FileDialogResult {
            ok: true,
            canceled: false,
            paths,
        },
        _ => FileDialogResult {
            ok: false,
            canceled: true,
            paths: vec![],
        },
    }
}

#[tauri::command]
async fn select_db_save_path(app: AppHandle) -> FileSaveResult {
    use tauri_plugin_dialog::DialogExt;
    use tokio::sync::oneshot;

    let (tx, rx) = oneshot::channel::<Option<PathBuf>>();

    app.dialog()
        .file()
        .add_filter("SQLite Database", &["db"])
        .set_file_name("conversations.db")
        .save_file(move |path| {
            let p = path.and_then(|fp| fp.into_path().ok());
            let _ = tx.send(p);
        });

    match rx.await.ok().flatten() {
        Some(path) => FileSaveResult {
            ok: true,
            canceled: false,
            path: Some(path.to_string_lossy().into_owned()),
        },
        None => FileSaveResult {
            ok: false,
            canceled: true,
            path: None,
        },
    }
}

#[tauri::command]
/// The dialog filter label and the forced extension for one export format.
///
/// An unknown format is `None` and becomes an error before any dialog opens,
/// never a default: a typo'd format silently writing a `.json` is corruption
/// with a success toast over it.
fn export_format(format: &str) -> Option<(&'static str, &'static str)> {
    Some(match format {
        "json" => ("JSON", "json"),
        "png" => ("PNG image", "png"),
        "svg" => ("SVG image", "svg"),
        "csv" => ("CSV", "csv"),
        "tsv" => ("Tab-separated", "tsv"),
        "html" => ("HTML", "html"),
        "md" => ("Markdown", "md"),
        "jsonl" => ("JSON Lines", "jsonl"),
        "txt" => ("Text", "txt"),
        "xlsx" => ("Excel workbook", "xlsx"),
        _ => return None,
    })
}

/// Ask for a path and write the bytes.
///
/// One body for every export, because two independent implementations of
/// "open a dialog, force the extension, write" is exactly how the forced
/// extension comes to differ between them.
async fn save_with_dialog(
    app: AppHandle,
    default_name: String,
    format: &str,
    data: Vec<u8>,
) -> Result<FileSaveResult, String> {
    use tauri_plugin_dialog::DialogExt;
    use tokio::sync::oneshot;

    let Some((label, ext)) = export_format(format) else {
        return Err(format!("Unknown export format: {format}"));
    };

    let (tx, rx) = oneshot::channel::<Option<PathBuf>>();

    app.dialog()
        .file()
        .add_filter(label, &[ext])
        .set_file_name(&default_name)
        .save_file(move |path| {
            let p = path.and_then(|fp| fp.into_path().ok());
            let _ = tx.send(p);
        });

    let Some(mut path) = rx.await.ok().flatten() else {
        return Ok(FileSaveResult {
            ok: false,
            canceled: true,
            path: None,
        });
    };
    if path.extension().and_then(|e| e.to_str()) != Some(ext) {
        path.set_extension(ext);
    }
    fs::write(&path, data).map_err(|e| format!("Cannot write export file: {e}"))?;

    Ok(FileSaveResult {
        ok: true,
        canceled: false,
        path: Some(path.to_string_lossy().into_owned()),
    })
}

#[tauri::command]
async fn save_export_text(
    app: AppHandle,
    default_name: String,
    format: String,
    content: String,
) -> Result<FileSaveResult, String> {
    save_with_dialog(app, default_name, &format, content.into_bytes()).await
}

/// The binary half — today, a rasterised chart.
///
/// The bytes arrive as a plain number array from the renderer, which serde
/// deserializes straight into `Vec<u8>`. A 2x PNG of a chart is 60-150 KB, so
/// the JSON is a few hundred kilobytes on a user-initiated save; a base64
/// crate or a raw-body `Request` would both cost more than that saves, and the
/// latter cannot carry the filename alongside the bytes.
#[tauri::command]
async fn save_export_bytes(
    app: AppHandle,
    default_name: String,
    format: String,
    content: Vec<u8>,
) -> Result<FileSaveResult, String> {
    save_with_dialog(app, default_name, &format, content).await
}

/// A one-sheet `.xlsx` from rows the renderer already has — what is on screen,
/// filtered and sorted the way it is on screen. See `xlsx.rs`.
#[tauri::command]
async fn save_export_xlsx(
    app: AppHandle,
    default_name: String,
    sheet: xlsx::XlsxSheet,
) -> Result<FileSaveResult, String> {
    let bytes = xlsx::build(&sheet)?;
    save_with_dialog(app, default_name, "xlsx", bytes).await
}

// ── GAP analysis ─────────────────────────────────────────────────────────────
//
// The low-recognition interactions of a date range, one row each, as a work
// list: what the user asked, what they got, how sure the recognizer was, and
// whether someone has dealt with it. See docs/gap.md.

/// At most this many rows come back. A range that holds more is a range to
/// narrow, and the renderer says so rather than silently showing a sample.
const GAP_ROW_LIMIT: i64 = 20_000;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GapArgs {
    from_utc: String,
    to_utc: String,
    threshold: i64,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct GapRow {
    log_id: i64,
    session_uuid: String,
    timestamp: String,
    question: String,
    response: String,
    recognition: f64,
    recognition_type: String,
    article_ids: String,
    dialog_paths: String,
    culture: String,
    /// The conversation's `translation_language` context, when it set one —
    /// the language the bot actually answered in. The chat header badge
    /// prefers it over the culture, as the conversation list's badge does.
    translation_language: String,
    fixed_at: Option<String>,
    note: String,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct GapResult {
    rows: Vec<GapRow>,
    truncated: bool,
}

/// `YYYY-MM-DDTHH:MM:SS`, the shape `timestamp_start` is stored in and the
/// only shape the range compares correctly against as a string.
fn is_naive_utc_stamp(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 19
        && b.iter().enumerate().all(|(i, c)| match i {
            4 | 7 => *c == b'-',
            10 => *c == b'T',
            13 | 16 => *c == b':',
            _ => c.is_ascii_digit(),
        })
}

/// The rows, split out of the command so it can run against a test connection.
///
/// "Low" is exactly the row-level predicate the Low % pill uses — a score above
/// zero and strictly under the threshold, GenAI excluded — and "zero" is the
/// Zero % pill's: scored 0 by a recognizer that ran. Both are gaps; the renderer
/// lets the user tell them apart. A turn with no question text has nothing to
/// improve and is left out.
fn gap_rows(conn: &Connection, args: &GapArgs) -> Result<GapResult, String> {
    if !is_naive_utc_stamp(&args.from_utc) || !is_naive_utc_stamp(&args.to_utc) {
        return Err("The date range must be YYYY-MM-DDTHH:MM:SS.".into());
    }
    if !(1..=99).contains(&args.threshold) {
        return Err("The threshold must be between 1 and 99.".into());
    }
    let mut stmt = conn
        .prepare_cached(
            "SELECT i.log_id, i.session_uuid, i.timestamp_start, \
                    COALESCE(i.interaction_value, ''), COALESCE(i.output_text, ''), \
                    COALESCE(i.recognition_quality, 0), COALESCE(i.recognition_type, ''), \
                    COALESCE(i.article_ids, ''), COALESCE(i.dialog_paths, ''), \
                    COALESCE(i.culture, ''), g.fixed_at, COALESCE(g.note, ''), \
                    COALESCE((SELECT c.value FROM context_index c \
                              WHERE c.name = 'translation_language' \
                                AND c.session_uuid = i.session_uuid \
                              ORDER BY c.value LIMIT 1), '') \
             FROM interactions i LEFT JOIN gap_fixed g ON g.log_id = i.log_id \
             WHERE i.timestamp_start >= ?1 AND i.timestamp_start <= ?2 \
               AND ((i.recognition_quality > 0 AND i.recognition_quality < ?3) \
                    OR (i.recognition_quality = 0 AND COALESCE(i.recognition_type, '') != '')) \
               AND COALESCE(i.recognition_type, '') != 'GenerativeAI' \
               AND COALESCE(i.main_interaction_type, '') != 'GenerativeAI' \
               AND TRIM(COALESCE(i.interaction_value, '')) != '' \
             ORDER BY i.timestamp_start DESC, i.log_id DESC \
             LIMIT ?4",
        )
        .map_err(|e| format!("Prepare error: {e}"))?;
    let mut rows: Vec<GapRow> = stmt
        .query_map(
            params![args.from_utc, args.to_utc, args.threshold, GAP_ROW_LIMIT + 1],
            |r| {
                Ok(GapRow {
                    log_id: r.get(0)?,
                    session_uuid: r.get(1)?,
                    timestamp: r.get(2)?,
                    question: r.get(3)?,
                    response: r.get(4)?,
                    recognition: r.get(5)?,
                    recognition_type: r.get(6)?,
                    article_ids: r.get(7)?,
                    dialog_paths: r.get(8)?,
                    culture: r.get(9)?,
                    fixed_at: r.get(10)?,
                    note: r.get(11)?,
                    translation_language: r.get(12)?,
                })
            },
        )
        .map_err(|e| format!("Query error: {e}"))?
        .filter_map(|r| r.ok())
        .collect();
    let truncated = rows.len() as i64 > GAP_ROW_LIMIT;
    rows.truncate(GAP_ROW_LIMIT as usize);
    Ok(GapResult { rows, truncated })
}

#[tauri::command]
async fn get_gap_interactions(
    db_state: State<'_, SharedDbState>,
    args: GapArgs,
) -> Result<GapResult, String> {
    let db = db_state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = db.lock().map_err(|e| e.to_string())?;
        let conn = state.conn.as_ref().ok_or("No database open.")?;
        gap_rows(conn, &args)
    })
    .await
    .map_err(|e| e.to_string())?
}

// ── GAP feedback ─────────────────────────────────────────────────────────────
//
// The other half of "what is the bot getting wrong": not what it failed to
// recognise, but what it answered and was told was wrong. The renderer groups
// these per Article / Dialog node / Dialog and ranks them by positive share.

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GapFeedbackArgs {
    from_utc: String,
    to_utc: String,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct GapFeedbackRow {
    /// The **answer** that was rated, not the rating row.
    log_id: i64,
    session_uuid: String,
    timestamp: String,
    question: String,
    response: String,
    article_ids: String,
    culture: String,
    translation_language: String,
    /// The answer's latest rating: 1 up, -1 down. CM.com reports "one
    /// feedback item per interaction – the latest one", and so does Insights.
    score: i64,
    /// When the answer was marked fixed — the same `gap_fixed` mark the
    /// Recognition list sets, keyed by the answer's log id, so an answer that
    /// is on both lists is fixed on both.
    fixed_at: Option<String>,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct GapFeedbackResult {
    rows: Vec<GapFeedbackRow>,
    truncated: bool,
}

/// Every answer rated in a range, newest first.
///
/// A rating is its own `Feedback` row naming the answer it is about
/// (`originatingInteractionId`); an older row carries the score on the answer
/// itself, which is then its own origin — both exactly as the Insights feedback
/// card reads them. The range is the *rating's* time, found through
/// `idx_timestamp`; the answer is met through `idx_session_ts`, since the two
/// share a conversation and nothing indexes `interaction_uuid` alone.
///
/// The alias is `origin_uuid`, never `oid`: that is SQLite's own name for the
/// rowid, and over one table `GROUP BY oid` groups by the *rating's* rowid —
/// an answer rated twice came back twice, once per thumb.
fn gap_feedback_rows(conn: &Connection, args: &GapFeedbackArgs) -> Result<GapFeedbackResult, String> {
    if !is_naive_utc_stamp(&args.from_utc) || !is_naive_utc_stamp(&args.to_utc) {
        return Err("The date range must be YYYY-MM-DDTHH:MM:SS.".into());
    }
    let sql = format!(
        "WITH r AS MATERIALIZED ( \
           SELECT i.session_uuid AS session_uuid, \
                  COALESCE(CASE WHEN json_valid(i.feedback_info) THEN \
                           json_extract(i.feedback_info, '$.originatingInteractionId') END, \
                           i.interaction_uuid) AS origin_uuid, \
                  MAX(i.log_id) AS last_log, \
                  CASE WHEN {FEEDBACK_POS_ROW} THEN 1 ELSE -1 END AS score \
           FROM interactions i \
           WHERE i.timestamp_start >= ?1 AND i.timestamp_start <= ?2 AND {FEEDBACK_ROW} \
           GROUP BY i.session_uuid, origin_uuid) \
         SELECT o.log_id, o.session_uuid, o.timestamp_start, \
                COALESCE(o.interaction_value, ''), COALESCE(o.output_text, ''), \
                COALESCE(o.article_ids, ''), COALESCE(o.culture, ''), r.score, \
                COALESCE((SELECT c.value FROM context_index c \
                          WHERE c.name = 'translation_language' \
                            AND c.session_uuid = o.session_uuid \
                          ORDER BY c.value LIMIT 1), ''), \
                f.fixed_at \
         FROM r JOIN interactions o \
           ON o.session_uuid = r.session_uuid AND o.interaction_uuid = r.origin_uuid \
         LEFT JOIN gap_fixed f ON f.log_id = o.log_id \
         WHERE {answer} \
         ORDER BY o.timestamp_start DESC, o.log_id DESC \
         LIMIT ?3",
        answer = answer_row!("o"),
    );
    let mut stmt = conn
        .prepare_cached(&sql)
        .map_err(|e| format!("Prepare error: {e}"))?;
    let mut rows: Vec<GapFeedbackRow> = stmt
        .query_map(params![args.from_utc, args.to_utc, GAP_ROW_LIMIT + 1], |r| {
            Ok(GapFeedbackRow {
                log_id: r.get(0)?,
                session_uuid: r.get(1)?,
                timestamp: r.get(2)?,
                question: r.get(3)?,
                response: r.get(4)?,
                article_ids: r.get(5)?,
                culture: r.get(6)?,
                score: r.get(7)?,
                translation_language: r.get(8)?,
                fixed_at: r.get(9)?,
            })
        })
        .map_err(|e| format!("Query error: {e}"))?
        .filter_map(|r| r.ok())
        .collect();
    let truncated = rows.len() as i64 > GAP_ROW_LIMIT;
    rows.truncate(GAP_ROW_LIMIT as usize);
    Ok(GapFeedbackResult { rows, truncated })
}

#[tauri::command]
async fn get_gap_feedback(
    db_state: State<'_, SharedDbState>,
    args: GapFeedbackArgs,
) -> Result<GapFeedbackResult, String> {
    let db = db_state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = db.lock().map_err(|e| e.to_string())?;
        let conn = state.conn.as_ref().ok_or("No database open.")?;
        gap_feedback_rows(conn, &args)
    })
    .await
    .map_err(|e| e.to_string())?
}

// ── Analysis: GenAI ──────────────────────────────────────────────────────────
//
// Every question a generative answer was given to in a range, with the answer,
// the sources it drew on, and how it was rated — the third work list beside
// recognition and feedback. See docs/gap.md → "GenAI".

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct GapGenAiRow {
    log_id: i64,
    session_uuid: String,
    timestamp: String,
    question: String,
    response: String,
    /// `GenerativeAI` when GenAI answered alone, anything else when it rode
    /// along with another answer type (`all_interaction_types` names both).
    main_type: String,
    faqs_found: String,
    culture: String,
    translation_language: String,
    /// This answer's latest rating, or none when nobody rated it — the same
    /// resolution as `gap_feedback_rows`.
    score: Option<i64>,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct GapGenAiResult {
    rows: Vec<GapGenAiRow>,
    truncated: bool,
}

/// The GenAI answers of a range, newest first.
///
/// "GenAI" is exactly the conversation list's GenAI pill, row for row
/// (`main_interaction_type` or `all_interaction_types` naming it), so the two
/// cannot disagree about which turns count. A turn with no question text is
/// left out, as in the recognition list. The rating is looked up per row
/// within its own conversation (`idx_session_ts`), where the handful of
/// `Feedback` rows that could name it live.
fn gap_genai_rows(conn: &Connection, args: &GapFeedbackArgs) -> Result<GapGenAiResult, String> {
    if !is_naive_utc_stamp(&args.from_utc) || !is_naive_utc_stamp(&args.to_utc) {
        return Err("The date range must be YYYY-MM-DDTHH:MM:SS.".into());
    }
    let sql = format!(
        "SELECT o.log_id, o.session_uuid, o.timestamp_start, \
                COALESCE(o.interaction_value, ''), COALESCE(o.output_text, ''), \
                COALESCE(o.main_interaction_type, ''), COALESCE(o.faqs_found, ''), \
                COALESCE(o.culture, ''), \
                COALESCE((SELECT c.value FROM context_index c \
                          WHERE c.name = 'translation_language' \
                            AND c.session_uuid = o.session_uuid \
                          ORDER BY c.value LIMIT 1), ''), \
                (SELECT CASE WHEN {FEEDBACK_POS_ROW} THEN 1 ELSE -1 END \
                 FROM interactions i \
                 WHERE i.session_uuid = o.session_uuid AND {FEEDBACK_ROW} \
                   AND COALESCE(CASE WHEN json_valid(i.feedback_info) THEN \
                         json_extract(i.feedback_info, '$.originatingInteractionId') END, \
                         i.interaction_uuid) = o.interaction_uuid \
                 ORDER BY i.log_id DESC LIMIT 1) \
         FROM interactions o \
         WHERE o.timestamp_start >= ?1 AND o.timestamp_start <= ?2 \
           AND (o.main_interaction_type = 'GenerativeAI' \
                OR o.all_interaction_types LIKE '%GenerativeAI%') \
           AND TRIM(COALESCE(o.interaction_value, '')) != '' \
         ORDER BY o.timestamp_start DESC, o.log_id DESC \
         LIMIT ?3"
    );
    let mut stmt = conn
        .prepare_cached(&sql)
        .map_err(|e| format!("Prepare error: {e}"))?;
    let mut rows: Vec<GapGenAiRow> = stmt
        .query_map(params![args.from_utc, args.to_utc, GAP_ROW_LIMIT + 1], |r| {
            Ok(GapGenAiRow {
                log_id: r.get(0)?,
                session_uuid: r.get(1)?,
                timestamp: r.get(2)?,
                question: r.get(3)?,
                response: r.get(4)?,
                main_type: r.get(5)?,
                faqs_found: r.get(6)?,
                culture: r.get(7)?,
                translation_language: r.get(8)?,
                score: r.get(9)?,
            })
        })
        .map_err(|e| format!("Query error: {e}"))?
        .filter_map(|r| r.ok())
        .collect();
    let truncated = rows.len() as i64 > GAP_ROW_LIMIT;
    rows.truncate(GAP_ROW_LIMIT as usize);
    Ok(GapGenAiResult { rows, truncated })
}

#[tauri::command]
async fn get_gap_genai(
    db_state: State<'_, SharedDbState>,
    args: GapFeedbackArgs,
) -> Result<GapGenAiResult, String> {
    let db = db_state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = db.lock().map_err(|e| e.to_string())?;
        let conn = state.conn.as_ref().ok_or("No database open.")?;
        gap_genai_rows(conn, &args)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Mark (or unmark) interactions as dealt with. Returns the timestamp written,
/// so the renderer shows the same one the database holds.
fn set_gap_fixed_rows(
    conn: &Connection,
    log_ids: &[i64],
    fixed: bool,
    note: Option<&str>,
) -> Result<String, String> {
    if log_ids.len() > GAP_ROW_LIMIT as usize {
        return Err("Too many rows at once.".into());
    }
    let now: String = conn
        .query_row("SELECT strftime('%Y-%m-%dT%H:%M:%S', 'now')", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    for id in log_ids {
        if fixed {
            tx.execute(
                "INSERT INTO gap_fixed (log_id, session_uuid, fixed_at, note) \
                 SELECT log_id, session_uuid, ?2, ?3 FROM interactions WHERE log_id = ?1 \
                 ON CONFLICT(log_id) DO UPDATE SET note = CASE WHEN ?4 THEN excluded.note ELSE note END",
                params![id, now, note.unwrap_or(""), note.is_some()],
            )
            .map_err(|e| e.to_string())?;
        } else {
            tx.execute("DELETE FROM gap_fixed WHERE log_id = ?1", params![id])
                .map_err(|e| e.to_string())?;
        }
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(now)
}

/// The pipette beside each Insights colour: macOS's system colour sampler.
/// `Ok(None)` when the user cancels; `Err("unsupported")` off macOS, where the
/// renderer uses the webview's own `EyeDropper` instead. See `screen_color.rs`.
#[tauri::command]
async fn pick_screen_color(app: tauri::AppHandle) -> Result<Option<String>, String> {
    screen_color::pick(app).await
}

#[tauri::command]
async fn set_gap_fixed(
    db_state: State<'_, SharedDbState>,
    log_ids: Vec<i64>,
    fixed: bool,
    note: Option<String>,
) -> Result<String, String> {
    let db = db_state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = lock_for_write(&db)?;
        let conn = state.conn.as_ref().ok_or("No database open.")?;
        set_gap_fixed_rows(conn, &log_ids, fixed, note.as_deref())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Unchanged in name, signature and behaviour — a collection export is a
/// `.json` and has no format to choose.
#[tauri::command]
async fn save_collection_export(
    app: AppHandle,
    default_name: String,
    content: String,
) -> Result<FileSaveResult, String> {
    save_with_dialog(app, default_name, "json", content.into_bytes()).await
}

/// One file of a folder export: a collection's name and its JSON.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CollectionExportFile {
    name: String,
    content: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FolderExportResult {
    ok: bool,
    canceled: bool,
    path: Option<String>,
    written: Vec<String>,
    overwritten: Vec<String>,
}

/// A collection name as a file name: path separators, reserved characters and
/// control characters become `_`, leading dots and trailing dots/spaces go (so a
/// name can never point outside the chosen folder or be hidden), and an empty
/// result becomes `collection`. Capped at 120 characters.
fn collection_file_stem(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .take(120)
        .collect();
    let trimmed = cleaned
        .trim_start_matches(['.', ' '])
        .trim_end_matches(['.', ' '])
        .to_string();
    if trimmed.is_empty() {
        "collection".to_string()
    } else {
        trimmed
    }
}

/// File names for a folder export: one `<stem>.json` each, a repeated name
/// numbered (`Name (2).json`) rather than overwriting its sibling. Compared
/// case-insensitively, since macOS and Windows file systems are.
fn collection_file_names(names: &[String]) -> Vec<String> {
    let mut used = std::collections::HashSet::new();
    names
        .iter()
        .map(|n| {
            let stem = collection_file_stem(n);
            let mut candidate = format!("{stem}.json");
            let mut i = 2;
            while !used.insert(candidate.to_lowercase()) {
                candidate = format!("{stem} ({i}).json");
                i += 1;
            }
            candidate
        })
        .collect()
}

/// Asks for a folder and writes every collection of a Collections folder into
/// it, one `.json` per collection. Takes names and contents, never paths: the
/// file names are built here, inside the picked folder.
#[tauri::command]
async fn save_collection_folder_export(
    app: AppHandle,
    files: Vec<CollectionExportFile>,
) -> Result<FolderExportResult, String> {
    use tauri_plugin_dialog::DialogExt;
    use tokio::sync::oneshot;

    if files.is_empty() {
        return Err("Nothing to export".into());
    }
    if files.len() > 500 {
        return Err("Too many collections in one export".into());
    }

    let (tx, rx) = oneshot::channel::<Option<PathBuf>>();
    app.dialog().file().pick_folder(move |path| {
        let _ = tx.send(path.and_then(|f| f.into_path().ok()));
    });
    let Some(dir) = rx.await.ok().flatten() else {
        return Ok(FolderExportResult {
            ok: false,
            canceled: true,
            path: None,
            written: vec![],
            overwritten: vec![],
        });
    };
    if !dir.is_dir() {
        return Err("The chosen folder does not exist".into());
    }

    let names = collection_file_names(&files.iter().map(|f| f.name.clone()).collect::<Vec<_>>());
    let mut written = Vec::new();
    let mut overwritten = Vec::new();
    for (file, name) in files.iter().zip(names) {
        let path = dir.join(&name);
        if path.exists() {
            overwritten.push(name.clone());
        }
        fs::write(&path, file.content.as_bytes())
            .map_err(|e| format!("Cannot write {name}: {e}"))?;
        written.push(name);
    }
    Ok(FolderExportResult {
        ok: true,
        canceled: false,
        path: Some(dir.to_string_lossy().into_owned()),
        written,
        overwritten,
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UrlCheckResult {
    url: String,
    /// The HTTP status of the last response, after redirects.
    status: Option<u16>,
    /// Where the redirects ended, when that is not `url`.
    final_url: Option<String>,
    /// The status of each redirect followed, in order: 301/308 permanent,
    /// 302/303/307 temporary. Empty when the URL answered directly.
    redirects: Vec<u16>,
    /// The final page's `<title>`, when it is HTML — how a "not found" page
    /// that answers 200 is recognised.
    title: Option<String>,
    /// Why there is no status: timeout, DNS, TLS, refused…
    error: Option<String>,
    elapsed_ms: u64,
}

const URL_CHECK_MAX_PER_CALL: usize = 64;
const URL_CHECK_CONCURRENCY: usize = 8;
const URL_CHECK_MAX_REDIRECTS: usize = 10;
/// How much of an HTML page is read for its title. Titles sit in `<head>`.
const URL_CHECK_TITLE_BYTES: usize = 32 * 1024;

/// Only absolute http(s) URLs of a sane length are checked; anything else is
/// refused before a request goes out.
fn url_check_target(raw: &str) -> Result<reqwest::Url, String> {
    if raw.len() > 4096 {
        return Err("URL too long".into());
    }
    let url = reqwest::Url::parse(raw.trim()).map_err(|_| "Not a valid URL".to_string())?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err("Only http and https URLs are checked".into());
    }
    Ok(url)
}

/// The text of the first `<title>` in `html`, entities for the common
/// characters undone and whitespace collapsed; capped at 200 characters.
fn html_title(html: &str) -> Option<String> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"(?is)<title[^>]*>(.*?)</title>").unwrap());
    let raw = re.captures(html)?.get(1)?.as_str();
    let text = raw
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ");
    let text: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        None
    } else {
        Some(text.chars().take(200).collect())
    }
}

/// GET, following redirects by hand so each hop's status is known — whether a
/// page *moved* (301/308) or is *temporarily* elsewhere is in the first hop,
/// which an automatic redirect policy hides. Of an HTML page, the first
/// `URL_CHECK_TITLE_BYTES` are read for its title; no other body is read.
/// GET rather than HEAD: many servers and CDNs answer HEAD differently.
async fn check_one_url(client: &reqwest::Client, raw: String) -> UrlCheckResult {
    let started = std::time::Instant::now();
    let fail = |raw: String, redirects: Vec<u16>, e: String, started: std::time::Instant| UrlCheckResult {
        url: raw,
        status: None,
        final_url: None,
        redirects,
        title: None,
        error: Some(e),
        elapsed_ms: started.elapsed().as_millis() as u64,
    };
    let first = match url_check_target(&raw) {
        Ok(u) => u,
        Err(e) => return fail(raw, vec![], e, started),
    };
    let mut url = first.clone();
    let mut redirects = Vec::new();
    loop {
        let mut res = match client.get(url.clone()).send().await {
            Ok(r) => r,
            Err(e) => {
                let why = if e.is_timeout() {
                    "Timed out".to_string()
                } else if e.is_connect() {
                    "Could not connect (DNS, refused or TLS)".to_string()
                } else {
                    e.to_string()
                };
                return fail(raw, redirects, why, started);
            }
        };
        let status = res.status();
        if status.is_redirection() {
            let next = res
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|loc| url.join(loc).ok())
                .filter(|u| matches!(u.scheme(), "http" | "https"));
            if let Some(next) = next {
                redirects.push(status.as_u16());
                if redirects.len() > URL_CHECK_MAX_REDIRECTS {
                    return fail(raw, redirects, "Too many redirects".into(), started);
                }
                url = next;
                continue;
            }
            // A redirect with no usable Location is the answer itself.
        }
        let is_html = res
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|t| t.to_ascii_lowercase().contains("text/html"))
            .unwrap_or(false);
        let mut title = None;
        if is_html {
            let mut buf: Vec<u8> = Vec::new();
            while buf.len() < URL_CHECK_TITLE_BYTES {
                match res.chunk().await {
                    Ok(Some(c)) => buf.extend_from_slice(&c),
                    _ => break,
                }
            }
            buf.truncate(URL_CHECK_TITLE_BYTES);
            title = html_title(&String::from_utf8_lossy(&buf));
        }
        return UrlCheckResult {
            final_url: if url != first { Some(url.to_string()) } else { None },
            status: Some(status.as_u16()),
            url: raw,
            redirects,
            title,
            error: None,
            elapsed_ms: started.elapsed().as_millis() as u64,
        };
    }
}

/// Checks whether each URL still answers — the Advanced tools link checker.
/// At most `URL_CHECK_MAX_PER_CALL` per call; the renderer sends batches so it
/// can show progress and stop between them. Results come back in input order.
#[tauri::command]
async fn check_urls(urls: Vec<String>) -> Result<Vec<UrlCheckResult>, String> {
    if urls.len() > URL_CHECK_MAX_PER_CALL {
        return Err(format!("At most {URL_CHECK_MAX_PER_CALL} URLs per call"));
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .connect_timeout(std::time::Duration::from_secs(8))
        // Followed by hand in `check_one_url`, which records every hop.
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("Mozilla/5.0 (compatible; ContentLinkChecker/1.0)")
        .build()
        .map_err(|e| e.to_string())?;
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(URL_CHECK_CONCURRENCY));
    let mut handles = Vec::with_capacity(urls.len());
    for raw in urls {
        let client = client.clone();
        let sem = sem.clone();
        handles.push(tauri::async_runtime::spawn(async move {
            let _permit = sem.acquire_owned().await;
            check_one_url(&client, raw).await
        }));
    }
    let mut out = Vec::with_capacity(handles.len());
    for h in handles {
        out.push(h.await.map_err(|e| e.to_string())?);
    }
    Ok(out)
}

#[tauri::command]
async fn select_db_open_path(app: AppHandle) -> FileSaveResult {
    use tauri_plugin_dialog::DialogExt;
    use tokio::sync::oneshot;

    let (tx, rx) = oneshot::channel::<Option<PathBuf>>();

    app.dialog()
        .file()
        .add_filter("SQLite Database", &["db"])
        .pick_file(move |path| {
            let p = path.and_then(|fp| fp.into_path().ok());
            let _ = tx.send(p);
        });

    match rx.await.ok().flatten() {
        Some(path) => FileSaveResult {
            ok: true,
            canceled: false,
            path: Some(path.to_string_lossy().into_owned()),
        },
        None => FileSaveResult {
            ok: false,
            canceled: true,
            path: None,
        },
    }
}

/// Open an import run: one user action that may feed many CSV files through
/// [`import_interactions_csv`] before [`finalize_import_run`] closes it.
///
/// Everything the old per-file tail did — purge, summary rebuild, FTS merge,
/// planner stats — is derived state that only has to be correct once the run is
/// over. A 90-day API import used to pay all of it 90 times.
#[tauri::command]
async fn begin_import_run(db_state: State<'_, SharedDbState>) -> Result<(), String> {
    let db = db_state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut state = lock_for_write(&db)?;
        let conn = state
            .conn
            .as_mut()
            .ok_or("No database open. Set a database path first.")?;
        reset_touched_sessions(conn)?;
        set_meta_flag(conn, META_PENDING_FINALIZE);
        // A run pushes far more than the default 1000-page (~4 MiB) WAL
        // threshold, so SQLite would otherwise checkpoint — fsync plus
        // copy-back — repeatedly *during* the import. finalize restores it.
        let _ = conn.query_row("PRAGMA wal_autocheckpoint = 20000", [], |_| Ok(()));
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Close an import run: do once what used to happen after every file.
///
/// Safe to call when no run is open (the touched table is simply absent), so
/// the renderer can put it in a `finally` without tracking whether the run got
/// far enough to need it.
#[tauri::command]
async fn finalize_import_run(db_state: State<'_, SharedDbState>) -> Result<FinalizeResult, String> {
    let db = db_state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut state = lock_for_write(&db)?;
        let conn = state
            .conn
            .as_mut()
            .ok_or("No database open. Set a database path first.")?;
        finalize_import_run_into(conn)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The finalize step, against an open connection, so tests can drive a whole
/// deferred run without a Tauri `State`.
fn finalize_import_run_into(conn: &mut Connection) -> Result<FinalizeResult, String> {
    let started = Instant::now();
    let mut timings = ImportTimings::default();

    let mut rebuild = Ok(());
    if has_touched_sessions(conn) {
        let t = Instant::now();
        rebuild = rebuild_session_summary_touched(conn);
        timings.summary_ms = t.elapsed().as_millis() as u64;

        // The one exception to "nothing else" below, and it rarely does
        // anything: statistics are taken again only when the conversations
        // have grown fourfold since they were measured. A first 90-day import
        // into a new database is that case, and without it every search until
        // the next launch ran with no statistics at all.
        let t = Instant::now();
        if refresh_planner_stats(conn, NO_MIGRATION_PROGRESS) {
            timings.stats_ms = t.elapsed().as_millis() as u64;
        }

        // Nothing else. No FTS 'optimize': it rewrites the whole index
        // (6.5 s on a full 90-day database) and search measured no faster for
        // it. No `PRAGMA optimize` either: whenever it decides a table's
        // statistics are stale it ANALYZEs that table in full, and on a large
        // database that held "Finishing up…" for 8–15 s and more. See
        // docs/import.md → "No maintenance at the end of a run".
    }
    drop_touched_sessions(conn);

    // Restore the normal checkpoint threshold and fold the run's WAL back into
    // the main database, so a big import doesn't leave a big WAL behind.
    let _ = conn.query_row("PRAGMA wal_autocheckpoint = 1000", [], |_| Ok(()));
    let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
    clear_meta_flag(conn, META_PENDING_FINALIZE);
    rebuild?;

    timings.total_ms = started.elapsed().as_millis() as u64;
    log::info!(
        target: "import",
        "finalize: summary {}ms, statistics {}ms, total {}ms",
        timings.summary_ms, timings.stats_ms, timings.total_ms
    );
    Ok(FinalizeResult { timings })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PurgeResult {
    purged: i64,
    duration_ms: u64,
}

/// Apply the retention setting: delete everything older than `max_age_days`.
///
/// Runs once at launch, right after the database opens, instead of at the end
/// of every import. The renderer folds it into the open (`convDbOpen`), so
/// every read waits for it exactly as it waits for the open. The connection is
/// one lock, so nothing could have read the database while it ran anyway.
/// Moving it out of the import was the point: on a day the cutoff crossed a
/// busy stretch it was most of the import's finishing time (5.5 s for
/// 110,008 rows), and with nothing to delete it is a range seek.
#[tauri::command]
async fn purge_expired_data(
    db_state: State<'_, SharedDbState>,
    max_age_days: i64,
) -> Result<PurgeResult, String> {
    let db = db_state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || purge_beside(&db, max_age_days))
        .await
        .map_err(|e| e.to_string())?
}

/// Which database file a retention purge is running on, if any.
///
/// The purge runs on a connection of its own (`purge_beside`), so the shared
/// one stays free for reads: a search, a chat or a chart at launch no longer
/// queues behind 9–16 s of deletes. Writes are another matter. SQLite allows
/// one writer per file, and the shared connection's 5 s busy timeout is
/// shorter than a purge, so a write meeting it would fail with "database is
/// locked". Every write command therefore takes the lock through
/// [`lock_for_write`], which waits here first.
///
/// Per file: a purge of one database never holds up writes to another.
struct PurgeGate {
    running: Mutex<Vec<String>>,
    done: Condvar,
}

static PURGE_GATE: PurgeGate = PurgeGate {
    running: Mutex::new(Vec::new()),
    done: Condvar::new(),
};

impl PurgeGate {
    fn is_running(&self, path: &str) -> bool {
        self.running
            .lock()
            .map(|r| r.iter().any(|p| p == path))
            .unwrap_or(false)
    }

    /// Block until no purge of `path` is running.
    fn wait_for(&self, path: &str) {
        let Ok(mut running) = self.running.lock() else { return };
        while running.iter().any(|p| p == path) {
            running = match self.done.wait(running) {
                Ok(r) => r,
                Err(_) => return,
            };
        }
    }
}

/// Takes `path` off the gate however the purge ends — an error or a panic
/// included — so a failed purge can never leave its writes waiting for good.
struct PurgeRunning(String);

impl Drop for PurgeRunning {
    fn drop(&mut self) {
        if let Ok(mut running) = PURGE_GATE.running.lock() {
            running.retain(|p| p != &self.0);
        }
        PURGE_GATE.done.notify_all();
    }
}

/// The database lock, for a command that writes: first waiting out a
/// retention purge of the same file — see [`PurgeGate`].
///
/// The gate is read *under* the database lock, and `purge_beside` raises it
/// under that same lock. So a write either finishes before the purge starts,
/// or sees it running and waits; it can never slip in between and meet the
/// purge's write lock instead. It waits with the database lock released, so
/// reads carry on meanwhile.
fn lock_for_write(db: &SharedDbState) -> Result<std::sync::MutexGuard<'_, DbState>, String> {
    loop {
        let state = db.lock().map_err(|e| e.to_string())?;
        let Some(path) = state.path.clone() else { return Ok(state) };
        if !PURGE_GATE.is_running(&path) {
            return Ok(state);
        }
        drop(state);
        PURGE_GATE.wait_for(&path);
    }
}

/// The retention purge, on a connection of its own beside the shared one.
///
/// It used to hold the shared connection, so every read at launch waited for
/// it — 9 s for one day off a full 90-day database, 16 s for a week. WAL lets
/// readers carry on while one connection writes, and they see the rows as
/// they were until the purge commits, then as they are. Only writes wait, in
/// [`lock_for_write`]. See docs/import.md → "The retention purge runs at
/// launch, beside the reads".
fn purge_beside(db: &SharedDbState, max_age_days: i64) -> Result<PurgeResult, String> {
    let path = {
        let state = db.lock().map_err(|e| e.to_string())?;
        let path = state.path.clone().ok_or("No database open.")?;
        let mut running = PURGE_GATE.running.lock().map_err(|e| e.to_string())?;
        if running.contains(&path) {
            return Err("A retention purge is already running.".to_string());
        }
        running.push(path.clone());
        path
    };
    let _running = PurgeRunning(path.clone());
    let conn = Connection::open(&path).map_err(|e| format!("Cannot open DB: {e}"))?;
    let _ = conn.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()));
    let _ = conn.execute_batch("PRAGMA synchronous=NORMAL;");
    apply_perf_pragmas(&conn);
    // Long, because the one thing it can meet is a write that took the lock
    // just before the gate went up, and waiting it out beats failing.
    let _ = conn.busy_timeout(Duration::from_secs(120));
    let result = purge_expired_into(&conn, max_age_days)?;
    drop(conn);
    // The Insights temp tables may hold conversations that are gone now.
    if result.purged > 0 {
        let mut state = db.lock().map_err(|e| e.to_string())?;
        if state.path.as_deref() == Some(path.as_str()) {
            let DbState { conn, insight_scope, .. } = &mut *state;
            if let Some(conn) = conn.as_ref() {
                let _ = conn.execute_batch(INSIGHT_DROP_TEMP);
            }
            insight_scope.clear();
        }
    }
    Ok(result)
}

/// The purge, its scoped summary rebuild and the FTS merge, against an open
/// connection. Bracketed by the same crash marker an import run uses: rows
/// deleted with the summary not yet rebuilt is exactly what `open_db` repairs
/// when it finds `pending_finalize` still set.
///
/// **One transaction.** Its dozen statements each committed on their own, and
/// every commit is a WAL append that the autocheckpoint folds back in now and
/// then — which is how one day's purge measured anywhere from 2 to 19 s.
///
/// **No FTS 'optimize' and no `PRAGMA optimize`**, which were 13 s and 15 s of
/// a 45 s purge on a full 90-day database. The search index merges its
/// tombstones away as later imports write to it, and one day out of ninety
/// does not move the planner statistics. See docs/import.md → "The retention
/// purge runs at launch, beside the reads".
fn purge_expired_into(conn: &Connection, max_age_days: i64) -> Result<PurgeResult, String> {
    let started = Instant::now();
    reset_touched_sessions(conn)?;
    set_meta_flag(conn, META_PENDING_FINALIZE);
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| format!("Cannot start the purge: {e}"))?;
    let purged = purge_old(conn, max_age_days.max(1) as u64);
    let rebuild = if purged > 0 { rebuild_session_summary_touched(conn) } else { Ok(()) };
    let done = match rebuild {
        Ok(()) => conn.execute_batch("COMMIT").map_err(|e| format!("Cannot commit the purge: {e}")),
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    };
    drop_touched_sessions(conn);
    done?;
    clear_meta_flag(conn, META_PENDING_FINALIZE);
    let duration_ms = started.elapsed().as_millis() as u64;
    log::info!(target: "import", "retention purge: {purged} removed in {duration_ms}ms");
    Ok(PurgeResult { purged, duration_ms })
}

#[tauri::command]
async fn import_interactions_csv(
    db_state: State<'_, SharedDbState>,
    file_path: String,
    delimiter: Option<String>,
    defer_finalize: Option<bool>,
) -> Result<ImportResult, String> {
    // Portal exports are pipe-delimited; the Analytics API client sniffs the
    // delimiter off the response header and passes it through.
    let delim = match delimiter.as_deref() {
        None | Some("") => b'|',
        Some(d) => {
            let bytes = d.as_bytes();
            if bytes.len() != 1 {
                return Err(format!("Invalid CSV delimiter: {d:?}"));
            }
            bytes[0]
        }
    };
    // Defaults to false, so any caller that hasn't opted into a run keeps the
    // original self-contained behaviour.
    let finalize = !defer_finalize.unwrap_or(false);
    let db = db_state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut state = lock_for_write(&db)?;
        let conn = state
            .conn
            .as_mut()
            .ok_or("No database open. Set a database path first.")?;
        import_csv_into(conn, &file_path, delim, finalize)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// One entry of a row's `Contexts` JSON array, as the import loop reads it.
///
/// `Cow` rather than `&str` on purpose: borrowed `&str` deserialization fails
/// outright on any JSON string containing an escape (`\"`, `\uXXXX`), which real
/// context values do contain. Unknown fields are ignored, matching the previous
/// `serde_json::Value` path, which simply never looked at them.
#[derive(Deserialize)]
struct CsvContext<'a> {
    #[serde(borrow, default)]
    name: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow, default)]
    value: Option<std::borrow::Cow<'a, str>>,
}

/// One `{key, value}` pair from the `OutputMetadata` column.
///
/// Note the shape: an **array of key/value objects**, not an object. The
/// content export spells the same information as a plain object
/// (`OutputMetaData: {escalationGroup: "…"}`), so the two sides look alike in
/// the UI and are parsed differently underneath.
#[derive(Deserialize)]
struct CsvMetadataPair<'a> {
    #[serde(borrow, default)]
    key: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow, default)]
    value: Option<std::borrow::Cow<'a, str>>,
}

/// The `(name, value)` pairs [`metadata_index`] is built from.
///
/// Values are kept verbatim (only trimmed) rather than lowercased, unlike
/// `entity_index`: a metadata value is a configured constant the user reads
/// back in the filter chips, and `Polles Keuken` should not become
/// `polles keuken` there. Pairs with an empty key are dropped — they would
/// index a row nobody can find.
/// Metadata keys whose value is unique or near-unique per conversation, and so
/// cannot be a filter.
///
/// `conversation_id` is one value per session and `CURRENT_DATETIME` one per
/// message: as chips they are thousands of entries each matching a single thing,
/// which is not a question anyone asks. They were also actively harmful — the
/// options query used to take the first 500 name/value pairs in name order, so
/// these consumed the whole budget and left every key sorting after them
/// (`entryLimit`, `testCase`, `transaction`, `wheelchair`…) showing nothing but
/// "not set". The per-name cap in `tag_option_rows` is the general fix; this is
/// the specific one, and it also keeps the index from carrying a row per message
/// for nothing.
///
/// This is about *filtering* only. The value is still on the message and still
/// shown by the per-message metadata popover — it is a fact about that message,
/// just not a way to select messages.
///
/// Matched case-insensitively, so `conversationId` and `current_datetime` are
/// the same keys.
const META_EXCLUDED_KEYS: [&str; 6] = [
    "conversation_id",
    "conversationid",
    "session_id",
    "current_datetime",
    "currentdatetime",
    "currentdatetimeutc",
];

fn is_excluded_metadata_key(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    META_EXCLUDED_KEYS.contains(&lower.as_str())
}

fn metadata_index_rows(output_metadata: &str) -> Vec<(String, String)> {
    let trimmed = output_metadata.trim();
    // Cheap gate: an empty or absent column is the common case, and the
    // serde error path is far more expensive than this check.
    if trimmed.is_empty() || trimmed == "[]" || trimmed == "null" {
        return Vec::new();
    }
    let Ok(pairs) = serde_json::from_str::<Vec<CsvMetadataPair>>(trimmed) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for p in &pairs {
        let Some(key) = p.key.as_deref() else { continue };
        if is_excluded_metadata_key(key) {
            continue;
        }
        let value = serde_json::Value::String(p.value.as_deref().unwrap_or("").to_string());
        flatten_metadata_entry(key, &value, 0, &mut out);
    }
    out
}

/// How deep a nested metadata value is flattened, and how many leaves one
/// value may contribute. Bounds exist so a large embedded document can't turn
/// one answer into hundreds of index rows.
const META_MAX_DEPTH: usize = 3;
const META_MAX_LEAVES: usize = 24;

/// Restore a JSON document CM stored with its newlines replaced by `_`.
///
/// `_` is CM's line-break marker (see `docs/chat-rendering.md`), so a value
/// authored across several lines arrives as
/// `{__  "label": "…",__  "topicName": "…"__}` — the same object as the
/// compact spelling, but not parseable, and therefore a second index entry for
/// the same thing.
///
/// Only `_` outside a double-quoted span is touched, which is safe by
/// construction: `_` is not valid JSON syntax there, so it can only be the
/// marker. Inside a string it is left alone — `Stoppen_TD_Algemeen` is a real
/// value and must survive intact.
fn unmark_json_breaks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_str = false;
    let mut esc = false;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_str {
            out.push(ch);
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => {
                in_str = true;
                out.push(ch);
            }
            '_' => {
                // Collapse a run to one space, matching what it replaced.
                while chars.peek() == Some(&'_') {
                    chars.next();
                }
                out.push(' ');
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Expand one metadata entry into the `(name, value)` pairs it filters by.
///
/// A JSON-object value becomes one pair per leaf, named `key.subkey`.
/// `abortTransactionAction` holds
/// `{"label":"Aanvraag stoppen","topicName":"Stoppen_Faciliteitenkaart"}`,
/// which as a single value is an unreadable blob nobody would filter on, and
/// which arrives in three spellings — compact, `__`-line-broken, and with the
/// keys in the other order — that would otherwise be three distinct entries
/// for one value. Split, they all converge.
///
/// Anything else, including a JSON *array* (no stable member names), stays a
/// single pair. Kept in step with `flattenMetaEntry` in `search-worker.js` and
/// `_flattenMetaEntry` in `index.html`, which do the same for the content side.
fn flatten_metadata_entry(
    key: &str,
    value: &serde_json::Value,
    depth: usize,
    out: &mut Vec<(String, String)>,
) {
    let name = key.trim();
    if name.is_empty() || out.len() >= META_MAX_LEAVES {
        return;
    }
    // A nested object arrives as text here — the column is an array of
    // {key, value} pairs whose values are strings.
    let parsed;
    let value = if let Some(s) = value.as_str() {
        let t = s.trim();
        if t.starts_with('{') && t.ends_with('}') {
            parsed = serde_json::from_str::<serde_json::Value>(t)
                .or_else(|_| serde_json::from_str::<serde_json::Value>(&unmark_json_breaks(t)))
                .ok();
            match parsed.as_ref() {
                Some(v) if v.is_object() => v,
                _ => value,
            }
        } else {
            value
        }
    } else {
        value
    };

    if depth < META_MAX_DEPTH {
        if let Some(map) = value.as_object() {
            // An object with no keys carries nothing to filter by; keep the
            // key so "not set" still distinguishes it from absent.
            if map.is_empty() {
                out.push((name.to_string(), String::new()));
                return;
            }
            for (sub, v) in map {
                flatten_metadata_entry(&format!("{name}.{sub}"), v, depth + 1, out);
            }
            return;
        }
    }
    let text = match value {
        serde_json::Value::Null => String::new(),
        serde_json::Value::String(s) => s.trim().to_string(),
        other => other.to_string(),
    };
    out.push((name.to_string(), text));
}

/// One entity the recognizer matched in a user turn, as it appears inside the
/// `RecognitionDetails` column's `entityMatches` array.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CsvEntityMatch<'a> {
    #[serde(borrow, default)]
    name: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow, default)]
    display_name: Option<std::borrow::Cow<'a, str>>,
    #[serde(default)]
    entity_id: Option<i64>,
    #[serde(rename = "match", borrow, default)]
    matched: Option<std::borrow::Cow<'a, str>>,
}

/// Only the part of `RecognitionDetails` [`entity_index`] is built from.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CsvRecognitionDetails<'a> {
    #[serde(borrow, default)]
    entity_matches: Vec<CsvEntityMatch<'a>>,
}

/// The name an entity is searched by, and the text that matched it.
///
/// Lowercased on the way in so the search side never has to. Empty names are
/// dropped — they would index a row nobody can find.
fn entity_index_rows(recognition_details: &str) -> Vec<(Option<i64>, String, String)> {
    // Cheap gate: most interactions carry recognition details with no entity
    // matches at all, and parsing those is pure cost.
    if !recognition_details.contains("entityMatches") {
        return Vec::new();
    }
    let Ok(details) = serde_json::from_str::<CsvRecognitionDetails>(recognition_details) else {
        return Vec::new();
    };
    details
        .entity_matches
        .iter()
        .filter_map(|m| {
            let name = m
                .display_name
                .as_deref()
                .filter(|s| !s.is_empty())
                .or(m.name.as_deref())
                .unwrap_or("")
                .trim()
                .to_lowercase();
            if name.is_empty() {
                return None;
            }
            let matched = m.matched.as_deref().unwrap_or("").trim().to_lowercase();
            Some((m.entity_id, name, matched))
        })
        .collect()
}

/// The `(kind, value)` facts one interaction contributes to [`answer_index`].
///
/// The single source of truth for what that table holds: the import path and
/// the backfill both call this, so a database migrated today indexes exactly
/// what a fresh import would — the property
/// `the_answer_backfill_matches_what_an_import_would_have_indexed` asserts.
///
/// It reproduces, deliberately and exactly, what the two `json_each` aggregates
/// in `conversation_insights_timed` used to compute inline:
///
/// - `article_ids` is `["qa-1234","dn-6391-4"]`. Only `qa-` and `dn-` entries
///   are kept, and the prefix is what separates the two charts — an Article and
///   a Dialog node answer different questions and would put two kinds of thing
///   on one axis.
/// - `dialog_paths` is `{"<status>": "<dialog>:<node>/<node>/…"}`. The path
///   yields the Dialog (the run before the first colon), the key yields the exit
///   status. The status is taken from **every** member, the Dialog only from
///   string-valued ones — matching the old `k.kind = 1 OR je.type = 'text'`.
///
/// Duplicates within one turn are left to the table's primary key rather than
/// deduplicated here: `INSERT OR IGNORE` already collapses them, and the counts
/// were `COUNT(DISTINCT …)` on both sides before.
fn answer_index_rows(article_ids: &str, dialog_paths: &str) -> Vec<(i64, String)> {
    let mut out = Vec::new();

    // Cheap gate before parsing, matching the old `LIKE '[%'` / `LIKE '{%'`
    // guards: a cell that is empty, `null` or not the expected container is by
    // far the common case on some exports and parsing it is pure cost.
    if article_ids.trim_start().starts_with('[') {
        if let Ok(ids) = serde_json::from_str::<Vec<serde_json::Value>>(article_ids) {
            for id in &ids {
                let Some(s) = id.as_str() else { continue };
                if s.starts_with("qa-") {
                    out.push((ANSWER_KIND_ARTICLE, s.to_string()));
                } else if s.starts_with("dn-") {
                    out.push((ANSWER_KIND_DIALOG_NODE, s.to_string()));
                }
            }
        }
    }

    if dialog_paths.trim_start().starts_with('{') {
        if let Ok(paths) =
            serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(dialog_paths)
        {
            for (status, path) in &paths {
                if !status.is_empty() {
                    out.push((ANSWER_KIND_DIALOG_STATUS, status.clone()));
                }
                let Some(p) = path.as_str() else { continue };
                let dialog = match p.find(':') {
                    Some(i) => &p[..i],
                    None => p,
                };
                if !dialog.is_empty() {
                    out.push((ANSWER_KIND_DIALOG, dialog.to_string()));
                }
            }
        }
    }

    out
}

/// Rebuild [`answer_index`] from the interactions already in the database.
///
/// A Rust pass rather than one SQL statement, for the reason
/// [`backfill_metadata_index`] is: routing the migration through the same
/// [`answer_index_rows`] the import path uses is stronger than asserting that
/// two implementations agree, because there is only one. It streams inside a
/// single transaction, and a failure leaves the flag unset so the next open
/// retries.
fn backfill_answer_index(conn: &Connection, rebuild: bool) -> Result<i64, rusqlite::Error> {
    let mut rows = 0i64;
    conn.execute_batch("BEGIN")?;
    let result = (|| -> Result<(), rusqlite::Error> {
        if rebuild {
            conn.execute("DELETE FROM answer_index", [])?;
        }
        let mut read = conn.prepare(
            "SELECT log_id, session_uuid, COALESCE(article_ids, ''), COALESCE(dialog_paths, '') \
             FROM interactions \
             WHERE article_ids LIKE '[%' OR dialog_paths LIKE '{%'",
        )?;
        let mut write = conn.prepare(
            "INSERT OR IGNORE INTO answer_index(log_id, session_uuid, kind, value) \
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        let mut cursor = read.query([])?;
        while let Some(row) = cursor.next()? {
            let log_id: i64 = row.get(0)?;
            let session: String = row.get(1)?;
            if session.is_empty() {
                continue;
            }
            let article_ids: String = row.get(2)?;
            let dialog_paths: String = row.get(3)?;
            for (kind, value) in answer_index_rows(&article_ids, &dialog_paths) {
                rows += write.execute(params![log_id, session, kind, value])? as i64;
            }
        }
        Ok(())
    })();
    match result {
        Ok(()) => {
            conn.execute_batch("COMMIT")?;
            Ok(rows)
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

/// Resolve one context blob to its `context_blobs.id`, inserting it if new.
///
/// `cache` is a per-batch memo of what has already been resolved. Without it
/// this is a b-tree probe per imported row; with it, roughly one per *distinct*
/// context, because a session's turns repeat the same blob and arrive together.
/// It is scoped to the batch rather than the connection on purpose — an import
/// run holds no bound on how many distinct contexts it will see, and a cache
/// that lives as long as the run is a leak with a customer-shaped size.
///
/// Returns `None` for the empty spellings, which are left unreferenced; see
/// [`contexts_worth_interning`].
fn intern_contexts(
    conn: &Connection,
    cache: &mut HashMap<String, i64>,
    json: &str,
) -> Option<i64> {
    if !contexts_worth_interning(json) {
        return None;
    }
    if let Some(id) = cache.get(json) {
        return Some(*id);
    }
    let hash = context_blob_hash(json);
    // Matched on hash *and* json: the hash only narrows, the text decides. A
    // collision therefore costs an extra row, never a wrong context.
    let existing: Option<i64> = conn
        .query_row(
            "SELECT id FROM context_blobs WHERE hash = ?1 AND json = ?2",
            params![hash, json],
            |r| r.get(0),
        )
        .ok();
    let id = match existing {
        Some(id) => id,
        None => {
            conn.execute(
                "INSERT INTO context_blobs (hash, json) VALUES (?1, ?2)",
                params![hash, json],
            )
            .ok()?;
            let id = conn.last_insert_rowid();
            let _ = conn.execute(&format!("{CONTEXT_PAIRS_INSERT} AND b.id = ?1"), params![id]);
            id
        }
    };
    cache.insert(json.to_string(), id);
    Some(id)
}

/// Move the contexts already in the database into `context_blobs`.
///
/// A Rust pass rather than one SQL statement, for the reason
/// [`backfill_metadata_index`] is: it shares [`intern_contexts`] with the import
/// path, so a migrated database and a freshly imported one cannot disagree about
/// what a context reference means.
///
/// **It nulls `interactions.contexts` as it goes**, which is the half that
/// actually reclaims anything — writing the reference alone would make the file
/// larger, not smaller. `CONTEXTS_EXPR` reads both shapes, so a run interrupted
/// half way leaves a database that still works and finishes on the next open.
///
/// Returns how many rows were interned, so the caller knows whether a VACUUM is
/// worth its own cost.
fn intern_existing_contexts(
    conn: &Connection,
    report: MigrationReporter,
) -> Result<i64, rusqlite::Error> {
    let mut moved = 0i64;
    let mut cache: HashMap<String, i64> = HashMap::new();
    // Batched rather than one transaction over the whole table: on the
    // reference database this rewrites ~150k rows and 173 MB, and a single
    // transaction that size holds the entire change in the WAL before any of it
    // lands. Reading the ids first also keeps the read cursor off the table
    // being updated.
    const BATCH: usize = 20_000;
    loop {
        let pending: Vec<(i64, String)> = {
            let mut stmt = conn.prepare(
                "SELECT log_id, contexts FROM interactions \
                 WHERE contexts_id IS NULL AND contexts IS NOT NULL \
                   AND contexts NOT IN ('', '[]', 'null') \
                 LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![BATCH as i64], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        if pending.is_empty() {
            break;
        }
        conn.execute_batch("BEGIN")?;
        let result = (|| -> Result<(), rusqlite::Error> {
            let mut upd = conn.prepare(
                "UPDATE interactions SET contexts_id = ?2, contexts = NULL WHERE log_id = ?1",
            )?;
            for (log_id, json) in &pending {
                match intern_contexts(conn, &mut cache, json) {
                    Some(id) => {
                        upd.execute(params![log_id, id])?;
                        moved += 1;
                    }
                    // Not worth interning after all — clear it anyway, or the
                    // next pass selects the same row forever.
                    None => {
                        conn.execute(
                            "UPDATE interactions SET contexts = NULL WHERE log_id = ?1",
                            params![log_id],
                        )?;
                    }
                }
            }
            Ok(())
        })();
        match result {
            Ok(()) => conn.execute_batch("COMMIT")?,
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(e);
            }
        }
        // Per batch, not per row: this is the only thing on screen moving, and
        // 20,000 events to say the same sentence would cost more than the work.
        report(MigrationPhase::Contexts(moved));
        // The cache is per-run here rather than per-batch: the migration reads
        // the whole table once and the distinct-context count is bounded by
        // what is already stored (15,404 on the reference database), so it is a
        // known small number rather than an open-ended one.
        if pending.len() < BATCH {
            break;
        }
    }
    Ok(moved)
}

/// The whole import, against an open connection.
///
/// Split out of the command so tests can drive a real CSV into a real database
/// without a Tauri `State`.
///
/// `finalize` false means this file is one of several in a run: the touched-session
/// set accumulates instead of resetting, and the tail (summary rebuild, FTS
/// merge, planner stats) is left to [`finalize_import_run_into`]. The result is
/// identical either way — the tail only recomputes derived state.
fn import_csv_into(
    conn: &mut Connection,
    file_path: &str,
    delim: u8,
    finalize: bool,
) -> Result<ImportResult, String> {
    let started = Instant::now();
    let mut timings = ImportTimings::default();
    let file = fs::File::open(file_path).map_err(|e| format!("Cannot open CSV: {e}"))?;
    let buf = std::io::BufReader::with_capacity(4 * 1024 * 1024, file);

    let mut rdr = csv::ReaderBuilder::new()
        .delimiter(delim)
        .quoting(true)
        .double_quote(true)
        .flexible(true)
        .from_reader(buf);

    // Build column index map from header
    let headers = rdr.headers().map_err(|e| format!("Header error: {e}"))?.clone();
    let col = |name: &str| -> Option<usize> {
        headers.iter().position(|h| h.eq_ignore_ascii_case(name))
    };

    let c_log_id          = col("LogId");
    let c_uuid            = col("InteractionUuid");
    let c_session         = col("SessionUuid");
    let c_ts_start        = col("TimestampStart");
    let c_ts_end          = col("TimestampEnd");
    let c_culture         = col("Culture");
    let c_main_type       = col("MainInteractionType");
    let c_all_types       = col("AllInteractionTypes");
    let c_value           = col("InteractionValue");
    let c_output          = col("OutputText");
    let c_article_ids     = col("ArticleIds");
    let c_dialog_paths    = col("DialogPaths");
    let c_tdialog_status  = col("TDialogStatus");
    let c_recog_type      = col("RecognitionType");
    let c_recog_quality   = col("RecognitionQuality");
    let c_recog_details   = col("RecognitionDetails");
    let c_genai           = col("GenerativeAISources");
    let c_articles        = col("Articles");
    let c_faqs            = col("FaqsFound");
    let c_contexts        = col("Contexts");
    let c_pages           = col("Pages");
    let c_link_click      = col("LinkclickInfo");
    let c_feedback        = col("FeedbackInfo");
    let c_output_meta     = col("OutputMetadata");

    let now_secs = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    // Sessions this import (and any purge it triggers) touches, so the summary
    // rebuild at the end costs the size of the import instead of the size of
    // the whole database. Inside a run the set accumulates across files; a
    // standalone import owns it and starts clean.
    if finalize {
        reset_touched_sessions(conn)?;
    } else {
        ensure_touched_sessions(conn)?;
    }

    // Whether any pre-existing row still has an empty recognition_details, i.e.
    // whether the per-duplicate backfill in the loop below can do anything at
    // all. Checked once here rather than per row: on a mature database the
    // answer is almost always no, and every duplicate row was paying an indexed
    // UPDATE to rediscover that.
    //
    // Sound because the check reads pre-import state. A row that already
    // existed with an empty value makes this true; a row inserted by *this*
    // import carries its recognition_details in the INSERT and never needs
    // backfilling. So a false result can never skip a needed update.
    let needs_recog_backfill = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM interactions \
             WHERE recognition_details IS NULL OR recognition_details = '')",
            [],
            |r| r.get::<_, i64>(0),
        )
        .map(|n| n != 0)
        .unwrap_or(true);

    let mut inserted: i64 = 0;
    let mut skipped: i64 = 0;
    let mut errors: Vec<String> = Vec::new();
    let mut batch: Vec<csv::StringRecord> = Vec::with_capacity(IMPORT_BATCH_ROWS);
    // Sessions already written to the touched table. A session spans many rows,
    // so without this the loop runs one b-tree insert per *row* to record a fact
    // it recorded on the session's first row.
    let mut touched_seen: std::collections::HashSet<String> = std::collections::HashSet::new();

    let flush_batch = |conn: &mut Connection, batch: &[csv::StringRecord], now_secs: i64,
        c_log_id: Option<usize>, c_uuid: Option<usize>, c_session: Option<usize>,
        c_ts_start: Option<usize>, c_ts_end: Option<usize>, c_culture: Option<usize>,
        c_main_type: Option<usize>, c_all_types: Option<usize>, c_value: Option<usize>,
        c_output: Option<usize>, c_article_ids: Option<usize>, c_dialog_paths: Option<usize>,
        c_tdialog_status: Option<usize>, c_recog_type: Option<usize>, c_recog_quality: Option<usize>,
        c_recog_details: Option<usize>,
        c_genai: Option<usize>, c_articles: Option<usize>, c_faqs: Option<usize>,
        c_contexts: Option<usize>, c_pages: Option<usize>, c_link_click: Option<usize>,
        c_feedback: Option<usize>, c_output_meta: Option<usize>,
        needs_recog_backfill: bool,
        touched_seen: &mut std::collections::HashSet<String>,
        inserted: &mut i64, skipped: &mut i64, errors: &mut Vec<String>|
    {
        let tx = match conn.transaction() {
            Ok(t) => t,
            Err(e) => { errors.push(format!("Transaction error: {e}")); return; }
        };
        // Prepare each statement once per batch (cached on the connection
        // across batches) instead of re-parsing the SQL for every row.
        let mut ins_stmt = match tx.prepare_cached(
            r#"INSERT OR IGNORE INTO interactions (
                log_id, interaction_uuid, session_uuid,
                timestamp_start, timestamp_end, culture,
                main_interaction_type, all_interaction_types,
                interaction_value, output_text,
                article_ids, dialog_paths, tdialog_status,
                recognition_type, recognition_quality,
                generative_ai_sources, articles, faqs_found,
                contexts, contexts_id, pages, link_click_info, feedback_info,
                output_metadata, recognition_details, imported_at
            ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26)"#,
        ) {
            Ok(s) => s,
            Err(e) => { errors.push(format!("Prepare error: {e}")); return; }
        };
        let mut fts_stmt = match tx.prepare_cached(
            "INSERT INTO interactions_fts(rowid, interaction_value, output_text, article_ids, dialog_paths) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
        ) {
            Ok(s) => s,
            Err(e) => { errors.push(format!("Prepare error: {e}")); return; }
        };
        let mut ctx_stmt = match tx.prepare_cached(
            "INSERT OR IGNORE INTO context_index(name, value, session_uuid) VALUES (?1, ?2, ?3)",
        ) {
            Ok(s) => s,
            Err(e) => { errors.push(format!("Prepare error: {e}")); return; }
        };
        let mut meta_stmt = match tx.prepare_cached(
            "INSERT OR IGNORE INTO metadata_index(name, value, session_uuid) VALUES (?1, ?2, ?3)",
        ) {
            Ok(s) => s,
            Err(e) => { errors.push(format!("Prepare error: {e}")); return; }
        };
        let mut ent_stmt = match tx.prepare_cached(
            "INSERT OR IGNORE INTO entity_index(log_id, session_uuid, entity_id, name, matched) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
        ) {
            Ok(s) => s,
            Err(e) => { errors.push(format!("Prepare error: {e}")); return; }
        };
        let mut ans_stmt = match tx.prepare_cached(
            "INSERT OR IGNORE INTO answer_index(log_id, session_uuid, kind, value) \
             VALUES (?1, ?2, ?3, ?4)",
        ) {
            Ok(s) => s,
            Err(e) => { errors.push(format!("Prepare error: {e}")); return; }
        };
        let mut backfill_stmt = match tx.prepare_cached(
            "UPDATE interactions SET recognition_details = ?1 WHERE log_id = ?2 AND (recognition_details IS NULL OR recognition_details = '')",
        ) {
            Ok(s) => s,
            Err(e) => { errors.push(format!("Prepare error: {e}")); return; }
        };
        let touched_sql =
            format!("INSERT OR IGNORE INTO {TOUCHED_TABLE}(session_uuid) VALUES (?1)");
        let mut touched_stmt = match tx.prepare_cached(&touched_sql) {
            Ok(s) => s,
            Err(e) => { errors.push(format!("Prepare error: {e}")); return; }
        };
        // Reused across every row in the batch, so the two timestamp
        // normalizations per row cost no allocation after the first.
        let mut ts_start = String::with_capacity(32);
        let mut ts_end = String::with_capacity(32);
        // Context blob -> id, for the length of this batch. See
        // `intern_contexts` for why it is not held for the whole run.
        let mut ctx_blob_cache: HashMap<String, i64> = HashMap::new();
        for record in batch {
            let get_r = |idx: Option<usize>| -> &str {
                idx.and_then(|i| record.get(i)).unwrap_or("")
            };
            let log_id_str = get_r(c_log_id);
            let log_id: i64 = match log_id_str.parse() {
                Ok(v) => v,
                Err(_) => { *skipped += 1; continue; }
            };
            parse_ts_into(get_r(c_ts_start), &mut ts_start);
            parse_ts_into(get_r(c_ts_end), &mut ts_end);
            let quality: f64 = get_r(c_recog_quality).parse().unwrap_or(0.0);
            // The session context goes into `context_blobs` and the row keeps
            // only a reference — see that table for why. `intern_contexts`
            // memoizes within the batch, which is what keeps this to roughly
            // one lookup per *distinct* context rather than one per row: a
            // session's turns almost always repeat the same blob, and they
            // arrive together.
            let contexts_id =
                intern_contexts(&tx, &mut ctx_blob_cache, get_r(c_contexts));
            let result = ins_stmt.execute(
                params![
                    log_id,
                    get_r(c_uuid),
                    get_r(c_session),
                    ts_start.as_str(),
                    ts_end.as_str(),
                    get_r(c_culture),
                    get_r(c_main_type),
                    get_r(c_all_types),
                    get_r(c_value),
                    get_r(c_output),
                    get_r(c_article_ids),
                    get_r(c_dialog_paths),
                    get_r(c_tdialog_status),
                    get_r(c_recog_type),
                    quality,
                    get_r(c_genai),
                    get_r(c_articles),
                    get_r(c_faqs),
                    // The column itself stays NULL from here on; the reference
                    // beside it is where the context lives.
                    None::<String>,
                    contexts_id,
                    get_r(c_pages),
                    get_r(c_link_click),
                    get_r(c_feedback),
                    get_r(c_output_meta),
                    get_r(c_recog_details),
                    now_secs,
                ],
            );
            match result {
                Ok(1) => {
                    // Also index in FTS5. A refusal leaves a hole the next
                    // open's cheap end-to-end check cannot see, so it asks
                    // for the full count instead.
                    if fts_stmt
                        .execute(params![
                            log_id,
                            get_r(c_value),
                            get_r(c_output),
                            get_r(c_article_ids),
                            get_r(c_dialog_paths),
                        ])
                        .is_err()
                    {
                        set_meta_flag(&tx, META_VERIFY_ON_OPEN);
                    }
                    // This session's summary is now stale — mark it for recompute.
                    // Duplicates are deliberately not marked: an ignored row
                    // changes nothing the summary is derived from.
                    let session_id = get_r(c_session);
                    if !session_id.is_empty() && !touched_seen.contains(session_id) {
                        touched_seen.insert(session_id.to_string());
                        let _ = touched_stmt.execute(params![session_id]);
                    }
                    // Index context (name, value) pairs for fast context-filter
                    // lookups. Deserializing into a typed Vec rather than a
                    // serde_json::Value skips building a Map<String, Value> per
                    // context item; anything that doesn't fit the shape fails to
                    // parse and is skipped, exactly as the Value path did.
                    let ctx_str = get_r(c_contexts);
                    if !ctx_str.is_empty() && ctx_str != "[]" && ctx_str != "null" {
                        if let Ok(items) = serde_json::from_str::<Vec<CsvContext>>(ctx_str) {
                            for item in &items {
                                let name = item.name.as_deref().unwrap_or("");
                                let value = item.value.as_deref().unwrap_or("");
                                if !name.is_empty() {
                                    let _ = ctx_stmt.execute(params![name, value, session_id]);
                                }
                            }
                        }
                    }
                    // Index the answer's own metadata pairs, the bot-side
                    // counterpart of the contexts above — same reason, same
                    // shape of lookup.
                    for (name, value) in metadata_index_rows(get_r(c_output_meta)) {
                        let _ = meta_stmt.execute(params![name, value, session_id]);
                    }
                    // Index the entities this turn triggered, so an entity
                    // search never has to parse recognition_details at query
                    // time. Only on a genuine insert: a duplicate row's
                    // entities are already indexed.
                    for (entity_id, name, matched) in entity_index_rows(get_r(c_recog_details)) {
                        let _ = ent_stmt.execute(params![
                            log_id,
                            session_id,
                            entity_id,
                            name.as_str(),
                            matched.as_str()
                        ]);
                    }
                    // Index what this turn's answer came from, so the Insights
                    // Article/Dialog charts never have to parse these two JSON
                    // columns at query time — see `answer_index`.
                    for (kind, value) in
                        answer_index_rows(get_r(c_article_ids), get_r(c_dialog_paths))
                    {
                        let _ = ans_stmt.execute(params![
                            log_id,
                            session_id,
                            kind,
                            value.as_str()
                        ]);
                    }
                    *inserted += 1;
                }
                Ok(_) => {
                    // Row already exists — backfill recognition_details if it was NULL.
                    // Skipped entirely when no row in the database has an empty
                    // one, which is the common case and used to cost an indexed
                    // UPDATE per duplicate row on every re-import.
                    if needs_recog_backfill {
                        let rd = get_r(c_recog_details);
                        if !rd.is_empty() {
                            let _ = backfill_stmt.execute(params![rd, log_id]);
                        }
                    }
                    *skipped += 1
                }
                Err(e) => errors.push(format!("Row {log_id}: {e}")),
            }
        }
        // Cached statements borrow the transaction; drop them before commit.
        drop(ins_stmt);
        drop(fts_stmt);
        drop(ctx_stmt);
        drop(meta_stmt);
        drop(ent_stmt);
        drop(ans_stmt);
        drop(backfill_stmt);
        drop(touched_stmt);
        let _ = tx.commit();
    };

    for result in rdr.records() {
        match result {
            Ok(record) => {
                batch.push(record);
                if batch.len() >= IMPORT_BATCH_ROWS {
                    flush_batch(conn, &batch, now_secs,
                        c_log_id, c_uuid, c_session, c_ts_start, c_ts_end, c_culture,
                        c_main_type, c_all_types, c_value, c_output, c_article_ids,
                        c_dialog_paths, c_tdialog_status, c_recog_type, c_recog_quality,
                        c_recog_details,
                        c_genai, c_articles, c_faqs, c_contexts, c_pages, c_link_click,
                        c_feedback, c_output_meta,
                        needs_recog_backfill, &mut touched_seen,
                        &mut inserted, &mut skipped, &mut errors);
                    batch.clear();
                }
            }
            Err(e) => {
                errors.push(format!("CSV parse error: {e}"));
            }
        }
    }
    // Flush remaining
    if !batch.is_empty() {
        flush_batch(conn, &batch, now_secs,
            c_log_id, c_uuid, c_session, c_ts_start, c_ts_end, c_culture,
            c_main_type, c_all_types, c_value, c_output, c_article_ids,
            c_dialog_paths, c_tdialog_status, c_recog_type, c_recog_quality,
            c_recog_details,
            c_genai, c_articles, c_faqs, c_contexts, c_pages, c_link_click,
            c_feedback, c_output_meta,
            needs_recog_backfill, &mut touched_seen,
                        &mut inserted, &mut skipped, &mut errors);
    }

    timings.rows_ms = started.elapsed().as_millis() as u64;

    // Deferred: the run's finalize step owns the tail. Everything it does is
    // derived state, so leaving it until the run ends changes nothing but when
    // the work happens.
    if !finalize {
        timings.total_ms = timings.rows_ms;
        log::info!(
            target: "import",
            "{file_path}: {inserted} new, {skipped} duplicate, rows {}ms (finalize deferred)",
            timings.rows_ms
        );
        return Ok(ImportResult { inserted, skipped, errors, timings });
    }

    // No orphan sweep is needed: adding rows can never orphan a context row.
    let mut rebuild = Ok(());
    if inserted > 0 {
        let t = Instant::now();
        rebuild = rebuild_session_summary_touched(conn);
        timings.summary_ms = t.elapsed().as_millis() as u64;

        // No optimize of either kind, for the reasons
        // `finalize_import_run_into` gives.
    }
    drop_touched_sessions(conn);
    rebuild?;

    timings.total_ms = started.elapsed().as_millis() as u64;
    log::info!(
        target: "import",
        "{file_path}: {inserted} new, {skipped} duplicate — rows {}ms, summary {}ms, total {}ms",
        timings.rows_ms, timings.summary_ms, timings.total_ms
    );
    Ok(ImportResult { inserted, skipped, errors, timings })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DateRange {
    min: String,
    max: String,
}

#[tauri::command]
async fn get_date_range(db_state: State<'_, SharedDbState>) -> Result<DateRange, String> {
    let db = db_state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = db.lock().map_err(|e| e.to_string())?;
        let conn = state.conn.as_ref().ok_or("No database open.")?;
        let result: (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT MIN(DATE(timestamp_start)), MAX(DATE(timestamp_start)) FROM interactions",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|e| e.to_string())?;
        Ok(DateRange {
            min: result.0.unwrap_or_default(),
            max: result.1.unwrap_or_default(),
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

// `Serialize` is here for one reason: the Insights scope cache fingerprints
// the search by serialising these args, so a second read of the same search can
// reuse the result set it already resolved. See `InsightScopeCache`.
#[derive(Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct GetSessionsArgs {
    page: Option<i64>,
    date_from: Option<String>,
    date_to: Option<String>,
    filter: Option<String>, // "all" | "genai" | "neg_feedback" | "pos_feedback" | "any_feedback" | "low_recog" | "zero_recog"
    /// The search expression — see [`parse_search_expr`]. A bare sentence is a
    /// one-leaf expression and means exactly what it always did.
    query: Option<String>,
    query_regex: Option<bool>,                   // treat every text leaf as a regex
    query_scope: Option<String>,                 // "both" | "user" | "bot" | "none"
    query_entities: Option<bool>, // also (or only, with scope "none") search triggered entities
    low_recog_threshold: Option<i64>, // threshold for "low recognition" filter (default 60, range 1–99)
    context_filters: Option<Vec<ContextFilter>>, // [{name, value}] filter by context values
    metadata_filters: Option<Vec<ContextFilter>>, // same shape, against OutputMetadata pairs
}

/// The quoted strings inside a flat JSON array or object, without parsing it.
///
/// `article_ids` is `["qa-1234","dn-6391-4"]` and `dialog_paths` is
/// `{"EndedOrInProgress" : "6391:2/15/4"}`; neither ever contains an escaped
/// quote, so splitting on `"` and taking every second run yields the values
/// (and, for an object, the keys — which never look like an id and fall out of
/// the comparisons below on their own).
fn json_quoted_items(s: &str) -> impl Iterator<Item = &str> {
    s.split('"').skip(1).step_by(2)
}

/// `s` without a leading `prefix`, ignoring ASCII case.
///
/// `get` rather than a slice: a prefix length that lands mid-character would
/// panic, and the ids this reads are typed by hand.
fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &s[prefix.len()..])
}

/// What an id leaf is looking for.
///
/// Matching is exact rather than the substring `LIKE` it replaced: `qa-123`
/// used to also match `qa-1234`, and `dn-6391-4` also matched `dn-6391-42`.
#[derive(Clone, Debug, PartialEq)]
enum IdTarget {
    /// A single Article, as it appears in `article_ids`: `qa-<id>`.
    Article(i64),
    /// Every interaction that touched a Dialog, whether it answered from one of
    /// its nodes (`article_ids`) or merely walked through it (`dialog_paths`).
    Dialog(i64),
    /// One node of one Dialog — answered from it, or passed through it.
    Node(i64, i64),
}

impl IdTarget {
    /// Read one id token. The prefix names the kind and a `-` separates a
    /// Dialog from one of its nodes, which is what lets Dialog and Node be one
    /// leaf.
    ///
    /// The prefix is *mandatory*. There used to be a bare spelling whose
    /// meaning came from the "Search by:" pills, which is how `1418` could mean
    /// an Article; in one field holding text and ids at once a bare number can
    /// only be text, and the suggestion list offers `qa-1418` for it.
    fn parse(token: &str) -> Option<IdTarget> {
        let token = token.trim();
        if let Some(rest) = strip_prefix_ci(token, "qa-") {
            // An Article has no nodes, so a second `-` here is a typo rather
            // than a node search.
            return Some(IdTarget::Article(rest.trim().parse().ok()?));
        }
        // `dn-` prefixes Dialogs and Transactional Dialogs alike, and both are
        // searched the same way.
        let rest = strip_prefix_ci(token, "dn-")?.trim();
        if let Some((left, right)) = rest.split_once('-') {
            return Some(IdTarget::Node(
                left.trim().parse().ok()?,
                right.trim().parse().ok()?,
            ));
        }
        Some(IdTarget::Dialog(rest.parse().ok()?))
    }

    /// FTS5 MATCH expression that narrows the scan to plausible rows. It is a
    /// filter, not the answer — [`IdTarget::matches`] decides. Tokenization
    /// splits `qa-1234` into `qa` + `1234`, so this is deliberately loose.
    fn fts_match(&self) -> String {
        match self {
            IdTarget::Article(id) => format!("article_ids : \"qa-{id}\""),
            IdTarget::Dialog(d) | IdTarget::Node(d, _) => {
                format!("{{article_ids dialog_paths}} : {d}")
            }
        }
    }

    fn matches(&self, article_ids: &str, dialog_paths: &str) -> bool {
        match *self {
            IdTarget::Article(id) => {
                let needle = format!("qa-{id}");
                json_quoted_items(article_ids).any(|item| item == needle)
            }
            IdTarget::Dialog(d) => {
                let prefix = format!("dn-{d}-");
                json_quoted_items(article_ids).any(|item| item.starts_with(&prefix))
                    || json_quoted_items(dialog_paths)
                        .any(|item| Self::path_dialog(item) == Some(d))
            }
            IdTarget::Node(d, n) => {
                let needle = format!("dn-{d}-{n}");
                json_quoted_items(article_ids).any(|item| item == needle)
                    || json_quoted_items(dialog_paths).any(|item| Self::path_has_node(item, d, n))
            }
        }
    }

    /// The dialog id of a `dialog_paths` value like `6391:2/15/4`.
    fn path_dialog(path: &str) -> Option<i64> {
        path.split_once(':')?.0.trim().parse().ok()
    }

    /// Whether a `dialog_paths` value walked through node `n` of dialog `d`.
    /// Checked together so a second path in the same cell cannot contribute the
    /// dialog while another contributes the node.
    fn path_has_node(path: &str, d: i64, n: i64) -> bool {
        let Some((head, nodes)) = path.split_once(':') else {
            return false;
        };
        if head.trim().parse::<i64>() != Ok(d) {
            return false;
        }
        nodes.split('/').any(|seg| seg.trim().parse::<i64>() == Ok(n))
    }
}

/// The search bar's expression: what a conversation has to satisfy.
///
/// One field holds text, entities, Articles, Dialogs and Dialog nodes at once,
/// and the operators between them are what lets "conversations that walked
/// through the parking Dialog *and* said something angry" be one search rather
/// than two you intersect in your head. Before this there were two mutually
/// exclusive halves — an id search, or a text-and-entity search — and no way
/// to cross between them at all.
///
/// `And` and `Or` are n-ary rather than binary because a run of one operator is
/// one question ("any of these five Articles"), and folding it into one node is
/// what keeps the generated SQL one `UNION ALL` instead of four nested ones.
#[derive(Clone, Debug, PartialEq)]
enum SearchExpr {
    And(Vec<SearchExpr>),
    Or(Vec<SearchExpr>),
    Not(Box<SearchExpr>),
    /// One Article, Dialog or node.
    Id(IdTarget),
    /// One entity, by its exact (lower-cased) name — the `entity_index` column.
    Entity(String),
    /// A run of free text, in the term grammar the bar has always used:
    /// space-separated AND terms, `|` OR groups, `"quoted phrases"`.
    Text(String),
    /// A context or metadata tag the conversation carried: `ctx:"name"="value"`
    /// or `meta:"name"="value"`, with `="*"` (or no value) for "set at all".
    Tag(TagLeaf),
}

/// A tag leaf. The table is chosen from `kind`, never taken from the wire.
#[derive(Clone, Debug, PartialEq)]
struct TagLeaf {
    metadata: bool,
    name: String,
    /// Any of these values; empty is "the key is set, to anything".
    values: Vec<String>,
}

impl TagLeaf {
    /// Whether one message's `output_metadata` carries this tag, read exactly
    /// as the index reads it — the same flattening, the same excluded keys —
    /// and compared as the tag leaf compares: the value ASCII case-folded, and
    /// no values meaning "set at all".
    fn carried_by(&self, output_metadata: &str) -> bool {
        metadata_index_rows(output_metadata).iter().any(|(name, value)| {
            *name == self.name
                && (self.values.is_empty()
                    || self.values.iter().any(|v| v.eq_ignore_ascii_case(value)))
        })
    }

    /// `"name"="value"`, `"name"="a","b"` (any of them), `name=value`,
    /// `"name"` or `"name"="*"` — the part after `ctx:` / `meta:`. `None` when
    /// there is no name.
    ///
    /// Several values are a comma-separated list inside the one token, not an
    /// OR group of tags: under `.*` a bracket belongs to the pattern, and a
    /// tag picked to three values must still mean exactly that.
    fn parse(rest: &str, metadata: bool) -> Option<Self> {
        let chars: Vec<char> = rest.chars().collect();
        let i: usize;
        let name: String;
        if chars.first() == Some(&'"') {
            let close = chars[1..].iter().position(|&c| c == '"')? + 1;
            name = chars[1..close].iter().collect();
            i = close + 1;
        } else {
            let end = chars.iter().position(|&c| c == '=').unwrap_or(chars.len());
            name = chars[..end].iter().collect();
            i = end;
        }
        let name = name.trim().to_string();
        if name.is_empty() {
            return None;
        }
        let mut values: Vec<String> = Vec::new();
        if chars.get(i) == Some(&'=') {
            let mut j = i + 1;
            while j < chars.len() {
                let v: String;
                if chars[j] == '"' {
                    let close = chars[j + 1..]
                        .iter()
                        .position(|&c| c == '"')
                        .map(|p| j + 1 + p)
                        .unwrap_or(chars.len());
                    v = chars[j + 1..close.min(chars.len())].iter().collect();
                    j = (close + 1).min(chars.len());
                } else {
                    let end = chars[j..]
                        .iter()
                        .position(|&c| c == ',')
                        .map(|p| j + p)
                        .unwrap_or(chars.len());
                    v = chars[j..end].iter().collect();
                    j = end;
                }
                let v = v.trim().to_string();
                if !v.is_empty() && v != "*" && !values.iter().any(|x| x.eq_ignore_ascii_case(&v)) {
                    values.push(v);
                }
                // Past the separator, if there is one.
                while j < chars.len() && chars[j] != ',' {
                    j += 1;
                }
                j += 1;
            }
            // `"*"` among the values means any value: the list is moot.
            let raw: String = chars[i + 1..].iter().collect();
            if raw.split(',').any(|p| matches!(p.trim(), "*" | "\"*\"")) {
                values.clear();
            }
        }
        Some(TagLeaf { metadata, name, values })
    }
}

impl SearchExpr {
    /// Whether anything in here can point at a *particular* interaction.
    ///
    /// A negation cannot: no turn is the reason a conversation lacks a word.
    /// An expression with no positive leaf therefore narrows conversations
    /// without narrowing turns, and `match_rows` has to be `None` — Insights
    /// would otherwise read "zero matching interactions" where the truth is
    /// "nothing singled any of them out". A tag leaf is the same: a context
    /// value belongs to the conversation, not to any one of its turns.
    ///
    /// `meta_rows` is true under a feedback filter, where a `meta:` leaf is
    /// row-level: it names the rated answer that carried the value, which is a
    /// turn like any other. Context stays conversation-level — there is no
    /// per-turn context to point at.
    fn has_positive_leaf_in(&self, meta_rows: bool) -> bool {
        match self {
            SearchExpr::Tag(t) => meta_rows && t.metadata,
            SearchExpr::Id(_) | SearchExpr::Entity(_) | SearchExpr::Text(_) => true,
            SearchExpr::And(cs) | SearchExpr::Or(cs) => {
                cs.iter().any(|c| c.has_positive_leaf_in(meta_rows))
            }
            SearchExpr::Not(_) => false,
        }
    }
}

/// One lexical unit of the query string.
#[derive(Clone, Debug, PartialEq)]
enum SearchTok {
    Open,
    Close,
    And,
    Or,
    Not,
    Id(IdTarget),
    Entity(String),
    Tag(TagLeaf),
    /// The raw source slice, quotes and all — `tokenize_segment` needs to see
    /// them to tell a phrase from two words.
    Text(String),
}

/// Split the query string into tokens.
///
/// The keywords are **upper-case only**. `and` is a word people search for in
/// both languages this app sees, and a case-insensitive keyword would quietly
/// turn half of "brood and boter" into an operator. Quoting escapes anything:
/// `"AND"`, `"dn-6391"` and `"(gratis)"` are all text.
///
/// In `regex_mode` the brackets are given back to the pattern: `a(b|c)` is a
/// group the *user* wrote, and reading it as ours would silently search for two
/// different things. The operators still apply, so an id or entity leaf can
/// still sit beside a pattern — only grouping is unavailable, which is what the
/// `( )` button being disabled under `.*` says on screen.
fn scan_search_tokens(input: &str, regex_mode: bool) -> Vec<SearchTok> {
    let chars: Vec<char> = input.chars().collect();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if !regex_mode && (c == '(' || c == ')') {
            out.push(if c == '(' {
                SearchTok::Open
            } else {
                SearchTok::Close
            });
            i += 1;
            continue;
        }
        // A word runs to the next space or bracket, except inside quotes —
        // which is what lets a phrase carry both.
        let start = i;
        let mut quoted = false;
        while i < chars.len() {
            let ch = chars[i];
            if ch == '"' {
                quoted = true;
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    i += 1;
                }
                if i < chars.len() {
                    i += 1;
                }
                continue;
            }
            if ch.is_whitespace() || (!regex_mode && (ch == '(' || ch == ')')) {
                break;
            }
            i += 1;
        }
        let raw: String = chars[start..i].iter().collect();
        if raw.is_empty() {
            i += 1;
            continue;
        }
        if let Some(rest) = strip_prefix_ci(&raw, "entity:") {
            let name = unquote_token(rest);
            if !name.trim().is_empty() {
                out.push(SearchTok::Entity(name));
                continue;
            }
        }
        let tag = strip_prefix_ci(&raw, "ctx:")
            .map(|r| (r, false))
            .or_else(|| strip_prefix_ci(&raw, "meta:").map(|r| (r, true)));
        if let Some((rest, metadata)) = tag {
            if let Some(t) = TagLeaf::parse(rest, metadata) {
                out.push(SearchTok::Tag(t));
                continue;
            }
        }
        if !quoted {
            match raw.as_str() {
                "AND" => {
                    out.push(SearchTok::And);
                    continue;
                }
                "OR" => {
                    out.push(SearchTok::Or);
                    continue;
                }
                "NOT" => {
                    out.push(SearchTok::Not);
                    continue;
                }
                _ => {}
            }
            if let Some(t) = IdTarget::parse(&raw) {
                out.push(SearchTok::Id(t));
                continue;
            }
        }
        out.push(SearchTok::Text(raw));
    }
    out
}

/// A token without its surrounding double quotes, if it had a matched pair.
fn unquote_token(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

/// Read the query string as an expression, or `None` when it holds nothing to
/// search for.
///
/// **Evaluation is strictly left to right; parentheses override.** There is no
/// precedence to learn, so `qa-1 OR qa-2 AND boos` is `((qa-1 OR qa-2) AND
/// boos)` — which is what someone reading a row of chips left to right means.
/// It does not collide with the older `a b | c d` rule, because that rule lives
/// *inside* one text leaf, a layer below these operators.
///
/// Malformed input is read as generously as possible rather than rejected: a
/// dangling operator is dropped, an unclosed `(` closes at the end, a stray `)`
/// is ignored. With five chips up, one typo must not silently turn the other
/// four off — the same reason the old `parse_all` dropped a bad segment instead
/// of failing the query. The renderer warns; the backend still answers.
fn parse_search_expr(input: &str, regex_mode: bool) -> Option<SearchExpr> {
    let toks = scan_search_tokens(input, regex_mode);
    let mut pos = 0usize;
    parse_expr(&toks, &mut pos, 0)
}

/// `expr := term ( op term )*`, folded left to right with runs of one operator
/// collapsed into a single n-ary node.
fn parse_expr(toks: &[SearchTok], pos: &mut usize, depth: usize) -> Option<SearchExpr> {
    let mut terms: Vec<SearchExpr> = Vec::new();
    // `true` = the operator before `terms[n]` was OR.
    let mut ors: Vec<bool> = Vec::new();
    loop {
        // A term is expected here, so an operator has nothing to join — a
        // leading `AND`, or a second one typed over the first. Drop it.
        while matches!(toks.get(*pos), Some(SearchTok::And) | Some(SearchTok::Or)) {
            *pos += 1;
        }
        match parse_term(toks, pos, depth) {
            Some(t) => terms.push(t),
            None => {
                // A dangling operator — drop the operator, keep what we have.
                if !ors.is_empty() {
                    ors.pop();
                }
                break;
            }
        }
        match toks.get(*pos) {
            Some(SearchTok::And) => {
                *pos += 1;
                ors.push(false);
            }
            Some(SearchTok::Or) => {
                *pos += 1;
                ors.push(true);
            }
            // A bare `NOT` between two terms means `AND NOT`; leave it for
            // `parse_term`, which reads it as the prefix it also is.
            Some(SearchTok::Not) => ors.push(false),
            // Two operands with nothing between them (`camper boos` after the
            // renderer has split them) join with AND, the same default the
            // operator chip takes.
            Some(SearchTok::Open) | Some(SearchTok::Id(_)) | Some(SearchTok::Entity(_))
            | Some(SearchTok::Tag(_)) | Some(SearchTok::Text(_)) => ors.push(false),
            _ => break,
        }
    }
    if terms.is_empty() {
        return None;
    }
    let mut result = terms.remove(0);
    let mut idx = 0usize;
    while idx < ors.len() && idx < terms.len() {
        let is_or = ors[idx];
        let mut run = vec![terms[idx].clone()];
        while idx + 1 < ors.len() && idx + 1 < terms.len() && ors[idx + 1] == is_or {
            idx += 1;
            run.push(terms[idx].clone());
        }
        let mut kids = vec![result];
        kids.extend(run);
        result = if is_or {
            SearchExpr::Or(kids)
        } else {
            SearchExpr::And(kids)
        };
        idx += 1;
    }
    Some(result)
}

/// `term := "(" expr ")" | "NOT" term | leaf`, where consecutive text tokens
/// are one leaf — `parkeren "op zondag"` is a single term in the older grammar
/// and has to stay one here.
fn parse_term(toks: &[SearchTok], pos: &mut usize, depth: usize) -> Option<SearchExpr> {
    match toks.get(*pos)? {
        SearchTok::Not => {
            *pos += 1;
            // Bounded so a pathological string of NOTs cannot recurse deeply.
            if depth > 32 {
                return None;
            }
            let inner = parse_term(toks, pos, depth + 1)?;
            Some(match inner {
                // Double negation is the user undoing themselves, not a query.
                SearchExpr::Not(i) => *i,
                other => SearchExpr::Not(Box::new(other)),
            })
        }
        SearchTok::Open => {
            *pos += 1;
            if depth > 32 {
                return None;
            }
            let inner = parse_expr(toks, pos, depth + 1);
            if matches!(toks.get(*pos), Some(SearchTok::Close)) {
                *pos += 1;
            }
            inner
        }
        SearchTok::Close => {
            // A stray closer at the top level: swallow it and carry on.
            if depth == 0 {
                *pos += 1;
                parse_term(toks, pos, depth)
            } else {
                None
            }
        }
        SearchTok::And | SearchTok::Or => None,
        SearchTok::Id(t) => {
            let t = t.clone();
            *pos += 1;
            Some(SearchExpr::Id(t))
        }
        SearchTok::Entity(name) => {
            let name = name.trim().to_lowercase();
            *pos += 1;
            Some(SearchExpr::Entity(name))
        }
        SearchTok::Tag(t) => {
            let t = t.clone();
            *pos += 1;
            Some(SearchExpr::Tag(t))
        }
        SearchTok::Text(_) => {
            let mut parts: Vec<String> = Vec::new();
            while let Some(SearchTok::Text(raw)) = toks.get(*pos) {
                parts.push(raw.clone());
                *pos += 1;
            }
            Some(SearchExpr::Text(parts.join(" ")))
        }
    }
}

/// The tokens SQLite's `unicode61` tokenizer would produce for a search term.
///
/// Everything that is not alphanumeric is a separator, so `www.efteling.nl`
/// indexes as three tokens and `€10,-` as one.
fn fts_tokens(term: &str) -> Vec<String> {
    term.split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(|t| t.to_lowercase())
        .collect()
}

/// Whether a term carries punctuation the tokenizer throws away.
///
/// `www.efteling.nl` and `www efteling nl` are the same query to FTS5, so a
/// term like this needs an exact check on the stored text on top of the index
/// lookup. Whitespace does not count: a quoted phrase is already matched as
/// adjacent tokens, and requiring byte equality there would break the
/// diacritic-insensitive matching the tokenizer gives us for free.
fn term_needs_exact_check(term: &str) -> bool {
    term.chars().any(|c| !c.is_alphanumeric() && !c.is_whitespace())
}

/// The words and `"quoted phrases"` of one OR-segment of a text leaf.
fn tokenize_segment(s: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut chars = s.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
        } else if c == '"' {
            chars.next();
            let phrase: String = chars.by_ref().take_while(|&ch| ch != '"').collect();
            if !phrase.is_empty() {
                tokens.push(phrase);
            }
        } else {
            let word: String = chars
                .by_ref()
                .take_while(|&ch| !ch.is_whitespace() && ch != '"')
                .collect();
            if !word.is_empty() {
                tokens.push(word);
            }
        }
    }
    tokens
}

/// `col LIKE '%term%'` over one or more columns, escaping the wildcards a
/// user can type. Backslash is escaped first, or escaping the others would
/// produce a dangling escape character of its own.
fn like_cond(
    cols: &[&str],
    term: &str,
    idx: &mut usize,
    vals: &mut Vec<Box<dyn ToSql>>,
) -> String {
    let like_val = format!(
        "%{}%",
        term.replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    );
    let parts: Vec<String> = cols
        .iter()
        .map(|c| {
            *idx += 1;
            vals.push(Box::new(like_val.clone()));
            format!("{c} LIKE ?{idx} ESCAPE '\\'")
        })
        .collect();
    if parts.len() == 1 {
        parts.into_iter().next().unwrap_or_default()
    } else {
        format!("({})", parts.join(" OR "))
    }
}

fn text_columns(scope: &str) -> Vec<&'static str> {
    match scope {
        "user" => vec!["i.interaction_value"],
        "bot" => vec!["i.output_text"],
        _ => vec!["i.interaction_value", "i.output_text"],
    }
}

/// The FTS5 column filter for a scope.
///
/// Always emitted, and always applied to a *parenthesized* expression: a
/// bare `interaction_value : a OR b` binds the filter to `a` alone and lets
/// `b` match any column, which is how a user-only search kept returning
/// sessions that only matched the bot's answer. "Both" is a filter too —
/// without one, an unparenthesized query also searched `article_ids` and
/// `dialog_paths`, so a number matched dialog paths nobody asked about. Those
/// two columns are an id leaf's business now, never a text leaf's.
fn fts_columns(scope: &str) -> String {
    let cols: Vec<&str> = match scope {
        "user" => vec!["interaction_value"],
        "bot" => vec!["output_text"],
        _ => vec!["interaction_value", "output_text"],
    };
    format!("{{{}}}", cols.join(" "))
}

/// Does this database have that table (or view) yet?
///
/// Lifted out of `build_session_filter_query` when `get_entity_options` became
/// its second caller. Both ask the same question for the same reason: a
/// database imported by an older build may predate `entity_index`, and the
/// answer has to be "no rows" rather than an error.
/// `(log_id, session_uuid)` on `interactions`: which conversation a match is in,
/// without reading the row.
///
/// The FTS index is contentless, so every match it returns is only an id, and
/// the search needs its conversation. Read from the table, that is one random
/// page per match — rows are wide (`recognition_details` alone is kilobytes),
/// so 139k matches for a common word on 90 days is 139k scattered pages: 5.6 s
/// cold, 0.38 s warm. Through this index, which is 77 MB and walked in id
/// order because FTS returns ids in order, the same lookup is 0.13 s.
///
/// The planner never picks it on its own — a rowid lookup always wins its cost
/// model — so `fts_from` names it with `INDEXED BY`, which is why its
/// existence is checked rather than assumed: `INDEXED BY` a missing index is an
/// error, not a slower plan.
const SEARCH_ID_INDEX: &str = "idx_log_session";

/// `(session_uuid, log_id) WHERE feedback_info != ''` — see where `open_db`
/// builds it. A partial index is only used by a query whose WHERE repeats its
/// condition, which is why `feedback_origins` and `feedback_counts_tail` say
/// `feedback_info != ''` although their `LIKE`s already imply it.
const FEEDBACK_ROWS_INDEX: &str = "idx_feedback_rows";

/// ` INDEXED BY idx_feedback_rows` where that index exists, for a join into
/// `interactions` whose WHERE states `feedback_info != ''` — the partial
/// index's own condition, without which `INDEXED BY` is an error. Named rather
/// than left to the planner, which only finds it when the database has
/// statistics.
fn feedback_rows_hint(conn: &Connection) -> String {
    if index_exists(conn, FEEDBACK_ROWS_INDEX) {
        format!(" INDEXED BY {FEEDBACK_ROWS_INDEX}")
    } else {
        String::new()
    }
}

/// `(session_uuid, interaction_uuid)` — the row a rating is about, found
/// without reading every row of its conversation. `feedback_origins` gets it
/// unaided; the positive share names it, because a date range made
/// `idx_session_ts` look as good.
const SESSION_INTERACTION_INDEX: &str = "idx_session_interaction";

fn index_exists(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?1",
        params![name],
        |_| Ok(true),
    )
    .unwrap_or(false)
}

fn table_exists(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type IN ('table','view') AND name = ?1",
        params![name],
        |_| Ok(true),
    )
    .unwrap_or(false)
}

/// Nothing at all, said out loud.
///
/// A leaf that cannot be evaluated — an entity search on a database with no
/// entity index — has to match nothing. Falling through to "no condition"
/// would quietly widen the search to everything, which reads as a result rather
/// than as a missing table.
const MATCH_NOTHING: &str = "SELECT '' AS session_uuid, NULL AS match_log_id WHERE 0";

/// Everything a leaf needs that does not vary between leaves.
struct SearchCtx<'a> {
    fts_available: bool,
    entity_available: bool,
    context_available: bool,
    metadata_available: bool,
    /// Which message columns a text leaf reads, or `None` for entities only.
    text_scope: Option<&'a str>,
    /// The **E** toggle: a text leaf also matches entity name / matched text / id.
    search_entities: bool,
    /// The `.*` toggle: every text leaf is a regex.
    query_regex: bool,
    fts_from: &'a str,
    interactions_from: &'a str,
    entity_from: &'a str,
    row_filter: &'a str,
    entity_row_filter: &'a str,
    /// ` AND <id> BETWEEN ?a AND ?b` — the interaction ids the date range can
    /// hold (see [`date_span`]), one spelling per table a leaf reads ids from.
    /// Empty without a date range.
    fts_range: &'a str,
    i_range: &'a str,
    e_range: &'a str,
    /// A feedback filter is on, so every leaf is asking about **the answer
    /// that was rated** — see [`ExprSql::leaf_id`] and [`ExprSql::leaf_tag`].
    rated_answers: bool,
}

/// Turns a [`SearchExpr`] into one CTE per node.
///
/// Every node is the same relation — `(session_uuid, match_log_id)` — which is
/// what makes the operators composable at all: OR is `UNION ALL`, AND is that
/// union filtered by an `IN` per conjunct, and NOT is the complement within
/// `base_sessions`. Before this, OR lived in a `UNION ALL` of match SELECTs and
/// AND lived in `base_conditions.join(" AND ")`, on the far side of a join, so
/// a text predicate and an id predicate could never meet.
///
/// One CTE per node rather than one nested subquery per node, for two reasons:
/// a node read twice is written once (an AND reads each conjunct twice), and
/// `match_rows` — the relation Insights and the AI export re-run to find the
/// matching *turns* — becomes a reference to the root instead of a second
/// textual copy of the whole search sharing its `?N` numbering by hand.
struct ExprSql<'a> {
    ctx: SearchCtx<'a>,
    param_idx: usize,
    param_values: Vec<Box<dyn ToSql>>,
    nodes: Vec<String>,
    refs: Vec<usize>,
    id_targets: Vec<IdTarget>,
    regexes: Vec<regex::Regex>,
    /// The `meta:` leaves that are tested on the rated answer itself.
    meta_leaves: Vec<TagLeaf>,
    /// One per leaf, in compile order — `search_mode` for a one-leaf search.
    modes: Vec<String>,
}

impl<'a> ExprSql<'a> {
    fn new(ctx: SearchCtx<'a>, param_idx: usize, param_values: Vec<Box<dyn ToSql>>) -> Self {
        Self {
            ctx,
            param_idx,
            param_values,
            nodes: Vec::new(),
            refs: Vec::new(),
            id_targets: Vec::new(),
            regexes: Vec::new(),
            meta_leaves: Vec::new(),
            modes: Vec::new(),
        }
    }

    fn node_name(i: usize) -> String {
        format!("search_n{i}")
    }

    fn param(&mut self, v: Box<dyn ToSql>) -> String {
        self.param_idx += 1;
        self.param_values.push(v);
        format!("?{}", self.param_idx)
    }

    fn add_node(&mut self, sql: String) -> usize {
        self.nodes.push(sql);
        self.refs.push(0);
        self.nodes.len() - 1
    }

    fn refer(&mut self, i: usize) -> String {
        self.refs[i] += 1;
        Self::node_name(i)
    }

    /// Everything the emitted SQL needs to run.
    fn finish(self) -> (Vec<String>, Vec<usize>, Vec<String>, Vec<Box<dyn ToSql>>) {
        (self.nodes, self.refs, self.modes, self.param_values)
    }

    fn register(&self, conn: &Connection) {
        use rusqlite::functions::FunctionFlags;
        let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
        if !self.id_targets.is_empty() {
            let matchers = self.id_targets.clone();
            conn.create_scalar_function(
                "cai_id_hit",
                3,
                flags,
                move |ctx: &rusqlite::functions::Context<'_>| {
                    let article_ids = ctx.get_raw(0).as_str().unwrap_or("");
                    let dialog_paths = ctx.get_raw(1).as_str().unwrap_or("");
                    let idx = ctx.get_raw(2).as_i64().unwrap_or(-1);
                    let hit = usize::try_from(idx)
                        .ok()
                        .and_then(|i| matchers.get(i))
                        .map_or(false, |m| m.matches(article_ids, dialog_paths));
                    Ok(hit as i32)
                },
            )
            .ok();
        }
        if !self.meta_leaves.is_empty() {
            let leaves = self.meta_leaves.clone();
            conn.create_scalar_function(
                "cai_meta_hit",
                2,
                flags,
                move |ctx: &rusqlite::functions::Context<'_>| {
                    let raw = ctx.get_raw(0).as_str().unwrap_or("");
                    let idx = ctx.get_raw(1).as_i64().unwrap_or(-1);
                    let hit = usize::try_from(idx)
                        .ok()
                        .and_then(|i| leaves.get(i))
                        .map_or(false, |leaf| leaf.carried_by(raw));
                    Ok(hit as i32)
                },
            )
            .ok();
        }
        if !self.regexes.is_empty() {
            let patterns = self.regexes.clone();
            conn.create_scalar_function(
                "cai_regexp",
                2,
                flags,
                move |ctx: &rusqlite::functions::Context<'_>| {
                    let idx = ctx.get_raw(0).as_i64().unwrap_or(-1);
                    // Borrow the column text directly — no per-row allocation.
                    let text = ctx.get_raw(1).as_str().unwrap_or("");
                    let hit = usize::try_from(idx)
                        .ok()
                        .and_then(|i| patterns.get(i))
                        .map_or(false, |re| re.is_match(text));
                    Ok(hit as i32)
                },
            )
            .ok();
        }
    }

    /// The node this expression resolves to, and whether it is negated.
    ///
    /// A negation is carried rather than materialised, so `A AND NOT B` becomes
    /// one `NOT IN` on A's rows instead of a scan of every conversation minus B.
    /// It is only turned into a relation of its own where it has to be — inside
    /// an OR, or as the whole search.
    fn compile(&mut self, e: &SearchExpr) -> Result<(usize, bool), String> {
        match e {
            SearchExpr::Id(t) => Ok((self.leaf_id(t), false)),
            SearchExpr::Entity(name) => Ok((self.leaf_entity(name), false)),
            SearchExpr::Tag(t) => Ok((self.leaf_tag(t), false)),
            SearchExpr::Text(text) => Ok((self.leaf_text(text)?, false)),
            SearchExpr::Not(inner) => {
                let (i, neg) = self.compile(inner)?;
                Ok((i, !neg))
            }
            SearchExpr::Or(kids) => {
                let mut parts: Vec<usize> = Vec::new();
                for k in kids {
                    let (i, neg) = self.compile(k)?;
                    parts.push(if neg { self.complement(i) } else { i });
                }
                match parts.len() {
                    0 => Ok((self.add_node(MATCH_NOTHING.to_string()), false)),
                    1 => Ok((parts[0], false)),
                    _ => {
                        let mut legs: Vec<String> = Vec::new();
                        for i in parts {
                            let n = self.refer(i);
                            legs.push(format!("SELECT session_uuid, match_log_id FROM {n}"));
                        }
                        Ok((self.add_node(legs.join(" UNION ALL ")), false))
                    }
                }
            }
            SearchExpr::And(kids) => {
                let (mut pos, mut neg): (Vec<usize>, Vec<usize>) = (Vec::new(), Vec::new());
                for k in kids {
                    let (i, is_neg) = self.compile(k)?;
                    if is_neg {
                        neg.push(i);
                    } else {
                        pos.push(i);
                    }
                }
                if pos.is_empty() {
                    if neg.is_empty() {
                        return Ok((self.add_node(MATCH_NOTHING.to_string()), false));
                    }
                    // Nothing positive to draw rows from, so the universe is
                    // the conversations the other filters already admit.
                    let mut conds: Vec<String> = Vec::new();
                    for i in neg {
                        let n = self.refer(i);
                        conds.push(format!(
                            "b.session_uuid NOT IN (SELECT session_uuid FROM {n})"
                        ));
                    }
                    return Ok((
                        self.add_node(format!(
                            "SELECT b.session_uuid, NULL AS match_log_id \
                             FROM base_sessions b WHERE {}",
                            conds.join(" AND ")
                        )),
                        false,
                    ));
                }
                if pos.len() == 1 && neg.is_empty() {
                    return Ok((pos[0], false));
                }
                // Rows from every conjunct, kept only for the conversations all
                // of them agree on. Taking rows from all of them rather than one
                // is what keeps "matched turns only" honest: a turn that
                // satisfied any conjunct is a reason this conversation is here.
                let mut legs: Vec<String> = Vec::new();
                for &i in &pos {
                    let n = self.refer(i);
                    legs.push(format!("SELECT session_uuid, match_log_id FROM {n}"));
                }
                let mut conds: Vec<String> = Vec::new();
                if pos.len() > 1 {
                    for &i in &pos.clone() {
                        let n = self.refer(i);
                        conds.push(format!("session_uuid IN (SELECT session_uuid FROM {n})"));
                    }
                }
                for &i in &neg.clone() {
                    let n = self.refer(i);
                    conds.push(format!("session_uuid NOT IN (SELECT session_uuid FROM {n})"));
                }
                let inner = legs.join(" UNION ALL ");
                Ok((
                    self.add_node(format!(
                        "SELECT session_uuid, match_log_id FROM ({inner}) WHERE {}",
                        conds.join(" AND ")
                    )),
                    false,
                ))
            }
        }
    }

    /// A negated node as a relation of its own: every conversation the other
    /// filters admit, minus the ones it matched.
    fn complement(&mut self, i: usize) -> usize {
        let n = self.refer(i);
        self.add_node(format!(
            "SELECT b.session_uuid, NULL AS match_log_id FROM base_sessions b \
             WHERE b.session_uuid NOT IN (SELECT session_uuid FROM {n})"
        ))
    }

    /// One Article, Dialog or node — FTS-narrowed, then decided exactly.
    ///
    /// The FTS lookup is a filter, not the answer: it drops from every
    /// interaction to the handful mentioning the number, and `cai_id_hit`
    /// compares whole ids, so `qa-123` cannot match `qa-1234`.
    fn leaf_id(&mut self, t: &IdTarget) -> usize {
        let ti = self.id_targets.len();
        self.id_targets.push(t.clone());
        self.modes.push("id".to_string());
        let row_filter = self.ctx.row_filter;
        let mut conds: Vec<String> = Vec::new();
        let (from, range) = if self.ctx.fts_available {
            let p = self.param(Box::new(t.fts_match()));
            conds.push(format!("interactions_fts MATCH {p}"));
            (self.ctx.fts_from, self.ctx.fts_range)
        } else {
            (self.ctx.interactions_from, self.ctx.i_range)
        };
        // Under a feedback filter the question is what *answered*, so a Dialog
        // only counts when the rated answer came from one of its nodes. Its
        // path alone is not enough: a row that dropped out of a Dialog carries
        // that Dialog's path while the Article it answered with is what was
        // rated — 230 of 502 thumbs-down on a real database looked like that,
        // and every one of them used to be counted against the Dialog.
        let paths = if self.ctx.rated_answers {
            "''"
        } else {
            "i.dialog_paths"
        };
        conds.push(format!("cai_id_hit(i.article_ids, {paths}, {ti})"));
        self.add_node(format!(
            "SELECT i.session_uuid, i.log_id AS match_log_id FROM {from} \
             WHERE ({}){range}{row_filter}",
            conds.join(" AND ")
        ))
    }

    /// One entity, by exact name.
    ///
    /// A single uncorrelated pass over `entity_index`, which is the whole
    /// reason this is fast: that table deliberately carries no secondary index,
    /// so a correlated `ei.session_uuid = s.session_uuid` had nothing to seek
    /// on and re-scanned all 81k rows per candidate conversation — 23.4 s where
    /// one scan is 8 ms. As a leaf it can also say *which* turn fired the
    /// entity, which the old `IN`-shaped filter never could.
    fn leaf_entity(&mut self, name: &str) -> usize {
        self.modes.push("entity".to_string());
        if !self.ctx.entity_available {
            return self.add_node(MATCH_NOTHING.to_string());
        }
        let from = self.ctx.entity_from;
        let entity_row_filter = self.ctx.entity_row_filter;
        // Names are stored lower-cased (`entity_index_rows` lowercases both the
        // display name and the matched text) and the suggestions come from that
        // same column, so they arrive in the right case already. Lowercased
        // again rather than trusted, because these crossed the bridge.
        let p = self.param(Box::new(name.trim().to_lowercase()));
        let range = self.ctx.e_range;
        self.add_node(format!(
            "SELECT e.session_uuid, e.log_id AS match_log_id FROM {from} \
             WHERE (e.name = {p}){range}{entity_row_filter}"
        ))
    }

    /// A context or metadata tag, as a condition like any other.
    ///
    /// The same relation as the tag filter panel's `EXISTS`, but a leaf, so it
    /// can be ORed with a word or negated inside a group — which the panel,
    /// ANDed onto the whole search, never could. Conversation-level by nature:
    /// `match_log_id` is NULL, because no turn is *why* a conversation carries
    /// a context value. The value compares case-insensitively, as the Segments
    /// table groups it: `True` and `true` are one answer.
    fn leaf_tag(&mut self, t: &TagLeaf) -> usize {
        self.modes.push("tag".to_string());
        let (table, available) = if t.metadata {
            ("metadata_index", self.ctx.metadata_available)
        } else {
            ("context_index", self.ctx.context_available)
        };
        if !available {
            return self.add_node(MATCH_NOTHING.to_string());
        }
        // Metadata is carried by one answer, not by the conversation — the
        // index is per conversation only because that is what a filter needs.
        // Under a feedback filter the question is "did the *rated* answer carry
        // it?", so the leaf is tested on those rows' own `output_metadata`.
        // They are a few hundred per database, and `row_filter` hands them
        // over through the materialized origin set, so this never parses the
        // metadata of any other row.
        if t.metadata && self.ctx.rated_answers {
            let mi = self.meta_leaves.len();
            self.meta_leaves.push(t.clone());
            let from = self.ctx.interactions_from;
            let row_filter = self.ctx.row_filter;
            let range = self.ctx.i_range;
            return self.add_node(format!(
                "SELECT i.session_uuid, i.log_id AS match_log_id FROM {from} \
                 WHERE cai_meta_hit(i.output_metadata, {mi}){range}{row_filter}"
            ));
        }
        let pn = self.param(Box::new(t.name.clone()));
        let value_cond = if t.values.is_empty() {
            String::new()
        } else {
            let ps: Vec<String> = t
                .values
                .clone()
                .into_iter()
                .map(|v| self.param(Box::new(v)))
                .collect();
            format!(" AND t.value COLLATE NOCASE IN ({})", ps.join(", "))
        };
        self.add_node(format!(
            "SELECT DISTINCT t.session_uuid, NULL AS match_log_id FROM {table} t \
             WHERE t.name = {pn} COLLATE NOCASE{value_cond}"
        ))
    }

    fn leaf_text(&mut self, text: &str) -> Result<usize, String> {
        let text = text.trim();
        if text.is_empty() {
            self.modes.push("none".to_string());
            return Ok(self.add_node(MATCH_NOTHING.to_string()));
        }
        if self.ctx.query_regex {
            return self.leaf_regex(text);
        }
        let or_groups: Vec<Vec<String>> = text
            .split('|')
            .map(|g| tokenize_segment(g.trim()))
            .filter(|g| !g.is_empty())
            .collect();
        if or_groups.is_empty() {
            self.modes.push("none".to_string());
            return Ok(self.add_node(MATCH_NOTHING.to_string()));
        }

        // Per OR group: the FTS expression that finds candidates (None when the
        // group contains a term the tokenizer cannot represent at all, e.g. a
        // lone "€"), and the terms whose punctuation the index throws away and
        // which therefore need an exact re-check on the stored text.
        let mut groups: Vec<(Option<String>, Vec<String>)> = Vec::new();
        for terms in &or_groups {
            let mut fts_terms: Vec<String> = Vec::new();
            let mut expressible = true;
            let mut exact: Vec<String> = Vec::new();
            for term in terms {
                let tokens = fts_tokens(term);
                if tokens.is_empty() {
                    expressible = false;
                } else {
                    // Quoting is not optional: `www.efteling.nl` or `qa-1234`
                    // as a bareword is an FTS5 *syntax error*, which failed the
                    // whole search rather than the one term.
                    let phrase = format!("\"{}\"", tokens.join(" "));
                    // Prefix matching stays a single-word affordance, as before.
                    fts_terms.push(if term.chars().any(char::is_whitespace) {
                        phrase
                    } else {
                        format!("{phrase}*")
                    });
                }
                if term_needs_exact_check(term) {
                    exact.push(term.clone());
                }
            }
            let fts = if expressible && !fts_terms.is_empty() {
                Some(if fts_terms.len() == 1 {
                    fts_terms.remove(0)
                } else {
                    format!("({})", fts_terms.join(" "))
                })
            } else {
                None
            };
            groups.push((fts, exact));
        }

        let use_fts = self.ctx.fts_available && groups.iter().all(|g| g.0.is_some());
        let needs_exact = groups.iter().any(|g| !g.1.is_empty());
        let mut selects: Vec<String> = Vec::new();
        let mut mode = String::new();

        if let Some(scope) = self.ctx.text_scope {
            let row_filter = self.ctx.row_filter;
            if use_fts && !needs_exact {
                mode = "fts".to_string();
                let expr = groups
                    .iter()
                    .filter_map(|g| g.0.clone())
                    .collect::<Vec<_>>()
                    .join(" OR ");
                let from = self.ctx.fts_from;
                let range = self.ctx.fts_range;
                let p = self.param(Box::new(format!("{} : ({expr})", fts_columns(scope))));
                selects.push(format!(
                    "SELECT i.session_uuid, i.log_id AS match_log_id \
                     FROM {from} WHERE (interactions_fts MATCH {p}){range}{row_filter}"
                ));
            } else if use_fts {
                // One SELECT per OR group, because the exact re-check belongs to
                // the group that needed it. Folded into a single MATCH the check
                // would either be skipped for rows that matched a different
                // group, or wrongly applied to them.
                mode = "fts_exact".to_string();
                let cols = text_columns(scope);
                let from = self.ctx.fts_from;
                for (fts, exact) in &groups {
                    let p = self.param(Box::new(format!(
                        "{} : ({})",
                        fts_columns(scope),
                        fts.clone().unwrap_or_default()
                    )));
                    let mut conds = vec![format!("interactions_fts MATCH {p}")];
                    for term in exact {
                        let c = like_cond(
                            &cols,
                            term,
                            &mut self.param_idx,
                            &mut self.param_values,
                        );
                        conds.push(c);
                    }
                    selects.push(format!(
                        "SELECT i.session_uuid, i.log_id AS match_log_id \
                         FROM {from} WHERE ({}){}{row_filter}",
                        conds.join(" AND "),
                        self.ctx.fts_range
                    ));
                }
            } else {
                mode = "like".to_string();
                let cols = text_columns(scope);
                let from = self.ctx.interactions_from;
                let mut or_clauses: Vec<String> = Vec::new();
                for terms in &or_groups {
                    let mut ands: Vec<String> = Vec::new();
                    for term in terms {
                        ands.push(like_cond(
                            &cols,
                            term,
                            &mut self.param_idx,
                            &mut self.param_values,
                        ));
                    }
                    or_clauses.push(format!("({})", ands.join(" AND ")));
                }
                // Wrapped, not appended to: the row filter is ` AND …`, and an
                // unparenthesised `(a) OR (b) AND <filter>` binds the AND to the
                // last disjunct alone.
                selects.push(format!(
                    "SELECT i.session_uuid, i.log_id AS match_log_id \
                     FROM {from} WHERE ({}){}{row_filter}",
                    or_clauses.join(" OR "),
                    self.ctx.i_range
                ));
            }
        }

        if self.ctx.search_entities {
            let from = self.ctx.entity_from;
            let entity_row_filter = self.ctx.entity_row_filter;
            let mut or_clauses: Vec<String> = Vec::new();
            for terms in &or_groups {
                let mut ands: Vec<String> = Vec::new();
                for term in terms {
                    let text_part = like_cond(
                        &["e.name", "e.matched"],
                        term,
                        &mut self.param_idx,
                        &mut self.param_values,
                    );
                    // A bare number is far more likely to be an entity id than
                    // part of an entity's name.
                    if let Ok(entity_id) = term.trim().parse::<i64>() {
                        let p = self.param(Box::new(entity_id));
                        ands.push(format!("({text_part} OR e.entity_id = {p})"));
                    } else {
                        ands.push(text_part);
                    }
                }
                or_clauses.push(format!("({})", ands.join(" AND ")));
            }
            selects.push(format!(
                "SELECT e.session_uuid, e.log_id AS match_log_id \
                 FROM {from} WHERE ({}){}{entity_row_filter}",
                or_clauses.join(" OR "),
                self.ctx.e_range
            ));
            mode = if self.ctx.text_scope.is_none() {
                "entity".to_string()
            } else {
                format!("{mode}+entity")
            };
        }

        if selects.is_empty() {
            selects.push(MATCH_NOTHING.to_string());
            mode = "none".to_string();
        }
        self.modes.push(mode);
        Ok(self.add_node(selects.join(" UNION ALL ")))
    }

    /// A text leaf in `.*` mode. No FTS narrowing is possible, so this is a
    /// scan — as it always was.
    fn leaf_regex(&mut self, text: &str) -> Result<usize, String> {
        let re = regex::Regex::new(text).map_err(|e| format!("Invalid regex: {e}"))?;
        let ri = self.regexes.len();
        self.regexes.push(re);
        let mut selects: Vec<String> = Vec::new();
        let mut mode = "regex".to_string();
        if let Some(scope) = self.ctx.text_scope {
            let from = self.ctx.interactions_from;
            let row_filter = self.ctx.row_filter;
            let cond = match scope {
                "user" => format!("cai_regexp({ri}, i.interaction_value)"),
                "bot" => format!("cai_regexp({ri}, i.output_text)"),
                _ => format!(
                    "cai_regexp({ri}, i.interaction_value) OR cai_regexp({ri}, i.output_text)"
                ),
            };
            let range = self.ctx.i_range;
            selects.push(format!(
                "SELECT i.session_uuid, i.log_id AS match_log_id \
                 FROM {from} WHERE ({cond}){range}{row_filter}"
            ));
        }
        if self.ctx.search_entities {
            let from = self.ctx.entity_from;
            let entity_row_filter = self.ctx.entity_row_filter;
            selects.push(format!(
                "SELECT e.session_uuid, e.log_id AS match_log_id \
                 FROM {from} \
                 WHERE (cai_regexp({ri}, e.name) OR cai_regexp({ri}, e.matched)){}{entity_row_filter}",
                self.ctx.e_range
            ));
            if self.ctx.text_scope.is_none() {
                mode = "entity_regex".to_string();
            }
        }
        if selects.is_empty() {
            selects.push(MATCH_NOTHING.to_string());
            mode = "none".to_string();
        }
        self.modes.push(mode);
        Ok(self.add_node(selects.join(" UNION ALL ")))
    }
}

/// What a date range spans, read from the conversations it admits.
struct DateSpan {
    /// The earliest start of an admitted conversation, `None` when none is.
    first_ts: Option<String>,
    /// The smallest and largest interaction id those conversations can hold.
    log_ids: Option<(i64, i64)>,
}

/// The interaction ids a date range can reach — exactly, not approximately.
///
/// A conversation is in range when it overlaps it (`last_ts >= from`,
/// `first_ts <= to`), and it can run for days — the longest on a real
/// database ran for 5½ — so the range's own bounds would miss the turns of a
/// conversation that started before it. The span is therefore taken from the
/// admitted conversations themselves: every turn of each lies between its
/// `first_ts` and `last_ts`, so every id lies between the smallest and largest
/// id stamped inside `[MIN(first_ts), MAX(last_ts)]`. That holds whatever
/// order the ids were imported in; ids that grow with time (CM.com's do) only
/// make it tight.
fn date_span(
    conn: &Connection,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<DateSpan, String> {
    let (first, last): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT MIN(first_ts), MAX(last_ts) FROM session_summary \
             WHERE (?1 IS NULL OR last_ts >= ?1) AND (?2 IS NULL OR first_ts <= ?2)",
            params![from, to],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|e| format!("Query error: {e}"))?;
    let (Some(first), Some(last)) = (first, last) else {
        return Ok(DateSpan { first_ts: None, log_ids: None });
    };
    let ids: (Option<i64>, Option<i64>) = conn
        .query_row(
            "SELECT MIN(log_id), MAX(log_id) FROM interactions \
             WHERE timestamp_start >= ?1 AND timestamp_start <= ?2",
            params![first, last],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|e| format!("Query error: {e}"))?;
    Ok(DateSpan {
        first_ts: Some(first),
        log_ids: match ids {
            (Some(lo), Some(hi)) => Some((lo, hi)),
            _ => None,
        },
    })
}

fn build_session_filter_query(
    conn: &Connection,
    args: &GetSessionsArgs,
) -> Result<SessionFilterQuery, String> {
    let filter = args.filter.as_deref().unwrap_or("all");
    let query = args.query.as_deref().unwrap_or("").trim().to_string();
    let query_regex = args.query_regex.unwrap_or(false);
    let query_scope = args.query_scope.as_deref().unwrap_or("both").to_string();
    let low_recog_threshold = args.low_recog_threshold.unwrap_or(60).clamp(1, 99);

    let mut param_values: Vec<Box<dyn ToSql>> = Vec::new();
    let mut param_idx = 0usize;
    let next_param = |idx: &mut usize| -> String {
        *idx += 1;
        format!("?{}", *idx)
    };
    let is_feedback_filter = matches!(filter, "neg_feedback" | "pos_feedback" | "any_feedback");
    if is_feedback_filter {
        conn.create_scalar_function(
            "feedback_origin",
            1,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8
                | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
            |ctx: &rusqlite::functions::Context<'_>| {
                // Borrow the column text directly — no per-row String allocation
                let text = ctx.get_raw(0).as_str().unwrap_or("");
                let origin = serde_json::from_str::<serde_json::Value>(text)
                    .ok()
                    .and_then(|v| {
                        v.get("originatingInteractionId")
                            .and_then(|id| id.as_str())
                            .map(|id| id.to_string())
                    })
                    .unwrap_or_default();
                Ok(origin)
            },
        )
        .ok();
    }

    let mut base_conditions = vec!["s.has_real_user_input = 1".to_string()];
    match filter {
        "genai" => base_conditions.push("s.has_gen_ai = 1".to_string()),
        "neg_feedback" => base_conditions.push("s.has_neg_feedback = 1".to_string()),
        "pos_feedback" => base_conditions.push("s.has_pos_feedback = 1".to_string()),
        // Any rating at all: every conversation but the ones nobody rated.
        // Parenthesised for the same reason as `low_recog` below.
        "any_feedback" => base_conditions
            .push("(s.has_neg_feedback = 1 OR s.has_pos_feedback = 1)".to_string()),
        "low_recog" => {
            // Parenthesised: `base_conditions` is joined with AND today, but a
            // bare `A AND B` is a precedence bug waiting for the first caller
            // that wraps it in anything else.
            base_conditions.push(format!(
                "(s.min_positive_recognition_quality > 0 AND s.min_positive_recognition_quality < {low_recog_threshold})"
            ));
        }
        "zero_recog" => base_conditions.push("s.has_zero_recog = 1".to_string()),
        _ => {}
    }

    let date_from = args.date_from.as_deref().filter(|d| !d.is_empty());
    let date_to = args.date_to.as_deref().filter(|d| !d.is_empty());
    if let Some(df) = date_from {
        let p = next_param(&mut param_idx);
        base_conditions.push(format!("s.last_ts >= {p}"));
        param_values.push(Box::new(df.to_string()));
    }
    if let Some(dt) = date_to {
        let p = next_param(&mut param_idx);
        base_conditions.push(format!("s.first_ts <= {p}"));
        param_values.push(Box::new(dt.to_string()));
    }
    // A date range bounds the interaction ids every leaf reads, not only the
    // conversations it keeps. Without it a search for one week of a 90-day
    // database found its matches across all 90 days — the FTS doclist, the
    // entity table, one random read into `interactions` per match — and only
    // then threw away the 12 weeks outside, so it cost what searching
    // everything cost. See docs/search.md → "A date range bounds the ids".
    let (mut fts_range, mut i_range, mut e_range, mut fb_range) =
        (String::new(), String::new(), String::new(), String::new());
    if date_from.is_some() || date_to.is_some() {
        let span = date_span(conn, date_from, date_to)?;
        // The earliest start of an admitted conversation: redundant with
        // `last_ts >= from`, but it is the side `idx_summary_real_first` can
        // seek on, so the newest week no longer walks every older summary.
        if let Some(first) = span.first_ts {
            let p = next_param(&mut param_idx);
            base_conditions.push(format!("s.first_ts >= {p}"));
            param_values.push(Box::new(first));
        }
        let (lo, hi) = span.log_ids.unwrap_or((1, 0));
        let pa = next_param(&mut param_idx);
        param_values.push(Box::new(lo));
        let pb = next_param(&mut param_idx);
        param_values.push(Box::new(hi));
        // Stated on the conversations too, so every caller that runs
        // `base_where` without a leaf — Insights, Segments, the AI export, a
        // search of `ctx:` chips only — still references both parameters:
        // rusqlite refuses a statement handed more parameters than it names.
        // Redundant but true: the span holds ids exactly when some
        // conversation is in range, and (1, 0) is the empty span.
        base_conditions.push(format!("{pa} <= {pb}"));
        fts_range = format!(" AND interactions_fts.rowid BETWEEN {pa} AND {pb}");
        i_range = format!(" AND i.log_id BETWEEN {pa} AND {pb}");
        e_range = format!(" AND e.log_id BETWEEN {pa} AND {pb}");
        fb_range = format!(" AND fb.log_id BETWEEN {pa} AND {pb}");
    }

    // Context and metadata filter identically — same table shape, same
    // "__not_set__" convention, same AND-across-names / OR-within-a-name
    // semantics — so they share one builder instead of two copies that drift.
    for (filters, table) in [
        (&args.context_filters, "context_index"),
        (&args.metadata_filters, "metadata_index"),
    ] {
        let Some(filters) = filters else { continue };
        if filters.is_empty() {
            continue;
        }
        let mut groups: HashMap<String, Vec<String>> = HashMap::new();
        for f in filters {
            groups
                .entry(f.name.clone())
                .or_default()
                .push(f.value.clone());
        }
        // HashMap iteration order is unspecified; sorting keeps the generated
        // SQL stable so the statement cache isn't defeated by name order.
        let mut groups: Vec<_> = groups.into_iter().collect();
        groups.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, values) in groups {
            let has_not_set = values.iter().any(|v| v == "__not_set__");
            let has_any = values.iter().any(|v| v == "__any__");
            let regular_values: Vec<String> = values
                .into_iter()
                .filter(|v| v != "__not_set__" && v != "__any__")
                .collect();
            let mut subclauses = Vec::new();
            if has_not_set {
                let pn = next_param(&mut param_idx);
                param_values.push(Box::new(name.clone()));
                subclauses.push(format!(
                    "NOT EXISTS (SELECT 1 FROM {table} ti WHERE ti.session_uuid = s.session_uuid AND ti.name = {pn} COLLATE NOCASE)"
                ));
            }
            // "any" is the same EXISTS as a value filter with the value test
            // dropped, so it subsumes any individual values picked alongside it
            // — they are left out rather than ORed in for nothing.
            if has_any {
                let pn = next_param(&mut param_idx);
                param_values.push(Box::new(name.clone()));
                subclauses.push(format!(
                    "EXISTS (SELECT 1 FROM {table} ti WHERE ti.session_uuid = s.session_uuid AND ti.name = {pn} COLLATE NOCASE)"
                ));
            }
            if !regular_values.is_empty() && !has_any {
                let pn = next_param(&mut param_idx);
                param_values.push(Box::new(name.clone()));
                let value_placeholders = regular_values
                    .iter()
                    .map(|v| {
                        let pv = next_param(&mut param_idx);
                        param_values.push(Box::new(v.clone()));
                        pv
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                subclauses.push(format!(
                    "EXISTS (SELECT 1 FROM {table} ti WHERE ti.session_uuid = s.session_uuid AND ti.name = {pn} COLLATE NOCASE AND ti.value COLLATE NOCASE IN ({value_placeholders}))"
                ));
            }
            if subclauses.len() == 1 {
                base_conditions.push(subclauses.remove(0));
            } else if !subclauses.is_empty() {
                base_conditions.push(format!("({})", subclauses.join(" OR ")));
            }
        }
    }

    let base_where = format!("WHERE {}", base_conditions.join(" AND "));
    let mut search_mode = "none".to_string();
    let mut search_cte = String::new();
    let mut filtered_from = "SELECT b.*, NULL AS match_log_id FROM base_sessions b".to_string();
    let is_recognition_filter = matches!(filter, "low_recog" | "zero_recog");
    let search_row_filter = match filter {
        "genai" => {
            " AND (i.main_interaction_type = 'GenerativeAI' OR i.all_interaction_types LIKE '%GenerativeAI%')".to_string()
        }
        "low_recog" => format!(
            " AND i.recognition_quality > 0 \
              AND i.recognition_quality < {low_recog_threshold} \
              AND COALESCE(i.recognition_type, '') != 'GenerativeAI' \
              AND COALESCE(i.main_interaction_type, '') != 'GenerativeAI'"
        ),
        "zero_recog" => {
            " AND i.recognition_quality = 0 \
              AND COALESCE(i.recognition_type, '') != '' \
              AND COALESCE(i.recognition_type, '') != 'GenerativeAI' \
              AND COALESCE(i.main_interaction_type, '') != 'GenerativeAI'".to_string()
        }
        _ => String::new(),
    };
    let search_row_filter = search_row_filter.as_str();
    let feedback_score_filter = match filter {
        "neg_feedback" => {
            "AND (fb.feedback_info LIKE '%\"score\": -1%' OR fb.feedback_info LIKE '%\"score\":-1%')"
        }
        "pos_feedback" => {
            "AND (fb.feedback_info LIKE '%\"score\": 1%' OR fb.feedback_info LIKE '%\"score\":1%') \
             AND fb.feedback_info NOT LIKE '%\"score\": -1%' \
             AND fb.feedback_info NOT LIKE '%\"score\":-1%'"
        }
        // Either thumb — the union of the two above, so a rating that counts
        // as one of them is never missing from "any".
        "any_feedback" => {
            "AND (fb.feedback_info LIKE '%\"score\": -1%' OR fb.feedback_info LIKE '%\"score\":-1%' \
              OR fb.feedback_info LIKE '%\"score\": 1%' OR fb.feedback_info LIKE '%\"score\":1%')"
        }
        _ => "",
    };
    // `MATERIALIZED` is load-bearing, not a hint that might help.
    //
    // This relation is a constant — nothing in it correlates with the query
    // that joins to it — but SQLite is free to inline a CTE, and with a search
    // term present it did: the plan drove from `SCAN interactions_fts` and
    // recomputed the *whole* feedback-origin relation once per matching row,
    // JSON-parsing scalar function and correlated subquery included. A term
    // matching n rows against m feedback sessions therefore cost n × m instead
    // of n + m, which on a real database is not slow, it is unfinishable — the
    // conversations list simply never came back.
    //
    // Without a search term the planner already chose to materialize it, which
    // is why the pill alone was fast and the pill *plus* a query hung.
    // `CROSS JOIN` pins the order — from the conversations the pill admits
    // (`idx_summary_neg_first` and friends) into their rating rows
    // (`idx_feedback_rows`). Left free, the planner preferred to walk every
    // rating row in the database, both thumbs, and look each conversation up:
    // 6.7 s → 10.5 s cold for the thumbs-down pill on 90 days.
    let by_rating = feedback_rows_hint(conn);
    let feedback_origins_cte = if is_feedback_filter {
        format!(
            ", feedback_origins AS MATERIALIZED (\
                SELECT \
                    fb.session_uuid, \
                    COALESCE(origin.log_id, (\
                        SELECT prev.log_id \
                        FROM interactions prev \
                        WHERE prev.session_uuid = fb.session_uuid \
                          AND prev.log_id < fb.log_id \
                          AND COALESCE(prev.output_text, '') != '' \
                          AND COALESCE(prev.main_interaction_type, '') != 'Feedback' \
                        ORDER BY prev.log_id DESC \
                        LIMIT 1\
                    ), fb.log_id) AS match_log_id \
                FROM base_sessions b \
                CROSS JOIN interactions fb{by_rating} ON fb.session_uuid = b.session_uuid \
                LEFT JOIN interactions origin \
                  ON origin.session_uuid = fb.session_uuid \
                 AND origin.interaction_uuid = feedback_origin(fb.feedback_info) \
                WHERE fb.feedback_info != ''{fb_range} {feedback_score_filter}\
            )"
        )
    } else {
        String::new()
    };
    let recognition_matches_cte = if is_recognition_filter {
        format!(
            ", recognition_matches AS (\
                SELECT i.session_uuid, i.log_id AS match_log_id \
                FROM interactions i \
                JOIN base_sessions b ON b.session_uuid = i.session_uuid \
                WHERE 1 = 1{i_range}{search_row_filter}\
            )"
        )
    } else {
        String::new()
    };

    // With a feedback filter the search is deliberately narrowed to the rows the
    // feedback was *about* — "thumbs-down on answers mentioning X" — and that
    // narrowing used to be a JOIN against the `feedback_origins` CTE.
    //
    // A JOIN made the restriction the *inner loop* of the search: the plan drove
    // from the FTS match and did a full `SCAN fo` for each row it produced, so a
    // term matching n rows against m feedback origins cost n × m. As an `IN`,
    // SQLite builds one ephemeral index over the origins and probes it per row,
    // which is n log m — and the join order stops mattering.
    //
    // Collapsing duplicates is a bonus rather than a change: two thumbs on the
    // same answer used to emit that row twice, and `GROUP BY session_uuid` threw
    // the second one away again.
    const FEEDBACK_ORIGIN_ROWS: &str =
        " AND i.log_id IN (SELECT match_log_id FROM feedback_origins)";
    const FEEDBACK_ORIGIN_ENTITY_ROWS: &str =
        " AND e.log_id IN (SELECT match_log_id FROM feedback_origins)";
    let row_filter = if is_feedback_filter {
        FEEDBACK_ORIGIN_ROWS
    } else {
        search_row_filter
    };
    // `feedback_origins` is already restricted to base_sessions, so the rows the
    // `IN` admits carry that restriction with them.
    let interactions_from = if is_feedback_filter {
        "interactions i"
    } else {
        "interactions i JOIN base_sessions b ON b.session_uuid = i.session_uuid"
    };
    // Through `SEARCH_ID_INDEX` where it exists — see there for why it has to
    // be named.
    //
    // Every leaf's join order is pinned with `CROSS JOIN`: the leaf's own
    // index first, then its conversation, then `base_sessions`. That is the
    // order SQLite picks unaided when the database has statistics, so with
    // them nothing changes. Without them — a database first opened empty kept
    // none at all, see `refresh_planner_stats` — it drove from the
    // conversations in range instead and re-ran the leaf for each one: every
    // entity row in the date span, or the whole FTS match, once per
    // conversation. Seconds on a week, 20 minutes and more on 90 days. See
    // docs/search.md → "A leaf drives its own search".
    let fts_join = if index_exists(conn, SEARCH_ID_INDEX) {
        format!("interactions_fts CROSS JOIN interactions i INDEXED BY {SEARCH_ID_INDEX} ON i.log_id = interactions_fts.rowid")
    } else {
        "interactions_fts CROSS JOIN interactions i ON i.log_id = interactions_fts.rowid".to_string()
    };
    let fts_from = if is_feedback_filter {
        fts_join
    } else {
        format!("{fts_join} CROSS JOIN base_sessions b ON b.session_uuid = i.session_uuid")
    };
    let fts_from = fts_from.as_str();
    // The entity table only carries a log_id, so a row-level filter (GenAI, low
    // recognition) needs the interaction row joined back in to be applied.
    // Pinned like `fts_from`, and this is the leaf it mattered most for:
    // `entity_index` has no index on `session_uuid`, so driven from the
    // conversations it was a range scan of the whole span per conversation.
    let entity_from = if is_feedback_filter {
        "entity_index e".to_string()
    } else if row_filter.is_empty() {
        "entity_index e CROSS JOIN base_sessions b ON b.session_uuid = e.session_uuid".to_string()
    } else {
        "entity_index e CROSS JOIN interactions i ON i.log_id = e.log_id \
         CROSS JOIN base_sessions b ON b.session_uuid = e.session_uuid"
            .to_string()
    };
    let entity_row_filter = if is_feedback_filter {
        FEEDBACK_ORIGIN_ENTITY_ROWS
    } else {
        row_filter
    };

    let search_entities =
        args.query_entities.unwrap_or(false) && table_exists(conn, "entity_index");
    let ctx = SearchCtx {
        fts_available: table_exists(conn, "interactions_fts"),
        entity_available: table_exists(conn, "entity_index"),
        context_available: table_exists(conn, "context_index"),
        metadata_available: table_exists(conn, "metadata_index"),
        // "none" is both message toggles off, which is only meaningful
        // alongside the entity toggle. With nothing selected at all, search the
        // text — an empty result set would read as "no matches" rather than
        // "you turned it all off".
        text_scope: match query_scope.as_str() {
            "none" if search_entities => None,
            "user" => Some("user"),
            "bot" => Some("bot"),
            _ => Some("both"),
        },
        search_entities,
        query_regex,
        fts_from,
        interactions_from,
        entity_from: entity_from.as_str(),
        row_filter,
        entity_row_filter,
        fts_range: fts_range.as_str(),
        i_range: i_range.as_str(),
        e_range: e_range.as_str(),
        rated_answers: is_feedback_filter,
    };

    let expr = parse_search_expr(&query, query_regex);
    let mut compiler = ExprSql::new(ctx, param_idx, param_values);
    let compiled = match &expr {
        Some(e) => {
            let (root, negated) = compiler.compile(e)?;
            // A negation at the very top has nothing to subtract from yet, so
            // here is where it becomes a relation: every conversation the other
            // filters admit, minus the ones it matched.
            Some(if negated {
                compiler.complement(root)
            } else {
                root
            })
        }
        None => None,
    };
    // The functions close over one vector each, indexed by position, because
    // `create_scalar_function` keys on **(name, arity)**: a closure per leaf
    // would silently overwrite its predecessor and every leaf would end up
    // searching for the last one. `cai_id_hit` learned this when one query
    // string first carried several ids; `cai_regexp` inherits it now that an
    // expression can hold two regex leaves.
    compiler.register(conn);
    let (nodes, refs, modes, param_values) = compiler.finish();

    let mut match_rows: Option<String> = None;
    if let Some(root) = compiled {
        let expr = expr.as_ref().expect("compiled implies parsed");
        // The inline path *is* the old single-leaf search, so it keeps reporting
        // what it always did; anything the compiler had to build a tree for is
        // an expression, `NOT x` included — that is one leaf but not one search.
        let inline = nodes.len() == 1 && root == 0;
        search_mode = if inline && modes.len() == 1 {
            modes[0].clone()
        } else {
            "expr".to_string()
        };
        // A single un-negated leaf is spliced inline, which reproduces the SQL
        // this file emitted before expressions existed, statement-cache key and
        // query plan included. Every pre-existing search takes this path, so
        // "nothing changed for a plain search" is a property of the code rather
        // than of thirty tests that happen to agree.
        let body = if inline {
            format!(", search_sessions AS (\
                SELECT session_uuid, MIN(match_log_id) AS match_log_id \
                FROM ({}) \
                GROUP BY session_uuid\
            )", nodes[0])
        } else {
            let mut defs = String::new();
            for (i, sql) in nodes.iter().enumerate() {
                // `MATERIALIZED` is load-bearing wherever a node is read twice
                // — an AND reads each conjunct once for its rows and once to
                // intersect on. Inlined, SQLite would re-run that leaf's FTS
                // match per row of the other side: the same n × m shape that
                // made `feedback_origins` unfinishable.
                let hint = if refs[i] > 1 || i == root {
                    " AS MATERIALIZED ("
                } else {
                    " AS ("
                };
                defs.push_str(&format!(", {}{}{})", ExprSql::node_name(i), hint, sql));
            }
            format!("{defs}, search_sessions AS (\
                SELECT session_uuid, MIN(match_log_id) AS match_log_id \
                FROM {} \
                GROUP BY session_uuid\
            )", ExprSql::node_name(root))
        };
        // Only a positive leaf can point at a particular interaction; "this
        // conversation never says X" is not a turn. With none, the search
        // narrows conversations and nothing else, which is exactly what
        // `match_rows: None` states.
        match_rows = if expr.has_positive_leaf_in(is_feedback_filter) {
            Some(if inline {
                nodes[0].clone()
            } else {
                format!(
                    "SELECT session_uuid, match_log_id FROM {}",
                    ExprSql::node_name(root)
                )
            })
        } else if is_feedback_filter {
            // Nothing in the expression points at a turn — a context chip, a
            // negation — but the pill still does: the rated answers are the
            // matching turns, exactly as with the pill alone. The callers join
            // this to the conversations the search kept.
            Some("SELECT session_uuid, match_log_id FROM feedback_origins".to_string())
        } else {
            None
        };
        search_cte = format!("{feedback_origins_cte}{body}");
        filtered_from =
            "SELECT b.*, ss.match_log_id FROM base_sessions b JOIN search_sessions ss ON ss.session_uuid = b.session_uuid".to_string();
    } else if is_feedback_filter {
        // The answers the thumbs were about are exactly the matching turns.
        match_rows = Some("SELECT session_uuid, match_log_id FROM feedback_origins".to_string());
        search_cte = format!(
            "{feedback_origins_cte}, feedback_sessions AS (\
                SELECT session_uuid, MIN(match_log_id) AS match_log_id \
                FROM feedback_origins \
                GROUP BY session_uuid\
            )"
        );
        filtered_from =
            "SELECT b.*, fs.match_log_id FROM base_sessions b JOIN feedback_sessions fs ON fs.session_uuid = b.session_uuid".to_string();
    } else if is_recognition_filter {
        match_rows =
            Some("SELECT session_uuid, match_log_id FROM recognition_matches".to_string());
        search_cte = format!(
            "{recognition_matches_cte}, recognition_sessions AS (\
                SELECT session_uuid, MIN(match_log_id) AS match_log_id \
                FROM recognition_matches \
                GROUP BY session_uuid\
            )"
        );
        filtered_from =
            "SELECT b.*, rs.match_log_id FROM base_sessions b JOIN recognition_sessions rs ON rs.session_uuid = b.session_uuid".to_string();
    }
    Ok(SessionFilterQuery {
        base_where,
        search_cte,
        filtered_from,
        match_rows,
        param_values,
        search_mode,
    })
}

/// The one page of sessions the list actually renders, built on top of whatever
/// [`build_session_filter_query`] resolved the filters and search to.
///
/// Split out of [`get_sessions`] so the perf harness can time the query the app
/// really runs. Timing `SELECT COUNT(*) FROM filtered_sessions` instead is
/// misleading by a wide margin: the count never has to sort, and it touches
/// `filtered_sessions` once where this touches it twice.
fn sessions_page_sql(fq: &SessionFilterQuery, p_limit: &str, p_offset: &str) -> String {
    format!(
        r#"WITH
base_sessions AS (
    SELECT s.*
    FROM session_summary s
	    {base_where}
	)
	{search_cte},
filtered_sessions AS (
    {filtered_from}
),
total AS (
    SELECT COUNT(*) AS total_count FROM filtered_sessions
),
page_rows AS (
    SELECT *
    FROM filtered_sessions
    ORDER BY first_ts DESC
    LIMIT {p_limit} OFFSET {p_offset}
)
SELECT
    p.session_uuid,
    p.first_ts,
    p.last_ts,
    p.interaction_count,
    p.has_gen_ai,
    p.culture,
    COALESCE(NULLIF((
        SELECT i_match.interaction_value
        FROM interactions i_match
        WHERE i_match.session_uuid = p.session_uuid
          AND i_match.log_id <= p.match_log_id
          AND i_match.interaction_value != ''
          AND i_match.interaction_value NOT LIKE '#%#'
          AND LOWER(i_match.interaction_value) != 'continue'
          AND COALESCE(i_match.main_interaction_type, '') NOT IN ('Event', 'LinkClick')
        ORDER BY i_match.log_id DESC
        LIMIT 1
    ), ''), p.first_user_message) AS user_message_preview,
    p.has_neg_feedback,
    p.has_pos_feedback,
    p.contexts_snapshot,
    t.total_count
FROM total t
LEFT JOIN page_rows p ON 1 = 1
ORDER BY p.first_ts DESC"#,
        base_where = fq.base_where.as_str(),
        search_cte = fq.search_cte.as_str(),
        filtered_from = fq.filtered_from.as_str(),
    )
}

#[tauri::command]
async fn get_sessions(
    db_state: State<'_, SharedDbState>,
    args: GetSessionsArgs,
) -> Result<SessionsPage, String> {
    let db = db_state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let started = Instant::now();
        let state = db.lock().map_err(|e| e.to_string())?;
        let conn = state.conn.as_ref().ok_or("No database open.")?;

        let page = args.page.unwrap_or(1).max(1);
        let limit = 50i64;
        let offset = (page - 1) * limit;

        let mut filter_query = build_session_filter_query(conn, &args)?;

        filter_query.param_values.push(Box::new(limit));
        filter_query.param_values.push(Box::new(offset));
        let p_limit = format!("?{}", filter_query.param_values.len() - 1);
        let p_offset = format!("?{}", filter_query.param_values.len());
        let params_ref: Vec<&dyn ToSql> = filter_query
            .param_values
            .iter()
            .map(|b| b.as_ref())
            .collect();
        let sql = sessions_page_sql(&filter_query, &p_limit, &p_offset);

        // Cached: pagination and repeated searches with the same filter shape
        // reuse the already-compiled statement.
        let mut stmt = conn
            .prepare_cached(&sql)
            .map_err(|e| format!("Query error: {e}"))?;
        let mut rows = stmt
            .query(params_ref.as_slice())
            .map_err(|e| format!("Query error: {e}"))?;
        let mut sessions = Vec::new();
        let mut total = 0i64;
        while let Some(row) = rows.next().map_err(|e| format!("Query error: {e}"))? {
            total = row.get::<_, i64>(10).unwrap_or(0);
            let session_uuid = row
                .get::<_, Option<String>>(0)
                .unwrap_or(None)
                .unwrap_or_default();
            if session_uuid.is_empty() {
                continue;
            }
            sessions.push(SessionSummary {
                session_uuid,
                first_ts: row
                    .get::<_, Option<String>>(1)
                    .unwrap_or(None)
                    .unwrap_or_default(),
                last_ts: row
                    .get::<_, Option<String>>(2)
                    .unwrap_or(None)
                    .unwrap_or_default(),
                interaction_count: row.get::<_, Option<i64>>(3).unwrap_or(None).unwrap_or(0),
                has_gen_ai: row.get::<_, Option<i64>>(4).unwrap_or(None).unwrap_or(0) == 1,
                culture: row
                    .get::<_, Option<String>>(5)
                    .unwrap_or(None)
                    .unwrap_or_default(),
                user_message_preview: row
                    .get::<_, Option<String>>(6)
                    .unwrap_or(None)
                    .unwrap_or_default(),
                has_neg_feedback: row.get::<_, Option<i64>>(7).unwrap_or(None).unwrap_or(0) == 1,
                has_pos_feedback: row.get::<_, Option<i64>>(8).unwrap_or(None).unwrap_or(0) == 1,
                contexts: row
                    .get::<_, Option<String>>(9)
                    .unwrap_or(None)
                    .unwrap_or_default(),
            });
        }

        Ok(SessionsPage {
            sessions,
            total,
            page,
            timing_ms: started.elapsed().as_millis() as i64,
            search_mode: filter_query.search_mode.clone(),
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

// ── Insights: aggregates over the current conversation search result ───────
//
// The Conversations view answers "which conversations match?" one page at a
// time. Insights answers "what is in all of them?" — the same result set, read
// as distributions rather than as rows.
//
// It is the *same* `GetSessionsArgs` `get_sessions` takes, so what the charts
// describe is exactly what the sidebar is listing; there is no second notion of
// "the current results" that could drift from the one on screen.

/// How many values one context/metadata key contributes before the tail is
/// folded into "Other".
///
/// Deliberately smaller than `TAG_VALUES_PER_NAME` (which feeds a filter list
/// the user scrolls): a chart with 40 bars communicates nothing, and the
/// renderer needs a real "Other" slice to keep the percentages honest.
const INSIGHT_TAG_VALUES_PER_NAME: i64 = 12;

/// The cap on every "top N" list (entities, Articles, Dialogs, opening
/// questions). One more than fits comfortably on screen, so the renderer can
/// tell "this is the whole list" from "this is the head of a longer one".
const INSIGHT_TOP_N: i64 = 15;

/// One bar, slice or cell: a label and the number behind it.
///
/// `extra` carries a second number where a series legitimately has two — a
#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
struct InsightBucket {
    label: String,
    count: i64,
}

impl InsightBucket {
    fn new(label: impl Into<String>, count: i64) -> Self {
        Self { label: label.into(), count }
    }
}

/// One UTC day, and what each of its 24 UTC hours held.
///
/// The Volume section's three charts — per day, by hour, and the day × hour
/// heatmap — are all folds of this one table, and the renderer performs them
/// *after* shifting each bucket into the display timezone. That is the whole
/// reason it crosses the bridge in this shape rather than as three finished
/// series: SQLite here has no IANA timezone support (only `'utc'` and
/// `'localtime'`, and `'localtime'` is the host's zone rather than the chosen
/// one), and a fixed `±HH:MM` offset is wrong across a DST boundary for exactly
/// the multi-week ranges these charts exist for.
///
/// A day of 24 numbers rather than 24 `(day, hour)` objects: a year is 366
/// entries and ~40 KB, an order of magnitude less than the dashboard copy
/// already puts on the clipboard, where one object per hour would repeat the
/// date 8,784 times.
#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
struct InsightDayHours {
    day: String,
    hours: Vec<i64>,
}

/// One context or metadata key, with the values it took across the result set.
///
/// `with_key` is what makes the percentages readable: a value's share is of the
/// sessions that carry the key *at all*, not of the whole result — those are
/// very different numbers for a key only a tenth of conversations ever set, and
/// showing the second one makes every value look negligible. `session_count -
/// with_key` is the "not set" remainder, which the renderer states rather than
/// leaving as an unexplained gap.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InsightTagGroup {
    name: String,
    with_key: i64,
    distinct_values: i64,
    values: Vec<InsightBucket>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ConversationInsights {
    /// Echoed back so the renderer cannot draw one unit and label the other.
    unit: String,
    /// Rows in `insight_matches` — the matching turns. Zero in conversations
    /// mode, where the table is never built.
    matched_interactions: i64,
    /// Whether anything actually singled out particular turns. With no query
    /// and no pill every interaction of every matched conversation is a match,
    /// and the labelling must stop saying "matching".
    matches_are_narrowed: bool,
    /// The conversations in the result set — in interactions mode, the ones the
    /// matching turns came from.
    session_count: i64,
    /// Every interaction in those conversations, whether or not it matched.
    interaction_count: i64,
    first_ts: String,
    last_ts: String,
    median_interactions: i64,
    genai_sessions: i64,
    pos_feedback_sessions: i64,
    neg_feedback_sessions: i64,
    /// Conversations carrying a thumbs up **and** a thumbs down.
    ///
    /// Without it the feedback split is not a part-to-whole at all: the two
    /// flags are independent, so "no feedback" cannot be derived by subtracting
    /// them, and a stacked bar built that way over-counts the overlap and
    /// under-counts the remainder.
    mixed_feedback_sessions: i64,
    /// Answers in this reading — every answered turn of the matched
    /// conversations, or the matching answered turns. See `IS_ANSWER_ROW`.
    /// The dashboard's "interactions" figure: the bot's own events, the rating
    /// rows and link clicks are not interactions anyone reports. Always read.
    answer_count: i64,
    /// Of those, the answers some rating points at. `None` when the Quality
    /// section was not read — which is not the same answer as "nobody rated".
    rated_answers: Option<i64>,
    /// Of those, the ones whose every rating is a thumbs up. Read with Quality.
    positive_answers: Option<i64>,
    /// Typed questions — every row *How the answer was found* counts. Read
    /// with Quality, like the two below.
    typed_questions: Option<i64>,
    /// Of those, the ones GenAI answered: the chart's GenerativeAI bar, and the
    /// GenAI tile's numerator.
    genai_answers: Option<i64>,
    zero_recog_sessions: i64,
    low_recog_sessions: i64,
    low_recog_threshold: i64,
    /// Per UTC day, per UTC hour. The renderer folds this into the day series,
    /// the hour histogram and the heatmap, in the display timezone — see
    /// [`InsightDayHours`].
    day_hours: Vec<InsightDayHours>,
    length_buckets: Vec<InsightBucket>,
    recognition_bands: Vec<InsightBucket>,
    cultures: Vec<InsightBucket>,
    recognition_types: Vec<InsightBucket>,
    dialog_status: Vec<InsightBucket>,
    contexts: Vec<InsightTagGroup>,
    metadata: Vec<InsightTagGroup>,
    entities: Vec<InsightBucket>,
    articles: Vec<InsightBucket>,
    dialog_nodes: Vec<InsightBucket>,
    dialogs: Vec<InsightBucket>,
    first_messages: Vec<InsightBucket>,
    search_mode: String,
    /// Which sections this payload actually holds — see `InsightSections`.
    sections: InsightSectionsOut,
    /// Whether the result set was already resolved and simply reused.
    scope_reused: bool,
    timing_ms: i64,
}

/// The echo of [`InsightSections`]. A separate type only because the input is
/// `Deserialize` and this is `Serialize`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InsightSectionsOut {
    volume: bool,
    quality: bool,
    content: bool,
}

/// What one bar on the dashboard counts.
///
/// The charts started out counting conversations, which is the right default —
/// it is what the session list beside them shows. But a conversation is eight
/// turns and a search usually matches one of them, so "at what hour?" was
/// really answering "at what hour did conversations *containing* a match
/// start?". Counting the matching turns themselves is a different, often
/// sharper question, and the two must never be confused for one another — which
/// is why the mode is echoed back in the payload and stated in every export.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum InsightUnit {
    Conversations,
    Interactions,
}

impl InsightUnit {
    fn parse(raw: Option<&str>) -> Self {
        match raw {
            Some("interactions") => InsightUnit::Interactions,
            _ => InsightUnit::Conversations,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            InsightUnit::Conversations => "conversations",
            InsightUnit::Interactions => "interactions",
        }
    }
}

/// How one interaction is classified, as `session_summary_insert_sql`
/// classifies it before aggregating per conversation.
///
/// Written out once and shared: in interactions mode the headline counters and
/// the recognition chart both need them, and two spellings of "is this turn a
/// zero-recognition turn?" is exactly how a tile and a chart on one screen come
/// to disagree about the same rows.
///
/// A GenAI answer did not come from Conversational AI Cloud recognition, so it
/// is neither a zero nor a low score — it is unscored, and is excluded from
/// both.
const IS_GENAI_ROW: &str = "(i.main_interaction_type = 'GenerativeAI' \
     OR i.all_interaction_types LIKE '%GenerativeAI%')";
const IS_ZERO_RECOG_ROW: &str = "(i.recognition_quality = 0 \
     AND COALESCE(i.recognition_type, '') != '' \
     AND i.recognition_type != 'GenerativeAI' \
     AND COALESCE(i.main_interaction_type, '') != 'GenerativeAI')";
const IS_SCORED_ROW: &str = "(i.recognition_quality > 0 \
     AND COALESCE(i.recognition_type, '') != 'GenerativeAI' \
     AND COALESCE(i.main_interaction_type, '') != 'GenerativeAI')";

/// A turn the bot answered, which is what a rating can be about — and what
/// this app counts as an interaction everywhere it shows one.
///
/// Written as what is *not* an answer rather than a list of what is, so a type
/// this app has not met yet counts rather than silently vanishing. In the
/// Interaction Log a rating is never stored on the answer: it is an
/// interaction of its own (`Feedback`) pointing back at the answer through
/// `originatingInteractionId`. `Event` rows are the bot's own prompts — the
/// greeting, and `show_feedback` asking for the rating — and `LinkClick` is a
/// click, not a question. Counting any of them would put the ratings, and the
/// prompts asking for them, in the denominator of "how many answers were rated".
const IS_ANSWER_ROW: &str = answer_row!("i");

/// The matching interactions, one row each.
///
/// `log_id` is the primary key rather than `(log_id, session_uuid)`: an
/// interaction belongs to exactly one conversation, and several OR groups of
/// one search can match the same row — `INSERT OR IGNORE` then dedupes it
/// instead of counting it twice.
const INSIGHT_DROP_TEMP: &str = "\
DROP TABLE IF EXISTS temp.insight_sessions;\
DROP TABLE IF EXISTS temp.insight_matches;\
DROP TABLE IF EXISTS temp.insight_weights;\
DROP TABLE IF EXISTS temp.insight_segment_stats;\
DROP TABLE IF EXISTS temp.insight_ratings;\
DROP TABLE IF EXISTS temp.insight_compare_split;\
DROP TABLE IF EXISTS temp.insight_compare_hits;";

/// A turn that carries a thumbs rating at all, and one that carries a positive
/// one.
///
/// Spelled exactly as `session_summary_insert_sql` spells them, including the
/// two forms of the JSON separator that CM.com emits and the `NOT LIKE` guard
/// that stops a blob holding both ratings counting as positive. Two readings of
/// "did anyone rate this turn?" is how the Segments table and the Feedback card
/// would come to disagree about the same rows.
///
/// Per *turn*, where `session_summary` folds them into per-conversation flags:
/// the Segments table counts the ratings themselves, which is the number the
/// portal reports and the reason a conversation-level flag will not do.
const FEEDBACK_ROW: &str = "(i.feedback_info LIKE '%\"score\": 1%' \
     OR i.feedback_info LIKE '%\"score\":1%' \
     OR i.feedback_info LIKE '%\"score\": -1%' \
     OR i.feedback_info LIKE '%\"score\":-1%')";
/// The interaction a rating row is about: the one it names, else itself.
const FEEDBACK_ORIGIN_UUID: &str = "COALESCE(CASE WHEN json_valid(i.feedback_info) THEN \
     json_extract(i.feedback_info, '$.originatingInteractionId') END, i.interaction_uuid)";
const FEEDBACK_POS_ROW: &str = "((i.feedback_info LIKE '%\"score\": 1%' \
     OR i.feedback_info LIKE '%\"score\":1%') \
     AND i.feedback_info NOT LIKE '%\"score\": -1%' \
     AND i.feedback_info NOT LIKE '%\"score\":-1%')";

/// What one conversation is worth to a chart keyed by conversation: 1, or the
/// number of its turns that matched.
///
/// A table of its own rather than a column on `insight_sessions`, and the
/// narrowness is the entire point. The tag joins read this weight once per
/// joined row — half a million times on a real database — and reading a column
/// off `insight_sessions` means decoding a ten-column record whose widest field
/// is the conversation's opening message. Measured on 120k interactions: 421 ms
/// per tag table against 357 ms, for the same answer.
const INSIGHT_WEIGHT_TABLE: &str = "\
DROP TABLE IF EXISTS temp.insight_weights;\
CREATE TEMP TABLE insight_weights (\
    session_uuid TEXT PRIMARY KEY,\
    n            INTEGER NOT NULL\
);";

const INSIGHT_MATCH_TABLE: &str = "\
DROP TABLE IF EXISTS temp.insight_matches;\
CREATE TEMP TABLE insight_matches (\
    log_id       INTEGER PRIMARY KEY,\
    session_uuid TEXT NOT NULL\
);\
CREATE INDEX temp.idx_insight_match_session ON insight_matches(session_uuid);";

/// Every aggregate below reads this table, never `filtered_sessions`.
///
/// The filter query is genuinely expensive — an FTS match, an entity scan, a
/// materialized feedback relation — and there are ~15 aggregates. Running them
/// against the CTE would re-derive the result set once per chart. Resolving it
/// **once** into a temp table turns every chart into a join against a small
/// indexed relation, and makes each query readable on its own.
const INSIGHT_TEMP_TABLE: &str = "\
DROP TABLE IF EXISTS temp.insight_sessions;\
CREATE TEMP TABLE insight_sessions (\
    session_uuid                     TEXT PRIMARY KEY,\
    first_ts                         TEXT NOT NULL,\
    interaction_count                INTEGER NOT NULL DEFAULT 0,\
    culture                          TEXT NOT NULL DEFAULT '',\
    first_user_message               TEXT NOT NULL DEFAULT '',\
    has_gen_ai                       INTEGER NOT NULL DEFAULT 0,\
    has_neg_feedback                 INTEGER NOT NULL DEFAULT 0,\
    has_pos_feedback                 INTEGER NOT NULL DEFAULT 0,\
    has_zero_recog                   INTEGER NOT NULL DEFAULT 0,\
    min_positive_recognition_quality REAL NOT NULL DEFAULT 0\
);";

/// Read a `(kind, label, count)` aggregate into one bucket list per kind.
///
/// Exists so two charts over the same JSON column can share a single pass: the
/// query ranks within each kind and this splits the ranked rows apart again.
fn insight_split_buckets(
    conn: &Connection,
    sql: &str,
    params: &[&dyn ToSql],
    fallback: &str,
) -> Result<BTreeMap<i64, Vec<InsightBucket>>, String> {
    let mut stmt = conn
        .prepare(sql)
        .map_err(insight_err)?;
    let rows = stmt
        .query_map(params, |row| {
            let kind: i64 = row.get(0)?;
            let label: Option<String> = row.get(1)?;
            let count: i64 = row.get(2)?;
            Ok((kind, label, count))
        })
        .map_err(insight_err)?;
    let mut out: BTreeMap<i64, Vec<InsightBucket>> = BTreeMap::new();
    for row in rows {
        let (kind, label, count) = row.map_err(insight_err)?;
        let label = label.unwrap_or_default();
        let label = if label.trim().is_empty() { fallback.to_string() } else { label };
        out.entry(kind).or_default().push(InsightBucket::new(label, count));
    }
    Ok(out)
}

/// Read a `(label, count)` aggregate into buckets.
///
/// Every chart query below has this shape, so it is written once. A NULL or
/// empty label becomes `fallback` rather than an unlabelled bar.
fn insight_buckets(
    conn: &Connection,
    sql: &str,
    params: &[&dyn ToSql],
    fallback: &str,
) -> Result<Vec<InsightBucket>, String> {
    let mut stmt = conn
        .prepare(sql)
        .map_err(insight_err)?;
    let rows = stmt
        .query_map(params, |row| {
            let label: Option<String> = row.get(0)?;
            let count: i64 = row.get(1)?;
            Ok((label.unwrap_or_default(), count))
        })
        .map_err(insight_err)?;
    let mut out = Vec::new();
    for row in rows {
        let (label, count) = row.map_err(insight_err)?;
        let label = if label.trim().is_empty() { fallback.to_string() } else { label };
        out.push(InsightBucket::new(label, count));
    }
    Ok(out)
}

/// Per-key coverage and the top values of each, for one tag table.
///
/// `context_index` and `metadata_index` are keyed by conversation, not by
/// interaction — there is no per-turn context to count — so both readings join
/// the same relation and differ only in what a conversation is worth.
/// `insight_weights.n` carries that weight: 1 per conversation, or the
/// number of its turns that matched.
///
/// **Weighting is what keeps the interactions reading affordable.** Joining
/// `insight_matches` (one row per matching turn) to a table keyed by session
/// multiplies the join by each conversation's length before the `DISTINCT`
/// collapses it back down — measured at 2.1 s per table on a 120k-interaction
/// database, against 0.34 s for the identical answer in conversations mode.
/// Summing a weight over the session set gives the same numbers over a join an
/// order of magnitude smaller.
///
/// It also removes the `DISTINCT` from the values query outright: `(name,
/// value, session_uuid)` is the tag table's primary key, so a conversation
/// appears at most once per value and `SUM(n)` cannot double count.
/// The per-name total still needs one, because a conversation whose context
/// changed mid-way legitimately carries two values of the same key.
fn insight_tag_groups(
    conn: &Connection,
    table: &str,
    wanted: Option<&str>,
) -> Result<Vec<InsightTagGroup>, String> {
    // How many conversations (or matching turns) set each key at all, counting
    // a conversation once however many values of that key it carried.
    //
    // The inner `GROUP BY (name, session)` is what does the counting-once, and
    // it is deliberately a GROUP BY rather than the `SELECT DISTINCT` it reads
    // like: `idx_ctx_name_session` is `(name, session_uuid)`, so grouping in
    // that order is a covering-index scan with nothing to sort, where the
    // DISTINCT form built a temp b-tree over the whole join.
    // `MAX(n)` is the session's own weight — every row of the group is
    // the same conversation, so any of them would do.
    let mut totals: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    {
        let mut stmt = conn
            .prepare(&format!(
                "SELECT name, SUM(n) FROM (\
                   SELECT t.name AS name, MAX(s.n) AS n \
                   FROM insight_weights s JOIN {table} t \
                     ON t.session_uuid = s.session_uuid \
                   GROUP BY t.name, t.session_uuid\
                 ) GROUP BY name"
            ))
            .map_err(insight_err)?;
        let rows = stmt
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))
            .map_err(insight_err)?;
        for row in rows {
            let (name, with_key) = row.map_err(insight_err)?;
            if name.trim().is_empty() {
                continue;
            }
            totals.insert(name, (with_key, 0));
        }
    }

    // How many distinct values each key has — what the picker shows, and what
    // the chart note counts as folded away.
    //
    // Deliberately a nested `GROUP BY t.name, t.value` and then a count of the
    // groups, rather than the `COUNT(DISTINCT t.value)` it reads as. The tag
    // table's primary key is `(name, value, session_uuid)`, so grouping in that
    // order is an ordered walk of a covering index with nothing to sort, where
    // `COUNT(DISTINCT)` builds a temp b-tree per key: 101 ms against 316 ms on
    // a 120k-interaction database, for the same numbers.
    {
        let mut stmt = conn
            .prepare(&format!(
                "SELECT name, COUNT(*) FROM (\
                   SELECT t.name AS name, t.value AS value \
                   FROM insight_weights s JOIN {table} t \
                     ON t.session_uuid = s.session_uuid \
                   GROUP BY t.name, t.value\
                 ) GROUP BY name"
            ))
            .map_err(insight_err)?;
        let rows = stmt
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))
            .map_err(insight_err)?;
        for row in rows {
            let (name, distinct) = row.map_err(insight_err)?;
            if let Some(entry) = totals.get_mut(&name) {
                entry.1 = distinct;
            }
        }
    }

    let mut out: Vec<InsightTagGroup> = totals
        .into_iter()
        .map(|(name, (with_key, distinct_values))| InsightTagGroup {
            name,
            with_key,
            distinct_values,
            values: Vec::new(),
        })
        .collect();
    // Most-covering key first: that is the one worth opening on, and it saves
    // the renderer from re-deciding the same order.
    out.sort_by(|a, b| b.with_key.cmp(&a.with_key).then_with(|| a.name.cmp(&b.name)));

    // Only one key is charted at a time, so only one key's values are read.
    //
    // Reading all of them cost a second full scan of the join and returned ~40
    // keys × 12 values per table to draw one chart — measured at 150 ms per
    // table on a 120k-interaction database, against 23 ms for a single key,
    // which `idx_ctx_name_session` turns into a range scan. It also stops the
    // cost growing with a customer's key count. The renderer asks for another
    // key through `get_insight_tag_values` and caches what comes back.
    let selected = wanted
        .filter(|w| out.iter().any(|g| g.name == *w))
        .map(|w| w.to_string())
        .or_else(|| out.first().map(|g| g.name.clone()));
    if let Some(name) = selected {
        let values = insight_tag_values(conn, table, &name)?;
        if let Some(group) = out.iter_mut().find(|g| g.name == name) {
            group.values = values;
        }
    }
    Ok(out)
}

/// The top values of one tag key, capped so a key with thousands of values
/// cannot produce a chart nobody can read.
fn insight_tag_values(
    conn: &Connection,
    table: &str,
    name: &str,
) -> Result<Vec<InsightBucket>, String> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT t.value, SUM(s.n) AS n \
             FROM insight_weights s JOIN {table} t \
               ON t.session_uuid = s.session_uuid \
             WHERE t.name = ?1 \
             GROUP BY t.value \
             ORDER BY n DESC, t.value ASC \
             LIMIT {INSIGHT_TAG_VALUES_PER_NAME}"
        ))
        .map_err(insight_err)?;
    let rows = stmt
        .query_map(params![name], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .map_err(insight_err)?;
    let mut out = Vec::new();
    for row in rows {
        let (value, count) = row.map_err(insight_err)?;
        // An empty value is a real state — "set, with no value" — and is
        // distinct from the key being absent. The filter chips spell it the
        // same way; a blank bar would just look like a rendering fault.
        let label = if value.is_empty() { "(empty)".to_string() } else { value };
        out.push(InsightBucket::new(label, count));
    }
    Ok(out)
}

// ── Segments ─────────────────────────────────────────────────────────────────
//
// The dashboard answers "what is in this result set?" one distribution at a
// time. The Segments table answers a different question — "how do these slices
// of it compare on the same five measures?" — which is the shape of the report
// people keep rebuilding by hand in a spreadsheet: a Total row, then a block of
// rows per breakdown, every row carrying feedback volume, positive share,
// recognition rate, recognition quality and interaction count.
//
// It is deliberately **not** a chart. Five measures at four orders of magnitude
// do not share an axis, and the deliverable is a table someone pastes into a
// sheet beside last month's.

/// How many values one breakdown key contributes before the tail is folded
/// away.
///
/// Far above `INSIGHT_TAG_VALUES_PER_NAME`, and for the opposite reason: that
/// one feeds a chart, where 40 bars communicate nothing. This feeds a table
/// that is scrolled and pasted, where a missing row is a missing row.
const INSIGHT_SEGMENT_VALUES_PER_KEY: i64 = 50;

/// Per conversation, the five measures the Segments table adds up.
///
/// A rollup table rather than a join per breakdown, and that is the whole
/// performance story here. Every breakdown is otherwise a fresh pass over
/// `interactions` — by far the largest thing in the file — once per key the
/// user ticked. Rolled up once into a narrow per-session table, each breakdown
/// becomes a join of that table against `context_index`/`metadata_index`,
/// which is the same idiom `insight_weights` exists for.
///
/// `quality_sum` rather than an average: an average cannot be re-averaged over
/// a group without its weight, and every row of this table is summed into
/// several different groups.
///
/// **One row per conversation per culture its turns were in**, not per
/// conversation: the Culture block counts each turn under the turn's own
/// culture, as the portal's report does, so a conversation that switched
/// language splits across two rows. Context and metadata still join on
/// `session_uuid` and sum every row of it, so their numbers are unchanged, and
/// `INSIGHT_SEGMENT_SUMS` counts conversations with `COUNT(DISTINCT …)` so the
/// split never counts one twice.
const INSIGHT_SEGMENT_TABLE: &str = "\
DROP TABLE IF EXISTS temp.insight_segment_stats;\
CREATE TEMP TABLE insight_segment_stats (\
    session_uuid TEXT NOT NULL,\
    culture      TEXT NOT NULL DEFAULT '',\
    contexts_id  INTEGER NOT NULL DEFAULT 0,\
    started      INTEGER NOT NULL DEFAULT 1,\
    interactions INTEGER NOT NULL DEFAULT 0,\
    feedback     INTEGER NOT NULL DEFAULT 0,\
    feedback_pos INTEGER NOT NULL DEFAULT 0,\
    recognized   INTEGER NOT NULL DEFAULT 0,\
    unrecognized INTEGER NOT NULL DEFAULT 0,\
    quality_sum  REAL NOT NULL DEFAULT 0,\
    quality_n    INTEGER NOT NULL DEFAULT 0,\
    PRIMARY KEY (session_uuid, culture, contexts_id)\
);\
CREATE INDEX temp.idx_segment_stats_ctx ON insight_segment_stats(contexts_id);\
DROP TABLE IF EXISTS temp.insight_ratings;\
CREATE TEMP TABLE insight_ratings (\
    session_uuid TEXT NOT NULL,\
    origin_uuid  TEXT NOT NULL,\
    pos          INTEGER NOT NULL,\
    PRIMARY KEY (session_uuid, origin_uuid)\
);";

/// The seven sums every segment row is made of, over `insight_segment_stats g`.
///
/// Written once because the Total row and every breakdown row must be the same
/// arithmetic — a total that is not the sum of its parts is the one failure
/// this table cannot survive.
const INSIGHT_SEGMENT_SUMS: &str = "COUNT(DISTINCT CASE WHEN g.started = 1 AND g.interactions > 0 \
                                    THEN g.session_uuid END), \
     COALESCE(SUM(g.interactions), 0), \
     COALESCE(SUM(g.feedback), 0), \
     COALESCE(SUM(g.feedback_pos), 0), \
     COALESCE(SUM(g.recognized), 0), \
     COALESCE(SUM(g.unrecognized), 0), \
     COALESCE(SUM(g.quality_sum), 0), \
     COALESCE(SUM(g.quality_n), 0)";

/// One row of the Segments table.
///
/// Counters, never percentages. The three shares the table shows are each a
/// ratio of two of these, and computing them here as well as in the renderer is
/// two spellings of one number — which is how a cell and its own column header
/// come to disagree. `qualitySum` is sent for the same reason: the renderer
/// divides it by `recognized`, and a pre-divided average could not be summed
/// into anything.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InsightSegmentRow {
    label: String,
    /// CM.com's Active Sessions: conversations that *started* in the range and
    /// had an interaction in scope — see `build_segment_stats_from`.
    sessions: i64,
    /// CM.com's "Total # of QA, (T-) Dialog, FAQClick and FAQSearch
    /// interactions" — `CM_INTERACTION_ROW`.
    interactions: i64,
    /// Answers that received feedback, one rating each: the latest.
    feedback: i64,
    /// Of those, the ones whose latest rating was positive.
    feedback_pos: i64,
    /// QA interactions answered by any means — entities, exception events,
    /// intents, GenAI/HALO. `recognized + unrecognized` is every QA
    /// interaction, the recognition rate's denominator.
    recognized: i64,
    /// QA interactions with recognition type "No Recognition".
    unrecognized: i64,
    /// `SUM(recognition_quality)` over QA recognised by Entity Recognition or
    /// an Exception Event, and QA not recognised (at 0) — intents and GenAI
    /// have no meaningful quality and are left out. The renderer divides it by
    /// `quality_n`.
    quality_sum: f64,
    quality_n: i64,
}

/// One breakdown: a key, and the rows its values produced.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InsightSegmentGroup {
    /// `"culture"`, `"context"` or `"metadata"`.
    kind: String,
    /// The key name. Empty for `culture`, which is not a key.
    name: String,
    rows: Vec<InsightSegmentRow>,
    /// Values past the cap, folded away. Stated rather than silently dropped.
    folded_values: i64,
    /// Whether any conversation carried two values of this key — which is
    /// legitimate and means the rows sum to more than the total. The renderer
    /// says so rather than leaving a table that visibly does not add up.
    overlapping: bool,
}

/// Which breakdown the renderer is asking for.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InsightSegmentBreakdown {
    kind: String,
    #[serde(default)]
    name: String,
}

/// A key the Segments picker can offer, with what it covers here.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InsightSegmentKey {
    name: String,
    /// Conversations in this result set that set the key at all.
    sessions: i64,
    /// Distinct values it takes here — a key with eight hundred is as much a
    /// dead end as one set on four conversations, and neither is visible from
    /// a name.
    distinct_values: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InsightSegments {
    total: InsightSegmentRow,
    /// `"search"` when the breakdown rows are counted over the same search as
    /// the Total, `"range"` when over the whole date range — the "Total row
    /// only" setting, and only when the search had a filter to leave out.
    rows_scope: String,
    groups: Vec<InsightSegmentGroup>,
    context_keys: Vec<InsightSegmentKey>,
    metadata_keys: Vec<InsightSegmentKey>,
    /// Distinct cultures in the result set. One culture is a fact about the
    /// database rather than a comparison, and the picker says so.
    culture_values: i64,
}

/// CM.com's interaction total: every interaction but the bot's own events,
/// link clicks and ratings — and not a Dialog an Event started (its log row
/// carries `Event` among its types). "Total # of QA, (T-) Dialog, FAQClick and
/// FAQSearch interactions" on the Management Report.
const CM_INTERACTION_ROW: &str = "(COALESCE(i.main_interaction_type, '') \
     NOT IN ('Event', 'LinkClick', 'Feedback') \
     AND NOT (i.main_interaction_type = 'Dialog' \
              AND COALESCE(i.all_interaction_types, '') LIKE '%Event%'))";

/// The latest rating of each answer — CM.com reports "one feedback item per
/// interaction – the latest one". SQLite's bare-column rule for `MAX()` takes
/// `pos` from the row holding the highest `log_id`, which is the latest rating.
/// A rating names its answer through `originatingInteractionId`; an older row
/// carries its score on the answer itself and is its own origin.
const LATEST_RATING_SELECT: &str = "SELECT i.session_uuid AS session_uuid, \
       COALESCE(CASE WHEN json_valid(i.feedback_info) THEN \
                json_extract(i.feedback_info, '$.originatingInteractionId') END, \
                i.interaction_uuid) AS origin_uuid, \
       MAX(i.log_id) AS last_log, \
       CASE WHEN (i.feedback_info LIKE '%\"score\": 1%' OR i.feedback_info LIKE '%\"score\":1%') \
             AND i.feedback_info NOT LIKE '%\"score\": -1%' \
             AND i.feedback_info NOT LIKE '%\"score\":-1%' THEN 1 ELSE 0 END AS pos";

/// The conditions that put one *interaction* in scope, beyond its conversation
/// being in the result set: the date range, and the Context filters matched
/// against the interaction's own context (`context_pairs`), not against every
/// value its conversation ever carried. That is how CM.com's dashboards count,
/// and the difference was 13% on "Channel = web" for a real week.
///
/// Placeholders are numbered from `first`, so the fragment can join a statement
/// that already has parameters. Returns `" AND …"` or an empty string.
fn interaction_scope_sql(
    args: &GetSessionsArgs,
    alias: &str,
    first: usize,
) -> (String, Vec<Box<dyn ToSql>>) {
    let mut conds: Vec<String> = Vec::new();
    let mut params: Vec<Box<dyn ToSql>> = Vec::new();
    let next = |v: Box<dyn ToSql>, params: &mut Vec<Box<dyn ToSql>>| {
        params.push(v);
        format!("?{}", first + params.len() - 1)
    };
    if let Some(df) = args.date_from.as_ref().filter(|d| !d.is_empty()) {
        let p = next(Box::new(df.clone()), &mut params);
        conds.push(format!("{alias}.timestamp_start >= {p}"));
    }
    if let Some(dt) = args.date_to.as_ref().filter(|d| !d.is_empty()) {
        let p = next(Box::new(dt.clone()), &mut params);
        conds.push(format!("{alias}.timestamp_start <= {p}"));
    }
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for f in args.context_filters.iter().flatten() {
        groups.entry(f.name.clone()).or_default().push(f.value.clone());
    }
    for (name, values) in groups {
        let mut alts: Vec<String> = Vec::new();
        let pn = next(Box::new(name.clone()), &mut params);
        // The name folds case as the value does: one export carries `nochat`
        // and `noChat` for the same thing, and CM.com counts them as one.
        let with_name = format!("SELECT blob_id FROM context_pairs WHERE name = {pn} COLLATE NOCASE");
        if values.iter().any(|v| v == "__any__") {
            alts.push(format!("{alias}.contexts_id IN ({with_name})"));
        } else {
            let regular: Vec<&String> = values
                .iter()
                .filter(|v| *v != "__not_set__" && *v != "__any__")
                .collect();
            if !regular.is_empty() {
                let ps: Vec<String> = regular
                    .iter()
                    .map(|v| next(Box::new((*v).clone()), &mut params))
                    .collect();
                alts.push(format!(
                    "{alias}.contexts_id IN ({with_name} AND value COLLATE NOCASE IN ({}))",
                    ps.join(", ")
                ));
            }
        }
        if values.iter().any(|v| v == "__not_set__") {
            alts.push(format!(
                "({alias}.contexts_id IS NULL OR {alias}.contexts_id NOT IN ({with_name}))"
            ));
        }
        if !alts.is_empty() {
            conds.push(format!("({})", alts.join(" OR ")));
        }
    }
    let sql = if conds.is_empty() {
        String::new()
    } else {
        format!(" AND {}", conds.join(" AND "))
    };
    (sql, params)
}

/// Roll the in-scope interactions of the resolved result set up into one row
/// per conversation × turn culture × context set.
///
/// One pass over the scope's interactions, however many breakdowns follow. The
/// context set is part of the key so a Context breakdown can count each
/// interaction under the value *it* carried; there are only a few sets per
/// conversation, so the table stays near the size of the session set. Every
/// measure is CM.com's definition — see `InsightSegmentRow`.
fn build_insight_segment_stats(conn: &Connection, args: &GetSessionsArgs) -> Result<(), String> {
    build_segment_stats_from(conn, args, "insight_sessions")
}

/// Every conversation with real user input that overlaps the date range, as a
/// relation shaped like `insight_sessions` — what the breakdown rows are
/// counted over when the search's filters apply to the Total row only. The
/// bounds are validated stamps, so they are written into the SQL rather than
/// threaded through as parameters beside the scope's own.
fn range_sessions_sql(args: &GetSessionsArgs) -> String {
    let mut conds = vec!["has_real_user_input = 1".to_string()];
    if let Some(df) = args.date_from.as_ref().filter(|d| is_naive_utc_stamp(d)) {
        conds.push(format!("last_ts >= '{df}'"));
    }
    if let Some(dt) = args.date_to.as_ref().filter(|d| is_naive_utc_stamp(d)) {
        conds.push(format!("first_ts <= '{dt}'"));
    }
    format!(
        "(SELECT session_uuid, culture, first_ts FROM session_summary WHERE {})",
        conds.join(" AND ")
    )
}

/// Whether anything but the date range narrows this search. With nothing, the
/// Total row and the breakdown rows are the same set either way.
fn search_is_filtered(args: &GetSessionsArgs) -> bool {
    args.query.as_ref().map_or(false, |q| !q.trim().is_empty())
        || args.filter.as_deref().map_or(false, |f| f != "all")
        || args.context_filters.as_ref().map_or(false, |f| !f.is_empty())
        || args.metadata_filters.as_ref().map_or(false, |f| !f.is_empty())
}

/// The rollup over `sessions` — `insight_sessions`, or `range_sessions_sql`.
fn build_segment_stats_from(conn: &Connection, args: &GetSessionsArgs, sessions: &str) -> Result<(), String> {
    conn.execute_batch(INSIGHT_SEGMENT_TABLE).map_err(insight_err)?;
    // Ratings are read whenever they were given — a thumb on Sunday night's
    // answer may land after midnight — and met against the answers in scope.
    conn.execute(
        &format!(
            "INSERT OR REPLACE INTO insight_ratings (session_uuid, origin_uuid, pos) \
             SELECT session_uuid, origin_uuid, pos FROM ({LATEST_RATING_SELECT} \
               FROM {sessions} s JOIN interactions i ON i.session_uuid = s.session_uuid \
               WHERE {FEEDBACK_ROW} GROUP BY i.session_uuid, origin_uuid)"
        ),
        [],
    )
    .map_err(insight_err)?;
    let (scope, params) = interaction_scope_sql(args, "i", 1);
    let refs: Vec<&dyn ToSql> = params.iter().map(|b| b.as_ref()).collect();
    // CM.com's Active Sessions count a conversation on the day it *started*
    // (19 Sep: 2,008 against 2,006 here; 15 Sep: 2,090 against 2,089), while
    // its interactions count on the day they happened. So a conversation that
    // began before the range still contributes its interactions, but is not one
    // of the range's conversations. Bounds are validated stamps, written inline.
    let mut started = Vec::new();
    if let Some(df) = args.date_from.as_ref().filter(|d| is_naive_utc_stamp(d)) {
        started.push(format!("s.first_ts >= '{df}'"));
    }
    if let Some(dt) = args.date_to.as_ref().filter(|d| is_naive_utc_stamp(d)) {
        started.push(format!("s.first_ts <= '{dt}'"));
    }
    let started = if started.is_empty() {
        "1".to_string()
    } else {
        format!("CASE WHEN {} THEN 1 ELSE 0 END", started.join(" AND "))
    };
    conn.execute(
        &format!(
            "INSERT INTO insight_segment_stats \
               (session_uuid, culture, contexts_id, started, interactions, feedback, feedback_pos, \
                recognized, unrecognized, quality_sum, quality_n) \
             SELECT s.session_uuid, \
                    COALESCE(NULLIF(i.culture, ''), s.culture) AS turn_culture, \
                    COALESCE(i.contexts_id, 0) AS ctx, \
                    {started}, \
                    COALESCE(SUM(CASE WHEN {CM_INTERACTION_ROW} THEN 1 ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN r.pos IS NOT NULL THEN 1 ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN r.pos = 1 THEN 1 ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN i.main_interaction_type = 'QA' \
                                       AND COALESCE(i.recognition_type, '') != 'No Recognition' \
                                      THEN 1 ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN i.main_interaction_type = 'QA' \
                                       AND i.recognition_type = 'No Recognition' \
                                      THEN 1 ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN i.main_interaction_type = 'QA' \
                                       AND i.recognition_type IN ('Entity Recognition', 'Exception Event', 'No Recognition') \
                                      THEN COALESCE(i.recognition_quality, 0) ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN i.main_interaction_type = 'QA' \
                                       AND i.recognition_type IN ('Entity Recognition', 'Exception Event', 'No Recognition') \
                                      THEN 1 ELSE 0 END), 0) \
             FROM {sessions} s \
             JOIN interactions i ON i.session_uuid = s.session_uuid \
             LEFT JOIN insight_ratings r \
               ON r.session_uuid = i.session_uuid AND r.origin_uuid = i.interaction_uuid \
             WHERE 1 = 1{scope} \
             GROUP BY s.session_uuid, turn_culture, ctx"
        ),
        refs.as_slice(),
    )
    .map_err(insight_err)?;
    Ok(())
}

/// Read a `(label, …sums)` query into segment rows.
fn insight_segment_rows(
    conn: &Connection,
    sql: &str,
    params: &[&dyn ToSql],
    fallback: &str,
) -> Result<Vec<InsightSegmentRow>, String> {
    let mut stmt = conn.prepare(sql).map_err(insight_err)?;
    let rows = stmt
        .query_map(params, |r| {
            Ok(InsightSegmentRow {
                label: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                sessions: r.get(1)?,
                interactions: r.get(2)?,
                feedback: r.get(3)?,
                feedback_pos: r.get(4)?,
                recognized: r.get(5)?,
                unrecognized: r.get(6)?,
                quality_sum: r.get(7)?,
                quality_n: r.get(8)?,
            })
        })
        .map_err(insight_err)?;
    let mut out = Vec::new();
    for row in rows {
        let mut row = row.map_err(insight_err)?;
        // "Set, with no value" is a real state and a different one from the key
        // being absent — the tag charts and the filter chips spell it the same
        // way, and a blank row reads as a rendering fault.
        if row.label.trim().is_empty() {
            row.label = fallback.to_string();
        }
        out.push(row);
    }
    Ok(out)
}

/// The whole result set as one row — the table's first line.
fn insight_segment_total(conn: &Connection) -> Result<InsightSegmentRow, String> {
    let rows = insight_segment_rows(
        conn,
        &format!(
            "SELECT '' AS label, {INSIGHT_SEGMENT_SUMS} FROM insight_segment_stats g"
        ),
        &[],
        "Total",
    )?;
    Ok(rows.into_iter().next().unwrap_or(InsightSegmentRow {
        label: "Total".to_string(),
        sessions: 0,
        interactions: 0,
        feedback: 0,
        feedback_pos: 0,
        recognized: 0,
        unrecognized: 0,
        quality_sum: 0.0,
        quality_n: 0,
    }))
}

/// Which context/metadata keys this result set actually has, and what they
/// cover.
///
/// The same covering-index shape `insight_tag_groups` uses — a `GROUP BY (name,
/// session)` rather than the `SELECT DISTINCT` it reads like, because
/// `idx_ctx_name_session` is `(name, session_uuid)` and grouping in that order
/// has nothing to sort.
///
/// Deliberately not `insight_tag_groups` itself: that one reads
/// `insight_weights`, which is the *unit's* weight, and the Segments table
/// always counts conversations.
fn insight_segment_keys(
    conn: &Connection,
    table: &str,
) -> Result<Vec<InsightSegmentKey>, String> {
    let mut totals: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    {
        let mut stmt = conn
            .prepare(&format!(
                "SELECT name, COUNT(*) FROM (\
                   SELECT t.name AS name, t.session_uuid \
                   FROM insight_sessions s JOIN {table} t \
                     ON t.session_uuid = s.session_uuid \
                   GROUP BY t.name, t.session_uuid\
                 ) GROUP BY name"
            ))
            .map_err(insight_err)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            .map_err(insight_err)?;
        for row in rows {
            let (name, sessions) = row.map_err(insight_err)?;
            if name.trim().is_empty() {
                continue;
            }
            totals.insert(name, (sessions, 0));
        }
    }
    {
        let mut stmt = conn
            .prepare(&format!(
                "SELECT name, COUNT(*) FROM (\
                   SELECT t.name AS name, t.value AS value \
                   FROM insight_sessions s JOIN {table} t \
                     ON t.session_uuid = s.session_uuid \
                   GROUP BY t.name, t.value\
                 ) GROUP BY name"
            ))
            .map_err(insight_err)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            .map_err(insight_err)?;
        for row in rows {
            let (name, distinct) = row.map_err(insight_err)?;
            if let Some(entry) = totals.get_mut(&name) {
                entry.1 = distinct;
            }
        }
    }
    let mut out: Vec<InsightSegmentKey> = totals
        .into_iter()
        .map(|(name, (sessions, distinct_values))| InsightSegmentKey {
            name,
            sessions,
            distinct_values,
        })
        .collect();
    out.sort_by(|a, b| b.sessions.cmp(&a.sessions).then_with(|| a.name.cmp(&b.name)));
    Ok(out)
}

/// One breakdown's rows.
fn insight_segment_group(
    conn: &Connection,
    breakdown: &InsightSegmentBreakdown,
) -> Result<InsightSegmentGroup, String> {
    let table = match breakdown.kind.as_str() {
        // Never interpolated from the wire: the table name cannot be a bound
        // parameter, so it is chosen from a fixed set here.
        "context" => Some("context_index"),
        "metadata" => Some("metadata_index"),
        "culture" => None,
        other => return Err(format!("Unknown breakdown kind: {other}")),
    };
    let (rows, distinct, overlapping) = match (table, breakdown.kind.as_str()) {
        // A Context breakdown counts each interaction under the value its own
        // context carried (`context_pairs` over the rollup's context set), as
        // CM.com's dashboards do. Values fold case, like every tag here.
        (Some(_), "context") => {
            let rows = insight_segment_rows(
                conn,
                &format!(
                    "WITH p AS MATERIALIZED (\
                       SELECT blob_id, value FROM context_pairs \
                       WHERE name = ?1 COLLATE NOCASE \
                         AND blob_id IN (SELECT contexts_id FROM insight_segment_stats)\
                     ), \
                     v AS MATERIALIZED (\
                       SELECT LOWER(p.value) AS v, p.value AS value, SUM(g.interactions) AS n \
                       FROM p JOIN insight_segment_stats g ON g.contexts_id = p.blob_id \
                       GROUP BY p.value\
                     ) \
                     SELECT (SELECT v2.value FROM v v2 WHERE v2.v = LOWER(p.value) \
                             ORDER BY v2.n DESC, v2.value ASC LIMIT 1) AS label, \
                            {INSIGHT_SEGMENT_SUMS} \
                     FROM p JOIN insight_segment_stats g ON g.contexts_id = p.blob_id \
                     GROUP BY LOWER(p.value) \
                     ORDER BY COALESCE(SUM(g.interactions), 0) DESC, LOWER(p.value) ASC \
                     LIMIT {INSIGHT_SEGMENT_VALUES_PER_KEY}"
                ),
                &[&breakdown.name],
                "(empty)",
            )?;
            let (distinct, tagged, sessions): (i64, i64, i64) = conn
                .query_row(
                    "WITH p AS MATERIALIZED (\
                       SELECT blob_id, value FROM context_pairs \
                       WHERE name = ?1 COLLATE NOCASE \
                         AND blob_id IN (SELECT contexts_id FROM insight_segment_stats)\
                     ) \
                     SELECT COUNT(DISTINCT v), COUNT(*), COUNT(DISTINCT session_uuid) FROM (\
                       SELECT DISTINCT LOWER(p.value) AS v, g.session_uuid AS session_uuid \
                       FROM p JOIN insight_segment_stats g ON g.contexts_id = p.blob_id\
                     )",
                    params![breakdown.name],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .map_err(insight_err)?;
            // Interactions partition across the values — one interaction has
            // one value of a key — but a conversation that changed value mid-way
            // is a conversation on both rows.
            (rows, distinct, tagged > sessions)
        }
        // Grouped by the *turn's* culture, as the portal's report is, so a
        // conversation that switched language contributes to both rows and is
        // counted once in each. The rows can therefore add up to more
        // conversations than the total — never more interactions.
        (None, _) => {
            let rows = insight_segment_rows(
                conn,
                &format!(
                    "SELECT g.culture AS label, {INSIGHT_SEGMENT_SUMS} \
                     FROM insight_segment_stats g \
                     GROUP BY g.culture \
                     ORDER BY COALESCE(SUM(g.interactions), 0) DESC, g.culture ASC \
                     LIMIT {INSIGHT_SEGMENT_VALUES_PER_KEY}"
                ),
                &[],
                "(none)",
            )?;
            let (distinct, overlapping): (i64, bool) = conn
                .query_row(
                    "SELECT COUNT(DISTINCT culture), COUNT(*) > COUNT(DISTINCT session_uuid) \
                     FROM insight_segment_stats",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(insight_err)?;
            (rows, distinct, overlapping)
        }
        (Some(table), _) => {
            // Metadata. Still per conversation: it is carried by answers, and
            // CM.com's dashboards do not filter on it at all.
            //
            // Values are compared case-insensitively: `True` and `true` are one
            // answer spelled two ways by two flows, and splitting them puts
            // half of one segment on a row nobody reads as the same thing.
            //
            // Folding costs a sort the exact grouping does not have — the
            // primary key hands `(name, value)` over already in order — and
            // measured at twice the time per breakdown. So it is paid only by a
            // key that actually has two spellings of one value; the probe reads
            // the key's distinct values off the index and nothing else.
            let collides: bool = conn
                .query_row(
                    &format!(
                        "SELECT EXISTS(SELECT 1 FROM (\
                           SELECT DISTINCT value FROM {table} WHERE name = ?1\
                         ) GROUP BY LOWER(value) HAVING COUNT(*) > 1)"
                    ),
                    params![breakdown.name],
                    |r| r.get(0),
                )
                .map_err(insight_err)?;
            let sql = if collides {
                // The pairs are de-duplicated *after* folding, so a conversation
                // carrying both spellings is counted on its row once. The row is
                // labelled with the spelling most conversations use.
                format!(
                    "WITH f AS (\
                       SELECT DISTINCT t.session_uuid AS session_uuid, LOWER(t.value) AS v \
                       FROM insight_segment_stats g JOIN {table} t \
                         ON t.session_uuid = g.session_uuid \
                       WHERE t.name = ?1\
                     ), \
                     spell AS (\
                       SELECT LOWER(value) AS v, value, COUNT(*) AS n \
                       FROM {table} WHERE name = ?1 GROUP BY value\
                     ) \
                     SELECT (SELECT sp.value FROM spell sp WHERE sp.v = f.v \
                             ORDER BY sp.n DESC, sp.value ASC LIMIT 1) AS label, \
                            {INSIGHT_SEGMENT_SUMS} \
                     FROM insight_segment_stats g JOIN f \
                       ON f.session_uuid = g.session_uuid \
                     GROUP BY f.v \
                     ORDER BY COALESCE(SUM(g.interactions), 0) DESC, f.v ASC \
                     LIMIT {INSIGHT_SEGMENT_VALUES_PER_KEY}"
                )
            } else {
                format!(
                    "SELECT t.value AS label, {INSIGHT_SEGMENT_SUMS} \
                     FROM insight_segment_stats g JOIN {table} t \
                       ON t.session_uuid = g.session_uuid \
                     WHERE t.name = ?1 \
                     GROUP BY t.value \
                     ORDER BY COALESCE(SUM(g.interactions), 0) DESC, t.value ASC \
                     LIMIT {INSIGHT_SEGMENT_VALUES_PER_KEY}"
                )
            };
            let rows = insight_segment_rows(conn, &sql, &[&breakdown.name], "(empty)")?;
            let (distinct, tagged, sessions): (i64, i64, i64) = conn
                .query_row(
                    &format!(
                        "SELECT COUNT(DISTINCT v), COUNT(*), COUNT(DISTINCT session_uuid) FROM (\
                           SELECT DISTINCT LOWER(t.value) AS v, t.session_uuid AS session_uuid \
                           FROM insight_segment_stats g JOIN {table} t \
                             ON t.session_uuid = g.session_uuid \
                           WHERE t.name = ?1\
                         )"
                    ),
                    params![breakdown.name],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .map_err(insight_err)?;
            // A conversation whose context changed mid-way legitimately carries
            // two values of one key, so its interactions are counted under
            // both. Found against the real Interaction Log, not imagined — and
            // it is why there is no "Other" row here either.
            (rows, distinct, tagged > sessions)
        }
    };
    let folded_values = (distinct - rows.len() as i64).max(0);
    Ok(InsightSegmentGroup {
        kind: breakdown.kind.clone(),
        name: breakdown.name.clone(),
        rows,
        folded_values,
        overlapping,
    })
}

/// Every number the Segments table shows, over one resolved result set.
///
/// Split out of the command — as `conversation_insights` is — so it can be run
/// against a real `Connection` in a test without a Tauri `State`. What goes
/// wrong in here is never "it fails to run": it is a join quietly counting the
/// wrong rows, and that is only visible in the numbers that come back.
///
/// `fresh_stats` says whether `insight_segment_stats` already describes the
/// session set now in `insight_sessions`; the caller owns that flag because it
/// owns the scope cache.
///
/// `with_keys` says whether to re-read the two key lists the picker offers.
/// They are the *fixed* cost of this call — two scans of the whole join each,
/// measured at ~470 ms of a 533 ms single-breakdown read on a 120k-interaction
/// database — and they answer a question about the result set, not about the
/// breakdowns. Ticking another breakdown does not change them, so the renderer
/// says so and the read drops to the breakdowns themselves.
///
/// `total_only`: the search's filters narrow the Total row only, and the
/// breakdown rows are counted over every conversation in the date range — the
/// shape of the report this table reproduces, whose Total carries a filter its
/// rows do not. The rollup is rebuilt for the rows, so the caller must not treat
/// it as describing the search afterwards: that is the returned `bool`, true
/// when the table left behind is still the search's.
fn conversation_segments(
    conn: &Connection,
    args: &GetSessionsArgs,
    breakdowns: &[InsightSegmentBreakdown],
    fresh_stats: bool,
    with_keys: bool,
) -> Result<InsightSegments, String> {
    conversation_segments_scoped(conn, args, breakdowns, fresh_stats, with_keys, false).map(|(s, _)| s)
}

fn conversation_segments_scoped(
    conn: &Connection,
    args: &GetSessionsArgs,
    breakdowns: &[InsightSegmentBreakdown],
    fresh_stats: bool,
    with_keys: bool,
    total_only: bool,
) -> Result<(InsightSegments, bool), String> {
    if !fresh_stats {
        build_insight_segment_stats(conn, args)?;
    }
    let total = insight_segment_total(conn)?;
    // Read off the search's rollup before it is replaced: which keys *this
    // result* has is a question about the search, whichever set the rows use.
    let (context_keys, metadata_keys) = if with_keys {
        (
            insight_segment_keys(conn, "context_index")?,
            insight_segment_keys(conn, "metadata_index")?,
        )
    } else {
        (Vec::new(), Vec::new())
    };
    let split = total_only && search_is_filtered(args);
    if split {
        let range_only = GetSessionsArgs {
            date_from: args.date_from.clone(),
            date_to: args.date_to.clone(),
            ..Default::default()
        };
        build_segment_stats_from(conn, &range_only, &range_sessions_sql(args))?;
    }
    let mut groups = Vec::new();
    for breakdown in breakdowns {
        groups.push(insight_segment_group(conn, breakdown)?);
    }
    let culture_values: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM (SELECT culture FROM insight_segment_stats GROUP BY culture)",
            [],
            |r| r.get(0),
        )
        .map_err(insight_err)?;
    Ok((
        InsightSegments {
            total,
            rows_scope: if split { "range" } else { "search" }.to_string(),
            groups,
            // Empty here means "not asked for", which the renderer distinguishes
            // by what it sent rather than by what came back — an empty list is
            // also a legitimate answer, on a database with no context recorded.
            context_keys,
            metadata_keys,
            culture_values,
        },
        !split,
    ))
}

// ── Compare ──────────────────────────────────────────────────────────────────
//
// "Did variant B need live chat less often than variant A?" Segments compares
// slices on fixed measures; Compare compares them on an *outcome the user
// names* — any expression the search bar takes, or a pill — and reads it as a
// share of each slice's conversations. See docs/insights.md → "Compare".
//
// Per conversation, always. An A/B variant is assigned to a conversation, and
// "needed live chat" is something a conversation did, so counting turns would
// weight a long conversation as many. The unit toggle is passed through only
// to keep the scope cache aligned, as Segments does.

/// How many values of the split key get a row before the rest are folded.
/// A comparison of more than a dozen slices is a distribution, which the
/// Context and Metadata sections already draw.
const INSIGHT_COMPARE_VALUES: usize = 12;
/// How many outcomes one read may carry — each is a search of its own.
const INSIGHT_COMPARE_MAX_OUTCOMES: usize = 6;

/// What the slices are split by.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InsightCompareSplit {
    kind: String,
    #[serde(default)]
    name: String,
}

/// One outcome: a search expression, a pill, or both (ANDed, as on the bar).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InsightCompareOutcome {
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    filter: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct InsightCompareRow {
    label: String,
    conversations: i64,
    /// Per outcome, in the order asked: conversations of this row that had it.
    hits: Vec<i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InsightCompare {
    total: InsightCompareRow,
    /// One row per value, most conversations first.
    rows: Vec<InsightCompareRow>,
    /// Conversations that carried more than one value of the key. Not under
    /// either value: in an A/B test they saw both, and counting them twice
    /// would put the same escalation on both sides of the comparison.
    mixed: InsightCompareRow,
    /// Conversations that never set the key.
    not_set: InsightCompareRow,
    /// Values past `INSIGHT_COMPARE_VALUES`, and the conversations they held.
    folded_values: i64,
    folded_conversations: i64,
    context_keys: Vec<InsightSegmentKey>,
    metadata_keys: Vec<InsightSegmentKey>,
}

const INSIGHT_COMPARE_TABLES: &str = "\
DROP TABLE IF EXISTS temp.insight_compare_split;\
CREATE TEMP TABLE insight_compare_split (\
    session_uuid TEXT PRIMARY KEY,\
    grp          TEXT NOT NULL,\
    label        TEXT NOT NULL,\
    mixed        INTEGER NOT NULL\
);\
DROP TABLE IF EXISTS temp.insight_compare_hits;\
CREATE TEMP TABLE insight_compare_hits (\
    session_uuid TEXT NOT NULL,\
    outcome      INTEGER NOT NULL,\
    PRIMARY KEY (session_uuid, outcome)\
);";

/// The pills an outcome may name — the same set the Conversations bar offers.
fn compare_filter_ok(f: &str) -> bool {
    matches!(
        f,
        "all" | "genai" | "neg_feedback" | "pos_feedback" | "any_feedback" | "low_recog" | "zero_recog"
    )
}

/// The outcome as a search of its own: the outcome's expression and pill over
/// the search's date range, read with the search's own text settings. The
/// search's other filters are not repeated — the result is met against
/// `insight_sessions`, which already holds them.
fn compare_outcome_args(args: &GetSessionsArgs, outcome: &InsightCompareOutcome) -> GetSessionsArgs {
    GetSessionsArgs {
        date_from: args.date_from.clone(),
        date_to: args.date_to.clone(),
        filter: outcome.filter.clone().filter(|f| !f.is_empty()),
        query: outcome.query.clone().filter(|q| !q.trim().is_empty()),
        query_regex: Some(false),
        query_scope: args.query_scope.clone(),
        query_entities: args.query_entities,
        low_recog_threshold: args.low_recog_threshold,
        ..Default::default()
    }
}

/// The Compare table over a resolved scope. Split out of the command, as the
/// other Insights reads are, so a test can run it on a real `Connection`.
fn conversation_compare(
    conn: &Connection,
    args: &GetSessionsArgs,
    split: &InsightCompareSplit,
    outcomes: &[InsightCompareOutcome],
    with_keys: bool,
) -> Result<InsightCompare, String> {
    compare_prepare(conn, args, split, outcomes)?;
    compare_summary(conn, outcomes.len(), with_keys)
}

/// Fill `insight_compare_split` (which slice each conversation is in) and
/// `insight_compare_hits` (which outcomes it had). Shared by the table and the
/// trend, so the two cannot disagree about who is in a slice.
fn compare_prepare(
    conn: &Connection,
    args: &GetSessionsArgs,
    split: &InsightCompareSplit,
    outcomes: &[InsightCompareOutcome],
) -> Result<(), String> {
    if outcomes.len() > INSIGHT_COMPARE_MAX_OUTCOMES {
        return Err(format!("At most {INSIGHT_COMPARE_MAX_OUTCOMES} outcomes."));
    }
    for o in outcomes {
        if let Some(f) = o.filter.as_deref() {
            if !f.is_empty() && !compare_filter_ok(f) {
                return Err(format!("Unknown outcome filter: {f}"));
            }
        }
    }
    conn.execute_batch(INSIGHT_COMPARE_TABLES).map_err(insight_err)?;

    // ── Which slice each conversation is in ──
    // Context and metadata are per conversation in their index tables; a
    // conversation is in a value's slice when that is the only value of the
    // key it carried. Values fold case, as everywhere else in Insights.
    match split.kind.as_str() {
        "context" | "metadata" => {
            let table = if split.kind == "context" { "context_index" } else { "metadata_index" };
            if split.name.trim().is_empty() {
                return Err("Choose a key to compare by.".into());
            }
            conn.execute(
                &format!(
                    "INSERT INTO insight_compare_split (session_uuid, grp, label, mixed) \
                     SELECT s.session_uuid, LOWER(MIN(t.value)), MIN(t.value), \
                            COUNT(DISTINCT LOWER(t.value)) > 1 \
                     FROM insight_sessions s JOIN {table} t ON t.session_uuid = s.session_uuid \
                     WHERE t.name = ?1 COLLATE NOCASE \
                     GROUP BY s.session_uuid"
                ),
                params![split.name],
            )
            .map_err(insight_err)?;
        }
        // The conversation's culture — one per conversation, so nothing is mixed.
        "culture" => {
            conn.execute(
                "INSERT INTO insight_compare_split (session_uuid, grp, label, mixed) \
                 SELECT session_uuid, LOWER(culture), culture, 0 \
                 FROM insight_sessions WHERE culture != ''",
                [],
            )
            .map_err(insight_err)?;
        }
        // Nothing chosen yet: the read is for the key lists the split picker
        // offers, and every conversation is "not set".
        "none" => {}
        other => return Err(format!("Unknown compare kind: {other}")),
    }

    // ── Which conversations had each outcome ──
    for (n, outcome) in outcomes.iter().enumerate() {
        let oargs = compare_outcome_args(args, outcome);
        let fq = build_session_filter_query(conn, &oargs)?;
        let refs: Vec<&dyn ToSql> = fq.param_values.iter().map(|b| b.as_ref()).collect();
        let sql = format!(
            r#"WITH
base_sessions AS (
    SELECT s.*
    FROM session_summary s
    {base_where}
)
{search_cte},
filtered_sessions AS (
    {filtered_from}
)
INSERT OR IGNORE INTO insight_compare_hits (session_uuid, outcome)
SELECT f.session_uuid, {n}
FROM filtered_sessions f
WHERE f.session_uuid IN (SELECT session_uuid FROM insight_sessions)"#,
            base_where = fq.base_where.as_str(),
            search_cte = fq.search_cte.as_str(),
            filtered_from = fq.filtered_from.as_str(),
        );
        conn.execute(&sql, refs.as_slice()).map_err(insight_err)?;
    }
    Ok(())
}

fn compare_drop(conn: &Connection) {
    let _ = conn.execute_batch(
        "DROP TABLE IF EXISTS temp.insight_compare_split;\
         DROP TABLE IF EXISTS temp.insight_compare_hits;",
    );
}

/// The table, over what `compare_prepare` filled.
fn compare_summary(conn: &Connection, n_out: usize, with_keys: bool) -> Result<InsightCompare, String> {
    let hits_for = |where_sql: &str, p: &[&dyn ToSql]| -> Result<(i64, Vec<i64>), String> {
        let conversations: i64 = conn
            .query_row(
                &format!(
                    "SELECT COUNT(*) FROM insight_sessions s \
                     LEFT JOIN insight_compare_split c ON c.session_uuid = s.session_uuid \
                     WHERE {where_sql}"
                ),
                p,
                |r| r.get(0),
            )
            .map_err(insight_err)?;
        let mut hits = vec![0i64; n_out];
        let mut stmt = conn
            .prepare(&format!(
                "SELECT h.outcome, COUNT(*) FROM insight_sessions s \
                 LEFT JOIN insight_compare_split c ON c.session_uuid = s.session_uuid \
                 JOIN insight_compare_hits h ON h.session_uuid = s.session_uuid \
                 WHERE {where_sql} GROUP BY h.outcome"
            ))
            .map_err(insight_err)?;
        let rows = stmt
            .query_map(p, |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
            .map_err(insight_err)?;
        for row in rows {
            let (o, c) = row.map_err(insight_err)?;
            if let Some(slot) = hits.get_mut(o as usize) {
                *slot = c;
            }
        }
        Ok((conversations, hits))
    };

    let (conversations, hits) = hits_for("1", &[])?;
    let total = InsightCompareRow { label: String::new(), conversations, hits };
    let (conversations, hits) = hits_for("c.mixed = 1", &[])?;
    let mixed = InsightCompareRow { label: String::new(), conversations, hits };
    let (conversations, hits) = hits_for("c.session_uuid IS NULL", &[])?;
    let not_set = InsightCompareRow { label: String::new(), conversations, hits };

    // The values, most conversations first; the label is the commonest spelling.
    let mut values: Vec<(String, String, i64)> = Vec::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT grp, \
                   (SELECT c2.label FROM insight_compare_split c2 \
                     WHERE c2.grp = c.grp AND c2.mixed = 0 \
                     GROUP BY c2.label ORDER BY COUNT(*) DESC, c2.label LIMIT 1), \
                   COUNT(*) AS n \
                 FROM insight_compare_split c WHERE mixed = 0 \
                 GROUP BY grp ORDER BY n DESC, grp ASC",
            )
            .map_err(insight_err)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))
            .map_err(insight_err)?;
        for row in rows {
            values.push(row.map_err(insight_err)?);
        }
    }
    let mut rows = Vec::new();
    let mut folded_values = 0i64;
    let mut folded_conversations = 0i64;
    for (i, (grp, label, n)) in values.into_iter().enumerate() {
        if i >= INSIGHT_COMPARE_VALUES {
            folded_values += 1;
            folded_conversations += n;
            continue;
        }
        let (conversations, hits) = hits_for("c.mixed = 0 AND c.grp = ?1", &[&grp as &dyn ToSql])?;
        let label = if label.is_empty() { "(empty)".to_string() } else { label };
        rows.push(InsightCompareRow { label, conversations, hits });
    }

    let (context_keys, metadata_keys) = if with_keys {
        (
            insight_segment_keys(conn, "context_index")?,
            insight_segment_keys(conn, "metadata_index")?,
        )
    } else {
        (Vec::new(), Vec::new())
    };
    compare_drop(conn);
    Ok(InsightCompare {
        total,
        rows,
        mixed,
        not_set,
        folded_values,
        folded_conversations,
        context_keys,
        metadata_keys,
    })
}

/// One slice in one UTC hour: the conversations that started then, and how
/// many of them had each outcome. The renderer folds hours into days in the
/// display timezone, as it does for Volume — no SQL here knows a timezone.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct InsightCompareTrendRow {
    /// `YYYY-MM-DDTHH` of the conversation's first interaction, UTC.
    hour: String,
    /// The slice, case-folded as the table groups it.
    value: String,
    conversations: i64,
    hits: Vec<i64>,
}

/// The Compare slices over time, for the line graph — read only when asked
/// for. Conversations that carried several values are left out, as they are
/// from every compared row of the table.
fn conversation_compare_trend(
    conn: &Connection,
    args: &GetSessionsArgs,
    split: &InsightCompareSplit,
    outcomes: &[InsightCompareOutcome],
) -> Result<Vec<InsightCompareTrendRow>, String> {
    compare_prepare(conn, args, split, outcomes)?;
    let mut by: BTreeMap<(String, String), (i64, Vec<i64>)> = BTreeMap::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT substr(s.first_ts, 1, 13) AS hr, c.grp, COUNT(*) \
                 FROM insight_sessions s JOIN insight_compare_split c ON c.session_uuid = s.session_uuid \
                 WHERE c.mixed = 0 GROUP BY hr, c.grp",
            )
            .map_err(insight_err)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))
            .map_err(insight_err)?;
        for row in rows {
            let (hr, grp, n) = row.map_err(insight_err)?;
            by.insert((hr, grp), (n, vec![0; outcomes.len()]));
        }
    }
    {
        let mut stmt = conn
            .prepare(
                "SELECT substr(s.first_ts, 1, 13) AS hr, c.grp, h.outcome, COUNT(*) \
                 FROM insight_sessions s JOIN insight_compare_split c ON c.session_uuid = s.session_uuid \
                 JOIN insight_compare_hits h ON h.session_uuid = s.session_uuid \
                 WHERE c.mixed = 0 GROUP BY hr, c.grp, h.outcome",
            )
            .map_err(insight_err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?))
            })
            .map_err(insight_err)?;
        for row in rows {
            let (hr, grp, o, n) = row.map_err(insight_err)?;
            if let Some((_, hits)) = by.get_mut(&(hr, grp)) {
                if let Some(slot) = hits.get_mut(o as usize) {
                    *slot = n;
                }
            }
        }
    }
    compare_drop(conn);
    Ok(by
        .into_iter()
        .map(|((hour, value), (conversations, hits))| InsightCompareTrendRow { hour, value, conversations, hits })
        .collect())
}

/// The Compare line graph's data. `None` means the read was cancelled.
#[tauri::command]
async fn get_insight_compare_trend(
    db_state: State<'_, SharedDbState>,
    args: GetSessionsArgs,
    unit: Option<String>,
    split: InsightCompareSplit,
    outcomes: Option<Vec<InsightCompareOutcome>>,
) -> Result<Option<Vec<InsightCompareTrendRow>>, String> {
    let db = db_state.inner().clone();
    let outcomes = outcomes.unwrap_or_default();
    tauri::async_runtime::spawn_blocking(move || {
        let mut state = db.lock().map_err(|e| e.to_string())?;
        let DbState { conn, insight_scope, .. } = &mut *state;
        let conn = conn.as_ref().ok_or("No database open.")?;
        let out = resolve_insight_scope(conn, &args, InsightUnit::parse(unit.as_deref()), insight_scope)
            .and_then(|_| {
                let out = conversation_compare_trend(conn, &args, &split, &outcomes);
                insight_scope.restamp(conn);
                out
            });
        if let Err(e) = &out {
            if e == INSIGHTS_CANCELLED || e.starts_with("Insights query error") {
                let _ = conn.execute_batch(INSIGHT_DROP_TEMP);
                insight_scope.clear();
            }
        }
        match out {
            Ok(v) => Ok(Some(v)),
            Err(e) if e == INSIGHTS_CANCELLED => Ok(None),
            Err(e) => Err(e),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The Compare table: the search split by one key, and per slice how many
/// conversations had each outcome. `None` means the read was cancelled.
#[tauri::command]
async fn get_insight_compare(
    db_state: State<'_, SharedDbState>,
    args: GetSessionsArgs,
    unit: Option<String>,
    split: InsightCompareSplit,
    outcomes: Option<Vec<InsightCompareOutcome>>,
    with_keys: Option<bool>,
) -> Result<Option<InsightCompare>, String> {
    let db = db_state.inner().clone();
    let outcomes = outcomes.unwrap_or_default();
    let with_keys = with_keys.unwrap_or(true);
    tauri::async_runtime::spawn_blocking(move || {
        let mut state = db.lock().map_err(|e| e.to_string())?;
        let DbState { conn, insight_scope, .. } = &mut *state;
        let conn = conn.as_ref().ok_or("No database open.")?;
        let out = resolve_insight_scope(conn, &args, InsightUnit::parse(unit.as_deref()), insight_scope)
            .and_then(|_| {
                let out = conversation_compare(conn, &args, &split, &outcomes, with_keys);
                // Our own temp writes move `total_changes()`; see `restamp`.
                insight_scope.restamp(conn);
                out
            });
        if let Err(e) = &out {
            // A bad request (an unknown kind, too many outcomes) says nothing
            // about the resolved tables; only a failed or interrupted query does.
            if e == INSIGHTS_CANCELLED || e.starts_with("Insights query error") {
                let _ = conn.execute_batch(INSIGHT_DROP_TEMP);
                insight_scope.clear();
            }
        }
        match out {
            Ok(v) => Ok(Some(v)),
            Err(e) if e == INSIGHTS_CANCELLED => Ok(None),
            Err(e) => Err(e),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The Segments table, over the same result set every other Insights read uses.
///
/// Its own command rather than a section of the dashboard read for the reason
/// the tag sections are: it is a separate cost, and it is re-read whenever a
/// breakdown is ticked without anything else on the screen changing.
#[tauri::command]
async fn get_insight_segments(
    db_state: State<'_, SharedDbState>,
    args: GetSessionsArgs,
    unit: Option<String>,
    breakdowns: Option<Vec<InsightSegmentBreakdown>>,
    with_keys: Option<bool>,
    total_only: Option<bool>,
) -> Result<Option<InsightSegments>, String> {
    let db = db_state.inner().clone();
    let breakdowns = breakdowns.unwrap_or_default();
    let total_only = total_only.unwrap_or(false);
    // Absent means yes, which is what a caller that says nothing means.
    let with_keys = with_keys.unwrap_or(true);
    tauri::async_runtime::spawn_blocking(move || {
        let mut state = db.lock().map_err(|e| e.to_string())?;
        let DbState { conn, insight_scope, .. } = &mut *state;
        let conn = conn.as_ref().ok_or("No database open.")?;
        // The unit is passed through untouched even though every number here
        // counts conversations: it is the scope cache's key, and resolving the
        // same search under the other unit would throw away `insight_matches`
        // that the dashboard behind this table is still using.
        let out = resolve_insight_scope(
            conn,
            &args,
            InsightUnit::parse(unit.as_deref()),
            insight_scope,
        )
        .and_then(|_| {
            let fresh = insight_scope.segment_stats;
            let out = conversation_segments_scoped(conn, &args, &breakdowns, fresh, with_keys, total_only);
            // Recorded only on success: a rollup that failed part-way through
            // describes nothing, and reusing it would chart rows that are not
            // the result of this search. Nor does one rebuilt for the rows of
            // "Total row only" — it holds the whole range now.
            insight_scope.segment_stats = matches!(out, Ok((_, true)));
            let out = out.map(|(s, _)| s);
            insight_scope.restamp(conn);
            out
        });
        if out.is_err() {
            let _ = conn.execute_batch(INSIGHT_DROP_TEMP);
            insight_scope.clear();
        }
        match out {
            Ok(v) => Ok(Some(v)),
            Err(e) if e == INSIGHTS_CANCELLED => Ok(None),
            Err(e) => Err(e),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

/// `None` means the read was cancelled — `cancel_db_query` interrupted it.
///
/// A cancelled read is an outcome the user asked for, so it is not an `Err`:
/// the renderer would have to recognise it by its message to avoid painting a
/// red failure over a modal the user is already closing.
#[tauri::command]
async fn get_conversation_insights(
    db_state: State<'_, SharedDbState>,
    args: GetSessionsArgs,
    unit: Option<String>,
    sections: Option<InsightSections>,
) -> Result<Option<ConversationInsights>, String> {
    let db = db_state.inner().clone();
    let sections = sections.unwrap_or_default();
    tauri::async_runtime::spawn_blocking(move || {
        let mut state = db.lock().map_err(|e| e.to_string())?;
        // Split borrow: the queries read the connection while the cache beside
        // it records what they resolved.
        let DbState { conn, insight_scope, .. } = &mut *state;
        let conn = conn.as_ref().ok_or("No database open.")?;
        // Two more parameters, not fields on `GetSessionsArgs`: those args are
        // the search, shared verbatim with `get_sessions`. The unit and the
        // chosen sections are properties of the reading, not of the result set
        // — which is exactly why the scope cache survives a change to either.
        let out = conversation_insights(
            conn,
            &args,
            InsightUnit::parse(unit.as_deref()),
            sections,
            insight_scope,
        );
        if out.is_err() {
            // A successful run leaves its tables in place on purpose. An
            // interrupt lands mid-build, so what is on the connection describes
            // nothing — drop it, and forget it, or the next read would reuse
            // half a result set.
            let _ = conn.execute_batch(INSIGHT_DROP_TEMP);
            insight_scope.clear();
        }
        match out {
            Ok(v) => Ok(Some(v)),
            Err(e) if e == INSIGHTS_CANCELLED => Ok(None),
            Err(e) => Err(e),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Free the resolved result set.
///
/// Called when the Insights modal closes. The temp tables are the cache that
/// makes every read after the first cheap, and they live on a connection that
/// outlives the modal — so something has to say when the search they describe
/// has stopped being interesting. Nothing depends on this for correctness: the
/// fingerprint would have caught a stale set anyway. It is memory.
#[tauri::command]
async fn release_insight_scope(db_state: State<'_, SharedDbState>) -> Result<(), String> {
    let db = db_state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut state = db.lock().map_err(|e| e.to_string())?;
        let DbState { conn, insight_scope, .. } = &mut *state;
        if let Some(conn) = conn.as_ref() {
            let _ = conn.execute_batch(INSIGHT_DROP_TEMP);
        }
        insight_scope.clear();
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// What a cancelled Insights read returns instead of an error.
///
/// An interrupt is the user pressing Cancel, not a broken query, and the two
/// arrive down the same channel — so a cancelled read would otherwise report
/// itself in red as "Insights query error: interrupted". The command turns this
/// sentinel into `Ok(None)`, which reaches the renderer as `null`.
const INSIGHTS_CANCELLED: &str = "__insights_cancelled__";

/// `(rated, positive)` answers of `answer_from`, over a resolved insight
/// scope — see the comment at its call in `conversation_insights` for how a
/// rating is met against its answer. One spelling for the Feedback card and
/// the Conversations list's positive share, so the two cannot disagree.
fn insight_feedback_counts(conn: &Connection, answer_from: &str) -> Result<(i64, i64), String> {
    conn.query_row(
        &format!(
            "WITH {}",
            feedback_counts_tail(
                "insight_sessions s JOIN interactions i ON i.session_uuid = s.session_uuid",
                answer_from
            )
        ),
        [],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
    )
    .map_err(insight_err)
}

/// The ratings CTE and the counting SELECT. `ratings_from` yields the
/// conversations' interactions as `i`; `answer_from` the answers, also as `i`.
/// Shared by the Insights read and the list's positive share, which reaches
/// the same numbers without building Insights' temp tables.
fn feedback_counts_tail(ratings_from: &str, answer_from: &str) -> String {
    format!(
            "r AS MATERIALIZED ( \
               SELECT {FEEDBACK_ORIGIN_UUID} AS origin_uuid, \
                      MAX(i.log_id) AS last_log, \
                      CASE WHEN {FEEDBACK_POS_ROW} THEN 1 ELSE 0 END AS pos \
               FROM {ratings_from} \
               WHERE i.feedback_info != '' AND {FEEDBACK_ROW} \
               GROUP BY origin_uuid) \
             SELECT COALESCE(SUM(i.interaction_uuid IN (SELECT origin_uuid FROM r)), 0), \
                    COALESCE(SUM(i.interaction_uuid IN (SELECT origin_uuid FROM r WHERE pos = 1)), 0) \
             FROM {answer_from} \
             WHERE {IS_ANSWER_ROW}"
    )
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SearchFeedback {
    /// Matching answers that got a rating — the latest one counts.
    rated: i64,
    /// Of those, the ones whose latest rating was a thumbs up.
    positive: i64,
}

/// The positive share of the answers a Conversations search matched, over
/// **every** result, not the page on screen.
///
/// Only the matching answers count, not every answer of the conversations
/// holding them: a search for "parkeren" asks how the parking answers were
/// rated, and a thumbs down on the opening hours later in the same chat is not
/// part of that. The figure is the Insights *interactions* reading's Positive
/// feedback tile — same matching turns, same rating rule — but read in one
/// query: going through `resolve_insight_scope` built its temp tables first,
/// 4 s with the database held for an unfiltered list on a real 105k-row
/// database. With no query and no pill every answer in range matches, so it
/// is the overall share.
fn search_feedback_into(conn: &Connection, args: &GetSessionsArgs) -> Result<(i64, i64), String> {
    let (sql, params) = search_feedback_sql(conn, args)?;
    let params: Vec<&dyn ToSql> = params.iter().map(|b| b.as_ref()).collect();
    conn.query_row(&sql, params.as_slice(), |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
        .map_err(insight_err)
}

/// [`search_feedback_into`]'s statement and parameters, split out so the perf
/// harness can read its plan.
fn search_feedback_sql(
    conn: &Connection,
    args: &GetSessionsArgs,
) -> Result<(String, Vec<Box<dyn ToSql>>), String> {
    let fq = build_session_filter_query(conn, args)?;
    let (scope, scope_params) = interaction_scope_sql(args, "i", fq.param_values.len() + 1);
    // The matching answers, as `resolve_insight_scope_uncached` spells them for
    // `insight_matches`: the search's own match relation when something
    // narrowed it, else every answer in range of the matched conversations.
    // Only conversations holding a rating at all (`fb_sessions`, from the
    // summary's feedback flags, which `session_summary_insert_sql` derives
    // with the same `FEEDBACK_ROW`): an answer anywhere else cannot be rated,
    // and reading those rows was most of the cost of an unfiltered list.
    // DISTINCT for what `INSERT OR IGNORE` did there — two OR groups can match
    // one row.
    //
    // The match relation is its own MATERIALIZED CTE (`fb_match`), computed
    // once. Inlined as a subquery the planner drove from `fb_sessions` and
    // re-ran the leaf per rated conversation — for an entity search, a range
    // scan of every interaction in the date range per conversation: 2 s on one
    // week, and 13× that on each axis on 90 days.
    let match_cte = match fq.match_rows.as_deref() {
        Some(match_rows) => format!("fb_match AS MATERIALIZED ({match_rows}),"),
        None => String::new(),
    };
    // Only answers that some rating is about can add to either sum, so the
    // answers are read *from the ratings*: each rating's origin, found by
    // `idx_session_interaction` without reading the row, and only then the
    // origin row itself for its type and date. Read the other way round —
    // every answer of every rated conversation, testing each against the
    // ratings — it was 2 s cold for one week of 90 days, nearly all of it
    // spent on answers nobody rated. Same sums: an unrated answer adds 0.
    // The `+` is load-bearing: it keeps `log_id` out of the index lookup. As
    // `rowid IN (…)` the planner folded it into the `idx_session_interaction`
    // probe and stepped through *every* match per rating origin — 28k × 150k
    // for a common word over 90 days, minutes of CPU. As `+log_id` it is one
    // probe of the materialized set per row.
    let in_match = if fq.match_rows.is_some() {
        " AND +i.log_id IN (SELECT match_log_id FROM fb_match WHERE match_log_id IS NOT NULL)"
    } else {
        ""
    };
    // Named, because with a date range the planner preferred `idx_session_ts`
    // — conversation plus a timestamp range looks as selective — and read
    // every row of the conversation in range to compare its uuid.
    let by_origin = if index_exists(conn, SESSION_INTERACTION_INDEX) {
        format!(" INDEXED BY {SESSION_INTERACTION_INDEX}")
    } else {
        String::new()
    };
    let matched = format!(
        "SELECT DISTINCT i.log_id, i.interaction_uuid, i.main_interaction_type \
         FROM fb_origins o \
         JOIN interactions i{by_origin} ON i.session_uuid = o.session_uuid AND i.interaction_uuid = o.origin_uuid \
         WHERE {IS_ANSWER_ROW}{scope}{in_match}"
    );
    // The rating rows through their partial index, named: with statistics the
    // planner takes it unaided, without them it read every row of each rated
    // conversation through `idx_session_interaction` — 1.3 s against 55 ms.
    let by_rating = feedback_rows_hint(conn);
    let origins = format!(
        "SELECT DISTINCT i.session_uuid, {FEEDBACK_ORIGIN_UUID} AS origin_uuid \
         FROM fb_sessions s CROSS JOIN interactions i{by_rating} ON i.session_uuid = s.session_uuid \
         WHERE i.feedback_info != '' AND {FEEDBACK_ROW}"
    );
    let sql = format!(
        r#"WITH
base_sessions AS (
    SELECT s.*
    FROM session_summary s
    {base_where}
)
{search_cte},
filtered_sessions AS (
    {filtered_from}
),
fb_sessions AS MATERIALIZED (
    SELECT session_uuid FROM filtered_sessions
    WHERE session_uuid IS NOT NULL AND session_uuid != ''
      AND (has_pos_feedback = 1 OR has_neg_feedback = 1)
),
{match_cte}
fb_origins AS MATERIALIZED ({origins}),
fb_answers AS MATERIALIZED ({matched}),
{tail}"#,
        base_where = fq.base_where.as_str(),
        search_cte = fq.search_cte.as_str(),
        filtered_from = fq.filtered_from.as_str(),
        // CROSS JOIN pins the order: from the rated conversations into their
        // rows by `idx_session_log`. Left to itself the planner scanned the
        // whole table for the rating rows — 945 MB read cold on a real
        // database, for 2,148 ratings.
        tail = feedback_counts_tail(
            &format!("fb_sessions s CROSS JOIN interactions i{by_rating} ON i.session_uuid = s.session_uuid"),
            "fb_answers i"
        ),
    );
    let mut params = fq.param_values;
    params.extend(scope_params);
    Ok((sql, params))
}

#[tauri::command]
async fn get_search_feedback(
    db_state: State<'_, SharedDbState>,
    args: GetSessionsArgs,
) -> Result<Option<SearchFeedback>, String> {
    let db = db_state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = db.lock().map_err(|e| e.to_string())?;
        let conn = state.conn.as_ref().ok_or("No database open.")?;
        match search_feedback_into(conn, &args) {
            Ok((rated, positive)) => Ok(Some(SearchFeedback { rated, positive })),
            Err(e) if e == INSIGHTS_CANCELLED => Ok(None),
            Err(e) => Err(e),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Every rusqlite error in this section goes through here.
fn insight_err(e: rusqlite::Error) -> String {
    if let rusqlite::Error::SqliteFailure(err, _) = &e {
        if err.code == rusqlite::ErrorCode::OperationInterrupted {
            return INSIGHTS_CANCELLED.to_string();
        }
    }
    format!("Insights query error: {e}")
}

/// One measured step of an insights run.
///
/// The cost is dominated by a handful of scans, and which one dominates depends
/// on the shape of the database rather than on anything visible in the SQL —
/// guessing produced the wrong answer twice. `perf::insights_cost` reads these
/// back, and a slow run in the field logs them under `target: "insights"`.
struct InsightPhases {
    marks: Vec<(&'static str, u128)>,
    at: Instant,
}

impl InsightPhases {
    fn new() -> Self {
        Self { marks: Vec::new(), at: Instant::now() }
    }

    fn mark(&mut self, name: &'static str) {
        self.marks.push((name, self.at.elapsed().as_micros()));
        self.at = Instant::now();
    }

    /// Slowest first — on a large database two or three steps carry the whole
    /// cost and the rest are noise, so ordering by name would bury the answer.
    fn summary(&self) -> String {
        let mut sorted = self.marks.clone();
        sorted.sort_by(|a, b| b.1.cmp(&a.1));
        sorted
            .iter()
            .map(|(n, us)| format!("{n} {:.1}ms", *us as f64 / 1000.0))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// The Context and Metadata sections, read after the dashboard is on screen.
///
/// Split out of the dashboard read because it is more than half of it — two
/// scans of a join the size of the whole result set, per table — and it draws
/// two charts that sit below the fold. Paying for it first meant nothing at all
/// appeared until it was done.
///
/// Both tables in one call so the result set is resolved once, which is the
/// other half of what a read costs.
#[tauri::command]
async fn get_insight_tags(
    db_state: State<'_, SharedDbState>,
    args: GetSessionsArgs,
    unit: Option<String>,
    keys: Option<InsightTagKeys>,
) -> Result<Option<InsightTags>, String> {
    let db = db_state.inner().clone();
    let keys = keys.unwrap_or_default();
    tauri::async_runtime::spawn_blocking(move || {
        let mut state = db.lock().map_err(|e| e.to_string())?;
        let DbState { conn, insight_scope, .. } = &mut *state;
        let conn = conn.as_ref().ok_or("No database open.")?;
        let out =
            resolve_insight_scope(conn, &args, InsightUnit::parse(unit.as_deref()), insight_scope)
                .and_then(|_| {
                    // Each table is a scan of a join the size of the result
                    // set, so a section nobody asked for is worth not reading.
                    let contexts = if keys.context_on.unwrap_or(true) {
                        insight_tag_groups(conn, "context_index", keys.context.as_deref())?
                    } else {
                        Vec::new()
                    };
                    let metadata = if keys.metadata_on.unwrap_or(true) {
                        insight_tag_groups(conn, "metadata_index", keys.metadata.as_deref())?
                    } else {
                        Vec::new()
                    };
                    Ok(InsightTags { contexts, metadata })
                });
        // The dashboard read almost always resolved this same search moments
        // ago, so this is normally free. Only a failed or interrupted one is
        // dropped — a good one stays for the next tag key.
        if out.is_err() {
            let _ = conn.execute_batch(INSIGHT_DROP_TEMP);
            insight_scope.clear();
        }
        match out {
            Ok(v) => Ok(Some(v)),
            Err(e) if e == INSIGHTS_CANCELLED => Ok(None),
            Err(e) => Err(e),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InsightTags {
    contexts: Vec<InsightTagGroup>,
    metadata: Vec<InsightTagGroup>,
}

/// One tag key's values, for switching the Context or Metadata chart.
///
/// The dashboard read returns values for a single key — see
/// `insight_tag_groups` — so choosing another needs this. It re-resolves the
/// same result set, which is most of what it costs; the values themselves are a
/// range scan of one key. `None` means the read was cancelled.
#[tauri::command]
async fn get_insight_tag_values(
    db_state: State<'_, SharedDbState>,
    args: GetSessionsArgs,
    unit: Option<String>,
    kind: String,
    name: String,
) -> Result<Option<Vec<InsightBucket>>, String> {
    // Never interpolated — `kind` comes off the wire and the table name cannot
    // be a bound parameter.
    let table = match kind.as_str() {
        "context" => "context_index",
        "metadata" => "metadata_index",
        _ => return Err(format!("Unknown tag kind: {kind}")),
    };
    let db = db_state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut state = db.lock().map_err(|e| e.to_string())?;
        let DbState { conn, insight_scope, .. } = &mut *state;
        let conn = conn.as_ref().ok_or("No database open.")?;
        let out =
            resolve_insight_scope(conn, &args, InsightUnit::parse(unit.as_deref()), insight_scope)
                .and_then(|_| insight_tag_values(conn, table, &name));
        if out.is_err() {
            let _ = conn.execute_batch(INSIGHT_DROP_TEMP);
            insight_scope.clear();
        }
        match out {
            Ok(v) => Ok(Some(v)),
            Err(e) if e == INSIGHTS_CANCELLED => Ok(None),
            Err(e) => Err(e),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Every aggregate the Insights view shows, over one resolved result set.
///
/// Split out of the command — as `sessions_page_sql` and `write_ai_export` are
/// — so the queries can be run against a real `Connection` in a test without a
/// Tauri `State`. What goes wrong here is never "it fails to run", it is a join
/// or a bin quietly counting the wrong thing, and that is only visible in the
/// numbers that come back.
fn conversation_insights(
    conn: &Connection,
    args: &GetSessionsArgs,
    unit: InsightUnit,
    sections: InsightSections,
    cache: &mut InsightScopeCache,
) -> Result<ConversationInsights, String> {
    let (insights, phases) = conversation_insights_timed(conn, args, unit, sections, cache)?;
    log::debug!(
        target: "insights",
        "insights {} in {}ms: {}",
        unit.as_str(),
        insights.timing_ms,
        phases.summary()
    );
    Ok(insights)
}

/// Which Context and Metadata key the dashboard is currently charting.
///
/// Sent with the read because only the selected key's values are fetched, and
/// carried across a unit switch so the two readings of one key can be compared
/// without losing your place.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InsightTagKeys {
    context: Option<String>,
    metadata: Option<String>,
    /// Whether each section was asked for at all. A key of `None` means "pick
    /// the most-covering one", which is a different thing from "do not read
    /// this table" — hence the separate flags. Absent is on, so an older caller
    /// gets both.
    context_on: Option<bool>,
    metadata_on: Option<bool>,
}

/// Which parts of the dashboard a read is being asked for.
///
/// Insights used to compute all sixteen charts the moment the modal opened,
/// which on a wide search is several seconds of work the user never asked for —
/// and most of it scrolled past unread. The modal now opens on a chooser and
/// this says what was chosen, so a read costs what was asked for and nothing
/// else. Absent means everything, which is what the tests and any older caller
/// mean by saying nothing.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InsightSections {
    volume: bool,
    quality: bool,
    content: bool,
}

impl Default for InsightSections {
    fn default() -> Self {
        Self { volume: true, quality: true, content: true }
    }
}

/// What the Insights temp tables currently hold.
///
/// The result set is resolved by `build_session_filter_query` — an FTS match,
/// an entity scan, a materialized feedback relation — and that is most of what
/// an Insights read costs. Every read after the first asks about the *same*
/// search: another section, another tag key, the other unit. Re-running the
/// filter query for each of those is re-doing the search the user already ran.
///
/// So the resolved tables are kept on the connection and this records what is
/// in them. Two fingerprints, not one, because the session set and the matching
/// turns invalidate on different things: switching the unit rebuilds
/// `insight_matches` and `insight_weights` and leaves the expensive
/// `insight_sessions` exactly where it is.
///
/// **`changes` is the safety catch.** `Connection::total_changes` counts every
/// row this connection has inserted, updated or deleted, so an import, a
/// deletion or a purge moves it and the cache stops matching — without every
/// write path having to remember this exists. Recorded *after* the tables are
/// built, since building them is itself a write.
#[derive(Default)]
struct InsightScopeCache {
    /// The search these tables were resolved from, or `None` when nothing is
    /// resolved.
    sessions_sig: Option<String>,
    /// Which reading `insight_matches` / `insight_weights` describe.
    unit: Option<InsightUnit>,
    /// `total_changes()` as it stood when the tables were last built. `None`
    /// means nothing is cached — and, since a hit requires a `Some` on both
    /// sides, that a failed read of the counter can never look like one.
    changes: Option<i64>,
    matched_interactions: i64,
    matches_are_narrowed: bool,
    search_mode: String,
    /// Whether `insight_segment_stats` is built and describes the session set
    /// currently in `insight_sessions`.
    ///
    /// A third flag rather than a third fingerprint: the rollup is derived from
    /// `insight_sessions` alone, so it survives exactly what that table
    /// survives — a unit switch keeps it, a different search does not. Ticking
    /// another breakdown key then costs a join of a narrow table instead of
    /// another pass over `interactions`.
    segment_stats: bool,
}

impl InsightScopeCache {
    fn clear(&mut self) {
        *self = Self::default();
    }

    /// Re-read the safety catch after writing to the temp tables ourselves.
    ///
    /// `changes` is recorded once the tables are built, precisely so an
    /// *outside* write moves it and the cache stops matching. Building the
    /// segment rollup is a write of our own, several thousand rows of it, and
    /// leaving the counter behind would make the very next read look like
    /// somebody else's import — dropping a result set that is still perfectly
    /// good and re-running the search to rebuild it.
    ///
    /// Safe for the same reason the original stamp is: one connection behind
    /// one mutex, so nothing else can have written between those rows landing
    /// and this line.
    fn restamp(&mut self, conn: &Connection) {
        if self.sessions_sig.is_some() {
            self.changes = insight_data_stamp(conn);
        }
    }

    /// The scope this read wants, or `None` if it has to be built.
    fn hit(&self, conn: &Connection, sig: &str, unit: InsightUnit) -> Option<InsightScope> {
        let now = insight_data_stamp(conn);
        if self.sessions_sig.as_deref() != Some(sig)
            || self.unit != Some(unit)
            || now.is_none()
            || self.changes != now
        {
            return None;
        }
        Some(InsightScope {
            matched_interactions: self.matched_interactions,
            matches_are_narrowed: self.matches_are_narrowed,
            search_mode: self.search_mode.clone(),
            reused: true,
        })
    }
}

/// Rows this connection has written since it was opened.
///
/// SQLite's own counter, read through the scalar function of the same name.
/// Any import, deletion or purge moves it, so the scope cache invalidates
/// itself without every write path in the file having to know it exists.
fn insight_data_stamp(conn: &Connection) -> Option<i64> {
    conn.query_row("SELECT total_changes()", [], |r| r.get(0)).ok()
}

/// The search, as a string that changes whenever the result set would.
fn insight_scope_sig(args: &GetSessionsArgs) -> String {
    serde_json::to_string(args).unwrap_or_default()
}

/// What one Insights read is looking at, once the search has been resolved.
struct InsightScope {
    /// How many interactions matched, in the interactions reading. Zero in the
    /// conversations reading, where it is not a number anything shows.
    matched_interactions: i64,
    /// False when nothing singled out particular turns — no query, no pill —
    /// so every interaction of every matched conversation is a "match" and the
    /// labelling must stop saying "matching".
    matches_are_narrowed: bool,
    /// Which of the three search paths ran — the renderer says so on screen.
    search_mode: String,
    /// True when the tables were already holding this search and nothing had to
    /// be re-derived. Reported in the phase log, so "why was that instant?" has
    /// an answer.
    reused: bool,
}

/// Resolve the search into the three temp tables every aggregate reads.
///
/// Split out because two commands need it: the dashboard, and the follow-up
/// that fetches one tag key's values. The filter query is genuinely expensive
/// — an FTS match, an entity scan, a materialized feedback relation — and
/// running it once per chart instead of once per call is exactly what this
/// avoids.
fn resolve_insight_scope(
    conn: &Connection,
    args: &GetSessionsArgs,
    unit: InsightUnit,
    cache: &mut InsightScopeCache,
) -> Result<InsightScope, String> {
    let sig = insight_scope_sig(args);
    if let Some(scope) = cache.hit(conn, &sig, unit) {
        return Ok(scope);
    }
    // The session set survives a unit switch — it is the same search — so only
    // the matching turns and the weights derived from them are rebuilt. On a
    // real database that is the difference between re-running an FTS match over
    // the whole interaction table and not.
    let stamp = insight_data_stamp(conn);
    let sessions_reusable = cache.sessions_sig.as_deref() == Some(sig.as_str())
        && stamp.is_some()
        && cache.changes == stamp;
    let cache_had_segments = cache.segment_stats;
    if !sessions_reusable {
        cache.clear();
    }
    let scope = resolve_insight_scope_uncached(conn, args, unit, sessions_reusable)?;
    *cache = InsightScopeCache {
        sessions_sig: Some(sig),
        unit: Some(unit),
        changes: insight_data_stamp(conn),
        matched_interactions: scope.matched_interactions,
        matches_are_narrowed: scope.matches_are_narrowed,
        search_mode: scope.search_mode.clone(),
        // The rollup is derived from `insight_sessions`, so it is still good
        // for exactly as long as that table is.
        segment_stats: sessions_reusable && cache_had_segments,
    };
    Ok(scope)
}

/// Build the temp tables, with no cache in the way.
///
/// `keep_sessions` is what makes a unit switch cheap: `insight_sessions` is
/// already holding this search, so only the turn-level tables are rebuilt.
fn resolve_insight_scope_uncached(
    conn: &Connection,
    args: &GetSessionsArgs,
    unit: InsightUnit,
    keep_sessions: bool,
) -> Result<InsightScope, String> {
    let filter_query = build_session_filter_query(conn, args)?;
    let params_ref: Vec<&dyn ToSql> =
        filter_query.param_values.iter().map(|b| b.as_ref()).collect();

    if !keep_sessions {
    conn.execute_batch(INSIGHT_TEMP_TABLE).map_err(insight_err)?;
    let resolve_sql = format!(
        r#"WITH
base_sessions AS (
    SELECT s.*
    FROM session_summary s
    {base_where}
)
{search_cte},
filtered_sessions AS (
    {filtered_from}
)
INSERT INTO insight_sessions
      (session_uuid, first_ts, interaction_count, culture, first_user_message,
       has_gen_ai, has_neg_feedback, has_pos_feedback, has_zero_recog,
       min_positive_recognition_quality)
SELECT session_uuid, first_ts, interaction_count, culture, first_user_message,
       has_gen_ai, has_neg_feedback, has_pos_feedback, has_zero_recog,
       min_positive_recognition_quality
FROM filtered_sessions
WHERE session_uuid IS NOT NULL AND session_uuid != ''"#,
        base_where = filter_query.base_where.as_str(),
        search_cte = filter_query.search_cte.as_str(),
        filtered_from = filter_query.filtered_from.as_str(),
    );
    conn.execute(&resolve_sql, params_ref.as_slice())
        .map_err(insight_err)?;
    }
    // Every conversation is worth 1 until the interactions reading says
    // otherwise, which it does below once the matching turns are known. Cheap
    // enough to redo on a unit switch: it is one scan of a resolved table.
    conn.execute_batch(INSIGHT_WEIGHT_TABLE).map_err(insight_err)?;
    conn.execute(
        "INSERT INTO insight_weights (session_uuid, n) \
         SELECT session_uuid, 1 FROM insight_sessions",
        [],
    )
    .map_err(insight_err)?;

    // ── The matching interactions, when that is what is being counted ──
    //
    // Resolved from the search's own pre-collapse relation, then narrowed to
    // the conversations that survived the session-level filters — the match
    // relation applies the per-row conditions but knows nothing about the date
    // range or `has_real_user_input`.
    //
    // With no query and no pill, nothing singled out particular turns, so every
    // interaction of every matched conversation is a match. The mode is still
    // worth having there — it counts interactions instead of conversations —
    // but the labelling has to stop saying "matching", which is what
    // `matches_are_narrowed` tells the renderer.
    let matches_are_narrowed = filter_query.match_rows.is_some();
    let mut matched_interactions = 0i64;
    if unit == InsightUnit::Interactions {
        conn.execute_batch(INSIGHT_MATCH_TABLE).map_err(insight_err)?;
        // The matching turns are the ones *inside* the date range and carrying
        // the filtered context themselves — a conversation that started on
        // Sunday night contributes only its Monday turns to a Monday. That is
        // how CM.com counts; see docs/insights.md → "Counted as CM.com counts".
        let (scope, scope_params) = interaction_scope_sql(args, "i", params_ref.len() + 1);
        match filter_query.match_rows.as_deref() {
            Some(match_rows) => {
                let sql = format!(
                    r#"WITH
base_sessions AS (
    SELECT s.*
    FROM session_summary s
    {base_where}
)
{search_cte}
INSERT OR IGNORE INTO insight_matches (log_id, session_uuid)
SELECT m.match_log_id, m.session_uuid
FROM ({match_rows}) m
JOIN insight_sessions s ON s.session_uuid = m.session_uuid
JOIN interactions i ON i.log_id = m.match_log_id
WHERE m.match_log_id IS NOT NULL AND {IS_ANSWER_ROW}{scope}"#,
                    base_where = filter_query.base_where.as_str(),
                    search_cte = filter_query.search_cte.as_str(),
                );
                let mut all: Vec<&dyn ToSql> = params_ref.clone();
                all.extend(scope_params.iter().map(|b| b.as_ref()));
                conn.execute(&sql, all.as_slice())
            }
            None => {
                let (scope, scope_params) = interaction_scope_sql(args, "i", 1);
                let refs: Vec<&dyn ToSql> = scope_params.iter().map(|b| b.as_ref()).collect();
                conn.execute(
                    &format!(
                        "INSERT OR IGNORE INTO insight_matches (log_id, session_uuid) \
                         SELECT i.log_id, i.session_uuid \
                         FROM insight_sessions s \
                         JOIN interactions i ON i.session_uuid = s.session_uuid \
                         WHERE {IS_ANSWER_ROW}{scope}"
                    ),
                    refs.as_slice(),
                )
            }
        }
        .map_err(insight_err)?;
        matched_interactions = conn
            .query_row("SELECT COUNT(*) FROM insight_matches", [], |r| r.get(0))
            .unwrap_or(0);
        // How many of each conversation's turns matched — the weight that lets
        // everything keyed by conversation stay a join the size of the session
        // set. See `insight_tag_groups` for why that matters.
        conn.execute(
            "UPDATE insight_weights SET n = COALESCE(\
                 (SELECT COUNT(*) FROM insight_matches m \
                   WHERE m.session_uuid = insight_weights.session_uuid), 0)",
            [],
        )
        .map_err(insight_err)?;
    } else {
        // Only the interactions reading has matching turns, so switching back
        // would otherwise leave a table nothing reads holding its pages.
        let _ = conn.execute_batch("DROP TABLE IF EXISTS temp.insight_matches;");
    }

    Ok(InsightScope {
        matched_interactions,
        matches_are_narrowed,
        search_mode: filter_query.search_mode.clone(),
        reused: false,
    })
}

/// The body of `conversation_insights`, handing back what each step cost.
///
/// Split out rather than logged in place so `perf::insights_cost` measures the
/// queries the app really runs instead of a copy of them that can drift.
fn conversation_insights_timed(
    conn: &Connection,
    args: &GetSessionsArgs,
    unit: InsightUnit,
    sections: InsightSections,
    cache: &mut InsightScopeCache,
) -> Result<(ConversationInsights, InsightPhases), String> {
    {
        let started = Instant::now();
        let mut phases = InsightPhases::new();

        let low_recog_threshold = args.low_recog_threshold.unwrap_or(60).clamp(1, 99);
        let scope = resolve_insight_scope(conn, args, unit, cache)?;
        phases.mark(if scope.reused { "resolve (reused)" } else { "resolve" });

        let matches_are_narrowed = scope.matches_are_narrowed;
        let matched_interactions = scope.matched_interactions;

        // The row source every chart groups over, and how it counts one thing.
        //
        // Both branches expose `i.*` (the interaction) so the "what answered"
        // queries below are written once; only what a row *is* differs — one
        // conversation, or one matching turn.
        let (row_from, ts_col, culture_col) = match unit {
            InsightUnit::Conversations => ("insight_sessions s", "s.first_ts", "s.culture"),
            InsightUnit::Interactions => (
                "insight_matches m JOIN interactions i ON i.log_id = m.log_id",
                "i.timestamp_start",
                "i.culture",
            ),
        };
        // The row source for "what answered" — the interactions themselves,
        // either all of a matched conversation's or only the matching ones.
        //
        // The join order is deliberately left to the planner. Pinning it with
        // `CROSS JOIN` so the resolved temp table drives was tried and measured:
        // it is 62x faster on a narrowed search and materially *slower* when the
        // scope is most of the database, because at that point 16k index seeks
        // into a 553 MB table lose to one sequential scan. `ANALYZE` on the temp
        // table does not settle it either — with real row counts the planner
        // still chose seeks for the wide case, and it got slower, not faster.
        // A hint that is wrong half the time is worse than no hint; the fix for
        // the queries that actually hurt is `answer_index`, which stops them
        // reading `interactions` at all.
        let answer_from = match unit {
            InsightUnit::Conversations => {
                "insight_sessions s JOIN interactions i ON i.session_uuid = s.session_uuid"
            }
            InsightUnit::Interactions => {
                "insight_matches m JOIN interactions i ON i.log_id = m.log_id"
            }
        };

        // ── Headline ──
        let (
            session_count,
            interaction_count,
            first_ts,
            last_ts,
            genai_sessions,
            pos_feedback_sessions,
            neg_feedback_sessions,
            mixed_feedback_sessions,
            zero_recog_sessions,
            low_recog_sessions,
        ) = conn
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(interaction_count), 0), \
                        COALESCE(MIN(first_ts), ''), COALESCE(MAX(first_ts), ''), \
                        COALESCE(SUM(has_gen_ai), 0), COALESCE(SUM(has_pos_feedback), 0), \
                        COALESCE(SUM(has_neg_feedback), 0), \
                        COALESCE(SUM(CASE WHEN has_pos_feedback = 1 AND has_neg_feedback = 1 \
                                          THEN 1 ELSE 0 END), 0), \
                        COALESCE(SUM(has_zero_recog), 0), \
                        COALESCE(SUM(CASE WHEN min_positive_recognition_quality > 0 \
                                           AND min_positive_recognition_quality < ?1 \
                                          THEN 1 ELSE 0 END), 0) \
                 FROM insight_sessions",
                params![low_recog_threshold],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, i64>(6)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, i64>(8)?,
                        r.get::<_, i64>(9)?,
                    ))
                },
            )
            .map_err(insight_err)?;

        // In interactions mode the same six headline numbers describe the
        // matching turns, not the conversations holding them — a conversation
        // "has zero recognition" if *any* turn scored zero, which says nothing
        // about whether the turn that matched did.
        //
        // The classifications mirror `session_summary_insert_sql` exactly: a
        // GenAI answer is not scored by Conversational AI Cloud recognition, so
        // it is neither a zero nor a low score, it is unscored.
        let (
            first_ts,
            last_ts,
            genai_sessions,
            zero_recog_sessions,
            low_recog_sessions,
        ) = if unit == InsightUnit::Interactions {
            conn.query_row(
                &format!(
                    "SELECT COALESCE(MIN(i.timestamp_start), ''), \
                            COALESCE(MAX(i.timestamp_start), ''), \
                            COALESCE(SUM(CASE WHEN {IS_GENAI_ROW} THEN 1 ELSE 0 END), 0), \
                            COALESCE(SUM(CASE WHEN {IS_ZERO_RECOG_ROW} THEN 1 ELSE 0 END), 0), \
                            COALESCE(SUM(CASE WHEN {IS_SCORED_ROW} \
                                               AND i.recognition_quality < ?1 \
                                              THEN 1 ELSE 0 END), 0) \
                     FROM insight_matches m JOIN interactions i ON i.log_id = m.log_id"
                ),
                params![low_recog_threshold],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                },
            )
            .map_err(insight_err)?
        } else {
            (first_ts, last_ts, genai_sessions, zero_recog_sessions, low_recog_sessions)
        };

        // The mean is pulled up hard by a handful of very long conversations,
        // so the typical length is the median. Cheap here: the set is already
        // resolved and the column is small.
        let median_interactions: i64 = if session_count == 0 {
            0
        } else {
            conn.query_row(
                "SELECT interaction_count FROM insight_sessions \
                 ORDER BY interaction_count LIMIT 1 OFFSET ?1",
                params![(session_count - 1) / 2],
                |r| r.get(0),
            )
            .unwrap_or(0)
        };
        phases.mark("headline");

        // ── When ──
        //
        // Everything from here down is gated on what was asked for. A section
        // nobody selected is not a cheap query left running for tidiness — the
        // JSON scans below are the bulk of a read.
        // Day and hour, both read straight out of the stored string.
        //
        // The database stores naive UTC by design, so the two substrings *are*
        // the UTC day and the UTC hour, and no timezone can be applied to them
        // here by accident. Applying one is the renderer's job and the
        // renderer's alone — see [`InsightDayHours`] for why it cannot be done
        // in SQL, and `docs/insights.md` → "Reading this in your own timezone".
        //
        // One query where there were two. The weekday no longer needs
        // `strftime('%w')` at all: it is a property of the shifted day, which
        // only the renderer knows.
        let day_hours = if !sections.volume { Vec::new() } else {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT substr({ts_col}, 1, 10) AS d, \
                            CAST(substr({ts_col}, 12, 2) AS INTEGER) AS hr, COUNT(*) \
                     FROM {row_from} \
                     WHERE length({ts_col}) >= 13 \
                     GROUP BY d, hr ORDER BY d ASC"
                ))
                .map_err(insight_err)?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<i64>>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                })
                .map_err(insight_err)?;
            // Rows arrive day-ordered, so one pass and no map: push a new day
            // whenever the key changes.
            let mut out: Vec<InsightDayHours> = Vec::new();
            for row in rows {
                let (day, hr, count) = row.map_err(insight_err)?;
                let Some(hr) = hr else { continue };
                if day.is_empty() || !(0..24).contains(&hr) {
                    continue;
                }
                if out.last().map(|d| d.day != day).unwrap_or(true) {
                    out.push(InsightDayHours { day, hours: vec![0i64; 24] });
                }
                out.last_mut().unwrap().hours[hr as usize] += count;
            }
            out
        };
        phases.mark("day_hours");

        // ── Shape of a conversation ──
        //
        // Bins, not a raw count per length: the tail runs to hundreds and the
        // question being asked is "one-shot or a real exchange?".
        //
        // This is the one chart whose own unit does not follow the toggle: it
        // bins *conversations* either way. What changes is what is being binned
        // — every turn, or only the matching ones — which is why the card is
        // retitled rather than dropped. Its note and tooltips say
        // "conversations", so the axis can never be misread as the unit.
        let length_source = match unit {
            InsightUnit::Conversations => "SELECT interaction_count AS n FROM insight_sessions",
            InsightUnit::Interactions => {
                "SELECT COUNT(*) AS n FROM insight_matches GROUP BY session_uuid"
            }
        };
        let length_buckets = if !sections.volume { Vec::new() } else { insight_buckets(
            conn,
            &format!(
                "SELECT CASE \
                   WHEN n = 0 THEN '0' \
                   WHEN n <= 1 THEN '1' \
                   WHEN n = 2 THEN '2' \
                   WHEN n <= 5 THEN '3–5' \
                   WHEN n <= 10 THEN '6–10' \
                   WHEN n <= 20 THEN '11–20' \
                   ELSE '21+' END AS bucket, COUNT(*) \
                 FROM ({length_source}) GROUP BY bucket"
            ),
            &[],
            "?",
        )? };
        phases.mark("length_buckets");

        // The band is the conversation's *worst* recognised turn, which is what
        // the Low % / Zero % pills already filter on — so the chart and the
        // pills describe the same thing.
        let recognition_bands = if !sections.quality { Vec::new() } else { insight_buckets(
            conn,
            &match unit {
                InsightUnit::Conversations => "SELECT CASE \
                       WHEN has_zero_recog = 1 THEN 'Zero' \
                       WHEN min_positive_recognition_quality <= 0 THEN 'Not scored' \
                       WHEN min_positive_recognition_quality < 40 THEN 'Under 40%' \
                       WHEN min_positive_recognition_quality < 70 THEN '40–69%' \
                       ELSE '70–100%' END AS band, COUNT(*) \
                     FROM insight_sessions GROUP BY band"
                    .to_string(),
                // Per turn there is no "worst of" to take: the score on the row
                // *is* the answer, which is the sharper reading of the two and
                // the reason the mode exists.
                InsightUnit::Interactions => format!(
                    "SELECT CASE \
                       WHEN {IS_ZERO_RECOG_ROW} THEN 'Zero' \
                       WHEN NOT {IS_SCORED_ROW} THEN 'Not scored' \
                       WHEN i.recognition_quality < 40 THEN 'Under 40%' \
                       WHEN i.recognition_quality < 70 THEN '40–69%' \
                       ELSE '70–100%' END AS band, COUNT(*) \
                     FROM insight_matches m JOIN interactions i ON i.log_id = m.log_id \
                     GROUP BY band"
                ),
            },
            &[],
            "Not scored",
        )? };
        phases.mark("recognition_bands");

        let cultures = if !sections.content { Vec::new() } else { insight_buckets(
            conn,
            &format!(
                "SELECT {culture_col} AS culture, COUNT(*) c FROM {row_from} \
                 GROUP BY culture ORDER BY c DESC, culture ASC LIMIT ?1"
            ),
            &[&INSIGHT_TOP_N],
            "(none)",
        )? };
        phases.mark("cultures");

        // Deliberately conversation-only: the opening question is a fact about
        // the conversation, and there is no per-turn reading of it. The
        // renderer drops the card in interactions mode and says why.
        let first_messages = if unit == InsightUnit::Interactions || !sections.content {
            Vec::new()
        } else {
        insight_buckets(
            conn,
            "SELECT MIN(first_user_message), COUNT(*) c FROM insight_sessions \
             WHERE first_user_message != '' \
               AND first_user_message NOT LIKE '#%#' \
               AND LOWER(first_user_message) != 'continue' \
             GROUP BY LOWER(first_user_message) ORDER BY c DESC LIMIT ?1",
            &[&INSIGHT_TOP_N],
            "(empty)",
        )?
        };
        phases.mark("first_messages");

        // ── What answered ──
        //
        // Every typed question and how it was answered. That is the rows the
        // recognizer saw (they carry a `recognition_type`) *plus* the follow-up
        // questions of a GenAI conversation: those are logged as their own
        // `GenerativeAI` rows and never pass the recognizer, so they have no
        // recognition type — and leaving them out put this chart's GenAI share
        // at 3.3% on a week where it was 6.3%. Dialog steps and FAQ clicks are
        // choices, not typed questions, and stay out.
        let mut recognition_types = if !sections.quality { Vec::new() } else { insight_buckets(
            conn,
            &format!(
                "SELECT CASE WHEN COALESCE(i.recognition_type, '') != '' \
                             THEN i.recognition_type ELSE 'GenerativeAI' END AS how, \
                        COUNT(*) c \
                 FROM {answer_from} \
                 WHERE COALESCE(i.recognition_type, '') != '' \
                    OR i.main_interaction_type = 'GenerativeAI' \
                 GROUP BY how ORDER BY c DESC LIMIT ?1"
            ),
            // Every group, not the top N: the GenAI tile's two numbers are
            // totals over all of them. There are a handful of recognition
            // types, so this is the same read; the chart is cut after.
            &[&-1i64],
            "(none)",
        )? };
        // The GenAI tile is this chart's own GenerativeAI share — the same
        // rows, the same denominator — so the headline and the chart cannot
        // show two GenAI percentages again.
        let (typed_questions, genai_answers) = if sections.quality {
            (
                Some(recognition_types.iter().map(|b| b.count).sum::<i64>()),
                Some(
                    recognition_types
                        .iter()
                        .filter(|b| b.label == "GenerativeAI")
                        .map(|b| b.count)
                        .sum::<i64>(),
                ),
            )
        } else {
            (None, None)
        };
        recognition_types.truncate(INSIGHT_TOP_N as usize);
        phases.mark("recognition_types");

        // ── Feedback, per answer ──
        //
        // What people report is "what share of the ratings was positive" and
        // "what share of the answers got one", and both are about answers, not
        // conversations — so unlike the `has_*_feedback` flags this is counted
        // per turn, and it means the same thing in both readings.
        //
        // A rating is its own `Feedback` interaction naming the answer it is
        // about (`originatingInteractionId`); older rows carry the score on the
        // answer itself, and then the answer *is* its own origin. Ratings are
        // gathered from the matched conversations — a rating is rarely the turn
        // that matched a search — and then met against the answers in this
        // reading, so an answer counts as rated exactly when a rating names it.
        // Positive means every rating it got was a thumbs up. `json_valid`
        // first: `json_extract` on a malformed payload is an error, not a null.
        //
        // `IN (SELECT …)` over a materialized list, not a join: nothing indexes
        // `interaction_uuid`, and the `LEFT JOIN` this was first written as
        // re-searched the ratings once per answer — 10.8 s of an 11.2 s read on
        // the 120k-interaction bench. An `IN` list is built once into an
        // ephemeral index and probed per row.
        // The answer total needs no read of its own: `interaction_count`
        // counts answers, and the matching turns are answers only.
        let answer_count = match unit {
            InsightUnit::Conversations => interaction_count,
            InsightUnit::Interactions => matched_interactions,
        };
        let (rated_answers, positive_answers) = if !sections.quality {
            (None, None)
        } else {
            let (rated, positive) = insight_feedback_counts(conn, answer_from)?;
            (Some(rated), Some(positive))
        };
        phases.mark("feedback");

        // `entity_index` carries `log_id`, so in interactions mode this is the
        // entity the *matching turn* triggered rather than one anything in the
        // conversation triggered.
        let entities = if !sections.content { Vec::new() } else { insight_buckets(
            conn,
            &match unit {
                InsightUnit::Conversations =>
                    "SELECT e.name, COUNT(DISTINCT e.session_uuid) c \
                     FROM insight_sessions s JOIN entity_index e ON e.session_uuid = s.session_uuid \
                     GROUP BY e.name ORDER BY c DESC, e.name ASC LIMIT ?1"
                        .to_string(),
                InsightUnit::Interactions =>
                    "SELECT e.name, COUNT(DISTINCT e.log_id) c \
                     FROM insight_matches m JOIN entity_index e ON e.log_id = m.log_id \
                     GROUP BY e.name ORDER BY c DESC, e.name ASC LIMIT ?1"
                        .to_string(),
            },
            &[&INSIGHT_TOP_N],
            "(unnamed)",
        )? };
        phases.mark("entities");

        // ── What answered ──
        //
        // Four charts, one pass, and none of it touches `interactions`.
        //
        // These used to be two `json_each` aggregates over the matched rows of
        // `interactions` — re-deriving, on every read, facts that never change
        // once a row is imported. On the reference database that was 70-90% of
        // the entire Insights read, and it got *worse* as the search narrowed,
        // because the planner drove from the 553 MB table and probed the
        // resolved scope per row. `answer_index` holds the same facts as one
        // row per (turn, kind, value); see its definition in `DB_SCHEMA` for the
        // measurements and for why a `CROSS JOIN` hint was not the fix.
        //
        // The four kinds are still four separate charts — an Article, a Dialog
        // node, a Dialog walked through and an exit status answer different
        // questions and would put four kinds of thing on one axis — but they
        // are one table, so they are ranked in one pass and split afterwards.
        // Only the kinds the chosen sections actually render are asked for: an
        // unselected section is not a cheap query left running for tidiness.
        let mut wanted_kinds: Vec<i64> = Vec::new();
        if sections.content {
            wanted_kinds.push(ANSWER_KIND_ARTICLE);
            wanted_kinds.push(ANSWER_KIND_DIALOG_NODE);
            wanted_kinds.push(ANSWER_KIND_DIALOG);
        }
        if sections.quality {
            wanted_kinds.push(ANSWER_KIND_DIALOG_STATUS);
        }
        let (articles, dialog_nodes, dialogs, dialog_status) = if wanted_kinds.is_empty() {
            (Vec::new(), Vec::new(), Vec::new(), Vec::new())
        } else {
            // The row source for the answer facts, mirroring `answer_from` but
            // against the narrow table: all of a matched conversation's turns,
            // or only the matching ones.
            let (answer_src, answer_count) = match unit {
                InsightUnit::Conversations => (
                    "insight_sessions s JOIN answer_index a ON a.session_uuid = s.session_uuid",
                    "COUNT(DISTINCT a.session_uuid)",
                ),
                InsightUnit::Interactions => (
                    "insight_matches m JOIN answer_index a ON a.log_id = m.log_id",
                    "COUNT(DISTINCT a.log_id)",
                ),
            };
            let kind_list = wanted_kinds
                .iter()
                .map(|k| k.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            let mut by_kind = insight_split_buckets(
                conn,
                &format!(
                    "SELECT bucket_kind, bucket_label, c FROM (\
                       SELECT bucket_kind, bucket_label, c, \
                              ROW_NUMBER() OVER (PARTITION BY bucket_kind \
                                                 ORDER BY c DESC, bucket_label ASC) rn \
                       FROM (\
                         SELECT a.kind AS bucket_kind, a.value AS bucket_label, \
                                {answer_count} c \
                         FROM {answer_src} \
                         WHERE a.kind IN ({kind_list}) \
                         GROUP BY bucket_kind, bucket_label\
                       )\
                     ) WHERE rn <= ?1 ORDER BY bucket_kind ASC, c DESC, bucket_label ASC"
                ),
                &[&INSIGHT_TOP_N],
                "(unknown)",
            )?;
            (
                by_kind.remove(&ANSWER_KIND_ARTICLE).unwrap_or_default(),
                by_kind.remove(&ANSWER_KIND_DIALOG_NODE).unwrap_or_default(),
                by_kind.remove(&ANSWER_KIND_DIALOG).unwrap_or_default(),
                by_kind.remove(&ANSWER_KIND_DIALOG_STATUS).unwrap_or_default(),
            )
        };
        phases.mark("answer_index");



        // The resolved tables are deliberately left in place — they are the
        // cache the next read reuses, which is what makes adding a section,
        // switching a tag key or switching the unit cheap. `release_insight_scope`
        // frees them when the modal closes; a new connection takes them with it.

        Ok((ConversationInsights {
            session_count,
            interaction_count,
            first_ts,
            last_ts,
            median_interactions,
            genai_sessions,
            pos_feedback_sessions,
            neg_feedback_sessions,
            mixed_feedback_sessions,
            answer_count,
            rated_answers,
            positive_answers,
            typed_questions,
            genai_answers,
            zero_recog_sessions,
            low_recog_sessions,
            low_recog_threshold,
            day_hours,
            length_buckets,
            recognition_bands,
            cultures,
            recognition_types,
            dialog_status,
            // Deliberately empty: the Context and Metadata sections are filled
            // by `get_insight_tags` once the rest of the dashboard is on
            // screen. They cost more than half the read and they sit below the
            // fold, so paying for them before anything is drawn made the whole
            // dashboard wait on two charts nobody has scrolled to yet.
            contexts: Vec::new(),
            metadata: Vec::new(),
            entities,
            articles,
            dialog_nodes,
            dialogs,
            first_messages,
            unit: unit.as_str().to_string(),
            matched_interactions,
            matches_are_narrowed,
            search_mode: scope.search_mode.clone(),
            // Echoed so the renderer draws cards only for what was read. A
            // section that was not asked for comes back as empty arrays, which
            // on its own is indistinguishable from "asked for, and there is
            // nothing in it".
            sections: InsightSectionsOut {
                volume: sections.volume,
                quality: sections.quality,
                content: sections.content,
            },
            scope_reused: scope.reused,
            timing_ms: started.elapsed().as_millis() as i64,
        }, phases))
    }
}

fn json_or_text(text: &str) -> serde_json::Value {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_str::<serde_json::Value>(trimmed)
            .unwrap_or_else(|_| serde_json::Value::String(text.to_string()))
    }
}

fn feedback_origin_id(feedback_info: &str) -> String {
    serde_json::from_str::<serde_json::Value>(feedback_info)
        .ok()
        .and_then(|v| {
            v.get("originatingInteractionId")
                .and_then(|id| id.as_str())
                .map(|id| id.to_string())
        })
        .unwrap_or_default()
}

fn feedback_score(feedback_info: &str) -> Option<i64> {
    let value = serde_json::from_str::<serde_json::Value>(feedback_info).ok()?;
    value
        .get("score")
        .and_then(|score| score.as_i64().or_else(|| score.as_str()?.parse().ok()))
}

fn is_empty_json(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => true,
        serde_json::Value::String(s) => s.trim().is_empty(),
        serde_json::Value::Array(a) => a.is_empty(),
        serde_json::Value::Object(o) => o.is_empty(),
        _ => false,
    }
}

fn prune_empty_json(value: serde_json::Value) -> Option<serde_json::Value> {
    match value {
        serde_json::Value::Array(items) => {
            let pruned = items
                .into_iter()
                .filter_map(prune_empty_json)
                .collect::<Vec<_>>();
            if pruned.is_empty() {
                None
            } else {
                Some(serde_json::Value::Array(pruned))
            }
        }
        serde_json::Value::Object(map) => {
            let pruned = map
                .into_iter()
                .filter_map(|(key, value)| prune_empty_json(value).map(|value| (key, value)))
                .collect::<serde_json::Map<_, _>>();
            if pruned.is_empty() {
                None
            } else {
                Some(serde_json::Value::Object(pruned))
            }
        }
        other if is_empty_json(&other) => None,
        other => Some(other),
    }
}

fn insert_if_useful(
    map: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    value: serde_json::Value,
) {
    if !is_empty_json(&value) {
        map.insert(key.to_string(), value);
    }
}

fn strip_html_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            '&' if !in_tag => {
                let mut entity = String::new();
                while let Some(&next) = chars.peek() {
                    chars.next();
                    if next == ';' || entity.len() > 12 {
                        break;
                    }
                    entity.push(next);
                }
                match entity.as_str() {
                    "nbsp" => out.push(' '),
                    "amp" => out.push('&'),
                    "lt" => out.push('<'),
                    "gt" => out.push('>'),
                    "quot" => out.push('"'),
                    _ => {
                        out.push('&');
                        out.push_str(&entity);
                        out.push(';');
                    }
                }
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    // `__` is a template-separator artifact in CAI answer text. A single `_` is
    // left alone — it is usually part of a real word or identifier.
    out.replace("__", " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The DB stores naive UTC ("2026-03-25T09:30:22"). Exports mark it explicitly so
/// a reader — a person or a model — cannot mistake it for local time.
fn utc_iso(ts: &str) -> serde_json::Value {
    let ts = ts.trim();
    if ts.is_empty() {
        serde_json::Value::Null
    } else if ts.ends_with('Z') {
        serde_json::Value::String(ts.to_string())
    } else {
        serde_json::Value::String(format!("{ts}Z"))
    }
}

fn compact_entity_matches(recognition_details: &serde_json::Value) -> serde_json::Value {
    let Some(matches) = recognition_details
        .get("entityMatches")
        .and_then(|value| value.as_array())
    else {
        return serde_json::Value::Array(Vec::new());
    };
    serde_json::Value::Array(
        matches
            .iter()
            .filter_map(|item| {
                let mut map = serde_json::Map::new();
                insert_if_useful(
                    &mut map,
                    "entity_id",
                    item.get("entityId")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null),
                );
                insert_if_useful(
                    &mut map,
                    "display_name",
                    item.get("displayName")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null),
                );
                insert_if_useful(
                    &mut map,
                    "name",
                    item.get("name").cloned().unwrap_or(serde_json::Value::Null),
                );
                insert_if_useful(
                    &mut map,
                    "matched_text",
                    item.get("match")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null),
                );
                if map.is_empty() {
                    None
                } else {
                    Some(serde_json::Value::Object(map))
                }
            })
            .collect(),
    )
}

fn compact_triggered_content(
    article_ids: &serde_json::Value,
    dialog_paths: &serde_json::Value,
    articles: &serde_json::Value,
) -> serde_json::Value {
    let mut article_list = Vec::new();
    let mut dialog_list = Vec::new();
    let mut event_list = Vec::new();

    if let Some(ids) = article_ids.as_array() {
        for id_value in ids {
            let Some(id) = id_value.as_str() else {
                continue;
            };
            if let Some(rest) = id.strip_prefix("qa-") {
                if !article_list.iter().any(|item: &serde_json::Value| {
                    item.get("id").and_then(|v| v.as_str()) == Some(rest)
                }) {
                    article_list.push(serde_json::json!({ "id": rest }));
                }
            } else if let Some(rest) = id.strip_prefix("dn-") {
                let mut parts = rest.split('-');
                let dialog_id = parts.next().unwrap_or("");
                let node_id = parts.next().unwrap_or("");
                let mut map = serde_json::Map::new();
                insert_if_useful(
                    &mut map,
                    "dialog_id",
                    serde_json::Value::String(dialog_id.to_string()),
                );
                insert_if_useful(
                    &mut map,
                    "node_id",
                    serde_json::Value::String(node_id.to_string()),
                );
                if !map.is_empty() {
                    dialog_list.push(serde_json::Value::Object(map));
                }
            } else if let Some(rest) = id.strip_prefix("e-") {
                event_list.push(serde_json::json!({ "id": rest }));
            }
        }
    }

    if let Some(dialogs) = articles.get("dialog").and_then(|value| value.as_array()) {
        for dialog in dialogs {
            let mut map = serde_json::Map::new();
            insert_if_useful(
                &mut map,
                "dialog_id",
                dialog
                    .get("dialogId")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
            );
            insert_if_useful(
                &mut map,
                "dialog_name",
                dialog
                    .get("dialogName")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
            );
            insert_if_useful(
                &mut map,
                "node_id",
                dialog
                    .get("nodeId")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
            );
            insert_if_useful(
                &mut map,
                "node_name",
                dialog
                    .get("nodeName")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
            );
            insert_if_useful(
                &mut map,
                "status",
                dialog
                    .get("dialogStatus")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
            );
            insert_if_useful(
                &mut map,
                "node_type",
                dialog
                    .get("nodeType")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
            );
            if !map.is_empty() {
                dialog_list.push(serde_json::Value::Object(map));
            }
        }
    }

    if let Some(qas) = articles.get("qa").and_then(|value| value.as_array()) {
        for qa in qas {
            let mut map = serde_json::Map::new();
            insert_if_useful(
                &mut map,
                "id",
                qa.get("articleId")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
            );
            if !map.is_empty() {
                article_list.push(serde_json::Value::Object(map));
            }
        }
    }

    if let Some(events) = articles.get("event").and_then(|value| value.as_array()) {
        for event in events {
            let mut map = serde_json::Map::new();
            insert_if_useful(
                &mut map,
                "id",
                event
                    .get("eventId")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
            );
            insert_if_useful(
                &mut map,
                "name",
                event
                    .get("eventName")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
            );
            if !map.is_empty() {
                event_list.push(serde_json::Value::Object(map));
            }
        }
    }

    let mut map = serde_json::Map::new();
    insert_if_useful(&mut map, "articles", serde_json::Value::Array(article_list));
    insert_if_useful(&mut map, "dialogs", serde_json::Value::Array(dialog_list));
    insert_if_useful(&mut map, "events", serde_json::Value::Array(event_list));
    insert_if_useful(&mut map, "dialog_paths", dialog_paths.clone());
    serde_json::Value::Object(map)
}

fn compact_turn(row: &serde_json::Value, is_feedback_target: bool) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    let interaction_type = row
        .get("interactionType")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let answer_text = row
        .get("botOutput")
        .and_then(|v| v.as_str())
        .map(strip_html_text)
        .unwrap_or_default();
    let triggered_content = compact_triggered_content(
        row.get("articleIds").unwrap_or(&serde_json::Value::Null),
        row.get("dialogPaths").unwrap_or(&serde_json::Value::Null),
        row.get("articles").unwrap_or(&serde_json::Value::Null),
    );
    let entity_matches = compact_entity_matches(
        row.get("recognitionDetails")
            .unwrap_or(&serde_json::Value::Null),
    );

    insert_if_useful(
        &mut map,
        "log_id",
        row.get("logId").cloned().unwrap_or(serde_json::Value::Null),
    );
    insert_if_useful(
        &mut map,
        "turn_kind",
        row.get("turnKind")
            .cloned()
            .unwrap_or(serde_json::Value::Null),
    );
    insert_if_useful(
        &mut map,
        "type",
        serde_json::Value::String(interaction_type.to_string()),
    );
    insert_if_useful(
        &mut map,
        "user_text",
        row.get("userText")
            .cloned()
            .unwrap_or(serde_json::Value::Null),
    );
    insert_if_useful(
        &mut map,
        "answer_text",
        serde_json::Value::String(answer_text),
    );
    insert_if_useful(
        &mut map,
        "recognition_type",
        row.get("recognitionType")
            .cloned()
            .unwrap_or(serde_json::Value::Null),
    );
    insert_if_useful(
        &mut map,
        "recognition_quality",
        row.get("recognitionQuality")
            .cloned()
            .unwrap_or(serde_json::Value::Null),
    );
    insert_if_useful(&mut map, "triggered_content", triggered_content);
    insert_if_useful(&mut map, "entity_matches", entity_matches);
    // Only ever emitted as `true`. Writing `false` on every other turn cost a lot
    // of repeated tokens to say nothing, and `feedback_targets` already lists them.
    if is_feedback_target {
        map.insert(
            "is_feedback_target".to_string(),
            serde_json::Value::Bool(true),
        );
    }
    serde_json::Value::Object(map)
}

fn build_feedback_targets(rows: &[serde_json::Value]) -> Vec<serde_json::Value> {
    let mut targets = Vec::new();
    for (idx, row) in rows.iter().enumerate() {
        let feedback_info = row
            .get("feedbackInfoRaw")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if feedback_info.trim().is_empty() {
            continue;
        }
        let Some(score) = feedback_score(feedback_info) else {
            continue;
        };
        if score != -1 && score != 1 {
            continue;
        }

        let origin_uuid = feedback_origin_id(feedback_info);
        let origin_idx = if origin_uuid.is_empty() {
            None
        } else {
            rows.iter().position(|candidate| {
                candidate
                    .get("interactionUuid")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    == origin_uuid
            })
        };
        let target_idx = origin_idx.or_else(|| {
            rows[..idx].iter().rposition(|candidate| {
                !candidate
                    .get("botOutput")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .is_empty()
                    && candidate
                        .get("interactionType")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        != "Feedback"
            })
        });
        let target = target_idx.and_then(|i| rows.get(i));
        let nearest_user_question = target_idx.and_then(|target_i| {
            rows[..=target_i]
                .iter()
                .rposition(|candidate| {
                    !candidate
                        .get("userText")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .is_empty()
                        && candidate
                            .get("interactionType")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            != "Feedback"
                })
                .and_then(|user_i| rows.get(user_i))
                .and_then(|candidate| candidate.get("userText"))
                .cloned()
        });

        targets.push(serde_json::json!({
            "feedbackLogId": row.get("logId").cloned().unwrap_or(serde_json::Value::Null),
            "feedbackScore": score,
            "feedbackType": if score < 0 { "negative" } else { "positive" },
            "feedbackInfo": row.get("feedbackInfo").cloned().unwrap_or(serde_json::Value::Null),
            "originatingInteractionUuid": if origin_uuid.is_empty() { serde_json::Value::Null } else { serde_json::Value::String(origin_uuid) },
            "targetIndex": target_idx.map(|i| i as i64),
            "targetLogId": target.and_then(|t| t.get("logId")).cloned().unwrap_or(serde_json::Value::Null),
            "targetInteractionUuid": target.and_then(|t| t.get("interactionUuid")).cloned().unwrap_or(serde_json::Value::Null),
            "targetUserQuestion": nearest_user_question.unwrap_or(serde_json::Value::Null),
            "targetBotAnswer": target.and_then(|t| t.get("botOutput")).cloned().unwrap_or(serde_json::Value::Null),
            "targetRecognitionType": target.and_then(|t| t.get("recognitionType")).cloned().unwrap_or(serde_json::Value::Null),
            "targetRecognitionQuality": target.and_then(|t| t.get("recognitionQuality")).cloned().unwrap_or(serde_json::Value::Null),
            "targetArticleIds": target.and_then(|t| t.get("articleIds")).cloned().unwrap_or(serde_json::Value::Null),
            "targetDialogPaths": target.and_then(|t| t.get("dialogPaths")).cloned().unwrap_or(serde_json::Value::Null),
            "targetTriggeredContent": target.map(|t| compact_triggered_content(
                t.get("articleIds").unwrap_or(&serde_json::Value::Null),
                t.get("dialogPaths").unwrap_or(&serde_json::Value::Null),
                t.get("articles").unwrap_or(&serde_json::Value::Null),
            )).unwrap_or(serde_json::Value::Null),
            "targetEntityMatches": target.map(|t| compact_entity_matches(
                t.get("recognitionDetails").unwrap_or(&serde_json::Value::Null),
            )).unwrap_or(serde_json::Value::Null),
            "targetResolution": if target_idx.is_some() { if origin_idx.is_some() { "originatingInteractionId" } else { "previousBotOutputFallback" } } else { "none" },
        }));
    }
    targets
}

/// Deliberately *not* called `role` with `user`/`assistant` values: a CAI row
/// usually holds a question **and** its answer, so it is not a chat message. The
/// old naming looked like the chat convention while mostly meaning "both".
fn turn_kind_for_interaction(
    interaction_type: &str,
    user_text: &str,
    bot_output: &str,
) -> &'static str {
    if interaction_type == "Feedback" {
        "feedback"
    } else if !user_text.trim().is_empty() && bot_output.trim().is_empty() {
        "user_only"
    } else if user_text.trim().is_empty() && !bot_output.trim().is_empty() {
        "bot_only"
    } else if !user_text.trim().is_empty() || !bot_output.trim().is_empty() {
        "user_and_bot"
    } else {
        "system"
    }
}

/// Turns free text into a filename-safe slug: "Opening hours?" → "opening-hours".
/// `max_len` is a byte cap, applied only after a whole char has been pushed, so
/// the result is never cut mid-character.
fn filename_slug(input: &str, max_len: usize) -> String {
    let mut out = String::new();
    for ch in input.chars() {
        if ch.is_alphanumeric() {
            out.extend(ch.to_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
        if out.len() >= max_len {
            break;
        }
    }
    out.trim_matches('-').to_string()
}

/// Bytes per token, the usual rough ratio for prose. Only used to tell the user
/// whether a file will fit in a context window.
const AI_EXPORT_BYTES_PER_TOKEN: i64 = 4;
/// Crude per-turn size used *before* the export runs, when only the session and
/// interaction counts are known. The post-export figure uses real bytes.
const AI_EXPORT_EST_BYTES_PER_TURN: i64 = 450;
/// Above this the export is warned about — larger than most context windows.
const AI_EXPORT_LARGE_TOKENS: i64 = 200_000;

/// A `record_type: "export_header"` first line. Everything that is identical for
/// the whole export lives here instead of being repeated on every session line,
/// and the legend documents the fields a reader would otherwise have to guess at.
/// What to put in the file, beyond which conversations.
///
/// A struct of its own rather than fields on `GetSessionsArgs`, which is the
/// Insights scope-cache fingerprint: an export preference has no business
/// dropping a resolved result set.
#[derive(Deserialize, Default, Debug, Clone)]
#[serde(rename_all = "camelCase")]
struct AiExportOptions {
    /// Only the interactions the search actually matched, rather than every
    /// turn of every matching conversation.
    ///
    /// Honoured only when something *did* narrow the search — see
    /// `SessionFilterQuery::match_rows`. With no query and no pill every
    /// interaction is a match, and "matched turns only" would silently mean
    /// "everything" under a label claiming otherwise.
    #[serde(default)]
    matched_turns_only: bool,
    /// Each turn's context variables (`contexts`), written on the first turn
    /// and again only where the set changes — see [`AiExportTags`].
    #[serde(default)]
    include_contexts: bool,
    /// Each answer's `OutputMetadata`, as `meta:` filter keys.
    #[serde(default)]
    include_metadata: bool,
}

/// Which per-turn tag sets go into the file. Off by default: both are bulky,
/// and most questions put to a model about a conversation do not need them.
#[derive(Default, Debug, Clone, Copy)]
struct AiExportTags {
    contexts: bool,
    metadata: bool,
}

/// A turn's context variables as `{name: value}`, empty values left out —
/// the same `{name, value}` array `context_index` is built from.
fn ai_export_context_map(raw: &str) -> serde_json::Map<String, serde_json::Value> {
    let mut map = serde_json::Map::new();
    let t = raw.trim();
    if t.is_empty() || t == "[]" || t == "null" {
        return map;
    }
    if let Ok(items) = serde_json::from_str::<Vec<CsvContext>>(t) {
        for c in items {
            let name = c.name.as_deref().unwrap_or("").trim();
            let value = c.value.as_deref().unwrap_or("").trim();
            if !name.is_empty() && !value.is_empty() {
                map.insert(name.to_string(), serde_json::Value::String(value.to_string()));
            }
        }
    }
    map
}

/// An answer's metadata as `{key: value}`, read by `metadata_index_rows` so
/// the keys are spelled exactly as `meta:"key"="value"` in the query: nested
/// values flattened to `key.sub`, per-message ids and clocks left out.
fn ai_export_metadata_map(raw: &str) -> serde_json::Map<String, serde_json::Value> {
    let mut map = serde_json::Map::new();
    for (name, value) in metadata_index_rows(raw) {
        if !value.trim().is_empty() {
            map.insert(name, serde_json::Value::String(value));
        }
    }
    map
}

/// The temp table of matching `log_id`s, when the export is narrowed to them.
///
/// Deliberately not `insight_matches`: Insights holds that one on the same
/// connection across calls, and an export writing into it would quietly
/// replace the result set a dashboard is drawn from.
const AI_EXPORT_MATCH_TABLE: &str = "CREATE TEMP TABLE IF NOT EXISTS ai_export_matches (\
     log_id INTEGER PRIMARY KEY\
 )";

fn ai_export_header(
    exported_at: &str,
    search_context: &serde_json::Value,
    session_count: usize,
    matched_turns_only: bool,
    tags: AiExportTags,
) -> serde_json::Value {
    let mut header = serde_json::json!({
        "record_type": "export_header",
        "schema_version": 7,
        "exported_at": exported_at,
        "session_count": session_count,
        "search_context": search_context,
        // Stated rather than left to be inferred: the same search produces two
        // very different files, and a model reading one has no way to tell
        // which without being told.
        "interaction_scope": if matched_turns_only {
            "matched_turns"
        } else {
            "whole_conversations"
        },
        "legend": {
            "format": "JSONL. This header is line 1; each following line is one conversation, as record_type 'session' with a 0-based session_index. Conversations are ordered newest first; turns within a conversation are oldest first.",
            "completeness": "session_count is how many conversation lines to expect. Fewer means the file was truncated.",
            "timestamps": "UTC, ISO-8601 with a trailing Z.",
            "turn_kind": "user_and_bot = one row holding a question and the answer to it (the common case, because that is how the source logs one exchange); user_only / bot_only = only one side present; feedback = a thumbs up/down row; system = neither.",
            "type": "The source system's own interaction type, e.g. 'QA' or 'Feedback'.",
            "recognition_quality": "How confident the bot was that it matched the user's question, 0-100. Compare against search_context.lowRecogThreshold.",
            "recognition_type": "How the answer was found, e.g. 'Entity Recognition'. Absent when nothing matched — that is a failed answer.",
            "triggered_content": "Which published content produced the answer: articles[].id, dialogs[] (dialog and node; status 'End' means the conversation finished there), events[].",
            "entity_matches": "Entities the recognizer found in the user's text, with the text that matched.",
            "feedback_targets": "Each thumbs up/down already joined to the answer it rated, so this join does not need redoing. target_resolution says how certain that join is: 'originatingInteractionId' = the log stated it; 'previousBotOutputFallback' = inferred from the preceding answer, so treat it as probable rather than certain.",
            "is_feedback_target": "Present as true only on turns that received feedback; absent on all others.",
            "tags_included": "Which per-turn tag sets this file carries. A set marked false was not exported, so its absence on a turn says nothing about the conversation.",
            "interaction_scope": "whole_conversations = every turn of each matching conversation. matched_turns = only the turns that satisfied the search, so a conversation's chat_trace is a subset of it and the turns around a match are not present.",
            "query": "search_context.query is a boolean expression, evaluated strictly left to right with parentheses overriding: upper-case AND / OR / NOT join the terms, qa-<n> is an Article, dn-<n> a Dialog, dn-<d>-<n> one of its nodes, entity:<name> an entity the recognizer fired, ctx:\"<key>\"=\"<value>\" / meta:\"<key>\"=\"<value>\" a context or metadata value the conversation carried (\"*\" = any value), and anything else is free text (space = all of these words in one message, | = either group, \"...\" = that exact phrase). AND means both somewhere in the conversation, not both in the same turn.",
            "conventions": "Empty fields are omitted rather than sent as null, so a missing key means no value. Answer HTML has been stripped to plain text."
        },
    });
    // Stated even when empty: without it a reader cannot tell "no context" from
    // "context not exported".
    header["tags_included"] = serde_json::json!({
        "contexts": tags.contexts,
        "metadata": tags.metadata,
    });
    if let Some(legend) = header["legend"].as_object_mut() {
        if tags.contexts {
            legend.insert("contexts".into(), serde_json::json!(
                "The context variables the session carried at that turn, as {name: value} — the same names and values ctx:\"<key>\"=\"<value>\" in the query refers to. Written on the first turn that has any and again only on a turn where the set changed, always as the whole set; a turn without it carries the most recent set above it."
            ));
        }
        if tags.metadata {
            legend.insert("metadata".into(), serde_json::json!(
                "The metadata the answer on that turn carried, as {key: value}, configured on the Article or Dialog node that produced it — the keys meta:\"<key>\"=\"<value>\" in the query refers to. Nested values are flattened to key.sub; per-message ids and timestamps are left out. Present only on turns whose answer had any."
            ));
        }
    }
    header
}

/// Save-dialog default name: the search term, so exports are identifiable without
/// opening them. Depends on nothing but the args, which is why the save dialog can
/// open before the result set is queried.
fn suggested_ai_export_name(query: &str) -> String {
    let term = filename_slug(query, 60);
    if term.is_empty() {
        "conversation-analysis-export.jsonl".to_string()
    } else {
        format!("{term}.jsonl")
    }
}

#[tauri::command]
async fn export_conversations_for_ai(
    app: AppHandle,
    db_state: State<'_, SharedDbState>,
    args: GetSessionsArgs,
    options: Option<AiExportOptions>,
) -> Result<ConversationAiExportResult, String> {
    let options = options.unwrap_or_default();
    use tauri_plugin_dialog::DialogExt;
    use tokio::sync::oneshot;

    // Identical for every record, so build it once instead of per session.
    let mut search_context = serde_json::json!({
        "filter": args.filter.clone(),
        "query": args.query.clone(),
        "queryRegex": args.query_regex.unwrap_or(false),
        "queryScope": args.query_scope.clone(),
        "queryEntities": args.query_entities.unwrap_or(false),
        "dateFrom": args.date_from.clone(),
        "dateTo": args.date_to.clone(),
        "contextFilters": args.context_filters.clone(),
        "metadataFilters": args.metadata_filters.clone(),
        "lowRecogThreshold": args.low_recog_threshold.unwrap_or(60).clamp(1, 99),
    });
    let query_text = args.query.clone().unwrap_or_default();

    let canceled = || ConversationAiExportResult {
        ok: false,
        canceled: true,
        jsonl_path: None,
        session_count: 0,
        feedback_count: 0,
        interaction_count: 0,
        bytes: 0,
        estimated_tokens: 0,
    };

    // Ask where to save first. The suggested name needs only the search term, so
    // the dialog opens immediately rather than after querying the whole result set
    // — and cancelling here costs no query at all.
    let (tx, rx) = oneshot::channel::<Option<PathBuf>>();
    app.dialog()
        .file()
        .add_filter("JSONL", &["jsonl"])
        .set_file_name(suggested_ai_export_name(&query_text))
        .save_file(move |path| {
            let p = path.and_then(|fp| fp.into_path().ok());
            let _ = tx.send(p);
        });
    let Some(mut jsonl_path) = rx.await.ok().flatten() else {
        return Ok(canceled());
    };
    if jsonl_path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
        jsonl_path.set_extension("jsonl");
    }

    // From here on the command is one long await with two genuinely slow phases
    // in it, and the renderer cannot see the boundary between them — or tell
    // "the save dialog is open" from "it is working" — without being told.
    let _ = app.emit(
        AI_EXPORT_PROGRESS_EVENT,
        serde_json::json!({ "phase": "querying" }),
    );

    let db = db_state.inner().clone();
    let want_matched = options.matched_turns_only;
    let tags = AiExportTags {
        contexts: options.include_contexts,
        metadata: options.include_metadata,
    };
    let (sessions, search_mode, planned_turns, narrowed) =
        tauri::async_runtime::spawn_blocking(move || {
        let state = db.lock().map_err(|e| e.to_string())?;
        let conn = state.conn.as_ref().ok_or("No database open.")?;
        let filter_query = build_session_filter_query(conn, &args)?;
        let params_ref: Vec<&dyn ToSql> =
            filter_query.param_values.iter().map(|b| b.as_ref()).collect();
        let sql = format!(
            r#"WITH
base_sessions AS (
    SELECT s.*
    FROM session_summary s
    {base_where}
)
{search_cte},
filtered_sessions AS (
    {filtered_from}
)
SELECT
    p.session_uuid,
    p.first_ts,
    p.last_ts,
    p.interaction_count,
    p.culture,
    p.first_user_message,
    p.has_neg_feedback,
    p.has_pos_feedback
FROM filtered_sessions p
ORDER BY p.first_ts DESC"#,
            base_where = filter_query.base_where.as_str(),
            search_cte = filter_query.search_cte.as_str(),
            filtered_from = filter_query.filtered_from.as_str(),
        );

        let sessions = {
            let mut stmt = conn.prepare(&sql).map_err(|e| format!("Export query error: {e}"))?;
            let mut rows = stmt
                .query(params_ref.as_slice())
                .map_err(|e| format!("Export query error: {e}"))?;
            let mut sessions = Vec::new();
            while let Some(row) = rows.next().map_err(|e| format!("Export query error: {e}"))? {
                let session_uuid = row.get::<_, Option<String>>(0).unwrap_or(None).unwrap_or_default();
                if session_uuid.is_empty() {
                    continue;
                }
                sessions.push(serde_json::json!({
                    "sessionUuid": session_uuid,
                    "firstTs": row.get::<_, Option<String>>(1).unwrap_or(None).unwrap_or_default(),
                    "lastTs": row.get::<_, Option<String>>(2).unwrap_or(None).unwrap_or_default(),
                    "interactionCount": row.get::<_, Option<i64>>(3).unwrap_or(None).unwrap_or(0),
                    "culture": row.get::<_, Option<String>>(4).unwrap_or(None).unwrap_or_default(),
                    "firstUserMessage": row.get::<_, Option<String>>(5).unwrap_or(None).unwrap_or_default(),
                    "hasNegFeedback": row.get::<_, Option<i64>>(6).unwrap_or(None).unwrap_or(0) == 1,
                    "hasPosFeedback": row.get::<_, Option<i64>>(7).unwrap_or(None).unwrap_or(0) == 1,
                }));
            }
            sessions
        };

        // ── The matching turns, when they were asked for ──
        //
        // Honoured only when something actually narrowed the search.
        // `match_rows` is `None` when no query and no pill was set, and then
        // every interaction *is* a match — so "matched turns only" would mean
        // "everything" under a label claiming otherwise. The renderer disables
        // the option in that case; this is what makes the file honest even if
        // it is asked for anyway.
        let narrowed = want_matched && filter_query.match_rows.is_some();
        if narrowed {
            let match_rows = filter_query.match_rows.as_deref().unwrap_or("");
            conn.execute_batch(&format!(
                "DROP TABLE IF EXISTS ai_export_matches; {AI_EXPORT_MATCH_TABLE}"
            ))
            .map_err(|e| format!("Export scope error: {e}"))?;
            let sql = format!(
                r#"WITH
base_sessions AS (
    SELECT s.*
    FROM session_summary s
    {base_where}
)
{search_cte},
filtered_sessions AS (
    {filtered_from}
)
INSERT OR IGNORE INTO ai_export_matches (log_id)
SELECT m.match_log_id
FROM ({match_rows}) m
JOIN filtered_sessions p ON p.session_uuid = m.session_uuid
WHERE m.match_log_id IS NOT NULL"#,
                base_where = filter_query.base_where.as_str(),
                search_cte = filter_query.search_cte.as_str(),
                filtered_from = filter_query.filtered_from.as_str(),
            );
            conn.execute(&sql, params_ref.as_slice())
                .map_err(|e| format!("Export scope error: {e}"))?;
        } else {
            // A previous narrowed export on this connection would otherwise
            // still be there, and the writer decides by table name alone.
            conn.execute_batch("DROP TABLE IF EXISTS ai_export_matches")
                .map_err(|e| format!("Export scope error: {e}"))?;
        }

        let planned_turns = if narrowed {
            conn.query_row("SELECT COUNT(*) FROM ai_export_matches", [], |r| r.get::<_, i64>(0))
                .unwrap_or(0)
        } else {
            sessions
                .iter()
                .filter_map(|s| s.get("interactionCount").and_then(|v| v.as_i64()))
                .sum::<i64>()
        };
        Ok::<_, String>((
            sessions,
            filter_query.search_mode.clone(),
            planned_turns,
            narrowed,
        ))
    })
    .await
    .map_err(|e| e.to_string())??;

    // A search can match far more than any model can read. Say so before the write,
    // which is the part that actually costs time.
    let planned_tokens = (planned_turns * AI_EXPORT_EST_BYTES_PER_TURN) / AI_EXPORT_BYTES_PER_TOKEN;
    if planned_tokens > AI_EXPORT_LARGE_TOKENS {
        let (ask_tx, ask_rx) = oneshot::channel::<bool>();
        app.dialog()
            .message(format!(
                "This export covers {} conversations and about {} interactions — very roughly {}k tokens.\n\nThat is larger than most model context windows. Narrowing the search first, or analysing the file with a script instead of pasting it, will work better.",
                sessions.len(),
                planned_turns,
                planned_tokens / 1000,
            ))
            .title("Large export")
            .buttons(tauri_plugin_dialog::MessageDialogButtons::OkCancelCustom(
                "Export anyway".to_string(),
                "Cancel".to_string(),
            ))
            .show(move |confirmed| {
                let _ = ask_tx.send(confirmed);
            });
        if !ask_rx.await.unwrap_or(false) {
            return Ok(canceled());
        }
    }

    if let Some(map) = search_context.as_object_mut() {
        map.insert(
            "resolvedSearchMode".to_string(),
            serde_json::Value::String(search_mode),
        );
    }
    let _ = app.emit(
        AI_EXPORT_PROGRESS_EVENT,
        serde_json::json!({
            "phase": "writing",
            "sessionCount": sessions.len(),
            "interactionCount": planned_turns,
        }),
    );

    let jsonl_path_for_work = jsonl_path.clone();
    let db = db_state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = db.lock().map_err(|e| e.to_string())?;
        let conn = state.conn.as_ref().ok_or("No database open.")?;
        // Buffered on purpose. `serde_json::to_writer` emits many tiny writes per
        // record, and straight onto an unbuffered File that is one syscall each —
        // measured at 8.5s vs 2.4s for 5k sessions, i.e. ~73% of the export was
        // syscall overhead. The remaining time is the query and JSON build.
        let file = fs::File::create(&jsonl_path_for_work)
            .map_err(|e| format!("Cannot create export file: {e}"))?;
        let mut out = std::io::BufWriter::new(file);
        let counts = write_ai_export(
            conn,
            &sessions,
            &search_context,
            if narrowed { Some("ai_export_matches") } else { None },
            tags,
            &mut out,
        )?;

        out.flush()
            .map_err(|e| format!("Cannot finish export file: {e}"))?;
        let bytes = out
            .get_ref()
            .metadata()
            .map(|m| m.len() as i64)
            .unwrap_or(0);

        Ok(ConversationAiExportResult {
            ok: true,
            canceled: false,
            jsonl_path: Some(jsonl_path_for_work.to_string_lossy().into_owned()),
            session_count: sessions.len() as i64,
            feedback_count: counts.feedback_count,
            interaction_count: counts.interaction_count,
            bytes,
            estimated_tokens: bytes / AI_EXPORT_BYTES_PER_TOKEN,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

struct AiExportCounts {
    interaction_count: i64,
    feedback_count: i64,
}

/// Writes the JSONL body: one header line, then one line per session. Split out
/// from the command so the on-disk format is testable without a save dialog.
fn write_ai_export(
    conn: &Connection,
    sessions: &[serde_json::Value],
    search_context: &serde_json::Value,
    // `match_table`: when set, the name of a temp table of matching `log_id`s
    // to restrict each conversation's turns to. Passed in rather than
    // re-derived here, so this stays a plain function over a `Connection` and
    // remains testable without a save dialog.
    match_table: Option<&str>,
    tags: AiExportTags,
    out: &mut impl Write,
) -> Result<AiExportCounts, String> {
    let exported_at = now_iso();
    let mut interaction_total = 0i64;
    let mut feedback_total = 0i64;

    // Line 1 carries everything that is constant for the export, so the
    // session lines below hold only what actually varies.
    let header = ai_export_header(
        &exported_at,
        search_context,
        sessions.len(),
        match_table.is_some(),
        tags,
    );
    serde_json::to_writer(&mut *out, &header)
        .map_err(|e| format!("Cannot write export header: {e}"))?;
    writeln!(out).map_err(|e| format!("Cannot write export file: {e}"))?;

    {
        // Prepared once; re-run per session instead of re-parsing the SQL.
        //
        // The join to the match table is the only difference between the two
        // scopes. `idx_session_ts` still drives, and the table is a
        // `log_id`-keyed temp table, so the restriction is a point lookup per
        // row rather than a second scan.
        let narrow = match match_table {
            Some(t) => format!(" AND log_id IN (SELECT log_id FROM {t})"),
            None => String::new(),
        };
        // Read only when asked for: the context is a lookup into
        // `context_blobs` per row, and neither column is small.
        let ctx_col = if tags.contexts { CONTEXTS_EXPR } else { "''" };
        let meta_col = if tags.metadata { "output_metadata" } else { "''" };
        let mut inter_stmt = conn
            .prepare_cached(
                &format!(
                    r#"SELECT
                log_id, interaction_uuid, timestamp_start,
                main_interaction_type, interaction_value, output_text,
                article_ids, dialog_paths, recognition_type, recognition_quality,
                articles, feedback_info, recognition_details,
                {ctx_col}, {meta_col}
            FROM interactions i
            WHERE session_uuid = ?1{narrow}
            ORDER BY log_id ASC"#
                ),
            )
            .map_err(|e| format!("Prepare interactions export error: {e}"))?;
        for (session_index, session) in sessions.iter().enumerate() {
            let session_uuid = session
                .get("sessionUuid")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let mapped = inter_stmt
                .query_map(params![session_uuid], |row| {
                    let interaction_type = row.get::<_, String>(3).unwrap_or_default();
                    let user_text = row.get::<_, String>(4).unwrap_or_default();
                    let bot_output = row.get::<_, String>(5).unwrap_or_default();
                    let feedback_info = row.get::<_, String>(11).unwrap_or_default();
                    Ok(serde_json::json!({
                        "logId": row.get::<_, i64>(0).unwrap_or(0),
                        "interactionUuid": row.get::<_, String>(1).unwrap_or_default(),
                        "timestampStart": row.get::<_, String>(2).unwrap_or_default(),
                        "turnKind": turn_kind_for_interaction(&interaction_type, &user_text, &bot_output),
                        "interactionType": interaction_type,
                        "userText": user_text,
                        "botOutput": bot_output,
                        "articleIds": json_or_text(&row.get::<_, String>(6).unwrap_or_default()),
                        "dialogPaths": json_or_text(&row.get::<_, String>(7).unwrap_or_default()),
                        "recognitionType": row.get::<_, String>(8).unwrap_or_default(),
                        "recognitionQuality": row.get::<_, f64>(9).unwrap_or(0.0),
                        "articles": json_or_text(&row.get::<_, String>(10).unwrap_or_default()),
                        "feedbackInfo": json_or_text(&feedback_info),
                        "feedbackInfoRaw": feedback_info,
                        "recognitionDetails": json_or_text(&row.get::<_, String>(12).unwrap_or_default()),
                        "contextsRaw": row.get::<_, String>(13).unwrap_or_default(),
                        "outputMetadataRaw": row.get::<_, String>(14).unwrap_or_default(),
                    }))
                })
                .map_err(|e| format!("Query interactions export error: {e}"))?;

            let mut conversation = Vec::new();
            for item in mapped {
                conversation.push(item.map_err(|e| format!("Read interactions export error: {e}"))?);
            }
            interaction_total += conversation.len() as i64;
            let feedback_targets = build_feedback_targets(&conversation);
            let feedback_count = feedback_targets.len() as i64;
            let target_indexes = feedback_targets
                .iter()
                .filter_map(|target| {
                    target
                        .get("targetIndex")
                        .and_then(|v| v.as_i64())
                        .map(|i| i as usize)
                })
                .collect::<std::collections::HashSet<_>>();
            let chat_trace = || -> Vec<serde_json::Value> {
                // The context barely changes between turns and CM.com repeats
                // all of it on every one, so it is written only where it
                // changes. A turn with no context at all (a feedback row,
                // typically) neither writes nor resets it.
                let mut last_ctx: Option<serde_json::Map<String, serde_json::Value>> = None;
                conversation
                    .iter()
                    .enumerate()
                    .map(|(idx, row)| {
                        let mut turn = compact_turn(row, target_indexes.contains(&idx));
                        let raw = |k: &str| row.get(k).and_then(|v| v.as_str()).unwrap_or("");
                        if let Some(map) = turn.as_object_mut() {
                            if tags.contexts {
                                let ctx = ai_export_context_map(raw("contextsRaw"));
                                if !ctx.is_empty() && last_ctx.as_ref() != Some(&ctx) {
                                    map.insert("contexts".into(), serde_json::Value::Object(ctx.clone()));
                                    last_ctx = Some(ctx);
                                }
                            }
                            if tags.metadata {
                                let meta = ai_export_metadata_map(raw("outputMetadataRaw"));
                                if !meta.is_empty() {
                                    map.insert("metadata".into(), serde_json::Value::Object(meta));
                                }
                            }
                        }
                        turn
                    })
                    .collect()
            };

            feedback_total += feedback_count;
            let compact_feedback_targets = feedback_targets
                .into_iter()
                .map(|target| {
                    let feedback_info = target
                        .get("feedbackInfo")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);
                    let target_answer = target
                        .get("targetBotAnswer")
                        .and_then(|v| v.as_str())
                        .map(strip_html_text)
                        .unwrap_or_default();
                    serde_json::json!({
                        "feedback": {
                            "score": target.get("feedbackScore").cloned().unwrap_or(serde_json::Value::Null),
                            "label": feedback_info.get("label").cloned().unwrap_or(serde_json::Value::Null),
                            "comment": feedback_info.get("comment").cloned().unwrap_or(serde_json::Value::Null),
                            "log_id": target.get("feedbackLogId").cloned().unwrap_or(serde_json::Value::Null),
                            "target_resolution": target.get("targetResolution").cloned().unwrap_or(serde_json::Value::Null),
                        },
                        "target": {
                            "log_id": target.get("targetLogId").cloned().unwrap_or(serde_json::Value::Null),
                            "user_question": target.get("targetUserQuestion").cloned().unwrap_or(serde_json::Value::Null),
                            "answer_text": target_answer,
                            "recognition_type": target.get("targetRecognitionType").cloned().unwrap_or(serde_json::Value::Null),
                            "recognition_quality": target.get("targetRecognitionQuality").cloned().unwrap_or(serde_json::Value::Null),
                            "triggered_content": target.get("targetTriggeredContent").cloned().unwrap_or(serde_json::Value::Null),
                            "entity_matches": target.get("targetEntityMatches").cloned().unwrap_or(serde_json::Value::Null),
                        },
                    })
                })
                .filter_map(prune_empty_json)
                .collect::<Vec<_>>();

            let record = serde_json::json!({
                "record_type": "session",
                "session_index": session_index,
                "session": {
                    "session_uuid": session.get("sessionUuid").cloned().unwrap_or(serde_json::Value::Null),
                    "first_ts": utc_iso(session.get("firstTs").and_then(|v| v.as_str()).unwrap_or("")),
                    "last_ts": utc_iso(session.get("lastTs").and_then(|v| v.as_str()).unwrap_or("")),
                    "culture": session.get("culture").cloned().unwrap_or(serde_json::Value::Null),
                    "feedback_count": feedback_count,
                },
                "feedback_targets": compact_feedback_targets,
                "chat_trace": chat_trace(),
            });
            // `session_index: 0` must survive pruning — it is how a reader checks
            // nothing is missing against the header's session_count.
            let record = prune_empty_json(record).unwrap_or(serde_json::Value::Null);
            serde_json::to_writer(&mut *out, &record)
                .map_err(|e| format!("Cannot write export JSON: {e}"))?;
            writeln!(out).map_err(|e| format!("Cannot write export file: {e}"))?;
        }
    }

    Ok(AiExportCounts {
        interaction_count: interaction_total,
        feedback_count: feedback_total,
    })
}

#[tauri::command]
async fn get_context_options(
    db_state: State<'_, SharedDbState>,
) -> Result<Vec<ContextOption>, String> {
    tag_options(db_state, "context_index").await
}

/// Enough entities for a searchable picker, and a bound on the payload.
///
/// A real export runs to a few hundred; the cap is there so a pathological
/// database cannot send tens of thousands of rows across the bridge, not
/// because anyone is expected to reach it. Ordered by conversation count, so
/// what is dropped is what nobody has ever searched for.
const ENTITY_OPTION_LIMIT: i64 = 2000;

/// One entity, with how many conversations triggered it — and its CM.com id.
///
/// Two features off one scan. The conversation-search filter wants the names
/// and their counts; the Content tab wants the id, because an entity export CSV
/// has no id column at all and this is the only place in the app one exists.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct EntityOption {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    entity_id: Option<i64>,
    count: i64,
}

/// Every entity the imported conversations have ever triggered.
///
/// `entity_index` deliberately carries **no secondary index** — see its schema
/// comment: every extra b-tree there is a per-row tax on import, and this is
/// the only query that would want one. So this is a full scan, run once when
/// the picker is first opened and cached in the renderer, exactly as the
/// context and metadata options already are.
///
/// `MIN(entity_id)` rather than a group key: the id is a property of the
/// entity, not of the row, but a null in one row must not split the group or
/// lose the id the other rows carry.
#[tauri::command]
async fn get_entity_options(
    db_state: State<'_, SharedDbState>,
) -> Result<Vec<EntityOption>, String> {
    let db = db_state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = db.lock().map_err(|e| e.to_string())?;
        let conn = state.conn.as_ref().ok_or("No database open.")?;
        if !table_exists(conn, "entity_index") {
            return Ok(Vec::new());
        }
        let mut stmt = conn
            .prepare(
                "SELECT name, MIN(entity_id), COUNT(DISTINCT session_uuid) AS c \
                 FROM entity_index \
                 WHERE name != '' \
                 GROUP BY name \
                 ORDER BY c DESC, name ASC \
                 LIMIT ?1",
            )
            .map_err(|e| format!("Entity options error: {e}"))?;
        let rows = stmt
            .query_map([ENTITY_OPTION_LIMIT], |row| {
                Ok(EntityOption {
                    name: row.get::<_, String>(0)?,
                    entity_id: row.get::<_, Option<i64>>(1)?,
                    count: row.get::<_, i64>(2)?,
                })
            })
            .map_err(|e| format!("Entity options error: {e}"))?;
        Ok(rows.filter_map(|r| r.ok()).collect::<Vec<_>>())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The same aggregate over `metadata_index`, feeding the Metadata filter.
#[tauri::command]
async fn get_metadata_options(
    db_state: State<'_, SharedDbState>,
) -> Result<Vec<ContextOption>, String> {
    tag_options(db_state, "metadata_index").await
}

/// Distinct `name × value` pairs with session counts, plus a synthetic
/// `__not_set__` value per name.
///
/// `table` is never user-supplied — the two commands above pass a literal, so
/// interpolating it into the SQL is safe. Shared because the Context and
/// Metadata filters are the same aggregate over two identically shaped tables.
async fn tag_options(
    db_state: State<'_, SharedDbState>,
    table: &'static str,
) -> Result<Vec<ContextOption>, String> {
    let db = db_state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = db.lock().map_err(|e| e.to_string())?;
        let conn = state.conn.as_ref().ok_or("No database open.")?;
        tag_option_rows(conn, table)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The chips one tag table offers, with their session counts.
///
/// Split out of [`tag_options`] so the two queries can be tested without a
/// Tauri `State` — the per-name cap and the any/not-set pair are both rules
/// that only show themselves in the rows that come back.
fn tag_option_rows(conn: &Connection, table: &str) -> Result<Vec<ContextOption>, String> {
    // Regular options: name × value with per-value session counts.
    //
    // The cap is **per name**, which is the whole point. It used to be one
    // global `LIMIT 500` over `ORDER BY name, value`, so a single key with
    // thousands of distinct values (`conversation_id`) consumed the entire
    // budget and every key sorting after it came back with no values at all —
    // visible in the UI as a long tail of keys offering only "not set". A
    // per-name cap means no key can crowd out another, and ordering each name's
    // values by count means a capped key keeps the ones worth filtering on.
    let mut stmt = conn
        .prepare(&format!(
            "SELECT name, value, session_count FROM (\
               SELECT name, value, COUNT(DISTINCT session_uuid) AS session_count, \
                      ROW_NUMBER() OVER (\
                        PARTITION BY name ORDER BY COUNT(DISTINCT session_uuid) DESC, value ASC\
                      ) AS rank_in_name \
               FROM {table} \
               GROUP BY name, value\
             ) WHERE rank_in_name <= {TAG_VALUES_PER_NAME} \
             ORDER BY name ASC, value ASC",
        ))
        .map_err(|e| format!("Prepare error: {e}"))?;

    let mut opts: Vec<ContextOption> = stmt
        .query_map([], |row| {
            Ok(ContextOption {
                name:  row.get(0)?,
                value: row.get(1)?,
                count: row.get(2)?,
            })
        })
        .map_err(|e| format!("Query error: {e}"))?
        .filter_map(|r| r.ok())
        .filter(|o| !o.name.is_empty())
        .collect();

    // The two whole-key options, from one pass: "any" is the sessions that carry
    // the key at all, "not set" is the rest.
    //
    // "any" exists because with a per-name cap — and, more often, with a key
    // that simply has a lot of values — picking every chip by hand is not a
    // realistic way to ask "was this set?". It is also the only way to express
    // the complement of "not set" once a key has more values than are shown.
    // `session_summary` holds exactly one row per session, so this is the same
    // number `COUNT(DISTINCT session_uuid) FROM interactions` returns — without
    // walking `idx_session_ts` over every interaction in the database to
    // rediscover it. Measured on a 149k-interaction database: 234 ms to 11 ms,
    // and the filter popover asks for it twice (Context and Metadata).
    let total_sessions: i64 = conn
        .query_row("SELECT COUNT(*) FROM session_summary", [], |r| r.get(0))
        .unwrap_or(0);
    let mut stmt2 = conn
        .prepare(&format!(
            "SELECT ti.name, COUNT(DISTINCT ti.session_uuid) \
             FROM {table} ti \
             GROUP BY ti.name \
             ORDER BY ti.name ASC",
        ))
        .map_err(|e| format!("Prepare error: {e}"))?;

    let whole_key_opts: Vec<ContextOption> = stmt2
        .query_map([], |row| {
            let name: String = row.get(0)?;
            let with_key: i64 = row.get(1)?;
            Ok((name, with_key))
        })
        .map_err(|e| format!("Query error: {e}"))?
        .filter_map(|r| r.ok())
        .filter(|(name, _)| !name.is_empty())
        .flat_map(|(name, with_key)| {
            let mut pair = Vec::with_capacity(2);
            if with_key > 0 {
                pair.push(ContextOption {
                    name: name.clone(),
                    value: "__any__".to_string(),
                    count: with_key,
                });
            }
            // Every session already carries the key — there is no "not set" to
            // offer, and a chip reading 0 is worse than no chip.
            if total_sessions - with_key > 0 {
                pair.push(ContextOption {
                    name,
                    value: "__not_set__".to_string(),
                    count: total_sessions - with_key,
                });
            }
            pair
        })
        .collect();

    opts.extend(whole_key_opts);
    Ok(opts)
}

#[tauri::command]
async fn get_session_interactions(
    db_state: State<'_, SharedDbState>,
    session_uuid: String,
) -> Result<Vec<InteractionRow>, String> {
    let db = db_state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = db.lock().map_err(|e| e.to_string())?;
        let conn = state.conn.as_ref().ok_or("No database open.")?;

        let mut stmt = conn
            .prepare_cached(
                &format!(
                    r#"SELECT
                log_id, interaction_uuid, session_uuid,
                timestamp_start, timestamp_end, culture,
                main_interaction_type, all_interaction_types,
                interaction_value, output_text,
                article_ids, dialog_paths, tdialog_status,
                recognition_type, recognition_quality,
                generative_ai_sources, articles, faqs_found,
                {CONTEXTS_EXPR}, pages, link_click_info, feedback_info,
                output_metadata, recognition_details
            FROM interactions i
            WHERE session_uuid = ?1
            ORDER BY log_id ASC"#
                ),
            )
            .map_err(|e| format!("Prepare error: {e}"))?;

        let rows = stmt
            .query_map(params![session_uuid], |row| {
                Ok(InteractionRow {
                    log_id: row.get(0)?,
                    interaction_uuid: row.get::<_, String>(1).unwrap_or_default(),
                    session_uuid: row.get::<_, String>(2).unwrap_or_default(),
                    timestamp_start: row.get::<_, String>(3).unwrap_or_default(),
                    timestamp_end: row.get::<_, String>(4).unwrap_or_default(),
                    culture: row.get::<_, String>(5).unwrap_or_default(),
                    main_interaction_type: row.get::<_, String>(6).unwrap_or_default(),
                    all_interaction_types: row.get::<_, String>(7).unwrap_or_default(),
                    interaction_value: row.get::<_, String>(8).unwrap_or_default(),
                    output_text: row.get::<_, String>(9).unwrap_or_default(),
                    article_ids: row.get::<_, String>(10).unwrap_or_default(),
                    dialog_paths: row.get::<_, String>(11).unwrap_or_default(),
                    tdialog_status: row.get::<_, String>(12).unwrap_or_default(),
                    recognition_type: row.get::<_, String>(13).unwrap_or_default(),
                    recognition_quality: row.get::<_, f64>(14).unwrap_or(0.0),
                    generative_ai_sources: row.get::<_, String>(15).unwrap_or_default(),
                    articles: row.get::<_, String>(16).unwrap_or_default(),
                    faqs_found: row.get::<_, String>(17).unwrap_or_default(),
                    contexts: row.get::<_, String>(18).unwrap_or_default(),
                    pages: row.get::<_, String>(19).unwrap_or_default(),
                    link_click_info: row.get::<_, String>(20).unwrap_or_default(),
                    feedback_info: row.get::<_, String>(21).unwrap_or_default(),
                    output_metadata: row.get::<_, String>(22).unwrap_or_default(),
                    recognition_details: row.get::<_, String>(23).unwrap_or_default(),
                })
            })
            .map_err(|e| format!("Query error: {e}"))?
            .filter_map(|r| r.ok())
            .collect();

        Ok(rows)
    })
    .await
    .map_err(|e| e.to_string())?
}

// ── Database management commands ─────────────────────────────────────────────

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DayStats {
    date: String,
    count: i64,
}

/// Interactions in one UTC hour. The renderer folds these into days of the
/// display timezone, which is what its calendars show — a local day spans
/// parts of two UTC days, so UTC day totals cannot be regrouped into it.
#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
struct HourStats {
    date: String,
    hour: u32,
    count: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DbDailyStats {
    total: i64,
    /// Per UTC day, newest first — derived from `hours`, so the two agree.
    days: Vec<DayStats>,
    hours: Vec<HourStats>,
}

/// Per-hour counts, oldest first. `substr` for the reason `get_db_daily_stats`
/// gives: the stored shape is fixed, so the slice is exact.
fn hour_stats(conn: &Connection) -> Result<Vec<HourStats>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT substr(timestamp_start, 1, 13) AS h, COUNT(*) \
             FROM interactions GROUP BY h ORDER BY h",
        )
        .map_err(|e| format!("Prepare error: {e}"))?;
    let rows = stmt
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))
        .map_err(|e| format!("Query error: {e}"))?
        .filter_map(|r| r.ok())
        .filter_map(|(h, count)| {
            let hour = h.get(11..13)?.parse::<u32>().ok()?;
            Some(HourStats { date: h.get(..10)?.to_string(), hour, count })
        })
        .collect();
    Ok(rows)
}

#[tauri::command]
async fn get_db_daily_stats(db_state: State<'_, SharedDbState>) -> Result<DbDailyStats, String> {
    let db = db_state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = db.lock().map_err(|e| e.to_string())?;
        let conn = state.conn.as_ref().ok_or("No database open.")?;

        let total: i64 = conn
            .query_row("SELECT COUNT(*) FROM interactions", [], |row| row.get(0))
            .unwrap_or(0);

        // One pass per hour rather than per day: the calendars show days of the
        // display timezone, and those can only be built from hours. The UTC
        // day totals are summed from the same rows, so the two cannot differ.
        let hours = hour_stats(conn)?;
        let mut by_day: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
        for h in &hours {
            *by_day.entry(h.date.clone()).or_default() += h.count;
        }
        let days = by_day
            .into_iter()
            .rev()
            .map(|(date, count)| DayStats { date, count })
            .collect();

        Ok(DbDailyStats { total, days, hours })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
struct DayCoverage {
    date: String,
    /// Bitmask of the UTC hours (0..23) this day is *covered* for. For a day an
    /// Analytics API window was recorded against, the hours those windows
    /// fetched whole and settled (`settled_window_mask`); for any other day,
    /// the hours holding at least one interaction.
    ///
    /// Requests, not rows, because row presence alone cannot tell an hour the
    /// API answered with nothing apart from an hour never requested — a quiet
    /// night left a day permanently short of 24 — nor a whole hour from the
    /// first twenty minutes of one. Rows still decide days with no request
    /// record, which keeps manually imported portal CSVs and databases from
    /// before the record existed working unchanged.
    hours: i64,
    count: i64,
}

#[tauri::command]
async fn get_db_hour_coverage(
    db_state: State<'_, SharedDbState>,
    since_date: Option<String>,
) -> Result<Vec<DayCoverage>, String> {
    let db = db_state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = db.lock().map_err(|e| e.to_string())?;
        let conn = state.conn.as_ref().ok_or("No database open.")?;
        hour_coverage(conn, since_date)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Split out of the command so the union can be tested against a real
/// connection without a Tauri `State`.
fn hour_coverage(conn: &Connection, since_date: Option<String>) -> Result<Vec<DayCoverage>, String> {
    {
        // substr rather than DATE()/strftime: timestamp_start is always stored
        // as "YYYY-MM-DDTHH:MM:SS", so this is both exact and index-friendly.
        //
        // `since_date` bounds an otherwise full-table aggregate. The importer is
        // its only caller that needs hour granularity and it never looks past
        // the API's retention window, so passing that cutoff turns this from a
        // scan of the whole table into a range seek on idx_timestamp. The
        // `length(...)` guard stays but is no longer the leading predicate,
        // which is what made the old form unsargable.
        let since_date_for_windows = since_date.clone();
        let (bound, params): (&str, Vec<Box<dyn ToSql>>) = match since_date {
            Some(d) if !d.is_empty() => (
                "WHERE timestamp_start >= ?1 AND length(timestamp_start) >= 13 ",
                vec![Box::new(d)],
            ),
            _ => ("WHERE length(timestamp_start) >= 13 ", Vec::new()),
        };
        let mut stmt = conn
            .prepare(&format!(
                "SELECT substr(timestamp_start, 1, 10) AS day, \
                        CAST(substr(timestamp_start, 12, 2) AS INTEGER) AS hr, \
                        COUNT(*) \
                 FROM interactions \
                 {bound}\
                 GROUP BY day, hr \
                 ORDER BY day"
            ))
            .map_err(|e| format!("Prepare error: {e}"))?;

        let refs: Vec<&dyn ToSql> = params.iter().map(|p| p.as_ref()).collect();
        let rows = stmt
            .query_map(refs.as_slice(), |row| {
                Ok((
                    row.get::<_, String>(0).unwrap_or_default(),
                    row.get::<_, i64>(1).unwrap_or(-1),
                    row.get::<_, i64>(2).unwrap_or(0),
                ))
            })
            .map_err(|e| format!("Query error: {e}"))?;

        // Keyed rather than appended, because the recorded-window pass below
        // merges into the same days and can introduce days of its own.
        let mut by_day: BTreeMap<String, DayCoverage> = BTreeMap::new();
        for r in rows.flatten() {
            let (day, hr, count) = r;
            if day.is_empty() || !(0..24).contains(&hr) {
                continue;
            }
            let e = by_day.entry(day.clone()).or_insert_with(|| DayCoverage {
                date: day,
                hours: 0,
                count: 0,
            });
            e.hours |= 1 << hr;
            e.count += count;
        }

        // Then the hours we actually requested, which replace the row hours
        // for every day the API was asked about. An hour the API answered with
        // zero interactions is covered, and without this it would look
        // identical to an hour that was never fetched — the whole reason a
        // quiet night used to leave a day permanently orange.
        //
        // A day can appear here with no rows at all (a window fetched that
        // returned nothing), so this pass may add days the first one never saw.
        let (w_bound, w_params): (&str, Vec<Box<dyn ToSql>>) = match &since_date_for_windows {
            Some(d) if !d.is_empty() => ("WHERE day >= ?1 ", vec![Box::new(d.clone())]),
            _ => ("", Vec::new()),
        };
        let mut w_stmt = conn
            .prepare(&format!(
                "SELECT day, hours FROM imported_windows {w_bound}"
            ))
            .map_err(|e| format!("Prepare error: {e}"))?;
        let w_refs: Vec<&dyn ToSql> = w_params.iter().map(|p| p.as_ref()).collect();
        let w_rows = w_stmt
            .query_map(w_refs.as_slice(), |row| {
                Ok((
                    row.get::<_, String>(0).unwrap_or_default(),
                    row.get::<_, i64>(1).unwrap_or(0),
                ))
            })
            .map_err(|e| format!("Query error: {e}"))?;
        for (day, hours) in w_rows.flatten() {
            if day.is_empty() {
                continue;
            }
            let e = by_day.entry(day.clone()).or_insert_with(|| DayCoverage {
                date: day,
                hours: 0,
                count: 0,
            });
            // A day the API was asked about is read from its requests alone.
            // A single row proves nothing about the rest of its hour: a window
            // that ended at 14:20 leaves rows in 14:00, and counting them made
            // the hour — and so the day — look complete.
            e.hours = hours & ALL_HOURS_MASK;
        }

        Ok(by_day
            .into_values()
            .filter(|d| d.hours != 0 || d.count != 0)
            .collect())
    }
}

/// Every UTC hour bit set — the mask a fully covered day carries.
const ALL_HOURS_MASK: i64 = (1 << 24) - 1;

/// Split an ISO window into its UTC day and the inclusive hour range it spans.
///
/// Deliberately strict: the importer only ever produces windows inside a single
/// UTC day (see `buildImportQueue`), so anything else is a caller bug worth
/// surfacing rather than silently recording against the wrong day.
fn window_day_hours(start_utc: &str, end_utc: &str) -> Result<(String, u32, u32), String> {
    let parse = |s: &str| -> Result<(String, u32), String> {
        let mut t = String::new();
        parse_ts_into(s, &mut t);
        if t.len() < 13 {
            return Err(format!("Unparseable window bound: {s}"));
        }
        let hour: u32 = t[11..13]
            .parse()
            .map_err(|_| format!("Unparseable hour in: {s}"))?;
        if hour > 23 {
            return Err(format!("Hour out of range in: {s}"));
        }
        Ok((t[..10].to_string(), hour))
    };
    let (start_day, h0) = parse(start_utc)?;
    let (end_day, h1) = parse(end_utc)?;
    if start_day != end_day {
        return Err(format!(
            "A window must stay inside one UTC day ({start_day} → {end_day})"
        ));
    }
    if h1 < h0 {
        return Err(format!("Window ends before it starts ({start_utc} → {end_utc})"));
    }
    Ok((start_day, h0, h1))
}

/// How long after an hour ends before a fetch of it counts as complete.
///
/// CM.com processes interactions with a lag, so a window fetched at 14:20 for
/// "up to now" comes back short for the last stretch before it. Recording those
/// hours as covered was what turned a half-imported day green and then had
/// "Skip days already imported in full" skip it on every later run.
const COVERAGE_SETTLE_SECS: i64 = 2 * 3600;

/// The UTC day and the hour mask a fetched window may record as covered:
/// only the hours that lie **wholly** inside the window and had ended at least
/// [`COVERAGE_SETTLE_SECS`] before `now_secs`.
///
/// The old rule recorded every hour the window touched, `h0..=h1`, so a window
/// ending at 14:20 claimed the whole 14:00 hour, and a window running to
/// 23:59:59 of today claimed hours that had not happened yet. The mask may come
/// back empty — the window is still worth recording, because a day with a
/// request record is read from its requests alone (see `hour_coverage`).
fn settled_window_mask(start_utc: &str, end_utc: &str, now_secs: i64) -> Result<(String, i64), String> {
    let (day, _, _) = window_day_hours(start_utc, end_utc)?;
    let epoch = |s: &str| -> Result<i64, String> {
        let mut t = String::new();
        parse_ts_into(s, &mut t);
        t.get(..19)
            .and_then(analytics_api::parse_utc_iso)
            .ok_or_else(|| format!("Unparseable window bound: {s}"))
    };
    let start = epoch(start_utc)?;
    // Windows end on :59:59 — the second is inclusive, so the window runs to
    // the next whole second.
    let end = (epoch(end_utc)? + 1).min(now_secs - COVERAGE_SETTLE_SECS);
    let day_start = analytics_api::parse_utc_iso(&format!("{day}T00:00:00"))
        .ok_or_else(|| format!("Unparseable window day: {day}"))?;
    let mut mask: i64 = 0;
    for h in 0..24 {
        let hs = day_start + h * 3600;
        if hs >= start && hs + 3600 <= end {
            mask |= 1 << h;
        }
    }
    Ok((day, mask))
}

/// Mark the UTC hours a successfully imported window covered in full — see
/// [`settled_window_mask`] for which hours those are.
///
/// Called once per downloaded window, after its rows are in — never for a
/// manual CSV import, which has no request window to record. An empty mask is
/// still written: it is what marks the day as one the API was asked about.
#[tauri::command]
async fn record_imported_window(
    db_state: State<'_, SharedDbState>,
    start_utc: String,
    end_utc: String,
) -> Result<(), String> {
    let now_secs = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let (day, mask) = settled_window_mask(&start_utc, &end_utc, now_secs)?;
    let db = db_state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = lock_for_write(&db)?;
        let conn = state.conn.as_ref().ok_or("No database open.")?;
        insert_window_mask(conn, &day, mask)
    })
    .await
    .map_err(|e| e.to_string())?
}

fn insert_window_mask(conn: &Connection, day: &str, mask: i64) -> Result<(), String> {
    conn.execute(
        "INSERT INTO imported_windows(day, hours) VALUES (?1, ?2) \
         ON CONFLICT(day) DO UPDATE SET hours = hours | excluded.hours",
        params![day, mask],
    )
    .map_err(|e| format!("Cannot record the imported window: {e}"))?;
    Ok(())
}

/// One-time repair for coverage recorded under the old `h0..=h1` rule.
///
/// Those records claimed hours that were unfinished — or had not started —
/// when they were fetched. The fetch time was never stored, but every row
/// carries `imported_at`. An hour that had not ended [`COVERAGE_SETTLE_SECS`]
/// before it was fetched cannot have been complete, so its bit goes and the
/// next import fetches it again. A day with no rows is left alone: there is
/// nothing to date it by.
///
/// **Each hour is dated by its own rows**, or an empty hour by the nearest hour
/// before it that has any (after it, for the empty hours a day opens with). The
/// first version dated the whole UTC day by its newest row, and the next local
/// day's import always supplies one: its first window is 22:00–23:59 of this
/// UTC day. So a day fetched "up to now" at 14:20 and recorded whole kept every
/// bit, and stayed green with 14:20–22:00 missing.
/// `the_repair_dates_each_hour_not_the_day` pins it.
fn repair_unsettled_coverage(conn: &Connection) -> Result<usize, String> {
    let days: Vec<(String, i64)> = conn
        .prepare("SELECT day, hours FROM imported_windows")
        .and_then(|mut st| {
            st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
                .collect::<Result<_, _>>()
        })
        .map_err(|e| format!("Cannot read imported windows: {e}"))?;
    let mut changed = 0;
    for (day, hours) in days {
        // 'T' < 'U', so this is every timestamp of the day, as an index range.
        let mut latest: [Option<i64>; 24] = [None; 24];
        conn.prepare_cached(
            "SELECT CAST(substr(timestamp_start, 12, 2) AS INTEGER), MAX(imported_at) \
             FROM interactions \
             WHERE timestamp_start >= ?1 AND timestamp_start < ?1 || 'U' \
             GROUP BY 1",
        )
        .and_then(|mut st| {
            for r in st.query_map(params![day], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?))
            })? {
                let (h, at) = r?;
                if (0..24).contains(&h) {
                    latest[h as usize] = at;
                }
            }
            Ok(())
        })
        .map_err(|e| format!("Cannot date {day}: {e}"))?;
        let Some(day_start) = analytics_api::parse_utc_iso(&format!("{day}T00:00:00")) else {
            continue;
        };
        if latest.iter().all(Option::is_none) {
            continue;
        }
        let mut keep: i64 = 0;
        for h in 0..24 {
            let dated = latest[..=h]
                .iter()
                .rev()
                .flatten()
                .next()
                .or_else(|| latest[h..].iter().flatten().next());
            if let Some(&at) = dated {
                if day_start + (h as i64 + 1) * 3600 + COVERAGE_SETTLE_SECS <= at {
                    keep |= 1 << h;
                }
            }
        }
        if hours & keep != hours {
            conn.execute(
                "UPDATE imported_windows SET hours = ?2 WHERE day = ?1",
                params![day, hours & keep],
            )
            .map_err(|e| format!("Cannot repair {day}: {e}"))?;
            changed += 1;
        }
    }
    Ok(changed)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeleteByDatesArgs {
    dates: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DeleteResult {
    deleted: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CompactResult {
    bytes_before: u64,
    bytes_after: u64,
    duration_ms: u64,
}

/// Rebuild the database file, returning free pages to the filesystem.
///
/// Deleting rows — and dropping the old FTS content table and the dead indexes
/// on upgrade — frees pages inside the file but never shrinks it. Only VACUUM
/// does that, and it needs roughly the file's own size again in temp space
/// while it runs, so it stays a deliberate user action rather than something
/// that happens silently on open.
#[tauri::command]
async fn compact_database(db_state: State<'_, SharedDbState>) -> Result<CompactResult, String> {
    let db = db_state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut state = lock_for_write(&db)?;
        let path = state.path.clone().ok_or("No database open.")?;
        let conn = state.conn.as_mut().ok_or("No database open.")?;
        let size_of = |p: &str| fs::metadata(p).map(|m| m.len()).unwrap_or(0);

        // Fold the WAL back in first, or "before" understates the real size and
        // VACUUM has less to reclaim.
        let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        let bytes_before = size_of(&path);

        let started = Instant::now();
        // The one place the search index is merged into a single segment: it
        // rewrites the whole index, which is right for a deliberate "make it
        // tidy" action and wrong for every import and purge.
        let _ = conn.execute_batch("INSERT INTO interactions_fts(interactions_fts) VALUES('optimize');");
        // And the one place planner statistics are refreshed — see `open_db`.
        let _ = conn.execute_batch("ANALYZE;");
        conn.execute_batch("VACUUM;")
            .map_err(|e| format!("Could not compact the database: {e}"))?;
        // VACUUM leaves journal_mode intact in WAL, but checkpoint again so the
        // reported size is the file the user will see.
        let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        let duration_ms = started.elapsed().as_millis() as u64;
        let bytes_after = size_of(&path);
        log::info!(
            target: "import",
            "compacted database: {bytes_before} → {bytes_after} bytes in {duration_ms}ms"
        );
        Ok(CompactResult { bytes_before, bytes_after, duration_ms })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
struct TimeRange {
    from_utc: String,
    to_utc: String,
}

#[derive(Deserialize)]
struct DeleteBetweenArgs {
    ranges: Vec<TimeRange>,
}

/// The UTC hours lying *wholly* inside `[from, to]`, as a mask per UTC day.
///
/// Only those are forgotten as fetched: an hour the range covers in part still
/// holds rows outside it, and marking it unfetched would re-download them for
/// nothing. A range built from display-timezone days is hour-aligned in every
/// zone with a whole-hour offset, so in practice this is every hour it spans.
fn hours_wholly_inside(conn: &Connection, from: &str, to: &str) -> Result<Vec<(String, i64)>, String> {
    let mut stmt = conn
        .prepare_cached(
            "WITH RECURSIVE b(first, last) AS ( \
               SELECT CASE WHEN substr(?1, 15) = '00:00' THEN substr(?1, 1, 13) || ':00:00' \
                           ELSE strftime('%Y-%m-%dT%H:00:00', ?1, '+1 hour') END, \
                      CASE WHEN substr(?2, 15) = '59:59' THEN substr(?2, 1, 13) || ':00:00' \
                           ELSE strftime('%Y-%m-%dT%H:00:00', ?2, '-1 hour') END), \
             h(t) AS ( \
               SELECT first FROM b WHERE first <= (SELECT last FROM b) \
               UNION ALL \
               SELECT strftime('%Y-%m-%dT%H:00:00', t, '+1 hour') FROM h \
               WHERE t < (SELECT last FROM b)) \
             SELECT substr(t, 1, 10), CAST(substr(t, 12, 2) AS INTEGER) FROM h",
        )
        .map_err(|e| e.to_string())?;
    let mut masks: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
    let rows = stmt
        .query_map(params![from, to], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
        .map_err(|e| e.to_string())?;
    for row in rows {
        let (day, hour) = row.map_err(|e| e.to_string())?;
        *masks.entry(day).or_default() |= 1 << hour;
    }
    Ok(masks.into_iter().collect())
}

/// Delete everything stored in some instants, and forget those hours were
/// fetched. The ranges are days of the display timezone, which is what the
/// Stored data calendar shows; a UTC date could not express one.
fn delete_between_rows(conn: &mut Connection, ranges: &[TimeRange]) -> Result<i64, String> {
    for r in ranges {
        if !is_naive_utc_stamp(&r.from_utc) || !is_naive_utc_stamp(&r.to_utc) {
            return Err("A range must be YYYY-MM-DDTHH:MM:SS.".into());
        }
        if r.to_utc < r.from_utc {
            return Err(format!("A range ends before it starts ({} → {})", r.from_utc, r.to_utc));
        }
    }
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let mut deleted = 0i64;
    for r in ranges {
        let p = params![r.from_utc, r.to_utc];
        // The satellite rows first, set-based, while the interactions they
        // point at still exist — the same order `delete_interactions_by_dates`
        // has always used. `idx_timestamp` serves every one of these.
        for table in ["interactions_fts WHERE rowid", "entity_index WHERE log_id", "gap_fixed WHERE log_id", "answer_index WHERE log_id"] {
            let _ = tx.execute(
                &format!(
                    "DELETE FROM {table} IN (SELECT log_id FROM interactions \
                     WHERE timestamp_start >= ?1 AND timestamp_start <= ?2)"
                ),
                p,
            );
        }
        deleted += tx
            .execute(
                "DELETE FROM interactions WHERE timestamp_start >= ?1 AND timestamp_start <= ?2",
                p,
            )
            .map_err(|e| format!("Delete error: {e}"))? as i64;
        for (day, mask) in hours_wholly_inside(&tx, &r.from_utc, &r.to_utc)? {
            let _ = tx.execute(
                "UPDATE imported_windows SET hours = hours & ~?2 WHERE day = ?1",
                params![day, mask],
            );
        }
    }
    let _ = tx.execute("DELETE FROM imported_windows WHERE hours = 0", []);
    tx.commit().map_err(|e| format!("Commit error: {e}"))?;
    if deleted > 0 {
        cleanup_orphan_contexts(conn);
        rebuild_session_summary(conn)?;
    }
    Ok(deleted)
}

#[tauri::command]
async fn delete_interactions_between(
    db_state: State<'_, SharedDbState>,
    args: DeleteBetweenArgs,
) -> Result<DeleteResult, String> {
    if args.ranges.is_empty() {
        return Ok(DeleteResult { deleted: 0 });
    }
    if args.ranges.len() > 5000 {
        return Err("Too many ranges at once.".into());
    }
    let db = db_state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut state = lock_for_write(&db)?;
        let conn = state.conn.as_mut().ok_or("No database open.")?;
        let deleted = delete_between_rows(conn, &args.ranges)?;
        Ok(DeleteResult { deleted })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn delete_interactions_by_dates(
    db_state: State<'_, SharedDbState>,
    args: DeleteByDatesArgs,
) -> Result<DeleteResult, String> {
    if args.dates.is_empty() {
        return Ok(DeleteResult { deleted: 0 });
    }
    // Validate each date looks like YYYY-MM-DD to prevent injection
    for d in &args.dates {
        if d.len() != 10 || !d.chars().all(|c| c.is_ascii_digit() || c == '-') {
            return Err(format!("Invalid date format: {d}"));
        }
    }
    let db = db_state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut state = lock_for_write(&db)?;
        let conn = state.conn.as_mut().ok_or("No database open.")?;

        let tx = conn.transaction().map_err(|e| e.to_string())?;

        // Collect log_ids to delete (for FTS cleanup)
        let placeholders = args.dates.iter().enumerate()
            .map(|(i, _)| format!("?{}", i + 1))
            .collect::<Vec<_>>()
            .join(", ");

        let params_refs: Vec<&dyn rusqlite::types::ToSql> =
            args.dates.iter().map(|s| s as &dyn rusqlite::types::ToSql).collect();

        // Remove stale FTS5 and entity entries in set-based statements before
        // deleting the interactions they point at.
        let _ = tx.execute(
            &format!(
                "DELETE FROM interactions_fts WHERE rowid IN \
                 (SELECT log_id FROM interactions WHERE DATE(timestamp_start) IN ({placeholders}))"
            ),
            params_refs.as_slice(),
        );
        let _ = tx.execute(
            &format!(
                "DELETE FROM entity_index WHERE log_id IN \
                 (SELECT log_id FROM interactions WHERE DATE(timestamp_start) IN ({placeholders}))"
            ),
            params_refs.as_slice(),
        );
        let _ = tx.execute(
            &format!(
                "DELETE FROM gap_fixed WHERE log_id IN \
                 (SELECT log_id FROM interactions WHERE DATE(timestamp_start) IN ({placeholders}))"
            ),
            params_refs.as_slice(),
        );
        let _ = tx.execute(
            &format!(
                "DELETE FROM answer_index WHERE log_id IN \
                 (SELECT log_id FROM interactions WHERE DATE(timestamp_start) IN ({placeholders}))"
            ),
            params_refs.as_slice(),
        );

        // Delete from interactions
        let deleted = tx
            .execute(
                &format!("DELETE FROM interactions WHERE DATE(timestamp_start) IN ({placeholders})"),
                params_refs.as_slice(),
            )
            .map_err(|e| format!("Delete error: {e}"))? as i64;

        // Forget that these days were ever fetched. Leaving the record behind
        // would mark a day the user just deleted as fully imported, so the
        // importer would refuse to download it again.
        let _ = tx.execute(
            &format!("DELETE FROM imported_windows WHERE day IN ({placeholders})"),
            params_refs.as_slice(),
        );

        tx.commit().map_err(|e| format!("Commit error: {e}"))?;
        if deleted > 0 {
            cleanup_orphan_contexts(conn);
            rebuild_session_summary(conn)?;
        }

        Ok(DeleteResult { deleted })
    })
    .await
    .map_err(|e| e.to_string())?
}

// ── Analytics API commands ────────────────────────────────────────────────────

type SharedAnalytics = Arc<AnalyticsState>;

fn analytics_data_dir(app: &AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_data_dir()
        .map_err(|e| format!("Cannot resolve the app data directory: {e}"))
}

fn analytics_cache_dir(app: &AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_cache_dir()
        .map_err(|e| format!("Cannot resolve the app cache directory: {e}"))
}

#[tauri::command]
fn get_analytics_config(app: AppHandle) -> Result<AnalyticsConfigView, String> {
    let dir = analytics_data_dir(&app)?;
    Ok((&analytics_api::load_config(&dir)).into())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SaveAnalyticsConfigArgs {
    client_id: String,
    /// Blank means "keep the stored secret" so the renderer never has to hold it.
    client_secret: Option<String>,
    customer_key: String,
    project_key: String,
    culture: String,
    environment: String,
    active_session_only: bool,
}

#[tauri::command]
fn save_analytics_config(
    app: AppHandle,
    analytics: State<'_, SharedAnalytics>,
    args: SaveAnalyticsConfigArgs,
) -> Result<AnalyticsConfigView, String> {
    if !matches!(args.environment.as_str(), "Production" | "Staging") {
        return Err("Environment must be Production or Staging".into());
    }
    let dir = analytics_data_dir(&app)?;
    let existing = analytics_api::load_config(&dir);
    let secret = match args.client_secret {
        Some(s) if !s.is_empty() => s,
        _ => existing.client_secret.clone(),
    };
    let cfg = AnalyticsConfig {
        client_id: args.client_id.trim().to_string(),
        client_secret: secret,
        customer_key: args.customer_key.trim().to_string(),
        project_key: args.project_key.trim().to_string(),
        culture: args.culture.trim().to_string(),
        environment: args.environment,
        active_session_only: args.active_session_only,
    };
    analytics_api::save_config(&dir, &cfg)?;
    // Credentials changed — the cached bearer token may no longer apply.
    analytics.clear_token();
    log::info!(target: "analytics", "credentials saved (configured: {})", cfg.is_complete());
    Ok((&cfg).into())
}

// ── Settings backup ─────────────────────────────────────────────────────────
//
// The backup deliberately carries live credentials: a restore that leaves you
// re-typing a client secret is not a restore. The file says so and the UI warns
// before writing it.
//
// Both halves run in Rust for one reason: `analytics-api.json` holds the client
// secret, and `getAnalyticsConfig` has never let it reach the renderer (see the
// Tauri security rules in CLAUDE.md). Exporting it does not change that — Rust
// merges the secret into the file it writes, and reads it back out on import
// before handing the rest to the renderer. The secret goes to disk, which the
// user asked for; it still never crosses the IPC bridge, which they did not.

/// Key holding the Analytics API section inside a settings backup.
const SETTINGS_BACKUP_ANALYTICS_KEY: &str = "analyticsApi";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SettingsImportResult {
    ok: bool,
    canceled: bool,
    /// The `settings` object verbatim — localStorage keys only, no credentials.
    settings: serde_json::Value,
    app_version: Option<String>,
    schema_version: Option<u32>,
    /// Whether the file carried Analytics API credentials that were restored.
    analytics_restored: bool,
}

/// Merge the Analytics API credentials into the renderer's backup payload.
///
/// Split out of the command so the file format is testable without a save
/// dialog — the whole point of this function is what ends up on disk.
fn backup_with_analytics(
    payload: &str,
    cfg: &AnalyticsConfig,
) -> Result<serde_json::Value, String> {
    let mut doc: serde_json::Value =
        serde_json::from_str(payload).map_err(|e| format!("Cannot build the backup: {e}"))?;
    let obj = doc
        .as_object_mut()
        .ok_or_else(|| "Backup payload must be a JSON object.".to_string())?;
    // An untouched config would write a block of empty strings that reads as
    // "credentials were exported and they are blank" on restore.
    if *cfg != AnalyticsConfig::default() {
        obj.insert(
            SETTINGS_BACKUP_ANALYTICS_KEY.to_string(),
            serde_json::to_value(cfg).map_err(|e| e.to_string())?,
        );
    }
    Ok(doc)
}

/// Pull the Analytics API credentials out of a backup, if it carries any.
///
/// `Err` rather than `None` for a section that will not parse: a hand-edited or
/// truncated file must not silently leave working credentials half-replaced.
fn analytics_from_backup(doc: &serde_json::Value) -> Result<Option<AnalyticsConfig>, String> {
    match doc.get(SETTINGS_BACKUP_ANALYTICS_KEY) {
        None => Ok(None),
        Some(section) => serde_json::from_value(section.clone())
            .map(Some)
            .map_err(|e| format!("The Analytics API section of that file is unreadable: {e}")),
    }
}

/// Write a settings backup, merging in the Analytics API credentials.
///
/// `payload` is the renderer's JSON object; this adds the credentials the
/// renderer cannot see and writes the result to a user-chosen path.
#[tauri::command]
async fn export_settings_backup(
    app: AppHandle,
    default_name: String,
    payload: String,
) -> Result<FileSaveResult, String> {
    use tauri_plugin_dialog::DialogExt;
    use tokio::sync::oneshot;

    let dir = analytics_data_dir(&app)?;
    let doc = backup_with_analytics(&payload, &analytics_api::load_config(&dir))?;
    let content = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?;

    let (tx, rx) = oneshot::channel::<Option<PathBuf>>();
    app.dialog()
        .file()
        .add_filter("JSON", &["json"])
        .set_file_name(&default_name)
        .save_file(move |path| {
            let _ = tx.send(path.and_then(|fp| fp.into_path().ok()));
        });

    let Some(mut path) = rx.await.ok().flatten() else {
        return Ok(FileSaveResult {
            ok: false,
            canceled: true,
            path: None,
        });
    };
    if path.extension().and_then(|e| e.to_str()) != Some("json") {
        path.set_extension("json");
    }
    fs::write(&path, content).map_err(|e| format!("Cannot write the backup: {e}"))?;
    // The file now holds a client secret — match analytics-api.json's own perms
    // rather than leaving it world-readable in someone's Downloads folder.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }

    Ok(FileSaveResult {
        ok: true,
        canceled: false,
        path: Some(path.to_string_lossy().into_owned()),
    })
}

/// Read a settings backup, restoring the Analytics API credentials from it.
///
/// Returns everything *except* the credentials, which are written straight to
/// `analytics-api.json` so they never pass through the renderer.
#[tauri::command]
async fn import_settings_backup(
    app: AppHandle,
    analytics: State<'_, SharedAnalytics>,
) -> Result<SettingsImportResult, String> {
    use tauri_plugin_dialog::DialogExt;
    use tokio::sync::oneshot;

    let (tx, rx) = oneshot::channel::<Option<PathBuf>>();
    app.dialog()
        .file()
        .add_filter("JSON", &["json"])
        .pick_file(move |path| {
            let _ = tx.send(path.and_then(|fp| fp.into_path().ok()));
        });

    let Some(path) = rx.await.ok().flatten() else {
        return Ok(SettingsImportResult {
            ok: false,
            canceled: true,
            settings: serde_json::Value::Null,
            app_version: None,
            schema_version: None,
            analytics_restored: false,
        });
    };

    let text = fs::read_to_string(&path).map_err(|e| format!("Cannot read that file: {e}"))?;
    let doc: serde_json::Value =
        serde_json::from_str(&text).map_err(|_| "That file is not valid JSON.".to_string())?;

    if doc.get("kind").and_then(|v| v.as_str()) != Some("settings") {
        return Err("That does not look like a settings backup from this app.".into());
    }

    let mut analytics_restored = false;
    if let Some(cfg) = analytics_from_backup(&doc)? {
        analytics_api::save_config(&analytics_data_dir(&app)?, &cfg)?;
        analytics.clear_token();
        analytics_restored = true;
        log::info!(target: "analytics", "credentials restored from a settings backup");
    }

    Ok(SettingsImportResult {
        ok: true,
        canceled: false,
        settings: doc
            .get("settings")
            .cloned()
            .unwrap_or(serde_json::Value::Null),
        app_version: doc
            .get("appVersion")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        schema_version: doc
            .get("schemaVersion")
            .and_then(|v| v.as_u64())
            .map(|n| n as u32),
        analytics_restored,
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ConnectionTestResult {
    ok: bool,
    message: String,
    /// The token exchange's own step-by-step account, so a failing "Test
    /// connection" says *which* step failed rather than only that it did.
    trace: Vec<String>,
}

#[tauri::command]
async fn test_analytics_connection(
    app: AppHandle,
    analytics: State<'_, SharedAnalytics>,
) -> Result<ConnectionTestResult, String> {
    let dir = analytics_data_dir(&app)?;
    let cfg = analytics_api::load_config(&dir);
    if !cfg.is_complete() {
        return Ok(ConnectionTestResult {
            ok: false,
            message: "Fill in every field before testing the connection.".into(),
            trace: Vec::new(),
        });
    }
    let state = analytics.inner().clone();
    // Force a real round-trip rather than reporting on a cached token.
    state.clear_token();
    let mut trace = analytics_api::Trace::default();
    let result = state.token(&cfg, &mut trace).await;
    let trace = trace.take();
    match result {
        Ok(_) => Ok(ConnectionTestResult {
            ok: true,
            message: "Connected — access token received.".into(),
            trace,
        }),
        Err(e) => Ok(ConnectionTestResult {
            ok: false,
            message: e.message,
            trace,
        }),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FetchWindowArgs {
    start_utc: String,
    end_utc: String,
}

#[tauri::command]
async fn fetch_analytics_window(
    app: AppHandle,
    analytics: State<'_, SharedAnalytics>,
    args: FetchWindowArgs,
) -> Result<FetchOutcome, FetchError> {
    let config_error = |e: String| FetchError {
        kind: analytics_api::FetchErrorKind::Config,
        message: e,
        retryable: false,
        retry_after_secs: None,
        trace: Vec::new(),
    };
    let dir = analytics_data_dir(&app).map_err(config_error)?;
    let cache = analytics_cache_dir(&app).map_err(config_error)?;
    let cfg = analytics_api::load_config(&dir);
    let state = analytics.inner().clone();
    state
        .fetch_window(&cfg, &cache, &args.start_utc, &args.end_utc)
        .await
}

#[tauri::command]
fn cleanup_analytics_temp(app: AppHandle, paths: Option<Vec<String>>) -> Result<u32, String> {
    let cache = analytics_cache_dir(&app)?;
    Ok(analytics_api::cleanup_temp(&cache, &paths.unwrap_or_default()))
}

// ── Flagged conversations commands ────────────────────────────────────────────

#[tauri::command]
async fn flag_session(
    db_state: State<'_, SharedDbState>,
    flagged_db: State<'_, SharedFlaggedDb>,
    session_uuid: String,
    flagged_log_ids: Vec<i64>,
    source_db_path: String,
) -> Result<i64, String> {
    let db = db_state.inner().clone();
    let fdb = flagged_db.inner().clone();
    let flagged_set: std::collections::HashSet<i64> = flagged_log_ids.into_iter().collect();

    tauri::async_runtime::spawn_blocking(move || {
        // 1. Read all interactions for the session from the regular DB
        let (rows, culture, first_ts) = {
            let state = db.lock().map_err(|e| e.to_string())?;
            let conn = state.conn.as_ref().ok_or("No database open.")?;
            let mut stmt = conn
                .prepare(
                    &format!(
                        r#"SELECT
                        log_id, interaction_uuid, session_uuid,
                        timestamp_start, timestamp_end, culture,
                        main_interaction_type, all_interaction_types,
                        interaction_value, output_text,
                        article_ids, dialog_paths, tdialog_status,
                        recognition_type, recognition_quality,
                        generative_ai_sources, articles, faqs_found,
                        {CONTEXTS_EXPR}, pages, link_click_info, feedback_info,
                        output_metadata, recognition_details
                    FROM interactions i
                    WHERE session_uuid = ?1
                    ORDER BY log_id ASC"#
                    ),
                )
                .map_err(|e| format!("Prepare error: {e}"))?;
            let rows: Vec<InteractionRow> = stmt
                .query_map(params![session_uuid], |row| {
                    Ok(InteractionRow {
                        log_id:                  row.get(0)?,
                        interaction_uuid:        row.get::<_, String>(1).unwrap_or_default(),
                        session_uuid:            row.get::<_, String>(2).unwrap_or_default(),
                        timestamp_start:         row.get::<_, String>(3).unwrap_or_default(),
                        timestamp_end:           row.get::<_, String>(4).unwrap_or_default(),
                        culture:                 row.get::<_, String>(5).unwrap_or_default(),
                        main_interaction_type:   row.get::<_, String>(6).unwrap_or_default(),
                        all_interaction_types:   row.get::<_, String>(7).unwrap_or_default(),
                        interaction_value:       row.get::<_, String>(8).unwrap_or_default(),
                        output_text:             row.get::<_, String>(9).unwrap_or_default(),
                        article_ids:             row.get::<_, String>(10).unwrap_or_default(),
                        dialog_paths:            row.get::<_, String>(11).unwrap_or_default(),
                        tdialog_status:          row.get::<_, String>(12).unwrap_or_default(),
                        recognition_type:        row.get::<_, String>(13).unwrap_or_default(),
                        recognition_quality:     row.get::<_, f64>(14).unwrap_or(0.0),
                        generative_ai_sources:   row.get::<_, String>(15).unwrap_or_default(),
                        articles:                row.get::<_, String>(16).unwrap_or_default(),
                        faqs_found:              row.get::<_, String>(17).unwrap_or_default(),
                        contexts:                row.get::<_, String>(18).unwrap_or_default(),
                        pages:                   row.get::<_, String>(19).unwrap_or_default(),
                        link_click_info:         row.get::<_, String>(20).unwrap_or_default(),
                        feedback_info:           row.get::<_, String>(21).unwrap_or_default(),
                        output_metadata:         row.get::<_, String>(22).unwrap_or_default(),
                        recognition_details:     row.get::<_, String>(23).unwrap_or_default(),
                    })
                })
                .map_err(|e| format!("Query error: {e}"))?
                .filter_map(|r| r.ok())
                .collect();
            let culture = rows.first().map(|r| r.culture.clone()).unwrap_or_default();
            let first_ts = rows.first().map(|r| r.timestamp_start.clone()).unwrap_or_default();
            (rows, culture, first_ts)
        };

        // 2. Write to flagged DB
        let mut fstate = fdb.lock().map_err(|e| e.to_string())?;
        let fconn = fstate.conn.as_mut().ok_or("Flagged database not initialized.")?;

        let flagged_at = now_iso();
        // Answers, as everywhere else this app shows an interaction count; the
        // copied rows themselves are all kept, events included.
        let interaction_count = rows
            .iter()
            .filter(|r| is_answer_type(&r.main_interaction_type))
            .count() as i64;

        fconn
            .execute(
                "INSERT INTO flagged_sessions (session_uuid, flagged_at, source_db_path, culture, first_ts, interaction_count) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![session_uuid, flagged_at, source_db_path, culture, first_ts, interaction_count],
            )
            .map_err(|e| format!("Insert session error: {e}"))?;

        let flag_id = fconn.last_insert_rowid();

        {
            let tx = fconn.transaction().map_err(|e| format!("Transaction error: {e}"))?;
            let mut ins_stmt = tx
                .prepare_cached(
                    "INSERT INTO flagged_interactions \
                     (flag_id, log_id, interaction_uuid, session_uuid, timestamp_start, timestamp_end, \
                      culture, main_interaction_type, all_interaction_types, interaction_value, output_text, \
                      article_ids, dialog_paths, tdialog_status, recognition_type, recognition_quality, \
                      generative_ai_sources, articles, faqs_found, contexts, pages, link_click_info, \
                      feedback_info, output_metadata, recognition_details, is_flagged) \
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26)",
                )
                .map_err(|e| format!("Prepare error: {e}"))?;
            for row in &rows {
                let is_flagged = if flagged_set.contains(&row.log_id) { 1i64 } else { 0i64 };
                ins_stmt.execute(
                    params![
                        flag_id,
                        row.log_id,
                        row.interaction_uuid,
                        row.session_uuid,
                        row.timestamp_start,
                        row.timestamp_end,
                        row.culture,
                        row.main_interaction_type,
                        row.all_interaction_types,
                        row.interaction_value,
                        row.output_text,
                        row.article_ids,
                        row.dialog_paths,
                        row.tdialog_status,
                        row.recognition_type,
                        row.recognition_quality,
                        row.generative_ai_sources,
                        row.articles,
                        row.faqs_found,
                        row.contexts,
                        row.pages,
                        row.link_click_info,
                        row.feedback_info,
                        row.output_metadata,
                        row.recognition_details,
                        is_flagged,
                    ],
                )
                .map_err(|e| format!("Insert interaction error: {e}"))?;
            }
            drop(ins_stmt);
            tx.commit().map_err(|e| format!("Commit error: {e}"))?;
        }

        Ok(flag_id)
    })
    .await
    .map_err(|e| e.to_string())?
}

// ── Flagged folder commands ──────────────────────────────────────────────────

#[tauri::command]
async fn get_flagged_folders(
    flagged_db: State<'_, SharedFlaggedDb>,
) -> Result<Vec<FlaggedFolder>, String> {
    let fdb = flagged_db.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = fdb.lock().map_err(|e| e.to_string())?;
        let conn = state
            .conn
            .as_ref()
            .ok_or("Flagged database not initialized.")?;
        let mut stmt = conn
            .prepare(
                "SELECT ff.folder_id, ff.name, ff.created_at, ff.sort_order, \
                        COUNT(fs.flag_id) AS session_count \
                 FROM flagged_folders ff \
                 LEFT JOIN flagged_sessions fs ON fs.folder_id = ff.folder_id \
                 GROUP BY ff.folder_id \
                 ORDER BY ff.sort_order ASC, ff.created_at ASC",
            )
            .map_err(|e| format!("Prepare error: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok(FlaggedFolder {
                    folder_id: row.get(0)?,
                    name: row.get::<_, String>(1).unwrap_or_default(),
                    created_at: row.get::<_, String>(2).unwrap_or_default(),
                    sort_order: row.get::<_, i64>(3).unwrap_or(0),
                    session_count: row.get::<_, i64>(4).unwrap_or(0),
                })
            })
            .map_err(|e| format!("Query error: {e}"))?
            .filter_map(|r| r.ok())
            .collect();
        Ok(rows)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn create_flagged_folder(
    flagged_db: State<'_, SharedFlaggedDb>,
    name: String,
) -> Result<FlaggedFolder, String> {
    let fdb = flagged_db.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = fdb.lock().map_err(|e| e.to_string())?;
        let conn = state.conn.as_ref().ok_or("Flagged database not initialized.")?;
        let now = now_iso();
        conn.execute(
            "INSERT INTO flagged_folders (name, created_at, sort_order) VALUES (?1, ?2, (SELECT COALESCE(MAX(sort_order),0)+1 FROM flagged_folders))",
            params![name, now],
        )
        .map_err(|e| format!("Insert error: {e}"))?;
        let folder_id = conn.last_insert_rowid();
        let folder = conn
            .query_row(
                "SELECT folder_id, name, created_at, sort_order, 0 FROM flagged_folders WHERE folder_id = ?1",
                params![folder_id],
                |row| Ok(FlaggedFolder {
                    folder_id:     row.get(0)?,
                    name:          row.get::<_, String>(1).unwrap_or_default(),
                    created_at:    row.get::<_, String>(2).unwrap_or_default(),
                    sort_order:    row.get::<_, i64>(3).unwrap_or(0),
                    session_count: 0,
                }),
            )
            .map_err(|e| format!("Fetch error: {e}"))?;
        Ok(folder)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn rename_flagged_folder(
    flagged_db: State<'_, SharedFlaggedDb>,
    folder_id: i64,
    name: String,
) -> Result<(), String> {
    let fdb = flagged_db.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = fdb.lock().map_err(|e| e.to_string())?;
        let conn = state
            .conn
            .as_ref()
            .ok_or("Flagged database not initialized.")?;
        conn.execute(
            "UPDATE flagged_folders SET name = ?1 WHERE folder_id = ?2",
            params![name, folder_id],
        )
        .map_err(|e| format!("Update error: {e}"))?;
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn delete_flagged_folder(
    flagged_db: State<'_, SharedFlaggedDb>,
    folder_id: i64,
) -> Result<(), String> {
    let fdb = flagged_db.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = fdb.lock().map_err(|e| e.to_string())?;
        let conn = state
            .conn
            .as_ref()
            .ok_or("Flagged database not initialized.")?;
        // Sessions are moved to "unfiled" (folder_id = NULL) via ON DELETE SET NULL
        conn.execute(
            "DELETE FROM flagged_folders WHERE folder_id = ?1",
            params![folder_id],
        )
        .map_err(|e| format!("Delete error: {e}"))?;
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn move_to_flagged_folder(
    flagged_db: State<'_, SharedFlaggedDb>,
    flag_id: i64,
    folder_id: Option<i64>,
) -> Result<(), String> {
    let fdb = flagged_db.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = fdb.lock().map_err(|e| e.to_string())?;
        let conn = state
            .conn
            .as_ref()
            .ok_or("Flagged database not initialized.")?;
        conn.execute(
            "UPDATE flagged_sessions SET folder_id = ?1 WHERE flag_id = ?2",
            params![folder_id, flag_id],
        )
        .map_err(|e| format!("Update error: {e}"))?;
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn get_flagged_sessions(
    flagged_db: State<'_, SharedFlaggedDb>,
) -> Result<Vec<FlaggedSessionSummary>, String> {
    let fdb = flagged_db.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = fdb.lock().map_err(|e| e.to_string())?;
        let conn = state.conn.as_ref().ok_or("Flagged database not initialized.")?;
        let mut stmt = conn
            .prepare(
                "SELECT fs.flag_id, fs.session_uuid, fs.flagged_at, fs.source_db_path, \
                        fs.culture, fs.first_ts, fs.interaction_count, \
                        COALESCE((SELECT COUNT(*) FROM flagged_interactions fi \
                                  WHERE fi.flag_id = fs.flag_id AND fi.is_flagged = 1), 0) AS flagged_count, \
                        fs.folder_id, COALESCE(fs.notes, '') \
                 FROM flagged_sessions fs \
                 ORDER BY fs.flagged_at DESC",
            )
            .map_err(|e| format!("Prepare error: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok(FlaggedSessionSummary {
                    flag_id:           row.get(0)?,
                    session_uuid:      row.get::<_, String>(1).unwrap_or_default(),
                    flagged_at:        row.get::<_, String>(2).unwrap_or_default(),
                    source_db_path:    row.get::<_, String>(3).unwrap_or_default(),
                    culture:           row.get::<_, String>(4).unwrap_or_default(),
                    first_ts:          row.get::<_, String>(5).unwrap_or_default(),
                    interaction_count: row.get::<_, i64>(6).unwrap_or(0),
                    flagged_count:     row.get::<_, i64>(7).unwrap_or(0),
                    folder_id:         row.get::<_, Option<i64>>(8).unwrap_or(None),
                    notes:             row.get::<_, String>(9).unwrap_or_default(),
                })
            })
            .map_err(|e| format!("Query error: {e}"))?
            .filter_map(|r| r.ok())
            .collect();
        Ok(rows)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn get_flagged_session_interactions(
    flagged_db: State<'_, SharedFlaggedDb>,
    flag_id: i64,
) -> Result<Vec<FlaggedInteractionRow>, String> {
    let fdb = flagged_db.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = fdb.lock().map_err(|e| e.to_string())?;
        let conn = state
            .conn
            .as_ref()
            .ok_or("Flagged database not initialized.")?;
        let mut stmt = conn
            .prepare(
                r#"SELECT
                    log_id, interaction_uuid, session_uuid,
                    timestamp_start, timestamp_end, culture,
                    main_interaction_type, all_interaction_types,
                    interaction_value, output_text,
                    article_ids, dialog_paths, tdialog_status,
                    recognition_type, recognition_quality,
                    generative_ai_sources, articles, faqs_found,
                    contexts, pages, link_click_info, feedback_info,
                    output_metadata, recognition_details, is_flagged
                FROM flagged_interactions
                WHERE flag_id = ?1
                ORDER BY id ASC"#,
            )
            .map_err(|e| format!("Prepare error: {e}"))?;
        let rows = stmt
            .query_map(params![flag_id], |row| {
                Ok(FlaggedInteractionRow {
                    log_id: row.get::<_, i64>(0).unwrap_or(0),
                    interaction_uuid: row.get::<_, String>(1).unwrap_or_default(),
                    session_uuid: row.get::<_, String>(2).unwrap_or_default(),
                    timestamp_start: row.get::<_, String>(3).unwrap_or_default(),
                    timestamp_end: row.get::<_, String>(4).unwrap_or_default(),
                    culture: row.get::<_, String>(5).unwrap_or_default(),
                    main_interaction_type: row.get::<_, String>(6).unwrap_or_default(),
                    all_interaction_types: row.get::<_, String>(7).unwrap_or_default(),
                    interaction_value: row.get::<_, String>(8).unwrap_or_default(),
                    output_text: row.get::<_, String>(9).unwrap_or_default(),
                    article_ids: row.get::<_, String>(10).unwrap_or_default(),
                    dialog_paths: row.get::<_, String>(11).unwrap_or_default(),
                    tdialog_status: row.get::<_, String>(12).unwrap_or_default(),
                    recognition_type: row.get::<_, String>(13).unwrap_or_default(),
                    recognition_quality: row.get::<_, f64>(14).unwrap_or(0.0),
                    generative_ai_sources: row.get::<_, String>(15).unwrap_or_default(),
                    articles: row.get::<_, String>(16).unwrap_or_default(),
                    faqs_found: row.get::<_, String>(17).unwrap_or_default(),
                    contexts: row.get::<_, String>(18).unwrap_or_default(),
                    pages: row.get::<_, String>(19).unwrap_or_default(),
                    link_click_info: row.get::<_, String>(20).unwrap_or_default(),
                    feedback_info: row.get::<_, String>(21).unwrap_or_default(),
                    output_metadata: row.get::<_, String>(22).unwrap_or_default(),
                    recognition_details: row.get::<_, String>(23).unwrap_or_default(),
                    is_flagged: row.get::<_, i64>(24).unwrap_or(0) != 0,
                })
            })
            .map_err(|e| format!("Query error: {e}"))?
            .filter_map(|r| r.ok())
            .collect();
        Ok(rows)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn save_flagged_note(
    flagged_db: State<'_, SharedFlaggedDb>,
    flag_id: i64,
    notes: String,
) -> Result<(), String> {
    let fdb = flagged_db.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = fdb.lock().map_err(|e| e.to_string())?;
        let conn = state
            .conn
            .as_ref()
            .ok_or("Flagged database not initialized.")?;
        conn.execute(
            "UPDATE flagged_sessions SET notes = ?1 WHERE flag_id = ?2",
            params![notes, flag_id],
        )
        .map_err(|e| format!("Update error: {e}"))?;
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn unflag_session(
    flagged_db: State<'_, SharedFlaggedDb>,
    flag_id: i64,
) -> Result<(), String> {
    let fdb = flagged_db.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = fdb.lock().map_err(|e| e.to_string())?;
        let conn = state
            .conn
            .as_ref()
            .ok_or("Flagged database not initialized.")?;
        conn.execute(
            "DELETE FROM flagged_sessions WHERE flag_id = ?1",
            params![flag_id],
        )
        .map_err(|e| format!("Delete error: {e}"))?;
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

// ── Entry point ──────────────────────────────────────────────────────────────

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(Arc::new(Mutex::new(WatchState::default())))
        .manage(Arc::new(Mutex::new(DbState::default())) as SharedDbState)
        .manage(Arc::new(Mutex::new(None)) as SharedSearchInterrupt)
        .manage(Arc::new(Mutex::new(FlaggedDbState::default())) as SharedFlaggedDb)
        .manage(Arc::new(AnalyticsState::default()) as SharedAnalytics)
        .setup(|app| {
            // Registered in release too: the Analytics API import logs each
            // step here, and those logs are what make a failed overnight
            // import diagnosable in a shipped build.
            app.handle().plugin(
                tauri_plugin_log::Builder::default()
                    .level(log::LevelFilter::Info)
                    .build(),
            )?;
            // Remove any Analytics API downloads orphaned by a crash or a
            // force-quit mid-import, so temp CSVs never accumulate on disk.
            if let Ok(cache_dir) = app.path().app_cache_dir() {
                analytics_api::cleanup_temp(&cache_dir, &[]);
            }
            // Delete the previous executable a portable self-update left
            // behind. Deliberately here and not at the end of the update:
            // keeping the old binary until the new one has actually launched
            // is what makes a bad release recoverable by hand.
            self_update::cleanup_stale_backups();
            // Initialize flagged database in app data directory
            if let Ok(data_dir) = app.path().app_data_dir() {
                let flagged_path = data_dir.join("flagged.db");
                let path_str = flagged_path.to_string_lossy().into_owned();
                if let Ok(conn) = open_flagged_db(&path_str) {
                    let state = app.state::<SharedFlaggedDb>();
                    let mut lock = state.lock().expect("flagged db mutex");
                    lock.conn = Some(conn);
                    lock.path = Some(path_str);
                }
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            resize_to_available_height,
            get_data,
            delete_old_exports,
            open_url,
            open_preview_window,
            select_data_folder,
            save_collection_folder_export,
            check_urls,
            check_for_updates,
            install_update,
            get_version,
            save_collection_export,
            save_export_text,
            save_export_bytes,
            save_export_xlsx,
            get_gap_interactions,
            get_gap_feedback,
            get_gap_genai,
            set_gap_fixed,
            pick_screen_color,
            export_settings_backup,
            import_settings_backup,
            set_db_path,
            get_db_path,
            select_csv_files,
            select_db_save_path,
            select_db_open_path,
            import_interactions_csv,
            begin_import_run,
            finalize_import_run,
            purge_expired_data,
            compact_database,
            get_sessions,
            get_conversation_insights,
            release_insight_scope,
            get_search_feedback,
            get_insight_tags,
            get_insight_tag_values,
            get_insight_segments,
            get_insight_compare,
            get_insight_compare_trend,
            export_conversations_for_ai,
            cancel_db_query,
            get_session_interactions,
            get_date_range,
            get_context_options,
            get_entity_options,
            get_metadata_options,
            get_db_daily_stats,
            get_db_hour_coverage,
            record_imported_window,
            delete_interactions_by_dates,
            delete_interactions_between,
            get_analytics_config,
            save_analytics_config,
            test_analytics_connection,
            fetch_analytics_window,
            cleanup_analytics_temp,
            flag_session,
            get_flagged_sessions,
            get_flagged_session_interactions,
            unflag_session,
            save_flagged_note,
            get_flagged_folders,
            create_flagged_folder,
            rename_flagged_folder,
            delete_flagged_folder,
            move_to_flagged_folder,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application")
}

// ── The three Volume series, folded in UTC ──────────────────────────────
//
// The renderer performs these folds *after* shifting every bucket into the
// display timezone; these fold in UTC, because what they are here to test
// is the query — that every interaction lands in exactly one `(day, hour)`
// cell and that the totals still partition the result set. The shift itself
// is pinned in `frontend/tests/insights.test.js`, which is the only place
// that knows what a timezone is.
#[cfg(test)]
fn sum_h(dh: &[InsightDayHours]) -> i64 {
    dh.iter().flat_map(|d| d.hours.iter()).sum()
}

#[cfg(test)]
fn utc_by_day(dh: &[InsightDayHours]) -> Vec<InsightBucket> {
    dh.iter()
        .map(|d| InsightBucket::new(d.day.clone(), d.hours.iter().sum::<i64>()))
        .collect()
}

#[cfg(test)]
fn utc_by_hour(dh: &[InsightDayHours]) -> Vec<InsightBucket> {
    let mut out: Vec<InsightBucket> =
        (0..24).map(|h| InsightBucket::new(format!("{h:02}"), 0)).collect();
    for d in dh {
        for (h, c) in d.hours.iter().enumerate() {
            out[h].count += c;
        }
    }
    out
}

/// 7 × 24, weekday-major, **Monday first** — the grid the heatmap draws.
#[cfg(test)]
fn utc_hour_weekday(dh: &[InsightDayHours]) -> Vec<i64> {
    let mut out = vec![0i64; 7 * 24];
    for d in dh {
        // Julian day number, whose residue mod 7 is already Monday-first
        // — the rule `strftime('%w')` needed `(wd + 6) % 7` to reach.
        let (y, m, day) = (
            d.day[0..4].parse::<i64>().unwrap(),
            d.day[5..7].parse::<i64>().unwrap(),
            d.day[8..10].parse::<i64>().unwrap(),
        );
        let a = (14 - m) / 12;
        let yy = y + 4800 - a;
        let mm = m + 12 * a - 3;
        let jdn = day + (153 * mm + 2) / 5 + 365 * yy + yy / 4 - yy / 100 + yy / 400 - 32045;
        let row = (jdn % 7) as usize;
        for (h, c) in d.hours.iter().enumerate() {
            out[row * 24 + h] += c;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A format the renderer offers and this table does not know would open a
    /// dialog and then write the bytes under the wrong extension. It errors
    /// before the dialog, which is the only point at which that is recoverable.
    #[test]
    fn an_unknown_export_format_is_refused_rather_than_defaulted() {
        assert!(export_format("jsonn").is_none());
        assert!(export_format("").is_none());
        assert!(export_format("PNG").is_none(), "the match is exact, not case-folded");
    }

    /// Every offered format forces its own extension, and no two share one —
    /// a shared extension means the dialog filter and the file disagree.
    #[test]
    fn every_export_format_forces_its_own_extension() {
        let formats = ["json", "jsonl", "png", "svg", "csv", "tsv", "html", "md", "txt", "xlsx"];
        let mut seen = std::collections::HashSet::new();
        for f in formats {
            let (label, ext) = export_format(f).expect(f);
            assert_eq!(ext, f, "{f} does not force its own extension");
            assert!(!label.is_empty(), "{f} has no dialog filter label");
            assert!(seen.insert(ext), "{ext} is claimed twice");
        }
    }

    // ── Export extraction ───────────────────────────────────────────────────

    /// The extractors move their subtrees out of the parsed document instead
    /// of cloning them, which is worth ~69 ms per load on the real export but
    /// is only ever correct if it yields exactly what the clone did. This
    /// pins that against the shapes the exports actually take — including
    /// `tDialogs` in both of its spellings, and the keys being absent.
    #[test]
    fn taking_a_subtree_yields_what_cloning_it_did() {
        let articles = r#"{"Articles":[{"Id":1,"Questions":[{"Text":"a"}]},
            {"Id":2,"Outputs":[{"Type":"Answer","Text":"x"}]}],"Other":{"n":1}}"#;
        let parsed: serde_json::Value = serde_json::from_str(articles).unwrap();
        assert_eq!(
            extract_articles(articles),
            parsed.get("Articles").cloned().unwrap()
        );

        // tDialogs as a bare array.
        let flat = r#"{"dialogs":{"result":[{"id":7,"nodes":[]}]},
            "tDialogs":[{"id":9}],"conversationVariables":[{"id":1}],
            "contextVariables":[{"id":2}]}"#;
        let p: serde_json::Value = serde_json::from_str(flat).unwrap();
        let (d, t, c, x) = extract_dialogs(flat);
        assert_eq!(d, p.pointer("/dialogs/result").cloned().unwrap());
        assert_eq!(t, p.get("tDialogs").cloned().unwrap());
        assert_eq!(c, p.get("conversationVariables").cloned().unwrap());
        assert_eq!(x, p.get("contextVariables").cloned().unwrap());

        // tDialogs wrapped in a paged object, the other spelling seen in the wild.
        let paged = r#"{"dialogs":{"result":[]},"tDialogs":{"result":[{"id":9}]}}"#;
        let p: serde_json::Value = serde_json::from_str(paged).unwrap();
        let (_, t, c, x) = extract_dialogs(paged);
        assert_eq!(t, p.pointer("/tDialogs/result").cloned().unwrap());
        // Absent keys still fall back to an empty array rather than null.
        assert_eq!(c, serde_json::Value::Array(vec![]));
        assert_eq!(x, serde_json::Value::Array(vec![]));

        // Nothing recognisable at all.
        assert_eq!(extract_articles("not json"), serde_json::Value::Array(vec![]));
        let (d, t, c, x) = extract_dialogs("not json");
        for v in [d, t, c, x] {
            assert_eq!(v, serde_json::Value::Array(vec![]));
        }
    }

    // ── Folder watch debounce ───────────────────────────────────────────────

    fn burst(first_ago: Duration, last_ago: Duration) -> (PendingChange, Instant) {
        let now = Instant::now();
        (
            PendingChange {
                first_seen: now - first_ago,
                last_seen: now - last_ago,
            },
            now,
        )
    }

    /// The bug this whole mechanism exists for: an export drop is several files
    /// and each file is several events, so a burst still being written must not
    /// report anything yet.
    #[test]
    fn a_burst_still_being_written_reports_nothing() {
        let (pending, now) = burst(Duration::from_millis(400), Duration::from_millis(100));
        assert!(!burst_has_settled(pending, now));
    }

    #[test]
    fn a_folder_that_has_gone_quiet_reports_once() {
        let (pending, now) = burst(
            WATCH_QUIET_PERIOD * 3,
            WATCH_QUIET_PERIOD + Duration::from_millis(1),
        );
        assert!(burst_has_settled(pending, now));
    }

    /// Each new write pushes `last_seen` forward, so silence alone would never
    /// arrive for a slow copy over a network share. Reporting late beats never.
    #[test]
    fn a_folder_that_never_goes_quiet_still_reports() {
        let (pending, now) = burst(WATCH_MAX_WAIT + Duration::from_millis(1), Duration::ZERO);
        assert!(burst_has_settled(pending, now));
    }

    /// A quiet period longer than the cap would make the cap the only rule that
    /// ever fired, turning the debounce into a fixed 6-second delay.
    #[test]
    fn the_quiet_period_is_shorter_than_the_cap() {
        assert!(WATCH_QUIET_PERIOD < WATCH_MAX_WAIT);
    }

    /// Replay a scripted stream of filesystem events through the same two rules
    /// the watcher uses — fold into the pending burst if there is one, and
    /// report when [`burst_has_settled`] says so — and count what comes out.
    ///
    /// This is the half that isn't in `burst_has_settled`: whether a second
    /// event *extends* the wait or starts a second notification.
    fn notifications_for(event_offsets: &[Duration]) -> usize {
        let start = Instant::now();
        let mut offsets = event_offsets.to_vec();
        offsets.sort();
        let last = offsets.last().copied().unwrap_or_default();
        let mut pending: Option<PendingChange> = None;
        let mut delivered = 0;
        let mut reports = 0;
        let mut step = Duration::ZERO;
        // Run well past the last event so every burst gets to finish.
        while step <= last + WATCH_MAX_WAIT + WATCH_QUIET_PERIOD {
            let now = start + step;
            while delivered < offsets.len() && offsets[delivered] <= step {
                delivered += 1;
                match pending.as_mut() {
                    Some(burst) => burst.last_seen = now,
                    None => {
                        pending = Some(PendingChange {
                            first_seen: now,
                            last_seen: now,
                        })
                    }
                }
            }
            if let Some(burst) = pending {
                if burst_has_settled(burst, now) {
                    pending = None;
                    reports += 1;
                }
            }
            step += WATCH_POLL_INTERVAL;
        }
        reports
    }

    /// The reported symptom. Three export files, several writes each, spread
    /// over a couple of seconds — under the old leading-edge throttle that was
    /// a notification every 700 ms.
    #[test]
    fn one_export_drop_is_one_notification() {
        let drop: Vec<Duration> = [0, 120, 130, 300, 640, 900, 950, 1400, 1750, 1800, 2100]
            .iter()
            .map(|ms| Duration::from_millis(*ms))
            .collect();
        assert_eq!(notifications_for(&drop), 1);
    }

    /// …but two genuinely separate drops are still two, or the debounce would
    /// have replaced spam with silence.
    #[test]
    fn two_separate_drops_are_two_notifications() {
        let drops: Vec<Duration> = [0, 200, 400, 9000, 9200, 9400]
            .iter()
            .map(|ms| Duration::from_millis(*ms))
            .collect();
        assert_eq!(notifications_for(&drops), 2);
    }

    /// A folder of real file names with modification times `minutes` ago, for
    /// the older-export tests. Each test removes the folder when it is done.
    fn export_folder(tag: &str, files: &[(&str, u64)]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cai-old-exports-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for (name, minutes) in files {
            let path = dir.join(name);
            fs::write(&path, "x").unwrap();
            let file = fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(SystemTime::now() - Duration::from_secs(minutes * 60))
                .unwrap();
        }
        dir
    }

    fn old_names(dir: &Path) -> Vec<String> {
        old_export_files(dir, |_| true).into_iter().map(|f| f.filename).collect()
    }

    #[test]
    fn older_versions_of_every_kind_are_found_and_the_newest_is_kept() {
        let dir = export_folder("kinds", &[
            ("E_nl_ArticlesExport_2026-03-20.json", 30),
            ("E_nl_ArticlesExport_2026-03-26.json", 1),
            ("E_nl_DialogsExport_2026-03-20.json", 30),
            ("E_nl_DialogsExport_2026-03-26.json", 1),
            ("E_nl_EntitiesExport_2026-03-20.csv", 30),
            ("E_nl_EntitiesExport_2026-03-26.csv", 1),
            ("notes.json", 90),
            ("E_nl_InteractionLog_2026-03-20.csv", 90),
        ]);
        let found = old_export_files(&dir, |_| true);
        let pairs: Vec<(&str, &str)> = found.iter().map(|f| (f.kind.as_str(), f.filename.as_str())).collect();
        assert_eq!(pairs, vec![
            ("Articles", "E_nl_ArticlesExport_2026-03-20.json"),
            ("Dialogs", "E_nl_DialogsExport_2026-03-20.json"),
            ("Entities", "E_nl_EntitiesExport_2026-03-20.csv"),
        ]);
        assert_eq!(found[0].kept_filename, "E_nl_ArticlesExport_2026-03-26.json");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The offer's "keep" and the loader's "read" must be the same file.
    #[test]
    fn the_kept_file_is_the_one_the_loader_reads() {
        let dir = export_folder("loader", &[
            ("E_nl_ArticlesExport_2026-03-20.json", 30),
            ("E_nl_ArticlesExport_2026-03-20 (1).json", 1),
        ]);
        let (kept, _) = older_versions(&dir, "ArticlesExport", "json").unwrap();
        assert_eq!(Some(kept), newest_matching_file(&dir, "ArticlesExport"));
        assert_eq!(old_names(&dir), vec!["E_nl_ArticlesExport_2026-03-20.json"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn another_project_or_culture_is_not_an_older_version() {
        let dir = export_folder("culture", &[
            ("E_nl_ArticlesExport_2026-03-26.json", 1),
            ("E_de_ArticlesExport_2026-03-20.json", 30),
        ]);
        assert!(old_names(&dir).is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// An old file with a fresh modification time gets loaded, and the export
    /// whose name says it is newer must not be what we offer to throw away.
    #[test]
    fn a_file_named_newer_than_the_kept_one_is_never_offered() {
        let dir = export_folder("named-newer", &[
            ("E_nl_ArticlesExport_2026-03-20.json", 1),
            ("E_nl_ArticlesExport_2026-03-26.json", 30),
        ]);
        assert!(old_names(&dir).is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A new export that failed to load leaves the old one as the only good copy.
    #[test]
    fn nothing_is_offered_for_a_kind_whose_newest_file_did_not_load() {
        let dir = export_folder("corrupt", &[
            ("E_nl_ArticlesExport_2026-03-20.json", 30),
            ("E_nl_ArticlesExport_2026-03-26.json", 1),
        ]);
        assert!(old_export_files(&dir, |kind| kind != "Articles").is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The renderer's names are looked up, never joined onto a path. Neither the
    /// newest file nor anything outside the older versions can be reached.
    #[test]
    fn only_a_current_older_version_can_be_removed() {
        let dir = export_folder("remove", &[
            ("E_nl_ArticlesExport_2026-03-20.json", 30),
            ("E_nl_ArticlesExport_2026-03-26.json", 1),
            ("notes.json", 90),
        ]);
        let outside = dir.with_extension("outside.json");
        fs::write(&outside, "x").unwrap();
        let names: Vec<String> = [
            "E_nl_ArticlesExport_2026-03-20.json",
            "E_nl_ArticlesExport_2026-03-26.json",
            "notes.json",
            "../cai-old-exports-outside.json",
            outside.to_str().unwrap(),
        ].iter().map(|s| s.to_string()).collect();
        let result = remove_older_exports(&dir, &names, |path| fs::remove_file(path).map_err(|e| e.to_string()));
        assert_eq!(result.deleted, vec!["E_nl_ArticlesExport_2026-03-20.json"]);
        assert_eq!(result.failed.len(), 4);
        assert!(!dir.join("E_nl_ArticlesExport_2026-03-20.json").exists());
        assert!(dir.join("E_nl_ArticlesExport_2026-03-26.json").exists());
        assert!(dir.join("notes.json").exists());
        assert!(outside.exists());
        fs::remove_file(&outside).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_removal_is_reported_for_that_file_only() {
        let dir = export_folder("fail", &[
            ("E_nl_ArticlesExport_2026-03-20.json", 30),
            ("E_nl_ArticlesExport_2026-03-26.json", 1),
            ("E_nl_DialogsExport_2026-03-20.json", 30),
            ("E_nl_DialogsExport_2026-03-26.json", 1),
        ]);
        let names = vec![
            "E_nl_ArticlesExport_2026-03-20.json".to_string(),
            "E_nl_DialogsExport_2026-03-20.json".to_string(),
        ];
        let result = remove_older_exports(&dir, &names, |path| {
            if file_name_of(path).contains("Articles") { Err("locked".to_string()) } else { Ok(()) }
        });
        assert_eq!(result.deleted, vec!["E_nl_DialogsExport_2026-03-20.json"]);
        assert_eq!(result.failed[0].filename, "E_nl_ArticlesExport_2026-03-20.json");
        assert_eq!(result.failed[0].error, "locked");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Accepting the offer must not earn an "Export Files Updated" dialog, while
    /// a real change arriving alongside it, or later, must still report.
    #[test]
    fn the_watcher_ignores_only_its_own_recent_removals() {
        let now = Instant::now();
        let event = |names: &[&str]| notify::Event {
            kind: EventKind::Any,
            paths: names.iter().map(|n| PathBuf::from("/data").join(n)).collect(),
            attrs: Default::default(),
        };
        let old = "E_nl_ArticlesExport_2026-03-20.json";
        let new = "E_nl_ArticlesExport_2026-03-26.json";
        let own = vec![(old.to_string(), now)];
        assert!(event_is_own_removal(&event(&[old]), &own, now));
        assert!(event_is_own_removal(&event(&[old, ".DS_Store"]), &own, now));
        assert!(!event_is_own_removal(&event(&[new]), &own, now));
        assert!(!event_is_own_removal(&event(&[old, new]), &own, now));
        assert!(!event_is_own_removal(&event(&[old]), &own, now + OWN_REMOVAL_WINDOW));
        assert!(!event_is_own_removal(&event(&[old]), &[], now));
    }

    /// One real file through the real watcher and the real Trash: what macOS
    /// reports for the move must be something the filter recognises. Ignored
    /// because it puts a file in the user's Trash.
    #[test]
    #[ignore]
    fn a_real_move_to_trash_reports_only_the_file_it_moved() {
        use notify::Watcher;
        let dir = export_folder("real-trash", &[
            ("CaiTest_nl_ArticlesExport_2020-01-01.json", 30),
            ("CaiTest_nl_ArticlesExport_2020-01-02.json", 1),
        ]);
        let (tx, rx) = std::sync::mpsc::channel();
        let mut watcher = RecommendedWatcher::new(tx, Config::default()).unwrap();
        watcher.watch(&dir, RecursiveMode::NonRecursive).unwrap();
        std::thread::sleep(Duration::from_secs(2));
        while rx.try_recv().is_ok() {}
        let old = "CaiTest_nl_ArticlesExport_2020-01-01.json".to_string();
        let result = remove_older_exports(&dir, &[old.clone()], move_to_trash);
        assert_eq!(result.deleted, vec![old.clone()], "{:?}", result.failed.first().map(|f| &f.error));
        let own = vec![(old.clone(), Instant::now())];
        let mut seen = 0;
        while let Ok(event) = rx.recv_timeout(Duration::from_secs(3)) {
            let event = event.unwrap();
            println!("{:?} {:?}", event.kind, event.paths);
            if should_emit_for_event(&event) {
                seen += 1;
                assert!(event_is_own_removal(&event, &own, Instant::now()));
            }
        }
        assert!(seen > 0, "the move should have been reported at all");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A single event is the ordinary case — one file replaced by hand.
    #[test]
    fn a_lone_change_is_still_reported() {
        assert_eq!(notifications_for(&[Duration::ZERO]), 1);
    }

    // ── Settings backup ─────────────────────────────────────────────────────

    fn a_real_analytics_config() -> AnalyticsConfig {
        AnalyticsConfig {
            client_id: "cid-123".into(),
            client_secret: "SUPER-SECRET-VALUE".into(),
            customer_key: "cust-key".into(),
            project_key: "proj-key".into(),
            culture: "nl-NL".into(),
            environment: "Production".into(),
            active_session_only: false,
        }
    }

    const A_BACKUP: &str = r#"{"app":"cm-conversation-dashboard","kind":"settings",
        "schemaVersion":2,"settings":{"cm-base-url":"https://example.test/"}}"#;

    /// The point of exporting credentials at all: a restore that leaves you
    /// re-typing a client secret is not a restore.
    #[test]
    fn a_backup_carries_the_client_secret() {
        let doc = backup_with_analytics(A_BACKUP, &a_real_analytics_config()).unwrap();
        let section = &doc[SETTINGS_BACKUP_ANALYTICS_KEY];
        assert_eq!(section["clientSecret"], "SUPER-SECRET-VALUE");
        assert_eq!(section["customerKey"], "cust-key");
        // The renderer's own half must survive untouched beside it.
        assert_eq!(doc["settings"]["cm-base-url"], "https://example.test/");
    }

    /// Writing a block of empty strings would read as "credentials were
    /// exported and they are blank", which on restore is worse than silence.
    #[test]
    fn an_unconfigured_analytics_api_adds_no_section() {
        let doc = backup_with_analytics(A_BACKUP, &AnalyticsConfig::default()).unwrap();
        assert!(doc.get(SETTINGS_BACKUP_ANALYTICS_KEY).is_none());
    }

    #[test]
    fn a_backup_round_trips_its_credentials() {
        let cfg = a_real_analytics_config();
        let doc = backup_with_analytics(A_BACKUP, &cfg).unwrap();
        assert_eq!(analytics_from_backup(&doc).unwrap(), Some(cfg));
    }

    #[test]
    fn a_backup_without_credentials_restores_none() {
        let doc: serde_json::Value = serde_json::from_str(A_BACKUP).unwrap();
        assert_eq!(analytics_from_backup(&doc).unwrap(), None);
    }

    /// A truncated or hand-edited section must not be silently skipped — that
    /// would leave the localStorage half restored and the credentials stale.
    #[test]
    fn an_unreadable_analytics_section_is_an_error_not_a_skip() {
        let doc: serde_json::Value =
            serde_json::json!({ "kind": "settings", "analyticsApi": "not an object" });
        assert!(analytics_from_backup(&doc).is_err());
    }

    /// The invariant the split between these two halves exists to protect: what
    /// `import_settings_backup` hands back to the renderer is the `settings`
    /// object alone, so the secret reaches disk but never the IPC bridge.
    #[test]
    fn the_secret_is_never_in_what_the_renderer_receives() {
        let doc = backup_with_analytics(A_BACKUP, &a_real_analytics_config()).unwrap();
        let to_renderer = doc.get("settings").cloned().unwrap();
        assert!(!to_renderer.to_string().contains("SUPER-SECRET-VALUE"));
        // And it really was in the file, so this test cannot pass vacuously.
        assert!(doc.to_string().contains("SUPER-SECRET-VALUE"));
    }

    fn test_conn() -> Connection {
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
        conn.execute_batch(DB_SCHEMA).expect("schema");
        conn
    }

    /// One interaction row, covering every column `session_summary` derives from.
    struct Row<'a> {
        log_id: i64,
        session: &'a str,
        ts: &'a str,
        value: &'a str,
        main_type: &'a str,
        all_types: &'a str,
        feedback: &'a str,
        quality: f64,
        recog_type: &'a str,
        contexts: &'a str,
    }

    fn insert_row(conn: &Connection, r: Row) {
        conn.execute(
            "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, timestamp_start, \
             timestamp_end, culture, interaction_value, main_interaction_type, \
             all_interaction_types, feedback_info, recognition_quality, recognition_type, \
             contexts, imported_at) \
             VALUES (?1,'u',?2,?3,?3,'nl',?4,?5,?6,?7,?8,?9,?10,0)",
            params![
                r.log_id, r.session, r.ts, r.value, r.main_type, r.all_types, r.feedback,
                r.quality, r.recog_type, r.contexts
            ],
        )
        .expect("insert interaction");
    }

    /// Every summary row as comparable text. `updated_at` is excluded — it is a
    /// wall-clock stamp, not derived state.
    fn summary_snapshot(conn: &Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare(
                "SELECT session_uuid, first_ts, last_ts, interaction_count, culture, \
                 first_user_message, contexts_snapshot, has_real_user_input, has_gen_ai, \
                 has_neg_feedback, has_pos_feedback, min_positive_recognition_quality, \
                 has_zero_recog, last_log_id FROM session_summary ORDER BY session_uuid",
            )
            .expect("prepare snapshot");
        let rows = stmt
            .query_map([], |row| {
                let mut out = String::new();
                for i in 0..14 {
                    let v: rusqlite::types::Value = row.get(i)?;
                    out.push_str(&format!("{v:?}|"));
                }
                Ok(out)
            })
            .expect("snapshot query")
            .collect::<Result<Vec<_>, _>>()
            .expect("snapshot rows");
        rows
    }

    fn mark_touched(conn: &Connection, sessions: &[&str]) {
        for s in sessions {
            conn.execute(
                &format!("INSERT OR IGNORE INTO {TOUCHED_TABLE}(session_uuid) VALUES (?1)"),
                params![s],
            )
            .expect("mark touched");
        }
    }

    /// A varied starting corpus: multiple sessions, each exercising a different
    /// branch of the summary SELECT.
    fn seed_corpus(conn: &Connection) {
        insert_row(conn, Row { log_id: 1, session: "s1", ts: "2026-06-01T09:00:00", value: "hoe laat open", main_type: "Question", all_types: "Question", feedback: "", quality: 0.9, recog_type: "Faq", contexts: r#"[{"name":"park","value":"efteling"}]"# });
        insert_row(conn, Row { log_id: 2, session: "s1", ts: "2026-06-01T09:01:00", value: "continue", main_type: "Event", all_types: "Event", feedback: r#"{"score": 1}"#, quality: 0.0, recog_type: "", contexts: "[]" });
        insert_row(conn, Row { log_id: 3, session: "s2", ts: "2026-06-01T10:00:00", value: "#start#", main_type: "Event", all_types: "Event", feedback: "", quality: 0.0, recog_type: "Faq", contexts: "" });
        insert_row(conn, Row { log_id: 4, session: "s2", ts: "2026-06-01T10:05:00", value: "parkeren", main_type: "GenerativeAI", all_types: "GenerativeAI", feedback: r#"{"score": -1}"#, quality: 0.4, recog_type: "GenerativeAI", contexts: r#"[{"name":"lang","value":"nl"}]"# });
        insert_row(conn, Row { log_id: 5, session: "s3", ts: "2026-06-02T11:00:00", value: "kaartjes", main_type: "Question", all_types: "Question", feedback: "", quality: 0.55, recog_type: "Faq", contexts: r#"[{"name":"park","value":"efteling"}]"# });
    }

    /// The scoped rebuild is only safe if it is indistinguishable from the full
    /// rebuild. This is the property the whole import speed-up rests on: adding
    /// rows to some sessions must leave the summary exactly as a from-scratch
    /// rebuild would, for touched and untouched sessions alike.
    #[test]
    fn scoped_summary_rebuild_matches_a_full_rebuild() {
        let conn = test_conn();
        seed_corpus(&conn);
        rebuild_session_summary(&conn).expect("initial full rebuild");
        let before = summary_snapshot(&conn);
        assert_eq!(before.len(), 3);

        reset_touched_sessions(&conn).expect("touched table");

        // A later import: new rows for an existing session, plus a brand new one.
        insert_row(&conn, Row { log_id: 6, session: "s1", ts: "2026-06-03T08:00:00", value: "en hotel?", main_type: "Question", all_types: "Question,GenerativeAI", feedback: r#"{"score": -1}"#, quality: 0.2, recog_type: "Faq", contexts: r#"[{"name":"stay","value":"hotel"}]"# });
        insert_row(&conn, Row { log_id: 7, session: "s4", ts: "2026-06-03T08:30:00", value: "annuleren", main_type: "Question", all_types: "Question", feedback: "", quality: 0.0, recog_type: "Faq", contexts: "[]" });
        mark_touched(&conn, &["s1", "s4"]);
        rebuild_session_summary_touched(&conn).expect("scoped rebuild");
        let scoped = summary_snapshot(&conn);

        // The full rebuild is the oracle.
        rebuild_session_summary(&conn).expect("full rebuild");
        let full = summary_snapshot(&conn);

        assert_eq!(scoped.len(), 4, "new session must appear");
        assert_eq!(
            scoped, full,
            "scoped rebuild diverged from a full rebuild — import would corrupt session_summary"
        );
        // s2 and s3 were untouched and must be byte-identical to before.
        assert!(before[1..].iter().all(|r| scoped.contains(r)));
    }

    /// Reopening the open file must not run beside the old connection.
    ///
    /// The old connection is left holding a write lock, as it would be in the
    /// middle of any write command. Through `open_into_state` it is closed
    /// first (rolling its transaction back) and the reopen goes through.
    #[test]
    fn reopening_the_open_database_does_not_lock_against_itself() {
        let dir = std::env::temp_dir().join(format!("cai-reopen-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let db_path = dir.join("t.db");
        for suffix in ["", "-wal", "-shm"] {
            let _ = fs::remove_file(format!("{}{suffix}", db_path.display()));
        }
        let path = db_path.to_str().unwrap().to_string();
        let db: SharedDbState = Arc::new(Mutex::new(DbState::default()));
        open_into_state(&db, &path, NO_MIGRATION_PROGRESS).expect("first open");

        let hold_write_lock = |db: &SharedDbState| {
            let state = db.lock().unwrap();
            let conn = state.conn.as_ref().unwrap();
            conn.execute_batch("BEGIN IMMEDIATE").unwrap();
            conn.execute("INSERT INTO imported_windows(day, hours) VALUES ('2026-01-01', 1)", [])
                .unwrap();
        };

        // Control: a second connection beside the first — which is what
        // `set_db_path` used to open — cannot write. It is opened raw with no
        // busy wait, because through `open_db_reporting` the same collision
        // costs the 5 s busy timeout per write the open attempts: it "opens",
        // having skipped the migrations that met the lock, and then fails on
        // the first write. Those skipped migrations are the "will retry on
        // next open: database is locked" warnings in the app log.
        hold_write_lock(&db);
        let beside = Connection::open(&path).unwrap();
        beside.busy_timeout(Duration::ZERO).unwrap();
        let w = beside
            .execute("INSERT INTO imported_windows(day, hours) VALUES ('2026-01-02', 1)", [])
            .map_err(|e| e.to_string());
        assert!(
            w.as_ref().is_err_and(|e| e.contains("locked")),
            "the control must lock, or this test proves nothing: {w:?}"
        );
        drop(beside);

        // The fix: the same reopen through `open_into_state`.
        // Beside the old connection this reopen would still end up working —
        // the old one is dropped at the swap — but only after sitting out the
        // busy timeout on every write the open attempts. Time is what tells.
        let started = Instant::now();
        open_into_state(&db, &path, NO_MIGRATION_PROGRESS).expect("reopen does not lock");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the reopen waited on the old connection's lock ({:?})",
            started.elapsed()
        );
        let state = db.lock().unwrap();
        assert_eq!(state.path.as_deref(), Some(path.as_str()));
        let conn = state.conn.as_ref().unwrap();
        conn.execute("INSERT INTO imported_windows(day, hours) VALUES ('2026-01-03', 1)", [])
            .expect("the reopened database takes writes");
        let held: i64 = conn
            .query_row("SELECT COUNT(*) FROM imported_windows WHERE day = '2026-01-01'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(held, 0, "the old connection's open transaction was rolled back, not left behind");
        drop(state);
        let _ = fs::remove_dir_all(&dir);
    }

    /// End-to-end: run a real portal CSV through the real import and confirm the
    /// summary it leaves behind is exactly what a full rebuild would produce.
    ///
    /// This is the one test that exercises the touched-session collection inside
    /// the batch loop, rather than marking sessions by hand. Skips when the
    /// gitignored sample export isn't present.
    #[test]
    fn a_real_import_leaves_the_same_summary_as_a_full_rebuild() {
        let csv_path =
            std::path::Path::new("../Efteling_EFTELING_nl_InteractionLog_2026-03-25-2.csv");
        if !csv_path.exists() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("cai-import-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let db_path = dir.join("t.db");
        let _ = fs::remove_file(&db_path);
        let mut conn = Connection::open(&db_path).expect("open db");
        conn.execute_batch(DB_SCHEMA).expect("schema");
        conn.execute_batch(FTS_SCHEMA).expect("fts schema");

        // Retention has to be wide enough that the 2026 sample isn't purged.
        let res = import_csv_into(&mut conn, csv_path.to_str().unwrap(), b'|', true)
            .expect("import succeeds");
        assert!(res.inserted > 0, "sample export produced no rows");

        let after_import = summary_snapshot(&conn);
        rebuild_session_summary(&conn).expect("full rebuild");
        assert_eq!(
            after_import,
            summary_snapshot(&conn),
            "a real import left session_summary different from a full rebuild"
        );

        // Re-importing the same file is a pure duplicate run: nothing inserted,
        // and the summary must still be correct afterwards.
        let again = import_csv_into(&mut conn, csv_path.to_str().unwrap(), b'|', true)
            .expect("re-import succeeds");
        assert_eq!(again.inserted, 0, "re-import should insert nothing");
        assert_eq!(
            again.skipped,
            res.inserted + res.skipped,
            "every row should be skipped the second time"
        );
        assert_eq!(
            summary_snapshot(&conn),
            after_import,
            "a duplicate re-import changed the summary"
        );

        // Third run with rows genuinely missing, so the batch loop actually
        // writes to the touched-session table again. Each import drops and
        // recreates that temp table, so this is also what proves the cached
        // INSERT statement survives the recreate.
        let cut: i64 = conn
            .query_row("SELECT log_id FROM interactions ORDER BY log_id LIMIT 1", [], |r| r.get(0))
            .expect("pick a row");
        conn.execute("DELETE FROM interactions WHERE log_id <= ?1", params![cut])
            .expect("delete a row");
        conn.execute("DELETE FROM interactions_fts WHERE rowid <= ?1", params![cut])
            .expect("delete fts row");
        let refill = import_csv_into(&mut conn, csv_path.to_str().unwrap(), b'|', true)
            .expect("third import succeeds");
        assert!(refill.inserted > 0, "deleted rows should come back");
        let after_refill = summary_snapshot(&conn);
        rebuild_session_summary(&conn).expect("full rebuild");
        assert_eq!(
            after_refill,
            summary_snapshot(&conn),
            "summary diverged after re-inserting deleted rows"
        );

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Split a portal CSV into `parts` files, each carrying the shared header.
    ///
    /// Used to drive a multi-file import run the way the Analytics API path does,
    /// where each downloaded window arrives as its own temp CSV.
    fn split_csv(src: &std::path::Path, dir: &std::path::Path, parts: usize) -> Vec<PathBuf> {
        let text = fs::read_to_string(src).expect("read sample csv");
        let mut lines = text.lines();
        let header = lines.next().expect("header line");
        let body: Vec<&str> = lines.collect();
        let per = body.len().div_ceil(parts.max(1));
        body.chunks(per.max(1))
            .enumerate()
            .map(|(i, chunk)| {
                let path = dir.join(format!("part-{i}.csv"));
                let mut out = String::with_capacity(header.len() + chunk.len() * 200);
                out.push_str(header);
                for line in chunk {
                    out.push('\n');
                    out.push_str(line);
                }
                fs::write(&path, out).expect("write part");
                path
            })
            .collect()
    }

    /// The property the whole run-scoped finalize rests on: importing N files
    /// with the tail deferred, then finalizing once, must leave `session_summary`
    /// exactly as a from-scratch rebuild would.
    ///
    /// If this ever fails, deferring the tail is corrupting derived state and the
    /// optimisation has to come out — not be papered over with a full rebuild.
    #[test]
    fn a_deferred_import_run_finalized_once_matches_a_full_rebuild() {
        let csv_path =
            std::path::Path::new("../Efteling_EFTELING_nl_InteractionLog_2026-03-25-2.csv");
        if !csv_path.exists() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("cai-deferred-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        let db_path = dir.join("t.db");
        let mut conn = Connection::open(&db_path).expect("open db");
        conn.execute_batch(DB_SCHEMA).expect("schema");
        conn.execute_batch(FTS_SCHEMA).expect("fts schema");

        let parts = split_csv(csv_path, &dir, 3);
        assert_eq!(parts.len(), 3, "sample export too small to split");

        // One run: reset the touched set once, import every part with the tail
        // deferred, finalize once.
        reset_touched_sessions(&conn).expect("begin run");
        set_meta_flag(&conn, META_PENDING_FINALIZE);
        let mut inserted = 0;
        for p in &parts {
            let r = import_csv_into(&mut conn, p.to_str().unwrap(), b'|', false)
                .expect("deferred import succeeds");
            inserted += r.inserted;
        }
        assert!(inserted > 0, "sample export produced no rows");
        finalize_import_run_into(&mut conn).expect("finalize succeeds");

        assert!(
            !meta_flag_set(&conn, META_PENDING_FINALIZE),
            "finalize must clear the crash marker"
        );
        // A first import into a database that had none takes the planner
        // statistics — see `refresh_planner_stats`.
        let stats: i64 = conn
            .query_row("SELECT COUNT(*) FROM sqlite_stat1 WHERE tbl = 'session_summary'", [], |r| r.get(0))
            .unwrap_or(0);
        assert!(stats > 0, "the run's finish took no planner statistics");

        let after_run = summary_snapshot(&conn);
        rebuild_session_summary(&conn).expect("full rebuild");
        assert_eq!(
            after_run,
            summary_snapshot(&conn),
            "a deferred run left session_summary different from a full rebuild"
        );

        // And the deferred path must land exactly the same rows as the
        // self-contained one — the split is about *when* work happens, not what.
        let fts_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM interactions_fts", [], |r| r.get(0))
            .expect("count fts");
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM interactions", [], |r| r.get(0))
            .expect("count rows");
        assert_eq!(rows, inserted, "row count should match what was inserted");
        assert_eq!(fts_rows, rows, "every row must be indexed exactly once");

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The per-run `needs_recog_backfill` probe skips an indexed UPDATE for
    /// every duplicate row. It is only safe if a false result can never hide a
    /// row that genuinely needed filling in.
    ///
    /// Drives both directions: a database with an empty `recognition_details`
    /// must still get it filled, and one without must be left alone.
    #[test]
    fn the_recognition_details_probe_never_skips_a_needed_backfill() {
        let dir = std::env::temp_dir().join(format!("cai-recog-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        let csv = dir.join("in.csv");
        let header = "LogId|InteractionUuid|SessionUuid|TimestampStart|TimestampEnd|Culture|\
                      MainInteractionType|AllInteractionTypes|InteractionValue|OutputText|\
                      RecognitionType|RecognitionQuality|RecognitionDetails|Contexts";
        let row = "1|u1|s1|03/25/2026 09:30:22|03/25/2026 09:30:25|nl|\
                   Question|Question|openingstijden|Wij zijn open|Faq|88|{\"intent\":\"hours\"}|[]";
        fs::write(&csv, format!("{header}\n{row}\n")).expect("write csv");

        let mut conn = test_conn();
        conn.execute_batch(FTS_SCHEMA).expect("fts schema");
        // A pre-existing row for the same log_id, with the details missing —
        // exactly what the backfill exists for.
        conn.execute_batch(
            "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, timestamp_start, \
             recognition_details, imported_at) VALUES (1,'u1','s1','2026-03-25T09:30:22','',0)",
        )
        .expect("seed row");

        let res = import_csv_into(&mut conn, csv.to_str().unwrap(), b'|', true)
            .expect("import");
        assert_eq!(res.inserted, 0, "the row already exists");
        assert_eq!(res.skipped, 1);
        let filled: String = conn
            .query_row(
                "SELECT recognition_details FROM interactions WHERE log_id = 1",
                [],
                |r| r.get(0),
            )
            .expect("read back");
        assert_eq!(
            filled, r#"{"intent":"hours"}"#,
            "the probe skipped a backfill that was genuinely needed"
        );

        // Second run: nothing is empty now, so the probe turns the backfill off.
        // The value must survive untouched rather than being cleared.
        let again = import_csv_into(&mut conn, csv.to_str().unwrap(), b'|', true)
            .expect("re-import");
        assert_eq!(again.skipped, 1);
        let still: String = conn
            .query_row(
                "SELECT recognition_details FROM interactions WHERE log_id = 1",
                [],
                |r| r.get(0),
            )
            .expect("read back");
        assert_eq!(still, r#"{"intent":"hours"}"#);

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The dead-index migration must not take a live index with it.
    ///
    /// `idx_session_uuid` was only safe to drop because the composite indexes
    /// cover a bare `session_uuid = ?`. If a future change removes those, this
    /// fails rather than quietly turning every session lookup into a scan.
    #[test]
    fn dropping_the_dead_indexes_leaves_session_lookups_indexed() {
        let dir = std::env::temp_dir().join(format!("cai-index-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        let db_path = dir.join("t.db");
        let db_str = db_path.to_str().unwrap();

        // Start from the old schema, so this exercises the migration path an
        // existing database takes rather than just the new CREATE statements.
        {
            let conn = Connection::open(db_str).expect("open");
            conn.execute_batch(DB_SCHEMA).expect("schema");
            conn.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_session_uuid ON interactions(session_uuid);\
                 CREATE INDEX IF NOT EXISTS idx_type ON interactions(main_interaction_type);\
                 CREATE INDEX IF NOT EXISTS idx_feedback ON interactions(feedback_info) \
                   WHERE feedback_info IS NOT NULL AND feedback_info != '';",
            )
            .expect("legacy indexes");
        }

        let conn = open_db(db_str).expect("open_db migrates");
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='index' AND tbl_name='interactions'")
            .expect("prepare");
        let names: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("names");
        for dead in ["idx_session_uuid", "idx_type", "idx_feedback"] {
            assert!(!names.iter().any(|n| n == dead), "{dead} should have been dropped");
        }

        let plan: String = conn
            .query_row(
                "EXPLAIN QUERY PLAN SELECT log_id FROM interactions WHERE session_uuid = 'x'",
                [],
                |r| r.get(3),
            )
            .expect("explain");
        // Either composite is fine, covering or not — what matters is that it
        // is not a SCAN.
        assert!(
            plan.contains("idx_session_") && !plan.contains("SCAN"),
            "session lookups must stay indexed after the migration, got: {plan}"
        );

        drop(stmt);
        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A contentless FTS table accepts a duplicate rowid silently instead of
    /// raising, so the only thing standing between a re-import and a
    /// double-indexed row is the `Ok(1)` gate in the import loop — and the FTS
    /// insert is wrapped in `let _ =`, which would swallow the error anyway.
    ///
    /// A double-indexed row is not visibly broken; it just quietly inflates
    /// every match. This is the test that would catch it.
    #[test]
    fn a_duplicate_row_is_never_indexed_twice() {
        let csv_path =
            std::path::Path::new("../Efteling_EFTELING_nl_InteractionLog_2026-03-25-2.csv");
        if !csv_path.exists() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("cai-fts-dup-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        let db_path = dir.join("t.db");
        let mut conn = open_db(db_path.to_str().unwrap()).expect("open");

        let first = import_csv_into(&mut conn, csv_path.to_str().unwrap(), b'|', true)
            .expect("import");
        assert!(first.inserted > 0);
        let count_fts = |c: &Connection| -> i64 {
            c.query_row("SELECT COUNT(*) FROM interactions_fts", [], |r| r.get(0))
                .expect("count fts")
        };
        let count_rows = |c: &Connection| -> i64 {
            c.query_row("SELECT COUNT(*) FROM interactions", [], |r| r.get(0))
                .expect("count rows")
        };
        assert_eq!(count_fts(&conn), count_rows(&conn));

        // Pick a term that exists, and record how many rows match it.
        let term = "openingstijden";
        let hits_before: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM interactions_fts WHERE interactions_fts MATCH ?1",
                params![term],
                |r| r.get(0),
            )
            .expect("match");

        // Re-import the identical file three times.
        for _ in 0..3 {
            let again =
                import_csv_into(&mut conn, csv_path.to_str().unwrap(), b'|', true)
                    .expect("re-import");
            assert_eq!(again.inserted, 0, "a re-import must insert nothing");
        }

        assert_eq!(
            count_fts(&conn),
            count_rows(&conn),
            "re-importing duplicated rows in the search index"
        );
        let hits_after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM interactions_fts WHERE interactions_fts MATCH ?1",
                params![term],
                |r| r.get(0),
            )
            .expect("match");
        assert_eq!(hits_after, hits_before, "match count drifted after re-imports");

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A database written before the contentless migration must be detected,
    /// migrated and reindexed on open — without losing a single row.
    #[test]
    fn a_legacy_standalone_fts_table_is_migrated_and_reindexed_on_open() {
        let dir = std::env::temp_dir().join(format!("cai-fts-mig-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        let db_path = dir.join("t.db");
        let db_str = db_path.to_str().unwrap();

        {
            let conn = Connection::open(db_str).expect("open");
            conn.execute_batch(DB_SCHEMA).expect("schema");
            conn.execute_batch(
                "CREATE VIRTUAL TABLE interactions_fts USING fts5(\
                   interaction_value, output_text, article_ids, dialog_paths, \
                   tokenize = 'unicode61 remove_diacritics 1');",
            )
            .expect("legacy fts");
            seed_corpus(&conn);
            conn.execute_batch(
                "INSERT INTO interactions_fts(rowid, interaction_value, output_text, article_ids, dialog_paths) \
                 SELECT log_id, COALESCE(interaction_value,''), '', '', '' FROM interactions",
            )
            .expect("populate legacy fts");
            // The shadow content table is what the migration exists to remove.
            let has_content: bool = conn
                .query_row(
                    "SELECT 1 FROM sqlite_master WHERE name='interactions_fts_content'",
                    [],
                    |_| Ok(true),
                )
                .unwrap_or(false);
            assert!(has_content, "test setup: legacy table should store content");
        }

        let conn = open_db(db_str).expect("open migrates");

        let sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='interactions_fts'",
                [],
                |r| r.get(0),
            )
            .expect("read ddl");
        assert!(sql.contains(FTS_CONTENTLESS_MARKER), "not migrated: {sql}");
        let has_content: bool = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE name='interactions_fts_content'",
                [],
                |_| Ok(true),
            )
            .unwrap_or(false);
        assert!(!has_content, "the duplicate content table should be gone");

        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM interactions", [], |r| r.get(0))
            .expect("count");
        let indexed: i64 = conn
            .query_row("SELECT COUNT(*) FROM interactions_fts", [], |r| r.get(0))
            .expect("count fts");
        assert_eq!(indexed, rows, "migration must reindex every row");
        // And the reindexed content must actually be searchable.
        let hits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM interactions_fts WHERE interactions_fts MATCH 'parkeren'",
                [],
                |r| r.get(0),
            )
            .expect("match");
        assert!(hits > 0, "reindexed rows should be findable");

        // Opening again is a no-op — it must not reindex on every launch.
        drop(conn);
        let conn = open_db(db_str).expect("reopen");
        assert!(!repair_fts_index(&conn, true), "a migrated database must not reindex again");

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A run that dies before finalizing must repair itself on the next open.
    ///
    /// Deliberately built in the case `ensure_session_summary` cannot see: rows
    /// added only to sessions it already knows about, below the highest `log_id`
    /// it has recorded. Both of its invariants hold, so without the durable
    /// `pending_finalize` marker nothing would trigger a rebuild and the stale
    /// counts would survive indefinitely.
    /// A conversation's interaction count is its answers, and a database
    /// summarised before that rule is recounted once when it is opened — and
    /// only once, which is what the version stamp is for.
    #[test]
    fn the_summary_counts_answers_and_an_older_database_is_recounted_once() {
        let dir = std::env::temp_dir().join(format!("cai-answers-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        let db_path = dir.join("t.db");
        let db_str = db_path.to_str().unwrap();
        let count = |conn: &Connection| -> i64 {
            conn.query_row(
                "SELECT interaction_count FROM session_summary WHERE session_uuid = 'x'",
                [],
                |r| r.get(0),
            )
            .expect("summary row")
        };
        {
            let conn = open_db(db_str).expect("open");
            for (log_id, main_type) in [(1, "Event"), (2, "Question"), (3, "Feedback"), (4, "Dialog"), (5, "LinkClick")] {
                insert_row(&conn, Row { log_id, session: "x", ts: "2026-06-01T09:00:00", value: "v", main_type, all_types: main_type, feedback: "", quality: 0.8, recog_type: "Faq", contexts: "" });
            }
            rebuild_session_summary(&conn).expect("rebuild");
            assert_eq!(count(&conn), 2, "the Question and the Dialog answer; the rest are not interactions");
            assert!(is_answer_type("Question") && !is_answer_type("Event"));
        }
        // What a database summarised by an older build looks like: every row
        // counted, and no rules stamp.
        {
            let conn = Connection::open(db_str).expect("raw open");
            conn.execute("UPDATE session_summary SET interaction_count = 5", []).expect("old count");
            conn.execute("DELETE FROM app_meta WHERE key = ?1", params![META_SESSION_SUMMARY_RULES])
                .expect("unstamp");
        }
        {
            let conn = open_db(db_str).expect("reopen");
            assert_eq!(count(&conn), 2, "recounted on open");
            assert_eq!(meta_flag_version(&conn, META_SESSION_SUMMARY_RULES), SESSION_SUMMARY_RULES_VERSION);
            conn.execute("UPDATE session_summary SET interaction_count = 42", []).expect("marker");
        }
        let conn = open_db(db_str).expect("third open");
        assert_eq!(count(&conn), 42, "a stamped database is not rebuilt again");
        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_abandoned_run_is_repaired_on_open() {
        let dir = std::env::temp_dir().join(format!("cai-abandoned-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        let db_path = dir.join("t.db");
        let db_str = db_path.to_str().unwrap();

        {
            let conn = open_db(db_str).expect("open");
            seed_corpus(&conn);
            // A later row on an existing session, so the high-water mark sits
            // above the gap the abandoned run will fill.
            insert_row(&conn, Row { log_id: 9, session: "s1", ts: "2026-06-04T09:00:00", value: "tot ziens", main_type: "Question", all_types: "Question", feedback: "", quality: 0.8, recog_type: "Faq", contexts: "" });
            rebuild_session_summary(&conn).expect("baseline rebuild");
        }

        // A run starts, adds a row to an existing session with a log_id below the
        // recorded maximum, then the process dies before finalizing.
        {
            let conn = open_db(db_str).expect("reopen");
            reset_touched_sessions(&conn).expect("begin run");
            set_meta_flag(&conn, META_PENDING_FINALIZE);
            insert_row(&conn, Row { log_id: 6, session: "s1", ts: "2026-06-01T09:02:00", value: "en de prijzen?", main_type: "Question", all_types: "Question", feedback: "", quality: 0.9, recog_type: "Faq", contexts: "" });
            mark_touched(&conn, &["s1"]);
            // No finalize: the connection just goes away.
        }

        // Confirm the hole is real — this is what makes the marker necessary.
        {
            let conn = Connection::open(db_str).expect("raw open");
            let sessions: i64 = conn
                .query_row(
                    "SELECT COUNT(DISTINCT session_uuid) FROM interactions WHERE session_uuid != ''",
                    [], |r| r.get(0),
                )
                .expect("count");
            let summaries: i64 = conn
                .query_row("SELECT COUNT(*) FROM session_summary", [], |r| r.get(0))
                .expect("count");
            let max_log: i64 = conn
                .query_row("SELECT MAX(log_id) FROM interactions", [], |r| r.get(0))
                .expect("max");
            let max_summary: i64 = conn
                .query_row("SELECT MAX(last_log_id) FROM session_summary", [], |r| r.get(0))
                .expect("max");
            assert_eq!(sessions, summaries, "test setup: session counts must match");
            assert_eq!(max_log, max_summary, "test setup: high-water marks must match");
        }

        // Opening the database sees the marker and rebuilds in full.
        let conn = open_db(db_str).expect("open after crash");
        assert!(
            !meta_flag_set(&conn, META_PENDING_FINALIZE),
            "the marker must be cleared once repaired"
        );
        let repaired = summary_snapshot(&conn);
        rebuild_session_summary(&conn).expect("oracle rebuild");
        assert_eq!(
            repaired,
            summary_snapshot(&conn),
            "an abandoned run left session_summary stale after reopening"
        );

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The same equivalence, against a real database when one is available.
    ///
    /// Synthetic corpora can't cover the shapes real interaction logs contain, so
    /// point `CAI_TEST_DB` at a copy of a real conversations database to check
    /// the scoped rebuild against a full one across every session in it. Skips
    /// silently when the variable is unset, like the portal-CSV regression test.
    #[test]
    fn scoped_rebuild_matches_a_full_rebuild_on_a_real_database() {
        let Ok(path) = std::env::var("CAI_TEST_DB") else {
            return;
        };
        let conn = Connection::open(&path).expect("open test database");
        rebuild_session_summary(&conn).expect("baseline full rebuild");

        // Treat the most recent UTC day as "the day just imported".
        let day: String = conn
            .query_row(
                "SELECT MAX(DATE(timestamp_start)) FROM interactions",
                [],
                |r| r.get(0),
            )
            .expect("latest day");
        reset_touched_sessions(&conn).expect("touched table");
        let touched = conn
            .execute(
                &format!(
                    "INSERT OR IGNORE INTO {TOUCHED_TABLE}(session_uuid) \
                     SELECT DISTINCT session_uuid FROM interactions \
                     WHERE DATE(timestamp_start) = ?1 AND session_uuid != ''"
                ),
                params![day],
            )
            .expect("mark touched");
        assert!(touched > 0, "no sessions on {day}");

        rebuild_session_summary_touched(&conn).expect("scoped rebuild");
        let scoped = summary_snapshot(&conn);
        rebuild_session_summary(&conn).expect("full rebuild");
        let full = summary_snapshot(&conn);
        assert_eq!(
            scoped.len(),
            full.len(),
            "scoped rebuild changed the session count"
        );
        assert_eq!(
            scoped, full,
            "scoped rebuild diverged from a full rebuild on real data ({touched} sessions touched on {day})"
        );
    }

    /// `ensure_session_summary` treats a mismatch in session count or max log_id
    /// as corruption and triggers a full rebuild on open. A scoped rebuild must
    /// therefore leave both invariants intact, or every launch would rebuild.
    #[test]
    fn scoped_rebuild_keeps_the_open_time_consistency_check_satisfied() {
        let conn = test_conn();
        seed_corpus(&conn);
        rebuild_session_summary(&conn).expect("full rebuild");
        reset_touched_sessions(&conn).expect("touched table");

        insert_row(&conn, Row { log_id: 99, session: "s5", ts: "2026-06-04T09:00:00", value: "nieuw", main_type: "Question", all_types: "Question", feedback: "", quality: 0.7, recog_type: "Faq", contexts: "[]" });
        mark_touched(&conn, &["s5"]);
        rebuild_session_summary_touched(&conn).expect("scoped rebuild");

        let sessions: i64 = conn.query_row("SELECT COUNT(DISTINCT session_uuid) FROM interactions WHERE session_uuid != ''", [], |r| r.get(0)).unwrap();
        let summaries: i64 = conn.query_row("SELECT COUNT(*) FROM session_summary", [], |r| r.get(0)).unwrap();
        let max_log: i64 = conn.query_row("SELECT MAX(log_id) FROM interactions", [], |r| r.get(0)).unwrap();
        let max_summary_log: i64 = conn.query_row("SELECT MAX(last_log_id) FROM session_summary", [], |r| r.get(0)).unwrap();
        assert_eq!(sessions, summaries);
        assert_eq!(max_log, max_summary_log);
    }

    /// Interning the contexts changes the file, not the answers.
    ///
    /// This is the test the migration rests on. It rewrites `interactions`
    /// rather than deriving a new table from it, so the failure mode is not a
    /// crash — it is every conversation quietly reporting no context, which
    /// looks like the data having changed. So every reader is snapshotted
    /// before the migration and compared against itself after.
    #[test]
    fn interning_the_contexts_does_not_change_what_any_reader_returns() {
        let conn = test_conn();
        seed_corpus(&conn);
        // A second turn repeating the first's context — the redundancy the
        // whole change exists to remove — plus the three empty spellings, which
        // must survive as "no context" rather than as a blob.
        insert_row(&conn, Row { log_id: 20, session: "s1", ts: "2026-06-01T09:03:00", value: "en verder", main_type: "Question", all_types: "Question", feedback: "", quality: 0.7, recog_type: "Faq", contexts: r#"[{"name":"park","value":"efteling"}]"# });
        insert_row(&conn, Row { log_id: 21, session: "s6", ts: "2026-06-01T09:04:00", value: "leeg", main_type: "Question", all_types: "Question", feedback: "", quality: 0.7, recog_type: "Faq", contexts: "null" });
        rebuild_session_summary(&conn).expect("summary");

        // What every reader says before the migration.
        let read_contexts = |conn: &Connection| -> Vec<String> {
            conn.prepare(&format!(
                "SELECT log_id || '=' || {CONTEXTS_EXPR} FROM interactions i ORDER BY log_id"
            ))
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
        };
        let read_snapshots = |conn: &Connection| -> Vec<String> {
            conn.prepare(
                "SELECT session_uuid || '=' || contexts_snapshot FROM session_summary \
                 ORDER BY session_uuid",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
        };
        let before = read_contexts(&conn);
        let snapshots_before = read_snapshots(&conn);
        assert!(
            before.iter().any(|r| r.contains("park")),
            "fixture must actually carry contexts: {before:?}"
        );
        assert!(
            snapshots_before.iter().any(|r| r.contains("park")),
            "fixture must produce a snapshot: {snapshots_before:?}"
        );

        // The reporter is captured, not ignored: a migration that reports
        // nothing leaves the open overlay silent for the whole of a ~19 s
        // rewrite, which is the problem the event exists to solve.
        let reported = std::cell::RefCell::new(Vec::new());
        let moved = intern_existing_contexts(&conn, &|phase| {
            if let MigrationPhase::Contexts(done) = phase {
                reported.borrow_mut().push(done);
            }
        })
        .expect("intern");
        assert!(moved > 0, "nothing was interned");
        let reported = reported.into_inner();
        assert_eq!(
            reported.last().copied(),
            Some(moved),
            "the last report must be the final count, got {reported:?}"
        );

        // Every context reads back byte for byte.
        assert_eq!(read_contexts(&conn), before);
        // And the column really was emptied of everything that costs anything
        // — otherwise this test would pass on a migration that wrote the
        // references and reclaimed nothing. The empty spellings are left where
        // they are on purpose: they are four bytes, rewriting them would be a
        // page write per row to save nothing, and `CONTEXTS_EXPR` reads them
        // correctly either way.
        let still_inline: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM interactions \
                 WHERE contexts IS NOT NULL AND contexts NOT IN ('', '[]', 'null')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(still_inline, 0, "a real context was left inline");

        // The summary is derived from the same column, so it has to be
        // recomputable to the identical snapshot afterwards.
        rebuild_session_summary(&conn).expect("resummary");
        assert_eq!(read_snapshots(&conn), snapshots_before);

        // The duplicate context is stored once, which is the entire point.
        let blobs: i64 = conn
            .query_row("SELECT COUNT(*) FROM context_blobs", [], |r| r.get(0))
            .unwrap();
        let referencing: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM interactions WHERE contexts_id IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            blobs < referencing,
            "{referencing} rows should share fewer than {blobs} blobs"
        );

        // Running it again is a no-op rather than a second copy of everything.
        assert_eq!(
            intern_existing_contexts(&conn, NO_MIGRATION_PROGRESS).expect("re-intern"),
            0
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM context_blobs", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            blobs
        );
    }

    /// An import stores the reference, not the blob — and two turns sharing a
    /// context share the row.
    #[test]
    fn importing_the_same_context_twice_stores_it_once() {
        let conn = test_conn();
        let ctx = r#"[{"name":"park","value":"efteling"}]"#;
        let mut cache = HashMap::new();
        let a = intern_contexts(&conn, &mut cache, ctx);
        let b = intern_contexts(&conn, &mut cache, ctx);
        assert_eq!(a, b);
        assert!(a.is_some());
        // A cold cache must find the existing row rather than insert a second.
        let mut cold = HashMap::new();
        assert_eq!(intern_contexts(&conn, &mut cold, ctx), a);
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM context_blobs", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        // The empty spellings take no row and no reference.
        for empty in ["", "[]", "null", "  "] {
            assert_eq!(intern_contexts(&conn, &mut cold, empty), None, "{empty:?}");
        }
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM context_blobs", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        // Two different contexts that happen to be stored are told apart by the
        // json, not merely by the hash.
        let other = r#"[{"name":"park","value":"efteling2"}]"#;
        assert_ne!(intern_contexts(&conn, &mut cold, other), a);
    }

    /// A purge takes the answer facts with it.
    ///
    /// `answer_index` is keyed by `log_id`, so a row left behind by a purge is
    /// not merely stale — it is a fact about an interaction that no longer
    /// exists, and it goes on being counted in every Insights chart. The same
    /// failure `entity_index` has a rule about; both are derived tables that
    /// only deletion can break.
    #[test]
    fn a_purge_removes_the_answer_facts_of_the_rows_it_strips() {
        let conn = test_conn();
        // `purge_old` compares ISO strings against a cutoff derived from the
        // wall clock, so the two rows straddle it by construction rather than
        // by arithmetic — otherwise this test would start failing on a date
        // instead of on a defect.
        conn.execute(
            "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, timestamp_start, \
             article_ids, dialog_paths, imported_at) \
             VALUES (1,'u','old','1971-01-01T09:00:00','[\"qa-1\"]','{\"DropOut\":\"9:1\"}',0), \
                    (2,'u','new','2999-01-01T09:00:00','[\"qa-2\"]','{\"EndedOrInProgress\":\"7:1\"}',0)",
            [],
        )
        .expect("insert");
        backfill_answer_index(&conn, false).expect("index");
        let indexed: i64 = conn
            .query_row("SELECT COUNT(*) FROM answer_index", [], |r| r.get(0))
            .unwrap();
        // Three facts per row: the Article, the Dialog walked through, and the
        // status it left on.
        assert_eq!(indexed, 6, "both rows should be indexed");

        purge_old(&conn, 30);

        // The recent row's facts survive; the purged row's are gone with it.
        let left: Vec<i64> = conn
            .prepare("SELECT DISTINCT log_id FROM answer_index ORDER BY 1")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(left, vec![2], "purged interaction left answer rows behind");
    }

    /// A purge strips a session's rows entirely; its summary must disappear
    /// rather than linger as a phantom session in search results.
    #[test]
    fn purge_drops_fully_removed_sessions_from_the_summary() {
        let conn = test_conn();
        seed_corpus(&conn);
        rebuild_session_summary(&conn).expect("full rebuild");
        reset_touched_sessions(&conn).expect("touched table");

        // Everything before 2026-06-02 goes: s1 and s2 vanish, s3 survives.
        mark_touched(&conn, &["s1", "s2"]);
        conn.execute("DELETE FROM interactions WHERE timestamp_start < '2026-06-02'", []).unwrap();
        rebuild_session_summary_touched(&conn).expect("scoped rebuild");

        let left: Vec<String> = conn
            .prepare("SELECT session_uuid FROM session_summary ORDER BY 1")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(left, vec!["s3".to_string()]);
        // And it still matches a full rebuild.
        let scoped = summary_snapshot(&conn);
        rebuild_session_summary(&conn).expect("full rebuild");
        assert_eq!(scoped, summary_snapshot(&conn));
    }

    /// The cutoff is a UTC midnight, so repeated launches in one day find
    /// nothing new to remove.
    #[test]
    fn the_retention_cutoff_is_a_day_boundary() {
        let now = analytics_api::parse_utc_iso("2026-10-14T19:35:55").unwrap() as u64;
        let cut = retention_cutoff_secs(now, 30);
        assert_eq!(cut as i64, analytics_api::parse_utc_iso("2026-09-14T00:00:00").unwrap());
        let later = analytics_api::parse_utc_iso("2026-10-14T23:59:59").unwrap() as u64;
        assert_eq!(retention_cutoff_secs(later, 30), cut, "same day, same cutoff");
        let next = analytics_api::parse_utc_iso("2026-10-15T00:00:00").unwrap() as u64;
        assert_eq!(retention_cutoff_secs(next, 30), cut + 86400);
    }

    /// The launch purge: old rows go, their sessions leave the summary, and
    /// the crash marker it sets for the duration is cleared again.
    #[test]
    fn the_launch_purge_removes_old_rows_and_keeps_the_summary_exact() {
        let conn = test_conn();
        // Straddle the wall-clock cutoff by construction, as above.
        conn.execute(
            "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, timestamp_start, imported_at) \
             VALUES (1,'u','old','1971-01-01T09:00:00',0), (2,'u','new','2999-01-01T09:00:00',0)",
            [],
        )
        .unwrap();
        rebuild_session_summary(&conn).expect("full rebuild");

        let res = purge_expired_into(&conn, 30).expect("purge");
        assert_eq!(res.purged, 1);
        let left: Vec<String> = conn
            .prepare("SELECT session_uuid FROM session_summary ORDER BY 1")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(left, vec!["new".to_string()]);
        let scoped = summary_snapshot(&conn);
        rebuild_session_summary(&conn).expect("full rebuild");
        assert_eq!(scoped, summary_snapshot(&conn));
        assert!(!meta_flag_set(&conn, META_PENDING_FINALIZE));
        // Nothing left to remove: a no-op, not an error.
        assert_eq!(purge_expired_into(&conn, 30).expect("purge again").purged, 0);
    }

    /// The launch purge runs on its own connection: reads on the shared one
    /// carry on while it holds the write lock, and writes wait for it.
    ///
    /// It used to hold the shared connection, so every search at launch
    /// queued behind it — 9 s for one day off a full 90-day database.
    #[test]
    fn the_purge_runs_beside_the_reads_and_writes_wait_for_it() {
        let dir = std::env::temp_dir().join(format!("cai-purge-beside-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.db").to_str().unwrap().to_string();
        let conn = open_db(&path).expect("open");
        conn.execute(
            "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, timestamp_start, imported_at) \
             VALUES (1,'u','old','1971-01-01T09:00:00',0), (2,'u','new','2999-01-01T09:00:00',0)",
            [],
        )
        .unwrap();
        rebuild_session_summary(&conn).expect("summary");
        let db: SharedDbState = Arc::new(Mutex::new(DbState {
            conn: Some(conn),
            path: Some(path.clone()),
            insight_scope: InsightScopeCache::default(),
        }));

        // A purge in flight: the gate up and the file's write lock held, as
        // `purge_beside` holds them between its BEGIN and COMMIT.
        PURGE_GATE.running.lock().unwrap().push(path.clone());
        let running = PurgeRunning(path.clone());
        let purger = Connection::open(&path).unwrap();
        purger.execute_batch("BEGIN IMMEDIATE; DELETE FROM interactions WHERE log_id = 1;").unwrap();

        // A read goes straight through, and sees the rows as they were.
        let seen: i64 = {
            let state = db.lock().unwrap();
            state.conn.as_ref().unwrap().query_row("SELECT COUNT(*) FROM interactions", [], |r| r.get(0)).unwrap()
        };
        assert_eq!(seen, 2, "a read during the purge sees the rows as they were");

        // A write waits — with the database lock released, so reads still go.
        let wrote = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer = {
            let (db, wrote) = (db.clone(), wrote.clone());
            std::thread::spawn(move || {
                let state = lock_for_write(&db).expect("lock");
                set_gap_fixed_rows(state.conn.as_ref().unwrap(), &[2], true, None).expect("write");
                wrote.store(true, std::sync::atomic::Ordering::SeqCst);
            })
        };
        std::thread::sleep(Duration::from_millis(150));
        assert!(!wrote.load(std::sync::atomic::Ordering::SeqCst), "the write went in during the purge");
        assert!(db.try_lock().is_ok(), "a waiting write must not hold the database lock");

        purger.execute_batch("COMMIT").unwrap();
        drop(running);
        writer.join().unwrap();
        assert!(wrote.load(std::sync::atomic::Ordering::SeqCst));
        let state = db.lock().unwrap();
        let c = state.conn.as_ref().unwrap();
        let left: i64 = c.query_row("SELECT COUNT(*) FROM interactions", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 1, "and once it commits, reads see the purge");
        drop(state);
        let _ = fs::remove_dir_all(&dir);
    }

    /// `purge_beside` end to end: the purge on its own connection leaves the
    /// shared one with exactly what `purge_expired_into` would, and takes the
    /// gate down however it ends.
    #[test]
    fn a_purge_beside_matches_a_purge_in_place() {
        let dir = std::env::temp_dir().join(format!("cai-purge-beside-e2e-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.db").to_str().unwrap().to_string();
        let conn = open_db(&path).expect("open");
        conn.execute(
            "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, timestamp_start, imported_at) \
             VALUES (1,'u','old','1971-01-01T09:00:00',0), (2,'u','new','2999-01-01T09:00:00',0)",
            [],
        )
        .unwrap();
        rebuild_session_summary(&conn).expect("summary");
        let db: SharedDbState = Arc::new(Mutex::new(DbState {
            conn: Some(conn),
            path: Some(path.clone()),
            insight_scope: InsightScopeCache::default(),
        }));
        let res = purge_beside(&db, 30).expect("purge");
        assert_eq!(res.purged, 1);
        assert!(!PURGE_GATE.is_running(&path), "the gate came down");
        let state = db.lock().unwrap();
        let c = state.conn.as_ref().unwrap();
        let left: Vec<String> = c
            .prepare("SELECT session_uuid FROM session_summary ORDER BY 1")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(left, vec!["new".to_string()]);
        let scoped = summary_snapshot(c);
        rebuild_session_summary(c).expect("full rebuild");
        assert_eq!(scoped, summary_snapshot(c));
        assert!(!meta_flag_set(c, META_PENDING_FINALIZE));
        drop(state);
        assert_eq!(purge_beside(&db, 30).expect("again").purged, 0);
        // A database that is gone still takes the gate down.
        let missing = dir.join("missing/x.db").to_str().unwrap().to_string();
        db.lock().unwrap().path = Some(missing.clone());
        assert!(purge_beside(&db, 30).is_err());
        assert!(!PURGE_GATE.is_running(&missing));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Dropping the orphan-context sweep from the import path is only safe if an
    /// import genuinely cannot orphan a context row. It can't: it only ever adds
    /// sessions. A purge can, and the scoped sweep must catch exactly those.
    #[test]
    fn only_deletions_orphan_contexts_and_the_scoped_sweep_catches_them() {
        let conn = test_conn();
        seed_corpus(&conn);
        let add_ctx = |session: &str| {
            conn.execute(
                "INSERT OR IGNORE INTO context_index(name, value, session_uuid) VALUES ('park','efteling',?1)",
                params![session],
            )
            .unwrap();
        };
        for s in ["s1", "s2", "s3"] {
            add_ctx(s);
        }
        reset_touched_sessions(&conn).expect("touched table");

        // An import: new session + new context. Nothing may be swept away.
        insert_row(&conn, Row { log_id: 8, session: "s9", ts: "2026-06-05T09:00:00", value: "x", main_type: "Question", all_types: "Question", feedback: "", quality: 0.5, recog_type: "Faq", contexts: "[]" });
        add_ctx("s9");
        mark_touched(&conn, &["s9"]);
        cleanup_orphan_contexts_touched(&conn);
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM context_index", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 4, "an import must never orphan a context row");

        // A purge: s1's rows go, so its context must go with them — and only its.
        mark_touched(&conn, &["s1"]);
        conn.execute("DELETE FROM interactions WHERE session_uuid = 's1'", []).unwrap();
        cleanup_orphan_contexts_touched(&conn);
        let left: Vec<String> = conn
            .prepare("SELECT session_uuid FROM context_index ORDER BY 1")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(left, vec!["s2".to_string(), "s3".to_string(), "s9".to_string()]);
    }

    fn insert_interaction(conn: &Connection, log_id: i64, ts: &str) {
        conn.execute(
            "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, \
             timestamp_start, imported_at) VALUES (?1, 'u', 's', ?2, 0)",
            params![log_id, ts],
        )
        .expect("insert");
    }

    /// Records a window as `record_imported_window` would, fetched long after
    /// every hour in it had settled.
    fn record_window(conn: &Connection, start: &str, end: &str) {
        record_window_at(conn, start, end, i64::MAX / 2);
    }

    fn record_window_at(conn: &Connection, start: &str, end: &str, now_secs: i64) {
        let (day, mask) = settled_window_mask(start, end, now_secs).expect("valid window");
        insert_window_mask(conn, &day, mask).expect("record window");
    }

    fn epoch(s: &str) -> i64 {
        analytics_api::parse_utc_iso(s).expect("timestamp")
    }

    fn hours_of(mask: i64) -> Vec<i64> {
        (0..24).filter(|h| mask & (1 << h) != 0).collect()
    }

    /// The bug behind green days that were only partly imported: a window
    /// running to 23:59:59 of today, fetched at 14:20, recorded all 24 hours.
    #[test]
    fn a_window_ending_now_does_not_cover_the_current_hour() {
        let now = epoch("2026-07-24T14:20:00");
        let (_, mask) =
            settled_window_mask("2026-07-24T00:00:00Z", "2026-07-24T23:59:59Z", now).unwrap();
        // 12:00 ends at 13:00, less than two hours before 14:20.
        assert_eq!(hours_of(mask), (0..12).collect::<Vec<_>>());
        // The same fetch long after the day ended takes all of it.
        let later = epoch("2026-07-26T00:00:00");
        let (_, mask) =
            settled_window_mask("2026-07-24T00:00:00Z", "2026-07-24T23:59:59Z", later).unwrap();
        assert_eq!(mask, ALL_HOURS_MASK);
    }

    /// An hour the window only touches is not an hour it fetched.
    #[test]
    fn a_window_covers_only_the_hours_wholly_inside_it() {
        let later = epoch("2026-08-01T00:00:00");
        let (_, mask) =
            settled_window_mask("2026-07-24T10:30:00Z", "2026-07-24T14:20:59Z", later).unwrap();
        assert_eq!(hours_of(mask), vec![11, 12, 13]);
        let (_, mask) =
            settled_window_mask("2026-07-24T14:00:00Z", "2026-07-24T14:20:59Z", later).unwrap();
        assert_eq!(mask, 0);
    }

    /// Once the API was asked about a day, a stray row in an hour it did not
    /// fetch whole must not make that hour — and the day — read as complete.
    #[test]
    fn rows_do_not_cover_hours_on_a_day_the_api_was_asked_about() {
        let conn = test_conn();
        for h in 0..24 {
            insert_interaction(&conn, 100 + h, &format!("2026-07-24T{h:02}:05:00"));
        }
        assert_eq!(coverage_of(&conn, "2026-07-24").unwrap().hours, ALL_HOURS_MASK);
        record_window_at(
            &conn,
            "2026-07-24T00:00:00Z",
            "2026-07-24T23:59:59Z",
            epoch("2026-07-24T14:20:00"),
        );
        let day = coverage_of(&conn, "2026-07-24").unwrap();
        assert_eq!(hours_of(day.hours), (0..12).collect::<Vec<_>>());
        assert_eq!(day.count, 24, "the row count is unaffected");
        // A day with no request record still reads from its rows: manual CSVs.
        insert_interaction(&conn, 1, "2026-07-25T03:00:00");
        assert_eq!(coverage_of(&conn, "2026-07-25").unwrap().hours, 1 << 3);
    }

    /// Databases recorded under the old rule: the hours that had not settled
    /// by the time the day's rows landed lose their bit, the rest keep it.
    #[test]
    fn the_repair_clears_hours_recorded_before_they_were_complete() {
        let conn = test_conn();
        let imported_at = epoch("2026-07-24T14:20:00");
        conn.execute(
            "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, \
             timestamp_start, imported_at) VALUES (1, 'u', 's', '2026-07-24T09:00:00', ?1)",
            params![imported_at],
        )
        .unwrap();
        // Old rule: the whole day, recorded at 14:20.
        insert_window_mask(&conn, "2026-07-24", ALL_HOURS_MASK).unwrap();
        // A day long settled, and a fetched day with no rows to date it by.
        conn.execute(
            "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, \
             timestamp_start, imported_at) VALUES (2, 'u', 's', '2026-07-20T09:00:00', ?1)",
            params![imported_at],
        )
        .unwrap();
        insert_window_mask(&conn, "2026-07-20", ALL_HOURS_MASK).unwrap();
        insert_window_mask(&conn, "2026-07-21", ALL_HOURS_MASK).unwrap();

        assert_eq!(repair_unsettled_coverage(&conn).unwrap(), 1);
        assert_eq!(
            hours_of(coverage_of(&conn, "2026-07-24").unwrap().hours),
            (0..12).collect::<Vec<_>>()
        );
        assert_eq!(coverage_of(&conn, "2026-07-20").unwrap().hours, ALL_HOURS_MASK);
        assert_eq!(coverage_of(&conn, "2026-07-21").unwrap().hours, ALL_HOURS_MASK);
        assert_eq!(repair_unsettled_coverage(&conn).unwrap(), 0, "idempotent");
    }

    /// A day fetched "up to now" at 14:20 and recorded whole, whose UTC day
    /// then got its 22:00–23:59 from the next local day's import. Dating the
    /// day by its newest row kept every hour; 14:20–22:00 was never fetched.
    #[test]
    fn the_repair_dates_each_hour_not_the_day() {
        let conn = test_conn();
        let early = epoch("2026-07-24T14:20:00");
        let next_day = epoch("2026-07-25T09:00:00");
        let mut id = 0;
        let mut row = |ts: &str, at: i64| {
            id += 1;
            conn.execute(
                "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, \
                 timestamp_start, imported_at) VALUES (?1, 'u', 's', ?2, ?3)",
                params![id, ts, at],
            )
            .unwrap();
        };
        // A quiet 02:00 between rows fetched the next day stays covered.
        row("2026-07-23T01:30:00", next_day);
        row("2026-07-23T03:30:00", next_day);
        for h in [0, 3, 9, 14] {
            row(&format!("2026-07-24T{h:02}:10:00"), early);
        }
        row("2026-07-24T22:30:00", next_day);
        insert_window_mask(&conn, "2026-07-23", ALL_HOURS_MASK).unwrap();
        insert_window_mask(&conn, "2026-07-24", ALL_HOURS_MASK).unwrap();

        repair_unsettled_coverage(&conn).unwrap();
        let mut want: Vec<i64> = (0..12).collect();
        want.extend([22, 23]);
        assert_eq!(hours_of(coverage_of(&conn, "2026-07-24").unwrap().hours), want);
        assert_eq!(coverage_of(&conn, "2026-07-23").unwrap().hours, ALL_HOURS_MASK);
    }

    fn coverage_of(conn: &Connection, day: &str) -> Option<DayCoverage> {
        hour_coverage(conn, None)
            .expect("coverage")
            .into_iter()
            .find(|d| d.date == day)
    }

    /// The bug this table exists for: an hour with genuinely zero interactions
    /// is indistinguishable from an hour that was never requested if coverage
    /// is inferred from row presence alone. Such a day could never reach 24/24,
    /// so it stayed marked "partly imported" and was re-downloaded forever.
    #[test]
    fn an_hour_the_api_answered_with_nothing_still_counts_as_covered() {
        let conn = test_conn();
        // Every hour but 02:00 has traffic — a plausibly quiet night hour.
        for h in 0..24 {
            if h == 2 {
                continue;
            }
            insert_interaction(&conn, 100 + h, &format!("2026-07-24T{h:02}:30:00"));
        }

        // Rows alone: 23 of 24 hours, forever short of complete.
        let before = coverage_of(&conn, "2026-07-24").expect("day present");
        assert_ne!(
            before.hours, ALL_HOURS_MASK,
            "row presence alone cannot know hour 02 was fetched and empty"
        );
        assert_eq!(before.hours & (1 << 2), 0);

        // Now record that the full day was actually requested.
        record_window(&conn, "2026-07-24T00:00:00Z", "2026-07-24T23:59:59Z");

        let after = coverage_of(&conn, "2026-07-24").expect("day present");
        assert_eq!(
            after.hours, ALL_HOURS_MASK,
            "a fetched window covers its hours even where the API had no rows"
        );
        assert_eq!(after.count, 23, "the row count must not be inflated");
    }

    /// A window that returned nothing at all still has to register, or the day
    /// would be invisible to the calendar and re-downloaded on every run.
    #[test]
    fn a_fetched_window_with_zero_rows_still_reports_coverage() {
        let conn = test_conn();
        record_window(&conn, "2026-07-24T00:00:00Z", "2026-07-24T23:59:59Z");
        let day = coverage_of(&conn, "2026-07-24").expect("day present despite no rows");
        assert_eq!(day.hours, ALL_HOURS_MASK);
        assert_eq!(day.count, 0);
    }

    /// Partial windows must stay partial — recording must never round up to a
    /// whole day, or the importer would skip hours it never asked for.
    #[test]
    fn a_partial_window_covers_only_the_hours_it_requested() {
        let conn = test_conn();
        record_window(&conn, "2026-07-24T00:00:00Z", "2026-07-24T11:59:59Z");
        let day = coverage_of(&conn, "2026-07-24").expect("day present");
        for h in 0..12 {
            assert_ne!(day.hours & (1 << h), 0, "hour {h} was requested");
        }
        for h in 12..24 {
            assert_eq!(day.hours & (1 << h), 0, "hour {h} was not requested");
        }
        // A second window unions in rather than replacing.
        record_window(&conn, "2026-07-24T12:00:00Z", "2026-07-24T23:59:59Z");
        assert_eq!(
            coverage_of(&conn, "2026-07-24").unwrap().hours,
            ALL_HOURS_MASK
        );
    }

    /// Windows are per UTC day by construction. A cross-day window would record
    /// against the wrong day, so it is rejected rather than silently truncated.
    #[test]
    fn window_parsing_is_strict_about_staying_inside_one_utc_day() {
        assert_eq!(
            window_day_hours("2026-07-24T00:00:00Z", "2026-07-24T23:59:59Z").unwrap(),
            ("2026-07-24".to_string(), 0, 23)
        );
        // Both timestamp shapes parse_ts accepts must work.
        assert_eq!(
            window_day_hours("2026-07-24T05:00:00.123Z", "2026-07-24T06:59:59Z").unwrap(),
            ("2026-07-24".to_string(), 5, 6)
        );
        assert!(window_day_hours("2026-07-24T22:00:00Z", "2026-07-25T01:00:00Z").is_err());
        assert!(window_day_hours("2026-07-24T10:00:00Z", "2026-07-24T09:00:00Z").is_err());
        assert!(window_day_hours("", "2026-07-24T09:00:00Z").is_err());
        assert!(window_day_hours("nonsense", "also nonsense").is_err());
    }

    /// The retention purge cuts mid-day, so the day it lands in must keep the
    /// hours at or after the cutoff and lose only the ones whose rows went.
    /// Pins the bit arithmetic in `purge_old` — `~` on a bound parameter is
    /// exactly the kind of thing that silently does nothing.
    #[test]
    fn purging_clears_coverage_only_for_the_hours_it_removed() {
        let conn = test_conn();
        for day in ["2026-07-22", "2026-07-23", "2026-07-24"] {
            record_window(
                &conn,
                &format!("{day}T00:00:00Z"),
                &format!("{day}T23:59:59Z"),
            );
        }
        // Cutoff: 2026-07-23T09:00:00 — everything before it is purged.
        let cutoff_day = "2026-07-23";
        let cutoff_hour: u32 = 9;
        conn.execute(
            "DELETE FROM imported_windows WHERE day < ?1",
            params![cutoff_day],
        )
        .unwrap();
        let below_cutoff: i64 = (1 << cutoff_hour) - 1;
        conn.execute(
            "UPDATE imported_windows SET hours = hours & ~?2 WHERE day = ?1",
            params![cutoff_day, below_cutoff],
        )
        .unwrap();

        assert!(
            coverage_of(&conn, "2026-07-22").is_none(),
            "a wholly purged day keeps no coverage"
        );
        let cut = coverage_of(&conn, cutoff_day).expect("the cutoff day survives");
        for h in 0..9 {
            assert_eq!(cut.hours & (1 << h), 0, "hour {h} was purged");
        }
        for h in 9..24 {
            assert_ne!(cut.hours & (1 << h), 0, "hour {h} is still covered");
        }
        assert_eq!(
            coverage_of(&conn, "2026-07-24").unwrap().hours,
            ALL_HOURS_MASK,
            "days after the cutoff are untouched"
        );
    }

    /// Deleting a day must forget it was fetched, or the importer would refuse
    /// to download data the user just deliberately removed.
    #[test]
    fn deleting_a_day_forgets_that_it_was_ever_fetched() {
        let conn = test_conn();
        insert_interaction(&conn, 1, "2026-07-24T10:00:00");
        record_window(&conn, "2026-07-24T00:00:00Z", "2026-07-24T23:59:59Z");
        assert_eq!(
            coverage_of(&conn, "2026-07-24").unwrap().hours,
            ALL_HOURS_MASK
        );

        // Mirrors delete_interactions_by_dates' two statements.
        conn.execute(
            "DELETE FROM interactions WHERE DATE(timestamp_start) = ?1",
            params!["2026-07-24"],
        )
        .unwrap();
        conn.execute(
            "DELETE FROM imported_windows WHERE day IN (?1)",
            params!["2026-07-24"],
        )
        .unwrap();

        assert!(
            coverage_of(&conn, "2026-07-24").is_none(),
            "a deleted day must not linger as covered"
        );
    }

    /// Stored data deletes days of the display timezone: a range of instants,
    /// not UTC dates. It must take exactly the rows inside, and forget only the
    /// hours it emptied — the rest of each UTC day stays fetched.
    #[test]
    fn deleting_a_local_day_takes_its_rows_and_only_its_hours() {
        let mut conn = test_conn();
        // Amsterdam 25 Jul (UTC+2) is 24T22:00:00Z → 25T21:59:59Z.
        insert_interaction(&conn, 1, "2026-07-24T21:59:59"); // the local day before
        insert_interaction(&conn, 2, "2026-07-24T22:00:00"); // in
        insert_interaction(&conn, 3, "2026-07-25T12:00:00"); // in
        insert_interaction(&conn, 4, "2026-07-25T22:00:00"); // the local day after
        record_window(&conn, "2026-07-24T00:00:00Z", "2026-07-24T23:59:59Z");
        record_window(&conn, "2026-07-25T00:00:00Z", "2026-07-25T23:59:59Z");

        let deleted = delete_between_rows(
            &mut conn,
            &[TimeRange { from_utc: "2026-07-24T22:00:00".into(), to_utc: "2026-07-25T21:59:59".into() }],
        )
        .expect("delete");
        assert_eq!(deleted, 2);
        let left: Vec<i64> = conn
            .prepare("SELECT log_id FROM interactions ORDER BY log_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        assert_eq!(left, vec![1, 4]);
        // 24 Jul keeps 00–21 (hour 21 still holds row 1), 25 Jul keeps 22–23.
        // Row presence still counts on its own, so check the request record.
        let requested = |day: &str| -> i64 {
            conn.query_row("SELECT hours FROM imported_windows WHERE day = ?1", params![day], |r| r.get(0))
                .unwrap_or(0)
        };
        assert_eq!(requested("2026-07-24"), (1 << 22) - 1);
        assert_eq!(requested("2026-07-25"), (1 << 22) | (1 << 23));
        assert!(delete_between_rows(
            &mut conn,
            &[TimeRange { from_utc: "yesterday".into(), to_utc: "today".into() }],
        )
        .is_err());
    }

    /// A partial hour at either end is not forgotten: it still holds rows.
    #[test]
    fn only_whole_hours_inside_a_range_are_forgotten() {
        let conn = test_conn();
        let got = hours_wholly_inside(&conn, "2026-07-24T22:30:00", "2026-07-25T01:59:59").unwrap();
        assert_eq!(
            got,
            vec![("2026-07-24".to_string(), 1 << 23), ("2026-07-25".to_string(), 0b11)]
        );
        assert!(hours_wholly_inside(&conn, "2026-07-24T22:10:00", "2026-07-24T22:50:00").unwrap().is_empty());
    }

    #[test]
    fn hour_stats_split_a_day_by_hour() {
        let conn = test_conn();
        insert_interaction(&conn, 1, "2026-07-24T21:10:00");
        insert_interaction(&conn, 2, "2026-07-24T21:50:00");
        insert_interaction(&conn, 3, "2026-07-24T22:00:00");
        assert_eq!(
            hour_stats(&conn).unwrap(),
            vec![
                HourStats { date: "2026-07-24".into(), hour: 21, count: 2 },
                HourStats { date: "2026-07-24".into(), hour: 22, count: 1 },
            ]
        );
    }

    /// Hour coverage is what tells a partially imported day apart from a
    /// complete one, so the importer doesn't skip the rest of a day just
    /// because a local-time range already pulled in its tail.
    #[test]
    fn hour_coverage_marks_a_partial_day_as_incomplete() {
        let conn = test_conn();
        let insert = |log_id: i64, ts: &str| {
            conn.execute(
                "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, \
                 timestamp_start, imported_at) VALUES (?1, 'u', 's', ?2, 0)",
                params![log_id, ts],
            )
            .expect("insert");
        };
        // Day A: only the 22:00 and 23:00 hours — the tail a UTC+2 local day leaves.
        insert(1, "2026-06-01T22:15:00");
        insert(2, "2026-06-01T23:45:00");
        // Day B: every hour present.
        for h in 0..24 {
            insert(100 + h, &format!("2026-06-02T{h:02}:30:00"));
        }

        let mut stmt = conn
            .prepare(
                "SELECT substr(timestamp_start, 1, 10), \
                        CAST(substr(timestamp_start, 12, 2) AS INTEGER) \
                 FROM interactions WHERE length(timestamp_start) >= 13",
            )
            .unwrap();
        let mut masks: HashMap<String, i64> = HashMap::new();
        for r in stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .unwrap()
            .flatten()
        {
            *masks.entry(r.0).or_insert(0) |= 1 << r.1;
        }

        const ALL_HOURS: i64 = (1 << 24) - 1;
        let partial = masks["2026-06-01"];
        let full = masks["2026-06-02"];
        assert_ne!(partial, ALL_HOURS, "tail-only day must not look complete");
        assert_eq!(partial, (1 << 22) | (1 << 23));
        assert_eq!(full, ALL_HOURS, "every-hour day must look complete");
        // The 00:00–23:59 chunk over the partial day is not covered.
        assert!((0..24).any(|h| partial & (1 << h) == 0));
    }

    #[test]
    fn parse_ts_normalizes_portal_and_api_timestamps_identically() {
        // The portal CSV and the Analytics API describe the same instant in
        // different formats; both must land in the DB byte-identical, because
        // DATE(timestamp_start) and range comparisons compare these as text.
        let expected = "2026-03-25T09:30:22";
        assert_eq!(parse_ts("03/25/2026 09:30:22"), expected);
        assert_eq!(parse_ts("2026-03-25T09:30:22.605Z"), expected);
        assert_eq!(parse_ts("2026-03-25T09:30:22Z"), expected);
        assert_eq!(parse_ts("2026-03-25T09:30:22"), expected);
        assert_eq!(parse_ts("2026-03-25 09:30:22"), expected);
        assert_eq!(parse_ts("  2026-03-25T09:30:22.605Z  "), expected);
    }

    /// Regression guard for the manual import path against a real portal
    /// export. The interaction-log CSVs are gitignored, so this is a no-op
    /// when one isn't present next to the repo.
    #[test]
    fn real_portal_csv_still_parses_with_the_default_delimiter() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let Some(csv_path) = std::fs::read_dir(&dir).ok().and_then(|entries| {
            entries
                .flatten()
                .map(|e| e.path())
                .find(|p| {
                    p.to_string_lossy().contains("InteractionLog")
                        && p.extension().map(|e| e == "csv").unwrap_or(false)
                })
        }) else {
            return;
        };

        let file = fs::File::open(&csv_path).expect("open export");
        let mut rdr = csv::ReaderBuilder::new()
            .delimiter(b'|') // the default `import_interactions_csv` uses
            .quoting(true)
            .double_quote(true)
            .flexible(true)
            .from_reader(std::io::BufReader::new(file));

        let headers = rdr.headers().expect("headers").clone();
        // The API client validates the same header shape before importing.
        let header_line = headers.iter().collect::<Vec<_>>().join("|");
        assert_eq!(
            analytics_api::validate_csv_header(&format!("{header_line}\n")).unwrap(),
            '|'
        );

        let col = |name: &str| headers.iter().position(|h| h.eq_ignore_ascii_case(name));
        let c_log_id = col("LogId").expect("LogId column");
        let c_ts = col("TimestampStart").expect("TimestampStart column");

        let mut rows = 0;
        for record in rdr.records().take(500) {
            let record = record.expect("row parses");
            rows += 1;
            record
                .get(c_log_id)
                .unwrap()
                .parse::<i64>()
                .expect("LogId is numeric — a wrong delimiter would break this");
            let ts = parse_ts(record.get(c_ts).unwrap());
            assert_eq!(ts.len(), 19, "unexpected timestamp {ts:?}");
            assert_eq!(&ts[4..5], "-");
            assert_eq!(&ts[10..11], "T");
        }
        assert!(rows > 0, "export contained no rows");
    }

    #[test]
    fn parse_ts_passes_through_unrecognized_input() {
        assert_eq!(parse_ts(""), "");
        assert_eq!(parse_ts("not a timestamp at all"), "not a timestamp at all");
        // Right length, wrong separators — left untouched rather than truncated.
        assert_eq!(parse_ts("2026-03-25X09:30:22"), "2026-03-25X09:30:22");
    }

    /// The zero-allocation rewrite indexes fixed byte offsets, so anything that
    /// isn't exactly the expected shape has to fall through rather than slice
    /// into the middle of a character.
    #[test]
    fn parse_ts_handles_odd_shapes_without_panicking() {
        let cases = [
            // Too short to be either format.
            ("2026-03-25", "2026-03-25"),
            ("03/25/2026", "03/25/2026"),
            // Under 19 bytes is left alone whatever it looks like — the length
            // guard predates this rewrite and callers depend on it.
            ("3/5/2026 09:30:22", "3/5/2026 09:30:22"),
            // Portal shape, not zero-padded, long enough to be parsed — the old
            // split-based path accepted this and the output must not change.
            ("3/5/2026 09:30:22.1234", "2026-3-5T09:30:22.1234"),
            // Sub-second and zone text after the seconds field is preserved on
            // the portal path, exactly as the old splitn(2, ' ') did.
            ("03/25/2026 09:30:22.605", "2026-03-25T09:30:22.605"),
            // ISO with a space separator normalizes to 'T' and truncates to
            // seconds.
            ("2026-03-25 09:30:22.605Z", "2026-03-25T09:30:22"),
            // Four date components is not the portal format.
            ("03/25/20/26 09:30:22", "03/25/20/26 09:30:22"),
            // Non-digits where digits belong.
            ("ab/cd/efgh 09:30:22", "efgh-ab-cdT09:30:22"),
            // Multi-byte input long enough to reach the byte indexing.
            ("日本語のタイムスタンプです", "日本語のタイムスタンプです"),
            ("émoji 🎢 in a long enough string", "émoji 🎢 in a long enough string"),
        ];
        for (input, want) in cases {
            assert_eq!(parse_ts(input), want, "parse_ts({input:?})");
        }
    }

    /// The buffered form must be indistinguishable from the allocating one,
    /// including that it clears whatever the buffer held before.
    #[test]
    fn parse_ts_into_reuses_a_buffer_without_leaking_the_previous_value() {
        let mut buf = String::from("stale contents that must not survive");
        parse_ts_into("03/25/2026 09:30:22", &mut buf);
        assert_eq!(buf, "2026-03-25T09:30:22");
        parse_ts_into("", &mut buf);
        assert_eq!(buf, "");
        parse_ts_into("2026-03-25T09:30:22.605Z", &mut buf);
        assert_eq!(buf, parse_ts("2026-03-25T09:30:22.605Z"));
    }

    #[test]
    fn session_summary_rebuild_materializes_search_flags() {
        let conn = test_conn();
        conn.execute(
            "INSERT INTO interactions (
                log_id, interaction_uuid, session_uuid, timestamp_start, timestamp_end,
                culture, main_interaction_type, all_interaction_types, interaction_value,
                output_text, article_ids, dialog_paths, feedback_info, recognition_type,
                recognition_quality, contexts, imported_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
            params![
                1i64,
                "iu-1",
                "session-a",
                "2026-01-01T10:00:00",
                "2026-01-01T10:00:01",
                "nl-NL",
                "Question",
                "",
                "waar is de Python?",
                "",
                "",
                "",
                "",
                "",
                0.0f64,
                "",
                1i64
            ],
        )
        .expect("insert user");
        conn.execute(
            "INSERT INTO interactions (
                log_id, interaction_uuid, session_uuid, timestamp_start, timestamp_end,
                culture, main_interaction_type, all_interaction_types, interaction_value,
                output_text, article_ids, dialog_paths, feedback_info, recognition_type,
                recognition_quality, contexts, imported_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
            params![
                2i64,
                "iu-2",
                "session-a",
                "2026-01-01T10:00:02",
                "2026-01-01T10:00:03",
                "nl-NL",
                "GenerativeAI",
                "Dialog,GenerativeAI",
                "",
                "antwoord",
                "",
                "",
                "{\"score\": -1}",
                "Faq",
                42.0f64,
                "[{\"name\":\"channel\",\"value\":\"app\"}]",
                1i64
            ],
        )
        .expect("insert bot");

        rebuild_session_summary(&conn).expect("summary rebuild");

        let row: (i64, i64, i64, String, String, i64) = conn
            .query_row(
                "SELECT has_real_user_input, has_gen_ai, has_neg_feedback, first_user_message, contexts_snapshot, interaction_count FROM session_summary WHERE session_uuid = 'session-a'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .expect("summary row");
        assert_eq!(row.0, 1);
        assert_eq!(row.1, 1);
        assert_eq!(row.2, 1);
        assert_eq!(row.3, "waar is de Python?");
        assert!(row.4.contains("channel"));
        assert_eq!(row.5, 2);
    }

    #[test]
    fn ensure_session_summary_repairs_stale_cache() {
        let conn = test_conn();
        conn.execute(
            "INSERT INTO interactions (
                log_id, interaction_uuid, session_uuid, timestamp_start,
                interaction_value, output_text, imported_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                1i64,
                "iu-1",
                "session-b",
                "2026-01-01T11:00:00",
                "hoi",
                "",
                1i64
            ],
        )
        .expect("insert");

        ensure_session_summary(&conn, false).expect("ensure summary");

        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM session_summary", [], |r| r.get(0))
            .expect("summary count");
        assert_eq!(count, 1);
    }

    /// The open no longer counts both tables; comparing their ends must still
    /// catch every drift that can reach the ends, and the flag the rest.
    #[test]
    fn the_cheap_open_checks_still_catch_drift() {
        let conn = test_conn();
        let fts_count = |c: &Connection| -> i64 {
            c.query_row("SELECT COUNT(*) FROM interactions_fts", [], |r| r.get(0)).unwrap()
        };
        for id in 1..=3 {
            insert_interaction(&conn, id, &format!("2026-01-0{id}T10:00:00"));
        }
        // Rows with no search entries at all are indexed.
        assert!(repair_fts_index(&conn, false), "an empty index is caught");
        // Rows appended without their search entries: the top end differs.
        conn.execute("DELETE FROM interactions_fts WHERE rowid = 3", []).unwrap();
        assert!(repair_fts_index(&conn, false), "a missing newest entry is caught");
        assert_eq!(fts_count(&conn), 3);
        assert!(!repair_fts_index(&conn, false), "and once repaired, left alone");

        // A hole in the middle is invisible to the ends; only the full count sees it.
        conn.execute("DELETE FROM interactions_fts WHERE rowid = 2", []).unwrap();
        assert!(!repair_fts_index(&conn, false));
        assert!(repair_fts_index(&conn, true));

        // A summary that missed the newest row is caught without the counts.
        rebuild_session_summary(&conn).unwrap();
        conn.execute(
            "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, timestamp_start, imported_at) \
             VALUES (9, 'u9', 's-new', '2026-01-09T10:00:00', 1)",
            [],
        )
        .unwrap();
        ensure_session_summary(&conn, false).unwrap();
        let newest: i64 = conn
            .query_row("SELECT last_log_id FROM session_summary WHERE session_uuid = 's-new'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(newest, 9);
    }

    #[test]
    fn feedback_targets_use_origin_and_previous_bot_fallback() {
        let rows = vec![
            serde_json::json!({
                "logId": 1,
                "interactionUuid": "user-1",
                "interactionType": "Question",
                "userText": "What time does the park close?",
                "botOutput": "",
                "feedbackInfoRaw": "",
            }),
            serde_json::json!({
                "logId": 2,
                "interactionUuid": "bot-1",
                "interactionType": "Answer",
                "userText": "",
                "botOutput": "The park closes at 18:00.",
                "articleIds": ["qa-1"],
                "dialogPaths": null,
                "articles": { "qa": [{ "articleId": 1, "categories": [{ "name": "noise" }] }] },
                "recognitionDetails": {
                    "entityMatches": [
                        { "entityId": 7, "displayName": "OPENINGSTIJD", "name": "OPENINGSTIJD_1", "match": "time" }
                    ],
                    "missingWords": "noise"
                },
                "feedbackInfoRaw": "",
            }),
            serde_json::json!({
                "logId": 3,
                "interactionUuid": "feedback-1",
                "interactionType": "Feedback",
                "userText": "",
                "botOutput": "",
                "feedbackInfo": { "score": -1, "originatingInteractionId": "bot-1" },
                "feedbackInfoRaw": "{\"score\":-1,\"originatingInteractionId\":\"bot-1\"}",
            }),
            serde_json::json!({
                "logId": 4,
                "interactionUuid": "feedback-2",
                "interactionType": "Feedback",
                "userText": "",
                "botOutput": "",
                "feedbackInfo": { "score": 1 },
                "feedbackInfoRaw": "{\"score\":1}",
            }),
        ];

        let targets = build_feedback_targets(&rows);

        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0]["targetLogId"], 2);
        assert_eq!(targets[0]["targetResolution"], "originatingInteractionId");
        assert_eq!(
            targets[0]["targetUserQuestion"],
            "What time does the park close?"
        );
        assert_eq!(
            targets[0]["targetTriggeredContent"]["articles"][0]["id"],
            "1"
        );
        assert_eq!(
            targets[0]["targetEntityMatches"][0]["display_name"],
            "OPENINGSTIJD"
        );
        assert_eq!(targets[1]["targetLogId"], 2);
        assert_eq!(targets[1]["targetResolution"], "previousBotOutputFallback");
    }

    #[test]
    fn export_name_is_the_search_term() {
        assert_eq!(
            suggested_ai_export_name("openingstijden"),
            "openingstijden.jsonl"
        );
        assert_eq!(
            suggested_ai_export_name("Waar is de ingang?"),
            "waar-is-de-ingang.jsonl"
        );
        // No search term → the static default.
        assert_eq!(
            suggested_ai_export_name(""),
            "conversation-analysis-export.jsonl"
        );
        // A term of nothing but punctuation slugs to empty, so it falls back too.
        assert_eq!(
            suggested_ai_export_name("\"???\""),
            "conversation-analysis-export.jsonl"
        );
    }

    /// The whole point of the format work: assert the bytes that actually land on
    /// disk, not just the helpers that build them.
    #[test]
    fn exported_jsonl_puts_constants_in_a_header_and_never_repeats_them() {
        let conn = test_conn();
        let insert = |log_id: i64, session: &str, ts: &str, value: &str, output: &str,
                      main_type: &str, feedback: &str| {
            conn.execute(
                "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, \
                 timestamp_start, timestamp_end, culture, interaction_value, output_text, \
                 main_interaction_type, all_interaction_types, feedback_info, \
                 recognition_quality, recognition_type, contexts, imported_at) \
                 VALUES (?1,?2,?3,?4,?4,'nl',?5,?6,?7,?7,?8,88.0,'Entity Recognition','',0)",
                params![
                    log_id,
                    format!("uuid-{log_id}"),
                    session,
                    ts,
                    value,
                    output,
                    main_type,
                    feedback
                ],
            )
            .expect("insert interaction");
        };
        insert(1, "s-a", "2026-03-25T09:30:22", "Openingstijden?", "Open van 10:00.", "QA", "");
        insert(
            2,
            "s-a",
            "2026-03-25T09:31:00",
            "",
            "",
            "Feedback",
            r#"{"score":-1,"comment":"onduidelijk","originatingInteractionId":"uuid-1"}"#,
        );
        insert(3, "s-b", "2026-03-26T11:00:00", "Waar is de ingang", "Bij de hoofdpoort.", "QA", "");

        let sessions = vec![
            serde_json::json!({
                "sessionUuid": "s-b", "firstTs": "2026-03-26T11:00:00",
                "lastTs": "2026-03-26T11:00:00", "interactionCount": 1,
                "culture": "nl", "firstUserMessage": "Waar is de ingang",
            }),
            serde_json::json!({
                "sessionUuid": "s-a", "firstTs": "2026-03-25T09:30:22",
                "lastTs": "2026-03-25T09:31:00", "interactionCount": 2,
                "culture": "nl", "firstUserMessage": "Openingstijden?",
            }),
        ];
        let search_context = serde_json::json!({ "query": "ingang", "lowRecogThreshold": 60 });

        let mut buf: Vec<u8> = Vec::new();
        let counts =
            write_ai_export(&conn, &sessions, &search_context, None, AiExportTags::default(), &mut buf)
                .expect("write export");
        assert_eq!(counts.interaction_count, 3);
        assert_eq!(counts.feedback_count, 1);

        let text = String::from_utf8(buf).expect("utf8");
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).expect("each line is valid JSON"))
            .collect();
        assert_eq!(lines.len(), 3, "one header plus one line per session");

        assert_eq!(lines[0]["record_type"], "export_header");
        assert_eq!(lines[0]["session_count"], 2);
        assert_eq!(lines[0]["search_context"]["query"], "ingang");

        for (i, line) in lines[1..].iter().enumerate() {
            assert_eq!(line["record_type"], "session");
            assert_eq!(line["session_index"], i, "index must be contiguous from 0");
            // The whole reason the header exists.
            for constant in ["schema_version", "exported_at", "search_context", "legend"] {
                assert!(
                    line.get(constant).is_none(),
                    "session line {i} still repeats {constant}"
                );
            }
            for key in ["first_ts", "last_ts"] {
                assert!(
                    line["session"][key].as_str().is_some_and(|t| t.ends_with('Z')),
                    "session {i} {key} is not marked UTC"
                );
            }
            for turn in line["chat_trace"].as_array().expect("chat_trace") {
                assert_ne!(
                    turn["is_feedback_target"], false,
                    "false is never written, only omitted"
                );
                assert!(turn["turn_kind"].is_string() || turn.get("turn_kind").is_none());
                assert!(turn.get("role").is_none(), "role was renamed to turn_kind");
            }
        }

        // Session s-a: the negative feedback is joined to the answer it rated.
        let s_a = &lines[2];
        assert_eq!(s_a["session"]["session_uuid"], "s-a");
        assert_eq!(s_a["session"]["first_ts"], "2026-03-25T09:30:22Z");
        let target = &s_a["feedback_targets"][0];
        assert_eq!(target["feedback"]["score"], -1);
        assert_eq!(target["feedback"]["comment"], "onduidelijk");
        assert_eq!(target["target"]["answer_text"], "Open van 10:00.");
        // How certain the feedback→answer join is, recorded alongside the feedback.
        assert_eq!(
            target["feedback"]["target_resolution"],
            "originatingInteractionId"
        );
        assert_eq!(s_a["chat_trace"][0]["is_feedback_target"], true);
        assert_eq!(s_a["chat_trace"][0]["turn_kind"], "user_and_bot");
    }

    /// Contexts and metadata are opt-in, the header says which were exported,
    /// and a context is written only where it changes — CM.com repeats the
    /// whole set on every turn, which is a lot of tokens saying nothing new.
    #[test]
    fn tags_are_exported_only_when_asked_and_contexts_only_where_they_change() {
        let conn = test_conn();
        let insert = |log_id: i64, ctx: &str, meta: &str| {
            conn.execute(
                "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, \
                 timestamp_start, timestamp_end, culture, interaction_value, output_text, \
                 main_interaction_type, all_interaction_types, feedback_info, \
                 recognition_quality, recognition_type, contexts, output_metadata, imported_at) \
                 VALUES (?1,?2,'s-a',?3,?3,'nl','Vraag','Antwoord.','QA','QA','',88.0,'Entity Recognition',?4,?5,0)",
                params![log_id, format!("uuid-{log_id}"), format!("2026-03-25T09:3{log_id}:00"), ctx, meta],
            )
            .expect("insert interaction");
        };
        let web = r#"[{"name":"channel","value":"web"},{"name":"empty","value":""}]"#;
        let app = r#"[{"name":"channel","value":"app"}]"#;
        insert(1, web, r#"[{"key":"topic","value":"Parkeren"},{"key":"CURRENT_DATETIME","value":"x"}]"#);
        insert(2, web, "");
        insert(3, "", "");
        insert(4, app, r#"[{"key":"route","value":"{\"label\":\"P1\"}"}]"#);

        let sessions = vec![serde_json::json!({
            "sessionUuid": "s-a", "firstTs": "2026-03-25T09:31:00",
            "lastTs": "2026-03-25T09:34:00", "interactionCount": 4, "culture": "nl",
        })];
        let ctx = serde_json::json!({ "query": "parkeren" });
        let run = |tags: AiExportTags| -> (serde_json::Value, Vec<serde_json::Value>) {
            let mut buf: Vec<u8> = Vec::new();
            write_ai_export(&conn, &sessions, &ctx, None, tags, &mut buf).expect("export");
            let text = String::from_utf8(buf).unwrap();
            let mut lines = text.lines().map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap());
            let head = lines.next().unwrap();
            let trace = lines.next().unwrap()["chat_trace"].as_array().cloned().unwrap();
            (head, trace)
        };

        let (head, trace) = run(AiExportTags::default());
        assert_eq!(head["tags_included"], serde_json::json!({ "contexts": false, "metadata": false }));
        assert!(head["legend"].get("contexts").is_none());
        assert!(trace.iter().all(|t| t.get("contexts").is_none() && t.get("metadata").is_none()));

        let (head, trace) = run(AiExportTags { contexts: true, metadata: true });
        assert_eq!(head["tags_included"], serde_json::json!({ "contexts": true, "metadata": true }));
        assert!(head["legend"]["contexts"].is_string());
        assert!(head["legend"]["metadata"].is_string());
        // First turn: the whole set, empty values dropped.
        assert_eq!(trace[0]["contexts"], serde_json::json!({ "channel": "web" }));
        // Unchanged, and absent: neither is written.
        assert!(trace[1].get("contexts").is_none());
        assert!(trace[2].get("contexts").is_none());
        // Changed: written again, whole.
        assert_eq!(trace[3]["contexts"], serde_json::json!({ "channel": "app" }));
        // Metadata per answer, clocks left out, nested values flattened.
        assert_eq!(trace[0]["metadata"], serde_json::json!({ "topic": "Parkeren" }));
        assert!(trace[1].get("metadata").is_none());
        assert_eq!(trace[3]["metadata"], serde_json::json!({ "route.label": "P1" }));
    }

    /// "Matched turns only" has to actually narrow the file, and has to leave
    /// the conversation list alone: the same conversations, each carrying
    /// fewer turns. A scope that dropped conversations would be a different
    /// search wearing an export option's label.
    #[test]
    fn a_narrowed_export_keeps_every_conversation_and_drops_the_unmatched_turns() {
        let conn = test_conn();
        let insert = |log_id: i64, session: &str, ts: &str, value: &str| {
            conn.execute(
                "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, \
                 timestamp_start, timestamp_end, culture, interaction_value, output_text, \
                 main_interaction_type, all_interaction_types, feedback_info, \
                 recognition_quality, recognition_type, contexts, imported_at) \
                 VALUES (?1,?2,?3,?4,?4,'nl',?5,'Antwoord.','QA','QA','',88.0,'Entity Recognition','',0)",
                params![log_id, format!("uuid-{log_id}"), session, ts, value],
            )
            .expect("insert interaction");
        };
        insert(1, "s-a", "2026-03-25T09:30:00", "Openingstijden?");
        insert(2, "s-a", "2026-03-25T09:31:00", "En het parkeren?");
        insert(3, "s-a", "2026-03-25T09:32:00", "Dank u");

        // Stand in for the match relation the search would have produced.
        conn.execute_batch(AI_EXPORT_MATCH_TABLE).expect("temp table");
        conn.execute("INSERT INTO ai_export_matches (log_id) VALUES (2)", [])
            .expect("seed match");

        let sessions = vec![serde_json::json!({
            "sessionUuid": "s-a", "firstTs": "2026-03-25T09:30:00",
            "lastTs": "2026-03-25T09:32:00", "interactionCount": 3,
            "culture": "nl", "firstUserMessage": "Openingstijden?",
        })];
        let ctx = serde_json::json!({ "query": "parkeren" });

        let whole = {
            let mut buf: Vec<u8> = Vec::new();
            write_ai_export(&conn, &sessions, &ctx, None, AiExportTags::default(), &mut buf).expect("whole");
            String::from_utf8(buf).expect("utf8")
        };
        let narrowed = {
            let mut buf: Vec<u8> = Vec::new();
            write_ai_export(&conn, &sessions, &ctx, Some("ai_export_matches"), AiExportTags::default(), &mut buf)
                .expect("narrowed");
            String::from_utf8(buf).expect("utf8")
        };

        let trace = |text: &str| -> Vec<serde_json::Value> {
            let line: serde_json::Value =
                serde_json::from_str(text.lines().nth(1).expect("a session line")).unwrap();
            line["chat_trace"].as_array().cloned().unwrap_or_default()
        };
        assert_eq!(trace(&whole).len(), 3);
        assert_eq!(trace(&narrowed).len(), 1, "the scope did not narrow the turns");
        assert_eq!(trace(&narrowed)[0]["user_text"], "En het parkeren?");

        // Same conversation either way — the option changes what is in a
        // conversation, never which conversations there are.
        assert_eq!(whole.lines().count(), narrowed.lines().count());
        // And the file says which of the two it is.
        let head = |t: &str| -> serde_json::Value {
            serde_json::from_str(t.lines().next().unwrap()).unwrap()
        };
        assert_eq!(head(&whole)["interaction_scope"], "whole_conversations");
        assert_eq!(head(&narrowed)["interaction_scope"], "matched_turns");
    }

    #[test]
    fn header_carries_the_constant_fields_and_documents_the_rest() {
        let search_context = serde_json::json!({ "query": "openingstijden", "lowRecogThreshold": 60 });
        let header = ai_export_header("2026-07-25T10:00:00Z", &search_context, 42, false, AiExportTags::default());

        assert_eq!(header["record_type"], "export_header");
        assert_eq!(header["schema_version"], 7);
        // The count is what lets a reader detect a truncated file.
        assert_eq!(header["session_count"], 42);
        assert_eq!(header["search_context"]["query"], "openingstijden");
        // Every field a reader would otherwise have to guess at is explained once.
        for key in [
            "format",
            "completeness",
            "timestamps",
            "turn_kind",
            "recognition_quality",
            "triggered_content",
            "feedback_targets",
            "is_feedback_target",
            "interaction_scope",
            // The query is a small language now; a file that does not say so
            // reads as if `AND` were a word someone searched for.
            "query",
            "conventions",
        ] {
            assert!(
                header["legend"][key].as_str().is_some_and(|s| !s.is_empty()),
                "legend is missing {key}"
            );
        }
        // The same search produces two very different files, and a model
        // reading one has no way to tell which without being told.
        assert_eq!(header["interaction_scope"], "whole_conversations");
        assert_eq!(
            ai_export_header("2026-07-25T10:00:00Z", &search_context, 42, true, AiExportTags::default())
                ["interaction_scope"],
            "matched_turns"
        );
        // The header survives pruning intact.
        assert_eq!(
            prune_empty_json(header.clone()).as_ref(),
            Some(&header),
            "header must not be pruned"
        );
    }

    #[test]
    fn turn_kind_never_pretends_a_combined_row_is_a_chat_role() {
        assert_eq!(
            turn_kind_for_interaction("QA", "Openingstijden?", "Wij zijn open van 10:00."),
            "user_and_bot"
        );
        assert_eq!(turn_kind_for_interaction("QA", "Openingstijden?", ""), "user_only");
        assert_eq!(turn_kind_for_interaction("QA", "", "Welkom!"), "bot_only");
        assert_eq!(turn_kind_for_interaction("Feedback", "", ""), "feedback");
        assert_eq!(turn_kind_for_interaction("QA", "", ""), "system");
    }

    #[test]
    fn exported_timestamps_are_explicitly_utc() {
        assert_eq!(utc_iso("2026-03-25T09:30:22"), "2026-03-25T09:30:22Z");
        // Already-marked values are not double-suffixed.
        assert_eq!(utc_iso("2026-03-25T09:30:22Z"), "2026-03-25T09:30:22Z");
        assert!(utc_iso("").is_null());
        // now_iso already marks itself, so exported_at needs no fixing up.
        assert!(now_iso().ends_with('Z'));
    }

    #[test]
    fn html_stripping_keeps_single_underscores() {
        // `__` is a real separator artifact in CAI answers...
        assert_eq!(strip_html_text("shops__please"), "shops please");
        // ...but a lone underscore is part of the text and must survive.
        assert_eq!(strip_html_text("Use ENTITY_NAME here"), "Use ENTITY_NAME here");
    }

    #[test]
    fn filename_slug_is_safe_and_bounded() {
        assert_eq!(filename_slug("Opening hours?", 60), "opening-hours");
        assert_eq!(filename_slug("a/b\\c:*?\"<>|", 60), "a-b-c");
        assert_eq!(filename_slug("   ", 60), "");
        // Truncation never splits a multi-byte char.
        let long = filename_slug(&"é".repeat(50), 10);
        assert!(long.len() <= 11 && long.chars().all(|c| c == 'é'));
    }

    #[test]
    fn compact_turn_keeps_fix_signals_and_drops_noisy_raw_fields() {
        let row = serde_json::json!({
            "logId": 2,
            "turnKind": "user_and_bot",
            "interactionType": "QA",
            "userText": "Where can I buy a souvenir?",
            "botOutput": "Go to <a href=\"https://example.com\">shops</a>__please.",
            "recognitionType": "Entity Recognition",
            "recognitionQuality": 88.0,
            "articleIds": ["qa-42", "dn-12-34"],
            "dialogPaths": { "DropOut": "12:34" },
            "articles": {
                "qa": [{ "articleId": 42, "categories": [{ "name": "noise" }] }],
                "dialog": [{
                    "dialogId": 12,
                    "dialogName": "Retail",
                    "nodeId": 34,
                    "nodeName": "Souvenirs",
                    "dialogStatus": "End",
                    "nodeType": "Output",
                    "categories": [{ "name": "noise" }]
                }]
            },
            "recognitionDetails": {
                "entityMatches": [
                    { "entityId": 5, "displayName": "SOUVENIR", "name": "SOUVENIR_1", "match": "souvenir" }
                ],
                "missingWords": "noise"
            },
            "contexts": [{ "name": "noise", "value": "noise" }],
            "pages": { "originatingPage": "https://example.com" },
            "faqsFound": { "noise": true }
        });

        let compact = compact_turn(&row, true);

        assert_eq!(compact["answer_text"], "Go to shops please.");
        assert_eq!(compact["turn_kind"], "user_and_bot");
        assert_eq!(compact["is_feedback_target"], true);
        // ...and omitted entirely on the turns that did not get feedback.
        assert!(compact_turn(&row, false).get("is_feedback_target").is_none());
        assert_eq!(compact["triggered_content"]["articles"][0]["id"], "42");
        let dialogs = compact["triggered_content"]["dialogs"]
            .as_array()
            .expect("dialogs array");
        assert!(dialogs
            .iter()
            .any(|d| d.get("dialog_name").and_then(|v| v.as_str()) == Some("Retail")));
        assert_eq!(compact["entity_matches"][0]["matched_text"], "souvenir");
        assert!(compact.get("contexts").is_none());
        assert!(compact.get("pages").is_none());
        assert!(compact.get("faqsFound").is_none());
        assert!(compact.get("articles").is_none());
        assert!(compact.get("recognitionDetails").is_none());
    }
}


/// Performance harnesses. All `#[ignore]`d — they take seconds and measure
/// rather than assert, except where a correctness check rides along.
///
///   cargo test --release perf:: -- --nocapture --ignored
#[cfg(test)]
mod perf {
    use super::*;

    /// A database with the shape Insights actually reads.
    ///
    /// `seed_feedback_db` is not enough here: it carries one context pair, no
    /// metadata at all and a constant `article_ids`, so every aggregate this
    /// harness exists to time would collapse into a single bucket and the
    /// `json_each` scans — which are the cost — would have nothing to walk.
    fn seed_insights_db(rows: i64) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("cai-ins-bench-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        let header = "LogId|InteractionUuid|SessionUuid|TimestampStart|TimestampEnd|Culture|\
                      MainInteractionType|AllInteractionTypes|InteractionValue|OutputText|\
                      ArticleIds|DialogPaths|RecognitionType|RecognitionQuality|\
                      RecognitionDetails|Contexts|FeedbackInfo|OutputMetadata";
        let ctx_names = [
            "channel", "escalationGroup", "lang", "device", "loggedIn", "campaign",
            "park", "season", "abVariant", "entryPoint", "browser", "os",
            "referrer", "memberTier", "cartState", "flowStep", "locale", "region",
            "partner", "appVersion", "hasTicket", "hotelStay", "annualPass", "consent",
            "surface", "experiment", "queue", "agentPool", "topicHint", "retry",
        ];
        let meta_names = [
            "entryType", "nochat", "transaction", "attractionIdentifier", "restaurantName",
            "abortTransactionAction.topicName", "escalationGroup", "answerVariant", "cardType",
            "ctaTarget", "formId", "handoffTeam", "intentGroup", "knowledgeSet", "layout",
            "mediaKind", "nextStep", "offerId", "priority", "promptKind", "quickReplySet",
            "sourceSystem", "surveyId", "templateId", "tone", "trackingTag", "urgency",
            "validationRule", "widgetId", "wheelchair",
        ];
        let mut s = String::with_capacity((rows as usize) * 700 + header.len());
        s.push_str(header);
        for id in 0..rows {
            let sess = id / 9;
            // ~90 days, so `by_day` has a real spread and the date range filter
            // has something to cut.
            let day_index = sess % 90;
            let (month, day) = if day_index < 31 {
                (1, day_index + 1)
            } else if day_index < 59 {
                (2, day_index - 30)
            } else {
                (3, day_index - 58)
            };
            let hour = 6 + (id * 7 % 16);
            let feedback = if id % 40 == 39 {
                let score = if id % 80 == 39 { -1 } else { 1 };
                format!("{{\"score\": {score}, \"originatingInteractionId\": \"u{}\"}}", id - 1)
            } else {
                String::new()
            };
            let (kind, all_kinds, recog_type, quality) = if !feedback.is_empty() {
                ("Feedback", "Feedback", "", 0)
            } else if id % 17 == 0 {
                ("GenerativeAI", "QA,GenerativeAI", "GenerativeAI", 0)
            } else if id % 13 == 0 {
                ("Question", "Question", "Faq", 35)
            } else if id % 11 == 0 {
                ("Question", "Question", "Faq", 0)
            } else {
                ("Question", "Question", "Faq", 88)
            };
            // Both an Article and a Dialog node on most rows: the two charts
            // over `article_ids` read the same column with different prefixes.
            let article_ids = format!(
                "[\"qa-{}\",\"dn-{}-{}\"]",
                id % 400,
                id % 60,
                id % 12
            );
            let status = if id % 7 == 0 { "DropOut" } else { "EndedOrInProgress" };
            let dialog_paths =
                format!("{{\"{status}\":\"{}:1/{}/{}\"}}", id % 60, id % 12, id % 5);
            let contexts = (0..4)
                .map(|k| {
                    let n = ctx_names[((id * 3 + k * 7) % ctx_names.len() as i64) as usize];
                    format!("{{\"name\":\"{n}\",\"value\":\"v{}\"}}", (id + k) % 8)
                })
                .collect::<Vec<_>>()
                .join(",");
            let metadata = (0..4)
                .map(|k| {
                    let n = meta_names[((id * 5 + k * 3) % meta_names.len() as i64) as usize];
                    format!("{{\"key\":\"{n}\",\"value\":\"m{}\"}}", (id + k) % 8)
                })
                .collect::<Vec<_>>()
                .join(",");
            s.push('\n');
            s.push_str(&format!(
                "{id}|u{id}|s{sess}|{month:02}/{day:02}/2026 {hour:02}:30:22|\
                 {month:02}/{day:02}/2026 {hour:02}:30:25|nl|\
                 {kind}|{all_kinds}|wat zijn de openingstijden van het park {id}|\
                 Het park is open van 10 tot 18 uur {id}|\
                 {article_ids}|{dialog_paths}|{recog_type}|{quality}|\
                 {{\"entityMatches\":[{{\"entityId\":{},\"displayName\":\"ENT_{}\",\
                 \"name\":\"ENT_{}_1\",\"match\":\"openingstijden\"}}]}}|\
                 [{contexts}]|{feedback}|[{metadata}]",
                id % 200,
                id % 200,
                id % 200,
            ));
        }
        let csv = dir.join("seed.csv");
        fs::write(&csv, s).expect("write csv");
        let db_path = dir.join("ins.db");
        let mut conn = open_db(db_path.to_str().unwrap()).expect("open");
        import_csv_into(&mut conn, csv.to_str().unwrap(), b'|', false)
            .expect("import");
        drop(conn);
        (dir, db_path)
    }

    /// What a Segments read costs as the number of breakdowns grows.
    ///
    ///   cargo test --release perf::segments_cost -- --nocapture --ignored
    ///
    /// The reason the breakdown limit is a number at all: the rollup is one
    /// pass over the scope, but every breakdown after it is two more queries.
    /// This says what that actually costs, so the ceiling is set from a
    /// measurement rather than from a guess about readability.
    #[test]
    #[ignore]
    fn segments_cost() {
        let (dir, db_path) = match std::env::var("CAI_TEST_DB") {
            Ok(path) => (None, PathBuf::from(path)),
            Err(_) => {
                let rows: i64 = std::env::var("CAI_BENCH_ROWS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(120_000);
                println!("seeding {rows} interactions…");
                let (dir, db) = seed_insights_db(rows);
                (Some(dir), db)
            }
        };
        let conn = open_db(db_path.to_str().unwrap()).expect("open");
        let total: i64 = conn
            .query_row("SELECT COUNT(*) FROM interactions", [], |r| r.get(0))
            .unwrap_or(0);
        let sessions: i64 = conn
            .query_row("SELECT COUNT(*) FROM session_summary", [], |r| r.get(0))
            .unwrap_or(0);
        println!("database: {total} interactions, {sessions} sessions\n");

        let args = GetSessionsArgs::default();
        let mut cache = InsightScopeCache::default();
        resolve_insight_scope(&conn, &args, InsightUnit::Conversations, &mut cache)
            .expect("scope");

        // Every key the picker would offer, which is what "select all" means.
        let keys: Vec<InsightSegmentBreakdown> =
            std::iter::once(InsightSegmentBreakdown { kind: "culture".into(), name: String::new() })
                .chain(
                    insight_segment_keys(&conn, "context_index")
                        .expect("context keys")
                        .into_iter()
                        .map(|k| InsightSegmentBreakdown { kind: "context".into(), name: k.name }),
                )
                .chain(
                    insight_segment_keys(&conn, "metadata_index")
                        .expect("metadata keys")
                        .into_iter()
                        .map(|k| InsightSegmentBreakdown { kind: "metadata".into(), name: k.name }),
                )
                .collect();
        println!("{} breakdowns available\n", keys.len());

        // The rollup, once, cold — every read after it reuses the same table.
        let mut rollup = u128::MAX;
        for _ in 0..3 {
            let t = Instant::now();
            build_insight_segment_stats(&conn, &GetSessionsArgs::default()).expect("rollup");
            rollup = rollup.min(t.elapsed().as_micros());
        }
        println!("rollup (one pass over the scope): {:.0}ms", rollup as f64 / 1000.0);

        for n in [1usize, 8, 20, 40] {
            if n > keys.len() {
                continue;
            }
            let want = &keys[..n];
            // Both halves, because they invalidate on different things: the key
            // lists describe the result set and the groups describe the
            // breakdowns, so ticking one more key should pay only the second.
            let mut with = u128::MAX;
            let mut without = u128::MAX;
            let mut rows = 0usize;
            for _ in 0..3 {
                let t = Instant::now();
                let out = conversation_segments(&conn, &GetSessionsArgs::default(), want, true, true).expect("segments");
                with = with.min(t.elapsed().as_micros());
                rows = out.groups.iter().map(|g| g.rows.len()).sum();
                let t = Instant::now();
                conversation_segments(&conn, &GetSessionsArgs::default(), want, true, false).expect("segments");
                without = without.min(t.elapsed().as_micros());
            }
            println!(
                "{n:>3} breakdowns: {:>7.1}ms first read, {:>7.1}ms re-read                   ({rows} rows, {:.1}ms per breakdown)",
                with as f64 / 1000.0,
                without as f64 / 1000.0,
                without as f64 / 1000.0 / n as f64,
            );
        }
        drop(conn);
        if let Some(dir) = dir {
            if std::env::var("CAI_BENCH_KEEP").is_err() {
                let _ = fs::remove_dir_all(&dir);
            }
        }
    }

    /// Not an assertion — a measurement harness. Run with:
    ///   cargo test --release perf::insights_cost -- --nocapture --ignored
    ///
    /// Prints per-phase timings for both readings over a realistically sized
    /// database, so an optimisation here is aimed at whatever is actually
    /// dominant rather than at whichever query looks worst in the source.
    /// `CAI_BENCH_ROWS` overrides the size; `CAI_TEST_DB` measures a real one
    /// instead of the seeded shape.
    #[test]
    #[ignore]
    fn insights_cost() {
        let (dir, db_path) = match std::env::var("CAI_TEST_DB") {
            Ok(path) => (None, PathBuf::from(path)),
            Err(_) => {
                let rows: i64 = std::env::var("CAI_BENCH_ROWS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(120_000);
                println!("seeding {rows} interactions…");
                let t = Instant::now();
                let (dir, db) = seed_insights_db(rows);
                println!("  seeded in {:?}", t.elapsed());
                (Some(dir), db)
            }
        };
        let conn = open_db(db_path.to_str().unwrap()).expect("open");
        let total: i64 = conn
            .query_row("SELECT COUNT(*) FROM interactions", [], |r| r.get(0))
            .unwrap_or(0);
        let sessions: i64 = conn
            .query_row("SELECT COUNT(*) FROM session_summary", [], |r| r.get(0))
            .unwrap_or(0);
        println!("database: {total} interactions, {sessions} sessions");
        println!("path: {}\n", db_path.display());

        let cases: Vec<(&str, GetSessionsArgs)> = vec![
            ("no filter", GetSessionsArgs::default()),
            (
                "common term",
                GetSessionsArgs {
                    query: Some("openingstijden".into()),
                    ..Default::default()
                },
            ),
            (
                "zero-recognition pill",
                GetSessionsArgs { filter: Some("zero_recog".into()), ..Default::default() },
            ),
        ];

        for (label, args) in &cases {
            for unit in [InsightUnit::Conversations, InsightUnit::Interactions] {
                // Best of three: run-to-run noise on a laptop is larger than
                // most of the individual phases.
                let mut best = u128::MAX;
                let mut best_phases = String::new();
                let mut count = 0i64;
                for _ in 0..3 {
                    let t = Instant::now();
                    let (d, phases) =
                        conversation_insights_timed(
                            &conn,
                            args,
                            unit,
                            InsightSections::default(),
                            &mut InsightScopeCache::default(),
                        )
                        .expect("insights");
                    let us = t.elapsed().as_micros();
                    if us < best {
                        best = us;
                        best_phases = phases.summary();
                        count = d.session_count;
                    }
                }
                // The tag sections are a second read the renderer fires after
                // the dashboard paints, so they are timed apart — the first
                // number is when something appears, the second when the last
                // two charts fill in.
                let mut tags_best = u128::MAX;
                for _ in 0..3 {
                    let t = Instant::now();
                    resolve_insight_scope(&conn, args, unit, &mut InsightScopeCache::default())
                        .expect("scope");
                    insight_tag_groups(&conn, "context_index", None).expect("contexts");
                    insight_tag_groups(&conn, "metadata_index", None).expect("metadata");
                    tags_best = tags_best.min(t.elapsed().as_micros());
                }
                // What the chooser actually asks for, and what it costs to
                // come back for more. `warm` is a second read against the
                // result set the first one left resolved — the number that
                // says whether "add a section" re-runs the search.
                let one = InsightSections { volume: true, quality: false, content: false };
                let mut cache = InsightScopeCache::default();
                let mut cold = u128::MAX;
                let mut warm = u128::MAX;
                for i in 0..4 {
                    let t = Instant::now();
                    conversation_insights_timed(&conn, args, unit, one, &mut cache)
                        .expect("one section");
                    let us = t.elapsed().as_micros();
                    if i == 0 {
                        cold = us;
                    } else {
                        warm = warm.min(us);
                    }
                }
                println!(
                    "{label:<22} {:<14} {:>7.0}ms all, {:>7.0}ms tags, \
                     {:>7.0}ms one section, {:>7.0}ms again (reused)  ({count} conversations)",
                    unit.as_str(),
                    best as f64 / 1000.0,
                    tags_best as f64 / 1000.0,
                    cold as f64 / 1000.0,
                    warm as f64 / 1000.0
                );
                println!("    {best_phases}");
            }
        }
        drop(conn);
        // `CAI_BENCH_KEEP` leaves the seeded database behind, so a candidate
        // query can be shaped against it directly before being written back
        // into the source.
        if let (Some(dir), Err(_)) = (dir, std::env::var("CAI_BENCH_KEEP")) {
            let _ = fs::remove_dir_all(&dir);
        }
    }

    /// Not an assertion — a measurement harness. Run with:
    ///   cargo test --release perf::import_cost -- --nocapture --ignored
    ///
    /// Seeds a database of realistic size first, because the per-file tail
    /// (FTS 'optimize', PRAGMA optimize, purge scans) costs the size of the
    /// *database*, not the size of the import — which is exactly why paying it
    /// once per downloaded window is the problem.
    #[test]
    #[ignore]
    fn import_cost() {
        const BASELINE_ROWS: i64 = 120_000;
        const WINDOWS: usize = 90;
        const ROWS_PER_WINDOW: i64 = 1_500;

        let dir = std::env::temp_dir().join("cai-bench");
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);

        let header = "LogId|InteractionUuid|SessionUuid|TimestampStart|TimestampEnd|Culture|\
                      MainInteractionType|AllInteractionTypes|InteractionValue|OutputText|\
                      ArticleIds|DialogPaths|RecognitionType|RecognitionQuality|\
                      RecognitionDetails|Contexts|FeedbackInfo";
        let row = |id: i64| -> String {
            let sess = id / 9;
            let day = 1 + (id % 28);
            format!(
                "{id}|u{id}|s{sess}|03/{day:02}/2026 09:30:22|03/{day:02}/2026 09:30:25|nl|\
                 Question|Question|wat zijn de openingstijden van het park {id}|\
                 Het park is open van 10 tot 18 uur, zie de website voor uitzonderingen {id}|\
                 12{id}|dn-4/node-9|Faq|88|{{\"intent\":\"hours\",\"score\":0.88}}|\
                 [{{\"name\":\"lang\",\"value\":\"nl\"}},{{\"name\":\"park\",\"value\":\"efteling\"}}]|"
            )
            .replace("\n", "")
        };
        let write_csv = |path: &PathBuf, from: i64, count: i64| {
            let mut s = String::with_capacity((count as usize) * 260 + header.len());
            s.push_str(header);
            for id in from..from + count {
                s.push('\n');
                s.push_str(&row(id));
            }
            fs::write(path, s).expect("write csv");
        };

        let baseline = dir.join("baseline.csv");
        write_csv(&baseline, 0, BASELINE_ROWS);
        let windows: Vec<PathBuf> = (0..WINDOWS)
            .map(|w| {
                let p = dir.join(format!("w{w}.csv"));
                write_csv(&p, BASELINE_ROWS + (w as i64) * ROWS_PER_WINDOW, ROWS_PER_WINDOW);
                p
            })
            .collect();

        println!(
            "baseline {BASELINE_ROWS} rows, then {WINDOWS} windows x {ROWS_PER_WINDOW} rows\n"
        );

        for tail_per_file in [true, false] {
            let db_path = dir.join(if tail_per_file { "old.db" } else { "new.db" });
            let _ = fs::remove_file(&db_path);
            let mut conn = open_db(db_path.to_str().unwrap()).expect("open");
            import_csv_into(&mut conn, baseline.to_str().unwrap(), b'|', true)
                .expect("baseline import");

            let t0 = Instant::now();
            let mut rows_ms = 0u64;
            let mut tail_ms = 0u64;
            if !tail_per_file {
                reset_touched_sessions(&conn).expect("begin run");
                let _ = conn.query_row("PRAGMA wal_autocheckpoint = 20000", [], |_| Ok(()));
            }
            for p in &windows {
                let r = import_csv_into(
                    &mut conn, p.to_str().unwrap(), b'|', tail_per_file,
                )
                .expect("import");
                assert_eq!(r.inserted, ROWS_PER_WINDOW, "window should insert every row");
                rows_ms += r.timings.rows_ms;
                tail_ms += r.timings.total_ms - r.timings.rows_ms;
            }
            if !tail_per_file {
                let f = finalize_import_run_into(&mut conn).expect("finalize");
                tail_ms += f.timings.total_ms;
            }
            println!(
                "{:>22}: total {:>6}ms   rows {:>6}ms   tail {:>6}ms",
                if tail_per_file { "tail per file" } else { "tail once per run" },
                t0.elapsed().as_millis(), rows_ms, tail_ms
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// Not an assertion — a measurement harness for every conversations filter
    /// pill, alone and combined with a search. Run:
    ///   cargo test --release perf::conv_filter_cost -- --nocapture --ignored
    ///
    /// Feedback is a rare row in a large table, which is exactly the shape that
    /// goes quadratic if the planner drives the wrong table first.
    #[test]
    #[ignore]
    fn conv_filter_cost() {
        let (dir, db_path) = seed_feedback_db(120_000);
        let conn = open_db(db_path.to_str().unwrap()).expect("open");
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM interactions", [], |r| r.get(0))
            .unwrap_or(0);
        let fb: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM interactions WHERE COALESCE(feedback_info,'') != ''",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let sessions: i64 = conn
            .query_row("SELECT COUNT(*) FROM session_summary", [], |r| r.get(0))
            .unwrap_or(0);
        let neg: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM session_summary WHERE has_neg_feedback = 1",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        println!("{rows} interactions / {sessions} sessions, {fb} with feedback, {neg} negative\n");

        let entities: i64 = conn
            .query_row("SELECT COUNT(*) FROM entity_index", [], |r| r.get(0))
            .unwrap_or(0);
        println!("{entities} indexed entities\n");

        // The default conversation scope is user text *and* entities, so the
        // entity path is not an exotic case — it is what a plain search does.
        let q = Some("openingstijden");
        let cases: Vec<(&str, &str, Option<&str>, bool)> = vec![
            ("all, no query", "all", None, false),
            ("all + text", "all", q, false),
            ("neg_feedback", "neg_feedback", None, false),
            ("neg_feedback + text", "neg_feedback", q, false),
            ("neg_feedback + entities", "neg_feedback", q, true),
            ("pos_feedback + text", "pos_feedback", q, false),
            ("genai", "genai", None, false),
            ("genai + text", "genai", q, false),
            ("genai + entities", "genai", q, true),
            ("low_recog", "low_recog", None, false),
            ("low_recog + text", "low_recog", q, false),
            ("low_recog + entities", "low_recog", q, true),
            ("zero_recog", "zero_recog", None, false),
            ("zero_recog + text", "zero_recog", q, false),
            ("zero_recog + entities", "zero_recog", q, true),
            // Two conjuncts, which is where the CTE chain earns its keep: each
            // is read twice — once for its rows, once to intersect on — and an
            // inlined leaf would re-run its FTS match per row of the other.
            ("two terms, AND", "all", Some("openingstijden AND parkeren"), false),
            ("two terms, OR", "all", Some("openingstijden OR parkeren"), false),
            ("term AND NOT term", "all", Some("openingstijden AND NOT parkeren"), false),
            ("grouped, 3 leaves", "all", Some("openingstijden AND (parkeren OR tarief)"), false),
            ("AND + genai pill", "genai", Some("openingstijden AND parkeren"), false),
        ];
        // Every filter combined with a search — the shape the feedback pill
        // hung in — printed in full, so a bad join order is visible and not
        // merely inferred from a duration.
        let plans_wanted = [
            "neg_feedback + text",
            "genai + text",
            "low_recog + text",
            "zero_recog + text",
            // The recognition pills are the only other filter with a CTE of
            // their own, and it is used on the *no query* path — so that is
            // where their plan is worth reading.
            "low_recog",
            "zero_recog",
            // The new shapes, for the same reason: a conjunct that is not
            // MATERIALIZED is the n × m trap `feedback_origins` fell into.
            "two terms, AND",
            "term AND NOT term",
            "grouped, 3 leaves",
            "AND + genai pill",
        ];
        for (label, filter_kind, query, entities_on) in cases {
            let args = GetSessionsArgs {
                filter: Some(filter_kind.to_string()),
                query: query.map(|q| q.to_string()),
                query_entities: Some(entities_on),
                ..Default::default()
            };
            let filter = label;
            let mut fq = build_session_filter_query(&conn, &args).expect("build");
            fq.param_values.push(Box::new(50i64));
            fq.param_values.push(Box::new(0i64));
            let p_limit = format!("?{}", fq.param_values.len() - 1);
            let p_offset = format!("?{}", fq.param_values.len());
            let sql = sessions_page_sql(&fq, &p_limit, &p_offset);
            let params: Vec<&dyn ToSql> = fq.param_values.iter().map(|b| b.as_ref()).collect();
            {
                let mut plan = conn
                    .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                    .expect("prepare plan");
                let steps: Vec<String> = plan
                    .query_map(params.as_slice(), |r| r.get::<_, String>(3))
                    .expect("plan")
                    .filter_map(|r| r.ok())
                    .collect();
                println!("── {filter} ──");
                for step in steps {
                    println!("   {step}");
                }
                use std::io::Write as _;
                let _ = std::io::stdout().flush();
            }
            let started = Instant::now();
            let mut stmt = conn.prepare(&sql).expect("prepare");
            let mut rows = stmt.query(params.as_slice()).expect("run");
            let mut hits = 0i64;
            let mut page = 0i64;
            while let Some(r) = rows.next().expect("row") {
                hits = r.get::<_, i64>(10).unwrap_or(0);
                page += 1;
            }
            println!(
                "{filter:<22} {:>7} ms   {hits:>6} sessions   {page:>3} on the page",
                started.elapsed().as_millis()
            );
            drop(rows);
            drop(stmt);
            if plans_wanted.contains(&filter) {
                let mut plan = conn
                    .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                    .expect("prepare plan");
                let steps: Vec<String> = plan
                    .query_map(params.as_slice(), |r| r.get::<_, String>(3))
                    .expect("plan")
                    .filter_map(|r| r.ok())
                    .collect();
                for step in steps {
                    println!("      {step}");
                }
                println!();
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// A database where feedback is rare, references the answer it was about,
    /// and is spread across sessions — the real shape.
    fn seed_feedback_db(rows: i64) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("cai-fb-bench-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        let header = "LogId|InteractionUuid|SessionUuid|TimestampStart|TimestampEnd|Culture|\
                      MainInteractionType|AllInteractionTypes|InteractionValue|OutputText|\
                      ArticleIds|DialogPaths|RecognitionType|RecognitionQuality|\
                      RecognitionDetails|Contexts|FeedbackInfo";
        let mut s = String::with_capacity((rows as usize) * 300 + header.len());
        s.push_str(header);
        for id in 0..rows {
            let sess = id / 9;
            let day = 1 + (id % 28);
            // Roughly one turn in forty gets a thumb, pointing at the answer
            // immediately before it — which is what the origin join resolves.
            let feedback = if id % 40 == 39 {
                let score = if id % 80 == 39 { -1 } else { 1 };
                format!("{{\"score\": {score}, \"originatingInteractionId\": \"u{}\"}}", id - 1)
            } else {
                String::new()
            };
            // Every filter pill needs rows it actually matches, or its timing is
            // just measuring how fast an empty result set comes back.
            let (kind, all_kinds, recog_type, quality) = if !feedback.is_empty() {
                ("Feedback", "Feedback", "", 0)
            } else if id % 17 == 0 {
                ("GenerativeAI", "QA,GenerativeAI", "GenerativeAI", 0)
            } else if id % 13 == 0 {
                ("Question", "Question", "Faq", 35) // below the default 60
            } else if id % 11 == 0 {
                ("Question", "Question", "Faq", 0) // zero recognition
            } else {
                ("Question", "Question", "Faq", 88)
            };
            s.push('\n');
            s.push_str(&format!(
                "{id}|u{id}|s{sess}|03/{day:02}/2026 09:30:22|03/{day:02}/2026 09:30:25|nl|\
                 {kind}|{all_kinds}|wat zijn de openingstijden van het park {id}|\
                 Het park is open van 10 tot 18 uur {id}|\
                 12{id}|dn-4/node-9|{recog_type}|{quality}|\
                 {{\"entityMatches\":[{{\"entityId\":5,\"displayName\":\"OPENINGSTIJDEN\",\
                 \"name\":\"OPENINGSTIJDEN_1\",\"match\":\"openingstijden\"}}]}}|\
                 [{{\"name\":\"lang\",\"value\":\"nl\"}}]|{feedback}"
            ));
        }
        let csv = dir.join("seed.csv");
        fs::write(&csv, s).expect("write csv");
        let db_path = dir.join("fb.db");
        let mut conn = open_db(db_path.to_str().unwrap()).expect("open");
        import_csv_into(&mut conn, csv.to_str().unwrap(), b'|', false)
            .expect("import");
        drop(conn);
        (dir, db_path)
    }

    // ── FTS shape: contentless vs the old content-storing table ──

    const STANDALONE: &str = "CREATE VIRTUAL TABLE interactions_fts USING fts5(\
        interaction_value, output_text, article_ids, dialog_paths, \
        tokenize = 'unicode61 remove_diacritics 1');";
    const CONTENTLESS: &str = "CREATE VIRTUAL TABLE interactions_fts USING fts5(\
        interaction_value, output_text, article_ids, dialog_paths, \
        content = '', contentless_delete = 1, \
        tokenize = 'unicode61 remove_diacritics 1');";

    const WORDS: [&str; 24] = [
        "openingstijden", "parkeren", "kaartjes", "hotel", "efteling", "attractie",
        "wachttijd", "korting", "restaurant", "plattegrond", "openingsdatum", "jaarkaart",
        "annuleren", "betalen", "adres", "route", "kinderen", "baby", "rolstoel",
        "honden", "weer", "regen", "storing", "onderhoud",
    ];

    /// Deterministic word picker — no rand dependency, and reproducible runs.
    fn sentence(seed: &mut u64, n: usize) -> String {
        let mut s = String::with_capacity(n * 10);
        for i in 0..n {
            *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            if i > 0 {
                s.push(' ');
            }
            s.push_str(WORDS[(*seed >> 33) as usize % WORDS.len()]);
        }
        s
    }

    /// The load-bearing shape of the real conversation search: MATCH on the FTS
    /// table, joined back to interactions on rowid, collapsed per session.
    const SEARCH_SQL: &str = "SELECT session_uuid, MIN(log_id) FROM (\
         SELECT i.session_uuid AS session_uuid, i.log_id AS log_id \
         FROM interactions_fts JOIN interactions i ON i.log_id = interactions_fts.rowid \
         WHERE interactions_fts MATCH ?1) GROUP BY session_uuid";

    fn time_searches(conn: &Connection, label: &str) {
        let queries = [
            ("common term", "openingstijden"),
            ("rare-ish term", "rolstoel"),
            ("AND of two", "hotel AND korting"),
            ("phrase", "\"parkeren kaartjes\""),
            ("prefix", "openings*"),
            ("column filter", "{output_text article_ids dialog_paths} : storing"),
        ];
        for (name, q) in queries {
            // Warm the cache, then take the best of 5 — run-to-run noise on a
            // laptop is larger than the effect being measured.
            let mut best = u128::MAX;
            let mut hits = 0i64;
            for _ in 0..5 {
                let t = Instant::now();
                let mut stmt = conn.prepare(SEARCH_SQL).expect("prepare");
                let n = stmt
                    .query_map(params![q], |r| r.get::<_, String>(0))
                    .expect("query")
                    .count() as i64;
                best = best.min(t.elapsed().as_micros());
                hits = n;
            }
            println!("  {label:<12} {name:<14} {:>8}us  ({hits} sessions)", best);
        }
    }

    /// Run with:
    ///   cargo test --release perf::contentless_vs_standalone -- --nocapture --ignored
    ///
    /// Answers two questions with the SQLite the app actually ships: does
    /// dropping the duplicate content copy make imports cheaper, and does it
    /// make search slower? The second is the gate — search must not regress.
    #[test]
    #[ignore]
    fn contentless_vs_standalone() {
        const ROWS: i64 = 200_000;
        let dir = std::env::temp_dir().join("cai-fts-bench");
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);

        println!("\n{ROWS} rows, bundled SQLite {}\n", rusqlite::version());

        for (label, schema) in [("standalone", STANDALONE), ("contentless", CONTENTLESS)] {
            let path = dir.join(format!("{label}.db"));
            let mut conn = Connection::open(&path).expect("open");
            conn.execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA cache_size=-65536;",
            )
            .expect("pragmas");
            conn.execute_batch(
                "CREATE TABLE interactions (\
                   log_id INTEGER PRIMARY KEY, interaction_uuid TEXT, session_uuid TEXT, \
                   timestamp_start TEXT, interaction_value TEXT, output_text TEXT, \
                   article_ids TEXT, dialog_paths TEXT, imported_at INTEGER DEFAULT 0);\
                 CREATE INDEX idx_timestamp ON interactions(timestamp_start);\
                 CREATE INDEX idx_session_ts ON interactions(session_uuid, timestamp_start);\
                 CREATE INDEX idx_session_log ON interactions(session_uuid, log_id);",
            )
            .expect("schema");
            conn.execute_batch(schema).expect("fts schema");

            let mut seed = 7u64;
            let t0 = Instant::now();
            {
                let tx = conn.transaction().expect("tx");
                {
                    let mut ins = tx
                        .prepare(
                            "INSERT INTO interactions(log_id, interaction_uuid, session_uuid, \
                             timestamp_start, interaction_value, output_text, article_ids, dialog_paths) \
                             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                        )
                        .expect("prepare ins");
                    let mut fts = tx
                        .prepare(
                            "INSERT INTO interactions_fts(rowid, interaction_value, output_text, \
                             article_ids, dialog_paths) VALUES (?1,?2,?3,?4,?5)",
                        )
                        .expect("prepare fts");
                    for i in 0..ROWS {
                        let value = sentence(&mut seed, 8);
                        let output = sentence(&mut seed, 40);
                        let arts = format!("12{}", i % 5000);
                        ins.execute(params![
                            i, format!("u{i}"), format!("s{}", i / 9),
                            format!("2026-{:02}-{:02}T09:30:22", 1 + i % 12, 1 + i % 28),
                            value, output, arts, "dn-4/node-9"
                        ])
                        .expect("insert");
                        fts.execute(params![i, value, output, arts, "dn-4/node-9"])
                            .expect("fts insert");
                    }
                }
                tx.commit().expect("commit");
            }
            let insert_s = t0.elapsed().as_secs_f64();

            let t0 = Instant::now();
            conn.execute_batch("INSERT INTO interactions_fts(interactions_fts) VALUES('optimize');")
                .expect("optimize");
            let optimize_s = t0.elapsed().as_secs_f64();

            let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
            let bytes = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            println!(
                "{label:<12}: insert {insert_s:6.2}s   optimize {optimize_s:5.2}s   file {:7.1} MB",
                bytes as f64 / 1e6
            );
            time_searches(&conn, label);

            // Now the tombstone case: delete a chunk without merging, which is
            // the one way contentless could plausibly slow search down.
            conn.execute_batch(
                "DELETE FROM interactions_fts WHERE rowid < 40000;\
                 DELETE FROM interactions WHERE log_id < 40000;",
            )
            .expect("delete");
            println!("  -- after deleting 20% of rows, before any merge --");
            time_searches(&conn, label);
            println!();
        }
        let _ = fs::remove_dir_all(&dir);
    }

    // ── opening, purging and finishing a full database ──

    /// One UTC day of realistic rows as a portal CSV: sessions of ~9 turns,
    /// four contexts, four metadata pairs and an entity per row, and a daily
    /// curve so the hours are not uniform.
    fn write_day_csv(path: &Path, day_secs: i64, first_id: i64, rows: i64) {
        let header = "LogId|InteractionUuid|SessionUuid|TimestampStart|TimestampEnd|Culture|\
                      MainInteractionType|AllInteractionTypes|InteractionValue|OutputText|\
                      ArticleIds|DialogPaths|RecognitionType|RecognitionQuality|\
                      RecognitionDetails|Contexts|FeedbackInfo|OutputMetadata";
        let mut s = String::with_capacity((rows as usize) * 900 + header.len());
        s.push_str(header);
        for k in 0..rows {
            let id = first_id + k;
            let sess = id / 9;
            // Most rows between 07:00 and 21:00.
            let secs = day_secs + 7 * 3600 + (k * 50_400 / rows.max(1)) + (id % 7) * 60;
            let (y, mo, d, h, mi, se) = civil(secs);
            let stamp = format!("{mo:02}/{d:02}/{y} {h:02}:{mi:02}:{se:02}");
            let feedback = if id % 40 == 39 {
                format!("{{\"score\": {}, \"originatingInteractionId\": \"u{}\"}}", if id % 80 == 39 { -1 } else { 1 }, id - 1)
            } else {
                String::new()
            };
            let contexts = (0..4)
                .map(|j| format!("{{\"name\":\"ctx{}\",\"value\":\"v{}\"}}", (sess + j) % 30, (sess + j) % 8))
                .collect::<Vec<_>>()
                .join(",");
            let metadata = (0..4)
                .map(|j| format!("{{\"key\":\"meta{}\",\"value\":\"m{}\"}}", (id + j) % 30, (id + j) % 8))
                .collect::<Vec<_>>()
                .join(",");
            // Feedback rows carry no recognition details, as in real logs —
            // without any such row the import's backfill probe scans the
            // whole table, which no real database makes it do.
            let recog = if feedback.is_empty() {
                format!(
                    "{{\"entityMatches\":[{{\"entityId\":{0},\"displayName\":\"ENT_{0}\",\"name\":\"ENT_{0}\",\"match\":\"openingstijden\"}}]}}",
                    id % 200
                )
            } else {
                String::new()
            };
            s.push('\n');
            s.push_str(&format!(
                "{id}|u{id}|s{sess}|{stamp}|{stamp}|nl|Question|Question|\
                 wat zijn de openingstijden van het park op dag {id} met kinderen|\
                 Het park is open van 10 tot 18 uur, kijk op de website voor de actuele tijden {id}|\
                 [\"qa-{}\",\"dn-{}-{}\"]|{{\"EndedOrInProgress\":\"{}:1/{}\"}}|Faq|{}|\
                 {recog}|[{contexts}]|{feedback}|[{metadata}]",
                id % 400, id % 60, id % 12, id % 60, id % 12, if id % 11 == 0 { 0 } else { 88 },
            ));
        }
        fs::write(path, s).expect("write csv");
    }

    /// Seconds since the epoch → (year, month, day, hour, minute, second), UTC.
    fn civil(secs: i64) -> (i64, i64, i64, i64, i64, i64) {
        let days = secs.div_euclid(86400);
        let rem = secs.rem_euclid(86400);
        // Howard Hinnant's days_from_civil, inverted.
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
        (y, m, d, rem / 3600, rem / 60 % 60, rem % 60)
    }

    fn ms(t: Instant) -> u128 {
        t.elapsed().as_millis()
    }

    /// What opening a full database, the launch purge and an import's finish
    /// each cost, step by step.
    ///
    ///   cargo test --release perf::open_purge_cost -- --nocapture --ignored
    ///
    /// Seeds `CAI_BENCH_DAYS` (92) UTC days ending yesterday at
    /// `CAI_BENCH_ROWS_PER_DAY` (18,000) — a full 90-day database, with two
    /// days past retention for the purge. The seed is kept in the temp dir and
    /// reused, since it takes minutes; every run works on a copy of it.
    #[test]
    #[ignore]
    fn open_purge_cost() {
        let env = |k: &str, d: i64| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
        let days = env("CAI_BENCH_DAYS", 92);
        let per_day = env("CAI_BENCH_ROWS_PER_DAY", 18_000);
        let dir = std::env::temp_dir().join(format!("cai-open-bench-v2-{days}x{per_day}"));
        let _ = fs::create_dir_all(&dir);
        let seed = dir.join("seed.db");
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs() as i64;
        let today = now - now % 86400;
        if !seed.exists() {
            let t = Instant::now();
            let mut conn = open_db(seed.to_str().unwrap()).expect("open");
            reset_touched_sessions(&conn).unwrap();
            for d in 0..days {
                let csv = dir.join("day.csv");
                write_day_csv(&csv, today - (days - d) * 86400, d * per_day, per_day);
                import_csv_into(&mut conn, csv.to_str().unwrap(), b'|', false).expect("import");
            }
            finalize_import_run_into(&mut conn).expect("finalize");
            drop(conn);
            println!("seeded {} rows in {}s", days * per_day, t.elapsed().as_secs());
        }
        let work = dir.join("work.db");
        let fresh = || {
            for ext in ["", "-wal", "-shm"] {
                let _ = fs::remove_file(format!("{}{ext}", work.display()));
            }
            fs::copy(&seed, &work).unwrap();
        };
        fresh();
        println!(
            "database {} MB, {} rows\n",
            fs::metadata(&work).unwrap().len() / 1_048_576,
            days * per_day
        );

        // ── open, warm, twice: the second is what every launch pays ──
        for i in 0..2 {
            let t = Instant::now();
            let conn = open_db(work.to_str().unwrap()).expect("open");
            println!("open_db #{i}: {}ms", ms(t));
            drop(conn);
        }
        // The same open after a run that never finished: the full counts.
        {
            let conn = open_db(work.to_str().unwrap()).expect("open");
            set_meta_flag(&conn, META_VERIFY_ON_OPEN);
        }
        let t = Instant::now();
        drop(open_db(work.to_str().unwrap()).expect("open"));
        println!("open_db, verifying in full: {}ms", ms(t));

        // ── the launch purge: two days past a 90-day retention ──
        fresh();
        let conn = open_db(work.to_str().unwrap()).expect("open");
        let r = purge_expired_into(&conn, 90).expect("purge");
        println!("\npurge of {} rows: {}ms", r.purged, r.duration_ms);
        drop(conn);

        // ── an import of today's rows, and the run's finish ──
        // On the connection the purge just used, as at a real launch: a
        // `PRAGMA optimize` in the finish analyzed every table the purge had
        // touched, and held "Finishing up…" for 8–15 s.
        fresh();
        let mut conn = open_db(work.to_str().unwrap()).expect("open");
        purge_expired_into(&conn, 90).expect("purge");
        let csv = dir.join("today.csv");
        write_day_csv(&csv, today, days * per_day, per_day);
        reset_touched_sessions(&conn).unwrap();
        let _ = conn.query_row("PRAGMA wal_autocheckpoint = 20000", [], |_| Ok(()));
        let r = import_csv_into(&mut conn, csv.to_str().unwrap(), b'|', false).expect("import");
        let f = finalize_import_run_into(&mut conn).expect("finalize");
        println!(
            "\nimport of {} rows: rows {}ms\nfinish: summary {}ms, total {}ms",
            r.inserted, r.timings.rows_ms, f.timings.summary_ms, f.timings.total_ms
        );
        let t = Instant::now();
        let _ = conn.execute_batch("INSERT INTO interactions_fts(interactions_fts) VALUES('optimize');");
        println!("(the FTS optimize the finish used to add: {}ms)", ms(t));
        drop(conn);
    }

    // ── the whole thing, end to end ──

    /// End-to-end shape of the user's actual complaint: a database that already
    /// holds data, then a multi-day import through the real command path.
    ///
    ///   cargo test --release perf::whole_run -- --nocapture --ignored
    #[test]
    #[ignore]
    fn whole_run() {
        const BASELINE: i64 = 150_000;
        const DAYS: usize = 60;
        const PER_DAY: i64 = 2_000;

        let dir = std::env::temp_dir().join("cai-e2e-bench");
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);

        let header = "LogId|InteractionUuid|SessionUuid|TimestampStart|TimestampEnd|Culture|\
MainInteractionType|AllInteractionTypes|InteractionValue|OutputText|ArticleIds|DialogPaths|\
RecognitionType|RecognitionQuality|RecognitionDetails|Contexts|FeedbackInfo";
        let make = |path: &PathBuf, from: i64, count: i64| {
            let mut s = String::with_capacity(count as usize * 300);
            s.push_str(header);
            for id in from..from + count {
                s.push('\n');
                s.push_str(&format!(
                    "{id}|u{id}|s{}|03/{:02}/2026 09:30:22|03/{:02}/2026 09:30:25|nl|\
Question|Question|wat zijn de openingstijden van het park {id}|\
Het park is open van 10 tot 18 uur, zie de website voor uitzonderingen {id}|12{}|dn-4/node-9|\
Faq|88|{{\"intent\":\"hours\"}}|[{{\"name\":\"lang\",\"value\":\"nl\"}},{{\"name\":\"park\",\"value\":\"efteling\"}}]|",
                    id / 9, 1 + id % 28, 1 + id % 28, id % 5000
                ));
            }
            fs::write(path, s).expect("write");
        };

        let base_csv = dir.join("base.csv");
        make(&base_csv, 0, BASELINE);
        let days: Vec<PathBuf> = (0..DAYS)
            .map(|d| {
                let p = dir.join(format!("d{d}.csv"));
                make(&p, BASELINE + d as i64 * PER_DAY, PER_DAY);
                p
            })
            .collect();

        let db = dir.join("t.db");
        let mut conn = open_db(db.to_str().unwrap()).expect("open");
        import_csv_into(&mut conn, base_csv.to_str().unwrap(), b'|', true)
            .expect("baseline");
        let base_bytes = fs::metadata(&db).map(|m| m.len()).unwrap_or(0);

        let t0 = Instant::now();
        reset_touched_sessions(&conn).expect("begin");
        set_meta_flag(&conn, META_PENDING_FINALIZE);
        let _ = conn.query_row("PRAGMA wal_autocheckpoint = 20000", [], |_| Ok(()));
        let mut inserted = 0i64;
        for p in &days {
            inserted += import_csv_into(&mut conn, p.to_str().unwrap(), b'|', false)
                .expect("import")
                .inserted;
        }
        let f = finalize_import_run_into(&mut conn).expect("finalize");
        let total = t0.elapsed();

        println!(
            "\n{BASELINE} existing rows + {DAYS} days x {PER_DAY} rows ({inserted} imported)\n\
             wall clock {:.2}s   finalize {}ms   baseline file {:.1} MB\n",
            total.as_secs_f64(),
            f.timings.total_ms,
            base_bytes as f64 / 1e6
        );

        // The whole point: correctness is unchanged.
        let after = {
            let mut stmt = conn
                .prepare("SELECT session_uuid, interaction_count, last_log_id FROM session_summary ORDER BY session_uuid")
                .expect("prepare");
            let v: Vec<String> = stmt
                .query_map([], |r| {
                    Ok(format!("{}|{}|{}", r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))
                })
                .expect("q").collect::<Result<_, _>>().expect("rows");
            v
        };
        rebuild_session_summary(&conn).expect("oracle");
        let oracle = {
            let mut stmt = conn
                .prepare("SELECT session_uuid, interaction_count, last_log_id FROM session_summary ORDER BY session_uuid")
                .expect("prepare");
            let v: Vec<String> = stmt
                .query_map([], |r| {
                    Ok(format!("{}|{}|{}", r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))
                })
                .expect("q").collect::<Result<_, _>>().expect("rows");
            v
        };
        assert_eq!(after, oracle, "the fast path produced a different summary");
        let rows: i64 = conn.query_row("SELECT COUNT(*) FROM interactions", [], |r| r.get(0)).unwrap();
        let fts: i64 = conn.query_row("SELECT COUNT(*) FROM interactions_fts", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, BASELINE + inserted);
        assert_eq!(fts, rows, "search index out of step with the data");
        println!("verified: {rows} rows, {fts} indexed, summary matches a full rebuild\n");

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod fts_semantics {
    use super::*;

    /// repair_fts_index's staleness check and both delete paths must behave the
    /// same on a contentless table as on the old standalone one. Verified here
    /// against the bundled SQLite rather than assumed from documentation.
    #[test]
    fn contentless_supports_count_delete_and_column_filters() {
        let conn = Connection::open_in_memory().expect("mem db");
        conn.execute_batch(
            "CREATE VIRTUAL TABLE f USING fts5(a, b, content='', contentless_delete=1);",
        )
        .expect("create");
        for i in 1..=5i64 {
            conn.execute(
                "INSERT INTO f(rowid, a, b) VALUES (?1, ?2, ?3)",
                params![i, format!("alpha{i}"), "shared beta"],
            )
            .expect("insert");
        }
        // COUNT(*) must report the indexed row count — repair_fts_index compares
        // it against COUNT(*) FROM interactions to detect a stale index.
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM f", [], |r| r.get(0)).expect("count");
        assert_eq!(n, 5, "COUNT(*) must work on a contentless table");

        // Plain DELETE by rowid — what purge_old and delete_interactions_by_dates do.
        conn.execute("DELETE FROM f WHERE rowid IN (1,2)", []).expect("delete");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM f", [], |r| r.get(0)).expect("count");
        assert_eq!(n, 3);
        let hits: i64 = conn
            .query_row("SELECT COUNT(*) FROM f WHERE f MATCH 'beta'", [], |r| r.get(0))
            .expect("match");
        assert_eq!(hits, 3, "deleted rows must stop matching");

        // Column-filtered MATCH, the syntax get_sessions builds for user/bot scoping.
        let hits: i64 = conn
            .query_row("SELECT COUNT(*) FROM f WHERE f MATCH '{b} : beta'", [], |r| r.get(0))
            .expect("column filter");
        assert_eq!(hits, 3);
        let hits: i64 = conn
            .query_row("SELECT COUNT(*) FROM f WHERE f MATCH '{a} : beta'", [], |r| r.get(0))
            .expect("column filter");
        assert_eq!(hits, 0, "column filter must still scope to one column");

        // The full DELETE-then-reinsert repair must work (only the 'rebuild'
        // command is unavailable on a contentless table, and we don't use it).
        conn.execute_batch("DELETE FROM f;").expect("clear");
        conn.execute("INSERT INTO f(rowid, a, b) VALUES (9, 'x', 'beta')", [])
            .expect("reinsert");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM f", [], |r| r.get(0)).expect("count");
        assert_eq!(n, 1);
    }
}

/// Conversation search: what a query is allowed to match, and what it must not.
///
/// Every test here drives the real [`build_session_filter_query`] against a real
/// (in-memory) database with the real FTS index, because each of these bugs was
/// invisible in the SQL and only showed up in the rows that came back.
/// The Insights aggregates, over a database whose expected numbers are known.
///
/// Every one of these queries runs against a temp table the search resolves
/// into, so nothing here fails loudly when it is wrong — a mis-joined chart
/// returns *a* number, plausibly shaped, and only a fixture with counted
/// answers tells it from the right one.
#[cfg(test)]
mod insights {
    use super::*;

    /// One conversation, as the charts need to see it: a timestamp that lands
    /// in a known hour and weekday, and the answer fields the "what answered"
    /// charts read.
    struct Sess<'a> {
        uuid: &'a str,
        /// Naive UTC, exactly as the importer stores it.
        ts: &'a str,
        turns: i64,
        quality: f64,
        article_ids: &'a str,
        dialog_paths: &'a str,
    }

    impl<'a> Default for Sess<'a> {
        fn default() -> Self {
            Sess {
                uuid: "s",
                ts: "2026-06-01T09:00:00",
                turns: 1,
                quality: 90.0,
                article_ids: "",
                dialog_paths: "",
            }
        }
    }

    fn seed(sessions: &[Sess]) -> Connection {
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
        conn.execute_batch(DB_SCHEMA).expect("schema");
        conn.execute_batch(FTS_SCHEMA).expect("fts schema");
        let mut log_id = 1i64;
        for s in sessions {
            for turn in 0..s.turns.max(1) {
                conn.execute(
                    "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, \
                     timestamp_start, timestamp_end, culture, main_interaction_type, \
                     all_interaction_types, interaction_value, output_text, article_ids, \
                     dialog_paths, recognition_type, recognition_quality, imported_at) \
                     VALUES (?1,'u'||?1,?2,?3,?3,'nl','Question','Question',\
                             'hoe laat open je','om tien uur',?4,?5,'Article',?6,0)",
                    params![
                        log_id,
                        s.uuid,
                        s.ts,
                        if turn == 0 { s.article_ids } else { "" },
                        if turn == 0 { s.dialog_paths } else { "" },
                        s.quality,
                    ],
                )
                .expect("insert interaction");
                log_id += 1;
            }
        }
        rebuild_session_summary(&conn).expect("summary");
        // The Article/Dialog charts read `answer_index`, which a real database
        // fills at import or at open. Seeding rows straight into `interactions`
        // skips both, so the migration path is what stands in for them here —
        // and going through `backfill_answer_index` rather than hand-written
        // INSERTs is deliberate: a fixture that indexed differently from the
        // app would make these tests agree with nothing.
        backfill_answer_index(&conn, false).expect("answer index");
        conn
    }

    fn insights(conn: &Connection) -> ConversationInsights {
        conversation_insights(
            conn,
            &GetSessionsArgs::default(),
            InsightUnit::Conversations,
            InsightSections::default(),
            &mut InsightScopeCache::default(),
        )
        .expect("insights")
    }

    /// "How the answer was found" covers every typed question: the ones the
    /// recognizer saw, and the follow-ups of a GenAI conversation, which are
    /// logged as their own `GenerativeAI` rows with no recognition type.
    #[test]
    fn a_genai_follow_up_is_counted_as_found_by_genai() {
        let conn = seed(&[Sess { uuid: "a", turns: 2, ..Default::default() }]);
        // Seeded turns are typed questions recognised as `Article` (u1, u2).
        let add = |log: i64, kind: &str, recog: &str| {
            conn.execute(
                "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, \
                 timestamp_start, timestamp_end, culture, main_interaction_type, \
                 all_interaction_types, interaction_value, output_text, recognition_type, \
                 recognition_quality, imported_at) \
                 VALUES (?1, 'u'||?1, 'a', '2026-06-01T09:05:00', '2026-06-01T09:05:00', 'nl', \
                         ?2, ?2, 'v', 'o', ?3, 0, 0)",
                params![log, kind, recog],
            )
            .expect("insert");
        };
        add(10, "QA", "GenerativeAI"); // handed to GenAI by the recognizer
        add(11, "GenerativeAI", ""); // a follow-up in the GenAI conversation
        add(12, "Dialog", ""); // a button in a Dialog: a choice, not a question
        add(13, "Event", ""); // the bot's own prompt
        rebuild_session_summary(&conn).expect("summary");

        for unit in [InsightUnit::Conversations, InsightUnit::Interactions] {
            let d = conversation_insights(
                &conn,
                &GetSessionsArgs::default(),
                unit,
                InsightSections::default(),
                &mut InsightScopeCache::default(),
            )
            .expect("insights");
            let at = |label: &str| {
                d.recognition_types.iter().find(|b| b.label == label).map(|b| b.count)
            };
            assert_eq!(at("GenerativeAI"), Some(2), "both kinds of GenAI answer");
            // The tile reads the chart's own numbers.
            assert_eq!((d.genai_answers, d.typed_questions), (Some(2), Some(4)));
            assert_eq!(at("Article"), Some(2));
            assert_eq!(
                d.recognition_types.iter().map(|b| b.count).sum::<i64>(),
                4,
                "the Dialog step and the event are not typed questions"
            );
        }
    }

    /// Feedback is counted per answer, the way the Interaction Log records it:
    /// a rating is an interaction of its own naming the answer it rates.
    ///
    /// The fixture is shaped like a real export — a `Feedback` row pointing at
    /// an answer, the `show_feedback` prompt as an `Event`, an older row that
    /// carries its score on the answer itself, and a malformed payload — and
    /// the numbers are the two people report: the positive share of the rated
    /// answers, and the share of answers that were rated at all.
    #[test]
    fn feedback_is_counted_per_answer_and_the_rating_rows_are_not_answers() {
        let conn = seed(&[
            Sess { uuid: "a", turns: 3, ..Default::default() },
            Sess { uuid: "b", turns: 2, ..Default::default() },
        ]);
        // Answers are log 1–3 (session a, uuids u1–u3) and 4–5 (b, u4–u5).
        let add = |log: i64, session: &str, kind: &str, feedback: &str| {
            conn.execute(
                "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, \
                 timestamp_start, timestamp_end, culture, main_interaction_type, \
                 all_interaction_types, interaction_value, output_text, feedback_info, imported_at) \
                 VALUES (?1, 'u'||?1, ?2, '2026-06-01T09:05:00', '2026-06-01T09:05:00', 'nl', \
                         ?3, ?3, '', '', ?4, 0)",
                params![log, session, kind, feedback],
            )
            .expect("insert");
        };
        add(10, "a", "Event", "");
        add(11, "a", "Feedback", r#"{"label": "yes", "score": 1, "originatingInteractionId": "u1"}"#);
        add(12, "a", "Feedback", r#"{"label": "no", "score": -1, "originatingInteractionId": "u2"}"#);
        add(13, "b", "Feedback", r#"{"score": 1, "originatingInteractionId": "#);
        // u1 again, the other way: an answer is positive only when *every*
        // rating it got was a thumbs up.
        add(14, "a", "Feedback", r#"{"label": "no", "score": -1, "originatingInteractionId": "u1"}"#);
        conn.execute(
            r#"UPDATE interactions SET feedback_info = '{"score": 1}' WHERE log_id = 4"#,
            [],
        )
        .expect("rate an answer in place");
        rebuild_session_summary(&conn).expect("summary");

        for unit in [InsightUnit::Conversations, InsightUnit::Interactions] {
            let d = conversation_insights(
                &conn,
                &GetSessionsArgs::default(),
                unit,
                InsightSections::default(),
                &mut InsightScopeCache::default(),
            )
            .expect("insights");
            assert_eq!(d.answer_count, 5, "the rating, prompt and broken rows are not answers");
            assert_eq!(d.interaction_count, 5, "the conversations' interactions are their answers");
            if unit == InsightUnit::Interactions {
                assert_eq!(d.matched_interactions, 5, "an event is not a matching interaction");
            }
            assert_eq!(d.rated_answers, Some(3), "u1 and u2 by reference, u4 in place");
            assert_eq!(d.positive_answers, Some(1), "u4 — u1 was also rated down");
        }

        // The ratings are not read unless Quality is.
        let volume = conversation_insights(
            &conn,
            &GetSessionsArgs::default(),
            InsightUnit::Conversations,
            InsightSections { volume: true, quality: false, content: false },
            &mut InsightScopeCache::default(),
        )
        .expect("insights");
        // The answer count is headline and always read; the ratings are
        // Quality's, and absent — not zero — when it was not asked for.
        assert_eq!(volume.answer_count, 5);
        assert_eq!((volume.rated_answers, volume.positive_answers), (None, None));
    }

    /// A section nobody asked for is not read — and one that was asked for
    /// comes back exactly as it does in a full read.
    ///
    /// The gating is a dozen `if` guards spread through one long function, and
    /// the way that goes wrong is not a crash: it is a section quietly still
    /// being computed (so the chooser saves nothing) or a section quietly not
    /// being computed when it was chosen (so a chart silently disappears).
    /// Both are only visible in what comes back.
    #[test]
    fn a_section_that_was_not_asked_for_is_not_read() {
        let conn = seed(&[
            Sess {
                uuid: "a",
                turns: 3,
                article_ids: r#"["qa-1","dn-9-2"]"#,
                dialog_paths: r#"{"EndedOrInProgress":"9:2/3"}"#,
                ..Default::default()
            },
            Sess { uuid: "b", turns: 1, quality: 0.0, ..Default::default() },
        ]);
        let full = insights(&conn);
        let only = |sections: InsightSections| {
            conversation_insights(
                &conn,
                &GetSessionsArgs::default(),
                InsightUnit::Conversations,
                sections,
                &mut InsightScopeCache::default(),
            )
            .expect("insights")
        };

        let volume = only(InsightSections { volume: true, quality: false, content: false });
        // Asked for, and identical to the full read.
        assert_eq!(volume.day_hours, full.day_hours);
        assert_eq!(volume.length_buckets, full.length_buckets);
        // Not asked for, and therefore absent — not merely empty by accident:
        // the full read found something in every one of these.
        assert!(!full.recognition_bands.is_empty(), "the seed must exercise Quality");
        assert!(!full.entities.is_empty() || !full.articles.is_empty());
        assert!(volume.recognition_bands.is_empty());
        assert!(volume.recognition_types.is_empty());
        assert!(volume.dialog_status.is_empty());
        assert!(volume.articles.is_empty());
        assert!(volume.dialogs.is_empty());
        assert!(volume.cultures.is_empty());
        assert!(volume.first_messages.is_empty());

        // The headline is not a section: the tiles are always shown, and they
        // are one query over the already-resolved set.
        assert_eq!(volume.session_count, full.session_count);
        assert_eq!(volume.interaction_count, full.interaction_count);
        assert_eq!(volume.neg_feedback_sessions, full.neg_feedback_sessions);

        // `dialog_paths` is one scan feeding two sections. Each must get its
        // own half and neither the other's.
        let quality = only(InsightSections { volume: false, quality: true, content: false });
        assert_eq!(quality.dialog_status, full.dialog_status);
        assert!(quality.dialogs.is_empty(), "the walked Dialog belongs to Content");
        let content = only(InsightSections { volume: false, quality: false, content: true });
        assert_eq!(content.dialogs, full.dialogs);
        assert_eq!(content.articles, full.articles);
        assert_eq!(content.dialog_nodes, full.dialog_nodes);
        assert!(content.dialog_status.is_empty(), "the outcome key belongs to Quality");
        assert!(content.day_hours.is_empty());

        assert!(volume.sections.volume && !volume.sections.quality && !volume.sections.content);
    }

    /// The second read of one search reuses the result set the first resolved,
    /// and a write to the database ends that.
    ///
    /// This is the whole reason adding a section, switching a tag key or
    /// switching the unit is cheap — resolving the search is most of what a
    /// read costs. Reuse that is *too* eager is the dangerous half: a cache
    /// still answering after an import would chart rows that are no longer the
    /// result of that search, and the numbers would simply be wrong with
    /// nothing on screen to say so.
    #[test]
    fn a_second_read_of_one_search_reuses_the_resolved_result_set() {
        let conn = seed(&[
            Sess { uuid: "a", turns: 2, ..Default::default() },
            Sess { uuid: "b", turns: 1, ..Default::default() },
        ]);
        let args = GetSessionsArgs::default();
        let mut cache = InsightScopeCache::default();

        let first = resolve_insight_scope(&conn, &args, InsightUnit::Conversations, &mut cache)
            .expect("first");
        assert!(!first.reused, "nothing was resolved before this");
        let again = resolve_insight_scope(&conn, &args, InsightUnit::Conversations, &mut cache)
            .expect("again");
        assert!(again.reused, "the same search must not be resolved twice");
        assert_eq!(
            count(&conn, "SELECT COUNT(*) FROM insight_sessions"),
            2,
            "and the tables it reuses must still be the right ones"
        );

        // The other reading is a different scope — the matching turns and the
        // weights are rebuilt — but it is the same search, so it is not a
        // cache miss the caller ever pays the filter query for.
        let turns = resolve_insight_scope(&conn, &args, InsightUnit::Interactions, &mut cache)
            .expect("turns");
        assert!(!turns.reused);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM insight_matches"), 3);
        assert_eq!(count(&conn, "SELECT SUM(n) FROM insight_weights"), 3);

        // A different search is a different result set.
        let other = GetSessionsArgs { query: Some("hoe laat".into()), ..Default::default() };
        let narrowed =
            resolve_insight_scope(&conn, &other, InsightUnit::Interactions, &mut cache)
                .expect("narrowed");
        assert!(!narrowed.reused);

        // And the same search over changed data is a different result set too,
        // which nothing in the args can express. `total_changes()` is what
        // catches it.
        let back = resolve_insight_scope(&conn, &other, InsightUnit::Interactions, &mut cache)
            .expect("back");
        assert!(back.reused);
        add_turn(&conn, 900, "c", "2026-06-01T09:30:00", "hoe laat open je", 90.0);
        let after = resolve_insight_scope(&conn, &other, InsightUnit::Interactions, &mut cache)
            .expect("after");
        assert!(!after.reused, "an import must not be answered out of the cache");
    }

    fn count(conn: &Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |r| r.get(0)).unwrap_or(-1)
    }

    /// One turn, with its own text and its own timestamp — which is the whole
    /// point of the interactions unit, and something the `Sess` seeder above
    /// (one text, one timestamp per conversation) cannot express.
    fn add_turn(
        conn: &Connection,
        log_id: i64,
        session: &str,
        ts: &str,
        user: &str,
        quality: f64,
    ) {
        conn.execute(
            "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, timestamp_start, \
             timestamp_end, culture, main_interaction_type, all_interaction_types, \
             interaction_value, output_text, recognition_type, recognition_quality, imported_at) \
             VALUES (?1,'u'||?1,?2,?3,?3,'nl','Question','Question',?4,'antwoord','Article',?5,0)",
            params![log_id, session, ts, user, quality],
        )
        .expect("insert turn");
        conn.execute(
            "INSERT INTO interactions_fts(rowid, interaction_value, output_text, article_ids, \
             dialog_paths) VALUES (?1, ?2, 'antwoord', '', '')",
            params![log_id, user],
        )
        .expect("index turn");
    }

    fn bucket(buckets: &[InsightBucket], label: &str) -> i64 {
        buckets.iter().find(|b| b.label == label).map(|b| b.count).unwrap_or(0)
    }

    /// The charts describe the conversations the sidebar is listing — not a
    /// second, differently-filtered set. Anything else and the headline number
    /// disagrees with the result count directly above it.
    #[test]
    fn the_headline_counts_exactly_the_sessions_the_search_returns() {
        let conn = seed(&[
            Sess { uuid: "a", turns: 3, ..Default::default() },
            Sess { uuid: "b", turns: 7, ..Default::default() },
            Sess { uuid: "c", turns: 1, ..Default::default() },
        ]);
        let i = insights(&conn);
        assert_eq!(i.session_count, 3);
        assert_eq!(i.interaction_count, 11);
        // The median, not the mean: 3.67 would describe none of these.
        assert_eq!(i.median_interactions, 3);
        assert_eq!(i.length_buckets.iter().map(|b| b.count).sum::<i64>(), 3);
        assert_eq!(bucket(&i.length_buckets, "1"), 1);
        assert_eq!(bucket(&i.length_buckets, "3–5"), 1);
        assert_eq!(bucket(&i.length_buckets, "6–10"), 1);

        // …and a filter narrows both together.
        let genai_only = conversation_insights(
            &conn,
            &GetSessionsArgs { filter: Some("genai".into()), ..Default::default() },
            InsightUnit::Conversations,
            InsightSections::default(),
            &mut InsightScopeCache::default(),
        )
        .expect("insights");
        assert_eq!(genai_only.session_count, 0);
        assert_eq!(genai_only.interaction_count, 0);
    }

    /// What crosses the bridge is one row per UTC hour of one UTC day, and
    /// nothing else — the renderer builds all three Volume series out of it,
    /// after shifting each cell into the display timezone.
    ///
    /// Pinned as its own shape rather than only through the folds below,
    /// because a cell landing on the wrong day or the wrong hour still produces
    /// series that sum correctly: the fold would move the error, not show it.
    #[test]
    fn a_day_of_hours_is_one_slot_per_hour_and_nothing_else() {
        let conn = seed(&[
            Sess { uuid: "a", ts: "2026-06-01T14:05:00", ..Default::default() },
            Sess { uuid: "b", ts: "2026-06-01T14:55:00", ..Default::default() },
            Sess { uuid: "c", ts: "2026-06-01T23:00:00", ..Default::default() },
            Sess { uuid: "d", ts: "2026-06-03T00:30:00", ..Default::default() },
        ]);
        let i = insights(&conn);

        // Only the days that have something, in order, each with all 24 slots
        // — the renderer needs the empty hours to shift as well as the full
        // ones, and it fills the empty *days* itself.
        let days: Vec<&str> = i.day_hours.iter().map(|d| d.day.as_str()).collect();
        assert_eq!(days, vec!["2026-06-01", "2026-06-03"]);
        for d in &i.day_hours {
            assert_eq!(d.hours.len(), 24, "{} is not 24 hours", d.day);
        }

        let first = &i.day_hours[0];
        assert_eq!(first.hours[14], 2, "both 14:xx conversations in one slot");
        assert_eq!(first.hours[23], 1);
        assert_eq!(first.hours.iter().sum::<i64>(), 3);
        assert_eq!(i.day_hours[1].hours[0], 1);
        assert_eq!(sum_h(&i.day_hours), i.session_count);
    }

    /// The database stores naive UTC by design, so the hour is a substring of
    /// the stored string and no local offset can be applied to it by accident.
    /// The grid reads Monday-first, which `strftime('%w')` (0 = Sunday) did not
    /// — the weekday is now derived from the day key instead, on both sides.
    #[test]
    fn hours_are_utc_and_the_heatmap_week_starts_on_monday() {
        let conn = seed(&[
            Sess { uuid: "mon", ts: "2026-06-01T14:05:00", ..Default::default() },
            Sess { uuid: "wed", ts: "2026-06-03T23:59:59", ..Default::default() },
            Sess { uuid: "sun", ts: "2026-06-07T00:00:00", ..Default::default() },
        ]);
        let i = insights(&conn);

        let by_hour = utc_by_hour(&i.day_hours);
        assert_eq!(by_hour.len(), 24);
        assert_eq!(by_hour[14].count, 1);
        assert_eq!(by_hour[23].count, 1);
        assert_eq!(by_hour[0].count, 1);
        assert_eq!(by_hour.iter().map(|b| b.count).sum::<i64>(), 3);

        let hw = utc_hour_weekday(&i.day_hours);
        assert_eq!(hw.len(), 7 * 24);
        assert_eq!(hw[0 * 24 + 14], 1, "Monday 14:00");
        assert_eq!(hw[2 * 24 + 23], 1, "Wednesday 23:00");
        assert_eq!(hw[6 * 24 + 0], 1, "Sunday 00:00 — the last row, not the first");
        assert_eq!(hw.iter().sum::<i64>(), 3);

        // Days are UTC dates, one bucket each, in order.
        let by_day = utc_by_day(&i.day_hours);
        let days: Vec<&str> = by_day.iter().map(|b| b.label.as_str()).collect();
        assert_eq!(days, vec!["2026-06-01", "2026-06-03", "2026-06-07"]);
        assert_eq!(i.first_ts, "2026-06-01T14:05:00");
        assert_eq!(i.last_ts, "2026-06-07T00:00:00");
    }

    /// `article_ids` holds Articles *and* the Dialog nodes an answer came from,
    /// and `dialog_paths` holds Dialogs merely walked through. Three different
    /// questions; merging any two of them puts unlike things on one axis.
    #[test]
    fn articles_dialog_nodes_and_walked_dialogs_are_counted_apart() {
        let conn = seed(&[
            Sess {
                uuid: "a",
                article_ids: r#"["qa-101","dn-6391-4"]"#,
                dialog_paths: r#"{"EndedOrInProgress":"6391:2/15/4"}"#,
                ..Default::default()
            },
            Sess {
                uuid: "b",
                article_ids: r#"["qa-101"]"#,
                dialog_paths: r#"{"DropOut":"6391:2","EndedOrInProgress":"77:1"}"#,
                ..Default::default()
            },
            Sess { uuid: "c", article_ids: "[]", dialog_paths: "", ..Default::default() },
        ]);
        let i = insights(&conn);

        assert_eq!(bucket(&i.articles, "qa-101"), 2);
        assert_eq!(i.articles.len(), 1, "a dn- id is not an Article");
        assert_eq!(bucket(&i.dialog_nodes, "dn-6391-4"), 1);
        assert_eq!(i.dialog_nodes.len(), 1);

        // Both sessions walked dialog 6391; only one walked 77.
        assert_eq!(bucket(&i.dialogs, "6391"), 2);
        assert_eq!(bucket(&i.dialogs, "77"), 1);
        assert_eq!(bucket(&i.dialog_status, "EndedOrInProgress"), 2);
        assert_eq!(bucket(&i.dialog_status, "DropOut"), 1);
    }

    /// One turn of the Segments fixture, spelled out so every number below is
    /// countable by hand.
    struct Turn<'a> {
        session: &'a str,
        culture: &'a str,
        feedback: &'a str,
        recog_type: &'a str,
        quality: f64,
        main_type: &'a str,
    }

    fn seed_segments(turns: &[Turn], tags: &[(&str, &str, &str)]) -> Connection {
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
        conn.execute_batch(DB_SCHEMA).expect("schema");
        conn.execute_batch(FTS_SCHEMA).expect("fts schema");
        for (n, t) in turns.iter().enumerate() {
            conn.execute(
                "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, \
                 timestamp_start, timestamp_end, culture, main_interaction_type, \
                 all_interaction_types, interaction_value, output_text, \
                 recognition_type, recognition_quality, feedback_info, imported_at) \
                 VALUES (?1,'u'||?1,?2,'2026-06-01T09:00:00','2026-06-01T09:00:00',?3,?4,?4,\
                         'hoe laat open je','om tien uur',?5,?6,?7,0)",
                params![
                    n as i64 + 1,
                    t.session,
                    t.culture,
                    t.main_type,
                    t.recog_type,
                    t.quality,
                    t.feedback,
                ],
            )
            .expect("insert interaction");
        }
        for (name, value, session) in tags {
            conn.execute(
                "INSERT OR IGNORE INTO context_index (name, value, session_uuid) \
                 VALUES (?1, ?2, ?3)",
                params![name, value, session],
            )
            .expect("insert context");
        }
        // Each interaction's own context, as an import stores it: a set per
        // turn, interned. A key the conversation set twice is split across its
        // turns — one interaction carries one value of a key — so the n-th turn
        // carries the n-th value (wrapping).
        let mut cache = HashMap::new();
        let mut turn_no: HashMap<&str, usize> = HashMap::new();
        for (n, t) in turns.iter().enumerate() {
            let j = *turn_no.entry(t.session).and_modify(|k| *k += 1).or_insert(0);
            let mut keys: Vec<&str> = Vec::new();
            for (name, _, session) in tags {
                if *session == t.session && !keys.contains(name) {
                    keys.push(name);
                }
            }
            if keys.is_empty() {
                continue;
            }
            let pairs: Vec<serde_json::Value> = keys
                .iter()
                .map(|k| {
                    let vals: Vec<&str> = tags
                        .iter()
                        .filter(|(name, _, session)| name == k && *session == t.session)
                        .map(|(_, v, _)| *v)
                        .collect();
                    serde_json::json!({ "name": k, "value": vals[j % vals.len()] })
                })
                .collect();
            let json = serde_json::Value::Array(pairs).to_string();
            let id = intern_contexts(&conn, &mut cache, &json).expect("intern context");
            conn.execute(
                "UPDATE interactions SET contexts_id = ?1 WHERE log_id = ?2",
                params![id, n as i64 + 1],
            )
            .expect("attach context");
        }
        rebuild_session_summary(&conn).expect("summary");
        conn
    }

    fn segments(conn: &Connection, breakdowns: &[(&str, &str)]) -> InsightSegments {
        let want: Vec<InsightSegmentBreakdown> = breakdowns
            .iter()
            .map(|(kind, name)| InsightSegmentBreakdown {
                kind: kind.to_string(),
                name: name.to_string(),
            })
            .collect();
        resolve_insight_scope(
            conn,
            &GetSessionsArgs::default(),
            InsightUnit::Conversations,
            &mut InsightScopeCache::default(),
        )
        .expect("scope");
        conversation_segments(conn, &GetSessionsArgs::default(), &want, false, true).expect("segments")
    }

    fn seg_row<'a>(group: &'a InsightSegmentGroup, label: &str) -> &'a InsightSegmentRow {
        group
            .rows
            .iter()
            .find(|r| r.label == label)
            .unwrap_or_else(|| panic!("no row {label} in {}", group.name))
    }

    /// The five measures, counted by hand against a fixture small enough to
    /// count.
    ///
    /// Nothing in here fails loudly when a predicate is wrong: a GenAI turn
    /// counted as unrecognised, or a thumbs-down counted as a thumbs-up, still
    /// produces a plausible percentage. Only known answers tell them apart —
    /// and these are the same predicates `session_summary_insert_sql` uses, so
    /// a drift in either spelling shows up here.
    /// The portal's definitions, which the report people compare against:
    /// interactions are answers, and a turn is counted under its own culture.
    ///
    /// Measured against a real week before this changed: 121,323 interactions
    /// here against the report's 86,333, because 27% of the log's rows are the
    /// bot's own events, rating rows and link clicks; and a Chinese row of 65
    /// interactions against the report's 5, because this counted every turn of
    /// a conversation under the conversation's culture.
    #[test]
    fn a_segment_counts_answers_under_the_culture_of_the_turn() {
        let q = |session, culture, main_type, quality| Turn {
            session,
            culture,
            feedback: "",
            recog_type: match (main_type, quality > 0.0) {
                ("QA", true) => "Entity Recognition",
                ("QA", false) => "No Recognition",
                _ => "",
            },
            quality,
            main_type,
        };
        let conn = seed_segments(
            &[
                // s1 starts in nl and switches to zh for one answer.
                q("s1", "nl", "Event", 0.0),
                q("s1", "nl", "QA", 90.0),
                q("s1", "zh", "QA", 70.0),
                q("s1", "nl", "LinkClick", 0.0),
                // s2 is nl throughout; one rating row, which is not an answer.
                q("s2", "nl", "QA", 0.0),
                Turn { session: "s2", culture: "nl", feedback: r#"{"score": 1}"#, recog_type: "", quality: 0.0, main_type: "Feedback" },
            ],
            &[("channel", "web", "s1"), ("channel", "web", "s2")],
        );
        let out = segments(&conn, &[("culture", ""), ("context", "channel")]);

        let t = &out.total;
        assert_eq!((t.sessions, t.interactions), (2, 3), "three answers, not six rows");
        assert_eq!(t.feedback, 1, "the rating row is still a rating");

        let cultures = &out.groups[0];
        let zh = seg_row(cultures, "zh");
        assert_eq!((zh.sessions, zh.interactions), (1, 1), "only the turn that was in zh");
        let nl = seg_row(cultures, "nl");
        assert_eq!((nl.sessions, nl.interactions), (2, 2));
        assert!(cultures.overlapping, "s1 is under two cultures, and the table says so");
        assert_eq!(
            cultures.rows.iter().map(|r| r.interactions).sum::<i64>(),
            t.interactions,
            "answers still partition"
        );

        // A context row is unchanged by the culture split: s1's two cultures
        // are summed back into one conversation, counted once.
        let web = seg_row(&out.groups[1], "web");
        assert_eq!((web.sessions, web.interactions), (2, 3));
        assert_eq!((web.recognized, web.unrecognized), (2, 1));
        assert_eq!((web.quality_sum, web.quality_n), (160.0, 3), "53.33%, the unrecognised turn at 0");
    }

    #[test]
    fn a_segment_row_counts_feedback_and_recognition_as_the_summary_does() {
        let conn = seed_segments(
            &[
                // s1 · nl · web — one recognised turn, one zero-recognition
                // turn that got a thumbs up.
                Turn { session: "s1", culture: "nl", feedback: "", recog_type: "Entity Recognition", quality: 90.0, main_type: "QA" },
                Turn { session: "s1", culture: "nl", feedback: r#"{"score": 1}"#, recog_type: "No Recognition", quality: 0.0, main_type: "QA" },
                // s2 · nl · web — recognised, thumbs down.
                Turn { session: "s2", culture: "nl", feedback: r#"{"score": -1}"#, recog_type: "Entity Recognition", quality: 80.0, main_type: "QA" },
                // s3 · en · app — a GenAI answer, which the recognizer never
                // scored: it is in neither half of the recognition rate.
                Turn { session: "s3", culture: "en", feedback: "", recog_type: "", quality: 0.0, main_type: "GenerativeAI" },
                Turn { session: "s3", culture: "en", feedback: "", recog_type: "Entity Recognition", quality: 60.0, main_type: "QA" },
                // s4 · en · no channel at all — a key is not a partition.
                Turn { session: "s4", culture: "en", feedback: "", recog_type: "No Recognition", quality: 0.0, main_type: "QA" },
            ],
            &[
                ("channel", "web", "s1"),
                ("channel", "web", "s2"),
                ("channel", "app", "s3"),
            ],
        );
        let out = segments(&conn, &[("culture", ""), ("context", "channel")]);

        let t = &out.total;
        assert_eq!((t.sessions, t.interactions), (4, 6));
        assert_eq!((t.feedback, t.feedback_pos), (2, 1), "one up, one down");
        assert_eq!(
            (t.recognized, t.unrecognized),
            (3, 2),
            "QA only: the GenAI answer is in neither half of the rate"
        );
        assert_eq!(
            (t.quality_sum, t.quality_n),
            (230.0, 5),
            "90 + 80 + 60 over every entity-recognised and unrecognised QA, zeros included"
        );

        // Culture partitions the result set, so its rows must add back up to it.
        let cultures = &out.groups[0];
        assert_eq!(cultures.kind, "culture");
        assert!(!cultures.overlapping);
        assert_eq!(cultures.folded_values, 0);
        assert_eq!(
            cultures.rows.iter().map(|r| r.interactions).sum::<i64>(),
            t.interactions
        );
        assert_eq!(cultures.rows.iter().map(|r| r.sessions).sum::<i64>(), t.sessions);
        let nl = seg_row(cultures, "nl");
        assert_eq!((nl.sessions, nl.interactions), (2, 3));
        assert_eq!((nl.feedback, nl.feedback_pos), (2, 1));
        assert_eq!((nl.recognized, nl.unrecognized), (2, 1));
        assert_eq!(nl.quality_sum, 170.0);
        let en = seg_row(cultures, "en");
        assert_eq!((en.recognized, en.unrecognized), (1, 1));
        assert_eq!(en.feedback, 0);

        // A context key is *not* a partition — s4 set none — and the table has
        // to be readable as such rather than as a total that fails to add up.
        let channel = &out.groups[1];
        assert_eq!((channel.kind.as_str(), channel.name.as_str()), ("context", "channel"));
        assert!(!channel.overlapping);
        assert_eq!(
            channel.rows.iter().map(|r| r.interactions).sum::<i64>(),
            5,
            "the conversation with no channel is in no row"
        );
        let web = seg_row(channel, "web");
        assert_eq!((web.sessions, web.interactions), (2, 3));
        assert_eq!((web.feedback, web.feedback_pos), (2, 1));
        let app = seg_row(channel, "app");
        assert_eq!((app.sessions, app.interactions), (1, 2));
        assert_eq!((app.recognized, app.unrecognized), (1, 0));

        // The picker's own list, over this result set rather than the database.
        assert_eq!(out.culture_values, 2);
        let key = out
            .context_keys
            .iter()
            .find(|k| k.name == "channel")
            .expect("channel offered");
        assert_eq!((key.sessions, key.distinct_values), (3, 2));
        assert!(out.metadata_keys.is_empty());
    }

    /// A conversation whose context changed mid-way carries two values of one
    /// key, so its interactions are counted under both and the rows sum to more
    /// than the total. That is correct and it is why there is no "Other" row —
    /// but a table that visibly does not add up has to say so itself.
    #[test]
    fn a_key_one_conversation_set_twice_is_reported_as_overlapping() {
        let conn = seed_segments(
            &[
                // Two turns: one interaction carries one value of a key, so a
                // conversation needs two to have been on both.
                Turn { session: "s1", culture: "nl", feedback: "", recog_type: "Entity Recognition", quality: 90.0, main_type: "QA" },
                Turn { session: "s1", culture: "nl", feedback: "", recog_type: "Entity Recognition", quality: 90.0, main_type: "QA" },
                Turn { session: "s2", culture: "nl", feedback: "", recog_type: "Entity Recognition", quality: 90.0, main_type: "QA" },
            ],
            &[
                ("step", "start", "s1"),
                ("step", "done", "s1"),
                ("step", "start", "s2"),
                ("park", "efteling", "s1"),
                ("park", "efteling", "s2"),
            ],
        );
        let out = segments(&conn, &[("context", "step"), ("context", "park")]);
        let step = &out.groups[0];
        assert!(step.overlapping, "s1 is a conversation on both rows of `step`");
        assert_eq!(
            step.rows.iter().map(|r| r.interactions).sum::<i64>(),
            out.total.interactions,
            "but each interaction is under the one value it carried"
        );
        assert_eq!(seg_row(step, "start").sessions, 2);
        assert_eq!(seg_row(step, "done").sessions, 1);
        let park = &out.groups[1];
        assert!(!park.overlapping, "one value per conversation is not an overlap");
        assert_eq!(park.rows.iter().map(|r| r.interactions).sum::<i64>(), out.total.interactions);
    }

    /// `True` and `true` are one answer. Folded into one row, labelled with the
    /// spelling most of the result set uses, and a conversation carrying both
    /// spellings is counted on that row once — not once per spelling.
    #[test]
    fn a_value_spelled_in_two_cases_is_one_segment_row() {
        let conn = seed_segments(
            &[
                Turn { session: "s1", culture: "nl", feedback: "", recog_type: "Entity Recognition", quality: 90.0, main_type: "QA" },
                Turn { session: "s2", culture: "nl", feedback: "", recog_type: "Entity Recognition", quality: 90.0, main_type: "QA" },
                Turn { session: "s3", culture: "nl", feedback: "", recog_type: "Entity Recognition", quality: 90.0, main_type: "QA" },
                Turn { session: "s4", culture: "nl", feedback: "", recog_type: "Entity Recognition", quality: 90.0, main_type: "QA" },
                Turn { session: "s5", culture: "nl", feedback: "", recog_type: "Entity Recognition", quality: 90.0, main_type: "QA" },
            ],
            &[
                ("verblijf", "true", "s5"),
                ("verblijf", "True", "s1"),
                ("verblijf", "true", "s2"),
                ("verblijf", "true", "s3"),
                ("verblijf", "True", "s3"),
                ("verblijf", "false", "s4"),
            ],
        );
        let out = segments(&conn, &[("context", "verblijf")]);
        let g = &out.groups[0];
        assert_eq!(g.rows.len(), 2, "two answers, not three spellings: {:?}", g.rows.iter().map(|r| &r.label).collect::<Vec<_>>());
        let yes = seg_row(g, "true");
        assert_eq!(yes.sessions, 4, "s3 carries both spellings and counts once");
        assert_eq!(yes.interactions, 4);
        assert!(!g.overlapping, "two spellings of one value are not two values");
        assert_eq!(g.folded_values, 0, "every distinct value is on screen");
    }

    /// The rollup is derived from `insight_sessions`, so ticking another
    /// breakdown key must not cost another pass over `interactions` — and a
    /// *different* search must not be answered out of the previous one's rows.
    #[test]
    fn the_segment_rollup_is_reused_across_breakdowns_and_dropped_on_a_new_search() {
        let conn = seed_segments(
            &[
                Turn { session: "s1", culture: "nl", feedback: "", recog_type: "Entity Recognition", quality: 90.0, main_type: "QA" },
                Turn { session: "s2", culture: "en", feedback: "", recog_type: "No Recognition", quality: 0.0, main_type: "QA" },
            ],
            &[("channel", "web", "s1"), ("channel", "app", "s2")],
        );
        let mut cache = InsightScopeCache::default();
        let args = GetSessionsArgs::default();
        resolve_insight_scope(&conn, &args, InsightUnit::Conversations, &mut cache)
            .expect("scope");
        let first = conversation_segments(&conn, &GetSessionsArgs::default(), &[], false, true).expect("segments");
        cache.segment_stats = true;
        // The rollup's own inserts move `total_changes()`, and the safety catch
        // reads exactly that counter — without the restamp the next resolve
        // would mistake our own writes for somebody else's import and throw the
        // result set away.
        cache.restamp(&conn);
        assert_eq!(first.total.interactions, 2);

        // The same search again: the rollup is still describing it, and asking
        // for a second breakdown reads it rather than rebuilding it.
        resolve_insight_scope(&conn, &args, InsightUnit::Conversations, &mut cache)
            .expect("scope");
        assert!(cache.segment_stats, "an unchanged search keeps its rollup");
        let again = conversation_segments(
            &conn,
            &GetSessionsArgs::default(),
            &[InsightSegmentBreakdown { kind: "context".into(), name: "channel".into() }],
            cache.segment_stats,
            true,
        )
        .expect("segments");
        assert_eq!(again.total.interactions, 2);
        assert_eq!(again.groups[0].rows.len(), 2);

        // A different search resolves a different session set, and the rollup
        // has to go with it — reusing it would report the old result's rows
        // under the new search, with nothing on screen to say so.
        let narrowed =
            GetSessionsArgs { filter: Some("zero_recog".into()), ..Default::default() };
        resolve_insight_scope(&conn, &narrowed, InsightUnit::Conversations, &mut cache)
            .expect("scope");
        assert!(!cache.segment_stats, "a different search drops the rollup");
        let after = conversation_segments(&conn, &GetSessionsArgs::default(), &[], cache.segment_stats, true).expect("segments");
        assert_eq!(after.total.interactions, 1, "only the zero-recognition conversation");
    }

    /// The A/B question Compare exists for: split by a context key, and per
    /// variant how many conversations had an outcome. A conversation that saw
    /// both variants is on neither side, and values fold case.
    #[test]
    fn compare_splits_by_a_key_and_counts_each_outcome_per_slice() {
        let t = |session| Turn { session, culture: "nl", feedback: "", recog_type: "Entity Recognition", quality: 90.0, main_type: "QA" };
        let zero = Turn { session: "s2", culture: "nl", feedback: "", recog_type: "No Recognition", quality: 0.0, main_type: "QA" };
        let conn = seed_segments(
            &[t("s1"), zero, t("s3"), t("s4"), t("s5"), t("s6"), t("s6"), t("s7")],
            &[
                ("abVariant", "A", "s1"),
                ("abVariant", "A", "s2"),
                ("abVariant", "B", "s3"),
                ("abVariant", "B", "s4"),
                ("abVariant", "b", "s5"),
                ("abVariant", "A", "s6"),
                ("abVariant", "B", "s6"),
            ],
        );
        for s in ["s1", "s4", "s6", "s7"] {
            conn.execute(
                "INSERT INTO metadata_index (name, value, session_uuid) VALUES ('escalation', 'livechat', ?1)",
                params![s],
            )
            .expect("metadata");
        }
        let mut cache = InsightScopeCache::default();
        let args = GetSessionsArgs::default();
        resolve_insight_scope(&conn, &args, InsightUnit::Conversations, &mut cache).expect("scope");
        let split = InsightCompareSplit { kind: "context".into(), name: "abvariant".into() };
        let outcomes = [
            InsightCompareOutcome { query: Some(r#"meta:"escalation"="livechat""#.into()), filter: None },
            InsightCompareOutcome { query: None, filter: Some("zero_recog".into()) },
        ];
        let c = conversation_compare(&conn, &args, &split, &outcomes, true).expect("compare");
        assert_eq!(c.total.conversations, 7);
        assert_eq!(c.total.hits, vec![4, 1]);
        let row = |l: &str| c.rows.iter().find(|r| r.label.eq_ignore_ascii_case(l)).expect(l);
        assert_eq!(c.rows.len(), 2, "B and b are one value");
        assert_eq!(c.rows[0].label, "B", "most conversations first, the commonest spelling");
        assert_eq!((row("B").conversations, row("B").hits.clone()), (3, vec![1, 0]));
        assert_eq!((row("A").conversations, row("A").hits.clone()), (2, vec![1, 1]));
        assert_eq!((c.mixed.conversations, c.mixed.hits.clone()), (1, vec![1, 0]));
        assert_eq!((c.not_set.conversations, c.not_set.hits.clone()), (1, vec![1, 0]));
        assert!(c.context_keys.iter().any(|k| k.name == "abVariant"));

        // The outcome is met against the search: narrowed to zero recognition,
        // only s2 is left, and it did not escalate.
        let narrowed = GetSessionsArgs { filter: Some("zero_recog".into()), ..Default::default() };
        resolve_insight_scope(&conn, &narrowed, InsightUnit::Conversations, &mut cache).expect("scope");
        let c = conversation_compare(&conn, &narrowed, &split, &outcomes, false).expect("compare");
        assert_eq!(c.total.conversations, 1);
        assert_eq!(c.rows.len(), 1);
        assert_eq!(c.rows[0].hits, vec![0, 1]);

        // The trend counts the same compared slices, by the hour each
        // conversation started — every seeded turn is 2026-06-01 09:00.
        resolve_insight_scope(&conn, &args, InsightUnit::Conversations, &mut cache).expect("scope");
        let t = conversation_compare_trend(&conn, &args, &split, &outcomes).expect("trend");
        assert!(t.iter().all(|r| r.hour == "2026-06-01T09"));
        let b = t.iter().find(|r| r.value == "b").expect("b");
        assert_eq!((b.conversations, b.hits.clone()), (3, vec![1, 0]));
        assert_eq!(t.iter().map(|r| r.conversations).sum::<i64>(), 5, "the mixed one and the unset one are left out");
        resolve_insight_scope(&conn, &narrowed, InsightUnit::Conversations, &mut cache).expect("scope");

        // Before a key is chosen the read is for the picker's key lists.
        let none = InsightCompareSplit { kind: "none".into(), name: String::new() };
        let c = conversation_compare(&conn, &narrowed, &none, &[], true).expect("compare");
        assert!(c.rows.is_empty());
        assert_eq!(c.not_set.conversations, 1);
        assert!(!c.context_keys.is_empty());

        let bad = [InsightCompareOutcome { query: None, filter: Some("drop table".into()) }];
        assert!(conversation_compare(&conn, &narrowed, &split, &bad, false).is_err());
    }

    /// CM.com counts a session on the day it started and an interaction on the
    /// day it happened. A conversation that began before the range brings its
    /// in-range interactions, but it is not one of the range's active sessions.
    #[test]
    fn a_session_counts_on_the_day_it_started() {
        let conn = seed_segments(
            &[
                Turn { session: "late", culture: "nl", feedback: "", recog_type: "Entity Recognition", quality: 90.0, main_type: "QA" },
                Turn { session: "late", culture: "nl", feedback: "", recog_type: "Entity Recognition", quality: 90.0, main_type: "QA" },
                Turn { session: "today", culture: "nl", feedback: "", recog_type: "Entity Recognition", quality: 90.0, main_type: "QA" },
            ],
            &[],
        );
        // "late" began just before midnight; its second turn is after it.
        conn.execute_batch(
            "UPDATE interactions SET timestamp_start = '2026-05-31T23:55:00' WHERE log_id = 1;",
        )
        .expect("backdate");
        rebuild_session_summary(&conn).expect("summary");
        let args = GetSessionsArgs {
            date_from: Some("2026-06-01T00:00:00".into()),
            date_to: Some("2026-06-01T23:59:59".into()),
            ..Default::default()
        };
        resolve_insight_scope(&conn, &args, InsightUnit::Conversations, &mut InsightScopeCache::default())
            .expect("scope");
        let out = conversation_segments(&conn, &args, &[], false, false).expect("segments");
        assert_eq!(out.total.interactions, 2, "both turns inside the day");
        assert_eq!(out.total.sessions, 1, "only the conversation that started that day");
    }

    /// "Total row only": the search's filters narrow the Total, and the
    /// breakdown rows are the whole range — the report's shape, whose Total
    /// carries `nochat = false` and whose rows do not.
    #[test]
    fn total_row_only_filters_the_total_and_not_the_rows() {
        let conn = seed_segments(
            &[
                Turn { session: "s1", culture: "nl", feedback: "", recog_type: "Entity Recognition", quality: 90.0, main_type: "QA" },
                Turn { session: "s2", culture: "nl", feedback: "", recog_type: "Entity Recognition", quality: 80.0, main_type: "QA" },
                Turn { session: "s2", culture: "nl", feedback: "", recog_type: "No Recognition", quality: 0.0, main_type: "QA" },
            ],
            &[("channel", "web", "s1"), ("channel", "app", "s2")],
        );
        let args = GetSessionsArgs {
            context_filters: Some(vec![ContextFilter { name: "channel".into(), value: "web".into() }]),
            ..Default::default()
        };
        let want = [InsightSegmentBreakdown { kind: "context".into(), name: "channel".into() }];
        let mut cache = InsightScopeCache::default();
        resolve_insight_scope(&conn, &args, InsightUnit::Conversations, &mut cache).expect("scope");
        let (every, kept) = conversation_segments_scoped(&conn, &args, &want, false, true, false).expect("segments");
        assert!(kept, "the rollup still describes the search");
        assert_eq!(every.rows_scope, "search");
        assert_eq!(every.total.interactions, 1);
        assert_eq!(every.groups[0].rows.len(), 1, "every row filtered: only web");

        let (split, kept) = conversation_segments_scoped(&conn, &args, &want, false, true, true).expect("segments");
        assert!(!kept, "the rollup now holds the whole range, and must not be reused as the search's");
        assert_eq!(split.rows_scope, "range");
        assert_eq!(split.total.interactions, 1, "the Total is still the filtered search");
        assert_eq!(split.groups[0].rows.len(), 2, "the rows are the whole range");
        assert_eq!(seg_row(&split.groups[0], "app").interactions, 2);
        assert!(
            split.context_keys.iter().any(|k| k.name == "channel"),
            "the picker's keys still describe the search"
        );

        // Nothing but a range to leave out: the two are the same set.
        let plain = GetSessionsArgs::default();
        resolve_insight_scope(&conn, &plain, InsightUnit::Conversations, &mut cache).expect("scope");
        let (same, kept) = conversation_segments_scoped(&conn, &plain, &want, false, false, true).expect("segments");
        assert!(kept);
        assert_eq!(same.rows_scope, "search");
    }

    /// The CM.com report for 14–20 Sep 2026, against a copy of the database
    /// that week was imported into (`CAI_TEST_DB`). Prints the table beside the
    /// report; asserts the two figures that match exactly.
    #[test]
    #[ignore]
    fn segments_match_the_cm_report_for_a_real_week() {
        let Ok(path) = std::env::var("CAI_TEST_DB") else {
            println!("set CAI_TEST_DB to a copy of the database holding 14–20 Sep 2026");
            return;
        };
        let conn = open_db(&path).expect("open test database");
        let args = GetSessionsArgs {
            date_from: Some("2026-09-14T00:00:00".into()),
            date_to: Some("2026-09-20T23:59:59".into()),
            context_filters: Some(vec![ContextFilter { name: "nochat".into(), value: "false".into() }]),
            ..Default::default()
        };
        resolve_insight_scope(&conn, &args, InsightUnit::Conversations, &mut InsightScopeCache::default())
            .expect("scope");
        let want: Vec<InsightSegmentBreakdown> = ["Channel", "customerInPark", "verblijf", "activeDuringStay", "hasSubscription", "translation", "translation_language"]
            .iter()
            .map(|n| InsightSegmentBreakdown { kind: "context".into(), name: n.to_string() })
            .collect();
        let started = Instant::now();
        let out = conversation_segments(&conn, &args, &want, false, false).expect("segments");
        let pct = |a: i64, b: i64| if b == 0 { f64::NAN } else { 100.0 * a as f64 / b as f64 };
        let line = |label: &str, r: &InsightSegmentRow| {
            println!(
                "{label:<28} fb {:>5}  pos {:>6.2}%  rr {:>6.2}%  rq {:>6.2}%  int {:>6}  conv {:>6}",
                r.feedback,
                pct(r.feedback_pos, r.feedback),
                pct(r.recognized, r.recognized + r.unrecognized),
                if r.quality_n == 0 { f64::NAN } else { r.quality_sum / r.quality_n as f64 },
                r.interactions,
                r.sessions
            )
        };
        println!("report: Total  fb 2457  pos 58.49%  rr 92.82%  rq 79.06%  int 86333");
        line("Total", &out.total);
        for g in &out.groups {
            for r in &g.rows {
                line(&format!("{}: {}", g.name, r.label), r);
            }
        }
        println!("({} ms, rollup included)", started.elapsed().as_millis());
        let t = Instant::now();
        conversation_segments(&conn, &args, &[], true, false).expect("total only");
        println!("({} ms for the total alone, rollup reused)", t.elapsed().as_millis());
        let t = Instant::now();
        conversation_segments(&conn, &args, &want, true, false).expect("breakdowns");
        println!("({} ms for {} breakdowns, rollup reused)", t.elapsed().as_millis(), want.len());
        let t = Instant::now();
        build_insight_segment_stats(&conn, &args).expect("rollup");
        println!("({} ms for the rollup alone)", t.elapsed().as_millis());
        assert_eq!(out.total.feedback, 2457);
        assert_eq!(out.total.feedback_pos, 1437, "58.49% of 2457");

        // The report's rows carry no filter: "Total row only". Every row's
        // feedback matched the report exactly.
        let (split, _) = conversation_segments_scoped(&conn, &args, &want, false, false, true).expect("split");
        assert_eq!(split.total.feedback, 2457, "the Total keeps its filter");
        let fb = |name: &str, value: &str| {
            split.groups.iter().find(|g| g.name == name).and_then(|g| g.rows.iter().find(|r| r.label.eq_ignore_ascii_case(value)))
                .map(|r| (r.feedback, r.feedback_pos)).unwrap_or((-1, -1))
        };
        assert_eq!(fb("Channel", "web").0, 1418);
        assert_eq!(fb("Channel", "app").0, 1094);
        assert_eq!(fb("customerInPark", "true").0, 196);
        assert_eq!(fb("verblijf", "true").0, 708);
        assert_eq!(fb("activeDuringStay", "true").0, 224);
        assert_eq!(fb("hasSubscription", "true").0, 284);
        assert_eq!(fb("translation", "true").0, 396);
        assert_eq!(fb("translation", "false").0, 2116);
        assert_eq!(fb("translation_language", "de").0, 161);
        assert_eq!(fb("translation_language", "en").0, 156);
        assert_eq!(fb("translation_language", "fr").0, 52);
    }

    /// Prints the Segments total for each slice CM.com's report was pulled for,
    /// in UTC days and Amsterdam days, to settle which clock the dashboard uses.
    #[test]
    #[ignore]
    fn segments_per_day_against_the_cm_report() {
        let Ok(path) = std::env::var("CAI_TEST_DB") else {
            println!("set CAI_TEST_DB");
            return;
        };
        let conn = open_db(&path).expect("open test database");
        let f = |name: &str, value: &str| ContextFilter { name: name.into(), value: value.into() };
        let cases: Vec<(&str, &str, &str, Vec<ContextFilter>)> = vec![
            ("19 UTC", "2026-09-19T00:00:00", "2026-09-19T23:59:59", vec![f("nochat", "false")]),
            ("19 AMS", "2026-09-18T22:00:00", "2026-09-19T21:59:59", vec![f("nochat", "false")]),
            ("15 UTC", "2026-09-15T00:00:00", "2026-09-15T23:59:59", vec![f("nochat", "false")]),
            ("15 AMS", "2026-09-14T22:00:00", "2026-09-15T21:59:59", vec![f("nochat", "false")]),
            ("wk UTC", "2026-09-14T00:00:00", "2026-09-20T23:59:59", vec![f("nochat", "false")]),
            ("wk UTC tr=false", "2026-09-14T00:00:00", "2026-09-20T23:59:59", vec![f("nochat", "false"), f("translation", "false")]),
            ("wk UTC no filter", "2026-09-14T00:00:00", "2026-09-20T23:59:59", vec![]),
        ];
        println!("CM 19:  active 2008  fb 324  pos 63.58  rr 92.65  rq 79.14  int 12480");
        println!("CM 15:  active 2090  fb 377  pos 58.62  rr 93.26  rq 79.44  int 13477");
        println!("CM wk:  active 12365 fb 2118 pos 57.98  rr 92.42  rq 79.03  int 74736   (first report: fb 2457 int 86333)");
        for (label, from, to, filters) in cases {
            let args = GetSessionsArgs {
                date_from: Some(from.into()),
                date_to: Some(to.into()),
                context_filters: if filters.is_empty() { None } else { Some(filters) },
                ..Default::default()
            };
            resolve_insight_scope(&conn, &args, InsightUnit::Conversations, &mut InsightScopeCache::default())
                .expect("scope");
            let out = conversation_segments(&conn, &args, &[], false, false).expect("segments");
            let active = out.total.sessions;
            let t = &out.total;
            println!(
                "{label:<17} active {active:>5}  fb {:>4}  pos {:>5.2}  rr {:>5.2}  rq {:>5.2}  int {:>5}",
                t.feedback,
                100.0 * t.feedback_pos as f64 / t.feedback.max(1) as f64,
                100.0 * t.recognized as f64 / (t.recognized + t.unrecognized).max(1) as f64,
                t.quality_sum / t.quality_n.max(1) as f64,
                t.interactions
            );
        }
    }

    /// A value's share is of the sessions that carry the key at all. Against
    /// the whole result set, every value of a rarely-set key reads as
    /// negligible — which is a statement about the key, not about the value.
    #[test]
    fn a_tag_values_share_is_of_the_sessions_that_carry_its_key() {
        let conn = seed(&[
            Sess { uuid: "a", ..Default::default() },
            Sess { uuid: "b", ..Default::default() },
            Sess { uuid: "c", ..Default::default() },
            Sess { uuid: "d", ..Default::default() },
        ]);
        for (name, value, session) in [
            ("channel", "web", "a"),
            ("channel", "web", "b"),
            ("channel", "app", "c"),
            ("park", "", "a"),
        ] {
            conn.execute(
                "INSERT INTO context_index (name, value, session_uuid) VALUES (?1,?2,?3)",
                params![name, value, session],
            )
            .expect("index context");
        }
        conn.execute(
            "INSERT INTO metadata_index (name, value, session_uuid) VALUES ('nochat','true','a')",
            [],
        )
        .expect("index metadata");

        let i = insights(&conn);
        assert_eq!(i.session_count, 4);
        // The dashboard read carries no tags at all — they are more than half
        // its cost and they draw two charts below the fold.
        assert!(i.contexts.is_empty() && i.metadata.is_empty());

        let tags = |ctx: Option<&str>| {
            resolve_insight_scope(
                &conn,
                &GetSessionsArgs::default(),
                InsightUnit::Conversations,
                &mut InsightScopeCache::default(),
            )
                .expect("scope");
            let contexts = insight_tag_groups(&conn, "context_index", ctx).expect("contexts");
            let metadata = insight_tag_groups(&conn, "metadata_index", None).expect("metadata");
            (contexts, metadata)
        };
        let (contexts, metadata) = tags(None);

        // Most-covering key first, so the view opens on the one worth reading.
        let names: Vec<&str> = contexts.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, vec!["channel", "park"]);

        let channel = &contexts[0];
        assert_eq!(channel.with_key, 3, "d never set it — that is the 'not set' remainder");
        assert_eq!(channel.distinct_values, 2);
        assert_eq!(bucket(&channel.values, "web"), 2);
        assert_eq!(bucket(&channel.values, "app"), 1);

        // Only the charted key carries values — one chart is drawn at a time,
        // and reading every key's values cost a second full scan of the join
        // for forty charts nobody asked for.
        assert!(contexts[1].values.is_empty(), "an unselected key carries no values");
        assert_eq!(contexts[1].with_key, 1, "…but its coverage is still known");
        assert_eq!(contexts[1].distinct_values, 1, "…and so is its value count");

        // Asking for that key fills it in, and "set, with no value" is a real
        // state that must not render as a blank bar.
        let (park, _) = tags(Some("park"));
        assert_eq!(bucket(&park[1].values, "(empty)"), 1);
        assert!(park[0].values.is_empty(), "the other key is dropped in turn");
        // The command behind the key picker has to agree with it, or switching
        // keys would draw a different chart from the one the section opened on.
        let direct = insight_tag_values(&conn, "context_index", "park").expect("values");
        assert_eq!(direct, park[1].values);

        // Metadata is its own table and must not leak into the context groups.
        assert_eq!(metadata.len(), 1);
        assert_eq!(metadata[0].name, "nochat");
        assert!(!names.contains(&"nochat"));
    }

    /// The band is the conversation's *worst* scored turn, which is what the
    /// Low % and Zero % pills already filter on — so a chart and a pill on the
    /// same screen cannot disagree about the same conversation.
    #[test]
    fn the_recognition_band_is_the_conversations_worst_scored_turn() {
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
        conn.execute_batch(DB_SCHEMA).expect("schema");
        conn.execute_batch(FTS_SCHEMA).expect("fts schema");
        // One conversation that answered well once and badly once.
        for (log_id, session, quality) in
            [(1i64, "mixed", 95.0f64), (2, "mixed", 22.0), (3, "good", 88.0), (4, "zero", 0.0)]
        {
            conn.execute(
                "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, \
                 timestamp_start, culture, main_interaction_type, all_interaction_types, \
                 interaction_value, output_text, recognition_type, recognition_quality, \
                 imported_at) \
                 VALUES (?1,'u'||?1,?2,'2026-06-01T09:00:00','nl','Question','Question',\
                         'vraag','antwoord','Article',?3,0)",
                params![log_id, session, quality],
            )
            .expect("insert");
        }
        rebuild_session_summary(&conn).expect("summary");

        let i = insights(&conn);
        assert_eq!(bucket(&i.recognition_bands, "Under 40%"), 1, "the 95% turn does not rescue it");
        assert_eq!(bucket(&i.recognition_bands, "70–100%"), 1);
        assert_eq!(bucket(&i.recognition_bands, "Zero"), 1);
        assert_eq!(i.recognition_bands.iter().map(|b| b.count).sum::<i64>(), i.session_count);

        // And the headline counters agree with the bands.
        assert_eq!(i.zero_recog_sessions, 1);
        // The feedback split is only a part-to-whole if the overlap is known:
        // both flags can be set on one conversation, so "no feedback" is not
        // `total - up - down`.
        assert_eq!(i.pos_feedback_sessions, 0);
        assert_eq!(i.neg_feedback_sessions, 0);
        assert_eq!(i.mixed_feedback_sessions, 0);
        assert_eq!(i.low_recog_sessions, 1, "worst turn 22% is under the default 60");
        assert_eq!(i.low_recog_threshold, 60);
    }


    /// The aggregates over a real Interaction Log, not a fixture.
    ///
    /// Every chart is a join or a `json_each` over columns whose real contents
    /// are messier than anything worth hand-writing — `dialog_paths` with two
    /// statuses in one cell, `article_ids` mixing `qa-` and `dn-`, metadata
    /// carrying embedded JSON. A wrong join here does not fail, it returns a
    /// plausible number, so what is asserted are the invariants that a wrong
    /// one breaks: every per-conversation breakdown has to partition the result
    /// set exactly, and nothing may count a conversation the search excluded.
    ///
    /// Skipped when the sample export is not checked out beside the app.
    #[test]
    fn the_aggregates_partition_a_real_interaction_log() {
        let csv_path =
            std::path::Path::new("../Efteling_EFTELING_nl_InteractionLog_2026-03-25-2.csv");
        if !csv_path.exists() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("cai-insights-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let db_path = dir.join("t.db");
        let _ = fs::remove_file(&db_path);
        let mut conn = Connection::open(&db_path).expect("open db");
        conn.execute_batch(DB_SCHEMA).expect("schema");
        conn.execute_batch(FTS_SCHEMA).expect("fts schema");
        let res = import_csv_into(&mut conn, csv_path.to_str().unwrap(), b'|', true)
            .expect("import succeeds");
        assert!(res.inserted > 0, "sample export produced no rows");

        let i = conversation_insights(&conn, &GetSessionsArgs::default(), InsightUnit::Conversations,
            InsightSections::default(),
            &mut InsightScopeCache::default(),
        )
            .expect("insights");
        assert!(i.session_count > 0, "no conversations");

        // Against what the sidebar itself would report, not against the whole
        // table: the default search already drops conversations with no real
        // user input, and a dashboard describing a wider set than the list
        // beside it is the one failure this whole feature cannot afford.
        let args = GetSessionsArgs::default();
        let mut fq = build_session_filter_query(&conn, &args).expect("filter query");
        fq.param_values.push(Box::new(50i64));
        fq.param_values.push(Box::new(0i64));
        let p_limit = format!("?{}", fq.param_values.len() - 1);
        let p_offset = format!("?{}", fq.param_values.len());
        let sql = sessions_page_sql(&fq, &p_limit, &p_offset);
        let params: Vec<&dyn ToSql> = fq.param_values.iter().map(|b| b.as_ref()).collect();
        let listed: i64 = conn
            .prepare(&sql)
            .expect("prepare page")
            .query_row(params.as_slice(), |r| r.get(10))
            .expect("page");
        assert_eq!(i.session_count, listed, "the charts describe a different set than the list");
        assert!(i.session_count < conn
            .query_row("SELECT COUNT(*) FROM session_summary", [], |r| r.get::<_, i64>(0))
            .unwrap(), "the sample has no filtered-out conversations, so this proves nothing");

        // And the interaction total is over *those* conversations only.
        let interactions: i64 = conn
            .query_row("SELECT COUNT(*) FROM interactions", [], |r| r.get(0))
            .unwrap();
        assert!(i.interaction_count > 0 && i.interaction_count <= interactions);

        // Each of these bins every conversation exactly once, so each has to add
        // back up to the whole. A double-counting join shows up here and nowhere
        // else — the individual bars all look reasonable.
        let sum = |b: &[InsightBucket]| b.iter().map(|x| x.count).sum::<i64>();
        assert_eq!(sum(&utc_by_day(&i.day_hours)), i.session_count, "by_day");
        assert_eq!(sum(&utc_by_hour(&i.day_hours)), i.session_count, "by_hour");
        assert_eq!(sum(&i.length_buckets), i.session_count, "length_buckets");
        assert_eq!(sum(&i.recognition_bands), i.session_count, "recognition_bands");
        assert_eq!(
            utc_hour_weekday(&i.day_hours).iter().sum::<i64>(),
            i.session_count,
            "the heatmap lost or gained conversations"
        );
        assert_eq!(utc_hour_weekday(&i.day_hours).len(), 7 * 24);
        assert_eq!(utc_by_hour(&i.day_hours).len(), 24);

        // Feedback has to be a partition too, once the overlap is taken out.
        let both = i.mixed_feedback_sessions;
        assert!(both <= i.pos_feedback_sessions.min(i.neg_feedback_sessions));
        assert!(
            i.pos_feedback_sessions + i.neg_feedback_sessions - both <= i.session_count,
            "more rated conversations than there are conversations"
        );

        // Nothing may claim more conversations than the result set holds, and a
        // value may not claim more than the key it belongs to.
        for group in i.contexts.iter().chain(i.metadata.iter()) {
            assert!(
                group.with_key <= i.session_count,
                "{} covers more conversations than exist",
                group.name
            );
            assert!(group.values.len() as i64 <= INSIGHT_TAG_VALUES_PER_NAME);
            for v in &group.values {
                assert!(v.count <= group.with_key, "{}={} exceeds its key", group.name, v.label);
            }
            assert!(group.distinct_values >= group.values.len() as i64);
            // The values are deliberately NOT asserted to sum to `with_key`.
            // They don't, on the real log: `context_index` is keyed by
            // (name, value, session_uuid), so a conversation whose context
            // changed mid-way contributes to two values while counting once
            // toward `with_key`. That is not a defect to fix here — it is why
            // the chart carries no derived "Other" bar and says so when its
            // bars add up to more than their denominator.
        }
        // Multi-valued keys are the reason the chart has no derived remainder.
        // Assert the shape rather than that the sample happens to contain one:
        // the sum may exceed `with_key`, and must never be taken for a total.
        for group in i.contexts.iter().chain(i.metadata.iter()) {
            let shown: i64 = group.values.iter().map(|v| v.count).sum();
            if shown > group.with_key {
                assert!(
                    group.values.len() > 1,
                    "{} exceeds its key with a single value, which cannot happen",
                    group.name
                );
            }
        }

        // `conversation_id` and `CURRENT_DATETIME` are excluded at index time —
        // one value per session and one per message make them thousands of
        // chips each matching a single thing.
        for group in &i.metadata {
            assert!(!META_EXCLUDED_KEYS.contains(&group.name.as_str()), "{}", group.name);
        }

        // The three "what answered" charts read two columns with three
        // different shapes; each must yield only its own kind of id.
        for a in &i.articles {
            assert!(a.label.starts_with("qa-"), "not an Article: {}", a.label);
            assert!(a.count <= i.session_count);
        }
        for n in &i.dialog_nodes {
            assert!(n.label.starts_with("dn-"), "not a Dialog node: {}", n.label);
        }
        for d in &i.dialogs {
            assert!(
                d.label.chars().all(|c| c.is_ascii_digit()) && !d.label.is_empty(),
                "a Dialog id still carries its path: {}",
                d.label
            );
        }
        for e in &i.entities {
            assert!(e.count <= i.session_count, "entity {} over-counts", e.label);
        }

        // Timestamps are naive UTC, and the day/hour charts read them as
        // substrings — a row whose format drifted would silently fall into the
        // wrong bucket rather than fail.
        assert_eq!(i.first_ts.len(), 19, "unexpected timestamp format: {}", i.first_ts);
        assert!(i.first_ts.as_bytes()[10] == b'T', "{}", i.first_ts);
        assert!(i.first_ts <= i.last_ts);
        for d in &utc_by_day(&i.day_hours) {
            assert_eq!(d.label.len(), 10, "not a UTC date: {}", d.label);
        }

        // And a filter has to narrow the whole dashboard, not just the headline.
        let zero = conversation_insights(
            &conn,
            &GetSessionsArgs { filter: Some("zero_recog".into()), ..Default::default() },
            InsightUnit::Conversations,
            InsightSections::default(),
            &mut InsightScopeCache::default(),
        )
        .expect("insights");
        assert!(zero.session_count <= i.session_count);
        assert_eq!(zero.session_count, zero.zero_recog_sessions);
        assert_eq!(sum(&utc_by_hour(&zero.day_hours)), zero.session_count);
        assert!(zero.interaction_count <= i.interaction_count);

        // The same invariants under the interactions unit, where every join in
        // the "what answered" family changes shape — from `session_uuid` to
        // `log_id` — and a mis-keyed one still returns a plausible number.
        let t = conversation_insights(&conn, &args, InsightUnit::Interactions,
            InsightSections::default(),
            &mut InsightScopeCache::default(),
        ).expect("insights");
        assert_eq!(t.unit, "interactions");
        assert_eq!(t.session_count, i.session_count, "the unit changed the result set");
        assert_eq!(t.interaction_count, i.interaction_count);
        assert!(!t.matches_are_narrowed, "an unfiltered search singles out no turn");
        assert_eq!(
            t.matched_interactions, t.interaction_count,
            "with nothing narrowing it, every interaction is a match"
        );
        assert_eq!(sum(&utc_by_day(&t.day_hours)), t.matched_interactions, "by_day");
        assert_eq!(sum(&utc_by_hour(&t.day_hours)), t.matched_interactions, "by_hour");
        assert_eq!(sum(&t.recognition_bands), t.matched_interactions, "recognition_bands");
        assert_eq!(
            utc_hour_weekday(&t.day_hours).iter().sum::<i64>(),
            t.matched_interactions
        );
        // The length chart still bins conversations, in both units.
        assert_eq!(sum(&t.length_buckets), t.session_count, "length_buckets");
        assert!(t.first_messages.is_empty(), "an opening question has no per-turn reading");
        for a in &t.articles {
            assert!(a.label.starts_with("qa-"));
            assert!(a.count <= t.matched_interactions, "{} over-counts turns", a.label);
        }
        for d in &t.dialogs {
            assert!(d.label.chars().all(|c| c.is_ascii_digit()) && !d.label.is_empty());
        }
        for e in &t.entities {
            assert!(e.count <= t.matched_interactions, "entity {} over-counts turns", e.label);
        }
        for group in t.contexts.iter().chain(t.metadata.iter()) {
            assert!(
                group.with_key <= t.matched_interactions,
                "{} covers more turns than matched",
                group.name
            );
            for v in &group.values {
                assert!(v.count <= group.with_key, "{}={} exceeds its key", group.name, v.label);
            }
        }
        // Counting turns cannot count fewer of them than conversations.
        assert!(t.matched_interactions >= i.session_count);

        // A search that singles out particular turns really does narrow it.
        let narrowed = conversation_insights(
            &conn,
            &GetSessionsArgs { filter: Some("zero_recog".into()), ..Default::default() },
            InsightUnit::Interactions,
            InsightSections::default(),
            &mut InsightScopeCache::default(),
        )
        .expect("insights");
        assert!(narrowed.matches_are_narrowed);
        assert!(
            narrowed.matched_interactions < narrowed.interaction_count,
            "a pill matched every interaction in its conversations, which cannot be right"
        );
        assert_eq!(
            sum(&utc_by_hour(&narrowed.day_hours)),
            narrowed.matched_interactions
        );
        assert_eq!(
            bucket(&narrowed.recognition_bands, "Zero"),
            narrowed.matched_interactions,
            "every turn the Zero pill singled out must land in the Zero band"
        );

        println!(
            "real log: {} conversations, {} interactions ({} turns under the Zero pill), \
             {} context keys, {} metadata keys, {} entities, {} Articles, {} Dialogs — {} ms",
            i.session_count,
            i.interaction_count,
            narrowed.matched_interactions,
            i.contexts.len(),
            i.metadata.len(),
            i.entities.len(),
            i.articles.len(),
            i.dialogs.len(),
            i.timing_ms,
        );
        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The unit changes what a bar counts — not which conversations are in it.
    ///
    /// A conversation is several turns and a search usually matches one of
    /// them, so counting conversations answers a different question from
    /// counting the turns that matched. Both are right; confusing them is not.
    #[test]
    fn the_interactions_unit_counts_matching_turns_not_the_conversations_holding_them() {
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
        conn.execute_batch(DB_SCHEMA).expect("schema");
        conn.execute_batch(FTS_SCHEMA).expect("fts schema");
        // One long conversation whose *middle* two turns mention parking, and
        // one short conversation with a single mention — six turns, three hits,
        // across two conversations.
        add_turn(&conn, 1, "long", "2026-06-01T08:00:00", "goedemiddag", 90.0);
        add_turn(&conn, 2, "long", "2026-06-01T14:00:00", "waar kan ik parkeren", 90.0);
        add_turn(&conn, 3, "long", "2026-06-01T14:30:00", "en parkeren voor bussen", 20.0);
        add_turn(&conn, 4, "long", "2026-06-01T15:00:00", "dank je", 90.0);
        add_turn(&conn, 5, "short", "2026-06-02T09:00:00", "parkeren kosten", 90.0);
        add_turn(&conn, 6, "short", "2026-06-02T09:05:00", "ok", 90.0);
        rebuild_session_summary(&conn).expect("summary");

        let args = GetSessionsArgs {
            query: Some("parkeren".into()),
            query_scope: Some("user".into()),
            ..Default::default()
        };
        let convs = conversation_insights(&conn, &args, InsightUnit::Conversations,
            InsightSections::default(),
            &mut InsightScopeCache::default(),
        ).expect("conv");
        let turns = conversation_insights(&conn, &args, InsightUnit::Interactions,
            InsightSections::default(),
            &mut InsightScopeCache::default(),
        ).expect("int");

        // Same conversations either way — the unit is a reading of one result
        // set, never a different filter.
        assert_eq!(convs.session_count, 2);
        assert_eq!(turns.session_count, 2);
        assert_eq!(convs.matched_interactions, 0, "the match table is not built when unused");
        assert_eq!(turns.matched_interactions, 3, "three turns mention parking, not six");
        assert!(turns.matches_are_narrowed);
        assert_eq!(turns.unit, "interactions");
        assert_eq!(convs.unit, "conversations");
        // Every interaction of those conversations is still reported, so the
        // matched turns can be read as a share of the whole.
        assert_eq!(turns.interaction_count, 6);

        // The hour is the matching turn's own, not the conversation's start.
        // This is the difference the mode exists for: `long` *starts* at 08:00
        // and has nothing to do with parking until 14:00.
        let hour = |i: &ConversationInsights, h: usize| utc_by_hour(&i.day_hours)[h].count;
        assert_eq!(hour(&convs, 8), 1, "conversations are counted at their start");
        assert_eq!(hour(&convs, 14), 0);
        assert_eq!(hour(&turns, 8), 0, "the 08:00 greeting did not match");
        assert_eq!(hour(&turns, 14), 2, "both parking turns are at 14:xx");
        assert_eq!(hour(&turns, 9), 1);
        assert_eq!(sum_h(&turns.day_hours), 3);
        assert_eq!(utc_hour_weekday(&turns.day_hours).iter().sum::<i64>(), 3);
        assert_eq!(utc_by_day(&turns.day_hours).iter().map(|b| b.count).sum::<i64>(), 3);

        // The band is the turn's own score, with no "worst of" to take: the
        // conversation `long` is a 20% conversation, but two of its three
        // matching turns answered at 90%.
        let band = |i: &ConversationInsights, l: &str| bucket(&i.recognition_bands, l);
        assert_eq!(band(&convs, "Under 40%"), 1, "the whole conversation is dragged down");
        assert_eq!(band(&turns, "70–100%"), 2);
        assert_eq!(band(&turns, "Under 40%"), 1);
        assert_eq!(turns.recognition_bands.iter().map(|b| b.count).sum::<i64>(), 3);
        assert_eq!(turns.low_recog_sessions, 1, "one matching turn scored under 60");

        // The length chart keeps binning conversations either way; what it bins
        // changes from every turn to only the matching ones.
        assert_eq!(bucket(&convs.length_buckets, "3–5"), 1, "`long` has four turns");
        assert_eq!(bucket(&convs.length_buckets, "2"), 1);
        assert_eq!(bucket(&turns.length_buckets, "2"), 1, "`long` matched twice");
        assert_eq!(bucket(&turns.length_buckets, "1"), 1, "`short` matched once");

        // The opening question has no per-turn reading and is not invented.
        assert!(!convs.first_messages.is_empty());
        assert!(turns.first_messages.is_empty());
    }

    /// With nothing narrowing the search, every interaction is a match.
    ///
    /// The mode is still worth having — it counts interactions instead of
    /// conversations — but nothing singled out particular turns, and the
    /// labelling has to stop claiming otherwise.
    #[test]
    fn with_no_query_and_no_pill_every_interaction_is_a_match() {
        let conn = seed(&[
            Sess { uuid: "a", turns: 3, ..Default::default() },
            Sess { uuid: "b", turns: 7, ..Default::default() },
        ]);
        let turns =
            conversation_insights(&conn, &GetSessionsArgs::default(), InsightUnit::Interactions,
            InsightSections::default(),
            &mut InsightScopeCache::default(),
        )
                .expect("insights");
        assert_eq!(turns.session_count, 2);
        assert_eq!(turns.matched_interactions, 10);
        assert_eq!(turns.interaction_count, 10);
        assert!(!turns.matches_are_narrowed, "nothing narrowed it — do not say 'matching'");
        assert_eq!(sum_h(&turns.day_hours), 10);
    }

    /// A pill with no text query narrows to particular turns too: the
    /// recognition filter already resolves the rows that scored badly.
    #[test]
    fn a_pill_alone_still_singles_out_the_turns_that_satisfied_it() {
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
        conn.execute_batch(DB_SCHEMA).expect("schema");
        conn.execute_batch(FTS_SCHEMA).expect("fts schema");
        add_turn(&conn, 1, "s", "2026-06-01T08:00:00", "eerste", 95.0);
        add_turn(&conn, 2, "s", "2026-06-01T09:00:00", "tweede", 12.0);
        add_turn(&conn, 3, "s", "2026-06-01T10:00:00", "derde", 30.0);
        rebuild_session_summary(&conn).expect("summary");

        let args = GetSessionsArgs { filter: Some("low_recog".into()), ..Default::default() };
        let turns = conversation_insights(&conn, &args, InsightUnit::Interactions,
            InsightSections::default(),
            &mut InsightScopeCache::default(),
        ).expect("int");
        assert!(turns.matches_are_narrowed);
        assert_eq!(turns.session_count, 1);
        assert_eq!(turns.matched_interactions, 2, "only the two turns under 60");
        let turn_hours = utc_by_hour(&turns.day_hours);
        assert_eq!(turn_hours[9].count, 1);
        assert_eq!(turn_hours[10].count, 1);
        assert_eq!(turn_hours[8].count, 0, "the 95% turn did not satisfy the pill");
    }

    /// The temp table the aggregates read is per-connection and the connection
    /// outlives the call, so a second run must not see the first run's rows.
    #[test]
    fn a_second_run_does_not_see_the_first_runs_result_set() {
        let conn = seed(&[
            Sess { uuid: "a", ..Default::default() },
            Sess { uuid: "b", ..Default::default() },
        ]);
        assert_eq!(insights(&conn).session_count, 2);
        assert_eq!(insights(&conn).session_count, 2, "not 4");
        // …including across a change of unit, which builds a second temp table.
        let turns =
            conversation_insights(&conn, &GetSessionsArgs::default(), InsightUnit::Interactions,
            InsightSections::default(),
            &mut InsightScopeCache::default(),
        )
                .expect("insights");
        assert_eq!(turns.matched_interactions, 2);
        assert_eq!(
            conversation_insights(&conn, &GetSessionsArgs::default(), InsightUnit::Interactions,
            InsightSections::default(),
            &mut InsightScopeCache::default(),
        )
                .expect("insights")
                .matched_interactions,
            2,
            "not 4"
        );

        let narrowed = conversation_insights(
            &conn,
            &GetSessionsArgs { filter: Some("zero_recog".into()), ..Default::default() },
            InsightUnit::Conversations,
            InsightSections::default(),
            &mut InsightScopeCache::default(),
        )
        .expect("insights");
        assert_eq!(narrowed.session_count, 0);
        assert_eq!(insights(&conn).session_count, 2);
    }
}

#[cfg(test)]
mod conv_search {
    use super::*;

    struct Turn<'a> {
        log_id: i64,
        session: &'a str,
        user: &'a str,
        bot: &'a str,
        article_ids: &'a str,
        dialog_paths: &'a str,
        recognition_details: &'a str,
    }

    impl<'a> Default for Turn<'a> {
        fn default() -> Self {
            Turn {
                log_id: 0,
                session: "s",
                user: "",
                bot: "",
                article_ids: "",
                dialog_paths: "",
                recognition_details: "",
            }
        }
    }

    fn search_conn() -> Connection {
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
        conn.execute_batch(DB_SCHEMA).expect("schema");
        conn.execute_batch(FTS_SCHEMA).expect("fts schema");
        conn
    }

    fn add(conn: &Connection, t: Turn) {
        conn.execute(
            "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, timestamp_start, \
             timestamp_end, culture, interaction_value, output_text, main_interaction_type, \
             all_interaction_types, article_ids, dialog_paths, recognition_details, \
             recognition_quality, imported_at) \
             VALUES (?1,'u'||?1,?2,'2026-06-01T09:00:00','2026-06-01T09:00:00','nl',?3,?4,\
                     'Question','Question',?5,?6,?7,0.9,0)",
            params![
                t.log_id,
                t.session,
                t.user,
                t.bot,
                t.article_ids,
                t.dialog_paths,
                t.recognition_details
            ],
        )
        .expect("insert turn");
        conn.execute(
            "INSERT INTO interactions_fts(rowid, interaction_value, output_text, article_ids, dialog_paths) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![t.log_id, t.user, t.bot, t.article_ids, t.dialog_paths],
        )
        .expect("index turn");
        for (entity_id, name, matched) in entity_index_rows(t.recognition_details) {
            conn.execute(
                "INSERT OR IGNORE INTO entity_index(log_id, session_uuid, entity_id, name, matched) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![t.log_id, t.session, entity_id, name, matched],
            )
            .expect("index entity");
        }
    }

    /// A thumbs up/down row naming the interaction it was about, the way the
    /// portal logs one.
    fn add_feedback(conn: &Connection, log_id: i64, session: &str, score: i64, about: i64) {
        conn.execute(
            "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, timestamp_start, \
             timestamp_end, culture, interaction_value, output_text, main_interaction_type, \
             all_interaction_types, feedback_info, recognition_quality, imported_at) \
             VALUES (?1,'u'||?1,?2,'2026-06-01T09:00:00','2026-06-01T09:00:00','nl','',\
                     '','Feedback','Feedback',?3,0,0)",
            params![
                log_id,
                session,
                format!(
                    "{{\"score\": {score}, \"originatingInteractionId\": \"u{about}\"}}"
                ),
            ],
        )
        .expect("insert feedback");
    }

    /// The steps SQLite says it will take, one per line.
    fn plan_for(conn: &Connection, args: &GetSessionsArgs) -> String {
        let mut fq = build_session_filter_query(conn, args).expect("build query");
        fq.param_values.push(Box::new(50i64));
        fq.param_values.push(Box::new(0i64));
        let p_limit = format!("?{}", fq.param_values.len() - 1);
        let p_offset = format!("?{}", fq.param_values.len());
        let sql = sessions_page_sql(&fq, &p_limit, &p_offset);
        let params: Vec<&dyn ToSql> = fq.param_values.iter().map(|b| b.as_ref()).collect();
        let mut stmt = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .expect("prepare plan");
        let steps: Vec<String> = stmt
            .query_map(params.as_slice(), |r| r.get::<_, String>(3))
            .expect("plan")
            .filter_map(|r| r.ok())
            .collect();
        steps.join("\n")
    }

    /// The sessions a search returns, in a stable order.
    fn found(conn: &Connection, args: &GetSessionsArgs) -> Vec<String> {
        let fq = build_session_filter_query(conn, args).expect("build query");
        let sql = format!(
            "WITH base_sessions AS (SELECT s.* FROM session_summary s {base_where}) \
             {search_cte}, filtered_sessions AS ({filtered_from}) \
             SELECT session_uuid FROM filtered_sessions ORDER BY session_uuid",
            base_where = fq.base_where,
            search_cte = fq.search_cte,
            filtered_from = fq.filtered_from,
        );
        let params: Vec<&dyn ToSql> = fq.param_values.iter().map(|b| b.as_ref()).collect();
        let mut stmt = conn.prepare(&sql).expect("prepare search");
        stmt.query_map(params.as_slice(), |r| r.get::<_, String>(0))
            .expect("run search")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect search")
    }

    fn text_args(query: &str, scope: &str) -> GetSessionsArgs {
        GetSessionsArgs {
            query: Some(query.to_string()),
            query_scope: Some(scope.to_string()),
            ..Default::default()
        }
    }

    /// The list's positive share counts the ratings of the answers the search
    /// matched — not every rating in the conversations holding them.
    #[test]
    fn search_feedback_counts_only_the_matching_answers() {
        let conn = search_conn();
        add(&conn, Turn { log_id: 1, session: "s1", user: "waar kan ik parkeren", bot: "op P1", ..Default::default() });
        add(&conn, Turn { log_id: 2, session: "s1", user: "openingstijden", bot: "tien uur", ..Default::default() });
        add(&conn, Turn { log_id: 3, session: "s2", user: "parkeren kosten", bot: "twintig euro", ..Default::default() });
        add(&conn, Turn { log_id: 4, session: "s3", user: "parkeren", bot: "op P2", ..Default::default() });
        add_feedback(&conn, 10, "s1", 1, 1);
        add_feedback(&conn, 11, "s1", -1, 2); // same chat, not a parking answer
        add_feedback(&conn, 12, "s2", -1, 3);
        rebuild_session_summary(&conn).expect("summary");
        assert_eq!(
            search_feedback_into(&conn, &text_args("parkeren", "user")).unwrap(),
            (2, 1),
            "answers 1 and 3 were rated, 1 positively; answer 2's thumbs down is not about parking"
        );
        // No search: every answer in range, so the overall share.
        assert_eq!(search_feedback_into(&conn, &GetSessionsArgs::default()).unwrap(), (3, 1));
        // And it is the Insights interactions reading's tile, for both.
        for args in [text_args("parkeren", "user"), GetSessionsArgs::default()] {
            let d = conversation_insights(
                &conn,
                &args,
                InsightUnit::Interactions,
                InsightSections::default(),
                &mut InsightScopeCache::default(),
            )
            .expect("insights");
            let (rated, positive) = search_feedback_into(&conn, &args).unwrap();
            assert_eq!((d.rated_answers, d.positive_answers), (Some(rated), Some(positive)));
        }
    }

    /// A context or metadata tag is a leaf like any other: it can be ORed with
    /// a word and negated inside a group, which the tag panel — ANDed onto the
    /// whole search — never could.
    #[test]
    fn a_tag_chip_combines_with_words_and_negation() {
        let conn = search_conn();
        add(&conn, Turn { log_id: 1, session: "stay", user: "waar kan ik parkeren", bot: "hier", ..Default::default() });
        add(&conn, Turn { log_id: 2, session: "day", user: "waar kan ik parkeren", bot: "daar", ..Default::default() });
        add(&conn, Turn { log_id: 3, session: "other", user: "openingstijden", bot: "tien uur", ..Default::default() });
        conn.execute_batch(
            "INSERT INTO context_index(name, value, session_uuid) VALUES ('Verblijf','True','stay'); \
             INSERT INTO context_index(name, value, session_uuid) VALUES ('Verblijf','false','day'); \
             INSERT INTO metadata_index(name, value, session_uuid) VALUES ('nochat','true','other');",
        )
        .expect("tags");
        rebuild_session_summary(&conn).expect("summary");
        let q = |s: &str| found(&conn, &text_args(s, "both"));

        // Case-insensitive on the value, as Segments groups it.
        assert_eq!(q(r#"ctx:"Verblijf"="true""#), vec!["stay"]);
        assert_eq!(q(r#"ctx:"Verblijf"="*""#), vec!["day", "stay"]);
        assert_eq!(q(r#"parkeren AND NOT ctx:"Verblijf"="true""#), vec!["day"]);
        assert_eq!(q(r#"ctx:"Verblijf"="true" OR meta:"nochat"="true""#), vec!["other", "stay"]);
        // A chip picked to two values matches either.
        assert_eq!(q(r#"ctx:"Verblijf"="TRUE","false""#), vec!["day", "stay"]);
        // A tag alone narrows conversations, never turns.
        let fq = build_session_filter_query(&conn, &text_args(r#"meta:nochat=true"#, "both"))
            .expect("build");
        assert!(fq.match_rows.is_none(), "a tag leaf singled out a turn");
    }

    #[test]
    fn a_tag_token_reads_its_name_and_value() {
        let tag = |metadata: bool, name: &str, value: Option<&str>| {
            Some(SearchExpr::Tag(TagLeaf {
                metadata,
                name: name.to_string(),
                values: value.map(|v| vec![v.to_string()]).unwrap_or_default(),
            }))
        };
        let tags = |metadata: bool, name: &str, values: &[&str]| {
            Some(SearchExpr::Tag(TagLeaf {
                metadata,
                name: name.to_string(),
                values: values.iter().map(|v| v.to_string()).collect(),
            }))
        };
        // Several values are one token, any of them.
        assert_eq!(
            parse_search_expr(r#"ctx:"Channel"="web","app, mobile","web""#, false),
            tags(false, "Channel", &["web", "app, mobile"])
        );
        assert_eq!(parse_search_expr("ctx:Channel=web,app", false), tags(false, "Channel", &["web", "app"]));
        assert_eq!(parse_search_expr(r#"ctx:"Channel"="web","*""#, false), tags(false, "Channel", &[]));
        assert_eq!(parse_search_expr(r#"ctx:"Verblijf"="true""#, false), tag(false, "Verblijf", Some("true")));
        assert_eq!(parse_search_expr(r#"meta:"a b"="c d""#, false), tag(true, "a b", Some("c d")));
        assert_eq!(parse_search_expr("meta:nochat=true", false), tag(true, "nochat", Some("true")));
        assert_eq!(parse_search_expr(r#"Meta:"x"="*""#, false), tag(true, "x", None));
        assert_eq!(parse_search_expr("ctx:channel", false), tag(false, "channel", None));
        // Quoted whole, or with no name, it is text.
        assert_eq!(
            parse_search_expr(r#""ctx:x""#, false),
            Some(SearchExpr::Text(r#""ctx:x""#.to_string()))
        );
        assert_eq!(parse_search_expr("ctx:", false), Some(SearchExpr::Text("ctx:".to_string())));
    }

    /// The GAP list is the Low % and Zero % predicates at row level, bounded
    /// by the date range, and a mark survives a re-query.
    #[test]
    fn the_gap_list_holds_low_and_zero_turns_and_remembers_what_was_fixed() {
        let conn = search_conn();
        let turn = |log_id: i64, q: &str, quality: f64, rtype: &str, ts: &str| {
            conn.execute(
                "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, timestamp_start, \
                 timestamp_end, culture, interaction_value, output_text, main_interaction_type, \
                 all_interaction_types, recognition_type, recognition_quality, imported_at) \
                 VALUES (?1,'u'||?1,'s'||?1,?5,?5,'nl',?2,'antwoord','Question','Question',?4,?3,0)",
                params![log_id, q, quality, rtype, ts],
            )
            .expect("turn");
        };
        turn(1, "waar parkeren", 45.0, "Article", "2026-06-01T09:00:00");
        turn(2, "hoe laat", 60.0, "Article", "2026-06-01T10:00:00"); // at the threshold: not low
        turn(3, "blabla", 0.0, "Article", "2026-06-01T11:00:00"); // zero, recognizer ran
        turn(4, "", 20.0, "Article", "2026-06-01T12:00:00"); // no question
        turn(5, "genai", 10.0, "GenerativeAI", "2026-06-01T13:00:00");
        turn(6, "later", 30.0, "Article", "2026-06-03T09:00:00"); // outside the range
        turn(7, "event", 0.0, "", "2026-06-01T14:00:00"); // zero, nothing ran
        let args = GapArgs {
            from_utc: "2026-06-01T00:00:00".into(),
            to_utc: "2026-06-02T23:59:59".into(),
            threshold: 60,
        };
        let ids = |r: &GapResult| r.rows.iter().map(|g| g.log_id).collect::<Vec<_>>();
        let got = gap_rows(&conn, &args).expect("gap");
        assert_eq!(ids(&got), vec![3, 1], "newest first; strict <, GenAI and empty questions out");
        assert!(got.rows.iter().all(|r| r.fixed_at.is_none()));

        // The conversation's translation language rides along for the chat
        // header's badge; a conversation without one says so with "".
        conn.execute(
            "INSERT INTO context_index (name, value, session_uuid) VALUES ('translation_language', 'en', 's3')",
            [],
        )
        .expect("context");
        let got = gap_rows(&conn, &args).expect("gap");
        let lang = |id: i64| got.rows.iter().find(|r| r.log_id == id).unwrap().translation_language.clone();
        assert_eq!((lang(3).as_str(), lang(1).as_str()), ("en", ""));

        set_gap_fixed_rows(&conn, &[1], true, None).expect("fix");
        let got = gap_rows(&conn, &args).expect("gap");
        assert!(got.rows.iter().find(|r| r.log_id == 1).unwrap().fixed_at.is_some());
        set_gap_fixed_rows(&conn, &[1], false, None).expect("unfix");
        assert!(gap_rows(&conn, &args).unwrap().rows.iter().all(|r| r.fixed_at.is_none()));

        // A mark on an interaction that does not exist is not invented.
        set_gap_fixed_rows(&conn, &[999], true, None).expect("fix nothing");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM gap_fixed", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);

        assert!(gap_rows(&conn, &GapArgs { threshold: 0, ..args }).is_err());
        assert!(gap_rows(
            &conn,
            &GapArgs {
                from_utc: "2026-06-01' OR 1=1 --".into(),
                to_utc: "2026-06-02T23:59:59".into(),
                threshold: 60
            }
        )
        .is_err());
    }

    /// A column filter in FTS5 binds to the phrase that follows it and nothing
    /// more, so `interaction_value : a OR b` scopes only `a` — `b` was free to
    /// match the bot's answer. That is why "search user messages" kept returning
    /// conversations where only the bot had said the word.
    #[test]
    fn a_user_scoped_search_never_matches_the_bot_side() {
        let conn = search_conn();
        add(&conn, Turn { log_id: 1, session: "user-said-it", user: "waar kan ik parkeren", bot: "bij de hoofdingang", ..Default::default() });
        add(&conn, Turn { log_id: 2, session: "bot-said-it", user: "goedemiddag", bot: "je kunt parkeren bij de hoofdingang", ..Default::default() });
        rebuild_session_summary(&conn).expect("summary");

        assert_eq!(found(&conn, &text_args("parkeren", "user")), vec!["user-said-it"]);
        assert_eq!(found(&conn, &text_args("parkeren", "bot")), vec!["bot-said-it"]);

        // The OR form is the one that broke: only the first group was scoped.
        assert_eq!(
            found(&conn, &text_args("parkeren | fietsen", "user")),
            vec!["user-said-it"],
            "every OR group must stay inside the scoped columns"
        );
    }

    /// A feedback search looks at the answer the thumb was *about*, not at every
    /// turn in the session. This is the semantics the performance fix had to
    /// preserve — the restriction moved out of a JOIN and into an `IN`, and an
    /// `IN` that admitted too much would silently widen the search instead.
    #[test]
    fn a_feedback_search_only_matches_the_answer_the_feedback_was_about() {
        let conn = search_conn();
        add(&conn, Turn { log_id: 1, session: "thumbed", user: "hoe laat open", bot: "wij openen om tien uur", ..Default::default() });
        add(&conn, Turn { log_id: 2, session: "thumbed", user: "en parkeren", bot: "parkeren kost acht euro", ..Default::default() });
        add_feedback(&conn, 3, "thumbed", -1, 2);
        // Same words, no feedback anywhere — must never come back.
        add(&conn, Turn { log_id: 4, session: "unthumbed", user: "en parkeren", bot: "parkeren kost acht euro", ..Default::default() });
        rebuild_session_summary(&conn).expect("summary");

        let feedback_args = |q: &str| GetSessionsArgs {
            query: Some(q.to_string()),
            filter: Some("neg_feedback".to_string()),
            ..Default::default()
        };
        // The answer the thumbs-down was about.
        assert_eq!(found(&conn, &feedback_args("parkeren")), vec!["thumbed"]);
        // A different turn in the same session is not what was rated.
        assert!(
            found(&conn, &feedback_args("openen")).is_empty(),
            "a feedback search must not match turns the feedback was not about"
        );
    }

    /// "Any feedback" is every rated conversation — thumbs up or down — and
    /// still narrows a search to the rated answer, exactly as either thumb does.
    #[test]
    fn any_feedback_is_either_thumb_and_still_the_rated_answer() {
        let conn = search_conn();
        add(&conn, Turn { log_id: 1, session: "down", user: "en parkeren", bot: "parkeren kost acht euro", ..Default::default() });
        add_feedback(&conn, 2, "down", -1, 1);
        add(&conn, Turn { log_id: 3, session: "up", user: "en parkeren", bot: "parkeren is gratis", ..Default::default() });
        add_feedback(&conn, 4, "up", 1, 3);
        add(&conn, Turn { log_id: 5, session: "up", user: "hoe laat open", bot: "om tien uur", ..Default::default() });
        add(&conn, Turn { log_id: 6, session: "unrated", user: "en parkeren", bot: "parkeren kost acht euro", ..Default::default() });
        rebuild_session_summary(&conn).expect("summary");

        let args = |q: Option<&str>, filter: &str| GetSessionsArgs {
            query: q.map(str::to_string),
            filter: Some(filter.to_string()),
            ..Default::default()
        };
        assert_eq!(found(&conn, &args(None, "any_feedback")), vec!["down", "up"]);
        assert_eq!(found(&conn, &args(Some("parkeren"), "any_feedback")), vec!["down", "up"]);
        // The unrated turn of a rated conversation is not what was rated.
        assert!(found(&conn, &args(Some("open"), "any_feedback")).is_empty());
        // The union of the two thumbs, never more.
        let mut union = found(&conn, &args(None, "neg_feedback"));
        union.extend(found(&conn, &args(None, "pos_feedback")));
        union.sort();
        assert_eq!(found(&conn, &args(None, "any_feedback")), union);
    }

    /// The GAP feedback list is the rated **answers**, each once, with the
    /// worst thumb it got — the rule the Insights feedback card uses.
    #[test]
    fn the_gap_feedback_list_is_the_rated_answers_once_each() {
        let conn = search_conn();
        add(&conn, Turn { log_id: 1, session: "s", user: "parkeren", bot: "acht euro", article_ids: r#"["qa-7"]"#, ..Default::default() });
        add_feedback(&conn, 2, "s", 1, 1);
        add_feedback(&conn, 3, "s", -1, 1);
        add(&conn, Turn { log_id: 4, session: "s", user: "openingstijden", bot: "tien uur", article_ids: r#"["dn-9-2"]"#, ..Default::default() });
        add_feedback(&conn, 5, "s", 1, 4);
        // Never rated: not in the list.
        add(&conn, Turn { log_id: 6, session: "s", user: "hallo", bot: "hoi", ..Default::default() });
        rebuild_session_summary(&conn).expect("summary");

        let read = |from: &str, to: &str| {
            gap_feedback_rows(
                &conn,
                &GapFeedbackArgs { from_utc: from.into(), to_utc: to.into() },
            )
            .expect("feedback rows")
        };
        let res = read("2026-06-01T00:00:00", "2026-06-01T23:59:59");
        let got: Vec<(i64, i64, &str)> = res
            .rows
            .iter()
            .map(|r| (r.log_id, r.score, r.article_ids.as_str()))
            .collect();
        assert_eq!(got, vec![(4, 1, r#"["dn-9-2"]"#), (1, -1, r#"["qa-7"]"#)]);
        assert!(!res.truncated);
        assert!(res.rows.iter().all(|r| r.fixed_at.is_none()));
        // A fixed mark is the answer's, and reads back on this list.
        set_gap_fixed_rows(&conn, &[1], true, None).expect("fixed");
        let res = read("2026-06-01T00:00:00", "2026-06-01T23:59:59");
        let fixed: Vec<(i64, bool)> = res.rows.iter().map(|r| (r.log_id, r.fixed_at.is_some())).collect();
        assert_eq!(fixed, vec![(4, false), (1, true)]);
        assert!(read("2026-06-02T00:00:00", "2026-06-02T23:59:59").rows.is_empty());
        assert!(gap_feedback_rows(
            &conn,
            &GapFeedbackArgs { from_utc: "yesterday".into(), to_utc: "today".into() },
        )
        .is_err());
    }

    /// The GenAI list is the GenAI pill's rows, with the thumb each got.
    #[test]
    fn the_gap_genai_list_is_the_genai_answers_with_their_rating() {
        let conn = search_conn();
        add(&conn, Turn { log_id: 1, session: "s", user: "drukte morgen", bot: "rustig", ..Default::default() });
        add(&conn, Turn { log_id: 2, session: "s", user: "showtijden", bot: "om 19.15", ..Default::default() });
        add(&conn, Turn { log_id: 3, session: "s", user: "parkeren", bot: "acht euro", ..Default::default() });
        conn.execute_batch(
            "UPDATE interactions SET main_interaction_type = 'GenerativeAI', \
                    all_interaction_types = '[\"GenerativeAI\"]' WHERE log_id = 1; \
             UPDATE interactions SET all_interaction_types = '[\"QA\",\"GenerativeAI\"]' \
             WHERE log_id = 2;",
        )
        .expect("mark genai");
        add_feedback(&conn, 4, "s", -1, 1);
        rebuild_session_summary(&conn).expect("summary");

        let res = gap_genai_rows(
            &conn,
            &GapFeedbackArgs { from_utc: "2026-06-01T00:00:00".into(), to_utc: "2026-06-01T23:59:59".into() },
        )
        .expect("genai rows");
        let got: Vec<(i64, Option<i64>)> = res.rows.iter().map(|r| (r.log_id, r.score)).collect();
        // Log 3 is plain QA; the feedback row is not a question at all.
        assert_eq!(got, vec![(2, None), (1, Some(-1))]);
    }

    /// "Thumbs-down on Dialog X" is about what the Dialog *answered*. A row
    /// that dropped out of a Dialog still carries its path, but the answer
    /// on it — the one that was rated — is an Article; on a real database
    /// that was 230 of 502 thumbs-down, all of them counted against a Dialog
    /// the person had already left. Without the pill the path still counts:
    /// "conversations that walked through X" is a question worth asking.
    #[test]
    fn a_feedback_search_on_a_dialog_matches_what_the_dialog_answered() {
        let conn = search_conn();
        // Left dialog 6022 by asking something an Article answered, and hated it.
        add(&conn, Turn { log_id: 1, session: "dropped-out", user: "koffie", bot: "onbeperkt koffie", article_ids: r#"["qa-10829"]"#, dialog_paths: r#"{"DropOut" : "6022:11404"}"#, ..Default::default() });
        add_feedback(&conn, 2, "dropped-out", -1, 1);
        // Rated an answer the Dialog itself gave.
        add(&conn, Turn { log_id: 3, session: "answered", user: "restant", bot: "betaal hier", article_ids: r#"["dn-6022-691"]"#, dialog_paths: r#"{"EndedOrInProgress" : "6022:688/691!"}"#, ..Default::default() });
        add_feedback(&conn, 4, "answered", -1, 3);
        rebuild_session_summary(&conn).expect("summary");

        let args = |q: &str, filter: &str| GetSessionsArgs {
            query: Some(q.to_string()),
            filter: Some(filter.to_string()),
            ..Default::default()
        };
        assert_eq!(found(&conn, &args("dn-6022", "neg_feedback")), vec!["answered"]);
        assert_eq!(found(&conn, &args("dn-6022-691", "neg_feedback")), vec!["answered"]);
        // The Article is what "dropped-out" rated.
        assert_eq!(found(&conn, &args("qa-10829", "neg_feedback")), vec!["dropped-out"]);
        // Without a feedback filter, walking through still counts.
        assert_eq!(found(&conn, &args("dn-6022", "all")), vec!["answered", "dropped-out"]);
    }

    /// Metadata belongs to one answer, so under a feedback filter a `meta:`
    /// chip asks whether the *rated* answer carried it — not whether some
    /// other answer in a conversation with a thumbs-down somewhere did.
    #[test]
    fn a_feedback_search_on_metadata_matches_the_rated_answer_only() {
        let conn = search_conn();
        let meta = |log_id: i64, session: &str, json: &str| {
            conn.execute(
                "UPDATE interactions SET output_metadata = ?2 WHERE log_id = ?1",
                params![log_id, json],
            )
            .expect("set metadata");
            for (name, value) in metadata_index_rows(json) {
                conn.execute(
                    "INSERT OR IGNORE INTO metadata_index(name, value, session_uuid) VALUES (?1, ?2, ?3)",
                    params![name, value, session],
                )
                .expect("index metadata");
            }
        };
        // The parking answer was rated down.
        add(&conn, Turn { log_id: 1, session: "rated-parking", user: "parkeren", bot: "acht euro", ..Default::default() });
        meta(1, "rated-parking", r#"[{"key":"topic","value":"Parking"}]"#);
        add_feedback(&conn, 2, "rated-parking", -1, 1);
        // Parking came up, but the answer rated down was about tickets.
        add(&conn, Turn { log_id: 3, session: "rated-else", user: "parkeren", bot: "acht euro", ..Default::default() });
        meta(3, "rated-else", r#"[{"key":"topic","value":"parking"}]"#);
        add(&conn, Turn { log_id: 4, session: "rated-else", user: "tickets", bot: "online", ..Default::default() });
        meta(4, "rated-else", r#"[{"key":"topic","value":"tickets"}]"#);
        add_feedback(&conn, 5, "rated-else", -1, 4);
        rebuild_session_summary(&conn).expect("summary");

        let args = |q: &str, filter: &str| GetSessionsArgs {
            query: Some(q.to_string()),
            filter: Some(filter.to_string()),
            ..Default::default()
        };
        // Case-folded like every other tag comparison.
        assert_eq!(found(&conn, &args(r#"meta:"topic"="parking""#, "neg_feedback")), vec!["rated-parking"]);
        assert_eq!(found(&conn, &args(r#"meta:"topic"="tickets""#, "neg_feedback")), vec!["rated-else"]);
        assert_eq!(found(&conn, &args(r#"meta:"topic""#, "neg_feedback")), vec!["rated-else", "rated-parking"]);
        // Combined with text, both have to be about the rated answer.
        assert_eq!(found(&conn, &args(r#"parkeren AND meta:"topic"="parking""#, "neg_feedback")), vec!["rated-parking"]);
        // Without the pill it is still the conversation-level tag it always was.
        assert_eq!(found(&conn, &args(r#"meta:"topic"="parking""#, "all")), vec!["rated-else", "rated-parking"]);

        // And the matching turn is the rated answer, so Insights and the AI
        // export point at it rather than at every turn.
        let fq = build_session_filter_query(&conn, &args(r#"meta:"topic"="parking""#, "neg_feedback"))
            .expect("build");
        assert!(fq.match_rows.is_some(), "a row-level meta leaf singles out the rated turn");
        // A context chip cannot, but the pill still does.
        let fq = build_session_filter_query(&conn, &args(r#"ctx:"k"="v""#, "neg_feedback"))
            .expect("build");
        assert_eq!(
            fq.match_rows.as_deref(),
            Some("SELECT session_uuid, match_log_id FROM feedback_origins")
        );
    }

    /// The hang. `feedback_origins` is a constant relation, but SQLite is free
    /// to inline a CTE — and with a search term it did, recomputing the whole
    /// thing (JSON-parsing scalar function and correlated subquery included)
    /// once per row the search matched. Joining to it was just as bad from the
    /// other side: a full `SCAN fo` per matching row.
    ///
    /// Measured on a 120k-row database, a term matching every row: the query
    /// never finished at all, then 3.6 s once materialized, then 31 ms once the
    /// join became an `IN`. Asserting the plan rather than a duration because a
    /// timing threshold in a test is a flake waiting to happen.
    #[test]
    fn a_feedback_search_never_re_derives_its_origins_per_row() {
        let conn = search_conn();
        add(&conn, Turn { log_id: 1, session: "s", user: "en parkeren", bot: "parkeren kost acht euro", ..Default::default() });
        add_feedback(&conn, 2, "s", -1, 1);
        rebuild_session_summary(&conn).expect("summary");

        let plan = plan_for(
            &conn,
            &GetSessionsArgs {
                query: Some("parkeren".to_string()),
                filter: Some("neg_feedback".to_string()),
                ..Default::default()
            },
        );
        assert!(
            plan.contains("MATERIALIZE feedback_origins"),
            "feedback_origins must be evaluated once, not inlined into the search loop:\n{plan}"
        );
        // Guards the other half against reintroduction: the `fo` alias only
        // exists if the `IN` goes back to being a JOIN, and a scan of it is
        // what made the materialized version still take 3.6 s.
        assert!(
            !plan.contains("SCAN fo"),
            "the origins must be probed, never scanned per matching row:\n{plan}"
        );
    }

    /// With no column filter at all, an unscoped search also matched the two id
    /// columns in the index — so a plain number found conversations by their
    /// dialog path rather than by anything anyone said.
    #[test]
    fn an_unscoped_search_still_leaves_the_id_columns_alone() {
        let conn = search_conn();
        add(&conn, Turn { log_id: 1, session: "only-in-path", user: "hallo", bot: "hoi", article_ids: r#"["dn-6391-4"]"#, dialog_paths: r#"{"EndedOrInProgress" : "6391:2/15/4"}"#, ..Default::default() });
        add(&conn, Turn { log_id: 2, session: "actually-said", user: "mijn code is 6391", bot: "dank je", ..Default::default() });
        rebuild_session_summary(&conn).expect("summary");

        assert_eq!(found(&conn, &text_args("6391", "both")), vec!["actually-said"]);
        // …and the way to ask about the dialog is to say so, which is the whole
        // point of an id leaf sitting in the same field as the text.
        assert_eq!(found(&conn, &text_args("dn-6391", "both")), vec!["only-in-path"]);
        assert_eq!(
            found(&conn, &text_args("6391 OR dn-6391", "both")),
            vec!["actually-said", "only-in-path"]
        );
    }

    /// `www.efteling.nl` as an FTS5 bareword is a *syntax error*, so the search
    /// failed outright; quoting it makes it a phrase, but the tokenizer drops
    /// the dots, so `www efteling nl` would match it too. Both halves matter.
    #[test]
    fn a_term_with_punctuation_searches_and_matches_exactly() {
        let conn = search_conn();
        add(&conn, Turn { log_id: 1, session: "with-dots", user: "kijk op www.efteling.nl", bot: "", ..Default::default() });
        add(&conn, Turn { log_id: 2, session: "without-dots", user: "kijk op www efteling nl", bot: "", ..Default::default() });
        add(&conn, Turn { log_id: 3, session: "priced", user: "kost dat €10,- per stuk", bot: "", ..Default::default() });
        rebuild_session_summary(&conn).expect("summary");

        assert_eq!(found(&conn, &text_args("www.efteling.nl", "user")), vec!["with-dots"]);
        assert_eq!(found(&conn, &text_args("€10,-", "user")), vec!["priced"]);
        // A term the tokenizer cannot represent at all must still search.
        assert_eq!(found(&conn, &text_args("€", "user")), vec!["priced"]);
    }

    /// Punctuation-exactness is per OR group: a row that matched the clean group
    /// must not be held to the other group's exact check, and vice versa.
    #[test]
    fn an_exact_check_only_applies_to_the_group_that_needed_it() {
        let conn = search_conn();
        add(&conn, Turn { log_id: 1, session: "with-dots", user: "zie www.efteling.nl", ..Default::default() });
        add(&conn, Turn { log_id: 2, session: "without-dots", user: "zie www efteling nl", ..Default::default() });
        add(&conn, Turn { log_id: 3, session: "other-group", user: "openingstijden vandaag", ..Default::default() });
        rebuild_session_summary(&conn).expect("summary");

        assert_eq!(
            found(&conn, &text_args("www.efteling.nl | openingstijden", "user")),
            vec!["other-group", "with-dots"]
        );
    }

    /// A `-` is what tells Dialog and Node apart, which is what lets them be one
    /// leaf instead of two pills the user has to choose between.
    #[test]
    fn a_minus_turns_a_dialog_id_into_a_node_id() {
        assert_eq!(IdTarget::parse("dn-6391"), Some(IdTarget::Dialog(6391)));
        assert_eq!(IdTarget::parse("dn-6391-4"), Some(IdTarget::Node(6391, 4)));
        assert_eq!(IdTarget::parse(" dn-6391 - 4 "), Some(IdTarget::Node(6391, 4)));
        assert_eq!(IdTarget::parse("qa-1234"), Some(IdTarget::Article(1234)));
        // An Article never carries a node, so this is a typo, not a node search.
        assert_eq!(IdTarget::parse("qa-1234-5"), None);
        assert_eq!(IdTarget::parse("nonsense"), None);
        // The prefix is mandatory: in a field that also holds text, a bare
        // number is a word someone typed.
        assert_eq!(IdTarget::parse("6391"), None);
        assert_eq!(IdTarget::parse("6391-4"), None);
    }

    /// The old `LIKE '%qa-123%'` matched `qa-1234` too, and `dn-6391-4` matched
    /// `dn-6391-42`. Ids are now compared whole.
    #[test]
    fn an_id_search_matches_the_whole_id_not_a_prefix() {
        let conn = search_conn();
        add(&conn, Turn { log_id: 1, session: "article-123", user: "a", article_ids: r#"["qa-123"]"#, ..Default::default() });
        add(&conn, Turn { log_id: 2, session: "article-1234", user: "b", article_ids: r#"["qa-1234"]"#, ..Default::default() });
        add(&conn, Turn { log_id: 3, session: "node-4", user: "c", article_ids: r#"["dn-6391-4"]"#, dialog_paths: r#"{"EndedOrInProgress" : "6391:2/15/4"}"#, ..Default::default() });
        add(&conn, Turn { log_id: 4, session: "node-42", user: "d", article_ids: r#"["dn-6391-42"]"#, dialog_paths: r#"{"EndedOrInProgress" : "6391:2/42"}"#, ..Default::default() });
        add(&conn, Turn { log_id: 5, session: "other-dialog", user: "e", article_ids: r#"["dn-5803-4"]"#, dialog_paths: r#"{"EndedOrInProgress" : "5803:4"}"#, ..Default::default() });
        rebuild_session_summary(&conn).expect("summary");

        let id_args = |q: &str| GetSessionsArgs {
            query: Some(q.to_string()),
            ..Default::default()
        };

        assert_eq!(found(&conn, &id_args("qa-123")), vec!["article-123"]);
        assert_eq!(found(&conn, &id_args("qa-4")), Vec::<String>::new());
        // A Dialog id finds every conversation that touched the dialog…
        assert_eq!(found(&conn, &id_args("dn-6391")), vec!["node-4", "node-42"]);
        // …and adding the node narrows it to that one node.
        assert_eq!(found(&conn, &id_args("dn-6391-4")), vec!["node-4"]);
        // The node number alone must not pull in a different dialog's node 4.
        assert_eq!(found(&conn, &id_args("dn-5803-4")), vec!["other-dialog"]);
    }

    /// Naming an entity must never re-scan `entity_index` per session.
    ///
    /// A plan, not a duration — a timing threshold in a test is a flake
    /// waiting to happen. But the duration is the whole point: that table
    /// carries no index on `session_uuid`, so the correlated `EXISTS` this
    /// replaced scanned all 81k rows for every candidate session — 23.4 s on a
    /// real 8.4k-session database, against 8 ms for the same rows here.
    #[test]
    fn an_entity_leaf_never_rescans_the_index_per_session() {
        let conn = search_conn();
        let wine = r#"{"entityMatches": [{"name": "WIJN_1", "match": "rood", "entityId": 1, "displayName": "WIJN"}]}"#;
        add(&conn, Turn { log_id: 1, session: "a", user: "een fles rood", recognition_details: wine, ..Default::default() });
        add(&conn, Turn { log_id: 2, session: "b", user: "niets", ..Default::default() });
        rebuild_session_summary(&conn).expect("summary");

        let args = GetSessionsArgs {
            query: Some("entity:wijn".to_string()),
            ..Default::default()
        };
        // Still the right rows — a faster plan that admits the wrong sessions
        // would be worse than the slow one.
        assert_eq!(found(&conn, &args), vec!["a"]);

        let plan = plan_for(&conn, &args);
        // Exactly one pass over the table, driving the search rather than
        // hanging off each candidate session. Counted rather than merely
        // looked for, because "scanned once" is the property and "scanned"
        // is not. Asserted positively, the way the feedback test asserts
        // `MATERIALIZE feedback_origins` — the plan carries an unrelated
        // correlated subquery of its own (the per-page `user_message_preview`
        // lookup), so "no CORRELATED anywhere" would be asserting something
        // else entirely.
        let entity_scans = plan.lines().filter(|l| l.trim() == "SCAN e").count();
        assert_eq!(entity_scans, 1, "one pass over entity_index, no more:\n{plan}");
        // …and the conversations it found are then probed by index, rather
        // than the other way round.
        assert!(
            plan.contains("SEARCH s USING INDEX"),
            "the session table must be probed, not scanned:\n{plan}"
        );
        // `ei` only exists in the correlated spelling this replaced.
        assert!(
            !plan.contains("SCAN ei"),
            "entity_index must never be re-scanned per session:\n{plan}"
        );
    }

    /// Statistics are taken once there is something to measure, and again
    /// only when the conversations have grown fourfold.
    ///
    /// The old gate was "does `sqlite_stat1` exist?", and the `ANALYZE` that
    /// created it ran on the empty database a fresh file opens as — so a new
    /// database never had statistics at all.
    #[test]
    fn planner_statistics_follow_the_databases_size() {
        let conn = search_conn();
        let stat_rows = |conn: &Connection| -> i64 {
            conn.query_row("SELECT COUNT(*) FROM sqlite_stat1 WHERE tbl = 'session_summary'", [], |r| r.get(0))
                .unwrap_or(0)
        };
        // Empty: nothing to measure, and nothing that would stop a later run.
        assert!(!refresh_planner_stats(&conn, NO_MIGRATION_PROGRESS));
        let mut log_id = 0;
        let mut sessions = |conn: &Connection, n: usize| {
            for _ in 0..n {
                log_id += 1;
                add(conn, Turn { log_id, session: &format!("s{log_id}"), user: "hallo", ..Default::default() });
            }
            rebuild_session_summary(conn).expect("summary");
        };
        sessions(&conn, 10);
        assert!(refresh_planner_stats(&conn, NO_MIGRATION_PROGRESS), "first rows: measured");
        assert!(stat_rows(&conn) > 0, "and the statistics are really there");
        assert!(!refresh_planner_stats(&conn, NO_MIGRATION_PROGRESS), "unchanged: not again");
        sessions(&conn, 25);
        assert!(!refresh_planner_stats(&conn, NO_MIGRATION_PROGRESS), "3.5×: not yet");
        sessions(&conn, 10);
        assert!(refresh_planner_stats(&conn, NO_MIGRATION_PROGRESS), "4.5×: again");
    }

    /// Every leaf drives its own search, and only then looks up the
    /// conversations — on a database without planner statistics too.
    ///
    /// Without statistics, and with a date range, SQLite drove from the
    /// conversations in range and re-ran the leaf for each: every entity row
    /// in the span, or the whole FTS match, once per conversation. A test
    /// database has no statistics, which is exactly the state a database
    /// created since v0.27.2 searched in. Asserted on the plan, as the other
    /// plan tests are: the leaf's table must come before the conversations'.
    #[test]
    fn a_leaf_drives_its_search_even_without_statistics() {
        let conn = search_conn();
        let wine = r#"{"entityMatches": [{"name": "WIJN_1", "match": "rood", "entityId": 1, "displayName": "WIJN"}]}"#;
        add(&conn, Turn { log_id: 1, session: "a", user: "een fles rood", recognition_details: wine, dialog_paths: r#"{"Started" : "6391:2"}"#, ..Default::default() });
        add(&conn, Turn { log_id: 2, session: "b", user: "parkeren", ..Default::default() });
        rebuild_session_summary(&conn).expect("summary");
        let has_stats: bool = conn
            .query_row("SELECT COUNT(*) FROM sqlite_master WHERE name = 'sqlite_stat1'", [], |r| r.get::<_, i64>(0))
            .map(|n| n > 0)
            .unwrap();
        assert!(!has_stats, "this test is about a database without statistics");

        for (q, leaf_table, want) in [
            ("entity:wijn", "SEARCH e ", vec!["a"]),
            ("dn-6391", "interactions_fts", vec!["a"]),
            ("parkeren", "interactions_fts", vec!["b"]),
            ("entity:wijn OR parkeren", "SEARCH e ", vec!["a", "b"]),
        ] {
            for filter in ["all", "genai", "zero_recog"] {
                let args = GetSessionsArgs {
                    query: Some(q.to_string()),
                    filter: Some(filter.to_string()),
                    query_scope: Some("user".to_string()),
                    date_from: Some("2026-05-31T22:00:00".to_string()),
                    date_to: Some("2026-06-01T21:59:59".to_string()),
                    ..Default::default()
                };
                if filter == "all" {
                    assert_eq!(found(&conn, &args), want, "{q}");
                }
                let plan = plan_for(&conn, &args);
                let lines: Vec<&str> = plan.lines().map(str::trim).collect();
                let leaf = lines.iter().position(|l| l.contains(leaf_table));
                let session = lines
                    .iter()
                    .position(|l| l.starts_with("SEARCH s ") || l.starts_with("SCAN s"));
                let (Some(leaf), Some(session)) = (leaf, session) else {
                    panic!("{q} / {filter}: expected both the leaf and the conversations in:\n{plan}");
                };
                assert!(
                    leaf < session,
                    "{q} / {filter}: the conversations drive the leaf, so it runs once per conversation:\n{plan}"
                );
            }
        }
    }

    /// An id token spells its own kind, so one query can name an Article and a
    /// Dialog at once — which the old "Search by:" pill could not express.
    #[test]
    fn a_prefixed_id_names_its_own_kind() {
        assert_eq!(IdTarget::parse("qa-1418"), Some(IdTarget::Article(1418)));
        assert_eq!(IdTarget::parse("dn-6391"), Some(IdTarget::Dialog(6391)));
        assert_eq!(IdTarget::parse("dn-6391-4"), Some(IdTarget::Node(6391, 4)));
        assert_eq!(IdTarget::parse("QA-1418"), Some(IdTarget::Article(1418)));
        // `qa-` carries no node, so this stays a typo rather than becoming one.
        assert_eq!(IdTarget::parse("qa-1418-2"), None);
        assert_eq!(IdTarget::parse("dn-"), None);
        // A prefix that lands mid-character must not panic.
        assert_eq!(IdTarget::parse("qé"), None);
    }

    /// Reading order is evaluation order. There is no precedence to learn, so
    /// what someone builds left to right in a row of chips is what they get.
    #[test]
    fn the_expression_reads_left_to_right() {
        let txt = |s: &str| SearchExpr::Text(s.to_string());
        // `qa-1 OR qa-2 AND boos` is `(qa-1 OR qa-2) AND boos`, not SQL's
        // `qa-1 OR (qa-2 AND boos)`.
        assert_eq!(
            parse_search_expr("qa-1 OR qa-2 AND boos", false),
            Some(SearchExpr::And(vec![
                SearchExpr::Or(vec![
                    SearchExpr::Id(IdTarget::Article(1)),
                    SearchExpr::Id(IdTarget::Article(2)),
                ]),
                txt("boos"),
            ]))
        );
        // A run of one operator folds into a single n-ary node, so three
        // Articles are one UNION ALL rather than two nested ones.
        assert_eq!(
            parse_search_expr("qa-1 OR qa-2 OR qa-3", false),
            Some(SearchExpr::Or(vec![
                SearchExpr::Id(IdTarget::Article(1)),
                SearchExpr::Id(IdTarget::Article(2)),
                SearchExpr::Id(IdTarget::Article(3)),
            ]))
        );
        // Parentheses are the way to say the other thing.
        assert_eq!(
            parse_search_expr("boos AND (qa-1 OR qa-2)", false),
            Some(SearchExpr::And(vec![
                txt("boos"),
                SearchExpr::Or(vec![
                    SearchExpr::Id(IdTarget::Article(1)),
                    SearchExpr::Id(IdTarget::Article(2)),
                ]),
            ]))
        );
    }

    /// The exact JSON `buildConvSessionArgs` sends, deserialised.
    ///
    /// `GetSessionsArgs` just lost four fields, and the renderer stopped
    /// sending them in the same change. Nothing on either side would notice if
    /// one half had been missed — serde ignores unknown keys and fills a
    /// missing `Option` with `None`, so a mismatch is a silently wrong search
    /// rather than an error. This is the shape of the object the field builds,
    /// copied from `buildConvSessionArgs`.
    #[test]
    fn the_renderer_sends_the_args_this_struct_still_has() {
        let payload = serde_json::json!({
            "page": 1,
            "filter": "all",
            "query": "( qa-1418 OR dn-1604 ) AND entity:camper AND NOT veel te duur",
            "queryRegex": false,
            "queryScope": "user",
            "queryEntities": true,
            "dateFrom": "2026-07-01T00:00:00",
            "dateTo": "2026-07-31T23:59:59",
            "contextFilters": [{"name": "escalationGroup", "value": "__any__"}],
            "metadataFilters": null,
            "lowRecogThreshold": 60,
        });
        let args: GetSessionsArgs =
            serde_json::from_value(payload).expect("the renderer's args must deserialise");
        assert_eq!(args.page, Some(1));
        assert_eq!(
            args.query.as_deref(),
            Some("( qa-1418 OR dn-1604 ) AND entity:camper AND NOT veel te duur")
        );
        assert_eq!(args.query_scope.as_deref(), Some("user"));
        assert_eq!(args.query_entities, Some(true));
        assert_eq!(args.query_regex, Some(false));
        assert_eq!(args.low_recog_threshold, Some(60));
        assert_eq!(args.context_filters.as_ref().map(|c| c.len()), Some(1));
        // …and the whole thing resolves to the expression it spells out.
        let conn = search_conn();
        rebuild_session_summary(&conn).expect("summary");
        let fq = build_session_filter_query(&conn, &args).expect("build");
        assert_eq!(fq.search_mode, "expr");
    }

    /// The exact strings `convExprToQuery` writes, read back.
    ///
    /// The renderer serialises with **explicit brackets** even though its model
    /// is flat, so the string in the Insights chip and in an AI export says what
    /// it means without the reader knowing the left-to-right rule. These are
    /// copied from that serialiser's own tests: the two halves of one grammar
    /// live in two languages with no module boundary between them, so the only
    /// thing keeping them honest is a fixture they both quote.
    #[test]
    fn the_renderer_and_this_parser_read_the_same_strings() {
        let txt = |s: &str| SearchExpr::Text(s.to_string());
        let ent = |s: &str| SearchExpr::Entity(s.to_string());
        assert_eq!(parse_search_expr("parkeren tarief", false), Some(txt("parkeren tarief")));
        assert_eq!(
            parse_search_expr("boos AND entity:camper", false),
            Some(SearchExpr::And(vec![txt("boos"), ent("camper")]))
        );
        assert_eq!(
            parse_search_expr("dn-2 AND NOT duur", false),
            Some(SearchExpr::And(vec![
                SearchExpr::Id(IdTarget::Dialog(2)),
                SearchExpr::Not(Box::new(txt("duur"))),
            ]))
        );
        assert_eq!(
            parse_search_expr("( qa-1418 OR dn-1604 ) AND entity:camper AND NOT veel te duur", false),
            Some(SearchExpr::And(vec![
                SearchExpr::Or(vec![
                    SearchExpr::Id(IdTarget::Article(1418)),
                    SearchExpr::Id(IdTarget::Dialog(1604)),
                ]),
                ent("camper"),
                SearchExpr::Not(Box::new(txt("veel te duur"))),
            ]))
        );
        assert_eq!(
            parse_search_expr("NOT parkeren AND ( qa-1 OR qa-2 )", false),
            Some(SearchExpr::And(vec![
                SearchExpr::Not(Box::new(txt("parkeren"))),
                SearchExpr::Or(vec![
                    SearchExpr::Id(IdTarget::Article(1)),
                    SearchExpr::Id(IdTarget::Article(2)),
                ]),
            ]))
        );
        // A text chip carrying grammar is quoted on the way out, and comes back
        // as the text it was.
        assert_eq!(
            parse_search_expr(r#""AND" "dn-6391" ok"#, false),
            Some(txt(r#""AND" "dn-6391" ok"#))
        );
        assert_eq!(
            parse_search_expr(r#"entity:"polles keuken" OR dn-6391-4"#, false),
            Some(SearchExpr::Or(vec![
                ent("polles keuken"),
                SearchExpr::Id(IdTarget::Node(6391, 4)),
            ]))
        );
        // An empty group the field was still building is nothing, not an error.
        assert_eq!(parse_search_expr("parkeren AND ( )", false), Some(txt("parkeren")));
    }

    /// A plain sentence must survive the grammar untouched — it is by far the
    /// most common thing anyone types into this field.
    #[test]
    fn plain_text_is_one_leaf() {
        let one = |s: &str| Some(SearchExpr::Text(s.to_string()));
        assert_eq!(parse_search_expr("parkeren tarief", false), one("parkeren tarief"));
        // The older term grammar lives *inside* a leaf, a layer below the
        // operators, so `|` and quotes still mean what they always did.
        assert_eq!(parse_search_expr("a b | c d", false), one("a b | c d"));
        assert_eq!(parse_search_expr(r#"kaart "op zondag""#, false), one(r#"kaart "op zondag""#));
        // Keywords are upper-case only: `and` is a word in both languages this
        // app sees, and lower-casing the rule would eat half of this sentence.
        assert_eq!(parse_search_expr("brood and boter", false), one("brood and boter"));
        // Quoting escapes anything, in both directions.
        assert_eq!(parse_search_expr(r#""AND""#, false), one(r#""AND""#));
        assert_eq!(parse_search_expr(r#""dn-6391""#, false), one(r#""dn-6391""#));
        assert_eq!(parse_search_expr("   ", false), None);
    }

    /// An entity is named rather than guessed at, so `camper` the word and
    /// `entity:camper` the recognizer's label stay two different questions.
    #[test]
    fn an_entity_token_names_itself() {
        assert_eq!(
            parse_search_expr("entity:camper", false),
            Some(SearchExpr::Entity("camper".to_string()))
        );
        // A name with a space needs the quotes, and keeps them out of the name.
        assert_eq!(
            parse_search_expr(r#"entity:"polles keuken""#, false),
            Some(SearchExpr::Entity("polles keuken".to_string()))
        );
        assert_eq!(
            parse_search_expr("Entity:CAMPER", false),
            Some(SearchExpr::Entity("camper".to_string()))
        );
        // Quoted whole, it is text again.
        assert_eq!(
            parse_search_expr(r#""entity:camper""#, false),
            Some(SearchExpr::Text(r#""entity:camper""#.to_string()))
        );
    }

    /// With five chips up, one typo must not silently turn the other four off
    /// — the same reason the id parser dropped a bad segment rather than
    /// failing the query. The renderer warns; the backend still answers.
    #[test]
    fn a_malformed_expression_is_read_as_generously_as_possible() {
        let txt = |s: &str| SearchExpr::Text(s.to_string());
        // A dangling operator is dropped.
        assert_eq!(parse_search_expr("boos AND", false), Some(txt("boos")));
        assert_eq!(parse_search_expr("AND boos", false), Some(txt("boos")));
        // An unclosed group closes at the end, a stray closer is ignored.
        assert_eq!(
            parse_search_expr("(boos OR blij", false),
            Some(SearchExpr::Or(vec![txt("boos"), txt("blij")]))
        );
        assert_eq!(parse_search_expr("boos)", false), Some(txt("boos")));
        // An empty group is nothing at all rather than an error.
        assert_eq!(parse_search_expr("()", false), None);
        // Two operands with no operator between them join with AND, the same
        // default the operator chip takes.
        assert_eq!(
            parse_search_expr("qa-1 dn-2", false),
            Some(SearchExpr::And(vec![
                SearchExpr::Id(IdTarget::Article(1)),
                SearchExpr::Id(IdTarget::Dialog(2)),
            ]))
        );
        // Double negation is someone undoing themselves, not a query.
        assert_eq!(parse_search_expr("NOT NOT boos", false), Some(txt("boos")));
    }

    /// Several bubbles are the union of each on its own — and the whole-id
    /// exactness the single-target search has must survive the UNION.
    #[test]
    fn several_id_bubbles_or_together() {
        let conn = search_conn();
        add(&conn, Turn { log_id: 1, session: "article-123", user: "a", article_ids: r#"["qa-123"]"#, ..Default::default() });
        add(&conn, Turn { log_id: 2, session: "article-1234", user: "b", article_ids: r#"["qa-1234"]"#, ..Default::default() });
        add(&conn, Turn { log_id: 3, session: "dialog-6391", user: "c", article_ids: r#"["dn-6391-4"]"#, dialog_paths: r#"{"EndedOrInProgress" : "6391:2/15/4"}"#, ..Default::default() });
        add(&conn, Turn { log_id: 4, session: "untouched", user: "d", ..Default::default() });
        rebuild_session_summary(&conn).expect("summary");

        let ids = |q: &str| GetSessionsArgs {
            query: Some(q.to_string()),
            ..Default::default()
        };

        assert_eq!(found(&conn, &ids("qa-123")), vec!["article-123"]);
        assert_eq!(found(&conn, &ids("dn-6391")), vec!["dialog-6391"]);
        // The union, and nothing else — `qa-1234` is still not `qa-123`.
        assert_eq!(
            found(&conn, &ids("qa-123 OR dn-6391")),
            vec!["article-123", "dialog-6391"]
        );
        // Every leaf gets its own matcher: `create_scalar_function` keys on
        // (name, arity), so with one closure per query the last target would
        // have decided for all of them and this would have returned
        // `dialog-6391` three times over.
        assert_eq!(
            found(&conn, &ids("qa-123 OR qa-1234 OR dn-6391")),
            vec!["article-123", "article-1234", "dialog-6391"]
        );
    }

    /// The reason the operators exist: an id and a word used to live on
    /// opposite sides of a join and could never meet in one search.
    ///
    /// AND is **conversation-level**. "Conversations that walked through the
    /// parking Dialog and where someone was angry" is the question people ask;
    /// requiring both in the same interaction would answer a much rarer one and
    /// return almost nothing. Several words inside one text leaf keep their old
    /// meaning — one message holding all of them — because that is a term, not
    /// two searches.
    #[test]
    fn a_dialog_and_a_word_need_not_share_a_turn() {
        let conn = search_conn();
        // The dialog is walked in turn 1; the complaint comes two turns later.
        add(&conn, Turn { log_id: 1, session: "both", user: "waar parkeer ik", bot: "hier", article_ids: r#"["dn-6391-4"]"#, dialog_paths: r#"{"EndedOrInProgress" : "6391:2/15/4"}"#, ..Default::default() });
        add(&conn, Turn { log_id: 2, session: "both", user: "ik ben boos", bot: "sorry", ..Default::default() });
        add(&conn, Turn { log_id: 3, session: "dialog-only", user: "waar parkeer ik", bot: "hier", article_ids: r#"["dn-6391-4"]"#, dialog_paths: r#"{"EndedOrInProgress" : "6391:2/15/4"}"#, ..Default::default() });
        add(&conn, Turn { log_id: 4, session: "word-only", user: "ik ben boos", bot: "sorry", ..Default::default() });
        rebuild_session_summary(&conn).expect("summary");

        let q = |s: &str| GetSessionsArgs {
            query: Some(s.to_string()),
            query_scope: Some("user".to_string()),
            ..Default::default()
        };
        assert_eq!(found(&conn, &q("dn-6391")), vec!["both", "dialog-only"]);
        assert_eq!(found(&conn, &q("boos")), vec!["both", "word-only"]);
        // Both, in different turns.
        assert_eq!(found(&conn, &q("dn-6391 AND boos")), vec!["both"]);
        assert_eq!(
            found(&conn, &q("dn-6391 OR boos")),
            vec!["both", "dialog-only", "word-only"]
        );
    }

    /// One OR across all three kinds — an Article, an entity and a word — which
    /// is the shape that was inexpressible before: ids lived in a `UNION ALL`
    /// of match SELECTs and entities in `base_conditions`, on the far side of
    /// the join that ANDs them.
    #[test]
    fn an_or_crosses_what_used_to_be_two_searches() {
        let conn = search_conn();
        let wine = r#"{"entityMatches": [{"name": "WIJN_1", "match": "rood", "entityId": 1, "displayName": "WIJN"}]}"#;
        add(&conn, Turn { log_id: 1, session: "article", user: "iets", bot: "ok", article_ids: r#"["qa-1418"]"#, ..Default::default() });
        add(&conn, Turn { log_id: 2, session: "entity", user: "een fles rood", bot: "nee", recognition_details: wine, ..Default::default() });
        add(&conn, Turn { log_id: 3, session: "word", user: "openingstijden", bot: "negen uur", ..Default::default() });
        add(&conn, Turn { log_id: 4, session: "none", user: "dag", bot: "dag", ..Default::default() });
        rebuild_session_summary(&conn).expect("summary");

        let args = GetSessionsArgs {
            query: Some("qa-1418 OR entity:wijn OR openingstijden".to_string()),
            query_scope: Some("user".to_string()),
            ..Default::default()
        };
        assert_eq!(found(&conn, &args), vec!["article", "entity", "word"]);
    }

    /// Reading order is evaluation order, so a group is the only thing that
    /// changes the answer — and it has to actually change it.
    #[test]
    fn a_group_overrides_left_to_right() {
        let conn = search_conn();
        add(&conn, Turn { log_id: 1, session: "a-and-b", user: "alpha bravo", bot: "x", ..Default::default() });
        add(&conn, Turn { log_id: 2, session: "c-only", user: "charlie", bot: "x", ..Default::default() });
        add(&conn, Turn { log_id: 3, session: "a-only", user: "alpha", bot: "x", ..Default::default() });
        rebuild_session_summary(&conn).expect("summary");

        let q = |s: &str| GetSessionsArgs {
            query: Some(s.to_string()),
            query_scope: Some("user".to_string()),
            ..Default::default()
        };
        // Left to right: (alpha AND bravo) OR charlie.
        assert_eq!(found(&conn, &q("alpha AND bravo OR charlie")), vec!["a-and-b", "c-only"]);
        // Grouped: alpha AND (bravo OR charlie).
        assert_eq!(found(&conn, &q("alpha AND (bravo OR charlie)")), vec!["a-and-b"]);
    }

    /// Exclusion removes the whole conversation, not the turn — the mirror of
    /// AND being conversation-level. "Conversations about parking that never
    /// mention the price" is meaningless read turn by turn.
    #[test]
    fn an_excluded_term_removes_the_conversation_not_the_turn() {
        let conn = search_conn();
        add(&conn, Turn { log_id: 1, session: "clean", user: "waar parkeer ik", bot: "hier", ..Default::default() });
        add(&conn, Turn { log_id: 2, session: "grumpy", user: "waar parkeer ik", bot: "hier", ..Default::default() });
        add(&conn, Turn { log_id: 3, session: "grumpy", user: "veel te duur", bot: "sorry", ..Default::default() });
        add(&conn, Turn { log_id: 4, session: "elsewhere", user: "veel te duur", bot: "sorry", ..Default::default() });
        rebuild_session_summary(&conn).expect("summary");

        let q = |s: &str| GetSessionsArgs {
            query: Some(s.to_string()),
            query_scope: Some("user".to_string()),
            ..Default::default()
        };
        assert_eq!(found(&conn, &q("parkeer")), vec!["clean", "grumpy"]);
        assert_eq!(found(&conn, &q("parkeer AND NOT duur")), vec!["clean"]);
        // `NOT` between two terms means `AND NOT`, which is the only thing it
        // can mean there.
        assert_eq!(found(&conn, &q("parkeer NOT duur")), vec!["clean"]);
    }

    /// A search with nothing positive in it still has to mean something: every
    /// conversation the other filters admit, minus the ones it matched.
    ///
    /// And it must not claim to have found *turns*. No interaction is the
    /// reason a conversation lacks a word, so `match_rows` is `None` — Insights
    /// would otherwise read "zero matching interactions" where the truth is
    /// "nothing singled any of them out".
    #[test]
    fn a_negative_only_search_is_the_complement() {
        let conn = search_conn();
        add(&conn, Turn { log_id: 1, session: "says-it", user: "duur", bot: "x", ..Default::default() });
        add(&conn, Turn { log_id: 2, session: "quiet", user: "hallo", bot: "x", ..Default::default() });
        rebuild_session_summary(&conn).expect("summary");

        let args = GetSessionsArgs {
            query: Some("NOT duur".to_string()),
            query_scope: Some("user".to_string()),
            ..Default::default()
        };
        assert_eq!(found(&conn, &args), vec!["quiet"]);

        let fq = build_session_filter_query(&conn, &args).expect("build");
        assert!(
            fq.match_rows.is_none(),
            "a negation points at no turn, so nothing may claim it does"
        );
    }

    /// `create_scalar_function` keys on **(name, arity)**, so one closure per
    /// leaf silently overwrites its predecessor and every leaf ends up
    /// searching for the last one. `cai_id_hit` learned this; `cai_regexp` had
    /// the same shape and inherits the fix.
    #[test]
    fn two_regex_leaves_do_not_collide() {
        let conn = search_conn();
        add(&conn, Turn { log_id: 1, session: "boos", user: "ik ben boos", bot: "x", ..Default::default() });
        add(&conn, Turn { log_id: 2, session: "blij", user: "ik ben blij", bot: "x", ..Default::default() });
        add(&conn, Turn { log_id: 3, session: "both", user: "eerst boos", bot: "x", ..Default::default() });
        add(&conn, Turn { log_id: 4, session: "both", user: "nu blij", bot: "x", ..Default::default() });
        rebuild_session_summary(&conn).expect("summary");

        let q = |s: &str| GetSessionsArgs {
            query: Some(s.to_string()),
            query_regex: Some(true),
            query_scope: Some("user".to_string()),
            ..Default::default()
        };
        // With one shared closure both legs would have matched `bl.j` and this
        // would have returned `blij` and `both`.
        assert_eq!(found(&conn, &q("bo+s AND bl.j")), vec!["both"]);
        assert_eq!(found(&conn, &q("bo+s OR bl.j")), vec!["blij", "boos", "both"]);
        // Under `.*` the brackets belong to the pattern, not to the grammar —
        // otherwise this would have become two unrelated searches.
        assert_eq!(found(&conn, &q("(boos|blij)")), vec!["blij", "boos", "both"]);
    }

    /// A conjunct is read twice — once for its rows, once to intersect on — and
    /// an inlined CTE would re-run its FTS match per row of the other side.
    ///
    /// That is the same n × m shape that made `feedback_origins` unfinishable,
    /// which is why this asserts the plan rather than a duration: a timing
    /// threshold in a test is a flake waiting to happen.
    #[test]
    fn a_conjunct_is_never_recomputed_per_row() {
        let conn = search_conn();
        add(&conn, Turn { log_id: 1, session: "both", user: "alpha", bot: "x", ..Default::default() });
        add(&conn, Turn { log_id: 2, session: "both", user: "bravo", bot: "x", ..Default::default() });
        rebuild_session_summary(&conn).expect("summary");

        let args = GetSessionsArgs {
            query: Some("alpha AND bravo".to_string()),
            query_scope: Some("user".to_string()),
            ..Default::default()
        };
        assert_eq!(found(&conn, &args), vec!["both"]);
        let plan = plan_for(&conn, &args);
        assert!(
            plan.contains("MATERIALIZE search_n0") && plan.contains("MATERIALIZE search_n1"),
            "each conjunct must be built once, not per row of the other:\n{plan}"
        );
    }

    /// A date range bounds the ids a search reads (`date_span`), and the bound
    /// has to come from the conversations it admits rather than from the
    /// range: a conversation that began before the range is in it, and a word
    /// it said before the range began still finds it — as it did before the
    /// bound existed. One that ended before the range is still left out.
    #[test]
    fn a_date_range_still_finds_what_a_conversation_said_before_it() {
        let conn = search_conn();
        let entity = r#"{"entityMatches":[{"name":"PARKING","displayName":"parking","matched":"parkeren","entityId":7}]}"#;
        // "long" said the word on 1 June and was still going on 3 June.
        add(&conn, Turn { log_id: 10, session: "long", user: "parkeren", bot: "x", recognition_details: entity, ..Default::default() });
        add(&conn, Turn { log_id: 30, session: "long", user: "bedankt", bot: "x", ..Default::default() });
        // "early" said it on 1 June and was done that day.
        add(&conn, Turn { log_id: 11, session: "early", user: "parkeren", bot: "x", recognition_details: entity, ..Default::default() });
        // "late" lies wholly inside the range and never says it.
        add(&conn, Turn { log_id: 31, session: "late", user: "hallo", bot: "x", ..Default::default() });
        conn.execute_batch(
            "UPDATE interactions SET timestamp_start = '2026-06-03T10:00:00', \
                    timestamp_end = '2026-06-03T10:00:00' WHERE log_id IN (30, 31);",
        )
        .expect("date the later turns");
        rebuild_session_summary(&conn).expect("summary");

        let in_range = |q: &str| GetSessionsArgs {
            query: Some(q.to_string()),
            query_scope: Some("user".to_string()),
            date_from: Some("2026-06-03T00:00:00".to_string()),
            date_to: Some("2026-06-03T23:59:59".to_string()),
            ..Default::default()
        };
        assert_eq!(found(&conn, &in_range("parkeren")), vec!["long"], "text");
        assert_eq!(found(&conn, &in_range("entity:parking")), vec!["long"], "entity");
        assert_eq!(found(&conn, &in_range("NOT parkeren")), vec!["late"], "negation");
        // The bounds are in the SQL, not merely implied by the result.
        let fq = build_session_filter_query(&conn, &in_range("parkeren")).expect("build");
        assert!(fq.search_cte.contains("interactions_fts.rowid BETWEEN"), "{}", fq.search_cte);

        // A range nothing overlaps is empty, and still a valid statement.
        let none = GetSessionsArgs {
            date_from: Some("2027-01-01T00:00:00".to_string()),
            date_to: Some("2027-01-01T23:59:59".to_string()),
            ..in_range("parkeren")
        };
        assert!(found(&conn, &none).is_empty());
        let no_query = GetSessionsArgs { query: None, ..none };
        assert!(found(&conn, &no_query).is_empty());
    }

    /// Every match is mapped to its conversation through `SEARCH_ID_INDEX`
    /// when it exists, never through the wide table row. The planner always
    /// prefers the rowid lookup unless told, so this pins that it is told.
    #[test]
    fn a_text_search_reads_conversations_through_the_id_index() {
        let conn = search_conn();
        add(&conn, Turn { log_id: 1, session: "a", user: "parkeren", bot: "x", ..Default::default() });
        rebuild_session_summary(&conn).expect("summary");
        let without = plan_for(&conn, &text_args("parkeren", "user"));
        assert!(!without.contains(SEARCH_ID_INDEX), "no index, no INDEXED BY:\n{without}");

        conn.execute_batch(&format!(
            "CREATE INDEX {SEARCH_ID_INDEX} ON interactions(log_id, session_uuid);"
        ))
        .expect("index");
        let plan = plan_for(&conn, &text_args("parkeren", "user"));
        assert!(
            plan.contains(&format!("COVERING INDEX {SEARCH_ID_INDEX}")),
            "a match must find its conversation through the narrow index:\n{plan}"
        );
        assert_eq!(found(&conn, &text_args("parkeren", "user")), vec!["a"]);
    }

    /// The positive share reads each rating's answer through
    /// `idx_session_interaction`, and the search's matches must stay a probe
    /// *after* that lookup. Folded into it as `rowid IN (…)`, every origin
    /// stepped through every match — minutes for a common word on 90 days.
    #[test]
    fn the_positive_share_never_steps_through_every_match_per_rating() {
        let conn = search_conn();
        add(&conn, Turn { log_id: 1, session: "a", user: "parkeren", bot: "x", ..Default::default() });
        add_feedback(&conn, 2, "a", 1, 1);
        conn.execute_batch(&format!(
            "CREATE INDEX {SESSION_INTERACTION_INDEX} ON interactions(session_uuid, interaction_uuid);"
        ))
        .expect("index");
        rebuild_session_summary(&conn).expect("summary");

        let args = text_args("parkeren", "user");
        assert_eq!(search_feedback_into(&conn, &args).expect("share"), (1, 1));
        let (sql, ps) = search_feedback_sql(&conn, &args).expect("sql");
        let ps: Vec<&dyn ToSql> = ps.iter().map(|b| b.as_ref()).collect();
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).expect("plan");
        let plan: Vec<String> = stmt
            .query_map(ps.as_slice(), |r| r.get::<_, String>(3))
            .expect("plan")
            .filter_map(|r| r.ok())
            .collect();
        let lookup: Vec<&String> =
            plan.iter().filter(|l| l.contains(SESSION_INTERACTION_INDEX)).collect();
        let plan = plan.join("\n");
        assert!(!lookup.is_empty(), "{plan}");
        assert!(
            lookup.iter().all(|l| !l.contains("rowid=?")),
            "the matches must not drive the lookup:\n{plan}"
        );
    }

    /// A plain search must compile to the SQL this file emitted before
    /// expressions existed — statement-cache key and query plan included.
    ///
    /// Stated as a property of the code rather than left to thirty tests that
    /// happen to agree: one un-negated leaf is spliced inline, so nothing about
    /// the overwhelmingly common search changed shape.
    #[test]
    fn one_leaf_compiles_to_the_sql_it_always_did() {
        let conn = search_conn();
        add(&conn, Turn { log_id: 1, session: "a", user: "openingstijden", bot: "x", ..Default::default() });
        rebuild_session_summary(&conn).expect("summary");

        let plain = build_session_filter_query(&conn, &text_args("openingstijden", "user"))
            .expect("build");
        assert!(
            !plain.search_cte.contains("search_n"),
            "a one-leaf search must not grow a node CTE:\n{}",
            plain.search_cte
        );
        assert_eq!(plain.search_mode, "fts");

        // Two leaves is where the CTE chain earns its keep.
        let expr = build_session_filter_query(
            &conn,
            &text_args("openingstijden AND parkeren", "user"),
        )
        .expect("build");
        assert!(expr.search_cte.contains("search_n0"));
        assert_eq!(expr.search_mode, "expr");
    }

    /// U / B / E still govern the text conditions inside an expression.
    ///
    /// The three toggles are a property of the *search*, not of one condition,
    /// and every text leaf reads them — so a multi-leaf expression has to scope
    /// the same way a bare word always did. The single-leaf path is spliced
    /// inline and is covered by `a_user_scoped_search_never_matches_the_bot_side`;
    /// this is the same question asked of the compiled tree, which is the one
    /// that could have dropped it.
    #[test]
    fn the_scope_toggles_still_govern_every_text_leaf() {
        let conn = search_conn();
        add(&conn, Turn { log_id: 1, session: "user-said-both", user: "parkeren en fietsen", bot: "ok", ..Default::default() });
        add(&conn, Turn { log_id: 2, session: "bot-said-both", user: "hallo", bot: "parkeren en fietsen", ..Default::default() });
        add(&conn, Turn { log_id: 3, session: "split", user: "parkeren", bot: "fietsen", ..Default::default() });
        rebuild_session_summary(&conn).expect("summary");

        let scoped = |q: &str, scope: &str| GetSessionsArgs {
            query: Some(q.to_string()),
            query_scope: Some(scope.to_string()),
            ..Default::default()
        };
        // One leaf: unchanged, and the reference the expression has to match.
        assert_eq!(found(&conn, &scoped("parkeren", "user")), vec!["split", "user-said-both"]);
        assert_eq!(found(&conn, &scoped("parkeren", "bot")), vec!["bot-said-both"]);

        // Two leaves. `split` says one word on each side, so it is the row that
        // tells a scoped search from an unscoped one.
        assert_eq!(
            found(&conn, &scoped("parkeren AND fietsen", "user")),
            vec!["user-said-both"]
        );
        assert_eq!(
            found(&conn, &scoped("parkeren AND fietsen", "bot")),
            vec!["bot-said-both"]
        );
        assert_eq!(
            found(&conn, &scoped("parkeren AND fietsen", "both")),
            vec!["bot-said-both", "split", "user-said-both"]
        );
        // …and an exclusion is scoped too, or it would remove the wrong rows.
        assert_eq!(
            found(&conn, &scoped("parkeren AND NOT fietsen", "user")),
            vec!["split"]
        );
    }

    /// **E** widens a *text* condition to the entity fields, which is a
    /// different question from naming an entity — and turning it off is the
    /// only way to ask "what did people actually say".
    #[test]
    fn the_entity_toggle_still_changes_what_a_text_leaf_matches() {
        let conn = search_conn();
        let wine = r#"{"entityMatches": [{"name": "WIJN_1", "match": "rood", "entityId": 1, "displayName": "WIJN"}]}"#;
        // Fired the entity without anyone using the word.
        add(&conn, Turn { log_id: 1, session: "fired-it", user: "een fles rood", bot: "nee", recognition_details: wine, ..Default::default() });
        add(&conn, Turn { log_id: 2, session: "said-it", user: "wijn", bot: "nee", ..Default::default() });
        rebuild_session_summary(&conn).expect("summary");

        let e = |on: bool| GetSessionsArgs {
            query: Some("wijn".to_string()),
            query_scope: Some("user".to_string()),
            query_entities: Some(on),
            ..Default::default()
        };
        assert_eq!(found(&conn, &e(false)), vec!["said-it"]);
        assert_eq!(found(&conn, &e(true)), vec!["fired-it", "said-it"]);

        // An `entity:` condition is exact and does not depend on the toggle at
        // all — which is the whole difference between the two.
        let named = |on: bool| GetSessionsArgs {
            query: Some("entity:wijn".to_string()),
            query_entities: Some(on),
            ..Default::default()
        };
        assert_eq!(found(&conn, &named(false)), vec!["fired-it"]);
        assert_eq!(found(&conn, &named(true)), vec!["fired-it"]);
    }

    /// The operators, checked against set algebra on a real database.
    ///
    /// Needs `CAI_TEST_DB` pointing at a copy of a real conversations database.
    /// Every fixture above is a handful of rows this file wrote itself; this one
    /// asks whether the composition holds over 150k interactions of real text,
    /// real dialog paths and real entity matches — and it derives what to expect
    /// from *this same code*, so it tests the operators rather than restating a
    /// second implementation of the search.
    #[test]
    #[ignore]
    fn the_operators_compose_on_a_real_database() {
        use std::collections::BTreeSet;
        let Ok(path) = std::env::var("CAI_TEST_DB") else {
            println!("set CAI_TEST_DB to a copy of a real conversations database");
            return;
        };
        let conn = open_db(&path).expect("open test database");
        let set = |q: &str| -> BTreeSet<String> {
            found(
                &conn,
                &GetSessionsArgs {
                    query: Some(q.to_string()),
                    query_scope: Some("user".to_string()),
                    query_entities: Some(false),
                    ..Default::default()
                },
            )
            .into_iter()
            .collect()
        };

        // Three leaves of three different kinds, each of which used to need its
        // own search — an id and a word could not even be asked about together.
        let dialog = set("dn-6391");
        let word = set("parkeren");
        let entity = set("entity:entreeticket");
        println!(
            "dn-6391={} parkeren={} entity:entreeticket={}",
            dialog.len(),
            word.len(),
            entity.len()
        );
        assert!(
            !dialog.is_empty() && !word.is_empty() && !entity.is_empty(),
            "this database does not hold the fixtures this test is written around"
        );

        assert_eq!(
            set("dn-6391 AND parkeren"),
            dialog.intersection(&word).cloned().collect::<BTreeSet<_>>(),
            "AND is the intersection"
        );
        assert_eq!(
            set("dn-6391 OR parkeren"),
            dialog.union(&word).cloned().collect::<BTreeSet<_>>(),
            "OR is the union"
        );
        assert_eq!(
            set("dn-6391 AND NOT parkeren"),
            dialog.difference(&word).cloned().collect::<BTreeSet<_>>(),
            "exclusion is the difference"
        );
        // Reading order is evaluation order, so the bracket has to be the only
        // thing that changes the answer — and it has to actually change it.
        let grouped: BTreeSet<String> = dialog
            .union(&entity)
            .cloned()
            .collect::<BTreeSet<_>>()
            .intersection(&word)
            .cloned()
            .collect();
        assert_eq!(
            set("( dn-6391 OR entity:entreeticket ) AND parkeren"),
            grouped,
            "a group binds before what follows it"
        );
        assert_eq!(
            set("dn-6391 OR entity:entreeticket AND parkeren"),
            grouped,
            "…and left-to-right reaches the same place without one, here"
        );
        assert_eq!(
            set("parkeren AND ( dn-6391 OR entity:entreeticket )"),
            grouped,
            "…as does writing it the other way round"
        );
        // The shape a group is actually needed for: without it this is
        // `(parkeren AND dn-6391) OR entity:entreeticket`, which is much wider.
        assert!(
            set("parkeren AND dn-6391 OR entity:entreeticket").len() > grouped.len(),
            "left to right and grouped must not be the same query"
        );
        // A negation of the whole search is the complement, not an empty set.
        let all = set("");
        assert_eq!(
            set("NOT parkeren"),
            all.difference(&word).cloned().collect::<BTreeSet<_>>(),
            "a negative-only search is the complement within the other filters"
        );
    }

    /// A dialog path visited through, but not answered from, still counts —
    /// that is the question "did anyone reach this node" actually asks.
    #[test]
    fn a_node_walked_through_counts_as_a_hit() {
        let conn = search_conn();
        add(&conn, Turn { log_id: 1, session: "walked", user: "a", article_ids: r#"["dn-6391-18"]"#, dialog_paths: r#"{"EndedOrInProgress" : "6391:2/15/3/18"}"#, ..Default::default() });
        rebuild_session_summary(&conn).expect("summary");
        let args = GetSessionsArgs {
            query: Some("dn-6391-15".to_string()),
            ..Default::default()
        };
        assert_eq!(found(&conn, &args), vec!["walked"]);
    }

    /// The recognizer stores the entity it matched, not the words the user
    /// Naming an entity is not the same question as searching for its name.
    ///
    /// `query_entities` (the **E** toggle) says "also match this text against
    /// entity name, matched text and id", which is a substring search. An
    /// `entity:` leaf is the exact label the recognizer assigned, and it
    /// composes with everything else through the operators.
    #[test]
    fn an_entity_leaf_is_exact_where_the_e_toggle_is_a_substring() {
        let conn = search_conn();
        let ent = |name: &str, id: i64| {
            format!(
                r#"{{"entityMatches": [{{"name": "{name}_1", "match": "x", "entityId": {id}, "displayName": "{name}"}}]}}"#
            )
        };
        let wine = ent("WIJN", 1);
        let park = ent("PARKEREN", 2);
        add(&conn, Turn { log_id: 1, session: "a", user: "een fles rood", bot: "nee", recognition_details: &wine, ..Default::default() });
        add(&conn, Turn { log_id: 2, session: "b", user: "waar parkeer ik", bot: "hier", recognition_details: &park, ..Default::default() });
        add(&conn, Turn { log_id: 3, session: "c", user: "niets bijzonders", bot: "ok", ..Default::default() });
        rebuild_session_summary(&conn).expect("summary");

        let ents = |q: &str| GetSessionsArgs {
            query: Some(q.to_string()),
            ..Default::default()
        };
        // Stored lowercased, and the suggestions come from that column — but
        // the case is normalised here rather than trusted.
        assert_eq!(found(&conn, &ents("entity:wijn")), vec!["a"]);
        assert_eq!(found(&conn, &ents("entity:WIJN")), vec!["a"]);
        // Exact, unlike the E toggle's substring match over the same column.
        assert_eq!(found(&conn, &ents("entity:wij")), Vec::<String>::new());
        assert_eq!(found(&conn, &ents("entity:wijn OR entity:parkeren")), vec!["a", "b"]);
        // A conversation that triggered no entity is never included.
        assert_eq!(found(&conn, &ents("entity:onbekend")), Vec::<String>::new());

        // AND narrows what the text search found; it does not widen it.
        let both = GetSessionsArgs {
            query: Some("parkeer AND entity:parkeren".to_string()),
            query_scope: Some("user".to_string()),
            ..Default::default()
        };
        assert_eq!(found(&conn, &both), vec!["b"]);
        let conflicting = GetSessionsArgs {
            query: Some("parkeer AND entity:wijn".to_string()),
            query_scope: Some("user".to_string()),
            ..Default::default()
        };
        assert_eq!(found(&conn, &conflicting), Vec::<String>::new());
    }

    /// typed, so an entity search finds conversations whose message text does
    /// not contain the search term at all.
    #[test]
    fn entities_are_searchable_even_when_the_words_are_not() {
        let conn = search_conn();
        let details = r#"{"entityMatches": [{"name": "FLES_2", "match": "wijn", "entityId": 2611, "displayName": "WIJN"}]}"#;
        add(&conn, Turn { log_id: 1, session: "wine", user: "mag ik een fles rood meenemen", bot: "nee", recognition_details: details, ..Default::default() });
        add(&conn, Turn { log_id: 2, session: "says-wijn", user: "wijn", bot: "nee", ..Default::default() });
        rebuild_session_summary(&conn).expect("summary");

        let entity_only = |q: &str| GetSessionsArgs {
            query: Some(q.to_string()),
            query_scope: Some("none".to_string()),
            query_entities: Some(true),
            ..Default::default()
        };
        // The displayName, the matched text, and the entity id all find it.
        assert_eq!(found(&conn, &entity_only("wijn")), vec!["wine"]);
        assert_eq!(found(&conn, &entity_only("2611")), vec!["wine"]);
        // The message text is off the table in entity-only mode.
        assert_eq!(found(&conn, &entity_only("fles rood")), Vec::<String>::new());

        // Combined with a text scope, both sources contribute.
        let both = GetSessionsArgs {
            query: Some("wijn".to_string()),
            query_scope: Some("user".to_string()),
            query_entities: Some(true),
            ..Default::default()
        };
        assert_eq!(found(&conn, &both), vec!["says-wijn", "wine"]);
    }

    /// Turning every toggle off has to keep searching *something*; an empty
    /// result set would read as "no matches" rather than "you switched it off".
    #[test]
    fn an_empty_toggle_set_falls_back_to_searching_the_text() {
        let conn = search_conn();
        add(&conn, Turn { log_id: 1, session: "s", user: "parkeren", ..Default::default() });
        rebuild_session_summary(&conn).expect("summary");
        assert_eq!(found(&conn, &text_args("parkeren", "none")), vec!["s"]);
    }

    /// The FTS index only *narrows* an id search; the exact check decides. Point
    /// `CAI_TEST_DB` at a copy of a real conversations database to confirm the
    /// pair returns exactly what a boundary-exact `LIKE` over the whole table
    /// does — the ground truth the fast path has to reproduce. Skips silently
    /// when the variable is unset.
    #[test]
    fn an_id_search_on_a_real_database_matches_an_exhaustive_scan() {
        let Ok(path) = std::env::var("CAI_TEST_DB") else {
            return;
        };
        let conn = Connection::open(&path).expect("open test database");

        let dialogs: Vec<i64> = conn
            .prepare(
                "SELECT DISTINCT CAST(SUBSTR(dialog_paths, INSTR(dialog_paths, ': \"') + 3) AS INTEGER) \
                 FROM interactions WHERE dialog_paths LIKE '%:%' LIMIT 5",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();

        for dialog in dialogs.into_iter().filter(|d| *d > 0) {
            let expected: Vec<String> = conn
                .prepare(
                    "SELECT DISTINCT s.session_uuid FROM session_summary s \
                     WHERE s.has_real_user_input = 1 AND EXISTS ( \
                       SELECT 1 FROM interactions i WHERE i.session_uuid = s.session_uuid \
                         AND (i.dialog_paths LIKE '%\"' || ?1 || ':%' \
                              OR i.article_ids LIKE '%\"dn-' || ?1 || '-%')) \
                     ORDER BY 1",
                )
                .unwrap()
                .query_map(params![dialog], |r| r.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();

            let args = GetSessionsArgs {
                query: Some(format!("dn-{dialog}")),
                ..Default::default()
            };
            assert_eq!(found(&conn, &args), expected, "dialog {dialog}");
        }
    }

    /// The import path and the one-time backfill must produce the same rows, or
    /// an older database would search differently from a freshly imported one.
    #[test]
    fn the_entity_backfill_matches_what_an_import_would_have_indexed() {
        let details = r#"{"entityMatches": [
            {"name": "SHUTTLESERVICE_1", "match": "shuttle service", "entityId": 617, "displayName": "SHUTTLESERVICE"},
            {"name": "DIENST", "match": "service", "entityId": 93, "displayName": ""}
        ]}"#;
        let conn = Connection::open_in_memory().expect("mem db");
        conn.execute_batch(DB_SCHEMA).expect("schema");
        conn.execute(
            "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, timestamp_start, \
             recognition_details, imported_at) VALUES (1,'u','s','2026-06-01T09:00:00',?1,0)",
            params![details],
        )
        .expect("insert");
        conn.execute_batch(
            "INSERT OR IGNORE INTO entity_index(log_id, session_uuid, entity_id, name, matched) \
             SELECT i.log_id, i.session_uuid, \
                    json_extract(e.value, '$.entityId'), \
                    LOWER(TRIM(COALESCE(NULLIF(json_extract(e.value, '$.displayName'), ''), \
                                        json_extract(e.value, '$.name'), ''))), \
                    LOWER(TRIM(COALESCE(json_extract(e.value, '$.match'), ''))) \
             FROM interactions i, json_each(i.recognition_details, '$.entityMatches') e \
             WHERE i.recognition_details IS NOT NULL \
               AND i.recognition_details != '' \
               AND json_valid(i.recognition_details) \
               AND json_type(i.recognition_details, '$.entityMatches') = 'array' \
               AND LOWER(TRIM(COALESCE(NULLIF(json_extract(e.value, '$.displayName'), ''), \
                                       json_extract(e.value, '$.name'), ''))) != ''",
        )
        .expect("backfill");

        let mut backfilled: Vec<String> = conn
            .prepare("SELECT entity_id || '|' || name || '|' || matched FROM entity_index")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        backfilled.sort();

        let mut imported: Vec<String> = entity_index_rows(details)
            .into_iter()
            .map(|(id, name, matched)| format!("{}|{name}|{matched}", id.unwrap_or(-1)))
            .collect();
        imported.sort();

        assert_eq!(backfilled, imported);
        // The empty displayName falls back to the internal name, in both paths.
        assert!(imported.iter().any(|r| r.contains("|dienst|service")));
    }

    /// A database written before `metadata_index` existed is backfilled on
    /// open, while every later import goes through `metadata_index_rows`. Both
    /// The four rows in `answer_index` are exactly the buckets the two
    /// `json_each` aggregates used to compute inline.
    ///
    /// This is the test the whole change rests on. Replacing a query with a
    /// precomputed table is only a performance change if the table holds the
    /// same facts, and "the charts look about right" is not a check — a
    /// silently narrower index reads as the data having changed. So the old SQL
    /// is kept here, run against the same rows, and the two are compared bucket
    /// for bucket.
    #[test]
    fn answer_index_holds_what_the_json_scans_used_to_compute() {
        let conn = Connection::open_in_memory().expect("mem db");
        conn.execute_batch(DB_SCHEMA).expect("schema");

        // Real shapes, including the ones that made the old SQL subtle: a path
        // with no colon, two paths in one cell, a `dn-` id that must not be
        // read as an Article, an id that is neither, and a non-string path
        // value (which contributes its status but no Dialog).
        let rows: &[(i64, &str, &str, &str)] = &[
            (1, "s1", r#"["qa-1868","dn-6391-4"]"#, r#"{"EndedOrInProgress":"6391:2/15/4"}"#),
            (2, "s1", r#"["qa-1868"]"#, r#"{"DropOut":"6391:2"}"#),
            (3, "s2", r#"["dn-193-7","other"]"#, r#"{"EndedOrInProgress":"193"}"#),
            (4, "s2", "", r#"{"EndedOrInProgress":"6391:1","DropOut":"193:3"}"#),
            (5, "s3", "[]", r#"{"Aborted":null}"#),
            (6, "s3", "not json", "not json"),
        ];
        for (log_id, session, article_ids, dialog_paths) in rows {
            conn.execute(
                "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, \
                 timestamp_start, article_ids, dialog_paths, imported_at) \
                 VALUES (?1,'u',?2,'2026-06-01T09:00:00',?3,?4,0)",
                params![log_id, session, article_ids, dialog_paths],
            )
            .expect("insert");
        }
        backfill_answer_index(&conn, false).expect("backfill");

        // The scope every Insights read joins against.
        conn.execute_batch(INSIGHT_TEMP_TABLE).expect("temp table");
        conn.execute_batch(
            "INSERT INTO insight_sessions (session_uuid, first_ts) \
             SELECT DISTINCT session_uuid, '2026-06-01T09:00:00' FROM interactions",
        )
        .expect("scope");

        // What the old code ran: two aggregates, four kinds, renumbered here to
        // the `ANSWER_KIND_*` values so the two sides are comparable.
        let old_sql = "\
            SELECT CASE WHEN je.value LIKE 'qa-%' THEN 0 ELSE 1 END AS bucket_kind, \
                   je.value AS bucket_label, COUNT(DISTINCT i.session_uuid) c \
            FROM insight_sessions s JOIN interactions i ON i.session_uuid = s.session_uuid, \
                 json_each(i.article_ids) je \
            WHERE i.article_ids LIKE '[%' AND json_valid(i.article_ids) \
              AND (je.value LIKE 'qa-%' OR je.value LIKE 'dn-%') \
            GROUP BY bucket_kind, bucket_label \
            UNION ALL \
            SELECT k.kind + 2 AS bucket_kind, \
                   CASE k.kind WHEN 0 THEN \
                     CASE WHEN instr(je.value, ':') > 0 \
                          THEN substr(je.value, 1, instr(je.value, ':') - 1) \
                          ELSE je.value END \
                     ELSE je.key END AS bucket_label, \
                   COUNT(DISTINCT i.session_uuid) c \
            FROM insight_sessions s JOIN interactions i ON i.session_uuid = s.session_uuid, \
                 json_each(i.dialog_paths) je \
            CROSS JOIN (SELECT 0 AS kind UNION ALL SELECT 1) k \
            WHERE i.dialog_paths LIKE '{%' AND json_valid(i.dialog_paths) \
              AND (k.kind = 1 OR je.type = 'text') \
            GROUP BY bucket_kind, bucket_label \
            ORDER BY 1, 2";
        let new_sql = "\
            SELECT a.kind, a.value, COUNT(DISTINCT a.session_uuid) c \
            FROM insight_sessions s JOIN answer_index a ON a.session_uuid = s.session_uuid \
            GROUP BY a.kind, a.value ORDER BY 1, 2";

        let read = |sql: &str| -> Vec<String> {
            conn.prepare(sql)
                .unwrap()
                .query_map([], |r| {
                    Ok(format!(
                        "{}|{}|{}",
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?
                    ))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };

        let old = read(old_sql);
        let new = read(new_sql);
        assert_eq!(new, old, "answer_index disagrees with the json_each scans");

        // Not vacuous: the shapes above have to have produced all four kinds,
        // or the comparison could pass on an empty result.
        assert!(old.iter().any(|r| r.starts_with("0|qa-1868|")), "{old:?}");
        assert!(old.iter().any(|r| r.starts_with("1|dn-6391-4|")), "{old:?}");
        assert!(old.iter().any(|r| r.starts_with("2|6391|")), "{old:?}");
        assert!(old.iter().any(|r| r.starts_with("3|DropOut|")), "{old:?}");
        // A path with no colon is the Dialog itself, not a dropped row.
        assert!(old.iter().any(|r| r.starts_with("2|193|")), "{old:?}");
        // `other` matches neither prefix and is indexed as neither kind.
        assert!(!old.iter().any(|r| r.contains("|other|")), "{old:?}");
        // A null path still contributes its status.
        assert!(old.iter().any(|r| r.starts_with("3|Aborted|")), "{old:?}");
    }

    /// A database migrated today indexes exactly what a fresh import would.
    ///
    /// The same property `the_metadata_backfill_matches_what_an_import_would_have_indexed`
    /// pins, and it holds for the same structural reason: both paths call
    /// `answer_index_rows`, so there is one implementation rather than two that
    /// agree today.
    #[test]
    fn the_answer_backfill_matches_what_an_import_would_have_indexed() {
        let article_ids = r#"["qa-12","dn-7-1","nope"]"#;
        let dialog_paths = r#"{"EndedOrInProgress":"7:1/2","DropOut":"9"}"#;
        let conn = Connection::open_in_memory().expect("mem db");
        conn.execute_batch(DB_SCHEMA).expect("schema");
        conn.execute(
            "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, timestamp_start, \
             article_ids, dialog_paths, imported_at) \
             VALUES (1,'u','s','2026-06-01T09:00:00',?1,?2,0)",
            params![article_ids, dialog_paths],
        )
        .expect("insert");
        backfill_answer_index(&conn, false).expect("backfill");

        let mut backfilled: Vec<String> = conn
            .prepare("SELECT kind || '=' || value FROM answer_index")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        backfilled.sort();

        let mut imported: Vec<String> = answer_index_rows(article_ids, dialog_paths)
            .into_iter()
            .map(|(kind, value)| format!("{kind}={value}"))
            .collect();
        imported.sort();

        assert_eq!(backfilled, imported);
        assert!(imported.contains(&"0=qa-12".to_string()), "{imported:?}");
        assert!(imported.contains(&"1=dn-7-1".to_string()), "{imported:?}");
        assert!(imported.contains(&"2=7".to_string()), "{imported:?}");
        assert!(imported.contains(&"2=9".to_string()), "{imported:?}");
        assert!(imported.contains(&"3=DropOut".to_string()), "{imported:?}");
        // `nope` matches neither prefix.
        assert_eq!(imported.len(), 6, "{imported:?}");
    }

    /// now call the same function, and this pins that they stay that way — an
    /// old database that filtered differently from a freshly imported one is
    /// the failure this guards.
    #[test]
    fn the_metadata_backfill_matches_what_an_import_would_have_indexed() {
        // Real shapes: a normal pair, a padded key, an empty value, a key that
        // is only whitespace (dropped), and a JSON-object value (expanded).
        let meta = r#"[
            {"key": "escalationGroup", "value": "attractiepark"},
            {"key": "  entryType  ", "value": "choice_prompt"},
            {"key": "nochat", "value": ""},
            {"key": "   ", "value": "ignored"},
            {"key": "abortTransactionAction", "value": "{\"label\":\"Aanvraag stoppen\",\"topicName\":\"Stoppen_TD_Algemeen\"}"}
        ]"#;
        let conn = Connection::open_in_memory().expect("mem db");
        conn.execute_batch(DB_SCHEMA).expect("schema");
        conn.execute(
            "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, timestamp_start, \
             output_metadata, imported_at) VALUES (1,'u','s','2026-06-01T09:00:00',?1,0)",
            params![meta],
        )
        .expect("insert");
        backfill_metadata_index(&conn, false).expect("backfill");

        let mut backfilled: Vec<String> = conn
            .prepare("SELECT name || '=' || value FROM metadata_index")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        backfilled.sort();

        let mut imported: Vec<String> = metadata_index_rows(meta)
            .into_iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        imported.sort();

        assert_eq!(backfilled, imported);
        // The whitespace-only key is dropped rather than indexed as "".
        assert_eq!(imported.len(), 5, "got {imported:?}");
        assert!(imported.contains(&"entryType=choice_prompt".to_string()));
        // An empty value is a real answer — it is what "not set" is measured
        // against — so the pair is kept.
        assert!(imported.contains(&"nochat=".to_string()));
        // The JSON value is split into its leaves rather than indexed whole.
        assert!(imported.contains(&"abortTransactionAction.label=Aanvraag stoppen".to_string()));
        assert!(
            imported.contains(&"abortTransactionAction.topicName=Stoppen_TD_Algemeen".to_string())
        );
        assert!(
            !imported.iter().any(|r| r.contains('{')),
            "no raw JSON should survive: {imported:?}"
        );
    }

    /// Three spellings of one `abortTransactionAction` value occur in real
    /// data — compact, `__`-line-broken (CM replaces newlines with its break
    /// marker), and the same object with its keys swapped. Left whole they are
    /// three chips for one thing; flattened they must collapse to one set.
    #[test]
    fn the_spellings_of_one_nested_value_collapse_to_the_same_pairs() {
        let of = |value: &str| {
            let mut rows = metadata_index_rows(&format!(
                r#"[{{"key":"abortTransactionAction","value":{}}}]"#,
                serde_json::to_string(value).unwrap()
            ));
            rows.sort();
            rows
        };

        let compact = of(r#"{"label":"Ik wil geen medewerker spreken","topicName":"Stoppen_TD_Algemeen"}"#);
        let broken = of("{__  \"label\": \"Ik wil geen medewerker spreken\",__  \"topicName\": \"Stoppen_TD_Algemeen\"__}");
        let swapped = of("{__  \"topicName\": \"Stoppen_TD_Algemeen\",__  \"label\": \"Ik wil geen medewerker spreken\"__}");

        assert_eq!(compact, broken, "the __ spelling must parse to the same pairs");
        assert_eq!(compact, swapped, "key order must not matter");
        assert_eq!(
            compact,
            vec![
                (
                    "abortTransactionAction.label".to_string(),
                    "Ik wil geen medewerker spreken".to_string()
                ),
                (
                    "abortTransactionAction.topicName".to_string(),
                    "Stoppen_TD_Algemeen".to_string()
                ),
            ]
        );
        // The underscore inside a value is part of the value, not a marker.
        assert!(compact[1].1.contains('_'));
    }

    /// The `_` restoration must only touch `_` outside a quoted span, or every
    /// `Stoppen_TD_Algemeen` in the data would silently become
    /// `Stoppen TD Algemeen`.
    #[test]
    fn restoring_line_breaks_never_edits_inside_a_string() {
        assert_eq!(
            unmark_json_breaks(r#"{__"a": "x_y"__}"#),
            r#"{ "a": "x_y" }"#
        );
        // An escaped quote must not end the string early.
        assert_eq!(
            unmark_json_breaks(r#"{"a": "say \"x_y\" now"}"#),
            r#"{"a": "say \"x_y\" now"}"#
        );
        // Nothing to do is a no-op, not a rewrite.
        let plain = r#"{"a":"b"}"#;
        assert_eq!(unmark_json_breaks(plain), plain);
    }

    /// A value that is not a JSON object stays one pair. An array has no
    /// stable member names, so splitting it would invent filter keys.
    #[test]
    fn only_objects_are_expanded() {
        let rows = |v: &str| {
            metadata_index_rows(&format!(
                r#"[{{"key":"k","value":{}}}]"#,
                serde_json::to_string(v).unwrap()
            ))
        };
        assert_eq!(rows("[1,2,3]"), vec![("k".into(), "[1,2,3]".to_string())]);
        assert_eq!(rows("plain"), vec![("k".into(), "plain".to_string())]);
        assert_eq!(rows("{not json}"), vec![("k".into(), "{not json}".to_string())]);
        // An empty object keeps its key so "not set" still means something.
        assert_eq!(rows("{}"), vec![("k".into(), String::new())]);
    }

    /// The column can hold an object, a bare string, or nothing at all. None of
    /// those is the documented array shape, and none may panic or half-index.
    #[test]
    fn metadata_that_is_not_the_expected_array_indexes_nothing() {
        for junk in [
            "",
            "   ",
            "[]",
            "null",
            "not json at all",
            r#"{"escalationGroup":"attractiepark"}"#,
            r#"["bare","strings"]"#,
        ] {
            assert!(
                metadata_index_rows(junk).is_empty(),
                "{junk:?} should index nothing"
            );
        }
    }

    /// Both filters resolve to the same shape of EXISTS/NOT EXISTS subquery,
    /// each against its own table. A filter that silently matched every session
    /// reads as "the filter does nothing" rather than as a bug.
    #[test]
    fn a_metadata_filter_narrows_to_its_own_table() {
        let conn = search_conn();
        add(
            &conn,
            Turn {
                log_id: 1,
                session: "s1",
                user: "hallo",
                ..Default::default()
            },
        );
        add(
            &conn,
            Turn {
                log_id: 2,
                session: "s2",
                user: "hallo",
                ..Default::default()
            },
        );
        conn.execute_batch(
            "INSERT INTO metadata_index(name, value, session_uuid) VALUES ('nochat','true','s1'); \
             INSERT INTO context_index(name, value, session_uuid) VALUES ('park','efteling','s2');",
        )
        .expect("tags");
        rebuild_session_summary(&conn).expect("summary");

        let sessions_for = |args: &GetSessionsArgs| found(&conn, args);

        let filter = |name: &str, value: &str| {
            Some(vec![ContextFilter {
                name: name.into(),
                value: value.into(),
            }])
        };

        assert_eq!(sessions_for(&GetSessionsArgs::default()), vec!["s1", "s2"]);

        // A metadata filter must not consult context_index, and vice versa.
        let meta = GetSessionsArgs {
            metadata_filters: filter("nochat", "true"),
            ..Default::default()
        };
        assert_eq!(sessions_for(&meta), vec!["s1"]);

        let ctx = GetSessionsArgs {
            context_filters: filter("park", "efteling"),
            ..Default::default()
        };
        assert_eq!(sessions_for(&ctx), vec!["s2"]);

        // Both at once are ANDed, so a session satisfying only one is excluded.
        let both = GetSessionsArgs {
            metadata_filters: filter("nochat", "true"),
            context_filters: filter("park", "efteling"),
            ..Default::default()
        };
        assert!(sessions_for(&both).is_empty());

        // "__not_set__" is per table too: s2 carries no `nochat` metadata.
        let unset = GetSessionsArgs {
            metadata_filters: filter("nochat", "__not_set__"),
            ..Default::default()
        };
        assert_eq!(sessions_for(&unset), vec!["s2"]);
    }

    /// "any" is the exact complement of "not set", which is the property that
    /// makes it worth having: once a key has more values than anyone will click
    /// through, it is the only way to ask "was this set?" at all.
    #[test]
    fn any_selects_every_session_not_set_rejects() {
        let conn = search_conn();
        for (log_id, session) in [(1, "has-true"), (2, "has-other"), (3, "has-none")] {
            add(&conn, Turn { log_id, session, user: "hallo", ..Default::default() });
        }
        conn.execute_batch(
            "INSERT INTO metadata_index(name, value, session_uuid) VALUES ('entryLimit','true','has-true'); \
             INSERT INTO metadata_index(name, value, session_uuid) VALUES ('entryLimit','2','has-other');",
        )
        .expect("tags");
        rebuild_session_summary(&conn).expect("summary");

        let with = |value: &str| {
            found(
                &conn,
                &GetSessionsArgs {
                    metadata_filters: Some(vec![ContextFilter {
                        name: "entryLimit".into(),
                        value: value.into(),
                    }]),
                    ..Default::default()
                },
            )
        };
        assert_eq!(with("__any__"), vec!["has-other", "has-true"]);
        assert_eq!(with("__not_set__"), vec!["has-none"]);
        // Every session is in exactly one of the two halves.
        assert_eq!(with("__any__").len() + with("__not_set__").len(), 3);
        // A specific value still narrows further than "any".
        assert_eq!(with("true"), vec!["has-true"]);
    }

    /// The reported symptom, reproduced against the query rather than the UI: a
    /// key with thousands of distinct values used to consume a global `LIMIT
    /// 500` taken in name order, so every key sorting after it came back with no
    /// values at all and rendered as nothing but "not set".
    #[test]
    fn one_noisy_key_cannot_crowd_out_the_others() {
        let conn = search_conn();
        add(&conn, Turn { log_id: 1, session: "s", user: "hallo", ..Default::default() });
        rebuild_session_summary(&conn).expect("summary");
        // "aaa_noisy" sorts before the rest, exactly like conversation_id did.
        let mut sql = String::new();
        for i in 0..2000 {
            sql.push_str(&format!(
                "INSERT INTO metadata_index(name, value, session_uuid) VALUES ('aaa_noisy','v{i}','s');"
            ));
        }
        for name in ["entryLimit", "testCase", "transaction", "wheelchair"] {
            sql.push_str(&format!(
                "INSERT INTO metadata_index(name, value, session_uuid) VALUES ('{name}','true','s');"
            ));
        }
        conn.execute_batch(&sql).expect("tags");

        let offered = tag_option_rows(&conn, "metadata_index").expect("options");
        for name in ["entryLimit", "testCase", "transaction", "wheelchair"] {
            assert!(
                offered.iter().any(|o| o.name == name && o.value == "true"),
                "{name} must still offer its real value, not just not set / any"
            );
        }
        // …and the noisy key is capped rather than unbounded.
        let noisy = offered
            .iter()
            .filter(|o| o.name == "aaa_noisy" && o.value != "__any__" && o.value != "__not_set__")
            .count();
        assert_eq!(noisy as i64, TAG_VALUES_PER_NAME);
    }

    /// A database indexed by an older build keeps its rows unless something
    /// tells it not to. The flag used to be a bare "built?", so the two later
    /// changes to `metadata_index_rows` — flattening a nested value, dropping
    /// `conversation_id` — never reached an already-indexed database: it went on
    /// showing raw JSON blobs as chips forever.
    #[test]
    fn older_rules_are_rebuilt_not_left_in_place() {
        let conn = search_conn();
        conn.execute(
            "INSERT INTO interactions (log_id, interaction_uuid, session_uuid, timestamp_start, \
             output_metadata, imported_at) VALUES (1,'u','s','2026-06-01T09:00:00',?1,0)",
            params![
                r#"[{"key":"abortTransactionAction","value":"{\"label\":\"Stoppen\",\"topicName\":\"Stoppen_Badhuys\"}"},
                    {"key":"conversation_id","value":"abc-123"}]"#
            ],
        )
        .expect("insert");

        // What the pre-flattening build left behind: the value as one raw blob,
        // plus a conversation id.
        conn.execute_batch(
            "INSERT INTO metadata_index(name, value, session_uuid) \
               VALUES ('abortTransactionAction','{\"label\":\"Stoppen\"}','s'); \
             INSERT INTO metadata_index(name, value, session_uuid) \
               VALUES ('conversation_id','abc-123','s');",
        )
        .expect("stale rows");
        set_meta_flag(&conn, META_METADATA_INDEX_BUILT);
        assert_eq!(meta_flag_version(&conn, META_METADATA_INDEX_BUILT), 1);

        backfill_metadata_index(&conn, true).expect("rebuild");

        let mut names: Vec<String> = conn
            .prepare("SELECT name || '=' || value FROM metadata_index ORDER BY 1")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "abortTransactionAction.label=Stoppen".to_string(),
                "abortTransactionAction.topicName=Stoppen_Badhuys".to_string(),
            ],
            "the rebuild must replace the raw blob and drop the id, not sit beside them"
        );
    }

    /// `conversation_id` is unique per session, so as a chip it is one entry per
    /// conversation matching that one conversation. It was also what made every
    /// key sorting after it show nothing but "not set" — thousands of unique
    /// values consumed the whole option budget.
    #[test]
    fn a_conversation_id_is_never_offered_as_a_tag() {
        let rows = metadata_index_rows(
            r#"[{"key":"conversation_id","value":"abc-123"},
                {"key":"conversationId","value":"abc-123"},
                {"key":"CURRENT_DATETIME","value":"2026-08-14T09:30:22"},
                {"key":"entryLimit","value":"true"}]"#,
        );
        assert_eq!(rows, vec![("entryLimit".to_string(), "true".to_string())]);
    }
}

/// Conversation-search timings against a real database.
///
/// Not assertions — a measurement harness. Point `CAI_TEST_DB` at a copy of a
/// real conversations database and run:
///   CAI_TEST_DB=/path/to/copy.db cargo test --release perf::search_cost -- --nocapture --ignored
#[cfg(test)]
mod search_perf {
    use super::*;

    fn time_search(conn: &Connection, label: &str, args: &GetSessionsArgs) {
        let started = Instant::now();
        let fq = build_session_filter_query(conn, args).expect("build query");
        let sql = format!(
            "WITH base_sessions AS (SELECT s.* FROM session_summary s {base_where}) \
             {search_cte}, filtered_sessions AS ({filtered_from}) \
             SELECT COUNT(*) FROM filtered_sessions",
            base_where = fq.base_where,
            search_cte = fq.search_cte,
            filtered_from = fq.filtered_from,
        );
        let params: Vec<&dyn ToSql> = fq.param_values.iter().map(|b| b.as_ref()).collect();
        let hits: i64 = conn
            .prepare(&sql)
            .expect("prepare")
            .query_row(params.as_slice(), |r| r.get(0))
            .expect("run");
        println!(
            "{label:<44} {:>6} ms   {hits:>6} sessions   [{}]",
            started.elapsed().as_millis(),
            fq.search_mode
        );
    }

    #[test]
    #[ignore]
    fn search_cost() {
        let Ok(path) = std::env::var("CAI_TEST_DB") else {
            println!("set CAI_TEST_DB to a copy of a real conversations database");
            return;
        };
        let conn = open_db(&path).expect("open test database");
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM interactions", [], |r| r.get(0))
            .unwrap_or(0);
        let entities: i64 = conn
            .query_row("SELECT COUNT(*) FROM entity_index", [], |r| r.get(0))
            .unwrap_or(0);
        println!("{rows} interactions, {entities} indexed entities\n");

        // The ids actually present, so the timings are of a search that hits.
        let article: String = conn
            .query_row(
                "SELECT REPLACE(SUBSTR(article_ids, INSTR(article_ids, 'qa-') + 3), '\"]', '') \
                 FROM interactions WHERE article_ids LIKE '%qa-%' LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap_or_default();
        let dialog: String = conn
            .query_row(
                "SELECT SUBSTR(dialog_paths, INSTR(dialog_paths, ': \"') + 3, \
                        INSTR(SUBSTR(dialog_paths, INSTR(dialog_paths, ': \"') + 3), ':') - 1) \
                 FROM interactions WHERE dialog_paths LIKE '%:%' LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap_or_default();

        let id_args = |q: String| GetSessionsArgs {
            query: Some(q),
            ..Default::default()
        };
        time_search(&conn, &format!("article id qa-{article}"), &id_args(format!("qa-{article}")));
        time_search(&conn, &format!("dialog id dn-{dialog}"), &id_args(format!("dn-{dialog}")));
        time_search(
            &conn,
            "text, user scope",
            &GetSessionsArgs {
                query: Some("openingstijden".to_string()),
                query_scope: Some("user".to_string()),
                ..Default::default()
            },
        );
        time_search(
            &conn,
            "text with punctuation (exact re-check)",
            &GetSessionsArgs {
                query: Some("www.efteling.nl".to_string()),
                query_scope: Some("both".to_string()),
                ..Default::default()
            },
        );
        time_search(
            &conn,
            "entities only",
            &GetSessionsArgs {
                query: Some("wijn".to_string()),
                query_scope: Some("none".to_string()),
                query_entities: Some(true),
                ..Default::default()
            },
        );
        // The expressions: what N leaves actually cost. Each keeps its own FTS
        // narrowing rather than being widened into one scan, so the shape to
        // look for is N × a single leaf and not something worse.
        for expr in [
            "entity:wijn",
            "openingstijden AND parkeren",
            "openingstijden OR parkeren",
            "openingstijden AND NOT parkeren",
            "openingstijden AND ( parkeren OR entity:wijn )",
            "NOT openingstijden",
        ] {
            time_search(
                &conn,
                expr,
                &GetSessionsArgs {
                    query: Some(expr.to_string()),
                    query_scope: Some("user".to_string()),
                    query_entities: Some(false),
                    ..Default::default()
                },
            );
        }
    }
}


/// What a conversations search costs on a large database, with and without a
/// date range — the real page query and the feedback share it is followed by.
///   CAI_TEST_DB=/path/to/copy.db cargo test --release range_perf -- --nocapture --ignored
#[cfg(test)]
mod range_perf {
    use super::*;

    fn time_page(conn: &Connection, args: &GetSessionsArgs) -> (u128, i64) {
        let started = Instant::now();
        let mut fq = build_session_filter_query(conn, args).expect("build");
        fq.param_values.push(Box::new(50i64));
        fq.param_values.push(Box::new(0i64));
        let p_limit = format!("?{}", fq.param_values.len() - 1);
        let p_offset = format!("?{}", fq.param_values.len());
        let sql = sessions_page_sql(&fq, &p_limit, &p_offset);
        let params: Vec<&dyn ToSql> = fq.param_values.iter().map(|b| b.as_ref()).collect();
        let mut stmt = conn.prepare(&sql).expect("prepare");
        let mut rows = stmt.query(params.as_slice()).expect("run");
        let mut total = 0i64;
        while let Some(r) = rows.next().expect("row") {
            total = r.get::<_, i64>(10).unwrap_or(0);
        }
        (started.elapsed().as_millis(), total)
    }

    fn plan(conn: &Connection, args: &GetSessionsArgs) {
        let mut fq = build_session_filter_query(conn, args).expect("build");
        fq.param_values.push(Box::new(50i64));
        fq.param_values.push(Box::new(0i64));
        let p_limit = format!("?{}", fq.param_values.len() - 1);
        let p_offset = format!("?{}", fq.param_values.len());
        let sql = format!("EXPLAIN QUERY PLAN {}", sessions_page_sql(&fq, &p_limit, &p_offset));
        let params: Vec<&dyn ToSql> = fq.param_values.iter().map(|b| b.as_ref()).collect();
        let mut stmt = conn.prepare(&sql).expect("prepare plan");
        let mut rows = stmt.query(params.as_slice()).expect("plan");
        while let Some(r) = rows.next().expect("row") {
            println!("      {}", r.get::<_, String>(3).unwrap_or_default());
        }
    }

    #[test]
    #[ignore]
    fn range_cost() {
        let Ok(path) = std::env::var("CAI_TEST_DB") else {
            println!("set CAI_TEST_DB");
            return;
        };
        let conn = open_db(&path).expect("open");
        let (n, lo, hi): (i64, String, String) = conn
            .query_row(
                "SELECT COUNT(*), MIN(timestamp_start), MAX(timestamp_start) FROM interactions",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        println!("{n} interactions, {lo} → {hi}\n");
        let week = (
            Some("2026-09-13T22:00:00".to_string()),
            Some("2026-09-20T21:59:59".to_string()),
        );
        let old_week = (
            Some("2026-07-05T22:00:00".to_string()),
            Some("2026-07-12T21:59:59".to_string()),
        );
        let only_plans = std::env::var("CAI_PLANS").ok();
        let cases: Vec<(&str, &str, Option<&str>, &str)> = vec![
            ("no query", "all", None, "user"),
            ("text, U", "all", Some("openingstijden"), "user"),
            ("text, B", "all", Some("openingstijden"), "bot"),
            ("common word, U", "all", Some("ik"), "user"),
            ("prefix, U", "all", Some("park"), "user"),
            ("punctuation, both", "all", Some("www.efteling.nl"), "both"),
            ("entity", "all", Some("entity:wijn"), "user"),
            ("two terms AND", "all", Some("openingstijden AND parkeren"), "user"),
            ("term AND NOT", "all", Some("openingstijden AND NOT parkeren"), "user"),
            ("NOT term", "all", Some("NOT openingstijden"), "user"),
            ("genai pill", "genai", None, "user"),
            ("genai + text", "genai", Some("openingstijden"), "user"),
            ("neg pill", "neg_feedback", None, "user"),
            ("neg + text", "neg_feedback", Some("openingstijden"), "user"),
            ("low recog pill", "low_recog", None, "user"),
            ("zero recog + text", "zero_recog", Some("park"), "user"),
        ];
        println!(
            "{:<22} {:>14} {:>14} {:>14} {:>10}",
            "case", "all days", "newest week", "old week", "feedback(wk)"
        );
        let only = std::env::var("CAI_ONLY").ok();
        for (label, filter, q, scope) in &cases {
            if only.as_deref().map_or(false, |o| !label.contains(o)) {
                continue;
            }
            let mk = |r: &(Option<String>, Option<String>)| GetSessionsArgs {
                filter: Some(filter.to_string()),
                query: q.map(|s| s.to_string()),
                query_scope: Some(scope.to_string()),
                date_from: r.0.clone(),
                date_to: r.1.clone(),
                ..Default::default()
            };
            // Each run twice and the second kept: the first pays for the page
            // cache, which is a property of the machine rather than the query.
            // `CAI_EVICT` names a file larger than RAM to read first instead,
            // which empties the OS cache without `sudo purge`: that run is the
            // first search after launch, which is the one people notice.
            let evict = std::env::var("CAI_EVICT").ok();
            let warm = |a: &GetSessionsArgs| {
                if let Some(f) = &evict {
                    let _ = std::process::Command::new("cat")
                        .arg(f)
                        .stdout(std::process::Stdio::null())
                        .status();
                    return time_page(&conn, a);
                }
                time_page(&conn, a);
                time_page(&conn, a)
            };
            let all = warm(&mk(&(None, None)));
            let wk = warm(&mk(&week));
            let ow = warm(&mk(&old_week));
            if let Some(f) = &evict {
                let _ = std::process::Command::new("cat")
                    .arg(f)
                    .stdout(std::process::Stdio::null())
                    .status();
            } else {
                let _ = search_feedback_into(&conn, &mk(&week));
            }
            let t = Instant::now();
            let share = search_feedback_into(&conn, &mk(&week));
            let fb = t.elapsed().as_millis();
            let share_all = if std::env::var("CAI_SHARE_ALL").is_ok() {
                Some(search_feedback_into(&conn, &mk(&(None, None))))
            } else {
                None
            };
            println!("SHARE {label}: week {share:?} all {share_all:?}");
            println!(
                "{label:<22} {:>6}ms {:>6} {:>6}ms {:>6} {:>6}ms {:>6} {:>8}ms",
                all.0, all.1, wk.0, wk.1, ow.0, ow.1, fb
            );
            if only_plans.as_deref().map_or(false, |p| label.contains(p)) {
                println!("    all days:");
                plan(&conn, &mk(&(None, None)));
                println!("    week:");
                plan(&conn, &mk(&week));
                println!("    feedback:");
                let range = if std::env::var("CAI_PLAN_ALL").is_ok() { (None, None) } else { week.clone() };
                let (sql, ps) = search_feedback_sql(&conn, &mk(&range)).unwrap();
                let ps: Vec<&dyn ToSql> = ps.iter().map(|b| b.as_ref()).collect();
                let mut st = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
                let mut rows = st.query(ps.as_slice()).unwrap();
                while let Some(r) = rows.next().unwrap() {
                    println!("      {}", r.get::<_, String>(3).unwrap_or_default());
                }
            }
        }
    }
}

/// Every kind of leaf, alone and combined, timed as the app runs it: the page
/// query, then the positive share that follows it on the same connection.
/// Each statement is interrupted after `CAI_TIMEOUT` seconds (default 20), so
/// a plan that went n × m reads as a timeout instead of a hung harness.
///   CAI_TEST_DB=/path/to/copy.db cargo test --release --lib expr_perf -- --nocapture --ignored
/// `CAI_ONLY` keeps the cases whose label contains it; `CAI_PLANS` prints the
/// plans of those whose label contains it.
#[cfg(test)]
mod expr_perf {
    use super::*;

    fn run_timed<T>(
        conn: &Connection,
        f: impl FnOnce(&Connection) -> Result<T, String>,
    ) -> (u128, Result<T, String>) {
        let secs: u64 = std::env::var("CAI_TIMEOUT").ok().and_then(|s| s.parse().ok()).unwrap_or(20);
        let handle = conn.get_interrupt_handle();
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let d2 = done.clone();
        let watchdog = std::thread::spawn(move || {
            let until = Instant::now() + std::time::Duration::from_secs(secs);
            while Instant::now() < until {
                if d2.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            handle.interrupt();
        });
        let started = Instant::now();
        let out = f(conn);
        let ms = started.elapsed().as_millis();
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = watchdog.join();
        (ms, out)
    }

    fn page(conn: &Connection, args: &GetSessionsArgs) -> Result<i64, String> {
        let mut fq = build_session_filter_query(conn, args)?;
        fq.param_values.push(Box::new(50i64));
        fq.param_values.push(Box::new(0i64));
        let p_limit = format!("?{}", fq.param_values.len() - 1);
        let p_offset = format!("?{}", fq.param_values.len());
        let sql = sessions_page_sql(&fq, &p_limit, &p_offset);
        let params: Vec<&dyn ToSql> = fq.param_values.iter().map(|b| b.as_ref()).collect();
        let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
        let mut rows = stmt.query(params.as_slice()).map_err(|e| e.to_string())?;
        let mut total = 0i64;
        while let Some(r) = rows.next().map_err(|e| e.to_string())? {
            total = r.get::<_, i64>(10).unwrap_or(0);
        }
        Ok(total)
    }

    fn print_plan(conn: &Connection, sql: &str, params: &[Box<dyn ToSql>]) {
        let ps: Vec<&dyn ToSql> = params.iter().map(|b| b.as_ref()).collect();
        let mut st = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let mut rows = st.query(ps.as_slice()).unwrap();
        while let Some(r) = rows.next().unwrap() {
            println!("      {}", r.get::<_, String>(3).unwrap_or_default());
        }
    }

    fn fmt(r: &(u128, Result<i64, String>)) -> String {
        match &r.1 {
            Ok(n) => format!("{:>7}ms {:>6}", r.0, n),
            Err(e) if e.contains("interrupt") => format!("{:>7}ms TIMEOUT", r.0),
            Err(e) => format!("ERR {e}"),
        }
    }

    /// Searches while the launch purge runs beside them: each one's latency,
    /// against the purge's own duration. `CAI_NO_SEARCH` times the purge alone.
    ///   CAI_TEST_DB=copy.db CAI_RETENTION=90 cargo test --release --lib expr_perf::purge_beside_cost -- --nocapture --ignored
    #[test]
    #[ignore]
    fn purge_beside_cost() {
        let Ok(path) = std::env::var("CAI_TEST_DB") else { return };
        let days: i64 = std::env::var("CAI_RETENTION").ok().and_then(|s| s.parse().ok()).unwrap_or(90);
        let conn = open_db(&path).expect("open");
        let entity: String = conn
            .query_row("SELECT name FROM entity_index LIMIT 1", [], |r| r.get(0))
            .unwrap_or_default();
        let db: SharedDbState = Arc::new(Mutex::new(DbState {
            conn: Some(conn),
            path: Some(path.clone()),
            insight_scope: InsightScopeCache::default(),
        }));
        let args = GetSessionsArgs {
            query: Some(format!("entity:\"{entity}\"")),
            query_scope: Some("user".to_string()),
            ..Default::default()
        };
        let purger = {
            let db = db.clone();
            std::thread::spawn(move || {
                let t = Instant::now();
                let r = purge_beside(&db, days);
                (t.elapsed().as_millis(), r.map(|r| r.purged))
            })
        };
        let mut lat = Vec::new();
        while !purger.is_finished() && std::env::var("CAI_NO_SEARCH").is_err() {
            let t = Instant::now();
            let state = db.lock().unwrap();
            let _ = page(state.conn.as_ref().unwrap(), &args);
            drop(state);
            lat.push(t.elapsed().as_millis());
        }
        let (ms, purged) = purger.join().unwrap();
        lat.sort();
        println!(
            "purge: {purged:?} rows in {ms} ms; {} searches meanwhile, median {} ms, slowest {} ms",
            lat.len(),
            lat.get(lat.len() / 2).copied().unwrap_or(0),
            lat.last().copied().unwrap_or(0),
        );
    }

    #[test]
    #[ignore]
    fn expr_cost() {
        let Ok(path) = std::env::var("CAI_TEST_DB") else {
            println!("set CAI_TEST_DB");
            return;
        };
        let conn = open_db(&path).expect("open");
        let (n, lo, hi): (i64, String, String) = conn
            .query_row(
                "SELECT COUNT(*), MIN(timestamp_start), MAX(timestamp_start) FROM interactions",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        println!("{n} interactions, {lo} → {hi}");
        // `CAI_RANGE_DAYS` (3) days in the middle of whatever the database holds.
        let half: f64 = std::env::var("CAI_RANGE_DAYS").ok().and_then(|s| s.parse().ok()).unwrap_or(3.0) / 2.0;
        let range: (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT datetime(julianday(?1) + (julianday(?2) - julianday(?1)) / 2 - ?3), \
                        datetime(julianday(?1) + (julianday(?2) - julianday(?1)) / 2 + ?3)",
                params![lo, hi, half],
                |r| Ok((r.get::<_, String>(0)?.replace(' ', "T").into(), r.get::<_, String>(1)?.replace(' ', "T").into())),
            )
            .unwrap();
        println!("range {:?} → {:?}\n", range.0, range.1);
        let top_entity: Vec<String> = {
            let mut st = conn
                .prepare("SELECT name FROM entity_index GROUP BY name ORDER BY COUNT(*) DESC LIMIT 40")
                .unwrap();
            let v: Vec<String> = st.query_map([], |r| r.get(0)).unwrap().filter_map(|r| r.ok()).collect();
            v
        };
        let common = top_entity.first().cloned().unwrap_or_default();
        let mid = top_entity.get(10).cloned().unwrap_or_default();
        let rare = top_entity.last().cloned().unwrap_or_default();
        let (ctx_name, ctx_val): (String, String) = conn
            .query_row(
                "SELECT name, value FROM context_index GROUP BY 1, 2 ORDER BY COUNT(*) DESC LIMIT 1 OFFSET 3",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap_or_default();
        let (meta_name, meta_val): (String, String) = conn
            .query_row(
                "SELECT name, value FROM metadata_index GROUP BY 1, 2 ORDER BY COUNT(*) DESC LIMIT 1 OFFSET 4",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap_or_default();
        let dialog: String = conn
            .query_row(
                "SELECT SUBSTR(dialog_paths, INSTR(dialog_paths, ': \"') + 3, \
                        INSTR(SUBSTR(dialog_paths, INSTR(dialog_paths, ': \"') + 3), ':') - 1) \
                 FROM interactions WHERE dialog_paths LIKE '%:%' GROUP BY 1 ORDER BY COUNT(*) DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap_or_default();
        let e = |s: &str| format!("entity:\"{s}\"");
        let ctx = format!("ctx:\"{ctx_name}\"=\"{ctx_val}\"");
        let meta = format!("meta:\"{meta_name}\"=\"{meta_val}\"");
        let cases: Vec<(String, &str, String)> = vec![
            ("entity common".into(), "all", e(&common)),
            ("entity mid".into(), "all", e(&mid)),
            ("entity rare".into(), "all", e(&rare)),
            ("entity OR entity".into(), "all", format!("{} OR {}", e(&mid), e(&rare))),
            ("entity AND entity".into(), "all", format!("{} AND {}", e(&common), e(&mid))),
            ("3 entities OR".into(), "all", format!("{} OR {} OR {}", e(&common), e(&mid), e(&rare))),
            ("entity AND text".into(), "all", format!("{} AND parkeren", e(&mid))),
            ("entity AND NOT text".into(), "all", format!("{} AND NOT parkeren", e(&mid))),
            ("NOT entity".into(), "all", format!("NOT {}", e(&common))),
            ("entity AND ctx".into(), "all", format!("{} AND {ctx}", e(&mid))),
            ("entity AND meta".into(), "all", format!("{} AND {meta}", e(&mid))),
            ("entity AND dialog".into(), "all", format!("{} AND dn-{dialog}", e(&mid))),
            ("entity + genai".into(), "genai", e(&mid)),
            ("entity + neg".into(), "neg_feedback", e(&mid)),
            ("entity + any fb".into(), "any_feedback", e(&common)),
            ("entity + low recog".into(), "low_recog", e(&mid)),
            ("entity + zero recog".into(), "zero_recog", e(&mid)),
            ("text".into(), "all", "parkeren".into()),
            ("text AND text".into(), "all", "openingstijden AND parkeren".into()),
            ("dialog".into(), "all", format!("dn-{dialog}")),
            ("dialog OR text".into(), "all", format!("dn-{dialog} OR parkeren")),
            ("ctx".into(), "all", ctx.clone()),
            ("meta".into(), "all", meta.clone()),
            ("ctx AND text".into(), "all", format!("{ctx} AND parkeren")),
            ("meta OR text".into(), "all", format!("{meta} OR parkeren")),
            ("NOT ctx".into(), "all", format!("NOT {ctx}")),
            ("meta + neg".into(), "neg_feedback", meta.clone()),
        ];
        let only = std::env::var("CAI_ONLY").ok();
        let plans = std::env::var("CAI_PLANS").ok();
        println!(
            "{:<22} {:>22} {:>12} | {:>22} {:>12}",
            "case", "all: list", "share", "range: list", "share"
        );
        for (label, filter, q) in &cases {
            if only.as_deref().map_or(false, |o| !label.contains(o)) {
                continue;
            }
            let mk = |r: &(Option<String>, Option<String>)| GetSessionsArgs {
                filter: Some(filter.to_string()),
                query: Some(q.clone()),
                query_scope: Some("user".to_string()),
                date_from: r.0.clone(),
                date_to: r.1.clone(),
                ..Default::default()
            };
            let mut cols = Vec::new();
            for r in [(None, None), range.clone()] {
                let a = mk(&r);
                let _ = run_timed(&conn, |c| page(c, &a)); // warm the cache
                let p = run_timed(&conn, |c| page(c, &a));
                let s = run_timed(&conn, |c| search_feedback_into(c, &a).map(|x| x.0));
                cols.push(format!("{} {:>12}", fmt(&p), fmt(&s)));
            }
            println!("{label:<22} {} | {}", cols[0], cols[1]);
            if plans.as_deref().map_or(false, |p| label.contains(p)) {
                let a = if std::env::var("CAI_PLAN_RANGE").is_ok() { mk(&range) } else { mk(&(None, None)) };
                let mut fq = build_session_filter_query(&conn, &a).unwrap();
                fq.param_values.push(Box::new(50i64));
                fq.param_values.push(Box::new(0i64));
                let p_limit = format!("?{}", fq.param_values.len() - 1);
                let p_offset = format!("?{}", fq.param_values.len());
                println!("    list:");
                print_plan(&conn, &sessions_page_sql(&fq, &p_limit, &p_offset), &fq.param_values);
                println!("    share:");
                let (sql, ps) = search_feedback_sql(&conn, &a).unwrap();
                print_plan(&conn, &sql, &ps);
            }
        }
    }
}

#[cfg(test)]
mod collection_folder_export_tests {
    use super::*;

    #[test]
    fn a_name_cannot_leave_the_chosen_folder() {
        assert_eq!(collection_file_stem("../../etc/passwd"), "_.._etc_passwd");
        assert_eq!(collection_file_stem("a\\b:c"), "a_b_c");
        assert_eq!(collection_file_stem("..."), "collection");
        assert_eq!(collection_file_stem("  "), "collection");
        assert_eq!(collection_file_stem("Parkeren "), "Parkeren");
    }

    #[test]
    fn repeated_names_are_numbered_not_overwritten() {
        let names = vec!["FAQ".to_string(), "faq".to_string(), "FAQ".to_string(), "Other".to_string()];
        assert_eq!(
            collection_file_names(&names),
            vec!["FAQ.json", "faq (2).json", "FAQ (3).json", "Other.json"]
        );
    }

    #[test]
    fn a_page_title_is_read_from_the_head() {
        assert_eq!(
            html_title("<html><head><TITLE>\n Pagina  niet gevonden &amp; zo\n</TITLE></head>").as_deref(),
            Some("Pagina niet gevonden & zo")
        );
        assert_eq!(html_title("<html><body>no title</body>"), None);
        assert_eq!(html_title("<title>  </title>"), None);
    }

    #[test]
    fn only_http_urls_are_checked() {
        assert!(url_check_target("https://example.com/a.png").is_ok());
        assert!(url_check_target("http://example.com").is_ok());
        assert!(url_check_target("file:///etc/passwd").is_err());
        assert!(url_check_target("javascript:alert(1)").is_err());
        assert!(url_check_target("not a url").is_err());
    }
}
