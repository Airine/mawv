use mawv_core::{
    config::ProjectConfig,
    git::{GitRepo, scope_hash},
    model::{AgentSlot, AgentStatus, ViewMember},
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
        "git {:?}: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().into()
}

fn commit_all(repo: &Path, message: &str) -> String {
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-m", message]);
    git(repo, &["rev-parse", "HEAD"])
}

fn fixture() -> (tempfile::TempDir, GitRepo, String, String, String) {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    fs::create_dir(&source).unwrap();
    git(&source, &["init", "-b", "main"]);
    git(&source, &["config", "user.name", "test"]);
    git(&source, &["config", "user.email", "test@example.com"]);
    fs::create_dir_all(source.join("frontend")).unwrap();
    fs::create_dir_all(source.join("backend")).unwrap();
    fs::write(source.join("frontend/app.txt"), "baseline frontend\n").unwrap();
    fs::write(source.join("backend/app.txt"), "baseline backend\n").unwrap();
    fs::write(source.join("kind"), "file before directory\n").unwrap();
    fs::write(source.join(".mawv.toml"), "[sandbox]\nnetwork = 'shared'\n").unwrap();
    let baseline = commit_all(&source, "baseline");

    git(&source, &["switch", "-c", "frontend"]);
    fs::write(source.join("frontend/app.txt"), "frontend branch\n").unwrap();
    let frontend = commit_all(&source, "frontend");
    git(&source, &["switch", "main"]);
    git(&source, &["switch", "-c", "backend"]);
    fs::write(source.join("backend/app.txt"), "backend branch\n").unwrap();
    let backend = commit_all(&source, "backend");
    git(&source, &["switch", "main"]);
    git(&source, &["switch", "-c", "conflict"]);
    fs::write(source.join("frontend/app.txt"), "conflicting frontend\n").unwrap();
    commit_all(&source, "conflict");
    git(&source, &["switch", "main"]);
    git(&source, &["switch", "-c", "shapes"]);
    fs::remove_file(source.join("backend/app.txt")).unwrap();
    fs::remove_file(source.join("kind")).unwrap();
    fs::create_dir(source.join("kind")).unwrap();
    fs::write(source.join("kind/child"), "directory after file\n").unwrap();
    std::os::unix::fs::symlink("app.txt", source.join("frontend/link")).unwrap();
    fs::write(source.join("frontend/run.sh"), "#!/bin/sh\nexit 0\n").unwrap();
    let mut permissions = fs::metadata(source.join("frontend/run.sh"))
        .unwrap()
        .permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
    fs::set_permissions(source.join("frontend/run.sh"), permissions).unwrap();
    fs::write(source.join("frontend/blob.bin"), [0, 255, 1, 2]).unwrap();
    commit_all(&source, "filesystem shapes");

    let bundle = root.path().join("repo.bundle");
    GitRepo::create_bundle(&source, &bundle).unwrap();
    let bare = root.path().join("bare.git");
    let repo = GitRepo::import_bundle(&bundle, &bare).unwrap();
    (root, repo, baseline, frontend, backend)
}

fn agent(id: &str, name: &str, branch: &str, scope: &str, lower_tree: &str) -> AgentSlot {
    AgentSlot {
        id: id.into(),
        mission_id: "mission".into(),
        name: name.into(),
        runtime: "codex".into(),
        branch: branch.into(),
        scopes: vec![scope.into()],
        lower_tree: lower_tree.into(),
        sandbox_path: None,
        capability: format!("cap-{id}"),
        status: AgentStatus::Ready,
        checkpoint: None,
    }
}

