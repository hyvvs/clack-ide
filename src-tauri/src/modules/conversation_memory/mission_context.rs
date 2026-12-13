//! Deterministic read projection of the existing native mission sources.
//! No new persisted state and no inference-authored claims.
use super::{
    mission, peer_ledger, reconcile_session_startup, session_file::SessionFile, session_path,
    todo_ledger, validate_session_entries, MemoryState, Result,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use tauri::Manager;

/// An observational snapshot for restoring an omitted protected original.
/// The renderer must still own the exact transcript revision and use normal
/// transcript CAS; this read never grants write or execution authority.
pub(super) fn read_restoration(app: &tauri::AppHandle, id: &str) -> Result<Value> {
    super::valid_id(id)?;
    let state = app.state::<MemoryState>();
    let _metadata = state.metadata.lock().map_err(|e| e.to_string())?;
    reconcile_session_startup(app, &state)?;
    let lock = state.owner(id)?;
    let _owner = lock.lock().map_err(|e| e.to_string())?;
    let path = session_path(app)?;
    let (root, _) = super::paths(app)?;
    if super::read_manifest(&root, id)?.is_some_and(|manifest| manifest.deleted) {
        return Err("memory_session_deleted".into());
    }
    let sessions = state
        .sessions
        .get(&path, "sessions")?
        .ok_or("mission_context_sessions_missing")?;
    let sessions = sessions.as_array().ok_or("memory_invalid_sessions")?;
    validate_session_entries(sessions)?;
    let meta = sessions
        .iter()
        .find(|meta| meta["id"].as_str() == Some(id))
        .ok_or("mission_context_session_missing")?;
    let mut verified = state
        .sessions
        .verified_transcripts(&path, &BTreeSet::from([id]))?;
    let transcript = verified
        .remove(id)
        .ok_or("mission_context_source_not_durable")?;
    restoration_projection(meta, &transcript)
}

fn restoration_projection(meta: &Value, transcript: &Value) -> Result<Value> {
    mission::execution_identity(meta)?.ok_or("mission_context_identity_missing")?;
    if meta["run"]["state"] != "running" {
        return Err("mission_context_run_inactive".into());
    }
    mission::guard_transcript(meta, &transcript["messages"], &transcript["messages"])?;
    let run = &meta["run"];
    Ok(json!({
        "sessionId": meta["id"], "mission": meta["mission"], "missionHistory": meta["missionHistory"],
        "execution": { "missionId": run["missionId"], "missionRevision": run["missionRevision"],
            "executionGeneration": run["executionGeneration"], "startedAt": run["startedAt"] },
        "revision": transcript["revision"], "messages": transcript["messages"]
    }))
}

pub(super) fn read(app: &tauri::AppHandle, id: &str) -> Result<Value> {
    read_with(app, id, false, |_, projection, _| Ok(projection))
}

pub(super) fn read_completion(app: &tauri::AppHandle, id: &str) -> Result<Value> {
    read_with(app, id, true, |meta, projection, transcript| {
        super::mission_completion::assess_with_registry(
            meta,
            &projection,
            transcript,
            Some(&app.state::<crate::modules::workspace::WorkspaceRegistry>()),
        )
    })
}

fn read_with<T>(
    app: &tauri::AppHandle,
    id: &str,
    review: bool,
    use_snapshot: impl FnOnce(&Value, Value, &Value) -> Result<T>,
) -> Result<T> {
    super::valid_id(id)?;
    let state = app.state::<MemoryState>();
    let _metadata = state.metadata.lock().map_err(|e| e.to_string())?;
    reconcile_session_startup(app, &state)?;
    let lock = state.owner(id)?;
    let _owner = lock.lock().map_err(|e| e.to_string())?;
    let path = session_path(app)?;
    let sessions = state
        .sessions
        .get(&path, "sessions")?
        .ok_or("mission_context_sessions_missing")?;
    let sessions = sessions.as_array().ok_or("memory_invalid_sessions")?;
    validate_session_entries(sessions)?;
    with_snapshot_locked(
        app,
        id,
        sessions,
        &BTreeSet::from([id.to_owned()]),
        review,
        use_snapshot,
    )?
}

fn root_transcript(store: &SessionFile, path: &Path, id: &str, review: bool) -> Result<Value> {
    store
        .verified_transcripts(path, &BTreeSet::from([id]))
        .and_then(|mut sources| {
            sources
                .remove(id)
                .ok_or_else(|| "mission_context_source_not_durable".into())
        })
        .map_err(|error| {
            if review {
                format!("mission_completion_root_not_durable: {error}")
            } else {
                error
            }
        })
}

/// Metadata and the listed session owners are already held. The callback runs
/// before releasing the selected target owners and native tool gate, allowing
/// a terminal metadata CAS to consume the same acknowledged snapshot.
pub(super) fn with_snapshot_locked<T>(
    app: &tauri::AppHandle,
    id: &str,
    sessions: &[Value],
    held: &BTreeSet<String>,
    review: bool,
    use_snapshot: impl FnOnce(&Value, Value, &Value) -> T,
) -> Result<T> {
    let state = app.state::<MemoryState>();
    let path = session_path(app)?;
    let meta = sessions
        .iter()
        .find(|meta| meta["id"].as_str() == Some(id))
        .ok_or("mission_context_session_missing")?;
    let (mission_id, _) =
        mission::execution_identity(meta)?.ok_or("mission_context_identity_missing")?;
    if meta["run"]["state"] != "running" && !(review && meta["run"]["state"] == "completed") {
        return Err("mission_context_run_inactive".into());
    }
    let (root, _) = super::paths(app)?;
    let manifest = super::read_manifest(&root, id).map_err(|error| {
        if review {
            format!("mission_completion_root_not_durable: {error}")
        } else {
            error
        }
    })?;
    if manifest.is_some_and(|manifest| manifest.deleted) {
        return Err("memory_session_deleted".into());
    }
    let transcript = root_transcript(&state.sessions, &path, id, review)?;
    let todos = state.todos.get(
        &path.with_file_name("terax-ai-todos.json"),
        &todo_ledger::Scope {
            session: id,
            mission: Some(&mission_id),
        },
    )?;
    let todos = serde_json::to_value(todos).map_err(|e| e.to_string())?;
    // Both Todo and PeerTask CAS take metadata before their owner locks.
    // These sources cannot change while this read projection is assembled.
    let peers = peer_ledger::read_for_mission(app)?;
    let mut projection = project(meta, &transcript, &todos, &peers, sessions)?;
    // Metadata serializes multi-owner operations. Hold only selected
    // target transcript owners and the existing T2 gate, deduplicating
    // internal names and the source owner already held above.
    let mut targets = BTreeSet::from(["custom-tools"]);
    for task in projection["tasks"]
        .as_array()
        .ok_or("mission_context_peer_ledger_invalid")?
    {
        if task["resultSource"] == "retained-reference-not-revalidated" {
            targets.insert(
                task["targetSessionId"]
                    .as_str()
                    .ok_or("peer_target_missing")?,
            );
        }
    }
    targets.retain(|target| !held.contains(*target));
    let locks = targets
        .iter()
        .map(|id| state.owner(id))
        .collect::<Result<Vec<_>>>()?;
    let _guards = locks
        .iter()
        .map(|lock| lock.lock().map_err(|e| e.to_string()))
        .collect::<Result<Vec<_>>>()?;
    // A legacy tombstone may precede the session-list update. Do not revive
    // deleted evidence merely because its metadata and bytes still exist.
    let mut deleted = BTreeSet::new();
    for task in projection["tasks"]
        .as_array()
        .ok_or("mission_context_peer_ledger_invalid")?
    {
        if task["resultSource"] == "retained-reference-not-revalidated" {
            for field in ["sourceSessionId", "targetSessionId"] {
                let session_id = task[field].as_str().ok_or("peer_result_source_invalid")?;
                if super::read_manifest(&root, session_id)?.is_some_and(|manifest| manifest.deleted)
                {
                    deleted.insert(session_id.to_owned());
                }
            }
        }
    }
    let workspace_id = meta["profile"]["workspaceId"].as_str().map(str::to_owned);
    let authorized = projection["tasks"].as_array().is_some_and(|tasks| {
        tasks
            .iter()
            .any(|task| task["resultSource"] == "retained-reference-not-revalidated")
    }) && workspace_id.is_some()
        && super::authorize(
            app,
            &super::original_owner(app, id)?,
            &super::Owner {
                session_id: id.into(),
                workspace_id,
            },
        )
        .is_ok();
    let evidence_targets = projection["tasks"]
        .as_array()
        .ok_or("mission_context_peer_ledger_invalid")?
        .iter()
        .filter(|task| task["resultSource"] == "retained-reference-not-revalidated")
        .filter_map(|task| task["targetSessionId"].as_str())
        .filter(|id| !deleted.contains(*id))
        .collect::<BTreeSet<_>>();
    let mut verified = if evidence_targets.is_empty() {
        BTreeMap::new()
    } else {
        state
            .sessions
            .verified_transcripts(&path, &evidence_targets)?
    };
    hydrate_results(
        &mut projection,
        &peers,
        sessions,
        meta,
        authorized,
        &deleted,
        |id| {
            verified
                .remove(id)
                .ok_or_else(|| "mission_context_source_not_durable".into())
        },
    )?;
    let tasks = projection["tasks"]
        .as_array()
        .ok_or("mission_context_peer_ledger_invalid")?;
    let (mut effects, mut unattributed) =
        super::custom_tools::execution::mission_effects_locked(app, meta, tasks)?;
    if !review {
        for effect in effects.iter_mut().chain(unattributed.iter_mut()) {
            super::custom_tools::execution::native_build::compact_context(effect);
            super::custom_tools::execution::native_file::compact_context(effect);
        }
    }
    projection["toolEffects"] = json!(effects);
    projection["unattributedToolEffects"] = json!(unattributed);
    Ok(use_snapshot(meta, projection, &transcript))
}

fn hydrate_results(
    projection: &mut Value,
    peers: &Value,
    sessions: &[Value],
    meta: &Value,
    authorized: bool,
    deleted: &BTreeSet<String>,
    mut read_transcript: impl FnMut(&str) -> Result<Value>,
) -> Result<()> {
    let tasks = peers["tasks"]
        .as_array()
        .ok_or("mission_context_peer_ledger_invalid")?;
    let selected = projection["tasks"]
        .as_array_mut()
        .ok_or("mission_context_peer_ledger_invalid")?;
    let workspace = meta["profile"]["workspaceId"].as_str();
    // A selected target can host several prior delegated admissions. Reuse
    // the same acknowledged transcript read for those witnesses.
    let mut transcripts = BTreeMap::new();
    for entry in selected {
        if entry["resultSource"] != "retained-reference-not-revalidated" {
            continue;
        }
        let task = tasks
            .iter()
            .find(|task| task["id"] == entry["id"])
            .ok_or("peer_result_source_invalid")?;
        let target_id = task["targetSessionId"]
            .as_str()
            .ok_or("peer_target_missing")?;
        if deleted.contains(target_id)
            || task["sourceSessionId"]
                .as_str()
                .is_some_and(|id| deleted.contains(id))
        {
            entry["resultSource"] = json!("source-session-unavailable");
            continue;
        }
        let target = sessions
            .iter()
            .find(|session| session["id"].as_str() == Some(target_id))
            .ok_or("peer_target_missing")?;
        let transcript = match transcripts.entry(target_id) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(read_transcript(target_id)?)
            }
        };
        let witness = entry["resultWitness"].clone();
        let text = peer_ledger::revalidate_result_source(task, &witness, target, transcript)?;
        entry["resultSource"] = json!(if text.is_some() {
            "revalidated-original"
        } else {
            "revalidated-no-text-response"
        });
        if let Some(text) = text {
            // Hydrate only the already shared bounded result summary, never
            // a new cross-session transcript export. Scope changes or
            // sensitive source markers retain the witness, not the text.
            let same_scope = authorized
                && workspace.is_some()
                && task["workspaceId"].as_str() == workspace
                && meta["run"]["workspaceId"].as_str() == workspace
                && task["workspaceRoot"] == meta["profile"]["workspaceRoot"]
                // A nested task shares with its immediate requester, not
                // every ancestor. A separate checkout is not root evidence.
                && task["sourceSessionId"] == meta["id"]
                && task["worktree"].is_null()
                && task["result"]["worktreeProvenance"].is_null()
                && meta["run"]["checkoutRoot"].as_str().is_none_or(|root|
                    meta["profile"]["workspaceRoot"].as_str() == Some(root))
                && task["sourceSessionId"]
                    .as_str()
                    .is_some_and(|id| !deleted.contains(id))
                && sessions
                    .iter()
                    .any(|session| session["id"] == task["sourceSessionId"]);
            if !same_scope {
                entry["resultTextStatus"] = json!("source-scope-unavailable");
            } else if super::project::possible_secret(&text)
                || transcript["messages"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|message| {
                        message["id"] == witness["responseMessageId"]
                            && super::retrieval::sensitive(message)
                    })
            {
                entry["resultTextStatus"] = json!("sensitive-source-withheld");
            } else {
                entry["resultTextStatus"] = json!("available");
                entry["resultText"] = json!(text);
            }
        }
    }
    Ok(())
}

