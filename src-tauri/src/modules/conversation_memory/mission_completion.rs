//! Deterministic completion review of a locked, acknowledged mission snapshot.
//! A terminal provider response, Todo status, and delegated response digest
//! are observations, not proof of semantic fulfillment.
use super::{
    digest, hash, mission, mission_criteria,
    project::freshness::{completion_artifact, completion_artifacts, completion_source_revision},
    valid_hash, Originals, Result,
};
use crate::modules::workspace::WorkspaceRegistry;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum State {
    Verified,
    Unverified,
    NotAttempted,
    InProgress,
    Failed,
    Blocked,
    Uncertain,
}

impl State {
    fn label(self) -> &'static str {
        match self {
            Self::Verified => "verified-complete",
            Self::Unverified => "attempted-unverified",
            Self::NotAttempted => "not-attempted",
            Self::InProgress => "in-progress",
            Self::Failed => "failed",
            Self::Blocked => "blocked",
            Self::Uncertain => "uncertain-external-outcome",
        }
    }
}

fn array<'a>(value: &'a Value, key: &str) -> Result<&'a Vec<Value>> {
    value[key]
        .as_array()
        .ok_or_else(|| format!("mission_completion_invalid_{key}"))
}

fn has_original_result(task: &Value) -> bool {
    matches!(
        task["resultSource"].as_str(),
        Some("revalidated-original" | "revalidated-no-text-response")
    )
}

fn dependencies_reconciled(task: &Value, reconciled: &BTreeSet<&str>) -> bool {
    match task.get("dependsOn") {
        None => true,
        Some(Value::Array(dependencies)) => dependencies
            .iter()
            .all(|dep| dep.as_str().is_some_and(|id| reconciled.contains(id))),
        _ => false,
    }
}

/// A completed status and original witness are necessary, not sufficient:
/// every prerequisite must itself have a reconciled prerequisite chain.
/// Starting from the empty set prevents cycles from certifying each other.
/// This closure establishes evidence coverage, never semantic fulfillment.
fn reconciled_tasks(tasks: &[Value]) -> Result<BTreeSet<&str>> {
    let mut ids = BTreeSet::new();
    let mut remaining = BTreeMap::new();
    let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut ready = Vec::new();
    for task in tasks {
        let id = task["id"]
            .as_str()
            .ok_or("mission_completion_invalid_task")?;
        if !ids.insert(id) {
            return Err("mission_completion_duplicate_task".into());
        }
        if task["status"] != "completed" || !has_original_result(task) {
            continue;
        }
        let dependencies = match task.get("dependsOn") {
            None => &[][..],
            Some(Value::Array(dependencies)) if dependencies.iter().all(Value::is_string) => {
                dependencies.as_slice()
            }
            _ => continue,
        };
        remaining.insert(id, dependencies.len());
        for dependency in dependencies.iter().filter_map(Value::as_str) {
            dependents.entry(dependency).or_default().push(id);
        }
        if dependencies.is_empty() {
            ready.push(id);
        }
    }
    let mut reconciled = BTreeSet::new();
    while let Some(id) = ready.pop() {
        reconciled.insert(id);
        for dependent in dependents.remove(id).unwrap_or_default() {
            if let Some(count) = remaining.get_mut(dependent) {
                *count -= 1;
                if *count == 0 {
                    ready.push(dependent);
                }
            }
        }
    }
    Ok(reconciled)
}

/// Consume the exact locked snapshot, returning a review only after the
/// terminal metadata write is acknowledged. A stale requested revision is
/// not a reason to fabricate a review or keep transport running.
pub(super) fn commit_review(
    meta: &Value,
    projection: &Value,
    transcript: &Value,
    expected_revision: u64,
    registry: Option<&WorkspaceRegistry>,
    commit: impl FnOnce() -> Result<()>,
) -> Result<Option<Value>> {
    let report = if transcript["revision"].as_u64() == Some(expected_revision) {
        assess_with_registry(meta, projection, transcript, registry).ok()
    } else {
        None
    };
    commit()?;
    Ok(report)
}

/// A review cannot authorize other metadata edits at the terminal boundary.
pub(super) fn terminal_transition(prior: &Value, ended: &Value) -> bool {
    if prior["run"]["state"] != "running"
        || ended["run"]["state"] != "completed"
        || !ended["run"]["endedAt"].as_u64().is_some_and(|end| {
            prior["run"]["startedAt"]
                .as_u64()
                .is_some_and(|start| end >= start)
        })
    {
        return false;
    }
    let mut expected = prior.clone();
    expected["run"]["state"] = json!("completed");
    expected["run"]["endedAt"] = ended["run"]["endedAt"].clone();
    if let Some(run) = expected["run"].as_object_mut() {
        run.remove("stop");
    }
    expected["updatedAt"] = ended["updatedAt"].clone();
    expected == *ended
}

// An intentionally narrow positive contract. It must comprise the entire
// admitted original, not a model-authored Todo, embedded claim, or extracted
// fragment of an otherwise natural-language objective. The deliverable is
// the exact visible response itself, checked against retained source bytes.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExactResponse {
    clack_acceptance: u32,
    response_equals: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExactArtifact {
    clack_acceptance: u32,
    artifact_path: String,
    artifact_sha256: String,
}

