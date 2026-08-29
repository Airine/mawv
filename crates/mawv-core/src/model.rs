use crate::config::ValidationKind;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub baseline: String,
    pub bare_repo: PathBuf,
    pub config_path: PathBuf,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Mission {
    pub id: String,
    pub project_id: String,
    pub name: String,
    pub baseline: String,
    pub status: MissionStatus,
    pub green_view: Option<String>,
    pub active_view: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MissionStatus {
    Active,
    Finalized,
    Degraded,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentSlot {
    pub id: String,
    pub mission_id: String,
    pub name: String,
    #[serde(default = "default_agent_runtime")]
    pub runtime: String,
    pub branch: String,
    pub scopes: Vec<String>,
    pub lower_tree: String,
    pub sandbox_path: Option<PathBuf>,
    #[serde(skip_serializing, default)]
    pub capability: String,
    pub status: AgentStatus,
    pub checkpoint: Option<String>,
}

fn default_agent_runtime() -> String {
    "codex".into()
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    Ready,
    Attached,
    Stopped,
    Closed,
    NeedsAttention,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentRuntime {
    Codex,
    Pi,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivationRequest {
    pub id: String,
    pub mission_id: String,
    pub view_id: String,
    pub status: ActivationRequestStatus,
    pub claimed_by: Option<String>,
    pub lease_expires_at: Option<i64>,
    pub activation_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ActivationRequestStatus {
    Pending,
    Claimed,
    Running,
    Succeeded,
    Failed,
    Stale,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Artifact {
    pub digest: String,
    pub mission_id: String,
    pub view_id: Option<String>,
    pub agent_id: Option<String>,
    pub source_session: Option<String>,
    pub mime: String,
    pub size: u64,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: String,
    pub mission_id: String,
    pub agent_id: Option<String>,
    pub role: String,
    pub runtime: String,
    pub generation: u64,
    pub status: String,
    pub connected_at: Option<i64>,
    pub disconnected_at: Option<i64>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewMember {
    pub agent_id: String,
    pub agent_name: String,
    pub branch: String,
    pub commit: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergeStep {
    pub ordinal: usize,
    pub left_commit: String,
    pub right_commit: String,
    pub result_tree: Option<String>,
    pub synthetic_commit: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergeConflict {
    pub paths: Vec<String>,
    pub output: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineFingerprint {
    pub git_version: String,
    pub merge_config: BTreeMap<String, String>,
    pub mawv_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewManifest {
    pub protocol: String,
    pub id: String,
    pub mission_id: String,
    pub baseline: String,
    pub parent_view: Option<String>,
    pub members: Vec<ViewMember>,
    pub merge_steps: Vec<MergeStep>,
    pub result_tree: Option<String>,
    pub synthetic_commit: Option<String>,
    pub engine: EngineFingerprint,
    pub scope_hash: String,
    pub conflicts: Option<MergeConflict>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxLease {
    pub agent_id: String,
    pub lower_snapshot: PathBuf,
    pub upper_path: PathBuf,
    pub work_path: PathBuf,
    pub merged_path: PathBuf,
    #[serde(skip_serializing, default)]
    pub capability: String,
    pub process_id: Option<u32>,
    pub cgroup: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Activation {
    pub id: String,
    pub mission_id: String,
    pub view_id: String,
    pub previous_view: Option<String>,
    pub status: ActivationStatus,
    pub validation: Vec<ValidationRun>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub phase_timings_ms: BTreeMap<String, f64>,
    pub started_at: i64,
    pub finished_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ActivationStatus {
    Validating,
    Green,
    RolledBack,
    Degraded,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidationRun {
    pub name: String,
    pub kind: ValidationKind,
    pub command: String,
    pub success: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u128,
    pub log_path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeState {
    pub mission_id: String,
    pub active_view: Option<String>,
    pub green_view: Option<String>,
    pub status: RuntimeStatus,
    pub marker_path: PathBuf,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeStatus {
    Stopped,
    Running,
    Orphaned,
    Degraded,
}
