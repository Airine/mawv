//! Read-only audit subsystem.
//!
//! Every state mutation appends to a global, SHA-256 forward-chained event
//! log (see [`crate::state::StateStore::event`]). This module exposes the
//! read side: filtered event queries, a redacted mission snapshot, full chain
//! verification, and a self-contained versioned JSON export. None of these
//! functions ever write to the database or the host filesystem.

use crate::{
    ErrorCode, MawvError, Result,
    config::ValidationKind,
    git::hash_json,
    model::{
        Activation, ActivationStatus, AgentStatus, Mission, MissionStatus, ValidationRun,
        ViewManifest,
    },
    state::{StateStore, now},
};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::{Component, Path, PathBuf},
};

/// Fixed protocol tag mixed into every record hash. Changing any field of
/// the canonical input (or its framing) changes every downstream hash.
pub const AUDIT_HASH_PROTOCOL: &str = "mawv.audit.v1";
/// Versioned format tag of [`AuditExport`] bundles.
pub const AUDIT_EXPORT_FORMAT: &str = "mawv.audit-export.v1";
/// Previous-hash of the first event in the chain.
pub const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";
/// Hard upper bound for [`AuditQuery::limit`].
pub const AUDIT_QUERY_MAX_LIMIT: u32 = 500;
/// Default page size for [`AuditQuery`] when no limit is supplied.
pub const AUDIT_QUERY_DEFAULT_LIMIT: u32 = 100;

const REDACTED: &str = "[redacted]";

/// One event of the global audit chain. `payload` is always a recursively
/// redacted projection. `mission_id` is the resolved mission attribution: the stored
/// column, or — for legacy rows and events emitted before their owning row
/// exists — the attribution derived from the payload and related tables.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEvent {
    pub sequence: i64,
    pub timestamp: i64,
    pub kind: String,
    pub mission_id: Option<String>,
    pub payload: serde_json::Value,
    pub previous_hash: String,
    pub record_hash: String,
}

/// Filter for `audit.events`. All criteria are optional and combined.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AuditQuery {
    /// Mission id or name. When set, only events attributed to that mission
    /// are returned.
    pub mission: Option<String>,
    /// Exact event kind, e.g. `agent.created`.
    pub kind: Option<String>,
    /// Only events with `sequence < before_sequence`.
    pub before_sequence: Option<i64>,
    /// Page size, `1..=500`. Defaults to 100.
    pub limit: Option<u32>,
}

/// Parameters of `audit.verify`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AuditVerifyRequest {
    /// Mission id or name. When set, mission event counts and artifact
    /// metadata are reported for this mission.
    pub mission: Option<String>,
}

/// Metadata about one immutable artifact a mission references (view manifest
/// file or validation log). v1 does not record historical artifact hashes,
/// so `current_sha256` is explicitly only a digest of the current on-disk
/// content and must not be read as tamper evidence over time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditArtifact {
    /// `manifest` or `validation_log`.
    pub kind: String,
    /// Sanitized path below `audit/manifests` or `audit/validation`; never an
    /// absolute or out-of-root path.
    pub path: String,
    pub exists: bool,
    /// JSON parse result for manifests; `None` for non-JSON artifacts.
    pub parseable: Option<bool>,
    pub current_sha256: Option<String>,
    /// Always `None` in v1: no historical hash is recorded.
    pub historical_sha256: Option<String>,
    /// Always `current_digest_only` in v1.
    pub digest_scope: String,
    pub note: String,
}

/// Result of `audit.verify`. Read-only: recomputes the complete global
/// forward hash chain, compares its head with the separately stored local
/// anchor, and reports current mission artifact metadata. The chain has no
/// external anchor, and artifact digests are not historical proofs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditVerification {
    pub protocol: String,
    /// Conjunction of `chain_valid` and `artifacts_current_valid`.
    pub valid: bool,
    pub chain_valid: bool,
    /// Current referenced files exist and manifests parse as JSON.
    pub artifacts_current_valid: bool,
    /// Total number of events checked (the whole chain).
    pub checked_events: usize,
    /// Events attributed to the requested mission (all events when no
    /// mission was requested).
    pub mission_event_count: usize,
    pub first_invalid_sequence: Option<i64>,
    pub head_hash: Option<String>,
    pub local_anchor_sequence: Option<i64>,
    pub local_anchor_hash: Option<String>,
    pub head_matches_local_anchor: bool,
    pub artifacts: Vec<AuditArtifact>,
}