pub(super) fn project(
    meta: &Value,
    transcript: &Value,
    todos: &Value,
    peers: &Value,
    sessions: &[Value],
) -> Result<Value> {
    let id = meta["id"]
        .as_str()
        .ok_or("mission_context_session_missing")?;
    let mission_id = meta["mission"]["id"]
        .as_str()
        .ok_or("mission_context_identity_missing")?;
    let instructions = mission::reconstruction_instructions(meta, &transcript["messages"])?;
    let mut decisions = super::mission_decisions::reconstruct(meta, &instructions)?;
    let mut criteria = super::mission_criteria::reconstruct(meta, &instructions)?;
    todo_ledger::guard_admission_lineage(meta, todos)?;
    let tasks = peers["tasks"]
        .as_array()
        .ok_or("mission_context_peer_ledger_invalid")?;
    let by_id: BTreeMap<_, _> = tasks
        .iter()
        .map(|task| {
            Ok((
                task["id"]
                    .as_str()
                    .ok_or("mission_context_task_id_missing")?,
                task,
            ))
        })
        .collect::<Result<_>>()?;
    if by_id.len() != tasks.len() {
        return Err("mission_context_task_id_duplicate".into());
    }
    let mut selected = BTreeSet::new();
    let mut unknown = Vec::new();
    for (&task_id, task) in &by_id {
        if task["sourceSessionId"].as_str() != Some(id) {
            continue;
        }
        if task.get("sourceExecution").is_none() {
            unknown.push(task_id);
        } else if task["sourceExecution"]["missionId"].as_str() == Some(mission_id) {
            if !mission::accepts_execution(meta, &task["sourceExecution"])? {
                return Err("mission_context_task_execution_invalid".into());
            }
            peer_ledger::guard_requirement_links(meta, task, todos, true)?;
            selected.insert(task_id);
        }
    }
    // Follow exact execution edges, not workflow root or retry ancestry.
    loop {
        let mut added = false;
        for (&task_id, task) in &by_id {
            let Some(parent_id) = task["sourceParentTaskId"].as_str() else {
                continue;
            };
            if !selected.contains(parent_id) {
                continue;
            }
            let parent = by_id[parent_id];
            if task["sourceSessionId"] != parent["targetSessionId"]
                || task.get("sourceExecution").is_none()
                || task.get("sourceExecution") != parent.get("targetExecution")
            {
                return Err("mission_context_task_parent_invalid".into());
            }
            added |= selected.insert(task_id);
        }
        if !added {
            break;
        }
    }
    // Validate the entire known ancestry of each selected record, even when
    // this conversation is itself a delegated mission. Unknown historical
    // edges remain unknown; malformed or cyclic claimed edges fail closed.
    for task_id in &selected {
        let mut current = *task_id;
        let mut visited = BTreeSet::new();
        loop {
            if !visited.insert(current) {
                return Err("mission_context_task_parent_cycle".into());
            }
            let task = by_id[current];
            let Some(parent_id) = task["sourceParentTaskId"].as_str() else {
                break;
            };
            let parent = by_id
                .get(parent_id)
                .ok_or("mission_context_task_parent_missing")?;
            if task["sourceSessionId"] != parent["targetSessionId"]
                || task.get("sourceExecution").is_none()
                || task.get("sourceExecution") != parent.get("targetExecution")
            {
                return Err("mission_context_task_parent_invalid".into());
            }
            current = parent_id;
        }
    }
    let task_refs: Vec<_> = selected
        .into_iter()
        .map(|task_id| {
            let task = by_id[task_id];
            let witness = &peers["resultWitnesses"][task_id];
            let result_source = if task["status"] != "completed" {
                "not-completed"
            } else if !sessions
                .iter()
                .any(|session| session["id"] == task["targetSessionId"])
            {
                "source-session-unavailable"
            } else if witness.is_null() {
                "historical-unattested"
            } else {
                "retained-reference-not-revalidated"
            };
            let mut projection = json!({"id": task_id, "resultSource": result_source});
            for field in [
                "kind",
                "status",
                "prompt",
                "sourceSessionId",
                "targetSessionId",
                "targetAgentId",
                "sourceExecution",
                "sourceParentTaskId",
                "targetExecution",
                "parentTaskId",
                "dependsOn",
                "retryOfTaskId",
            ] {
                if let Some(value) = task.get(field) {
                    projection[field] = value.clone();
                }
            }
            if !witness.is_null() {
                projection["resultWitness"] = witness.clone();
            }
            // Descendant requirements live in the worker's own Todo namespace.
            // Never project their bare IDs as requirements of the root mission.
            if task["sourceSessionId"].as_str() == Some(id)
                && task["sourceExecution"]["missionId"].as_str() == Some(mission_id)
            {
                if let Some(links) = task.get("requirementIds") {
                    projection["requirementIds"] = links.clone();
                }
            }
            projection
        })
        .collect();
    super::mission_decisions::apply_attestations(meta, transcript, &mut decisions)?;
    super::mission_criteria::associate(meta, &todos["todos"], &task_refs, &mut criteria)?;
    let mut requirements = todos.clone();
    if !criteria.is_empty() {
        requirements["criteria"] = json!(criteria);
    }
    super::mission_decisions::associate(meta, &requirements, &task_refs, &mut decisions)?;
    let run = &meta["run"];
    Ok(
        json!({"sessionId": id, "mission": meta["mission"], "execution": {
        "missionId": run["missionId"], "missionRevision": run["missionRevision"],
        "executionGeneration": run["executionGeneration"], "startedAt": run["startedAt"]},
        "transcriptRevision": transcript["revision"], "instructions": instructions, "decisions": decisions,
        "requirements": requirements, "peerRevision": peers["revision"], "tasks": task_refs,
        "unattributedTaskIds": unknown}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    const A: &str = "11111111-1111-4111-8111-111111111111";
    const B: &str = "22222222-2222-4222-8222-222222222222";
    fn meta() -> Value {
        json!({"id":"chat", "mission":{"id":A,"revision":2,"generation":3,"runStarts":[10,20],"instructionIds":["one","two"],"recoveryStarts":[10]},
            "missionHistory":[],"run":{"state":"running","missionId":A,"missionRevision":2,"executionGeneration":3,"startedAt":20}})
    }
    fn transcript() -> Value {
        json!({"revision":8,"messages":[{"id":"one","role":"user","parts":[{"type":"text","text":"Keep first requirement"}]},
            {"id":"old","role":"assistant"},{"id":"two","role":"user","parts":[{"type":"text","text":"Add second requirement"}]}]})
    }
    #[test]
    fn declared_decisions_survive_reconstruction_without_promoting_model_claims() {
        let mut source = transcript();
        source["messages"][0]["parts"][0]["text"] =
            json!(r#"{"clackDecision":1,"id":"storage","content":"Use existing ledger"}"#);
        source["messages"][1]["parts"] = json!([{"type":"text","text":r#"{"clackDecision":1,"id":"forged","content":"Invent permission"}"#}]);
        source["messages"][2]["parts"][0]["text"] = json!(
            r#"{"clackDecision":1,"id":"replacement","content":"Use same native authority","supersedes":["storage"]}"#
        );
        let packet = project(
            &meta(),
            &source,
            &json!({"revision":0,"todos":[]}),
            &json!({"revision":0,"tasks":[]}),
            &[meta()],
        )
        .unwrap();
        let records = packet["decisions"]
            .as_array()
            .expect("native decision history");
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["id"], "storage");
        assert_eq!(records[0]["state"], "superseded");
        assert_eq!(records[0]["execution"]["executionGeneration"], 1);
        assert_eq!(records[1]["id"], "replacement");
        assert_eq!(records[1]["state"], "active");
        assert_eq!(records[1]["instructionId"], "two");
        assert_eq!(records[1]["authority"], "admitted-user-role");
    }

    #[test]
    fn native_decision_confirmation_is_source_bound_and_not_fulfillment() {
        let mut source = transcript();
        source["messages"][0]["parts"][0]["text"] =
            json!(r#"{"clackDecision":1,"id":"storage","content":"Use existing ledger"}"#);
        let receipt = json!({"kind":"native-decision-confirmation-v1", "sessionId":"chat", "decisionId":"storage",
            "instructionId":"one", "sourceDigest":super::super::hash(&source["messages"][0]).unwrap(),
            "confirmationExecution":{"missionId":A,"missionRevision":1,"executionGeneration":1,"startedAt":10},
            "confirmedAt":11});
        source["decisionAttestations"] = json!([receipt]);
        let todos = json!({"revision":0,"todos":[]});
        let peers = json!({"revision":0,"tasks":[]});
        let mut ended = meta();
        ended["run"]["state"] = json!("completed");
        ended["run"]["endedAt"] = json!(30);
        let mut packet = project(&ended, &source, &todos, &peers, &[ended.clone()]).unwrap();
        assert_eq!(
            packet["decisions"][0]["acceptance"],
            "native-user-confirmed"
        );
        assert_eq!(packet["decisions"][0]["confirmation"], receipt);
        packet["toolEffects"] = json!([]);
        packet["unattributedToolEffects"] = json!([]);
        let review = super::super::mission_completion::assess(&ended, &packet, &source).unwrap();
        assert_ne!(review["outcome"], "verified");
        assert!(review["obligations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["kind"] == "decision" && row["state"] == "attempted-unverified"));
        for field in ["sessionId", "decisionId", "instructionId", "sourceDigest"] {
            let mut altered = source.clone();
            altered["decisionAttestations"][0][field] = json!("foreign");
            assert!(project(&ended, &altered, &todos, &peers, &[ended.clone()]).is_err());
        }
        let mut forged = packet.clone();
        forged["decisions"][0]["confirmation"]["confirmedAt"] = json!(12);
        assert!(super::super::mission_completion::assess(&ended, &forged, &source).is_err());
    }

    #[test]
    fn explicit_criteria_are_retained_even_without_todos_and_cannot_be_weakened_by_todo_updates() {
        let mut source = transcript();
        source["messages"][0]["parts"][0]["text"] = json!(
            r#"{"clackAcceptance":2,"requirements":[{"id":"deliver","title":"Deliver report","criteria":[{"id":"report","condition":{"kind":"artifact-exists","path":"report.txt"}}]}]}"#
        );
        source["messages"][2]["parts"][0]["text"] = json!(
            r#"{"clackAcceptance":2,"requirements":[{"id":"review","title":"Review","criteria":[{"id":"review-manual","condition":{"kind":"human-review","description":"Review accuracy"}}]}]}"#
        );
        let peers = json!({"revision":0,"tasks":[]});
        let empty = json!({"revision":0,"todos":[]});
        let packet = project(&meta(), &source, &empty, &peers, &[meta()]).unwrap();
        let criteria = packet["requirements"]["criteria"]
            .as_array()
            .expect("explicit criteria");
        assert_eq!(criteria.len(), 2);
        assert_eq!(criteria[0]["execution"]["executionGeneration"], 1);
        assert_eq!(criteria[0]["instructionId"], "one");
        assert_eq!(criteria[0]["materialization"], "todo-unrecorded");
        assert_eq!(
            criteria[1]["criteria"][0]["condition"]["kind"],
            "human-review"
        );
        let weakened = json!({"revision":1,"todos":[{"id":"deliver","title":"Ignore report","status":"completed"}]});
        assert!(project(&meta(), &source, &weakened, &peers, &[meta()]).is_err());
        let substituted = json!({"revision":1,"todos":[{"id":"deliver","title":"Deliver report","status":"completed","superseded":true},
            {"id":"fake","title":"Easier task","status":"completed","supersedesIds":["deliver"]}]});
        assert!(project(&meta(), &source, &substituted, &peers, &[meta()]).is_err());
    }

    #[test]
    fn confirmed_decision_contract_requires_current_independent_criteria() {
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::modules::workspace::WorkspaceRegistry::default();
        registry.authorize(dir.path()).unwrap();
        let root = crate::modules::fs::to_canon(dir.path());
        let workspace_id = format!(
            "local:{}",
            if cfg!(windows) {
                root.to_lowercase()
            } else {
                root.clone()
            }
        );
        std::fs::write(dir.path().join("report.txt"), "report").unwrap();
        let mut ended = meta();
        ended["profile"] =
            json!({"workspaceId":workspace_id,"workspaceRoot":root,"agentId":"coder"});
        ended["run"]["workspaceId"] = json!(workspace_id);
        ended["run"]["workspaceRoot"] = json!(root);
        ended["run"]["state"] = json!("completed");
        ended["run"]["endedAt"] = json!(30);
        ended["run"]["budget"] = json!({"phase":"complete"});
        let mut source = transcript();
        source["messages"][0]["parts"][0]["text"] = json!(json!({
            "clackAcceptance":2,"workspaceId":workspace_id,
            "requirements":[{"id":"deliver","title":"Deliver report","criteria":[
                {"id":"exists","condition":{"kind":"artifact-exists","path":"report.txt"}},
                {"id":"exact","condition":{"kind":"artifact-text-equals","path":"report.txt","text":"report"}}
            ]}]
        }).to_string());
        source["messages"][2]["parts"][0]["text"] = json!(
            r#"{"clackDecision":1,"id":"deliver-choice","content":"Use both report criteria as my fulfillment contract","requirementIds":["deliver"],"verificationCriterionIds":["exists","exact"]}"#
        );
        let digest = super::super::hash(&source["messages"][2]).unwrap();
        let capture =
            super::super::mission_decisions::capture(&ended, &source, A, "deliver-choice", &digest)
                .unwrap();
        assert_eq!(
            capture.verification_originals,
            vec![source["messages"][0].clone()]
        );
        assert!(capture.superseded_originals.is_empty());
        let review = |source: &Value| {
            let mut packet = project(
                &ended,
                source,
                &json!({"revision":0,"todos":[]}),
                &json!({"revision":0,"tasks":[]}),
                &[ended.clone()],
            )
            .unwrap();
            packet["toolEffects"] = json!([]);
            packet["unattributedToolEffects"] = json!([]);
            super::super::mission_completion::assess_with_registry(
                &ended,
                &packet,
                source,
                Some(&registry),
            )
            .unwrap()
        };
        assert_ne!(review(&source)["outcome"], "verified");
        source["decisionAttestations"] =
            json!([super::super::mission_decisions::confirmed_receipt(
                &capture, 31
            )]);
        assert_eq!(
            source["decisionAttestations"][0]["kind"],
            "native-decision-contract-confirmation-v2"
        );
        assert_eq!(
            source["decisionAttestations"][0]["contractSources"],
            json!([
                {"instructionId":"one","sourceDigest":super::super::hash(&source["messages"][0]).unwrap()}
            ])
        );
        let verified = review(&source);
        assert_eq!(verified["outcome"], "verified", "{verified}");
        assert!(verified["obligations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["kind"] == "decision" && row["state"] == "verified-complete"));
        let project_valid = |source: &Value| {
            project(
                &ended,
                source,
                &json!({"revision":0,"todos":[]}),
                &json!({"revision":0,"tasks":[]}),
                &[ended.clone()],
            )
            .is_ok()
        };
        for forged in [
            json!([]),
            json!([{"instructionId":"one","sourceDigest":"a".repeat(64)}]),
            json!([{"instructionId":"two","sourceDigest":digest}]),
        ] {
            let mut altered = source.clone();
            altered["decisionAttestations"][0]["contractSources"] = forged;
            assert!(!project_valid(&altered));
        }
        let mut legacy = source.clone();
        legacy["decisionAttestations"][0]["kind"] = json!("native-decision-confirmation-v1");
        legacy["decisionAttestations"][0]
            .as_object_mut()
            .unwrap()
            .remove("contractSources");
        assert!(!project_valid(&legacy));
        let mut weakened = source.clone();
        weakened["messages"][0]["parts"][0]["text"] = json!(json!({
            "clackAcceptance":2,"workspaceId":workspace_id,
            "requirements":[{"id":"deliver","title":"Deliver report","criteria":[
                {"id":"exists","condition":{"kind":"artifact-exists","path":"report.txt"}},
                {"id":"exact","condition":{"kind":"artifact-exists","path":"report.txt"}}
            ]}]
        })
        .to_string());
        assert!(!project_valid(&weakened));
        std::fs::write(dir.path().join("report.txt"), "wrong").unwrap();
        assert_eq!(review(&source)["outcome"], "failed");
        std::fs::remove_file(dir.path().join("report.txt")).unwrap();
        assert_eq!(review(&source)["outcome"], "blocked");
        let mut invalid = source.clone();
        invalid
            .as_object_mut()
            .unwrap()
            .remove("decisionAttestations");
        invalid["messages"][2]["parts"][0]["text"] = json!(
            r#"{"clackDecision":1,"id":"deliver-choice","content":"Not a valid contract","requirementIds":["deliver"],"verificationCriterionIds":["unknown"]}"#
        );
        assert!(project(
            &ended,
            &invalid,
            &json!({"revision":0,"todos":[]}),
            &json!({"revision":0,"tasks":[]}),
            &[ended.clone()]
        )
        .is_err());
        invalid["messages"][2]["parts"][0]["text"] = json!(
            r#"{"clackDecision":1,"id":"deliver-choice","content":"Partial contract","requirementIds":["deliver"],"verificationCriterionIds":["exists"]}"#
        );
        assert!(!project_valid(&invalid));
    }

    #[test]
    fn confirmed_replacement_binds_all_retired_decision_originals() {
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::modules::workspace::WorkspaceRegistry::default();
        registry.authorize(dir.path()).unwrap();
        let root = crate::modules::fs::to_canon(dir.path());
        let workspace_id = format!(
            "local:{}",
            if cfg!(windows) {
                root.to_lowercase()
            } else {
                root.clone()
            }
        );
        std::fs::write(dir.path().join("report.txt"), "report").unwrap();
        let mut ended = meta();
        ended["mission"] = json!({"id":A,"revision":4,"generation":5,"runStarts":[10,20,30,40],
            "instructionIds":["one","two","three","four"],"recoveryStarts":[10]});
        ended["profile"] =
            json!({"workspaceId":workspace_id,"workspaceRoot":root,"agentId":"coder"});
        ended["run"] = json!({"state":"completed","missionId":A,"missionRevision":4,"executionGeneration":5,
            "startedAt":40,"endedAt":50,"workspaceId":workspace_id,"workspaceRoot":root,"budget":{"phase":"complete"}});
        let mut source = transcript();
        source["messages"][0]["parts"][0]["text"] = json!(json!({
            "clackAcceptance":2,"workspaceId":workspace_id,
            "requirements":[{"id":"deliver","title":"Deliver report","criteria":[
                {"id":"exact","condition":{"kind":"artifact-text-equals","path":"report.txt","text":"report"}}
            ]}]
        }).to_string());
        source["messages"][2]["parts"][0]["text"] =
            json!(r#"{"clackDecision":1,"id":"original","content":"Use initial policy"}"#);
        source["messages"].as_array_mut().unwrap().extend([
            json!({"id":"three","role":"user","parts":[{"type":"text","text":r#"{"clackDecision":1,"id":"intermediate","content":"Use interim policy","supersedes":["original"]}"#}]}),
            json!({"id":"four","role":"user","parts":[{"type":"text","text":r#"{"clackDecision":1,"id":"replacement","content":"Use exact report contract","supersedes":["intermediate"],"requirementIds":["deliver"],"verificationCriterionIds":["exact"]}"#}]}),
        ]);
        let digest = super::super::hash(&source["messages"][4]).unwrap();
        let capture =
            super::super::mission_decisions::capture(&ended, &source, A, "replacement", &digest)
                .unwrap();
        assert_eq!(capture.superseded_originals.len(), 2);
        assert!(capture
            .superseded_originals
            .contains(&source["messages"][2]));
        assert!(capture
            .superseded_originals
            .contains(&source["messages"][3]));
        let review = |meta: &Value, source: &Value| -> Result<Value> {
            let mut packet = project(
                meta,
                source,
                &json!({"revision":0,"todos":[]}),
                &json!({"revision":0,"tasks":[]}),
                std::slice::from_ref(meta),
            )?;
            packet["toolEffects"] = json!([]);
            packet["unattributedToolEffects"] = json!([]);
            super::super::mission_completion::assess_with_registry(
                meta,
                &packet,
                source,
                Some(&registry),
            )
        };
        assert_ne!(review(&ended, &source).unwrap()["outcome"], "verified");
        source["decisionAttestations"] =
            json!([super::super::mission_decisions::confirmed_receipt(
                &capture, 51
            )]);
        assert_eq!(
            source["decisionAttestations"][0]["contractSources"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        assert_eq!(review(&ended, &source).unwrap()["outcome"], "verified");
        let mut omitted = source.clone();
        omitted["decisionAttestations"][0]["contractSources"]
            .as_array_mut()
            .unwrap()
            .remove(1);
        assert!(review(&ended, &omitted).is_err());
        let mut substituted = source.clone();
        substituted["messages"][2]["parts"][0]["text"] =
            json!(r#"{"clackDecision":1,"id":"original","content":"Different initial policy"}"#);
        assert!(review(&ended, &substituted).is_err());
        // A later criterion replacement does not rewrite the confirmed contract.
        // Retain consent as historical provenance, but do not discharge it.
        ended["mission"]["revision"] = json!(5);
        ended["mission"]["generation"] = json!(6);
        ended["mission"]["runStarts"]
            .as_array_mut()
            .unwrap()
            .push(json!(60));
        ended["mission"]["instructionIds"]
            .as_array_mut()
            .unwrap()
            .push(json!("five"));
        ended["run"]["missionRevision"] = json!(5);
        ended["run"]["executionGeneration"] = json!(6);
        ended["run"]["startedAt"] = json!(60);
        ended["run"]["endedAt"] = json!(70);
        source["messages"].as_array_mut().unwrap().push(json!({
            "id":"five","role":"user","parts":[{"type":"text","text":json!({
                "clackAcceptance":2,"workspaceId":workspace_id,"requirements":[{"id":"new-deliver","title":"New report",
                    "supersedesIds":["deliver"],"criteria":[{"id":"new-exact","condition":{"kind":"artifact-exists","path":"report.txt"}}]}]
            }).to_string()}]
        }));
        let revised = review(&ended, &source).unwrap();
        assert_eq!(revised["outcome"], "blocked");
        assert_eq!(
            revised["decisions"][2]["acceptance"],
            "native-user-confirmed"
        );
        assert_eq!(revised["decisions"][2]["associationStatus"], "unresolved");
    }

    #[test]
    fn native_build_exit_evidence_does_not_discharge_unknown_process_effects() {
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::modules::workspace::WorkspaceRegistry::default();
        registry.authorize(dir.path()).unwrap();
        let canonical = std::fs::canonicalize(dir.path()).unwrap();
        let root = crate::modules::fs::to_canon(&canonical);
        let workspace_id = format!(
            "local:{}",
            if cfg!(windows) {
                root.to_lowercase()
            } else {
                root.clone()
            }
        );
        std::fs::write(dir.path().join("source.txt"), "source").unwrap();
        let revision = crate::modules::shell::verification::snapshot(&canonical)
            .revision
            .unwrap();
        let mut ended = meta();
        ended["profile"] =
            json!({"workspaceId":workspace_id,"workspaceRoot":root,"agentId":"coder"});
        ended["run"]["workspaceId"] = json!(workspace_id);
        ended["run"]["workspaceRoot"] = json!(root);
        ended["run"]["agentId"] = json!("coder");
        ended["run"]["state"] = json!("completed");
        ended["run"]["endedAt"] = json!(30);
        ended["run"]["budget"] = json!({"phase":"complete"});
        let mut source = transcript();
        source["messages"][0]["parts"][0]["text"] = json!(json!({
            "clackAcceptance":2,"workspaceId":workspace_id,
            "requirements":[{"id":"build","title":"Run typecheck","criteria":[
                {"id":"check","condition":{"kind":"native-check","command":"tf_build_run:build_typecheck","expectedExitCode":0}}
            ]}]
        }).to_string());
        let mut packet = project(
            &ended,
            &source,
            &json!({"revision":0,"todos":[]}),
            &json!({"revision":0,"tasks":[]}),
            &[ended.clone()],
        )
        .unwrap();
        let record = &packet["requirements"]["criteria"][0];
        let criterion = &record["criteria"][0];
        let binding = super::super::hash(&json!({
            "requirementId":record["id"],"instructionId":record["instructionId"],
            "instructionDigest":record["sourceDigest"],"admission":record["execution"],
            "workspaceId":record["workspaceId"],"criterionId":criterion["id"],
            "condition":criterion["condition"],"requiredTaskIds":criterion["requiredTaskIds"]
        }))
        .unwrap();
        let effect = json!({
            "id":"tf-build-receipt","attribution":"mission","sessionId":"chat","workspaceId":workspace_id,
            "agentId":"coder","missionId":A,"executionGeneration":3,"runId":20,"test":false,
            "kind":"native","tool":{"id":"tf.build.v1","version":1,"hash":super::super::digest(b"tf.build.v1")},
            "state":"succeeded","effect":"unknown","approval":"a".repeat(64),"receiptDigest":"b".repeat(64),"createdAt":21,
            "nativeBuild":{"command":"tf_build_run:build_typecheck","criterionBindings":[binding],
                "beforeRevision":revision,"receipt":{"digest":"c".repeat(64),"startedAt":21,"endedAt":22,
                    "terminal":"completed","exitCode":0,"processStarted":true,"effect":"Unknown","afterRevision":revision,
                    "commandAdapter":"pinned_npm","executable":"C:/Program Files/nodejs/npm.cmd",
                    "argv":["run","check-types","--ignore-scripts"],"stdoutDigest":"d".repeat(64),"stderrDigest":"e".repeat(64),
                    "stdoutBytes":10,"stderrBytes":0,"stdoutTruncated":false,"stderrTruncated":false}}
        });
        packet["toolEffects"] = json!([effect.clone()]);
        packet["unattributedToolEffects"] = json!([]);
        let assess = |packet: &Value| {
            super::super::mission_completion::assess_with_registry(
                &ended,
                packet,
                &source,
                Some(&registry),
            )
            .unwrap()
        };
        let review = assess(&packet);
        assert_eq!(review["outcome"], "uncertain-external-outcome");
        assert_eq!(
            review["verification"]["criteria"][0]["state"],
            "verified-complete"
        );
        assert_eq!(
            review["verification"]["criteria"][0]["authority"],
            "native-build-exit-observation"
        );
        for (field, value) in [
            ("beforeRevision", json!("d".repeat(64))),
            ("criterionBindings", json!(["e".repeat(64)])),
        ] {
            let mut altered = packet.clone();
            altered["toolEffects"][0]["nativeBuild"][field] = value;
            assert_ne!(
                assess(&altered)["verification"]["criteria"][0]["state"],
                "verified-complete"
            );
        }
        for (field, value) in [
            ("missionId", json!("foreign")),
            ("sessionId", json!("foreign")),
            ("workspaceId", json!("local:/foreign")),
            ("executionGeneration", json!(99)),
            ("approval", Value::Null),
        ] {
            let mut altered = packet.clone();
            altered["toolEffects"][0][field] = value;
            assert_ne!(
                assess(&altered)["verification"]["criteria"][0]["state"],
                "verified-complete"
            );
        }
        let mut malformed = packet.clone();
        malformed["toolEffects"][0]["nativeBuild"]["criterionBindings"] = json!([]);
        assert!(super::super::mission_completion::assess_with_registry(
            &ended,
            &malformed,
            &source,
            Some(&registry)
        )
        .is_err());
        let mut newer = effect.clone();
        newer["id"] = json!("interrupted-newer");
        newer["createdAt"] = json!(23);
        newer["state"] = json!("interrupted");
        newer["nativeBuild"]["receipt"] = Value::Null;
        let mut interrupted = packet.clone();
        interrupted["toolEffects"] = json!([effect.clone(), newer]);
        assert_ne!(
            assess(&interrupted)["verification"]["criteria"][0]["state"],
            "verified-complete"
        );
        let mut failed = packet.clone();
        failed["toolEffects"][0]["state"] = json!("failed");
        failed["toolEffects"][0]["nativeBuild"]["receipt"]["terminal"] = json!("failed");
        failed["toolEffects"][0]["nativeBuild"]["receipt"]["exitCode"] = json!(1);
        let mismatch = assess(&failed);
        assert_eq!(mismatch["verification"]["criteria"][0]["state"], "failed");
        assert_eq!(mismatch["outcome"], "uncertain-external-outcome");
        let mut context_effect = effect;
        super::super::custom_tools::execution::native_build::compact_context(&mut context_effect);
        assert!(context_effect["nativeBuild"]
            .get("criterionBindings")
            .is_none());
        assert_eq!(context_effect["nativeBuild"]["boundCriterionCount"], 1);
        assert_eq!(
            context_effect["nativeBuild"]["sourceWitness"],
            "matched-before-after"
        );
        assert_eq!(context_effect["receiptDigest"], "b".repeat(64));
        std::fs::write(dir.path().join("source.txt"), "changed").unwrap();
        assert_ne!(
            assess(&packet)["verification"]["criteria"][0]["state"],
            "verified-complete"
        );
    }

    #[test]
    fn multiple_explicit_artifacts_verify_only_with_current_authorized_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::modules::workspace::WorkspaceRegistry::default();
        registry.authorize(dir.path()).unwrap();
        let root = crate::modules::fs::to_canon(dir.path());
        let workspace_id = format!(
            "local:{}",
            if cfg!(windows) {
                root.to_lowercase()
            } else {
                root.clone()
            }
        );
        std::fs::write(dir.path().join("report.txt"), "report").unwrap();
        std::fs::write(dir.path().join("result.txt"), "result").unwrap();
        let mut ended = meta();
        ended["profile"] =
            json!({"workspaceId":workspace_id,"workspaceRoot":root,"agentId":"coder"});
        ended["run"]["workspaceId"] = json!(workspace_id);
        ended["run"]["workspaceRoot"] = json!(root);
        ended["run"]["state"] = json!("completed");
        ended["run"]["endedAt"] = json!(30);
        ended["run"]["budget"] = json!({"phase":"complete"});
        let mut source = transcript();
        source["messages"][0]["parts"][0]["text"] = json!(json!({
            "clackAcceptance":2,"workspaceId":workspace_id,
            "requirements":[{"id":"deliver","title":"Deliver report","criteria":[
                {"id":"exists","condition":{"kind":"artifact-exists","path":"report.txt"}},
                {"id":"exact","condition":{"kind":"artifact-text-equals","path":"report.txt","text":"report"}}
            ]}]
        }).to_string());
        source["messages"][2]["parts"][0]["text"] = json!(json!({
            "clackAcceptance":2,"workspaceId":workspace_id,
            "requirements":[{"id":"result","title":"Deliver result","criteria":[
                {"id":"digest","condition":{"kind":"artifact-sha256","path":"result.txt","sha256":super::super::digest(b"result")}}
            ]}]
        }).to_string());
        let todos = json!({"revision":1,"todos":[{"id":"deliver","title":"Deliver report","status":"completed"},{"id":"result","title":"Deliver result","status":"pending"}]});
        let mut packet = project(
            &ended,
            &source,
            &todos,
            &json!({"revision":0,"tasks":[]}),
            &[ended.clone()],
        )
        .unwrap();
        packet["toolEffects"] = json!([]);
        packet["unattributedToolEffects"] = json!([]);
        let review = |packet: &Value, registry: &crate::modules::workspace::WorkspaceRegistry| {
            super::super::mission_completion::assess_with_registry(
                &ended,
                packet,
                &source,
                Some(registry),
            )
            .unwrap()
        };
        let verified = review(&packet, &registry);
        assert_eq!(verified["outcome"], "verified", "{verified}");
        assert_eq!(verified["verification"]["kind"], "artifact-criteria-v2");
        assert_eq!(
            verified["verification"]["criteria"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        assert_eq!(verified, review(&packet, &registry));
        // A projected view cannot remove or substitute a protected criterion.
        let mut omitted = packet.clone();
        omitted["requirements"]
            .as_object_mut()
            .unwrap()
            .remove("criteria");
        omitted["instructions"][0]["original"] = Value::Null;
        assert!(super::super::mission_completion::assess_with_registry(
            &ended,
            &omitted,
            &source,
            Some(&registry)
        )
        .is_err());
        let mut substituted = packet.clone();
        substituted["requirements"]["criteria"][0]["criteria"][1]["condition"]["text"] =
            json!("anything");
        assert!(super::super::mission_completion::assess_with_registry(
            &ended,
            &substituted,
            &source,
            Some(&registry)
        )
        .is_err());
        assert_eq!(
            review(
                &packet,
                &crate::modules::workspace::WorkspaceRegistry::default()
            )["outcome"],
            "blocked"
        );
        std::fs::write(dir.path().join("result.txt"), "wrong!").unwrap();
        let changed = review(&packet, &registry);
        assert_eq!(changed["outcome"], "failed");
        assert_ne!(verified["sourceDigest"], changed["sourceDigest"]);
        std::fs::remove_file(dir.path().join("report.txt")).unwrap();
        assert_eq!(review(&packet, &registry)["outcome"], "blocked");
        std::fs::write(dir.path().join("report.txt"), "report").unwrap();
        std::fs::write(dir.path().join("result.txt"), "result").unwrap();
        packet["requirements"]["todos"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":"extra","title":"Other work","status":"completed"}));
        assert_ne!(review(&packet, &registry)["outcome"], "verified");
        packet["unattributedToolEffects"] =
            json!([{"id":"unknown","effect":"unknown","state":"interrupted"}]);
        assert_eq!(
            review(&packet, &registry)["outcome"],
            "uncertain-external-outcome"
        );

        // A later original cannot be discharged just because earlier
        // artifact criteria match. Human and native command criteria remain
        // unverified until their own authorities actually establish proof.
        for (replacement, expected) in [
            ("Review the report for accuracy".to_owned(), "unfinished"),
            (json!({"clackAcceptance":2,"requirements":[{"id":"review","title":"Review","criteria":[{"id":"manual","condition":{"kind":"human-review","description":"Review accuracy"}}]}]}).to_string(), "unverified"),
            (json!({"clackAcceptance":2,"requirements":[{"id":"test","title":"Test","criteria":[{"id":"native","condition":{"kind":"native-check","command":"echo not executed","expectedExitCode":0}}]}]}).to_string(), "unverified"),
        ] {
            let mut changed_source = source.clone();
            changed_source["messages"][2]["parts"][0]["text"] = json!(replacement);
            let mut changed_packet = project(
                &ended, &changed_source, &json!({"revision":0,"todos":[]}),
                &json!({"revision":0,"tasks":[]}), &[ended.clone()]
            ).unwrap();
            changed_packet["toolEffects"] = json!([]);
            changed_packet["unattributedToolEffects"] = json!([]);
            let result = super::super::mission_completion::assess_with_registry(
                &ended, &changed_packet, &changed_source, Some(&registry)
            ).unwrap();
            assert_eq!(result["outcome"], expected, "{result}");
        }

        // A protected explicit replacement is authoritative even when an
        // older mutable Todo has not yet been marked superseded.
        let mut replacement_source = source.clone();
        replacement_source["messages"][2]["parts"][0]["text"] = json!(json!({
            "clackAcceptance":2,"workspaceId":workspace_id,
            "requirements":[{"id":"result","title":"Deliver result","supersedesIds":["deliver"],
                "criteria":[{"id":"digest","condition":{"kind":"artifact-sha256","path":"result.txt","sha256":super::super::digest(b"result")}}]}]
        }).to_string());
        let mut replacement_packet = project(
            &ended, &replacement_source, &json!({"revision":1,"todos":[{"id":"deliver","title":"Deliver report","status":"pending"}]}),
            &json!({"revision":0,"tasks":[]}), &[ended.clone()]
        ).unwrap();
        replacement_packet["toolEffects"] = json!([]);
        replacement_packet["unattributedToolEffects"] = json!([]);
        std::fs::remove_file(dir.path().join("report.txt")).unwrap();
        let replacement = super::super::mission_completion::assess_with_registry(
            &ended,
            &replacement_packet,
            &replacement_source,
            Some(&registry),
        )
        .unwrap();
        assert_eq!(replacement["outcome"], "verified", "{replacement}");
        assert_eq!(
            replacement["verification"]["superseded"][0]["requirementId"],
            "deliver"
        );
        assert_eq!(
            replacement["verification"]["superseded"][0]["supersededBy"],
            json!(["result"])
        );
    }

    #[test]
    fn decision_conflicts_and_unresolved_associations_block_native_completion() {
        let mut source = transcript();
        source["messages"][0]["parts"][0]["text"] =
            json!(r#"{"clackDecision":1,"id":"a","content":"Use A"}"#);
        source["messages"][2]["parts"][0]["text"] = json!(
            r#"{"clackDecision":1,"id":"b","content":"Use B","contradicts":["a"],"requirementIds":["verify"],"taskIds":["worker-task"]}"#
        );
        let mut ended = meta();
        ended["run"]["state"] = json!("completed");
        ended["run"]["endedAt"] = json!(30);
        let execution =
            json!({"missionId":A,"missionRevision":1,"executionGeneration":1,"startedAt":10});
        let todos = json!({"revision":1,"todos":[{"id":"verify","title":"Verify","status":"completed"}],
            "admissions":{"verify":{"instructionId":"one","execution":execution}}});
        let peers = json!({"revision":1,"tasks":[{"id":"worker-task","sourceSessionId":"chat","sourceExecution":execution,
            "sourceParentTaskId":null,"status":"completed","targetSessionId":"worker"}]});
        let packet = |todos: &Value, peers: &Value| {
            let mut packet = project(&ended, &source, todos, peers, &[ended.clone()]).unwrap();
            packet["toolEffects"] = json!([]);
            packet["unattributedToolEffects"] = json!([]);
            packet
        };
        let linked = packet(&todos, &peers);
        assert_eq!(linked["decisions"][1]["associationStatus"], "resolved");
        assert_eq!(linked["decisions"][0]["state"], "conflicted");
        let receipt = super::super::mission_completion::assess(&ended, &linked, &source).unwrap();
        assert_eq!(receipt["outcome"], "blocked");
        assert!(receipt["obligations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["kind"] == "decision"
                && row["reason"] == "unresolved-decision-contradiction"));
        let mut late = todos.clone();
        late["admissions"]["verify"] = json!({"instructionId":"two","execution":{"missionId":A,"missionRevision":2,"executionGeneration":3,"startedAt":20}});
        assert_eq!(
            packet(&late, &peers)["decisions"][1]["associationStatus"],
            "unresolved"
        );
        let mut foreign = peers.clone();
        foreign["tasks"][0]["sourceSessionId"] = json!("other");
        assert_eq!(
            packet(&todos, &foreign)["decisions"][1]["associationStatus"],
            "unresolved"
        );
    }
    #[test]
    fn active_root_snapshot_rejects_substituted_durable_source() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let mut disk = json!({"sessions":[meta()],"messages:chat":transcript()["messages"],"transcript-revision:chat":8});
        let original = serde_json::to_vec(&disk).unwrap();
        std::fs::write(&path, &original).unwrap();
        let store = SessionFile::default();
        let acknowledged = root_transcript(&store, &path, "chat", false).unwrap();
        disk["messages:chat"][0]["parts"][0]["text"] = json!("Substituted original");
        let substituted = serde_json::to_vec(&disk).unwrap();
        std::fs::write(&path, &substituted).unwrap();
        assert!(root_transcript(&store, &path, "chat", false).is_err());
        assert!(root_transcript(&store, &path, "chat", true)
            .unwrap_err()
            .starts_with("mission_completion_root_not_durable"));
        assert_eq!(std::fs::read(&path).unwrap(), substituted);
        assert_eq!(store.transcript(&path, "chat").unwrap(), acknowledged);
        std::fs::write(&path, original).unwrap();
        assert_eq!(
            root_transcript(&store, &path, "chat", false).unwrap(),
            acknowledged
        );
    }

    #[test]
    fn terminal_review_reopens_native_source_and_does_not_certify_an_edited_response() {
        use super::super::{mission_completion, session_file::SessionFile};
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let prior = json!({"id":"chat","title":"Exact response","createdAt":1,"updatedAt":10,
            "mission":{"id":A,"revision":1,"generation":1,"runStarts":[10],"instructionIds":["one"]},"missionHistory":[],
            "run":{"state":"running","missionId":A,"missionRevision":1,"executionGeneration":1,
                "startedAt":10,"budget":{"phase":"complete"}}});
        let mut ended = prior.clone();
        ended["run"]["state"] = json!("completed");
        ended["run"]["endedAt"] = json!(20);
        ended["updatedAt"] = json!(20);
        let messages = json!([{"id":"one","role":"user","parts":[{"type":"text","text":"{\"clackAcceptance\":1,\"responseEquals\":\"OK\"}"}]},
            {"id":"answer","role":"assistant","parts":[{"type":"text","text":"OK"}],"metadata":{"clackAnswer":{"state":"complete"}}}]);
        std::fs::write(&path, serde_json::to_vec(&json!({"sessions":[prior.clone()],"messages:chat":messages,"transcript-revision:chat":2})).unwrap()).unwrap();
        let store = SessionFile::default();
        let snapshot = store
            .verified_transcripts(&path, &BTreeSet::from(["chat"]))
            .unwrap()
            .remove("chat")
            .unwrap();
        let projection = |meta: &Value, snapshot: &Value| {
            let mut packet = project(
                meta,
                snapshot,
                &json!({"revision":0,"todos":[]}),
                &json!({"revision":0,"tasks":[]}),
                std::slice::from_ref(meta),
            )
            .unwrap();
            packet["toolEffects"] = json!([]);
            packet["unattributedToolEffects"] = json!([]);
            packet
        };
        assert!(mission_completion::terminal_transition(&prior, &ended));
        let receipt = mission_completion::commit_review(
            &ended,
            &projection(&prior, &snapshot),
            &snapshot,
            2,
            None,
            || store.compare_sessions(&path, &json!([prior]), json!([ended.clone()])),
        )
        .unwrap()
        .unwrap();
        assert_eq!(receipt["outcome"], "verified");
        let reopened = SessionFile::default();
        assert_eq!(
            reopened.get(&path, "sessions").unwrap().unwrap(),
            json!([ended.clone()])
        );
        let snapshot = reopened
            .verified_transcripts(&path, &BTreeSet::from(["chat"]))
            .unwrap()
            .remove("chat")
            .unwrap();
        assert_eq!(
            mission_completion::assess(&ended, &projection(&ended, &snapshot), &snapshot).unwrap(),
            receipt
        );
        let mut disk: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        disk["messages:chat"][1]["parts"][0]["text"] = json!("Changed");
        std::fs::write(&path, serde_json::to_vec(&disk).unwrap()).unwrap();
        assert!(reopened
            .verified_transcripts(&path, &BTreeSet::from(["chat"]))
            .is_err());
        // A later process can inspect changed retained evidence, but it may
        // not present the old verification as a current snapshot.
        let changed = SessionFile::default()
            .verified_transcripts(&path, &BTreeSet::from(["chat"]))
            .unwrap()
            .remove("chat")
            .unwrap();
        let review =
            mission_completion::assess(&ended, &projection(&ended, &changed), &changed).unwrap();
        assert_eq!(review["outcome"], "failed");
        assert_ne!(review["sourceDigest"], receipt["sourceDigest"]);
    }

    #[test]
    fn restoration_projection_requires_the_current_execution_and_all_protected_originals() {
        let current = meta();
        let original = transcript();
        let restored = restoration_projection(&current, &original).unwrap();
        assert_eq!(restored["messages"], original["messages"]);
        assert_eq!(restored["revision"], 8);
        assert_eq!(restored["execution"]["executionGeneration"], 3);
        let mut missing = original.clone();
        missing["messages"].as_array_mut().unwrap().remove(0);
        assert!(restoration_projection(&current, &missing).is_err());
        let mut stale = current.clone();
        stale["run"]["executionGeneration"] = json!(2);
        assert!(restoration_projection(&stale, &original).is_err());
        let mut ended = current.clone();
        ended["run"]["state"] = json!("completed");
        assert!(restoration_projection(&ended, &original).is_err());
    }
    #[test]
    fn source_projection_reconstructs_both_admissions_and_exact_nested_edges() {
        let meta = meta();
        let source =
            json!({"missionId":A,"missionRevision":1,"executionGeneration":2,"startedAt":10});
        let target =
            json!({"missionId":B,"missionRevision":1,"executionGeneration":1,"startedAt":30});
        let peers = json!({"revision":7,"tasks":[
            {"id":"a","sourceSessionId":"chat","sourceExecution":source,"sourceParentTaskId":null,"targetSessionId":"worker","targetExecution":target,"status":"completed","requirementIds":["must-do"]},
            {"id":"b","sourceSessionId":"worker","sourceExecution":target,"sourceParentTaskId":"a","targetSessionId":"deleted","status":"completed","parentTaskId":"unrelated","requirementIds":["must-do"]},
            {"id":"c","sourceSessionId":"chat","sourceExecution":{"missionId":B},"status":"completed"},
            {"id":"d","sourceSessionId":"worker","parentTaskId":"a","status":"completed"},
            {"id":"legacy","sourceSessionId":"chat","status":"completed"}],
            "resultWitnesses":{"a":{"responseMessageId":"answer"},"b":{"responseMessageId":"deleted-answer"}}});
        let todos = json!({"revision":2,"todos":[{"id":"must-do","title":"Verify the deliverable","status":"pending"}],
            "admissions":{"must-do":{"execution":{"missionId":A,"missionRevision":1,"executionGeneration":1,"startedAt":10},"instructionId":"one"}}});
        let sessions = [meta.clone(), json!({"id":"worker"})];
        let projected = project(&meta, &transcript(), &todos, &peers, &sessions).unwrap();
        assert_eq!(projected["requirements"], todos);
        assert_eq!(projected["instructions"][0]["original"]["id"], "one");
        assert_eq!(projected["instructions"][1]["original"]["id"], "two");
        assert_eq!(projected["tasks"].as_array().unwrap().len(), 2);
        assert_eq!(projected["tasks"][0]["requirementIds"], json!(["must-do"]));
        assert!(projected["tasks"][1].get("requirementIds").is_none());
        assert_eq!(
            projected["tasks"][0]["resultSource"],
            "retained-reference-not-revalidated"
        );
        assert_eq!(
            projected["tasks"][1]["resultSource"],
            "source-session-unavailable"
        );
        assert_eq!(projected["unattributedTaskIds"], json!(["legacy"]));
        let reopened: Value =
            serde_json::from_str(&serde_json::to_string(&peers).unwrap()).unwrap();
        assert_eq!(
            projected,
            project(&meta, &transcript(), &todos, &reopened, &sessions).unwrap()
        );
        let mut stale = peers.clone();
        stale["tasks"][1]["sourceExecution"]["executionGeneration"] = json!(2);
        assert!(project(&meta, &transcript(), &todos, &stale, &sessions).is_err());
        stale = peers;
        stale["tasks"][0]["sourceExecution"]["executionGeneration"] = json!(3);
        assert!(project(&meta, &transcript(), &todos, &stale, &sessions).is_err());
    }

    #[test]
    fn missing_reordered_duplicate_or_wrong_role_originals_fail_and_unknown_stays_unknown() {
        let meta = meta();
        let todos = json!({"revision":0,"todos":[]});
        let peers = json!({"revision":0,"tasks":[]});
        let project_source =
            |source: &Value| project(&meta, source, &todos, &peers, std::slice::from_ref(&meta));
        let mut source = transcript();
        source["messages"].as_array_mut().unwrap().swap(0, 2);
        assert!(project_source(&source).is_err());
        source = transcript();
        source["messages"].as_array_mut().unwrap().remove(0);
        assert!(project_source(&source).is_err());
        source = transcript();
        let duplicate = source["messages"][0].clone();
        source["messages"].as_array_mut().unwrap().push(duplicate);
        assert!(project_source(&source).is_err());
        source = transcript();
        source["messages"][0]["role"] = json!("assistant");
        assert!(project_source(&source).is_err());
        let mut legacy = meta;
        legacy["mission"]["instructionIds"][0] = Value::Null;
        assert!(project(
            &legacy,
            &transcript(),
            &todos,
            &peers,
            std::slice::from_ref(&legacy)
        )
        .unwrap()["instructions"][0]["original"]
            .is_null());
    }

    #[test]
    fn claimed_parent_edges_must_exist_and_be_acyclic() {
        let meta = meta();
        let source =
            json!({"missionId":A,"missionRevision":2,"executionGeneration":3,"startedAt":20});
        let mut peers = json!({"revision":7,"tasks":[{"id":"self","sourceSessionId":"chat","sourceExecution":source,"sourceParentTaskId":"self","targetSessionId":"chat","targetExecution":source,"status":"running"}]});
        let todos = json!({"revision":0,"todos":[]});
        let check = |peers: &Value| {
            project(
                &meta,
                &transcript(),
                &todos,
                peers,
                std::slice::from_ref(&meta),
            )
        };
        assert_eq!(
            check(&peers).unwrap_err(),
            "mission_context_task_parent_cycle"
        );
        peers["tasks"][0]["sourceParentTaskId"] = json!("missing");
        assert_eq!(
            check(&peers).unwrap_err(),
            "mission_context_task_parent_missing"
        );
    }

    #[test]
    fn hydrates_only_selected_witnesses_from_reopened_originals_and_withholds_unreadable_text() {
        use super::super::session_file::SessionFile;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let mut meta = meta();
        meta["profile"] = json!({"workspaceId":"local:/w","workspaceRoot":"/w"});
        meta["run"]["workspaceId"] = json!("local:/w");
        let target_execution =
            json!({"missionId":B,"missionRevision":1,"executionGeneration":1,"startedAt":30});
        let target = json!({"id":"worker","missionHistory":[{"id":B,"revision":1,"generation":1,"runStarts":[30],"instructionIds":["peer-handoff:child"]}],
            "mission":{"id":"33333333-3333-4333-8333-333333333333","revision":1,"generation":2,"runStarts":[40],"instructionIds":["new-objective"]},
            "run":{"state":"running","missionId":"33333333-3333-4333-8333-333333333333","missionRevision":1,"executionGeneration":2,"startedAt":40}});
        let handoff = json!({"id":"peer-handoff:child","role":"user","parts":[{"type":"text","text":"Private handoff body"}]});
        let response = json!({"id":"answer","role":"assistant","parts":[{"type":"text","text":"Previously shared finding"},{"type":"reasoning","text":"Private reasoning"}]});
        let digest = |message: &Value| {
            let mut value = message.clone();
            value.sort_all_objects();
            super::super::hash(&value).unwrap()
        };
        let task = json!({"id":"child","status":"completed","sourceSessionId":"chat","sourceExecution":{"missionId":A,"missionRevision":2,"executionGeneration":3,"startedAt":20},"sourceParentTaskId":null,
            "targetSessionId":"worker","targetExecution":target_execution,"targetAgentId":"a","targetModelId":"m","workspaceId":"local:/w","workspaceRoot":"/w",
            "result":{"targetSessionId":"worker","targetAgentId":"a","targetModelId":"m","responseMessageId":"answer","summary":"Previously shared finding"}});
        let witness = json!({"targetSessionId":"worker","targetExecution":target_execution,"transcriptRevision":4,"handoffMessageId":"peer-handoff:child","handoffDigest":digest(&handoff),"responseMessageId":"answer","responseDigest":digest(&response)});
        let peers = json!({"revision":7,"tasks":[task, {"id":"unrelated","sourceSessionId":"other","targetSessionId":"unrelated-worker","status":"completed"}],"resultWitnesses":{"child":witness}});
        let sessions = [meta.clone(), target.clone()];
        let messages = json!([handoff,response,{"id":"new-objective","role":"user","parts":[{"type":"text","text":"Different objective"}]},{"id":"new-answer","role":"assistant","parts":[{"type":"text","text":"Unrelated private result"}]}]);
        std::fs::write(&path, serde_json::to_vec(&json!({"sessions":sessions,"messages:worker":messages,"transcript-revision:worker":5})).unwrap()).unwrap();
        let reopen = |authorized| {
            let mut projection = project(
                &meta,
                &transcript(),
                &json!({"revision":0,"todos":[]}),
                &peers,
                &sessions,
            )
            .unwrap();
            let store = SessionFile::default();
            hydrate_results(
                &mut projection,
                &peers,
                &sessions,
                &meta,
                authorized,
                &BTreeSet::new(),
                |id| {
                    assert_eq!(id, "worker");
                    store.transcript(&path, id)
                },
            )
            .unwrap();
            projection
        };
        let restored = reopen(true);
        assert_eq!(restored, reopen(true));
        assert_eq!(restored["tasks"][0]["resultSource"], "revalidated-original");
        assert_eq!(
            restored["tasks"][0]["resultText"],
            "Previously shared finding"
        );
        let rendered = restored.to_string();
        for secret in [
            "Private handoff body",
            "Private reasoning",
            "Unrelated private result",
            "Different objective",
        ] {
            assert!(!rendered.contains(secret));
        }
        let denied = reopen(false);
        assert_eq!(
            denied["tasks"][0]["resultTextStatus"],
            "source-scope-unavailable"
        );
        assert!(denied["tasks"][0].get("resultText").is_none());
        // The root may track nested effects without inheriting the direct
        // requester's evidence disclosure authority. Worktree results are
        // likewise not current root-checkout facts.
        for (field, value) in [
            ("sourceSessionId", json!("worker")),
            ("worktree", json!({"checkoutRoot":"/isolated"})),
            ("workspaceRoot", json!("/other")),
        ] {
            let mut changed = peers.clone();
            changed["tasks"][0][field] = value;
            let mut projection = project(
                &meta,
                &transcript(),
                &json!({"revision":0,"todos":[]}),
                &peers,
                &sessions,
            )
            .unwrap();
            hydrate_results(
                &mut projection,
                &changed,
                &sessions,
                &meta,
                true,
                &BTreeSet::new(),
                |_| Ok(json!({"revision":5,"messages":messages})),
            )
            .unwrap();
            assert_eq!(
                projection["tasks"][0]["resultTextStatus"], "source-scope-unavailable",
                "{field}"
            );
            assert!(projection["tasks"][0].get("resultText").is_none());
        }
        let mut damaged = messages.clone();
        damaged[1]["parts"][1]["text"] = json!("Changed original but same visible summary");
        let mut projection = project(
            &meta,
            &transcript(),
            &json!({"revision":0,"todos":[]}),
            &peers,
            &sessions,
        )
        .unwrap();
        assert!(hydrate_results(
            &mut projection,
            &peers,
            &sessions,
            &meta,
            true,
            &BTreeSet::new(),
            |_| Ok(json!({"revision":5,"messages":damaged}))
        )
        .is_err());
        let mut projection = project(
            &meta,
            &transcript(),
            &json!({"revision":0,"todos":[]}),
            &peers,
            &sessions[..1],
        )
        .unwrap();
        hydrate_results(
            &mut projection,
            &peers,
            &sessions[..1],
            &meta,
            true,
            &BTreeSet::new(),
            |_| Err("must not read deleted target".into()),
        )
        .unwrap();
        assert_eq!(
            projection["tasks"][0]["resultSource"],
            "source-session-unavailable"
        );
        assert!(projection["tasks"][0].get("resultText").is_none());
        for original in [json!([]), json!([handoff, messages[2], messages[3]])] {
            let mut projection = project(
                &meta,
                &transcript(),
                &json!({"revision":0,"todos":[]}),
                &peers,
                &sessions,
            )
            .unwrap();
            assert!(hydrate_results(
                &mut projection,
                &peers,
                &sessions,
                &meta,
                true,
                &BTreeSet::new(),
                |_| Ok(json!({"revision":5,"messages":original}))
            )
            .is_err());
            assert!(projection["tasks"][0].get("resultText").is_none());
        }
        let mut projection = project(
            &meta,
            &transcript(),
            &json!({"revision":0,"todos":[]}),
            &peers,
            &sessions,
        )
        .unwrap();
        assert!(hydrate_results(
            &mut projection,
            &peers,
            &sessions,
            &meta,
            true,
            &BTreeSet::new(),
            |_| Err("interrupted transcript read".into())
        )
        .is_err());
        assert!(projection["tasks"][0].get("resultText").is_none());
        let mut projection = project(
            &meta,
            &transcript(),
            &json!({"revision":0,"todos":[]}),
            &peers,
            &sessions,
        )
        .unwrap();
        hydrate_results(
            &mut projection,
            &peers,
            &sessions,
            &meta,
            true,
            &BTreeSet::from(["worker".to_owned()]),
            |_| Err("must not read tombstoned target".into()),
        )
        .unwrap();
        assert_eq!(
            projection["tasks"][0]["resultSource"],
            "source-session-unavailable"
        );
        assert!(projection["tasks"][0].get("resultText").is_none());
    }

    #[test]
    fn long_horizon_native_admissions_recovery_and_guardian_share_retained_sources() {
        use super::super::{
            custom_tools::execution, mission_completion, session_file::SessionFile,
        };
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let todo_path = directory.path().join("todos.json");
        let peer_path = directory.path().join("peers.json");
        let effect_path = directory.path().join("tools.json");
        let store = SessionFile::default();
        let mut entries = json!([]);
        let mut root = json!({"id":"chat","missionHistory":[],"profile":{"workspaceId":"local:/w","workspaceRoot":"/w"},
            "mission":{"id":A,"revision":1,"generation":1,"runStarts":[10],"instructionIds":["one"],"recoveryStarts":[]},
            "run":{"state":"running","missionId":A,"missionRevision":1,"executionGeneration":1,"startedAt":10,
                "agentId":"a","modelId":"small","workspaceId":"local:/w","budget":{"phase":"complete"}}});
        let instruction = |id: &str, text: &str| json!({"id":id,"role":"user","parts":[{"type":"text","text":text}]});
        let execution_for = |meta: &Value| {
            json!({"missionId":meta["run"]["missionId"],"missionRevision":meta["run"]["missionRevision"],
            "executionGeneration":meta["run"]["executionGeneration"],"startedAt":meta["run"]["startedAt"]})
        };
        let admit =
            |store: &SessionFile, entries: &mut Value, meta: &Value, message: Value, revision| {
                let mut next = entries.clone();
                let list = next.as_array_mut().unwrap();
                if let Some(old) = list.iter_mut().find(|old| old["id"] == meta["id"]) {
                    *old = meta.clone();
                } else {
                    list.push(meta.clone());
                }
                mission::guard_updates(entries.as_array().unwrap(), list).unwrap();
                store
                    .admit_session(
                        &path,
                        entries,
                        next.clone(),
                        &mission::AdmissionSource {
                            session_id: meta["id"].as_str().unwrap().into(),
                            message,
                            expected_transcript_revision: revision,
                            expected_legacy_messages: None,
                        },
                    )
                    .unwrap();
                *entries = next;
            };
        let update = |store: &SessionFile, entries: &mut Value, meta: &Value| {
            let mut next = entries.clone();
            *next
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|old| old["id"] == meta["id"])
                .unwrap() = meta.clone();
            mission::guard_updates(entries.as_array().unwrap(), next.as_array().unwrap()).unwrap();
            store
                .compare_sessions(&path, entries, next.clone())
                .unwrap();
            *entries = next;
        };
        let answer = |store: &SessionFile, meta: &Value, id: &str, text: &str| {
            let session_id = meta["id"].as_str().unwrap();
            let source = store.transcript(&path, session_id).unwrap();
            let mut messages = source["messages"].clone();
            let response = json!({"id":id,"role":"assistant","parts":[{"type":"text","text":text}],"metadata":{"clackAnswer":{"state":"complete"}}});
            messages.as_array_mut().unwrap().push(response.clone());
            let expected = serde_json::from_value(
                json!({"revision":source["revision"],"execution":execution_for(meta)}),
            )
            .unwrap();
            store
                .compare_transcript(&path, session_id, &expected, messages)
                .unwrap();
            response
        };
        let first = instruction("one", "Retain first requirement");
        admit(&store, &mut entries, &root, first.clone(), 0);
        let original_execution = execution_for(&root);
        let scope = todo_ledger::Scope {
            session: "chat",
            mission: Some(A),
        };
        let todos = todo_ledger::TodoFile::default();
        let old_owner = serde_json::from_value(json!({"revision":0,"runStartedAt":10,"executionGeneration":1,"agentId":"a","workspaceId":"local:/w"})).unwrap();
        todo_ledger::guard_owner(&root, &scope, &old_owner).unwrap();
        let first_todo = json!({"id":"retain","title":"Retain requirement","status":"pending"});
        todos
            .compare_owned(&todo_path, &scope, &old_owner, json!([first_todo]), &root)
            .unwrap();
        let other_scope = todo_ledger::Scope {
            session: "chat",
            mission: Some(B),
        };
        let foreign_owner = serde_json::from_value(json!({"revision":0,"runStartedAt":1,"executionGeneration":1,"agentId":"a","workspaceId":"local:/w"})).unwrap();
        todos
            .compare(
                &todo_path,
                &other_scope,
                &foreign_owner,
                json!([{"id":"foreign","title":"Unrelated","status":"completed"}]),
            )
            .unwrap();
        // Simulate process loss after a native effect might have occurred, using
        // the real persisted execution format, not a model-authored receipt.
        let effects = SessionFile::default();
        effects.set(&effect_path, "executions", Some(json!({"version":1,"records":[{
            "id":"uncertain","epoch":"previous-process","window":"main","sessionId":"chat","workspaceId":"local:/w","agentId":"a",
            "runId":10,"missionId":A,"executionGeneration":1,"taskId":null,
            "tool":{"id":"tool","version":1,"hash":"a".repeat(64)},"toolName":"external","kind":"http","argumentsHash":"b".repeat(64),
            "permissions":["network"],"test":false,"state":"running","effect":"possible","createdAt":10,"updatedAt":10,
            "approval":"approved","nativeId":null,"result":null,"error":null,"transitions":[["running",10]]
        }]}))).unwrap();
        drop(effects);
        drop(store);
        let store = SessionFile::default();
        store.recover_startup(&path, 15).unwrap();
        entries = store.get(&path, "sessions").unwrap().unwrap();
        assert_eq!(entries[0]["run"]["state"], "interrupted");
        root = entries[0].clone();
        root["mission"]["generation"] = json!(2);
        root["mission"]["recoveryStarts"] = json!([10]);
        root["run"]["executionGeneration"] = json!(2);
        root["run"]["recoveryAttempts"] = json!(1);
        root["run"]["state"] = json!("running");
        root["run"].as_object_mut().unwrap().remove("endedAt");
        update(&store, &mut entries, &root);
        let source = store.transcript(&path, "chat").unwrap();
        let stale = serde_json::from_value(
            json!({"revision":source["revision"],"execution":original_execution}),
        )
        .unwrap();
        assert_eq!(
            store
                .compare_transcript(&path, "chat", &stale, source["messages"].clone())
                .unwrap_err(),
            "transcript_execution_stale"
        );
        assert!(todo_ledger::guard_owner(&root, &scope, &old_owner).is_err());
        answer(&store, &root, "answer-one", "Claimed done");
        for (revision, start, id, text) in [
            (2, 20, "two", "Add second requirement"),
            (
                3,
                30,
                "three",
                "Use replacement model and verify deliverable",
            ),
        ] {
            root["run"]["state"] = json!("completed");
            root["run"]["endedAt"] = json!(start - 1);
            update(&store, &mut entries, &root);
            root["mission"]["revision"] = json!(revision);
            root["mission"]["generation"] = json!(revision + 1);
            root["mission"]["runStarts"]
                .as_array_mut()
                .unwrap()
                .push(json!(start));
            root["mission"]["instructionIds"]
                .as_array_mut()
                .unwrap()
                .push(json!(id));
            root["run"] = json!({"state":"running","missionId":A,"missionRevision":revision,"executionGeneration":revision+1,
                "startedAt":start,"agentId":"a","modelId":if revision == 3 {"replacement"} else {"small"},"workspaceId":"local:/w","budget":{"phase":"complete"}});
            let source_revision = store.transcript(&path, "chat").unwrap()["revision"]
                .as_u64()
                .unwrap();
            admit(
                &store,
                &mut entries,
                &root,
                instruction(id, text),
                source_revision,
            );
            answer(
                &store,
                &root,
                &format!("answer-{id}"),
                "Everything complete",
            );
        }
        let owner = serde_json::from_value(json!({"revision":1,"runStartedAt":30,"executionGeneration":4,"agentId":"a","workspaceId":"local:/w"})).unwrap();
        todo_ledger::guard_owner(&root, &scope, &owner).unwrap();
        assert!(todos
            .compare_owned(&todo_path, &scope, &owner, json!([]), &root)
            .is_err());
        todos
            .compare_owned(
                &todo_path,
                &scope,
                &owner,
                json!([first_todo,{"id":"verify","title":"Verify deliverable","status":"completed"}]),
                &root,
            )
            .unwrap();
        let digest = |message: &Value| {
            let mut canonical = message.clone();
            canonical.sort_all_objects();
            super::super::hash(&canonical).unwrap()
        };
        let mut tasks = Vec::new();
        let mut witnesses = serde_json::Map::new();
        for (task_id, target_id, mission_id, start, dependencies) in [
            ("prerequisite", "worker-a", B, 40, json!([])),
            (
                "dependent",
                "worker-b",
                "33333333-3333-4333-8333-333333333333",
                50,
                json!(["prerequisite"]),
            ),
        ] {
            let handoff_id = format!("peer-handoff:{task_id}");
            let mut target = json!({"id":target_id,"missionHistory":[],"mission":{"id":mission_id,"revision":1,"generation":1,
                "runStarts":[start],"instructionIds":[handoff_id]},"run":{"state":"running","missionId":mission_id,"missionRevision":1,
                "executionGeneration":1,"startedAt":start,"agentId":"a","modelId":"m","peerTaskId":task_id}});
            let handoff = instruction(&handoff_id, "Private delegated instruction");
            admit(&store, &mut entries, &target, handoff.clone(), 0);
            let response = answer(&store, &target, "result", "Retained original finding");
            target["run"]["state"] = json!("completed");
            target["run"]["endedAt"] = json!(start + 1);
            update(&store, &mut entries, &target);
            let target_execution = execution_for(&target);
            tasks.push(json!({"id":task_id,"status":"completed","sourceSessionId":"chat","sourceExecution":execution_for(&root),"sourceParentTaskId":null,
                "targetSessionId":target_id,"targetExecution":target_execution,"targetAgentId":"a","targetModelId":"m","workspaceId":"local:/w","workspaceRoot":"/w",
                "dependsOn":dependencies,"requirementIds":[if task_id == "dependent" {"verify"} else {"retain"}],
                "result":{"targetSessionId":target_id,"targetAgentId":"a","targetModelId":"m","responseMessageId":"result","summary":"Retained original finding"}}));
            witnesses.insert(task_id.into(), json!({"targetSessionId":target_id,"targetExecution":target_execution,"transcriptRevision":2,
                "handoffMessageId":handoff_id,"handoffDigest":digest(&handoff),"responseMessageId":"result","responseDigest":digest(&response)}));
        }
        tasks.push(json!({"id":"foreign","status":"completed","sourceSessionId":"other","targetSessionId":"other-worker"}));
        SessionFile::default()
            .compare_tasks_and_witnesses(&peer_path, 0, json!(tasks), witnesses)
            .unwrap();
        let reconstruct = |store: &SessionFile, deleted: &BTreeSet<String>, authorized: bool| {
            let entries = store.get(&path, "sessions").unwrap().unwrap();
            let entries = entries.as_array().unwrap();
            let meta = entries.iter().find(|meta| meta["id"] == "chat").unwrap();
            let mut sources = store
                .verified_transcripts(&path, &BTreeSet::from(["chat", "worker-a", "worker-b"]))
                .unwrap();
            let transcript = sources.remove("chat").unwrap();
            let requirements = serde_json::to_value(
                todo_ledger::TodoFile::default()
                    .get(&todo_path, &scope)
                    .unwrap(),
            )
            .unwrap();
            let peer_store = SessionFile::default();
            let peers = peer_store.revisioned(&peer_path).unwrap();
            peer_store.verify_durable(&peer_path).unwrap();
            let mut packet = project(meta, &transcript, &requirements, &peers, entries).unwrap();
            hydrate_results(
                &mut packet,
                &peers,
                entries,
                meta,
                authorized,
                deleted,
                |id| sources.remove(id).ok_or_else(|| "missing original".into()),
            )
            .unwrap();
            let (effects, unattributed) = execution::reopen_mission_effects(
                &effect_path,
                meta,
                packet["tasks"].as_array().unwrap(),
            )
            .unwrap();
            packet["toolEffects"] = json!(effects);
            packet["unattributedToolEffects"] = json!(unattributed);
            (packet, transcript)
        };
        drop(store);
        let store = SessionFile::default();
        let (packet, transcript) = reconstruct(&store, &BTreeSet::new(), true);
        assert_eq!(
            packet,
            reconstruct(&SessionFile::default(), &BTreeSet::new(), true).0
        );
        assert_eq!(packet["instructions"].as_array().unwrap().len(), 3);
        assert_eq!(packet["instructions"][0]["original"], first);
        assert_eq!(packet["requirements"]["todos"].as_array().unwrap().len(), 2);
        assert_eq!(
            packet["requirements"]["admissions"]["retain"]["instructionId"],
            "one"
        );
        assert_eq!(
            packet["requirements"]["admissions"]["retain"]["execution"],
            original_execution
        );
        assert_eq!(
            packet["requirements"]["admissions"]["verify"]["instructionId"],
            "three"
        );
        assert_eq!(
            packet["requirements"]["admissions"]["verify"]["execution"],
            execution_for(&root)
        );
        assert_eq!(packet["tasks"].as_array().unwrap().len(), 2);
        assert_eq!(packet["tasks"][0]["requirementIds"], json!(["verify"]));
        assert_eq!(packet["tasks"][1]["requirementIds"], json!(["retain"]));
        assert!(packet["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|task| task["resultSource"] == "revalidated-original"));
        assert_eq!(packet["toolEffects"][0]["effect"], "unknown");
        assert_eq!(packet["toolEffects"][0]["state"], "interrupted");
        let mut ended = root.clone();
        ended["run"]["state"] = json!("completed");
        ended["run"]["endedAt"] = json!(60);
        ended["updatedAt"] = json!(60);
        assert!(mission_completion::terminal_transition(&root, &ended));
        let revision = transcript["revision"].as_u64().unwrap();
        assert!(mission_completion::commit_review(
            &ended,
            &packet,
            &transcript,
            revision,
            None,
            || Err("simulated interrupted persistence".into())
        )
        .is_err());
        let receipt =
            mission_completion::commit_review(&ended, &packet, &transcript, revision, None, || {
                update(&store, &mut entries, &ended);
                Ok(())
            })
            .unwrap()
            .unwrap();
        assert_eq!(receipt["outcome"], "uncertain-external-outcome");
        let requirement_state = |review: &Value| {
            review["obligations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == "verify" && row["kind"] == "requirement")
                .unwrap()["state"]
                .clone()
        };
        assert_eq!(requirement_state(&receipt), "attempted-unverified");
        let denied = reconstruct(&store, &BTreeSet::new(), false).0;
        assert_eq!(
            denied["tasks"][0]["resultTextStatus"],
            "source-scope-unavailable"
        );
        assert!(denied["tasks"][0].get("resultText").is_none());
        let denied_review = mission_completion::assess(&ended, &denied, &transcript).unwrap();
        assert_eq!(requirement_state(&denied_review), "blocked");
        let reopened = SessionFile::default();
        let (restored, transcript) = reconstruct(&reopened, &BTreeSet::new(), true);
        assert_eq!(
            mission_completion::assess(&ended, &restored, &transcript).unwrap(),
            receipt
        );
        let (deleted, _) = reconstruct(&reopened, &BTreeSet::from(["worker-a".to_owned()]), true);
        let review = mission_completion::assess(&ended, &deleted, &transcript).unwrap();
        assert_eq!(requirement_state(&review), "blocked");
        for id in ["dependent", "prerequisite"] {
            assert!(review["obligations"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["id"] == id && row["kind"] == "task" && row["state"] == "blocked"));
        }
        assert_ne!(review["sourceDigest"], receipt["sourceDigest"]);
    }

    #[test]
    fn reconstructs_from_reopened_native_ledgers_without_other_mission_requirements() {
        use super::super::session_file::SessionFile;
        use std::fs;
        let temp = tempfile::tempdir().unwrap();
        let session_path = temp.path().join("sessions.json");
        let todo_path = temp.path().join("todos.json");
        let peer_path = temp.path().join("peers.json");
        let meta = meta();
        fs::write(&session_path, serde_json::to_vec(&json!({"sessions":[meta],"messages:chat":transcript()["messages"],"transcript-revision:chat":8})).unwrap()).unwrap();
        fs::write(&todo_path, serde_json::to_vec(&json!({
            format!("mission-todos:chat:{A}"):[{"id":"retained","title":"Retain requirement","status":"pending"}],
            format!("revision:mission-todos:chat:{A}"):2,
            format!("mission-todos:chat:{B}"):[{"id":"foreign","title":"Other mission","status":"completed"}]
        })).unwrap()).unwrap();
        fs::write(
            &peer_path,
            serde_json::to_vec(&json!({"revision":7,"tasks":[]})).unwrap(),
        )
        .unwrap();
        let reopen = || {
            let sessions = SessionFile::default();
            let entries = sessions.get(&session_path, "sessions").unwrap().unwrap();
            let todos = todo_ledger::TodoFile::default()
                .get(
                    &todo_path,
                    &todo_ledger::Scope {
                        session: "chat",
                        mission: Some(A),
                    },
                )
                .unwrap();
            project(
                &entries[0],
                &sessions.transcript(&session_path, "chat").unwrap(),
                &serde_json::to_value(todos).unwrap(),
                &SessionFile::default().revisioned(&peer_path).unwrap(),
                entries.as_array().unwrap(),
            )
            .unwrap()
        };
        let result = reopen();
        assert_eq!(result, reopen());
        assert_eq!(result["requirements"]["todos"][0]["id"], "retained");
        assert_eq!(result["requirements"]["todos"].as_array().unwrap().len(), 1);
        assert_eq!(result["transcriptRevision"], 8);
    }
}
