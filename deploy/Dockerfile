FROM rust:1.99-slim-bookworm AS build
RUN apt-get update && apt-get install -y --no-install-recommends git pkg-config libpq-dev libssl-dev && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
ARG BIN
RUN cargo build --locked --release --bin "$BIN" && cp "target/release/$BIN" /vox

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl libpq5 libssl3 && rm -rf /var/lib/apt/lists/*
COPY --from=build /vox /usr/local/bin/vox
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/vox"]
