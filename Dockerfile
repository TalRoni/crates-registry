FROM node:bullseye AS frontend-builder

RUN npm install -g yarn

COPY ./frontend /code/frontend
WORKDIR /code/frontend
RUN yarn install
RUN yarn build


FROM rust:bullseye AS rust-builder

# For caching purposes
RUN cargo install cargo-update
RUN cargo install-update -a

COPY . /code
WORKDIR /code
COPY --from=frontend-builder /code/frontend/build /code/frontend/build
RUN cargo build --release

FROM debian:bookworm

# tini runs as PID 1 and reaps orphaned processes (e.g. descendants of
# killed `git http-backend` processes).
RUN apt update && apt install -y git tini
RUN git config --global user.name "Crates Registry"
RUN git config --global user.email "crates@registry.com"
COPY --from=rust-builder /code/target/release/crates-registry ./
WORKDIR /
# `-s` registers tini as a child subreaper, so it also works (without a
# warning) when the container is started with `--init`.
ENTRYPOINT [ "/usr/bin/tini", "-s", "--", "./crates-registry"]