fn contract_response<'a>(
    meta: &Value,
    projection: &'a Value,
    messages: &'a [Value],
) -> Option<(&'a Value, &'a str, &'a Value, String)> {
    let instructions = projection["instructions"].as_array()?;
    if instructions.len() != 1
        || !meta["run"]["peerTaskId"].is_null()
        || meta["run"]["state"] != "completed"
        || meta["run"]["budget"]["phase"] != "complete"
        || !projection["requirements"]["todos"].as_array()?.is_empty()
        || [
            "tasks",
            "unattributedTaskIds",
            "toolEffects",
            "unattributedToolEffects",
        ]
        .iter()
        .any(|key| !projection[*key].as_array().is_some_and(Vec::is_empty))
    {
        return None;
    }
    let original = &instructions[0]["original"];
    let parts = original["parts"].as_array()?;
    if original["role"] != "user" || parts.len() != 1 || parts[0]["type"] != "text" {
        return None;
    }
    let source = parts[0]["text"].as_str()?;
    if source.len() > 32_768 {
        return None;
    }
    let start = messages.iter().position(|message| message == original)?;
    let tail = &messages[start + 1..];
    if tail.len() != 1 || tail[0]["role"] != "assistant" {
        return None;
    }
    let response = &tail[0];
    if response["metadata"]["clackAnswer"]["state"] != "complete" {
        return None;
    }
    let mut visible = String::new();
    for part in response["parts"].as_array()? {
        match part["type"].as_str()? {
            "text" => {
                if part["state"] == "streaming" {
                    return None;
                }
                visible.push_str(part["text"].as_str()?);
            }
            "reasoning" | "step-start" => {}
            _ => return None,
        }
    }
    Some((original, source, response, visible))
}

fn exact_response(meta: &Value, projection: &Value, messages: &[Value]) -> Option<(State, Value)> {
    let (original, source, response, visible) = contract_response(meta, projection, messages)?;
    let contract: ExactResponse = serde_json::from_str(source).ok()?;
    if contract.clack_acceptance != 1
        || contract.response_equals.is_empty()
        || contract.response_equals.len() > 4096
    {
        return None;
    }
    let state = if visible == contract.response_equals {
        State::Verified
    } else {
        State::Failed
    };
    Some((
        state,
        json!({
            "kind": "exact-response-v1",
            "instructionId": original["id"],
            "instructionDigest": hash(original).ok()?,
            "responseId": response["id"],
            "responseDigest": hash(response).ok()?
        }),
    ))
}

fn exact_artifact(
    meta: &Value,
    projection: &Value,
    messages: &[Value],
    registry: Option<&WorkspaceRegistry>,
) -> Option<(State, Value)> {
    let (original, source, _, _) = contract_response(meta, projection, messages)?;
    let contract: ExactArtifact = serde_json::from_str(source).ok()?;
    if contract.clack_acceptance != 1
        || contract.artifact_path.is_empty()
        || contract.artifact_path.len() > 1024
        || !valid_hash(&contract.artifact_sha256)
    {
        return None;
    }
    let originals = Originals {
        meta: meta.clone(),
        messages: messages.to_vec(),
        tasks: vec![],
        session_ids: Default::default(),
    };
    let observation = registry
        .ok_or_else(|| "completion_registry_unavailable".to_owned())
        .and_then(|registry| completion_artifact(registry, &originals, &contract.artifact_path));
    let mut proof = json!({
        "kind": "artifact-digest-v1",
        "instructionId": original["id"],
        "instructionDigest": hash(original).ok()?,
        "workspaceId": meta["run"]["workspaceId"],
        "path": contract.artifact_path,
        "expectedSha256": contract.artifact_sha256,
    });
    match observation {
        Ok((digest, canonical_path_digest)) => {
            let state = if proof["expectedSha256"].as_str() == Some(&digest) {
                State::Verified
            } else {
                State::Failed
            };
            proof["observedSha256"] = json!(digest);
            proof["canonicalPathDigest"] = json!(canonical_path_digest);
            Some((state, proof))
        }
        Err(_) => Some((State::Blocked, proof)),
    }
}

struct CriteriaReview {
    criteria: BTreeMap<String, State>,
    requirements: BTreeMap<String, State>,
    retired_requirements: BTreeSet<String>,
    instructions: BTreeMap<u64, State>,
    proof: Value,
}

