//! The working copy as a validated cache of storage (ADR-0015).
//!
//! This module is the pure part: states, events, actions and the transition function, plus the
//! small per-file record that survives a restart. It does no I/O besides reading and writing
//! that record. The machine is defined in `docs/state-machines/storage-cache.machine.json`,
//! which is authoritative; the conformance test at the bottom fails if the two drift apart.

use std::fs;
use std::io;
use std::path::Path;

use serde::Deserialize;
use serde::Serialize;

/// Opaque version of a stored file. Compared for equality only; it must change whenever the
/// content changes (Drive `md5Checksum`, Dropbox `content_hash`, S3 `ETag`, ...).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct VersionToken(pub String);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Absent,
    Clean,
    Writing,
    Dirty,
    Stale,
}

/// What a metadata call saw in storage: `None` = no such file.
pub type Observation = Option<VersionToken>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A unit of work starts and the handle is idle. Carries the storage observation.
    Enter(Observation),
    BeginWrite,
    LocalCommit,
    Rollback,
    PushOk,
    PushFailed,
    FetchOk,
    FetchFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    DropHandle,
    RemoveLocalFiles,
    ClearState,
    MarkDirty,
    ClearDirty,
    Checkpoint,
    PushLocal,
    FetchStorage,
    RecordToken,
    KeepConflictCopy,
    LogError,
}

impl Action {
    /// The action's name in the machine file.
    pub fn name(self) -> &'static str {
        match self {
            Action::DropHandle => "dropHandle",
            Action::RemoveLocalFiles => "removeLocalFiles",
            Action::ClearState => "clearState",
            Action::MarkDirty => "markDirty",
            Action::ClearDirty => "clearDirty",
            Action::Checkpoint => "checkpoint",
            Action::PushLocal => "pushLocal",
            Action::FetchStorage => "fetchStorage",
            Action::RecordToken => "recordToken",
            Action::KeepConflictCopy => "keepConflictCopy",
            Action::LogError => "logError",
        }
    }
}

/// The outcome of one event: the new state and the actions to perform, in order. `ids` are
/// the machine's transition ids that were taken (two for a conflict, which is transient and
/// resolved at once).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub ids: Vec<&'static str>,
    pub to: State,
    pub actions: Vec<Action>,
}

/// How an observation relates to what is recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Storage {
    Same,
    Gone,
    Moved,
}

fn compare(recorded: Option<&VersionToken>, seen: &Observation) -> Storage {
    match (recorded, seen) {
        (None, None) => Storage::Same,
        (Some(_), None) => Storage::Gone,
        (Some(r), Some(s)) if r == s => Storage::Same,
        _ => Storage::Moved,
    }
}

