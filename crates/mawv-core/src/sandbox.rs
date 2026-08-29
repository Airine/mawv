use crate::{
    ErrorCode, MawvError, Result,
    config::{NetworkPolicy, ProjectConfig},
    git::GitRepo,
    model::SandboxLease,
};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotBackend {
    Btrfs,
    Portable,
}

#[derive(Debug, Clone)]
pub struct SnapshotManager {
    root: PathBuf,
    backend: SnapshotBackend,
}

impl SnapshotManager {
    pub fn detect(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let backend = if cfg!(target_os = "linux") && command_exists("btrfs") && is_btrfs(&root) {
            SnapshotBackend::Btrfs
        } else {
            SnapshotBackend::Portable
        };
        Self { root, backend }
    }

    pub fn backend(&self) -> SnapshotBackend {
        self.backend
    }

    pub fn ensure(&self, repo: &GitRepo, tree: &str) -> Result<PathBuf> {
        let destination = self.root.join(tree);
        let ready_dir = self.root.join(".ready");
        let ready = ready_dir.join(tree);
        if destination.is_dir() && ready.is_file() {
            repair_snapshot_permissions(&destination, self.backend)?;
            return Ok(destination);
        }
        fs::create_dir_all(&self.root)?;
        fs::create_dir_all(&ready_dir)?;
        if destination.exists() {
            cleanup_snapshot(&destination, self.backend)?;
        }
        let temporary = self
            .root
            .join(format!(".{tree}.{}.tmp", std::process::id()));
        if temporary.exists() {
            cleanup_snapshot(&temporary, self.backend)?;
        }
        match self.backend {
            SnapshotBackend::Btrfs => {
                if let Some((parent_tree, parent)) =
                    existing_snapshot(repo, &self.root, &ready_dir)?
                {
                    let output = Command::new("btrfs")
                        .args(["subvolume", "snapshot"])
                        .arg(parent)
                        .arg(&temporary)
                        .output()?;
                    if !output.status.success() {
                        return Err(command_error("clone Btrfs snapshot", output));
                    }
                    // A snapshot cloned from an immutable lower inherits the
                    // Btrfs read-only property. Clear it before applying the
                    // candidate tree delta; chmod alone fails with EPERM on a
                    // read-only subvolume.
                    let output = Command::new("btrfs")
                        .args(["property", "set", "-ts"])
                        .arg(&temporary)
                        .args(["ro", "false"])
                        .output()?;
                    if !output.status.success() {
                        return Err(command_error("make Btrfs snapshot writable", output));
                    }
                    make_writable(&temporary)?;
                    repo.apply_tree_delta(&parent_tree, tree, &temporary)?;
                } else {
                    let output = Command::new("btrfs")
                        .args(["subvolume", "create"])
                        .arg(&temporary)
                        .output()?;
                    if !output.status.success() {
                        return Err(command_error("create Btrfs snapshot subvolume", output));
                    }
                    repo.materialize_tree(tree, &temporary)?;
                }
            }
            SnapshotBackend::Portable => {
                fs::create_dir(&temporary)?;
                repo.materialize_tree(tree, &temporary)?;
            }
        }
        make_read_only(&temporary)?;
        if self.backend == SnapshotBackend::Btrfs {
            let output = Command::new("btrfs")
                .args(["property", "set", "-ts"])
                .arg(&temporary)
                .args(["ro", "true"])
                .output()?;
            if !output.status.success() {
                return Err(command_error("mark Btrfs snapshot read-only", output));
            }
        }
        match fs::rename(&temporary, &destination) {
            Ok(()) => {
                fs::write(ready, format!("{tree}\n"))?;
                Ok(destination)
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                cleanup_snapshot(&temporary, self.backend)?;
                Ok(destination)
            }
            Err(error) => Err(error.into()),
        }
    }
}

