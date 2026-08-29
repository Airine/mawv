//! Focused tests for the read-only audit backend: schema migration and hash
//! backfill, forward-chain verification, mission filtering, capability
//! redaction, RPC wiring, read-only guarantees, and the Git LFS
//! false-positive regression.

use mawv_core::{
    ErrorCode,
    audit::{self, AUDIT_EXPORT_FORMAT, AUDIT_QUERY_MAX_LIMIT, AuditQuery, GENESIS_HASH},
    git::GitRepo,
    model::{
        Activation, ActivationStatus, AgentSlot, AgentStatus, EngineFingerprint, Mission,
        MissionStatus, Project, ViewManifest,
    },
    rpc::Request,
    service::MawvService,
    state::{StateStore, now},
};
use std::{fs, path::Path, process::Command};

const CAPABILITY: &str = "11111111-2222-3333-4444-555555555555";

fn project(id: &str, name: &str) -> Project {
    Project {
        id: id.into(),
        name: name.into(),
        baseline: "baseline".into(),
        bare_repo: Path::new("repos").join(format!("{id}.git")),
        config_path: Path::new("config").join(format!("{id}.toml")),
        created_at: now(),
    }
}

fn mission(id: &str, project_id: &str, name: &str) -> Mission {
    Mission {
        id: id.into(),
        project_id: project_id.into(),
        name: name.into(),
        baseline: "baseline".into(),
        status: MissionStatus::Active,
        green_view: None,
        active_view: None,
        created_at: now(),
    }
}

fn agent(id: &str, mission_id: &str, name: &str) -> AgentSlot {
    AgentSlot {
        id: id.into(),
        mission_id: mission_id.into(),
        name: name.into(),
        runtime: "codex".into(),
        branch: format!("refs/heads/mawv/{mission_id}/{name}"),
        scopes: vec!["src/**".into()],
        lower_tree: "tree".into(),
        sandbox_path: None,
        capability: CAPABILITY.into(),
        status: AgentStatus::Ready,
        checkpoint: None,
    }
}

fn view(id: &str, mission_id: &str) -> ViewManifest {
    ViewManifest {
        protocol: "mawv.v1".into(),
        id: id.into(),
        mission_id: mission_id.into(),
        baseline: "baseline".into(),
        parent_view: None,
        members: vec![],
        merge_steps: vec![],
        result_tree: Some("tree".into()),
        synthetic_commit: Some("commit".into()),
        engine: EngineFingerprint {
            git_version: "test".into(),
            merge_config: Default::default(),
            mawv_version: "0.1.0".into(),
        },
        scope_hash: "scope".into(),
        conflicts: None,
        created_at: 1,
    }
}

fn fixture() -> (tempfile::TempDir, StateStore) {
    let root = tempfile::tempdir().unwrap();
    let store = StateStore::open(root.path().join("state")).unwrap();
    (root, store)
}

fn event_count(store: &StateStore) -> i64 {
    store
        .connection()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
        .unwrap()
}

fn fail_event_kind(store: &StateStore, kind: &str) {
    store
        .connection()
        .unwrap()
        .execute_batch(&format!(
            "CREATE TRIGGER fail_audit_event BEFORE INSERT ON events \
             WHEN NEW.kind = '{kind}' BEGIN SELECT RAISE(FAIL, 'forced event failure'); END;"
        ))
        .unwrap();
}

fn allow_events(store: &StateStore) {
    store
        .connection()
        .unwrap()
        .execute_batch("DROP TRIGGER fail_audit_event")
        .unwrap();
}

