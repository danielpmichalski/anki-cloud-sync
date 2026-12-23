//! The working copy as a validated cache of storage (ADR-0015).
//!
//! This module is the pure part: states, events, actions and the transition function, plus the
//! small per-file record that survives a restart. It does no I/O besides reading and writing
//! that record. The machine is defined in `docs/state-machines/storage-cache.machine.json`,
//! which is authoritative; the conformance test at the bottom fails if the two drift apart.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;

use serde::Deserialize;
use serde::Serialize;

/// Opaque version of a stored file. Compared for equality only; it must change whenever the
/// content changes (Drive `md5Checksum`, Dropbox `content_hash`, S3 `ETag`, ...).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct VersionToken(pub String);

/// Opaque, backend-specific id of a stored file (Drive `fileId`, Dropbox `id`, S3 key + version,
/// ...). Recorded so later calls address the file directly and not by name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FileId(pub String);

/// A file as storage reported it after a fetch or push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredFile {
    pub id: Option<FileId>,
    /// `None` = unknown: the next ENTER sees "moved" and refetches.
    pub token: Option<VersionToken>,
}

impl StoredFile {
    pub fn unknown() -> Self {
        StoredFile {
            id: None,
            token: None,
        }
    }
}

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
    /// The storage lookup at ENTER failed. Fail the request, change nothing.
    EnterFailed,
    BeginWrite,
    LocalCommit,
    Rollback,
    /// Storage accepted the file. Carries the token from the upload response (`None` =
    /// unknown, which forces a refetch at the next ENTER).
    PushOk(Observation),
    PushFailed,
    /// The stored file replaced the local one. Carries the token read *before* the download
    /// (`None` = unknown or changed meanwhile, which forces a refetch at the next ENTER).
    FetchOk(Observation),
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

/// Transitions marked `reenter` in the machine file: the entry action runs again.
fn reenter(id: &str) -> bool {
    id == "sc.stale.enter.moved"
}

