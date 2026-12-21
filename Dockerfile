FROM rust:1.89-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY contrib ./contrib
RUN cargo build --release --locked

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates e2fsprogs hdparm mergerfs smartmontools util-linux \
    && rm -rf /var/lib/apt/lists/* \
    && install -d /etc/hddctl
COPY pool.example.toml /etc/hddctl/pool.toml
COPY --from=build /src/target/release/hddctl /usr/local/bin/hddctl
ENTRYPOINT ["hddctl"]
CMD ["--help"]
