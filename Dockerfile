# Shadowbook in a container: `shadowbook serve` on 0.0.0.0:3001, state in /data.
#
#   docker build -t shadowbook .
#   docker run --rm -p 3001:3001 -v shadowbook-data:/data shadowbook
#
# Arguments after the image name replace the default command, e.g. an offline replay of a
# recording mounted at /fixtures:
#
#   docker run --rm -p 3001:3001 -v "$PWD/fixtures:/fixtures:ro" shadowbook \
#     serve --listen 0.0.0.0:3001 --replay /fixtures/ws/BTC.all.jsonl --no-persist

# ---- build ----------------------------------------------------------------------------------
FROM rust:1.99-bookworm AS build
WORKDIR /src
# Only what the build reads, so edits to docs, tools or fixtures do not invalidate this layer.
COPY Cargo.toml Cargo.lock ./
COPY crates crates
# tools/bench is a workspace member, so cargo needs its manifest to load the workspace.
COPY tools/bench tools/bench
# The registry and target caches stay on the build host between builds; the binary is copied
# out of the cached target directory in the same step.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p shadowbook \
    && install -D target/release/shadowbook /out/shadowbook \
    && install -d -o 65532 -g 65532 /out/data

# ---- runtime --------------------------------------------------------------------------------
# glibc, libgcc and CA certificates (for the upstream TLS connections), no shell, runs as
# uid 65532.
FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /out/shadowbook /usr/local/bin/shadowbook
COPY --from=build --chown=65532:65532 /out/data /data
WORKDIR /data
VOLUME /data
EXPOSE 3001
ENTRYPOINT ["/usr/local/bin/shadowbook"]
# Inside a container the server has to listen on every interface to be reachable. The admin
# API (/shadowbook/*) still answers only loopback callers unless SHADOWBOOK_ADMIN_TOKEN is set.
CMD ["serve", "--listen", "0.0.0.0:3001", "--data-dir", "/data"]
