use mawv_core::{
    ErrorCode, MawvService,
    model::{
        ActivationRequestStatus, Artifact, EngineFingerprint, Mission, MissionStatus, Project,
        ViewManifest,
    },
    state::{StateStore, now},
};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

fn fixture() -> (tempfile::TempDir, StateStore) {
    let root = tempfile::tempdir().unwrap();
    let store = StateStore::open(root.path().join("state")).unwrap();
    store
        .insert_project(&Project {
            id: "p".into(),
            name: "project".into(),
            baseline: "base".into(),
            bare_repo: PathBuf::from("repo"),
            config_path: PathBuf::from("config"),
            created_at: now(),
        })
        .unwrap();
    store
        .insert_mission(&Mission {
            id: "m".into(),
            project_id: "p".into(),
            name: "mission".into(),
            baseline: "base".into(),
            status: MissionStatus::Active,
            green_view: None,
            active_view: None,
            created_at: now(),
        })
        .unwrap();
    store
        .insert_view(&ViewManifest {
            protocol: "mawv.v1".into(),
            id: "v".into(),
            mission_id: "m".into(),
            baseline: "base".into(),
            parent_view: None,
            members: vec![],
            merge_steps: vec![],
            result_tree: Some("tree".into()),
            synthetic_commit: Some("commit".into()),
            engine: EngineFingerprint {
                git_version: "test".into(),
                merge_config: Default::default(),
                mawv_version: "test".into(),
            },
            scope_hash: "scope".into(),
            conflicts: None,
            created_at: now(),
        })
        .unwrap();
    (root, store)
}

#[test]
fn activation_requests_are_single_claimant_and_audited() {
    let (_root, store) = fixture();
    let request = store.submit_activation_request("m", "v").unwrap();
    assert_eq!(request.status, ActivationRequestStatus::Pending);
    assert_eq!(
        store.submit_activation_request("m", "v").unwrap_err().code,
        ErrorCode::AlreadyExists
    );
    let claimed = store
        .claim_activation_request("m", &request.id, "ops-1", 60)
        .unwrap();
    assert_eq!(claimed.status, ActivationRequestStatus::Claimed);
    assert_eq!(claimed.claimed_by.as_deref(), Some("ops-1"));
    assert_eq!(
        store
            .claim_activation_request("m", &request.id, "ops-2", 60)
            .unwrap_err()
            .code,
        ErrorCode::Busy
    );
    store
        .update_activation_request(&request.id, ActivationRequestStatus::Running, None)
        .unwrap();
    store
        .update_activation_request(
            &request.id,
            ActivationRequestStatus::Succeeded,
            Some("activation"),
        )
        .unwrap();
    let final_request = store.activation_request("m", &request.id).unwrap();
    assert_eq!(final_request.activation_id.as_deref(), Some("activation"));
}

#[test]
fn artifacts_are_content_addressed_and_not_exported_to_host() {
    let (root, store) = fixture();
    let bytes = b"trace payload";
    let digest = hex::encode(Sha256::digest(bytes));
    let artifact = Artifact {
        digest: digest.clone(),
        mission_id: "m".into(),
        view_id: Some("v".into()),
        agent_id: None,
        source_session: Some("ops".into()),
        mime: "text/plain".into(),
        size: bytes.len() as u64,
        created_at: now(),
    };
    store.insert_artifact(&artifact, bytes).unwrap();
    assert_eq!(
        std::fs::read(store.artifacts_dir().join(&digest)).unwrap(),
        bytes
    );
    assert_eq!(store.artifacts("m").unwrap().len(), 1);
    assert!(!root.path().join("output").exists());

    let mut invalid = artifact;
    invalid.digest = "00".repeat(32);
    assert_eq!(
        store.insert_artifact(&invalid, bytes).unwrap_err().code,
        ErrorCode::InvalidRequest
    );
}

#[test]
fn role_credentials_are_hashed_and_sessions_are_persisted() {
    let (_root, store) = fixture();
    store
        .set_mission_control("m", Some("goal"), "codex", "pi", "required")
        .unwrap();
    store
        .set_role_credential("m", "ops", "top-secret-token")
        .unwrap();
    assert!(
        store
            .check_role_credential("m", "ops", "top-secret-token")
            .unwrap()
    );
    assert!(!store.check_role_credential("m", "ops", "wrong").unwrap());
    let connection = store.connection().unwrap();
    let stored: String = connection
        .query_row("SELECT token_hash FROM role_credentials", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_ne!(stored, "top-secret-token");
    let service = MawvService {
        store: store.clone(),
    };
    assert_eq!(
        service
            .dispatch("ops.pending", serde_json::json!({"mission":"mission"}))
            .unwrap_err()
            .code,
        ErrorCode::PermissionDenied
    );
    service
        .dispatch(
            "ops.pending",
            serde_json::json!({"mission":"mission","_role_credential":"top-secret-token"}),
        )
        .unwrap();

    store
        .upsert_session(&mawv_core::model::SessionRecord {
            id: "session".into(),
            mission_id: "m".into(),
            agent_id: None,
            role: "ops".into(),
            runtime: "pi".into(),
            generation: 2,
            status: "connected".into(),
            connected_at: Some(now()),
            disconnected_at: None,
            updated_at: now(),
        })
        .unwrap();
    let sessions = store.sessions("m").unwrap();
    assert_eq!(sessions[0].generation, 2);
    assert_eq!(sessions[0].status, "connected");
}