#[test]
fn events_form_a_verifiable_chain_with_mission_attribution() {
    let (_root, store) = fixture();
    store.insert_project(&project("p1", "demo")).unwrap();
    store.insert_mission(&mission("m1", "p1", "alpha")).unwrap();
    store.insert_agent(&agent("a1", "m1", "worker")).unwrap();
    store.insert_mission(&mission("m2", "p1", "beta")).unwrap();

    // Global chain verifies: project.created + 2 missions + 1 agent.
    let verification = audit::verify(&store, None).unwrap();
    assert!(verification.valid);
    assert_eq!(verification.checked_events, 4);
    assert_eq!(verification.mission_event_count, 4);
    assert_eq!(verification.first_invalid_sequence, None);
    assert!(verification.head_hash.is_some());

    // Mission-scoped verification counts only attributed events.
    let verification = audit::verify(&store, Some("alpha")).unwrap();
    assert!(verification.valid);
    assert_eq!(verification.checked_events, 4);
    assert_eq!(verification.mission_event_count, 2);

    // project.created has no mission; mission events are attributed exactly.
    let all = audit::events(&store, AuditQuery::default()).unwrap();
    assert_eq!(all.len(), 4);
    let created = all
        .iter()
        .find(|event| event.kind == "project.created")
        .unwrap();
    assert_eq!(created.mission_id, None);
    for kind in ["mission.started", "agent.created"] {
        let event = all.iter().find(|event| event.kind == kind).unwrap();
        assert!(event.mission_id.is_some(), "{kind} must be attributed");
    }

    // Descending sequence order.
    let sequences: Vec<i64> = all.iter().map(|event| event.sequence).collect();
    let mut sorted = sequences.clone();
    sorted.sort_by(|a, b| b.cmp(a));
    assert_eq!(sequences, sorted);
    assert_eq!(all.last().unwrap().sequence, 1);
}

#[test]
fn chain_verification_detects_tampering() {
    let (_root, store) = fixture();
    store.insert_project(&project("p1", "demo")).unwrap();
    store.insert_mission(&mission("m1", "p1", "alpha")).unwrap();
    store.insert_agent(&agent("a1", "m1", "worker")).unwrap();

    store
        .connection()
        .unwrap()
        .execute(
            "UPDATE events SET payload_json='{\"forged\":true}' WHERE sequence=2",
            [],
        )
        .unwrap();

    let verification = audit::verify(&store, None).unwrap();
    assert!(!verification.valid);
    assert_eq!(verification.first_invalid_sequence, Some(2));
}

#[test]
fn tail_truncation_survives_reopen_and_blocks_future_mutations() {
    let (root, store) = fixture();
    store.insert_project(&project("p1", "demo")).unwrap();
    store.insert_mission(&mission("m1", "p1", "alpha")).unwrap();
    store.insert_agent(&agent("a1", "m1", "worker")).unwrap();

    let anchor_before = audit::verify(&store, None).unwrap();
    assert_eq!(anchor_before.local_anchor_sequence, Some(3));
    assert!(anchor_before.head_matches_local_anchor);
    store
        .connection()
        .unwrap()
        .execute("DELETE FROM events WHERE sequence=3", [])
        .unwrap();
    drop(store);

    // Reopening a v2 store must not silently reset the independently stored
    // local anchor to the now-shorter event table.
    let reopened = StateStore::open(root.path().join("state")).unwrap();
    let verification = audit::verify(&reopened, None).unwrap();
    assert!(!verification.valid);
    assert!(!verification.chain_valid);
    assert!(!verification.head_matches_local_anchor);
    assert_eq!(verification.local_anchor_sequence, Some(3));
    assert_eq!(verification.first_invalid_sequence, Some(3));

    // Appends fail closed, and the state mutation in the same transaction is
    // rolled back rather than accepting a fork from the truncated tail.
    let before = event_count(&reopened);
    assert!(
        reopened
            .insert_mission(&mission("m2", "p1", "blocked"))
            .is_err()
    );
    assert!(reopened.mission("m2").is_err());
    assert_eq!(event_count(&reopened), before);
}

