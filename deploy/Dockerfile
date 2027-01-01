FROM rust:1.99-slim-bookworm AS build
RUN apt-get update && apt-get install -y --no-install-recommends git cmake pkg-config libpq-dev libssl-dev && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY git-deps ./git-deps
ARG BIN
ENV CARGO_NET_GIT_FETCH_WITH_CLI=true
RUN if [ -f /src/git-deps/vox-shared.bundle ]; then git clone --bare /src/git-deps/vox-shared.bundle /src/git-deps/vox-shared.git && git config --global url.file:///src/git-deps/vox-shared.git.insteadOf https://github.com/vox-suite/vox-shared.git; fi
RUN cargo build --locked --release --bin "$BIN" && cp "target/release/$BIN" /vox

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl libpq5 libssl3 && rm -rf /var/lib/apt/lists/*
COPY --from=build /vox /usr/local/bin/vox
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/vox"]
