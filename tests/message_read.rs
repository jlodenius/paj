use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Barrier;
use std::thread;

use paj::project::Project;
use paj::registry::{
    MAX_PAGE_BYTES, Message, MessageKind, MessageOptions, Registration, Registry, Session,
};
use serde_json::Value;
use tempfile::{TempDir, tempdir};
use uuid::Uuid;

struct Fixture {
    runtime: TempDir,
    _workspace: TempDir,
    registry: Registry,
    project: Project,
    sender: Session,
    recipient: Session,
}

impl Fixture {
    fn new() -> Self {
        let runtime = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let registry = Registry::new(runtime.path().into()).unwrap();
        let project = Project::discover(workspace.path()).unwrap();
        let sender = Self::register(&registry, &project, "sender");
        let recipient = Self::register(&registry, &project, "recipient");
        Self {
            runtime,
            _workspace: workspace,
            registry,
            project,
            sender,
            recipient,
        }
    }

    fn register(registry: &Registry, project: &Project, name: &str) -> Session {
        registry
            .register(
                project,
                Registration {
                    pid: std::process::id(),
                    pi_session_id: None,
                    name: Some(name.into()),
                    role: "primary".into(),
                    parent_pi_session_id: None,
                    task: None,
                    cwd: project.root.clone(),
                    branch: None,
                },
            )
            .unwrap()
    }

    fn command(&self, args: &[&str]) -> Output {
        command(self.runtime.path(), args)
    }

    fn read(&self, after: Option<&Value>, limit: u16) -> Value {
        let id = self.recipient.id.to_string();
        let limit = limit.to_string();
        let mut args = vec!["read", &id, "--limit", &limit];
        if let Some(after) = after {
            args.extend(["--after", after.as_str().unwrap()]);
        }
        page(self.command(&args))
    }

    fn send(&self, text: &str) -> Message {
        self.registry
            .send_message_with_options(
                self.sender.id,
                &self.recipient.id.to_string(),
                text.into(),
                MessageOptions {
                    kind: MessageKind::Update,
                    ..MessageOptions::default()
                },
            )
            .unwrap()
    }

    fn inbox(&self) -> PathBuf {
        self.runtime
            .path()
            .join("projects")
            .join(&self.project.id)
            .join("sessions")
            .join(self.recipient.id.to_string())
            .join("inbox")
    }

    fn get(&self, id: Uuid) -> Output {
        self.command(&["get", &self.recipient.id.to_string(), &id.to_string()])
    }

    fn archive(&self) -> PathBuf {
        self.runtime
            .path()
            .join("archive")
            .join(self.recipient.id.to_string())
    }

    fn index(&self) -> PathBuf {
        self.runtime
            .path()
            .join("message-index-v1")
            .join(self.recipient.id.to_string())
    }
}

fn command(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_paj"))
        .env("PAJ_RUNTIME_DIR", root)
        .args(["--json", "message"])
        .args(args)
        .output()
        .unwrap()
}

fn page(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.len() <= MAX_PAGE_BYTES);
    serde_json::from_slice(&output.stdout).unwrap()
}

fn ids(page: &Value) -> Vec<Uuid> {
    assert_eq!(page["status"], "ok");
    serde_json::from_value::<Vec<Message>>(page["messages"].clone())
        .unwrap()
        .into_iter()
        .map(|m| m.id)
        .collect()
}

#[test]
fn tails_by_acceptance_order_across_ack_supersession_and_unregister() {
    let f = Fixture::new();
    let empty = f.read(None, 1);
    assert!(ids(&empty).is_empty());
    assert_eq!(empty["hasMore"], false);
    let original = f.send("original");
    let later = f
        .registry
        .send_message_with_options(
            f.sender.id,
            &f.recipient.id.to_string(),
            "replacement".into(),
            MessageOptions {
                kind: MessageKind::Update,
                supersedes: Some(original.id),
                ..MessageOptions::default()
            },
        )
        .unwrap();
    let first = f.read(Some(&empty["nextCursor"]), 1);
    assert_eq!(ids(&first), [original.id]);
    assert_eq!(first["hasMore"], true);
    assert_eq!(
        f.registry
            .pending_messages(f.recipient.id)
            .unwrap()
            .as_slice(),
        std::slice::from_ref(&later)
    );
    assert_eq!(
        f.registry.message_history(f.recipient.id).unwrap(),
        [original]
    );

    let barrier = Barrier::new(2);
    thread::scope(|scope| {
        scope.spawn(|| {
            barrier.wait();
            f.registry
                .acknowledge_message(f.recipient.id, later.id)
                .unwrap();
        });
        barrier.wait();
        let second = f.read(Some(&first["nextCursor"]), 1);
        assert_eq!(ids(&second), [later.id]);
        assert_eq!(second["hasMore"], false);
    });
    let second = f.read(Some(&first["nextCursor"]), 1);
    let tail = f.send("next after catch-up");
    f.registry.unregister(f.recipient.id).unwrap();
    let third = f.read(Some(&second["nextCursor"]), 1);
    assert_eq!(ids(&third), [tail.id]);
    assert_eq!(third, f.read(Some(&second["nextCursor"]), 1));
}

