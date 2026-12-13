use super::{
    atomic_write, mission, mission_decisions, peer_ledger, validate_session_entries, Result,
};
use serde_json::{Map, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const MAX_TRANSCRIPT_REVISION: u64 = 9_007_199_254_740_991;

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct TranscriptExpected {
    revision: u64,
    execution: Option<mission::TranscriptExecution>,
    legacy_messages: Option<Value>,
}

fn transcript_revision(cache: &Map<String, Value>, id: &str) -> Result<u64> {
    let messages = cache.get(&format!("messages:{id}"));
    let revision = cache.get(&format!("transcript-revision:{id}"));
    if messages.is_some_and(|value| !value.is_array()) || (revision.is_some() && messages.is_none())
    {
        return Err("transcript_source_invalid".into());
    }
    match revision {
        None => Ok(0), // Legacy original source; the first CAS establishes revision 1.
        Some(value) => value
            .as_u64()
            .filter(|rev| *rev > 0 && *rev <= MAX_TRANSCRIPT_REVISION)
            .ok_or_else(|| "transcript_revision_invalid".into()),
    }
}

fn decision_attestations_key(id: &str) -> String {
    format!("decision-attestations:{id}")
}

fn decision_source(cache: &Map<String, Value>, id: &str) -> Result<(Value, Value)> {
    super::valid_id(id)?;
    let sessions = cache
        .get("sessions")
        .and_then(Value::as_array)
        .ok_or("memory_invalid_sessions")?;
    validate_session_entries(sessions)?;
    let meta = sessions
        .iter()
        .find(|meta| meta["id"].as_str() == Some(id))
        .ok_or("memory_missing_session")?
        .clone();
    let mut transcript = serde_json::json!({"revision":transcript_revision(cache, id)?,
        "messages":cache.get(&format!("messages:{id}"))});
    if let Some(receipts) = cache.get(&decision_attestations_key(id)) {
        transcript["decisionAttestations"] = receipts.clone();
    }
    Ok((meta, transcript))
}

fn next_transcript_revision(
    cache: &Map<String, Value>,
    id: &str,
    expected: u64,
    legacy: Option<&Value>,
) -> Result<u64> {
    let actual = transcript_revision(cache, id)?;
    if actual != expected
        || (actual == 0 && cache.get(&format!("messages:{id}")) != legacy)
        || (actual != 0 && legacy.is_some())
    {
        return Err("transcript_source_stale: reload before replacing original messages".into());
    }
    actual
        .checked_add(1)
        .filter(|rev| *rev <= MAX_TRANSCRIPT_REVISION)
        .ok_or_else(|| "transcript_revision_exhausted".into())
}

struct PeerParts<'a> {
    revision: u64,
    tasks: &'a [Value],
    witnesses: Option<&'a Map<String, Value>>,
}

fn peer_parts(cache: &Map<String, Value>) -> Result<PeerParts<'_>> {
    let revision = match cache.get("revision") {
        None => 0,
        Some(value) => value
            .as_u64()
            .filter(|value| *value < MAX_TRANSCRIPT_REVISION)
            .ok_or("peer_revision_invalid")?,
    };
    let tasks = match cache.get("tasks") {
        None => &[][..],
        Some(tasks) => tasks.as_array().ok_or("peer_tasks_invalid")?.as_slice(),
    };
    let witnesses = cache
        .get("resultWitnesses")
        .map(|value| {
            value
                .as_object()
                .ok_or("peer_result_witnesses_invalid".to_owned())
        })
        .transpose()?;
    Ok(PeerParts {
        revision,
        tasks,
        witnesses,
    })
}

/// One native process owns the session profile for its lifetime. Lock a
/// separate, stable file because the JSON store itself is atomically replaced.
/// Never unlink the lock file: another process could still hold its inode.
#[derive(Default)]
pub(super) struct SessionProcessOwner(Mutex<Option<(PathBuf, fs::File)>>);

impl SessionProcessOwner {
    pub(super) fn acquire(&self, directory: &Path) -> Result<()> {
        fs::create_dir_all(directory).map_err(|e| format!("session_profile_unavailable: {e}"))?;
        let directory =
            fs::canonicalize(directory).map_err(|e| format!("session_profile_unavailable: {e}"))?;
        let mut owner = self.0.lock().map_err(|e| e.to_string())?;
        if let Some((owned, _)) = owner.as_ref() {
            return if owned == &directory {
                Ok(())
            } else {
                Err("session_profile_changed".into())
            };
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join("clack-session-owner.lock"))
            .map_err(|e| format!("session_profile_unavailable: {e}"))?;
        file.try_lock()
            .map_err(|e| format!("session_profile_already_owned_or_unavailable: {e}"))?;
        *owner = Some((directory, file));
        Ok(())
    }
}

/// Atomic ownership of the existing session and PeerTask JSON formats.
#[derive(Default)]
pub(super) struct SessionFile(Mutex<Option<Map<String, Value>>>, Mutex<StartupRecovery>);

#[derive(Default, PartialEq)]
enum StartupRecovery {
    #[default]
    Pending,
    Unacknowledged,
    Complete,
}

impl SessionFile {
    pub(super) fn startup_recovery_pending(&self) -> Result<bool> {
        Ok(*self.1.lock().map_err(|e| e.to_string())? != StartupRecovery::Complete)
    }

    /// Once per native process, reconcile only runs left running by the
    /// previous process. Renderer hydration is not a restart signal.
    pub(super) fn recover_startup(&self, path: &Path, now: u64) -> Result<()> {
        self.recover_startup_with(path, now, atomic_write)
    }