fn existing_snapshot(
    repo: &GitRepo,
    root: &Path,
    ready_dir: &Path,
) -> Result<Option<(String, PathBuf)>> {
    let mut candidates = Vec::new();
    for entry in fs::read_dir(ready_dir)? {
        let entry = entry?;
        let tree = entry.file_name().to_string_lossy().into_owned();
        let snapshot = root.join(&tree);
        if entry.path().is_file() && snapshot.is_dir() {
            let modified = entry.metadata()?.modified()?;
            candidates.push((modified, tree, snapshot));
        }
    }
    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.0));
    let trees: Vec<String> = candidates.iter().map(|(_, tree, _)| tree.clone()).collect();
    let Some(existing) = repo.first_existing_tree(&trees)? else {
        return Ok(None);
    };
    Ok(candidates
        .into_iter()
        .find(|(_, tree, _)| *tree == existing)
        .map(|(_, tree, snapshot)| (tree, snapshot)))
}

#[derive(Debug, Clone)]
pub struct SandboxManager {
    root: PathBuf,
}

impl SandboxManager {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn create(
        &self,
        agent_id: &str,
        lower: &Path,
        capability: &str,
        config: &ProjectConfig,
    ) -> Result<SandboxLease> {
        let root = self.root.join(agent_id);
        if root.exists() {
            return Err(MawvError::new(
                ErrorCode::AlreadyExists,
                format!("sandbox for agent {agent_id} already exists"),
            ));
        }
        let upper = root.join("upper");
        let work = root.join("work");
        let merged = root.join("workspace");
        for path in [
            &upper,
            &work,
            &merged,
            &root.join("home"),
            &root.join("tmp"),
            &root.join("cache"),
        ] {
            fs::create_dir_all(path)?;
        }
        let cgroup = if cfg!(target_os = "linux") {
            create_cgroup(agent_id, config)?.map(|path| path.display().to_string())
        } else {
            None
        };
        let setup = if cfg!(target_os = "linux") {
            mount_overlay(lower, &upper, &work, &merged)
        } else {
            copy_tree(lower, &merged, true)
        };
        if let Err(error) = setup {
            if let Some(cgroup) = &cgroup {
                let _ = fs::remove_dir(cgroup);
            }
            let _ = fs::remove_dir_all(&root);
            return Err(error);
        }
        Ok(SandboxLease {
            agent_id: agent_id.into(),
            lower_snapshot: lower.into(),
            upper_path: upper,
            work_path: work,
            merged_path: merged,
            capability: capability.into(),
            process_id: None,
            cgroup,
        })
    }

    pub fn ensure_cgroup(&self, agent_id: &str, config: &ProjectConfig) -> Result<Option<PathBuf>> {
        if cfg!(target_os = "linux") {
            let path = sandbox_cgroup_path(agent_id)?;
            if path.exists() {
                return Ok(Some(path));
            } else {
                let root = path.parent().ok_or_else(|| {
                    MawvError::new(ErrorCode::RunnerUnhealthy, "invalid agent cgroup path")
                })?;
                fs::create_dir_all(root)?;
                let _ = fs::write(root.join("cgroup.subtree_control"), "+cpu +memory +pids");
                fs::create_dir_all(&path)?;
            }
            configure_cgroup(&path, config)?;
            Ok(Some(path))
        } else {
            Ok(None)
        }
    }

    pub fn recreate_cgroup(
        &self,
        agent_id: &str,
        config: &ProjectConfig,
    ) -> Result<Option<PathBuf>> {
        if cfg!(target_os = "linux") {
            create_cgroup(agent_id, config)
        } else {
            Ok(None)
        }
    }

