//! Manual, unprivileged JSON-lines harness for Apollo's advisory behavior twin.
//! No collection, implicit persistence, daemon IPC or side-effectful actions.
//! Private local storage is enabled only by the explicit --persist argument.

#[path = "apollo-behavior-lab/store.rs"]
mod store;

use std::io::{self, BufRead, Write};

use apollo_engine::engine::personal_behavior::{
    BehaviorCorrection, BehaviorExample, BehaviorModel, WorkContext, WorkStrategy, WorkTask,
    MAX_BEHAVIOR_STATE_BYTES,
};
use serde::Deserialize;
use serde_json::{json, Value};
use store::{is_indeterminate_commit, BehaviorDiskStore};

const MAX_REQUEST_BYTES: usize = MAX_BEHAVIOR_STATE_BYTES + 4096;

#[derive(Debug, Deserialize)]
#[serde(tag = "command", rename_all = "kebab-case", deny_unknown_fields)]
enum Request {
    AuthorizeSource {
        source_id: String,
        source_revision: u64,
        learn: bool,
        recommend: bool,
    },
    Learn {
        example: BehaviorExample,
    },
    Advise {
        task: WorkTask,
        context: WorkContext,
    },
    Correct {
        correction: BehaviorCorrection,
    },
    ClearCorrection {
        source_id: String,
        source_revision: u64,
        task: WorkTask,
        context: WorkContext,
        strategy: WorkStrategy,
    },
    ForgetSource {
        source_id: String,
    },
    ForgetAll,
    SuspendAll,
    ExportState,
    ImportState {
        state: Value,
    },
}

fn handle(input: &str, model: &mut BehaviorModel) -> Value {
    if input.len() > MAX_REQUEST_BYTES {
        return json!({"ok": false, "error": "request-too-large"});
    }
    let request: Request = match serde_json::from_str(input) {
        Ok(request) => request,
        Err(_) => return json!({"ok": false, "error": "invalid-request"}),
    };
    let result: Result<Value, &'static str> = match request {
        Request::AuthorizeSource {
            source_id,
            source_revision,
            learn,
            recommend,
        } => model
            .authorize_source(&source_id, source_revision, learn, recommend)
            .map(|()| json!({"authorized": true}))
            .map_err(|_| "source-authorization-rejected"),
        Request::Learn { example } => model
            .learn(example)
            .map(|()| json!({"event_count": model.event_count()}))
            .map_err(|_| "example-rejected"),
        Request::Advise { task, context } => Ok(json!(model.advise(task, context))),
        Request::Correct { correction } => model
            .correct(correction)
            .map(|()| json!({"corrected": true}))
            .map_err(|_| "correction-rejected"),
        Request::ClearCorrection {
            source_id,
            source_revision,
            task,
            context,
            strategy,
        } => model
            .clear_correction(&source_id, source_revision, task, context, strategy)
            .map(|cleared| json!({"cleared": cleared}))
            .map_err(|_| "correction-rejected"),
        Request::ForgetSource { source_id } => {
            Ok(json!({"forgot_source": model.forget_source(&source_id)}))
        }
        Request::ForgetAll => {
            model.forget_all();
            Ok(json!({"forgot_all": true}))
        }
        Request::SuspendAll => {
            model.suspend_all();
            Ok(json!({"suspended": true}))
        }
        Request::ExportState => model
            .to_json()
            .and_then(|encoded| {
                serde_json::from_str::<Value>(&encoded).map_err(|_| {
                    apollo_engine::engine::personal_behavior::BehaviorError::InvalidState
                })
            })
            .map(|state| json!({"state": state}))
            .map_err(|_| "export-unavailable"),
        Request::ImportState { state } => BehaviorModel::from_json(&state.to_string())
            .map(|restored| {
                *model = restored;
                json!({"imported": true, "new_authorization_required": true})
            })
            .map_err(|_| "import-rejected"),
    };
    match result {
        Ok(value) => json!({"ok": true, "result": value}),
        Err(error) => json!({"ok": false, "error": error}),
    }
}

