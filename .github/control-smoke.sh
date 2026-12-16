#!/usr/bin/env bash
# The control node, started the ways install.md describes, checked end to end (the container way
# is .github/image-smoke.sh). It changes the host: run it on a CI runner or a throwaway Linux host
# with systemd, sudo, docker, curl, jq and openssl.
#
#   host <image>: the plain host. `sudo seiji cluster init --role control` with the image's
#     `seiji` and `rqlited`, through systemd; the services, /healthz, the admin token, the cluster
#     checks, and the same node after the services restart.
#   kind <image>: Kubernetes. A kind cluster (needs kind and kubectl) runs deploy/k8s/base
#     (.github/kind: the image, and the docker network in the NetworkPolicy). This host reaches
#     the pod through the Service seiji-node, by a route to its ClusterIP. The pod is deleted and
#     the new one keeps its Raft identity (node id, rqlite's id and address, the data); then this
#     host joins it from outside with a join token (`sudo seiji node join`, systemd) as a second
#     voter, and the pod is deleted again: it is ready again only if this host's vote reaches it
#     through the Service before it is ready.
# Usage: .github/control-smoke.sh host|kind <image>
set -euo pipefail

mode=$1
image=$2
cluster=${KIND_CLUSTER:-seiji-smoke}
tmp=$(mktemp -d "${TMPDIR:-/tmp}/seiji-control.XXXXXX")
export KUBECONFIG=$tmp/kubeconfig

cleanup() {
  status=$?
  if [ "$status" -ne 0 ]; then
    sudo journalctl -u seiji -u seiji-rqlited --no-pager -n 60 >&2 || true
    if [ "$mode" = kind ]; then
      kubectl --context "kind-$cluster" -n seiji describe pod seiji-control-0 >&2 || true
      kubectl --context "kind-$cluster" -n seiji logs seiji-control-0 --tail 80 >&2 || true
    fi
  fi
  if [ "$mode" = kind ]; then
    kind delete cluster --name "$cluster" >/dev/null 2>&1 || true
  fi
  rm -rf "$tmp"
  exit "$status"
}
trap cleanup EXIT

# Waits until `curl` gets a 200 from the URL (more curl options after it), or fails after $wait
# seconds (60 by default).
wait_ok() {
  local url=$1
  shift
  for _ in $(seq $((${wait:-60} * 2))); do
    if curl -fsS "$@" "$url" >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.5
  done
  echo "no answer from $url" >&2
  return 1
}

# The image's seiji and rqlited, the daemon account and the directories (install.md step 16).
prepare_host() {
  local id
  id=$(docker create "$image")
  docker cp "$id:/usr/local/bin/seiji" "$tmp/seiji"
  docker cp "$id:/usr/local/bin/rqlited" "$tmp/rqlited"
  docker rm "$id" >/dev/null
  sudo install -o root -g root -m 755 "$tmp/seiji" "$tmp/rqlited" /usr/local/bin/
  if ! id seiji >/dev/null 2>&1; then
    sudo useradd --system --user-group --home-dir /var/lib/seiji --create-home --shell /usr/sbin/nologin seiji
  fi
  sudo mkdir -p /usr/local/var/seiji /usr/local/etc/seiji
  sudo chown seiji /usr/local/var/seiji
  sudo chmod 755 /usr/local/etc/seiji
}

as_seiji() {
  sudo -u seiji /usr/local/bin/seiji "$@"
}

host() {
  prepare_host
  sudo seiji cluster init --role control --node-id control-1 --network lan | tee "$tmp/init.log"
  token=$(sed -n 's/^token (shown once): //p' "$tmp/init.log")
  test -n "$token"
  systemctl is-active seiji seiji-rqlited
  wait_ok http://127.0.0.1:4780/healthz
  curl -fsS -H "Authorization: Bearer $token" http://127.0.0.1:4780/v1/admin/nodes |
    jq -e '.. | objects | select(.id? == "control-1" and .state? == "active")' >/dev/null
  # The root key is root's alone, for the operator to take offline.
  test "$(sudo stat -c %U:%a /usr/local/etc/seiji/ca/root-ca-key.pem)" = root:600
  echo "host: cluster init started control-1 through systemd"

  sudo systemctl restart seiji-rqlited seiji
  wait_ok http://127.0.0.1:4780/healthz
  as_seiji doctor --cluster --wait 60
  as_seiji cluster status
  echo "host: after a restart of both services, the same node"
}

