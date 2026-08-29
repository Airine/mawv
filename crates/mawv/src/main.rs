mod console;

use base64::Engine;
use clap::{Args, Parser, Subcommand, ValueEnum};
use mawv_core::{
    MawvService,
    git::GitRepo,
    rpc::{Request, Response},
    service::{
        AgentAccess, AgentCheckpoint, AgentCreate, MissionSelector, MissionStart, OpsActivate,
        OpsLogs, ProjectInit, ViewActivate, ViewPropose, ViewShow,
    },
};
use serde::{Deserialize, Serialize};
use std::{
    env,
    io::{self, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

#[derive(Parser)]
#[command(
    name = "mawv",
    version,
    about = "Multi-Agent Workspace View control plane"
)]
struct Cli {
    #[arg(long, global = true, value_enum, env = "MAWV_TRANSPORT", default_value_t = default_transport())]
    transport: Transport,
    #[arg(
        long,
        global = true,
        env = "MAWV_STATE_DIR",
        default_value = ".mawv-state"
    )]
    state_dir: PathBuf,
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: TopCommand,
}

#[derive(Clone, Copy, ValueEnum)]
enum Transport {
    Local,
    Orb,
}
fn default_transport() -> Transport {
    if cfg!(target_os = "macos") {
        Transport::Orb
    } else {
        Transport::Local
    }
}

#[derive(Subcommand)]
enum TopCommand {
    Runner {
        #[command(subcommand)]
        command: RunnerCommand,
    },
    Project {
        #[command(subcommand)]
        command: ProjectCommand,
    },
    Mission {
        #[command(subcommand)]
        command: MissionCommand,
    },
    Agent {
        #[command(subcommand)]
        command: AgentCommand,
    },
    View {
        #[command(subcommand)]
        command: ViewCommand,
    },
    Audit {
        #[command(subcommand)]
        command: AuditCommand,
    },
    Ops {
        #[command(subcommand)]
        command: OpsCommand,
    },
    Artifact {
        #[command(subcommand)]
        command: ArtifactCommand,
    },
    Console {
        #[command(subcommand)]
        command: ConsoleCommand,
    },
    Finalize(MissionArg),
    Herdr {
        #[command(subcommand)]
        command: HerdrCommand,
    },
    #[command(hide = true)]
    Role {
        #[command(subcommand)]
        command: RoleCommand,
    },
}

#[derive(Subcommand)]
enum RunnerCommand {
    Bootstrap {
        #[arg(long)]
        daemon_binary: PathBuf,
        #[arg(long, default_value = "4")]
        cpus: String,
        #[arg(long, default_value = "8G")]
        memory: String,
        #[arg(long, default_value = "64G")]
        disk: String,
        #[arg(long, default_value = "32G")]
        btrfs_size: String,
    },
    Doctor,
}

#[derive(Subcommand)]
enum ProjectCommand {
    Init {
        #[arg(long)]
        name: String,
        #[arg(long, default_value = ".")]
        source: PathBuf,
        #[arg(long, default_value = "HEAD")]
        baseline: String,
    },
}

#[derive(Subcommand)]
enum MissionCommand {
    Open {
        #[arg(long)]
        project: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        goal: Option<String>,
        #[arg(long, value_enum, default_value_t=HostRuntime::Codex)]
        coordinator: HostRuntime,
        #[arg(long, value_enum, default_value_t=HostRuntime::Codex)]
        ops: HostRuntime,
        #[arg(long, value_enum)]
        role_auth: Option<RoleAuth>,
    },
    Reconcile(MissionArg),
    Start {
        #[arg(long)]
        project: String,
        #[arg(long)]
        name: String,
        #[arg(long, default_value = "HEAD")]
        baseline: String,
    },
    Status(MissionArg),
    Report(MissionArg),
    Auth {
        #[command(subcommand)]
        command: MissionAuthCommand,
    },
}