fn changes_persisted_state(input: &str) -> bool {
    match serde_json::from_str::<Request>(input) {
        Ok(Request::Advise { .. } | Request::ExportState | Request::SuspendAll) | Err(_) => false,
        Ok(_) => true,
    }
}

fn handle_persisted(
    input: &str,
    model: &mut BehaviorModel,
    store: Option<&BehaviorDiskStore>,
) -> io::Result<Value> {
    // Historical model-only exports can contain sources already erased by
    // forget-source/all. They are safe for an ephemeral manual sandbox but
    // MUST NOT replace the canonical persisted model after a later restart.
    if store.is_some()
        && input.len() <= MAX_REQUEST_BYTES
        && matches!(
            serde_json::from_str::<Request>(input),
            Ok(Request::ImportState { .. })
        )
    {
        return Ok(json!({"ok":false,"error":"persistent-import-disabled"}));
    }
    let before = store.map(|_| model.clone());
    let reply = handle(input, model);
    if reply["ok"] == true && changes_persisted_state(input) {
        if let Some(store) = store {
            if let Err(error) = store.save(model) {
                if is_indeterminate_commit(&error) {
                    model.suspend_all();
                    // Caller's input loop propagates this error and exits
                    // without another request or success reply.
                    return Err(io::Error::other(
                        "persistent commit indeterminate; restart required",
                    ));
                }
                if let Some(previous) = before {
                    *model = previous;
                }
                return Ok(json!({"ok": false, "error": "state-save-failed"}));
            }
        }
    }
    Ok(reply)
}

/// Read and consume exactly one line while retaining no more than the
/// request cap; a rejected giant line cannot poison the next command.
fn next_line<R: BufRead>(reader: &mut R) -> io::Result<Option<Result<String, &'static str>>> {
    let mut bytes = Vec::new();
    let mut oversized = false;
    let mut seen = false;
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            if !seen {
                return Ok(None);
            }
            break;
        }
        seen = true;
        let count = buffer
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|idx| idx + 1)
            .unwrap_or(buffer.len());
        let complete = buffer[count - 1] == b'\n';
        if !oversized {
            let room = (MAX_REQUEST_BYTES + 1).saturating_sub(bytes.len());
            bytes.extend_from_slice(&buffer[..count.min(room)]);
            oversized = bytes.len() > MAX_REQUEST_BYTES || count > room;
        }
        reader.consume(count);
        if complete {
            break;
        }
    }
    if oversized {
        return Ok(Some(Err("request-too-large")));
    }
    Ok(Some(
        String::from_utf8(bytes).map_err(|_| "invalid-request"),
    ))
}

