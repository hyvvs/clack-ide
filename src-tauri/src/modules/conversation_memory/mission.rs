//! Mission admissions live in the existing native session source, not a second
//! database. The ordinary source CAS cannot rewrite accepted mission lineage.
use super::Result;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const LIMIT: usize = 128;
const MAX_SAFE: u64 = 9_007_199_254_740_991;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Mission {
    id: String,
    revision: u64,
    generation: u64,
    run_starts: Vec<u64>,
    #[serde(default)]
    instruction_ids: Vec<Option<String>>,
    #[serde(default)]
    recovery_starts: Vec<u64>,
}

pub(super) fn uuid_identity(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()
            }
        })
}

fn lineage(meta: &Value) -> Result<Option<(Mission, Vec<Mission>)>> {
    let Some(value) = meta.get("mission") else {
        if meta.get("missionHistory").is_some()
            || ["missionId", "missionRevision", "executionGeneration"]
                .iter()
                .any(|key| meta["run"].get(key).is_some())
        {
            return Err("mission_identity_missing".into());
        }
        return Ok(None);
    };
    let mission: Mission =
        serde_json::from_value(value.clone()).map_err(|_| "mission_identity_invalid")?;
    let history: Vec<Mission> = serde_json::from_value(
        meta.get("missionHistory")
            .cloned()
            .ok_or("mission_history_missing")?,
    )
    .map_err(|_| "mission_history_invalid")?;
    if history.len() > LIMIT {
        return Err("mission_history_capacity".into());
    }
    let mut generation = 0u64;
    let mut previous_start = None;
    let mut ids = BTreeSet::new();
    let mut instruction_ids = BTreeSet::new();
    for record in history.iter().chain(std::iter::once(&mission)) {
        if !uuid_identity(&record.id)
            || !ids.insert(&record.id)
            || record.run_starts.is_empty()
            || record.run_starts.len() > LIMIT
            || record.revision != record.run_starts.len() as u64
            || (!record.instruction_ids.is_empty()
                && record.instruction_ids.len() != record.run_starts.len())
            || record
                .instruction_ids
                .iter()
                .flatten()
                .any(|id| super::valid_id(id).is_err() || !instruction_ids.insert(id))
            || record.recovery_starts.len() > record.run_starts.len()
            || record
                .recovery_starts
                .windows(2)
                .any(|pair| pair[0] >= pair[1])
            || record
                .recovery_starts
                .iter()
                .any(|start| !record.run_starts.contains(start))
        {
            return Err("mission_lineage_invalid".into());
        }
        for &started in &record.run_starts {
            if started > MAX_SAFE || previous_start.is_some_and(|prior| started <= prior) {
                return Err("mission_execution_identity_invalid".into());
            }
            previous_start = Some(started);
            generation = generation
                .checked_add(1 + u64::from(record.recovery_starts.contains(&started)))
                .ok_or("mission_generation_exhausted")?;
        }
        if record.generation != generation {
            return Err("mission_generation_invalid".into());
        }
    }
    let run = &meta["run"];
    if run["missionId"].as_str() != Some(&mission.id)
        || run["missionRevision"].as_u64() != Some(mission.revision)
        || run["executionGeneration"].as_u64() != Some(mission.generation)
        || run["startedAt"].as_u64() != previous_start
        || (mission.recovery_starts.last() == previous_start.as_ref()
            && run["recoveryAttempts"].as_u64() != Some(1))
    {
        return Err("mission_run_owner_invalid".into());
    }
    Ok(Some((mission, history)))
}

pub(super) fn execution_identity(meta: &Value) -> Result<Option<(String, u64)>> {
    Ok(lineage(meta)?.map(|(mission, _)| (mission.id, mission.generation)))
}

