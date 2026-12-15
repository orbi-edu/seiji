# Plan: building the cluster

> **Status:** plan for [cluster.md](cluster.md), not started. Each step is one pull request. A
> step lists what it needs first and what proves it done.

## Tracks

Four tracks run side by side. Cluster and Linux start at once; Releases starts once its key is
set up; Infrastructure waits on the open decisions.

```mermaid
flowchart LR
  subgraph R["Releases and updates"]
    R1["R1 release artifacts"] --> R2["R2 signed manifest"] --> R3["R3 root updater"]
  end
  subgraph L["Linux"]
    L1["L1 Linux build"] --> L2["L2 Linux root helpers and services"]
  end
  subgraph C["Cluster"]
    C1["C1 async Store"] --> C2["C2 one-request writes"] --> C3["C3 rqlite backend"]
    C2 --> C4["C4 nodes and heartbeat"] --> C5["C5 node API, mTLS"] --> C6["C6 placement and routing"]
    C6 --> C7["C7 local activity, split reaper"] --> C8["C8 coordinator, worker_lost"]
    C8 --> C9["C9 S3"]
    C8 --> R4["R4 rollout"]
  end
  subgraph I["Infrastructure"]
    I1["I1 Linux Android host"] --> I3["I3 Mesh, Gateway, tunnels"] --> I4["I4 cut over"]
    I2["I2 witness"] --> I4
    I5["I5 S3 bucket"] --> C9
  end
  R3 --> R4
  L2 --> I1
  C3 --> I4
  C8 --> I4
```

## Decisions taken for the plan

Until you choose otherwise, the plan uses these defaults. Each can change without redoing a
step.

| Decision | Default | Changes when |
|---|---|---|
| Update mode | `approve`: a person starts each rollout | the first releases went through without trouble; then `auto` |
| Canary | the node with the fewest users | the cluster grows |
| Isolation on Linux | `shared` first | a second team uses Android |
| Witness | none until I2; the cluster runs one voter, as a single host does today | I2 is done |
| Builds and evidence | on the node's disk until C9 | the bucket exists (I5) |

## Cluster

### C1. Async `Store`

Behaviour does not change. `Store` turns async (the SQLite file is driven on a blocking thread),
and its ~70 callers await it. This removes the blocking that a network store would add on a
Tokio thread.

- Needs: nothing.
- Done: the whole suite passes unchanged; `cargo clippy` and `cargo fmt --check` are clean.

### C2. One logical change, one request

Every multi-step write becomes a single batch of statements with conditions in SQL: admission
(user, budget, `maxConcurrent`, capacity, insert), `end_lease` (conditional update with
`RETURNING`, so only one caller destroys the device), `remove_user`, migrations. The admission
lock stays for now; the batch is what makes it safe without the lock later.

- Needs: C1.
- Done: a new test races two admissions for the last slot through the store alone and gets one
  lease; the suite passes.

### C3. rqlite backend

`Store` gains an rqlite transport (HTTP, mutual TLS) next to the SQLite file. Same SQL. A config
key picks it. CI runs the suite twice: on SQLite, and on a local `rqlited` (rqlite tests skip when
`rqlited` is not on `PATH`, as the Tern tests do for `tern`). `seiji cluster import` loads an
existing `seiji.db` into rqlite.

- Needs: C2.
- Done: both CI jobs pass; a three-node `rqlited` on one machine survives killing one voter in a
  test.

### C4. Nodes and heartbeat

The `cluster` config section, the `nodes` table, the heartbeat with the node's capabilities,
`leases.node_id`, and `seiji cluster nodes`, `status`, `drain`, `undrain`. Without `cluster`, the
node id is `local` and nothing else changes.

- Needs: C2.
- Done: an in-process test runs two Seiji nodes on one shared database (a SQLite file is enough
  for cluster logic) and each lists the other with its models and capacity.

### C5. Node API with mutual TLS

`/node/v1/…` on its own listener, mutual TLS only, versioned. `seiji cluster ca init` and
`seiji cluster cert issue <node>` make the CA and the node certificates.

- Needs: C4.
- Done: a node refuses a client without a certificate from the CA, one from another CA, and a
  node API version it does not know.

### C6. Placement and routing

Admission picks a node by model, labels and free slots, and boots on it through the node API.
Lease tools, `release_device`, `share_screen`, screenshots, viewer links and the forward
WebSocket go to the lease's home node. `list_device_models` and `budget_status` read the
cluster. `acquire_device` gains `labels` and its result `node`.

