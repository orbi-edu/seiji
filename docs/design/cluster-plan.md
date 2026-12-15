# Plan: building the cluster

> **Status:** plan for [cluster.md](cluster.md), not started. Each step is one pull request. A
> step lists what it needs first and what proves it done.

## Milestones

| Milestone | Steps | What works at the end |
|---|---|---|
| M1. Foundation | C1, C2, L1, R1 | One host as today, on async and single-request writes; Seiji builds on Linux; releases carry binaries |
| M2. Replicated store | C3, C4, K1 | The state lives in rqlite; nodes publish what they run against a model catalog; a control node image exists |
| M3. Join | C5, C6, K2, I2 | A cluster starts with `seiji cluster init`; the control node runs on a plain host, in a container or in Kubernetes (yours: Kubernetes); a host joins with `seiji node join` over Mesh, a tailnet or a LAN |
| M4. Two device nodes | C7, I1, I3 | The Mac and the Linux Android host serve one URL; leases land on the node that can run them |
| M5. Failover and cut over | C8, C9, I4 | A lost node costs only its leases, and no node is a leader to lose; production runs as a cluster |
| M6. Operations | C10, C11, R2, R3, R4, K3, I5 | S3, remote admin, signed updates rolled out node by node, backups |

```mermaid
flowchart LR
  subgraph M1
    C1 --> C2
    L1
    R1
  end
  subgraph M2
    C3
    C4
    K1
  end
  subgraph M3
    C5 --> C6
    K2 --> I2
  end
  subgraph M4
    C7
    I1
    I3
  end
  subgraph M5
    C8 --> C9 --> I4
  end
  C2 --> C3 & C4
  L1 --> K1 & I1
  C4 --> C5
  C3 & K1 & C6 --> K2
  C6 --> I2 & C7
  C7 --> C8
  I2 & I3 --> I4
  C6 --> I3
```

## Decisions taken for the plan

Until you choose otherwise, the plan uses these defaults. Each can change without redoing a step.

| Decision | Default | Changes when |
|---|---|---|
| Third vote | a control node; it runs anywhere, and yours runs in your Kubernetes cluster (decided) | a second control node in another failure domain |
| Node network | Cloudflare Mesh, since people are already on WARP; Tailscale and LAN are built and tested too | you pick Tailscale for the first cluster |
| Update mode | `approve`: a person starts each rollout | the first releases went through without trouble; then `auto` |
| Canary | the node with the fewest users | the cluster grows |
| Isolation on Linux | `shared` first | a second team uses Android |
| Builds and evidence | on the node's disk until C10 | the bucket exists (I5) |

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

### C4. Nodes, heartbeat and the model catalog

The `cluster` config section with `role` (`device` or `control`), the `nodes` and `models` tables,
the heartbeat with capabilities and host facts, `leases.node_id`, and `seiji cluster nodes`,
`status`, `drain`, `undrain`, `models`. A node runs the catalog models its host has; a single host
fills the catalog from its `ios.models` and `android.models` at start, so today's config keeps
working.

- Needs: C2.
- Done: an in-process test runs two Seiji nodes on one shared database (a SQLite file is enough
  for cluster logic); each lists the other; a node without a model's runtime does not offer it.

### C5. Cluster CA and the node API

`seiji cluster ca init` makes the offline root and the enrollment intermediate. The node API
(`/node/v1/…`) on its own listener: mutual TLS only, versioned, with the deny list checked on every
handshake.

- Needs: C4.
- Done: a node refuses a client without a certificate, one from another CA, one on the deny list,
  and a node API version it does not know.

### C6. Starting and joining: `cluster init`, tokens, `node join`, renewal

`sudo seiji cluster init --role control|device` starts a cluster on its first node (root and
enrollment CA, `rqlited` as the only voter, config, services, the first admin token). On the
control node: `seiji cluster token create` (role, voter or replica, labels, lifetime, uses,
approval), the enrollment endpoint, certificate signing and renewal, `approve`, `remove`. On the
host: `sudo seiji node join` (key pair, host facts, address discovery for Tailscale, Mesh and LAN,
reachability check of the control node and every peer, files and config, launchd or systemd
services, tenant accounts, `rqlited -join`, first heartbeat, `seiji doctor --cluster`) and
`sudo seiji node leave`. The [security.md](../security.md) review for the new root commands.

- Needs: C5.
- Done: in a test, a cluster starts with `init` and a second node joins it with a token and the
  CA hash; a wrong hash, an expired token and a used token are refused; `remove` cuts the node
  off at its next handshake; a certificate renews before it expires. On a real host, starting and
  joining take one command each.

### C7. Placement and routing

Admission picks a node by model, labels and free slots, and boots on it through the node API.
Lease tools, `release_device`, `share_screen`, screenshots, viewer links and the forward
WebSocket go to the lease's home node. Peers pick a node address by order and `site` label.
`list_device_models` and `budget_status` read the cluster. `acquire_device` gains `labels` and its
result `node`.

- Needs: C6.
- Done: with two in-process nodes on `FakeDevices`, an agent on node A acquires a model that only
  node B has, drives it, opens a viewer through B's URL, and releases it; the ledger shows one
  lease on B.

