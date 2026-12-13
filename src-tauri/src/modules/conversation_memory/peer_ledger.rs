//! Atomic ownership of the existing PeerTask file, shared by every webview.
use super::{
    mission, reconcile_session_startup, session_path, validate_session_entries, MemoryState, Result,
};
use serde_json::{Map, Value};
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

fn mission_snapshot(
    store: &super::session_file::SessionFile,
    path: &std::path::Path,
) -> Result<Value> {
    let snapshot = store.revisioned(path)?;
    store.verify_durable(path)?;
    Ok(snapshot)
}

pub(super) fn read_for_mission(app: &tauri::AppHandle) -> Result<Value> {
    mission_snapshot(&app.state::<MemoryState>().peers, &path(app)?)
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
        requirement_ids(task)?;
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
            if previous.get("sourceParentTaskId") != task.get("sourceParentTaskId") {
                return Err("peer_source_parent_changed".into());
            }
            if previous.get("requirementIds") != task.get("requirementIds") {
                return Err("peer_requirement_links_changed".into());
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
            // Workflow parents (retry/review) are not execution provenance.
            // Bind the requesting task from the admitted source execution.
            match run.get("peerTaskId") {
                None | Some(Value::Null) => {
                    if task.get("sourceParentTaskId") != Some(&Value::Null) {
                        return Err("peer_source_parent_required".into());
                    }
                }
                Some(Value::String(parent_id)) => {
                    let parent = prior
                        .get(parent_id.as_str())
                        .ok_or("peer_source_parent_missing")?;
                    let successor = next
                        .iter()
                        .find(|item| item["id"] == *parent_id)
                        .ok_or("peer_source_parent_missing")?;
                    if task["sourceParentTaskId"].as_str() != Some(parent_id.as_str())
                        || parent["status"] != "running"
                        || successor["status"] != "running"
                        || parent["targetSessionId"] != task["sourceSessionId"]
                        || parent.get("targetExecution") != binding
                        || successor.get("targetExecution") != binding
                    {
                        return Err("peer_source_parent_stale".into());
                    }
                }
                _ => return Err("peer_source_parent_invalid".into()),
            }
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
        } else if execution.is_some() || task.get("sourceParentTaskId").is_some() {
            return Err("peer_source_execution_stale".into());
        }
    }
    Ok(())
}

/// IDs are scoped by the task's exact source session and mission execution.
/// Absence is undeclared historical attribution, not proof of no obligation.
pub(super) fn requirement_ids(task: &Value) -> Result<Vec<&str>> {
    let Some(value) = task.get("requirementIds") else {
        return Ok(vec![]);
    };
    let items = value.as_array().ok_or("peer_requirement_links_invalid")?;
    if items.is_empty() || items.len() > 16 || task["sourceExecution"].is_null() {
        return Err("peer_requirement_links_invalid".into());
    }
    let mut seen = BTreeSet::new();
    items
        .iter()
        .map(|value| {
            value
                .as_str()
                .filter(|id| {
                    !id.trim().is_empty() && id.encode_utf16().count() <= 128 && seen.insert(*id)
                })
                .ok_or_else(|| "peer_requirement_links_invalid".into())
        })
        .collect()
}

/// A link must identify a requirement already admitted in this exact mission.
/// A later revision cannot retroactively establish a task's original intent.
/// Supersession preserves historical links, but new unrelated work cannot
/// declare a retired requirement as its current obligation.
pub(super) fn guard_requirement_links(
    source: &Value,
    task: &Value,
    requirements: &Value,
    allow_superseded: bool,
) -> Result<()> {
    let ids = requirement_ids(task)?;
    if ids.is_empty() {
        return Ok(());
    }
    let execution = &task["sourceExecution"];
    if task["sourceSessionId"] != source["id"]
        || !mission::accepts_execution(source, execution)?
        || mission::retained_execution_instruction(source, execution)?.is_none()
    {
        return Err("peer_requirement_scope_invalid".into());
    }
    super::todo_ledger::guard_admission_lineage(source, requirements)?;
    let todos = requirements["todos"]
        .as_array()
        .ok_or("peer_requirement_links_invalid")?;
    let generation = execution["executionGeneration"]
        .as_u64()
        .ok_or("peer_requirement_scope_invalid")?;
    for id in ids {
        let todo = todos
            .iter()
            .find(|todo| todo["id"] == id)
            .ok_or("peer_requirement_missing")?;
        if !allow_superseded && todo["superseded"] == true {
            return Err("peer_requirement_superseded".into());
        }
        let admission = &requirements["admissions"][id];
        if admission["instructionId"].as_str().is_none()
            || admission["execution"]["executionGeneration"]
                .as_u64()
                .is_none_or(|first| first > generation)
        {
            return Err("peer_requirement_admission_unavailable".into());
        }
    }
    Ok(())
}

