//! Exact local filesystem effects observed by the existing TF native executor.
//! A historical effect disposition is not proof of current artifact contents.
//! Never clear an interrupted dispatch from a later matching file.
use super::*;
use crate::modules::tf_operations::TfOperation;
#[cfg(windows)]
use crate::modules::tf_operations::{TfOperationReceipt, TfOperationRequest};

const TOOL: &str = "tf.filesystem.v1";

pub(crate) fn supported(operation: TfOperation) -> bool {
    matches!(
        operation,
        TfOperation::FileCreate
            | TfOperation::FileReplace
            | TfOperation::FilePatch
            | TfOperation::FileDelete
            | TfOperation::DirectoryCreate
            | TfOperation::FileMove
    )
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Intent {
    operation: TfOperation,
    root_digest: String,
    cwd_digest: String,
    path_digests: Vec<String>,
    request_digest: String,
    policy_digest: String,
    expected_before: Option<String>,
    expected_after: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ObservedReceipt {
    digest: String,
    started_at: u64,
    ended_at: u64,
    terminal: String,
    effect: String,
    attempted: bool,
    before_sha256: Option<String>,
    intended_sha256: Option<String>,
    after_sha256: Option<String>,
    before_exists: Option<bool>,
    after_exists: Option<bool>,
    source_after_exists: Option<bool>,
    destination_before_exists: Option<bool>,
    bytes_affected: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Observation {
    intent: Intent,
    receipt: Option<ObservedReceipt>,
}

fn valid_intent(intent: &Intent) -> bool {
    let op = intent.operation;
    supported(op)
        && [
            &intent.root_digest,
            &intent.cwd_digest,
            &intent.request_digest,
            &intent.policy_digest,
        ]
        .into_iter()
        .all(|value| valid_hash(value))
        && intent.path_digests.len() == if op == TfOperation::FileMove { 2 } else { 1 }
        && intent.path_digests.iter().all(|value| valid_hash(value))
        && intent.path_digests.iter().collect::<BTreeSet<_>>().len() == intent.path_digests.len()
        && if matches!(op, TfOperation::FileCreate | TfOperation::DirectoryCreate) {
            intent.expected_before.is_none()
        } else {
            intent.expected_before.as_deref().is_some_and(valid_hash)
        }
        && match op {
            TfOperation::FileCreate | TfOperation::FileReplace => {
                intent.expected_after.as_deref().is_some_and(valid_hash)
            }
            TfOperation::FileMove => intent.expected_after == intent.expected_before,
            _ => intent.expected_after.is_none(),
        }
}

fn receipt_disposition(
    intent: &Intent,
    receipt: &ObservedReceipt,
) -> Option<(&'static str, &'static str)> {
    if !valid_hash(&receipt.digest)
        || receipt.started_at > receipt.ended_at
        || [
            &receipt.before_sha256,
            &receipt.intended_sha256,
            &receipt.after_sha256,
        ]
        .into_iter()
        .any(|value| value.as_deref().is_some_and(|value| !valid_hash(value)))
        || receipt
            .bytes_affected
            .is_some_and(|bytes| bytes > 1024 * 1024)
    {
        return None;
    }
    match (
        receipt.effect.as_str(),
        receipt.terminal.as_str(),
        receipt.attempted,
    ) {
        ("NoEffect", "conflict", false) => return Some(("failed", "none")),
        ("NoEffect", "cancelled_before_effect", false) => return Some(("cancelled", "none")),
        ("Unknown", "failed" | "verification_failed", true) => return Some(("failed", "unknown")),
        ("Observed", "completed", true) => {}
        _ => return None,
    }
    let op = intent.operation;
    if receipt.before_exists
        != Some(!matches!(
            op,
            TfOperation::FileCreate | TfOperation::DirectoryCreate
        ))
        || receipt.before_sha256 != intent.expected_before
    {
        return None;
    }
    let verified = match op {
        TfOperation::FileCreate | TfOperation::FileReplace | TfOperation::FilePatch => {
            receipt.after_exists == Some(true)
                && receipt.source_after_exists.is_none()
                && receipt.destination_before_exists.is_none()
                && receipt
                    .bytes_affected
                    .is_some_and(|bytes| bytes <= 512 * 1024)
                && receipt.intended_sha256.as_deref().is_some_and(valid_hash)
                && receipt.after_sha256 == receipt.intended_sha256
                && intent
                    .expected_after
                    .as_ref()
                    .is_none_or(|expected| receipt.after_sha256.as_ref() == Some(expected))
        }
        TfOperation::FileDelete => {
            receipt.after_exists == Some(false)
                && receipt.source_after_exists == Some(false)
                && receipt.destination_before_exists.is_none()
                && receipt.after_sha256.is_none()
                && receipt.intended_sha256.is_none()
                && receipt.bytes_affected.is_some()
        }
        TfOperation::DirectoryCreate => {
            receipt.after_exists == Some(true)
                && receipt.source_after_exists.is_none()
                && receipt.destination_before_exists.is_none()
                && receipt.after_sha256.is_none()
                && receipt.intended_sha256.is_none()
                && receipt.bytes_affected.is_none()
        }
        TfOperation::FileMove => {
            receipt.after_exists == Some(true)
                && receipt.source_after_exists == Some(false)
                && receipt.destination_before_exists == Some(false)
                && receipt.after_sha256 == intent.expected_before
                && receipt.intended_sha256.is_none()
                && receipt.bytes_affected.is_some()
        }
        _ => false,
    };
    verified.then_some(("succeeded", "reconciled"))
}

pub(super) fn valid_record(record: &Record) -> bool {
    let Some(observation) = &record.native_file else {
        return record.tool.id != TOOL && record.effect != "reconciled";
    };
    let Some(request_id) = record.native_id.as_deref() else {
        return false;
    };
    if bounded(request_id, 128).is_err()
        || record.id != format!("tf-file-{}", digest(request_id.as_bytes()))
        || record.approval.as_deref() != Some(&digest(format!("approval:{request_id}").as_bytes()))
        || record.tool.id != TOOL
        || record.tool.version != 1
        || record.tool.hash != digest(TOOL.as_bytes())
        || record.kind != "native"
        || record.test
        || record.run_id.is_none()
        || record.permissions != ["write-files"]
        || record.native_build.is_some()
        || record.result.is_some()
        || !valid_intent(&observation.intent)
        || hash(&observation.intent).ok().as_deref() != Some(record.arguments_hash.as_str())
        || record.transitions.first().map(|(_, at)| *at) != Some(record.created_at)
        || record.transitions.last().map(|(_, at)| *at) != Some(record.updated_at)
        || record
            .transitions
            .windows(2)
            .any(|window| window[0].1 > window[1].1)
    {
        return false;
    }
    let transitions: Vec<&str> = record
        .transitions
        .iter()
        .map(|(state, _)| state.as_str())
        .collect();
    match &observation.receipt {
        None => matches!(
            (
                record.state.as_str(),
                record.effect.as_str(),
                transitions.as_slice()
            ),
            ("approved", "none", ["approved"])
                | ("running", "possible", ["approved", "running"])
                | ("interrupted", "none", ["approved", "interrupted"])
                | (
                    "interrupted",
                    "unknown",
                    ["approved", "running", "interrupted"]
                )
        ),
        Some(receipt) => {
            record.created_at >= record.run_id.unwrap_or(u64::MAX)
                && receipt.started_at >= record.run_id.unwrap_or(u64::MAX)
                && record
                    .transitions
                    .get(1)
                    .is_some_and(|(_, at)| *at <= receipt.ended_at)
                && receipt.ended_at <= record.updated_at
                && receipt_disposition(&observation.intent, receipt)
                    == Some((record.state.as_str(), record.effect.as_str()))
                && transitions == ["approved", "running", record.state.as_str()]
        }
    }
}

/// Review an already acknowledged ledger projection. This is a historical
/// disposition proof only. Current deliverables are independently assessed
/// against their explicit criteria, not inferred from a mutation receipt.
pub(in crate::modules::conversation_memory) fn review_effect(
    meta: &Value,
    effect: &Value,
    root: Option<&Path>,
) -> Result<Option<Value>> {
    if effect["effect"] != "reconciled" || effect["attribution"] != "mission" {
        return Ok(None);
    }
    let Some(root_digest) = root
        .and_then(Path::to_str)
        .map(|path| digest(path.as_bytes()))
    else {
        return Ok(None);
    };
    if effect["sessionId"] != meta["id"]
        || effect["workspaceId"] != meta["run"]["workspaceId"]
        || effect["missionId"] != meta["mission"]["id"]
        || effect["test"] != false
        || effect["kind"] != "native"
        || effect["state"] != "succeeded"
        || !effect["taskId"].is_null()
        || effect["tool"]["id"] != TOOL
        || effect["tool"]["version"] != 1
        || effect["tool"]["hash"] != digest(TOOL.as_bytes())
        || effect["permissions"] != json!(["write-files"])
        || !effect["receiptDigest"].as_str().is_some_and(valid_hash)
    {
        return Ok(None);
    }
    let observation: Observation = serde_json::from_value(effect["nativeFile"].clone())
        .map_err(|_| "native-file-projection-invalid")?;
    let Some(receipt) = observation.receipt.as_ref() else {
        return Ok(None);
    };
    let Some(request_id) = effect["nativeId"].as_str() else {
        return Ok(None);
    };
    let (Some(run), Some(generation), Some(created), Some(updated), Some(ended)) = (
        effect["runId"].as_u64(),
        effect["executionGeneration"].as_u64(),
        effect["createdAt"].as_u64(),
        effect["updatedAt"].as_u64(),
        meta["run"]["endedAt"].as_u64(),
    ) else {
        return Ok(None);
    };
    let Some(revision) = meta["mission"]["runStarts"]
        .as_array()
        .and_then(|starts| starts.iter().position(|start| start.as_u64() == Some(run)))
        .map(|index| index as u64 + 1)
    else {
        return Ok(None);
    };
    let execution = json!({"missionId":effect["missionId"],"missionRevision":revision,
        "executionGeneration":generation,"startedAt":run});
    let transitions = effect["transitions"].as_array();
    let transition_order = transitions.is_some_and(|rows| {
        rows.len() == 3
            && rows[0] == json!(["approved", created])
            && rows[1][0] == "running"
            && rows[1][1]
                .as_u64()
                .is_some_and(|at| at >= created && at <= receipt.ended_at)
            && rows[2] == json!(["succeeded", updated])
    });
    if bounded(request_id, 128).is_err()
        || effect["id"] != format!("tf-file-{}", digest(request_id.as_bytes()))
        || effect["approval"] != digest(format!("approval:{request_id}").as_bytes())
        || !valid_intent(&observation.intent)
        || effect["argumentsHash"] != hash(&observation.intent)?
        || observation.intent.root_digest != root_digest
        || receipt_disposition(&observation.intent, receipt) != Some(("succeeded", "reconciled"))
        || !mission::accepts_execution(meta, &execution)?
        || !transition_order
        || created < run
        || receipt.started_at < run
        || receipt.ended_at > updated
        || updated > ended
    {
        return Ok(None);
    }
    Ok(Some(json!({
        "authority":"native-filesystem-observation-v1",
        "effectId":effect["id"], "effectReceiptDigest":effect["receiptDigest"],
        "sessionId":effect["sessionId"],"workspaceId":effect["workspaceId"],
        "execution":execution,"argumentsDigest":effect["argumentsHash"],
        "intent":observation.intent,"receipt":receipt,
    })))
}

pub(in crate::modules::conversation_memory) fn compact_context(effect: &mut Value) {
    if let Some(full) = effect.get("nativeFile") {
        effect["nativeFile"] = json!({
            "operation":full["intent"]["operation"],
            "terminal":full["receipt"]["terminal"],
            "attempted":full["receipt"]["attempted"],
            "observationDigest":full["receipt"]["digest"],
        });
        if let Some(fields) = effect.as_object_mut() {
            fields.remove("nativeId");
        }
    }
}

#[cfg(windows)]
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Capture {
    scope: native_build::BuildScope,
    owner: Access,
    root: PathBuf,
    task: Option<String>,
    observation: Observation,
}

#[cfg(windows)]
impl Capture {
    pub(crate) fn approval_summary(&self) -> String {
        format!("Session: {:?}\nRun: {}\nMission: {:?}\nExecution generation: {:?}\nNative filesystem effect will be admitted before dispatch.\n",
            self.scope.session_id, self.scope.run_id, self.scope.mission_id, self.scope.execution_generation)
    }
}

#[cfg(windows)]
fn path_digest(path: &Path) -> Result<String> {
    Ok(digest(
        path.to_str().ok_or("native-file-path-not-utf8")?.as_bytes(),
    ))
}

#[cfg(windows)]
fn intent(
    request: &TfOperationRequest,
    root: &Path,
    cwd: &Path,
    paths: &[PathBuf],
    policy: String,
) -> Result<Intent> {
    let before = request
        .expected_sha256
        .as_ref()
        .map(|value| value.to_ascii_lowercase());
    let after = match request.operation {
        TfOperation::FileCreate | TfOperation::FileReplace => Some(digest(
            request
                .content
                .as_deref()
                .ok_or("native-file-content-missing")?
                .as_bytes(),
        )),
        TfOperation::FileMove => before.clone(),
        _ => None,
    };
    let intent = Intent {
        operation: request.operation,
        root_digest: path_digest(root)?,
        cwd_digest: path_digest(cwd)?,
        path_digests: paths
            .iter()
            .map(|path| path_digest(path))
            .collect::<Result<Vec<_>>>()?,
        request_digest: hash(request)?,
        policy_digest: policy,
        expected_before: before,
        expected_after: after,
    };
    if !valid_intent(&intent) {
        return Err("native-file-intent-invalid".into());
    }
    Ok(intent)
}

#[cfg(windows)]
pub(crate) fn capture(
    app: &tauri::AppHandle,
    scope: &native_build::BuildScope,
    request: &TfOperationRequest,
    root: &Path,
    cwd: &Path,
    paths: &[PathBuf],
) -> Result<Capture> {
    native_build::with_authority(
        app,
        scope,
        &request.actor,
        root,
        |owner, originals, policy| {
            Ok(Capture {
                scope: scope.clone(),
                owner,
                root: root.into(),
                task: originals.meta["run"]["peerTaskId"]
                    .as_str()
                    .map(str::to_owned),
                observation: Observation {
                    intent: intent(request, root, cwd, paths, policy)?,
                    receipt: None,
                },
            })
        },
    )
}

#[cfg(windows)]
fn approved_record(capture: &Capture, request_id: &str) -> Result<Record> {
    let at = now();
    let record = Record {
        id: format!("tf-file-{}", digest(request_id.as_bytes())),
        epoch: MEMORY_EPOCH.clone(),
        window: "native-filesystem".into(),
        session_id: capture.owner.session.clone(),
        workspace_id: capture.owner.workspace.clone(),
        agent_id: capture.owner.agent.clone(),
        run_id: capture.owner.run,
        mission_id: capture.scope.mission_id.clone(),
        execution_generation: capture.scope.execution_generation,
        task_id: capture.task.clone(),
        tool: Reference {
            id: TOOL.into(),
            version: 1,
            hash: digest(TOOL.as_bytes()),
        },
        tool_name: "Native filesystem mutation".into(),
        kind: "native".into(),
        arguments_hash: hash(&capture.observation.intent)?,
        permissions: vec!["write-files".into()],
        test: false,
        state: "approved".into(),
        effect: "none".into(),
        created_at: at,
        updated_at: at,
        approval: Some(digest(format!("approval:{request_id}").as_bytes())),
        native_id: Some(request_id.into()),
        result: None,
        error: None,
        transitions: vec![("approved".into(), at)],
        confinement: None,
        function: None,
        mcp: None,
        native_build: None,
        native_file: Some(capture.observation.clone()),
    };
    if !valid_record(&record) {
        return Err("native-file-record-invalid".into());
    }
    Ok(record)
}

#[cfg(windows)]
fn finish_record(
    record: &mut Record,
    original: &Record,
    receipt: &TfOperationReceipt,
    attempted: bool,
) -> Result<()> {
    same_capture(record, original)?;
    let observation = record
        .native_file
        .as_ref()
        .ok_or("native-file-observation-missing")?;
    let intent = &observation.intent;
    let paths: Vec<_> = receipt
        .canonical_paths
        .iter()
        .map(|path| digest(path.as_bytes()))
        .collect();
    let affected: Vec<_> = receipt
        .affected_resources
        .iter()
        .map(|path| digest(path.as_bytes()))
        .collect();
    if record.state != "running"
        || record.effect != "possible"
        || record.approval != original.approval
        || record.native_id != original.native_id
        || record.native_id.as_deref() != Some(receipt.request_id.as_str())
        || receipt.approval_id.as_deref() != Some(&format!("approval:{}", receipt.request_id))
        || receipt.tool_id != "tf.operation.v1"
        || receipt.command_adapter != "native_filesystem"
        || receipt.operation != intent.operation
        || receipt.actor != original.agent_id
        || digest(receipt.command_cwd.as_bytes()) != intent.cwd_digest
        || paths != intent.path_digests
        || (receipt.effect_state == "Observed" && affected != paths)
        || receipt.pid.is_some()
        || receipt.exit_code.is_some()
        || receipt.executable.is_some()
        || !receipt.argv.is_empty()
        || receipt.auto_retry
        || (receipt.effect_state == "Unknown") == (receipt.uncertainty == "none")
    {
        return Err("native-file-receipt-mismatch".into());
    }
    let observed = ObservedReceipt {
        digest: hash(receipt)?,
        started_at: receipt.started_at,
        ended_at: receipt.ended_at,
        terminal: receipt.terminal.into(),
        effect: receipt.effect_state.into(),
        attempted,
        before_sha256: receipt.before_sha256.clone(),
        intended_sha256: receipt.intended_sha256.clone(),
        after_sha256: receipt.after_sha256.clone(),
        before_exists: receipt.before_exists,
        after_exists: receipt.after_exists,
        source_after_exists: receipt.source_after_exists,
        destination_before_exists: receipt.destination_before_exists,
        bytes_affected: receipt.bytes_affected,
    };
    let (state, effect) =
        receipt_disposition(intent, &observed).ok_or("native-file-disposition-invalid")?;
    let mut next = record.clone();
    next.native_file
        .as_mut()
        .ok_or("native-file-observation-missing")?
        .receipt = Some(observed);
    next.effect = effect.into();
    transition(
        &mut next,
        state,
        (state != "succeeded").then_some("native-file-operation-not-successful"),
    );
    if !valid_record(&next) {
        return Err("native-file-receipt-invalid".into());
    }
    *record = next;
    Ok(())
}

/// Caller holds the session and existing custom-tools gates. An approved
/// record and a separate possible-effect admission must both be durable
/// before any filesystem mutation. Receipt failure never acknowledges success.
#[cfg(windows)]
fn dispatch_locked(
    store: &session_file::SessionFile,
    path: &Path,
    original: Record,
    owner: impl Fn(&Record) -> Result<Access>,
    execute: impl FnOnce() -> (TfOperationReceipt, bool),
    persist: impl Fn(&Path, &[u8]) -> Result<()>,
) -> Result<TfOperationReceipt> {
    let mut ledger = read_ledger(store, path)?;
    store.verify_durable(path)?;
    append_native_browser_effect(&mut ledger, original.clone(), owner)?;
    native_build::persist_observation(store, path, &ledger, &persist)?;
    let row = ledger
        .records
        .last_mut()
        .ok_or("native-file-observation-missing")?;
    row.effect = "possible".into();
    transition(row, "running", None);
    native_build::persist_observation(store, path, &ledger, &persist)?;
    let (receipt, attempted) = execute();
    let row = ledger
        .records
        .last_mut()
        .ok_or("native-file-observation-missing")?;
    finish_record(row, &original, &receipt, attempted)?;
    native_build::persist_observation(store, path, &ledger, persist)?;
    Ok(receipt)
}

#[cfg(windows)]
pub(crate) fn dispatch(
    app: &tauri::AppHandle,
    capture: &Capture,
    request_id: &str,
    execute: impl FnOnce() -> (TfOperationReceipt, bool),
) -> Result<TfOperationReceipt> {
    // Hold current native ownership through the bounded local file effect and
    // receipt. Unlike unsandboxed processes this operation has no subprocess.
    native_build::with_authority(
        app,
        &capture.scope,
        &capture.owner.agent,
        &capture.root,
        |owner, originals, policy| {
            if owner != capture.owner
                || policy != capture.observation.intent.policy_digest
                || originals.meta["run"]["peerTaskId"].as_str() != capture.task.as_deref()
            {
                return Err("native-file-approval-source-changed".into());
            }
            let state = app.state::<MemoryState>();
            let lock = state.owner("custom-tools")?;
            let _guard = lock.lock().map_err(|_| "tool-execution-unavailable")?;
            let original = approved_record(capture, request_id)?;
            let id = original.id.clone();
            let receipt = dispatch_locked(
                &state.custom_tools,
                &path(app)?,
                original,
                |row| access(app, &row.session_id),
                execute,
                atomic_write,
            )?;
            let _ = app.emit(
                "clack:custom-tool-execution",
                json!({"sessionId":capture.owner.session,"id":id}),
            );
            Ok(receipt)
        },
    )
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::modules::tf_operations::{
        approve, cancel, execute, execute_file_fixture, prepare, TfOperationPrepared,
        TfOperationState,
    };
    use crate::modules::workspace::WorkspaceRegistry;
    use std::cell::Cell;

    struct Fixture {
        _dir: tempfile::TempDir,
        _ledger_dir: tempfile::TempDir,
        root: PathBuf,
        ledger: PathBuf,
        registry: WorkspaceRegistry,
        state: TfOperationState,
        owner: Access,
        scope: native_build::BuildScope,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let ledger_dir = tempfile::tempdir().unwrap();
            let registry = WorkspaceRegistry::default();
            registry.authorize(dir.path()).unwrap();
            let root = fs::canonicalize(dir.path()).unwrap();
            let run = now();
            let mission_id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".to_owned();
            let owner = Access {
                session: "native-file-test".into(),
                workspace: format!(
                    "local:{}",
                    crate::modules::fs::to_canon(&root).to_lowercase()
                ),
                agent: "native-test".into(),
                run: Some(run),
                mission: Some((mission_id.clone(), 1)),
            };
            Self {
                root,
                ledger: ledger_dir.path().join("tools.json"),
                _dir: dir,
                _ledger_dir: ledger_dir,
                registry,
                state: TfOperationState::default(),
                scope: native_build::BuildScope {
                    session_id: owner.session.clone(),
                    run_id: run,
                    mission_id: Some(mission_id),
                    execution_generation: Some(1),
                },
                owner,
            }
        }

        fn prepare(&self, mut args: Value) -> (TfOperationPrepared, Record) {
            args["actor"] = json!(self.owner.agent);
            args["workspaceRoot"] = json!(self._dir.path());
            args["cwd"] = json!(self._dir.path());
            let request: TfOperationRequest = serde_json::from_value(args).unwrap();
            let mut paths = vec![self.root.join(request.path.as_ref().unwrap())];
            if let Some(destination) = &request.destination {
                paths.push(self.root.join(destination));
            }
            let capture = Capture {
                scope: self.scope.clone(),
                owner: self.owner.clone(),
                root: self.root.clone(),
                task: None,
                observation: Observation {
                    intent: intent(
                        &request,
                        &self.root,
                        &self.root,
                        &paths,
                        digest(b"fixture policy"),
                    )
                    .unwrap(),
                    receipt: None,
                },
            };
            let prepared = prepare(request, &self.registry, &self.state).unwrap();
            // Headless fixture consent; production consent remains OS-owned.
            approve(&prepared.token, &self.state).unwrap();
            let record = approved_record(&capture, &prepared.request_id).unwrap();
            (prepared, record)
        }

        fn dispatch(&self, prepared: &TfOperationPrepared, record: Record) -> TfOperationReceipt {
            let store = session_file::SessionFile::default();
            dispatch_locked(
                &store,
                &self.ledger,
                record,
                |_| Ok(self.owner.clone()),
                || {
                    let receipt = execute(&prepared.token, &self.registry, &self.state).unwrap();
                    let attempted = receipt.effect_state != "NoEffect";
                    (receipt, attempted)
                },
                atomic_write,
            )
            .unwrap()
        }

        fn reopen(&self) -> Ledger {
            read_ledger(&session_file::SessionFile::default(), &self.ledger).unwrap()
        }

        fn meta(&self) -> Value {
            let mission = self.scope.mission_id.as_ref().unwrap();
            let run = self.scope.run_id;
            json!({"id":self.owner.session,"mission":{"id":mission,"revision":1,"generation":1,
                "runStarts":[run],"instructionIds":["one"]},"missionHistory":[],
                "profile":{"workspaceId":self.owner.workspace,"workspaceRoot":crate::modules::fs::to_canon(&self.root),"agentId":self.owner.agent},
                "run":{"state":"completed","missionId":mission,"missionRevision":1,"executionGeneration":1,
                    "startedAt":run,"endedAt":now(),"workspaceId":self.owner.workspace,
                    "workspaceRoot":crate::modules::fs::to_canon(&self.root),"agentId":self.owner.agent,"budget":{"phase":"complete"}}})
        }
    }

    #[test]
    fn all_six_actual_filesystem_effects_reopen_and_validate_exact_historical_disposition() {
        let fixture = Fixture::new();
        let owner = &fixture.owner;
        let mut stale = fixture.scope.clone();
        stale.execution_generation = Some(2);
        assert!(native_build::guard_scope(owner, &stale, &owner.agent).is_err());
        assert!(native_build::guard_scope(owner, &fixture.scope, "foreign").is_err());
        for args in [
            json!({"operation":"directory_create","path":"out"}),
            json!({"operation":"file_create","path":"out/note.txt","content":"one"}),
            json!({"operation":"file_replace","path":"out/note.txt","expectedSha256":digest(b"one"),"content":"two"}),
            json!({"operation":"file_patch","path":"out/note.txt","expectedSha256":digest(b"two"),"oldText":"two","newText":"three"}),
            json!({"operation":"file_move","path":"out/note.txt","destination":"out/moved.txt","expectedSha256":digest(b"three")}),
            json!({"operation":"file_delete","path":"out/moved.txt","expectedSha256":digest(b"three")}),
        ] {
            let (prepared, record) = fixture.prepare(args);
            let id = record.id.clone();
            let receipt = fixture.dispatch(&prepared, record.clone());
            assert_eq!(receipt.effect_state, "Observed", "{receipt:?}");
            assert_eq!(receipt.terminal, "completed");
            let ledger = fixture.reopen();
            let row = ledger.records.iter().find(|row| row.id == id).unwrap();
            assert_eq!(row.effect, "reconciled");
            assert_eq!(
                row.native_file
                    .as_ref()
                    .unwrap()
                    .receipt
                    .as_ref()
                    .unwrap()
                    .digest,
                hash(&receipt).unwrap()
            );
            assert!(!prunable(row, Err("owner unavailable".into())));
            assert!(execute(&prepared.token, &fixture.registry, &fixture.state).is_err());
            let duplicate = dispatch_locked(
                &session_file::SessionFile::default(),
                &fixture.ledger,
                record,
                |_| Ok(owner.clone()),
                || panic!("duplicate must not dispatch"),
                atomic_write,
            );
            assert!(duplicate.is_err());
        }
        assert!(fixture.root.join("out").is_dir());
        assert!(!fixture.root.join("out/note.txt").exists());
        assert!(!fixture.root.join("out/moved.txt").exists());
        let meta = fixture.meta();
        let (effects, unattributed) =
            project_mission_effects(&fixture.reopen(), &meta, &[]).unwrap();
        assert_eq!(effects.len(), 6);
        assert!(unattributed.is_empty());
        for effect in &effects {
            assert!(review_effect(&meta, effect, Some(&fixture.root))
                .unwrap()
                .is_some());
            let mut foreign = effect.clone();
            foreign["workspaceId"] = json!("local:foreign");
            assert!(review_effect(&meta, &foreign, Some(&fixture.root))
                .unwrap()
                .is_none());
            let mut wrong = effect.clone();
            wrong["nativeFile"]["intent"]["pathDigests"][0] = json!(digest(b"other path"));
            assert!(review_effect(&meta, &wrong, Some(&fixture.root))
                .unwrap()
                .is_none());
            let mut stale = effect.clone();
            stale["executionGeneration"] = json!(2);
            assert!(review_effect(&meta, &stale, Some(&fixture.root))
                .unwrap()
                .is_none());
        }
        let move_effect = effects
            .iter()
            .find(|effect| effect["nativeFile"]["intent"]["operation"] == "file_move")
            .unwrap();
        let mut partial = move_effect.clone();
        partial["nativeFile"]["receipt"]["sourceAfterExists"] = json!(true);
        assert!(review_effect(&meta, &partial, Some(&fixture.root))
            .unwrap()
            .is_none());
    }

    #[test]
    fn guardian_combines_actual_durable_file_effects_and_independent_current_criteria() {
        use crate::modules::conversation_memory::{mission_completion, mission_context};
        let fixture = Fixture::new();
        for (path, content) in [("report.txt", "report"), ("result.txt", "result")] {
            let (prepared, record) =
                fixture.prepare(json!({"operation":"file_create","path":path,"content":content}));
            assert_eq!(fixture.dispatch(&prepared, record).effect_state, "Observed");
        }
        let meta = fixture.meta();
        let transcript = json!({"revision":2,"messages":[
            {"id":"one","role":"user","parts":[{"type":"text","text":json!({
                "clackAcceptance":2,"workspaceId":fixture.owner.workspace,
                "requirements":[
                    {"id":"report","title":"Report","criteria":[{"id":"exact-report","condition":{"kind":"artifact-text-equals","path":"report.txt","text":"report"}}]},
                    {"id":"result","title":"Result","criteria":[{"id":"exact-result","condition":{"kind":"artifact-sha256","path":"result.txt","sha256":digest(b"result")}}]}
                ]
            }).to_string()}]},
            {"id":"answer","role":"assistant","parts":[{"type":"text","text":"Both files are complete."}]}
        ]});
        let mut projection = mission_context::project(
            &meta,
            &transcript,
            &json!({"revision":0,"todos":[]}),
            &json!({"revision":0,"tasks":[]}),
            std::slice::from_ref(&meta),
        )
        .unwrap();
        let (effects, unattributed) =
            project_mission_effects(&fixture.reopen(), &meta, &[]).unwrap();
        projection["toolEffects"] = json!(effects);
        projection["unattributedToolEffects"] = json!(unattributed);
        let review = |projection: &Value| {
            mission_completion::assess_with_registry(
                &meta,
                projection,
                &transcript,
                Some(&fixture.registry),
            )
            .unwrap()
        };
        let positive = review(&projection);
        assert_eq!(positive["outcome"], "verified", "{positive}");
        assert_eq!(positive["reconciledEffects"].as_array().unwrap().len(), 2);
        assert_eq!(
            positive["verification"]["criteria"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(review(&projection), positive);

        fs::write(fixture.root.join("result.txt"), "wrong").unwrap();
        let changed = review(&projection);
        assert_eq!(changed["outcome"], "failed");
        assert_ne!(positive["sourceDigest"], changed["sourceDigest"]);
        assert_eq!(positive["reconciledEffects"], changed["reconciledEffects"]);
        assert!(changed["obligations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == "exact-report" && row["state"] == "verified-complete"));
        assert!(changed["obligations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == "exact-result" && row["state"] == "failed"));
        fs::write(fixture.root.join("result.txt"), "result").unwrap();

        let mut substituted = projection.clone();
        substituted["toolEffects"][0]["nativeFile"]["intent"]["pathDigests"][0] =
            json!(digest(b"other"));
        assert_eq!(
            review(&substituted)["outcome"],
            "uncertain-external-outcome"
        );
        let mut unknown = projection.clone();
        unknown["toolEffects"][0]["effect"] = json!("unknown");
        assert_eq!(review(&unknown)["outcome"], "uncertain-external-outcome");
        let mut duplicate = projection.clone();
        duplicate["toolEffects"]
            .as_array_mut()
            .unwrap()
            .push(effects[0].clone());
        assert!(mission_completion::assess_with_registry(
            &meta,
            &duplicate,
            &transcript,
            Some(&fixture.registry)
        )
        .is_err());
    }

    #[test]
    fn admission_failures_prevent_dispatch_and_restart_does_not_clear_uncertainty() {
        let fixture = Fixture::new();
        // The first and second writes are independently acknowledged before
        // dispatch; a third-write failure occurs after actual file mutation.
        for fail_at in 1..=3 {
            let name = format!("file-{fail_at}.txt");
            let (prepared, record) =
                fixture.prepare(json!({"operation":"file_create","path":name,"content":"wanted"}));
            let id = record.id.clone();
            let calls = Cell::new(0);
            let dispatched = Cell::new(false);
            let result = dispatch_locked(
                &session_file::SessionFile::default(),
                &fixture.ledger,
                record,
                |_| Ok(fixture.owner.clone()),
                || {
                    dispatched.set(true);
                    let receipt =
                        execute(&prepared.token, &fixture.registry, &fixture.state).unwrap();
                    (receipt, true)
                },
                |path, bytes| {
                    calls.set(calls.get() + 1);
                    if calls.get() == fail_at {
                        return Err("injected disk failure".into());
                    }
                    atomic_write(path, bytes)
                },
            );
            assert!(result.is_err());
            assert_eq!(dispatched.get(), fail_at == 3);
            assert_eq!(fixture.root.join(&name).exists(), fail_at == 3);
            let mut ledger = fixture.reopen();
            let row = ledger.records.iter().find(|row| row.id == id);
            match fail_at {
                1 => assert!(row.is_none()),
                2 => assert_eq!(
                    (row.unwrap().state.as_str(), row.unwrap().effect.as_str()),
                    ("approved", "none")
                ),
                3 => assert_eq!(
                    (row.unwrap().state.as_str(), row.unwrap().effect.as_str()),
                    ("running", "possible")
                ),
                _ => unreachable!(),
            }
            if fail_at != 3 {
                assert!(cancel(&prepared.token, &fixture.state).unwrap());
            }
            if fail_at == 3 {
                assert!(recover(&mut ledger, "replacement-process"));
                native_build::persist_observation(
                    &session_file::SessionFile::default(),
                    &fixture.ledger,
                    &ledger,
                    atomic_write,
                )
                .unwrap();
                let row = fixture
                    .reopen()
                    .records
                    .into_iter()
                    .find(|row| row.id == id)
                    .unwrap();
                assert_eq!(
                    (row.state.as_str(), row.effect.as_str()),
                    ("interrupted", "unknown")
                );
                assert!(row.native_file.as_ref().unwrap().receipt.is_none());
                assert_eq!(
                    fs::read_to_string(fixture.root.join(&name)).unwrap(),
                    "wanted"
                );
                let (effects, _) =
                    project_mission_effects(&fixture.reopen(), &fixture.meta(), &[]).unwrap();
                let effect = effects.iter().find(|effect| effect["id"] == id).unwrap();
                assert!(review_effect(&fixture.meta(), effect, Some(&fixture.root))
                    .unwrap()
                    .is_none());
            }
        }
    }

    #[test]
    fn actual_failed_readback_partial_move_and_cancel_do_not_become_success() {
        let fixture = Fixture::new();
        let (prepared, record) = fixture.prepare(
            json!({"operation":"file_create","path":"cancelled.txt","content":"not written"}),
        );
        let store = session_file::SessionFile::default();
        let receipt = dispatch_locked(
            &store,
            &fixture.ledger,
            record,
            |_| Ok(fixture.owner.clone()),
            || {
                let receipt = execute_file_fixture(
                    &prepared.token,
                    &fixture.registry,
                    &fixture.state,
                    |cancelled| cancelled.store(true, Ordering::Release),
                    || panic!("cancelled mutation"),
                )
                .unwrap();
                (receipt, false)
            },
            atomic_write,
        )
        .unwrap();
        assert_eq!(receipt.terminal, "cancelled_before_effect");
        assert!(!fixture.root.join("cancelled.txt").exists());
        assert_eq!(fixture.reopen().records[0].effect, "none");

        let (prepared, record) = fixture
            .prepare(json!({"operation":"file_create","path":"changed.txt","content":"intended"}));
        let receipt = dispatch_locked(
            &store,
            &fixture.ledger,
            record,
            |_| Ok(fixture.owner.clone()),
            || {
                let receipt = execute_file_fixture(
                    &prepared.token,
                    &fixture.registry,
                    &fixture.state,
                    |_| {},
                    || fs::write(fixture.root.join("changed.txt"), "interfering writer").unwrap(),
                )
                .unwrap();
                (receipt, true)
            },
            atomic_write,
        )
        .unwrap();
        assert_eq!(receipt.terminal, "verification_failed");
        assert_eq!(fixture.reopen().records[1].effect, "unknown");

        fs::write(fixture.root.join("source.txt"), "move").unwrap();
        let (prepared, record) = fixture
            .prepare(json!({"operation":"file_move","path":"source.txt",
            "destination":"dest.txt","expectedSha256":digest(b"move")}));
        let receipt = dispatch_locked(
            &store,
            &fixture.ledger,
            record,
            |_| Ok(fixture.owner.clone()),
            || {
                let receipt = execute_file_fixture(
                    &prepared.token,
                    &fixture.registry,
                    &fixture.state,
                    |_| {},
                    || fs::write(fixture.root.join("source.txt"), "recreated").unwrap(),
                )
                .unwrap();
                (receipt, true)
            },
            atomic_write,
        )
        .unwrap();
        assert_eq!(receipt.terminal, "verification_failed");
        assert_eq!(
            fs::read_to_string(fixture.root.join("dest.txt")).unwrap(),
            "move"
        );
        assert_eq!(fixture.reopen().records[2].effect, "unknown");
    }
}
