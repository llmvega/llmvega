#!/usr/bin/env bash
# Builds and pushes the gateway and dashboard images for linux/amd64 and linux/arm64, each with an
# SBOM and build provenance attached, then signs them with cosign.
#
#   scripts/release-images.sh REGISTRY/NAMESPACE VERSION
#
# such as `scripts/release-images.sh ghcr.io/example 0.1.0`, which pushes
# ghcr.io/example/llmvega:0.1.0 and ghcr.io/example/llmvega-dashboard:0.1.0.
#
# Signing is keyless (Sigstore, through the signer's OIDC identity) unless COSIGN_KEY names a key,
# such as `cosign.key` or `awskms://...`. COSIGN_ARGS adds flags, such as `--allow-http-registry`
# for a local test registry. PLATFORMS narrows the platforms built. Check a signed image with:
#   cosign verify --certificate-identity-regexp '...' --certificate-oidc-issuer '...' IMAGE@DIGEST
#   cosign verify --key cosign.pub IMAGE@DIGEST
# and read its SBOM with:
#   docker buildx imagetools inspect IMAGE@DIGEST --format '{{ json .SBOM }}'
set -euo pipefail

if [ $# -ne 2 ]; then
  sed -n '2,8p' "$0" >&2
  exit 2
fi
repo=${1%/}
version=$2
platforms=${PLATFORMS:-linux/amd64,linux/arm64}
root=$(cd "$(dirname "$0")/.." && pwd)

for tool in docker cosign; do
  command -v "$tool" >/dev/null || { echo "$tool is needed" >&2; exit 1; }
done

build() { # NAME DOCKERFILE TARGET
  local image="$repo/$1:$version" metadata
  metadata=$(mktemp)
  docker buildx build "$root" \
    --file "$root/$2" ${3:+--target "$3"} \
    --platform "$platforms" \
    --sbom=true --provenance=mode=max \
    --label "org.opencontainers.image.version=$version" \
    --tag "$image" \
    --metadata-file "$metadata" \
    --push
  local digest
  digest=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["containerimage.digest"])' "$metadata")
  rm -f "$metadata"
  if [ -n "${COSIGN_KEY:-}" ]; then
    cosign sign --yes ${COSIGN_ARGS:-} --key "$COSIGN_KEY" "$repo/$1@$digest"
  else
    cosign sign --yes ${COSIGN_ARGS:-} "$repo/$1@$digest"
  fi
  echo "$repo/$1@$digest"
}

build llmvega Dockerfile gateway
build llmvega-dashboard dashboard/Dockerfile ""
