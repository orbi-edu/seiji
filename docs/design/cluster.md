# Design: a cluster of Seiji nodes

> **Status:** proposal, not built. Nothing here describes how Seiji works today. Read
> [architecture.md](../architecture.md) and [concepts.md](../concepts.md) for that. The steps to
> build it are in [cluster-plan.md](cluster-plan.md).

Seiji runs on one host today. This proposal runs it on many hosts: Macs for iOS (EC2 Macs and a
cluster of Mac minis), and machines for Android. Every node holds a full copy of the state, any
node can answer any request, and the cluster keeps working when a node goes down. All traffic
between nodes, and from people to nodes, goes over Cloudflare: Cloudflare Mesh between nodes,
Cloudflare Tunnel and Access for the public hostnames.

## Contents

- [Goals and non-goals](#goals-and-non-goals)
- [Terms](#terms)
- [Overview](#overview)
- [Replicated state](#replicated-state)
- [Nodes and capabilities](#nodes-and-capabilities)
- [Admission and placement](#admission-and-placement)
- [Routing a request to its lease](#routing-a-request-to-its-lease)
- [The coordinator](#the-coordinator)
- [Failures](#failures)
- [Builds and evidence in S3](#builds-and-evidence-in-s3)
- [Network on Cloudflare](#network-on-cloudflare)
- [Security](#security)
- [Configuration](#configuration)
- [Operations](#operations)
- [Updates](#updates)
- [Linux nodes](#linux-nodes)
- [Implementation phases](#implementation-phases)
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
  `worker_lost`. The other nodes and their leases keep running. When the coordinator dies,
  another node takes its place, and no lease ends.
- **Deploys without killing devices.** A node is drained, upgraded and restarted while the
  others serve.
- **Cloudflare for every network path.** No inbound port opens on any host.

Non-goals:

- Moving a running device to another node. A simulator cannot migrate. A lost node loses its
  devices.
- Queues. Admission still fails at once when no node has room ([No queue](../architecture.md#no-queue)).
- Writing a consensus algorithm. Seiji uses a proven one ([Replicated state](#replicated-state)).

## Terms

| Term | Meaning |
|---|---|
| **Node** | One host that runs `seiji serve` in a cluster. Every node is a worker, and any node can become the coordinator. |
| **Worker** | The role of a node toward its own devices: it creates, drives and deletes them, and holds their op locks, viewer sessions and tunnels. |
| **Coordinator** | The one node that runs the cluster-wide jobs: detecting lost nodes, retention, schema migrations. It is elected; see [The coordinator](#the-coordinator). |
| **Voter** | A node whose replica votes in the consensus. The cluster can write while more than half of its voters are up. |
| **Witness** | A voter that runs only the database, no Seiji and no devices: the cheap third vote of a small cluster. |
| **Home node** | The node that runs a lease's device. It is recorded in the lease. |
| **Term** | A number that grows each time a node becomes coordinator. A write from an older term is refused (fencing). |
| **Mesh IP** | The private address that Cloudflare Mesh gives each enrolled host. Nodes reach each other only on these addresses. |

## Overview

```mermaid
flowchart TB
  agents["AI agents, CLI, Tern"]
  people["People (viewer)"]
  subgraph cf["Cloudflare"]
    access["Access"]
    tunnel["Tunnel: one hostname,<br/>a connector on every node"]
    nodehost["Tunnel: one hostname per node<br/>(viewer, forward)"]
    mesh["Mesh: node to node"]
    gw["Gateway network policies"]
  end
  subgraph a["Node A: EC2 Mac (iOS)"]
    sa["seiji serve"]
    ra[("replica")]
  end
  subgraph b["Node B: Mac mini (iOS)"]
    sb["seiji serve"]
    rb[("replica")]
  end
  subgraph c["Node C: Android host"]
    sc["seiji serve"]
    rc[("replica")]
  end
  w[("witness:<br/>replica only")]
  s3[("S3: builds, evidence")]

  agents --> access --> tunnel
  people --> access --> nodehost
  tunnel --> sa & sb & sc
  nodehost --> sa & sb & sc
  sa & sb & sc & w <--> mesh
  gw -.- mesh
  sa & sb & sc --> s3
```

Every node:

1. runs a replica of the database, a voter or a read-only replica;
2. runs `seiji serve`, which answers the MCP, the HTTP API and the viewer for any user;
3. runs a cloudflared connector of the shared tunnel, so Cloudflare sends public requests to any
   healthy node, and a connector of its own tunnel for its node hostname;
4. is enrolled in Cloudflare Mesh with a service token, and reaches the other nodes on their Mesh
   IPs only.

A request that needs a lease's device goes to that lease's home node. The node that received it
forwards it over Mesh ([Routing a request to its lease](#routing-a-request-to-its-lease)).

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
| 3 | 1 voter down | one EC2 Mac, one Android host, one witness |
| 5 | 2 voters down | five Mac minis; more nodes join as read-only replicas |

So the first cluster (one Mac and one Android host) needs a **witness**: a small machine that runs
only `rqlited` as a voter, in a third failure domain (for example a small cloud VM). Without it, two
voters are worse than one: either node going down stops admission everywhere.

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
  advertise TEXT NOT NULL,              -- https://<mesh ip>:<port> of the node API
  public_url TEXT NOT NULL,             -- https://<node hostname>, for viewer and forward links
  capabilities TEXT NOT NULL,           -- JSON, see "Nodes and capabilities"
  commit_sha TEXT NOT NULL,             -- the binary's commit
  state TEXT NOT NULL,                  -- active | draining | lost
  heartbeat_at INTEGER NOT NULL,        -- unixepoch(), pinned by rqlite to the writer's clock
  started_at INTEGER NOT NULL
);

-- One row: who coordinates, until when, in which term.
CREATE TABLE coordinator (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  node_id TEXT NOT NULL,
  term INTEGER NOT NULL,
  expires_at INTEGER NOT NULL
);

-- leases gains its home node, and the activity the home node flushes.
ALTER TABLE leases ADD COLUMN node_id TEXT NOT NULL DEFAULT 'local';
CREATE INDEX leases_active_node ON leases(node_id) WHERE status != 'ended';
```

`runs` and `apps` gain an `object_key` (their place in S3). Driver and console ports stay
per node: `UNIQUE (node_id, driver_port)` among active leases.

## Nodes and capabilities

A node's capabilities come from its own `seiji.json`, the sections that exist today. The node
publishes them in its `nodes` row at every heartbeat, so a config change shows up within one
heartbeat after a restart.

```json
{
  "platforms": {
    "ios": {
      "capacity": 8,
      "models": {
        "iphone-17-pro": { "deviceType": "…iPhone-17-Pro", "runtime": "…iOS-27-2" },
        "ipad-pro-13": { "deviceType": "…iPad-Pro-13-inch-M5", "runtime": "…iOS-27-2" }
      },
      "defaultModel": "iphone-17-pro"
    }
  },
  "labels": { "site": "aws", "xcode": "27.2", "arch": "arm64" },
  "isolation": "os_user",
  "viewer": { "webrtc": true }
}
```

- **Platforms and models** come from the `ios` and `android` sections and `capacity`. A node
  without `android` runs no Android lease.
- **Labels** are free key-value pairs from `cluster.labels`: where the node is, its Xcode, a
  hardware trait. An agent may ask for labels ([Admission and placement](#admission-and-placement)).
- **A model name means the same device on every node.** Two nodes that both list
  `iphone-17-pro` must give it the same device type and runtime. The coordinator checks this at
  each heartbeat and logs an error, and `list_device_models` shows only what is consistent.

`list_device_models` becomes the union of the models of the active nodes, with the free slots of
each across the cluster.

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
  R->>DB: one transaction: assert user enabled, budget, maxConcurrent,<br/>node active and below capacity; INSERT lease (booting, node_id)
  alt assertion fails
    DB-->>R: error (which check)
    R-->>Ag: the same errors as today ("host is full" becomes "no node has room")
  else inserted
    DB-->>R: lease row
    R->>H: POST /node/v1/leases/{id}/boot (Mesh, mTLS)
    H->>H: pick ports, create, boot (op lock)
    H->>DB: UPDATE lease SET status='ready', device_id
    H-->>R: ready
    R-->>Ag: lease (same fields, plus node)
  end
```

1. **Candidates.** The receiving node reads the active nodes whose heartbeat is fresh, that run
   the model and carry the asked labels, ordered by free slots (most first), then by id.
2. **One request.** For the first candidate, the receiving node sends one `?transaction` request:
   temporary-table assertions for the user (exists, enabled, budget, `maxConcurrent`) and for the
   node (`state = 'active'`, active leases below its capacity), then the `INSERT` of the `booting`
   lease with `node_id`. Raft orders it against every other write, so two calls cannot both take
   the last slot of a node, on any node.
3. **Next candidate.** If only the node assertion fails (another admission took the slot), try the
   next candidate. A user assertion ends the call with today's error.
4. **Boot on the home node.** The receiving node asks the home node to boot over the node API. The
   home node takes the op lock, picks its local ports, creates and boots the device, and writes
   `ready`. A failed boot ends the lease `boot_failed`, unbilled, as today.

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
| Viewer WebRTC (UDP) | Straight to the home node's Mesh IP, as the WebRTC over WARP works today. |

The node API (`/node/v1/…`) listens only on the Mesh IP, takes only mutual-TLS connections from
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
| `worker_lost`: end the leases of a node whose heartbeat is too old | the coordinator |
| Retention of builds and runs: rows and S3 objects | the coordinator |
| Schema migrations | the coordinator, at the start of its term |

A lease still ends exactly once, through `Store::end_lease`, now a conditional update
(`WHERE status != 'ended'`, `RETURNING`): only the caller that changes the row destroys the device
([billing rule](../../AGENTS.md)).

## The coordinator

The coordinator is the node that holds the `coordinator` row. Its jobs are few and idempotent,
because everything that touches a device runs on the device's home node.

- **Acquire or renew** every 5 s, in one request:
  `UPDATE coordinator SET node_id = :me, term = term + (node_id != :me), expires_at = unixepoch() + 15
  WHERE id = 1 AND (node_id = :me OR expires_at < unixepoch()) RETURNING term`.
  A node that gets a row back is the coordinator for that term.
- **Fencing.** Every write the coordinator makes carries `AND (SELECT term FROM coordinator) = :term`.
  A coordinator that lost its row (a pause, a partition) cannot write anything after a new one
  took over.
- **Clocks.** rqlite pins `unixepoch()` to the clock of the node that sends the write. Nodes must
  keep their clocks in sync (macOS `timed`, `chrony` on Linux). A skew of a few seconds only moves
  the takeover moment; the term keeps it correct. `seiji doctor --cluster` reports the skew.
- **Takeover.** When the coordinator stops renewing, the first node whose renew finds
  `expires_at` passed becomes coordinator 15–20 s later. No lease ends because of it.

```mermaid
stateDiagram-v2
  [*] --> follower
  follower --> coordinator: renew finds the row expired (term + 1)
  coordinator --> coordinator: renew every 5 s
  coordinator --> follower: renew fails or returns no row
  follower --> follower: another node holds the row
```

## Failures

| Failure | What happens | Cost |
|---|---|---|
| A worker dies (power, crash that does not restart) | Its heartbeat stops. After `workerLostSeconds` (default 60) the coordinator marks it `lost` and ends its leases `worker_lost`, billed up to the last activity written. New admissions skip it. | Its devices. Agents get "the lease ended: worker_lost" and acquire again. |
| A worker restarts | At start it ends its own leftover leases with `server_restart` and deletes its `seiji-` simulators, as today, then heartbeats again. | Its devices. |
| A worker is cut off from the cluster | It cannot write. After `workerLostSeconds` without a successful heartbeat it stops its leases itself and deletes their devices, because the cluster has ended them. Back in touch, it deletes any device whose lease row says `ended`. | Its devices. Never two holders of one device. |
| The coordinator dies | Another node takes over within about 20 s. | Nothing for leases. Retention and lost-node checks wait 20 s. |
| A voter dies | The cluster keeps writing while a majority is up. The voter catches up from the log or a snapshot when it comes back. | Nothing, within quorum. |
| The majority is lost | No writes anywhere: no admission, no lease end. Running devices keep working; tool calls that need no write keep working. | New devices, until a majority is back. |
| S3 is unreachable | Uploads and run ends retry; a run's files wait on its home node. | Late downloads. |
| Cloudflare is unreachable | No public requests and no node-to-node traffic. Nodes on one LAN keep their replicas only if they also see each other there (not planned). | Everything, until it is back. |

`worker_lost` is a new end reason, billed. It goes into [concepts.md](../concepts.md) and
[glossary.md](../glossary.md) when it is built.

## Builds and evidence in S3

| Object | Key | Written by | Read by |
|---|---|---|---|
| A build | `apps/<user id>/<app id>/<file name>` | the receiving node of `POST /v1/apps`, or the home node for `install_app` with `url` | the home node at install time |
| A run's files | `runs/<user id>/<run id>/<path>`, plus `manifest.json` | the home node, after the evidence copy (`copy_out`), before the run is marked ended | any node, for the downloads |

- Every rule of [Evidence](../../AGENTS.md) stays: files come out of the tenant only through
  `copy_out`, only manifest files are served, only to their owner, and every byte counts against
  `evidence.maxBytesPerUser` (now summed over `runs` across the cluster).
- Downloads stream from S3 through the node; S3 is never exposed and links stay Seiji URLs.
- Retention deletes the rows and the objects (the coordinator). A lifecycle rule on the bucket
  deletes anything older than the longest retention, as a backstop.
- Nodes outside AWS (Mac minis) get credentials through IAM Roles Anywhere with a certificate
  from Seiji's CA, so no long-lived access key sits on a host.

## Network on Cloudflare

### Paths

| From → to | Path | Protection |
|---|---|---|
| Agent, CLI, Tern → Seiji | `https://seiji.example.com` → Cloudflare Tunnel `seiji`, with a connector on every node | Access (people: identity and WARP posture; automation: a service token on its own hostname), then the Seiji bearer token |
| Person → viewer, `seiji forward` | `https://seiji-<node>.example.com` → that node's own tunnel | Access, then the viewer ticket and cookie, or the bearer token |
| Person → viewer WebRTC (UDP) | WARP client → the node's Mesh IP, viewer UDP ports | Gateway network policy: corporate users with WARP posture, viewer port range only |
| Node ↔ node: Raft, rqlite HTTP, node API | Mesh IP to Mesh IP | Gateway network policy (node service token only) and mutual TLS with Seiji's CA |
| Node → S3 | the node's normal internet path, outside the tunnel | IAM |

### Mesh enrollment

Each node, and the witness, runs the Cloudflare One Client headless, enrolled with a Service Auth
enrollment policy and a service token (managed deployment parameters `organization`,
`auth_client_id`, `auth_client_secret`). It gets a Mesh IP. One device profile, selected by
`identity.service_token_uuid`, applies to all nodes:

- **Split tunnels in Include mode, only the Mesh range.** Only node-to-node and person-to-node
  traffic goes through Cloudflare. The simulators' own internet traffic does not change.
- **No interactive login, no auto-disconnect**, the client starts at boot.
- One service token per node, so a node can be revoked alone.

The cloudflared connectors and the One Client run side by side on each node.

### Gateway network policies

Lowest precedence number wins; all of these sit above any default deny.

| Order | Action | Source | Destination |
|---|---|---|---|
| 1 | Allow | node service tokens | node Mesh IPs, ports: Raft, rqlite HTTP, node API |
| 2 | Allow | corporate users with WARP posture | node Mesh IPs, viewer UDP port range |
| 3 | Block | any | node Mesh IPs, any port |

### Tunnels and hostnames

- **Shared tunnel `seiji`:** one cloudflared connector per node, all serving `http://127.0.0.1:<port>`.
  Cloudflare sends each request to a healthy connector, so the public hostname survives any node.
  The service-token hostname for automation rides the same tunnel.
- **One tunnel per node, `seiji-<node>`:** one connector, the node hostname. Viewer and forward
  links use it, so a person's video goes straight to the node that encodes it.
- All hostnames sit under the existing wildcard certificate and the Seiji Access application. A
  new node adds its hostname to both.
- A node that is `draining` or `lost` keeps its tunnels; admission no longer sends leases there,
  and its node hostname answers only for leases it still runs.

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
- **The Mesh is not the security boundary alone:** every node-to-node call needs mutual TLS, so a
  device that gets onto the Mesh with a stolen service token still cannot talk to a node.
- **S3 objects are private**, written and read only by nodes.
- **Only a root updater replaces the binary**, and only with a manifest signed by the pinned key,
  never with an older version unless root allows it ([Updates](#updates)).

## Configuration

A new `cluster` section. Without it, `seiji serve` runs as today: one node, a local SQLite file.

```json
{
  "cluster": {
    "nodeId": "mac-a",
    "advertise": "https://<mesh ip>:4781",
    "publicUrl": "https://seiji-mac-a.example.com",
    "labels": { "site": "aws" },
    "store": {
      "url": "https://127.0.0.1:4001",
      "caFile": "/usr/local/etc/seiji/cluster/ca.pem",
      "certFile": "/usr/local/etc/seiji/cluster/node.pem",
      "keyFile": "/usr/local/etc/seiji/cluster/node-key.pem"
    },
    "nodeApi": { "listen": "<mesh ip>:4781" },
    "heartbeatSeconds": 5,
    "workerLostSeconds": 60,
    "blobs": { "s3Bucket": "…", "region": "…", "prefix": "seiji/" }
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
| See the coordinator and its term, the Raft leader and the voters | `seiji cluster status` |
| Stop new leases on a node, let its leases finish | `seiji cluster drain <node>` (then `undrain`) |
| Check a node: quorum, Mesh reachability to every peer, mTLS, clock skew, S3, version skew | `seiji doctor --cluster` |
| Add a node | enroll it in Mesh, issue its certificate, start `rqlited` with `-join`, start `seiji serve`, add its hostname and tunnel |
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
| `release-manifest.json.sig` | — | the signing job |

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
    { "name": "seiji", "target": "aarch64-apple-darwin", "url": "https://github.com/…/seiji-1.8.0-aarch64-apple-darwin.tar.gz", "bytes": 23398672, "sha256": "…" }
  ]
}
```

- **Signature.** An ed25519 key (minisign format) signs the manifest. The signing job runs in a
  GitHub Environment with required reviewers, so no release is signed without a second person, and
  the private key never reaches a node. Nodes pin the public key.
- **Channels.** `stable` is a full release; `canary` is a prerelease.
- **Host requirements.** A node whose Xcode, AXe or macOS does not meet `host` does not update and
  says why. This updater does not install Xcode, runtimes, AXe or the Android SDK.
- **rqlite** has its own pinned version and checksums in the manifest. Its voters update one at a
  time, only while the others keep a majority.

### Who installs: a root updater, never the daemon

`/usr/local/bin/seiji` is owned by root, and sudo runs the root helpers from it. If the daemon
could replace it, a compromised daemon would become root. So a separate root job installs:
`seiji updater`, a new root subcommand (it needs the [security.md](../security.md) review that
[AGENTS.md](../../AGENTS.md) requires), run by launchd (`dev.seiji.updater`) on macOS and by a
systemd service on Linux.

- It reads only `/usr/local/etc/seiji/updater.json`, owned by root: the channel, the public key,
  the install directory, the health timeout, `allowDowngrade` (false). It never reads
  `seiji.json` or the database.
- It asks the local daemon on loopback one thing: may this node restart now, and to which version.
  That answer only sets **when**. **What** gets installed is set by the signature, the pinned key,
  the channel and the no-downgrade rule. A compromised daemon can delay or hasten an update; it
  cannot pick the binary.
- It installs by atomic rename: the new file goes to `/usr/local/bin/.seiji.new` (root, `755`),
  then `rename` over `/usr/local/bin/seiji`. Running processes keep the old file. sudoers keeps
  naming the same path. The current and the two previous versions stay in
  `/usr/local/libexec/seiji/<version>/` for a rollback.
- After the restart it checks that `seiji --version` reports the manifest's commit.

### The rollout

```mermaid
sequenceDiagram
  participant GH as GitHub release
  participant C as Coordinator
  participant N as Node (daemon)
  participant U as Node (root updater)
  C->>GH: poll (every 5 min): manifest and signature
  C->>C: policy: channel, auto or approved, window, schema, updates_from
  C->>N: draining (reason: update to 1.8.0)
  N->>N: no new leases; current leases end on their own
  U->>N: may I restart? (loopback, every 30 s)
  N-->>U: yes, 1.8.0 (0 leases)
  U->>GH: download its target's artifacts
  U->>U: verify SHA-256 and signature, host requirements; install; restart the daemon
  N->>C: heartbeat with the new commit, health checks pass
  C->>N: active again; next node
  Note over U,N: no healthy heartbeat within the timeout: U puts back the previous version
```

1. **Find.** The coordinator reads the newest release of its channel every 5 minutes and checks
   the signature too. A bad signature stops the rollout and logs an error.
2. **Decide.** The cluster policy (`settings` table, `seiji cluster update …`):
   - `mode`: `auto`, or `approve`, where `seiji cluster update approve <version>` starts it;
   - `window`: the UTC hours in which a node may restart;
   - `canary`: the nodes that go first, and how long they run before the next node (`soakMinutes`);
   - `drainMaxMinutes`: how long to wait for a node's leases to end. The default is the longest
     lease (60). An update never ends a lease; a node whose leases do not end in time waits for the
     next window.
3. **Check before.** The rollout starts only if the database schema is within the release's
   `schema` range and every node runs at least `updates_from`.
4. **One node at a time.** Canaries first, then the node with the fewest leases. The node drains,
   its root updater installs and restarts, and the coordinator waits for health.
5. **Health.** Within `healthSeconds` (default 300) the new daemon must start, see a majority,
   heartbeat with the new commit and pass its self-check: simulator preferences table, `axe`,
   `seiji-sim`, Mesh to every peer, S3, and a `seiji doctor` boot as the operator's check user.
   Then the node is active again.
6. **Failure.** The root updater puts the previous version back and restarts by itself, without
   the cluster. The coordinator pauses the rollout and logs why; `seiji cluster update resume` or
   `abort` goes on.

A single host without a cluster uses the same root updater: the daemon answers "yes" when it has
no lease and the hour is in the window.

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
same root helper rules. Which one comes first is open question 5.

## Implementation phases

Each phase ships on its own and keeps the single-host mode working.

| Phase | Builds | Done when |
|---|---|---|
| 0. Linux node for Android | Seiji builds and runs on Linux for the Android path; see [Linux nodes](#linux-nodes) | `seiji doctor --platform android` passes on the Android host |
| 1. Store transport | `Store` over a local SQLite file or rqlite HTTP; every multi-step write becomes one request; `end_lease` becomes a conditional update | the whole test suite passes on both backends (rqlite tests skip without `rqlited` on `PATH`) |
| 2. Nodes | `cluster` config, `nodes` table, heartbeat, capabilities, `seiji cluster nodes`, drain | two nodes list each other |
| 3. Placement and routing | admission per node, the node API with mTLS, lease tools forwarded to the home node, node hostnames in viewer and forward links | an agent on the shared hostname drives devices on two nodes |
| 4. Coordinator and failures | the coordinator row with terms, `worker_lost`, self-fencing of a cut-off node, the split reaper | killing a node ends only its leases; killing the coordinator ends none |
| 5. S3 | builds and run files in S3, retention of objects, Roles Anywhere for nodes outside AWS | a run's files download from a node that did not run it |
| 6. Cloudflare | Mesh profile, Gateway policies, the shared and per-node tunnels, Access hostnames, the runbook in [install.md](../install.md) | the cluster runs with no inbound port, and `seiji doctor --cluster` passes on every node |
| 7. Updates | signed release manifests and artifacts for macOS and Linux, the root updater, the rollout policy, health checks and rollback | a new release reaches every node, one at a time, with no lease ended; a broken release goes back on its own |

## Alternatives considered

- **One primary database (Postgres) with Seiji nodes around it.** Simpler code, but the database
  is a service of its own to run in a mixed AWS and office cluster, and it does not keep a replica
  on each node.
- **Raft inside Seiji (`openraft`).** No second process, but Seiji would own the log storage,
  snapshots, membership changes and their failure tests: the hardest code in the system.
- **dqlite.** Like rqlite, embedded, but Linux only: it cannot run on the Macs.
- **A coordinator that owns every device (thin workers).** A coordinator failover would lose the
  op locks and sessions of every lease, which is what kills devices on a restart today.
- **Every request through one tunnel connector and Mesh to the home node,** with no per-node
  hostnames. One fewer tunnel per node, but every frame of the viewer crosses two nodes.

## Open questions

1. **Where the witness runs** until there are three nodes that run devices: a small cloud VM, or an
   always-on machine in the office.
2. **S3 bucket and account** for builds and evidence, and whether the Mac minis use IAM Roles
   Anywhere.
3. **Labels agents may ask for.** Free labels, or a fixed list the operator publishes.
4. **Update policy defaults:** `auto` or `approve`, the window, and which node is the canary.
5. **Isolation on Linux:** `shared` first, or tenant accounts from the start.
