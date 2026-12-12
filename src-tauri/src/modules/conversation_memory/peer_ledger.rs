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
        .filter(|task| {
            task.get("sourceExecution").is_some() || task.get("targetExecution").is_some()
        })
        .map(|task| task["rootTaskId"].as_str().ok_or("peer_invalid_root"))
        .collect::<std::result::Result<_, _>>()?;
    for (id, task) in &prior {
        if task["rootTaskId"]
            .as_str()
            .is_some_and(|root| protected_roots.contains(root))
        {
            let successor = retained.get(id).ok_or("peer_bound_history_removed")?;
            if (task.get("sourceExecution").is_some() || successor.get("targetExecution").is_some())
                && [
                    "sourceSessionId",
                    "targetSessionId",
                    "sourceAgentId",
                    "sourceModelId",
                    "targetAgentId",
                    "targetModelId",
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

// Admission and completion hold both metadata and the target transcript owner.
// Historical completed records remain readable without invented provenance.
fn guard_target_provenance(
    sessions: &[Value],
    old: &[Value],
    next: &[Value],
    mut read_messages: impl FnMut(&str) -> Result<Value>,
) -> Result<()> {
    let prior: BTreeMap<_, _> = old.iter().map(|task| (task["id"].as_str(), task)).collect();
    for task in next {
        let previous = prior.get(&task["id"].as_str()).copied();
        let binding = task.get("targetExecution");
        let previous_binding = previous.and_then(|task| task.get("targetExecution"));
        if previous_binding.is_some() && previous_binding != binding {
            return Err("peer_target_execution_changed".into());
        }
        if binding.is_some() && previous.is_some_and(|old| old["startedAt"] != task["startedAt"]) {
            return Err("peer_target_claim_changed".into());
        }
        if previous_binding.is_some()
            && previous.is_some_and(|old| {
                if old["status"] == "running" {
                    !matches!(
                        task["status"].as_str(),
                        Some("running" | "completed" | "failed" | "cancelled")
                    )
                } else {
                    old["status"] != task["status"]
                }
            })
        {
            return Err("peer_target_execution_reactivated".into());
        }
        let admitted = binding.is_some() && previous_binding.is_none();
        let completed = task["status"] == "completed";
        if binding.is_some() && !completed && !task["result"].is_null() {
            return Err("peer_target_result_unfinished".into());
        }
        if previous.is_some_and(|task| task["status"] == "completed") {
            if admitted
                || (previous_binding.is_some()
                    && (!completed
                        || previous.and_then(|task| task.get("result")) != task.get("result")))
            {
                return Err("peer_target_result_changed".into());
            }
            continue;
        }
        if !admitted && !completed {
            continue;
        }
        if !previous.is_some_and(|task| task["status"] == "running")
            || (admitted && task["status"] != "running")
        {
            return Err("peer_target_admission_required".into());
        }
        let execution: mission::TranscriptExecution =
            serde_json::from_value(binding.ok_or("peer_target_execution_required")?.clone())
                .map_err(|_| "peer_target_execution_invalid")?;
        let target_id = task["targetSessionId"]
            .as_str()
            .ok_or("peer_target_missing")?;
        let target = sessions
            .iter()
            .find(|entry| entry["id"].as_str() == Some(target_id))
            .ok_or("peer_target_missing")?;
        mission::guard_transcript_execution(target, Some(&execution))?;
        let run = &target["run"];
        let task_id = task["id"].as_str().ok_or("peer_invalid_identity")?;
        let handoff_id = format!("peer-handoff:{task_id}");
        if run["peerTaskId"].as_str() != Some(task_id)
            || run["agentId"] != task["targetAgentId"]
            || run["modelId"] != task["targetModelId"]
            || run["workspaceId"] != task["workspaceId"]
            || run["workspaceRoot"] != task["workspaceRoot"]
            || run["mutationMode"] != task["executionMode"]
            || target["mission"]["instructionIds"]
                .as_array()
                .and_then(|ids| ids.last())
                .and_then(Value::as_str)
                != Some(handoff_id.as_str())
        {
            return Err("peer_target_scope_changed".into());
        }
        if admitted {
            if run["state"] != "running" {
                return Err("peer_target_execution_stale".into());
            }
            continue;
        }
        if (run["state"] != "running" && run["state"] != "completed")
            || run["budget"]["phase"] != "complete"
        {
            return Err("peer_target_execution_unfinished".into());
        }
        let result = &task["result"];
        if result["targetSessionId"] != task["targetSessionId"]
            || result["targetAgentId"] != run["agentId"]
            || result["targetModelId"] != run["modelId"]
        {
            return Err("peer_target_result_scope_changed".into());
        }
        let originals = read_messages(target_id)?;
        let messages = originals
            .as_array()
            .ok_or("peer_target_transcript_missing")?;
        let start = messages
            .iter()
            .position(|message| {
                message["id"].as_str() == Some(handoff_id.as_str()) && message["role"] == "user"
            })
            .ok_or("peer_target_instruction_missing")?;
        let response = messages[start + 1..].iter().rev().find_map(|message| {
            if message["role"] != "assistant" {
                return None;
            }
            let text = message["parts"]
                .as_array()?
                .iter()
                .filter(|part| part["type"] == "text")
                .filter_map(|part| part["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n");
            let text = text
                .trim_matches(|c: char| (c.is_whitespace() && c != '\u{0085}') || c == '\u{feff}');
            if text.is_empty() {
                return None;
            }
            let mut units: Vec<_> = text.encode_utf16().take(40_000).collect();
            if units
                .last()
                .is_some_and(|unit| (0xd800..=0xdbff).contains(unit))
            {
                units.pop();
            }
            Some((message["id"].as_str()?, String::from_utf16_lossy(&units)))
        });
        let matches = match response {
            Some((id, summary)) => {
                result["responseMessageId"].as_str() == Some(id)
                    && result["summary"].as_str() == Some(summary.as_str())
                    && messages
                        .iter()
                        .filter(|message| message["id"].as_str() == Some(id))
                        .count()
                        == 1
            }
            None => {
                result.get("responseMessageId").is_some_and(Value::is_null)
                    && result["summary"] == "The peer run completed without a text response."
            }
        };
        if !matches {
            return Err("peer_target_result_source_mismatch".into());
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

    fn target() -> Value {
        json!({"id":"target","mission":{"id":"22222222-2222-4222-8222-222222222222",
            "revision":1,"generation":1,"runStarts":[20],"instructionIds":["peer-handoff:child"]},"missionHistory":[],
            "run":{"state":"running","missionId":"22222222-2222-4222-8222-222222222222",
            "missionRevision":1,"executionGeneration":1,"startedAt":20,"peerTaskId":"child",
            "agentId":"b","modelId":"n","workspaceId":"local:/w","workspaceRoot":"/w","budget":{"phase":"complete"}},
            "profile":{"agentId":"b","modelId":"n","workspaceId":"local:/w","workspaceRoot":"/w"}})
    }

    fn target_task() -> Value {
        let mut task = bound();
        task["status"] = json!("running");
        task["targetAgentId"] = json!("b");
        task["targetModelId"] = json!("n");
        task
    }

    fn target_bound() -> Value {
        let mut task = target_task();
        task["targetExecution"] = json!({"missionId":"22222222-2222-4222-8222-222222222222",
            "missionRevision":1,"executionGeneration":1,"startedAt":20});
        task
    }

    fn target_result() -> Value {
        let mut task = target_bound();
        task["status"] = json!("completed");
        task["result"] = json!({"targetSessionId":"target","targetAgentId":"b","targetModelId":"n",
            "responseMessageId":"answer","summary":"Actual result","artifacts":[],"completedAt":21});
        task
    }

    fn originals(_: &str) -> Result<Value> {
        Ok(json!([
            {"id":"old","role":"assistant","parts":[{"type":"text","text":"Earlier private answer"}]},
            {"id":"peer-handoff:child","role":"user","parts":[{"type":"text","text":"Do the work"}]},
            {"id":"answer","role":"assistant","parts":[{"type":"text","text":"Actual result"}]}
        ]))
    }

    #[test]
    fn target_binding_requires_exact_running_handoff_and_prior_claim() {
        let task = target_task();
        let admitted = target_bound();
        let sessions = [target()];
        assert!(guard_target_provenance(
            &sessions,
            std::slice::from_ref(&task),
            std::slice::from_ref(&admitted),
            originals
        )
        .is_ok());
        assert!(guard_target_provenance(
            &sessions,
            &[],
            std::slice::from_ref(&admitted),
            originals
        )
        .is_err());
        let mut unrelated = target();
        unrelated["run"]["peerTaskId"] = json!("other");
        assert!(guard_target_provenance(
            &[unrelated],
            std::slice::from_ref(&task),
            std::slice::from_ref(&admitted),
            originals
        )
        .is_err());
        let mut wrong_instruction = target();
        wrong_instruction["mission"]["instructionIds"] = json!(["different"]);
        assert!(guard_target_provenance(
            &[wrong_instruction],
            std::slice::from_ref(&task),
            std::slice::from_ref(&admitted),
            originals
        )
        .is_err());
        let mut stale = admitted.clone();
        stale["targetExecution"]["executionGeneration"] = json!(2);
        assert!(guard_target_provenance(&sessions, &[task], &[stale], originals).is_err());
        assert!(guard_target_provenance(
            &sessions,
            std::slice::from_ref(&admitted),
            &[target_task()],
            originals
        )
        .is_err());
    }

    #[test]
    fn result_requires_durable_original_and_current_target_generation() {
        let admitted = target_bound();
        let result = target_result();
        let sessions = [target()];
        let old = std::slice::from_ref(&admitted);
        let next = std::slice::from_ref(&result);
        assert!(guard_target_provenance(&sessions, old, next, originals).is_ok());
        assert!(guard_target_provenance(&sessions, &[target_task()], next, originals).is_err());
        let mut forged = result.clone();
        forged["result"]["responseMessageId"] = json!("old");
        assert!(guard_target_provenance(&sessions, old, &[forged], originals).is_err());
        let mut forged = result.clone();
        forged["result"]["summary"] = json!("Invented success");
        assert!(guard_target_provenance(&sessions, old, &[forged], originals).is_err());
        let mut replacement = target();
        replacement["mission"]["generation"] = json!(2);
        replacement["mission"]["recoveryStarts"] = json!([20]);
        replacement["run"]["executionGeneration"] = json!(2);
        replacement["run"]["recoveryAttempts"] = json!(1);
        assert!(guard_target_provenance(&[replacement], old, next, originals).is_err());
        let mut unfinished = target();
        unfinished["run"]["budget"]["phase"] = json!("hard-limit");
        assert!(guard_target_provenance(&[unfinished], old, next, originals).is_err());
        assert!(
            guard_target_provenance(&[], next, next, |_| Err("no source needed".into())).is_ok()
        );
        let mut rewritten = result.clone();
        rewritten["result"]["summary"] = json!("Rewritten evidence");
        assert!(guard_target_provenance(&[], next, &[rewritten], originals).is_err());
        assert!(
            guard_target_provenance(&sessions, old, next, |_| Err("source missing".into()))
                .is_err()
        );
        assert!(guard_target_provenance(&sessions, old, next, |id| {
            let mut messages = originals(id)?;
            let duplicate = messages[2].clone();
            messages.as_array_mut().unwrap().push(duplicate);
            Ok(messages)
        })
        .is_err());
        let mut no_text = result.clone();
        no_text["result"]["responseMessageId"] = Value::Null;
        no_text["result"]["summary"] = json!("The peer run completed without a text response.");
        assert!(
            guard_target_provenance(&sessions, old, std::slice::from_ref(&no_text), originals)
                .is_err()
        );
        assert!(guard_target_provenance(&sessions, old, &[no_text], |id| {
            let mut messages = originals(id)?;
            messages.as_array_mut().unwrap().pop();
            Ok(messages)
        })
        .is_ok());
        let mut cancelled = admitted.clone();
        cancelled["status"] = json!("cancelled");
        assert!(guard_target_provenance(
            &sessions,
            old,
            std::slice::from_ref(&cancelled),
            originals
        )
        .is_ok());
        assert!(guard_target_provenance(&sessions, &[cancelled], old, originals).is_err());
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
        // Keep mission metadata stable through durable peer admission and completion.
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
        let prior = previous["tasks"].as_array().ok_or("peer_invalid_ledger")?;
        // Transcript replacements take a per-session owner lock, not the
        // metadata lock. Hold both through evidence read and peer ledger CAS.
        let targets: BTreeSet<_> = list
            .iter()
            .filter(|task| {
                let before = prior.iter().find(|old| old["id"] == task["id"]);
                (task.get("targetExecution").is_some()
                    && before.and_then(|old| old.get("targetExecution")).is_none())
                    || (task["status"] == "completed"
                        && !before.is_some_and(|old| old["status"] == "completed"))
            })
            .map(|task| {
                task["targetSessionId"]
                    .as_str()
                    .ok_or("peer_target_missing")
            })
            .collect::<std::result::Result<_, _>>()?;
        let locks = targets
            .iter()
            .map(|id| state.owner(id))
            .collect::<Result<Vec<_>>>()?;
        let _guards = locks
            .iter()
            .map(|lock| lock.lock().map_err(|e| e.to_string()))
            .collect::<Result<Vec<_>>>()?;
        guard_source_provenance(entries, prior, list)?;
        guard_target_provenance(entries, prior, list, |id| {
            state
                .sessions
                .get(&session_path(&app)?, &format!("messages:{id}"))?
                .ok_or_else(|| "peer_target_transcript_missing".into())
        })?;
        let revision = state.peers.compare_tasks(&peer_path, expected, tasks)?;
        let _ = app.emit("clack:peer-ledger-changed", revision);
        Ok(revision)
    })
    .await
    .map_err(|e| e.to_string())?
}
