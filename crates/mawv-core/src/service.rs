use crate::{
    ErrorCode, MawvError, PROTOCOL_VERSION, Result,
    activation::ActivationManager,
    config::{ProjectConfig, compile_glob},
    git::{GitRepo, scope_hash},
    model::{
        ActivationRequest, ActivationRequestStatus, AgentSlot, AgentStatus, Artifact, Mission,
        MissionStatus, Project, SandboxLease, ViewManifest, ViewMember,
    },
    rpc::{Request, Response},
    sandbox::{
        SandboxManager, SnapshotManager, export_read_only_observer, remove_observer_export,
        sandbox_cgroup_path,
    },
    state::{StateStore, now},
};
use base64::Engine;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::Digest;
use std::{fs, path::PathBuf};

#[derive(Debug, Clone)]
pub struct MawvService {
    pub store: StateStore,
}

impl MawvService {
    pub fn open(state_dir: impl Into<PathBuf>) -> Result<Self> {
        Ok(Self {
            store: StateStore::open(state_dir)?,
        })
    }

    pub fn handle(&self, request: Request) -> Response {
        let request_id = request.request_id.clone();
        if request.protocol != PROTOCOL_VERSION {
            return Response::failure(
                request_id,
                MawvError::new(
                    ErrorCode::InvalidRequest,
                    format!("unsupported protocol {:?}", request.protocol),
                ),
            );
        }
        let result = self.dispatch(&request.command, request.params);
        match result {
            Ok(value) => Response::success(request_id, value),
            Err(error) => Response::failure(request_id, error),
        }
    }

    pub fn recover(&self) -> Result<Vec<String>> {
        let mut recovered = Vec::new();
        for mission in self.store.missions()? {
            if mission.status != MissionStatus::Active {
                continue;
            }
            let project = self.store.project(&mission.project_id)?;
            let config = ProjectConfig::load(&project.config_path)?;
            let sandboxes = SandboxManager::new(self.store.sandboxes_dir());
            for agent in self.store.agents(&mission.id)? {
                if agent.status != AgentStatus::Closed
                    && agent
                        .sandbox_path
                        .as_ref()
                        .is_some_and(|path| path.exists())
                {
                    if let Err(error) = sandboxes.recreate_cgroup(&agent.id, &config) {
                        eprintln!("mawv: could not recover cgroup for {}: {error}", agent.id);
                    }
                }
            }
            let Some(view_id) = mission.active_view.as_deref() else {
                continue;
            };
            let mission_root = self.store.runtime_dir().join(&mission.id);
            let active_exists = mission_root.join("active").is_dir();
            let process_alive = if config.runtime.start.is_some() {
                fs::read_to_string(mission_root.join("runtime.pid"))
                    .ok()
                    .and_then(|pid| pid.trim().parse::<u32>().ok())
                    .is_some_and(|pid| PathBuf::from(format!("/proc/{pid}")).exists())
            } else {
                true
            };
            if active_exists && process_alive {
                continue;
            }
            let view = self.store.view(view_id)?;
            let repo = GitRepo::new(&project.bare_repo);
            let snapshots = SnapshotManager::detect(self.store.snapshots_dir());
            ActivationManager::new(self.store.runtime_dir()).activate(
                &self.store,
                &repo,
                &config,
                &mission,
                &view,
                &snapshots,
            )?;
            recovered.push(mission.id);
        }
        Ok(recovered)
    }

    pub fn dispatch(&self, command: &str, params: serde_json::Value) -> Result<serde_json::Value> {
        self.authorize_role(command, &params)?;
        match command {
            "ping" => to_value(
                serde_json::json!({"status":"ok","version": env!("CARGO_PKG_VERSION"), "protocol": PROTOCOL_VERSION}),
            ),
            "project.init" => to_value(self.project_init(parse(params)?)?),
            "mission.start" => to_value(self.mission_start(parse(params)?)?),
            "mission.open" => to_value(self.mission_open(parse(params)?)?),
            "mission.reconcile" => to_value(self.mission_status(parse(params)?)?),
            "mission.status" => to_value(self.mission_status(parse(params)?)?),
            "mission.report" => to_value(self.mission_report(parse(params)?)?),
            "mission.auth.rotate" => to_value(self.role_rotate(parse(params)?)?),
            "session.disconnect" => {
                let id = params
                    .get("session_id")
                    .and_then(|value| value.as_str())
                    .ok_or_else(|| {
                        MawvError::new(ErrorCode::InvalidRequest, "session_id is required")
                    })?;
                to_value(self.store.disconnect_session(id)?)
            }
            "agent.create" => to_value(self.agent_create(parse(params)?)?),
            "agent.attach" => to_value(self.agent_attach(parse(params)?)?),
            "agent.checkpoint" => to_value(self.agent_checkpoint(parse(params)?)?),
            "agent.refresh" => to_value(self.agent_refresh(parse(params)?)?),
            "agent.close" => to_value(self.agent_close(parse(params)?)?),
            "view.propose" => to_value(self.view_propose(parse(params)?)?),
            "view.show" => to_value(self.view_show(parse(params)?)?),
            "view.submit" => to_value(self.view_submit(parse(params)?)?),
            "view.activate" => to_value(self.view_activate(parse(params)?)?),
            "view.rollback" => to_value(self.view_activate(parse(params)?)?),
            "ops.pending" => to_value(self.ops_pending(parse(params)?)?),
            "ops.activate" => to_value(self.ops_activate(parse(params)?)?),
            "ops.status" => to_value(self.ops_status(parse(params)?)?),
            "ops.logs" => to_value(self.ops_logs(parse(params)?)?),
            "ops.rollback" => to_value(self.view_activate(parse(params)?)?),
            "artifact.list" => to_value(self.artifact_list(parse(params)?)?),
            "artifact.show" => to_value(self.artifact_show(parse(params)?)?),
            "artifact.put" => to_value(self.artifact_put(parse(params)?)?),
            "finalize" => to_value(self.finalize(parse(params)?)?),
            "audit.snapshot" => {
                let params: MissionSelector = parse(params)?;
                to_value(crate::audit::snapshot(&self.store, &params.mission)?)
            }
            "audit.events" => to_value(crate::audit::events(&self.store, parse(params)?)?),
            "audit.verify" => {
                let params: crate::audit::AuditVerifyRequest = parse(params)?;
                to_value(crate::audit::verify(
                    &self.store,
                    params.mission.as_deref(),
                )?)
            }
            "audit.export" => {
                let params: MissionSelector = parse(params)?;
                to_value(crate::audit::export(&self.store, &params.mission)?)
            }
            "doctor" => to_value(self.doctor()?),
            _ => Err(MawvError::new(
                ErrorCode::InvalidRequest,
                format!("unknown command {command:?}"),
            )),
        }
    }

