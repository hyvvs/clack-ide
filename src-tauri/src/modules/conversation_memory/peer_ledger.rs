//! Atomic ownership of the existing PeerTask file, shared by every webview.
use super::{
    mission, reconcile_session_startup, session_path, validate_session_entries, MemoryState, Result,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use tauri::{Emitter, Manager};

fn path(app: &tauri::AppHandle) -> Result<PathBuf> {
    Ok(app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?
        .join("clack-ai-peer-tasks.json"))
}

pub(super) fn read(app: &tauri::AppHandle) -> Result<Value> {
    app.state::<MemoryState>().peers.revisioned(&path(app)?)
}

// Existing tasks retain their origin even after the source run finishes or is
// replaced. Only admission can acquire a source execution, and the complete
// bound collaboration chain must survive bounded ledger compaction.
fn guard_source_provenance(sessions: &[Value], old: &[Value], next: &[Value]) -> Result<()> {
    let prior: BTreeMap<_, _> = old
        .iter()
        .map(|task| Ok((task["id"].as_str().ok_or("peer_invalid_identity")?, task)))
        .collect::<Result<_>>()?;
    let retained: BTreeMap<_, _> = next
        .iter()
        .map(|task| Ok((task["id"].as_str().ok_or("peer_invalid_identity")?, task)))
        .collect::<Result<_>>()?;
    let protected_roots: BTreeSet<_> = old
        .iter()
        .chain(next)
        .filter(|task| task.get("sourceExecution").is_some())
        .map(|task| task["rootTaskId"].as_str().ok_or("peer_invalid_root"))
        .collect::<std::result::Result<_, _>>()?;
    for (id, task) in &prior {
        if task["rootTaskId"]
            .as_str()
            .is_some_and(|root| protected_roots.contains(root))
        {
            let successor = retained.get(id).ok_or("peer_bound_history_removed")?;
            if task.get("sourceExecution").is_some()
                && [
                    "sourceSessionId",
                    "targetSessionId",
                    "sourceAgentId",
                    "sourceModelId",
                    "workspaceId",
                    "workspaceRoot",
                    "rootTaskId",
                    "parentTaskId",
                    "retryOfTaskId",
                    "dependsOn",
                    "kind",
                    "executionMode",
                    "prompt",
                    "artifactRefs",
                ]
                .iter()
                .any(|key| task[*key] != successor[*key])
            {
                return Err("peer_bound_lineage_changed".into());
            }
            if task["rootTaskId"] != successor["rootTaskId"]
                || task["parentTaskId"] != successor["parentTaskId"]
            {
                return Err("peer_bound_lineage_changed".into());
            }
        }
    }
    for (id, task) in retained {
        let binding = task.get("sourceExecution");
        let execution = binding
            .map(|value| {
                serde_json::from_value::<mission::TranscriptExecution>(value.clone())
                    .map_err(|_| "peer_source_execution_invalid")
            })
            .transpose()?;
        if let Some(previous) = prior.get(id) {
            if previous.get("sourceExecution") != binding {
                return Err("peer_source_execution_changed".into());
            }
            continue;
        }
        let source_id = task["sourceSessionId"]
            .as_str()
            .ok_or("peer_source_missing")?;
        let source = sessions
            .iter()
            .find(|entry| entry["id"].as_str() == Some(source_id))
            .ok_or("peer_source_missing")?;
        let running = source["run"]["state"] == "running";
        let canonical = mission::execution_identity(source)?.is_some();
        if running && canonical {
            mission::guard_transcript_execution(source, execution.as_ref())?;
            let run = &source["run"];
            let profile = &source["profile"];
            if task["sourceAgentId"].as_str()
                != run["agentId"]
                    .as_str()
                    .or_else(|| profile["agentId"].as_str())
                || task["sourceModelId"].as_str()
                    != run["modelId"]
                        .as_str()
                        .or_else(|| profile["modelId"].as_str())
                || task["workspaceId"] != profile["workspaceId"]
                || task["workspaceRoot"] != profile["workspaceRoot"]
            {
                return Err("peer_source_scope_changed".into());
            }
        } else if execution.is_some() {
            return Err("peer_source_execution_stale".into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn source() -> Value {
        json!({"id":"source","mission":{"id":"11111111-1111-4111-8111-111111111111",
            "revision":1,"generation":1,"runStarts":[10]},"missionHistory":[],
            "run":{"state":"running","missionId":"11111111-1111-4111-8111-111111111111",
            "missionRevision":1,"executionGeneration":1,"startedAt":10,"agentId":"a","modelId":"m"},
            "profile":{"agentId":"a","modelId":"m","workspaceId":"local:/w","workspaceRoot":"/w"}})
    }

    fn bound() -> Value {
        json!({"id":"child","rootTaskId":"root","parentTaskId":"root","sourceSessionId":"source",
            "targetSessionId":"target","sourceAgentId":"a","sourceModelId":"m",
            "workspaceId":"local:/w","workspaceRoot":"/w","status":"queued",
            "sourceExecution":{"missionId":"11111111-1111-4111-8111-111111111111",
            "missionRevision":1,"executionGeneration":1,"startedAt":10}})
    }

    #[test]
    fn new_delegation_requires_exact_current_source_execution() {
        let sessions = [source()];
        let mut task = bound();
        assert!(guard_source_provenance(&sessions, &[], std::slice::from_ref(&task)).is_ok());
        task["sourceExecution"]["executionGeneration"] = json!(2);
        assert!(guard_source_provenance(&sessions, &[], std::slice::from_ref(&task)).is_err());
        task.as_object_mut().unwrap().remove("sourceExecution");
        assert!(guard_source_provenance(&sessions, &[], std::slice::from_ref(&task)).is_err());
        let mut settled = source();
        settled["run"]["state"] = json!("completed");
        assert!(guard_source_provenance(&[settled.clone()], &[], &[task]).is_ok());
        assert!(guard_source_provenance(&[settled], &[], &[bound()]).is_err());
    }

    #[test]
    fn bound_task_and_ancestry_survive_source_replacement_and_compaction() {
        let root = json!({"id":"root","rootTaskId":"root","parentTaskId":null});
        let task = bound();
        let old = [root.clone(), task.clone()];
        let mut completed = task.clone();
        completed["status"] = json!("completed");
        assert!(guard_source_provenance(&[], &old, &[root.clone(), completed.clone()]).is_ok());
        assert!(guard_source_provenance(&[], &old, std::slice::from_ref(&completed)).is_err());
        assert!(guard_source_provenance(&[], &old, std::slice::from_ref(&root)).is_err());
        completed["sourceExecution"]["executionGeneration"] = json!(2);
        assert!(guard_source_provenance(&[], &old, &[root.clone(), completed]).is_err());
        let mut rewritten = task.clone();
        rewritten["prompt"] = json!("unrelated work");
        assert!(guard_source_provenance(&[], &old, &[root.clone(), rewritten]).is_err());
        let mut legacy = task;
        legacy.as_object_mut().unwrap().remove("sourceExecution");
        assert!(guard_source_provenance(&[], &[root.clone(), legacy], &old).is_err());
        assert!(guard_source_provenance(&[], &old, &[root]).is_err());
    }
}

#[tauri::command]
pub async fn peer_ledger_read(app: tauri::AppHandle) -> Result<Value> {
    tauri::async_runtime::spawn_blocking(move || read(&app))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn peer_ledger_commit(app: tauri::AppHandle, expected: u64, tasks: Value) -> Result<u64> {
    tauri::async_runtime::spawn_blocking(move || {
        let list = tasks.as_array().ok_or("peer_invalid_ledger")?;
        if list.len() > 256
            || serde_json::to_vec(&tasks).map_err(|e| e.to_string())?.len() > 32 * 1024 * 1024
        {
            return Err("peer_ledger_too_large".into());
        }
        let mut ids = std::collections::BTreeSet::new();
        for task in list {
            let id = task["id"].as_str().ok_or("peer_invalid_identity")?;
            if id.is_empty() || !ids.insert(id) {
                return Err("peer_duplicate_identity".into());
            }
        }
        let state = app.state::<MemoryState>();
        // Keep the source mission stable through durable peer admission.
        let _metadata = state.metadata.lock().map_err(|e| e.to_string())?;
        reconcile_session_startup(&app, &state)?;
        let sessions = state
            .sessions
            .get(&session_path(&app)?, "sessions")?
            .unwrap_or(serde_json::json!([]));
        let entries = sessions.as_array().ok_or("memory_invalid_sessions")?;
        validate_session_entries(entries)?;
        let peer_path = path(&app)?;
        let previous = state.peers.revisioned(&peer_path)?;
        if previous["revision"].as_u64() != Some(expected) {
            return Err("peer_ledger_stale: reload before dispatching work".into());
        }
        guard_source_provenance(
            entries,
            previous["tasks"].as_array().ok_or("peer_invalid_ledger")?,
            list,
        )?;
        let revision = state.peers.compare_tasks(&peer_path, expected, tasks)?;
        let _ = app.emit("clack:peer-ledger-changed", revision);
        Ok(revision)
    })
    .await
    .map_err(|e| e.to_string())?
}
