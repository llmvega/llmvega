#!/usr/bin/env bash
# Local Valkey topologies for the cache's Redis modes: a master and replica watched by three
# sentinels, a three-node cluster, and a server that takes only TLS, with its own certificate
# authority. Everything lives under $DIR and listens on 127.0.0.1 only.
#
#   scripts/redis-topologies.sh up     start them (and print the variables the tests read)
#   scripts/redis-topologies.sh down   stop them and remove their files
set -euo pipefail

DIR="${LV_REDIS_TOPOLOGIES_DIR:-${TMPDIR:-/tmp}/llmvega-redis-topologies}"
MASTER=6391 REPLICA=6392 SENTINELS=(26391 26392 26393) NODES=(7001 7002 7003) TLS=6393

server() { # port, then more arguments
  local port=$1
  shift
  mkdir -p "$DIR/$port"
  valkey-server --port "$port" --bind 127.0.0.1 --save "" --appendonly no --dir "$DIR/$port" \
    --daemonize yes --pidfile "$DIR/$port/pid" --logfile "$DIR/$port/log" "$@"
}

wait_for() { # port, then valkey-cli options
  local port=$1
  shift
  for _ in $(seq 1 100); do
    valkey-cli -p "$port" "$@" ping >/dev/null 2>&1 && return 0
    sleep 0.1
  done
  echo "nothing answered on $port" >&2
  return 1
}

up() {
  if [ -e "$DIR" ]; then
    echo "already up ($DIR exists): run '$0 down' first" >&2
    exit 1
  fi
  mkdir -p "$DIR"

  # Sentinel: a master, a replica of it, and three sentinels, two of which must agree.
  server $MASTER
  server $REPLICA --replicaof 127.0.0.1 $MASTER
  wait_for $MASTER
  wait_for $REPLICA
  for port in "${SENTINELS[@]}"; do
    mkdir -p "$DIR/$port"
    cat >"$DIR/$port/sentinel.conf" <<EOF
port $port
bind 127.0.0.1
dir $DIR/$port
sentinel monitor mymaster 127.0.0.1 $MASTER 2
sentinel down-after-milliseconds mymaster 1000
sentinel failover-timeout mymaster 5000
sentinel parallel-syncs mymaster 1
EOF
    valkey-sentinel "$DIR/$port/sentinel.conf" --daemonize yes --pidfile "$DIR/$port/pid" --logfile "$DIR/$port/log"
    wait_for "$port"
  done

  # Cluster: three masters sharing the slots between them.
  for port in "${NODES[@]}"; do
    server "$port" --cluster-enabled yes --cluster-config-file "$DIR/$port/nodes.conf" --cluster-node-timeout 2000
    wait_for "$port"
  done
  valkey-cli --cluster create "${NODES[@]/#/127.0.0.1:}" --cluster-replicas 0 --cluster-yes >/dev/null
  for _ in $(seq 1 100); do
    valkey-cli -p "${NODES[0]}" cluster info | grep -q 'cluster_state:ok' && break
    sleep 0.1
  done

  # TLS: a certificate authority of its own, and a server certificate for 127.0.0.1 and localhost.
  local tls="$DIR/tls"
  mkdir -p "$tls"
  openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj "/CN=llmvega test CA" \
    -keyout "$tls/ca.key" -out "$tls/ca.crt" 2>/dev/null
  openssl req -newkey rsa:2048 -nodes -subj "/CN=localhost" -keyout "$tls/server.key" -out "$tls/server.csr" 2>/dev/null
  printf 'subjectAltName=IP:127.0.0.1,DNS:localhost\nbasicConstraints=CA:FALSE\n' >"$tls/ext"
  openssl x509 -req -in "$tls/server.csr" -CA "$tls/ca.crt" -CAkey "$tls/ca.key" -CAcreateserial -days 2 \
    -extfile "$tls/ext" -out "$tls/server.crt" 2>/dev/null
  server $TLS --port 0 --tls-port $TLS --tls-cert-file "$tls/server.crt" --tls-key-file "$tls/server.key" \
    --tls-ca-cert-file "$tls/ca.crt" --tls-auth-clients no
  wait_for $TLS --tls --cacert "$tls/ca.crt"

  echo "export LV_TEST_REDIS_SENTINELS=redis://127.0.0.1:${SENTINELS[0]},redis://127.0.0.1:${SENTINELS[1]},redis://127.0.0.1:${SENTINELS[2]}"
  echo "export LV_TEST_REDIS_CLUSTER=redis://127.0.0.1:${NODES[0]},redis://127.0.0.1:${NODES[1]},redis://127.0.0.1:${NODES[2]}"
  echo "export LV_TEST_REDIS_TLS=rediss://localhost:$TLS LV_TEST_REDIS_TLS_CA=$tls/ca.crt"
}

down() {
  [ -d "$DIR" ] || return 0
  for pid in "$DIR"/*/pid; do
    [ -f "$pid" ] && kill "$(cat "$pid")" 2>/dev/null || true
  done
  sleep 0.5
  rm -rf "$DIR"
}

case "${1:-}" in
  up) up ;;
  down) down ;;
  *) echo "usage: $0 up|down" >&2; exit 2 ;;
esac