pub(super) fn guard_updates(old: &[Value], next: &[Value]) -> Result<()> {
    let mut previous_owners = BTreeMap::new();
    for entry in old {
        if let Some((mission, history)) = lineage(entry)? {
            let owner = entry["id"].as_str().ok_or("memory_invalid_session")?;
            for record in history.into_iter().chain(std::iter::once(mission)) {
                if previous_owners.insert(record.id, owner).is_some() {
                    return Err("mission_identity_duplicate".into());
                }
            }
        }
    }
    let mut ids = BTreeSet::new();
    for entry in next {
        let prior = old.iter().find(|value| value["id"] == entry["id"]);
        let previous = prior.map(lineage).transpose()?.flatten();
        let current = lineage(entry)?;
        let Some((mission, history)) = current else {
            if previous.is_some() {
                return Err("mission_identity_removed".into());
            }
            // Legacy source import and same-generation recovery remain readable.
            if prior.is_some_and(|prior| {
                entry["run"]["state"] == "running"
                    && prior["run"]["startedAt"] != entry["run"]["startedAt"]
            }) {
                return Err("mission_admission_required".into());
            }
            continue;
        };
        for record in history.iter().chain(std::iter::once(&mission)) {
            if previous_owners
                .get(&record.id)
                .is_some_and(|owner| entry["id"].as_str() != Some(*owner))
            {
                return Err("mission_identity_owner_changed".into());
            }
            if !ids.insert(record.id.clone()) {
                return Err("mission_identity_duplicate".into());
            }
        }
        if let Some((previous_mission, previous_history)) = previous {
            let prior_run = &prior.ok_or("mission_prior_missing")?["run"];
            let next_run = &entry["run"];
            let old_attempts = prior_run["recoveryAttempts"].as_u64().unwrap_or(0);
            let next_attempts = next_run["recoveryAttempts"].as_u64().unwrap_or(0);
            if mission == previous_mission && history == previous_history {
                if (next_run["state"] == "running" && prior_run["state"] != "running")
                    || old_attempts != next_attempts
                {
                    return Err("mission_execution_settled".into());
                }
                continue;
            }
            if prior.is_some_and(|prior| prior["run"]["state"] == "running")
                || entry["run"]["state"] != "running"
                || mission.generation != previous_mission.generation + 1
            {
                return Err("mission_admission_stale".into());
            }
            // An explicit recovery is another execution of the same accepted
            // instruction. Preserve its logical run and requirement revision,
            // but never revive the previous generation's write authority.
            if mission.id == previous_mission.id && mission.revision == previous_mission.revision {
                let mut expected = previous_mission.clone();
                expected.generation += 1;
                expected.recovery_starts.push(
                    *expected
                        .run_starts
                        .last()
                        .ok_or("mission_run_owner_invalid")?,
                );
                if history != previous_history
                    || mission != expected
                    || !matches!(prior_run["state"].as_str(), Some("interrupted" | "failed"))
                    || old_attempts != 0
                    || next_attempts != 1
                    || [
                        "agentId",
                        "modelId",
                        "workspaceId",
                        "workspaceRoot",
                        "checkoutId",
                        "checkoutRoot",
                        "peerTaskId",
                        "providerId",
                        "transportModelId",
                        "customEndpointId",
                        "selfHosted",
                        "workspaceEnvironment",
                        "mutationMode",
                        "agentPermissionAuthority",
                        "reasoning",
                        "customTools",
                        "commandName",
                    ]
                    .iter()
                    .any(|key| prior_run[*key] != next_run[*key])
                {
                    return Err("mission_recovery_lineage_invalid".into());
                }
                continue;
            }
            if next_attempts != 0 {
                return Err("mission_admission_stale".into());
            }
            if mission.id == previous_mission.id {
                if history != previous_history
                    || mission.revision != previous_mission.revision + 1
                    || mission.run_starts.len() != previous_mission.run_starts.len() + 1
                    || !mission.run_starts.starts_with(&previous_mission.run_starts)
                    || mission.recovery_starts != previous_mission.recovery_starts
                    || (0..previous_mission.run_starts.len()).any(|index| {
                        mission.instruction_ids.get(index).and_then(Option::as_ref)
                            != previous_mission
                                .instruction_ids
                                .get(index)
                                .and_then(Option::as_ref)
                    })
                {
                    return Err("mission_follow_up_lineage_invalid".into());
                }
            } else {
                let mut expected = previous_history;
                expected.push(previous_mission);
                if history != expected
                    || mission.revision != 1
                    || !mission.recovery_starts.is_empty()
                {
                    return Err("mission_new_lineage_invalid".into());
                }
            }
        } else if !history.is_empty()
            || mission.revision != 1
            || !mission.recovery_starts.is_empty()
            || entry["run"]["recoveryAttempts"].as_u64().unwrap_or(0) != 0
            || entry["run"]["state"] != "running"
            || prior.is_some_and(|prior| {
                prior["run"]["state"] == "running"
                    || prior["run"]["startedAt"].as_u64().is_some_and(|start| {
                        entry["run"]["startedAt"]
                            .as_u64()
                            .is_some_and(|next| next <= start)
                    })
            })
        {
            return Err("mission_initial_admission_invalid".into());
        }
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AdmissionSource {
    pub session_id: String,
    pub message: Value,
    pub expected_transcript_revision: u64,
    #[serde(default)]
    pub expected_legacy_messages: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct TranscriptExecution {
    mission_id: String,
    mission_revision: u64,
    execution_generation: u64,
    started_at: u64,
}

/// Terminal tail persistence is permitted for the exact execution, but a
/// recovered or replacement generation cannot borrow that authority.
pub(super) fn guard_transcript_execution(
    meta: &Value,
    expected: Option<&TranscriptExecution>,
) -> Result<()> {
    match (lineage(meta)?, expected) {
        (None, None) => Ok(()), // Pre-canonical legacy sessions.
        (Some((mission, _)), Some(owner))
            if mission.id == owner.mission_id
                && mission.revision == owner.mission_revision
                && mission.generation == owner.execution_generation
                && meta["run"]["startedAt"].as_u64() == Some(owner.started_at) =>
        {
            Ok(())
        }
        _ => Err("transcript_execution_stale".into()),
    }
}

/// Called inside the same SessionFile transaction as the metadata CAS.
/// A recovery does not create another accepted instruction.
pub(super) fn admission_source(
    old: &[Value],
    next: &[Value],
    source: Option<&AdmissionSource>,
) -> Result<()> {
    let mut required = None;
    for entry in next {
        let prior = old.iter().find(|value| value["id"] == entry["id"]);
        if prior.is_some_and(|prior| prior["run"]["startedAt"] == entry["run"]["startedAt"]) {
            continue;
        }
        let Some((mission, _)) = lineage(entry)? else {
            continue;
        };
        let id = mission
            .instruction_ids
            .last()
            .and_then(Option::as_deref)
            .ok_or("mission_instruction_required")?;
        if required
            .replace((
                entry["id"].as_str().ok_or("memory_invalid_session")?,
                id.to_owned(),
            ))
            .is_some()
        {
            return Err("mission_multiple_admissions".into());
        }
    }
    match (required, source) {
        (None, None) => Ok(()),
        (Some((session, id)), Some(source))
            if source.session_id == session
                && source.message["id"].as_str() == Some(id.as_str())
                && source.message["role"] == "user"
                && source.message["parts"]
                    .as_array()
                    .is_some_and(|parts| !parts.is_empty()) =>
        {
            Ok(())
        }
        _ => Err("mission_instruction_source_mismatch".into()),
    }
}

pub(super) fn bound_instruction_ids(meta: &Value) -> Result<Vec<String>> {
    let Some((mission, history)) = lineage(meta)? else {
        return Ok(vec![]);
    };
    Ok(history
        .iter()
        .chain(std::iter::once(&mission))
        .flat_map(|record| record.instruction_ids.iter().flatten().cloned())
        .collect())
}

/// A reconstruction source may refer to an earlier admission or an earlier
/// execution generation of this mission, but never to a different mission.
pub(super) fn accepts_execution(meta: &Value, execution: &Value) -> Result<bool> {
    let Some((mission, history)) = lineage(meta)? else {
        return Ok(false);
    };
    let execution: TranscriptExecution = serde_json::from_value(execution.clone())
        .map_err(|_| "mission_context_execution_invalid")?;
    if execution.mission_id != mission.id || execution.mission_revision == 0 {
        return Ok(false);
    }
    Ok(execution_matches(
        &mission,
        history.last().map_or(0, |previous| previous.generation),
        &execution,
    ))
}

fn execution_matches(
    record: &Mission,
    mut generation: u64,
    execution: &TranscriptExecution,
) -> bool {
    if execution.mission_id != record.id || execution.mission_revision == 0 {
        return false;
    }
    for (index, started) in record.run_starts.iter().enumerate() {
        generation += 1;
        let recovered = record.recovery_starts.contains(started);
        if execution.mission_revision == index as u64 + 1 {
            return execution.started_at == *started
                && (execution.execution_generation == generation
                    || (recovered && execution.execution_generation == generation + 1));
        }
        generation += u64::from(recovered);
    }
    false
}

// Retained delegated evidence can belong to a prior mission of its target.
// Only its exact admitted instruction is authoritative, not membership of
// the same message ID somewhere in the target's entire history.
pub(super) fn retained_execution_instruction(
    meta: &Value,
    execution: &Value,
) -> Result<Option<String>> {
    let Some((mission, history)) = lineage(meta)? else {
        return Ok(None);
    };
    let execution: TranscriptExecution = serde_json::from_value(execution.clone())
        .map_err(|_| "mission_context_execution_invalid")?;
    let mut generation = 0;
    for record in history.iter().chain(std::iter::once(&mission)) {
        if execution_matches(record, generation, &execution) {
            return Ok(record
                .instruction_ids
                .get((execution.mission_revision - 1) as usize)
                .and_then(Option::as_ref)
                .cloned());
        }
        generation = record.generation;
    }
    Ok(None)
}

/// An exact retained execution may attest only instructions already admitted
/// in its own mission, not later instructions or another mission's history.
pub(super) fn instruction_admitted_at(
    meta: &Value,
    instruction_id: &str,
    execution: &Value,
) -> Result<bool> {
    let Some((mission, history)) = lineage(meta)? else {
        return Ok(false);
    };
    let execution: TranscriptExecution = serde_json::from_value(execution.clone())
        .map_err(|_| "mission_context_execution_invalid")?;
    let mut generation = 0;
    for record in history.iter().chain(std::iter::once(&mission)) {
        if execution_matches(record, generation, &execution) {
            return Ok(record
                .instruction_ids
                .iter()
                .take(execution.mission_revision as usize)
                .flatten()
                .any(|id| id == instruction_id));
        }
        generation = record.generation;
    }
    Ok(false)
}

pub(super) fn reconstruction_instructions(meta: &Value, messages: &Value) -> Result<Vec<Value>> {
    let Some((mission, _)) = lineage(meta)? else {
        return Err("mission_context_identity_missing".into());
    };
    guard_transcript(meta, messages, messages)?;
    let messages = messages
        .as_array()
        .ok_or("mission_context_transcript_missing")?;
    Ok((0..mission.run_starts.len())
        .map(|index| {
            let id = mission.instruction_ids.get(index).and_then(Option::as_ref);
            // The guard above requires every known identity to resolve exactly
            // once, at its original role and relative position.
            serde_json::json!({"revision": index + 1, "original": id.and_then(|id|
            messages.iter().find(|message| message["id"].as_str() == Some(id)))})
        })
        .collect())
}

/// Original admission generation, not a later recovery or replacement.
pub(super) fn admission_execution_at(meta: &Value, revision: u64) -> Result<Value> {
    let (mission, history) = lineage(meta)?.ok_or("mission_context_identity_missing")?;
    let index = revision
        .checked_sub(1)
        .ok_or("mission_decision_revision_invalid")? as usize;
    let started = *mission
        .run_starts
        .get(index)
        .ok_or("mission_decision_revision_invalid")?;
    let generation = history.last().map_or(0, |previous| previous.generation)
        + revision
        + mission
            .recovery_starts
            .iter()
            .filter(|start| **start < started)
            .count() as u64;
    Ok(
        serde_json::json!({"missionId":mission.id,"missionRevision":revision,
        "executionGeneration":generation,"startedAt":started}),
    )
}

/// Accepted instructions cannot be removed, duplicated, reordered or edited
/// by a later full transcript replacement, including a stale renderer write.
pub(super) fn guard_transcript(meta: &Value, old: &Value, next: &Value) -> Result<()> {
    let ids = bound_instruction_ids(meta)?;
    if ids.is_empty() {
        return Ok(());
    }
    let id_set: BTreeSet<_> = ids.iter().map(|id| id.as_str()).collect();
    fn select<'a>(
        messages: &'a Value,
        ids: &[String],
        id_set: &BTreeSet<&str>,
    ) -> Result<Vec<&'a Value>> {
        let messages = messages
            .as_array()
            .ok_or("mission_instruction_transcript_invalid")?;
        let selected: Vec<_> = messages
            .iter()
            .filter(|message| message["id"].as_str().is_some_and(|id| id_set.contains(id)))
            .collect();
        if selected.len() != ids.len()
            || selected.iter().zip(ids).any(|(message, id)| {
                message["id"].as_str() != Some(id.as_str()) || message["role"] != "user"
            })
        {
            return Err("mission_instruction_source_missing_or_reordered".into());
        }
        Ok(selected)
    }
    if select(old, &ids, &id_set)? != select(next, &ids, &id_set)? {
        return Err("mission_instruction_source_changed".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    const A: &str = "11111111-1111-4111-8111-111111111111";
    const B: &str = "22222222-2222-4222-8222-222222222222";

    fn session(
        id: &str,
        mission: &str,
        starts: &[u64],
        generation: u64,
        history: Value,
        state: &str,
    ) -> Value {
        json!({"id": id, "mission": {"id":mission,"revision":starts.len(),"generation":generation,"runStarts":starts},
            "missionHistory":history, "run":{"state":state,"startedAt":starts.last().unwrap(),"missionId":mission,
                "missionRevision":starts.len(),"executionGeneration":generation}})
    }

    #[test]
    fn mission_follow_up_preserves_identity_and_new_objective_preserves_history() {
        let first = session("chat", A, &[10], 1, json!([]), "running");
        guard_updates(&[], std::slice::from_ref(&first)).unwrap();
        let mut ended = first.clone();
        ended["run"]["state"] = "interrupted".into();
        guard_updates(&[first], std::slice::from_ref(&ended)).unwrap();
        let follow = session("chat", A, &[10, 20], 2, json!([]), "running");
        guard_updates(&[ended], std::slice::from_ref(&follow)).unwrap();
        let mut settled = follow.clone();
        settled["run"]["state"] = "completed".into();
        let next = session("chat", B, &[30], 3, json!([settled["mission"]]), "running");
        assert!(guard_updates(&[follow], std::slice::from_ref(&next)).is_err());
        guard_updates(std::slice::from_ref(&settled), std::slice::from_ref(&next)).unwrap();
        let mut forged = next.clone();
        forged["missionHistory"][0]["runStarts"][0] = 9.into();
        assert!(guard_updates(&[settled], &[forged]).is_err());
        let mut stale = next.clone();
        stale["run"]["executionGeneration"] = 2.into();
        assert!(guard_updates(&[next], &[stale]).is_err());
    }

    #[test]
    fn instruction_binding_is_append_only_and_legacy_sources_are_not_invented() {
        let legacy = session("chat", A, &[10], 1, json!([]), "completed");
        let mut follow = session("chat", A, &[10, 20], 2, json!([]), "running");
        follow["mission"]["instructionIds"] = json!([null, "new"]);
        let source = AdmissionSource {
            session_id: "chat".into(),
            expected_transcript_revision: 0,
            expected_legacy_messages: None,
            message: json!({"id":"new","role":"user","parts":[{"type":"text","text":"Follow up"}]}),
        };
        guard_updates(std::slice::from_ref(&legacy), std::slice::from_ref(&follow)).unwrap();
        admission_source(
            std::slice::from_ref(&legacy),
            std::slice::from_ref(&follow),
            Some(&source),
        )
        .unwrap();
        assert!(admission_source(
            std::slice::from_ref(&legacy),
            std::slice::from_ref(&follow),
            None
        )
        .is_err());
        let mut forged = follow.clone();
        forged["mission"]["instructionIds"][0] = json!("invented");
        assert!(guard_updates(std::slice::from_ref(&legacy), &[forged]).is_err());
        let mut ended = follow.clone();
        ended["run"]["state"] = json!("interrupted");
        let mut retry = follow.clone();
        retry["mission"]["generation"] = 3.into();
        retry["mission"]["recoveryStarts"] = json!([20]);
        retry["run"]["executionGeneration"] = 3.into();
        retry["run"]["recoveryAttempts"] = 1.into();
        guard_updates(std::slice::from_ref(&ended), std::slice::from_ref(&retry)).unwrap();
        admission_source(
            std::slice::from_ref(&ended),
            std::slice::from_ref(&retry),
            None,
        )
        .unwrap();
        assert!(admission_source(&[ended], &[retry], Some(&source)).is_err());
        follow["run"]["state"] = json!("completed");
        let mut new = session("chat", B, &[30], 3, json!([follow["mission"]]), "running");
        new["mission"]["instructionIds"] = json!(["second"]);
        guard_updates(&[follow], std::slice::from_ref(&new)).unwrap();
        let originals = json!([source.message, {"id":"second","role":"user","parts":[{"type":"text","text":"Another objective"}]}]);
        guard_transcript(&new, &originals, &originals).unwrap();
        assert!(guard_transcript(&new, &originals, &json!([originals[1], originals[0]])).is_err());
        assert!(guard_transcript(&new, &originals, &json!([originals[1]])).is_err());
    }

    #[test]
    fn canonical_identity_cannot_disappear_or_move_to_another_session() {
        let first = session("chat", A, &[10], 1, json!([]), "running");
        let legacy = json!({"id":"chat","run":{"state":"running","startedAt":10}});
        assert!(guard_updates(std::slice::from_ref(&first), &[legacy]).is_err());
        let duplicate = session("other", A, &[20], 1, json!([]), "running");
        assert!(guard_updates(std::slice::from_ref(&first), &[first.clone(), duplicate]).is_err());
    }

    #[test]
    fn replacing_a_session_cannot_transfer_its_mission_identity() {
        let first = session("chat", A, &[10], 1, json!([]), "running");
        let moved = session("other", A, &[20], 1, json!([]), "running");
        assert!(guard_updates(&[first], &[moved]).is_err());
    }

    #[test]
    fn settled_generation_cannot_be_reactivated_without_a_new_admission() {
        let first = session("chat", A, &[10], 1, json!([]), "running");
        for state in ["cancelled", "completed", "failed"] {
            let mut settled = first.clone();
            settled["run"]["state"] = state.into();
            assert!(guard_updates(&[settled], std::slice::from_ref(&first)).is_err());
        }
        let mut interrupted = first.clone();
        interrupted["run"]["state"] = "interrupted".into();
        assert!(guard_updates(&[interrupted], &[first]).is_err());
    }

    #[test]
    fn explicit_recovery_advances_generation_without_revising_requirements() {
        let first = session("chat", A, &[10], 1, json!([]), "running");
        for state in ["interrupted", "failed"] {
            let mut settled = first.clone();
            settled["run"]["state"] = state.into();
            let mut retry = session("chat", A, &[10], 2, json!([]), "running");
            retry["mission"]["recoveryStarts"] = json!([10]);
            retry["run"]["recoveryAttempts"] = 1.into();
            guard_updates(&[settled], std::slice::from_ref(&retry)).unwrap();
            let mut stopped = retry.clone();
            stopped["run"]["state"] = "interrupted".into();
            let mut duplicate = retry.clone();
            duplicate["mission"]["generation"] = 3.into();
            duplicate["mission"]["recoveryStarts"] = json!([10, 10]);
            duplicate["run"]["executionGeneration"] = 3.into();
            duplicate["run"]["recoveryAttempts"] = 2.into();
            assert!(guard_updates(std::slice::from_ref(&stopped), &[duplicate]).is_err());
            let mut follow = session("chat", A, &[10, 20], 3, json!([]), "running");
            follow["mission"]["recoveryStarts"] = json!([10]);
            guard_updates(std::slice::from_ref(&stopped), &[follow]).unwrap();
            let next = session("chat", B, &[20], 3, json!([stopped["mission"]]), "running");
            guard_updates(&[stopped], &[next]).unwrap();
        }
    }
}
