# Architecture

This document describes the components of Seiji, how a request flows through them, how a run records its evidence, how the viewer streams a screen, how the daemon runs commands as a tenant account, where Seiji stores state, and what happens at start and stop. [concepts.md](concepts.md) explains the behavior. [security.md](security.md) explains the trust boundaries.

## Contents

- [System context](#system-context)
- [Components](#components)
- [Deployment on one EC2 Mac](#deployment-on-one-ec2-mac)
- [Request path](#request-path)
- [Acquire sequence](#acquire-sequence)
- [Run sequence](#run-sequence)
- [Flow sequence](#flow-sequence)
- [Viewer sequence](#viewer-sequence)
- [Evidence data flow](#evidence-data-flow)
- [Builds and run files in storage](#builds-and-run-files-in-storage)
- [Backups of the store](#backups-of-the-store)
- [Privilege chain](#privilege-chain)
- [Process groups and killing](#process-groups-and-killing)
- [Nodes and the heartbeat](#nodes-and-the-heartbeat)
- [Data model](#data-model)
- [Startup recovery](#startup-recovery)
- [Graceful shutdown](#graceful-shutdown)
- [Design decisions](#design-decisions)

## System context

AI agents call Seiji as a remote MCP server over HTTPS. Seiji runs on one Mac. It creates simulators and emulators there. It drives iOS simulators with AXe and the native Xcode tools (`simctl`, `xcodebuild`, `xcresulttool`), and runs Maestro flows when Maestro is configured. People can watch and drive a lease's iOS simulator in the viewer, in a browser or in Tern. An admin manages users with the `seiji` CLI on the same host.

```mermaid
flowchart LR
  agents["AI agents<br/>(Claude Code, Cursor, Codex)"]
  admin["Admin<br/>(seiji CLI over SSH)"]
  people["People<br/>(browser, Tern)"]
  subgraph mac["One Mac"]
    proxy["TLS proxy"]
    serve["seiji serve"]
    db[("SQLite seiji.db<br/>(or rqlite)")]
    evidence[("dataDir/runs<br/>evidence")]
    tools["simctl, xcodebuild, axe,<br/>emulator, adb, maestro"]
  end
  web["https build URLs,<br/>Maestro cheat sheet"]

  agents -->|"MCP and evidence downloads<br/>over HTTPS, bearer token"| proxy --> serve
  people -->|"viewer link, then<br/>session cookie"| proxy
  admin -->|"user, usage, doctor"| db
  serve --> db
  serve --> evidence
  serve -->|"as the tenant account<br/>or the daemon account"| tools
  serve -->|"https GET"| web
```

## Components

| Component | Job | Code |
|---|---|---|
| HTTP server | An axum router. `GET /healthz` is open. `/mcp`, `POST /v1/apps`, `DELETE /v1/apps/{app_id}`, the evidence downloads (`GET /v1/runs/{run_id}/files/{*path}`, `/evidence.zip`, `/report.md`), `GET /v1/me`, the admin endpoints (`/v1/admin/…`: users, usage, nodes and models, leases, the viewer settings, trace, diagnosis and recordings), `POST /v1/leases/{lease_id}/viewer`, `GET /v1/leases/{lease_id}/screenshot.jpg` and the WebSocket `GET /v1/leases/{lease_id}/forward` sit behind the auth middleware. The admin endpoints also check `adminUsers` and return `403` for non-admin callers. The viewer routes (`/view/…`) check a session cookie instead. | `src/http.rs` |
| Auth middleware | Reads `Authorization: Bearer <token>`, looks up the SHA-256 of the token, refuses a missing, unknown or disabled token with `401`, and puts the user into the request as `AuthedUser`. | `src/http.rs` |
| MCP service | rmcp `StreamableHttpService` with `NeverSessionManager`, legacy session mode off and SSE responses with 15 s keepalive comments: every POST is handled on its own, the response starts as `text/event-stream` immediately and sends keepalive comments while the tool runs, so a TLS proxy never times out on idle reads. It checks the `Host` header against `listen.allowedHosts`. A factory builds one `SeijiMcp` for each request. | `src/http.rs`, `src/mcp.rs` |
| `SeijiMcp` | The 23 tools and the server instructions. Reads the caller from `AuthedUser` and turns each `Pool` result into a tool result. A lease tool is a `LeaseTool` (its name and typed arguments): `on_lease` resolves the lease and runs it here (`run_here`), or sends it to the lease's home node. Caches the Maestro cheat sheet for the process. | `src/mcp.rs` |
| Viewer | Viewer links, tickets and viewer sessions (in memory), the `/view/…` routes and the page's WebSocket, one shared `seiji-sim` helper per watched lease whose H.264 frames fan out to every viewer through a broadcast channel with per-viewer flow control, and input: touches, keys and buttons to the helper's persistent HID connection, text through AXe, under the lease's op lock. With `viewer.webrtc`, a page can also take the stream over SRTP and send input on a data channel (`str0m`, one UDP port per session, ICE-lite). The page (`index.html`, `viewer.js`, `viewer.css`) is embedded in the binary. | `src/viewer.rs`, `src/viewer/` |
| Screen helper | `seiji-sim`, a Swift tool built on the host: reads the simulator's framebuffer IOSurface, encodes H.264 with VideoToolbox, and sends touches, keys and buttons through one `SimDeviceLegacyHIDClient`. It speaks framed messages on stdout and JSON lines on stdin, and runs as the user's account through `Runner`. | `sim/` |
| Tunnel | `seiji forward`: admits a tunnel for the caller's `ready` lease (`forward.enabled`, `forward.maxPerLease`), listens on a new port on `127.0.0.1`, and carries each connection to it over the WebSocket in OPEN, DATA and CLOSE frames. Touches the lease every 60 s and closes with it. The client end dials only its one local port. | `src/forward.rs` |
| `Pool` | Admission (`admit_here`), acquire and release, lease operations under the op lock, budget, downloads, the reaper, recovery and shutdown. Holds the admission lock, the in-memory runtime of each lease (op lock, cancellation token, installed app), the model catalog as this node last read it with the models its host runs, and its peers (the node API client and the address that last answered for each node). | `src/pool.rs` |
| Placement and routing | `Pool::acquire` picks the home node of a new lease among the `nodes` rows and admits it there; `home_of` finds the home node of a lease (after `Pool::resolve`), `on_peer` sends a request on it there; `models` (`list_device_models`) sums the live nodes. The home node's side of the node API: `boot_for_peer` and `call_for_peer`. | `src/routing.rs` |
| Node | This host as a cluster node: the catalog types, `refresh_catalog` (reads the `models` table and, when it changed, asks `Devices::runnable_models`), the capabilities, and the heartbeat task that fills an empty catalog from the config and writes the node's `nodes` row. | `src/cluster.rs` |
| Admin operations | What `seiji user`, `seiji usage` and `seiji cluster` `nodes`, `drain`, `undrain`, `models`, `token`, `approve`, `remove` and `update` do, for both the CLI on the store's host and the admin API that `--remote` calls: the checks, the store calls, the messages, and the listings both print from. A refusal is an `AdminError` that names its HTTP status. | `src/admin.rs` |
| Node API | With `cluster.nodeApi`: `/node/v1/…` between nodes, on its own listener. `tokio-rustls` TLS 1.3 with a required client certificate, chained to the cluster root (`WebPkiClientVerifier`) and checked against the deny list at every handshake; each handshake runs on its own task, and the verified connections feed `axum::serve` through a listener whose address is the peer (`ConnectInfo<Peer>`: node id and serial from the certificate). A middleware refuses a request without `Seiji-Node-Api: 1` with `400` and puts the header on every response. The server's certificate comes from `ServerIdentity`, which reads `certFile` and `keyFile` again when they change, so a renewed certificate needs no restart. Routes: `GET /node/v1/ping` → `{node, version, peer, time}` (`time`: the answering node's clock, for `seiji doctor --cluster`); `POST /node/v1/renew`, `POST /node/v1/admission` and `POST /node/v1/store-cert` (in `src/join.rs`; the last two sign a store certificate only for an admitted caller, read at each request); `POST /node/v1/leases/{id}/boot` (`BootRequest`) and `POST /node/v1/leases/{id}/call` (`LeaseCall`: a user id and a `LeaseOp`), behind `admitted_peer` (an `active` or `draining` caller whose serial is not revoked), each answered with `200` and an `Answer` (`{"ok": …}` or `{"err": {"message", "node_refused"}}`), and run on a task of their own so they finish when the caller goes away. `node_api::Client` is the other end: one `reqwest` client per peer with the node's certificate, only the root trusted, and `PeerVerifier` checking that the peer's certificate names the node meant and is not revoked; the header on every request. `Peers::post` dials a node's addresses in `dial_order`, with a client made again after a renewal or a revocation. | `src/node_api.rs` |
| Enrollment | With `cluster.enrollment` (the cluster's first node): `POST /node/v1/enroll` on a listener of its own, TLS 1.3 without client certificates, showing the node's certificate and then the root, at most 16 requests at once for 30 s each. At start it records the node's own certificate in `node_certs` (`Store::record_cert`). A join token, checked with one read first, buys a node certificate in one store request (`Store::enroll`), for hosts no other node has, and, for a node that joins `active`, a store certificate. `join::enroll` is the client that a joining host runs: it pins the root's SHA-256 and the control node's id (`PinnedRoot`), and makes a store key next to the node key. `join::start_renewal` renews this node's certificate when less than 10 days are left, and its store certificate when fewer than 4 days are left (`renew_store_if_due`, also run by `serve` before the store opens; `ca::check_store_cert` before it is written), then makes the store's rqlite client read its files again (`Store::reload_identity`); a signer keeps `admitted.json` for when the store does not answer, and `offline_store_cert` is `seiji cluster store-cert`. `join::finish_key_swap` completes a renewal a crash cut short. | `src/join.rs` |
| Cluster CA | `seiji cluster ca init` (root, enrollment CA and store CA, `rcgen`), and the functions enrollment builds on: `node_request` (key pair and certificate request), `request_for` (a request for an existing key), `sign_node` (a node certificate from the enrollment CA), `sign_store` (a store certificate from the store CA, the only issuer `rqlited` trusts, 7 days by default), `check_store_cert` and `peer_identity` (node id and serial of a verified certificate). | `src/ca.rs` |
| Host | The root commands of a node: `init` (`seiji cluster init`), `join` (`seiji node join`), `leave` (`seiji node leave`), and `doctor_cluster` (`seiji doctor --cluster`). They write the node's files, the config's `cluster` and `store` sections and `rqlited`'s plan (`RqlitePlan`), and leave the host's side to `HostOps`: services, tenant accounts, address discovery, and `seiji` children as the daemon account for what needs the store. `SystemOps` is the real host (launchd or systemd); the tests have a fake. | `src/host.rs` |
| Runs | The `Pool` methods for runs: `record` and `record_locked` (quota, run dirs, captures, engine, crash collection, failure screenshot, copy, manifest), then the upload to storage in `publish_run`, the engines `actions`, `flow` and `xctest`, the device tools (`device_op`, `logs`), and `list_runs`, `run_manifest`, `run_file`, `open_run_file`, `read_run_file`, `evidence_zip`, `run_url`, which read a finished run from this node's disk or from storage. | `src/runs.rs` |
| Actions | The `run_actions` step model: the `Action` enum and its arguments, `Selector`, validation limits, `execute` (the step loop), `render_tree` (the one-line-per-node tree of `inspect_screen` and failure trees) and `redacted`. | `src/actions.rs` |
| iOS commands | Pure builders of `simctl` and AXe command lines, `parse_axe` (the AXe JSON envelope), and the shell scripts `INSTALL_SCRIPT`, `XCTEST_SCRIPT` and `CRASHES_SCRIPT`. `valid_test_id` checks XCTest filters. | `src/ios.rs` |
| Simulator preferences table | `share` creates the POSIX shared memory object `apple.sim.cfprefs.user.daemonv` with mode `0666`, or reports who can write it. `seiji serve` calls it at startup when iOS is configured, before any simulator; `seiji doctor` checks it for the user's account. | `src/simprefs.rs` |
| Evidence | The run dir layout, `copy_out` (tenant files into the daemon dir), the `Manifest` (schema `seiji.run.v1`), SHA-256s, `markdown`, the `maestro_steps` and `xctest_steps` parsers, `preview_jpeg` and `zip`. | `src/evidence.rs` |
| Storage | With `storage`: the bucket's keys (`app_key`, `run_prefix`), streaming uploads (`put_file`, tried 3 times), reads of a whole object or its tail (`get`), downloads into a file, deletes that take a missing object as done, all as SigV4-signed URLs (`rusty-s3`) over `reqwest`; and the AWS credentials chain (`credentials.rs`). | `src/storage.rs`, `src/storage/credentials.rs` |
| `Store` | Users, leases (the usage ledger), builds, runs, nodes, the model catalog and the deny list, on one of two backends that run the same statements ([Store backends](#store-backends)). Async methods that send every statement through two internal calls, `query` and `execute` (optionally one transaction). Each logical change is one `execute` request; conditions are named `CHECK` assertions that abort it, and the store maps a failed one to the user-facing error. | `src/store.rs` |
| `Runner` | Runs every host command as the right account: directly (`shared`) or through `sudo -n seiji exec-as` (`os_user`). Each command leads its own process group. Enforces timeouts and cancellation, and caps captured output at 32 MiB for each stream. `run_to_file` streams a command's stdout into a daemon file up to a byte cap. `interrupt` stops a group with SIGINT (for `recordVideo`). `run_host` runs a fixed host probe (`simctl list`, `xcodebuild -version`) as the daemon account in either mode; never a user's device command. | `src/exec.rs` |
| `HostDevices` | The `Devices` trait on the host: `simctl` for iOS, `emulator` and `adb` for Android, screenshots (JPEG through `src/jpeg.rs`), app install (returns `InstalledApp`), orphan cleanup. `create` takes the model's spec from the catalog. `runnable_models` says which catalog models the host runs (`simctl list -j devicetypes` and `runtimes`; the AVD's `.ini` under `android.avdHome` and `/dev/kvm` on Linux), `host_facts` reads the OS, the architecture and the Xcode and AXe versions. For iOS also `ui` and `describe_ui` (AXe), `save_screenshot`, `start_capture` and `stop_capture` (video and log), `device_op`, `run_xctest` and `collect_crashes`; on Android these fail with "... supports iOS simulators only for now". Keeps the emulator and capture processes. | `src/devices.rs` |
| `Maestro` | Builds `maestro --device <id> --driver-host-port <port> test` and `hierarchy` calls. Optional: only with `maestro` in the config. | `src/maestro.rs` |
| Root helpers | `seiji exec-as`, `seiji exec-drop`, `seiji kill-as`: hidden subcommands that run as root through sudo and never read the config. `seiji tenant provision` creates tenant accounts; an admin runs it with sudo. | `src/tenant.rs`, `src/main.rs` |
| CLI | `serve`, `user`, `usage`, `tenant provision`, `doctor`, `cluster` (`import`, `nodes`, `status`, `drain`, `undrain`, `models`, `ca init`, `update`), `release`, the root `updater`, and the client commands `login`, `logout`, `token print`, `update` and `forward`. See [cli.md](cli.md). | `src/main.rs` |
| Client | `seiji login`, `seiji logout`, `seiji token print`, `seiji update` and `seiji forward` on a developer's Mac: checks a token with `GET /v1/me`, keeps it in the macOS login keychain, and hands it to the Tern plugin. `seiji update` brings the CLI and the plugin to the commit `GET /v1/me` reports. `seiji forward` picks the lease with `budget_status`, opens the tunnel, and points the app at it with `open_url`, or `configure_device` and `launch_app`. | `src/client.rs` |
| Release manifest | `release-manifest.json` of a release and its minisign signature: `verify` checks the signature against a pinned public key, then the version, commit and SHA-256 fields. `seiji release verify` runs it ([security.md](security.md#release-signing)). | `src/release.rs` |
| Root updater | `seiji updater`, a root job of launchd or systemd: reads only its root-owned `updater.json`, checks the signed release, asks the daemon on `<dataDir>/run/update.sock` whether it may restart now for that release, installs by rename, restarts the daemon, checks its health and rolls back ([security.md](security.md#the-root-updater)). | `src/updater.rs` |
| Rollout | The daemon's side of the updater's question in a cluster: the first node that is asked about a release inserts its `rollout` row with the order of the nodes; a node takes its turn in one conditional write, drains, and may restart once it has no lease. The rollout job on every node (every 15 s, with the lost-node job) marks the node in turn healthy once its heartbeat reports the release's commit, passes the turn on after a canary's soak, and pauses a turn held too long or a node back on the old commit ([concepts.md](concepts.md#rollouts)). | `src/rollout.rs` |
| Tern plugin | A Tern panel with your budget, devices and runs. It opens a device's viewer in Tern's browser beside the panel, boots and releases devices, reads the credential with `seiji token print --json`, and runs `seiji update` when it opens and hourly. See [tern.md](tern.md). | `tern-plugin/` |

## Deployment on one EC2 Mac

The target host is an AWS EC2 `mac-m4max.metal` dedicated host. A TLS proxy terminates HTTPS. launchd runs `seiji serve` as the daemon account `seiji` (`deploy/dev.seiji.daemon.plist`). sudoers lets `seiji` run only `exec-as` and `kill-as` as root (`deploy/sudoers.seiji`). launchd can also run the root updater, as root (`deploy/dev.seiji.updater.plist`).

```mermaid
flowchart TB
  agents["AI agents"]
  subgraph host["EC2 Mac (mac-m4max.metal)"]
    proxy["TLS proxy<br/>(Caddy, nginx)"]
    subgraph daemonzone["daemon account: seiji"]
      serve["seiji serve<br/>listen.host:listen.port"]
      data[("dataDir<br/>seiji.db, apps, runs, run")]
    end
    subgraph rootzone["root (through sudo -n)"]
      execas["seiji exec-as"]
      launchctl["launchctl asuser uid"]
      execdrop["seiji exec-drop"]
      killas["seiji kill-as"]
    end
    subgraph alice["tenant account: seiji-alice"]
      csa["CoreSimulatorService<br/>(alice's launchd domain)"]
      pa["simctl, axe, xcodebuild,<br/>maestro, emulator, adb client"]
      sima["alice's simulators"]
    end
    subgraph bob["tenant account: seiji-bob"]
      csb["CoreSimulatorService<br/>(bob's launchd domain)"]
      pb["simctl, axe, xcodebuild,<br/>maestro, emulator, adb client"]
      simb["bob's simulators"]
    end
    adb["adb server, port 5037<br/>(shared by all emulators)"]
  end

  agents -->|"HTTPS"| proxy -->|"HTTP"| serve
  serve --> data
  serve -->|"sudo -n"| execas --> launchctl --> execdrop
  serve -->|"sudo -n"| killas
  execdrop -->|"setuid seiji-alice"| pa
  execdrop -->|"setuid seiji-bob"| pb
  pa --> csa --> sima
  pb --> csb --> simb
  pa --> adb
  pb --> adb
```

- Each tenant account has its own CoreSimulatorService in its own launchd domain, so each tenant account has its own simulator device set.
- All Android emulators share one adb server on port 5037, because Maestro hardcodes that port. See [security.md](security.md#android-and-the-shared-adb-server).
- With `isolation.mode: "shared"`, the root zone and the tenant accounts are absent. Every command runs as `seiji` in one device set.

> **Warning:** The `os_user` path (simctl for a tenant account through `launchctl asuser`, never logged in to the GUI) has not been tested on a real host. `seiji doctor <user>` is the check, and `isolation.mode: "shared"` is the fallback. Android on EC2 Mac (Hypervisor.framework on bare metal) is not verified either.

## Request path

1. The agent sends `POST /mcp` with a JSON-RPC body and `Authorization: Bearer sj_...`.
2. The auth middleware hashes the token, finds the user, and refuses a disabled user. A refusal is HTTP `401` with "missing, invalid or disabled bearer token". The MCP layer never sees it.
3. The MCP service checks the `Host` header against `listen.allowedHosts`.
4. The factory builds a `SeijiMcp` for this request. The tool reads the user from the request extensions.
5. The tool calls `Pool`. A `Pool` error becomes a tool result with `isError: true` and the error chain as text.
6. The response is an SSE stream (`Content-Type: text/event-stream`). The server sends the HTTP headers at once and sends keepalive comments every 15 s while the tool runs, so a TLS proxy whose idle read timeout is above 15 s never cuts the connection. The tool result arrives as a `data:` event with the JSON-RPC message. A tool call keeps the HTTP request open until it ends: up to `evidence.maxRunSeconds` (default 1800) plus the evidence collection for `run_actions`, `xctest.timeoutSeconds` (default 3600) for `run_xctest`, `maestro.flowTimeoutSeconds` (default 600) for `run_flow`, and up to the boot timeout for `acquire_device`. The proxy needs only an idle timeout above 15 s; the absolute operation timeout does not matter.

`POST /v1/apps` and the `GET /v1/runs/{run_id}/...` downloads take steps 1 and 2, then stream the body. [mcp.md](mcp.md) gives the interface.

`GET /v1/leases/{lease_id}/forward` takes steps 1 and 2, then upgrades to a WebSocket that stays open as a tunnel for `seiji forward`. It takes no op lock. In a cluster, a lease of another node gets `307` to the same path on that node's `publicUrl` instead. [apps.md](apps.md#how-the-tunnel-works) shows how the tunnel carries a connection, and [security.md](security.md#tunnels-seiji-forward) what it can reach.

### Routing a request to its lease

In a cluster, a lease's device, op lock, runtime, viewer sessions and tunnels live only on its home node (`leases.node_id`). The receiving node resolves the lease with `Pool::resolve` (the owner check), and `Pool::home_of` reads the home node's `nodes` row when it is another node. Then:

| Request | Runs |
|---|---|
| A lease tool (`install_app`, the device tools, `inspect_screen`, `take_screenshot`, `run_actions`, `run_xctest`, `run_flow`, `release_device`, `share_screen`) | As `LeaseOp::Tool` with the `LeaseTool` and its `lease_id` set, on the home node, which reads the user again, checks that the lease is its own, and runs `SeijiMcp::run_here`. The tool result comes back as it is. |
| `POST /v1/leases/{id}/viewer`, `POST /v1/admin/leases/{id}/viewer` | As `LeaseOp::Viewer` or `LeaseOp::AdminViewer` (the admin as the user, checked on both nodes). The home node makes the ticket and the link on its own `publicUrl` (`Config::node_public_url`), so the `/view/…` routes run there. |
| `GET /v1/leases/{id}/screenshot.jpg` | As `LeaseOp::Screenshot`; the JPEG comes back in base64. |
| `GET /v1/leases/{id}/forward` | `307` to the home node's `publicUrl`; `seiji forward` follows it. |
| `acquire_device` | [Placement](concepts.md#placement-and-the-home-node), then `POST /node/v1/leases/{id}/boot` on the home node. |
| `budget_status`, `list_device_models`, runs, uploads, admin endpoints | On the receiving node, from the store. With `storage`, builds and the files of ended runs are in the bucket, so any node installs a build or serves a run ([Builds and run files in storage](#builds-and-run-files-in-storage)); without it, or before an upload went through, they are on the disk of the node that received or ran them, and another node refuses them. |

The receiving node holds the agent's request open while it waits; its SSE keepalives go on. A call has a timeout of the user's `maxLeaseMinutes` plus a minute, a boot the home node's published `boot_timeout_seconds` for the platform (its `ios.bootTimeoutSeconds` or `android.bootTimeoutSeconds`) plus 5 minutes for the create and the admission. Without a `cluster` section, `home_of` answers "here" at once and nothing reads `nodes`.

An answer that does not arrive leaves no billed lease behind, from either end:

- **The asking node got no answer** (`PeerError { sent: true }`): `Store::end_unanswered_boot` ends the lease unbilled as `boot_failed`, or, when the home node's admission has not reached the store yet, inserts that ended row first, so the later admission fails on the lease id and nothing boots.
- **The home node could not answer** (the asking node closed the connection, for example in a crash): the `boot` handler holds the boot task in a guard (`UnansweredBoot`). When axum drops the handler before it has the result, the guard waits for the boot and ends a lease it made unbilled as `boot_failed`, deleting the device (`Pool::end_unanswered`).
- **The boot finds its lease ended by another node**: `admit_here` deletes the device it made, after a successful boot (it reads the lease after `mark_ready`) and after a failed one alike. This is the one place a caller deletes a device whose `end_lease` it did not win: a release that waited for the boot returns without a delete, and the other node never knew the device.

What stays open for C9: an answer the home node wrote into a connection whose loss it did not see.

`Peers::post` tries the home node's `advertise` addresses: the one that answered last first, then in `dial_order`. When both nodes have a `site` label, a node of the same site is dialed on its site-local addresses first (private and link-local IPs, `.local` and `.lan` names), a node of another site on them last; the node's own order holds within each group. It goes to the next address only when an address takes no connection (TLS included: the node's certificate must name the host dialed), so a request that reached the node is never sent twice. A boot that reached no address is a node refusal, and placement tries the next node. A boot whose answer was lost ends the lease unbilled (`boot_failed`); the home node's `admit_here`, which reads the lease after `mark_ready`, deletes the device when it finds the lease ended.

The admin endpoints (`GET /v1/admin/users`, `PUT /v1/admin/users/{id}/limits`, `GET /v1/admin/leases`, `POST /v1/admin/leases/{lease_id}/viewer`, `GET` and `PUT /v1/admin/viewer`, `GET /v1/admin/viewer/trace`) take steps 1 and 2, then check that the caller's name is in `adminUsers` (from the config, not the database). A non-admin caller gets `403`. Admission reads the limits in its own store request, so an `acquire_device` that starts after the limits PUT sees the new limits. The admin viewer link is the one lease lookup that skips the owner check (`Pool::admin_lease`). The viewer settings live in memory (`Viewers::settings`), start from `seiji.json` and go back to it at a restart. [mcp.md](mcp.md#get-v1adminusers) gives the interface.

## Acquire sequence

```mermaid
sequenceDiagram
  participant A as Agent
  participant M as SeijiMcp
  participant P as Pool
  participant S as Store
  participant D as HostDevices
  participant R as Runner

  A->>M: tools/call acquire_device(platform, model)
  M->>P: acquire(user, platform, model)
  P->>P: resolve the model in this node's offered catalog, resolve the user's account
  P->>P: lock admission
  P->>S: active_leases_on(this node)
  P->>P: pick ports
  P->>P: take op lock, register lease runtime
  P->>S: admit(lease): assert user, budget, concurrency, node not draining, capacity on this node, console port, then insert (status booting)
  P->>P: unlock admission
  P->>D: create(ctx)
  D->>R: mkdir -p lease dir
  D->>R: simctl create seiji-LEASE, or spawn emulator
  D-->>P: device id
  P->>S: set_device_id
  P->>D: boot(ctx, cancel)
  D->>R: simctl bootstatus -b, or poll getprop sys.boot_completed
  alt booted and not cancelled
    P->>S: mark_ready(device id, last_activity_at now)
    P-->>M: LeaseView
    M-->>A: lease JSON (status ready)
  else released while booting
    P->>S: end_lease(release reason, billable 1)
    P->>D: destroy(ctx)
    M-->>A: isError, the lease was released while the device booted
  else create or boot failed
    P->>S: end_lease(boot_failed, billable 0)
    P->>D: destroy(ctx)
    M-->>A: isError, device failed to start (not billed)
  end
```

- `Store::admit` is one store request in one transaction. Named `CHECK` assertions on a temporary table check the user, the budget, the concurrency, that the lease's node is not draining, and the node's capacity, then the request inserts the lease; a failed assertion rolls back the request, and the store turns its name into the error message. A refused admission removes the runtime again. The admission lock covers only port selection, the runtime insert and the request, so two admissions in one process never pick the same port; partial unique indexes on the active leases' ports of each node guard the rest. Create and boot run under the lease's op lock, so a slow boot blocks no other user.
- The op lock is taken, and the runtime registered, before `admit` makes the lease visible. A release or the reaper that finds the lease during the boot records its reason in the lease runtime, cancels the boot, and waits for the op lock. `acquire` then ends the lease with that reason and deletes the device. No release can end the lease before its device exists.
- `set_device_id` runs before the boot, so a crash during the boot still leaves the device id for [recovery](#startup-recovery).
- `mark_ready` changes only a `booting` lease. It sets `last_activity_at`, so the idle clock starts at ready.

## Run sequence

All three run tools go through `Pool::record`. This is `run_actions`; the [flow sequence](#flow-sequence) shows what differs for `run_flow`.

```mermaid
sequenceDiagram
  participant A as Agent
  participant P as Pool (runs.rs)
  participant S as Store
  participant D as HostDevices
  participant X as AXe and simctl
  participant E as evidence.rs
  participant R as Runner

  A->>P: run_actions(lease_id, actions, options)
  P->>P: validate every action, redact secret text for the manifest
  P->>P: lock evidence_gate, read the budgets reserved in evidence_reserved
  P->>S: evidence_bytes(user): kept plus reserved below evidence.maxBytesPerUser
  P->>P: reserve the run byte budget in evidence_reserved, unlock evidence_gate
  P->>P: resolve own ready lease, lock op lock, record activity
  P->>P: mkdir dataDir/runs/USER/RUN/steps (daemon account)
  P->>R: mkdir -p RUN/steps, create RUN/.started (tenant dir, as tenant)
  P->>S: insert_run(status running)
  P->>D: start_capture(Video)
  D->>X: simctl io UDID recordVideo to tenant RUN/video.mp4
  P->>D: start_capture(Log)
  D->>X: simctl spawn UDID log stream, stdout to daemon app.log
  loop each step, until a failure, a release or evidence.maxRunSeconds
    P->>D: ui, describe_ui or device_op
    D->>X: axe --output json ... --udid=UDID, or simctl
    X-->>P: result, or the AXe error code
    P->>D: save_screenshot to tenant steps/NNN-ACTION.png or -failure.png
    opt the step failed
      P->>D: describe_ui, rendered to daemon steps/NNN-ACTION-tree.txt
    end
  end
  P->>D: stop_capture(video): SIGINT, 30 s to finish the movie
  P->>D: stop_capture(log): SIGTERM
  P->>D: collect_crashes(executable): CRASHES_SCRIPT as tenant
  opt status failed or error
    P->>D: screenshot (JPEG for the tool result)
  end
  alt recording works
    P->>E: copy_out(tenant RUN, daemon RUN, byte budget)
    E->>R: find RUN -type f -print0 (as tenant)
    E->>R: cat FILE into the cleaned daemon path, capped, never over an existing file (as tenant)
    P->>R: rm -rf tenant RUN (as tenant)
    P->>E: hash_tree, write_manifest, sha256 of manifest.json
    P->>S: finish_run(status, ended_at, bytes, verdict)
  else copy, hash or manifest fails
    P->>E: close_run_with_error: error manifest of the files that exist
    P->>S: finish_run(error, ended_at, bytes, verdict)
  end
  P->>P: record activity, then unlock op lock
  P->>P: release the reserved budget
  P-->>A: summary, manifest_sha256, JPEG if failed or error, or the recording error
```

- The validation and the quota check run before the op lock. A refused call creates no run. The check counts the bytes of the user's finished runs plus the budgets that the user's running runs reserved (`Pool.evidence_reserved`), so parallel runs cannot overshoot the quota together. Reservations happen one at a time under `Pool.evidence_gate`, which reads the reservations before the stored bytes: a run writes its bytes before it returns its reservation, so a run that ends during the check counts once or twice, never zero times. The reservation is returned when the run ends, however it ends.
- A failure while recording the evidence closes the run with `close_run_with_error`: an `error` manifest with the warning "recording the run failed" and `finish_run`. The tool fails with `run <run id> failed while recording its evidence: ...`. No run stays `running`.
- Every step of the run, from the tenant dir to `finish_run`, happens under the op lock. No other operation reaches the device in between.
- Each AXe command has the timeout `axe.stepTimeoutSeconds`. A `type` step writes its text to a daemon-owned file in `<dataDir>/run/` and passes it as stdin to `axe type --stdin`. The file is deleted after the step.
- A release cancels the step loop, but not the evidence collection. Stopping the captures, crash collection, `copy_out` and the manifest use their own timeouts (each copy at most 900 s), so a cancelled run still ends with a manifest.
- `run_xctest` replaces the step loop with `XCTEST_SCRIPT` as the tenant: copy the build in, unpack it, find the `.xctestrun`, run `xcodebuild test-without-building -xctestrun <file> -destination "platform=iOS Simulator,id=<udid>" -resultBundlePath <out>/result.xcresult`, then `xcresulttool get test-results summary` and `tests`, `xcresulttool export attachments`, and zip the result bundle with `ditto`. Its timeout is `xctest.timeoutSeconds`.
- After the copy, `maestro_steps` and `xctest_steps` read the step records from the daemon's copy, never from the tenant's files in place.

## Flow sequence

```mermaid
sequenceDiagram
  participant A as Agent
  participant P as Pool (runs.rs)
  participant Ma as Maestro
  participant R as Runner
  participant D as HostDevices

  A->>P: run_flow(lease_id, yaml, env, options)
  P->>P: check that maestro is configured and that env keys match A-Za-z0-9_ (at most 128)
  P->>P: write yaml to dataDir/run/UUID.yaml (daemon account)
  P->>P: record: quota, op lock, run dirs, insert_run, captures (iOS only)
  P->>Ma: run_flow(ctx, driver port, flow file, env, tenant RUN)
  Ma->>R: sh mkdir RUN/maestro and cat to RUN/flow.yaml, stdin from the temp file (as tenant)
  Ma->>R: maestro --device ID --driver-host-port PORT test ... RUN/flow.yaml (cwd lease dir)
  R-->>Ma: exit code, stdout, stderr
  P->>P: write the output to daemon maestro/output.txt
  P->>P: stop captures, collect crashes (as in the run sequence)
  alt flow failed and lease not cancelled
    P->>D: screenshot(ctx)
  end
  P->>P: copy_out, manifest, finish_run (as in the run sequence)
  P->>P: delete the temp yaml
  P-->>A: run summary, JPEG unless passed
```

The Maestro command is:

```sh
maestro --device <device id> --driver-host-port <driver port> test --no-ansi \
  --format junit --output <run dir>/maestro/report.xml \
  --debug-output <run dir>/maestro/debug --flatten-debug-output \
  --test-output-dir <run dir>/maestro/output \
  -e KEY=VALUE ... <run dir>/flow.yaml
```

- The tenant's run dir is `<lease dir>/runs/<run id>`. `copy_out` copies it into the evidence and then deletes it.
- The environment adds `MAESTRO_CLI_NO_ANALYTICS=1`, `MAESTRO_CLI_ANALYSIS_NOTIFICATION_DISABLED=true`, `MAESTRO_DISABLE_UPDATE_CHECK=true`, and `JAVA_HOME` (from `maestro.javaHome`) and `ANDROID_HOME` (from `android.sdkRoot`) when they are set.
- The timeout is `maestro.flowTimeoutSeconds`. On a timeout, the Runner kills the process group and the verdict is "the flow timed out (maestro.flowTimeoutSeconds)".
- `inspect_screen` on Android runs `maestro --device <id> --driver-host-port <port> hierarchy --no-ansi --compact` with a 120 s timeout. On iOS it runs `axe --output json describe-ui --udid=<udid>` and renders the tree with `render_tree`.
- Screenshots for the agent: `simctl io <udid> screenshot --type=png` or `adb -s <serial> exec-out screencap -p` into the lease dir. Seiji reads the PNG back with `cat` as the account, deletes it, and makes the JPEG in its own process (`src/jpeg.rs`, the `image` crate): it shrinks the image to fit in 2000 px on the longest side and encodes it at quality 85. Screenshots in a run stay full-resolution PNGs.

## Viewer sequence

The viewer works on iOS leases only. Every viewer request resolves its session first (see [security.md](security.md#the-viewer)).

```mermaid
sequenceDiagram
  participant U as Person (browser or Tern)
  participant A as Agent or Tern plugin
  participant H as http.rs
  participant V as viewer.rs (Pool)
  participant R as Runner
  participant X as seiji-sim

  A->>H: share_screen, or POST /v1/leases/LEASE/viewer (bearer)
  H->>V: create_viewer(user, lease, control)
  V-->>A: url /view/open/TICKET, expires_in 60
  A-->>U: the viewer link
  U->>V: GET /view/open/TICKET
  V->>V: remove the ticket, make a session, keep SHA-256 of its secret
  V-->>U: 303 to /view/s/SID/, Set-Cookie seiji_view (Path=/view/s/SID)
  U->>V: GET /view/s/SID/ and /info (cookie)
  U->>V: GET /view/s/SID/ws (cookie, Origin of this host)
  alt first viewer of the lease
    V->>R: seiji-sim session --udid UDID --fps --scale --bitrate (as the user's account)
    R->>X: start, stdin and stdout piped
  end
  X-->>V: format (codec, size, avcC)
  V-->>U: format, to every viewer of the lease
  loop each frame
    X-->>V: H.264 sample (AVCC), keyframe flag, capture time
    V-->>U: binary frame, unless this viewer is congested
    U-->>V: ack seq
  end
  U->>V: touch down (x, y)
  V->>V: wait up to 1 s for the op lock, else busy; hold it until touch up
  V->>X: one JSON line on stdin per touch, key or button
  U->>V: touch move, touch up
  V->>X: move, up; release the op lock
```

- One helper process serves every viewer of a lease. A tokio broadcast channel carries each format and frame, built once, to every viewer. The encoder makes one reference frame and two temporal layers, so every other frame is one nothing refers to (`nal_ref_idc` 0, `unreferenced`). A viewer's lag is judged from the frame its decoder needs before it outputs the oldest unacknowledged one (`Flow::hold`, which the page measures). A viewer lagging more than its base round trip plus 100 ms skips those frames, which costs no keyframe. One that falls behind the channel, or past base plus 200 ms, skips every frame until it catches up and resumes at a keyframe. Congestion also cuts the shared bitrate (see [mcp.md](mcp.md#the-stream)).
- The helper's output is untrusted (it runs as the tenant): Seiji checks the framing, a message is at most 4 MiB, and a `format` must have an `avc1.` codec, sizes of 2–8192 and a base64 record. The shared buffer keeps at most 32 messages, so one watched lease holds at most 128 MiB of video.
- The stream starts with the first viewer and stops when the last one leaves or the lease ends: its cancellation token is a child of the lease's. If the helper exits while someone watches, Seiji starts it again after 1 s.
- Seiji touches the lease when the stream starts, every 60 s while it runs and when the last viewer leaves, so a watched device is not released as idle, however short each look. Every 30 s, Seiji logs a structured line with the stream's fps, kbit/s, bitrate and viewer count, and for each viewer a `viewer pipeline` line that splits its frames' age and its input into stages: encode, helper → server, in server, network, decode; and for input, upload, in server (its lock and pacing parts), screen reacts, input → shown, and text (`src/viewer/pipeline.rs`, [mcp.md](mcp.md#where-the-time-goes)). Each frame carries its capture, encode and receipt times for that, and each timed input gets an `applied` message with when the daemon read it and the helper had it. While an admin has the viewer trace on, the session loop, the input task and the page's `trace` reports also write each event as a JSON line (`src/viewer/trace.rs`, [mcp.md](mcp.md#the-viewer-trace)); with it off, nothing is built.
- Input takes the lease's op lock like a tool call, so it never interleaves with a run; a gesture holds it from touch down to touch up. Each viewer's input runs in order in its own task, apart from the video, so a slow input never stalls the picture. A reader task takes the page's messages apart from the writes, so input reaches the device while a frame still waits on a slow link. Moves and lifts with the page's `ts` keep the gesture's own spacing, up to `viewer.paceMaxMs` (80 ms; an admin can change it while Seiji runs) ([mcp.md](mcp.md#gesture-timing)). Touches, keys and buttons go to the helper's persistent HID connection; text goes through AXe (`type`, and `paste`: `axe clipboard copy` and then Cmd+V through the helper). Before AXe types, Seiji waits until the helper has the inputs sent before.
- With `viewer.webrtc.enabled`, the page sends a WebRTC offer on its WebSocket. The reader answers it from `src/viewer/rtc.rs`: one `str0m` instance and one UDP port per session, driven by a tokio task that subscribes to the same broadcast channel. It turns each AVCC frame into Annex B (with the SPS and PPS before keyframes), sends it with the capture time as RTP time and a playout delay of 0, and holds the shared bitrate under 85 % of the bandwidth estimate (`Hub::cap`; the lowest estimate wins). Input on the `input` data channel joins the WebSocket's input queue. Once the page plays the WebRTC video it sends `video_via rtc`, and its WebSocket stops carrying frames; `video_via ws` brings them back at a keyframe.
- A controller can pick a quality preset (`smooth`, `balanced`, `sharp`) that changes the helper's fps, scale and bitrate without a restart. The preset applies to the shared stream for all viewers. `GET /view/s/{sid}/stats` and a toggleable overlay in the page show stream stats (fps, bitrate, resolution, codec, transport, round trip, jitter, frame age).
- Tickets and sessions live in memory. The reaper prunes expired ones every 15 s.

## Evidence data flow

A run has two directories with the same relative layout. The device tools write as the tenant account into the **tenant run dir** in the lease dir. Seiji writes its own files into the **daemon run dir** and, at the end, copies the tenant's files over.

```mermaid
flowchart LR
  subgraph tenant["tenant account: lease dir"]
    tools["simctl, axe, xcodebuild,<br/>maestro, CRASHES_SCRIPT"]
    tdir["leases/LEASE/runs/RUN/<br/>.started, video.mp4, steps/*.png,<br/>crashes/, xctest/, maestro/, flow.yaml"]
    logs["simctl spawn log stream"]
  end
  subgraph daemon["daemon account seiji: dataDir"]
    ddir["runs/USER_ID/RUN/<br/>app.log, steps/*-tree.txt, steps/*.json,<br/>maestro/output.txt, xctest/output-tail.txt"]
    manifest["manifest.json<br/>SHA-256 of every file"]
    db[("seiji.db<br/>runs row")]
  end
  http["GET /v1/runs/RUN/...<br/>get_run_artifact"]

  tools -->|"write as tenant"| tdir
  logs -->|"stdout into a file<br/>that the daemon opened"| ddir
  tdir -->|"find, then cat as tenant:<br/>cleaned paths, byte budget"| ddir
  ddir -->|"hash_tree"| manifest
  manifest -->|"finish_run: status, bytes"| db
  ddir -->|"listed files only,<br/>owner only"| http
```

| Step | Detail |
|---|---|
| List | `/usr/bin/find <tenant run dir> -type f -print0`, as the tenant account, 60 s. Symlinks are not regular files, so `find` does not list them. A failed listing is a warning, not an error. |
| Clean | Each relative path is cleaned component by component: every character outside `[A-Za-z0-9._-]` becomes `_`, a component keeps at most 128 characters, and leading dots are removed. A path with an empty, `.` or `..` component, a component that is empty after cleaning, or more than 8 components is skipped with a warning ("skipped a file with an unusable name: ..."). A name that is not UTF-8 is skipped. `.started` is skipped. |
| Keep | A cleaned path that already exists in the daemon run dir is not copied: Seiji's own files (`app.log`, failure trees, outputs) and an earlier tenant name that cleans to the same path keep their place. The warning is `skipped "<rel>": <clean> already exists in the evidence`. |
| Budget | Each file may use the rest of the run byte budget. A file that does not fit is removed and listed in `dropped`. |
| Copy | `Runner::run_to_file` runs `/bin/cat <file>` as the tenant account and streams its stdout into the daemon path, up to the rest of the budget, with a 900 s timeout. A tenant path is only ever opened with the tenant account's rights. |
| Clean up | `/bin/rm -rf <tenant run dir>` as the tenant account. |
| Hash | `hash_tree` lists every regular file of the daemon run dir except `manifest.json`, with its size and SHA-256, sorted by path. `write_manifest` writes a temporary file and renames it to `manifest.json`. |

Under `shared`, the tenant run dir is in `<dataDir>/tenants/<user>/leases/<lease id>/runs/<run id>` and every step runs as the daemon account.

## Builds and run files in storage

With a [`storage`](configuration.md#storage) section, the bucket holds builds and the files of ended runs, so every node reads them. The disk of the node that received a build or ran a run holds them only until they are in the bucket. Without the section, nothing here happens: builds and runs stay in `dataDir`, as on a single host.

| Item | Key | Written | Read |
|---|---|---|---|
| A build | `<prefix>apps/<user id>/<app id>/<file name>`, in `apps.object_key` | by the node that received it (`POST /v1/apps`, or `install_app` with a `url` on the home node), after the body is on its disk and before the row (`Pool::keep_build`); then the local copy goes | by the home node, at `install_app` or `run_xctest`: `Pool::local_build` puts it into `<dataDir>/run/build-<uuid>/` (a download from the bucket, or a hard link to the local file while the bucket does not have it) and deletes that copy after the install or the run |
| A run's files | `<prefix>runs/<user id>/<run id>/` in `runs.object_key`, then each path of the manifest, and `manifest.json` | by the home node, once the run is ended and the lease's op lock is free (`Pool::publish_run`, at the end of `record`): the listed files 4 at a time, then `manifest.json`, so a prefix with a manifest has every file; then the prefix into the row, then the run dir goes | by any node, for its owner: `run_manifest` reads `manifest.json` from the bucket; `run_file` resolves a listed path; the HTTP downloads stream the object through the node; `get_run_artifact` reads an image or a small text whole and a large text's tail (a range request); `evidence.zip` fetches the files into `<dataDir>/run/zip-<uuid>/<run id>/` and zips them as on a single host |

A run in progress is refused on every node, as before (`run <run id> is still running`). An ended run whose files are not in the bucket (no `storage`, an upload still going or one that failed) is read only on its home node; another node answers `the files of run <run id> are on node <node> and not in storage yet; try again later`. A reader of a run dir holds `Pool::local_runs` shared from before it reads the row until it is done; `publish_run` holds it alone to delete the dir, so a reader never loses a file midway. A build not in the bucket installs only on the node that received it; elsewhere `install_app` fails with `build <app id> is on node <node> and not in storage yet; upload it again, or install from a url`.

**When storage is unreachable.** A failed upload (after 3 tries, 1 s and 2 s apart, or at once on a 4xx; each try may take a minute plus the time of its size at 1 MiB/s) does not fail the request: the build is kept on the node with `object_key` NULL, the run ends with its files on the node, and both serve from there. With `storage`, the files task of `spawn_reaper` runs `Pool::upload_pending` every 15 s: it uploads this node's builds (`pending_apps`) and ended runs (`pending_runs`) whose `object_key` is NULL and that no retention claimed, writes the key, and deletes the local copy. An item that fails is logged and tried at the next pass; the others go on. So a host that gains a `storage` section uploads what it kept before, too. The key goes into the row only while the row is there, unclaimed and without another key (`set_app_object_key`, `set_run_object_key`); otherwise the objects just uploaded are deleted again. A run upload that fails halfway leaves objects without a manifest under its prefix: the next try writes the same keys again, and if the run is deleted first, its home node's retention deletes those keys from the local manifest.

**Retention.** It runs on the files task, never in the reaper's pass, so a slow bucket does not delay a release. A node with `storage` claims any due item in the bucket, whichever node received or ran it; an item not in the bucket only the node whose disk has it. `remove_build` deletes the object (and the local directory on its node); `remove_run_files` reads the stored manifest and deletes each listed object, then the manifest. An object that is gone already counts as deleted. When the bucket refuses or does not answer, the item keeps its row and claim, and a pass after the claim's 10 minutes tries again. `DELETE /v1/apps/{app_id}` deletes the row first, then the object; a failure there is only logged.

**The budget.** `runs.bytes` is the size of the run dir at the end, the same bytes the bucket keeps (the files and `manifest.json`), so `evidence.maxBytesPerUser` counts every kept byte, wherever it is. `evidence.zip` is not kept: it is built at each request.

## Backups of the store

With `storage` and [`backup.enabled`](configuration.md#backup), `seiji serve` runs the hourly backup on its own task (`backup::spawn`), never on the reaper's path: at start, then within the first two minutes of each hour. It is a cluster job with no leader, like retention:

1. **Claim.** `Store::claim_backup` inserts the row `hourly-<unix hour>` of `backups` with this node, the key and the time, in one conditional write. The row exists already when another node claimed the hour: the write changes nothing, unless that claim is older than 30 minutes (`TAKEOVER_SECONDS`) and neither done nor failed, because its node stopped midway; then this node takes it over. Sent again, a claim that applied still holds (same node, same time), so it is an idempotent write. A node that lost the claim looks again after 30 minutes.
2. **Write.** `Store::write_backup` writes the whole store into `<dataDir>/run/backup-<uuid>/seiji.sqlite.gz`: on rqlite, `GET /db/backup?compress&noleader` (the node's own `rqlited`, which applied every write the claim saw) streamed to the file; on SQLite, `VACUUM INTO` a file beside it from a read-only connection of its own, so the store's connection stays free for the reaper and admission (WAL lets them write meanwhile), then gzip. The node checks that the file decompresses whole into a SQLite database, and takes its size and SHA-256. The directory goes when the backup ends, however it ends: a guard deletes it also when the task is dropped midway (a shutdown).
3. **Upload.** `Storage::put_file` sends the file as `<prefix>backups/<yyyy>/<mm>/<dd>/<hh>-<node id>.sqlite.gz` and then `<key>.sha256` (`<hex>  <file name>`, as `sha256sum` writes it).
4. **Record.** `Store::finish_backup` writes the size, the SHA-256 and the time, only while the claim is still this node's. When another node took it over meanwhile, this node deletes what it uploaded: one backup per hour stays.
5. **Prune.** Only after a backup that went through, the node deletes the backups claimed more than `backup.keepDays` ago: both objects, then the row. A missing object counts as deleted.

A failure in steps 2 to 4 is logged and written into the row's `error`; no node takes a failed hour over, and the next hour tries again. `seiji cluster backup now` runs the same steps under a new UUID, with `<hh><mm><ss>-<node>-<first 8 hex of the UUID>` as the key's name, so two in one second on one node keep apart. `POST /v1/admin/backups` (`backup::start_now`) claims the backup, answers `202` with its key, and runs steps 2 to 5 on a task of its own: no client timeout and no dropped connection cuts the upload short.

**Restore.** `seiji cluster restore` (`backup::restore`) reads a file or a key, checks its SHA-256 against `--sha256` or the `.sha256` beside it, decompresses it into a new directory in the given scratch directory (`$TMPDIR` for the CLI, `<dataDir>/run` for `seiji cluster run-control --restore`), and checks that it is a whole Seiji database whose schema this build knows. Then `store::restore_rqlite` streams it to `/db/load` (its own 10-minute timeout) into an rqlite that holds no table, or `store::restore_sqlite` links a copy to a SQLite path where neither the file nor a `-wal`, `-shm` or `-journal` beside it exists (checked before the download and again right before the link); both apply the migrations it lacks. `restore_sqlite` refuses a cluster's backup, one that names a node other than `local` in `nodes`, `leases` or `apps`: a single host's recovery and retention touch only `local`, and a single host runs no lost-node job, so those nodes' active leases would stay active, billed up to now. No row changes: a lease that was active at the backup ends at its node's first start (`Pool::recover`, `server_restart`) or through the lost-node job (`worker_lost`), both billed up to its written activity ([install.md](install.md#restore-the-store-from-a-backup)).

## Privilege chain

With `isolation.mode: "os_user"`, the daemon account never runs a device command itself. Each command goes through this chain:

1. The Runner starts `/usr/bin/sudo -n <isolation.helper> exec-as <tenant account> [--pidfile <file>] [--cwd <dir>] --env PATH=<path> [--env KEY=VALUE ...] -- <program> <args...>`. `-n` makes sudo fail instead of asking for a password. The sudo process leads a new process group. Its stdin is nothing, a file that the daemon opened (this is how builds, flows, typed text and push payloads reach the tenant account), or a pipe that the daemon writes JSON lines to (the viewer's screen helper). Its stdout is a pipe, or a file that the daemon opened (the log stream of a run).
2. sudo allows only `/usr/local/bin/seiji exec-as *` and `/usr/local/bin/seiji kill-as *` for `seiji`, with `env_reset`.
3. `exec-as` runs as root. It refuses to run unless the effective uid is 0 ("must run as root (through sudo)"). It validates the tenant account (see [security.md](security.md#root-helper-invariants)): it exists, its uid is 501 or higher, it is in `seiji-tenants`, and it is not in the admin group (gid 80).
4. `exec-as` replaces itself with `/bin/launchctl asuser <uid> <own binary> exec-drop <tenant account> ...` and the same arguments. The command now runs in the tenant account's per-user launchd domain, where that account's CoreSimulatorService lives.
5. `exec-drop` runs as root inside that domain. It requires root and validates the tenant account again.
6. It clears the environment and sets only `HOME` (the account's home), `USER`, `LOGNAME`, `SHELL=/bin/zsh`, `PATH`, and then each `--env KEY=VALUE`.
7. In the child, before the program starts:
   1. `setsid()`: a new session and process group, with the child as leader.
   2. `initgroups`, `setgid`, `setuid` to the tenant account.
   3. `setuid(0)` must fail, and the effective uid and gid must be the tenant's. Otherwise the child stops with "privilege drop did not stick".
   4. `chdir` to `--cwd`, or to the home. This runs as the tenant account, so the kernel checks the path against the tenant's rights.
   5. If `--pidfile` is set, it writes its pid (the process group id) to that file as the tenant account, with mode `0644` so the daemon can read it.
   6. It sets the umask to `077`, so the files that the program creates are private to the tenant account.
8. It replaces itself with the program.

`kill-as <tenant account> <pgid> <signal>` requires root, refuses a pgid of 1 or less, validates the tenant account, drops to it with the same steps and checks as 7.2 and 7.3, and calls `killpg`. As the tenant account, the kernel lets it signal only that account's processes. A group that no longer exists is not an error. The Runner logs a warning when `kill-as` fails ("kill-as refused: ...") or cannot start ("kill-as did not start: ...").

With `isolation.mode: "shared"`, the Runner runs the program directly as `seiji`, with the daemon's environment plus `PATH` and the command's variables, in a new process group.

The `PATH` is `/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin` in both modes.

## Process groups and killing

Every command leads its own process group, so Seiji can stop the command and everything that it started. The Runner kills a group on a timeout, on cancellation (a release) and when an emulator does not stop.

| Mode | Process group id | Signal path |
|---|---|---|
| `shared` | the pid of the direct child (`Direct`) | `killpg` from the daemon |
| `os_user` | the pid in `<dataDir>/run/pids/<uuid>.pid`, written by `exec-drop` after `setsid` (`PidFile`) | `sudo -n seiji kill-as <tenant account> <pgid> <signal>` |

The kill sequence:

1. Resolve the group. For a pidfile, wait up to 5 s for `exec-drop` to write it. If the command exits first, or the file never appears, kill only the direct child.
2. Send SIGTERM to the group.
3. Wait up to 5 s for the command to exit.
4. Send SIGKILL to the group and kill the direct child.

`stop_capture` of a screen recording uses `Runner::interrupt` instead: SIGINT to the group, up to 30 s for `simctl io recordVideo` to write the movie's index, then SIGKILL. A SIGTERM would leave a file that does not play. A log stream stops with the normal SIGTERM sequence.

The sudo process cannot be the handle in `os_user` mode: `exec-drop` calls `setsid`, so the tenant processes are in a group that the daemon did not create. The pidfile carries that group id back. The Runner deletes the pidfile when the command's `Job` is dropped. `run/pids` has mode `1733`: a tenant account can create a file there, but cannot list the directory or remove another account's file.

## Nodes and the heartbeat

Every `seiji serve` is a node. Its id is `cluster.nodeId`, or `local` without a `cluster` section ([configuration.md](configuration.md#cluster)). At start, after recovery, `cluster::start`:

1. Puts the config's `ios.models` and `android.models` into the `models` table, the model catalog (`cluster::fill_catalog`). On a single host (no `cluster` section) the config's models are written at every start, in one request, and replace the catalog's models of the same names; other catalog models stay. With a `cluster` section they only fill an empty catalog: one request with an assertion that the table is empty, then the inserts.
2. `Pool::refresh_catalog`: reads the catalog, keeps the models of the platforms this node has capacity for, and asks `Devices::runnable_models` which the host runs. The node offers those: `list_device_models` lists them, and `acquire_device` refuses another model with `<platform> model "<name>" is not available on this host; available: [...]` (a name outside the catalog keeps `unknown <platform> model ...`).
3. Reads the host facts once (`Devices::host_facts`).
4. Writes the node's row (`Store::heartbeat`), then again every `cluster.heartbeatSeconds`. Each beat first reads the catalog again; the host is probed again only when the catalog changed.

The row's `capabilities` JSON:

```json
{
  "role": "device",
  "platforms": { "ios": { "capacity": 8, "models": ["iphone-17-pro", "ipad-pro-13"] } },
  "host": { "os": "macos 26.2", "xcode": "26.2", "axe": "1.1.0", "arch": "aarch64" },
  "labels": { "site": "lab" },
  "isolation": "os_user",
  "viewer": { "webrtc": true }
}
```

A new row starts `active`. A heartbeat keeps the state, so `seiji cluster drain` outlives the node's beats; admission on a `draining` node refuses new leases. `heartbeat_at` is the database clock (`unixepoch()`), and `seiji cluster nodes` shows its age by the same clock.

A node acts only on its own leases: admission counts its capacity and picks ports among its own active leases, and the reaper, recovery and shutdown end only leases whose `node_id` is the node's. Several nodes can so share one database; the test harness runs several in one process ([testing.md](testing.md#start_nodes)). Requests on another node's lease go to that node ([Routing a request to its lease](#routing-a-request-to-its-lease)).

The home node keeps each lease's activity in its runtime (`LeaseRuntime`), and the reaper's idle check reads it there with the op lock. `Pool::record_activity` writes `last_activity_at` only when the last write is 30 s old (`ACTIVITY_WRITE_EVERY`); a release writes the activity the store lacks before it ends the lease. A failed write is logged and the next activity tries again. Lease operations, viewer streams and input, and `seiji forward` tunnels record activity this way (`Pool::touch` for the last two).

In a cluster, every node runs the jobs that have no leader ([concepts.md](concepts.md#lost-nodes)), each a conditional write, so they are safe from many nodes at once:

| Job | Where | What |
|---|---|---|
| Lost nodes | `Pool::end_lost_nodes`, every 15 s (`cluster::spawn_jobs`) | `mark_lost_nodes`: `UPDATE nodes SET state = 'lost' WHERE state IN ('active', 'draining') AND heartbeat_at < unixepoch() - :lost RETURNING id`; then `end_lease(…, 'worker_lost')` for each active lease of a `lost` node, at `max(last_activity_at, started_at)`, billed |
| Leases ended elsewhere | `Pool::sweep_ended`, every 15 s | for each runtime of this node whose lease row is `ended`: cancel it and delete the device it holds |
| Fence | the heartbeat task, in its own `select!` arm (`sleep_until`), so a beat that hangs does not delay it | `workerLostSeconds − heartbeatSeconds` after the last beat that the store took was sent, `Pool::fence` marks the node fenced (admission refuses with `this node cannot write to the store`, the reaper ends nothing), then on its own task stops every runtime (`worker_lost`) and deletes the devices they hold; nothing goes to the store |
| Rejoin | the heartbeat task, after each good heartbeat | a node that is `lost` or fenced ends its active leases as `worker_lost` (`end_own_leases_lost`), sweeps, then `rejoin`: `UPDATE nodes SET state = 'active' WHERE id = :me AND state = 'lost'` |
| Retention | the files task of `spawn_reaper` (every 15 s, on its own task beside the reaper), hourly plus up to 10 minutes at random (each pass on a single host) | `claim_expired_apps`/`claim_expired_runs`: `UPDATE … SET deleting_by = :me, deleting_at = unixepoch() WHERE <due> AND CASE WHEN object_key IS NULL THEN <on this node's disk> ELSE :has_storage END AND (deleting_by IS NULL OR deleting_at < unixepoch() - 600) RETURNING …`, then the objects or files, then `delete_claimed_*` for those deleted |
| Uploads | with `storage`, the same files task, every 15 s | `upload_pending`: this node's builds and ended runs that are not in the bucket go there ([Builds and run files in storage](#builds-and-run-files-in-storage)) |
| Stuck boots | the reaper, every 15 s | a `booting` lease of this node without a runtime, older than the platform's boot timeout plus 5 minutes, ends `boot_failed`, unbilled |
| Activity of long operations | the reaper, every 15 s | a lease whose op lock is held records activity (`record_activity`, so at most one write per 30 s), so `server_restart` and `worker_lost` bill a long operation up to within 30 s of the cut |

A runtime holds its ready device (`LeaseRuntime::device`) until one caller takes it: a release, the sweep, the fence, or the node giving up its leases. So each device is deleted once, and the fence needs no store read to find it. A boot in progress deletes its own device.

The row also carries each platform's `defaultModel` when the node offers it (`"default_model"` next to `"models"`), so a node without one of its own, a control node, can place a lease without a `model`, and its `bootTimeoutSeconds` (`"boot_timeout_seconds"`), which another node that asks it for a boot waits out.

With `cluster.nodeApi`, `seiji serve` also starts the node API after the first heartbeat ([security.md](security.md#the-cluster-ca-and-the-node-api)). It reads the deny list (`revoked_certs`) and its certificate files before it listens, then every 5 s (the files only when they changed); a failed read keeps the last list or certificate. Other nodes reach it on the node's `cluster.advertise` addresses. Without the section, no node API runs. With `cluster.enrollment` it then starts the enrollment endpoint ([security.md](security.md#joining-a-cluster)), and on every node with `cluster.nodeApi` the hourly renewal check.

Node states: `active` takes leases; `draining` takes none, and its leases run to their end (`seiji cluster drain`, `undrain`); `pending` takes none until `seiji cluster approve` (a node that joined with a token that needs approval); `removed` takes none, and its certificates are on the deny list (`seiji cluster remove`). Admission takes a lease only on an `active` node, or on a node without a row. Drain and undrain change only `active` and `draining` nodes.

## Data model

`Store` keeps its tables in the SQLite file `<dataDir>/seiji.db`, or in rqlite with `store.kind` `"rqlite"` ([Store backends](#store-backends)); foreign keys are on in both. All times are Unix seconds. Every logical change is one store request: a condition is part of the SQL (`WHERE`, `RETURNING`, or a named `CHECK` assertion on a temporary table that aborts the request), never a read in Rust followed by a write.

### Store backends

Both backends take the same two calls, `query` (one statement) and `execute` (statements in order, in one transaction or not), and give back rows by column index, rows affected and `RETURNING` rows. A failed named `CHECK` comes back as the same `CheckFailed` from both; any other error keeps SQLite's text (`UNIQUE constraint failed: …`).

| | SQLite (default) | rqlite |
|---|---|---|
| Where | `<dataDir>/seiji.db`, WAL mode | the HTTP API of one `rqlited` at `store.url`, usually on the same host; it hands each request to the Raft leader |
| Connection | one connection behind a mutex, used only on a blocking thread (`spawn_blocking`); a 5 s busy timeout lets the CLI write while `seiji serve` runs | `reqwest`, optional mutual TLS (`store.caFile`, `certFile`, `keyFile`) |
| A transactional request | one `IMMEDIATE` SQLite transaction | `POST /db/execute?transaction`: one Raft entry, all statements apply or none |
| Reads | the same connection | `POST /db/query?level=weak`: the leader answers once it has checked that it still leads. A read can miss a write only while the leadership moves, which is enough because every decision runs inside a write. After a write whose outcome is unknown, `level=strong` (through the Raft log) tells whether it applied. The foreign-key check at open uses `level=none`, so each host checks its own `rqlited` |
| Values | SQLite's own types | JSON with `blob_array`: a BLOB is an array of bytes; a number is an INTEGER unless the column's declared type has REAL affinity, or it has a fraction |
| Retries | none needed | for up to 5 s. A read again after a connection error, a lost answer, a `503`, or a `200` with a top-level `error` (a follower whose forwarding to the leader failed). A write again only when rqlite provably did not run it: the connection was never made, or the node answered `503 leader not found`, which it does before it hands the request to Raft. A `4xx` is a plain error: rqlite did not run the write. Any other failure (a lost answer, a `200` with a top-level `error`, another `5xx`) may come after the write applied: its outcome is unknown. A write that has the same effect when it applies twice (the `UPDATE`s that set fixed values, the heartbeat, the catalog upsert, the migrations, `mark_lost_nodes`, `rejoin`, the retention claims and deletes) goes again like a read. A claim or `mark_lost_nodes` sent again returns only what it changed itself; claimed items are taken over after 10 minutes, and the lost-node job ends the leases of every `lost` node, not only those it marked |
| Without a transaction | stops at the first failed statement | runs the statements after a failed one too, so the store sends one statement per request without a transaction |

The writes that are not sent again take an unknown outcome so (a strong read sees every write that applied):

| Write | When the outcome is unknown |
|---|---|
| `admit` (and a failed read of the owner after it) | ends the lease unbilled as `boot_failed` and tells the agent to try again; nothing is billed and the slot is free. Going on instead would boot during a leader change, when the boot's own writes would likely fail too |
| `end_lease` | ended with this call's reason, time and billing counts as this call's end, so the caller deletes the device; still active means the update did not apply, and it goes again (three times in all) |
| `add_user`, `rotate_token` | the new token's hash tells whether the write applied; if it did, the token is shown |
| `insert_app`, `insert_run` | the new id tells whether the insert applied |
| `remove_model` | a model that is gone counts as removed |
| `remove_user`, `take_app` | an error. If the delete applied, a second `seiji user remove` says `no user`, and the files of the deleted rows stay on disk |
| `seed_models`, `fail_running_runs` | an error, so `seiji serve` stops; the next start fills an empty catalog and fails the runs still `running`. Runs that the lost update already failed keep the manifest they had |
| `/db/load` (`seiji cluster import`, `seiji cluster restore`) | an error; a second run says whether rqlite is still empty |

`Store::open` refuses an rqlite that runs without foreign keys (`rqlited -fk`). `seiji cluster import` copies a single host's SQLite file into an empty rqlite with `/db/load` ([cli.md](cli.md#seiji-cluster-import)), from a copy in `<dataDir>/run`; it then gives the single host's leases and builds to the node of `--node`, or else of `cluster.nodeId` (`adopt_single_host`, one request). A control node in a container runs it at its first start with `--import`, for a host that joins later as that node.

### `users`

| Column | Type | Meaning |
|---|---|---|
| `id` | INTEGER PRIMARY KEY | User id. Also the directory name under `<dataDir>/apps/` and `<dataDir>/runs/`. |
| `name` | TEXT NOT NULL UNIQUE | User name. |
| `token_hash` | TEXT NOT NULL UNIQUE | SHA-256 (hex) of the token. |
| `os_user` | TEXT | Tenant account name. NULL when the user was added under `shared`. |
| `monthly_minutes` | INTEGER NOT NULL | Quota `monthlyMinutes`. |
| `max_concurrent` | INTEGER NOT NULL | Quota `maxConcurrent`. |
| `max_lease_minutes` | INTEGER NOT NULL | Quota `maxLeaseMinutes`. |
| `idle_minutes` | INTEGER NOT NULL | Quota `idleMinutes`. |
| `disabled` | INTEGER NOT NULL DEFAULT 0 | 1 when the user is disabled. |
| `created_at` | INTEGER NOT NULL | Creation time. |
| `max_builds` | INTEGER | Quota `maxBuilds`. NULL when the user follows `maxBuildsPerUser`; `Store::open` adds the column to older databases with NULL in every row. |

### `leases`

| Column | Type | Meaning |
|---|---|---|
| `id` | TEXT PRIMARY KEY | Lease id, `l_<12 hex>`. |
| `user_id` | INTEGER NOT NULL | Owner (`users.id`). |
| `platform` | TEXT NOT NULL | `ios` or `android`. |
| `model` | TEXT NOT NULL | Model name from the model catalog. |
| `device_id` | TEXT | Simulator UDID or `emulator-<console port>`. NULL before create. |
| `driver_port` | INTEGER NOT NULL | Maestro `--driver-host-port`. |
| `console_port` | INTEGER | Android console port. NULL for iOS. |
| `status` | TEXT NOT NULL | `booting`, `ready` or `ended`. |
| `started_at` | INTEGER NOT NULL | Admission time. Billing starts here. |
| `last_activity_at` | INTEGER NOT NULL | The time the device became ready, or the last activity the home node wrote: at most every 30 s and at the end ([Nodes and the heartbeat](#nodes-and-the-heartbeat)). |
| `ended_at` | INTEGER | End time. NULL while active. |
| `end_reason` | TEXT | One of the end reasons in [concepts.md](concepts.md#leases). |
| `billable` | INTEGER NOT NULL DEFAULT 1 | 0 for `boot_failed`. |
| `node_id` | TEXT NOT NULL DEFAULT 'local' | The node that runs the lease's device (`cluster.nodeId`). Leases from before nodes are `local`. |

Indexes: `leases_user (user_id, started_at)`, the partial indexes `leases_active (status)` and `leases_active_node (node_id)`, and the partial unique indexes `leases_driver_port (node_id, driver_port)` and `leases_console_port (node_id, console_port)`, all `WHERE status != 'ended'`: two active leases of one node never share a port.

### `apps`

| Column | Type | Meaning |
|---|---|---|
| `id` | TEXT PRIMARY KEY | Build id, `a_<12 hex>`. |
| `user_id` | INTEGER NOT NULL | Owner (`users.id`). |
| `filename` | TEXT NOT NULL | Sanitized file name. |
| `path` | TEXT NOT NULL | `<dataDir>/apps/<user id>/<app_id>/<filename>` on the node in `node_id`; with `storage`, only until the build is in the bucket. |
| `size` | INTEGER NOT NULL | Bytes. |
| `created_at` | INTEGER NOT NULL | Arrival time. Retention counts from here. |
| `node_id` | TEXT NOT NULL DEFAULT 'local' | The node whose disk holds the file: the node that received the upload or made the download. |
| `deleting_by` | TEXT | The node that claimed the build for retention. |
| `deleting_at` | INTEGER | When it claimed it, by the database clock. |
| `object_key` | TEXT | Its key in the bucket ([Builds and run files in storage](#builds-and-run-files-in-storage)); NULL without `storage`, or until the upload went through. |

A user keeps at most its `maxBuilds` (or `maxBuildsPerUser` when `users.max_builds` is NULL) rows in `apps` at a time. Retention claims the row (`claim_expired_apps`: a build in the bucket on any node with `storage`, else only on the node in `node_id`), deletes the object or `<dataDir>/apps/<user id>/<app_id>/`, then the row (`delete_claimed_apps`). `DELETE /v1/apps/{app_id}` (`take_app`, only the caller's row) deletes the row first and then the object or the directory.

The `leases` table is the only source of usage. `seiji usage`, `budget_status`, admission and the reaper all compute usage with the same query ([concepts.md](concepts.md#the-month-window)).

### `runs`

| Column | Type | Meaning |
|---|---|---|
| `id` | TEXT PRIMARY KEY | Run id, `r_<12 hex>`. |
| `user_id` | INTEGER NOT NULL REFERENCES users(id) | Owner. |
| `lease_id` | TEXT NOT NULL | The lease the run used. |
| `kind` | TEXT NOT NULL | `actions`, `flow` or `xctest`. |
| `name` | TEXT | The run's `name` option. |
| `tags` | TEXT NOT NULL DEFAULT '[]' | The tags as a JSON array. `list_runs` filters on one element with `json_each`. |
| `status` | TEXT NOT NULL | `running`, `passed`, `failed`, `error` or `cancelled`. |
| `started_at` | INTEGER NOT NULL | Start time. |
| `ended_at` | INTEGER | End time. NULL while `running`. Retention counts from here. |
| `bytes` | INTEGER NOT NULL DEFAULT 0 | Size of the daemon run dir at the end, also for runs closed with `error`. The sum over a user's rows, plus the budgets reserved by the user's running runs, is the evidence that counts against `evidence.maxBytesPerUser`. |
| `summary` | TEXT | The verdict. |
| `deleting_by` | TEXT | The node that claimed the run for retention. |
| `deleting_at` | INTEGER | When it claimed it, by the database clock. |
| `object_key` | TEXT | The key prefix of its files in the bucket, `<prefix>runs/<user id>/<run id>/`; NULL without `storage`, or until the upload went through. |

Index: `runs_user (user_id, started_at)`. The files of a run are in `<dataDir>/runs/<user id>/<run id>/` on the home node of its lease, and with `storage` in the bucket under `object_key` once it ended. The row is the index of the files: `get_run` and the downloads find a run by id and owner together. Retention claims the row (`claim_expired_runs`: a run in the bucket on any node with `storage`, else only on its home node), deletes the objects or the directory, then the row (`delete_claimed_runs`). `seiji user remove` deletes the user's rows and both `<dataDir>/apps/<user id>` and `<dataDir>/runs/<user id>` on the node it runs on; its objects in the bucket stay until the bucket's lifecycle rule.

### `nodes`

| Column | Type | Meaning |
|---|---|---|
| `id` | TEXT PRIMARY KEY | `cluster.nodeId`, or `local`. |
| `advertise` | TEXT NOT NULL | `cluster.advertise` as a JSON list. |
| `public_url` | TEXT NOT NULL | `cluster.publicUrl`, else `listen.publicUrl`, else empty. |
| `capabilities` | TEXT NOT NULL | JSON: role, platforms with capacity and offered models, host facts, labels, isolation, viewer WebRTC ([Nodes and the heartbeat](#nodes-and-the-heartbeat)). |
| `commit_sha` | TEXT NOT NULL | The binary's commit, or `unknown`. |
| `state` | TEXT NOT NULL | `active`, `draining`, `pending`, `removed`, or `lost` (set by the lost-node job only on an `active` or `draining` node, cleared when the node rejoins). |
| `heartbeat_at` | INTEGER NOT NULL | The last heartbeat, by the database clock. |
| `started_at` | INTEGER NOT NULL | When the node's `seiji serve` started. |

The node writes its own row at every heartbeat and keeps its state; `seiji cluster drain` and `undrain`, the lost-node job and the rejoin change only `state`.

### `models`

| Column | Type | Meaning |
|---|---|---|
| `name` | TEXT PRIMARY KEY | The model name agents pass as `model`. |
| `platform` | TEXT NOT NULL | `ios` or `android`. |
| `spec` | TEXT NOT NULL | JSON: `{"deviceType", "runtime"}` for iOS, `{"avd"}` for Android. |

The model catalog. `seiji serve` writes the config's models into it ([Nodes and the heartbeat](#nodes-and-the-heartbeat)); `seiji cluster models` edits it.

### `revoked_certs`

| Column | Type | Meaning |
|---|---|---|
| `serial` | TEXT PRIMARY KEY | The serial of a node certificate, in lowercase hex without leading zero bytes (`ca::peer_identity`). |
| `node_id` | TEXT NOT NULL | The node the certificate named. |
| `revoked_at` | INTEGER NOT NULL | When it was revoked. |

The deny list. `Store::revoke_cert` adds a serial once; `Store::remove_node` adds every serial of the node's `node_certs`; every node's node API refuses a certificate on the list at its next handshake.

### `join_tokens`

| Column | Type | Meaning |
|---|---|---|
| `id` | TEXT PRIMARY KEY | 12 hex characters: the `<id>` of `sjn_<id>_<secret>`. |
| `secret_hash` | TEXT NOT NULL | SHA-256 (hex) of the `<secret>`. The secret itself is never stored. |
| `role` | TEXT NOT NULL | `device` or `control`: what the node becomes. |
| `voter` | INTEGER NOT NULL | 1: the node joins Raft as a voter; 0: as a read-only replica. |
| `labels` | TEXT NOT NULL | The node's labels, a JSON object. |
| `uses_left` | INTEGER NOT NULL | How many more hosts may join with it. |
| `expires_at` | INTEGER NOT NULL | After this, no host joins with it. |
| `approval_required` | INTEGER NOT NULL | 1: the node joins `pending`. |
| `created_by` | TEXT NOT NULL | The admin user who made it, or `local`. |
| `created_at` | INTEGER NOT NULL | When it was made. |

`Store::enroll` takes one use, in the request that checks the token (assertion `join_token_valid`) and the node id (`node_id_free`), writes the node's row and records its certificate. `seiji cluster token revoke` deletes the row.

### `node_certs`

| Column | Type | Meaning |
|---|---|---|
| `serial` | TEXT PRIMARY KEY | The serial of a certificate issued to a node, as in `revoked_certs`. |
| `node_id` | TEXT NOT NULL | The node it names (indexed). |
| `not_after` | INTEGER NOT NULL | When it expires. |
| `issued_at` | INTEGER NOT NULL | When it was issued. |

Every certificate the enrollment endpoint or a renewal issues, so that `seiji cluster remove` revokes them all.

### `backups`

| Column | Type | Meaning |
|---|---|---|
| `id` | TEXT PRIMARY KEY | `hourly-<unix hour>` for the hourly backup, which makes the claim of an hour unique; a UUID (32 hex) for `seiji cluster backup now`. |
| `node_id` | TEXT NOT NULL | The node that took it, or takes it. |
| `object_key` | TEXT NOT NULL | Its key in the bucket; the SHA-256 file is `<key>.sha256`. |
| `claimed_at` | INTEGER NOT NULL | When the node claimed it. Pruning goes by it. |
| `size` | INTEGER | Bytes of the compressed file, once uploaded. |
| `sha256` | TEXT | SHA-256 of the compressed file, once uploaded. |
| `done_at` | INTEGER | When the upload went through; NULL while it runs, or when it failed. |
| `error` | TEXT | Why it failed. A failed backup is not taken over. |

[Backups of the store](#backups-of-the-store) has the claim. A backup holds its own row as a claim not yet done, so a restored store lists it as `unfinished`.

### `meta`

| Column | Type | Meaning |
|---|---|---|
| `key` | TEXT PRIMARY KEY | `schema_version`. |
| `value` | INTEGER NOT NULL | The number of migrations applied. |

`Store::open` creates the first release's tables when they are missing, then applies the numbered migrations that the database lacks (`MIGRATIONS` in `src/store.rs`). Each migration is one request that asserts the version it starts from and raises it, so two processes or two nodes that open the database at once apply it once. A database from before `meta` gets the version that matches its columns.

### Files

Every `seiji` command except the root helpers sets the umask to `077`, so the files that the daemon account creates are private to it. `Runner::new` then sets the modes that tenant accounts need.

| Path | Content | Mode |
|---|---|---|
| `<dataDir>` | The data directory. | `0711`, set at every start |
| `<dataDir>/seiji.db` | The database (plus `-wal` and `-shm`). | private (umask `077`) |
| `<dataDir>/apps/<user id>/<app_id>/` | Builds. | private (umask `077`) |
| `<dataDir>/run/` | Daemon-owned files in transit: flow YAML (`<uuid>.yaml`), typed text (`<uuid>.txt`), push payloads (`<uuid>.apns`), `evidence.zip` builds (`<uuid>.zip`), JPEG previews (`<uuid>.jpg`), `recordVideo` output (`cap-<uuid>.log`) and emulator logs (`emulator-<lease id>.log`). | `0711`, set at every start |
| `<dataDir>/run/pids/` | Pidfiles of tenant process groups. | `1733`, set at every start |
| `<dataDir>/runs/<user id>/<run id>/` | The evidence of a run: `manifest.json` and the run's files. | private (umask `077`) |
| `<dataDir>/tenants/<user>/` | Workspace of a user under `shared`. | private (umask `077`) |
| `~<tenant account>/seiji/` | Workspace of a user under `os_user`. | private (umask `077` of `exec-drop`), in a home with mode `700` |
| `<workspace>/leases/<lease id>/` | Lease dir: `app/`, `runs/<run id>/` (the tenant run dir while a run executes), screenshots in progress. | as the workspace |

## Startup recovery

The in-memory state (op locks, cancellation tokens, installed apps, emulator and capture processes, viewer tickets, viewer sessions and streams) does not survive a restart. So `seiji serve` ends every lease and every run of this node that was active before it starts to listen. Leases and runs of other nodes are not touched. `Pool::recover`:

1. `fail_running_runs`: every run of this node's leases that is still `running` becomes `error`, with `ended_at` now. `close_run_with_error` then writes its manifest: the verdict "server restarted during the run", the warning "the server restarted during the run; only files written before that are kept", the files that exist in the daemon run dir, and their bytes, which count against the quota. The tenant run dir was never copied; it goes with the lease dir in step 2. `get_run` and the downloads work as for any finished run, and the reaper deletes the run at retention.
2. For each lease of this node that is not `ended`: end it with `server_restart`, billed up to its last written activity (`ended_at` = the later of `last_activity_at` and `started_at`; up to 30 s before the true last activity), then destroy its device when the owner and the owner's account still resolve. The destroy deletes the lease dir, with the tenant run dirs in it. The time while `seiji serve` was down is not billed.
3. For each distinct account (each tenant account, or the one daemon account under `shared`): list the simulators and delete every one whose name starts with `seiji-`. This removes devices that a crash left behind, including those of `seiji doctor`.

Then `seiji serve` starts the node's heartbeat ([Nodes and the heartbeat](#nodes-and-the-heartbeat)), starts the reaper, builds the router and binds `listen.host:listen.port`.

The orphan scan covers iOS only. An Android emulator of a recovered lease stops through `adb -s emulator-<port> emu kill` in step 2.

Finished runs survive a restart: their rows and files stay, and the reaper deletes them at retention as usual.

## Graceful shutdown

On SIGTERM or Ctrl-C, the graceful-shutdown future of axum runs these steps:

1. `seiji serve` cancels its shutdown token. The reaper stops, and the MCP service gets the cancellation.
2. `Pool::release_all("server_shutdown")` releases every active lease of this node at the same time and deletes its device. A release cancels the running operation, so open flows and `xcodebuild` runs end at once. A run still stops its captures and copies its evidence before the release deletes the device; it ends `cancelled`. A lease that is still booting ends with `server_shutdown` too.
3. axum stops accepting connections and drains the open requests. They end quickly, because their leases are gone.

The launchd plist sets `ExitTimeOut` to 120 s. If the releases take longer (a run with a large video can take longer to copy), launchd kills the process. The next start then ends the remaining leases with `server_restart` and the remaining runs with `error`.

## Design decisions

### Maestro CLI instead of `maestro mcp`

`maestro mcp` hardcodes the iOS XCTest driver port 22087 (`McpMaestroSessionManager.DEFAULT_XCTEST_PORT`). Two iOS simulators on one host would both use it, so only one lease could run at a time. Seiji runs `maestro --device <id> --driver-host-port <port> test|hierarchy` for each operation, with one driver port for each lease. The cost is a JVM start for each call. The gain is any number of parallel leases, and a plain process that the Runner can time out and kill.

### AXe and native Xcode tools for iOS, not Maestro

On iOS, Seiji drives the screen with [AXe](https://github.com/cameroncooke/AXe) (MIT, `brew install cameroncooke/axe/axe`, default path `/opt/homebrew/bin/axe`). Everything else is native: `xcrun simctl` for screenshots, `io recordVideo`, `spawn log stream` and `log show`, `status_bar`, `ui appearance`, `location`, `privacy`, `push`, `launch`, `terminate`, `uninstall` and `openurl`, and `xcodebuild test-without-building` with `xcrun xcresulttool` for XCTest. Maestro is optional and serves only `run_flow`, and `inspect_screen` on Android.

- AXe is one short-lived native process for each command: a tap, a text, a gesture or a tree read. The Runner times it out (`axe.stepTimeoutSeconds`) and kills it like any other command. There is no JVM start and no driver port.
- AXe answers in JSON with typed error codes (for example `elementNotFound`), so a failed step has a precise error, and `describe-ui` gives the accessibility tree that selectors and failure trees use.
- AXe arguments use the `--key=value` form, so a label that starts with `-` never becomes a flag. Typed text never reaches the command line: `axe type --stdin` reads it from a daemon-owned file.
- `simctl` and `xcodebuild` are Apple's own tools. Video, logs, crash reports, device settings and XCUITest results use the formats that iOS developers already read (`.mp4`, unified log, `.ips`, `.xcresult`).

### A screen helper for the viewer, not AXe

AXe starts a process for each input, loads the simulator frameworks and reads the screen's orientation through accessibility each time: about 1.2 s per tap on an M5. That is fine for an agent's steps and too slow for a person dragging a list. Its `stream-video` for simulators is JPEG only. The viewer uses `seiji-sim` (`sim/`) instead: one process per watched lease keeps a `SimDeviceLegacyHIDClient` open (a touch line on stdin reaches the HID in under 1 ms) and encodes the framebuffer as H.264 with VideoToolbox (about 2–3 Mbit/s at 30 fps for half the pixels of an iPhone, where JPEG needs several times more). It talks to the private frameworks the way [idb](https://github.com/facebook/idb) and [serve-sim](https://github.com/expo/serve-sim) do. AXe still types text, sets the clipboard and drives every agent step.

The cost: AXe drives the simulator through Apple's private accessibility and HID frameworks. It supports Xcode 26 and 27, and a new Xcode can break it until AXe ships a fix. `seiji doctor` runs `axe --version` and an accessibility read, so an operator sees the break before users do. Not verified on a real host: AXe and `recordVideo` as a tenant account through `exec-as` (`seiji doctor <user>` checks both), and the exact JSON shape of `xcresulttool get test-results tests` (the parser is tolerant: a shape it does not know gives no step records, not an error).

### Fresh device for each lease

A lease never gets a device that another lease used. iOS simulators are created and deleted. Android emulators run `-read-only` from a shared AVD. This costs a boot for each lease (30 to 90 s). It removes the need to wipe apps, accounts, keychains or files between users.

### SQLite ledger as the single source of usage

Usage is not a counter. It is computed from the `leases` rows each time. A crash cannot lose a counter update, a month boundary needs no reset job, and `seiji usage` shows the same numbers as `budget_status`. WAL mode lets the CLI read and write while `seiji serve` runs.

### No queue

When the host is full, `acquire_device` fails at once with "host is full". A queue would hold HTTP requests open for an unknown time, behind the proxy's timeouts. The error tells the agent to try again later.

### Stateless MCP

The MCP service keeps no session. Each request carries its bearer token and gets its own `SeijiMcp`. Lease state lives in SQLite and in `Pool`, not in the MCP connection. So a client can reconnect at any time, and a proxy needs no sticky sessions. Responses are SSE streams with 15 s keepalive comments: the HTTP headers arrive before the tool runs, so a proxy with an idle timeout above 15 s never cuts a long operation.