### C8. Activity on the home node, split reaper

The home node keeps activity in memory, writes `last_activity_at` at most every 30 s and at the
end, and reaps its own leases. Billing stays the same.

- Needs: C7.
- Done: the existing reaper tests pass per node; a test shows at most one activity write per
  30 s during a burst of operations.

### C9. Lost nodes and cluster jobs, with no leader

Every node runs the cluster jobs as conditional writes ([cluster.md](cluster.md#cluster-jobs-without-a-leader)):
marking lost nodes and ending their leases `worker_lost` (new end reason in
[concepts.md](../concepts.md) and [glossary.md](../glossary.md)), retention with per-item claims,
schema migrations guarded by `meta.schema_version`. A node cut off from the store stops its own
leases after `workerLostSeconds`.

- Needs: C8.
- Done: in-process tests with three nodes on one database: stopping node B's heartbeat ends only
  B's leases as `worker_lost`, once, while A and C both run the job; two nodes running retention
  at once delete each item once; two nodes starting with a new schema migrate once; a node that
  cannot write ends its own leases and nobody else's.

### C10. Builds and evidence in S3

Uploads, run files and retention in S3; downloads from any node; Roles Anywhere for nodes outside
AWS.

- Needs: C9 and the bucket (I5).
- Done: a run's files download from a node that did not run it; retention deletes the objects.

### C11. Admin API and a remote CLI

`seiji cluster …` and `seiji user …` work from an admin's machine against the control node's admin
API with an admin token, so no one needs SSH to a host for day-to-day work.

- Needs: C6.
- Done: adding a user, making a join token and draining a node work from a laptop; a non-admin
  token gets `403`.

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

## Control node

### K1. Container image

A multi-arch Linux image with `seiji` and a pinned `rqlited`, built by the release workflow and
signed. Runs as a non-root user with a read-only root filesystem. Its first start on an empty
volume runs `seiji cluster init`, with the CAs given as secrets.

- Needs: L1.
- Done: the image starts, answers `/healthz`, and joins a test rqlite cluster as a voter.

### K2. Control node packaging

Three ways to run the control node, all tested:

- **Plain host:** `seiji cluster init --role control` installs the systemd unit (Linux) or the
  launchd job (macOS) and `rqlited`.
- **Container:** a `compose.yaml` example with one volume.
- **Kubernetes:** `deploy/k8s/`: the StatefulSet (one replica), the PersistentVolumeClaim, the
  Service, the PodDisruptionBudget, a NetworkPolicy that admits only the node network and the
  connector, and the Secret references. Overlays for the three node networks: the Tailscale
  operator annotation, a cloudflared route for Mesh, an internal load balancer for a LAN or a
  peered VPC.

- Needs: K1, C3, C6.
- Done: in CI, a control node starts each way (a Linux runner, Docker, kind); in kind, a
  rescheduled pod keeps its Raft identity; a node outside joins it.

### K3. Backups

An hourly rqlite backup to S3 and a restore runbook.

- Needs: K2, I5.
- Done: a restore into an empty cluster brings back users, leases and runs.

## Releases and updates

### R1. Release artifacts

On a published release: `seiji` for macOS arm64 and Linux x86_64 and arm64, `seiji-sim`, the
control node image, with SHA-256 files, next to the Tern plugin. The build records the commit
(`seiji --version`).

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

The `rollout` row: policy, insert by the first node that finds a release, turns taken with one
conditional write, drain, health gate, pause and resume, and the pause of a turn held too long.
A control node on a plain host takes the same path; one in a container or in Kubernetes
follows its image through that deployment tooling.

- Needs: R3 and C9.
- Done: on a three-node test cluster, a release reaches every node in turn with no lease ended and
  never two nodes at once; a broken release stops after the canary; a node that dies during its
  turn pauses the rollout instead of blocking it.

## Infrastructure

These steps change hosts, Kubernetes or Cloudflare, so each gets its own approval before it runs.

| Step | What | Needs |
|---|---|---|
| I1 | The Linux Android host: an instance with KVM, the SDK and AVDs, Seiji in `shared` mode | L1 (L2 for tenant accounts) |
| I2 | The control node in your Kubernetes cluster, on the chosen node network, with its Secret from the secrets manager | K2, C6 |
| I3 | The node network for the Mac and the Linux host (Mesh profile and Gateway policies, or tailnet tags and ACLs), and the public entry: the shared tunnel with a connector on every node, one tunnel and hostname per device node, Access hostnames | C6 |
| I4 | Cut over: load today's `seiji.db` into rqlite (`seiji cluster import`), join the Mac and the Linux host, move the public hostname to the shared tunnel, `seiji doctor --cluster` on every node | C9, I1, I2, I3 |
| I5 | The S3 bucket and its policies | your bucket and account |

## First steps

1. C1, L1 and R1 (macOS) start together: they touch different code.
2. C2, then C3, C4 and K1 side by side.
3. C5, C6 and K2: the first `seiji node join`, against a control node on kind.
4. I1, I2 and I3 once their steps are in and approved; then C7 to C9 and I4.
5. C10, C11, R2 to R4 and K3 as the bucket and the signing key arrive.
