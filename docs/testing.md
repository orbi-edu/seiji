# Testing

This document tells you how to run the checks, what the tests in `tests/` and the unit tests in `src/` cover, and how the test harness works. It also tells you how to check a real Mac with `seiji doctor` and a manual smoke test, and gives the rules for new tests.

## Contents

- [Run the checks](#run-the-checks)
  - [The image and the control node](#the-image-and-the-control-node)
- [Test layout](#test-layout)
- [The tests](#the-tests)
- [The harness](#the-harness)
- [What the tests do not cover](#what-the-tests-do-not-cover)
- [Check a real host](#check-a-real-host)
- [Manual smoke test on a real Mac](#manual-smoke-test-on-a-real-mac)
- [Rules for new tests](#rules-for-new-tests)

## Run the checks

You need Rust 1.89 or later on macOS or Linux. On Linux Seiji builds the Android path only: the simulators' preferences table (`src/simprefs.rs`) is left out. The tests need no simulator, no Xcode, no AXe, no Maestro and no network. They use `ditto` on macOS, which every Mac has, or `zip` on Linux to build `evidence.zip`. `tests/tern.rs` also needs `tern` on `PATH`; without it, the test prints `skipped: tern is not on PATH` and passes. The rqlite tests in `tests/store.rs` need `rqlited` (10.x) on `PATH`; without it, each prints `skipped on rqlite: rqlited is not on PATH` and passes. The mutual TLS test also needs `openssl` to make its certificates. The S3 tests in `tests/storage.rs` and `tests/backup.rs` need nothing: they run against a fake S3 inside the test process ([S3 for the storage tests](#s3-for-the-storage-tests)).

1. Run all tests:

   ```sh
   cargo test
   ```

2. Run one test:

   ```sh
   cargo test --test e2e enforces_concurrency_capacity_and_ownership
   ```

3. Run the tests of one file:

   ```sh
   cargo test --test runs
   ```

4. Run the unit tests only:

   ```sh
   cargo test --lib
   ```

5. Run the linter:

   ```sh
   cargo clippy --all-targets -- -D warnings
   ```

6. Check the format:

   ```sh
   cargo fmt --check
   ```

7. Run the rqlite pass: the store, end-to-end, admin, admin API, runs, cluster, node API, join, rollout, storage and backup tests with the store on rqlite. Each test starts its own `rqlited` (with `-fk`, on free ports, in a temp dir) and stops it at the end; the root commands' tests in `tests/join.rs` start one `rqlited` per node, with the TLS that `seiji cluster init` and `seiji node join` give it. It fails, instead of skipping, when `rqlited` is not on `PATH`:

   ```sh
   SEIJI_TEST_STORE=rqlite cargo test --test store --test e2e --test admin --test admin_api --test runs --test cluster --test node_api --test join --test rollout --test storage --test backup
   ```

CI (`.github/workflows/ci.yml`) runs with `RUSTFLAGS=-D warnings` on `macos-15` and on `ubuntu-latest`. Both run `cargo fmt --check`, `cargo clippy --all-targets --locked` and `cargo test --locked`. The macOS job also builds the screen helper `seiji-sim` with the release's `swiftc` command, so Swift that the runner's Xcode does not accept fails a pull request, not a release. The Linux job installs `rqlited` 10.10.2 first (pinned, with its SHA-256 checked), so its `cargo test` runs the rqlite tests of `tests/store.rs` too; then it runs the rqlite pass. Then it runs `sudo scripts/ci-linux-root.sh target/debug/seiji`, the root test of the Linux root helpers: it installs the binary and the sudoers rule, creates the daemon account and a tenant with `seiji tenant provision`, runs `/usr/bin/id`, `env` and `pwd` through `sudo -u seiji sudo -n seiji exec-as`, and checks the uid, the groups, the pidfile, the environment and the working directory. It checks that `kill-as` stops the tenant's process and cannot reach another tenant's, and that unknown, outside, system and admin accounts (`sudo`, `adm`, `wheel`, root group) are refused. It changes the machine, so run it only on a throwaway one, such as a container.

### S3 for the storage tests

`tests/storage.rs` and `tests/backup.rs` run against a fake S3 (`tests/common/s3.rs`): an HTTP server inside the test process, on a loopback port, that keeps objects in memory. It answers the requests Seiji makes the way S3 does: create a bucket, put an object, get one (also its last bytes with `Range: bytes=-N`), delete one, `404` for a missing bucket or object, and `400` for a key longer than 1024 bytes. It checks no signature and no credential: the tests check Seiji's behavior, not S3. Each test starts its own fake and makes its own bucket. The real `seiji` CLI of `tests/backup.rs` reaches it over loopback with fixed test keys in `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`.

### The image and the control node

`.github/workflows/image.yml` builds the image for linux/amd64 (layers cached in GitHub Actions) on every push to `main`, and on a pull request that changes the packaging (`Dockerfile`, `.dockerignore`, `Cargo.*`, `build.rs`, `compose.yaml`, `deploy/`, the scripts) or `src/host.rs` and `src/container.rs`. It then runs three jobs, the last two on the image the first one saved:

| Job | Script | What it checks |
|---|---|---|
| `image` | `.github/image-smoke.sh <image> <commit>` | `seiji --version` names the commit; `rqlited -version`; three `rqlited` containers form a cluster and the image's `seiji serve` keeps its state there (a user it adds is on the third node); `seiji cluster run-control` on an empty volume with the CA files of a secret (no root key) answers `/healthz`, refuses the node API without a certificate and answers `/node/v1/ping` with one of the enrollment CA, logs no admin token, and `seiji user rotate-token admin` in the container gives one the admin API takes; after `docker stop` (the daemon stops first) and a new container on the volume, the same node and token |
| `control-host` | `.github/control-smoke.sh host <image>` | the plain host: the image's `seiji` and `rqlited` installed on the runner, the daemon account, `sudo seiji cluster init --role control --network lan`; both systemd units active, `/healthz`, the printed admin token on the admin API, the root CA key root's (`600`); after `systemctl restart` of both, `seiji doctor --cluster` passes |
| `control-kind` | `.github/control-smoke.sh kind <image>` | Kubernetes: a kind cluster runs `deploy/k8s/base` through `.github/kind` (the image, and the docker range in the NetworkPolicy); the runner reaches the pod through the ClusterIP of `seiji-node` (a route through the kind node). After `kubectl delete pod`, the new pod has the same rqlite node id and Raft address (`/status`, with a store certificate the script signs), the same PersistentVolumeClaim and the user made before. Then the runner joins it from outside with a join token as a second voter (`sudo seiji node join`, systemd): `seiji cluster nodes` shows it `active`, rqlite lists it as a voter, `seiji doctor --cluster` passes. The pod is deleted once more: with two voters it is ready again only if the runner's vote reaches it through `seiji-node` before it is ready |

The scripts need docker, curl, jq and openssl; `control-smoke.sh` also sudo and systemd, and kind and kubectl for `kind`. It changes the host (an account, units, `/usr/local`, `/etc/hosts`, a route): run it on a CI runner or a throwaway Linux VM, never on a host you keep. On a Mac with colima, run it inside the VM (`colima ssh`, with `TMPDIR=/tmp`) and undo its changes after.

## Test layout

| Path | Covers |
|---|---|
| `tests/common/mod.rs` | The harness: `FakeDevices`, the stub `maestro`, `setup`, `setup_with`, `setup_on`, `start_nodes` and the client helpers. It has no tests |
| `tests/common/db.rs` | The store a test runs on (`TestDb`: the SQLite file or a throwaway `rqlited`), `SEIJI_TEST_STORE`, and `Rqlited`, which starts one node, a joining node, a node with mutual TLS or one without foreign keys. `Rqlited::front` puts a fake follower in front of a node: it passes requests on, and answers the ones a `Fault` names with rqlite's forwarding error (`200` with a top-level `error`), after or instead of passing them on |
| `tests/common/s3.rs` | The fake S3 of the storage tests (`S3::start`), a bucket per test (`bucket`, or `section` and later `create` for one that does not exist yet), `silent` for a server that never answers, and `has` and `client` for what a test checks or does behind the nodes' backs. A node of the harness with a `storage` section uses the fixed test keys (`s3::storage`) instead of the AWS chain |
| `tests/e2e.rs` | Leases, budgets, uploads, the reaper and `run_flow`. Real HTTP server, real MCP client, real store (SQLite, or rqlite in the rqlite pass) and real `Pool` |
| `tests/admin.rs` | Admin authorization (401/403), admin listing, admin PUT limits, `/v1/me` `is_admin`, unlimited budget admission and metering, zero-vs-unlimited, concurrency/capacity/time enforcement with unlimited budgets, CLI partial update preservation, and the schema migration |
| `tests/admin_api.rs` | The admin API of the CLI (users, usage, nodes, models, join tokens): each route for an admin, `403` for a non-admin, the token shown once, and the real `seiji … --remote` against the in-process server |
| `tests/runs.rs` | Recorded runs (`run_actions`, `run_xctest`), evidence files and hashes, the HTTP downloads, the evidence quota and retention, and the native device tools |
| `tests/store.rs` | The store's single-request writes, straight against `Store` with no `Pool` lock, on SQLite and on rqlite: admission races and refusals, the port guard, `end_lease`, `remove_user` and the schema migrations. The `store` config section. On rqlite only: a three-node cluster that loses voters, mutual TLS, and `seiji cluster import` |
| `tests/cluster.rs` | Nodes, the heartbeat, the model catalog and drain, placement (labels, free slots, the next node), routing of lease tools, viewer links, screenshots and the forward redirect to the home node, the owner check across nodes, a release during a remote boot: several nodes in one process on one store, the `seiji cluster` CLI, and the `cluster` config checks |
| `tests/node_api.rs` | The node API: mutual TLS with a cluster CA made in the test, the deny list and the version header, on a node of `start_nodes` |
| `tests/join.rs` | Joining: a control node (`control_node`) with its enrollment endpoint, `join::enroll` with the right and a wrong pin, renewal, approval and removal, and `seiji cluster token`, `approve` and `remove`; the root commands `seiji cluster init`, `node join`, `node leave` and `doctor --cluster` with a fake host (`FakeOps`) |
| `tests/storage.rs` | Builds and run files in S3: the `storage` config checks, a build uploaded on one node installed on another, a run's files read through a node that did not run it, retention on any node (a missing object included), and builds and runs that wait on their node while the bucket is not there |
| `tests/backup.rs` | Backups of the store and restores: the `backup` config checks, the claim of each backup, restores of a backup file into a new SQLite file (a single host's) and an empty rqlite (a cluster's) and their refusals, the admin routes, the `202` of a backup on request and a backup cut short against a bucket that hangs; with a bucket, the hourly backup, one upload per hour, pruning, two backups on request at once, and `seiji cluster backup` local and `--remote` |
| `tests/viewer.rs` | The viewer: viewer links (the owner's, an admin's, `share_screen`) and tickets, the session cookie, the page's CSP, the shared stream, input |
| `tests/forward.rs` | `seiji forward`: the tunnel end to end over a real WebSocket, its refusals, and the real CLI pointing the app at the tunnel |
| `tests/release.rs` | `seiji release verify` and `seiji::release::verify` against a manifest signed with the `minisign` CLI, and `seiji release schema` |
| `tests/updater.rs` | The root updater, `seiji::updater::run`, against a release server in the test: manifests and tarballs signed with keys the test makes, a daemon's question socket, a fake service manager; the config checks and the CLI's root check |
| `tests/rollout.rs` | The rollout of a release over three nodes with fake updaters: one node at a time, one rollout at a time, canaries first, drain without ending a lease, health and soak, the window, the pauses (a failing canary, a node that dies on its turn or never takes it), and `seiji cluster update` |
| `tests/tern.rs` | The Tern plugin in a headless Tern (`tern serve`), with the real `seiji` CLI. Skips when `tern` is not on `PATH` |
| `src/actions.rs` | Unit tests of selectors, `render_tree` and action validation |
| `src/ios.rs` | Unit tests of the AXe command builders, the AXe error parser and the log predicate |
| `src/evidence.rs` | Unit tests of path cleaning and the `xcresulttool` parser |

## The tests

### `tests/e2e.rs`

Each test starts its own server on `127.0.0.1` and a free port, with a temporary data directory (see [The harness](#the-harness)).

| Test | What it checks |
|---|---|
| `rejects_missing_and_wrong_tokens` | A raw `tools/list` POST to `/mcp` with no token gets `401`. The token `sj_nope` gets `401` |
| `full_session_acquire_upload_install_flow_release` | `acquire_device` returns `status: "ready"`. `POST /v1/apps` with `X-Filename: My App.zip` stores the build as `My_App.zip`, and `install_app` with only `app_id` (no `lease_id`) installs it. `run_flow` with `env` returns a run with `status: "passed"`. Its `maestro/output.txt` (read with `get_run_artifact`) shows that Maestro got `--device FAKE-<lease id>`, `--driver-host-port` and `-e USER_NAME=bob`. The manifest's `input.env_keys` is `["USER_NAME"]`, and the value `bob` is not in the manifest. A failing flow returns `isError: true`, `status: "failed"`, a verdict with `exit 1`, and an image block. `inspect_screen` returns the rendered tree with `Button label="Sign In" id="signin"`. `release_device` destroys exactly that device. `take_screenshot` after the release fails with a text that contains `no device` |
| `enforces_concurrency_capacity_and_ownership` | A second `acquire_device` by the same user fails with `your limit is 1`. A third user gets `host is full: 2/2`. `acquire_device` for `android` fails with `not available on this host`. Bob cannot release Alice's lease (`no active lease`) or take its screenshot, and no device is destroyed. A fourth `add_user` fails with `all 3 seats are taken` |
| `monthly_budget_blocks_new_devices_and_reaper_reclaims` | With an ended lease of 50 minutes in the ledger, `budget_status` returns `used_minutes: 50.0`, `remaining_minutes: 10.0` and `estimated_cost_usd: 1.25`. A new lease moved 11 minutes into the past crosses the budget. One reaper pass ends it as `budget_exhausted` and destroys the device. The next `acquire_device` fails with `monthly budget exhausted` |
| `idle_leases_are_released_and_failed_boots_are_free` | A failed boot returns an error that contains `not billed`, and the device is destroyed. A lease that started 15 minutes ago with its last call 11 minutes ago is ended as `idle` by one reaper pass. The ledger bills only the 15 minutes of that lease, and nothing for the failed boot |
| `a_burst_of_operations_writes_the_activity_once` | A trigger counts the writes of `last_activity_at`. 20 `take_screenshot` calls within a second write it once, the reaper leaves the lease alone, and `release_device` adds at most one more write |
| `the_idle_check_counts_activity_the_store_has_not_got_yet` | After a `take_screenshot`, a lease whose stored `last_activity_at` is 11 minutes old (limit 10) is not released by the reaper: the home node's activity in memory counts |
| `a_restart_bills_up_to_the_last_activity_written` | A lease 200 s old whose written activity is 100 s old, with a call since then that only the node's memory has, ends `server_restart` at the written activity through `Pool::recover`, and the ledger bills 100 s |
| `a_restart_during_a_long_operation_bills_the_operation_so_far` | A lease whose written activity is 100 s old runs a 3 s `run_actions`; a trigger makes the write at the run's start fail. A reaper pass during the run, then `Pool::recover`: the lease ends `server_restart` no more than 30 s before now. Before the fix it ended 100 s before |
| `a_booting_lease_that_no_boot_runs_for_ends_unbilled` | A `booting` lease without a runtime, older than the boot timeout (180 s) plus 5 minutes, ends `boot_failed` with `billable = 0` in one reaper pass; one a minute younger stays `booting` |
| `expired_builds_are_deleted` | A build with `created_at` older than `appRetentionHours` is deleted from disk by one reaper pass. `install_app` with its `app_id` then fails with `no uploaded app` |
| `uploads_respect_size_and_count_limits` | A 17-byte upload gets `413` and leaves nothing in the user's build directory. An empty upload gets `400`. Two small uploads get `200`. The third gets `429`, and the body contains `the limit is 2` |
| `deleting_a_build_frees_its_place` | With two builds kept, a third upload gets `429`. Bob's `DELETE /v1/apps/{app_id}` on Alice's build gets `404` with `no uploaded app "<app id>"` and leaves its directory. Alice's delete gets `204`, removes the row and the directory, and the third upload then gets `200`. A second delete gets `404` again, and an invalid token gets `401` |
| `a_user_build_limit_overrides_the_default` | With `maxBuildsPerUser: 10`, a user with `maxBuilds: 3` gets `429` on the fourth upload (`the limit is 3`) while a user without one keeps ten. `GET /v1/me` reports `quota.maxBuilds` 3 and 10 and `app_retention_hours` 72. `set_quota` to 5 lets two more uploads in at once, `/v1/me` and `budget_status` then report 5 |
| `reaper_ends_leases_of_disabled_users_and_overlong_leases` | Alice is disabled while she holds a lease. Bob's lease is 31 minutes old (limit 30) and was used a minute ago. One reaper pass ends Alice's lease as `user_disabled` and Bob's as `max_lease_duration`. `release_device` on Bob's ended lease then fails with `no active lease` |
| `releasing_during_boot_is_billed_and_destroys_the_device` | With `hang_boot` set, `Pool::acquire` blocks in the boot. `Pool::release` with `released` returns `true`. `acquire` then fails with `released while the device booted`. The lease ends as `released`, is billable (`billable = 1`), and its device is destroyed exactly once |
| `sse_streams_headers_and_keepalive_before_tool_completes` | With `hang_boot` set, a raw `POST /mcp` with `MCP-Protocol-Version: 2025-11-25` for `acquire_device` returns HTTP `200` with `Content-Type: text/event-stream`, `Cache-Control: no-cache` and `X-Accel-Buffering: no` at once. `boot_entered` confirms the boot is active. At least one SSE keepalive comment (`:`) arrives before the tool completes. After `Pool::release` unblocks the boot, the `data:` event carries a JSON-RPC result with `isError` and `released while the device booted`. The matching lease is destroyed and ended as `released`. All phases have bounded timeouts |
| `a_release_during_admission_never_orphans_a_device` | 100 rounds of `Pool::acquire` against a loop of `release_for` with no lease id for the same user. An acquire that succeeds returns a `ready` lease, never an `ended` one; after each round no lease is active and no fake device is `live`. Before the op lock was taken ahead of `admit`, the first round failed with `acquire returned a lease that is ended` |
| `an_admission_whose_answer_is_lost_ends_unbilled` | rqlite only, behind a fake follower. The admission's insert applies but its answer is the forwarding error, and so is the next `end_lease`, which does not apply. `Pool::acquire` fails with `not billed`; the ledger has one lease, ended as `boot_failed` with `billable = 0`; no fake device is `live`; the next acquire (with `maxConcurrent` 1) gets a `ready` lease. Before the fix the lease stayed `booting` |
| `a_release_whose_answer_is_lost_deletes_the_device` | rqlite only, behind a fake follower. A release's `end_lease` applies but its answer is the forwarding error: `release_for` succeeds, the fake device is gone and the lease ended as `released`. Before the fix the release failed and the device stayed |

### `tests/admin.rs`

Each test starts its own server on `127.0.0.1` and a free port. Tests that need an admin use `setup_with` with `adminUsers`.

| Test | What it checks |
|---|---|
| `me_reflects_admin_status` | `GET /v1/me` returns `is_admin: true` for a user in `adminUsers` and `is_admin: false` for others. The quota includes `monthlyUnlimited` and the effective `maxBuilds`; `app_retention_hours` is present |
| `admin_endpoints_deny_unauthenticated_and_non_admin` | No token gets `401` on every admin endpoint (`users`, `limits`, `leases`, the admin viewer link). A non-admin user gets `403`. An admin user gets `200` on the listing |
| `admin_lists_users_with_capacity_and_usage` | The response contains all users with correct `monthly_minutes`, `monthly_unlimited`, `max_concurrent`, `max_lease_minutes`, `idle_minutes`, `max_builds` (`null`), `used_minutes`, `active_devices`, `disabled` and `is_admin`. `capacity`, `in_use` and `max_builds_per_user` match the server config |
| `admin_updates_limits_and_persists` | A PUT changes `monthly_minutes`, `monthly_unlimited`, `max_concurrent` and `max_builds`. The response carries the new values and preserves `max_lease_minutes` and `idle_minutes`. The database reflects the change. A PUT without `max_builds` sets it back to `null` |
| `admin_update_rejects_bad_input_and_unknown_user` | Missing fields, negative `monthly_minutes`, zero `max_concurrent`, zero `max_builds`, unknown fields and a nonexistent user id all return the correct 4xx status |
| `unlimited_budget_admits_and_meters_usage` | A user with `monthly_minutes: 0, monthly_unlimited: true` acquires a device. The ledger bills 120 simulated seconds; `budget_status` retains the numeric budget and returns `monthly_unlimited: true` with `remaining_minutes: null` |
| `zero_budget_without_unlimited_blocks_admission` | A user with `monthly_minutes: 0, monthly_unlimited: false` gets `monthly budget exhausted` |
| `unlimited_preserves_concurrency_and_capacity` | An unlimited user still hits `your limit is 1` (concurrency) and `host is full` (capacity) |
| `reaper_skips_budget_for_unlimited_but_enforces_lease_duration` | An unlimited lease older than `max_lease_minutes` is ended as `max_lease_duration`, not `budget_exhausted` |
| `reaper_releases_idle_unlimited_leases` | An idle unlimited lease is ended as `idle` |
| `cli_partial_set_preserves_budget_and_unlimited` | Writes a config file and uses the real `seiji user add`, `seiji user set` and `seiji user list` binaries. After an admin sets `monthly_minutes`, `monthly_unlimited`, `max_concurrent` and `max_builds` through the store, `seiji user set alice --max-lease-minutes 60 --idle-minutes 15` preserves the other four values in the database. `--max-builds 4` sets the build limit and `user list` shows it, `--max-builds 0` fails, `--max-builds default` clears it |
| `migration_preserves_tokens_history_and_survives_reopen` | A database created with the old schema (no `monthly_unlimited` or `max_builds` column), a real token hash and a billed lease gains both columns through `Store::open`, with `max_builds` NULL. Token authentication finds the user, the lease and its usage survive, setting unlimited and a build limit persists, and a second `Store::open` retains the updated state. New users can set `monthly_unlimited: true` |
| `large_finite_budget_admits_without_overflow` | A user with `monthly_minutes: i64::MAX` acquires a device without i64 overflow in the budget comparison |
| `config_refuses_a_zero_build_limit` | `Config::parse` accepts `defaultQuota.maxBuilds: 3` and refuses `0` with `defaultQuota: monthlyMinutes must be >= 0 and the other limits >= 1` |
| `config_accepts_os_user_isolation_on_every_platform` | `Config::parse` accepts `isolation.mode: "os_user"` on macOS and Linux |

### `tests/admin_api.rs`

Each test starts its own server with `adminUsers: ["alice"]` and the users `alice` and `bob`.

| Test | What it checks |
|---|---|
| `a_non_admin_gets_403_from_every_admin_route_and_changes_nothing` | Bob gets `403` `admin access required` from every new admin route, and a wrong token `401`. No user is added, no quota or model changes, and Bob's token still works |
| `an_admin_adds_a_user_whose_token_is_shown_once` | `POST /v1/admin/users` answers the new token, which then works on `/v1/me`. The list carries the quota given and the defaults, `seats`, and never the token. A full house gets `409`; a bad name, a bad quota and an unknown field `400` |
| `an_admin_removes_a_user_that_holds_no_device` | `DELETE` refuses with `409` while the user holds a lease, removes the user after the release (the token then gets `401`), and answers `404` for a removed user |
| `an_admin_disables_enables_rotates_and_sets_a_quota` | Disable makes the token `401`, enable undoes it. A rotated token works and the old one does not. `PUT …/quota` changes only the fields given, `max_builds: null` follows the default, an invalid quota and an unknown field get `400`, and an unknown user `404` on every user route |
| `an_admin_reads_usage_and_manages_nodes_and_models` | Usage for the current month and `?month=2026-01`, `400` for a bad month. The node `local` with its capacity and models; drain and undrain with the CLI's messages, `404` for an unknown node. The catalog list, set (an Android model), `400` for a wrong spec, remove, and `404` for a removed model |
| `the_remote_cli_manages_users_nodes_and_models` | The real `seiji … --remote` with `SEIJI_URL` and `SEIJI_TOKEN`: `user add` prints the token once and it works; `user list` shows the user and not its token; `user set`, `usage --month`, `user remove`; `cluster drain`, `nodes`, `undrain`; `cluster models set`, list and `remove`. `cluster status --remote` is refused, a non-admin gets `admin access required` and a wrong token `the server refused the token` |
| `the_remote_cli_makes_join_tokens_and_approves_and_removes_nodes` | On a control node with `cluster.enrollment`: `POST /v1/admin/join-tokens` answers the token and the join command with `Cache-Control: no-store`, `created_by` the admin; the list has no secret; 1 to 100 uses (`400` for 0). `cluster token create --approve --remote` prints the join command; `token list` and `token revoke` by the whole token. A node enrolled with the approval token is approved and then removed with `--remote` (its one serial revoked); approving it again fails with `is removed, not pending` |
| `the_remote_cli_approves_pauses_resumes_and_aborts_a_rollout` | `cluster update status --remote` without a rollout; with one inserted through `Store::insert_rollout`, `GET /v1/admin/rollouts` lists its order and the CLI its state and turn. `approve`, `pause`, `resume` and `abort --remote` move it through `running`, `paused`, `running`, `aborted` (`aborted by alice`); resuming an aborted rollout fails with `409`, an unknown version and an unknown change with `404`, and a non-admin gets `403` |

### `tests/store.rs`

Each test opens a `Store` with no server and no `Pool` lock. The tests of `on_both_backends!` run twice: `<name>::sqlite` on a temporary file, and `<name>::rqlite` on a new `rqlited`, which is skipped without `rqlited` on `PATH`.

| Test | What it checks |
|---|---|
| `two_admissions_for_the_last_slot_give_one_lease` | Two stores on one database (two connections) admit two users' leases for one iOS slot at the same time, 20 times. Each time exactly one lease exists and the other call fails with `host is full: 1/1 ios devices in use; try again later` |
| `admission_refusals_say_why` | `Store::admit` refuses with today's messages: the budget (`monthly budget exhausted: 2.0 of 1 device-minutes used in 2026-11`, and a zero budget), concurrency across platforms, a disabled user, a user that no longer exists, capacity per platform, and an Android lease without a console port. An unlimited budget admits. A second active lease on a used driver port fails on the unique index. No refused lease is in the ledger |
| `a_lease_ends_once` | Two concurrent `end_lease` calls on one lease: exactly one returns `true`. Later calls, and calls for an unknown lease, return `false` |
| `an_unanswered_boot_ends_its_lease_even_before_the_admission` | `Store::end_unanswered_boot` before the admission writes an ended row, and the admission of that id then fails; after the admission it ends the lease once (a second call and a later `end_lease` change nothing). Both are `boot_failed`, the first end time stands, and nothing is billed |
| `a_user_with_an_active_lease_is_not_removed` | `remove_user` refuses with `"alice" holds 1 device(s); ...` and keeps the user. After the lease ends it removes the user and the user's leases and returns the id; a second call fails with `no user "alice"` |
| `databases_from_before_schema_versions_open_and_migrate_once` | A database with the first release's `users` table and one with the last columns, both without `meta`, open three times each. The user survives and `schema_version` is 5. Two stores that create one database at the same time both open it |
| `config_checks_the_store_section` | Without `store` the store is `<dataDir>/seiji.db`. Relative TLS paths resolve against the config's directory. Each `store` validation error of [configuration.md](configuration.md#validation), and an unknown key |
| `rqlite_keeps_writing_with_one_voter_down_and_stops_with_two` | Three `rqlited` on one machine; the store talks to the second. After the leader is killed, a write goes through within 30 s and five more go through in a row. After a second node is killed, a write fails |
| `rqlite_over_mutual_tls_needs_the_client_certificate` | An `rqlited` with HTTPS and `-http-verify-client`, and certificates from `openssl`: the store with `caFile`, `certFile` and `keyFile` adds a user. Without the client certificate, `Store::open_rqlite` fails |
| `a_sqlite_database_imports_into_an_empty_rqlite_once` | A SQLite store, still open, with a user, an ended and an active lease and a finished run. The real `seiji cluster import` loads it into rqlite: the token finds the user, the usage is 220 s, the active lease and the run read back. A second import fails with `is not empty` and changes nothing |
| `an_imported_single_host_becomes_the_cluster_node_it_runs_as` | `seiji cluster import` with `cluster.nodeId` `mac-a` gives the single host's active lease to `mac-a` (none stays `local`), and `mac-a`'s retention claim finds the imported build |
| `an_import_gives_the_single_hosts_rows_to_the_node_it_names` | `seiji cluster import --node mac-1` on a control node's config (`cluster.nodeId` `control-1`) refuses an id that is not a node id, then gives the single host's active lease to `mac-1` (none is `control-1`'s or `local`'s), keeps the user's token, leaves no copy in `<dataDir>/run`, and `mac-1`'s retention claim finds the imported build. A second import is refused (`is not empty`) |
| `rqlite_reads_wait_out_a_follower_that_cannot_reach_its_leader` | Behind a fake follower that answers three reads with the forwarding error, `user_by_name` still finds the user |
| `rqlite_writes_whose_answer_is_lost_settle` | Behind a fake follower that applies the write and answers with the forwarding error: `add_user` and `rotate_token` return a token that finds the user, `insert_run` and `finish_run` succeed and the run is `passed`. A user insert that never reaches `rqlited` fails with the forwarding error, and no user exists |
| `rqlite_without_foreign_keys_on_the_local_node_is_refused` | Two `rqlited`: the leader with `-fk`, a follower without. `Store::open_rqlite` opens the leader and refuses the follower with `runs without foreign keys` |
| `a_database_from_before_nodes_gets_nodes_models_and_lease_homes` | A version-3 database (ports unique across all active leases) with an active lease migrates to the current version: the lease's `node_id` is `local`, `nodes` and `models` exist and are empty. Another node may then admit a lease on the same driver port; the same node may not (unique index) |
| `two_nodes_that_start_with_a_newer_schema_migrate_once` | A database without the newest migration (the `backups` table dropped, the version one lower) that two stores open at once: both open, the version is current and the table exists once |
| `a_join_token_is_taken_once_and_only_when_valid` | The store keeps the SHA-256 of a join token's secret, not the secret. A wrong secret, a used-up, an expired and a revoked token are refused with `join_token_valid` (a second revoke returns false); a node id in use with `node_id_free`, and that token keeps its uses. An enrolled node is `active` with the token's labels. Two stores enroll two hosts with one use at the same time, 10 times: one joins each time |
| `a_pending_node_takes_no_lease_and_a_removed_node_loses_its_certificates` | A node enrolled with an approval token is `pending`: admission refuses with `this host (node "n-p") is pending ...`, undrain does not change it, `approve_node` does once. A renewal for its own host passes; one for another node's host (any case) is refused with `hosts_free`. `remove_node` refuses with `node_idle` while the node holds a lease, then revokes both its serials (enrollment and renewal) and sets `removed`; an unknown node is `node_found`. A removed node renews nothing (`node_enrolled`) and admits nothing, and its id can enroll again |
| `removing_a_node_takes_it_out_of_raft_but_never_the_last_voter` | rqlite only. Two `rqlited` voters `n1` and `n2` with node rows of the same ids: `admin::remove_node("n2")` leaves `n1` the only voter; removing `n1` is refused as the last Raft voter, and `n1` stays `active` |

### `tests/cluster.rs`

The tests start nodes with [`start_nodes`](#start_nodes) or `setup`, on SQLite or, with `SEIJI_TEST_STORE=rqlite`, on rqlite. Every cluster node of `start_nodes` has a node API with a certificate of one test CA, its node API address as `advertise` and its HTTP URL as `publicUrl`, so leases go between nodes as in a real cluster.

| Test | What it checks |
|---|---|
| `two_nodes_list_each_other_with_models_and_capacity` | Nodes `mac-a` (2 iOS slots) and `mac-b` (1, label `site=lab`) each read both rows: capacity, offered models, labels, `advertise` (the node API's address), `publicUrl`, state `active`, a fresh heartbeat. `labels: {site: lab}` places a lease on `mac-b`: `node_id` `mac-b`, `1/1` in `seiji cluster nodes`; the same labels again get `host is full: 1/1 ...`, and `site=mars` gets `no node can run ios model "iphone-16" with labels site=mars now ...`. Without labels the full `mac-b` places the lease it receives on `mac-a`, which boots it. `seiji cluster status` shows schema version 6, two active nodes and the catalog; on SQLite the `sqlite` store and no Raft lines, on rqlite the `rqlite` store, the leader `n1`, the voter `n1` with its address and no replicas |
| `a_single_hosts_config_models_win_at_every_start_and_a_clusters_only_fill_it` | `cluster::fill_catalog` without a `cluster` section writes the config's model; after a model is added to the catalog and the config changes one model and adds another, the next fill gives the added model unchanged and the config's two models as the config says. With a `cluster` section the same fill leaves a full catalog alone and fills an empty one |
| `a_node_without_a_models_runtime_does_not_offer_it` | With two catalog models and `mac-b`'s host lacking runtime `iOS-17`, `mac-b` publishes only `iphone-16`. `list_device_models` on `mac-b` reads the cluster: both models, capacity 4, free slots `iphone-15` 2 and `iphone-16` 4. `iphone-15` acquired on `mac-b` lands on `mac-a` (no device on `mac-b`); an unknown name gets `unknown ios model "pixel"; available: [both]`; the free slots drop; with `mac-a` full, `iphone-15` gets `host is full: 2/2 ...`. After `seiji cluster models set` and `remove`, each node's next catalog read offers the new catalog ∩ its host |
| `drain_shows_in_nodes_and_refuses_new_leases_on_that_node` | `seiji cluster drain mac-b` shows `draining` in `seiji cluster nodes`; leases that `mac-b` and `mac-a` receive both land on `mac-a`, and with `mac-a` full the next gets `host is full: 2/2 ...`. Two heartbeats later `mac-b` is still draining and its heartbeat is fresh. `undrain` lets `mac-b` take a lease again; draining an unknown node fails with `no node "mac-z"` |
| `a_pending_node_gets_no_lease_until_approved` | With `mac-b` `pending` (as enrollment leaves it with an approval token), `seiji cluster nodes` shows `pending`; leases that `mac-a` receives stay on `mac-a` until it is full (`host is full: 2/2 ...`), and `mac-b` creates no device. A lease that `mac-b` receives fails: `mac-a` refuses its boot request (`node "mac-b" is pending ...`). After `seiji cluster approve mac-b` it takes a lease |
| `the_single_host_is_node_local` | `setup` (no `cluster` section) writes one row `local`: role `device`, `active`, iOS capacity 2 with `iphone-16`, the fake host facts, `shared` isolation, a commit. The catalog is the config's model; `labels` are refused (`this host carries no labels ...`), and a lease has `node` and `node_id` `local` |
| `a_control_node_runs_no_devices` | A node with `role: "control"` and no `ios` section shows as `control` with no platforms and no models |
| `an_agent_on_one_node_drives_a_device_that_only_another_node_runs` | `mac-a` lacks `iphone-15`'s runtime. `mac-b`'s row first lists an address its certificate does not name and a dead one, then its node API. An agent on `mac-a` acquires `iphone-15` with `labels: {site: lab}`: `node` `mac-b`, in `budget_status` too. `inspect_screen` and `run_actions` through `mac-a` act on `mac-b`'s fake. `share_screen` and `POST /v1/leases/{id}/viewer` on `mac-a` give links on `mac-b`'s URL, which open there (`303`); `screenshot.jpg` on `mac-a` is `mac-b`'s JPEG. The forward WebSocket on `mac-a` answers `307` to `mac-b`, and `seiji::forward::connect` follows it to `mac-b`'s hello. `release_device` on `mac-a` deletes the device on `mac-b`; the ledger has one lease, on `mac-b`, ended `released` |
| `a_non_owner_on_one_node_cannot_reach_a_lease_on_another` | Bob on `mac-a` gets `no active lease` from `take_screenshot`, `run_actions` and `release_device` on Alice's lease on `mac-b`, and `404` from `screenshot.jpg`, the viewer link and the forward route (no redirect). `mac-b`'s fake saw nothing and the lease stays `ready` |
| `a_release_from_another_node_during_the_boot_leaves_no_device_behind` | `mac-b`'s boot hangs; `release_device` on `mac-a` during it returns `released`, the acquire fails with `the lease was released while the device booted`, `mac-b` deleted the device it made and has none left, and the lease ended `released` on `mac-b` |
| `a_boot_that_fails_after_the_asking_node_ended_its_lease_deletes_the_device` | `mac-b`'s boot is held; the lease is ended as the asking node does after a lost answer; the boot then fails, and `mac-b` still deletes the device. Before the fix, its own `end_lease` returned `false` and the simulator stayed |
| `a_boot_whose_asking_node_left_ends_unbilled_and_deletes_the_device` | `mac-b`'s boot is held; the acquire on `mac-a` is aborted (as in a crash), which closes its request; once the boot finishes, `mac-b` ends the lease `boot_failed` with `billable` 0 and deletes the device. Before the fix the lease stayed `ready` and billed |
| `a_control_node_places_leases_on_the_device_nodes` | A control node (no `ios` section) lists `mac-b`'s models with `mac-b`'s default and capacity; `acquire_device` without `model` there boots `iphone-16` on `mac-b`; `android` gets `no node offers android now` |
| `a_lost_nodes_leases_end_once_and_it_deletes_their_devices_when_back` | Three nodes with one lease each. B's heartbeat is two minutes old and its heartbeats fail (a trigger): A and C run the lost-node job at once and end B's lease once, `worker_lost`, billed, at its written activity; again they end nothing; B is `lost`, placement on B fails, A's and C's leases and devices stay. Once B's heartbeats go through, B is `active`, its device is deleted once, its lease stays ended at the same time, and B takes a lease again |
| `a_node_that_cannot_write_stops_only_its_own_leases` | B (`heartbeatSeconds` 2, `workerLostSeconds` 4) whose heartbeats fail fences itself while its last heartbeat is younger than 4 s; its device is deleted, A's and C's stay, its lease row is still active, a reaper pass on B leaves its lease alone though it looks idle and too long, and a lease placed on B gets `this node cannot write to the store`. C's lost-node job then ends B's lease `worker_lost`. Once B's heartbeats go through, B is `active` and unfenced, its device was deleted once, and it takes a lease again |
| `a_device_of_a_lease_another_node_ended_is_deleted_by_its_home_node` | A ends a ready lease of B (`end_unanswered_boot`): A's sweep deletes nothing, B's deletes the device once |
| `two_nodes_running_retention_delete_each_item_once` | A build and a run due on A and on B, a fresh run and a run that A claimed 5 minutes ago: two passes on A and one on B at once delete each due item once, on its own node (2 and 2), files and rows; the fresh and the claimed run stay. With the claim 700 s old, A's next pass takes it over |
| `the_cluster_section_is_checked` | `Config::parse` refuses a section without `nodeId`, a bad `nodeId`, an `advertise` entry without a port, `workerLostSeconds` below twice `heartbeatSeconds`, a control node with `ios`, and an unknown key. A `nodeApi` with its three files passes; one with a `listen` that is not `host:port`, one without `caFile`, and one with an unknown key fail. `updates` with `auto`, a canary and no soak passes; an unknown mode, a bad canary id, `healthSeconds` 0 and an unknown key fail |
| `the_enrollment_section_is_checked` | `cluster.enrollment` on a control node passes, resolves its files against the config's directory and makes the URL `https://[fd7a::1]:4782` from the first advertise host; a `url` with a host of `advertise` passes and loses its trailing `/`. A device node, a `url` with another host or `http://`, and a `listen` without a host fail |

### `tests/node_api.rs`

The test makes a cluster CA and a second, unrelated one with `ca::init` in a temp dir, signs node certificates with the harness's `node_cert` (`ca::node_request` and `ca::sign_node`), and starts two nodes with [`start_nodes`](#start_nodes): `mac-a` with `cluster.nodeApi` on `127.0.0.1:0` and `mac-b` with `"nodeApi": null`. Each test node reads the deny list every 200 ms (`DENY_LIST_REFRESH` of the harness).

| Test | What it checks |
|---|---|
| `only_nodes_of_the_cluster_ca_that_are_not_revoked_get_through` | `mac-b` has no node API. `node_api::Client` with `linux-a`'s certificate pings `mac-a`: `{node: "mac-a", version, peer: "linux-a"}`. A client without a certificate is refused, and so is one with a certificate from the other CA for the same node id. A certificate that got through is refused within 4 s of `Store::revoke_cert` (a second revoke returns false) and stays refused, while `linux-a` still gets through. A request without `Seiji-Node-Api` or with `2` gets `400` with the reason, and the response carries `Seiji-Node-Api: 1`; with `1` it gets `200` |
| `only_active_or_draining_nodes_act_on_leases` | Nodes with rows `mac-b` (`active`), `mac-p` (`pending`) and `mac-r` (`removed`), and `mac-z` without a row, all with certificates of the cluster CA. `mac-p`, `mac-r` and `mac-z` get `403` `node "<id>" is <state>` from `POST /node/v1/leases/{id}/boot` and `…/call`, and `mac-a` creates no device; `mac-p` still pings. `mac-b` boots a lease on `mac-a` and calls it; after `seiji cluster approve mac-p`, `mac-p` calls it too. A `mac-b` connection that stays open while its certificate is revoked gets `403 ... is revoked` on its next call. `node_api::Client` refuses a server whose certificate names another node than the one it calls |
| `a_node_never_calls_a_peer_whose_certificate_is_revoked` | Two nodes; `mac-a` places a lease on `mac-b` (label `site=lab`). After `mac-b`'s certificate goes on the deny list, `mac-a` refuses to talk to it, even on the connection it had open, and `mac-b` boots nothing more |

### `tests/join.rs`

The first three tests start a control node `control-a` with [`start_nodes`](#start_nodes) and `control_node(dir)`: a cluster CA made in the test, a certificate for `127.0.0.1`, the node API and the enrollment endpoint on free ports. Joining nodes take addresses of their own (`10.9.0.<n>:4781`), since no two nodes may claim one host.

| Test | What it checks |
|---|---|
| `a_host_joins_with_a_token_and_the_pinned_root_and_is_removed` | The join command names the default URL, the control node, the root's pin and `--token -`, not the token. `join::enroll` with another CA's pin, or with another control node id, fails and the token keeps its use; with the right ones it returns the node id, role, labels, `active`, the root, a key, the control node as a peer, the catalog, and the admission (voter, the Raft join list, empty on SQLite, and the users); the node's row has its addresses and host facts. The same token again, and a made-up one, get `403 ... the join token is not valid`. The node API accepts the new certificate. Without a certificate the enrollment endpoint answers (`400` for an empty body) and serves nothing else (`404`), and the node API refuses the handshake for every route. Renewal over the node API gives a later expiry for the same node. The control node renews its own certificate (key mode `600`, no `.next` left) and its node API serves the new one without a restart. `seiji cluster remove` revokes both serials of the node, whose next handshakes fail, and sets it `removed` |
| `a_node_that_needs_approval_waits_as_pending_without_store_access` | `seiji cluster token create --approve --replica --labels site=lab,gpu=no` prints the summary, the join command with `--token -` and the token on a line of its own; `token list` shows the id and no secret. The node joins `pending` with no admission, and `POST /node/v1/admission` answers `409 ... is pending`; it shows `pending` in `seiji cluster nodes` and refuses `undrain`. After `seiji cluster approve`, the admission says replica, lists the users and carries a store certificate for the node and the store CA; a second approval is refused. A revoked token lets no host join |
| `the_enrollment_endpoint_checks_the_token_first_and_names_only_free_hosts` | A made-up token with a body that is not valid gets `403`, not `400`: the token comes first. A wildcard host gets `400`; the enrollment endpoint's host, another node's host, another node's id (in another case), a host named like the new node by another node, all get `409`, and none takes a use. With the enrollment CA's key gone the answer is `500 ... the node failed; its log says why`, without the file's name |
| `a_renewal_that_stopped_between_its_files_is_finished_at_the_next_start` | `join::finish_key_swap` drops a `<keyFile>.next` that does not match the certificate and keeps the old pair; with the new certificate in place and its key in `.next` (the old key still in `keyFile`, a pair `node_api::Client` refuses), it moves the key in place |

The next six tests run the root commands of `src/host.rs` against `FakeOps`, a `HostOps` of the test: a node's daemon is a node of the harness in this process (`start_node`), `rqlited` runs only with `SEIJI_TEST_STORE=rqlite` (with the arguments of `RqlitePlan`, so its TLS, `-join` and node id are the real ones; else the nodes share the SQLite file of one data directory), tenant accounts are only recorded, and the `seiji` children run as the test's account. Each node has its own directory and free loopback ports (`layout`); the control node `control-a` advertises `127.0.0.1`, a joining node `localhost`, so no two nodes claim one host.

| Test | What it checks |
|---|---|
| `a_cluster_starts_with_init_and_a_host_joins_it_after_approval` | `cluster init --role control` prints the admin's token once and passing checks; the config has `enrollment`, `adminUsers: ["admin"]` and, on rqlite, the `store`; the root key stays in `ca/`, the enrollment key is only in `cluster/` (`700`, keys `600`); `node_certs` has the control node's certificate. A join with an `--approve` token waits as `pending` and starts nothing (no `rqlited`, no daemon, no `cluster` section); its store-certificate request gets `409 ... is pending`, and on rqlite the control node's `rqlited` refuses its node certificate on `/db/execute`. After `seiji cluster approve` it goes on: `mac-b` is `active` with the token's label, has beaten, offers its model, has the addresses it was given and no enrollment, renews its store certificate (7 days) over the node API, is a Raft voter with its node id (rqlite), and takes a lease placed through the control node |
| `a_join_token_on_the_command_line_is_refused` | The real `seiji node join --token sjn_…` fails with `never put a join token on the command line`, before any root check |
| `a_host_that_leaves_is_removed_and_its_certificate_stops_working` | A joined node pings its peers. With a lease, `node leave` without `--force` stops after the timeout, the node `draining` and the lease running; with `--force` the lease ends `server_shutdown`, the node is `removed` and out of Raft, its services stopped, `cluster/` deleted, `cluster` and `store` out of its config, its old certificate refused by the control node within the deny list's refresh, and it gets no store certificate any more |
| `doctor_cluster_reports_a_missing_peer_and_an_expiring_certificate` | On a fresh cluster every check is `ok`. With a node `ghost` that answers nowhere and whose newest certificate expires in 2 h, `doctor_cluster` fails `peer ghost (active) answers on none of its addresses`, warns that its certificate expires in 2h and of the version skew; `seiji doctor --cluster` exits 1 |
| `init_on_a_single_host_imports_its_database_under_the_new_node_id` | On rqlite only (skipped otherwise). `cluster init --role device` on a host with a `seiji.db` stops the daemon, starts `rqlited`, imports the file and makes no new admin: the user keeps its token, the host's build belongs to the new node id, and the device node holds `cluster.enrollment` |
| `a_signer_issues_store_certificates_without_the_store` | A store-certificate request while the store answers leaves `admitted.json` on the signer. `seiji cluster store-cert mac-b --csr …` prints a certificate that chains to the store CA, is for mac-b's store key and names it; `--days 2` lasts at most 2 days; an unknown node needs `--advertise`. On rqlite, with the control node's `rqlited` stopped (no quorum), the signer still issues mac-b's store certificate from `admitted.json` |

The last two tests run `seiji cluster run-control` (`src/container.rs`) with the real `ContainerOps`: `rqlited` from `PATH` and the real `seiji` binary as its children. They need `rqlited` and skip without it, on both passes.

| Test | What it checks |
|---|---|
| `a_container_starts_a_control_node_on_an_empty_volume_and_keeps_it` | The first start on an empty volume, with a base config and the CA files of a secret without the root key, serves `/healthz`; the config has the node id, the base's seats and an rqlite store, `cluster.enrollment` names the enrollment CA and both keys in the secret and none is copied to the volume, no `ca/` directory is made, and the admin user exists. After a stop, another node id on the volume is refused before anything starts; the next start serves the same single node with the user added before. A backup file is written on the volume, a user added after it, and `<dataDir>/rqlite` moved away: a start with `--restore` and `--sha256` serves the backup's users (not the later one) and leaves no `seiji-restore-*` in `<dataDir>/run`; with `--restore` still set the next start is refused (`has Raft state`), and without it the node serves |
| `a_container_first_start_imports_a_single_hosts_database` | A single host's SQLite store on the volume (a user, an ended lease, an active lease and a build of node `local`) and a base config with `adminUsers` `alice`. A first start with `--import` of a file that has a `users` table but is not a whole Seiji database fails and leaves the config without `cluster` and `store`, and no `cluster/` or `<dataDir>/rqlite`. Then the volume a first start killed during its import leaves (a config with `cluster` and `store`, `cluster/`, `raft.db`, the `import-unfinished` marker): a start without `--import` is refused (`stopped before it finished`). The first start with `--import` of the store and `--import-node mac-1` undoes that and serves: the only user is the imported one (no `admin`), its token answers `/v1/me`, `adminUsers` is the base's, the active lease is `mac-1`'s (none is `local`'s or the control node's), and the usage over the leases' own span came along. A later start with `--import` still set is refused (`only at the first start`); without it the node serves, and `mac-1`'s retention claim finds the imported build |

### `tests/storage.rs`

Two nodes `mac-a` and `mac-b` of [`start_nodes`](#start_nodes), labelled with their ids, on one bucket of the test's fake S3 ([S3 for the storage tests](#s3-for-the-storage-tests)).

| Test | What it checks |
|---|---|
| `the_storage_section_is_checked` | A section with `prefix` `seiji/` parses, and so does a path-style loopback endpoint over `http`. Each validation error of [configuration.md](configuration.md#validation): a bucket name too short, with capitals, a leading `-`, a trailing `.`, an `_`; an empty region; an endpoint that is no URL, plain `http` to another host, `ftp`; a prefix without the trailing `/`, with a leading `/`, `//` or a space; a virtual-hosted bucket on an IP endpoint; `maxUploadBytes` above 5 GiB; an unknown key (`secret`) and a missing `bucket` |
| `a_build_uploaded_on_one_node_installs_on_another` | An upload to A is in the bucket under `apps/<user id>/<app id>/Demo.zip`, its row names it, and A keeps no copy. `install_app` through A on a lease of B installs `Demo.zip:BUILD` on B's fake host and leaves no copy in `<dataDir>/run/`. `DELETE /v1/apps/{app_id}` through B gets `204` and the object is gone |
| `a_runs_files_download_from_a_node_that_did_not_run_it` | `run_actions` through A on a lease of B runs on B and passes; its row names `runs/<user id>/<run id>/` and B keeps no run dir. Through A: `get_run`, every listed file (its SHA-256 matches), `manifest.json`, an image preview and an inline JSON from `get_run_artifact`, `evidence.zip` (a zip), `report.md` with the stored manifest's SHA-256. Another user gets `404`. `evidence_bytes` equals the bytes of the files and the manifest in the bucket |
| `retention_deletes_the_objects_on_any_node_and_a_missing_object_is_fine` | Two builds uploaded to B, one of whose objects the test deletes first, and a run on B, all moved past their retention: A's retention deletes all three (the run's files and manifest and the other build are gone from the bucket, no row stays), and B's then finds nothing |
| `files_wait_on_their_node_while_storage_is_unreachable` | With the bucket not there yet, an upload to A succeeds with no object key and the file on A's disk; `install_app` on a lease of B fails with `is on node mac-a and not in storage yet`, and on a lease of A works. A run on A passes; `get_run` works through A and fails through B with `are on node mac-a and not in storage yet`; B's `upload_pending` takes nothing. Once the bucket exists, A's `upload_pending` uploads both (2, then 0), A's copies are gone, and B reads the run and installs the build |
| `one_failed_upload_does_not_keep_the_others_waiting` | A single host with two waiting builds: storage refuses the older one (a key over 1024 bytes), and `upload_pending` still uploads the other (1), whose row names it and whose directory is gone; the refused one keeps no key. Before the fix the pass stopped at the first failure |
| `an_upload_whose_row_went_away_leaves_no_object` | With triggers that skip the update naming an object, as a row deleted or claimed meanwhile would: `upload_pending` uploads nothing for good (the build's object is deleted again, its directory stays), and a run's files and manifest are not in the bucket after `run_actions`; `get_run` still reads the run on its home node. Before the fix the objects stayed |
| `a_bucket_that_hangs_does_not_delay_the_reaper` | No S3 server needed: `storage` points at a server that never answers, and an expired build in storage waits. `reap()` returns within 10 s and ends a lease past `maxLeaseMinutes` as `max_lease_duration`. Before the fix retention ran in the reaper's pass and waited on the bucket |
| `a_release_does_not_wait_for_a_runs_upload` | No S3 server needed: with the same silent server, a `run_actions` call hangs in its upload once its row is ended, and `release_device` answers within 5 s with `released`. Before the fix the upload held the lease's op lock |

### `tests/backup.rs`

Two nodes `mac-a` and `mac-b` of [`start_nodes`](#start_nodes), labelled with their ids, `alice` an admin, on the test's store; or a single host of [`setup`](#setup-setup_with-and-setup_on). Restores run the real `seiji cluster restore`: a cluster's backup on node A's config, refused into a new SQLite file and, when `rqlited` is on `PATH`, into a new `rqlited`; a single host's on a single host's config, into a new SQLite file. The tests under "with a bucket" use one bucket of the test's fake S3 ([S3 for the storage tests](#s3-for-the-storage-tests)).

| Test | What it checks |
|---|---|
| `the_backup_section_is_checked` | Without `backup`, backups are on and kept 30 days; `enabled` and `keepDays` parse; `keepDays` 0 and 3651 fail with `backup.keepDays must be 1-3650`; an unknown key fails |
| `a_backup_file_restores_into_an_empty_store` | Two users, a lease ended on A, a lease active on B with a passed run. `Store::write_backup` writes a backup file with its `.sha256` beside it; a user added after it. Into a new SQLite file it is refused (`the backup is a cluster's (nodes mac-a, mac-b): restore it into an empty rqlite`) and no file is made. Into rqlite: the CLI prints the SHA-256 and `2 users, 1 leases active at the backup`; node B started on the restored store has the same users, the same ledger rows and run, not the later user, and takes alice's token on `GET /v1/me`. At B's first start (`recover`) the lease that was active ends `server_restart` at its last activity |
| `a_single_hosts_backup_restores_into_a_new_sqlite_file` | A single host with a lease active at its backup: restored into a new SQLite file, a single host on it has the same lease row and alice's token, and its first start ends the lease `server_restart` at its last activity |
| `a_restore_refuses_a_non_empty_target_and_a_wrong_checksum` | A single host's backup. A SQLite path that exists (`exists; restore only into a new SQLite file`), an rqlite with tables (`is not empty`), a path with a `-wal`, `-shm` or `-journal` file beside it (refused by the CLI, and by `store::restore_sqlite` right before the link), a wrong `--sha256`, a wrong `.sha256` file, a damaged file, and no checksum at all (`no checksum`) are refused and create nothing; the right `--sha256` restores, and the token finds the user |
| `one_node_claims_each_backup_and_a_stopped_claim_is_taken_over` | `Store::claim_backup`: a second node's claim of the same backup fails, the first node's claim sent again holds. After `TAKEOVER_SECONDS` the second node takes an unfinished claim over, and the first can no longer finish it. A failed backup is not taken over. `seiji cluster backup list` shows `done` and `failed` with the error |
| `the_backup_routes_need_an_admin_and_storage` | `GET` and `POST /v1/admin/backups` answer `403` to a non-admin; for the admin, `GET` lists none with `keep_days` 30, and `POST` on a node without `storage` answers `409` `this node has no storage section`, as does `seiji cluster backup now`. `cluster restore --remote` is refused |
| `a_backup_on_request_answers_before_the_upload` | Against a bucket that never answers (`s3::silent`), `POST /v1/admin/backups` answers `202` within 10 s with the key (`-local-` in it) and the node; `GET` lists it `taking` |
| `a_backup_cut_short_leaves_no_copy_of_the_store` | Against a bucket that never answers, `backup::take_now` dropped after 2 s leaves no `backup-*` directory in `<dataDir>/run`, and its claim is in the store |
| `a_backup_on_request_has_part_of_its_claim_in_its_key` | `Storage::backup_key`: `09-mac-a.sqlite.gz` for the hourly one, `093012-mac-a-<tag>.sqlite.gz` for one on request |
| `the_hourly_backup_restores_from_the_bucket` | With a bucket: the scene above, `backup::hourly` on A puts `backups/…-mac-a.sqlite.gz` and its `.sha256` in the bucket, and restoring the key brings back the same as the file |
| `two_nodes_in_the_same_hour_upload_once` | With a bucket: A and B run the hourly backup at once; one takes the hour, the other uploads nothing, and the store has one row. Later in the hour, past the takeover time, neither takes it again |
| `backups_older_than_keep_days_are_deleted` | With a bucket: backups 40 and 10 days old, then one now; the new one deletes the 40-day one (object, checksum and row) and keeps the 10-day one |
| `a_damaged_backup_in_the_bucket_is_refused` | With a bucket: a backup object changed behind the node's back fails the restore with `does not match its checksum`, and no file is created |
| `two_backups_on_request_at_once_keep_apart` | With a bucket: two `backup::take_now` at once on A have two keys, both in the bucket |
| `an_admin_takes_and_lists_backups_remotely` | With a bucket: `seiji cluster backup now --remote` against B prints `node mac-b is backing up the store to …-mac-b-<tag>.sqlite.gz`; once the store has it done, the object is in the bucket, and `backup list --remote` shows it `done` and `kept 30 days`; `backup now` on A's config waits for its upload, and `list` shows both |

### `tests/runs.rs`

Each test starts with `ready_device`: a new user acquires an iOS device, uploads `Demo.zip` and installs it. `install_app` must return `bundle_id: "com.example.demo"`.

| Test | What it checks |
|---|---|
| `run_actions_records_every_step_with_video_logs_crashes_and_hashes` | A run of 7 actions (`launch_app`, `tap`, `type` with `submit`, `type` with `secret`, `wait_for` with `contains`, `assert_visible` with `id` and `element_type`, `screenshot`) with a `name` and two tags passes with the verdict `7 of 7 steps passed`, `video: true` and `crash_reports: 1`. The device saw, in order: `op launch_app com.example.demo` (the default app), `tap label=Sign In`, `type ana@example.com`, `key 40` (the `submit`), `type hunter2`. Both captures (video and log) were stopped. `get_run` returns `schema: "seiji.run.v1"`, the `lease_id`, `app.executable: "Demo"` and `device.runtime: "iOS-18"`. `hunter2` is nowhere in the manifest, and step 3 stores `<redacted>`. The files include `video.mp4`, `app.log`, `crashes/Demo-2026-11-16.ips`, `steps/000-launch_app.png` and `steps/006-screenshot-home.png`, and no `.started`. `app.log` shows the default predicate `process == "Demo" OR subsystem BEGINSWITH "com.example.demo"`. Every listed file downloaded from `/v1/runs/{run_id}/files/{path}` matches its `sha256`. `get_run_artifact` returns an image block for a PNG, and fails for `../../seiji.db`. `evidence.zip` gets `200` and starts with `PK`. Bob gets `404` for Alice's `evidence.zip`, and `get_run` fails for him. `export_evidence` starts with `### ✅ Login with a valid account` and has `evidence.zip`, `manifest SHA-256` and `[video.mp4]`. `list_runs` with the tag `PR-7` returns the run, and with the tag `nope` returns nothing |
| `a_failed_step_stops_the_run_and_keeps_the_screen_and_tree` | With `record_video: false` and `screenshot_each_step: false`, a tap on `Missing` fails. The result is `isError` with an image block, `status: "failed"`, and a verdict that starts with `step 2 (tap) failed: tap failed (elementNotFound)`. The step statuses are `passed`, `failed`, `skipped`, and `video` is `false`. The files have `steps/001-tap-failure.png` and no file of step 0. `steps/001-tap-tree.txt` holds the rendered tree with `Welcome, Ana!` |
| `invalid_actions_are_refused_before_anything_runs` | A screenshot name `../x` in action 2 fails the call with `action 2 (screenshot)`. The device saw no input, and `list_runs` is empty |
| `xctest_runs_keep_the_result_bundle_and_per_test_results` | `run_xctest` with an uploaded bundle, `only_testing: ["DemoUITests/LoginTests"]` and a tag fails with `status: "failed"` and the verdict `2 tests: 1 passed, 1 failed, 0 skipped`. The filter reached the device layer. Step 1 of the manifest is `DemoUITests/LoginTests/testLogout()` with the error `XCTAssertTrue failed`. The files include `xctest/result.xcresult.zip`, `xctest/attachments/Login.png`, `xctest/xcodebuild.log` and `video.mp4`. `only_testing: ["A;rm -rf /"]` fails with `test identifier` |
| `evidence_quota_refuses_new_runs_and_retention_frees_it` | With `evidence.maxBytesPerUser: 600` and `evidence.retentionHours: 1`, a first run passes and fills the quota (its manifest alone is larger than 600 bytes), and a second fails with `evidence quota full`. After `ended_at` moves 3601 seconds into the past, one reaper pass deletes the run dir, `get_run` fails, and a third run passes |
| `native_device_operations_default_to_the_installed_app` | `configure_device` with a status bar, `dark`, a location and a `photos` grant returns `applied: status_bar, appearance, location, permissions`. `push_notification` and `terminate_app` without `bundle_id` succeed. The device saw `op permissions grant photos com.example.demo`, `op push_notification com.example.demo {"aps":{"alert":"Hi"}}` and `op terminate_app com.example.demo`. `get_logs` uses the default predicate with `process == "Demo"`. A latitude of 91 fails with `latitude`. A payload above 4096 bytes fails with `APNs allows 4096`. After `uninstall_app`, `launch_app` fails with `no app installed` |
| `a_run_cut_by_a_restart_stays_readable_and_counts_against_the_quota` | A `running` run row with one file `steps/000-tap.png` in its daemon run dir goes through `Pool::recover`. `get_run` then returns `status: "error"`, the verdict `server restarted during the run` and exactly that file. `list_runs` with `status: "error"` shows `bytes` larger than the PNG. `list_runs` with `status: "weird"` fails |

### `tests/viewer.rs`

Each test acquires an iOS device for a new user and opens viewer links with `POST /v1/leases/{lease_id}/viewer` (the admin test with `POST /v1/admin/leases/{lease_id}/viewer`, `agents_share_a_view_only_link` with `share_screen`). The page's WebSocket is a real `tokio-tungstenite` client with the session cookie and the page's `Origin`; it acknowledges frames like the page does.

| Test | What it checks |
|---|---|
| `a_link_opens_one_session_for_its_owner_only` | `POST /v1/leases/{lease_id}/viewer` without a token gets `401`, and with Bob's token on Alice's lease `404`. Alice's link has `control: true` and `expires_in: 60`. The ticket opens once: `303`, then `401`. The page has a CSP with `default-src 'none'` and a `connect-src` for this host's WebSocket, and loads `/view/assets/viewer.js`. A request without the cookie, or with the forged cookie `seiji_view=00`, gets `401`; the WebSocket with a forged cookie gets `401`, and from `Origin: https://evil.example` `403`. `info` returns the lease, `model: "iphone-16"`, `control: true` and `busy: false` |
| `an_admin_lists_every_device_and_watches_any_of_them` | `GET /v1/admin/leases` is admin only and lists Bob's lease with `user: "bob"`. A non-admin gets `403` on the admin link, the owner route refuses the admin with `404`, an unknown lease gets `404`, a bad body `400`. A disabled owner's lease and a lease still booting get `404`. The admin link is view-only by default; its session shows Bob's device and answers `view_only` to a key. With `control: true` the key reaches the device. Disabling the admin closes the admin's socket with `4401`, while Bob's own session keeps working |
| `viewers_share_one_stream_until_the_lease_ends` | With `viewer.maxViewersPerLease: 2`, the first message is a `format` (`avc1.64001f`, 402×874) and the first frame a keyframe. A second viewer gets a format and a keyframe too; a third gets `429`. One helper serves both (`streams_started` is 1). After `release_device` the socket closes with `4410` and `info` gets `410` |
| `a_still_screen_reaches_a_viewer_that_joins_later` | With `still` set, the fake sends frames only on a keyframe request; a viewer that joins later gets a keyframe within 500 ms, and a second `keyframe` request inside the throttle still gets one within 2 s |
| `a_slow_viewer_gets_no_stale_frames_and_resumes_at_a_keyframe` | At 60 fps, a viewer that acknowledges nothing gets fewer than 60 frames in 1.5 s and none after 800 ms, and the shared bitrate drops to 70 % (`encode 60 0.5 1750000`). Once it acknowledges the last frame, the next frame is a keyframe, after skipped frames |
| `a_decoder_that_holds_frames_resumes_after_a_stall` | A page that says `{"t": "decoder", "hold": 3}` and acknowledges each frame once 3 later ones came stalls for 1.5 s (the bitrate drops), then acknowledges all but its last 3 frames: the stream resumes at a keyframe and goes on (over 30 frames in 1.5 s). Counting the held frames as in flight, the server would wait for them forever |
| `a_page_that_has_not_measured_its_decoder_gets_the_frames_it_holds_out_for` | On a still screen, a page that acknowledges each frame once 3 later ones came, and has not said its hold, keeps getting the keyframes it asks for: more than 4 in 5 s. Judged by a hold of 0, it got 2 and then none |
| `a_viewer_a_little_behind_skips_only_frames_nothing_refers_to` | At 60 fps, a viewer that acknowledges nothing for 450 ms gets frames nothing refers to before 350 ms, and none after 410 ms. Once it acknowledges, the next 5 frames come one after another (no resync at a keyframe), and every frame it missed is one of the fake's unreferenced odd deltas |
| `touches_keys_and_buttons_reach_the_device_in_order` | A touch down at the bottom edge, a move, an up, Shift+A, Home and a typed `hello` reach the device in that order. During the viewer's own gesture `info` shows `busy: false`. Points outside 0–1 and non-modifier `mods` get `bad_request`. A view-only page gets `view_only` once for a gesture and once for a button. While a `run_actions` call holds the device, a touch gets `busy` and `info` shows `busy: true`; after the run, input works again |
| `a_finger_left_down_is_lifted_when_the_page_goes_away` | Closing the socket with a finger down sends a touch up at its last point, and an agent's `inspect_screen` works again |
| `a_short_look_keeps_the_lease_from_idling_out` | A lease idle for 11 minutes (limit 10) that a view-only page watches for a frame, without input, gets a newer `last_activity_at` and is not released by the reaper |
| `input_reaches_the_device_while_a_frame_is_stuck_on_a_slow_link` | At 60 fps with 1 MiB frames and a page that reads nothing, so the server's write waits, a touch down, move and up and a typed text still reach the device in order; the `done` reply arrives once the page reads again |
| `a_page_on_a_dead_link_is_closed_and_lets_the_device_go` | A page that keeps its socket open but reads nothing, with a finger down, has the finger lifted within 8 s (the 5 s send timeout, not the 10 s gesture timeout), and an agent's `inspect_screen` works again |
| `a_long_steady_round_trip_keeps_the_frame_rate_and_bitrate` | A page that acks each frame 400 ms after it arrives gets at least 120 frames in 3 s at 60 fps, no gap of 300 ms or more, and no lowered bitrate |
| `a_flapping_link_resumes_at_a_keyframe_and_never_leaves_a_finger_down` | Three times, a new socket gets the format and starts at a keyframe, and dropping it mid-gesture lifts the finger: three downs, three ups |
| `a_burst_of_input_after_a_hiccup_arrives_whole_and_in_order` | 303 touch messages and a typed text sent at once all reach the device, each one and in order, with none refused as `busy`, and the text gets `done` |
| `a_gesture_that_arrives_in_a_burst_keeps_its_own_timing` | A down, three moves and an up that the page stamped 50 ms apart (`ts`), sent at once, reach the device 40–150 ms apart |
| `pacing_sends_a_late_point_at_once_and_holds_none_past_the_cap` | A move that arrives after its `ts` spacing goes within 60 ms; a move stamped 5 s later waits 60–200 ms (the 80 ms default), not 5 s. A non-admin cannot change the cap (`403`), 5000 ms is refused (`400`), and after an admin sets 250 ms such a move waits 230–400 ms |
| `a_page_that_closes_on_a_stuck_link_runs_none_of_its_queued_input` | A page that reads nothing queues 50 Home presses and closes: the presses still queued then never run |
| `agents_share_a_view_only_link` | `share_screen` with no arguments returns `control: false`, and its link opens with `303` |
| `paste_puts_text_on_pasteboard_and_respects_guards` | `paste` sets the clipboard and then presses Cmd+V through the helper (`hid key 227 down`, `25 down`, `25 up`, `227 up`), and answers `done` with `via: "pasted"`; without a clipboard, `via: "typed"`. `paste_and_type` types. A view-only page gets `view_only`; empty or over-limit text gets `bad_request` with the input's `id` |
| `presets_and_stats_describe_the_shared_stream` | `stats` counts frames and shows `balanced` with `fps`, `scale` and `bitrate`. The `sharp` preset sends `encode 20 0.8 5000000` to the helper and shows in `info`. A view-only page cannot change the preset |
| `an_admin_changes_the_frame_rate_of_every_stream_while_seiji_runs` | A non-admin gets `403` and `fps` 0 or 61 gets `400`. An admin's `fps: 60` shows in `settings` (with `defaults.fps` 30), reaches the running helper as `encode 60 0.5 2500000` and shows in `stats`; the `sharp` preset afterwards sends `encode 60 0.8 5000000` |
| `the_page_learns_where_its_frames_and_input_spend_time` | A finger down and up, a key and a button with `ts` each get `applied` with that `ts` and `read_us` ≤ `sent_us`, both within the test's own clock; input without `ts` gets none. The page's `telemetry` report (with `upload`, `react`, `photon`) is taken without a reply and one with an unknown field gets `bad_request`. Within 10 s the page gets `server_stats` with the server's part of the frames' trip (`[p50, p95]`, p50 under 1 s and at most p95), of its input and of the lock wait, and a pacing hold of 40–81 ms for the lift stamped 79.5 ms after the touch |
| `webrtc_carries_the_stream_and_the_input` | With `viewer.webrtc` on, `info` shows `webrtc: true`. A str0m peer on loopback (the page's end) gets an answer to its offer, and its first frame holds an SPS, a PPS and an IDR slice. A touch on the `input` channel reaches the device, and a `ping` there gets a `pong` with `server_ms`. After `video_via rtc` the WebSocket carries no frames for 700 ms while WebRTC frames go on; after `video_via ws` the WebSocket's next frame is a keyframe |
| `a_view_only_page_watches_over_webrtc_but_cannot_touch` | A view-only page gets WebRTC frames; a touch on its `input` channel gets `view_only` on the WebSocket and never reaches the device |
| `webrtc_is_refused_when_it_is_off` | Without `viewer.webrtc`, `info` shows `webrtc: false`, an offer gets `rtc_unavailable`, and the WebSocket stream goes on |
| `an_admin_turns_webrtc_on_and_off_while_seiji_runs` | With WebRTC configured but off, an admin's `PUT /v1/admin/viewer` turns it on: `info` shows `webrtc: true` and an offer gets an answer. Turned off, `info` shows `false` and an offer gets `rtc_unavailable`. An unknown setting gets `400` |
| `webrtc_without_addresses_cannot_be_turned_on` | Without `viewer.webrtc.candidates` (and with `bind` unspecified), turning WebRTC on gets `400` naming `viewer.webrtc.candidates`; `GET /v1/admin/viewer` shows it still off and the same problem |
| `an_admin_traces_each_input_and_frame_without_coordinates_or_text` | Before a trace, its download gets `404`; a non-admin gets `403` turning it on or downloading it. With it on, the page's `server_stats` says `trace: true`; a down, move, up, key and typed text give `input` lines in order with `read_us` ≤ `sent_us` ≤ `done_us`, frames give `frame` lines, and the page's report gives `shown`, `answer` and `clock` lines. The file holds no coordinates, key usage or text. A report over 1024 frames gets `bad_request`. Turned off, it takes no more input; on again, it starts empty |
| `the_diagnosis_opens_its_probe_on_the_device_and_an_admin_reads_the_reports` | With `listen.host` `0.0.0.0` and port 4780, `diag_open` answers `done` and the device opened `http://127.0.0.1:4780/view/assets/probe.html`, which Seiji serves as HTML without a session. A `diag_report` shows in `GET /v1/admin/viewer/diag` with `received_ms`; a non-admin gets `403`. A new `Viewers` on the same data directory (a restart) reads the report back. `?limit=1` gives only the newest report, `?limit=0` gets `400`. A view-only page gets `view_only` for `diag_open`, and the device opens nothing more |
| `the_trace_carries_the_helpers_debug_lines_while_it_is_on` | Turning the trace on sends `debug true` to a running helper, and its stderr line shows in the trace as `ev: "helper"` with `line`, `lease` and `at_us`. A helper that starts on another lease while the trace is on gets `debug true` too. Turning the trace off sends `debug false` |
| `an_admin_records_a_session_with_its_video_spans_and_touch_positions` | Only an admin turns recordings on and lists them. A recorded page gets `record: true`. When its last viewer leaves, the recording ends with `viewers_left` and holds an MP4 (`ftyp`), the touch's `x` and `y` in `events.jsonl`, an answered `input down` and an unanswered `input up` span, the down's total in the summary (50 ms) and one unanswered input; typed text is in no file; `../seiji.db` and `meta.json.tmp` are `404` |
| `a_page_that_goes_away_frees_its_webrtc_port` | With one port, a second page's offer gets `rtc_unavailable`; once the first page closes, the second gets an answer within 5 s |

### `tests/forward.rs`

Each test acquires an iOS device for a new user. A local echo server on `127.0.0.1` stands in for Metro.

| Test | What it checks |
|---|---|
| `the_device_reaches_a_local_port_until_the_lease_ends` | The device address starts with `127.0.0.1:`. Three connections at once through the tunnel, one of them 300 KB (larger than a frame), each get back their own bytes. After `release_device`, the client returns within 5 s and the port on the host is closed |
| `a_connection_closes_when_nothing_listens_locally` | With nothing listening on the local port, a connection to the device address is closed (it reads 0 bytes), and the tunnel stays up until the client stops it |
| `tunnels_are_refused_for_other_leases_past_the_limit_and_when_off` | Bob's token on Ana's lease gets `404`. With `forward.maxPerLease: 1`, a second tunnel on the same lease gets `429` with `1 tunnels`. With `forward.enabled: false`, a tunnel gets `403` |
| `the_tunnel_follows_no_redirect_but_a_seiji_one_so_the_token_stays_home` | A server that answers `302`, or a `307` without `Seiji-Home-Node`, to an identity provider gets `the server refused the tunnel (302 …)` / `(307 …)`; the identity provider never gets a request, so never the bearer token |
| `each_app_gets_its_own_tunnel_to_its_own_metro` | Two tunnels on one lease, to two local servers that answer with their own names, get two device addresses, and each address reaches only its own server. Two `seiji forward --react-native` runs at once, for two bundle ids, set each app's bundler to a different port |
| `the_cli_finds_the_lease_and_points_the_app_at_the_tunnel` | The real `seiji forward` CLI with `SEIJI_URL` and `SEIJI_TOKEN`, and no `--lease`, finds the one lease. `--expo-go` opens `exp://127.0.0.1:<port>` and prints `opened exp://127.0.0.1:`. `--dev-client myapp` opens `myapp://expo-development-client/?url=http%3A%2F%2F127.0.0.1%3A<port>`. `--react-native com.example.demo` sets `react_native_bundler` for `com.example.demo` before `launch_app`, and prints `set RCT_jsLocation to 127.0.0.1:`. Each run exits 0 after `SIGINT` |

### `tests/release.rs`

`tests/fixtures/release/` holds a manifest, its signature from the `minisign` CLI, its public key (`key.pub`) and a second public key (`other.pub`). The keys are throwaway test keys; their secret halves were deleted after signing. To change the manifest, make a new pair with `minisign -G -W` and sign again.

| Test | What it checks |
|---|---|
| `accepts_the_signed_manifest` | The manifest verifies with the `.pub` file and with its base64 line alone; the version, channel, commit, schema, host and artifacts read back |
| `refuses_a_changed_manifest` | One changed byte count fails with `does not match the manifest` |
| `refuses_a_wrong_key` | `other.pub` fails with `signed with another key` |
| `refuses_an_older_version_than_the_current_one` | `--current 0.6.1` refuses release 0.6.0; `0.6.0-rc.1` lets it pass |
| `refuses_a_missing_target` | `release 0.6.0 has no seiji for aarch64-unknown-linux-gnu` |
| `refuses_the_placeholder_key` | The placeholder of `release/signing.pub` is not a key |
| `the_cli_prints_the_verified_release` | The real CLI with `--key`, `--current` and `--target` prints the version line and the target's two artifacts |
| `the_cli_refuses_a_changed_manifest_and_an_older_release` | The real CLI exits non-zero with the reason for a changed manifest and for `--current 1.0.0` |
| `the_cli_prints_the_schema_range` | `seiji release schema` prints the build's `expands_to` (`store::SCHEMA_VERSION`) and `requires_at_least` |

### `tests/updater.rs`

A release server (axum, in the test) serves `release-manifest.json`, its `.minisig` and the tarballs of release `1.1.0` (or another version) for the build's target. The test signs them with an ed25519 key made from a fixed seed, in minisign's prehashed format (BLAKE2b-512, `aws-lc-rs` and `blake2` as dev-dependencies). The host runs `1.0.0`: `seiji` and `seiji-sim` are shell scripts in a temporary `bin/` that print their version, and the daemon is `setup`'s, listening on its question socket. `FakeHost` counts restarts and answers the tool versions of the host requirements. The config value is built with `serde_json::from_value`, since `UpdaterConfig::parse` refuses the test server's plain HTTP.

| Test | What it checks |
|---|---|
| `an_approved_newer_release_installs_atomically_and_runs` | `installed 1.1.0`: the new `seiji --version` prints the manifest's commit, `seiji-sim` is the new one, a file handle opened before still reads the old binary (a rename, no write), no `seiji.new` is left, `1.0.0` and `1.1.0` are kept, one restart; the next run is `up to date` |
| `keeps_the_newest_versions` | With `keepVersions` 2, after two updates only `1.1.0` and `1.2.0` stay |
| `refuses_an_unsigned_release`, `refuses_a_release_signed_with_another_key`, `refuses_a_changed_manifest` | No `.minisig`, a signature by another key, a manifest changed after signing: an error, and the binaries, the install directory and the restart count stay as they were |
| `refuses_an_older_release_unless_downgrades_are_allowed` | `0.9.0` on `1.0.0` is refused; with `allowDowngrade` it installs |
| `refuses_a_download_with_the_wrong_checksum`, `refuses_a_download_of_the_wrong_size` | A tarball with one changed byte, or one byte more: an error and nothing installed; after the checksum error only the lock file is left in the install directory |
| `a_release_that_fails_its_health_check_is_rolled_back` | `healthUrl` answers 404: the old binaries are back, `1.1.0` is gone, two restarts; the next run skips the release (`failed on this host before`) |
| `a_daemon_with_an_active_lease_defers_the_update` | Asked about `1.1.0`, the question socket answers `{"active_leases":1,"draining":false,"may_restart":false}`, the run is deferred and changes nothing; after the release it installs |
| `no_answer_from_the_daemon_defers_the_update`, `outside_the_window_defers_the_update` | A missing socket, and an hour outside `windowHours`, defer |
| `a_release_for_another_channel_or_host_is_skipped` | A canary release on a stable host, and `xcode >=27.2` on Xcode 26.0, are skipped; a requirement the host does not check (`rqlite`) does not stop the update |
| `the_config_must_be_owned_by_root_and_writable_only_by_it` | `check_trusted` refuses modes `664`, `646`, `775` and an owner other than root; `load` refuses a file the test's account owns |
| `the_config_is_validated` | The defaults; `http://` `manifestUrl`, a non-loopback `healthUrl`, `keepVersions` 1, hour 24, a relative `restartCommand` or `bin`, and an unknown key are refused |
| `the_cli_runs_only_as_root` | `seiji updater` without root exits 1 with `seiji updater runs as root` |

### `tests/rollout.rs`

Three nodes `mac-a`, `mac-b` and `mac-c` of [`start_nodes`](#start_nodes), without a node API, on one store, each with the test's `cluster.updates`. A fake updater per node asks its daemon about release `1.1.0` as the root updater does on the question socket (`updater::answer`), and when the daemon may restart, starts the node again with `Nodes::restart` on the release's commit, or on the old one for an update that the updater put back. The tests run the rollout job (`Pool::rollout_job`) on every running node themselves, and move the rollout's times back in the store instead of waiting.

| Test | What it checks |
|---|---|
| `a_release_reaches_each_node_in_turn_and_ends_no_lease` | The first node that asks inserts the rollout, the canary `mac-b` first. B takes its turn and drains while Alice holds a device on it: no new lease lands on B, no other node may restart, the lease runs on. After the release B may restart and comes back healthy, stays drained for `healthSeconds`, then takes leases and keeps the turn for its soak time; then A and C, one at a time, each passing the turn only `healthSeconds` after its first healthy heartbeat. The rollout is `done`, every node runs the release's commit and is `active`, the only lease ended as `released`, and `seiji cluster status` shows the rollout |
| `a_failing_canary_pauses_the_rollout_until_an_admin_resumes_it` | A release outside the store's schema range gets no rollout. In `approve` mode it waits for `seiji cluster update approve`. The canary A comes back on the old commit: the rollout pauses with the reason, A takes leases again, the others wait, and `seiji cluster update status` shows it; A's skip keeps it paused, and `pause` is refused. After `resume` A updates and the turn passes. `pause` while B drains for a lease lets B go and undrains it; after `abort` no node updates, and `seiji cluster status` shows it |
| `a_restart_under_way_keeps_its_turn_and_drain_until_the_node_heartbeats_again` | A slow download: the second yes resets the clock, so nothing pauses. A's daemon then stays down past `healthSeconds`: the rollout pauses, but A keeps the turn and stays `draining`, a `resume` pauses it again and no other node restarts. A heartbeats again on the old commit: the turn ends as failed and A is `active` |
| `a_node_whose_updater_stops_asking_during_its_drain_pauses_the_rollout` | A drains for its lease and keeps its turn while its updater asks, even after an hour. A dies: after `drainMaxMinutes` + `healthSeconds` without word, another node pauses the rollout and undrains A; the lease is not ended |
| `a_node_that_never_takes_its_turn_pauses_the_rollout` | B starts the rollout; A, the canary, never asks. After `drainMaxMinutes` + `healthSeconds` the rollout pauses with a reason that names A and its state |
| `outside_the_window_a_node_keeps_its_turn_and_never_restarts` | A drains for a lease past its window: its updater's questions outside the window keep the turn, and without a lease it still may not restart outside the window; back in the window it may |
| `health_waits_out_the_updaters_rollback_even_during_a_canarys_soak` | The healthy canary stays drained for `healthSeconds`, then soaks with leases; its updater puts the old version back during the soak: the rollout pauses and A is `active` |
| `a_canary_is_an_active_node_and_soaks_only_while_active_and_up` | An operator-drained node with the fewest leases is not the default canary. The canary's turn does not pass while an operator drains it, and a restart of its daemon starts its soak again |
| `a_newer_release_waits_for_an_unfinished_rollout_and_versions_compare_as_semver` | 1.10.0 waits while 1.9.0's rollout runs, and starts once 1.9.0 is aborted; 1.9.5, older than 1.10.0 by semantic version, gets no rollout |

### `tests/tern.rs`

The test runs `tern serve` headless, with `tern-plugin/` as a fixture plugin. The plugin runs the real `seiji` CLI (`SEIJI_BIN`), with `SEIJI_URL` and `SEIJI_TOKEN` in place of the keychain, against a Seiji server with `FakeDevices`. The test drives Tern through its control socket (`tern ctl`). It skips when `tern` is not on `PATH`.

| Test | What it checks |
|---|---|
| `the_panel_opens_the_screen_beside_it_and_releases_the_device` | The devices panel lists the lease with `iphone-16` and `alice`. The status segment shows `Seiji` and `min left`. `o` opens a `/view/open/…` link in a browser pane beside the panel. `x` asks `Release iphone-16?`, and enter releases the lease: the panel shows `No devices` and the device was destroyed. Tern's log has no plugin errors |
| `admin_sees_users_tab_edits_and_saves_limits` | An admin sees `10 (server default)` for builds, selects another user, edits concurrency, the build limit (`+1` to 11) and unlimited monthly budget through native controls, saves, and observes persisted quotas. The other user and finite session/idle limits remain unchanged. **Default** then clears the user's build limit |
| `non_admin_does_not_see_users_tab_or_admin_data` | A normal user's tab navigation stays between Devices and Runs, without the Users tab or another user's data |
| `admin_watches_another_users_device_from_the_users_tab` | An admin selects Bob in the Users tab and sees his lease. **Watch** opens a view-only screen beside the panel, **Copy link** copies a view-only link, and **Control** opens a screen with control |
| `admin_changes_the_viewer_settings_from_the_users_tab` | The Users tab shows **Viewer settings** with 80 ms; **+20** saves 100 ms on the server, **WebRTC off** turns it on, **Trace off** turns the trace on and shows **Download trace**, and **60 fps** sets the frame rate |

### Unit tests

| File | Test | What it checks |
|---|---|---|
| `src/actions.rs` | `selectors_match_exact_fields_and_types` | `label: "Sign In"` matches one node and `label: "Sign"` none. `id` with `element_type: "button"` matches (no case, `type`), and with `TextField` does not. `value` matches exactly. `contains: "WELCOME"` matches without case |
| `src/actions.rs` | `rendered_tree_keeps_targets_and_drops_empty_groups` | `render_tree` prints `Button label="Sign In" id="signin" @(20,700 362x50)` and `TextField label="Email" value="ana@example.com" disabled`, and drops the `Group` without a label |
| `src/actions.rs` | `actions_parse_from_one_key_objects_and_validate` | Five one-key actions (`tap`, `type`, `button`, `wait_for`, `screenshot`) parse and validate. These fail: a `tap` with a label and a point, a `tap` with only `x`, a `timeout_seconds` of 31, the name `../etc`, a `wait_for` without a criterion, the URL `not a url`, and an unknown field |
| `src/ios.rs` | `tap_uses_equals_form_so_values_never_become_flags` | A `tap` with the label `--udid=OTHER` builds `--output json tap --label=--udid=OTHER --wait-timeout=5 --element-type=Button --count=2 --udid=U1` |
| `src/ios.rs` | `axe_errors_surface_their_code` | An AXe envelope with `didError: true` becomes an error with `elementNotFound` and the message |
| `src/ios.rs` | `log_predicate_escapes_quotes` | `app_log_predicate` escapes `"` in the executable name |
| `src/devices.rs` | `helper_messages_reach_viewers_only_when_well_formed` | A `format` from `seiji-sim` passes with an `avc1.` codec, sizes in range and a base64 record; a codec with markup, another codec, a zero or huge size, a non-base64 record or bad JSON fail. A `frame` keeps its keyframe flag, capture time, sample and repeat flag (bit 4); a frame without a sample or an unknown kind fails. `status` maps to ready or a warning |
| `src/devices.rs` | `helper_stderr_lines_reach_the_trace_as_plain_text` | A helper stderr line loses its control characters (escape, bell, carriage return) and outer spaces, invalid UTF-8 becomes `�`, and a blank line becomes empty |
| `src/devices.rs` | `simctl_lists_give_identifiers_and_names_of_available_entries`, `os_release_gives_the_distribution_and_version` | The host probe reads identifiers and names from `simctl list -j`, without entries marked unavailable; `/etc/os-release` gives `ubuntu 24.04` |
| `src/evidence.rs` | `tenant_paths_are_cleaned_and_bounded` | `clean_relative` keeps `steps/001-tap.png`, turns `Login screen ✓.png` into `Login_screen__.png`, rejects `../etc/passwd` and `a//b`, turns `.hidden` into `hidden`, and rejects 9 levels |
| `src/evidence.rs` | `xcresult_tests_become_steps` | `xctest_steps` turns two `Test Case` nodes into steps named `AppUITests/LoginTests/testLogin()` (3500 ms) and a `failed` step with the error `XCTAssertTrue failed` |
| `src/storage/credentials.rs` | `a_section_is_read_with_its_keys_in_lowercase`, `the_environment_comes_before_the_profile`, `a_profile_runs_its_credential_process`, `the_container_endpoint_is_https_or_a_known_local_address` | The INI section `[profile  ci]` (any spaces) gives its keys in lowercase, not those of other sections. Keys in the environment win over a credentials file, with the session token; without them the file's keys are read. A profile's `credential_process` (`printf` of the JSON) gives the key, secret, token and expiry; one that exits 3 fails with `credential_process of AWS profile ra` and its stderr. `AWS_CONTAINER_CREDENTIALS_FULL_URI` takes https to any host and http only to loopback, `169.254.170.2`, `169.254.170.23` or `fd00:ec2::23`; another http host fails before any request |
| `src/exec.rs` | `a_shared_command_gets_none_of_the_storage_credentials` | A device command under `shared` has every variable the credentials chain reads removed from its environment |
| `src/store.rs` | `a_read_goes_again_after_any_failure_but_a_final_one`, `a_write_goes_again_only_when_it_did_not_run`, `a_sqlite_backup_does_not_hold_the_stores_connection` | How the rqlite backend takes one answer. A read goes again after a connection error, a lost answer, a `200` with a top-level `error`, an unreadable `200` and any `503`; a `500` or `401` is final. A write goes again after a connection error and `503 leader not found`; a lost answer, a top-level `error`, an unreadable `200`, another `503` and a `500` leave its outcome unknown; a `400` or `401` is final. A statement's own error is a result for the caller. A SQLite backup finishes while the test holds the store's connection: it copies on a connection of its own |
| `src/viewer/mp4.rs` | `header_has_ftyp_then_moov_with_avcc`, `one_fragment_per_sample_with_durations_from_timestamps`, `a_single_sample_lasts_one_thirtieth`, `leading_non_keyframes_are_dropped`, `non_increasing_timestamps_get_one_millisecond`, `create_fails_if_the_file_exists`, `bytes_counts_what_is_written` | The MP4 starts with `ftyp`, then a `moov` with the given avcC; each sample is one `moof` + `mdat`, lasting until the next sample's capture time (1/30 s for the last alone); the video starts at its first keyframe; a time that does not move on gets 1 ms more; an existing file is not overwritten |
| `src/viewer/recording.rs` | `an_answered_input_has_a_span_for_each_stage_and_its_place_in_the_video` | An answered tap becomes an `input down` span from the page seeing it to the frame shown, with its point, its offset in `video-1.mp4` (70 ms) and a child for each stage (`device` from the helper having it to the frame's capture); `meta.json` has its total (130 ms) and stages |
| `src/viewer/recording.rs` | `a_page_gap_with_frames_made_is_a_stall_and_a_still_screen_is_not` | A 900 ms gap with 6 frames made between is one `skipped` stall; a 4 s gap with none made (a still screen) is not |
| `src/viewer/recording.rs` | `a_frame_shown_late_is_a_stall_even_when_none_was_skipped` | Frames usually shown 100 ms after Seiji read them, then one shown 1000 ms after: one `late` stall of 900 ms with its decode time (930 ms) and no frame made in between; the next frame after a still screen, on time, is none |
| `src/viewer/recording.rs` | `repeats_held_through_a_device_pause_are_no_stall` | The last change shows on time and its 3 repeats come out 1 s later, with the next change: no stall |
| `src/viewer/recording.rs` | `a_recording_stops_at_the_byte_budget`, `an_expired_recording_is_deleted` | Past `maxBytes` a recording ends with `budget` and no new one starts; the reaper deletes a recording `retentionHours` after it ended and keeps a live one |
| `src/viewer/recording.rs` | `only_a_recordings_own_files_are_served`, `the_app_log_keeps_each_line_once` | Only the fixed file names of a checked id are served; overlapping looks at the log add each line once |
| `src/tenant.rs` | `a_tenant_passes`, `system_accounts_and_root_are_refused`, `accounts_outside_the_tenant_group_are_refused`, `admins_are_refused` | `check_tenant`, the rules of the root helpers: uid at least the platform's minimum (so not root), in `seiji-tenants`, in no admin group |
| `src/tenant.rs` | `the_platform_minimum_uid`, `the_platform_admin_groups_include_the_known_ones` | The minimum uid is 501 on macOS and 1000 on Linux; the admin groups are gid 80 on macOS, and on Linux the root group plus `sudo`, `wheel` and `adm` where they exist |
| `src/tenant.rs` | `account_names_cannot_be_options_or_paths`, `helpers_refuse_without_root`, `validate_tenant_refuses_root_and_unknown_accounts` | `provision` refuses empty names, a leading `-`, `/`, spaces and non-ASCII; `exec-as`, `exec-drop` and `kill-as` refuse without root; `validate_tenant` refuses `root` and an account that does not exist |
| `src/ca.rs` | `init_writes_private_keys_and_refuses_to_overwrite` | `ca::init` creates the dir with mode `700`, the keys with `600` and the certificates with `644`. A second `init` fails with `root-ca.pem exists` and leaves the files alone; one leftover `enrollment-ca-key.pem` in another dir is enough to refuse, and nothing new is written there |
| `src/ca.rs` | `ca_certificates_have_the_right_constraints` | The root is a CA with path length 1 for 10 years; the enrollment CA is a CA with path length 0 for 2 years, issued by the root |
| `src/ca.rs` | `node_certificates_name_the_node_and_its_hosts` | A node certificate's chain is the node's certificate then the enrollment CA's. `peer_identity` reads the node id and the serial `sign_node` returned. The names are the node id, an IPv4 address, a DNS name and `::1` (from `[::1]`); not a CA; server and client authentication; 30 days; a 16-byte serial that differs at the next signing. A bad node id is refused |
| `src/node_api.rs` | `a_peer_in_the_same_site_is_dialed_on_the_lan_first_and_one_elsewhere_last` | `dial_order` keeps a node's order without `site` labels; for a node of the same site it puts private IPs, `.lan` names and `fd7a::` first, for one of another site last, each group in the node's order |
| `src/forward.rs` | `only_a_home_node_redirect_is_followed_and_it_keeps_the_token_on_tls` | A `307` or `308` with `Seiji-Home-Node` to `https` becomes `wss`; a `302`, or a `307` without the header, is not followed; plain `http` only to the same host from a `ws` tunnel; from `wss` to `http`, or to a relative path, is refused |
| `src/routing.rs` | `a_peer_boot_is_waited_for_as_long_as_the_home_node_boots_plus_a_margin` | The wait for a peer's boot is the node's published `boot_timeout_seconds` of the platform plus 5 minutes |
| `src/container.rs` | `the_base_config_keeps_the_data_on_the_volume`, `an_unfinished_first_start_is_cleared_but_only_its_own_directories`, `a_later_start_needs_its_identity_and_its_raft_state`, `a_restore_goes_only_into_an_empty_rqlite`, `an_import_is_a_seiji_database_on_the_volume`, `a_later_start_refuses_an_import`, `a_refused_import_leaves_the_volume_as_it_was` | A base config with `dataDir` under the volume passes; one at `/var/lib/seiji`, the volume itself or the config's directory fails with `must be a directory under`, and one with `store` with `leave them out`; the built-in one listens on `0.0.0.0` with its data in `state/`. A left `cluster/` and `<dataDir>/rqlite` are deleted, twice is fine, and a symlink in their place stops the start and stays. A later start without `raft.db` fails (`has no Raft state`, `new, empty cluster`, and it names `--restore`); with it, the plan is the config's node id and first host, no `-join`; another `--node-id` or `--advertise` is refused, none at all takes the config's. With `--restore`, a missing or empty `<dataDir>/rqlite` gives the restore path with a single voter of the config's id and host; a directory with other files, or with `raft.db`, is refused, and without `--restore` the latter runs; another `--node-id` is still refused. An `--import` file with a `users` table on the volume is taken; one off the volume (also through a symlink), a directory, a missing file, a SQLite file without `users`, a text file and one in `<dataDir>/rqlite` are refused. A later start with `--import` is refused (`only at the first start`). On an empty volume, a first start with a missing import file, or with the control node's own id as `--import-node`, fails and writes no config; with the `import-unfinished` marker, a start without `--import` is refused and writes nothing |
| `src/updater.rs` | `reads_tool_versions`, `compares_host_requirements` | The version in `sw_vers`, `xcodebuild -version` and `axe --version` output; `>=X.Y` requirements compare numerically (`2.0.10` meets `>=2.0.4`), and another form is an error |

The tests do not wait for time to pass. They move `started_at`, `last_activity_at`, `created_at`, `ended_at` or `heartbeat_at` into the past with `env.db.exec`, a direct `UPDATE` on the store's database (the SQLite file or rqlite), then call `Pool::reap()`, `Pool::retention()` or `Pool::end_lost_nodes()` once. The exceptions are the drain test of `tests/cluster.rs`, which waits 2.2 s for two heartbeats of 1 s, the revocation in `tests/node_api.rs`, which waits for the next deny list read (200 ms), the abandoned boot of `tests/cluster.rs`, which gives the home node 300 ms to see the closed request, then polls for the lease's end, the lost-node tests of `tests/cluster.rs`, which poll up to 10 s for a fence (2 s after the last good heartbeat) and a rejoin (heartbeats of 1 or 2 s), and the long operation of `tests/e2e.rs`, a 3 s run with a 500 ms wait for it to start. The lost-node tests make a node's heartbeats fail with a trigger on `nodes` (`cut_heartbeat`) that refuses a newer `heartbeat_at` for that node only.

## The harness

`tests/common/mod.rs` holds the shared code. Each test file declares `mod common;`.

A port for a server that a test starts later (`rqlited`, a node API, an S3 server) comes from `free_port()`, never from binding port 0 and closing it. The kernel can give such a port to another caller or to an outgoing connection before the server binds it. `free_port()` takes ports from 20000–32767, below the kernel's ephemeral range, and never gives out one port twice in a test binary.

### `setup`, `setup_with` and `setup_on`

`setup(ios_capacity)` starts a server with this config, as `seiji serve` does: the store, `cluster::start` (the catalog from the config and the first heartbeat of node `local`) and the router. `setup_with(ios_capacity, extra)` overrides top-level keys with `extra`, for example `{"evidence": {"maxBytesPerUser": 600}}`. With `SEIJI_TEST_STORE=rqlite`, each setup starts its own `rqlited` and sets the `store` section to it; `env.db` is that store (`TestDb`), for statements behind the store's back (`exec`, `exec_batch`, `query_i64`). `setup_on(db, ios_capacity)` runs on a given `TestDb`, for example an `rqlited` behind `Rqlited::front`; the statements behind the store's back go to the node, not to the front.

| Key | Value |
|---|---|
| `dataDir` | `<temp dir>/data` |
| `seats` | 3 |
| `costPerDeviceHourUsd` | 1.5 |
| `capacity` | `ios`: the argument, `android`: 0 |
| `defaultQuota` | `QUOTA`: `monthlyMinutes: 60`, `maxConcurrent: 1`, `maxLeaseMinutes: 30`, `idleMinutes: 10` |
| `isolation.mode` | `shared` |
| `ios` | One model `iphone-16` (`deviceType: "iPhone-16"`, `runtime: "iOS-18"`), the default |
| `maestro.bin` | The stub `maestro` in the temp dir |
| `maxUploadBytes` | 16 |
| `maxBuildsPerUser` | 2 |

There is no `android` section. `axe`, `evidence`, `xctest` and `listen` keep their defaults, so download links are relative.

The helpers:

| Helper | Does |
|---|---|
| `add_user(env, name, quota)` | Adds a user with `Store::add_user` and returns the token |
| `client(env, token)` | A real rmcp client on `/mcp` with the bearer token |
| `call(client, tool, args)` | Calls a tool and returns the `CallToolResult` |
| `text`, `ok_json`, `any_json`, `is_err`, `has_image` | Read a result: the text blocks, the JSON of a success, the JSON of any result, the `isError` flag, an image block |
| `upload(env, token, name, body)` | `POST /v1/apps` and the JSON body |

### `start_nodes`

`start_nodes(vec![(extra, fake), …])` starts one node per entry in one process, in order. Each node gets the test config above with 2 iOS slots and `extra` over its top-level keys (for example `{"cluster": {"nodeId": "mac-b"}}`), its own `FakeDevices`, its own `Pool` and HTTP server, with `cluster.nodeApi` its node API, and with `cluster.enrollment` its enrollment endpoint (deny list and certificate files read every 200 ms). A `cluster` section without a `nodeApi` key gets one: a certificate for `127.0.0.1` from a cluster CA that `start_nodes` makes once (`node_cert`), a free loopback port, and that address as `advertise` when the section has none; `"nodeApi": null` leaves the node without. A `cluster` section without `publicUrl` gets the node's HTTP URL. All share one store: one `dataDir`, so one `seiji.db`, or with `SEIJI_TEST_STORE=rqlite` one `rqlited` (`Nodes::db`); so builds and runs are on every node's "disk", which a real cluster does not give. The storage tests show that their nodes read S3, not that disk: Seiji deletes a node's copy once the bucket has it, and checks the home node of a build or a run that is not in the bucket. The first node fills the catalog. `Nodes::nodes[i]` holds each node's `pool`, `fake`, `url`, `node_api` and `enroll` (the listeners' addresses, or `None`) and its `stop` token; `Nodes::stop(i)` stops a node as when its host dies, and `Nodes::restart(i, commit)` starts it again from its config file, with a new `FakeDevices`, as if it ran the build of `commit` (`Pool::with_commit`); `client_at(url, token)` is an MCP client of one node; `Nodes::cli(args)` runs the real `seiji` binary with the first node's config file and returns its stdout, or its stderr on failure. `control_node(dir)` gives the `extra` of a control node with a cluster CA in `dir`.

### `FakeDevices`

`FakeDevices` implements the `Devices` trait of `src/devices.rs` in memory. `Pool` uses it in place of `HostDevices`, so no `simctl`, AXe, `xcodebuild`, `emulator` or `adb` runs. It simulates a login screen: a `Sign In` button, and the text `Welcome, Ana!` after a tap on `Sign In`.

| Method | Fake behavior |
|---|---|
| `create` | Makes the lease dir, counts the call in `created`, adds the lease to `live`, returns the device id `FAKE-<lease id>` |
| `boot` | Succeeds. Fails with `runtime missing` when `fail_boot` is set. Blocks until the lease is released, then fails, when `hang_boot` is set; notifies `boot_entered` before blocking |
| `destroy` | Records the lease id in `destroyed` and removes it from `live` |
| `install` | Records `<filename>:<file contents>` in `installed`. Returns `bundle_id: "com.example.demo"`, `executable: "Demo"`, `version: "1.2.3"` |
| `screenshot` | Returns four bytes: an empty JPEG (`FF D8 FF D9`) |
| `screen` | Like `seiji-sim`: `Ready`, a `format`, a keyframe, then frames at the `fps` it is given (every odd delta has `nal_ref_idc` 0, like the encoder's second temporal layer), and a keyframe at once on request (counted in `keyframes`). With `still` set, frames only on request. On `debug true` it sends one helper log line. Logs `touch <phase> <x>,<y>` (with ` edge <edge>`), `hid key <usage> down|up`, `hid button <name> down|up`, `debug <on>` and `encode <fps> <scale> <bitrate>`. Counts each start in `streams_started` |
| `cleanup_orphans` | Does nothing |
| `runnable_models` | Every catalog model whose device type, runtime or AVD is not in `missing` |
| `host_facts` | `os: "fakeos 1.0"`, `xcode: "26.2"`, `axe: "1.0.0"`, `arch: "arm64"` |
| `ui` | A tap on the label `Missing` fails with `tap failed (elementNotFound): No accessibility element matched --label 'Missing'.`. A tap on `Sign In` sets `signed_in`. Logs `tap label=<label>`, `tap <x>,<y>` (with ` hold <seconds>` for a long press) for a tap on a point, `type <text read from the stdin file>`, `key <code>`, or the debug form of other inputs |
| `describe_ui` | An `Application` `Demo` with a `Button` `Sign In` (`AXUniqueId` `signin`, with a frame). After the sign-in, also a `StaticText` `Welcome, Ana!` |
| `save_screenshot` | Writes a valid 1×1 PNG (`PNG`), so image previews work |
| `start_capture` | Video: writes `fake mp4` to the destination. Log: writes `predicate: <predicate>` and `Demo: started` to `app.log` |
| `stop_capture` | Counts the call in `stopped_captures` |
| `device_op` | Logs `op <name> <bundle id>`, `op permissions <action> <service> <bundle id>`, `op push_notification <bundle id> <payload>`, or the debug form of other operations. `LogShow` returns `log for <predicate>` and logs nothing |
| `run_xctest` | Writes `xcodebuild.log`, `result.xcresult.zip`, `attachments/Login.png` and an `xcresult-tests.json` with one passed and one failed test. Logs `xctest only=<only_testing>`. Returns exit code 65 |
| `collect_crashes` | Writes `crashes/<executable>-2026-11-16.ips` and returns 1 |

A test asserts on `created`, `destroyed`, `installed`, `log()`, `stopped_captures` and `streams_started` to check what Seiji asked the device layer to do.

### The stub `maestro`

`setup_with` writes `MAESTRO_STUB` as a shell script named `maestro` into the temp dir and sets `maestro.bin` to it. `Maestro` in `src/maestro.rs` calls it through the real `Runner`, exactly as it calls the real CLI.

| Input | Stub behavior |
|---|---|
| Every call | Prints `ARGS: <all arguments>`, so a test can check the command line in `maestro/output.txt` |
| `hierarchy` in the arguments | Prints `{"elements":[{"txt":"Login"}]}` and exits 0 |
| A flow file (the last argument) that contains `FAILME` | Prints `Assertion is false: Login visible` and exits 1 |
| Any other flow | Prints `Flow passed` and exits 0 |

The stub writes no `commands-*.json` debug files, so a flow run in the tests has no steps.

### Shared isolation, real HTTP, real MCP

- The tests use `isolation.mode: "shared"`. Every command runs as the account that runs `cargo test`, with no `sudo`. The root helpers do not run.
- The server is the real `seiji::http::router` on a real `TcpListener`. Auth, the `Host` check, the upload route and the `/v1/runs/…` routes are the production code.
- The MCP client is the real rmcp client (`StreamableHttpClientTransport`) with the bearer token in its auth header. The tests see exactly what an agent sees: text, image blocks and `isError`.
- The evidence path is the production code: `copy_out` reads each tenant file with `cat` through the real `Runner`, `hash_tree` hashes it, `src/jpeg.rs` makes previews and `ditto` (or `zip` on Linux) builds `evidence.zip`.
- Users and tokens come from `Store::add_user` in each test. A test uses only the tokens that it made.

### Why no simulators run in CI

The tests must be fast and deterministic, and they must run on any Mac. A real device needs Xcode with a simulator runtime, AXe, Java and Maestro, or the Android SDK. One boot takes 30 to 90 seconds. `os_user` isolation also needs root, tenant accounts, the root-owned binary and the sudoers rule. So CI replaces the device layer with `FakeDevices` and the stub `maestro`, and the code that only a real host runs is checked with `seiji doctor` and the smoke test below. On Linux, CI also runs the root helpers as root (`scripts/ci-linux-root.sh`).

## What the tests do not cover

| Not covered | Checked by |
|---|---|
| `HostDevices`: `simctl`, `emulator`, `adb`, screenshots, `INSTALL_SCRIPT` and the Android install | `seiji doctor`, the smoke test |
| AXe against a real simulator: taps, typing, gestures, `describe-ui`, the JSON envelope of a real AXe version (only the argument lists and the error parser are unit-tested) | `seiji doctor` (`describe-ui`), the smoke test |
| The screen helper on a real simulator: framebuffer capture, H.264 encoding, HID input, and its framing against the daemon's parser | `seiji doctor` (`screen session`), and by hand on Xcode 27.2 with an iOS 26.5 runtime under `shared`: taps, drags, typing and paste in a browser, also through a 140 ms round trip. `sim/` has no automated tests |
| `seiji forward` against a real simulator: `RCT_jsLocation` through `simctl spawn … defaults write`, Metro and Fast Refresh through the tunnel, Expo Go's archive in `INSTALL_SCRIPT`, and the tunnel on Android | Not verified yet. The tunnel itself is tested end to end |
| AXe and `recordVideo` as a tenant account through `exec-as`. Not verified on a real host yet | `seiji doctor` with a tenant account |
| `recordVideo` stopped with SIGINT (`Runner::interrupt`) giving a playable `video.mp4`, and `log stream` | `seiji doctor` (3 s capture), the smoke test |
| `XCTEST_SCRIPT`: `xcodebuild test-without-building`, `xcresulttool`, and the exact JSON shape of `xcresulttool get test-results tests` (the parser is tolerant, and the unit test uses a hand-written shape) | The smoke test |
| `CRASHES_SCRIPT` and real `.ips` files | The smoke test, with an app that crashes |
| The root helpers (`exec-as`, `exec-drop`, `kill-as`), `tenant provision`, `os_user` isolation, `copy_out` across accounts | On Linux, `scripts/ci-linux-root.sh` in CI (helpers and provisioning, not `copy_out`). On macOS and for device work, `seiji doctor` with a tenant account |
| `seiji updater` as root: root-owned files, `/usr/bin/tar` as root, `launchctl kickstart` and `systemctl restart`, the host probes as `nobody`, a real release from GitHub | Not verified yet. `tests/updater.rs` runs the same code as the test's account |
| The real Maestro CLI, its driver ports and `maestro_steps` on real `commands-*.json` files | The smoke test |
| `release_all` (`server_shutdown`) and the lease part of `Pool::recover` (`server_restart`). The run part is tested | The smoke test (restart step) |
| A release or the reaper during a run (`cancelled`), `evidence.maxRunSeconds`, `evidence.maxRunBytes` and `dropped`, the `app.log` cut, a failure while recording the evidence (`run <run id> failed while recording its evidence: …`), a tenant file that would replace one already in the evidence, `xctest.enabled: false` | Not tested yet |
| `scroll`, `swipe`, `button`, `sleep`, `open_url`, `capture_tree`, `assert_not_visible`, `wait_for` with `gone`, `continue_on_error` | Not tested yet |
| `get_run_artifact` for large text (tail and link) and for files without preview (download JSON), `GET /v1/runs/{run_id}/report.md`, `listen.publicUrl` | Not tested yet |
| The iOS-only errors on an Android lease, `run_flow` without `maestro`, `run_flow` on Android | Not tested yet |
| The `open_url` tool, `get_logs` limits, `configure_device` with `clear_status_bar` or `clear_location` | Not tested yet |
| `list_device_models`, `cheat_sheet` (it fetches a URL), `install_app` with `url` (redirects, timeout, download limit) | Not tested yet |
| Upload without `X-Filename`, an upload stream that breaks (`upload failed: …`) | Not tested yet |
| A real S3 bucket and its policy, and the credentials from a container endpoint, the instance metadata and IAM Roles Anywhere's `aws_signing_helper` (the tests use a MinIO server with fixed keys, and the credentials chain's environment and profile paths) | The infrastructure step I5 ([cluster-plan.md](design/cluster-plan.md)) |
| A release during the boot through the MCP tools (the test calls `Pool` directly), `lease <lease id> was already released` | Not tested yet |
| `you hold N devices; pass lease_id`, `lease <lease id> is still booting`, `env` key validation, flow timeout | Not tested yet |

## Check a real host

`seiji doctor` runs the real host path for one user, end to end. It does not create a lease row, so it does not touch the user's budget.

1. Run it as the daemon account, so that the `sudo` chain is the one that `seiji serve` uses:

   ```sh
   sudo -u seiji seiji doctor alice --platform ios
   ```

2. Check Android if the host has an `android` section:

   ```sh
   sudo -u seiji seiji doctor alice --platform android
   ```

In `shared` mode, run it as your own account with `-c seiji.json`.

The command prints one line `== <step>` for each step, and stops at the first failure:

| Step | What it runs |
|---|---|
| `identity` | `/usr/bin/id` as the user's account. Under `os_user` isolation, it shows the tenant account (`seiji-alice`) |
| `maestro --version` | `maestro.bin --version`, with `maestro.javaHome` as `JAVA_HOME`. Only when the config has `maestro` |
| `axe --version` | `axe.bin --version`. iOS only |
| `seiji-sim --version` | `viewer.simBin --version`. iOS only |
| `create <platform> <model>` | Creates a device of the default model. The iOS simulator is named `seiji-doctor-<8 hex>`. The Android emulator takes the first free even console port of `android.consolePortRange` that no active lease uses |
| `boot` | Waits for the boot and prints `booted in Ns` |
| `screenshot` | Takes a screenshot and prints `N bytes of JPEG` |
| `accessibility tree (axe describe-ui)` | Reads the tree with AXe and prints `N elements`. iOS only |
| `screen session (seiji-sim: capture, H.264, HID)` | Starts the viewer's screen helper and prints the codec, the size and the first keyframe. iOS only |
| `video and log capture (3 s)` | Records the screen and streams the `SpringBoard` log for 3 seconds, stops both, and prints `video N bytes, log N bytes`. iOS only |
| `destroy` | Deletes the device and the lease dir. It runs also when an earlier device step failed |

On success, the last line is `OK: <account> can boot, capture and delete <platform> devices`.

> **Status:** Under `os_user` isolation, Seiji runs `simctl`, AXe and `recordVideo` as a tenant account that never logged in to the GUI, through `launchctl asuser`. This path is not yet verified on a real EC2 host. `seiji doctor <user>` is the check. If it fails for iOS, set `isolation.mode` to `"shared"` (see [configuration.md](configuration.md) and [security.md](security.md)). Android emulators on an EC2 Mac (Hypervisor.framework on bare metal) are not verified either; `seiji doctor <user> --platform android` is the check.

AXe uses Apple's private accessibility and HID frameworks. A new Xcode can break it until AXe ships a fix. Run `seiji doctor` after every Xcode update.

`seiji doctor` does not tap, does not run Maestro or `xcodebuild` against the device, does not install an app, and uses no driver port. The smoke test covers these. For failures, see [troubleshooting.md](troubleshooting.md).

## Manual smoke test on a real Mac

Do this after a change to host code (`src/devices.rs`, `src/ios.rs`, `src/maestro.rs`, `src/exec.rs`, `src/tenant.rs`, `src/evidence.rs`), after an Xcode or AXe update, and on a new host. You need a running `seiji serve` with `listen.publicUrl` set, a user with a token in `SEIJI_TOKEN`, an agent or the raw curl session of [mcp.md](mcp.md#raw-curl-session), a simulator build of a sample app, and its `build-for-testing` output.

### Leases and devices

1. Check the server:

   ```sh
   curl -s https://seiji.example.com/healthz
   ```

2. Call `budget_status` and `list_device_models`. Check the quota and the capacity.
3. Call `acquire_device` with `{"platform": "ios"}`. Check that `status` is `ready` and note the `lease_id`.
4. Zip a simulator `.app` of the sample app:

   ```sh
   ditto -c -k --keepParent MyApp.app MyApp.zip
   ```

5. Upload it and note the `app_id`:

   ```sh
   curl -s -H "Authorization: Bearer $SEIJI_TOKEN" -H "X-Filename: MyApp.zip" --data-binary @MyApp.zip https://seiji.example.com/v1/apps
   ```

6. Call `install_app` with the `app_id`. Check that the result has the `bundle_id`, the `executable` and the `version` of the app.
7. Call `configure_device` with `{"status_bar": {"time": "9:41"}, "appearance": "dark"}`. Check for `applied: status_bar, appearance`.
8. Call `launch_app`, then `inspect_screen`. Check that the result lists the app's elements with labels and ids, not an error.
9. Call `take_screenshot`. Check that the image shows the app with the fixed time and dark mode.

### `run_actions`

10. Call `run_actions` with `launch_app`, a `tap` and a `type` with `"secret": true` on a real field of the app, a `wait_for` on the next screen, and a `screenshot` with a name. Check:
    - [ ] `status` is `passed`, and every step is `passed`.
    - [ ] `video` is `true`, `warnings` is empty, and `dropped_files` is 0.
    - [ ] `get_run` lists `video.mp4`, `app.log` and one `steps/NNN-<kind>.png` for each step, and stores the secret text as `<redacted>`.
    - [ ] `get_run_artifact` of `app.log` shows lines of the app's process.
    - [ ] `get_run_artifact` of `steps/NNN-screenshot-<name>.png` returns the screen.
    - [ ] `video.mp4`, downloaded from its `download` link with the token, plays in QuickTime and shows the steps.
11. Call `run_actions` with a `tap` on a label that is not on screen. Check for `isError: true`, `status: "failed"`, a verdict `step 1 (tap) failed: tap failed (elementNotFound): …`, an image block, and `steps/000-tap-failure.png` and `steps/000-tap-tree.txt` in the files.
12. Make the app crash in a run (for example with a debug menu entry). Check that `crash_reports` is 1 or more and that `crashes/<executable>…ips` is in the files.

### `run_xctest`

13. Build and zip the UI tests (see [mcp.md](mcp.md#preparing-an-xctest-bundle)):

    ```sh
    xcodebuild build-for-testing -scheme MyApp -destination 'generic/platform=iOS Simulator' -derivedDataPath DD
    ditto -c -k --keepParent DD/Build/Products MyAppTests.zip
    ```

14. Upload `MyAppTests.zip` and call `run_xctest` with its `app_id`. Check:
    - [ ] The verdict is `<n> tests: <p> passed, <f> failed, <s> skipped`, with the counts that Xcode shows for the same tests.
    - [ ] The steps have one entry for each test, named `<bundle>/<suite>/<test>`, and a failed test has its failure message as `error`.
    - [ ] The files have `xctest/result.xcresult.zip`, `xctest/xcodebuild.log`, `xctest/xcresult-summary.json`, `xctest/xcresult-tests.json`, and `xctest/attachments/…` when the tests add attachments.
    - [ ] `xctest/result.xcresult.zip`, unzipped, opens in Xcode.
15. Call `run_xctest` with `only_testing` of one test class. Check that only its tests appear in the steps.

### `export_evidence` and `evidence.zip`

16. Call `export_evidence` with the `run_id` of step 11. Check:
    - [ ] The heading starts with ❌ and the verdict is the one of the run.
    - [ ] The step table has one row for each step.
    - [ ] The `Files:` links (`video.mp4`, `app.log`, `steps/000-tap-failure.png`) are absolute URLs on `listen.publicUrl`, and open with the token.
    - [ ] The manifest SHA-256 matches `manifest_sha256` of the run result.
17. Download `evidence.zip` and check it:

    ```sh
    curl -s -H "Authorization: Bearer $SEIJI_TOKEN" -o evidence.zip https://seiji.example.com/v1/runs/<run id>/evidence.zip
    unzip -q evidence.zip
    shasum -a 256 <run id>/manifest.json
    ```

    - [ ] The zip has one top folder `<run id>/` with `manifest.json` and every file the manifest lists.
    - [ ] The SHA-256 of `manifest.json` matches `manifest_sha256`.
    - [ ] The SHA-256 of each file matches its entry in `files`.
18. Download the same `evidence.zip` with the token of another user. Check for `404`.

### Concurrency, release and restart

19. If `maxConcurrent` and `capacity.ios` allow it, acquire a second iOS device and run `run_actions` on both leases at the same time. Both must pass. If the host has Maestro, also run a `run_flow` on both. This checks the separate driver ports.
20. Start a long `run_actions` (for example a `sleep` of 60) and call `release_device` during it. Check that the run ends as `cancelled` and that `get_run` still returns its files.
21. Call `release_device` for each lease. Check that the result is `released <lease id>`.
22. Check the ledger:

    ```sh
    sudo -u seiji seiji usage
    ```

    The user's `used min` must have grown by about the length of the leases, and `leases` by their number.

23. Check that no Seiji simulator is left. In `shared` mode:

    ```sh
    xcrun simctl list devices | grep seiji-
    ```

    Under `os_user` isolation the simulators are in the tenant account's device set. Read the daemon log for `lease released` instead.

24. Restart the service during a lease and a run, then call `budget_status`. The lease must be gone from `active_leases`. A graceful stop ends it as `server_shutdown`. After a crash, the next start ends it as `server_restart`. The run that was `running` is listed by `list_runs` as `error` with the verdict `server restarted during the run`, and `get_run` returns its manifest with the warning `the server restarted during the run; only files written before that are kept`.

For Android, repeat steps 3 to 6, 8, 9 and a `run_flow` with `{"platform": "android"}` and an `.apk`. The other tools return `<name> supports iOS simulators only for now` on Android.

## Rules for new tests

These rules are also in [AGENTS.md](../AGENTS.md).

- **Test what a consumer sees.** Check a tool result, an `isError` flag, an HTTP status, a row in the ledger, a file in the evidence, or a device that was or was not destroyed. Do not test private wiring, log text or source text.
- **Be deterministic.** Do not sleep and do not depend on test order. Move timestamps in SQLite and call `Pool::reap()` once, as the existing tests do.
- **Use no network, no simulator, no Xcode, no AXe.** Use `FakeDevices` and the stub `maestro`. Add a behavior to the fake or the stub only when a test needs it.
- **A bug fix starts with a failing test.** Write the test, see it fail, then fix the code.
- **Host-only code is checked on a Mac.** For a change to `HostDevices`, `src/ios.rs` scripts or the root helpers, run `seiji doctor` and the smoke test, and put the output in the pull request.
- Before you finish, run `cargo test`, `cargo clippy --all-targets -- -D warnings` and `cargo fmt --check`.
