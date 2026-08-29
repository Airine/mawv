use crate::{
    ErrorCode, MawvError, Result,
    model::{
        ActivationRequest, ActivationRequestStatus, AgentSlot, AgentStatus, Artifact, Mission,
        MissionStatus, Project, SessionRecord, ViewManifest,
    },
};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Clone)]
pub struct StateStore {
    root: PathBuf,
    database: PathBuf,
}

impl StateStore {
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        fs::create_dir_all(&root)?;
        for directory in [
            "repos",
            "config",
            "audit/manifests",
            "audit/validation",
            "audit/artifacts",
            "snapshots",
            "sandboxes",
            "runtime",
        ] {
            fs::create_dir_all(root.join(directory))?;
        }
        let store = Self {
            database: root.join("state.sqlite3"),
            root,
        };
        store.migrate()?;
        Ok(store)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn repos_dir(&self) -> PathBuf {
        self.root.join("repos")
    }
    pub fn config_dir(&self) -> PathBuf {
        self.root.join("config")
    }
    pub fn manifests_dir(&self) -> PathBuf {
        self.root.join("audit/manifests")
    }
    pub fn validation_dir(&self) -> PathBuf {
        self.root.join("audit/validation")
    }
    pub fn artifacts_dir(&self) -> PathBuf {
        self.root.join("audit/artifacts")
    }
    pub fn snapshots_dir(&self) -> PathBuf {
        self.root.join("snapshots")
    }
    pub fn sandboxes_dir(&self) -> PathBuf {
        self.root.join("sandboxes")
    }
    pub fn runtime_dir(&self) -> PathBuf {
        self.root.join("runtime")
    }

    pub fn connection(&self) -> Result<Connection> {
        let connection = Connection::open(&self.database)?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        connection.busy_timeout(std::time::Duration::from_secs(10))?;
        Ok(connection)
    }

    /// Open the connection used by the audit read side. SQLite enforces that
    /// this connection cannot mutate the database, including through SQL
    /// accidentally added to a future audit query.
    pub fn audit_connection(&self) -> Result<Connection> {
        let connection = self.connection()?;
        connection.pragma_update(None, "query_only", "ON")?;
        Ok(connection)
    }

