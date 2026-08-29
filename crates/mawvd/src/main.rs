use clap::{Parser, Subcommand};
use mawv_core::{
    MawvService,
    git::GitRepo,
    rpc::{Request, Response},
    sandbox::{SnapshotManager, readonly_role_argv},
    service::AgentAccess,
};
use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::PathBuf,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

#[derive(Parser)]
#[command(name = "mawvd", version, about = "Linux runner daemon for MAWV")]
struct Cli {
    #[command(subcommand)]
    command: DaemonCommand,
}

#[derive(Subcommand)]
enum DaemonCommand {
    Rpc {
        #[arg(long, default_value = "/var/lib/mawv")]
        state_dir: PathBuf,
    },
    Serve {
        #[arg(long, default_value = "/var/lib/mawv")]
        state_dir: PathBuf,
        #[arg(long, default_value = "/run/mawv/mawvd.sock")]
        socket: PathBuf,
    },
    Call {
        #[arg(long, default_value = "/run/mawv/mawvd.sock")]
        socket: PathBuf,
    },
    AgentShell {
        #[arg(long, default_value = "/var/lib/mawv")]
        state_dir: PathBuf,
        #[arg(long)]
        mission: String,
        #[arg(long)]
        agent: String,
    },
    AgentCheckpoint {
        #[arg(
            long,
            env = "MAWV_CHECKPOINT_SOCKET",
            default_value = "/run/mawv/checkpoint.sock"
        )]
        socket: PathBuf,
        #[arg(long)]
        message: Option<String>,
    },
    AgentExecTunnel {
        #[arg(long, default_value = "/var/lib/mawv")]
        state_dir: PathBuf,
        #[arg(long)]
        mission: String,
        #[arg(long)]
        agent: String,
    },
    AgentExecServe {
        #[arg(long, default_value = "/var/lib/mawv")]
        state_dir: PathBuf,
        #[arg(long)]
        mission: String,
        #[arg(long)]
        agent: String,
        #[arg(long)]
        port: u16,
    },
    RoleExecServe {
        #[arg(long, default_value = "/var/lib/mawv")]
        state_dir: PathBuf,
        #[arg(long)]
        mission: String,
        #[arg(long)]
        role: String,
        #[arg(long)]
        port: u16,
    },
    RoleCall {
        #[arg(long, default_value = "/run/mawv/control.sock")]
        socket: PathBuf,
        #[arg(long)]
        command: String,
        #[arg(long, default_value = "{}")]
        params_json: String,
    },
}

fn main() {
    if let Err(error) = run() {
        eprintln!("mawvd: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    match Cli::parse().command {
        DaemonCommand::Rpc { state_dir } => rpc(state_dir),
        DaemonCommand::Serve { state_dir, socket } => serve(state_dir, socket),
        DaemonCommand::Call { socket } => call(socket),
        DaemonCommand::AgentShell {
            state_dir,
            mission,
            agent,
        } => agent_shell(state_dir, mission, agent),
        DaemonCommand::AgentCheckpoint { socket, message } => {
            agent_checkpoint_client(socket, message)
        }
        DaemonCommand::AgentExecTunnel {
            state_dir,
            mission,
            agent,
        } => agent_exec_tunnel(state_dir, mission, agent),
        DaemonCommand::AgentExecServe {
            state_dir,
            mission,
            agent,
            port,
        } => agent_exec_serve(state_dir, mission, agent, port),
        DaemonCommand::RoleExecServe {
            state_dir,
            mission,
            role,
            port,
        } => role_exec_serve(state_dir, mission, role, port),
        DaemonCommand::RoleCall {
            socket,
            command,
            params_json,
        } => role_call(socket, command, params_json),
    }
}

fn role_call(
    socket: PathBuf,
    command: String,
    params_json: String,
) -> Result<(), Box<dyn std::error::Error>> {
    let params: serde_json::Value = serde_json::from_str(&params_json)?;
    let mut stream = UnixStream::connect(socket)?;
    serde_json::to_writer(&mut stream, &Request::new(command, params))?;
    stream.write_all(b"\n")?;
    stream.shutdown(std::net::Shutdown::Write)?;
    io::copy(&mut stream, &mut io::stdout().lock())?;
    Ok(())
}

/// Watch the stdio tunnel that owns an executor session. `orb` closes the
/// remote stdin when the host controller exits, including abrupt disconnects.
/// Without this watcher the bwrap/exec-server child can be reparented to PID 1
/// and keep an obsolete workspace mounted indefinitely.
fn watch_controller_disconnect() -> Arc<AtomicBool> {
    let disconnected = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&disconnected);
    thread::spawn(move || {
        let mut byte = [0_u8; 1];
        let mut stdin = io::stdin().lock();
        loop {
            match stdin.read(&mut byte) {
                Ok(0) | Err(_) => {
                    flag.store(true, Ordering::Relaxed);
                    break;
                }
                Ok(_) => {}
            }
        }
    });
    disconnected
}