fn guard_requirement_admissions(
    sessions: &[Value],
    prior: &[Value],
    next: &[Value],
    mut requirements: impl FnMut(&Value) -> Result<Value>,
) -> Result<()> {
    for task in next {
        if prior.iter().any(|old| old["id"] == task["id"]) {
            continue;
        }
        let ids = requirement_ids(task)?;
        let predecessor = task["retryOfTaskId"]
            .as_str()
            .and_then(|id| prior.iter().find(|old| old["id"] == id));
        let same_mission_retry = predecessor.is_some_and(|old| {
            old["sourceSessionId"] == task["sourceSessionId"]
                && task["sourceExecution"]["missionId"].is_string()
                && old["sourceExecution"]["missionId"] == task["sourceExecution"]["missionId"]
        });
        if task.get("retryOfTaskId").is_some() {
            let expected = predecessor
                .filter(|_| same_mission_retry)
                .and_then(|old| old.get("requirementIds"));
            if task.get("requirementIds") != expected {
                return Err("peer_retry_requirement_links_changed".into());
            }
        }
        if ids.is_empty() {
            continue;
        }
        let source = sessions
            .iter()
            .find(|entry| entry["id"] == task["sourceSessionId"])
            .ok_or("peer_requirement_scope_invalid")?;
        guard_requirement_links(source, task, &requirements(source)?, same_mission_retry)?;
    }
    Ok(())
}

// Admission and completion hold both metadata and the target transcript owner.
// Historical completed records remain readable without invented provenance.
fn message_digest(message: &Value) -> Result<String> {
    let mut canonical = message.clone();
    canonical.sort_all_objects();
    super::hash(&canonical)
}

fn assistant_summary(message: &Value) -> Option<String> {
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
    let text =
        text.trim_matches(|c: char| (c.is_whitespace() && c != '\u{0085}') || c == '\u{feff}');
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
    Some(String::from_utf16_lossy(&units))
}

// Only the small set of relevant evidence references is copied from the peer
// ledger on each transcript write, never its entire artifact payload.
pub(super) struct ResultSource {
    handoff_id: String,
    response_id: Option<String>,
    summary: String,
    witness: Option<Value>,
}

fn collect_result_sources(
    tasks: &[Value],
    witnesses: Option<&Map<String, Value>>,
    target_id: &str,
) -> Result<Vec<ResultSource>> {
    let mut sources = Vec::new();
    for task in tasks.iter().filter(|task| {
        task["targetSessionId"].as_str() == Some(target_id)
            && task["status"] == "completed"
            && task.get("targetExecution").is_some()
    }) {
        let task_id = task["id"].as_str().ok_or("peer_invalid_identity")?;
        let handoff_id = format!("peer-handoff:{task_id}");
        let result = &task["result"];
        let response_id = match result.get("responseMessageId") {
            Some(Value::Null) => None,
            Some(Value::String(id)) if !id.is_empty() => Some(id.clone()),
            _ => return Err("peer_result_source_invalid".into()),
        };
        let summary = result["summary"]
            .as_str()
            .ok_or("peer_result_source_invalid")?
            .to_owned();
        if response_id.is_none() && summary != "The peer run completed without a text response." {
            return Err("peer_result_source_invalid".into());
        }
        let witness = witnesses.and_then(|witnesses| witnesses.get(task_id));
        if let Some(witness) = witness {
            if witness["targetSessionId"] != task["targetSessionId"]
                || witness["targetExecution"] != task["targetExecution"]
                || witness["handoffMessageId"].as_str() != Some(handoff_id.as_str())
                || witness["responseMessageId"] != result["responseMessageId"]
                || !witness["transcriptRevision"]
                    .as_u64()
                    .is_some_and(|revision| revision > 0 && revision <= 9_007_199_254_740_991)
                || !witness["handoffDigest"]
                    .as_str()
                    .is_some_and(super::valid_hash)
                || match &response_id {
                    Some(_) => !witness["responseDigest"]
                        .as_str()
                        .is_some_and(super::valid_hash),
                    None => !witness.get("responseDigest").is_some_and(Value::is_null),
                }
            {
                return Err("peer_result_witness_invalid".into());
            }
        }
        sources.push(ResultSource {
            handoff_id,
            response_id,
            summary,
            witness: witness.cloned(),
        });
    }
    if let Some(witnesses) = witnesses {
        // A receipt cannot silently outlive its protected task record.
        for (task_id, witness) in witnesses {
            if witness["targetSessionId"].as_str() == Some(target_id)
                && !tasks.iter().any(|task| {
                    task["id"].as_str() == Some(task_id.as_str())
                        && task["targetSessionId"].as_str() == Some(target_id)
                        && task["status"] == "completed"
                        && task.get("targetExecution").is_some()
                })
            {
                return Err("peer_result_witness_orphaned".into());
            }
        }
    }
    Ok(sources)
}

