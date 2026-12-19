FROM rust:1-slim-trixie AS builder
RUN --mount=type=bind,target=/src \
    --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,id=/src/target,target=/build \
    cargo build --manifest-path /src/Cargo.toml --target-dir /build \
      --release --locked --bin flow-server \
    && cp /build/release/flow-server /flow-server

FROM debian:trixie-slim
RUN install -d -o 10001 -g 10001 /var/lib/flow
COPY --from=builder /flow-server /usr/local/bin/flow-server
USER 10001:10001
ENV FLOW_BIND=0.0.0.0:3000 FLOW_DATA=/var/lib/flow
EXPOSE 3000
STOPSIGNAL SIGINT
ENTRYPOINT ["flow-server"]