fn role_exec_serve(
    state_dir: PathBuf,
    mission_name: String,
    role: String,
    port: u16,
) -> Result<(), Box<dyn std::error::Error>> {
    if !matches!(role.as_str(), "coordinator" | "ops") {
        return Err("role must be coordinator or ops".into());
    }
    let mut line = String::new();
    BufReader::new(io::stdin()).read_line(&mut line)?;
    let handshake: serde_json::Value = serde_json::from_str(&line)?;
    let credential = handshake
        .get("credential")
        .and_then(|value| value.as_str())
        .map(str::to_owned);
    let session_id = handshake
        .get("session_id")
        .and_then(|value| value.as_str())
        .ok_or("role handshake has no session_id")?
        .to_owned();
    let runtime = handshake
        .get("runtime")
        .and_then(|value| value.as_str())
        .unwrap_or("codex")
        .to_owned();
    let generation = handshake
        .get("generation")
        .and_then(|value| value.as_u64())
        .unwrap_or(1);
    let controller_disconnected = watch_controller_disconnect();
    let service = MawvService::open(&state_dir)?;
    let mission = service.store.mission(&mission_name)?;
    let (_, _, _, auth_mode) = service.store.mission_control(&mission.id)?;
    if auth_mode == "required" {
        let token = credential.as_deref().ok_or("role credential is required")?;
        if !service
            .store
            .check_role_credential(&mission.id, &role, token)?
        {
            return Err("invalid role credential".into());
        }
    }
    let session_root = state_dir.join("runtime/role-sessions").join(&session_id);
    fs::create_dir_all(&session_root)?;
    let workspace = if role == "ops" {
        let active = state_dir.join("runtime").join(&mission.id).join("active");
        if active.is_dir() {
            active
        } else {
            let empty = session_root.join("empty-workspace");
            fs::create_dir_all(&empty)?;
            empty
        }
    } else {
        let project = service.store.project(&mission.project_id)?;
        let repo = GitRepo::new(&project.bare_repo);
        let tree = if let Some(view_id) = mission.green_view.as_deref() {
            service
                .store
                .view(view_id)?
                .result_tree
                .ok_or("green view has no result tree")?
        } else {
            repo.tree_of(&mission.baseline)?
        };
        SnapshotManager::detect(service.store.snapshots_dir()).ensure(&repo, &tree)?
    };
    let socket = session_root.join("control.sock");
    if socket.exists() {
        fs::remove_file(&socket)?;
    }
    let listener = UnixListener::bind(&socket)?;
    let mut permissions = fs::metadata(&socket)?.permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o666);
    fs::set_permissions(&socket, permissions)?;
    listener.set_nonblocking(true)?;
    let proxy_stop = Arc::new(AtomicBool::new(false));
    let restart_requested = Arc::new(AtomicBool::new(false));
    let proxy_flag = Arc::clone(&proxy_stop);
    let proxy_service = service.clone();
    let proxy_mission = mission.name.clone();
    let proxy_role = role.clone();
    let proxy_credential = credential.clone();
    let proxy_restart = Arc::clone(&restart_requested);
    let proxy = thread::spawn(move || {
        role_proxy(
            listener,
            proxy_service,
            proxy_mission,
            proxy_role,
            proxy_credential,
            proxy_flag,
            proxy_restart,
        )
    });
    service
        .store
        .upsert_session(&mawv_core::model::SessionRecord {
            id: session_id.clone(),
            mission_id: mission.id.clone(),
            agent_id: None,
            role: role.clone(),
            runtime: runtime.clone(),
            generation,
            status: "connected".into(),
            connected_at: Some(mawv_core::state::now()),
            disconnected_at: None,
            updated_at: mawv_core::state::now(),
        })?;
    let heartbeat_stop = Arc::new(AtomicBool::new(false));
    let heartbeat_flag = Arc::clone(&heartbeat_stop);
    let heartbeat_store = service.store.clone();
    let heartbeat_session = session_id.clone();
    let heartbeat = thread::spawn(move || {
        while !heartbeat_flag.load(Ordering::Relaxed) {
            thread::sleep(std::time::Duration::from_secs(2));
            let _ = heartbeat_store.touch_session(&heartbeat_session);
        }
    });
    let argv = readonly_role_argv(
        &workspace,
        &session_root,
        &socket,
        &[
            "/usr/local/bin/codex".into(),
            "exec-server".into(),
            "--listen".into(),
            format!("ws://0.0.0.0:{port}"),
        ],
    )?;
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(session_root.join("exec.log"))?;
    let stderr = log.try_clone()?;
    let (program, args) = argv.split_first().ok_or("empty role executor command")?;
    let mut child = Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(log))
        .stderr(std::process::Stdio::from(stderr))
        .spawn()?;
    let (status, remount) = loop {
        if restart_requested.load(Ordering::Relaxed) {
            let _ = child.kill();
            break (child.wait()?, true);
        }
        if controller_disconnected.load(Ordering::Relaxed) {
            let _ = child.kill();
            break (child.wait()?, false);
        }
        if let Some(status) = child.try_wait()? {
            break (status, false);
        }
        thread::sleep(std::time::Duration::from_millis(50));
    };
    proxy_stop.store(true, Ordering::Relaxed);
    heartbeat_stop.store(true, Ordering::Relaxed);
    let _ = proxy.join();
    let _ = heartbeat.join();
    let _ = service.store.disconnect_session(&session_id);
    if remount || status.success() {
        Ok(())
    } else {
        Err(format!("role exec-server exited with {status}").into())
    }
}

