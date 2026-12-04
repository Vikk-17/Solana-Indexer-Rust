# Build with the native tools required by the repository's .cargo linker config.
FROM rust:1-bookworm AS builder

RUN apt-get update \
    && apt-get install --yes --no-install-recommends \
        clang \
        mold \
        libpq-dev \
        pkg-config \
        ca-certificates \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build

COPY Cargo.toml Cargo.lock ./
COPY .cargo .cargo
COPY src src
COPY migrations migrations

RUN cargo build --locked --release

# Keep the runtime image small and avoid shipping a compiler or source tree.
FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install --yes --no-install-recommends \
        ca-certificates \
        libpq5 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --create-home indexer

WORKDIR /app
COPY --from=builder /build/target/release/indexer /usr/local/bin/indexer

ENV RUST_LOG=indexer=info
USER indexer

ENTRYPOINT ["/usr/local/bin/indexer"]