    fn recover_startup_with(
        &self,
        path: &Path,
        now: u64,
        persist: impl FnOnce(&Path, &[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut recovery = self.1.lock().map_err(|e| e.to_string())?;
        if *recovery == StartupRecovery::Complete {
            return Ok(());
        }
        let base = self.get(path, "sessions")?.unwrap_or(serde_json::json!([]));
        validate_session_entries(base.as_array().ok_or("memory_invalid_sessions")?)?;
        let mut next = base.clone();
        for meta in next.as_array_mut().ok_or("memory_invalid_sessions")? {
            if meta["run"]["state"] == "running" {
                meta["run"]["state"] = "interrupted".into();
                meta["run"]["endedAt"] = now.into();
            }
        }
        if next != base || *recovery == StartupRecovery::Unacknowledged {
            // Even if replacement already happened before an error, a retry
            // must establish durability before returning a recovered view.
            *recovery = StartupRecovery::Unacknowledged;
            self.compare_sessions_with(path, &base, next, persist)?;
        }
        *recovery = StartupRecovery::Complete;
        Ok(())
    }

    pub(super) fn revisioned(&self, path: &Path) -> Result<Value> {
        self.inspect_peer_tasks(path, |revision, tasks, witnesses| {
            let mut snapshot = serde_json::json!({"revision": revision, "tasks": tasks});
            if let Some(witnesses) = witnesses {
                snapshot["resultWitnesses"] = Value::Object(witnesses.clone());
            }
            Ok(snapshot)
        })
    }

    pub(super) fn inspect_peer_tasks<T>(
        &self,
        path: &Path,
        inspect: impl FnOnce(u64, &[Value], Option<&Map<String, Value>>) -> Result<T>,
    ) -> Result<T> {
        self.with_cache(path, |cache| {
            let parts = peer_parts(cache)?;
            inspect(parts.revision, parts.tasks, parts.witnesses)
        })
    }

    #[cfg(test)]
    pub(super) fn compare_tasks(&self, path: &Path, expected: u64, tasks: Value) -> Result<u64> {
        self.compare_tasks_with(path, expected, tasks, atomic_write)
    }

    pub(super) fn compare_tasks_and_witnesses(
        &self,
        path: &Path,
        expected: u64,
        tasks: Value,
        witnesses: Map<String, Value>,
    ) -> Result<u64> {
        self.compare_tasks_and_witnesses_with(path, expected, tasks, witnesses, atomic_write)
    }

    #[cfg(test)]
    fn compare_tasks_with(
        &self,
        path: &Path,
        expected: u64,
        tasks: Value,
        persist: impl FnOnce(&Path, &[u8]) -> Result<()>,
    ) -> Result<u64> {
        self.compare_tasks_and_witnesses_with(path, expected, tasks, Map::new(), persist)
    }

    fn compare_tasks_and_witnesses_with(
        &self,
        path: &Path,
        expected: u64,
        tasks: Value,
        witnesses: Map<String, Value>,
        persist: impl FnOnce(&Path, &[u8]) -> Result<()>,
    ) -> Result<u64> {
        let mut cache = self.0.lock().map_err(|e| e.to_string())?;
        if cache.is_none() {
            *cache = Some(Self::read_file(path)?);
        }
        let current = cache.as_ref().ok_or("session_store_unavailable")?;
        let parts = peer_parts(current)?;
        let revision = parts.revision;
        if !tasks.is_array() {
            return Err("peer_tasks_invalid".into());
        }
        if revision != expected {
            return Err("peer_ledger_stale: reload before dispatching work".into());
        }
        let next_revision = revision.checked_add(1).ok_or("peer_revision_exhausted")?;
        let mut next = current.clone();
        let mut retained = parts.witnesses.cloned().unwrap_or_default();
        for (id, witness) in witnesses {
            if retained.insert(id, witness).is_some() {
                return Err("peer_result_witness_already_committed".into());
            }
        }
        if !retained.is_empty() {
            next.insert("resultWitnesses".into(), Value::Object(retained));
        }
        next.insert("tasks".into(), tasks);
        next.insert("revision".into(), next_revision.into());
        let bytes = serde_json::to_vec(&next).map_err(|e| e.to_string())?;
        if let Err(error) = persist(path, &bytes) {
            // Replacement may have occurred. An unreadable durable state
            // cannot be treated as permission to publish from the old cache.
            *cache = Self::read_file(path).ok();
            return Err(error);
        }
        *cache = Some(next);
        Ok(next_revision)
    }

    fn with_cache<T>(
        &self,
        path: &Path,
        work: impl FnOnce(&mut Map<String, Value>) -> Result<T>,
    ) -> Result<T> {
        let mut cache = self.0.lock().map_err(|e| e.to_string())?;
        if cache.is_none() {
            *cache = Some(Self::read_file(path)?);
        }
        work(cache.as_mut().ok_or("session_store_unavailable")?)
    }

    pub(super) fn get(&self, path: &Path, key: &str) -> Result<Option<Value>> {
        self.with_cache(path, |cache| Ok(cache.get(key).cloned()))
    }

    pub(super) fn entries(&self, path: &Path) -> Result<Vec<(String, Value)>> {
        self.with_cache(path, |cache| {
            Ok(cache
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect())
        })
    }

    pub(super) fn transcript(&self, path: &Path, id: &str) -> Result<Value> {
        super::valid_id(id)?;
        self.with_cache(path, |cache| {
            Ok(serde_json::json!({
                "revision": transcript_revision(cache, id)?,
                "messages": cache.get(&format!("messages:{id}"))
            }))
        })
    }

    /// Verify the selected acknowledged source against disk without adopting
    /// an observed replacement as a new write predecessor. One read per
    /// hydration batch, not one whole-file read per delegated result.
    pub(super) fn verified_transcripts(
        &self,
        path: &Path,
        ids: &std::collections::BTreeSet<&str>,
    ) -> Result<std::collections::BTreeMap<String, Value>> {
        self.with_cache(path, |cache| {
            let disk = Self::read_file(path)?;
            if cache.get("sessions") != disk.get("sessions") {
                return Err("mission_context_source_not_durable".into());
            }
            ids.iter()
                .map(|&id| {
                    super::valid_id(id)?;
                    let key = format!("messages:{id}");
                    let revision = transcript_revision(cache, id)?;
                    let attestations_key = decision_attestations_key(id);
                    if revision != transcript_revision(&disk, id)?
                        || cache.get(&key) != disk.get(&key)
                        || cache.get(&attestations_key) != disk.get(&attestations_key)
                    {
                        return Err("mission_context_source_not_durable".into());
                    }
                    let mut transcript =
                        serde_json::json!({"revision":revision,"messages":disk.get(&key)});
                    if let Some(receipts) = disk.get(&attestations_key) {
                        transcript["decisionAttestations"] = receipts.clone();
                    }
                    Ok((id.to_owned(), transcript))
                })
                .collect()
        })
    }

    pub(super) fn verify_durable(&self, path: &Path) -> Result<()> {
        self.with_cache(path, |cache| {
            if *cache != Self::read_file(path)? {
                return Err("mission_context_source_not_durable".into());
            }
            Ok(())
        })
    }

    pub(super) fn capture_decision_confirmation(
        &self,
        path: &Path,
        session_id: &str,
        mission_id: &str,
        decision_id: &str,
        source_digest: &str,
    ) -> Result<mission_decisions::ConfirmationCapture> {
        self.with_cache(path, |cache| {
            if *cache != Self::read_file(path)? {
                return Err("mission_context_source_not_durable".into());
            }
            let (meta, transcript) = decision_source(cache, session_id)?;
            mission_decisions::capture(&meta, &transcript, mission_id, decision_id, source_digest)
        })
    }

    /// Only the native dialog path calls this after affirmative consent.
    /// The caller cannot supply a receipt or substitute the captured statement.
    pub(super) fn confirm_decision(
        &self,
        path: &Path,
        capture: &mission_decisions::ConfirmationCapture,
        confirmed_at: u64,
    ) -> Result<()> {
        self.confirm_decision_with(path, capture, confirmed_at, atomic_write)
    }

    fn confirm_decision_with(
        &self,
        path: &Path,
        capture: &mission_decisions::ConfirmationCapture,
        confirmed_at: u64,
        persist: impl FnOnce(&Path, &[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut guard = self.0.lock().map_err(|e| e.to_string())?;
        if guard.is_none() {
            *guard = Some(Self::read_file(path)?);
        }
        let cache = guard.as_ref().ok_or("session_store_unavailable")?;
        if *cache != Self::read_file(path)? {
            return Err("mission_context_source_not_durable".into());
        }
        let id = capture.meta["id"]
            .as_str()
            .ok_or("memory_missing_session")?;
        let (meta, mut transcript) = decision_source(cache, id)?;
        let current = mission_decisions::capture(
            &meta,
            &transcript,
            capture.meta["mission"]["id"]
                .as_str()
                .ok_or("mission_identity_missing")?,
            capture.decision["id"]
                .as_str()
                .ok_or("mission_decision_confirmation_invalid")?,
            capture.decision["sourceDigest"]
                .as_str()
                .ok_or("mission_decision_confirmation_invalid")?,
        )?;
        if current != *capture {
            return Err("mission_decision_confirmation_source_changed".into());
        }
        let key = decision_attestations_key(id);
        let mut receipts = match cache.get(&key) {
            Some(value) => value
                .as_array()
                .ok_or("mission_decision_confirmation_invalid")?
                .clone(),
            None => Vec::new(),
        };
        receipts.push(mission_decisions::confirmed_receipt(capture, confirmed_at));
        transcript["decisionAttestations"] = Value::Array(receipts);
        let instructions = mission::reconstruction_instructions(&meta, &transcript["messages"])?;
        let mut records = mission_decisions::reconstruct(&meta, &instructions)?;
        mission_decisions::apply_attestations(&meta, &transcript, &mut records)?;
        let mut candidate = cache.clone();
        candidate.insert(key, transcript["decisionAttestations"].clone());
        let bytes = serde_json::to_vec(&candidate).map_err(|e| e.to_string())?;
        if let Err(error) = persist(path, &bytes) {
            *guard = Self::read_file(path).ok();
            return Err(error);
        }
        *guard = Some(candidate);
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn compare_transcript(
        &self,
        path: &Path,
        id: &str,
        expected: &TranscriptExpected,
        next: Value,
    ) -> Result<()> {
        self.compare_transcript_with(path, id, expected, next, atomic_write)
    }

    pub(super) fn compare_transcript_with_evidence(
        &self,
        path: &Path,
        id: &str,
        expected: &TranscriptExpected,
        next: Value,
        sources: &[peer_ledger::ResultSource],
    ) -> Result<()> {
        self.compare_transcript_and_evidence_with(path, id, expected, next, sources, atomic_write)
    }

    #[cfg(test)]
    fn compare_transcript_with(
        &self,
        path: &Path,
        id: &str,
        expected: &TranscriptExpected,
        next: Value,
        persist: impl FnOnce(&Path, &[u8]) -> Result<()>,
    ) -> Result<()> {
        self.compare_transcript_and_evidence_with(path, id, expected, next, &[], persist)
    }

    fn compare_transcript_and_evidence_with(
        &self,
        path: &Path,
        id: &str,
        expected: &TranscriptExpected,
        next: Value,
        sources: &[peer_ledger::ResultSource],
        persist: impl FnOnce(&Path, &[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut cache = self.0.lock().map_err(|e| e.to_string())?;
        if cache.is_none() {
            *cache = Some(Self::read_file(path)?);
        }
        let current = cache.as_ref().ok_or("session_store_unavailable")?;
        let revision = next_transcript_revision(
            current,
            id,
            expected.revision,
            expected.legacy_messages.as_ref(),
        )?;
        let sessions = current
            .get("sessions")
            .and_then(Value::as_array)
            .ok_or("memory_invalid_sessions")?;
        validate_session_entries(sessions)?;
        let meta = sessions
            .iter()
            .find(|entry| entry["id"].as_str() == Some(id))
            .ok_or("memory_missing_session")?;
        mission::guard_transcript_execution(meta, expected.execution.as_ref())?;
        if !next.is_array() {
            return Err("transcript_source_invalid".into());
        }
        let key = format!("messages:{id}");
        mission::guard_transcript(meta, current.get(&key).unwrap_or(&Value::Null), &next)?;
        peer_ledger::guard_result_sources(
            meta,
            current.get(&key).unwrap_or(&Value::Null),
            &next,
            sources,
            revision - 1,
        )?;
        let mut candidate = current.clone();
        candidate.insert(key, next);
        candidate.insert(format!("transcript-revision:{id}"), revision.into());
        let bytes = serde_json::to_vec(&candidate).map_err(|e| e.to_string())?;
        if let Err(error) = persist(path, &bytes) {
            *cache = Self::read_file(path).ok();
            return Err(error);
        }
        *cache = Some(candidate);
        Ok(())
    }

    pub(super) fn set(&self, path: &Path, key: &str, value: Option<Value>) -> Result<()> {
        self.update(path, key, value, atomic_write)
    }

    /// The caller must supply the snapshot it actually mutated. A native
    /// read immediately before an unconditional replacement is not a CAS.
    pub(super) fn compare_sessions(
        &self,
        path: &Path,
        expected: &Value,
        next: Value,
    ) -> Result<()> {
        self.compare_sessions_with(path, expected, next, atomic_write)
    }

    pub(super) fn admit_session(
        &self,
        path: &Path,
        expected: &Value,
        next: Value,
        source: &mission::AdmissionSource,
    ) -> Result<()> {
        self.compare_sessions_and_instruction_with(path, expected, next, Some(source), atomic_write)
    }

    fn compare_sessions_with(
        &self,
        path: &Path,
        expected: &Value,
        next: Value,
        persist: impl FnOnce(&Path, &[u8]) -> Result<()>,
    ) -> Result<()> {
        self.compare_sessions_and_instruction_with(path, expected, next, None, persist)
    }

    fn compare_sessions_and_instruction_with(
        &self,
        path: &Path,
        expected: &Value,
        next: Value,
        source: Option<&mission::AdmissionSource>,
        persist: impl FnOnce(&Path, &[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut cache = self.0.lock().map_err(|e| e.to_string())?;
        if cache.is_none() {
            *cache = Some(Self::read_file(path)?);
        }
        let current = cache.as_ref().ok_or("session_store_unavailable")?;
        let empty = serde_json::json!([]);
        if current.get("sessions").unwrap_or(&empty) != expected {
            return Err("session_source_stale: reload before changing session metadata".into());
        }
        let old_entries = expected.as_array().ok_or("memory_invalid_sessions")?;
        let new_entries = next.as_array().ok_or("memory_invalid_sessions")?;
        mission::admission_source(old_entries, new_entries, source)?;
        let mut candidate = current.clone();
        if let Some(source) = source {
            let revision = next_transcript_revision(
                current,
                &source.session_id,
                source.expected_transcript_revision,
                source.expected_legacy_messages.as_ref(),
            )?;
            let key = format!("messages:{}", source.session_id);
            let messages = candidate
                .entry(key)
                .or_insert_with(|| serde_json::json!([]));
            let entries = messages
                .as_array_mut()
                .ok_or("mission_instruction_transcript_invalid")?;
            if entries
                .iter()
                .any(|message| message["id"] == source.message["id"])
            {
                return Err("mission_instruction_source_duplicate".into());
            }
            entries.push(source.message.clone());
            let meta = new_entries
                .iter()
                .find(|meta| meta["id"].as_str() == Some(source.session_id.as_str()))
                .ok_or("mission_instruction_session_missing")?;
            // Validate every bound original (including historical objectives)
            // before acknowledging another instruction.
            mission::guard_transcript(meta, messages, messages)?;
            // Validate explicit decisions inside the original admission CAS;
            // recovery and later observations cannot publish a separate claim.
            let instructions = mission::reconstruction_instructions(meta, messages)?;
            super::mission_decisions::reconstruct(meta, &instructions)?;
            super::mission_criteria::guard_admission(meta, &instructions)?;
            candidate.insert(
                format!("transcript-revision:{}", source.session_id),
                revision.into(),
            );
        }
        candidate.insert("sessions".into(), next);
        let bytes = serde_json::to_vec(&candidate).map_err(|e| e.to_string())?;
        if let Err(error) = persist(path, &bytes) {
            // Replacement may have succeeded before the durability barrier
            // failed. Never acknowledge it, or retain an optimistic candidate.
            // If disk cannot be read, force a fresh load before further use.
            *cache = Self::read_file(path).ok();
            return Err(error);
        }
        *cache = Some(candidate);
        Ok(())
    }

    fn read_file(path: &Path) -> Result<Map<String, Value>> {
        match fs::read(path) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).map_err(|e| format!("session_store_corrupt: {e}"))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
            Err(error) => Err(format!("session_store_unavailable: {error}")),
        }
    }

    pub(super) fn update(
        &self,
        path: &Path,
        key: &str,
        value: Option<Value>,
        persist: impl FnOnce(&Path, &[u8]) -> Result<()>,
    ) -> Result<()> {
        if key.starts_with("decision-attestations:") {
            return Err("mission_decision_confirmation_native_only".into());
        }
        let mut guard = self.0.lock().map_err(|e| e.to_string())?;
        if guard.is_none() {
            *guard = Some(Self::read_file(path)?);
        }
        let result = (|| {
            let cache = guard.as_mut().ok_or("session_store_unavailable")?;
            let previous = cache.get(key).cloned();
            let revision_key = key
                .strip_prefix("messages:")
                .map(|id| format!("transcript-revision:{id}"));
            if let Some(id) = key.strip_prefix("messages:") {
                if let Some(meta) =
                    cache
                        .get("sessions")
                        .and_then(Value::as_array)
                        .and_then(|sessions| {
                            sessions.iter().find(|meta| meta["id"].as_str() == Some(id))
                        })
                {
                    mission::guard_transcript(
                        meta,
                        previous.as_ref().unwrap_or(&Value::Null),
                        value.as_ref().unwrap_or(&Value::Null),
                    )?;
                }
            }
            let deleted_attestations = key
                .strip_prefix("messages:")
                .filter(|_| value.is_none())
                .map(decision_attestations_key);
            if value == previous
                && !deleted_attestations
                    .as_ref()
                    .is_some_and(|key| cache.contains_key(key))
            {
                return Ok(());
            }
            match value {
                Some(value) => {
                    cache.insert(key.into(), value);
                }
                None => {
                    cache.remove(key);
                    if let Some(key) = &revision_key {
                        cache.remove(key);
                    }
                    if let Some(key) = &deleted_attestations {
                        cache.remove(key);
                    }
                }
            }
            serde_json::to_vec(cache)
                .map_err(|e| e.to_string())
                .and_then(|bytes| persist(path, &bytes))
        })();
        if result.is_err() {
            // Replacement may have succeeded. If durable state cannot be
            // read, invalidate the cache instead of reviving its predecessor.
            *guard = Self::read_file(path).ok();
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn bound_mission(start: u64, message: &str) -> Value {
        json!([{"id":"a","mission":{"id":"11111111-1111-4111-8111-111111111111",
            "revision":1,"generation":1,"runStarts":[start],"instructionIds":[message]},
            "missionHistory":[],"run":{"state":"running","startedAt":start,
            "missionId":"11111111-1111-4111-8111-111111111111","missionRevision":1,"executionGeneration":1}}])
    }

    fn instruction(id: &str, text: &str) -> mission::AdmissionSource {
        mission::AdmissionSource {
            session_id: "a".into(),
            message: json!({"id":id,"role":"user","parts":[{"type":"text","text":text}]}),
            expected_transcript_revision: 0,
            expected_legacy_messages: None,
        }
    }

    fn transcript_expected(revision: u64, generation: u64) -> TranscriptExpected {
        serde_json::from_value(json!({"revision":revision,"execution":{
            "missionId":"11111111-1111-4111-8111-111111111111",
            "missionRevision":1,"executionGeneration":generation,"startedAt":10
        }}))
        .unwrap()
    }

    #[test]
    fn decision_confirmation_requires_exact_native_source_and_durable_commit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let store = SessionFile::default();
        let base = json!([{"id":"a"}]);
        store
            .compare_sessions(&path, &json!([]), base.clone())
            .unwrap();
        let first = instruction(
            "one",
            r#"{"clackDecision":1,"id":"choice","content":"Use A"}"#,
        );
        let admitted = bound_mission(10, "one");
        store
            .admit_session(&path, &base, admitted.clone(), &first)
            .unwrap();
        let mission_id = admitted[0]["mission"]["id"].as_str().unwrap();
        let digest = super::super::hash(&first.message).unwrap();
        let capture =
            || store.capture_decision_confirmation(&path, "a", mission_id, "choice", &digest);
        assert!(capture().is_err()); // Do not open a confirmation for a live run.
        let mut ended = admitted.clone();
        ended[0]["run"]["state"] = json!("completed");
        ended[0]["run"]["endedAt"] = json!(15);
        store
            .compare_sessions(&path, &admitted, ended.clone())
            .unwrap();
        let stale = capture().unwrap();
        let mut renamed = ended.clone();
        renamed[0]["title"] = json!("Renamed while dialog open");
        store
            .compare_sessions(&path, &ended, renamed.clone())
            .unwrap();
        assert!(store.confirm_decision(&path, &stale, 16).is_err());
        assert!(store
            .set(&path, "decision-attestations:a", Some(json!([])))
            .is_err());
        assert!(store
            .capture_decision_confirmation(&path, "a", mission_id, "choice", "wrong")
            .is_err());
        let captured = capture().unwrap();
        assert!(store
            .confirm_decision_with(&path, &captured, 16, |_, _| Err(
                "simulated disk full".into()
            ))
            .is_err());
        let read = |file: &SessionFile| {
            file.verified_transcripts(&path, &std::collections::BTreeSet::from(["a"]))
                .unwrap()
                .remove("a")
                .unwrap()
        };
        assert!(read(&SessionFile::default())
            .get("decisionAttestations")
            .is_none());
        store.confirm_decision(&path, &captured, 16).unwrap();
        let durable = read(&SessionFile::default());
        assert_eq!(
            durable["decisionAttestations"],
            json!([mission_decisions::confirmed_receipt(&captured, 16)])
        );
        assert!(store.confirm_decision(&path, &captured, 17).is_err());
        assert!(capture().is_err());
        // A later mission may reuse a decision label, but cannot inherit the
        // earlier statement's confirmation or its native instruction identity.
        let mut next = renamed.clone();
        next[0]["missionHistory"] = json!([renamed[0]["mission"]]);
        next[0]["mission"] = json!({"id":"22222222-2222-4222-8222-222222222222",
            "revision":1,"generation":2,"runStarts":[20],"instructionIds":["two"]});
        next[0]["run"] = json!({"state":"running","startedAt":20,"missionId":next[0]["mission"]["id"],
            "missionRevision":1,"executionGeneration":2});
        let mut second = instruction(
            "two",
            r#"{"clackDecision":1,"id":"choice","content":"Use B"}"#,
        );
        second.expected_transcript_revision = 1;
        mission::guard_updates(renamed.as_array().unwrap(), next.as_array().unwrap()).unwrap();
        store
            .admit_session(&path, &renamed, next.clone(), &second)
            .unwrap();
        let reopened = read(&SessionFile::default());
        assert_eq!(
            reopened["decisionAttestations"],
            durable["decisionAttestations"]
        );
        let instructions =
            mission::reconstruction_instructions(&next[0], &reopened["messages"]).unwrap();
        let mut decisions = mission_decisions::reconstruct(&next[0], &instructions).unwrap();
        mission_decisions::apply_attestations(&next[0], &reopened, &mut decisions).unwrap();
        assert_eq!(decisions[0]["acceptance"], "not-attested");
        // A live process must not adopt a substituted disk receipt.
        let mut changed: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let original = fs::read(&path).unwrap();
        changed["decision-attestations:a"][0]["confirmedAt"] = json!(17);
        fs::write(&path, serde_json::to_vec(&changed).unwrap()).unwrap();
        assert!(store
            .verified_transcripts(&path, &std::collections::BTreeSet::from(["a"]))
            .is_err());
        fs::write(&path, original).unwrap();
        // A failure after replacement is never acknowledged as success. The
        // next native read reconciles the actual receipt rather than retrying
        // consent or duplicating the durable confirmation.
        let mut next_ended = next.clone();
        next_ended[0]["run"]["state"] = json!("completed");
        next_ended[0]["run"]["endedAt"] = json!(25);
        store
            .compare_sessions(&path, &next, next_ended.clone())
            .unwrap();
        let second_capture = store
            .capture_decision_confirmation(
                &path,
                "a",
                next[0]["mission"]["id"].as_str().unwrap(),
                "choice",
                &super::super::hash(&second.message).unwrap(),
            )
            .unwrap();
        assert!(store
            .confirm_decision_with(&path, &second_capture, 26, |path, bytes| {
                atomic_write(path, bytes)?;
                Err("simulated post-replace failure".into())
            })
            .is_err());
        let reconciled = read(&store);
        assert_eq!(reconciled, read(&SessionFile::default()));
        assert_eq!(
            reconciled["decisionAttestations"].as_array().unwrap().len(),
            2
        );
        assert_eq!(
            reconciled["decisionAttestations"][1],
            mission_decisions::confirmed_receipt(&second_capture, 26)
        );
        assert!(store.confirm_decision(&path, &second_capture, 27).is_err());
        store
            .compare_sessions(&path, &next_ended, json!([]))
            .unwrap();
        store.set(&path, "messages:a", None).unwrap();
        assert!(SessionFile::default()
            .get(&path, "decision-attestations:a")
            .unwrap()
            .is_none());
    }

    #[test]
    fn explicit_decision_contract_confirmation_uses_the_same_atomic_native_store() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let store = SessionFile::default();
        let base = json!([{"id":"a"}]);
        store
            .compare_sessions(&path, &json!([]), base.clone())
            .unwrap();
        let first = instruction(
            "one",
            r#"{"clackAcceptance":2,"requirements":[{"id":"deliver","title":"Deliver","criteria":[{"id":"exists","condition":{"kind":"artifact-exists","path":"report.txt"}},{"id":"exact","condition":{"kind":"artifact-text-equals","path":"report.txt","text":"report"}}]}]}"#,
        );
        let admitted = bound_mission(10, "one");
        store
            .admit_session(&path, &base, admitted.clone(), &first)
            .unwrap();
        let mut ended = admitted.clone();
        ended[0]["run"]["state"] = json!("completed");
        ended[0]["run"]["endedAt"] = json!(15);
        store
            .compare_sessions(&path, &admitted, ended.clone())
            .unwrap();
        let mut next = ended.clone();
        next[0]["mission"]["revision"] = json!(2);
        next[0]["mission"]["generation"] = json!(2);
        next[0]["mission"]["runStarts"] = json!([10, 20]);
        next[0]["mission"]["instructionIds"] = json!(["one", "two"]);
        next[0]["run"] = json!({"state":"running","startedAt":20,"missionId":next[0]["mission"]["id"],
            "missionRevision":2,"executionGeneration":2});
        let mut partial = instruction(
            "two",
            r#"{"clackDecision":1,"id":"choice","content":"Partial","requirementIds":["deliver"],"verificationCriterionIds":["exists"]}"#,
        );
        partial.expected_transcript_revision = 1;
        assert!(store
            .admit_session(&path, &ended, next.clone(), &partial)
            .is_err());
        assert_eq!(
            SessionFile::default().get(&path, "sessions").unwrap(),
            Some(ended.clone())
        );
        let mut decision = instruction(
            "two",
            r#"{"clackDecision":1,"id":"choice","content":"Use complete contract","requirementIds":["deliver"],"verificationCriterionIds":["exists","exact"]}"#,
        );
        decision.expected_transcript_revision = 1;
        store
            .admit_session(&path, &ended, next.clone(), &decision)
            .unwrap();
        let mut next_ended = next.clone();
        next_ended[0]["run"]["state"] = json!("completed");
        next_ended[0]["run"]["endedAt"] = json!(25);
        store
            .compare_sessions(&path, &next, next_ended.clone())
            .unwrap();
        let digest = super::super::hash(&decision.message).unwrap();
        let capture = store
            .capture_decision_confirmation(
                &path,
                "a",
                next[0]["mission"]["id"].as_str().unwrap(),
                "choice",
                &digest,
            )
            .unwrap();
        assert_eq!(capture.verification_originals, vec![first.message.clone()]);
        let reopened = || {
            SessionFile::default()
                .verified_transcripts(&path, &std::collections::BTreeSet::from(["a"]))
                .unwrap()
                .remove("a")
                .unwrap()
        };
        assert!(store
            .confirm_decision_with(
                &path,
                &capture,
                26,
                |_, _| Err("simulated disk full".into())
            )
            .is_err());
        assert!(reopened().get("decisionAttestations").is_none());
        assert!(store
            .confirm_decision_with(&path, &capture, 26, |path, bytes| {
                atomic_write(path, bytes)?;
                Err("simulated post-replace failure".into())
            })
            .is_err());
        let durable = reopened();
        assert_eq!(
            durable["decisionAttestations"],
            json!([mission_decisions::confirmed_receipt(&capture, 26)])
        );
        let originals =
            mission::reconstruction_instructions(&next_ended[0], &durable["messages"]).unwrap();
        let mut records = mission_decisions::reconstruct(&next_ended[0], &originals).unwrap();
        mission_decisions::apply_attestations(&next_ended[0], &durable, &mut records).unwrap();
        assert_eq!(records[0]["acceptance"], "native-user-confirmed");
        assert!(store.confirm_decision(&path, &capture, 27).is_err());
    }

    #[test]
    fn decision_admission_rejects_forward_or_foreign_supersession_before_persistence() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let store = SessionFile::default();
        let base = json!([{"id":"a"}]);
        store
            .compare_sessions(&path, &json!([]), base.clone())
            .unwrap();
        let source = instruction(
            "new",
            r#"{"clackDecision":1,"id":"choice","content":"Choose A","supersedes":["foreign"]}"#,
        );
        assert!(store
            .admit_session(&path, &base, bound_mission(10, "new"), &source)
            .is_err());
        assert_eq!(
            SessionFile::default().get(&path, "sessions").unwrap(),
            Some(base)
        );
    }

    #[test]
    fn explicit_criterion_admission_rejects_duplicate_ids_and_unsafe_paths() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let store = SessionFile::default();
        let base = json!([{"id":"a"}]);
        store
            .compare_sessions(&path, &json!([]), base.clone())
            .unwrap();
        for text in [
            r#"{"clackAcceptance":2,"requirements":[{"id":"deliver","title":"Deliver","criteria":[{"id":"same","condition":{"kind":"artifact-exists","path":"a.txt"}},{"id":"same","condition":{"kind":"artifact-exists","path":"b.txt"}}]}]}"#,
            r#"{"clackAcceptance":2,"requirements":[{"id":"deliver","title":"Deliver","criteria":[{"id":"one","condition":{"kind":"artifact-exists","path":"../outside"}}]}]}"#,
        ] {
            let source = instruction("new", text);
            assert!(store
                .admit_session(&path, &base, bound_mission(10, "new"), &source)
                .is_err());
            assert_eq!(
                SessionFile::default()
                    .get(&path, "sessions")
                    .unwrap()
                    .as_ref(),
                Some(&base)
            );
        }
    }

    #[test]
    fn decision_originals_share_the_admission_failure_and_generation_boundary() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let store = SessionFile::default();
        let base = json!([{"id":"a"}]);
        store
            .compare_sessions(&path, &json!([]), base.clone())
            .unwrap();
        let first = instruction(
            "one",
            r#"{"clackDecision":1,"id":"first","content":"Use A"}"#,
        );
        let admitted = bound_mission(10, "one");
        store
            .admit_session(&path, &base, admitted.clone(), &first)
            .unwrap();
        let mut interrupted = admitted.clone();
        interrupted[0]["run"]["state"] = json!("interrupted");
        mission::guard_updates(
            admitted.as_array().unwrap(),
            interrupted.as_array().unwrap(),
        )
        .unwrap();
        store
            .compare_sessions(&path, &admitted, interrupted.clone())
            .unwrap();
        let mut recovered = interrupted.clone();
        recovered[0]["run"]["state"] = json!("running");
        recovered[0]["run"]["executionGeneration"] = json!(2);
        recovered[0]["run"]["recoveryAttempts"] = json!(1);
        recovered[0]["mission"]["generation"] = json!(2);
        recovered[0]["mission"]["recoveryStarts"] = json!([10]);
        mission::guard_updates(
            interrupted.as_array().unwrap(),
            recovered.as_array().unwrap(),
        )
        .unwrap();
        store
            .compare_sessions(&path, &interrupted, recovered.clone())
            .unwrap();
        let mut changed = first.message.clone();
        changed["parts"][0]["text"] = json!("Changed decision");
        assert!(store
            .compare_transcript(
                &path,
                "a",
                &transcript_expected(1, 1),
                json!([first.message])
            )
            .is_err());
        assert!(store
            .compare_transcript(&path, "a", &transcript_expected(1, 2), json!([changed]))
            .is_err());
        let mut ended = recovered.clone();
        ended[0]["run"]["state"] = json!("completed");
        store
            .compare_sessions(&path, &recovered, ended.clone())
            .unwrap();
        let mut next = ended.clone();
        next[0]["mission"]["revision"] = json!(2);
        next[0]["mission"]["generation"] = json!(3);
        next[0]["mission"]["runStarts"] = json!([10, 20]);
        next[0]["mission"]["instructionIds"] = json!(["one", "two"]);
        next[0]["run"] = json!({"state":"running","startedAt":20,"missionId":next[0]["mission"]["id"],
            "missionRevision":2,"executionGeneration":3,"modelId":"replacement"});
        mission::guard_updates(ended.as_array().unwrap(), next.as_array().unwrap()).unwrap();
        let mut second = instruction(
            "two",
            r#"{"clackDecision":1,"id":"second","content":"Use B","contradicts":["first"]}"#,
        );
        second.expected_transcript_revision = 1;
        assert!(store
            .compare_sessions_and_instruction_with(
                &path,
                &ended,
                next.clone(),
                Some(&second),
                |_, _| Err("simulated disk full".into())
            )
            .is_err());
        let reopen = |expected: &Value| {
            let fresh = SessionFile::default();
            assert_eq!(
                fresh.get(&path, "sessions").unwrap().as_ref(),
                Some(expected)
            );
            let transcript = fresh
                .verified_transcripts(&path, &std::collections::BTreeSet::from(["a"]))
                .unwrap()
                .remove("a")
                .unwrap();
            let instructions =
                mission::reconstruction_instructions(&expected[0], &transcript["messages"])
                    .unwrap();
            super::super::mission_decisions::reconstruct(&expected[0], &instructions).unwrap()
        };
        assert_eq!(reopen(&ended).len(), 1);
        assert!(store
            .compare_sessions_and_instruction_with(
                &path,
                &ended,
                next.clone(),
                Some(&second),
                |path, bytes| {
                    atomic_write(path, bytes)?;
                    Err("simulated post-replace failure".into())
                }
            )
            .is_err());
        let decisions = reopen(&next);
        assert_eq!(decisions.len(), 2);
        assert_eq!(decisions[0]["execution"]["executionGeneration"], 1);
        assert_eq!(decisions[1]["execution"]["executionGeneration"], 3);
        assert!(decisions
            .iter()
            .all(|decision| decision["state"] == "conflicted"));
        assert!(store
            .admit_session(&path, &ended, next.clone(), &second)
            .is_err());
        // A new mission cannot supersede a decision in the retained old one.
        let mut settled = next.clone();
        settled[0]["run"]["state"] = json!("completed");
        store
            .compare_sessions(&path, &next, settled.clone())
            .unwrap();
        let mut foreign = settled.clone();
        foreign[0]["missionHistory"] = json!([settled[0]["mission"]]);
        foreign[0]["mission"] = json!({"id":"22222222-2222-4222-8222-222222222222",
            "revision":1,"generation":4,"runStarts":[30],"instructionIds":["three"]});
        foreign[0]["run"] = json!({"state":"running","startedAt":30,"missionId":foreign[0]["mission"]["id"],
            "missionRevision":1,"executionGeneration":4});
        mission::guard_updates(settled.as_array().unwrap(), foreign.as_array().unwrap()).unwrap();
        let mut third = instruction(
            "three",
            r#"{"clackDecision":1,"id":"third","content":"Use C","supersedes":["first"]}"#,
        );
        third.expected_transcript_revision = 2;
        assert!(store
            .admit_session(&path, &settled, foreign, &third)
            .is_err());
        assert_eq!(reopen(&settled), decisions);
    }

    #[test]
    fn hydration_rejects_substituted_disk_source_without_adopting_it() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let store = SessionFile::default();
        let original = json!({"sessions":[{"id":"a"}], "messages:a":[{"id":"answer","role":"assistant"}], "transcript-revision:a":1});
        fs::write(&path, serde_json::to_vec(&original).unwrap()).unwrap();
        let ids = std::collections::BTreeSet::from(["a"]);
        let verified = store.verified_transcripts(&path, &ids).unwrap();
        store.verify_durable(&path).unwrap();
        let mut substituted = original.clone();
        substituted["messages:a"][0]["role"] = json!("user");
        fs::write(&path, serde_json::to_vec(&substituted).unwrap()).unwrap();
        assert!(store.verified_transcripts(&path, &ids).is_err());
        assert!(store.verify_durable(&path).is_err());
        fs::write(&path, b"unreadable").unwrap();
        assert!(store.verified_transcripts(&path, &ids).is_err());
        fs::write(&path, serde_json::to_vec(&original).unwrap()).unwrap();
        assert_eq!(store.verified_transcripts(&path, &ids).unwrap(), verified);
    }

    #[test]
    fn transcript_cas_rejects_competing_writers_and_old_execution_even_at_current_revision() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let store = SessionFile::default();
        let base = json!([{"id":"a"}]);
        store
            .compare_sessions(&path, &json!([]), base.clone())
            .unwrap();
        let admitted = bound_mission(10, "new");
        let source = instruction("new", "objective");
        store
            .admit_session(&path, &base, admitted.clone(), &source)
            .unwrap();
        let make = |id: &str| json!([source.message, {"id":id,"role":"assistant","parts":[]}]);
        let expected = transcript_expected(1, 1);
        std::thread::scope(|scope| {
            let a = scope.spawn(|| store.compare_transcript(&path, "a", &expected, make("first")));
            let b = scope.spawn(|| store.compare_transcript(&path, "a", &expected, make("second")));
            assert_ne!(a.join().unwrap().is_ok(), b.join().unwrap().is_ok());
        });
        let actual = store.transcript(&path, "a").unwrap();
        assert_eq!(actual["revision"], 2);
        assert_eq!(
            SessionFile::default().transcript(&path, "a").unwrap(),
            actual
        );
        let mut interrupted = admitted.clone();
        interrupted[0]["run"]["state"] = json!("interrupted");
        store
            .compare_sessions(&path, &admitted, interrupted.clone())
            .unwrap();
        let mut recovered = interrupted.clone();
        recovered[0]["run"]["state"] = json!("running");
        recovered[0]["run"]["executionGeneration"] = 2.into();
        recovered[0]["run"]["recoveryAttempts"] = 1.into();
        recovered[0]["mission"]["generation"] = 2.into();
        recovered[0]["mission"]["recoveryStarts"] = json!([10]);
        store
            .compare_sessions(&path, &interrupted, recovered)
            .unwrap();
        assert!(store
            .compare_transcript(&path, "a", &transcript_expected(2, 1), make("old"))
            .is_err());
        assert_eq!(store.transcript(&path, "a").unwrap(), actual);
        store
            .compare_transcript(
                &path,
                "a",
                &transcript_expected(2, 2),
                actual["messages"].clone(),
            )
            .unwrap();
        assert_eq!(store.transcript(&path, "a").unwrap()["revision"], 3);
    }

    #[test]
    fn transcript_admission_requires_the_exact_legacy_source_and_revision() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let store = SessionFile::default();
        let base = json!([{"id":"a"}]);
        store
            .compare_sessions(&path, &json!([]), base.clone())
            .unwrap();
        let old = json!([{"id":"old","role":"assistant","parts":[]}]);
        store.set(&path, "messages:a", Some(old.clone())).unwrap();
        let mut source = instruction("new", "objective");
        let admitted = bound_mission(10, "new");
        assert!(store
            .admit_session(&path, &base, admitted.clone(), &source)
            .is_err());
        let expected: TranscriptExpected =
            serde_json::from_value(json!({"revision":0,"legacyMessages":old})).unwrap();
        let newer = json!([old[0], {"id":"later","role":"assistant","parts":[]}]);
        store
            .compare_transcript(&path, "a", &expected, newer.clone())
            .unwrap();
        source.expected_legacy_messages = Some(old);
        assert!(store
            .admit_session(&path, &base, admitted.clone(), &source)
            .is_err());
        source.expected_legacy_messages = None;
        source.expected_transcript_revision = 1;
        store
            .admit_session(&path, &base, admitted, &source)
            .unwrap();
        assert_eq!(
            store.transcript(&path, "a").unwrap(),
            json!({"revision":2,
            "messages":[newer[0], newer[1], source.message]})
        );
    }

    #[test]
    fn transcript_revision_and_bytes_share_pre_and_post_replace_failure_boundary() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let store = SessionFile::default();
        let base = json!([{"id":"a"}]);
        store
            .compare_sessions(&path, &json!([]), base.clone())
            .unwrap();
        let source = instruction("new", "objective");
        store
            .admit_session(&path, &base, bound_mission(10, "new"), &source)
            .unwrap();
        let old = store.transcript(&path, "a").unwrap();
        let next = json!([source.message, {"id":"result","role":"assistant","parts":[]}]);
        let expected = transcript_expected(1, 1);
        assert!(store
            .compare_transcript_with(&path, "a", &expected, next.clone(), |_, _| Err(
                "disk full".into()
            ))
            .is_err());
        assert_eq!(store.transcript(&path, "a").unwrap(), old);
        assert_eq!(SessionFile::default().transcript(&path, "a").unwrap(), old);
        assert!(store
            .compare_transcript_with(&path, "a", &expected, next.clone(), |path, bytes| {
                atomic_write(path, bytes)?;
                Err("post replace".into())
            })
            .is_err());
        let actual = json!({"revision":2,"messages":next});
        assert_eq!(store.transcript(&path, "a").unwrap(), actual);
        assert_eq!(
            SessionFile::default().transcript(&path, "a").unwrap(),
            actual
        );
        assert!(store
            .compare_transcript(&path, "a", &expected, old["messages"].clone())
            .is_err());
    }

