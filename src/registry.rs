use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, SystemTimeError, UNIX_EPOCH};

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::project::{Project, git_branch};
use crate::subagent::{SpawnStore, TaskState};

mod message_read;
pub use message_read::{MAX_PAGE_BYTES, MAX_PAGE_MESSAGES, MessageGap, MessagePage};

const INBOX_DIRECTORY: &str = "inbox";
const ARCHIVE_DIRECTORY: &str = "archive";
const LOCK_FILE: &str = ".lock";
const METADATA_FILE: &str = "metadata.json";
const VALID_SESSION_STATUSES: [&str; 2] = ["idle", "busy"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub id: Uuid,
    pub name: String,
    pub pid: u32,
    pub pi_session_id: Option<String>,
    pub project_id: String,
    pub project_root: PathBuf,
    pub cwd: PathBuf,
    pub branch: Option<String>,
    pub role: String,
    #[serde(default)]
    pub parent_pi_session_id: Option<String>,
    pub task: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bridge_socket: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captain_inspection: Option<Uuid>,
    pub started_at_ms: u64,
    pub last_heartbeat_ms: u64,
}

#[derive(Debug, Clone)]
pub struct Registration {
    pub pid: u32,
    pub pi_session_id: Option<String>,
    pub name: Option<String>,
    pub role: String,
    pub parent_pi_session_id: Option<String>,
    pub task: Option<String>,
    pub cwd: PathBuf,
    pub branch: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageSender {
    pub id: Uuid,
    pub name: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum MessageKind {
    #[default]
    Request,
    Question,
    Answer,
    Update,
    Result,
}

impl MessageKind {
    fn is_terminal(self) -> bool {
        matches!(self, Self::Update | Self::Result)
    }
}

#[derive(Debug, Clone, Default)]
pub struct MessageOptions {
    pub kind: MessageKind,
    pub task_id: Option<String>,
    pub in_reply_to: Option<Uuid>,
    pub supersedes: Option<Uuid>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    pub id: Uuid,
    pub from: MessageSender,
    pub to: Uuid,
    pub text: String,
    pub created_at_ms: u64,
    #[serde(default)]
    pub kind: MessageKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipient_task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<Uuid>,
}

#[derive(Debug)]
pub struct Registry {
    root: PathBuf,
}

impl Registry {
    pub fn from_environment() -> Result<Self, RegistryError> {
        Self::new(Self::runtime_root()?)
    }

    pub fn read_only_from_environment() -> Result<Self, RegistryError> {
        Ok(Self {
            root: Self::runtime_root()?,
        })
    }

    fn runtime_root() -> Result<PathBuf, RegistryError> {
        if let Some(root) = env::var_os("PAJ_RUNTIME_DIR") {
            return Ok(PathBuf::from(root));
        }
        let runtime =
            env::var_os("XDG_RUNTIME_DIR").ok_or(RegistryError::MissingRuntimeDirectory)?;
        Ok(PathBuf::from(runtime).join("paj"))
    }

    pub fn new(root: PathBuf) -> Result<Self, RegistryError> {
        fs::create_dir_all(root.join("projects"))?;
        set_private_directory_permissions(&root)?;
        Ok(Self { root })
    }

    pub fn register(
        &self,
        project: &Project,
        registration: Registration,
    ) -> Result<Session, RegistryError> {
        self.register_with_model(project, registration, None)
    }

    pub fn register_with_model(
        &self,
        project: &Project,
        registration: Registration,
        model: Option<String>,
    ) -> Result<Session, RegistryError> {
        if let Some(model) = &model {
            validate_model(model)?;
        }
        let id = Uuid::now_v7();
        let now = now_ms()?;
        let simple_id = id.simple().to_string();
        let short_id = &simple_id[simple_id.len() - 8..];
        let session = Session {
            id,
            name: registration
                .name
                .unwrap_or_else(|| format!("agent-{short_id}")),
            pid: registration.pid,
            pi_session_id: registration.pi_session_id,
            project_id: project.id.clone(),
            project_root: project.root.clone(),
            cwd: registration.cwd,
            branch: registration.branch,
            role: registration.role,
            parent_pi_session_id: registration.parent_pi_session_id,
            task: registration.task,
            model,
            status: "idle".to_owned(),
            bridge_socket: None,
            captain_inspection: None,
            started_at_ms: now,
            last_heartbeat_ms: now,
        };
        let _protocol = lock_protocol(&self.root)?;
        let session_dir = self.session_dir(&session.project_id, session.id);
        let mut session = session;
        session.bridge_socket = editor_socket_path(&session_dir);
        fs::create_dir_all(&session_dir)?;
        let lock = create_lock(&session_dir)?;
        lock.lock_exclusive()?;
        self.initialize_message_index(session.id, &session.project_id)?;
        write_json_atomically(&session_dir.join(METADATA_FILE), &session)?;

        Ok(session)
    }

    pub fn heartbeat(&self, id: Uuid) -> Result<Session, RegistryError> {
        let session_dir = self.find_session_dir(id)?;
        let lock = open_lock(&session_dir)?;
        lock.lock_exclusive()?;
        let mut session = read_session(&session_dir)?;
        if let Ok(branch) = git_branch(&session.project_root) {
            session.branch = branch;
        }
        session.last_heartbeat_ms = now_ms()?;
        write_json_atomically(&session_dir.join(METADATA_FILE), &session)?;
        Ok(session)
    }

    pub fn rename(&self, id: Uuid, name: String) -> Result<Session, RegistryError> {
        if name.trim().is_empty() {
            return Err(RegistryError::InvalidAgentName);
        }
        let session_dir = self.find_session_dir(id)?;
        let lock = open_lock(&session_dir)?;
        lock.lock_exclusive()?;
        let mut session = read_session(&session_dir)?;
        session.name = name;
        write_json_atomically(&session_dir.join(METADATA_FILE), &session)?;
        Ok(session)
    }

    pub fn set_status(&self, id: Uuid, status: String) -> Result<Session, RegistryError> {
        if !VALID_SESSION_STATUSES.contains(&status.as_str()) {
            return Err(RegistryError::InvalidSessionStatus(status));
        }
        let session_dir = self.find_session_dir(id)?;
        let lock = open_lock(&session_dir)?;
        lock.lock_exclusive()?;
        let mut session = read_session(&session_dir)?;
        session.status = status;
        write_json_atomically(&session_dir.join(METADATA_FILE), &session)?;
        Ok(session)
    }

    pub fn set_model(&self, id: Uuid, model: String) -> Result<Session, RegistryError> {
        validate_model(&model)?;
        let session_dir = self.find_session_dir(id)?;
        let lock = open_lock(&session_dir)?;
        lock.lock_exclusive()?;
        let mut session = read_session(&session_dir)?;
        session.model = Some(model);
        write_json_atomically(&session_dir.join(METADATA_FILE), &session)?;
        Ok(session)
    }

    pub fn set_captain_inspection(
        &self,
        id: Uuid,
        pid: u32,
        pi_session_id: &str,
        enabled: bool,
    ) -> Result<Session, RegistryError> {
        let session_dir = self.find_session_dir(id)?;
        let lock = open_lock(&session_dir)?;
        lock.lock_exclusive()?;
        let mut session = read_session(&session_dir)?;
        if session.pid != pid
            || session.pi_session_id.as_deref() != Some(pi_session_id)
            || session.role != "primary"
            || session.parent_pi_session_id.is_some()
            || session_is_stale(&session, now_ms()?, 60_000)
        {
            return Err(RegistryError::Protocol(
                "invalid live Captain identity".into(),
            ));
        }
        session.captain_inspection = enabled.then(Uuid::now_v7);
        write_json_atomically(&session_dir.join(METADATA_FILE), &session)?;
        Ok(session)
    }

    pub fn unregister(&self, id: Uuid) -> Result<Session, RegistryError> {
        let _protocol = lock_protocol(&self.root)?;
        let session_dir = self.find_session_dir(id)?;
        let lock = open_lock(&session_dir)?;
        lock.lock_exclusive()?;
        let session = read_session(&session_dir)?;
        self.archive_and_remove_session(id, &session_dir)?;
        Ok(session)
    }

    pub fn show(&self, id: Uuid) -> Result<Session, RegistryError> {
        let session_dir = self.find_session_dir(id)?;
        let lock = open_lock(&session_dir)?;
        lock.lock_shared()?;
        read_session(&session_dir)
    }

    pub fn list(&self, project_id: Option<&str>) -> Result<Vec<Session>, RegistryError> {
        let mut sessions = Vec::new();
        let projects_dir = self.root.join("projects");
        for project_entry in fs::read_dir(projects_dir)? {
            let project_entry = project_entry?;
            if !project_entry.file_type()?.is_dir() {
                continue;
            }
            if project_id.is_some_and(|id| project_entry.file_name() != id) {
                continue;
            }

            let sessions_dir = project_entry.path().join("sessions");
            let Ok(entries) = fs::read_dir(sessions_dir) else {
                continue;
            };
            for entry in entries {
                let entry = entry?;
                if !entry.file_type()?.is_dir() {
                    continue;
                }
                let lock = match open_lock(&entry.path()) {
                    Ok(lock) => lock,
                    Err(RegistryError::Io(source))
                        if source.kind() == std::io::ErrorKind::NotFound =>
                    {
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                lock.lock_shared()?;
                match read_session(&entry.path()) {
                    Ok(session) => sessions.push(session),
                    Err(RegistryError::ReadMetadata { source, .. })
                        if source.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
        }
        sessions.sort_by_key(|session| session.started_at_ms);
        Ok(sessions)
    }

    pub fn list_live(
        &self,
        project_id: Option<&str>,
        stale_after: Duration,
    ) -> Result<Vec<Session>, RegistryError> {
        let now = now_ms()?;
        let stale_after_ms = duration_ms(stale_after);
        Ok(self
            .list(project_id)?
            .into_iter()
            .filter(|session| !session_is_stale(session, now, stale_after_ms))
            .collect())
    }

    pub fn send_message(
        &self,
        sender_id: Uuid,
        recipient: &str,
        text: String,
    ) -> Result<Message, RegistryError> {
        self.send_message_with_options(sender_id, recipient, text, MessageOptions::default())
    }

    pub fn send_message_with_options(
        &self,
        sender_id: Uuid,
        recipient: &str,
        text: String,
        mut options: MessageOptions,
    ) -> Result<Message, RegistryError> {
        let _protocol = lock_protocol(&self.root)?;
        let sender = self.show(sender_id)?;
        let recipient = self.resolve_live_session(recipient)?;
        let records = SpawnStore::new(self.root.clone())
            .and_then(|store| store.list(None, false))
            .map_err(|error| RegistryError::Protocol(error.to_string()))?;
        let sender_task = records.iter().find(|record| record.matches_child(&sender));
        let recipient_task = records
            .iter()
            .find(|record| record.matches_child(&recipient));
        if sender_task.is_some() && options.kind == MessageKind::Result {
            return Err(RegistryError::Protocol(
                "subagent results must use subagent complete".to_owned(),
            ));
        }
        if options.kind == MessageKind::Answer && options.in_reply_to.is_none() {
            return Err(RegistryError::Protocol(
                "answers must specify inReplyTo".to_owned(),
            ));
        }
        if sender_task.is_some_and(|record| record.task_state == TaskState::Completed)
            && options.kind != MessageKind::Update
        {
            return Err(RegistryError::Protocol(
                "completed subagents may only send updates; assign a new task first".to_owned(),
            ));
        }
        if recipient_task.is_some_and(|record| record.task_state == TaskState::Completed) {
            return Err(RegistryError::Protocol(
                "recipient task is completed; use subagent assign for new work".to_owned(),
            ));
        }
        let reporting = sender_task.filter(|record| {
            recipient.pi_session_id.as_deref() == Some(&record.parent_pi_session_id)
        });
        let scope = reporting.or(recipient_task);
        let sender_task_id = sender_task.map(|record| record.task_id.clone());
        let recipient_task_id = recipient_task.map(|record| record.task_id.clone());
        let pending = self.pending_messages(recipient.id)?;
        let mut received = self.message_history(recipient.id)?;
        received.extend(pending.iter().cloned());
        let mut sent = self.message_history(sender.id)?;
        sent.extend(self.pending_messages(sender.id)?);
        if let Some(id) = options.in_reply_to {
            let original = sent
                .iter()
                .find(|message| message.id == id)
                .ok_or(RegistryError::MessageNotFound(id))?;
            if original.kind.is_terminal() {
                return Err(RegistryError::Protocol(
                    "cannot reply to a terminal result or update".to_owned(),
                ));
            }
            let assignments_match =
                if original.sender_task_id.is_some() || original.recipient_task_id.is_some() {
                    original.sender_task_id == recipient_task_id
                        && original.recipient_task_id == sender_task_id
                } else {
                    scope.is_none_or(|record| original.task_id.as_ref() == Some(&record.task_id))
                };
            if original.from.id != recipient.id
                || original.to != sender.id
                || !assignments_match
                || options
                    .task_id
                    .as_ref()
                    .is_some_and(|id| original.task_id.as_ref() != Some(id))
            {
                return Err(RegistryError::Protocol(
                    "reply must match the original participants, task, and active assignments"
                        .to_owned(),
                ));
            }
            options.task_id = original.task_id.clone();
        } else if let Some(record) = scope {
            if options
                .task_id
                .as_ref()
                .is_some_and(|id| id != &record.task_id)
            {
                return Err(RegistryError::Protocol(
                    "message task ID is stale or mismatched".to_owned(),
                ));
            }
            options.task_id = Some(record.task_id.clone());
        }
        if options.task_id.as_deref() == Some("") {
            return Err(RegistryError::Protocol(
                "task ID cannot be empty".to_owned(),
            ));
        }
        if let Some(id) = options.supersedes {
            let original = pending
                .iter()
                .find(|message| message.id == id)
                .ok_or_else(|| {
                    RegistryError::Protocol("only pending messages may be superseded".to_owned())
                })?;
            if original.from.id != sender.id
                || original.to != recipient.id
                || original.task_id != options.task_id
                || ((original.sender_task_id.is_some() || original.recipient_task_id.is_some())
                    && (original.sender_task_id != sender_task_id
                        || original.recipient_task_id != recipient_task_id))
            {
                return Err(RegistryError::Protocol(
                    "supersession must match the original sender, recipient, and task".to_owned(),
                ));
            }
        }
        if options.kind == MessageKind::Question {
            let unanswered = received.iter().any(|question| {
                question.kind == MessageKind::Question
                    && question.from.id == sender.id
                    && question.task_id == options.task_id
                    && ((question.sender_task_id.is_none() && question.recipient_task_id.is_none())
                        || (question.sender_task_id == sender_task_id
                            && question.recipient_task_id == recipient_task_id))
                    && Some(question.id) != options.supersedes
                    && !received
                        .iter()
                        .any(|message| message.supersedes == Some(question.id))
                    && !sent.iter().any(|answer| {
                        answer.kind == MessageKind::Answer
                            && answer.from.id == recipient.id
                            && answer.in_reply_to == Some(question.id)
                    })
            });
            if unanswered {
                return Err(RegistryError::Protocol(
                    "an unanswered question already exists for this sender, recipient, and task; answer it or explicitly supersede a pending question".to_owned(),
                ));
            }
        }
        let message = Message {
            id: Uuid::now_v7(),
            from: MessageSender {
                id: sender.id,
                name: sender.name,
            },
            to: recipient.id,
            text,
            created_at_ms: now_ms()?,
            kind: options.kind,
            task_id: options.task_id,
            sender_task_id,
            recipient_task_id,
            in_reply_to: options.in_reply_to,
            supersedes: options.supersedes,
        };
        self.enqueue_message(&message)?;
        Ok(message)
    }

    pub(crate) fn enqueue_message(&self, message: &Message) -> Result<(), RegistryError> {
        let directory = self.find_session_dir(message.to)?;
        let lock = open_lock(&directory)?;
        lock.lock_exclusive()?;
        let path = directory
            .join(INBOX_DIRECTORY)
            .join(format!("{}.json", message.id));
        let added = !self.message_was_archived(message.id)? && !path.is_file();
        if !added && message.supersedes.is_none() {
            return Ok(());
        }
        self.update_message_index(message.to, added.then_some(message.id), || {
            if added {
                write_json_atomically(&path, message)?;
            }
            if let Some(id) = message.supersedes {
                archive_message(&directory, &self.archive_dir(message.to), id)?;
            }
            Ok(())
        })
    }

    pub fn pending_messages(&self, session_id: Uuid) -> Result<Vec<Message>, RegistryError> {
        self.read_messages(session_id, INBOX_DIRECTORY)
    }

    pub fn message_history(&self, session_id: Uuid) -> Result<Vec<Message>, RegistryError> {
        let directory = self.archive_dir(session_id);
        if !directory.is_dir() {
            self.find_session_dir(session_id)?;
        }
        read_message_directory(&directory)
    }

    /// Look up exactly one recipient's message without modifying the inbox or archive.
    pub fn get_message(&self, recipient: Uuid, id: Uuid) -> Result<Option<Message>, RegistryError> {
        let filename = format!("{id}.json");
        let pending = self.open_pending_message(recipient, &filename)?;
        // All archive transitions rename the file from inbox to archive. Open the inbox
        // first: either its file handle survives the move, or the next open sees the archive.
        let mut file = match pending {
            Some(file) => file,
            None => match open_message(&self.archive_dir(recipient).join(filename))? {
                Some(file) => file,
                None => return Ok(None),
            },
        };
        const MAX_INPUT_BYTES: usize = 2 * 1024 * 1024;
        let bytes = read_at_most(&mut file, MAX_INPUT_BYTES)?.ok_or_else(|| {
            RegistryError::Protocol(format!("message {id} exceeds the lookup input limit"))
        })?;
        let message = serde_json::from_slice::<Message>(&bytes)?;
        if message.to != recipient || message.id != id {
            return Err(RegistryError::Protocol(format!(
                "stored message does not match recipient {recipient} and message {id}"
            )));
        }
        Ok(Some(message))
    }

    fn open_pending_message(&self, recipient: Uuid, filename: &str) -> io::Result<Option<File>> {
        let Some(projects) = optional(fs::read_dir(self.root.join("projects")))? else {
            return Ok(None);
        };
        let recipient = recipient.to_string();
        for project in projects {
            let project = project?;
            if !optional(project.metadata())?.is_some_and(|metadata| metadata.is_dir()) {
                continue;
            }
            let path = project.path().join("sessions").join(&recipient);
            if let Some(metadata) = optional(fs::metadata(&path))? {
                if !metadata.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "expected a recipient session directory",
                    ));
                }
                return open_message(&path.join(INBOX_DIRECTORY).join(filename));
            }
        }
        Ok(None)
    }

    fn archive_dir(&self, session_id: Uuid) -> PathBuf {
        self.root
            .join(ARCHIVE_DIRECTORY)
            .join(session_id.to_string())
    }

    fn message_was_archived(&self, message_id: Uuid) -> Result<bool, RegistryError> {
        let directories = match fs::read_dir(self.root.join(ARCHIVE_DIRECTORY)) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        for directory in directories {
            if directory?
                .path()
                .join(format!("{message_id}.json"))
                .is_file()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn archive_and_remove_session(&self, id: Uuid, directory: &Path) -> Result<(), RegistryError> {
        self.update_message_index(id, None, || {
            for message in read_message_directory(&directory.join(INBOX_DIRECTORY))? {
                archive_message(directory, &self.archive_dir(id), message.id)?;
            }
            fs::remove_dir_all(directory)?;
            Ok(())
        })
    }

    fn read_messages(&self, session_id: Uuid, folder: &str) -> Result<Vec<Message>, RegistryError> {
        let session_dir = self.find_session_dir(session_id)?;
        let lock = open_lock(&session_dir)?;
        lock.lock_shared()?;
        read_message_directory(&session_dir.join(folder))
    }

    pub fn acknowledge_message(
        &self,
        session_id: Uuid,
        message_id: Uuid,
    ) -> Result<(), RegistryError> {
        let _protocol = lock_protocol(&self.root)?;
        let session_dir = self.find_session_dir(session_id)?;
        let lock = open_lock(&session_dir)?;
        lock.lock_exclusive()?;
        self.update_message_index(session_id, None, || {
            archive_message(&session_dir, &self.archive_dir(session_id), message_id)
        })
    }

    pub fn gc(&self, stale_after: Duration) -> Result<Vec<Session>, RegistryError> {
        let _protocol = lock_protocol(&self.root)?;
        let now = now_ms()?;
        let stale_after_ms = duration_ms(stale_after);
        let candidates = self.list(None)?;
        let mut removed = Vec::new();
        for candidate in candidates {
            let directory = self.session_dir(&candidate.project_id, candidate.id);
            if !directory.exists() {
                continue;
            }
            let lock = open_lock(&directory)?;
            lock.lock_exclusive()?;
            let session = read_session(&directory)?;
            if session_is_stale(&session, now, stale_after_ms) {
                self.archive_and_remove_session(session.id, &directory)?;
                removed.push(session);
            }
        }

        Ok(removed)
    }

    pub fn resolve_live_session(&self, reference: &str) -> Result<Session, RegistryError> {
        let matches = self
            .list_live(None, Duration::from_secs(60))?
            .into_iter()
            .filter(|session| {
                session.name == reference
                    || session.pi_session_id.as_deref() == Some(reference)
                    || session.id.to_string().starts_with(reference)
            })
            .collect::<Vec<_>>();
        match matches.as_slice() {
            [] => Err(RegistryError::RecipientNotFound(reference.to_owned())),
            [session] => Ok(session.clone()),
            _ => Err(RegistryError::AmbiguousRecipient(reference.to_owned())),
        }
    }

    pub(crate) fn resolve_live_pi_session(&self, pi_id: &str) -> Result<Session, RegistryError> {
        let matches: Vec<_> = self
            .list_live(None, Duration::from_secs(60))?
            .into_iter()
            .filter(|session| session.pi_session_id.as_deref() == Some(pi_id))
            .collect();
        match matches.as_slice() {
            [] => Err(RegistryError::RecipientNotFound(pi_id.to_owned())),
            [session] => Ok(session.clone()),
            _ => Err(RegistryError::AmbiguousRecipient(pi_id.to_owned())),
        }
    }

    fn session_dir(&self, project_id: &str, session_id: Uuid) -> PathBuf {
        self.root
            .join("projects")
            .join(project_id)
            .join("sessions")
            .join(session_id.to_string())
    }

    fn find_session_dir(&self, id: Uuid) -> Result<PathBuf, RegistryError> {
        let projects_dir = self.root.join("projects");
        for project_entry in fs::read_dir(projects_dir)? {
            let project_entry = project_entry?;
            let candidate = project_entry.path().join("sessions").join(id.to_string());
            if candidate.is_dir() {
                return Ok(candidate);
            }
        }
        Err(RegistryError::SessionNotFound(id))
    }
}

fn editor_socket_path(session_dir: &Path) -> Option<PathBuf> {
    let limit = if cfg!(target_os = "linux") { 107 } else { 103 };
    ["bridge.sock", "b"]
        .into_iter()
        .map(|name| session_dir.join(name))
        .find(|path| path.as_os_str().as_encoded_bytes().len() <= limit)
}

pub(crate) fn lock_protocol(root: &Path) -> Result<File, RegistryError> {
    let path = root.join(message_read::PROTOCOL_LOCK);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)?;
    set_private_file_permissions(&path)?;
    file.lock_exclusive()?;
    Ok(file)
}

pub(crate) fn validate_model(model: &str) -> Result<(), RegistryError> {
    if model.trim() != model
        || model.chars().any(char::is_whitespace)
        || !model
            .split_once('/')
            .is_some_and(|(provider, id)| !provider.is_empty() && !id.is_empty())
    {
        return Err(RegistryError::InvalidModel);
    }
    Ok(())
}

fn open_message(path: &Path) -> io::Result<Option<File>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => optional(File::open(path)),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a regular message file",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn optional<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn read_at_most(file: &mut File, limit: usize) -> io::Result<Option<Vec<u8>>> {
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    Ok((bytes.len() <= limit).then_some(bytes))
}

fn read_message_directory(directory: &Path) -> Result<Vec<Message>, RegistryError> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut messages: Vec<Message> = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_file()
            && entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "json")
        {
            messages.push(read_json(&entry.path())?);
        }
    }
    messages.sort_by_key(|message| (message.created_at_ms, message.id));
    Ok(messages)
}

