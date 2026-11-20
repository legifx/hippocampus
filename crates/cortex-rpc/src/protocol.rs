//! Wire protocol.
//!
//! Every client — GUI, CLI, MCP server, plugins — speaks exactly this. There is no privileged
//! side channel and no second protocol for "internal" clients; that is what keeps the surfaces
//! from drifting apart (build prompt, M3 Definition of Done §5).
//!
//! Framing is newline-delimited JSON: one JSON value per line. It is trivially debuggable with
//! `socat` and needs no length-prefix state machine.

use cortex_core::ids::NodeId;
use cortex_core::model::{AuditEntry, Episode, Node, QueryMode, ScoreBreakdown, SearchHit};
use serde::{Deserialize, Serialize};

/// JSON-RPC 2.0 request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub jsonrpc: Version,
    /// Absent for notifications, which expect no response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<serde_json::Value>,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<serde_json::Value>,
}

/// JSON-RPC 2.0 response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub jsonrpc: Version,
    pub id: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl Response {
    pub fn ok(id: serde_json::Value, result: serde_json::Value) -> Self {
        Self {
            jsonrpc: Version,
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: serde_json::Value, error: RpcError) -> Self {
        Self {
            jsonrpc: Version,
            id,
            result: None,
            error: Some(error),
        }
    }
}

/// The literal string `"2.0"`, enforced at the type level so a malformed version cannot be
/// silently accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Version;

impl Serialize for Version {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str("2.0")
    }
}

