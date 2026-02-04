# Build stage
FROM rust:1-bookworm AS builder
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release

# Runtime stage
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/target/release/proxyregistry /usr/local/bin/
ENV RUST_LOG=info
EXPOSE 5000
VOLUME /var/cache/registry
ENTRYPOINT ["proxyregistry"]
CMD ["--listen", "0.0.0.0:5000", "--cache-dir", "/var/cache/registry"]