fn archive_message(directory: &Path, archive: &Path, id: Uuid) -> Result<(), RegistryError> {
    let filename = format!("{id}.json");
    let source = directory.join(INBOX_DIRECTORY).join(&filename);
    let destination = archive.join(filename);
    if source.is_file() {
        fs::create_dir_all(archive)?;
        set_private_directory_permissions(archive)?;
        fs::rename(source, destination)?;
    } else if !destination.is_file() {
        return Err(RegistryError::MessageNotFound(id));
    }
    Ok(())
}

fn read_session(directory: &Path) -> Result<Session, RegistryError> {
    let path = directory.join(METADATA_FILE);
    let contents = fs::read(&path).map_err(|source| RegistryError::ReadMetadata {
        path: path.clone(),
        source,
    })?;
    serde_json::from_slice(&contents)
        .map_err(|source| RegistryError::ParseMetadata { path, source })
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, RegistryError> {
    let contents = fs::read(path).map_err(|source| RegistryError::ReadMetadata {
        path: path.to_path_buf(),
        source,
    })?;
    serde_json::from_slice(&contents).map_err(|source| RegistryError::ParseMetadata {
        path: path.to_path_buf(),
        source,
    })
}

fn write_json_atomically<T: Serialize>(path: &Path, value: &T) -> Result<(), RegistryError> {
    let parent = path
        .parent()
        .ok_or_else(|| RegistryError::InvalidMetadataPath(path.to_path_buf()))?;
    fs::create_dir_all(parent)?;
    let filename = path
        .file_name()
        .ok_or_else(|| RegistryError::InvalidMetadataPath(path.to_path_buf()))?
        .to_string_lossy();
    let temporary = parent.join(format!(".{filename}.{}.tmp", Uuid::now_v7()));
    let contents = serde_json::to_vec_pretty(value)?;
    fs::write(&temporary, contents)?;
    set_private_file_permissions(&temporary)?;
    fs::rename(temporary, path)?;
    Ok(())
}

fn now_ms() -> Result<u64, RegistryError> {
    let millis = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    u64::try_from(millis).map_err(|_| RegistryError::TimestampOutOfRange)
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn session_is_stale(session: &Session, now: u64, stale_after_ms: u64) -> bool {
    let heartbeat_stale = now.saturating_sub(session.last_heartbeat_ms) > stale_after_ms;
    heartbeat_stale || !process_is_alive(session.pid)
}

fn process_is_alive(pid: u32) -> bool {
    Path::new("/proc").join(pid.to_string()).exists()
}

fn create_lock(directory: &Path) -> Result<File, RegistryError> {
    let path = directory.join(LOCK_FILE);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)?;
    set_private_file_permissions(&path)?;
    Ok(file)
}

fn open_lock(directory: &Path) -> Result<File, RegistryError> {
    Ok(OpenOptions::new()
        .read(true)
        .write(true)
        .open(directory.join(LOCK_FILE))?)
}

#[cfg(unix)]
fn set_private_directory_permissions(path: &Path) -> Result<(), RegistryError> {
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_private_directory_permissions(_path: &Path) -> Result<(), RegistryError> {
    Ok(())
}

#[cfg(unix)]
fn set_private_file_permissions(path: &Path) -> Result<(), RegistryError> {
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_private_file_permissions(_path: &Path) -> Result<(), RegistryError> {
    Ok(())
}

#[derive(Debug, Error)]
pub enum RegistryError {
    #[error("XDG_RUNTIME_DIR is not set; set it or PAJ_RUNTIME_DIR")]
    MissingRuntimeDirectory,
    #[error("session {0} was not found")]
    SessionNotFound(Uuid),
    #[error("no live agent matches {0}")]
    RecipientNotFound(String),
    #[error("multiple live agents match {0}")]
    AmbiguousRecipient(String),
    #[error("agent name cannot be empty")]
    InvalidAgentName,
    #[error("invalid session status {0}; expected idle or busy")]
    InvalidSessionStatus(String),
    #[error("message {0} was not found")]
    MessageNotFound(Uuid),
    #[error("model must be a full provider/model ID")]
    InvalidModel,
    #[error("{0}")]
    Protocol(String),
    #[error("failed to read session metadata at {path}")]
    ReadMetadata {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse session metadata at {path}")]
    ParseMetadata {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("invalid metadata path {0}")]
    InvalidMetadataPath(PathBuf),
    #[error("system clock is earlier than the Unix epoch")]
    InvalidSystemTime(#[from] SystemTimeError),
    #[error("timestamp does not fit in a 64-bit integer")]
    TimestampOutOfRange,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::Duration;

    use tempfile::tempdir;
    use uuid::Uuid;

    use crate::project::Project;

    use super::{Registration, Registry, RegistryError};

    #[test]
    fn captain_capability_is_live_identity_scoped_rotated_and_revocable() {
        let directory = tempdir().unwrap();
        let registry = Registry::new(directory.path().into()).unwrap();
        let pid = std::process::id();
        let session = registry.register(&project(), registration(pid)).unwrap();
        assert_eq!(session.captain_inspection, None);
        let enable = || registry.set_captain_inspection(session.id, pid, "pi-session-id", true);
        let first = enable().unwrap().captain_inspection.unwrap();
        let second = enable().unwrap().captain_inspection.unwrap();
        assert_ne!(first, second);
        assert!(
            registry
                .set_captain_inspection(session.id, pid + 1, "pi-session-id", true)
                .is_err()
        );
        assert!(
            registry
                .set_captain_inspection(session.id, pid, "stale", true)
                .is_err()
        );
        assert_eq!(
            registry.show(session.id).unwrap().captain_inspection,
            Some(second)
        );
        assert_eq!(
            registry
                .set_captain_inspection(session.id, pid, "pi-session-id", false)
                .unwrap()
                .captain_inspection,
            None
        );
        let mut child = registration(pid);
        child.role = "subagent".into();
        child.parent_pi_session_id = Some("parent".into());
        let child = registry.register(&project(), child).unwrap();
        assert!(
            registry
                .set_captain_inspection(child.id, pid, "pi-session-id", true)
                .is_err()
        );
        let stale = registry
            .register(&project(), registration(u32::MAX))
            .unwrap();
        assert!(
            registry
                .set_captain_inspection(stale.id, u32::MAX, "pi-session-id", true)
                .is_err()
        );
    }

    fn project() -> Project {
        Project {
            id: "project-id".to_owned(),
            root: "/project".into(),
        }
    }

    fn registration(pid: u32) -> Registration {
        Registration {
            pid,
            pi_session_id: Some("pi-session-id".to_owned()),
            name: Some("primary".to_owned()),
            role: "primary".to_owned(),
            parent_pi_session_id: None,
            task: None,
            cwd: "/project".into(),
            branch: Some("master".to_owned()),
        }
    }

    #[test]
    fn register_persists_session_metadata() {
        let directory = tempdir().expect("temporary directory should be created");
        let registry =
            Registry::new(directory.path().join("paj")).expect("registry should be created");

        let registered = registry
            .register(&project(), registration(std::process::id()))
            .expect("session should be registered");
        let loaded = registry
            .show(registered.id)
            .expect("session should be loaded");

        assert_eq!(loaded, registered);
    }

    #[test]
    fn session_metadata_without_bridge_socket_remains_compatible() {
        let directory = tempdir().expect("temporary directory should be created");
        let registry =
            Registry::new(directory.path().join("paj")).expect("registry should be created");
        let registered = registry
            .register(&project(), registration(std::process::id()))
            .expect("session should be registered");
        let mut metadata = serde_json::to_value(registered).expect("session should serialize");
        metadata
            .as_object_mut()
            .expect("session should be an object")
            .remove("bridgeSocket");

        let session: super::Session =
            serde_json::from_value(metadata).expect("old session metadata should load");

        assert_eq!(session.bridge_socket, None);
    }

    #[test]
    fn register_generates_distinct_default_names() {
        let directory = tempdir().expect("temporary directory should be created");
        let registry =
            Registry::new(directory.path().join("paj")).expect("registry should be created");
        let mut first_registration = registration(std::process::id());
        first_registration.name = None;
        let mut second_registration = registration(std::process::id());
        second_registration.name = None;
        let first = registry
            .register(&project(), first_registration)
            .expect("first session should be registered");

        let second = registry
            .register(&project(), second_registration)
            .expect("second session should be registered");

        assert_ne!(first.name, second.name);
    }

    #[test]
    fn heartbeat_updates_last_heartbeat() {
        let directory = tempdir().expect("temporary directory should be created");
        let registry =
            Registry::new(directory.path().join("paj")).expect("registry should be created");
        let registered = registry
            .register(&project(), registration(std::process::id()))
            .expect("session should be registered");

        let updated = registry
            .heartbeat(registered.id)
            .expect("heartbeat should succeed");

        assert!(updated.last_heartbeat_ms >= registered.last_heartbeat_ms);
    }

    #[test]
    fn rename_updates_persisted_session_name() {
        let directory = tempdir().expect("temporary directory should be created");
        let registry =
            Registry::new(directory.path().join("paj")).expect("registry should be created");
        let registered = registry
            .register(&project(), registration(std::process::id()))
            .expect("session should be registered");

        let renamed = registry
            .rename(registered.id, "reviewer".to_owned())
            .expect("session should be renamed");

        assert_eq!(renamed.name, "reviewer");
        assert_eq!(
            registry
                .show(registered.id)
                .expect("renamed session should load")
                .name,
            "reviewer"
        );
    }

    #[test]
    fn status_updates_persisted_session_status() {
        let directory = tempdir().expect("temporary directory should be created");
        let registry =
            Registry::new(directory.path().join("paj")).expect("registry should be created");
        let registered = registry
            .register(&project(), registration(std::process::id()))
            .expect("session should be registered");

        let updated = registry
            .set_status(registered.id, "busy".to_owned())
            .expect("status should update");

        assert_eq!(updated.status, "busy");
        assert_eq!(
            registry
                .show(registered.id)
                .expect("updated session should load")
                .status,
            "busy"
        );
    }

    #[test]
    fn status_rejects_unknown_values() {
        let directory = tempdir().expect("temporary directory should be created");
        let registry =
            Registry::new(directory.path().join("paj")).expect("registry should be created");
        let registered = registry
            .register(&project(), registration(std::process::id()))
            .expect("session should be registered");

        let result = registry.set_status(registered.id, "working".to_owned());

        assert!(matches!(
            result,
            Err(RegistryError::InvalidSessionStatus(_))
        ));
        assert_eq!(
            registry
                .show(registered.id)
                .expect("original session should load")
                .status,
            "idle"
        );
    }

    #[test]
    fn rename_rejects_an_empty_name() {
        let directory = tempdir().expect("temporary directory should be created");
        let registry =
            Registry::new(directory.path().join("paj")).expect("registry should be created");
        let registered = registry
            .register(&project(), registration(std::process::id()))
            .expect("session should be registered");

        let result = registry.rename(registered.id, "  ".to_owned());

        assert!(matches!(result, Err(RegistryError::InvalidAgentName)));
        assert_eq!(
            registry
                .show(registered.id)
                .expect("original session should load")
                .name,
            "primary"
        );
    }

    #[test]
    fn list_filters_sessions_by_project() {
        let directory = tempdir().expect("temporary directory should be created");
        let registry =
            Registry::new(directory.path().join("paj")).expect("registry should be created");
        registry
            .register(&project(), registration(std::process::id()))
            .expect("first session should be registered");
        let other = Project {
            id: "other-project".to_owned(),
            root: "/other".into(),
        };
        registry
            .register(&other, registration(std::process::id()))
            .expect("second session should be registered");

        let sessions = registry
            .list(Some("project-id"))
            .expect("sessions should be listed");

        assert_eq!(sessions.len(), 1);
    }

    #[test]
    fn list_ignores_incomplete_session_directories() {
        let directory = tempdir().expect("temporary directory should be created");
        let root = directory.path().join("paj");
        let registry = Registry::new(root.clone()).expect("registry should be created");
        let sessions = root.join("projects/project-id/sessions");
        let empty = sessions.join(Uuid::now_v7().to_string());
        let lock_only = sessions.join(Uuid::now_v7().to_string());
        fs::create_dir_all(&empty).expect("empty session directory should be created");
        fs::create_dir_all(&lock_only).expect("lock-only session directory should be created");
        fs::write(lock_only.join(".lock"), []).expect("lock file should be created");

        let listed = registry
            .list(Some("project-id"))
            .expect("incomplete sessions should be ignored");

        assert!(listed.is_empty());
        assert!(!empty.join(".lock").exists());
    }

    #[test]
    fn list_live_excludes_session_with_dead_process() {
        let directory = tempdir().expect("temporary directory should be created");
        let registry =
            Registry::new(directory.path().join("paj")).expect("registry should be created");
        registry
            .register(&project(), registration(u32::MAX))
            .expect("session should be registered");

        let sessions = registry
            .list_live(Some("project-id"), Duration::from_secs(60))
            .expect("live sessions should be listed");

        assert!(sessions.is_empty());
    }

    #[test]
    fn unregister_removes_session() {
        let directory = tempdir().expect("temporary directory should be created");
        let registry =
            Registry::new(directory.path().join("paj")).expect("registry should be created");
        let registered = registry
            .register(&project(), registration(std::process::id()))
            .expect("session should be registered");

        registry
            .unregister(registered.id)
            .expect("session should be unregistered");
        let result = registry.show(registered.id);

        assert!(matches!(result, Err(RegistryError::SessionNotFound(_))));
    }

    #[test]
    fn send_message_delivers_to_named_recipient() {
        let directory = tempdir().expect("temporary directory should be created");
        let registry =
            Registry::new(directory.path().join("paj")).expect("registry should be created");
        let mut sender_registration = registration(std::process::id());
        sender_registration.name = Some("sender".to_owned());
        let sender = registry
            .register(&project(), sender_registration)
            .expect("sender should be registered");
        let mut recipient_registration = registration(std::process::id());
        recipient_registration.name = Some("recipient".to_owned());
        let recipient = registry
            .register(&project(), recipient_registration)
            .expect("recipient should be registered");

        let sent = registry
            .send_message(sender.id, "recipient", "hello".to_owned())
            .expect("message should be sent");
        let pending = registry
            .pending_messages(recipient.id)
            .expect("messages should be listed");

        assert_eq!(pending, vec![sent]);
    }

    #[test]
    fn acknowledge_message_removes_pending_message() {
        let directory = tempdir().expect("temporary directory should be created");
        let registry =
            Registry::new(directory.path().join("paj")).expect("registry should be created");
        let sender = registry
            .register(&project(), registration(std::process::id()))
            .expect("sender should be registered");
        let mut recipient_registration = registration(std::process::id());
        recipient_registration.name = Some("recipient".to_owned());
        let recipient = registry
            .register(&project(), recipient_registration)
            .expect("recipient should be registered");
        let message = registry
            .send_message(sender.id, "recipient", "hello".to_owned())
            .expect("message should be sent");

        registry
            .acknowledge_message(recipient.id, message.id)
            .expect("message should be acknowledged");
        let pending = registry
            .pending_messages(recipient.id)
            .expect("messages should be listed");

        assert!(pending.is_empty());
    }

    #[test]
    fn send_message_resolves_recipient_by_session_id_prefix() {
        let directory = tempdir().expect("temporary directory should be created");
        let registry =
            Registry::new(directory.path().join("paj")).expect("registry should be created");
        let sender = registry
            .register(&project(), registration(std::process::id()))
            .expect("sender should be registered");
        let mut recipient_registration = registration(std::process::id());
        recipient_registration.name = Some("recipient".to_owned());
        let recipient = registry
            .register(&project(), recipient_registration)
            .expect("recipient should be registered");
        let reference = &recipient.id.to_string()[..35];

        let message = registry
            .send_message(sender.id, reference, "hello".to_owned())
            .expect("recipient prefix should resolve");

        assert_eq!(message.to, recipient.id);
    }

    #[test]
    fn send_message_resolves_exact_pi_session_id() {
        let directory = tempdir().expect("temporary directory should be created");
        let registry =
            Registry::new(directory.path().join("paj")).expect("registry should be created");
        let sender = registry
            .register(&project(), registration(std::process::id()))
            .expect("sender should register");
        let mut recipient_registration = registration(std::process::id());
        recipient_registration.name = Some("recipient".to_owned());
        recipient_registration.pi_session_id = Some("stable-pi-session".to_owned());
        let recipient = registry
            .register(&project(), recipient_registration)
            .expect("recipient should register");

        let message = registry
            .send_message(sender.id, "stable-pi-session", "done".to_owned())
            .expect("exact Pi session ID should resolve");

        assert_eq!(message.to, recipient.id);
    }

    #[test]
    fn send_message_rejects_ambiguous_recipient_name() {
        let directory = tempdir().expect("temporary directory should be created");
        let registry =
            Registry::new(directory.path().join("paj")).expect("registry should be created");
        let sender = registry
            .register(&project(), registration(std::process::id()))
            .expect("sender should be registered");
        for _ in 0..2 {
            let mut recipient_registration = registration(std::process::id());
            recipient_registration.name = Some("duplicate".to_owned());
            registry
                .register(&project(), recipient_registration)
                .expect("recipient should be registered");
        }

        let result = registry.send_message(sender.id, "duplicate", "hello".to_owned());

        assert!(matches!(result, Err(RegistryError::AmbiguousRecipient(_))));
    }

    #[test]
    fn acknowledge_message_cannot_remove_another_sessions_message() {
        let directory = tempdir().expect("temporary directory should be created");
        let registry =
            Registry::new(directory.path().join("paj")).expect("registry should be created");
        let sender = registry
            .register(&project(), registration(std::process::id()))
            .expect("sender should be registered");
        let mut recipient_registration = registration(std::process::id());
        recipient_registration.name = Some("recipient".to_owned());
        let recipient = registry
            .register(&project(), recipient_registration)
            .expect("recipient should be registered");
        let other = registry
            .register(&project(), registration(std::process::id()))
            .expect("other session should be registered");
        let message = registry
            .send_message(sender.id, "recipient", "hello".to_owned())
            .expect("message should be sent");

        let result = registry.acknowledge_message(other.id, message.id);

        assert!(matches!(result, Err(RegistryError::MessageNotFound(_))));
        assert_eq!(
            registry
                .pending_messages(recipient.id)
                .expect("recipient inbox should load"),
            vec![message]
        );
    }

    #[test]
    fn gc_removes_session_with_dead_process() {
        let directory = tempdir().expect("temporary directory should be created");
        let registry =
            Registry::new(directory.path().join("paj")).expect("registry should be created");
        let registered = registry
            .register(&project(), registration(u32::MAX))
            .expect("session should be registered");

        let removed = registry
            .gc(Duration::from_secs(u64::MAX))
            .expect("garbage collection should succeed");

        assert_eq!(removed, vec![registered]);
    }

    #[test]
    fn metadata_file_is_private() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempdir().expect("temporary directory should be created");
        let root = directory.path().join("paj");
        let registry = Registry::new(root.clone()).expect("registry should be created");
        let registered = registry
            .register(&project(), registration(std::process::id()))
            .expect("session should be registered");
        let metadata = root
            .join("projects/project-id/sessions")
            .join(registered.id.to_string())
            .join("metadata.json");

        let mode = fs::metadata(metadata)
            .expect("metadata should exist")
            .permissions()
            .mode()
            & 0o777;

        assert_eq!(mode, 0o600);
    }

    #[test]
    fn show_returns_not_found_for_unknown_session() {
        let directory = tempdir().expect("temporary directory should be created");
        let registry =
            Registry::new(directory.path().join("paj")).expect("registry should be created");
        let id = Uuid::now_v7();

        let result = registry.show(id);

        assert!(matches!(result, Err(RegistryError::SessionNotFound(_))));
    }
}