impl<'de> Deserialize<'de> for Version {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        if s == "2.0" {
            Ok(Version)
        } else {
            Err(serde::de::Error::custom(format!(
                "unsupported jsonrpc version: {s}"
            )))
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

impl RpcError {
    // Standard JSON-RPC codes.
    pub const PARSE_ERROR: i32 = -32700;
    pub const INVALID_REQUEST: i32 = -32600;
    pub const METHOD_NOT_FOUND: i32 = -32601;
    pub const INVALID_PARAMS: i32 = -32602;
    pub const INTERNAL_ERROR: i32 = -32603;

    // Application codes. Kept well away from the reserved range.
    /// The Agent Surface is switched off (hard rule R7).
    pub const AGENT_SURFACE_DISABLED: i32 = 1001;
    /// The operation was refused by the policy engine.
    pub const POLICY_REFUSED: i32 = 1002;
    /// The operation requires a confirmed dry-run plan first.
    pub const DRY_RUN_REQUIRED: i32 = 1003;

    /// The operation would work, if somebody with an administrator's password said so.
    ///
    /// Its own code because it is the one refusal a *client* can do something about: a window
    /// with a session can ask, where the daemon must never wait on a human. A page that had to
    /// recognise this by reading the message would break the first time the wording changed.
    pub const NEEDS_AUTHORISATION: i32 = 1004;

    /// The answer was produced, and it is too large to send.
    ///
    /// The protocol is newline-delimited JSON with a line limit, so an oversized reply cannot
    /// be written at all. Before this code existed the daemon simply failed to write it and the
    /// caller waited for an answer that was never coming — a hang, which is a worse failure
    /// than an error because it does not localise itself. A caller that sees this should ask
    /// for less: every method capable of producing a large answer takes a `limit`.
    pub const RESULT_TOO_LARGE: i32 = 1005;

    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn method_not_found(method: &str) -> Self {
        Self::new(Self::METHOD_NOT_FOUND, format!("unknown method: {method}"))
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(Self::INVALID_PARAMS, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(Self::INTERNAL_ERROR, message)
    }
}

// ---------------------------------------------------------------------------
// Method parameter and result types.
//
// These are shared by the daemon and every client, so neither side hand-rolls JSON. A method
// added here without a matching handler is a compile-time-visible gap, not a runtime surprise.
// ---------------------------------------------------------------------------

/// Method names, in one place so clients cannot invent a typo'd variant.
pub mod method {
    pub const PING: &str = "ping";
    pub const STATUS: &str = "status";
    pub const SEARCH: &str = "search";
    pub const NODE_GET: &str = "node.get";
    pub const EPISODE_APPEND: &str = "episode.append";
    pub const EPISODES_RECENT: &str = "episodes.recent";
    pub const INDEX_PATH: &str = "index.path";
    pub const SEARCH_EXPLAIN: &str = "search.explain";
    /// Sent by the daemon, unsolicited, when a search's results improve after they were
    /// delivered. Never called by a client (D7).
    pub const SEARCH_UPDATE: &str = "search.update";
    pub const EXTRACT_STATUS: &str = "extract.status";
    pub const REBUILD_INDEX: &str = "rebuild.index";
    pub const CANONICAL_DUMP: &str = "canonical.dump";
    pub const MODEL_STATUS: &str = "model.status";
    pub const MODEL_RELOAD: &str = "model.reload";
    pub const EXTRACT_REQUEUE: &str = "extract.requeue";
    pub const ACTIVITY_PING: &str = "activity.ping";
    pub const WATCH_STATUS: &str = "watch.status";
    pub const ZONES_LIST: &str = "zones.list";
    pub const ZONE_SET_COLOR: &str = "zone.set_color";
    pub const RECONCILE: &str = "reconcile";
    pub const SHUTDOWN: &str = "shutdown";

    // The Agent Surface's own controls (hard rules R7 and R8). These are not agent tools —
    // they are how a human governs the agent tools, and they answer whether the surface is
    // open regardless of whether it is.
    pub const AGENT_STATUS: &str = "agent.status";
    pub const AGENT_SET_ENABLED: &str = "agent.set_enabled";
    pub const INDEX_SET_PAUSED: &str = "index.set_paused";
    pub const AUDIT_RECENT: &str = "audit.recent";
    /// Everything the start screen shows: the index at a glance, how the Agent Surface has been
    /// used, and what the last consolidation pass did. One call rather than eight, because the
    /// window must not add numbers up (D4) and a start screen that fires eight reads is a start
    /// screen that flickers.
    pub const STATS_OVERVIEW: &str = "stats.overview";

    /// Name yourself. Everything after it on this connection is attributed to that actor, in
    /// episodes and in the audit log. A connection that never names itself is `unknown`, not
    /// `human`: since D117 an unclaimed connection cannot create an instruction, and `identify`
    /// is how a surface that speaks for a person says so.
    pub const IDENTIFY: &str = "identify";

    // The agent tools themselves. `fs.write`, `fs.move` and `fs.trash` are gated: called
    // without a plan id they return a plan and change nothing.
    pub const FS_LIST: &str = "fs.list";
    /// Where a person would like to start: home, their folders, the drives, and one row for
    /// everything technical. See `cortex-agent/src/places.rs` for why the daemon decides this.
    pub const FS_PLACES: &str = "fs.places";
    pub const FS_READ: &str = "fs.read";
    /// What opens this file: the type the desktop's own database gives it, and the applications
    /// that claim that type, the default first. The daemon reads the association files; running
    /// the application belongs to whichever surface has a session (D49).
    pub const APPS_FOR_PATH: &str = "apps.for_path";
    /// Record which application opens a type, in the file the rest of the desktop reads.
    /// Refused for agents whatever the allow-list says — see `Surface::apps_set_default`.
    pub const APPS_SET_DEFAULT: &str = "apps.set_default";
    /// Mount a volume that is plugged in and not mounted, and answer with where it landed.
    /// Refused for agents: it is a hardware operation on somebody's desk, not a path a policy
    /// can be written about.
    pub const FS_MOUNT: &str = "fs.mount";
    /// Unmount one, optionally powering off the drive so it can be unplugged. Refused for
    /// agents, and the power-off is refused for a disk that cannot be unplugged.
    pub const FS_UNMOUNT: &str = "fs.unmount";
    pub const FS_STAT: &str = "fs.stat";
    pub const FS_WRITE: &str = "fs.write";
    pub const FS_MOVE: &str = "fs.move";
    pub const FS_TRASH: &str = "fs.trash";
    pub const UNDO: &str = "undo";

    // The operations a file manager needs and an agent may also use. `fs.transfer` answers with
    // a handle rather than a result, because copying can take a minute.
    pub const FS_TRANSFER: &str = "fs.transfer";
    /// Unpack an archive. Answers with a handle like `fs.transfer`, and reports on the same
    /// two notifications, because it is the same kind of thing to whoever started it.
    pub const FS_EXTRACT: &str = "fs.extract";

    // The view layer (M10). One row stream, several sources: a directory is one query among
    // them rather than the ground truth the other calls are measured against.
    /// Open a view over a source, and answer with rows in one shape whatever produced them.
    pub const VIEW_OPEN: &str = "view.open";
    /// A better order for a view already answered, once the reranker has run. Never called.
    pub const VIEW_UPDATE: &str = "view.update";
    /// Why a row is where it is, and what has happened to it. One call for the sidebar's two
    /// questions, because they are asked at the same moment about the same file (M10 step 4).
    pub const NODE_WHY: &str = "node.why";
    pub const FS_MKDIR: &str = "fs.mkdir";
    pub const FS_RENAME: &str = "fs.rename";
    pub const OPERATION_CANCEL: &str = "operation.cancel";
    /// Sent by the daemon while a transfer runs, throttled to ten a second. Never called.
    pub const TRANSFER_PROGRESS: &str = "transfer.progress";
    /// Sent once when a transfer ends, however it ended. Never called.
    pub const TRANSFER_DONE: &str = "transfer.done";

    // Memory. These write to the brain and never to a file, so they are gated by the kill
    // switch and audited, but not by the write allow-list (R6).
    pub const BRAIN_SEARCH: &str = "brain.search";
    pub const BRAIN_ANNOTATE: &str = "brain.annotate";
    pub const BRAIN_PIN: &str = "brain.pin";
    pub const BRAIN_FORGET: &str = "brain.forget";
    pub const BRAIN_LINK: &str = "brain.link";
    pub const BRAIN_NEIGHBORS: &str = "brain.neighbors";
    pub const BRAIN_TIMELINE: &str = "brain.timeline";
    pub const BRAIN_WORKING_SET: &str = "brain.working_set";
    pub const BRAIN_DIFF: &str = "brain.diff";
    pub const BRAIN_RECALL: &str = "brain.recall";
    pub const BRAIN_EXPLAIN: &str = "brain.explain";
    /// The whole brain in one answer, for a visualisation. A read, and a large one.
    pub const BRAIN_GRAPH: &str = "brain.graph";
    /// Run a consolidation pass: replay, associate, score, tier. Writes to the brain only.
    pub const BRAIN_CONSOLIDATE: &str = "brain.consolidate";
    /// The last consolidation report, without running one.
    pub const BRAIN_REPORT: &str = "brain.report";

    // The agent brain (M11). Writes to the brain, never to a file, so the same rule applies:
    // gated by the kill switch, audited, and not subject to the write allow-list (R6).
    /// Write a memory. The scope is resolved from the caller's identity, never taken verbatim.
    pub const BRAIN_REMEMBER: &str = "brain.remember";
    /// A context pack: budgeted, deduplicated and attributed. The tool an agent reaches for
    /// first, and the one M11 exists to provide.
    pub const BRAIN_CONTEXT: &str = "brain.context";
    /// Report which items of a pack helped and which were noise. The learning signal (D76).
    pub const BRAIN_OUTCOME: &str = "brain.outcome";
    /// List memories. An agent sees its own scopes; only a human may ask for all of them.
    pub const BRAIN_MEMORIES: &str = "brain.memories";
    /// Mark one memory as replaced by another.
    pub const BRAIN_SUPERSEDE: &str = "brain.supersede";
    /// Delete a memory, recording the deletion so that it survives a rebuild (D78).
    pub const BRAIN_FORGET_MEMORY: &str = "brain.forget_memory";

    /// Open an agent session, so that attribution can answer "this task" rather than "this
    /// agent, some time in the last year".
    pub const AGENT_SESSION_BEGIN: &str = "agent.session.begin";
    pub const AGENT_SESSION_END: &str = "agent.session.end";
    pub const AGENT_SESSIONS: &str = "agent.sessions";

    /// M7. Federation is a daemon concern with no window of its own: these three are what the
    /// CLI needs to answer "is it syncing, and if not, why not", and to make it try now.
    pub const SYNC_STATUS: &str = "sync.status";
    pub const SYNC_NOW: &str = "sync.now";
    pub const SYNC_REPLAY: &str = "sync.replay";
    /// The live pulse: what is being asked of and written to the brain right now, by whom, and
    /// in which zone. In memory only and never persisted — a view, not a record (the audit log
    /// is the record). Not an agent tool.
    pub const BRAIN_ACTIVITY: &str = "brain.activity";
    /// The curator: a question in, the few items that answer it out, chosen and — when a local
    /// decision model is configured and reachable — explained in one line each.
    pub const BRAIN_ASK: &str = "brain.ask";
    /// A backup of the store, taken while the daemon runs. Refused to agents.
    pub const STORE_BACKUP: &str = "store.backup";
    /// The services around the brain in one answer: the curator, the backups, federation.
    pub const BRAIN_SERVICES: &str = "brain.services";

    /// Every method this build serves. Used by `status` so a client can discover the surface.
    /// Methods that may be answered out of order, concurrently with each other.
    ///
    /// **An allow-list, so that a new method is serialised until somebody has thought about
    /// it.** The condition is not "reads nothing" — it is **the answer does not depend on
    /// having happened before or after its neighbours.** Nothing here writes a file, and what
    /// it may write to the index is bounded by that condition rather than by a table name.
    ///
    /// Most of them write only an audit row. `brain.context` (M11) writes three things — the
    /// pack, its items, and a retrieval count on each memory it contained — and is on the list
    /// anyway, deliberately, because every one of those is append-only against an identifier
    /// this call has just minted, or a counter whose increments commute. Two packs built at the
    /// same instant cannot disagree about anything. **This was worth stating rather than
    /// assuming:** the rule as first written said "beyond an audit row", M11 broke it, and
    /// nothing failed — a condition that is silently violated is a condition that has stopped
    /// meaning anything, and the fix is to say what it actually is.
    ///
    /// The cost of *not* having it here is real: a pack is about nine milliseconds, and
    /// serialising it behind a preview would put it in exactly the queue this list exists to
    /// break up.
    ///
    /// The reason this exists: a connection used to answer one request at a time, so a single
    /// slow call held up everything queued behind it. The journal shows the signature clearly —
    /// a `search`, a `brain.neighbors` and an `fs.read` all reporting **152 ms** and all
    /// finishing within 0.4 ms of each other. They were not slow. They were in a queue. That is
    /// what scrolling a result list feels like: every row asks for its neighbours and its
    /// preview, and each one waits behind the last.
    ///
    /// Writes stay in order on purpose. `fs.transfer`, `undo` and the rest have an order that
    /// means something — an undo undoes the previous thing — and making them concurrent would
    /// be a much larger claim than "these reads are independent".
    pub fn is_concurrent(method: &str) -> bool {
        matches!(
            method,
            PING | STATUS
                | SEARCH
                | SEARCH_EXPLAIN
                | NODE_GET
                | EPISODES_RECENT
                | EXTRACT_STATUS
                | MODEL_STATUS
                | WATCH_STATUS
                | ZONES_LIST
                | AGENT_STATUS
                | BRAIN_GRAPH
                | BRAIN_REPORT
                | BRAIN_ACTIVITY
                | BRAIN_SERVICES
                // The curator reads, and writes only the pack records `brain.context` writes,
                // for the same reason that one is here: a slow model must not hold up a preview.
                | BRAIN_ASK
                | AUDIT_RECENT
                | STATS_OVERVIEW
                | FS_LIST
                // `view.open` reads exactly what `search` and `fs.list` read, through the same
                // code, and answers a question that does not depend on its neighbours.
                | VIEW_OPEN
                | NODE_WHY
                | FS_PLACES
                | FS_READ
                | FS_STAT
                | APPS_FOR_PATH
                | BRAIN_SEARCH
                | BRAIN_NEIGHBORS
                | BRAIN_TIMELINE
                | BRAIN_WORKING_SET
                // Reads, and the pack is the expensive one: it runs two arms and a
                // diversification pass, and an agent asking for it must not hold up the window
                // asking for a preview.
                | BRAIN_MEMORIES
                | BRAIN_CONTEXT
                | AGENT_SESSIONS
        )
    }

    pub const ALL: &[&str] = &[
        PING,
        STATUS,
        SEARCH,
        NODE_GET,
        EPISODE_APPEND,
        EPISODES_RECENT,
        INDEX_PATH,
        SEARCH_EXPLAIN,
        EXTRACT_STATUS,
        EXTRACT_REQUEUE,
        REBUILD_INDEX,
        CANONICAL_DUMP,
        MODEL_STATUS,
        MODEL_RELOAD,
        ACTIVITY_PING,
        WATCH_STATUS,
        ZONES_LIST,
        ZONE_SET_COLOR,
        RECONCILE,
        SHUTDOWN,
        AGENT_STATUS,
        AGENT_SET_ENABLED,
        INDEX_SET_PAUSED,
        AUDIT_RECENT,
        STATS_OVERVIEW,
        IDENTIFY,
        FS_LIST,
        FS_PLACES,
        FS_READ,
        FS_STAT,
        APPS_FOR_PATH,
        APPS_SET_DEFAULT,
        FS_WRITE,
        FS_MOVE,
        FS_TRASH,
        FS_TRANSFER,
        FS_EXTRACT,
        VIEW_OPEN,
        NODE_WHY,
        FS_MKDIR,
        FS_RENAME,
        FS_MOUNT,
        FS_UNMOUNT,
        OPERATION_CANCEL,
        UNDO,
        BRAIN_SEARCH,
        BRAIN_ANNOTATE,
        BRAIN_PIN,
        BRAIN_FORGET,
        BRAIN_LINK,
        BRAIN_NEIGHBORS,
        BRAIN_TIMELINE,
        BRAIN_WORKING_SET,
        BRAIN_GRAPH,
        BRAIN_CONSOLIDATE,
        BRAIN_REPORT,
        BRAIN_REMEMBER,
        BRAIN_CONTEXT,
        BRAIN_OUTCOME,
        BRAIN_MEMORIES,
        BRAIN_SUPERSEDE,
        BRAIN_FORGET_MEMORY,
        AGENT_SESSION_BEGIN,
        AGENT_SESSION_END,
        AGENT_SESSIONS,
        SYNC_STATUS,
        SYNC_NOW,
        SYNC_REPLAY,
        BRAIN_DIFF,
        BRAIN_RECALL,
        BRAIN_EXPLAIN,
        BRAIN_ACTIVITY,
        BRAIN_ASK,
        STORE_BACKUP,
        BRAIN_SERVICES,
    ];
}

/// How perception is doing. Degradation must be visible, per decision D20.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchStatusResult {
    /// False when no watcher could be started at all; the index then relies purely on
    /// periodic reconciliation.
    pub active: bool,
    pub watched_dirs: usize,
    pub budget: usize,
    /// True when the budget was hit, so some subtree is unwatched.
    pub degraded: bool,
    pub unwatched: usize,
    /// Times the kernel queue overflowed. Any value above zero means events were lost and a
    /// reconcile was triggered.
    pub overflows: u64,
    pub paused: bool,
    /// Paths being watched.
    pub roots: Vec<String>,
    pub last_reconcile: Option<ReconcileSummary>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ReconcileSummary {
    pub added: u64,
    pub updated: u64,
    pub removed: u64,
    pub renamed: u64,
    pub unchanged: u64,
    pub skipped: u64,
}

/// One spatial zone. See decision D15.
///
/// Only the hue travels: saturation and lightness are fixed by the theme, so no zone can be
/// louder than another. The name and icon are what make the colour redundant rather than
/// load-bearing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZoneInfo {
    pub id: i64,
    pub root_path: String,
    pub name: String,
    pub color_hue: u16,
    pub icon: Option<String>,
    /// True when the user chose this colour, so regeneration leaves it alone.
    pub user_override: bool,
    /// Nodes currently assigned to this zone.
    pub node_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZonesListResult {
    pub zones: Vec<ZoneInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZoneSetColorParams {
    pub id: i64,
    /// Hue in degrees, 0–359.
    pub hue: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReconcileParams {
    /// Reconcile only this path. Defaults to every configured root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReconcileResult {
    pub summary: ReconcileSummary,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PingResult {
    pub pong: bool,
    pub version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusResult {
    pub version: String,
    pub schema_version: i64,
    pub uptime_secs: u64,
    pub database: String,
    pub files: i64,
    pub dirs: i64,
    pub chunks: i64,
    pub episodes: i64,
    pub embeddings: i64,
    pub outbox_pending: i64,
    /// Whether the Agent Surface is currently accepting agent traffic (rule R7).
    pub agent_surface_enabled: bool,
    /// Paths held in the in-memory path index.
    pub indexed_paths: usize,
    /// Approximate heap used by the path index, so the memory budget is observable.
    pub index_memory_bytes: usize,
    pub watcher: Option<WatchStatusResult>,
    pub methods: Vec<String>,
}

/// What `stats.overview` takes.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StatsOverviewParams {
    /// The window the activity numbers cover, in seconds. `None` is the daemon's own choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_secs: Option<i64>,
}

impl StatsOverviewParams {
    /// The window to use, clamped to what the daemon is willing to count.
    ///
    /// Clamped rather than refused: a window is a question about a time range, not a command,
    /// and a start screen that asks for an odd one should get an answer it can print — with the
    /// window it actually got, which travels back in `Overview::window_label`.
    pub fn window_secs(&self) -> i64 {
        const MIN: i64 = 3_600;
        const MAX: i64 = 30 * 86_400;
        self.window_secs.unwrap_or(86_400).clamp(MIN, MAX)
    }
}

/// The answer to `stats.overview`.
///
/// The payload itself is [`cortex_core::overview::Overview`] rather than a second struct here:
/// the daemon and every client share those types, and a copy declared for the wire is a copy
/// that drifts from the one the store fills. The name is the wire name.
pub type StatsOverviewResult = cortex_core::overview::Overview;

/// What `view.open` takes.
///
/// One method for every kind of place. The source decides what is read; `order` and `limit` mean
/// the same thing whatever it is, which is the point — a client that can open a directory can
/// open a concept without learning a second call.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewOpenParams {
    pub source: cortex_core::view::Source,
    /// How to order it. Absent means the source's own default: names for a directory, relevance
    /// for a query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<cortex_core::view::Order>,
    #[serde(default)]
    pub reverse: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    /// Follow up with a reranked order as a `view.update`. Query sources only; defaults to the
    /// daemon's configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rerank: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchParams {
    pub query: String,
    /// `Auto` — the default — lets the daemon detect the mode, so the heuristic lives in one
    /// place instead of in every client.
    #[serde(default)]
    pub mode: QueryMode,
    #[serde(default)]
    pub limit: Option<usize>,
    /// Treat the last word as a prefix, which is what makes results appear while the user is
    /// still typing. Defaults to true; a benchmark or a goldset run turns it off to measure
    /// exact matching.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<bool>,
    /// Follow up with a reranked list. Defaults to the daemon's configuration; a client that
    /// will not wait for it should turn it off so the daemon does not spend the inference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rerank: Option<bool>,
}

/// A better answer to a search that has already been answered.
///
/// Sent as a JSON-RPC notification, so it has no id of its own and carries the id of the request
/// it refines. A client that does not wait for it loses nothing: the first answer was complete.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchUpdateParams {
    /// The `id` of the `search` request these results replace.
    pub request_id: serde_json::Value,
    pub hits: Vec<SearchHit>,
    /// Milliseconds the reranker took, measured from when the first answer was sent.
    pub elapsed_ms: u64,
    pub model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub hits: Vec<SearchHit>,
    /// The mode that actually ran. Not necessarily the one that was asked for: `Auto` is
    /// resolved server-side, and a mode whose machinery is not built yet degrades to one that
    /// is. A client that shows the mode must show this one.
    pub mode: QueryMode,
    /// Milliseconds spent server-side. The latency budgets are the specification, so the
    /// protocol reports the number rather than making clients guess it.
    pub elapsed_ms: u64,
    /// True when a later, better-ranked update is still coming (reranking, from M2).
    pub partial: bool,
}

/// Why a particular node ranked where it did — or did not appear at all.
///
/// Without this the search is neither debuggable nor trustworthy: "it did not find my file" has
/// half a dozen causes, and only the daemon can tell them apart.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchExplainParams {
    pub query: String,
    #[serde(default)]
    pub mode: QueryMode,
    /// The node to explain, by path or by id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<NodeId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchExplainResult {
    /// The query as it was searched, after any mode prefix was stripped.
    pub query: String,
    pub mode: QueryMode,
    /// The FTS5 expression the content arm ran, when it ran one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expression: Option<String>,
    pub node: Option<Node>,
    /// Position in the result list, one-based. `None` when it did not make the list.
    pub rank: Option<u32>,
    pub score: Option<ScoreBreakdown>,
    pub path_candidates: usize,
    pub lexical_candidates: usize,
    pub vector_candidates: usize,
    /// Why the vector arm did not run, when it did not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vector_note: Option<String>,
    pub extract_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extract_note: Option<String>,
    pub chunks: usize,
    /// When the node explained is a memory rather than a file (M11).
    ///
    /// A memory has no path and does not compete in the file ranking, so the rank and the score
    /// above are legitimately absent for one — and an explanation that only said "did not
    /// appear" would be true and useless. What is worth knowing about a memory is its scope,
    /// what it has earned, and whether something has replaced it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<cortex_core::memory::Memory>,
    /// Plain sentences, in the order they should be read. The point of the whole method.
    pub reasons: Vec<String>,
}

/// How far content extraction has got. The counterpart to `watch.status` for the replay stage.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractStatusResult {
    /// False when no content root is configured, in which case nothing is extracted at all —
    /// the default, and rule R3's whole point.
    pub enabled: bool,
    pub content_roots: Vec<String>,
    pub pending: i64,
    pub done: i64,
    pub skipped: i64,
    pub failed: i64,
    pub chunks: i64,
    /// Counters since this daemon started.
    pub files_extracted: u64,
    pub files_unchanged: u64,
    pub chunks_written: u64,
    pub chunks_reused: u64,
    pub chunks_deleted: u64,
    pub busy_ms: u64,
    /// Seconds since a client last reported human activity. Drives the CPU share.
    pub idle_secs: u64,
    /// Whether the daemon currently considers a human present. Sent rather than derived,
    /// because the threshold is configuration the client does not have.
    pub user_active: bool,
    pub cpu_share: f64,
    pub paused: bool,
}

/// The embedding model, the vector index, and how far the two have got.
///
/// One method rather than three, because the questions people actually ask — "is semantic search
/// working", "why not", "how far along is it" — are answered by the same handful of numbers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelStatusResult {
    pub enabled: bool,
    pub model: String,
    /// Whether an embedder is loaded right now.
    pub loaded: bool,
    pub backend: Option<String>,
    pub dim: Option<usize>,
    /// Why it is not loaded, when it is not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub model_present: bool,
    pub runtime_present: bool,
    /// Which runtime build is installed — the CPU one or the CUDA one.
    pub runtime_id: String,
    pub runtime_is_cuda: bool,
    pub model_dir: String,
    pub runtime_path: String,
    /// Bytes the model would take to download, for a client that wants to warn first.
    pub download_bytes: u64,

    pub vectors_in_index: usize,
    /// The memory collection's size. A second file with a second rebuild path (M11, D75).
    #[serde(default)]
    pub memory_vectors_in_index: usize,
    pub chunks_total: i64,
    pub chunks_embedded: i64,
    /// Chunks still waiting for a vector. Zero and `caught_up` together mean semantic search
    /// covers the whole corpus.
    pub chunks_pending: i64,
    pub caught_up: bool,

    /// Counters since this daemon started.
    pub embedded_this_run: u64,
    pub stale: u64,
    pub failures: u64,
    pub busy_ms: u64,
}

/// Throw the index away and derive it again from the filesystem (rule R10).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RebuildParams {
    /// Also drop the vectors. They are keyed by content hash and survive a rebuild by default,
    /// which is what makes it affordable — dropping them means re-running the model over the
    /// whole corpus.
    #[serde(default)]
    pub drop_embeddings: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RebuildResult {
    /// Nodes re-derived from the filesystem.
    pub indexed: u64,
    /// Explicit assertions — annotations, links, pins — put back from the episode log. They
    /// are not derivable from the filesystem, so a rebuild has to replay them (R10).
    #[serde(default)]
    pub assertions_replayed: usize,
    /// Assertions whose target no longer exists. Dropped rather than invented, and counted so
    /// the loss is visible.
    #[serde(default)]
    pub assertions_dropped: usize,
    /// Chunks still to be extracted. Extraction runs in the background, so a rebuild returns
    /// before the index is complete — poll `extract.status` to see it finish.
    pub extraction_pending: i64,
    pub embeddings_kept: i64,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanonicalDumpResult {
    /// One line per indexed path: stat, content hash, extraction state and every chunk hash.
    /// Stable across rebuilds by construction — ids and discovery times are left out.
    pub dump: String,
    pub lines: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelReloadResult {
    pub loaded: bool,
    pub backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractRequeueResult {
    pub requeued: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivityPingResult {
    pub idle_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeGetParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<NodeId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeGetResult {
    pub node: Option<Node>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpisodeAppendParams {
    pub actor: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<NodeId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default)]
    pub metadata: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpisodesRecentParams {
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpisodesRecentResult {
    pub episodes: Vec<Episode>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexPathParams {
    pub path: String,
    /// Metadata only. Content extraction is opt-in and arrives in M2 (rule R3).
    #[serde(default)]
    pub recursive: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexPathResult {
    pub indexed: u64,
    pub skipped: u64,
    pub elapsed_ms: u64,
}


// ---------------------------------------------------------------------------
// Agent Surface governance (R7, R8).
// ---------------------------------------------------------------------------

/// What the Agent Surface will and will not do right now.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentStatusResult {
    /// The effective answer: are agent tools being served?
    pub enabled: bool,
    /// What the configuration file permits. When this is false, `enabled` cannot be turned
    /// back on over RPC — a switch thrown in a file is not undone by a message (D32).
    pub configured_enabled: bool,
    pub indexing_paused: bool,
    pub require_dry_run: bool,
    /// The paths agents may mutate, resolved. Empty means no mutation is possible at all.
    pub write_allowlist: Vec<String>,
    /// How many operations could still be undone.
    pub undo_depth: i64,
    pub audit_entries: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentSetEnabledParams {
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexSetPausedParams {
    pub paused: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexSetPausedResult {
    pub paused: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditRecentParams {
    #[serde(default)]
    pub limit: Option<usize>,
    /// Restrict to one actor, e.g. `agent:claude`.
    #[serde(default)]
    pub actor: Option<String>,
    /// Only the calls that were turned away. Usually the interesting ones.
    #[serde(default)]
    pub refused_only: bool,
    /// Only entries newer than this id. What a live view passes so that a poll on a quiet
    /// daemon costs an empty answer instead of the last eighty rows and their arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditRecentResult {
    pub entries: Vec<AuditEntry>,
    /// Total rows in the log, so a client can say "showing 20 of 4 812".
    pub total: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdentifyParams {
    /// An agent session this connection is resuming, if it has one already.
    ///
    /// Optional: a client that has not opened a session yet says nothing and calls
    /// `agent.session.begin`, which binds one to the connection from then on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// `human`, `system`, or an agent's name. A bare name is taken as an agent name — nothing
    /// verifies the claim, and the value of it is attribution, not access control.
    pub actor: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdentifyResult {
    pub actor: String,
    /// Whether the agent tools will answer this connection at all.
    pub agent_surface_enabled: bool,
}

/// `brain.recall`: a fragment in, a context out.
///
/// Search answers "which files match these words". Recall answers "what belongs with this",
/// which is search followed by a walk of the associative graph around what it found — pattern
/// completion rather than retrieval (CA3 in the analogy the project is named after).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecallParams {
    /// The fragment. A phrase, a filename, a half-remembered sentence.
    pub cue: String,
    /// How far to walk out from each hit.
    #[serde(default)]
    pub depth: Option<u32>,
    /// How many hits to expand around.
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecallResult {
    /// What the search itself found, in its own order.
    pub hits: Vec<SearchHit>,
    /// What the graph adds around those hits, and why each one is here.
    pub associations: Vec<RecalledAssociation>,
    /// Memories the cue matched directly (M11).
    ///
    /// Separate from `associations`, which are things reached *through* a file. A memory that
    /// answers the cue on its own is not an association with anything — it is a hit, and the
    /// only reason it is not in `hits` is that a `SearchHit` has a path and a memory does not.
    ///
    /// Without this, pattern completion could only reach what an agent learned if the learning
    /// happened to hang off a file the file search also found, which is most of what makes
    /// recall worth calling and none of what makes it reliable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub memories: Vec<cortex_core::memory::Memory>,
    pub mode: QueryMode,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecalledAssociation {
    pub node_id: i64,
    pub path: Option<String>,
    /// The hit this was reached from.
    pub via: String,
    pub edge: String,
    pub depth: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nothing that changes a file, moves one, or has an order that means something is on the
    /// concurrent list.
    ///
    /// The list is an allow-list precisely so that adding a method to it is a decision. This
    /// asserts the half of the decision that is mechanical, and it is the half somebody adding
    /// a method in a hurry gets wrong: the mutations are named here, so a new one has to be
    /// added to this test before it can be added to the list.
    #[test]
    fn nothing_that_mutates_the_filesystem_is_answered_out_of_order() {
        for method in [
            method::FS_WRITE,
            method::FS_MOVE,
            method::FS_TRASH,
            method::FS_MKDIR,
            method::FS_RENAME,
            method::FS_TRANSFER,
            method::FS_EXTRACT,
            method::UNDO,
            method::REBUILD_INDEX,
            method::RECONCILE,
            // Not a filesystem mutation, and ordered for the same kind of reason: a memory
            // and the report about it have to land in the order they were sent, or a
            // correction can arrive before the thing it corrects.
            method::BRAIN_REMEMBER,
            method::BRAIN_OUTCOME,
            method::BRAIN_SUPERSEDE,
            method::BRAIN_FORGET_MEMORY,
            method::AGENT_SESSION_BEGIN,
            method::AGENT_SESSION_END,
        ] {
            assert!(
                !method::is_concurrent(method),
                "{method} may be answered out of order, and its order means something"
            );
        }
    }

    /// And the reads that are on it are on it, or the queue this list exists to break up comes
    /// back the next time somebody adds a call to the row rendering path.
    #[test]
    fn the_calls_a_scrolling_list_makes_are_concurrent() {
        for method in [
            method::SEARCH,
            method::FS_LIST,
            method::FS_READ,
            method::FS_STAT,
            method::BRAIN_NEIGHBORS,
            method::BRAIN_MEMORIES,
            method::BRAIN_CONTEXT,
            method::AGENT_SESSIONS,
        ] {
            assert!(
                method::is_concurrent(method),
                "{method} is answered in order, and a slow one holds up everything behind it"
            );
        }
    }

    #[test]
    fn a_request_round_trips() {
        let json = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let req: Request = serde_json::from_str(json).unwrap();
        assert_eq!(req.method, "ping");
        assert_eq!(req.id, Some(serde_json::json!(1)));
        assert!(req.params.is_none());
    }

    #[test]
    fn a_wrong_protocol_version_is_rejected() {
        let json = r#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#;
        assert!(serde_json::from_str::<Request>(json).is_err());
    }

    #[test]
    fn a_missing_protocol_version_is_rejected() {
        let json = r#"{"id":1,"method":"ping"}"#;
        assert!(serde_json::from_str::<Request>(json).is_err());
    }

    #[test]
    fn a_notification_has_no_id() {
        let json = r#"{"jsonrpc":"2.0","method":"ping"}"#;
        let req: Request = serde_json::from_str(json).unwrap();
        assert!(req.id.is_none());
    }

    #[test]
    fn responses_serialise_without_the_unused_half() {
        // A response carrying both `result` and `error`, or neither, is malformed JSON-RPC.
        let ok = Response::ok(serde_json::json!(1), serde_json::json!({"a": 1}));
        let text = serde_json::to_string(&ok).unwrap();
        assert!(text.contains("\"result\""));
        assert!(!text.contains("\"error\""));

        let err = Response::err(serde_json::json!(1), RpcError::method_not_found("nope"));
        let text = serde_json::to_string(&err).unwrap();
        assert!(text.contains("\"error\""));
        assert!(!text.contains("\"result\""));
    }

    #[test]
    fn error_codes_stay_out_of_the_reserved_range() {
        // JSON-RPC reserves -32768..=-32000. Application codes must not collide with it.
        for code in [
            RpcError::AGENT_SURFACE_DISABLED,
            RpcError::POLICY_REFUSED,
            RpcError::DRY_RUN_REQUIRED,
        ] {
            assert!(
                !(-32768..=-32000).contains(&code),
                "application code {code} collides with the reserved range"
            );
        }
    }

    #[test]
    fn search_params_default_to_letting_the_daemon_choose_the_mode() {
        // `Auto`, not `Locate`. A client that says nothing wants the best answer, and the
        // heuristic that decides what that means belongs in the daemon — one implementation
        // rather than one per client.
        let params: SearchParams = serde_json::from_str(r#"{"query":"foo"}"#).unwrap();
        assert_eq!(params.mode, QueryMode::Auto);
        assert!(params.limit.is_none());
        assert!(params.prefix.is_none(), "prefix matching is decided server-side too");
    }

    #[test]
    fn a_client_built_before_the_content_arm_still_parses() {
        // The M1 wire format, verbatim. Adding fields to a shared type is only safe while old
        // messages keep working, and that is worth an assertion rather than an assumption.
        let params: SearchParams =
            serde_json::from_str(r#"{"query":"foo","mode":"locate","limit":10}"#).unwrap();
        assert_eq!(params.mode, QueryMode::Locate);
        assert_eq!(params.limit, Some(10));
    }

    #[test]
    fn the_method_list_has_no_duplicates() {
        let mut sorted = method::ALL.to_vec();
        sorted.sort_unstable();
        let before = sorted.len();
        sorted.dedup();
        assert_eq!(before, sorted.len(), "duplicate method name in method::ALL");
    }
}

/// What `sync.status` answers (M7). Everything a human needs to answer "is it syncing, and if
/// not, why not" — and no address: the transport is named by kind, the peer by the label the
/// configuration gave it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncStatusResult {
    pub enabled: bool,
    pub transport: String,
    pub peer: String,
    /// This index's stable identifier, part of every event id. Random; names no machine.
    pub origin: String,
    pub pending: i64,
    /// Refused too often to keep trying. Kept for inspection.
    pub dead: i64,
    /// Confirmed by the peer and still on record.
    pub acked: i64,
    /// Episodes the harvester has not looked at yet.
    pub episodes_behind: i64,
    pub lamport: i64,
    pub last_acked_lamport: i64,
    pub last_sync_at: Option<i64>,
    pub batches_sent: u64,
    pub events_accepted: u64,
    pub events_rejected: u64,
    pub backoff_ms: u64,
    /// When the next batch may go, milliseconds since the epoch. Zero means now.
    pub not_before_ms: i64,
    pub last_error: Option<String>,
    /// The last tick's report, as the worker recorded it.
    pub last_tick: Option<serde_json::Value>,
    pub ontology_version: Option<i64>,
    /// One sentence for a human, in words: what the numbers above mean right now.
    pub basis: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncNowResult {
    /// Whether a worker exists to be kicked. False when federation is off.
    pub kicked: bool,
    pub basis: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncReplayResult {
    pub replaying: bool,
    pub basis: String,
}

// ---------------------------------------------------------------------------------------------
// brain.activity — the live pulse
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BrainActivityParams {
    /// Only events with a larger sequence number. `0` asks for the recent tail.
    #[serde(default)]
    pub after: u64,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// One call, as the live view draws it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PulseEvent {
    pub seq: u64,
    pub ts_ms: i64,
    /// `human`, `agent:<name>`, `system` or `unknown`.
    pub actor: String,
    pub method: String,
    /// `read`, `search`, `write` or `refused`.
    pub kind: String,
    /// The zone the call touched most, by name; absent when it touched no indexed place.
    pub zone: Option<String>,
    pub hue: Option<u16>,
    /// A short human-readable line: the query, the task, the memory's first words, a file name.
    pub label: String,
    /// Up to a handful of the paths the call was about, for the scene to light up.
    pub paths: Vec<String>,
}

/// How much a zone is being asked about and written to, decayed over time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ZoneHeat {
    pub zone: String,
    pub hue: Option<u16>,
    pub reads: f64,
    pub writes: f64,
    /// `reads + 2 * writes`, the number the heatmap sorts and colours by.
    pub heat: f64,
    pub last_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentPulse {
    pub actor: String,
    /// Calls inside the heat window.
    pub calls: u64,
    pub last_ms: i64,
    pub last_method: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrainActivityResult {
    /// The newest sequence number; pass it back as `after`.
    pub seq: u64,
    pub now_ms: i64,
    /// The half-life the heat decays with, so a client can extrapolate between polls.
    pub half_life_ms: i64,
    pub events: Vec<PulseEvent>,
    /// Hottest first.
    pub zones: Vec<ZoneHeat>,
    /// Most recently active first.
    pub agents: Vec<AgentPulse>,
    /// Agents (not the person, not the system) with a call inside the window.
    pub active_agents: usize,
    /// Calls by everybody inside the window.
    pub calls: u64,
}

// ---------------------------------------------------------------------------------------------
// brain.ask — the curator
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AskParams {
    /// What the agent wants to find: a concept, a log, a decision, a file. A sentence works best.
    pub question: String,
    /// At most this many items come back. Default 5.
    #[serde(default)]
    pub limit: Option<usize>,
    /// `false` skips the decision model even when one is configured: retrieval and the
    /// cross-encoder alone, in a few hundred milliseconds.
    #[serde(default)]
    pub use_model: Option<bool>,
    #[serde(default)]
    pub session_id: Option<String>,
}

/// One thing the curator chose.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AskItem {
    /// `file` or `memory`.
    pub kind: String,
    pub path: Option<String>,
    pub memory_id: Option<i64>,
    /// The file name, or the memory's first words.
    pub title: String,
    /// Why it answers the question, in the decision model's words; absent in ranked mode.
    pub why: Option<String>,
    /// The passage that matched, shortened.
    pub snippet: Option<String>,
    pub zone: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CuratorInfo {
    /// `model` when the decision model chose, `none` when it found no candidate that answers (the
    /// ranked list follows, unconfirmed), `ranked` when retrieval order stands.
    pub mode: String,
    pub model: Option<String>,
    /// Why the model was not used, when it was not.
    pub note: Option<String>,
    pub candidates: usize,
    pub retrieval_ms: u64,
    pub model_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AskResult {
    pub question: String,
    /// One to three sentences, when the decision model could answer from the candidates.
    pub answer: Option<String>,
    pub items: Vec<AskItem>,
    pub curator: CuratorInfo,
    /// The same, as the block an agent reads. What `brain_ask` returns as its text.
    pub text: String,
}

// ---------------------------------------------------------------------------------------------
// store.backup
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StoreBackupParams {
    /// `light` (the default) or `full`.
    #[serde(default)]
    pub kind: Option<String>,
    /// A word saying why: `boot`, `shutdown`, `manual`. Part of the file name.
    #[serde(default)]
    pub label: Option<String>,
    /// Keep this many of the kind, newest first. Default 20 light, 2 full.
    #[serde(default)]
    pub keep: Option<usize>,
    /// Skip, and say so, when the newest backup of this kind is younger than this.
    #[serde(default)]
    pub if_older_than_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoreBackupResult {
    pub skipped: bool,
    pub kind: String,
    pub path: Option<String>,
    pub bytes: u64,
    pub rows: Vec<(String, i64)>,
    pub pruned: Vec<String>,
    pub took_ms: u64,
    pub dir: String,
}

// ---------------------------------------------------------------------------------------------
// brain.services
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CuratorService {
    pub enabled: bool,
    /// The endpoint answered its health check.
    pub reachable: bool,
    /// The model is unloaded and will load on the next question (llama.cpp's idle sleep).
    pub sleeping: Option<bool>,
    /// The model file's name, when the server says.
    pub model: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupKindState {
    pub count: usize,
    pub latest: Option<String>,
    pub latest_age_secs: Option<u64>,
    pub latest_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupService {
    pub dir: String,
    pub light: BackupKindState,
    pub full: BackupKindState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FederationService {
    pub enabled: bool,
    pub transport: String,
    pub pending: i64,
    pub dead: i64,
    pub last_sync_at: Option<i64>,
    pub last_error: Option<String>,
    pub backoff_ms: u64,
    /// One sentence: is it syncing, and if not, why not.
    pub basis: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrainServicesResult {
    pub curator: CuratorService,
    pub backups: BackupService,
    pub federation: FederationService,
}
