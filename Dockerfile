# ---- build the Rust server ----
# cargo-chef builds the dependencies in their own cached layer, so code changes
# only recompile Lectern itself (this matters for the emulated arm64 build).
FROM lukemathwalker/cargo-chef:latest-rust-1-bookworm AS chef
WORKDIR /src

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS build
COPY --from=planner /src/recipe.json recipe.json
RUN cargo chef cook --release --locked -p lectern-server --recipe-path recipe.json
COPY . .
RUN cargo build --release --locked -p lectern-server

# ---- runtime ----
FROM debian:bookworm-slim

ARG PANDOC_VERSION=3.14
ARG TARGETARCH

# pandoc converts Word and LaTeX documents (equations included) for the reader.
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl \
 && ARCH="${TARGETARCH:-$(dpkg --print-architecture)}" \
 && curl -fsSL -o /tmp/pandoc.deb \
      "https://github.com/jgm/pandoc/releases/download/${PANDOC_VERSION}/pandoc-${PANDOC_VERSION}-1-${ARCH}.deb" \
 && apt-get install -y /tmp/pandoc.deb \
 && rm /tmp/pandoc.deb \
 && apt-get purge -y curl && apt-get autoremove -y && rm -rf /var/lib/apt/lists/*

COPY --from=build /src/target/release/lectern-server /usr/local/bin/lectern-server

RUN useradd --create-home --uid 1000 lectern && mkdir -p /data && chown lectern /data
USER lectern

ENV HOST=0.0.0.0 PORT=8000 DATA_DIR=/data RUST_LOG=info
VOLUME /data
EXPOSE 8000
HEALTHCHECK --interval=30s --timeout=5s CMD ["lectern-server", "healthcheck"]
CMD ["lectern-server"]
