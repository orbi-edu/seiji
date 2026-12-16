# AGENTS.md

This file gives the rules for AI coding agents that work on this repository. Human contributors
must also obey these rules. Read all of this file before you change code.

## 1. What this repository is

Seiji lends iOS simulators and Android emulators on one shared Mac to AI agents. Agents call it
over MCP (Streamable HTTP, one bearer token per user). Seiji boots a fresh device for each lease,
drives it with the Maestro CLI, meters every lease in a SQLite ledger, and enforces seats, monthly
budgets, concurrency, host capacity, lease length and idle release. With `os_user` isolation,
every user is a separate macOS account, and the unprivileged daemon reaches it only through the
root helpers `seiji exec-as` and `seiji kill-as`. People can watch and drive a lease's iOS
simulator in the viewer, from a browser or the Tern plugin.

Read these documents before you change a component:

| You change | Read first |
|---|---|
| Any code | [docs/architecture.md](docs/architecture.md), [docs/concepts.md](docs/concepts.md) |
| Admission, leases, the reaper, billing | [docs/concepts.md](docs/concepts.md) |
| `src/tenant.rs`, `src/exec.rs`, `src/host.rs`, `src/container.rs`, `deploy/k8s/`, `compose.yaml`, sudoers, permissions | [docs/security.md](docs/security.md) |
| MCP tools or HTTP routes | [docs/mcp.md](docs/mcp.md) |
| `src/viewer.rs`, `src/viewer/`, `sim/`, `/view/…` routes | [docs/security.md](docs/security.md#the-viewer), [docs/mcp.md](docs/mcp.md#viewer-routes) |
| `src/ca.rs`, `src/node_api.rs`, `src/join.rs`, `/node/v1/…` routes | [docs/security.md](docs/security.md#the-cluster-ca-and-the-node-api), [docs/security.md](docs/security.md#joining-a-cluster), [docs/design/cluster.md](docs/design/cluster.md) |
| `tern-plugin/`, `src/client.rs` | [docs/tern.md](docs/tern.md), [docs/cli.md](docs/cli.md) |
| `src/forward.rs`, `seiji forward`, `/v1/leases/{lease_id}/forward` | [docs/apps.md](docs/apps.md), [docs/security.md](docs/security.md#tunnels-seiji-forward), [docs/mcp.md](docs/mcp.md#get-v1leaseslease_idforward) |
| `src/storage.rs`, `src/storage/`, the `storage` config section | [docs/security.md](docs/security.md#builds-and-run-files-in-storage), [docs/architecture.md](docs/architecture.md#builds-and-run-files-in-storage) |
| `src/backup.rs`, the `backup` config section, `seiji cluster backup` and `restore` | [docs/security.md](docs/security.md#backups-of-the-store), [docs/architecture.md](docs/architecture.md#backups-of-the-store), [docs/install.md](docs/install.md#restore-the-store-from-a-backup) |
| `src/release.rs`, `release/`, `.github/workflows/release.yml` | [docs/security.md](docs/security.md#release-signing), [docs/design/cluster.md](docs/design/cluster.md#releases) |
| `src/updater.rs`, `src/rollout.rs`, `deploy/dev.seiji.updater.plist`, `deploy/seiji-updater.*` | [docs/security.md](docs/security.md#the-root-updater), [docs/configuration.md](docs/configuration.md#the-updater-config), [docs/design/cluster.md](docs/design/cluster.md#the-rollout) |
| Config keys | [docs/configuration.md](docs/configuration.md) |
| CLI commands or flags | [docs/cli.md](docs/cli.md) |
| Install steps, `deploy/`, `Dockerfile` | [docs/install.md](docs/install.md) |
| Tests | [docs/testing.md](docs/testing.md) |

The documents are part of the interface. If your change makes a document wrong, change the
document in the same commit.

## 2. Repository layout

| Path | Contents |
|---|---|
| `build.rs` | Records the git commit the binary is built from (`SEIJI_COMMIT`, `seiji --version`) and the target triple (`SEIJI_TARGET`, the release files `seiji updater` installs). |
| `src/main.rs` | The `seiji` CLI: `serve`, `user`, `usage`, `tenant`, `doctor` (and `--cluster`), `cluster` (`init`, `import`, `nodes`, `status`, `drain`, `undrain`, `models`, `ca init`, `token`, `approve`, `remove`, `update`, `backup`, `restore`), `node` (`join`, `leave`), `release`, the root `updater`, the client commands `login`, `logout`, `token print`, `update` and `forward`, and the hidden root helpers. |
| `src/config.rs` | `seiji.json`: types, defaults, validation. |
| `src/store.rs` | The store: users, leases (the usage ledger), builds, runs, nodes, the model catalog, join tokens, the certificates issued to nodes and the deny list of node certificates, the rollouts of releases, the backups' claims, on SQLite or rqlite (one request API, two backends), the import of a SQLite file into rqlite, and the backup file of the store and its restore into an empty store. Month windows and token hashing. |
| `src/cluster.rs` | This host as a cluster node: the model catalog and the models the host offers, the node's capabilities, the heartbeat. |
| `src/admin.rs` | The admin operations of `seiji user`, `seiji usage` and `seiji cluster` `nodes`, `drain`, `undrain`, `models`, `token`, `approve`, `remove`, `update` and `backup`, shared by the CLI on the store's host and the `/v1/admin/…` routes that the CLI's `--remote` calls. |
| `src/ca.rs` | The cluster CA: `seiji cluster ca init` (offline root, enrollment CA), node key pairs and certificate requests, node certificates, the node id and serial of a peer certificate. Security-critical. |
| `src/node_api.rs` | The node API between nodes: its listener (mutual TLS with the cluster root, the deny list at every handshake, the `Seiji-Node-Api` version header, a server certificate read again when its files change), `/node/v1/ping`, the boot and call routes of a lease's home node, and the client with the address choice. Security-critical. |
| `src/join.rs` | Joining: the enrollment endpoint of the node that enrolls (`POST /node/v1/enroll`, its own server-only TLS listener, a join token), renewal (`POST /node/v1/renew` on the node API, and the hourly check of `seiji serve`), and `join::enroll`, the client that pins the root CA's SHA-256. Security-critical. |
| `src/host.rs` | The root commands of a node: `seiji cluster init`, `seiji node join`, `seiji node leave`, and `seiji doctor --cluster`. The host's side (services, tenant accounts, address discovery, `seiji` children as the daemon account) is behind `HostOps`; `SystemOps` is launchd or systemd. Security-critical. |
| `src/container.rs` | `seiji cluster run-control`, the control node in a container: the first start runs `host::init` with `ContainerOps` (the CA from secret files, no services, the admin token not shown), then it runs `rqlited` and `seiji serve` as children and stops them in order. |
| `src/routing.rs` | Placement of a new lease on a node, and routing of every request on a lease to its home node over the node API. |
| `src/pool.rs` | Admission, acquire and release, operations on a lease, the reaper, recovery. |
| `src/runs.rs` | Recorded runs (`run_actions`, `run_xctest`, `run_flow`), native device operations, logs, run lookup. |
| `src/actions.rs` | The `run_actions` step model: `Action`, `Selector`, validation, execution, `render_tree`, redaction. |
| `src/evidence.rs` | Evidence: copy-out from the tenant, manifest and SHA-256s, Markdown summary, step parsers, zip. |
| `src/storage.rs`, `src/storage/credentials.rs` | Storage: builds, run files and backups in an S3 bucket (`storage`), streaming uploads and downloads as signed URLs (`rusty-s3`) over `reqwest`, and the AWS credentials chain (environment, shared config files with `credential_process`, container, instance). |
| `src/backup.rs` | Backups of the store: the hourly backup with no leader (claim the hour, write, upload with its SHA-256, record, prune after `backup.keepDays`), `seiji cluster backup now`, and `seiji cluster restore` (checksum, then load into an empty store). |
| `src/devices.rs` | The `Devices` trait and `HostDevices`: lifecycle, input, captures, device ops, XCTest, crashes. |
| `src/ios.rs` | Command builders for `simctl`, AXe and `seiji-sim`, and the install, XCTest and crash scripts. |
| `src/jpeg.rs` | The JPEG of screenshots and run image previews: decode PNG or JPEG, fit in 2000 px, quality 85. |
| `src/simprefs.rs` | The preferences table that every iOS simulator on the host shares: `seiji serve` creates it with mode `0666`, `seiji doctor` checks it. macOS only. |
| `src/maestro.rs` | Maestro CLI calls with a driver port for each lease. |
| `src/exec.rs` | `Runner`: runs a command as a user's account, captures output or streams it to a file, kills or interrupts process groups. |
| `src/tenant.rs` | Root helpers and tenant account provisioning, for macOS and Linux. Security-critical. |
| `src/mcp.rs` | The MCP tools. |
| `src/http.rs` | axum router: `/mcp`, `/v1/apps`, `/v1/runs/…`, `/v1/me`, `/v1/admin/…`, `/v1/leases/{lease_id}/viewer`, `/v1/leases/{lease_id}/screenshot.jpg`, `/v1/leases/{lease_id}/forward` (WebSocket), `/healthz`, bearer auth. Merges the viewer routes. |
| `src/viewer.rs` | The viewer: viewer links, tickets and viewer sessions (in memory), the `/view/…` routes and cookie checks, the page's WebSocket, one shared `seiji-sim` helper per lease with per-viewer flow control, input under the op lock. Security-critical. |
| `src/viewer/` | The viewer page assets, embedded in the binary: `index.html`, `viewer.js` (WebCodecs decoding, WebRTC, touch, keys, the pipeline timings), `viewer.css`, and the viewer diagnosis, a developer tool: `diag.js` (the page's half) and `probe.html` (the page it opens on the device). `rtc.rs`: WebRTC for a viewer session (`str0m`, one UDP port per session). Security-critical. `pipeline.rs`: where a viewer's frames and input spend their time, for Stats and the log. `trace.rs`: the viewer trace. `recording.rs`: session recordings (video, events, OpenTelemetry spans, app log, summary). `mp4.rs`: the fragmented MP4 writer for the recordings' video. |
| `sim/` | `seiji-sim`, the Swift screen helper of the viewer: framebuffer capture, H.264 encoding, persistent HID input. Built with `swiftc` on the host ([sim/README.md](sim/README.md)). |
| `src/forward.rs` | `seiji forward`: the tunnel protocol (hello, OPEN, DATA and CLOSE frames), tunnel admission and the server loop on a loopback port, and the client end that dials one local port. |
| `src/client.rs` | The client commands on a developer's Mac: `login` (token into the keychain), `logout`, `token print`, `update` (brings the CLI and the Tern plugin to the server's commit), and `forward` (picks the lease, runs the tunnel, points the app at it). |
| `src/release.rs` | Release manifests: the `release-manifest.json` type, its minisign signature check against a pinned public key, and the version checks. |
| `src/updater.rs` | The root updater `seiji updater`: its root-owned config (`updater.json`), one check (verify, decide, download, atomic install, restart, health, rollback), and the daemon's question socket (`<dataDir>/run/update.sock`), where the updater asks about a verified release. Security-critical. |
| `src/rollout.rs` | The rollout of a release over the cluster: the daemon's answer to its updater (the `rollout` row, the turn, the drain) and the rollout job (health, soak, the next turn, the pause of a turn held too long). |
| `release/` | `signing.pub`, the release public key the binary pins (a placeholder until the operator commits the real one), and `requirements.json`, the `updates_from` and host minimums of the next release. |
| `tern-plugin/` | The Tern plugin: `plugin.toml`, `host.luau`, `window.luau`, `styles.css`, `lib/*.luau`. |
| `tests/common/mod.rs`, `tests/common/db.rs`, `tests/common/s3.rs` | Test harness: real HTTP and MCP, `FakeDevices` (a login screen and a fake screen helper), a stub `maestro`, several nodes on one store (`start_nodes`); the store a test runs on (`TestDb`, `SEIJI_TEST_STORE=rqlite`) and a throwaway `rqlited`; the S3-compatible server of the storage tests (`SEIJI_TEST_S3_URL`, or `minio` on `PATH`). |
| `tests/e2e.rs`, `tests/runs.rs` | End-to-end tests: leases and billing; recorded runs and evidence. |
| `tests/viewer.rs`, `tests/tern.rs` | The viewer; the Tern plugin in a headless Tern (skips without `tern` on `PATH`). |
| `tests/forward.rs` | `seiji forward`: the tunnel end to end, its refusals, and the real CLI pointing the app. |
| `tests/release.rs`, `tests/fixtures/release/` | `seiji release verify` against a manifest signed with throwaway test keys. |
| `tests/updater.rs` | The root updater against a release server in the test, with keys the test makes, a daemon's question socket and a fake service manager. |
| `tests/rollout.rs` | The rollout of a release over three nodes in one process with fake updaters: one node at a time, canaries first, no lease ended, the pauses, `seiji cluster update`. |
| `tests/store.rs` | The store's single-request writes against `Store` directly, on SQLite and rqlite: admission races and refusals, `end_lease`, `remove_user`, migrations; a three-node rqlite, mutual TLS, `seiji cluster import`, answers a follower lost, the foreign-key check. |
| `tests/admin_api.rs` | The admin API of the CLI: each route for an admin and `403` for others, tokens shown once, and the real CLI with `--remote`. |
| `tests/cluster.rs` | Nodes, the heartbeat, the model catalog and drain, placement and routing between nodes, with several nodes in one process. |
| `tests/node_api.rs` | The node API: refusals without a certificate, with another CA's, with a revoked one, without or with another version header; a valid peer gets through. |
| `tests/join.rs` | Joining a control node in the test: the pinned root (a wrong pin never sends the token), a used or made-up token refused, the node API taking the new certificate, only `/enroll` without a certificate, renewal and its reload without a restart, approval, and removal cutting the node off; `cluster init`, `node join` (pending until approved), `node leave` and `doctor --cluster` with a fake host (`FakeOps`). |
| `tests/storage.rs` | Builds and run files in S3 between two nodes: a build installed on a node that did not receive it, a run read through a node that did not run it, retention on any node, files that wait while the bucket is unreachable, the `storage` config checks. |
| `tests/backup.rs` | Backups and restores: a restore into an empty SQLite file and rqlite brings back users, the ledger and runs; the refusals (a target that is not empty, a wrong checksum); one claim per backup; with a bucket, one upload per hour, pruning, `seiji cluster backup` local and `--remote`. |
| `assets/` | Logo: `logo-mark.svg`, `logo-light.svg`, `logo-dark.svg`. |
| `deploy/` | Example config, sudoers rule, launchd plists and systemd units of the daemon and the root updater; `deploy/k8s/`, the control node in Kubernetes (a kustomize base and the `tailscale`, `mesh` and `lan` overlays). |
| `scripts/` | `ci-linux-root.sh`: the root test of the Linux root helpers (CI runs it with sudo). `release-manifest.sh`: writes a release's `release-manifest.json` (the release workflow runs it). |
| `Dockerfile`, `.dockerignore`, `compose.yaml` | The control node image: `seiji` and a pinned `rqlited`, non-root, read-only root filesystem ([docs/install.md](docs/install.md#container-image)); the control node with Docker Compose. |
| `.github/workflows/` | `ci.yml` (fmt, clippy, tests on macOS and Linux, the `seiji-sim` build on macOS, and the Linux root test); `image.yml` (builds the image and runs `.github/image-smoke.sh`, then `.github/control-smoke.sh` on a plain host and in kind, with `.github/kind/`); `release.yml` (on each published release: `seiji` for macOS and Linux, `seiji-sim`, the Tern plugin, with SHA-256 files, the release manifest signed in the `release` environment, the image on GHCR, and its copy in an optional ECR mirror). |
| `docs/` | User and operator documentation. |

## 3. Commands

| Task | Command |
|---|---|
| Build | `cargo build` |
| Build the screen helper | `swiftc -O -swift-version 5 -o target/seiji-sim sim/*.swift -framework VideoToolbox -framework CoreMedia -framework CoreVideo -framework IOSurface -framework Accelerate` |
| Run all tests | `cargo test` |
| Run one test | `cargo test --test e2e enforces_concurrency_capacity_and_ownership` |
| Run the store on rqlite | `SEIJI_TEST_STORE=rqlite cargo test --test store --test e2e --test admin --test admin_api --test runs --test cluster --test node_api --test join --test rollout --test storage --test backup` (needs `rqlited` on `PATH`; the storage and backup tests also an S3-compatible server, [docs/testing.md](docs/testing.md#s3-for-the-storage-tests)) |
| Lint | `cargo clippy --all-targets -- -D warnings` |
| Format | `cargo fmt` (check with `cargo fmt --check`) |
| Run locally | `cargo run -- serve -c seiji.json` with `isolation.mode` `"shared"` |
| Check a real host | `seiji doctor <user> --platform ios` |

The tests need no simulator, no Xcode and no network; they replace `seiji-sim` with a fake. Seiji
builds on macOS and Linux. On Linux it serves Android only: the simulators' preferences table is
left out. The Linux CI job also runs the root helpers as root (`scripts/ci-linux-root.sh`).

## 4. Rules that you must obey

### 4.1 Language

- Write all code, comments, documentation, commit messages, log events and user-facing text in
  English.
- Write short sentences. Use the active voice. Use one term for one thing in all files. The terms
  are in [docs/glossary.md](docs/glossary.md).

### 4.2 Privilege boundary

These rules protect the host. A change that breaks one of them is a security bug.

- The daemon never runs as root. Only `seiji exec-as`, `seiji exec-drop`, `seiji kill-as`,
  `seiji tenant provision`, `seiji updater` and the root commands of a node (`seiji cluster
  init`, `seiji node join`, `seiji node leave`) run as root. Those three leave everything that
  needs the store to `seiji` children as the daemon account ([docs/security.md](docs/security.md#the-root-commands-of-a-node)).
- The root helpers never read `seiji.json` or any other file that the daemon account can write.
  Everything that decides who a tenant is, is fixed in `src/tenant.rs`: the group
  `TENANT_GROUP` (`seiji-tenants`), uid 501 or higher (1000 on Linux), and not a member of an
  admin group (`admin`, gid 80, on macOS; `sudo`, `wheel`, `adm` and the root group on Linux).
- Every root helper calls `validate_tenant` before it acts. Do not add a root path that skips it.
- `seiji updater` runs from launchd or systemd, never through sudo. It reads only its root-owned
  `updater.json` (`updater::load` refuses it otherwise) and the signed release. The daemon's
  answer on the question socket decides only when it installs. No code path may let the daemon
  choose what gets installed: the version, the files or where they go.
- `exec-drop` drops privileges with `initgroups`, `setgid`, `setuid`, in that order, and then
  checks that `setuid(0)` fails. It writes the pidfile only after the drop. Keep this order.
- Do not add a new sudoers entry or a new root subcommand without a review of
  [docs/security.md](docs/security.md) and an update to it in the same change.
- Every command for a user's device goes through `Runner` (`src/exec.rs`). Do not call
  `std::process::Command` or `tokio::process::Command` for device work anywhere else.
- Pass arguments to shell scripts as positional parameters (`CmdSpec::sh(script, args)`). Never
  format user input into a script string.

### 4.3 Credentials

- A token is shown once, at `user add` or `user rotate-token`. The database stores only its
  SHA-256. The server never logs, prints or returns a token after that.
- On a developer's Mac, `seiji login` keeps the token in the macOS login keychain, never in a
  file. Only `seiji token print` prints it, for the signed-in user and the Tern plugin.
- Never put a token in a command line, an environment variable of a device process, or a file
  in a workspace.
- A test uses the tokens that the test itself creates.

### 4.4 Billing and admission

- The `leases` table is the only source of usage. Do not add another counter.
- Admission is atomic: `Store::admit` checks the user, budget, concurrency and capacity and
  inserts the `booting` lease in one store request. Do not move a check out of that request.
  `Pool.admission` guards port selection up to the insert; do not release it in between.
- A `Store` write method never reads, decides in Rust, then writes. Put the condition into the
  SQL: `WHERE`, `RETURNING`, or a named `CHECK` assertion (see `assertion` in `src/store.rs`).
- A lease ends exactly once, through `Store::end_lease`. Only the caller whose `end_lease`
  returns `true` destroys the device, when the device is on its node. The exceptions are the
  boot in `Pool::admit_here`, which deletes the device it made when it stops, whoever ended the
  lease, because only it knows the device then; and the home node, which deletes the device of
  a lease that another node ended (`worker_lost`, a lost boot answer) or that it stops when it
  fences itself, because only it reaches the device. A device is deleted once: the runtime
  holds it until one caller takes it (`LeaseRuntime::take_device`).
- A failed boot is not billed (`boot_failed`, `billable = 0`). Every other end reason is billed.
- New end reasons are part of the interface. Add them to [docs/concepts.md](docs/concepts.md)
  and [docs/glossary.md](docs/glossary.md).

### 4.5 Devices

- Seiji deletes only what it made: simulators named `seiji-<lease id>`, emulators on a console
  port in `android.consolePortRange`, and lease directories. Never delete or shut down any other
  device.
- One device has at most one operation at a time (the lease's `op` lock). Two Maestro processes
  on one device break each other.
- Every lease has its own driver port. Do not use `maestro mcp`: it fixes the iOS driver port at
  22087.
- A lease belongs to one user. Resolve leases only through `Pool::resolve`, which checks the
  owner. The one exception is `Pool::admin_lease`, for an admin's viewer link; its callers check
  `adminUsers` first.

### 4.6 Evidence

- Files a tenant writes are untrusted. The daemon reads them only through `evidence::copy_out`,
  which reads each file as the tenant, cleans its path with `clean_relative` and applies the
  byte budget. Do not open a path in a tenant's directory from the daemon.
- Serve only files that a run's manifest lists, plus `manifest.json`, and only to the run's
  owner. Every new route or tool that returns run files goes through `Pool::run_file` or
  `Pool::run_manifest`.
- Secrets stay out of evidence and command lines. Typed text and APNs payloads reach the tool
  through stdin files. `type` steps with `secret: true` are stored through `Action::redacted`.
  `run_flow` keeps only env keys. A new input that can carry a secret needs the same treatment.
- Every byte a run keeps counts against `evidence.maxBytesPerUser`. Do not write evidence that
  bypasses the run's budget.
- The manifest schema is `seiji.run.v1`. Adding a field is fine; renaming or removing one needs
  a new schema version.

### 4.7 Change discipline

- Make the smallest change that solves the task. Do not refactor code that the task does not
  need.
- Do a clean cutover. Remove the old code path, aliases and dead tests in the same change.
- Do not add a dependency without a clear need. Commit `Cargo.lock`.
- A new config key needs a default or a validation error, and a row in
  [docs/configuration.md](docs/configuration.md). `deny_unknown_fields` stays on every config
  struct.

### 4.8 Tests

- A bug fix comes with a test that fails before the fix.
- A test checks behavior that a user or an operator can see: a tool result, an HTTP status, a
  row in the ledger, a device that was or was not destroyed. Do not test private wiring, log
  text or source text.
- Tests are deterministic and isolated. Use `FakeDevices` and the stub `maestro` in
  `tests/common/mod.rs`. Do not depend on the network, a simulator or test order.
- Code that only a real host can exercise (`HostDevices`, the root helpers) is verified with
  `seiji doctor` on a Mac. Say so in the pull request.
- Before you finish, run `cargo test`, `cargo clippy --all-targets -- -D warnings` and
  `cargo fmt --check`. Do not finish with a failure.

## 5. Commits and pull requests

- One commit has one purpose. Write the subject in the imperative mood, 72 characters or less,
  with a type prefix: `feat:`, `fix:`, `docs:`, `test:`, `refactor:`, `chore:`.
- The body says what changed and why. It does not repeat the diff.
- A pull request links its issue, says how you verified the change (tests, and `seiji doctor`
  output for host code), and lists the risks.

## 6. When you are not sure

- Read the code and the documents first. Most answers are there.
- If a requirement is not clear, stop and ask. Do not guess about privileges, credentials,
  billing or public interfaces.