#[test]
fn legacy_database_is_migrated_and_backfilled() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    fs::create_dir_all(&state).unwrap();
    {
        // Build a pre-audit schema database by hand.
        let connection = rusqlite::Connection::open(state.join("state.sqlite3")).unwrap();
        connection
            .execute_batch(
                r#"
                CREATE TABLE projects (
                    id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE,
                    baseline TEXT NOT NULL, bare_repo TEXT NOT NULL,
                    config_path TEXT NOT NULL, created_at INTEGER NOT NULL
                );
                CREATE TABLE missions (
                    id TEXT PRIMARY KEY,
                    project_id TEXT NOT NULL REFERENCES projects(id),
                    name TEXT NOT NULL, baseline TEXT NOT NULL, status TEXT NOT NULL,
                    green_view TEXT, active_view TEXT, created_at INTEGER NOT NULL,
                    UNIQUE(project_id, name)
                );
                CREATE TABLE agents (
                    id TEXT PRIMARY KEY,
                    mission_id TEXT NOT NULL REFERENCES missions(id),
                    name TEXT NOT NULL, branch TEXT NOT NULL UNIQUE,
                    scopes_json TEXT NOT NULL, lower_tree TEXT NOT NULL,
                    sandbox_path TEXT, capability TEXT NOT NULL,
                    status TEXT NOT NULL, checkpoint TEXT,
                    UNIQUE(mission_id, name)
                );
                CREATE TABLE events (
                    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
                    timestamp INTEGER NOT NULL,
                    kind TEXT NOT NULL,
                    payload_json TEXT NOT NULL
                );
                INSERT INTO projects VALUES ('p1','demo','base','repos/p1.git','config/p1.toml',1);
                INSERT INTO missions VALUES ('m1','p1','alpha','base','active',NULL,NULL,2);
                INSERT INTO agents VALUES ('a1','m1','worker','refs/heads/mawv/alpha/worker','[]','tree',NULL,'cap','ready',NULL);
                "#,
            )
            .unwrap();
        let legacy_events = [
            (
                "project.created",
                serde_json::json!({"id":"p1","name":"demo"}),
            ),
            (
                "mission.started",
                serde_json::json!({"id":"m1","project_id":"p1"}),
            ),
            (
                "agent.checkpointed",
                serde_json::json!({"agent_id":"a1","commit":"abc"}),
            ),
            ("custom.orphan", serde_json::json!({"note":true})),
        ];
        for (kind, payload) in legacy_events {
            connection
                .execute(
                    "INSERT INTO events(timestamp,kind,payload_json) VALUES (?1,?2,?3)",
                    rusqlite::params![1, kind, payload.to_string()],
                )
                .unwrap();
        }
    }

    // Opening the store migrates and backfills in one transaction.
    let store = StateStore::open(&state).unwrap();
    let verification = audit::verify(&store, None).unwrap();
    assert!(verification.valid, "backfilled chain must verify");
    assert_eq!(verification.checked_events, 4);

    let events = audit::events(&store, AuditQuery::default()).unwrap();
    let by_kind = |kind: &str| events.iter().find(|event| event.kind == kind).unwrap();
    assert_eq!(by_kind("project.created").mission_id, None);
    assert_eq!(by_kind("mission.started").mission_id.as_deref(), Some("m1"));
    // Related-table backfill: agent.checkpointed resolves through agents.
    assert_eq!(
        by_kind("agent.checkpointed").mission_id.as_deref(),
        Some("m1")
    );
    assert_eq!(by_kind("custom.orphan").mission_id, None);
    assert_eq!(by_kind("project.created").previous_hash, GENESIS_HASH);

    // New events continue the backfilled chain seamlessly.
    store
        .event("custom.appended", &serde_json::json!({"mission_id": "m1"}))
        .unwrap();
    let verification = audit::verify(&store, Some("m1")).unwrap();
    assert!(verification.valid);
    assert_eq!(verification.checked_events, 5);
    assert_eq!(verification.mission_event_count, 3);
}

#[test]
fn event_queries_filter_and_paginate() {
    let (_root, store) = fixture();
    store.insert_project(&project("p1", "demo")).unwrap();
    store.insert_mission(&mission("m1", "p1", "alpha")).unwrap();
    store.insert_mission(&mission("m2", "p1", "beta")).unwrap();
    store.insert_agent(&agent("a1", "m1", "worker")).unwrap();

    // Mission filter (by name) with descending order.
    let events = audit::events(
        &store,
        AuditQuery {
            mission: Some("alpha".into()),
            ..AuditQuery::default()
        },
    )
    .unwrap();
    assert_eq!(events.len(), 2);
    assert!(
        events
            .iter()
            .all(|event| event.mission_id.as_deref() == Some("m1"))
    );

    // Kind filter.
    let events = audit::events(
        &store,
        AuditQuery {
            kind: Some("mission.started".into()),
            ..AuditQuery::default()
        },
    )
    .unwrap();
    assert_eq!(events.len(), 2);
    assert!(events.iter().all(|event| event.kind == "mission.started"));

    // before_sequence is exclusive.
    let events = audit::events(
        &store,
        AuditQuery {
            before_sequence: Some(3),
            ..AuditQuery::default()
        },
    )
    .unwrap();
    assert!(events.iter().all(|event| event.sequence < 3));
    assert_eq!(events.len(), 2);

    // Limit is honored.
    let events = audit::events(
        &store,
        AuditQuery {
            limit: Some(1),
            ..AuditQuery::default()
        },
    )
    .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].sequence, 4);

    // Limit above the hard cap is rejected.
    let error = audit::events(
        &store,
        AuditQuery {
            limit: Some(AUDIT_QUERY_MAX_LIMIT + 1),
            ..AuditQuery::default()
        },
    )
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
}

