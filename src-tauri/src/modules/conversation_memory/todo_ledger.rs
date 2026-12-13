//! Native ownership of the existing Todo JSON file. The renderer supplies the
//! exact revision it reconciled and the run identity that authorized the work.
use super::{atomic_write, valid_id, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::{collections::BTreeSet, fs, path::Path, sync::Mutex};

const MAX_SAFE: u64 = 9_007_199_254_740_991;

pub(super) struct Scope<'a> {
    pub session: &'a str,
    pub mission: Option<&'a str>,
}

impl<'a> Scope<'a> {
    pub(super) fn parse(key: &'a str) -> Result<Option<Self>> {
        let scope = if let Some(session) = key.strip_prefix("todos:") {
            Self {
                session,
                mission: None,
            }
        } else if let Some(rest) = key.strip_prefix("mission-todos:") {
            let (session, mission) = rest.rsplit_once(':').ok_or("todo_scope_invalid")?;
            if !super::mission::uuid_identity(mission) {
                return Err("todo_scope_invalid".into());
            }
            Self {
                session,
                mission: Some(mission),
            }
        } else {
            return Ok(None);
        };
        valid_id(scope.session)?;
        Ok(Some(scope))
    }

    fn key(&self) -> String {
        match self.mission {
            Some(mission) => format!("mission-todos:{}:{mission}", self.session),
            None => format!("todos:{}", self.session),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Expected {
    revision: u64,
    run_started_at: u64,
    execution_generation: Option<u64>,
    agent_id: String,
    workspace_id: Option<String>,
}

pub(super) fn guard_owner(meta: &Value, scope: &Scope<'_>, expected: &Expected) -> Result<()> {
    let run = &meta["run"];
    if meta["id"].as_str() != Some(scope.session)
        || meta["mission"]["id"].as_str() != scope.mission
        || run["missionId"].as_str() != scope.mission
        || run["state"] != "running"
        || run["startedAt"].as_u64() != Some(expected.run_started_at)
        || run["executionGeneration"].as_u64() != expected.execution_generation
        || scope.mission.is_some() != expected.execution_generation.is_some()
        || run["agentId"]
            .as_str()
            .or_else(|| meta["profile"]["agentId"].as_str())
            != Some(expected.agent_id.as_str())
        || run["checkoutId"]
            .as_str()
            .or_else(|| run["workspaceId"].as_str())
            .or_else(|| meta["profile"]["workspaceId"].as_str())
            != expected.workspace_id.as_deref()
    {
        return Err("todo_execution_owner_stale".into());
    }
    Ok(())
}

#[derive(Debug, Serialize, PartialEq)]
pub(super) struct Snapshot {
    revision: u64,
    todos: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    admissions: Option<Map<String, Value>>,
}

// No plugin cache is shared with the renderer. The same file and keys remain
// readable after upgrade; revisions are metadata in that file, not a second
// ledger. A failed replacement requires native durability reconciliation before
// subsequent observations or publications.
#[derive(Default)]
pub(super) struct TodoFile(Mutex<bool>);

fn read(path: &Path) -> Result<Map<String, Value>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| "todo_ledger_corrupt".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(error) => Err(format!("todo_ledger_unavailable: {error}")),
    }
}

fn snapshot(file: &Map<String, Value>, scope: &Scope<'_>) -> Result<Snapshot> {
    let key = scope.key();
    let revision = match file.get(&format!("revision:{key}")) {
        None => 0,
        Some(value) => {
            if !file.contains_key(&key) {
                return Err("todo_revision_snapshot_missing".into());
            }
            value
                .as_u64()
                .filter(|v| *v > 0 && *v <= MAX_SAFE)
                .ok_or("todo_revision_invalid")?
        }
    };
    let todos = file.get(&key).cloned().unwrap_or(json!([]));
    validate(&todos, scope)?;
    let admissions = file.get(&format!("admissions:{key}"));
    if admissions.is_some() && revision == 0 {
        return Err("todo_admissions_invalid".into());
    }
    validate_admissions(&todos, admissions, scope.mission)?;
    Ok(Snapshot {
        revision,
        todos,
        admissions: admissions.and_then(Value::as_object).cloned(),
    })
}

// Every new native publication carries an exact admission map in the same
// atomic file. A missing map denotes pre-upgrade history, not current origin.
fn validate_admissions(
    todos: &Value,
    admissions: Option<&Value>,
    mission: Option<&str>,
) -> Result<()> {
    let Some(admissions) = admissions else {
        return Ok(());
    };
    let map = admissions.as_object().ok_or("todo_admissions_invalid")?;
    let items = todos.as_array().ok_or("todo_ledger_invalid")?;
    if mission.is_none()
        || map.len() != items.len()
        || items
            .iter()
            .any(|item| !item["id"].as_str().is_some_and(|id| map.contains_key(id)))
    {
        return Err("todo_admissions_invalid".into());
    }
    for source in map.values().filter(|source| !source.is_null()) {
        let execution = &source["execution"];
        if source.as_object().is_none_or(|obj| obj.len() != 2)
            || execution.as_object().is_none_or(|obj| obj.len() != 4)
            || execution["missionId"].as_str() != mission
            || !["missionRevision", "executionGeneration"]
                .iter()
                .all(|key| {
                    execution[*key]
                        .as_u64()
                        .is_some_and(|v| v > 0 && v <= MAX_SAFE)
                })
            || !number(&execution["startedAt"])
            || !source.get("instructionId").is_some_and(|id| {
                id.is_null() || id.as_str().is_some_and(|id| valid_id(id).is_ok())
            })
        {
            return Err("todo_admissions_invalid".into());
        }
    }
    Ok(())
}

pub(super) fn guard_admission_lineage(meta: &Value, todos: &Value) -> Result<()> {
    let admissions = todos.get("admissions");
    validate_admissions(&todos["todos"], admissions, meta["mission"]["id"].as_str())?;
    if let Some(map) = admissions.and_then(Value::as_object) {
        for source in map.values().filter(|source| !source.is_null()) {
            let execution = &source["execution"];
            if !super::mission::accepts_execution(meta, execution)?
                || super::mission::retained_execution_instruction(meta, execution)?.as_deref()
                    != source["instructionId"].as_str()
            {
                return Err("todo_admission_lineage_invalid".into());
            }
        }
    }
    Ok(())
}

fn persist(path: &Path, file: &Map<String, Value>) -> Result<()> {
    atomic_write(path, &serde_json::to_vec(file).map_err(|e| e.to_string())?)
}

impl TodoFile {
    pub(super) fn get(&self, path: &Path, scope: &Scope<'_>) -> Result<Snapshot> {
        self.get_with(path, scope, persist)
    }