    pub fn destroy(&self, lease: &SandboxLease) -> Result<()> {
        if let Some(cgroup) = &lease.cgroup {
            let kill = Path::new(cgroup).join("cgroup.kill");
            if kill.exists() {
                let _ = fs::write(kill, "1");
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
        if cfg!(target_os = "linux") && is_mounted(&lease.merged_path) {
            let output = Command::new("umount").arg(&lease.merged_path).output()?;
            if !output.status.success() {
                return Err(command_error("unmount agent overlay", output));
            }
        }
        let root = self.root.join(&lease.agent_id);
        if root.exists() {
            fs::remove_dir_all(root)?;
        }
        if let Some(cgroup) = &lease.cgroup {
            let _ = fs::remove_dir(cgroup);
        }
        Ok(())
    }

    pub fn bubblewrap_argv(
        &self,
        lease: &SandboxLease,
        config: &ProjectConfig,
        shell: &[String],
    ) -> Result<Vec<String>> {
        if !cfg!(target_os = "linux") {
            return Ok(shell.to_vec());
        }
        if !command_exists("bwrap") {
            return Err(MawvError::new(
                ErrorCode::RunnerUnhealthy,
                "bubblewrap is not installed",
            ));
        }
        let root = self.root.join(&lease.agent_id);
        let mut args = vec![
            "bwrap".into(),
            "--die-with-parent".into(),
            "--new-session".into(),
            "--clearenv".into(),
            "--unshare-user".into(),
            "--uid".into(),
            "1000".into(),
            "--gid".into(),
            "1000".into(),
            "--unshare-pid".into(),
            "--unshare-ipc".into(),
            "--unshare-uts".into(),
            "--proc".into(),
            "/proc".into(),
            "--dev".into(),
            "/dev".into(),
            "--ro-bind".into(),
            "/etc".into(),
            "/etc".into(),
            "--ro-bind".into(),
            "/usr".into(),
            "/usr".into(),
            "--ro-bind".into(),
            "/bin".into(),
            "/bin".into(),
            "--ro-bind".into(),
            "/lib".into(),
            "/lib".into(),
            "--bind".into(),
            lease.merged_path.display().to_string(),
            "/workspace".into(),
            "--bind".into(),
            root.join("home").display().to_string(),
            "/home/agent".into(),
            "--bind".into(),
            root.join("tmp").display().to_string(),
            "/tmp".into(),
            "--bind".into(),
            root.join("cache").display().to_string(),
            "/home/agent/.cache".into(),
            "--setenv".into(),
            "HOME".into(),
            "/home/agent".into(),
            "--setenv".into(),
            "PATH".into(),
            "/usr/local/bin:/usr/bin:/bin".into(),
            "--setenv".into(),
            "TMPDIR".into(),
            "/tmp".into(),
            "--setenv".into(),
            "XDG_CACHE_HOME".into(),
            "/home/agent/.cache".into(),
            "--chdir".into(),
            "/workspace".into(),
        ];
        if Path::new("/lib64").exists() {
            args.extend(["--ro-bind".into(), "/lib64".into(), "/lib64".into()]);
        }
        if config.sandbox.network == NetworkPolicy::None {
            args.push("--unshare-net".into());
        }
        for credential in &config.sandbox.credentials {
            args.extend([
                if credential.read_only {
                    "--ro-bind"
                } else {
                    "--bind"
                }
                .into(),
                credential.source.clone(),
                credential.target.clone(),
            ]);
        }
        args.push("--".into());
        args.extend_from_slice(shell);
        Ok(args)
    }
}

pub fn readonly_role_argv(
    workspace: &Path,
    session_root: &Path,
    control_socket: &Path,
    shell: &[String],
) -> Result<Vec<String>> {
    for directory in ["home", "tmp", "cache"] {
        fs::create_dir_all(session_root.join(directory))?;
    }
    let mut args = vec![
        "bwrap".into(),
        "--die-with-parent".into(),
        "--new-session".into(),
        "--clearenv".into(),
        "--unshare-user".into(),
        "--uid".into(),
        "1000".into(),
        "--gid".into(),
        "1000".into(),
        "--unshare-pid".into(),
        "--unshare-ipc".into(),
        "--unshare-uts".into(),
        "--proc".into(),
        "/proc".into(),
        "--dev".into(),
        "/dev".into(),
        "--ro-bind".into(),
        "/etc".into(),
        "/etc".into(),
        "--ro-bind".into(),
        "/usr".into(),
        "/usr".into(),
        "--ro-bind".into(),
        "/bin".into(),
        "/bin".into(),
        "--ro-bind".into(),
        "/lib".into(),
        "/lib".into(),
        "--ro-bind".into(),
        workspace.display().to_string(),
        "/workspace".into(),
        "--bind".into(),
        session_root.join("home").display().to_string(),
        "/home/agent".into(),
        "--bind".into(),
        session_root.join("tmp").display().to_string(),
        "/tmp".into(),
        "--bind".into(),
        session_root.join("cache").display().to_string(),
        "/home/agent/.cache".into(),
        "--dir".into(),
        "/run".into(),
        "--dir".into(),
        "/run/mawv".into(),
        "--bind".into(),
        control_socket.display().to_string(),
        "/run/mawv/control.sock".into(),
        "--setenv".into(),
        "HOME".into(),
        "/home/agent".into(),
        "--setenv".into(),
        "PATH".into(),
        "/usr/local/bin:/usr/bin:/bin".into(),
        "--setenv".into(),
        "TMPDIR".into(),
        "/tmp".into(),
        "--setenv".into(),
        "XDG_CACHE_HOME".into(),
        "/home/agent/.cache".into(),
        "--chdir".into(),
        "/workspace".into(),
    ];
    if Path::new("/lib64").exists() {
        args.extend(["--ro-bind".into(), "/lib64".into(), "/lib64".into()]);
    }
    args.push("--".into());
    args.extend_from_slice(shell);
    Ok(args)
}

fn create_cgroup(agent_id: &str, config: &ProjectConfig) -> Result<Option<PathBuf>> {
    if !Path::new("/sys/fs/cgroup/cgroup.controllers").is_file() {
        return Ok(None);
    }
    // systemd delegates controllers to the daemon's own cgroup, not to an
    // arbitrary sibling below /sys/fs/cgroup. Resolve the unified cgroup path
    // from /proc so this also works in OrbStack's cgroup namespace.
    let delegated_root = daemon_cgroup_root()?;
    // cgroup v2 does not allow a cgroup to both contain processes and
    // distribute controllers to children. Move mawvd into a leaf first, then
    // enable the delegated controllers for sandbox subgroups.
    let control = delegated_root.join("control");
    fs::create_dir_all(&control)?;
    fs::write(control.join("cgroup.procs"), std::process::id().to_string())?;
    fs::write(
        delegated_root.join("cgroup.subtree_control"),
        "+cpu +memory +pids",
    )?;
    let root = delegated_root.join("mawv");
    fs::create_dir_all(&root).map_err(|error| {
        MawvError::new(
            ErrorCode::RunnerUnhealthy,
            format!("cannot create MAWV cgroup: {error}"),
        )
    })?;
    fs::write(root.join("cgroup.subtree_control"), "+cpu +memory +pids")?;
    let path = root.join(agent_id);
    fs::create_dir_all(&path)?;
    let configured = configure_cgroup(&path, config);
    if let Err(error) = configured {
        let _ = fs::remove_dir(&path);
        return Err(error);
    }
    Ok(Some(path))
}

fn configure_cgroup(path: &Path, config: &ProjectConfig) -> Result<()> {
    fs::write(
        path.join("memory.max"),
        (config.sandbox.memory_mb * 1024 * 1024).to_string(),
    )?;
    let quota = u64::from(config.sandbox.cpu_percent.max(1)) * 1_000;
    fs::write(path.join("cpu.max"), format!("{quota} 100000"))?;
    Ok(())
}

fn daemon_cgroup_root() -> Result<PathBuf> {
    let cgroup_membership = fs::read_to_string("/proc/self/cgroup")?;
    let current = cgroup_membership
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .ok_or_else(|| {
            MawvError::new(ErrorCode::RunnerUnhealthy, "cannot resolve daemon cgroup")
        })?;
    let current_root = Path::new("/sys/fs/cgroup").join(current.trim_start_matches('/'));
    if current_root.file_name().and_then(|name| name.to_str()) == Some("control") {
        Ok(current_root
            .parent()
            .ok_or_else(|| MawvError::new(ErrorCode::RunnerUnhealthy, "invalid daemon cgroup"))?
            .to_path_buf())
    } else {
        Ok(current_root)
    }
}

pub fn sandbox_cgroup_path(agent_id: &str) -> Result<PathBuf> {
    let systemd_root = Path::new("/sys/fs/cgroup/system.slice/mawvd.service/mawv");
    if systemd_root.is_dir() {
        return Ok(systemd_root.join(agent_id));
    }
    Ok(daemon_cgroup_root()?.join("mawv").join(agent_id))
}

pub fn export_read_only_observer(
    mission: &str,
    agent: &str,
    workspace: &Path,
) -> Result<Option<PathBuf>> {
    if !cfg!(target_os = "linux") {
        return Ok(None);
    }
    let home = fs::read_dir("/home")?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .find(|path| path.is_dir())
        .ok_or_else(|| {
            MawvError::new(
                ErrorCode::ObserverUnavailable,
                "no OrbStack user home is available",
            )
        })?;
    let observer = home.join("mawv-observers").join(mission).join(agent);
    fs::create_dir_all(&observer)?;
    if is_mounted(&observer) {
        let status = Command::new("umount").arg(&observer).status()?;
        if !status.success() {
            return Err(MawvError::new(
                ErrorCode::ObserverUnavailable,
                "cannot replace observer mount",
            ));
        }
    }
    let bind = Command::new("mount")
        .args(["--bind"])
        .arg(workspace)
        .arg(&observer)
        .output()?;
    if !bind.status.success() {
        return Err(command_error("create observer bind", bind));
    }
    let readonly = Command::new("mount")
        .args(["-o", "remount,bind,ro,nosuid,nodev,noexec"])
        .arg(&observer)
        .output()?;
    if !readonly.status.success() {
        let _ = Command::new("umount").arg(&observer).status();
        return Err(command_error("make observer read-only", readonly));
    }
    Ok(Some(observer))
}

pub fn remove_observer_export(mission: &str, agent: &str) -> Result<()> {
    if !cfg!(target_os = "linux") {
        return Ok(());
    }
    for entry in fs::read_dir("/home")? {
        let observer = entry?
            .path()
            .join("mawv-observers")
            .join(mission)
            .join(agent);
        if is_mounted(&observer) {
            let status = Command::new("umount").arg(&observer).status()?;
            if !status.success() {
                return Err(MawvError::new(
                    ErrorCode::ObserverUnavailable,
                    "cannot unmount observer",
                ));
            }
        }
    }
    Ok(())
}

fn mount_overlay(lower: &Path, upper: &Path, work: &Path, merged: &Path) -> Result<()> {
    let options = format!(
        "lowerdir={},upperdir={},workdir={}",
        lower.display(),
        upper.display(),
        work.display()
    );
    let output = Command::new("mount")
        .args(["-t", "overlay", "overlay", "-o", &options])
        .arg(merged)
        .output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(command_error("mount agent overlay", output))
    }
}

fn copy_tree(source: &Path, destination: &Path, writable: bool) -> Result<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let source_path = entry.path();
        let destination_path = destination.join(entry.file_name());
        let metadata = fs::symlink_metadata(&source_path)?;
        if metadata.file_type().is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(&source_path)?, &destination_path)?;
        } else if metadata.is_dir() {
            fs::create_dir_all(&destination_path)?;
            copy_tree(&source_path, &destination_path, writable)?;
        } else if metadata.is_file() {
            fs::copy(&source_path, &destination_path)?;
        }
        if writable && !metadata.file_type().is_symlink() {
            let mut permissions = metadata.permissions();
            permissions.set_mode(permissions.mode() | 0o200);
            fs::set_permissions(&destination_path, permissions)?;
        }
    }
    Ok(())
}

