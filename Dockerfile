# Build stage
FROM rust:1.88-slim-bookworm AS builder

# Install OpenSSL for VAPID key generation
RUN apt-get update && apt-get install -y pkg-config libssl-dev

WORKDIR /usr/src/app

# First, copy all the workspace files
COPY . .

# Then build
ARG CARGO_BUILD_JOBS
RUN cargo build --release --locked

# Runtime stage
FROM debian:bookworm-slim

# Install OpenSSL for runtime
RUN apt-get update && apt-get install -y openssl ca-certificates \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

# Copy binary from builder
COPY --from=builder /usr/src/app/target/release/nostr-notification-server .

# Set environment variables
ENV NNS_DB_PATH=/app/db
ENV RUST_LOG=info
ENV MALLOC_ARENA_MAX=4

# Expose HTTP port
EXPOSE 3030

# Mount points for persistent data
VOLUME ["/app/db", "/app/config"]

CMD ["./nostr-notification-server"]
