use std::env;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use paj::bridge::{BridgeClient, BridgeEvent, EditorRequest, bridge_is_available};
use paj::project::Project;
use paj::registry::{
    MAX_PAGE_MESSAGES, Message, MessageKind, MessageOptions, Registration, Registry, Session,
};
use paj::subagent::{SpawnOptions, SpawnRecord, SpawnStore};
use serde::Serialize;
use uuid::Uuid;

#[derive(Debug, Parser)]
#[command(
    version,
    about = "Local session discovery, messaging, and editor bridge for Pi coding agents"
)]
struct Cli {
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Register, inspect, and remove Pi sessions.
    Session {
        #[command(subcommand)]
        command: SessionCommands,
    },
    /// Send and acknowledge messages between live agents.
    Message {
        #[command(subcommand)]
        command: MessageCommands,
    },
    /// Inspect and prompt a Pi session's editor bridge.
    Bridge {
        #[command(subcommand)]
        command: BridgeCommands,
    },
    /// Resolve an exact project reference using configured search roots.
    Project {
        #[command(subcommand)]
        command: ProjectCommands,
    },
    /// Manage private tmux subagent spawn records.
    Subagent {
        #[command(subcommand)]
        command: SubagentCommands,
    },
    /// Remove stale sessions and orphaned owned tmux subagents.
    Gc {
        #[arg(long, default_value_t = 60)]
        stale_after: u64,
    },
}

#[derive(Debug, Subcommand)]
enum ProjectCommands {
    /// Resolve a project name, relative suffix, or direct path without guessing.
    Resolve { reference: String },
}

#[derive(Debug, Subcommand)]
enum SubagentCommands {
    /// Create a spawn record before launching tmux.
    Create {
        #[arg(long)]
        parent_pi_session_id: String,
        #[arg(long)]
        parent_task_id: Option<String>,
        #[arg(long)]
        parent_pid: u32,
        #[arg(long)]
        cwd: PathBuf,
        #[arg(long)]
        project_root: PathBuf,
        #[arg(long)]
        task_file: PathBuf,
        #[arg(long)]
        model: Option<String>,
    },
    /// Persist a task's first result and deliver it exactly once to the owner parent.
    Complete {
        spawn_id: Uuid,
        #[arg(long)]
        from: Uuid,
        #[arg(long)]
        task_id: String,
        #[arg(long)]
        text: String,
    },
    /// Assign explicit new work to a completed child.
    Assign {
        spawn_id: Uuid,
        #[arg(long)]
        from: Uuid,
        #[arg(long)]
        task_file: PathBuf,
    },
    /// Bind a registered child Pi/Paj identity to its spawn record.
    Bind {
        spawn_id: Uuid,
        #[arg(long)]
        child_pi_session_id: String,
        #[arg(long)]
        child_paj_session_id: Uuid,
        #[arg(long)]
        name: String,
    },
    /// List active spawn records, optionally scoped to a stable parent Pi ID.
    List {
        #[arg(long)]
        parent_pi_session_id: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Retry pending durable result and assignment delivery.
    Flush { spawn_id: Uuid },
    /// Show a spawn record.
    Show { spawn_id: Uuid },
    /// Remove a spawn record after its tmux session has stopped.
    Remove { spawn_id: Uuid },
}

#[derive(Debug, Subcommand)]
enum SessionCommands {
    /// Register a process as a Pi session in the current project.
    Register {
        #[arg(long)]
        pid: u32,
        #[arg(long)]
        pi_session_id: Option<String>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, default_value = "primary")]
        role: String,
        #[arg(long)]
        parent_pi_session_id: Option<String>,
        #[arg(long)]
        task: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// Refresh a registered session's liveness timestamp.
    Heartbeat { id: Uuid },
    /// Change a registered session's agent name.
    Rename { id: Uuid, name: String },
    /// Change whether a registered session is idle or busy.
    Status {
        id: Uuid,
        #[arg(value_parser = ["idle", "busy"])]
        status: String,
    },
    /// Update the full provider/model ID advertised by a live session.
    Model { id: Uuid, model: String },
    /// Advertise or revoke live Captain observation capability (same-user runtime API).
    CaptainInspection {
        id: Uuid,
        #[arg(long)]
        pid: u32,
        #[arg(long)]
        pi_session_id: String,
        #[arg(long, action = clap::ArgAction::Set)]
        enabled: bool,
    },
    /// Remove a session and its pending messages from the registry.
    Unregister { id: Uuid },
    /// List live sessions in the current project or all projects.
    List {
        #[arg(long)]
        all: bool,
        /// Include registered socket paths even without a socket node (for Paj inspection).
        #[arg(long, hide = true)]
        registered_bridge_paths: bool,
    },
    /// Show all metadata for a registered session.
    Show { id: Uuid },
}

