#!/usr/bin/env bash
# Smoke test of the container image (Dockerfile), every server as on a control node: read-only
# root filesystem, /tmp as a tmpfs, a /data volume.
#   1. `seiji --version` reports the commit; `rqlited -version` runs.
#   2. Three `rqlited` containers form a cluster, and the image's `seiji serve` keeps its state
#      there: a user it adds is on the third node.
#   3. `seiji cluster run-control` starts a control node on an empty volume with the CA files of a
#      secret (no root key): /healthz, the node API with a certificate of the enrollment CA, no
#      admin token in the log, `seiji user rotate-token admin` in the container gives one that
#      the admin API takes; after a restart it is the same node, with its data.
# Usage: .github/image-smoke.sh <image> <commit>
# Needs docker, curl, jq and openssl. TMPDIR must be a directory docker can bind-mount.
set -euo pipefail

image=$1
commit=$2
name=seiji-smoke-$$
tmp=$(mktemp -d "${TMPDIR:-/tmp}/seiji-smoke.XXXXXX")
containers=("$name-rqlite-1" "$name-rqlite-2" "$name-rqlite-3" "$name-seiji" "$name-control")

cleanup() {
  status=$?
  if [ "$status" -ne 0 ]; then
    for c in "${containers[@]}"; do
      echo "== $c" >&2
      docker logs "$c" 2>&1 | tail -n 40 >&2 || true
    done
  fi
  docker rm -f "${containers[@]}" >/dev/null 2>&1 || true
  docker volume rm "$name-rqlite-1" "$name-rqlite-2" "$name-rqlite-3" "$name-seiji" "$name-control" >/dev/null 2>&1 || true
  docker network rm "$name" >/dev/null 2>&1 || true
  rm -rf "$tmp"
  exit "$status"
}
trap cleanup EXIT

# Waits until `curl` gets a 200 from the URL (more curl options after it), or fails after $wait
# seconds (30 by default).
wait_ok() {
  local url=$1
  shift
  for _ in $(seq $((${wait:-30} * 2))); do
    if curl -fsS "$@" "$url" >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.5
  done
  echo "no answer from $url" >&2
  return 1
}

port_of() {
  docker port "$1" "$2/tcp" | head -n 1 | sed 's/.*://'
}

# ---- 1. the binaries ----

version=$(sed -n '/^\[package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' Cargo.toml)
expected="seiji $version (${commit:0:10})"
actual=$(docker run --rm "$image" seiji --version)
echo "$actual"
if [ "$actual" != "$expected" ]; then
  echo "seiji --version prints '$actual', expected '$expected'" >&2
  exit 1
fi
docker run --rm "$image" rqlited -version

# ---- 2. seiji serve on a three-node rqlite ----

docker network create "$name" >/dev/null
for i in 1 2 3; do
  join=()
  if [ "$i" -gt 1 ]; then
    join=(-join "$name-rqlite-1:4002")
  fi
  docker volume create "$name-rqlite-$i" >/dev/null
  docker run -d --name "$name-rqlite-$i" --network "$name" --read-only --tmpfs /tmp -p 127.0.0.1::4001 \
    -v "$name-rqlite-$i:/data" "$image" \
    rqlited -node-id "$i" -fk -http-addr 0.0.0.0:4001 -http-adv-addr "$name-rqlite-$i:4001" \
    -raft-addr 0.0.0.0:4002 -raft-adv-addr "$name-rqlite-$i:4002" "${join[@]}" /data/rqlite >/dev/null
  wait_ok "http://127.0.0.1:$(port_of "$name-rqlite-$i" 4001)/readyz"
done
echo "rqlited: three nodes ready"

# The smallest shared-mode config: no platform, so serve touches no host tools.
docker volume create "$name-seiji" >/dev/null
docker create --name "$name-seiji" --network "$name" --read-only --tmpfs /tmp -p 127.0.0.1::4780 \
  -v "$name-seiji:/data" "$image" seiji serve -c /data/seiji.json >/dev/null
cat >"$tmp/seiji.json" <<EOF
{
  "listen": { "host": "0.0.0.0", "port": 4780 },
  "dataDir": "/data/state",
  "seats": 2,
  "capacity": { "ios": 0, "android": 0 },
  "defaultQuota": { "monthlyMinutes": 60, "maxConcurrent": 1, "maxLeaseMinutes": 60, "idleMinutes": 15 },
  "isolation": { "mode": "shared" },
  "store": { "kind": "rqlite", "url": "http://$name-rqlite-1:4001" }
}
EOF
# docker cp makes root the owner: the file must be readable by the image's user.
chmod 644 "$tmp/seiji.json"
docker cp "$tmp/seiji.json" "$name-seiji:/data/seiji.json"
docker start "$name-seiji" >/dev/null
wait_ok "http://127.0.0.1:$(port_of "$name-seiji" 4780)/healthz"
echo "seiji serve answers /healthz"
docker exec "$name-seiji" seiji user add smoke -c /data/seiji.json >/dev/null
# The third node's own copy (level=none), once it applied the write.
for _ in $(seq 20); do
  users=$(curl -fsS -G "http://127.0.0.1:$(port_of "$name-rqlite-3" 4001)/db/query" \
    --data-urlencode level=none --data-urlencode 'q=SELECT name FROM users')
  if jq -e '.results[0].values // [] | flatten | index("smoke")' <<<"$users" >/dev/null; then
    break
  fi
  sleep 0.5
