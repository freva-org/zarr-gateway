# syntax=docker/dockerfile:1
# zarr-gateway container image.
#
# From source:            docker build -t zarr-gateway .
# From release binaries:  put them at dist/amd64/zarr-gateway and
#                         dist/arm64/zarr-gateway, then
#                         docker buildx build --build-arg BINARY=prebuilt \
#                           --platform linux/amd64,linux/arm64 .
# The second is what .github/workflows/docker.yml does, so the image holds
# the same binary as the release (built on manylinux_2_28).
#
# The gateway runs as an unprivileged user (65532) and listens on
# 0.0.0.0:8321. Mount the config at /etc/zarr-gateway/gateway.toml, the
# data read-only, and something writable at /var/lib/zarr-gateway for
# aggregates. See docs/deployment/container.md.

ARG BINARY=source

FROM rust:1-bookworm AS source
# hadolint ignore=DL3008
RUN apt-get update && apt-get install -y --no-install-recommends cmake \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p zarr-gateway \
    && cp target/release/zarr-gateway /zarr-gateway

FROM scratch AS prebuilt
ARG TARGETARCH
COPY dist/${TARGETARCH}/zarr-gateway /zarr-gateway

FROM ${BINARY} AS binary

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=binary --chmod=0755 /zarr-gateway /usr/local/bin/zarr-gateway
ENV ZARR_GATEWAY_BIND=0.0.0.0:8321
EXPOSE 8321
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/zarr-gateway"]
CMD ["serve", "--config", "/etc/zarr-gateway/gateway.toml"]