#[test]
fn snapshot_is_redacted_and_summarizes() {
    let (_root, store) = fixture();
    store.insert_project(&project("p1", "demo")).unwrap();
    store.insert_mission(&mission("m1", "p1", "alpha")).unwrap();
    store.insert_agent(&agent("a1", "m1", "worker")).unwrap();
    store.insert_view(&view("v1", "m1")).unwrap();
    let activation = Activation {
        id: "act1".into(),
        mission_id: "m1".into(),
        view_id: "v1".into(),
        previous_view: None,
        status: ActivationStatus::Green,
        validation: vec![],
        phase_timings_ms: Default::default(),
        started_at: 1,
        finished_at: Some(2),
    };
    store.insert_activation(&activation).unwrap();
    store.update_activation(&activation).unwrap();

    let snapshot = audit::snapshot(&store, "alpha").unwrap();
    assert_eq!(snapshot.project.name, "demo");
    assert_eq!(snapshot.mission.id, "m1");
    assert_eq!(snapshot.agents.len(), 1);
    assert_eq!(snapshot.views.len(), 1);
    assert_eq!(snapshot.activations.len(), 1);
    assert_eq!(snapshot.validation.green, 1);
    assert_eq!(snapshot.runtime.status, audit::AuditRuntimeStatus::Stopped);
    assert_eq!(snapshot.chain.event_count, 6);
    assert!(snapshot.chain.head_matches_local_anchor);
    assert_eq!(
        snapshot.chain.head_sequence,
        snapshot.chain.local_anchor_sequence
    );
    assert!(!snapshot.chain.external_anchor);
    assert!(snapshot.mission_event_count >= 5);

    // The serialized snapshot must never leak capabilities or sandbox paths.
    let text = serde_json::to_string(&snapshot).unwrap();
    assert!(!text.contains(CAPABILITY));
    assert!(!text.contains("\"capability\""));
    assert!(!text.contains("sandbox_path"));

    // Redaction also applies to event payloads (agent.created carries one).
    let events = audit::events(
        &store,
        AuditQuery {
            kind: Some("agent.created".into()),
            ..AuditQuery::default()
        },
    )
    .unwrap();
    let text = serde_json::to_string(&events).unwrap();
    assert!(!text.contains(CAPABILITY));
    assert!(text.contains("[redacted]"));
}

#[test]
fn audit_rpc_commands_are_read_only() {
    let root = tempfile::tempdir().unwrap();
    let service = MawvService::open(root.path().join("state")).unwrap();
    service
        .store
        .insert_project(&project("p1", "demo"))
        .unwrap();
    service
        .store
        .insert_mission(&mission("m1", "p1", "alpha"))
        .unwrap();
    service
        .store
        .insert_agent(&agent("a1", "m1", "worker"))
        .unwrap();

    let before = event_count(&service.store);
    let head_before = audit::verify(&service.store, None).unwrap().head_hash;

    let snapshot = service.handle(Request::new(
        "audit.snapshot",
        serde_json::json!({"mission": "alpha"}),
    ));
    assert!(snapshot.ok, "{:?}", snapshot.error);
    let events = service.handle(Request::new(
        "audit.events",
        serde_json::json!({"mission": "m1", "limit": 10}),
    ));
    assert!(events.ok, "{:?}", events.error);
    let verify = service.handle(Request::new(
        "audit.verify",
        serde_json::json!({"mission": "alpha"}),
    ));
    assert!(verify.ok, "{:?}", verify.error);
    let export = service.handle(Request::new(
        "audit.export",
        serde_json::json!({"mission": "alpha"}),
    ));
    assert!(export.ok, "{:?}", export.error);
    let verify_all = service.handle(Request::new("audit.verify", serde_json::json!({})));
    assert!(verify_all.ok, "{:?}", verify_all.error);

    // Audit dispatch must not mutate state: no new events, same chain head.
    assert_eq!(event_count(&service.store), before);
    assert_eq!(
        audit::verify(&service.store, None).unwrap().head_hash,
        head_before
    );

    // Oversized page is rejected through the RPC surface too.
    let oversized = service.handle(Request::new(
        "audit.events",
        serde_json::json!({"limit": AUDIT_QUERY_MAX_LIMIT + 1}),
    ));
    assert!(!oversized.ok);
    assert_eq!(oversized.error.unwrap().code, ErrorCode::InvalidRequest);
}

