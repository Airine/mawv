use crate::{
    ErrorCode, MawvError, Result,
    config::{ProjectConfig, ValidationKind, compile_glob},
    git::GitRepo,
    model::{
        Activation, ActivationStatus, Mission, MissionStatus, RuntimeState, RuntimeStatus,
        ValidationRun, ViewManifest,
    },
    sandbox::{SnapshotManager, copy_snapshot_to_runtime},
    state::{StateStore, now},
};
use fs2::FileExt;
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

#[derive(Debug, Clone)]
pub struct ActivationManager {
    runtime_root: PathBuf,
}

impl ActivationManager {
    pub fn new(runtime_root: impl Into<PathBuf>) -> Self {
        Self {
            runtime_root: runtime_root.into(),
        }
    }

    pub fn activate(
        &self,
        store: &StateStore,
        repo: &GitRepo,
        config: &ProjectConfig,
        mission: &Mission,
        view: &ViewManifest,
        snapshots: &SnapshotManager,
    ) -> Result<Activation> {
        let result_tree = view.result_tree.as_deref().ok_or_else(|| {
            MawvError::new(
                ErrorCode::MergeConflict,
                "conflicted views cannot be activated",
            )
        })?;
        self.reject_derived_layer(repo, config, &mission.baseline, result_tree)?;
        let mission_root = self.runtime_root.join(&mission.id);
        fs::create_dir_all(&mission_root)?;
        let lock_file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(mission_root.join("ops.lock"))?;
        lock_file.try_lock_exclusive().map_err(|_| {
            MawvError::new(
                ErrorCode::Busy,
                "another runtime operation holds the ops lease",
            )
        })?;

        let id = uuid::Uuid::new_v4().to_string();
        let mut activation = Activation {
            id: id.clone(),
            mission_id: mission.id.clone(),
            view_id: view.id.clone(),
            previous_view: mission.active_view.clone(),
            status: ActivationStatus::Validating,
            validation: Vec::new(),
            phase_timings_ms: BTreeMap::new(),
            started_at: now(),
            finished_at: None,
        };
        let snapshot_started = Instant::now();
        let snapshot = snapshots.ensure(repo, result_tree)?;
        record_phase(&mut activation, "snapshot", snapshot_started.elapsed());
        let active = mission_root.join("active");
        let candidate = mission_root.join(format!("candidate-{id}"));
        let previous = mission_root.join(format!("previous-{id}"));
        if candidate.exists() {
            remove_writable_tree(&candidate)?;
        }
        let prepare_started = Instant::now();
        copy_snapshot_to_runtime(&snapshot, &candidate)?;
        record_phase(
            &mut activation,
            "runtime_prepare",
            prepare_started.elapsed(),
        );
        let old_tree = mission
            .active_view
            .as_deref()
            .map(|id| store.view(id))
            .transpose()?
            .and_then(|manifest| manifest.result_tree);
        let changed_paths = old_tree
            .as_deref()
            .map(|old| repo.changed_paths(old, result_tree))
            .transpose()?
            .unwrap_or_default();
        let restart_matchers = config
            .runtime
            .restart_on
            .iter()
            .map(|pattern| compile_glob(pattern))
            .collect::<Result<Vec<_>>>()?;
        let managed_process_missing = config.runtime.start.is_some()
            && !managed_process_alive(&mission_root.join("runtime.pid"));
        let restart_required = !active.exists()
            || old_tree.is_none()
            || managed_process_missing
            || changed_paths.iter().any(|path| {
                restart_matchers
                    .iter()
                    .any(|matcher| matcher.is_match(path))
            });
        store.event_for_mission(
            &mission.id,
            "activation.mode",
            &serde_json::json!({"activation_id": &activation.id, "mode": if restart_required { "restart" } else { "hmr" }, "changed_paths": &changed_paths}),
        )?;

        if active.exists() {
            let backup_started = Instant::now();
            copy_snapshot_to_runtime(&active, &previous)?;
            record_phase(&mut activation, "runtime_backup", backup_started.elapsed());
        }
        store.insert_activation(&activation)?;
        let stop_result = if active.exists() && restart_required {
            stop_runtime(
                "runtime.stop",
                config.runtime.stop.as_deref(),
                &active,
                &mission_root,
                store,
                &activation.id,
                &mut activation.validation,
            )
        } else {
            Ok(())
        };
        let delta_started = Instant::now();
        let switch_result = stop_result.and_then(|()| {
            if active.exists() {
                sync_changed_paths(&candidate, &active, &changed_paths)?;
                remove_writable_tree(&candidate)
            } else {
                fs::rename(&candidate, &active).map_err(Into::into)
            }
        });
        record_phase(&mut activation, "runtime_delta", delta_started.elapsed());

        let validation_result = switch_result.and_then(|()| -> Result<()> {
            if restart_required {
                start_runtime(
                    "runtime.start",
                    config.runtime.start.as_deref(),
                    &active,
                    &mission_root,
                    store,
                    &activation.id,
                    &mut activation.validation,
                )?;
            }
            for step in &config.validation {
                let run = run_command(
                    &step.name,
                    step.kind,
                    &step.command,
                    &active,
                    step.timeout_seconds,
                    store,
                    &activation.id,
                )?;
                let success = run.success;
                activation.validation.push(run);
                if !success {
                    return Err(MawvError::new(
                        ErrorCode::ActivationFailed,
                        format!("validation step {:?} failed", step.name),
                    ));
                }
            }
            run_optional(
                "runtime.health",
                config.runtime.health.as_deref(),
                &active,
                60,
                store,
                &activation.id,
                &mut activation.validation,
            )?;
            verify_endpoints(config)?;
            repo.verify_worktree_matches(result_tree, &active)?;
            Ok(())
        });

        match validation_result {
            Ok(()) => {
                activation.status = ActivationStatus::Green;
                activation.finished_at = Some(now());
                write_runtime_marker(
                    &mission_root,
                    &RuntimeState {
                        mission_id: mission.id.clone(),
                        active_view: Some(view.id.clone()),
                        green_view: Some(view.id.clone()),
                        status: RuntimeStatus::Running,
                        marker_path: mission_root.join("runtime.json"),
                    },
                )?;
                if previous.exists() {
                    remove_writable_tree(&previous)?;
                }
                store.update_activation(&activation)?;
                store.update_mission_views(
                    &mission.id,
                    Some(&view.id),
                    Some(&view.id),
                    Some(MissionStatus::Active),
                )?;
                FileExt::unlock(&lock_file)?;
                Ok(activation)
            }
            Err(validation_error) => {
                let rollback = self.restore_previous(
                    &mut activation,
                    RollbackContext {
                        repo,
                        previous_tree: old_tree.as_deref(),
                        config,
                        store,
                        mission_root: &mission_root,
                        active: &active,
                        previous: &previous,
                    },
                );
                activation.finished_at = Some(now());
                match rollback {
                    Ok(()) => {
                        activation.status = ActivationStatus::RolledBack;
                        write_runtime_marker(
                            &mission_root,
                            &RuntimeState {
                                mission_id: mission.id.clone(),
                                active_view: mission.active_view.clone(),
                                green_view: mission.green_view.clone(),
                                status: if mission.active_view.is_some() {
                                    RuntimeStatus::Running
                                } else {
                                    RuntimeStatus::Stopped
                                },
                                marker_path: mission_root.join("runtime.json"),
                            },
                        )?;
                        store.update_activation(&activation)?;
                        FileExt::unlock(&lock_file)?;
                        Err(MawvError::new(
                            ErrorCode::ActivationFailed,
                            validation_error.to_string(),
                        )
                        .with_details(&activation))
                    }
                    Err(rollback_error) => {
                        activation.status = ActivationStatus::Degraded;
                        write_runtime_marker(
                            &mission_root,
                            &RuntimeState {
                                mission_id: mission.id.clone(),
                                active_view: None,
                                green_view: mission.green_view.clone(),
                                status: RuntimeStatus::Degraded,
                                marker_path: mission_root.join("runtime.json"),
                            },
                        )?;
                        store.update_activation(&activation)?;
                        store.mark_mission_degraded(&mission.id)?;
                        let _ = FileExt::unlock(&lock_file);
                        Err(MawvError::new(ErrorCode::RollbackFailed, format!("activation failed and rollback could not restore service: {rollback_error}")).with_details(serde_json::json!({"activation": activation, "activation_error": validation_error.to_string()})))
                    }
                }
            }
        }
    }

