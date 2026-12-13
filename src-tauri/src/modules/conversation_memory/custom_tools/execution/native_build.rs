//! Native observations from the existing pinned TF build executor. A completed
//! process is not proof of test semantics, confinement, or absence of effects.
use super::*;
use crate::modules::tf_operations::TfOperation;
#[cfg(windows)]
use crate::modules::tf_operations::TfOperationReceipt;

const TOOL: &str = "tf.build.v1";

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(not(windows), allow(dead_code))]
pub struct BuildScope {
    pub(super) session_id: String,
    pub(super) run_id: u64,
    pub(super) mission_id: Option<String>,
    pub(super) execution_generation: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Observation {
    command: String,
    criterion_bindings: Vec<String>,
    before_revision: Option<String>,
    receipt: Option<ObservedReceipt>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ObservedReceipt {
    digest: String,
    started_at: u64,
    ended_at: u64,
    terminal: String,
    exit_code: Option<i32>,
    process_started: bool,
    effect: String,
    after_revision: Option<String>,
    command_adapter: String,
    executable: Option<String>,
    argv: Vec<String>,
    stdout_digest: String,
    stderr_digest: String,
    stdout_bytes: usize,
    stderr_bytes: usize,
    stdout_truncated: bool,
    stderr_truncated: bool,
}

pub(crate) fn command(operation: TfOperation) -> Option<&'static str> {
    match operation {
        TfOperation::BuildTypecheck => Some("tf_build_run:build_typecheck"),
        TfOperation::BuildFrontend => Some("tf_build_run:build_frontend"),
        TfOperation::BuildCargoCheck => Some("tf_build_run:build_cargo_check"),
        TfOperation::BuildCargoTest => Some("tf_build_run:build_cargo_test"),
        TfOperation::BuildCargoBuild => Some("tf_build_run:build_cargo_build"),
        _ => None,
    }
}

fn supported(value: &str) -> bool {
    [
        TfOperation::BuildTypecheck,
        TfOperation::BuildFrontend,
        TfOperation::BuildCargoCheck,
        TfOperation::BuildCargoTest,
        TfOperation::BuildCargoBuild,
    ]
    .iter()
    .any(|op| command(*op) == Some(value))
}

fn pinned_identity(command: &str) -> Option<(&'static str, &'static [&'static str])> {
    Some(match command {
        "tf_build_run:build_typecheck" => {
            ("pinned_npm", &["run", "check-types", "--ignore-scripts"])
        }
        "tf_build_run:build_frontend" => ("pinned_npm", &["run", "build", "--ignore-scripts"]),
        "tf_build_run:build_cargo_check" => (
            "pinned_cargo",
            &[
                "check",
                "--locked",
                "--offline",
                "--manifest-path",
                "src-tauri/Cargo.toml",
            ],
        ),
        "tf_build_run:build_cargo_test" => (
            "pinned_cargo",
            &[
                "test",
                "--locked",
                "--offline",
                "--manifest-path",
                "src-tauri/Cargo.toml",
            ],
        ),
        "tf_build_run:build_cargo_build" => (
            "pinned_cargo",
            &[
                "build",
                "--locked",
                "--offline",
                "--manifest-path",
                "src-tauri/Cargo.toml",
            ],
        ),
        _ => return None,
    })
}

fn valid_process_identity(command: &str, receipt: &ObservedReceipt) -> bool {
    let Some((adapter, argv)) = pinned_identity(command) else {
        return false;
    };
    receipt.command_adapter == adapter
        && valid_hash(&receipt.stdout_digest)
        && valid_hash(&receipt.stderr_digest)
        && receipt.stdout_bytes <= 32 * 1024
        && receipt.stderr_bytes <= 32 * 1024
        && (if let Some(executable) = &receipt.executable {
            bounded(executable, 4096).is_ok() && receipt.argv == argv
        } else {
            !receipt.process_started && receipt.argv.is_empty()
        })
}

fn receipt_state(receipt: &ObservedReceipt) -> &'static str {
    match receipt.terminal.as_str() {
        "completed" if receipt.exit_code == Some(0) && receipt.process_started => "succeeded",
        "cancelled" | "cancelled_before_spawn" | "cancelled_before_effect" => "cancelled",
        "timed_out" => "timed-out",
        _ => "failed",
    }
}

pub(in crate::modules::conversation_memory) fn criterion_binding(
    record: &Value,
    criterion: &Value,
) -> Result<String> {
    hash(&json!({
        "requirementId":record["id"],"instructionId":record["instructionId"],
        "instructionDigest":record["sourceDigest"],"admission":record["execution"],
        "workspaceId":record["workspaceId"],"criterionId":criterion["id"],
        "condition":criterion["condition"],"requiredTaskIds":criterion["requiredTaskIds"]
    }))
}

fn valid_observation(observation: &Observation) -> bool {
    supported(&observation.command)
        && observation.criterion_bindings.len() <= 16
        && observation
            .criterion_bindings
            .iter()
            .all(|value| valid_hash(value))
        && observation
            .criterion_bindings
            .iter()
            .collect::<BTreeSet<_>>()
            .len()
            == observation.criterion_bindings.len()
        && observation
            .before_revision
            .as_deref()
            .is_none_or(valid_hash)
        && (observation.before_revision.is_none() || !observation.criterion_bindings.is_empty())
        && observation.receipt.as_ref().is_none_or(|receipt| {
            valid_hash(&receipt.digest)
                && receipt.started_at <= receipt.ended_at
                && bounded(&receipt.terminal, 128).is_ok()
                && matches!(receipt.effect.as_str(), "Unknown" | "NoEffect")
                && (!receipt.process_started || receipt.effect == "Unknown")
                && receipt.after_revision.as_deref().is_none_or(valid_hash)
                && (receipt.after_revision.is_none() || !observation.criterion_bindings.is_empty())
                && valid_process_identity(&observation.command, receipt)
        })
}

pub(super) fn valid_record(record: &Record) -> bool {
    let Some(observation) = &record.native_build else {
        return record.tool.id != TOOL;
    };
    if record.tool.id != TOOL
        || record.tool.hash != digest(TOOL.as_bytes())
        || record.tool.version != 1
        || record.kind != "native"
        || record.test
        || record.run_id.is_none()
        || record.result.is_some()
        || record
            .approval
            .as_deref()
            .is_none_or(|value| !valid_hash(value))
        || record
            .native_id
            .as_deref()
            .is_none_or(|value| bounded(value, 128).is_err())
        || !valid_observation(observation)
    {
        return false;
    }
    let request_id = record.native_id.as_deref().unwrap_or_default();
    if record.id != format!("tf-build-{}", digest(request_id.as_bytes()))
        || record.approval.as_deref() != Some(&digest(format!("approval:{request_id}").as_bytes()))
    {
        return false;
    }
    match &observation.receipt {
        None => matches!(
            (record.state.as_str(), record.effect.as_str()),
            ("running", "possible") | ("interrupted", "unknown")
        ),
        Some(receipt) => {
            record.state == receipt_state(receipt)
                && record.effect
                    == if receipt.effect == "Unknown" {
                        "unknown"
                    } else {
                        "none"
                    }
        }
    }
}

#[cfg(windows)]
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Capture {
    scope: BuildScope,
    owner: Access,
    root: PathBuf,
    task: Option<String>,
    operation: TfOperation,
    policy: String,
    request_digest: String,
    observation: Observation,
}

#[cfg(windows)]
impl Capture {
    pub(crate) fn approval_summary(&self) -> String {
        format!("Session: {:?}\nRun: {}\nMission: {:?}\nExecution generation: {:?}\nBound explicit criteria: {}\nBounded source witness: {}\n",
            self.scope.session_id, self.scope.run_id, self.scope.mission_id, self.scope.execution_generation,
            self.observation.criterion_bindings.len(),
            self.observation.before_revision.as_deref().unwrap_or("unavailable; no source-bound exit proof"))
    }
}

/// Reuse the existing native local workspace fingerprint. No partial digest,
/// Git-only digest, or renderer-provided revision substitutes for it.
pub(in crate::modules::conversation_memory) fn source_revision(
    registry: &crate::modules::workspace::WorkspaceRegistry,
    root: &Path,
) -> Option<String> {
    use crate::modules::shell::verification::snapshot;
    if !registry.is_authorized(root) || fs::canonicalize(root).ok().as_deref() != Some(root) {
        return None;
    }
    let first = snapshot(root).revision?;
    (snapshot(root).revision.as_deref() == Some(&first)
        && registry.is_authorized(root)
        && fs::canonicalize(root).ok().as_deref() == Some(root))
    .then_some(first)
}

/// Evaluate an exact prior criterion against the newest matching native
/// dispatch. An interrupted or stale newer attempt cannot fall back to an
/// older successful exit. The caller separately reconciles external effects.
pub(in crate::modules::conversation_memory) fn review_criterion(
    meta: &Value,
    effects: &[Value],
    record: &Value,
    criterion: &Value,
    current_revision: Option<&str>,
) -> Result<Option<(i32, Value)>> {
    let Some(current_revision) = current_revision.filter(|value| valid_hash(value)) else {
        return Ok(None);
    };
    let Some(command) = criterion["condition"]["command"]
        .as_str()
        .filter(|value| supported(value))
    else {
        return Ok(None);
    };
    let binding = criterion_binding(record, criterion)?;
    struct Candidate<'a> {
        order: (u64, u64),
        effect: &'a Value,
        execution: Value,
        observation: Observation,
    }
    let mut newest: Option<Candidate<'_>> = None;
    let mut ambiguous = false;
    for effect in effects {
        if effect["attribution"] != "mission"
            || effect["sessionId"] != meta["id"]
            || effect["workspaceId"] != record["workspaceId"]
            || effect["missionId"] != meta["mission"]["id"]
            || effect["test"] != false
            || effect["kind"] != "native"
            || !effect["taskId"].is_null()
            || effect["tool"]["id"] != TOOL
            || effect["tool"]["version"] != 1
            || effect["tool"]["hash"] != digest(TOOL.as_bytes())
            || !effect["approval"].as_str().is_some_and(valid_hash)
            || !effect["receiptDigest"].as_str().is_some_and(valid_hash)
        {
            continue;
        }
        let observation: Observation = serde_json::from_value(effect["nativeBuild"].clone())
            .map_err(|_| "native-build-projection-invalid")?;
        if !valid_observation(&observation) {
            return Err("native-build-projection-invalid".into());
        }
        if observation.command != command || !observation.criterion_bindings.contains(&binding) {
            continue;
        }
        let (Some(run), Some(generation), Some(created)) = (
            effect["runId"].as_u64(),
            effect["executionGeneration"].as_u64(),
            effect["createdAt"].as_u64(),
        ) else {
            continue;
        };
        let Some(revision) = meta["mission"]["runStarts"]
            .as_array()
            .and_then(|starts| starts.iter().position(|start| start.as_u64() == Some(run)))
            .map(|index| index as u64 + 1)
        else {
            continue;
        };
        let execution = json!({"missionId":effect["missionId"],"missionRevision":revision,
            "executionGeneration":generation,"startedAt":run});
        if !mission::accepts_execution(meta, &execution)?
            || generation
                < record["execution"]["executionGeneration"]
                    .as_u64()
                    .unwrap_or(u64::MAX)
            || created < run
            || created > meta["run"]["endedAt"].as_u64().unwrap_or(0)
        {
            continue;
        }
        let order = (generation, created);
        match newest.as_ref().map(|prior| order.cmp(&prior.order)) {
            Some(std::cmp::Ordering::Less) => (),
            Some(std::cmp::Ordering::Equal) => ambiguous = true,
            _ => {
                newest = Some(Candidate {
                    order,
                    effect,
                    execution,
                    observation,
                });
                ambiguous = false;
            }
        }
    }
    if ambiguous {
        return Ok(None);
    }
    let Some(Candidate {
        order: (_, created),
        effect,
        execution,
        observation,
    }) = newest
    else {
        return Ok(None);
    };
    let Some(receipt) = observation.receipt else {
        return Ok(None);
    };
    let Some(code) = receipt.exit_code else {
        return Ok(None);
    };
    if observation.before_revision.as_deref() != Some(current_revision)
        || receipt.after_revision.as_deref() != Some(current_revision)
        || !receipt.process_started
        || receipt.effect != "Unknown"
        || effect["effect"] != "unknown"
        || receipt.started_at < execution["startedAt"].as_u64().unwrap_or(u64::MAX)
        || receipt.started_at > created
        || receipt.ended_at < created
        || receipt.ended_at > meta["run"]["endedAt"].as_u64().unwrap_or(0)
        || !((code == 0 && receipt.terminal == "completed" && effect["state"] == "succeeded")
            || (code != 0 && receipt.terminal == "failed" && effect["state"] == "failed"))
    {
        return Ok(None);
    }
    Ok(Some((
        code,
        json!({
            "authority":"native-build-exit-observation","command":command,
            "sourceRevision":current_revision,"sourceQualification":"bounded-local-source-tree-excluding-git-metadata",
            "observedExitCode":code,"execution":execution,"effectId":effect["id"],
            "effectReceiptDigest":effect["receiptDigest"],"processReceiptDigest":receipt.digest
        }),
    )))
}

