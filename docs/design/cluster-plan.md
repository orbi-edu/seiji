# Plan: building the cluster

> **Status:** in progress. This file is the source of truth for the work on [cluster.md](cluster.md):
> what is done, what comes next, and how each step is built and checked. Each step is one pull
> request, and that pull request updates the [Progress](#progress) table. Someone who picks the
> work up with no other context starts at [How to work on this plan](#how-to-work-on-this-plan),
> then [Progress](#progress).

## Contents

- [How to work on this plan](#how-to-work-on-this-plan)
- [Progress](#progress)
- [Milestones](#milestones)
- [Decisions taken for the plan](#decisions-taken-for-the-plan)
- [Shared contracts](#shared-contracts)
- [Cluster](#cluster)
- [Linux](#linux)
- [Control node](#control-node)
- [Releases and updates](#releases-and-updates)
- [Infrastructure](#infrastructure)

## How to work on this plan

1. **Read first:** [AGENTS.md](../../AGENTS.md), [cluster.md](cluster.md), then the step below.
   AGENTS.md rules apply to every step: English, short sentences, docs in the same pull request,
   a test that fails before a bug fix, the privilege boundary, the billing rules.
2. **One step, one branch, one pull request.** Branch `cluster/<step>-<slug>`, for example
   `cluster/c1-async-store`. A step may split into several pull requests when it is large; each
   leaves `main` working.
3. **Before every push:** `cargo build --locked --bin seiji` (it catches code that compiles only
   with the features that dev-dependencies turn on), `cargo fmt --check`,
   `cargo clippy --all-targets --locked -- -D warnings`, `cargo test --locked`, and the rqlite pass
   of [testing.md](../testing.md) (`SEIJI_TEST_STORE=rqlite`, the test files it lists). All pass,
   except two Tern tests that fail on `main` on some machines whose Tern browser asks for a passkey
   (`admin_watches_another_users_device_from_the_users_tab` and
   `the_panel_opens_the_screen_beside_it_and_releases_the_device`); a step does not fix or skip
   them. CI runs them only where `tern` is installed. The S3 tests run against a fake S3 inside
   the test process, everywhere.
4. **The single-host mode keeps working at every step.** Without a `cluster` section, `seiji
   serve` behaves as before the step. Existing tests change only when the behavior they check
   changes on purpose.
5. **Interfaces are part of the step.** A new MCP argument or field goes into
   [mcp.md](../mcp.md); a config key into [configuration.md](../configuration.md); a command into
   [cli.md](../cli.md); an end reason into [concepts.md](../concepts.md) and
   [glossary.md](../glossary.md); a root command or a trust change into
   [security.md](../security.md).
6. **Infrastructure steps (I1–I5) change real hosts, Kubernetes or Cloudflare.** Each needs the
   operator's approval right before it runs. Code steps never change production.
7. **Progress:** the step's pull request sets its row in [Progress](#progress) to `done` with the
   pull request number, and writes down anything the next steps must know under the step's
   **Notes**.

## Progress

| Step | Status | Pull request | Notes |
|---|---|---|---|
| Design | done | #44 | [cluster.md](cluster.md) |
| C1 | done | #47 | Backend is the private `Sqlite` in `store.rs` (`Stmt::new(sql, params)`, `Value` with `From` for `i64`, `bool`, `&str`, `String`, `Option<T>`). Store helpers: `query`, `execute_one` (one statement, no transaction), `db.execute(stmts, transaction)`. Decoders: `i64_at`, `opt_i64_at`, `text_at`, `opt_text_at`, `first`, `decode`. `rows_affected` uses `changes()`; `returning` is filled when the statement yields columns. Still read-then-write for C2: `add_user` (seat count, then `INSERT … RETURNING` in a transaction), `remove_user` (id and active-lease checks, then four deletes in one transaction), and the evidence quota in `Pool::record` (stored bytes are read before the reservation lock, which is a std mutex). `Store::open` and migrations stay sync on the raw connection. |
| C2 | done | #49 | `assertion(name, cond, params)` in `store.rs` gives the three statements of a named check; `cond` is a one-column `SELECT`, and no row counts as false. `Sqlite::execute` turns the error text `CHECK constraint failed: <name>` into `CheckFailed(name)`; `failed_check(&err)` reads it back. `Store::admit(lease, capacity)` is the whole admission (checks `user_exists`, `user_enabled`, `budget_left`, `concurrency_left`, `capacity_left`, `console_port_found` for Android, then the insert); a refusal reads the store again only for the message. `Pool::acquire` resolves the account before the lock; the lock covers active leases, port choice, `admit` and the runtime insert. `set_admin_limits` no longer takes the lock. `Store::open` is async and migrates through `db.execute`: `SCHEMA` is the first release, `MIGRATIONS[i]` raises `meta.schema_version` from `i` to `i + 1` (now 3; 2 is the partial unique port indexes). Append only. Evidence: a tokio `evidence_gate` serializes reservations, which read the reserved bytes before the stored bytes (may double count a run that ends in between, never misses one). **C3:** rqlite must run, in one transactional `/db/execute`: `CREATE TEMP TABLE` / `INSERT` / `DROP TABLE` (temp tables roll back with the request), named `CHECK` failures with the same error text, `RETURNING` (`end_lease`, `add_user`, `remove_user`, `take_*`), DDL (`ALTER TABLE`, `CREATE INDEX`), and `pragma_table_info` (the `meta` bootstrap). **C4:** with `leases.node_id`, a new migration replaces `leases_driver_port` and `leases_console_port` with indexes on `(node_id, port)`; `meta` is a key/value table for further keys. |
| C3 | done | #52 | `store` section (`kind`, `url`, TLS files); `Store::open(&Config)`; reads `level=weak`; writes retried only when provably not run; tests pick the backend with `SEIJI_TEST_STORE`; see [C3 notes](#c3-rqlite-backend) |
| C3b | done | #56 | Review fixes of the rqlite backend: a write rqlite may have applied is an `OutcomeUnknown`; `admit` ends such a lease unbilled, `end_lease` settles with a strong read; idempotent writes go again; reads wait out a forwarding error; the foreign-key check asks the local node; see [C3b notes](#c3-rqlite-backend) |
| C4 | done | #54 | Schema 4: `leases.node_id` (default `local`), `nodes`, `models`, ports unique per `(node_id, port)`. `src/cluster.rs`: `ModelSpec`, `CatalogModel`, `Capabilities`, `Pool::refresh_catalog`/`offered`/`catalog_model`, `cluster::start`. Admission asserts `node_active` and counts capacity per node; recovery, reaper and shutdown act on the node's own leases. Also fixes the C2 acquire/release race. See [C4 notes](#c4-nodes-heartbeat-and-the-model-catalog) |
| C5 | done | #55 | Schema 5: `revoked_certs`. `src/ca.rs` (`init`, `node_request`, `sign_node`, `peer_identity`), `src/node_api.rs` (`start`, `Client`, `Peer`, `/node/v1/ping`), config `cluster.nodeApi` (`listen`, `caFile`, `certFile`, `keyFile`); see [C5 notes](#c5-cluster-ca-and-the-node-api) |
| C6a | done | #61 | Control-node side of joining: join tokens, the enrollment endpoint on its own server-only TLS listener, renewal on the node API with hot reload, `cluster token\|approve\|remove`, and `join::enroll` for C6b. Schema 6. See [C6a notes](#c6a-join-tokens-enrollment-renewal-approve-remove) |
| C6b | done | #63 | `src/host.rs`: `cluster init`, `node join`, `node leave`, `doctor --cluster`, host side behind `HostOps` (`SystemOps` = launchd/systemd); store work as `seiji` children of the daemon account; enrollment allowed on any role; the store's rqlite client reloads after a renewal. Not run on a real host yet. See [C6b notes](#c6b-starting-and-joining-a-host) |
| C7 | done | #60 | `src/routing.rs`: placement (`Pool::acquire`), `home_of`/`on_peer`; node API `POST /node/v1/leases/{id}/boot` and `…/call` (`LeaseOp`, `LeaseTool`, `Answer`); the home node runs the admission; forward `307`; `dial_order`; see [C7 notes](#c7-placement-and-routing) |
| C8 | done | #62 | Activity in `LeaseRuntime` (`Pool::record_activity`, `Pool::touch`); `last_activity_at` written at most every 30 s (`ACTIVITY_WRITE_EVERY`) and at release; the idle check takes the later of memory and store; see [C8 notes](#c8-activity-on-the-home-node-split-reaper) |
| C9 | done | #62 | Schema 7 (retention claims, `apps.node_id`). `Pool::end_lost_nodes`, `sweep_ended`, `fence`, `retention`; `cluster::spawn_jobs`; the heartbeat fences and rejoins; stuck `booting` leases end `boot_failed`; `worker_lost` documented; see [C9 notes](#c9-lost-nodes-and-cluster-jobs-with-no-leader) |
| C10 | done | #65 | Schema 9 (`apps.object_key`, `runs.object_key`, after R4's schema 8). Top-level `storage` section; `src/storage.rs` (`rusty-s3` signed URLs over `reqwest`, the AWS credentials chain); uploads with a local fallback and `Pool::upload_pending`; any node reads stored builds and runs; retention on any node for stored items. Tested against MinIO; a real bucket at I5. See [C10 notes](#c10-builds-and-evidence-in-s3) |
| C11 | done | #58 | `/v1/admin/…` for users (add, remove, quota, disable/enable, token), usage, nodes (list, drain, undrain), models; `--remote` on `seiji user`, `usage`, `cluster nodes\|drain\|undrain\|models`. Join-token endpoints come with C6, rollouts with the updater steps. See [C11 notes](#c11-admin-api-and-a-remote-cli) |
| L1 | done | #48 | Linux hosts need `zip` for `evidence.zip`; see [L1 notes](#l1-linux-build-of-the-android-path) |
| L2 | done | #51 | Linux tenants: uid ≥ 1000, primary group `seiji-tenants`, homes in `/home`; `deploy/seiji.service`; see [L2 notes](#l2-linux-root-helpers-and-services) |
| K1 | done | #50 | Image `ghcr.io/<repo>:<tag>`; first-start `cluster init` and the rqlite join test moved to K2; see [K1 notes](#k1-container-image) |
| K2 | done | #66 | `seiji cluster run-control` (`src/container.rs`): `host::init` with `ContainerOps`, rqlited as a child; `compose.yaml`; `deploy/k8s/` base and `tailscale`, `mesh`, `lan` overlays; `image.yml` runs the image, a plain host and kind; see [K2 notes](#k2-control-node-packaging) |
| K3 | done | #68 | Schema 10 (`backups`). `src/backup.rs` (hourly job with no leader, `take_now`, `restore`); top-level `backup` (`enabled`, `keepDays`); `seiji cluster backup now\|list` (local and `--remote`, `GET`/`POST /v1/admin/backups`), `seiji cluster restore <file\|key> --into <url\|path>`; the runbook in install.md. A real bucket at I5. See [K3 notes](#k3-backups) |
| K4 | done | #75, #76 | `seiji cluster run-control --import <file> --import-node <id>` (`SEIJI_IMPORT`, `SEIJI_IMPORT_NODE`): the first start loads a single host's `seiji.db` instead of adding the first admin; its `local` rows go to the import node, the id the host joins with; `seiji cluster import --node`; a start killed during the import leaves `import-unfinished`, and the next one imports again (#76). See [K4 notes](#k4-control-node-import) |
| R1 | done | #46 | dry run: `gh workflow run release.yml -f tag=v0.6.0` (default `dry_run=true`) |
| R2 | done | #53 | dry run signs with a key made for the run. The release key is set up: `release/signing.pub` is the real key (ID `D3313720CDB4575B`), and the `release` environment holds `RELEASE_SIGNING_KEY` behind one required reviewer, with no administrator bypass ([security.md](../security.md#release-signing)); see [R2 notes](#r2-signed-manifest) |
| R3 | done | #57 | `seiji updater` (one check per run) and the daemon's question socket `<dataDir>/run/update.sock`; not run as root on a real host yet; see [R3 notes](#r3-root-updater) |
| R4 | done | #64 | Schema 8: `rollout`. `src/rollout.rs` (`Pool::rollout_turn`, `Pool::rollout_job`); the updater now asks with a `Question` (version, commit, schema, `skipped`); `cluster.updates`; `seiji cluster update status\|approve\|pause\|resume\|abort` (local and `--remote`); see [R4 notes](#r4-cluster-rollout) |
| I1–I5 | not started | | each needs approval before it runs |

## Milestones

| Milestone | Steps | What works at the end |
|---|---|---|
| M1. Foundation | C1, C2, L1, R1 | One host as today, on async and single-request writes; Seiji builds on Linux; releases carry binaries |
| M2. Replicated store | C3, C4, K1 | The state lives in rqlite; nodes publish what they run against a model catalog; a control node image exists |
| M3. Join | C5, C6, K2, I2 | A cluster starts with `seiji cluster init`; the control node runs on a plain host, in a container or in Kubernetes; a host joins with `seiji node join` over Mesh, a tailnet or a LAN |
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

Until the operator chooses otherwise, the plan uses these defaults. Each can change without
redoing a step.

| Decision | Default | Changes when |
|---|---|---|
| Third vote | a control node; it runs anywhere (the first one runs in Kubernetes) | a second control node in another failure domain |
| Node network | Cloudflare Mesh; Tailscale and LAN are built and tested too | the operator picks Tailscale |
| Update mode | `approve`: a person starts each rollout | the first releases went through without trouble; then `auto` |
| Canary | the node with the fewest active leases when the rollout starts (`cluster.updates.canary` empty) | the cluster grows |
| Isolation on Linux | `shared` first | a second team uses Android |
| Builds and evidence | in S3 with a `storage` section (C10); on the node's disk without it | the bucket exists (I5): add `storage` to every node |
| Versions | one version for the binary, the plugin and the release tag (`vX.Y.Z`) | never |

## Shared contracts

These shapes are fixed early so that later steps build on them. A step that must change one says
so in its pull request and updates this section.

### The store request API (C1)

All SQL goes through two calls on an internal backend, so the SQLite file and rqlite run the same
statements:

```rust
pub struct Stmt { pub sql: &'static str /* or String */, pub params: Vec<Value> }
pub enum Value { Null, Integer(i64), Real(f64), Text(String), Blob(Vec<u8>) }
pub struct Rows { pub rows: Vec<Vec<Value>> }          // one per query, columns by index
pub struct Exec { pub rows_affected: u64, pub last_insert_id: i64, pub returning: Rows }

async fn query(&self, stmt: Stmt) -> Result<Rows>;
async fn execute(&self, stmts: Vec<Stmt>, transaction: bool) -> Result<Vec<Exec>>;
```

- A statement that fails rolls back its whole request when `transaction` is true.
- No `Store` method reads, decides in Rust, then writes. A condition goes into the SQL
  (`INSERT … SELECT … WHERE`, a `CHECK` assertion on a temporary table, `RETURNING`).
- Rows decode by column index through small helpers (`i64_at`, `opt_text_at`, …), the same for
  both backends.
- Time comes from Rust (`now()`) as a parameter, as today, except where a step says the database
  clock decides (heartbeats and lost-node checks use `unixepoch()`).

### Assertions

A condition that must abort a request uses a named `CHECK` on a temporary table, so the error says
which check failed and both backends behave the same:

```sql
CREATE TEMP TABLE _assert (ok INTEGER NOT NULL, CONSTRAINT budget_left CHECK (ok));
INSERT INTO _assert (ok) VALUES (COALESCE((SELECT …), 0));
DROP TABLE _assert;
```

The `COALESCE` makes a `SELECT` without a row fail the check instead of passing it. The store
(`assertion` and `failed_check` in `src/store.rs`, since C2) maps a failed named constraint to
the user-facing error Seiji shows today.

### Node identity

`cluster.nodeId` is the node's id in every table (`leases.node_id`, `nodes.id`). Without a
`cluster` section the node id is `local`.

### The node API (C5)

`/node/v1/…` on its own listener, mutual TLS with the cluster CA, a `Seiji-Node-Api: 1` header on
every request and response. A request on behalf of a user carries the user id; the receiving node
re-reads the user from the store and runs today's checks.

## Cluster

### C1. Async `Store` behind the request API

Behaviour does not change.

- **Build:**
  - `src/store.rs`: an internal backend with `query` and `execute` ([Shared contracts](#the-store-request-api-c1));
    the SQLite backend runs them on a blocking thread (`tokio::task::spawn_blocking`) over the
    one connection behind a mutex; every public `Store` method becomes `async` and goes through
    the backend.
  - Callers in `src/pool.rs`, `src/runs.rs`, `src/mcp.rs`, `src/http.rs`, `src/viewer.rs`,
    `src/forward.rs`, `src/main.rs` (CLI commands get a runtime) and `tests/` await them.
  - Multi-step methods (`add_user`, `remove_user`, migrations) keep their logic in this step but
    run through `execute` with `transaction = true` where they write.
- **Tests:** the whole suite, unchanged.
- **Done:** the suite passes; `Store` has no method that holds the SQLite connection across an
  `await`.

### C2. One logical change, one request

- **Build:**
  - Admission: one `execute` request with named assertions for the user (exists, enabled),
    budget (unless unlimited), `maxConcurrent` and the platform's capacity, then the `INSERT` of
    the `booting` lease. The admission lock stays; it now guards only port selection.
  - `end_lease`: `UPDATE … WHERE id = ? AND status != 'ended' RETURNING id`; `true` when a row came
    back.
  - `remove_user`: an assertion that the user has no active lease, then the deletes, in one
    request.
  - `add_user`: the seat check as an assertion.
  - Migrations: a `meta` table with `schema_version`; each migration is one request that checks
    and raises it.
  - A partial unique index on active leases' driver ports.
- **Tests:** two admissions for the last slot, raced through the store with no lock, give one
  lease and one "host is full"; a budget, a concurrency and a disabled-user refusal return
  today's messages; `end_lease` called twice returns `true` once.
- **Done:** the suite passes, plus the new tests.

### C3. rqlite backend

- **Build:**
  - `src/store.rs`: an rqlite backend over HTTP (`reqwest`, already a dependency):
    `/db/execute?transaction` for writes, `/db/query?level=weak` for reads (decisions happen
    inside writes, never on a read); JSON values mapped to `Value`; per-statement errors mapped
    like SQLite's; optional mutual TLS.
  - Config: a `store` section (`kind: "sqlite" | "rqlite"`, URL, TLS files), default SQLite at
    today's path; [configuration.md](../configuration.md).
  - `seiji cluster import <seiji.db>`: loads a SQLite file into an empty rqlite (`/db/load`).
- **Tests:** the store tests run on both backends (rqlite when `rqlited` is on `PATH`, skipped
  otherwise); a three-node `rqlited` on one machine keeps serving after one voter is killed. CI
  installs a pinned `rqlited` and runs both.
- **Done:** both CI runs pass.
- **Notes:**
  - Backends: `enum Backend { Sqlite, Rqlite }` in `store.rs` behind the unchanged `query` and
    `execute`; every `Store` method runs on both. `Store::open(&Config)` picks one;
    `Store::open_sqlite(&Path)` and `Store::open_rqlite(&config::Store)` open one directly (tests,
    the C4 harness). `config.store` is top-level (`config::Store`, `StoreKind`), not inside
    `cluster`.
  - Reads are `level=weak` (the leader answers after checking it leads). A store method that must
    see the latest state puts its condition into a write (assertion, `WHERE`, `RETURNING`).
  - Retry rule (`Retry` in `store.rs`, 5 s, backoff to 500 ms): a read after any connection error,
    lost answer, `503` or `200` with a top-level `error`; a write only after a connect error or
    `503 leader not found` (rqlite answers that before Raft sees the request); an idempotent write
    like a read. During a leader change a follower may still forward to the dead leader, so a few
    writes fail before a new leader is known (the three-node test retries at test level). See
    **C3b** below for writes that may have run.
  - Without `?transaction`, rqlite runs the statements after a failed one: send one statement per
    request without a transaction (as `execute_one` does).
  - Values go out with `serde::Serialize` for `Stmt` (`[sql, params…]`) and `Value` (BLOB as a
    byte array) and come back with `blob_array`. JSON has one number type: a number is an INTEGER
    unless the column's declared type has REAL affinity or it has a fraction. rqlite leaves
    `rows_affected` out of a `RETURNING` result; the store counts the returned rows instead.
    `last_insert_id` is 0 there.
  - Verified on rqlite 10.10: `CREATE TEMP TABLE` / named `CHECK` / `DROP TABLE` in one
    transactional request (the error text is the same as SQLite's, and the temp table rolls back),
    `RETURNING`, `ALTER TABLE`, partial unique indexes and `pragma_table_info` (the `meta`
    bootstrap). `rqlited` must run with `-fk`; `Store::open` refuses one without foreign keys.
  - `seiji cluster import`: `VACUUM INTO` a temp copy (consistent, WAL included), refuses a file
    without `users` and a non-empty rqlite (any row in `sqlite_master`), `/db/load`, then the
    migrations. `Cmd::Cluster { config, cmd: ClusterCmd }` and `cluster_cmd` in `src/main.rs` take
    the other `cluster` subcommands.
  - Tests: `tests/common/db.rs` has `TestDb` (the SQLite file or a fresh `rqlited`), `Rqlited`
    (free ports, temp dir, `-fk`, killed on drop; `start(id, join)` joins by Raft address;
    `start_with(id, join, Some(Tls), fk)` for HTTPS with client certificates or without `-fk`)
    and `rqlite_available()`.
    `setup` honours `SEIJI_TEST_STORE=rqlite` (one `rqlited` per test; it fails without
    `rqlited`); `env.db.exec`/`exec_batch`/`query_i64` replace direct `rusqlite` writes in tests.
    `tests/store.rs` runs its tests as `<name>::sqlite` and `<name>::rqlite` (`on_both_backends!`).
  - CI: the Linux job installs `rqlited` 10.10.2 (the Dockerfile's amd64 checksum; bump both
    together) before `cargo test`, then runs `SEIJI_TEST_STORE=rqlite cargo test --test store
    --test e2e --test admin --test runs`. The macOS job skips the rqlite tests.
  - **C4:** a new table or migration needs nothing per backend; run the rqlite pass after
    adding it. `unixepoch()` in a write is pinned by rqlite to the sending node's clock.
  - **C5/C6:** the `rqlited` that `cluster init` and `node join` install needs `-fk`, and on a
    device host `-http-verify-client` with the node's certificate as `store.certFile`: tenant
    processes reach loopback ([security.md](../security.md#filesystem-layout-and-permissions)).
  - **C3b (review fixes):**
    - `Rqlite::post` takes each attempt with `take_attempt` (unit-tested): `Again`, `Final`, or
      `Unknown` for a write that may have applied (a lost answer, a `200` with a top-level
      `error`, a `5xx` other than `503 leader not found`). `4xx` is final: rqlite did not run it.
      A write that may have applied fails with the private `OutcomeUnknown` (`outcome_unknown(&e)`).
    - `Retry::Idempotent` (`Store::execute_idempotent`, `Backend::execute_idempotent`) sends again
      after `Unknown`: `mark_ready`, `set_device_id`, `touch_lease`, the user setters,
      `heartbeat`, `set_node_state`, `set_models`, `finish_run`, `set_run_bytes`, the schema and
      migrations. A new write that has the same effect twice should use it; any other write keeps
      `execute_one` and handles `OutcomeUnknown` or documents it.
    - `Backend::query_strong` (`level=strong`) after an unknown outcome; `Store::applied(err, sql,
      params, row)` turns a strong read that finds a row into success (`add_user` by token hash,
      `rotate_token`, `insert_app`, `insert_run`, `remove_model`). `end_lease` counts `ended` with
      its reason, `ended_at` and billing as its own and sends again while the lease is active
      (three tries). `admit` ends the lease unbilled as `boot_failed` (`undo_admission`) after an
      unknown outcome or a failed read of the owner; `Pool::acquire` no longer ends it. `release`
      reads the owner before `end_lease`, so an ended lease always gets its device deleted.
    - Left as errors (architecture.md, Store backends): `remove_user`, `take_*` (files of the
      deleted rows stay), `seed_models`, `fail_running_runs`, `/db/load`.
    - `require_foreign_keys` reads with `level=none`. The test harness checks `/status`
      (`store.dir` under the node's temp dir) after `/readyz`, so it never takes another test's
      `rqlited` on a reused port. `Rqlited::front` (a fake follower with `Fault`s) and
      `setup_on(TestDb, capacity)` test the outcomes.
    - **C8/C9:** when `undo_admission`'s own `end_lease` fails (no leader for longer than the
      retries), the lease stays `booting` and billed until `max_lease_duration` or a restart. A
      sweep of such leases cannot rely on the runtime entry alone: `release` removes it while the
      boot still runs.

### C4. Nodes, heartbeat and the model catalog

- **Build:**
  - Config `cluster`: `nodeId`, `role` (`device` | `control`), `advertise` (list), `publicUrl`,
    `labels`, `heartbeatSeconds`, `workerLostSeconds`.
  - Tables `nodes` and `models`; `leases.node_id`. The heartbeat task writes the node's row
    (capabilities, host facts, commit, state, `heartbeat_at = unixepoch()`).
  - The catalog: a single host fills `models` from `ios.models` and `android.models` at start when
    the table is empty, so today's config keeps working; a node offers the catalog models its host
    can run (iOS: device type and runtime that `simctl` lists; Android: the AVD and `/dev/kvm`).
  - `seiji cluster nodes | status | drain | undrain | models` (local store).
  - A test harness that starts several Seiji nodes in one process on one shared database.
- **Tests:** two in-process nodes list each other with models and capacity; a node without a
  model's runtime does not offer it; drain shows in `nodes`.
- **Done:** the suite passes, plus the new tests; the single host shows itself as node `local`.
- **Notes:**
  - Node identity: `Config::node()` is the `cluster` section or the single host `local`
    (`config::LOCAL_NODE`); `Config::node_public_url()` falls back to `listen.publicUrl`. A
    `control` node must have no `ios`/`android` section (validation), so its capacity is 0.
  - Store: `heartbeat(&Beat)` upserts and keeps `state`; `nodes()` returns `NodeRow` with
    `heartbeat_age = unixepoch() - heartbeat_at`; `set_node_state`, `schema_version`, `models`,
    `seed_models` (assertion `models_empty`, then the inserts), `set_models` (upsert, one request),
    `remove_model`, `active_leases_on(node)`; `fail_running_runs(at, node)` fails only runs of the
    node's leases. `Lease` has `node_id`. `admit` asserts `node_active` (no row passes, so a store
    without heartbeats still admits) before `capacity_left`, which counts `(platform, node_id)`.
  - Devices: `create(ctx, &ModelSpec)` takes the spec from the catalog; `runnable_models` and
    `host_facts` are new trait methods; `HostDevices` probes through `Runner::run_host` (the daemon
    account in either isolation mode). A probe failure offers no model of that platform and logs
    a warning; `seiji doctor` prints the probe (`catalog models this host runs`). Not verified on a
    real host yet: run `seiji doctor` on the Mac, under `os_user`, before the release.
  - The catalog from the config (`cluster::fill_catalog`, also in `seiji doctor`): without a
    `cluster` section the config's models are upserted at every start (config wins for the names
    it lists, other catalog models stay), so a single host keeps today's "edit `ios.models` and
    restart"; with a `cluster` section they only seed an empty catalog.
  - The node offers catalog ∩ host for platforms with capacity; `Pool` caches it and re-probes
    only when the catalog changes (each heartbeat reads the catalog). A catalog model the host
    lacks: `<platform> model "<m>" is not available on this host; available: [...]`.
  - **C5/C6:** `cluster.advertise` and `publicUrl` are validated and published but unused; the
    node API reads `NodeRow.advertise`. A joining node still needs `ios.models`/`defaultModel` in
    its config (validation unchanged); relax that when `node join` writes the config.
  - **C7:** `list_device_models` and admission are still per node (`Pool::models`,
    `Pool::offered`). Placement reads `Store::nodes()`: `capabilities.platforms[p].models`,
    `capacity`, `labels`, `state`, `heartbeat_age` vs `workerLostSeconds`; in use per node from
    `active_leases` by `node_id`. The default model per platform is still the node's config
    `defaultModel`; move it into the catalog. `budget_status`, `resolve` and the admin views see
    leases of every node; operations on another node's lease fail with `lease is being released`
    (no runtime) until routing lands.
  - **C8/C9:** the reaper already takes only the node's leases (`active_leases_on`), as do
    recovery and `release_all`. Nothing sets `lost` yet, and a heartbeat does not change `state`:
    C9 decides what a returning `lost` node does. `cluster status` counts nodes with a heartbeat
    within the local `workerLostSeconds`.
  - Store backends (C3): every C4 statement runs on both; the cluster tests and the multi-node
    harness use `TestDb` (`SEIJI_TEST_STORE=rqlite` runs them on one `rqlited`, shared by all
    nodes). `seiji cluster status` adds `raft leader`, `raft voters` and `raft replicas` from
    rqlite's `/nodes?nonvoters&ver=2` (`Store::raft_nodes`); C6's `doctor --cluster` can reuse it.
  - Acquire/release race (found in review of C2): `acquire` now registers the runtime and holds the
    op lock before `admit`, and removes it when `admit` fails (since C3b `admit` itself ends a
    lease it may have stored, unbilled). `tests/e2e.rs`
    `a_release_during_admission_never_orphans_a_device` fails in round 0 on the old order.

### C5. Cluster CA and the node API

- **Build:**
  - `seiji cluster ca init`: an offline root and an enrollment intermediate (`rcgen`); files with
    mode `600`.
  - The node API listener: `rustls` with client certificates required, the CA chain checked, the
    deny list (`revoked_certs` table) checked per connection, the version header checked.
  - A node API client with the node's certificate.
- **Tests:** a client without a certificate, with one from another CA, with a revoked one, or with
  an unknown version header is refused; a valid one gets through.
- **Done:** the suite passes, plus the new tests; [security.md](../security.md) has the CA.
- **Notes:**
  - Crates: `rcgen` (features `aws_lc_rs`, `pem`, `x509-parser`; adds only `pem` to the lock),
    `rustls` and `tokio-rustls` (already in the tree through `reqwest`), `x509-parser` (already in
    the tree through `str0m`). No `axum-server` or `hyper-util`: `node_api::NodeListener`
    implements `axum::serve::Listener` over `tokio-rustls`, so the node API keeps `axum::serve`
    with its graceful shutdown. Each handshake runs on its own task (10 s limit); verified
    connections reach axum through a channel. The listener's address type is `Peer` (node id,
    serial, socket address), so a handler takes `ConnectInfo<Peer>`; `local_addr` is an error, and
    `start` returns the bound address instead.
  - TLS: 1.3 only, the `aws_lc_rs` provider given explicitly (no process default).
    `DenyListVerifier` wraps `WebPkiClientVerifier` and refuses a serial on the deny list with
    `CertificateError::Revoked` at the handshake; an open connection is not cut.
    `node_api::start(pool, refresh, shutdown)` reads the list before it binds, then every
    `refresh` (`DENY_LIST_REFRESH`, 5 s, in `seiji serve`; 200 ms in the harness). A client
    without a certificate gets `certificate_required`; a chain from another CA with the same
    subject names gets `decrypt_error` (the signature check fails).
  - Certificates: ECDSA P-256. Root: CN `Seiji cluster root CA`, path length 1, 10 years.
    Enrollment: CN `Seiji cluster enrollment CA`, path length 0, 2 years. Node: CN and a DNS name
    are the node id, then one name per host (IP or DNS, brackets stripped, no port), EKU server
    and client, digital signature, `NODE_DAYS` (30), not before 5 minutes ago, a random 16-byte
    serial. The serial is lowercase hex without leading zero bytes, the same in
    `NodeCert::serial`, `peer_identity` and `revoked_certs.serial`. The node id comes from the CN
    (checked with `config::valid_node_id`).
  - Files of `ca init`: `root-ca.pem`, `root-ca-key.pem`, `enrollment-ca.pem`,
    `enrollment-ca-key.pem` (`ca::ROOT_CERT` …). The node config's `cluster.nodeApi.caFile` is
    the root; `certFile` is `NodeCert::chain_pem` (node, then enrollment CA).
  - Version header: `node_api::HEADER` (`seiji-node-api`), `VERSION` (`"1"`). Missing or another
    version: `400` with the reason; every response carries it, and `Client` refuses an answer
    without it. `/node/v1/ping` answers `{node, version, peer}`: `peer` is the caller as the
    server read it from the certificate, which `doctor --cluster` can show.
  - Store: `revoke_cert(serial, node_id, at) -> bool` (false when already there) and
    `revoked_certs()`.
  - **C6:** reuse `ca::init` for `cluster init` (the root key is for the operator to take
    offline; the K-steps give the root certificate and the enrollment CA as secrets instead).
    `node join` calls `ca::node_request(node_id)` on the host and keeps `key_pem` there (mode
    `600`); the enrollment endpoint calls `ca::sign_node(enrollment cert, enrollment key, csr,
    node_id, hosts of --advertise)` and returns `chain_pem` plus the root. Renewal reuses
    `node_request` and `sign_node`; `NodeCert::not_after` tells when. `cluster remove` puts the
    serial on the deny list with `Store::revoke_cert` (the node's serials need a table or a
    column in `nodes` if every issued serial must be revocable: today only the caller knows them).
    The enrollment endpoint is server-TLS with token auth, not the node API (a joining host has
    no certificate yet). `doctor --cluster` can ping each peer on each address with
    `node_api::Client::ping`. A `cluster.nodeApi` without a matching `cluster.advertise` host in
    the certificate fails the peer's server-name check.
  - **C7:** add routes to `node_api::router`; handlers take `State<Arc<Pool>>` and
    `ConnectInfo<Peer>`. `node_api::Client` sends the header; add methods next to `ping`. A
    request on behalf of a user carries the user id, and the receiving node re-reads the user
    from the store. Peers dial `NodeRow.advertise` in order; their certificate must name the
    dialed host.

### C6. Starting and joining

C6 is two pull requests: **C6a**, the control node's side (tokens, enrollment, renewal, approval,
removal) and the client library of the join, and **C6b**, the root commands on the hosts. In the
milestone graph, C6 is done when both are.

#### C6a. Join tokens, enrollment, renewal, approve, remove

- **Build:**
  - Join tokens (`join_tokens` table, stored hashed): `seiji cluster token create|list|revoke`
    with role, voter or replica, labels, lifetime, uses, approval; local and `--remote`.
  - The enrollment endpoint on the control node (server TLS, token auth), certificate signing,
    the certificates issued per node (`node_certs`), renewal before expiry, `approve`, `remove`
    (drain, revoke, leave Raft).
  - `join::enroll`: the client of the enrollment endpoint, pinned to the root CA's hash.
- **Tests:** wrong CA hash refused before the token is sent; expired, used, revoked and wrong
  tokens refused; one success for two hosts on a one-use token; enrollment end to end in one
  process; only `/enroll` without a certificate; approval; renewal; `remove` cuts the node off at
  its next handshake; Raft removal on rqlite.
- **Done:** the suite passes, plus the new tests; [security.md](../security.md) has the
  enrollment trust; [cli.md](../cli.md) and [mcp.md](../mcp.md) document the commands and routes.
- **Notes:**
  - Schema 6 (`MIGRATIONS[5]`): `join_tokens` (`id`, `secret_hash`, `role`, `voter`, `labels`
    JSON, `uses_left`, `expires_at`, `approval_required`, `created_by`, `created_at`),
    `node_certs` (`serial`, `node_id`, `not_after`, `issued_at`) and `nodes.voter` (the token's
    flag; NULL for a node that did not enroll with one). Node states gained `pending` and
    `removed` (`cluster::PENDING`, `REMOVED`); `Store::set_node_state` (drain, undrain) now changes
    only `active` and `draining` rows, so undrain cannot approve. Admission's `node_active` already
    refuses both. A heartbeat keeps the state, so a `pending` or `removed` node stays so.
  - Token: `sjn_<12 hex id>_<43 base64url>` (`store::JOIN_TOKEN_PREFIX`, `join_token_id`,
    `join_token_id_of`). `Store::create_join_token(&JoinToken) -> token`; `join_tokens()`;
    `revoke_join_token(id)` deletes the row. `Store::join_token_usable(token, at)` is the cheap
    read the enrollment endpoint makes before any other work. `Store::enroll(&Enroll)` is the one
    request that consumes a use: assertions `join_token_valid`, `node_id_free` (a `removed` id is
    free) and `hosts_free` (no other non-removed node is named like one of the new hosts or the
    node id, or advertises one of them; hosts compared without case), the `UPDATE … RETURNING`,
    the node row (capabilities `{role, labels, host}` built in SQL, `heartbeat_at = unixepoch()`,
    `started_at = 0`, `commit_sha = ''`, `public_url = ''`, `voter`) and the `node_certs` row.
    `renew_cert(node, presented_serial, serial, not_after, at, advertise)` asserts
    `node_enrolled`, `cert_not_revoked` and `hosts_free`. `remove_node(id, at)` asserts
    `node_found` and `node_idle`, sets `removed` and copies every `node_certs` serial of the node
    into `revoked_certs`. `node_state(id)` and `node_admission(id)` read one row. `failed_check`
    is `pub(crate)` for `join.rs` and `admin.rs`.
  - Config: `cluster.enrollment` (`listen` default `0.0.0.0:4782`, `caCertFile`, `caKeyFile`,
    optional `url`), only with `role: "control"` and `nodeApi`. `Config::enrollment_url()` is
    `url` or `https://<first advertise host>:<listen port>`; the URL's host must be a certificate
    name. The root pin is `ca::pin(caFile)` (`sha256:` + hex SHA-256 of the DER).
  - Listeners: the enrollment endpoint is a second listener with server-only TLS that serves
    only `POST /node/v1/enroll` (the version header applies), not optional client auth on the
    node API ([security.md](../security.md#the-enrollment-endpoint)), with at most 16 requests at
    once, 30 s each, 64 KiB bodies, and a generic `500` text (details in the log). It shows
    `certFile`'s chain and then the root (`caFile`), so the client can check its pin. Hosts must
    pass `ca::valid_host` (no wildcard; `ca::sign_node` checks it too) and differ from the
    enrollment URL's host (`config::url_host`). `/node/v1/renew` and `/node/v1/admission` are on
    the node API (`node_api::router`, handlers `join::renew` and `join::admission`); the node id
    is the verified peer's, the hosts of a renewal come from the node's row.
    `node_api::ServerIdentity` is the certificate resolver of both listeners: it re-reads the files
    when their mtime or size changes, every refresh tick (5 s; 200 ms in the harness), and keeps
    the last good pair when they do not match.
  - Node API client: `node_api::Client` makes one `reqwest` client per peer node, with
    `PeerVerifier` (webpki chain and host name, then the certificate's node id must be the peer
    meant, then the deny list). `ping`, `renew` and `admission` take the peer's node id.
    `Peers` (routing) holds the deny list that `node_api::start` refreshes and makes its `Client`
    again when the node's certificate files change or the deny list grows. `admitted_peer` also
    refuses a serial on the deny list, for connections opened before the revocation.
  - Renewal: `join::start_renewal` (in `serve`) checks every hour; under 10 days left
    (`RENEW_BEFORE`) it runs `join::renew_now`: a new key, signed locally on a node with
    `cluster.enrollment`, else by an active peer with `capabilities.enrollment` (new field,
    `false` by default) over `Peers::client`, at its `advertise` addresses in order. It writes
    the key to `<keyFile>.next` (0600), then `certFile` (0644), each through `.<name>.new` and a
    rename, then renames the key over `keyFile`; `join::finish_key_swap` (run by
    `node_api::start` and by `renew_now`) finishes a swap a crash interrupted, or drops a `.next`
    that does not match `certFile`. Not reloaded: the store's rqlite client (it reads
    `store.certFile` at start).
  - Raft: `cluster remove` assumes the `rqlited` node id equals the Seiji node id, refuses the
    last voter (`Store::raft_nodes`), and calls `Store::remove_raft_node` (`DELETE /remove`
    `{"id"}`) after the store request; a failure is retried by running `remove` again. A node with
    active leases is drained and the removal refused until they end: before C9 a dead node's
    leases never end, so C9 must let `remove` go on once its leases ended as `worker_lost`.
  - Admin API: `POST|GET /v1/admin/join-tokens`, `DELETE /v1/admin/join-tokens/{id}`,
    `POST /v1/admin/nodes/{node}/approve`, `DELETE /v1/admin/nodes/{node}`; `created_by` is the
    caller, or `local` for the CLI on the host.
  - **C6b:** `join::enroll(url, control, token, ca_pin, node_id, advertise, host_facts) ->
    Enrollment` (`node_id` empty: `join::node_id_from(hostname)`; `control` is the control
    node's id from `--control`, which the server's certificate must name). It returns `node_id`,
    `role`, `labels`, `state` (`pending`/`active`), `cert_pem` (chain for `nodeApi.certFile`),
    `not_after`, `root_ca_pem` (`nodeApi.caFile`, its hash already checked), `peers` (`id`,
    `role`, `advertise`), `models` (`admin::ModelEntry`), `admission` and `key_pem` (only on the
    host, never sent). `admission` (`voter`, `raft_join`: Raft addresses of the voters, leader
    first, empty on SQLite; `users`: `name`, `os_user`) is `None` while the node is `pending`:
    `node join` then writes the files, starts nothing that joins the store, and polls
    `node_api::Client::admission(control, addr)` with the new certificate (`409` until approved)
    before it starts `rqlited` and provisions tenants. Read the token with `join::read_token`
    (`--token -` from stdin, or a file of mode 600; a token as the argument is refused). Still for
    `node join`: pick addresses (`--network`) and check them before calling `enroll`; write the
    key (0600) and the files in a directory the daemon account owns (renewal rewrites them, and
    `<keyFile>.next` goes beside the key); write `seiji.json` (`cluster` with the node id, role,
    labels, `advertise`, `nodeApi`; `store` pointing at the local `rqlited`; the iOS or Android
    section); start `rqlited -join <raft_join>` (with `-raft-non-voter` when `voter` is false,
    and `-node-id` = the node id, which `cluster remove` relies on); install the services;
    provision the tenant accounts of `users` under `os_user`; wait for the first heartbeat and run
    `doctor --cluster`. `cluster init` must record the control node's own first certificate in
    `node_certs` (add a store method next to `renew_cert`) so `cluster remove` can revoke it, and
    set `cluster.enrollment`. Make the store's rqlite client and rqlited take a renewed
    certificate (reload, or restart the daemon after `renew_now`), or the node's store access
    ends when the old certificate expires.
  - **With C7 (merged):** both sides of `node_api.rs` are kept (`/node/v1/renew` next to the
    lease routes). Placement (`Pool::live_nodes`) takes only `active` nodes, and a node's own
    admission asserts `node_active`, so a `pending` or `removed` node gets no lease
    (`tests/cluster.rs` `a_pending_node_gets_no_lease_until_approved`). The lease routes of the
    node API (`/node/v1/leases/{id}/boot` and `…/call`) sit behind `admitted_peer`, a route layer
    that refuses a revoked serial, then reads the caller's row (`Store::node_state`) at each
    request and answers `403` unless it is `active` or `draining`; `ping`, `renew` and
    `admission` stay open to a `pending` node (`tests/node_api.rs`
    `only_active_or_draining_nodes_act_on_leases`). A new lease route goes into that sub-router.
    `Peers::post` dials through the per-node client, so a node of the cluster cannot answer for
    another (`a_node_never_calls_a_peer_whose_certificate_is_revoked`).

#### C6b. Starting and joining a host

- **Build:**
  - `sudo seiji cluster init --role control|device`: CAs, `rqlited` as the only voter, config,
    services (launchd or systemd), the first admin token, shown once.
  - `sudo seiji node join <url> --token … --ca sha256:… [--network auto|tailscale|mesh|lan]
    [--advertise host:port]…`: key pair and enrollment through `join::enroll`, host facts, address
    discovery, reachability check, files, config, services, tenant accounts, `rqlited -join`,
    first heartbeat, `seiji doctor --cluster`. `sudo seiji node leave`.
  - `seiji doctor --cluster`: quorum, every peer on every address, mutual TLS, certificate expiry,
    clock skew, version skew.
- **Tests:** init then join in one process (services and accounts behind a test seam).
- **Done:** the suite passes, plus the new tests; [security.md](../security.md) reviews the new
  root commands; [cli.md](../cli.md) documents them.
- **Notes:**
  - `src/host.rs`: `init(ops, layout, InitArgs)`, `join(ops, layout, JoinArgs)`, `leave(ops, layout,
    LeaveArgs)`, `doctor_cluster(config, store, wait) -> Vec<Check>`. `Layout` (paths and ports;
    `Layout::for_config(seiji.json)`: `<config dir>/cluster` for the node's TLS files,
    `<config dir>/ca` for the CA of `init`, ports 4781/4782/4001/4002) and `RqlitePlan`
    (`args()`, `store_section()`) are plain data; `HostOps` is the seam: `say`, `discover`,
    `daemon_owner`, `start_rqlited`, `start_daemon`, `stop(Service)`, `provision`, `as_daemon`.
    `tests/join.rs` `FakeOps` runs the daemon in-process (`common::start_node`, now `pub`) and a
    real `rqlited` with `plan.args()` under `SEIJI_TEST_STORE=rqlite`; CI's rqlite pass gained
    `--test join`.
  - Privilege split: root never opens the store. `user add` (first admin), `cluster import`
    (`init --role device` on a host with `seiji.db`), `cluster remove` (`leave`) and `doctor
    --cluster --wait 120` run as `seiji` children (`SystemOps::as_daemon`: uid/gid of `seiji`, no
    supplementary groups, env cleared). Root reads only `seiji.json` (as `tenant provision`) and
    the files it just wrote into `cluster/` while that is still root's; `cluster/` goes to
    `seiji` after the admission. The config's directory must be root-owned and not g/o-writable.
  - Decided against the plan's text: `cluster init` does not write `node_certs` itself; the node
    that holds the enrollment CA records its own certificate at the start of `join::start`
    (`Store::record_cert`, idempotent), so a K2 container start with CAs from secrets gets it
    too. Enrollment is no longer limited to `control` nodes (`cluster init --role device` starts
    a cluster that enrolls on that device node; [security.md](../security.md#which-nodes-hold-the-enrollment-ca)
    has the trade-off). Leaving goes through the store (`seiji cluster remove` as the daemon), not
    a new node API route.
  - rqlited: `-node-id <node id> -fk`, HTTP and Raft bound on `Layout::bind` (`0.0.0.0`) and
    advertised on the first `advertise` host, the *store* certificate for both HTTP and
    node-to-node with `-http-verify-client -node-verify-client`, trusting only the store CA,
    `-join` the admission's `raft_join`, `-raft-non-voter` for a replica, data
    `<dataDir>/rqlite`. The store URL is `https://<first advertise host>:4001` (a loopback URL
    would not match the certificate, and `hosts_free` forbids loopback names on two nodes).
    rqlite ≥ 8.37 reloads its certificates; `Store::reload_identity` rebuilds Seiji's client
    after a store renewal. The daemon unit's `ReadWritePaths=` is written from the layout
    (`<config dir>/cluster` and `dataDir`; `deploy/seiji.service` keeps
    `-/usr/local/etc/seiji/cluster` for a unit installed by hand).
  - Store trust (security review of #63): the store CA (`ca::STORE_CERT`, made by `ca::init`) is
    a root of its own, not under the cluster root, so a node certificate (a pending node's, a
    stolen token's) opens no `rqlited` and a store certificate opens no node API. Store
    certificates (`ca::sign_store`, `ca::STORE_DAYS` = 7, renewed when fewer than
    `ca::STORE_RENEW_DAYS` = 4 are left) are signed for the node's store key
    (`store-key.pem`, made by `join::enroll`, kept across renewals; `ca::request_for`) only for
    an `active`/`draining` node: in an `active` enrollment answer, in `POST /node/v1/admission`
    (now POST, body `AdmissionRequest { store_csr_pem }`), and at `POST /node/v1/store-cert`
    (handler checks the state each time; `lost` may renew, to rejoin). `cluster.enrollment`
    gained the required `storeCaCertFile`/`storeCaKeyFile`. `join::renew_store_if_due` runs in
    the hourly renewal and in `serve` before `Store::open`, from the store's active or draining
    signers or, when the store is unreachable or names none, from `enrollers.json` beside
    `store.certFile`; it refuses a certificate that does not chain to `store.caFile`, is not for
    `store.keyFile` or names another node (`ca::check_store_cert`, also at `node join`).
  - Re-review (no deadlock after a long outage): a signer writes every node's id, state and
    addresses to `admitted.json` beside its store CA at each store read (hourly, and at each
    `store-cert` request) and decides from it when the store does not answer, so a cluster whose
    certificates expired comes back on its own. `seiji cluster store-cert <node> (--csr|--key)
    [--days] [--advertise] [--out]` (`join::offline_store_cert`) signs one by hand, without the
    store, on the host with the store CA (troubleshooting.md "Every store certificate
    expired"). Removal cuts off a cooperating node; a compromised one keeps the store until its
    certificate expires and can undo its removal: security.md says to block 4001/4002 first and
    lists a store CA rotation as a manual runbook (Known limits). Not built: CA rotation, a
    deny list in `rqlited`.
  - Also from that review: `node join` checks `raft_join` (`host:port`, `ca::valid_host`), the
    users (valid names, `os_user` = this host's `os_user_for`, at most 10000), and the store
    certificate, before it starts anything (after the enrollment, so a refusal prints the
    `cluster remove` + `node leave` cleanup); service files refuse control characters;
    `as_daemon` children run in their own session (`setsid`, no terminal); `join::read_token`
    opens the file with `O_NOFOLLOW`, checks the handle (regular, owner root, this account or
    `SUDO_UID`, no group/other bits) and reads from it.
  - `GET /node/v1/ping` gained `time` (serde default 0) for clock skew; `doctor --cluster` also
    compares `SELECT unixepoch()`; version skew reads `nodes.commit_sha`; certificate expiry reads
    the node's own file and `Store::cert_expiries()` (newest non-revoked `node_certs` per node).
  - Not verified on a real host: launchd/systemd install, `bootout`/`bootstrap`, the root-owned
    files, the uid drop of `as_daemon`, `tailscale ip`/MagicDNS, the WARP interface match
    (`100.96.0.0/12` on `CloudflareWARP` or a `utun`), the LAN route trick, and the systemd
    quoting of `ExecStart`/`ReadWritePaths`. Run `sudo seiji cluster init` and `node join` on a test
    Mac and a test Linux host (I1–I3) before production.
  - **R4:** the services are `dev.seiji.daemon`/`dev.seiji.rqlited` and `seiji.service`/
    `seiji-rqlited.service`; the updater restarts only the daemon. A release that needs a newer
    `rqlited` must say so in `requirements.json` (not checked yet). `doctor --cluster`'s version
    line is the place to show a rollout's skew.
  - **K2:** reuse `host::init` with a container `HostOps` (no services: `rqlited` and `seiji serve`
    are the pod's processes; CA files from secrets instead of `ca::init`). The first-start record
    of the own certificate already happens in `join::start`. `Layout::bind` and the ports are
    fields, not flags.
  - **I1–I4:** install `rqlited` root-owned at `/usr/local/bin/rqlited` (or `--rqlited`), keep
    `/usr/local/etc/seiji` root-owned `755`, open 4781/4001/4002 between nodes and 4782 on the
    enrolling node. A join that fails after enrolling prints the `cluster remove` + `node leave`
    cleanup. `node join` provisions tenants only for the users at join time; a user added later
    needs `seiji tenant provision` on each node. Cut-over (I4): `cluster init --role device` on
    today's Mac imports its `seiji.db` (the daemon stops first); with the control node in a
    container or in Kubernetes, the control node's first start imports it instead
    (`run-control --import`, [K4](#k4-control-node-import)) and the Mac joins afterwards with the
    import's node id. A control node that already started cannot import: `cluster import`
    refuses an rqlite that holds tables, and `init --role control` makes the store. `init`
    writes the `cluster` section before it runs the import, so C9's import gives the `local`
    leases and builds to the new node id (K4: to the import node).
  - With C9: `doctor --cluster` fails on its own node when it is `lost` or `removed`; `seiji
    cluster status` counts `lost`. `node leave` of a `lost` node needs no `--force`: the other
    nodes end its leases as `worker_lost`, then `cluster remove` goes through.

### C7. Placement and routing

- **Build:**
  - Admission across nodes: candidates by model, labels, fresh heartbeat, `active` state, free
    slots; the C2 request gains the node assertion; the next candidate on a node refusal.
  - Boot on the home node over the node API; lease tools, `release_device`, `share_screen`,
    screenshots and viewer links forwarded to the home node; the forward WebSocket redirected to
    the home node's `publicUrl`.
  - Address choice by order and `site` label.
  - `acquire_device` gains `labels`; its result and `budget_status` gain `node`;
    `list_device_models` reads the cluster. [mcp.md](../mcp.md).
- **Tests:** two in-process nodes on `FakeDevices`: an agent on A acquires a model only B has,
  drives it, opens its viewer through B's URL and releases it; the ledger shows one lease on B; a
  full B with a free A for the same model places on A.
- **Done:** the suite passes, plus the new tests.
- **Notes:**
  - Placement (`src/routing.rs`): candidates are `nodes` rows with `state = 'active'`, a
    `heartbeat_age` below the receiving node's `workerLostSeconds`, the model in
    `capabilities.platforms[p].models` and every asked label; most free slots (capacity minus
    `active_leases()` on that node) first, then id. A full node stays in the list (its own refusal
    is the message when it is the only one). A single host (no `cluster` section) skips all this
    and admits on itself; its messages are unchanged.
  - Changed from the design: **the home node runs the admission**, not the receiving node. The
    receiving node picks the lease id and posts `BootRequest {user_id, platform, model}` to
    `/node/v1/leases/{id}/boot`; the home node runs today's `admit_here` (ports under its
    admission lock, runtime and op lock before `Store::admit`, its own tenant account). So the C4
    race fix holds as is (no window where a lease is visible without its runtime, so a remote
    release always finds it), ports stay unique per node without a schema change, and
    `Pool.admission` keeps guarding port selection up to the insert (AGENTS 4.4). The admission
    request is unchanged: `admit(lease, capacity)` with the home node's id and capacity.
  - Refusals: `store::NodeRefused` (shown as its message) marks a refusal by the node:
    `node_active`, `capacity_left`, `console_port_found`, a catalog model the host does not run,
    a missing tenant account, and a peer that took no connection on any address. Placement goes
    on to the next candidate after one; anything else ends the call. Over the node API it is
    `Answer::Err { message, node_refused }`.
  - Lost answers (review of #60): when a boot request went out but no answer came back
    (`PeerError { sent: true }`), the receiving node calls `Store::end_unanswered_boot`: it ends
    the lease unbilled, or, when the home node's admission has not reached the store yet,
    inserts the ended row first (an `INSERT … ON CONFLICT DO UPDATE`), so that admission fails on
    the primary key and nothing boots. The tombstone is a ledger row with `billable = 0`, so it
    bills nothing; it closes the race without the home node having to see the reset. The home
    node's side: the `boot` handler holds the boot task in `UnansweredBoot`; when axum drops the
    handler (the asking node closed the connection: a crash, a restart), the guard waits for the
    boot and ends a lease it made unbilled with `Pool::end_unanswered`, deleting the device.
    `admit_here` deletes the device it made whenever it finds its lease ended by someone else,
    after a good boot and after a failed one (AGENTS 4.4 names this exception). Still open for
    **C9**: an answer the home node wrote into a connection whose loss it did not notice stays
    `ready` and billed until idle.
  - Routing: every lease tool is a `mcp::LeaseTool` (`#[serde(tag = "tool", content = "args")]`
    over the tool's own argument struct); `SeijiMcp::on_lease` resolves with `Pool::resolve` and
    either runs `run_here` or sends `LeaseOp::Tool` with the resolved `lease_id`. The viewer
    links, the admin viewer link and `screenshot.jpg` are `LeaseOp::Viewer`, `AdminViewer`,
    `Screenshot`. The home node (`Pool::call_for_peer`) refuses a removed or disabled user and a
    lease whose `node_id` is not its own, then runs today's code. Boot and call handlers run on a
    spawned task, so a dropped connection does not cut a run. Timeouts: a boot waits the home
    node's published `boot_timeout_seconds` (new in `capabilities.platforms[p]`) plus 5 min, a call
    `maxLeaseMinutes` + 60 s; no client-wide timeout any more (`ping` sets 30 s).
  - `GET /v1/leases/{id}/forward` answers `307` to `<home publicUrl>/v1/leases/{id}/forward`
    with `Seiji-Home-Node: <node id>` (`forward::HOME_NODE_HEADER`) after the owner check;
    `forward::connect` follows only a `307`/`308` with that header, at most 3, never `wss`→`ws`,
    and to another host only over https; any other redirect is the usual refusal. Viewer
    links and the `Secure` cookie use `Config::node_public_url()` (`cluster.publicUrl`, else
    `listen.publicUrl`). A home node without its own `publicUrl` gets a clear 404 on forward.
  - Addresses (`node_api::Peers`): the last address that answered first, then `dial_order`: with a
    `site` label on both nodes, site-local addresses (private/link-local IPs, `.local`, `.lan`)
    first for the same site and last for another; next address only on a connect error (a TLS
    name mismatch counts: tested with `localhost` against a `127.0.0.1` certificate).
  - `list_device_models` sums live nodes (`free_slots` per model, new field). `LeaseView` gains
    `node` (and `status` is a `String`). The default model is the receiving node's
    `defaultModel`, else the first published `capabilities.platforms[p].default_model` (new, in
    the JSON only); moving it into the catalog is still open.
  - Builds and run files stay where they are (documented in mcp.md): `install_app`/`run_xctest`
    with an `app_id` received by another node fail on the home node (file missing); run lookups
    on a node that did not run the run fail. The test harness shares one `dataDir`, so it does
    not see this. **C10** removes it; until then retention of builds and runs on several nodes
    also deletes rows whose files sit on another node's disk.
  - Harness: `start_nodes` gives every `cluster` node without a `nodeApi` key a certificate of one
    test CA (`node_cert`), a free port, that address as `advertise` (unless set) and its HTTP URL as
    `publicUrl`; `"nodeApi": null` opts out. `client_at(url, token)` is an MCP client of one node.
    CI's rqlite pass now runs `--test node_api` too.
  - **C8:** activity still writes `touch_lease` on the home node around every operation (now also
    for forwarded calls); the reaper (`active_leases_on`) and the idle check already run only on
    the home node, and the op lock it reads is local there. The receiving node keeps no state for
    a remote lease. Placement counts free slots from `active_leases()` (weak read); fine since the
    home node's admission is the real check.
  - **C9:** a lost node: placement skips it once its heartbeat is older than `workerLostSeconds`,
    but its leases stay active, and every call on them fails with `node <id> answers on none of
    its addresses`; `release_device` too, so the agent cannot free its slot or stop billing until
    `worker_lost` ends them. Orphans C9 must sweep on a returning node: runtimes and devices of
    leases another node ended (the lost-answer case above, and leases ended as `worker_lost`).
    `node_refused` covers an unreachable candidate, so placement already routes around a dead node.
  - **C6:** the node API now has routes that act for users; enrollment must stay off this
    listener. `cluster.publicUrl` per device node is needed for viewer and forward links.

### C8. Activity on the home node, split reaper

- **Build:** activity in memory on the home node, written at most every 30 s and at the end; the
  lease reaper per home node.
- **Tests:** the reaper tests per node; at most one activity write per 30 s in a burst;
  `server_restart` still bills to the last activity written.
- **Done:** the suite passes, plus the new tests.
- **Notes:**
  - `LeaseRuntime.activity` holds `last` (newest activity on this node) and `written` (newest
    written). `Pool::record_activity` sets `last` and writes `touch_lease(last)` only when
    `last - written >= ACTIVITY_WRITE_EVERY` (30 s); `written` is claimed before the write, so two
    operations at once write once, and restored when the write fails (logged, not an error of the
    operation any more). Both start at 0, so the first activity after ready always writes.
    `with_lease` records before and after; the viewer (stream start, every 60 s, last viewer
    leaving, input every 5 s) and `seiji forward` (every 60 s) call `Pool::touch(lease_id)`, which
    finds the runtime; no runtime (ending, or not this node's lease) records nothing. A cancelled
    runtime updates `last` but never writes.
  - At release, `end_and_delete` writes `last` when it is newer than `written`, after it holds
    the op lock and before `end_lease`. Leases ended without a runtime here (another node's
    `end_lease`, recovery) end at the stored value.
  - Idle: the reaper uses `max(leases.last_activity_at, runtime.last)`. So tests that move
    `last_activity_at` back still work when no operation ran since ready, and an operation that is
    not written yet counts.
  - Billing: `server_restart` (and C9's `worker_lost`) end at the written activity, at most 30 s
    before the true one: the user is billed less, never more (concepts.md).
  - The reaper already took only the node's leases (`active_leases_on`, C4); unchanged. Build and
    run retention still runs in each reaper pass on every node: **C9** moves it to claims.
  - Tests: `tests/e2e.rs` counts writes with a trigger (`count_activity_writes`) on both backends.

### C9. Lost nodes and cluster jobs, with no leader

- **Build:** the jobs in [cluster.md](cluster.md#cluster-jobs-without-a-leader) on every node:
  lost nodes and `worker_lost`, retention claims, guarded migrations; self-fencing of a node that
  cannot write for `workerLostSeconds`; a returning node deletes devices whose lease ended.
  `worker_lost` in [concepts.md](../concepts.md) and [glossary.md](../glossary.md).
- **Tests:** three in-process nodes: B's heartbeat stops, A and C both run the job, B's leases end
  once as `worker_lost`; two nodes running retention delete each item once; two nodes migrate
  once; a node that cannot write ends only its own leases.
- **Done:** the suite passes, plus the new tests.
- **Notes:**
  - Schema 7 (`MIGRATIONS[6]`, after C6a's enrollment migration):
    `apps.node_id` (default `local`), `apps`/`runs` `deleting_by`, `deleting_at`.
    `Store::insert_app(app, node_id)`; `take_apps_before`/`take_runs_before` are gone.
  - Lost nodes (`Pool::end_lost_nodes` in `cluster.rs`, every 15 s from `cluster::spawn_jobs`,
    only with a `cluster` section): `Store::mark_lost_nodes(lost_after)` marks only `active` and
    `draining` nodes, so an operator's state (C6's `pending`, `removed`) is never overwritten and
    a `removed` node never comes back through `lost`. Then `end_lease(…, "worker_lost",
    max(last_activity_at, started_at), true)` for every active lease of every `lost` node
    (`active_leases_of_lost_nodes`), not only those this call marked, so a node that died between
    the two steps leaves nothing behind. Placement already skips non-`active` nodes, and
    `node_active` refuses admission on a `lost` one.
  - Devices: `LeaseRuntime::device` holds the ready device's `DeviceCtx` (set right after the
    boot, before `mark_ready`) until one caller takes it (`take_device`): `end_and_delete`, the
    sweep, the fence, `end_own_leases_lost`. A boot in progress keeps deleting its own device.
    `end_and_delete` now deletes a taken device also when its `end_lease` finds the lease ended
    elsewhere. AGENTS.md 4.4 names the new exception: the home node deletes the device of a lease
    another node ended. `admit_here`'s failure path deletes the device before it returns the
    `end_lease` error (it used to skip the delete when the store failed).
  - `Pool::sweep_ended` (every 15 s, and at rejoin): every runtime whose lease row is `ended`
    is cancelled and its device deleted. This closes the C7 note (an answer the home node wrote
    into a dead connection: the asking node's `end_unanswered_boot` ends the ready lease, the
    home node's sweep deletes the device) and leases ended as `worker_lost`.
  - Fence: the heartbeat task keeps the `Instant` at which it sent the last beat the store took,
    and fences `workerLostSeconds - heartbeatSeconds` after it, in its own `select!` arm
    (`sleep_until`); the beat, the catalog read and the rejoin run as one future in flight, so
    a store that hangs does not delay the fence. `Pool::fence` (sync, cluster only) sets
    `fenced`, then on its own task stops every runtime (`worker_lost`) and deletes the devices
    they hold, no store call. Admission checks `fenced` after it publishes the runtime
    (`NodeRefused("this node cannot write to the store")`), so a fence that starts then still
    finds the runtime. While fenced, the reaper's lease loop does nothing: ending them at now
    would bill the outage; the rejoin ends them as `worker_lost` instead. Every node fences when
    the store's majority is lost (cluster.md Failures says so now).
  - Long operations: the reaper records activity for a lease whose op lock is held
    (`record_activity`, throttled), so `server_restart` and `worker_lost` during a long run bill
    up to within 30 s of the cut.
  - Import: `seiji cluster import` with a `cluster` section gives the single host's leases and
    builds to `cluster.nodeId` and drops the `local` nodes row (`Store::adopt_single_host`, one
    request), so that node's retention and recovery reach them.
  - Rejoin (decision): after every good heartbeat, a node reads its own state
    (`Store::node_state`). When it is `lost`, or the node is fenced, it ends its own active leases
    as `worker_lost` at their written activity (`end_own_leases_lost`; also the case of a whole
    cluster without a majority, where no node marked another), sweeps, then
    `Store::rejoin`: `UPDATE nodes SET state = 'active' WHERE id = ? AND state = 'lost'`, and
    unfences. So `lost` always means "its leases are lost": a node never resumes a lease it had
    before the loss, and another node's stale end of it is a no-op. The same runs once after the
    first heartbeat at start. A drain does not survive `lost` (documented). The heartbeat upsert
    itself still keeps the state.
  - Retention (decision): only the node that holds the files claims an item: `apps.node_id`, and
    for runs the home node of their lease (`leases.node_id`, no new column). Builds and runs of
    a node that is gone stay until it returns. **C10:** with S3, drop the holder condition from
    `claim_expired_apps`/`claim_expired_runs` (any node claims), keep the claim columns. Cadence:
    `Pool::retention` runs from `reap` when due: every pass on a single host (unchanged), hourly
    plus `rand::random_range(0..600)` s in a cluster (`RETENTION_INTERVAL`, `RETENTION_JITTER`).
    Claims and the claimed-row deletes are idempotent writes; a claim sent again returns nothing,
    and its items wait out the 10 minutes.
  - Stuck boots: the reaper ends a `booting` lease of its node without a runtime once it is older
    than `Config::boot_timeout_seconds(platform)` + `STUCK_BOOT_GRACE` (300 s), as `boot_failed`
    unbilled. The grace covers the C3b caveat (a release takes the runtime before the boot it
    cancels stops).
  - Migrations were already guarded (C2); `tests/store.rs` now drops the newest migration's
    columns, lowers the version and opens two stores at once. The store tests use
    `SCHEMA_VERSION` instead of a number.
  - Tests make one node's heartbeats fail with a trigger (`cut_heartbeat` in `tests/cluster.rs`)
    and move `heartbeat_at` back; the harness is unchanged (it starts the heartbeat, not
    `spawn_jobs`; tests call the jobs).
  - Open: a release whose store read fails after it took the runtime leaves the device until a
    restart (as before). (C6b: `seiji cluster status` now counts `lost` nodes.)

### C10. Builds and evidence in S3

- **Build:** builds, run files and retention in S3; downloads from any node; credentials from the
  environment or IAM Roles Anywhere.
- **Tests:** against a fake S3 in the test process: a run's files download from a node that did
  not run it; retention deletes the objects.
- **Done:** the suite passes; a real bucket only at I5.
- **Notes:**
  - Dependency: `rusty-s3` 0.12 without default features, with `aws-lc-rs` (already in the tree
    through `rustls`): it only signs URLs (SigV4, `UNSIGNED-PAYLOAD`), and the daemon's `reqwest`
    sends them, so bodies stream both ways. It adds `rusty-s3`, `jiff` and `jiff-core` to the
    build (`jiff-static` and `portable-atomic*` are in the lock but not built here); `jiff` is
    also a direct dependency for credential expiry times. `reqwest` gained `stream` (no new
    crates). `aws-sdk-s3` with `aws-config` would add about 80 crates for the same four calls.
    No XML parsing: nothing lists the bucket; a run's objects are known from its stored manifest.
  - Config: top-level `storage` (`bucket`, `region`, `endpoint`, `prefix`, `pathStyle`), not
    `cluster.blobs` as cluster.md first had (a single host may use it too). `endpoint` is https,
    or http only to loopback. With `storage`, `maxUploadBytes` and `evidence.maxRunBytes` are at
    most 5 GiB (one `PUT`; no multipart). Credentials: env, shared files (static keys or
    `credential_process`), container (ECS, EKS Pod Identity), IMDSv2; not web identity or SSO.
    `Storage::with_keys` is the seam for tests; `Pool.storage` is `pub` so the harness sets it.
  - Schema 9 (`MIGRATIONS[8]`, after R4's `rollout`): `apps.object_key` (the key) and `runs.object_key` (the key prefix,
    ending in `/`). `App` gained `node_id` and `object_key`, `RunRow` `object_key`;
    `insert_app(&app)` takes the node from the row; `finish_run(…, object_key)`. New:
    `pending_apps`, `pending_runs`, `set_app_object_key`, `set_run_object_key`;
    `claim_expired_apps/runs(node, before, stored)` claim `CASE WHEN object_key IS NULL THEN
    <holder> ELSE :stored END`. Migrations from other steps go after this one; renumber at merge
    (`tests/store.rs` `two_nodes_that_start_with_a_newer_schema_migrate_once` drops the newest
    migration's columns: update `NEWEST_COLUMNS` with it).
  - Builds: `Pool::keep_build` uploads before the row (`POST /v1/apps`, `install_app` with
    `url`), then the local copy goes. `Pool::local_build` gives the file for an install or
    `run_xctest`: the local path when this node received it and storage does not have it, else a
    download into `<dataDir>/run/build-<uuid>/` deleted on drop (`LocalBuild`). Each install
    downloads again; no cache.
  - Runs: `end_run` ends the row (no key); `Pool::publish_run` then uploads the listed files (4 at
    once) and `manifest.json`, sets the prefix and deletes the run dir (see the review fixes
    below). `run_manifest` returns `RunEvidence` (`manifest`, `manifest_sha256` of the bytes as kept,
    `files: Place::Local | Stored`); `run_file` returns `RunFile`; `open_run_file` (stream) and
    `read_run_file` (whole or tail, a range request) read either place; `evidence_zip` fetches a
    stored run into scratch and zips it. `evidence.zip` and `report.md` are not stored (the
    assignment listed them; building them per request keeps the budget equal to the run's
    bytes and the report's URL current). `evidence::read_tail` is gone; `preview_jpeg` takes
    bytes. A run in progress is refused everywhere as before; an ended run not in storage is
    served by its home node and refused elsewhere.
  - Failures: `Storage::put_file` tries 3 times (1 s, 2 s) unless the answer is a 4xx. A failed
    upload keeps the item local (`object_key` NULL). The files task of `spawn_reaper` (every
    15 s, beside the reaper) runs retention when due and `Pool::upload_pending`; the harness
    does not start it: tests call `retention()` and `upload_pending()`. Every reqwest error
    drops its URL (signed URLs carry the session token).
  - Review fixes (C10b): uploads use a client without `read_timeout` (it also capped the
    streamed body) and a per-request timeout of 60 s plus 1 s per MiB (`put_timeout`); reads
    keep the 60 s read timeout. `upload_pending` logs a failed item and goes on.
    `set_app_object_key`/`set_run_object_key` are conditional (`object_key IS NULL OR = key`,
    not claimed) and return whether they applied; if not, the objects just uploaded are deleted.
    A half-failed run upload is overwritten by the next try (same keys); a run deleted before
    that has its would-be objects deleted by its home node's retention (local manifest).
    `local_build` always gives a hard link (else a copy) or a download in `run/build-<uuid>/`.
    Run dir readers hold `Pool::local_runs` (an `RwLock`) shared from before the row read
    (`RunEvidence`/`RunFile` keep the guard); `publish_run` holds it alone to delete the dir.
    Retention left `reap()`. A run's upload (`publish_run`) runs at the end of `record`, after
    the op lock, with the row already ended (no key): the home node serves the files until the
    key is set. `AWS_CONTAINER_CREDENTIALS_FULL_URI` is https, or http only to loopback,
    169.254.170.2, 169.254.170.23, fd00:ec2::23. Under `shared`, `Runner` removes every `AWS_*`
    variable (and `storage::CREDENTIAL_VARIABLES`) from device commands.
  - Retention without the holder for stored items; items not uploaded keep the holder rule.
    A storage failure keeps the row and the claim (retried after 10 minutes); a missing object
    is fine. `DELETE /v1/apps/{id}` deletes the row, then the object (a failure is logged).
  - Tests: `tests/storage.rs` with `tests/common/s3.rs`, a fake S3 inside the test process (an
    axum server that keeps objects in memory: buckets, put, get with `Range: bytes=-N`, delete,
    `404` for a missing bucket or key, `400` for a key over 1024 bytes; no signature check). It
    replaced MinIO: the tests check Seiji, not S3, and the MinIO image on Docker Hub made CI fail
    on rate limits. Every test runs on every machine, CI included.
  - Open: `seiji user remove` deletes rows but not the user's objects (the bucket's lifecycle
    rule does); `seiji doctor --cluster` (C6b) should check storage (a `PUT`, `GET`, `DELETE` of
    a probe key under the prefix); K3's backups can reuse `Storage` (`put_file`) for the rqlite
    backup file.
  - **I5 (the bucket):** one bucket (region of the Linux host), Block Public Access on, ACLs
    off (bucket owner enforced), default encryption, a lifecycle rule that expires objects under
    `<prefix>` after the longest retention plus a margin (e.g. 8 days with the defaults) and
    aborts incomplete uploads. One IAM role for the nodes with `s3:PutObject`, `s3:GetObject`,
    `s3:DeleteObject` on `arn:aws:s3:::<bucket>/<prefix>*`, and `s3:ListBucket` on the bucket
    (no prefix condition; the policy is in
    [security.md](../security.md#builds-and-run-files-in-storage)). Seiji never lists, but
    without `ListBucket` S3 answers a `GET` of a missing key with 403, not 404, and Seiji takes
    only 404 as missing: retention of a run whose manifest is gone would then fail for good. The
    Mac gets the role through IAM Roles Anywhere: a
    trust anchor on the cluster root CA or a dedicated CA, a profile for the role, and
    `aws_signing_helper credential-process` in `~seiji/.aws/config`
    ([configuration.md](../configuration.md#storage)); an EC2 Linux host uses its instance
    role; the control node in Kubernetes Pod Identity or Roles Anywhere. Then `storage` with
    the same values on every node.

### C11. Admin API and a remote CLI

- **Build:** admin endpoints for users, tokens, nodes, models and rollouts on the control node;
  `seiji cluster …` and `seiji user …` with `--url` and an admin token from the keychain.
- **Tests:** each command works against an in-process control node; a non-admin token gets `403`.
- **Done:** the suite passes, plus the new tests; [cli.md](../cli.md).
- **Notes:**
  - One implementation: `src/admin.rs` holds each operation (checks, store calls, messages) and
    the listings (`Users`, `Usage`, `Nodes`, `Models`, serde both ways). `src/http.rs` serves them
    through `admin_op` (the `adminUsers` check first, then `AdminError` → `400`/`404`/`409`/`500`);
    `src/main.rs` prints from the same types whether it read the store (`Target::Local`) or the
    API (`Target::Remote`). A new admin command adds a function to `admin.rs`, a route, and both
    arms in `main.rs`.
  - The UX is `--remote` (global flag), not `--url`: the server and token are those of
    `seiji login`, through `client::AdminApi` (the same credential as `seiji token print`, so
    `SEIJI_URL` with `SEIJI_TOKEN` works in tests and CI). `--remote` reads no config.
    `seiji cluster status`, `import` and `ca init` refuse it; a new local-only `cluster` subcommand
    is refused the same way by the wildcard arm of `cluster_cmd`.
  - User routes take the user's name (`/v1/admin/users/{name}/…`); the older
    `PUT /v1/admin/users/{id}/limits` (Tern's admin panel) keeps the id. `GET /v1/admin/users`
    gained `os_user` per user and `seats`.
  - A refused store write is classified by reading the store again (no user → `404`; seats full,
    name taken, devices held → `409`); the store methods are unchanged. Token answers carry
    `Cache-Control: no-store`.
  - Not in this step: join tokens and enrollment (C6), rollouts (the updater steps).

## Linux

### L1. Linux build of the Android path

- **Build:**
  - Compile on Linux: iOS-only code behind `cfg(target_os = "macos")` where it does not compile
    elsewhere (the simulator preferences table, the Darwin signatures in `src/tenant.rs`); on
    Linux the root helpers refuse with a clear error until L2, and `isolation.mode: "os_user"`
    fails validation there.
  - Screenshots: one JPEG path inside Seiji (the `image` crate: decode PNG, fit in 2000 px,
    JPEG quality 85) for both platforms, replacing `sips`.
  - CI: a Linux job (fmt, clippy, tests) beside the macOS one.
- **Tests:** the suite on macOS and Linux; a screenshot test checks size and JPEG output.
- **Done:** both CI jobs pass. On a real Linux host with KVM, `seiji doctor --platform android`
  passes in `shared` mode (checked at I1).
- **Notes:**
  - Only `src/simprefs.rs` and the Darwin parts of `src/tenant.rs` are behind
    `cfg(target_os = "macos")`. The rest of the iOS code compiles on Linux, and the config does
    not refuse an `ios` section there. On Linux, `mod unsupported` in `src/tenant.rs` gives
    `validate_tenant`, `exec_as`, `exec_drop`, `kill_as` and `provision`, which all fail with
    "os_user isolation is not supported on Linux yet". L2 replaces that module and drops the
    `os_user` check in `Config::parse`.
  - `security-framework` is a macOS-only dependency. On Linux `seiji login` refuses, and the
    other client commands need `SEIJI_URL` and `SEIJI_TOKEN`.
  - `evidence.zip` is built with `ditto` on macOS and `/usr/bin/zip -r -y` on Linux, so a Linux
    node (I1) needs the `zip` package.
  - `src/jpeg.rs` makes every JPEG: screenshots (the daemon reads the PNG as the account with
    `cat`) and run image previews. The daemon now decodes screenshots itself, not `sips` as the
    account; [security.md](../security.md) says so.

### L2. Linux root helpers and services

- **Build:** `exec-as`, `exec-drop`, `kill-as` on Linux (no launchd step; `initgroups`, `setgid`,
  `setuid`, then a failed `setuid(0)`); tenant provisioning on Linux; systemd units; the
  `nftables` IMDS rule in the install docs; the [security.md](../security.md) review.
- **Tests:** the helper argument and validation tests on Linux; a root test in CI on the Linux
  runner (it has passwordless sudo) that provisions a tenant and runs a command as it.
- **Done:** both CI jobs pass; `seiji doctor` for a tenant on a real Linux host at I1.
- **Notes:**
  - `src/tenant.rs` has no `mod unsupported` any more. The rules are one pure function,
    `check_tenant(name, uid, groups, tenant_gid, admin_gids)`, shared by both systems;
    `validate_tenant`, `exec_drop`, `drop_to`, `kill_as` are shared too. Only `exec_as` (Linux: it
    calls `exec_drop`), `admin_gids`, `provision` and a few constants (`MIN_TENANT_UID`,
    `TENANT_PATH`, `TENANT_SHELL`, `OS_NAME`) differ by `cfg(target_os = "macos")`.
  - Linux admin groups: gid 0 plus `sudo`, `wheel`, `adm` where they exist (looked up by name).
  - Linux `provision`: `groupadd --system seiji-tenants`; `useradd --create-home --home-dir
    /home/<account> --gid seiji-tenants`; then `usermod --lock --shell /usr/sbin/nologin --gid
    seiji-tenants [--append --groups kvm]`; home mode `0700`. The primary group is
    `seiji-tenants` so the nftables metadata rule in install.md can match tenant sockets with
    `meta skgid`. Account names may not start with `-` (both systems).
  - Same paths on Linux as on macOS (`/usr/local/bin/seiji`, `/usr/local/etc/seiji/seiji.json`,
    `/usr/local/var/seiji`), so the rule in `deploy/sudoers.seiji` is unchanged. The daemon account is a
    system account with home `/var/lib/seiji`. Logs go to the journal.
  - `deploy/seiji.service`: `KillMode=mixed` (only the daemon gets `SIGTERM`, like launchd),
    `TimeoutStopSec=120`, `ProtectSystem=full` with `ReadWritePaths=/usr/local/var/seiji`,
    `PrivateTmp=yes`, `ProtectControlGroups=yes`. No `NoNewPrivileges=` and no option that may
    imply it (sudo is setuid), no `ProtectHome=` (tenant homes in `/home`). C6 can install it
    as is.
  - `scripts/ci-linux-root.sh <binary>` (root) is the root test; the CI step builds the debug
    binary first. It changes the machine: run it only on a runner or in a container.
  - The strings that still said "macOS account" on Linux (`user … has no macOS account` in
    `src/exec.rs` and `src/pool.rs`, `macOS account … is missing` in `src/pool.rs`, and the
    `user remove` output) now say "tenant account"; C4 changed them with their docs.

## Control node

### K1. Container image

- **Build:** a `Dockerfile` (Linux, multi-arch): `seiji` and a pinned `rqlited` with checksums;
  non-root user; read-only root filesystem; one data volume. The release workflow builds and
  pushes it.
- **Tests:** CI builds the image, starts it, checks `/healthz`, and starts `rqlited` in it.
- **Done:** CI passes.
- **Notes:**
  - `Dockerfile` and `.dockerignore` at the root. Runtime base `gcr.io/distroless/cc-debian12`
    (glibc, libgcc, CA certificates; no shell, no package manager). `/usr/local/bin/seiji`,
    `/usr/local/bin/rqlited` and `rqlite` (10.10.2, SHA-256 per architecture in `ARG`s; bump the
    version and both sums together). User `seiji`, uid/gid 10001, `HOME=/data`, `WORKDIR /data`,
    `VOLUME /data` owned by 10001, `TMPDIR=/tmp`. Ports 4780, 4001, 4002. Default `CMD` is
    `seiji --help`: every container names its command.
  - The build stages run on the build platform and cross-compile (`--target`, Debian cross gcc),
    and the last stage has no `RUN`, so arm64 builds on an amd64 runner without QEMU.
  - The context is `Cargo.toml`, `Cargo.lock`, `build.rs`, `src/` and `release/signing.pub` (the
    release key the binary pins, since R2) only; a new file the build reads outside `src/` must go
    into `.dockerignore`'s allow list. No `.git`: `build.rs` falls
    back to the `SEIJI_COMMIT` environment variable (the `SEIJI_COMMIT` build argument) when
    `git` does not know the commit.
  - The Rust image is `rust:1.89-bookworm` (the `rust-version`); bump `RUST_VERSION` with it.
  - `.github/workflows/image.yml` builds linux/amd64 and runs `.github/image-smoke.sh <image>
    <commit>` when the Dockerfile, `.dockerignore`, `build.rs`, `Cargo.*` or the script change.
    The script checks `seiji --version`, `rqlited -version`, `rqlited` `/readyz` and `seiji
    serve` `/healthz`, both with `--read-only --tmpfs /tmp` and a volume on `/data`. The
    smallest config `serve` starts with has no platform section (see the script). K2 and C3
    extend it: `seiji serve` against the `rqlited` container.
  - `release.yml` job `image` (the only one with `packages: write`) pushes `:<tag>` and
    `:latest` for linux/amd64 and linux/arm64; a dry run builds both and pushes nothing.

### K2. Control node packaging

- **Build:** the plain-host path (`seiji cluster init --role control`), a `compose.yaml`, and
  `deploy/k8s/` (StatefulSet of one, PersistentVolumeClaim, Service, PodDisruptionBudget,
  NetworkPolicy, Secret references) with overlays for Tailscale, Mesh and a LAN. In the
  [K1](#k1-container-image) image, the first start on an empty volume runs `seiji cluster init`
  with the CAs from secrets (moved from K1: it needs C6).
- **Tests:** CI starts a control node each way (Linux runner, Docker, kind); the image's `seiji`
  joins a test rqlite cluster (moved from K1: it needs C3); in kind a rescheduled pod keeps its
  Raft identity; a node outside joins it.
- **Done:** CI passes; [install.md](../install.md) has the three ways.
- **Notes:**
  - Command: `seiji cluster run-control` (`src/container.rs`, `ContainerOps: HostOps`). It runs as
    the image's user, not root, and is the container's main process: it starts `rqlited` and
    `seiji serve` as children (own process groups, `kill_on_drop`), and on `SIGTERM`/`SIGINT`
    stops the daemon (120 s, it releases its leases through the store) then `rqlited` (20 s);
    when a child ends it stops the other and exits 1. `rqlited` is a child, not a sidecar: the
    first start needs it before the daemon, and the daemon's shutdown needs the store; a sidecar
    would stop at the same time as the daemon in Kubernetes.
  - First start = no config, or one without `cluster`: writes the base config (`--base-config` /
    `SEIJI_BASE_CONFIG`, else `host::new_control_config` listening on `0.0.0.0`), waits up to
    60 s for the advertised name to resolve (a pod's DNS record lags), then `host::init` with
    `InitArgs::ca = Some(GivenCa::in_dir(--ca-dir))` and `show_token: false`. With a given CA,
    `init` copies the root and the store CA's certificate into `cluster/` (`admitted.json` must
    go beside the store CA's) and points `cluster.enrollment.caCertFile`, `caKeyFile` and
    `storeCaKeyFile` at the secret: no CA key on the volume. The admin token is never shown;
    `seiji user rotate-token admin` in the container gives one (decided over a token file on the
    volume: distroless has no `cat` or `tar`, so it would need `kubectl exec` anyway).
  - Later start = config with `cluster`: `RqlitePlan` rebuilt from the config (node id, first
    advertise host, `<dataDir>/rqlite`, `join: None`, voter) and the layout's ports; a
    `--node-id`/`--advertise` other than the config's is refused (one volume, one Raft
    identity).
  - Layout: `container::layout(config)`: `Layout::for_config` with `data_dir` = `state/` beside
    the config's directory. The image sets `SEIJI_CONFIG=/data/etc/seiji.json` (so `/data/etc`,
    `/data/etc/cluster`, `/data/state`; a subdirectory because a PVC's root is often not the
    user's or is group-writable, which `check_new_dirs` refuses). Exec'd commands find the config
    without `-c`. The Dockerfile also exposes 4781 and 4782.
  - The first advertise host must resolve inside the container and be listenable there:
    `hostAliases` (Kubernetes) or `extra_hosts` (Compose) to `127.0.0.1` for a node-network
    name; the base uses the headless Service name (`publishNotReadyAddresses`). An IP the pod does
    not own (a LoadBalancer's) fails `init`'s listen check: use a DNS name.
  - `.dockerignore` now lets in `deploy/seiji.service` and `deploy/dev.seiji.daemon.plist`
    (`include_str!` of `src/host.rs` since C6b; the image build failed on main without them).
  - CI (`image.yml`): every push to main, and PRs on the packaging, `src/host.rs` or
    `src/container.rs`. `image` builds and runs `.github/image-smoke.sh`, then saves the image as
    an artifact for `control-host` and `control-kind` (`.github/control-smoke.sh host|kind`).
    The kind job applies `.github/kind` (the base, image `seiji:ci`, the docker range in the
    NetworkPolicy); the runner routes the ClusterIP of `seiji-node` through the kind node, maps
    the pod's headless name to it, and joins as a second voter with `sudo seiji node join`; then
    the pod is deleted again and must come back ready, which needs the runner's vote through
    `seiji-node` before the pod is ready. That job also covers C6b's `node join` on Linux with
    systemd; `control-host` covers `cluster init --role control`.
  - Verified locally (colima, arm64), before the security review: image smoke, `compose.yaml`
    up/exec/down, both `control-smoke.sh` modes inside the colima VM. The review fixes ran in CI
    only.
  - Security review of #66:
    - Services: the node ports never wait for readiness (a restarted voter is ready only once
      Raft has a quorum): the headless `seiji-control`, `seiji-node` (ClusterIP, for tunnel routes
      and proxies; `mesh` routes it) and `seiji-lan` set `publishNotReadyAddresses`; `seiji` is
      HTTP (4780) only, ready-only.
    - First start: `clear_unfinished` deletes a `cluster/` and `<dataDir>/rqlite` that a start
      left before it wrote the config's `cluster` section (only directories of the container's
      user, never through a symlink), so an interrupted first start is started over instead of a
      crash loop. A base config's `dataDir` must be under the volume (`container::volume`).
    - Later start: `plan_of` refuses `<dataDir>/rqlite` without `raft.db` (it would start a new,
      empty cluster under the old id) with the recovery steps.
    - `tailscale` overlay: no token in the pod; a projected token volume for the sidecar only;
      the state Secret made by the overlay, the Role `get`/`update`/`patch` on it alone; the
      sidecar drops every capability but `NET_ADMIN`/`NET_RAW`, no privilege escalation, image
      pinned by digest (cloudflared too); `/dev/net/tun` from a device plugin, never
      `privileged`.
    - NetworkPolicy: each pod-label rule also names its namespace (`kubernetes.io/metadata.name`,
      placeholders `change-me-node-network` and `change-me-entry`). PDB:
      `unhealthyPodEvictionPolicy: AlwaysAllow`.
  - **I2:** pick the overlay of the node network and set the values its `kustomization.yaml`
    lists (names, Secrets `seiji-tailscale`/`seiji-tunnel`, ranges, the NetworkPolicy's namespace
    names). The Secret `seiji-ca` holds the five files of `seiji cluster ca init` without
    `root-ca-key.pem`; feed it from the secrets manager (External Secrets or the like) with those
    exact keys. Pin the image tag. After the first start, `kubectl exec seiji-control-0 -- seiji
    user rotate-token admin` for the admin token, then `seiji login` from a Mac. Label the
    tunnel/ingress pods `seiji/entry=true` and set `change-me-entry` to their namespace. The
    `mesh` overlay's cloudflared carries only WARP → cluster (route the ClusterIP of
    `seiji-node`); Raft and the node API also dial from the control node to the Mesh nodes, so I2
    needs a WARP Connector path for 100.96.0.0/12 (or the `tailscale` overlay, whose sidecar needs
    `NET_ADMIN` and `/dev/net/tun`). The base config is read only at the first start: set seats
    and quotas through `SEIJI_BASE_CONFIG` before it (a ConfigMap), since the image has no editor;
    a later change means a new volume or a write through `kubectl exec` with a tool the image
    lacks (not built). Not built either: a CA rotation in the container. Backups (K3) restore
    into a container's first node with `run-control --restore` (`SEIJI_RESTORE`; see K3). The
    org's GHCR package is private, so a cluster without a GHCR credential pulls from the ECR
    mirror ([install.md](../install.md#mirror-the-image-to-ecr)): an ECR repository `seiji`, an
    OIDC role for `v*` tags of this repository, and the repository secrets `MIRROR_REGISTRY`,
    `MIRROR_AWS_ROLE_ARN`, `MIRROR_AWS_REGION`. Releases before the setup (v0.6.0) are copied by
    hand once.

### K3. Backups

- **Build:** an hourly rqlite backup to S3; a restore runbook.
- **Tests:** a restore into an empty cluster brings back users, leases and runs (S3-compatible
  server in CI when available).
- **Done:** CI passes; the runbook in [install.md](../install.md).
- **Notes:**
  - Schema 10 (`MIGRATIONS[9]`): `backups` (`id`, `node_id`, `object_key`, `claimed_at`, `size`,
    `sha256`, `done_at`, `error`). `tests/store.rs` checks the newest migration with
    `NEWEST_SCHEMA` now (the `backups` table); the next migration updates it.
  - Job (C9 style, `backup::spawn` from `serve`, its own task, not the reaper's or
    `cluster::spawn_jobs`): on every node with `storage` and `backup.enabled` (default true), also a
    single host. Id `hourly-<unix hour>`; `Store::claim_backup` is one upsert with `RETURNING`
    whose `WHERE` lets the same node and time in again (idempotent write) or takes over a claim
    older than `TAKEOVER_SECONDS` (30 min) that is neither done nor failed. A failed backup records
    `error` and is not taken over: the next hour tries. Loop: at start, then the next hour plus up
    to 120 s; after a lost claim it looks again in 30 min. Time comes from Rust (`now()`), so
    `backup::hourly(pool, at)` is the tests' seam.
  - Write: rqlite `GET /db/backup?compress&noleader` (the node's own `rqlited`; verified on 10.10
    that a follower serves it, and that `/db/load` does not take gzip), 600 s timeout; SQLite
    `VACUUM INTO` on a second, read-only connection of its own (the store's one connection stays
    free; WAL lets writers go on), then gzip. `backup::check` decompresses it whole (rqlite reports
    a stream error only in a trailer) and checks the SQLite header before the upload. The scratch
    directory `<dataDir>/run/backup-<uuid>` is a drop guard (`Scratch`): it goes also when the task
    is cancelled. Dependency: `flate2` (already built through `png`, no new crate in the lock).
  - Keys: `<prefix>backups/<yyyy>/<mm>/<dd>/<hh>-<node>.sqlite.gz` (UTC; `backup now`:
    `<hh><mm><ss>-<node>-<first 8 hex of the claim's UUID>`, so two in one second keep apart), and
    `<key>.sha256` in `sha256sum` form. `finish_backup` applies only while the claim is this
    node's; else the node deletes its objects. Pruning: only after a backup that went through, by
    `claimed_at`, objects then row; the store lists what to prune (still no bucket listing, no XML).
  - `POST /v1/admin/backups` (`backup::start_now`) claims, answers `202` `{key, node}`, and takes
    the backup on a spawned task; `backup now --remote` prints the key and points at `backup
    list`. On the store's host, `backup now` still waits for the upload.
  - Restore: refuses a target that is not empty (an rqlite with any table, as import; a SQLite
    path that exists, or has a `-wal`, `-shm` or `-journal` beside it, checked in `restore` and
    again right before the `hard_link`, which never replaces a file), a missing or wrong checksum
    (`--sha256`, else the `.sha256` beside the file or key), a file that is not a whole Seiji
    database, and a newer schema. Into SQLite only a single host's backup (decision): one that
    names a node other than `local` in `nodes`, `leases` or `apps` is refused, since a single host
    recovers and retains only `local` and runs no lost-node job, so the cluster's active leases
    would be billed up to now. Ending and adopting them instead was not taken: builds on other
    nodes' disks would become `local` ones that are not there. `/db/load` streams the file with a
    600 s timeout of its own (`LOAD_TIMEOUT`); import uses the same path. No row changes
    (decision): leases active at the backup end through the paths that exist, at their node's
    first start (`recover`, `server_restart`) or by the lost-node job (`worker_lost`), billed at
    `max(last_activity_at, started_at)` (AGENTS 4.4).
    The CLI prints what to redo: users, tokens rotated since, nodes joined or removed since (deny
    list), join tokens, the CA. A backup holds its own claim unfinished; `list` shows it
    `unfinished` in a restored store.
  - `import_sqlite` and the restore share `empty_rqlite(cfg, verb)`. `restore` is local only (the
    wildcard arm of `cluster_cmd`); `backup` takes `--remote`.
  - Tests: `tests/backup.rs`; the restore, refusal, claim and route tests use a backup file from
    `Store::write_backup` and need no bucket; the bucket tests (hourly upload and restore from a
    key, one upload per hour, pruning, a damaged object, `backup now|list --remote`, two backups
    on request at once) use the fake S3. A silent bucket (`s3::silent`) tests the `202` and that a
    backup cut short leaves no scratch directory. CI's rqlite pass gained `--test backup`.
  - **K2 × K3:** `seiji cluster run-control --restore <key|file> [--sha256]` (`SEIJI_RESTORE`,
    `SEIJI_RESTORE_SHA256`): on a volume whose config has `cluster` and whose `<dataDir>/rqlite`
    is empty or missing, it starts `rqlited` alone (same node id and addresses, no join), runs
    `backup::restore` into it with `<dataDir>/run` as scratch (the pod's `/tmp` is a 64 MiB
    memory volume), then starts `serve`. On a failure it stops `rqlited` and deletes the new
    directory. Refused on Raft state, on a directory that holds other files, and on a first start.
    `container::plan_of` returns the decision (`Later::Run` or `Later::Restore`), unit-tested;
    `tests/join.rs` runs the restore start end to end with `rqlited` and its TLS.
  - Open: no `seiji doctor --cluster` check of backups (age of the last `done`); a backup above
    5 GiB compressed fails (one `PUT`). The container restore needs the volume's config and
    `cluster/`: a control node whose whole volume is lost has no restore path yet (a first start
    writes a store, so the restore refuses it). Not run in a real container or pod yet.
  - **I5 (bucket policy additions for backups):** the nodes' role already covers
    `<prefix>backups/*` (`Put`, `Get`, `Delete` on `<prefix>*`). The lifecycle rule must be per
    prefix: `<prefix>apps/` and `<prefix>runs/` at the longest retention plus a margin (8 days),
    `<prefix>backups/` at `backup.keepDays` plus a margin (e.g. 35 days), not one rule on the
    whole prefix, which would delete backups after 8 days. Default encryption (SSE-S3, or SSE-KMS
    with a key policy for the nodes' role and the restore role only). A separate restore role
    for the operator with `s3:GetObject` on `<prefix>backups/*` and `s3:ListBucket` with a
    `<prefix>backups/` prefix condition, used only during a restore. Optional: Versioning with a
    noncurrent expiry, or Object Lock, on `<prefix>backups/`, so a compromised node cannot delete
    the backups for good. Then a backup and a restore drill on test hosts.

### K4. Control node import

- **Build:** `seiji cluster run-control --import <file> --import-node <id>` (`SEIJI_IMPORT`,
  `SEIJI_IMPORT_NODE`): the first start of a control node in a container loads a single host's
  `seiji.db` from the volume instead of adding the first admin, so the cut-over (I4) with the
  control node in Kubernetes keeps the users, their tokens and the ledger. `seiji cluster import
  --node <id>`.
- **Tests:** a first start with an import serves the imported users with their tokens and no
  `admin`; the single host's rows go to the import node; a later start with the import is
  refused; a failed import leaves the volume as before; `cluster import --node`, and its refusal
  of an rqlite that is not empty.
- **Done:** CI passes; [install.md](../install.md#move-a-single-host-into-the-cluster) has the
  steps.
- **Notes:**
  - Why: `run-control` always ran `host::init` with the first admin, and `cluster import`
    refuses an rqlite with any table, so a control node that had started could never take the
    file. The C6b note's "`init --role control` plus `cluster import` by hand" did not work.
  - `host::InitArgs::import: Option<Import { file, node_id }>`, for a control node only; a device
    host's own `<dataDir>/seiji.db` becomes the same `Import` with its own node id. With an
    import, `init` writes `cluster` and `store`, leaves `adminUsers` alone, skips `user add`, and
    runs `seiji cluster import <file> --node <id>` as the daemon account; it warns when
    `adminUsers` is empty. `adminUsers`, `seats` and the quotas come from the base config.
  - Mapping (decision): the `local` rows (leases and builds; runs follow their leases) go to
    `--import-node`, the id the single host joins with later, not to the control node. That
    host's disk holds the builds and its devices ran the leases, so its retention deletes the
    builds and its first start's `recover` ends a lease still active (`server_restart`, billed
    at `max(last_activity_at, started_at)`), the rules the import and the restore already follow;
    nothing else changes at import. Giving them to the control node was not taken: its
    retention would look for files it lacks, and its recovery would end the leases without
    reaching their devices. Until the host joins, a lease left active counts for its user's
    concurrency; a clean stop of its daemon ends them first. No `nodes` row exists for the import
    node until it joins (the `local` row goes). `--import-node` has no default (clap `requires`),
    and may not be the control node's id or `local`.
  - The file and `host::check_init` (the admin's name, the node id, the import's node) are
    checked before anything is written, even the base config (review of #75): its canonical
    path under the volume, a regular file, not in `cluster/` or `<dataDir>/rqlite` (the first
    start deletes those), and a Seiji database (`store::require_seiji_database`, a `users`
    table). `--import` conflicts with `--restore`; `plan_of` refuses it on a later start.
  - When `host::init` fails with an import, `container::undo_import` stops the children, takes
    `cluster` and `store` out of the config and runs `clear_unfinished`, so the next start is a
    first start again. Without it, a failed import left a config with `cluster` over a store
    without the users, which a later start would serve.
  - A start killed during the import (a startup probe that gives up, a stop past the 150 s
    grace) never reaches `undo_import`. So the first start writes `<config dir>/import-unfinished`
    before `host::init` and deletes it once `init` returned (the load, `adopt_single_host` and
    the daemon's start went through); `undo_import` deletes it after its undo. A start that finds
    it with `--import` strips `cluster` and `store` and goes on as a first start
    (`clear_unfinished`, then the import again); without `--import` it is refused and touches
    nothing. With no marker, a config with `cluster` is a node whose import finished, and
    `--import` stays refused there. The install.md import patch raises the startup probe to 30
    minutes (`failureThreshold: 360`), to be taken out with the import's variables.
  - `import_sqlite` takes a scratch directory: `cluster import` writes its `VACUUM INTO` copy to
    `<dataDir>/run`, not `$TMPDIR` (the pod's `/tmp` is a 64 MiB memory volume).
  - The image has no shell and no `tar`, so `kubectl cp` into it fails: install.md makes the PVC
    `data-seiji-control-0` by hand and copies through a throwaway pod as uid `10001` before the
    StatefulSet exists. Not run in a real container or pod yet.
  - **I2 × I4:** the control node's first start is the import. Do not start it in I2 before the
    file is on its volume, or give it a new volume for I4.

## Releases and updates

### R1. Release artifacts

- **Build:** on a published release: `seiji` for `aarch64-apple-darwin`, `x86_64-unknown-linux-gnu`
  and `aarch64-unknown-linux-gnu`, `seiji-sim` for macOS arm64, each as a `.tar.gz` with a
  `.sha256`, next to the Tern plugin. One version: `Cargo.toml`, `tern-plugin/plugin.toml` and the
  tag agree, and the workflow checks it. Each binary reports the tag's commit.
- **Tests:** the workflow runs on a test tag in a fork or with `workflow_dispatch` (dry run without
  upload).
- **Done:** a dry run builds every artifact.
- **Notes:** `.github/workflows/release.yml`. Jobs: `check` (tag without `v` = `Cargo.toml` =
  `plugin.toml`), `seiji` (matrix of the three targets on `macos-15`, `ubuntu-24.04`,
  `ubuntu-24.04-arm`; `cargo build --release --locked` from a full checkout of the tag; fails
  unless `seiji --version` prints `seiji <version> (<first 10 of the tag's commit>)`),
  `seiji-sim`, `tern-plugin`, and `upload`, the only job with `contents: write`. Each build job
  keeps its files as a workflow artifact; `upload` attaches them all with `gh release upload
  --clobber`, and only when every build passed. `workflow_dispatch` takes `tag` and `dry_run`
  (default `true`): run `gh workflow run release.yml -f tag=v0.6.0` on an existing tag; with
  `-f dry_run=false` it uploads to that tag's release. The Linux builds need L1; until then the
  workflow fails and a release gets no files. The version is `0.6.0` everywhere; a release bumps
  `Cargo.toml` (and `Cargo.lock`) and `plugin.toml` together. `seiji-sim --version` still prints
  its own version (`sim/main.swift`) and no commit. R2 can read the file names and SHA-256 files
  from the `upload` job's `dist/`.

### R2. Signed manifest

- **Build:** `release-manifest.json` (version, commit, channel, schema range, `updates_from`, host
  requirements, artifacts with URLs, sizes, SHA-256) and its ed25519 signature, made in a GitHub
  Environment with required reviewers; `seiji release verify <manifest> <sig>` against a pinned
  public key.
- **Tests:** verify accepts the real signature and refuses a changed manifest, a wrong key and an
  older version.
- **Done:** a dry run makes and verifies a manifest. Needs the Environment and the key, created
  by the operator or with the operator's approval.
- **Notes:**
  - `src/release.rs`: `Manifest` (`version`, `commit`, `channel` `Channel::Stable | Canary`,
    `schema` `Schema { expands_to, requires_at_least }`, `updates_from`, `host` map,
    `artifacts` `[Artifact { name, target, url, bytes, sha256 }]`; unknown fields are allowed).
    `verify(manifest_bytes, signature_text, &key, current: Option<&semver::Version>) ->
    Result<Verified>` checks the minisign signature first (prehashed ed25519 only, no legacy),
    then: semantic `version` and `updates_from`, `updates_from <= version`, 40-hex `commit`,
    64-hex `sha256`s, and `version >= current`. `Verified::artifact(name, target)` fails with
    `release <v> has no <name> for <target>`. `parse_key(text)` takes a `.pub` file's text or the
    base64 line and refuses the placeholder; `pinned_key()` is `release/signing.pub` embedded
    with `include_str!`. Crates: `minisign-verify` (no dependencies) and `semver`.
  - Schema range: `store::SCHEMA_VERSION` (the number of migrations) is `expands_to`;
    `release::SCHEMA_REQUIRES_AT_LEAST` (0: every migration is kept) is `requires_at_least`.
    `seiji release schema` prints both; the workflow reads them from the tag's x86_64 Linux build.
    A contract migration must raise `SCHEMA_REQUIRES_AT_LEAST`.
  - `release/requirements.json` holds `updates_from` and `host` (macOS, Xcode, AXe minimums, as
    `>=X.Y` strings). Bump it in the release that needs it. The `rqlite` entry of
    [cluster.md](cluster.md#releases) is not there yet: add it when hosts run `rqlited` (C3, C6).
  - `release.yml`: `manifest` (after the three builds; `scripts/release-manifest.sh <tag>
    <channel> <dist> <seiji>`; channel `canary` for a prerelease) and `sign` (environment
    `release` unless a dry run; minisign from apt; `RELEASE_SIGNING_KEY` is the whole unencrypted
    secret key file; signs with trusted comment `seiji <tag>`; then the tag's seiji verifies the
    three `seiji` targets, with the pinned key, or `--key` the run's key in a dry run). `upload`
    now also needs `sign` and attaches `release-manifest.json` and
    `release-manifest.json.minisig`. `check` fails a non-dry run while `release/signing.pub` is
    the placeholder. The empty-string `environment` of a dry run follows GitHub's rule that an
    empty name means no environment; the first dry run on GitHub confirms it.
  - For R3: the updater reads the key from `updater.json` and calls `release::parse_key` on it,
    then `release::verify(&manifest, &sig, &key, Some(&running_version))` (or `None` with
    `allowDowngrade`), then `verified.artifact("seiji", TARGET)` (and `seiji-sim` on macOS), and
    checks each download's size and SHA-256 against it before the install. `manifest.host` holds
    the strings; R3 parses the `>=` ranges. Equal versions pass `verify`; the updater skips a
    release it already runs. R3 also checks `manifest.channel` against its own channel.

### R3. Root updater

- **Build:** `seiji updater` as root (launchd, systemd): its root-owned config, the question to
  the daemon on a unix socket, download, verify, atomic install, version check, rollback, the
  window. The [security.md](../security.md) review.
- **Tests:** against a local release server in a test: an approved release installs; an unsigned,
  older or wrong-checksum one is refused; a daemon that fails its health check is rolled back.
- **Done:** the suite passes, plus the new tests.
- **Notes:**
  - `src/updater.rs`. Root side: `UpdaterConfig` (`updater.json`, `deny_unknown_fields`;
    `parse` validates, `load(path)` also refuses a file or directory that root does not own or
    that its group or others may write, via `check_trusted(path, uid, mode, owner)`),
    `run(&config, &current, &reqwest::Client, &dyn Host) -> Result<Outcome>` with
    `Outcome::{Current, Deferred, Skipped, Installed}`, the `Host` trait (`restart`,
    `tool_version`) and `System`, its real side (`restartCommand`; `sw_vers`, `xcodebuild`, `axe`
    run as `nobody`). `release_client()` is HTTPS only. `main` is the CLI: root check, `load`,
    `run`, one log line per decision on stderr, exit 1 on an error. `current` is the running
    binary's `CARGO_PKG_VERSION`; `TARGET` comes from `build.rs` (`SEIJI_TARGET`).
  - Order of a run: manifest and `.minisig` (`<manifestUrl>.minisig`), `release::verify` with
    `Some(current)` unless `allowDowngrade`, channel (`stable` takes stable; `canary` takes both),
    same version, `updates_from`, the lock (`<installDir>/.lock`, `flock`), a failed marker
    (`<installDir>/failed/<version>`, mode 600: only root reads it), host requirements (an
    unknown key is not checked), `windowHours`, the daemon's answer, the downloads into
    `<installDir>/.staging-<version>`, the daemon's answer again, the running version kept in
    `<installDir>/<current>/`, the install (`<bin>.new`, rename), restart, health
    (`seiji --version` of `bin` equals `seiji <version> (<commit 10>)`, and `healthUrl` answers
    2xx, polled every second), rollback or prune.
  - Daemon side: `updater::listen(pool, shutdown)`, called in `serve` after `cluster::start`,
    binds the socket (mode 600) and writes one JSON line per connection, `Answer { active_leases,
    draining, may_restart }`, from `updater::answer(&pool)`; the updater sends nothing.
    `may_restart` is `active_leases == 0` on this node. The test harness (`start_node`) does not
    start it; tests call `updater::listen`.
  - **R4:** put the turn logic into `updater::answer` (`may_restart` only when the node holds the
    turn and has drained); `draining` already reads `nodes.state`. The updater ignores unknown
    answer fields, so a `version` field can be added; if the turn is for one version, make the
    updater defer unless it equals the verified manifest's version (timing only, never what).
    Today a lease admitted between the second answer and the restart ends with `server_shutdown`;
    draining before answering yes closes that gap. The updater cannot see whether the restarted
    daemon runs the new commit (`/healthz` says only `ok`): an answer field with the daemon's
    commit would let it check. A rollback exits 1 and leaves the daemon on the old version with
    nothing that tells the cluster: R4 pauses the row when the node is back on the old commit
    after its turn (or the updater writes the marker readable). The services run every 15
    minutes (`StartInterval` 900, `seiji-updater.timer`); the design's 30 s question needs a
    shorter interval or a loop that asks the socket before fetching the manifest.
  - `tests/updater.rs`: `World` (`setup` with the socket, a release server of `Files`, a `Key`
    that signs in minisign's prehashed format with `aws-lc-rs` and `blake2`, dev-dependencies
    only), `FakeHost`. R4's fake updaters can reuse `Key` and `publish`.
  - Not verified on a real host: root-owned files, `/usr/bin/tar` and `chown` as root,
    `launchctl kickstart -k`, `systemctl restart`, the probes as `nobody` (`xcodebuild -version`
    with an empty environment), a real GitHub release with redirects. Run `sudo seiji updater`
    on the Mac and the Linux host before turning the services on.

### R4. Cluster rollout

- **Build:** the `rollout` row in [cluster.md](cluster.md#the-rollout): insert by the first node
  that finds a release, turns, drain, health, soak, pause, resume, abort, and the pause of a turn
  held too long; `seiji cluster update …`.
- **Tests:** three in-process nodes with fake updaters: a release reaches each node in turn, never
  two at once, with no lease ended; a failing canary pauses it; a node that dies on its turn
  pauses it.
- **Done:** the suite passes, plus the new tests.
- **Notes:**
  - Changed from the design: **the root updater finds the release, not the daemon.** It
    already fetches and verifies every 15 minutes, so the daemon needs no manifest URL, key or
    channel. The socket now carries a question: the updater writes one JSON line,
    `updater::Question { version, commit, schema, skipped, outside_window }` from the verified
    manifest, then reads `Answer { active_leases, draining, may_restart, wait }`.
    `updater::ask(socket, &question)`; `updater::answer(pool, &question)` is the seam the tests
    call. A skip (channel, `updates_from`, failed marker, host requirements) is told too
    (`skipped: Some(why)`), and pauses a running rollout at that node's place
    (`Store::skip_turn`). Outside `windowHours` the updater asks with `outside_window: true` and
    ignores the answer; the daemon only refreshes `asked_at` (`Store::keep_turn`) and never says
    Restart. security.md has the new protocol. The first R4 release is rolled out by pre-R4
    updaters, which ask nothing.
  - Policy: `cluster.updates` (`mode` `approve`|`auto`, `canary`, `soakMinutes` 30,
    `drainMaxMinutes` 60, `healthSeconds` 300) in `seiji.json`, not a `settings` table yet. The
    inserting node writes `soak_seconds`, `drain_seconds`, `health_seconds` and `canaries` into
    the row, so every node follows one policy. The window stays `windowHours` of `updater.json`.
  - Schema 8 (`MIGRATIONS[7]`): `rollout` with `commit_sha`, `canaries`, the three durations,
    `drained`, `asked_at`, `restart_at`, `healthy_at`, `created_at` beyond the design's columns
    (cluster.md has the table). JSON1 (`json_extract`, `json_insert '$[#]'`, `json_each`,
    `json_array_length`) runs on both backends. `tests/store.rs` now drops `rollout` for the
    "newest migration" test: a later migration moves it again.
  - Store writes (all conditional, all `execute_idempotent`): `insert_rollout` (schema range and
    "no other unfinished row" in the `WHERE`), `join_rollout` (appends a late node; `done` runs
    again), `take_turn` (refresh or take, at the position, only while no row has `current`, and
    drain, in one transaction), `restart_turn` (no active lease, in SQL; sets `restart_at` at
    every yes), `keep_turn`, `turn_healthy` (the node's heartbeat has `commit_sha`; `again` resets
    `healthy_at` for a new process; undrain only `healthSeconds` after `healthy_at`), `pass_turn`
    (`healthSeconds` after `healthy_at`, plus the soak for a canary, which must be `active` with
    a fresh heartbeat on the release), `release_turn` and `fail_turn` (`end_turn`),
    `pass_position`, `skip_removed`, `pause_held_turns`, `set_rollout_state` (admin).
  - Decisions: the drain timeout lets the turn wait (cluster.md): a node keeps its turn and
    drains while its updater asks (`asked_at`, also outside the window); only `drainMaxMinutes +
    healthSeconds` without an ask clears and pauses it. `healthSeconds` counts from the last
    `restart_at` (the updater's second ask, right before its restart). A restart that does not
    come back healthy in time pauses the rollout but keeps `current` and the drain until the
    node heartbeats again on either commit (or is removed): its rollback may be under way, and
    the one-turn guard stays. A next node that has not taken its turn for `drainMaxMinutes +
    healthSeconds` (`max(since, asked_at)`) pauses it, naming the node and its state: a `lost`
    node is paused for, not skipped, so it gets the release when it is back. A node back on the
    old commit is detected by the daemon: `current = me`, `restart_at` set, another commit, and
    this process never took the turn nor found itself healthy (`Pool::rollout_held`, in
    memory), also during a canary's soak. A restart during the drain (before `restart_at`) keeps
    the turn. Pause and abort do not clear a turn whose restart is under way. The default canary
    is the first `active` node. One unfinished rollout at a time: a newer release (semver, in
    Rust from a read; the SQL guard keeps it to one row) waits; publishing one mid-rollout stalls
    the older rollout until it pauses, and only an abort lets the newer one start (then three
    versions can run until it is done).
  - `Pool::commit` replaces `crate::COMMIT` in the heartbeat; `Pool::with_commit` is the test
    seam. The harness's `Node` has `stop`; `Nodes::stop(i)` and `Nodes::restart(i, commit)`.
    `tests/rollout.rs` runs nodes with `"nodeApi": null` (a restart rebinds no port) and calls
    `rollout_job` itself; CI's rqlite pass runs `--test rollout`.
  - Not built: the design's fuller health self-check (preferences table, `axe`, `seiji-sim`,
    peers, S3, a doctor boot); health is the heartbeat with the release's commit. The 30 s
    question: the updater still runs every 15 minutes, so a rollout of N nodes takes at least N
    updater runs. rqlite voters' own updates (design, Releases) are not coordinated. A release
    on another channel than some nodes' pauses at those nodes: keep one channel per cluster.
  - **K2/C6b:** a node's `cluster.updates` should be the same on every node; `node join` can
    copy the control node's. **C10/S3, later migrations:** renumber after schema 8 as usual.

## Infrastructure

These steps change hosts, Kubernetes or Cloudflare. Each needs the operator's approval right
before it runs; the plan only prepares the runbook.

| Step | What | Needs |
|---|---|---|
| I1 | The Linux Android host: an instance with KVM, the SDK and AVDs, Seiji in `shared` mode | L1 (L2 for tenant accounts) |
| I2 | The control node in the operator's Kubernetes cluster, on the chosen node network, with its Secret from the secrets manager | K2, C6 |
| I3 | The node network for the Mac and the Linux host (Mesh profile and Gateway policies, or tailnet tags and ACLs), and the public entry: the shared tunnel with a connector on every node, one tunnel and hostname per device node, Access hostnames | C6 |
| I4 | Cut over: stop the single host's daemon, copy its `seiji.db` onto the control node's volume, start the control node for the first time with `SEIJI_IMPORT` and `SEIJI_IMPORT_NODE` (the id the Mac joins with, [K4](#k4-control-node-import)), join the Mac with that id and the Linux host, move the public hostname to the shared tunnel, `seiji doctor --cluster` on every node | C9, K4, I1, I2, I3 |
| I5 | The S3 bucket and its policies | the operator's bucket and account |