pub fn copy_snapshot_to_runtime(source: &Path, destination: &Path) -> Result<()> {
    fs::create_dir_all(destination)?;
    let reflinked = if cfg!(target_os = "linux") && is_btrfs(source) {
        Command::new("cp")
            .args(["-a", "--reflink=always"])
            .arg(source.join("."))
            .arg(destination)
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    } else {
        false
    };
    if !reflinked {
        copy_tree(source, destination, true)?;
    }
    make_writable(destination)?;
    Ok(())
}

fn make_read_only(root: &Path) -> Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.is_dir() {
            make_read_only(&path)?;
        }
        if !metadata.file_type().is_symlink() {
            let mut permissions = metadata.permissions();
            permissions.set_mode((permissions.mode() & 0o111) | 0o444);
            fs::set_permissions(path, permissions)?;
        }
    }
    let metadata = fs::metadata(root)?;
    let mut permissions = metadata.permissions();
    permissions.set_mode(0o555);
    fs::set_permissions(root, permissions)?;
    Ok(())
}

fn repair_snapshot_permissions(path: &Path, backend: SnapshotBackend) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if fs::metadata(path)?.permissions().mode() & 0o555 == 0o555 {
        return Ok(());
    }
    if backend == SnapshotBackend::Btrfs {
        let output = Command::new("btrfs")
            .args(["property", "set", "-ts"])
            .arg(path)
            .args(["ro", "false"])
            .output()?;
        if !output.status.success() {
            return Err(command_error("repair Btrfs snapshot permissions", output));
        }
    }
    make_read_only(path)?;
    if backend == SnapshotBackend::Btrfs {
        let output = Command::new("btrfs")
            .args(["property", "set", "-ts"])
            .arg(path)
            .args(["ro", "true"])
            .output()?;
        if !output.status.success() {
            return Err(command_error("restore Btrfs snapshot read-only", output));
        }
    }
    Ok(())
}