pub(super) fn result_sources(app: &tauri::AppHandle, target_id: &str) -> Result<Vec<ResultSource>> {
    app.state::<MemoryState>()
        .peers
        .inspect_peer_tasks(&path(app)?, |_, tasks, witnesses| {
            collect_result_sources(tasks, witnesses, target_id)
        })
}

pub(super) fn guard_result_sources(
    meta: &Value,
    old: &Value,
    next: &Value,
    sources: &[ResultSource],
    current_revision: u64,
) -> Result<()> {
    if sources.is_empty() {
        return Ok(());
    }
    let instructions = mission::bound_instruction_ids(meta)?;
    let mut protected: BTreeSet<&str> = instructions.iter().map(String::as_str).collect();
    for source in sources {
        if !protected.contains(source.handoff_id.as_str()) {
            return Err("peer_result_instruction_missing".into());
        }
        if let Some(id) = &source.response_id {
            if !protected.insert(id) {
                return Err("peer_result_source_duplicate".into());
            }
        }
    }
    fn select<'a>(messages: &'a Value, protected: &BTreeSet<&str>) -> Result<Vec<&'a Value>> {
        let selected: Vec<_> = messages
            .as_array()
            .ok_or("peer_result_transcript_invalid")?
            .iter()
            .filter(|message| {
                message["id"]
                    .as_str()
                    .is_some_and(|id| protected.contains(id))
            })
            .collect();
        let unique: BTreeSet<_> = selected
            .iter()
            .filter_map(|message| message["id"].as_str())
            .collect();
        if selected.len() != protected.len() || unique != *protected {
            return Err("peer_result_source_missing_or_duplicate".into());
        }
        Ok(selected)
    }
    let previous = select(old, &protected)?;
    if previous != select(next, &protected)? {
        return Err("peer_result_source_changed".into());
    }
    for source in sources {
        let start = previous
            .iter()
            .position(|message| {
                message["id"].as_str() == Some(source.handoff_id.as_str())
                    && message["role"] == "user"
            })
            .ok_or("peer_result_instruction_missing")?;
        if let Some(witness) = &source.witness {
            if mission::retained_execution_instruction(meta, &witness["targetExecution"])?
                .as_deref()
                != Some(source.handoff_id.as_str())
                || witness["transcriptRevision"]
                    .as_u64()
                    .is_none_or(|revision| revision > current_revision)
                || witness["handoffDigest"].as_str()
                    != Some(message_digest(previous[start])?.as_str())
            {
                return Err("peer_result_instruction_integrity_failed".into());
            }
        }
        if let Some(id) = &source.response_id {
            // Evidence must remain inside the original admission, not merely
            // somewhere in a later mission's retained transcript.
            let response = previous[start + 1..]
                .iter()
                .take_while(|message| message["role"] != "user")
                .find(|message| message["id"].as_str() == Some(id.as_str()))
                .ok_or("peer_result_source_reordered")?;
            if assistant_summary(response).as_deref() != Some(source.summary.as_str()) {
                return Err("peer_result_source_integrity_failed".into());
            }
            if let Some(witness) = &source.witness {
                if witness["responseDigest"].as_str() != Some(message_digest(response)?.as_str()) {
                    return Err("peer_result_source_integrity_failed".into());
                }
            }
        }
    }
    Ok(())
}

