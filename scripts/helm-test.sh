#!/usr/bin/env bash
# Installs the Helm chart on a throwaway kind cluster and checks it works, then deletes the cluster:
#   - in a namespace held to the "restricted" pod security standard;
#   - PostgreSQL (with pgvector, the gateway on an ordinary role) and Valkey beside it, and the mock
#     provider as the only model provider;
#   - install: the migrations Job runs first, the gateway and dashboard become ready, `helm test`
#     passes, a call reaches the provider, and the first owner can be invited;
#   - upgrade: a changed configuration rolls the gateway, the Job runs again, and calls made all
#     through the roll are answered.
# Needs docker, kind, kubectl and helm. Usage:
#   scripts/helm-test.sh            (builds the three images from this tree first)
#   SKIP_BUILD=1 scripts/helm-test.sh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CLUSTER="${CLUSTER:-llmvega-helm-test}"
NS=llmvega
TAG=helm-test
WORK="$(mktemp -d)"
cleanup() {
  kill ${PF_PID:-} ${LOAD_PID:-} 2>/dev/null || true
  if [ -z "${KEEP:-}" ]; then kind delete cluster --name "$CLUSTER" >/dev/null 2>&1 || true; fi
  rm -rf "$WORK"
}
trap cleanup EXIT
fail() {
  echo "FAIL: $*" >&2
  kubectl -n $NS get pods -o wide >&2 || true
  for p in $(kubectl -n $NS get pods -o name 2>/dev/null); do
    echo "--- $p" >&2; kubectl -n $NS logs "$p" --all-containers --tail=30 >&2 2>/dev/null || true
  done
  exit 1
}
step() { echo "== $*"; }

if [ -z "${SKIP_BUILD:-}" ]; then
  step "building the images"
  docker build -q --target gateway -t llmvega:$TAG "$ROOT" >/dev/null
  docker build -q --target mock-provider -t llmvega-mock:$TAG "$ROOT" >/dev/null
  docker build -q -f "$ROOT/dashboard/Dockerfile" -t llmvega-dashboard:$TAG "$ROOT" >/dev/null
fi

step "a kind cluster"
kind delete cluster --name "$CLUSTER" >/dev/null 2>&1 || true
# Port 30400 on the node is this machine's 14102: a NodePort Service there reaches the gateway the
# way a load balancer would, through whichever pods are ready.
cat >"$WORK/kind.yaml" <<EOF
kind: Cluster
apiVersion: kind.x-k8s.io/v1alpha4
nodes:
  - role: control-plane
    extraPortMappings: [{containerPort: 30400, hostPort: 14102, listenAddress: 127.0.0.1}]
EOF
kind create cluster --name "$CLUSTER" --config "$WORK/kind.yaml" --wait 120s >/dev/null 2>&1 || fail "cannot create the cluster"
kubectl config use-context "kind-$CLUSTER" >/dev/null
# This tree's images; PostgreSQL and Valkey are pulled by the node (a single-platform pull cannot
# be loaded from a multi-platform index).
for image in llmvega:$TAG llmvega-mock:$TAG llmvega-dashboard:$TAG; do
  kind load docker-image --name "$CLUSTER" "$image" >/dev/null 2>&1 || fail "cannot load $image"
done
kubectl create namespace $NS >/dev/null
kubectl label namespace $NS pod-security.kubernetes.io/enforce=restricted >/dev/null

rand() { openssl rand -hex 24; }
DB_PASSWORD=$(rand)
MASTER=sk-$(rand)