#[derive(Subcommand)]
enum MissionAuthCommand {
    Rotate {
        #[command(flatten)]
        mission: MissionArg,
        #[arg(long, value_enum)]
        role: ControlRole,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum ControlRole {
    Coordinator,
    Ops,
}

#[derive(Subcommand)]
enum RoleCommand {
    Attach {
        #[command(flatten)]
        mission: MissionArg,
        #[arg(long, value_enum)]
        role: ControlRole,
        #[arg(long, value_enum, default_value_t = HostRuntime::Codex)]
        runtime: HostRuntime,
    },
}

#[derive(Subcommand)]
enum AgentCommand {
    Create {
        #[command(flatten)]
        mission: MissionArg,
        #[arg(long)]
        name: String,
        #[arg(long = "scope", required = true)]
        scopes: Vec<String>,
        #[arg(long, value_enum, default_value_t=HostRuntime::Codex)]
        runtime: HostRuntime,
    },
    Attach {
        #[command(flatten)]
        access: AccessArg,
        #[arg(long, value_enum, default_value_t=HostRuntime::Codex)]
        runtime: HostRuntime,
        #[arg(long)]
        exec: bool,
    },
    Shell {
        #[command(flatten)]
        access: AccessArg,
    },
    #[command(hide = true)]
    BenchmarkAttach {
        #[command(flatten)]
        access: AccessArg,
    },
    Checkpoint {
        #[command(flatten)]
        access: AccessArg,
        #[arg(long)]
        message: Option<String>,
    },
    Refresh {
        #[command(flatten)]
        access: AccessArg,
        #[arg(long)]
        message: Option<String>,
    },
    Close {
        #[command(flatten)]
        access: AccessArg,
    },
}

#[derive(Subcommand)]
enum ViewCommand {
    Propose {
        #[command(flatten)]
        mission: MissionArg,
        #[arg(long)]
        agent: String,
        #[arg(long)]
        parent_view: Option<String>,
    },
    Show {
        #[arg(long)]
        view: String,
    },
    Submit {
        #[command(flatten)]
        mission: MissionArg,
        #[arg(long)]
        view: String,
    },
    Activate {
        #[command(flatten)]
        mission: MissionArg,
        #[arg(long)]
        view: String,
    },
    Rollback {
        #[command(flatten)]
        mission: MissionArg,
        #[arg(long)]
        view: String,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum HostRuntime {
    Codex,
    Pi,
}
#[derive(Clone, Copy, ValueEnum)]
enum RoleAuth {
    TrustedLocal,
    Required,
}

#[derive(Subcommand)]
enum OpsCommand {
    Pending(MissionArg),
    Activate {
        #[command(flatten)]
        mission: MissionArg,
        #[arg(long, conflicts_with = "view")]
        request: Option<String>,
        #[arg(long, conflicts_with = "request")]
        view: Option<String>,
        #[arg(long)]
        attach: bool,
    },
    Attach(MissionArg),
    Status(MissionArg),
    Logs {
        #[command(flatten)]
        mission: MissionArg,
        #[arg(long)]
        follow: bool,
        #[arg(long)]
        activation: Option<String>,
    },
    Rollback {
        #[command(flatten)]
        mission: MissionArg,
        #[arg(long)]
        view: Option<String>,
    },
}

#[derive(Subcommand)]
enum ArtifactCommand {
    List(MissionArg),
    Show {
        #[arg(long)]
        digest: String,
    },
    Export {
        #[arg(long)]
        digest: String,
        #[arg(long)]
        output: PathBuf,
    },
}

#[derive(Subcommand)]
enum AuditCommand {
    Snapshot(MissionArg),
    Events {
        #[command(flatten)]
        mission: MissionArg,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        before_sequence: Option<i64>,
        #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u32).range(1..=500))]
        limit: u32,
    },
    Verify(MissionArg),
    Export {
        #[command(flatten)]
        mission: MissionArg,
        #[arg(long)]
        output: PathBuf,
    },
}

#[derive(Subcommand)]
enum ConsoleCommand {
    Serve {
        #[command(flatten)]
        mission: MissionArg,
        #[arg(long, default_value = "127.0.0.1:4780")]
        bind: SocketAddr,
    },
}

#[derive(Subcommand)]
enum HerdrCommand {
    Install {
        #[arg(long, default_value = "~/.config/herdr/plugins/mawv")]
        destination: String,
    },
    Sync {
        #[command(flatten)]
        mission: MissionArg,
    },
    #[command(hide = true)]
    Dispatch { action: HerdrAction },
    #[command(hide = true)]
    Pane { role: HerdrPane },
}

#[derive(Clone, Copy, ValueEnum)]
enum HerdrAction {
    MissionStart,
    AgentCreate,
    Checkpoint,
    ComposeActivate,
    Refresh,
    Status,
    Finalize,
}
#[derive(Clone, Copy, ValueEnum)]
enum HerdrPane {
    Coordinator,
    Ops,
    Agent,
    Runtime,
}

#[derive(Debug, Clone, Args)]
struct MissionArg {
    #[arg(long)]
    mission: String,
}
#[derive(Debug, Clone, Args)]
struct AccessArg {
    #[arg(long)]
    mission: String,
    #[arg(long)]
    agent: String,
    #[arg(long, env = "MAWV_AGENT_CAPABILITY")]
    capability: Option<String>,
}

fn main() {
    let cli = Cli::parse();
    let result = run(&cli);
    match result {
        Ok(response) => print_response(&response, cli.json),
        Err(message) => {
            eprintln!("mawv: {message}");
            std::process::exit(1);
        }
    }
}

fn run(cli: &Cli) -> Result<Response, String> {
    match &cli.command {
        TopCommand::Role {
            command:
                RoleCommand::Attach {
                    mission,
                    role,
                    runtime,
                },
        } => attach_host_role(cli, &mission.mission, *role, *runtime),
        TopCommand::Runner {
            command:
                RunnerCommand::Bootstrap {
                    daemon_binary,
                    cpus,
                    memory,
                    disk,
                    btrfs_size,
                },
        } => bootstrap(daemon_binary, cpus, memory, disk, btrfs_size),
        TopCommand::Herdr {
            command: HerdrCommand::Install { destination },
        } => install_herdr(destination),
        TopCommand::Herdr {
            command: HerdrCommand::Sync { mission },
        } => sync_herdr(cli, &mission.mission),
        TopCommand::Herdr {
            command: HerdrCommand::Dispatch { action },
        } => dispatch_herdr_action(cli, *action),
        TopCommand::Herdr {
            command: HerdrCommand::Pane { role },
        } => run_herdr_pane(cli, *role),
        TopCommand::Console {
            command: ConsoleCommand::Serve { mission, bind },
        } => serve_console(cli, &mission.mission, *bind),
        TopCommand::Project {
            command:
                ProjectCommand::Init {
                    name,
                    source,
                    baseline,
                },
        } => {
            let bundle = tempfile::NamedTempFile::new().map_err(|error| error.to_string())?;
            GitRepo::create_bundle(source, bundle.path()).map_err(|error| error.to_string())?;
            let bytes = std::fs::read(bundle.path()).map_err(|error| error.to_string())?;
            call(
                cli,
                Request::new(
                    "project.init",
                    ProjectInit {
                        name: name.clone(),
                        baseline: baseline.clone(),
                        bundle_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
                    },
                ),
            )
        }
        TopCommand::Runner {
            command: RunnerCommand::Doctor,
        } => call(cli, Request::new("doctor", serde_json::json!({}))),
        TopCommand::Mission {
            command:
                MissionCommand::Open {
                    project,
                    name,
                    goal,
                    coordinator,
                    ops,
                    role_auth,
                },
        } => open_mission_and_reconcile(
            cli,
            name,
            Request::new(
                "mission.open",
                serde_json::json!({
                    "project":project,"name":name,"baseline":"HEAD","goal":goal,
                    "coordinator":runtime_name(*coordinator),"ops":runtime_name(*ops),
                    "role_auth":effective_host_role_auth(*role_auth)?,
                }),
            ),
        ),
        TopCommand::Mission {
            command: MissionCommand::Reconcile(arg),
        } => reconcile_mission(cli, &arg.mission),
        TopCommand::Mission {
            command:
                MissionCommand::Start {
                    project,
                    name,
                    baseline,
                },
        } => call(
            cli,
            Request::new(
                "mission.start",
                MissionStart {
                    project: project.clone(),
                    name: name.clone(),
                    baseline: baseline.clone(),
                },
            ),
        ),
        TopCommand::Mission {
            command: MissionCommand::Status(arg),
        } => call(
            cli,
            Request::new(
                "mission.status",
                MissionSelector {
                    mission: arg.mission.clone(),
                },
            ),
        ),
        TopCommand::Mission {
            command: MissionCommand::Report(arg),
        } => call(
            cli,
            Request::new(
                "mission.report",
                MissionSelector {
                    mission: arg.mission.clone(),
                },
            ),
        ),
        TopCommand::Mission {
            command:
                MissionCommand::Auth {
                    command: MissionAuthCommand::Rotate { mission, role },
                },
        } => rotate_role_credential(cli, &mission.mission, *role),
        TopCommand::Agent {
            command:
                AgentCommand::Create {
                    mission,
                    name,
                    scopes,
                    runtime,
                },
        } => create_agent_and_store_capability(
            cli,
            &mission.mission,
            name,
            Request::new(
                "agent.create",
                AgentCreate {
                    mission: mission.mission.clone(),
                    name: name.clone(),
                    scopes: scopes.clone(),
                    runtime: Some(runtime_name(*runtime).into()),
                },
            ),
        ),
        TopCommand::Agent {
            command:
                AgentCommand::Attach {
                    access,
                    runtime,
                    exec,
                },
        } => {
            if *exec {
                return exec_agent(cli, access);
            }
            attach_host_agent(cli, access, *runtime)
        }
        TopCommand::Agent {
            command: AgentCommand::Shell { access },
        } => exec_agent(cli, access),
        TopCommand::Agent {
            command: AgentCommand::BenchmarkAttach { access },
        } => benchmark_agent_attach(cli, access),
        TopCommand::Agent {
            command: AgentCommand::Checkpoint { access, message },
        } => call(
            cli,
            Request::new("agent.checkpoint", checkpoint_params(access, message)),
        ),
        TopCommand::Agent {
            command: AgentCommand::Refresh { access, message },
        } => call(
            cli,
            Request::new("agent.refresh", checkpoint_params(access, message)),
        ),
        TopCommand::Agent {
            command: AgentCommand::Close { access },
        } => call(cli, Request::new("agent.close", access_params(access))),
        TopCommand::View {
            command:
                ViewCommand::Propose {
                    mission,
                    agent,
                    parent_view,
                },
        } => call(
            cli,
            Request::new(
                "view.propose",
                ViewPropose {
                    mission: mission.mission.clone(),
                    parent_view: parent_view.clone(),
                    agent: agent.clone(),
                },
            ),
        ),
        TopCommand::View {
            command: ViewCommand::Show { view },
        } => call(
            cli,
            Request::new("view.show", ViewShow { view: view.clone() }),
        ),
        TopCommand::View {
            command: ViewCommand::Submit { mission, view },
        } => call(
            cli,
            Request::new(
                "view.submit",
                ViewActivate {
                    mission: mission.mission.clone(),
                    view: view.clone(),
                },
            ),
        ),
        TopCommand::View {
            command: ViewCommand::Activate { mission, view },
        }
        | TopCommand::View {
            command: ViewCommand::Rollback { mission, view },
        } => call(
            cli,
            Request::new(
                "view.activate",
                ViewActivate {
                    mission: mission.mission.clone(),
                    view: view.clone(),
                },
            ),
        ),
        TopCommand::Audit {
            command: AuditCommand::Snapshot(mission),
        } => call(
            cli,
            Request::new(
                "audit.snapshot",
                serde_json::json!({"mission": mission.mission}),
            ),
        ),
        TopCommand::Audit {
            command:
                AuditCommand::Events {
                    mission,
                    kind,
                    before_sequence,
                    limit,
                },
        } => call(
            cli,
            Request::new(
                "audit.events",
                serde_json::json!({
                    "mission": mission.mission,
                    "kind": kind,
                    "before_sequence": before_sequence,
                    "limit": limit,
                }),
            ),
        ),
        TopCommand::Audit {
            command: AuditCommand::Verify(mission),
        } => call(
            cli,
            Request::new(
                "audit.verify",
                serde_json::json!({"mission": mission.mission}),
            ),
        ),
        TopCommand::Audit {
            command: AuditCommand::Export { mission, output },
        } => export_audit(cli, &mission.mission, output),
        TopCommand::Ops {
            command: OpsCommand::Pending(mission),
        } => call(
            cli,
            Request::new(
                "ops.pending",
                MissionSelector {
                    mission: mission.mission.clone(),
                },
            ),
        ),
        TopCommand::Ops {
            command:
                OpsCommand::Activate {
                    mission,
                    request,
                    view,
                    attach: _,
                },
        } => call(
            cli,
            Request::new(
                "ops.activate",
                OpsActivate {
                    mission: mission.mission.clone(),
                    request: request.clone(),
                    view: view.clone(),
                    claimant: "host-ops".into(),
                },
            ),
        ),
        TopCommand::Ops {
            command: OpsCommand::Attach(mission),
        } => attach_host_role(cli, &mission.mission, ControlRole::Ops, HostRuntime::Codex),
        TopCommand::Ops {
            command: OpsCommand::Status(mission),
        } => call(
            cli,
            Request::new(
                "ops.status",
                MissionSelector {
                    mission: mission.mission.clone(),
                },
            ),
        ),
        TopCommand::Ops {
            command:
                OpsCommand::Logs {
                    mission,
                    follow: _,
                    activation,
                },
        } => call(
            cli,
            Request::new(
                "ops.logs",
                OpsLogs {
                    mission: mission.mission.clone(),
                    activation: activation.clone(),
                },
            ),
        ),
        TopCommand::Ops {
            command: OpsCommand::Rollback { mission, view },
        } => {
            let view = view
                .clone()
                .ok_or("--view is currently required for rollback")?;
            call(
                cli,
                Request::new(
                    "ops.rollback",
                    ViewActivate {
                        mission: mission.mission.clone(),
                        view,
                    },
                ),
            )
        }
        TopCommand::Artifact {
            command: ArtifactCommand::List(mission),
        } => call(
            cli,
            Request::new(
                "artifact.list",
                MissionSelector {
                    mission: mission.mission.clone(),
                },
            ),
        ),
        TopCommand::Artifact {
            command: ArtifactCommand::Show { digest },
        } => call(
            cli,
            Request::new("artifact.show", serde_json::json!({"digest":digest})),
        ),
        TopCommand::Artifact {
            command: ArtifactCommand::Export { digest, output },
        } => export_artifact(cli, digest, output),
        TopCommand::Finalize(arg) => call(
            cli,
            Request::new(
                "finalize",
                MissionSelector {
                    mission: arg.mission.clone(),
                },
            ),
        ),
    }
}

fn attach_host_agent(
    cli: &Cli,
    access: &AccessArg,
    runtime: HostRuntime,
) -> Result<Response, String> {
    let capability = resolved_capability(access)?;
    match runtime {
        HostRuntime::Codex => run_codex_agent(cli, access, capability),
        HostRuntime::Pi => run_pi_agent(cli, access, capability),
    }
}

fn attach_host_role(
    cli: &Cli,
    mission: &str,
    role: ControlRole,
    runtime: HostRuntime,
) -> Result<Response, String> {
    if !matches!(cli.transport, Transport::Orb) {
        return Err("host role sessions require --transport orb; refusing local fallback".into());
    }
    let role_name = control_role_name(role);
    let credential = role_credential(mission, role_name);
    let (address, session_id, stopped, supervisor) =
        start_role_supervisor(mission, role_name, runtime_name(runtime), credential)?;
    let instructions = role_instructions(role_name);
    let status = match runtime {
        HostRuntime::Codex => run_role_codex(address, &instructions),
        HostRuntime::Pi => run_role_pi(address, &instructions),
    };
    stopped.store(true, Ordering::Relaxed);
    let _ = supervisor.join();
    let _ = call(
        cli,
        Request::new(
            "session.disconnect",
            serde_json::json!({"session_id":session_id}),
        ),
    );
    status?;
    Ok(success_response(serde_json::json!({
        "role":role_name,"runtime":runtime_name(runtime),"status":"closed"
    })))
}

fn role_credential(mission: &str, role: &str) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        security_framework::passwords::get_generic_password(
            "mawv-role-credential",
            &format!("{mission}/{role}"),
        )
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (mission, role);
        None
    }
}

fn role_instructions(role: &str) -> String {
    let permissions = if role == "coordinator" {
        "You may inspect the read-only /workspace and use `mawvd role-call --command view.propose|view.show|view.submit|finalize --params-json '<json>'`. You cannot activate or roll back runtime."
    } else {
        "You may inspect the read-only active /workspace when available and use `mawvd role-call --command ops.pending|ops.status|ops.activate|ops.logs|ops.rollback --params-json '<json>'`. You cannot propose, submit, or finalize views."
    };
    format!(
        "You are the MAWV {role} host controller. All tools execute in the isolated Linux role executor. Operate only below /workspace. Prefix shell commands with `cd /workspace &&` unless invoking mawvd role-call. {permissions} The scoped control socket injects authorization; never request or expose credentials. Never claim host filesystem access."
    )
}

fn run_role_codex(address: SocketAddr, instructions: &str) -> Result<(), String> {
    let codex_home = tempfile::tempdir().map_err(|error| error.to_string())?;
    let default_home = env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".codex")))
        .ok_or("cannot locate Codex auth home")?;
    let auth = default_home.join("auth.json");
    if !auth.is_file() {
        return Err("Codex is not logged in; run `codex login` first".into());
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&auth, codex_home.path().join("auth.json"))
        .map_err(|error| error.to_string())?;
    let quoted_instructions = toml::Value::String(instructions.to_owned()).to_string();
    std::fs::write(
        codex_home.path().join("config.toml"),
        format!("model_provider = \"openai\"\napproval_policy = \"never\"\nsandbox_mode = \"danger-full-access\"\nsuppress_unstable_features_warning = true\ndeveloper_instructions = {quoted_instructions}\n[features]\ndeferred_executor = true\nhooks = false\nplugins = false\napps = false\n[projects.\"/\"]\ntrust_level = \"trusted\"\n"),
    )
    .map_err(|error| error.to_string())?;
    let status = Command::new("codex")
        .args([
            "--enable",
            "deferred_executor",
            "--dangerously-bypass-approvals-and-sandbox",
            "--dangerously-bypass-hook-trust",
        ])
        .current_dir("/")
        .env("CODEX_HOME", codex_home.path())
        .env("CODEX_EXEC_SERVER_URL", format!("ws://{address}"))
        .status()
        .map_err(|error| error.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("host Codex exited with {status}"))
    }
}

