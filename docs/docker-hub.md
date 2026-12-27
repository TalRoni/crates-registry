# Crates Registry

A registry server for Rust crates and rustup toolchains in offline networks. It serves and accepts
published crates, serves rustup installations, and comes with commands to pack toolchains and
crates.io crates on an online machine and unpack them on the offline side.

Source, full documentation and issues: [github.com/TalRoni/crates-registry](https://github.com/TalRoni/crates-registry)

**Tags:** `latest` is updated by every release; each release also has its own version tag. Images are built for
`linux/amd64`.

## Start the server

The container runs as the unprivileged user 10001:10001, so a host folder must belong to it:

```bash
sudo chown -R 10001:10001 /path/to/mirror-folder
docker run -d --name crates-registry --stop-timeout 40 -e RUST_LOG=info -v /path/to/mirror-folder:/registry -p 80:8080 talroni/crates-registry:latest serve -b 0.0.0.0:8080 -s <server ip>:80 --root-registry /registry
```

Replace `/path/to/mirror-folder` and `<server ip>`, then check that it answers:

```bash
curl http://<server ip>/index/config.json
```

* `-b` is the address the server listens on inside the container. Its port must match the container side of
  `-p`. Without `-b` the server listens on `0.0.0.0:5000`.
* `-s` is the `ip:port` clients use to reach the server, so its port is the host side of `-p`.
* `--public-url` sets the advertised URL instead, for a DNS name or a reverse proxy.
* `--tls-cert` and `--tls-key` make the server speak HTTPS itself.

An empty named volume (`-v registry-data:/registry`) needs no `chown`. Folders written by an older image that ran as
root do: see [Running in Docker](https://github.com/TalRoni/crates-registry#running-in-docker-non-root).

## Docker Compose

With [docker-compose.yml](https://github.com/TalRoni/crates-registry/blob/main/docker-compose.yml) in the current folder:

```bash
CRATES_REGISTRY_SERVER_ADDR=<server ip>:80 docker compose up -d serving
```

## Fill the registry

Pack a toolchain on a machine with internet access (`/path/to/folder` must also belong to 10001:10001):

```bash
docker run --rm -v /path/to/folder:/folder talroni/crates-registry:latest pack --rust-versions 1.68.0 --platforms x86_64-unknown-linux-gnu --pack-file /folder/packed_file.tar
```

Move the file to the offline side and unpack it into the registry folder:

```bash
docker run --rm -v /path/to/folder:/folder -v /path/to/mirror-folder:/registry talroni/crates-registry:latest unpack --packed-file /folder/packed_file.tar --root-registry /registry
```

With Docker Compose, edit `/path/to/folder` in the file and unpack with `docker compose run --rm unpacking` instead,
because the registry is in a named volume there.

`--crates-lockfile` also packs the crates.io crates a project needs: see
[Packing crates](https://github.com/TalRoni/crates-registry#packing-crates). To point cargo and rustup at the server, see
[Configuring your environment](https://github.com/TalRoni/crates-registry#configuring-your-environment).

## Security

Only publishing, yanking and loading pack files need the shared token. Everything else, including all downloads, has
**no authentication**. Never expose the server directly to an untrusted network: see
[Security / Deployment](https://github.com/TalRoni/crates-registry#security--deployment).