step "PostgreSQL, Valkey and the mock provider"
kubectl -n $NS create configmap postgres-init --from-file=init-llmvega.sh="$ROOT/deploy/compose/postgres/init-llmvega.sh" >/dev/null
kubectl -n $NS create secret generic postgres --from-literal=POSTGRES_PASSWORD="$(rand)" --from-literal=LV_DB_PASSWORD="$DB_PASSWORD" >/dev/null
kubectl -n $NS apply -f - >/dev/null <<EOF
apiVersion: apps/v1
kind: Deployment
metadata: {name: postgres}
spec:
  selector: {matchLabels: {app: postgres}}
  template:
    metadata: {labels: {app: postgres}}
    spec:
      securityContext: {runAsNonRoot: true, runAsUser: 999, runAsGroup: 999, fsGroup: 999, seccompProfile: {type: RuntimeDefault}}
      containers:
        - name: postgres
          image: pgvector/pgvector:pg17
          imagePullPolicy: IfNotPresent
          envFrom: [{secretRef: {name: postgres}}]
          env: [{name: PGDATA, value: /var/lib/postgresql/data/pg}]
          securityContext: {allowPrivilegeEscalation: false, capabilities: {drop: [ALL]}}
          readinessProbe: {exec: {command: [pg_isready, -U, postgres, -d, llmvega]}, periodSeconds: 2}
          volumeMounts:
            - {name: init, mountPath: /docker-entrypoint-initdb.d}
            - {name: data, mountPath: /var/lib/postgresql/data}
            - {name: run, mountPath: /var/run/postgresql}
      volumes:
        - {name: init, configMap: {name: postgres-init}}
        - {name: data, emptyDir: {}}
        - {name: run, emptyDir: {}}
---
apiVersion: v1
kind: Service
metadata: {name: postgres}
spec: {selector: {app: postgres}, ports: [{port: 5432}]}
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: valkey}
spec:
  selector: {matchLabels: {app: valkey}}
  template:
    metadata: {labels: {app: valkey}}
    spec:
      securityContext: {runAsNonRoot: true, runAsUser: 999, seccompProfile: {type: RuntimeDefault}}
      containers:
        - name: valkey
          image: valkey/valkey:8-bookworm
          imagePullPolicy: IfNotPresent
          args: [valkey-server, --save, "", --appendonly, "no"]
          securityContext: {allowPrivilegeEscalation: false, capabilities: {drop: [ALL]}}
          readinessProbe: {exec: {command: [valkey-cli, ping]}, periodSeconds: 2}
---
apiVersion: v1
kind: Service
metadata: {name: valkey}
spec: {selector: {app: valkey}, ports: [{port: 6379}]}
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: mock}
spec:
  selector: {matchLabels: {app: mock}}
  template:
    metadata: {labels: {app: mock}}
    spec:
      securityContext: {runAsNonRoot: true, seccompProfile: {type: RuntimeDefault}}
      containers:
        - name: mock
          image: llmvega-mock:$TAG
          imagePullPolicy: Never
          env: [{name: MOCK_PORT, value: "9999"}]
          securityContext: {allowPrivilegeEscalation: false, capabilities: {drop: [ALL]}, readOnlyRootFilesystem: true}
---
apiVersion: v1
kind: Service
metadata: {name: mock}
spec: {selector: {app: mock}, ports: [{port: 9999}]}
EOF
kubectl -n $NS rollout status deploy/postgres deploy/valkey deploy/mock --timeout=180s >/dev/null || fail "the backing services did not start"

kubectl -n $NS create secret generic llmvega \
  --from-literal=LV_MASTER_KEY="$MASTER" --from-literal=LV_KEY_PEPPER="$(rand)" \
  --from-literal=LV_SECRETS_KEY="$(rand)" --from-literal=LV_METRICS_TOKEN="$(rand)" \
  --from-literal=LV_DATABASE_URL="postgres://llmvega:$DB_PASSWORD@postgres:5432/llmvega" >/dev/null
cat >"$WORK/values.yaml" <<EOF
image: {repository: llmvega, tag: $TAG, pullPolicy: Never}
dashboard:
  image: {repository: llmvega-dashboard, tag: $TAG, pullPolicy: Never}
secret: {existingSecret: llmvega}
env: [{name: LV_PUBLIC_URL, value: "https://llmvega.example.com"}]
config:
  model_groups:
    - name: mock
      deployments:
        - {provider: openai, model: mock-gpt, api_base: "http://mock:9999/v1", api_key: mock-key}
EOF

step "install"
helm install llmvega "$ROOT/deploy/helm/llmvega" -n $NS -f "$WORK/values.yaml" --wait --timeout ${HELM_TIMEOUT:-6m} >/dev/null \
  || fail "helm install did not finish"
kubectl -n $NS get job -l app.kubernetes.io/component=migrations -o name | grep -q . \
  && fail "the migrations Job was not removed after succeeding"