/// Model context needs an observation summary, not every retained binding hash.
/// The native terminal review still receives the full acknowledged ledger.
pub(in crate::modules::conversation_memory) fn compact_context(effect: &mut Value) {
    if let Some(full) = effect.get("nativeBuild") {
        let receipt = &full["receipt"];
        let witness = if full["beforeRevision"].is_null() || receipt["afterRevision"].is_null() {
            "unavailable"
        } else if full["beforeRevision"] == receipt["afterRevision"] {
            "matched-before-after"
        } else {
            "changed"
        };
        effect["nativeBuild"] = json!({
            "command": full["command"],
            "boundCriterionCount": full["criterionBindings"].as_array().map_or(0, Vec::len),
            "sourceWitness": witness,
            "terminal": receipt["terminal"],
            "observedExitCode": receipt["exitCode"],
            "processReceiptDigest": receipt["digest"]
        });
    }
}

#[cfg(windows)]
pub(super) fn guard_scope(owner: &Access, scope: &BuildScope, actor: &str) -> Result<()> {
    if owner.session != scope.session_id
        || owner.agent != actor
        || owner.run != Some(scope.run_id)
        || !valid_mission_identity(
            Some(scope.run_id),
            scope.mission_id.as_deref(),
            scope.execution_generation,
            false,
        )
        || owner
            .mission
            .as_ref()
            .map(|(id, generation)| (id.as_str(), *generation))
            != scope.mission_id.as_deref().zip(scope.execution_generation)
    {
        return Err("native-build-owner-changed".into());
    }
    Ok(())
}

