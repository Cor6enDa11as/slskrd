# syntax=docker/dockerfile:1

# ⛔ `rust:1.91-slim` следует за текущим Debian (trixie), а рантайм ниже —
# bookworm: бинарь собирался против более новой glibc, чем есть в образе.
FROM rust:1.91-slim-bookworm AS build
WORKDIR /src

# Cache dependency compilation: build against a stub crate first, so source
# edits only rebuild slskrd itself.
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src && echo 'fn main() {}' > src/main.rs && echo '' > src/lib.rs \
    && cargo build --release --locked \
    && rm -rf src

# Only what the binary embeds is copied: src/ and the static status page in web/.
COPY src ./src
COPY web ./web
# The copied files may carry mtimes older than the stub build; touch them so
# Cargo rebuilds the real binary instead of keeping the stub.
RUN touch src/*.rs web/index.html
RUN cargo build --release --locked

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 10001 slskrd \
    && useradd --uid 10001 --gid slskrd --home-dir /var/lib/slskrd --shell /usr/sbin/nologin slskrd \
    && install -d -o slskrd -g slskrd /var/lib/slskrd /var/lib/slskrd/downloads \
        /srv/slskrd /srv/slskrd/downloads /srv/music /etc/slskrd

COPY --from=build /src/target/release/slskrd /usr/local/bin/slskrd
COPY examples/slskrd.docker.toml /etc/slskrd/slskrd.toml

USER slskrd
VOLUME ["/var/lib/slskrd"]
EXPOSE 5030 2234

# Liveness only: the process answers /healthz without a token. Does not check
# the Soulseek session; use /api/status with the token for that.
HEALTHCHECK --interval=30s --timeout=3s --start-period=5s --retries=3 \
    CMD curl -fsS http://127.0.0.1:5030/healthz >/dev/null || exit 1

ENTRYPOINT ["/usr/local/bin/slskrd"]
CMD ["/etc/slskrd/slskrd.toml"]
