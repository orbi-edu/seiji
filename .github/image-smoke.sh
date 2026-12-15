#!/usr/bin/env bash
# Smoke test of the container image (Dockerfile): `seiji --version` reports the commit,
# `rqlited` starts and gets ready, `seiji serve` starts and answers /healthz. Both servers run
# as they would on a control node: read-only root filesystem, /tmp as a tmpfs, a /data volume.
# Usage: .github/image-smoke.sh <image> <commit>
set -euo pipefail

image=$1
commit=$2
name=seiji-smoke-$$

cleanup() {
  status=$?
  if [ "$status" -ne 0 ]; then
    docker logs "$name-rqlited" 2>&1 | tail -n 50 || true
    docker logs "$name-seiji" 2>&1 | tail -n 50 || true
  fi
  docker rm -f "$name-rqlited" "$name-seiji" >/dev/null 2>&1 || true
  docker volume rm "$name-rqlite" "$name-seiji" >/dev/null 2>&1 || true
  exit "$status"
}
trap cleanup EXIT

# Waits until `curl` gets a 200 from the URL, or fails after 30 seconds.
wait_ok() {
  for _ in $(seq 60); do
    if curl -fsS "$1" >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.5
  done
  echo "no answer from $1" >&2
  return 1
}

version=$(sed -n '/^\[package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' Cargo.toml)
expected="seiji $version (${commit:0:10})"
actual=$(docker run --rm "$image" seiji --version)
echo "$actual"
if [ "$actual" != "$expected" ]; then
  echo "seiji --version prints '$actual', expected '$expected'" >&2
  exit 1
fi
docker run --rm "$image" rqlited -version

docker volume create "$name-rqlite" >/dev/null
docker run -d --name "$name-rqlited" --read-only --tmpfs /tmp -p 127.0.0.1::4001 -v "$name-rqlite:/data" "$image" \
  rqlited -node-id 1 -http-addr 0.0.0.0:4001 -http-adv-addr localhost:4001 \
  -raft-addr 0.0.0.0:4002 -raft-adv-addr localhost:4002 /data/rqlite >/dev/null
rqlite_port=$(docker port "$name-rqlited" 4001/tcp | head -n 1 | sed 's/.*://')
wait_ok "http://127.0.0.1:$rqlite_port/readyz"
echo "rqlited is ready"

# The smallest shared-mode config: no platform, so serve touches no host tools.
docker volume create "$name-seiji" >/dev/null
docker create --name "$name-seiji" --read-only --tmpfs /tmp -p 127.0.0.1::4780 -v "$name-seiji:/data" "$image" \
  seiji serve -c /data/seiji.json >/dev/null
config=$(mktemp)
cat >"$config" <<'EOF'
{
  "listen": { "host": "0.0.0.0", "port": 4780 },
  "dataDir": "/data/state",
  "seats": 1,
  "capacity": { "ios": 0, "android": 0 },
  "defaultQuota": { "monthlyMinutes": 60, "maxConcurrent": 1, "maxLeaseMinutes": 60, "idleMinutes": 15 },
  "isolation": { "mode": "shared" }
}
EOF
# docker cp makes root the owner: the file must be readable by the image's user.
chmod 644 "$config"
docker cp "$config" "$name-seiji:/data/seiji.json"
rm "$config"
docker start "$name-seiji" >/dev/null
seiji_port=$(docker port "$name-seiji" 4780/tcp | head -n 1 | sed 's/.*://')
wait_ok "http://127.0.0.1:$seiji_port/healthz"
echo "seiji serve answers /healthz"