#[test]
fn repeated_ordered_composition_is_deterministic() {
    let (_root, repo, baseline, frontend, backend) = fixture();
    let baseline_tree = repo.tree_of(&baseline).unwrap();
    assert_eq!(
        repo.first_existing_tree(&[
            "0000000000000000000000000000000000000000".into(),
            baseline_tree.clone(),
        ])
        .unwrap(),
        Some(baseline_tree)
    );
    let config = ProjectConfig::default();
    let agents = vec![
        agent(
            "a",
            "frontend",
            "refs/heads/frontend",
            "frontend/**",
            &repo.tree_of(&baseline).unwrap(),
        ),
        agent(
            "b",
            "backend",
            "refs/heads/backend",
            "backend/**",
            &repo.tree_of(&baseline).unwrap(),
        ),
    ];
    let scope = scope_hash(&agents, &config).unwrap();
    let members = vec![
        ViewMember {
            agent_id: "a".into(),
            agent_name: "frontend".into(),
            branch: "refs/heads/frontend".into(),
            commit: frontend,
        },
        ViewMember {
            agent_id: "b".into(),
            agent_name: "backend".into(),
            branch: "refs/heads/backend".into(),
            commit: backend,
        },
    ];
    let first = repo
        .compose_view("mission", &baseline, None, members.clone(), scope.clone())
        .unwrap();
    let second = repo
        .compose_view("mission", &baseline, None, members, scope)
        .unwrap();
    assert_eq!(first.id, second.id);
    assert_eq!(first.result_tree, second.result_tree);
    assert_eq!(first.synthetic_commit, second.synthetic_commit);
    assert!(first.conflicts.is_none());
}

#[test]
fn conflict_is_structured_and_has_no_result_commit() {
    let (_root, repo, baseline, frontend, _backend) = fixture();
    let conflict = repo.ref_oid("refs/heads/conflict").unwrap();
    let view = repo
        .compose_view(
            "mission",
            &baseline,
            None,
            vec![
                ViewMember {
                    agent_id: "a".into(),
                    agent_name: "a".into(),
                    branch: "refs/heads/frontend".into(),
                    commit: frontend,
                },
                ViewMember {
                    agent_id: "c".into(),
                    agent_name: "c".into(),
                    branch: "refs/heads/conflict".into(),
                    commit: conflict,
                },
            ],
            "scope".into(),
        )
        .unwrap();
    assert!(view.result_tree.is_none());
    assert!(view.synthetic_commit.is_none());
    assert_eq!(view.conflicts.unwrap().paths, vec!["frontend/app.txt"]);
}