/// Verify only explicitly declared conditions. Native observations can
/// discharge a measurable criterion, never an unspecified semantic goal.
fn review_criteria(
    meta: &Value,
    projection: &Value,
    transcript: &Value,
    registry: Option<&WorkspaceRegistry>,
) -> Result<Option<CriteriaReview>> {
    let originals = mission::reconstruction_instructions(meta, &transcript["messages"])?;
    let mut records = mission_criteria::reconstruct(meta, &originals)?;
    if records.is_empty() && projection["requirements"].get("criteria").is_none() {
        return Ok(None);
    }
    if json!(originals) != projection["instructions"] {
        return Err("mission_completion_criteria_original_mismatch".into());
    }
    mission_criteria::associate(
        meta,
        &projection["requirements"]["todos"],
        array(projection, "tasks")?,
        &mut records,
    )?;
    if records.is_empty() || json!(records) != projection["requirements"]["criteria"] {
        return Err("mission_completion_criteria_projection_mismatch".into());
    }
    let workspace = &meta["run"]["workspaceId"];
    let mut paths = BTreeSet::new();
    for record in records.iter().filter(|record| record["state"] == "active") {
        if workspace.is_null() || record["workspaceId"] != *workspace {
            continue;
        }
        for criterion in array(record, "criteria")? {
            let condition = &criterion["condition"];
            if matches!(
                condition["kind"].as_str(),
                Some("artifact-exists" | "artifact-sha256" | "artifact-text-equals")
            ) && criterion["taskAssociationStatus"] == "resolved"
                && array(criterion, "requiredTaskIds")?.is_empty()
            {
                paths.insert(
                    condition["path"]
                        .as_str()
                        .ok_or("mission_completion_criterion_path_invalid")?
                        .to_owned(),
                );
            }
        }
    }
    let observed = if paths.is_empty() {
        BTreeMap::new()
    } else {
        let originals = Originals {
            meta: meta.clone(),
            messages: array(transcript, "messages")?.clone(),
            tasks: vec![],
            session_ids: Default::default(),
        };
        registry
            .and_then(|registry| completion_artifacts(registry, &originals, &paths).ok())
            .unwrap_or_default()
    };
    let effects = array(projection, "toolEffects")?;
    let current_source = if effects
        .iter()
        .any(|effect| effect.get("nativeBuild").is_some())
        && records.iter().any(|record| {
            record["state"] == "active"
                && record["criteria"].as_array().is_some_and(|criteria| {
                    criteria
                        .iter()
                        .any(|criterion| criterion["condition"]["kind"] == "native-check")
                })
        }) {
        let originals = Originals {
            meta: meta.clone(),
            messages: array(transcript, "messages")?.clone(),
            tasks: vec![],
            session_ids: Default::default(),
        };
        registry.and_then(|registry| completion_source_revision(registry, &originals))
    } else {
        None
    };
    let mut criteria = BTreeMap::new();
    let mut requirements = BTreeMap::new();
    let mut instructions = BTreeMap::new();
    let mut evidence = Vec::new();
    let mut retired_requirements = BTreeSet::new();
    let mut superseded = Vec::new();
    let mut active_state = State::Verified;
    for record in records.iter().filter(|record| record["state"] == "active") {
        let requirement_id = record["id"]
            .as_str()
            .ok_or("mission_completion_requirement_id_invalid")?;
        let mut requirement_state = State::Verified;
        for criterion in array(record, "criteria")? {
            let id = criterion["id"]
                .as_str()
                .ok_or("mission_completion_criterion_id_invalid")?;
            let condition = &criterion["condition"];
            let mut proof = json!({
                "criterionId": id, "requirementId": requirement_id,
                "instructionId": record["instructionId"], "instructionDigest": record["sourceDigest"],
                "admission": record["execution"], "kind": condition["kind"]
            });
            let state = if criterion["taskAssociationStatus"] != "resolved" {
                State::Blocked
            } else if !array(criterion, "requiredTaskIds")?.is_empty() {
                // A task association is not independent proof of its result.
                State::Unverified
            } else if matches!(
                condition["kind"].as_str(),
                Some("artifact-exists" | "artifact-sha256" | "artifact-text-equals")
            ) {
                let path = condition["path"]
                    .as_str()
                    .ok_or("mission_completion_criterion_path_invalid")?;
                proof["path"] = json!(path);
                let expected = match condition["kind"].as_str() {
                    Some("artifact-sha256") => condition["sha256"].as_str().map(str::to_owned),
                    Some("artifact-text-equals") => Some(digest(
                        condition["text"]
                            .as_str()
                            .ok_or("mission_completion_criterion_text_invalid")?
                            .as_bytes(),
                    )),
                    _ => None,
                };
                proof["expectedSha256"] = json!(expected);
                if workspace.is_null() || record["workspaceId"] != *workspace {
                    State::Blocked
                } else if let Some((actual, canonical)) = observed.get(path) {
                    proof["authority"] = json!("native-workspace-observation");
                    proof["observedSha256"] = json!(actual);
                    proof["canonicalPathDigest"] = json!(canonical);
                    if expected.as_ref().is_none_or(|expected| expected == actual) {
                        State::Verified
                    } else {
                        State::Failed
                    }
                } else {
                    State::Blocked
                }
            } else if condition["kind"] == "native-check" {
                proof["command"] = condition["command"].clone();
                proof["expectedExitCode"] = condition["expectedExitCode"].clone();
                if record["workspaceId"].is_null() {
                    // Historical declarations without an explicit workspace
                    // remain unverified; never manufacture a source binding.
                    State::Unverified
                } else if workspace.is_null() || record["workspaceId"] != *workspace {
                    State::Blocked
                } else if let Some((code, observation)) =
                    super::custom_tools::execution::native_build::review_criterion(
                        meta,
                        effects,
                        record,
                        criterion,
                        current_source.as_deref(),
                    )?
                {
                    for (key, value) in observation
                        .as_object()
                        .ok_or("native-build-proof-invalid")?
                    {
                        proof[key] = value.clone();
                    }
                    if condition["expectedExitCode"].as_i64() == Some(i64::from(code)) {
                        State::Verified
                    } else {
                        State::Failed
                    }
                } else {
                    State::Unverified
                }
            } else {
                State::Unverified
            };
            proof["state"] = json!(state.label());
            evidence.push(proof);
            criteria.insert(id.to_owned(), state);
            requirement_state = requirement_state.max(state);
        }
        requirements.insert(requirement_id.to_owned(), requirement_state);
        active_state = active_state.max(requirement_state);
    }
    // Supersession is explicit in the protected original, and only the
    // currently active replacement set is independently assessed.
    for record in &records {
        let revision = record["execution"]["missionRevision"]
            .as_u64()
            .ok_or("mission_completion_criterion_revision_invalid")?;
        let state = if record["state"] == "superseded" {
            let id = record["id"]
                .as_str()
                .ok_or("mission_completion_requirement_id_invalid")?;
            retired_requirements.insert(id.to_owned());
            superseded.push(json!({
                "requirementId": id,
                "instructionId": record["instructionId"],
                "instructionDigest": record["sourceDigest"],
                "admission": record["execution"],
                "supersededBy": records.iter().filter(|replacement|
                    replacement["supersedesIds"].as_array().is_some_and(|ids| ids.contains(&record["id"])))
                    .map(|replacement| replacement["id"].clone()).collect::<Vec<_>>()
            }));
            active_state
        } else {
            *requirements
                .get(
                    record["id"]
                        .as_str()
                        .ok_or("mission_completion_requirement_id_invalid")?,
                )
                .ok_or("mission_completion_requirement_missing")?
        };
        instructions
            .entry(revision)
            .and_modify(|prior: &mut State| *prior = (*prior).max(state))
            .or_insert(state);
    }
    Ok(Some(CriteriaReview {
        criteria,
        requirements,
        retired_requirements,
        instructions,
        proof: json!({"kind":"artifact-criteria-v2","workspaceId":workspace,"criteria":evidence,"superseded":superseded}),
    }))
}

