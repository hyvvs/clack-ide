//! Explicit decision declarations are stored in the original protected
//! instruction, atomically with mission admission. No parallel decision store.
//! Neither user-role nor an extraction claim is authenticated human consent.
use super::{hash, mission, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

const MAX_DECISIONS: usize = 32;
const MAX_DECLARATION_CHARS: usize = 8192;
// At most 128 historical missions plus the current mission.
const MAX_ATTESTATIONS: usize = MAX_DECISIONS * 129;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Confirmation {
    kind: String,
    session_id: String,
    decision_id: String,
    instruction_id: String,
    source_digest: String,
    confirmation_execution: Value,
    confirmed_at: u64,
}

/// Confirmation of a statement is distinct from authorization to execute it,
/// identity authentication, and proof that its intended outcome was achieved.
pub(super) fn apply_attestations(
    meta: &Value,
    transcript: &Value,
    records: &mut [Value],
) -> Result<()> {
    let Some(raw) = transcript.get("decisionAttestations") else {
        return Ok(());
    };
    let receipts = raw
        .as_array()
        .ok_or("mission_decision_confirmation_invalid")?;
    if receipts.len() > MAX_ATTESTATIONS {
        return Err("mission_decision_confirmation_capacity".into());
    }
    let messages = transcript["messages"]
        .as_array()
        .ok_or("mission_decision_confirmation_invalid")?;
    let mut ids = BTreeSet::new();
    let mut per_mission = BTreeMap::new();
    for receipt in receipts {
        let c: Confirmation = serde_json::from_value(receipt.clone())
            .map_err(|_| "mission_decision_confirmation_invalid")?;
        if c.kind != "native-decision-confirmation-v1"
            || meta["id"].as_str() != Some(&c.session_id)
            || !valid_ref(&c.decision_id)
            || super::valid_id(&c.instruction_id).is_err()
            || !super::valid_hash(&c.source_digest)
            || !ids.insert(c.instruction_id.clone())
            || c.confirmed_at > 9_007_199_254_740_991
            || c.confirmation_execution["startedAt"]
                .as_u64()
                .is_none_or(|start| start > c.confirmed_at)
            || !mission::instruction_admitted_at(
                meta,
                &c.instruction_id,
                &c.confirmation_execution,
            )?
        {
            return Err("mission_decision_confirmation_invalid".into());
        }
        let mission_id = c.confirmation_execution["missionId"]
            .as_str()
            .ok_or("mission_decision_confirmation_invalid")?;
        let count = per_mission.entry(mission_id.to_owned()).or_insert(0);
        *count += 1;
        if *count > MAX_DECISIONS {
            return Err("mission_decision_confirmation_capacity".into());
        }
        let original = messages
            .iter()
            .find(|message| message["id"].as_str() == Some(&c.instruction_id))
            .ok_or("mission_decision_confirmation_original_missing")?;
        if hash(original)? != c.source_digest
            || declaration(original)?.is_none_or(|(body, _)| body.id != c.decision_id)
        {
            return Err("mission_decision_confirmation_original_changed".into());
        }
        // Historical confirmations remain durable but do not grant any current
        // mission authority or enter the current model context.
        if meta["mission"]["id"].as_str() != Some(mission_id) {
            continue;
        }
        let record = records
            .iter_mut()
            .find(|record| record["instructionId"].as_str() == Some(&c.instruction_id))
            .ok_or("mission_decision_confirmation_original_missing")?;
        if record["id"].as_str() != Some(&c.decision_id)
            || record["sourceDigest"].as_str() != Some(&c.source_digest)
        {
            return Err("mission_decision_confirmation_original_changed".into());
        }
        record["acceptance"] = json!("native-user-confirmed");
        record["confirmation"] = receipt.clone();
    }
    Ok(())
}

#[derive(Debug, PartialEq)]
pub(super) struct ConfirmationCapture {
    pub(super) meta: Value,
    pub(super) transcript_revision: u64,
    pub(super) decision: Value,
    pub(super) original: Value,
}

pub(super) fn capture(
    meta: &Value,
    transcript: &Value,
    mission_id: &str,
    decision_id: &str,
    source_digest: &str,
) -> Result<ConfirmationCapture> {
    if meta["mission"]["id"].as_str() != Some(mission_id)
        || meta["run"]["state"] != "completed"
        || !meta["run"]["peerTaskId"].is_null()
    {
        return Err("mission_decision_confirmation_owner_changed".into());
    }
    let instructions = mission::reconstruction_instructions(meta, &transcript["messages"])?;
    let mut records = reconstruct(meta, &instructions)?;
    apply_attestations(meta, transcript, &mut records)?;
    let decision = records
        .into_iter()
        .find(|record| {
            record["id"].as_str() == Some(decision_id)
                && record["sourceDigest"].as_str() == Some(source_digest)
                && record["state"] == "active"
                && record["acceptance"] == "not-attested"
        })
        .ok_or("mission_decision_confirmation_unavailable")?;
    let original = instructions
        .iter()
        .map(|instruction| &instruction["original"])
        .find(|original| original["id"] == decision["instructionId"])
        .ok_or("mission_decision_confirmation_original_missing")?
        .clone();
    Ok(ConfirmationCapture {
        meta: meta.clone(),
        transcript_revision: transcript["revision"]
            .as_u64()
            .ok_or("mission_decision_confirmation_invalid")?,
        decision,
        original,
    })
}

pub(super) fn confirmed_receipt(capture: &ConfirmationCapture, confirmed_at: u64) -> Value {
    let run = &capture.meta["run"];
    json!({"kind":"native-decision-confirmation-v1","sessionId":capture.meta["id"],
        "decisionId":capture.decision["id"],"instructionId":capture.decision["instructionId"],
        "sourceDigest":capture.decision["sourceDigest"],"confirmedAt":confirmed_at,
        "confirmationExecution":{"missionId":run["missionId"],"missionRevision":run["missionRevision"],
            "executionGeneration":run["executionGeneration"],"startedAt":run["startedAt"]}})
}

fn with_confirmation_source<T>(
    app: &tauri::AppHandle,
    session_id: &str,
    work: impl FnOnce(&super::session_file::SessionFile, &std::path::Path) -> Result<T>,
) -> Result<T> {
    use tauri::Manager;
    super::valid_id(session_id)?;
    let state = app.state::<super::MemoryState>();
    let _metadata = state.metadata.lock().map_err(|e| e.to_string())?;
    super::reconcile_session_startup(app, &state)?;
    let lock = state.owner(session_id)?;
    let _owner = lock.lock().map_err(|e| e.to_string())?;
    let (root, _) = super::paths(app)?;
    if super::read_manifest(&root, session_id)?.is_some_and(|manifest| manifest.deleted) {
        return Err("memory_session_deleted".into());
    }
    work(&state.sessions, &super::session_path(app)?)
}

/// The renderer selects an existing immutable statement, never supplies its
/// text, an approval flag, or a receipt. No model/tool execution is dispatched.
#[tauri::command]
pub async fn conversation_mission_confirm_decision(
    app: tauri::AppHandle,
    session_id: String,
    mission_id: String,
    decision_id: String,
    source_digest: String,
) -> Result<()> {
    use tauri::Emitter;
    use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};
    static DIALOG: std::sync::Mutex<()> = std::sync::Mutex::new(());
    super::blocking(move || {
        let _dialog = DIALOG.try_lock().map_err(|_| "mission_decision_confirmation_busy")?;
        let captured = with_confirmation_source(&app, &session_id, |store, path| {
            store.capture_decision_confirmation(path, &session_id, &mission_id, &decision_id, &source_digest)
        })?;
        // Do not hold session/metadata locks while waiting for the local user.
        // Debug escaping keeps embedded controls in the source visibly quoted.
        let text = captured.original["parts"][0]["text"].as_str()
            .ok_or("mission_decision_confirmation_original_missing")?;
        let confirmed = app.dialog().message(format!(
            "Confirm this exact admitted decision?\nSession: {session_id:?}\nMission: {mission_id}\nAdmission revision: {}\n\n{text:?}\n\nThis records local user confirmation of the statement only. It does not grant tool permissions, confirm anyone's identity, resolve other decisions, or verify completed work.",
            captured.decision["execution"]["missionRevision"]
        )).title("Clack mission decision confirmation")
            .buttons(MessageDialogButtons::OkCancel).blocking_show();
        if !confirmed {
            return Err("mission_decision_confirmation_declined".into());
        }
        with_confirmation_source(&app, &session_id, |store, path| {
            store.confirm_decision(path, &captured, super::now())
        })?;
        let _ = app.emit("clack:conversation-memory", &session_id);
        Ok(())
    }).await
}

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