roles=$(kubectl -n $NS exec deploy/postgres -- psql -U postgres -d llmvega -Atc \
  "SELECT count(*) FROM _sqlx_migrations WHERE success")
[ "$roles" = "$(ls "$ROOT/crates/lv-store/migrations" | wc -l | tr -d ' ')" ] || fail "$roles migrations applied"
helm test llmvega -n $NS >/dev/null || fail "helm test failed"

kubectl -n $NS port-forward svc/llmvega 14100:4000 >"$WORK/pf.log" 2>&1 &
PF_PID=$!
for _ in $(seq 1 50); do curl -sf http://127.0.0.1:14100/readyz >/dev/null && break; sleep 0.2; done
chat() {
  curl -s -o "$WORK/answer.json" -w '%{http_code}' --max-time 10 http://127.0.0.1:14100/v1/chat/completions \
    -H "authorization: Bearer $MASTER" -H 'content-type: application/json' \
    -d '{"model": "mock", "messages": [{"role": "user", "content": "hi"}]}' || echo 000
}
[ "$(chat)" = 200 ] || fail "a call through the gateway failed: $(cat "$WORK/answer.json")"
kubectl -n $NS exec deploy/llmvega -- llmvega setup owner --email owner@example.com | grep -q "http" \
  || fail "the first owner could not be invited"
[ "$(kubectl -n $NS exec deploy/llmvega-dashboard -- /nodejs/bin/node -e \
  'fetch("http://127.0.0.1:3000/login").then(r => console.log(r.status))')" = 200 ] || fail "the dashboard does not serve"

step "upgrade, with calls throughout"
kill $PF_PID; wait $PF_PID 2>/dev/null || true
kubectl -n $NS apply -f - >/dev/null <<EOF
apiVersion: v1
kind: Service
metadata: {name: gateway-nodeport}
spec:
  type: NodePort
  selector: {app.kubernetes.io/instance: llmvega, app.kubernetes.io/component: gateway}
  ports: [{port: 4000, targetPort: http, nodePort: 30400}]
EOF
via_service() {
  curl -s -o /dev/null -w '%{http_code}' --max-time 10 http://127.0.0.1:14102/v1/chat/completions \
    -H "authorization: Bearer $MASTER" -H 'content-type: application/json' \
    -d '{"model": "mock", "messages": [{"role": "user", "content": "during the roll"}]}' || echo 000
}
for _ in $(seq 1 50); do [ "$(via_service)" = 200 ] && break; sleep 0.2; done
[ "$(via_service)" = 200 ] || fail "calls through the Service do not work before the upgrade"
before=$(kubectl -n $NS get pods -l app.kubernetes.io/component=gateway -o jsonpath='{.items[*].metadata.name}')
(
  while :; do echo "$(via_service)"; sleep 0.1; done
) >"$WORK/during.txt" &
LOAD_PID=$!
helm upgrade llmvega "$ROOT/deploy/helm/llmvega" -n $NS -f "$WORK/values.yaml" \
  --set config.server.request_body_limit_mb=16 --wait --timeout 6m >/dev/null || fail "helm upgrade did not finish"
kubectl -n $NS rollout status deploy/llmvega --timeout=120s >/dev/null
sleep 2
kill $LOAD_PID; wait $LOAD_PID 2>/dev/null || true; LOAD_PID=
after=$(kubectl -n $NS get pods -l app.kubernetes.io/component=gateway -o jsonpath='{.items[*].metadata.name}')
[ "$before" != "$after" ] || fail "the changed configuration did not roll the gateway"
total=$(wc -l <"$WORK/during.txt" | tr -d ' ')
failed=$(grep -vc '^200$' "$WORK/during.txt" || true)
echo "   $total calls during the upgrade, $failed not answered"
[ "$total" -ge 20 ] || fail "too few calls were made during the upgrade"
[ "$failed" = 0 ] || fail "calls failed during the upgrade: $(sort "$WORK/during.txt" | uniq -c | tr '\n' ' ')"
helm test llmvega -n $NS >/dev/null || fail "helm test failed after the upgrade"

echo "helm chart: OK"
