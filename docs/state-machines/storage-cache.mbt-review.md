# Model-Based Test Design and Model Review — storage-cache state machine

## 1. Document control

| Item | Value |
|---|---|
| Test basis (authoritative) | `docs/state-machines/storage-cache.machine.json` (XState, `meta.version` 1) |
| Derived artefact | `docs/state-machines/storage-cache.mmd` (generated, matches the 20 transitions in the JSON) |
| Related | `docs/decisions/0015-treat-the-local-working-copy-as-a-validated-cache-of-storage.md` (Status: Proposed), ADR-0013 |
| Code read for comparison | `rslib/src/sync/http_server/user.rs` (whole file), grep of `handlers.rs` / `mod.rs` |
| Date | 2026-12-02 |
| Author | Model-Based Tester agent (ISTQB-based) |
| Version / status | 0.1 / Draft |
| Not done | `node scripts/fsm.mjs check` was not run (no shell). No test was executed. Machine JSON and code are unchanged. |

ID note: the basis has no `AC-` IDs and this role may not create them. The basis is referenced by its native element IDs
(`sc.<state>.<event>` transition IDs, `inv.*` invariants, `meta.*` sections) and ADR-0015 sections. Wherever other roles'
documents exist they would be referenced as-is; none were provided.

## 2. MBT objectives, scope and abstraction level

**Objectives**
1. Statically test the model (completeness, determinism, reachability, livelock, guard/case consistency, truth of every `ignores` justification, invariants).
2. Derive abstract test cases: all transitions (0-switch), risk-selected transition pairs (1-switch), every state x guard case, and every event x state cell that is declared ignored.
3. Probe the spec gaps that the model cannot express (crash recovery, concurrency, failure of persisted actions) with risk-driven abstract tests whose oracle is a safety property, not a transition.

**Scope.** One instance of the machine (one user, one file kind). `collection` and `mediaIndex` use the same machine, so it is modelled once. Test level: component / integration of the cache layer with a fake `StorageBackend` that returns `Option<VersionToken>`, fetch and commit.

**Abstraction (deliberately left out):** sync protocol steps inside a unit of work; handle eviction / idle expiry (ADR "not decided"); contents of `media/`; provider specifics; auth. Time (debounce of ENTER, backoff) is not modelled because the basis does not model it (see F-MBT-15).

**Model types**
| Concern | Model | Why |
|---|---|---|
| Lifecycle of the working copy | MDL-MBT-01 state machine | states, events, guards, actions are exactly what the spec is |
| ENTER outcome per (state, recorded token, observation) | MDL-MBT-02 decision tables DT-MBT-01, DT-MBT-02 | the guards are a pure function of a 2-attribute input, a table shows completeness and overlap at a glance |

## 3. Test basis inventory

| Basis ID | Summary | Modelled in | Notes |
|---|---|---|---|
| sc.absent / sc.clean / sc.writing / sc.dirty / sc.stale / sc.conflict | 6 states | S-MBT-01..06 | conflict is `transient` with `always` |
| 20 transition IDs `sc.*.*` | see 5.1 | T-MBT-01..20 | one to one |
| 37 `meta.ignores` entries | declared-ignored event x state cells | T-MBT-21..57 | see 5.3 |
| `meta.guards` storageSame/Gone/Moved | partition of 6 (recorded, observation) pairs | DT-MBT-01/02 | |
| `meta.cases` (per state) | 25 state x case cells (3+6+6+6+4) | DT-MBT-01/02 | writing has none (ENTER ignored) |
| inv.storageWins ... inv.singleOwner | 10 invariants | checked in 6.2 | 2 have `check: null` |
| `meta.recovery` | state derived from disk after restart | TC-MBT-39..43 | not part of the statechart |
| ADR-0015 entry events, rules | validated at ENTER only, handle kept between entries | context | differences in F-MBT-16 |

## 4. Assumptions

| ID | Assumption | Affects |
|---|---|---|
| ASM-MBT-01 | Events are delivered one at a time per instance (run to completion), but `pushLocal` / `fetchStorage` are asynchronous and report later via PUSH_* / FETCH_*. | all |
| ASM-MBT-02 | A guard reads the observation carried by the triggering ENTER; `conflict.always` reads the observation of the ENTER that led to it. Context holds only `recordedToken`. | T-MBT-19, 20 |
| ASM-MBT-03 | "ignored" means: state unchanged, no action, no state-file write. Whether the caller gets an error is not specified (see F-MBT-15). | T-MBT-21..57 |
| ASM-MBT-04 | The "none" recorded token with observation t1 or t2 are equivalent partitions (the token value is unknowable). Both kept because the spec lists both. | DT-MBT-01 |
| ASM-MBT-05 | `recordToken` stores the token returned by the version check that led to the fetch (fetch/commit return `()`, ADR section "What a storage backend must provide"). | T-MBT-09, 14 |
| ASM-MBT-06 | A metadata-call error at ENTER is not an observation. The basis has no event for it (F-MBT-02). | TC-MBT-49 |

## 5. Models

### MDL-MBT-01 — Working copy vs storage (state machine)

```mermaid
stateDiagram-v2
  [*] --> absent
  absent --> clean : T01 ENTER [same]
  absent --> stale : T02 ENTER [moved]
  clean --> clean : T03 ENTER [same]
  clean --> stale : T04 ENTER [moved] / dropHandle
  clean --> absent : T05 ENTER [gone] / dropHandle, removeLocalFiles, clearState
  clean --> writing : T06 BEGIN_WRITE / markDirty
  writing --> dirty : T07 LOCAL_COMMIT / checkpoint, pushLocal
  writing --> clean : T08 ROLLBACK / dropHandle, clearDirty
  dirty --> clean : T09 PUSH_OK / recordToken, clearDirty
  dirty --> dirty : T10 PUSH_FAILED / logError
  dirty --> dirty : T11 ENTER [same] / pushLocal
  dirty --> conflict : T12 ENTER [moved]
  dirty --> conflict : T13 ENTER [gone]
  stale --> clean : T14 FETCH_OK / recordToken, clearDirty
  stale --> stale : T15 FETCH_FAILED / logError
  stale --> clean : T16 ENTER [same]
  stale --> stale : T17 ENTER [moved] (reenter, fetchStorage)
  stale --> absent : T18 ENTER [gone] / removeLocalFiles, clearState
  conflict --> absent : T19 [gone] / keepConflictCopy, removeLocalFiles, clearState
  conflict --> stale : T20 [moved] / keepConflictCopy
```
(T01 = T-MBT-01 etc. `stale` has entry action `fetchStorage`.)

**States** (all reachable; counts: 6)
| ID | State | Basis | Final? | Exits |
|---|---|---|---|---|
| S-MBT-01 | absent (initial) | sc.absent | no | T01, T02 |
| S-MBT-02 | clean | sc.clean | no | T03-T06 |
| S-MBT-03 | writing | sc.writing | no | T07, T08 (both external events) |
| S-MBT-04 | dirty | sc.dirty | no | T09-T13 |
| S-MBT-05 | stale | sc.stale | no | T14-T18 |
| S-MBT-06 | conflict (transient) | sc.conflict | no | T19, T20 (`always`) |

**Transitions** (counts: 20)
| ID | Basis ID | From | Event [guard] | To | Actions |
|---|---|---|---|---|---|
| T-MBT-01 | sc.absent.enter.empty | S01 | ENTER [storageSame] | S02 | - |
| T-MBT-02 | sc.absent.enter.fetch | S01 | ENTER [storageMoved] | S05 | (entry) fetchStorage |
| T-MBT-03 | sc.clean.enter.same | S02 | ENTER [storageSame] | S02 | - |
| T-MBT-04 | sc.clean.enter.moved | S02 | ENTER [storageMoved] | S05 | dropHandle, (entry) fetchStorage |
| T-MBT-05 | sc.clean.enter.gone | S02 | ENTER [storageGone] | S01 | dropHandle, removeLocalFiles, clearState |
| T-MBT-06 | sc.clean.beginWrite | S02 | BEGIN_WRITE | S03 | markDirty |
| T-MBT-07 | sc.writing.localCommit | S03 | LOCAL_COMMIT | S04 | checkpoint, pushLocal |
| T-MBT-08 | sc.writing.rollback | S03 | ROLLBACK | S02 | dropHandle, clearDirty |
| T-MBT-09 | sc.dirty.pushOk | S04 | PUSH_OK | S02 | recordToken, clearDirty |
| T-MBT-10 | sc.dirty.pushFailed | S04 | PUSH_FAILED | S04 | logError |
| T-MBT-11 | sc.dirty.enter.same | S04 | ENTER [storageSame] | S04 | pushLocal |
| T-MBT-12 | sc.dirty.enter.moved | S04 | ENTER [storageMoved] | S06 | - |
| T-MBT-13 | sc.dirty.enter.gone | S04 | ENTER [storageGone] | S06 | - |
| T-MBT-14 | sc.stale.fetchOk | S05 | FETCH_OK | S02 | recordToken, clearDirty |
| T-MBT-15 | sc.stale.fetchFailed | S05 | FETCH_FAILED | S05 | logError |
| T-MBT-16 | sc.stale.enter.same | S05 | ENTER [storageSame] | S02 | - |
| T-MBT-17 | sc.stale.enter.moved | S05 | ENTER [storageMoved] (reenter) | S05 | (entry) fetchStorage |
| T-MBT-18 | sc.stale.enter.gone | S05 | ENTER [storageGone] | S01 | removeLocalFiles, clearState |
| T-MBT-19 | sc.conflict.gone | S06 | always [storageGone] | S01 | keepConflictCopy, removeLocalFiles, clearState |
| T-MBT-20 | sc.conflict.moved | S06 | always [storageMoved] | S05 | keepConflictCopy, (entry) fetchStorage |