#[derive(Debug, Subcommand)]
enum MessageCommands {
    /// Queue a message by name, Paj ID prefix, or exact Pi session ID.
    Send {
        recipient: String,
        #[arg(long)]
        from: Uuid,
        #[arg(long)]
        text: String,
        #[arg(long, value_enum, default_value = "request")]
        kind: MessageKind,
        #[arg(long)]
        task_id: Option<String>,
        #[arg(long)]
        in_reply_to: Option<Uuid>,
        #[arg(long)]
        supersedes: Option<Uuid>,
    },
    /// List messages awaiting acknowledgement by a session.
    Pending { session: Uuid },
    /// Inspect acknowledged and superseded messages retained in the archive.
    History { session: Uuid },
    /// Read a bounded page of received messages without acknowledging them.
    Read {
        session: Uuid,
        #[arg(long)]
        after: Option<String>,
        #[arg(long, default_value_t = MAX_PAGE_MESSAGES, value_parser = clap::value_parser!(u16).range(1..=i64::from(MAX_PAGE_MESSAGES)))]
        limit: u16,
    },
    /// Read one message by exact recipient and message UUIDs (always JSON).
    Get { recipient: Uuid, message: Uuid },
    /// Acknowledge and archive a pending message.
    Ack { session: Uuid, message: Uuid },
}

#[derive(Debug, Subcommand)]
enum BridgeCommands {
    /// Check whether a session advertises a reachable bridge socket.
    Status { session: String },
    /// Send a structured editor request and stream bridge events until completion.
    Request {
        session: String,
        #[arg(long, conflicts_with = "request_stdin")]
        request_file: Option<PathBuf>,
        #[arg(long, conflicts_with = "request_file")]
        request_stdin: bool,
        #[arg(long, default_value_t = 300)]
        timeout: u64,
    },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct BridgeStatus {
    session_id: Uuid,
    session_name: String,
    socket: Option<PathBuf>,
    available: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Session { command } => {
            run_session_command(&Registry::from_environment()?, command, cli.json)
        }
        Commands::Message { command } => {
            let registry = if matches!(
                command,
                MessageCommands::Read { .. } | MessageCommands::Get { .. }
            ) {
                Registry::read_only_from_environment()?
            } else {
                Registry::from_environment()?
            };
            run_message_command(&registry, command, cli.json)
        }
        Commands::Bridge { command } => {
            run_bridge_command(&Registry::from_environment()?, command, cli.json)
        }
        Commands::Project { command } => run_project_command(command, cli.json),
        Commands::Subagent { command } => run_subagent_command(command, cli.json),
        Commands::Gc { stale_after } => {
            let removed = Registry::from_environment()?.gc(Duration::from_secs(stale_after))?;
            let orphaned = SpawnStore::from_environment()?.gc()?;
            if cli.json {
                print_json(&serde_json::json!({ "sessions": removed, "subagents": orphaned }))
            } else {
                println!(
                    "Removed {} stale session(s) and {} orphaned subagent(s)",
                    removed.len(),
                    orphaned.len()
                );
                Ok(())
            }
        }
    }
}

fn run_project_command(command: ProjectCommands, json: bool) -> Result<()> {
    match command {
        ProjectCommands::Resolve { reference } => {
            let project = Project::resolve(&reference)?;
            if json {
                print_json(&project)
            } else {
                println!("{}", project.root.display());
                Ok(())
            }
        }
    }
}

