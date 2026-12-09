# flexnit-engine — Render (and generic Docker hosts)
# Multistage: build the Rust engine from source, ship a slim runtime.
# Listens on $PORT (Render injects it; default 7860 for local docker runs).

FROM rust:bookworm AS builder
RUN apt-get update \
 && apt-get install -y --no-install-recommends cmake g++ pkg-config libssl-dev \
 && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY static ./static
RUN cargo build --release --locked \
 && cp target/release/flexnit-engine /usr/local/bin/flexnit-engine

FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/*

COPY --from=builder /usr/local/bin/flexnit-engine /usr/local/bin/flexnit-engine
COPY catalog/seed.json /app/catalog/seed.json
RUN mkdir -p /app/data
WORKDIR /app

# Secrets via host env (Render dashboard): FLEXNIT_API_KEY, FLEXNIT_TMDB_API_KEY
CMD /bin/sh -c "exec flexnit-engine --bind 0.0.0.0 --port ${PORT:-7860} --data-dir /app/data --seed /app/catalog/seed.json --metadata-timeout-secs 60 --cache-cap-gb 5"