#[test]
fn export_is_a_versioned_self_contained_bundle() {
    let (_root, store) = fixture();
    store.insert_project(&project("p1", "demo")).unwrap();
    store.insert_mission(&mission("m1", "p1", "alpha")).unwrap();
    store.insert_agent(&agent("a1", "m1", "worker")).unwrap();
    store.insert_view(&view("v1", "m1")).unwrap(); // writes immutable manifest file
    store
        .insert_activation(&Activation {
            id: "act1".into(),
            mission_id: "m1".into(),
            view_id: "v1".into(),
            previous_view: None,
            status: ActivationStatus::Green,
            validation: vec![mawv_core::model::ValidationRun {
                name: "contract".into(),
                kind: mawv_core::config::ValidationKind::Contract,
                command: "true".into(),
                success: true,
                exit_code: Some(0),
                timed_out: false,
                duration_ms: 1,
                log_path: store.validation_dir().join("act1-contract.log"),
            }],
            phase_timings_ms: Default::default(),
            started_at: 1,
            finished_at: Some(2),
        })
        .unwrap();
    fs::write(store.validation_dir().join("act1-contract.log"), "ok\n").unwrap();
    // A views row whose immutable manifest file is missing on disk.
    store
        .connection()
        .unwrap()
        .execute(
            "INSERT INTO views(id,mission_id,manifest_json,clean,created_at) VALUES ('v2','m1',?1,1,1)",
            [serde_json::to_string(&view("v2", "m1")).unwrap()],
        )
        .unwrap();

    let export = audit::export(&store, "alpha").unwrap();
    assert_eq!(export.format, AUDIT_EXPORT_FORMAT);
    assert_eq!(export.snapshot.mission.id, "m1");
    assert!(export.verification.chain_valid);
    assert!(!export.verification.artifacts_current_valid);
    assert!(!export.verification.valid);
    assert_eq!(
        export.integrity.record_hash_payload,
        "exact_stored_payload_json_bytes"
    );
    assert_eq!(
        export.integrity.exported_payload,
        "redacted_projection_not_hash_input"
    );
    assert!(export.integrity.local_head_anchor);
    assert!(!export.integrity.external_anchor);

    // Export events ascend by sequence and stay mission-scoped + redacted.
    let sequences: Vec<i64> = export.events.iter().map(|event| event.sequence).collect();
    let mut sorted = sequences.clone();
    sorted.sort();
    assert_eq!(sequences, sorted);
    assert!(
        export
            .events
            .iter()
            .all(|event| event.mission_id.as_deref() == Some("m1"))
    );
    let text = serde_json::to_string(&export).unwrap();
    assert!(!text.contains(CAPABILITY));
    assert!(!text.contains("\"command\":\"true\""));
    assert!(
        !text.contains(
            store
                .validation_dir()
                .join("act1-contract.log")
                .to_string_lossy()
                .as_ref()
        )
    );
    let activation_json = serde_json::to_value(&export.snapshot.activations[0]).unwrap();
    assert!(activation_json["validation"][0].get("command").is_none());
    assert!(activation_json["validation"][0].get("log_path").is_none());

    // Artifact metadata: existing manifest + log carry current digests that
    // are explicitly marked as non-historical; the missing file is reported.
    let manifest = export
        .artifacts
        .iter()
        .find(|artifact| artifact.kind == "manifest" && artifact.path.ends_with("v1.json"))
        .unwrap();
    assert!(manifest.exists);
    assert_eq!(manifest.parseable, Some(true));
    assert!(manifest.current_sha256.is_some());
    assert_eq!(manifest.historical_sha256, None);
    assert_eq!(manifest.digest_scope, "current_digest_only");
    let log = export
        .artifacts
        .iter()
        .find(|artifact| artifact.kind == "validation_log")
        .unwrap();
    assert!(log.exists);
    assert!(log.current_sha256.is_some());
    let missing = export
        .artifacts
        .iter()
        .find(|artifact| artifact.path.ends_with("v2.json"))
        .unwrap();
    assert!(!missing.exists);
    assert_eq!(missing.current_sha256, None);

    // The export must not write bundle files into the state tree.
    assert!(!store.root().join("export.json").exists());
}

