# wardrobe-mcp container image.
#
#   docker build -t wardrobe-mcp .         # the runtime image
#   docker build --target check .          # clippy and the test suite
#
# Bases are pinned by digest. Bump tag and digest together.

FROM rust:1.100.1-slim-bookworm@sha256:47145dcd375f5f2a29b245a79009b5a341c6001cf42e9bff5f5e5ab9f4abf16a AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked && cp target/release/wardrobe-mcp /wardrobe-mcp

FROM build AS check
RUN rustup component add clippy
COPY tests ./tests
COPY extension ./extension
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo clippy --locked --all-targets -- -D warnings && cargo test --locked

# distroless/cc: glibc and CA certificates, no shell.
FROM gcr.io/distroless/cc-debian12:nonroot@sha256:9dac0a79194e45a7da0158a9c6da57b217585af0786db3845d1f0ec1a0dd182f
COPY --from=build /wardrobe-mcp /usr/local/bin/wardrobe-mcp
# Numeric, so Kubernetes can verify runAsNonRoot.
USER 65532:65532
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/wardrobe-mcp"]