fn role_proxy(
    listener: UnixListener,
    service: MawvService,
    mission: String,
    role: String,
    credential: Option<String>,
    stop: Arc<AtomicBool>,
    restart_requested: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let mut line = String::new();
                let (response, should_restart) = match stream
                    .try_clone()
                    .and_then(|reader| BufReader::new(reader).read_line(&mut line))
                {
                    Ok(_) => match serde_json::from_str::<Request>(&line) {
                        Ok(mut request) if role_command_allowed(&role, &request.command) => {
                            if !request.params.is_object() {
                                request.params = serde_json::json!({});
                            }
                            let params = request.params.as_object_mut().expect("object assigned");
                            params.insert("mission".into(), mission.clone().into());
                            if let Some(token) = credential.as_deref() {
                                params.insert("_role_credential".into(), token.into());
                            }
                            let command = request.command.clone();
                            let response = service.handle(request);
                            let remount = role == "ops" && command == "ops.activate" && response.ok;
                            (response, remount)
                        }
                        Ok(request) => (
                            Response::failure(
                                request.request_id,
                                mawv_core::MawvError::new(
                                    mawv_core::ErrorCode::PermissionDenied,
                                    "command is not allowed for this role",
                                ),
                            ),
                            false,
                        ),
                        Err(error) => (
                            Response::failure(
                                "role-proxy".into(),
                                mawv_core::MawvError::new(
                                    mawv_core::ErrorCode::InvalidRequest,
                                    error.to_string(),
                                ),
                            ),
                            false,
                        ),
                    },
                    Err(error) => (
                        Response::failure(
                            "role-proxy".into(),
                            mawv_core::MawvError::internal(error),
                        ),
                        false,
                    ),
                };
                let _ = serde_json::to_writer(&mut stream, &response);
                let _ = stream.write_all(b"\n");
                if should_restart {
                    restart_requested.store(true, Ordering::Relaxed);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(std::time::Duration::from_millis(50))
            }
            Err(_) => break,
        }
    }
}