/// Redacted project view: no host filesystem paths.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditProject {
    pub id: String,
    pub name: String,
    pub baseline: String,
    pub created_at: i64,
}

/// Redacted agent view: never carries `capability` or `sandbox_path`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditAgent {
    pub id: String,
    pub mission_id: String,
    pub name: String,
    pub branch: String,
    pub scopes: Vec<String>,
    pub lower_tree: String,
    pub status: AgentStatus,
    pub checkpoint: Option<String>,
}

/// Safe validation projection. Commands and log paths are intentionally
/// excluded from every audit snapshot/export.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditValidationRun {
    pub name: String,
    pub kind: ValidationKind,
    pub success: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u128,
}

/// Safe activation projection retaining identifiers, status/timing, and gate
/// outcomes only.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditActivation {
    pub id: String,
    pub mission_id: String,
    pub view_id: String,
    pub previous_view: Option<String>,
    pub status: ActivationStatus,
    pub validation: Vec<AuditValidationRun>,
    pub phase_timings_ms: BTreeMap<String, f64>,
    pub started_at: i64,
    pub finished_at: Option<i64>,
}

impl From<Activation> for AuditActivation {
    fn from(activation: Activation) -> Self {
        Self {
            id: activation.id,
            mission_id: activation.mission_id,
            view_id: activation.view_id,
            previous_view: activation.previous_view,
            status: activation.status,
            validation: activation
                .validation
                .into_iter()
                .map(|run| AuditValidationRun {
                    name: run.name,
                    kind: run.kind,
                    success: run.success,
                    exit_code: run.exit_code,
                    timed_out: run.timed_out,
                    duration_ms: run.duration_ms,
                })
                .collect(),
            phase_timings_ms: activation.phase_timings_ms,
            started_at: activation.started_at,
            finished_at: activation.finished_at,
        }
    }
}

/// Runtime projection with no marker path, process id, or cgroup details.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditRuntime {
    pub active_view: Option<String>,
    pub green_view: Option<String>,
    pub status: AuditRuntimeStatus,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AuditRuntimeStatus {
    Stopped,
    Running,
    Degraded,
}

/// Aggregated validation outcome of a mission's activations.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AuditValidationSummary {
    pub activations: usize,
    pub validating: usize,
    pub green: usize,
    pub rolled_back: usize,
    pub degraded: usize,
    pub runs: usize,
    pub failed_runs: usize,
}

/// Summary of the global event chain at snapshot time. The local head anchor
/// detects accidental tail truncation, but it is stored in the same SQLite
/// database and is not an external timestamp or trust anchor.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditChainSummary {
    pub protocol: String,
    pub event_count: usize,
    pub head_sequence: Option<i64>,
    pub head_hash: Option<String>,
    pub local_anchor_sequence: Option<i64>,
    pub local_anchor_hash: Option<String>,
    pub head_matches_local_anchor: bool,
    pub external_anchor: bool,
}

/// Redacted point-in-time view of one mission. Contains no capabilities.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditSnapshot {
    pub protocol: String,
    pub generated_at: i64,
    pub project: AuditProject,
    pub mission: Mission,
    pub agents: Vec<AuditAgent>,
    pub views: Vec<ViewManifest>,
    pub activations: Vec<AuditActivation>,
    pub runtime: AuditRuntime,
    pub mission_event_count: usize,
    pub events_by_kind: BTreeMap<String, u64>,
    pub validation: AuditValidationSummary,
    pub chain: AuditChainSummary,
}

/// Exported integrity semantics. Record hashes cover exact stored
/// `payload_json` bytes; event payloads in this bundle are redacted
/// projections and are therefore not the bytes hashed by the chain.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditIntegrityMetadata {
    pub record_hash_payload: String,
    pub exported_payload: String,
    pub local_head_anchor: bool,
    pub external_anchor: bool,
}

/// Versioned, self-contained audit bundle returned by `audit.export`.
/// It is returned to the caller as JSON only; nothing is written to the
/// host filesystem.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditExport {
    pub format: String,
    pub mawv_version: String,
    pub generated_at: i64,
    pub integrity: AuditIntegrityMetadata,
    pub snapshot: AuditSnapshot,
    /// All events attributed to the mission, ascending by sequence.
    pub events: Vec<AuditEvent>,
    pub artifacts: Vec<AuditArtifact>,
    pub verification: AuditVerification,
}