    fn reject_derived_layer(
        &self,
        repo: &GitRepo,
        config: &ProjectConfig,
        baseline: &str,
        result_tree: &str,
    ) -> Result<()> {
        let paths = repo.changed_paths(baseline, result_tree)?;
        let patterns = config
            .derived
            .lockfiles
            .iter()
            .chain(config.derived.migrations.iter())
            .map(|pattern| compile_glob(pattern))
            .collect::<Result<Vec<_>>>()?;
        let blocked: Vec<_> = paths
            .into_iter()
            .filter(|path| patterns.iter().any(|pattern| pattern.is_match(path)))
            .collect();
        if blocked.is_empty() {
            Ok(())
        } else {
            Err(MawvError::new(ErrorCode::DerivedLayerRequired, "candidate changes dependency lockfiles or migrations; v1 can compose it but cannot activate it").with_details(serde_json::json!({"paths": blocked})))
        }
    }

    fn restore_previous(
        &self,
        activation: &mut Activation,
        context: RollbackContext<'_>,
    ) -> Result<()> {
        let RollbackContext {
            repo,
            previous_tree,
            config,
            store,
            mission_root,
            active,
            previous,
        } = context;
        let _ = stop_runtime(
            "rollback.stop_failed",
            config.runtime.stop.as_deref(),
            active,
            mission_root,
            store,
            &activation.id,
            &mut activation.validation,
        );
        if active.exists() {
            let failed = mission_root.join(format!("failed-{}", activation.id));
            fs::rename(active, &failed)?;
        }
        if activation.previous_view.is_some() && !previous.exists() {
            return Err(MawvError::new(
                ErrorCode::RollbackFailed,
                "the recorded previous runtime directory is missing",
            ));
        }
        if previous.exists() {
            fs::rename(previous, active)?;
            start_runtime(
                "rollback.start",
                config.runtime.start.as_deref(),
                active,
                mission_root,
                store,
                &activation.id,
                &mut activation.validation,
            )?;
            run_optional(
                "rollback.health",
                config.runtime.health.as_deref(),
                active,
                60,
                store,
                &activation.id,
                &mut activation.validation,
            )?;
            if let Some(tree) = previous_tree {
                repo.verify_worktree_matches(tree, active)?;
            }
        }
        Ok(())
    }
}