fn run_subagent_command(command: SubagentCommands, json: bool) -> Result<()> {
    let store = SpawnStore::from_environment()?;
    let record = match command {
        SubagentCommands::Create {
            parent_pi_session_id,
            parent_task_id,
            parent_pid,
            cwd,
            project_root,
            task_file,
            model,
        } => {
            let task = std::fs::read_to_string(task_file)?;
            Some(store.create_with_options(
                parent_pi_session_id,
                parent_pid,
                cwd.canonicalize()?,
                project_root.canonicalize()?,
                task,
                SpawnOptions {
                    requested_model: model,
                    parent_task_id,
                },
            )?)
        }
        SubagentCommands::Bind {
            spawn_id,
            child_pi_session_id,
            child_paj_session_id,
            name,
        } => Some(store.bind(spawn_id, child_pi_session_id, child_paj_session_id, name)?),
        SubagentCommands::Complete {
            spawn_id,
            from,
            task_id,
            text,
        } => Some(store.complete(spawn_id, from, &task_id, text)?),
        SubagentCommands::Assign {
            spawn_id,
            from,
            task_file,
        } => Some(store.assign(spawn_id, from, std::fs::read_to_string(task_file)?)?),
        SubagentCommands::Flush { spawn_id } => Some(store.flush(spawn_id)?),
        SubagentCommands::Show { spawn_id } => Some(store.show(spawn_id)?),
        SubagentCommands::Remove { spawn_id } => Some(store.remove(spawn_id)?),
        SubagentCommands::List {
            parent_pi_session_id,
            all,
        } => {
            let environment_parent = env::var("PAJ_PI_SESSION_ID").ok();
            let parent = if all {
                None
            } else {
                Some(parent_pi_session_id.as_deref().or(environment_parent.as_deref()).ok_or_else(|| anyhow::anyhow!("--parent-pi-session-id is required outside a Paj-enabled Pi session"))?)
            };
            let records = store.list(parent, true)?;
            return print_spawn_records(&records, json);
        }
    };
    if json {
        print_json(&record.expect("record command returns a record"))
    } else {
        println!(
            "{}",
            record.expect("record command returns a record").spawn_id
        );
        Ok(())
    }
}

fn run_session_command(registry: &Registry, command: SessionCommands, json: bool) -> Result<()> {
    match command {
        SessionCommands::Register {
            pid,
            pi_session_id,
            name,
            role,
            parent_pi_session_id,
            task,
            model,
            cwd,
        } => {
            let cwd = cwd.map_or_else(env::current_dir, Ok)?;
            let project = Project::discover(&cwd)?;
            let registration = Registration {
                pid,
                pi_session_id,
                name,
                role,
                parent_pi_session_id,
                task,
                branch: git_branch(&project.root),
                cwd: cwd
                    .canonicalize()
                    .context("failed to resolve working directory")?,
            };
            let session = registry.register_with_model(&project, registration, model)?;
            if json {
                print_json(&session)
            } else {
                println!("{}\t{}", session.id, session.name);
                Ok(())
            }
        }
        SessionCommands::Heartbeat { id } => {
            let session = registry.heartbeat(id)?;
            if json { print_json(&session) } else { Ok(()) }
        }
        SessionCommands::Rename { id, name } => {
            let session = registry.rename(id, name)?;
            if json {
                print_json(&session)
            } else {
                println!("{}", session.name);
                Ok(())
            }
        }
        SessionCommands::Status { id, status } => {
            let session = registry.set_status(id, status)?;
            if json {
                print_json(&session)
            } else {
                println!("{}", session.status);
                Ok(())
            }
        }
        SessionCommands::Model { id, model } => {
            let session = registry.set_model(id, model)?;
            if json { print_json(&session) } else { Ok(()) }
        }
        SessionCommands::CaptainInspection {
            id,
            pid,
            pi_session_id,
            enabled,
        } => {
            let session = registry.set_captain_inspection(id, pid, &pi_session_id, enabled)?;
            if json { print_json(&session) } else { Ok(()) }
        }
        SessionCommands::Unregister { id } => {
            let session = registry.unregister(id)?;
            if json { print_json(&session) } else { Ok(()) }
        }
        SessionCommands::List {
            all,
            registered_bridge_paths,
        } => {
            let project = if all {
                None
            } else {
                Some(Project::discover(&env::current_dir()?)?)
            };
            let mut sessions = registry.list_live(
                project.as_ref().map(|project| project.id.as_str()),
                Duration::from_secs(60),
            )?;
            if json && !registered_bridge_paths {
                for session in &mut sessions {
                    if !bridge_is_available(session) {
                        session.bridge_socket = None;
                    }
                }
            }
            print_sessions(&sessions, json, "No sessions found")
        }
        SessionCommands::Show { id } => {
            let session = registry.show(id)?;
            if json {
                print_json(&session)
            } else {
                print_session(&session);
                Ok(())
            }
        }
    }
}