    fn get_with(
        &self,
        path: &Path,
        scope: &Scope<'_>,
        recover: impl FnOnce(&Path, &Map<String, Value>) -> Result<()>,
    ) -> Result<Snapshot> {
        let mut uncertain = self.0.lock().map_err(|e| e.to_string())?;
        let file = read(path)?;
        if *uncertain {
            recover(path, &file)?;
            *uncertain = false;
        }
        snapshot(&file, scope)
    }

    #[cfg(test)]
    pub(super) fn compare(
        &self,
        path: &Path,
        scope: &Scope<'_>,
        expected: &Expected,
        todos: Value,
    ) -> Result<()> {
        self.compare_with(path, scope, expected, todos, None, atomic_write)
    }

    pub(super) fn compare_owned(
        &self,
        path: &Path,
        scope: &Scope<'_>,
        expected: &Expected,
        todos: Value,
        meta: &Value,
    ) -> Result<()> {
        guard_owner(meta, scope, expected)?;
        self.compare_with(path, scope, expected, todos, Some(meta), atomic_write)
    }

    fn compare_with(
        &self,
        path: &Path,
        scope: &Scope<'_>,
        expected: &Expected,
        todos: Value,
        meta: Option<&Value>,
        write: impl FnOnce(&Path, &[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut uncertain = self.0.lock().map_err(|e| e.to_string())?;
        let mut file = read(path)?;
        if *uncertain {
            persist(path, &file)?;
            *uncertain = false;
        }
        let prior = snapshot(&file, scope)?;
        if prior.revision != expected.revision {
            return Err("todo_ledger_stale: reload before replacing accepted requirements".into());
        }
        validate(&todos, scope)?;
        guard_requirements(&prior.todos, &todos, expected)?;
        let revision = prior
            .revision
            .checked_add(1)
            .filter(|v| *v <= MAX_SAFE)
            .ok_or("todo_revision_exhausted")?;
        let key = scope.key();
        if let Some(meta) = meta.filter(|_| scope.mission.is_some()) {
            guard_admission_lineage(
                meta,
                &serde_json::to_value(&prior).map_err(|e| e.to_string())?,
            )?;
            let run = &meta["run"];
            let execution = json!({"missionId":run["missionId"],"missionRevision":run["missionRevision"],
                "executionGeneration":run["executionGeneration"],"startedAt":run["startedAt"]});
            if !super::mission::accepts_execution(meta, &execution)? {
                return Err("todo_admission_lineage_invalid".into());
            }
            let source = json!({"instructionId":super::mission::retained_execution_instruction(meta, &execution)?, "execution":execution});
            let mut admissions = prior.admissions.unwrap_or_else(|| {
                prior
                    .todos
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|item| (item["id"].as_str().unwrap().to_owned(), Value::Null))
                    .collect()
            });
            for item in todos.as_array().unwrap() {
                admissions
                    .entry(item["id"].as_str().unwrap().to_owned())
                    .or_insert_with(|| source.clone());
            }
            let admissions = Value::Object(admissions);
            validate_admissions(&todos, Some(&admissions), scope.mission)?;
            file.insert(format!("admissions:{key}"), admissions);
        }
        file.insert(format!("revision:{key}"), revision.into());
        file.insert(key, todos);
        let bytes = serde_json::to_vec(&file).map_err(|e| e.to_string())?;
        *uncertain = true;
        write(path, &bytes)?;
        *uncertain = false;
        Ok(())
    }

    // Called only after committed session removal and native tombstone.
    pub(super) fn delete(&self, path: &Path, scope: &Scope<'_>) -> Result<()> {
        self.delete_with(path, scope, persist)
    }

    fn delete_with(
        &self,
        path: &Path,
        scope: &Scope<'_>,
        write: impl FnOnce(&Path, &Map<String, Value>) -> Result<()>,
    ) -> Result<()> {
        let mut uncertain = self.0.lock().map_err(|e| e.to_string())?;
        let mut file = read(path)?;
        let key = scope.key();
        file.remove(&key);
        file.remove(&format!("revision:{key}"));
        file.remove(&format!("admissions:{key}"));
        *uncertain = true;
        write(path, &file)?;
        *uncertain = false;
        Ok(())
    }
}

fn text(value: &Value, max: usize) -> bool {
    value
        .as_str()
        .is_some_and(|s| !s.trim().is_empty() && s.encode_utf16().count() <= max)
}

fn optional_text(item: &Value, key: &str, max: usize) -> bool {
    item.get(key)
        .is_none_or(|v| v.as_str().is_some_and(|s| s.encode_utf16().count() <= max))
}

fn number(value: &Value) -> bool {
    value.as_u64().is_some_and(|v| v <= MAX_SAFE)
}

fn checks(item: &Value) -> &[Value] {
    item["nativeChecks"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn supersedes(item: &Value) -> &[Value] {
    item["supersedesIds"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn validate(todos: &Value, scope: &Scope<'_>) -> Result<()> {
    let list = todos.as_array().ok_or("todo_ledger_invalid")?;
    if list.len() > 16 || todos.to_string().encode_utf16().count() > 8192 {
        return Err("todo_ledger_capacity".into());
    }
    let mut ids = BTreeSet::new();
    let mut in_progress = 0;
    for item in list {
        if !item.is_object()
            || !text(&item["id"], 128)
            || !ids.insert(item["id"].as_str())
            || !text(&item["title"], 160)
            || !optional_text(item, "description", 512)
            || !matches!(
                item["status"].as_str(),
                Some(
                    "pending"
                        | "in_progress"
                        | "blocked"
                        | "completed"
                        | "cancelled"
                        | "interrupted"
                        | "failed"
                )
            )
            || item.get("superseded").is_some_and(|v| !v.is_boolean())
            || item.get("supersedesIds").is_some_and(|v| !v.is_array())
            || item.get("nativeChecks").is_some_and(|v| !v.is_array())
        {
            return Err("todo_ledger_invalid".into());
        }
        if item["status"] == "in_progress" && item["superseded"] != true {
            in_progress += 1;
        }
        let mut replaced = BTreeSet::new();
        if supersedes(item).len() > 8
            || supersedes(item)
                .iter()
                .any(|id| !text(id, 128) || id == &item["id"] || !replaced.insert(id.as_str()))
            || checks(item).len() > 4
        {
            return Err("todo_provenance_invalid".into());
        }
        for check in checks(item) {
            if !check.is_object()
                || check["sessionId"].as_str() != Some(scope.session)
                || check["missionId"].as_str() != scope.mission
                || (scope.mission.is_some()
                    && (!number(&check["executionGeneration"])
                        || check["executionGeneration"] == 0))
                || !matches!(
                    check["status"].as_str(),
                    Some(
                        "passed"
                            | "failed"
                            | "timed-out"
                            | "blocked"
                            | "not-started"
                            | "permission-denied"
                            | "cancelled"
                    )
                )
                || ["id", "purpose", "command", "workspaceId", "qualification"]
                    .iter()
                    .any(|k| !text(&check[*k], 8192))
                || ["runStartedAt", "userTurnCount", "startedAt", "finishedAt"]
                    .iter()
                    .any(|k| !number(&check[*k]))
                || check["finishedAt"].as_u64() < check["startedAt"].as_u64()
                || !check.get("exitCode").is_some_and(|v| {
                    v.is_null() || v.as_i64().is_some_and(|n| n.unsigned_abs() <= MAX_SAFE)
                })
                || ["beforeRevision", "afterRevision"]
                    .iter()
                    .any(|k| !check.get(*k).is_some_and(|v| v.is_null() || v.is_string()))
                || !optional_text(check, "reason", 8192)
            {
                return Err("todo_provenance_invalid".into());
            }
        }
    }
    if in_progress > 1 {
        return Err("todo_ledger_invalid".into());
    }
    Ok(())
}

fn guard_requirements(prior: &Value, next: &Value, owner: &Expected) -> Result<()> {
    let old = prior.as_array().ok_or("todo_ledger_invalid")?;
    let new = next.as_array().ok_or("todo_ledger_invalid")?;
    for previous in old {
        let current = new
            .iter()
            .find(|item| item["id"] == previous["id"])
            .ok_or("todo_accepted_requirement_removed")?;
        if current["title"] != previous["title"]
            || current["description"] != previous["description"]
            || supersedes(current) != supersedes(previous)
            || (previous["superseded"] == true && current != previous)
        {
            return Err("todo_accepted_requirement_changed".into());
        }
        if current["superseded"] == true
            && previous["superseded"] != true
            && !new.iter().any(|item| {
                !old.iter().any(|p| p["id"] == item["id"])
                    && supersedes(item).contains(&previous["id"])
            })
        {
            return Err("todo_supersession_invalid".into());
        }
        let before = checks(previous);
        let after = checks(current);
        if before != after {
            let retained = &before[before.len().saturating_sub(3)..];
            if after.len() != retained.len() + 1 || !after.starts_with(retained) {
                return Err("todo_evidence_removed_or_rewritten".into());
            }
            let receipt = after.last().ok_or("todo_provenance_invalid")?;
            if receipt["runStartedAt"].as_u64() != Some(owner.run_started_at)
                || receipt["executionGeneration"].as_u64() != owner.execution_generation
                || receipt["workspaceId"].as_str() != owner.workspace_id.as_deref()
                || before.iter().any(|p| p["id"] == receipt["id"])
            {
                return Err("todo_evidence_owner_stale".into());
            }
        }
    }
    for item in new
        .iter()
        .filter(|item| !old.iter().any(|p| p["id"] == item["id"]))
    {
        if item["superseded"] == true
            || !checks(item).is_empty()
            || supersedes(item).iter().any(|id| {
                !old.iter().any(|p| &p["id"] == id)
                    || !new
                        .iter()
                        .any(|p| &p["id"] == id && p["superseded"] == true)
            })
        {
            return Err("todo_new_requirement_invalid".into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const MISSION: &str = "11111111-1111-4111-8111-111111111111";

    fn scope() -> Scope<'static> {
        Scope {
            session: "chat",
            mission: Some(MISSION),
        }
    }

    fn expected(revision: u64) -> Expected {
        Expected {
            revision,
            run_started_at: 20,
            execution_generation: Some(2),
            agent_id: "agent".into(),
            workspace_id: Some("local:/project".into()),
        }
    }

    fn plan(id: &str) -> Value {
        json!({"id":id,"title":id,"status":"pending"})
    }

    #[test]
    fn requirement_admissions_are_native_atomic_immutable_and_legacy_unknown() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("terax-ai-todos.json");
        let owner = TodoFile::default();
        // Pre-upgrade requirement must not acquire today's instruction by migration.
        owner
            .compare(&path, &scope(), &expected(0), json!([plan("legacy")]))
            .unwrap();
        let meta = json!({"id":"chat","missionHistory":[],"mission":{"id":MISSION,"revision":2,"generation":2,
            "runStarts":[10,20],"instructionIds":["one","two"],"recoveryStarts":[]},"run":{"state":"running",
            "missionId":MISSION,"missionRevision":2,"executionGeneration":2,"startedAt":20,"agentId":"agent","checkoutId":"local:/project"}});
        let next = json!([plan("legacy"), plan("new")]);
        assert!(owner
            .compare_with(
                &path,
                &scope(),
                &expected(1),
                next.clone(),
                Some(&meta),
                |_, _| Err("disk full".into())
            )
            .is_err());
        let prior = owner.get(&path, &scope()).unwrap();
        assert_eq!(prior.revision, 1);
        assert!(prior.admissions.is_none());
        assert!(owner
            .compare_with(
                &path,
                &scope(),
                &expected(1),
                next.clone(),
                Some(&meta),
                |path, bytes| {
                    atomic_write(path, bytes)?;
                    Err("post-replacement failure".into())
                }
            )
            .is_err());
        let committed = owner.get(&path, &scope()).unwrap();
        assert_eq!(committed.revision, 2);
        let admissions = committed.admissions.as_ref().unwrap();
        assert_eq!(admissions["legacy"], Value::Null);
        assert_eq!(admissions["new"]["instructionId"], "two");
        assert_eq!(admissions["new"]["execution"]["missionRevision"], 2);
        assert_eq!(TodoFile::default().get(&path, &scope()).unwrap(), committed);
        assert!(owner
            .compare_owned(&path, &scope(), &expected(1), next.clone(), &meta)
            .is_err());
        let mut recovery = meta.clone();
        recovery["mission"]["generation"] = 3.into();
        recovery["mission"]["recoveryStarts"] = json!([20]);
        recovery["run"]["executionGeneration"] = 3.into();
        recovery["run"]["recoveryAttempts"] = 1.into();
        let mut recovered_owner = expected(2);
        recovered_owner.execution_generation = Some(3);
        assert!(owner
            .compare_owned(&path, &scope(), &expected(2), next.clone(), &recovery)
            .is_err());
        owner
            .compare_owned(
                &path,
                &scope(),
                &recovered_owner,
                json!([plan("legacy"), plan("new"), plan("recovered")]),
                &recovery,
            )
            .unwrap();
        let result = owner.get(&path, &scope()).unwrap();
        let sources = result.admissions.as_ref().unwrap();
        assert_eq!(sources["legacy"], Value::Null);
        assert_eq!(sources["new"], admissions["new"]);
        assert_eq!(sources["recovered"]["execution"]["executionGeneration"], 3);
        let mut forged = serde_json::to_value(&result).unwrap();
        guard_admission_lineage(&recovery, &forged).unwrap();
        forged["admissions"]["new"]["instructionId"] = "one".into();
        assert!(guard_admission_lineage(&recovery, &forged).is_err());
        let mut bytes = read(&path).unwrap();
        let key = format!("admissions:{}", scope().key());
        bytes
            .get_mut(&key)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("new");
        persist(&path, &bytes).unwrap();
        assert!(owner.get(&path, &scope()).is_err());
        owner.delete(&path, &scope()).unwrap();
        assert!(!read(&path).unwrap().contains_key(&key));
    }

    #[test]
    fn native_owner_requires_current_mission_run_generation_and_checkout() {
        let current = json!({"id":"chat", "mission":{"id":MISSION}, "run":{
            "missionId":MISSION, "state":"running", "startedAt":20, "executionGeneration":2,
            "agentId":"agent","workspaceId":"local:/base","checkoutId":"local:/project"
        }});
        guard_owner(&current, &scope(), &expected(0)).unwrap();
        for (key, replacement) in [
            ("state", json!("cancelled")),
            ("startedAt", json!(21)),
            ("executionGeneration", json!(3)),
            ("agentId", json!("other")),
            ("checkoutId", json!("local:/other")),
            ("missionId", json!("foreign")),
        ] {
            let mut changed = current.clone();
            changed["run"][key] = replacement;
            assert!(
                guard_owner(&changed, &scope(), &expected(0)).is_err(),
                "{key}"
            );
        }
        let mut changed = current.clone();
        changed["mission"]["id"] = json!("foreign");
        assert!(guard_owner(&changed, &scope(), &expected(0)).is_err());
        assert!(guard_owner(
            &current,
            &Scope {
                session: "chat",
                mission: None
            },
            &expected(0)
        )
        .is_err());
    }

    #[test]
    fn competing_writers_cannot_overwrite_the_winning_requirement_or_revision() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("terax-ai-todos.json");
        let owner = TodoFile::default();
        owner
            .compare(&path, &scope(), &expected(0), json!([plan("first")]))
            .unwrap();
        let results = std::thread::scope(|threads| {
            let a = threads.spawn(|| {
                owner.compare(
                    &path,
                    &scope(),
                    &expected(1),
                    json!([plan("first"), plan("a")]),
                )
            });
            let b = threads.spawn(|| {
                owner.compare(
                    &path,
                    &scope(),
                    &expected(1),
                    json!([plan("first"), plan("b")]),
                )
            });
            [a.join().unwrap(), b.join().unwrap()]
        });
        assert_eq!(results.iter().filter(|v| v.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|v| v.as_ref().is_err_and(|e| e.contains("todo_ledger_stale")))
                .count(),
            1
        );
        let winner = TodoFile::default().get(&path, &scope()).unwrap();
        assert_eq!(winner.revision, 2);
        assert_eq!(winner.todos.as_array().unwrap().len(), 2);
        assert!(owner
            .compare(&path, &scope(), &expected(1), json!([plan("first")]))
            .is_err());
        // Even a current revision cannot erase an accepted obligation.
        assert!(owner
            .compare(&path, &scope(), &expected(2), json!([plan("first")]))
            .is_err());
        assert_eq!(owner.get(&path, &scope()).unwrap(), winner);
    }

    #[test]
    fn failed_replacement_requires_native_reconciliation_and_preserves_other_scopes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("terax-ai-todos.json");
        let owner = TodoFile::default();
        let legacy = Scope {
            session: "chat",
            mission: None,
        };
        // The pre-upgrade file and array layout must remain readable.
        atomic_write(
            &path,
            &serde_json::to_vec(&json!({"todos:chat":[plan("legacy")]})).unwrap(),
        )
        .unwrap();
        assert_eq!(owner.get(&path, &legacy).unwrap().revision, 0);
        owner
            .compare(&path, &scope(), &expected(0), json!([plan("first")]))
            .unwrap();
        assert!(owner
            .compare_with(
                &path,
                &scope(),
                &expected(1),
                json!([plan("first"), plan("uncommitted")]),
                None,
                |_, _| Err("injected disk full".into())
            )
            .is_err());
        assert!(owner
            .get_with(&path, &scope(), |_, _| Err("retry failed".into()))
            .is_err());
        assert_eq!(
            owner.get(&path, &scope()).unwrap().todos,
            json!([plan("first")])
        );
        assert!(owner
            .compare_with(
                &path,
                &scope(),
                &expected(1),
                json!([plan("first"), plan("replacement")]),
                None,
                |p, bytes| {
                    atomic_write(p, bytes)?;
                    Err("post-replace failure".into())
                }
            )
            .is_err());
        assert!(owner
            .get_with(&path, &scope(), |_, _| Err("retry failed".into()))
            .is_err());
        let recovered = owner.get(&path, &scope()).unwrap();
        assert_eq!(recovered.revision, 2);
        assert_eq!(recovered.todos, json!([plan("first"), plan("replacement")]));
        assert_eq!(TodoFile::default().get(&path, &scope()).unwrap(), recovered);
        assert_eq!(
            owner.get(&path, &legacy).unwrap().todos,
            json!([plan("legacy")])
        );
        assert!(owner
            .delete_with(&path, &scope(), |_, _| Err("delete failed".into()))
            .is_err());
        assert_eq!(owner.get(&path, &scope()).unwrap(), recovered);
        owner.delete(&path, &scope()).unwrap();
        assert_eq!(
            TodoFile::default().get(&path, &scope()).unwrap().todos,
            json!([])
        );
        assert_eq!(
            owner.get(&path, &legacy).unwrap().todos,
            json!([plan("legacy")])
        );
    }

    #[test]
    fn corrupted_requirement_bytes_are_never_reinterpreted_as_an_empty_plan() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("terax-ai-todos.json");
        let owner = TodoFile::default();
        let bytes = br#"{"todos:chat":[{"id":"invalid","title":"invalid","status":"invented"}]}"#;
        atomic_write(&path, bytes).unwrap();
        let legacy = Scope {
            session: "chat",
            mission: None,
        };
        assert!(owner.get(&path, &legacy).is_err());
        assert!(owner
            .compare(&path, &legacy, &expected(0), json!([plan("new")]))
            .is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn revision_without_its_snapshot_is_not_an_empty_ledger() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("terax-ai-todos.json");
        let owner = TodoFile::default();
        let key = format!("revision:{}", scope().key());
        let bytes = serde_json::to_vec(&json!({(key): 2})).unwrap();
        atomic_write(&path, &bytes).unwrap();
        assert!(owner.get(&path, &scope()).is_err());
        assert!(owner
            .compare(&path, &scope(), &expected(2), json!([plan("new")]))
            .is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn corrections_and_evidence_cannot_rewrite_prior_requirements() {
        let original = json!([plan("first")]);
        let mut old = plan("first");
        old["superseded"] = true.into();
        let mut correction = plan("corrected");
        correction["supersedesIds"] = json!(["first"]);
        let corrected = json!([old, correction]);
        guard_requirements(&original, &corrected, &expected(1)).unwrap();
        assert!(guard_requirements(&original, &json!([old]), &expected(1)).is_err());
        assert!(guard_requirements(&corrected, &original, &expected(2)).is_err());
        let mut changed = original.clone();
        changed[0]["title"] = "rewritten".into();
        assert!(guard_requirements(&original, &changed, &expected(1)).is_err());
        let receipt = json!({"id":"receipt", "sessionId":"chat", "missionId":MISSION,
            "executionGeneration":2, "runStartedAt":20, "workspaceId":"local:/project",
            "purpose":"verify", "command":"npm test", "qualification":"native-source",
            "userTurnCount":1, "startedAt":21, "finishedAt":22, "exitCode":0,
            "status":"passed","beforeRevision":"a","afterRevision":"a"});
        let mut evidence = original.clone();
        evidence[0]["nativeChecks"] = json!([receipt]);
        validate(&evidence, &scope()).unwrap();
        guard_requirements(&original, &evidence, &expected(1)).unwrap();
        assert!(guard_requirements(&evidence, &original, &expected(2)).is_err());
        evidence[0]["nativeChecks"][0]["executionGeneration"] = 1.into();
        assert!(guard_requirements(&original, &evidence, &expected(1)).is_err());
        evidence[0]["nativeChecks"][0]["missionId"] = "foreign".into();
        assert!(validate(&evidence, &scope()).is_err());
    }
}