#[cfg(windows)]
pub(super) fn with_authority<T>(
    app: &tauri::AppHandle,
    scope: &BuildScope,
    actor: &str,
    root: &Path,
    use_authority: impl FnOnce(Access, Originals, String) -> Result<T>,
) -> Result<T> {
    let state = app.state::<MemoryState>();
    let _metadata = state.metadata.lock().map_err(|e| e.to_string())?;
    reconcile_session_startup(app, &state)?;
    let lock = state.owner(&scope.session_id)?;
    let _owner = lock.lock().map_err(|e| e.to_string())?;
    let owner = access(app, &scope.session_id)?;
    guard_scope(&owner, scope, actor)?;
    let mut originals = original_owner(app, &scope.session_id)?;
    let (manifest_root, _) = paths(app)?;
    if read_manifest(&manifest_root, &scope.session_id)?.is_some_and(|manifest| manifest.deleted) {
        return Err("native-build-owner-deleted".into());
    }
    load_tasks(app, &mut originals)?;
    if project::authorized_tool_root(app, &originals, root)? != root {
        return Err("native-build-workspace-changed".into());
    }
    let run = &originals.meta["run"];
    let profiles = crate::modules::self_hosted_profiles::authoritative_settings_value(
        app,
        "agentPermissionProfiles",
    )
    .map_err(|_| "permission-denied")?
    .unwrap_or(json!({}));
    let profile = &profiles[&owner.agent];
    if profile["mode"] == "chat-only" || run["mutationMode"] == "read-only" {
        return Err("permission-denied".into());
    }
    state.sessions.verify_durable(&session_path(app)?)?;
    use_authority(owner, originals, hash(profile)?)
}