    #[test]
    fn mission_admission_and_original_instruction_are_one_durable_commit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let store = SessionFile::default();
        let base = json!([{"id":"a"}]);
        let old = json!([{"id":"old","role":"user","parts":[{"type":"text","text":"historical"}]}]);
        store
            .compare_sessions(&path, &json!([]), base.clone())
            .unwrap();
        store.set(&path, "messages:a", Some(old.clone())).unwrap();
        let next = bound_mission(10, "new");
        let mut source = instruction("new", "accepted objective");
        source.expected_legacy_messages = Some(old.clone());
        assert!(store.compare_sessions(&path, &base, next.clone()).is_err());
        assert!(store
            .admit_session(&path, &base, next.clone(), &instruction("wrong", "wrong"))
            .is_err());
        assert!(store
            .compare_sessions_and_instruction_with(
                &path,
                &base,
                next.clone(),
                Some(&source),
                |_, _| Err("disk full".into())
            )
            .is_err());
        let reopened = SessionFile::default();
        assert_eq!(reopened.get(&path, "sessions").unwrap(), Some(base.clone()));
        assert_eq!(
            reopened.get(&path, "messages:a").unwrap(),
            Some(old.clone())
        );
        assert!(store
            .compare_sessions_and_instruction_with(
                &path,
                &base,
                next.clone(),
                Some(&source),
                |path, bytes| {
                    atomic_write(path, bytes)?;
                    Err("post-replace failure".into())
                }
            )
            .is_err());
        let reopened = SessionFile::default();
        assert_eq!(reopened.get(&path, "sessions").unwrap(), Some(next.clone()));
        let originals = json!([old[0], source.message]);
        assert_eq!(
            reopened.get(&path, "messages:a").unwrap(),
            Some(originals.clone())
        );
        assert!(store.admit_session(&path, &base, next, &source).is_err());
        // A stale renderer, an edit of an accepted instruction, and a duplicate
        // cannot overwrite the only original after the admission commits.
        assert!(store.set(&path, "messages:a", Some(old)).is_err());
        assert!(store
            .set(
                &path,
                "messages:a",
                Some(json!([instruction("new", "rewritten").message]))
            )
            .is_err());
        assert!(store
            .set(
                &path,
                "messages:a",
                Some(json!([source.message, source.message]))
            )
            .is_err());
        assert_eq!(
            store.get(&path, "messages:a").unwrap(),
            Some(originals.clone())
        );
        reopened.recover_startup(&path, 20).unwrap();
        assert_eq!(
            reopened.get(&path, "sessions").unwrap().unwrap()[0]["run"]["state"],
            "interrupted"
        );
        assert_eq!(reopened.get(&path, "messages:a").unwrap(), Some(originals));
    }

    #[test]
    fn concurrent_mission_admissions_cannot_mix_metadata_and_instructions() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let store = SessionFile::default();
        let base = json!([{"id":"a"}]);
        store
            .compare_sessions(&path, &json!([]), base.clone())
            .unwrap();
        std::thread::scope(|scope| {
            let a = scope.spawn(|| {
                store.admit_session(
                    &path,
                    &base,
                    bound_mission(10, "one"),
                    &instruction("one", "first"),
                )
            });
            let b = scope.spawn(|| {
                store.admit_session(
                    &path,
                    &base,
                    bound_mission(11, "two"),
                    &instruction("two", "second"),
                )
            });
            assert_ne!(a.join().unwrap().is_ok(), b.join().unwrap().is_ok());
        });
        let reopened = SessionFile::default();
        let metadata = reopened.get(&path, "sessions").unwrap().unwrap();
        let messages = reopened.get(&path, "messages:a").unwrap().unwrap();
        assert_eq!(messages.as_array().unwrap().len(), 1);
        assert_eq!(
            metadata[0]["mission"]["instructionIds"][0],
            messages[0]["id"]
        );
    }

    #[test]
    fn another_native_owner_cannot_recover_a_live_profile() {
        let directory = tempfile::tempdir().unwrap();
        let owner = SessionProcessOwner::default();
        owner.acquire(directory.path()).unwrap();
        owner.acquire(directory.path()).unwrap();
        let competitor = SessionProcessOwner::default();
        assert!(competitor.acquire(directory.path()).is_err());
        let separate = tempfile::tempdir().unwrap();
        assert!(owner.acquire(separate.path()).is_err());
        let independent = SessionProcessOwner::default();
        independent.acquire(separate.path()).unwrap();
        drop(owner);
        competitor.acquire(directory.path()).unwrap();
    }

    #[test]
    fn startup_recovery_is_once_per_native_process_not_once_per_window() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let old =
            json!([{"id":"a","run":{"state":"running","startedAt":1,"budget":{"totalSteps":7}}}]);
        let previous_process = SessionFile::default();
        previous_process
            .set(&path, "sessions", Some(old.clone()))
            .unwrap();
        let process = SessionFile::default();
        process.recover_startup(&path, 10).unwrap();
        let interrupted = process.get(&path, "sessions").unwrap().unwrap();
        assert_eq!(
            interrupted[0]["run"],
            json!({"state":"interrupted","startedAt":1,"endedAt":10,"budget":{"totalSteps":7}})
        );
        let live = json!([{"id":"a","run":{"state":"running","startedAt":11}}]);
        process
            .compare_sessions(&path, &interrupted, live.clone())
            .unwrap();
        std::thread::scope(|scope| {
            let first = scope.spawn(|| process.recover_startup(&path, 12));
            let second = scope.spawn(|| process.recover_startup(&path, 13));
            first.join().unwrap().unwrap();
            second.join().unwrap().unwrap();
        });
        assert_eq!(process.get(&path, "sessions").unwrap(), Some(live));
        let restarted = SessionFile::default();
        restarted.recover_startup(&path, 14).unwrap();
        assert_eq!(
            restarted.get(&path, "sessions").unwrap().unwrap()[0]["run"],
            json!({"state":"interrupted","startedAt":11,"endedAt":14})
        );
    }

    #[test]
    fn startup_recovery_failure_requires_durable_retry_even_after_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let old = json!([{"id":"a","run":{"state":"running","startedAt":1}}]);
        let process = SessionFile::default();
        process.set(&path, "sessions", Some(old.clone())).unwrap();
        assert!(process
            .recover_startup_with(&path, 10, |_, _| Err("disk full".into()))
            .is_err());
        assert!(process.startup_recovery_pending().unwrap());
        assert_eq!(process.get(&path, "sessions").unwrap(), Some(old));
        assert!(process
            .recover_startup_with(&path, 11, |path, bytes| {
                atomic_write(path, bytes)?;
                Err("post-replace failure".into())
            })
            .is_err());
        assert!(process.startup_recovery_pending().unwrap());
        assert!(process
            .recover_startup_with(&path, 12, |_, _| Err("durability still unavailable".into()))
            .is_err());
        process.recover_startup(&path, 13).unwrap();
        assert!(!process.startup_recovery_pending().unwrap());
        assert_eq!(
            SessionFile::default()
                .get(&path, "sessions")
                .unwrap()
                .unwrap()[0]["run"],
            json!({"state":"interrupted","startedAt":1,"endedAt":11})
        );
    }

    #[test]
    fn session_source_competing_windows_cannot_replace_each_others_run() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let store = SessionFile::default();
        let base = json!([{"id":"a","run":{"state":"running","startedAt":1}}]);
        store
            .compare_sessions(&path, &json!([]), base.clone())
            .unwrap();
        let first = json!([{"id":"a","run":{"state":"completed","startedAt":1}}]);
        let second = json!([{"id":"a","run":{"state":"running","startedAt":2}}]);
        std::thread::scope(|scope| {
            let a = scope.spawn(|| store.compare_sessions(&path, &base, first.clone()));
            let b = scope.spawn(|| store.compare_sessions(&path, &base, second.clone()));
            let results = [a.join().unwrap(), b.join().unwrap()];
            assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
            assert_eq!(
                results
                    .iter()
                    .filter(|result| result
                        .as_ref()
                        .is_err_and(|e| e.contains("session_source_stale")))
                    .count(),
                1
            );
        });
        let reopened = SessionFile::default();
        let winner = reopened.get(&path, "sessions").unwrap().unwrap();
        assert!(winner == first || winner == second);
        // Even a no-op source assertion must validate the exact old owner.
        assert!(reopened
            .compare_sessions(&path, &base, base.clone())
            .is_err());
        assert_eq!(reopened.get(&path, "sessions").unwrap(), Some(winner));
    }

    #[test]
    fn session_source_failed_write_and_post_replace_error_are_not_acknowledged() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let store = SessionFile::default();
        let base = json!([{"id":"a","run":{"state":"running","startedAt":1}}]);
        let next = json!([{"id":"a","run":{"state":"interrupted","startedAt":1}}]);
        store
            .compare_sessions(&path, &json!([]), base.clone())
            .unwrap();
        assert!(store
            .compare_sessions_with(&path, &base, next.clone(), |_, _| Err("disk full".into()))
            .is_err());
        assert_eq!(store.get(&path, "sessions").unwrap(), Some(base.clone()));
        assert_eq!(
            SessionFile::default().get(&path, "sessions").unwrap(),
            Some(base.clone())
        );
        assert!(store
            .compare_sessions_with(&path, &base, next.clone(), |path, bytes| {
                atomic_write(path, bytes)?;
                Err("injected post-replace failure".into())
            })
            .is_err());
        assert!(store.compare_sessions(&path, &base, base.clone()).is_err());
        assert_eq!(
            SessionFile::default().get(&path, "sessions").unwrap(),
            Some(next)
        );
    }

    #[test]
    fn native_session_write_invalidates_the_renderer_snapshot() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let store = SessionFile::default();
        let base = json!([{"id":"a","modelRevision":0,"profile":{"modelId":"old"}}]);
        store
            .compare_sessions(&path, &json!([]), base.clone())
            .unwrap();
        let native = json!([{"id":"a","modelRevision":1,"profile":{"modelId":"new"}}]);
        store.set(&path, "sessions", Some(native.clone())).unwrap();
        assert!(store
            .compare_sessions(&path, &base, json!([{"id":"a","title":"stale rename"}]))
            .is_err());
        assert_eq!(store.get(&path, "sessions").unwrap(), Some(native));
    }

    #[test]
    fn peer_ledger_migrates_existing_file_without_losing_legacy_metadata() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("clack-ai-peer-tasks.json");
        fs::write(&path, br#"{"tasks":[{"id":"old"}],"legacy":"keep"}"#).unwrap();
        let store = SessionFile::default();
        assert_eq!(
            store.revisioned(&path).unwrap(),
            json!({"revision":0,"tasks":[{"id":"old"}]})
        );
        assert_eq!(
            store
                .compare_tasks(&path, 0, json!([{"id":"old","communication":[]}]))
                .unwrap(),
            1
        );
        let reopened = SessionFile::default();
        assert_eq!(reopened.get(&path, "legacy").unwrap(), Some(json!("keep")));
        assert_eq!(reopened.revisioned(&path).unwrap()["revision"], 1);
    }

    #[test]
    fn peer_result_witness_and_completion_share_the_atomic_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("peers.json");
        let store = SessionFile::default();
        let tasks = json!([{"id":"task","status":"completed"}]);
        let witness = Map::from_iter([(
            "task".into(),
            json!({"transcriptRevision":7,"responseDigest":"digest"}),
        )]);
        store
            .compare_tasks(&path, 0, json!([{"id":"task","status":"running"}]))
            .unwrap();
        let before = store.revisioned(&path).unwrap();
        assert!(store
            .compare_tasks_and_witnesses_with(&path, 1, tasks.clone(), witness.clone(), |_, _| Err(
                "disk full".into()
            ))
            .is_err());
        assert_eq!(store.revisioned(&path).unwrap(), before);
        assert_eq!(SessionFile::default().revisioned(&path).unwrap(), before);
        assert!(store
            .compare_tasks_and_witnesses_with(
                &path,
                1,
                tasks.clone(),
                witness.clone(),
                |path, bytes| {
                    atomic_write(path, bytes)?;
                    Err("post-replace barrier failed".into())
                }
            )
            .is_err());
        let after = SessionFile::default().revisioned(&path).unwrap();
        assert_eq!(after["revision"], 2);
        assert_eq!(after["tasks"], tasks);
        assert_eq!(after["resultWitnesses"], Value::Object(witness.clone()));
        assert!(store
            .compare_tasks_and_witnesses(&path, 1, tasks.clone(), witness.clone())
            .is_err());
        assert!(store
            .compare_tasks_and_witnesses(&path, 2, tasks.clone(), witness)
            .is_err());
        store.compare_tasks(&path, 2, tasks).unwrap();
        assert_eq!(
            SessionFile::default().revisioned(&path).unwrap()["resultWitnesses"],
            after["resultWitnesses"]
        );
    }

    #[test]
    fn peer_receipt_cas_rejects_second_window_without_overwriting_the_winner() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("peers.json");
        let store = SessionFile::default();
        std::thread::scope(|scope| {
            let first = scope.spawn(|| store.compare_tasks(&path, 0, json!([{"id":"a"}])));
            let second = scope.spawn(|| store.compare_tasks(&path, 0, json!([{"id":"b"}])));
            let results = [first.join().unwrap(), second.join().unwrap()];
            assert_eq!(results.iter().filter(|value| value.is_ok()).count(), 1);
            assert!(results.iter().any(|value| value
                .as_ref()
                .is_err_and(|error| error.contains("peer_ledger_stale"))));
        });
        assert_eq!(
            SessionFile::default().revisioned(&path).unwrap()["revision"],
            1
        );
    }

    #[test]
    fn peer_receipt_failed_write_keeps_previous_revision_and_allows_retry() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("peers.json");
        let store = SessionFile::default();
        store
            .compare_tasks(&path, 0, json!([{"state":"queued"}]))
            .unwrap();
        let before = store.revisioned(&path).unwrap();
        assert!(store
            .compare_tasks_with(&path, 1, json!([{"state":"acknowledged"}]), |_, _| Err(
                "disk full".into()
            ))
            .is_err());
        assert_eq!(store.revisioned(&path).unwrap(), before);
        assert_eq!(SessionFile::default().revisioned(&path).unwrap(), before);
        store
            .compare_tasks(&path, 1, json!([{"state":"acknowledged"}]))
            .unwrap();
        assert_eq!(
            SessionFile::default().revisioned(&path).unwrap()["tasks"][0]["state"],
            "acknowledged"
        );
    }

    #[test]
    fn peer_receipt_post_replace_failure_forces_reconciliation_not_duplicate_commit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("peers.json");
        let store = SessionFile::default();
        assert!(store
            .compare_tasks_with(
                &path,
                0,
                json!([{"state":"acknowledged"}]),
                |path, bytes| {
                    atomic_write(path, bytes)?;
                    Err("directory sync failed".into())
                }
            )
            .is_err());
        assert!(store
            .compare_tasks(&path, 0, json!([]))
            .unwrap_err()
            .contains("stale"));
        assert_eq!(store.revisioned(&path).unwrap()["revision"], 1);
    }

    #[test]
    fn peer_receipt_unreadable_post_replace_state_cannot_reuse_cached_revision() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("peers.json");
        let store = SessionFile::default();
        store
            .compare_tasks(&path, 0, json!([{"id":"accepted"}]))
            .unwrap();
        let result = store.compare_tasks_with(
            &path,
            1,
            json!([{"id":"accepted"},{"id":"new"}]),
            |path, bytes| {
                atomic_write(path, bytes)?;
                fs::write(path, b"{unreadable").map_err(|error| error.to_string())?;
                Err("post-replace storage failure".into())
            },
        );
        assert!(result.is_err());
        assert!(store.revisioned(&path).is_err());
        assert!(store.compare_tasks(&path, 1, json!([])).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"{unreadable");
    }

    #[test]
    fn target_selection_and_context_are_old_or_new_even_on_interrupted_write() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let old = json!([{"id":"a","profile":{"modelId":"old"},"targetContext":{"modelId":"old"},"modelRevision":1}]);
        let next = json!([{"id":"a","profile":{"modelId":"new"},"targetContext":{"modelId":"new"},"modelRevision":2}]);
        let store = SessionFile::default();
        store.set(&path, "sessions", Some(old.clone())).unwrap();
        assert!(store
            .update(&path, "sessions", Some(next.clone()), |_, _| Err(
                "disk full".into()
            ))
            .is_err());
        assert_eq!(
            SessionFile::default().get(&path, "sessions").unwrap(),
            Some(old)
        );
        assert!(store
            .update(&path, "sessions", Some(next.clone()), |path, bytes| {
                atomic_write(path, bytes)?;
                Err("directory sync error after atomic replacement".into())
            })
            .is_err());
        assert_eq!(store.get(&path, "sessions").unwrap(), Some(next.clone()));
        assert_eq!(
            SessionFile::default().get(&path, "sessions").unwrap(),
            Some(next)
        );
    }

    #[test]
    fn legacy_keys_survive_additive_atomic_updates_and_restart() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("terax-ai-sessions.json");
        let legacy = json!({"sessions":[{"id":"legacy","title":"Title"}],"messages:legacy":[{"id":"u1","parts":[{"type":"text","text":"Original"}]}],"unknownLegacyMetadata":{"keep":true}});
        fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let store = SessionFile::default();
        store.set(&path, "activeId", Some(json!("legacy"))).unwrap();
        let reopened = SessionFile::default();
        assert_eq!(
            reopened.get(&path, "messages:legacy").unwrap(),
            Some(legacy["messages:legacy"].clone())
        );
        assert_eq!(
            reopened.get(&path, "unknownLegacyMetadata").unwrap(),
            Some(json!({"keep":true}))
        );
        assert_eq!(
            reopened.get(&path, "activeId").unwrap(),
            Some(json!("legacy"))
        );
    }

    #[test]
    fn failed_save_preserves_disk_and_cache_then_allows_retry() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let store = SessionFile::default();
        store
            .set(&path, "messages:a", Some(json!(["original"])))
            .unwrap();
        let before = fs::read(&path).unwrap();
        assert!(store
            .update(&path, "messages:a", Some(json!(["new"])), |_, _| Err(
                "disk full".into()
            ))
            .is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(
            store.get(&path, "messages:a").unwrap(),
            Some(json!(["original"]))
        );
        store
            .set(&path, "messages:a", Some(json!(["new"])))
            .unwrap();
        assert_eq!(
            SessionFile::default().get(&path, "messages:a").unwrap(),
            Some(json!(["new"]))
        );
    }

    #[test]
    fn corrupt_legacy_store_is_never_replaced_with_empty_defaults() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        fs::write(&path, b"broken legacy json").unwrap();
        let store = SessionFile::default();
        assert!(store.set(&path, "activeId", Some(json!("a"))).is_err());
        assert_eq!(fs::read(path).unwrap(), b"broken legacy json");
    }

    #[test]
    fn two_windows_update_independent_keys_without_lost_writes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let store = SessionFile::default();
        std::thread::scope(|scope| {
            scope.spawn(|| store.set(&path, "messages:a", Some(json!(["a"]))).unwrap());
            scope.spawn(|| store.set(&path, "messages:b", Some(json!(["b"]))).unwrap());
        });
        let reopened = SessionFile::default();
        assert_eq!(
            reopened.get(&path, "messages:a").unwrap(),
            Some(json!(["a"]))
        );
        assert_eq!(
            reopened.get(&path, "messages:b").unwrap(),
            Some(json!(["b"]))
        );
    }

    #[test]
    fn pending_staging_file_is_not_loaded_and_deletion_is_durable() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let store = SessionFile::default();
        store
            .set(&path, "messages:a", Some(json!(["original"])))
            .unwrap();
        fs::write(directory.path().join(".tmp-interrupted"), b"partial").unwrap();
        assert_eq!(
            SessionFile::default().get(&path, "messages:a").unwrap(),
            Some(json!(["original"]))
        );
        store.set(&path, "messages:a", None).unwrap();
        assert_eq!(
            SessionFile::default().get(&path, "messages:a").unwrap(),
            None
        );
    }

    #[test]
    fn uncertain_execution_replacement_cannot_publish_from_stale_cache() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("custom-tools.json");
        let store = SessionFile::default();
        let old = json!([{"id":"effect","state":"running"}]);
        let next = json!([{"id":"effect","state":"interrupted","effect":"unknown"}]);
        store.set(&path, "executions", Some(old)).unwrap();
        let mut replaced = Vec::new();
        assert!(store
            .update(&path, "executions", Some(next.clone()), |path, bytes| {
                atomic_write(path, bytes)?;
                replaced.extend_from_slice(bytes);
                fs::write(path, b"{unreadable").map_err(|error| error.to_string())?;
                Err("injected unreadable post-replacement state".into())
            })
            .is_err());
        assert!(store.get(&path, "executions").is_err());
        assert!(store.set(&path, "registry", Some(json!([]))).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"{unreadable");
        fs::write(&path, replaced).unwrap();
        assert_eq!(store.get(&path, "executions").unwrap(), Some(next.clone()));
        store.set(&path, "registry", Some(json!([]))).unwrap();
        assert_eq!(
            SessionFile::default().get(&path, "executions").unwrap(),
            Some(next)
        );
    }

    #[test]
    fn error_after_atomic_replacement_keeps_cache_consistent_with_disk() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let store = SessionFile::default();
        store
            .set(&path, "messages:a", Some(json!(["old"])))
            .unwrap();
        assert!(store
            .update(&path, "messages:a", Some(json!(["new"])), |path, bytes| {
                atomic_write(path, bytes)?;
                Err("injected directory sync failure".into())
            })
            .is_err());
        assert_eq!(
            store.get(&path, "messages:a").unwrap(),
            SessionFile::default().get(&path, "messages:a").unwrap()
        );
        assert_eq!(
            store.get(&path, "messages:a").unwrap(),
            Some(json!(["new"]))
        );
    }
}
