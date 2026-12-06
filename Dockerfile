# ---------- Builder stage ----------
FROM rust:1-bookworm AS builder
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY assets ./assets
RUN cargo build --release

# ---------- Runtime stage ----------
FROM debian:bookworm-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home --uid 10001 appuser \
    && mkdir -p /data \
    && chown appuser:appuser /data
WORKDIR /app
COPY --from=builder /app/target/release/mealstomany /usr/local/bin/mealstomany
COPY assets ./assets

ENV PORT=3000 \
    DATABASE_PATH=/data/mealstomany.db \
    RUST_LOG=info

EXPOSE 3000
USER appuser
CMD ["mealstomany"]
