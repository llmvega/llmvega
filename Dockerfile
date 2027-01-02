# syntax=docker/dockerfile:1.7
# The gateway image: distroless, non-root, no shell. Built for linux/amd64 and linux/arm64 with an
# SBOM and provenance attached (see scripts/release-images.sh):
#   docker buildx build --platform linux/amd64,linux/arm64 --sbom=true --provenance=mode=max -t IMAGE --push .
# `--target mock-provider` builds the deterministic provider mock used by the dev stack and tests.

# The build image is Debian 12, as the runtime image is, so the binary finds the C library it was
# built against.
ARG RUST_IMAGE=rust:1.99-slim-bookworm
ARG RUNTIME_IMAGE=gcr.io/distroless/cc-debian12:nonroot

FROM ${RUST_IMAGE} AS build
ARG TARGETPLATFORM
WORKDIR /src
RUN apt-get update \
 && apt-get install -y --no-install-recommends python3 cmake \
 && rm -rf /var/lib/apt/lists/*
COPY . .
# The registry and build output are cached between builds, per platform, and the results copied
# out of the cache.
RUN --mount=type=cache,id=cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=target-${TARGETPLATFORM},target=/src/target,sharing=locked \
    cargo build --release --locked -p lv-gateway -p lv-mock-provider \
 && mkdir -p /out/state \
 && cp target/release/llmvega target/release/lv-mock-provider /out/ \
 && python3 scripts/third-party-notices.py > /out/THIRD_PARTY_NOTICES.md \
 && python3 scripts/third-party-notices.py --spdx > /out/llmvega.spdx.json

FROM ${RUNTIME_IMAGE} AS mock-provider
COPY --from=build /out/lv-mock-provider /usr/local/bin/lv-mock-provider
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/lv-mock-provider"]

FROM ${RUNTIME_IMAGE} AS gateway
LABEL org.opencontainers.image.title="LLMVega gateway" \
      org.opencontainers.image.description="An OpenAI-compatible gateway in front of many model providers" \
      org.opencontainers.image.licenses="Apache-2.0"
COPY --from=build /out/llmvega /usr/local/bin/llmvega
COPY --from=build /src/LICENSE /src/NOTICE /usr/share/doc/llmvega/
# llmvega.spdx.json names every crate compiled in, which the binary does not record: the image's
# SBOM takes them from it.
COPY --from=build /out/THIRD_PARTY_NOTICES.md /out/llmvega.spdx.json /usr/share/doc/llmvega/
# The working directory, where the usage write-ahead log goes by default: mount a volume here so it
# survives a restart.
COPY --from=build --chown=65532:65532 /out/state /var/lib/llmvega
WORKDIR /var/lib/llmvega
EXPOSE 4000
USER 65532:65532
HEALTHCHECK --interval=15s --timeout=6s --start-period=30s --retries=3 \
    CMD ["/usr/local/bin/llmvega", "health"]
# Every command reads the configuration here, so `llmvega setup owner` and the others work in the
# container as they are. The built-in one takes everything from the environment
# (deploy/container/llmvega.yaml); mount a file at the same path to replace it.
COPY --from=build /src/deploy/container/llmvega.yaml /etc/llmvega/llmvega.yaml
ENV LV_CONFIG=/etc/llmvega/llmvega.yaml
ENTRYPOINT ["/usr/local/bin/llmvega"]
CMD ["serve"]
