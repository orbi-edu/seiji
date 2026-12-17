# Security model

This document describes the trust boundaries of Seiji, the path of each credential, the invariants of the root helpers, the file and network exposure, the risks of Maestro flows, XCTest bundles and builds, the handling of recorded evidence, the viewer, the tunnels of `seiji forward`, the cluster CA and the node API, release signing, the root updater, and the known limits. To report a vulnerability, follow [SECURITY.md](../SECURITY.md).

## Contents

- [Trust boundaries](#trust-boundaries)
- [Credentials](#credentials)
- [The admin API](#the-admin-api)
- [Root helper invariants](#root-helper-invariants)
- [The daemon account](#the-daemon-account)
- [Filesystem layout and permissions](#filesystem-layout-and-permissions)
- [Network exposure](#network-exposure)
- [Maestro flows](#maestro-flows)
- [Recorded runs and evidence](#recorded-runs-and-evidence)
- [Android and the shared adb server](#android-and-the-shared-adb-server)
- [Simulators share one preferences table](#simulators-share-one-preferences-table)
- [Uploads and downloads](#uploads-and-downloads)
- [Builds and run files in storage](#builds-and-run-files-in-storage)
- [Backups of the store](#backups-of-the-store)
- [The viewer](#the-viewer)
- [Tunnels (`seiji forward`)](#tunnels-seiji-forward)
- [The cluster CA and the node API](#the-cluster-ca-and-the-node-api)
- [Joining a cluster](#joining-a-cluster)
- [The root commands of a node](#the-root-commands-of-a-node)
- [The control node in a container](#the-control-node-in-a-container)
- [Release signing](#release-signing)
- [The root updater](#the-root-updater)
- [Known limits](#known-limits)
- [Operator checklist](#operator-checklist)

## Trust boundaries

Seiji treats the agent's input as untrusted: tool arguments, actions, flow YAML, flow variables, builds, XCTest bundles and build URLs. It also treats every file that a tenant account writes into a run as untrusted. The daemon account holds the database, the evidence and the right to act as any tenant account. The root helpers hold root, and use it only to become a tenant account.

```mermaid
flowchart LR
  subgraph z1["Zone 1: agents' machines"]
    agent["AI agent<br/>(token in MCP client config)"]
  end
  subgraph z2["Zone 2: TLS edge"]
    proxy["TLS proxy"]
  end
  subgraph host["EC2 Mac"]
    subgraph z3["Zone 3: daemon account seiji"]
      serve["seiji serve"]
      data[("dataDir: seiji.db,<br/>apps, runs, run")]
    end
    subgraph z4["Zone 4: root helpers"]
      helpers["sudo -n seiji exec-as,<br/>exec-drop, kill-as"]
    end
    subgraph z5["Zone 5: tenant accounts"]
      alice["seiji-alice<br/>simulators, emulators,<br/>maestro, axe, xcodebuild"]
      bob["seiji-bob<br/>simulators, emulators,<br/>maestro, axe, xcodebuild"]
    end
    adb["shared adb server :5037"]
  end
  web["https build URLs,<br/>Maestro cheat sheet"]

  agent -->|"HTTPS, bearer token"| proxy -->|"HTTP"| serve
  serve --> data
  serve -->|"sudoers: exec-as, kill-as only"| helpers
  helpers -->|"validated drop to the tenant"| alice
  helpers -->|"validated drop to the tenant"| bob
  alice -->|"run files, read with cat as the tenant"| data
  alice --> adb
  bob --> adb
  serve -->|"https GET"| web
```

| Boundary | Control |
|---|---|
| Agent → edge | TLS at the proxy. Seiji itself serves plain HTTP. |
| Edge → daemon | A bearer token on `/mcp`, `POST /v1/apps`, `GET /v1/runs/{run_id}/...`, `GET /v1/me`, `/v1/admin/...` and `/v1/leases/{lease_id}/...`. A missing, unknown or disabled token gets `401`. Every admin endpoint (`/v1/admin/...`) also requires the user's name to be in `adminUsers`; non-admin users get `403`, and the request changes nothing. Admin authority comes only from the operator-controlled config, never from client-supplied flags. No endpoint grants or changes roles or changes global host capacity; [the admin API](#the-admin-api) lists what an admin token can do. `PUT /v1/admin/viewer` changes four viewer settings until the next restart: the gesture pacing cap, whether pages may use WebRTC on the UDP ports that `seiji.json` already sets (it cannot open other ports or add addresses), the viewer trace, and the frame rate of every stream (1–60, as in `seiji.json`). The trace is a daemon-owned file (`<dataDir>/viewer-trace.jsonl`, mode `600`, at most 64 MiB) with every viewer's timings, of every user: no touch coordinates, keys or text, but it does show when each user's viewer was open and active. Seiji logs each change with the admin. `/mcp` checks the `Host` header against `listen.allowedHosts`. `POST /v1/apps` has a body limit of `maxUploadBytes`. The viewer routes (`/view/...`) use a session cookie instead of the token (see [The viewer](#the-viewer)). `GET /healthz` is open. |
| User → user (in Seiji) | Every lease operation checks that the lease belongs to the caller ("no active lease ... for you"). A build is found by id and owner together ("no uploaded app ..."). A run is found by id and owner together (`no run "r_..." for you`, HTTP `404` on the downloads). |
| Daemon → root | sudoers allows `seiji` to run only `seiji exec-as *` and `seiji kill-as *`, with `-n` and `env_reset`. The helpers never read the config. They refuse every account that is not a valid tenant account. The root commands of a node (`seiji cluster init`, `seiji node join`, `seiji node leave`) are for an admin with sudo; sudoers never grants them to `seiji` ([The root commands of a node](#the-root-commands-of-a-node)). |
| Daemon → root updater | The updater is a root job of launchd or systemd, not in sudoers. It reads only its root-owned `updater.json` and the signed release. The daemon answers one question on a unix socket, whether it may restart now, which sets only when the updater installs ([The root updater](#the-root-updater)). |
| Root → tenant | `exec-drop` drops to the tenant account and checks that the drop stuck. The pidfile is written as the tenant account. `kill-as` signals as the tenant account. |
| Tenant → tenant | `os_user` only: separate OS accounts, homes with mode `700`, separate CoreSimulator device sets (macOS), separate process ownership. This does not cover the shared adb server or the loopback ports of other devices. |
| Tenant → daemon data | Builds, flows, typed text and push payloads reach the tenant account as a file descriptor on stdin. A tenant account never needs to read `<dataDir>/apps`. Run files travel the other way: Seiji reads them with `cat` as the tenant account, cleans their paths and bounds their size (see [Recorded runs and evidence](#recorded-runs-and-evidence)). |
| Daemon → internet | Build downloads accept only `https`, for the URL and every redirect (at most 5), with a 600 s timeout. The host is not restricted. The cheat sheet comes from one fixed `https` URL. |
| Daemon → storage | With `storage`: HTTPS to the bucket (plain HTTP only to a loopback server), each request signed with the node's AWS credentials, which come from its environment, never from `seiji.json`. The objects are private; only nodes read or write them ([Builds and run files in storage](#builds-and-run-files-in-storage)). |

## Credentials

| Credential | Stored in | Used by | Shown |
|---|---|---|---|
| User token | `users.token_hash`: the SHA-256 (hex) of the token only. The plaintext is in the agent's MCP client config, and on a developer's Mac in the login keychain after `seiji login`. | the auth middleware | Once, by `seiji user add` or `seiji user rotate-token`: on the store's host, or with `--remote` in the answer of `POST /v1/admin/users` or `POST /v1/admin/users/{name}/token` (`Cache-Control: no-store`). |
| Client token on a developer's Mac | `seiji login` stores it in the macOS login keychain: a generic password with service `seiji` and the server URL as account. `~/Library/Application Support/seiji/client.json` holds only `{url, user}`, no token. `seiji logout` deletes both. | `seiji token print`, the Tern plugin | `seiji token print` prints it on request. |
| Viewer ticket | Server memory only. 64 hex characters, single use, valid 60 s. | `GET /view/open/{ticket}` | In the viewer link, once. |
| Viewer session secret | Server memory: only its SHA-256. The browser keeps it in the `seiji_view` cookie. | every `/view/s/{sid}/...` request | Never; it is set as an `HttpOnly` cookie. |
| Tenant account password | None is assigned. `seiji tenant provision` disables authentication with `AuthenticationAuthority ;DisabledUser;` and uses the shell `/usr/bin/false`. No password appears on any command line. | nobody | — |
| TLS certificate and key | The TLS proxy. | the proxy | — |
| Join token | `join_tokens.secret_hash`: the SHA-256 (hex) of its secret only, with its role, labels, uses left and expiry. | the enrollment endpoint | Once, by `seiji cluster token create`, next to the join command (which reads it from stdin): on the store's host, or with `--remote` in the answer of `POST /v1/admin/join-tokens` (`Cache-Control: no-store`). See [Joining a cluster](#joining-a-cluster). |

Tokens:

- Format: `sj_` plus 43 URL-safe base64 characters (32 random bytes, no padding).
- The server hashes the presented token and looks up the hash. It never stores or logs the plaintext. The auth middleware logs only database errors.
- `seiji user rotate-token <user>` makes a new token. The old token stops working at the next request.
- `seiji user disable <user>` refuses the token at once and releases the user's devices within 15 s.
- A token has no expiry and no role. Every user has the same 23 tools. User management needs the `seiji` CLI on the host with access to the database, or a token of a user in `adminUsers` ([the admin API](#the-admin-api)).
- Seiji has no rate limit on failed authentications. A random 256-bit token is not practical to guess. Add rate limits at the proxy if you need them.
- Agent clients keep the token in their MCP config (for example the `--header` of `claude mcp add`). Treat that file as a secret. [mcp.md](mcp.md#client-setup) shows the client setup.
- On a developer's Mac, `seiji login --url <server>` reads the token from stdin (no echo on a terminal), checks it with `GET /v1/me`, and stores it in the login keychain. `seiji token print` gives it to the Tern plugin, which keeps it in memory only. `SEIJI_URL` and `SEIJI_TOKEN` override the keychain; use them only in CI and tests. See [cli.md](cli.md#seiji-login).

## The admin API

The admin API is the `/v1/admin/...` routes ([mcp.md](mcp.md#the-admin-api-of-the-cli)). `seiji user …`, `seiji usage` and `seiji cluster nodes|drain|undrain|models|token|approve|remove|update|backup` call it with `--remote` and the token of `seiji login` ([cli.md](cli.md#remote-mode)). Only a user whose name is in `adminUsers` may call it; `adminUsers` changes only in the config and with a restart, and no route changes it. Over the network, an admin token can:

- add users, up to `seats`, and receive each new token once; rotate any user's token, and receive the new one once;
- disable, enable and remove any user, the admin included. Removing deletes the user's usage history, builds and runs; it refuses while the user holds devices;
- change any user's quota, unlimited budget included;
- read every user's usage, quotas and active leases, and watch or drive any user's iOS screen ([The viewer](#the-viewer));
- drain and undrain nodes, and add, change and remove catalog models;
- make join tokens and receive each once, list and revoke them, approve pending nodes and remove nodes ([Joining a cluster](#joining-a-cluster)): an admin token can let a new host into the cluster;
- take a backup of the store and list the backups ([Backups of the store](#backups-of-the-store)), but not download or restore one;
- change the viewer settings of `PUT /v1/admin/viewer` and read the viewer trace, diagnosis and recordings.

It cannot read a stored token (the store has only their SHA-256s), make a user an admin, change `seats`, capacity or any other config key, create or change tenant accounts (`seiji tenant provision` stays root on the host), reach the root helpers, or run `seiji cluster status`, `import` or `restore`. A token returned by `add` or `rotate-token` is in that one answer only: the server does not log it, and a later list never carries it. Treat an admin token like the database itself: whoever holds it controls every user and every node's admission. Keep `adminUsers` short, and rotate an admin token that may have leaked.

## Root helper invariants

The root helpers are `seiji exec-as`, `seiji exec-drop` and `seiji kill-as`. They run as root through sudo. Their code is in `src/tenant.rs`.

| Invariant | Why |
|---|---|
| They never read the config. | The daemon account can write its own data, and maybe the config. Root must not trust anything that the daemon controls about who counts as a tenant. |
| The tenant group is fixed: `seiji-tenants`. It is not configurable. | Same reason. Only an admin can change group membership. |
| The target account must exist, have uid 501 or higher (1000 on Linux), be in `seiji-tenants`, and not be in an admin group: `admin` (gid 80) on macOS; `sudo`, `wheel`, `adm` and the root group (gid 0) on Linux. `exec-as` and `exec-drop` both check. | The daemon can never become root, a system account or an admin. |
| They require an effective uid of 0 ("must run as root (through sudo)"). | They run only through sudo. |
| `exec-drop` clears the environment. It sets `HOME`, `USER`, `LOGNAME`, `SHELL`, `PATH`, and then each `--env KEY=VALUE`. | No root or daemon environment reaches the tenant process unless the daemon names it. |
| After `initgroups`, `setgid` and `setuid`, `setuid(0)` must fail and the effective uid and gid must be the tenant's. Otherwise: "privilege drop did not stick". `exec-drop` and `kill-as` use the same drop. | A partial drop never runs a program or sends a signal. |
| `exec-drop` changes to the working directory (`--cwd`, or the home) after the drop. | The daemon chooses the path. The kernel checks it against the tenant's rights, not root's. |
| The pidfile is written after the drop, as the tenant account, with mode `0644`. Then the umask becomes `077`. | The daemon chooses the path. Root writing it would let the daemon overwrite any file. The program's own files stay private to the tenant account. |
| `kill-as` refuses a pgid of 1 or less, drops to the tenant account, then calls `killpg`. | The kernel lets it reach only that account's processes. |
| The binary is owned by root and not writable by `seiji` (`install -o root -g wheel -m 755`; `-g root` on Linux). `isolation.helper` names the same path as sudoers. | sudoers runs this file as root. If `seiji` could replace it, `seiji` would be root. |

`seiji tenant provision` is the exception: an admin runs it with sudo, and it reads the config for `isolation.userPrefix`. It accepts only names of `[A-Za-z0-9_-]` that do not start with `-`, so a name never reads as an option of the account tools. It creates the group if needed. On macOS, for a new name, it creates the account with `dscl`: the shell `/usr/bin/false`, the uid one above the highest existing uid (at least 600), primary group 20, and the home `/Users/<account>`, and adds it to `seiji-tenants`. For both new and existing tenants, it disables authentication with `AuthenticationAuthority ;DisabledUser;`, hides the account and sets the home to mode `700`. It does not write the protected `Password` attribute, which current macOS rejects with `eDSPermissionError`. On Linux, see [The Linux root helpers](#the-linux-root-helpers). It refuses an existing account that is not already a tenant account ("already exists and is not a Seiji tenant account; refusing to change it"), so it never takes over a person's account.

### The Linux root helpers

Linux has the same three helpers, the same sudoers file and the same binary path. The code in `src/tenant.rs` is shared: one function (`check_tenant`) holds the tenant rules for both systems, and one function (`drop_to`) does the drop. Unit tests cover the rules without root, and `scripts/ci-linux-root.sh` runs the helpers as root in the Linux CI job: it provisions a tenant, runs `/usr/bin/id` and `kill-as` through the daemon's sudo rule, and checks the refusals. What differs:

| Part | macOS | Linux | Why the Linux side is as strong |
|---|---|---|---|
| Lowest tenant uid | 501 | 1000 | Each is where person accounts start (`UID_MIN` in `/etc/login.defs` on Debian, Ubuntu and Fedora). System accounts and root (uid 0) are below it. |
| Admin groups | `admin` (gid 80) | `sudo`, `wheel` and `adm` when they exist, looked up by name, and the root group (gid 0) | `sudo` (Debian, Ubuntu) and `wheel` (Fedora, Arch) get root through the default sudoers and polkit rules. `adm` reads every system log. The root group owns files that only root should read. |
| `exec-as` | Re-runs itself as `exec-drop` through `launchctl asuser <uid>`, to join the tenant's launchd domain | Is `exec-drop`: Linux has no per-user domain to join | The same steps in the same order, one exec fewer: root check, `validate_tenant`, `setsid`, the drop and its check, `chdir`, pidfile, umask, exec. `exec-drop` stays out of sudoers. |
| Drop | `initgroups`, `setgid`, `setuid`, then `setuid(0)` must fail | The same calls with the Linux signatures (`gid_t`) | Linux clears every capability when root changes all its uids to a non-zero uid, unless a process set `SECBIT_KEEP_CAPS`; Seiji does not. The failed `setuid(0)` proves it. |
| Environment | `SHELL=/bin/zsh`, `PATH` with `/opt/homebrew/bin` first | `SHELL=/bin/sh`, `PATH=/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin` | The environment is still cleared first. `SHELL` is only a variable; no login shell runs. |
| Account database | Directory Services | NSS: `/etc/passwd` and `/etc/group`, or a directory service that an admin set up | Both are root-controlled. The helpers still read no file the daemon can write. |
| Provisioning | `dscl`, `dseditgroup`, `createhomedir`, `chmod` | `groupadd --system`, `useradd`, `usermod`, by absolute path with a fixed argument list and no shell | See below. |

On Linux `seiji tenant provision` creates a new account with `useradd`: uid from `useradd` (1000 or higher), primary group `seiji-tenants`, home `/home/<account>`. Then, for new and existing tenants, `usermod` locks the password, sets the shell to `/usr/sbin/nologin`, sets the primary group to `seiji-tenants` and adds the account to `kvm` when that group exists. Last, it sets the home to mode `700`; it refuses a home that is a symlink, not a directory, or owned by another account, and creates a missing one.

- **Primary group.** Tenants share `seiji-tenants` as their primary group, as macOS tenants share `staff` (gid 20). Files stay private because every tenant command runs with umask `077`. The shared group lets the nftables rule of [install.md](install.md#block-the-instance-metadata-service) match every tenant socket.
- **`kvm`.** The Android emulator opens `/dev/kvm`. The group gives virtual machines, not root, and the emulator already runs as the tenant.
- **sudo.** `env_reset` works as on macOS, and `exec-drop` clears the environment anyway. Ubuntu's `Defaults use_pty` does nothing without a terminal, and the daemon has none.
- **The systemd unit.** [`deploy/seiji.service`](../deploy/seiji.service) runs the daemon, and so the root helpers, with `/usr`, `/boot` and `/etc` read-only (`ProtectSystem=full`). The helpers write nothing there. It cannot set `NoNewPrivileges=`, or the options that may turn it on for a service that does not run as root, because the daemon reaches the helpers through sudo, which is setuid root. It cannot set `ProtectHome=`, because tenant homes are under `/home`.

## The daemon account

`seiji serve` runs as the unprivileged, hidden account `seiji`.

| The daemon account can | The daemon account cannot |
|---|---|
| Run any program, with any arguments, environment variables and working directory, as any tenant account. | Run anything as root except `exec-as` and `kill-as`. |
| Send any signal to any process group of a tenant account. | Act as an admin, a system account (uid below 501, 1000 on Linux), or any account outside `seiji-tenants`. |
| Read and write `<dataDir>`: the database, all builds, all evidence, the logs. | Read a tenant account's home directly (mode `700`). It goes through `exec-as`. |
| Add, change and remove users in the database. | Signal a process of another account. |
| Make outbound network connections. | |

So a compromise of the daemon account is a compromise of every tenant account and every user's data. It is not a compromise of root or of the admin accounts.

## Filesystem layout and permissions

| Path | Owner | Mode | Notes |
|---|---|---|---|
| `/usr/local/bin/seiji` | root:wheel (root:root on Linux) | `755` | sudoers runs it as root. Never writable by `seiji`. |
| `/etc/sudoers.d/seiji` | root | `440` | From `deploy/sudoers.seiji`. Check it with `visudo -cf`. |
| `/usr/local/etc/seiji/seiji.json` | admin's choice | admin's choice | Read by `seiji serve`, the CLI and `seiji tenant provision`. Not by the root helpers or the root updater. |
| `/usr/local/etc/seiji/updater.json` and its directory | root | not writable by group or others (`644`, `755`) | Read only by `seiji updater`, which refuses them otherwise. |
| `/usr/local/libexec/seiji/` | root | `755` | The root updater's installed versions, `<version>/seiji` and `<version>/seiji-sim` (`755`), and `failed/<version>`. A rollback copies from here into `/usr/local/bin`. |
| `<dataDir>` | `seiji` | `0711`, set at every start | Others cannot list it. Tenant accounts can pass through it to reach `run/pids`. |
| `<dataDir>/seiji.db` | `seiji` | private (umask `077`) | Users, token hashes, leases, builds, runs. With `store.kind` `"rqlite"` the same rows live in rqlite instead: whoever reaches its HTTP API (`store.url`) can read and change them. Tenant processes (flows, XCTest) reach loopback too, so on a host that runs devices make `rqlited` ask for client certificates (`-http-verify-client`) and keep `store.keyFile` readable only by `seiji`. |
| `<dataDir>/apps/` | `seiji` | private (umask `077`) | All users' builds. Only the daemon account reads them. |
| `<dataDir>/runs/` | `seiji` | private (umask `077`) | All users' evidence, in `<user id>/<run id>/`. Only the daemon account reads it. |
| `<dataDir>/run/` | `seiji` | `0711`, set at every start | Files in transit, all private (umask `077`): flow YAML, typed text, push payloads, `evidence.zip` builds, JPEG previews, capture and emulator logs. Others cannot list it. |
| `<dataDir>/run/pids/` | `seiji` | `1733`, set at every start | Tenant accounts create pidfiles. They cannot list the directory or remove another account's file. |
| `<dataDir>/run/update.sock` | `seiji` | `600`, made at every start | The daemon's question socket for the root updater. Not on the HTTP listener. |
| `/Users/<tenant account>` (`/home/<tenant account>` on Linux) | tenant account | `700`, set by `seiji tenant provision` | Other tenant accounts and `seiji` cannot read it. |
| `~<tenant account>/seiji/leases/<lease id>` | tenant account | private (umask `077` of `exec-drop`) | The lease dir, with the tenant run dirs (`runs/<run id>/`) of runs in progress. Deleted at release. |
| `<dataDir>/tenants/<user>` | `seiji` | private (umask `077`) | The workspace under `shared`. |
| `cluster.nodeApi.keyFile` | `seiji` | `600` | The node's private key. Whoever reads it can act as the node on the node API until its certificate is revoked or expires. `cluster init` and `node join` write it into `<config dir>/cluster/`. |
| `<config dir>/cluster/` (`/usr/local/etc/seiji/cluster`) | `seiji` | `700` | The node's TLS files: `root-ca.pem` and `node.pem` (`644`), `node-key.pem` (`600`); the store's `store-ca.pem` and `store.pem` (`644`), `store-key.pem` (`600`) and `enrollers.json` (`644`); and on the node that enrolls the others `enrollment-ca.pem` (`644`), `enrollment-ca-key.pem` and `store-ca-key.pem` (`600`) and `admitted.json` (`644`, every node's id, state and addresses as last read). Made by root, given to `seiji` once written: renewal rewrites them. Tenant accounts cannot enter it. |
| `<config dir>/ca/` (`/usr/local/etc/seiji/ca`) | root | `700` | What `seiji cluster init` keeps of the cluster CA: `root-ca.pem`, `enrollment-ca.pem`, `store-ca.pem` and the root CA's key, `root-ca-key.pem` (`600`). Move the key offline. |
| `root-ca-key.pem` of `seiji cluster ca init` | the operator | `600` | The cluster root's key. Offline: on no node. |
| `enrollment-ca-key.pem` | `seiji` on each node with `cluster.enrollment` | `600` | Signs node certificates. As sensitive as root on a node: see [Which nodes hold the enrollment CA](#which-nodes-hold-the-enrollment-ca). |
| `<dataDir>/rqlite/` | `seiji` | private (`rqlited`'s own) | The node's copy of the store: every user's token hash, every lease, every node. As sensitive as `seiji.db`. |
| `/Library/LaunchDaemons/dev.seiji.rqlited.plist`, `/etc/systemd/system/seiji-rqlited.service` | root | `644` | `rqlited` as `seiji`, written by `cluster init` and `node join`, removed by `node leave`. So are the daemon's plist and unit. |

Every `seiji` command except the root helpers sets the umask to `077`. `Runner::new` then opens up only `<dataDir>` and `<dataDir>/run` (`0711`) and `run/pids` (`1733`). The umask does not change files that already exist; step 5 of the [operator checklist](#operator-checklist) checks them.

Builds are copied in through stdin. Under `os_user` the daemon cannot write into a tenant home. It opens the build itself and passes the file descriptor as stdin to `/bin/sh -c 'set -e; rm -rf "$1"; mkdir -p "$1"; cat > "$2"'`, which runs as the tenant account. Flow YAML takes the same path. Typed text and push payloads are stdin of `axe` and `simctl` directly (see [Typed text and payloads](#typed-text-and-payloads)). Arguments reach the shell as `$1` and `$2`, never interpolated into the script.

## Network exposure

- `seiji serve` listens on `listen.host:listen.port` (default `127.0.0.1:4780`) with plain HTTP. `deploy/seiji.example.json` uses `0.0.0.0`. With a TLS proxy on the same host, use `127.0.0.1`. Otherwise allow the port only from the proxy.
- Put TLS in front: Caddy, nginx, an ALB or Tailscale. Seiji has no TLS.
- `listen.allowedHosts` is a DNS-rebinding guard. The MCP service accepts only requests whose `Host` header is in the list (default `localhost`, `127.0.0.1`). Add your public hostname. The check covers `/mcp` only; `POST /v1/apps` and `GET /v1/runs/...` need the token in any case.
- `GET /healthz` needs no token and returns `ok`.
- A tool call holds its HTTP request open for its whole length. The response is an SSE stream with keepalive comments every 15 s, so the proxy needs only an idle read timeout above 15 s. The absolute operation time does not matter for timeouts.
- Outbound connections: build downloads (`install_app` with `url`), and `https://api.copilot.mobile.dev/v2/bot/maestro-cheat-sheet` at the first `cheat_sheet` call of the process.
- Driver ports, emulator console ports, the adb server and open tunnels are TCP ports on the host. Seiji does not authenticate them. Any local process can connect to them.
- With `viewer.webrtc.enabled`, each viewer page that asks gets one UDP port from `viewer.webrtc.ports`, bound on `viewer.webrtc.bind`. See [WebRTC](#webrtc).
- With `cluster.nodeApi`, the node API listens on `cluster.nodeApi.listen` (default `0.0.0.0:4781`) with TLS 1.3 and a required client certificate from the cluster CA. Allow the port only from the other nodes' addresses. See [The cluster CA and the node API](#the-cluster-ca-and-the-node-api).
- With `cluster.enrollment`, the enrollment endpoint listens on `cluster.enrollment.listen` (default `0.0.0.0:4782`) with TLS 1.3 and no client certificate. It serves only `POST /node/v1/enroll`, which needs a join token. Allow the port from the networks that new hosts join from. See [Joining a cluster](#joining-a-cluster).
- On a node that `seiji cluster init` or `seiji node join` set up, `rqlited` listens on port 4001 (its HTTP API) and 4002 (Raft), on all addresses, with TLS and a required client certificate from the store CA on both (`-http-verify-client`, `-node-verify-client`), not from the cluster root: a node certificate, a pending node's included, opens neither ([The store CA](#the-store-ca)). Allow both only from the other nodes' addresses.

## Maestro flows

A flow is code that the agent writes. Seiji runs it with `maestro test` as the tenant account (`os_user`) or as the daemon account (`shared`).

- Maestro commands that take a path read files as that account: `runFlow` and `runScript` with a file, and `addMedia`. Absolute paths work.
- Under `shared`, a flow can read everything that `seiji` can read: every user's builds, every user's lease dirs, every user's evidence in `<dataDir>/runs`, and the database. For example, `addMedia` can put another user's file into the caller's simulator, where a screenshot shows it. Use `shared` only for users who trust each other.
- Under `os_user`, a flow can read the tenant account's own files and whatever is readable by every account on the host.
- A flow runs on the host's network. Maestro's JavaScript (`runScript`, `evalScript`) has an HTTP client, so a flow can reach your VPC and the EC2 instance metadata service at `169.254.169.254`. Give the instance no IAM role, or a role with no permissions, or turn off the metadata service. On Linux, the nftables rule in [install.md](install.md#block-the-instance-metadata-service) also refuses the address to the daemon account and every tenant account.
- Flow variables (`run_flow` `env`) become `-e KEY=VALUE` arguments. Under `os_user` they are also arguments of `sudo`, `exec-as`, `launchctl` and `exec-drop`. Any local account can read them with `ps`, and sudo can log the command line. Do not pass secrets in `env`. The manifest keeps only the keys (`env_keys`), but Maestro's own output in the evidence can print a value that the flow uses.
- `run_flow` keeps Maestro's console output in the evidence (`maestro/output.txt`) and puts its last line in the verdict.
- `cheat_sheet` returns third-party text from the URL above to the agent as it is.

## Recorded runs and evidence

A run writes evidence from two sides. Seiji writes some files as the daemon account (`app.log` through a file descriptor, failure trees, `capture_tree` JSON, `maestro/output.txt`, `xctest/output-tail.txt`, the manifest). Everything else is written by the tenant account into the tenant run dir: `simctl`, AXe, `xcodebuild` and the user's test code, Maestro, and any other process of that account. [architecture.md](architecture.md#evidence-data-flow) shows the flow.

### The evidence trust boundary

Seiji treats every tenant-written file as untrusted. At the end of a run, `copy_out` moves the files into the daemon run dir under these controls:

| Control | Detail |
|---|---|
| Read as the tenant | `/usr/bin/find <dir> -type f -print0` and then `/bin/cat <file>` for each file, both as the tenant account through the Runner. `cat`'s stdout streams into a daemon-owned file. A symlink, or a path that the tenant swaps during the copy, reaches only what the tenant account can read: under `os_user` the daemon never opens a tenant path. Under `shared` the tenant account is the daemon account, so this control adds nothing. |
| Paths cleaned | Each component keeps only `[A-Za-z0-9._-]` (the rest becomes `_`) and at most 128 characters, and loses its leading dots. A path with an empty, `.` or `..` component, or a component that is empty after cleaning, is skipped with a warning. Names that are not UTF-8 are skipped. So no copied path leaves the run dir. |
| No overwrite | `copy_out` never replaces a file that is already in the evidence. Seiji's own files (`app.log`, failure trees, `capture_tree` JSON, `maestro/output.txt`, `xctest/output-tail.txt`) and an earlier tenant name that cleans to the same path keep their place, with the warning `skipped "<rel>": <clean> already exists in the evidence`. |
| Depth and size bounded | At most 8 path components. Each file may use only the rest of the run byte budget (`evidence.maxRunBytes`, or less when the quota is nearly full). A file over it is deleted and listed in `dropped`. The listing has a 60 s timeout, each copy 900 s. |
| Only listed files are served | `get_run_artifact` and `GET /v1/runs/{run_id}/files/{*path}` serve a path only when it is exactly a `path` in the manifest's `files`, plus `manifest.json`. Anything else fails with `the run has no file "..."`, so `../../seiji.db` gets nothing. `evidence.zip` holds the daemon run dir, which holds only the listed files and the manifest. |
| Owner only | Every tool and route finds the run by id and owner together. Another user's run fails with `no run "r_..." for you` (HTTP `404` on the downloads). A run that is still `running` is refused ("run r_... is still running"). |
| Response headers | File downloads, `evidence.zip` and `report.md` carry `Cache-Control: private, no-store` and `X-Content-Type-Options: nosniff`. The content type of a file comes from its extension. Only images, `text/plain; charset=utf-8` (`.txt`, `.log`, `.ips`) and JSON are shown inline; everything else, unknown extensions included, is an attachment (`Content-Disposition: attachment`). No extension maps to HTML, so a tenant file cannot become a page on Seiji's origin. `report.md` is generated Markdown (`text/markdown; charset=utf-8`). |
| Bounded reads | `get_run_artifact` reads at most the last 200 000 bytes of a large text file (`Pool::read_run_file`: a seek on disk, a range request to storage) and gives a download link for the rest. |

What the controls do not give:

- **Authorship.** The SHA-256s are computed by Seiji after the copy. They prove that a file did not change after Seiji stored it, not who wrote it. A process of the tenant account (the user's XCTest code, for example) can write any new file into its tenant run dir during the run, and it lands in the evidence. It cannot replace a file that Seiji wrote. Treat the tenant files of a run as a statement of its user, recorded by Seiji.
- **Image parsing.** Seiji decodes images in its own process, as the daemon account, with the `image` crate (PNG and JPEG only): the preview of `get_run_artifact`, from the daemon's copy of a tenant-written file, and every screenshot, from the PNG that the device tool wrote and the daemon read back as the account with `cat`. Both parse data that the tenant controls.
- **Download cost.** Each `evidence.zip` request builds a new zip with `ditto` (`zip` on Linux) in `<dataDir>/run/`; with `storage`, it first downloads the run's files there. Seiji has no cache and no rate limit for it.

### Typed text and payloads

- A `type` step writes its text to a daemon-owned file `<dataDir>/run/<uuid>.txt` (umask `077`). The daemon opens it and passes it as stdin to `axe type --stdin`, then deletes it after the step. The text is never an argument, so `ps` and the sudo log do not show it.
- A `push_notification` payload (JSON, at most 4096 bytes: "payload is N bytes; APNs allows 4096") takes the same path: `<dataDir>/run/<uuid>.apns` as stdin of `simctl push <udid> <bundle id> -`.
- Still on the command line: `run_flow` `env` values, `launch_app` `arguments`, `open_url` URLs, selector values of `tap` and `scroll`, and log predicates. Do not put secrets in them.
- AXe values use the `--key=value` form, so a value that starts with `-` never becomes a flag. Bundle ids, names, tags and XCTest filters are checked against fixed character sets before they reach a command.

### Secret redaction

A `type` step with `secret: true` is stored as `<redacted>` in the manifest's `input` and in its step record. Redaction covers the manifest only:

- The video and the screenshots show whatever the screen shows. A secure text field masks its text; a plain field does not.
- `app.log` holds what the app logs, and crash reports hold what the crash captured.
- Maestro flows and XCTest bundles have no redaction: their YAML, code and output are stored as they are.

For a run with secrets, use a secure text field, or turn off `record_video` and `capture_logs`.

### XCTest bundles are code

`run_xctest` runs a user's `build-for-testing` bundle with `xcodebuild test-without-building`. The test runner and the tests are native code that runs as the tenant account under `os_user`. Under `shared` it runs as the daemon account: it can read and write everything that `seiji` can, including the database, every user's builds and evidence, and the token hashes. It runs on the host's network, like a flow.

Set `xctest.enabled` to `false` to turn `run_xctest` off; it then fails with "run_xctest is turned off on this host (xctest.enabled)". Under `shared`, turn it off, or give tokens only to users who may act as the daemon account.

### Crash reports

`CRASHES_SCRIPT` copies, as the run's account, the files `<executable>-*.ips` in `$HOME/Library/Logs/DiagnosticReports` that are newer than the run's start. Under `shared` all users share the daemon account's folder, so a run can collect another user's crash report when the other app has the same executable name and crashed during the run. The executable name must be `[A-Za-z0-9 _.-]`, at most 255 characters, or Seiji does not search ("executable name ... is not safe to search for").

### AXe uses private APIs

AXe drives the simulator through Apple's private accessibility and HID frameworks. Apple does not support them. AXe is a third-party binary (MIT) that runs for every step as the tenant account, with the same rights as `simctl`. Install it from its Homebrew tap, keep `axe.bin` and its directory writable only by an admin, and run `seiji doctor <user>` after every Xcode or AXe update. A new Xcode can break AXe until AXe ships a fix. AXe and `recordVideo` as a tenant account through `exec-as` are not verified on a real host; `seiji doctor` checks both.

### `publicUrl` links

`listen.publicUrl` makes the links in tool results and in `export_evidence` absolute (`<publicUrl>/v1/runs/<run id>/...`). Without it they are server-relative. It must start with `https://` or `http://` ("listen.publicUrl must start with https:// or http://"); use `https://`.

A link is not a credential. Every download needs `Authorization: Bearer <token>` of the run's owner. A link in a pull request opens only for that user. To show evidence to reviewers, attach the downloaded `evidence.zip` or the files themselves. Never put a token in a link.

## Android and the shared adb server

Maestro hardcodes the adb server port 5037. So all Android emulators on the host, of every user, attach to one adb server.

- `adb devices` lists every user's emulators.
- Any local process that can reach port 5037 can send commands to any emulator through that server, for example `adb -s emulator-5602 shell`. The tenant account that owns the emulator process does not limit this.
- The serials are easy to guess: `emulator-<console port>`, from the small `android.consolePortRange`. Agents have no shell on the host, and Seiji sets `--device` on every Maestro call, so the main risk comes from other local accounts and processes.

If users must not reach each other's devices, offer only iOS: leave out the `android` section or set `capacity.android` to `0`.

> **Note:** Android on EC2 Mac (Hypervisor.framework on bare metal) is not verified.

## Simulators share one preferences table

Every iOS simulator on the host, of every account, keeps the change counters of its preferences in one POSIX shared memory object, `apple.sim.cfprefs.user.daemonv`. The simulator runtime fixes the name. `seiji serve` creates the object at startup with mode `0666`, because a simulator can keep its preference cache only when its account can write the object ([viewer-performance.md](viewer-performance.md#10-keys-took-seconds-on-the-simulators-of-every-account-but-one)).

So any local process can read and write the counters of every tenant's simulators. The counters hold no preference values. A process that writes them can make other tenants' apps reload their preferences more often, or miss a change until the next one. A process that reads them can see when a preferences domain changes in another tenant's simulator.

Before Seiji created the object, the first account that booted a simulator owned it with mode `0644`: every other account could read that account's counters, and only that account's simulators kept a preference cache.

## Uploads and downloads

| Path | Control |
|---|---|
| `POST /v1/apps` | Needs the token. Seiji counts the bytes while the body streams. Above `maxUploadBytes` (default 1 GiB) the response is `413` "upload exceeds maxUploadBytes (N bytes)". A broken stream gets `400` "upload failed: ...". An empty body gets `400` "empty upload". A missing `X-Filename` gets `400`. A partial file is deleted. |
| `install_app` with `url` | Seiji checks the lease first. The URL must be `https` ("only https URLs are accepted"). A redirect must stay `https` ("redirect to a non-https URL"), and at most 5 redirects are followed ("too many redirects"). The download has a 600 s timeout. Seiji counts the bytes while it streams and stops above `maxUploadBytes` ("download exceeds N bytes"). A partial file is deleted. |
| Count | A user keeps at most its `maxBuilds`, or `maxBuildsPerUser` (default 10) when its quota has none. Above it, an upload gets `429` and a download fails, both with "you already keep N builds, the limit is M; they expire Hh after upload". |
| File names | Every character outside `[A-Za-z0-9._-]` becomes `_`. Leading dots are removed. An empty name becomes `app`. A name cannot leave its directory. |
| Ownership | A build belongs to the user that uploaded or downloaded it. Other users cannot install it. |
| Retention | The reaper deletes builds `appRetentionHours` (default 72) after they arrive. |
| Install | iOS archives are unpacked (`ditto -x -k` or `tar -xzf`) as the tenant account inside the lease dir. The `.app` goes to `simctl install`. An `.apk` goes to `adb install -r -g`. |

Limits of these controls:

- Seiji does not restrict the download host. An agent can make the daemon fetch an `https` URL inside your network.
- The disk can hold up to the user's build limit × `maxUploadBytes` of builds for each user until retention deletes them. Builds do not count against the budget. Watch the free disk space.
- Evidence adds up to `evidence.maxBytesPerUser` for each user, kept `evidence.retentionHours`. The quota counts the finished runs and the byte budget that each running run reserves, so parallel runs cannot overshoot it together. A running capture still grows on disk until the run ends; only then is `app.log` cut and the budget applied.

## Builds and run files in storage

With a [`storage`](configuration.md#storage) section, builds and the files of ended runs live in an S3 bucket ([architecture.md](architecture.md#builds-and-run-files-in-storage)).

| Concern | Control |
|---|---|
| Who reads the objects | Only nodes, with their own credentials. No route hands out a bucket URL or a presigned link: the downloads stream from the bucket through the node, so every rule of [Recorded runs and evidence](#recorded-runs-and-evidence) holds as on one host. A run is found by id and owner together; only `manifest.json` and the paths it lists are served, and the objects' keys come from the row and the manifest, never from the request. |
| What goes in | Only what the daemon already kept: a build after its size check, and a run's files after `copy_out`, its byte budget and its manifest. A tenant never writes to the bucket. |
| Integrity | The manifest's SHA-256s cover the stored files as on disk. A run's files are uploaded before `manifest.json`, and the row names the prefix only after both, so a reader never sees a manifest whose files are not there yet. `evidence.zip` fetches only listed paths that are clean relative paths (`clean_relative`), so a changed manifest cannot write outside its scratch directory. |
| Credentials | From the AWS chain of the daemon account: environment, shared config files (static keys or a `credential_process`, such as IAM Roles Anywhere's `aws_signing_helper` with a certificate and key that only the daemon account reads), container, instance. Seiji keeps them in memory, never logs them, and never passes them to a device command. A `credential_process` runs as the daemon account, not as a tenant. |
| Transport | Signed URLs (SigV4) valid 15 minutes, over HTTPS; `storage.endpoint` may be plain HTTP only to a loopback address. The signature never carries the secret key. |
| Deletion | Retention deletes the objects before the rows; an object that is gone counts as deleted, and an item whose delete failed keeps its row for a later pass. `seiji user remove` does not delete the user's objects. |

The policy a node's role needs, and nothing more (`<prefix>` is `storage.prefix`). Seiji never lists the bucket; `s3:ListBucket` is there because without it S3 answers a read of a missing key with `403` instead of `404`, and Seiji takes only `404` as "missing". It has no prefix condition: S3 checks it for a read without a prefix, and it shows only key names, of objects every node may read anyway:

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": ["s3:PutObject", "s3:GetObject", "s3:DeleteObject"],
      "Resource": "arn:aws:s3:::<bucket>/<prefix>*"
    },
    {
      "Effect": "Allow",
      "Action": "s3:ListBucket",
      "Resource": "arn:aws:s3:::<bucket>"
    }
  ]
}
```

Keep the bucket's public access blocked and its objects owned by the bucket owner (ACLs off), with server-side encryption on. Add a lifecycle rule that deletes objects under `<prefix>apps/` and `<prefix>runs/` older than the longest retention (`appRetentionHours`, `evidence.retentionHours`) plus a margin: it catches objects that no node deleted, such as those of a removed user. Backups need their own, longer rule ([Backups of the store](#backups-of-the-store)).

Limits:

- **Every node reads every object.** Any node of the cluster can read every user's builds and evidence, as it already reads every row of the store. A node's root account or daemon account holds its credentials.
- **No per-user isolation in the bucket.** The policy is per node, not per user; the owner check is Seiji's.
- **A removed user's objects stay** until the lifecycle rule.

## Backups of the store

With `storage`, the nodes put a backup of the whole store into the bucket every hour ([`backup`](configuration.md#backup)): `<prefix>backups/…/<hh>-<node>.sqlite.gz`, the SQLite database compressed with gzip, and its SHA-256 beside it.

| Concern | Control |
|---|---|
| What a backup holds | Every row of the store: the users with their token SHA-256s, the whole usage ledger, the runs' index, the nodes, the join tokens' secret SHA-256s, the certificates issued to nodes and the deny list, the rollouts. No plaintext token, no private key (the CA and node keys are files on the hosts, never in the store), no build or evidence file. A token hash cannot log in, but it lets whoever reads it test guesses offline; with 256-bit random tokens that is not practical, so a leaked backup is a leak of the ledger and of who the users are, not of their tokens. Treat a backup like the database: whoever reads one reads every user's usage. |
| Who reads them | The nodes, with the policy of [Builds and run files in storage](#builds-and-run-files-in-storage); the bucket stays private (public access blocked, ACLs off). No route serves a backup: `GET /v1/admin/backups` lists keys, sizes and SHA-256s only. Give an operator's restore credentials `s3:GetObject` on `<prefix>backups/*` only, and only for a restore. |
| At rest | Server-side encryption of the bucket (SSE-S3, or SSE-KMS with a key whose policy admits only the nodes' role and the restore role). Seiji does not encrypt the file itself. |
| Integrity | The SHA-256 beside each backup, and the row in `backups`, let `seiji cluster restore` refuse a damaged file. The checksum is no signature: whoever can write the bucket can replace both. A node checks that a backup decompresses into a whole SQLite database before it uploads it. |
| Deletion | The node that took a backup deletes those older than `backup.keepDays` (object, checksum, row). A restore brings back the backups' rows of the restored store only; later backups stay until a lifecycle rule on `<prefix>backups/`, longer than `backup.keepDays`, deletes them. To keep backups that a compromised node cannot delete, turn on S3 Versioning with a noncurrent-version expiry, or Object Lock, on the bucket. |
| Restore | `seiji cluster restore` runs only on a host, as the daemon account, never through the admin API; `seiji cluster run-control --restore` runs it in the control node's container, from the container's environment or arguments, which only who can change the workload sets. It loads only into an empty store, so it never overwrites one. The restored store has the backup's state: a token rotated after the backup works again, a node removed after it is off the deny list, and a join token used after it can be used again ([install.md](install.md#restore-the-store-from-a-backup) says what to do about each). |

## The viewer

The viewer shows a lease's screen live in a browser or in Tern, and can send input to it. Its code is in `src/viewer.rs`. [tern.md](tern.md) covers its use, [mcp.md](mcp.md#viewer-routes) its routes, [configuration.md](configuration.md#viewer) its keys.

### Ticket and cookie

1. The lease's owner asks for a viewer link with the bearer token: `share_screen` (view-only by default) or `POST /v1/leases/{lease_id}/viewer` (control by default). The lease must be the caller's, `ready`, and iOS. An admin (a name in `adminUsers`) can also ask for a link to any user's lease with `POST /v1/admin/leases/{lease_id}/viewer` (view-only by default). That lease must be `ready` and iOS, and its user must exist and not be disabled. Seiji logs every admin link with the admin, the user, the lease and `control`.
2. Seiji returns `/view/open/<ticket>`. The ticket is 64 random hex characters, lives 60 s and works once.
3. `GET /view/open/{ticket}` removes the ticket and makes a viewer session: a session id (32 hex) and a secret (64 hex). Seiji keeps only the SHA-256 of the secret, in memory. It answers `303` to `/view/s/{sid}/` and sets `seiji_view=<secret>; Path=/view/s/<sid>; Max-Age=<sessionHours × 3600>; HttpOnly; SameSite=Strict`, plus `Secure` when the node's `publicUrl` (`cluster.publicUrl`, else `listen.publicUrl`) starts with `https://`. A used or expired ticket gets a `401` HTML page. In a cluster the lease's home node makes the ticket and the link on its own `publicUrl`, so the session lives on the node that runs the device.

A viewer link is a credential for 60 s: the first person who opens it gets the session. Send it only to the person who should watch. The cookie is scoped to one session path, so it reaches no other session and no `/v1` route.

### What each request checks

Every `/view/s/{sid}/...` request checks, in order: the session exists, it has not expired, the cookie's secret matches the stored hash, the user exists and is not disabled, for an admin's link to another user's lease the admin exists, is not disabled and is in `adminUsers`, and the lease is still that user's and `ready`. An admin's link to their own lease is the owner's session like any other. `adminUsers` changes only with a restart, which ends every session. The page's WebSocket (`/view/s/{sid}/ws`) is checked the same way when it opens and again every 2 s while it is open; a failed check closes it with `4401` (open a new link) or `4410` (the device is gone). Errors are JSON `{"error": {"code", "message"}}`:

| Status | `code` | Cause |
|---|---|---|
| `401` | `expired` | No session, a wrong secret, an expired session, or a removed or disabled user or admin. Open a new link |
| `410` | `gone` | The lease was released, is booting, or is being released |
| `409` | `busy` | Input only: a run or another viewer's gesture holds the device |
| `403` | `view_only` | Input in a view-only session |
| `403` | `cross_origin` | A WebSocket whose `Origin` names another host |
| `429` | `full` | The lease already has `viewer.maxViewersPerLease` streams |
| `400` | `bad_request` | A bad message on the WebSocket |

A session ends at `viewer.sessionHours` or with its lease, whichever comes first. `seiji user disable` and `seiji user remove` end it within 2 s, for the lease's user and for the admin who asked for the link. Sessions and tickets live in memory: the reaper prunes expired ones every 15 s, and a daemon restart ends them all.

### Input

- Input travels on the page's WebSocket. Its upgrade request must carry an `Origin` that names this host (the `Host` header), else `403` `cross_origin`: a page on another site cannot open it with the person's cookie. `SameSite=Strict` keeps the cookie off cross-site requests too. A request without `Origin` does not come from a browser page, and it still needs the cookie.
- A view-only session (`control: false`) gets `view_only` for every input and preset change.
- Input takes the lease's operation lock, like a tool call. It waits up to 1 s, then fails with `busy`. A touch holds the lock from down to up; a finger left down 10 s, or when the page goes away, is lifted. So a person cannot interleave input with a run's steps.
- Touches, keys and buttons go to the lease's `seiji-sim` helper as JSON lines on its stdin. The daemon writes those lines itself from checked numbers and names (points within 0–1, a HID usage, modifier usages 224–231, `home` or `lock`); nothing a person types reaches them.
- Typed text (`type` and `paste_and_type` inputs) goes to `axe type --stdin` through a daemon-owned scratch file in `<dataDir>/run/`, deleted after the input, as in [Typed text and payloads](#typed-text-and-payloads). It is never an argument.
- The `paste` input puts text on the simulator clipboard through `axe clipboard copy --stdin`, also via a daemon-owned scratch file as stdin, then sends Cmd+V through the helper. It is never an argument.
- Every AXe, simctl and `seiji-sim` command runs through `Runner` as the user's account.

### The stream

`seiji-sim` runs as the tenant, so its output is untrusted, like any file a tenant writes. The daemon reads only its framed messages, at most 4 MiB each, and ends the stream on anything else; the shared buffer of a lease holds at most 32 of them. A `format` must have an `avc1.` codec of six hex digits, sizes of 2–8192 and a base64 record of at most 4 KiB. Frames go only to the viewers of that lease, who see that screen anyway, and to its session recording while recordings are on; the browser's own H.264 decoder parses them, as it parses any video, and the recording copies them into an MP4 file without parsing more than their length prefixes. The helper's stderr goes, line by line, only to the viewer trace and the session recording while they are on: each line cut at 1000 bytes, control characters dropped, a JSON string in a file only an admin downloads; lines that come faster than the daemon takes them are dropped, never queued. A page that reads nothing for 5 s is closed, and its queued input is dropped, so a revoked session stops reaching the device even when its socket stalls.

### Session recordings

[Session recordings](mcp.md#session-recordings) are off by default; an admin turns them on (`viewer.recording.enabled`, or `PUT /v1/admin/viewer`).

- **What they hold.** The screen of every watched lease, as its viewers saw it, and where every touch was. Like the stream, the video shows whatever the app shows. They never hold typed or pasted text or key codes: an input keeps its kind, its times and, for a touch, its point.
- **Who reads them.** Only an admin, through `GET /v1/admin/recordings/…`, which serves a fixed set of file names (`video-N.mp4`, `events.jsonl`, `spans.jsonl`, `app.log`, `meta.json`) from a directory named by a checked id (`rec_` and 12 hex digits). On disk they are `<dataDir>/recordings/<id>/`, mode `0700`, files `0600`, owned by the daemon account.
- **Who is told.** Every page of a recorded lease shows **● Recording** in its status bar. An agent that drives the device through MCP sees no sign.
- **The app's log.** The daemon reads it with `get_logs`'s command (`simctl spawn … log show`, through `Runner` as the user's account) once a minute, without the lease's op lock: it only reads, and holding the lock would stall the viewers' input.
- **Spans leave the host only on purpose.** With `viewer.recording.otlpEndpoint` set, the spans (inputs with their touch points, stalls, the lease, its user and model) go to that collector, over HTTPS when the URL says so. Point it only at a collector you trust with them.
- **They are bounded.** `viewer.recording.maxBytes` caps them all; the reaper deletes each one `viewer.recording.retentionHours` after it ended.

### WebRTC

With `viewer.webrtc.enabled`, a page can take the stream and send its input over WebRTC ([configuration.md](configuration.md#webrtc)). The code is in `src/viewer/rtc.rs` (the `str0m` crate).

- **Signaling is the session.** The page sends its offer on its own WebSocket, which passed every check above, and the answer goes back only there. Seiji is ICE-lite: it never connects out, it answers on the port it bound for that session.
- **Only that page connects.** The answer carries a random ICE password and the DTLS certificate's fingerprint. A peer without them fails the STUN check or the DTLS handshake. Video goes over SRTP and input over SCTP in DTLS, both encrypted.
- **Same input rules.** Input on the data channel goes into the same queue as the WebSocket's, under the same op lock and checks; a view-only session gets `view_only` (on the WebSocket) for it. The channel takes input and pings only, not presets.
- **It ends with the session.** A WebRTC session ends when its WebSocket closes, when a new offer replaces it, when its peer disconnects, or after 15 s without connecting. Its port is free again then. One page holds at most one port; the range caps them all.
- **Exposure.** The ports in `viewer.webrtc.ports` answer only STUN with the right password, then DTLS. Allow them only from the networks your pages are on.

### The page

The page and its assets (`/view/assets/viewer.js`, `/view/assets/viewer.css`, and the [viewer diagnosis](mcp.md#the-viewer-diagnosis)'s `diag.js` and `probe.html`) are embedded in the binary. The assets need no session: they hold no data. The page carries:

- `Content-Security-Policy: default-src 'none'; img-src 'self' blob:; script-src 'self'; style-src 'self'; connect-src 'self' wss://<host> ws://<host>; base-uri 'none'; form-action 'none'; frame-ancestors 'none'`, where `<host>` is the request's `Host` (not every browser counts a WebSocket to the same host as `'self'`)
- `Cache-Control: no-store`, `Referrer-Policy: no-referrer` and `X-Content-Type-Options: nosniff`

No inline script runs, and no other site can frame the page.

The diagnosis (a developer tool) adds two messages to a session with control. `diag_open` opens one fixed URL on the device, the probe page on this server's loopback port: the page gives no part of it, and it goes through `Runner` as the user's account like any `open_url`. `diag_report` appends the page's report to `<dataDir>/viewer-diag.jsonl` (mode `600`, at most 16 MiB) for `GET /v1/admin/viewer/diag`, which only an admin reads. A report holds what the page measured of its own run, and the browser's user agent; the probe shows nothing but its own counters.

### What the viewer does not give

- **No `Secure` cookie over plain HTTP.** Without an `https://` `publicUrl` of the node (`cluster.publicUrl`, else `listen.publicUrl`), the cookie lacks `Secure`, and the browser sends it over plain HTTP too.
- **A person with control acts as the user.** Taps and typing reach the user's device and app like the agent's own steps. They are not recorded as a run. Share view-only links unless the person must drive.
- **An admin sees every device.** An admin can watch any user's screen, and with `control: true` drive it as that user. The user is not told. Only the log line records it. Keep `adminUsers` short.
- **The stream is the screen.** Whatever the simulator shows, passwords in plain fields included, reaches every viewer, and a session recording while recordings are on.

## Tunnels (`seiji forward`)

`seiji forward` lets a lease's device reach a port on the developer's machine, such as Metro on `8081`. The client opens a WebSocket to `GET /v1/leases/{lease_id}/forward` with its bearer token. The server listens on a new port on `127.0.0.1` and carries each connection to it over the WebSocket. Its code is in `src/forward.rs`. [apps.md](apps.md#how-the-tunnel-works) shows the flow, [mcp.md](mcp.md#get-v1leaseslease_idforward) the route and the frames, [configuration.md](configuration.md#forward) the keys.

### What the tunnel can reach

| Side | Reach |
|---|---|
| Developer's machine | Only the one port given to `seiji forward`, on `127.0.0.1`, then `::1`. The server sends connection ids and bytes, never an address or a port, so it cannot reach any other port of the machine or its network. |
| Seiji host | A port on `127.0.0.1` that the OS picks. Nothing is bound on another interface. On macOS, the loopback is shared by every account on the host, so any local process can connect to the port. |
| Admission | The bearer token of the lease's owner. The lease must be the caller's and `ready`. At most `forward.maxPerLease` tunnels per lease (default 4). Each tunnel has its own port and its own WebSocket; a tunnel belongs to one lease, and a lease to one user. |
| Lifetime | Until the client closes, the WebSocket breaks, the lease ends or the server stops. The tunnel's cancellation is a child of the lease's, so a release closes its port. |
| Cluster | A lease of another node gets `307` to `<home node publicUrl>/v1/leases/<lease id>/forward` with `Seiji-Home-Node: <node id>`, after the owner check. `seiji forward` follows only a `307` or `308` with that header, at most 3 times, with the same bearer token; it refuses `wss` to `ws`, and plain http to another host, so the token never leaves TLS once it leaves the host. Any other redirect, such as an auth proxy's `302` to an identity provider, ends the call: the token goes nowhere else. The home node's `publicUrl` comes from its row in the replicated store, which only nodes write. |

### The shared loopback

Seiji does not filter connections to a tunnel's port by account. While a tunnel is open, any local process on the host that finds the port can connect to it: another tenant's agent, a test, or an app in another tenant's simulator. That process then talks to the developer's dev server as the device would. It can load the JavaScript bundle and anything else the dev server serves. Under `os_user` isolation too, the tenant accounts share this loopback.

Mitigations:

- A tunnel exists only while `seiji forward` runs. Stop it when you are done.
- The port is a new ephemeral port for each tunnel, chosen by the OS, so it is not fixed or known in advance. A local process can still scan for it.
- Serve nothing secret from a dev server that you forward.
- An operator turns tunnels off with `forward.enabled: false`. The route then answers `403`.

### Activity

An open tunnel restarts its lease's idle timer every 60 s, so the lease is not released for idling while the tunnel is open. `maxLeaseMinutes` and the budget still apply, and the reaper ends the lease, and with it the tunnel, as usual.

## The cluster CA and the node API

A cluster's nodes talk to each other over the node API (`/node/v1/…`, [cluster.md](design/cluster.md)). The network is not the boundary: every node-to-node connection needs mutual TLS with the cluster CA. A host that gets onto the node network (a stolen overlay credential, a guest on the LAN) still cannot talk to a node.

| Part | Where it lives | What it does |
|---|---|---|
| Root CA (`root-ca.pem`, `root-ca-key.pem`) | The certificate on every node (`cluster.nodeApi.caFile`); the key offline, with the operator | The only issuer a node trusts. Path length 1: it signs only CAs that sign node certificates. Valid 10 years. Its key signs a new enrollment CA and nothing else. |
| Enrollment CA (`enrollment-ca.pem`, `enrollment-ca-key.pem`) | The node with `cluster.enrollment`: the cluster's first node, a control node by default ([Which nodes hold the enrollment CA](#which-nodes-hold-the-enrollment-ca)) | Signs node certificates. Path length 0: it cannot make another CA. Valid 2 years; it can be replaced without touching the nodes, because they trust the root. |
| Node certificate (`cluster.nodeApi.certFile`, `keyFile`) | Each node; the key never leaves it | CN and a DNS name are the node id; the other names are the node's hosts. Client and server authentication. Valid 30 days, with a random 128-bit serial. |
| Deny list (`revoked_certs`) | The replicated store | Serials of revoked node certificates. |
| Store CA (`store-ca.pem`, `store-ca-key.pem`) | The certificate on every node (`store.caFile`); the key next to the enrollment CA | A root of its own, apart from the cluster root: the only issuer `rqlited` and the store's client trust. Path length 0. It signs store certificates. |
| Store certificate (`store.certFile`, `store.keyFile`) | Each `active`, `draining` or `lost` node; the key never leaves it | Names like the node certificate; valid 7 days (`ca::STORE_DAYS`), renewed 4 days before its end (`ca::STORE_RENEW_DAYS`). `rqlited`'s certificate on its HTTP API and between nodes, and the client certificate of the store's client. |

`seiji cluster ca init` makes the root, the enrollment CA and the store CA ([cli.md](cli.md#seiji-cluster-ca-init)). It writes the keys with mode `600` and never overwrites a file.

### The store CA

The replicated store holds every user's token hash and every lease, and Raft decides who votes. So `rqlited` must take no request, and no Raft connection, from a node that is not admitted. A node certificate is not enough for that: a `pending` node holds one (and so does whoever used a stolen join token), and `rqlited` does not read the deny list. So the store has its own trust:

- **Its own CA.** `rqlited` trusts only the store CA (`-http-ca-cert`, `-node-ca-cert`) and shows a store certificate; the store's client trusts only the store CA (`store.caFile`) and shows the node's store certificate. The store CA is not under the cluster root, so a store certificate opens no node API either.
- **Only for an admitted node.** A store certificate is signed only for a node that is `active` or `draining`, read from the store at each request (or, while the store does not answer, from the signer's last read of it, below): in the enrollment answer of a node that joins `active`, in the answer of `POST /node/v1/admission` once an admin approved a pending node, and at `POST /node/v1/store-cert`, on the node API (which also renews one for a `lost` node, so a node that comes back can write its heartbeat and rejoin). A pending node's enrollment answer has none, and its requests get `409` until it is approved; a `removed` node gets `403`.
- **Short-lived.** A store certificate lasts 7 days. `seiji serve` checks it every hour and renews it once fewer than 4 days are left: a node that holds the store CA signs its own, any other asks a node that holds it (active or draining), over the node API. So a node that is removed, and cooperates, loses the store within 7 days, even when its `rqlited` still runs and nothing closes its ports. The store key stays the same across renewals; `rqlited` and the store's client take the new certificate without a restart. The margin lets a cluster that was down for a few days come back on its own.
- **Without the store.** A signer reads each node's state from the store, and writes every node's id, state and addresses to `admitted.json` in its TLS directory at each read (every hour, and at each request). When the store does not answer (a cluster that was down so long that its certificates expired has no Raft quorum), it decides from that file. A node that was off longer finds its store certificate expired: `seiji serve` renews it before it opens the store, from the nodes listed in `enrollers.json` (written at the join, updated at each renewal), over the node API with its node certificate. When nothing else works, [`seiji cluster store-cert`](cli.md#seiji-cluster-store-cert) signs one by hand on a host that holds the store CA ([troubleshooting.md](troubleshooting.md#every-store-certificate-expired)).

What the node API checks:

1. **At every TLS handshake** (TLS 1.3 only): the peer's certificate chain must lead to the root, for client authentication, at the current time (`rustls`' `WebPkiClientVerifier`). A peer without a certificate gets the `certificate_required` alert; a certificate from another CA fails the chain check.
2. **Then the deny list:** a certificate whose serial is in `revoked_certs` gets the `certificate_revoked` alert. Each node reads the list at start and again every 5 s, so a revocation reaches every node within 5 s plus the store's replication. The check runs at the handshake only: a connection that is already open stays open until it closes.
3. **The version header:** every request needs `Seiji-Node-Api: 1`. Without it, or with another version, the node answers `400` and handles nothing. Every response carries the header too.
4. **The peer's node id** comes from the CN of its verified certificate. Handlers see it; nothing in a request can claim another node id.
5. **The peer's node state, on the lease routes.** `POST /node/v1/leases/{id}/boot` and `…/call` act for users, so they answer `403` unless the peer's row in `nodes` is `active` or `draining`: a `pending` node (it waits for approval), a `removed` one and a node without a row hold a valid certificate yet boot nothing and reach no lease. The row is read at each request, so an approval or a removal counts at once. They also answer `403` to a connection whose certificate went on the deny list after its handshake, even when the node id is in use again (a node that joined anew). `/node/v1/ping`, `/node/v1/renew` and `/node/v1/admission` stay open to a pending node, so it can be checked, keep its certificate and learn when it is approved.

The client end (`node_api::Client`, and `Peers` for routing) trusts only the root. On each connection it checks the peer's certificate against it and the address it dialed, then checks that the certificate names the node it meant to call (its CN) and that its serial is not on the deny list. So a node of the cluster cannot answer for another one, even at that node's address. The client is made again when the deny list grows or this node's certificate changes, so no pooled connection outlives a revocation. It shows the node's own certificate.

What a node asks another for, and what the other checks:

| Route | The asking node | The home node |
|---|---|---|
| `POST /node/v1/leases/{id}/boot` | Checked the bearer token and placed the lease; sends the user id, the platform and the model | Reads the user again; runs today's admission (the user's checks, budget, concurrency, its own state and capacity, in one store request), its own tenant account lookup and its own ports |
| `POST /node/v1/leases/{id}/call` | Checked the bearer token and resolved the lease with the owner check (`Pool::resolve`); sends the user id and the request (a lease tool and its arguments, a viewer link, a screenshot) | Refuses a removed or disabled user and a lease of another node; runs today's code, which resolves the lease with the owner check again. An admin viewer link checks `adminUsers` again |

A request's arguments cross the node network inside the node API's TLS, the text of a `type` step with `secret: true` included; they reach the evidence only through the home node's usual redaction. A path id that is not `l_<12 hex>` gets `400`.

What a compromised node can do: every node is trusted with every user. A node checks a user's bearer token and then asks other nodes to act for that user, so whoever controls a node (its daemon account, or its `keyFile`) can act as any user on any node, as a compromised daemon can on one host today. It cannot make certificates for other nodes: that takes the enrollment CA's key. Revoke its certificate (put its serial on the deny list) and the other nodes refuse its next handshakes. The root helpers do not change: they never read the config, the store or the node's key.

Whoever holds the enrollment CA's key can add nodes, so its file, and the account or secret that can read it, are as sensitive as root on a node. Whoever holds the root CA's key can make a new enrollment CA; keep it offline.

## Joining a cluster

A new host joins with one command that an admin prints with [`seiji cluster token create`](cli.md#seiji-cluster-token), and the join token, which the command reads from stdin:

```sh
sudo seiji node join https://control-1.example.internal:4782 --control control-1 --ca sha256:<hex> --token -
```

Three things make it safe: the **join token** says the host may join; the **CA pin** and the **control node's id** say the host talks to this cluster's control node.

- **The join token** is `sjn_`, a 12-hex id, `_`, and 32 random bytes in URL-safe base64. The store keeps only the SHA-256 of the secret, with what the node becomes (role, voter or read-only replica, labels), its uses (1 by default, at most 100), its expiry (1 hour by default, at most 30 days), whether an admin must approve the node, and who made it. It is shown once, apart from the command. `seiji node join` takes it from stdin (`--token -`, a prompt without echo on a terminal) or from a file of mode `600`, and refuses a token given on the command line (`join::read_token`), where every account of the host could read it.
- **The CA pin** is the SHA-256 of the cluster's root CA certificate (`cluster.nodeApi.caFile`). The joining host trusts no other CA for this connection, public CAs included: the enrollment endpoint sends its certificate, the enrollment CA and the root, and the host accepts the connection only when one of them hashes to the pin, and the chain under it is valid for the URL's host. The answer's root must hash to the pin too.
- **The control node's id** (`--control`) must be the node id the server's certificate names. Any node of the cluster has a certificate under the same root; this check keeps another node, one that could reach the URL's address, from taking the token. A wrong pin, a server of another cluster or another node fails the TLS handshake, so the token is never sent.
- **The key stays on the host.** The host makes its key pair and sends a certificate request. The control node signs it with the enrollment CA, for the node id and the hosts of the addresses the host gave, for 30 days.

### The enrollment endpoint

`POST /node/v1/enroll` runs on a listener of its own (`cluster.enrollment.listen`), not on the node API's. A joining host has no certificate yet, and the node API requires one at the TLS layer before any route runs; giving the node API optional client certificates would leave the routes that act for users (lease operations, boots) one missing check away from anyone on the node network. So the node API keeps refusing every handshake without a cluster certificate, and the enrollment listener is server-only TLS (1.3) that serves this one route and answers `404` to any other. It takes a JSON body: the token, the node id (`seiji node join` takes it from the host name when none is given), the certificate request, host facts and the node's `host:port` addresses. Its checks, in order:

1. The token, with one store read: it must exist, match, not be expired and have a use left. Anything else is `403` `the join token is not valid: unknown, wrong, expired, used up or revoked`, the same answer for each, so a caller learns nothing about which. Nothing else runs for a caller without a valid token: no signature, no other read.
2. The body: a valid node id (as `cluster.nodeId`), at least one address, each `host:port` whose host is an IP address or a DNS name without a wildcard (`400`), and not the enrollment endpoint's own host (`409`); then the certificate request, whose signature the CA checks (`400`).
3. One store request: the token again (a use may have gone since the first read); no node of that id may exist unless it is `removed` (`409`); no node that is not `removed` may be named like one of the new node's hosts or its id, or advertise one of them (`409`), so no certificate names another node's host; then it takes one use, writes the node's row (`pending` when the token needs approval, else `active`, with the token's voter flag) and records the certificate's serial in `node_certs`. A refusal or a failure before this request leaves the token as it was. Two hosts with the last use of a token at once: one joins.
4. The answer: the certificate chain, the root CA, the node id, role and labels, the other nodes' addresses and the model catalog. Only an `active` node also gets its admission: its voter flag, the Raft addresses of the store's voters, the users' names and tenant accounts, and a store certificate for the store key it sent ([The store CA](#the-store-ca)). A `pending` node gets them from `POST /node/v1/admission` on the node API once an admin approved it (`409` until then). The answer has no token, no key and no secret.

At most 16 enrollment requests run at once (more get `503`), each for at most 30 s, with a body of at most 64 KiB; a TLS handshake has 10 s. A failure of the control node (a CA file it cannot read, a store error) answers `500` `the node failed; its log says why`: the details are in the control node's log, not in the answer to a caller it does not know yet. The endpoint has no rate limit beyond that: a token is not practical to guess. Add one at the network edge if the port is exposed widely.

### What a stolen join token allows

Until it expires, is used up or is revoked, a join token lets whoever holds it join as a node: a node is trusted with every user ([The cluster CA and the node API](#the-cluster-ca-and-the-node-api)). It does not give an admin token, a user token or another node's certificate, and it cannot get a certificate for another node's host. Keep tokens short-lived and single-use. With `--approve` the node joins `pending`: it holds a certificate, but gets no Raft join list, voter flag or user list, takes no lease, and the node API refuses its lease requests (it cannot act for any user), until an admin runs `seiji cluster approve`; an admin who sees an unexpected node in `seiji cluster nodes` can remove it first. A pending node does read the catalog and the peers' addresses from its enrollment, and can ping, renew and ask for its admission.

### Renewal and removal

- **Renewal** runs on the node API, with mutual TLS: `POST /node/v1/renew` with a new certificate request, on a node that holds the enrollment CA. The node id is the one the caller's verified certificate names; the new certificate names it and the hosts of the node's row. The store refuses a renewal for a node that is `removed`, with a certificate on the deny list, or whose hosts another node has, in the same request that records the new serial. `seiji serve` renews when less than 10 days are left, with a new key: it writes the key to `<keyFile>.next` (mode `600`), then the certificate, then renames the key over `keyFile`. A crash in between leaves the old pair or the new certificate with its key in `.next`, and the next start puts the matching key in place (`join::finish_key_swap`), so the node keeps a working pair. A node that holds the enrollment CA signs its own.
- **Removal** (`seiji cluster remove`): in one store request the node becomes `removed` and every serial in `node_certs` goes on the deny list, so its current and older certificates are refused at their next handshake. With rqlite, the node then leaves the Raft cluster. Removal refuses the last Raft voter, and drains a node that still holds leases instead. A certificate signed outside the enrollment endpoint and renewal (for example by hand with `src/ca.rs`) is not in `node_certs`; revoke its serial with `Store::revoke_cert`. Removal cuts off a node that cooperates: no node renews its store certificate, and `seiji node leave` stops its `rqlited`. It does not cut off a compromised node at once: `rqlited` does not read the deny list, so the node's store certificate opens the store until it expires (at most 7 days), and with it the node can write any row, for example take its serials back out of `revoked_certs`, set its own state back to `active`, or make join tokens. Against a node you do not trust any more:
  1. Block ports 4001 and 4002 to the node on every node that runs `rqlited` (host firewall, Gateway policy or tailnet ACL), before anything else.
  2. Run `seiji cluster remove <node>`.
  3. Audit `nodes`, `join_tokens`, `revoked_certs` and `users` for changes the node made (`seiji cluster nodes`, `seiji cluster token list`, `seiji user list`, and the table `revoked_certs`), and revoke what it added.
  4. To revoke its store certificate for good, rotate the store CA (see [Known limits](#known-limits)).

### Which nodes hold the enrollment CA

Each node with `cluster.enrollment` holds the enrollment CA's key and the store CA's key, in `<config dir>/cluster/enrollment-ca-key.pem` and `store-ca-key.pem`: files of the daemon account, mode `600`, in a directory of mode `700`. Tenant accounts cannot read them. `seiji cluster init` puts them on the cluster's first node, whatever its role; no other command copies them. A node that joins with `seiji node join` never gets them: it renews its certificates through a node that has them. Whoever reads the store CA's key can sign a store certificate and reach the store directly. A control node in a container reads both keys from its secret instead ([The control node in a container](#the-control-node-in-a-container)).

- **On a control node** (the default plan): the key sits on a host that runs no tenant code.
- **On a device node** (a cluster that starts on a device node, `cluster init --role device`): the key sits next to tenant accounts and their code: flows, XCTest bundles, apps. Under `os_user` they run as other accounts and cannot read it; under `shared` they run as the daemon account and can. Whoever reads it can add nodes, and a node is trusted with every user. It is a trade-off: a cluster without a control node needs no other host, but its enrollment CA is only as safe as that device node's daemon account. Use `os_user` there, or move the enrollment to a control node: join a control node, give it `cluster.enrollment` with the CA files, and remove them from the device node.

## The root commands of a node

`seiji cluster init`, `seiji node join` and `seiji node leave` set up and undo a node ([cli.md](cli.md#seiji-cluster-init)). They are new root commands, so this section reviews them. Their code is in `src/host.rs`. An admin runs them with sudo; sudoers never grants them to the daemon account, and `seiji` cannot start them. They refuse to run without root.

**What root does, and what it leaves to the daemon account.** Root writes the node's files, installs and removes the services and creates tenant accounts. It does nothing on the store itself and never reads the node's key after it wrote it: what needs the store runs as `seiji`, in a child process of the same binary with the daemon account's uid and gid (and no other group), a cleared environment, `/` as its directory and a session of its own (`setsid`), so it has no controlling terminal: it cannot push input into the operator's terminal (`TIOCSTI`). That covers `seiji user add` (the first admin), `seiji cluster import` (a device host's `seiji.db`), `seiji cluster remove` (`node leave`) and `seiji doctor --cluster`. Their output, the admin's token included, reaches the person who runs the command and nothing else.

**What each command writes, as which owner.**

| Command | Writes | Owner, mode |
|---|---|---|
| `cluster init` | `<config dir>/ca/`: the cluster CA of `seiji cluster ca init`, without the enrollment and store CA keys | root, `700`; keys `600` |
| `cluster init`, `node join` | `<config dir>/cluster/`: root CA, node certificate and key, store CA, store certificate and key, `enrollers.json`; on `init` also the enrollment CA, its key and the store CA's key | made as root (`700`), each file created new with its mode and owner `seiji`, then the directory given to `seiji` |
| `cluster init`, `node join`, `node leave` | `seiji.json`: the `cluster` and `store` sections added (`init`, `join`) or taken out (`leave`), through `.seiji.json.new` and a rename | root, `644` |
| `cluster init`, `node join` | the `rqlited` service and the daemon's (launchd plists in `/Library/LaunchDaemons`, systemd units in `/etc/systemd/system`; the daemon's comes from `deploy/`, with `ReadWritePaths=` set to the node's TLS directory and `dataDir`) | root, `644`; both run as `seiji` |
| `node join` (and `init` for its admin) under `os_user` | tenant accounts, as `seiji tenant provision` | see [Root helper invariants](#root-helper-invariants) |
| `node leave` | deletes `<config dir>/cluster/`, the services, and `<dataDir>/rqlite` unless `--keep-data` | |

**What they read and trust.**

- **`seiji.json`, like `seiji tenant provision`.** They read the existing config to add or take out the two sections, and take `dataDir` and `isolation` from it. Keep it root's, as the install docs do. A `dataDir` from a config the daemon could change reaches only `rqlited`'s data path (it runs as `seiji` anyway) and `node leave`'s deletion of `<dataDir>/rqlite`, which it refuses unless that is a directory the daemon account owns: root deletes nothing the daemon could not delete itself.
- **The config's directory must be root's alone.** They refuse to write when it is not owned by root or is writable by its group or others, and when `cluster/` or `ca/` exists already. Root creates `cluster/` new in that directory and creates each file new (never through an existing file or symlink), so the daemon account cannot redirect a write of root's. The directory goes to `seiji` only once its files are written.
- **The join token** comes from stdin or a file, never the command line (`join::read_token`). The file is opened without following a symlink and checked on the open handle, which it is then read from: a regular file, owned by root, by the account that runs the command or by the one that ran sudo (`SUDO_UID`), and of mode `600` or stricter. It goes only to the enrollment endpoint that passes the pin and the control node's id ([Joining a cluster](#joining-a-cluster)), and is not stored on the host.
- **The control node's answer** decides the node id, role, labels, the Raft join list, the store certificate and the users. Root writes the certificates and root CA it gets (the root's pin is checked; the store certificate must name the node), and stops the join before anything starts when the answer does not fit:
  - every Raft address must be `host:port` with an IP address or a DNS name, since it goes into `rqlited`'s service file; and no service file takes an argument with a control character (a newline would start a directive of its own);
  - every user name must be a valid user name, and its tenant account must be exactly the one this host's `isolation.userPrefix` gives it, with no more users than this host's `seats`. Root then provisions those accounts, as `seiji tenant provision` does (which refuses an existing account that is not already a tenant). So a compromised control node cannot make a joining host create accounts of its choosing, or take over a person's account.
- **Address discovery** runs `tailscale ip -4` and `tailscale status --json` (the Tailscale CLI of an admin's install, by absolute path) as root, and reads the interface addresses. The result only becomes the node's `advertise`; it must be an address this host can listen on now.
- **`rqlited`** comes from `--rqlited` (default `/usr/local/bin/rqlited`). The service runs it as `seiji`; install it root-owned.

**What they cannot do.** They never run the daemon or `rqlited` as root, never put a token or a key on a command line or in a service file, and never change sudoers. The node's key is made on the host and never leaves it.

Tests: `tests/join.rs` runs `cluster init`, then `node join` and `node leave`, in one process with fake services and accounts, the real enrollment, a real `rqlited` with this TLS when `SEIJI_TEST_STORE=rqlite`, and the CLI as the daemon account's child: a pending node starts nothing until it is approved, its node certificate is refused by `rqlited` and it gets no store certificate; after approval it gets one and joins; a token on the command line is refused; and a node that left is removed, refused at its next handshake and gets no store certificate. Unit tests cover the token file (no symlink, a regular file), the account names, the Raft addresses, the service file quoting and `ReadWritePaths=`. On Linux, CI also runs `sudo seiji cluster init --role control` and `sudo seiji node join` on a runner with systemd (`.github/control-smoke.sh`): the units, the root-owned files and the children as `seiji` are real there. launchd, a Mac and `os_user` tenants across a join are not exercised: check those on a real host.

## The control node in a container

`seiji cluster run-control` ([cli.md](cli.md#seiji-cluster-run-control)) is the control node in the image, with Docker Compose or in Kubernetes. It is not a root command: it runs as the image's user (uid `10001`), on a read-only root filesystem, with no capability and `no-new-privileges` (`compose.yaml`) or `allowPrivilegeEscalation: false`, every capability dropped and `seccomp` `RuntimeDefault` (`deploy/k8s/`). It starts `rqlited` and `seiji serve` as its own children; the container is the boundary that the daemon account is on a host.

**Secrets.** The cluster CA comes from files of a secret (`--ca-dir`, `/run/secrets/seiji-ca` in Kubernetes, `/run/secrets` with Compose), made once on a trusted machine with `seiji cluster ca init`:

| File | In the container | Why |
|---|---|---|
| `root-ca.pem` | copied to `/data/etc/cluster/` | every node trusts it; public |
| `root-ca-key.pem` | never: keep it offline | it signs only a new enrollment CA. The first start warns when the secret holds it |
| `enrollment-ca.pem`, `enrollment-ca-key.pem` | read in the secret, at each signing | the key signs node certificates; it never lands on the data volume, so a volume snapshot or a backup of `/data` does not carry it. A replaced enrollment CA in the secret takes effect at the next signing |
| `store-ca.pem` | copied to `/data/etc/cluster/` (`admitted.json` goes beside it) | `rqlited` trusts it |
| `store-ca-key.pem` | read in the secret, at each signing | it signs store certificates |

In Kubernetes the Secret `seiji-ca` is mounted read-only with mode `0440` and group `10001` (`fsGroup`); with Compose the files are bind-mounted from the host, owned by `10001` with the keys `600`. Whoever can read the Secret, or exec into the pod, can add nodes: give that right only to the cluster's operators. The node's own key and store key are made in the container and stay on the volume (`/data/etc/cluster`, mode `600`), as on a host.

**The first admin's token.** A container's log is kept by the runtime and often shipped elsewhere, so the first start never writes the token there: it adds the admin user, drops the token and says how to get one. `seiji user rotate-token admin` in the container (`kubectl exec`, `docker compose exec`) prints a new one to the operator's terminal only; it is not in the pod's log. The old one never left the process. The token's hash is in the store, as for every user.

**An import.** With `--import` (`SEIJI_IMPORT`), the first start loads a single host's `seiji.db` instead of adding the first admin: the file's users, their token SHA-256s and the ledger become the cluster's, and only the base config's `adminUsers` are admins. The flag comes from the container's environment or arguments, which only who can change the workload sets, and the file must be on the volume. It runs only at the first start, into the new, empty store, so it never overwrites a store. The file holds what the store holds: copy it to the volume over a private channel, and delete it there once the import went through.

**Identity.** The node id and the advertised addresses are read at the first start and kept in the config on the volume; a later start with another id or other addresses is refused, so one volume is one Raft node. In Kubernetes the node id is the pod's name and the volume is the pod's PersistentVolumeClaim. A later start also refuses a volume whose `<dataDir>/rqlite` has no Raft state (`raft.db`): `rqlited` would make a new, empty single-node cluster under the old node id, and the other nodes would see a stranger. The base config's `dataDir` must be under the volume for the same reason. A first start that stopped before it wrote the config's `cluster` section is started over: `run-control` deletes the `cluster/` and `<dataDir>/rqlite` it left, which hold nothing yet, and only when they are directories of its own user (not symlinks).

**Network.** The NetworkPolicy of `deploy/k8s/base` lets the pod reach itself; the node ports (4781, 4782, 4001, 4002) only from pods labeled `seiji/node-network=true` in one named namespace (`kubernetes.io/metadata.name`, a placeholder to set) and from the address ranges an overlay adds; and HTTP (4780) only from pods labeled `seiji/entry=true` in another named namespace. A label alone would not do: anyone who may create a pod in some namespace can set it. Mutual TLS stays the boundary on the node ports. The node ports are served whether the pod is ready or not (`seiji-node`, the headless Service, the `lan` LoadBalancer): a restarted voter needs the others' Raft votes before it is ready. HTTP goes only to the ready pod (`seiji`).

**Service account tokens.** The pod mounts none (`automountServiceAccountToken: false`). In the `tailscale` overlay only the `tailscale` container gets one, through a projected volume of its own (an hour long, renewed by the kubelet), and its Role may `get`, `update` and `patch` the Secret `seiji-tailscale-state` alone, which the overlay creates empty: no `create`, no other Secret. That sidecar runs as root with `NET_ADMIN` and `NET_RAW` and every other capability dropped, without privilege escalation, from an image pinned by digest. It needs `/dev/net/tun`; where the runtime does not give containers that device, add it with a device plugin, never by running the container privileged. Leave the overlay out where a sidecar with `NET_ADMIN` is not acceptable.

**Drains.** The PodDisruptionBudget keeps a drain from evicting the ready voter (`maxUnavailable: 0`); a pod that is not ready may be evicted (`unhealthyPodEvictionPolicy: AlwaysAllow`): it is not voting, and a crash loop never blocks node maintenance.

## Release signing

A release's `release-manifest.json` lists every file of the release with its size and SHA-256 ([cluster.md](design/cluster.md#releases)). It is the one file that `seiji release verify` and the [root updater](#the-root-updater) trust: the release page, its `.sha256` files and the download URLs are not trusted on their own. The release workflow signs the manifest with an ed25519 key in [minisign](https://jedisct1.github.io/minisign/) format; the signature is `release-manifest.json.minisig`.

- **The public key** is `release/signing.pub` in the repository. `seiji` pins the file of the commit it is built from: `seiji release verify` uses it when `--key` is not given. Until the operator commits the real key, the file is a placeholder, and a release that is not a dry run fails in its first job.
- **The secret key** exists only as the secret `RELEASE_SIGNING_KEY` of the GitHub environment `release`, plus an offline copy that the operator keeps. It is never in the repository, never a repository or organization secret, and never on a node.
- **The environment** `release` has required reviewers, and administrators cannot bypass them, so no release is signed until a reviewer approves its `sign` job. Only `v*` tags (and `main`, for a run by hand) may use it. Only the `sign` job of `.github/workflows/release.yml` names it. A dry run uses no environment: it signs with a key made for that run, so it never reaches the release key.
- **Self-review.** With "Prevent self-review" on, the person who starts a release cannot approve it, so the release needs a second reviewer. A project with one maintainer leaves it off: the approval is then a deliberate step, not a second person. Turn it on once a second reviewer is listed.
- **No password on the key.** It is made with `minisign -G -W`. A password would be a second secret in the same environment, behind the same reviewers, so it would add nothing there. Encrypt the offline copy instead.
- **What the signature proves.** That the manifest came from the `sign` job, which a reviewer approved, of the tag's workflow. It does not prove that the code is safe: the reviewer approves the release.
- **The image mirror.** The `mirror` job copies a release's image to an optional ECR repository ([install.md](install.md#mirror-the-image-to-ecr)). It runs only after `sign`, so only an approved release reaches it. Its AWS role trusts only runs on `v*` tags of this repository and may push only to the `seiji` repository. Its ARN and the registry are repository secrets, never code, so the public logs do not show the account. The copy keeps the digest, so a cluster can pin the same digest from either registry. The image itself is not signed: the digest pin is the check.
- **Rotation.** Make a new key pair, replace the secret and `release/signing.pub` together, and release. A binary built before the change pins the old key, so it checks a later release only with `--key`.

Setting it up, once, as the operator:

1. On a trusted machine, in a clone, make the key pair. `-f` replaces the placeholder. Keep the secret key offline, encrypted, and delete the plain file after step 3:
   ```sh
   minisign -G -W -f -p release/signing.pub -s seiji-release.key
   ```
2. In the repository's settings, create the environment `release`: add the required reviewers, turn off "Allow administrators to bypass configured protection rules", turn on "Prevent self-review" when there are two reviewers (see Self-review above), and limit its deployment branches and tags to the tag pattern `v*` and the branch `main`.
3. Add the environment secret `RELEASE_SIGNING_KEY`: the whole content of `seiji-release.key`, both lines.
4. Commit the new `release/signing.pub` through a pull request.
5. Check the path with a dry run; it needs neither the key nor a reviewer: `gh workflow run release.yml -f tag=<an existing tag>`. The next published release waits for a reviewer at its `sign` job.

## The root updater

`seiji updater` installs a newer signed release on the host and restarts the daemon ([cli.md](cli.md#seiji-updater)). It is a new root command, so this section reviews it. Its code is in `src/updater.rs`.

`/usr/local/bin/seiji` is owned by root, and sudo runs the root helpers from it. If the daemon account could replace it, a compromised daemon would become root. So the daemon never installs anything: a separate root job does, and it decides what to install without the daemon.

**How it runs.** launchd ([`deploy/dev.seiji.updater.plist`](../deploy/dev.seiji.updater.plist)) or a systemd timer ([`deploy/seiji-updater.timer`](../deploy/seiji-updater.timer)) runs `/usr/local/bin/seiji updater` as root every 15 minutes. It is not in sudoers, so the daemon account cannot start it, and it takes no input from the daemon's environment. It refuses to run without root. A lock in the install directory keeps two runs apart.

**What it trusts.**

| It trusts | Because |
|---|---|
| Its own binary | Root owns `/usr/local/bin/seiji`, as for the root helpers. |
| `/usr/local/etc/seiji/updater.json` | It opens the file without following a symlink and refuses it unless root owns the file and its directory and neither is writable by its group or others. It never reads `seiji.json`, the database or any other file in the data directory. |
| The release public key | `publicKey` of `updater.json`, or the key the binary pins (`release/signing.pub`). Only a manifest signed with it, by the release workflow's `sign` job behind required reviewers ([Release signing](#release-signing)), names what it installs. |
| The manifest's sizes and SHA-256 | They are inside the signed manifest. Each download must match both. HTTPS (redirects included) keeps the downloads private, but the signature and the hashes, not TLS, decide what is installed. |

**What the daemon can influence: only when.** The updater connects to `<dataDir>/run/update.sock` and sends one JSON line, the question: the verified release's version, commit and schema range, and, when it skips the release or the hour is outside `windowHours`, that. It then reads one JSON line of at most 4 KiB within 10 s: the active leases, whether the node drains, `may_restart`, and why the cluster's rollout holds the node back. Outside the window it ignores the answer and does not restart. The daemon reads at most 4 KiB of the question within 5 s. The question carries only facts of the signed manifest that the updater has already checked, and the daemon uses them only to keep the cluster's [rollout](concepts.md#rollouts): one node restarts at a time. A compromised daemon, or anything that can put a socket at that path, can therefore:

- delay updates for ever, by answering no or not at all;
- let an update restart the daemon while leases are active, which ends them, or let several nodes restart at once; the daemon can end its own leases anyway;
- answer `/healthz` or not, so a healthy release is rolled back to the previous version, or a broken one stays. Both are signed releases.

It cannot choose the version, the files, their URLs or where they go: the updater installs the release it verified, whatever the answer says. If it points the socket path at another socket, the updater only sends the question, which holds nothing secret, and reads.

**No downgrade.** The manifest's version must not be older than the version of the running binary (`release::verify` with the running version), unless the root-owned `allowDowngrade` says so. A release of another channel, one whose `updates_from` is newer than the running version, and one that failed its health check on this host before are skipped. The only way back to an older version is the rollback, and it goes only to the version that ran before, from the install directory.

**The install.**

- Downloads go to a fresh staging directory in `/usr/local/libexec/seiji` (root, `700`). The updater refuses the install directory, its parent and the directories of `bin` and `simBin` when an account other than root may write them, because a rollback copies from there into `/usr/local/bin`.
- `/usr/bin/tar` unpacks only the expected file (`seiji` or `seiji-sim`) with `--no-same-owner`. It must be a regular file, not a symlink; the updater then sets its owner to root and its mode to `755`.
- Each binary is copied to `<bin>.new` in the same directory (root, `755`, created new without following a symlink), synced, and renamed over `<bin>`. A running process keeps the old file; a new one sees the whole new file. sudoers keeps naming the same path.
- The running version's files stay in `<installDir>/<version>/`, with the newest `keepVersions` (3) versions.

**Health and rollback.** After `restartCommand`, within `healthTimeoutSeconds` (300), the installed `seiji --version` must report the manifest's commit and `healthUrl`, on loopback only, must answer. Otherwise, and also when a rename or the restart fails, the updater installs the previous version's files the same atomic way, restarts the daemon, records the reason in `<installDir>/failed/<version>`, and exits 1.

**Host requirements.** `sw_vers`, `xcodebuild -version` and `axe --version` run as `nobody`, with a cleared environment, because Xcode and AXe may belong to an admin account: root does not run their code. Their output only decides whether to skip a release.

**What it runs as root.** The installed `seiji --version`, `/usr/bin/tar`, and `restartCommand` from its own config (an absolute path, no shell). Nothing it runs as root comes from the daemon.

Tests: `tests/updater.rs` runs the updater against a release server in the test, with throwaway keys: an approved release installs by rename and runs; an unsigned, changed, other-key, older, wrong-checksum or wrong-size release changes nothing; an unhealthy release is rolled back and not retried; a lease, a missing daemon and the window defer it; the config check refuses a group- or world-writable file and a file root does not own. `tests/rollout.rs` checks the daemon's answers in a cluster: one node at a time. The ownership of real root files, launchd and systemd are verified on a real host.

## Known limits

- **`os_user` is not tested on a real host.** On macOS it runs `simctl` for a tenant account that never logged in to the GUI, through `launchctl asuser`. On Linux, CI runs the root helpers as root, but no emulator has run as a tenant account yet. Run `seiji doctor <user>` for each user. The fallback is `isolation.mode: "shared"`, where separation between users is enforced only by Seiji.
- **`shared` mode.** Commands run as `seiji` with the daemon's environment plus `PATH` and the command's variables, minus every `AWS_*` variable (the storage credentials in the environment stay with the daemon). A flow or an XCTest bundle can read every user's files, and a run can collect another user's crash reports (see [Crash reports](#crash-reports)). It can also read the daemon account's `~/.aws` files and a Roles Anywhere key, so with `storage` it can reach the bucket: one more reason to use `shared` only for users who trust each other.
- **Daemon compromise.** It gives every tenant account. See [The daemon account](#the-daemon-account).
- **Download host.** See [Uploads and downloads](#uploads-and-downloads).
- **Unauthenticated local ports.** Driver ports, emulator ports and the adb server accept any local client.
- **Flow variables are visible.** See [Maestro flows](#maestro-flows).
- **XCTest bundles are code.** See [XCTest bundles are code](#xctest-bundles-are-code).
- **Evidence shows what its user wrote.** Hashes prove storage integrity, not authorship of tenant files. See [The evidence trust boundary](#the-evidence-trust-boundary).
- **Redaction covers the manifest only.** See [Secret redaction](#secret-redaction).
- **AXe uses private frameworks.** A new Xcode can break it. See [AXe uses private APIs](#axe-uses-private-apis).
- **Not verified on a real host:** AXe and `recordVideo` as a tenant account through `exec-as`, and the exact JSON shape of `xcresulttool get test-results tests` (the parser is tolerant).
- **Shared adb server.** See [Android and the shared adb server](#android-and-the-shared-adb-server).
- **No token expiry, roles or rate limits.** Evidence links need the token too (see [`publicUrl` links](#publicurl-links)).
- **Viewer link and sessions.** A viewer link opens for anyone in its first 60 s. A session lives up to `viewer.sessionHours` unless its lease ends first. Disabling or removing the user ends it, and so does disabling or removing the admin who asked for a link to another user's lease; nothing else revokes it. Without an `https://` `publicUrl` the cookie is not `Secure`. The viewer works on iOS only. See [The viewer](#the-viewer).
- **The screen helper uses private frameworks.** `seiji-sim` drives the simulator through SimulatorKit's `SimDeviceLegacyHIDClient` and the framebuffer IOSurface, like AXe. A new Xcode can break it. It was verified on Xcode 27.2 with an iOS 26.5 runtime under `shared` isolation; `seiji doctor` checks it as the tenant. idb reports that iOS 27 runtimes may drop this legacy input path; if they do, touches stop working in the viewer while the picture keeps playing.
- **Simulators share one preferences table.** Every account can write it. See [Simulators share one preferences table](#simulators-share-one-preferences-table).
- **Tunnels use the shared loopback.** Any local process can connect to an open tunnel's port on the host while it is open, and so reach the developer's dev server. See [Tunnels (`seiji forward`)](#tunnels-seiji-forward).
- **No audit log.** The `leases` table records who held which device and when, and the `runs` table records each run until retention. The log at `/usr/local/var/log/seiji.log` (from the launchd plist) records lease, release and run events.
- **Storage is readable by every node.** See [Builds and run files in storage](#builds-and-run-files-in-storage).
- **A backup holds the whole ledger and the token hashes.** Whoever reads the bucket's `backups/` reads every user's usage. A restore brings back the backup's tokens, deny list and join tokens. See [Backups of the store](#backups-of-the-store).
- **Revocation takes a handshake.** A revoked node certificate is refused at its next TLS handshake, within 5 s of the deny list reaching a node; a node API connection that is already open stays open until it closes, but its lease requests are refused from then on. A node certificate is valid 30 days.
- **A join token is pasted on the new host.** `seiji node join --token -` reads it from stdin; it is never on a command line. Whoever can read that terminal can see it; it is short-lived and single-use by default.
- **The root commands of a node are verified on Linux only.** CI runs `cluster init` and `node join` with systemd on a Linux runner; launchd, the root-owned files on macOS and `node leave` on a real host are not verified. Run them on a test Mac, then `sudo -u seiji seiji doctor --cluster`, before production ([The root commands of a node](#the-root-commands-of-a-node)).
- **Removal does not stop a compromised node from reaching the store at once.** `rqlited` checks the store CA, not the deny list, so a removed node's store certificate works until it expires (7 days), and a compromised node can use it to undo its removal. Block ports 4001 and 4002 to it first ([Renewal and removal](#renewal-and-removal)). Revoking its store certificate for good takes a rotation of the store CA, a manual runbook for now: on the node that holds the store CA, make a new store CA (`seiji cluster ca init --dir <new dir>` and take its `store-ca.pem` and `store-ca-key.pem`); put the new `store-ca.pem` on every node (`store.caFile`) and the key beside the enrollment CA (`cluster.enrollment.storeCaCertFile`, `storeCaKeyFile`); sign a new store certificate for every node but the removed one with `seiji cluster store-cert`; then restart `rqlited` and the daemon on every node. The removed node's store certificate then opens nothing.
- **The root updater restarts between two answers.** It asks the daemon before the download and right before the restart; a lease that starts in between ends with `server_shutdown`. Its health check sees `seiji --version` of the file and `/healthz`, not which commit the running daemon reports. See [The root updater](#the-root-updater).

## Operator checklist

1. Install the binary as root with mode `755`, and check that `isolation.helper` names the same path as the sudoers file. On Linux use `-g root`.

   ```sh
   sudo install -o root -g wheel -m 755 target/release/seiji /usr/local/bin/seiji
   ```

2. Check and install the sudoers file.

   ```sh
   sudo visudo -cf deploy/sudoers.seiji && sudo install -m 440 deploy/sudoers.seiji /etc/sudoers.d/seiji
   ```

3. Make `seiji` a hidden, non-admin account with no other sudo rights.
4. Use `isolation.mode: "os_user"` and run the check for each user before you hand out the token. On iOS it also runs `axe --version`, an accessibility read, and a 3 s video and log capture as the tenant account.

   ```sh
   sudo -u seiji seiji doctor alice --platform ios
   ```

5. Check the modes of the data directory: `<dataDir>` and `run` `drwx--x--x` (`711`), `run/pids` `drwx-wx-wt` (`1733`), `apps` and `runs` `drwx------` (`700`), `seiji.db*` `-rw-------` (`600`). Seiji sets them, but the umask does not change files that already existed. `runs` appears with the first run.

   ```sh
   ls -ld /usr/local/var/seiji /usr/local/var/seiji/run /usr/local/var/seiji/run/pids /usr/local/var/seiji/apps /usr/local/var/seiji/runs /usr/local/var/seiji/seiji.db*
   ```

   If `apps`, `runs` or the database is open to others, close it.

   ```sh
   sudo -u seiji sh -c 'cd /usr/local/var/seiji && chmod 700 apps runs && chmod 600 seiji.db*'
   ```

6. Bind `listen.host` to `127.0.0.1`, put a TLS proxy in front, and add the public hostname to `listen.allowedHosts`. Set `listen.publicUrl` to the proxy's `https://` URL, so that the viewer cookie is `Secure`. The MCP endpoint sends SSE keepalive comments every 15 s, so the proxy's idle read timeout must be above 15 s (most proxies default higher).
7. In the EC2 security group, open only the proxy's HTTPS port, and SSH from the admins' addresses.
8. Give the instance no IAM role with permissions, or turn off the instance metadata service. On Linux, also load the nftables rule in [install.md](install.md#block-the-instance-metadata-service).
9. Tell users not to put secrets in `run_flow` `env`, `launch_app` `arguments` or selectors, to mark passwords with `secret: true` in `type` steps, and that the video, screenshots and `app.log` are not redacted. Tell them that a viewer link works for anyone who opens it first within 60 s, and to share view-only links unless the other person must drive.
10. Under `shared`, give tokens only to users who trust each other: their flows and XCTest bundles run as the daemon account. Set `xctest.enabled` to `false` if they must not run native test code.
11. Install AXe as an admin (`brew install cameroncooke/axe/axe`). Check that `axe.bin` (default `/opt/homebrew/bin/axe`), `maestro.bin` and their directories are not writable by `seiji` or a tenant account. After each Xcode or AXe update, run `seiji doctor <user>` again before users run tests.
12. Plan the disk for builds (each user's build limit, `maxBuilds` or `maxBuildsPerUser`, × `maxUploadBytes`) and evidence (`evidence.maxBytesPerUser`) for every seat, and watch the free space.
13. Leave out Android, or set `capacity.android` to `0`, if users must not reach each other's emulators.
14. Set `forward.enabled` to `false` if tenants must not share the host's loopback: an open tunnel's port is open to every local account ([Tunnels](#tunnels-seiji-forward)).
15. When a token leaks, run `seiji user rotate-token`. To stop a user at once, run `seiji user disable`.
16. Back up the store. With `storage`, the nodes do it every hour ([`backup`](configuration.md#backup)); keep the bucket private and encrypted, and give `<prefix>backups/` a lifecycle rule longer than `backup.keepDays`. Without it, back up `<dataDir>/seiji.db`. It holds the users, the token hashes, the usage ledger and the run index. The evidence itself is in `<dataDir>/runs` or the bucket.
17. Set up release signing before the first signed release, and keep the secret key only in the `release` environment and an offline copy ([Release signing](#release-signing)).
18. If you turn on the root updater, keep `/usr/local/etc/seiji/updater.json`, its directory, `/usr/local/libexec/seiji` and `/usr/local/bin` owned by root and writable only by root ([install.md](install.md#automatic-updates-with-the-root-updater)).

[install.md](install.md) gives the full setup. [troubleshooting.md](troubleshooting.md) covers `seiji doctor` failures.