/// `Some` of the transition for `event` in `state`, or `None` when the machine ignores it
/// there. `recorded` is the token recorded at the last fetch or push.
pub fn step(state: State, recorded: Option<&VersionToken>, event: &Event) -> Option<Step> {
    use Action::*;
    use State::*;

    // `fetchStorage` is the entry action of stale: it runs when stale is entered from another
    // state, or re-entered on purpose (`reenter`). A plain self-transition (FETCH_FAILED,
    // ENTER_FAILED) does not run it, so a failed fetch never loops.
    let go = |id, to, actions: &[Action]| {
        let mut all = actions.to_vec();
        if to == Stale && (state != Stale || reenter(id)) {
            all.push(FetchStorage);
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
        (Clean, Event::EnterFailed) => go("sc.clean.enterFailed", Clean, &[LogError]),
        (Absent, Event::EnterFailed) => go("sc.absent.enterFailed", Absent, &[LogError]),
        (Dirty, Event::EnterFailed) => go("sc.dirty.enterFailed", Dirty, &[LogError]),
        (Stale, Event::EnterFailed) => go("sc.stale.enterFailed", Stale, &[LogError]),
        (Clean, Event::BeginWrite) => go("sc.clean.beginWrite", Writing, &[MarkDirty]),

        (Writing, Event::LocalCommit) => {
            go("sc.writing.localCommit", Dirty, &[Checkpoint, PushLocal])
        }
        (Writing, Event::Rollback) => go("sc.writing.rollback", Clean, &[DropHandle, ClearDirty]),

        (Dirty, Event::PushOk(_)) => go("sc.dirty.pushOk", Clean, &[RecordToken, ClearDirty]),
        (Dirty, Event::PushFailed) => go("sc.dirty.pushFailed", Dirty, &[LogError]),
        (Dirty, Event::Enter(seen)) => match compare(recorded, seen) {
            Storage::Same => go("sc.dirty.enter.same", Dirty, &[PushLocal]),
            // Conflict is transient: resolved in the same step.
            Storage::Moved => Some(Step {
                ids: vec!["sc.dirty.enter.moved", "sc.conflict.moved"],
                to: Stale,
                actions: vec![KeepConflictCopy, ClearDirty, FetchStorage],
            }),
            Storage::Gone => Some(Step {
                ids: vec!["sc.dirty.enter.gone", "sc.conflict.gone"],
                to: Absent,
                actions: vec![KeepConflictCopy, RemoveLocalFiles, ClearState],
            }),
        },

        (Stale, Event::FetchOk(_)) => go("sc.stale.fetchOk", Clean, &[RecordToken, ClearDirty]),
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
    /// Token seen at the last fetch or push. `None` = unknown: the next ENTER refetches.
    pub token: Option<VersionToken>,
    /// Storage id of the file (Drive `fileId`), so updates go by id and not by name.
    #[serde(default)]
    pub file_id: Option<FileId>,
    /// Set before the first local change, cleared after a successful push.
    pub dirty: bool,
}

impl Record {
    /// Apply the persisted effects of a step: `markDirty`, `clearDirty`, `recordToken`,
    /// `clearState`. `event` supplies the token for `recordToken`; `file_id` is what the
    /// backend reported for the file, if known.
    pub fn apply(&mut self, step: &Step, event: &Event, file_id: Option<FileId>) {
        for action in &step.actions {
            match action {
                Action::MarkDirty => self.dirty = true,
                Action::ClearDirty => self.dirty = false,
                Action::ClearState => *self = Record::default(),
                Action::RecordToken => {
                    if let Event::PushOk(t) | Event::FetchOk(t) = event {
                        self.token = t.clone();
                        if file_id.is_some() {
                            self.file_id = file_id.clone();
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

/// The result of [`recover`]: the state after a restart, what to do first, and whether to
/// warn loudly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recovery {
    pub state: State,
    pub actions: Vec<Action>,
    pub warning: Option<&'static str>,
}

/// The state after a restart. The disk decides whether a file exists; the first storage
/// observation is used only where the record cannot say (see `meta.recovery` in the machine
/// file).
pub fn recover(local_file_exists: bool, record: &Record, storage: &Observation) -> Recovery {
    let ok = |state, actions: &[Action]| Recovery {
        state,
        actions: actions.to_vec(),
        warning: None,
    };
    if !local_file_exists {
        // Whatever the record says, there is nothing to keep: drop it and refetch at ENTER.
        let warning = record
            .dirty
            .then_some("dirty record but no local file: unpushed changes are lost");
        return Recovery {
            state: State::Absent,
            actions: vec![Action::ClearState],
            warning,
        };
    }
    if record.dirty {
        return ok(State::Dirty, &[]);
    }
    if record.token.is_some() {
        return ok(State::Clean, &[]);
    }
    // A local file nobody recorded (copied before this machine existed, or the record was
    // lost, or an empty start): storage wins if it has a file, otherwise keep ours and push.
    match storage {
        Some(_) => ok(State::Stale, &[Action::FetchStorage]),
        None => Recovery {
            state: State::Dirty,
            actions: vec![Action::MarkDirty, Action::PushLocal],
            warning: Some("local file with no record and none in storage: pushing it"),
        },
    }
}

/// The per-user `state.json`: one record per file kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateFile {
    pub version: u32,
    pub collection: Record,
    #[serde(rename = "mediaIndex")]
    pub media_index: Record,
}

impl Default for StateFile {
    fn default() -> Self {
        StateFile {
            version: STATE_FILE_VERSION,
            collection: Record::default(),
            media_index: Record::default(),
        }
    }
}

const STATE_FILE_VERSION: u32 = 1;

/// One lock per state file path: the collection and the media index share the file.
fn lock_for(path: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let mut map = LOCKS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    map.entry(path.to_path_buf()).or_default().clone()
}

impl StateFile {
    /// Read the file. Missing is the default (nothing recorded); unreadable, corrupt or from
    /// a newer version is an error rather than a silent reset, because it may hold a dirty
    /// flag.
    pub fn load(path: &Path) -> io::Result<StateFile> {
        match fs::read(path) {
            Ok(bytes) => {
                let file: StateFile = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
                if file.version > STATE_FILE_VERSION {
                    return Err(io::Error::other(format!(
                        "state file version {} is newer than supported {STATE_FILE_VERSION}",
                        file.version
                    )));
                }
                Ok(file)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(StateFile::default()),
            Err(e) => Err(e),
        }
    }

    /// Write atomically: temp file, fsync, rename, fsync of the directory.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(&serde_json::to_vec_pretty(self).map_err(io::Error::other)?)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, path)?;
        if let Some(dir) = path.parent() {
            // best effort: not every platform can open a directory
            if let Ok(d) = fs::File::open(dir) {
                let _ = d.sync_all();
            }
        }
        Ok(())
    }

    /// Load, change and save under the per-user lock, so the collection and media index
    /// records cannot overwrite each other.
    pub fn update<R>(path: &Path, f: impl FnOnce(&mut StateFile) -> R) -> io::Result<R> {
        let lock = lock_for(path);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut file = StateFile::load(path)?;
        let out = f(&mut file);
        file.save(path)?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    fn tok(s: &str) -> VersionToken {
        VersionToken(s.into())
    }

    /// Every event name of the machine file. A new event in the file makes `event_for` panic.
    const EVENTS: [&str; 9] = [
        "ENTER",
        "ENTER_FAILED",
        "BEGIN_WRITE",
        "LOCAL_COMMIT",
        "ROLLBACK",
        "PUSH_OK",
        "PUSH_FAILED",
        "FETCH_OK",
        "FETCH_FAILED",
    ];

    /// The machine file, parsed. It lives in the repo's `docs/`, so these tests need the full
    /// checkout (not a packaged crate); a missing file is a hard failure, never a silent skip.
    fn spec() -> Value {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../docs/state-machines/storage-cache.machine.json");
        let bytes = fs::read(&path)
            .unwrap_or_else(|e| panic!("machine file {} unreadable: {e}", path.display()));
        serde_json::from_slice(&bytes).expect("machine file is not valid JSON")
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
        // xstate: entry actions run on entering from another state, or on `reenter`
        let enters = node != target || t["reenter"].as_bool() == Some(true);
        if let (true, Some(entry)) = (enters, spec["states"][&target]["entry"].as_array()) {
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
            "ENTER_FAILED" => Event::EnterFailed,
            "PUSH_OK" => Event::PushOk(None),
            "PUSH_FAILED" => Event::PushFailed,
            "FETCH_OK" => Event::FetchOk(None),
            "FETCH_FAILED" => Event::FetchFailed,
            other => panic!("unknown event {other} in the machine file"),
        }
    }

    fn action_names(actions: &[Action]) -> Vec<&'static str> {
        actions.iter().map(|a| a.name()).collect()
    }

    /// Every (state, event, case) of the machine file gives the same transition in code, and
    /// every event the file lists as ignored is ignored. Targets, ids, actions and `reenter`
    /// entry actions are compared; `meta.invariants` are checked only by `scripts/fsm.mjs`.
    #[test]
    fn code_matches_the_machine_file() {
        let spec = spec();
        let mut checked = 0;
        let mut want_checked = 0;
        for (name, node) in spec["states"].as_object().unwrap() {
            let Some(state) = state_of(name) else {
                continue;
            };
            let cases = node["meta"]["cases"]
                .as_array()
                .cloned()
                .unwrap_or_else(|| vec![serde_json::json!(["none", "missing"])]);
            for event in EVENTS {
                if node["on"].get(event).is_some() {
                    want_checked += cases.len();
                }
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
        // Every (state, event, case) the file defines was compared, none skipped.
        assert_eq!(checked, want_checked, "compared vs defined transitions");
        assert!(checked > 0);
    }

    #[test]
    fn every_transition_id_in_the_file_is_reachable_in_code() {
        let spec = spec();
        let mut seen = std::collections::BTreeSet::new();
        for state in [
            State::Absent,
            State::Clean,
            State::Writing,
            State::Dirty,
            State::Stale,
        ] {
            for event in EVENTS {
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
        let s = step(State::Dirty, Some(&t1), &Event::PushOk(Some(tok("t2")))).unwrap();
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
            vec!["keepConflictCopy", "clearDirty", "fetchStorage"]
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
    fn fetch_failed_never_triggers_another_fetch() {
        let s = step(State::Stale, Some(&tok("t1")), &Event::FetchFailed).unwrap();
        assert_eq!(
            (s.to, action_names(&s.actions)),
            (State::Stale, vec!["logError"])
        );
        let s = step(State::Stale, Some(&tok("t1")), &Event::EnterFailed).unwrap();
        assert_eq!(
            (s.to, action_names(&s.actions)),
            (State::Stale, vec!["logError"])
        );
        // a real retry (ENTER, storage still moved) does fetch
        let s = step(
            State::Stale,
            Some(&tok("t1")),
            &Event::Enter(Some(tok("t2"))),
        )
        .unwrap();
        assert_eq!(action_names(&s.actions), vec!["fetchStorage"]);
    }

    /// (state, recorded token, event) -> (target, action names, transition ids)
    fn run_step(
        state: State,
        rec: Option<&str>,
        event: Event,
    ) -> (State, Vec<&'static str>, Vec<&'static str>) {
        let rec = rec.map(tok);
        let s = step(state, rec.as_ref(), &event).expect("the machine handles this event");
        (s.to, action_names(&s.actions), s.ids)
    }

    #[test]
    fn stale_enter_same_moved_and_gone() {
        // storage is back at the recorded version: the local copy is good
        let (to, actions, ids) = run_step(State::Stale, Some("t1"), Event::Enter(Some(tok("t1"))));
        assert_eq!(
            (to, actions, ids),
            (State::Clean, vec![], vec!["sc.stale.enter.same"])
        );
        // moved again: fetch again (re-entry runs the entry action)
        let (to, actions, _) = run_step(State::Stale, Some("t1"), Event::Enter(Some(tok("t2"))));
        assert_eq!((to, actions), (State::Stale, vec!["fetchStorage"]));
        // storage lost the file: nothing to fetch, forget everything
        let (to, actions, _) = run_step(State::Stale, Some("t1"), Event::Enter(None));
        assert_eq!(
            (to, actions),
            (State::Absent, vec!["removeLocalFiles", "clearState"])
        );
    }

    #[test]
    fn clean_enter_gone_is_the_destructive_path() {
        let (to, actions, ids) = run_step(State::Clean, Some("t1"), Event::Enter(None));
        assert_eq!(to, State::Absent);
        assert_eq!(
            actions,
            vec!["dropHandle", "removeLocalFiles", "clearState"]
        );
        assert_eq!(ids, vec!["sc.clean.enter.gone"]);
        // only a *recorded* token can be gone: with nothing recorded, an empty storage is "same"
        let (to, actions, _) = run_step(State::Clean, None, Event::Enter(None));
        assert_eq!((to, actions), (State::Clean, vec![]));
    }

    #[test]
    fn dirty_enter_gone_keeps_a_copy_before_removing() {
        let (to, actions, ids) = run_step(State::Dirty, Some("t1"), Event::Enter(None));
        assert_eq!(to, State::Absent);
        assert_eq!(
            actions,
            vec!["keepConflictCopy", "removeLocalFiles", "clearState"]
        );
        assert_eq!(ids, vec!["sc.dirty.enter.gone", "sc.conflict.gone"]);
    }

    #[test]
    fn a_failed_push_stays_dirty_and_a_rollback_clears_the_flag() {
        let (to, actions, _) = run_step(State::Dirty, Some("t1"), Event::PushFailed);
        assert_eq!((to, actions), (State::Dirty, vec!["logError"]));
        let (to, actions, _) = run_step(State::Writing, Some("t1"), Event::Rollback);
        assert_eq!(
            (to, actions),
            (State::Clean, vec!["dropHandle", "clearDirty"])
        );
        // a rollback record ends up clean
        let mut rec = Record {
            token: Some(tok("t1")),
            file_id: None,
            dirty: true,
        };
        let s = step(State::Writing, rec.token.as_ref(), &Event::Rollback).unwrap();
        rec.apply(&s, &Event::Rollback, None);
        assert!(!rec.dirty);
        assert_eq!(rec.token, Some(tok("t1")));
    }

    #[test]
    fn a_record_without_optional_fields_still_reads() {
        // `file_id` was added later: older state files do not have it
        let r: Record = serde_json::from_str(r#"{"token":"t1","dirty":true}"#).unwrap();
        assert_eq!(
            r,
            Record {
                token: Some(tok("t1")),
                file_id: None,
                dirty: true
            }
        );
        // `dirty` is the safety flag: a record that omits it is rejected, not read as clean
        assert!(serde_json::from_str::<Record>(r#"{"token":"t1"}"#).is_err());
    }

    #[test]
    fn a_failed_lookup_changes_nothing_in_any_state() {
        for (state, rec) in [
            (State::Absent, None),
            (State::Clean, Some(tok("t1"))),
            (State::Dirty, Some(tok("t1"))),
            (State::Stale, Some(tok("t1"))),
        ] {
            let s = step(state, rec.as_ref(), &Event::EnterFailed).unwrap();
            assert_eq!(s.to, state);
            assert_eq!(action_names(&s.actions), vec!["logError"]);
        }
        assert!(step(State::Writing, None, &Event::EnterFailed).is_none());
    }

    #[test]
    fn a_conflict_clears_the_dirty_flag_after_keeping_the_copy() {
        let mut rec = Record {
            token: Some(tok("t1")),
            file_id: Some(FileId("f".into())),
            dirty: true,
        };
        let ev = Event::Enter(Some(tok("t2")));
        let s = step(State::Dirty, rec.token.as_ref(), &ev).unwrap();
        rec.apply(&s, &ev, None);
        assert!(
            !rec.dirty,
            "the renamed copy is not the working copy any more"
        );
        assert_eq!(s.to, State::Stale);
        // storage deleted the file: everything forgotten
        let mut rec = Record {
            token: Some(tok("t1")),
            file_id: Some(FileId("f".into())),
            dirty: true,
        };
        let ev = Event::Enter(None);
        let s = step(State::Dirty, rec.token.as_ref(), &ev).unwrap();
        rec.apply(&s, &ev, None);
        assert_eq!(rec, Record::default());
    }

    #[test]
    fn events_carry_the_recorded_token() {
        let mut rec = Record {
            token: Some(tok("t1")),
            file_id: None,
            dirty: true,
        };
        let ev = Event::PushOk(Some(tok("t9")));
        let s = step(State::Dirty, rec.token.as_ref(), &ev).unwrap();
        rec.apply(&s, &ev, Some(FileId("f1".into())));
        assert_eq!(
            rec,
            Record {
                token: Some(tok("t9")),
                file_id: Some(FileId("f1".into())),
                dirty: false
            }
        );
        // an unknown token is recorded as unknown: the next ENTER sees "moved" and refetches
        let ev = Event::FetchOk(None);
        let s = step(State::Stale, rec.token.as_ref(), &ev).unwrap();
        rec.apply(&s, &ev, None);
        assert_eq!(rec.token, None);
        let s = step(
            State::Clean,
            rec.token.as_ref(),
            &Event::Enter(Some(tok("t9"))),
        )
        .unwrap();
        assert_eq!(s.to, State::Stale);
    }

    #[test]
    fn recovery_lets_the_disk_decide() {
        let tokened = Record {
            token: Some(tok("t1")),
            file_id: None,
            dirty: false,
        };
        let dirty = Record {
            dirty: true,
            ..tokened.clone()
        };
        let sto = Some(tok("t1"));
        // no local file: absent whatever the record says; a dirty record warns
        let r = recover(false, &tokened, &sto);
        assert_eq!(
            (r.state, r.actions, r.warning),
            (State::Absent, vec![Action::ClearState], None)
        );
        let r = recover(false, &dirty, &sto);
        assert_eq!(r.state, State::Absent);
        assert!(r.warning.is_some());
        assert_eq!(
            recover(false, &Record::default(), &None).state,
            State::Absent
        );
        // local file with a record
        assert_eq!(recover(true, &dirty, &sto).state, State::Dirty);
        assert_eq!(recover(true, &tokened, &sto).state, State::Clean);
        // local file, no record: storage has one -> storage wins
        let r = recover(true, &Record::default(), &sto);
        assert_eq!(
            (r.state, r.actions),
            (State::Stale, vec![Action::FetchStorage])
        );
        // local file, no record, storage has none -> keep and push, with a warning
        let r = recover(true, &Record::default(), &None);
        assert_eq!(r.state, State::Dirty);
        assert_eq!(r.actions, vec![Action::MarkDirty, Action::PushLocal]);
        assert!(r.warning.is_some());
    }

    #[test]
    fn state_file_round_trips_and_a_missing_file_is_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        assert_eq!(StateFile::load(&path).unwrap(), StateFile::default());
        let file = StateFile {
            collection: Record {
                token: Some(tok("abc")),
                file_id: Some(FileId("id1".into())),
                dirty: true,
            },
            ..StateFile::default()
        };
        file.save(&path).unwrap();
        assert_eq!(StateFile::load(&path).unwrap(), file);
        assert!(!dir.path().join("state.json.tmp").exists());
        fs::write(&path, b"{ not json").unwrap();
        assert!(
            StateFile::load(&path).is_err(),
            "a corrupt file must not read as a clean default"
        );
        fs::write(&path, br#"{"version":99,"collection":{"token":null,"dirty":false},"mediaIndex":{"token":null,"dirty":false}}"#).unwrap();
        assert!(
            StateFile::load(&path).is_err(),
            "a newer version is refused"
        );
    }

    #[test]
    fn concurrent_updates_of_both_records_do_not_overwrite_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let handles: Vec<_> = (0..16)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    StateFile::update(&path, |f| {
                        if i % 2 == 0 {
                            f.collection.dirty = true;
                        } else {
                            f.media_index.dirty = true;
                        }
                    })
                    .unwrap();
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let f = StateFile::load(&path).unwrap();
        assert!(f.collection.dirty && f.media_index.dirty);
    }
}
