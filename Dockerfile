# Multi-stage minimal release image for srch
FROM rust:1.86-slim-bookworm AS builder

RUN apt-get update && apt-get install -y --no-install-recommends git ca-certificates pkg-config \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY assets ./assets
COPY src ./src
COPY tests ./tests

# Override target-cpu=native for portable container builds
ENV RUSTFLAGS=""
RUN cargo build --release --locked

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=builder /src/target/release/srch /usr/local/bin/srch
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/srch", "serve", "--host", "0.0.0.0", "--port", "8080"]