    fn authorize_role(&self, command: &str, params: &serde_json::Value) -> Result<()> {
        let role = match command {
            "view.propose" | "view.submit" | "finalize" => Some("coordinator"),
            "ops.pending" | "ops.activate" | "ops.status" | "ops.logs" | "ops.rollback"
            | "view.activate" | "view.rollback" => Some("ops"),
            "mission.auth.rotate" => params.get("role").and_then(|value| value.as_str()),
            _ => None,
        };
        let Some(role) = role else { return Ok(()) };
        let Some(mission_name) = params.get("mission").and_then(|value| value.as_str()) else {
            return Ok(());
        };
        let mission = self.store.mission(mission_name)?;
        let role_auth = self
            .store
            .mission_control(&mission.id)
            .map(|control| control.3)
            .unwrap_or_else(|_| "trusted_local".into());
        if role_auth != "required" {
            return Ok(());
        }
        let token = params
            .get("_role_credential")
            .and_then(|value| value.as_str())
            .ok_or_else(|| {
                MawvError::new(
                    ErrorCode::PermissionDenied,
                    format!("{role} credential is required"),
                )
            })?;
        if !self.store.check_role_credential(&mission.id, role, token)? {
            return Err(MawvError::new(
                ErrorCode::PermissionDenied,
                format!("invalid {role} credential"),
            ));
        }
        Ok(())
    }

