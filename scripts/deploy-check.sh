#!/usr/bin/env bash
# Checks what deploys LLMVega without deploying it: the Helm chart lints and renders with each of
# its options (and refuses to render without a Secret), and the Terraform modules are formatted,
# valid and pass their tests on mocked providers. Needs helm and terraform; the modules' providers
# are downloaded once into each module's .terraform directory.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CHART="$ROOT/deploy/helm/llmvega"
OUT="$(mktemp -d)"
trap 'rm -rf "$OUT"' EXIT

echo "helm: lint"
helm lint --strict "$CHART" --set secret.existingSecret=llmvega >/dev/null

echo "helm: render each option"
render() { helm template t "$CHART" --kube-version "${KUBE:-1.31.0}" "$@" >"$OUT/rendered.yaml"; }
render --set secret.existingSecret=lv
render --set secret.existingSecret=lv --set autoscaling.enabled=true --set ingress.enabled=true \
  --set serviceMonitor.enabled=true --set networkPolicy.enabled=true
grep -q "kind: HorizontalPodAutoscaler" "$OUT/rendered.yaml"
grep -q "kind: ServiceMonitor" "$OUT/rendered.yaml"
render --set secret.values.LV_MASTER_KEY=x --set dashboard.enabled=false --set migrations.enabled=false \
  --set image.digest=sha256:0000000000000000000000000000000000000000000000000000000000000000
grep -q "llmvega@sha256:" "$OUT/rendered.yaml"
absent() { if grep -q "$1" "$OUT/rendered.yaml"; then echo "rendered $1, which was turned off" >&2; exit 1; fi; }
absent "component: dashboard"
KUBE=1.27.0 render --set secret.existingSecret=lv
absent "preStop" # its sleep action needs Kubernetes 1.30
if helm template t "$CHART" >/dev/null 2>"$OUT/err.txt"; then
  echo "the chart rendered without a Secret" >&2
  exit 1
fi
grep -q "set secret.existingSecret" "$OUT/err.txt"

for module in aws gcp; do
  dir="$ROOT/deploy/terraform/$module"
  echo "terraform: $module"
  terraform -chdir="$dir" fmt -check -recursive >/dev/null
  [ -d "$dir/.terraform" ] || terraform -chdir="$dir" init -backend=false -input=false >/dev/null
  terraform -chdir="$dir" validate -no-color >/dev/null
  terraform -chdir="$dir" test -no-color | tail -1
done
echo "deploy-check: OK"