#[cfg(test)]
pub(super) fn assess(meta: &Value, projection: &Value, transcript: &Value) -> Result<Value> {
    assess_with_registry(meta, projection, transcript, None)
}

pub(super) fn assess_with_registry(
    meta: &Value,
    projection: &Value,
    transcript: &Value,
    registry: Option<&WorkspaceRegistry>,
) -> Result<Value> {
    if meta["run"]["state"] != "completed" || meta["id"] != projection["sessionId"] {
        return Err("mission_completion_not_terminal".into());
    }
    let run = &meta["run"];
    if [
        "missionId",
        "missionRevision",
        "executionGeneration",
        "startedAt",
    ]
    .iter()
    .any(|key| run[*key].is_null() || run[*key] != projection["execution"][*key])
        || transcript["revision"].as_u64().is_none()
        || transcript["revision"] != projection["transcriptRevision"]
        || run["endedAt"].as_u64().is_none()
    {
        return Err("mission_completion_source_mismatch".into());
    }
    let messages = array(transcript, "messages")?;
    let instructions = array(projection, "instructions")?;
    if instructions.is_empty()
        || instructions.len() as u64 != meta["mission"]["revision"].as_u64().unwrap_or(0)
    {
        return Err("mission_completion_instruction_coverage".into());
    }
    let contract = exact_response(meta, projection, messages)
        .or_else(|| exact_artifact(meta, projection, messages, registry));
    let criteria_review = review_criteria(meta, projection, transcript, registry)?;
    let tasks = array(projection, "tasks")?;
    let decision_originals = mission::reconstruction_instructions(meta, &transcript["messages"])?;
    let mut decisions = super::mission_decisions::reconstruct(meta, &decision_originals)?;
    super::mission_decisions::apply_attestations(meta, transcript, &mut decisions)?;
    super::mission_decisions::associate(meta, &projection["requirements"], tasks, &mut decisions)?;
    if (!decisions.is_empty() || projection.get("decisions").is_some())
        && json!(decisions) != projection["decisions"]
    {
        return Err("mission_completion_decision_projection_mismatch".into());
    }
    let mut decision_states = BTreeMap::new();
    // Review newest first: only an independently verified, explicitly
    // confirmed replacement can discharge a retired decision instruction.
    for decision in decisions.iter().rev() {
        let state = match decision["state"].as_str() {
            Some("superseded") => decisions
                .iter()
                .find(|replacement| {
                    replacement["supersedes"]
                        .as_array()
                        .is_some_and(|ids| ids.contains(&decision["id"]))
                })
                .and_then(|replacement| decision_states.get(replacement["id"].as_str()?).copied())
                .unwrap_or(State::Unverified),
            Some("conflicted") => State::Blocked,
            Some("active") if decision["associationStatus"] != "resolved" => State::Blocked,
            Some("active")
                if decision["acceptance"] == "native-user-confirmed"
                    && array(decision, "taskIds")?.is_empty()
                    && decision.get("verificationCriterionIds").is_some() =>
            {
                let mut state = State::Verified;
                for id in array(decision, "verificationCriterionIds")? {
                    let proof = criteria_review
                        .as_ref()
                        .and_then(|review| review.criteria.get(id.as_str()?).copied());
                    state = state.max(proof.unwrap_or(State::Blocked));
                }
                state
            }
            Some("active") => State::Unverified,
            _ => return Err("mission_completion_invalid_decision_state".into()),
        };
        decision_states.insert(
            decision["id"]
                .as_str()
                .ok_or("mission_completion_invalid_decision_id")?,
            state,
        );
    }
    let artifact = contract
        .as_ref()
        .is_some_and(|(_, proof)| proof["kind"] == "artifact-digest-v1");
    let mut rows = Vec::new();
    let mut aggregate = State::Verified;
    let mut push = |kind: &str, id: &Value, state: State, reason: &str| {
        aggregate = aggregate.max(state);
        rows.push(json!({"kind":kind,"id":id,"state":state.label(),"reason":reason}));
    };
    for (index, instruction) in instructions.iter().enumerate() {
        if instruction["revision"].as_u64() != Some(index as u64 + 1) {
            return Err("mission_completion_instruction_coverage".into());
        }
        let state = if instruction["original"].is_null() {
            State::Blocked
        } else {
            let start = messages
                .iter()
                .position(|message| message == &instruction["original"])
                .ok_or("mission_completion_original_missing")?;
            let attempted = messages[start + 1..]
                .iter()
                .take_while(|message| message["role"] != "user")
                .any(|message| {
                    message["role"] == "assistant"
                        && message["parts"].as_array().is_some_and(|parts| {
                            parts.iter().any(|part| {
                                part["type"].as_str().is_some_and(|kind| {
                                    kind.starts_with("tool-")
                                        || kind == "dynamic-tool"
                                        || (kind == "text"
                                            && part["text"]
                                                .as_str()
                                                .is_some_and(|text| !text.is_empty()))
                                })
                            })
                        })
                });
            let decision_state = decisions
                .iter()
                .find(|decision| decision["instructionId"] == instruction["original"]["id"])
                .and_then(|decision| {
                    let state = *decision_states.get(decision["id"].as_str()?)?;
                    // Preserve historical attempt status for ordinary statements.
                    // Only a verified retirement or a confirmed explicit contract
                    // may substitute a criterion review for the instruction.
                    (state == State::Verified
                        || (decision["state"] == "active"
                            && decision["acceptance"] == "native-user-confirmed"
                            && decision.get("verificationCriterionIds").is_some()))
                    .then_some(state)
                });
            decision_state
                .or_else(|| {
                    criteria_review
                        .as_ref()
                        .and_then(|review| review.instructions.get(&(index as u64 + 1)).copied())
                })
                .unwrap_or_else(|| {
                    contract.as_ref().map_or(
                        if attempted {
                            State::Unverified
                        } else {
                            State::NotAttempted
                        },
                        |(state, _)| *state,
                    )
                })
        };
        push(
            "instruction",
            &instruction["revision"],
            state,
            match state {
                State::Verified if criteria_review.is_some() => {
                    "explicit-criteria-contract-matched"
                }
                State::Failed if criteria_review.is_some() => "explicit-criteria-contract-mismatch",
                State::Blocked if criteria_review.is_some() => {
                    "explicit-criteria-source-unavailable-or-denied"
                }
                State::Verified if artifact => "artifact-digest-contract-matched",
                State::Failed if artifact => "artifact-digest-contract-mismatch",
                State::Blocked if artifact => "artifact-source-unavailable-or-denied",
                State::Verified => "exact-response-contract-matched",
                State::Failed => "exact-response-contract-mismatch",
                State::Blocked => "original-admission-unavailable",
                State::NotAttempted => "no-retained-attempt-after-admission",
                _ => "independent-semantic-review-required",
            },
        );
    }
    if let Some(records) = projection["requirements"].get("criteria") {
        for record in records
            .as_array()
            .ok_or("mission_completion_invalid_criteria")?
        {
            if record["state"] == "superseded" {
                continue;
            }
            if record["state"] != "active" {
                return Err("mission_completion_invalid_criteria".into());
            }
            if let Some(state) = criteria_review.as_ref().and_then(|review| {
                record["id"]
                    .as_str()
                    .and_then(|id| review.requirements.get(id))
            }) {
                push(
                    "requirement",
                    &record["id"],
                    *state,
                    "explicit-criteria-native-review",
                );
            } else if record["materialization"] == "todo-unrecorded" {
                push(
                    "requirement",
                    &record["id"],
                    State::NotAttempted,
                    "explicit-requirement-not-materialized",
                );
            }
            for criterion in array(record, "criteria")? {
                let (state, reason) = if let Some(state) =
                    criteria_review.as_ref().and_then(|review| {
                        criterion["id"]
                            .as_str()
                            .and_then(|id| review.criteria.get(id))
                    }) {
                    (
                        *state,
                        match state {
                            State::Verified if criterion["condition"]["kind"] == "native-check" => {
                                "native-source-bound-exit-matched"
                            }
                            State::Failed if criterion["condition"]["kind"] == "native-check" => {
                                "native-source-bound-exit-mismatch"
                            }
                            State::Verified => "authorized-artifact-condition-matched",
                            State::Failed => "authorized-artifact-condition-mismatch",
                            State::Blocked => "criterion-source-or-association-unavailable",
                            _ if criterion["condition"]["kind"] == "human-review" => {
                                "human-judgment-required"
                            }
                            _ => "independent-criterion-verification-required",
                        },
                    )
                } else if criterion["taskAssociationStatus"] != "resolved" {
                    (State::Blocked, "criterion-task-association-unresolved")
                } else if criterion["condition"]["kind"] == "human-review" {
                    (State::Unverified, "human-judgment-required")
                } else {
                    (
                        State::Unverified,
                        "independent-criterion-verification-required",
                    )
                };
                push("criterion", &criterion["id"], state, reason);
            }
        }
    }
    {
        for decision in &decisions {
            if decision["state"] == "superseded" {
                continue;
            }
            let state = decision_states[decision["id"]
                .as_str()
                .ok_or("mission_completion_invalid_decision_id")?];
            let reason = match state {
                State::Verified => "confirmed-explicit-decision-criteria-matched",
                State::Failed => "confirmed-decision-criterion-mismatch",
                State::Blocked if decision["state"] == "conflicted" => {
                    "unresolved-decision-contradiction"
                }
                State::Blocked if decision["associationStatus"] != "resolved" => {
                    "decision-association-unresolved"
                }
                State::Blocked => "decision-contract-evidence-unresolved",
                _ if decision["acceptance"] == "native-user-confirmed" => {
                    "confirmed-decision-not-independent-proof"
                }
                _ => "decision-declaration-not-independent-proof",
            };
            push("decision", &decision["id"], state, reason);
        }
    }
    let reconciled = reconciled_tasks(tasks)?;
    let mut unresolved_requirements = BTreeSet::new();
    for task in tasks {
        super::peer_ledger::guard_requirement_links(meta, task, &projection["requirements"], true)?;
        // A result witness alone does not establish access to supporting text,
        // nor does an empty response prove a linked requirement was fulfilled.
        if !task["id"]
            .as_str()
            .is_some_and(|id| reconciled.contains(id))
            || task["resultSource"] != "revalidated-original"
            || task["resultTextStatus"] != "available"
            || task["resultText"].as_str().is_none_or(str::is_empty)
        {
            unresolved_requirements.extend(super::peer_ledger::requirement_ids(task)?);
        }
    }
    for todo in array(&projection["requirements"], "todos")? {
        // Supersession is a plan relationship, not an accepted instruction
        // deletion or independently proven semantic replacement.
        if todo["superseded"] == true {
            continue;
        }
        // The protected replacement, not the renderer's materialization of
        // it in a mutable plan, retires an explicitly superseded criterion.
        if criteria_review.as_ref().is_some_and(|review| {
            todo["id"]
                .as_str()
                .is_some_and(|id| review.retired_requirements.contains(id))
        }) {
            continue;
        }
        if criteria_review.as_ref().is_some_and(|review| {
            todo["id"]
                .as_str()
                .is_some_and(|id| review.requirements.contains_key(id))
        }) {
            // Explicit conditions, not mutable model status, govern these IDs.
            if todo["id"]
                .as_str()
                .is_some_and(|id| unresolved_requirements.contains(id))
            {
                push(
                    "requirement-link",
                    &todo["id"],
                    State::Blocked,
                    "linked-task-evidence-unresolved",
                );
            }
            continue;
        }
        let mut state = match todo["status"].as_str() {
            Some("completed") => State::Unverified,
            Some("pending") => State::NotAttempted,
            Some("in_progress" | "interrupted") => State::InProgress,
            Some("failed") => State::Failed,
            Some("blocked" | "cancelled") => State::Blocked,
            _ => return Err("mission_completion_invalid_todo_status".into()),
        };
        let reason = if state == State::Unverified
            && todo["id"]
                .as_str()
                .is_some_and(|id| unresolved_requirements.contains(id))
        {
            state = State::Blocked;
            "linked-task-evidence-unresolved"
        } else {
            "durable-plan-status-not-semantic-proof"
        };
        push("requirement", &todo["id"], state, reason);
    }
    for task in tasks {
        let mut state = match task["status"].as_str() {
            Some("completed") => State::Unverified,
            Some("waiting" | "queued") => State::NotAttempted,
            Some("running") => State::InProgress,
            Some("failed") => State::Failed,
            Some("blocked" | "cancelled") => State::Blocked,
            _ => return Err("mission_completion_invalid_task_status".into()),
        };
        if !dependencies_reconciled(task, &reconciled)
            || (task["status"] == "completed" && !has_original_result(task))
        {
            state = State::Blocked;
        }
        push(
            "task",
            &task["id"],
            state,
            "dependency-and-original-evidence-review",
        );
    }
    for id in array(projection, "unattributedTaskIds")? {
        push(
            "unattributed-task",
            id,
            State::Blocked,
            "execution-attribution-unavailable",
        );
    }
    let file_root = if array(projection, "toolEffects")?
        .iter()
        .any(|effect| effect["effect"] == "reconciled")
    {
        registry.and_then(|registry| {
            super::project::freshness::completion_root(
                registry,
                &Originals {
                    meta: meta.clone(),
                    messages: vec![],
                    tasks: vec![],
                    session_ids: Default::default(),
                },
            )
        })
    } else {
        None
    };
    let mut reconciled_effects = Vec::new();
    let mut effect_ids = BTreeSet::new();
    for (key, kind) in [
        ("toolEffects", "native-effect"),
        ("unattributedToolEffects", "unattributed-effect"),
    ] {
        for effect in array(projection, key)? {
            if !effect_ids.insert(
                effect["id"]
                    .as_str()
                    .ok_or("mission_completion_invalid_effect_id")?,
            ) {
                return Err("mission_completion_duplicate_effect".into());
            }
            let proof = if key == "toolEffects" {
                super::custom_tools::execution::native_file::review_effect(
                    meta,
                    effect,
                    file_root.as_deref(),
                )?
            } else {
                None
            };
            let independently_reconciled = proof.is_some();
            reconciled_effects.extend(proof);
            let state = if independently_reconciled {
                State::Verified
            } else if matches!(
                effect["effect"].as_str(),
                Some("possible" | "unknown" | "reconciled")
            ) {
                State::Uncertain
            } else {
                match effect["state"].as_str() {
                    Some("awaiting-approval" | "approved") => State::Blocked,
                    Some("running") => State::InProgress,
                    Some("failed" | "timed-out" | "interrupted") => State::Failed,
                    Some("denied" | "cancelled") => State::Blocked,
                    Some("succeeded") => State::Unverified,
                    _ => return Err("mission_completion_invalid_effect_status".into()),
                }
            };
            push(
                kind,
                &effect["id"],
                state,
                if independently_reconciled {
                    "native-filesystem-effect-independently-observed"
                } else {
                    "native-outcome-not-semantic-proof"
                },
            );
        }
    }
    // Include unresolved SDK approvals, including legacy history that
    // cannot safely be attributed to the current mission.
    for message in messages {
        if message["role"] != "assistant" {
            continue;
        }
        if let Some(parts) = message["parts"].as_array() {
            for (index, part) in parts.iter().enumerate() {
                if part["state"] == "approval-requested" {
                    push(
                        "approval",
                        &json!(format!(
                            "{}:{index}",
                            message["id"].as_str().unwrap_or("unknown")
                        )),
                        State::Blocked,
                        "approval-pending",
                    );
                }
            }
        }
    }
    // Never upgrade a stopped/exhausted run into a positive completion merely
    // because some artifact already exists.
    if criteria_review.is_some() && run["budget"]["phase"] != "complete" {
        push(
            "terminal",
            &json!("budget"),
            State::Unverified,
            "run-budget-not-complete",
        );
    }
    let outcome = match aggregate {
        State::Verified => "verified",
        State::Unverified => "unverified",
        State::NotAttempted | State::InProgress => "unfinished",
        State::Failed => "failed",
        State::Blocked => "blocked",
        State::Uncertain => "uncertain-external-outcome",
    };
    let verification = criteria_review
        .map(|review| review.proof)
        .or_else(|| contract.map(|(_, proof)| proof));
    Ok(json!({
        "sessionId": meta["id"],
        "execution": projection["execution"],
        "endedAt": meta["run"]["endedAt"],
        "transcriptRevision": transcript["revision"],
        "requirementRevision": projection["requirements"]["revision"],
        "peerRevision": projection["peerRevision"],
        "sourceDigest": hash(&json!({"meta": meta, "projection": projection, "transcript": transcript,
            "verification": verification, "reconciledEffects":reconciled_effects}))?,
        "outcome": outcome,
        "obligations": rows,
        "decisions": decisions,
        "reconciledEffects":reconciled_effects,
        "verification": verification,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(original: &str, answer: &str) -> (Value, Value, Value) {
        let original =
            json!({"id":"request","role":"user","parts":[{"type":"text","text":original}]});
        let mission_id = "11111111-1111-4111-8111-111111111111";
        let meta = json!({"id":"chat","updatedAt":2,"mission":{"id":mission_id,"revision":1,"generation":1,"runStarts":[1],"instructionIds":["request"]},"missionHistory":[],"run":{"missionId":mission_id,"missionRevision":1,"executionGeneration":1,"startedAt":1,"state":"completed","endedAt":2,"budget":{"phase":"complete"}}});
        let transcript = json!({"revision":2,"messages":[original,{"id":"answer","role":"assistant",
            "parts":[{"type":"step-start"},{"type":"text","text":answer}],
            "metadata":{"clackAnswer":{"state":"complete"}}}]});
        let projection = json!({"sessionId":"chat","transcriptRevision":2,"execution":{"missionId":mission_id,"missionRevision":1,"executionGeneration":1,"startedAt":1},
            "instructions":[{"revision":1,"original":original}],"requirements":{"revision":0,"todos":[]},
            "peerRevision":0,"tasks":[],"unattributedTaskIds":[],"toolEffects":[],"unattributedToolEffects":[]});
        (meta, projection, transcript)
    }

    #[test]
    fn artifact_contract_rechecks_real_bytes_and_never_uses_an_unbound_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let registry = WorkspaceRegistry::default();
        registry.authorize(dir.path()).unwrap();
        let file = dir.path().join("result.txt");
        std::fs::write(&file, "observed result").unwrap();
        let expected = super::super::digest(b"observed result");
        let contract =
            json!({"clackAcceptance":1,"artifactPath":"result.txt","artifactSha256":expected});
        let (mut meta, packet, transcript) = fixture(&contract.to_string(), "Done");
        let root = crate::modules::fs::to_canon(dir.path());
        let workspace_id = format!(
            "local:{}",
            if cfg!(windows) {
                root.to_lowercase()
            } else {
                root.clone()
            }
        );
        meta["profile"] =
            json!({"workspaceId":workspace_id,"workspaceRoot":root,"agentId":"coder"});
        meta["run"]["workspaceId"] = json!(workspace_id);
        meta["run"]["workspaceRoot"] = json!(root);
        let review = |meta: &Value, registry: &WorkspaceRegistry| {
            assess_with_registry(meta, &packet, &transcript, Some(registry)).unwrap()
        };
        let verified = review(&meta, &registry);
        assert_eq!(verified["outcome"], "verified", "{verified}");
        assert_eq!(verified["verification"]["kind"], "artifact-digest-v1");
        assert_eq!(verified["verification"]["observedSha256"], expected);
        assert!(!verified.to_string().contains("observed result"));
        assert_eq!(verified, review(&meta, &registry));
        assert_eq!(
            review(&meta, &WorkspaceRegistry::default())["outcome"],
            "blocked"
        );
        let mut foreign = meta.clone();
        foreign["run"]["checkoutRoot"] = json!("elsewhere");
        assert_eq!(review(&foreign, &registry)["outcome"], "blocked");
        let mut unrelated = packet.clone();
        unrelated["requirements"]["todos"] = json!([{"id":"other","status":"completed"}]);
        assert_eq!(
            assess_with_registry(&meta, &unrelated, &transcript, Some(&registry)).unwrap()
                ["outcome"],
            "unverified"
        );
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
        std::fs::write(&file, "changed result!").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
        let changed = review(&meta, &registry);
        assert_eq!(changed["outcome"], "failed");
        assert_ne!(verified["sourceDigest"], changed["sourceDigest"]);
        std::fs::remove_file(&file).unwrap();
        assert_eq!(review(&meta, &registry)["outcome"], "blocked");

        for path in ["../outside.txt", ".env", "result.txt"] {
            std::fs::write(&file, "-----BEGIN synthetic sensitive marker").unwrap();
            let contract = json!({"clackAcceptance":1,"artifactPath":path,"artifactSha256":super::super::digest(b"-----BEGIN synthetic sensitive marker")});
            let (_, packet, transcript) = fixture(&contract.to_string(), "Done");
            let denied =
                assess_with_registry(&meta, &packet, &transcript, Some(&registry)).unwrap();
            assert_ne!(denied["outcome"], "verified", "{path}: {denied}");
            assert!(!denied.to_string().contains("synthetic sensitive marker"));
        }
    }

    #[test]
    fn terminal_receipt_requires_matching_revision_and_commit_acknowledgement() {
        let (meta, packet, transcript) =
            fixture(r#"{"clackAcceptance":1,"responseEquals":"OK"}"#, "OK");
        let mut writes = 0;
        let report = commit_review(&meta, &packet, &transcript, 2, None, || {
            writes += 1;
            Ok(())
        })
        .unwrap()
        .unwrap();
        assert_eq!(report["outcome"], "verified");
        assert_eq!(writes, 1);
        assert!(commit_review(&meta, &packet, &transcript, 1, None, || {
            writes += 1;
            Ok(())
        })
        .unwrap()
        .is_none());
        assert_eq!(writes, 2);
        assert!(commit_review(&meta, &packet, &transcript, 2, None, || {
            Err("simulated uncertain write".into())
        })
        .is_err());
    }

    #[test]
    fn stale_execution_and_missing_original_cannot_verify() {
        let (meta, mut packet, mut transcript) =
            fixture(r#"{"clackAcceptance":1,"responseEquals":"OK"}"#, "OK");
        packet["execution"]["executionGeneration"] = json!(2);
        assert!(assess(&meta, &packet, &transcript).is_err());
        packet["execution"]["executionGeneration"] = json!(1);
        transcript["revision"] = json!(3);
        assert!(assess(&meta, &packet, &transcript).is_err());
        transcript["revision"] = json!(2);
        transcript["messages"][0]["parts"][0]["text"] = json!("foreign original");
        assert!(assess(&meta, &packet, &transcript).is_err());
    }

    #[test]
    fn terminal_review_cannot_authorize_other_metadata_mutations() {
        let (ended, _, _) = fixture("Build the app", "Done");
        let mut prior = ended.clone();
        prior["run"]["state"] = json!("running");
        prior["run"].as_object_mut().unwrap().remove("endedAt");
        prior["updatedAt"] = json!(1);
        assert!(terminal_transition(&prior, &ended));
        let mut changed = ended.clone();
        changed["run"]["executionGeneration"] = json!(2);
        assert!(!terminal_transition(&prior, &changed));
        changed = ended.clone();
        changed["run"]["budget"]["phase"] = json!("failed");
        assert!(!terminal_transition(&prior, &changed));
        assert!(!terminal_transition(&ended, &ended));
    }

    #[test]
    fn a_model_stop_and_completed_todo_are_not_semantic_proof() {
        let (meta, mut packet, transcript) = fixture("Build the app", "Everything is done");
        packet["requirements"]["todos"] = json!([{"id":"build","status":"completed"}]);
        let report = assess(&meta, &packet, &transcript).unwrap();
        assert_eq!(report["outcome"], "unverified");
        assert_eq!(report["obligations"][1]["state"], "attempted-unverified");
        packet["requirements"]["todos"][0]["status"] = json!("pending");
        assert_eq!(
            assess(&meta, &packet, &transcript).unwrap()["outcome"],
            "unfinished"
        );
    }

    #[test]
    fn missing_dependencies_missing_originals_approval_and_uncertain_effects_block() {
        let (meta, mut packet, mut transcript) = fixture("Build the app", "Done");
        packet["tasks"] = json!([{"id":"child","status":"completed","dependsOn":["missing"],"resultSource":"revalidated-original"}]);
        assert_eq!(
            assess(&meta, &packet, &transcript).unwrap()["outcome"],
            "blocked"
        );
        packet["tasks"] = json!([]);
        packet["instructions"][0]["original"] = Value::Null;
        assert_eq!(
            assess(&meta, &packet, &transcript).unwrap()["outcome"],
            "blocked"
        );
        packet["instructions"][0]["original"] = transcript["messages"][0].clone();
        transcript["messages"][1]["parts"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"tool-write_file","state":"approval-requested"}));
        assert_eq!(
            assess(&meta, &packet, &transcript).unwrap()["outcome"],
            "blocked"
        );
        packet["unattributedToolEffects"] =
            json!([{"id":"prior","state":"interrupted","effect":"unknown"}]);
        assert_eq!(
            assess(&meta, &packet, &transcript).unwrap()["outcome"],
            "uncertain-external-outcome"
        );
    }

    #[test]
    fn dependency_closure_requires_every_transitive_original_and_rejects_cycles() {
        let (meta, mut packet, transcript) = fixture("Build the app", "Done");
        packet["tasks"] = json!([
            {"id":"leaf","status":"completed","dependsOn":["middle"],"resultSource":"revalidated-original"},
            {"id":"middle","status":"completed","dependsOn":["root"],"resultSource":"revalidated-original"},
            {"id":"root","status":"completed","resultSource":"revalidated-original"}
        ]);
        let review = |packet: &Value| assess(&meta, packet, &transcript).unwrap();
        let task_state = |report: &Value, id: &str| {
            report["obligations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["kind"] == "task" && row["id"] == id)
                .unwrap()["state"]
                .clone()
        };
        let valid = review(&packet);
        assert_eq!(valid["outcome"], "unverified");
        assert_eq!(task_state(&valid, "leaf"), "attempted-unverified");
        packet["tasks"][2]["dependsOn"] = json!(["foreign"]);
        let blocked = review(&packet);
        for id in ["root", "middle", "leaf"] {
            assert_eq!(task_state(&blocked, id), "blocked", "{id}");
        }
        packet["tasks"][2]["dependsOn"] = json!(["leaf"]);
        let cyclic = review(&packet);
        assert_eq!(cyclic["outcome"], "blocked");
        for id in ["root", "middle", "leaf"] {
            assert_eq!(task_state(&cyclic, id), "blocked", "{id}");
        }
        packet["tasks"][2]["dependsOn"] = json!("invalid");
        assert_eq!(review(&packet)["outcome"], "blocked");
        packet["tasks"][2]["dependsOn"] = json!([]);
        packet["tasks"][2]["resultSource"] = json!("source-missing");
        assert_eq!(task_state(&review(&packet), "leaf"), "blocked");
    }

    #[test]
    fn only_a_whole_explicit_exact_response_contract_can_verify() {
        let (meta, mut packet, mut transcript) =
            fixture(r#"{"clackAcceptance":1,"responseEquals":"OK"}"#, "OK");
        let verified = assess(&meta, &packet, &transcript).unwrap();
        assert_eq!(verified["outcome"], "verified");
        assert_eq!(verified["verification"]["kind"], "exact-response-v1");
        assert_eq!(verified, assess(&meta, &packet, &transcript).unwrap());
        transcript["messages"][1]["parts"][1]["text"] = json!("OK but not exactly");
        let failed = assess(&meta, &packet, &transcript).unwrap();
        assert_eq!(failed["outcome"], "failed");
        assert_ne!(verified["sourceDigest"], failed["sourceDigest"]);
        transcript["messages"][1]["parts"][1]["text"] = json!("OK");
        packet["toolEffects"] = json!([{"id":"external","state":"succeeded","effect":"reported"}]);
        assert_eq!(
            assess(&meta, &packet, &transcript).unwrap()["outcome"],
            "unverified"
        );
        packet["toolEffects"] = json!([]);
        transcript["messages"][1]["metadata"]["clackAnswer"]["state"] = json!("incomplete");
        assert_eq!(
            assess(&meta, &packet, &transcript).unwrap()["outcome"],
            "unverified"
        );
        let (meta, packet, transcript) = fixture(
            r#"{"clackAcceptance":1,"responseEquals":"OK","extra":"Build app too"}"#,
            "OK",
        );
        assert_eq!(
            assess(&meta, &packet, &transcript).unwrap()["outcome"],
            "unverified"
        );
    }
}