done
if ! jq -e '.results[0].values // [] | flatten | index("smoke")' <<<"$users" >/dev/null; then
  echo "the user seiji added is not on the third rqlite node: $users" >&2
  exit 1
fi
echo "seiji keeps its state in the rqlite cluster: the third node has its user"

# ---- 3. a control node on an empty volume ----

# The CA as a secret holds it: no root key, readable by the image's user.
docker run --rm --user "$(id -u):$(id -g)" -v "$tmp:/out" "$image" seiji cluster ca init --dir /out/ca >/dev/null
rm "$tmp/ca/root-ca-key.pem"
chmod -R a+rX "$tmp/ca"

host=control-1.example.com
docker volume create "$name-control" >/dev/null
start_control() {
  docker run -d --name "$name-control" --network "$name" --hostname control-1 --add-host "$host:127.0.0.1" \
    --read-only --tmpfs /tmp --cap-drop ALL --security-opt no-new-privileges \
    -e SEIJI_NODE_ID=control-1 -e SEIJI_ADVERTISE="$host:4781" \
    -v "$name-control:/data" -v "$tmp/ca:/run/secrets/seiji-ca:ro" \
    -p 127.0.0.1::4780 -p 127.0.0.1::4781 "$image" seiji cluster run-control >/dev/null
  http=$(port_of "$name-control" 4780)
  node_api=$(port_of "$name-control" 4781)
  wait=180 wait_ok "http://127.0.0.1:$http/healthz"
}
start_control
echo "run-control: the control node answers /healthz"

# A certificate of the enrollment CA, as a node's: the node API takes it.
openssl ecparam -name prime256v1 -genkey -noout -out "$tmp/client-key.pem"
openssl req -new -key "$tmp/client-key.pem" -subj /CN=smoke-client -out "$tmp/client.csr"
printf 'basicConstraints=CA:FALSE\nkeyUsage=digitalSignature\nextendedKeyUsage=clientAuth\n' >"$tmp/client.ext"
openssl x509 -req -in "$tmp/client.csr" -CA "$tmp/ca/enrollment-ca.pem" -CAkey "$tmp/ca/enrollment-ca-key.pem" \
  -set_serial "0x$(openssl rand -hex 12)" -days 1 -extfile "$tmp/client.ext" -out "$tmp/client.pem" 2>/dev/null
cat "$tmp/client.pem" "$tmp/ca/enrollment-ca.pem" >"$tmp/client-chain.pem"
ping_node() {
  curl -fsS --cacert "$tmp/ca/root-ca.pem" --resolve "$host:$node_api:127.0.0.1" -H 'seiji-node-api: 1' "$@" \
    "https://$host:$node_api/node/v1/ping"
}
if ping_node >/dev/null 2>&1; then
  echo "the node API answered a client without a certificate" >&2
  exit 1
fi
ping=$(ping_node --cert "$tmp/client-chain.pem" --key "$tmp/client-key.pem")
jq -e '.node == "control-1" and .peer == "smoke-client"' <<<"$ping" >/dev/null
echo "run-control: the node API answers a node certificate: $ping"

logs=$(docker logs "$name-control" 2>&1)
if grep -q 'token (shown once)' <<<"$logs" || ! grep -q 'its token is not shown' <<<"$logs"; then
  echo "the first start logged the admin token" >&2
  exit 1
fi
token=$(docker exec "$name-control" seiji user rotate-token admin | sed -n 's/.*(shown once): //p')
nodes=$(curl -fsS -H "Authorization: Bearer $token" "http://127.0.0.1:$http/v1/admin/nodes")
jq -e '.. | objects | select(.id? == "control-1")' <<<"$nodes" >/dev/null
echo "run-control: no token in the log; rotate-token in the container gives the admin one"

# A restart is the same node, with its data.
docker stop -t 60 "$name-control" >/dev/null
grep -q 'stopping: seiji serve releases its leases' <<<"$(docker logs "$name-control" 2>&1)"
docker rm "$name-control" >/dev/null
start_control
grep -q "node control-1: the state in /data/etc is this node's" <<<"$(docker logs "$name-control" 2>&1)"
ping=$(ping_node --cert "$tmp/client-chain.pem" --key "$tmp/client-key.pem")
jq -e '.node == "control-1"' <<<"$ping" >/dev/null
curl -fsS -H "Authorization: Bearer $token" "http://127.0.0.1:$http/v1/admin/nodes" >/dev/null
echo "run-control: after a restart, the same node and the same admin token"
