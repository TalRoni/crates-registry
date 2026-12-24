FROM node:bullseye AS frontend-builder

RUN npm install -g yarn

COPY ./frontend /code/frontend
WORKDIR /code/frontend
RUN yarn install
RUN yarn build


# Same Debian release as the runtime stage: a bullseye-built binary links
# libssl.so.1.1, which bookworm doesn't ship, so the image failed to start (#12).
FROM rust:bookworm AS rust-builder

# For caching purposes
RUN cargo install cargo-update
RUN cargo install-update -a

COPY . /code
WORKDIR /code
COPY --from=frontend-builder /code/frontend/build /code/frontend/build
RUN cargo build --release

FROM debian:bookworm

# Run as a dedicated unprivileged user (#69). The UID/GID are fixed so that
# host-side ownership of mounted volumes is predictable:
#   chown -R 10001:10001 /path/to/registry
ARG REGISTRY_UID=10001
ARG REGISTRY_GID=10001

# tini runs as PID 1: it forwards SIGTERM/SIGINT to crates-registry (which
# shuts down gracefully) and reaps orphaned `git` helper processes (e.g.
# descendants of killed `git http-backend` processes, #67).
RUN apt-get update \
    && apt-get install -y --no-install-recommends git tini ca-certificates libssl3 \
    && rm -rf /var/lib/apt/lists/*
RUN groupadd --system --gid ${REGISTRY_GID} registry \
    && useradd --system --uid ${REGISTRY_UID} --gid registry \
        --home-dir /home/registry --create-home --shell /usr/sbin/nologin registry \
    && mkdir -p /registry \
    && chown registry:registry /registry
COPY --from=rust-builder /code/target/release/crates-registry /usr/local/bin/crates-registry

USER registry:registry
ENV HOME=/home/registry
# Global git config lives in $HOME/.gitconfig, which must be writable by the
# server user: the server records the index as a git `safe.directory` there.
RUN git config --global user.name "Crates Registry" \
    && git config --global user.email "crates@registry.com"

# /registry (the documented registry data directory) is owned by the
# `registry` user, so an empty named volume mounted there inherits that
# ownership; bind mounts must be chowned on the host (see README).
WORKDIR /home/registry
# Unprivileged port used by the documented examples (`-b 0.0.0.0:8080`);
# without `-b`, `serve` listens on its default 0.0.0.0:5000.
EXPOSE 8080
# `-s` registers tini as a child subreaper, so it also reaps orphans
# (without a warning) when the container is started with `--init`.
ENTRYPOINT ["/usr/bin/tini", "-s", "--", "/usr/local/bin/crates-registry"]