fn main() -> io::Result<()> {
    let mut arguments = std::env::args().skip(1);
    let first = arguments.next();
    if matches!(first.as_deref(), Some("--help" | "-h")) && arguments.next().is_none() {
        println!(
            "Apollo Behavior Lab (manual, advisory-only)\n\
             Reads one JSON command per line; replies with one JSON object per line.\n\
             Nothing is collected or saved automatically. Grants last only for this process.\n\
             Add --persist to save opt-in data under a private user Library folder.\n\
             Example commands:\n\
             {{\"command\":\"authorize-source\",\"source_id\":\"manual\",\"source_revision\":1,\"learn\":true,\"recommend\":true}}\n\
             {{\"command\":\"learn\",\"example\":{{\"event_id\":1,\"source_id\":\"manual\",\"source_revision\":1,\"source_sequence\":1,\"task\":\"debug\",\"context\":\"ambiguous\",\"strategy\":\"gather-evidence\",\"origin\":\"user-demonstration\",\"feedback\":\"helpful\"}}}}\n\
             {{\"command\":\"advise\",\"task\":\"debug\",\"context\":\"ambiguous\"}}\n\
             Other commands: correct, clear-correction, forget-source, forget-all, suspend-all, export-state, import-state."
        );
        return Ok(());
    }
    let persist = matches!(first.as_deref(), Some("--persist")) && arguments.next().is_none();
    if first.is_some() && !persist {
        eprintln!("Usage: apollo-behavior-lab [--help|--persist]");
        std::process::exit(2);
    }
    #[cfg(unix)]
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("Apollo Behavior Lab must run in an ordinary user session");
        std::process::exit(1);
    }
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let stdout = io::stdout();
    let mut output = stdout.lock();
    let disk_store = if persist {
        Some(BehaviorDiskStore::open_default()?)
    } else {
        None
    };
    let mut model = match disk_store.as_ref() {
        Some(store) => store.load()?,
        None => BehaviorModel::default(),
    };
    // Local terminal/testing harness only; a future authenticated broker
    // supplies bounded streaming and per-UID session provenance.
    while let Some(line) = next_line(&mut input)? {
        let reply = match line {
            Ok(input) => handle_persisted(&input, &mut model, disk_store.as_ref())?,
            Err(error) => json!({"ok": false, "error": error}),
        };
        serde_json::to_writer(&mut output, &reply).map_err(io::Error::other)?;
        output.write_all(b"\n")?;
        output.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn authorize(model: &mut BehaviorModel) {
        let answer = handle(
            r#"{"command":"authorize-source","source_id":"manual","source_revision":1,"learn":true,"recommend":true}"#,
            model,
        );
        assert_eq!(answer["ok"], true);
    }

    fn demonstration() -> &'static str {
        r#"{"command":"learn","example":{"event_id":1,"source_id":"manual","source_revision":1,"source_sequence":1,"task":"debug","context":"ambiguous","strategy":"gather-evidence","origin":"user-demonstration","feedback":"helpful"}}"#
    }

    #[test]
    fn l01_manual_session_can_learn_then_imitate() {
        let mut model = BehaviorModel::default();
        assert_eq!(handle(demonstration(), &mut model)["ok"], false);
        authorize(&mut model);
        assert_eq!(handle(demonstration(), &mut model)["ok"], true);
        let answer = handle(
            r#"{"command":"advise","task":"debug","context":"ambiguous"}"#,
            &mut model,
        );
        assert_eq!(answer["result"]["imitation"]["strategy"], "gather-evidence");
    }

    #[test]
    fn l02_correction_and_forget_revoke_advice() {
        let mut model = BehaviorModel::default();
        authorize(&mut model);
        handle(demonstration(), &mut model);
        let correction = r#"{"command":"correct","correction":{"source_id":"manual","source_revision":1,"task":"debug","context":"ambiguous","strategy":"outline","kind":"prefer"}}"#;
        assert_eq!(handle(correction, &mut model)["ok"], true);
        let query = r#"{"command":"advise","task":"debug","context":"ambiguous"}"#;
        assert_eq!(
            handle(query, &mut model)["result"]["imitation"]["strategy"],
            "outline"
        );
        assert_eq!(
            handle(
                r#"{"command":"forget-source","source_id":"manual"}"#,
                &mut model
            )["ok"],
            true
        );
        assert_eq!(
            handle(query, &mut model)["result"]["insufficient_evidence"],
            true
        );
    }

    #[test]
    fn l03_export_import_requires_fresh_grant() {
        let mut original = BehaviorModel::default();
        authorize(&mut original);
        handle(demonstration(), &mut original);
        let state =
            handle(r#"{"command":"export-state"}"#, &mut original)["result"]["state"].clone();
        let mut model = BehaviorModel::default();
        let imported = handle(
            &json!({"command": "import-state", "state": state}).to_string(),
            &mut model,
        );
        assert_eq!(imported["ok"], true);
        let query = r#"{"command":"advise","task":"debug","context":"ambiguous"}"#;
        assert_eq!(
            handle(query, &mut model)["result"]["insufficient_evidence"],
            true
        );
        authorize(&mut model);
        assert_eq!(
            handle(query, &mut model)["result"]["imitation"]["strategy"],
            "gather-evidence"
        );
    }

    #[test]
    fn l04_bad_requests_do_not_echo_payload_or_mutate_model() {
        let mut model = BehaviorModel::default();
        let bad = r#"{"command":"authorize-source","source_id":"canary-secret-123","source_revision":1,"learn":true,"recommend":true,"execute":true}"#;
        let response = handle(bad, &mut model).to_string();
        assert!(!response.contains("canary-secret-123"));
        assert!(response.contains("invalid-request"));
        assert_eq!(model.event_count(), 0);
        assert_eq!(
            handle(&"X".repeat(MAX_REQUEST_BYTES + 1), &mut model)["error"],
            "request-too-large"
        );
    }

    #[test]
    fn l04_oversized_line_is_drained_without_losing_next_command() {
        let too_large = "x".repeat(MAX_REQUEST_BYTES + 10);
        let content = format!("{too_large}\n{{\"command\":\"forget-all\"}}\n");
        let mut input = io::Cursor::new(content.as_bytes());
        assert_eq!(
            next_line(&mut input).unwrap(),
            Some(Err("request-too-large"))
        );
        let following = next_line(&mut input).unwrap().unwrap().unwrap();
        assert_eq!(following.trim(), r#"{"command":"forget-all"}"#);
        assert_eq!(next_line(&mut input).unwrap(), None);
    }

    #[test]
    fn s06_failed_persistence_does_not_claim_or_keep_mutation() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::TempDir::new().unwrap();
        let disk = BehaviorDiskStore::open_for_home(home.path()).unwrap();
        let private_dir = home.path().join("Library/Application Support/Apollo");
        fs::set_permissions(&private_dir, fs::Permissions::from_mode(0o500)).unwrap();
        let mut model = BehaviorModel::default();
        let reply = handle_persisted(
            r#"{"command":"authorize-source","source_id":"manual","source_revision":1,"learn":true,"recommend":true}"#,
            &mut model,
            Some(&disk),
        ).unwrap();
        fs::set_permissions(&private_dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(reply["ok"], false);
        assert_eq!(reply["error"], "state-save-failed");
        assert_eq!(model.event_count(), 0);
        assert_eq!(
            model.to_json().unwrap(),
            BehaviorModel::default().to_json().unwrap()
        );
    }

    #[test]
    fn l05_stale_import_after_durable_forget_is_rejected_without_rewrite() {
        use std::fs;
        let home = tempfile::TempDir::new().unwrap();
        let disk = BehaviorDiskStore::open_for_home(home.path()).unwrap();
        let mut model = BehaviorModel::default();
        let grant = r#"{"command":"authorize-source","source_id":"manual","source_revision":1,"learn":true,"recommend":true}"#;
        assert_eq!(
            handle_persisted(grant, &mut model, Some(&disk)).unwrap()["ok"],
            true
        );
        assert_eq!(
            handle_persisted(demonstration(), &mut model, Some(&disk)).unwrap()["ok"],
            true
        );
        let legacy_snapshot =
            handle(r#"{"command":"export-state"}"#, &mut model)["result"]["state"].clone();
        assert_eq!(
            handle_persisted(r#"{"command":"forget-all"}"#, &mut model, Some(&disk)).unwrap()["ok"],
            true
        );
        let before = fs::read(
            home.path()
                .join("Library/Application Support/Apollo/behavior-lab-v1.json"),
        )
        .unwrap();
        let request = json!({"command":"import-state","state":legacy_snapshot}).to_string();
        let rejected = handle_persisted(&request, &mut model, Some(&disk)).unwrap();
        assert_eq!(rejected["ok"], false);
        assert_eq!(rejected["error"], "persistent-import-disabled");
        assert_eq!(model.event_count(), 0);
        assert_eq!(disk.load_joint().unwrap().0.event_count(), 0);
        assert_eq!(
            fs::read(
                home.path()
                    .join("Library/Application Support/Apollo/behavior-lab-v1.json")
            )
            .unwrap(),
            before
        );
        // Non-persistent manual research still accepts the same exported
        // state but never restores a runtime Learn/Recommend permission.
        let mut ephemeral = BehaviorModel::default();
        assert_eq!(handle(&request, &mut ephemeral)["ok"], true);
        assert_eq!(ephemeral.event_count(), 1);
        assert!(
            ephemeral
                .advise(WorkTask::Debug, WorkContext::Ambiguous)
                .insufficient_evidence
        );
    }
}