### 5.2 MDL-MBT-02 — ENTER decision tables

Observation pairs (recorded, storage): none/missing, none/t1, none/t2, t1/missing, t1/t1, t1/t2. Guards partition them exactly:
same = {none/missing, t1/t1}; gone = {t1/missing}; moved = {none/t1, none/t2, t1/t2}.

**DT-MBT-01 (ENTER, 21 columns)**
| (recorded/obs) | absent | clean | dirty | stale |
|---|---|---|---|---|
| none/missing | T01 -> clean | T03 -> clean | T11 -> dirty (push) | T16 -> clean |
| none/t1 | T02 -> stale | T04 -> stale | T12 -> conflict | T17 -> stale (refetch) |
| none/t2 | T02 -> stale | T04 -> stale | T12 -> conflict | T17 -> stale (refetch) |
| t1/missing | n/a (absent has no token) | T05 -> absent | T13 -> conflict | T18 -> absent |
| t1/t1 | n/a | T03 -> clean | T11 -> dirty (push) | T16 -> clean |
| t1/t2 | n/a | T04 -> stale | T12 -> conflict | T17 -> stale (refetch) |

Columns: absent 3, clean 6, dirty 6, stale 6 = 21 (DT-MBT-01). writing: ENTER ignored (no cases).

**DT-MBT-02 (conflict resolution, 4 columns)**: none/t1 -> T20, none/t2 -> T20, t1/t2 -> T20, t1/missing -> T19. (Same-cases are unreachable in conflict, because conflict is only entered by T12/T13.)

### 5.3 Declared-ignored cells (invalid / unspecified transitions), 37

| State | Ignored events (T-MBT IDs) | Count |
|---|---|---|
| absent | BEGIN_WRITE 21, LOCAL_COMMIT 22, ROLLBACK 23, PUSH_OK 24, PUSH_FAILED 25, FETCH_OK 26, FETCH_FAILED 27 | 7 |
| clean | LOCAL_COMMIT 28, ROLLBACK 29, PUSH_OK 30, PUSH_FAILED 31, FETCH_OK 32, FETCH_FAILED 33 | 6 |
| writing | ENTER 34, BEGIN_WRITE 35, PUSH_OK 36, PUSH_FAILED 37, FETCH_OK 38, FETCH_FAILED 39 | 6 |
| dirty | BEGIN_WRITE 40, LOCAL_COMMIT 41, ROLLBACK 42, FETCH_OK 43, FETCH_FAILED 44 | 5 |
| stale | BEGIN_WRITE 45, LOCAL_COMMIT 46, ROLLBACK 47, PUSH_OK 48, PUSH_FAILED 49 | 5 |
| conflict | ENTER 50, BEGIN_WRITE 51, LOCAL_COMMIT 52, ROLLBACK 53, PUSH_OK 54, PUSH_FAILED 55, FETCH_OK 56, FETCH_FAILED 57 (all "transient") | 8 |

Completeness check: 6 states x 8 events = 48 cells = 11 handled (1+2+2+3+3+0) + 37 ignored. Complete. No cell is both handled and ignored.

### 5.4 Machine-readable model

```yaml
model: MDL-MBT-01
source: storage-cache.machine.json (meta.version 1)
initial: S-MBT-01
states:
  S-MBT-01: {name: absent,   basis: sc.absent}
  S-MBT-02: {name: clean,    basis: sc.clean}
  S-MBT-03: {name: writing,  basis: sc.writing}
  S-MBT-04: {name: dirty,    basis: sc.dirty}
  S-MBT-05: {name: stale,    basis: sc.stale, entry: [fetchStorage]}
  S-MBT-06: {name: conflict, basis: sc.conflict, transient: true}
final: []
guards:            # (recorded, observation)
  storageSame:  [[none, missing], [t1, t1]]
  storageGone:  [[t1, missing]]
  storageMoved: [[none, t1], [none, t2], [t1, t2]]
transitions:
  - {id: T-MBT-01, from: S-MBT-01, to: S-MBT-02, event: ENTER, guard: storageSame,  action: [],                        source: sc.absent.enter.empty}
  - {id: T-MBT-02, from: S-MBT-01, to: S-MBT-05, event: ENTER, guard: storageMoved, action: [],                        source: sc.absent.enter.fetch}
  - {id: T-MBT-03, from: S-MBT-02, to: S-MBT-02, event: ENTER, guard: storageSame,  action: [],                        source: sc.clean.enter.same}
  - {id: T-MBT-04, from: S-MBT-02, to: S-MBT-05, event: ENTER, guard: storageMoved, action: [dropHandle],               source: sc.clean.enter.moved}
  - {id: T-MBT-05, from: S-MBT-02, to: S-MBT-01, event: ENTER, guard: storageGone,  action: [dropHandle, removeLocalFiles, clearState], source: sc.clean.enter.gone}
  - {id: T-MBT-06, from: S-MBT-02, to: S-MBT-03, event: BEGIN_WRITE, action: [markDirty],           source: sc.clean.beginWrite}
  - {id: T-MBT-07, from: S-MBT-03, to: S-MBT-04, event: LOCAL_COMMIT, action: [checkpoint, pushLocal], source: sc.writing.localCommit}
  - {id: T-MBT-08, from: S-MBT-03, to: S-MBT-02, event: ROLLBACK, action: [dropHandle, clearDirty],   source: sc.writing.rollback}
  - {id: T-MBT-09, from: S-MBT-04, to: S-MBT-02, event: PUSH_OK, action: [recordToken, clearDirty],    source: sc.dirty.pushOk}
  - {id: T-MBT-10, from: S-MBT-04, to: S-MBT-04, event: PUSH_FAILED, action: [logError],               source: sc.dirty.pushFailed}
  - {id: T-MBT-11, from: S-MBT-04, to: S-MBT-04, event: ENTER, guard: storageSame,  action: [pushLocal], source: sc.dirty.enter.same}
  - {id: T-MBT-12, from: S-MBT-04, to: S-MBT-06, event: ENTER, guard: storageMoved, action: [],         source: sc.dirty.enter.moved}
  - {id: T-MBT-13, from: S-MBT-04, to: S-MBT-06, event: ENTER, guard: storageGone,  action: [],         source: sc.dirty.enter.gone}
  - {id: T-MBT-14, from: S-MBT-05, to: S-MBT-02, event: FETCH_OK, action: [recordToken, clearDirty],   source: sc.stale.fetchOk}
  - {id: T-MBT-15, from: S-MBT-05, to: S-MBT-05, event: FETCH_FAILED, action: [logError],              source: sc.stale.fetchFailed}
  - {id: T-MBT-16, from: S-MBT-05, to: S-MBT-02, event: ENTER, guard: storageSame,  action: [],         source: sc.stale.enter.same}
  - {id: T-MBT-17, from: S-MBT-05, to: S-MBT-05, event: ENTER, guard: storageMoved, reenter: true, action: [], source: sc.stale.enter.moved}
  - {id: T-MBT-18, from: S-MBT-05, to: S-MBT-01, event: ENTER, guard: storageGone,  action: [removeLocalFiles, clearState], source: sc.stale.enter.gone}
  - {id: T-MBT-19, from: S-MBT-06, to: S-MBT-01, event: always, guard: storageGone, action: [keepConflictCopy, removeLocalFiles, clearState], source: sc.conflict.gone}
  - {id: T-MBT-20, from: S-MBT-06, to: S-MBT-05, event: always, guard: storageMoved, action: [keepConflictCopy], source: sc.conflict.moved}
ignored:   # T-MBT-21..57, (state: [events]); semantics of "ignored" unspecified, ASM-MBT-03
  S-MBT-01: [BEGIN_WRITE, LOCAL_COMMIT, ROLLBACK, PUSH_OK, PUSH_FAILED, FETCH_OK, FETCH_FAILED]
  S-MBT-02: [LOCAL_COMMIT, ROLLBACK, PUSH_OK, PUSH_FAILED, FETCH_OK, FETCH_FAILED]
  S-MBT-03: [ENTER, BEGIN_WRITE, PUSH_OK, PUSH_FAILED, FETCH_OK, FETCH_FAILED]
  S-MBT-04: [BEGIN_WRITE, LOCAL_COMMIT, ROLLBACK, FETCH_OK, FETCH_FAILED]
  S-MBT-05: [BEGIN_WRITE, LOCAL_COMMIT, ROLLBACK, PUSH_OK, PUSH_FAILED]
  S-MBT-06: [ENTER, BEGIN_WRITE, LOCAL_COMMIT, ROLLBACK, PUSH_OK, PUSH_FAILED, FETCH_OK, FETCH_FAILED]
```

