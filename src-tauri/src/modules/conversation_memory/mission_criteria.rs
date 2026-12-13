//! Explicit acceptance criteria live in the protected instruction and extend
//! the existing native Todo projection. Model plan edits cannot replace them.
//! No additional persisted requirements store and no semantic inference.
use super::{hash, mission, project::freshness::safe_path, valid_hash, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;

const MAX_DECLARATION_CHARS: usize = 8192;
const MAX_REQUIREMENTS: usize = 16;
const MAX_CRITERIA: usize = 16;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Declaration {
    clack_acceptance: u32,
    #[serde(default)]
    workspace_id: Option<String>,
    requirements: Vec<Requirement>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Requirement {
    id: String,
    title: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    supersedes_ids: Vec<String>,
    criteria: Vec<Criterion>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Criterion {
    id: String,
    condition: Condition,
    #[serde(default)]
    required_task_ids: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum Condition {
    ArtifactExists {
        path: String,
    },
    ArtifactSha256 {
        path: String,
        sha256: String,
    },
    ArtifactTextEquals {
        path: String,
        text: String,
    },
    NativeCheck {
        command: String,
        expected_exit_code: i32,
    },
    HumanReview {
        description: String,
    },
}

fn text(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.encode_utf16().count() <= max
}

fn refs(values: &[String]) -> bool {
    values.len() <= 8
        && values.iter().all(|id| text(id, 128))
        && values.iter().collect::<BTreeSet<_>>().len() == values.len()
}

fn valid_condition(condition: &Condition) -> bool {
    match condition {
        Condition::ArtifactExists { path } => safe_path(path),
        Condition::ArtifactSha256 { path, sha256 } => safe_path(path) && valid_hash(sha256),
        Condition::ArtifactTextEquals {
            path,
            text: expected,
        } => safe_path(path) && !expected.is_empty() && expected.encode_utf16().count() <= 4096,
        Condition::NativeCheck { command, .. } => text(command, 240),
        Condition::HumanReview { description } => text(description, 512),
    }
}

fn declaration(original: &Value) -> Result<Option<(Declaration, usize)>> {
    let Some(parts) = original["parts"].as_array() else {
        return Ok(None);
    };
    if original["role"] != "user" || parts.len() != 1 || parts[0]["type"] != "text" {
        return Ok(None);
    }
    let Some(source) = parts[0]["text"].as_str() else {
        return Ok(None);
    };
    if !source.trim_start().starts_with('{') {
        return Ok(None);
    }
    let Ok(value) = serde_json::from_str::<Value>(source) else {
        return Ok(None);
    };
    if value["clackAcceptance"] != 2 {
        return Ok(None);
    }
    // Parse the original again to reject duplicate and unknown fields.
    let body: Declaration = serde_json::from_str(source).map_err(|_| "mission_criteria_invalid")?;
    let chars = source.encode_utf16().count();
    if chars > MAX_DECLARATION_CHARS
        || body.clack_acceptance != 2
        || body
            .workspace_id
            .as_deref()
            .is_some_and(|id| !text(id, 1024))
        || body.requirements.is_empty()
        || body.requirements.len() > MAX_REQUIREMENTS
    {
        return Err("mission_criteria_invalid".into());
    }
    Ok(Some((body, chars)))
}

/// A new criterion or replacement requirement needs another admitted
/// original. Older explicit definitions remain visible, even without Todos.
pub(super) fn reconstruct(meta: &Value, instructions: &[Value]) -> Result<Vec<Value>> {
    let mut records = Vec::new();
    let mut requirements = BTreeSet::new();
    let mut criteria = BTreeSet::new();
    let mut retired = BTreeSet::new();
    let mut chars = 0;
    for instruction in instructions {
        let original = &instruction["original"];
        let Some((body, size)) = declaration(original)? else {
            continue;
        };
        chars += size;
        if chars > MAX_DECLARATION_CHARS
            || records.len() + body.requirements.len() > MAX_REQUIREMENTS
        {
            return Err("mission_criteria_capacity".into());
        }
        let execution = mission::admission_execution_at(
            meta,
            instruction["revision"]
                .as_u64()
                .ok_or("mission_criteria_revision_invalid")?,
        )?;
        // Supersession references must precede the entire current admission,
        // not another item manufactured inside the same declaration.
        let prior = requirements.clone();
        let source_digest = hash(original)?;
        for requirement in body.requirements {
            if !text(&requirement.id, 128)
                || !requirements.insert(requirement.id.clone())
                || !text(&requirement.title, 160)
                || requirement
                    .description
                    .as_ref()
                    .is_some_and(|value| value.encode_utf16().count() > 512)
                || !refs(&requirement.supersedes_ids)
                || requirement
                    .supersedes_ids
                    .iter()
                    .any(|id| !prior.contains(id) || retired.contains(id))
                || requirement.criteria.is_empty()
                || requirement.criteria.len() > 8
            {
                return Err("mission_criteria_requirement_invalid".into());
            }
            for criterion in &requirement.criteria {
                if !text(&criterion.id, 128)
                    || !criteria.insert(criterion.id.clone())
                    || !valid_condition(&criterion.condition)
                    || !refs(&criterion.required_task_ids)
                {
                    return Err("mission_criterion_invalid".into());
                }
            }
            if criteria.len() > MAX_CRITERIA {
                return Err("mission_criteria_capacity".into());
            }
            retired.extend(requirement.supersedes_ids.iter().cloned());
            records.push(json!({"id":requirement.id,"title":requirement.title,"description":requirement.description,
                "supersedesIds":requirement.supersedes_ids,"criteria":requirement.criteria,
                "instructionId":original["id"],"execution":execution,"sourceDigest":source_digest,
                "workspaceId":body.workspace_id,"authority":"admitted-user-role","acceptance":"not-attested"}));
        }
    }
    for record in &mut records {
        record["state"] = json!(if retired
            .contains(record["id"].as_str().ok_or("mission_criteria_invalid")?)
        {
            "superseded"
        } else {
            "active"
        });
    }
    Ok(records)
}

/// If the explicit contract names a workspace, validate the original
/// admission's actual captured workspace. Later reads never infer historical
/// scope from a replacement run.
pub(super) fn guard_admission(meta: &Value, instructions: &[Value]) -> Result<()> {
    reconstruct(meta, instructions)?;
    if let Some((body, _)) = instructions
        .last()
        .map(|instruction| declaration(&instruction["original"]))
        .transpose()?
        .flatten()
    {
        if let Some(workspace) = body.workspace_id {
            let run = &meta["run"];
            if run["workspaceId"].as_str() != Some(&workspace)
                || run["checkoutId"].as_str().is_some_and(|id| id != workspace)
            {
                return Err("mission_criteria_workspace_mismatch".into());
            }
        }
    }
    Ok(())
}

/// Reuse native Todo identity/supersession authority. An explicitly declared
/// requirement cannot be weakened through the model's mutable plan status.
pub(super) fn guard_todos(records: &[Value], todos: &Value) -> Result<()> {
    let todos = todos.as_array().ok_or("mission_criteria_todos_invalid")?;
    for todo in todos {
        // Reserved projection metadata is derived only from protected originals.
        if todo.get("criteria").is_some() {
            return Err("mission_criteria_renderer_claim_denied".into());
        }
        let declared = records.iter().find(|record| record["id"] == todo["id"]);
        let supersedes = todo["supersedesIds"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        if let Some(record) = declared {
            if record["title"] != todo["title"]
                || record["description"] != todo["description"]
                || record["supersedesIds"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                    != supersedes
                || (todo["superseded"] == true && record["state"] != "superseded")
            {
                return Err("mission_criteria_todo_contradiction".into());
            }
        } else if supersedes
            .iter()
            .any(|id| records.iter().any(|record| record["id"] == *id))
        {
            return Err("mission_criteria_supersession_not_admitted".into());
        }
    }
    Ok(())
}

pub(super) fn associate(
    meta: &Value,
    todos: &Value,
    tasks: &[Value],
    records: &mut [Value],
) -> Result<()> {
    guard_todos(records, todos)?;
    let todos = todos.as_array().ok_or("mission_criteria_todos_invalid")?;
    for record in records {
        let id = record["id"].clone();
        let todo = todos.iter().find(|todo| todo["id"] == id);
        record["materialization"] = json!(match todo {
            None => "todo-unrecorded",
            Some(todo) if record["state"] == "superseded" && todo["superseded"] != true =>
                "todo-supersession-pending",
            Some(_) => "todo-recorded",
        });
        let generation = record["execution"]["executionGeneration"]
            .as_u64()
            .ok_or("mission_criteria_revision_invalid")?;
        for criterion in record["criteria"]
            .as_array_mut()
            .ok_or("mission_criteria_invalid")?
        {
            let mut resolved = true;
            for task_id in criterion["requiredTaskIds"]
                .as_array()
                .ok_or("mission_criterion_invalid")?
            {
                let Some(task) = tasks.iter().find(|task| {
                    task["id"] == *task_id
                        && task["sourceSessionId"] == meta["id"]
                        && task["sourceExecution"]["missionId"] == meta["mission"]["id"]
                        && task["sourceExecution"]["executionGeneration"]
                            .as_u64()
                            .is_some_and(|first| first < generation)
                        && task["requirementIds"]
                            .as_array()
                            .is_some_and(|ids| ids.contains(&id))
                }) else {
                    resolved = false;
                    continue;
                };
                resolved &=
                    mission::retained_execution_instruction(meta, &task["sourceExecution"])?
                        .is_some();
            }
            criterion["taskAssociationStatus"] =
                json!(if resolved { "resolved" } else { "unresolved" });
        }
    }
    Ok(())
}
