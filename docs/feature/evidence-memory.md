# Evidence memory and operator commands

Status: shipped

Operators can inspect evidence, correct or retract a claim, import an immutable artifact and adjudicate a model proposal. Ordinary chat uses [Graph context](graph-context.md) for source-backed context writes and recall.

## Authority and scope

1. Exact evidence is the authoritative account of what was observed. It is not proof
   that the observation is factually correct. Examples include a user's original
   words, a tool observation, an action outcome, or an immutable artifact snapshot
   or passage.
2. Claims and entities are revisioned interpretations supported by evidence IDs.
3. Semantic relations are typed assertions between records. Their endpoints,
   relation kind, scope, evidence IDs, and revision remain inspectable.
4. Recall ranking, recall cases, model proposals, Lawyer findings, and future learned
   signals are derived records. They cannot rewrite evidence.

Evidence headers and audit events are content-free structural history. Text and
other erasable content live in separate payload records so privacy operations can
make payloads unavailable without rewriting the history of what occurred.

## Record identities

User-facing record references always include their family because ULIDs can overlap
across families:

```text
evidence:<ulid>
claim:<ulid>
entity:<ulid>
relation:<ulid>
proposal:<ulid>
review:<ulid>
artifact-collection:<ulid>
artifact-snapshot:<ulid>
artifact-passage:<ulid>
```

Every mutable record has an explicit revision. Commands that change an existing
record require the expected revision and fail on a concurrent change.

Evidence classes include user assertions and corrections, imported sources, tool
observations, action outcomes, assistant commitments and utterances, system
observations, artifact snapshots, and artifact passages. Claims have domains such as
user profile, user preference, user note, external fact, workspace fact, artifact
content, system fact, and assistant commitment.

Relations use a closed vocabulary:

- `Supports`
- `Contradicts`
- `Supersedes`
- `About`
- `RefersTo`
- `DerivedFrom`
- `CanonicalizesTo`

These relation kinds are semantic assertions, not learned attention scores. A
relation must cite evidence and remains revisioned and auditable.

## Proposals and adjudication

The Dream worker proposes changes from evidence. Lawyer reviews a pinned proposal; only an explicit operator decision activates or rejects it. A changed record or review revision blocks stale adjudication. A durable outbox checkpoints each stage, and the CLI exposes dead-letter inspection and retry. The memory worker receives no tool argument or result payload unless that tool declares a bounded, versioned exposure contract. See the [memory pipeline](../../src/memory/pipeline.rs).

## Artifact knowledge

Imported knowledge follows a separate provenance chain:

```text
ArtifactCollection -> immutable ArtifactSnapshot -> ArtifactPassage -> Evidence
```

MiuMiu reads an explicitly selected local file; mmdb never opens paths or URLs. A
snapshot stores exact bytes in a separately erasable blob and retains structural
length plus erasable media type and content digest. Snapshot metadata inspection,
retraction, and purge do not materialize or hash the blob. Exact export is an
explicit operation and refuses to overwrite a local file.

Passages are imported as a bounded, strictly ordered JSON batch. Each passage has a
stable ordinal and optional byte, page, or time range. Snapshot and passage imports
mint typed evidence. Recall citations preserve collection, snapshot, passage, and
locator provenance, while artifact recall uses its collection scope rather than the
personal scope. Purging a collection, snapshot, passage, or linked evidence closes
the dependency chain and makes derived payloads unavailable.

## Retraction, purge, and reset

These operations have different contracts.

### Retract

Retraction changes the record's active state at an expected revision and invalidates
its active dependency closure. The payload and structural history remain available
for inspection and audit. Use retraction when a statement should stop participating
in recall without a privacy-removal request.

### Purge

Purge is a preview and confirm operation for one typed record. The preview pins the
target revision, dependency closure, payload count, expiry, and a keyed token. Commit
fails if the preview expired or the graph changed.

A committed purge makes the target and dependent payloads unavailable through the
database API while preserving content-free structural and audit records. The
underlying LSM engine writes tombstones, so this contract does not claim immediate
physical byte erasure from storage media. Purging evidence also revokes and removes
its runtime source pin, so source export cannot rematerialize the purged payload.
Evidence projected from conversation history carries an exact Context record pin.
Retraction of the original excludes the projection from recall. Purging the
original also hides the linked evidence payload and derived memory content from
inspection. An evidence purge selects the evidence record and its dependents.
Clearing a conversation view preserves the original history records.

### Reset

`miumiu memory reset` replaces the entire closed `state-v2/content-v2` store, including
original history, ontology records, checkpoints and actions. It preserves the
physical `state-v2/runtime-context-v1` execution store, including run and effect
identities, while invalidating old content projections and pending context writes. The
command refuses to run
while the service owns the stores, then displays:

