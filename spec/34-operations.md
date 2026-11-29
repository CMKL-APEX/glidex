# Long operations: imperative actions as records you can follow and cancel

**Status: design settled (2026-11-28 and 2026-11-29; tracked in #708).**
OP0 and OP1 done (§8, §10); OP2 under way (tasks 1 and 2 built). D1–D18 and the answers to O1–O5
(§9) are settled. O6 is open and doesn't block OP0–OP4.

Builds on:
- [12-reconciliation.md](12-reconciliation.md): resources as
  `{meta, spec, status}`, controllers that write only `status`, the
  work queue;
- [06-rest-api.md](06-rest-api.md) and [18-grpc.md](18-grpc.md): `?wait`,
  the error model, the operation table of RPCs;
- [14-clustering.md](14-clustering.md): the replicated store, leader-only
  loops, node writes checked by the leader;
- [32-live-migration.md](32-live-migration.md): the one durable workflow
  glidex has, which this generalizes;
- hyperstor's long operations: its 04-decisions.md D120, D121 and D125,
  its 19-administration.md §23.6, and I472 (a retried start answers the
  running operation).

Read those first. This document only describes what changes.

## 0. Checked while writing

Surveyed on `main` (2026-11-28).

| # | Finding | Consequence |
|---|---|---|
| 1 | glidex has no long-operation record. Each action keeps its progress where it can: the VM's `status.migration` (with phases, deadlines and cancel), an image's `status`, a disk's `DiskPhase` and `moving`, a node's phase, a departure's `Plan`, the CA bundle's rotation step. Clients poll the resource, `/watch`, the events ring or `?wait`. | Most of the work is already durable and idempotent. What is missing is one shape to find, follow, cancel and audit these actions by. |
| 2 | The work queue, per-key backoff, `disk_retry`, the disk `busy` map and image download tasks live in memory. A leader change restarts every retry from zero, and resyncs rebuild the queue. | Fine for level-triggered work (the record is the truth). An operation records its attempts and next try in the store instead (D4). |
| 3 | `request_id` is a random token per request, for logs and audit. No mutation takes an idempotency key. Migration and disk create are idempotent by construction (one migration per VM; a hyperstor volume id derived from the disk's id). | A retried start must answer the same operation (D6). |
| 4 | The audit log records API requests. Controller steps are not audited, except the D12 `spec.power` write of 12-reconciliation.md §6.2. A migration's automatic cancel, a forced stop at a deadline or a compensation step leave no audit line. | Operations audit their start, their end and each step that acts outside the record (D9). |
| 5 | `glidex_api::Operation` (`crates/glidex-api`, 18-grpc.md §5) is the name of the table of RPCs: each one's Cedar action, read or write, and its REST twin. | The resource needs a name that doesn't collide in code (O1). |
| 6 | hyperstor already has long operations: a row per operation in its map service's replicated store (on glidex-raftstore), `OperationService` with Get, List, Watch and Cancel, `hsctl op list\|watch\|cancel` and `--wait`, audit at start, end and cancel, resumed by a new leader, kept a week. Since I472 a row changes in one transaction and a retried start answers the running operation. | Use the same shape, so one client library, one UI component and one shared store crate serve both (D11). |
| 7 | Live migration's three state machines (leader, source, target) each step from the record. Every step is safe to repeat. A new leader picks the record up where it is. | This is the execution model for every operation (D3). No step journal or generic compensation framework is needed. |
| 8 | glidex has no metrics endpoint (no Prometheus export). Its own state is watched through API summaries: `GET /system/reconcile` (the controllers' queue), and `cluster status`'s lines such as Raft's `STALLED` (14-clustering.md D30), which gxctl and the UI's cards show. | Operations are watched the same way (D13). An export to a monitoring system is O6. |

## 1. Goals and non-goals

**Goals:**
- One record for each imperative action that outlives its request: found by id, listed, watched, cancelled and audited the same way.
- An operation survives a restart or a change of leader, and resumes where its record says.
- A retried request answers the operation it started, not a second one.
- The same record shape and API as hyperstor.

**Non-goals:**
- A workflow engine. There is no step journal, no generic saga or compensation framework, and no executor leases. Each kind of operation is a small controller over its record (D3).
- Replacing reconcilers. "This VM should be running" stays desired state (D1).
- Workflows across two Raft groups. glidex owns any operation that spans glidex and hyperstor (D12).
- Billing per operation (D10).

## 2. Decisions

| # | Decision | Why |
|---|---|---|
| D1 | (Settled 2026-11-29.) **Desired state stays in reconcilers; an operation is an imperative action with an end.** An action becomes an operation when it has an end (done, failed, cancelled), can be cancelled, and its progress isn't the resource's desired state: a migration, a disk move, an image import, an evacuation. Create, start, stop, resize and delete stay spec writes followed by `?wait`. | A reconciler converges for ever and has no end to report. An action modelled as desired state can't say "cancelled" or "failed after 3 tries". Forcing everything into operations would lose level-triggered recovery. |
| D2 | (Settled 2026-11-29.) **An operation is a record in the replicated store**, table `operations`, as `{meta, spec, status}` (§3). `spec` is the request and `cancel`. `status` is the phase, progress, attempts and result. Finished operations are kept a week, then pruned by the leader. The shared record of D11 has this shape too, so hyperstor's flat rows (`state`, `done`, `message`, …, with `Cancelled` written by its API) move to it in OP0: its cancel becomes `spec.cancel`, and its rows written before stay readable. | The store is what survives a leader change. The envelope keeps 12-reconciliation.md's rule that the API writes `spec` and controllers write `status`, so a cancel is a spec write and the end is the controller's (D5). |
| D3 | (Settled 2026-11-28.) **Each kind runs as a controller over its record, on the leader.** Every step is idempotent, carries the operation id, and asserts the state it starts from. A step's effect is recorded in the operation's `status` (or in the resource's, as `status.migration` is) in the same write that moves the phase. A new leader resumes running operations from their records. | This is how live migration and hyperstor's range splits already work. Raft leadership (`can_write`) fences the record's writes, and the leader checks node writes field by field, so executors need no leases of their own. |
| D4 | (Settled 2026-11-29.) **Retries and deadlines are in the record.** `status.attempts`, `status.next_try_at` and `spec.deadline` (each kind has a default). Backoff doubles from 1 s to 5 min, as the work queue's does. A deadline that passes ends the operation as failed, after its compensation (D5). | An in-memory backoff restarts on every leader change (§0 #2). A deadline makes "stuck for ever" impossible. |
| D5 | (Settled 2026-11-28.) **Cancel is `spec.cancel`**, written by the API. The controller ends the operation as `cancelled` at its next step, after undoing what it can (each kind says what, §6). Past its point of no return, an operation ignores the cancel and finishes (a migration after the switch). | The API never writes `status` (D2), so a cancel can't race a progress write. Whether a kind can be cancelled, and how far, is the kind's decision, stated in its table row. |
| D6 | (Settled 2026-11-29.) **A retried start answers the running operation that does the same.** Each kind defines "the same" from its request (the same VM migrated, the same disk moved to the same datastore). The check and the insert are one write. The answer is the running operation, with `200` instead of `202`. No `Idempotency-Key` yet (O2). | A client that timed out and retries follows one operation (hyperstor I472). For these actions the request names the work, as a derived id does for creates. |
| D7 | (Settled 2026-11-28.) **The resource it acts on links to it.** The target records the running operation's id (as `status.operation`), and actions that conflict answer `409` with `details.operation`. A migration's `409 migrating` becomes this rule. | One place says "busy, and with what". The UI shows the operation on the resource's page. |
| D8 | (Settled 2026-11-29.) **One API**: REST `GET /operations`, `GET /operations/{id}`, `GET /operations/{id}?wait=N`, `POST /operations/{id}/cancel`. RPC `OperationService` with `GetOperation`, `ListOperations`, `WatchOperation` and `CancelOperation`, the same messages as hyperstor's. Actions that start one answer `202 {operation}`, and `?wait` follows it. gxctl gets `op list\|get\|watch\|cancel` and `--wait`. | The same shape as hyperstor (§0 #6). A dropped client reattaches by id. |
| D9 | (Settled 2026-11-29.) **Audit at start, at each step that acts outside the record, and at the end**, as principal `system:<controller>` (for example `system:migration`), with the operation id and the user who started it. A cancel is audited as the user who asked. | Answers "who did this to my VM, and why" for steps no request made (§0 #4). |
| D10 | (Settled 2026-11-29.) **Operations aren't metered as such.** Meters an operation causes carry its id: migration's `migration.cpu.used` and `migration.vmio.*` already exist. | Usage is what is billed. The id lets a chargeback report attribute it. |
| D11 | (Settled 2026-11-28.) **The record, its table and its store code are shared with hyperstor**, in glidex-commons: the record, one-transaction update and start, the resume loop, retention, and a resume cursor (`status.cursor`, opaque to the store). Kinds and their controllers stay in each project. | Both projects store operations on glidex-raftstore. One implementation means one set of fixes, such as I472. |
| D12 | (Settled 2026-11-28.) **glidex owns an operation that spans glidex and hyperstor.** It calls hyperstor's primitives, which are idempotent (derived ids, I472) and fenced (leases, `promote`). When it starts a hyperstor operation (a flatten), it records that operation's id in its own `status` and follows it. It never splits one decision across both stores. | Two Raft groups can't commit together. One owner keeps one record of truth and one place to resume from. |
| D13 | (Settled 2026-11-28.) **Operations are watched as the rest of glidex is: through an API summary, `cluster status` and the UI.** `GET /system/operations` (action `readSystemStatus`, as `/system/reconcile`) answers, by kind: how many run, how many ended in the last hour by outcome, and the oldest running one's age. It also lists running operations that need a look: those retrying (`status.attempts` ≥ 3) and those within 10 % of their deadline. `cluster status` and gxctl print a `SLOW OPERATIONS` line when that list isn't empty, and the UI's cluster page shows it as a card. | A deadline (D4) ends a stuck operation, but only at its deadline. This shows one that is struggling before then, where operators already look (§0 #8). |
| D14 | (Settled 2026-11-28, O1.) **The resource is named `Operation`** (`OperationService`, `/operations`, gxctl `op`), as in hyperstor and Google's long-running operations. The RPC table's type, `glidex_api::Operation` today, is renamed `Rpc` in OP1. | One name for one idea in both projects. The rename is internal to `glidex-api`. |
| D15 | (Settled 2026-11-29.) **Rolling upgrades: a new table and a new write origin behind a feature level.** The table is `operations` (`TableId` 67, cluster-scoped) and the runner writes as `Origin::Operations`, which is the leader's own: not a node-status origin, so a follower never forwards it. Both come with `OPERATIONS_FEATURE_LEVEL` (3; the build's `FEATURE_LEVEL` is raised to it), as datastores came with level 2. Until every server reports it, nothing writes the table: `ListOperations` answers empty, `GetOperation` and `CancelOperation` `not_found`, a start `503 operations_unavailable`, and the runner idles. The API's writes (a start, a cancel) are `Origin::Api`. | A member of the release before can't decode a write set that names a table or an origin it doesn't know (14-clustering.md §6.6). Agents never see the table: it isn't shared with them. |
| D16 | (Settled 2026-11-29.) **A test-only kind.** OP1 has no real kinds. `sleep {ms, steps, fail}` steps `steps` times `ms` apart, with progress in `steps`; its first `fail` tries fail and are retried (D4); a cancel ends it at its next step; it resumes from its record (the cursor holds when its next step is due). It exists only with the control plane's cargo feature `test-kinds`, which the crate's own tests turn on through a dev-dependency on itself; a release build has no kinds, and a row of a kind it doesn't know is left out. It is started only by tests, through the start path every kind takes. | Tests the record, the runner, resume, cancel, retries and the API end to end, without a real kind and without shipping one. |
| D17 | (Settled 2026-11-29.) **Permissions per operation.** `OperationService`'s RPCs and their REST twins are declared `authenticated`, as `WatchEvents` is; the service decides per operation. Each kind names its target's entity and the action that reads it (the test kind: the Cluster, `readCluster`). `GetOperation` and `WatchOperation` answer `not_found` when the caller can't read the target, and `ListOperations` leaves such operations out. `CancelOperation` also needs the action that starts the kind (the test kind: `snapshotCluster`, a cluster administrator's, with step-up) and is audited under that action, not as `authenticated` (`Caller::audit_as`). | Seeing an operation shows what happens to its target; a caller who can't see the target mustn't learn the operation exists. A cancel is as strong as a start. |
| D18 | (Settled 2026-11-29.) **Audit (D9) as it is built.** The runner audits an operation's end, and each step of a kind that acts outside the record, with `store::audit_system`: principal `system:<controller>` (the test kind's controller is `sleep`), the kind's start action, the target and its project, and in `details` the operation id, the kind, the step (`end`), who started it, and for an end its state, message, failed tries and who cancelled it. A start is audited by the request that makes it, with `details.operation`; a cancel by its request, as the user who asked. | The same record shape as the VM controller's D12 stop, so one query finds what the control plane did on its own. |
| D19 | (Settled 2026-11-29.) **`migrate` wraps the migration record, it doesn't replace it.** The VM's `status.migration` stays the record that the leader, the source and the target step (32-live-migration.md §4), with its own time limits and its point of no return. The `migrate` kind's step only follows it. It copies the phase into `status.phase`, the memory sent into `done`/`total` (unit `bytes`, against the VM's memory), and ends the operation when the migration ends: `done` at `Committed`, `failed` at `Failed` with its reason, and `cancelled` when it failed after a cancel was asked. `status.migration.operation` and the VM's `status.operation` (D7) name the operation. | The three state machines are built, checked on hosts (LM6) and safe across a leader change. A second record that also stepped the migration would be two truths. Following keeps one, and the operation adds what migration lacks: an id, a uniform cancel, `gxctl op`, the summary (D13) and audit (D9). |
| D20 | (Settled 2026-11-29.) **Starting a migration starts the operation.** `POST /vms/{id}/migrate` and `MigrateVm` check as now, then start the operation through the start path (§4) in the same step as the migration record. They answer the VM as now, plus `operation`. A start for the same VM to the same node (or with no node, while one runs) answers the running operation (D6). One to another node answers `409 migrating` as now, with `details.operation` (D7). With operations not yet on (below D15's level), a migration starts as before, without an operation. Nor does one whose source or target reports a feature level below 4 (`MIGRATE_OPERATION_FEATURE_LEVEL`): level 3 has the operations table, but its nodes drop the migration record's `operation` when they write their steps, and the leader refuses those (found before the 2026-11-29 rollout of OP2's first tasks; fixed in a follow-up). | Clients that read the VM keep working. Those that know operations follow the id. |
| D21 | (Settled 2026-11-29.) **Cancel goes through the operation.** `CancelOperation` on a `migrate` operation takes `migrateVm` on the VM. The kind's undo is today's cancel, which writes `Cancelling` and lets the source and the target release, and is ignored past the point of no return, where the migration commits and the operation ends `done`. `POST /vms/{id}/migrate/cancel` and `CancelMigration` stay, and cancel the VM's operation (or, for a migration without one, act as now). | One cancel for every kind, and the old routes keep working. |
| D22 | (Settled 2026-11-29.) **`409 migrating` carries the operation.** Actions refused while a migration runs (stop, restart, place, `start --node`, delete; 32-live-migration.md decision 16) keep their code and add `details.operation`. | D7's rule, without breaking a client that matches the code. |
| D23 | (Settled 2026-11-29.) **Migrations in progress at the upgrade keep running without an operation.** Nothing back-fills one. An operation is made only at a start. | The leader's loop follows the record either way. A back-filled operation would have no start to audit. |

## 3. The record

| Field | In | Meaning |
|---|---|---|
| `meta.id` | meta | Random, 16 hex digits |
| `meta.created_by` | meta | The principal that started it |
| `meta.project`, `meta.tenant` | meta | The target's, for visibility and Cedar (D8) |
| `meta.created_at` | meta | When it started, in milliseconds |
| `spec.kind` | spec | `migrate`, `move-disk`, `import-image`, `evacuate`, … (§6) |
| `spec.target` | spec | `{type, id}`, as `{vm, …}` |
| `spec.request` | spec | The kind's request, enough to run it again |
| `spec.deadline` | spec | When it gives up (D4) |
| `spec.cancel` | spec | Set by `CancelOperation` (D5) |
| `status.state` | status | `running`, `done`, `failed`, `cancelled` |
| `status.phase` | status | The kind's own step name |
| `status.done`, `status.total`, `status.unit` | status | Progress, such as `bytes` or `PGs` |
| `status.attempts`, `status.next_try_at`, `status.last_error` | status | Retries (D4) |
| `status.cursor` | status | Opaque: where a resumed step carries on |
| `status.external` | status | Ids of operations it follows elsewhere, such as hyperstor's (D12) |
| `status.message`, `status.finished_at` | status | How it ended |

## 4. Lifecycle

1. **Start.** The API checks the request and Cedar. In one write it either finds a running operation that does the same (D6) or inserts a new one and sets the target's `status.operation`. It audits the start and answers `202`, or `200` for one already running.
2. **Run.** The kind's controller, leader only, steps through its phases (D3). Each step is one write of `status` with any effect on the target, conditional on the phase it read.
3. **Resume.** A new leader lists running operations and queues each one. A step half-done before is safe to repeat.
4. **Cancel.** The API sets `spec.cancel`. The controller undoes what its kind can and ends the operation `cancelled` (D5).
5. **End.** `done`, `failed` (after its retries or its deadline) or `cancelled`. The target's `status.operation` is cleared in the same write. The end is audited.
6. **Prune.** The leader removes operations finished more than a week ago.

## 5. API, clients and permissions

- **REST** and **RPC** as D8. List filters by `kind`, `target`, `state` and `project`.
- **Cedar:** reading an operation needs read on its target. Cancelling one needs the action that starts its kind (`migrateVm` cancels a migration). Actions are added to the operation table (18-grpc.md §5).
- **UI:** a running operation shows on its target's page with progress and Cancel. A cluster page lists recent operations.
- **Events:** the existing per-kind events stay (`MigrationStarted`, …) and carry `operation`.
- **Monitoring (D13):** `GET /system/operations`, the `SLOW OPERATIONS` line of `cluster status` and gxctl, and a card on the UI's cluster page.
- **Finding an operation again** when the answer to its start was lost: resend the same start (D6), read the target's `status.operation` (D7), or list by target (`gxctl op list --target vm:<id>`).

## 6. What becomes an operation

| Action | Today | As an operation | Cancel undoes |
|---|---|---|---|
| Live migration (32-live-migration.md) | `status.migration`, `migrate/cancel` | Kind `migrate`. `status.migration` stays the phase record, and the operation wraps it; `migrate/cancel` becomes `CancelOperation` (the old route kept as an alias). | Both sides released, before the switch |
| Disk move (24-storage.md) | `moving: MoveSpec`, disk conditions | Kind `move-disk` | The copy is deleted, the disk stays |
| Image import | image `status`, `retry_seq` | Kind `import-image` (the pull and each datastore copy) | The partial download is deleted |
| Evacuating a node | not built (32-live-migration.md O4) | Kind `evacuate`: one `migrate` per VM, as its children | Children not started are dropped |
| A node's departure (14-clustering.md) | `Plan` with deadline | Kind `detach`, with the plan as its `spec.request` | The plan is aborted, as now |
| CA rotation (14-clustering.md) | four steps from `ca_bundle` | Kind `rotate-ca` | Not cancellable after the first step |
| VM create, start, stop, delete | spec and `?wait` | Not an operation (D1) | — |

## 7. Shared code (glidex-commons)

A crate (working name `glidex-ops`) on glidex-raftstore, used by both projects:
- **The record:** `Op<Kind, Request, Status>`, generic over each project's kinds.
- **Table helpers:** `begin` (find-or-insert, D6), `update` (read, change and write in one transaction), `list`, `prune`.
- **The resume loop:** on becoming leader, queue every running operation.
- **The deadline and backoff rules** of D4.

hyperstor's `operations.rs` moves onto it first: it already has these behaviours since I472. Its rows change shape to the envelope (D2). The new code reads rows in the old flat shape, and the first write of each row stores the new shape, so a member of the release before and one of the next can share a store during a rolling upgrade (glidex-commons' AGENTS.md: stored formats stay readable by the release before). Its API's cancel writes `spec.cancel`, and its runner ends the operation, as D5. glidex then builds on it.

## 8. Milestones

| Milestone | What | Needs |
|---|---|---|
| OP0 | The shared crate in glidex-commons; hyperstor's operations moved onto it, rows in the envelope (D2) and cancel through `spec.cancel` (D5), with no change seen through its API | — |
| OP1 | glidex's `operations` table, `OperationService`, REST, gxctl `op`, audit (D9), the resume loop, `/system/operations` and the `SLOW OPERATIONS` line (D13), the `Rpc` rename (D14); no kinds yet | OP0 |
| OP2 | `migrate` as an operation (the first kind, wrapping `status.migration`); `?wait` and the UI's migration progress through it | OP1 |
| OP3 | `move-disk` and `import-image` | OP1 |
| OP4 | `evacuate` (after 32-live-migration.md O4), `detach` and `rotate-ca` | OP2 |

### OP1's tasks

| # | Task | State |
|---|---|---|
| 1 | glidex-commons pinned at v0.2.1 (with `glidex-ops`); the RPC table's type renamed `Rpc` (D14) | Done (#712) |
| 2 | The `operations` table and `Origin::Operations` behind `OPERATIONS_FEATURE_LEVEL` (D15); the record over `glidex-ops` with the test kind (D16); the leader's runner, which resumes running operations on a new leader, retries with backoff, ends at a deadline or a cancel, and prunes after a week; `OperationService` and its REST twins with per-operation permissions (D17) and `?wait`; audit of ends (D18); gxctl `op list\|get\|watch\|cancel`; the users' docs | Done (#713) |
| 3 | `GET /system/operations`, the `SLOW OPERATIONS` line of `cluster status` and gxctl, and the UI's card (D13) | Done (#714) |

### OP2's tasks

The design is D19–D23 (settled 2026-11-29, with O7 and O8 answered).

| # | Task | State |
|---|---|---|
| 1 | The `migrate` kind. Its step follows `status.migration` (D19). The start through the operation in `migrate_vm` and `MigrateVm`, with the answer and its `operation` (D20). `status.migration.operation` and the VM's `status.operation`. Visibility on the VM (`readVm`). **Widened** (2026-11-29) to the runner's half of D21: a kind says how it takes a cancel, and `migrate` asks today's cancel once, then follows the migration to its own end (`cancelled` before the switch, `done` after); the cancel step is audited (D9). Tests: the mapping from each phase and end (unit); a randomized test of starts, cancels, failures and leader changes against a model of the migration record; the cluster's live-migration tests checked with the operation beside the record. | Built |
| 2 | The old routes (`POST /vms/{id}/migrate/cancel`, `CancelMigration`) as aliases of the operation's cancel (D21; today they act as before, and the operation follows the record they write). `details.operation` on the other `409 migrating` answers: stop, restart, place, `start --node`, delete (D22; a second `migrate` has it since task 1). The audit of a migration's end and cancel checked under `migrateVm` through the API (task 1 audits them as the runner's). Tests: a cancel across a leader change. | Built |
| 3 | Clients: gxctl `migrate --wait` follows the operation (`WatchOperation`), and the UI's migration progress reads it. The memory sent is filled as the copy goes (32-live-migration.md §14, which names `bytes` and `iteration` as not filled yet). Users' docs. | — |
| 4 | The host check: a live migration on the test cluster, followed with `gxctl op watch`, then cancelled once before the switch (a check in 32-live-migration.md §12, LM6's style). | — |

## 9. Open questions

Answered 2026-11-28 (O1–O5) and 2026-11-29 (O7, O8):

| # | Question | Answer |
|---|---|---|
| O1 | The name, given `glidex_api::Operation` (§0 #5). | `Operation`; the RPC table's type is renamed (D14). |
| O2 | Also take an `Idempotency-Key` (kept 24 h) for actions whose request doesn't name what they make? | Not yet: D6 covers every kind in §6, and a key comes with the first kind that needs one. Nothing in glidex or hyperstor takes one today. The gap it would close is elsewhere: after `503 leader_changed`, glidex's UI resends GET, PUT and DELETE but not POST, because a plain create (a VM, a disk, a network) could run twice. A key for those creates is a separate change, not this spec's. |
| O3 | Is `?wait` on a VM write followed through an operation? | No. VM writes stay desired state (D1). |
| O4 | Should controller steps of reconcilers (not operations) also be audited as `system:<controller>`? | Yes, as a change to 12-reconciliation.md, not this spec. |
| O5 | How long are finished operations kept? | A week, as hyperstor (D2). |
| O7 | Does a `migrate` operation have a deadline of its own (D4)? | No: the migration's own limits (120 s to prepare, 900 s to send, 30 s for a node gone; 32-live-migration.md §4) end it, and a second clock could fail an operation whose migration then commits. |
| O8 | Progress for `migrate`: the memory sent against the VM's memory, or a phase count? | Memory, in `bytes`, `done` capped at `total` until the switch (a pre-copy can send more than the VM's memory), the pass in the message. |

Open:

| # | Question | Recommendation |
|---|---|---|
| O6 | Export operations, and glidex's other health (the reconcile queue, Raft stalls), to a monitoring system such as Prometheus? | Not in this spec: glidex has no export of any kind yet (§0 #8), and one for operations alone would be the odd one out. Decide it for all of glidex's health at once. |

## 10. Status

| | |
|---|---|
| Spec \| Code | Design settled (2026-11-29; D15–D18 for OP1). OP0 done (glidex-commons v0.2.1, hyperstor #484). OP1 done, its three tasks built: the RPC table's type renamed `glidex_api::Rpc` (D14); the `operations` table (67) and `Origin::Operations` behind feature level 3 (D15); `operations` in the control plane, on `glidex-ops`, with the test-only `sleep` kind (D16); the leader's runner (`operations::runner`); `glidex.operation.v1.OperationService` (Get, List, Watch, Cancel) and `GET /operations`, `GET /operations/{id}[?wait=N]`, `POST /operations/{id}/cancel`, checked per operation (D17); audit of ends as `system:<controller>` and of cancels under the kind's start action (D18); gxctl `op list\|get\|watch\|cancel`; the REST, RPC and gxctl docs. Task 3 (D13): `operations::summary`, one function over the records and a clock, which `GET /system/operations` (`readSystemStatus`, REST only, never relayed to a node) answers whole: by kind, running, ended in the last hour by outcome and the oldest running one's age; and the running ones that need a look, `retrying` (3 failed tries or more) or `near deadline` (less than a tenth of the time given left; near wins when both), oldest first; `enabled: false` and empty below the feature level. `GetClusterStatusResponse.slow_operations` (field 14: the count and the oldest 5, with id, kind, target, reason and tries) on a server and on a standalone host, not on an agent; gxctl's `! SLOW OPERATIONS` line; the UI's **Slow operations** card on the Cluster page (also on a standalone host's), from the polled status, shown only while there are any. OP2 task 1 (`migrate`): `Work::Migrate {vm, node, downtime_ms}` in release builds, target `vm:<id>` (the target of the VM's own audit lines), scope the VM's project and tenant, read with `readVm` on the VM, started and cancelled with `migrateVm`, unit `bytes`, no deadline (O7), audited as `system:migration`; one runs per VM (`Work::same` is the same VM). The step (`operations::migrate::step`) reads the VM from the store after the operation's record (`runner::Seen`), never writes it, and maps the record: its phase into `status.phase`, `bytes` capped at the VM's memory into `done` (never going back), the pass into the message; `done` when the record is gone (only the commit clears it) or `Committed`, `cancelled` at `Failed` with `cancel_asked`, `failed` at `Failed` otherwise with its reason, and `failed` when the VM is gone or its record names another operation. A kind says how it takes a cancel (`OnCancel`): `sleep` ends at once (`Undo`), `migrate` follows (`Follow`): the runner calls today's cancel once (`VmManager::cancel_migration_of`, only of the migration that operation follows; nothing past the point of no return), records it (`status.cursor` = `stop-asked`) and audits the step (`cancel`), then follows the record to its end. The start (`VmManager::start_migration`, and `__start_migration_for_tests` without the checks): with operations on, the operation's row, the record's `operation` and the VM's `status.operation` are written in one write of the store, as `Origin::Api` (`Commit::begin_operation`), so neither is ever stored without the other; a start for the VM's migration in progress to its node or to none answers its running operation (`200`, `operation_running` in the audit, D6); one to another node, for a migration from before the upgrade, or while the operation of a migration that has just ended hasn't ended yet, is `409 migrating` with `details.operation` when one runs. Below the feature level, nothing changes; nor when the migration's source or target is an agent that reports a lower level (a node of the release before would drop the record's `operation` when it writes its steps, and the leader, comparing the record whole, would refuse them). The VM's `status.operation` is cleared when the migration ends (the commit, `Failed`); the VM controller's status writes keep it. API: `Vm.operation` (49), `VmMigration.operation` (10), `MigrateVmResponse.operation` (3), REST the same as JSON; `POST /vms/{id}/migrate` still answers `200`. OP2 task 2: the old routes are aliases (D21): `VmManager::cancel_migration`, behind `POST /vms/{id}/migrate/cancel` and `CancelMigration`, writes the running operation's `spec.cancel` as the caller when the migration in progress has one (as `CancelOperation` does, so the runner asks the migration's cancel and audits the step), then asks the migration's cancel itself, of that operation's migration and as whoever asked the operation first, so the answer shows `Cancelling` as before; both asks are idempotent and the record ends the same. The answer adds `CancelMigrationResponse.operation` (2); the request is audited under `migrateVm` as the caller, with `details.operation` and `operation_kind`; without an operation (D23, or below the feature level) the routes act as before; `409 not_migrating` and the other codes are kept. `409 migrating` carries the operation (D22) once, in the error: `VmManagerError::Migrating {vm, operation}`, made from the VM (`VmManagerError::migrating`: its `status.operation`, else its record's) by every refusal (stop, pause, `PATCH`, restart (a stop, then a start), place, `start --node`, delete, a second migrate; and, from the running operation, a start while the operation of a migration that has just ended hasn't), and mapped once in `api::errors` to `details.operation`, which RPC sends as `glidex.api.v1.ErrorDetails` (spec/18 §7); task 1's `with_running` is gone. gxctl's `migrate --cancel` prints the operation. |
| Tests | `operations::tests`: the record, a retried start (D6), steps and progress, cancel, retries and backoff, deadline, prune, a row of an unknown kind, and a randomized run against a model (starts with repeats, cancels, failing tries, deadlines, a jumping clock, leader changes: at most one running per work, each ends once, a cancelled one never runs again, progress never goes back). `tests/operation_tests.rs`: REST and Connect through the router with authentication: visibility (`404`, filtered lists), filters, the cancel audited as `snapshotCluster`, `?wait`, the end's audit, `WatchOperation` to the end with a retry. `cluster_tests::operations_resume_on_a_new_leader_and_wait_for_every_server`: refused below the feature level, resumed to done by a new leader, cancelled through a follower after the leader changed, each ended once. gxctl's `op` output. The RPC table's tests (`glidex-api` `lib.rs`, `every_route_maps_to_a_schema_action`). Task 3: `operations::summary::tests` with a fixed clock (counts by kind, an end 61 minutes ago left out, the oldest age, retrying at 3 tries and not 2, near a deadline below a tenth and not at it, no deadline never near, the summary below the feature level); `tests/operation_tests.rs` `system_operations_and_cluster_status_show_the_ones_that_need_a_look` (through the router: `GET /system/operations` refused without `readSystemStatus`, the summary, `cluster status` over REST and Connect on a standalone host); gxctl's `SLOW OPERATIONS` line (clustered and standalone); the UI e2e `cluster.spec.ts` (the card, and no card while there are none; not run yet). OP2 task 1: `operations::migrate::tests` (every phase, `Committed` and a cleared record, `Failed` with and without a reason and with a cancel asked, the VM gone, a record of another operation or of none; progress capped, not going back, unfilled bytes, the pass, a wait when nothing changed); `operations::migrate_tests` on a manager: the start writes both and answers a repeated start, another node refused, the step to the commit; a migration without an operation left as it was; and `random_migrations_against_a_model` (8 seeds × 300 rounds and a drain: starts to random nodes or none, every writer's step of the record, failures, cancels through the operation and the old route before and after the switch, leader changes: one running per VM, a repeated start answers it, each ends exactly once and as its record ended, the VM's `operation` names the running one, the step never writes the VM). `cluster_tests::a_migrations_operation_follows_its_record` (a server and two agents, the target's steps played by the test as in the record's test): none below the feature level; the operation on the VM and in `GET /operations/{id}`; a repeated `POST /vms/{id}/migrate` answers it, another node `409 migrating` with `details.operation`; preparing, switching, done at the commit; cancelled through `CancelOperation` before the switch, done after it; each end audited once as `system:migration` under `migrateVm`, and each cancel step. OP2 task 2: `api::errors` (`migrating` with and without the operation); `random_migrations_against_a_model` now cancels through the old route as the alias does (the operation asked, by the first who asked, or none; across its leader changes); `tests/operation_tests.rs` `the_old_cancel_route_goes_through_a_migrations_operation_as_the_one_who_asked` (authentication on: `409 migrating` with the operation on stop; the alias answers `Cancelling` and the operation; its request audited under `migrateVm` as the user with `details.operation`; the runner's cancel step and the end as `system:migration` with the user as `cancelled_by`, once each; asked again by either route, the first ask stands; `not_migrating` after); `cluster_tests::a_migrations_old_cancel_routes_and_its_refusals_name_its_operation` (stop, delete, place, `start --node` and migrate to another node, over REST and Connect: `migrating` with `details.operation`, without it below the feature level, where the alias cancels as before; the REST alias twice and `CancelOperation` before the switch, cancelled; the RPC alias, cancelled; the alias after the switch, done; each runner's cancel step and end audited once, with who cancelled; requests aren't audited there, with authentication off); gxctl's cancel line |
| Not yet | OP2 tasks 3–4 (`gxctl migrate --wait` and the UI through the operation, the memory sent filled, the host check). A cancel across a leader change is checked against the model (`random_migrations_against_a_model`), not in a cluster test of several servers. No migration through `POST /vms/{id}/migrate` runs to its end in a test (its checks need hyperstor disks and a recorded CPUID: LM4's limit); OP3, OP4; the UI e2e for the Slow operations card (not run yet); O6 open |
