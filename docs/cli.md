# `seiji` (command line)

`seiji` is one binary. It runs the MCP server, manages users, prints usage, creates tenant accounts, checks the host, copies a host's database into rqlite, verifies a release manifest, installs signed releases as root (`seiji updater`), and holds the root helpers that the daemon reaches through sudo. On a developer's Mac, the same binary is the client that signs in to a server for the Tern plugin (`seiji login`, `seiji logout`, `seiji token print`), keeps itself and the plugin at the server's commit (`seiji update`) and opens a tunnel to your dev server (`seiji forward`). This document lists every command and flag, the account that must run each one, and what each prints. [install.md](install.md) shows the commands in order on a new host. [configuration.md](configuration.md) is the reference of the config file they read.

## Contents

- [Conventions](#conventions)
- [Which account runs what](#which-account-runs-what)
- [`seiji serve`](#seiji-serve)
- [`seiji user`](#seiji-user)
- [`seiji usage`](#seiji-usage)
- [`seiji cluster`](#seiji-cluster)
- [Remote mode](#remote-mode)
- [`seiji tenant provision`](#seiji-tenant-provision)
- [`seiji doctor`](#seiji-doctor)
- [`seiji node join` and `seiji node leave`](#seiji-node-join-and-seiji-node-leave)
- [`seiji cluster import`](#seiji-cluster-import)
- [`seiji login`](#seiji-login)
- [`seiji logout`](#seiji-logout)
- [`seiji token print`](#seiji-token-print)
- [`seiji update`](#seiji-update)
- [`seiji forward`](#seiji-forward)
- [`seiji release`](#seiji-release)
- [`seiji updater`](#seiji-updater)
- [Exit codes and errors](#exit-codes-and-errors)
- [Root helpers (internal)](#root-helpers-internal)

## Conventions

- `--config PATH` (`-c PATH`) selects the config file. It is a global flag, so it may come before or after the subcommand: `seiji user add alice -c /path/seiji.json` and `seiji user -c /path/seiji.json add alice` are the same. The default is `/usr/local/etc/seiji/seiji.json`, or `$SEIJI_CONFIG` when it is set. `sudo` drops `SEIJI_CONFIG`, so pass `-c` with `sudo` when the file is somewhere else.
- The root helpers (`exec-as`, `exec-drop`, `kill-as`) take no `--config` and never read the config. The client commands (`login`, `logout`, `token print`, `update`, `forward`) and `seiji release` do not read it either. `seiji updater` reads only its own [`updater.json`](configuration.md#the-updater-config); its `--config` names that file and has no `-c` and no `SEIJI_CONFIG`.
- `--remote` makes `seiji user …`, `seiji usage` and `seiji cluster nodes|drain|undrain|models|token|approve|remove|update|backup` call the server's admin API instead of opening the store; they then read no config. See [Remote mode](#remote-mode).
- User names have 1 to 32 characters of `[a-z0-9-]`. Other names fail with `user names must be 1-32 chars of [a-z0-9-]`.
- `seiji --help` and `seiji <command> --help` print the usage. `seiji --version` prints `seiji <version> (<commit>)`: the first 10 characters of the git commit the binary is built from. Outside a git checkout the build takes the commit from the `SEIJI_COMMIT` environment variable (the [container image](install.md#container-image) build sets it); without it, `seiji --version` prints `seiji <version>`.

## Which account runs what

| Command | Run it as | Why |
|---|---|---|
| `seiji serve` | daemon account `seiji` (launchd `UserName`) | It owns the data directory and is the only account sudoers lets run the root helpers. |
| `seiji user …`, `seiji usage`, the other `seiji cluster …` commands | daemon account: `sudo -u seiji seiji …` | They open the store for writing: `seiji.db` (WAL mode, table creation) with umask `077`, or rqlite with the daemon's TLS files. Run as another account, they fail on file permissions, or create files the daemon cannot read or write. |
| `seiji cluster import` | daemon account: `sudo -u seiji seiji cluster import …` | It reads the host's `seiji.db` and talks to rqlite with the daemon's TLS files. |
| `seiji doctor` | daemon account: `sudo -u seiji seiji doctor …` | It uses the same data directory, runner and sudo chain as the daemon; `--cluster` uses its store and its node certificate. |
| `seiji tenant provision` | root: `sudo seiji tenant provision …` | It creates tenant accounts and the tenant group, on macOS and Linux. |
| `seiji cluster init`, `seiji node join`, `seiji node leave` | root: `sudo seiji …`; not in sudoers | They write the node's files, install and remove the services and create tenant accounts. What needs the store runs as the daemon account, in a `seiji` child process. See [security.md](security.md#the-root-commands-of-a-node). |
| `seiji updater` | root, started by launchd (`dev.seiji.updater`) or systemd (`seiji-updater.timer`); not in sudoers | It replaces `/usr/local/bin/seiji`, which only root may write. See [`seiji updater`](#seiji-updater). |
| `seiji exec-as`, `seiji exec-drop`, `seiji kill-as` | root, reached only by the daemon through sudo | Internal. See [Root helpers](#root-helpers-internal). |
| `seiji login`, `seiji logout`, `seiji token print`, `seiji update`, `seiji forward`, and `seiji user …`, `seiji usage` and `seiji cluster nodes`, `drain`, `undrain`, `models`, `token`, `approve`, `remove`, `update` and `backup` with `--remote` | yourself, on a developer's Mac, not on the server | Client commands. They use your login keychain and your `~/Library/Application Support/seiji/`. On Linux there is no keychain: `seiji login` refuses, and the other commands need `SEIJI_URL` and `SEIJI_TOKEN`. |
| `seiji --help`, `seiji --version` | any account | They read nothing. |
| `seiji release …` | any account | It reads only the files you name. |

The examples below use `sudo -u seiji` as on a host. In local development (shared mode) you run everything as yourself ([install.md](install.md#15-local-development-shared-mode)).

## `seiji serve`

```sh
seiji serve [-c PATH]
```

Runs the MCP server. In order, it:

1. Loads the config and opens `<dataDir>/seiji.db`.
2. Sets `<dataDir>` and `<dataDir>/run` to mode `0711` and `<dataDir>/run/pids` to mode `1733`.
3. Recovers this node: closes every run of this node's leases still recorded as `running` with the status `error`, the verdict `server restarted during the run` and a manifest that lists the files written before the restart, whose bytes count against the user's evidence quota. Then it ends every lease of this node still recorded as active with the end reason `server_restart`, billed up to its last written activity (not the downtime; see [concepts.md](concepts.md#leases)), and deletes its device: `simctl shutdown` and `simctl delete` for a simulator, `adb -s emulator-<port> emu kill` for an emulator, run as the lease's account. Then it deletes every simulator named `seiji-*` in each user's device set (one pass for all users in shared mode), which covers a crash between `simctl create` and the database write. See [troubleshooting.md](troubleshooting.md#leftover-devices-after-a-crash).
4. Joins the cluster as its node (`cluster.nodeId`, or `local` without a `cluster` section): puts the config's `ios.models` and `android.models` into the model catalog (on a single host at every start; in a cluster only into an empty catalog, see [concepts.md](concepts.md#the-model-catalog)), asks the host which catalog models it runs (`xcrun simctl list -j devicetypes` and `runtimes`, run as the daemon account; for Android the AVD under `android.avdHome`, and `/dev/kvm` on Linux), reads the host facts (`sw_vers` or `/etc/os-release`, `xcodebuild -version`, `axe --version`), and writes the node's first heartbeat. Then it writes the heartbeat every `cluster.heartbeatSeconds` (5 s by default) and reads the catalog again each time. See [architecture.md](architecture.md#nodes-and-the-heartbeat). With `cluster.nodeApi` it starts the node API (`node API listening on https://<addr>/node/v1/`) and checks every hour whether the node's certificate expires within 10 days, and then renews it ([security.md](security.md#joining-a-cluster)); with `cluster.enrollment` it also starts the enrollment endpoint (`enrollment endpoint listening on https://<addr>/node/v1/enroll`).
5. Starts the reaper (every 15 s). It releases leases, deletes builds older than `appRetentionHours`, and deletes runs that ended more than `evidence.retentionHours` ago (in a cluster once an hour, and only those on this node's disk). In a cluster it also starts the lost-node job and the sweep of devices whose lease another node ended (every 15 s), and the heartbeat fences the node when none of its heartbeats reached the store for `cluster.workerLostSeconds − cluster.heartbeatSeconds` ([concepts.md](concepts.md#lost-nodes)).
6. Binds `listen.host:listen.port` and logs `seiji listening on http://<host>:<port>/mcp`.

Routes: `/mcp` (Streamable HTTP MCP, bearer token), `POST /v1/apps` (build upload, bearer token), `DELETE /v1/apps/{app_id}` (deletes one of the token's own builds, bearer token), `GET /v1/runs/{run_id}/files/{*path}`, `GET /v1/runs/{run_id}/evidence.zip` and `GET /v1/runs/{run_id}/report.md` (run evidence, bearer token, only the token's own runs), `GET /v1/me`, the admin endpoints under `/v1/admin/` (bearer token, admin users only; the [remote mode](#remote-mode) calls them), `POST /v1/leases/{lease_id}/viewer`, `GET /v1/leases/{lease_id}/screenshot.jpg` and the `seiji forward` WebSocket `GET /v1/leases/{lease_id}/forward` (bearer token, only the token's own leases), the viewer routes under `/view/` (viewer session cookie), and `GET /healthz` (no token, answers `ok`). [mcp.md](mcp.md) documents them.

On `SIGTERM` or `SIGINT` it stops the reaper and new MCP requests, logs `shutting down: releasing devices`, and releases every lease of this node at once with `server_shutdown`. Releasing cancels running runs, which end with the status `cancelled` and keep their evidence, so open requests end quickly; then it waits for them and exits 0. The launchd plist gives it 120 s (`ExitTimeOut`) for this. If launchd kills the process first, the next start ends the leases with `server_restart` and marks the runs `error`.

## `seiji user`

```sh
seiji user [-c PATH | --remote] <add|list|set|disable|enable|rotate-token|remove> ...
```

| Command | What it does |
|---|---|
| `seiji user add <name> [quota flags]` | Adds a user and prints its token once. Each omitted quota flag takes its value from `defaultQuota`. Fails when all seats are taken. Under `os_user` the tenant account `<userPrefix><name>` must exist, be in `seiji-tenants` and not be an admin; otherwise it fails with ``run `sudo seiji tenant provision <name>` first`` and the cause. |
| `seiji user list` | Prints every user with its tenant account, quota and status, and the seat count. |
| `seiji user set <name> [quota flags]` | Changes the given quota fields and keeps the others. Applies at once: admission and the reaper read the database each time. |
| `seiji user disable <name>` | Blocks the user. Its token gets `401` at once, and the reaper releases its devices with `user_disabled` within 15 s. |
| `seiji user enable <name>` | Unblocks the user. |
| `seiji user rotate-token <name>` | Prints a new token once. The old token stops working at once. |
| `seiji user remove <name>` | Deletes the user, its lease history (its usage), its builds (rows and `<dataDir>/apps/<user id>`) and its runs (rows and `<dataDir>/runs/<user id>`). Refuses while the user holds devices: disable the user first and wait. The tenant account and its home stay. |

Quota flags, for `add` and `set`:

| Flag | Config key | Rule |
|---|---|---|
| `--monthly-minutes N` | `monthlyMinutes` | At least 0. `0` blocks every acquire unless `--monthly-unlimited true`. |
| `--monthly-unlimited BOOL` | `monthlyUnlimited` | `true` or `false`. When omitted, preserves the current value. |
| `--max-concurrent N` | `maxConcurrent` | At least 1. |
| `--max-lease-minutes N` | `maxLeaseMinutes` | At least 1. |
| `--idle-minutes N` | `idleMinutes` | At least 1. |
| `--max-builds N\|default` | `maxBuilds` | At least 1. `default` removes the user's own limit, so the user follows `maxBuildsPerUser`. A new user without the flag gets `defaultQuota.maxBuilds`, or follows `maxBuildsPerUser` when that is not set. |

A value that breaks a rule fails with `quotas must be positive (monthly-minutes may be 0)`. A name that does not exist fails with `no user "<name>"`. Omitting a flag preserves the user's current value, so `seiji user set alice --max-lease-minutes 60` changes only the lease limit and keeps the budget, concurrency, build limit and unlimited state.

Give a service user, one account that many agents share, a higher build limit than a person, so that the builds of all its agents fit: `seiji user set ci --max-builds 50`.

Output of `add`:

```text
user alice added
token (shown once): sj_rOp-22QxFnp6KMfO59XAHMnR2cLp01NIlueqyY83nac
```

Tokens start with `sj_`. Seiji stores only their SHA-256 hash, so a lost token cannot be shown again: rotate it.

Output of `list` (`os account` is `-` in shared mode; `builds` is the build limit in effect, the user's own or `maxBuildsPerUser`):

```text
name             os account               min/mo  conc lease-min   idle builds  status
alice            seiji-alice                1200     2        60     15     10  active
bob              seiji-bob             unlimited     1        60     15     50  disabled
seats: 2/10
```

Output of the other commands:

| Command | Output |
|---|---|
| `set` | `updated <name>` |
| `disable` | `disabled <name>; held devices are released within 15s` |
| `enable` | `enabled <name>` |
| `rotate-token` | `new token for <name> (shown once): sj_...` |
| `remove` | `removed <name> (its tenant account, if any, is left in place)` |

## `seiji usage`

```sh
seiji usage [-c PATH | --remote] [--month YYYY-MM]
```

Prints the device-minutes of every user for one UTC calendar month, the current month by default. Usage counts every billed lease that overlaps the month, clipped to the month; an active lease counts up to now. Leases that ended with `boot_failed` are not billed. `est. USD` needs `costPerDeviceHourUsd`; without it the column shows `-`. A bad month fails with `month must be YYYY-MM`.

```text
month 2026-11
user               used min    quota  used%  leases  est. USD
alice                 312.0     1200    26%      14  3.90
bob                  2952.0     3000    98%      61  36.90
total                3264.0                          40.80
```

`leases` counts the billed leases that overlap the month. A removed user disappears from every month, because `seiji user remove` deletes the history.

## `seiji cluster`

The nodes, the model catalog and the rollouts of releases, read from and written to the store that the config's [`store`](configuration.md#store) section names (by default `<dataDir>/seiji.db`). On a single host the only node is `local`. Moving a single host's database into rqlite is [`seiji cluster import`](#seiji-cluster-import). `seiji cluster ca init` reads no config.

### `seiji cluster nodes`

```sh
seiji cluster nodes [-c PATH | --remote]
```

One line per node that has written a heartbeat: its id, role, state, devices in use / capacity per platform (`-` when it runs none), the first 12 characters of its commit, the age of its last heartbeat by the database clock, and the catalog models it offers.

```text
id               role     state         ios android commit       heartbeat  models
mac-a            device   active        1/8       - 5d7c89d0f1a2        2s ago  ipad-pro-13,iphone-17-pro
linux-a          device   draining        -     0/4 5d7c89d0f1a2        3s ago  pixel-9
```

### `seiji cluster status`

```sh
seiji cluster status [-c PATH]
```

The store, its schema version, the nodes by state with how many have a heartbeat within `cluster.workerLostSeconds`, the catalog by platform, and the newest [rollout](#seiji-cluster-update) (`-` without one). With `store.kind` `"rqlite"` it also asks rqlite (`/nodes`) for the Raft leader, the voters and the non-voting replicas, each with its Raft address; a node that the asked `rqlited` cannot reach is marked `(unreachable)`.

```text
store           sqlite /usr/local/var/seiji/seiji.db
schema version  8
nodes           2: 1 active, 1 draining, 0 lost, 0 pending, 0 removed; 2 with a heartbeat in the last 60s
models          3: 2 ios, 1 android
rollout         -
```

```text
store           rqlite https://127.0.0.1:4001
raft leader     control-1
raft voters     control-1 control-1.example.internal:4002, mac-a mac-a.example.internal:4002, linux-a linux-a.example.internal:4002 (unreachable)
raft replicas   -
schema version  8
nodes           3: 2 active, 0 draining, 1 lost, 0 pending, 0 removed; 2 with a heartbeat in the last 60s
models          3: 2 ios, 1 android
rollout         1.8.0 running, mac-a drains (2 of 3)
```

### `seiji cluster drain` and `undrain`

```sh
seiji cluster drain [-c PATH | --remote] <node>
seiji cluster undrain [-c PATH | --remote] <node>
```

`drain` sets the node's state to `draining`: its admission refuses new leases with `this host (node "<node>") is draining and takes no new leases; try again later`, and its leases run to their end. The node's heartbeats keep the state. `undrain` sets it back to `active`. An unknown node fails with `no node "<node>"; see seiji cluster nodes`. A `pending` or `removed` node is neither drained nor undrained (`node <node> is pending; only an active or draining node drains and undrains`): approve a pending node with [`seiji cluster approve`](#seiji-cluster-approve).

### `seiji cluster token`

```sh
seiji cluster token create [-c PATH | --remote] [--role device|control] [--replica] [--labels NAME=VALUE,…] [--ttl 1h] [--uses 1] [--approve]
seiji cluster token list [-c PATH | --remote]
seiji cluster token revoke [-c PATH | --remote] <id | token>
```

A join token lets a new host join the cluster with `seiji node join` ([security.md](security.md#joining-a-cluster)). `create` makes one and prints it once, after the join command to run on the new host. The command reads the token from stdin (`--token -`), so it is never on a command line: paste it when the command asks. The store keeps only the SHA-256 of its secret.

| Flag | Default | Meaning |
|---|---|---|
| `--role` | `device` | What the node does: `device` runs devices, `control` runs none. |
| `--replica` | off | The node joins Raft as a read-only replica; without it, as a voter. |
| `--labels` | none | The node's labels, `name=value`, comma-separated or repeated. |
| `--ttl` | `1h` | How long the token works: a number with `s`, `m`, `h` or `d`, from 60 s to 30 days. |
| `--uses` | `1` | How many hosts may join with it, 1 to 100. |
| `--approve` | off | The node joins `pending` and takes no lease until [`seiji cluster approve`](#seiji-cluster-approve). |

```text
join token 3f9c0a1b2c4d: role device, voter, labels site=lab, 1 use(s), expires 2026-12-15 11:00 UTC
run this on the new host, and paste the token when it asks:
  sudo seiji node join https://control-1.example.internal:4782 --control control-1 --ca sha256:9d1e… --token -
token (shown once): sjn_3f9c0a1b2c4d_…
```

The URL is the [enrollment endpoint](configuration.md#cluster) of the node that makes the token (`cluster.enrollment.url`, or the first `cluster.advertise` host with the port of `cluster.enrollment.listen`). `--control` is that node's id, which the server's certificate must name, and `--ca` is the SHA-256 of the cluster's root CA certificate (`cluster.nodeApi.caFile`): the new host pins both before it sends the token. A node without `cluster.enrollment` refuses with `this node does not enroll nodes: run it on a control node with cluster.enrollment`.

`list` shows every token, used up and expired ones too, without secrets: id, role, voter or replica, uses left, whether approval is needed, expiry (`expired` once past), who made it (the admin's user name with `--remote`, `local` otherwise) and labels. `revoke` deletes a token by its id or by the whole token; nodes that joined with it stay.

### `seiji cluster approve`

```sh
seiji cluster approve [-c PATH | --remote] <node>
```

Sets a `pending` node to `active`: a node that joined with a token made with `--approve` takes leases from then on. Any other state fails with `node <node> is <state>, not pending`.

### `seiji cluster remove`

```sh
seiji cluster remove [-c PATH | --remote] <node>
```

Removes a node from the cluster, in this order:

1. With `store.kind` `"rqlite"`, it refuses when the node is the store's last Raft voter (`node <node> is the store's last Raft voter; removing it would lose the store`). The node's Raft node is the `rqlited` whose node id is the Seiji node id.
2. While the node holds active leases, it drains the node instead and refuses: `node <node> holds <n> lease(s); it is draining now: run seiji cluster remove <node> again when they end`.
3. In one store request: the node's state becomes `removed`, and every certificate the cluster issued to it (at enrollment and at each renewal) goes on the deny list. Every node refuses those certificates at the next handshake, within 5 s.
4. With rqlite, it removes the node from the Raft cluster (`DELETE /remove` on rqlite). When that fails, run the command again: the steps before do not change twice.

```text
node mac-b removed: 2 certificate(s) revoked; every node refuses them within 5s; it left the Raft cluster
```

A removed node takes no lease, renews no certificate and keeps its row in `seiji cluster nodes`. Its id is free again for a new `seiji node join`.

### `seiji cluster models`

```sh
seiji cluster models [-c PATH | --remote]
seiji cluster models set [-c PATH | --remote] <name> --platform ios --device-type <type> --runtime <runtime>
seiji cluster models set [-c PATH | --remote] <name> --platform android --avd <avd>
seiji cluster models remove [-c PATH | --remote] <name>
```

Without a subcommand, lists the [model catalog](concepts.md#the-model-catalog): name, platform, and the device type and runtime or the AVD. `set` adds a model or replaces the one of that name; an iOS model takes `--device-type` and `--runtime` (identifiers or names as `xcrun simctl list` prints them), an Android model takes `--avd`. Model names have 1 to 64 characters of `[a-z0-9._-]`. `remove` deletes a model; leases of that model run to their end. Each node reads the catalog at its next heartbeat and offers the models its host runs. On a single host (no `cluster` section) the config's `ios.models` and `android.models` win at the next start of `seiji serve`: a model they list is written back as the config says, so edit the config for those, and use `set` and `remove` for the others.

### `seiji cluster ca init`

```sh
seiji cluster ca init --dir <dir>
```

Makes a new [cluster CA](security.md#the-cluster-ca-and-the-node-api) in `<dir>`, which it creates with mode `700` when it is missing. It writes six PEM files, the keys with mode `600` and the certificates with mode `644`:

| File | What it is |
|---|---|
| `root-ca.pem` | The root CA: ECDSA P-256, valid 10 years, path length 1. Every node trusts it (`cluster.nodeApi.caFile`). |
| `root-ca-key.pem` | The root CA's key. It only signs a new enrollment CA: move it off the host and keep it offline. |
| `enrollment-ca.pem` | The enrollment CA, signed by the root: valid 2 years, path length 0. It goes into every node's certificate chain. |
| `enrollment-ca-key.pem` | The enrollment CA's key: it signs node certificates, on the node that enrolls the others. |
| `store-ca.pem` | The [store CA](security.md#the-store-ca): a root of its own, valid 10 years, path length 0. `rqlited` and the store's client trust only it (`store.caFile`). |
| `store-ca-key.pem` | The store CA's key: it signs the 7-day store certificates of admitted nodes, next to the enrollment CA's key. |

It refuses to start when any of the six files exists, with `<path> exists; seiji cluster ca init never overwrites a CA`, and writes nothing then. Every file is created only if it does not exist, so two runs at once cannot overwrite each other either.

```text
root CA        /usr/local/etc/seiji/cluster-ca/root-ca.pem
root CA key    /usr/local/etc/seiji/cluster-ca/root-ca-key.pem
enrollment CA  /usr/local/etc/seiji/cluster-ca/enrollment-ca.pem
enrollment key /usr/local/etc/seiji/cluster-ca/enrollment-ca-key.pem
store CA       /usr/local/etc/seiji/cluster-ca/store-ca.pem
store CA key   /usr/local/etc/seiji/cluster-ca/store-ca-key.pem

Move the root CA key off this host and keep it offline: it signs only a new enrollment CA.
Every node trusts /usr/local/etc/seiji/cluster-ca/root-ca.pem; the enrollment CA signs node certificates.
rqlited trusts only /usr/local/etc/seiji/cluster-ca/store-ca.pem: it signs the store certificates of admitted nodes.
```

Node certificates come from the enrollment CA. A joining host makes its key pair and a certificate request, and the control node's [enrollment endpoint](security.md#joining-a-cluster) signs it for 30 days; every node renews its certificate 10 days before it expires.

### `seiji cluster update`

```sh
seiji cluster update status [-c PATH | --remote]
seiji cluster update approve|pause|resume|abort [-c PATH | --remote] <version>
```

A new release reaches the nodes of a cluster one at a time, canaries first, without ending a lease: its [rollout](concepts.md#rollouts). `status` lists every rollout, the newest first: its version, state, whose turn it is and the reason of a pause, the release's commit, the order of the nodes with the canaries marked, and when its state or turn last changed.

```text
1.8.0 paused, next: mac-a (1 of 3): node mac-a restarted on commit 5d7c89d0f1 after its update to 1.8.0 (commit 0a1b2c3d4e): its updater put the previous version back, or the release did not start (commit 0a1b2c3d4e)
  order  mac-a (canary), mac-b, linux-a
  since  42s ago
```

The turn shows as `next: <node>`, `<node> drains`, `<node> restarts`, `<node> is healthy` (it waits out `healthSeconds`, and a canary its soak time) or, when it is done, `every node`.

| Command | From | To |
|---|---|---|
| `approve <version>` | `waiting_approval` (`cluster.updates.mode` `approve`) | `running`: the first node takes its turn when its updater asks next |
| `pause <version>` | `running` | `paused`: no node takes a new turn. A node that drains for its turn takes leases again; a restart under way goes on. |
| `resume <version>` | `paused` | `running`: the node at the rollout's place takes its turn again. A node whose update failed skips the release until its failed marker is deleted (see [`seiji updater`](#seiji-updater)): delete it first. |
| `abort <version>` | `waiting_approval`, `running` or `paused` | `aborted`: no node updates to the release any more. Nodes that run it already keep it. |

A rollout in another state fails with `the rollout of <version> is <state>; <command> takes a rollout that is <states>`; an unknown version with `no rollout of "<version>"; see seiji cluster update status`. `pause` and `abort` record who asked (`paused by <admin>`, `local` on the store's host).

### `seiji cluster backup`

```sh
seiji cluster backup now [-c PATH | --remote]
seiji cluster backup list [-c PATH | --remote]
```

Backups of the store go into the bucket of [`storage`](configuration.md#storage). Every node with `storage` and [`backup.enabled`](configuration.md#backup) runs the hourly backup, and one node per hour takes it ([architecture.md](architecture.md#backups-of-the-store)). These commands need no running node on the store's host.

`now` takes a backup at once, whatever the hour. On the store's host, with the config's `storage` section and the daemon account's AWS credentials, it returns once the backup is uploaded, and prints the key, the size and the SHA-256, and how many backups older than `backup.keepDays` it deleted. A config without `storage` fails with ``this node has no storage section: backups go into the bucket of `storage` ``.

```text
backed up the store to seiji/backups/2026/12/15/093012-mac-a-0f3a9c1e.sqlite.gz: 48211 bytes, sha256 3b7e…
```

With `--remote`, the node that answers claims the backup and returns its key at once; it writes and uploads it on its own task, so no client timeout and no dropped connection stops it midway. `list` shows when it is `done`, or why it `failed`.

```text
node mac-a is backing up the store to seiji/backups/2026/12/15/093012-mac-a-0f3a9c1e.sqlite.gz; `seiji cluster backup list --remote` shows when it is done
```

The key of a backup on request ends in the first characters of its claim, so two in the same second on one node do not share a key.

`list` prints every backup the store knows, the newest first: when it was claimed, the node, its state, its size and SHA-256, and its key; a failed one has its error on the next line. The states are `done`, `failed`, `taking` (claimed in the last 30 minutes) and `unfinished` (its node stopped midway; in a store restored from a backup, that backup's own claim shows so too).

```text
taken                 node             state           bytes  sha256                                                            key
2026-12-15 09:00 UTC  mac-a            done            48211  3b7e…                                                             seiji/backups/2026/12/15/09-mac-a.sqlite.gz
2026-12-15 08:00 UTC  control-1        failed              -  -                                                                 seiji/backups/2026/12/15/08-control-1.sqlite.gz
  storage answered 403 Forbidden (AccessDenied) to writing seiji/backups/2026/12/15/08-control-1.sqlite.gz
kept 30 days (backup.keepDays)
```

### `seiji cluster restore`

```sh
sudo -u seiji seiji cluster restore [-c PATH] <backup> --into <url | path> [--sha256 <hex>]
```

Loads a backup into an empty store: the way back after the store is lost ([install.md](install.md#restore-the-store-from-a-backup) has the runbook). Run it as the daemon account, with every node stopped.

- `<backup>` is a file on this host when there is one (a backup copied out of the bucket), else a key in the bucket of the config's `storage`, as `seiji cluster backup list` shows it.
- `--into` is the empty store: an rqlite URL (`http://` or `https://`, reached with the TLS files of the config's `store` section), or the path of a new SQLite file. It refuses an rqlite that holds any table or index (`rqlite at <url> is not empty: it holds <n> tables and indexes; restore only into an empty rqlite`), an `rqlited` without `-fk`, and a path that exists, or that has a `-wal`, `-shm` or `-journal` file beside it, which SQLite would replay into the restored file (`<file> exists; restore only into a new SQLite file, with no -wal, -shm or -journal file beside it`).
- The backup's SHA-256 must be `--sha256`, else the one in `<backup>.sha256` beside it (the node writes it next to every backup). Without either it fails with `no checksum for <backup>: give --sha256, or keep <backup>.sha256 beside it`; a file that does not match with `<backup> does not match its checksum: its SHA-256 is <hex>, the checksum says <hex>`. The checksum finds a damaged file, not a forged one: whoever can write the bucket can write both.
- It refuses a file that is not a whole Seiji database, and one with a newer schema than this `seiji` knows. A new SQLite file takes only a single host's backup: a cluster's backup names nodes other than `local`, whose leases a single host would never end, and is refused (`the backup is a cluster's (nodes <ids>): restore it into an empty rqlite; …`). Then it loads the file (`/db/load`, streamed from the file for up to 10 minutes, or a new SQLite file), and applies the migrations it lacks.

The download and the decompressed database go into a new directory in `$TMPDIR`, deleted after.

Every row is as the backup has it. It prints what it restored and what is left to do:

```text
restored seiji/backups/2026/12/15/09-mac-a.sqlite.gz (sha256 3b7e…) into rqlite at https://127.0.0.1:4001
schema version 10, 12 users, 3 leases active at the backup
nodes: control-1 (active), mac-a (active), linux-a (draining)

The store is as it was when the backup was taken; everything written later is gone. Next:
1. Point the store section of every node at this store, then start the nodes.
2. The 3 leases active at the backup end at their node's first start (server_restart), …
…
```

`--remote` does not take it.

### `seiji cluster store-cert`

```sh
sudo -u seiji seiji cluster store-cert [-c PATH] <node> (--csr <file> | --key <file>) [--days N] [--advertise <host:port>]… [--out <file>]
```

Signs a [store certificate](security.md#the-store-ca) for `<node>` with this node's store CA (`cluster.enrollment.storeCaCertFile` and `storeCaKeyFile`), without the store and without checking the node's state: the way out of a cluster whose store certificates all expired ([troubleshooting.md](troubleshooting.md#every-store-certificate-expired)). Run it as the daemon account on the node that holds the store CA. Only an admin who may let a node into the store should run it.

- `--csr` takes the node's certificate request for its store key, made on that node: `openssl req -new -key /usr/local/etc/seiji/cluster/store-key.pem -subj /CN=<node> -out <node>.csr`. `--key` takes a store key on this host (this node's own `store-key.pem`). The key never needs to leave its node.
- `--days` (default 7, at most 30) is how long it lasts.
- The certificate names the node id and the hosts of `--advertise`; without it, the node's addresses in `admitted.json` (the nodes as this node last read them). It fails with `<file> does not know node "<node>": give --advertise` otherwise.
- It prints the chain (the certificate, then the store CA) on stdout, or writes it to `--out` with mode `644` through a new file and a rename. Put it in the node's `store.certFile`; `rqlited` and the daemon take it without a restart.

`--remote` does not take it.

### `seiji cluster init`

```sh
sudo seiji cluster init [-c PATH] --role control|device [--node-id <id>] [--network auto|tailscale|mesh|lan] [--advertise <host:port>]… [--labels <name=value>,…] [--admin <name>] [--rqlited <path>]
```

Starts a cluster on this host, as its first node. Run it as root. The daemon account `seiji` and the data directory must exist (install.md steps 4 and 5), and the config's directory must be root's alone. A `device` node needs its `seiji.json` with the `ios` or `android` section; a `control` node without a `seiji.json` gets a new one (no platforms, `shared` isolation, the example's limits). In order:

1. Picks the node id (`--node-id`, else the first label of the host name) and the addresses: `--advertise` (repeat it for more), else what `--network` finds (see [`seiji node join`](#seiji-node-join-and-seiji-node-leave)), with port 4781. It refuses an address this host cannot listen on now.
2. Makes the cluster CA in `<config dir>/ca/`, root's alone, as [`seiji cluster ca init`](#seiji-cluster-ca-init) does. The root CA's key stays there: move it off the host.
3. Makes this node's key and certificate, a store key and a store certificate (7 days), and writes them, the root CA, the enrollment CA and the store CA (their keys moved out of `ca/`) into `<config dir>/cluster/`, which it then gives to the daemon account (mode `700`; keys `600`).
4. Installs and starts `rqlited` as a service, as the daemon account: the only voter of a new Raft cluster, node id = the node id, mutual TLS with the store certificate between nodes and on its HTTP API, trusting only the store CA, `-fk`, data in `<dataDir>/rqlite`, HTTP on port 4001 and Raft on 4002.
5. Writes `cluster` (with `enrollment`: this node enrolls the next ones, on port 4782) and `store` (the local `rqlited` over HTTPS) into `seiji.json`, and adds `--admin` (default `admin`) to `adminUsers`.
6. As the daemon account: `seiji user add <admin>`, which prints the admin's token once. On a `device` host that has `<dataDir>/seiji.db`, it stops the daemon first (its leases end) and runs [`seiji cluster import`](#seiji-cluster-import) instead: the users keep their tokens.
7. Installs and starts the daemon (launchd `dev.seiji.daemon` from `deploy/dev.seiji.daemon.plist`, or systemd `seiji.service` from `deploy/seiji.service`, with `ReadWritePaths=` set to `<config dir>/cluster` and `dataDir`), then runs `seiji doctor --cluster --wait 120` as the daemon account.

```text
cluster CA in /usr/local/etc/seiji/ca (root only)
node control-1: certificate for 100.101.102.103, in /usr/local/etc/seiji/cluster
user admin added
token (shown once): sj_…
ok   this node control-1: active, last heartbeat 0s ago
…
Move /usr/local/etc/seiji/ca/root-ca-key.pem off this host and keep it offline: it signs only a new enrollment CA.
next: make a join token for each new host, here or with --remote after `seiji login`:
  sudo -u seiji seiji cluster token create --role device --ttl 1h
```

It refuses a `seiji.json` that has a `cluster` section, and an existing `cluster/` or `ca/` directory: `sudo seiji node leave` undoes a node first. `--rqlited` names the binary (default `/usr/local/bin/rqlited`; rqlite 10.10 or later). A node certificate names the node id and the hosts of its addresses, so choose addresses that stay.

### `seiji cluster run-control`

```sh
seiji cluster run-control [-c PATH] [--node-id <id>] [--advertise <host:port>]… [--ca-dir <dir>] [--base-config <file>] [--admin <name>] [--rqlited <path>] [--restore <key | file> [--sha256 <hex>]] [--import <file> --import-node <id>]
```

The control node in a container: the command of the image in [`compose.yaml`](../compose.yaml) and [`deploy/k8s/`](../deploy/k8s/) ([install.md](install.md#the-control-node-in-a-container)). It runs as the image's user, not root, and installs no service: it starts `rqlited` and `seiji serve` as its own children. On `SIGTERM` or `SIGINT` it stops the daemon first (it releases its leases through the store, up to 120 s), then `rqlited` (20 s). When either child ends, it stops the other and exits 1, for the runtime to start the container again.

| Flag | Environment | Default | Meaning |
|---|---|---|---|
| `-c` | `SEIJI_CONFIG` | `/data/etc/seiji.json` in the image | The config. The node's TLS files go to `cluster/` beside it, its data (`dataDir`, rqlite's data) to `state/` beside its directory: `/data/state`. |
| `--node-id` | `SEIJI_NODE_ID` | the host name | The node id and rqlite's. In Kubernetes, the pod's name. |
| `--advertise` | `SEIJI_ADVERTISE` (comma-separated) | none | `host:port` of the node API. The first host is also rqlite's and the store URL's, so it must resolve inside the container (Kubernetes `hostAliases`, Compose `extra_hosts`), and the container must be able to listen on it. Use a name, not an address the container does not own. |
| `--ca-dir` | `SEIJI_CA_DIR` | `/run/secrets/seiji-ca` | The cluster CA, named as [`seiji cluster ca init`](#seiji-cluster-ca-init) names its files: `root-ca.pem`, `enrollment-ca.pem`, `enrollment-ca-key.pem`, `store-ca.pem`, `store-ca-key.pem`. The root CA's key is not needed; with it there, the first start warns. |
| `--base-config` | `SEIJI_BASE_CONFIG` | none | The `seiji.json` the first start begins with (seats, quotas, `publicUrl`), without `cluster`, `store`, `ios` or `android`. Without it, the config of [`cluster init`](#seiji-cluster-init) for a new control node, listening on `0.0.0.0:4780`. Read only at the first start. |
| `--admin` | | `admin` | The first admin user. Not used with `--import`. |
| `--rqlited` | | `/usr/local/bin/rqlited` | The `rqlited` binary. |
| `--restore` | `SEIJI_RESTORE` | none | A backup to load into a new rqlite on a later start whose `<dataDir>/rqlite` is empty or missing: a key in the bucket of the config's `storage`, or a file on the volume. Set it for one start, then remove it. |
| `--sha256` | `SEIJI_RESTORE_SHA256` | the `.sha256` beside the backup | The backup's SHA-256, with `--restore`. |
| `--import` | `SEIJI_IMPORT` | none | A single host's `seiji.db`, a file on the volume, to load into the new store at the first start instead of adding the first admin. Needs `--import-node`; not with `--restore`. Set it for the first start, then remove it. |
| `--import-node` | `SEIJI_IMPORT_NODE` | none | The node id that the single host joins the cluster with later (`seiji node join --node-id`). Its leases and builds go to that node. Needs `--import`. |

The first start (no config, or one without a `cluster` section) runs the steps of [`seiji cluster init --role control`](#seiji-cluster-init) with these differences: the CA comes from `--ca-dir` instead of a new one; the enrollment CA and both keys are read where they are and never copied to the volume (`cluster.enrollment.caCertFile`, `caKeyFile` and `storeCaKeyFile` name them, so a replaced enrollment CA in the secret takes effect at the next signing), while the root and the store CA's certificates are copied into `cluster/`; there is no service and no account; the first admin's token is not shown, since a container's log is kept. Get one in the container, where only your terminal sees it:

```sh
kubectl exec seiji-control-0 -- seiji user rotate-token admin
```

A first start that stopped before it wrote the config's `cluster` section is started over: the next start deletes the `cluster/` and `<dataDir>/rqlite` it left (they hold nothing yet), but only directories of the container's own user, never through a symlink. A base config's `dataDir` must be under the volume (the directory of the config's directory, `/data`).

A later start (a config with `cluster`) runs the node as its config says: `rqlited` with the same node id, addresses and data, then `seiji serve`. It refuses a `--node-id` or `--advertise` other than the config's: a volume keeps one Raft identity. It also refuses a `<dataDir>/rqlite` without Raft state (`raft.db`), where `rqlited` would start a new, empty cluster under the old node id: restore a backup there with `--restore`, or give a new cluster an empty volume.

With `--restore`, a later start whose `<dataDir>/rqlite` is empty or missing starts `rqlited` alone as a new single voter with the config's node id and addresses, loads the backup into it as [`seiji cluster restore`](#seiji-cluster-restore) does (into an empty rqlite only, the checksum checked), then starts `seiji serve`. A key is read with the config's `storage` section and the container's AWS credentials. The download and the decompressed database go into `<dataDir>/run/`, on the volume. When the restore fails, it stops `rqlited` and deletes `<dataDir>/rqlite` again, so the next start tries again from nothing. It refuses `--restore` on a node that has Raft state (`node <id>: <dir> has Raft state (raft.db): --restore (SEIJI_RESTORE) loads a backup only into a node whose rqlite is empty. …`), on a `<dataDir>/rqlite` that holds other files, and on a first start (`--restore (SEIJI_RESTORE) needs a volume whose config has a cluster section: …`). So remove it once the line `restored <backup> (sha256 <hex>): …` is in the log. [install.md](install.md#a-first-node-in-a-container-or-in-kubernetes) has the steps.

With `--import` and `--import-node`, the first start moves a single host into the new cluster. `--import` names the single host's `seiji.db`, copied onto the volume while that host's daemon was stopped; `--import-node` names the node id that host joins with later. Instead of step 6 of `cluster init` (the first admin), the first start runs [`seiji cluster import --node <id>`](#seiji-cluster-import) as soon as it has written the config's `cluster` and `store` sections, then starts `seiji serve`:

- **Users.** They keep their tokens. No first admin is made, and `--admin` is not added to `adminUsers`: `adminUsers`, `seats` and the quotas come from the base config, as on any first start. So list the admins in the base config's `adminUsers`, and give it at least as many seats as the single host has users. With an empty `adminUsers` the first start warns that no user may use the admin API.
- **Leases, builds and runs.** The single host's rows of node `local` go to the `--import-node` node, not to the control node: that host's disk holds the builds and its devices ran the leases. Its retention deletes those builds and runs later. A lease that was still active in the file (a daemon that did not stop cleanly) stays active until that node first starts after [`seiji node join`](#seiji-node-join-and-seiji-node-leave): its recovery ends it as `server_restart`, billed up to its last activity, and until then it counts for its user's concurrency. A daemon that stops cleanly ends its leases first (`server_shutdown`), so none is active.

Before anything starts or is written, even the base config, it refuses a file that is not on the volume (also through a symlink), one in `cluster/` or `<dataDir>/rqlite` (a first start deletes those), one that is not a Seiji database (`… is not a Seiji database: it has no users table`), and an `--import-node` that is the control node's own id or `local`. The import refuses an rqlite that is not empty, as `seiji cluster import` does. When the first start fails after it began (the import, or a step after it), it stops its children, takes `cluster` and `store` out of the config, and deletes `cluster/` and `<dataDir>/rqlite`, so the next start imports again from nothing (`the first start with --import failed; the volume is as before it, …`). A first start that is killed before it can do that (a startup probe, a stop past the grace period) leaves the marker `import-unfinished` beside the config, which it writes before the import and deletes once the import, the move of the rows and the start went through. The next start with `--import` then undoes the same way and imports again; one without it is refused (`<config dir>/import-unfinished is there: an earlier first start with --import (SEIJI_IMPORT) stopped before it finished. …`). A later start of a node whose import finished and that still sets `--import` is refused (`node <id>: --import (SEIJI_IMPORT) loads a single host's database only at the first start, …`), so remove both flags once the line `imported <file>. Remove --import and --import-node …` is in the log. [install.md](install.md#move-a-single-host-into-the-cluster) has the steps.

## Remote mode

```sh
seiji login --url https://seiji.example.com    # once, with an admin's token
seiji user add carol --monthly-minutes 600 --remote
seiji cluster drain mac-b --remote
```

With `--remote`, `seiji user …`, `seiji usage` and `seiji cluster nodes`, `drain`, `undrain`, `models`, `token`, `approve`, `remove`, `update` and `backup` act on the server you signed in to with [`seiji login`](#seiji-login), through its [admin API](mcp.md#the-admin-api-of-the-cli), instead of on the store of a config. The flag goes before or after the subcommand. The token comes from the keychain, as for `seiji token print`; `SEIJI_URL` and `SEIJI_TOKEN`, when both are set, take its place. The token's user must be in the server's `adminUsers`.

The commands take the same arguments and print the same lines as on the store's host: the server runs the same code. `seiji cluster backup now` is the exception: it returns once the node has claimed the backup, and the node takes it on its own task. `seiji user add` and `seiji user rotate-token` print the new token once, and `seiji cluster token create` the new join token; no other command prints a token. A refusal prints the server's message, such as `no user "carol"`, and exits 1. Other errors:

| Message | Cause |
|---|---|
| ``You are not signed in. Run `seiji login --url <server>`.`` | No credential: run `seiji login` |
| ``the server refused the token; run `seiji login --url <server>` `` | The token is wrong, or its user is disabled or removed |
| `admin access required` | The token's user is not in `adminUsers` |
| ``--remote takes `cluster nodes`, `drain`, `undrain`, `models`, `token`, `approve`, `remove`, `update` and `backup`; the others run only on the host`` | `seiji cluster status`, `seiji cluster import`, `seiji cluster restore`, `seiji cluster store-cert` and `seiji cluster ca init` have no remote mode |

`seiji user remove --remote` deletes the user's builds and runs in the server's `dataDir`.

## `seiji tenant provision`

```sh
sudo seiji tenant provision [-c PATH] <name>
```

Only for `os_user` isolation. Creates or repairs the tenant account `<isolation.userPrefix><name>`. The account name may use only `[A-Za-z0-9_-]` and may not start with `-`. On macOS:

1. Creates the group `seiji-tenants` if it does not exist (`dseditgroup`).
2. Creates the account with `dscl` if it does not exist: uid one above the highest existing uid (at least 600), primary group 20 (`staff`), home `/Users/<account>` and shell `/usr/bin/false`. Then adds it to `seiji-tenants`.
3. Disables authentication (`AuthenticationAuthority ;DisabledUser;`), hides it from the login window (`IsHidden 1`), creates its home and sets the home to mode `700`.
4. Checks the result with the same rules as the root helpers: the account exists, has uid 501 or more, is in `seiji-tenants` and is not in `admin`.

On Linux:

1. Creates the group `seiji-tenants` if it does not exist (`groupadd --system`).
2. Creates the account with `useradd` if it does not exist: uid from `useradd` (1000 or more on common distributions), primary group `seiji-tenants`, home `/home/<account>`.
3. Locks the password, sets the shell to `/usr/sbin/nologin` and the primary group to `seiji-tenants`, and adds the account to `kvm` when the group exists (`usermod`).
4. Checks the result with the same rules as the root helpers: the account exists, has uid 1000 or more, is in `seiji-tenants` and is not in `sudo`, `wheel`, `adm` or the root group.
5. Sets the home to mode `700`. It creates a missing home, and refuses a home that is a symlink, not a directory, or owned by another account.

Running it again on a tenant account is safe; it repairs the disabled authentication (macOS) or locked password and shell (Linux), the hidden flag (macOS), the home and its mode. It refuses an existing account that is not already a tenant account (not in `seiji-tenants`, an admin, or a uid below the minimum): `"<account>" already exists and is not a Seiji tenant account; refusing to change it`. Without root it fails with `must run as root (through sudo)`.

```text
macOS account seiji-alice ready (uid 601, home /Users/seiji-alice)
next: seiji user add alice
```

On Linux the first line starts with `Linux account`.

## `seiji doctor`

```sh
seiji doctor [-c PATH] <user> [--platform ios|android]
seiji doctor [-c PATH] [<user>] --cluster [--wait <seconds>]
```

Exercises the real host path for one user, as the daemon would, without a lease and without touching the user's budget. `--platform` defaults to `ios`. Steps, in order:

| Step | When | What it runs |
|---|---|---|
| `identity` | always | `/usr/bin/id` as the user's account (through `sudo -n … exec-as` under `os_user`). |
| `maestro --version` | only when `maestro` is configured | `maestro.bin --version` with `maestro.javaHome`. |
| `axe --version` | `--platform ios` | `axe.bin --version` as the user's account (30 s limit). |
| `seiji-sim --version` | `--platform ios` | `viewer.simBin --version` as the user's account (30 s limit). |
| `simulator preferences table` | `--platform ios` | Creates the POSIX shared memory object `apple.sim.cfprefs.user.daemonv` with mode `0666` if it does not exist, as `seiji serve` does at startup, and prints its state. Under `os_user` it fails unless the mode is `666`, because the simulators of every tenant account must write it; in shared mode it fails when the daemon account cannot write it. Without it, simulators keep no preference cache, and keys take seconds ([troubleshooting.md](troubleshooting.md#keys-are-seconds-late)). |
| `catalog models this host runs` | always | Puts the config's models into the model catalog as `seiji serve` does, then lists each catalog model of a configured platform with `runs` or `missing on this host`, from the same probe `seiji serve` uses (`xcrun simctl list -j devicetypes` and `runtimes` as the daemon account; the AVD under `android.avdHome`). |
| `create <platform> <model>` | always | Creates a device of the platform's `defaultModel`, with its spec from the catalog: simulator `seiji-doctor-<8 hex>`, or an emulator on the first free even port of `android.consolePortRange` that no active lease of this node holds. |
| `boot` | always | Waits for boot with the configured boot timeout. |
| `screenshot` | always | Captures a screenshot and converts it to JPEG. |
| `accessibility tree (axe describe-ui)` | `--platform ios` | Reads the accessibility tree with `axe describe-ui` and prints the number of elements. |
| `screen session (seiji-sim: capture, H.264, HID)` | `--platform ios` | Starts the viewer's screen helper as the user's account, waits up to 20 s for its decoder setup and first keyframe, then stops it. Prints the codec, the size, the keyframe's bytes and the time it took. Its HID connection opens before the first frame, so a pass shows that input can connect too; it does not prove that a touch reaches the app. |
| `video and log capture (3 s)` | `--platform ios` | Starts `xcrun simctl io <udid> recordVideo` and `xcrun simctl spawn <udid> log stream` (predicate `process == "SpringBoard"`) as the user's account, waits 3 s, stops the video with `SIGINT` and the log stream, then prints both sizes. It fails with `video file exited <code>: <output>` when no video file was written. A log of 0 bytes does not fail the step. |
| `destroy` | always, also when an earlier step failed | Deletes the device and its directory. |

```text
== identity
uid=601(seiji-alice) gid=20(staff) groups=20(staff),701(seiji-tenants)
== maestro --version
<maestro version>
== axe --version
<axe version>
== seiji-sim --version
seiji-sim 0.1.0
== simulator preferences table
apple.sim.cfprefs.user.daemonv: shared, mode 666
== catalog models this host runs
iphone-16            ios      com.apple.CoreSimulator.SimDeviceType.iPhone-16 com.apple.CoreSimulator.SimRuntime.iOS-18-5: runs
== create ios iphone-16
device <UDID>
== boot
booted in 38s
== screenshot
412233 bytes of JPEG
== accessibility tree (axe describe-ui)
57 elements
== screen session (seiji-sim: capture, H.264, HID)
avc1.64001F 602x1310, first keyframe 33799 bytes after 1.6s
== video and log capture (3 s)
video 184320 bytes, log 2048 bytes
== destroy
OK: seiji-alice can boot, capture and delete ios devices
```

The values above show the shape of the output; yours differ. Any failed step exits 1 with the error. Under `os_user` this is the check for the untested paths: simctl for an account that never logged in to the GUI, through `launchctl asuser`, and AXe and `recordVideo` run as a tenant account through `exec-as`. If `create` or `boot` fails, use `isolation.mode: "shared"` ([configuration.md](configuration.md#isolation)). If an AXe step or the capture fails, see [troubleshooting.md](troubleshooting.md#axe-does-not-start).

Doctor does not go through admission: its device is not counted against `capacity` or any budget. Run it when the host is quiet. In shared mode it runs in your SSH session, not under launchd, so a passing doctor does not prove the daemon's context.

### `seiji doctor --cluster`

Checks this node in its cluster, from its store and over the node API with its certificate; give a user as well to run the device steps first. `--wait` waits that many seconds for the node's first heartbeat (`cluster init` and `node join` use 120). Each line starts with `ok`, `warn` or `FAIL`; any `FAIL` exits 1 with `<n> cluster check(s) failed`.

| Check | `FAIL` when | `warn` when |
|---|---|---|
| this node | it is not in the store, has no heartbeat since it enrolled, is `lost` (the other nodes ended its leases as `worker_lost`) or `removed`, or its last heartbeat is older than `workerLostSeconds` | |
| quorum | no Raft leader, or half the voters or fewer reachable (rqlite's `/nodes`) | a Raft node is unreachable |
| clock | | the store's clock (`unixepoch()` on the node that answers) is more than 5 s from this node's |
| peers | a node that is not `removed` answers on none of its addresses | one address does not answer the mutual-TLS ping, or the peer's clock is more than 5 s off |
| certificates | this node's certificate, or the newest one the cluster issued to a node (`node_certs`, not revoked), expired | it expires in less than 10 days: the renewal should have run |
| version | | the nodes run more than one commit |

```text
ok   this node mac-b: active, last heartbeat 2s ago
ok   quorum: leader control-1, 2 of 2 voters reachable, 0 replica(s)
ok   clock: the store's clock is in step against this node's
ok   peer control-1 at 100.101.102.103:4781: mutual TLS, seiji 0.6.0, clock in step
ok   this node's certificate expires in 29d
ok   version: every node runs 3f2a9c1d0b4e
```

## `seiji node join` and `seiji node leave`

```sh
sudo seiji node join [-c PATH] <url> --control <id> --ca sha256:<hex> --token -|<file> [--node-id <id>] [--network auto|tailscale|mesh|lan] [--advertise <host:port>]… [--labels <name=value>,…] [--rqlited <path>]
sudo seiji node leave [-c PATH] [--timeout <seconds>] [--force] [--keep-data]
```

`seiji node join` joins this host to a cluster, with the command that [`seiji cluster token create`](#seiji-cluster-token) prints. Run it as root. The daemon account, the data directory and `seiji.json` (with the node's `ios` or `android` section, or none for a control node) must exist, and the config's directory must be root's alone. `--token -` reads the token from stdin (a prompt without echo on a terminal); a file must have mode `600`. A token on the command line is refused: `never put a join token on the command line: give --token - and paste it, or a file of mode 600`. In order:

1. Finds the node's addresses: `--advertise` wins; else `--network` (default `auto`) with port 4781. `tailscale`: `tailscale ip -4` and the MagicDNS name of `tailscale status --json`. `mesh`: the Cloudflare One Client's address (`100.96.0.0/12`) on its interface (`CloudflareWARP` on Linux, a `utun` on macOS). `lan`: the address of the default route. `auto`: every address of the three, in that order. Each must be one this host can listen on now, and all share one port.
2. Enrolls with the control node through `join::enroll`: the key pair is made here and never leaves the host; the enrollment checks the root CA's pin and the control node's id before the token is sent ([security.md](security.md#joining-a-cluster)).
3. Writes the root CA, the certificate, the key and a store key (mode `600`) into `<config dir>/cluster/`, and pings every peer on every address with the new certificate (a failure is a warning).
4. When the token needs approval, prints `node <id> waits as pending: an admin must run seiji cluster approve <id>; nothing joins the store until then` and asks the control node for its admission every 5 s until an admin approves it. Stop it with Ctrl-C; a removed node stops it with the control node's answer. A pending node has no store certificate, so no `rqlited` takes it.
5. Checks the admission: every Raft address must be `host:port`, every user name valid with the tenant account this host's `isolation.userPrefix` gives it, at most `seats` users, and the store certificate must name the node. Then it writes the store CA, the store certificate and `enrollers.json` (the control node, for renewals), gives `cluster/` to the daemon account, and installs and starts `rqlited` as a service: `-join` the store's voters, `-raft-non-voter` for a token made with `--replica`, node id = the node id, the same TLS as `seiji cluster init`.
6. Writes `cluster` (the node id, role and labels of the token, `--labels` over them, the addresses, `nodeApi`) and `store` into `seiji.json`.
7. Under `os_user`, provisions the tenant account of every user of the cluster, as [`seiji tenant provision`](#seiji-tenant-provision) does. A user added later needs `seiji tenant provision` on each node.
8. Installs and starts the daemon, then runs `seiji doctor --cluster --wait 120` as the daemon account.

When a step after the enrollment fails, it prints `node <id> is enrolled but did not finish: remove it with seiji cluster remove <id>, then sudo seiji node leave here, before you join again`.

`seiji node leave` undoes the join:

1. Runs `seiji cluster remove <this node>` as the daemon account. While the node holds leases, that drains it; `node leave` asks again every 5 s for up to `--timeout` (600 s). Then it fails with `node <id> still holds leases after <n>s: wait for them to end, or run again with --force to end them`; with `--force` it stops the daemon, which releases them (`server_shutdown`), and asks again. A `lost` node's leases end as `worker_lost` on the other nodes within 15 s, so its removal goes on without `--force`. The removal puts the node's certificates on the deny list and takes it out of Raft; it refuses the store's last Raft voter.
2. Stops and removes the daemon and `rqlited` services.
3. Deletes `<config dir>/cluster/`, and the node's copy of the store, `<dataDir>/rqlite`, unless `--keep-data` (only when the daemon account owns it).
4. Takes `cluster` and `store` out of `seiji.json`. To serve as a single host again, install the daemon as in [install.md](install.md#10-run-the-daemon-with-launchd).

## `seiji cluster import`

```sh
seiji cluster import [-c PATH] [--node <id>] <seiji.db>
```

Moves a single host to rqlite. It loads the SQLite file `<seiji.db>` (the host's `<dataDir>/seiji.db`) into the rqlite that the config's [`store`](configuration.md#store) section names, then applies the migrations the file lacks, as `Store::open` does. The config must have `store.kind` `"rqlite"`; otherwise it fails with `store.kind is "sqlite"; set store.kind "rqlite" and store.url to import into rqlite`.

1. It refuses a file without a `users` table: `<path> is not a Seiji database: it has no users table`.
2. It copies the file with SQLite's `VACUUM INTO` into `<dataDir>/run/`, so the copy is consistent and holds what the WAL still holds; the copy goes once it is loaded. Stop `seiji serve` first anyway: writes after the copy stay in the file only.
3. It refuses an rqlite that holds any table or index: `rqlite at <url> is not empty: it holds <n> tables and indexes; import only into an empty rqlite`. So a second import changes nothing. It also refuses an `rqlited` without `-fk`.
4. It sends the copy to rqlite's `/db/load`, which replaces rqlite's empty database on every node.
5. The single host's leases and builds move from node `local` to the node `--node` names, by default `cluster.nodeId`, and the `local` row of `nodes` goes. So that node's recovery ends the leases that were active, and its retention deletes the builds and runs on its disk. On a device host the node is the host itself; on a control node that imports a host which joins later, `--node` is the id that host joins with ([`seiji cluster run-control --import`](#seiji-cluster-run-control)). Without `--node` and without a `cluster` section they stay `local`. An id that is not a node id is refused before anything is read.

```text
imported /usr/local/var/seiji/seiji.db into rqlite at https://127.0.0.1:4001: 12 users; its leases and builds are node mac-a's
```

Builds and run evidence stay in `<dataDir>`; the import moves only the database. Then set the same `store` section in the config of `seiji serve` and start it.

## `seiji login`

```sh
seiji login --url <server>
```

A client command. Run it on a developer's Mac, not on the server. It signs you in to a Seiji server for the Tern plugin ([tern.md](tern.md)). In order, it:

1. Checks the URL: it must be `http(s)://host[:port]`, else `the url must be http(s)://host[:port]`. A trailing `/` is dropped.
2. Reads the token from stdin. On a terminal it prompts `Token: ` and does not echo. Piped stdin works too (`pbpaste | seiji login --url …`). An empty token fails with `no token given`.
3. Checks the token with `GET /v1/me`. A `401` fails with `the server refused the token`.
4. Stores the token in the macOS login keychain: a generic password with service `seiji` and the server URL as account.
5. Writes `~/Library/Application Support/seiji/client.json` with `{"url", "user"}`. The file holds no token.

```text
signed in to https://seiji.example.com as alice
```

Signing in again overwrites `client.json` and the keychain item of that URL.

## `seiji logout`

```sh
seiji logout
```

A client command. Deletes the keychain item and `client.json`, and prints `signed out of <url>`. Without `client.json` it prints `not signed in`.

## `seiji token print`

```sh
seiji token print [--json]
```

A client command. Prints the stored token. With `--json` it prints `{"url", "token", "user"}` on one line. The Tern plugin runs `seiji token print --json` to read the credential, so it never stores the token itself.

`SEIJI_URL` and `SEIJI_TOKEN`, when both are set and not empty, override the keychain. `user` is then `null`. Use them in CI and tests.

When you are not signed in, it fails with ``You are not signed in. Run `seiji login --url <server>`.`` With `--json` it prints this instead, and exits 1:

```json
{"error":{"code":"not_logged_in","message":"You are not signed in. Run `seiji login --url <server>`."}}
```

The token is a secret: do not paste the output into logs or chats.

## `seiji update`

```sh
seiji update [--check] [--json] [--tern-plugin DIR]
```

A client command. It brings this CLI, and with `--tern-plugin` the Tern plugin in `DIR`, to the git commit the server runs. The server reports its commit in `GET /v1/me` ([mcp.md](mcp.md#get-v1me)). The clients follow the server, never `main`, so they never call an API the server does not have yet. The Tern plugin runs it when its panel opens and then every hour ([tern.md](tern.md#updates)).

Each part gets one status:

| Status | Meaning |
|---|---|
| `current` | It is built from the server's commit. |
| `outdated` | It is not, and `seiji update` replaces it. |
| `unmanaged` | It is not, but it is not where an install puts it, so `seiji update` leaves it alone. `reason` says why. The CLI is managed only when it runs from `$CARGO_HOME/bin/seiji` (`~/.cargo/bin/seiji`), where `cargo install` puts it; a build in a clone is not. The plugin is managed only when `DIR` is in Tern's plugins directory (`tern plugin dir`); a linked copy (`tern plugin link`) is not. |
| `updated` | `seiji update` just replaced it. |

To update, it fetches the server's commit from the repository into `~/Library/Caches/seiji/source` (a shallow git checkout kept between updates). Then:

1. The CLI: `cargo install --locked --force --path <source>`, with its build directory in `~/Library/Caches/seiji/target`, so the next build reuses it. A first build takes a few minutes.
2. The plugin: it writes the commit to `<source>/tern-plugin/commit` and runs `tern plugin install <source>/tern-plugin --force`. Tern reloads its plugins. The `commit` file tells the next `seiji update` which commit the plugin has; a plugin without it counts as outdated.

`--check` only reports and changes nothing. `--json` prints one object, and the output of git, cargo and Tern goes to stderr:

```json
{"server":"f05d477e95…","cli":{"commit":"9437de6902…","status":"outdated"},"plugin":{"commit":"f05d477e95…","status":"current"}}
```

On failure, `--json` prints `{"error":{"code","message"}}` and exits 1. The codes:

| Code | Cause |
|---|---|
| `not_logged_in` | No credential ([`seiji token print`](#seiji-token-print)). |
| `unreachable` | `GET /v1/me` failed, or the server refused the token. |
| `no_commit` | The server does not report its commit: it runs a Seiji older than `seiji update`, or one built outside a git checkout without `SEIJI_COMMIT`. |
| `busy` | Another `seiji update` holds `~/Library/Caches/seiji/update.lock`. |
| `failed` | git, cargo or Tern failed. The message names the step. |

Tern is `$TERN_EXE`, then `/Applications/Tern.app/Contents/MacOS/tern`, then `tern` on `PATH`. Cargo is `$CARGO_HOME/bin/cargo`, else `cargo` on `PATH`, and it runs with `$CARGO_HOME/bin` first on `PATH`.

## `seiji forward`

```sh
seiji forward [PORT] [--lease ID] [--expo-go | --dev-client SCHEME | --react-native [BUNDLE_ID]]
```

A client command. Run it on a developer's Mac while you hold a device. It opens a tunnel, so the device on the Seiji host reaches `localhost:PORT` on your Mac: Metro, or any other dev server. [apps.md](apps.md#run-your-dev-server-with-seiji-forward) shows how to use it with Expo and React Native.

| Option | Default | What it does |
|---|---|---|
| `PORT` | `8081` | The port on your Mac. The tunnel dials only this port, on `127.0.0.1`, then on `::1`. |
| `--lease ID` | your only ready lease | The lease whose device gets the tunnel. Needed when you hold two or more devices. |
| `--expo-go` | off | Then calls `open_url` with `exp://<device address>`, which opens the project in Expo Go. |
| `--dev-client SCHEME` | off | Then calls `open_url` with `<SCHEME>://expo-development-client/?url=<http://device address, percent-encoded>`, which opens the project in your Expo development build. |
| `--react-native [BUNDLE_ID]` | off | Then calls `configure_device` with `react_native_bundler: {bundle_id, location: <device address>}` and `launch_app` with `restart: true`, so a React Native debug build loads its bundle through the tunnel. Without `BUNDLE_ID`: the app installed last on the lease. iOS only. |

`--expo-go`, `--dev-client` and `--react-native` exclude each other. In order, it:

1. Reads the credential like `seiji token print`: the keychain, or `SEIJI_URL` and `SEIJI_TOKEN`.
2. Without `--lease`, calls `budget_status` and takes your only lease with the status `ready`.
3. Opens a WebSocket to `GET /v1/leases/{lease_id}/forward` ([mcp.md](mcp.md#get-v1leaseslease_idforward)): `wss://` for an `https://` server, `ws://` for `http://`. In a cluster, a server whose lease runs on another node answers `307` with that node's own URL and the header `Seiji-Home-Node`; `seiji forward` follows only such a redirect, with the same token, at most 3 times, never from `wss://` to `ws://`, and to another host only over https. Any other redirect fails with `the server refused the tunnel (<status>): ...`.
4. Prints the device address: the address at which the device reaches your port. It is `127.0.0.1:<port>` on an iOS simulator and `10.0.2.2:<port>` on an Android emulator. The port on the host is new for each tunnel.
5. With an option that points the app, calls the tools and prints `opened <url>` or `set RCT_jsLocation to <device address> and relaunched the app`. If a call fails, it prints `seiji forward: could not point the app: <cause>` and keeps the tunnel open.
6. Carries every connection that the device makes to the device address to `localhost:PORT`, until Ctrl-C.

```text
Forwarding l_4cfb333bdd6b: the device reaches localhost:8081 at 127.0.0.1:52314
  Expo Go:      exp://127.0.0.1:52314
  Dev build:    <scheme>://expo-development-client/?url=http%3A%2F%2F127.0.0.1%3A52314
  React Native: seiji forward 8081 --react-native [BUNDLE_ID]
Ctrl-C stops.
```

Ctrl-C closes the tunnel and exits 0. When the server closes it, `seiji forward` prints `the tunnel closed (the lease ended, or the server stopped)` and exits 0. While the tunnel is open, the server counts it as activity on the lease every 60 s, so the lease is not released for idling. `maxLeaseMinutes` still applies.

The MCP tool calls that `seiji forward` makes (steps 2 and 5) work with both JSON and SSE responses from the server, so the CLI is compatible with servers that stream MCP over `text/event-stream`.

| Message | Cause |
|---|---|
| ``You are not signed in. Run `seiji login --url <server>`.`` | No credential. Run `seiji login`. |
| `you hold no ready device; acquire one first (acquire_device, or n in Tern)` | No `--lease`, and you hold no `ready` lease. |
| `you hold <N> devices; pick one with --lease (<lease ids>)` | No `--lease`, and you hold two or more `ready` leases. |
| `the server refused the tunnel (<status>): <message>` | The server refused the WebSocket: `403` `forwarding is off on this server` (`forward.enabled` is `false`), `404` with a [lease error](mcp.md#lease-errors), `429` `this lease already has <N> tunnels open` (`forward.maxPerLease`), or `401` for a refused token. |
| `seiji forward: nothing answers on localhost:<PORT> (<cause>)` | The device opened a connection, and nothing listens on `PORT` on your Mac. The device's connection is closed and the tunnel stays open. Start your dev server. |

[troubleshooting.md](troubleshooting.md#tunnels) lists the fixes. [security.md](security.md#tunnels-seiji-forward) explains what the tunnel can reach.

## `seiji release`

Checks a release manifest, the file that says what a release contains ([install.md](install.md#verify-the-release-manifest)). Any account may run it; it reads only the files you name.

```sh
seiji release verify <manifest> <signature> [--key FILE|BASE64] [--current VERSION] [--target TRIPLE]
```

| Argument | Meaning |
|---|---|
| `<manifest>` | `release-manifest.json` of a release. |
| `<signature>` | Its minisign signature, `release-manifest.json.minisig`. |
| `--key` | The release public key: a minisign `.pub` file, or its base64 key line (`RW…`). The default is the key this build pins, `release/signing.pub` of its commit. |
| `--current` | Refuse a release older than this version (a semantic version). The same version passes. |
| `--target` | Require a `seiji` artifact for this target, for example `aarch64-apple-darwin`, and print the target's artifacts. |

It checks the signature first, then the fields: `version` and `updates_from` are semantic versions and `updates_from` is not newer, `commit` is 40 hex digits, every `sha256` is 64 hex digits. It prints:

```text
verified seiji 0.6.0 (stable, commit 51731b3c9d0e4f6a8b2c1d3e5f708192a3b4c5d6)
seiji https://github.com/orbi-edu/seiji/releases/download/v0.6.0/seiji-v0.6.0-aarch64-apple-darwin.tar.gz 23398672 bytes sha256 9f2c…
seiji-sim https://github.com/orbi-edu/seiji/releases/download/v0.6.0/seiji-sim-v0.6.0-aarch64-apple-darwin.tar.gz 412337 bytes sha256 0a1b…
```

The second and later lines come only with `--target`. On a refusal it exits 1:

| Message | Cause |
|---|---|
| `the signature does not match the manifest: the manifest was changed or the signature is forged` | The manifest is not the file that was signed. |
| `the manifest is signed with another key` | The signature is from a key other than `--key` or the pinned one. |
| `release <version> is older than the current version <current>` | `--current` is newer than the release. |
| `release <version> has no seiji for <target>` | The release has no binary for `--target`. |
| `this build pins no release key; pass --key` | The build's `release/signing.pub` is still the placeholder. |

`seiji release schema` prints the database schema range of this build, for the release workflow: `{"expands_to":3,"requires_at_least":0}`. `expands_to` is the schema version this build migrates a database to; `requires_at_least` is the oldest one it migrates from.

## `seiji updater`

The root updater: it installs a newer signed release on this host and restarts the daemon. One run is one check. launchd runs it every 15 minutes on macOS ([`deploy/dev.seiji.updater.plist`](../deploy/dev.seiji.updater.plist)), and a systemd timer on Linux ([`deploy/seiji-updater.timer`](../deploy/seiji-updater.timer)); [install.md](install.md#automatic-updates-with-the-root-updater) turns them on. It is not in sudoers: the daemon account cannot start it.

```sh
sudo seiji updater [--config FILE]
```

| Flag | Meaning |
|---|---|
| `--config` | The updater's config. Default `/usr/local/etc/seiji/updater.json` ([configuration.md](configuration.md#the-updater-config)). Root must own it and its directory, and neither may be writable by its group or others. |

A run takes these steps, and stops at the first that says no. The running version is the version of the binary that runs the updater, so the services run `/usr/local/bin/seiji updater`.

1. Fetch `release-manifest.json` and its `.minisig` from `manifestUrl`, over HTTPS.
2. Check the signature with `publicKey` (default: the key the binary pins), and the fields, as [`seiji release verify`](#seiji-release) does. A release older than the running version is refused, unless `allowDowngrade` is `true`.
3. Skip a release of another channel, the version it runs (`up to date`), a release whose `updates_from` is newer than the running version, and a release that failed its health check on this host before. It tells the daemon that it skips the release, so that a cluster's rollout pauses when it is this node's turn.
4. Check the host requirements of the manifest's `host`, each a `>=X.Y` string: `macos` (`sw_vers -productVersion`), `xcode` (`xcodebuild -version`) and `axe` (`axe --version`), run as `nobody`. Linux checks none of them, and a requirement the updater does not know is not checked.
5. Defer outside `windowHours` (UTC). In a cluster it first tells the daemon, so that the node keeps its rollout turn; it does not restart, whatever the answer.
6. Ask the daemon on `questionSocket` whether it may restart now for this release (its version, commit and schema range). A single host may when it has no active lease. A node of a cluster may when it holds the release's [rollout](concepts.md#rollouts) turn and its leases have ended; the first node whose updater asks starts the rollout. No answer defers too.
7. Download the target's files (`seiji`, and `seiji-sim` when `simBin` is set), check each size and SHA-256 against the manifest, and unpack them into a staging directory in `installDir`. Ask the daemon again, since the download takes a while.
8. Keep the running version's files in `<installDir>/<running version>/` for a rollback, move the new ones to `<installDir>/<version>/`, then install each file: a copy to `<bin>.new`, then a rename over `<bin>`.
9. Restart the daemon with `restartCommand`. Within `healthTimeoutSeconds`, the installed `seiji --version` must print `seiji <version> (<first 10 of the commit>)` and `healthUrl` must answer `2xx`. Otherwise, or when the install or the restart fails, it puts the previous version back, restarts the daemon, writes the reason to `<installDir>/failed/<version>`, and exits 1.
10. Remove all but the newest `keepVersions` versions from `installDir`.

It logs each decision on stderr, one line each, and ends with one of:

| Line | Exit | Meaning |
|---|---|---|
| `installed <version>` | 0 | The release is installed and healthy. |
| `up to date: this host runs <version>` | 0 | Nothing newer. |
| `deferred: <reason>` | 0 | Outside the window, the daemon has active leases or does not answer, the cluster's rollout holds this node back (`the cluster's rollout: <why>; not now`), or another run holds the lock. A later run tries again. |
| `skipped: <reason>` | 0 | Another channel, a host requirement not met, `updates_from`, or a release that failed before. Delete `<installDir>/failed/<version>` to try that release again. |
| `refusing the release: <reason>` | 1 | A bad signature, another key, an older version. Nothing changed. |
| `release <version> failed (<reason>); <previous> is back` | 1 | Rolled back. The reason is `not healthy within <n> s: …`, or the install or restart error. |
| `seiji updater runs as root: …` | 1 | Run without root. |

A failed download or checksum (`the SHA-256 of <url> is <sum>, not the manifest's <sum>`, `<url> has <n> bytes, not the manifest's <m>`) also exits 1 and changes nothing.

## Exit codes and errors

| Code | When |
|---|---|
| `0` | Success. `seiji serve` also exits 0 after a graceful shutdown. |
| `1` | Any error. stderr shows `Error: <message>`, then a `Caused by:` list. |
| `2` | Usage error from the argument parser (unknown flag, missing argument). |

```text
Error: run `sudo seiji tenant provision alice` first

Caused by:
    no macOS account "seiji-alice"
```

[troubleshooting.md](troubleshooting.md) lists the errors with their causes and fixes.

## Root helpers (internal)

`seiji exec-as`, `seiji exec-drop` and `seiji kill-as` are hidden from `--help`. They are internal: only the daemon calls them, and only through sudo. Do not call them by hand or from scripts. They never read the config, because the daemon account can change files it owns. Each one starts by checking that it runs as root (`must run as root (through sudo)`) and that the target is a tenant account: it exists, has uid 501 or more (1000 on Linux), is in `seiji-tenants` and is not an admin (`admin` on macOS; `sudo`, `wheel`, `adm` or the root group on Linux).

| Helper | How the daemon reaches it | What it does |
|---|---|---|
| `seiji exec-as <account> [--pidfile P] [--cwd D] [--env K=V]... -- <command>...` | `sudo -n /usr/local/bin/seiji exec-as …`, allowed by `/etc/sudoers.d/seiji` | On macOS, re-runs itself as `exec-drop` through `launchctl asuser <uid>`, so the command joins the tenant account's launchd domain, where its CoreSimulator service lives. On Linux, there is no such domain: it does what `exec-drop` does, in the same process. |
| `seiji exec-drop` (same arguments) | Only from `exec-as`, already root; not in sudoers | Starts a new session, drops to the tenant account and checks that it cannot regain root. Then, as the tenant, it changes to `--cwd` (default: the account's home), writes the process-group id to `--pidfile` (mode `0644`), sets umask `077`, and runs the command with a cleared environment. |
| `seiji kill-as <account> <pgid> <signal>` | `sudo -n /usr/local/bin/seiji kill-as …`, allowed by sudoers | Drops to the tenant account and signals the process group, so the kernel lets it reach only that account's processes. Refuses a pgid of 1 or less. A group that is already gone is not an error. |

[security.md](security.md) explains the privilege chain and why the binary must be root-owned.