#[cfg(windows)]
fn with_capture<T>(
    app: &tauri::AppHandle,
    scope: &BuildScope,
    actor: &str,
    root: &Path,
    operation: TfOperation,
    request_digest: &str,
    use_capture: impl FnOnce(Capture) -> Result<T>,
) -> Result<T> {
    with_authority(app, scope, actor, root, |owner, originals, policy| {
        let state = app.state::<MemoryState>();
        let run = &originals.meta["run"];
        let command = command(operation).ok_or("native-build-operation-invalid")?;
        let mut bindings = Vec::new();
        let path = session_path(app)?;
        if owner.mission.is_some() {
            let transcript = state
                .sessions
                .verified_transcripts(&path, &BTreeSet::from([scope.session_id.as_str()]))?
                .remove(&scope.session_id)
                .ok_or("native-build-originals-unavailable")?;
            let instructions =
                mission::reconstruction_instructions(&originals.meta, &transcript["messages"])?;
            let records = mission_criteria::reconstruct(&originals.meta, &instructions)?;
            // A delegated checkout must never furnish direct-root criterion proof.
            if run["peerTaskId"].is_null()
                && run["workspaceId"] == originals.meta["profile"]["workspaceId"]
                && run["workspaceRoot"] == originals.meta["profile"]["workspaceRoot"]
                && (run["checkoutId"].is_null() || run["checkoutId"] == run["workspaceId"])
                && (run["checkoutRoot"].is_null() || run["checkoutRoot"] == run["workspaceRoot"])
            {
                for record in records.iter().filter(|record| {
                    record["state"] == "active" && record["workspaceId"] == owner.workspace
                }) {
                    for criterion in record["criteria"]
                        .as_array()
                        .ok_or("native-build-criteria-invalid")?
                    {
                        if criterion["condition"]["kind"] == "native-check"
                            && criterion["condition"]["command"] == command
                            && criterion["requiredTaskIds"]
                                .as_array()
                                .is_some_and(Vec::is_empty)
                        {
                            bindings.push(criterion_binding(record, criterion)?);
                        }
                    }
                }
            }
        } else {
            state.sessions.verify_durable(&path)?;
        }
        let before_revision = (!bindings.is_empty())
            .then(|| {
                source_revision(
                    &app.state::<crate::modules::workspace::WorkspaceRegistry>(),
                    root,
                )
            })
            .flatten();
        use_capture(Capture {
            scope: scope.clone(),
            owner,
            root: root.into(),
            task: run["peerTaskId"].as_str().map(str::to_owned),
            operation,
            policy,
            request_digest: request_digest.into(),
            observation: Observation {
                command: command.into(),
                criterion_bindings: bindings,
                before_revision,
                receipt: None,
            },
        })
    })
}