// Rehydrate only the response previously acknowledged in this exact peer
// result. Never return the target transcript, other assistant turns, tool
// output, reasoning or handoff body to the requesting inference.
pub(super) fn revalidate_result_source(
    task: &Value,
    witness: &Value,
    meta: &Value,
    transcript: &Value,
) -> Result<Option<String>> {
    let task_id = task["id"].as_str().ok_or("peer_invalid_identity")?;
    let target_id = task["targetSessionId"]
        .as_str()
        .ok_or("peer_target_missing")?;
    if meta["id"].as_str() != Some(target_id)
        || task["result"]["targetSessionId"] != task["targetSessionId"]
        || task["result"]["targetAgentId"] != task["targetAgentId"]
        || task["result"]["targetModelId"] != task["targetModelId"]
    {
        return Err("peer_result_target_mismatch".into());
    }
    let witnesses = Map::from_iter([(task_id.to_owned(), witness.clone())]);
    let sources = collect_result_sources(std::slice::from_ref(task), Some(&witnesses), target_id)?;
    let source = sources.first().ok_or("peer_result_source_invalid")?;
    let revision = transcript["revision"]
        .as_u64()
        .ok_or("peer_target_transcript_revision_invalid")?;
    let messages = &transcript["messages"];
    mission::guard_transcript(meta, messages, messages)?;
    guard_result_sources(meta, messages, messages, &sources, revision)?;
    // Derive the returned text from the verified original, not from the
    // ledger's cached summary (which is only an integrity cross-check).
    source
        .response_id
        .as_ref()
        .map(|id| {
            messages
                .as_array()
                .and_then(|messages| {
                    messages
                        .iter()
                        .find(|message| message["id"].as_str() == Some(id))
                })
                .and_then(assistant_summary)
                .ok_or_else(|| "peer_result_source_missing_or_duplicate".into())
        })
        .transpose()
}

