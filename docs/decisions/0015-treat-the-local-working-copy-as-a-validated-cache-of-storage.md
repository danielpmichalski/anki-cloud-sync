# 15. Treat the local working copy as a cache of storage, validated at entry events

Date: 2026-11-29

## Status

Proposed

Extends [ADR-0013](./0013-require-sticky-sessions-for-sync-server-correctness.md): sticky routing
keeps one instance per user, this ADR defines what that instance may trust.

## Context

Cloud storage (Google Drive today, but nothing here depends on the provider) is the source of truth for a user's collection and media. The server
keeps a working copy per user in `<base>/<email>/` (`collection.anki2` and its WAL/SHM sidecars,
`media.db`, `media/`) and an in-memory `User` that holds the open collection (`col`) and the
sync session (`sync_state`).

The relationship between the working copy and storage is implicit:

- The `User` is built once per process. Nothing is compared with storage afterwards, so the open
  handle is trusted until something drops it. A change made in storage behind the server's back
  (file deleted, restored, replaced) is invisible, and the next commit overwrites it.
- `open_collection` always re-fetches, overwriting the local file. If the local copy held changes
  that were never committed (a commit failed after a REST/MCP write, or the process died), they
  are lost without a trace.
- A local file that storage no longer has can be opened and committed again, resurrecting
  deleted data (#45).
- `media.db` was fetched only if absent locally, so a stale index outlived the media in storage.

A sync session spans several requests and holds an open transaction, and every open downloads the
whole collection. So reopening on every request is not an option (a REST write already uploads the
whole collection; reopening would add a download to each one).

## Decision

### State of the working copy

Each user's working copy is in exactly one state, for the collection and, separately, for `media.db`:

```
Absent ──fetch──▶ Clean ──local change──▶ Dirty ──commit ok──▶ Clean
                    │                       │
        storage token moved            commit fails: stays Dirty
                    ▼                       │
                  Stale                     └─ storage token moved ─▶ Conflict
                    │
                 refetch ──▶ Clean
```

| State | Meaning | At the next entry event |
|---|---|---|
| Absent | No local files | Fetch. If storage has none either, start empty. |
| Clean | Local equals what storage had at the recorded token | Nothing. |
| Stale | Storage token differs from the recorded one, local is Clean | Storage wins: refetch, then Clean. If storage has none, remove local files, then Absent. |
| Dirty | Local has changes not yet committed (an active session, or a failed commit) | Storage token unchanged: push local, then Clean. |
| Conflict | Dirty, and the storage token also moved | Storage wins. Keep the local file as `<name>.conflict-<timestamp>`, log loudly, then refetch. |

Storage wins in every case except Dirty with an unchanged token, where local is ahead and is pushed.

### Recorded state

A small `state.json` per user records, for the collection and for `media.db`: the storage file id,
the storage version token seen at the last fetch or commit, and `dirty`. `dirty` is written
before the first local change is applied and cleared after a successful commit, so it survives a
restart. The version token is opaque: the backend returns it, the server only compares it for
equality.

### What a storage backend must provide

The state machine is our own process and is the same for every provider. A backend only has to
answer one new question: does this file exist, and what is its version token? It is added to
`StorageBackend` next to `fetch` and `commit` as a read-only method, without changing them:

- `collection_version(user) -> Result<Option<VersionToken>>` and
  `media_index_version(user) -> Result<Option<VersionToken>>` (the same split as the existing
  `fetch` / `media_index_fetch` pairs). `None` means the file does not exist.
- `supports_versions() -> bool`, default `false`, like `supports_media()`. A backend without it
  never leaves Clean, which is correct for local disk, where working copy and storage are the same
  files, and keeps today's behaviour for any other implementer.
- `fetch` is unchanged. The neutral layer calls it only after a version check said the file
  exists, so it never has to report "not found". If the file vanishes in between, `fetch` fails
  and the machine takes FETCH_FAILED and retries at the next entry event.

Considered and rejected: `fetch -> Result<bool>` (unclear at the call site, breaks implementers),
an outcome enum returned by `fetch` (clearer, but also breaking and not needed since the version
check already answers the question), and a typed not-found error (an expected case is not an
error). The token seen by the version check can differ from the token of the file `fetch` then
downloads; the result is one extra refetch at the next entry event, which heals itself.

Tokens differ per provider but are all used the same way:

| Provider | Token (to be confirmed against each API when implemented) |
|---|---|
| Google Drive | `md5Checksum` or `headRevisionId` |
| Dropbox | `content_hash` or `rev` |
| OneDrive | `eTag` or `cTag` |
| S3 and compatible | `ETag` or `versionId` (an ETag is not a content hash for multipart uploads, which is fine for equality) |

Two things stay in the neutral layer and must not be repeated per backend: removing the local
file when storage has none (decided from the version check, not by `fetch`), and the state
transitions themselves. The interim fix for #45 removes the stale collection inside the Google
Drive `fetch`; that moves to the neutral layer when the machine is implemented. Providers with
conditional writes (S3 `If-Match`, Dropbox `rev`, OneDrive `If-Match`) could later close the small
window between the check and the push; that is an optional capability, not required here.

The machine is defined in
[`docs/state-machines/storage-cache.machine.json`](../state-machines/storage-cache.machine.json)
(XState). That file is authoritative; this ADR gives the reasons.

### Entry events

The working copy is validated against storage, with one metadata call, when a unit of work starts
and the handle is idle:

- `meta`, and full `upload` / `download`
- a REST/MCP operation (sidecar)
- media `begin`

Steps inside an active session (`start`, `applyGraves`, `applyChanges`, `chunk`, `applyChunk`,
`sanityCheck`, `finish`, media changes and downloads) do not validate: client and server have
agreed on a state and pulling the file away would break the session. A storage change during a
session is handled at the next entry event. Calls in quick succession (e.g. a burst of REST
operations) may skip the check if the last one was a few seconds ago.

The open handle is kept between entry events. A handle is dropped only by an abort, an error, a
Stale/Conflict result, or a restart.

### Rules

- A missing file in storage never fails a whole media batch (409); the entry is forgotten and the
  file skipped.
- Dropping a handle never discards local changes: Dirty state is resolved (pushed, or kept as a
  conflict copy) before the local file is replaced or deleted.
- Media pushes keep their own watermark; "unpushed changes" in `media.db` is its Dirty state.

## Consequences

**Easier:**
- Behaviour is defined for every case: storage changed externally, a commit failed, the process
  restarted, storage was emptied.
- An uncommitted REST/MCP write is recovered after a restart instead of being silently lost.
- Tests can cover each transition with a fake storage.

**More difficult:**
- One extra metadata call per entry event (not per request).
- `state.json` must be kept consistent with the files (write order matters).
- The conflict copy needs a clean-up policy so it doesn't pile up.

**Not decided here:**
- Idle eviction of open handles (memory), and an expiry for abandoned sessions. Not needed for
  correctness; a separate change.
- Several instances owning one user at the same time: still covered by ADR-0013's routing
  requirement. Enforcing it with a lock or lease is tracked in #59.