fn role_command_allowed(role: &str, command: &str) -> bool {
    match role {
        "coordinator" => matches!(
            command,
            "mission.status"
                | "view.propose"
                | "view.show"
                | "view.submit"
                | "finalize"
                | "artifact.list"
                | "artifact.show"
                | "audit.snapshot"
                | "audit.events"
                | "audit.verify"
        ),
        "ops" => {
            command == "mission.status"
                || command.starts_with("ops.")
                || matches!(
                    command,
                    "artifact.list"
                        | "artifact.show"
                        | "audit.snapshot"
                        | "audit.events"
                        | "audit.verify"
                )
        }
        _ => false,
    }
}

fn agent_exec_serve(
    state_dir: PathBuf,
    mission: String,
    agent: String,
    port: u16,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut credential_line = String::new();
    BufReader::new(io::stdin()).read_line(&mut credential_line)?;
    let handshake = serde_json::from_str::<serde_json::Value>(&credential_line)?;
    let capability = handshake
        .get("capability")
        .and_then(|value| value.as_str())
        .ok_or("executor handshake has no capability")?
        .to_owned();
    let session_id = handshake
        .get("session_id")
        .and_then(|value| value.as_str())
        .unwrap_or("legacy-executor")
        .to_owned();
    let runtime = handshake
        .get("runtime")
        .and_then(|value| value.as_str())
        .unwrap_or("codex")
        .to_owned();
    let generation = handshake
        .get("generation")
        .and_then(|value| value.as_u64())
        .unwrap_or(1);
    let controller_disconnected = watch_controller_disconnect();
    let service = MawvService::open(&state_dir)?;
    let value = service.dispatch(
        "agent.attach",
        serde_json::to_value(AgentAccess {
            mission,
            agent,
            capability: Some(capability),
        })?,
    )?;
    let mut response: mawv_core::service::AgentAttachResponse = serde_json::from_value(value)?;
    service
        .store
        .upsert_session(&mawv_core::model::SessionRecord {
            id: session_id.clone(),
            mission_id: response.agent.mission_id.clone(),
            agent_id: Some(response.agent.id.clone()),
            role: "agent".into(),
            runtime: runtime.clone(),
            generation,
            status: "connected".into(),
            connected_at: Some(mawv_core::state::now()),
            disconnected_at: None,
            updated_at: mawv_core::state::now(),
        })?;
    let heartbeat_stop = Arc::new(AtomicBool::new(false));
    let heartbeat_flag = Arc::clone(&heartbeat_stop);
    let heartbeat_store = service.store.clone();
    let heartbeat_session = session_id.clone();
    let heartbeat = thread::spawn(move || {
        while !heartbeat_flag.load(Ordering::Relaxed) {
            thread::sleep(std::time::Duration::from_secs(2));
            let _ = heartbeat_store.touch_session(&heartbeat_session);
        }
    });
    let separator = response
        .argv
        .iter()
        .position(|arg| arg == "--")
        .ok_or("sandbox command has no separator")?;
    response.argv.truncate(separator + 1);
    response.argv.extend([
        "/usr/local/bin/codex".into(),
        "exec-server".into(),
        "--listen".into(),
        format!("ws://0.0.0.0:{port}"),
    ]);
    let session_log = state_dir
        .join("runtime")
        .join(format!("exec-{}-{port}.log", response.agent.id));
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(session_log)?;
    let stderr = log.try_clone()?;
    let (program, args) = response.argv.split_first().ok_or("empty sandbox command")?;
    let mut child = Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(log))
        .stderr(std::process::Stdio::from(stderr))
        .spawn()?;
    if let Some(cgroup) = &response.lease.cgroup {
        fs::write(
            PathBuf::from(cgroup).join("cgroup.procs"),
            child.id().to_string(),
        )?;
    }
    let status = loop {
        if controller_disconnected.load(Ordering::Relaxed) {
            let _ = child.kill();
            break child.wait()?;
        }
        if let Some(status) = child.try_wait()? {
            break status;
        }
        thread::sleep(std::time::Duration::from_millis(50));
    };
    heartbeat_stop.store(true, Ordering::Relaxed);
    let _ = heartbeat.join();
    service
        .store
        .upsert_session(&mawv_core::model::SessionRecord {
            id: session_id,
            mission_id: response.agent.mission_id.clone(),
            agent_id: Some(response.agent.id.clone()),
            role: "agent".into(),
            runtime,
            generation,
            status: "disconnected".into(),
            connected_at: None,
            disconnected_at: Some(mawv_core::state::now()),
            updated_at: mawv_core::state::now(),
        })?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("codex exec-server exited with {status}").into())
    }
}

