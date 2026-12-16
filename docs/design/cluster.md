# Design: a cluster of Seiji nodes

> **Status:** proposal, not built. Nothing here describes how Seiji works today. Read
> [architecture.md](../architecture.md) and [concepts.md](../concepts.md) for that. The steps to
> build it are in [cluster-plan.md](cluster-plan.md).

Seiji runs on one host today. This proposal runs it on many hosts: Macs for iOS (EC2 Macs and a
cluster of Mac minis), and machines for Android. Every node holds a full copy of the state, any
node can answer any request, and the cluster keeps working when a node goes down. A **control
node**, with no devices, holds a vote and lets new nodes join with one command. No node is a
leader: every cluster job is a conditional write that any node can make. The
nodes talk over any private network that reaches them all: Cloudflare Mesh, a Tailscale tailnet,
or a local LAN.

## Contents

- [Goals and non-goals](#goals-and-non-goals)
- [Terms](#terms)
- [Overview](#overview)
- [Replicated state](#replicated-state)
- [Nodes and capabilities](#nodes-and-capabilities)
- [Joining a node](#joining-a-node)
- [Admission and placement](#admission-and-placement)
- [Routing a request to its lease](#routing-a-request-to-its-lease)
- [Cluster jobs, without a leader](#cluster-jobs-without-a-leader)
- [The control node](#the-control-node)
- [Failures](#failures)
- [Builds and evidence in S3](#builds-and-evidence-in-s3)
- [Networks](#networks)
- [Security](#security)
- [Configuration](#configuration)
- [Operations](#operations)
- [Updates](#updates)
- [Linux nodes](#linux-nodes)
- [Implementation](#implementation)
- [Alternatives considered](#alternatives-considered)
- [Open questions](#open-questions)

## Goals and non-goals

Goals:

- **Many hosts, one service.** Agents, people, the CLI and the Tern plugin keep one URL and one
  token. They do not know which host runs their device.
- **Each node declares what it runs.** A node publishes its platforms, models, capacity and
  labels from its own config. Admission places a lease only on a node that can run it.
- **No single point of failure in the state.** Every node keeps a replica of the database. A node
  that goes down catches up when it comes back.
- **A failed node costs only its own devices.** A node that dies ends its leases with
  `worker_lost`. The other nodes and their leases keep running. There is no leader to lose: any
  node runs the cluster jobs.
- **Deploys without killing devices.** A node is drained, upgraded and restarted while the
  others serve.
- **Any private network.** Nodes reach each other on addresses they advertise, over Cloudflare
  Mesh, Tailscale or a LAN. Mutual TLS, not the network, decides who may talk to a node. No
  inbound port opens to the internet.
- **Joining is one command.** An operator makes a join token on the control node and runs
  `seiji node join` on the new host.

Non-goals:

- Moving a running device to another node. A simulator cannot migrate. A lost node loses its
  devices.
- Queues. Admission still fails at once when no node has room ([No queue](../architecture.md#no-queue)).
- Writing a consensus algorithm. Seiji uses a proven one ([Replicated state](#replicated-state)).

## Terms

| Term | Meaning |
|---|---|
| **Node** | One host that runs `seiji serve` in a cluster: a device node or a control node. |
| **Worker** | The role of a node toward its own devices: it creates, drives and deletes them, and holds their op locks, viewer sessions and tunnels. |
| **Cluster job** | Work that concerns the whole cluster: marking lost nodes, retention, migrations, the update rollout. Every node runs it; Raft and conditional writes make it happen once. See [Cluster jobs, without a leader](#cluster-jobs-without-a-leader). |
| **Voter** | A node whose replica votes in the consensus. The cluster can write while more than half of its voters are up. |
| **Control node** | A node with no devices: a voter, the enrollment service and a public entry. It runs on any small Linux or macOS host, in a container, or in Kubernetes; see [The control node](#the-control-node). |
| **Device node** | A node that runs devices (iOS on a Mac, Android on Linux). |
| **Home node** | The node that runs a lease's device. It is recorded in the lease. |
| **Node network** | The private network the nodes talk on: Cloudflare Mesh, a Tailscale tailnet or a LAN. |
| **Node address** | An address a node advertises on the node network for Raft, rqlite and the node API. A node may advertise several, for example its LAN and its tailnet. |
| **Cluster CA** | Seiji's certificate authority for the cluster. Every node has a certificate from it; every node-to-node connection checks it. |
| **Join token** | A short-lived secret that lets one host join the cluster once, with a role and labels chosen when it was made. |
| **Model catalog** | The cluster-wide list of model names and what each means (device type and runtime, or AVD). A node runs the catalog models its host can run. |

## Overview

```mermaid
flowchart TB
  agents["AI agents, CLI, Tern"]
  people["People (viewer)"]
  subgraph edge["Public entry (Cloudflare Tunnel and Access today)"]
    shared["shared hostname:<br/>a connector on every node"]
    nodehost["one hostname per device node<br/>(viewer, forward)"]
  end
  subgraph k8s["Anywhere: a VM, a container, Kubernetes"]
    ctl["control node:<br/>seiji (no devices), rqlite voter,<br/>enrollment, connector"]
  end
  subgraph net["Node network: Cloudflare Mesh, tailnet or LAN (mutual TLS on top)"]
    a["Mac (iOS):<br/>seiji, replica"]
    b["Mac minis (iOS):<br/>seiji, replica"]
    c["Linux (Android):<br/>seiji, replica"]
  end
  s3[("S3: builds, evidence")]

  agents --> shared
  people --> nodehost
  shared --> ctl & a & b & c
  nodehost --> a & b & c
  ctl <--> a & b & c
  a <--> b <--> c
  a & b & c --> s3
```

Every node:

1. runs a replica of the database, a voter or a read-only replica;
2. runs `seiji serve`, which answers the MCP, the HTTP API and the viewer for any user;
3. runs a connector of the shared public entry, so a request reaches any healthy node, and, if it
   runs devices, a connector of its own hostname;
4. reaches the other nodes on their node addresses, over the node network, with mutual TLS.

A request that needs a lease's device goes to that lease's home node. The node that received it
forwards it over the node network ([Routing a request to its lease](#routing-a-request-to-its-lease)).

## Replicated state

### Choice: rqlite

The state is the same SQLite schema as today (`users`, `leases`, `apps`, `runs`) plus the tables
below. It is replicated with [rqlite](https://rqlite.io): a Raft cluster of SQLite databases, one
process (`rqlited`) next to `seiji serve` on each node.

- **Same SQL.** Seiji keeps its schema and queries. A cluster node talks to its local `rqlited`
  over HTTP; a single host and the tests keep talking to a local SQLite file. Both run the same
  statements.
- **Consensus that others maintain.** Leader election, log replication, snapshots and node
  join are rqlite's. A third-party Jepsen test found no violation with strong reads.
- **Atomic multi-statement writes.** A request with `?transaction` is one Raft log entry: all its
  statements apply or none, and no other write runs between them. Admission fits in one such
  request ([Admission and placement](#admission-and-placement)).
- **Read-only replicas.** Nodes past the first few voters join as non-voters: they keep a full
  copy and serve reads without slowing down writes.
- **Mutual TLS between nodes** and on the HTTP API, with Seiji's own CA.

rqlite has no interactive transactions: a request cannot read a value and then decide what to
write. So every write that Seiji makes in several steps today becomes one request of statements
with conditions in SQL (`INSERT … SELECT … WHERE`, a `CHECK` assertion in a temporary table,
`RETURNING`). The SQLite backend runs the same request in one SQLite transaction. This is the one
rule for the store: **one logical change, one request.**

### Quorum and size

A write needs more than half of the voters. Reads with the `none` level work on any replica, even
cut off from the rest.

| Voters | Survives | Example |
|---|---|---|
| 1 | nothing: one host, as today | a developer's Mac |
| 2 | nothing: one down stops all writes | do not run this |
| 3 | 1 voter down | the control node, one Mac, one Android host |
| 5 | 2 voters down | five Mac minis; more nodes join as read-only replicas |

So the first cluster (one Mac and one Android host) needs a third vote: the **control node**, in
another failure domain ([The control node](#the-control-node)). Without it, two voters are worse
than one: either node going down stops admission everywhere. The control node holds one vote,
never more: one place that held the majority would decide alone for every host.

Raft commits a write after a round trip to a majority. With voters on different continents, each
write costs about one inter-site round trip (100–150 ms). Seiji writes on admission, on boot, at
the end of a lease, on runs and on uploads: a few writes per lease, not per tap. Two writes per
lease operation today (`last_activity_at`) would cost too much; see
[Activity stays on the home node](#activity-stays-on-the-home-node).

### New tables

```sql
-- One row per node, written by the node itself at every heartbeat.
CREATE TABLE nodes (
  id TEXT PRIMARY KEY,                  -- cluster.nodeId
  advertise TEXT NOT NULL,              -- JSON list of node addresses, in order of preference
  public_url TEXT NOT NULL,             -- https://<node hostname>, for viewer and forward links
  capabilities TEXT NOT NULL,           -- JSON, see "Nodes and capabilities"
  commit_sha TEXT NOT NULL,             -- the binary's commit
  state TEXT NOT NULL,                  -- active | draining | lost
  heartbeat_at INTEGER NOT NULL,        -- unixepoch(), pinned by rqlite to the writer's clock
  started_at INTEGER NOT NULL
);

-- One row per release being rolled out: whose turn it is.
CREATE TABLE rollout (
  version TEXT PRIMARY KEY,
  commit_sha TEXT NOT NULL,             -- the release's commit: a node runs it when its heartbeat says so
  state TEXT NOT NULL,                  -- waiting_approval | running | paused | done | aborted
  node_order TEXT NOT NULL,             -- JSON list of node ids, canaries first
  canaries INTEGER NOT NULL,            -- how many of node_order are canaries
  soak_seconds INTEGER NOT NULL,        -- the policy of the node that inserted the row
  drain_seconds INTEGER NOT NULL,
  health_seconds INTEGER NOT NULL,
  position INTEGER NOT NULL DEFAULT 0,  -- index in node_order of the next node
  current TEXT,                         -- the node updating now, or NULL
  drained INTEGER NOT NULL DEFAULT 0,   -- the turn drained an active node, so the turn undrains it
  asked_at INTEGER,                     -- the updater of the node in turn asked last
  restart_at INTEGER,                   -- the node in turn was told it may restart
  healthy_at INTEGER,                   -- the node in turn heartbeat with commit_sha
  created_at INTEGER NOT NULL,
  since INTEGER NOT NULL,               -- when current or state last changed
  reason TEXT
);

-- The schema version, so a migration runs once whichever node runs it.
CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);

-- leases gains its home node, and the activity the home node flushes.
ALTER TABLE leases ADD COLUMN node_id TEXT NOT NULL DEFAULT 'local';
CREATE INDEX leases_active_node ON leases(node_id) WHERE status != 'ended';
```

`runs` and `apps` gain an `object_key` (their place in S3) and `deleting_by`, `deleting_at` (the
retention claim). Driver and console ports stay
per node: `UNIQUE (node_id, driver_port)` among active leases.

## Nodes and capabilities

### The model catalog

A model name must mean the same device on every node. So model names live in one cluster-wide
**model catalog** (a `models` table), not in each node's config:

```json
{
  "iphone-17-pro": { "platform": "ios", "deviceType": "…iPhone-17-Pro", "runtime": "…iOS-27-2" },
  "ipad-pro-13": { "platform": "ios", "deviceType": "…iPad-Pro-13-inch-M5", "runtime": "…iOS-27-2" },
  "pixel-9": { "platform": "android", "avd": "seiji-pixel-9-api-36", "systemImage": "system-images;android-36;google_apis;x86_64" }
}
```

`seiji cluster models` edits it. Each platform has a default model in the catalog.

### What a node runs

A node publishes its capabilities in its `nodes` row at every heartbeat:

```json
{
  "platforms": {
    "ios": { "capacity": 8, "models": ["iphone-17-pro", "ipad-pro-13"] }
  },
  "host": { "os": "macos 26.7.2", "xcode": "27.2", "axe": "2.0.4", "arch": "arm64" },
  "labels": { "site": "aws" },
  "isolation": "os_user",
  "viewer": { "webrtc": true }
}
```

- **Models** are the catalog models that this host can run: for iOS, the device type and runtime
  that `simctl` lists; for Android, the AVD under `android.avdHome` and `/dev/kvm`. The node checks
  at start and at each catalog change, so a model whose runtime is missing never gets a lease
  there.
- **Capacity** comes from the node's own config, as `capacity` does today: it depends on the
  host's size.
- **Host facts** are read from the host (macOS, Xcode, AXe, Android SDK, architecture). The update
  rollout checks them against a release's requirements ([Updates](#updates)).
- **Labels** are free key-value pairs, set at join or in `cluster.labels`: where the node is, a
  hardware trait. An agent may ask for labels ([Admission and placement](#admission-and-placement)).

`list_device_models` becomes the catalog models that at least one active node runs, with the free
slots of each across the cluster.

## Joining a node

Adding a host takes two commands: one on any admin machine, one on the new host.

```sh
# admin, against the control node:
seiji cluster token create --role device --labels site=office --ttl 1h
# prints the join command and, once, the token:
#   sudo seiji node join https://seiji-control.example.com --control control-1 --ca sha256:… --token -
#   token (shown once): sjn_…

# on the new host, as root (the token is pasted at the prompt, never on the command line):
sudo seiji node join https://seiji-control.example.com --control control-1 --ca sha256:… --token - --network auto
```

```mermaid
sequenceDiagram
  participant A as Admin
  participant C as Control node
  participant N as New host (root)
  A->>C: token create (role, labels, voter?, approval?, ttl, uses)
  C-->>A: join command (token shown once, stored hashed)
  A->>N: run the join command
  N->>N: make a key pair (the key never leaves the host)
  N->>N: read host facts; find node addresses (--network)
  N->>C: enrollment over TLS, server checked against the pinned CA hash:<br/>token, certificate request, facts, addresses
  C->>C: check the token; pick or check the node id; sign the certificate
  C-->>N: certificate, CA bundle, node id, peers, rqlite join list, catalog
  N->>N: write cluster files and config; install services;<br/>provision tenant accounts; start rqlited (join) and seiji serve
  N->>C: first heartbeat; seiji doctor --cluster
  C-->>A: seiji cluster nodes: the node is active (or pending approval)
```

- **The token** carries the role (`device` or `control`), whether the node joins as a voter or a
  read-only replica, labels, a lifetime, a use count (one by default) and whether an admin must
  approve the node. It is stored hashed, like user tokens, and shown once.
- **The CA hash** in the command pins the control node's CA, so the first connection cannot be
  intercepted, even on an untrusted network. This is the `kubeadm join` model.
- **The host's private key never leaves it.** The control node signs a certificate request. The
  certificate is short-lived (30 days) and renewed by the node over the node API before it
  expires.
- **Addresses.** `--network auto` looks for a Tailscale address (`tailscale ip`), then a Cloudflare
  Mesh address (the One Client's device IP), then the LAN address of the default route.
  `--network tailscale|mesh|lan` or `--advertise <host:port>` (repeatable) pick them by hand. The
  join checks that the control node and every peer answer on the chosen network before it writes
  anything.
- **Tenant accounts.** Under `os_user`, the join provisions the tenant account of every current
  user for the node's platforms, as `seiji tenant provision` does. A user added later needs
  `seiji tenant provision` on each node, until a root reconciler does it (a later step, with its
  own security review).
- **Approval.** With `--approve`, the node shows as `pending` in `seiji cluster nodes` and takes no
  lease until `seiji cluster approve <node>`.
- **Leaving.** `seiji cluster remove <node>` drains it, revokes its certificate (a deny list that
  every node checks on each handshake) and removes it from Raft. `sudo seiji node leave` on the
  host undoes the join.
- `seiji node join` runs as root, like `seiji tenant provision`: an admin runs it with sudo, and
  sudoers never lets the daemon run it.

## Admission and placement

`acquire_device` keeps its checks and its order ([Capacity and admission](../concepts.md#capacity-and-admission)),
with two changes: capacity is per node, and the admission lock becomes one replicated request.

```mermaid
sequenceDiagram
  participant Ag as Agent
  participant R as Receiving node
  participant DB as rqlite (Raft)
  participant H as Home node
  Ag->>R: acquire_device {platform, model, labels?}
  R->>DB: read candidates (active nodes, model, labels, fresh heartbeat, load)
  R->>H: POST /node/v1/leases/{id}/boot {user, platform, model} (node network, mTLS)
  H->>H: pick its ports, register the lease runtime (op lock held)
  H->>DB: one transaction: assert user enabled, budget, maxConcurrent,<br/>node active and below capacity; INSERT lease (booting, node_id)
  alt assertion fails
    DB-->>H: error (which check)
    H-->>R: refused (by the node or by the user)
    R->>R: a node refusal: next candidate; a user refusal: the error
    R-->>Ag: the same errors as today (or "no node has room")
  else inserted
    H->>H: create, boot (op lock)
    H->>DB: UPDATE lease SET status='ready', device_id
    H-->>R: lease
    R-->>Ag: lease (same fields, plus node)
  end
```

1. **Candidates.** The receiving node reads the active nodes whose heartbeat is fresh, that run
   the model and carry the asked labels, ordered by free slots (most first), then by id.
2. **Admission on the home node.** The receiving node asks the first candidate to admit and boot
   the lease over the node API (or does it itself when it is the candidate). The home node picks
   its local ports and registers the lease's runtime with the op lock held, then sends one
   `?transaction` request: temporary-table assertions for the user (exists, enabled, budget,
   `maxConcurrent`) and for the node (`state = 'active'`, active leases below its capacity), then
   the `INSERT` of the `booting` lease with `node_id`. Raft orders it against every other write,
   so two calls cannot both take the last slot of a node, on any node. The home node runs the
   admission, not the receiving node, so the ports, the tenant account and the runtime are the
   home node's from the start: no other node can see the lease before its runtime exists, and a
   release during the boot always finds it.
3. **Next candidate.** If the node refuses (its assertion fails because another admission took
   the slot, or it lacks the model, the tenant account or a console port, or it takes no
   connection), try the next candidate. A user assertion ends the call with today's error.
4. **Boot.** The home node creates and boots the device and writes `ready`. A failed boot ends the
   lease `boot_failed`, unbilled, as today. When the receiving node sent the boot but got no
   answer, it ends the lease `boot_failed`; the home node's boot finds the lease ended after
   `ready` and deletes the device.

`acquire_device` gains an optional `labels` argument, and its result a `node` field. Both are
additions; no field changes.

## Routing a request to its lease

The state of a running lease lives only on its home node: the op lock, the cancellation token,
the installed app, capture processes, viewer sessions, screen helpers, tunnels. So any request
that touches a lease runs there.

| Request | Where it runs |
|---|---|
| Lease tools (`install_app`, device tools, `inspect_screen`, `take_screenshot`, `run_*`, `release_device`) | The receiving node resolves the lease with the owner check (`Pool::resolve`), then calls the home node's API with the lease id and the user id. The home node runs today's code and returns the tool result. |
| `budget_status`, `list_device_models`, `list_runs`, `get_run`, `cheat_sheet`, admin endpoints | Any node, from its replica. |
| Run files, `evidence.zip`, `report.md` | Any node: the files are in S3 once the run ends. A run in progress is on its home node. |
| `POST /v1/leases/{id}/viewer`, `share_screen` | The home node mints the ticket. The link points to the home node's own hostname (`public_url`), so the video does not cross another node. |
| `GET /v1/leases/{id}/forward` (WebSocket) | The shared hostname answers with a redirect to the home node's hostname. `seiji forward` follows it. |
| Viewer WebRTC (UDP) | Straight to the home node's address, when the person's machine is on the node network (WARP, the tailnet, the LAN); otherwise the WebSocket, as today. |

The node API (`/node/v1/…`) listens only on the node addresses, takes only mutual-TLS connections from
nodes, and is versioned: a node refuses a version it does not know, which matters during a rolling
upgrade.

A forwarded tool call holds the HTTP request open on both nodes. The receiving node keeps the SSE
keepalives going to the agent while it waits, as it does for a local tool today.

### Activity stays on the home node

Today every lease operation writes `last_activity_at` before and after. On Raft that is two
replicated writes per tap. Instead, the home node keeps activity in memory, runs the idle check
itself (it knows whether the op lock is held), and writes `last_activity_at` at most every 30 s
and when the lease ends. The billing rule does not change: a lease ends at a known time, and a
`server_restart` or `worker_lost` lease ends at the last activity written.

### The reaper splits

| Job | Runs on |
|---|---|
| `idle`, `max_lease_duration`, `budget_exhausted`, `user_disabled` for a lease | its home node, every 15 s, as today |
| `worker_lost`: end the leases of a node whose heartbeat is too old | every node ([Cluster jobs](#cluster-jobs-without-a-leader)) |
| Retention of builds and runs: rows and S3 objects | every node, each item claimed by one |
| Schema migrations | the first node that starts with a newer schema |

A lease still ends exactly once, through `Store::end_lease`, now a conditional update
(`WHERE status != 'ended'`, `RETURNING`): only the caller that changes the row destroys the device
([billing rule](../../AGENTS.md)).

## Cluster jobs, without a leader

An earlier draft elected a coordinator to run the cluster-wide jobs. It is not needed. Everything
that touches a device runs on its home node, Raft puts every write in one order, and each cluster
job is a conditional write: when two nodes run it at once, the first write applies and the second
changes nothing. A node cut off from the majority cannot write at all, so it cannot act on stale
facts. An election would add takeover delays, a preference rule and a fencing token on every write,
and fix nothing that conditional writes do not.

| Job | How | Why it is safe from many nodes |
|---|---|---|
| Lost nodes | Every node, every 15 s: `UPDATE nodes SET state = 'lost' WHERE state IN ('active', 'draining') AND heartbeat_at < unixepoch() - :lost RETURNING id`, then `end_lease(…, 'worker_lost')` for each active lease of every `lost` node, ended at its last activity. A node with an operator's state (pending, removed) is never marked. | Only one write changes each row. `end_lease` is conditional, so a lease ends once. |
| Retention | Every node, hourly with jitter: claim due builds and runs with `UPDATE … SET deleting_by = :me, deleting_at = unixepoch() WHERE … AND (deleting_by IS NULL OR deleting_at < unixepoch() - 600) RETURNING id`, delete their S3 objects, then the rows. A node with `storage` claims any item in S3; an item not in S3 (no `storage`, or an upload that has not gone through) only the node whose disk has it (`apps.node_id`, the home node of a run's lease). | A claim gives each item to one node; an item whose node died is claimed again after 10 minutes; deleting a missing S3 object is not an error. |
| Schema migrations | The first node that starts with a newer schema runs each migration as one request that checks and raises `meta.schema_version`. | A second node finds the version already raised. |
| Model checks | Every node, for itself, at start and when the catalog changes. | Nothing shared. |
| Update rollout | The `rollout` row and the nodes themselves ([The rollout](#the-rollout)). | A node may start its update only by taking its turn in one conditional write. |

**Clocks.** rqlite pins `unixepoch()` to the clock of the node that sends the write. Nodes keep
their clocks in sync (macOS `timed`, `chrony` on Linux). A skew of a few seconds only moves the
moment a node counts as lost (`workerLostSeconds`, default 60). `seiji doctor --cluster` reports
the skew.

**What still has an election:** Raft, inside rqlite. Its leader orders the writes and moves to
another voter when it fails, within a few seconds. Seiji does not build it, configure it per node,
or depend on which voter leads.

## The control node

The control node is a node with role `control`: `seiji serve` with no platforms and no capacity,
next to an rqlite voter. It is the same binary as every other node, so it runs wherever a Linux or
macOS process runs. It is recommended, not required: a cluster of three or more device nodes in
different failure domains has its votes already, and any of its nodes can enroll.

| Job | Why there |
|---|---|
| Third vote | It is in a failure domain of its own, so one Mac and one Android host can lose either. |
| Always up | It runs the cluster jobs like every node, and it does not reboot for Xcode or macOS updates. |
| Enrollment | Join tokens, certificate signing and renewal, the deny list. |
| Public entry | A connector of the shared hostname; it answers what needs no device and forwards the rest. It carries no video: viewer and forward go to the device node's own hostname. |
| Admin API | `seiji cluster …` and `seiji user …` from an admin's machine, with an admin token, instead of SSH to a host. |
| Backups | A backup of the store to S3 every hour (any replica can serve it). Built in K3 as a job of every node with `storage`, not only the control node: one node claims each hour ([architecture.md](../architecture.md#backups-of-the-store)). |

### Starting a cluster

The first node starts the cluster; every other node joins it.

```sh
sudo seiji cluster init --role control --network auto
# makes the root CA (written once, for the operator to take offline) and the enrollment CA,
# starts rqlited as the only voter, writes the config, installs the services,
# and prints the first admin token, once.
```

An existing single host becomes a cluster the same way: `seiji cluster init --role device` on it,
then `seiji cluster import` loads its `seiji.db`. Its leases keep their place, under its node id.

In a container or in Kubernetes, the first start with an empty data volume runs the same init
(`seiji cluster run-control`), with the root CA's certificate and the enrollment CA given as
secrets instead of made on the spot. `rqlited` runs as a child of that process in the same
container, not as a sidecar: the daemon stops first and releases its leases while the store still
answers, and the init reaches its own `rqlited` before anything else runs. The first admin's token
never goes to the container's log: `seiji user rotate-token` in the container gives one.

### Where it runs

| Packaging | How | Fits |
|---|---|---|
| A plain host | `seiji cluster init --role control` installs a systemd unit on Linux or a launchd job on macOS, with `rqlited` beside it | a small VM, an always-on box in the office |
| A container | the release's image (`seiji` and a pinned `rqlited`), one volume for the rqlite data | Docker or Podman on any host |
| Kubernetes | `deploy/k8s/`: a StatefulSet of one replica, a PersistentVolumeClaim, a Service, a PodDisruptionBudget, a NetworkPolicy | a cluster you already run |

Whatever the packaging:

- **One process, one vote.** Two control nodes in the same place (two pods of one Kubernetes
  cluster, two VMs on one host) would put two votes in one failure domain. A second control node
  belongs somewhere else.
- **A stable address.** rqlite advertises a name that does not change when the process moves
  (`-raft-adv-addr`), and the data volume keeps its Raft identity: a tailnet name, an internal DNS
  name, or a fixed LAN address.
- **On the node network:** a plain host or a container joins it as any node does (Tailscale, the
  Cloudflare One Client, the LAN). In Kubernetes: the Tailscale operator puts the Service on the
  tailnet with a fixed name; or a cloudflared connector in the cluster routes the Service's
  private address for Mesh participants; or an internal load balancer serves a LAN or a peered
  VPC.
- **Updates.** A plain host uses the root updater ([Updates](#updates)). A container or Kubernetes
  takes the release's image (multi-arch, signed) through its own deployment tooling. The same
  two-version rule applies.
- **The CA.** The root CA stays offline with the operator. The control node holds the enrollment
  CA: a root-only file on a plain host, a secret in a container or in Kubernetes, ideally fed from
  a secrets manager. Nodes trust the root, so the enrollment CA can be replaced.
- **If it is down:** device nodes keep their leases, the cluster keeps writing while the other
  voters are a majority (three voters: both device nodes up), the other nodes run the cluster
  jobs, and no host can join until it is back.

## Failures

| Failure | What happens | Cost |
|---|---|---|
| A worker dies (power, crash that does not restart) | Its heartbeat stops. After `workerLostSeconds` (default 60) the first node to notice marks it `lost` and ends its leases `worker_lost`, billed up to the last activity written. New admissions skip it. | Its devices. Agents get "the lease ended: worker_lost" and acquire again. |
| A worker restarts | At start it ends its own leftover leases with `server_restart` and deletes its `seiji-` simulators, as today, then heartbeats again. | Its devices. |
| A worker is cut off from the cluster | It cannot write. After `workerLostSeconds` without a successful heartbeat it stops its leases itself and deletes their devices, because the cluster has ended them. Back in touch, it deletes any device whose lease row says `ended`. | Its devices. Never two holders of one device. |
| A voter dies | The cluster keeps writing while a majority is up. The voter catches up from the log or a snapshot when it comes back. | Nothing, within quorum. |
| The majority is lost | No writes anywhere: no admission, no lease end. Running devices keep working, and tool calls that need no write too, until `workerLostSeconds` pass: then every node fences itself, as it cannot tell this from being cut off alone. | New devices, until a majority is back; after `workerLostSeconds`, every lease. |
| The store's data is lost on every voter, or a wrong write must be undone | Every node stops. The newest hourly backup is restored into a fresh single-voter rqlite (`seiji cluster restore`), the other voters join it again, then the nodes start ([install.md](../install.md#restore-the-store-from-a-backup)). Leases active at the backup end `server_restart` or `worker_lost`, billed up to their last written activity. | Everything written after the backup: leases started since are not billed, and users, tokens, removals and join tokens since must be done again. |
| S3 is unreachable | Uploads and run ends retry; a run's files wait on its home node. The hour's backup fails and the next hour tries again. | Late downloads; backups missing for those hours. |
| The node network is unreachable | No node-to-node traffic: forwarded tool calls and writes from cut-off nodes fail; each node behaves as cut off. Nodes that also share a LAN address keep talking there. | Leases of cut-off nodes, after `workerLostSeconds`. |
| The public entry is unreachable | No public requests. Nodes and their devices keep running. | New requests, until it is back. |

`worker_lost` is a new end reason, billed. It goes into [concepts.md](../concepts.md) and
[glossary.md](../glossary.md) when it is built.

## Builds and evidence in S3

| Object | Key | Written by | Read by |
|---|---|---|---|
| A build | `<prefix>apps/<user id>/<app id>/<file name>` | the receiving node of `POST /v1/apps`, or the home node for `install_app` with `url` | the home node at install time |
| A run's files | `<prefix>runs/<user id>/<run id>/<path>`, plus `manifest.json` | the home node, after the run is ended and its lease's op lock is free (as built in C10; a release never waits on the upload), before the tool answers | any node, for the downloads |

- Every rule of [Evidence](../../AGENTS.md) stays: files come out of the tenant only through
  `copy_out`, only manifest files are served, only to their owner, and every byte counts against
  `evidence.maxBytesPerUser` (now summed over `runs` across the cluster).
- Downloads stream from S3 through the node; S3 is never exposed and links stay Seiji URLs.
  `evidence.zip` is built from the run's objects at each request, not kept, and `report.md`
  comes from the stored manifest, so neither costs budget.
- A run in progress is refused on every node. A build or a run whose upload failed waits on its
  node, which serves it and uploads it later; other nodes refuse it until then.
- Retention deletes the rows and the objects (any node, each item claimed once). A lifecycle rule on the bucket
  deletes anything older than the longest retention, as a backstop.
- Credentials come from the AWS chain of the daemon account, never from `seiji.json`. Nodes
  outside AWS (Mac minis) get them through IAM Roles Anywhere (`credential_process` with
  `aws_signing_helper`) with a certificate the trust anchor accepts, so no long-lived access key
  sits on a host.
- Built in C10: `src/storage.rs` (SigV4-signed URLs with `rusty-s3` over the daemon's `reqwest`),
  [configuration.md](../configuration.md#storage), [architecture.md](../architecture.md#builds-and-run-files-in-storage).

## Networks

Seiji needs two networks and works on several kinds of each.

| Network | Carries | Needs |
|---|---|---|
| **Node network** | Raft, rqlite HTTP, node API between nodes; WebRTC from people on it | every node reaches every other node's address; low enough latency for Raft |
| **Public entry** | MCP, HTTP API, viewer and forward from agents and people | a hostname for the shared entry and one per device node, with TLS and an identity check |

**Mutual TLS is the boundary on every network.** A node accepts a node-to-node connection only
with a certificate from the cluster CA that is not on the deny list. The network's own policy
(Gateway rules, Tailscale ACLs, a firewall) narrows who can try.

### Node network options

| | Cloudflare Mesh | Tailscale | LAN |
|---|---|---|---|
| Address | the One Client's device IP | the tailnet IP or MagicDNS name | the host's LAN IP |
| Headless join | Service Auth enrollment with one service token per node | an auth key per node, tagged `tag:seiji-node` | none |
| Path | through Cloudflare's edge | direct between peers when possible, else a relay | direct |
| Who may connect | Gateway network policies | tailnet ACLs | host firewall |
| Fits | hosts in different places, people already on WARP | the same, peer to peer | a rack of Mac minis on one switch |

- A node may advertise several addresses. A peer tries them in order and prefers one with the same
  `site` label: Mac minis on one LAN talk on the LAN and reach the cloud nodes on the tailnet or
  Mesh.
- All nodes must reach all others on at least one shared network. `seiji doctor --cluster` dials
  every peer on every address and prints which work.
- Raft over a relayed or edge path adds that path's round trip to each write; voters belong where
  the paths between them are short.

### Cloudflare Mesh

Each node runs the Cloudflare One Client headless, enrolled with a Service Auth enrollment policy
and its own service token (managed deployment parameters `organization`, `auth_client_id`,
`auth_client_secret`). One device profile, selected by `identity.service_token_uuid`, applies to
all nodes: split tunnels in Include mode with only the Mesh range, so only node and viewer traffic
goes through Cloudflare; no interactive login; start at boot.

Gateway network policies, lowest precedence number first, above any default deny:

| Order | Action | Source | Destination |
|---|---|---|---|
| 1 | Allow | node service tokens | node addresses: Raft, rqlite HTTP, node API |
| 2 | Allow | people with WARP posture | node addresses: viewer UDP port range |
| 3 | Block | any | node addresses, any port |

### Tailscale

Each node joins with a tagged auth key (`tag:seiji-node`); the control node through the Tailscale
Kubernetes operator when it runs there. ACLs allow `tag:seiji-node` to `tag:seiji-node` on the Raft, rqlite and node API
ports, and a people group to the viewer UDP ports.

### LAN

No overlay. The host firewall allows the cluster ports from the other nodes' addresses only. A LAN
alone fits a single site; nodes elsewhere need one of the overlays as a second address.

### Public entry

The public entry stays Cloudflare Tunnel and Access, as today:

- **Shared hostname:** one tunnel with a connector on every node, the control node included.
  Cloudflare sends each request to a healthy connector. The service-token hostname for automation
  rides the same tunnel.
- **One hostname per device node:** a tunnel of its own, used by viewer and forward links, so a
  person's video goes straight to the node that encodes it.
- All hostnames sit under the existing wildcard certificate and the Seiji Access application; a
  join adds the node's hostname to both (a step of the join runbook, done by the operator until it
  is automated).

Seiji itself needs only `publicUrl` for the shared entry and each node's `publicUrl`, so another
entry (Tailscale Serve, a reverse proxy on a LAN) works the same way.

## Security

What changes against [security.md](../security.md):

- **Every node is trusted with every user.** A node checks the bearer token and then asks other
  nodes to act for that user. A compromised node can act as any user on any node, as a
  compromised daemon can on one host today. Node certificates are per node and can be revoked.
- **Root helpers do not change.** They still never read the config or the database; the node API
  is handled by the unprivileged daemon.
- **Tenant accounts exist on every node** that runs their platform, provisioned per node with
  `seiji tenant provision`. The tenant uid may differ between nodes; nothing depends on it.
- **Tokens stay hashed**, now in every replica. A replica is as sensitive as `seiji.db` today.
  rqlite's data directory is readable only by the daemon account.
- **The network is not the boundary:** every node-to-node call needs mutual TLS with the cluster
  CA, so a host that gets onto the node network (a stolen service token, a guest on the LAN)
  still cannot talk to a node.
- **Joining needs a token and the pinned CA.** A join token is short-lived, used once by default,
  stored hashed and shown once. The enrollment CA can be replaced without touching the nodes,
  and a removed node's certificate goes on a deny list at once.
- **The control node holds the enrollment CA.** Whoever controls it can add nodes, so its
  enrollment CA file or secret, and the account or namespace that can read it, are as sensitive
  as a node's root account.
- **S3 objects are private**, written and read only by nodes.
- **Only a root updater replaces the binary**, and only with a manifest signed by the pinned key,
  never with an older version unless root allows it ([Updates](#updates)).

## Configuration

A new `cluster` section, and the `store` section that points at the local `rqlited`. Without
them, `seiji serve` runs as today: one node, a local SQLite file.

```json
{
  "cluster": {
    "nodeId": "mac-a",
    "role": "device",
    "advertise": ["<tailnet ip>:4781", "<lan ip>:4781"],
    "publicUrl": "https://seiji-mac-a.example.com",
    "labels": { "site": "aws" },
    "nodeApi": {
      "listen": "0.0.0.0:4781",
      "caFile": "/usr/local/etc/seiji/cluster/ca.pem",
      "certFile": "/usr/local/etc/seiji/cluster/node.pem",
      "keyFile": "/usr/local/etc/seiji/cluster/node-key.pem"
    },
    "heartbeatSeconds": 5,
    "workerLostSeconds": 60
  },
  "storage": { "bucket": "…", "region": "…", "prefix": "seiji/" },
  "store": {
    "kind": "rqlite",
    "url": "https://127.0.0.1:4001",
    "caFile": "/usr/local/etc/seiji/cluster/ca.pem",
    "certFile": "/usr/local/etc/seiji/cluster/node.pem",
    "keyFile": "/usr/local/etc/seiji/cluster/node-key.pem"
  }
}
```

- `nodeId` must be unique and stable; it is the `node_id` of every lease the node runs.
- Cluster-wide settings that today live in `seiji.json` and must agree on every node
  (`adminUsers`, `defaultQuota`, retention, `publicUrl` of the shared hostname) move to a
  `settings` table, edited with `seiji cluster settings`. A node that starts with a different local
  value logs which one wins.
- Every new key gets a default or a validation error and a row in
  [configuration.md](../configuration.md), and `deny_unknown_fields` stays on.

## Operations

| Task | Command |
|---|---|
| See the nodes, their state, capabilities, load, commit, heartbeat | `seiji cluster nodes` |
| See the Raft leader and the voters, the schema version and any rollout | `seiji cluster status` |
| Stop new leases on a node, let its leases finish | `seiji cluster drain <node>` (then `undrain`) |
| Check a node: quorum, every peer on every address, mTLS, certificate expiry, clock skew, S3, version skew | `seiji doctor --cluster` |
| Add a node | `seiji cluster token create`, then `sudo seiji node join …` on the host ([Joining a node](#joining-a-node)) |
| Remove a node | drain it, wait for its leases, `seiji cluster remove <node>` (removes it from Raft) |

**Rolling upgrade:** automatic, one node at a time, see [Updates](#updates).

## Updates

Nodes take a new release from GitHub on their own: one node at a time, without ending a lease,
and back to the previous version when the new one is not healthy. A cluster policy decides when:
the channel, automatic or approved, the hours, which node goes first.

### Releases

A tag `vX.Y.Z` builds every artifact in GitHub Actions and attaches them to the release.

| Artifact | Target | Built on |
|---|---|---|
| `seiji` | `aarch64-apple-darwin` | a macOS runner |
| `seiji` | `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu` | a Linux runner |
| `seiji-sim` | macOS arm64 | a macOS runner with the fleet's Xcode. It opens CoreSimulator and SimulatorKit at run time (`dlopen`), so it links no private framework of the build machine; the health check finds a host it does not fit. |
| `seiji-tern-plugin-<tag>.tar.gz` | — | the existing release job |
| `release-manifest.json` | — | the last job, after every build |
| `release-manifest.json.minisig` | — | the signing job |

The manifest is the one file a node trusts:

```json
{
  "version": "1.8.0",
  "commit": "<40 hex>",
  "channel": "stable",
  "schema": { "expands_to": 12, "requires_at_least": 11 },
  "updates_from": "1.7.0",
  "host": { "macos": ">=26.0", "xcode": ">=27.2", "axe": ">=2.0.4", "rqlite": "9.x" },
  "artifacts": [
    { "name": "seiji", "target": "aarch64-apple-darwin", "url": "https://github.com/…/seiji-v1.8.0-aarch64-apple-darwin.tar.gz", "bytes": 23398672, "sha256": "…" }
  ]
}
```

- **Signature.** An ed25519 key (minisign format) signs the manifest. The signing job runs in a
  GitHub Environment with required reviewers, so no release is signed without a second person, and
  the private key never reaches a node. Nodes pin the public key. `seiji release verify` checks
  it ([security.md](../security.md#release-signing)).
- **Artifacts.** `name` is `seiji`, `seiji-sim` or `seiji-tern-plugin`; `target` is a Rust target
  triple, or `any` for the Tern plugin.
- **Channels.** `stable` is a full release; `canary` is a prerelease.
- **Host requirements.** A node whose Xcode, AXe or macOS does not meet `host` does not update and
  says why. This updater does not install Xcode, runtimes, AXe or the Android SDK. `host` and
  `updates_from` come from `release/requirements.json` at the tag.
- **rqlite** has its own pinned version and checksums in the manifest. Its voters update one at a
  time, only while the others keep a majority.

### Who installs: a root updater, never the daemon

`/usr/local/bin/seiji` is owned by root, and sudo runs the root helpers from it. If the daemon
could replace it, a compromised daemon would become root. So a separate root job installs:
`seiji updater`, a new root subcommand (it needs the [security.md](../security.md) review that
[AGENTS.md](../../AGENTS.md) requires), run by launchd (`dev.seiji.updater`) on macOS and by a
systemd service on Linux.

- It reads only `/usr/local/etc/seiji/updater.json`, owned by root: the channel, the public key,
  the install directory, the health timeout, the window, `allowDowngrade` (false)
  ([configuration.md](../configuration.md#the-updater-config)). It never reads `seiji.json` or
  the database.
- It asks the local daemon one thing, on a unix socket in the data directory
  (`<dataDir>/run/update.sock`, not the HTTP listener): may this node restart now. That answer
  only sets **when**. **What** gets installed is set by the signature, the pinned key, the channel
  and the no-downgrade rule. A compromised daemon can delay or hasten an update; it cannot pick
  the binary.
- It installs by atomic rename: the new file goes to `/usr/local/bin/seiji.new` (root, `755`),
  then `rename` over `/usr/local/bin/seiji`. Running processes keep the old file. sudoers keeps
  naming the same path. The current and the two previous versions stay in
  `/usr/local/libexec/seiji/<version>/` for a rollback.
- After the restart it checks that `seiji --version` reports the manifest's commit and that the
  daemon answers `/healthz` ([security.md](../security.md#the-root-updater)).

### The rollout

The rollout has no conductor. A `rollout` row says whose turn it is, and each node moves it on when
its own part is done. The root updater finds the release; the daemon keeps the row. Code:
`src/rollout.rs`.

```mermaid
sequenceDiagram
  participant GH as GitHub release
  participant R as rollout row (rqlite)
  participant N as Node whose turn it is (daemon)
  participant U as Same node (root updater)
  U->>GH: poll (every 15 min): manifest and signature
  U->>U: verify signature, channel, updates_from, host requirements, window
  U->>N: may I restart for 1.8.0 (commit, schema range)? (unix socket)
  N->>R: INSERT the release if new and the schema fits (order: canaries, then fewest leases)
  N->>R: take the turn: SET current = me WHERE current IS NULL AND node_order[position] = me
  N->>N: draining: no new leases; current leases end on their own
  N-->>U: not yet (1 lease); at a later run: yes (0 leases)
  U->>GH: download its target's artifacts
  U->>U: verify SHA-256; install; restart the daemon
  N->>R: new version: its heartbeat has the release's commit: healthy, undrained
  N->>R: after soakMinutes for a canary: SET current = NULL, position = position + 1
  Note over U,N: no healthy start within the timeout: U puts back the previous version
```

1. **Find.** Every node's root updater checks the newest release of its channel every 15 minutes,
   checks the signature and its own rules (channel, `updates_from`, a release that failed there,
   host requirements), then asks its daemon on the question socket with the release's version,
   commit and schema range; outside `windowHours` it asks too, saying so. The first daemon asked
   about a release inserts its `rollout` row (`INSERT … ON CONFLICT DO NOTHING` on the version),
   with the order of the `active` and `draining` nodes. A bad signature asks nothing and logs an
   error. A node that joins later joins the end of the order when its updater asks.
2. **One rollout at a time.** The insert's `WHERE` also requires that no other row is
   unfinished (`waiting_approval`, `running`, `paused`), and the daemon inserts no row for a
   release older, by semantic version, than an existing row. So a newer release waits until the
   older rollout is done or aborted, and at most two versions run at once. Updaters see only the
   newest release, so a release published during a rollout stalls it until it pauses (step 7);
   aborting it then lets the newer one start, with three versions until that one is done.
3. **Decide.** The policy, `cluster.updates` in each node's config, until a `settings` table
   holds it; the node that inserts the row writes it into the row, and every node follows the
   row:
   - `mode`: `auto`, or `approve` (the default), where the row waits in `waiting_approval` until
     `seiji cluster update approve <version>`;
   - `canary`: the nodes that go first, and how long they run before the next node
     (`soakMinutes`). Without it, the `active` node with the fewest active leases is the one
     canary: a drained node would soak without traffic;
   - `drainMaxMinutes` and `healthSeconds`: when a turn waits too long (step 7). `healthSeconds`
     must be longer than the updater's `healthTimeoutSeconds` plus the time a restart takes.
   The window stays the updater's `windowHours`: a node takes its turn and restarts only inside
   it.
4. **Check before.** A row is inserted only if the database schema is within the release's
   `schema` range (in the insert's `WHERE`). A node that does not run at least `updates_from`
   skips the release, and its updater says so on the socket: the rollout pauses at its turn.
5. **One node at a time.** The node at `position` takes its turn with one conditional write, only
   while no row has a node in turn, so two nodes never update together. It drains (`nodes.state`
   `draining`, in the same request). It may restart only once it has no active lease, in another
   conditional write that records `restart_at`, at each yes: the updater asks again right before
   its restart. **An update never ends a lease**: a node whose leases do not end keeps its turn
   and keeps draining while its updater asks (`asked_at`), outside the window too; each lease
   still ends by itself (released, idle, `maxLeaseMinutes`). A drain past the window waits for
   the next window.
6. **Health.** The new daemon is healthy once its heartbeat, written to the store, has the
   release's commit: it started and sees a majority. The fuller self-check (simulator
   preferences table, `axe`, `seiji-sim`, every peer reachable, S3, a `seiji doctor` boot) is not
   built yet. It stays drained for `healthSeconds` after that, while the updater's own health
   check may still roll it back, then undrains. It frees the turn (`position + 1`, `current`
   empty) then, or after `soakMinutes` more if it is a canary; a canary passes only while it is
   `active`, heartbeats on the release, and its daemon did not restart since it was healthy (a
   new process is healthy from its first heartbeat again). After the last node the row is
   `done`. A node at `position` that runs the release already passes its place on, and any node
   passes the place of a `removed` node.
7. **Failure.** The root updater puts the previous version back and restarts by itself, without
   the cluster. The daemon, back on the old commit after it was told it may restart (it did not
   take the turn in this process), before or after it was healthy, sets the row to `paused` with
   the reason and lets go of the turn; a failing canary so stops the rollout before any other
   node. Any node also pauses the row:
   - when the node in turn has no healthy heartbeat within `healthSeconds` of `restart_at`. It
     keeps the turn and the drain: its restart or rollback may still be under way, and no lease
     should land on a build that may be rolled back, nor another node restart. Its next
     heartbeat, on either commit, ends the turn (healthy, or failed); removing the node does too;
   - and clears the turn (undraining the node) when the node in turn gave no word from its
     updater for `drainMaxMinutes` plus `healthSeconds` before it was told to restart, or did not
     pass the turn on long after it was healthy;
   - when the next node has not taken its turn for `drainMaxMinutes` plus `healthSeconds`
     (`since`, or its last question outside the window): it is lost, its updater is off, or it
     runs the release from another commit, so its updater never asks.
   The position stays. `seiji cluster update resume` gives the node at `position` its turn
   again; `abort` ends the rollout. A paused or aborted row's node in turn lets go of the turn
   and undrains, unless its restart is under way.

A single host without a cluster uses the same root updater: the daemon answers "yes" when it has
no lease, and the updater checks the window from its own config.

### Versions side by side

- At most two versions run at once: the old and the new.
- The node API and the database stay compatible across one release. A new version adds
  (`expand`): the first updated node applies the new release's expand migrations, which the old
  version ignores. It removes (`contract`) only one release later, when every node runs the new
  version.
- A node refuses a node API version it does not know, and says so in its heartbeat.

## Linux nodes

The Android host runs Linux. Seiji builds only on macOS today, so phase 0 makes a Linux build
that runs the Android path.

| Piece | macOS today | On Linux |
|---|---|---|
| iOS (`ios.rs`, AXe, `seiji-sim`, simulator preferences table, XCTest) | built | not built (`cfg(target_os = "macos")`); a Linux node publishes no iOS capability |
| Emulator and adb | the SDK's `emulator` and `adb` | the same; the emulator needs `/dev/kvm`, so a metal instance or one with nested virtualization |
| Screenshot to JPEG | `/usr/bin/sips` | a JPEG encoder inside Seiji (the `image` crate), so no host tool is needed |
| Root helpers | `launchctl asuser`, then `exec-drop` with Darwin `getgrouplist` and `initgroups` | no launchd domain: `exec-drop` straight away, with the Linux signatures; same order (`initgroups`, `setgid`, `setuid`, then a failed `setuid(0)`) |
| Daemon and updater services | launchd | systemd units. The daemon's unit cannot use `NoNewPrivileges` under tenant accounts, because it reaches the root helpers through sudo. |
| IMDS block for tenants | `pf` | `nftables` owner match |

The first Linux node can run `isolation.mode: "shared"`: every emulator already shares one adb
server on port 5037 ([security.md](../security.md#android-and-the-shared-adb-server)), so tenant
accounts separate Android users less than iOS users. Tenant accounts on Linux follow, with the
same root helper rules. Which one comes first is open question 4.

## Implementation

The steps, their order and what proves each done are in [cluster-plan.md](cluster-plan.md).

## Alternatives considered

- **One primary database (Postgres) with Seiji nodes around it.** Simpler code, but the database
  is a service of its own to run in a mixed AWS and office cluster, and it does not keep a replica
  on each node.
- **Raft inside Seiji (`openraft`).** No second process, but Seiji would own the log storage,
  snapshots, membership changes and their failure tests: the hardest code in the system.
- **dqlite.** Like rqlite, embedded, but Linux only: it cannot run on the Macs.
- **An elected coordinator** (a lease row with terms, renewed every few seconds). Takeover delays,
  a preference rule for the control node, and a fencing check on every write, for jobs that
  conditional writes already make safe ([Cluster jobs, without a leader](#cluster-jobs-without-a-leader)).
- **One database on the control node, no replicas.** No Raft at all, but the control node becomes
  the single point of failure for every admission and every lease end; device nodes would have to
  queue their writes while it is down.
- **A control node that owns every device (thin workers).** Its restart would lose the op locks
  and sessions of every lease, which is what kills devices on a restart today.
- **A self-built proxy as the only public entry.** One more hop for video, and a single point of
  failure that the tunnel's connectors on every node already avoid.
- **Model definitions in each node's config.** Two nodes could give one name different devices;
  a catalog makes that impossible.
- **Joining by copying files by hand** (certificate, config, rqlite flags). Error-prone and slow;
  a join token does it in one command, and the CA pin keeps it safe.

## Open questions

1. **S3 bucket and account** for builds, evidence and backups, and whether the Mac minis use IAM
   Roles Anywhere.
2. **Labels agents may ask for.** Free labels, or a fixed list the operator publishes.
3. **Update policy defaults:** `auto` or `approve`, the window, and which node is the canary.
4. **Isolation on Linux:** `shared` first, or tenant accounts from the start.
5. **Node network for the first cluster:** Cloudflare Mesh, Tailscale, or both. Every node must
   share at least one of them with every other node.
