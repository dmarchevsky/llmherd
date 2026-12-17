# Deployment

[← Back to README](../README.md)

llmherd is a single static binary. Run it from the Docker image, as a systemd service, or straight from a terminal. It does not need Ollama on the same machine — it only needs to reach your backends over HTTP.

## Install from source

Requires [Rust](https://rustup.rs/) (the toolchain is pinned in `rust-toolchain.toml`).

```bash
cargo install --git https://github.com/dmarchevsky/llmherd
# or
git clone https://github.com/dmarchevsky/llmherd.git && cd llmherd && cargo install --path .
```

Then run it against your backends:

```bash
llmherd --backend-urls http://localhost:11434,http://gpu-box:11434
# or with a config file
llmherd -c /etc/llmherd/appconf.yaml
```

## Docker

Release images are published to GHCR as
[`ghcr.io/dmarchevsky/llmherd`](https://github.com/dmarchevsky/llmherd/pkgs/container/llmherd)
(tags: `latest`, `<version>`, `<major>.<minor>`, pushed automatically on every release tag).
Releases before the rename were published as `ghcr.io/dmarchevsky/ollamamq`, which receives no
new tags — see [Upgrading from ollamaMQ](#upgrading-from-ollamamq). The older Docker Hub image
(`dmarchevsky/ollamamq`) stopped receiving builds at `0.9.1`.

### Docker Compose

The included [`docker-compose.yml`](../docker-compose.yml) keeps everything in one host folder, with relative paths only:

```
llmherd/
├── docker-compose.yml
├── config/   → /config   appconf.yaml, .env, tenants.yaml, models.yaml
└── logs/     → /logs     llmherd-requests.jsonl* (request log; appconf.yaml sets request_log_path: ../logs/llmherd-requests.jsonl)
```

1. Copy `docker-compose.yml` into an empty folder (or run it in this checkout).
2. Create `config/appconf.yaml` and `config/.env` (`LLMHERD_UI_PASSWORD=…`). Set `request_log_path: ../logs/llmherd-requests.jsonl` in `appconf.yaml` so the conversation log lands in `logs/`.
3. Run `docker compose up -d`, then open `http://<host>:8081/ui` (the compose file maps host port **8081** to the proxy's 11435; change `ports:` to taste).

Upgrading is `docker compose pull && docker compose up -d`. To run your own build instead of the published image, replace `image:` with a `build:` section whose `context` is a checkout of this repository.

**Backends on the Docker host:** use `http://host.docker.internal:<port>` in `appconf.yaml`. On Linux, the server must listen on `0.0.0.0` (for Ollama: `OLLAMA_HOST=0.0.0.0`), and the firewall must let the Docker bridge reach that port.

**Moving to another server:** stop the service and copy the folder. The files in `config/` are written by the container as root with mode 600, so copy them with `sudo` (or `docker run --rm -v "$PWD":/s alpine tar …`).

**Where store files go:** relative paths for `tenants_file`, `models_file`, and `request_log_path` are resolved from the folder that holds `appconf.yaml`, so by default they sit next to it. A conversation log whose configured path cannot be opened also lands in the `appconf.yaml` folder (see [Request logging](request-log.md)).

Older setups also had a `settings.json` (the web UI's overlay) and an `admin.json` (the password changed in the UI). At startup their values are merged into `appconf.yaml` once and both files retire to `.bak`.

Earlier versions kept the store files (and the request log) in the working directory. If such a file exists there and not next to `appconf.yaml`, it keeps being used, and the startup log says so. To switch, move it next to `appconf.yaml`.

### Dockerfile

The Dockerfile uses a multi-stage build:

- **Build stage**: Uses `rust:1.97-alpine` (pinned) to compile the release binary
- **Runtime stage**: Uses `alpine:3.20` with only `ca-certificates` for a minimal footprint (~10MB)

### Docker CLI

```bash
docker run -d --name llmherd -p 11435:11435 --restart unless-stopped \
  -v "$PWD/config:/config" \
  -e LLMHERD_UI_PASSWORD=change-me \
  --entrypoint /app/llmherd \
  ghcr.io/dmarchevsky/llmherd:latest -c /config/appconf.yaml --host 0.0.0.0
```

Without a config file, the image entrypoint builds the command line from environment variables instead (`BACKEND_URLS`, `PORT`, `HOST`, `TIMEOUT` — see [Configuration](configuration.md#environment-variables)):

```bash
docker run -d --name llmherd -p 11435:11435 \
  -e BACKEND_URLS=http://host.docker.internal:11434 \
  --add-host host.docker.internal:host-gateway \
  ghcr.io/dmarchevsky/llmherd:latest
```

To listen on another port, set `PORT` (or `settings.port`) and map it: `-p 8080:8080 -e PORT=8080`.

## Running as a systemd service

To run `llmherd` as a background service with full log visibility in the journal:

1. Copy the provided service file to your system's unit directory:

   ```bash
   sudo cp llmherd.service /etc/systemd/system/
   ```

2. Edit the file and set the correct `ExecStart` path to your installed binary (e.g. `~/.cargo/bin/llmherd`) and your backend URLs:

   ```ini
   ExecStart=/usr/local/bin/llmherd --port 11435 --backend-urls http://localhost:11434
   ```

   > **Note:** If you installed `llmherd` with `cargo install`, the binary is at `~/.cargo/bin/llmherd`, **not** `/usr/local/bin/llmherd`. Point `ExecStart` at the real path, or create a symlink so the default path works:
   >
   > ```bash
   > # Find the real path
   > which llmherd
   >
   > # Option A: edit ExecStart to use the real path
   > # Option B: symlink it to the expected location
   > sudo ln -s "$HOME/.cargo/bin/llmherd" /usr/local/bin/llmherd
   > ```

3. Reload systemd, then enable and start the service:

   ```bash
   sudo systemctl daemon-reload
   sudo systemctl enable --now llmherd
   ```

4. Follow the logs in real time via the journal:

   ```bash
   journalctl -u llmherd -f
   ```

   Or show the most recent 100 lines:

   ```bash
   journalctl -u llmherd -n 100
   ```

Because logs default to `debug` on stderr, **all** dispatcher events (backend health, request routing, errors) are captured in the journal — no separate log file needed.

## Logging

`llmherd` uses [`tracing`](https://docs.rs/tracing). Logs go to **stderr** at a default level of `debug`, so you see everything — backend health checks, per-request routing, backend detection, and errors. That makes the systemd journal, the Docker log, or a piped file the only log you need; there is no separate log file.

Override the level at any time with the standard `RUST_LOG` environment variable:

```bash
# Quieter console (info + errors only)
RUST_LOG=info llmherd

# Everything, including per-request dispatcher detail
RUST_LOG=debug llmherd
```

## Upgrading from ollamaMQ

llmherd was called **ollamaMQ** up to `0.34`. Most of an existing install carries over without changes. These are the steps:

| What | Before | Now | Do you need to act? |
| --- | --- | --- | --- |
| Docker image | `ghcr.io/dmarchevsky/ollamamq` | `ghcr.io/dmarchevsky/llmherd` | **Yes.** Change `image:`; the old name gets no new tags |
| Binary / entrypoint | `/app/ollamaMQ`, `ollamaMQ` | `/app/llmherd`, `llmherd` | **Yes**, if your compose file or unit names it (`entrypoint:`, `ExecStart=`) |
| Prometheus metrics | `ollamamq_*` | `llmherd_*` | **Yes.** Find-and-replace `ollamamq_` → `llmherd_` in dashboards, recording rules and alerts |
| Environment variables | `OLLAMA_MQ_*` | `LLMHERD_*` | Recommended. The old names still work and log a deprecation warning |
| systemd unit | `ollamamq.service` | `llmherd.service` | Optional. Rename it with `systemctl disable --now ollamamq`, install the new unit, then `systemctl enable --now llmherd` |
| Activity journal, usage ledger | `ollamamq-activity.jsonl`, `ollamamq-usage.json` | `llmherd-activity.jsonl`, `llmherd-usage.json` | No. They are renamed in place on first start |
| Request log | `ollamamq-requests.jsonl` | `llmherd-requests.jsonl` | No. Conversations live in `sessions/`, which is unchanged. A `request_log_path` that names the old file keeps working, and an old shared chain stays readable |
| Web UI header | `X-OllamaMQ-UI` | `X-Llmherd-UI` | No. Both are accepted, so open tabs keep working. Scripts that send it should switch |

A typical compose upgrade:

```bash
sed -i -e 's#ghcr.io/dmarchevsky/ollamamq#ghcr.io/dmarchevsky/llmherd#' \
       -e 's#/app/ollamaMQ#/app/llmherd#' docker-compose.yml
sed -i 's/^OLLAMA_MQ_/LLMHERD_/' config/.env
docker compose pull && docker compose up -d
```

If you rename the compose service or `container_name` as well, run `docker compose up -d --remove-orphans` so the old container is removed.