#[test]
fn verify_reports_mission_artifacts() {
    let (_root, store) = fixture();
    store.insert_project(&project("p1", "demo")).unwrap();
    store.insert_mission(&mission("m1", "p1", "alpha")).unwrap();
    store.insert_view(&view("v1", "m1")).unwrap();

    let verification = audit::verify(&store, Some("alpha")).unwrap();
    assert!(verification.valid);
    assert!(verification.chain_valid);
    assert!(verification.artifacts_current_valid);
    assert_eq!(verification.artifacts.len(), 1);
    assert!(verification.artifacts[0].exists);
    assert_eq!(
        verification.artifacts[0].digest_scope,
        "current_digest_only"
    );
}

#[test]
fn payload_redaction_is_recursive_case_insensitive_and_suffix_aware() {
    let (_root, store) = fixture();
    store.insert_project(&project("p1", "demo")).unwrap();
    store.insert_mission(&mission("m1", "p1", "alpha")).unwrap();
    let secrets = [
        "cap-value",
        "token-value",
        "secret-value",
        "password-value",
        "authorization-value",
        "cookie-value",
    ];
    store
        .event_for_mission(
            "m1",
            "custom.secrets",
            &serde_json::json!({
                "CAPABILITY": secrets[0],
                "refreshToken": secrets[1],
                "nested": [{
                    "client_SECRET": secrets[2],
                    "dbPassword": secrets[3],
                    "proxyAuthorization": secrets[4],
                    "session_cookie": secrets[5],
                    "safe": "visible"
                }]
            }),
        )
        .unwrap();

    let serialized = serde_json::to_string(&audit::export(&store, "alpha").unwrap()).unwrap();
    for secret in secrets {
        assert!(!serialized.contains(secret));
    }
    assert!(serialized.contains("visible"));
    assert!(serialized.contains("[redacted]"));
}

#[test]
fn event_and_export_payloads_redact_daemon_owned_host_paths() {
    let (root, store) = fixture();
    let bare_repo = root.path().join("private/repos/p1.git");
    let config_path = root.path().join("private/config/p1.toml");
    let sandbox_path = root.path().join("private/sandboxes/a1/workspace");
    let mut project = project("p1", "demo");
    project.bare_repo = bare_repo.clone();
    project.config_path = config_path.clone();
    store.insert_project(&project).unwrap();
    store.insert_mission(&mission("m1", "p1", "alpha")).unwrap();
    let mut agent = agent("a1", "m1", "worker");
    agent.sandbox_path = Some(sandbox_path.clone());
    store.insert_agent(&agent).unwrap();

    let all_events = serde_json::to_string(
        &audit::events(
            &store,
            AuditQuery {
                limit: Some(100),
                ..AuditQuery::default()
            },
        )
        .unwrap(),
    )
    .unwrap();
    for path in [&bare_repo, &config_path, &sandbox_path] {
        assert!(!all_events.contains(path.to_string_lossy().as_ref()));
    }
    assert!(all_events.contains("\"bare_repo\":\"[redacted]\""));
    assert!(all_events.contains("\"config_path\":\"[redacted]\""));
    assert!(all_events.contains("\"sandbox_path\":\"[redacted]\""));

    let exported = serde_json::to_string(&audit::export(&store, "alpha").unwrap()).unwrap();
    assert!(!exported.contains(sandbox_path.to_string_lossy().as_ref()));
    assert!(!exported.contains(root.path().to_string_lossy().as_ref()));
}