- Needs: C5.
- Done: with two in-process nodes on `FakeDevices`, an agent on node A acquires a model that only
  node B has, drives it, opens a viewer through B's URL, and releases it; the ledger shows one
  lease on B.

### C7. Activity on the home node, split reaper

The home node keeps activity in memory, writes `last_activity_at` at most every 30 s and at the
end, and reaps its own leases. Billing stays the same.

- Needs: C6.
- Done: the existing reaper tests pass per node; a test shows at most one activity write per
  30 s during a burst of operations.

### C8. Coordinator and lost nodes

The `coordinator` row with terms and fencing, takeover, `worker_lost` (new end reason in
[concepts.md](../concepts.md) and [glossary.md](../glossary.md)), self-fencing of a node cut off
from the store, retention moved to the coordinator.

- Needs: C7.
- Done: in-process tests: stopping node B's heartbeat ends only B's leases as `worker_lost`;
  stopping the coordinator hands over within 20 s and ends no lease; a coordinator with an old
  term writes nothing.

### C9. Builds and evidence in S3

Uploads, run files and retention in S3; downloads from any node; Roles Anywhere for nodes outside
AWS.

- Needs: C8 and the bucket (I5).
- Done: a run's files download from a node that did not run it; retention deletes the objects.

## Linux

### L1. Linux build of the Android path

iOS code behind `cfg(target_os = "macos")`; screenshots encoded inside Seiji instead of `sips`;
a CI job builds and tests on Linux (Android and core tests).

- Needs: nothing. Runs beside C1.
- Done: `cargo test` passes on Linux and macOS in CI; `seiji doctor --platform android` passes on
  a Linux machine with KVM and the Android SDK, in `shared` mode.

### L2. Linux root helpers and services

`exec-as`, `exec-drop`, `kill-as` on Linux (no launchd step, same order of privilege drop), the
`nftables` IMDS rule, systemd units, and the [security.md](../security.md) review those need.

- Needs: L1.
- Done: `seiji doctor` passes for a tenant account on Linux; the security review is in the PR.

## Releases and updates

### R1. Release artifacts

On a published release: `seiji` for macOS arm64 and Linux x86_64 and arm64, `seiji-sim`, with
SHA-256 files, next to the Tern plugin. The build records the commit (`seiji --version`).

- Needs: L1 for the Linux artifacts (macOS can ship first).
- Done: a test release has every artifact, and each binary reports the tag's commit.

### R2. Signed manifest

`release-manifest.json` with versions, schema range, host requirements and checksums, signed with
ed25519 in a GitHub Environment with required reviewers.

- Needs: R1, the Environment and the signing key.
- Done: a release without the reviewer's approval has no signature; `seiji release verify`
  checks a manifest against the pinned key.

### R3. Root updater

`seiji updater` (root, launchd and systemd), its root-owned config, download, verify, atomic
install, version check, rollback; a single host updates when it has no lease and the hour is in
the window. Needs the [security.md](../security.md) review for a new root subcommand.

- Needs: R2.
- Done: on a test host, an approved release installs with no lease ended; a release whose daemon
  fails its health check goes back to the previous version by itself; an older or unsigned
  manifest is refused.

### R4. Cluster rollout

The coordinator's rollout: policy, drain, one node at a time, health gate, pause and resume.

- Needs: R3 and C8.
- Done: on a three-node test cluster, a release reaches every node in turn with no lease ended,
  and a broken release stops after the canary.

## Infrastructure

These steps change hosts and Cloudflare, so each gets its own approval before it runs.

| Step | What | Needs |
|---|---|---|
| I1 | The Linux Android host: an instance with KVM, the SDK and AVDs, Seiji in `shared` mode | L1 (L2 for tenant accounts) |
| I2 | The witness voter | your choice of where it runs |
| I3 | Cloudflare: Mesh enrollment with one service token per node, the node device profile (Include mode, Mesh range only), Gateway network policies, the shared tunnel with a connector on every node, one tunnel and hostname per node, Access hostnames | C5 |
| I4 | Cut over: load today's `seiji.db` into rqlite (`seiji cluster import`), start the Mac and the Linux host as nodes, move the public hostname to the shared tunnel | C3, C8, I1, I3; I2 for failover |
| I5 | The S3 bucket and its policies | your bucket and account |

## Order of the first weeks

1. C1, L1 and R1 (macOS) start together: they touch different code.
2. C2, then C3 and C4 side by side.
3. C5, C6: the first time two nodes serve one agent.
4. I1 and I3 as soon as L1 and C5 are in.
5. C7, C8, then I4 with or without the witness.
6. R2 to R4 and C9 as their keys, bucket and witness arrive.