fn run_role_pi(address: SocketAddr, instructions: &str) -> Result<(), String> {
    let (provider, model) = pi_provider_model();
    let extension_dir = tempfile::tempdir().map_err(|error| error.to_string())?;
    let pi_dir = prepare_isolated_pi_dir(extension_dir.path())?;
    let extension = extension_dir.path().join("mawv-executor.ts");
    std::fs::write(
        &extension,
        include_str!("../../../plugins/pi-mawv-executor/index.ts"),
    )
    .map_err(|error| error.to_string())?;
    let status = Command::new("pi")
        .args(["--provider", &provider, "--model", &model])
        .args(["--no-builtin-tools", "--no-extensions", "--extension"])
        .arg(&extension)
        .args([
            "--no-skills",
            "--no-prompt-templates",
            "--no-themes",
            "--no-context-files",
            "--no-approve",
            "--no-session",
            "--append-system-prompt",
            instructions,
            "--tools",
            "read,grep,find,ls,bash",
        ])
        .current_dir("/")
        .env("PI_CODING_AGENT_DIR", &pi_dir)
        .env("MAWV_EXECUTOR_URL", format!("ws://{address}"))
        .status()
        .map_err(|error| error.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("host Pi exited with {status}"))
    }
}

fn start_role_supervisor(
    mission: &str,
    role: &str,
    runtime: &'static str,
    credential: Option<String>,
) -> Result<(SocketAddr, String, Arc<AtomicBool>, thread::JoinHandle<()>), String> {
    let reservation =
        std::net::TcpListener::bind("127.0.0.1:0").map_err(|error| error.to_string())?;
    let port = reservation
        .local_addr()
        .map_err(|error| error.to_string())?
        .port();
    drop(reservation);
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let stopped = Arc::new(AtomicBool::new(false));
    let worker_stopped = Arc::clone(&stopped);
    let mission = mission.to_owned();
    let role = role.to_owned();
    let session_id = uuid::Uuid::new_v4().to_string();
    let worker_session_id = session_id.clone();
    let supervisor = thread::spawn(move || {
        let mut generation = 1_u64;
        while !worker_stopped.load(Ordering::Relaxed) {
            let mut child = match spawn_vm_role_server(
                &mission,
                &role,
                port,
                &worker_session_id,
                runtime,
                generation,
                credential.as_deref(),
            ) {
                Ok(child) => child,
                Err(error) => {
                    eprintln!("mawv: role executor supervisor failed: {error}");
                    return;
                }
            };
            loop {
                if worker_stopped.load(Ordering::Relaxed) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
                match child.try_wait() {
                    Ok(Some(status)) => {
                        eprintln!("mawv: role executor disconnected ({status}); reconnecting");
                        generation += 1;
                        thread::sleep(std::time::Duration::from_millis(100));
                        break;
                    }
                    Ok(None) => thread::sleep(std::time::Duration::from_millis(50)),
                    Err(error) => {
                        eprintln!("mawv: role supervisor wait failed: {error}");
                        return;
                    }
                }
            }
        }
    });
    // A bare TCP readiness probe is not safe for codex exec-server: an
    // incomplete WebSocket upgrade is treated as a disconnected client. Both
    // host adapters perform bounded WebSocket retries, so let them establish
    // the first (real) connection.
    Ok((address, session_id, stopped, supervisor))
}

