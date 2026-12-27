FROM rust:1.100.1-trixie@sha256:d8efef4176c256ac3b3a94cb964ce570e37906df5a818b4e8a0993a886b5932f AS build
ARG OWNPG_BUILD_COMMIT=unknown
ARG SOURCE_DATE_EPOCH=
ENV OWNPG_BUILD_COMMIT=$OWNPG_BUILD_COMMIT \
    SOURCE_DATE_EPOCH=$SOURCE_DATE_EPOCH
RUN apt-get update \
    && apt-get install -y --no-install-recommends clang libclang-dev python3 \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY rust-toolchain.toml ./
RUN rustup toolchain install
RUN cargo install --locked cargo-auditable@0.7.8 \
    && cargo install --locked cargo-about@0.9.3 --features cli
RUN install -d -m 0700 /out/var/lib/ownpg /out/var/lib/ownpg/config /out/var/lib/ownpg/data /out/var/lib/ownpg/state
COPY Cargo.toml Cargo.lock about.toml LICENSE-MIT LICENSE-APACHE ./
COPY crates ./crates
COPY scripts/tasks/third-party-notices.py ./scripts/tasks/third-party-notices.py
RUN cargo auditable build --profile dist --locked -p ownpg \
    && python3 scripts/tasks/third-party-notices.py THIRD_PARTY_NOTICES \
    && install -m 0755 target/dist/ownpg /ownpg \
    && mkdir -p /doc \
    && install -m 0644 THIRD_PARTY_NOTICES LICENSE-MIT LICENSE-APACHE /doc/

FROM gcr.io/distroless/cc-debian13:nonroot@sha256:147226966a55b5d45e282d5c504872f2b0abcc2ef2a3a7eba44f8e175f872bdd
ARG OWNPG_VERSION=0.0.0-local
ARG OWNPG_BUILD_COMMIT=unknown
LABEL org.opencontainers.image.title="OwnPG" \
      org.opencontainers.image.description="OwnPG MCP server for PostgreSQL in remote mode" \
      org.opencontainers.image.source="https://github.com/devops-infinity/ownpg-releases" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0" \
      org.opencontainers.image.version="$OWNPG_VERSION" \
      org.opencontainers.image.revision="$OWNPG_BUILD_COMMIT"
COPY --from=build /ownpg /usr/local/bin/ownpg
COPY --from=build /doc/ /usr/share/doc/ownpg/
COPY --from=build --chown=65532:65532 /out/var/lib/ownpg /var/lib/ownpg
ENV OWNPG_BIND=0.0.0.0:8765 \
    OWNPG_NO_INPUT=true \
    XDG_CONFIG_HOME=/var/lib/ownpg/config \
    XDG_DATA_HOME=/var/lib/ownpg/data \
    XDG_STATE_HOME=/var/lib/ownpg/state
USER 65532:65532
WORKDIR /var/lib/ownpg
EXPOSE 8765
HEALTHCHECK --interval=30s --timeout=10s --start-period=15s --retries=3 \
  CMD ["/usr/local/bin/ownpg", "health", "--quiet"]
ENTRYPOINT ["/usr/local/bin/ownpg"]
CMD ["serve", "--http"]