#[test]
fn artifact_reads_reject_lexical_and_symlink_escape_and_bad_manifests() {
    let (root, store) = fixture();
    store.insert_project(&project("p1", "demo")).unwrap();
    store.insert_mission(&mission("m1", "p1", "alpha")).unwrap();
    store.insert_view(&view("v1", "m1")).unwrap();
    fs::write(store.manifests_dir().join("v1.json"), "not-json\n").unwrap();

    let outside = root.path().join("outside-secret.log");
    fs::write(&outside, "must-not-be-read-or-returned").unwrap();
    let mut runs = vec![mawv_core::model::ValidationRun {
        name: "outside".into(),
        kind: mawv_core::config::ValidationKind::Contract,
        command: "cat outside".into(),
        success: true,
        exit_code: Some(0),
        timed_out: false,
        duration_ms: 1,
        log_path: outside.clone(),
    }];
    #[cfg(unix)]
    {
        let link = store.validation_dir().join("linked.log");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        runs.push(mawv_core::model::ValidationRun {
            name: "symlink".into(),
            kind: mawv_core::config::ValidationKind::Contract,
            command: "cat link".into(),
            success: true,
            exit_code: Some(0),
            timed_out: false,
            duration_ms: 1,
            log_path: link,
        });
    }
    store
        .insert_activation(&Activation {
            id: "act1".into(),
            mission_id: "m1".into(),
            view_id: "v1".into(),
            previous_view: None,
            status: ActivationStatus::Green,
            validation: runs,
            phase_timings_ms: Default::default(),
            started_at: 1,
            finished_at: Some(2),
        })
        .unwrap();

    let verification = audit::verify(&store, Some("alpha")).unwrap();
    assert!(verification.chain_valid);
    assert!(!verification.artifacts_current_valid);
    assert!(!verification.valid);
    let manifest = verification
        .artifacts
        .iter()
        .find(|artifact| artifact.kind == "manifest")
        .unwrap();
    assert!(manifest.exists);
    assert_eq!(manifest.parseable, Some(false));
    assert!(manifest.current_sha256.is_some());
    assert_eq!(manifest.digest_scope, "current_digest_only");
    for artifact in verification
        .artifacts
        .iter()
        .filter(|artifact| artifact.kind == "validation_log")
    {
        assert!(!artifact.exists);
        assert!(!Path::new(&artifact.path).is_absolute());
    }
    let serialized = serde_json::to_string(&verification).unwrap();
    assert!(!serialized.contains(outside.to_string_lossy().as_ref()));
    assert!(!serialized.contains("must-not-be-read-or-returned"));
}

#[test]
fn v2_incomplete_hashes_are_not_reanchored_and_block_appends() {
    let (root, store) = fixture();
    store.insert_project(&project("p1", "demo")).unwrap();
    store.insert_mission(&mission("m1", "p1", "alpha")).unwrap();
    store
        .connection()
        .unwrap()
        .execute(
            "UPDATE events SET previous_hash=NULL,record_hash=NULL WHERE sequence=2",
            [],
        )
        .unwrap();

    let reopened = StateStore::open(store.root()).unwrap();
    let verification = audit::verify(&reopened, None).unwrap();
    assert!(!verification.chain_valid);
    assert!(!verification.valid);
    assert_eq!(verification.first_invalid_sequence, Some(2));
    assert_eq!(verification.checked_events, 2);
    let before = event_count(&reopened);
    assert!(
        reopened
            .event("custom.must-fail", &serde_json::json!({"value": true}))
            .is_err()
    );
    assert_eq!(event_count(&reopened), before);
    let missing_hashes: i64 = reopened
        .connection()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM events WHERE previous_hash IS NULL OR record_hash IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(missing_hashes, 1, "v2 corruption must remain visible");
    let user_version: i64 = reopened
        .connection()
        .unwrap()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(user_version, 2);
    drop(root);
}