fn verify_endpoints(config: &ProjectConfig) -> Result<()> {
    for endpoint in &config.runtime.endpoints {
        let address = std::net::SocketAddr::from(([127, 0, 0, 1], endpoint.port));
        std::net::TcpStream::connect_timeout(&address, Duration::from_secs(2)).map_err(
            |error| {
                MawvError::new(
                    ErrorCode::EndpointUnavailable,
                    format!(
                        "runtime endpoint {:?} is unavailable on port {}: {error}",
                        endpoint.name, endpoint.port
                    ),
                )
            },
        )?;
    }
    Ok(())
}

struct RollbackContext<'a> {
    repo: &'a GitRepo,
    previous_tree: Option<&'a str>,
    config: &'a ProjectConfig,
    store: &'a StateStore,
    mission_root: &'a Path,
    active: &'a Path,
    previous: &'a Path,
}

fn record_phase(activation: &mut Activation, name: &str, duration: Duration) {
    activation
        .phase_timings_ms
        .insert(name.to_owned(), duration.as_secs_f64() * 1_000.0);
}

fn sync_changed_paths(source_root: &Path, destination_root: &Path, paths: &[String]) -> Result<()> {
    let mut removals: Vec<_> = paths.iter().collect();
    removals.sort_by_key(|path| std::cmp::Reverse(path.matches('/').count()));
    for relative in removals {
        let source = source_root.join(relative);
        if !source.exists() && fs::symlink_metadata(&source).is_err() {
            remove_path_if_present(&destination_root.join(relative))?;
        }
    }
    let mut additions: Vec<_> = paths.iter().collect();
    additions.sort_by_key(|path| path.matches('/').count());
    for relative in additions {
        let source = source_root.join(relative);
        let Ok(metadata) = fs::symlink_metadata(&source) else {
            continue;
        };
        let destination = destination_root.join(relative);
        ensure_parent_directories(destination_root, &destination)?;
        if metadata.is_dir() {
            if destination.exists() && !destination.is_dir() {
                remove_path_if_present(&destination)?;
            }
            fs::create_dir_all(&destination)?;
            continue;
        }
        if destination.is_dir() {
            fs::remove_dir_all(&destination)?;
        }
        let parent = destination.parent().ok_or_else(|| {
            MawvError::new(ErrorCode::Internal, "runtime path has no parent directory")
        })?;
        let temporary = parent.join(format!(".mawv-{}.tmp", uuid::Uuid::new_v4()));
        if metadata.file_type().is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(&source)?, &temporary)?;
        } else if metadata.is_file() {
            fs::copy(&source, &temporary)?;
            fs::set_permissions(&temporary, metadata.permissions())?;
            File::open(&temporary)?.sync_all()?;
        } else {
            return Err(MawvError::new(
                ErrorCode::UnsupportedRepoFeature,
                format!("unsupported runtime file type at {relative:?}"),
            ));
        }
        fs::rename(temporary, destination)?;
    }
    Ok(())
}

