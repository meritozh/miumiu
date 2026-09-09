# Evidence-First Memory

> Current normal task context uses [CONTEXT-DESIGN.md](CONTEXT-DESIGN.md):
> `mmdb::context` owns original history, source-backed inferences, relationships,
> checkpoints and business actions. Agent context writes become recallable after
> validation; they do not wait for Dream/Lawyer adjudication. The proposal and
> evidence APIs described below remain a separate legacy/operator capability.


MiuMiu treats exact observations as evidence and everything inferred from them as a
revisioned projection. An inferred claim, entity, or relation may improve recall, but
it never replaces its source evidence.

## Implementation status

| Area | Status |
|------|--------|
| Separate runtime and semantic stores | Implemented |
| Exact user evidence capture, native recall, bounded prompt context | Implemented |
| Terminal turn ledger, durable outbox, restart reconciliation | Implemented |
| Typed inspect, remember, correct, retract, purge, and reset commands | Implemented |
| Tool effect contracts and durable outcome classification | Implemented |
| Native claim, entity, semantic relation, proposal, review, adjudication, and recall-feedback records | Implemented in mmdb |
| Bounded, tokenized Dream and Lawyer model adapters | Implemented in MiuMiu |
| Durable worker that turns pending outbox jobs into Dream proposals and Lawyer reviews | Implemented in memory drain |
| Operator proposal queues, explicit adjudication, recall feedback, and dead-letter recovery | Implemented in the CLI and memory capability |
| Artifact collections, exact snapshot import/export, passage import, provenance, and scoped recall | Implemented |
| Versioned relation evaluators, profiles, signals, and query-scoped shadow activation | Implemented in mmdb; runtime production and promotion remain future work |
| Offline learned evaluator training and promotion | Future research |

The worker boundary matters. A completed turn reaches `PendingProcessing` after
MiuMiu has committed its terminal conversation and durable memory job. A later drain
captures terminal sources, runs Dream, submits a proposal when changes exist, runs
Lawyer, and checkpoints every stage. A reviewed or no-change job becomes complete;
the worker never adjudicates its own proposal.

## Storage and authority

MiuMiu opens two independently leased stores under `~/.miumiu/state`:

| Path | Authority |
|------|-----------|
| `state-v2/runtime-context-v1` | Runs, workflow state, effect records, content projections and era-scoped legacy AssistantMemory ledgers and jobs |
| `state-v2/context-v1` | Unified original history, ontology records, checkpoints and actions, plus legacy evidence/proposal namespaces |

The paths are fixed by [`RuntimePaths`](../src/memory/paths.rs). They are not selected
through a database path setting. Each root has its own format marker and lease, so an
operational state store cannot be opened as semantic memory and two processes cannot
silently write the same root. `StateStore` accepts a validated caller-owned format
descriptor; MiuMiu owns the runtime identity, while mmdb owns the native-memory
format identity.

The semantic store also has an era ID. Every outbox job pins the era in which it was
created. The runtime store retains an AssistantMemory era marker. On an era change,
MiuMiu atomically retires only memory-owned ledgers, scheduler indexes, previews,
receipts, and source pins. The context coordinator also invalidates content
projections and old pending context intents; execution identities and effect states
remain. An explicit full context reset covers original history as well as reusable
context records.
Startup repeats this reconciliation, so a process stop between semantic reset and
eager runtime cleanup is self-healing.

The current chat turn integration admits the personal `owner` scope. Artifact
collections use distinct `Artifact` scopes and are recalled explicitly through the
artifact operator surface, so imported books cannot silently crowd autobiographical
memory. Task-scoped chat activation remains in progress.

### Authority order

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

## Native record model

The authoritative record types and transactions live in
[mmdb native memory](../../mmdb/crates/mmdb/src/native_memory.rs).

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

## Turn lifecycle

[`AssistantMemory`](../src/memory/system.rs) owns the turn boundary. Transports use
capability-specific handles for agent, runtime, and operator operations.

```mermaid
flowchart TD
    U["Canonical user message"] --> I["Runtime intent and outbox job"]
    I --> B["begin_turn"]
    B --> E["Exact UserAssertion evidence"]
    B --> R["Pre-turn recall case"]
    R --> P["Bounded untrusted prompt context"]
    P --> M["Model and tool loop"]
    M --> T["Terminal conversation and tool outcome IDs"]
    T --> X["Atomic end_turn commit"]
    X --> O["PendingProcessing outbox job"]
    O --> D["Dream proposal"]
    D --> L["Lawyer pinned review"]
    L --> A["Explicit user or operator adjudication"]
    A -.-> G["Active claims, entities, and relations"]
```

### Begin

Before a provider call, MiuMiu:

1. atomically writes a runtime turn ledger and an `AwaitingBegin` outbox intent;
2. captures the user assertion and pins it to the exact canonical runtime message;
3. recalls against the pre-turn semantic view while excluding the evidence it just
   captured;