#[test]
fn mutation_and_event_failures_roll_back_together() {
    let (_root, store) = fixture();
    fail_event_kind(&store, "project.created");
    assert!(store.insert_project(&project("p0", "failed")).is_err());
    assert_eq!(event_count(&store), 0);
    assert!(store.project("p0").is_err());
    allow_events(&store);

    store.insert_project(&project("p1", "demo")).unwrap();
    fail_event_kind(&store, "mission.started");
    assert!(store.insert_mission(&mission("m1", "p1", "alpha")).is_err());
    assert!(store.mission("m1").is_err());
    assert_eq!(event_count(&store), 1);
    allow_events(&store);

    store.insert_mission(&mission("m1", "p1", "alpha")).unwrap();
    fail_event_kind(&store, "agent.created");
    assert!(store.insert_agent(&agent("a1", "m1", "worker")).is_err());
    assert!(store.agent("m1", "a1").is_err());
    assert_eq!(event_count(&store), 2);
    allow_events(&store);

    store.insert_agent(&agent("a1", "m1", "worker")).unwrap();
    fail_event_kind(&store, "agent.checkpointed");
    assert!(store.update_agent_checkpoint("a1", "commit").is_err());
    assert_eq!(store.agent("m1", "a1").unwrap().checkpoint, None);
    assert_eq!(event_count(&store), 3);
    allow_events(&store);

    fail_event_kind(&store, "mission.updated");
    assert!(
        store
            .update_mission_views("m1", Some("v1"), Some("v1"), None)
            .is_err()
    );
    assert_eq!(store.mission("m1").unwrap().active_view, None);
    assert_eq!(event_count(&store), 3);
    allow_events(&store);

    fail_event_kind(&store, "view.proposed");
    assert!(store.insert_view(&view("v1", "m1")).is_err());
    assert!(store.view("v1").is_err());
    assert_eq!(event_count(&store), 3);
    allow_events(&store);

    store.insert_view(&view("v1", "m1")).unwrap();
    let mut activation = Activation {
        id: "act1".into(),
        mission_id: "m1".into(),
        view_id: "v1".into(),
        previous_view: None,
        status: ActivationStatus::Validating,
        validation: vec![],
        phase_timings_ms: Default::default(),
        started_at: 1,
        finished_at: None,
    };
    fail_event_kind(&store, "activation.started");
    assert!(store.insert_activation(&activation).is_err());
    assert!(store.activations("m1").unwrap().is_empty());
    allow_events(&store);

    store.insert_activation(&activation).unwrap();
    let before_update = event_count(&store);
    activation.status = ActivationStatus::Green;
    activation.finished_at = Some(2);
    fail_event_kind(&store, "activation.finished");
    assert!(store.update_activation(&activation).is_err());
    let stored = store.activations("m1").unwrap().pop().unwrap();
    assert_eq!(stored.status, ActivationStatus::Validating);
    assert_eq!(stored.finished_at, None);
    assert_eq!(event_count(&store), before_update);
}

#[test]
fn audit_connection_is_query_only_and_explicit_mission_event_is_attributed() {
    let (_root, store) = fixture();
    store.insert_project(&project("p1", "demo")).unwrap();
    store.insert_mission(&mission("m1", "p1", "alpha")).unwrap();
    let audit_connection = store.audit_connection().unwrap();
    let query_only: i64 = audit_connection
        .query_row("PRAGMA query_only", [], |row| row.get(0))
        .unwrap();
    assert_eq!(query_only, 1);
    assert!(
        audit_connection
            .execute(
                "INSERT INTO events(timestamp,kind,payload_json) VALUES (1,'bad','{}')",
                [],
            )
            .is_err()
    );

    store
        .event_for_mission(
            "m1",
            "activation.mode",
            &serde_json::json!({"activation_id":"not-inserted-yet","mode":"restart"}),
        )
        .unwrap();
    let events = audit::events(
        &store,
        AuditQuery {
            mission: Some("m1".into()),
            kind: Some("activation.mode".into()),
            ..AuditQuery::default()
        },
    )
    .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].mission_id.as_deref(), Some("m1"));
}

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().into()
}

fn lfs_fixture(files: &[(&str, &str)]) -> (tempfile::TempDir, GitRepo, String) {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    fs::create_dir(&source).unwrap();
    git(&source, &["init", "-b", "main"]);
    git(&source, &["config", "user.name", "test"]);
    git(&source, &["config", "user.email", "test@example.com"]);
    fs::write(source.join(".mawv.toml"), "[sandbox]\nnetwork = 'shared'\n").unwrap();
    for (path, content) in files {
        fs::write(source.join(path), content).unwrap();
    }
    git(&source, &["add", "-A"]);
    git(&source, &["commit", "-m", "baseline"]);
    let baseline = git(&source, &["rev-parse", "HEAD"]);
    (root, GitRepo::new(source.join(".git")), baseline)
}

#[test]
fn lfs_complete_pointer_is_rejected() {
    let pointer = "version https://git-lfs.github.com/spec/v1\n\
oid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d22e80d3\n\
size 12345\n";
    let (_root, repo, baseline) = lfs_fixture(&[("asset.bin", pointer)]);
    let error = repo.validate_supported(&baseline).unwrap_err();
    assert_eq!(error.code, ErrorCode::UnsupportedRepoFeature);
}

#[test]
fn source_mentioning_lfs_spec_url_is_not_a_false_positive() {
    let source = "// the pointer format starts with version https://git-lfs.github.com/spec/v1\n\
fn main() { println!(\"version https://git-lfs.github.com/spec/v1\"); }\n";
    let (_root, repo, baseline) = lfs_fixture(&[("main.rs", source)]);
    repo.validate_supported(&baseline).unwrap();
}