- the canonical target;
- old and new era IDs;
- entry and byte counts;
- preview expiry;
- the full confirmation digest; and
- the quarantine behavior.

The content store uses the `mmdb-content-v2` format. A previous
`state-v2/context-v1` directory stays at its original path. Opening the new
content store starts a fresh era, and the runtime store invalidates content
references from earlier eras.

The operator must type the complete digest. The MMDB store-format transaction uses a reset
journal, acquires the store lease, revalidates the plan, moves the old era to a
sibling quarantine path, and creates the new era. An interrupted transaction is
recovered on the next lease acquisition. The runtime store is preflighted before
commit; eager projection cleanup is retried from the durable era marker at the next
AssistantMemory startup. MiuMiu never deletes the quarantine automatically.

## Retention and ranking

Exact evidence and confirmed claims have no TTL. Revision pins and content-free audit records survive payload removal. Runtime model training and learned ranking promotion are outside the implemented operator surface.

## Operator commands

The native CLI exposes evidence operations, proposal adjudication, worker recovery,
artifact import, and exact source resolution:

```text
miumiu memory search <query> [--limit <n>] [--json]
miumiu memory remember --operation-id <ulid> --domain <profile|preference|note> \
  <evidence-text> [--proposition <text>]
miumiu memory inspect <typed-id> [--revision <n>]
miumiu memory correct --operation-id <ulid> claim:<ulid> \
  --expected-revision <n> <correction-text> --proposition <text>
miumiu memory retract <typed-id> --expected-revision <n>
miumiu memory purge preview <typed-id>
miumiu memory purge confirm <preview-token>
miumiu memory proposals list [--queue <all|pending-review|awaiting-adjudication>]
miumiu memory proposals accept --operation-id <ulid> proposal:<ulid> \
  --proposal-revision <n> --review review:<ulid> --review-revision <n>
miumiu memory proposals reject --operation-id <ulid> proposal:<ulid> \
  --proposal-revision <n> --review review:<ulid> --review-revision <n>
miumiu memory feedback --operation-id <ulid> --case-id <ulid> \
  --case-revision <n> --kind <kind> [--candidate <typed-id> --candidate-revision <n>]
miumiu memory jobs list
miumiu memory jobs dead
miumiu memory jobs retry --operation-id <ulid> <run-id> --expected-revision <n>
miumiu memory jobs discard --operation-id <ulid> <run-id> --expected-revision <n>
miumiu memory artifacts collection-create --operation-id <ulid> --label <label>
miumiu memory artifacts snapshot-import --operation-id <ulid> \
  --collection artifact-collection:<ulid> --expected-collection-revision <n> \
  --media-type <type> --file <path>
miumiu memory artifacts passages-import --operation-id <ulid> \
  --snapshot artifact-snapshot:<ulid> --expected-snapshot-revision <n> --file <json>
miumiu memory artifacts search <query> --collection artifact-collection:<ulid> [--json]
miumiu memory artifacts snapshot-export artifact-snapshot:<ulid> --output <new-path>
miumiu memory source-export evidence:<ulid> --output <new-path>
miumiu memory reset
```

Remember, correct, and snapshot import derive their stable observation time from the
caller-supplied operation ULID, so rerunning the same command after an unknown result
replays the original receipt. `memory search` searches reusable knowledge and operator-visible evidence through
one scope-aware lexicon in a single database snapshot. The limit applies across
all candidates. Records share identity, revision, head and payload storage.
Structured hits carry the exact knowledge pin or evidence citation.
Artifact collection recall is scoped to the selected collection.
Human-readable search output is control-escaped and bounded; `--json` emits
the structured hits and artifact provenance.

When the service is running, the CLI forwards metadata-only memory commands through
the versioned `POST /memory/operator` protocol instead of reopening leased stores.
Every privileged memory route requires the per-install capability stored at
`state-v2/memory-operator.capability`; the file is created without following symlinks,
has mode `0600`, and is required even when general daemon bearer authentication is
disabled. `daemon.authToken`, when configured, is an additional requirement.

Exact snapshot uploads and artifact/source downloads use dedicated bounded raw-body
routes rather than base64 fields in the generic JSON protocol. Downloads are streamed
to a `0600` no-overwrite staging file and accepted only after their declared length
and BLAKE3 digest verify. Ordinary memory commands connect to the daemon and start it if necessary. Reset requires stopping the service.

Passage files are strict snake_case JSON arrays. Ordinals are increasing and unique
for the whole snapshot; ranges are non-empty half-open intervals:

```json
[
  {
    "locator": {
      "ordinal": 0,
      "byte_range": { "start": 0, "end_exclusive": 128 },
      "page_range": null,
      "time_range_ms": null
    },
    "text": "Exact passage text"
  }
]
```

Snapshot and source exports are staged, synced, and atomically installed at a new
path. They never overwrite an existing destination.