fn spawn_vm_role_server(
    mission: &str,
    role: &str,
    port: u16,
    session_id: &str,
    runtime: &str,
    generation: u64,
    credential: Option<&str>,
) -> Result<std::process::Child, String> {
    let mut child = Command::new("orb")
        .args([
            "-m",
            "mawv",
            "-u",
            "root",
            "mawvd",
            "role-exec-serve",
            "--state-dir",
            "/var/lib/mawv",
            "--mission",
            mission,
            "--role",
            role,
            "--port",
            &port.to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|error| error.to_string())?;
    let mut input = child.stdin.take().ok_or("role supervisor has no stdin")?;
    serde_json::to_writer(&mut input, &serde_json::json!({
        "credential":credential,"session_id":session_id,"runtime":runtime,"generation":generation
    })).map_err(|error| error.to_string())?;
    input.write_all(b"\n").map_err(|error| error.to_string())?;
    input.flush().map_err(|error| error.to_string())?;
    child.stdin = Some(input);
    Ok(child)
}

fn run_codex_agent(cli: &Cli, access: &AccessArg, capability: String) -> Result<Response, String> {
    if !matches!(cli.transport, Transport::Orb) {
        return Err(
            "host Codex remote execution requires --transport orb; refusing local fallback".into(),
        );
    }
    let (address, session_id, stopped, supervisor) =
        start_executor_supervisor(access, capability, "codex")?;
    let codex_home = tempfile::tempdir().map_err(|error| error.to_string())?;
    let default_home = env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".codex")))
        .ok_or("cannot locate Codex auth home")?;
    let auth = default_home.join("auth.json");
    if !auth.is_file() {
        return Err("Codex is not logged in; run `codex login` first".into());
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&auth, codex_home.path().join("auth.json"))
        .map_err(|error| error.to_string())?;
    std::fs::write(codex_home.path().join("config.toml"), "model_provider = \"openai\"\napproval_policy = \"never\"\nsandbox_mode = \"danger-full-access\"\nsuppress_unstable_features_warning = true\ndeveloper_instructions = \"All file and shell tools execute in the isolated Linux executor. Operate only below /workspace. Prefix every shell command with `cd /workspace &&`. Never inspect or modify other Linux root paths, and never claim host access.\"\n[features]\ndeferred_executor = true\nhooks = false\nplugins = false\napps = false\n[projects.\"/\"]\ntrust_level = \"trusted\"\n")
        .map_err(|error| error.to_string())?;
    let status = Command::new("codex")
        .args([
            "--enable",
            "deferred_executor",
            "--dangerously-bypass-approvals-and-sandbox",
            "--dangerously-bypass-hook-trust",
        ])
        .current_dir("/")
        .env("CODEX_HOME", codex_home.path())
        .env("CODEX_EXEC_SERVER_URL", format!("ws://{address}"))
        .status()
        .map_err(|error| error.to_string())?;
    stopped.store(true, Ordering::Relaxed);
    let _ = supervisor.join();
    let _ = call(
        cli,
        Request::new(
            "session.disconnect",
            serde_json::json!({"session_id":session_id}),
        ),
    );
    if !status.success() {
        return Err(format!("host Codex exited with {status}"));
    }
    Ok(success_response(
        serde_json::json!({"runtime":"codex","status":"closed","executor":format!("ws://{address}")}),
    ))
}

fn run_pi_agent(cli: &Cli, access: &AccessArg, capability: String) -> Result<Response, String> {
    if !matches!(cli.transport, Transport::Orb) {
        return Err(
            "host Pi remote execution requires --transport orb; refusing local fallback".into(),
        );
    }
    let (address, session_id, stopped, supervisor) =
        start_executor_supervisor(access, capability, "pi")?;
    let extension_dir = tempfile::tempdir().map_err(|error| error.to_string())?;
    let pi_dir = prepare_isolated_pi_dir(extension_dir.path())?;
    let (provider, model) = pi_provider_model();
    let extension = extension_dir.path().join("mawv-executor.ts");
    std::fs::write(
        &extension,
        include_str!("../../../plugins/pi-mawv-executor/index.ts"),
    )
    .map_err(|error| error.to_string())?;
    let status = Command::new("pi")
        .args(["--provider", &provider, "--model", &model])
        .args(["--no-builtin-tools", "--no-extensions", "--extension"])
        .arg(&extension)
        .args([
            "--no-skills",
            "--no-prompt-templates",
            "--no-themes",
            "--no-context-files",
            "--no-approve",
            "--no-session",
            "--tools",
            "read,edit,write,grep,find,ls,bash",
        ])
        .current_dir("/")
        .env("PI_CODING_AGENT_DIR", &pi_dir)
        .env("MAWV_EXECUTOR_URL", format!("ws://{address}"))
        .status()
        .map_err(|error| error.to_string())?;
    stopped.store(true, Ordering::Relaxed);
    let _ = supervisor.join();
    let _ = call(
        cli,
        Request::new(
            "session.disconnect",
            serde_json::json!({"session_id":session_id}),
        ),
    );
    if !status.success() {
        return Err(format!("host Pi exited with {status}"));
    }
    Ok(success_response(
        serde_json::json!({"runtime":"pi","status":"closed","executor":format!("ws://{address}"),"protocol":"mawv.executor.v1"}),
    ))
}

fn start_executor_supervisor(
    access: &AccessArg,
    capability: String,
    runtime: &'static str,
) -> Result<(SocketAddr, String, Arc<AtomicBool>, thread::JoinHandle<()>), String> {
    let reservation =
        std::net::TcpListener::bind("127.0.0.1:0").map_err(|error| error.to_string())?;
    let port = reservation
        .local_addr()
        .map_err(|error| error.to_string())?
        .port();
    drop(reservation);
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let stopped = Arc::new(AtomicBool::new(false));
    let worker_stopped = Arc::clone(&stopped);
    let mission = access.mission.clone();
    let agent = access.agent.clone();
    let session_id = uuid::Uuid::new_v4().to_string();
    let worker_session_id = session_id.clone();
    let supervisor = thread::spawn(move || {
        let mut generation = 1_u64;
        while !worker_stopped.load(Ordering::Relaxed) {
            let mut child = match spawn_vm_exec_server(
                &mission,
                &agent,
                &capability,
                port,
                &worker_session_id,
                runtime,
                generation,
            ) {
                Ok(child) => child,
                Err(error) => {
                    eprintln!("mawv: executor supervisor failed: {error}");
                    return;
                }
            };
            loop {
                if worker_stopped.load(Ordering::Relaxed) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
                match child.try_wait() {
                    Ok(Some(status)) => {
                        eprintln!("mawv: VM executor disconnected ({status}); reconnecting");
                        thread::sleep(std::time::Duration::from_millis(100));
                        generation += 1;
                        break;
                    }
                    Ok(None) => thread::sleep(std::time::Duration::from_millis(50)),
                    Err(error) => {
                        eprintln!("mawv: executor supervisor wait failed: {error}");
                        return;
                    }
                }
            }
        }
    });
    // Do not use a raw TCP readiness probe here; see start_role_supervisor.
    Ok((address, session_id, stopped, supervisor))
}

fn spawn_vm_exec_server(
    mission: &str,
    agent: &str,
    capability: &str,
    port: u16,
    session_id: &str,
    runtime: &str,
    generation: u64,
) -> Result<std::process::Child, String> {
    let mut child = Command::new("orb")
        .args([
            "-m",
            "mawv",
            "-u",
            "root",
            "mawvd",
            "agent-exec-serve",
            "--state-dir",
            "/var/lib/mawv",
            "--mission",
            mission,
            "--agent",
            agent,
            "--port",
            &port.to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|error| error.to_string())?;
    let mut child_in = child
        .stdin
        .take()
        .ok_or("executor supervisor has no stdin")?;
    serde_json::to_writer(
        &mut child_in,
        &serde_json::json!({"capability":capability,"session_id":session_id,"runtime":runtime,"generation":generation}),
    )
        .map_err(|error| error.to_string())?;
    child_in
        .write_all(b"\n")
        .map_err(|error| error.to_string())?;
    child_in.flush().map_err(|error| error.to_string())?;
    child.stdin = Some(child_in);
    Ok(child)
}

fn runtime_name(value: HostRuntime) -> &'static str {
    match value {
        HostRuntime::Codex => "codex",
        HostRuntime::Pi => "pi",
    }
}

