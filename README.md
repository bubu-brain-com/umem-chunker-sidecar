# umem-chunker-sidecar

**Choose the size of the passage a search can return.**

This HTTP adapter accepts a whole message, splits it at whitespace and sends focused chunks to a memory kernel. An editor or agent can select a tier for each message. Use passthrough when content must retain its whitespace. If a client already splits notes, point that client directly at the kernel.

## Try the preview

Install stable Rust and Cargo. Choose a new tenant, run a compatible kernel and set SIDECAR_KERNEL_TOKEN privately if required. In a terminal at the repository root, start the adapter.

```sh
cargo build --release --locked
SIDECAR_TENANT=demo SIDECAR_KERNEL_URL=http://127.0.0.1:18791 \
  SIDECAR_CHUNK_TIERS=tiny:120,small:300,large:1200 \
  SIDECAR_CHUNK_DEFAULT_TIER=small ./target/release/umem-chunker-sidecar
```

In another terminal, preview a message without writing it.

```sh
curl -fsS http://127.0.0.1:28793/chunk/preview \
  -H 'Content-Type: application/json' \
  -d '{"sessionId":"demo","content":"The cobalt launch is on Tuesday.","sourceId":"launch-r1","idempotencyKey":"launch-r1","chunkTier":"tiny"}'
```

Inspect `previews[0].chunks`. To persist it, send the same body to `POST /message`. Supply a stable session, source ID and idempotency key. A revision needs new source and idempotency values. The response includes the write plan and acknowledgements.

## Contract

- `POST /chunk/preview` accepts a single object or a nonempty `messages` array inside an object. `POST /message/batch` expects the latter. An invalid plan returns 400 before any kernel write. A downstream failure can leave partial writes. Inspect receipts before retrying.
- `chunkChars` (80–4000) takes precedence over a named `chunkTier`. Otherwise the configured default applies. A long word stays intact and a short tail can merge into the previous chunk. The size is a target.
- `chunkTier: "off"` or `passthrough: true` preserves nonblank content and supported kernel fields. Do not combine bypass with `chunkChars`. Extra JSON properties are dropped.
- Supplied source IDs and idempotency keys gain `:c0`, `:c1` and subsequent suffixes in chunked mode. Supply both for reliable retries. The adapter does not invent missing keys. Timestamps are copied across chunks or generated in UTC.
- `GET /health` describes the service. `GET /stats` includes available kernel statistics. The kernel must accept `X-Tenant-ID`, optional `X-UMEM-Internal-Token`, `POST /session/start`, `POST /message`, `POST /message/batch`, `GET /health` and `GET /stats`. Failed upstream writes surface as 502.

## Configuration

| Variable | Default | Meaning |
|---|---|---|
| `SIDECAR_TENANT` | `required` | Dedicated tenant |
| `SIDECAR_KERNEL_URL` | `http://127.0.0.1:18791` | Kernel URL |
| `SIDECAR_KERNEL_TOKEN` | `optional` | Internal HTTP token |
| `SIDECAR_LISTEN` | `127.0.0.1:28793` | Local bind address |
| `SIDECAR_CHUNK_TIERS` | `implicit default` | Comma-separated name:size pairs |
| `SIDECAR_CHUNK_DEFAULT_TIER` | `first tier` | Name from the configured tiers |
| `SIDECAR_CHUNK_CHARS` | `300` | Implicit tier size, 80–4000 |
| `SIDECAR_MIN_CHUNK` | `40` | Tail threshold, 1–1000 |

## Linux user service

Use a trusted single-user host. Keep HTTP listeners private. From the crate directory, place the release executable in `~/.local/bin/` and the [unit](systemd/umem-chunker-sidecar.service) in `~/.config/systemd/user/`. Copy the [environment template](systemd/.env.example) to `~/.config/umem-chunker-sidecar.env`, set permissions to 0600 and supply the required values. Then run `systemctl --user daemon-reload` and `systemctl --user enable --now umem-chunker-sidecar.service`.

## Tests

Run these commands in the crate directory. The last line requires a compatible disposable kernel executable with initialization, timeline, stats and full verification support. The test starts its own processes on loopback with temporary storage.

```sh
cargo test --locked
cargo build --release --locked
KERNEL_BIN=/path/to/test-kernel python3 scripts/e2e.py
```

See [contributing](CONTRIBUTING.md), [security](SECURITY.md) and [release notes](CHANGELOG.md).

## License

[MIT](LICENSE). See [dependency notices](THIRD_PARTY_NOTICES.md) for the locked dependencies. The external memory kernel is distributed separately.