/// Canonical hash input for one event record. `payload_json` is inserted as
/// the exact stored text (including whitespace and key order) into this
/// deterministic framing; the redacted export projection is never hashed.
#[derive(Serialize)]
struct RecordHashInput<'a> {
    protocol: &'a str,
    sequence: i64,
    timestamp: i64,
    kind: &'a str,
    mission_id: Option<&'a str>,
    payload_json: &'a str,
    previous_hash: &'a str,
}

/// Compute the SHA-256 record hash for one event over the fixed canonical
/// protocol fields. `payload_json` is the exact stored payload text.
pub(crate) fn compute_record_hash(
    sequence: i64,
    timestamp: i64,
    kind: &str,
    mission_id: Option<&str>,
    payload_json: &str,
    previous_hash: &str,
) -> Result<String> {
    hash_json(&RecordHashInput {
        protocol: AUDIT_HASH_PROTOCOL,
        sequence,
        timestamp,
        kind,
        mission_id,
        payload_json,
        previous_hash,
    })
}

/// Best-effort mission attribution for an event payload. Shared by the
/// legacy backfill migration, the live write path, and read-time resolution.
///
/// - payloads with an explicit `mission_id` field (mission lifecycle,
///   agent creation, view proposals, activations, `mission.degraded`)
/// - `mission.started`/`mission.updated`: the mission's own `id`
/// - `agent.checkpointed`: resolved through the `agents` table
/// - `activation.mode`: resolved through the `activations` table (the
///   activation row may not exist yet at write time; resolution at read
///   time succeeds once it does)
/// - `project.created` and anything else: no mission (`None`)
pub(crate) fn infer_mission_id(
    db: &Connection,
    kind: &str,
    payload: &serde_json::Value,
) -> Option<String> {
    if let Some(id) = payload
        .get("mission_id")
        .and_then(serde_json::Value::as_str)
    {
        return Some(id.to_owned());
    }
    match kind {
        "mission.started" | "mission.updated" => payload
            .get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        "agent.checkpointed" => {
            let agent_id = payload
                .get("agent_id")
                .and_then(serde_json::Value::as_str)?;
            db.query_row(
                "SELECT mission_id FROM agents WHERE id=?1",
                [agent_id],
                |row| row.get(0),
            )
            .optional()
            .ok()
            .flatten()
        }
        "activation.mode" => {
            let activation_id = payload
                .get("activation_id")
                .and_then(serde_json::Value::as_str)?;
            db.query_row(
                "SELECT mission_id FROM activations WHERE id=?1",
                [activation_id],
                |row| row.get(0),
            )
            .optional()
            .ok()
            .flatten()
        }
        _ => None,
    }
}

/// Recursively redact secret-bearing keys and activation execution details.
/// Secret matching is ASCII case-insensitive and includes keys ending in
/// capability/token/secret/password/authorization/cookie (for example,
/// `access_token` and `sessionCookie`). Commands and known daemon-owned host
/// path fields are also removed because mutation events contain the original
/// storage models.
pub fn redact_payload(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => map
            .iter()
            .map(|(key, value)| {
                if is_sensitive_payload_key(key) {
                    (key.clone(), serde_json::Value::String(REDACTED.into()))
                } else {
                    (key.clone(), redact_payload(value))
                }
            })
            .collect(),
        serde_json::Value::Array(items) => items.iter().map(redact_payload).collect(),
        other => other.clone(),
    }
}

fn is_sensitive_payload_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    let sensitive_suffix = [
        "capability",
        "token",
        "secret",
        "password",
        "authorization",
        "cookie",
        "command",
    ]
    .iter()
    .any(|suffix| key.ends_with(suffix));
    let daemon_host_path = key.ends_with("_path")
        || matches!(
            key.as_str(),
            "bare_repo" | "lower_snapshot" | "upper_path" | "work_path" | "merged_path"
        );
    sensitive_suffix || daemon_host_path
}

#[derive(Debug)]
pub(crate) struct RawEvent {
    pub sequence: i64,
    pub timestamp: i64,
    pub kind: String,
    pub mission_id: Option<String>,
    pub payload_json: String,
    pub previous_hash: Option<String>,
    pub record_hash: Option<String>,
}