    fn role_rotate(&self, params: RoleRotate) -> Result<serde_json::Value> {
        if !matches!(params.role.as_str(), "coordinator" | "ops") {
            return Err(MawvError::new(
                ErrorCode::InvalidRequest,
                "role must be coordinator or ops",
            ));
        }
        let mission = self.store.mission(&params.mission)?;
        let token = format!("{}{}", uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        self.store
            .set_role_credential(&mission.id, &params.role, &token)?;
        Ok(serde_json::json!({"mission":mission.name,"role":params.role,"credential":token}))
    }

    fn project_init(&self, params: ProjectInit) -> Result<Project> {
        validate_name(&params.name, "project")?;
        let bundle = base64::engine::general_purpose::STANDARD
            .decode(&params.bundle_base64)
            .map_err(|error| {
                MawvError::new(
                    ErrorCode::InvalidRequest,
                    format!("invalid Git bundle encoding: {error}"),
                )
            })?;
        let temporary = tempfile::NamedTempFile::new()?;
        fs::write(temporary.path(), bundle)?;
        let id = uuid::Uuid::new_v4().to_string();
        let destination = self.store.repos_dir().join(format!("{id}.git"));
        let repo = GitRepo::import_bundle(temporary.path(), &destination)?;
        let config_path = self.store.config_dir().join(format!("{id}.toml"));
        let setup = (|| -> Result<String> {
            let baseline = repo.resolve_commit(&params.baseline)?;
            repo.validate_supported(&baseline)?;
            let config_bytes = repo.file_at(&baseline, ".mawv.toml")?;
            fs::write(&config_path, config_bytes)?;
            ProjectConfig::load(&config_path)?;
            Ok(baseline)
        })();
        let baseline = setup.inspect_err(|_| {
            let _ = fs::remove_dir_all(&destination);
            let _ = fs::remove_file(&config_path);
        })?;
        let project = Project {
            id,
            name: params.name,
            baseline,
            bare_repo: destination,
            config_path,
            created_at: now(),
        };
        if let Err(error) = self.store.insert_project(&project) {
            let _ = fs::remove_dir_all(&project.bare_repo);
            let _ = fs::remove_file(&project.config_path);
            return Err(error);
        }
        Ok(project)
    }

    fn mission_start(&self, params: MissionStart) -> Result<Mission> {
        validate_name(&params.name, "mission")?;
        let project = self.store.project(&params.project)?;
        let repo = GitRepo::new(&project.bare_repo);
        let baseline = repo.resolve_commit(&params.baseline)?;
        if baseline != project.baseline {
            return Err(MawvError::new(
                ErrorCode::InvalidRequest,
                "mission baseline must match the baseline imported by project init",
            )
            .with_details(serde_json::json!({"project_baseline": project.baseline, "requested_baseline": baseline})));
        }
        repo.validate_supported(&baseline)?;
        let mission = Mission {
            id: uuid::Uuid::new_v4().to_string(),
            project_id: project.id,
            name: params.name,
            baseline,
            status: MissionStatus::Active,
            green_view: None,
            active_view: None,
            created_at: now(),
        };
        self.store.insert_mission(&mission)?;
        Ok(mission)
    }

    fn mission_open(&self, params: MissionOpen) -> Result<MissionOpenResponse> {
        let mission = if let Ok(existing) = self.store.mission(&params.name) {
            let project = self.store.project(&params.project)?;
            if existing.project_id != project.id {
                return Err(MawvError::new(
                    ErrorCode::AlreadyExists,
                    "mission name belongs to another project",
                ));
            }
            existing
        } else {
            self.mission_start(MissionStart {
                project: params.project,
                name: params.name,
                baseline: params.baseline,
            })?
        };
        let project = self.store.project(&mission.project_id)?;
        let project_config = ProjectConfig::load(&project.config_path)?;
        let coordinator = params.coordinator.as_deref().unwrap_or("codex");
        let ops = params.ops.as_deref().unwrap_or("codex");
        let role_auth = if params.role_auth.as_deref() == Some("required")
            || project_config.control.role_auth == crate::config::RoleAuthMode::Required
        {
            "required"
        } else {
            "trusted_local"
        };
        if !matches!(coordinator, "codex" | "pi")
            || !matches!(ops, "codex" | "pi")
            || !matches!(role_auth, "trusted_local" | "required")
        {
            return Err(MawvError::new(
                ErrorCode::InvalidRequest,
                "invalid mission controller configuration",
            ));
        }
        self.store.set_mission_control(
            &mission.id,
            params.goal.as_deref(),
            coordinator,
            ops,
            role_auth,
        )?;
        let mut credentials = std::collections::BTreeMap::new();
        if role_auth == "required" {
            for role in ["coordinator", "ops"] {
                if !self.store.has_role_credential(&mission.id, role)? {
                    let token = format!("{}{}", uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
                    self.store.set_role_credential(&mission.id, role, &token)?;
                    credentials.insert(role.to_owned(), token);
                }
            }
        }
        Ok(MissionOpenResponse {
            mission,
            goal: params.goal,
            coordinator: coordinator.into(),
            ops: ops.into(),
            role_auth: role_auth.into(),
            credentials,
        })
    }

    fn mission_status(&self, params: MissionSelector) -> Result<MissionStatusResponse> {
        let mission = self.store.mission(&params.mission)?;
        let agents = self.store.agents(&mission.id)?;
        let views = self.store.views(&mission.id)?;
        let control = self.store.mission_control(&mission.id).ok().map(
            |(goal, coordinator, ops, role_auth)| MissionControlStatus {
                goal,
                coordinator,
                ops,
                role_auth,
            },
        );
        Ok(MissionStatusResponse {
            sessions: self.store.sessions(&mission.id)?,
            mission,
            agents,
            views,
            control,
        })
    }

    fn mission_report(&self, params: MissionSelector) -> Result<MissionReport> {
        let status = self.mission_status(params)?;
        let conflicted_views = status
            .views
            .iter()
            .filter(|view| view.conflicts.is_some())
            .count();
        let clean_views = status.views.len() - conflicted_views;
        Ok(MissionReport {
            mission: status.mission,
            agent_count: status.agents.len(),
            clean_views,
            conflicted_views,
            agents: status.agents,
        })
    }

    fn agent_create(&self, params: AgentCreate) -> Result<AgentAttachResponse> {
        validate_name(&params.name, "agent")?;
        if params
            .runtime
            .as_deref()
            .is_some_and(|runtime| !matches!(runtime, "codex" | "pi"))
        {
            return Err(MawvError::new(
                ErrorCode::InvalidRequest,
                "agent runtime must be codex or pi",
            ));
        }
        if params.scopes.is_empty() {
            return Err(MawvError::new(
                ErrorCode::InvalidRequest,
                "an agent must have at least one scope",
            ));
        }
        for scope in &params.scopes {
            compile_glob(scope)?;
        }
        let mission = self.store.mission(&params.mission)?;
        ensure_active(&mission)?;
        let project = self.store.project(&mission.project_id)?;
        let repo = GitRepo::new(&project.bare_repo);
        let branch = format!("refs/heads/mawv/{}/{}", mission.name, params.name);
        repo.create_ref(&branch, &mission.baseline)?;
        let lower_tree = repo.tree_of(&mission.baseline)?;
        let capability = format!("{}{}", uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let agent = AgentSlot {
            id: uuid::Uuid::new_v4().to_string(),
            mission_id: mission.id.clone(),
            name: params.name,
            runtime: params.runtime.unwrap_or_else(|| "codex".into()),
            branch,
            scopes: params.scopes,
            lower_tree: lower_tree.clone(),
            sandbox_path: None,
            capability: hash_capability(&capability),
            status: AgentStatus::Ready,
            checkpoint: None,
        };
        let snapshots = SnapshotManager::detect(self.store.snapshots_dir());
        let sandbox = SandboxManager::new(self.store.sandboxes_dir());
        let config = ProjectConfig::load(&project.config_path)?;
        let lease = match snapshots
            .ensure(&repo, &lower_tree)
            .and_then(|lower| sandbox.create(&agent.id, &lower, &capability, &config))
        {
            Ok(lease) => lease,
            Err(error) => {
                let _ = repo.delete_ref(&agent.branch, &mission.baseline);
                return Err(error);
            }
        };
        let argv =
            match sandbox.bubblewrap_argv(&lease, &config, &["/bin/bash".into(), "-l".into()]) {
                Ok(argv) => argv,
                Err(error) => {
                    let _ = sandbox.destroy(&lease);
                    let _ = repo.delete_ref(&agent.branch, &mission.baseline);
                    return Err(error);
                }
            };
        if let Err(error) = self.store.insert_agent(&agent) {
            let _ = sandbox.destroy(&lease);
            let _ = repo.delete_ref(&agent.branch, &mission.baseline);
            return Err(error);
        }
        if let Err(error) = self.store.update_agent_sandbox(
            &agent.id,
            &lower_tree,
            &lease.merged_path,
            AgentStatus::Ready,
        ) {
            let _ = self.store.delete_agent(&agent.id);
            let _ = sandbox.destroy(&lease);
            let _ = repo.delete_ref(&agent.branch, &mission.baseline);
            return Err(error);
        }
        if let Err(error) =
            export_read_only_observer(&mission.name, &agent.name, &lease.merged_path)
        {
            let _ = self.store.delete_agent(&agent.id);
            let _ = sandbox.destroy(&lease);
            let _ = repo.delete_ref(&agent.branch, &mission.baseline);
            return Err(error);
        }
        Ok(AgentAttachResponse {
            agent: self.store.agent(&mission.id, &agent.id)?,
            lease,
            argv,
            capability: Some(capability),
        })
    }

    fn agent_attach(&self, params: AgentAccess) -> Result<AgentAttachResponse> {
        let mission = self.store.mission(&params.mission)?;
        let mut agent = self.store.agent(&mission.id, &params.agent)?;
        check_capability(&agent, params.capability.as_deref())?;
        let project = self.store.project(&mission.project_id)?;
        let config = ProjectConfig::load(&project.config_path)?;
        let mut lease = lease_for(&self.store, &agent)?;
        lease.capability = params.capability.clone().expect("capability checked");
        let sandbox = SandboxManager::new(self.store.sandboxes_dir());
        lease.cgroup = sandbox
            .ensure_cgroup(&agent.id, &config)?
            .map(|path| path.display().to_string());
        let argv = sandbox.bubblewrap_argv(&lease, &config, &["/bin/bash".into(), "-l".into()])?;
        agent.status = AgentStatus::Attached;
        self.store
            .update_agent_status(&agent.id, AgentStatus::Attached)?;
        Ok(AgentAttachResponse {
            agent,
            lease,
            argv,
            capability: None,
        })
    }

    fn agent_checkpoint(&self, params: AgentCheckpoint) -> Result<crate::git::CheckpointResult> {
        let mission = self.store.mission(&params.mission)?;
        ensure_active(&mission)?;
        let agent = self.store.agent(&mission.id, &params.agent)?;
        check_capability(&agent, params.capability.as_deref())?;
        let project = self.store.project(&mission.project_id)?;
        let config = ProjectConfig::load(&project.config_path)?;
        let repo = GitRepo::new(&project.bare_repo);
        let workspace = agent
            .sandbox_path
            .as_ref()
            .ok_or_else(|| MawvError::new(ErrorCode::RunnerUnhealthy, "agent has no sandbox"))?;
        set_agent_frozen(&agent, true)?;
        let result = repo.checkpoint(
            &agent,
            &self.store.agents(&mission.id)?,
            &config,
            workspace,
            params.message.as_deref().unwrap_or(""),
        );
        let thaw = set_agent_frozen(&agent, false);
        let result = result?;
        thaw?;
        self.store
            .update_agent_checkpoint(&agent.id, &result.new_commit)?;
        Ok(result)
    }

    fn agent_refresh(&self, params: AgentCheckpoint) -> Result<AgentAttachResponse> {
        let _checkpoint = self.agent_checkpoint(params.clone())?;
        let mission = self.store.mission(&params.mission)?;
        let mut agent = self.store.agent(&mission.id, &params.agent)?;
        check_capability(&agent, params.capability.as_deref())?;
        let _freeze = AgentFreezeGuard::new(&agent)?;
        let project = self.store.project(&mission.project_id)?;
        let repo = GitRepo::new(&project.bare_repo);
        let member = ViewMember {
            agent_id: agent.id.clone(),
            agent_name: agent.name.clone(),
            branch: agent.branch.clone(),
            commit: repo.ref_oid(&agent.branch)?,
        };
        let config = ProjectConfig::load(&project.config_path)?;
        let scope = scope_hash(&self.store.agents(&mission.id)?, &config)?;
        let personal =
            repo.compose_view(&mission.id, &mission.baseline, None, vec![member], scope)?;
        let tree = personal.result_tree.ok_or_else(|| {
            MawvError::new(
                ErrorCode::MergeConflict,
                "agent branch conflicts with mission baseline during refresh",
            )
        })?;
        let old_lease = lease_for(&self.store, &agent)?;
        let sandbox = SandboxManager::new(self.store.sandboxes_dir());
        let snapshots = SnapshotManager::detect(self.store.snapshots_dir());
        let lower = snapshots.ensure(&repo, &tree)?;
        let refreshing = self
            .store
            .sandboxes_dir()
            .join(format!(".refreshing-{}", agent.id));
        let resume = self
            .store
            .sandboxes_dir()
            .join(format!(".resume-{}", agent.id));
        fs::write(&refreshing, format!("{}\n", now()))?;
        if let Err(error) = sandbox.destroy(&old_lease) {
            let _ = fs::remove_file(&refreshing);
            return Err(error);
        }
        let raw_capability = params.capability.as_deref().expect("capability checked");
        let lease = match sandbox.create(&agent.id, &lower, raw_capability, &config) {
            Ok(lease) => lease,
            Err(error) => {
                if let Ok(restored) = sandbox.create(
                    &agent.id,
                    &old_lease.lower_snapshot,
                    raw_capability,
                    &config,
                ) {
                    let _ = self.store.update_agent_sandbox(
                        &agent.id,
                        &agent.lower_tree,
                        &restored.merged_path,
                        AgentStatus::Ready,
                    );
                }
                let _ = fs::remove_file(&refreshing);
                return Err(error);
            }
        };
        if let Err(error) = self.store.update_agent_sandbox(
            &agent.id,
            &tree,
            &lease.merged_path,
            AgentStatus::Ready,
        ) {
            let _ = sandbox.destroy(&lease);
            let _ = fs::remove_file(&refreshing);
            return Err(error);
        }
        if let Err(error) =
            export_read_only_observer(&mission.name, &agent.name, &lease.merged_path)
        {
            let _ = self
                .store
                .update_agent_status(&agent.id, AgentStatus::NeedsAttention);
            let _ = fs::remove_file(&refreshing);
            return Err(error);
        }
        fs::rename(&refreshing, &resume)?;
        agent = self.store.agent(&mission.id, &agent.id)?;
        let argv = sandbox.bubblewrap_argv(&lease, &config, &["/bin/bash".into(), "-l".into()])?;
        Ok(AgentAttachResponse {
            agent,
            lease,
            argv,
            capability: None,
        })
    }

    fn agent_close(&self, params: AgentAccess) -> Result<AgentSlot> {
        let mission = self.store.mission(&params.mission)?;
        let mut agent = self.store.agent(&mission.id, &params.agent)?;
        check_capability(&agent, params.capability.as_deref())?;
        if agent.sandbox_path.is_some() {
            remove_observer_export(&mission.name, &agent.name)?;
            SandboxManager::new(self.store.sandboxes_dir())
                .destroy(&lease_for(&self.store, &agent)?)?;
        }
        self.store
            .update_agent_status(&agent.id, AgentStatus::Closed)?;
        agent.status = AgentStatus::Closed;
        Ok(agent)
    }

    fn view_propose(&self, params: ViewPropose) -> Result<ViewManifest> {
        let mission = self.store.mission(&params.mission)?;
        ensure_active(&mission)?;
        let project = self.store.project(&mission.project_id)?;
        let repo = GitRepo::new(&project.bare_repo);
        let config = ProjectConfig::load(&project.config_path)?;
        let current_scope_hash = scope_hash(&self.store.agents(&mission.id)?, &config)?;
        let agent = self.store.agent(&mission.id, &params.agent)?;
        let mut members = if let Some(parent_id) = &params.parent_view {
            let parent = self.store.view(parent_id)?;
            if parent.mission_id != mission.id {
                return Err(MawvError::new(
                    ErrorCode::InvalidRequest,
                    "parent view belongs to another mission",
                ));
            }
            if parent.conflicts.is_some() {
                return Err(MawvError::new(
                    ErrorCode::MergeConflict,
                    "a proposal must extend a clean view",
                ));
            }
            if parent.scope_hash != current_scope_hash {
                return Err(MawvError::new(
                    ErrorCode::StaleView,
                    "a proposal cannot extend a view with an obsolete scope plan",
                ));
            }
            let stale = stale_members(&repo, &parent)?;
            if !stale.is_empty() {
                return Err(MawvError::new(
                    ErrorCode::StaleView,
                    "a proposal cannot extend a stale view",
                )
                .with_details(stale));
            }
            parent.members
        } else {
            Vec::new()
        };
        if members.iter().any(|member| member.agent_id == agent.id) {
            return Err(MawvError::new(
                ErrorCode::InvalidRequest,
                "a proposal can add each agent only once",
            ));
        }
        members.push(ViewMember {
            agent_id: agent.id.clone(),
            agent_name: agent.name.clone(),
            branch: agent.branch.clone(),
            commit: repo.ref_oid(&agent.branch)?,
        });
        let manifest = repo.compose_view(
            &mission.id,
            &mission.baseline,
            params.parent_view,
            members,
            current_scope_hash,
        )?;
        if let Ok(existing) = self.store.view(&manifest.id) {
            return Ok(existing);
        }
        if let Some(commit) = &manifest.synthetic_commit {
            let reference = format!("refs/mawv/views/{}", manifest.id);
            repo.create_ref(&reference, commit)?;
            if let Err(error) = self.store.insert_view(&manifest) {
                let _ = repo.delete_ref(&reference, commit);
                return Err(error);
            }
        } else {
            self.store.insert_view(&manifest)?;
        }
        if manifest.conflicts.is_some() {
            return Err(MawvError::new(
                ErrorCode::MergeConflict,
                "view proposal has Git conflicts",
            )
            .with_details(&manifest));
        }
        Ok(manifest)
    }

    fn view_show(&self, params: ViewShow) -> Result<ViewShowResponse> {
        let manifest = self.store.view(&params.view)?;
        let mission = self.store.mission(&manifest.mission_id)?;
        let project = self.store.project(&mission.project_id)?;
        let repo = GitRepo::new(&project.bare_repo);
        let stale_members = stale_members(&repo, &manifest)?;
        let config = ProjectConfig::load(&project.config_path)?;
        let scope_changed =
            scope_hash(&self.store.agents(&mission.id)?, &config)? != manifest.scope_hash;
        Ok(ViewShowResponse {
            manifest,
            stale: !stale_members.is_empty() || scope_changed,
            stale_members,
            scope_changed,
        })
    }

    fn view_activate(&self, params: ViewActivate) -> Result<crate::model::Activation> {
        let mission = self.store.mission(&params.mission)?;
        ensure_active(&mission)?;
        let view = self.store.view(&params.view)?;
        if view.mission_id != mission.id {
            return Err(MawvError::new(
                ErrorCode::InvalidRequest,
                "view belongs to another mission",
            ));
        }
        let project = self.store.project(&mission.project_id)?;
        let repo = GitRepo::new(&project.bare_repo);
        let stale = stale_members(&repo, &view)?;
        let config = ProjectConfig::load(&project.config_path)?;
        let scope_changed =
            scope_hash(&self.store.agents(&mission.id)?, &config)? != view.scope_hash;
        if !stale.is_empty() || scope_changed {
            return Err(
                MawvError::new(ErrorCode::StaleView, "view refs or scope plan have moved")
                    .with_details(StalenessDetails {
                        stale_members: stale,
                        scope_changed,
                    }),
            );
        }
        let snapshots = SnapshotManager::detect(self.store.snapshots_dir());
        ActivationManager::new(self.store.runtime_dir()).activate(
            &self.store,
            &repo,
            &config,
            &mission,
            &view,
            &snapshots,
        )
    }

    fn view_submit(&self, params: ViewActivate) -> Result<ActivationRequest> {
        let shown = self.view_show(ViewShow {
            view: params.view.clone(),
        })?;
        let mission = self.store.mission(&params.mission)?;
        ensure_active(&mission)?;
        if shown.manifest.mission_id != mission.id {
            return Err(MawvError::new(
                ErrorCode::InvalidRequest,
                "view belongs to another mission",
            ));
        }
        if shown.manifest.conflicts.is_some() {
            return Err(MawvError::new(
                ErrorCode::MergeConflict,
                "conflicted view cannot be submitted",
            ));
        }
        if shown.stale {
            return Err(
                MawvError::new(ErrorCode::StaleView, "stale view cannot be submitted")
                    .with_details(StalenessDetails {
                        stale_members: shown.stale_members,
                        scope_changed: shown.scope_changed,
                    }),
            );
        }
        self.store
            .submit_activation_request(&mission.id, &params.view)
    }

    fn ops_pending(&self, params: MissionSelector) -> Result<Vec<ActivationRequest>> {
        let mission = self.store.mission(&params.mission)?;
        Ok(self
            .store
            .activation_requests(&mission.id)?
            .into_iter()
            .filter(|request| {
                matches!(
                    request.status,
                    ActivationRequestStatus::Pending
                        | ActivationRequestStatus::Claimed
                        | ActivationRequestStatus::Running
                )
            })
            .collect())
    }

    fn ops_activate(&self, params: OpsActivate) -> Result<crate::model::Activation> {
        let mission = self.store.mission(&params.mission)?;
        let selector = params
            .request
            .as_deref()
            .or(params.view.as_deref())
            .ok_or_else(|| {
                MawvError::new(ErrorCode::InvalidRequest, "--request or --view is required")
            })?;
        let request =
            self.store
                .claim_activation_request(&mission.id, selector, &params.claimant, 60)?;
        let shown = self.view_show(ViewShow {
            view: request.view_id.clone(),
        })?;
        if shown.stale {
            self.store.update_activation_request(
                &request.id,
                ActivationRequestStatus::Stale,
                None,
            )?;
            return Err(MawvError::new(
                ErrorCode::StaleView,
                "submitted view became stale before activation",
            ));
        }
        self.store.update_activation_request(
            &request.id,
            ActivationRequestStatus::Running,
            None,
        )?;
        match self.view_activate(ViewActivate {
            mission: mission.id,
            view: request.view_id,
        }) {
            Ok(activation) => {
                self.store.update_activation_request(
                    &request.id,
                    ActivationRequestStatus::Succeeded,
                    Some(&activation.id),
                )?;
                Ok(activation)
            }
            Err(error) => {
                self.store.update_activation_request(
                    &request.id,
                    ActivationRequestStatus::Failed,
                    None,
                )?;
                Err(error)
            }
        }
    }

    fn ops_status(&self, params: MissionSelector) -> Result<serde_json::Value> {
        let mission = self.store.mission(&params.mission)?;
        let project = self.store.project(&mission.project_id)?;
        let config = ProjectConfig::load(&project.config_path)?;
        let endpoints: Vec<_> = if mission.active_view.is_some() {
            config.runtime.endpoints.iter().map(|endpoint| {
            let available = std::net::TcpStream::connect_timeout(
                &std::net::SocketAddr::from(([127, 0, 0, 1], endpoint.port)),
                std::time::Duration::from_millis(250),
            ).is_ok();
            serde_json::json!({"name":endpoint.name,"url":format!("{}://localhost:{}{}", endpoint.scheme, endpoint.port, endpoint.path),"available":available})
        }).collect()
        } else {
            Vec::new()
        };
        Ok(
            serde_json::json!({"mission":mission,"requests":self.store.activation_requests(&mission.id)?,"endpoints":endpoints,"runtime_log":self.store.runtime_dir().join(&mission.id).join("runtime.log")}),
        )
    }

    fn ops_logs(&self, params: OpsLogs) -> Result<serde_json::Value> {
        let mission = self.store.mission(&params.mission)?;
        let path = self
            .store
            .runtime_dir()
            .join(&mission.id)
            .join("runtime.log");
        if mission.active_view.is_none() && !path.exists() {
            return Err(MawvError::new(
                ErrorCode::RuntimeNotActive,
                "mission runtime is not active",
            ));
        }
        let bytes = fs::read(&path).unwrap_or_default();
        Ok(serde_json::json!({"path":path,"content":String::from_utf8_lossy(&bytes)}))
    }

    fn artifact_list(&self, params: MissionSelector) -> Result<Vec<Artifact>> {
        let mission = self.store.mission(&params.mission)?;
        self.store.artifacts(&mission.id)
    }

    fn artifact_show(&self, params: ArtifactShow) -> Result<serde_json::Value> {
        let artifact = self.store.artifact(&params.digest)?;
        let bytes = fs::read(self.store.artifacts_dir().join(&artifact.digest))?;
        Ok(
            serde_json::json!({"artifact":artifact,"content_base64":base64::engine::general_purpose::STANDARD.encode(bytes)}),
        )
    }

    fn artifact_put(&self, params: ArtifactPut) -> Result<Artifact> {
        let mission = self.store.mission(&params.mission)?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(params.content_base64)
            .map_err(|_| {
                MawvError::new(
                    ErrorCode::InvalidRequest,
                    "artifact content is not valid base64",
                )
            })?;
        let digest = hex::encode(sha2::Sha256::digest(&bytes));
        let artifact = Artifact {
            digest,
            mission_id: mission.id,
            view_id: params.view,
            agent_id: params.agent,
            source_session: params.source_session,
            mime: params.mime,
            size: bytes.len() as u64,
            created_at: now(),
        };
        self.store.insert_artifact(&artifact, &bytes)?;
        Ok(artifact)
    }

    fn finalize(&self, params: MissionSelector) -> Result<FinalizeResponse> {
        let mission = self.store.mission(&params.mission)?;
        let view_id = mission.green_view.clone().ok_or_else(|| {
            MawvError::new(ErrorCode::InvalidRequest, "mission has no green view")
        })?;
        let view = self.store.view(&view_id)?;
        let project = self.store.project(&mission.project_id)?;
        let repo = GitRepo::new(&project.bare_repo);
        let commit = view.synthetic_commit.as_deref().ok_or_else(|| {
            MawvError::new(
                ErrorCode::MergeConflict,
                "conflicted view cannot be finalized",
            )
        })?;
        let reference = format!("refs/mawv/integrations/{}", mission.name);
        if mission.status == MissionStatus::Finalized {
            ensure_integration_ref(&repo, &reference, commit)?;
            return Ok(FinalizeResponse {
                mission_id: mission.id,
                view_id,
                reference,
                commit: commit.into(),
            });
        }
        ensure_active(&mission)?;
        let stale = stale_members(&repo, &view)?;
        let config = ProjectConfig::load(&project.config_path)?;
        let scope_changed =
            scope_hash(&self.store.agents(&mission.id)?, &config)? != view.scope_hash;
        if !stale.is_empty() || scope_changed {
            return Err(MawvError::new(
                ErrorCode::StaleView,
                "green view is stale and cannot be finalized",
            )
            .with_details(StalenessDetails {
                stale_members: stale,
                scope_changed,
            }));
        }
        ensure_integration_ref(&repo, &reference, commit)?;
        self.store
            .update_mission_views(&mission.id, None, None, Some(MissionStatus::Finalized))?;
        Ok(FinalizeResponse {
            mission_id: mission.id,
            view_id,
            reference,
            commit: commit.into(),
        })
    }

    fn doctor(&self) -> Result<DoctorResponse> {
        let mut findings = Vec::new();
        if !self.store.root().is_dir() {
            findings.push("state directory is missing".into());
        }
        let git = std::process::Command::new("git")
            .arg("--version")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false);
        if !git {
            findings.push("git is unavailable".into());
        }
        if cfg!(target_os = "linux") {
            for command in ["bwrap", "mount", "btrfs", "node", "pnpm"] {
                let healthy = std::process::Command::new(command)
                    .arg("--version")
                    .output()
                    .map(|output| output.status.success())
                    .unwrap_or(false);
                if !healthy {
                    findings.push(format!("{command} is unavailable or unhealthy"));
                }
            }
        }
        Ok(DoctorResponse {
            healthy: findings.is_empty(),
            findings,
            platform: std::env::consts::OS.into(),
            state_dir: self.store.root().into(),
        })
    }
}

fn ensure_integration_ref(repo: &GitRepo, reference: &str, commit: &str) -> Result<()> {
    match repo.ref_oid(reference) {
        Ok(existing) if existing == commit => Ok(()),
        Ok(_) => Err(MawvError::new(
            ErrorCode::RefMoved,
            format!("final integration ref {reference} already points elsewhere"),
        )),
        Err(error) if error.code == ErrorCode::NotFound => repo.create_ref(reference, commit),
        Err(error) => Err(error),
    }
}

fn set_agent_frozen(agent: &AgentSlot, frozen: bool) -> Result<()> {
    if !cfg!(target_os = "linux") {
        return Ok(());
    }
    let path = crate::sandbox::sandbox_cgroup_path(&agent.id)?.join("cgroup.freeze");
    if !path.exists() {
        // A daemon/VM restart removes delegated transient cgroups after all
        // sandbox processes have exited. There is nothing to freeze in that
        // case; the overlay remains checkpointable and must be recoverable.
        return Ok(());
    }
    fs::write(path, if frozen { "1" } else { "0" })?;
    Ok(())
}

struct AgentFreezeGuard {
    agent: AgentSlot,
}

impl AgentFreezeGuard {
    fn new(agent: &AgentSlot) -> Result<Self> {
        set_agent_frozen(agent, true)?;
        Ok(Self {
            agent: agent.clone(),
        })
    }
}

impl Drop for AgentFreezeGuard {
    fn drop(&mut self) {
        let _ = set_agent_frozen(&self.agent, false);
    }
}

fn lease_for(store: &StateStore, agent: &AgentSlot) -> Result<SandboxLease> {
    let merged = agent
        .sandbox_path
        .clone()
        .ok_or_else(|| MawvError::new(ErrorCode::RunnerUnhealthy, "agent sandbox is missing"))?;
    let root = store.sandboxes_dir().join(&agent.id);
    Ok(SandboxLease {
        agent_id: agent.id.clone(),
        lower_snapshot: store.snapshots_dir().join(&agent.lower_tree),
        upper_path: root.join("upper"),
        work_path: root.join("work"),
        merged_path: merged,
        capability: agent.capability.clone(),
        process_id: None,
        cgroup: if cfg!(target_os = "linux") {
            Some(sandbox_cgroup_path(&agent.id)?.display().to_string())
        } else {
            None
        },
    })
}

fn stale_members(repo: &GitRepo, manifest: &ViewManifest) -> Result<Vec<StaleMember>> {
    let mut stale = Vec::new();
    for member in &manifest.members {
        let actual = repo.ref_oid(&member.branch)?;
        if actual != member.commit {
            stale.push(StaleMember {
                branch: member.branch.clone(),
                expected: member.commit.clone(),
                actual,
            });
        }
    }
    Ok(stale)
}

fn check_capability(agent: &AgentSlot, capability: Option<&str>) -> Result<()> {
    if capability.is_some_and(|value| hash_capability(value) == agent.capability) {
        Ok(())
    } else {
        Err(MawvError::new(
            ErrorCode::PermissionDenied,
            "valid agent capability is required",
        ))
    }
}

fn hash_capability(value: &str) -> String {
    hex::encode(sha2::Sha256::digest(value.as_bytes()))
}

fn ensure_active(mission: &Mission) -> Result<()> {
    if mission.status == MissionStatus::Active {
        Ok(())
    } else {
        Err(MawvError::new(
            ErrorCode::InvalidRequest,
            "mission is not active",
        ))
    }
}

fn validate_name(name: &str, kind: &str) -> Result<()> {
    if !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        Ok(())
    } else {
        Err(MawvError::new(
            ErrorCode::InvalidRequest,
            format!("{kind} name must contain only ASCII letters, digits, '-' and '_'"),
        ))
    }
}

fn parse<T: DeserializeOwned>(value: serde_json::Value) -> Result<T> {
    serde_json::from_value(value)
        .map_err(|error| MawvError::new(ErrorCode::InvalidRequest, error.to_string()))
}
fn to_value(value: impl Serialize) -> Result<serde_json::Value> {
    Ok(serde_json::to_value(value)?)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectInit {
    pub name: String,
    pub baseline: String,
    pub bundle_base64: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissionStart {
    pub project: String,
    pub name: String,
    pub baseline: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissionOpen {
    pub project: String,
    pub name: String,
    #[serde(default = "default_baseline")]
    pub baseline: String,
    pub goal: Option<String>,
    pub coordinator: Option<String>,
    pub ops: Option<String>,
    pub role_auth: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissionOpenResponse {
    pub mission: Mission,
    pub goal: Option<String>,
    pub coordinator: String,
    pub ops: String,
    pub role_auth: String,
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub credentials: std::collections::BTreeMap<String, String>,
}
fn default_baseline() -> String {
    "HEAD".into()
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissionSelector {
    pub mission: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoleRotate {
    pub mission: String,
    pub role: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentCreate {
    pub mission: String,
    pub name: String,
    pub scopes: Vec<String>,
    #[serde(default)]
    pub runtime: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentAccess {
    pub mission: String,
    pub agent: String,
    pub capability: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentCheckpoint {
    pub mission: String,
    pub agent: String,
    pub capability: Option<String>,
    pub message: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewPropose {
    pub mission: String,
    pub parent_view: Option<String>,
    pub agent: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewShow {
    pub view: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewActivate {
    pub mission: String,
    pub view: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpsActivate {
    pub mission: String,
    pub request: Option<String>,
    pub view: Option<String>,
    #[serde(default = "default_ops_claimant")]
    pub claimant: String,
}
fn default_ops_claimant() -> String {
    "local-ops".into()
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpsLogs {
    pub mission: String,
    pub activation: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactShow {
    pub digest: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactPut {
    pub mission: String,
    pub view: Option<String>,
    pub agent: Option<String>,
    pub source_session: Option<String>,
    pub mime: String,
    pub content_base64: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissionStatusResponse {
    pub mission: Mission,
    pub agents: Vec<AgentSlot>,
    pub views: Vec<ViewManifest>,
    pub sessions: Vec<crate::model::SessionRecord>,
    pub control: Option<MissionControlStatus>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissionControlStatus {
    pub goal: Option<String>,
    pub coordinator: String,
    pub ops: String,
    pub role_auth: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissionReport {
    pub mission: Mission,
    pub agent_count: usize,
    pub clean_views: usize,
    pub conflicted_views: usize,
    pub agents: Vec<AgentSlot>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentAttachResponse {
    pub agent: AgentSlot,
    pub lease: SandboxLease,
    pub argv: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capability: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StaleMember {
    pub branch: String,
    pub expected: String,
    pub actual: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewShowResponse {
    pub manifest: ViewManifest,
    pub stale: bool,
    pub stale_members: Vec<StaleMember>,
    pub scope_changed: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StalenessDetails {
    pub stale_members: Vec<StaleMember>,
    pub scope_changed: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FinalizeResponse {
    pub mission_id: String,
    pub view_id: String,
    pub reference: String,
    pub commit: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorResponse {
    pub healthy: bool,
    pub findings: Vec<String>,
    pub platform: String,
    pub state_dir: PathBuf,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names_are_ref_safe() {
        assert!(validate_name("mission-01", "mission").is_ok());
        assert!(validate_name("bad/name", "mission").is_err());
    }
}
