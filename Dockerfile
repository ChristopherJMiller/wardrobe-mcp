# wardrobe-mcp container image.
#
#   docker build -t wardrobe-mcp .         # the runtime image
#   docker build --target check .          # clippy and the test suite
#
# Bases are pinned by digest. Bump tag and digest together.
#
# The dependencies are compiled in their own layer, against stub sources, so a
# change to src/ rebuilds only this crate. In CI that layer comes from the
# GitHub Actions cache (see .github/workflows/image.yml).

FROM rust:1.100.1-slim-bookworm@sha256:47145dcd375f5f2a29b245a79009b5a341c6001cf42e9bff5f5e5ab9f4abf16a AS deps
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
RUN mkdir src \
    && echo 'fn main() {}' > src/main.rs \
    && touch src/lib.rs \
    && cargo build --release --locked \
    && rm -rf src target/release/.fingerprint/wardrobe-mcp-* target/release/deps/wardrobe_mcp-* \
        target/release/deps/libwardrobe_mcp-* target/release/wardrobe-mcp*

FROM deps AS build
COPY src ./src
# src/extension.rs builds the pinned fingerprint in.
COPY extension ./extension
# COPY keeps the files' times, which can be older than the stub build: make sure cargo rebuilds.
RUN find src extension -type f -exec touch {} + \
    && cargo build --release --locked \
    && cp target/release/wardrobe-mcp /wardrobe-mcp

FROM build AS check
RUN rustup component add clippy
COPY tests ./tests
RUN cargo clippy --locked --all-targets -- -D warnings && cargo test --locked

# distroless/cc: glibc and CA certificates, no shell.
FROM gcr.io/distroless/cc-debian12:nonroot@sha256:9dac0a79194e45a7da0158a9c6da57b217585af0786db3845d1f0ec1a0dd182f
COPY --from=build /wardrobe-mcp /usr/local/bin/wardrobe-mcp
# Numeric, so Kubernetes can verify runAsNonRoot.
USER 65532:65532
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/wardrobe-mcp"]