/// `Some` of the transition for `event` in `state`, or `None` when the machine ignores it
/// there. `recorded` is the token recorded at the last fetch or push.
pub fn step(state: State, recorded: Option<&VersionToken>, event: &Event) -> Option<Step> {
    use Action::*;
    use State::*;

    let go = |id, to, actions: &[Action]| {
        let mut all = actions.to_vec();
        if to == Stale {
            all.push(FetchStorage); // entry action of stale
        }
        Some(Step {
            ids: vec![id],
            to,
            actions: all,
        })
    };

    match (state, event) {
        (Absent, Event::Enter(seen)) => match compare(recorded, seen) {
            Storage::Same => go("sc.absent.enter.empty", Clean, &[]),
            Storage::Moved => go("sc.absent.enter.fetch", Stale, &[]),
            // Nothing is recorded in absent, so storage cannot be "gone".
            Storage::Gone => None,
        },

        (Clean, Event::Enter(seen)) => match compare(recorded, seen) {
            Storage::Same => go("sc.clean.enter.same", Clean, &[]),
            Storage::Moved => go("sc.clean.enter.moved", Stale, &[DropHandle]),
            Storage::Gone => go(
                "sc.clean.enter.gone",
                Absent,
                &[DropHandle, RemoveLocalFiles, ClearState],
            ),
        },
        (Clean, Event::BeginWrite) => go("sc.clean.beginWrite", Writing, &[MarkDirty]),

        (Writing, Event::LocalCommit) => {
            go("sc.writing.localCommit", Dirty, &[Checkpoint, PushLocal])
        }
        (Writing, Event::Rollback) => go("sc.writing.rollback", Clean, &[DropHandle, ClearDirty]),

        (Dirty, Event::PushOk) => go("sc.dirty.pushOk", Clean, &[RecordToken, ClearDirty]),
        (Dirty, Event::PushFailed) => go("sc.dirty.pushFailed", Dirty, &[LogError]),
        (Dirty, Event::Enter(seen)) => match compare(recorded, seen) {
            Storage::Same => go("sc.dirty.enter.same", Dirty, &[PushLocal]),
            // Conflict is transient: resolved in the same step.
            Storage::Moved => Some(Step {
                ids: vec!["sc.dirty.enter.moved", "sc.conflict.moved"],
                to: Stale,
                actions: vec![KeepConflictCopy, FetchStorage],
            }),
            Storage::Gone => Some(Step {
                ids: vec!["sc.dirty.enter.gone", "sc.conflict.gone"],
                to: Absent,
                actions: vec![KeepConflictCopy, RemoveLocalFiles, ClearState],
            }),
        },

        (Stale, Event::FetchOk) => go("sc.stale.fetchOk", Clean, &[RecordToken, ClearDirty]),
        (Stale, Event::FetchFailed) => go("sc.stale.fetchFailed", Stale, &[LogError]),
        (Stale, Event::Enter(seen)) => match compare(recorded, seen) {
            Storage::Same => go("sc.stale.enter.same", Clean, &[]),
            Storage::Moved => go("sc.stale.enter.moved", Stale, &[]),
            Storage::Gone => go(
                "sc.stale.enter.gone",
                Absent,
                &[RemoveLocalFiles, ClearState],
            ),
        },

        _ => None,
    }
}

/// What is persisted per file kind (collection, media index) in the user's `state.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// Token seen at the last fetch or push.
    pub token: Option<VersionToken>,
    /// Set before the first local change, cleared after a successful push.
    pub dirty: bool,
}

/// The state after a restart, derived from disk alone: dirty if the record says so, absent if
/// there is no local file and nothing recorded, clean otherwise.
pub fn recover(local_file_exists: bool, record: &Record) -> State {
    if record.dirty {
        State::Dirty
    } else if !local_file_exists && record.token.is_none() {
        State::Absent
    } else {
        State::Clean
    }
}