    fn migrate(&self) -> Result<()> {
        let mut connection = Connection::open(&self.database)?;
        connection.busy_timeout(std::time::Duration::from_secs(30))?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        connection.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS projects (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL UNIQUE,
                baseline TEXT NOT NULL,
                bare_repo TEXT NOT NULL,
                config_path TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS missions (
                id TEXT PRIMARY KEY,
                project_id TEXT NOT NULL REFERENCES projects(id),
                name TEXT NOT NULL,
                baseline TEXT NOT NULL,
                status TEXT NOT NULL,
                green_view TEXT,
                active_view TEXT,
                created_at INTEGER NOT NULL,
                UNIQUE(project_id, name)
            );
            CREATE TABLE IF NOT EXISTS agents (
                id TEXT PRIMARY KEY,
                mission_id TEXT NOT NULL REFERENCES missions(id),
                name TEXT NOT NULL,
                runtime TEXT NOT NULL DEFAULT 'codex',
                branch TEXT NOT NULL UNIQUE,
                scopes_json TEXT NOT NULL,
                lower_tree TEXT NOT NULL,
                sandbox_path TEXT,
                capability TEXT NOT NULL,
                status TEXT NOT NULL,
                checkpoint TEXT,
                UNIQUE(mission_id, name)
            );
            CREATE TABLE IF NOT EXISTS views (
                id TEXT PRIMARY KEY,
                mission_id TEXT NOT NULL REFERENCES missions(id),
                manifest_json TEXT NOT NULL,
                clean INTEGER NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS activations (
                id TEXT PRIMARY KEY,
                mission_id TEXT NOT NULL REFERENCES missions(id),
                view_id TEXT NOT NULL,
                previous_view TEXT,
                status TEXT NOT NULL,
                validation_json TEXT NOT NULL,
                started_at INTEGER NOT NULL,
                finished_at INTEGER
            );
            CREATE TABLE IF NOT EXISTS events (
                sequence INTEGER PRIMARY KEY AUTOINCREMENT,
                timestamp INTEGER NOT NULL,
                kind TEXT NOT NULL,
                mission_id TEXT,
                payload_json TEXT NOT NULL,
                previous_hash TEXT,
                record_hash TEXT
            );
            CREATE TABLE IF NOT EXISTS audit_heads (
                chain TEXT PRIMARY KEY CHECK(chain = 'global'),
                sequence INTEGER NOT NULL,
                record_hash TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS activation_requests (
                id TEXT PRIMARY KEY,
                mission_id TEXT NOT NULL REFERENCES missions(id),
                view_id TEXT NOT NULL REFERENCES views(id),
                status TEXT NOT NULL,
                claimed_by TEXT,
                lease_expires_at INTEGER,
                activation_id TEXT,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );
            CREATE UNIQUE INDEX IF NOT EXISTS one_live_request_per_view
                ON activation_requests(mission_id,view_id)
                WHERE status IN ('pending','claimed','running');
            CREATE TABLE IF NOT EXISTS artifacts (
                digest TEXT PRIMARY KEY,
                mission_id TEXT NOT NULL REFERENCES missions(id),
                view_id TEXT,
                agent_id TEXT,
                source_session TEXT,
                mime TEXT NOT NULL,
                size INTEGER NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS mission_controls (
                mission_id TEXT PRIMARY KEY REFERENCES missions(id),
                goal TEXT,
                coordinator TEXT NOT NULL DEFAULT 'codex',
                ops TEXT NOT NULL DEFAULT 'codex',
                role_auth TEXT NOT NULL DEFAULT 'trusted_local'
            );
            CREATE TABLE IF NOT EXISTS role_credentials (
                mission_id TEXT NOT NULL REFERENCES missions(id),
                role TEXT NOT NULL CHECK(role IN ('coordinator','ops')),
                token_hash TEXT NOT NULL,
                rotated_at INTEGER NOT NULL,
                PRIMARY KEY(mission_id,role)
            );
            CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                mission_id TEXT NOT NULL REFERENCES missions(id),
                agent_id TEXT,
                role TEXT NOT NULL,
                runtime TEXT NOT NULL,
                generation INTEGER NOT NULL DEFAULT 1,
                status TEXT NOT NULL,
                connected_at INTEGER,
                disconnected_at INTEGER,
                updated_at INTEGER NOT NULL
            );
            "#,
        )?;
        let agent_columns = connection
            .prepare("PRAGMA table_info(agents)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if !agent_columns.iter().any(|column| column == "runtime") {
            connection.execute(
                "ALTER TABLE agents ADD COLUMN runtime TEXT NOT NULL DEFAULT 'codex'",
                [],
            )?;
        }
        let legacy_capabilities = {
            let mut statement = connection.prepare("SELECT id,capability FROM agents")?;
            statement
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        for (id, capability) in legacy_capabilities {
            let already_hashed =
                capability.len() == 64 && capability.bytes().all(|byte| byte.is_ascii_hexdigit());
            if !already_hashed {
                connection.execute(
                    "UPDATE agents SET capability=?2 WHERE id=?1",
                    params![id, hex::encode(Sha256::digest(capability.as_bytes()))],
                )?;
            }
        }
        self.migrate_event_chain(&mut connection)?;
        Ok(())
    }

    /// Legacy databases predate the audit columns. Add missing columns and,
    /// for pre-v2 databases, idempotently recompute an incomplete chain inside
    /// one immediate transaction. `user_version = 2` records the trust-on-first-
    /// upgrade boundary. Once v2 is installed, missing hashes are treated as
    /// corruption and are never silently repaired or re-anchored. v2 also adds
    /// a separately stored local head anchor, allowing verification to detect
    /// accidental tail truncation without claiming an external trust anchor.
    fn migrate_event_chain(&self, connection: &mut Connection) -> Result<()> {
        let previous_user_version: i64 =
            connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        let columns = {
            let mut statement = connection.prepare("PRAGMA table_info(events)")?;
            statement
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<std::result::Result<Vec<String>, _>>()?
        };
        let has_mission_id = columns.iter().any(|column| column == "mission_id");
        let has_previous_hash = columns.iter().any(|column| column == "previous_hash");
        let has_record_hash = columns.iter().any(|column| column == "record_hash");

        let transaction =
            connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !has_mission_id {
            transaction.execute_batch("ALTER TABLE events ADD COLUMN mission_id TEXT;")?;
        }
        if !has_previous_hash {
            transaction.execute_batch("ALTER TABLE events ADD COLUMN previous_hash TEXT;")?;
        }
        if !has_record_hash {
            transaction.execute_batch("ALTER TABLE events ADD COLUMN record_hash TEXT;")?;
        }

        let incomplete: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM events WHERE previous_hash IS NULL OR record_hash IS NULL)",
            [],
            |row| row.get(0),
        )?;
        let backfill_legacy_chain = incomplete && previous_user_version < 2;
        if backfill_legacy_chain {
            let rows = {
                let mut statement = transaction.prepare(
                    "SELECT sequence,timestamp,kind,mission_id,payload_json FROM events ORDER BY sequence ASC",
                )?;
                let rows = statement.query_map([], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                })?;
                rows.collect::<std::result::Result<Vec<_>, _>>()?
            };
            let mut previous_hash = crate::audit::GENESIS_HASH.to_owned();
            for (sequence, timestamp, kind, stored_mission_id, payload_json) in rows {
                let payload: serde_json::Value =
                    serde_json::from_str(&payload_json).unwrap_or(serde_json::Value::Null);
                let mission_id = stored_mission_id
                    .or_else(|| crate::audit::infer_mission_id(&transaction, &kind, &payload));
                let record_hash = crate::audit::compute_record_hash(
                    sequence,
                    timestamp,
                    &kind,
                    mission_id.as_deref(),
                    &payload_json,
                    &previous_hash,
                )?;
                transaction.execute(
                    "UPDATE events SET mission_id=?2,previous_hash=?3,record_hash=?4 WHERE sequence=?1",
                    params![sequence, mission_id, previous_hash, record_hash],
                )?;
                previous_hash = record_hash;
            }
        }
        let anchor_exists: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM audit_heads WHERE chain='global')",
            [],
            |row| row.get(0),
        )?;
        if backfill_legacy_chain || (!anchor_exists && previous_user_version < 2) {
            let actual_head = transaction
                .query_row(
                    "SELECT sequence,record_hash FROM events ORDER BY sequence DESC LIMIT 1",
                    [],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?)),
                )
                .optional()?;
            let (actual_sequence, actual_hash) = match actual_head {
                Some((sequence, Some(hash))) => (sequence, hash),
                Some((_, None)) => {
                    return Err(MawvError::new(
                        ErrorCode::Internal,
                        "legacy audit event chain has an unhashed head after backfill",
                    ));
                }
                None => (0, crate::audit::GENESIS_HASH.to_owned()),
            };
            transaction.execute(
                "INSERT INTO audit_heads(chain,sequence,record_hash) VALUES ('global',?1,?2) \
                 ON CONFLICT(chain) DO UPDATE SET sequence=excluded.sequence,record_hash=excluded.record_hash",
                params![actual_sequence, actual_hash],
            )?;
        }
        transaction.pragma_update(None, "user_version", 2)?;
        transaction.commit()?;
        Ok(())
    }

    pub fn insert_project(&self, project: &Project) -> Result<()> {
        let payload_json = serde_json::to_string(project)?;
        let mut connection = self.connection()?;
        let transaction =
            connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        transaction.execute(
            "INSERT INTO projects(id,name,baseline,bare_repo,config_path,created_at) VALUES (?1,?2,?3,?4,?5,?6)",
            params![project.id, project.name, project.baseline, project.bare_repo.to_string_lossy(), project.config_path.to_string_lossy(), project.created_at],
        ).map_err(map_constraint("project already exists"))?;
        append_chained_event(&transaction, "project.created", None, &payload_json)?;
        transaction.commit()?;
        Ok(())
    }

    pub fn project(&self, id_or_name: &str) -> Result<Project> {
        let connection = self.connection()?;
        connection.query_row(
            "SELECT id,name,baseline,bare_repo,config_path,created_at FROM projects WHERE id=?1 OR name=?1",
            [id_or_name],
            |row| Ok(Project {
                id: row.get(0)?, name: row.get(1)?,
                baseline: row.get(2)?,
                bare_repo: PathBuf::from(row.get::<_, String>(3)?),
                config_path: PathBuf::from(row.get::<_, String>(4)?), created_at: row.get(5)?,
            }),
        ).optional()?.ok_or_else(|| MawvError::new(ErrorCode::NotFound, format!("project {id_or_name:?} not found")))
    }

    pub fn insert_mission(&self, mission: &Mission) -> Result<()> {
        let payload_json = serde_json::to_string(mission)?;
        let mut connection = self.connection()?;
        let transaction =
            connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        transaction.execute(
            "INSERT INTO missions(id,project_id,name,baseline,status,green_view,active_view,created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![mission.id, mission.project_id, mission.name, mission.baseline, mission_status(mission.status), mission.green_view, mission.active_view, mission.created_at],
        ).map_err(map_constraint("mission already exists"))?;
        append_chained_event(
            &transaction,
            "mission.started",
            Some(&mission.id),
            &payload_json,
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn mission(&self, id_or_name: &str) -> Result<Mission> {
        let connection = self.connection()?;
        connection.query_row(
            "SELECT id,project_id,name,baseline,status,green_view,active_view,created_at FROM missions WHERE id=?1 OR name=?1",
            [id_or_name], mission_from_row,
        ).optional()?.ok_or_else(|| MawvError::new(ErrorCode::NotFound, format!("mission {id_or_name:?} not found")))
    }

    pub fn missions(&self) -> Result<Vec<Mission>> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT id,project_id,name,baseline,status,green_view,active_view,created_at FROM missions ORDER BY created_at,id",
        )?;
        let rows = statement.query_map([], mission_from_row)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn set_mission_control(
        &self,
        mission_id: &str,
        goal: Option<&str>,
        coordinator: &str,
        ops: &str,
        role_auth: &str,
    ) -> Result<()> {
        let connection = self.connection()?;
        connection.execute(
            "INSERT INTO mission_controls(mission_id,goal,coordinator,ops,role_auth) VALUES (?1,?2,?3,?4,?5) ON CONFLICT(mission_id) DO UPDATE SET goal=COALESCE(excluded.goal,goal),coordinator=excluded.coordinator,ops=excluded.ops,role_auth=excluded.role_auth",
            params![mission_id, goal, coordinator, ops, role_auth],
        )?;
        Ok(())
    }

    pub fn mission_control(
        &self,
        mission_id: &str,
    ) -> Result<(Option<String>, String, String, String)> {
        let connection = self.connection()?;
        connection
            .query_row(
                "SELECT goal,coordinator,ops,role_auth FROM mission_controls WHERE mission_id=?1",
                [mission_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?
            .ok_or_else(|| {
                MawvError::new(ErrorCode::NotFound, "mission control metadata is missing")
            })
    }

    pub fn set_role_credential(&self, mission_id: &str, role: &str, token: &str) -> Result<()> {
        let hash = hex::encode(Sha256::digest(token.as_bytes()));
        let connection = self.connection()?;
        connection.execute(
            "INSERT INTO role_credentials(mission_id,role,token_hash,rotated_at) VALUES (?1,?2,?3,?4) ON CONFLICT(mission_id,role) DO UPDATE SET token_hash=excluded.token_hash,rotated_at=excluded.rotated_at",
            params![mission_id, role, hash, now()],
        )?;
        self.event_for_mission(
            mission_id,
            "role.credential_rotated",
            &serde_json::json!({"role":role}),
        )?;
        Ok(())
    }

    pub fn check_role_credential(&self, mission_id: &str, role: &str, token: &str) -> Result<bool> {
        let connection = self.connection()?;
        let expected: Option<String> = connection
            .query_row(
                "SELECT token_hash FROM role_credentials WHERE mission_id=?1 AND role=?2",
                params![mission_id, role],
                |row| row.get(0),
            )
            .optional()?;
        Ok(expected.is_some_and(|value| value == hex::encode(Sha256::digest(token.as_bytes()))))
    }

    pub fn has_role_credential(&self, mission_id: &str, role: &str) -> Result<bool> {
        let connection = self.connection()?;
        connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM role_credentials WHERE mission_id=?1 AND role=?2)",
                params![mission_id, role],
                |row| row.get(0),
            )
            .map_err(Into::into)
    }

    pub fn upsert_session(&self, session: &SessionRecord) -> Result<()> {
        let connection = self.connection()?;
        connection.execute(
            "INSERT INTO sessions(id,mission_id,agent_id,role,runtime,generation,status,connected_at,disconnected_at,updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10) ON CONFLICT(id) DO UPDATE SET agent_id=excluded.agent_id,runtime=excluded.runtime,generation=excluded.generation,status=excluded.status,connected_at=COALESCE(sessions.connected_at,excluded.connected_at),disconnected_at=excluded.disconnected_at,updated_at=excluded.updated_at",
            params![session.id,session.mission_id,session.agent_id,session.role,session.runtime,session.generation,session.status,session.connected_at,session.disconnected_at,session.updated_at],
        )?;
        self.event_for_mission(&session.mission_id, "session.lifecycle", &serde_json::json!({"session_id":session.id,"role":session.role,"runtime":session.runtime,"generation":session.generation,"status":session.status}))?;
        Ok(())
    }

    pub fn sessions(&self, mission_id: &str) -> Result<Vec<SessionRecord>> {
        let connection = self.connection()?;
        connection.execute(
            "UPDATE sessions SET status='disconnected',disconnected_at=?1,updated_at=?1 WHERE status='connected' AND updated_at < ?2",
            params![now(), now() - 10],
        )?;
        let mut statement = connection.prepare("SELECT id,mission_id,agent_id,role,runtime,generation,status,connected_at,disconnected_at,updated_at FROM sessions WHERE mission_id=?1 ORDER BY updated_at,id")?;
        let rows = statement.query_map([mission_id], |row| {
            Ok(SessionRecord {
                id: row.get(0)?,
                mission_id: row.get(1)?,
                agent_id: row.get(2)?,
                role: row.get(3)?,
                runtime: row.get(4)?,
                generation: row.get(5)?,
                status: row.get(6)?,
                connected_at: row.get(7)?,
                disconnected_at: row.get(8)?,
                updated_at: row.get(9)?,
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn touch_session(&self, id: &str) -> Result<()> {
        let connection = self.connection()?;
        connection.execute(
            "UPDATE sessions SET updated_at=?2 WHERE id=?1 AND status='connected'",
            params![id, now()],
        )?;
        Ok(())
    }

    pub fn disconnect_session(&self, id: &str) -> Result<SessionRecord> {
        let connection = self.connection()?;
        let mut session = connection.query_row(
            "SELECT id,mission_id,agent_id,role,runtime,generation,status,connected_at,disconnected_at,updated_at FROM sessions WHERE id=?1",
            [id], |row| Ok(SessionRecord { id:row.get(0)?, mission_id:row.get(1)?, agent_id:row.get(2)?, role:row.get(3)?, runtime:row.get(4)?, generation:row.get(5)?, status:row.get(6)?, connected_at:row.get(7)?, disconnected_at:row.get(8)?, updated_at:row.get(9)? }),
        ).optional()?.ok_or_else(|| MawvError::new(ErrorCode::NotFound, "session not found"))?;
        session.status = "disconnected".into();
        session.disconnected_at = Some(now());
        session.updated_at = now();
        self.upsert_session(&session)?;
        Ok(session)
    }

    pub fn update_mission_views(
        &self,
        mission_id: &str,
        green: Option<&str>,
        active: Option<&str>,
        status: Option<MissionStatus>,
    ) -> Result<()> {
        let mut connection = self.connection()?;
        let transaction =
            connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut mission = transaction
            .query_row(
                "SELECT id,project_id,name,baseline,status,green_view,active_view,created_at FROM missions WHERE id=?1",
                [mission_id],
                mission_from_row,
            )
            .optional()?
            .ok_or_else(|| {
                MawvError::new(
                    ErrorCode::NotFound,
                    format!("mission {mission_id:?} not found"),
                )
            })?;
        if let Some(value) = green {
            mission.green_view = Some(value.into());
        }
        if let Some(value) = active {
            mission.active_view = Some(value.into());
        }
        if let Some(value) = status {
            mission.status = value;
        }
        let payload_json = serde_json::to_string(&mission)?;
        transaction.execute(
            "UPDATE missions SET green_view=?2,active_view=?3,status=?4 WHERE id=?1",
            params![
                mission.id,
                mission.green_view,
                mission.active_view,
                mission_status(mission.status)
            ],
        )?;
        append_chained_event(
            &transaction,
            "mission.updated",
            Some(&mission.id),
            &payload_json,
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn mark_mission_degraded(&self, mission_id: &str) -> Result<()> {
        let payload_json = serde_json::to_string(&serde_json::json!({"mission_id": mission_id}))?;
        let mut connection = self.connection()?;
        let transaction =
            connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        transaction.execute(
            "UPDATE missions SET active_view=NULL,status='degraded' WHERE id=?1",
            [mission_id],
        )?;
        append_chained_event(
            &transaction,
            "mission.degraded",
            Some(mission_id),
            &payload_json,
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn insert_agent(&self, agent: &AgentSlot) -> Result<()> {
        let payload_json = serde_json::to_string(agent)?;
        let scopes_json = serde_json::to_string(&agent.scopes)?;
        let mut connection = self.connection()?;
        let transaction =
            connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        transaction.execute(
            "INSERT INTO agents(id,mission_id,name,runtime,branch,scopes_json,lower_tree,sandbox_path,capability,status,checkpoint) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
            params![agent.id, agent.mission_id, agent.name, agent.runtime, agent.branch, scopes_json, agent.lower_tree, agent.sandbox_path.as_ref().map(|p| p.to_string_lossy().to_string()), agent.capability, agent_status(agent.status), agent.checkpoint],
        ).map_err(map_constraint("agent already exists or branch is already assigned"))?;
        append_chained_event(
            &transaction,
            "agent.created",
            Some(&agent.mission_id),
            &payload_json,
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn delete_agent(&self, id: &str) -> Result<()> {
        let mut connection = self.connection()?;
        let transaction =
            connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let (mission_id, name): (String, String) = transaction.query_row(
            "SELECT mission_id,name FROM agents WHERE id=?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let payload_json =
            serde_json::to_string(&serde_json::json!({"agent_id": id, "name": name}))?;
        transaction.execute("DELETE FROM agents WHERE id=?1", [id])?;
        append_chained_event(
            &transaction,
            "agent.deleted",
            Some(&mission_id),
            &payload_json,
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn agent(&self, mission_id: &str, id_or_name: &str) -> Result<AgentSlot> {
        let connection = self.connection()?;
        connection.query_row(
            "SELECT id,mission_id,name,runtime,branch,scopes_json,lower_tree,sandbox_path,capability,status,checkpoint FROM agents WHERE mission_id=?1 AND (id=?2 OR name=?2)",
            params![mission_id, id_or_name], agent_from_row,
        ).optional()?.ok_or_else(|| MawvError::new(ErrorCode::NotFound, format!("agent {id_or_name:?} not found")))
    }

    pub fn agents(&self, mission_id: &str) -> Result<Vec<AgentSlot>> {
        let connection = self.connection()?;
        let mut statement = connection.prepare("SELECT id,mission_id,name,runtime,branch,scopes_json,lower_tree,sandbox_path,capability,status,checkpoint FROM agents WHERE mission_id=?1 ORDER BY name")?;
        let rows = statement.query_map([mission_id], agent_from_row)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn update_agent_checkpoint(&self, id: &str, commit: &str) -> Result<()> {
        let payload_json =
            serde_json::to_string(&serde_json::json!({"agent_id": id, "commit": commit}))?;
        let mut connection = self.connection()?;
        let transaction =
            connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mission_id: String =
            transaction.query_row("SELECT mission_id FROM agents WHERE id=?1", [id], |row| {
                row.get(0)
            })?;
        transaction.execute(
            "UPDATE agents SET checkpoint=?2 WHERE id=?1",
            params![id, commit],
        )?;
        append_chained_event(
            &transaction,
            "agent.checkpointed",
            Some(&mission_id),
            &payload_json,
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn update_agent_sandbox(
        &self,
        id: &str,
        lower_tree: &str,
        sandbox_path: &Path,
        status: AgentStatus,
    ) -> Result<()> {
        let mut connection = self.connection()?;
        let transaction =
            connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mission_id: String =
            transaction.query_row("SELECT mission_id FROM agents WHERE id=?1", [id], |row| {
                row.get(0)
            })?;
        let status_name = agent_status(status);
        let payload_json = serde_json::to_string(&serde_json::json!({
            "agent_id": id,
            "lower_tree": lower_tree,
            "status": status_name,
        }))?;
        transaction.execute(
            "UPDATE agents SET lower_tree=?2,sandbox_path=?3,status=?4 WHERE id=?1",
            params![id, lower_tree, sandbox_path.to_string_lossy(), status_name],
        )?;
        append_chained_event(
            &transaction,
            "agent.sandbox.updated",
            Some(&mission_id),
            &payload_json,
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn update_agent_status(&self, id: &str, status: AgentStatus) -> Result<()> {
        let mut connection = self.connection()?;
        let transaction =
            connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mission_id: String =
            transaction.query_row("SELECT mission_id FROM agents WHERE id=?1", [id], |row| {
                row.get(0)
            })?;
        let status_name = agent_status(status);
        let payload_json =
            serde_json::to_string(&serde_json::json!({"agent_id": id, "status": status_name}))?;
        transaction.execute(
            "UPDATE agents SET status=?2 WHERE id=?1",
            params![id, status_name],
        )?;
        append_chained_event(
            &transaction,
            "agent.status.updated",
            Some(&mission_id),
            &payload_json,
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn insert_view(&self, manifest: &ViewManifest) -> Result<()> {
        let json = serde_json::to_string(manifest)?;
        let path = self.manifests_dir().join(format!("{}.json", manifest.id));
        write_new(
            &path,
            format!("{}\n", serde_json::to_string_pretty(manifest)?).as_bytes(),
        )?;
        let mut connection = self.connection()?;
        let transaction =
            connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        transaction.execute(
            "INSERT INTO views(id,mission_id,manifest_json,clean,created_at) VALUES (?1,?2,?3,?4,?5)",
            params![manifest.id, manifest.mission_id, json, manifest.conflicts.is_none(), now()],
        ).map_err(map_constraint("view already exists"))?;
        append_chained_event(
            &transaction,
            "view.proposed",
            Some(&manifest.mission_id),
            &json,
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn view(&self, id: &str) -> Result<ViewManifest> {
        let connection = self.connection()?;
        let json: String = connection
            .query_row("SELECT manifest_json FROM views WHERE id=?1", [id], |row| {
                row.get(0)
            })
            .optional()?
            .ok_or_else(|| MawvError::new(ErrorCode::NotFound, format!("view {id:?} not found")))?;
        Ok(serde_json::from_str(&json)?)
    }

    pub fn views(&self, mission_id: &str) -> Result<Vec<ViewManifest>> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT manifest_json FROM views WHERE mission_id=?1 ORDER BY created_at,id",
        )?;
        let rows = statement.query_map([mission_id], |row| row.get::<_, String>(0))?;
        let mut result = Vec::new();
        for row in rows {
            result.push(serde_json::from_str(&row?)?);
        }
        Ok(result)
    }

    pub fn insert_activation(&self, activation: &crate::model::Activation) -> Result<()> {
        let payload_json = serde_json::to_string(activation)?;
        let validation_json = serde_json::to_string(&activation.validation)?;
        let mut connection = self.connection()?;
        let transaction =
            connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        transaction.execute(
            "INSERT INTO activations(id,mission_id,view_id,previous_view,status,validation_json,started_at,finished_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![activation.id, activation.mission_id, activation.view_id, activation.previous_view, activation_status(activation.status), validation_json, activation.started_at, activation.finished_at],
        )?;
        append_chained_event(
            &transaction,
            "activation.started",
            Some(&activation.mission_id),
            &payload_json,
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn submit_activation_request(
        &self,
        mission_id: &str,
        view_id: &str,
    ) -> Result<ActivationRequest> {
        let timestamp = now();
        let request = ActivationRequest {
            id: uuid::Uuid::new_v4().to_string(),
            mission_id: mission_id.into(),
            view_id: view_id.into(),
            status: ActivationRequestStatus::Pending,
            claimed_by: None,
            lease_expires_at: None,
            activation_id: None,
            created_at: timestamp,
            updated_at: timestamp,
        };
        let payload = serde_json::to_string(&request)?;
        let mut connection = self.connection()?;
        let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute("INSERT INTO activation_requests(id,mission_id,view_id,status,created_at,updated_at) VALUES (?1,?2,?3,'pending',?4,?4)", params![request.id, mission_id, view_id, timestamp])
            .map_err(map_constraint("view already has a live activation request"))?;
        append_chained_event(&tx, "activation.requested", Some(mission_id), &payload)?;
        tx.commit()?;
        Ok(request)
    }

    pub fn activation_requests(&self, mission_id: &str) -> Result<Vec<ActivationRequest>> {
        let connection = self.connection()?;
        let mut stmt = connection.prepare("SELECT id,mission_id,view_id,status,claimed_by,lease_expires_at,activation_id,created_at,updated_at FROM activation_requests WHERE mission_id=?1 ORDER BY created_at,id")?;
        let rows = stmt.query_map([mission_id], activation_request_from_row)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn activation_request(
        &self,
        mission_id: &str,
        id_or_view: &str,
    ) -> Result<ActivationRequest> {
        let connection = self.connection()?;
        connection.query_row("SELECT id,mission_id,view_id,status,claimed_by,lease_expires_at,activation_id,created_at,updated_at FROM activation_requests WHERE mission_id=?1 AND (id=?2 OR view_id=?2) ORDER BY created_at DESC LIMIT 1", params![mission_id,id_or_view], activation_request_from_row)
            .optional()?.ok_or_else(|| MawvError::new(ErrorCode::NotFound, format!("activation request {id_or_view:?} not found")))
    }

    pub fn claim_activation_request(
        &self,
        mission_id: &str,
        id_or_view: &str,
        claimant: &str,
        lease_seconds: i64,
    ) -> Result<ActivationRequest> {
        let mut connection = self.connection()?;
        let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now();
        let id: String = tx.query_row("SELECT id FROM activation_requests WHERE mission_id=?1 AND (id=?2 OR view_id=?2) AND (status='pending' OR (status='claimed' AND lease_expires_at < ?3)) ORDER BY created_at DESC LIMIT 1", params![mission_id,id_or_view,now], |row| row.get(0))
            .optional()?.ok_or_else(|| MawvError::new(ErrorCode::Busy, "activation request is not claimable"))?;
        tx.execute("UPDATE activation_requests SET status='claimed',claimed_by=?2,lease_expires_at=?3,updated_at=?4 WHERE id=?1", params![id,claimant,now + lease_seconds,now])?;
        append_chained_event(
            &tx,
            "activation.claimed",
            Some(mission_id),
            &serde_json::to_string(
                &serde_json::json!({"request_id":id,"claimed_by":claimant,"lease_expires_at":now+lease_seconds}),
            )?,
        )?;
        tx.commit()?;
        self.activation_request(mission_id, &id)
    }

    pub fn update_activation_request(
        &self,
        id: &str,
        status: ActivationRequestStatus,
        activation_id: Option<&str>,
    ) -> Result<()> {
        let mut connection = self.connection()?;
        let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mission_id: String = tx.query_row(
            "SELECT mission_id FROM activation_requests WHERE id=?1",
            [id],
            |row| row.get(0),
        )?;
        tx.execute("UPDATE activation_requests SET status=?2,activation_id=COALESCE(?3,activation_id),updated_at=?4 WHERE id=?1", params![id,activation_request_status(status),activation_id,now()])?;
        append_chained_event(
            &tx,
            "activation.request.updated",
            Some(&mission_id),
            &serde_json::to_string(
                &serde_json::json!({"request_id":id,"status":activation_request_status(status),"activation_id":activation_id}),
            )?,
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn insert_artifact(&self, artifact: &Artifact, bytes: &[u8]) -> Result<()> {
        const MAX_ARTIFACT: usize = 256 * 1024 * 1024;
        if bytes.len() > MAX_ARTIFACT {
            return Err(MawvError::new(
                ErrorCode::ArtifactTooLarge,
                "artifact exceeds 256 MiB",
            ));
        }
        let actual = hex::encode(Sha256::digest(bytes));
        if actual != artifact.digest {
            return Err(MawvError::new(
                ErrorCode::InvalidRequest,
                "artifact digest does not match content",
            ));
        }
        let path = self.artifacts_dir().join(&artifact.digest);
        if !path.exists() {
            write_new(&path, bytes)?;
        }
        let mut connection = self.connection()?;
        let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute("INSERT OR IGNORE INTO artifacts(digest,mission_id,view_id,agent_id,source_session,mime,size,created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)", params![artifact.digest,artifact.mission_id,artifact.view_id,artifact.agent_id,artifact.source_session,artifact.mime,artifact.size,artifact.created_at])?;
        append_chained_event(
            &tx,
            "artifact.stored",
            Some(&artifact.mission_id),
            &serde_json::to_string(artifact)?,
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn artifacts(&self, mission_id: &str) -> Result<Vec<Artifact>> {
        let connection = self.audit_connection()?;
        let mut stmt = connection.prepare("SELECT digest,mission_id,view_id,agent_id,source_session,mime,size,created_at FROM artifacts WHERE mission_id=?1 ORDER BY created_at,digest")?;
        let rows = stmt.query_map([mission_id], artifact_from_row)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn artifact(&self, digest: &str) -> Result<Artifact> {
        let connection = self.audit_connection()?;
        connection.query_row("SELECT digest,mission_id,view_id,agent_id,source_session,mime,size,created_at FROM artifacts WHERE digest=?1", [digest], artifact_from_row).optional()?.ok_or_else(|| MawvError::new(ErrorCode::NotFound, "artifact not found"))
    }

    pub fn update_activation(&self, activation: &crate::model::Activation) -> Result<()> {
        let payload_json = serde_json::to_string(activation)?;
        let validation_json = serde_json::to_string(&activation.validation)?;
        let mut connection = self.connection()?;
        let transaction =
            connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        transaction.execute(
            "UPDATE activations SET status=?2,validation_json=?3,finished_at=?4 WHERE id=?1",
            params![
                activation.id,
                activation_status(activation.status),
                validation_json,
                activation.finished_at
            ],
        )?;
        append_chained_event(
            &transaction,
            "activation.finished",
            Some(&activation.mission_id),
            &payload_json,
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn activations(&self, mission_id: &str) -> Result<Vec<crate::model::Activation>> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT id,mission_id,view_id,previous_view,status,validation_json,started_at,finished_at FROM activations WHERE mission_id=?1 ORDER BY started_at,id",
        )?;
        let rows = statement.query_map([mission_id], |row| {
            let status: String = row.get(4)?;
            let validation_json: String = row.get(5)?;
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                status,
                validation_json,
                row.get::<_, i64>(6)?,
                row.get::<_, Option<i64>>(7)?,
            ))
        })?;
        let mut result = Vec::new();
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
                "validating" => crate::model::ActivationStatus::Validating,
                "green" => crate::model::ActivationStatus::Green,
                "rolled_back" => crate::model::ActivationStatus::RolledBack,
                "degraded" => crate::model::ActivationStatus::Degraded,
                _ => {
                    return Err(MawvError::new(
                        ErrorCode::Internal,
                        format!("unknown activation status {status:?}"),
                    ));
                }
            };
            result.push(crate::model::Activation {
                id,
                mission_id,
                view_id,
                previous_view,
                status,
                validation: serde_json::from_str(&validation_json)?,
                phase_timings_ms: Default::default(),
                started_at,
                finished_at,
            });
        }
        Ok(result)
    }

    /// Append an event to the global audit chain. The insert runs inside a
    /// `BEGIN IMMEDIATE` transaction so concurrent writers serialize on the
    /// chain head. Hashing covers the exact stored `payload_json` bytes as a
    /// framed string along with sequence/timestamp/kind/mission/linkage.
    pub fn event(&self, kind: &str, payload: &impl serde::Serialize) -> Result<()> {
        let payload_json = serde_json::to_string(payload)?;
        let payload_value: serde_json::Value = serde_json::from_str(&payload_json)?;
        let mut connection = self.connection()?;
        let transaction =
            connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mission_id = crate::audit::infer_mission_id(&transaction, kind, &payload_value);
        append_chained_event(&transaction, kind, mission_id.as_deref(), &payload_json)?;
        transaction.commit()?;
        Ok(())
    }

    /// Append an event with explicit mission attribution. Coordinators must
    /// use this when the owning row does not exist yet (notably
    /// `activation.mode`) so the stored mission_id is never inference-order
    /// dependent.
    pub fn event_for_mission(
        &self,
        mission_id: &str,
        kind: &str,
        payload: &impl serde::Serialize,
    ) -> Result<()> {
        let payload_json = serde_json::to_string(payload)?;
        let mut connection = self.connection()?;
        let transaction =
            connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        append_chained_event(&transaction, kind, Some(mission_id), &payload_json)?;
        transaction.commit()?;
        Ok(())
    }
}

fn append_chained_event(
    connection: &Connection,
    kind: &str,
    mission_id: Option<&str>,
    payload_json: &str,
) -> Result<()> {
    let incomplete: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM events WHERE previous_hash IS NULL OR record_hash IS NULL)",
        [],
        |row| row.get(0),
    )?;
    if incomplete {
        return Err(MawvError::new(
            ErrorCode::Internal,
            "audit event chain contains missing hashes and must not be extended",
        ));
    }
    let head = connection
        .query_row(
            "SELECT sequence, record_hash FROM events ORDER BY sequence DESC LIMIT 1",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()?;
    let anchor = connection
        .query_row(
            "SELECT sequence,record_hash FROM audit_heads WHERE chain='global'",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    let (sequence, previous_hash) = match (head, anchor) {
        (None, Some((0, hash))) if hash == crate::audit::GENESIS_HASH => {
            (1, crate::audit::GENESIS_HASH.to_owned())
        }
        (None, None) => {
            return Err(MawvError::new(
                ErrorCode::Internal,
                "audit chain head anchor is missing",
            ));
        }
        (Some((_, None)), _) => {
            return Err(MawvError::new(
                ErrorCode::Internal,
                "audit event chain has an unhashed head; reopen the state store to rerun migration",
            ));
        }
        (Some((sequence, Some(hash))), Some((anchor_sequence, anchor_hash)))
            if sequence == anchor_sequence && hash == anchor_hash =>
        {
            (sequence + 1, hash)
        }
        _ => {
            return Err(MawvError::new(
                ErrorCode::Internal,
                "audit event chain head does not match its local anchor",
            ));
        }
    };
    let timestamp = now();
    let record_hash = crate::audit::compute_record_hash(
        sequence,
        timestamp,
        kind,
        mission_id,
        payload_json,
        &previous_hash,
    )?;
    connection.execute(
        "INSERT INTO events(timestamp,kind,mission_id,payload_json,previous_hash,record_hash) VALUES (?1,?2,?3,?4,?5,?6)",
        params![timestamp, kind, mission_id, payload_json, previous_hash, record_hash],
    )?;
    if connection.last_insert_rowid() != sequence {
        return Err(MawvError::new(
            ErrorCode::Internal,
            "audit event sequence diverged from the hash chain head",
        ));
    }
    let updated = connection.execute(
        "UPDATE audit_heads SET sequence=?1,record_hash=?2 WHERE chain='global'",
        params![sequence, record_hash],
    )?;
    if updated != 1 {
        return Err(MawvError::new(
            ErrorCode::Internal,
            "audit chain head anchor is missing",
        ));
    }
    Ok(())
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn write_new(path: &Path, content: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    match options.open(path) {
        Ok(mut file) => {
            file.write_all(content)?;
            file.sync_all()?;
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let existing = fs::read(path)?;
            if existing == content {
                Ok(())
            } else {
                Err(MawvError::new(
                    ErrorCode::AlreadyExists,
                    format!("immutable audit file {} differs", path.display()),
                ))
            }
        }
        Err(error) => Err(error.into()),
    }
}

fn map_constraint(message: &'static str) -> impl FnOnce(rusqlite::Error) -> MawvError {
    move |error| match error {
        rusqlite::Error::SqliteFailure(ref code, _)
            if code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
                || code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY =>
        {
            MawvError::new(ErrorCode::AlreadyExists, message)
        }
        other => other.into(),
    }
}

fn mission_status(value: MissionStatus) -> &'static str {
    match value {
        MissionStatus::Active => "active",
        MissionStatus::Finalized => "finalized",
        MissionStatus::Degraded => "degraded",
    }
}
fn parse_mission_status(value: String) -> rusqlite::Result<MissionStatus> {
    match value.as_str() {
        "active" => Ok(MissionStatus::Active),
        "finalized" => Ok(MissionStatus::Finalized),
        "degraded" => Ok(MissionStatus::Degraded),
        _ => Err(rusqlite::Error::InvalidQuery),
    }
}
fn agent_status(value: AgentStatus) -> &'static str {
    match value {
        AgentStatus::Ready => "ready",
        AgentStatus::Attached => "attached",
        AgentStatus::Stopped => "stopped",
        AgentStatus::Closed => "closed",
        AgentStatus::NeedsAttention => "needs_attention",
    }
}
fn parse_agent_status(value: String) -> rusqlite::Result<AgentStatus> {
    match value.as_str() {
        "ready" => Ok(AgentStatus::Ready),
        "attached" => Ok(AgentStatus::Attached),
        "stopped" => Ok(AgentStatus::Stopped),
        "closed" => Ok(AgentStatus::Closed),
        "needs_attention" => Ok(AgentStatus::NeedsAttention),
        _ => Err(rusqlite::Error::InvalidQuery),
    }
}
fn activation_request_status(value: ActivationRequestStatus) -> &'static str {
    match value {
        ActivationRequestStatus::Pending => "pending",
        ActivationRequestStatus::Claimed => "claimed",
        ActivationRequestStatus::Running => "running",
        ActivationRequestStatus::Succeeded => "succeeded",
        ActivationRequestStatus::Failed => "failed",
        ActivationRequestStatus::Stale => "stale",
    }
}

fn activation_request_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ActivationRequest> {
    let status = match row.get::<_, String>(3)?.as_str() {
        "pending" => ActivationRequestStatus::Pending,
        "claimed" => ActivationRequestStatus::Claimed,
        "running" => ActivationRequestStatus::Running,
        "succeeded" => ActivationRequestStatus::Succeeded,
        "failed" => ActivationRequestStatus::Failed,
        "stale" => ActivationRequestStatus::Stale,
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    Ok(ActivationRequest {
        id: row.get(0)?,
        mission_id: row.get(1)?,
        view_id: row.get(2)?,
        status,
        claimed_by: row.get(4)?,
        lease_expires_at: row.get(5)?,
        activation_id: row.get(6)?,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
    })
}

fn artifact_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Artifact> {
    Ok(Artifact {
        digest: row.get(0)?,
        mission_id: row.get(1)?,
        view_id: row.get(2)?,
        agent_id: row.get(3)?,
        source_session: row.get(4)?,
        mime: row.get(5)?,
        size: row.get::<_, i64>(6)? as u64,
        created_at: row.get(7)?,
    })
}
fn activation_status(value: crate::model::ActivationStatus) -> &'static str {
    use crate::model::ActivationStatus::*;
    match value {
        Validating => "validating",
        Green => "green",
        RolledBack => "rolled_back",
        Degraded => "degraded",
    }
}

fn mission_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Mission> {
    Ok(Mission {
        id: row.get(0)?,
        project_id: row.get(1)?,
        name: row.get(2)?,
        baseline: row.get(3)?,
        status: parse_mission_status(row.get(4)?)?,
        green_view: row.get(5)?,
        active_view: row.get(6)?,
        created_at: row.get(7)?,
    })
}

fn agent_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AgentSlot> {
    let scopes: String = row.get(5)?;
    let parsed_scopes = serde_json::from_str(&scopes).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(AgentSlot {
        id: row.get(0)?,
        mission_id: row.get(1)?,
        name: row.get(2)?,
        runtime: row.get(3)?,
        branch: row.get(4)?,
        scopes: parsed_scopes,
        lower_tree: row.get(6)?,
        sandbox_path: row.get::<_, Option<String>>(7)?.map(PathBuf::from),
        capability: row.get(8)?,
        status: parse_agent_status(row.get(9)?)?,
        checkpoint: row.get(10)?,
    })
}