kind_test() {
  local k name node_ip pod_uid pvc_uid
  k() { kubectl --context "kind-$cluster" -n seiji "$@"; }
  kind create cluster --name "$cluster" --wait 120s
  docker tag "$image" seiji:ci
  kind load docker-image seiji:ci --name "$cluster"

  # The CA as the Secret holds it: no root key.
  docker run --rm --user "$(id -u):$(id -g)" -v "$tmp:/out" "$image" seiji cluster ca init --dir /out/ca >/dev/null
  rm "$tmp/ca/root-ca-key.pem"
  kubectl --context "kind-$cluster" create namespace seiji
  k create secret generic seiji-ca --from-file="$tmp/ca"
  kubectl --context "kind-$cluster" apply -k .github/kind
  k rollout status statefulset/seiji-control --timeout=300s
  echo "kind: the control node is ready"

  # This host reaches the pod by its name, at the ClusterIP of seiji-node, through the kind node.
  name=seiji-control-0.seiji-control.seiji.svc.cluster.local
  node_ip=$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$cluster-control-plane")
  svc_ip=$(k get service seiji-node -o jsonpath='{.spec.clusterIP}')
  sudo ip route add "$svc_ip/32" via "$node_ip"
  echo "$svc_ip $name" | sudo tee -a /etc/hosts >/dev/null

  # A store certificate for curl, from the store CA: rqlited trusts only that one.
  openssl ecparam -name prime256v1 -genkey -noout -out "$tmp/store-client-key.pem"
  openssl req -new -key "$tmp/store-client-key.pem" -subj /CN=smoke -out "$tmp/store-client.csr"
  printf 'basicConstraints=CA:FALSE\nkeyUsage=digitalSignature\nextendedKeyUsage=clientAuth\n' >"$tmp/client.ext"
  openssl x509 -req -in "$tmp/store-client.csr" -CA "$tmp/ca/store-ca.pem" -CAkey "$tmp/ca/store-ca-key.pem" \
    -set_serial "0x$(openssl rand -hex 12)" -days 1 -extfile "$tmp/client.ext" -out "$tmp/store-client.pem" 2>/dev/null
  rqlite() {
    curl -fsS --cacert "$tmp/ca/store-ca.pem" --cert "$tmp/store-client.pem" --key "$tmp/store-client-key.pem" \
      "https://$name:4001$1"
  }
  identity() {
    rqlite /status | jq -c '{id: .store.node_id, addr: .store.addr}'
  }
  # Deletes the pod and waits for its successor to be ready and its rqlite to answer.
  reschedule() {
    local pod_uid uid
    pod_uid=$(k get pod seiji-control-0 -o jsonpath='{.metadata.uid}')
    k delete pod seiji-control-0 --wait=true
    for _ in $(seq 120); do
      uid=$(k get pod seiji-control-0 -o jsonpath='{.metadata.uid}' 2>/dev/null || true)
      if [ -n "$uid" ] && [ "$uid" != "$pod_uid" ]; then
        break
      fi
      sleep 1
    done
    k wait --for=condition=Ready pod/seiji-control-0 --timeout=300s
    wait=120 wait_ok "https://$name:4001/readyz" --cacert "$tmp/ca/store-ca.pem" --cert "$tmp/store-client.pem" \
      --key "$tmp/store-client-key.pem"
  }
  local before after pvc_uid
  before=$(identity)
  test "$(jq -r .id <<<"$before")" = seiji-control-0
  k exec seiji-control-0 -c seiji -- seiji user add marker >/dev/null
  pvc_uid=$(k get pvc data-seiji-control-0 -o jsonpath='{.metadata.uid}')
  reschedule
  after=$(identity)
  echo "rqlite before: $before, after: $after"
  test "$before" = "$after"
  test "$(k get pvc data-seiji-control-0 -o jsonpath='{.metadata.uid}')" = "$pvc_uid"
  grep -q "node seiji-control-0: the state in /data/etc is this node's" <<<"$(k logs seiji-control-0 -c seiji)"
  grep -q marker <<<"$(k exec seiji-control-0 -c seiji -- seiji user list)"
  echo "kind: the rescheduled pod is the same Raft node, with its data"

  # A node outside the cluster: this host joins with a join token.
  prepare_host
  local host_ip out command token
  host_ip=$(ip route get "$node_ip" | sed -n 's/.* src \([0-9.]*\).*/\1/p')
  sudo install -o root -g root -m 644 /dev/stdin /usr/local/etc/seiji/seiji.json <<'EOF'
{
  "listen": { "host": "127.0.0.1", "port": 4780 },
  "dataDir": "/usr/local/var/seiji",
  "seats": 10,
  "capacity": { "ios": 0, "android": 0 },
  "defaultQuota": { "monthlyMinutes": 60, "maxConcurrent": 1, "maxLeaseMinutes": 60, "idleMinutes": 15 },
  "isolation": { "mode": "shared" }
}
EOF
  out=$(k exec seiji-control-0 -c seiji -- seiji cluster token create --role device --ttl 10m)
  command=$(grep 'seiji node join' <<<"$out" | sed 's/^ *//')
  token=$(sed -n 's/^token (shown once): //p' <<<"$out")
  read -r -a words <<<"$command"
  # sudo seiji node join <url> --control <id> --ca <pin> --token -
  printf '%s\n' "$token" | sudo seiji node join "${words[4]}" --control "${words[6]}" --ca "${words[8]}" --token - \
    --node-id ci-host --advertise "$host_ip:4781"
  systemctl is-active seiji seiji-rqlited
  k exec seiji-control-0 -c seiji -- seiji cluster nodes | tee "$tmp/nodes.txt"
  grep -E '^ci-host +device +active' "$tmp/nodes.txt"
  rqlite '/nodes?nonvoters' | jq -e '."ci-host".voter == true' >/dev/null
  as_seiji doctor --cluster
  echo "kind: a host outside the cluster joined the control node with a join token, as a voter"

  # Two voters: the new pod's store needs this host's vote, which reaches it only through
  # seiji-node while it is not ready.
  reschedule
  test "$(identity)" = "$before"
  as_seiji doctor --cluster --wait 60
  grep -q marker <<<"$(k exec seiji-control-0 -c seiji -- seiji user list)"
  echo "kind: with two voters, a restarted pod is reached before it is ready and comes back"
}

case "$mode" in
  host) host ;;
  kind) kind_test ;;
  *)
    echo "usage: $0 host|kind <image>" >&2
    exit 2
    ;;
esac