fn raw_event(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawEvent> {
    Ok(RawEvent {
        sequence: row.get(0)?,
        timestamp: row.get(1)?,
        kind: row.get(2)?,
        mission_id: row.get(3)?,
        payload_json: row.get(4)?,
        previous_hash: row.get(5)?,
        record_hash: row.get(6)?,
    })
}

const EVENT_COLUMNS: &str =
    "SELECT sequence,timestamp,kind,mission_id,payload_json,previous_hash,record_hash FROM events";

pub(crate) fn load_events(db: &Connection, ascending: bool) -> Result<Vec<RawEvent>> {
    let sql = if ascending {
        format!("{EVENT_COLUMNS} ORDER BY sequence ASC")
    } else {
        format!("{EVENT_COLUMNS} ORDER BY sequence DESC")
    };
    let mut statement = db.prepare(&sql)?;
    let rows = statement.query_map([], raw_event)?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

fn load_local_anchor(db: &Connection) -> Result<Option<(i64, String)>> {
    db.query_row(
        "SELECT sequence,record_hash FROM audit_heads WHERE chain='global'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .map_err(Into::into)
}

fn head_matches_anchor(
    head_sequence: Option<i64>,
    head_hash: Option<&str>,
    anchor: Option<&(i64, String)>,
) -> bool {
    match (head_sequence, head_hash, anchor) {
        (None, None, Some((0, hash))) => hash == GENESIS_HASH,
        (Some(sequence), Some(hash), Some((anchor_sequence, anchor_hash))) => {
            sequence == *anchor_sequence && hash == anchor_hash
        }
        _ => false,
    }
}

fn anchor_mismatch_sequence(actual_sequence: i64, anchor_sequence: Option<i64>) -> i64 {
    match anchor_sequence {
        Some(sequence) if sequence > actual_sequence => sequence,
        Some(sequence) if sequence < actual_sequence => sequence + 1,
        Some(sequence) => sequence.max(1),
        None => actual_sequence.max(1),
    }
}

fn resolve_mission_id(db: &Connection, raw: &RawEvent) -> Option<String> {
    raw.mission_id.clone().or_else(|| {
        let payload: serde_json::Value = serde_json::from_str(&raw.payload_json).ok()?;
        infer_mission_id(db, &raw.kind, &payload)
    })
}

fn to_audit_event(raw: &RawEvent, mission_id: Option<String>) -> AuditEvent {
    let payload = serde_json::from_str(&raw.payload_json)
        .map(|value| redact_payload(&value))
        .unwrap_or_else(|_| serde_json::Value::String("[unparseable payload redacted]".into()));
    AuditEvent {
        sequence: raw.sequence,
        timestamp: raw.timestamp,
        kind: raw.kind.clone(),
        mission_id,
        payload,
        previous_hash: raw.previous_hash.clone().unwrap_or_default(),
        record_hash: raw.record_hash.clone().unwrap_or_default(),
    }
}

fn resolve_mission(store: &StateStore, selector: Option<&str>) -> Result<Option<Mission>> {
    let Some(selector) = selector else {
        return Ok(None);
    };
    let db = store.audit_connection()?;
    load_mission(&db, selector).map(Some)
}

fn load_mission(db: &Connection, selector: &str) -> Result<Mission> {
    db.query_row(
        "SELECT id,project_id,name,baseline,status,green_view,active_view,created_at \
         FROM missions WHERE id=?1 OR name=?1",
        [selector],
        |row| {
            let status: String = row.get(4)?;
            let status = match status.as_str() {
                "active" => MissionStatus::Active,
                "finalized" => MissionStatus::Finalized,
                "degraded" => MissionStatus::Degraded,
                _ => return Err(rusqlite::Error::InvalidQuery),
            };
            Ok(Mission {
                id: row.get(0)?,
                project_id: row.get(1)?,
                name: row.get(2)?,
                baseline: row.get(3)?,
                status,
                green_view: row.get(5)?,
                active_view: row.get(6)?,
                created_at: row.get(7)?,
            })
        },
    )
    .optional()?
    .ok_or_else(|| {
        MawvError::new(
            ErrorCode::NotFound,
            format!("mission {selector:?} not found"),
        )
    })
}

fn load_audit_project(db: &Connection, selector: &str) -> Result<AuditProject> {
    db.query_row(
        "SELECT id,name,baseline,created_at FROM projects WHERE id=?1",
        [selector],
        |row| {
            Ok(AuditProject {
                id: row.get(0)?,
                name: row.get(1)?,
                baseline: row.get(2)?,
                created_at: row.get(3)?,
            })
        },
    )
    .optional()?
    .ok_or_else(|| {
        MawvError::new(
            ErrorCode::NotFound,
            format!("project {selector:?} not found"),
        )
    })
}

fn load_audit_agents(db: &Connection, mission_id: &str) -> Result<Vec<AuditAgent>> {
    let mut statement = db.prepare(
        "SELECT id,mission_id,name,branch,scopes_json,lower_tree,status,checkpoint \
         FROM agents WHERE mission_id=?1 ORDER BY name",
    )?;
    let rows = statement.query_map([mission_id], |row| {
        let scopes_json: String = row.get(4)?;
        let scopes = serde_json::from_str(&scopes_json).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                4,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
        let status: String = row.get(6)?;
        let status = match status.as_str() {
            "ready" => AgentStatus::Ready,
            "attached" => AgentStatus::Attached,
            "stopped" => AgentStatus::Stopped,
            "closed" => AgentStatus::Closed,
            _ => return Err(rusqlite::Error::InvalidQuery),
        };
        Ok(AuditAgent {
            id: row.get(0)?,
            mission_id: row.get(1)?,
            name: row.get(2)?,
            branch: row.get(3)?,
            scopes,
            lower_tree: row.get(5)?,
            status,
            checkpoint: row.get(7)?,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

fn load_views(db: &Connection, mission_id: &str) -> Result<Vec<ViewManifest>> {
    let mut statement =
        db.prepare("SELECT manifest_json FROM views WHERE mission_id=?1 ORDER BY created_at,id")?;
    let rows = statement.query_map([mission_id], |row| row.get::<_, String>(0))?;
    let mut views = Vec::new();
    for json in rows {
        views.push(serde_json::from_str(&json?)?);
    }
    Ok(views)
}

fn load_activations(db: &Connection, mission_id: &str) -> Result<Vec<Activation>> {
    let mut statement = db.prepare(
        "SELECT id,mission_id,view_id,previous_view,status,validation_json,started_at,finished_at \
         FROM activations WHERE mission_id=?1 ORDER BY started_at,id",
    )?;
    let rows = statement.query_map([mission_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, i64>(6)?,
            row.get::<_, Option<i64>>(7)?,
        ))
    })?;
    let mut activations = Vec::new();
    for row in rows {
        let (
            id,
            mission_id,
            view_id,
            previous_view,
            status,
            validation_json,
            started_at,
            finished_at,
        ) = row?;
        let status = match status.as_str() {
            "validating" => ActivationStatus::Validating,
            "green" => ActivationStatus::Green,
            "rolled_back" => ActivationStatus::RolledBack,
            "degraded" => ActivationStatus::Degraded,
            _ => {
                return Err(MawvError::new(
                    ErrorCode::Internal,
                    format!("unknown activation status {status:?}"),
                ));
            }
        };
        activations.push(Activation {
            id,
            mission_id,
            view_id,
            previous_view,
            status,
            validation: serde_json::from_str(&validation_json)?,
            phase_timings_ms: BTreeMap::new(),
            started_at,
            finished_at,
        });
    }
    Ok(activations)
}

/// `audit.events`: filtered, recursively redacted events in descending
/// sequence order. Read-only.
pub fn events(store: &StateStore, query: AuditQuery) -> Result<Vec<AuditEvent>> {
    let limit = query.limit.unwrap_or(AUDIT_QUERY_DEFAULT_LIMIT);
    if limit == 0 || limit > AUDIT_QUERY_MAX_LIMIT {
        return Err(MawvError::new(
            ErrorCode::InvalidRequest,
            format!("audit event limit must be within 1..={AUDIT_QUERY_MAX_LIMIT}"),
        ));
    }
    let mission = resolve_mission(store, query.mission.as_deref())?;
    let db = store.audit_connection()?;
    let mut result = Vec::new();
    for raw in load_events(&db, false)? {
        let resolved = resolve_mission_id(&db, &raw);
        if let Some(mission) = &mission
            && resolved.as_deref() != Some(mission.id.as_str())
        {
            continue;
        }
        if let Some(kind) = &query.kind
            && &raw.kind != kind
        {
            continue;
        }
        if let Some(before) = query.before_sequence
            && raw.sequence >= before
        {
            continue;
        }
        result.push(to_audit_event(&raw, resolved));
        if result.len() >= limit as usize {
            break;
        }
    }
    Ok(result)
}

/// `audit.snapshot`: redacted point-in-time view of one mission plus event
/// and validation summaries and the global chain summary. Read-only.
pub fn snapshot(store: &StateStore, mission_selector: &str) -> Result<AuditSnapshot> {
    let db = store.audit_connection()?;
    let mission = load_mission(&db, mission_selector)?;
    let project = load_audit_project(&db, &mission.project_id)?;
    let agents = load_audit_agents(&db, &mission.id)?;
    let views = load_views(&db, &mission.id)?;
    let activations = load_activations(&db, &mission.id)?;
    let mut validation = AuditValidationSummary {
        activations: activations.len(),
        ..AuditValidationSummary::default()
    };
    for activation in &activations {
        match activation.status {
            ActivationStatus::Validating => validation.validating += 1,
            ActivationStatus::Green => validation.green += 1,
            ActivationStatus::RolledBack => validation.rolled_back += 1,
            ActivationStatus::Degraded => validation.degraded += 1,
        }
        validation.runs += activation.validation.len();
        validation.failed_runs += activation
            .validation
            .iter()
            .filter(|run| !run.success)
            .count();
    }
    let raws = load_events(&db, true)?;
    let mut events_by_kind: BTreeMap<String, u64> = BTreeMap::new();
    let mut mission_event_count = 0usize;
    let mut head_sequence = None;
    let mut head_hash = None;
    for raw in &raws {
        head_sequence = Some(raw.sequence);
        head_hash = raw.record_hash.clone().or(head_hash);
        if resolve_mission_id(&db, raw).as_deref() == Some(mission.id.as_str()) {
            mission_event_count += 1;
            *events_by_kind.entry(raw.kind.clone()).or_insert(0) += 1;
        }
    }
    let local_anchor = load_local_anchor(&db)?;
    let head_matches_local_anchor =
        head_matches_anchor(head_sequence, head_hash.as_deref(), local_anchor.as_ref());
    let active_runtime_exists = store
        .runtime_dir()
        .join(&mission.id)
        .join("active")
        .is_dir();
    let runtime = AuditRuntime {
        active_view: mission.active_view.clone(),
        green_view: mission.green_view.clone(),
        status: match mission.status {
            MissionStatus::Degraded => AuditRuntimeStatus::Degraded,
            _ if mission.active_view.is_some() && active_runtime_exists => {
                AuditRuntimeStatus::Running
            }
            _ => AuditRuntimeStatus::Stopped,
        },
    };
    Ok(AuditSnapshot {
        protocol: AUDIT_HASH_PROTOCOL.into(),
        generated_at: now(),
        project,
        mission,
        agents,
        views,
        activations: activations.into_iter().map(AuditActivation::from).collect(),
        runtime,
        mission_event_count,
        events_by_kind,
        validation,
        chain: AuditChainSummary {
            protocol: AUDIT_HASH_PROTOCOL.into(),
            event_count: raws.len(),
            head_sequence,
            head_hash,
            local_anchor_sequence: local_anchor.as_ref().map(|(sequence, _)| *sequence),
            local_anchor_hash: local_anchor.map(|(_, hash)| hash),
            head_matches_local_anchor,
            external_anchor: false,
        },
    })
}

/// `audit.verify`: recompute the complete global event chain and report
/// mission artifact metadata. Read-only: only SELECTs and file reads.
pub fn verify(store: &StateStore, mission_selector: Option<&str>) -> Result<AuditVerification> {
    let mission = resolve_mission(store, mission_selector)?;
    let db = store.audit_connection()?;
    let raws = load_events(&db, true)?;
    let mut previous = GENESIS_HASH.to_owned();
    let mut expected_sequence = 1i64;
    let mut first_invalid_sequence = None;
    let mut head_hash = None;
    let mut head_sequence = None;
    let mut mission_event_count = 0usize;
    for raw in &raws {
        if let Some(mission) = &mission
            && resolve_mission_id(&db, raw).as_deref() == Some(mission.id.as_str())
        {
            mission_event_count += 1;
        }
        let sequence_ok = raw.sequence == expected_sequence;
        let linkage_ok = raw.previous_hash.as_deref() == Some(previous.as_str());
        let recomputed = raw
            .record_hash
            .as_deref()
            .and_then(|stored| {
                compute_record_hash(
                    raw.sequence,
                    raw.timestamp,
                    &raw.kind,
                    raw.mission_id.as_deref(),
                    &raw.payload_json,
                    &previous,
                )
                .ok()
                .map(|expected| (expected == stored).then_some(stored))
            })
            .flatten();
        if !(sequence_ok && linkage_ok && recomputed.is_some()) && first_invalid_sequence.is_none()
        {
            first_invalid_sequence = Some(raw.sequence);
        }
        if let Some(stored) = raw.record_hash.as_deref() {
            previous = stored.to_owned();
            head_hash = Some(stored.to_owned());
        }
        head_sequence = Some(raw.sequence);
        expected_sequence = raw.sequence + 1;
    }
    let local_anchor = load_local_anchor(&db)?;
    let head_matches_local_anchor =
        head_matches_anchor(head_sequence, head_hash.as_deref(), local_anchor.as_ref());
    if !head_matches_local_anchor && first_invalid_sequence.is_none() {
        first_invalid_sequence = Some(anchor_mismatch_sequence(
            head_sequence.unwrap_or(0),
            local_anchor.as_ref().map(|(sequence, _)| *sequence),
        ));
    }
    let artifacts = match &mission {
        Some(mission) => artifact_inventory(store, mission)?,
        None => {
            mission_event_count = raws.len();
            Vec::new()
        }
    };
    let chain_valid = first_invalid_sequence.is_none() && head_matches_local_anchor;
    let artifacts_current_valid = artifacts.iter().all(|artifact| {
        artifact.exists && (artifact.kind != "manifest" || artifact.parseable == Some(true))
    });
    Ok(AuditVerification {
        protocol: AUDIT_HASH_PROTOCOL.into(),
        valid: chain_valid && artifacts_current_valid,
        chain_valid,
        artifacts_current_valid,
        checked_events: raws.len(),
        mission_event_count,
        first_invalid_sequence,
        head_hash,
        local_anchor_sequence: local_anchor.as_ref().map(|(sequence, _)| *sequence),
        local_anchor_hash: local_anchor.map(|(_, hash)| hash),
        head_matches_local_anchor,
        artifacts,
    })
}

/// `audit.export`: versioned, self-contained JSON bundle. Read-only; the
/// bundle is returned to the caller and never written to the host.
pub fn export(store: &StateStore, mission_selector: &str) -> Result<AuditExport> {
    let db = store.audit_connection()?;
    let mission = load_mission(&db, mission_selector)?;
    let snapshot = snapshot(store, mission_selector)?;
    let mut mission_events = Vec::new();
    for raw in load_events(&db, true)? {
        let resolved = resolve_mission_id(&db, &raw);
        if resolved.as_deref() == Some(mission.id.as_str()) {
            mission_events.push(to_audit_event(&raw, resolved));
        }
    }
    let artifacts = artifact_inventory(store, &mission)?;
    let verification = verify(store, Some(mission_selector))?;
    Ok(AuditExport {
        format: AUDIT_EXPORT_FORMAT.into(),
        mawv_version: env!("CARGO_PKG_VERSION").into(),
        generated_at: now(),
        integrity: AuditIntegrityMetadata {
            record_hash_payload: "exact_stored_payload_json_bytes".into(),
            exported_payload: "redacted_projection_not_hash_input".into(),
            local_head_anchor: true,
            external_anchor: false,
        },
        snapshot,
        events: mission_events,
        artifacts,
        verification,
    })
}

/// Collect metadata for every immutable artifact a mission references:
/// view manifest files under `audit/manifests/` and validation logs under
/// `audit/validation/`. Both lexical and canonical containment are enforced
/// before a file is read.
pub fn artifact_inventory(store: &StateStore, mission: &Mission) -> Result<Vec<AuditArtifact>> {
    let db = store.audit_connection()?;
    let view_ids = {
        let mut statement =
            db.prepare("SELECT id FROM views WHERE mission_id=?1 ORDER BY created_at,id")?;
        statement
            .query_map([&mission.id], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?
    };
    let validation_runs = {
        let mut statement = db.prepare(
            "SELECT validation_json FROM activations WHERE mission_id=?1 ORDER BY started_at,id",
        )?;
        let rows = statement
            .query_map([&mission.id], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut runs = Vec::new();
        for json in rows {
            runs.extend(serde_json::from_str::<Vec<ValidationRun>>(&json)?);
        }
        runs
    };

    let mut artifacts = Vec::new();
    for view_id in view_ids {
        let path = store.manifests_dir().join(format!("{view_id}.json"));
        artifacts.push(inspect_artifact(
            "manifest",
            &store.manifests_dir(),
            &path,
            true,
        ));
    }
    for run in validation_runs {
        artifacts.push(inspect_artifact(
            "validation_log",
            &store.validation_dir(),
            &run.log_path,
            false,
        ));
    }
    Ok(artifacts)
}

fn inspect_artifact(
    kind: &str,
    allowed_root: &Path,
    path: &Path,
    parse_json: bool,
) -> AuditArtifact {
    const NOTE: &str = "no historical hash is recorded for this artifact in v1; \
current_sha256 is only a digest of current on-disk content and is not historical tamper evidence";
    const REJECTED_NOTE: &str = "artifact path was rejected by lexical or canonical containment; \
no file was read and no historical hash is recorded";
    let prefix = if kind == "manifest" {
        "audit/manifests"
    } else {
        "audit/validation"
    };
    let lexical_root = absolute_lexical(allowed_root);
    let candidate = if path.is_absolute() {
        absolute_lexical(path)
    } else {
        absolute_lexical(&allowed_root.join(path))
    };
    let Some(relative) = lexical_root
        .as_ref()
        .zip(candidate.as_ref())
        .and_then(|(root, candidate)| candidate.strip_prefix(root).ok())
    else {
        return rejected_artifact(kind, prefix, REJECTED_NOTE);
    };
    let display_path = if relative.as_os_str().is_empty() {
        prefix.to_owned()
    } else {
        format!("{prefix}/{}", relative.to_string_lossy())
    };

    let canonical_root = std::fs::canonicalize(allowed_root).ok();
    let canonical_path = candidate
        .as_ref()
        .and_then(|path| std::fs::canonicalize(path).ok());
    let Some(canonical_path) = canonical_path else {
        return missing_artifact(kind, display_path, NOTE);
    };
    if !canonical_root
        .as_ref()
        .is_some_and(|root| canonical_path.starts_with(root))
    {
        return rejected_artifact(kind, &display_path, REJECTED_NOTE);
    }

    match std::fs::read(&canonical_path) {
        Ok(bytes) => AuditArtifact {
            kind: kind.into(),
            path: display_path,
            exists: true,
            parseable: parse_json.then(|| serde_json::from_slice::<ViewManifest>(&bytes).is_ok()),
            current_sha256: Some(hex::encode(Sha256::digest(&bytes))),
            historical_sha256: None,
            digest_scope: "current_digest_only".into(),
            note: NOTE.into(),
        },
        Err(_) => missing_artifact(kind, display_path, NOTE),
    }
}

fn absolute_lexical(path: &Path) -> Option<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(Path::new(std::path::MAIN_SEPARATOR_STR)),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
            Component::Normal(value) => normalized.push(value),
        }
    }
    Some(normalized)
}

fn rejected_artifact(kind: &str, path: &str, note: &str) -> AuditArtifact {
    missing_artifact(kind, path.to_owned(), note)
}

fn missing_artifact(kind: &str, path: String, note: &str) -> AuditArtifact {
    AuditArtifact {
        kind: kind.into(),
        path,
        exists: false,
        parseable: None,
        current_sha256: None,
        historical_sha256: None,
        digest_scope: "current_digest_only".into(),
        note: note.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_hash_is_deterministic_and_field_sensitive() {
        let base =
            compute_record_hash(1, 100, "project.created", None, "{}", GENESIS_HASH).unwrap();
        assert_eq!(
            base,
            compute_record_hash(1, 100, "project.created", None, "{}", GENESIS_HASH).unwrap()
        );
        assert_ne!(
            base,
            compute_record_hash(2, 100, "project.created", None, "{}", GENESIS_HASH).unwrap()
        );
        assert_ne!(
            base,
            compute_record_hash(1, 100, "project.created", Some("m"), "{}", GENESIS_HASH).unwrap()
        );
    }

    #[test]
    fn capability_is_redacted_recursively() {
        let payload = serde_json::json!({
            "capability": "secret",
            "nested": [{"capability": "secret2", "keep": 1}],
        });
        let redacted = redact_payload(&payload);
        assert_eq!(redacted["capability"], REDACTED);
        assert_eq!(redacted["nested"][0]["capability"], REDACTED);
        assert_eq!(redacted["nested"][0]["keep"], 1);
        let text = redacted.to_string();
        assert!(!text.contains("secret"));
    }
}