fn agent_exec_tunnel(
    state_dir: PathBuf,
    mission: String,
    agent: String,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut input = BufReader::new(io::stdin());
    let mut credential_line = String::new();
    input.read_line(&mut credential_line)?;
    let capability = serde_json::from_str::<serde_json::Value>(&credential_line)?
        .get("capability")
        .and_then(|value| value.as_str())
        .ok_or("tunnel handshake has no capability")?
        .to_owned();
    let service = MawvService::open(&state_dir)?;
    let value = service.dispatch(
        "agent.attach",
        serde_json::to_value(AgentAccess {
            mission,
            agent,
            capability: Some(capability),
        })?,
    )?;
    let mut response: mawv_core::service::AgentAttachResponse = serde_json::from_value(value)?;
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    let separator = response
        .argv
        .iter()
        .position(|arg| arg == "--")
        .ok_or("sandbox command has no separator")?;
    response.argv.truncate(separator + 1);
    response.argv.extend([
        "/usr/local/bin/codex".into(),
        "exec-server".into(),
        "--listen".into(),
        format!("ws://127.0.0.1:{port}"),
    ]);
    let session_log = state_dir
        .join("runtime")
        .join(format!("exec-{}-{port}.log", response.agent.id));
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(session_log)?;
    let stderr = log.try_clone()?;
    let (program, args) = response.argv.split_first().ok_or("empty sandbox command")?;
    let mut child = Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(log))
        .stderr(std::process::Stdio::from(stderr))
        .spawn()?;
    if let Some(cgroup) = &response.lease.cgroup {
        fs::write(
            PathBuf::from(cgroup).join("cgroup.procs"),
            child.id().to_string(),
        )?;
    }
    let mut stream = None;
    for _ in 0..100 {
        match std::net::TcpStream::connect(("127.0.0.1", port)) {
            Ok(value) => {
                stream = Some(value);
                break;
            }
            Err(_) if child.try_wait()?.is_none() => {
                thread::sleep(std::time::Duration::from_millis(25))
            }
            Err(_) => return Err("codex exec-server exited during startup".into()),
        }
    }
    let stream = stream.ok_or("codex exec-server did not become ready")?;
    let mut write_stream = stream.try_clone()?;
    let input_thread = thread::spawn(move || io::copy(&mut input, &mut write_stream));
    let mut read_stream = stream;
    io::copy(&mut read_stream, &mut io::stdout().lock())?;
    let _ = input_thread.join();
    let _ = child.kill();
    let _ = child.wait();
    Ok(())
}