fn pi_provider_model() -> (String, String) {
    (
        env::var("MAWV_PI_PROVIDER").unwrap_or_else(|_| "kimi-coding".into()),
        env::var("MAWV_PI_MODEL").unwrap_or_else(|_| "k3".into()),
    )
}

fn prepare_isolated_pi_dir(root: &std::path::Path) -> Result<PathBuf, String> {
    let pi_dir = root.join("pi-agent");
    std::fs::create_dir_all(&pi_dir).map_err(|error| error.to_string())?;
    let auth = env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| home.join(".pi/agent/auth.json"));
    if let Some(auth) = auth.filter(|path| path.is_file()) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(auth, pi_dir.join("auth.json"))
            .map_err(|error| error.to_string())?;
    }
    Ok(pi_dir)
}
fn role_auth_name(value: RoleAuth) -> &'static str {
    match value {
        RoleAuth::TrustedLocal => "trusted_local",
        RoleAuth::Required => "required",
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct HostConfig {
    security: HostSecurityConfig,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct HostSecurityConfig {
    require_role_auth: bool,
}

fn effective_host_role_auth(requested: Option<RoleAuth>) -> Result<Option<String>, String> {
    let path = env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| home.join(".config/mawv/config.toml"));
    let host_required = match path.filter(|path| path.is_file()) {
        Some(path) => {
            let text = std::fs::read_to_string(&path).map_err(|error| error.to_string())?;
            toml::from_str::<HostConfig>(&text)
                .map_err(|error| format!("invalid host MAWV config: {error}"))?
                .security
                .require_role_auth
        }
        None => false,
    };
    Ok(
        if host_required || matches!(requested, Some(RoleAuth::Required)) {
            Some("required".into())
        } else {
            requested.map(|value| role_auth_name(value).into())
        },
    )
}

fn control_role_name(value: ControlRole) -> &'static str {
    match value {
        ControlRole::Coordinator => "coordinator",
        ControlRole::Ops => "ops",
    }
}

fn rotate_role_credential(cli: &Cli, mission: &str, role: ControlRole) -> Result<Response, String> {
    let role = control_role_name(role);
    let mut response = call(
        cli,
        Request::new(
            "mission.auth.rotate",
            serde_json::json!({"mission":mission,"role":role}),
        ),
    )?;
    if !response.ok {
        return Ok(response);
    }
    let _token = response
        .result
        .as_ref()
        .and_then(|value| value.get("credential"))
        .and_then(|value| value.as_str())
        .ok_or("rotation response has no credential")?;
    #[cfg(target_os = "macos")]
    security_framework::passwords::set_generic_password(
        "mawv-role-credential",
        &format!("{mission}/{role}"),
        _token.as_bytes(),
    )
    .map_err(|error| error.to_string())?;
    if let Some(result) = response
        .result
        .as_mut()
        .and_then(|value| value.as_object_mut())
    {
        result.remove("credential");
        result.insert("credential_stored".into(), true.into());
    }
    Ok(response)
}

#[allow(unused_mut)]
fn create_agent_and_store_capability(
    cli: &Cli,
    mission: &str,
    _agent: &str,
    request: Request,
) -> Result<Response, String> {
    let mut response = call(cli, request)?;
    if !response.ok {
        return Ok(response);
    }
    let _capability = response
        .result
        .as_ref()
        .and_then(|value| value.get("capability"))
        .and_then(|value| value.as_str())
        .map(str::to_owned)
        .ok_or("agent creation response did not contain a capability")?;
    #[cfg(target_os = "macos")]
    {
        security_framework::passwords::set_generic_password(
            "mawv-agent-capability",
            &format!("{mission}/{_agent}"),
            _capability.as_bytes(),
        )
        .map_err(|error| format!("cannot store agent capability in macOS Keychain: {error}"))?;
        if let Some(result) = response
            .result
            .as_mut()
            .and_then(|value| value.as_object_mut())
        {
            result.remove("capability");
            result.insert("capability_stored".into(), true.into());
        }
    }
    if env::var("HERDR_ENV").as_deref() == Ok("1") {
        reconcile_herdr_layout(cli, mission)?;
    }
    Ok(response)
}

fn open_mission_and_reconcile(
    cli: &Cli,
    mission: &str,
    request: Request,
) -> Result<Response, String> {
    let mut response = call(cli, request)?;
    store_role_credentials(mission, &mut response)?;
    if response.ok && env::var("HERDR_ENV").as_deref() == Ok("1") {
        reconcile_herdr_layout(cli, mission)?;
    }
    Ok(response)
}

fn reconcile_herdr_layout(cli: &Cli, mission: &str) -> Result<(), String> {
    let workspace = env::var("HERDR_WORKSPACE_ID").map_err(|_| "HERDR_WORKSPACE_ID is missing")?;
    let status = call(
        cli,
        Request::new(
            "mission.status",
            MissionSelector {
                mission: mission.into(),
            },
        ),
    )?;
    if !status.ok {
        return Err("cannot reconcile Herdr for an unavailable mission".into());
    }
    let agents = status
        .result
        .as_ref()
        .and_then(|value| value.get("agents"))
        .and_then(|value| value.as_array())
        .cloned()
        .unwrap_or_default();
    let coordinator_runtime = status
        .result
        .as_ref()
        .and_then(|value| value.pointer("/control/coordinator"))
        .and_then(|value| value.as_str())
        .unwrap_or("codex");
    let ops_runtime = status
        .result
        .as_ref()
        .and_then(|value| value.pointer("/control/ops"))
        .and_then(|value| value.as_str())
        .unwrap_or("codex");
    let output = Command::new("herdr")
        .args(["tab", "list", "--workspace", &workspace])
        .output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err("Herdr tab list failed".into());
    }
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).map_err(|error| error.to_string())?;
    let mut labels: std::collections::BTreeSet<String> = value
        .pointer("/result/tabs")
        .and_then(|value| value.as_array())
        .into_iter()
        .flatten()
        .filter_map(|tab| {
            tab.get("label")
                .and_then(|value| value.as_str())
                .map(str::to_owned)
        })
        .collect();
    let roles = [
        ("Coordinator", "coordinator", coordinator_runtime),
        ("Ops", "ops", ops_runtime),
        ("Runtime", "runtime", ""),
    ];
    for (title, role, runtime) in roles {
        let label = format!("MAWV {title} · {mission}");
        if labels.insert(label.clone()) {
            let pane = create_herdr_tab(&workspace, &label, mission, None)?;
            let command = if role == "runtime" {
                "mawv --transport orb herdr pane runtime".to_string()
            } else {
                format!(
                    "mawv --transport orb role attach --mission {} --role {role} --runtime {runtime}; exec $SHELL -l",
                    shell_word(mission)
                )
            };
            Command::new("herdr")
                .args(["pane", "run", &pane, &command])
                .status()
                .map_err(|error| error.to_string())?;
        }
    }
    for agent in agents {
        let Some(name) = agent.get("name").and_then(|value| value.as_str()) else {
            continue;
        };
        let runtime = agent
            .get("runtime")
            .and_then(|value| value.as_str())
            .filter(|value| matches!(*value, "codex" | "pi"))
            .unwrap_or("codex");
        let label = format!("MAWV Agent · {name} · {mission}");
        if labels.insert(label.clone()) {
            let pane = create_herdr_tab(&workspace, &label, mission, Some(name))?;
            let command = format!(
                "mawv --transport orb agent attach --mission {} --agent {} --runtime {runtime}",
                shell_word(mission),
                shell_word(name)
            );
            Command::new("herdr")
                .args(["pane", "run", &pane, &command])
                .status()
                .map_err(|error| error.to_string())?;
        }
    }
    let _ = sync_herdr(cli, mission)?;
    Ok(())
}

fn create_herdr_tab(
    workspace: &str,
    label: &str,
    mission: &str,
    agent: Option<&str>,
) -> Result<String, String> {
    let cwd = env::current_dir().map_err(|error| error.to_string())?;
    let mut command = Command::new("herdr");
    command
        .args(["tab", "create", "--workspace", workspace, "--cwd"])
        .arg(cwd)
        .args([
            "--label",
            label,
            "--env",
            &format!("MAWV_MISSION={mission}"),
            "--env",
            "MAWV_TRANSPORT=orb",
            "--no-focus",
        ]);
    if let Some(agent) = agent {
        command.args(["--env", &format!("MAWV_AGENT={agent}")]);
    }
    let output = command.output().map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "Herdr tab creation failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).map_err(|error| error.to_string())?;
    value
        .pointer("/result/root_pane/pane_id")
        .and_then(|value| value.as_str())
        .map(str::to_owned)
        .ok_or("Herdr tab response has no root pane".into())
}