#[test]
fn read_is_recipient_scoped_and_does_not_initialize_runtime() {
    let f = Fixture::new();
    let sent = f.send("recipient only");
    let other = Fixture::register(&f.registry, &f.project, "other");
    let first = f.read(None, 1);
    assert_eq!(ids(&first), [sent.id]);
    assert!(ids(&page(f.command(&["read", &other.id.to_string()]))).is_empty());
    assert!(
        !f.command(&[
            "read",
            &other.id.to_string(),
            "--after",
            first["nextCursor"].as_str().unwrap()
        ])
        .status
        .success()
    );
    assert!(!f.command(&["read", "recipient"]).status.success());
    for limit in ["0", "129"] {
        assert!(
            !f.command(&["read", &f.recipient.id.to_string(), "--limit", limit])
                .status
                .success()
        );
    }
    let missing_runtime = f.runtime.path().join("not-created");
    let recipient = f.recipient.id.to_string();
    assert_eq!(
        page(command(&missing_runtime, &["read", &recipient]))["reason"],
        "unindexed"
    );
    assert_eq!(
        page(command(
            &missing_runtime,
            &[
                "read",
                &recipient,
                "--after",
                first["nextCursor"].as_str().unwrap()
            ]
        ))["reason"],
        "reset"
    );
    assert!(!missing_runtime.exists());
    assert_eq!(f.registry.pending_messages(f.recipient.id).unwrap(), [sent]);
}

#[test]
fn get_reads_one_pending_or_archived_record_without_acknowledging_it() {
    let f = Fixture::new();
    let sent = f
        .registry
        .send_message_with_options(
            f.sender.id,
            &f.recipient.id.to_string(),
            "exact record".into(),
            MessageOptions {
                kind: MessageKind::Question,
                task_id: Some("task-1".into()),
                ..MessageOptions::default()
            },
        )
        .unwrap();
    let recipient = f.recipient.id.to_string();
    let id = sent.id.to_string();
    let expected = serde_json::json!({"status": "ok", "message": sent});
    assert_eq!(page(f.command(&["get", &recipient, &id])), expected);
    assert_eq!(
        f.registry
            .pending_messages(f.recipient.id)
            .unwrap()
            .as_slice(),
        std::slice::from_ref(&sent)
    );
    f.registry
        .acknowledge_message(f.recipient.id, sent.id)
        .unwrap();
    assert_eq!(page(f.command(&["get", &recipient, &id])), expected);
    f.registry.unregister(f.recipient.id).unwrap();
    assert_eq!(page(f.command(&["get", &recipient, &id])), expected);
}

#[test]
fn get_distinguishes_absence_from_bad_ids_and_does_not_initialize_the_runtime() {
    let f = Fixture::new();
    let sent = f.send("recipient only");
    let recipient = f.recipient.id.to_string();
    let id = sent.id.to_string();
    let not_found = serde_json::json!({"status": "not-found"});
    for scope in [f.sender.id, Uuid::now_v7()] {
        assert_eq!(
            page(f.command(&["get", &scope.to_string(), &id])),
            not_found
        );
    }
    assert_eq!(page(f.get(Uuid::now_v7())), not_found);
    f.registry
        .acknowledge_message(f.recipient.id, sent.id)
        .unwrap();
    assert_eq!(
        page(f.command(&["get", &f.sender.id.to_string(), &id])),
        not_found
    );
    let missing_runtime = f.runtime.path().join("not-created");
    assert_eq!(
        page(command(&missing_runtime, &["get", &recipient, &id])),
        not_found
    );
    assert!(!missing_runtime.exists());
    for args in [["get", "recipient", &id], ["get", &recipient, &id[..8]]] {
        let output = f.command(&args);
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
    }
}