#[test]
fn delta_materialization_preserves_git_file_kinds() {
    use std::os::unix::fs::PermissionsExt;
    let (root, repo, baseline, _frontend, _backend) = fixture();
    let shapes = repo.ref_oid("refs/heads/shapes").unwrap();
    let destination = root.path().join("delta");
    repo.materialize_tree(&baseline, &destination).unwrap();
    repo.apply_tree_delta(&baseline, &shapes, &destination)
        .unwrap();
    assert!(!destination.join("backend/app.txt").exists());
    assert_eq!(
        fs::read(destination.join("kind/child")).unwrap(),
        b"directory after file\n"
    );
    assert_eq!(
        fs::read_link(destination.join("frontend/link")).unwrap(),
        Path::new("app.txt")
    );
    assert_ne!(
        fs::metadata(destination.join("frontend/run.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0
    );
    assert_eq!(
        fs::read(destination.join("frontend/blob.bin")).unwrap(),
        [0, 255, 1, 2]
    );
    assert!(
        fs::symlink_metadata(destination.join("frontend/link"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[test]
fn checkpoint_preserves_binary_symlink_mode_delete_and_directory_file_changes() {
    let (root, repo, baseline, _frontend, _backend) = fixture();
    let shapes = repo.ref_oid("refs/heads/shapes").unwrap();
    let lower_tree = repo.tree_of(&baseline).unwrap();
    repo.create_ref("refs/heads/mawv/mission/shapes-agent", &baseline)
        .unwrap();
    let workspace = root.path().join("checkpoint-shapes");
    repo.materialize_tree(&baseline, &workspace).unwrap();
    repo.apply_tree_delta(&baseline, &shapes, &workspace)
        .unwrap();
    let shapes_agent = agent(
        "shape",
        "shapes-agent",
        "refs/heads/mawv/mission/shapes-agent",
        "**",
        &lower_tree,
    );
    let result = repo
        .checkpoint(
            &shapes_agent,
            std::slice::from_ref(&shapes_agent),
            &ProjectConfig::default(),
            &workspace,
            "all Git file kinds",
        )
        .unwrap();
    assert_eq!(result.tree, repo.tree_of(&shapes).unwrap());
}

#[test]
fn checkpoint_transplants_only_the_sandbox_delta() {
    let (root, repo, baseline, _frontend, backend) = fixture();
    let config = ProjectConfig::default();
    repo.create_ref("refs/heads/mawv/mission/frontend-agent", &baseline)
        .unwrap();
    let backend_view = repo
        .compose_view(
            "mission",
            &baseline,
            None,
            vec![ViewMember {
                agent_id: "b".into(),
                agent_name: "backend".into(),
                branch: "refs/heads/backend".into(),
                commit: backend,
            }],
            "scope".into(),
        )
        .unwrap();
    let lower_tree = backend_view.result_tree.unwrap();
    let workspace = root.path().join("workspace");
    repo.materialize_tree(&lower_tree, &workspace).unwrap();
    fs::write(workspace.join("frontend/app.txt"), "agent edit\n").unwrap();

    let frontend_agent = agent(
        "a",
        "frontend-agent",
        "refs/heads/mawv/mission/frontend-agent",
        "frontend/**",
        &lower_tree,
    );
    let backend_agent = agent(
        "b",
        "backend-agent",
        "refs/heads/backend",
        "backend/**",
        &repo.tree_of(&baseline).unwrap(),
    );
    let result = repo
        .checkpoint(
            &frontend_agent,
            &[frontend_agent.clone(), backend_agent.clone()],
            &config,
            &workspace,
            "checkpoint",
        )
        .unwrap();
    assert_eq!(
        repo.file_at(&result.new_commit, "frontend/app.txt")
            .unwrap(),
        b"agent edit\n"
    );
    assert_eq!(
        repo.file_at(&result.new_commit, "backend/app.txt").unwrap(),
        b"baseline backend\n"
    );
    assert_eq!(result.changed_paths, vec!["frontend/app.txt"]);

    let repeated = repo
        .checkpoint(
            &frontend_agent,
            &[frontend_agent.clone(), backend_agent],
            &config,
            &workspace,
            "repeated checkpoint",
        )
        .unwrap();
    assert!(repeated.unchanged);
    assert_eq!(repeated.old_commit, result.new_commit);
    assert_eq!(repeated.new_commit, result.new_commit);
}

#[test]
fn scope_violation_does_not_move_ref() {
    let (root, repo, baseline, _frontend, _backend) = fixture();
    repo.create_ref("refs/heads/mawv/mission/frontend-agent", &baseline)
        .unwrap();
    let lower_tree = repo.tree_of(&baseline).unwrap();
    let workspace = root.path().join("workspace");
    repo.materialize_tree(&lower_tree, &workspace).unwrap();
    fs::write(workspace.join("backend/app.txt"), "escaped\n").unwrap();
    let frontend_agent = agent(
        "a",
        "frontend-agent",
        "refs/heads/mawv/mission/frontend-agent",
        "frontend/**",
        &lower_tree,
    );
    let backend_agent = agent(
        "b",
        "backend-agent",
        "refs/heads/backend",
        "backend/**",
        &lower_tree,
    );
    let error = repo
        .checkpoint(
            &frontend_agent,
            &[frontend_agent.clone(), backend_agent],
            &ProjectConfig::default(),
            &workspace,
            "bad",
        )
        .unwrap_err();
    assert_eq!(error.code, mawv_core::ErrorCode::ScopeViolation);
    assert_eq!(repo.ref_oid(&frontend_agent.branch).unwrap(), baseline);
}
