# syntax=docker/dockerfile:1.7
# Build from the repository root. The build stage runs on the build machine and
# cross-compiles, so linux/arm64 builds on an x86_64 host without QEMU:
#   docker build -f deploy/Dockerfile --platform linux/arm64 -t borril/borrild:dev .
# Export the borrild and borril binaries for a platform instead of an image:
#   docker build -f deploy/Dockerfile --platform linux/arm64 --target binaries \
#     --output type=local,dest=dist .
# Cache mounts, keyed per target architecture, keep the cargo registry, git checkouts
# and target dir between builds, so a source change recompiles only Borril's crates.
# Borril's sources are touched before each build: COPY keeps the host's mtimes, and a file
# older than the cached artifacts would otherwise be skipped as unchanged.

ARG RUST_IMAGE=rust:1-slim-bookworm
ARG RUNTIME_IMAGE=gcr.io/distroless/cc-debian12:nonroot

FROM --platform=$BUILDPLATFORM ${RUST_IMAGE} AS toolchain
ARG TARGETARCH
RUN case "$TARGETARCH" in \
      amd64) echo x86_64-unknown-linux-gnu > /rust-target ;; \
      arm64) echo aarch64-unknown-linux-gnu > /rust-target ;; \
      *) echo "unsupported TARGETARCH $TARGETARCH" >&2; exit 1 ;; \
    esac \
 && if [ "$(cat /rust-target)" != "$(rustc -vV | sed -n 's/^host: //p')" ]; then \
      case "$TARGETARCH" in \
        amd64) pkgs="gcc-x86-64-linux-gnu libc6-dev-amd64-cross" ;; \
        arm64) pkgs="gcc-aarch64-linux-gnu libc6-dev-arm64-cross" ;; \
      esac; \
      apt-get update \
      && apt-get install -y --no-install-recommends $pkgs \
      && rm -rf /var/lib/apt/lists/*; \
    fi \
 && rustup target add "$(cat /rust-target)"
ENV CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc \
    AR_aarch64_unknown_linux_gnu=aarch64-linux-gnu-ar \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc \
    CC_x86_64_unknown_linux_gnu=x86_64-linux-gnu-gcc \
    AR_x86_64_unknown_linux_gnu=x86_64-linux-gnu-ar

FROM toolchain AS build
ARG TARGETARCH
ARG CARGO_BUILD_JOBS=11
ENV CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS} \
    CARGO_PROFILE_RELEASE_STRIP=symbols \
    CARGO_INCREMENTAL=0 \
    CARGO_TERM_COLOR=never
WORKDIR /src
COPY . .
RUN --mount=type=cache,id=borril-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=borril-cargo-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=borril-target-${TARGETARCH},target=/src/target \
    target="$(cat /rust-target)" \
 && find crates examples -type f -exec touch {} + \
 && if [ "$target" = "$(rustc -vV | sed -n 's/^host: //p')" ]; then \
      unset CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER CC_aarch64_unknown_linux_gnu AR_aarch64_unknown_linux_gnu \
            CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER CC_x86_64_unknown_linux_gnu AR_x86_64_unknown_linux_gnu; \
    fi \
 && cargo build --locked --release --target "$target" -p borrild --bin borrild --features postgres \
 && cargo build --locked --release --target "$target" -p borril-cli --bin borril --features postgres \
 && install -D -m 0755 "target/$target/release/borrild" /out/usr/local/bin/borrild \
 && install -D -m 0755 "target/$target/release/borril" /bin-out/borril \
 && install -m 0755 "target/$target/release/borrild" /bin-out/borrild \
 && install -d -m 0700 /out/var/lib/borril /out/var/lib/borril/sandbox /out/run/borril \
 && install -D -m 0644 deploy/borril.container.toml /cfg/etc/borril/borril.toml

FROM scratch AS binaries
COPY --from=build /bin-out/ /

FROM ${RUNTIME_IMAGE} AS runtime
ARG VERSION=unknown
ARG REVISION=unknown
LABEL org.opencontainers.image.title="borrild" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.revision="${REVISION}" \
      org.opencontainers.image.licenses="LicenseRef-PolyForm-Shield-1.0.0"
COPY --from=build --chown=65532:65532 /out/ /
COPY --from=build /cfg/ /
USER 65532:65532
ENV BORRIL_CONFIG=/etc/borril/borril.toml
VOLUME ["/var/lib/borril", "/run/borril"]
ENTRYPOINT ["/usr/local/bin/borrild", "--profile", "production"]
HEALTHCHECK --interval=10s --timeout=3s --start-period=10s --retries=3 \
  CMD ["/usr/local/bin/borrild", "health", "--socket", "/run/borril/borril.sock"]