#[test]
fn get_does_not_lose_a_message_during_ack_supersession_or_unregister() {
    use ArchiveTransition::*;
    enum ArchiveTransition {
        Ack,
        Supersede,
        Unregister,
    }

    let f = Fixture::new();
    for transition in [Ack, Supersede, Unregister] {
        let sent = f.send("in flight");
        let barrier = Barrier::new(2);
        thread::scope(|scope| {
            scope.spawn(|| {
                barrier.wait();
                match transition {
                    Ack => f
                        .registry
                        .acknowledge_message(f.recipient.id, sent.id)
                        .unwrap(),
                    Supersede => {
                        f.registry
                            .send_message_with_options(
                                f.sender.id,
                                &f.recipient.id.to_string(),
                                "replacement".into(),
                                MessageOptions {
                                    kind: MessageKind::Update,
                                    supersedes: Some(sent.id),
                                    ..MessageOptions::default()
                                },
                            )
                            .unwrap();
                    }
                    Unregister => {
                        f.registry.unregister(f.recipient.id).unwrap();
                    }
                }
            });
            barrier.wait();
            let expected = serde_json::json!({"status": "ok", "message": sent});
            for _ in 0..8 {
                assert_eq!(page(f.get(sent.id)), expected);
            }
        });
    }
}

#[test]
fn get_ignores_unrelated_records_and_does_not_depend_on_the_index() {
    let f = Fixture::new();
    let archived = f.send("archived");
    f.registry
        .acknowledge_message(f.recipient.id, archived.id)
        .unwrap();
    let pending = f.send("pending");
    fs::remove_dir_all(f.index()).unwrap();
    fs::remove_file(f.runtime.path().join(".protocol.lock")).unwrap();
    for directory in [f.inbox(), f.archive()] {
        fs::write(
            directory.join(format!("{}.json", Uuid::now_v7())),
            b"invalid JSON",
        )
        .unwrap();
    }
    for message in [archived, pending] {
        assert_eq!(
            page(f.get(message.id)),
            serde_json::json!({"status": "ok", "message": message})
        );
    }
    assert!(!f.index().exists());
    assert!(!f.runtime.path().join(".protocol.lock").exists());
}

#[test]
fn get_rejects_invalid_target_records_and_enforces_both_byte_limits() {
    let f = Fixture::new();
    let sent = f.send("original");
    let path = f.inbox().join(format!("{}.json", sent.id));
    let mut message = serde_json::to_value(&sent).unwrap();
    for (field, wrong) in [("id", f.sender.id), ("to", f.sender.id)] {
        let original = message[field].clone();
        message[field] = serde_json::json!(wrong);
        fs::write(&path, serde_json::to_vec(&message).unwrap()).unwrap();
        assert_lookup_error(f.get(sent.id), "stored message does not match");
        message[field] = original;
    }
    fs::write(&path, b"invalid JSON").unwrap();
    assert_lookup_error(f.get(sent.id), "expected value");
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert_lookup_error(f.get(sent.id), "expected a regular message file");
    fs::remove_dir(&path).unwrap();

    let mut exact = sent.clone();
    exact.text.clear();
    let overhead = serde_json::to_vec(&serde_json::json!({"status": "ok", "message": exact}))
        .unwrap()
        .len()
        + 1;
    exact.text = "x".repeat(MAX_PAGE_BYTES - overhead);
    fs::write(&path, serde_json::to_vec(&exact).unwrap()).unwrap();
    let output = f.get(sent.id);
    assert_eq!(output.stdout.len(), MAX_PAGE_BYTES);
    assert_eq!(page(output)["message"]["text"], exact.text);
    exact.text.push('x');
    fs::write(&path, serde_json::to_vec(&exact).unwrap()).unwrap();
    assert_lookup_error(f.get(sent.id), "lookup response limit");

    // Extending a valid JSON record with spaces exercises the raw-read cap independently.
    let mut padded = serde_json::to_vec(&sent).unwrap();
    padded.resize(2 * 1024 * 1024, b' ');
    fs::write(&path, &padded).unwrap();
    assert_eq!(page(f.get(sent.id))["message"]["id"], sent.id.to_string());
    padded.push(b' ');
    fs::write(&path, &padded).unwrap();
    assert_lookup_error(f.get(sent.id), "lookup input limit");

    let sessions = f
        .runtime
        .path()
        .join("projects")
        .join(&f.project.id)
        .join("sessions");
    fs::remove_dir_all(&sessions).unwrap();
    fs::write(&sessions, b"not a directory").unwrap();
    let output = f.get(sent.id);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
}

fn assert_lookup_error(output: Output, text: &str) {
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains(text));
}