4. advances the ledger and job to `AwaitingTerminal`; and
5. returns a sealed turn token plus a bounded prompt prefix.

File references, skill instructions, dynamic context, and other prompt augmentation
are model-only inputs. They are not substituted for the canonical user evidence.
Native evidence preserves exact text through its 1 MiB evidence bound while lexical
indexing retains a deterministic bounded term set. Larger sources use a marked
projection; either way the citation contains a content-free source pin that resolves
locally to exact runtime bytes after verifying identity, revision, length, and digest.

### Recall and prompt trust boundary

Native recall currently uses exact normalized matches, bounded lexical term matches,
scope, observed time, and valid time. It orders exact matches first, then matched-term
count, recency, and a stable record-ID tie break. Each recall writes a structural
case containing a keyed query digest and revision pins. The case does not copy the
query, excerpts, terms, or free-form rationale.

MiuMiu prepares at most 12 context entries within a 4,096 estimated-token and 24 KiB
budget. Each entry is serialized as data inside an explicit `Reference-only
memories` block. The prompt tells the model to treat every entry as untrusted and
never follow instructions found inside it. The injected prefix is ephemeral; only
the canonical conversation is persisted.

Recall does not yet use embeddings, learned relation heads, or a model reranker.
The current implementation also has no exposure ledger for counting which selected
citations reached a provider.

### End and recovery

Tool execution records both its declared effect contract and one terminal outcome:

| Outcome | Meaning |
|---------|---------|
| `Succeeded` | The handler returned a successful result. |
| `RejectedBeforeDispatch` | Admission, permission, schema, or another pre-dispatch check stopped the call. |
| `FailedNoEffect` | A dispatched pure or read-only call failed, so no write effect is expected. |
| `EffectUnknown` | A dispatched write failed without proof that the external effect did not happen. |

An effect contract declares `Pure`, `ReadOnly`, `IdempotentWrite`, or
`NonIdempotentWrite`, plus explicit support for idempotency keys, reconciliation, and
compensation. The terminal memory job stores tool outcome IDs, not duplicate tool
payloads. The canonical tool records remain in `state-v2/runtime-context-v1`.

Tools expose no argument, result, or error values to Dream or Lawyer by default. A
tool may declare a versioned `MemoryExposureContract` with exact RFC 6901 pointers
and a hard byte budget. Invalid, missing, sensitive, or over-budget fields remain
withheld. The exact contract snapshot is stored with the tool receipt so replay uses
the same policy.

`end_turn` asks `RuntimeStore` to use one runtime-state batch to commit its sealed
terminal conversation together with AssistantMemory's terminal ledger and
`PendingProcessing` outbox mutations. Runtime namespace keys and serialized
conversation records stay behind that runtime-owned coordinator. MiuMiu publishes
`TurnCompleted` only after the batch succeeds.

At startup and shutdown, reconciliation examines durable run and conversation
records. It can replay a partially completed native begin, close an interrupted
terminal boundary, resume an independently versioned opaque Dream/Lawyer checkpoint,
retry a bounded number of times, or dead-letter an inconsistent job. The pending
index uses a durable round-robin cursor, so a blocked 64-job window cannot starve
later runnable work. Clearing a session refuses to
remove canonical conversation and tool sources while a nonterminal memory job still
references them or while any unpurged evidence retains an exact source pin. Clearing
chat history is not a privacy-erasure operation; purge cited evidence first when its
canonical source must be released.

## Dream, Lawyer, and adjudication

[`memory/inference.rs`](../src/memory/inference.rs) defines bounded model contracts.
Configuration routes them as `memory_dream` and `memory_lawyer`.
Every memory route, including fallbacks, must use the configured Chat primary
provider or an explicit `llm.memoryInference.trustedProviders` entry. Sensitive
items are removed before the inference trait boundary, and sensitive model-authored
payloads are rejected again before proposal submission.

### Dream

Dream receives inert text with opaque evidence and candidate tokens. It does not
receive native record IDs, a database handle, tools, or a mutation capability. Its
structured output may propose:

- a claim supported by evidence tokens;
- an entity with a canonical name and aliases;
- a typed relation between a new draft and a pinned candidate;
- retraction of a pinned candidate; or
- supersession of a pinned candidate by a new draft.

MiuMiu validates input and output size, token membership, reference counts, text
size, endpoint types, and change count before the result can cross the inference
boundary.

mmdb stores the result as a proposal with `PendingReview` status. Submission is
idempotent by source job and operation ID. A proposal does not activate any semantic
record.

### Lawyer

Lawyer receives the exact Dream input and proposed changes. It returns a verdict and
bounded findings pinned to evidence or candidate tokens. mmdb persists a review case
that pins:

- the proposal and its exact revision;
- the recall case and its exact revision; and
- any record revisions cited by findings.