fn run_message_command(registry: &Registry, command: MessageCommands, json: bool) -> Result<()> {
    match command {
        MessageCommands::Send {
            recipient,
            from,
            text,
            kind,
            task_id,
            in_reply_to,
            supersedes,
        } => {
            let message = registry.send_message_with_options(
                from,
                &recipient,
                text,
                MessageOptions {
                    kind,
                    task_id,
                    in_reply_to,
                    supersedes,
                },
            )?;
            if json {
                print_json(&message)
            } else {
                println!("{}", message.id);
                Ok(())
            }
        }
        MessageCommands::Pending { session } => {
            let messages = registry.pending_messages(session)?;
            if json {
                print_json(&messages)
            } else {
                print_messages(&messages);
                Ok(())
            }
        }
        MessageCommands::History { session } => {
            let messages = registry.message_history(session)?;
            if json {
                print_json(&messages)
            } else {
                print_messages(&messages);
                Ok(())
            }
        }
        MessageCommands::Read {
            session,
            after,
            limit,
        } => {
            let page = registry.read_message_page(session, after.as_deref(), limit)?;
            println!("{}", serde_json::to_string(&page)?);
            Ok(())
        }
        MessageCommands::Get { recipient, message } => {
            const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

            #[derive(Serialize)]
            #[serde(tag = "status", rename_all = "kebab-case")]
            enum Lookup<'a> {
                Ok { message: &'a Message },
                NotFound,
            }

            let result = registry.get_message(recipient, message)?;
            let response = serde_json::to_string(&match result.as_ref() {
                Some(message) => Lookup::Ok { message },
                None => Lookup::NotFound,
            })?;
            anyhow::ensure!(
                response.len() < MAX_RESPONSE_BYTES,
                "message {message} exceeds the lookup response limit"
            );
            println!("{response}");
            Ok(())
        }
        MessageCommands::Ack { session, message } => {
            registry.acknowledge_message(session, message)?;
            Ok(())
        }
    }
}

fn run_bridge_command(registry: &Registry, command: BridgeCommands, json: bool) -> Result<()> {
    match command {
        BridgeCommands::Status { session } => {
            let session = registry.resolve_live_session(&session)?;
            let status = BridgeStatus {
                session_id: session.id,
                session_name: session.name.clone(),
                socket: session.bridge_socket.clone(),
                available: bridge_is_available(&session),
            };
            if json {
                print_json(&status)
            } else {
                println!(
                    "{}\t{}\t{}",
                    status.session_name,
                    if status.available {
                        "available"
                    } else {
                        "unavailable"
                    },
                    status
                        .socket
                        .as_deref()
                        .map_or_else(|| "-".to_owned(), |path| path.display().to_string())
                );
                Ok(())
            }
        }
        BridgeCommands::Request {
            session,
            request_file,
            request_stdin,
            timeout,
        } => {
            let session = registry.resolve_live_session(&session)?;
            let request = read_request(request_file, request_stdin, io::stdin().lock())?;
            let client = BridgeClient::new(Duration::from_secs(timeout));
            let mut received_delta = false;
            client.request(&session, &request, |event| {
                if json {
                    println!(
                        "{}",
                        serde_json::to_string(event).expect("bridge events should serialize")
                    );
                    return;
                }
                match event {
                    BridgeEvent::Delta { text, .. } => {
                        received_delta = true;
                        print!("{text}");
                        let _ = io::stdout().flush();
                    }
                    BridgeEvent::Complete { text, .. } => {
                        if received_delta {
                            println!();
                        } else {
                            println!("{text}");
                        }
                    }
                    BridgeEvent::Accepted { .. } | BridgeEvent::Error { .. } => {}
                }
            })?;
            Ok(())
        }
    }
}

