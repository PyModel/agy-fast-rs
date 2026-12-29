# Multi-stage pure-Rust container for agy-fast-mcp (zero Node.js, zero OpenSSL).
FROM rust:1.101-alpine AS builder

RUN apk add --no-cache musl-dev

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY plugin.json mcp_config.json hooks.json LICENSE README.md ./
COPY rules ./rules
COPY assets ./assets

RUN cargo build --profile dist --locked --bin agy-fast-mcp

FROM alpine:3.21

RUN apk add --no-cache git ca-certificates \
    && adduser -D -u 10001 agy

COPY --from=builder /src/target/dist/agy-fast-mcp /usr/local/bin/agy-fast-mcp
RUN ln -s /usr/local/bin/agy-fast-mcp /usr/local/bin/agy-fast

ENV AGY_FAST_AUTO_UPDATE=off

USER agy
WORKDIR /workspace

ENTRYPOINT ["/usr/local/bin/agy-fast-mcp"]
