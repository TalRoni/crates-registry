# Crates Registry
![](frontend/public/logo192.png)  
[![Static Badge](https://img.shields.io/badge/crates.io-v0.1.3-blue)](https://crates.io/crates/crates-registry)
[![Static Badge](https://img.shields.io/badge/docker-v0.1.3-blue)](https://hub.docker.com/r/talroni/crates-registry)
## Description

Crates Registry is a tool for serving and publishing crates and serving rustup installation in offline networks. (like Verdaccio as npm registry)
The project partially uses code from these open source projects: [panamax project](https://github.com/panamax-rs/panamax) and [cargo-http-registry](https://github.com/d-e-s-o/cargo-http-registry) and they deserve credit accordingly.

![](home_page.png)

## Installation
Crates Registry can be installed with cargo:
```bash
$ cargo install crates-registry
```
Building from source (a checkout of this repository) needs Rust 1.88 or newer with the locked dependencies
(`cargo build --release --locked`, or `cargo install --locked --path .`; build the frontend first, `build.rs`
needs `frontend/build`). Without `--locked`, cargo may pick newer dependencies that need a newer Rust.

Also available in docker (recommended for serving use):
```bash
$ docker run -d --name crates-registry --stop-timeout 40 -e RUST_LOG=info -v /path/to/mirror-folder:/registry -p 80:8080 talroni/crates-registry:latest serve -b 0.0.0.0:8080 -s <server ip>:80 --root-registry /registry
```
(See [Serving](#serving) for what `-b` and `-s` do and how to adjust them, and
[Running in Docker](#running-in-docker-non-root) for volume ownership.)
The image is published on Docker Hub as
[`talroni/crates-registry`](https://hub.docker.com/r/talroni/crates-registry) (there is no
image called plain `crates-registry`, so `docker pull crates-registry` fails). `latest` is
updated by every release. To run the current `main` instead, build it yourself:
`docker build -t talroni/crates-registry:latest .`

## Usage
There are several possible uses:
* [Packing](#packing) - Pack rust installation (and the crates a project needs) in the online network.
* [Unpacking](#unpacking) - Unpacking new rust installation into the registry folder (also possible through the UI).
* [Serving](#serving) - Serve the registry in your offline network.

### Packing
Packing rust installations on the online side to serve later in the offline network.
We download the rust installations in self-contained directories and pack the directory in tar file.
packing example:
```bash
$ crates-registry pack --pack-file packed_file.tar --rust-versions 1.67.1,nightly-2023-03-04 --platforms x86_64-unknown-linux-gnu
```
Run `crates-registry pack --help` for all available options.

#### Packing crates
A pack can also carry crates.io crates, so one pack file (and one tool) mirrors both the toolchain and the
dependencies a project needs. `--crates-lockfile` takes a project's `Cargo.lock` (can be repeated) and packs every
locked crates.io crate; git and path dependencies are skipped with a warning. `--crates` adds individual crates as
`name@version`. Each `.crate` file is downloaded from crates.io (honouring `--threads` and `--retries`) and verified
against the checksum in its crates.io index entry and in `Cargo.lock`, and is packed together with that index entry:
```bash
$ crates-registry pack --pack-file packed_file.tar --rust-versions 1.70.0 --platforms x86_64-unknown-linux-gnu --crates-lockfile Cargo.lock
```
`--no-toolchains` packs only the crates:
```bash
$ crates-registry pack --pack-file crates.tar --no-toolchains --crates-lockfile Cargo.lock --crates serde@1.0.190
```
(`--crates-index` and `--crates-download` point at a different sparse index / download location, e.g. a crates.io
mirror.)

### Unpacking
Unpack the packed file that contains the rustup installations in the registry folder.
You can load the tar file through the UI at http://server-adress/manage-installations. Follow the instructions in the page.
The upload needs the server's shared token (where to find it is described under
[Security / Deployment](#security--deployment)). The page keeps it in memory only, so enter it again after leaving the page.
Another option is to load the tar file using the unpack command:
```bash
$ crates-registry unpack --packed-file /packed_file.tar --root-registry /path/to/registry/folder
```
Before anything is copied into the registry, every file in the pack is checked against its SHA-256: channel manifests
and `rustup-init` binaries against the `.sha256` file shipped next to them, and component tarballs against the hash
listed in the (verified) channel manifest. If any file is corrupt or truncated, has no checksum, a `.sha256` file's
artifact is missing, or a file listed in the pack's `mirror-*-history.toml` is in neither the pack nor the registry, the whole unpack is rejected with an error naming every bad file, and the registry and its
`mirror-*-history.toml` files stay untouched (`PUT /api/load-pack-file` returns `400` with the same message).
Re-copy the pack file and unpack it again. (`rustup/release-stable.toml` has no upstream checksum, so only the pack's
manifest covers it.)

`pack` also writes a manifest, `pack-manifest.json`, as the last entry of the pack. It lists the path and SHA-256 of every
other file, so a pack that was cut off while copying is recognized even if everything still in it is intact. A pack
without a manifest is rejected, as is one with files that are missing, changed or not listed. The manifest is not copied
into the registry. It detects corruption, not tampering: anyone who can modify a pack can also rewrite its manifest, so only
unpack packs from a source you trust.

Packs made by earlier releases have no manifest. To unpack one, pass `--allow-missing-manifest` to `unpack`, or to `serve`
for `PUT /api/load-pack-file` and the UI page. Make sure that the file was copied completely (e.g. compare `sha256sum` on
both sides), since missing files may then go unnoticed. Earlier releases can't unpack packs that have a manifest, so upgrade
the offline side first.

Files that failed or interrupted downloads leave in a pack (`*.part`, `*.notfound`, `*.badsha256`) are not copied into the
registry; `unpack` logs how many it skipped. Which files upstream didn't have (`*.notfound`) is recorded in
`<root>/.unpack-notfound.json`, so that later packs listing them aren't rejected as incomplete. Keep that file.

Crates in the pack are checked against the `cksum` of their index entry in the same pass, and a corrupt or missing
`.crate` rejects the whole pack the same way. They are then added to the registry like a publish: under the same
lock as publish/yank, `.crate` files first, then the index files, then a single git commit (rolled back if it
fails), so they are served over both the git and the sparse index right away. Versions the registry already has
with the same checksum are skipped, so re-unpacking a pack or unpacking over crates that are already there never
duplicates or overwrites a version. A version that exists with a *different* checksum, or a crate whose name only
differs in case or `-`/`_` from an existing one, rejects the whole pack. A pack that adds nothing new is rejected
with an "already exist" error.

**Size limits:** by default a pack may unpack to at most 2 GiB in total, and any single file in it to at most 512 MiB.
Sparse entries count at their expanded size. A pack over a limit is rejected as a whole and the registry stays
untouched. The default fits the latest stable and nightly toolchains for one platform (about 1 GiB for x86_64 Linux).
Packs with several toolchains for several platforms can be larger, and a toolchain for all platforms (`pack` without
`--platforms`) always is. Pass `--max-unpacked-size` (in bytes) for them, e.g. `4294967296` for 4 GiB.
`--max-unpacked-entry-size` is the limit for a single file and rarely needs raising. Both options (or the
environment variables `REGISTRY_MAX_UNPACKED_SIZE` and `REGISTRY_MAX_UNPACKED_ENTRY_SIZE`) also exist for `serve`, where they
apply to `PUT /api/load-pack-file` and the UI page. If a pack is over a limit, the server's response and the UI name the
option to raise. An upload to the server is also limited to 1 GiB; use the `unpack` command for larger pack files. The
server stores an upload in the registry folder (as `.pack-upload-*`) until it is unpacked, so that file system needs space
for both the pack file and its contents. Packs containing symbolic or hard links are rejected (`pack` never writes them).

**Unpacking into a live server:** the supported way to load a pack into a running server is `PUT
/api/load-pack-file` (or the UI page above), which goes through the server's own locks. Running the `unpack`
command on the same root as a live `serve` is also safe: both take cross-process file locks (`flock`) on
`<root>/.unpack.lock` and `<root>/index/.git/crates-registry-index.lock`, so a CLI unpack and the server's
publishes, yanks and pack loads never interleave. While the server holds a lock, `unpack` logs that it is
waiting for it and continues once it is released. Leave the (empty) lock files in place. The root must be on a
local filesystem with working `flock`; where locking is unsupported (some network filesystems) a warning is
logged and only writes within one process are serialized, so don't run `unpack` next to a live server there.

### Serving
The Crates Registry provides an HTTP server that can handle serving the crates and rustup installations fast and at scale.
serving example:
```bash
$ docker run -d --name crates-registry --stop-timeout 40 -e RUST_LOG=info -v /path/to/mirror-folder:/registry -p 80:8080 talroni/crates-registry:latest serve -b 0.0.0.0:8080 -s <server ip>:80 --root-registry /registry
```
(Modify /path/to/mirror-folder, the port and `<server ip>` as needed.) `-b`/`--binding-addr` is the address the
server listens on inside the container (default `0.0.0.0:5000`), so it must match the container side of `-p`.
`-s`/`--server-addr` is the `ip:port` clients use to reach the server (so its port is the host side of `-p`);
it is advertised to cargo unless `--public-url` is given (see [Public URL](#public-url-dns-name--reverse-proxy)).
Run `crates-registry serve --help` for all available options.

#### Docker Compose
`docker-compose.yml` has three services: `packing`, `unpacking` and `serving`. Set
`CRATES_REGISTRY_SERVER_ADDR` to the `ip:port` clients use (the port is the host side of
`ports:`, 80 by default) and start the server:
```bash
$ CRATES_REGISTRY_SERVER_ADDR=<server ip>:80 docker compose up -d serving
$ curl http://<server ip>/index/config.json   # answers once the server is up
```
`serving` runs `serve --root-registry /registry -b 0.0.0.0:8080 -s $CRATES_REGISTRY_SERVER_ADDR`
with the registry in the named volume `registry` and publishes container port 8080 as host
port 80. `packing` and `unpacking` use the host folder `/path/to/folder` (edit it, and chown it
to 10001:10001 as described below) for the pack file, e.g.
`docker compose run --rm unpacking`. Only `serving` needs `CRATES_REGISTRY_SERVER_ADDR`
(without it, it exits with `invalid value 'CRATES_REGISTRY_SERVER_ADDR-not-set'`); `packing`
and `unpacking` run without it. `CRATES_REGISTRY_IMAGE` selects another image, e.g. one
you built locally. CI runs this compose file as documented and checks that `serving` answers
on port 80 (see [Contributing / CI](#contributing--ci)).

#### Running in Docker (non-root)
The image runs `crates-registry` as the unprivileged user `registry` with the fixed
**UID 10001 / GID 10001** (`HOME=/home/registry`, where the git identity used for index
commits is configured). Because of that:

* **Port:** the examples listen on the unprivileged port `8080` inside the container
  (`-b 0.0.0.0:8080`) and publish it as host port 80 (`-p 80:8080`), so no `NET_BIND_SERVICE`
  capability is needed on any runtime (Kubernetes, podman, older Docker). The host side of
  `-p` can be any port. Pass `-b` explicitly: without it `serve` listens on its default
  `0.0.0.0:5000`.
* **Volumes:** the registry directory must be writable by UID 10001. `/registry` in the image
  is owned by it, so an empty *named* volume (`-v registry-data:/registry`; `docker-compose.yml`
  uses one called `registry`, which compose names `<project>_registry`, see `docker volume ls`)
  works out of the box. For a bind-mounted host folder, chown it first:
  `sudo chown -R 10001:10001 /path/to/mirror-folder` (the same applies to folders used by
  `pack`/`unpack`).
* **Upgrading from an image that ran as root:** existing registry folders/volumes are owned by
  root, and `serve` fails on startup with a permission/ownership error (e.g. from git or
  when writing `token.txt`). Fix the ownership
  once with `sudo chown -R 10001:10001 /path/to/mirror-folder` (for a named volume:
  `docker run --rm -u 0 -v registry-data:/registry --entrypoint chown talroni/crates-registry:latest -R 10001:10001 /registry`).
  Running the container as root again (`--user 0`) also works but is not recommended.
* **Other UIDs:** to match an existing host user instead, build with
  `docker build --build-arg REGISTRY_UID=<uid> --build-arg REGISTRY_GID=<gid> .`

#### Graceful shutdown
On SIGTERM (`docker stop`, Kubernetes pod termination) or SIGINT (Ctrl-C), `serve` stops
accepting new connections, closes idle ones and lets requests already in flight (e.g. a
publish or a pack-file upload) finish for up to `--shutdown-timeout` seconds (default 30),
then exits with status 0. This works for plain HTTP and TLS. The container's stop timeout
should be a bit longer than that, otherwise Docker sends SIGKILL first: use
`docker run --stop-timeout 40` / `docker stop -t 40`, `stop_grace_period: 40s` in compose
(as in `docker-compose.yml`), or `terminationGracePeriodSeconds` in Kubernetes. The image's
entrypoint already runs under [tini](https://github.com/krallin/tini) (exec form), which
forwards signals and reaps orphaned `git` helper processes, so `docker run --init` is not
needed.

#### Serving over HTTPS
By default the server serves plain HTTP. To terminate TLS directly (no
reverse proxy required), pass a PEM certificate and private key together:
```bash
$ crates-registry serve --root-registry /registry \
    --tls-cert /path/to/cert.pem --tls-key /path/to/key.pem
```
`--tls-cert` and `--tls-key` must be supplied together — passing only one
of them is a usage error. Omitting both keeps the previous plain-HTTP
behavior unchanged. The certificate file may contain a full chain; the key
may be PKCS#8, PKCS#1 (RSA) or SEC1 (EC) PEM. TLS 1.2 and 1.3 are offered,
with HTTP/2 and HTTP/1.1 negotiated via ALPN. An unreadable or invalid
certificate/key makes `serve` exit with an error at startup.

#### Public URL (DNS name / reverse proxy)
The server advertises its own URL to cargo in the index's `config.json`
(`dl`/`api`) and in the `/me` cargo config snippet. By default this is
derived from `--server-addr`: `https://<server-addr>` when `--tls-cert`/
`--tls-key` are given, `http://<server-addr>` otherwise. When clients reach
the registry under a DNS name or through a reverse proxy, set it explicitly:
```bash
$ crates-registry serve --root-registry /registry \
    --public-url https://crates.example.org
```
`--public-url` must be an `http`/`https` origin (`scheme://host[:port]`); a
path prefix (e.g. `https://host/registry`) is not supported, since all routes
are served at the root. Changing it (or the derived default) and restarting rewrites and
commits `config.json` automatically.

#### Git index limits
The git index (`/git/index`) is served by running one `git http-backend`
process per request. Since it needs no authentication, it is protected by
these limits:
```bash
$ crates-registry serve --root-registry /registry \
    --git-max-concurrent 16 --git-max-body-size 10485760 --git-timeout 600
```
- `--git-max-concurrent` (default 16, at least 1): maximum number of
  concurrent `git http-backend` processes. Further requests get
  `503 Service Unavailable` with a `Retry-After` header; git and cargo
  report the error and can simply be retried.
- `--git-max-concurrent-per-ip` (default: half of `--git-max-concurrent`,
  rounded up): the same for the processes of a single client address, so that
  one host can't take all of them. `0` disables it; see
  [Limits per client address](#limits-per-client-address).
- `--git-max-body-size` (bytes, default 10 MiB): maximum request body size.
  Larger requests get `413 Payload Too Large` and their process is killed.
  Request bodies are only fetch negotiations, which are small.
- `--git-timeout` (seconds, default 600, at least 1): time limit for a whole
  request, including streaming the response (e.g. a full clone of the index).
  A request exceeding it (such as a client that stops reading) is aborted and
  its processes killed. Receiving the request body and starting the response
  must also finish within 30 seconds (or `--git-timeout` if that is shorter),
  so a client that stalls mid-upload can't hold a slot for long.

The sparse index (`/index/`) does not spawn processes and is not affected.

Processes killed because of these limits are reaped, including descendants
of `git http-backend` that are reparented to the server when it runs as
PID 1 (or as a child subreaper). Still, run the server under an init process
when using containers: the provided image already runs it under
[tini](https://github.com/krallin/tini) (see [Graceful shutdown](#graceful-shutdown)),
which is registered as a child subreaper so adding `docker run --init` is
harmless; with another image, add `--init`.

#### Connection limits
These limits keep idle, dead or deliberately slow clients from piling up
connections until the server runs out of file descriptors, and a single host
from taking all connections:
```bash
$ crates-registry serve --root-registry /registry \
    --max-connections 512 --max-connections-per-ip 256 --http2-idle-timeout 60
```
- `--max-connections` (default 512, at least 1; also settable through the
  `REGISTRY_MAX_CONNECTIONS` environment variable): maximum number of
  concurrently open client connections, plain HTTP and TLS alike (a TLS
  connection counts from the start of its handshake). Connections beyond it
  are closed right away without a response (cargo reports a network error and
  retries it, see `net.retry`); they are accepted again once other
  connections close. Keep it well below the process' open-file limit
  (`ulimit -n`, often 1024), leaving room for the files and `git` processes
  the server uses itself.
- `--max-connections-per-ip` (default: half of `--max-connections`, rounded
  up; also `REGISTRY_MAX_CONNECTIONS_PER_IP`): the same for the connections of
  a single client address. `0` disables it; see
  [Limits per client address](#limits-per-client-address).
- `--http2-idle-timeout` (seconds, default 60, at least 30; also
  `REGISTRY_HTTP2_IDLE_TIMEOUT`): HTTP/2 connections without a request in
  progress for this long are closed with GOAWAY, also if the client answers
  PINGs. Clients reconnect for their next request. A request still waiting
  for its response is not cut off by this timeout, but a response whose client
  stops reading can be cut off (after about 120 seconds with the default),
  even if the client answers PINGs. This timeout is not a defense against
  hostile clients, which can evade it; the per-address limit on connections
  is. A client that doesn't complete the shutdown is disconnected at
  most another 60 seconds (or `--http2-idle-timeout` if that is longer) later.
- HTTP/2 connections are sent a keep-alive PING after 20 seconds without
  traffic from the client and closed if it is not acknowledged within
  another 20 seconds, so dead or silent peers don't hold a connection
  forever. Each HTTP/2 connection may carry at most 100 concurrent requests
  (streams), with request headers of up to 16 KiB.
- HTTP/1.1 clients must send a complete request head within 30 seconds,
  which also closes keep-alive connections that stay idle for 30 seconds
  between requests, and connections on which the client never sends anything.
  TLS handshakes must finish within 10 seconds.

#### Limits per client address
`--max-connections-per-ip` and `--git-max-concurrent-per-ip` count clients by
the address their connection comes from; IPv6 addresses count per /64 prefix,
since one host usually has a whole /64. `X-Forwarded-For` and similar headers
are not used.

**Upgrading:** clients behind one address now share a limit. With the default
global limits, all of them together could previously use 512 connections and
16 git processes; they now get 256 and 8. To keep the old behaviour, start the
server with `--max-connections-per-ip 0 --git-max-concurrent-per-ip 0`.

Raise or disable (`0`) both when many clients share one address: behind NAT,
behind a reverse proxy, or in a container whose published ports hide the
client's address (e.g. Docker Desktop or rootless Docker). An IPv6 network
using a single /64 also counts as one address. All of these clients together
otherwise only get half of the connections and git processes. Behind a reverse
proxy, limit clients in the proxy instead.

What the limits protect against, and what not:
- One host can't use up all connections or git processes by itself. Several
  hosts (or one host with addresses in several networks) still can.
- Within its share, a host can hold connections for a long time: request
  bodies sent slowly and responses read slowly have no time limit of their
  own, except for `/git/index` (`--git-timeout`).
- Request rate, bandwidth and CPU use are not limited.

For a server reachable from untrusted networks, use a firewall or a reverse
proxy that does this.

#### Publish limits
Publishing needs the token, but a broken client retrying in a loop must not be
able to exhaust the server's memory either:
- The server works on at most 16 publishes at a time and validates at most 4 of
  them at once. Further publishes, and those waiting more than 30 seconds for
  their validation to start, get `503 Service Unavailable` with a `Retry-After`
  header and a cargo-format error; nothing is written, so they can simply be
  retried. Validated publishes count towards the 16 until they are stored, so a
  long `unpack` into the same registry, which they wait for, can cause this too.
- The server holds at most 20 publish request bodies in memory, including those
  it is still receiving. Further ones are not read (beyond small network
  buffers); if none of the 20 is done within 10 seconds, they get the same `503`.
- A publish request must be received within 5 minutes, or it fails with
  `408 Request Timeout`.
- A publish request may be at most 20 MiB, and the crate's (normalized)
  `Cargo.toml` at most 512 KiB.

These limits are not configurable.

## Configuring your environment
Once you have a server set up and running, it's time to tell your rust components to use it.

### Setting environment variables
To ensure rustup knows where to look for the Rust components, we need to set some environment variables. Assuming the server is hosted at http://crates.registry/:
```bash
export RUSTUP_DIST_SERVER=http://crates.registry
export RUSTUP_UPDATE_ROOT=http://crates.registry/rustup
```
These need to be set whenever rustup is used, so these should be added to your .bashrc file (or equivalent).

### Rustup
To install `rustup` you can download the rustup-init file. The `rustup-init` file you want depends on your architecture. Assuming you're running desktop Linux on a 64-bit machine:
```bash
wget http://crates.registry/rustup/dist/x86_64-unknown-linux-gnu/rustup-init
chmod +x rustup-init
./rustup-init
```
This will let you install rustup the similarly following the steps from https://rustup.rs. This will also let you use rustup to keep your Rust installation updated in the future.

### Cargo
Cargo also needs to be configured to point to the mirror. This can be done by adding the following lines to ~/.cargo/config.toml (creating the file if it doesn't exist):
```toml
[source.my-mirror]
registry = "http://crates.registry/git/index"
[source.crates-io]
replace-with = "my-mirror"

# For publish crates.
[registries]
my-registry = { index = "sparse+https://crates.registry/index/" }

```
Cargo should now be pointing to the correct location to use the mirror.

Publishing and yanking need the server's shared token: run
`cargo login --registry my-registry` and paste `Bearer <token>` (where to find
the token is described under [Security / Deployment](#security--deployment)).
The `/me` page shows a ready-made config snippet that names the registry
`crates-registry` instead of `my-registry`; either name works as long as you use
the same one in `cargo login`, `cargo publish` and `cargo yank`.

#### Index protocols
The index is served over both of cargo's protocols, using the server's public URL
(`--public-url`, or derived from `--server-addr` by default):

* **Sparse** (recommended, Cargo 1.68+): `sparse+<public-url>/index/`, e.g.
  `sparse+https://crates.registry/index/`. Cargo fetches only `config.json` and the
  index files of the crates it needs, revalidating cached copies with `ETag` /
  `Last-Modified` (`304 Not Modified`), so it works well behind HTTP caches and over
  slow links.
* **Git**: `<public-url>/git/index`, e.g. `https://crates.registry/git/index`. Cargo
  clones and fetches the whole index repository.

Both serve the same index, and publishes and yanks are visible on both immediately.
The `/me` page shows ready-to-copy snippets for this server.

## Import crates to the registry.
Tow utilities to import new crates:
* [cargo-collect](https://gitlab.com/TalRoni/cargo-collect) - Collect crate and its dependencies recursively.
* [cargo-upload](https://gitlab.com/TalRoni/cargo-upload) - Upload crate files to the registry.

You can also publish crates using the `cargo publish` command.

### Yanking
A published version can be yanked (and un-yanked) with the standard cargo commands:
```bash
cargo yank my-crate --version 1.2.3 --registry my-registry
cargo yank my-crate --version 1.2.3 --undo --registry my-registry
```
These use the cargo Web API endpoints `DELETE /api/v1/crates/{name}/{version}/yank`
and `PUT /api/v1/crates/{name}/{version}/unyank`. Both require the shared bearer
token (like publishing) and return `{"ok": true}`. They flip the version's `yanked`
flag in the index and commit the change to the index git repository. Yanking an
already-yanked version (or un-yanking a non-yanked one) is a no-op that still
succeeds. An unknown crate or version gets a `404` with a cargo-format error body
(`{"errors":[{"detail":"..."}]}`). Yanked versions stay downloadable, so existing
lockfiles keep working, but cargo won't pick them for new resolutions.

### Searching
`cargo search` finds crates in the registry by name:
```bash
cargo search my-crate --registry my-registry
```
It uses the cargo Web API endpoint `GET /api/v1/crates?q=<query>&per_page=<n>`, which needs no token, like all index
reads. Matching ignores case and the difference between `-` and `_`, and several words must all occur in the name. An
empty query lists all crates; one over 256 bytes is rejected. `per_page` defaults to 10 and is capped at 100. The version shown is the highest one that
isn't yanked (or the highest yanked one if all are). Descriptions are not part of the index, so they are neither
searched nor shown.

The web UI searches the same way under "Search crates", but asks for a name if the query is empty. It shows up to the
first 100 matches and the total number, and a search can be shared by its URL (`http://<host>/#/search?q=my-crate`).

## Releasing / CD
Pushing a git tag matching `v*.*.*` (e.g. `v0.1.4`) triggers the `Docker Publish CD` GitHub Actions workflow (`.github/workflows/docker-publish.yml`), which first runs the `compose-smoke` check (see [Contributing / CI](#contributing--ci)) and, only if it passes, builds the Docker image and publishes it to Docker Hub as `talroni/crates-registry`, tagged with both the version (without the leading `v`) and `latest`. Afterwards it copies `docs/docker-hub.md` to the overview on the Docker Hub page; if that fails, the release still succeeds.

## Contributing / CI

Every push and pull request runs five CI jobs defined in
`.github/workflows/docker-image.yml`:
* `build-and-test` — builds the Docker image and runs `cargo test` inside it.
  This includes checks that `docs/docker-hub.md` fits Docker Hub's size limits, has
  working links and matches the commands, ports and flags documented here.
* `lint` — `cargo fmt --all -- --check` and
  `cargo clippy --all-targets --all-features -- -D warnings`. A PR with
  formatting drift or new clippy warnings will fail this job.
* `msrv` — `cargo check --locked --all-targets` with exactly the minimum Rust
  version declared as `rust-version` in `Cargo.toml`. If a dependency update
  needs a newer Rust, raise `rust-version` and the version under
  [Installation](#installation) together; the job also fails if they differ.
* `audit` — `cargo audit` against the dependency tree, failing on any
  advisory.
* `compose-smoke` — builds the final (runtime) stage of the image and starts
  the `serving` service of `docker-compose.yml` exactly as documented in
  [Docker Compose](#docker-compose), then checks that no container process
  runs as UID 0 (the server runs as UID 10001), that host port 80 answers
  `GET /index/config.json` with HTTP 200 and the configured address, and that
  `docker compose stop` makes it exit 0 within the `stop_grace_period`, and
  that `packing` and `unpacking` start without `CRATES_REGISTRY_SERVER_ADDR`
  set (`.github/workflows/compose-smoke.yml`). The release
  workflow runs the same check and does not push an image if it fails.

Run the `lint` and `audit` checks locally before opening a PR:
```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo audit
```

## Security / Deployment

**⚠️ This server has no authentication on most endpoints and must never be exposed directly to an untrusted network.**

Crates Registry uses a single shared bearer token, checked only on the
handful of endpoints that mutate the registry (currently
`PUT /api/v1/crates/new` for publishing,
`DELETE /api/v1/crates/{name}/{version}/yank` and
`PUT /api/v1/crates/{name}/{version}/unyank` for yanking, and
`PUT /api/load-pack-file` for loading a packed rust installation). Every other endpoint —
including index/crate reads, rustup downloads, the web UI, and the
`GET /me` onboarding page — has **no authentication at all**.

`GET /me` shows the cargo registry config snippet and `cargo login`
instructions, but deliberately does **not** display the token. Read it
on the server host from the token file (`<root_registry>/token.txt` by
default, or the path given to `serve --token-file`) or from the
`REGISTRY_TOKEN` environment variable if the server was started with it,
and share it with your users over a trusted channel. Clients log in with
`cargo login --registry crates-registry` and paste `Bearer <token>`.

There is no concept of per-user accounts, token revocation, rate
limiting, or audit logging. Anyone who can reach the server over the
network can browse/download every crate and rustup artifact, and
anyone who obtains the shared token can publish crates or overwrite the
registry's contents via the pack-loading endpoint.

Because of this, **you must run this server behind a VPN or other
network-level access control** (e.g. a private network, SSH tunnel,
or a reverse proxy that itself enforces authentication/IP
allow-listing). Treat reachability of the server the same way you'd
treat SSH access to the machine hosting it — do not place it directly
on the public internet or any network shared with untrusted parties.

## License
Licensed under the terms of the GNU GENERAL PUBLIC LICENSE Version 3 and the Apache License (Version 2.0)