fn read_request(
    request_file: Option<PathBuf>,
    request_stdin: bool,
    mut stdin: impl Read,
) -> Result<EditorRequest> {
    let encoded = match (request_file, request_stdin) {
        (Some(path), false) => std::fs::read_to_string(path)?,
        (None, true) => {
            let mut encoded = String::new();
            stdin.read_to_string(&mut encoded)?;
            encoded
        }
        (None, false) => {
            return Err(anyhow::anyhow!(
                "--request-file or --request-stdin is required"
            ));
        }
        _ => unreachable!("clap prevents conflicting request sources"),
    };
    Ok(serde_json::from_str(&encoded)?)
}

fn git_branch(root: &Path) -> Option<String> {
    let output = Command::new("git")
        .args(["branch", "--show-current"])
        .current_dir(root)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let branch = String::from_utf8(output.stdout).ok()?;
    let branch = branch.trim();
    (!branch.is_empty()).then(|| branch.to_owned())
}

fn print_sessions(sessions: &[Session], json: bool, empty_message: &str) -> Result<()> {
    if json {
        return print_json(sessions);
    }
    if sessions.is_empty() {
        println!("{empty_message}");
        return Ok(());
    }

    for session in sessions {
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}",
            session.id,
            session.name,
            session.role,
            session.status,
            session.parent_pi_session_id.as_deref().unwrap_or("-"),
            session.branch.as_deref().unwrap_or("-"),
            session.project_root.display()
        );
    }
    Ok(())
}

fn print_spawn_records(records: &[SpawnRecord], json: bool) -> Result<()> {
    if json {
        return print_json(records);
    }
    for record in records {
        println!(
            "{}\t{}\t{}\t{}\ttmux -L paj attach-session -t ={}",
            record.spawn_id,
            record.name,
            record.project_root.display(),
            record.task.lines().next().unwrap_or(""),
            record.tmux_name
        );
    }
    Ok(())
}

fn print_messages(messages: &[Message]) {
    for message in messages {
        println!("{}\t{}\t{}", message.id, message.from.name, message.text);
    }
}

fn print_session(session: &Session) {
    println!("id: {}", session.id);
    println!("name: {}", session.name);
    println!("pid: {}", session.pid);
    println!(
        "pi session: {}",
        session.pi_session_id.as_deref().unwrap_or("-")
    );
    println!("project: {}", session.project_root.display());
    println!("cwd: {}", session.cwd.display());
    println!("branch: {}", session.branch.as_deref().unwrap_or("-"));
    println!("role: {}", session.role);
    println!(
        "parent Pi session: {}",
        session.parent_pi_session_id.as_deref().unwrap_or("-")
    );
    println!("status: {}", session.status);
    println!("task: {}", session.task.as_deref().unwrap_or("-"));
}

fn print_json(value: &(impl Serialize + ?Sized)) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use clap::Parser;

    use paj::bridge::EditorRequest;

    use super::{Cli, read_request};

    #[test]
    fn request_can_be_read_from_stdin() {
        let request = read_request(
            None,
            true,
            Cursor::new(r#"{"kind":"followup","question":"Why?"}"#),
        )
        .expect("stdin request should be read");

        assert!(matches!(
            request,
            EditorRequest::Followup { question } if question == "Why?"
        ));
    }

    #[test]
    fn accepted_action_request_uses_camel_case_action_id() {
        let action_id = uuid::Uuid::now_v7();
        let encoded = format!(r#"{{"kind":"acceptAction","actionId":"{action_id}"}}"#,);
        let request = read_request(None, true, Cursor::new(encoded))
            .expect("accepted action request should parse");

        assert!(matches!(
            request,
            EditorRequest::AcceptAction { action_id: parsed } if parsed == action_id
        ));
    }

    #[test]
    fn clap_rejects_multiple_request_sources() {
        let result = Cli::try_parse_from([
            "paj",
            "bridge",
            "request",
            "primary",
            "--request-file",
            "request.json",
            "--request-stdin",
        ]);

        assert!(result.is_err());
    }
}
