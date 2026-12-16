# MCP interface

This document is the reference for the interface that agents use. It covers the MCP endpoint, the 23 tools with their arguments, results and errors, the steps of `run_actions`, the HTTP API for builds, evidence, viewer links and tunnels, the viewer routes, the client setup for Claude Code, Cursor and Codex, and short guides to actions, XCTest bundles and Maestro flows. For the terms, read [glossary.md](glossary.md). For the rules behind budgets and leases, read [concepts.md](concepts.md).

## Contents

- [Endpoint](#endpoint)
- [Authentication](#authentication)
- [Server instructions](#server-instructions)
- [Results and errors](#results-and-errors)
- [The `lease_id` rule](#the-lease_id-rule)
- [Tools](#tools)
- [Run results](#run-results)
- [Actions reference](#actions-reference)
- [HTTP API](#http-api)
- [Viewer routes](#viewer-routes)
- [Client setup](#client-setup)
- [Writing actions](#writing-actions)
- [Preparing an XCTest bundle](#preparing-an-xctest-bundle)
- [Writing flows](#writing-flows)

## Endpoint

| Item | Value |
|---|---|
| URL | `POST /mcp` on `listen.host`:`listen.port` (default `127.0.0.1:4780`). Put a TLS proxy in front for remote agents (see [install.md](install.md)) |
| Transport | MCP Streamable HTTP, stateless. The server issues no `Mcp-Session-Id`. Each POST is independent, so a `tools/call` works without an `initialize` first |
| Response | `Content-Type: text/event-stream` with `Cache-Control: no-cache` and `X-Accel-Buffering: no`. The HTTP headers arrive at once and the server sends SSE keepalive comments every 15 s while the tool runs. The JSON-RPC message arrives as a `data:` event. Clients must parse SSE, ignore comments and extract the `data:` line that carries their JSON-RPC `id` |
| Other methods | `GET /mcp` and `DELETE /mcp` return `405 Method Not Allowed` with `Allow: POST` |
| `Content-Type` | Must be `application/json`. Else `415` `Unsupported Media Type: Content-Type must be application/json` |
| `Accept` | Must list both `application/json` and `text/event-stream`. Else `406` `Not Acceptable: Client must accept both application/json and text/event-stream` |
| `MCP-Protocol-Version` | Optional. A missing header means `2025-03-26`. An unknown version returns `400` `Bad Request: Unsupported MCP-Protocol-Version: <value>`. On `initialize`, the header must match `params.protocolVersion` |
| `Host` | Must be in `listen.allowedHosts` (default `localhost`, `127.0.0.1`). An entry without a port matches every port. Else `403` `Forbidden: Host header is not allowed` |

The `Host` check guards against DNS rebinding. Behind a proxy, add the public hostname to `listen.allowedHosts`, or make the proxy send a `Host` that is in the list. See [configuration.md](configuration.md).

## Authentication

Every request to `/mcp`, `/v1/apps`, `/v1/runs/…`, `/v1/me` and `/v1/leases/…` has the header `Authorization: Bearer <token>`. The token has the form `sj_<43 characters>`. `seiji user add` and `seiji user rotate-token` print it once (see [cli.md](cli.md)). The server stores only its SHA-256. The viewer routes (`/view/…`) take no token; they use a viewer session cookie (see [Viewer routes](#viewer-routes)).

| Case | Response |
|---|---|
| No header, a header without the exact prefix `Bearer `, an unknown token, or a disabled user | `401` with the plain-text body `missing, invalid or disabled bearer token` |
| The token lookup fails in SQLite | `500` with no body |

The server checks the token before the `Host` header. A request with a bad token and a bad `Host` gets `401`.

## Server instructions

The server sends this text as `instructions` in the `initialize` result. Most clients give it to the model. It is quoted from `INSTRUCTIONS` in `src/mcp.rs`:

```text
Seiji lends you a fresh iOS simulator (or Android emulator) on a shared Mac and records evidence of what you do on it.

Devices are metered: every minute you hold one counts against your monthly budget, so release it when done.

Workflow:
1. `budget_status` / `list_device_models` to see what you can use.
2. `acquire_device` (platform `ios`) boots a device just for you (30-90 s) and returns a `lease_id`.
3. Upload your build: `curl -H "Authorization: Bearer $SEIJI_TOKEN" -H "X-Filename: MyApp.zip" --data-binary @MyApp.zip <server>/v1/apps` (iOS: zip/tar.gz of the simulator .app), then `install_app` with the returned `app_id`.
4. Optional: `configure_device` (status bar, dark mode, location, permissions) for clean, reproducible screenshots.
5. `inspect_screen` shows the accessibility tree: use its exact labels and ids in selectors.
6. `run_actions` runs a list of steps (tap, type, scroll, wait_for, assert_visible, screenshot, launch_app, ...) and records a video, the app's logs, crash reports and a screenshot per step. It returns a `run_id`.
   `run_xctest` runs a compiled XCUITest bundle (`build-for-testing`) and keeps the `.xcresult`. `run_flow` runs Maestro YAML when the host has Maestro.
7. Evidence: `get_run` (steps and files), `get_run_artifact` (a screenshot, the log, ...), `export_evidence` (a Markdown summary for the pull request and a download link for evidence.zip).
8. `release_device` when finished. Idle devices are released automatically; runs stay for the retention period.

`lease_id` may be omitted when you hold exactly one device. `bundle_id` defaults to the app installed last on the lease.
```

Step 3 uses `$SEIJI_TOKEN`. Put the token in that variable in the agent's shell (see [Client setup](#client-setup)).

## Results and errors

A tool that fails returns a normal JSON-RPC result with `isError: true`. It does not return a JSON-RPC error. The model sees the error text and can act on it.

| Case | What the client gets |
|---|---|
| Success | `result` with `content` and `isError: false` |
| The tool fails | `result` with one text block and `isError: true`. The text is the error chain, joined with `: ` (for example `device failed to start (not billed): simctl bootstatus timed out: …`) |
| A run does not pass | `result` with `isError: true`, the run summary, and a screenshot when the status is `failed` or `error` and Seiji can take one (see [Run results](#run-results)) |
| An unknown tool name | JSON-RPC error `-32602` `tool not found` |
| Arguments that do not fit the schema (a missing `platform`, a platform other than `ios` or `android`, a wrong type, an unknown action or an unknown field inside an action) | JSON-RPC error `-32602` `failed to deserialize parameters: <cause>` |
| No caller identity on the request | JSON-RPC error `-32600` `unauthenticated`. The auth layer answers `401` first, so a client does not see this in practice |
| Not authenticated | HTTP `401` (see [Authentication](#authentication)). No JSON-RPC message |

Tool results carry text and image blocks only. JSON results are pretty-printed JSON inside one text block. The server sets no `structuredContent`.

Unknown top-level argument names are ignored. Inside an action, a selector or `status_bar`, an unknown field is a schema error.

### Calls on one lease

- Seiji runs one operation at a time on a device. A second call on the same lease waits until the first one ends.
- `release_device` cancels the running operation and waits until it stops, then deletes the device. A recorded run stops its steps, still collects its evidence, and ends with the status `cancelled`. Any other cancelled call returns `lease <lease id> was released during the operation (released)`.
- The reaper can end a lease during a call (see [concepts.md](concepts.md)). A plain call then returns `lease <lease id> was released during the operation (<end reason>)`, for example `(max_lease_duration)`. A recorded run ends as `cancelled`.
- A lease is never idle while a call on it runs.
- If the client gives up before a result comes back (for example a short tool timeout during `acquire_device`), the server still finishes the call. The device still boots and counts against the budget. Call `budget_status` to find the lease in `active_leases`, then use it or release it. A run that the client gave up on still appears in `list_runs`.
- In a cluster, every call on a lease runs on the lease's home node, the node that runs its device ([concepts.md](concepts.md#placement-and-the-home-node)). The node that receives the call checks that the lease is yours, then forwards the call to the home node and waits; the SSE keepalives go on meanwhile. Errors are the same as on one host. When the home node does not answer, the call fails with `node <node> answers on none of its addresses (...)` or `node <node> at <address> did not answer: ...`.
- With a [`storage`](configuration.md#storage) section, builds and the files of ended runs are in S3, so any node installs a build that another node received, and serves `get_run`, `get_run_artifact`, `export_evidence` and the run downloads of a run that another node ran. A build or a run whose upload has not gone through yet (S3 unreachable) is on the node that received or ran it only: on another node `install_app` and `run_xctest` fail with `build <app id> is on node <node> and not in storage yet; upload it again, or install from a url`, and the run calls with `the files of run <run id> are on node <node> and not in storage yet; try again later`. That node uploads it as soon as S3 answers. Without `storage`, a cluster keeps builds and runs on that node for good, and the same calls fail on every other node (`... not in storage (this cluster has no storage section) ...`, `... this cluster has no storage section, so only that node reads them`): install from an https `url` instead.

### Which calls count as activity

The idle timer (`idleMinutes`) starts when the device is ready. It restarts at the start and at the end of each call that uses the device.

| Tool | Needs a lease | Lease status | Restarts the idle timer |
|---|---|---|---|
| `budget_status` | No | — | No |
| `list_device_models` | No | — | No |
| `acquire_device` | Creates one | — | It starts the timer when the device is ready |
| `release_device` | Yes | `booting` or `ready` | — (ends the lease) |
| `install_app` | Yes | `ready` | Yes |
| `uninstall_app`, `launch_app`, `terminate_app`, `open_url` | Yes | `ready` | Yes |
| `configure_device` | Yes | `ready` | Yes, once for each operation it applies |
| `push_notification`, `get_logs` | Yes | `ready` | Yes |
| `inspect_screen`, `take_screenshot` | Yes | `ready` | Yes |
| `share_screen` | Yes | `ready` | No. A watched lease is touched every 60 s, and each viewer input restarts the timer (see [Viewer routes](#viewer-routes)) |
| `run_actions`, `run_xctest`, `run_flow` | Yes | `ready` | Yes |
| `list_runs`, `get_run`, `get_run_artifact`, `export_evidence` | No | — | No |
| `cheat_sheet` | No | — | No |

An open tunnel ([`GET /v1/leases/{lease_id}/forward`](#get-v1leaseslease_idforward)) restarts the idle timer of its lease every 60 s.

### Lease errors

Every tool that needs a lease shares these errors. `release_device` can return the first three, and the two tenant account errors at the end.

| Error text | Cause |
|---|---|
| `you hold no device; call acquire_device first` | No `lease_id`, and you hold no active lease |
| `you hold N devices; pass lease_id` | No `lease_id`, and you hold two or more active leases |
| `no active lease "<lease id>" for you` | The lease does not exist, has ended, or belongs to another user. The text is the same in each case |
| `user "<user>" is disabled` | An admin disabled the user after the token check of this request. Later requests get `401` |
| `user no longer exists` | An admin removed the user |
| `lease <lease id> is still booting` | The lease is `booting`. Wait for `acquire_device` to return |
| `lease is being released` | A release of the lease is in progress |
| `lease <lease id> was released` | The lease ended while the call waited for the device |
| `lease <lease id> was released during the operation (<end reason>)` | The lease ended while the call ran. Recorded runs return a `cancelled` run instead |
| `user "<user>" has no tenant account` | `os_user` isolation, and the user row has no tenant account |
| ``tenant account "<tenant account>" is missing; run `sudo seiji tenant provision` `` | `os_user` isolation, and the tenant account does not exist on the host |

### iOS-only tools

`uninstall_app`, `launch_app`, `terminate_app`, `open_url`, `configure_device`, `push_notification`, `get_logs`, `run_actions` and `run_xctest` work on iOS simulators only. On an Android lease they fail with `<name> supports iOS simulators only for now`. `<name>` is the operation or tool name: `uninstall_app`, `launch_app`, `terminate_app`, `open_url`, `status_bar`, `appearance`, `location`, `permissions`, `react_native_bundler`, `push_notification`, `get_logs`, `run_actions` or `run_xctest`. `configure_device` puts the operation name in front, for example `status_bar: status_bar supports iOS simulators only for now`.

`share_screen` works on iOS simulators only too. On an Android lease it fails with `the screen viewer supports iOS simulators only for now`.

`install_app`, `inspect_screen`, `take_screenshot` and `run_flow` work on both platforms.

### The default app

`install_app` remembers the app it installed on the lease. A tool or an action that takes an optional `bundle_id` uses that app when you leave the field out. With no installed app, it fails with `no bundle_id given and no app installed on this lease`. A given `bundle_id` must match `[A-Za-z0-9.-]+` and have at most 255 characters, else `bundle id "<id>" must be [A-Za-z0-9.-]+`. `uninstall_app` of the remembered app clears it.

## The `lease_id` rule

Every tool that works on a device takes an optional `lease_id`.

- **With `lease_id`:** Seiji uses that lease if it is yours and has not ended. Else the call fails with `no active lease "<lease id>" for you`.
- **Without `lease_id`:** Seiji uses your only active lease (`booting` or `ready`). With no active lease, the call fails with `you hold no device; call acquire_device first`. With two or more, it fails with `you hold N devices; pass lease_id`.

An agent that holds one device can leave out `lease_id` in every call. An agent that holds more than one (`maxConcurrent` 2 or more) must pass it.

## Tools

The tools are listed in the order of `src/mcp.rs`. In the argument tables, `lease_id` always means: "Lease from `acquire_device`; optional when you hold exactly one device".

### `budget_status`

Your device-minute budget for this month, your limits, and the devices you hold.

**Arguments:** none.

**Result:** one text block with this JSON object (`BudgetView`):

| Field | Type | Meaning |
|---|---|---|
| `user` | string | Your user name |
| `month` | string | The current month, `YYYY-MM`, UTC |
| `used_minutes` | number | Device-minutes of the month so far, active leases included, rounded to 0.1. A failed boot is not counted |
| `monthly_minutes` | integer | Your budget (`monthlyMinutes`). The saved numeric value, regardless of whether the budget is unlimited |
| `monthly_unlimited` | boolean | `true` when the budget is unlimited. When true, `remaining_minutes` is `null` |
| `remaining_minutes` | number or null | `monthly_minutes` minus `used_minutes`, at least 0, rounded to 0.1. `null` when unlimited |
| `max_concurrent` | integer | Devices you can hold at the same time (`maxConcurrent`) |
| `max_lease_minutes` | integer | The longest lease (`maxLeaseMinutes`) |
| `idle_minutes` | integer | A lease with no device call for this long is released (`idleMinutes`) |
| `max_builds` | integer | Builds you can keep at the same time: your quota's `maxBuilds`, or `maxBuildsPerUser` when it has none |
| `app_retention_hours` | integer | Hours a build is kept after it arrives (`appRetentionHours`) |
| `estimated_cost_usd` | number | `used_minutes / 60 × costPerDeviceHourUsd`, rounded to cents. Present only when `costPerDeviceHourUsd` is set |
| `active_leases` | array | Your active leases, as lease objects (see [`acquire_device`](#acquire_device)), on every node |

`estimated_cost_usd` only splits the host cost. An EC2 Mac dedicated host has a fixed price and a 24-hour minimum allocation. See [concepts.md](concepts.md).

**Errors:** `user no longer exists`.

**Example result:**

```json
{
  "user": "alice",
  "month": "2026-11",
  "used_minutes": 312.4,
  "monthly_minutes": 1200,
  "monthly_unlimited": false,
  "remaining_minutes": 887.6,
  "max_concurrent": 2,
  "max_lease_minutes": 60,
  "idle_minutes": 15,
  "max_builds": 10,
  "app_retention_hours": 72,
  "estimated_cost_usd": 3.91,
  "active_leases": []
}
```

### `list_device_models`

The platforms and device models that the host offers, or in a cluster the nodes that take leases now (`active`, with a heartbeat younger than `cluster.workerLostSeconds`), with the current use.

**Arguments:** none.

**Result:** one text block with a JSON array. It has one object (`ModelsView`) for each platform that a node runs with a `capacity` above 0:

| Field | Type | Meaning |
|---|---|---|
| `platform` | string | `ios` or `android` |
| `models` | array of strings | The catalog models that at least one node runs ([concepts.md](concepts.md#the-model-catalog)), in catalog order |
| `default_model` | string or null | The model that `acquire_device` uses when you pass no `model`: the receiving node's `defaultModel`, or else the first one a node publishes; `null` when no node runs it |
| `capacity` | integer | The device limit for the platform (`capacity.ios` or `capacity.android`), summed over the nodes |
| `in_use` | integer | Active leases of all users on the platform on those nodes, `booting` and `ready` |
| `free_slots` | object | For each model in `models`: the free slots of every node that runs it, summed |

**Errors:** none in normal use. A SQLite failure returns its text.

**Example result:**

```json
[
  {
    "platform": "ios",
    "models": ["ipad-air", "iphone-16"],
    "default_model": "iphone-16",
    "capacity": 12,
    "in_use": 3,
    "free_slots": { "ipad-air": 9, "iphone-16": 9 }
  },
  {
    "platform": "android",
    "models": ["pixel-8"],
    "default_model": "pixel-8",
    "capacity": 6,
    "in_use": 1,
    "free_slots": { "pixel-8": 5 }
  }
]
```

### `acquire_device`

Boots a fresh iOS simulator or Android emulator for you. The call returns when the device is ready, usually after 30 to 90 seconds. The lease counts against your budget from the start of admission, boot included, until it ends.

**Arguments:**

| Name | Type | Required | Meaning |
|---|---|---|---|
| `platform` | string | Yes | `ios` or `android` |
| `model` | string | No | A device model from `list_device_models`. The default model (`ios.defaultModel` or `android.defaultModel`) when you leave it out |
| `labels` | object | No | Node labels the device's node must carry, for example `{"site": "office"}` (see `cluster.labels` in [configuration.md](configuration.md)). Every pair must match. A single host has no labels |

**What happens:** Seiji checks, in one atomic step (admission): your budget, your concurrency limit, the host capacity, and a free driver port (and, for Android, a free console port). Then it inserts a `booting` lease, creates the device and waits for the boot. The iOS simulator is named `seiji-<lease id>`. The Android emulator is `emulator-<console port>`. There is no queue: when the host is full, the call fails at once.

In a cluster, the receiving node first picks the nodes that can take the lease: `active`, with a fresh heartbeat, running the model and carrying the labels, the most free slots first, then by node id. The first one, the home node, runs the admission against its own capacity and boots the device. When that node refuses (it is full, draining, lacks the model, the console port or your tenant account), the next one gets the lease. A refusal of you (budget, concurrency, a disabled user) ends the call at once.

**Result:** one text block with the lease object (`LeaseView`):

| Field | Type | Meaning |
|---|---|---|
| `lease_id` | string | The lease, `l_<12 hex>` |
| `platform` | string | `ios` or `android` |
| `model` | string | The device model |
| `device_id` | string or null | The simulator UDID, or the adb serial `emulator-<console port>`. Null before the device exists |
| `status` | string | `booting` or `ready`. `acquire_device` returns `ready` |
| `started_at` | integer | Start of the lease, Unix seconds |
| `ends_at_latest` | integer | `started_at + maxLeaseMinutes × 60`. The reaper releases the lease at this time at the latest |
| `idle_release_minutes` | integer | Your `idleMinutes` |
| `node` | string | The lease's home node: the node that runs the device (`cluster.nodeId`, `local` on a single host) |

**Errors:**

| Error text | Cause |
|---|---|
| `<platform> is not available on this host` | No `model`, and the platform is not configured (single host) |
| `no node offers <platform> now` | No `model`, and no node of the cluster has a default model for the platform |
| `unknown <platform> model "<model>"; available: [...]` | The model is not in the model catalog. `available` lists the models this host offers, or in a cluster the models the nodes run; an unconfigured platform lists `[]` |
| `<platform> model "<model>" is not available on this host; available: [...]` | The model is in the catalog, but this host lacks its simulator device type or runtime, or its AVD (single host) |
| `no node can run <platform> model "<model>" now; available: [...]`, `no node can run <platform> model "<model>" with labels <k>=<v>, ... now; available: [...]` | In a cluster, no `active` node with a fresh heartbeat runs the model and carries the labels |
| `this host carries no labels; ask without labels <k>=<v>, ...` | `labels` on a single host |
| `this host (node "<node>") is draining and takes no new leases; try again later` | An operator drained the host (`seiji cluster drain`) |
| `user "<user>" is disabled` | The user was disabled |
| `user no longer exists` | The user was removed |
| `monthly budget exhausted: <used> of <monthlyMinutes> device-minutes used in <YYYY-MM>` | The budget of the month is used up. It resets on the first day of the next month, 00:00 UTC |
| `you already hold <n> device(s), your limit is <maxConcurrent>; release one first` | The concurrency limit |
| `host is full: <in use>/<capacity> <platform> devices in use; try again later` | The host capacity for the platform. A platform with capacity 0 gives `0/0`. In a cluster, the refusal of the only node that could take the lease |
| `no node has room for <platform> model "<model>" now: <node>: <refusal>; ...; try again later` | In a cluster, every node that could take the lease refused it |
| `node <node> did not answer the boot of lease <lease id>; it is ended, not billed: <cause>` | In a cluster, the home node got the request but no answer came back. Seiji ends the lease as `boot_failed` (or keeps it from starting when its admission comes later); the home node deletes a device it booted for it |
| `no free emulator console port in android.consolePortRange` | No even port of `android.consolePortRange` is free together with the port above it |
| `device failed to start (not billed): <cause>` | The create or the boot failed. Seiji deletes the device and ends the lease as `boot_failed`, which is not billed |
| `the lease was released while the device booted` | A `release_device` call, or the reaper, ended the lease during the boot. Seiji deletes the device. The lease keeps the end reason of the release and is billed |
| `user "<user>" has no tenant account`, ``tenant account "<tenant account>" is missing; run `sudo seiji tenant provision` `` | `os_user` isolation without a tenant account. Seiji checks the account before it creates the lease, so no lease is left |

Examples of `<cause>` after `device failed to start (not billed): `: `simctl create exited 1: …`, `simctl bootstatus timed out: …` (after `ios.bootTimeoutSeconds`), `emulator did not finish booting in 240s` (`android.bootTimeoutSeconds`), `emulator exited during boot: <end of the emulator log>`.

> **Status:** Under `os_user` isolation, Seiji runs `simctl` as a tenant account that never logged in to the GUI, through `launchctl asuser`. This path is not yet verified on a real EC2 host. Android emulators on an EC2 Mac (Hypervisor.framework on bare metal) are not verified either. `seiji doctor <user> --platform ios|android` checks both (see [testing.md](testing.md#check-a-real-host)). If iOS fails, the operator can set `isolation.mode` to `"shared"`.

**Example call and result:**

```json
{"platform": "ios", "model": "iphone-16"}
```

```json
{
  "lease_id": "l_3f9c2a7b1e04",
  "platform": "ios",
  "model": "iphone-16",
  "device_id": "8D1B6E4A-2C3F-4E5A-9B7C-1A2B3C4D5E6F",
  "status": "ready",
  "started_at": 1794823200,
  "ends_at_latest": 1794830400,
  "idle_release_minutes": 15,
  "node": "mac-a"
}
```

### `release_device`

Releases a device that you hold. Seiji cancels any running operation on it, waits until the operation stops, deletes the device and the lease dir, and stops counting minutes. The end reason is `released`. Runs of the lease stay until `evidence.retentionHours` after they ended.

**Arguments:**

| Name | Type | Required | Meaning |
|---|---|---|---|
| `lease_id` | string | No | Lease from `acquire_device`; optional when you hold exactly one device |

A `booting` lease can be released. Seiji cancels the boot and waits until it stops, then deletes the device. The waiting `acquire_device` call fails with `the lease was released while the device booted`. The lease ends as `released` and is billed for the time it existed, so a release during the boot is not free.

A release during a recorded run waits until the run has collected its evidence: it stops the video and the log, collects crash reports and copies the files out. These steps have their own timeouts.

**Result:** one text block, `released <lease id>`.

**Errors:** the resolution errors of [Lease errors](#lease-errors) (`you hold no device; call acquire_device first`, `you hold N devices; pass lease_id`, `no active lease "<lease id>" for you`), the two tenant account errors, and `lease <lease id> was already released` when the lease ended (for example by the reaper) between the lookup and the release.

**Example:**

```json
{"lease_id": "l_3f9c2a7b1e04"}
```

```text
released l_3f9c2a7b1e04
```

### `install_app`

Installs an app on your device from an uploaded build (`app_id`) or from an `https` URL. Returns its bundle id, executable and version.

**Arguments:**

| Name | Type | Required | Meaning |
|---|---|---|---|
| `lease_id` | string | No | Lease from `acquire_device`; optional when you hold exactly one device |
| `app_id` | string | One of `app_id` and `url` | `app_id` returned by `POST /v1/apps` |
| `url` | string | One of `app_id` and `url` | https URL of the build (iOS: .zip/.tar.gz of a simulator .app, or of the contents of one; Android: .apk) |

**What happens:**

1. Seiji checks the lease first: it must exist, be yours and be `ready`. A bad lease fails before any download (see [Lease errors](#lease-errors)).
2. With `app_id`, Seiji finds your build. With `url`, it checks that you have room for one more build (your build limit, see [Builds](#builds)), downloads the file and stores it as a new build of yours. The download has a timeout of 600 seconds. Redirects must stay on `https`, at most 5. A partial file is deleted.
3. Seiji copies the build into `<lease dir>/app/<filename>`, as the tenant account under `os_user` isolation.
4. Seiji installs it. The file name extension decides the format (see [Accepted formats](#accepted-formats)). On iOS, it reads `CFBundleIdentifier`, `CFBundleExecutable` and `CFBundleShortVersionString` from the app's `Info.plist`.
5. Seiji remembers the app as the [default app](#the-default-app) of the lease. Recorded runs use its executable to filter the log and to find crash reports.

> **Note:** The server downloads from any `https` host that it can reach, including hosts on its own internal network. Do not run Seiji in a network where an internal `https` service must stay out of reach of its users.

**Result:** one text block with this JSON object (`InstalledApp`):

| Field | Type | Meaning |
|---|---|---|
| `filename` | string | The sanitized file name of the build |
| `bundle_id` | string or null | iOS `CFBundleIdentifier`. Null for Android. Use it as `bundle_id`, or as `appId` in flows |
| `executable` | string or null | iOS `CFBundleExecutable`: the process name in logs and crash reports. Null for Android, or when the key is missing |
| `version` | string or null | iOS `CFBundleShortVersionString`. Null for Android, or when the key is missing |

**Errors:**

| Error text | Cause |
|---|---|
| `pass exactly one of app_id or url` | Both or neither |
| `no uploaded app "<app id>"` | The build does not exist, belongs to another user, or has expired after `appRetentionHours` |
| `invalid url: <cause>` | The URL does not parse |
| `only https URLs are accepted` | The scheme is not `https` |
| `url has no file name` | The URL path ends with `/` or is empty |
| `you already keep <n> builds, the limit is <limit>; they expire <appRetentionHours>h after upload` | `url`, and you already keep as many builds as your build limit |
| `HTTP status client error (404 Not Found) for url (...)` and similar | The download server returned an error status |
| `error following redirect for url (...)` with the cause `redirect to a non-https URL` or `too many redirects` | A redirect left `https`, or there were more than 5 |
| A request error that names the timeout | The download took more than 600 seconds |
| `download exceeds <maxUploadBytes> bytes` | The download is larger than `maxUploadBytes` |
| `installing app exited 2: iOS apps must be a .zip or .tar.gz containing a simulator .app bundle` | iOS, and the file name does not end with `.zip`, `.tar.gz` or `.tgz` |
| `installing app exited 2: no .app bundle inside the archive` | iOS, and the archive has no `.app` directory within three levels and no `Info.plist` at its top |
| `installing app exited <n>: <output>` | iOS extraction, `simctl install` or `PlistBuddy` failed. A device build (not a simulator build) fails here |
| `Android apps must be an .apk` | Android, and the file name does not end with `.apk` |
| `adb install exited <n>: <output>` | `adb install` failed |
| `copying app exited <n>: <output>` | The copy into the lease dir failed |
| `… timed out: <output>` | A step took more than 600 seconds |
| [Lease errors](#lease-errors) | The lease could not be used |

**Example:**

```json
{"app_id": "a_5e1d0c9b8a72"}
```

```json
{
  "filename": "MyApp.zip",
  "bundle_id": "com.example.myapp",
  "executable": "MyApp",
  "version": "1.4.0"
}
```

### `uninstall_app`

iOS: removes an app from your simulator with `xcrun simctl uninstall <udid> <bundle id>`.

**Arguments:**

| Name | Type | Required | Meaning |
|---|---|---|---|
| `lease_id` | string | No | See [The `lease_id` rule](#the-lease_id-rule) |
| `bundle_id` | string | No | Defaults to the app installed last on this lease |

**Result:** one text block, `uninstalled <bundle id>`. When this is the default app of the lease, Seiji forgets it.

**Errors:** the [default app](#the-default-app) errors, `simctl uninstall_app exited <n>: <output>`, `simctl uninstall_app timed out: <output>` (60 seconds), `uninstall_app supports iOS simulators only for now`, and the [Lease errors](#lease-errors).

**Example:**

```json
{"bundle_id": "com.example.myapp"}
```

```text
uninstalled com.example.myapp
```

### `launch_app`

iOS: launches an app with `xcrun simctl launch [--terminate-running-process] <udid> <bundle id> <arguments…>`. It restarts a running app by default.

**Arguments:**

| Name | Type | Required | Meaning |
|---|---|---|---|
| `lease_id` | string | No | See [The `lease_id` rule](#the-lease_id-rule) |
| `bundle_id` | string | No | Defaults to the app installed last on this lease |
| `arguments` | array of strings | No | Launch arguments passed to the app. Default `[]` |
| `restart` | boolean | No | Kill a running instance first (default true). Adds `--terminate-running-process` |

**Result:** one text block with the output of `simctl launch`, usually `<bundle id>: <pid>`. `launched` when the output is empty.

**Errors:** the [default app](#the-default-app) errors, `simctl launch_app exited <n>: <output>`, `simctl launch_app timed out: <output>` (60 seconds), `launch_app supports iOS simulators only for now`, and the [Lease errors](#lease-errors).

**Example:**

```json
{"arguments": ["-UITestMode", "YES"]}
```

```text
com.example.myapp: 48213
```

### `terminate_app`

iOS: terminates a running app with `xcrun simctl terminate <udid> <bundle id>`.

**Arguments:**

| Name | Type | Required | Meaning |
|---|---|---|---|
| `lease_id` | string | No | See [The `lease_id` rule](#the-lease_id-rule) |
| `bundle_id` | string | No | Defaults to the app installed last on this lease |

**Result:** one text block, `terminated <bundle id>`.

**Errors:** the [default app](#the-default-app) errors, `simctl terminate_app exited <n>: <output>` (for example when the app does not run), `simctl terminate_app timed out: <output>`, `terminate_app supports iOS simulators only for now`, and the [Lease errors](#lease-errors).

**Example:**

```json
{}
```

```text
terminated com.example.myapp
```

### `open_url`

iOS: opens a deep link or a web URL on your simulator with `xcrun simctl openurl <udid> <url>`.

**Arguments:**

| Name | Type | Required | Meaning |
|---|---|---|---|
| `lease_id` | string | No | See [The `lease_id` rule](#the-lease_id-rule) |
| `url` | string | Yes | Deep link or web URL. Any scheme, for example `myapp://orders/42` or `https://example.com` |

**Result:** one text block, `opened <url>`.

**Errors:**

| Error text | Cause |
|---|---|
| `invalid url "<url>": <cause>` | The URL does not parse, for example a value without a scheme |
| `simctl open_url exited <n>: <output>` | No app handles the scheme, or `simctl` failed |
| `open_url supports iOS simulators only for now` | An Android lease |
| [Lease errors](#lease-errors) | The lease could not be used |

**Example:**

```json
{"url": "myapp://orders/42"}
```

```text
opened myapp://orders/42
```

### `configure_device`

iOS: prepares the simulator natively with `simctl`, for clean and comparable screenshots. It applies a fixed status bar, the light or dark appearance, a simulated location, privacy permissions and the React Native bundler location, in this order.

**Arguments:**

| Name | Type | Required | Meaning |
|---|---|---|---|
| `lease_id` | string | No | See [The `lease_id` rule](#the-lease_id-rule) |
| `status_bar` | object | No | Fixed status bar values (see below). `clear_status_bar` removes them |
| `clear_status_bar` | boolean | No | Remove the status bar override. Default false |
| `appearance` | string | No | `light` or `dark` |
| `location` | object | No | `{"latitude": <number>, "longitude": <number>}`: the simulated GPS position. `clear_location` removes it |
| `clear_location` | boolean | No | Remove the simulated location. Default false |
| `permissions` | array of objects | No | Grant, revoke or reset privacy permissions. No system prompt appears for granted ones. Default `[]` |
| `react_native_bundler` | object | No | React Native debug builds: where the app loads its JavaScript bundle from (the `RCT_jsLocation` default). Relaunch the app afterwards (see below) |
| `pasteboard` | string | No | Text to put on the simulator clipboard, 1–200 000 bytes, any characters (accents, emoji). The user or agent can then long-press Paste in a text field, or press Cmd+V (`key-combo`) with a hardware keyboard |

`status_bar` fields (unknown fields are a schema error):

| Field | Type | Range | `simctl status_bar <udid> override` flags |
|---|---|---|---|
| `time` | string | 1-32 characters, for example `9:41` | `--time <time>` |
| `battery_level` | integer | 0-100 | `--batteryLevel <n>` |
| `battery_state` | string | `charging`, `charged`, `discharging` | `--batteryState <state>` |
| `wifi_bars` | integer | 0-3 | `--dataNetwork wifi --wifiMode active --wifiBars <n>` |
| `cellular_bars` | integer | 0-4 | `--cellularMode active --cellularBars <n>` |

`permissions` items:

| Field | Type | Required | Meaning |
|---|---|---|---|
| `action` | string | Yes | `grant`, `revoke` or `reset` |
| `service` | string | Yes | `all`, `calendar`, `contacts-limited`, `contacts`, `location`, `location-always`, `photos-add`, `photos`, `media-library`, `microphone`, `motion`, `reminders` or `siri` |
| `bundle_id` | string | No | Defaults to the app installed last on this lease |

`react_native_bundler` fields:

| Field | Type | Required | Meaning |
|---|---|---|---|
| `bundle_id` | string | No | Defaults to the app installed last on this lease |
| `location` | string | No | `host:port` of the bundler as the simulator sees it, for example the device address that [`seiji forward`](cli.md#seiji-forward) prints (`127.0.0.1:52314`). The host has letters, digits, `.` and `-`; the port is 1-65535. Leave it out to go back to the app's default |

The app reads `RCT_jsLocation` when it starts. Call [`launch_app`](#launch_app) afterwards (`restart` defaults to true). `seiji forward --react-native` does both ([apps.md](apps.md#react-native-without-expo)).

**What happens:** Seiji checks every value first. Then it runs one `simctl` command for each operation, in this order:

| Order | Operation name | Command |
|---|---|---|
| 1 | `status_bar` | `simctl status_bar <udid> clear` (`clear_status_bar`) |
| 2 | `status_bar` | `simctl status_bar <udid> override …` (`status_bar`) |
| 3 | `appearance` | `simctl ui <udid> appearance light\|dark` |
| 4 | `location` | `simctl location <udid> clear` (`clear_location`) |
| 5 | `location` | `simctl location <udid> set <latitude>,<longitude>` |
| 6 | `permissions` | `simctl privacy <udid> <action> <service> <bundle id>`, once for each item |
| 7 | `react_native_bundler` | `simctl spawn <udid> defaults write <bundle id> RCT_jsLocation -string <location>`, or `simctl spawn <udid> defaults delete <bundle id> RCT_jsLocation` without `location` |
| 8 | `pasteboard` | `axe clipboard copy --stdin` with the text as stdin, from a daemon-owned scratch file; AXe reads it back. Not `simctl pbcopy`: that goes through the host pasteboard, which a tenant account without a login session lacks (it crashes under `os_user`) |

A failed operation stops the call. The operations before it stay applied.

**Result:** one text block, `applied: <operation names>`, for example `applied: status_bar, appearance, location, permissions` or `applied: react_native_bundler`.

**Errors:**

| Error text | Cause |
|---|---|
| `nothing to configure` | No field asks for a change |
| `status_bar: battery_level 0-100, wifi_bars 0-3, cellular_bars 0-4, time 1-32 chars` | A `status_bar` value is out of range |
| `react_native_bundler.location must be host:port, e.g. 127.0.0.1:52314` | `location` is not `host:port` |
| `location: latitude -90..90, longitude -180..180` | A coordinate is out of range |
| `pasteboard text must be 1-200000 bytes` | The `pasteboard` text is empty or too long |
| `<operation>: simctl <operation> exited <n>: <output>` | A `simctl` command failed, for example `permissions: simctl permissions exited 1: …` |
| `<operation>: <operation> supports iOS simulators only for now` | An Android lease |
| The [default app](#the-default-app) errors | A permission or `react_native_bundler` without `bundle_id`, and no installed app |
| [Lease errors](#lease-errors) | The lease could not be used |

**Example:**

```json
{
  "status_bar": {"time": "9:41", "battery_level": 100, "battery_state": "charged", "wifi_bars": 3},
  "appearance": "dark",
  "location": {"latitude": -23.55, "longitude": -46.63},
  "permissions": [{"action": "grant", "service": "photos"}]
}
```

```text
applied: status_bar, appearance, location, permissions
```

### `push_notification`

iOS: delivers a push notification payload to an app on your simulator, with `xcrun simctl push <udid> <bundle id> -`. The payload goes through standard input from a daemon-owned file, never on a command line.

**Arguments:**

| Name | Type | Required | Meaning |
|---|---|---|---|
| `lease_id` | string | No | See [The `lease_id` rule](#the-lease_id-rule) |
| `bundle_id` | string | No | Defaults to the app installed last on this lease |
| `payload` | object | Yes | APNs payload, e.g. `{"aps": {"alert": {"title": "Hi", "body": "There"}}}` (max 4 KB) |

**Result:** one text block, `pushed to <bundle id>`.

**Errors:**

| Error text | Cause |
|---|---|
| `payload is <n> bytes; APNs allows 4096` | The compact JSON of `payload` is larger than 4096 bytes |
| `simctl push_notification exited <n>: <output>` | `simctl push` failed |
| `push_notification supports iOS simulators only for now` | An Android lease |
| The [default app](#the-default-app) errors, [Lease errors](#lease-errors) | See there |

**Example:**

```json
{"payload": {"aps": {"alert": {"title": "Order shipped", "body": "Your order 42 is on its way"}}}}
```

```text
pushed to com.example.myapp
```

### `get_logs`

iOS: recent unified-log lines from your simulator, by default the installed app's. Seiji runs `xcrun simctl spawn <udid> log show --style compact --last <last_seconds>s [--predicate <predicate>]` with a timeout of 60 seconds.

**Arguments:**

| Name | Type | Required | Meaning |
|---|---|---|---|
| `lease_id` | string | No | See [The `lease_id` rule](#the-lease_id-rule) |
| `last_seconds` | integer | No | How far back (default 300, max 3600) |
| `predicate` | string | No | Unified-log predicate; defaults to the installed app's process and subsystem |

The default predicate is `process == "<executable>" OR subsystem BEGINSWITH "<bundle id>"`, or `subsystem BEGINSWITH "<bundle id>"` when the app has no executable name. With no `predicate` and no installed app, the call fails.

**Result:** one text block with the last 200 000 bytes of the output. `no matching log lines` when the output is empty.

**Errors:**

| Error text | Cause |
|---|---|
| `last_seconds must be 1-3600` | `last_seconds` is 0 or above 3600 |
| `no app is installed on this lease; pass predicate` | No `predicate`, and the lease has no default app |
| `simctl get_logs exited <n>: <output>` | `log show` failed, for example on a bad predicate |
| `simctl get_logs timed out: <output>` | `log show` took more than 60 seconds |
| `get_logs supports iOS simulators only for now` | An Android lease |
| [Lease errors](#lease-errors) | The lease could not be used |

**Example:**

```json
{"last_seconds": 60}
```

### `inspect_screen`

The current screen. iOS: the accessibility tree, one element per line. Android: Maestro's hierarchy. Use the exact labels and ids that it shows in your selectors.

**Arguments:**

| Name | Type | Required | Meaning |
|---|---|---|---|
| `lease_id` | string | No | Lease from `acquire_device`; optional when you hold exactly one device |

**What happens:**

- iOS: Seiji runs `axe --output json describe-ui --udid=<udid>` with a timeout of `axe.stepTimeoutSeconds` (default 60) and renders the tree (`render_tree`).
- Android: Seiji runs `maestro --device <device id> --driver-host-port <driver port> hierarchy --no-ansi --compact` with a timeout of 120 seconds. This needs `maestro` in the config.

**Result:** one text block, cut to the first 200 000 bytes.

The iOS lines have this form:

```text
<two spaces per level><type> label="<AXLabel>" id="<AXUniqueId or AXIdentifier>" value="<AXValue>" @(<x>,<y> <width>x<height>) disabled
```

- `<type>` is the node's `type`, else its `role`, else `?`.
- `label`, `id` and `value` appear only when the node has them. A node with both `AXUniqueId` and `AXIdentifier` shows two `id=` parts.
- The frame is in logical points, rounded to whole numbers. `disabled` appears when the node has `enabled: false`.
- A node without a label, an id and a value is left out, except a root. Its children move up one level.

Example:

```text
Application label="Demo" @(0,0 402x874)
  Button label="Sign In" id="signin" @(20,700 362x50)
  TextField label="Email" value="ana@example.com" disabled
  StaticText label="Welcome back, Ana!"
```

**Errors:**

| Error text | Cause |
|---|---|
| `describe-ui failed (<code>): <message>` | AXe returned an error envelope |
| `describe-ui timed out` | AXe took more than `axe.stepTimeoutSeconds` |
| `describe-ui failed: <output>` | AXe exited without a JSON envelope |
| ``Maestro is not configured on this host (`maestro` in seiji.json)`` | Android, and the config has no `maestro` |
| `maestro hierarchy exited <n>: <output>`, `maestro hierarchy timed out: <output>` | Android, and Maestro failed or took more than 120 seconds |
| [Lease errors](#lease-errors) | The lease could not be used |

**Example:**

```json
{}
```

### `take_screenshot`

A screenshot of your device (JPEG, longest side at most 2000 pixels).

**Arguments:**

| Name | Type | Required | Meaning |
|---|---|---|---|
| `lease_id` | string | No | Lease from `acquire_device`; optional when you hold exactly one device |

**What happens:** Seiji captures a PNG (`xcrun simctl io <udid> screenshot --type=png` for iOS, `adb -s <serial> exec-out screencap -p` for Android). Then Seiji converts it to JPEG at quality 85 in its own process, with the longest side at most 2000 pixels. Vision models reject larger images.

**Result:** one image block: base64 JPEG data, `mimeType` `image/jpeg`.

**Errors:**

| Error text | Cause |
|---|---|
| `taking screenshot exited <n>: <output>` | The capture failed |
| `reading screenshot exited <n>: <output>` | The capture wrote no PNG |
| `encoding screenshot: <cause>` | The PNG could not be decoded |
| `… timed out: <output>` | A step took more than 60 seconds |
| [Lease errors](#lease-errors) | The lease could not be used |

**Example result block:**

```json
{"type": "image", "data": "/9j/4AAQSkZJRgABAQ…", "mimeType": "image/jpeg"}
```

### `share_screen`

iOS: a one-time link (valid 60 s) for a person to watch your simulator live in a browser, or in Tern. View-only unless `control` is true.

**Arguments:**

| Name | Type | Required | Meaning |
|---|---|---|---|
| `lease_id` | string | No | Lease from `acquire_device`; optional when you hold exactly one device |
| `control` | boolean | No | Let the person tap and type too. Default `false`: watch only |

**What happens:** Seiji makes a ticket for the lease and returns a viewer link. The person opens it within 60 s; the ticket works once. Opening it starts a viewer session in the browser (see [Viewer routes](#viewer-routes)). The call takes no device time and does not wait for the person. [tern.md](tern.md) shows the viewer page.

**Result:** one text block with this JSON object (`ViewerLink`):

| Field | Type | Meaning |
|---|---|---|
| `url` | string | The viewer link, `<publicUrl>/view/open/<ticket>`, where `publicUrl` is the home node's `cluster.publicUrl` or else `listen.publicUrl`. Without either it is the path `/view/open/<ticket>`. In a cluster the home node makes the ticket, so the link opens there and the video does not cross another node |
| `expires_in` | integer | Seconds the link stays valid: `60` |
| `control` | boolean | Whether the viewer may send input |
| `lease_id` | string | The lease |

**Errors:**

| Error text | Cause |
|---|---|
| `the screen viewer supports iOS simulators only for now` | An Android lease |
| [Lease errors](#lease-errors) | The lease could not be used. A `booting` lease fails with `lease <lease id> is still booting` |

**Example call and result:**

```json
{"control": false}
```

```json
{
  "url": "https://seiji.example.com/view/open/9f2c…e41a",
  "expires_in": 60,
  "control": false,
  "lease_id": "l_3f9c2a7b1e04"
}
```

A link is a credential for its 60 seconds: whoever opens it first gets the session. Give it only to the person who should watch. See [security.md](security.md#the-viewer).

### `run_actions`

iOS: runs a sequence of UI steps and records evidence: a video, the app log, crash reports, a screenshot per step, and the accessibility tree at a failure. It stops at the first failed step unless `continue_on_error`. Returns a `run_id`. A run that does not pass is `isError` with a screenshot.

**Arguments:** the [common run arguments](#common-run-arguments), and:

| Name | Type | Required | Meaning |
|---|---|---|---|
| `actions` | array of actions | Yes | Steps, each an object with one key, e.g. `[{"launch_app": {}}, {"tap": {"label": "Sign In"}}, {"type": {"text": "ana@example.com"}}, {"wait_for": {"label": "Welcome"}}, {"screenshot": {"name": "home"}}]`. See [Actions reference](#actions-reference) |
| `screenshot_each_step` | boolean | No | A screenshot after every step (default true). Failed steps always get one |
| `continue_on_error` | boolean | No | Run the remaining steps after a failure (default false) |

**What happens:**

1. Seiji checks the count (1 to `evidence.maxSteps`, default 200) and validates every action. A bad action fails the call before anything runs, and no run is recorded.
2. Seiji records the run (see [How a run is recorded](#how-a-run-is-recorded)). The step engine runs the actions one by one. The whole run, all steps included, may take at most `evidence.maxRunSeconds` (default 1800).
3. After each step, Seiji saves `steps/NNN-<kind>.png` when `screenshot_each_step` is true. After a failed step, it saves `steps/NNN-<kind>-failure.png` and the rendered accessibility tree `steps/NNN-<kind>-tree.txt`.
4. After a failure, the next steps are `skipped` with the error `an earlier step failed`, unless `continue_on_error` is true.

The `input` of the manifest holds `actions` (with secret text replaced by `<redacted>`), `screenshot_each_step` and `continue_on_error`.

**Statuses and verdicts:**

| Status | Verdict |
|---|---|
| `passed` | `<n> of <n> steps passed` |
| `failed` | `step <k> (<kind>) failed: <error>`, with ` (+<m> more)` when more steps failed. `<k>` counts from 1 |
| `failed` | `<passed> of <n> steps ran: the run reached evidence.maxRunSeconds`, when the time ran out between steps |
| `cancelled` | The lease was released during the run: `the lease was released during the run: <verdict>` |
| `error` | The error chain of a failure outside the steps |

**Errors** (before a run exists):

| Error text | Cause |
|---|---|
| `run_actions takes 1-<evidence.maxSteps> actions` | `actions` is empty or too long |
| `action <i> (<kind>): <cause>` | Action `<i>` (counted from 1) is not valid. `<cause>` is one of the texts in the [Actions reference](#actions-reference) |
| `run_actions supports iOS simulators only for now` | An Android lease |
| The [common run errors](#common-run-errors) | See there |

**Example call:**

```json
{
  "name": "Login with a valid account",
  "tags": ["smoke", "PR-123"],
  "actions": [
    {"launch_app": {}},
    {"tap": {"id": "email"}},
    {"type": {"text": "ana@example.com"}},
    {"tap": {"id": "password"}},
    {"type": {"text": "hunter2", "secret": true, "submit": true}},
    {"wait_for": {"label": "Welcome", "timeout_seconds": 15}},
    {"screenshot": {"name": "home"}}
  ]
}
```

The result is a [run summary](#run-results).

### `run_xctest`

iOS: runs a compiled XCUITest bundle (`xcodebuild test-without-building`) on your simulator. Keeps the `.xcresult`, per-test results, attachments, video, logs and crash reports. Returns a `run_id`.

**Arguments:** the [common run arguments](#common-run-arguments), and:

| Name | Type | Required | Meaning |
|---|---|---|---|
| `app_id` | string | Yes | `app_id` of a .zip/.tar.gz of the `build-for-testing` Products folder (the `.xctestrun` file and the `Debug-iphonesimulator` folder with the app and its test runner). See [Preparing an XCTest bundle](#preparing-an-xctest-bundle) |
| `xctestrun` | string | No | `.xctestrun` file name; the first one in the bundle when omitted |
| `only_testing` | array of strings | No | `Target[/Class[/method]]` to run only these. Each one becomes `-only-testing:<id>` |
| `skip_testing` | array of strings | No | `Target[/Class[/method]]` to skip. Each one becomes `-skip-testing:<id>` |
| `test_configuration` | string | No | Test plan configuration name. Passed as `-only-test-configuration <name>` |

**What happens:**

1. Seiji finds your build and checks the options.
2. Seiji records the run (see [How a run is recorded](#how-a-run-is-recorded)). The engine copies the build into `<lease dir>/app/` and runs `XCTEST_SCRIPT` as the tenant account:
   1. It extracts the archive (`.zip` with `ditto`, `.tar.gz` or `.tgz` with `tar`).
   2. It finds the `.xctestrun` file (the named one, or the first one) at most four levels deep.
   3. It runs `xcrun xcodebuild test-without-building -xctestrun <file> -destination "platform=iOS Simulator,id=<udid>" -resultBundlePath xctest/result.xcresult <filters>`, with the output in `xctest/xcodebuild.log`.
   4. If the result bundle exists, it writes `xcrun xcresulttool get test-results summary` to `xctest/xcresult-summary.json` and `get test-results tests` to `xctest/xcresult-tests.json`, exports the attachments to `xctest/attachments/`, and zips the bundle to `xctest/result.xcresult.zip`.
3. The run may take at most `xctest.timeoutSeconds` (default 3600). Seiji writes the last 8000 bytes of the output to `xctest/output-tail.txt`.
4. The steps of the manifest are the test cases of `xcresult-tests.json`: one record for each `Test Case` node, with `index`, `name` (`<bundle>/<suite>/<test>`), `status` (`passed`, `failed` or `skipped`; `Expected Failure` counts as `passed`), `duration_ms` and `error` (the first `Failure Message`).

The tests run as the tenant account and can run any code that account can run. Under `shared` isolation that is the daemon account. See [security.md](security.md).

Install the app under test with `install_app` first. The run takes the log predicate and the crash report name from the default app of the lease. Without one, the run has a warning and no `app.log`.

**Statuses and verdicts:**

| xcodebuild result | Status | Verdict |
|---|---|---|
| Exit 0 | `passed` | `<n> tests: <p> passed, <f> failed, <s> skipped` |
| Exit 65 (tests failed) | `failed` | `<n> tests: <p> passed, <f> failed, <s> skipped` |
| Timeout | `failed` | `xcodebuild timed out (xctest.timeoutSeconds)` |
| Released lease | `cancelled` | `the lease was released` |
| Another exit code | `error` | `xcodebuild exited <n>: <last 400 bytes of the output>`, or `xcodebuild exited by signal: …`. A bad archive gives `xcodebuild exited 2: XCTest bundles must be a .zip or .tar.gz of the build-for-testing Products folder`, a bundle without `.xctestrun` gives `xcodebuild exited 2: no .xctestrun file in the bundle` |

The `input` of the manifest holds `app_id`, `filename`, `xctestrun`, `only_testing`, `skip_testing` and `test_configuration`.

**Errors** (before a run exists):

| Error text | Cause |
|---|---|
| `run_xctest is turned off on this host (xctest.enabled)` | The operator set `xctest.enabled` to `false` |
| `no uploaded app "<app id>"` | The build does not exist, belongs to another user, or has expired |
| `xctestrun must be a file name ending in .xctestrun` | `xctestrun` has a `/`, needs cleaning, or has another extension |
| `test identifier "<id>" must be Target[/Class[/method]] of [A-Za-z0-9_./-]` | An `only_testing` or `skip_testing` value is empty, longer than 512 characters, or has another character |
| `test_configuration must be 1-200 characters on one line` | `test_configuration` is empty, too long, or has a newline |
| `run_xctest supports iOS simulators only for now` | An Android lease |
| The [common run errors](#common-run-errors) | See there |

**Example call:**

```json
{
  "app_id": "a_7c3e9d2b1f40",
  "name": "Nightly UI tests",
  "tags": ["nightly"],
  "only_testing": ["MyAppUITests/LoginTests"]
}
```

The result is a [run summary](#run-results).

### `run_flow`

Runs a Maestro flow (inline YAML) and records it like `run_actions`. Needs Maestro on the host. Call `cheat_sheet` before writing unfamiliar Maestro commands. This is the only run tool that also works on Android.

**Arguments:** the [common run arguments](#common-run-arguments), and:

| Name | Type | Required | Meaning |
|---|---|---|---|
| `yaml` | string | Yes | Maestro flow YAML: config section (`appId: com.example`), `---`, then commands |
| `env` | object of string to string | No | Variables available to the flow as `${NAME}`. Only the keys are kept in the evidence. Each key must match `[A-Za-z0-9_]+` |

**What happens:**

1. Seiji checks that the config has `maestro` and that every `env` key is valid, and writes the YAML to a daemon-owned temp file.
2. Seiji records the run (see [How a run is recorded](#how-a-run-is-recorded)). On Android, there is no video, no log and no crash collection.
3. The engine writes the YAML to `<run dir>/flow.yaml` as the tenant account. Then it runs this command as the tenant account (or as the daemon account under `shared` isolation), with the lease dir as the working directory:

   ```sh
   maestro --device <device id> --driver-host-port <driver port> test --no-ansi --format junit --output <run dir>/maestro/report.xml --debug-output <run dir>/maestro/debug --flatten-debug-output --test-output-dir <run dir>/maestro/output -e NAME=value <run dir>/flow.yaml
   ```

   `<run dir>` is `<lease dir>/runs/<run id>`.

4. Seiji stops the flow after `maestro.flowTimeoutSeconds` (default 600). It writes Maestro's standard output and standard error to `maestro/output.txt`.
5. The steps of the manifest come from Maestro's `commands-*.json` debug files: one record for each command, with `index`, `action` (Maestro's command object), `status` (`COMPLETED` becomes `passed`, `FAILED` becomes `failed`, `SKIPPED` and `PENDING` become `skipped`), `duration_ms` and `error`.

Each lease has its own driver port, so flows on different devices run at the same time. Seiji does not use `maestro mcp`, because it fixes the iOS XCTest port at 22087 (`McpMaestroSessionManager.DEFAULT_XCTEST_PORT`), and two iOS simulators on one host would collide.

The `input` of the manifest holds `yaml` and `env_keys`. The `env` values are not stored in the manifest.

**Statuses and verdicts:**

| Maestro result | Status | Verdict |
|---|---|---|
| Exit 0 | `passed` | `the flow passed` |
| Timeout | `failed` | `the flow timed out (maestro.flowTimeoutSeconds)` |
| Another exit | `failed` | `the flow failed (exit <n>): <last non-empty output line>`, or `(exit signal)` |
| Writing the flow failed | `error` | `writing flow exited <n>: <output>` |

**Errors** (before a run exists):

| Error text | Cause |
|---|---|
| ``Maestro is not configured on this host (`maestro` in seiji.json)`` | The config has no `maestro` section |
| `env key "<key>" must match [A-Za-z0-9_]+` | An `env` key is empty, longer than 128 characters, or has another character |
| The [common run errors](#common-run-errors) | See there |

**Example call:**

```json
{
  "name": "Sign in",
  "yaml": "appId: com.example.myapp\n---\n- launchApp\n- tapOn: \"Sign in\"\n- assertVisible: \"Welcome\"",
  "env": {"USER_EMAIL": "qa@example.com"}
}
```

The result is a [run summary](#run-results).

### `list_runs`

Your recorded runs, newest first.

**Arguments:**

| Name | Type | Required | Meaning |
|---|---|---|---|
| `status` | string | No | `passed`, `failed`, `error`, `cancelled` or `running` |
| `tag` | string | No | Only runs that have this tag |
| `limit` | integer | No | Default 20, max 200. Values outside 1-200 are clamped |

**Result:** one text block with a JSON array of run objects (`RunView`):

| Field | Type | Meaning |
|---|---|---|
| `run_id` | string | `r_<12 hex>` |
| `kind` | string | `actions`, `flow` or `xctest` |
| `name` | string or null | The `name` of the run |
| `tags` | array of strings | The `tags` of the run |
| `status` | string | `running`, `passed`, `failed`, `error` or `cancelled` |
| `verdict` | string or null | The verdict. Null while the run is `running`. `server restarted during the run` for a run that a restart interrupted |
| `lease_id` | string | The lease the run used |
| `started_at` | integer | Unix seconds |
| `ended_at` | integer or null | Unix seconds. Null while the run is `running` |
| `bytes` | integer | The size of the run's evidence. 0 while the run is `running` |

Runs are deleted `evidence.retentionHours` (default 168) after they ended.

**Errors:** `status must be running, passed, failed, error or cancelled` for another `status`. A SQLite failure returns its text.

**Example:**

```json
{"tag": "PR-123", "limit": 5}
```

```json
[
  {
    "run_id": "r_9b2c4e1f0a37",
    "kind": "actions",
    "name": "Login with a valid account",
    "tags": ["smoke", "PR-123"],
    "status": "passed",
    "verdict": "7 of 7 steps passed",
    "lease_id": "l_3f9c2a7b1e04",
    "started_at": 1794823500,
    "ended_at": 1794823541,
    "bytes": 6482113
  }
]
```

### `get_run`

A run's manifest: status, verdict, device, app, every step with its timing and error, and every file with its size and SHA-256.

**Arguments:**

| Name | Type | Required | Meaning |
|---|---|---|---|
| `run_id` | string | Yes | A `run_id` from a run tool or `list_runs` |

**Result:** one text block with the pretty-printed `manifest.json` of the run, cut to the first 200 000 bytes. The fields of `Manifest` (schema `seiji.run.v1`):

| Field | Type | Meaning |
|---|---|---|
| `schema` | string | `seiji.run.v1` |
| `run_id` | string | `r_<12 hex>` |
| `kind` | string | `actions`, `flow` or `xctest` |
| `name` | string or null | The `name` of the run |
| `tags` | array of strings | The `tags` of the run |
| `status` | string | `passed`, `failed`, `error` or `cancelled` |
| `verdict` | string | One line: what happened |
| `user` | string | The user name |
| `lease_id` | string | The lease the run used |
| `device` | object | `platform`, `model`, `udid`, `device_type` and `runtime`. `device_type` and `runtime` come from `ios.models`; they are null on Android |
| `app` | object | The default app of the lease at the start of the run (`filename`, `bundle_id`, `executable`, `version`). Absent when no app was installed |
| `started_at`, `ended_at` | integer | Unix seconds |
| `seiji_version` | string | The version of `seiji serve` |
| `input` | object | What the run executed: actions, flow YAML or XCTest options |
| `steps` | array | Per-step records (`run_actions`), per-command records (`run_flow`) or per-test results (`run_xctest`) |
| `files` | array | Every file of the evidence, sorted by path: `{"path", "bytes", "sha256"}`. `manifest.json` itself is not listed |
| `dropped` | array of strings | Files that were not kept because the run hit `evidence.maxRunBytes` or the user's quota |
| `warnings` | array of strings | Problems while collecting evidence that did not fail the run |

A `run_actions` step record has these fields:

| Field | Type | Meaning |
|---|---|---|
| `index` | integer | The position in `actions`, from 0 |
| `action` | object | The action as stored: secret text replaced by `<redacted>`. Fields that were not given are left out |
| `status` | string | `passed`, `failed` or `skipped` |
| `started_ms` | integer | Milliseconds from the start of the steps |
| `duration_ms` | integer | Milliseconds. 0 for a skipped step |
| `error` | string | Present for a failed or skipped step |
| `files` | array of strings | Paths relative to the run, e.g. `steps/003-tap.png`. Absent when empty |

The texts of `warnings`:

| Warning | Cause |
|---|---|
| `video: <cause>` | The screen recording did not start |
| `logs: <cause>` | The log stream did not start |
| `logs: no app is installed on this lease; pass log_predicate` | `capture_logs` is true, there is no `log_predicate`, and the lease has no default app |
| `crash reports: <cause>` | The crash report search failed |
| `app.log was cut to <n> bytes` | `app.log` was larger than half the run's byte budget |
| `listing the run's files: <output>` | `find` in the tenant's run dir failed |
| `skipped a file with an unusable name: "<path>"` | A tenant file path cannot be cleaned (see [How a run is recorded](#how-a-run-is-recorded)) |
| `copying <path>: <cause>` | A tenant file could not be copied |
| `skipped "<path>": <clean path> already exists in the evidence` | A tenant file would replace a file already in the evidence: one that Seiji wrote, or an earlier tenant file whose name cleans to the same path |
| `the server restarted during the run; only files written before that are kept` | A restart interrupted the run (see [How a run is recorded](#how-a-run-is-recorded)) |
| `recording the run failed` | Seiji could not finish the evidence of the run (see [Common run errors](#common-run-errors)) |
| `removing the tenant's copy: <cause>` | The tenant's run dir could not be deleted |

**Errors:**

| Error text | Cause |
|---|---|
| `no run "<run id>" for you` | The run does not exist, was deleted after `evidence.retentionHours`, or belongs to another user |
| `run <run id> is still running` | The run has not ended |
| `the run has no manifest yet: <cause>` | The run has no `manifest.json` |
| `the files of run <run id> are on node <node> and not in storage yet; try again later` | In a cluster with `storage`: the run ended on another node, whose upload has not gone through yet |
| `the files of run <run id> are on node <node>; this cluster has no storage section, so only that node reads them` | In a cluster without `storage`: the run ran on another node |
| `the manifest of run <run id> is missing from storage` | The row names an S3 prefix without a manifest, for example after someone deleted the objects |

**Example:**

```json
{"run_id": "r_9b2c4e1f0a37"}
```

```json
{
  "schema": "seiji.run.v1",
  "run_id": "r_9b2c4e1f0a37",
  "kind": "actions",
  "name": "Login with a valid account",
  "tags": ["smoke", "PR-123"],
  "status": "passed",
  "verdict": "2 of 2 steps passed",
  "user": "alice",
  "lease_id": "l_3f9c2a7b1e04",
  "device": {"platform": "ios", "model": "iphone-16", "udid": "8D1B6E4A-2C3F-4E5A-9B7C-1A2B3C4D5E6F", "device_type": "com.apple.CoreSimulator.SimDeviceType.iPhone-16", "runtime": "com.apple.CoreSimulator.SimRuntime.iOS-18-4"},
  "app": {"filename": "MyApp.zip", "bundle_id": "com.example.myapp", "executable": "MyApp", "version": "1.4.0"},
  "started_at": 1794823500,
  "ended_at": 1794823511,
  "seiji_version": "0.6.0",
  "input": {"actions": [{"launch_app": {"arguments": []}}, {"type": {"text": "<redacted>", "submit": true, "secret": true}}], "screenshot_each_step": true, "continue_on_error": false},
  "steps": [
    {"index": 0, "action": {"launch_app": {"arguments": []}}, "status": "passed", "started_ms": 0, "duration_ms": 1840, "files": ["steps/000-launch_app.png"]},
    {"index": 1, "action": {"type": {"text": "<redacted>", "submit": true, "secret": true}}, "status": "passed", "started_ms": 1990, "duration_ms": 910, "files": ["steps/001-type.png"]}
  ],
  "files": [
    {"path": "app.log", "bytes": 18211, "sha256": "4f1c…"},
    {"path": "steps/000-launch_app.png", "bytes": 412337, "sha256": "a90e…"},
    {"path": "steps/001-type.png", "bytes": 409118, "sha256": "77b2…"},
    {"path": "video.mp4", "bytes": 1388402, "sha256": "e3d5…"}
  ],
  "dropped": [],
  "warnings": []
}
```

### `get_run_artifact`

One file of a run. Images come back as a JPEG, small text files (logs, trees, JSON) inline, anything else (video, `.xcresult`) as a download link.

**Arguments:**

| Name | Type | Required | Meaning |
|---|---|---|---|
| `run_id` | string | Yes | A `run_id` from a run tool or `list_runs` |
| `path` | string | Yes | A path from the run's file list, e.g. `steps/003-tap.png`, `app.log`, `video.mp4`. `manifest.json` also works |

**What happens:** Seiji serves only `manifest.json` and the paths that the manifest lists. The file extension decides the content type and the result:

| Extension | Content type | Result |
|---|---|---|
| `png`, `jpg`, `jpeg` | `image/png`, `image/jpeg` | One image block: a JPEG made in Seiji's own process from the daemon's copy, longest side at most 2000 pixels, quality 85. The daemon account parses an image that the tenant wrote |
| `txt`, `log`, `ips`, `json`, `xml`, `yaml`, `yml`, at most 200 000 bytes (`MAX_INLINE_ARTIFACT`) | `text/plain; charset=utf-8`, `application/json`, `application/xml`, `application/yaml` | One text block with the whole file |
| The same, above 200 000 bytes | The same | One text block: `<bytes> bytes; last 200000 shown. Full file: <url>`, a blank line, then the last 200 000 bytes |
| Anything else (`mp4`, `zip`, …) | `video/mp4`, `application/zip`, `application/octet-stream` | One text block with JSON: `{"path", "bytes", "content_type", "download"}` |

`<url>` and `download` are `<listen.publicUrl>/v1/runs/<run id>/files/<path>`. Without `listen.publicUrl`, they start at `/v1/runs/`. Download them with the bearer token (see [HTTP API](#http-api)).

**Errors:**

| Error text | Cause |
|---|---|
| `the run has no file "<path>"` | The manifest does not list the path |
| `converting the image: <cause>` | The file is not a PNG or JPEG that Seiji can decode |
| The `get_run` errors | `no run "<run id>" for you`, `run <run id> is still running`, `the run has no manifest yet: <cause>` |

**Example:**

```json
{"run_id": "r_9b2c4e1f0a37", "path": "video.mp4"}
```

```json
{
  "path": "video.mp4",
  "bytes": 1388402,
  "content_type": "video/mp4",
  "download": "https://seiji.example.com/v1/runs/r_9b2c4e1f0a37/files/video.mp4"
}
```

### `export_evidence`

Evidence for a pull request: a Markdown summary (verdict, device, app, step table, links to the video, log, crash reports and failure screenshots) and the `evidence.zip` download link.

**Arguments:**

| Name | Type | Required | Meaning |
|---|---|---|---|
| `run_id` | string | Yes | A `run_id` from a run tool or `list_runs` |

**Result:** one text block with Markdown. `GET /v1/runs/{run_id}/report.md` returns the same text. It has:

1. A heading `### <mark> <name>`. `<mark>` is ✅ for `passed`, ❌ for `failed`, ⏹️ for `cancelled` and ⚠️ for `error`. Without a `name`, the title is `<kind> run`.
2. A line `**<status>**: <verdict>`.
3. A list: `Device: <model> (<platform>, <runtime>)`, ``App: `<bundle id>` <version>`` (when the run had an app), ``Run: `<run id>` (<seconds>s), lease `<lease id>` ``, and `Tags: …` (when the run has tags).
4. A table `| # | Step | Status | Time | Error |` with one row for each step. The step is the action as compact JSON (or the test or command name), cut to 120 characters.
5. `Files:` with links to `video.mp4`, `app.log`, every `crashes/…` file, every `…-failure.png` and every `….xcresult.zip`, with their sizes.
6. A line ``Evidence: [evidence.zip](<base>/evidence.zip) · manifest SHA-256 `<hash>` · <n> files``.
7. When files were dropped: `> <n> file(s) were not kept: the run hit its evidence size limit.`

`<base>` is `<listen.publicUrl>/v1/runs/<run id>`, or `/v1/runs/<run id>` without `listen.publicUrl`. The links need the bearer token, so a reviewer without a token cannot open them. Attach `evidence.zip` to the pull request when reviewers need the files.

**Errors:** the `get_run` errors.

**Example result:**

```markdown
### ❌ Login with a valid account

**failed**: step 2 (tap) failed: tap failed (elementNotFound): No accessibility element matched --label 'Sign In'.

- Device: iphone-16 (ios, com.apple.CoreSimulator.SimRuntime.iOS-18-4)
- App: `com.example.myapp` 1.4.0
- Run: `r_9b2c4e1f0a37` (14s), lease `l_3f9c2a7b1e04`
- Tags: smoke, PR-123

| # | Step | Status | Time | Error |
|---|---|---|---|---|
| 1 | ✅ `{"launch_app":{"arguments":[]}}` | passed | 1.8s |  |
| 2 | ❌ `{"tap":{"label":"Sign In"}}` | failed | 5.4s | tap failed (elementNotFound): No accessibility element matched --label 'Sign In'. |

Files:
- [app.log](https://seiji.example.com/v1/runs/r_9b2c4e1f0a37/files/app.log) (18211 bytes)
- [steps/001-tap-failure.png](https://seiji.example.com/v1/runs/r_9b2c4e1f0a37/files/steps/001-tap-failure.png) (409118 bytes)
- [video.mp4](https://seiji.example.com/v1/runs/r_9b2c4e1f0a37/files/video.mp4) (1388402 bytes)

Evidence: [evidence.zip](https://seiji.example.com/v1/runs/r_9b2c4e1f0a37/evidence.zip) · manifest SHA-256 `5d0c…` · 6 files
```

### `cheat_sheet`

The Maestro cheat sheet: flow syntax, commands and selector rules. Read it before you write flows with commands that you do not know. It does not apply to `run_actions`.

**Arguments:** none. No lease is needed.

**What happens:** the first successful call downloads `https://api.copilot.mobile.dev/v2/bot/maestro-cheat-sheet` (timeout 60 seconds). The server keeps the text in memory until it stops. A failed download is not kept, so the next call tries again. The host needs outbound HTTPS.

**Result:** one text block with the cheat sheet.

**Errors:** `fetching the Maestro cheat sheet; see https://docs.maestro.dev/llms.txt: <cause>`.

## Run results

`run_actions`, `run_xctest` and `run_flow` record a run and return the same summary.

### Common run arguments

Every run tool takes these arguments (`RunCommon`) next to its own:

| Name | Type | Required | Meaning |
|---|---|---|---|
| `lease_id` | string | No | Lease from `acquire_device`; optional when you hold exactly one device |
| `name` | string | No | Title shown in the evidence, e.g. "Login with a valid account". 1-200 characters |
| `tags` | array of strings | No | Labels for `list_runs`, e.g. `["smoke", "PR-123"]` ([A-Za-z0-9_-], at most 10). Each tag has 1-64 characters |
| `record_video` | boolean | No | Record the screen (default true). iOS only |
| `capture_logs` | boolean | No | Stream the app's unified log into `app.log` (default true). iOS only |
| `log_predicate` | string | No | Log predicate; defaults to the installed app's process and subsystem. 1-2000 characters |

### Common run errors

| Error text | Cause |
|---|---|
| `name must be 1-200 characters` | `name` is empty or too long |
| `at most 10 tags` | More than 10 tags |
| `tags: name "<tag>" must be 1-64 characters of [A-Za-z0-9_-]` | A tag is empty, too long, or has another character |
| `log_predicate must be 1-2000 characters` | `log_predicate` is empty or too long |
| `evidence quota full: <held> of <evidence.maxBytesPerUser> bytes kept or reserved by running runs; runs expire <evidence.retentionHours>h after they end` | Your ended runs and the byte budgets reserved by your running runs reach `evidence.maxBytesPerUser` (default 5 GiB) |
| `preparing the run exited <n>: <output>` | The tenant's run dir could not be made |
| [Lease errors](#lease-errors) | The lease could not be used |
| `run <run id> failed while recording its evidence: <cause>` | The run exists, but copying, hashing or writing the manifest failed. Seiji closes the run as `error` (see below) |

After the run exists, an engine failure does not return a tool error. It becomes a run with the status `error`, and its verdict is the error chain. When the evidence recording itself fails, the tool returns the error above, and Seiji still writes a manifest: status `error`, the error chain as verdict, the warning `recording the run failed`, an empty `steps`, a null `input`, no `app`, and the files already in the daemon's run dir. No run stays `running`.

### How a run is recorded

A run holds the op lock of the lease from start to end.

```mermaid
flowchart TD
    A[Check options, quota and lease] --> B[Make run dirs, insert a running row]
    B --> C[Start captures: video, log stream]
    C --> D[Run the engine: actions, flow or xctest]
    D --> E[Stop captures]
    E --> F[Collect crash reports]
    F --> G[Screenshot if failed or error]
    G --> H[Copy tenant files out within the byte budget]
    H --> I[Hash every file, write manifest.json]
    I --> J[Finish the row: status, verdict, bytes]
```

1. Seiji checks the options and your evidence quota. The quota counts the bytes of your ended runs and the byte budgets that your running runs reserve. The byte budget of the run is the smaller of `evidence.maxRunBytes` (default 2 GiB) and what is left of `evidence.maxBytesPerUser`. The run reserves it until it ends.
2. Seiji makes two run dirs. The tenant's run dir `<lease dir>/runs/<run id>/` is where device tools write as the tenant account. The daemon's run dir `<dataDir>/runs/<user id>/<run id>/` holds the evidence. It inserts a row with the status `running`.
3. On iOS, Seiji starts the captures. A capture that fails to start becomes a warning, not a failure.
   - Video (`record_video`): `xcrun simctl io <udid> recordVideo --codec=h264 --force <tenant run dir>/video.mp4`.
   - Log (`capture_logs`): `xcrun simctl spawn <udid> log stream --style compact --level debug --predicate <predicate>`, written to `app.log` in the daemon's run dir.
4. The engine runs. A cancelled lease turns a status other than `passed` into `cancelled`. `cancelled` means only that the lease was released.
5. Evidence collection is never cancelled. Seiji stops the video with SIGINT, so `recordVideo` writes a playable file, and stops the log stream. On iOS, when the default app has an executable name, it copies crash reports `<executable>-*.ips` from `~/Library/Logs/DiagnosticReports` of the account that runs the simulator, newer than the start of the run, into `crashes/`. Under `shared` isolation, all users share that folder, so a crash of the same app name in another user's run at the same time can land in your evidence.
6. For a `failed` or `error` run, Seiji takes a JPEG screenshot for the result.
7. Seiji cuts `app.log` to half the byte budget when it is larger.
8. Seiji copies every regular file of the tenant's run dir into the daemon's run dir (`copy_out`). It reads each file as the tenant account with `cat`, so a symlink reaches only what the tenant can read. It cleans each path: characters other than `A-Z`, `a-z`, `0-9`, `.`, `-` and `_` become `_`, each part is cut to 128 characters and loses leading dots, and a path with an empty part, `.`, `..` or more than 8 levels is skipped. A file never replaces one already in the evidence: Seiji's own files (`app.log`, trees, outputs) and the first tenant file of a cleaned name keep their place. A file that does not fit in the rest of the budget is listed in `dropped`. Then Seiji deletes the tenant's run dir.
9. Seiji hashes every file with SHA-256 and writes `manifest.json`. It sets the row's status, end time, size and verdict. With [`storage`](configuration.md#storage), once the device is free again (the lease's op lock is released), it uploads the listed files and then `manifest.json` to S3 before the tool answers, writes their place into the row, and deletes the daemon's run dir. Until then, and when the upload fails, the run's home node serves the files from its disk and uploads them later.

The video and the log stream grow while the run executes. The byte budget applies only at the end: `app.log` is cut, and a `video.mp4` that does not fit is dropped. Until then, both use disk space on the host.

A restart closes every `running` run: Seiji writes a manifest with the status `error`, the verdict `server restarted during the run`, the warning `the server restarted during the run; only files written before that are kept`, an empty `steps`, and the files that exist in the daemon's run dir. Files in the tenant's run dir are not copied. The run's bytes count against your quota. The reaper deletes a run and its files `evidence.retentionHours` after it ended. A released lease does not delete its runs.

### Run directory layout

| Path | Written by | Contents |
|---|---|---|
| `manifest.json` | Seiji | The manifest. Not listed in `files` |
| `video.mp4` | Tenant | The screen recording (iOS) |
| `app.log` | Seiji | The log stream (iOS) |
| `crashes/<executable>…ips` | Tenant | Crash reports of the app (iOS) |
| `steps/NNN-<kind>[-name\|-failure\|-tree].<ext>` | Tenant (`.png`), Seiji (`.txt`, `.json`) | `run_actions` screenshots and trees (see [File names](#file-names)) |
| `flow.yaml` | Tenant | `run_flow`: the flow |
| `maestro/output.txt` | Seiji | `run_flow`: Maestro's output |
| `maestro/report.xml`, `maestro/debug/…`, `maestro/output/…` | Tenant | `run_flow`: the JUnit report, the debug output and the test output |
| `xctest/xcodebuild.log`, `xctest/result.xcresult.zip`, `xctest/xcresult-summary.json`, `xctest/xcresult-tests.json`, `xctest/attachments/…` | Tenant | `run_xctest`: the log, the result bundle, the summaries and the attachments |
| `xctest/output-tail.txt` | Seiji | `run_xctest`: the last 8000 bytes of the output |

### The summary

The result has one text block with this JSON object, and one image block (`image/jpeg`) of the screen when the status is `failed` or `error` and the screenshot succeeded. `isError` is `false` only for `passed`.

| Field | Type | Meaning |
|---|---|---|
| `run_id` | string | `r_<12 hex>` |
| `status` | string | `passed`, `failed`, `error` or `cancelled` |
| `verdict` | string | One line: what happened |
| `steps` | array | One object for each step: `index`, `step` (the action kind, the Maestro command, or the test name), `status`, `duration_ms`, `error` and `files`. A missing value is `null` |
| `files` | integer | The number of files in the evidence |
| `video` | boolean | `video.mp4` is in the evidence |
| `crash_reports` | integer | The number of files under `crashes/` |
| `dropped_files` | integer | The number of files that did not fit in the byte budget |
| `warnings` | array of strings | See the warnings of [`get_run`](#get_run) |
| `manifest_sha256` | string | The SHA-256 of `manifest.json` |
| `evidence_zip` | string | `<listen.publicUrl>/v1/runs/<run id>/evidence.zip` |
| `next` | string | `get_run for every file, get_run_artifact to look at one, export_evidence for a PR summary` |

**Example:**

```json
{
  "run_id": "r_9b2c4e1f0a37",
  "status": "failed",
  "verdict": "step 2 (tap) failed: tap failed (elementNotFound): No accessibility element matched --label 'Sign In'.",
  "steps": [
    {"index": 0, "step": "launch_app", "status": "passed", "duration_ms": 1840, "error": null, "files": ["steps/000-launch_app.png"]},
    {"index": 1, "step": "tap", "status": "failed", "duration_ms": 5410, "error": "tap failed (elementNotFound): No accessibility element matched --label 'Sign In'.", "files": ["steps/001-tap-failure.png", "steps/001-tap-tree.txt"]},
    {"index": 2, "step": "screenshot", "status": "skipped", "duration_ms": 0, "error": "an earlier step failed", "files": null}
  ],
  "files": 6,
  "video": true,
  "crash_reports": 0,
  "dropped_files": 0,
  "warnings": [],
  "manifest_sha256": "5d0c3b…",
  "evidence_zip": "https://seiji.example.com/v1/runs/r_9b2c4e1f0a37/evidence.zip",
  "next": "get_run for every file, get_run_artifact to look at one, export_evidence for a PR summary"
}
```

## Actions reference

An action is an object with one key: the action kind. The value holds its fields. For example `{"tap": {"label": "Sign In"}}`, `{"button": "home"}` or `{"key": 40}`. An unknown kind, a second key or an unknown field is a schema error (`failed to deserialize parameters: <cause>`). A field that fits the schema but breaks a rule fails the call with `action <i> (<kind>): <rule text>`.

AXe sends the screen input (`tap`, `type`, `swipe`, `scroll`, `button`, `key`) and reads the accessibility tree. Seiji runs each AXe command as `axe --output json <command> … --udid=<udid>`, with every value in the form `--key=value`, so a value that starts with `-` is never read as a flag. One AXe command may take at most `axe.stepTimeoutSeconds` (default 60). The native actions (`open_url`, `launch_app`, `terminate_app`) use `simctl`.

### Actions

| Kind | Fields | Rules and defaults | What runs |
|---|---|---|---|
| `tap` | `id`, `label`, `value`, `element_type`, `x`, `y`, `count`, `hold_seconds`, `timeout_seconds` | Exactly one of `id`, `label` and `value`, or both `x` and `y` (logical points). `element_type` and `timeout_seconds` need a selector. `count` is 1, or 2 for a double tap. `hold_seconds` is above 0 and at most 10, for a long press, and not with `count: 2`. `timeout_seconds` is how long to wait for the element: default 5, above 0 and at most 30. `contains` is not accepted | `axe tap --id=…\|--label=…\|--value=… --wait-timeout=<s> [--element-type=…]`, or `axe tap --x=… --y=…`, plus `[--count=…] [--hold=…]`. AXe finds the element |
| `type` | `text`, `submit`, `secret` | `text` is 1-10000 bytes, typed into the focused field on the simulator's keyboard layout. `submit` presses Return afterwards (default false). `secret` keeps the text out of the evidence: recorded as `<redacted>` (default false) | `axe type --stdin`, with the text in a daemon-owned file as standard input. `submit` adds `axe key 40` |
| `swipe` | `from`, `to`, `duration_seconds` | `from` and `to` are `[x, y]` in logical points. `duration_seconds` is above 0 and at most 10. Without it, Seiji passes no duration and AXe uses its default | `axe swipe --start-x=… --start-y=… --end-x=… --end-y=… [--duration=…]` |
| `scroll` | `direction`, `until`, `max_swipes` | `direction` is `up`, `down`, `left` or `right`: the content direction. `until` is a selector with exactly one of `id` and `label`, and nothing else: keep scrolling until it is on screen. `max_swipes` is 1-50 (default 10) and needs `until` | `axe gesture scroll-up\|scroll-down\|scroll-left\|scroll-right [--until-id=…\|--until-label=… --max-swipes=…]` |
| `button` | a string | `home`, `lock`, `side-button` or `siri` | `axe button <name>` |
| `key` | an integer | A HID usage code 0-255, for example 40 Return, 41 Escape, 42 Backspace, 43 Tab | `axe key <code>` |
| `wait_for` | `id`, `label`, `value`, `contains`, `element_type`, `timeout_seconds`, `gone` | A [selector](#selectors) with at least one of `id`, `label`, `value` and `contains`. `timeout_seconds` default 10, above 0 and at most 120. `gone: true` waits until the element disappears (default false) | Reads the tree every 500 ms until the element is there (or gone) |
| `assert_visible` | a selector | At least one of `id`, `label`, `value` and `contains` | Fails unless the element is on screen within 2 s |
| `assert_not_visible` | a selector | The same | Fails if the element is still on screen after 2 s |
| `screenshot` | `name` | `name` is 1-64 characters of `[A-Za-z0-9_-]`; it becomes the file name | `simctl io <udid> screenshot --type=png`: a full-resolution PNG `steps/NNN-screenshot-<name>.png` |
| `capture_tree` | `name` | The same rule as `screenshot` | Saves the raw AXe tree as `steps/NNN-capture_tree-<name>.json` |
| `sleep` | `seconds` | Above 0 and at most 60 | Waits |
| `open_url` | `url` | A URL that parses and has a scheme. Deep link or web URL | `simctl openurl <udid> <url>` |
| `launch_app` | `bundle_id`, `arguments`, `restart` | `bundle_id` defaults to the app installed last on this lease. `arguments` are launch arguments passed to the app, at most 8192 bytes together (default `[]`). `restart` kills a running instance first (default true) | `simctl launch [--terminate-running-process] <udid> <bundle id> <arguments…>` |
| `terminate_app` | `bundle_id` | Defaults to the app installed last on this lease | `simctl terminate <udid> <bundle id>` |

### Validation errors

The `<rule text>` of `action <i> (<kind>): <rule text>`:

| Rule text | Cause |
|---|---|
| `tap needs exactly one of id, label or value, or both x and y` | No target, two targets, a selector and a point, or only one of `x` and `y` |
| `tap: element_type and timeout_seconds need a selector, not a point` | `element_type` or `timeout_seconds` with `x` and `y` |
| `tap: count must be 1 or 2` | Another `count` |
| `tap: a double tap cannot also hold` | `count: 2` with `hold_seconds` |
| `tap: hold_seconds must be > 0 and <= 10` | `hold_seconds` out of range |
| `tap: timeout_seconds must be > 0 and <= 30` | `timeout_seconds` out of range. AXe refuses selector waits above 30 s |
| `type: text must be 1-10000 bytes` | Empty or too long |
| `swipe: duration_seconds must be > 0 and <= 10` | Out of range |
| `scroll: until needs exactly one of id or label, and nothing else` | `until` with neither, both, `value`, `contains` or `element_type` |
| `scroll: max_swipes needs until` | `max_swipes` without `until` |
| `scroll: max_swipes must be 1-50` | Out of range |
| `a selector needs one of id, label, value or contains` | A `wait_for`, `assert_visible` or `assert_not_visible` without a criterion |
| `wait_for: timeout_seconds must be > 0 and <= 120` | Out of range |
| `name "<name>" must be 1-64 characters of [A-Za-z0-9_-]` | A bad `screenshot` or `capture_tree` name |
| `sleep: seconds must be > 0 and <= 60` | Out of range |
| `invalid url "<url>": <cause>` | The URL does not parse |
| `url "<url>" has no scheme` | The URL has no scheme |
| `bundle id "<id>" must be [A-Za-z0-9.-]+` | A bad `bundle_id` |
| `launch_app: arguments are too long` | `arguments` above 8192 bytes together |

### Step errors

A step that fails has one of these errors:

| Error | Cause |
|---|---|
| `<what> failed (<code>): <message>` | AXe returned an error, for example `tap failed (elementNotFound): No accessibility element matched --label 'X'.`. `<what>` is `tap`, `type`, `swipe`, `scroll`, `button`, `key` or `describe-ui` |
| `<what> timed out` | AXe took more than `axe.stepTimeoutSeconds` |
| `<what> failed: <output>` | AXe failed without a JSON envelope |
| `<selector> is not on screen after <s>s` | `wait_for` or `assert_visible` timed out, for example `label="Welcome" is not on screen after 10.0s` |
| `<selector> is still on screen after <s>s` | `wait_for` with `gone: true`, or `assert_not_visible` |
| `simctl screenshot exited <n>: <output>` | A `screenshot` step failed |
| `simctl open_url exited <n>: <output>`, `simctl launch_app exited <n>: <output>`, `simctl terminate_app exited <n>: <output>` | A native action failed |
| `no bundle_id given and no app installed on this lease` | `launch_app` or `terminate_app` without `bundle_id`, and no installed app |
| `the run reached evidence.maxRunSeconds` | The run ran out of time during the step |
| `the lease was released` | The lease ended during the step |

`<selector>` lists the given criteria as `id="…" label="…" value="…" contains="…" type="…"`.

A skipped step has one of these errors: `an earlier step failed`, `the run reached evidence.maxRunSeconds` or `the lease was released`.

### Selectors

`wait_for`, `assert_visible`, `assert_not_visible` and `scroll.until` take a selector. `tap` takes the `id`, `label`, `value` and `element_type` fields of a selector, and AXe does the matching.

| Field | Matches |
|---|---|
| `id` | Accessibility identifier (exact): `AXUniqueId` or `AXIdentifier` |
| `label` | Accessibility label (exact): `AXLabel` |
| `value` | Accessibility value (exact): `AXValue` |
| `contains` | Case-insensitive substring of the label or the value: `AXLabel`, `AXValue` or `title`. Not accepted by `tap` |
| `element_type` | Narrow to one element type, e.g. `Button`, `TextField`, `Switch`. Compared without case with `type`, `role` and `role_description`, with or without the `AX` prefix (`Button` matches `AXButton`) |

Rules of `Selector::matches`:

- A node matches when the node itself, not one of its children, meets every given criterion.
- `id`, `label` and `value` compare whole strings, with case.
- An empty string, a missing field and `null` count as no value. A number or a boolean counts as its text.
- Seiji searches every node of the tree, depth first. One match is enough. Several matches are fine.

### File names

`run_actions` names its files `steps/NNN-<kind>[-name|-failure|-tree].<ext>`. `NNN` is the step index from 0, with three digits. `<kind>` is the action kind, for example `wait_for`.

| File | When |
|---|---|
| `steps/NNN-<kind>.png` | After every step while `screenshot_each_step` is true, except a `screenshot` step, which saves only its named PNG |
| `steps/NNN-screenshot-<name>.png` | A `screenshot` step |
| `steps/NNN-capture_tree-<name>.json` | A `capture_tree` step: the raw AXe tree |
| `steps/NNN-<kind>-failure.png` | A failed step, also when `screenshot_each_step` is false |
| `steps/NNN-<kind>-tree.txt` | A failed step: the rendered accessibility tree, as `inspect_screen` shows it |

No screenshot or tree is saved after a step that the lease release cut.

## HTTP API

These routes exist besides `/mcp`. Error bodies of `/v1/apps`, `/v1/runs/…` and `/v1/leases/…` are JSON: `{"error": "<text>"}`. The `401` body is plain text.

| Method and path | Auth | Response |
|---|---|---|
| `GET /healthz` | None | `200`, plain text `ok` |
| `POST /v1/apps` | Bearer token | `200` `{"app_id", "filename", "size"}` |
| `DELETE /v1/apps/{app_id}` | Bearer token | `204`, the build is deleted |
| `GET /v1/runs/{run_id}/files/{*path}` | Bearer token | `200`, one file of the run |
| `GET /v1/runs/{run_id}/evidence.zip` | Bearer token | `200`, the whole run as a zip |
| `GET /v1/runs/{run_id}/report.md` | Bearer token | `200`, the Markdown of `export_evidence` |
| `GET /v1/me` | Bearer token | `200` `{"user", "quota", "is_admin", "server"}` |
| `GET /v1/admin/users` | Bearer token (admin) | `200` `{"users", "capacity", "in_use", "max_builds_per_user", "seats"}` |
| `POST /v1/admin/users` | Bearer token (admin) | `200` `{"user", "token"}`, the new user's token, once |
| `DELETE /v1/admin/users/{name}` | Bearer token (admin) | `200` `{"message"}` |
| `PUT /v1/admin/users/{name}/quota` | Bearer token (admin) | `200` `{"message"}` |
| `POST /v1/admin/users/{name}/disable`, `…/enable` | Bearer token (admin) | `200` `{"message"}` |
| `POST /v1/admin/users/{name}/token` | Bearer token (admin) | `200` `{"user", "token"}`, a new token, once |
| `PUT /v1/admin/users/{id}/limits` | Bearer token (admin) | `200`, updated user entry |
| `GET /v1/admin/usage` | Bearer token (admin) | `200` `{"month", "users", "cost_per_device_hour_usd"}` |
| `GET /v1/admin/nodes` | Bearer token (admin) | `200` `{"nodes"}` |
| `POST /v1/admin/nodes/{node}/drain`, `…/undrain` | Bearer token (admin) | `200` `{"message"}` |
| `GET /v1/admin/models` | Bearer token (admin) | `200` `{"models"}` |
| `PUT /v1/admin/models/{name}`, `DELETE /v1/admin/models/{name}` | Bearer token (admin) | `200` `{"message"}` |
| `GET /v1/admin/leases` | Bearer token (admin) | `200` `{"leases"}`, every active lease with its user |
| `POST /v1/admin/leases/{lease_id}/viewer` | Bearer token (admin) | `200`, a viewer link to any user's lease |
| `GET /v1/admin/viewer` | Bearer token (admin) | `200` `{"settings", "defaults", "webrtc_problem", "trace_bytes", "recording_bytes", "recording_max_bytes"}` |
| `PUT /v1/admin/viewer` | Bearer token (admin) | `200`, the same, after the change |
| `GET /v1/admin/viewer/trace` | Bearer token (admin) | `200`, the last [viewer trace](#the-viewer-trace) as JSON lines |
| `GET /v1/admin/viewer/diag` | Bearer token (admin) | `200` `{"reports"}`, the last [viewer diagnosis](#the-viewer-diagnosis) reports (`?limit=`, 1–500, default 20) |
| `GET /v1/admin/recordings` | Bearer token (admin) | `200` `{"recordings", "bytes", "max_bytes"}`, every [session recording](#session-recordings), newest first |
| `GET /v1/admin/recordings/{id}` | Bearer token (admin) | `200`, one recording's `meta.json` with its summary |
| `GET /v1/admin/recordings/{id}/{file}` | Bearer token (admin) | `200`, one of its files: `video-N.mp4`, `events.jsonl`, `spans.jsonl`, `app.log`, `meta.json` |
| `POST /v1/leases/{lease_id}/viewer` | Bearer token | `200`, a viewer link `{"url", "expires_in", "control", "lease_id"}` |
| `GET /v1/leases/{lease_id}/screenshot.jpg` | Bearer token | `200`, the screen now as JPEG |
| `GET /v1/leases/{lease_id}/forward` | Bearer token | `101`, a WebSocket that carries a tunnel for `seiji forward` |
| `/view/…` | Viewer session cookie | The viewer (see [Viewer routes](#viewer-routes)) |

### `GET /healthz`

Returns `ok` when the HTTP server answers. It checks neither SQLite nor the devices. Use it for a load balancer or the TLS proxy.

```sh
curl -s https://seiji.example.com/healthz
```

### `POST /v1/apps`

Uploads a build or an XCTest bundle. The request body is the raw file, not a multipart form.

| Header | Required | Meaning |
|---|---|---|
| `Authorization` | Yes | `Bearer <token>` |
| `X-Filename` | Yes | The file name, for example `MyApp.zip` or `app-debug.apk`. Its extension decides the format at install time |

| Status | Body | Cause |
|---|---|---|
| `200` | `{"app_id": "a_<12 hex>", "filename": "<sanitized name>", "size": <bytes>}` | The build is stored |
| `400` | `{"error": "X-Filename header is required (e.g. MyApp.zip or app-debug.apk)"}` | No `X-Filename`, or a value with bytes that are not visible ASCII |
| `400` | `{"error": "empty upload"}` | The body is empty |
| `401` | `missing, invalid or disabled bearer token` | See [Authentication](#authentication) |
| `400` | `{"error": "upload failed: <cause>"}` | Reading the body failed, for example because the client broke the connection |
| `413` | `{"error": "upload exceeds maxUploadBytes (<maxUploadBytes> bytes)"}` | The body is larger than `maxUploadBytes` (default 1 GiB). Seiji stops reading at the limit |
| `429` | `{"error": "you already keep <n> builds, the limit is <limit>; they expire <appRetentionHours>h after upload"}` | You already keep as many builds as your build limit (default 10) |
| `500` | `{"error": "<cause>"}` | A file or SQLite write failed |

Seiji checks the header, then the build count, then reads the body. After a `400` or `413` on the body, Seiji deletes the partial file. Nothing is stored.

#### Builds

- Seiji stores the file at `<dataDir>/apps/<user id>/<app_id>/<filename>`. With [`storage`](configuration.md#storage), it uploads it to S3 before it answers and then deletes that copy; the node that runs `install_app` or `run_xctest` downloads it for the install and deletes that copy afterwards. When the upload fails, the upload still succeeds and the build waits on this node until S3 takes it.
- A build belongs to the user who uploaded it. Another user's `app_id` gives `no uploaded app "<app id>"`.
- You can install one build on many leases until it expires. An XCTest bundle is a build too, and `run_xctest` takes its `app_id`.
- The reaper deletes a build `appRetentionHours` (default 72) after it arrived. Upload it again after that. A device that has the app installed keeps it.
- Your **build limit** is the number of builds you can keep at the same time, uploads and `url` downloads together: your quota's `maxBuilds`, or `maxBuildsPerUser` (default 10) when it has none. `budget_status` (`max_builds`) and `GET /v1/me` (`quota.maxBuilds`) show it. Older builds free their place when they expire, or earlier with [`DELETE /v1/apps/{app_id}`](#delete-v1appsapp_id).
- `seiji user remove` deletes the user's builds and runs (`<dataDir>/apps/<user id>` and `<dataDir>/runs/<user id>`). Their objects in S3 stay until the bucket's lifecycle rule deletes them.

**File name sanitizing:** Seiji replaces each character other than `A-Z`, `a-z`, `0-9`, `.`, `-` and `_` with `_`, then removes leading dots. An empty result becomes `app`. `My App.zip` becomes `My_App.zip`. The same rule applies to the last path segment of a `url`.

#### Accepted formats

The upload accepts any file. `install_app` and `run_xctest` check the format.

| Use | File name ends with | Contents | Command |
|---|---|---|---|
| iOS app | `.zip` | A simulator `.app` bundle, at most three directory levels deep, or the contents of one: an `Info.plist` at the top of the archive and no `.app` directory | `ditto -x -k`, then `xcrun simctl install` |
| iOS app | `.tar.gz` or `.tgz` | The same | `tar -xzf`, then `xcrun simctl install` |
| Android app | `.apk` | An APK | `adb install -r -g` (replace an installed app, grant runtime permissions) |
| XCTest bundle | `.zip`, `.tar.gz` or `.tgz` | The `build-for-testing` Products folder, with a `.xctestrun` file at most four levels deep | `xcodebuild test-without-building` (see [`run_xctest`](#run_xctest)) |

If an archive has more than one `.app`, Seiji installs the first one that `find` returns. An archive without a `.app` directory but with an `Info.plist` at its top is installed as one bundle. Expo Go's simulator build (`https://github.com/expo/expo-go-releases/releases/download/Expo-Go-<version>/Expo-Go-<version>.tar.gz`, about 156 MB) has this shape ([apps.md](apps.md#expo-go)). The name check rejects an `.ipa` and an `.aab`. A device build inside a `.zip` fails at `simctl install`.

#### Examples

1. Build a simulator app (example for an Xcode project):

   ```sh
   xcodebuild -scheme MyApp -sdk iphonesimulator -configuration Debug -derivedDataPath build build
   ```

2. Zip the `.app` bundle:

   ```sh
   ditto -c -k --keepParent build/Build/Products/Debug-iphonesimulator/MyApp.app MyApp.zip
   ```

3. Upload it:

   ```sh
   curl -s -H "Authorization: Bearer $SEIJI_TOKEN" -H "X-Filename: MyApp.zip" --data-binary @MyApp.zip https://seiji.example.com/v1/apps
   ```

   ```json
   {"app_id":"a_5e1d0c9b8a72","filename":"MyApp.zip","size":48213377}
   ```

4. Upload an Android build:

   ```sh
   curl -s -H "Authorization: Bearer $SEIJI_TOKEN" -H "X-Filename: app-debug.apk" --data-binary @app/build/outputs/apk/debug/app-debug.apk https://seiji.example.com/v1/apps
   ```

5. Pass the `app_id` to `install_app`.

### `DELETE /v1/apps/{app_id}`

Deletes one of your builds before it expires: its row and `<dataDir>/apps/<user id>/<app_id>/`, or its object in S3. Its place in your build limit is free at once, so the next upload succeeds.

| Header | Required | Meaning |
|---|---|---|
| `Authorization` | Yes | `Bearer <token>` |

| Status | Body | Cause |
|---|---|---|
| `204` | None | The build is deleted |
| `401` | `missing, invalid or disabled bearer token` | See [Authentication](#authentication) |
| `404` | `{"error": "no uploaded app \"<app id>\""}` | You have no build with this id: it never existed, it belongs to another user, it expired, or you deleted it already |
| `500` | `{"error": "<cause>"}` | The SQLite delete failed |

A build in use is no obstacle. `install_app` and `run_xctest` copy the build into the lease dir when they start, and a device that has the app installed keeps it. Only an `install_app` or a `run_xctest` that has not yet opened the build fails, with `no uploaded app "<app id>"` or a copy error.

```sh
curl -s -o /dev/null -w '%{http_code}\n' -X DELETE -H "Authorization: Bearer $SEIJI_TOKEN" https://seiji.example.com/v1/apps/a_5e1d0c9b8a72
```

### `GET /v1/runs/{run_id}/files/{*path}`

Returns one file of a run: `manifest.json`, or a path that the manifest lists. The route checks that the run belongs to the token's user.

| Header | Value |
|---|---|
| `Content-Type` | From the extension: `image/png`, `image/jpeg`, `video/mp4`, `application/json`, `application/xml`, `application/zip`, `application/yaml`, `text/plain; charset=utf-8` (`txt`, `log`, `ips`), else `application/octet-stream` |
| `Content-Disposition` | `attachment; filename="<last path part>"`, except for images, text and JSON, which the browser shows |
| `Cache-Control` | `private, no-store` |
| `X-Content-Type-Options` | `nosniff` |

| Status | Body | Cause |
|---|---|---|
| `200` | The file | The run is yours and lists the path |
| `404` | `{"error": "no run \"<run id>\" for you"}` | The run does not exist, was deleted, or belongs to another user |
| `404` | `{"error": "run <run id> is still running"}` | The run has not ended |
| `404` | `{"error": "the run has no file \"<path>\""}` | The manifest does not list the path, for example `../../seiji.db` |
| `404` | `{"error": "the run has no manifest yet: <cause>"}` | The run has no manifest |
| `500` | `{"error": "opening the file: <cause>"}` | The file could not be opened |
| `500` | `{"error": "the file is missing from storage"}`, or `storage answered <status> ...` | With `storage`: S3 does not have the object, or refused or did not answer |

```sh
curl -s -H "Authorization: Bearer $SEIJI_TOKEN" -o video.mp4 https://seiji.example.com/v1/runs/r_9b2c4e1f0a37/files/video.mp4
```

### `GET /v1/runs/{run_id}/evidence.zip`

Returns the whole run dir, `manifest.json` included, as a zip that `ditto -c -k --keepParent` makes (`zip -r -y` on Linux). The top folder of the zip is the run id. The response has `Content-Type: application/zip` and `Content-Disposition: attachment; filename="<run id>-evidence.zip"`. Seiji builds the zip in `<dataDir>/run/` for every request and deletes it while it streams; a run in S3 is first downloaded into `<dataDir>/run/` and that copy deleted after. A large run costs the same work at each download, so download it once and keep the file.

| Status | Body | Cause |
|---|---|---|
| `200` | The zip | The run is yours |
| `404` | `{"error": "<text>"}` | The `get_run` errors: `no run "<run id>" for you`, `run <run id> is still running`, `the run has no manifest yet: <cause>` |
| `500` | `{"error": "ditto failed: <output>"}` or `{"error": "running ditto: <cause>"}` (`zip` on Linux) | The zip could not be built |

```sh
curl -s -H "Authorization: Bearer $SEIJI_TOKEN" -o evidence.zip https://seiji.example.com/v1/runs/r_9b2c4e1f0a37/evidence.zip
```

To check a download, unzip it and compare each file with the `sha256` of its entry in `<run id>/manifest.json`:

```sh
unzip -q evidence.zip && cd r_9b2c4e1f0a37 && shasum -a 256 video.mp4
```

### `GET /v1/runs/{run_id}/report.md`

Returns the Markdown of [`export_evidence`](#export_evidence) with `Content-Type: text/markdown; charset=utf-8`, `Cache-Control: private, no-store` and `X-Content-Type-Options: nosniff`. The errors are the `404` errors of `evidence.zip`.

### `GET /v1/me`

Returns the user that the token belongs to, its quota, how long builds are kept, whether the user is an admin, and the server's build. `seiji login` and the Tern plugin use it to check a token ([cli.md](cli.md#seiji-login)).

```json
{"user": "alice", "quota": {"monthlyMinutes": 1200, "monthlyUnlimited": false, "maxConcurrent": 2, "maxLeaseMinutes": 60, "idleMinutes": 15, "maxBuilds": 10}, "app_retention_hours": 72, "is_admin": true, "server": {"version": "0.6.0", "commit": "f05d477e95a5d0200598d40e2d87f0576c63f308"}}
```

`quota.maxBuilds` is the user's build limit in effect: its own `maxBuilds`, or `maxBuildsPerUser` when it has none. `app_retention_hours` is `appRetentionHours`. With both, a client that reuses builds can tell how many it may keep and for how long.

`is_admin` is `true` when the user's name is in `adminUsers` ([configuration.md](configuration.md#adminusers)). Clients use it to show or hide the admin UI; the server enforces permission on every admin request.

`server.commit` is the full git commit the server is built from, or `null` for a build outside a git checkout without `SEIJI_COMMIT`. [`seiji update`](cli.md#seiji-update) brings the CLI and the Tern plugin to it.

### `GET /v1/admin/users`

Lists all users with their quotas, current-month usage and active device count. Authenticated admin only.

| Status | Body | Cause |
|---|---|---|
| `200` | `{"users": [...], "capacity": {"ios": N, "android": N}, "in_use": {"ios": N, "android": N}, "max_builds_per_user": N, "seats": N}` | Success |
| `401` | plain text | Missing or invalid token |
| `403` | `{"error": "admin access required"}` | The caller is not in `adminUsers` |

Each entry in `users`:

| Field | Type |
|---|---|
| `id` | integer |
| `name` | string |
| `os_user` | string, the tenant account under `os_user` isolation, else `null` |
| `disabled` | boolean |
| `is_admin` | boolean |
| `monthly_minutes` | integer |
| `monthly_unlimited` | boolean |
| `max_concurrent` | integer |
| `max_lease_minutes` | integer |
| `idle_minutes` | integer |
| `max_builds` | integer, or `null` when the user follows `max_builds_per_user` |
| `used_minutes` | number (this month, rounded to 0.1) |
| `active_devices` | integer |

### `PUT /v1/admin/users/{id}/limits`

Updates a user's admin-editable limits. Authenticated admin only. The request body has three required fields and the optional `max_builds`:

```json
{"monthly_minutes": 9600, "monthly_unlimited": true, "max_concurrent": 2, "max_builds": 50}
```

Unknown fields are rejected. `monthly_minutes` must be ≥ 0, `max_concurrent` must be ≥ 1, `max_builds` must be ≥ 1 or `null`. A `max_builds` that is `null` or left out removes the user's own build limit, so the user follows `maxBuildsPerUser` again. Admission reads the limits in its own store request, so an `acquire_device` that starts after the update sees the new limits.

| Status | Body | Cause |
|---|---|---|
| `200` | Updated user entry (same shape as `users[]` above) | Success |
| `400` | `{"error": "..."}` | Missing field, bad type, unknown field, or out-of-range value |
| `401` | plain text | Missing or invalid token |
| `403` | `{"error": "admin access required"}` | The caller is not in `adminUsers` |
| `404` | `{"error": "user not found"}` | No user with that id |

Lowering `max_concurrent` blocks new acquisitions but does not evict already-held devices. Reducing `monthly_minutes` can end leases on the next reaper pass. Lowering `max_builds` blocks new uploads but does not delete kept builds. The response carries the updated `used_minutes` and `active_devices`.

### The admin API of the CLI

These routes do what `seiji user …`, `seiji usage` and `seiji cluster nodes|drain|undrain|models|token|approve|remove|update|backup` do on the store's host; the CLI calls them with `--remote` ([cli.md](cli.md#remote-mode)). They run the same code, so the checks and the messages are the same. Each needs a bearer token of a user in `adminUsers`. Users are named in the path by name (`[a-z0-9-]`), not by id as in `PUT /v1/admin/users/{id}/limits`. Bodies are JSON, and an unknown field is an error. A change answers `200` `{"message": "<what the CLI prints>"}`. Every route can answer:

| Status | Body | Cause |
|---|---|---|
| `400` | `{"error": "..."}` | A body that is not valid JSON of the route, or a value the command refuses (a bad name, a quota below its minimum, a bad month, a model without its fields) |
| `401` | plain text | Missing, invalid or disabled token |
| `403` | `{"error": "admin access required"}` | The caller is not in `adminUsers`. The route changes nothing |
| `404` | `{"error": "no user \"<name>\""}`, ``{"error": "no node \"<node>\"; see `seiji cluster nodes`"}``, `{"error": "no model \"<name>\" in the catalog"}`, ``{"error": "no join token \"<id>\"; see `seiji cluster token list`"}`` or ``{"error": "no rollout of \"<version>\"; see `seiji cluster update status`"}`` | No such user, node, model, join token, rollout or rollout change |
| `409` | `{"error": "..."}` | The store refuses: all seats are taken, the name is in use, the user holds devices, the tenant account of `os_user` isolation is missing, the node is not in the state the change needs, a node to remove holds leases or is the last Raft voter, the answering node does not enroll nodes or has no `storage` section for a backup, or the rollout is not in the state the change needs |
| `500` | `{"error": "..."}` | The store failed |

#### `POST /v1/admin/users`

Adds a user, as [`seiji user add`](cli.md#seiji-user). The body is `{"name": "carol", "quota": {...}}`; `quota` is optional and has the fields of [`PUT …/quota`](#put-v1adminusersnamequota). Each field left out takes its value from `defaultQuota`. The answer is `{"user": "carol", "token": "sj_…"}` with `Cache-Control: no-store`. This is the only time the token is shown: the server keeps its SHA-256 only, and no later answer carries it.

#### `DELETE /v1/admin/users/{name}`

Removes a user, its usage history, its builds and its runs, as `seiji user remove`. `409` while the user holds a device: disable the user first and wait for the reaper to release them. A tenant account is left in place.

#### `PUT /v1/admin/users/{name}/quota`

Changes a user's quota, as `seiji user set`. Each field is optional; a field left out keeps its value:

```json
{"monthly_minutes": 600, "monthly_unlimited": false, "max_concurrent": 2, "max_lease_minutes": 60, "idle_minutes": 15, "max_builds": 10}
```

`max_builds: null` makes the user follow `maxBuildsPerUser` (`--max-builds default`). The quota after the change must be valid: `monthly_minutes` ≥ 0, the others ≥ 1.

#### `POST /v1/admin/users/{name}/disable` and `…/enable`

`disable` blocks new devices and the user's token gets `401`; the reaper releases the devices the user holds within 15 s. `enable` undoes it.

#### `POST /v1/admin/users/{name}/token`

Gives the user a new token, as `seiji user rotate-token`; the old one stops working at once. No body. The answer is `{"user": "<name>", "token": "sj_…"}` with `Cache-Control: no-store`, shown once like the token of `POST /v1/admin/users`.

#### `GET /v1/admin/usage`

Device-minutes per user for a month, as `seiji usage`. `?month=YYYY-MM` (UTC) picks the month; the current one by default.

```json
{"month": "2026-12", "cost_per_device_hour_usd": 1.5, "users": [{"user": "alice", "used_seconds": 5400, "leases": 3, "monthly_minutes": 1200, "monthly_unlimited": false}]}
```

`cost_per_device_hour_usd` is `costPerDeviceHourUsd`, or `null`.

#### `GET /v1/admin/nodes`

The nodes, as `seiji cluster nodes`:

```json
{"nodes": [{"id": "mac-a", "role": "device", "state": "active", "commit": "f05d477e…", "heartbeat_age": 2, "platforms": {"ios": {"capacity": 2, "in_use": 1, "models": ["iphone-16"]}}}]}
```

`heartbeat_age` is in seconds. `platforms` has the platforms the node runs, with the catalog models its host offers.

#### `POST /v1/admin/nodes/{node}/drain` and `…/undrain`

`drain` sets the node to `draining`: it takes no new leases, and its leases run to their end. `undrain` sets it back to `active`. No body. A `pending` or `removed` node answers `409`.

#### `POST /v1/admin/nodes/{node}/approve`

Sets a `pending` node to `active`, as [`seiji cluster approve`](cli.md#seiji-cluster-approve). No body. Any other state answers `409` `node <node> is <state>, not pending`.

#### `DELETE /v1/admin/nodes/{node}`

Removes a node, as [`seiji cluster remove`](cli.md#seiji-cluster-remove): refuses the store's last Raft voter (`409`); drains a node that holds leases and answers `409`; else sets it `removed`, puts every certificate issued to it on the deny list and, with rqlite, takes it out of the Raft cluster. No body.

#### `POST /v1/admin/join-tokens`

Makes a join token, as [`seiji cluster token create`](cli.md#seiji-cluster-token). Every field is optional:

```json
{"role": "device", "voter": true, "labels": {"site": "lab"}, "ttl_seconds": 3600, "uses": 1, "approval_required": false}
```

`role` is `device` or `control`; `voter: false` makes the node a read-only Raft replica; `ttl_seconds` is 60 to 2592000 (30 days); `uses` is 1 to 100. An empty body takes the defaults above. The answer, with `Cache-Control: no-store`, is the token's row, the token and the join command:

```json
{"id": "3f9c0a1b2c4d", "role": "device", "voter": true, "labels": {"site": "lab"}, "uses_left": 1, "expires_at": 1797000000, "expired": false, "approval_required": false, "created_by": "alice", "created_at": 1796996400, "token": "sjn_3f9c0a1b2c4d_…", "command": "sudo seiji node join https://control-1.example.internal:4782 --control control-1 --ca sha256:… --token -"}
```

This is the only time the token is shown: the store keeps only the SHA-256 of its secret. The command does not hold it: `seiji node join --token -` reads it from stdin. A node without `cluster.enrollment` answers `409`.

#### `GET /v1/admin/join-tokens` and `DELETE /v1/admin/join-tokens/{id}`

`GET` lists every join token as `{"tokens": [...]}`, each with the fields of the answer above but no `token` and no `command`. `DELETE` revokes one by its id: no host joins with it any more; nodes that joined with it stay.

#### `GET /v1/admin/models`

The model catalog, as `seiji cluster models`: `{"models": [{"name": "iphone-16", "platform": "ios", "device_type": "…", "runtime": "…"}, {"name": "pixel-8", "platform": "android", "avd": "Pixel_8"}]}`.

#### `PUT /v1/admin/models/{name}` and `DELETE /v1/admin/models/{name}`

`PUT` adds the model or replaces the one of that name, as `seiji cluster models set`. The body is `{"platform": "ios", "device_type": "…", "runtime": "…"}` or `{"platform": "android", "avd": "…"}`. Model names have 1 to 64 characters of `[a-z0-9._-]`. `DELETE` removes it; its leases run to their end.

#### `GET /v1/admin/rollouts`

Every [rollout](concepts.md#rollouts), the newest first, as `seiji cluster update status`:

```json
{"rollouts": [{"version": "1.8.0", "commit": "0a1b2c3d…", "state": "running", "order": ["mac-a", "mac-b", "linux-a"], "canaries": 1, "soak_seconds": 1800, "drain_seconds": 3600, "health_seconds": 300, "position": 1, "current": "mac-b", "asked_at": 1797000120, "restart_at": null, "healthy_at": null, "created_at": 1796990000, "since": 1797000000, "reason": null}]}
```

`state` is `waiting_approval`, `running`, `paused`, `done` or `aborted`. `order` lists the node ids, the first `canaries` of them canaries. `position` is the index in `order` of the node whose turn is now or next; `current` is the node that holds the turn, or `null`. `asked_at`, `restart_at` and `healthy_at` are when the updater of the node in turn (or next) last asked, when the node was last told it may restart, and when it came back healthy on the release's commit. `since` is when the state or the turn last changed. Times are Unix seconds. `soak_seconds`, `drain_seconds` and `health_seconds` come from the `cluster.updates` of the node that started the rollout ([configuration.md](configuration.md#cluster)).

#### `POST /v1/admin/rollouts/{version}/{change}`

`{change}` is `approve`, `pause`, `resume` or `abort`, as [`seiji cluster update`](cli.md#seiji-cluster-update). No body. A rollout in another state answers `409` `the rollout of <version> is <state>; <change> takes a rollout that is <states>`; another `{change}` answers `404`.

#### `GET /v1/admin/backups` and `POST /v1/admin/backups`

`GET` lists the backups of the store, the newest first, as [`seiji cluster backup list`](cli.md#seiji-cluster-backup):

```json
{"backups": [{"key": "seiji/backups/2026/12/15/09-mac-a.sqlite.gz", "node": "mac-a", "state": "done", "claimed_at": 1797238837, "size": 48211, "sha256": "3b7e…", "error": null}], "keep_days": 30}
```

`state` is `done`, `failed`, `taking` or `unfinished`; `size` and `sha256` are those of the compressed file, `null` until it is uploaded; `keep_days` is the answering node's `backup.keepDays`. `POST` makes the answering node claim a backup at once, as `seiji cluster backup now`, and answers `202` with its key and the node's id, `{"key": "seiji/backups/2026/12/15/093012-mac-a-0f3a9c1e.sqlite.gz", "node": "mac-a"}`, before it writes and uploads it on a task of its own: no client timeout or dropped connection stops the upload. `GET` then shows it `taking`, then `done` or `failed` with its error. No body. A node without `storage` answers `409`. No route downloads or restores a backup ([`seiji cluster restore`](cli.md#seiji-cluster-restore) runs on a host).

### `GET /v1/admin/leases`

Lists every active lease (booting or ready) of every user. Authenticated admin only.

| Status | Body | Cause |
|---|---|---|
| `200` | `{"leases": [...]}` | Success |
| `401` | plain text | Missing or invalid token |
| `403` | `{"error": "admin access required"}` | The caller is not in `adminUsers` |

Each entry has the fields of `active_leases` in [`budget_status`](#budget_status) (`lease_id`, `platform`, `model`, `device_id`, `status`, `started_at`, `ends_at_latest`, `idle_release_minutes`, `node`), plus `user_id` and `user`, the lease's owner.

### `POST /v1/admin/leases/{lease_id}/viewer`

Returns a viewer link to any user's ready iOS lease. Authenticated admin only. The body is optional: `{"control": <bool>}`. Here `control` defaults to `false`, so the link only watches; with `true` the admin drives the device as its user. An unknown field is an error. The response has `Cache-Control: no-store` and the same shape as [`POST /v1/leases/{lease_id}/viewer`](#post-v1leaseslease_idviewer).

The viewer session acts as the lease's owner: the page shows the owner's name, and input runs as the owner's account. It also ends when the admin is disabled or removed. Seiji logs each link with the admin, the user, the lease and `control`. In a cluster, the receiving node checks `adminUsers`, then the lease's home node checks again and makes the link on its own `publicUrl`.

| Status | Body | Cause |
|---|---|---|
| `200` | `{"url": "/view/open/<ticket>", "expires_in": 60, "control": false, "lease_id": "<lease id>"}` | The link |
| `400` | `{"error": "invalid body: <cause>"}` | The body is not `{"control": <bool>}` |
| `401` | plain text | Missing or invalid token |
| `403` | `{"error": "admin access required"}` | The caller is not in `adminUsers` |
| `404` | `{"error": "<text>"}` | No active lease with that id, the lease is still booting, its user is disabled or removed, or `the screen viewer supports iOS simulators only for now` |

```sh
curl -s -X POST -H "Authorization: Bearer $SEIJI_TOKEN" https://seiji.example.com/v1/admin/leases/l_3f9c2a7b1e04/viewer
```

### `GET /v1/admin/viewer`, `PUT /v1/admin/viewer`

The viewer settings an admin can change while Seiji runs, to try them without a restart. Authenticated admin only. A change applies at once to new gestures and to viewer pages opened after it; a page already on WebRTC stays on it. It lasts until Seiji restarts, which goes back to `seiji.json`. Seiji logs each change with the admin and the new values.

| Setting | `seiji.json` | Meaning |
|---|---|---|
| `pace_max_ms` | `viewer.paceMaxMs` | The longest a touch move or lift waits to keep a gesture's spacing ([Gesture timing](#gesture-timing)), 0–1000. `0` sends every point at once |
| `webrtc` | `viewer.webrtc.enabled` | Pages may use WebRTC ([WebRTC](#webrtc)). Turning it on needs `viewer.webrtc.ports` and an address (`candidates`, or a specific `bind`) |
| `trace` | (always off at start) | The [viewer trace](#the-viewer-trace). Turning it on starts a new trace in place of the last one |
| `record` | `viewer.recording.enabled` | [Session recordings](#session-recordings). Every watched lease starts or stops recording within a second |
| `fps` | `viewer.fps` | The frame rate of every stream, 1–60. A running stream changes at once, at its bitrate then; a preset a page picks afterwards keeps it |

`GET` returns `{"settings": {"pace_max_ms", "webrtc", "trace", "record", "fps"}, "defaults": {…the same keys}, "webrtc_problem", "trace_bytes", "recording_bytes", "recording_max_bytes"}`. `defaults` is what `seiji.json` sets; `webrtc_problem` is why WebRTC cannot be turned on, or `null`; `trace_bytes` is the size of the last trace, or `null` before the first; `recording_bytes` is what all recordings take, out of `recording_max_bytes` (`viewer.recording.maxBytes`). `PUT` takes `{"pace_max_ms"?, "webrtc"?, "trace"?, "record"?, "fps"?}` and returns the same as `GET`.

| Status | Body | Cause |
|---|---|---|
| `200` | `{"settings", "defaults", "webrtc_problem", "trace_bytes"}` | The settings now |
| `400` | `{"error": "<text>"}` | An unknown field, `pace_max_ms` above 1000, `fps` outside 1–60, or `WebRTC cannot be turned on: <problem>` |
| `401` | plain text | Missing or invalid token |
| `403` | `{"error": "admin access required"}` | The caller is not in `adminUsers` |
| `500` | `{"error": "cannot start the viewer trace: <cause>"}` | Seiji cannot write `<dataDir>/viewer-trace.jsonl`; nothing changed |

```sh
curl -s -X PUT -H "Authorization: Bearer $SEIJI_TOKEN" -H "Content-Type: application/json" \
  -d '{"pace_max_ms": 40, "webrtc": false}' https://seiji.example.com/v1/admin/viewer
```

### `GET /v1/admin/viewer/trace`

Returns the last [viewer trace](#the-viewer-trace), `Content-Type: application/x-ndjson`, `Cache-Control: no-store`. Authenticated admin only. It can be read while the trace runs. `404` `{"error": "no viewer trace yet: …"}` before the first trace; `403` for a caller not in `adminUsers`.

```sh
curl -fo viewer-trace.jsonl -H "Authorization: Bearer $SEIJI_TOKEN" https://seiji.example.com/v1/admin/viewer/trace
```

### `GET /v1/admin/recordings`, `GET /v1/admin/recordings/{id}`, `GET /v1/admin/recordings/{id}/{file}`

The [session recordings](#session-recordings). Authenticated admin only; others get `403`.

- `GET /v1/admin/recordings` returns `{"recordings": [<meta.json>, …], "bytes", "max_bytes"}`, newest first. A recording that still runs shows its summary so far, with `ended_ms` `null`.
- `GET /v1/admin/recordings/{id}` returns one `meta.json`; `404` for an unknown id.
- `GET /v1/admin/recordings/{id}/{file}` returns one file as an attachment, with `Cache-Control: no-store`: `video-N.mp4` (`video/mp4`), `events.jsonl` and `spans.jsonl` (`application/x-ndjson`), `meta.json`, `app.log`. Any other name, or a file the recording does not have, is `404`.

```sh
curl -fsS -H "Authorization: Bearer $SEIJI_TOKEN" https://seiji.example.com/v1/admin/recordings | jq '.recordings[0].summary.slowest_inputs[:3]'
curl -fo video-1.mp4 -H "Authorization: Bearer $SEIJI_TOKEN" https://seiji.example.com/v1/admin/recordings/rec_5d1c0a7e9b42/video-1.mp4
```

### `POST /v1/leases/{lease_id}/viewer`

Returns a viewer link to one of your leases, like [`share_screen`](#share_screen). The body is optional: `{"control": <bool>}`. Here `control` defaults to `true`, so the link may drive the device. An unknown field is an error. The response has `Cache-Control: no-store`.

| Status | Body | Cause |
|---|---|---|
| `200` | `{"url": "/view/open/<ticket>", "expires_in": 60, "control": true, "lease_id": "<lease id>"}` | The link. `url` is absolute on the home node's `publicUrl` (`cluster.publicUrl`, else `listen.publicUrl`) when one is set |
| `400` | `{"error": "invalid body: <cause>"}` | The body is not `{"control": <bool>}` |
| `404` | `{"error": "<text>"}` | The [lease errors](#lease-errors) (the lease is not yours, has ended or is still booting), or `the screen viewer supports iOS simulators only for now` |

```sh
curl -s -X POST -H "Authorization: Bearer $SEIJI_TOKEN" -d '{"control": false}' https://seiji.example.com/v1/leases/l_3f9c2a7b1e04/viewer
```

### `GET /v1/leases/{lease_id}/screenshot.jpg`

Returns the screen now as a JPEG, the same image as [`take_screenshot`](#take_screenshot), with `Content-Type: image/jpeg` and `Cache-Control: no-store`. It runs on the lease like `take_screenshot`, on its home node in a cluster, so it waits for the operation in progress and restarts the idle timer. Every error, the lease errors and a failed capture included, is `404` `{"error": "<text>"}`.

```sh
curl -s -H "Authorization: Bearer $SEIJI_TOKEN" -o screen.jpg https://seiji.example.com/v1/leases/l_3f9c2a7b1e04/screenshot.jpg
```

### `GET /v1/leases/{lease_id}/forward`

The server end of [`seiji forward`](cli.md#seiji-forward): a tunnel from a port on the lease's host to a port on the client's machine. The request is a WebSocket upgrade with the bearer token. A TLS proxy in front must pass WebSocket upgrades. [apps.md](apps.md#how-the-tunnel-works) shows the flow, and [security.md](security.md#tunnels-seiji-forward) what the tunnel can reach.

Seiji checks these before the upgrade:

| Status | Body | Cause |
|---|---|---|
| `101` | The WebSocket | The tunnel is open |
| `307` | `Location: <home node publicUrl>/v1/leases/<lease id>/forward`, `Seiji-Home-Node: <node id>` | In a cluster, the lease runs on another node. The tunnel opens on that node's own hostname. `seiji forward` follows only a `307` or `308` with `Seiji-Home-Node`, at most 3 times, never from `wss` to `ws`, and to another host only over https; it answers any other redirect (an auth proxy's `302`, for example) with `the server refused the tunnel (<status>): ...` and never sends the token there |
| `401` | `missing, invalid or disabled bearer token` | See [Authentication](#authentication) |
| `403` | `{"error": "forwarding is off on this server"}` | `forward.enabled` is `false` ([configuration.md](configuration.md#forward)) |
| `404` | `{"error": "<text>"}` | The [lease errors](#lease-errors): the lease is not yours, has ended or is still booting. Also `lease <lease id> is ending`, and in a cluster `lease <lease id> runs on node <node>, which has no publicUrl of its own (cluster.publicUrl)` |
| `429` | `{"error": "this lease already has <maxPerLease> tunnels open"}` | The lease already has `forward.maxPerLease` tunnels open (default 4) |
| `500` | `{"error": "binding a loopback port: <cause>"}` | No port could be bound |

After the upgrade, Seiji listens on a new port on `127.0.0.1` that the OS picks. Its first message is a text message, the hello:

```json
{"lease_id": "l_4cfb333bdd6b", "platform": "ios", "port": 52314, "device_address": "127.0.0.1:52314"}
```

`device_address` is where the device reaches the port: `127.0.0.1:<port>` on an iOS simulator, which shares the host's network, and `10.0.2.2:<port>` on an Android emulator, whose alias for the host's loopback is `10.0.2.2`.

Every TCP connection to the port is carried over the WebSocket in binary messages (frames):

| Bytes | Field |
|---|---|
| 1 | Kind: `1` OPEN (server to client: a new connection), `2` DATA (either way: bytes of the connection), `3` CLOSE (either way: that side stopped sending) |
| 4 | Connection id, a big-endian `u32`, chosen by the server |
| Rest | Payload: the bytes for DATA, empty for OPEN and CLOSE |

A DATA frame carries at most 64 KiB. Both sides queue at most 64 frames, so a slow side slows the tunnel. When the client cannot connect to its local port, it sends CLOSE for that id, and the device sees its connection close.

The tunnel ends when the client closes the WebSocket, the WebSocket breaks, the lease ends, or the server stops. Then the port closes. While it is open, the lease's idle timer restarts every 60 s. The tunnel takes no operation lock, so it runs beside tool calls and runs.

## Viewer routes

The viewer shows a lease's screen live in a browser or in Tern, and can send input to it. It works on iOS simulators only. [tern.md](tern.md) covers its use. [security.md](security.md#the-viewer) covers the ticket, the cookie and every check. [configuration.md](configuration.md#viewer) covers the frame rate, scale, bitrate and limits.

These routes take no bearer token. `GET /view/open/{ticket}` trades a ticket (single use, 60 s) for a viewer session: it answers `303` to `/view/s/{sid}/` and sets the `seiji_view` cookie, scoped to `/view/s/<sid>`. Every other route needs that cookie.

| Method and path | Response |
|---|---|
| `GET /view/open/{ticket}` | `303` to the page with the session cookie. A used or expired ticket gets a `401` HTML page |
| `GET /view/s/{sid}/` | The viewer page |
| `GET /view/assets/viewer.js`, `GET /view/assets/viewer.css` | The page's script and style, embedded in the binary |
| `GET /view/assets/diag.js`, `GET /view/assets/probe.html` | The [viewer diagnosis](#the-viewer-diagnosis): its script, and the probe page it opens on the device. No session: neither holds data |
| `GET /view/s/{sid}/info` | JSON: `lease_id`, `user`, `model`, `device_type`, `runtime`, `udid`, `started_at`, `ends_at_latest`, `control`, `busy` (a run holds the device), `viewers`, `app`, `preset`, `stream_opts` (`fps`, `scale`, `bitrate`), `server_time_ms`, `webrtc` (`viewer.webrtc.enabled`) |
| `GET /view/s/{sid}/stats` | JSON: `stream` (`started_at_ms`, `fps`, `kbps`, `mean_frame_bytes`, `total_frames`, `total_bytes`, `viewers`, `last_frame_at_ms`), `preset`, `opts` (`fps`, `scale`, `bitrate` now) |
| `GET /view/s/{sid}/ws` | The WebSocket of the page: the stream out, the input in (below). The `Origin` header, when present, must name this host |
| `GET /view/s/{sid}/screenshot.jpg` | A JPEG download of the screen |

Errors are JSON, `{"error": {"code": "<code>", "message": "<text>"}}`. On the WebSocket they are text messages `{"t": "error", "code", "message"}`, with the `id` of the input they answer when it has one:

| Status | `code` | Cause |
|---|---|---|
| `401` | `expired` | No session, a wrong cookie, an expired session, or a disabled or removed user. Open a new link |
| `410` | `gone` | The lease was released, or is booting or being released |
| `409` | `busy` | Input while a run or another viewer's gesture holds the device. Input waits up to 1 s for the lease's operation lock |
| `403` | `view_only` | Input or a preset change in a view-only session |
| `403` | `cross_origin` | A WebSocket from a page on another site |
| `429` | `full` | The lease already has `viewer.maxViewersPerLease` streams |
| `400` | `bad_request` | A bad message, coordinates outside 0–1, or text outside 1–10 000 bytes |

The WebSocket closes with code `4401` when the session expires or its user (or the admin who opened it) is disabled or removed, and `4410` when the lease ends. The reason is the message above. Seiji checks the session again every 2 s.

### The stream

Seiji runs one [`seiji-sim`](configuration.md#viewer) helper for each watched lease, as the user's account. It reads the simulator's framebuffer, encodes it as H.264 with VideoToolbox and keeps one HID connection open for input. The stream has no B-frames, one reference frame and two temporal layers: every other frame is one that nothing refers to (`nal_ref_idc` 0), so a viewer can skip it and decode on. One reference frame keeps WebKit's decoder short: it holds frames before it outputs one, 7 (120 ms at 60 fps) with the 6 references that long-term references needed, 2 (37 ms) now, measured with the [viewer diagnosis](#the-viewer-diagnosis). A keyframe comes only when a viewer asks for one (it joins, falls behind, or its decoder fails), never on a timer, and at most one keyframe is in the encoder at a time: on a slow link each keyframe is a burst 2–4 times a delta frame. At a low bitrate the encoder skips frames; a skipped frame needs no keyframe after it, so the stream stays a stream of small frames. When the screen goes still, the helper encodes the last picture as many more times as WebKit's decoder holds frames, one more than the session's reference frames (2 with one, 3 with two, 7 with the encoder's own choice), and again for each of these the encoder skips, up to twice as many more. These are small frames with nothing changed, so a decoder that holds frames shows the last picture at once; then the helper sends nothing until the next change. Without them, Safari and Tern did not show the last picture of a still screen. The helper starts with the first viewer and stops when the last one leaves or the lease ends. If it exits while someone watches, Seiji starts it again after 1 s. Seiji touches the lease when the stream starts, every 60 s while it runs and when the last viewer leaves, so a watched device is not released as idle, however short each look. Every 30 s, Seiji logs a structured line with the stream's fps, kbit/s, bitrate and viewer count.

Not every Mac's encoder takes one reference frame: one production host made every frame a keyframe with it (about 25 KB each, where a delta frame is 4–6 KB), and its rate control then skipped half of them. The helper watches for that: after 10 keyframes in a row that nobody asked for, it starts a new session with 2 reference frames, then with the encoder's own choice, and reports it as a status error, which the daemon logs as `seiji-sim: the encoder made only keyframes with 1 reference frames; trying 2`. Each session writes `seiji-sim: encoder session N: <size> fps=… bitrate=… references=… encoder=<id>` to stderr, which the [viewer trace](#the-viewer-trace) keeps while it is on.

The server sends:

- A text message `{"t": "format", "codec": "avc1.PPCCLL", "width", "height", "description": "<base64 avcC>"}` before the first frame and after a size change: the arguments of WebCodecs `VideoDecoder.configure`.
- One binary message for each frame: 1 byte of flags (bit 0: keyframe; bit 1: a repeat of the picture before, which the page shows but takes as the answer to no input), the frame number (4 bytes, big-endian), then three times in Unix microseconds (8 bytes each, big-endian): the capture, the encoder's output (the capture again from a helper older than this version) and the daemon reading the frame, then the sample in AVCC form (a 4-byte length before each NAL unit). The sample starts at byte 29.
- `{"t": "pong", "at", "server_ms"}` for each ping, `{"t": "preset", "preset", "opts"}` after a preset change, `{"t": "done", "id", "via"}` after a text input, `{"t": "rtc_answer", "sdp"}` after a WebRTC offer, `{"t": "applied", "ts", "read_us", "sent_us"}` after a finger down or up, key or button with `ts`, and every 5 s `{"t": "server_stats", "server", "input", "lock", "pace", "text"}` (see [Where the time goes](#where-the-time-goes)).

The page acknowledges each frame with `{"t": "ack", "seq": <frame number>}` once it has shown it (a frame it skips, once it skipped it), so a slow decoder holds the stream back like a slow link. A decoder that holds frames shows each one only when more come; the page measures how many (`{"t": "decoder", "hold": n}`, after 30 frames out, and again on each new socket), and Seiji judges its lag from the frame that many after the oldest unacknowledged one. Until a page has measured it, Seiji takes its decoder to hold 8, as many as WebKit's holds at most: judged by none, a page whose first frames sit in its decoder looked congested, got no more, and never showed a picture. A viewer whose such frame is older than its lowest round trip of the last 10 s plus 100 ms (or 30 frames past the hold are in flight) is behind: Seiji skips the frames nothing refers to for it, half of them, and needs no keyframe for that. Past plus 200 ms (or 60 frames) it is congested: Seiji sends it no more frames until it caught up with all but the frames its decoder holds, then resumes it at a keyframe. (Seiji used to resume at a refresh frame made from a long-term reference. With the page's acknowledgements delayed, the diagnosis showed about 150 damaged frames after each one in Chrome and over a thousand in WebKit, and none with keyframes.) So a slow link shows a recent picture at a lower frame rate first, and with gaps if that is not enough, never with a growing delay. A joining viewer gets the current format and a keyframe at once; a viewer that fell behind the shared buffer gets the current format again if it missed one. The page holds the frames that arrive while its decoder is being set up and decodes them after, so a stream starts without a second keyframe; a decoder with up to 16 frames waiting catches up rather than drops them. Seiji reads the page apart from writing to it: input reaches the device while a frame is still on its way down a slow link. When one write to the page stalls for 5 s, Seiji closes the session. Once a session ends, or the page closes its socket, input still queued for it is dropped.

A congested viewer also lowers the shared bitrate to 70 %, at most every 2 s and never below 20 % of the preset. After 4 s without congestion the bitrate grows 15 % every 2 s, back to the preset.

### WebRTC

With `viewer.webrtc.enabled` (`info.webrtc` is `true`), the page can take the stream and send its input over WebRTC ([configuration.md](configuration.md#webrtc)):

1. The page sends `{"t": "rtc_offer", "sdp"}` on its WebSocket: one `recvonly` video transceiver and a data channel labeled `input`. Seiji answers `{"t": "rtc_answer", "sdp"}`, or an `error` with `code` `rtc_unavailable` when WebRTC is off or every port is in use. A new offer replaces the session's old WebRTC session.
2. The page connects over UDP to the answer's candidates. Seiji sends the shared stream as H.264 (Annex B, the SPS and PPS before each keyframe), with the capture time as RTP time at 90 kHz and a playout delay of 0. Frames start at a keyframe, and a lost one gets a keyframe on the browser's request (PLI or FIR).
3. Once it plays the WebRTC video, the page sends `{"t": "video_via", "via": "rtc"}` on the WebSocket, and Seiji stops sending it frames there. `{"t": "video_via", "via": "ws"}` brings them back, starting at a keyframe.
4. On the `input` channel, the page sends the same input messages as on the WebSocket (`touch`, `key`, `button`, `type`, `paste`, `paste_and_type`) and `ping`, answered on the channel with `pong`. They join the WebSocket's input queue; their replies (`done`, errors) come on the WebSocket. Anything else gets `bad_request`.

The bandwidth estimate (transport-wide congestion control) replaces the acknowledgments: the shared stream stays under 85 % of the lowest estimate among the lease's WebRTC viewers (never below 150 kbit/s). It follows a falling estimate at once and a rising one at most every second, so the sender's pacer, which holds back whatever goes above the estimate (up to 2 s of it), stays nearly empty. The estimator probes up to the preset's bitrate. A WebRTC session ends with its WebSocket, when its peer disconnects, or 15 s after the answer if the page never connects.

The page uses WebRTC when `info.webrtc` is `true` and the browser has `RTCPeerConnection` and `requestVideoFrameCallback`. It falls back to the WebSocket stream when WebRTC does not play within 10 s or the connection fails, and tries again on its next WebSocket. A gesture keeps the path its `down` took.

### Quality presets

A controller can pick a quality preset from the toolbar: `{"t": "preset", "name": "smooth" | "balanced" | "sharp"}`. Presets apply to the shared stream (all viewers see the change) without restarting it.

| Preset | `fps` | `scale` | `bitrate` |
|---|---|---|---|
| `smooth` | `viewer.fps` | `viewer.scale`, at most 0.35 | half of `viewer.bitrateKbps` |
| `balanced` | `viewer.fps` | `viewer.scale` | `viewer.bitrateKbps` |
| `sharp` | `viewer.fps` | `viewer.scale`, at least 0.8 | twice `viewer.bitrateKbps`, at most 20 Mbit/s |

### Input

The page sends text messages, each a JSON object with `t`. Points are fractions (0 to 1) of the picture, top left at (0, 0). Touches, keys and buttons go through the helper's HID connection, one message at a time and in order; text goes through AXe.

| `t` | Fields | Effect |
|---|---|---|
| `touch` | `phase` (`down`, `move`, `up`), `x`, `y`, `edge` (optional on `down`: `top`, `bottom`, `left`, `right`), `ts` (optional) | A finger. `down` takes the lease's operation lock and holds it until `up`, so a run cannot interleave with the gesture. A finger left down 10 s without a move, or when the page goes away, is lifted. `edge` marks a system gesture from that screen edge (the home indicator, Notification Centre). `ts` is when the page saw the point, in milliseconds on the page's clock (`performance.now()`); see [Gesture timing](#gesture-timing) |
| `key` | `usage` (HID page 7), `mods` (optional, up to 4 of 224–231), `ts` (optional) | Presses the key with the modifiers held. `ts` as on `touch` |
| `button` | `name` (`home`, `lock`), `ts` (optional) | A hardware button. `ts` as on `touch` |
| `type` | `id`, `text` (1–10 000 bytes) | Types the text through `axe type --stdin`, from a scratch file in `<dataDir>/run/` that Seiji deletes after the input (US keyboard characters only). Answers `done` |
| `paste` | `id`, `text` (1–10 000 bytes) | Puts the text on the simulator clipboard (`axe clipboard copy`) and presses Cmd+V, so accents and emoji go through. If the clipboard cannot be set, types the text instead. Answers `done` with `via`: `pasted` or `typed` |
| `paste_and_type` | `id`, `text` (1–10 000 bytes) | Types the text (same as `type`), for fields that refuse paste |
| `preset` | `name` | See [Quality presets](#quality-presets) |
| `ack` | `seq` | The last frame shown (or skipped) |
| `keyframe` | | The page dropped frames (its decoder fell behind or was reset): start over at a keyframe. Also allowed in a view-only session |
| `ping` | `at` | Echoed back in a `pong`. The page sends one every second, on the WebRTC `input` channel when it is open |
| `decoder` | `hold` | How many later frames the page's decoder needs before it outputs one. The page counts the fewest still in the decoder at an output, over the last 30, and says one more than that when it is not 0: Chrome's needs none, WebKit's 1 or 2 from one output to the next, so it says 2 or 3. A hold too low would make the server wait forever for a frame the decoder holds. Sent at open and when it changes; at most 16 counts. See [The stream](#the-stream). Also allowed in a view-only session |
| `rtc_offer` | `sdp` | A WebRTC offer; see [WebRTC](#webrtc). Also allowed in a view-only session |
| `video_via` | `via` (`ws`, `rtc`) | Where the page shows the stream from; see [WebRTC](#webrtc). Also allowed in a view-only session |
| `telemetry` | `report` | The page's timings, every 5 s; see [Where the time goes](#where-the-time-goes). A field the server does not know gets `bad_request`. Also allowed in a view-only session |
| `diag_open` | `id` | Opens the probe page of the [viewer diagnosis](#the-viewer-diagnosis) in Safari on the device. Answers `done` |
| `diag_report` | `report` | A [viewer diagnosis](#the-viewer-diagnosis) report, any JSON object, kept in `<dataDir>/viewer-diag.jsonl` for `GET /v1/admin/viewer/diag` |

Input restarts the idle timer. Viewer input is not recorded as a run.

```json
{"t": "touch", "phase": "down", "x": 0.5, "y": 0.5}
```

### Gesture timing

A link can hold a gesture's points back and then deliver them together. The device would then see a swipe that is too fast, and fling. With `ts` on the points, Seiji hands each `move` and `up` to the helper with the spacing the page gave them:

- The `down` sets the anchor: its `ts` and the moment it reached the helper.
- A later point waits until the anchor plus its `ts` difference, at most `viewer.paceMaxMs` (80 ms by default; an admin can change it while Seiji runs, see [`PUT /v1/admin/viewer`](#get-v1adminviewer-put-v1adminviewer)).
- A point that is already late goes at once and becomes the new anchor. So a gesture that the link delayed keeps its shape, and it arrives late by the worst delay inside the gesture, up to that cap. A higher cap keeps more of a jittery gesture's shape and adds more delay; on a measured 133 ms link with ±60 ms jitter, 250 ms held input for up to 122 ms (p95).

Points without `ts` go at once, as before.

### What the page shows

- **Feedback at once:** the finger's position while it is down, its path for the last 400 ms, and a ripple where a tap landed. The page draws them before the device answers.
- **Link:** a badge with the last round trip and the jitter (the mean change between the last 10 round trips): green under 150 ms and 30 ms, amber under 350 ms and 100 ms, red above, and red with `no answer N s` when no `pong` came back for 3 s. It also counts what is lost on the way in windows of 3 s, as Moonlight does: frames the server skipped for this page (gaps in the frame numbers) over the WebSocket, packets over WebRTC. It shows `N% lost`, turns red at 30 % in one window or 15 % in two in a row, and is fine again at 5 % or less; over 5 % it is at best amber. After 3 s of red, the page says once a minute that the picture and input lag, and that Smooth needs less bandwidth. **Stats** also shows the jitter and the loss.
- **A keyframe dropped during setup is asked for again.** On a slow link the format and the first keyframe can arrive together, before the decoder is set up. The page drops what arrives meanwhile and, if a keyframe was among it, asks for one with `keyframe`, so a still screen does not stay on "Connecting…".

### Where the time goes

Each frame carries its capture, encode and server-receipt times, so the page and the server can split a frame's age into stages. **Stats** shows them, p50 / p95 over the last 256 frames, and the daemon logs one `viewer pipeline` line for each viewer every 30 s:

| Stage | Measured | Clock | Log fields |
|---|---|---|---|
| Encode: capture to the encoder's output | by `seiji-sim` | host | `encode_p50`, `encode_p95` |
| Helper → server: the encoder's output to the daemon reading it (stdout pipe) | page, from the header | host | `helper_p50`, `helper_p95` |
| In server: read from the helper to written to this viewer's socket (shared buffer, flow control, a write that waits) | server | host | `server_p50`, `server_p95` |
| Network: written to the socket to the page receiving it (TCP, the TLS proxy, the path) | page minus server | server's, through the ping offset | `network_p50`, `network_p95` |
| Decode: received to decoded | page | page | `decode_p50`, `decode_p95` |
| Capture → shown: the frame age | page | server's, through the ping offset | `age_p50`, `age_p95` |

An input has its own way to the screen. For each finger down or up, key and button with `ts`, the server answers `{"t": "applied", "ts", "read_us", "sent_us"}`: the input's `ts`, when the daemon read it and when the helper had it, in Unix microseconds on the host's clock. The page takes the first frame captured after `sent_us` as the screen's answer, whatever changed it (an input that changes nothing is answered by the next change, up to 2 s later):

| Stage | Measured | Clock | Log fields |
|---|---|---|---|
| Upload: the page seeing the input to the daemon reading it | page | server's, through the ping offset | `upload_p50`, `upload_p95` |
| Input in server: read to the helper having it (moves too) | server | host | `input_server_p50`, `input_server_p95` |
| Of that, the wait for the device's op lock (a run, or another viewer's gesture) | server | host | `input_lock_p50`, `input_lock_p95` |
| Of that, the hold that keeps a gesture's spacing ([Gesture timing](#gesture-timing)) | server | host | `input_pace_p50`, `input_pace_p95` |
| Screen reacts: the helper having it to the first frame captured after (the simulator and the app drawing, the capture's frame pacing) | page, from `applied` and the header | host | `react_p50`, `react_p95` |
| Input → shown: the page seeing the input to that frame shown | page | page | `photon_p50`, `photon_p95` |
| Text: read to typed or pasted (AXe) | server | host | `text_p50`, `text_p95` |

The line also has `rtt`, `jitter`, `lost` (percent, last 3 s), `fps`, `transport`, `lease` and `viewer` (the first 6 characters of the session id). The page's numbers go to the server as `{"t": "telemetry", "report": {"transport", "age", "encode", "helper", "down", "decode", "upload", "react", "photon", "rtt", "jitter", "lost", "fps"}}`, each stage as `[p50, p95]` in ms (`down` is in server plus network). The server keeps only numbers between 0 and 120 000. The page's clock offset comes from the fastest of its last 10 pings, the one with the least queueing.

On a local link (the page on the host), a tap reaches the screen in about 25 ms: upload and in server about 1 ms each, screen reacts about 20 ms, then the frame's encode (3 ms) and decode (2 ms). An app's first launch takes its own time to draw, about 1.5 s. Everything over that on a remote viewer is the link: the upload and the frame's network stage, each about half the round trip.

Over WebRTC the page measures only the frame age and the input's upload; the other stages show `—`.

### The viewer trace

The percentiles say that a stage is slow; the trace shows which input or frame was, and where its time went. While an admin has it on ([`PUT /v1/admin/viewer`](#get-v1adminviewer-put-v1adminviewer) with `{"trace": true}`, or **Viewer settings** in the Tern plugin), Seiji writes one JSON line for every event of every viewer to `<dataDir>/viewer-trace.jsonl` (mode `600`). It stops at 64 MiB by itself, logging `viewer trace reached 64 MiB and stopped`; one viewer of a busy screen writes about 12 MiB an hour. A restart turns it off and keeps the file.

The trace holds timings and states only: no touch coordinates, no keys, no text. Every line has `ev` and `lease`, and the page's and the daemon's lines `viewer` (the first 6 characters of the session id). Times ending in `_us` are Unix microseconds on the host's clock; `_ms` are Unix milliseconds, from the page through its clock offset.

| `ev` | Written by | Fields |
|---|---|---|
| `input` | the daemon, once it applied an input | `kind` (`down`, `move`, `up`, `key`, `button`, `type`, `paste`, `paste_and_type`), `ts` (the page's time, as sent), `read_us`, `lock_ms` (the wait for the op lock), `pace_ms` (the gesture pacing hold), `sent_us` (the helper had it), `done_us`. A field that does not apply is `null` |
| `frame` | the daemon, for each frame it wrote to the viewer or skipped | `seq`, `key`, `repeat` (the picture before, sent again for decoders that hold frames), `bytes`, `capture_us`, `encode_us`, `read_us` (the daemon got it from the helper), `written_us` (written to the socket), `skipped` (flow control held it back) |
| `shown` | the page, each second | `seq`, `received_ms`, `shown_ms` |
| `answer` | the page, each second | `ts` (the input's), `seen_ms` (the page saw the input), `capture_us` (the first new picture captured after the helper had it; repeats do not count), `shown_ms` (that frame shown) |
| `clock` | the page, each second | `at_ms`, `offset_ms` (the server's clock minus the page's), `rtt_ms` |
| `helper` | the daemon, for each line `seiji-sim` writes to stderr | `at_us`, `line`. While the trace is on, every helper writes its debug lines: each captured and encoded frame with its time, frames the encoder skipped, the encoder or stdout holding the capture back (`encoder busy: N frames in flight for … ms`, once a second, then `capture resumed after … ms`), encoder sessions and refused properties, and the time of each touch and each key press and release (`key down|up received_us=… sent_us=… parse+send=… us`, without the key). The daemon cuts a line at 1000 bytes and drops control characters; the helper writes no touch points, keys or text |

A page learns that the trace is on, or that its lease records, from its next `server_stats` (within 5 s; `trace` and `record`) and then sends `{"t": "trace", "offset_ms", "rtt_ms", "frames": [[seq, received_ms, shown_ms], …], "inputs": [[ts, seen_ms, capture_us, shown_ms], …]}` every second. A report with more than 1024 frames or inputs gets `bad_request`. Over WebRTC the page reports no `shown` or `answer`.

The lines join on `viewer` plus `ts` (input and answer), `capture_us` (answer and frame) and `seq` (frame and shown). This prints each answered input's way to the screen, the slowest first, in ms; an answer whose input or frame fell outside the trace (just after it was turned on) is left out:

```sh
jq -sc '
  (map(select(.ev == "input" and .ts != null)) | INDEX("\(.viewer) \(.ts)")) as $in
  | (map(select(.ev == "frame")) | INDEX("\(.viewer) \(.capture_us)")) as $frame
  | (map(select(.ev == "shown")) | INDEX("\(.viewer) \(.seq)")) as $shown
  | map(select(.ev == "answer")
      | $in["\(.viewer) \(.ts)"] as $i | $frame["\(.viewer) \(.capture_us)"] as $f
      | (if $f then $shown["\(.viewer) \($f.seq)"] else null end) as $s
      | select($i and $f and $s)
      | {kind: $i.kind, total: (.shown_ms - .seen_ms),
         upload: ($i.read_us / 1000 - .seen_ms), lock: $i.lock_ms, pace: $i.pace_ms,
         server: (($i.sent_us - $i.read_us) / 1000), react: ((.capture_us - $i.sent_us) / 1000),
         encode: (($f.encode_us - $f.capture_us) / 1000), helper: (($f.read_us - $f.encode_us) / 1000),
         out: (($f.written_us - $f.read_us) / 1000), network: ($s.received_ms - $f.written_us / 1000),
         decode: ($s.shown_ms - $s.received_ms)}
      | map_values(if type == "number" then (. * 10 | round / 10) else . end))
  | sort_by(-.total) | .[]' viewer-trace.jsonl | head
```

### The viewer diagnosis

The diagnosis is a developer tool, not a feature for users: it tells where the time of an input goes, end to end, through the real page in a real browser, and which inputs and frames go wrong. In a viewer with control, press ⌃⌥D (or open the viewer link with `#diag` at the end; `#diag=auto` also starts a run) and press **Run**. Leave the screen alone for the 40 s of the run.

1. The page sends `diag_open`. Seiji opens `http://127.0.0.1:<listen.port>/view/assets/probe.html` on the device with `simctl openurl` (the simulator shares the host's network; a `listen.host` other than `0.0.0.0`, `::` or `localhost` is used as is). The probe is up once 20 frames show 20 different animation frames; if it is not within 10 s (Safari's first launch on a new device shows its start page, or a page that does not animate), the page opens it again, 3 times at most.
2. The probe draws, at the top, a grid of 11 × 6 cells: a red and a blue corner cell, a calibration row, and 45 bits with the touches and keys it saw, its animation frame, the last key's character, where the last touch was, and a check. Below are a still texture and a bar that moves on every animation frame, so the screen always changes.
3. The page finds the grid in the canvas, then reads it from every frame it shows (a crop with `createImageBitmap`, 1–4 ms a frame), and every 8th frame the texture too. It plays a fixed script: 5 s idle, 20 taps 400 ms apart, 15 taps 100 ms apart, 43 keys 140 ms apart, 35 keys 30 ms apart, 4 drags of 24 moves, 3 s idle.
4. For each input it takes the first frame captured after the input went out whose grid shows it. With `applied`, the input's way splits into upload, in server, device (the helper having it to that frame's capture: iOS, the app drawing, the capture) and pipeline (capture to shown: encode, helper to server, server queue and network, decode).

The panel shows, for each phase, the frame rates (shown, arrived, captured, and the probe's own), keyframes, frames the server skipped, damaged frames (the grid unreadable, or the texture off by more than 12 lumas on average), the input stages at p50 and p95, inputs lost (with how many of them the helper had), wrong keys, and the touches and keys the device saw more than were sent. It also lists stalls (no frame shown for 150 ms) and where each one came from. **Copy JSON** copies the report; the page also sends it as `diag_report`, and Seiji appends it to `<dataDir>/viewer-diag.jsonl` (mode `600`, kept across restarts; past 16 MiB it takes no more and logs `viewer diagnosis file is full`):

```sh
curl -fsS -H "Authorization: Bearer $SEIJI_TOKEN" https://seiji.example.com/v1/admin/viewer/diag | jq '.reports[-1].report.verdict'
```

`GET /v1/admin/viewer/diag` answers `{"reports": [{"received_ms", "report"}, …]}`, the last `limit` (1–500, default 20) oldest first, to an admin; others get `403`, a `limit` out of range `400`. A report holds at most 64 KiB, like any page message.

To see what the screen helper did meanwhile, turn the [viewer trace](#the-viewer-trace) on before the run: its `helper` lines show each frame the helper captured and encoded, and when the encoder or stdout held it back.

### Session recordings

A session recording keeps everything needed to find out later why a session went wrong: the screen as the viewers saw it, every input with where its time went, the stalls, and the app's log. While an admin has recordings on (`viewer.recording.enabled` at start, or [`PUT /v1/admin/viewer`](#get-v1adminviewer-put-v1adminviewer) with `{"record": true}`), every watched lease records, from its first viewer to its last, in `<dataDir>/recordings/<id>/` (directory mode `700`, files `600`). A lease nobody watches has no stream, so it records nothing. Each page of a recorded lease shows **● Recording** in its status bar.

| File | Contents |
|---|---|
| `video-N.mp4` | The screen, as the helper encoded it: H.264 in a fragmented MP4, no re-encoding, about 150 MB an hour at 60 fps. It starts at the first keyframe; each new stream format (a helper restart, a new size or a new [encoder session](#the-stream)) starts the next file. The file plays up to its last frame even if Seiji stopped mid-recording |
| `events.jsonl` | The [viewer trace](#the-viewer-trace)'s lines for this lease, with `x` and `y` (fractions of the picture) on touch inputs, a `made` line for every frame the helper made (`seq`, `key`, `repeat`, `bytes`, `capture_us`, `encode_us`, `read_us`), and `warning` lines (the helper's status errors). About 120 MB an hour at 60 fps, mostly the helper's debug lines |
| `spans.jsonl` | OpenTelemetry spans, as OTLP/JSON: one `ExportTraceServiceRequest` a line, the format of the OpenTelemetry Collector's file exporter |
| `app.log` | The installed app's unified-log lines (`get_logs`'s default predicate), read once a minute and when the recording ends; iOS only, and only once an app is installed |
| `meta.json` | The lease, its user, model and runtime, Seiji's commit, the start and end, why it ended, the bytes, the video files with the capture time of their first picture, and the summary below |

The spans, each in its own trace, with `seiji.recording.id`, and the video file and time it starts at (`seiji.video.file`, `seiji.video.offset_ms`):

| Span | When | Children and attributes |
|---|---|---|
| `input <kind>` | Each input but touch moves: from the page seeing it to the frame that answered it shown, or to the helper having it if none did within 10 s | Children `upload`, `server`, `device`, `encode`, `helper`, `server out`, `network`, `decode` (the stages of [Where the time goes](#where-the-time-goes); a stage shorter than the error of the page's clock offset can be missing). `seiji.input.kind`, `.answered`, `.total_ms`, `.x`, `.y`, `.lock_ms`, `.pace_ms`, `seiji.frame.seq`, `seiji.viewer` |
| `viewer stall` | A page showed no new picture for more than 250 ms, and either new pictures made in the gap never reached it (`skipped`), or the frame that ended it came more than 250 ms later than the viewer's frames usually do, from Seiji reading it to the page showing it (`late`: the link or the page's decoder held it) | `seiji.stall.kind`, `.ms` (for `late`, from when the frame was due), `.decode_ms` (the page's received to shown of that frame: most of a `late` stall here means the decoder), `.frames_made`, `.frames_sent`, `.keyframes_made`. Repeats of a still picture count for none of this: a decoder that holds them while the device draws nothing shows nothing late. A still screen makes no new pictures, and its next frame comes on time, so it is no stall |
| `viewer watch` | One viewer, from joining to leaving | `seiji.viewer.control`, `.frames_written`, `.frames_skipped` |
| `viewer recording` | The whole recording | `seiji.recording.end_reason`, `.frames_made`, `.bytes`; an event for each helper line that is not a debug line (encoder sessions, fallbacks), each helper warning and each new video file |

An input the screen never answered is a strong hint that the app hung, or that the touch hit nothing: watch the video at its `seiji.video.offset_ms`. The summary in `meta.json` (and in `GET /v1/admin/recordings` while it runs) holds the same, computed: per kind of input the count, how many were answered and the p50 and p95 of their total; the 50 slowest inputs with their stages; the first 50 unanswered inputs and stalls, each with its place in the video; frames made, keyframes and touch moves; and per viewer the frames written and skipped.

```sh
id=$(curl -fsS -H "Authorization: Bearer $SEIJI_TOKEN" https://seiji.example.com/v1/admin/recordings | jq -r '.recordings[0].id')
curl -fsS -H "Authorization: Bearer $SEIJI_TOKEN" https://seiji.example.com/v1/admin/recordings/$id \
  | jq '.summary | {inputs, unanswered: .unanswered_inputs[:5], stalls: .stalls[:5]}'
```

With `viewer.recording.otlpEndpoint` set, Seiji also posts every line of `spans.jsonl` to `<otlpEndpoint>/v1/traces` (OTLP/HTTP, JSON), at most 64 lines waiting; a collector that is down or slow loses those, and the file keeps them. Without a collector, `spans.jsonl` is the input: the OpenTelemetry Collector's `otlpjsonfile` receiver reads it into any tracing backend, and `jq` reads it as it is.

A recording ends when the last viewer leaves (`viewers_left`), the lease ends (`lease_ended`), an admin turns recordings off (`turned_off`), the recordings reach `viewer.recording.maxBytes` (`budget`, logged as `recordings reached viewer.recording.maxBytes`; no new one starts until the reaper frees space) or a write fails (`error`). The reaper deletes a recording `viewer.recording.retentionHours` after it ended; one that never ended (Seiji stopped) counts from its directory's last change.

A recording holds what the trace leaves out on purpose: the screen itself, with whatever the app shows (a password field shows dots, but a typed document number shows), and where every touch was. It never holds typed or pasted text, or key codes.

## Client setup

Each client needs the URL of `/mcp` and the header `Authorization: Bearer <token>`. Also export `SEIJI_TOKEN` in the shell where the agent runs commands, because the [server instructions](#server-instructions) tell the agent to upload with `curl` and `$SEIJI_TOKEN`.

```sh
export SEIJI_TOKEN=sj_...
```

Set `listen.publicUrl` on the server, so that `evidence_zip`, download links, viewer links and the Markdown of `export_evidence` are absolute URLs (see [configuration.md](configuration.md)).

Some calls take long, and Seiji sends no progress notifications. Set the client's tool timeout above the longest call that you use:

| Call | Takes up to |
|---|---|
| `acquire_device` | 30 to 90 seconds, at most `ios.bootTimeoutSeconds` or `android.bootTimeoutSeconds` |
| `run_actions` | `evidence.maxRunSeconds` (default 1800), plus the evidence collection |
| `run_flow` | `maestro.flowTimeoutSeconds` (default 600), plus the evidence collection |
| `run_xctest` | `xctest.timeoutSeconds` (default 3600), plus the evidence collection |

### Claude Code

1. Add the server:

   ```sh
   claude mcp add --transport http seiji https://seiji.example.com/mcp --header "Authorization: Bearer $SEIJI_TOKEN"
   ```

2. Claude Code aborts an HTTP tool call that sends nothing for 5 minutes. For longer runs, raise the idle timeout (milliseconds) before you start Claude Code:

   ```sh
   export CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT=3900000
   ```

The shell expands `$SEIJI_TOKEN` in step 1, so Claude Code stores the token in its configuration.

### Cursor

Add the server to `~/.cursor/mcp.json` (all projects) or `.cursor/mcp.json` (one project). Cursor expands `${env:SEIJI_TOKEN}` from its environment:

```json
{
  "mcpServers": {
    "seiji": {
      "url": "https://seiji.example.com/mcp",
      "headers": { "Authorization": "Bearer ${env:SEIJI_TOKEN}" }
    }
  }
}
```

### Codex

Add the server to `~/.codex/config.toml`. Codex reads the token from the named variable. Its default tool timeout is 60 seconds, which is too short for `acquire_device` and for runs:

```toml
[mcp_servers.seiji]
url = "https://seiji.example.com/mcp"
bearer_token_env_var = "SEIJI_TOKEN"
tool_timeout_sec = 3900
```

### Raw curl session

Use this to check a server by hand. Every POST needs the four headers.

1. Set the URL:

   ```sh
   SEIJI=https://seiji.example.com
   ```

2. Initialize (optional, because the server is stateless):

   ```sh
   curl -s "$SEIJI/mcp" -H "Authorization: Bearer $SEIJI_TOKEN" -H "Content-Type: application/json" -H "Accept: application/json, text/event-stream" -H "MCP-Protocol-Version: 2025-11-25" -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"curl","version":"0"}}}'
   ```

   The result has `serverInfo.name` `seiji` and the `instructions` text (shortened):

   ```json
   {"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"seiji","version":"0.6.0"},"instructions":"Seiji lends you a fresh iOS simulator …"}}
   ```

3. List the tools:

   ```sh
   curl -s "$SEIJI/mcp" -H "Authorization: Bearer $SEIJI_TOKEN" -H "Content-Type: application/json" -H "Accept: application/json, text/event-stream" -H "MCP-Protocol-Version: 2025-11-25" -d '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}'
   ```

4. Call a tool:

   ```sh
   curl -s "$SEIJI/mcp" -H "Authorization: Bearer $SEIJI_TOKEN" -H "Content-Type: application/json" -H "Accept: application/json, text/event-stream" -H "MCP-Protocol-Version: 2025-11-25" -d '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"budget_status","arguments":{}}}'
   ```

   ```json
   {"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"{\n  \"user\": \"alice\",\n  \"month\": \"2026-11\", …"}],"isError":false}}
   ```

A failed tool looks like this:

```json
{"jsonrpc":"2.0","id":4,"result":{"content":[{"type":"text","text":"host is full: 12/12 ios devices in use; try again later"}],"isError":true}}
```

## Writing actions

`run_actions` drives the screen through the accessibility tree. A step that targets the wrong element fails, so look before you act.

1. Install the app with `install_app`. The app becomes the default for `launch_app` and `terminate_app`, and the run uses its executable for the log and the crash reports.
2. Optional: call `configure_device` with a fixed status bar and an appearance, so that screenshots of different runs compare.
3. Start the app with a short run (`[{"launch_app": {}}]`) or with `launch_app`, then call `inspect_screen`. Copy the exact labels and ids from its lines.
4. Write the steps. Keep each run short: a few steps, then look at the result.
5. Call `run_actions`. On failure, read the verdict, the attached screenshot and `steps/NNN-<kind>-tree.txt` (with `get_run_artifact`), then fix the step.
6. Call `export_evidence` and paste the Markdown into the pull request.

Rules:

- **Inspect first.** Use the texts and ids that `inspect_screen` shows. A label that only looks like the one on screen fails, because `label` compares whole strings, with case.
- **Prefer ids.** An accessibility identifier (`id`) does not change with the language or the copy. Use `label` when the element has no id. Add `element_type` when two elements share a label.
- **Wait after navigation.** After a tap that opens a screen, add a `wait_for` on an element of the new screen before the next tap. A `tap` waits only for its own element (default 5 s, at most 30 s). A `wait_for` can wait up to 120 s.
- **Name your screenshots.** Add `{"screenshot": {"name": "checkout-total"}}` at the points that a reviewer must see. The name appears in the file name. Set `screenshot_each_step: false` for long runs, so that the evidence keeps only named screenshots and failures.
- **Mark secrets.** Use `"secret": true` on every `type` of a password, a token or a code. The manifest, the step records and the Markdown then show `<redacted>`. The text never appears on a command line: AXe reads it from standard input. The video still shows what the screen shows, and a password field shows dots.
- **Use `contains` to read, not to tap.** `wait_for` and the asserts accept `contains` (a case-insensitive substring). `tap` does not.
- **Use `continue_on_error` for checklists.** With it, every step runs, and the verdict counts the failures (` (+<m> more)`).

Example:

```json
{
  "name": "Checkout with a saved card",
  "tags": ["checkout", "PR-123"],
  "screenshot_each_step": false,
  "actions": [
    {"launch_app": {"arguments": ["-UITestMode", "YES"]}},
    {"wait_for": {"id": "home.cart", "timeout_seconds": 20}},
    {"tap": {"id": "home.cart"}},
    {"wait_for": {"label": "Your cart"}},
    {"scroll": {"direction": "down", "until": {"id": "cart.checkout"}}},
    {"tap": {"id": "cart.checkout"}},
    {"tap": {"id": "card.cvv"}},
    {"type": {"text": "123", "secret": true, "submit": true}},
    {"wait_for": {"contains": "order confirmed", "timeout_seconds": 30}},
    {"assert_not_visible": {"label": "Payment failed"}},
    {"screenshot": {"name": "confirmation"}}
  ]
}
```

## Preparing an XCTest bundle

`run_xctest` takes the output of `xcodebuild build-for-testing`, not the source.

1. Build the tests for the simulator:

   ```sh
   xcodebuild build-for-testing -scheme MyApp -destination 'generic/platform=iOS Simulator' -derivedDataPath DD
   ```

2. Zip the Products folder. It holds the `.xctestrun` file and `Debug-iphonesimulator/` with the app and its test runner:

   ```sh
   ditto -c -k --keepParent DD/Build/Products MyAppTests.zip
   ```

3. Upload the zip and note the `app_id`:

   ```sh
   curl -s -H "Authorization: Bearer $SEIJI_TOKEN" -H "X-Filename: MyAppTests.zip" --data-binary @MyAppTests.zip https://seiji.example.com/v1/apps
   ```

4. Install the app under test with `install_app` (upload the `.app` zip of [Examples](#examples)), so that the run captures its log and crash reports.
5. Call `run_xctest` with the `app_id` of step 3. Use `only_testing` to run a part.

The zip must fit in `maxUploadBytes` and counts against your build limit ([Builds](#builds)). When the Products folder has more than one `.xctestrun` file (one for each test plan), pass `xctestrun` with the file name.

## Writing flows

A flow is a Maestro YAML file. `run_flow` takes it inline. The full command reference is at [docs.maestro.dev](https://docs.maestro.dev/), and `cheat_sheet` returns a short version. `run_flow` needs `maestro` in the host config.

1. Install the app with `install_app`. For iOS, note `bundle_id` in the result. For Android, use the package name of your APK.
2. Call `inspect_screen` to see the texts and ids on the screen.
3. Write the flow: the config section with `appId`, a line `---`, then the commands. Start with `launchApp`.
4. Call `run_flow`. On failure, read the verdict and the screenshot, read `maestro/output.txt` with `get_run_artifact`, call `inspect_screen` again, and fix the flow.

Example:

```yaml
appId: com.example.myapp
---
- launchApp:
    clearState: true
- tapOn: "Email"
- inputText: ${USER_EMAIL}
- tapOn: "Sign in"
- assertVisible: "Welcome"
```

Pass `{"USER_EMAIL": "qa@example.com"}` as `env`.

Rules:

- Use the exact texts and ids that `inspect_screen` shows. A selector that only looks like the label fails.
- An `env` key must match `[A-Za-z0-9_]+`. Seiji passes each pair to Maestro as `-e NAME=value`.
- Seiji passes `env` values on the Maestro command line. Other local accounts on the host can see command lines in the process list. Do not pass a secret that other users of the host must not see. The manifest keeps only the keys, but Maestro's own output and debug files in the evidence can show the values that a command used.
- The flow runs with the lease dir as its working directory. Seiji writes only the one flow file. A `runFlow`, `runScript` or `addMedia` that points to another file finds nothing.
- Maestro writes its report to `maestro/report.xml`, its debug output to `maestro/debug/` and its test output to `maestro/output/` of the run, and these become evidence. Files that a flow writes elsewhere stay in the lease dir and are deleted at release.
- The flow runs as your tenant account under `os_user` isolation. Under `shared` isolation it runs as the daemon account `seiji` and can read what `seiji` can read. See [security.md](security.md).
- Keep flows short. Run a few steps, check the screen, then go on. A flow stops after `maestro.flowTimeoutSeconds`.
- Release the device when you are done. Every minute counts against your budget.