## 6. Model validation (static testing of the model)

### 6.1 Result summary
| Check | Result |
|---|---|
| Well-formed; guards named in every ENTER branch exist | pass |
| Every state reachable from `absent`; every transition reachable | pass (witnesses: TC-MBT-01..11) |
| Non-final states have an exit | pass; `writing` exits depend on events produced outside the model (F-MBT-10) |
| Event x state completeness | pass, 48/48 cells (11 handled + 37 ignored) |
| Guard determinism / overlap | pass, guards partition the 6 pairs exactly; every ENTER branch set is exhaustive for its state's `cases` |
| `meta.cases` vs guards | consistent for absent (3), clean (6), dirty (6), stale (6), conflict (4 = dirty moved + gone). Redundant: none/t1 and none/t2 (ASM-MBT-04) |
| Conflict has no unguarded fallback | fragile: stuck if no guard matches (F-MBT-14) |
| Livelock | no tight loop in the model (`stale.fetchFailed` has no `reenter`, so entry does not re-run; retries need ENTER). Unbounded retry and amplification exist at system level (F-MBT-12) |
| `ignores` justifications true? | 13 of 37 sound, 16 async-completion cells false or unsafe, 8 conflict cells true only under run-to-completion; see 6.3 |
| Semantic: implementation vs spec | 7 of 8 events and 6 of 11 actions are `planned`; the implemented parts differ in places (F-MBT-07, 09, 11) |

### 6.2 Findings

| ID | Kind | Severity | Element | Finding | Suggestion |
|---|---|---|---|---|---|
| F-MBT-01 | semantic | High | T-MBT-20 then T-MBT-16 | `conflict.moved` renames the local file aside but keeps `recordedToken = t1` (case t1/t2). If storage then returns to t1 (restore of a Drive revision, a revert), `stale.enter.same` goes to `clean` with **no local file**. The next open creates an empty collection that is treated as "equal to t1"; the next write pushes it over the real t1 content. Data loss in storage. | Clear the recorded token (`clearState` minus conflict copy) in `conflict.moved`, so that (none,t1) is `moved`; or add a "local file exists" condition to `storageSame` in `stale`. |
| F-MBT-02 | semantic | High | T-MBT-05, 18, 19; ENTER | A "gone" decision deletes the last remaining copy (storage lost it, local is the only one) with no keep-aside, except in conflict. `Option::None` = "missing" is trusted although a failing or partial metadata call (403/429/5xx, revoked OAuth, folder renamed, eventual consistency) must not look like "missing". The machine has no event or guard for "metadata call failed" (ENTER with unknown observation), so behaviour is unspecified, the most dangerous case being an error mapped to `None`. After T05, `absent` + (none,missing) gives an **empty clean copy** and the Anki client may be offered/forced to full-sync against an empty server. | Add `ENTER_FAILED` (stay in state, request fails, no destructive action). Keep a time-limited quarantine copy when removing a non-empty local file for `gone`. Make "gone" require a definitive not-found answer. |
| F-MBT-03 | semantic | High | ignores of PUSH_*/FETCH_* in absent, clean, writing, stale, conflict; T-MBT-11, 17 | The justification "no push/fetch in flight" is false. `pushLocal` and `fetchStorage` are asynchronous and not correlated with an instance of the state. (a) ENTER while push in flight: T11 starts a **second concurrent upload**; two pushes of a file that a later BEGIN_WRITE/checkpoint can modify give a **torn upload**. (b) ENTER while push already landed but PUSH_OK not yet processed: the new token looks `moved`, T12 -> conflict -> own data kept as a conflict copy, refetched; the late PUSH_OK is then ignored in `stale`. (c) ENTER while fetch in flight: T17 `reenter` starts a second fetch; T16 (back to same) or T18 (gone) leaves a fetch running whose late FETCH_OK/replace hits `clean`/`absent` where it is "ignored" but the file was already replaced, or recreates files in `absent`. (d) Duplicate or reordered completion events are accepted as valid in `dirty`/`stale` (`PUSH_FAILED -> PUSH_FAILED`). | Model in-flight work as substates (`dirty.pushing`/`dirty.idle`, `stale.fetching`/`stale.idle`) and serialise: ENTER waits or is rejected while an operation is in flight; give each operation an id and drop completions whose id is not current; push from a snapshot, never from the live file. |
| F-MBT-04 | semantic | High | T-MBT-07, inv.storageWins | `LOCAL_COMMIT` runs `pushLocal` without any storage check. ENTER validated storage at the start of the unit of work only (`inv.noValidationInsideAUnitOfWork`); a change in storage during the unit is overwritten. So "Local overrides storage only in dirty with an unchanged token" (inv.storageWins) is false for T07; the text also names `sc.dirty.pushOk` where the decision is really `sc.dirty.enter.same` and T07. The same window exists between the check and the push in T11 (ADR accepts, lists conditional writes as optional). | Guard T07/T11 with a re-check of the token immediately before the push (`[storageSame]` else conflict), and make conditional writes (`If-Match`, Drive `headRevisionId`) a required capability where the provider has it. Rewrite the invariant to say what is really guaranteed. |
| F-MBT-05 | semantic | High | T-MBT-09 `recordToken` | `commit` returns `()` ("fetch and commit are unchanged"), so the token after a push has to be read by a **second** metadata call. A third-party write between our push and that call is recorded as "ours". The copy is then `clean` at a token whose content we do not hold; our next push silently overwrites that write, and a later fetch is never triggered. For fetch (T14) the ADR admits the recorded and the downloaded token can differ. | `commit` and `fetch` must return the token of the object they wrote/read, or use the token observed before a conditional write. Define `recordToken` as exactly that. |
| F-MBT-06 | semantic | High | T-MBT-07, 12, 13, 19, 20 | The write is acknowledged to the client/MCP caller at `LOCAL_COMMIT`, before storage has it. While `dirty`, a read-only ENTER that sees a moved or deleted file takes `conflict` and discards the live data: "storage wins" removes **acknowledged** changes (sync clients then see USN/modtime mismatch and are pushed into a full sync). For `gone` (T13 -> T19) the user's only data is a `<name>.conflict-<ts>` file on the server's local disk (possibly ephemeral volume), nothing reads it again, and the next ENTER starts an empty `clean` copy. The ADR itself lists conflict-copy cleanup as open. | Decide the durability contract (acknowledge after PUSH_OK, or document an at-risk window). Store the conflict copy in the user's cloud storage or surface it to the user. Decide whether `dirty + gone` should instead push (local is newer than a deletion). |
| F-MBT-07 | semantic | High | T-MBT-08 `writing`, `LOCAL_COMMIT` | `writing` is described as "not yet durable in the local file". In WAL mode every SQLite commit inside the unit of work is already durable in the WAL; in `user.rs` `with_col_and_commit` runs `op()` (which commits through `transact`) before `commit_open_col()`. If the unit fails after a partial commit, or `checkpoint` fails after the SQLite commit, the model's only exit is ROLLBACK -> `clean` + `clearDirty` with `dropHandle`: local is then **ahead of storage but marked clean and not dirty**. A later `moved` observation (T04) refetches and discards it, `same` leaves it unpushed. Code today: on `op` error `with_col_and_commit` returns early, the handle stays open, nothing is marked. | Define failure inside LOCAL_COMMIT (`COMMIT_FAILED -> dirty` rather than ROLLBACK). ROLLBACK may only be used when the file is provably unchanged (compare file hash or `PRAGMA data_version` before `clearDirty`). |
| F-MBT-08 | semantic | Medium | meta.recovery, inv.recoverable | The recovery rule (absent if no file and no state file; dirty if state says dirty; clean otherwise) has holes: (1) state file present, local file missing (crash between `removeLocalFiles` and `clearState`, or after the T20 rename) is derived as `clean`, then see F-MBT-01 (empty collection resurrected); (2) local file present, no state file (new field, first deployment, crash before `recordToken`) -> `clean` with token none -> first ENTER sees none/t1 = `moved` -> `stale` and the local file, possibly holding uncommitted REST/MCP changes (the exact ADR context), is dropped **without a conflict copy** (F-MBT-17); (3) `dirty` flag stays true across T20 until T14, so a crash in `stale` is recovered as `dirty` without a local file; (4) the claim "a crashed write re-pushes identical content, harmless" is false when the push had succeeded: storage token differs from the recorded one -> T12 -> spurious conflict. The order of the file operation vs the state-file write for each action is not specified. | Add a per-action order table (state file write before/after file operation) and a recovery table covering all (state file x local file x dirty) combinations; test with crash injection at each step (TC-MBT-39..43). |
| F-MBT-09 | semantic | Medium | T-MBT-19, 20, 18; ADR "Entry events" | ADR: "A handle is dropped only by ... a Stale/Conflict result". The machine has `dropHandle` only in T04, T05, T08. T12/T13/T19/T20 and T17/T18 do not drop it, so after T20 an open handle may still refer to the renamed file, writes to the conflict copy, or `fetchStorage` replaces a file under an open connection. `keepConflictCopy` renames "the local file" only; WAL/SHM of a hot database stay behind next to the freshly fetched file (T20 has no `removeLocalFiles`), and a stale `-wal` applied to a different database file can corrupt it. | Add `dropHandle` to T12/T13 or to T19/T20 (and T17/T18); make `keepConflictCopy` move all sidecars (or checkpoint first, then verify none exist). |
| F-MBT-10 | semantic | Medium | S-MBT-03; T-MBT-34 | `writing` can only be left by events produced outside the model. An abandoned session (client gone) leaves `writing` forever; the ADR defers "expiry for abandoned sessions" as "not needed for correctness", but BEGIN_WRITE is ignored while writing, so the user's cache stays blocked until the next unit of work aborts it. The `ignores` justification for ENTER in writing ("a new unit of work first ends this one with ROLLBACK") is true for the entry points read in code (`with_col`, `with_col_and_commit`, `start_new_sync` call `abort_stateful_sync_if_active`, `user.rs:33,78,95`; `handlers.rs:168,176,197`) but this is an implicit compound step ROLLBACK-then-ENTER that the model does not express; `inv.noValidationInsideAUnitOfWork` is satisfied only because of it. | Model the abort as part of ENTER in `writing` (ENTER -> ROLLBACK -> ENTER) or add an explicit `ABANDON` event. |
| F-MBT-11 | semantic | Medium | T-MBT-03 / inv.sameIsFree | "Storage unchanged: keep the open handle" contradicts the code: every entry (`with_col`, `with_col_and_commit`) calls `abort_stateful_sync_if_active`, which sets `col = None` when a sync is active. `clean` conflates "idle handle" with "read-only session open"; ENTER's own definition ("handle is idle") does not hold in the second case. | Split `clean` into idle and in-session (read-only), or state that ENTER always aborts a session. |
| F-MBT-12 | semantic | Medium | T-MBT-10, 15, 17, 11 | Retry loops are unbounded: a permanent FETCH_FAILED (corrupt file, 403, quota) re-downloads the whole collection at every ENTER and the user is locked out; a permanent PUSH_FAILED blocks all writes (BEGIN_WRITE ignored in dirty) and, if storage changes, ends in conflict (F-MBT-06). If the token returned by the version call and the token that identifies the downloaded file are not comparable (Drive `md5Checksum` vs `headRevisionId`, S3 multipart ETag), T14 records a token that the next ENTER sees as `moved`: a refetch on every ENTER forever, contrary to "heals itself". | Backoff and failure counter, and a visible error state; define `recordToken` as the token of the version check (see F-MBT-05) and require comparability in the storage contract. |
| F-MBT-13 | semantic | Medium | meta.invariants | Several invariants are weaker than their text, two are unchecked. See 6.4. | See 6.4. |
| F-MBT-14 | syntactic | Low | guards, `conflict.always`, cases | Guards need the observation, which is an event payload; the context has only `recordedToken`, and `always` has no event of its own. `conflict` has no unguarded fallback: if no guard matches it is a dead end where all 8 events are ignored. `cases` none/t1 and none/t2 are equivalent partitions. `.mmd` hides `reenter`, entry actions and ignores. XState v4 and v5 differ for targeted self-transitions (re-entry), so T15 vs T17 depends on the version. | Store the observation in context at ENTER; add a final unguarded branch (e.g. to `stale`) or assert exhaustiveness in `fsm.mjs`; show entry actions in `.mmd`. |
| F-MBT-15 | pragmatic | Medium | all `ignores`, ADR debounce | "ignores" has three meanings mixed together: impossible by construction (assert), rejected with an error to the caller (dirty.BEGIN_WRITE: "the request fails"), and a harmless no-op. Without the distinction the expected result of 29 testable cells is open. The ADR says calls in quick succession may skip the validation; this implicit "skip ENTER" self-loop is not in the machine (and widens the window of F-MBT-04). BEGIN_WRITE granularity is open: if it fires at every unit of work, each read marks dirty and pushes. | Split `ignores` into `impossible` and `rejects`; add the debounce as a guard or remove it from the ADR. Say whether read-only units send BEGIN_WRITE. |
| F-MBT-16 | semantic | Medium | ADR-0015 vs machine | ADR status is Proposed while AGENTS.md calls the JSON authoritative. ADR "Dirty" includes an active session (machine splits writing/dirty); ADR is silent on dirty + gone; ADR says handles drop on Conflict (F-MBT-09); ADR says an unchanged Clean needs no validation at all and shows a Conflict transition target "refetch" only; debounce (F-MBT-15). | Align the ADR with the machine, or mark which one wins. |
| F-MBT-17 | semantic | Medium | initial state, T-MBT-04 | Migration: existing user directories have a local file and no `state.json`. First ENTER is none/t1 -> `moved` -> storage wins, local file dropped without conflict copy. Local changes that the ADR context says exist (failed commit after a REST write) are lost on the first run of the new code. | Treat "local file without state" as dirty-unknown: compare content hash with storage, keep a conflict copy before replacing. |
| F-MBT-18 | pragmatic | Low | instances | `collection` and `mediaIndex` run the same machine independently. A conflict or refetch of one has no effect on the other, so the media index can reference media that the restored collection does not (or reverse). "Media pushes keep their own watermark" is not mapped to writing/dirty. `removeLocalFiles` covers the index file only, not `media/`. | Decide whether the two instances need a joint rule; define media dirty. |
| F-MBT-19 | semantic | Low | T-MBT-01, 16, `supports_versions()=false` | `clean` is entered with no local file (T01 "the empty file is created when the handle is opened", T16 from stale with none/missing). "Local equals what storage had" is vacuous there. A backend without versions "never leaves clean" but the machine starts in `absent`; the observation such a backend returns (always none/missing?) is not specified. | State the observation of unversioned backends; state that `clean` may lack a file. |

