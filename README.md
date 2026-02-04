# proxyregistry

A **Docker Registry HTTP API V2** proxy with a pull-through cache. It sits between Docker clients and an upstream registry (e.g. Docker Hub), caches manifests and blobs on disk, and serves them on cache hit to reduce latency and upstream traffic.

## Features

- **Registry V2 API**: Implements version check, manifest GET/HEAD, blob GET/HEAD, and proxy for tags/list and catalog.
- **Filesystem cache**: Manifests and blobs are stored under a configurable directory and served on subsequent requests.
- **Upstream proxy**: Cache misses are fetched from the upstream registry; redirects (e.g. Docker Hub CDN) are followed and then cached.
- **Configurable**: Upstream URL, cache directory, and listen address via CLI.

## Build

```bash
cargo build --release
```

## Usage

```bash
# Default: upstream Docker Hub, cache in ./registry-cache, listen on 0.0.0.0:5000
./target/release/proxyregistry

# Custom upstream and port
./target/release/proxyregistry --upstream https://registry-1.docker.io --listen 0.0.0.0:8080

# Custom cache directory
./target/release/proxyregistry --cache-dir /var/cache/registry
```

### Options

| Option        | Default                     | Description                    |
|---------------|-----------------------------|--------------------------------|
| `--upstream`  | `https://registry-1.docker.io` | Upstream registry base URL  |
| `--cache-dir` | `./registry-cache`           | Directory for cached blobs and manifests |
| `--listen`    | `0.0.0.0:5000`               | Bind address and port         |

### Use as Docker pull proxy

The proxy serves **HTTP only**. Docker expects HTTPS for registries, so you must mark this registry as **insecure** (allow HTTP):

**Linux** – edit `/etc/docker/daemon.json`:

```json
{
  "insecure-registries": ["localhost:5000", "0.0.0.0:5000", "127.0.0.1:5000"]
}
```

**Docker Desktop (Mac/Windows)** – Settings → Docker Engine → add the same `insecure-registries` array, then Apply & Restart.

Restart Docker after changing the config (`sudo systemctl restart docker` on Linux).

**If you see "context deadline exceeded" or timeout:** On Docker Desktop, the daemon runs inside a VM. If the proxy runs **on your host** (not in a container), use `host.docker.internal:5000` instead of `localhost:5000` so the daemon can reach your machine. Add it to `insecure-registries`:
```json
"insecure-registries": ["localhost:5000", "host.docker.internal:5000"]
```
Then pull: `docker pull host.docker.internal:5000/library/alpine:latest`

**Correct pull syntax:** Do **not** put `/v2/` in the image name. Docker adds that when talking to the registry. Use:

- **Docker Hub** (default upstream): `host.docker.internal:5000/library/alpine:latest`
- **GHCR** (e.g. `--upstream https://ghcr.io`): `host.docker.internal:5000/owner/repo:tag` — do **not** use `library/` (that’s Docker Hub only).  
  Example: `host.docker.internal:5000/tansu-io/tansu:main` (not `.../library/tansu-io/tansu:main`).

Then pull via the proxy (use the same host:port you added to `insecure-registries`):

```bash
# Docker Hub (default upstream)
docker pull localhost:5000/library/alpine:latest

# GHCR (when run with --upstream https://ghcr.io)
docker pull host.docker.internal:5000/tansu-io/tansu:main
```

**Why Docker asks for docker.io when upstream is ghcr.io:** Docker chooses the registry from the **exact image reference** you pass to `docker pull`. If that reference has **no registry host**, Docker assumes **Docker Hub** (index.docker.io). So you **must** put the proxy host in the image. Wrong: `docker pull tansu-io/tansu:main` (Docker uses Docker Hub). Correct: `docker pull host.docker.internal:5000/tansu-io/tansu:main` (Docker uses the proxy). The proxy never tells Docker to use docker.io.

- Use the **proxy** host in the image (e.g. `host.docker.internal:5000/...`).
- For **private** images, log in to the proxy: `docker login host.docker.internal:5000` (GHCR username + PAT). The proxy forwards `Authorization` to the upstream.

**"docker-credential-osxkeychain": executable file not found:** On macOS, Docker uses the Keychain credential helper; if it’s not in `PATH`, you get this error. Two options:

1. **Put the helper in PATH** (Docker Desktop usually installs it in `/usr/local/bin`):
   ```bash
   export PATH="/usr/local/bin:$PATH"
   docker pull host.docker.internal:5000/tansu-io/tansu:main
   ```
2. **Skip the helper for the proxy:** Edit `~/.docker/config.json` and add (merge with existing `credHelpers` if present):
   ```json
   "credHelpers": {
     "host.docker.internal:5000": ""
   }
   ```
   Then Docker won’t call the keychain for this host. For **public** images no login is needed; for **private** images you can add auth for this host under `auths`.

**Verify the proxy** before using Docker (optional):
```bash
curl -v http://localhost:5000/v2/
# Expect: HTTP/1.1 200 OK and header Docker-Distribution-Api-Version: registry/2.0
```

The proxy will fetch from Docker Hub on first pull and serve from cache afterward.

## Logging

Set `RUST_LOG` to control log level (e.g. `debug`, `info`).

```bash
RUST_LOG=debug ./target/release/proxyregistry
```

## License

MIT