fn guard_target_provenance(
    sessions: &[Value],
    old: &[Value],
    next: &[Value],
    mut read_transcript: impl FnMut(&str) -> Result<Value>,
) -> Result<Map<String, Value>> {
    let prior: BTreeMap<_, _> = old.iter().map(|task| (task["id"].as_str(), task)).collect();
    let mut witnesses = Map::new();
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
        let originals = read_transcript(target_id)?;
        let source_revision = originals["revision"]
            .as_u64()
            .filter(|revision| *revision > 0 && *revision <= 9_007_199_254_740_991)
            .ok_or("peer_target_transcript_revision_invalid")?;
        let messages = originals["messages"]
            .as_array()
            .ok_or("peer_target_transcript_missing")?;
        let start = messages
            .iter()
            .position(|message| {
                message["id"].as_str() == Some(handoff_id.as_str()) && message["role"] == "user"
            })
            .ok_or("peer_target_instruction_missing")?;
        if messages
            .iter()
            .filter(|message| message["id"].as_str() == Some(handoff_id.as_str()))
            .count()
            != 1
        {
            return Err("peer_target_instruction_duplicate".into());
        }
        let response = messages[start + 1..]
            .iter()
            .rev()
            .find_map(|message| assistant_summary(message).map(|summary| (message, summary)));
        let matches = match &response {
            Some((message, summary)) => {
                let id = message["id"]
                    .as_str()
                    .ok_or("peer_target_result_source_missing")?;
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
        witnesses.insert(
            task_id.into(),
            serde_json::json!({
                "targetSessionId": target_id,
                "targetExecution": binding,
                "transcriptRevision": source_revision,
                "handoffMessageId": handoff_id,
                "handoffDigest": message_digest(&messages[start])?,
                "responseMessageId": result["responseMessageId"],
                "responseDigest": response.map(|(message, _)| message_digest(message)).transpose()?,
            }),
        );
    }
    Ok(witnesses)
}

#[cfg(test)]
mod tests {
    #[test]
    fn active_peer_snapshot_rejects_substituted_durable_source() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("peers.json");
        let store = super::super::session_file::SessionFile::default();
        store
            .compare_tasks(&path, 0, serde_json::json!([{"id":"retained"}]))
            .unwrap();
        let original = std::fs::read(&path).unwrap();
        let acknowledged = super::mission_snapshot(&store, &path).unwrap();
        let substituted = br#"{"revision":1,"tasks":[]}"#;
        std::fs::write(&path, substituted).unwrap();
        assert!(super::mission_snapshot(&store, &path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), substituted);
        assert_eq!(store.revisioned(&path).unwrap(), acknowledged);
        std::fs::write(&path, original).unwrap();
        assert_eq!(
            super::mission_snapshot(&store, &path).unwrap(),
            acknowledged
        );
    }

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
        Ok(json!({"revision": 4, "messages": [
            {"id":"old","role":"assistant","parts":[{"type":"text","text":"Earlier private answer"}]},
            {"id":"peer-handoff:child","role":"user","parts":[{"type":"text","text":"Do the work"}]},
            {"id":"answer","role":"assistant","parts":[{"type":"text","text":"Actual result"}]}
        ]}))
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
        let witnesses = guard_target_provenance(&sessions, old, next, originals).unwrap();
        assert_eq!(witnesses["child"]["transcriptRevision"], 4);
        assert_eq!(witnesses["child"]["responseMessageId"], "answer");
        assert_eq!(
            witnesses["child"]["responseDigest"],
            message_digest(&originals("target").unwrap()["messages"][2]).unwrap()
        );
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
            guard_target_provenance(&[], next, next, |_| Err("no source needed".into()))
                .unwrap()
                .is_empty()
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
            let duplicate = messages["messages"][2].clone();
            messages["messages"].as_array_mut().unwrap().push(duplicate);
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
        let no_text_witness = guard_target_provenance(&sessions, old, &[no_text], |id| {
            let mut messages = originals(id)?;
            messages["messages"].as_array_mut().unwrap().pop();
            Ok(messages)
        })
        .unwrap();
        assert!(no_text_witness["child"]["responseDigest"].is_null());
        assert!(no_text_witness["child"]["responseMessageId"].is_null());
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
    fn result_witness_requires_the_exact_retained_admission_not_just_any_bound_instruction() {
        let task = target_result();
        let tasks = std::slice::from_ref(&task);
        let witnesses =
            guard_target_provenance(&[target()], &[target_bound()], tasks, originals).unwrap();
        let sources = collect_result_sources(tasks, Some(&witnesses), "target").unwrap();
        let mut meta = target();
        meta["mission"]["revision"] = json!(2);
        meta["mission"]["generation"] = json!(2);
        meta["mission"]["runStarts"] = json!([20, 30]);
        meta["mission"]["instructionIds"] = json!(["different-instruction", "peer-handoff:child"]);
        meta["run"]["missionRevision"] = json!(2);
        meta["run"]["executionGeneration"] = json!(2);
        meta["run"]["startedAt"] = json!(30);
        let mut messages = originals("target").unwrap()["messages"].clone();
        messages.as_array_mut().unwrap().insert(1, json!({"id":"different-instruction","role":"user","parts":[{"type":"text","text":"Earlier objective"}]}));
        assert!(mission::guard_transcript(&meta, &messages, &messages).is_ok());
        assert!(guard_result_sources(&meta, &messages, &messages, &sources, 5).is_err());
    }

    #[test]
    fn accepted_peer_response_cannot_disappear_in_a_later_authorized_transcript() {
        let snapshot = originals("target").unwrap();
        let old = snapshot["messages"].clone();
        let result = target_result();
        let tasks = std::slice::from_ref(&result);
        let witnesses =
            guard_target_provenance(&[target()], &[target_bound()], tasks, originals).unwrap();
        let sources = collect_result_sources(tasks, Some(&witnesses), "target").unwrap();
        let mut next = old.clone();
        next.as_array_mut().unwrap().pop();
        assert!(guard_result_sources(&target(), &old, &next, &sources, 4).is_err());
        let mut next = old.clone();
        next[2]["parts"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"tool-result","output":"Rewritten evidence"}));
        assert!(guard_result_sources(&target(), &old, &next, &sources, 4).is_err());
        assert!(guard_result_sources(&target(), &next, &next, &sources, 4).is_err());
        let mut next = old.clone();
        next.as_array_mut().unwrap().swap(1, 2);
        assert!(guard_result_sources(&target(), &old, &next, &sources, 4).is_err());
        let mut next = old.clone();
        next.as_array_mut().unwrap().push(old[2].clone());
        assert!(guard_result_sources(&target(), &old, &next, &sources, 4).is_err());
        assert!(guard_result_sources(&target(), &old, &old, &sources, 3).is_err());
        let mut next = old.clone();
        next[0]["parts"][0]["text"] = json!("Unrelated history may still change");
        assert!(guard_result_sources(&target(), &old, &next, &sources, 4).is_ok());
        let legacy = collect_result_sources(tasks, None, "target").unwrap();
        assert!(legacy[0].witness.is_none());
        assert!(guard_result_sources(&target(), &old, &next, &legacy, 4).is_ok());
        assert!(collect_result_sources(&[], Some(&witnesses), "target").is_err());
    }

    #[test]
    fn result_source_survives_reopen_new_mission_and_owned_transcript_cas() {
        use super::super::session_file::{SessionFile, TranscriptExpected};
        let directory = tempfile::tempdir().unwrap();
        let peers = directory.path().join("peers.json");
        let sessions = directory.path().join("sessions.json");
        let original = originals("target").unwrap();
        let task = target_result();
        let witnesses = guard_target_provenance(
            &[target()],
            &[target_bound()],
            std::slice::from_ref(&task),
            originals,
        )
        .unwrap();
        let store = SessionFile::default();
        store
            .compare_tasks_and_witnesses(&peers, 0, json!([task]), witnesses)
            .unwrap();
        let reopened = SessionFile::default();
        let sources = reopened
            .inspect_peer_tasks(&peers, |_, tasks, witnesses| {
                collect_result_sources(tasks, witnesses, "target")
            })
            .unwrap();
        let mut meta = target();
        meta["missionHistory"] = json!([meta["mission"].clone()]);
        meta["mission"] = json!({"id":"33333333-3333-4333-8333-333333333333","revision":1,"generation":2,"runStarts":[30],"instructionIds":["new-instruction"]});
        meta["run"] = json!({"state":"running","missionId":"33333333-3333-4333-8333-333333333333","missionRevision":1,"executionGeneration":2,"startedAt":30});
        let mut messages = original["messages"].clone();
        messages.as_array_mut().unwrap().push(json!({"id":"new-instruction","role":"user","parts":[{"type":"text","text":"New mission"}]}));
        std::fs::write(&sessions, serde_json::to_vec(&json!({"sessions":[meta],"messages:target":messages,"transcript-revision:target":5})).unwrap()).unwrap();
        let expected: TranscriptExpected = serde_json::from_value(json!({"revision":5,"execution":{"missionId":"33333333-3333-4333-8333-333333333333","missionRevision":1,"executionGeneration":2,"startedAt":30}})).unwrap();
        let session_store = SessionFile::default();
        let mut replaced = messages.clone();
        replaced.as_array_mut().unwrap().swap(2, 3);
        assert!(session_store
            .compare_transcript_with_evidence(&sessions, "target", &expected, replaced, &sources)
            .is_err());
        assert_eq!(
            SessionFile::default()
                .transcript(&sessions, "target")
                .unwrap()["messages"],
            messages
        );
        let mut appended = messages.clone();
        appended.as_array_mut().unwrap().push(json!({"id":"new-answer","role":"assistant","parts":[{"type":"text","text":"New result"}]}));
        session_store
            .compare_transcript_with_evidence(
                &sessions,
                "target",
                &expected,
                appended.clone(),
                &sources,
            )
            .unwrap();
        assert_eq!(
            SessionFile::default()
                .transcript(&sessions, "target")
                .unwrap(),
            json!({"revision":6,"messages":appended})
        );
    }

    #[test]
    fn result_commit_and_transcript_replacement_cannot_both_win_the_owner_race() {
        use super::super::session_file::TranscriptExpected;
        use std::sync::Barrier;
        for completion_first in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let peers = directory.path().join("peers.json");
            let sessions = directory.path().join("sessions.json");
            let state = MemoryState::default();
            let meta = target();
            let mut messages = originals("target").unwrap()["messages"].clone();
            std::fs::write(&sessions, serde_json::to_vec(&json!({"sessions":[meta],"messages:target":messages,"transcript-revision:target":4})).unwrap()).unwrap();
            state
                .peers
                .compare_tasks_and_witnesses(&peers, 0, json!([target_bound()]), Map::new())
                .unwrap();
            messages.as_array_mut().unwrap().pop();
            let expected: TranscriptExpected = serde_json::from_value(
                json!({"revision":4,"execution":target_bound()["targetExecution"]}),
            )
            .unwrap();
            let complete = || -> Result<()> {
                let task = target_result();
                let witnesses = guard_target_provenance(
                    &[target()],
                    &[target_bound()],
                    std::slice::from_ref(&task),
                    |id| state.sessions.transcript(&sessions, id),
                )?;
                state
                    .peers
                    .compare_tasks_and_witnesses(&peers, 1, json!([task]), witnesses)?;
                Ok(())
            };
            let replace = || -> Result<()> {
                let sources = state
                    .peers
                    .inspect_peer_tasks(&peers, |_, tasks, witnesses| {
                        collect_result_sources(tasks, witnesses, "target")
                    })?;
                state.sessions.compare_transcript_with_evidence(
                    &sessions,
                    "target",
                    &expected,
                    messages.clone(),
                    &sources,
                )
            };
            let owner = state.owner("target").unwrap();
            let first_guard = owner.lock().unwrap();
            let ready = Barrier::new(2);
            std::thread::scope(|scope| {
                let second = scope.spawn(|| {
                    let owner = state.owner("target").unwrap();
                    ready.wait();
                    let _guard = owner.lock().unwrap();
                    if completion_first {
                        replace()
                    } else {
                        complete()
                    }
                });
                ready.wait();
                let first = if completion_first {
                    complete()
                } else {
                    replace()
                };
                assert!(first.is_ok());
                drop(first_guard);
                assert!(second.join().unwrap().is_err());
            });
            let durable = state.peers.revisioned(&peers).unwrap();
            assert_eq!(
                durable["tasks"][0]["status"],
                if completion_first {
                    "completed"
                } else {
                    "running"
                }
            );
            assert_eq!(durable.get("resultWitnesses").is_some(), completion_first);
        }
    }

    #[test]
    fn new_delegation_requires_exact_current_source_execution() {
        let sessions = [source()];
        let mut task = bound();
        assert!(guard_source_provenance(&sessions, &[], std::slice::from_ref(&task)).is_err());
        task["sourceParentTaskId"] = Value::Null;
        assert!(guard_source_provenance(&sessions, &[], std::slice::from_ref(&task)).is_ok());
        task["sourceExecution"]["executionGeneration"] = json!(2);
        assert!(guard_source_provenance(&sessions, &[], std::slice::from_ref(&task)).is_err());
        task.as_object_mut().unwrap().remove("sourceExecution");
        task.as_object_mut().unwrap().remove("sourceParentTaskId");
        assert!(guard_source_provenance(&sessions, &[], std::slice::from_ref(&task)).is_err());
        let mut settled = source();
        settled["run"]["state"] = json!("completed");
        assert!(guard_source_provenance(&[settled.clone()], &[], &[task]).is_ok());
        assert!(guard_source_provenance(&[settled], &[], &[bound()]).is_err());
    }

    #[test]
    fn requirement_links_cannot_be_rewritten_after_peer_admission() {
        let mut task = bound();
        task["sourceParentTaskId"] = Value::Null;
        task["requirementIds"] = json!(["verify"]);
        let mut changed = task.clone();
        changed["requirementIds"] = json!(["other"]);
        assert!(guard_source_provenance(&[], &[task.clone()], &[changed]).is_err());
        changed = task.clone();
        changed.as_object_mut().unwrap().remove("requirementIds");
        assert!(guard_source_provenance(&[], &[task.clone()], &[changed]).is_err());
        assert!(guard_source_provenance(&[], &[task.clone()], &[task]).is_ok());
    }

    #[test]
    fn requirement_links_admit_only_prior_durable_requirements_and_preserve_retry_scope() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("todos.json");
        let mut source = source();
        source["mission"]["instructionIds"] = json!(["one"]);
        let mission_id = source["mission"]["id"].as_str().unwrap();
        let scope = super::super::todo_ledger::Scope {
            session: "source",
            mission: Some(mission_id),
        };
        let store = super::super::todo_ledger::TodoFile::default();
        let owner = serde_json::from_value(json!({"revision":0,"runStartedAt":10,
            "executionGeneration":1,"agentId":"a","workspaceId":"local:/w"}))
        .unwrap();
        store
            .compare_owned(
                &path,
                &scope,
                &owner,
                json!([{"id":"verify","title":"Verify deliverable","status":"pending"}]),
                &source,
            )
            .unwrap();
        let mut task = bound();
        task["sourceParentTaskId"] = Value::Null;
        task["requirementIds"] = json!(["verify"]);
        let snapshot = || serde_json::to_value(store.get(&path, &scope).unwrap()).unwrap();
        let admit = |prior: &[Value], next: &[Value]| {
            guard_requirement_admissions(std::slice::from_ref(&source), prior, next, |_| {
                Ok(snapshot())
            })
        };
        assert!(guard_source_provenance(
            std::slice::from_ref(&source),
            &[],
            std::slice::from_ref(&task)
        )
        .is_ok());
        assert!(admit(&[], std::slice::from_ref(&task)).is_ok());
        for invalid in [
            json!([]),
            json!(["foreign"]),
            json!(["verify", "verify"]),
            Value::Null,
            json!([" "]),
        ] {
            let mut changed = task.clone();
            changed["requirementIds"] = invalid;
            assert!(admit(&[], &[changed]).is_err());
        }
        let mut unavailable = snapshot();
        unavailable.as_object_mut().unwrap().remove("admissions");
        assert!(guard_requirement_links(&source, &task, &unavailable, false).is_err());
        let mut foreign = task.clone();
        foreign["sourceSessionId"] = json!("foreign");
        assert!(guard_requirement_links(&source, &foreign, &snapshot(), false).is_err());

        let mut later = source.clone();
        later["mission"] = json!({"id":mission_id,"revision":2,"generation":2,"runStarts":[10,20],"instructionIds":["one","two"]});
        later["run"]["missionRevision"] = json!(2);
        later["run"]["executionGeneration"] = json!(2);
        later["run"]["startedAt"] = json!(20);
        let owner = serde_json::from_value(json!({"revision":1,"runStartedAt":20,
            "executionGeneration":2,"agentId":"a","workspaceId":"local:/w"}))
        .unwrap();
        store.compare_owned(&path, &scope, &owner,
            json!([{"id":"verify","title":"Verify deliverable","status":"pending","superseded":true},
                {"id":"replacement","title":"Verify replacement","status":"pending","supersedesIds":["verify"]}]), &later).unwrap();
        assert!(guard_requirement_links(&later, &task, &snapshot(), true).is_ok());
        assert!(guard_requirement_links(&later, &task, &snapshot(), false).is_err());
        let mut retroactive = task.clone();
        retroactive["requirementIds"] = json!(["replacement"]);
        assert!(guard_requirement_links(&later, &retroactive, &snapshot(), true).is_err());

        let mut retry = task.clone();
        retry["id"] = json!("retry");
        retry["retryOfTaskId"] = task["id"].clone();
        retry["sourceExecution"] = json!({"missionId":mission_id,"missionRevision":2,"executionGeneration":2,"startedAt":20});
        let prior = [task.clone()];
        let admit_retry = |retry: &Value| {
            guard_requirement_admissions(
                std::slice::from_ref(&later),
                &prior,
                &[task.clone(), retry.clone()],
                |_| Ok(snapshot()),
            )
        };
        assert!(admit_retry(&retry).is_ok());
        let mut omitted = retry.clone();
        omitted.as_object_mut().unwrap().remove("requirementIds");
        assert!(admit_retry(&omitted).is_err());
        let mut changed = retry.clone();
        changed["requirementIds"] = json!(["replacement"]);
        assert!(admit_retry(&changed).is_err());
        retry["sourceExecution"]["missionId"] = json!("22222222-2222-4222-8222-222222222222");
        assert!(admit_retry(&retry).is_err());
        retry.as_object_mut().unwrap().remove("requirementIds");
        assert!(admit_retry(&retry).is_ok());
    }

    #[test]
    fn nested_source_cannot_borrow_a_replaced_or_unrelated_parent_execution() {
        let parent = target_bound();
        let worker = target();
        let mut nested = json!({"id":"nested","rootTaskId":"root","parentTaskId":"child",
            "sourceSessionId":"target","targetSessionId":"another","sourceAgentId":"b","sourceModelId":"n",
            "workspaceId":"local:/w","workspaceRoot":"/w","status":"queued",
            "sourceExecution":parent["targetExecution"],"sourceParentTaskId":"child"});
        let old = [parent.clone()];
        let sessions = [worker];
        assert!(
            guard_source_provenance(&sessions, &old, &[parent.clone(), nested.clone()]).is_ok()
        );
        let mut review = nested.clone();
        review["parentTaskId"] = json!("review-predecessor");
        review["rootTaskId"] = json!("review-root");
        assert!(guard_source_provenance(&sessions, &old, &[parent.clone(), review]).is_ok());
        let retained = [parent.clone(), nested.clone()];
        let mut changed = nested.clone();
        changed["sourceParentTaskId"] = Value::Null;
        assert!(guard_source_provenance(&[], &retained, &[parent.clone(), changed]).is_err());
        let mut cancelled = parent.clone();
        cancelled["status"] = json!("cancelled");
        assert!(guard_source_provenance(&sessions, &old, &[cancelled, nested.clone()]).is_err());
        nested["sourceParentTaskId"] = json!("unrelated");
        assert!(
            guard_source_provenance(&sessions, &old, &[parent.clone(), nested.clone()]).is_err()
        );
        nested["sourceParentTaskId"] = json!("child");
        let mut replaced = parent.clone();
        replaced["targetExecution"]["executionGeneration"] = json!(2);
        assert!(guard_source_provenance(
            &sessions,
            std::slice::from_ref(&replaced),
            &[replaced.clone(), nested.clone()]
        )
        .is_err());
        assert!(guard_source_provenance(&sessions, &[], &[nested]).is_err());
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
        guard_requirement_admissions(entries, prior, list, |source| {
            let scope = super::todo_ledger::Scope {
                session: source["id"].as_str().ok_or("peer_source_missing")?,
                mission: Some(
                    source["mission"]["id"]
                        .as_str()
                        .ok_or("peer_requirement_scope_invalid")?,
                ),
            };
            serde_json::to_value(state.todos.get(
                &session_path(&app)?.with_file_name("terax-ai-todos.json"),
                &scope,
            )?)
            .map_err(|error| error.to_string())
        })?;
        let witnesses = guard_target_provenance(entries, prior, list, |id| {
            state.sessions.transcript(&session_path(&app)?, id)
        })?;
        let revision = state
            .peers
            .compare_tasks_and_witnesses(&peer_path, expected, tasks, witnesses)?;
        let _ = app.emit("clack:peer-ledger-changed", revision);
        Ok(revision)
    })
    .await
    .map_err(|e| e.to_string())?
}