fn cleanup_snapshot(path: &Path, backend: SnapshotBackend) -> Result<()> {
    if backend == SnapshotBackend::Btrfs {
        let _ = Command::new("btrfs")
            .args(["property", "set", "-ts"])
            .arg(path)
            .args(["ro", "false"])
            .output();
        let output = Command::new("btrfs")
            .args(["subvolume", "delete"])
            .arg(path)
            .output()?;
        if !output.status.success() {
            return Err(command_error("delete temporary Btrfs subvolume", output));
        }
    } else {
        make_writable(path)?;
        fs::remove_dir_all(path)?;
    }
    Ok(())
}

fn make_writable(root: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(root)?;
    if !metadata.file_type().is_symlink() {
        let mut permissions = metadata.permissions();
        let writable_bits = if metadata.is_dir() { 0o700 } else { 0o200 };
        permissions.set_mode(permissions.mode() | writable_bits);
        fs::set_permissions(root, permissions)?;
    }
    if metadata.is_dir() {
        for entry in fs::read_dir(root)? {
            make_writable(&entry?.path())?;
        }
    }
    Ok(())
}

fn command_exists(name: &str) -> bool {
    Command::new(name)
        .arg("--version")
        .output()
        .map(|output| output.status.success() || !output.stderr.is_empty())
        .unwrap_or(false)
}

fn is_btrfs(path: &Path) -> bool {
    let output = Command::new("stat")
        .args(["-f", "-c", "%T"])
        .arg(path)
        .output();
    output
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim() == "btrfs")
        .unwrap_or(false)
}

fn is_mounted(path: &Path) -> bool {
    fs::read_to_string("/proc/self/mountinfo")
        .map(|text| {
            text.lines()
                .any(|line| line.split_whitespace().nth(4) == Some(path.to_string_lossy().as_ref()))
        })
        .unwrap_or(false)
}

fn command_error(context: &str, output: std::process::Output) -> MawvError {
    MawvError::new(ErrorCode::RunnerUnhealthy, format!("failed to {context}")).with_details(serde_json::json!({"exit_code": output.status.code(), "stdout": String::from_utf8_lossy(&output.stdout), "stderr": String::from_utf8_lossy(&output.stderr)}))
}