fn rpc(state_dir: PathBuf) -> Result<(), Box<dyn std::error::Error>> {
    let service = MawvService::open(&state_dir)?;
    rpc_stream(
        &service,
        io::stdin().lock(),
        io::BufWriter::new(io::stdout().lock()),
    )
}

fn rpc_stream<R: BufRead, W: Write>(
    service: &MawvService,
    input: R,
    mut output: W,
) -> Result<(), Box<dyn std::error::Error>> {
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Request>(&line) {
            Ok(request) => service.handle(request),
            Err(error) => Response::failure(
                "unknown".into(),
                mawv_core::MawvError::new(mawv_core::ErrorCode::InvalidRequest, error.to_string()),
            ),
        };
        serde_json::to_writer(&mut output, &response)?;
        output.write_all(b"\n")?;
        output.flush()?;
    }
    Ok(())
}

fn serve(state_dir: PathBuf, socket: PathBuf) -> Result<(), Box<dyn std::error::Error>> {
    let service = MawvService::open(state_dir)?;
    match service.recover() {
        Ok(missions) => {
            for mission in missions {
                eprintln!("mawvd: recovered runtime for mission {mission}");
            }
        }
        Err(error) => eprintln!("mawvd: recovery deferred: {error}"),
    }
    if let Some(parent) = socket.parent() {
        fs::create_dir_all(parent)?;
    }
    if socket.exists() {
        fs::remove_file(&socket)?;
    }
    let listener = UnixListener::bind(&socket)?;
    for stream in listener.incoming() {
        let stream = stream?;
        let service = service.clone();
        thread::spawn(move || {
            let reader = match stream.try_clone() {
                Ok(stream) => BufReader::new(stream),
                Err(error) => {
                    eprintln!("mawvd: clone client socket: {error}");
                    return;
                }
            };
            if let Err(error) = rpc_stream(&service, reader, stream) {
                eprintln!("mawvd: client error: {error}");
            }
        });
    }
    Ok(())
}

fn call(socket: PathBuf) -> Result<(), Box<dyn std::error::Error>> {
    let mut stream = UnixStream::connect(socket)?;
    io::copy(&mut io::stdin().lock(), &mut stream)?;
    stream.shutdown(std::net::Shutdown::Write)?;
    io::copy(&mut stream, &mut io::stdout().lock())?;
    Ok(())
}

fn agent_shell(
    state_dir: PathBuf,
    mission: String,
    agent: String,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut credential_line = String::new();
    BufReader::new(io::stdin()).read_line(&mut credential_line)?;
    let capability = serde_json::from_str::<serde_json::Value>(&credential_line)?
        .get("capability")
        .and_then(|value| value.as_str())
        .ok_or("agent shell handshake has no capability")?
        .to_owned();
    agent_shell_with_capability(state_dir, mission, agent, capability)
}