#[cfg(windows)]
pub(crate) fn capture(
    app: &tauri::AppHandle,
    scope: &BuildScope,
    actor: &str,
    root: &Path,
    operation: TfOperation,
    request_digest: &str,
) -> Result<Capture> {
    with_capture(app, scope, actor, root, operation, request_digest, Ok)
}

#[cfg(windows)]
fn pending_record(capture: &Capture, request_id: &str) -> Result<Record> {
    let at = now();
    Ok(Record {
        id: format!("tf-build-{}", digest(request_id.as_bytes())),
        epoch: MEMORY_EPOCH.clone(),
        window: "native-build".into(),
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
        tool_name: "Native pinned build".into(),
        kind: "native".into(),
        arguments_hash: hash(
            &json!({"operation":capture.operation,"root":capture.root,"policy":capture.policy,"requestDigest":capture.request_digest,"observation":capture.observation}),
        )?,
        permissions: vec!["run-commands".into()],
        test: false,
        state: "running".into(),
        effect: "possible".into(),
        created_at: at,
        updated_at: at,
        approval: Some(digest(format!("approval:{request_id}").as_bytes())),
        native_id: Some(request_id.into()),
        result: None,
        error: None,
        transitions: vec![("running".into(), at)],
        confinement: None,
        function: None,
        mcp: None,
        native_build: Some(capture.observation.clone()),
        native_file: None,
    })
}

#[cfg(windows)]
pub(super) fn persist_observation(
    store: &session_file::SessionFile,
    path: &Path,
    ledger: &Ledger,
    persist: impl FnOnce(&Path, &[u8]) -> Result<()>,
) -> Result<()> {
    store.verify_durable(path)?;
    store.update(
        path,
        "executions",
        Some(serde_json::to_value(ledger).map_err(|_| "tool-execution-corrupt")?),
        persist,
    )?;
    // No dispatch or terminal acknowledgement if durable replacement is
    // uncertain, even if a subsequent reopen might find the new record.
    store.verify_durable(path)
}

