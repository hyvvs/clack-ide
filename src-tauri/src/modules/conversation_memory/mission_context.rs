//! Deterministic read projection of the existing native mission sources.
//! No new persisted state and no inference-authored claims.
use super::{
    mission, peer_ledger, reconcile_session_startup, session_path, todo_ledger,
    validate_session_entries, MemoryState, Result,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use tauri::Manager;

pub(super) fn read(app: &tauri::AppHandle, id: &str) -> Result<Value> {
    let state = app.state::<MemoryState>();
    let _metadata = state.metadata.lock().map_err(|e| e.to_string())?;
    reconcile_session_startup(app, &state)?;
    let lock = state.owner(id)?;
    let _owner = lock.lock().map_err(|e| e.to_string())?;
    // The T2 reader can persist interruption recovery. Hold its existing
    // gate for the same source cut, including selection of delegated tasks.
    // Internal owner names currently share the session lock namespace.
    let tools_lock = state.owner("custom-tools")?;
    let _tools = if std::sync::Arc::ptr_eq(&lock, &tools_lock) {
        None
    } else {
        Some(tools_lock.lock().map_err(|e| e.to_string())?)
    };
    let path = session_path(app)?;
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
    let (mission_id, _) =
        mission::execution_identity(meta)?.ok_or("mission_context_identity_missing")?;
    if meta["run"]["state"] != "running" {
        return Err("mission_context_run_inactive".into());
    }
    let transcript = state.sessions.transcript(&path, id)?;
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
    let mut projection = project(
        meta,
        &transcript,
        &todos,
        &peer_ledger::read(app)?,
        sessions,
    )?;
    let tasks = projection["tasks"]
        .as_array()
        .ok_or("mission_context_peer_ledger_invalid")?;
    let (effects, unattributed) =
        super::custom_tools::execution::mission_effects_locked(app, meta, tasks)?;
    projection["toolEffects"] = json!(effects);
    projection["unattributedToolEffects"] = json!(unattributed);
    Ok(projection)
}

fn project(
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
            projection
        })
        .collect();
    let run = &meta["run"];
    Ok(
        json!({"sessionId": id, "mission": meta["mission"], "execution": {
        "missionId": run["missionId"], "missionRevision": run["missionRevision"],
        "executionGeneration": run["executionGeneration"], "startedAt": run["startedAt"]},
        "transcriptRevision": transcript["revision"], "instructions": instructions,
        "requirements": todos, "peerRevision": peers["revision"], "tasks": task_refs,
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
    fn source_projection_reconstructs_both_admissions_and_exact_nested_edges() {
        let meta = meta();
        let source =
            json!({"missionId":A,"missionRevision":1,"executionGeneration":2,"startedAt":10});
        let target =
            json!({"missionId":B,"missionRevision":1,"executionGeneration":1,"startedAt":30});
        let peers = json!({"revision":7,"tasks":[
            {"id":"a","sourceSessionId":"chat","sourceExecution":source,"sourceParentTaskId":null,"targetSessionId":"worker","targetExecution":target,"status":"completed"},
            {"id":"b","sourceSessionId":"worker","sourceExecution":target,"sourceParentTaskId":"a","targetSessionId":"deleted","status":"completed","parentTaskId":"unrelated"},
            {"id":"c","sourceSessionId":"chat","sourceExecution":{"missionId":B},"status":"completed"},
            {"id":"d","sourceSessionId":"worker","parentTaskId":"a","status":"completed"},
            {"id":"legacy","sourceSessionId":"chat","status":"completed"}],
            "resultWitnesses":{"a":{"responseMessageId":"answer"},"b":{"responseMessageId":"deleted-answer"}}});
        let todos = json!({"revision":2,"todos":[{"id":"must-do","title":"Verify the deliverable","status":"pending"}]});
        let sessions = [meta.clone(), json!({"id":"worker"})];
        let projected = project(&meta, &transcript(), &todos, &peers, &sessions).unwrap();
        assert_eq!(projected["requirements"], todos);
        assert_eq!(projected["instructions"][0]["original"]["id"], "one");
        assert_eq!(projected["instructions"][1]["original"]["id"], "two");
        assert_eq!(projected["tasks"].as_array().unwrap().len(), 2);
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