fn managed_process_alive(pid_path: &Path) -> bool {
    let Some(pid) = fs::read_to_string(pid_path)
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
    else {
        return false;
    };
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn ensure_parent_directories(root: &Path, destination: &Path) -> Result<()> {
    let parent = destination.parent().ok_or_else(|| {
        MawvError::new(ErrorCode::Internal, "runtime path has no parent directory")
    })?;
    let relative = parent.strip_prefix(root).map_err(MawvError::internal)?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component);
        if let Ok(metadata) = fs::symlink_metadata(&current)
            && (!metadata.is_dir() || metadata.file_type().is_symlink())
        {
            remove_path_if_present(&current)?;
        }
        fs::create_dir_all(&current)?;
    }
    Ok(())
}

fn remove_path_if_present(path: &Path) -> Result<()> {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    if metadata.is_dir() {
        fs::remove_dir_all(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn start_runtime(
    name: &str,
    command: Option<&str>,
    cwd: &Path,
    mission_root: &Path,
    _store: &StateStore,
    _activation_id: &str,
    output: &mut Vec<ValidationRun>,
) -> Result<()> {
    let Some(command) = command else {
        return Ok(());
    };
    let log_path = mission_root.join("runtime.log");
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let stderr = log.try_clone()?;
    let started = Instant::now();
    let mut child = Command::new("/bin/sh")
        .args(["-lc", command])
        .current_dir(cwd)
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(stderr))
        .process_group(0)
        .spawn()?;
    thread::sleep(Duration::from_millis(200));
    let early_status = child.try_wait()?;
    let success = early_status.as_ref().is_none_or(|status| status.success());
    if early_status.is_none() {
        fs::write(
            mission_root.join("runtime.pid"),
            format!("{}\n", child.id()),
        )?;
    }
    let run = ValidationRun {
        name: name.into(),
        kind: ValidationKind::Smoke,
        command: command.into(),
        success,
        exit_code: early_status.and_then(|status| status.code()),
        timed_out: false,
        duration_ms: started.elapsed().as_millis(),
        log_path,
    };
    output.push(run);
    if success {
        Ok(())
    } else {
        Err(MawvError::new(
            ErrorCode::ActivationFailed,
            "runtime start command exited unsuccessfully",
        ))
    }
}

fn stop_runtime(
    name: &str,
    command: Option<&str>,
    cwd: &Path,
    mission_root: &Path,
    store: &StateStore,
    activation_id: &str,
    output: &mut Vec<ValidationRun>,
) -> Result<()> {
    let command_result = run_optional(name, command, cwd, 60, store, activation_id, output);
    let pid_path = mission_root.join("runtime.pid");
    if let Ok(text) = fs::read_to_string(&pid_path) {
        if let Ok(pid) = text.trim().parse::<u32>() {
            let _ = Command::new("kill")
                .args(["-TERM", "--", &format!("-{pid}")])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            thread::sleep(Duration::from_millis(100));
            let _ = Command::new("kill")
                .args(["-KILL", "--", &format!("-{pid}")])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = fs::remove_file(pid_path);
    }
    command_result
}

fn run_optional(
    name: &str,
    command: Option<&str>,
    cwd: &Path,
    timeout: u64,
    store: &StateStore,
    activation_id: &str,
    output: &mut Vec<ValidationRun>,
) -> Result<()> {
    let Some(command) = command else {
        return Ok(());
    };
    let run = run_command(
        name,
        ValidationKind::Smoke,
        command,
        cwd,
        timeout,
        store,
        activation_id,
    )?;
    let success = run.success;
    output.push(run);
    if success {
        Ok(())
    } else {
        Err(MawvError::new(
            ErrorCode::ActivationFailed,
            format!("runtime command {name:?} failed"),
        ))
    }
}

fn run_command(
    name: &str,
    kind: ValidationKind,
    command: &str,
    cwd: &Path,
    timeout_seconds: u64,
    store: &StateStore,
    activation_id: &str,
) -> Result<ValidationRun> {
    let safe_name: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect();
    let log_path = store
        .validation_dir()
        .join(format!("{activation_id}-{safe_name}.log"));
    let log = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&log_path)?;
    let stderr = log.try_clone()?;
    let started = Instant::now();
    let mut child = Command::new("/bin/sh")
        .args(["-lc", command])
        .current_dir(cwd)
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(stderr))
        .process_group(0)
        .spawn()?;
    let deadline = started + Duration::from_secs(timeout_seconds.max(1));
    let (exit_code, timed_out) = loop {
        if let Some(status) = child.try_wait()? {
            break (status.code(), false);
        }
        if Instant::now() >= deadline {
            let pid = child.id();
            let _ = Command::new("kill")
                .args(["-TERM", "--", &format!("-{pid}")])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            thread::sleep(Duration::from_millis(100));
            let _ = Command::new("kill")
                .args(["-KILL", "--", &format!("-{pid}")])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let status = child.wait()?;
            break (status.code(), true);
        }
        thread::sleep(Duration::from_millis(25));
    };
    let success = exit_code == Some(0) && !timed_out;
    Ok(ValidationRun {
        name: name.into(),
        kind,
        command: command.into(),
        success,
        exit_code,
        timed_out,
        duration_ms: started.elapsed().as_millis(),
        log_path,
    })
}

fn write_runtime_marker(root: &Path, state: &RuntimeState) -> Result<()> {
    let path = root.join("runtime.json");
    let temporary = root.join("runtime.json.tmp");
    let mut file = File::create(&temporary)?;
    serde_json::to_writer_pretty(&mut file, state)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    fs::rename(temporary, path)?;
    Ok(())
}

fn remove_writable_tree(path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    make_writable(path)?;
    fs::remove_dir_all(path)?;
    Ok(())
}

fn make_writable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_symlink() {
        let mut permissions = metadata.permissions();
        permissions.set_mode(permissions.mode() | 0o700);
        fs::set_permissions(path, permissions)?;
    }
    if metadata.is_dir() {
        for entry in fs::read_dir(path)? {
            make_writable(&entry?.path())?;
        }
    }
    Ok(())
}
