//! Explicit decision declarations are stored in the original protected
//! instruction, atomically with mission admission. No parallel decision store.
//! Neither user-role nor an extraction claim is authenticated human consent.
use super::{hash, mission, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeSet;

const MAX_DECISIONS: usize = 32;
const MAX_DECLARATION_CHARS: usize = 8192;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Declaration {
    clack_decision: u32,
    id: String,
    content: String,
    #[serde(default)]
    requirement_ids: Vec<String>,
    #[serde(default)]
    task_ids: Vec<String>,
    #[serde(default)]
    supersedes: Vec<String>,
    #[serde(default)]
    contradicts: Vec<String>,
}

fn valid_ref(id: &str) -> bool {
    !id.trim().is_empty() && id.encode_utf16().count() <= 128
}

fn valid_refs(ids: &[String]) -> bool {
    ids.len() <= 8
        && ids.iter().all(|id| valid_ref(id))
        && ids.iter().collect::<BTreeSet<_>>().len() == ids.len()
}

fn declaration(original: &Value) -> Result<Option<(Declaration, usize)>> {
    let Some(parts) = original["parts"].as_array() else {
        return Ok(None);
    };
    if original["role"] != "user" || parts.len() != 1 || parts[0]["type"] != "text" {
        return Ok(None);
    }
    let Some(text) = parts[0]["text"].as_str() else {
        return Ok(None);
    };
    if !text.trim_start().starts_with('{') {
        return Ok(None);
    }
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return Ok(None);
    };
    if value.get("clackDecision").is_none() {
        return Ok(None);
    }
    let chars = text.encode_utf16().count();
    // Deserialize the original text again, not a Value which could have
    // collapsed duplicate fields. No unknown authority/approval fields.
    let body: Declaration = serde_json::from_str(text).map_err(|_| "mission_decision_invalid")?;
    if chars > MAX_DECLARATION_CHARS
        || body.clack_decision != 1
        || !valid_ref(&body.id)
        || body.content.trim().is_empty()
        || body.content.encode_utf16().count() > 512
        || [
            &body.requirement_ids,
            &body.task_ids,
            &body.supersedes,
            &body.contradicts,
        ]
        .iter()
        .any(|ids| !valid_refs(ids))
    {
        return Err("mission_decision_invalid".into());
    }
    Ok(Some((body, chars)))
}

/// Every relationship points backward within this mission. Contradictions
/// stay explicit until a subsequent admitted declaration retires one side.
pub(super) fn reconstruct(meta: &Value, instructions: &[Value]) -> Result<Vec<Value>> {
    let mut records = Vec::new();
    let mut known = BTreeSet::new();
    let mut retired = BTreeSet::new();
    let mut edges = Vec::new();
    let mut chars = 0;
    for instruction in instructions {
        let original = &instruction["original"];
        let Some((body, size)) = declaration(original)? else {
            continue;
        };
        chars += size;
        if chars > MAX_DECLARATION_CHARS || records.len() >= MAX_DECISIONS {
            return Err("mission_decision_capacity".into());
        }
        if known.contains(&body.id)
            || body
                .supersedes
                .iter()
                .chain(&body.contradicts)
                .any(|id| !known.contains(id) || retired.contains(id))
            || body
                .supersedes
                .iter()
                .any(|id| body.contradicts.contains(id))
        {
            return Err("mission_decision_relationship_invalid".into());
        }
        let revision = instruction["revision"]
            .as_u64()
            .ok_or("mission_decision_revision_invalid")?;
        let execution = mission::admission_execution_at(meta, revision)?;
        retired.extend(body.supersedes.iter().cloned());
        edges.extend(
            body.contradicts
                .iter()
                .map(|id| (body.id.clone(), id.clone())),
        );
        known.insert(body.id.clone());
        records.push(json!({"id":body.id,"content":body.content,"instructionId":original["id"],
            "execution":execution,"sourceDigest":hash(original)?,"authority":"admitted-user-role",
            "acceptance":"not-attested","requirementIds":body.requirement_ids,"taskIds":body.task_ids,
            "supersedes":body.supersedes,"contradicts":body.contradicts}));
    }
    let conflicted: BTreeSet<_> = edges
        .iter()
        .filter(|(a, b)| !retired.contains(a) && !retired.contains(b))
        .flat_map(|(a, b)| [a.as_str(), b.as_str()])
        .collect();
    for record in &mut records {
        let id = record["id"].as_str().ok_or("mission_decision_invalid")?;
        record["state"] = json!(if retired.contains(id) {
            "superseded"
        } else if conflicted.contains(id) {
            "conflicted"
        } else {
            "active"
        });
    }
    Ok(records)
}

/// Declared links are references to *prior* native admissions, not
/// supporting proof or permissions. Unknown or foreign references remain
/// unresolved and cannot gain authority by a later model-created record.
pub(super) fn associate(
    meta: &Value,
    requirements: &Value,
    tasks: &[Value],
    records: &mut [Value],
) -> Result<()> {
    for record in records {
        let generation = record["execution"]["executionGeneration"]
            .as_u64()
            .unwrap_or(0);
        let prior = |execution: &Value| {
            execution["missionId"] == meta["mission"]["id"]
                && execution["executionGeneration"]
                    .as_u64()
                    .is_some_and(|first| first < generation)
        };
        let requirements_known = record["requirementIds"].as_array().is_some_and(|ids| {
            ids.iter().all(|id| {
                id.as_str().is_some_and(|id| {
                    let admission = &requirements["admissions"][id];
                    admission["instructionId"].is_string() && prior(&admission["execution"])
                })
            })
        });
        let mut tasks_known = true;
        for id in record["taskIds"]
            .as_array()
            .ok_or("mission_decision_invalid")?
        {
            let Some(task) = tasks.iter().find(|task| {
                task["id"] == *id
                    && task["sourceSessionId"] == meta["id"]
                    && prior(&task["sourceExecution"])
            }) else {
                tasks_known = false;
                continue;
            };
            tasks_known &=
                mission::retained_execution_instruction(meta, &task["sourceExecution"])?.is_some();
        }
        record["associationStatus"] = json!(if requirements_known && tasks_known {
            "resolved"
        } else {
            "unresolved"
        });
    }
    Ok(())
}