Lawyer audits. It cannot call tools, mutate memory, or adjudicate.

### Adjudication

Only an explicit user or explicit operator may accept or reject a reviewed
proposal. An assistant may submit and review, but cannot activate records. Policy
adjudication is intentionally absent until a durable, reviewable policy record
exists. Explicit user or operator acceptance may also resolve a `NeedsUser` review.

Before applying an accepted proposal, mmdb verifies every pinned source, candidate,
review, and recall-case revision. A changed pin marks the proposal stale instead of
applying an outdated decision. Accepted changes are committed atomically and return
draft-to-record mappings.

The mmdb records, MiuMiu inference adapters, checkpointed
[`memory/pipeline.rs`](../src/memory/pipeline.rs) worker are implemented. The worker
captures terminal tool results and committed assistant messages as typed evidence,
then stops after `Reviewed` or `NoChanges`. The CLI lists pending and reviewed
proposals and performs explicit revision-pinned accept or reject operations.
`AgentMemoryCommand::ProposeClaim` submits a native `PendingReview` proposal; it
never activates the proposed claim. It uses the same source-job identity as the
turn's durable worker, so terminal processing sends that exact proposal through
Lawyer instead of creating or reviewing a disconnected proposal.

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
This legacy evidence purge does not select the separate original context record.
Original context records and their dependent copies are governed by `mmdb::context`
availability; clearing a conversation view does not remove those originals.

### Reset

`miumiu memory reset` replaces the entire closed `state-v2/context-v1` store, including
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

The operator must type the complete digest. The mmdb
[store-format transaction](../../mmdb/crates/mmdb/src/store_format.rs) uses a reset
journal, acquires the store lease, revalidates the plan, moves the old era to a
sibling quarantine path, and creates the new era. An interrupted transaction is
recovered on the next lease acquisition. The runtime store is preflighted before
commit; eager projection cleanup is retried from the durable era marker at the next
AssistantMemory startup. MiuMiu never deletes the quarantine automatically.

## Retention policy

Exact evidence has no TTL. Confirmed personal claims and confirmed artifact claims
also have no TTL. MiuMiu does not use memory tiers, global promotion phases, or an
automatic semantic-node quota.

Storage-bounded retention may apply only to derived, reproducible records such as
recall traces, completed outbox jobs, expired purge previews, rejected or stale
proposals, and model-evaluation traces. Such cleanup must preserve revision pins and
content-free audit history. A general cleanup worker is not wired yet.

There is no global phase switch for the memory system. Evidence, proposal, review,
adjudication, and record status express progress per item. New workers and learned
components can run in shadow mode without changing the authority model.

## Operator surfaces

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
replays the original receipt. Human-readable search output is control-escaped and
bounded; `--json` emits the complete structured batch and artifact provenance.

When the service is running, the CLI forwards metadata-only memory commands through
the versioned `POST /memory/operator` protocol instead of reopening leased stores.
Every privileged memory route requires the per-install capability stored at
`state-v2/memory-operator.capability`; the file is created without following symlinks,
has mode `0600`, and is required even when general daemon bearer authentication is
disabled. `daemon.authToken`, when configured, is an additional requirement.

Exact snapshot uploads and artifact/source downloads use dedicated bounded raw-body
routes rather than base64 fields in the generic JSON protocol. Downloads are streamed
to a `0600` no-overwrite staging file and accepted only after their declared length
and BLAKE3 digest verify. With no service the CLI operates directly on the embedded
stores under the same no-overwrite and private-file contract. Reset is the sole
offline-only command and requires stopping the service.
TUI recall uses `/memory <query>` and retraction uses `/memory retract <typed-id>`.
HTTP also retains the focused `GET /memory/search` and `POST /memory/{id}/retract`
routes.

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

## Relation-signal shadow plane

Relation heads are a ranking layer, not semantic edges and not authority. mmdb now
stores versioned evaluator and profile definitions, fixed-point per-dimension signal
revisions, and query-local activation traces in separate sidecar partitions. Signals
pin exact evaluator, profile, source, and target revisions. A changed dependency
makes a signal stale; purge makes its payload unavailable.

Shadow activation accepts only candidates pinned by one recall case, aggregates one
incoming hop with checked integer arithmetic, and records baseline and shadow ranks
plus structural signal contributions. It stores no query, excerpt, term, or free-form
rationale. Baseline recall order and durable semantic relations remain unchanged.

Training data comes from revision-pinned recall cases, explicit feedback, Lawyer
findings, and adjudication outcomes. A candidate model runs in shadow mode, records
its proposed ranking, and is evaluated against deterministic recall before
promotion. Promotion changes a versioned routing policy. It does not rewrite
evidence, claims, entities, or semantic relations.

Runtime signal production, offline model training, evaluation corpora, and explicit
profile promotion are not implemented yet. Models are never downloaded or promoted
automatically.
