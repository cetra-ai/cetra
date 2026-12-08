# Cell-encoded API keys

**Status:** Implemented (D199, [`cell-encoded-api-keys-plan.md`](cell-encoded-api-keys-plan.md)).

> **Implementation note:** Compared to the original proposal below, the server derives `<cell>` automatically when `entitlements.control_plane = true` and `public_url` has origin `https://<cell>.cetra.sh` (no `cloud.cell_id` config section), embeds `<cell>` in `pat-cetra-<cell>-…` personal access tokens as well as `sk`/`pk`, adds cell resolution to the Rust `cetra` CLI (`login`, `agents setup`, `query`, `traces`, `projects`) and `@cetra-ai/cli` (`init`, `query`), and omits `CETRA_BASE_URL` in web UI SDK snippets and `node-cli init` `.env` files on Cloud cells.

## Problem

On cetra Cloud, organizations live on regional or dedicated cells (`https://eu1.cetra.sh`, `https://us1.cetra.sh`, etc., D170). Because project API keys are currently opaque (`sk-cetra-<random>`, `pk-cetra-<random>`), clients cannot tell which cell owns a key without also being given `CETRA_BASE_URL`:

- **SDKs (`cetra-sdk`, `@cetra-ai/sdk`, `@cetra-ai/sdk/browser`)** default `CETRA_BASE_URL` to `http://localhost:8080`, so every Cloud user configuring the SDK manually (or in CI/Docker/edge runtimes) must set both `CETRA_API_KEY` and `CETRA_BASE_URL`.
- Reading `~/.config/cetra/credentials.toml` from application SDKs is **not** an option: it creates a "works on my laptop, silently falls back to `localhost:8080` in prod" trap, risks leaking local dev keys to a logged-in prod server, and breaks filesystem-free edge runtimes (Cloudflare Workers, Vercel Edge).
- HTTP `307`/`308` redirects from `app.cetra.sh` do **not** work reliably for OTLP: standard HTTP clients strip `Authorization` across origins, many OTLP exporters do not follow POST redirects, and gRPC has no HTTP redirect.

## Proposed design

Embed a Cloud cell identifier directly in keys minted on Cloud cells, while keeping self-hosted keys unchanged:

- **Cloud secret key:** `sk-cetra-<cell>-<secret>` (e.g. `sk-cetra-eu1-…`, `sk-cetra-us1-…`)
- **Cloud public key (browser feedback):** `pk-cetra-<cell>-<secret>` (e.g. `pk-cetra-eu1-…`)
- **Self-hosted keys:** remain plain `sk-cetra-<secret>` and `pk-cetra-<secret>` (no cell segment).

### Client-side resolution (zero proxy, strict data residency)

When `base_url` / `CETRA_BASE_URL` / `--url` is **not** explicitly set:

1. Parse the key prefix. If it carries a valid Cloud cell label (`[a-z0-9]+`, e.g. `eu1`, `us1`), resolve the base URL locally to `https://<cell>.cetra.sh`.
2. Otherwise (self-hosted key without a cell label), fall back to `http://localhost:8080` (SDKs) or saved credentials / error (`cetra agents setup`).
3. An explicit `base_url` / `CETRA_BASE_URL` / `--url` always overrides key-derived resolution (for local proxies, staging, or custom domains).

### Benefits

- **Single env var for Cloud SDKs:** setting only `CETRA_API_KEY` works identically on laptops, containers, CI, Lambda, and Cloudflare Workers / Vercel Edge.
- **Zero proxy hop & strict EU residency:** spans and media go straight from the client to `https://eu1.cetra.sh` with no central proxy latency, bandwidth cost, or cross-region transit; works for OTLP/HTTP and OTLP/gRPC alike.
- **Stateless edge proxy becomes trivial later:** if we ever also want raw third-party OTLP exporters to use a single `https://ingest.cetra.sh` endpoint without knowing their region, an edge proxy can route on the key's cell prefix in O(1) with no KV/database lookup.

## Components to touch when implementing

1. **Server config & key minting (`crates/server`):** optional cell slug config (e.g. `cloud.cell_id` / `CETRA_CLOUD__CELL_ID`, set by the control plane on Cloud cells only, unset on self-hosted) included when generating `sk-cetra-` and `pk-cetra-` keys; update key-format validation in `crates/server` and `crates/cli`.
2. **Python SDK (`sdks/python`):** resolve `https://<cell>.cetra.sh` from `api_key` in `_config.py` when `base_url` / `CETRA_BASE_URL` is unset.
3. **TypeScript & browser SDKs (`sdks/typescript`):** resolve `https://<cell>.cetra.sh` from `apiKey` in `config.ts` and from `publicKey` in `browser.ts` when `baseUrl` / `CETRA_BASE_URL` is unset.
4. **Rust CLI (`crates/cli`):** let `cetra agents setup` also infer the Cloud cell URL from `CETRA_INGEST_KEY` when `--url`, `CETRA_URL`, and `credentials.toml` are absent.
5. **Cell migration note:** if an org ever migrates between cells, existing keys must either be rotated or handled via a temporary per-cell alias/redirect during the cutover window.
6. **Docs & specs (`docs/spec/08-auth.md`, `docs/spec/10-sdk.md`, `website/`):** simplify Cloud Quickstart and SDK setup snippets to require only `CETRA_API_KEY`.