### 6.3 Are the `ignores` justifications true?

| Cell(s) | Justification | Verdict |
|---|---|---|
| absent: BEGIN_WRITE, LOCAL_COMMIT, ROLLBACK (T21-23) | no handle / no write | true if ENTER always precedes; ROLLBACK can still arrive after `dropHandle`-driven aborts (benign) |
| absent / clean / writing / stale / conflict: PUSH_OK, PUSH_FAILED, FETCH_OK, FETCH_FAILED (T24-27, 30-33, 36-39, 48-49, 54-57) | no push / fetch in flight | **false** in general: late or duplicate completions occur after ENTER interleavings (F-MBT-03). Unsafe, because FETCH_OK has already replaced the file |
| clean: LOCAL_COMMIT, ROLLBACK (T28, 29) | no write in progress | true; but see F-MBT-15 for reads that always "commit" (`with_col_and_commit` pushes after every op today) |
| writing: ENTER (T34) | storage not validated in a unit; new unit rolls back first | true for inspected code paths (implicit ROLLBACK), not modelled; unsafe if the session is abandoned (F-MBT-10) |
| writing: BEGIN_WRITE (T35) | already writing | true |
| dirty: BEGIN_WRITE (T40) | push must succeed first, otherwise request fails | true but it is a **reject**, not an ignore (F-MBT-15); no test oracle for the response |
| dirty: LOCAL_COMMIT (T41) | no write in progress | true |
| dirty: ROLLBACK (T42) | changes already committed | true after LOCAL_COMMIT; false if a ROLLBACK stems from a failed commit that was still partly applied (F-MBT-07) |
| dirty/stale: FETCH_*, PUSH_* respectively (T43, 44, 48, 49) | none in flight | false for stale-PUSH_* after T12 (b) and dirty-FETCH_* after a retried fetch (F-MBT-03) |
| stale: BEGIN_WRITE (T45) | refetch pending | true, **reject** semantics |
| stale: LOCAL_COMMIT, ROLLBACK (T46, 47) | none | true |
| conflict: all 8 (T50-57) | transient | true only in run-to-completion semantics; unobservable. Contradicts the needs of F-MBT-03 if `keepConflictCopy` is slow or asynchronous |

Count of the 37 cells: 13 sound (T21, T22, T23, T28, T29, T35, T40, T41, T45, T46, T47, plus T34 and T42 conditionally); 16 async-completion cells whose justification is false or unsafe (absent 4: T24-27, clean 4: T30-33, writing 4: T36-39, dirty 2: T43-44, stale 2: T48-49); 8 conflict cells (T50-57), true only by the run-to-completion assumption and untestable as events. 13 + 16 + 8 = 37.