fn shell_word(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn reconcile_mission(cli: &Cli, mission: &str) -> Result<Response, String> {
    let response = call(
        cli,
        Request::new(
            "mission.reconcile",
            MissionSelector {
                mission: mission.to_owned(),
            },
        ),
    )?;
    if response.ok && env::var("HERDR_ENV").as_deref() == Ok("1") {
        reconcile_herdr_layout(cli, mission)?;
    }
    Ok(response)
}

fn resolved_capability(arg: &AccessArg) -> Result<String, String> {
    if let Some(capability) = &arg.capability {
        return Ok(capability.clone());
    }
    #[cfg(target_os = "macos")]
    {
        let bytes = security_framework::passwords::get_generic_password(
            "mawv-agent-capability",
            &format!("{}/{}", arg.mission, arg.agent),
        )
        .map_err(|_| {
            format!(
                "agent capability is not present in macOS Keychain for {}/{}",
                arg.mission, arg.agent
            )
        })?;
        String::from_utf8(bytes).map_err(|_| "Keychain capability is not UTF-8".into())
    }
    #[cfg(not(target_os = "macos"))]
    Err("--capability or MAWV_AGENT_CAPABILITY is required".into())
}

fn access_params(arg: &AccessArg) -> AgentAccess {
    AgentAccess {
        mission: arg.mission.clone(),
        agent: arg.agent.clone(),
        capability: resolved_capability(arg).ok(),
    }
}
fn checkpoint_params(arg: &AccessArg, message: &Option<String>) -> AgentCheckpoint {
    AgentCheckpoint {
        mission: arg.mission.clone(),
        agent: arg.agent.clone(),
        capability: resolved_capability(arg).ok(),
        message: message.clone(),
    }
}

fn call(cli: &Cli, request: Request) -> Result<Response, String> {
    let mut request = request;
    inject_role_credential(&mut request);
    call_transport(cli.transport, &cli.state_dir, request)
}

fn inject_role_credential(request: &mut Request) {
    let role = match request.command.as_str() {
        "view.propose" | "view.submit" | "finalize" => Some("coordinator"),
        "ops.pending" | "ops.activate" | "ops.status" | "ops.logs" | "ops.rollback"
        | "view.activate" | "view.rollback" => Some("ops"),
        "mission.auth.rotate" => request.params.get("role").and_then(|value| value.as_str()),
        _ => None,
    };
    let (Some(_role), Some(_mission)) = (
        role,
        request
            .params
            .get("mission")
            .and_then(|value| value.as_str()),
    ) else {
        return;
    };
    #[cfg(target_os = "macos")]
    if let Ok(bytes) = security_framework::passwords::get_generic_password(
        "mawv-role-credential",
        &format!("{_mission}/{_role}"),
    ) {
        if let (Ok(token), Some(params)) =
            (String::from_utf8(bytes), request.params.as_object_mut())
        {
            params.insert("_role_credential".into(), token.into());
        }
    }
}

fn store_role_credentials(_mission: &str, response: &mut Response) -> Result<(), String> {
    if !response.ok {
        return Ok(());
    }
    let Some(credentials) = response
        .result
        .as_mut()
        .and_then(|value| value.get_mut("credentials"))
        .and_then(|value| value.as_object_mut())
    else {
        return Ok(());
    };
    #[cfg(target_os = "macos")]
    for (role, token) in credentials.iter() {
        let token = token.as_str().ok_or("role credential is not a string")?;
        security_framework::passwords::set_generic_password(
            "mawv-role-credential",
            &format!("{_mission}/{role}"),
            token.as_bytes(),
        )
        .map_err(|error| format!("cannot store {role} credential in macOS Keychain: {error}"))?;
    }
    credentials.clear();
    if let Some(result) = response
        .result
        .as_mut()
        .and_then(|value| value.as_object_mut())
    {
        result.remove("credentials");
        result.insert("credentials_stored".into(), true.into());
    }
    Ok(())
}

fn call_transport(
    transport: Transport,
    state_dir: &Path,
    request: Request,
) -> Result<Response, String> {
    match transport {
        Transport::Local => {
            let service = MawvService::open(state_dir).map_err(|error| error.to_string())?;
            Ok(service.handle(request))
        }
        Transport::Orb => {
            let mut child = Command::new("orb")
                .args([
                    "-m",
                    "mawv",
                    "-u",
                    "root",
                    "mawvd",
                    "call",
                    "--socket",
                    "/run/mawv/mawvd.sock",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|error| format!("cannot start OrbStack transport: {error}"))?;
            serde_json::to_writer(child.stdin.as_mut().expect("piped stdin"), &request)
                .map_err(|error| error.to_string())?;
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"\n")
                .map_err(|error| error.to_string())?;
            drop(child.stdin.take());
            let output = child
                .wait_with_output()
                .map_err(|error| error.to_string())?;
            if !output.status.success() {
                return Err(format!(
                    "mawvd transport failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                ));
            }
            serde_json::from_slice(&output.stdout)
                .map_err(|error| format!("invalid mawvd response: {error}"))
        }
    }
}

fn serve_console(cli: &Cli, mission: &str, bind: SocketAddr) -> Result<Response, String> {
    let transport = cli.transport;
    let state_dir = cli.state_dir.clone();
    let handler: console::ApiHandler = Arc::new(move |command, params| {
        const READ_ONLY_COMMANDS: [&str; 4] = [
            "audit.snapshot",
            "audit.events",
            "audit.verify",
            "audit.export",
        ];
        if !READ_ONLY_COMMANDS.contains(&command) {
            return Err(format!("console refused non-read-only command {command:?}"));
        }
        let response = call_transport(transport, &state_dir, Request::new(command, params))?;
        if response.ok {
            Ok(response.result.unwrap_or(serde_json::Value::Null))
        } else {
            let error = response
                .error
                .ok_or_else(|| "daemon returned an empty error response".to_owned())?;
            let code = serde_json::to_string(&error.code).unwrap_or_else(|_| "\"internal\"".into());
            Err(format!("{}: {}", code.trim_matches('"'), error.message))
        }
    });
    eprintln!("MAWV 只读控制台：http://{bind}（mission: {mission}）");
    console::serve(bind, mission.to_owned(), handler)?;
    Ok(success_response(
        serde_json::json!({"status":"closed","bind":bind,"mission":mission}),
    ))
}

fn export_audit(cli: &Cli, mission: &str, output: &Path) -> Result<Response, String> {
    let response = call(
        cli,
        Request::new("audit.export", serde_json::json!({"mission": mission})),
    )?;
    if !response.ok {
        return Ok(response);
    }
    let bundle = response
        .result
        .as_ref()
        .ok_or_else(|| "audit export response has no result".to_owned())?;
    let mut bytes = serde_json::to_vec_pretty(bundle).map_err(|error| error.to_string())?;
    bytes.push(b'\n');
    let parent = output.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let temporary = tempfile::NamedTempFile::new_in(parent).map_err(|error| error.to_string())?;
    std::fs::write(temporary.path(), &bytes).map_err(|error| error.to_string())?;
    temporary
        .persist(output)
        .map_err(|error| error.error.to_string())?;
    Ok(success_response(serde_json::json!({
        "mission": mission,
        "output": output,
        "bytes": bytes.len(),
        "verification": bundle.get("verification"),
    })))
}

fn export_artifact(cli: &Cli, digest: &str, output: &Path) -> Result<Response, String> {
    let response = call(
        cli,
        Request::new("artifact.show", serde_json::json!({"digest":digest})),
    )?;
    if !response.ok {
        return Ok(response);
    }
    let result = response
        .result
        .as_ref()
        .ok_or("artifact response has no result")?;
    let encoded = result
        .get("content_base64")
        .and_then(|value| value.as_str())
        .ok_or("artifact response has no content")?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|error| error.to_string())?;
    if let Some(parent) = output.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let temporary = tempfile::NamedTempFile::new_in(output.parent().unwrap_or(Path::new(".")))
        .map_err(|error| error.to_string())?;
    std::fs::write(temporary.path(), &bytes).map_err(|error| error.to_string())?;
    temporary
        .persist(output)
        .map_err(|error| error.error.to_string())?;
    Ok(success_response(
        serde_json::json!({"digest":digest,"output":output,"bytes":bytes.len()}),
    ))
}

fn exec_agent(cli: &Cli, access: &AccessArg) -> Result<Response, String> {
    let capability = resolved_capability(access)?;
    let mut command = match cli.transport {
        Transport::Orb => {
            let mut command = Command::new("orb");
            command.args([
                "-m",
                "mawv",
                "-u",
                "root",
                "mawvd",
                "agent-shell",
                "--state-dir",
                "/var/lib/mawv",
                "--mission",
                &access.mission,
                "--agent",
                &access.agent,
            ]);
            command
        }
        Transport::Local => {
            let mut command = Command::new("mawvd");
            command
                .args(["agent-shell", "--state-dir"])
                .arg(&cli.state_dir)
                .args(["--mission", &access.mission, "--agent", &access.agent]);
            command
        }
    };
    let mut child = command
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|error| error.to_string())?;
    let mut input = child
        .stdin
        .take()
        .ok_or("agent shell has no credential input")?;
    serde_json::to_writer(&mut input, &serde_json::json!({"capability":capability}))
        .map_err(|error| error.to_string())?;
    input.write_all(b"\n").map_err(|error| error.to_string())?;
    input.flush().map_err(|error| error.to_string())?;
    thread::spawn(move || {
        let _ = io::copy(&mut io::stdin().lock(), &mut input);
    });
    let status = child.wait().map_err(|error| error.to_string())?;
    if !status.success() {
        return Err(format!("agent shell exited with {status}"));
    }
    Ok(success_response(serde_json::json!({"status":"closed"})))
}

fn benchmark_agent_attach(cli: &Cli, access: &AccessArg) -> Result<Response, String> {
    let capability = resolved_capability(access)?;
    let started = std::time::Instant::now();
    let mut command = match cli.transport {
        Transport::Orb => {
            let mut command = Command::new("orb");
            command.args([
                "-m",
                "mawv",
                "-u",
                "root",
                "mawvd",
                "agent-shell",
                "--state-dir",
                "/var/lib/mawv",
                "--mission",
                &access.mission,
                "--agent",
                &access.agent,
            ]);
            command
        }
        Transport::Local => {
            let mut command = Command::new("mawvd");
            command
                .args(["agent-shell", "--state-dir"])
                .arg(&cli.state_dir)
                .args(["--mission", &access.mission, "--agent", &access.agent]);
            command
        }
    };
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .map_err(|error| error.to_string())?;
    let mut input = child
        .stdin
        .take()
        .ok_or("agent shell has no credential input")?;
    serde_json::to_writer(&mut input, &serde_json::json!({"capability": capability}))
        .map_err(|error| error.to_string())?;
    input
        .write_all(b"\nset -e\ntest ! -e /var/lib/mawv\ntest ! -e /run/mawv/mawvd.sock\ntest -S /run/mawv/checkpoint.sock\ntest -w /workspace\nexit\n")
        .map_err(|error| error.to_string())?;
    drop(input);
    let status = child.wait().map_err(|error| error.to_string())?;
    if !status.success() {
        return Err(format!("agent shell exited with {status}"));
    }
    Ok(success_response(serde_json::json!({
        "duration_ms": started.elapsed().as_secs_f64() * 1000.0
    })))
}

fn bootstrap(
    daemon_binary: &Path,
    cpus: &str,
    memory: &str,
    disk: &str,
    btrfs_size: &str,
) -> Result<Response, String> {
    if !daemon_binary.is_file() {
        return Err(format!(
            "Linux mawvd binary {} does not exist",
            daemon_binary.display()
        ));
    }
    if btrfs_size.is_empty()
        || !btrfs_size
            .chars()
            .all(|character| character.is_ascii_digit() || "KMGTPEkmgtpe".contains(character))
    {
        return Err("--btrfs-size must be a size such as 32G".into());
    }
    let codex_version_output = Command::new("codex")
        .arg("--version")
        .output()
        .map_err(|_| "host Codex is unavailable; install Codex before bootstrap")?;
    let codex_version = String::from_utf8_lossy(&codex_version_output.stdout)
        .trim()
        .strip_prefix("codex-cli ")
        .ok_or("unexpected host Codex version output")?
        .to_owned();
    if !codex_version
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || ".-".contains(character))
    {
        return Err("host Codex version is not a safe npm version".into());
    }
    let machines = Command::new("orb")
        .args(["list", "-q"])
        .output()
        .map_err(|error| error.to_string())?;
    if !String::from_utf8_lossy(&machines.stdout)
        .lines()
        .any(|line| line == "mawv")
    {
        let status = Command::new("orb")
            .args([
                "create",
                "--isolated",
                "--cpus",
                cpus,
                "--memory",
                memory,
                "--disk",
                disk,
                "ubuntu:24.04",
                "mawv",
            ])
            .status()
            .map_err(|error| error.to_string())?;
        if !status.success() {
            return Err("failed to create OrbStack machine".into());
        }
    }
    run_status(Command::new("orb").args(["-m", "mawv", "-u", "root", "bash", "-lc", "apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y git bubblewrap btrfs-progs rsync nodejs npm sqlite3 ca-certificates && npm install -g pnpm@10.15.0"]))?;
    run_status(Command::new("orb").args([
        "-m",
        "mawv",
        "-u",
        "root",
        "npm",
        "install",
        "-g",
        &format!("@openai/codex@{codex_version}"),
    ]))?;
    let linux_codex = Command::new("orb")
        .args(["-m", "mawv", "-u", "root", "codex", "--version"])
        .output()
        .map_err(|error| error.to_string())?;
    if String::from_utf8_lossy(&linux_codex.stdout).trim() != format!("codex-cli {codex_version}") {
        return Err("Linux Codex executor version does not match the host".into());
    }
    run_status(
        Command::new("orb")
            .args(["push", "-m", "mawv"])
            .arg(daemon_binary)
            .arg("mawvd"),
    )?;
    let unit = tempfile::NamedTempFile::new().map_err(|error| error.to_string())?;
    std::fs::write(
        unit.path(),
        include_str!("../../../packaging/mawvd.service"),
    )
    .map_err(|error| error.to_string())?;
    run_status(
        Command::new("orb")
            .args(["push", "-m", "mawv"])
            .arg(unit.path())
            .arg("mawvd.service"),
    )?;
    let setup = format!(
        r#"set -eu
find /home -maxdepth 3 -name mawvd -type f -exec install -m 0755 {{}} /usr/local/bin/mawvd \;
if [ "$(stat -f -c %T /var/lib)" = btrfs ]; then
  if [ ! -e /var/lib/mawv ]; then
    btrfs subvolume create /var/lib/mawv
  fi
elif ! findmnt -n /var/lib/mawv >/dev/null 2>&1; then
  truncate -s {btrfs_size} /var/lib/mawv.btrfs
  mkfs.btrfs -f /var/lib/mawv.btrfs
  mkdir -p /var/lib/mawv
  mount -o loop,compress=zstd /var/lib/mawv.btrfs /var/lib/mawv
  grep -qF '/var/lib/mawv.btrfs /var/lib/mawv btrfs' /etc/fstab || echo '/var/lib/mawv.btrfs /var/lib/mawv btrfs loop,compress=zstd 0 0' >> /etc/fstab
fi
chmod 0700 /var/lib/mawv
find /home -maxdepth 3 -name mawvd.service -type f -exec install -m 0644 {{}} /etc/systemd/system/mawvd.service \;
systemctl daemon-reload
systemctl enable --now mawvd.service"#
    );
    run_status(Command::new("orb").args(["-m", "mawv", "-u", "root", "bash", "-lc", &setup]))?;
    Ok(success_response(
        serde_json::json!({"machine":"mawv","status":"ready","codex_executor_version":codex_version}),
    ))
}

