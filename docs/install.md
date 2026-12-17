# Install

This document tells you how to install Seiji on one Mac, an AWS EC2 Mac host for production, and how to run it on a laptop for development. You prepare the host (Xcode, AXe, optionally Java and Maestro, optionally the Android SDK), install the binary, create the daemon account, the config, the sudoers rule and the users, check the host with `seiji doctor`, start the launchd service, put TLS in front, and connect the agents. A Linux host serves Android only; [step 16](#16-linux-host-android-only) lists what differs there. [configuration.md](configuration.md) is the reference of every key, [cli.md](cli.md) of every command, and [security.md](security.md) explains why the accounts and permissions are set up this way.

## Contents

1. [Requirements](#1-requirements)
2. [Prepare the host](#2-prepare-the-host)
3. [Build and install the binary](#3-build-and-install-the-binary)
4. [Create the daemon account](#4-create-the-daemon-account)
5. [Create the data and config directories](#5-create-the-data-and-config-directories)
6. [Write the config file](#6-write-the-config-file)
7. [Install the sudoers rule](#7-install-the-sudoers-rule)
8. [Add users](#8-add-users)
9. [Check the host with `seiji doctor`](#9-check-the-host-with-seiji-doctor)
10. [Run the daemon with launchd](#10-run-the-daemon-with-launchd)
11. [Put TLS in front](#11-put-tls-in-front)
12. [Connect agents](#12-connect-agents)
13. [Upgrade](#13-upgrade)
14. [Uninstall](#14-uninstall)
15. [Local development (shared mode)](#15-local-development-shared-mode)
16. [Linux host (Android only)](#16-linux-host-android-only)
17. [Start a cluster](#17-start-a-cluster)

> **Not tested:** These paths have not been verified on a real host. (1) Under `isolation.mode: "os_user"`, Seiji runs `simctl` for a tenant account that never logged in to the GUI, through `launchctl asuser`. (2) Under `os_user`, AXe and `simctl io recordVideo` run as a tenant account through `exec-as`. `seiji doctor <user>` is the check for both; `isolation.mode: "shared"` is the fallback ([step 9](#9-check-the-host-with-seiji-doctor)). (3) The exact JSON of `xcrun xcresulttool get test-results tests`. Seiji's parser is tolerant: an unknown shape gives a `run_xctest` run without per-test steps, but the `.xcresult` is still kept. (4) Android emulators on an EC2 Mac (Hypervisor.framework on bare metal). Run `seiji doctor <user> --platform android` before you offer Android.

## 1. Requirements

| Item | Notes |
|---|---|
| A Mac | An EC2 `mac-m4max.metal` instance is the target. Seiji uses only macOS tools, so another Apple-silicon Mac is set up the same way. |
| An admin account with `sudo` | `ec2-user` on EC2. You run the install as this account. |
| Xcode and an iOS simulator runtime | For iOS. Its command line tools give `xcrun simctl`, `xcodebuild` and `xcresulttool`. |
| AXe | For iOS screen input and the accessibility tree. `brew install cameroncooke/axe/axe`, at `/opt/homebrew/bin/axe`, readable and runnable by every account. |
| Java 17 | Only for Maestro. Homebrew's `openjdk@17` is used below. |
| Maestro CLI | Optional: only for `run_flow` and `inspect_screen` on Android. Under `/opt/maestro`, readable by every account. |
| Rust (1.89 or later) | To build Seiji. |
| Android SDK, emulator and AVDs | Only for Android. Under `/opt/android-sdk` and `/opt/android-avd`. |
| A DNS name and a TLS proxy | Agents connect over HTTPS. Caddy is used below. |
| Outbound HTTPS | For `cheat_sheet` and for `install_app` with a URL. |

**EC2 notes**

- An EC2 Mac runs on a dedicated host with a 24-hour minimum allocation (Apple's macOS license). You pay for the host whether devices run or not; `costPerDeviceHourUsd` only splits that fixed cost between users.
- Sizing is RAM-bound. The code's rule of thumb is about 1.5 GiB per iOS simulator and about 4 GiB per Android emulator. Choose `capacity.ios` and `capacity.android` so that `1.5 × capacity.ios + 4 × capacity.android` stays well below the instance's memory, with room for macOS, Xcode services and one Maestro JVM per running operation.
- Xcode, the iOS runtimes and the Android system images take tens of GiB. Run evidence takes up to `evidence.maxBytesPerUser` (5 GiB by default) per user, so plan `seats × 5 GiB` more ([configuration.md](configuration.md#evidence)). Make the root EBS volume large enough, and grow the APFS container after you enlarge it, before you start.

## 2. Prepare the host

Log in as the admin account (SSH as `ec2-user` on EC2).

### Xcode and the iOS runtime

1. Install Xcode from the App Store or from developer.apple.com.
2. Select it:
   ```sh
   sudo xcode-select -s /Applications/Xcode.app/Contents/Developer
   ```
3. Accept the license:
   ```sh
   sudo xcodebuild -license accept
   ```
4. Install the system components:
   ```sh
   sudo xcodebuild -runFirstLaunch
   ```
5. Download the iOS simulator runtime:
   ```sh
   xcodebuild -downloadPlatform iOS
   ```
6. Note the runtime and device type identifiers for `ios.models`:
   ```sh
   xcrun simctl list runtimes
   ```
   ```sh
   xcrun simctl list devicetypes
   ```
7. Check that the command line tools Seiji runs for `run_xctest` are there:
   ```sh
   xcrun --find xcodebuild
   ```
   ```sh
   xcrun --find xcresulttool
   ```
   `run_xctest` runs `/usr/bin/xcrun xcodebuild test-without-building` and `xcrun xcresulttool get test-results`. If `xcrun` finds nothing, step 2 selected the wrong developer directory.

### AXe

[AXe](https://github.com/cameroncooke/AXe) (MIT) drives iOS simulators through Apple's private accessibility and HID frameworks: taps, typing, gestures and the accessibility tree. Seiji uses it for `run_actions` and for `inspect_screen` on iOS. Everything else on iOS is native (`xcrun simctl`, `xcodebuild`, `xcresulttool`). AXe supports Xcode 26 and 27. A new Xcode can break AXe until AXe ships a fix, so check AXe before you upgrade Xcode on the host.

1. Install it with Homebrew:
   ```sh
   brew install cameroncooke/axe/axe
   ```
2. Check it:
   ```sh
   /opt/homebrew/bin/axe --version
   ```
   This path is the default of `axe.bin` ([configuration.md](configuration.md#axe)).
3. Make it readable and runnable by every account. Under `os_user` each tenant account runs AXe (in shared mode, `seiji` does). Homebrew's files are normally readable by all; if they are not, run:
   ```sh
   sudo chmod -R a+rX "$(brew --prefix axe)/"
   ```
   `seiji doctor` runs `axe --version` and `axe describe-ui` as the user's account, which proves it ([step 9](#9-check-the-host-with-seiji-doctor)).

To update AXe later, run `brew upgrade axe`, then `seiji doctor` again.

### Java 17

Only for Maestro. Skip it if you skip Maestro.

1. Install it with Homebrew:
   ```sh
   brew install openjdk@17
   ```
   The JDK is at `/opt/homebrew/opt/openjdk@17`. This is the value of `maestro.javaHome`. Tenant accounts have no shell profile, so Seiji passes `JAVA_HOME` explicitly.

### Maestro under `/opt/maestro` (optional)

Maestro is needed only for `run_flow` and for `inspect_screen` on Android. Without it, remove the `maestro` section from the config ([step 6](#6-write-the-config-file)); those two tools then fail with ``Maestro is not configured on this host (`maestro` in seiji.json)``.

Every account that runs flows (each tenant account, or `seiji` in shared mode) must read and run Maestro, so it does not go in a home directory.

1. Download the CLI (or replace `latest/download` with `download/cli-<version>` to pin a version):
   ```sh
   curl -fsSL -o /tmp/maestro.zip https://github.com/mobile-dev-inc/maestro/releases/latest/download/maestro.zip
   ```
2. Unpack it. The archive has a top-level `maestro/` directory:
   ```sh
   sudo unzip -q /tmp/maestro.zip -d /opt
   ```
3. Make it readable by all:
   ```sh
   sudo chmod -R a+rX /opt/maestro
   ```
4. Check it:
   ```sh
   JAVA_HOME=/opt/homebrew/opt/openjdk@17 /opt/maestro/bin/maestro --version
   ```

### Android SDK and AVDs (optional)

Skip this part if you offer only iOS. Seiji runs `<sdkRoot>/emulator/emulator` and `<sdkRoot>/platform-tools/adb`, and the emulators read the AVDs with `-read-only`, so nobody writes `/opt/android-avd` after you create it.

1. Create the directories, owned by you while you install:
   ```sh
   sudo mkdir -p /opt/android-sdk/cmdline-tools /opt/android-avd
   ```
   ```sh
   sudo chown -R "$USER" /opt/android-sdk /opt/android-avd
   ```
2. Download the "Command line tools only" package for Mac from https://developer.android.com/studio#command-line-tools-only, then unpack it:
   ```sh
   unzip -q ~/Downloads/commandlinetools-mac-*_latest.zip -d /tmp/cmdline-tools
   ```
   ```sh
   mv /tmp/cmdline-tools/cmdline-tools /opt/android-sdk/cmdline-tools/latest
   ```
3. Point the SDK tools at Java 17:
   ```sh
   export JAVA_HOME=/opt/homebrew/opt/openjdk@17
   ```
4. Accept the licenses:
   ```sh
   /opt/android-sdk/cmdline-tools/latest/bin/sdkmanager --licenses
   ```
5. Install the platform tools, the emulator and a system image:
   ```sh
   /opt/android-sdk/cmdline-tools/latest/bin/sdkmanager "platform-tools" "emulator" "system-images;android-35;google_apis;arm64-v8a"
   ```
6. Create the AVD that the example config names (`pixel_8_api_35`):
   ```sh
   ANDROID_AVD_HOME=/opt/android-avd /opt/android-sdk/cmdline-tools/latest/bin/avdmanager create avd -n pixel_8_api_35 -k "system-images;android-35;google_apis;arm64-v8a" -d pixel_8
   ```
7. Make the SDK readable by all:
   ```sh
   sudo chmod -R a+rX /opt/android-sdk
   ```
8. Create the tenant group now, so you can give it the AVDs. `seiji tenant provision` runs the same command and skips it when the group exists:
   ```sh
   sudo dseditgroup -o create -r "Seiji tenants" seiji-tenants
   ```
9. Give the AVDs to root and the group, readable only by the group:
   ```sh
   sudo chown -R root:seiji-tenants /opt/android-avd
   ```
   ```sh
   sudo chmod -R u=rwX,g=rX,o= /opt/android-avd
   ```

In shared mode the emulators run as `seiji`, which is not in `seiji-tenants`. Use `sudo chmod -R a+rX /opt/android-avd` instead of step 9.

## 3. Build and install the binary

Install the binaries of a release, or build them from source. Clone the repository either way: the later steps use files from `deploy/`.

### From a release

Each [release](https://github.com/orbi-edu/seiji/releases) carries these files, each with a `.sha256` file:

| File | What |
|---|---|
| `seiji-<tag>-aarch64-apple-darwin.tar.gz` | `seiji` for macOS on Apple silicon. |
| `seiji-<tag>-x86_64-unknown-linux-gnu.tar.gz`, `seiji-<tag>-aarch64-unknown-linux-gnu.tar.gz` | `seiji` for Linux on x86_64 and arm64. |
| `seiji-sim-<tag>-aarch64-apple-darwin.tar.gz` | `seiji-sim`, the viewer's screen helper, for macOS on Apple silicon. |
| `seiji-tern-plugin-<tag>.tar.gz` | The Tern plugin ([tern.md](tern.md#install)). |
| `release-manifest.json`, `release-manifest.json.minisig` | The signed release manifest, without a `.sha256` file: version, commit, channel, host requirements, and every file above with its size and SHA-256 ([Verify the release manifest](#verify-the-release-manifest)). Only releases signed with the release key carry it. |

A release's tag is `v<version>`, for example `v0.6.0`. Its `seiji --version` prints `seiji 0.6.0 (<commit>)`, with the tag's commit. This guide sets up a Mac, so it takes the `aarch64-apple-darwin` files.

1. Clone the repository at the release's tag, and enter it:
   ```sh
   git clone --branch v0.6.0 https://github.com/orbi-edu/seiji.git
   ```
   ```sh
   cd seiji
   ```
2. Download `seiji`, `seiji-sim` and their `.sha256` files:
   ```sh
   tag=v0.6.0; for name in seiji-$tag-aarch64-apple-darwin seiji-sim-$tag-aarch64-apple-darwin; do for file in $name.tar.gz $name.tar.gz.sha256; do curl -fsSLO https://github.com/orbi-edu/seiji/releases/download/$tag/$file; done; done
   ```
3. Check the downloads. Each line must end in `OK`:
   ```sh
   shasum -a 256 -c seiji-v0.6.0-aarch64-apple-darwin.tar.gz.sha256 seiji-sim-v0.6.0-aarch64-apple-darwin.tar.gz.sha256
   ```
4. Unpack them where a source build puts them:
   ```sh
   mkdir -p target/release && tar -xzf seiji-v0.6.0-aarch64-apple-darwin.tar.gz -C target/release && tar -xzf seiji-sim-v0.6.0-aarch64-apple-darwin.tar.gz -C target
   ```

Then [verify the release manifest](#verify-the-release-manifest), if the release has one, and [install them](#install-the-binaries).

#### Verify the release manifest

The `.sha256` files only catch a broken download: they are not signed. The release manifest is signed with the release key ([security.md](security.md#release-signing)), so it also proves that the files come from the release workflow. The public key is `release/signing.pub` in the clone.

1. Download the manifest and its signature:
   ```sh
   tag=v0.6.0; for file in release-manifest.json release-manifest.json.minisig; do curl -fsSLO https://github.com/orbi-edu/seiji/releases/download/$tag/$file; done
   ```
2. Check the signature with a `seiji` you already trust:
   ```sh
   seiji release verify release-manifest.json release-manifest.json.minisig --key release/signing.pub --target aarch64-apple-darwin
   ```
   Without `seiji`, [minisign](https://jedisct1.github.io/minisign/) checks the same signature: `minisign -V -p release/signing.pub -m release-manifest.json`.
3. `seiji release verify` prints the version, the channel (`stable`, or `canary` for a prerelease), the commit, and the target's files with their SHA-256 ([cli.md](cli.md#seiji-release)). Check that each download has that SHA-256:
   ```sh
   shasum -a 256 seiji-v0.6.0-aarch64-apple-darwin.tar.gz seiji-sim-v0.6.0-aarch64-apple-darwin.tar.gz
   ```

The manifest's `host` lists the oldest macOS, Xcode and AXe the release supports, from `release/requirements.json` at the tag. `updates_from` is the oldest version that may update to it, and `schema` is the range of database schema versions it works with ([cluster.md](design/cluster.md#releases)).

### From source

1. Install Rust:
   ```sh
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
   ```
2. Clone the repository:
   ```sh
   git clone https://github.com/orbi-edu/seiji.git
   ```
3. Build it:
   ```sh
   cd seiji
   ```
   ```sh
   cargo build --release
   ```
4. Build the viewer's screen helper (Swift, with the Xcode toolchain):
   ```sh
   swiftc -O -swift-version 5 -o target/seiji-sim sim/*.swift -framework VideoToolbox -framework CoreMedia -framework CoreVideo -framework IOSurface -framework Accelerate
   ```

### Install the binaries

1. Install both owned by root and writable only by root:
   ```sh
   sudo install -o root -g wheel -m 755 target/release/seiji /usr/local/bin/seiji
   ```
   ```sh
   sudo install -o root -g wheel -m 755 target/seiji-sim /usr/local/bin/seiji-sim
   ```
2. Check that neither the files nor their directory are writable by anyone but root:
   ```sh
   ls -ld /usr/local/bin /usr/local/bin/seiji /usr/local/bin/seiji-sim
   ```
3. Check the version. It prints `seiji <version> (<commit>)`, the first 10 characters of the commit the binary is built from:
   ```sh
   seiji --version
   ```

**Why root-owned:** sudoers lets the daemon account run `/usr/local/bin/seiji exec-as *` and `/usr/local/bin/seiji kill-as *` as root. If `seiji` could write the binary, or the directory that holds it, it could replace the binary and run anything as root. The binary is the only thing the root helpers trust: they never read the config, which the daemon account could change. The rest of the commands below stay in the clone directory, because they use files from `deploy/`.

### Container image

The image is for the control node of a cluster ([cluster.md](design/cluster.md)), not for a host that runs devices. It holds two binaries: `seiji` and `rqlited` 10.10.2, the replicated store. Every container names its command; a control node's is `seiji cluster run-control`, which starts `rqlited` and `seiji serve` as its children and, on an empty volume, starts the cluster first. [Step 17](#the-control-node-in-a-container) runs it with Docker Compose and [in Kubernetes](#the-control-node-in-kubernetes).

- **Tags:** `ghcr.io/orbi-edu/seiji:<tag>` for each release, for example `:v0.6.0`, and `:latest` for the newest release. Each is built for `linux/amd64` and `linux/arm64`. A release can also copy its version tag to a private AWS ECR repository, for a cluster that cannot pull from GHCR: see [Mirror the image to ECR](#mirror-the-image-to-ecr).
- **User:** uid and gid `10001`, never root.
- **Files:** the root filesystem may be read-only. State goes to the `/data` volume (the config at `/data/etc/seiji.json`, which `SEIJI_CONFIG` names, the TLS files in `/data/etc/cluster`, the data in `/data/state`), temporary files to `/tmp`; mount a tmpfs there.
- **Ports:** 4780 (HTTP: MCP, the admin API), 4781 (node API), 4782 (enrollment), 4001 (rqlite HTTP), 4002 (Raft).

To build the image yourself, from the clone:
```sh
docker buildx build --platform linux/amd64,linux/arm64 --build-arg SEIJI_COMMIT=$(git rev-parse HEAD) -t seiji .
```
`.github/image-smoke.sh <image> <commit>` runs the checks CI runs on it ([testing.md](testing.md#the-image-and-the-control-node)).

#### Mirror the image to ECR

A Kubernetes cluster that has no credential for GHCR can pull the image from an ECR repository in its own AWS account. The release workflow's `mirror` job copies each release's version tag there, for example `seiji:v0.6.0`, never `:latest`. It runs only on a release, after the `sign` job, so only a release that a reviewer approved reaches ECR. The copy keeps the image's digest, and a tag that ECR already has is skipped, so the repository may use immutable tags.

Set it up once, in the AWS account the cluster pulls from:

1. Create a private ECR repository named `seiji`, with immutable tags.
2. Create an IAM role that GitHub Actions assumes through OIDC, with this trust:
   - the audience `sts.amazonaws.com`;
   - the subject `repo:<owner>/seiji:ref:refs/tags/v*`, and its immutable form `repo:<owner>@*/seiji@*:ref:refs/tags/v*`. Only a run on a release tag gets the role.
3. Give the role `ecr:GetAuthorizationToken` on `*`, and these actions on the `seiji` repository only: `ecr:BatchCheckLayerAvailability`, `ecr:BatchGetImage`, `ecr:CompleteLayerUpload`, `ecr:DescribeImages`, `ecr:GetDownloadUrlForLayer`, `ecr:InitiateLayerUpload`, `ecr:PutImage` and `ecr:UploadLayerPart`.
4. Add three repository secrets: `MIRROR_REGISTRY` (`<account>.dkr.ecr.<region>.amazonaws.com`), `MIRROR_AWS_ROLE_ARN` and `MIRROR_AWS_REGION`. Secrets keep the account out of the public logs. Without `MIRROR_REGISTRY`, the job does nothing.

The role trusts only runs on a release tag. A run of the release workflow started by hand mirrors only when it starts from that tag: `gh workflow run release.yml --ref vX.Y.Z -f tag=vX.Y.Z -f dry_run=false`. Started from a branch, the job skips the copy with a warning.

The job copies only the releases published after the setup. To copy an older release, run this once with credentials that may push to the repository:
```sh
aws ecr get-login-password | docker login --username AWS --password-stdin <account>.dkr.ecr.<region>.amazonaws.com
docker buildx imagetools create --tag <account>.dkr.ecr.<region>.amazonaws.com/seiji:v0.6.0 ghcr.io/orbi-edu/seiji:v0.6.0
```

## 4. Create the daemon account

The daemon runs as `seiji`, a hidden account without admin rights. Nobody logs in as it.

1. Create it with a random password:
   ```sh
   sudo sysadminctl -addUser seiji -fullName "Seiji daemon" -password "$(openssl rand -base64 24)" -home /Users/seiji
   ```
2. Hide it from the login window:
   ```sh
   sudo dscl . -create /Users/seiji IsHidden 1
   ```
3. Create its home (in shared mode, Maestro and CoreSimulator keep their files there):
   ```sh
   sudo createhomedir -c -u seiji
   ```
4. Check that it is not in `admin` (gid 80) and not in `seiji-tenants`:
   ```sh
   id seiji
   ```

## 5. Create the data and config directories

1. Create the directories:
   ```sh
   sudo mkdir -p /usr/local/var/seiji /usr/local/etc/seiji /usr/local/var/log
   ```
2. Give the data directory to the daemon account:
   ```sh
   sudo chown seiji /usr/local/var/seiji
   ```
3. Create the log file for the daemon account:
   ```sh
   sudo touch /usr/local/var/log/seiji.log
   ```
   ```sh
   sudo chown seiji /usr/local/var/log/seiji.log
   ```

Seiji sets the rest itself. `seiji serve` and `seiji doctor` set the data directory and its `run` directory to `0711` and `run/pids` to `1733` at each start, and every daemon-side command runs with umask `077`, so the database and the builds are private to `seiji`. Under `os_user` every command a tenant account runs writes a pid file to `/usr/local/var/seiji/run/pids` first, so the tenant accounts need search permission on the data directory **and its parents**. Directories that `sudo mkdir -p` creates have mode `755`, which is enough; a data directory inside a private home is not ([troubleshooting.md](troubleshooting.md#every-command-fails-with-permission-denied-under-os_user)). [configuration.md](configuration.md#the-data-directory) lists what lives in the data directory.

## 6. Write the config file

1. Install the example, owned by root and readable by all:
   ```sh
   sudo install -o root -g wheel -m 644 deploy/seiji.example.json /usr/local/etc/seiji/seiji.json
   ```
2. Edit it:
   ```sh
   sudo vi /usr/local/etc/seiji/seiji.json
   ```
   Change at least:
   - `listen.host` to `"127.0.0.1"`, because Caddy runs on the same host ([step 11](#11-put-tls-in-front)).
   - `listen.allowedHosts`: replace `seiji.example.com` with your hostname.
   - `seats`, `capacity`, `defaultQuota` and `costPerDeviceHourUsd` for your team and host.
   - `ios.models`: the device types and runtimes from `xcrun simctl list`.
   - `android`: remove the section if you skipped the Android SDK.
   - `maestro`: remove the section if you skipped Maestro. With the section, `seiji doctor` runs `maestro --version` and fails when Maestro is missing.
   - `listen.publicUrl`: add it with your public URL (`"https://seiji.example.com"`), so that the run links in tool results are absolute ([configuration.md](configuration.md#listen)).
   - `axe`, `evidence` and `xctest`: the defaults fit most hosts. Add them only to change a limit ([configuration.md](configuration.md#axe)).
3. Check the file and create the database. This prints an empty user table and `seats: 0/<seats>`:
   ```sh
   sudo -u seiji seiji user list
   ```

The daemon only reads the config. Keep it root-owned. [configuration.md](configuration.md) describes every key and the validation errors.

## 7. Install the sudoers rule

Only for `os_user`. In shared mode Seiji never calls sudo; skip this step.

[`deploy/sudoers.seiji`](../deploy/sudoers.seiji) lets the daemon account run exactly two commands as root, without a password:

```text
seiji ALL=(root) NOPASSWD: /usr/local/bin/seiji exec-as *, /usr/local/bin/seiji kill-as *
```

1. Check the syntax:
   ```sh
   sudo visudo -cf deploy/sudoers.seiji
   ```
2. Install it:
   ```sh
   sudo install -m 440 deploy/sudoers.seiji /etc/sudoers.d/seiji
   ```
3. Check what `seiji` may run:
   ```sh
   sudo -l -U seiji
   ```

If you change `isolation.helper`, change both paths in the rule to the same value. Both helpers refuse any target account that is not in `seiji-tenants`, is an admin, or has a uid below 501 (1000 on Linux). [cli.md](cli.md#root-helpers-internal) describes them.

## 8. Add users

Do this for each person. The examples use `alice`.

1. Create the tenant account (only for `os_user`). It creates the hidden account `seiji-alice` in `seiji-tenants`, with no password, no login shell and a private home. It refuses to change an existing account that is not already a tenant account ([cli.md](cli.md#seiji-tenant-provision)):
   ```sh
   sudo seiji tenant provision alice
   ```
2. Add the user. It prints the token once:
   ```sh
   sudo -u seiji seiji user add alice --monthly-minutes 1200 --max-concurrent 2
   ```
3. Give the token to the person over a private channel. Seiji stores only its hash. If it is lost, run `sudo -u seiji seiji user rotate-token alice`.

Omitted quota flags take their values from `defaultQuota`. [cli.md](cli.md#seiji-user) lists the flags and the other user commands.

## 9. Check the host with `seiji doctor`

`seiji doctor` boots, captures and deletes a throwaway device as the user's account, through the same sudo chain as the daemon. It does not use the user's budget. On iOS it also runs `axe --version`, reads the accessibility tree with `axe describe-ui`, and records 3 s of video and log, so it proves that the user's account can run AXe and `recordVideo` ([cli.md](cli.md#seiji-doctor) lists the steps). It runs `maestro --version` only when `maestro` is configured.

1. Check iOS:
   ```sh
   sudo -u seiji seiji doctor alice --platform ios
   ```
2. Check Android, if you configured it:
   ```sh
   sudo -u seiji seiji doctor alice --platform android
   ```

The last line is `OK: seiji-alice can boot, capture and delete ios devices`. A failed step prints its error; [troubleshooting.md](troubleshooting.md) has the fixes.

**If an AXe step or the video capture fails** (`axe --version`, `accessibility tree (axe describe-ui)` or `video and log capture (3 s)`), see [troubleshooting.md](troubleshooting.md#axe-does-not-start). Under `os_user`, if the same commands work for your admin account, shared mode is the fallback, as below.

**If `create` or `boot` fails under `os_user`** while the same `xcrun simctl` commands work for your admin account, you hit the untested path: simctl for an account that never logged in to the GUI, through `launchctl asuser`. Fall back to shared mode:

1. Set `"mode": "shared"` in `isolation`:
   ```sh
   sudo vi /usr/local/etc/seiji/seiji.json
   ```
2. Run doctor again:
   ```sh
   sudo -u seiji seiji doctor alice --platform ios
   ```

Users you added under `os_user` keep working under `shared`; their tenant accounts are no longer used. In shared mode every command runs as `seiji`, and only Seiji separates users: each token sees only its own leases and builds, and every lease gets a new device. Maestro flows run as `seiji` and can read what `seiji` can read. [security.md](security.md) explains the difference.

In shared mode `doctor` runs in your SSH session, not under launchd. If doctor passes but `acquire_device` fails, read the daemon log.

## 10. Run the daemon with launchd

[`deploy/dev.seiji.daemon.plist`](../deploy/dev.seiji.daemon.plist) runs `/usr/local/bin/seiji serve --config /usr/local/etc/seiji/seiji.json` as `seiji` (`UserName`), at boot (`RunAtLoad`), restarts it when it exits (`KeepAlive`), gives it 120 s to release devices on stop (`ExitTimeOut`), sets `RUST_LOG=seiji=info`, and writes stdout and stderr to `/usr/local/var/log/seiji.log`.

1. Install the plist:
   ```sh
   sudo install -m 644 deploy/dev.seiji.daemon.plist /Library/LaunchDaemons/
   ```
2. Load and start it:
   ```sh
   sudo launchctl bootstrap system /Library/LaunchDaemons/dev.seiji.daemon.plist
   ```
3. Check that it runs:
   ```sh
   sudo launchctl print system/dev.seiji.daemon
   ```
4. Check the health endpoint. It answers `ok`:
   ```sh
   curl http://127.0.0.1:4780/healthz
   ```
5. Check the log. It ends with `seiji listening on http://127.0.0.1:4780/mcp`:
   ```sh
   tail /usr/local/var/log/seiji.log
   ```

| Task | Command |
|---|---|
| Restart (graceful: devices are released with `server_shutdown`, then launchd starts it again) | `sudo launchctl kill SIGTERM system/dev.seiji.daemon` |
| Stop and unload | `sudo launchctl bootout system/dev.seiji.daemon` |
| Start again | `sudo launchctl bootstrap system /Library/LaunchDaemons/dev.seiji.daemon.plist` |

`seiji serve` reads the config only at start. Restart it after every config change. The log file grows without limit; rotate it with `newsyslog` if you need to.

## 11. Put TLS in front

Seiji serves plain HTTP. Put a TLS proxy in front and keep port 4780 closed to the outside. This example uses Caddy on the same host. An ALB or Tailscale works too.

1. Point a DNS name (here `seiji.example.com`) at the instance's public address. Open ports 443 and 80 (for the certificate challenge) in the security group.
2. Install Caddy:
   ```sh
   brew install caddy
   ```
3. Write `/opt/homebrew/etc/Caddyfile`:
   ```text
   seiji.example.com {
   	reverse_proxy 127.0.0.1:4780
   }
   ```
4. Start it as a service (as root, to bind ports 80 and 443):
   ```sh
   sudo brew services start caddy
   ```
5. Make sure `listen.allowedHosts` has `seiji.example.com` and `listen.host` is `127.0.0.1` ([step 6](#6-write-the-config-file)). Caddy forwards the original `Host` header, and `/mcp` refuses any host not in the list with `403 Forbidden: Host header is not allowed`.

Notes:

- Seiji caps uploads itself at `maxUploadBytes` ([configuration.md](configuration.md#maxuploadbytes)), so the proxy needs no body limit.
- Each tool call response is an SSE stream (`text/event-stream`) with keepalive comments every 15 s. The proxy needs only an idle read timeout above 15 s, not above the absolute operation time. Caddy has no response timeout by default. With another proxy (nginx, an ALB), set its idle or read timeout above 15 s.
- Run evidence is served at `/v1/runs/<run id>/…` on the same host and needs the same `Authorization` header. A video or an `evidence.zip` can be large; Caddy streams it with no size limit.

### WebRTC

WebRTC carries the viewer's stream and input over UDP, beside the WebSocket ([configuration.md](configuration.md#webrtc)). It does not go through the TLS proxy, and it is off by default. To turn it on:

1. Pick the UDP ports, one for each viewer page that can be open at the same time, for example `50000`–`50099`.
2. Allow those ports over UDP from the pages' networks: in the security group, and in the macOS firewall if it is on.
3. Set `viewer.webrtc` in `seiji.json`, with `candidates` set to the address pages reach the host at:
   ```json
   "viewer": { "webrtc": { "enabled": true, "ports": [50000, 50099], "candidates": ["203.0.113.10"] } }
   ```
4. Restart the daemon. In a viewer, **Stats** shows `Transport: WebRTC (UDP)` once the page plays the WebRTC stream. When it stays on `WebSocket`, the page cannot reach `candidates` on those ports.

## 12. Connect agents

Each person uses their own token. The MCP endpoint is `https://<host>/mcp` (Streamable HTTP) with the header `Authorization: Bearer <token>`. [mcp.md](mcp.md) documents the tools and the upload endpoint.

**Claude Code:**

```sh
claude mcp add --transport http seiji https://seiji.example.com/mcp --header "Authorization: Bearer sj_..."
```

**Other clients** take an `mcpServers` entry with a URL and headers. Some clients also want `"type": "http"`:

```json
{
  "mcpServers": {
    "seiji": {
      "url": "https://seiji.example.com/mcp",
      "headers": { "Authorization": "Bearer sj_..." }
    }
  }
}
```

**Uploads:** The server's instructions tell the agent to upload builds with `curl -H "Authorization: Bearer $SEIJI_TOKEN" … <server>/v1/apps`. Set `SEIJI_TOKEN` in the agent's environment:

```sh
export SEIJI_TOKEN=sj_...
```

**Check the token:** A valid token gets `400` (the request has no `X-Filename`); a refused one gets `401`:

```sh
curl -s -o /dev/null -w '%{http_code}\n' -X POST https://seiji.example.com/v1/apps -H "Authorization: Bearer $SEIJI_TOKEN"
```

**Download evidence:** Each run result has an `evidence_zip` link (absolute with `listen.publicUrl`). The same token downloads it:

```sh
curl -fsS -H "Authorization: Bearer $SEIJI_TOKEN" -o evidence.zip https://seiji.example.com/v1/runs/<run id>/evidence.zip
```

Then ask the agent to call `budget_status`.

## 13. Upgrade

Stopping the daemon releases every device. Tell the users first. The steps below upgrade by hand; the [root updater](#automatic-updates-with-the-root-updater) can do it instead, only when no lease is active.

1. Get the new code (in the clone):
   ```sh
   git pull
   ```
2. Build it, and the screen helper (step 3). Or check out the new release's tag and download its files instead ([From a release](#from-a-release), steps 2 to 4):
   ```sh
   cargo build --release
   ```
   ```sh
   swiftc -O -swift-version 5 -o target/seiji-sim sim/*.swift -framework VideoToolbox -framework CoreMedia -framework CoreVideo -framework IOSurface -framework Accelerate
   ```
3. Stop the daemon:
   ```sh
   sudo launchctl bootout system/dev.seiji.daemon
   ```
4. Install the binaries, both of them: a daemon older than its screen helper misreads the helper's frames (a newer daemon reads an older helper's frames).
   ```sh
   sudo install -o root -g wheel -m 755 target/release/seiji /usr/local/bin/seiji
   ```
   ```sh
   sudo install -o root -g wheel -m 755 target/seiji-sim /usr/local/bin/seiji-sim
   ```
5. Compare the deploy files with the installed copies, and install the ones that changed (steps 7 and 10):
   ```sh
   diff deploy/sudoers.seiji /etc/sudoers.d/seiji
   ```
   ```sh
   diff deploy/dev.seiji.daemon.plist /Library/LaunchDaemons/dev.seiji.daemon.plist
   ```
6. Check the config against the new version. It must load before the daemon starts: a key that no longer exists stops it. Coming from the JPEG viewer, remove `viewer.quality` (and set `viewer.bitrateKbps` if you want another bitrate, see [configuration.md](configuration.md#viewer)). This prints the first error, or nothing:
   ```sh
   sudo -u seiji /usr/local/bin/seiji usage -c /usr/local/etc/seiji/seiji.json >/dev/null
   ```
7. Start the daemon:
   ```sh
   sudo launchctl bootstrap system /Library/LaunchDaemons/dev.seiji.daemon.plist
   ```

Seiji has no schema migrations: at start it creates missing tables (`CREATE TABLE IF NOT EXISTS`) and changes nothing else. Back up `seiji.db` before an upgrade ([configuration.md](configuration.md#the-data-directory)).

After an upgrade, run `sudo -u seiji seiji doctor <user> --platform ios`. It checks AXe, the screen helper and the capture as the user's account. If the host predates recorded runs, install AXe first ([AXe](#axe)); the `runs` table is created at the next start.

The clients follow the server. Within an hour, every Tern plugin runs `seiji update`, which brings it and the user's CLI to the commit the server now reports ([cli.md](cli.md#seiji-update)). The clients fetch that commit from the repository, so build the server only from a pushed commit. The server reports the commit it is built from (`git rev-parse HEAD`), even when the clone has local changes.

### Automatic updates with the root updater

`seiji updater` installs each newer signed release by itself, and puts the previous version back when the new one is not healthy ([cli.md](cli.md#seiji-updater) lists its steps). launchd runs it as root every 15 minutes. It restarts the daemon only in the hours you allow and only when the daemon has no active lease.

**Why a root job, and what it trusts.** `/usr/local/bin/seiji` is owned by root, and sudo runs the root helpers from it, so the daemon account must never write it. The updater is a separate root job that the daemon cannot start: it is not in sudoers. It reads only its own config, `/usr/local/etc/seiji/updater.json`, and refuses it unless root owns the file and its directory and nobody else may write them. It never reads `seiji.json` or the database. It installs only a release whose manifest is signed with the release key, on its channel, and not older than what runs. The daemon only answers whether it may restart now: it can delay an update, but it cannot choose what gets installed. [security.md](security.md#the-root-updater) has the full review.

1. Check that the binary you installed in [step 3](#install-the-binaries) pins the release key. This prints nothing when it does; otherwise it prints `this build pins no release key` and you set `publicKey` in step 2:
   ```sh
   seiji release verify /dev/null /dev/null 2>&1 | grep 'pins no release key'
   ```
2. Write the config, owned by root. Every key has a default ([configuration.md](configuration.md#the-updater-config)). This one allows restarts from 02:00 to 05:00 UTC; add `"publicKey": "<the second line of release/signing.pub>"` if step 1 said so:
   ```sh
   echo '{ "windowHours": [2, 3, 4] }' | sudo tee /usr/local/etc/seiji/updater.json
   ```
   ```sh
   sudo chown root /usr/local/etc/seiji/updater.json && sudo chmod 644 /usr/local/etc/seiji/updater.json
   ```
3. Check that the config, its directory and `/usr/local/bin` belong to root and that only root may write them (`drwxr-xr-x root`, `-rw-r--r-- root`):
   ```sh
   ls -ld /usr/local/etc/seiji /usr/local/etc/seiji/updater.json /usr/local/bin
   ```
4. Run one check by hand. Its last line says what it did: `up to date: …`, `deferred: …`, `skipped: …` or `installed <version>`:
   ```sh
   sudo /usr/local/bin/seiji updater
   ```
5. Install the plist [`deploy/dev.seiji.updater.plist`](../deploy/dev.seiji.updater.plist), and load it. It runs `/usr/local/bin/seiji updater` every 15 minutes (`StartInterval` 900) and writes to `/usr/local/var/log/seiji-updater.log`:
   ```sh
   sudo install -m 644 deploy/dev.seiji.updater.plist /Library/LaunchDaemons/
   ```
   ```sh
   sudo launchctl bootstrap system /Library/LaunchDaemons/dev.seiji.updater.plist
   ```
6. Read its log:
   ```sh
   tail /usr/local/var/log/seiji-updater.log
   ```

On Linux, write the same config with `sudo chown root:root`, leave out `simBin` (it defaults to none there), and install [`deploy/seiji-updater.service`](../deploy/seiji-updater.service) and [`deploy/seiji-updater.timer`](../deploy/seiji-updater.timer). The log goes to the journal (`journalctl -u seiji-updater`):

```sh
sudo install -m 644 deploy/seiji-updater.service deploy/seiji-updater.timer /etc/systemd/system/ && sudo systemctl daemon-reload && sudo systemctl enable --now seiji-updater.timer
```

- **Versions.** Each installed version stays in `/usr/local/libexec/seiji/<version>/`; the newest three are kept (`keepVersions`).
- **Rollback.** When the new version does not pass its health check within 300 s (`healthTimeoutSeconds`), the updater puts the previous version back, restarts the daemon and writes the reason to `/usr/local/libexec/seiji/failed/<version>`. It does not try that release again; delete the file to let it.
- **Leases.** The updater asks the daemon before the download and again right before the restart. On a single host, a lease that starts in the seconds between the last answer and the restart ends with `server_shutdown`. A node of a cluster drains before it says yes, so no lease starts then.
- **In a cluster.** Every node's updater runs as here; the nodes take the release one at a time, canaries first, in a [rollout](concepts.md#rollouts). With `cluster.updates.mode` `approve` (the default) start each rollout with `seiji cluster update approve <version>`; follow it with `seiji cluster update status`.
- **Host requirements.** A release that needs a newer macOS, Xcode or AXe is skipped with the reason in the log. The updater installs none of them.
- **Turn it off:** `sudo launchctl bootout system/dev.seiji.updater` (`sudo systemctl disable --now seiji-updater.timer` on Linux).

## 14. Uninstall

1. Stop and unload the updater, if you turned it on, and the daemon. This releases every device:
   ```sh
   sudo launchctl bootout system/dev.seiji.updater
   ```
   ```sh
   sudo launchctl bootout system/dev.seiji.daemon
   ```
2. Remove the plists:
   ```sh
   sudo rm -f /Library/LaunchDaemons/dev.seiji.updater.plist /Library/LaunchDaemons/dev.seiji.daemon.plist
   ```
3. Remove the sudoers rule:
   ```sh
   sudo rm /etc/sudoers.d/seiji
   ```
4. List the tenant accounts:
   ```sh
   dscl . -read /Groups/seiji-tenants GroupMembership
   ```
5. Delete each tenant account record:
   ```sh
   sudo dscl . -delete /Users/seiji-alice
   ```
6. Delete its home (its workspace and simulators):
   ```sh
   sudo rm -rf /Users/seiji-alice
   ```
7. Delete the tenant group:
   ```sh
   sudo dseditgroup -o delete seiji-tenants
   ```
8. Delete the daemon account:
   ```sh
   sudo sysadminctl -deleteUser seiji
   ```
9. Delete the data, the config and the log:
   ```sh
   sudo rm -rf /usr/local/var/seiji /usr/local/etc/seiji /usr/local/var/log/seiji.log /usr/local/var/log/seiji-updater.log
   ```
10. Delete the binaries:
   ```sh
   sudo rm -rf /usr/local/bin/seiji /usr/local/bin/seiji-sim /usr/local/libexec/seiji
   ```

Check for emulators that are still running with `ps -axo user,pid,command | grep -- '[-]avd '`. Remove `/opt/maestro`, `/opt/android-sdk` and `/opt/android-avd` if nothing else uses them, and AXe with `brew uninstall axe`.

## 15. Local development (shared mode)

On a laptop you run everything as yourself, with no daemon account, no sudoers rule and no tenant accounts.

1. Install Xcode with an iOS runtime, AXe and Rust (see [step 2](#2-prepare-the-host)). Java 17 and Maestro are optional; Maestro can stay in `~/.maestro`. Build the screen helper (step 3) and set `viewer.simBin` to `target/seiji-sim` in your clone, with its full path.
2. Write a config outside the repository, for example `~/seiji-dev/seiji.json`. Start from the smallest example in [configuration.md](configuration.md#full-example). To use `run_flow`, add `maestro`, with your paths:
   ```json
   "maestro": {
     "bin": "/Users/<you>/.maestro/bin/maestro",
     "javaHome": "/opt/homebrew/opt/openjdk@17"
   }
   ```
   The default `dataDir` (`./data`) resolves next to the config file. The run links are server-relative until you set `listen.publicUrl` (for example `"http://localhost:4780"`).
3. Point the commands at it:
   ```sh
   export SEIJI_CONFIG=~/seiji-dev/seiji.json
   ```
4. Add yourself (in the clone). It prints a token:
   ```sh
   cargo run -- user add me
   ```
5. Check the host:
   ```sh
   cargo run -- doctor me
   ```
6. Start the server on `127.0.0.1:4780`:
   ```sh
   cargo run -- serve
   ```
7. Connect your agent:
   ```sh
   claude mcp add --transport http seiji http://localhost:4780/mcp --header "Authorization: Bearer sj_..."
   ```

Keep these in mind:

- Every device, every AXe command, every Maestro flow and every XCTest bundle runs as you. They can read what you can read.
- At each start, `seiji serve` deletes every simulator in your device set whose name starts with `seiji-`. Do not give your own simulators that prefix.
- `cargo test` runs the end-to-end tests over real HTTP and MCP with a fake device layer (`FakeDevices` in `tests/common/mod.rs`) and a stub `maestro`. It needs no simulator and no AXe.

## 16. Linux host (Android only)

A Linux host runs Android emulators; it has no iOS. It uses the same paths as a Mac: the binary in `/usr/local/bin/seiji`, the config in `/usr/local/etc/seiji/seiji.json` and the data in `/usr/local/var/seiji`. So the same sudoers file and the same `isolation.helper` work. The steps above apply, except the ones below. The commands are for Debian and Ubuntu; other distributions have the same tools under other package names.

> **Not tested:** Android emulators as a tenant account on a real Linux host. Run `seiji doctor <user> --platform android` for each user before you give out the token.

### Packages and KVM

1. Check that the host has KVM. Bare metal has it; a virtual machine needs nested virtualization. The device must exist:
   ```sh
   ls -l /dev/kvm
   ```
2. Install Java 17 for the SDK tools and Maestro, `zip` for `evidence.zip`, `unzip` for the SDK, and `sudo`:
   ```sh
   sudo apt-get install -y openjdk-17-jdk-headless zip unzip sudo
   ```
3. Install the Android SDK as in [Android SDK and AVDs](#android-sdk-and-avds-optional), with these changes: the "Command line tools only" package for Linux (`commandlinetools-linux-*_latest.zip`); `JAVA_HOME=/usr/lib/jvm/java-17-openjdk-amd64` (`-arm64` on arm64); the system image `system-images;android-35;google_apis;x86_64` on an x86_64 host; and the tenant group from `groupadd`:
   ```sh
   sudo groupadd --system seiji-tenants
   ```
   `chown -R root:seiji-tenants /opt/android-avd` then works as on a Mac.
4. Check that the emulator can use KVM:
   ```sh
   /opt/android-sdk/emulator/emulator -accel-check
   ```

`/dev/kvm` belongs to the group `kvm` on most distributions. `seiji tenant provision` adds each tenant account to it. In shared mode the emulators run as the daemon account, so add `seiji` to it yourself (after you create the account):

```sh
sudo usermod --append --groups kvm seiji
```

### Binary and daemon account

1. Install the binary owned by root (Linux has no `wheel` group on Debian and Ubuntu). There is no `seiji-sim` on Linux:
   ```sh
   sudo install -o root -g root -m 755 seiji /usr/local/bin/seiji
   ```
2. Create the daemon account, a system account with no login shell. Its home `/var/lib/seiji` holds the emulator and Maestro files in shared mode:
   ```sh
   sudo useradd --system --user-group --home-dir /var/lib/seiji --create-home --shell /usr/sbin/nologin seiji
   ```
3. Check that it is not in `sudo`, `wheel`, `adm` or `seiji-tenants`:
   ```sh
   id seiji
   ```
4. Create the directories. There is no log file: the daemon logs to the journal.
   ```sh
   sudo mkdir -p /usr/local/var/seiji /usr/local/etc/seiji
   ```
   ```sh
   sudo chown seiji /usr/local/var/seiji
   ```
5. Write the config as in [step 6](#6-write-the-config-file), with `sudo install -o root -g root -m 644`. Remove the `ios` section, set `capacity.ios` to `0`, and leave out `axe` and `viewer` (the viewer works on iOS only).

### Sudoers and tenant accounts

[`deploy/sudoers.seiji`](../deploy/sudoers.seiji) works unchanged: the helper path is the same. Install it as in [step 7](#7-install-the-sudoers-rule). Debian, Ubuntu and Fedora read `/etc/sudoers.d` by default; check that `/etc/sudoers` has the line `@includedir /etc/sudoers.d` (or `#includedir`).

`sudo seiji tenant provision alice` works as on a Mac, with the Linux tools ([cli.md](cli.md#seiji-tenant-provision)): it creates the group with `groupadd` if needed, and the account `seiji-alice` with `useradd`: uid 1000 or higher, primary group `seiji-tenants`, home `/home/seiji-alice` with mode `700`. Then it locks the password, sets the shell to `/usr/sbin/nologin`, and adds the account to `kvm` when the group exists. Tenant accounts need uid 1000 or higher and must not be in `sudo`, `wheel`, `adm` or the root group.

### Run the daemon with systemd

[`deploy/seiji.service`](../deploy/seiji.service) is the counterpart of the launchd plist. It runs `/usr/local/bin/seiji serve --config /usr/local/etc/seiji/seiji.json` as `seiji` at boot, restarts it when it exits (`Restart=always`), sends `SIGTERM` to the daemon only and gives it 120 s to release devices (`KillMode=mixed`, `TimeoutStopSec=120`), and sets `RUST_LOG=seiji=info`. It makes `/usr`, `/boot` and `/etc` read-only for the daemon and everything it starts, except `/usr/local/var/seiji` (`ProtectSystem=full`, `ReadWritePaths=`), and gives the service its own `/tmp`. It does not set `NoNewPrivileges=`: under `os_user` the daemon reaches the root helpers through sudo, which is setuid root. The comments in the file list the other options it leaves out and why.

1. Install the unit:
   ```sh
   sudo install -m 644 deploy/seiji.service /etc/systemd/system/
   ```
2. Load it, and start it now and at boot:
   ```sh
   sudo systemctl daemon-reload
   ```
   ```sh
   sudo systemctl enable --now seiji
   ```
3. Check that it runs, and read the log. It ends with `seiji listening on http://127.0.0.1:4780/mcp`:
   ```sh
   systemctl status seiji
   ```
   ```sh
   journalctl -u seiji -e
   ```

| Task | Command |
|---|---|
| Restart (graceful: devices are released with `server_shutdown`) | `sudo systemctl restart seiji` |
| Stop | `sudo systemctl stop seiji` |
| Stop and do not start at boot | `sudo systemctl disable --now seiji` |

To upgrade, install the new binary as above and restart. To uninstall, run `sudo systemctl disable --now seiji`, remove the unit and the sudoers rule, delete each tenant account with `sudo userdel -r seiji-alice`, then `sudo groupdel seiji-tenants`, `sudo userdel -r seiji`, and the directories and the binary as on a Mac.

### Block the instance metadata service

On a cloud instance, a Maestro flow or an app in an emulator can reach the instance metadata service at `169.254.169.254` (and `fd00:ec2::254` on AWS over IPv6). The emulator's network traffic leaves through sockets of the emulator process, so it belongs to the tenant account. This rule refuses both addresses to the daemon account (owner `seiji`) and to every tenant account (primary group `seiji-tenants`). Root and your admin account keep access.

1. Write the rule to `/etc/nftables.d/seiji-metadata.nft` (create the directory with `sudo mkdir -p /etc/nftables.d`):
   ```text
   table inet seiji_metadata {
     chain output {
       type filter hook output priority filter; policy accept;
       ip daddr 169.254.169.254 meta skuid "seiji" reject
       ip daddr 169.254.169.254 meta skgid "seiji-tenants" reject
       ip6 daddr fd00:ec2::254 meta skuid "seiji" reject
       ip6 daddr fd00:ec2::254 meta skgid "seiji-tenants" reject
     }
   }
   ```
2. Check it and load it:
   ```sh
   sudo nft -c -f /etc/nftables.d/seiji-metadata.nft && sudo nft -f /etc/nftables.d/seiji-metadata.nft
   ```
3. Load it at boot: add `include "/etc/nftables.d/seiji-metadata.nft"` to `/etc/nftables.conf`, then:
   ```sh
   sudo systemctl enable nftables
   ```
4. Check that the daemon account is refused: curl fails at once with `Couldn't connect to server`. Do the same with `sudo -u seiji-alice` for a tenant account.
   ```sh
   sudo -u seiji curl -sS -m 3 http://169.254.169.254/
   ```
5. See the uid and gid that nft resolved; with `counter` added before `reject`, it also counts the refused packets:
   ```sh
   sudo nft list table inet seiji_metadata
   ```

Create the accounts before you load the rule: nft resolves the names when it loads the file. The rule does not replace step 8 of the [operator checklist](security.md#operator-checklist): still give the instance no IAM role with permissions.

## 17. Start a cluster

A cluster is several hosts on one replicated store, `rqlite` ([design/cluster.md](design/cluster.md)). The first node starts it; every other host joins it with `seiji node join` and a join token. On a host, both run as root: they write the node's files into `/usr/local/etc/seiji/cluster`, install `rqlited` and the daemon as services (launchd or systemd), and check the node with `seiji doctor --cluster`. [cli.md](cli.md#seiji-cluster-init) lists every step, and [security.md](security.md#the-root-commands-of-a-node) reviews them.

> **Tested on Linux only:** CI runs `cluster init --role control` and `node join` on a Linux runner with systemd, the container and Kubernetes ([testing.md](testing.md#the-image-and-the-control-node)). launchd, a Mac's join and `os_user` tenants across a join are not tested on a real host: try them on test hosts first.

### Prepare every host

1. Install the binary and create the daemon account and the directories: steps [3](#3-build-and-install-the-binary), [4](#4-create-the-daemon-account) and [5](#5-create-the-data-and-config-directories) (on Linux, [step 16](#binary-and-daemon-account)). On a device host, also prepare the host, write its config and check it: steps 2 and 6 to 9. Skip step 10: the commands install the daemon's service themselves.
2. Install `rqlited` 10.10 or later, owned by root, at `/usr/local/bin/rqlited`. On a Mac:
   ```sh
   brew install rqlite && sudo install -o root -g wheel -m 755 "$(brew --prefix)/bin/rqlited" /usr/local/bin/rqlited
   ```
   On Linux, the release that the [container image](#container-image) pins; check its SHA-256 against the `Dockerfile`'s `RQLITE_SHA256_AMD64` (or `_ARM64`):
   ```sh
   curl -fsSLO https://github.com/rqlite/rqlite/releases/download/v10.10.2/rqlite-v10.10.2-linux-amd64.tar.gz && sha256sum rqlite-v10.10.2-linux-amd64.tar.gz
   ```
   ```sh
   tar -xzf rqlite-v10.10.2-linux-amd64.tar.gz && sudo install -o root -g root -m 755 rqlite-v10.10.2-linux-amd64/rqlited /usr/local/bin/rqlited
   ```
3. Check that the config directory is root's alone (`drwxr-xr-x root`); the commands refuse to write there otherwise:
   ```sh
   ls -ld /usr/local/etc/seiji
   ```
4. Put the host on the node network (Tailscale, Cloudflare Mesh or a LAN, [cluster.md](design/cluster.md#node-network-options)). Allow ports 4781 (node API), 4001 (rqlite HTTP) and 4002 (Raft) between the nodes, and 4782 (enrollment) on the first node from the hosts that join. Keep the clocks in sync (`timed` on macOS, `chrony` on Linux).

### Start the cluster on the control node

The control node runs no devices; a small Linux VM, a container or a pod is enough. It runs one of three ways, each from the same binary:

| Way | Command | Fits |
|---|---|---|
| [A plain host](#the-control-node-on-a-plain-host) | `sudo seiji cluster init --role control`: systemd units (launchd on a Mac) | a small VM, an always-on box |
| [A container](#the-control-node-in-a-container) | [`compose.yaml`](../compose.yaml): `seiji cluster run-control` | Docker or Podman on any host |
| [Kubernetes](#the-control-node-in-kubernetes) | [`deploy/k8s/`](../deploy/k8s/): a StatefulSet of one | a cluster you already run |

Run one control node only, in a failure domain of its own: it is a Raft voter.

### The control node on a plain host

Prepare the host first ([Prepare every host](#prepare-every-host)). Without a `seiji.json`, `cluster init` writes one (no platforms, `shared` isolation).

1. Start the cluster. It prints the token of the admin user `admin` once, and the checks:
   ```sh
   sudo seiji cluster init --role control --node-id control-1 --network tailscale
   ```
2. Copy the root CA's key, `/usr/local/etc/seiji/ca/root-ca-key.pem`, to offline storage, then delete it from the host: it only signs a new enrollment CA.
   ```sh
   sudo rm /usr/local/etc/seiji/ca/root-ca-key.pem
   ```
3. Check the services: `systemctl status seiji seiji-rqlited` on Linux, `sudo launchctl print system/dev.seiji.rqlited` on a Mac. The cluster's state:
   ```sh
   sudo -u seiji seiji cluster status
   ```

An existing single host can start the cluster instead: `sudo seiji cluster init --role device` on it stops its daemon (its leases end), loads its `seiji.db` into the new store, and its users keep their tokens. The enrollment CA then lives on that device host ([security.md](security.md#which-nodes-hold-the-enrollment-ca)). To keep the enrollment CA on a control node in a container or in Kubernetes instead, that node's first start loads the file, and the single host joins afterwards: [Move a single host into the cluster](#move-a-single-host-into-the-cluster).

### The control node in a container

[`compose.yaml`](../compose.yaml) runs the [image](#container-image) with `seiji cluster run-control` ([cli.md](cli.md#seiji-cluster-run-control)): one container, `rqlited` and `seiji serve` as its children, the state on the volume `data`. It makes no CA: you make it once on a trusted machine and give it as secrets. The root CA's key never goes to the container.

1. Make the cluster CA, with the binary or the image:
   ```sh
   docker run --rm --user "$(id -u):$(id -g)" -v "$PWD:/out" ghcr.io/orbi-edu/seiji:v0.6.0 seiji cluster ca init --dir /out/secrets
   ```
2. Move `secrets/root-ca-key.pem` to offline storage and delete it here. Give the other files to the image's user, keys readable by it alone:
   ```sh
   sudo chown 10001:10001 secrets/*.pem && sudo chmod 600 secrets/*-key.pem
   ```
3. In `compose.yaml`, set the node id (`SEIJI_NODE_ID`), the name other nodes reach this host by (`SEIJI_ADVERTISE`, and the same name in `extra_hosts`: inside the container it must reach the container itself), and pin the image's tag. For seats, quotas or `publicUrl`, mount a `seiji.json` without `cluster`, `store` and platforms as `SEIJI_BASE_CONFIG` (the commented `configs` lines); the first start reads it once. Its `dataDir` must be under `/data`, or the store would not outlive the container. To start from a single host's `seiji.db`, follow [Move a single host into the cluster](#move-a-single-host-into-the-cluster) before step 4.
4. Start it. The first start runs the steps of `cluster init` and its checks, then serves:
   ```sh
   docker compose up -d && docker compose logs -f control
   ```
5. Get the first admin's token (not after an import: there is no first admin, and the users' own tokens work). It is never logged; this prints it to your terminal only, once:
   ```sh
   docker compose exec control seiji user rotate-token admin
   ```
6. Check the cluster from inside the container (`SEIJI_CONFIG` points at `/data/etc/seiji.json`):
   ```sh
   docker compose exec control seiji cluster status
   ```

Port 4780 (MCP, the admin API) is published on `127.0.0.1` only, for the tunnel connector or the reverse proxy on the host ([step 11](#11-put-tls-in-front)); 4781, 4782, 4001 and 4002 are for the node network: allow them from the other nodes only. `docker compose down` stops the daemon first (it releases its leases) and then `rqlited`; the volume keeps the node. A later `up` is the same node; it refuses another `SEIJI_NODE_ID` or `SEIJI_ADVERTISE`, and a volume whose config says the node started but whose `/data/state/rqlite` has no Raft state (it would make a new, empty cluster), unless it is asked to restore a backup there ([A first node in a container or in Kubernetes](#a-first-node-in-a-container-or-in-kubernetes)). A first start that stopped before it wrote the config's `cluster` section is started over at the next `up`. Update by changing the image's tag, one release at a time ([Updates](design/cluster.md#updates)).

### The control node in Kubernetes

[`deploy/k8s/base`](../deploy/k8s/base) is a kustomize base: a StatefulSet of one pod (`seiji-control-0`, non-root, read-only root filesystem, `seccomp` `RuntimeDefault`, every capability dropped, no service account token), a PersistentVolumeClaim per pod (`data-seiji-control-0`, kept when the StatefulSet goes), three Services, a PodDisruptionBudget and a NetworkPolicy. The pod's name is the node id and rqlite's, and the advertised name does not change, so a rescheduled pod keeps its Raft identity.

| Service | Ports | Endpoints |
|---|---|---|
| `seiji-control` (headless) | 4781, 4782, 4001, 4002 | the pod, ready or not: its name `seiji-control-0.seiji-control.<namespace>.svc` |
| `seiji-node` | 4781, 4782, 4001, 4002 | the pod, ready or not, behind one ClusterIP, for a tunnel route or a proxy |
| `seiji` | 4780 | the ready pod only, for the ingress or the tunnel's public hostname |

The node ports never wait for readiness: a restarted pod is ready only once its store answers, which takes the other voters' Raft votes, so they must reach it first. The PodDisruptionBudget (`maxUnavailable: 0`) makes `kubectl drain` wait on a ready pod; a pod that is not ready (a crash loop) may be evicted (`unhealthyPodEvictionPolicy: AlwaysAllow`), so it never blocks a drain.

| Overlay | Node network | What it adds |
|---|---|---|
| none (the base) | the Kubernetes cluster only | the pod's name in the headless Service, `seiji-control-0.seiji-control.<namespace>.svc.cluster.local:4781` |
| [`tailscale`](../deploy/k8s/overlays/tailscale) | a tailnet | a `tailscale` sidecar (pinned by digest, `NET_ADMIN` and `NET_RAW` only; it needs `/dev/net/tun`), its state Secret (so the pod keeps its tailnet name), a ServiceAccount whose token only the sidecar mounts, and a Role for that one Secret |
| [`mesh`](../deploy/k8s/overlays/mesh) | Cloudflare Mesh | a `cloudflared` sidecar; the tunnel routes the ClusterIP of `seiji-node` to WARP clients; see the file for the path back to the Mesh nodes |
| [`lan`](../deploy/k8s/overlays/lan) | a LAN or a peered network | an internal LoadBalancer for the node ports (ready or not), and its source range in the NetworkPolicy |

Each overlay's `kustomization.yaml` lists the values to set (names, Secrets, address ranges); the repository has no real ones.

1. Make the cluster CA as in the container way (step 1), move the root CA's key offline, then create the Secret from the other five files (or let your secrets manager create `seiji-ca` with those keys):
   ```sh
   kubectl create namespace seiji && kubectl -n seiji create secret generic seiji-ca --from-file=secrets/
   ```
2. Copy an overlay, set its values, pin the image (`kustomize edit set image ghcr.io/orbi-edu/seiji:v0.6.0`, or from the ECR mirror: `kustomize edit set image ghcr.io/orbi-edu/seiji=<account>.dkr.ecr.<region>.amazonaws.com/seiji:v0.6.0`), and apply it. For seats, quotas or `publicUrl`, add a patch that mounts a ConfigMap with a `seiji.json` (without `cluster`, `store` and platforms) and sets `SEIJI_BASE_CONFIG` to its path: the first start reads it once. To start from a single host's `seiji.db`, do not apply it yet: follow [Move a single host into the cluster](#move-a-single-host-into-the-cluster), which applies it with the import.
   ```sh
   kubectl apply -n seiji -k deploy/k8s/overlays/tailscale
   ```
3. Wait for the pod. The first start runs the steps of `cluster init` before `/healthz` answers (the startup probe allows 5 minutes):
   ```sh
   kubectl -n seiji rollout status statefulset/seiji-control
   ```
4. Get the first admin's token (not after an import: there is no first admin, and the users' own tokens work). It is never logged; this prints it to your terminal only, once:
   ```sh
   kubectl -n seiji exec seiji-control-0 -- seiji user rotate-token admin
   ```
5. Let what serves HTTP reach the pod, for the NetworkPolicy: label the ingress controller's or tunnel connector's pods `seiji/entry=true`, and set `change-me-entry` in `base/networkpolicy.yaml` (in your copy or a patch) to their namespace. A proxy of the node network in its own namespace takes `seiji/node-network=true` and `change-me-node-network`. Each rule needs both the namespace's name and the label: a label alone can be set by anyone who may create a pod somewhere. Traffic a sidecar carries arrives inside the pod and needs neither.

A pod that moves keeps its node: the same volume, id and name. It refuses to start on a volume whose config says the node started but whose `<dataDir>/rqlite` has no Raft state: restore a backup there with `SEIJI_RESTORE` ([A first node in a container or in Kubernetes](#a-first-node-in-a-container-or-in-kubernetes)), or give a new cluster an empty volume (`kubectl -n seiji delete pvc data-seiji-control-0` with the pod gone). A first start that stopped before it wrote the config's `cluster` section is started over at the next start. `kubectl drain` waits on the PodDisruptionBudget: move the pod yourself (`kubectl -n seiji delete pod seiji-control-0`) while the other voters are up. Never scale the StatefulSet: one pod, one vote.

### Create a join token

On the control node, or from your Mac with `--remote` once the admin API is behind TLS ([step 11](#11-put-tls-in-front), [cli.md](cli.md#remote-mode)). It prints the join command and, once, the token. `--approve` makes the node wait for `seiji cluster approve`:

```sh
sudo -u seiji seiji cluster token create --role device --labels site=office --ttl 1h
```

In a container or a pod, the same command runs in it, as the image's user:

```sh
kubectl -n seiji exec seiji-control-0 -- seiji cluster token create --role device --labels site=office --ttl 1h
```

The joining host must reach the control node's advertised name on 4782, 4781, 4001 and 4002, and the control node the host's addresses on 4781, 4001 and 4002.

### Join a Mac

On the Mac, after steps 2 to 9, run the printed command and paste the token when it asks. Under `os_user` it creates the tenant account of every user of the cluster:

```sh
sudo seiji node join https://control-1.example.ts.net:4782 --control control-1 --ca sha256:<hex> --token - --network auto
```

It ends with the checks of `seiji doctor --cluster`. Then check a user's device path, as in [step 9](#9-check-the-host-with-seiji-doctor):

```sh
sudo -u seiji seiji doctor alice --platform ios
```

`seiji cluster nodes` on the control node shows the Mac `active` with its models. Give the node its own public hostname for viewer and forward links (`cluster.publicUrl`, [configuration.md](configuration.md#cluster)), then restart the daemon.

### Join a Linux host

The same command, after [step 16](#16-linux-host-android-only) (its config with the `android` section). The services are the systemd units `seiji.service` and `seiji-rqlited.service`:

```sh
sudo seiji node join https://control-1.example.ts.net:4782 --control control-1 --ca sha256:<hex> --token - --network tailscale
```

```sh
systemctl status seiji seiji-rqlited
```

### Move a single host into the cluster

A host that serves alone today keeps its users, their tokens and its ledger in the cluster. Either it starts the cluster itself with `sudo seiji cluster init --role device` ([The control node on a plain host](#the-control-node-on-a-plain-host)), or a control node in a container or in Kubernetes starts it from the host's `seiji.db` and the host joins afterwards as a device node. This section is the second way. The control node must not have started yet: only its first start imports ([cli.md](cli.md#seiji-cluster-run-control)).

Pick the node id the single host will join with, for example `mac-1`. Its leases and builds go to that node, whose disk holds them; the control node takes none.

1. Write the base config (`SEIJI_BASE_CONFIG`, step 3 of the container way or step 2 of Kubernetes). No first admin is made with an import, so list the single host's admins in its `adminUsers`; give it at least as many `seats` as the host has users, and the host's quotas.
2. Stop the single host's daemon, so it ends its leases (`server_shutdown`) and writes nothing more: `sudo launchctl bootout system/dev.seiji.daemon` on a Mac, `sudo systemctl stop seiji` on Linux. Keep it stopped until it joins: what it would write after the copy is lost.
3. Copy its `<dataDir>/seiji.db` (`/usr/local/var/seiji/seiji.db` by default) onto the control node's volume, under `/data/import/`, owned by the image's user (uid `10001`). A clean stop leaves no `seiji.db-wal` beside it; if one is there, copy it beside the file too. The image has no shell, so use a throwaway container or pod. With Docker Compose (the volume is `seiji_data`):
   ```sh
   docker run --rm -v seiji_data:/data -v "$PWD:/in:ro" busybox sh -c 'mkdir -p /data/import && cp /in/seiji.db* /data/import/ && chown -R 10001:10001 /data'
   ```
   In Kubernetes, make the StatefulSet's volume claim yourself (the same name, size and access mode as its `volumeClaimTemplates`; the StatefulSet takes it over), copy the file through a pod that runs as the image's user, then delete the pod:
   ```sh
   kubectl -n seiji apply -f - <<'EOF'
   apiVersion: v1
   kind: PersistentVolumeClaim
   metadata:
     name: data-seiji-control-0
   spec:
     accessModes: ["ReadWriteOnce"]
     resources:
       requests:
         storage: 5Gi
   ---
   apiVersion: v1
   kind: Pod
   metadata:
     name: seiji-import
   spec:
     securityContext:
       runAsNonRoot: true
       runAsUser: 10001
       runAsGroup: 10001
       fsGroup: 10001
       seccompProfile:
         type: RuntimeDefault
     containers:
       - name: copy
         image: busybox:1.37
         command: ["sleep", "3600"]
         securityContext:
           allowPrivilegeEscalation: false
           capabilities:
             drop: ["ALL"]
         volumeMounts:
           - name: data
             mountPath: /data
     volumes:
       - name: data
         persistentVolumeClaim:
           claimName: data-seiji-control-0
   EOF
   ```
   ```sh
   kubectl -n seiji wait --for=condition=Ready pod/seiji-import && kubectl -n seiji exec seiji-import -- mkdir -p /data/import && kubectl -n seiji cp seiji.db seiji-import:/data/import/seiji.db && { [ ! -e seiji.db-wal ] || kubectl -n seiji cp seiji.db-wal seiji-import:/data/import/seiji.db-wal; } && kubectl -n seiji delete pod seiji-import
   ```
4. Start the control node for the first time with `SEIJI_IMPORT` (the file) and `SEIJI_IMPORT_NODE` (the node id of step 1's host). With Docker Compose, add both to the service's `environment`, then start it as in step 4 of the container way:
   ```yaml
   SEIJI_IMPORT: /data/import/seiji.db
   SEIJI_IMPORT_NODE: mac-1
   ```
   In Kubernetes, add a patch to your overlay's `kustomization.yaml` (`patches: [{ path: import-patch.yaml }]`) and apply it as in step 2 of the Kubernetes way. It also gives the first start 30 minutes before the startup probe fails, instead of 5: the copy and the load of a large file take longer than a first start without an import, and a pod the probe restarts in the middle of the import has to start it over.
   ```yaml
   # import-patch.yaml
   apiVersion: apps/v1
   kind: StatefulSet
   metadata:
     name: seiji-control
   spec:
     template:
       spec:
         containers:
           - name: seiji
             env:
               - name: SEIJI_IMPORT
                 value: /data/import/seiji.db
               - name: SEIJI_IMPORT_NODE
                 value: mac-1
             startupProbe:
               # 360 × 5 s: 30 minutes for the import.
               failureThreshold: 360
   ```
   The first start writes the config's `cluster` and `store` sections, loads the file into the new store, gives the host's leases and builds to `mac-1`, and starts serving. Wait for the line `imported /data/import/seiji.db. Remove --import and --import-node …` in the log. A first start whose import fails puts the volume back as it was before it, and the next start tries again. A first start that is killed during the import (a probe's restart, or a stop that outlasts the grace period) leaves `/data/etc/import-unfinished`: the next start with `SEIJI_IMPORT` undoes what it left and imports again, and a start without it is refused.
5. Remove `SEIJI_IMPORT` and `SEIJI_IMPORT_NODE` (from `environment`, then `docker compose up -d`; or take the patch out, with its `startupProbe`, and apply again): a later start with them is refused. Check the users from the control node (`docker compose exec control seiji user list`, or `kubectl -n seiji exec seiji-control-0 -- seiji user list`): they are the host's, with their tokens. There is no first admin; sign in with an admin's existing token (`seiji login`). The copy in `/data/import/` holds what the store holds; delete it with the same kind of throwaway container or pod while the control node is stopped, or keep it as the host's last state.
6. Join the single host as a device node with the node id of the import ([Create a join token](#create-a-join-token), then [Join a Mac](#join-a-mac) or [Join a Linux host](#join-a-linux-host)), adding `--node-id mac-1` to the join command. Its daemon then runs on the cluster's store, not on its `seiji.db`. Its first start ends any lease that was still active in the file (`server_restart`, billed up to its last activity; a daemon that stopped cleanly left none), and its retention finds its builds.

### Take a host out

`sudo seiji node leave` drains the node, waits up to 10 minutes for its leases (`--force` ends them after that), removes it from the cluster, stops and removes its services and deletes its key and its copy of the store ([cli.md](cli.md#seiji-node-join-and-seiji-node-leave)). A host that is gone for good is removed from another node with `seiji cluster remove <node>`.

### Back up the store

With a [`storage`](configuration.md#storage) section on the nodes, the cluster backs up its store every hour into the bucket, under `<prefix>backups/` ([`backup`](configuration.md#backup)). One node takes each hour; nothing else is needed. Check that a backup is `done` every hour, and take one before a risky change:

```sh
sudo -u seiji seiji cluster backup list
sudo -u seiji seiji cluster backup now
```

Both also work from your Mac with `--remote`; there `backup now` returns once the node has claimed the backup, and `backup list` shows when it is `done`. Give `<prefix>backups/` a lifecycle rule longer than `backup.keepDays` (30 days by default), not the few days of the builds' rule, and keep the bucket private and encrypted: a backup holds every user's token hash and the whole ledger ([security.md](security.md#backups-of-the-store)). A single host with `storage` backs up its `seiji.db` the same way.

### Restore the store from a backup

Restore only when the store itself is gone or wrong: every voter lost its copy, or a mistake was written that must be undone (rqlite copies a mistake to every voter). One lost voter needs no restore: it catches up from the others when it comes back. The restore loads a backup into an empty store; everything written after the backup is lost.

> **Not run on a real host yet:** the tests restore into a new SQLite file and a fresh `rqlited`, from a file and from a fake S3 bucket, but not with the services and TLS of real nodes, nor in a real container or a real S3 bucket. Try the steps on test hosts first.

1. Stop the daemon on every node, so that none writes: `sudo systemctl stop seiji` on Linux, `sudo launchctl bootout system/dev.seiji.daemon` on a Mac. Then stop `rqlited` on every node (`sudo systemctl stop seiji-rqlited`, `sudo launchctl bootout system/dev.seiji.rqlited`).
2. Pick the backup. With the store gone, list the bucket with your own credentials (`aws s3 ls s3://<bucket>/<prefix>backups/ --recursive`); the newest `<hh>-<node>.sqlite.gz` with its `.sha256` beside it is the last hourly one, and `<hh><mm><ss>-<node>-<tag>.sqlite.gz` is one taken with `seiji cluster backup now`. With the store still readable, `seiji cluster backup list` shows each key with its state and SHA-256.
3. On the first node (the one that ran `seiji cluster init`, whose `rqlited` has no `-join`), move its copy of the store aside and start `rqlited` again: on an empty data directory it starts a new cluster with itself as the only voter.
   ```sh
   sudo mv /usr/local/var/seiji/rqlite /usr/local/var/seiji/rqlite.before-restore
   sudo systemctl start seiji-rqlited
   ```
   On a Mac: `sudo launchctl bootstrap system /Library/LaunchDaemons/dev.seiji.rqlited.plist`. A first node in a container or in Kubernetes does steps 3 and 4 in one start: see [A first node in a container or in Kubernetes](#a-first-node-in-a-container-or-in-kubernetes).
4. On that node, as the daemon account, restore into it. The config's `store` section gives the URL and the TLS files, and its `storage` section and the daemon account's AWS credentials read the bucket. It checks the SHA-256 and refuses an rqlite that holds anything:
   ```sh
   sudo -u seiji seiji cluster restore seiji/backups/2026/12/15/09-control-1.sqlite.gz --into https://control-1.example.ts.net:4001
   ```
   A backup copied to the host works too: `seiji cluster restore ./09-control-1.sqlite.gz --into …`, with its `.sha256` beside it or `--sha256 <hex>`.
5. On every other node, move its copy of the store aside the same way and start its `rqlited`: it joins the restored cluster and copies the store from it.
6. Start the daemon on every node, the first node first. Check `sudo -u seiji seiji cluster status` and `seiji cluster nodes`.
7. Do what the restore printed, for what changed after the backup:
   - **Leases** active at the backup end at their node's first start as `server_restart`, or as `worker_lost` once their node counts as lost when it does not come back. Both are billed up to their last activity written before the backup. Leases that started after the backup are not in the ledger: their minutes are not billed. Seiji's start deletes the leftover `seiji-` devices of each node.
   - **Users** added after the backup are gone; removed ones are back; a token rotated after the backup is the old one again. Add, remove and rotate them again (`seiji user …`).
   - **Nodes** that joined after the backup are not in it, nor are their certificates: take each out and join it again (`sudo seiji node leave`, then `seiji node join` with a new token), so that a later removal can revoke its certificate. A node removed after the backup is back on the node list and off the deny list (`revoked_certs`): run `seiji cluster remove` for it again.
   - **Join tokens** are as at the backup: one used since can be used again, one made since is gone. List them with `seiji cluster token list` and revoke what you do not want.
   - **The CA:** with the same cluster CA (the usual case), every node keeps its certificate. If the CA was made again, every node needs a certificate from the new one: join every node again.
   - **Builds and runs** made after the backup have no row: their objects stay in the bucket until its lifecycle rule. Rows of builds and runs deleted since point at objects that are gone; retention deletes the rows.
   - **Backups** taken after the restored one have no row either: Seiji does not delete them, the bucket's lifecycle rule does.

A single host on SQLite restores into a new file instead: stop the daemon, move `seiji.db`, `seiji.db-wal` and `seiji.db-shm` (and a `seiji.db-journal`, if there is one) aside, run `sudo -u seiji seiji cluster restore <backup> --into /usr/local/var/seiji/seiji.db`, and start the daemon. The restore refuses while any of these files is still there: SQLite would replay an old WAL or journal into the restored file. Its first start ends the leases that were active at the backup (`server_restart`). Only a single host's backup goes into a SQLite file: a cluster's names its nodes, whose leases a single host would never end, so it is refused (`the backup is a cluster's (nodes …): restore it into an empty rqlite`).

#### A first node in a container or in Kubernetes

`seiji cluster run-control` does steps 3 and 4 in one start with `--restore <backup>` (`SEIJI_RESTORE`; `SEIJI_RESTORE_SHA256` for the checksum when there is no `.sha256` beside the backup). On a volume whose config has its `cluster` section but whose `/data/state/rqlite` is empty or missing, it starts `rqlited` alone as a new single voter with the node's id and addresses, loads the backup into it (refusing a store that holds anything), then starts `seiji serve` as usual. A key is read with the config's `storage` section and the container's AWS credentials; a file must be on the volume. The download and the decompressed database go under `/data/state/run/`, not into the small `/tmp`. A restore that fails stops `rqlited` and empties `/data/state/rqlite` again, so the next start tries again. A start with `--restore` is refused on a node that has Raft state, and on a volume without the node's config (a first start would make a new cluster). The volume must still hold `etc/seiji.json` and `etc/cluster/`.

With Docker Compose:

1. `docker compose stop control`.
2. If `/data/state/rqlite` is still on the volume, move it aside. The image has no shell, so use another one on the volume (`seiji_data` for the project `seiji`):
   ```sh
   docker run --rm --user 10001:10001 -v seiji_data:/data busybox mv /data/state/rqlite /data/state/rqlite.before-restore
   ```
3. Add `SEIJI_RESTORE: seiji/backups/2026/12/15/09-control-1.sqlite.gz` to the service's `environment`, then start it and wait for the line `restored …`:
   ```sh
   docker compose up -d && docker compose logs -f control
   ```
4. Remove `SEIJI_RESTORE` from `compose.yaml` and run `docker compose up -d` again: a later start with it is refused.

In Kubernetes (the one time the StatefulSet is scaled: to stop the pod while the volume changes):

1. `kubectl -n seiji scale statefulset seiji-control --replicas=0`.
2. If `/data/state/rqlite` is still on the volume, move it aside with a pod that mounts the claim:
   ```sh
   kubectl -n seiji run rqlite-aside --rm -i --restart=Never --image=busybox --overrides='{"spec":{"securityContext":{"runAsUser":10001,"runAsGroup":10001},"containers":[{"name":"rqlite-aside","image":"busybox","command":["mv","/data/state/rqlite","/data/state/rqlite.before-restore"],"volumeMounts":[{"name":"data","mountPath":"/data"}]}],"volumes":[{"name":"data","persistentVolumeClaim":{"claimName":"data-seiji-control-0"}}]}}'
   ```
3. Set the backup once, start the pod, and wait for the line `restored …`:
   ```sh
   kubectl -n seiji set env statefulset/seiji-control SEIJI_RESTORE=seiji/backups/2026/12/15/09-control-1.sqlite.gz
   kubectl -n seiji scale statefulset seiji-control --replicas=1
   kubectl -n seiji logs -f seiji-control-0
   ```
4. Remove it again; the pod restarts on its new Raft state. A later start with it is refused:
   ```sh
   kubectl -n seiji set env statefulset/seiji-control SEIJI_RESTORE-
   ```

Then go on with step 5 of the runbook above. With `kubectl apply -k` or GitOps, put `SEIJI_RESTORE` in a patch instead, and take the patch out again in step 4.