impl Record {
    /// Read a record. A missing file is the default (nothing recorded); an unreadable one is
    /// an error rather than a silent reset, because it may hold a dirty flag.
    pub fn load(path: &Path) -> io::Result<Record> {
        match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Record::default()),
            Err(e) => Err(e),
        }
    }

    /// Write the record atomically (temp file, then rename).
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = std::path::PathBuf::from(tmp);
        fs::write(
            &tmp,
            serde_json::to_vec_pretty(self).map_err(io::Error::other)?,
        )?;
        fs::rename(&tmp, path)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    fn tok(s: &str) -> VersionToken {
        VersionToken(s.into())
    }

    /// The machine file, parsed.
    fn spec() -> Value {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../docs/state-machines/storage-cache.machine.json");
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    fn state_of(name: &str) -> Option<State> {
        Some(match name {
            "absent" => State::Absent,
            "clean" => State::Clean,
            "writing" => State::Writing,
            "dirty" => State::Dirty,
            "stale" => State::Stale,
            _ => return None, // conflict is transient
        })
    }

    /// Abstract (recorded, storage) case from the spec to concrete values.
    fn concrete(case: &Value) -> (Option<VersionToken>, Observation) {
        let rec = match case[0].as_str().unwrap() {
            "none" => None,
            t => Some(tok(t)),
        };
        let sto = match case[1].as_str().unwrap() {
            "missing" => None,
            t => Some(tok(t)),
        };
        (rec, sto)
    }

    fn matches(guard: &str, spec: &Value, case: &Value) -> bool {
        spec["meta"]["guards"][guard]["matches"]
            .as_array()
            .unwrap()
            .contains(case)
    }

    /// Transition of `node` for `event` that applies to `case`, following `always` out of a
    /// transient state. Returns (ids, final state name, actions incl. entry actions).
    fn expected(
        spec: &Value,
        node: &str,
        event: &str,
        case: &Value,
    ) -> Option<(Vec<String>, String, Vec<String>)> {
        let st = &spec["states"][node];
        let list = if event == "(always)" {
            &st["always"]
        } else {
            &st["on"][event]
        };
        let list = match list {
            Value::Array(a) => a.clone(),
            Value::Null => return None,
            one => vec![one.clone()],
        };
        let t = list.iter().find(|t| match t["guard"].as_str() {
            Some(g) => matches(g, spec, case),
            None => true,
        })?;
        let mut ids = vec![t["meta"]["id"].as_str().unwrap().to_string()];
        let mut actions: Vec<String> = t["actions"]
            .as_array()
            .map(|a| a.iter().map(|x| x.as_str().unwrap().to_string()).collect())
            .unwrap_or_default();
        let target = t["target"].as_str().unwrap().to_string();
        if spec["states"][&target]["meta"]["transient"].as_bool() == Some(true) {
            let (more_ids, last, more_actions) = expected(spec, &target, "(always)", case).unwrap();
            ids.extend(more_ids);
            actions.extend(more_actions);
            return Some((ids, last, actions));
        }
        if let Some(entry) = spec["states"][&target]["entry"].as_array() {
            actions.extend(entry.iter().map(|x| x.as_str().unwrap().to_string()));
        }
        Some((ids, target, actions))
    }

    fn event_for(name: &str, sto: &Observation) -> Event {
        match name {
            "ENTER" => Event::Enter(sto.clone()),
            "BEGIN_WRITE" => Event::BeginWrite,
            "LOCAL_COMMIT" => Event::LocalCommit,
            "ROLLBACK" => Event::Rollback,
            "PUSH_OK" => Event::PushOk,
            "PUSH_FAILED" => Event::PushFailed,
            "FETCH_OK" => Event::FetchOk,
            "FETCH_FAILED" => Event::FetchFailed,
            other => panic!("unknown event {other} in the machine file"),
        }
    }

    fn action_names(actions: &[Action]) -> Vec<&'static str> {
        actions.iter().map(|a| a.name()).collect()
    }

    /// Every (state, event, case) of the machine file gives the same transition in code, and
    /// every event the file lists as ignored is ignored.
    #[test]
    fn code_matches_the_machine_file() {
        let spec = spec();
        let all_cases: Vec<Value> = ["none", "t1"]
            .iter()
            .flat_map(|r| ["missing", "t1", "t2"].map(|s| serde_json::json!([r, s])))
            .collect();
        let events = [
            "ENTER",
            "BEGIN_WRITE",
            "LOCAL_COMMIT",
            "ROLLBACK",
            "PUSH_OK",
            "PUSH_FAILED",
            "FETCH_OK",
            "FETCH_FAILED",
        ];
        let mut checked = 0;
        for (name, node) in spec["states"].as_object().unwrap() {
            let Some(state) = state_of(name) else {
                continue;
            };
            let cases = node["meta"]["cases"]
                .as_array()
                .cloned()
                .unwrap_or_else(|| vec![serde_json::json!(["none", "missing"])]);
            for event in events {
                let ignored = node["meta"]["ignores"].get(event).is_some();
                assert_eq!(
                    ignored,
                    node["on"].get(event).is_none(),
                    "{name}/{event}: on vs ignores"
                );
                for case in &cases {
                    let (rec, sto) = concrete(case);
                    let got = step(state, rec.as_ref(), &event_for(event, &sto));
                    let want = expected(&spec, name, event, case);
                    match (got, want) {
                        (None, None) => {}
                        (Some(g), Some((ids, to, actions))) => {
                            assert_eq!(g.ids, ids, "{name}/{event}/{case}: ids");
                            assert_eq!(Some(g.to), state_of(&to), "{name}/{event}/{case}: target");
                            assert_eq!(
                                action_names(&g.actions),
                                actions,
                                "{name}/{event}/{case}: actions"
                            );
                            checked += 1;
                        }
                        (g, w) => panic!("{name}/{event}/{case}: code {g:?}, spec {w:?}"),
                    }
                }
            }
        }
        // The spec has 20 transitions; ENTER ones fan out per case.
        assert!(checked >= 20, "only {checked} transitions compared");
        assert!(all_cases.len() == 6);
    }

    #[test]
    fn every_transition_id_in_the_file_is_reachable_in_code() {
        let spec = spec();
        let mut seen = std::collections::BTreeSet::new();
        let events = [
            "ENTER",
            "BEGIN_WRITE",
            "LOCAL_COMMIT",
            "ROLLBACK",
            "PUSH_OK",
            "PUSH_FAILED",
            "FETCH_OK",
            "FETCH_FAILED",
        ];
        for state in [
            State::Absent,
            State::Clean,
            State::Writing,
            State::Dirty,
            State::Stale,
        ] {
            for event in events {
                for rec in [None, Some(tok("t1"))] {
                    for sto in [None, Some(tok("t1")), Some(tok("t2"))] {
                        if let Some(s) = step(state, rec.as_ref(), &event_for(event, &sto)) {
                            seen.extend(s.ids);
                        }
                    }
                }
            }
        }
        let mut in_file = std::collections::BTreeSet::new();
        for node in spec["states"].as_object().unwrap().values() {
            for list in node["on"].as_object().into_iter().flat_map(|o| o.values()) {
                for t in list.as_array().unwrap() {
                    in_file.insert(t["meta"]["id"].as_str().unwrap().to_string());
                }
            }
            for t in node["always"].as_array().into_iter().flatten() {
                in_file.insert(t["meta"]["id"].as_str().unwrap().to_string());
            }
        }
        let seen: std::collections::BTreeSet<String> = seen.into_iter().map(String::from).collect();
        assert_eq!(seen, in_file);
    }

    #[test]
    fn a_local_edit_cycle_returns_to_clean() {
        let t1 = tok("t1");
        let s = step(State::Clean, Some(&t1), &Event::BeginWrite).unwrap();
        assert_eq!(
            (s.to, action_names(&s.actions)),
            (State::Writing, vec!["markDirty"])
        );
        let s = step(State::Writing, Some(&t1), &Event::LocalCommit).unwrap();
        assert_eq!(s.to, State::Dirty);
        let s = step(State::Dirty, Some(&t1), &Event::PushOk).unwrap();
        assert_eq!(
            (s.to, action_names(&s.actions)),
            (State::Clean, vec!["recordToken", "clearDirty"])
        );
    }

    #[test]
    fn dirty_with_moved_storage_keeps_a_conflict_copy_before_refetching() {
        let s = step(
            State::Dirty,
            Some(&tok("t1")),
            &Event::Enter(Some(tok("t2"))),
        )
        .unwrap();
        assert_eq!(s.to, State::Stale);
        assert_eq!(
            action_names(&s.actions),
            vec!["keepConflictCopy", "fetchStorage"]
        );
    }

    #[test]
    fn dirty_never_loses_local_changes_without_a_copy() {
        for sto in [None, Some(tok("t1")), Some(tok("t2"))] {
            let s = step(State::Dirty, Some(&tok("t1")), &Event::Enter(sto)).unwrap();
            let destroys = s
                .actions
                .iter()
                .any(|a| matches!(a, Action::RemoveLocalFiles | Action::FetchStorage));
            if destroys {
                assert_eq!(s.actions[0], Action::KeepConflictCopy);
            }
        }
    }

    #[test]
    fn recovery_is_derived_from_disk() {
        let dirty = Record {
            token: Some(tok("t1")),
            dirty: true,
        };
        let clean = Record {
            token: Some(tok("t1")),
            dirty: false,
        };
        assert_eq!(recover(true, &dirty), State::Dirty);
        assert_eq!(recover(false, &Record::default()), State::Absent);
        assert_eq!(recover(true, &clean), State::Clean);
        // a local file with no record (a copy from before this machine): trust nothing
        // recorded, so the first ENTER sees "moved" and storage wins
        assert_eq!(recover(true, &Record::default()), State::Clean);
    }

    #[test]
    fn record_round_trips_and_a_missing_file_is_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        assert_eq!(Record::load(&path).unwrap(), Record::default());
        let rec = Record {
            token: Some(tok("abc")),
            dirty: true,
        };
        rec.save(&path).unwrap();
        assert_eq!(Record::load(&path).unwrap(), rec);
        fs::write(&path, b"{ not json").unwrap();
        assert!(
            Record::load(&path).is_err(),
            "a corrupt record must not read as a clean default"
        );
    }
}