#[test]
fn preupgrade_records_are_not_promoted_into_the_paged_feed() {
    let f = Fixture::new();
    fs::remove_dir_all(f.index()).unwrap();
    let previous = f.send("legacy");
    f.registry
        .acknowledge_message(f.recipient.id, previous.id)
        .unwrap();
    let pending = f.send("still pending");
    assert_eq!(f.read(None, 128)["reason"], "unindexed");
    assert!(!f.index().exists());
    assert_eq!(
        f.registry.message_history(f.recipient.id).unwrap(),
        [previous]
    );
    assert_eq!(
        f.registry.pending_messages(f.recipient.id).unwrap(),
        [pending]
    );
}

#[test]
fn byte_budget_shortens_pages_without_skipping_escaped_records() {
    let f = Fixture::new();
    let text = "\"".repeat(20_000);
    let expected = (0..32).map(|_| f.send(&text).id).collect::<Vec<_>>();
    let mut current = f.read(None, 128);
    assert_eq!(current["hasMore"], true);
    let mut actual = Vec::new();
    loop {
        actual.extend(ids(&current));
        if current["hasMore"] == false {
            break;
        }
        current = f.read(Some(&current["nextCursor"]), 128);
    }
    assert_eq!(actual, expected);
    assert_eq!(
        f.read(Some(&current["nextCursor"]), 128)["nextCursor"],
        current["nextCursor"]
    );
}

#[test]
fn oversized_record_never_advances_the_cursor() {
    let f = Fixture::new();
    let first = f.send("first");
    let large = f.send(&"x".repeat(MAX_PAGE_BYTES));
    let last = f.send("last");
    let prefix = f.read(None, 128);
    assert_eq!(ids(&prefix), [first.id]);
    assert_eq!(prefix["hasMore"], true);
    let gap = f.read(Some(&prefix["nextCursor"]), 128);
    assert_eq!(
        gap,
        serde_json::json!({"status":"gap", "reason":"oversized", "messageId":large.id})
    );
    assert_eq!(gap, f.read(Some(&prefix["nextCursor"]), 128));
    assert_eq!(
        f.registry.pending_messages(f.recipient.id).unwrap(),
        [first, large, last]
    );
}

#[test]
fn damaged_index_fails_closed_without_blocking_legacy_delivery() {
    let f = Fixture::new();
    let first = f.send("first");
    let good = f.read(None, 128);
    let state = f.index().join("state.json");
    fs::write(&state, b"{").unwrap();
    assert_eq!(f.read(Some(&good["nextCursor"]), 128)["reason"], "invalid");
    let second = f.send("second");
    f.registry
        .acknowledge_message(f.recipient.id, first.id)
        .unwrap();
    assert_eq!(
        f.registry
            .pending_messages(f.recipient.id)
            .unwrap()
            .as_slice(),
        std::slice::from_ref(&second)
    );
    assert_eq!(
        f.registry
            .message_history(f.recipient.id)
            .unwrap()
            .as_slice(),
        std::slice::from_ref(&first)
    );
    assert_eq!(f.read(Some(&good["nextCursor"]), 128)["reason"], "reset");
    assert_eq!(f.read(None, 128)["reason"], "unindexed");
}

#[test]
fn same_size_journal_corruption_is_a_gap() {
    let f = Fixture::new();
    let first = f.send("first");
    let second = f.send("second");
    let before = f.read(None, 1);
    let journal = fs::read_dir(f.index())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|extension| extension == "ids"))
        .unwrap();
    let mut journal = OpenOptions::new()
        .read(true)
        .write(true)
        .open(journal)
        .unwrap();
    let mut bytes = [0; 32];
    journal.read_exact(&mut bytes).unwrap();
    journal.write_all(&bytes).unwrap();
    assert_eq!(f.read(None, 128), before);
    assert_eq!(
        f.read(Some(&before["nextCursor"]), 128)["reason"],
        "invalid"
    );
    assert_ne!(first.id, second.id);
}

#[test]
fn retention_loss_cannot_silently_resume() {
    let f = Fixture::new();
    let one = f.send("one");
    f.send("two");
    f.registry
        .acknowledge_message(f.recipient.id, one.id)
        .unwrap();
    let first = f.read(None, 1);
    fs::remove_file(f.archive().join(format!("{}.json", one.id))).unwrap();
    assert_eq!(
        f.read(Some(&first["nextCursor"]), 128),
        serde_json::json!({"status":"gap","reason":"changed"})
    );
    assert_eq!(f.read(None, 128)["reason"], "changed");
}
