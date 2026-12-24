FROM rust:1.89-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY contrib ./contrib
RUN cargo build --release --locked

FROM debian:bookworm-slim
LABEL org.opencontainers.image.title="hddctl" \
    org.opencontainers.image.version="0.10.0" \
    org.opencontainers.image.description="Manage a sleeping JBOD anime library on Linux" \
    org.opencontainers.image.licenses="GPL-2.0-only" \
    org.opencontainers.image.source="https://github.com/Lunoriy/hddctl"
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates cryptsetup-bin curl e2fsprogs fuse3 hdparm mergerfs smartmontools util-linux \
    && rm -rf /var/lib/apt/lists/* \
    && install -d /etc/hddctl
COPY pool.example.toml /etc/hddctl/pool.toml
COPY --from=build /src/target/release/hddctl /usr/local/bin/hddctl
ENTRYPOINT ["hddctl"]
CMD ["--help"]
