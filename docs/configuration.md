# Configuration

Seiji reads one JSON file, `seiji.json`. This document is the reference for every key in it, the rules Seiji checks when it loads the file, the environment variables, and the files Seiji keeps in the data directory. The root updater has its own file, [`updater.json`](#the-updater-config). [install.md](install.md) shows where the file goes on a real host. [concepts.md](concepts.md) explains the quotas, capacity and isolation that the keys control.

## Contents

- [The file](#the-file)
- [Validation](#validation)
- [`listen`](#listen)
- [`dataDir`](#datadir)
- [`store`](#store)
- [`storage`](#storage)
- [`backup`](#backup)
- [`seats`](#seats)
- [`costPerDeviceHourUsd`](#costperdevicehourusd)
- [`capacity`](#capacity)
- [`defaultQuota`](#defaultquota)
- [`adminUsers`](#adminusers)
- [`isolation`](#isolation)
- [`ios`](#ios)
- [`android`](#android)
- [`maestro`](#maestro)
- [`axe`](#axe)
- [`evidence`](#evidence)
- [`xctest`](#xctest)
- [`viewer`](#viewer)
- [`forward`](#forward)
- [`maxUploadBytes`](#maxuploadbytes)
- [`appRetentionHours`](#appretentionhours)
- [`maxBuildsPerUser`](#maxbuildsperuser)
- [`cluster`](#cluster)
- [Full example](#full-example)
- [Environment variables](#environment-variables)
- [Environment of host commands](#environment-of-host-commands)
- [The data directory](#the-data-directory)
- [The updater config](#the-updater-config)

## The file

- The default path is `/usr/local/etc/seiji/seiji.json`. Every command that reads the config takes `--config PATH` (`-c PATH`) or the environment variable `SEIJI_CONFIG`. See [cli.md](cli.md).
- Keys are camelCase. Unknown keys are errors in every section, so a typo fails the load instead of being ignored.
- Each command reads the file once, when it starts. `seiji serve` does not reload it: restart the daemon after a change. The other commands (`seiji user add`, `seiji usage`, …) read the current file each time, so a new `seats` value applies to the next `seiji user add` at once.
- The root helpers (`seiji exec-as`, `seiji exec-drop`, `seiji kill-as`) never read the file, and neither does the root updater (`seiji updater`). `seiji tenant provision` reads it only for `isolation.userPrefix`.
- The file holds no secrets. Tokens live in the database as SHA-256 hashes. Keep the file owned by root and readable by the daemon account; Seiji never writes it.

## Validation

`Config::parse` loads the file in this order. The first failure stops the command.

| Rule | Error |
|---|---|
| The file can be read | `reading <path>` |
| The JSON parses, required keys are present, types match, no unknown keys | `parsing config`, followed by the JSON error (for example ``unknown field `seat` ``) |
| `ios.defaultModel` is a key of `ios.models` | `ios.defaultModel "<name>" is not in ios.models` |
| `android.defaultModel` is a key of `android.models` | `android.defaultModel "<name>" is not in android.models` |
| `android.consolePortRange`: the first port is even, the second is larger, and both are within 5554–5682 (the emulator's console ports) | `android.consolePortRange must be [even, larger] within 5554-5682` |
| `android.bootTimeoutSeconds` is above 0 | `android.bootTimeoutSeconds must be > 0` |
| `ios.bootTimeoutSeconds` is above 0 | `ios.bootTimeoutSeconds must be > 0` |
| `seats` is at least 1 | `seats must be >= 1` |
| `capacity.ios` and `capacity.android` are not negative | `capacity values must be >= 0` |
| `defaultQuota.monthlyMinutes` is at least 0, and `maxConcurrent`, `maxLeaseMinutes`, `idleMinutes` and `maxBuilds` (when set) are at least 1 | `defaultQuota: monthlyMinutes must be >= 0 and the other limits >= 1` |
| `listen.allowedHosts` is not empty | `listen.allowedHosts must not be empty` |
| `maestro.flowTimeoutSeconds` (when `maestro` is set), `appRetentionHours` and `maxBuildsPerUser` are above 0 | `maestro.flowTimeoutSeconds, appRetentionHours and maxBuildsPerUser must be > 0` |
| `evidence.retentionHours`, `evidence.maxRunSeconds`, `evidence.maxSteps`, `evidence.maxRunBytes` and `evidence.maxBytesPerUser` are above 0 | `evidence.retentionHours, maxRunSeconds, maxSteps, maxRunBytes and maxBytesPerUser must be > 0` |
| `axe.stepTimeoutSeconds` and `xctest.timeoutSeconds` are above 0 | `axe.stepTimeoutSeconds and xctest.timeoutSeconds must be > 0` |
| `viewer.fps` is within 1–60, `viewer.scale` within 0.1–1, `viewer.bitrateKbps` within 100–20000, `viewer.paceMaxMs` within 0–1000, and `viewer.maxViewersPerLease` and `viewer.sessionHours` are above 0 | `viewer: fps 1-60, scale 0.1-1, bitrateKbps 100-20000, paceMaxMs 0-1000, maxViewersPerLease and sessionHours must be > 0` |
| With `viewer.webrtc.enabled`, `viewer.webrtc.ports` is `[first, last]` with `0 < first <= last` | `viewer.webrtc.ports must be [first, last] with 0 < first <= last` |
| With `viewer.webrtc.enabled` and an unspecified `viewer.webrtc.bind` (`0.0.0.0`, `::`), `viewer.webrtc.candidates` is not empty | `viewer.webrtc.candidates: set the addresses that pages reach this host at` |
| `viewer.recording.retentionHours` is within 1–720 and `viewer.recording.maxBytes` is at least 64 MiB | `viewer.recording: retentionHours 1-720, maxBytes at least 67108864 (64 MiB)` |
| `viewer.recording.otlpEndpoint`, when set, starts with `https://` or `http://` | `viewer.recording.otlpEndpoint must start with https:// or http://` |
| `forward.maxPerLease` is above 0 | `forward.maxPerLease must be > 0` |
| `listen.publicUrl`, when set, starts with `https://` or `http://` | `listen.publicUrl must start with https:// or http://` |
| Every name in `adminUsers` is a valid user name (1–32 chars of `[a-z0-9-]`) | `adminUsers: "<name>" is not a valid user name (1-32 chars of [a-z0-9-])` |
| `cluster.nodeId` is 1–63 chars of `[a-z0-9-]` and does not start with `-` | `cluster.nodeId "<id>" must be 1-63 chars of [a-z0-9-], not starting with -` |
| Every entry of `cluster.advertise` is `host:port` | `cluster.advertise: "<entry>" is not host:port` |
| `cluster.publicUrl`, when set, starts with `https://` or `http://` | `cluster.publicUrl must start with https:// or http://` |
| No name in `cluster.labels` is empty | `cluster.labels: a label name must not be empty` |
| `cluster.heartbeatSeconds` is above 0 and `cluster.workerLostSeconds` is at least twice it | `cluster.heartbeatSeconds must be > 0 and cluster.workerLostSeconds at least twice it` |
| A node with `cluster.role` `"control"` has no `ios` and no `android` section | `cluster.role "control" runs no devices: remove the ios and android sections` |
| `cluster.nodeApi.listen` is `host:port` (port 0 takes a free port) | `cluster.nodeApi.listen: "<value>" is not host:port` |
| `cluster.enrollment` comes with `cluster.nodeApi` | `cluster.enrollment needs cluster.nodeApi` |
| `cluster.enrollment.listen` is `host:port` (port 0 takes a free port) | `cluster.enrollment.listen: "<value>" is not host:port` |
| `cluster.enrollment.url`, when set, is `https://` with the node id or a host of `cluster.advertise` | `cluster.enrollment.url must be https:// with a host that the node's certificate names: cluster.nodeId or a host of cluster.advertise` |
| Without `cluster.enrollment.url`, `cluster.advertise` is not empty | `cluster.enrollment needs cluster.advertise or cluster.enrollment.url` |
| `store` with `kind` `"sqlite"` (the default) has no `url`, `caFile`, `certFile` or `keyFile` | `store.url, caFile, certFile and keyFile are only for store.kind "rqlite"` |
| `store` with `kind` `"rqlite"` has a `url` | `store.url is required when store.kind is "rqlite"` |
| `store.url` starts with `https://` or `http://` | `store.url must start with https:// or http://` |
| `store.caFile`, `certFile` and `keyFile` come with an `https://` `store.url` | `store.caFile, certFile and keyFile need an https:// store.url` |
| `store.certFile` and `store.keyFile` are set together or not at all | `store.certFile and store.keyFile must be set together` |
| `storage.bucket` is 3–63 characters of `[a-z0-9.-]` and starts and ends with a letter or digit | `storage.bucket must be 3-63 chars of [a-z0-9.-], starting and ending with a letter or digit` |
| `storage.region` is a region name of `[a-z0-9-]` | `storage.region must be a region name such as "eu-west-1"` |
| `storage.endpoint`, when set, is a URL | `storage.endpoint must be a URL` |
| `storage.endpoint` is `https://`, or `http://` to `localhost` or a loopback address | `storage.endpoint must be https://, or http:// to a loopback address` |
| `storage.prefix` is empty, or of `[A-Za-z0-9/-_.]`, ends with `/`, has no leading `/` and no `//` | `storage.prefix must be empty or like "seiji/": [A-Za-z0-9/-_.], ending with /` |
| The bucket has a URL: a virtual-hosted bucket (`pathStyle` false) needs an endpoint with a host name, not an IP address | `storage: <reason>` |
| With `storage`, `maxUploadBytes` and `evidence.maxRunBytes` are at most 5 GiB, the largest object one S3 upload takes | `with storage, maxUploadBytes and evidence.maxRunBytes must be at most 5368709120 (5 GiB)` |
| `backup.keepDays` is within 1–3650 | `backup.keepDays must be 1-3650` |

Then a relative `dataDir`, `store.caFile`, `store.certFile`, `store.keyFile`, `cluster.nodeApi.caFile`, `cluster.nodeApi.certFile`, `cluster.nodeApi.keyFile`, `cluster.enrollment.caCertFile`, `cluster.enrollment.caKeyFile`, `cluster.enrollment.storeCaCertFile` or `cluster.enrollment.storeCaKeyFile` becomes absolute (see [`dataDir`](#datadir)).

Seiji does **not** check these at load time:

- Whether the second port of `android.consolePortRange` is even. Admission only uses even ports, so an odd last port is never used.
- `maxUploadBytes`. A value of `0` refuses every non-empty upload.
- Whether the paths (`android.sdkRoot`, `maestro.bin`, `axe.bin`, …) exist. `seiji doctor` finds these problems ([cli.md](cli.md#seiji-doctor)).

## `listen`

The HTTP listener of `seiji serve`. The whole section is optional.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `listen.host` | string | `"127.0.0.1"` | Address to bind. Keep `127.0.0.1` when a TLS proxy on the same host is in front ([install.md](install.md#11-put-tls-in-front)). `0.0.0.0` exposes plain HTTP on every interface. |
| `listen.port` | integer | `4780` | TCP port. |
| `listen.allowedHosts` | list of strings | `["localhost", "127.0.0.1"]` | `Host` header values that `/mcp` accepts (DNS-rebinding guard). Add the public hostname that agents use. An entry without a port matches any port; an entry with a port (`"seiji.example.com:8443"`) matches only that port. |
| `listen.publicUrl` | string | unset | Base URL that agents use to reach Seiji, for example `"https://seiji.example.com"`. It must start with `https://` or `http://`. When set, the run links in tool results (`evidence_zip`, `get_run_artifact` download links, the `export_evidence` Markdown and `report.md`) are absolute (`<publicUrl>/v1/runs/<run id>/…`). When unset, they are server-relative (`/v1/runs/<run id>/…`). The same applies to the viewer link (`<publicUrl>/view/open/<ticket>`). With an `https://` value, the viewer session cookie is `Secure` ([security.md](security.md#the-viewer)). A trailing `/` is ignored. |

A request to `/mcp` with another `Host` gets `403` and the body `Forbidden: Host header is not allowed`. The list must not be empty: the MCP library would treat an empty list as "accept every host", so `Config::parse` refuses it. The check applies only to `/mcp`, not to `POST /v1/apps` or `/healthz`.

## `dataDir`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `dataDir` | path | `"./data"` | Directory for the database, the builds, the run evidence and the runtime files. See [The data directory](#the-data-directory). |

A relative `dataDir` is resolved against the directory of the config file, not the working directory. With `-c /usr/local/etc/seiji/seiji.json` the default becomes `/usr/local/etc/seiji/./data`. On a host, set an absolute path such as `/usr/local/var/seiji`.

## `store`

Where the state lives (users, leases, builds and runs). The whole section is optional: without it, Seiji keeps the SQLite file `<dataDir>/seiji.db`, as before.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `store.kind` | `"sqlite"` or `"rqlite"` | `"sqlite"` | `sqlite`: the file `<dataDir>/seiji.db`. `rqlite`: an [rqlite](https://rqlite.io) cluster, the replicated store of a cluster ([cluster.md](design/cluster.md)). |
| `store.url` | string | unset | Only for `rqlite`, and then required: the HTTP API of an `rqlited`, usually the one on the same host, for example `"https://127.0.0.1:4001"`. It must start with `https://` or `http://`. A trailing `/` is ignored. |
| `store.caFile` | path | unset | Only for `rqlite` over `https://`: a PEM file with the CA certificates that signed rqlite's server certificate. Then Seiji trusts only these, not the system's roots. Without it, the system's roots check the server. |
| `store.certFile` | path | unset | Only for `rqlite` over `https://`, with `keyFile`: this host's client certificate (PEM), for an `rqlited` that asks for one (`-http-verify-client`). |
| `store.keyFile` | path | unset | The private key of `certFile` (PEM). |

A relative path is resolved against the directory of the config file, like `dataDir`.

`rqlited` must run with `-fk`, so that foreign keys hold as they do in the SQLite file; otherwise `Store::open` fails with `rqlite at <url> runs without foreign keys; start rqlited with -fk`. To move a host that already has a `seiji.db`, run [`seiji cluster import`](cli.md#seiji-cluster-import) once, before the first start on rqlite. How Seiji reads, writes and retries on rqlite is in [architecture.md](architecture.md#store-backends).

```json
"store": {
  "kind": "rqlite",
  "url": "https://100.101.102.103:4001",
  "caFile": "/usr/local/etc/seiji/cluster/store-ca.pem",
  "certFile": "/usr/local/etc/seiji/cluster/store.pem",
  "keyFile": "/usr/local/etc/seiji/cluster/store-key.pem"
}
```

[`seiji cluster init`](cli.md#seiji-cluster-init) and [`seiji node join`](cli.md#seiji-node-join-and-seiji-node-leave) write this section for the node's own `rqlited`: `https://<first advertise host>:4001`, which the store certificate names, with the [store CA](security.md#the-store-ca) as `caFile` and the node's store certificate (7 days, only for an `active`, `draining` or `lost` node) as the client certificate (`rqlited` runs with `-http-verify-client` and trusts only the store CA). `seiji serve` checks the store certificate every hour and renews it once fewer than 4 days are left, also at start before it opens the store. The new certificate must chain to `caFile`, be for `keyFile` and name the node, or it is refused and the old one stays; the client then reads `certFile` again at once, and `rqlited` 10.10 reloads its own copy when the file changes. `keyFile` stays the same. To renew, a node that does not hold the store CA asks the nodes in `enrollers.json` beside `certFile` (written by `node join`, updated at each renewal). A node that holds it signs its own, and writes `admitted.json` beside the store CA for when the store does not answer.

## `storage`

An S3 bucket, or a bucket of an S3-compatible server, for builds and run files, so that every node of a cluster reads them, and for the hourly [backups](#backup) of the store. The whole section is optional: without it, builds and runs stay in `dataDir` as before ([The data directory](#the-data-directory)), in a cluster a node reads only the builds it received and the runs it ran, and no backup is taken.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `storage.bucket` | string | required | The bucket's name. Seiji does not create it. |
| `storage.region` | string | required | Its region, for example `"eu-west-1"`. Requests are signed for it (AWS Signature Version 4). |
| `storage.endpoint` | string | `https://s3.<region>.amazonaws.com` | Another S3-compatible server, for example `"https://s3.example.com"`. `https://`, or `http://` only to `localhost` or a loopback address (a server on the same host, as in the tests). A path in it is kept before the bucket. |
| `storage.prefix` | string | `""` | Put before every key, for example `"seiji/"`, so that Seiji can share a bucket. |
| `storage.pathStyle` | boolean | `false` | `<endpoint>/<bucket>/<key>` instead of `<bucket>.<endpoint host>/<key>`. Most S3-compatible servers need `true`. |

The keys are `<prefix>apps/<user id>/<app id>/<file name>` for a build, `<prefix>runs/<user id>/<run id>/<path>` for each file of a run and its `manifest.json`, and `<prefix>backups/…` for the [backups](#backup). The objects are private: Seiji never hands out a bucket URL, and every download goes through a Seiji route ([security.md](security.md#builds-and-run-files-in-storage)). The rows `apps.object_key` and `runs.object_key` name them ([architecture.md](architecture.md#builds-and-run-files-in-storage)).

The credentials never go into `seiji.json`. Seiji looks for them as the AWS SDKs do, in this order, and keeps temporary ones until 5 minutes before they expire:

1. `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`, with `AWS_SESSION_TOKEN` for temporary keys, in the daemon's environment.
2. The profile `AWS_PROFILE` (else `default`) of the shared files `~/.aws/credentials` and `~/.aws/config` of the daemon account (`AWS_SHARED_CREDENTIALS_FILE`, `AWS_CONFIG_FILE` move them): `aws_access_key_id` and `aws_secret_access_key` (and `aws_session_token`), or a `credential_process`. Seiji runs the process with `sh -c` as the daemon account, waits at most 60 s, and reads the JSON it prints (`Version` 1).
3. The container endpoint: `AWS_CONTAINER_CREDENTIALS_RELATIVE_URI` (ECS) or `AWS_CONTAINER_CREDENTIALS_FULL_URI` with `AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE` or `AWS_CONTAINER_AUTHORIZATION_TOKEN` (EKS Pod Identity).
4. The instance's role through the instance metadata (IMDSv2), unless `AWS_EC2_METADATA_DISABLED=true`.

Web identity (`AWS_WEB_IDENTITY_TOKEN_FILE`) and SSO profiles are not read. A host outside AWS, such as a Mac, gets temporary credentials through [IAM Roles Anywhere](https://docs.aws.amazon.com/rolesanywhere/latest/userguide/introduction.html) with no long-lived key on it: the profile's `credential_process` runs AWS's `aws_signing_helper` with a certificate the trust anchor accepts and its key, readable only by the daemon account:

```ini
# ~seiji/.aws/config
[default]
credential_process = /usr/local/bin/aws_signing_helper credential-process --certificate /usr/local/etc/seiji/storage/cert.pem --private-key /usr/local/etc/seiji/storage/key.pem --trust-anchor-arn <trust anchor ARN> --profile-arn <profile ARN> --role-arn <role ARN>
```

A node needs `s3:PutObject`, `s3:GetObject` and `s3:DeleteObject` on the keys under `<prefix>`, and `s3:ListBucket` on the bucket so that a missing key answers `404` ([security.md](security.md#builds-and-run-files-in-storage) has the policy). Every node of a cluster uses the same section. A lifecycle rule on the bucket that deletes objects under `<prefix>apps/` and `<prefix>runs/` older than the longest retention (`appRetentionHours`, `evidence.retentionHours`) is a backstop for objects a node could not delete. Give `<prefix>backups/` its own rule, longer than `backup.keepDays`, or none: a rule on the whole prefix with the builds' retention would delete the backups after a few days.

Without credentials, or with storage unreachable, a build or a run is kept on the node's disk, as without the section, and that node uploads it later ([architecture.md](architecture.md#builds-and-run-files-in-storage)).

```json
"storage": {
  "bucket": "seiji-evidence",
  "region": "eu-west-1",
  "prefix": "seiji/"
}
```

## `backup`

The hourly backup of the store into the bucket of [`storage`](#storage). Without `storage` no backup is taken, whatever this section says. The whole section is optional.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `backup.enabled` | boolean | `true` | This node runs the hourly backup. Every node of a cluster may run it: one node takes each hour. `false` on every node stops the backups; `seiji cluster backup now` still takes one. |
| `backup.keepDays` | integer | `30` | After each backup that went through, the node that took it deletes the backups older than this many days, with their rows. A failed backup deletes nothing. Use the same value on every node. |

Every hour, the first node that claims the hour in the store's `backups` table writes the whole store as one consistent SQLite database (rqlite's backup of the node's own copy, or SQLite's `VACUUM INTO`), compressed with gzip, and uploads it as `<prefix>backups/<yyyy>/<mm>/<dd>/<hh>-<node id>.sqlite.gz` (UTC), with its SHA-256 in `<key>.sha256` beside it. The other nodes find the hour taken and upload nothing. A claim whose node stopped midway is taken over after 30 minutes; a failed backup is logged, recorded with its error, and the next hour tries again. `seiji cluster backup now` writes `…/<hh><mm><ss>-<node id>.sqlite.gz`. A backup is one upload, so a store above 5 GiB compressed cannot be backed up. [cli.md](cli.md#seiji-cluster-backup) lists them; [install.md](install.md#restore-the-store-from-a-backup) restores one.

```json
"backup": { "keepDays": 30 }
```

## `seats`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `seats` | integer | required | Maximum number of users. Must be at least 1. |

`seiji user add` refuses a new user when the count reaches `seats`: ``all <seats> seats are taken; raise `seats` in the config or remove a user``. Disabled users still take a seat. Lowering `seats` below the current count removes nobody.

## `costPerDeviceHourUsd`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `costPerDeviceHourUsd` | number | unset | Price of one device-hour in US dollars. Used only for estimates. |

When set, `budget_status` returns `estimated_cost_usd` (used minutes / 60 × rate, rounded to cents) and `seiji usage` fills the `est. USD` column. When unset, `budget_status` omits the field and `seiji usage` prints `-`.

The rate does not change what you pay AWS. An EC2 Mac dedicated host has a 24-hour minimum allocation (Apple's macOS license), and you pay for the host whether devices run or not. Use the rate to split that fixed cost between users.

## `capacity`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `capacity.ios` | integer | required | Limit of iOS simulators at the same time on this host (node). At least 0. |
| `capacity.android` | integer | required | Limit of Android emulators at the same time on this host (node). At least 0. |

Both keys are required, also when a platform is not configured. A platform without its section (`ios`, `android`) has capacity 0, whatever this value is. `list_device_models` shows only platforms with a capacity above 0. The limit counts the active leases of this node only (`leases.node_id`), so each node of a cluster has its own.

The limit is RAM-bound. Rule of thumb from the code: about 1.5 GiB of memory per iOS simulator and about 4 GiB per Android emulator. Keep `1.5 × capacity.ios + 4 × capacity.android` well below the host's memory, with room for Xcode services, Maestro (one JVM per running operation) and macOS. A full host fails `acquire_device` at once with `host is full: <in use>/<capacity> <platform> devices in use; try again later`. There is no queue.

## `defaultQuota`

The quota that `seiji user add` gives a new user for each flag you omit. Changing it does not change existing users; use `seiji user set` for them.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `defaultQuota.monthlyMinutes` | integer | required | Device-minutes per UTC calendar month. Boot time counts. `0` blocks every `acquire_device` unless `monthlyUnlimited` is true. |
| `defaultQuota.monthlyUnlimited` | boolean | `false` | When true, admission and the reaper skip the monthly budget check. Usage is still metered. |
| `defaultQuota.maxConcurrent` | integer | required | Devices one user may hold at the same time. At least 1. |
| `defaultQuota.maxLeaseMinutes` | integer | required | Longest wall-clock length of one lease, boot included. The reaper releases the lease with `max_lease_duration`. At least 1. |
| `defaultQuota.idleMinutes` | integer | required | A `ready` lease with no tool call for this long is released with `idle`. The clock starts when the device becomes ready, then restarts at each tool call. A running operation is never idle. At least 1. |
| `defaultQuota.maxBuilds` | integer | none | Builds the user may keep at the same time, uploaded and downloaded together. At least 1. Without it, the user has no build limit of its own and follows [`maxBuildsPerUser`](#maxbuildsperuser). |

`monthlyMinutes`, `maxConcurrent`, `maxLeaseMinutes` and `idleMinutes` are required. `monthlyUnlimited` defaults to `false`. `maxBuilds` is optional; leave it out so that new users follow `maxBuildsPerUser`. `Config::parse` checks the same limits, so a bad `defaultQuota` stops every command at load time. [concepts.md](concepts.md) explains how Seiji counts device-minutes and applies each limit.

## `adminUsers`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `adminUsers` | list of strings | `[]` | User names allowed to call the admin endpoints (`GET /v1/admin/users`, `PUT /v1/admin/users/{id}/limits`, `GET /v1/admin/leases`, `POST /v1/admin/leases/{lease_id}/viewer`). An admin can watch and drive any user's device ([security.md](security.md#the-viewer)). |

Authority comes only from this operator-controlled config, never from client-supplied flags. User tokens and database rows are unchanged; an admin is still an unprivileged macOS tenant. A disabled admin cannot authenticate. Names must meet the user-name rules (1–32 chars of `[a-z0-9-]`), or `Config::parse` fails with `adminUsers: "<name>" is not a valid user name`.

`GET /v1/me` includes `is_admin: true` for users in this list, so clients can show or hide the admin UI. The server enforces permission on every admin request regardless of the client.

## `isolation`

How Seiji runs host commands (`simctl`, `emulator`, `adb`, `maestro`) for a user. Required.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `isolation.mode` | `"os_user"` or `"shared"` | required | `os_user`: each user has a tenant account, and every command runs as that account through `sudo -n <helper> exec-as`. `shared`: every command runs as the daemon account; only Seiji separates users. Both work on macOS and Linux. |
| `isolation.userPrefix` | string | `"seiji-"` | Tenant account name = prefix + user name (`seiji-alice`). Used by `seiji tenant provision` and `seiji user add`. The full name may use only `[A-Za-z0-9_-]` and may not start with `-`. |
| `isolation.helper` | path | `"/usr/local/bin/seiji"` | Absolute path of the `seiji` binary that the daemon runs with `sudo -n` for `exec-as` and `kill-as`. It must match the path in `/etc/sudoers.d/seiji` ([`deploy/sudoers.seiji`](../deploy/sudoers.seiji)). |

`userPrefix` and `helper` matter only with `os_user`. The tenant group is always `seiji-tenants`; it is fixed in the code and not configurable, because the root helpers must not trust a file the daemon could change. A tenant account needs uid 501 or more on macOS and 1000 or more on Linux, and must not be an admin ([security.md](security.md#root-helper-invariants)).

> **Not tested:** running `simctl` for a tenant account that never logged in to the GUI, through `launchctl asuser`, has not been tested on a real host, nor an Android emulator as a tenant account on a real Linux host. Run `seiji doctor <user>` before you give out tokens. If it fails at `create` or `boot`, set `isolation.mode` to `"shared"`. [security.md](security.md) explains what you give up.

Changing the mode does not change existing users. A user added under `shared` has no tenant account and fails under `os_user` with `user "<name>" has no tenant account`. Remove and add such users again after you switch.

## `ios`

Optional. Without it, iOS is not offered: `acquire_device` with `platform: "ios"` fails with `ios is not available on this host`.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `ios.models` | object | required | Map of model name → model. The names are what agents pass as `model` and see in `list_device_models`. They go into the [model catalog](concepts.md#the-model-catalog). Without a `cluster` section, `seiji serve` writes them at every start, and they replace the catalog's models of the same names; a model only the catalog has stays. With a `cluster` section they only fill an empty catalog, and after that `seiji cluster models` edits it ([cli.md](cli.md#seiji-cluster-models)). |
| `ios.models.<name>.deviceType` | string | required | Simulator device type identifier, for example `com.apple.CoreSimulator.SimDeviceType.iPhone-16`. List them with `xcrun simctl list devicetypes`. |
| `ios.models.<name>.runtime` | string | required | Simulator runtime identifier, for example `com.apple.CoreSimulator.SimRuntime.iOS-18-5`. List them with `xcrun simctl list runtimes`. |
| `ios.defaultModel` | string | required | Model used when `acquire_device` has no `model`. Must be a key of `ios.models`. The host must also offer it (it is in the catalog and the host runs it); otherwise `list_device_models` shows no default and `acquire_device` without `model` fails with `ios model "<name>" is not available on this host; available: [...]`. |
| `ios.bootTimeoutSeconds` | integer | `180` | Time limit of `xcrun simctl bootstatus <udid> -b`, which boots the simulator and waits until it is ready. Above 0. |
| `ios.stopPushDaemon` | boolean | `true` | After boot, stop the simulator's push daemon with `xcrun simctl spawn <udid> launchctl bootout system/com.apple.apsd`. Where the host cannot give a simulator its push certificate, as for a tenant account that never logged in (`Failed to create reference key.` in the device log), `apsd` reconnects several times a second and floods `cfprefsd`, which every app waits on: on one production host its errors fell from about 1500 to 1 a second. In a local test, `simctl push` (Seiji's `push_notification`) reached the device's notification system with `apsd` stopped as with it running. Turn it off only for apps that must get real remote notifications from APNs, on a host where the simulator can. A failure to stop it is logged as `cannot stop the push daemon` and the boot goes on. |

For each lease Seiji runs `xcrun simctl create seiji-<lease id> <deviceType> <runtime>` and deletes the simulator at release. Screen input and the accessibility tree on iOS go through AXe ([`axe`](#axe)); everything else is native `xcrun simctl`.

## `android`

Optional. Without it, Android is not offered.

> **Not tested:** Android emulators on an EC2 Mac (Hypervisor.framework on bare metal) have not been verified. Run `seiji doctor <user> --platform android` first.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `android.sdkRoot` | path | required | Android SDK root. Seiji runs `<sdkRoot>/emulator/emulator` and `<sdkRoot>/platform-tools/adb`. |
| `android.avdHome` | path | required | Directory of the AVDs, passed as `ANDROID_AVD_HOME`. Emulators run with `-read-only`, so Seiji never writes it. Under `os_user` it must be readable by the `seiji-tenants` group. |
| `android.models` | object | required | Map of model name → model. Goes into the model catalog as `ios.models` does. |
| `android.models.<name>.avd` | string | required | AVD name in `avdHome`, for example `pixel_8_api_35`. |
| `android.defaultModel` | string | required | Model used when `acquire_device` has no `model`. Must be a key of `android.models`, and offered by the host, as `ios.defaultModel`. |
| `android.consolePortRange` | `[first, last]` | `[5600, 5640]` | Even console ports Seiji may give to emulators. The first port must be even, the last larger, and both within 5554–5682. |
| `android.bootTimeoutSeconds` | integer | `240` | How long Seiji polls `adb -s emulator-<port> shell getprop sys.boot_completed` (every 2 s) for `1`. Above 0. |
| `android.emulatorArgs` | list of strings | `["-gpu", "swiftshader_indirect", "-no-audio", "-no-boot-anim"]` | Extra emulator flags. The default renders on the CPU, which works on a headless host. A value replaces the whole list. |

For each lease Seiji starts:

```sh
<sdkRoot>/emulator/emulator -avd <avd> -port <console port> -read-only -no-window -no-snapshot-save <emulatorArgs...>
```

The device id is `emulator-<console port>`. Each emulator uses its console port and the next odd port (adb). Admission takes the first even port in the range that no active lease uses and that is free on `127.0.0.1` together with the port after it. The range gives `(last - first) / 2 + 1` slots (21 with the default). Make it at least `capacity.android`, or admission fails with `no free emulator console port in android.consolePortRange`. The range must stay inside the emulator's console ports, 5554 to 5682.

All emulators share one adb server on port 5037, because Maestro hardcodes that port. `adb devices` on the host lists every user's emulators.

## `maestro`

Optional. Only `run_flow` and `inspect_screen` on Android need Maestro. Without the section, both fail with ``Maestro is not configured on this host (`maestro` in seiji.json)``, and `seiji doctor` skips its `maestro --version` step. iOS runs (`run_actions`, `run_xctest`) and `inspect_screen` on iOS do not use Maestro.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `maestro.bin` | path | `"/opt/maestro/bin/maestro"` | The Maestro CLI. Under `os_user` every tenant account must be able to read and run it. |
| `maestro.javaHome` | path | unset | Passed as `JAVA_HOME` to Maestro. Set it: tenant accounts have no shell profile, and their `PATH` is fixed (see [Environment of host commands](#environment-of-host-commands)). Example: `/opt/homebrew/opt/openjdk@17`. |
| `maestro.flowTimeoutSeconds` | integer | `600` | Time limit of one `run_flow`. On timeout Seiji kills Maestro's process group; the run is `failed` with the verdict `the flow timed out (maestro.flowTimeoutSeconds)`. Above 0. |

Seiji does not use `maestro mcp`. It hardcodes the iOS XCTest port 22087 (`McpMaestroSessionManager.DEFAULT_XCTEST_PORT`), so two iOS simulators on one host would collide. Seiji runs `maestro --device <id> --driver-host-port <driver port> test|hierarchy` once per operation, with a driver port per lease that the OS picks. `inspect_screen` on Android (`maestro hierarchy`) has a fixed 120 s limit.

## `axe`

Optional section. [AXe](https://github.com/cameroncooke/AXe) drives iOS simulators through the accessibility tree: the taps, typing, gestures and buttons of `run_actions`, and the tree of `inspect_screen` (`axe describe-ui`). Install it with `brew install cameroncooke/axe/axe` ([install.md](install.md#axe)).

| Key | Type | Default | Meaning |
|---|---|---|---|
| `axe.bin` | path | `"/opt/homebrew/bin/axe"` | The AXe CLI. Under `os_user` every tenant account must be able to read and run it. |
| `axe.stepTimeoutSeconds` | integer | `60` | Time limit of one AXe command: one tap, one `type`, one swipe, one `describe-ui`. On timeout the step fails with `<what> timed out` (for example `tap timed out`). Above 0. |

Seiji runs every AXe command as `<axe.bin> --output json <command> … --udid=<udid>`, with each value in the `--key=value` form, so a value that starts with `-` never becomes a flag. Typed text never appears on a command line: Seiji writes it to a daemon-owned file in `<dataDir>/run/` and passes that file as stdin to `axe type --stdin`.

## `evidence`

Optional section. Every run (`run_actions`, `run_flow`, `run_xctest`) keeps its evidence under `<dataDir>/runs/<user id>/<run id>/` ([The data directory](#the-data-directory)), and with [`storage`](#storage) in the bucket once it ended. These keys bound how much and for how long.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `evidence.retentionHours` | integer | `168` (7 days) | The reaper deletes a run (its row and its directory) this many hours after it ended. After that, the run is gone from `list_runs` and `get_run` fails with `no run "<run id>" for you`. Above 0. |
| `evidence.maxBytesPerUser` | integer | `5368709120` (5 GiB) | Evidence one user may keep, all runs together, counting the budget that running runs reserve. When it is reached, a new run fails before it starts with `evidence quota full: <held> of <maxBytesPerUser> bytes kept or reserved by running runs; runs expire <retentionHours>h after they end`. Above 0. |
| `evidence.maxRunBytes` | integer | `2147483648` (2 GiB) | Files one run may keep. Above 0; at most 5 GiB with [`storage`](#storage). |
| `evidence.maxRunSeconds` | integer | `1800` | Time limit of one `run_actions` call, all steps included. A step that runs past it fails with `the run reached evidence.maxRunSeconds`. When the limit falls between steps, the rest are skipped and the run is `failed` with `<P> of <N> steps ran: the run reached evidence.maxRunSeconds`. Above 0. |
| `evidence.maxSteps` | integer | `200` | Most actions in one `run_actions` call. More fail with `run_actions takes 1-<maxSteps> actions`. Above 0. |

The byte budget of one run is the smaller of `evidence.maxRunBytes` and what is left of `evidence.maxBytesPerUser`, after the user's kept runs and the budgets reserved by the user's running runs. A run reserves its budget when it starts and releases the reservation when it ends; then its real size counts. `app.log` may use at most half of the budget; past that Seiji cuts the file and adds the warning `app.log was cut to <N> bytes`. The files of the run are then copied until the budget is spent. A file that does not fit is not kept: the manifest lists it under `dropped`.

The budget applies only at the end of the run. While the run executes, the screen recording and the log stream grow on disk without a limit, in the lease dir and in `<dataDir>/runs/…/app.log`.

`evidence.maxRunSeconds` does not apply to `run_flow` (`maestro.flowTimeoutSeconds`) or `run_xctest` (`xctest.timeoutSeconds`).

On a host, plan the disk for `seats × evidence.maxBytesPerUser` (50 GiB with ten seats and the default). With [`storage`](#storage), a run's files leave the disk when they reach the bucket, and the bucket holds at most that much; `maxBytesPerUser` counts the same bytes there.

## `xctest`

Optional section.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `xctest.enabled` | boolean | `true` | Offers `run_xctest`. When `false`, `run_xctest` fails with `run_xctest is turned off on this host (xctest.enabled)`. Turn it off when you do not want users to run their own test code on the host ([security.md](security.md)). |
| `xctest.timeoutSeconds` | integer | `3600` | Time limit of one `run_xctest`: unpacking the bundle, `xcodebuild test-without-building` and the `xcresulttool` exports. On timeout the run is `failed` with the verdict `xcodebuild timed out (xctest.timeoutSeconds)`. Above 0. |

`run_xctest` runs the bundle with `/usr/bin/xcrun xcodebuild test-without-building` and reads the result bundle with `/usr/bin/xcrun xcresulttool`. Both come with Xcode ([install.md](install.md#xcode-and-the-ios-runtime)).

## `viewer`

Optional section. The viewer shows a lease's screen live in a browser or in Tern, and can send taps, swipes, typing and buttons to it ([tern.md](tern.md), [security.md](security.md#the-viewer)). It works on iOS simulators only. A viewer link comes from `share_screen`, `POST /v1/leases/{lease_id}/viewer`, or for an admin `POST /v1/admin/leases/{lease_id}/viewer` ([mcp.md](mcp.md)).

| Key | Type | Default | Meaning |
|---|---|---|---|
| `viewer.simBin` | path | `"/usr/local/bin/seiji-sim"` | The screen helper, built from `sim/` ([install.md](install.md#3-build-and-install-the-binary)). Under `os_user` every tenant account must be able to read and run it. |
| `viewer.fps` | integer | `30` | Highest frames per second of the stream. A still screen sends none. 1–60. An admin can change it for every stream while Seiji runs ([mcp.md](mcp.md#get-v1adminviewer-put-v1adminviewer)): 60 is smoother and lowers the frame age by about 8 ms on average, at more bandwidth; a viewer that falls behind gets every other frame. |
| `viewer.scale` | number | `0.5` | Frame scale. `0.5` halves each side of the simulator's pixels. 0.1–1. |
| `viewer.bitrateKbps` | integer | `2500` | Target H.264 bitrate in kbit/s, for the `balanced` preset. A congested viewer lowers it for a while ([mcp.md](mcp.md#the-stream)). 100–20000. |
| `viewer.maxViewersPerLease` | integer | `4` | Viewer pages that may stream one lease at the same time. One more gets `429` `full`. Above 0. |
| `viewer.sessionHours` | integer | `12` | Longest life of a viewer session (and of its cookie). A session also ends when its lease ends. Above 0. |
| `viewer.paceMaxMs` | integer | `80` | The longest a touch move or lift waits to keep a gesture's own spacing when the link delivered its points late or bunched ([mcp.md](mcp.md#gesture-timing)). Higher keeps more of a jittery swipe's speed and adds more input delay; `0` sends every point at once. 0–1000. An admin can change it while Seiji runs. |
| `viewer.webrtc.enabled` | boolean | `false` | Pages may take the stream and send their input over WebRTC (UDP) instead of the WebSocket. See below. |
| `viewer.webrtc.bind` | IP address | `"0.0.0.0"` | The address the WebRTC UDP sockets bind to. |
| `viewer.webrtc.ports` | `[first, last]` | `[50000, 50099]` | The UDP ports, one for each open WebRTC session. When all are in use, a page stays on the WebSocket. |
| `viewer.webrtc.candidates` | list of IP addresses | `[]` | The addresses pages reach this host at, sent to the page as ICE host candidates. Empty: `bind` (which must then be a specific address). |
| `viewer.recording.enabled` | boolean | `false` | Record every watched lease from the start: the screen, every input with its stages, stalls and the app's log ([mcp.md](mcp.md#session-recordings)). An admin can turn it on and off while Seiji runs. |
| `viewer.recording.retentionHours` | integer | `72` | The reaper deletes a recording this long after it ended. 1–720. |
| `viewer.recording.maxBytes` | integer | `21474836480` (20 GiB) | The most all recordings may take together. The recording that passes it stops there, and no new one starts until the reaper frees space. At least 64 MiB. A recorded viewer at 60 fps takes about 300 MB an hour. |
| `viewer.recording.otlpEndpoint` | URL | none | An OTLP/HTTP collector, for example `http://127.0.0.1:4318`: Seiji also posts every recording's spans to `<url>/v1/traces`. Without it the spans stay in the recording's `spans.jsonl`. |

Seiji runs one helper process for each watched lease, however many viewers watch it: `<viewer.simBin> session --udid <udid> --fps <fps> --scale <scale> --bitrate <bits per second>`, through `Runner` as the user's account. It starts with the first viewer and stops when the last one leaves or the lease ends. It also carries the viewers' touches, keys and buttons. Higher `fps`, `scale` and `bitrateKbps` cost more bandwidth for each viewer; encoding runs on the Mac's media engine.

Before this version the viewer streamed JPEG and took `viewer.quality`. That key no longer exists: remove it from `seiji.json`, or the config does not load.

### WebRTC

With `viewer.webrtc.enabled`, the page offers a WebRTC session over its WebSocket. Seiji answers it on one UDP port from `ports`, with a candidate for each address in `candidates`. The page then gets the stream as H.264 over SRTP and sends its input on a data channel, while the WebSocket keeps the replies and the presets. The page asks the browser to play each frame at once, without a jitter buffer.

Turn it on only after you measure your users' links. On an emulated link of 150 ms round trip and 4 Mbit/s (a real simulator, Chrome in Tern), the frame age at p50 and p90 and the frames per second were:

| Link | WebSocket | WebRTC |
|---|---|---|
| Clean | 131 / 225 ms, 22 fps | 112 / 132 ms, 26 fps |
| ±60 ms jitter, 0.3 % loss | 132 / 245 ms, 18 fps | 154 / 842 ms, 13 fps |
| ±20 ms jitter, 2 % loss | 150 / 401 ms, 19 fps | 128 / 700 ms, 11 fps |

WebRTC wins on a clean link and loses on a bad one. Seiji sends no FEC (`str0m` has none for video), so a lost packet costs a retransmission and holds back the frames after it for a round trip. Jitter also makes the bandwidth estimate fall, and with it the bitrate. The WebSocket's own flow control copes better with both.

Seiji is ICE-lite and uses no STUN or TURN server: the page must reach one of `candidates` over UDP, on the ports in `ports`. When it cannot (the ports are closed, the page is behind a proxy that carries only HTTPS), the page stays on the WebSocket after 10 s and says nothing. On EC2, `candidates` is the instance's public address (or its private one, for pages that reach it over a VPN), and the security group must allow UDP on `ports` from the pages' networks ([install.md](install.md#webrtc)).

```json
"viewer": { "webrtc": { "enabled": true, "ports": [50000, 50099], "candidates": ["203.0.113.10"] } }
```

## `forward`

Optional section. `seiji forward` opens a tunnel from a lease's host to a port on the developer's machine, so the device reaches Metro or another dev server there ([apps.md](apps.md#run-your-dev-server-with-seiji-forward)). The route is `GET /v1/leases/{lease_id}/forward` ([mcp.md](mcp.md#get-v1leaseslease_idforward)).

| Key | Type | Default | Meaning |
|---|---|---|---|
| `forward.enabled` | boolean | `true` | Offers tunnels. When `false`, the route answers `403` with `forwarding is off on this server`. Turn it off when tenants must not share the host's loopback ([security.md](security.md#tunnels-seiji-forward)). |
| `forward.maxPerLease` | integer | `4` | Tunnels open on one lease at the same time, for example one for each app's Metro. One more gets `429` with `this lease already has <maxPerLease> tunnels open`. Above 0. |

Each tunnel listens on a new port on `127.0.0.1`, which the OS picks. It ends when the client closes it, the lease ends or the daemon stops. While it is open, it counts as activity on the lease every 60 s.

## `maxUploadBytes`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `maxUploadBytes` | integer | `1073741824` (1 GiB) | Largest build. At most 5 GiB with [`storage`](#storage). |

`POST /v1/apps` checks the size while it streams the body. Past the limit it stops, deletes the partial file and answers `413` with `upload exceeds maxUploadBytes (<maxUploadBytes> bytes)`.

`install_app` with a `url` applies the same limit to the download: `download exceeds <maxUploadBytes> bytes`. The download also has a 600 s time limit and follows at most 5 redirects, all of them `https`. A failed download leaves no file.

## `appRetentionHours`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `appRetentionHours` | integer | `72` | The reaper deletes a build (uploaded or downloaded) this many hours after it arrived. After that, its `app_id` fails with `no uploaded app "<app_id>"`. At least 1. |

The reaper checks every 15 s. A build already installed on a device stays on that device until the lease ends.

## `maxBuildsPerUser`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `maxBuildsPerUser` | integer | `10` | Builds a user may keep at the same time, uploaded and downloaded together, when its quota has no `maxBuilds`. At least 1. |

`maxBuildsPerUser` is the default. A user's own `maxBuilds` overrides it: set it with `seiji user add|set --max-builds N` ([cli.md](cli.md#seiji-user)) or `max_builds` in `PUT /v1/admin/users/{id}/limits` ([mcp.md](mcp.md#put-v1adminusersidlimits)). Give a service user, one account that many agents share, a higher limit than a person. `--max-builds default` returns the user to `maxBuildsPerUser`. A change applies to the next upload.

When the user already keeps its limit of builds, `POST /v1/apps` answers `429` and `install_app` with a `url` fails, both with `you already keep <N> builds, the limit is <limit>; they expire <appRetentionHours>h after upload`. Builds leave the count when the reaper deletes them after `appRetentionHours`, or earlier when the user deletes one with `DELETE /v1/apps/{app_id}` ([mcp.md](mcp.md#delete-v1appsapp_id)). `GET /v1/me` (`quota.maxBuilds`, `app_retention_hours`) and `budget_status` (`max_builds`, `app_retention_hours`) report the user's limit and the retention.

## `cluster`

This host as a node of a cluster ([design/cluster.md](design/cluster.md)). Optional. Without it the host is the single node `local` with the defaults below: it writes its `nodes` row and heartbeat, and its leases have `node_id` `local`.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `cluster.nodeId` | string | required in the section | The node's id in every table (`nodes.id`, `leases.node_id`). Unique in the cluster and stable: a lease belongs to the node that runs its device. 1–63 chars of `[a-z0-9-]`. |
| `cluster.role` | `"device"` or `"control"` | `"device"` | `device` runs simulators and emulators. `control` runs no devices: it must have no `ios` and no `android` section. |
| `cluster.advertise` | list of `host:port` | `[]` | Addresses other nodes reach this node's node API on, in order of preference: the port is `cluster.nodeApi.listen`'s. Published in the node's row. The node's certificate names their hosts. A peer dials them in order, the one that answered last first; when both nodes carry a `site` label, a peer of the same site tries the site-local ones (private and link-local IPs, `.local` and `.lan` names) first and a peer of another site last. |
| `cluster.publicUrl` | string | `listen.publicUrl` | The node's own base URL, for viewer and forward links: the viewer links of its leases point there, the forward route of another node redirects there, and the viewer cookie is `Secure` when it starts with `https://`. Published in the node's row (empty when neither is set). In a cluster, give each device node its own hostname. |
| `cluster.labels` | object of strings | `{}` | Free key-value pairs, for example `{"site": "lab"}`. Published in the node's capabilities. `acquire_device` with `labels` places a lease only on a node that carries them; `site` also orders the addresses a peer dials. |
| `cluster.heartbeatSeconds` | integer | `5` | How often the node writes its row: capabilities, commit, `heartbeat_at` from the database clock. It reads the model catalog at each beat, and probes the host again when the catalog changed. Above 0. |
| `cluster.workerLostSeconds` | integer | `60` | A node without a heartbeat for this long counts as lost. Placement and `list_device_models` skip a node whose heartbeat is not younger; `seiji cluster status` counts the nodes with a fresher heartbeat. The lost-node job of this node marks such a node `lost` and ends its leases as `worker_lost`; this node fences itself when no heartbeat of its own reached the store for this long minus `heartbeatSeconds` ([concepts.md](concepts.md#lost-nodes)). Use the same value on every node. At least twice `heartbeatSeconds`. |
| `cluster.nodeApi` | object | absent | The node API between nodes ([security.md](security.md#the-cluster-ca-and-the-node-api)). Without it the node serves no node API and cannot reach another node's leases; a single host runs as before. |
| `cluster.nodeApi.listen` | `host:port` | `"0.0.0.0:4781"` | Where the node API listens: HTTPS with client certificates required. Allow the port only from the other nodes' addresses. |
| `cluster.nodeApi.caFile` | path | required in `nodeApi` | The cluster's root CA certificate (`root-ca.pem` of [`seiji cluster ca init`](cli.md#seiji-cluster-ca-init)). The only issuer the node API trusts, for peers that call it and for peers it calls. |
| `cluster.nodeApi.certFile` | path | required in `nodeApi` | This node's certificate, then the enrollment CA's certificate (PEM). |
| `cluster.nodeApi.keyFile` | path | required in `nodeApi` | This node's private key (PEM). Readable only by the daemon account. |
| `cluster.enrollment` | object | absent | Only with `nodeApi`, on a node of either role: this node holds the enrollment CA. It serves the [enrollment endpoint](security.md#joining-a-cluster), where new hosts join with a join token, signs renewed certificates on its node API (`POST /node/v1/renew`), and makes the join commands of [`seiji cluster token create`](cli.md#seiji-cluster-token). [`seiji cluster init`](cli.md#seiji-cluster-init) sets it on the cluster's first node; a cluster that starts on a device node enrolls the others there ([security.md](security.md#which-nodes-hold-the-enrollment-ca)). At start, the node records its own certificate in `node_certs`, so that `seiji cluster remove` revokes it too. |
| `cluster.enrollment.listen` | `host:port` | `"0.0.0.0:4782"` | Where the enrollment endpoint listens: HTTPS with this node's certificate (`nodeApi.certFile`) and the root CA after it, and no client certificate. Its own listener, not the node API's. Allow the port from the networks new hosts join from. |
| `cluster.enrollment.caCertFile` | path | required in `enrollment` | The enrollment CA's certificate (`enrollment-ca.pem` of [`seiji cluster ca init`](cli.md#seiji-cluster-ca-init)). Read at each signing, so a replaced file takes effect without a restart. |
| `cluster.enrollment.caKeyFile` | path | required in `enrollment` | The enrollment CA's private key (`enrollment-ca-key.pem`). Readable only by the daemon account: whoever reads it can add nodes. |
| `cluster.enrollment.storeCaCertFile` | path | required in `enrollment` | The store CA's certificate (`store-ca.pem` of [`seiji cluster ca init`](cli.md#seiji-cluster-ca-init)), sent with each store certificate. Read at each signing. |
| `cluster.enrollment.storeCaKeyFile` | path | required in `enrollment` | The store CA's private key (`store-ca-key.pem`): it signs the store certificates of `active` and `draining` nodes. Readable only by the daemon account: whoever reads it can reach the store. |
| `cluster.enrollment.url` | string | `https://<first advertise host>:<listen port>` | The enrollment URL that join commands name. Its host must be one of this node's certificate names: `cluster.nodeId` or a host of `cluster.advertise`. Set it when hosts reach the endpoint through another port, for example a Kubernetes Service. |
| `cluster.updates` | object | the defaults below | How a new release [rolls out](concepts.md#rollouts) over the cluster. The node whose updater finds a release first writes these values into its rollout, and every node follows the rollout's values: set the same ones on every node. |
| `cluster.updates.mode` | `"approve"` or `"auto"` | `"approve"` | `approve`: a new rollout waits for [`seiji cluster update approve`](cli.md#seiji-cluster-update). `auto`: it starts at once. |
| `cluster.updates.canary` | list of node ids | `[]` | The nodes that update first, in this order; ids not in the cluster are left out. Empty: the `active` node with the fewest active leases goes first and is the one canary (a drained node would soak without leases). The other nodes follow by fewest active leases, then id. |
| `cluster.updates.soakMinutes` | integer | `30` | How long a canary runs the new release, healthy, `active` and taking leases, before the next node's turn; a restart of its daemon starts the soak again. `0` for no soak. |
| `cluster.updates.drainMaxMinutes` | integer | `60` | With `healthSeconds`: how long the node in turn may go without its updater asking before any node pauses the rollout and takes the turn back (its updater stopped, or the node is gone), and how long the next node may go without taking its turn before any node pauses the rollout. An update never ends a lease: while its updater asks (outside `windowHours` too), a node keeps its turn and drains until its last lease ends, however long that takes. Above 0. |
| `cluster.updates.healthSeconds` | integer | `300` | How long a node has, from the moment it was last told it may restart (right before the updater's restart), to heartbeat with the release's commit; after that any node pauses the rollout, and the node keeps the turn and its drain until it heartbeats again. A healthy node also stays drained this long, and passes the turn on only after it: its updater's own health check may still put the old version back. Set it longer than the updater's `healthTimeoutSeconds` plus the time a restart takes. Above 0. |

```json
"cluster": {
  "nodeId": "mac-a",
  "role": "device",
  "advertise": ["mac-a.example.internal:4781"],
  "publicUrl": "https://seiji-mac-a.example.com",
  "labels": { "site": "lab" },
  "nodeApi": {
    "listen": "0.0.0.0:4781",
    "caFile": "/usr/local/etc/seiji/cluster/root-ca.pem",
    "certFile": "/usr/local/etc/seiji/cluster/node.pem",
    "keyFile": "/usr/local/etc/seiji/cluster/node-key.pem"
  }
}
```

A node writes its own certificate and key: every hour `seiji serve` reads the expiry of `nodeApi.certFile`, and when less than 10 days are left it makes a new key and gets a new certificate (from itself with `cluster.enrollment`, else from an active node that holds the enrollment CA, over the node API). It writes the key to `<keyFile>.next` (mode `600`), then `certFile` (mode `644`), each through a new file and a rename in the same directory, then renames the key over `keyFile`; the daemon account must be able to write that directory. When a crash stops it in between, the next start puts the key that matches `certFile` in place. The node API and the enrollment endpoint take the new files within 5 s, without a restart. [`seiji cluster init`](cli.md#seiji-cluster-init) and [`seiji node join`](cli.md#seiji-node-join-and-seiji-node-leave) write the first files into `<config dir>/cluster/` (`root-ca.pem`, `node.pem`, `node-key.pem`, the store's files, and the enrollment and store CAs on the first node), a directory the daemon account owns; on Linux, the unit they install lets the daemon write it and `dataDir`.

```json
"cluster": {
  "nodeId": "control-1",
  "role": "control",
  "advertise": ["control-1.example.internal:4781"],
  "nodeApi": {
    "caFile": "/usr/local/etc/seiji/cluster/root-ca.pem",
    "certFile": "/usr/local/etc/seiji/cluster/node.pem",
    "keyFile": "/usr/local/etc/seiji/cluster/node-key.pem"
  },
  "enrollment": {
    "listen": "0.0.0.0:4782",
    "caCertFile": "/usr/local/etc/seiji/cluster/enrollment-ca.pem",
    "caKeyFile": "/usr/local/etc/seiji/cluster/enrollment-ca-key.pem",
    "storeCaCertFile": "/usr/local/etc/seiji/cluster/store-ca.pem",
    "storeCaKeyFile": "/usr/local/etc/seiji/cluster/store-ca-key.pem"
  }
}
```

A control node in a container ([`seiji cluster run-control`](cli.md#seiji-cluster-run-control)) writes the same section, with the enrollment CA and both keys where the secret is mounted, so they never land on the data volume:

```json
"enrollment": {
  "listen": "0.0.0.0:4782",
  "caCertFile": "/run/secrets/seiji-ca/enrollment-ca.pem",
  "caKeyFile": "/run/secrets/seiji-ca/enrollment-ca-key.pem",
  "storeCaCertFile": "/data/etc/cluster/store-ca.pem",
  "storeCaKeyFile": "/run/secrets/seiji-ca/store-ca-key.pem"
}
```

## Full example

This is [`deploy/seiji.example.json`](../deploy/seiji.example.json): ten seats, `os_user` isolation, two iOS models and one Android model.

```json
{
  "listen": {
    "host": "0.0.0.0",
    "port": 4780,
    "allowedHosts": ["localhost", "127.0.0.1", "seiji.example.com"],
    "publicUrl": "https://seiji.example.com"
  },
  "dataDir": "/usr/local/var/seiji",
  "seats": 10,
  "costPerDeviceHourUsd": 0.75,
  "capacity": { "ios": 12, "android": 6 },
  "defaultQuota": {
    "monthlyMinutes": 1200,
    "maxConcurrent": 2,
    "maxLeaseMinutes": 60,
    "idleMinutes": 15
  },
  "adminUsers": [],
  "isolation": {
    "mode": "os_user",
    "userPrefix": "seiji-",
    "helper": "/usr/local/bin/seiji"
  },
  "ios": {
    "models": {
      "iphone-16": {
        "deviceType": "com.apple.CoreSimulator.SimDeviceType.iPhone-16",
        "runtime": "com.apple.CoreSimulator.SimRuntime.iOS-18-5"
      },
      "ipad-air": {
        "deviceType": "com.apple.CoreSimulator.SimDeviceType.iPad-Air-11-inch-M3",
        "runtime": "com.apple.CoreSimulator.SimRuntime.iOS-18-5"
      }
    },
    "defaultModel": "iphone-16"
  },
  "android": {
    "sdkRoot": "/opt/android-sdk",
    "avdHome": "/opt/android-avd",
    "models": {
      "pixel-8": { "avd": "pixel_8_api_35" }
    },
    "defaultModel": "pixel-8"
  },
  "axe": {
    "bin": "/opt/homebrew/bin/axe",
    "stepTimeoutSeconds": 60
  },
  "evidence": {
    "retentionHours": 168,
    "maxBytesPerUser": 5368709120,
    "maxRunBytes": 2147483648,
    "maxRunSeconds": 1800,
    "maxSteps": 200
  },
  "xctest": {
    "timeoutSeconds": 3600
  },
  "viewer": {
    "simBin": "/usr/local/bin/seiji-sim",
    "fps": 30,
    "scale": 0.5,
    "bitrateKbps": 2500,
    "maxViewersPerLease": 4,
    "sessionHours": 12,
    "paceMaxMs": 80,
    "webrtc": {
      "enabled": false,
      "bind": "0.0.0.0",
      "ports": [50000, 50099],
      "candidates": ["203.0.113.10"]
    }
  },
  "forward": {
    "enabled": true,
    "maxPerLease": 4
  },
  "maestro": {
    "bin": "/opt/maestro/bin/maestro",
    "javaHome": "/opt/homebrew/opt/openjdk@17",
    "flowTimeoutSeconds": 600
  }
}
```

With a TLS proxy on the same host, change `listen.host` to `"127.0.0.1"`.

The smallest valid file, for a laptop in shared mode with iOS only:

```json
{
  "seats": 1,
  "capacity": { "ios": 2, "android": 0 },
  "defaultQuota": { "monthlyMinutes": 6000, "maxConcurrent": 2, "maxLeaseMinutes": 120, "idleMinutes": 15 },
  "isolation": { "mode": "shared" },
  "ios": {
    "models": {
      "iphone-16": {
        "deviceType": "com.apple.CoreSimulator.SimDeviceType.iPhone-16",
        "runtime": "com.apple.CoreSimulator.SimRuntime.iOS-18-5"
      }
    },
    "defaultModel": "iphone-16"
  }
}
```

## Environment variables

| Variable | Read by | Effect |
|---|---|---|
| `SEIJI_CONFIG` | every command that takes `--config` | Path of the config file. `--config` wins over it. `sudo` drops it (`env_reset`), so pass `-c` to commands you run with `sudo`. The container image sets `/data/etc/seiji.json`, where `seiji cluster run-control` writes the control node's config. |
| `SEIJI_NODE_ID`, `SEIJI_ADVERTISE`, `SEIJI_CA_DIR`, `SEIJI_BASE_CONFIG` | `seiji cluster run-control` | `--node-id`, `--advertise` (comma-separated), `--ca-dir` and `--base-config` ([cli.md](cli.md#seiji-cluster-run-control)). Only the first start reads them into the config; a later start checks that the node id and the addresses are still the config's. |
| `SEIJI_RESTORE`, `SEIJI_RESTORE_SHA256` | `seiji cluster run-control` | `--restore` and `--sha256`: a backup to load into a new rqlite on a later start whose `<dataDir>/rqlite` is empty or missing ([install.md](install.md#a-first-node-in-a-container-or-in-kubernetes)). Set them for one start, then remove them. |
| `SEIJI_IMPORT`, `SEIJI_IMPORT_NODE` | `seiji cluster run-control` | `--import` and `--import-node`: a single host's `seiji.db` on the volume, which the first start loads into the new store instead of adding the first admin, and the node id that host joins with, which gets its leases and builds ([install.md](install.md#move-a-single-host-into-the-cluster)). Set them for the first start, then remove them: a later start with them is refused. |
| `RUST_LOG` | `seiji serve`, `seiji doctor`, `seiji updater` | Log filter ([`tracing` `EnvFilter`](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html) syntax). Default `seiji=info`. Use `seiji=debug` for more detail, or `seiji=info,rmcp=warn` to also see the MCP library's warnings, such as rejected `Host` headers. The launchd plists set `seiji=info`. |
| `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`, `AWS_PROFILE`, `AWS_CONFIG_FILE`, `AWS_SHARED_CREDENTIALS_FILE`, `AWS_CONTAINER_*`, `AWS_EC2_METADATA_DISABLED` | `seiji serve`, with [`storage`](#storage) | Where the bucket's credentials come from ([`storage`](#storage)). |

## Environment of host commands

Seiji controls the environment of every command it runs for a user:

| Mode | Environment |
|---|---|
| `os_user` | `exec-drop` clears the environment. The command gets `HOME` (the tenant account's home), `USER` and `LOGNAME` (the account), `SHELL=/bin/zsh` (`/bin/sh` on Linux), `PATH=/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin`, and the variables below. It starts in its lease dir or the account's home. |
| `shared` | The daemon's own environment without its `AWS_*` variables (the [`storage`](#storage) credentials), with `PATH` set to the same fixed value, plus the variables below. |

| Command | Extra variables |
|---|---|
| `maestro` | `MAESTRO_CLI_NO_ANALYTICS=1`, `MAESTRO_CLI_ANALYSIS_NOTIFICATION_DISABLED=true`, `MAESTRO_DISABLE_UPDATE_CHECK=true`, `JAVA_HOME` (when `maestro.javaHome` is set), `ANDROID_HOME` (when `android` is set) |
| `emulator`, `adb` | `ANDROID_SDK_ROOT` and `ANDROID_HOME` (`android.sdkRoot`), `ANDROID_AVD_HOME` (`android.avdHome`) |
| `axe`, `xcrun simctl`, `xcodebuild`, `xcresulttool` | None |
| `run_flow` | Each `env` entry of the tool call becomes `-e KEY=VALUE` on the Maestro command line. Keys must match `[A-Za-z0-9_]+` and have at most 128 characters; another key fails the call before any run is recorded with `env key "<key>" must match [A-Za-z0-9_]+`. The manifest keeps only the keys (`env_keys`), not the values. Maestro's own output (`maestro/output.txt`, `maestro/debug/`) may still contain the resolved values. |

## The data directory

`seiji serve`, `seiji doctor` and the `user` and `usage` commands create what they need under `dataDir`. Run them as the daemon account, so that it owns every file. These commands (and `seiji tenant provision`) set the umask to `077`, so every file and directory they create is private to the daemon account unless the table says otherwise.

| Path | Mode | Contents |
|---|---|---|
| `dataDir` itself | `0711`, set at each start of `serve` and `doctor` | Tenant accounts can pass through it to reach `run/pids`, but cannot list it. Its parent directories must also let them pass. |
| `seiji.db` (and `seiji.db-wal`, `seiji.db-shm`) | `0600` | SQLite database in WAL mode, with `store.kind` `"sqlite"` (the default). Tables `users` (name, token hash, tenant account, quota, disabled), `leases` (the usage ledger: every lease with its node, times, ports, end reason and whether it is billed), `apps` (builds), `runs` (every run with its kind, name, tags, status, times, bytes and verdict), `nodes` (each node's addresses, capabilities, commit, state and heartbeat), `models` (the model catalog), `revoked_certs` (the deny list), `join_tokens` (join tokens: the SHA-256 of each secret, role, labels, uses left, expiry), `node_certs` (the serial and expiry of every certificate issued to a node) and `meta` (the schema version). With `"rqlite"` the same tables live in rqlite, and Seiji does not create this file. |
| `apps/<user id>/<app id>/<file name>` | `0700` directories, `0600` files | Builds from `POST /v1/apps` and from `install_app` URLs. `<user id>` is the numeric id of the row in `users`. The reaper deletes each one after `appRetentionHours`; `DELETE /v1/apps/{app_id}` deletes one earlier; `seiji user remove` deletes `apps/<user id>`. With [`storage`](#storage), a build stays here only until it is in the bucket. |
| `runs/<user id>/<run id>/` | `0700` directories, `0600` files | The evidence of one run (see below). The reaper deletes it `evidence.retentionHours` after the run ended. With [`storage`](#storage), it stays here only until its files are in the bucket. |
| `run/` | `0711`, set at each start | Scratch files, each deleted when its command ends: flow YAML (`<uuid>.yaml`), typed text (`<uuid>.txt`) and APNs payloads (`<uuid>.apns`) that commands read as stdin, `evidence.zip` while it is sent (`<uuid>.zip`, built again for every request), with [`storage`](#storage) the run files it is built from (`zip-<uuid>/`), a build fetched for one install or XCTest run (`build-<uuid>/`) and a backup of the store while it is uploaded (`backup-<uuid>/`, deleted also when the backup is cut short), in a container a backup being restored (`seiji-restore-<uuid>/`), the output of a screen recording (`cap-<uuid>.log`), and the log of `seiji doctor`'s capture (`doctor-<8 hex>-doctor.log`). Also emulator logs (`emulator-<lease id>.log`, deleted at release). |
| `run/pids/` | `1733`, set at each start | Under `os_user`, `exec-drop` writes the process-group id of each command here as the tenant account (`<uuid>.pid`, mode `0644`), so the daemon can signal the group through `kill-as`. The daemon deletes the file when the command ends. The mode lets tenant accounts create files but not list or remove other files. |
| `run/update.sock` | `0600`, made at each start of `serve` | The question socket of the [root updater](#the-updater-config): at each connection the daemon writes one JSON line, `{"active_leases":0,"draining":false,"may_restart":true}`, and closes it. Only the daemon account and root can connect. It is not on the HTTP listener. |
| `tenants/<user>/` | `0700` | Only under `shared`: the user's workspace. Lease dirs are `tenants/<user>/leases/<lease id>/`. |
| `recordings/<id>/` | `0700` directories, `0600` files | [Session recordings](mcp.md#session-recordings): `video-N.mp4`, `events.jsonl`, `spans.jsonl`, `app.log`, `meta.json`. The reaper deletes each one `viewer.recording.retentionHours` after it ended. |
| `viewer-trace.jsonl`, `viewer-diag.jsonl` | `0600` | The last [viewer trace](mcp.md#the-viewer-trace) and the [viewer diagnosis](mcp.md#the-viewer-diagnosis) reports. |

A run directory `runs/<user id>/<run id>/` holds `manifest.json` (schema `seiji.run.v1`) and the run's files under fixed relative paths. Only these files, and `manifest.json`, are served over HTTP ([mcp.md](mcp.md)).

| Path in the run directory | Written by | Contents |
|---|---|---|
| `manifest.json` | Seiji | Status, verdict, device, app, input, steps, and every other file with its size and SHA-256. It does not list itself. |
| `steps/<NNN>-<kind>.png`, `steps/<NNN>-<kind>-failure.png`, `steps/<NNN>-screenshot-<name>.png` | the tenant | `run_actions` screenshots: after each step (`screenshot_each_step`), at a failed step, and from a `screenshot` step (which saves only its named file). `<NNN>` is the step index from `000`, `<kind>` the action (`tap`, `type`, `wait_for`, …). |
| `steps/<NNN>-<kind>-tree.txt`, `steps/<NNN>-capture_tree-<name>.json` | Seiji | The accessibility tree at a failed step, and the tree of a `capture_tree` step. |
| `video.mp4` | the tenant | The screen recording (`xcrun simctl io <udid> recordVideo --codec=h264`), iOS only. |
| `app.log` | Seiji | The unified log stream (`xcrun simctl spawn <udid> log stream`), iOS only. |
| `crashes/<executable>-*.ips` | the tenant | Crash reports of the installed app written during the run, from the account's `~/Library/Logs/DiagnosticReports`. Under `shared` that folder belongs to the daemon account and is shared by every user. |
| `flow.yaml`, `maestro/` | the tenant and Seiji | `run_flow`: the flow, `maestro/report.xml` (JUnit), `maestro/debug/`, `maestro/output/`, and `maestro/output.txt` (Maestro's output). |
| `xctest/` | the tenant and Seiji | `run_xctest`: `xcodebuild.log`, `result.xcresult.zip`, `xcresult-summary.json`, `xcresult-tests.json`, `attachments/`, and `output-tail.txt`. |

Files the tenant writes go first to `<lease dir>/runs/<run id>/`. At the end of the run Seiji reads each one as the tenant account with `/bin/cat`, so a symlink reaches only what the tenant can read. It cleans each path (characters outside `[A-Za-z0-9._-]` become `_`, leading dots go, at most 8 levels), copies the files within the run's byte budget ([`evidence`](#evidence)), and deletes the tenant's copy. It never replaces a file already in the evidence, neither Seiji's own files nor an earlier tenant file whose name cleans to the same path; it warns `skipped "<rel>": <clean> already exists in the evidence` instead.

Every run ends with a manifest. If recording the evidence fails after the run started (copy, hashes, manifest), or the daemon restarts during the run, Seiji writes an `error` manifest with the files that exist, and counts their bytes against the quota.

Commands that run as a tenant account also run with umask `077`, so the files they create in the workspace are private to that account.

Under `os_user` the workspace is `~<tenant account>/seiji` (for example `/Users/seiji-alice/seiji`), and lease dirs are `~<tenant account>/seiji/leases/<lease id>/`. A lease dir holds the copied build (`app/`), the tenant's side of each run while it runs (`runs/<run id>/`) and screenshots while they are encoded. Seiji deletes the lease dir at release.

`seiji user remove` deletes `apps/<user id>/` and `runs/<user id>/` with the user's rows. It does not delete the user's objects in [`storage`](#storage): the bucket's lifecycle rule does.

Seiji creates the database tables when they are missing and applies the schema migrations the database lacks when it opens the store ([architecture.md](architecture.md#meta)). With [`storage`](#storage), the nodes back up the store every hour ([`backup`](#backup)). Without it, copy `seiji.db` with SQLite's online backup to back up the usage ledger and the users:

```sh
sudo -u seiji sqlite3 /usr/local/var/seiji/seiji.db ".backup /usr/local/var/seiji/backup.db"
```

[security.md](security.md) and [install.md](install.md#5-create-the-data-and-config-directories) cover the ownership and modes of these paths.

## The updater config

`seiji updater`, the root updater, reads only `/usr/local/etc/seiji/updater.json` ([cli.md](cli.md#seiji-updater), [install.md](install.md#automatic-updates-with-the-root-updater)). It refuses to run unless root owns the file and its directory and neither is writable by its group or others: `<path> is owned by uid <uid>; it must be owned by uid 0`, or `<path> is writable by its group or others (mode <mode>); only its owner may write it`. Keys are camelCase; an unknown key is an error. Every key has a default, so `{}` is a valid file once the build pins the release key.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `channel` | `"stable"` or `"canary"` | `"stable"` | `stable` takes full releases only; `canary` takes prereleases and full releases. |
| `publicKey` | string | the key the binary pins | The release public key: the base64 line of a minisign `.pub` file (`RW…`). The default is `release/signing.pub` of the commit the binary is built from. While that file is the placeholder, the config must set this key, or it fails with `publicKey: set publicKey to the release key`. |
| `manifestUrl` | `https://` URL | `https://github.com/orbi-edu/seiji/releases/latest/download/release-manifest.json` | The release manifest. The signature is at the same URL with `.minisig` appended. `latest` is the newest full release; a `canary` host points this at a prerelease's download URL. The updater fetches only over HTTPS, redirects included. |
| `installDir` | absolute path | `"/usr/local/libexec/seiji"` | Each installed version in `<installDir>/<version>/`, mode `755`, and the release that failed its health check in `<installDir>/failed/<version>`. The updater creates it, and refuses it, or its parent, when another account than root may write it. |
| `bin` | absolute path | `"/usr/local/bin/seiji"` | Where `seiji` is installed. Its directory must be writable only by root. |
| `simBin` | absolute path or `null` | `"/usr/local/bin/seiji-sim"` on macOS, `null` on Linux | Where `seiji-sim` is installed; `null` installs no `seiji-sim`. It must match `viewer.simBin` of `seiji.json`. |
| `keepVersions` | integer, at least 2 | `3` | How many versions stay in `installDir`, the installed one included. The updater removes the older ones after an install. |
| `healthTimeoutSeconds` | integer > 0 | `300` | How long a new release has to pass the health check after the restart. |
| `windowHours` | list of integers, 0 to 23 | every hour | The UTC hours in which the updater may restart the daemon, for example `[2, 3, 4]`. In a cluster a node takes its [rollout](concepts.md#rollouts) turn only in them; outside them the updater still asks the daemon, saying so, and never restarts, so a node keeps its turn until the next window. |
| `allowDowngrade` | boolean | `false` | Take a signed release older than the running version. A rollback never needs it. |
| `questionSocket` | absolute path | `"/usr/local/var/seiji/run/update.sock"` | The daemon's question socket, `<dataDir>/run/update.sock` of `seiji.json`. The updater asks it about the verified release; in a cluster the daemon answers from the release's rollout. |
| `healthUrl` | `http://` URL on loopback | `"http://127.0.0.1:4780/healthz"` | The daemon's `/healthz`, on `127.0.0.1`, `[::1]` or `localhost`. Match `listen.port`. |
| `restartCommand` | list of strings | `["/bin/launchctl", "kickstart", "-k", "system/dev.seiji.daemon"]` on macOS, `["/usr/bin/systemctl", "restart", "seiji"]` on Linux | Restarts the daemon: the program, by absolute path, and its arguments. No shell runs it. |
| `axeBin` | absolute path | `"/opt/homebrew/bin/axe"` | AXe, for the `axe` host requirement on macOS. Match `axe.bin` of `seiji.json`. |

Other validation errors: `manifestUrl must be an https:// URL`, `healthUrl must be an http:// URL on loopback (127.0.0.1, [::1] or localhost)`, `<key> must be an absolute path`, `keepVersions must be at least 2: the installed version and the one a rollback puts back`, `healthTimeoutSeconds must be > 0`, `windowHours must list UTC hours, 0 to 23`, `restartCommand must start with the absolute path of a program`.

An example for a Mac that takes stable releases between 02:00 and 05:00 UTC:

```json
{
  "publicKey": "RWQ…",
  "windowHours": [2, 3, 4]
}
```