fn run_status(command: &mut Command) -> Result<(), String> {
    let status = command.status().map_err(|error| error.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("command failed with {status}"))
    }
}

fn install_herdr(destination: &str) -> Result<Response, String> {
    let expanded = if let Some(rest) = destination.strip_prefix("~/") {
        PathBuf::from(env::var("HOME").map_err(|_| "HOME is not set")?).join(rest)
    } else {
        PathBuf::from(destination)
    };
    std::fs::create_dir_all(&expanded).map_err(|error| error.to_string())?;
    for (name, content) in [
        (
            "herdr-plugin.toml",
            include_str!("../../../plugins/herdr-mawv/herdr-plugin.toml"),
        ),
        (
            "README.md",
            include_str!("../../../plugins/herdr-mawv/README.md"),
        ),
    ] {
        std::fs::write(expanded.join(name), content).map_err(|error| error.to_string())?;
    }
    let _ = Command::new("herdr")
        .args(["plugin", "unlink", "mawv.workspace-view"])
        .output();
    let output = Command::new("herdr")
        .args(["plugin", "link"])
        .arg(&expanded)
        .output()
        .map_err(|error| {
            format!("plugin files installed, but Herdr link failed to start: {error}")
        })?;
    if !output.status.success() {
        return Err(format!(
            "plugin files installed, but Herdr rejected the manifest: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(success_response(
        serde_json::json!({"installed": expanded, "linked": true}),
    ))
}

fn required_env(name: &str) -> Result<String, String> {
    env::var(name).map_err(|_| format!("{name} is required for this Herdr action"))
}

fn dispatch_herdr_action(cli: &Cli, action: HerdrAction) -> Result<Response, String> {
    let mission = || required_env("MAWV_MISSION");
    let agent = || required_env("MAWV_AGENT");
    let capability = || env::var("MAWV_AGENT_CAPABILITY").ok();
    match action {
        HerdrAction::MissionStart => call(
            cli,
            Request::new(
                "mission.start",
                MissionStart {
                    project: required_env("MAWV_PROJECT")?,
                    name: mission()?,
                    baseline: env::var("MAWV_BASELINE").unwrap_or_else(|_| "HEAD".into()),
                },
            ),
        ),
        HerdrAction::AgentCreate => call(
            cli,
            Request::new(
                "agent.create",
                AgentCreate {
                    mission: mission()?,
                    name: agent()?,
                    scopes: required_env("MAWV_SCOPE")?
                        .split(',')
                        .map(|value| value.trim().to_owned())
                        .filter(|value| !value.is_empty())
                        .collect(),
                    runtime: env::var("MAWV_AGENT_RUNTIME").ok(),
                },
            ),
        ),
        HerdrAction::Checkpoint => call(
            cli,
            Request::new(
                "agent.checkpoint",
                AgentCheckpoint {
                    mission: mission()?,
                    agent: agent()?,
                    capability: capability(),
                    message: env::var("MAWV_CHECKPOINT_MESSAGE").ok(),
                },
            ),
        ),
        HerdrAction::Refresh => call(
            cli,
            Request::new(
                "agent.refresh",
                AgentCheckpoint {
                    mission: mission()?,
                    agent: agent()?,
                    capability: capability(),
                    message: Some("Herdr refresh checkpoint".into()),
                },
            ),
        ),
        HerdrAction::Status => sync_herdr(cli, &mission()?),
        HerdrAction::Finalize => call(
            cli,
            Request::new(
                "finalize",
                MissionSelector {
                    mission: mission()?,
                },
            ),
        ),
        HerdrAction::ComposeActivate => {
            let proposal = call(
                cli,
                Request::new(
                    "view.propose",
                    ViewPropose {
                        mission: mission()?,
                        parent_view: env::var("MAWV_PARENT_VIEW").ok(),
                        agent: agent()?,
                    },
                ),
            )?;
            if !proposal.ok {
                return Ok(proposal);
            }
            let view = proposal
                .result
                .as_ref()
                .and_then(|value| value.get("id"))
                .and_then(|value| value.as_str())
                .ok_or("proposal response did not contain a view id")?
                .to_owned();
            call(
                cli,
                Request::new(
                    "view.activate",
                    ViewActivate {
                        mission: mission()?,
                        view,
                    },
                ),
            )
        }
    }
}

fn sync_herdr(cli: &Cli, mission: &str) -> Result<Response, String> {
    let response = call(
        cli,
        Request::new(
            "mission.status",
            MissionSelector {
                mission: mission.into(),
            },
        ),
    )?;
    if !response.ok {
        return Ok(response);
    }
    let result = response
        .result
        .as_ref()
        .ok_or("mission status has no result")?;
    let mission_value = result.get("mission").ok_or("mission status is malformed")?;
    let view = mission_value
        .get("active_view")
        .and_then(|value| value.as_str())
        .unwrap_or("none");
    let gate = if mission_value
        .get("green_view")
        .and_then(|value| value.as_str())
        .is_some()
    {
        "green"
    } else {
        "pending"
    };
    if let Ok(workspace) = env::var("HERDR_WORKSPACE_ID") {
        let status = Command::new("herdr")
            .args([
                "workspace",
                "report-metadata",
                &workspace,
                "--source",
                "plugin:mawv.workspace-view",
                "--token",
                &format!("mawv_mission={mission}"),
                "--token",
                &format!("mawv_view={view}"),
                "--token",
                &format!("mawv_gate={gate}"),
            ])
            .status()
            .map_err(|error| error.to_string())?;
        if !status.success() {
            return Err("Herdr rejected workspace metadata".into());
        }
    }
    Ok(response)
}

fn run_herdr_pane(cli: &Cli, role: HerdrPane) -> Result<Response, String> {
    let mission = required_env("MAWV_MISSION")?;
    let role_name = match role {
        HerdrPane::Coordinator => "coordinator",
        HerdrPane::Ops => "ops",
        HerdrPane::Agent => "agent",
        HerdrPane::Runtime => "runtime",
    };
    let mut metadata = vec![format!("mawv_role={role_name}")];
    let pane_agent = if matches!(role, HerdrPane::Agent) {
        let agent_name = required_env("MAWV_AGENT")?;
        let status = call(
            cli,
            Request::new(
                "mission.status",
                MissionSelector {
                    mission: mission.clone(),
                },
            ),
        )?;
        if !status.ok {
            return Ok(status);
        }
        let agent = status
            .result
            .as_ref()
            .and_then(|value| value.get("agents"))
            .and_then(|value| value.as_array())
            .and_then(|agents| {
                agents.iter().find(|candidate| {
                    candidate.get("name").and_then(|value| value.as_str())
                        == Some(agent_name.as_str())
                })
            })
            .ok_or_else(|| format!("agent {agent_name:?} is not part of mission {mission:?}"))?;
        let branch = agent
            .get("branch")
            .and_then(|value| value.as_str())
            .ok_or("agent status has no branch")?;
        let scope = agent
            .get("scopes")
            .and_then(|value| value.as_array())
            .ok_or("agent status has no scopes")?
            .iter()
            .filter_map(|value| value.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let checkpoint = agent
            .get("checkpoint")
            .and_then(|value| value.as_str())
            .unwrap_or("none");
        metadata.extend([
            format!("mawv_branch={branch}"),
            format!("mawv_scope={scope}"),
            format!("mawv_checkpoint={checkpoint}"),
        ]);
        Some(agent_name)
    } else {
        None
    };
    if let Ok(pane) = env::var("HERDR_PANE_ID") {
        let mut command = Command::new("herdr");
        command.args([
            "pane",
            "report-metadata",
            &pane,
            "--source",
            "plugin:mawv.workspace-view",
        ]);
        for token in &metadata {
            command.args(["--token", token]);
        }
        let _ = command.status();
    }
    match role {
        HerdrPane::Coordinator => {
            attach_host_role(cli, &mission, ControlRole::Coordinator, HostRuntime::Codex)
        }
        HerdrPane::Ops => attach_host_role(cli, &mission, ControlRole::Ops, HostRuntime::Codex),
        HerdrPane::Agent => {
            let access = AccessArg {
                mission,
                agent: pane_agent.expect("agent pane resolved its agent"),
                capability: env::var("MAWV_AGENT_CAPABILITY").ok(),
            };
            exec_agent(cli, &access)
        }
        HerdrPane::Runtime => {
            let response = call(
                cli,
                Request::new("mission.status", MissionSelector { mission }),
            )?;
            if !response.ok {
                return Ok(response);
            }
            let mission_id = response
                .result
                .as_ref()
                .and_then(|value| value.get("mission"))
                .and_then(|value| value.get("id"))
                .and_then(|value| value.as_str())
                .ok_or("mission status has no id")?;
            let log = format!("/var/lib/mawv/runtime/{mission_id}/runtime.log");
            let status = match cli.transport {
                Transport::Orb => Command::new("orb")
                    .args(["-m", "mawv", "tail", "-n", "+1", "-F", &log])
                    .status(),
                Transport::Local => Command::new("tail")
                    .args(["-n", "+1", "-F"])
                    .arg(
                        cli.state_dir
                            .join("runtime")
                            .join(mission_id)
                            .join("runtime.log"),
                    )
                    .status(),
            }
            .map_err(|error| error.to_string())?;
            if status.success() {
                Ok(success_response(serde_json::json!({"status":"closed"})))
            } else {
                Err(format!("runtime log pane exited with {status}"))
            }
        }
    }
}

fn success_response(value: impl Serialize) -> Response {
    Response::success("local".into(), value)
}
fn print_response(response: &Response, json: bool) {
    if json {
        println!("{}", serde_json::to_string(response).unwrap());
    } else if response.ok {
        println!(
            "{}",
            serde_json::to_string_pretty(
                response.result.as_ref().unwrap_or(&serde_json::Value::Null)
            )
            .unwrap()
        );
    } else {
        let error = response.error.as_ref().unwrap();
        eprintln!(
            "{}: {}",
            serde_json::to_string(&error.code)
                .unwrap()
                .trim_matches('"'),
            error.message
        );
        if let Some(details) = &error.details {
            eprintln!("{}", serde_json::to_string_pretty(details).unwrap());
        }
        std::process::exit(2);
    }
}
