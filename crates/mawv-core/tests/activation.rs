use mawv_core::{
    ErrorCode,
    activation::ActivationManager,
    config::ProjectConfig,
    git::GitRepo,
    model::{Mission, MissionStatus, Project, ViewMember},
    sandbox::SnapshotManager,
    state::{StateStore, now},
};
use std::{fs, path::Path, process::Command};

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().into()
}

#[test]
fn failed_candidate_restores_last_green_runtime() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    fs::create_dir(&source).unwrap();
    git(&source, &["init", "-b", "main"]);
    git(&source, &["config", "user.name", "test"]);
    git(&source, &["config", "user.email", "test@example.com"]);
    fs::write(source.join("app.txt"), "green\n").unwrap();
    fs::write(
        source.join(".mawv.toml"),
        r#"
[runtime]
start = "while :; do sleep 60; done"
health = "test -f app.txt"
restart_on = ["app.txt"]

[[validation]]
name = "contract"
kind = "contract"
command = "grep -q '^green$' app.txt"
timeout_seconds = 5

[derived]
lockfiles = ["lock.file"]
migrations = ["migrations/**"]
"#,
    )
    .unwrap();
    git(&source, &["add", "-A"]);
    git(&source, &["commit", "-m", "baseline"]);
    let baseline = git(&source, &["rev-parse", "HEAD"]);
    git(&source, &["switch", "-c", "bad"]);
    fs::write(source.join("app.txt"), "red\n").unwrap();
    git(&source, &["add", "app.txt"]);
    git(&source, &["commit", "-m", "bad"]);
    let bad_commit = git(&source, &["rev-parse", "HEAD"]);
    git(&source, &["switch", "main"]);
    git(&source, &["switch", "-c", "lock"]);
    fs::write(source.join("lock.file"), "new dependency graph\n").unwrap();
    git(&source, &["add", "lock.file"]);
    git(&source, &["commit", "-m", "lock change"]);
    let lock_commit = git(&source, &["rev-parse", "HEAD"]);
    git(&source, &["switch", "main"]);
    git(&source, &["switch", "-c", "good-feature"]);
    fs::write(source.join("feature.txt"), "green feature\n").unwrap();
    git(&source, &["add", "feature.txt"]);
    git(&source, &["commit", "-m", "good feature"]);
    let good_commit = git(&source, &["rev-parse", "HEAD"]);

    let bundle = root.path().join("repo.bundle");
    GitRepo::create_bundle(&source, &bundle).unwrap();
    let state = StateStore::open(root.path().join("state")).unwrap();
    let bare = state.repos_dir().join("project.git");
    let repo = GitRepo::import_bundle(&bundle, &bare).unwrap();
    let config_path = state.config_dir().join("project.toml");
    fs::write(&config_path, repo.file_at(&baseline, ".mawv.toml").unwrap()).unwrap();
    let config = ProjectConfig::load(&config_path).unwrap();
    let project = Project {
        id: "project".into(),
        name: "project".into(),
        baseline: baseline.clone(),
        bare_repo: bare,
        config_path,
        created_at: now(),
    };
    state.insert_project(&project).unwrap();
    let mission = Mission {
        id: "mission".into(),
        project_id: project.id.clone(),
        name: "mission".into(),
        baseline: baseline.clone(),
        status: MissionStatus::Active,
        green_view: None,
        active_view: None,
        created_at: now(),
    };
    state.insert_mission(&mission).unwrap();

    let baseline_view = repo
        .compose_view(&mission.id, &baseline, None, vec![], "scope".into())
        .unwrap();
    state.insert_view(&baseline_view).unwrap();
    let manager = ActivationManager::new(state.runtime_dir());
    let snapshots = SnapshotManager::detect(state.snapshots_dir());
    let baseline_activation = manager
        .activate(&state, &repo, &config, &mission, &baseline_view, &snapshots)
        .unwrap();
    for phase in ["snapshot", "runtime_prepare", "runtime_delta"] {
        assert!(
            baseline_activation.phase_timings_ms.contains_key(phase),
            "missing phase timing {phase}"
        );
    }
    assert_eq!(
        fs::read(state.runtime_dir().join("mission/active/app.txt")).unwrap(),
        b"green\n"
    );
    let baseline_pid = fs::read_to_string(state.runtime_dir().join("mission/runtime.pid"))
        .unwrap()
        .trim()
        .to_owned();

    let good_view = repo
        .compose_view(
            &mission.id,
            &baseline,
            Some(baseline_view.id.clone()),
            vec![ViewMember {
                agent_id: "good".into(),
                agent_name: "good".into(),
                branch: "refs/heads/good-feature".into(),
                commit: good_commit,
            }],
            "scope".into(),
        )
        .unwrap();
    state.insert_view(&good_view).unwrap();
    let current_mission = state.mission(&mission.id).unwrap();
    manager
        .activate(
            &state,
            &repo,
            &config,
            &current_mission,
            &good_view,
            &snapshots,
        )
        .unwrap();
    assert_eq!(
        fs::read(state.runtime_dir().join("mission/active/feature.txt")).unwrap(),
        b"green feature\n"
    );
    assert_eq!(
        fs::read_to_string(state.runtime_dir().join("mission/runtime.pid"))
            .unwrap()
            .trim(),
        baseline_pid
    );

    let bad_view = repo
        .compose_view(
            &mission.id,
            &baseline,
            Some(good_view.id.clone()),
            vec![ViewMember {
                agent_id: "bad".into(),
                agent_name: "bad".into(),
                branch: "refs/heads/bad".into(),
                commit: bad_commit,
            }],
            "scope".into(),
        )
        .unwrap();
    state.insert_view(&bad_view).unwrap();
    let current_mission = state.mission(&mission.id).unwrap();
    let error = manager
        .activate(
            &state,
            &repo,
            &config,
            &current_mission,
            &bad_view,
            &snapshots,
        )
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ActivationFailed);
    assert_eq!(
        fs::read(state.runtime_dir().join("mission/active/app.txt")).unwrap(),
        b"green\n"
    );
    assert_eq!(
        fs::read(state.runtime_dir().join("mission/active/feature.txt")).unwrap(),
        b"green feature\n"
    );
    let restored = state.mission(&mission.id).unwrap();
    assert_eq!(restored.green_view.as_deref(), Some(good_view.id.as_str()));
    assert_eq!(restored.active_view.as_deref(), Some(good_view.id.as_str()));
    let rollback_pid = fs::read_to_string(state.runtime_dir().join("mission/runtime.pid"))
        .unwrap()
        .trim()
        .to_owned();
    assert_ne!(rollback_pid, baseline_pid);

    let lock_view = repo
        .compose_view(
            &mission.id,
            &baseline,
            Some(baseline_view.id.clone()),
            vec![ViewMember {
                agent_id: "lock".into(),
                agent_name: "lock".into(),
                branch: "refs/heads/lock".into(),
                commit: lock_commit,
            }],
            "scope".into(),
        )
        .unwrap();
    let current_mission = state.mission(&mission.id).unwrap();
    let error = manager
        .activate(
            &state,
            &repo,
            &config,
            &current_mission,
            &lock_view,
            &snapshots,
        )
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::DerivedLayerRequired);
    assert_eq!(
        fs::read(state.runtime_dir().join("mission/active/app.txt")).unwrap(),
        b"green\n"
    );
    let _ = Command::new("kill")
        .args(["-KILL", "--", &format!("-{rollback_pid}")])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}