### 6.4 Invariant review

| Invariant | `check` | Enforced by the model? | Verdict and issue |
|---|---|---|---|
| inv.storageWins | forbid dirty -> absent/stale | yes (direct edges only) | **Text is stronger than the check and false**: T07 overwrites without a token check (F-MBT-04); indirect dirty -> conflict -> absent/stale is by design; named path is wrong (`sc.dirty.pushOk`). |
| inv.dirtyLeavesOnlyByPush | forbid dirty -> clean except pushOk | yes (direct) | Imprecise: dirty leaves via conflict -> stale -> clean without a push (by design, with copy). `dirty` flag remains set until T14 (F-MBT-08). |
| inv.writeOnlyFromClean | onlyFrom writing from clean | yes (only T06) | Holds, but says nothing about validation freshness (debounce, F-MBT-15) and recovery can enter `dirty` outside the machine. |
| inv.markerBeforeChange | requireAction markDirty to writing | structurally yes; order **no** | Ordering and persistence (fsync) are outside the model; failure of `markDirty` has no path (no event). |
| inv.conflictKeepsCopy | requireAction keepConflictCopy from conflict | yes (T19, T20) | Order inside the action list is not checked; failure of the rename has no path; copy location not durable (F-MBT-06, 09). |
| inv.noDestroyWithoutResolvingLocal | removeLocalFiles only from clean/stale/conflict | yes (T05, T18, T19) | Replacement by `fetchStorage` is not covered although the text says "deleted or replaced" in the neighbour invariant; T04 -> stale from a clean copy that is not clean (F-MBT-07) defeats it. |
| inv.sameIsFree | noActions on sc.clean.enter.same | yes, one transition | Text claims all "unchanged token" cases; T11 pushes, T01 creates a file, T16 not listed. Open handle kept contradicted by code (F-MBT-11). |
| inv.noValidationInsideAUnitOfWork | ignores writing/ENTER | yes (T34) | Holds only through the implicit ROLLBACK (F-MBT-10); `stale`/`dirty` also validate while an operation is running (F-MBT-03). |
| inv.recoverable | **null** | no | Not enforceable on the statechart. Recovery rule has holes (F-MBT-08). Testable by crash injection (TC-MBT-39..43). |
| inv.singleOwner | **null** | no | Outside a per-user machine (ADR-0013, #59). If violated: every foreign push looks `moved`: dirty -> conflict, clean -> stale ping-pong, F-MBT-04 window becomes a lost update. Testable only with two instances over one fake storage (TC-MBT-54). |

Proposed additional invariants (checkable or testable): `inv.noLostAck` (an acknowledged write is in storage or in a retained conflict copy), `inv.asyncSerialized` (at most one push or fetch in flight, completions carry the current id), `inv.cleanMatchesRecorded` (clean implies local content = content at recordedToken, and a local file exists), `inv.dirtyFlagIff` (flag set iff state in writing/dirty/conflict), `inv.conditionalOverwrite` (every storage write is preceded by a check of the token), `inv.conflictCopyDurable`.

## 7. Risks and test selection criteria

| Risk ID | Description | Level | Criterion applied |
|---|---|---|---|
| R-MBT-01 | Loss of acknowledged user changes (F-MBT-06, 07, 12) | High | all transitions on the dirty/conflict/rollback paths, 1-switch on T07/T10/T11/T12/T13/T19/T20/T08, probes TC-45, 55 |
| R-MBT-02 | Push overwrites newer storage content (F-MBT-04, 05) | High | risk probes TC-41, 44, 54 |
| R-MBT-03 | Deletion of the last copy or empty-collection resurrection (F-MBT-01, 02) | High | 1-switch pairs after T05/T18/T19/T20, TC-14, 49 |
| R-MBT-04 | Torn or corrupt file from concurrent push/fetch, stale sidecars (F-MBT-03, 09) | High | TC-46, 47, 48 |
| R-MBT-05 | Wrong state after crash/restart (F-MBT-08) | High | TC-39..43 |
| R-MBT-06 | Retry livelock, download amplification, write lockout (F-MBT-12) | Medium | 0-switch retries (TC-04, 06), TC-50, 51 |
| R-MBT-07 | Wrong handling of events in states that declare them ignored (F-MBT-15) | Medium | all invalid transitions (testable 29 of 37) |
| R-MBT-08 | Two owners of one user (inv.singleOwner) | Medium | TC-54 |
| R-MBT-09 | Migration of existing copies without `state.json` (F-MBT-17) | Medium | TC-43 |
| R-MBT-10 | First write / unversioned backend / empty start (F-MBT-19) | Low | TC-01, 18, 22, 56 |

**Criteria chosen**
1. All states (6/6) and all transitions, 0-switch (20/20): mandatory, model is small.
2. State x guard-case coverage from `meta.cases`: all 25 cells.
3. All declared-ignored cells (event x state): 37; testable 29, remaining 8 (conflict) by one structural test.
4. 1-switch (transition pairs): full set is 76 structural pairs (sum over states of in-degree x out-degree: 6+24+2+15+25+4), minus 4 infeasible (T12-T19, T13-T20 guard contradiction; T01-T05 and T02-T18 need a recorded token that is none) = 72 feasible. Selected by risk: 42 pairs. The remaining 30 are left to a generator (section 11); T10-T10 and T15-T15 are structural but only reachable through duplicate completion events (F-MBT-03).
5. Risk-driven probes for spec gaps (TC-39..56), oracle = safety property.

## 8. Abstract test cases

Notation: `X[r]` = state X with recorded token r. `ENTER(o)` = unit of work starts and storage reports observation o in {missing, t1, t2}. Storage is a fake with a settable token. After each step the state, persisted marker (dirty flag, recorded token) and I/O calls are asserted. "T" = T-MBT, "S" = S-MBT. All TCs have the model/criterion in the group heading.

### 8.1 All transitions, 0-switch (MDL-MBT-01, criterion all transitions)

| ID | Title | Path / covered | Traces to | Precondition | Steps and expected results | Prio |
|---|---|---|---|---|---|---|
| TC-MBT-01 | Fresh start with empty storage, idle repeat | S01 -T01-> S02 -T03-> S02 | sc.absent.enter.empty, sc.clean.enter.same, inv.sameIsFree, R-MBT-10 | absent[none]; storage missing | ENTER(missing): clean[none], empty file created at open. ENTER(missing): clean[none], only the metadata call made, no fetch/push | M |
| TC-MBT-02 | Existing file: fetch, write, push | S01 -T02-> S05 -T14-> S02 -T06-> S03 -T07-> S04 -T09-> S02 | sc.absent.enter.fetch, sc.stale.fetchOk, sc.clean.beginWrite, sc.writing.localCommit, sc.dirty.pushOk, inv.markerBeforeChange | absent[none]; storage has t1 | ENTER(t1): stale, fetch started. FETCH_OK: clean[t1], dirty=false. BEGIN_WRITE: writing, dirty=true **persisted before any change**. LOCAL_COMMIT: dirty, WAL checkpointed, push started. PUSH_OK: clean[new token], dirty=false | H |
| TC-MBT-03 | Rollback of a write | S02 -T06-> S03 -T08-> S02 | sc.clean.beginWrite, sc.writing.rollback | clean[t1], local bytes B | BEGIN_WRITE: writing. ROLLBACK: clean[t1], handle dropped, dirty=false, local file bytes equal B | H |
| TC-MBT-04 | Push failure then retry on next ENTER | S02 -T06-> S03 -T07-> S04 -T10-> S04 -T11-> S04 -T09-> S02 | sc.dirty.pushFailed, sc.dirty.enter.same, sc.dirty.pushOk, inv.dirtyLeavesOnlyByPush | clean[t1] | BEGIN_WRITE, LOCAL_COMMIT, PUSH_FAILED: dirty, error logged, flag stays. ENTER(t1): dirty, push started again. PUSH_OK: clean[new] | H |
| TC-MBT-05 | Storage changed behind our back, clean copy | S02 -T04-> S05 -T14-> S02 | sc.clean.enter.moved | clean[t1] | ENTER(t2): stale, handle dropped, fetch started. FETCH_OK: clean[t2] | H |
| TC-MBT-06 | Fetch failure then retry | S01 -T02-> S05 -T15-> S05 -T17-> S05 -T14-> S02 | sc.stale.fetchFailed, sc.stale.enter.moved | absent[none]; storage t1 | ENTER(t1): stale. FETCH_FAILED: stale, logged, local not half replaced. ENTER(t1): stale, fetch restarted. FETCH_OK: clean[t1] | M |
| TC-MBT-07 | Stale resolves, storage back to recorded | S02 -T04-> S05 -T16-> S02 | sc.stale.enter.same | clean[t1] | ENTER(t2): stale. ENTER(t1): clean[t1], no fetch, local file unchanged and present | M |
| TC-MBT-08 | Storage file deleted while clean | S02 -T05-> S01 -T01-> S02 | sc.clean.enter.gone, inv.noDestroyWithoutResolvingLocal | clean[t1], local non-empty | ENTER(missing): absent[none], handle dropped, files + WAL/SHM removed, state cleared. ENTER(missing): clean[none] (empty). Record what happens to the removed data (F-MBT-02) | H |
| TC-MBT-09 | Storage file deleted while stale | S02 -T04-> S05 -T18-> S01 | sc.stale.enter.gone | clean[t1] | ENTER(t2): stale. ENTER(missing): absent[none], local files removed, state cleared | M |
| TC-MBT-10 | Dirty and storage moved: conflict, storage wins | S02 -T06-> S03 -T07-> S04 -T10-> S04 -T12-> S06 -T20-> S05 -T14-> S02 | sc.dirty.enter.moved, sc.conflict.moved, inv.storageWins, inv.conflictKeepsCopy, R-MBT-01 | clean[t1] | BEGIN_WRITE, LOCAL_COMMIT, PUSH_FAILED: dirty. ENTER(t2): conflict (no quiescence), then stale; `<name>.conflict-<ts>` exists **and contains the committed changes**, logged loudly, no handle left open on it. FETCH_OK: clean[t2]; local = storage content | H |
| TC-MBT-11 | Dirty and storage deleted: conflict, absent | S02 -T06-> S03 -T07-> S04 -T10-> S04 -T13-> S06 -T19-> S01 -T01-> S02 | sc.dirty.enter.gone, sc.conflict.gone, inv.noDestroyWithoutResolvingLocal, R-MBT-01 | clean[t1] | ...PUSH_FAILED: dirty. ENTER(missing): conflict, then absent, conflict copy kept **before** removal, state cleared. ENTER(missing): clean[none] (empty). Assert the user-visible outcome of the lost-looking data (F-MBT-06) | H |

### 8.2 Transition pairs, 1-switch, risk selected (MDL-MBT-01, criterion 1-switch)

Each TC lists the pairs it covers; the union is 42 unique pairs (section 9).

| ID | Title | Path and new pairs | Traces to | Precondition | Steps and expected results | Prio |
|---|---|---|---|---|---|---|
| TC-MBT-12 | Repeated push failures, then success | T06,T07,T10,T11,T10,T11,T09. Pairs (T06,T07) (T07,T10) (T10,T11) (T11,T10) (T11,T09) | R-MBT-06 | clean[t1] | Two failed pushes, each retried by an ENTER(t1); writes rejected in between (BEGIN_WRITE gets the "request fails" response, F-MBT-15); PUSH_OK: clean | M |
| TC-MBT-13 | Conflict then failing fetch then retry | T06,T07,T10,T12,T20,T15,T17,T14. Pairs (T12,T20) (T10,T12) (T20,T15) (T15,T17) (T17,T14) | R-MBT-01, 06 | clean[t1] | After conflict: FETCH_FAILED: stale; conflict copy still present; no live local file or a consistent one; ENTER(t2): refetch; FETCH_OK: clean. Assert dirty flag state while stale (F-MBT-08) | H |
| TC-MBT-14 | Conflict, then storage reverts to the recorded token | T06,T07,T10,T12,T20,T16. Pair (T20,T16) | F-MBT-01, R-MBT-03 | clean[t1] | After conflict (copy kept, local file renamed) ENTER(t1). Model says clean[t1]. Oracle: a working copy with the content of t1 must exist; **no empty collection may be opened and pushed**. Expected to fail on the current spec | H |
| TC-MBT-15 | Push failed, then storage deleted: end state | T06,T07,T10,T13,T19,T01. Pairs (T10,T13) (T13,T19) (T19,T01) | R-MBT-01 | clean[t1] | As TC-MBT-11, plus: after the empty start, assert where the changes live and that nothing deletes the conflict copy | H |
| TC-MBT-16 | Dirty right after commit, ENTER same, then moved | T06,T07,T11,T12,T20,T14. Pairs (T07,T11) (T11,T12) (T20,T14) | R-MBT-01, 04 | clean[t1] | LOCAL_COMMIT starts a push; ENTER(t1) while push not finished (same): dirty (2nd push? see TC-46); ENTER(t2): conflict -> stale -> fetch | H |
| TC-MBT-17 | Deleted in storage, later recreated | T05,T02,T14. Pairs (T05,T02) | R-MBT-03 | clean[t1] | ENTER(missing): absent. ENTER(t2): stale, fetch. FETCH_OK: clean[t2] | M |
| TC-MBT-18 | Deleted, empty start, first write | T05,T01,T06,T07,T09. Pairs (T05,T01) (T01,T06) (T07,T09) | R-MBT-10 | clean[t1] | ...clean[none]; BEGIN_WRITE; LOCAL_COMMIT; PUSH_OK: clean[token] with recordToken from none | M |
| TC-MBT-19 | Rollback, then storage moved | T06,T08,T04,T14. Pairs (T08,T04) | R-MBT-01 | clean[t1] | After ROLLBACK ENTER(t2): stale, fetch; local = storage; no change lost | M |
| TC-MBT-20 | Rollback, then new write | T06,T08,T06,T07,T09. Pairs (T08,T06) | R-MBT-01 | clean[t1] | dirty flag is false after rollback and set again by second BEGIN_WRITE | M |
| TC-MBT-21 | Push ok, then storage already changed | T06,T07,T09,T04,T14. Pairs (T09,T04) | R-MBT-02, F-MBT-05 | clean[t1] | PUSH_OK; storage then reports t3 (other writer) -> stale, fetch; local must not push over t3 | H |
| TC-MBT-22 | Fresh empty start, then storage appears | T01,T04,T14. Pairs (T01,T04) | R-MBT-10 | absent[none], storage missing | clean[none]; ENTER(t1): stale (empty local dropped), fetch, clean[t1] | M |
| TC-MBT-23 | Fetch pending, storage emptied | T02,T16. Pair (T02,T16) | F-MBT-19 | absent[none] | ENTER(t1): stale. ENTER(missing): clean[none], no local file required, fetch result (if in flight) discarded (F-MBT-03) | M |
| TC-MBT-24 | Fetch pending, storage moves again | T02,T17,T14. Pair (T02,T17) | R-MBT-06 | absent[none] | ENTER(t1): stale. ENTER(t2): stale, restart. FETCH_OK: clean[t2] | M |
| TC-MBT-25 | Stale then deleted then empty start | T04,T18,T01. Pair (T18,T01) | R-MBT-03 | clean[t1] | ENTER(t2): stale. ENTER(missing): absent. ENTER(missing): clean[none] | M |
| TC-MBT-26 | Stale then deleted then recreated | T04,T18,T02,T14. Pair (T18,T02) | R-MBT-03 | clean[t1] | as above, then ENTER(t3): stale, fetch, clean[t3] | M |
| TC-MBT-27 | Idle-session sequence on a clean copy | T03,T06,T08,T03,T04,T14,T03,T05,T01. Pairs (T03,T06) (T08,T03) (T03,T04) (T14,T03) (T03,T05) | R-MBT-01 | clean[t1] | ENTER(t1), write, rollback, ENTER(t1), ENTER(t2) -> fetch, ENTER(t2), ENTER(missing) -> absent, ENTER(missing) -> clean[none] | M |

### 8.3 State x guard-case (MDL-MBT-02, criterion every case of `meta.cases`)

Each TC runs one iteration per listed case (25 iterations in total). Preconditions are produced by the shortest path shown. Expected result = the DT-MBT-01/02 cell.

| ID | Title | Cases (recorded/obs -> transition) | Reaching the state | Expected | Prio |
|---|---|---|---|---|---|
| TC-MBT-28 | ENTER in absent, 3 cases | none/missing -> T01; none/t1 -> T02; none/t2 -> T02 | initial | clean / stale / stale; fetch started only for stale | M |
| TC-MBT-29 | ENTER in clean, 6 cases | none/missing -> T03; none/t1 -> T04; none/t2 -> T04; t1/missing -> T05; t1/t1 -> T03; t1/t2 -> T04 | recorded none: T01; recorded t1: TC-02 prefix | clean (handle kept) / stale / stale / absent / clean / stale | H |
| TC-MBT-30 | ENTER in dirty, 6 cases | none/missing -> T11; none/t1 -> T12; none/t2 -> T12; t1/missing -> T13; t1/t1 -> T11; t1/t2 -> T12 | recorded none: T01,T06,T07,T10; recorded t1: T06,T07,T10 from clean[t1] | dirty (push) / conflict -> stale / conflict -> stale / conflict -> absent / dirty (push) / conflict -> stale | H |
| TC-MBT-31 | ENTER in stale, 6 cases | none/missing -> T16; none/t1 -> T17; none/t2 -> T17; t1/missing -> T18; t1/t1 -> T16; t1/t2 -> T17 | recorded none: T02; recorded t1: T04 | clean / stale (refetch) / stale / absent / clean / stale | H |
| TC-MBT-32 | conflict resolution, 4 cases | none/t1, none/t2, t1/t2 -> T20; t1/missing -> T19 | dirty via T12/T13 as in TC-30 | stale (+ conflict copy) x3; absent (+ conflict copy) x1; conflict never quiescent | H |

### 8.4 Declared-ignored cells (invalid transitions)

One TC per state, one iteration per event. Pass criterion for every iteration: state, recorded token and dirty flag unchanged; no I/O action; no state-file write; no crash. Where the basis says "request fails" (T40) assert the error response, elsewhere the response is **unspecified** (Open question Q-03).

| ID | State (reaching path) | Events (T-MBT) | Iterations | Prio |
|---|---|---|---|---|
| TC-MBT-33 | absent (initial) | BEGIN_WRITE, LOCAL_COMMIT, ROLLBACK, PUSH_OK, PUSH_FAILED, FETCH_OK, FETCH_FAILED (T21-27) | 7 | M |
| TC-MBT-34 | clean (T01) | LOCAL_COMMIT, ROLLBACK, PUSH_OK, PUSH_FAILED, FETCH_OK, FETCH_FAILED (T28-33) | 6 | M |
| TC-MBT-35 | writing (T01,T06) | ENTER, BEGIN_WRITE, PUSH_OK, PUSH_FAILED, FETCH_OK, FETCH_FAILED (T34-39). ENTER row also verifies inv.noValidationInsideAUnitOfWork: no metadata call is made | 6 | H |
| TC-MBT-36 | dirty (T01,T06,T07,T10) | BEGIN_WRITE (expects rejected request), LOCAL_COMMIT, ROLLBACK, FETCH_OK, FETCH_FAILED (T40-44). ROLLBACK row: local committed changes still present | 5 | H |
| TC-MBT-37 | stale (T02) | BEGIN_WRITE (expects no write possible), LOCAL_COMMIT, ROLLBACK, PUSH_OK, PUSH_FAILED (T45-49) | 5 | M |
| TC-MBT-38 | conflict (structural, T50-57 untestable as events) | After each of T12/T13: assert the instance is never observed in `conflict` (state in {stale, absent} at quiescence) and that no guard combination leaves it stuck (F-MBT-14). 8 cells covered by argument only | 1 | M |

### 8.5 Risk-driven probes for spec gaps (criterion: risk, oracle = safety property)

"Expected" states the property that must hold. Where the basis gives no behaviour the result is marked OPEN; the test then records the observed behaviour for the maintainers and is not a pass/fail judgement of the spec.

| ID | Title | Traces to | Setup and steps | Expected | Prio |
|---|---|---|---|---|---|
| TC-MBT-39 | Crash in writing | inv.recoverable, F-MBT-08, R-MBT-05 | clean[t1]; BEGIN_WRITE; apply change; kill process before LOCAL_COMMIT; restart | derived state dirty (marker); local file equals pre-write or has WAL changes; ENTER(t1): push of identical or committed content, no loss; ENTER(t2): conflict, copy kept (noise acceptable, data kept) | H |
| TC-MBT-40 | Crash between `removeLocalFiles` and `clearState` | F-MBT-01, 08, R-MBT-05 | clean[t1]; ENTER(missing); kill after file removal, before state clearing; restart; storage then reports t1 (restored) | storage content must not be overwritten by an empty collection; recovery derives absent or refetches | H |
| TC-MBT-41 | Crash during push accepted by storage | F-MBT-08, R-MBT-02 | dirty after LOCAL_COMMIT; storage stores the file; kill before `recordToken`; restart; ENTER(t_own) | no data loss; spurious conflict acceptable but the copy must equal storage; OPEN: should identical content be detected? (Q-07) | H |
| TC-MBT-42 | Crash inside conflict handling | F-MBT-08, 09 | dirty[t1], ENTER(t2); kill after `keepConflictCopy` before FETCH_OK; restart | derived state is not `dirty` with a missing local file; conflict copy still present; next ENTER refetches; sidecars of the renamed file not applied to the fetched file | H |
| TC-MBT-43 | Legacy local file without state.json | F-MBT-17, R-MBT-09 | local collection with extra note, no state file; storage t1; ENTER(t1) | OPEN (Q-08). Property: the extra note survives in a conflict copy or in storage | H |
| TC-MBT-44 | Storage changes during writing | F-MBT-04, R-MBT-02 | clean[t1]; BEGIN_WRITE; storage -> t2 (other writer); LOCAL_COMMIT | the push must not silently overwrite t2: conflict copy or rejection. Current model overwrites (expected fail) | H |
| TC-MBT-45 | Failure after partial commit | F-MBT-07, R-MBT-01 | clean[t1]; BEGIN_WRITE; SQLite commit succeeds; checkpoint (or op) fails; ROLLBACK; later ENTER(t2) | changes are not discarded silently: file is `dirty` or retained in a conflict copy. Model path gives clean + stale refetch (expected fail) | H |
| TC-MBT-46 | ENTER while a push is in flight | F-MBT-03, R-MBT-04 | dirty, push held open by the fake; ENTER(t1) (T11); complete both pushes; then BEGIN_WRITE + checkpoint during the second | at most one upload at a time; uploaded bytes are a consistent database | H |
| TC-MBT-47 | ENTER while a fetch is in flight | F-MBT-03 | stale, fetch held; ENTER(t2) (T17); ENTER(t1)/(missing) (T16/T18); release the first fetch | no file replaced or created after the state moved on; no second concurrent fetch | H |
| TC-MBT-48 | Late and duplicate completions | F-MBT-03 | send FETCH_OK in clean and absent; PUSH_OK in stale; duplicate PUSH_FAILED in dirty | state, recorded token and local file are unchanged by an event that does not belong to the current operation | M |
| TC-MBT-49 | Metadata call fails at ENTER | F-MBT-02, ASM-MBT-06 | fake returns 403 / 429 / 500 / timeout in clean[t1] and dirty | no transition to absent or conflict, no deletion; the unit of work fails with an error. OPEN (Q-02) | H |
| TC-MBT-50 | Permanent FETCH_FAILED / PUSH_FAILED | F-MBT-12, R-MBT-06 | fake fails every fetch (resp. push) for 50 ENTERs | number of full downloads/uploads is bounded or backed off; error visible; no CPU/network storm. OPEN (Q-05) | M |
| TC-MBT-51 | Token mismatch between version check and fetched file | F-MBT-05, 12 | fake returns t2 on the check and t3 on the fetched object, stable afterwards | at most one extra refetch, then clean; no refetch on every ENTER | M |
| TC-MBT-52 | Abandoned writing session | F-MBT-10 | clean; BEGIN_WRITE; no further event for a long time; REST/MCP ENTER | the session is aborted (ROLLBACK) and the new unit proceeds, or rejected with a clear error; no permanent block. OPEN (Q-06) | M |
| TC-MBT-53 | ENTER from REST/MCP during an active sync session | F-MBT-10, inv.noValidationInsideAUnitOfWork | sync session writing; sidecar op arrives | order is ROLLBACK, then ENTER validation, then operation; session writes are not acknowledged half-applied | M |
| TC-MBT-54 | Two owners of one user | inv.singleOwner, R-MBT-08 | two machine instances over one fake storage; A writes and pushes; B (clean[t1]) writes and pushes | no silent lost update: B detects the foreign token (conflict copy) before overwriting. Requires F-MBT-04 fix | M |
| TC-MBT-55 | Conflict copy durability and cleanup | F-MBT-06, inv.conflictKeepsCopy | conflict as in TC-10, then restart with a fresh volume; repeat 5 conflicts | the copy is reachable by the user or in storage; count and age limited. OPEN (Q-04) | M |
| TC-MBT-56 | Backend without versions | F-MBT-19, `supports_versions()=false` | local backend, absent: ENTER, write, push, restart, ENTER | never leaves clean (and dirty only between commit and push); observation is none/missing. OPEN (Q-10) | L |

## 9. Coverage

| Model / criterion | Covered / total | Counted from | Uncovered, reason |
|---|---|---|---|
| States | 6/6 | table 5.1 states; TC-MBT-01..11 | none |
| Transitions, 0-switch | 20/20 | TC-MBT-01..11 (T01: 01, 08, 11; T02: 02, 06; T03: 01; T04: 05, 07, 09; T05: 08; T06: 02, 03, 04, 10, 11; T07: 02, 04, 10, 11; T08: 03; T09: 02, 04; T10: 04, 10, 11; T11: 04; T12: 10; T13: 11; T14: 02, 05, 06, 10; T15: 06; T16: 07; T17: 06; T18: 09; T19: 11; T20: 10) | none |
| State x guard case (`meta.cases`) | 25/25 (absent 3, clean 6, dirty 6, stale 6, conflict 4) | TC-MBT-28..32 | writing has no cases |
| Declared-ignored cells | 29/37 by event; 8/37 (conflict) by structural argument only | TC-MBT-33..37 (7+6+6+5+5 = 29), TC-MBT-38 | conflict cells cannot be sent in run-to-completion |
| Transition pairs, 1-switch | 42/72 feasible (76 structural, 4 infeasible) | TC-MBT-01..27 union | 30 pairs left to a generator; includes (T10,T10), (T15,T15), reachable only with duplicate completions (F-MBT-03) |
| Invariants with a check (8) | 8/8 exercised | table 10.1 | `check: null` ones (2) covered only by probes TC-MBT-39..43, 54 |
| Basis elements (20 transition IDs, 6 states, 10 invariants, recovery) | all referenced | table 10.1 | none |

Test-case count: 56 abstract test cases (11 + 16 + 5 + 6 + 18), of which the parametrised ones (TC-MBT-28..37) expand to 25 + 29 = 54 iterations.

## 10. Traceability matrix

### 10.1 Basis elements -> model -> tests
| Basis ID | Model element | TC-MBT |
|---|---|---|
| sc.absent.enter.empty | T-MBT-01 | 01, 08, 11, 28 |
| sc.absent.enter.fetch | T-MBT-02 | 02, 06, 28 |
| sc.clean.enter.same | T-MBT-03 | 01, 29 |
| sc.clean.enter.moved | T-MBT-04 | 05, 07, 09, 29 |
| sc.clean.enter.gone | T-MBT-05 | 08, 29 |
| sc.clean.beginWrite | T-MBT-06 | 02, 03, 04, 10, 11 |
| sc.writing.localCommit | T-MBT-07 | 02, 04, 10, 11 |
| sc.writing.rollback | T-MBT-08 | 03 |
| sc.dirty.pushOk | T-MBT-09 | 02, 04 |
| sc.dirty.pushFailed | T-MBT-10 | 04, 10, 11 |
| sc.dirty.enter.same | T-MBT-11 | 04, 30 |
| sc.dirty.enter.moved | T-MBT-12 | 10, 30 |
| sc.dirty.enter.gone | T-MBT-13 | 11, 30 |
| sc.stale.fetchOk | T-MBT-14 | 02, 05, 06, 10 |
| sc.stale.fetchFailed | T-MBT-15 | 06 |
| sc.stale.enter.same | T-MBT-16 | 07, 31 |
| sc.stale.enter.moved | T-MBT-17 | 06, 31 |
| sc.stale.enter.gone | T-MBT-18 | 09, 31 |
| sc.conflict.gone | T-MBT-19 | 11, 32 |
| sc.conflict.moved | T-MBT-20 | 10, 32 |
| `meta.ignores` (37 cells) | T-MBT-21..57 | 33..38 |
| inv.storageWins | T07, T12, T13 | 10, 30, 44 |
| inv.dirtyLeavesOnlyByPush | T09, T14 | 04, 10, 30 |
| inv.writeOnlyFromClean | T06 | 03, 33, 36, 37 |
| inv.markerBeforeChange | T06 | 02, 39, 45 |
| inv.conflictKeepsCopy | T19, T20 | 10, 11, 14, 15, 32, 42, 55 |
| inv.noDestroyWithoutResolvingLocal | T05, T18, T19 | 08, 09, 11, 40 |
| inv.sameIsFree | T03 | 01, 29 |
| inv.noValidationInsideAUnitOfWork | T34 | 35, 53 |
| inv.recoverable | meta.recovery | 39, 40, 41, 42, 43 |
| inv.singleOwner | (outside the model) | 54 |

### 10.2 Risks -> tests
| R ID | Level | TC-MBT |
|---|---|---|
| R-MBT-01 | High | 10, 11, 13, 15, 16, 19, 20, 27, 45, 55 |
| R-MBT-02 | High | 21, 41, 44 |
| R-MBT-03 | High | 14, 17, 25, 26, 08, 49 |
| R-MBT-04 | High | 16, 46, 47, 48 |
| R-MBT-05 | High | 39, 40, 41, 42, 43 |
| R-MBT-06 | Medium | 12, 13, 24, 50, 51 |
| R-MBT-07 | Medium | 33, 34, 35, 36, 37, 38 |
| R-MBT-08 | Medium | 54 |
| R-MBT-09 | Medium | 43 |
| R-MBT-10 | Low | 01, 18, 22, 56 |

### 10.3 Test -> covered elements
| TC-MBT | Elements |
|---|---|
| 01 | S01, S02; T01, T03 |
| 02 | S01, S05, S02, S03, S04; T02, T14, T06, T07, T09 |
| 03 | S02, S03; T06, T08 |
| 04 | S02, S03, S04; T06, T07, T10, T11, T09 |
| 05 | S02, S05; T04, T14 |
| 06 | S01, S05, S02; T02, T15, T17, T14 |
| 07 | S02, S05; T04, T16 |
| 08 | S02, S01; T05, T01 |
| 09 | S02, S05, S01; T04, T18 |
| 10 | S02, S03, S04, S06, S05; T06, T07, T10, T12, T20, T14 |
| 11 | S02, S03, S04, S06, S01; T06, T07, T10, T13, T19, T01 |
| 12-27 | transition sequences and pairs as given in section 8.2 |
| 28-32 | DT-MBT-01 / DT-MBT-02 columns, 25 cases |
| 33-38 | T-MBT-21..57 |
| 39-56 | probes, no model element (spec gaps), see F-MBT references in 8.5 |

## 11. Tooling recommendations

- The model is small (6 states, 20 transitions), so tests 01-38 are hand-derived and checkable. The full 1-switch set (72 feasible pairs, 30 not yet covered) and path coverage with loop bounds should be generated: export MDL-MBT-01 to GraphWalker (edge coverage with a `switch`-style generator, or `a_star` to reach each state and pair), with the observation and recorded token as model variables so that guards are evaluated and the 4 infeasible pairs disappear automatically.
- Generate DT-MBT-01 columns directly from `meta.cases` and `meta.guards`; a check that every `cases` pair matches exactly one guard in `scripts/fsm.mjs` would turn 6.1's determinism result into a permanent test.
- Extend the model before generating (F-MBT-03, 14, 15): in-flight substates, observation in context, separate `rejects` from `impossible`. Pair coverage on the present model would generate sequences (duplicate PUSH_FAILED) that cannot happen and miss the interleavings that matter.
- Probes TC-39..56 need a fake storage with injectable latency, errors, token changes and a crash hook between each action's sub-steps, and a deterministic scheduler for interleavings; they are not derivable from this statechart.
- Keep in sync: the JSON stays the single source; generate YAML (5.4) from it in CI together with `.mmd`; fail CI when `ignores` + transitions do not cover all 48 cells.

## 12. Open questions

| # | Question | Linked to |
|---|---|---|
| Q-01 | Is acknowledging a write at LOCAL_COMMIT (before PUSH_OK) intended? What must the user see if a dirty copy ends in conflict, and should `dirty + gone` push the local file instead of dropping it? | F-MBT-06, T-MBT-12, 13 |
| Q-02 | What happens at ENTER when the metadata call fails or the answer is unauthenticated? Can `None` ever mean anything but a definitive not found? Should gone keep a quarantine copy? | F-MBT-02, ASM-MBT-06 |
| Q-03 | What should the caller see for each declared-ignored cell: assertion, error response, or silent no-op? Which of the 37 are `impossible` vs `rejects`? | F-MBT-15, ASM-MBT-03 |
| Q-04 | Where is the conflict copy stored (local ephemeral disk vs user's cloud storage), who tells the user, and what is the cleanup policy? | F-MBT-06, 09 |
| Q-05 | Is there a retry bound/backoff for FETCH_FAILED and PUSH_FAILED, and a user-visible error state? | F-MBT-12 |
| Q-06 | What aborts an abandoned `writing` session (timeout owner), and is ENTER in writing "ROLLBACK then ENTER" by definition? | F-MBT-10 |
| Q-07 | Is the push-accepted-but-not-recorded case (crash or PUSH_FAILED after success) allowed to produce a conflict, or is content equality checked? | F-MBT-03, 08 |
| Q-08 | Migration: how is a local file without `state.json` classified at the first ENTER, and is a conflict copy kept before it is replaced? | F-MBT-17, 08 |
| Q-09 | Which token does `recordToken` store after push and after fetch, and will `commit`/`fetch` return it, or will conditional writes be required? | F-MBT-04, 05 |
| Q-10 | What does a backend with `supports_versions() == false` return for the observation, and may `clean` have no local file? | F-MBT-19 |
| Q-11 | Does BEGIN_WRITE fire only on the first real change (hook needed) or at the start of every unit of work? Does `with_col_and_commit` still push after read-only operations? | F-MBT-15, 07 |
| Q-12 | Is the ENTER debounce ("a few seconds") part of the machine, and for which states? | F-MBT-15, 16 |
| Q-13 | Do the two instances (collection, mediaIndex) need a joint rule, and how is media "dirty" (watermark) mapped to writing/dirty? | F-MBT-18 |
| Q-14 | Is `dropHandle` intended on T12/T13/T17/T18/T19/T20 (ADR says yes)? Does `keepConflictCopy` move WAL/SHM sidecars? | F-MBT-09 |