/// Called only after consumption of the existing native OS approval and
/// before dispatch. Durable admission is mandatory, including when a source
/// fingerprint is unavailable. Neither a model nor a renderer submits receipts.
#[cfg(windows)]
pub(crate) fn begin(app: &tauri::AppHandle, capture: &Capture, request_id: &str) -> Result<String> {
    with_capture(
        app,
        &capture.scope,
        &capture.owner.agent,
        &capture.root,
        capture.operation,
        &capture.request_digest,
        |current| {
            if &current != capture {
                return Err("native-build-approval-source-changed".into());
            }
            let state = app.state::<MemoryState>();
            let lock = state.owner("custom-tools")?;
            let _guard = lock.lock().map_err(|_| "tool-execution-unavailable")?;
            let path = path(app)?;
            let mut ledger = read_ledger(&state.custom_tools, &path)?;
            state.custom_tools.verify_durable(&path)?;
            let record = pending_record(capture, request_id)?;
            let id = record.id.clone();
            append_native_browser_effect(&mut ledger, record, |row| access(app, &row.session_id))?;
            persist_observation(&state.custom_tools, &path, &ledger, atomic_write)?;
            Ok(id)
        },
    )
}

#[cfg(windows)]
fn finish_record(
    record: &mut Record,
    capture: &Capture,
    receipt: &TfOperationReceipt,
    after_revision: Option<String>,
) -> Result<()> {
    let expected = pending_record(capture, &receipt.request_id)?;
    same_capture(record, &expected)?;
    if record.state != "running"
        || record.effect != "possible"
        || receipt.tool_id != "tf.operation.v1"
        || receipt.operation != capture.operation
        || receipt.actor != capture.owner.agent
        || receipt.approval_id.as_deref() != Some(&format!("approval:{}", receipt.request_id))
        || receipt.auto_retry
        || !matches!(receipt.effect_state, "Unknown" | "NoEffect")
        || receipt.pid.is_some() && receipt.effect_state != "Unknown"
        || Path::new(&receipt.command_cwd) != capture.root
        || receipt.started_at < capture.scope.run_id
        || receipt.ended_at < receipt.started_at
        || receipt.stdout_sha256 != digest(receipt.stdout.as_bytes())
        || receipt.stderr_sha256 != digest(receipt.stderr.as_bytes())
    {
        return Err("native-build-receipt-mismatch".into());
    }
    let observation = record
        .native_build
        .as_mut()
        .ok_or("native-build-observation-missing")?;
    let observed = ObservedReceipt {
        digest: hash(receipt)?,
        started_at: receipt.started_at,
        ended_at: receipt.ended_at,
        terminal: receipt.terminal.into(),
        exit_code: receipt.exit_code,
        process_started: receipt.pid.is_some(),
        effect: receipt.effect_state.into(),
        after_revision,
        command_adapter: receipt.command_adapter.into(),
        executable: receipt.executable.clone(),
        argv: receipt.argv.clone(),
        stdout_digest: receipt.stdout_sha256.clone(),
        stderr_digest: receipt.stderr_sha256.clone(),
        stdout_bytes: receipt.stdout.len(),
        stderr_bytes: receipt.stderr.len(),
        stdout_truncated: receipt.stdout_truncated,
        stderr_truncated: receipt.stderr_truncated,
    };
    let state = receipt_state(&observed);
    observation.receipt = Some(observed);
    record.effect = if receipt.effect_state == "Unknown" {
        "unknown"
    } else {
        "none"
    }
    .into();
    transition(
        record,
        state,
        (state != "succeeded").then_some("native-build-process-not-successful"),
    );
    if !valid_record(record) {
        return Err("native-build-receipt-invalid".into());
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn finish(
    app: &tauri::AppHandle,
    id: &str,
    capture: &Capture,
    receipt: &TfOperationReceipt,
) -> Result<()> {
    let after_revision = (!capture.observation.criterion_bindings.is_empty())
        .then(|| {
            source_revision(
                &app.state::<crate::modules::workspace::WorkspaceRegistry>(),
                &capture.root,
            )
        })
        .flatten();
    let state = app.state::<MemoryState>();
    let lock = state.owner("custom-tools")?;
    let _guard = lock.lock().map_err(|_| "tool-execution-unavailable")?;
    let path = path(app)?;
    let mut ledger = read_ledger(&state.custom_tools, &path)?;
    state.custom_tools.verify_durable(&path)?;
    let record = ledger
        .records
        .iter_mut()
        .find(|row| row.id == id)
        .ok_or("native-build-observation-missing")?;
    finish_record(record, capture, receipt, after_revision)?;
    persist_observation(&state.custom_tools, &path, &ledger, atomic_write)?;
    let _ = app.emit(
        "clack:custom-tool-execution",
        json!({"sessionId":capture.owner.session,"id":id}),
    );
    Ok(())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::modules::tf_operations::{
        approve, cancel, execute, prepare, TfOperationRequest, TfOperationState,
    };
    use crate::modules::workspace::WorkspaceRegistry;

    #[test]
    fn real_pinned_build_receipt_survives_durable_ledger_reopen_without_effect_clearance() {
        let source = tempfile::tempdir().unwrap();
        let ledger_dir = tempfile::tempdir().unwrap();
        let ledger_path = ledger_dir.path().join("tools.json");
        fs::write(source.path().join("package.json"),
            r#"{"name":"clack-native-proof-fixture","version":"1.0.0","scripts":{"check-types":"node --version"}}"#).unwrap();
        let registry = WorkspaceRegistry::default();
        registry.authorize(source.path()).unwrap();
        let root = fs::canonicalize(source.path()).unwrap();
        let witness = source_revision(&registry, &root).unwrap();
        let run = now();
        let scope = BuildScope {
            session_id: "native-build-test".into(),
            run_id: run,
            mission_id: Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into()),
            execution_generation: Some(1),
        };
        let capture = Capture {
            scope,
            owner: Access {
                session: "native-build-test".into(),
                workspace: "local:test".into(),
                agent: "native-test".into(),
                run: Some(run),
                mission: Some(("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into(), 1)),
            },
            root: root.clone(),
            task: None,
            operation: TfOperation::BuildTypecheck,
            policy: digest(b"test-policy"),
            request_digest: digest(b"test-request"),
            observation: Observation {
                command: "tf_build_run:build_typecheck".into(),
                criterion_bindings: vec![digest(b"test-criterion")],
                before_revision: Some(witness.clone()),
                receipt: None,
            },
        };
        let request: TfOperationRequest = serde_json::from_value(json!({
            "operation":"build_typecheck","actor":"native-test",
            "workspaceRoot":source.path(),"cwd":source.path(),"timeoutMs":30000
        }))
        .unwrap();
        let state = TfOperationState::default();
        let prepared = prepare(request, &registry, &state).unwrap();
        // Headless fixture approval, not a physical OS consent observation.
        approve(&prepared.token, &state).unwrap();
        let record = pending_record(&capture, &prepared.request_id).unwrap();
        guard_scope(&capture.owner, &capture.scope, "native-test").unwrap();
        let mut stale = capture.scope.clone();
        stale.execution_generation = Some(2);
        assert!(guard_scope(&capture.owner, &stale, "native-test").is_err());
        assert!(guard_scope(&capture.owner, &capture.scope, "foreign").is_err());
        let store = session_file::SessionFile::default();
        let mut ledger = Ledger {
            version: 1,
            records: vec![record],
        };
        assert!(
            persist_observation(&store, &ledger_path, &ledger, |_, _| Err(
                "simulated disk full".into()
            ))
            .is_err()
        );
        assert!(
            read_ledger(&session_file::SessionFile::default(), &ledger_path)
                .unwrap()
                .records
                .is_empty()
        );
        persist_observation(&store, &ledger_path, &ledger, atomic_write).unwrap();
        ledger = read_ledger(&store, &ledger_path).unwrap();
        assert!(append_native_browser_effect(
            &mut ledger,
            pending_record(&capture, &prepared.request_id).unwrap(),
            |_| Err("not needed".into())
        )
        .is_err());
        let receipt = execute(&prepared.token, &registry, &state).unwrap();
        assert_eq!(receipt.terminal, "completed", "{receipt:?}");
        assert_eq!(receipt.exit_code, Some(0));
        assert_eq!(receipt.effect_state, "Unknown");
        assert!(receipt.pid.is_some());
        assert!(execute(&prepared.token, &registry, &state).is_err());
        let after = source_revision(&registry, &root);
        assert_eq!(after.as_deref(), Some(witness.as_str()));
        finish_record(&mut ledger.records[0], &capture, &receipt, after).unwrap();
        assert_eq!(ledger.records[0].effect, "unknown");
        assert!(finish_record(&mut ledger.records[0], &capture, &receipt, None).is_err());
        assert!(
            persist_observation(&store, &ledger_path, &ledger, |_, _| Err(
                "simulated disk full".into()
            ))
            .is_err()
        );
        let interrupted = read_ledger(&session_file::SessionFile::default(), &ledger_path).unwrap();
        assert_eq!(interrupted.records[0].effect, "possible");
        let mut recovered = interrupted;
        assert!(recover(&mut recovered, "new-process"));
        assert_eq!(recovered.records[0].effect, "unknown");
        assert_eq!(recovered.records[0].state, "interrupted");
        assert!(
            persist_observation(&store, &ledger_path, &ledger, |path, bytes| {
                atomic_write(path, bytes)?;
                Err("simulated acknowledgement loss".into())
            })
            .is_err()
        );
        let reopened = session_file::SessionFile::default();
        let mut ledger = read_ledger(&reopened, &ledger_path).unwrap();
        assert_eq!(ledger.records[0].effect, "unknown");
        let observation = ledger.records[0].native_build.as_ref().unwrap();
        assert_eq!(observation.receipt.as_ref().unwrap().exit_code, Some(0));
        assert_eq!(
            observation.receipt.as_ref().unwrap().digest,
            hash(&receipt).unwrap()
        );
        ledger.records[0].effect = "reported".into();
        assert!(!valid_record(&ledger.records[0]));
    }

    #[test]
    fn pinned_build_observes_failure_changed_source_timeout_and_cancelled_dispatch() {
        let source = tempfile::tempdir().unwrap();
        let registry = WorkspaceRegistry::default();
        registry.authorize(source.path()).unwrap();
        let root = fs::canonicalize(source.path()).unwrap();
        let state = TfOperationState::default();
        let make_request = |script: &str, timeout: u64| {
            fs::write(source.path().join("package.json"), json!({
                "name":"clack-native-proof-fixture","version":"1.0.0","scripts":{"check-types":script}
            }).to_string()).unwrap();
            let request: TfOperationRequest = serde_json::from_value(json!({
                "operation":"build_typecheck","actor":"native-test",
                "workspaceRoot":source.path(),"cwd":source.path(),"timeoutMs":timeout
            }))
            .unwrap();
            let prepared = prepare(request, &registry, &state).unwrap();
            approve(&prepared.token, &state).unwrap();
            prepared
        };
        let failed = make_request("node -e \"process.exit(7)\"", 30000);
        let receipt = execute(&failed.token, &registry, &state).unwrap();
        assert_eq!(receipt.terminal, "failed");
        assert_eq!(receipt.exit_code, Some(7));
        assert_eq!(receipt.effect_state, "Unknown");
        let changed = make_request(
            "node -e \"require('fs').writeFileSync('source.txt','changed')\"",
            30000,
        );
        let before = source_revision(&registry, &root).unwrap();
        let receipt = execute(&changed.token, &registry, &state).unwrap();
        assert_eq!(receipt.exit_code, Some(0));
        assert_ne!(
            source_revision(&registry, &root).as_deref(),
            Some(before.as_str())
        );
        let timeout = make_request("node -e \"setTimeout(()=>{},10000)\"", 1000);
        let receipt = execute(&timeout.token, &registry, &state).unwrap();
        assert_eq!(receipt.terminal, "timed_out", "{receipt:?}");
        assert_eq!(receipt.effect_state, "Unknown");
        assert!(receipt.exit_code.is_none());
        let cancelled = make_request(
            "node -e \"require('fs').writeFileSync('cancelled.txt','unexpected')\"",
            30000,
        );
        assert!(cancel(&cancelled.token, &state).unwrap());
        assert!(execute(&cancelled.token, &registry, &state).is_err());
        assert!(!root.join("cancelled.txt").exists());
    }
}
