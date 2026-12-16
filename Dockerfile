# syntax=docker/dockerfile:1

# The control node image: `seiji` and a pinned `rqlited`, for linux/amd64 and linux/arm64. The
# command picks what runs:
#   docker run ... ghcr.io/wiljafor1/seiji seiji cluster run-control   (a control node: rqlited and
#                                                                         seiji serve, compose.yaml)
#   docker run ... ghcr.io/wiljafor1/seiji seiji serve -c /config/seiji.json
#   docker run ... ghcr.io/wiljafor1/seiji rqlited -node-id 1 ... /data/rqlite
# It runs as uid/gid 10001 and works with a read-only root filesystem: state goes to the /data
# volume, temporary files to /tmp (a tmpfs).
#
# Build: docker buildx build --platform linux/amd64,linux/arm64 --build-arg SEIJI_COMMIT=$(git rev-parse HEAD) .
# The build stages run on the build host and cross-compile, so no emulation is needed.
# .dockerignore leaves .git out: SEIJI_COMMIT gives build.rs the commit for `seiji --version`.
# .dockerignore lists the files the build reads; a new one outside src/ goes there.

# Matches rust-version in Cargo.toml.
ARG RUST_VERSION=1.89

FROM --platform=$BUILDPLATFORM rust:${RUST_VERSION}-bookworm AS build
ARG TARGETARCH
ARG BUILDARCH
RUN case "$TARGETARCH" in \
      amd64) echo x86_64-unknown-linux-gnu > /target; echo x86_64-linux-gnu > /triple ;; \
      arm64) echo aarch64-unknown-linux-gnu > /target; echo aarch64-linux-gnu > /triple ;; \
      *) echo "unsupported architecture $TARGETARCH" >&2; exit 1 ;; \
    esac \
    && if [ "$TARGETARCH" != "$BUILDARCH" ]; then \
      apt-get update \
      && apt-get install -y --no-install-recommends "gcc-$(sed s/_/-/g /triple)" "libc6-dev-$TARGETARCH-cross" \
      && rm -rf /var/lib/apt/lists/*; \
    fi \
    && rustup target add "$(cat /target)"
WORKDIR /src
COPY . .
ARG SEIJI_COMMIT
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target,id=seiji-target-$TARGETARCH \
    target=$(cat /target) && triple=$(cat /triple) \
    && env_target=$(echo "$target" | tr a-z- A-Z_) \
    && export "CARGO_TARGET_${env_target}_LINKER=$triple-gcc" "CC_$(echo "$target" | tr - _)=$triple-gcc" \
    && SEIJI_COMMIT="$SEIJI_COMMIT" cargo build --release --locked --target "$target" \
    && cp "target/$target/release/seiji" /seiji

FROM --platform=$BUILDPLATFORM buildpack-deps:bookworm-curl AS rqlite
ARG TARGETARCH
ARG RQLITE_VERSION=10.10.2
ARG RQLITE_SHA256_AMD64=c7b8611d14214054c95f444ab7ea3abf645ade0283b7a4a49824e3ff9a4e8ece
ARG RQLITE_SHA256_ARM64=b045980ee060fbc514ff39de43ce3d2c243496f2d6f35a3119f21c86edd7cf87
RUN case "$TARGETARCH" in \
      amd64) sha256=$RQLITE_SHA256_AMD64 ;; \
      arm64) sha256=$RQLITE_SHA256_ARM64 ;; \
      *) echo "unsupported architecture $TARGETARCH" >&2; exit 1 ;; \
    esac \
    && name="rqlite-v$RQLITE_VERSION-linux-$TARGETARCH" \
    && curl -fsSLo /rqlite.tar.gz "https://github.com/rqlite/rqlite/releases/download/v$RQLITE_VERSION/$name.tar.gz" \
    && echo "$sha256  /rqlite.tar.gz" | sha256sum -c - \
    && tar -xzf /rqlite.tar.gz -C / \
    && mv "/$name/rqlited" "/$name/rqlite" /usr/local/bin/
# The image's own user, and the /data mount point it owns: a new volume takes that owner.
RUN mkdir -p /rootfs/etc /rootfs/data \
    && printf 'root:x:0:0:root:/root:/sbin/nologin\nnobody:x:65534:65534:nobody:/nonexistent:/sbin/nologin\nseiji:x:10001:10001:seiji:/data:/sbin/nologin\n' > /rootfs/etc/passwd \
    && printf 'root:x:0:\nnobody:x:65534:\nseiji:x:10001:\n' > /rootfs/etc/group

# glibc, libgcc and CA certificates; no shell, no package manager.
FROM gcr.io/distroless/cc-debian12
ARG SEIJI_COMMIT
LABEL org.opencontainers.image.source="https://github.com/wiljafor1/seiji" \
      org.opencontainers.image.description="Seiji control node: seiji and rqlited" \
      org.opencontainers.image.licenses="MIT" \
      org.opencontainers.image.revision="$SEIJI_COMMIT"
COPY --from=rqlite /rootfs/etc/passwd /rootfs/etc/group /etc/
COPY --from=rqlite --chown=10001:10001 /rootfs/data /data
COPY --from=rqlite /usr/local/bin/rqlited /usr/local/bin/rqlite /usr/local/bin/
COPY --from=build /seiji /usr/local/bin/seiji
USER 10001:10001
WORKDIR /data
# A control node's config, where `seiji cluster run-control` writes it: `seiji user ...` and
# `seiji cluster ...` run in the container (docker exec, kubectl exec) find it without -c.
ENV HOME=/data TMPDIR=/tmp SEIJI_CONFIG=/data/etc/seiji.json
VOLUME ["/data"]
# seiji's HTTP port, the node API, the enrollment endpoint, then rqlited's HTTP and Raft ports.
EXPOSE 4780 4781 4782 4001 4002
CMD ["seiji", "--help"]