fn agent_shell_with_capability(
    state_dir: PathBuf,
    mission: String,
    agent: String,
    capability: String,
) -> Result<(), Box<dyn std::error::Error>> {
    let service = MawvService::open(&state_dir)?;
    let value = service.dispatch(
        "agent.attach",
        serde_json::to_value(AgentAccess {
            mission: mission.clone(),
            agent: agent.clone(),
            capability: Some(capability.clone()),
        })?,
    )?;
    let mut response: mawv_core::service::AgentAttachResponse = serde_json::from_value(value)?;
    let proxy_socket = response
        .lease
        .merged_path
        .parent()
        .ok_or("sandbox workspace has no parent")?
        .join("checkpoint.sock");
    if proxy_socket.exists() {
        fs::remove_file(&proxy_socket)?;
    }
    let listener = UnixListener::bind(&proxy_socket)?;
    let mut permissions = fs::metadata(&proxy_socket)?.permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o666);
    fs::set_permissions(&proxy_socket, permissions)?;
    let proxy_service = service.clone();
    let proxy_mission = mission.clone();
    let proxy_agent = agent.clone();
    let proxy_capability = capability.clone();
    thread::spawn(move || {
        for connection in listener.incoming() {
            let Ok(mut connection) = connection else {
                break;
            };
            let mut line = String::new();
            let response = match connection.try_clone() {
                Ok(reader) => {
                    let mut reader = BufReader::new(reader);
                    match reader.read_line(&mut line) {
                        Ok(_) => {
                            let message = serde_json::from_str::<serde_json::Value>(&line)
                                .ok()
                                .and_then(|value| {
                                    value
                                        .get("message")
                                        .and_then(|value| value.as_str())
                                        .map(str::to_owned)
                                });
                            proxy_service.handle(mawv_core::rpc::Request::new(
                                "agent.checkpoint",
                                mawv_core::service::AgentCheckpoint {
                                    mission: proxy_mission.clone(),
                                    agent: proxy_agent.clone(),
                                    capability: Some(proxy_capability.clone()),
                                    message,
                                },
                            ))
                        }
                        Err(error) => Response::failure(
                            "checkpoint".into(),
                            mawv_core::MawvError::internal(error),
                        ),
                    }
                }
                Err(error) => {
                    Response::failure("checkpoint".into(), mawv_core::MawvError::internal(error))
                }
            };
            let _ = serde_json::to_writer(&mut connection, &response);
            let _ = connection.write_all(b"\n");
        }
    });
    let separator = response
        .argv
        .iter()
        .position(|arg| arg == "--")
        .ok_or("sandbox command has no separator")?;
    response.argv.splice(
        separator..separator,
        [
            "--dir".into(),
            "/run".into(),
            "--dir".into(),
            "/run/mawv".into(),
            "--bind".into(),
            proxy_socket.display().to_string(),
            "/run/mawv/checkpoint.sock".into(),
            "--setenv".into(),
            "MAWV_CHECKPOINT_SOCKET".into(),
            "/run/mawv/checkpoint.sock".into(),
        ],
    );
    let (program, args) = response.argv.split_first().ok_or("empty sandbox command")?;
    let mut child = Command::new(program).args(args).spawn()?;
    if let Some(cgroup) = &response.lease.cgroup {
        fs::write(
            PathBuf::from(cgroup).join("cgroup.procs"),
            child.id().to_string(),
        )?;
    }
    let status = child.wait()?;
    let _ = fs::remove_file(proxy_socket);
    let sandboxes = response
        .lease
        .merged_path
        .parent()
        .and_then(|path| path.parent())
        .ok_or("sandbox workspace has no state parent")?;
    let refreshing = sandboxes.join(format!(".refreshing-{}", response.agent.id));
    let resume = sandboxes.join(format!(".resume-{}", response.agent.id));
    for _ in 0..300 {
        if !refreshing.exists() {
            break;
        }
        thread::sleep(std::time::Duration::from_millis(100));
    }
    if resume.exists() {
        fs::remove_file(resume)?;
        return agent_shell_with_capability(state_dir, mission, agent, capability);
    }
    std::process::exit(status.code().unwrap_or(1));
}

fn agent_checkpoint_client(
    socket: PathBuf,
    message: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut stream = UnixStream::connect(socket)?;
    serde_json::to_writer(&mut stream, &serde_json::json!({"message": message}))?;
    stream.write_all(b"\n")?;
    stream.shutdown(std::net::Shutdown::Write)?;
    let mut response = String::new();
    BufReader::new(stream).read_line(&mut response)?;
    print!("{response}");
    let parsed: Response = serde_json::from_str(&response)?;
    if parsed.ok {
        Ok(())
    } else {
        Err("checkpoint failed".into())
    }
}
