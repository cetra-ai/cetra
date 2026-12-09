# Release 0.1.0 fixes (track RL)

Status: plan, 2026-12-08. Decisions answered by the user on 2026-12-08 (below).

**Amended 2026-12-09 (user, after the code review):** the OTLP body bound of D-RL-1 is no longer a 30 s total deadline answered `400`. An OTLP body, HTTP or gRPC, fails after 30 s without a byte or 5 minutes in all, answered `408` with `Connection: close` (gRPC `DEADLINE_EXCEEDED`), and gRPC's 30 s `Server::timeout` is removed. D-RL-1 in `docs/mvp-decisions.md` and spec 02 are the source of truth; P3's text below is the original plan.

## Summary

A six-part review before the first stable release, 0.1.0, found the product sound (end-to-end smoke test passed, security review 0 critical and 0 high) and listed must-fix items and about 50 minors across docs, security hardening, repository hygiene and the release process. This plan triages every finding, then fixes what is worth fixing in seven phases: decisions, specs and release docs (P1); release pipeline and packaging (P2); HTTP read timeouts (P3); SQL view memory (P4); smaller server hardening (P5); website and README docs (P6); repository hygiene and community files (P7). It also records the user's decision to freeze the storage format at 0.1.0. It is one PR; tagging and publishing stay with the user.

The plan has seven phases, more than the usual three to six, because the findings are independent small fixes across unrelated areas; no phase builds on another's code.

**Prerequisites:** `main` at or after `66a4ef8`. No other track's work.

**Read first:**
- `AGENTS.md` (rules, commands, § User documentation for P6).
- `docs/spec/03-storage.md` § 12 (format versions), `docs/spec/02-ingestion.md` § Limits, `docs/spec/09-api.md` (media row, `POST /sql`), `docs/spec/12-operations.md` § Upgrades.
- `docs/mvp-decisions.md`: D143, D144, D185, D-R-12, D-CF-9, D-N-5, D-N-6, D-J-15.
- `docs/plans/n-packaging/README.md` § Versions and § Releasing.
- The files named in each phase's **Edit** list.

## What it is, and what it is not

When it is done:
- The storage format is declared final at 0.1.0 in the decisions and spec 03, and one release checklist says how to cut 0.1.0.
- Every HTTP listener drops a client that sends no complete request headers within 620 s (idle keep-alive connections included), and an OTLP/HTTP body that does not arrive in 30 s is refused and frees its ingest budget.
- The `dataset_items` and `experiment_items` SQL views are charged to the query's memory pool.
- API answers are `no-store` and `nosniff`; risky media types download instead of opening; invitations are capped per org; an untrusted `X-Forwarded-For` is warned about; debug bundles redact the setup token.
- The website and docs are accurate about the heartbeat, memory, Compose downloads, upgrades and OTLP header encoding.
- The repository has CONTRIBUTING, CODE_OF_CONDUCT and SECURITY files, and no personal paths or internal host names outside `AGENTS.md` and test data.

Out of scope (the user's, or later work):
- Tagging, publishing, registry settings, deploys, GitHub release edits, re-running the PyPI job (listed in [User's manual steps](#users-manual-steps)).
- Storage soak, `just lazyfs` and model reruns on the release candidate, and PR #300.
- Format-changing experiment plans that exist only outside the repository: they ship after 0.1.0 only as a `FORMAT_VERSION` bump (D-CF-10).
- The privacy policy, which is served by the control plane, not this repository.
- Publishing `cetra-format` to crates.io (CF M2d-3).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D185, D-R-12 | From the first public release tag, a format change needs a version bump, a reader for the previous format and golden directories |
| D-CF-9 | Wire `v1` was to freeze at the end of CF M2; amended by D-CF-10 |
| D-CF-10 (new, P1) | The wire written by 0.1.0 is `v1`, final (user, 2026-12-08) |
| D-N-6 | Stable tags publish a non-draft release; amended by D-N-40 |
| D-N-40 (new, P1) | Every release starts as a draft; a stable one is published by hand once PyPI and npm are green; `verify` needs a green CI run; Compose files are downloaded from the tag (user, 2026-12-08) |
| D-RL-1 (new) | 620 s header read timeout on every HTTP listener (idle keep-alive included); OTLP body timeouts (amended 2026-12-09: 30 s idle, 5 min total, 408); HTTP/1.1 only |
| D-RL-2 (new) | SQL view rows are charged to the query memory pool |
| D-RL-3 (new) | API answers carry `Cache-Control: no-store` (unless set) and `nosniff` |
| D-RL-4 (new) | Media is `inline` only for image (not SVG), audio, video and PDF |
| D-RL-5 (new) | Invitations per org: a burst of 100, refilled over 24 h |
| D-RL-6 (new) | Contributions: inbound = outbound per directory, with a DCO sign-off (user, 2026-12-08) |
| D-RL-7 (new) | The 72 h soak does not gate 0.1.0 (user, 2026-12-08) |
| D-RL-8 (new) | Warn once when `X-Forwarded-For` arrives and `trusted_proxies` is empty |
| D143, D144 | Account lockout and the logged setup token are by design |

**The user's answers (2026-12-08):**
- Freeze the storage format at 0.1.0 (D-CF-10).
- `sebastiencs` is the user's company: the licensor in `LICENSE`, `NOTICE` and package licence files is correct; that finding is dropped.
- Compose files: the docs download them with `curl` from the tag (D-N-40).
- `AGENTS.md` keeps its competitor-checkout path as it is.
- The 72 h soak is not a release gate (D-RL-7).
- Contributions: inbound = outbound per directory, with a DCO sign-off (D-RL-6).

Choices made by this plan, not asked (the user may veto at review): the invitation cap of 100 per 24 h (D-RL-5); the Python classifier `Development Status :: 4 - Beta`; the code of conduct is a short original text, not the Contributor Covenant.

## Versions

| Dependency | Version | Where | Why |
|---|---|---|---|
| `hyper` | 1.12.0 (already in `Cargo.lock`, via axum) | root `[workspace.dependencies]`, `crates/server` | `http1::Builder` with a timer and `header_read_timeout` (P3) |
| `hyper-util` | 0.1.21 (already in `Cargo.lock`, via axum) | root `[workspace.dependencies]`, `crates/server` | `TokioIo`, `TokioTimer`, `GracefulShutdown`, `TowerToHyperService` (P3) |

No new crate enters the graph: both are already locked at these versions. The implementer reports the versions written.

## Triage of every finding

Legend: **fix** (phase), **won't fix** (reason), **user** (a manual step for the user). Reports: smoke, hygiene (H), release (R), completeness (C), docs (D), security (S). Every finding was checked against the code; corrections are noted.

### Smoke test

| # | Finding | Verdict |
|---|---|---|
| 1 | `POST /api/auth/setup` needs `Origin` | **fix** P6: one sentence in deploy.mdx's bootstrap section (scripts use `CETRA_INIT_*`). The check is D141, by design. |
| 2 | Setup token logged at warn, can reach the debug bundle | **fix** P5: the bundle scrubber redacts `/setup?token=`. The log line itself is D144. |
| 3 | JSON logs off a TTY hide the setup URL | **fix** P6: quickstart shows `docker logs cetra 2>&1 \| grep setup`. |
| 4 | `projects list` role `admin` vs `owner` | **won't fix**: not a mismatch; org owners and admins are project `admin` (`auth/roles.rs`), and the CLI prints the API's value. |
| 5 | `cetra login --url` prints a `public_url` device URL | **won't fix**: by design; the cookie and `Origin` must match `public_url`. |
| 6 | `--project <ORG>/<PROJECT>` | no finding. |
| 7 | 401 on a cookie for the wrong host is generic | **won't fix**: the server cannot tell a wrong host from a missing cookie. |

### Hygiene

| # | Finding | Verdict |
|---|---|---|
| M1 | No CONTRIBUTING / CODE_OF_CONDUCT; README points at AGENTS.md | **fix** P7 (files), P6 (README link). |
| M2 | Home paths, session-note paths, host names, a private IP in tracked files | **fix** P7 (scrub). Exceptions: `AGENTS.md` (user), `tools/capture/src/scrub.rs` (test data of the capture scrubber). |
| M3 | LZ4 port lacks BSD-2 text | **partly wrong**: both `lz4.rs` headers carry the full text. Residual gap: binaries. **fix** P2 (`THIRD-PARTY-NOTICES.md` gets the BSD-2 notice). |
| M4 | Licensor is a handle | **dropped** (user: `sebastiencs` is the company). |
| m1 | No SECURITY.md | **fix** P7. |
| m2 | `.claude/` not in `.gitignore` | **fix** P7: ignore `.claude/settings.local.json` and `.claude/worktrees/`. `.cursor/` is not ignored: D58 keeps `.cursor/rules` (open item in `mvp-decisions.md`). |
| m3 | OpenAPI text names `cetra-control` | **fix** P5 (doc comments; `openapi.json` regenerated at the plan-end checks). |
| m4 | HN quotes in `docs/website/evidence/`; README benchmark date | Quotes: **won't fix** (short, attributed, linked public comments in internal research). Date: **fix** P6. |
| m5 | Old name Statam in public docs | **fix** user-visible spots: P6 (`how-cetra-works.mdx`, `architecture.svg`), P7 (a note in `docs/benchmarks/`). Code identifiers and `docs/research/statam/`: **won't fix** (historical, not user-visible). |
| m6 | `cetra-format` crates.io metadata, no publish job | **won't fix** here: publishing is CF M2d-3 (D-CF-10); not published at 0.1.0. |
| m7 | README omits Apache-2.0 for `crates/format` | **fix** P6. |
| m8 | `cetra-cli` licence metadata says MIT | **fix** P2 (`MIT AND Elastic-2.0`, like `cetra-server`). |
| m9 | Python classifier Alpha | **fix** P2 (`4 - Beta`). Versions are set by `just release-prep` (user). |
| m10 | Author email in commits | **won't fix** (no action needed). |
| m11 | `.env.example` "no `latest`" comment; spike files | Comment: **fix** P2. Spike files (third-party JSON and lockfiles under `docs/plans/in-integrations/spikes/`): **won't fix** (spike inputs, not shipped; the projects' licences allow redistribution). |
| §3 | Helm chart has no licence annotation | **fix** P2. |

### Release pipeline

| # | Finding | Verdict |
|---|---|---|
| B1 | Format freeze not recorded | **fix** P1 (D-CF-10, spec 03). |
| M1 | Stable release goes public before the SDK jobs | **fix** P2 (every release a draft), P1 (D-N-40, checklist). |
| M2 | No rc → 0.1.0 compatibility statement | **fix** P1 (CHANGELOG upgrade note: rc directories are not covered by the promise, back up first). An rc.5 → 0.1.0 upgrade run is a **user** step (optional). Correction: no format change across rcs is recorded; it is unproven either way. |
| M3 | `[Unreleased]` is not a 0.1.0 changelog | **fix** P1 (summary paragraph and upgrade notes). |
| M4 | Spec 03 § 12 says to run `golden-dir` after `release-prep` | **fix** P1 (spec 03, checklist). |
| 1 | `verify` does not require green CI | **fix** P2. Nightly red: **fix** P2 (links job). |
| 2 | CHANGELOG links 404 | **fix** P1. |
| 3 | `latest` in docs vs `.env.example` comment | **fix** P2 (comment). `latest` exists after the 0.1.0 tag. |
| 4 | rc.2 is "Latest" | **user**: mark it pre-release or delete it. |
| 5 | `install.sh` has no retries | **fix** P2. |
| 6 | No OCI labels | **fix** P2. |
| 7 | Helm `resources: {}`, Compose not hardened | **fix** P2. |
| 8 | PyPI rc.5 missing; classifier | Re-run: **user**. Classifier: P2. |
| 9 | npm `latest` is the placeholder | **user** (after 0.1.0: remove dist-tag `placeholder`). |
| 10 | macOS tarball unsigned | **fix** P6 (one line on Gatekeeper quarantine); signing: **won't fix** for 0.1.0 (`install.sh` is unaffected). |
| 11 | No golden dirs yet | no finding (consistent). |
| 12 | `cetra-format` not on crates.io | **won't fix** here (CF M2d-3). |

### Completeness

| # | Finding | Verdict |
|---|---|---|
| M1 | Hardening evidence predates the shipping engine | **user**: rerun model/LazyFS/soak at will; the 72 h soak is not a gate (D-RL-7). |
| M2 | M7-8 (`max_raw` at >524k chunks) | **already fixed**: multi-frame EdgeTable, with a 640k-chunk format test (`crates/format/src/payload/pack.rs`) and a compaction test (`compaction::job::tests::a_day_close_merges_l1_packs_over_524k_chunks`). P1 records it in the R row. |
| M3 | Format still `v1-draft` | = R B1, **fix** P1. |
| 1–4 | Stale roadmap rows (R, FR, CF; no D199/D200/#368/benchmarks) | **fix** P1. |
| 5 | Stale plan headers | **fix** P1. Correction: `d-meta-auth` is already current; `a1-storage`, `a2-query`, `a2-fixes` still say "Nothing is implemented". |
| 6 | SAML/SCIM interop never run on live tenants | **user**. |
| 7 | Nightly `links` fails on a demo mock link | **fix** P2 (`--exclude-path website/dist/demo`). |
| 8 | Advisories red 12-04..12-07 | already fixed (#391). |
| 9 | #303 has no triage | **user** (comment and close once the nightly is green). Correction: it has seven bot comments. |
| 10 | Old PRs #122, #170 | **user** (close or rebase). |
| 11 | `MIN_MEMORY_SMALL` vs a 2 GiB floor | covered by D M3 (docs say about 4.5 GiB). |
| 12, 13 | `#[ignore]`s; review closure tables | **won't fix** (harmless; reviews are historical). |

### Docs

| # | Finding | Verdict |
|---|---|---|
| G1–G3 | `latest`, npm, `install.sh` work only after 0.1.0 is published | **user** (release-day checks in the checklist). |
| M1 | FAQ says no phone-home | **fix** P6. Privacy policy (outside the repository): **user**. |
| M2 | Upgrade page 404 | **fix** P1 (links), P6 (operate.mdx "read the upgrade notes" step, Docker and Helm lines). |
| M3 | "2–4 GiB small-machine mode" | **fix** P6 (about 4.5 GiB). |
| M4 | RAM not on first-hour pages | **fix** P6 (quickstart, deploy), P2 (Helm values comment). |
| M5 | Compose guide has no download step | **fix** P6 (curl from the tag), P2 (`release-prep` rewrites the version). |
| M6 | Sample password too short | **fix** P2. |
| 1 | `llmobs-control` comments | **fix** P6. |
| 2 | Nightly links | = C 7. |
| 3 | Quickstart length; platform limits | Length: **won't fix** (a rewrite). Platforms: **fix** P6 (quickstart, README). |
| 4 | "80+" vs "130+" integrations | **fix** P6 ("140+": 141 pages). |
| 5 | Raw space in `Authorization=Bearer ` | **fix** P6 (every `OTEL_EXPORTER_OTLP_*HEADERS` value), P1 (specs). Scope is larger than reported (about 40 files, the UI snippet). `crates/cli/src/agents/oh_my_pi.rs` keeps its plain space: D-IN-29 item 6 verified only that form for Oh My Pi's dotenv reader. |
| 6 | Privacy policy vs paid plans | **user** (policy is outside the repository). |
| 7 | "Half the industry usage rate" | **user** (marketing claim). |
| 8 | No Docker backup recipe | **fix** P6. |
| 9 | README `docker run` binds every interface | **fix** P6 (README, `site.ts`). |
| 10 | Privacy policy omits the heartbeat | **user** (policy outside the repository). |

### Security

| # | Finding | Verdict |
|---|---|---|
| M1 | No header or body read timeouts | **fix** P3 (D-RL-1). |
| M2 | SQL views outside the memory pool | **fix** P4 (D-RL-2). Matching the view on the parsed plan: **won't fix** (with the pool charge, a false match costs one bounded read). A per-user `/sql` rate limit: **won't fix** (admission and coordinator slots bound concurrency; the caller is an authenticated member or `read` key). |
| L1 | Any media type served `inline` | **fix** P5 (D-RL-4). |
| L2 | Anyone can lock an account's password login | **won't fix**: D143 by design; OIDC and reset still work. |
| L3 | Empty `trusted_proxies` behind a proxy makes per-IP limits global | **fix** P5 (D-RL-8 warning), P6 (deploy docs). |
| L4 | No `no-store` / `nosniff` on API answers | **fix** P5 (D-RL-3). |
| L5 | Setup token logged | **won't fix**: D144; the bundle redaction is smoke 2. |
| L6 | No per-org invitation cap | **fix** P5 (D-RL-5). |

## Phases and dependencies

```
P1 docs/decisions ──┐
P2 pipeline ────────┤
P3 HTTP timeouts ───┤
P4 SQL view memory ─┼──> plan-end checks ──> fix phase (if needed) ──> code review ──> PR
P5 server hardening ┤
P6 website/README ──┤
P1 merged ──> P7 hygiene ┘
```

- P1–P6 run in parallel, each in its own worktree cut from the plan's commit. Their **Edit** lists do not overlap.
- P7 starts after P1 is merged, because its scrub touches `docs/plans/**`, which P1 edits.
- Generated files belong to the plan-end step, not to a phase: `crates/server/openapi.json` and `web/src/api/schema.gen.ts` (`just openapi`), `skills/cetra/references/` and the site's generated pages (`just docs-gen`), `Cargo.lock`.

**Rule for every phase (load on the machine):** no phase runs `cargo build`, `cargo test`, `cargo clippy`, `just check`, vitest or a web build. Write the code and the tests, commit with the plan's subject, and report. The coordinator runs the full checks once when every phase is merged.

---

## P1 — Decisions, specs, roadmap and release docs

**Goal:** record the freeze and this plan's decisions, align the specs with P2–P5, write the release checklist and the 0.1.0 changelog, and bring the roadmap and plan headers up to date.

**Edit:**
- `docs/mvp-decisions.md`
- `docs/spec/02-ingestion.md`, `docs/spec/03-storage.md`, `docs/spec/05-query.md`, `docs/spec/08-auth.md`, `docs/spec/09-api.md`, `docs/spec/10-sdk.md`, `docs/spec/12-operations.md`
- `docs/roadmap.md`
- `docs/plans/n-packaging/README.md`
- `docs/plans/cetra-format/00-design.md`
- `docs/plans/ao-agent-setup/00-design.md`, `docs/plans/ic-issue-clustering/00-design.md`, `docs/plans/sa-saml/README.md`, `docs/plans/a1-storage/00-design.md`, `docs/plans/a2-query/README.md`, `docs/plans/a2-fixes/README.md`
- `CHANGELOG.md`

**Steps:**

1. `docs/mvp-decisions.md`, track CF section: insert this row after D-CF-9 (the last row of the CF table):

   ```
   | D-CF-10 | Wire `v1` frozen at 0.1.0 | **The user, 2026-12-08: the `.cetra`/`.ctpk` wire written by 0.1.0 is `v1`, final. The 0.1.0 tag freezes it, not the end of CF M2. Amends D-CF-9.** The first public release of D185 and D-R-12 is 0.1.0; release-candidate tags are not covered. From 0.1.0 on, the format follows spec 03 § 12: a change to the `.cetra`/`.ctpk` wire bumps the wire version (`cetra_format::FORMAT_VERSION`, `crates/format/src/format.rs`) and the data directory's `FORMAT_VERSION` (`crates/storage/src/format.rs`) to 2 and keeps a reader for `v1`, with golden tests; what § 12 does not call a format change (a new nullable column) needs no bump. CF M2d-3 keeps the golden conformance vectors and the crates.io publish of `cetra-format`, which is not published at 0.1.0. A format-changing experiment not merged before the tag ships later as a version bump. |
   ```

   Then append ` **Amended by D-CF-10:** the 0.1.0 tag froze \`v1\`.` to the end of the D-CF-9 row's decision cell (about line 1226).

2. Track N section: insert after D-N-39 (the last D-N row):

   ```
   | D-N-40 | Releases start as drafts | **The 0.1.0 release review (2026-12-08): `release.yml` creates every release as a draft, a stable one too, and the maintainer publishes it (`gh release edit vX.Y.Z --draft=false --latest`) once the `pypi` and `npm` jobs are green. `verify` refuses a tag whose commit has no successful `ci.yml` push run. The Compose guide downloads `deploy/compose/` from `raw.githubusercontent.com` at the release tag (user, 2026-12-08); `just release-prep` rewrites the guide's `VERSION=` line for a stable version. Amends D-N-6.** A PyPI or npm version can never be reused, so a public release whose SDK job failed would point at packages that do not exist. `releases/latest`, which `install.sh` follows, ignores drafts until the release is published. The GHCR packages are public. |
   ```

   Then append ` **Amended by D-N-40:** every release starts as a draft; the GHCR packages are public.` to the end of the D-N-6 row's decision cell (about line 668).

3. Add a new section before `## Open` (after the last track section, `## Track FR — First run`):

   ```
   ## Track RL — Release 0.1.0

   Decisions of the pre-0.1.0 release review fixes (`docs/plans/release-0-1-0-fixes.md`), numbered `D-RL-<n>`.

   | # | Topic | Decision |
   |---|---|---|
   | D-RL-1 | HTTP read timeouts | **Every HTTP listener (main, OTLP/HTTP, metrics) closes a connection that sends no complete request headers within 620 s, idle keep-alive connections included (hyper's `header_read_timeout`, served by `crate::listen::serve_http` in place of `axum::serve`). An OTLP/HTTP body must be read within 30 s of the handler starting to read it (`OTLP_BODY_TIMEOUT`); a late one is `400 bad_request` "the request body did not arrive in time", and its in-flight reservation is released with the request. The listeners speak HTTP/1.1 only: cleartext HTTP/2 (prior knowledge), which `axum::serve` accepted through tonic's hyper-util features, is no longer served on the main and OTLP/HTTP ports.** The OTLP body was read with no time bound after its `Content-Length` was reserved, so about 26 stalled requests with one ingest key held the default 256 MiB budget and every project got 503; the 30 s body deadline closes that, and matches the gRPC request timeout (D-G-29). hyper restarts the header timer whenever a connection goes idle, so the header timeout is also the idle keep-alive timeout: 620 s stays above the upstream idle timeouts of common proxies and load balancers (nginx and AWS ALB 60 s, Traefik 90 s, Caddy 120 s, Google Cloud 600 s), which would otherwise reuse a connection the server is closing and answer 502; it still frees dead and slow-header clients, which `axum::serve` never did. Constants, not config keys: no operator asked to tune them. A whole-request timeout on the API would cut SSE streams and long exports, so other API bodies keep only the header timeout. |
   | D-RL-2 | SQL view memory | **The rows of the `dataset_items` and `experiment_items` views are charged to the query's memory pool while they are read from `meta.db` (a `Reservation` on the query's `ScopedPool`), and the built view keeps its charge until the query, or its export stream, ends. A view that does not fit is `422 query_too_large`.** The charge counts the view's text and row structs while reading, then the built batches; for a moment both are in memory, so the real peak can be about twice the charge. The views loaded up to 1,000,000 rows and 256 MiB per request without charging the query's admitted pool, so parallel requests held far more memory than the pool allowed. The substring match that decides to build a view stays (D-J-15): a false match now costs a bounded, charged read. |
   | D-RL-3 | API cache and sniffing headers | **Every answer to a path under `/api/`, `/v1/`, `/mcp`, `/scim/v2/`, and `/healthz` and `/readyz`, carries `X-Content-Type-Options: nosniff` and `Cache-Control: no-store`, unless the route set its own value.** Setup, key and PAT creation answers hold secrets; an intermediary that ignores missing validators could cache them. Media keeps its `private, max-age=31536000, immutable`. |
   | D-RL-4 | Inline media types | **`GET /media/{sha256}` answers `Content-Disposition: inline` only for `image/*` other than `image/svg+xml`, `audio/*`, `video/*` and `application/pdf`; every other type is `attachment`.** A trace author can declare any MIME type, so `text/html` opened inline from the app's origin made a sandboxed phishing page possible. `<img>`, `<audio>` and `<video>` previews ignore the header. |
   | D-RL-5 | Invitation cap | **An org can create at most 100 invitations per 24 hours: a token bucket of 100 refilled over 24 h, in memory (`Limits::invites`), checked right after the email is parsed and before the role, seat and duplicate checks, so every attempt counts; over it, `429 rate_limited` with `Retry-After`.** Org creation is open to every user, and invitations send mail from the instance's SMTP; alerts already have a daily cap (D-K-19). The cap is per org, so a user who creates many orgs multiplies it; sign-up is `invite_only` by default, and a per-user cap can follow if abuse shows up. |
   | D-RL-6 | Contribution licence | **The user, 2026-12-08: a contribution is licensed under the licence of the files it changes (inbound = outbound: MIT by default, Elastic-2.0 and Apache-2.0 in the directories `LICENSE` lists), and every commit of a contributed pull request carries a `Signed-off-by` line (Developer Certificate of Origin 1.1). No CLA.** The maintainer's own commits are not contributions and need no sign-off. Written in `CONTRIBUTING.md`. |
   | D-RL-7 | Soak and the release | **The user, 2026-12-08: the 72 h storage soak on dedicated hardware does not gate 0.1.0.** It stays open on track R. |
   | D-RL-8 | Untrusted forwarding header | **When `trusted_proxies` is empty and a request whose route extracts the client address (`ClientIp`: sign-in, sign-up, resets, device codes and the other rate-limited forms) carries `X-Forwarded-For`, `cetra serve` logs one warning per process telling the operator to set `trusted_proxies`. The header is still ignored (D142).** Behind a reverse proxy with an empty list, every client has the proxy's address, so the per-IP limits (sign-up, reset, device codes) become global. The warning names no address. |
   ```

4. Spec 03 (`docs/spec/03-storage.md`):
   - In the line that starts `Data files use Cetra's native columnar format` (about line 140), replace `pre-freeze wire format \`v1-draft\` (\`FORMAT_VERSION = 1\`)` with `wire format \`v1\`, frozen at 0.1.0 (\`FORMAT_VERSION = 1\`)`, and in the same parenthesis replace `D-CF-9)` with `D-CF-9, D-CF-10)`.
   - In the `Physical types & encodings` table row (about line 145), replace `Full canonical \`v1-draft\` Arrow` with `Full canonical \`v1\` Arrow`.
   - § 12, replace the sentence `` `FORMAT_VERSION` remains `1` pre-release after the `cetra-format` cut-over (D-ST-4). `` with `` `FORMAT_VERSION` is `1` at 0.1.0, the first stable release, and the `cetra-format` wire is `v1` from then on (D-ST-4, D-CF-10). ``
   - § 12 "At a release", replace the two bullets `- \`just release-prep X.Y.Z\`, then \`just golden-dir X.Y.Z\` …` and `- Commit both with \`Release X.Y.Z\`.` with:

     ```
     - `just release-prep X.Y.Z` writes `fixtures/storage/golden/X.Y.Z/` and `fixtures/server/golden/X.Y.Z/` with that build (it runs `just golden-dir X.Y.Z`) and appends `X.Y.Z` to `RELEASES`. Do not run `just golden-dir` again: it refuses an existing directory.
     - Commit the version bump and both directories with `Release X.Y.Z`. The full procedure is `docs/plans/n-packaging/README.md` § Releasing.
     ```
   - Grep the whole file for `v1-draft` and `pre-freeze`: none must remain.

5. Spec 02 (`docs/spec/02-ingestion.md`):
   - Rename the heading `### Limits (configurable)` (about line 22) to `### Limits`.
   - In the limits table (the rows with `ingest.max_request_bytes` and `ingest.max_inflight_bytes`), add after the `max_inflight_bytes` row:

     ```
     | Time to send a request's headers, idle keep-alive time included, on every HTTP listener (not configurable, D-RL-1) | 620 s | connection closed |
     | Time to read an OTLP/HTTP request body, from the start of the read (not configurable, D-RL-1) | 30 s | 400 `bad_request` "the request body did not arrive in time"; the reservation is released |
     ```
   - At the end of the paragraph that ends `…a stream that stalls is cut then, and its reservation goes with it.` (the gRPC paragraph), add: ` OTLP/HTTP has the same bound: its body must arrive within 30 s. Every HTTP listener speaks HTTP/1.1 and drops a connection that sends no complete request headers within 620 s, idle keep-alive time included (D-RL-1).`
   - Line 14 (an `OTEL_EXPORTER_OTLP_HEADERS` example): `Authorization=Bearer ` followed by a space becomes `Authorization=Bearer%20`.

6. Spec 05 (`docs/spec/05-query.md`): in the views table, the `dataset_items` row's last cell and the `experiment_items` row's last cell each get the sentence ` Rows are charged to the query's memory pool as they are read, and the view keeps its charge until the query or its export ends; a view that does not fit is 422 \`query_too_large\` (D-RL-2).`

7. Spec 08 (`docs/spec/08-auth.md`):
   - After the paragraph that starts `An invite token admits its own email only (D147).`, add the paragraph: `An org creates at most 100 invitations per 24 hours (a token bucket in memory; over it, 429 \`rate_limited\` with \`Retry-After\`, D-RL-5).`
   - At the end of the `trusted_proxies` paragraph (it starts `` `trusted_proxies` is a list of CIDRs``), add: ` When the list is empty and a request whose route resolves the client address carries \`X-Forwarded-For\`, the server logs one warning per process that the header is ignored and the per-IP limits see the proxy's address (D-RL-8).`

8. Spec 09 (`docs/spec/09-api.md`):
   - The `GET /media/{sha256}` row: replace `` `Content-Disposition: inline` `` with `` `Content-Disposition: inline` for `image/*` (except `image/svg+xml`), `audio/*`, `video/*` and `application/pdf`, `attachment` for any other type (D-RL-4) ``.
   - In `## Conventions` (a bullet list near the top), add a bullet after the `Rate limit headers` bullet: `- Every answer under \`/api/\`, \`/v1/\`, \`/mcp\`, \`/scim/v2/\`, and \`/healthz\` and \`/readyz\`, carries \`X-Content-Type-Options: nosniff\` and, unless the route sets its own, \`Cache-Control: no-store\` (D-RL-3).`

9. Spec 10 (`docs/spec/10-sdk.md`), line 393: `Authorization=Bearer ` followed by a space becomes `Authorization=Bearer%20`.

10. Spec 12 (`docs/spec/12-operations.md`):
    - Line 94, replace the sentence `Until the first public release, releases are draft pre-releases and the GHCR packages are private (D-N-5, D-N-6).` with `Every release is created as a draft: a pre-release stays a draft pre-release, and a stable release is published by hand once its PyPI and npm jobs are green (D-N-40). The GHCR packages are public.`
    - Line 183: replace the path `website/src/content/docs/docs/self-hosting/upgrade.md` with `website/src/content/docs/docs/self-hosting/operate.mdx` (§ Upgrading), and replace `start with \`### Upgrade notes\`` with `carry \`### Upgrade notes\` before the other sections`.
    - In the **Debug bundle** paragraph (it starts `**Debug bundle (track TL M3, D-TL-6):**`), after the sentence that says the log lines go through the scrubber (or at the end of the paragraph if none says so), add: ` The scrubber also redacts the setup token of a \`/setup?token=\` URL (D144 logs it once).`
    - In § Packaging, append to the `docker-compose` row's description: ` The \`cetra\` service runs with a read-only root file system (a tmpfs at \`/tmp\`), no capabilities and \`no-new-privileges\`, like the chart.` Append to the `Docker image` row: ` Release images carry OCI labels (title, description, source, version, revision, licences).` Append to the Helm chart row (about line 92): ` The pod runs as uid/gid 65532 with a read-only root file system (an \`emptyDir\` at \`/tmp\` for SQLite's temporary files) and no capabilities.`
    - In the security checklist, at the bullet about the Content-Security-Policy, add a sentence: ` API answers carry \`nosniff\` and \`Cache-Control: no-store\` (D-RL-3).`

11. `docs/plans/n-packaging/README.md`:
    - § Versions, replace the bullet `- Until the real name is chosen (D46), nothing is public.` and its four sub-bullets (about lines 207–212, ending `(when X > 0) and \`latest\`.`) with:

      ```
      - Every release is created as a **draft** (D-N-40): a pre-release (`0.1.0-rc.1`) stays a draft pre-release with only its exact image tag; a stable release adds the image tags `X.Y`, `X` (X > 0) and `latest`, and is published by hand once the SDK jobs are green. The GHCR packages are public.
      ```
    - § Releasing: keep "One-time setup" items 1–4 and the "Dry run" section as history, but replace item 4 under Dry run (`On GitHub → Packages, make sure … **private**…`) with `4. The GHCR packages are public since the rename.`, and replace the paragraph `**First public release (after D46's rename):** …` and its next line (`Make the two GHCR packages public, then publish. That release is not a draft.`) with the checklist below.

      ```
      ### Release checklist (stable versions, from 0.1.0)

      Before the tag:
      1. `main` is green: the last `ci.yml` run on `main` passed, and the nightly workflow's last run passed or failed only for a known reason.
      2. `just deny` passes (the release workflow refuses to publish otherwise, D196).
      3. On a branch from `origin/main`: `just release-prep X.Y.Z`. It sets every version, turns `## [Unreleased]` into `## [X.Y.Z] - <date>`, rewrites the Compose guide's `VERSION=` line, and writes the golden data directory `fixtures/storage/golden/X.Y.Z/` and the golden server backup `fixtures/server/golden/X.Y.Z/` with this build (`just golden-dir`, a few minutes of `cargo test`). Do not run `just golden-dir` yourself.
      4. Review the diff: versions, the changelog section (it becomes the GitHub release body), both golden directories, and the last line of `fixtures/storage/golden/RELEASES`.
      5. Commit `Release X.Y.Z`, open a PR, wait for CI, merge.

      Tag and publish:
      6. When the `ci.yml` run of the merge commit on `main` has passed: `git fetch origin && git tag -a vX.Y.Z -m 'cetra X.Y.Z' origin/main && git push origin vX.Y.Z`.
      7. The release workflow's `verify` job refuses the tag unless `ci.yml` passed on that commit. Approve the `release` environment; the workflow builds, smoke-tests and creates a **draft** release with the archives, SBOMs, `SHA256SUMS`, the chart and `install.sh`, and pushes the image tags `X.Y.Z`, `X.Y`, `X` (X > 0), `latest` and `sha-<commit>`.
      8. Approve the `pypi` and `npm` environments. If a job fails, re-run that job: a PyPI or npm version can never be reused.
      9. When `pypi` and `npm` are green, publish the draft: `gh release edit vX.Y.Z --draft=false --latest`.

      After publishing:
      10. Check: `curl -fsSL https://cetra.sh/install.sh | sh` on a clean machine installs X.Y.Z; `docker pull ghcr.io/cetra-ai/cetra:latest` is X.Y.Z; `helm pull oci://ghcr.io/cetra-ai/charts/cetra --version X.Y.Z`; `npm view @cetra-ai/sdk dist-tags.latest` and `npm view @cetra-ai/cli dist-tags.latest` are X.Y.Z; `pip install cetra-sdk==X.Y.Z`.
      11. Once only (0.1.0): remove the npm dist-tag `placeholder` from `@cetra-ai/sdk` and `@cetra-ai/cli` (`npm dist-tag rm <pkg> placeholder`), and mark the hand-published `v0.1.0-rc.2` as a pre-release (`gh release edit v0.1.0-rc.2 --prerelease --latest=false`) or delete it.
      12. The docs site deploys itself from `main` (`docs-deploy.yml`) when the Release commit merges, and the Compose guide then names the new tag: push the tag right after the merge's CI passes (step 6), so the guide's download links resolve.

      Not a gate (D-RL-7): the 72 h storage soak. Optional before the tag: open a data directory written by the last release candidate with the candidate build (see the 0.1.0 upgrade note).
      ```
    - § Open items, the **Upgrade testing** bullet: append ` The 0.1.0 upgrade note says release-candidate directories are not covered (D-CF-10); from 0.1.0 on, the golden directories prove that each release opens the previous ones.`

12. `docs/plans/cetra-format/00-design.md`: at the D-CF-9 row of its decisions table (about line 160), append to the decision cell: ` **Amended by D-CF-10:** the 0.1.0 tag froze \`v1\`.` In the Milestone 2d-3 section (search `2d-3`), add a first line: `**Amended by D-CF-10 (2026-12-08):** \`v1\` is frozen by the 0.1.0 tag. This milestone keeps the golden conformance vectors and the crates.io publish; it changes no wire byte, and any change it needs is a \`FORMAT_VERSION\` bump with a reader for \`v1\`.`

13. Plan headers:
    - `docs/plans/ao-agent-setup/00-design.md` line 1: replace it with `Status: implemented, M1–M5 (see \`docs/roadmap.md\`, row AO).`
    - `docs/plans/ic-issue-clustering/00-design.md` line 1: replace it with `Status: implemented, M1–M5 (see \`docs/roadmap.md\`, row IC).`
    - `docs/plans/sa-saml/README.md` line 5: replace it with `**Status:** implemented, M1–M4 (plans \`01\`–\`04\` in this directory). Interop by hand with Okta and Keycloak is still open (\`docs/roadmap.md\`, row SA).`
    - `docs/plans/a1-storage/00-design.md` line 5, `docs/plans/a2-query/README.md` line 13, `docs/plans/a2-fixes/README.md` line 12: in each, replace the sentence that says nothing is implemented with `Implemented (see \`docs/roadmap.md\`).` Check first that the roadmap rows A1 and A2 say Done or Implemented; if one does not, stop and report.

14. `docs/roadmap.md`:
    - Row R, Status cell: append ` M7-8 (a day close over more than about 524k pack chunks) is fixed by the multi-frame EdgeTable, with a format test at 640k chunks and a compaction test (`compaction::job::tests::a_day_close_merges_l1_packs_over_524k_chunks`). The 72 h soak does not gate 0.1.0 (D-RL-7).` Add `D-RL-7` to its Decisions cell.
    - Row CF, Status cell: replace it with `**\`v1\` frozen at 0.1.0** (D-CF-10). Design finalized; M1a, M1b-1, M1b-2 and M2a to M2d-2 implemented (the \`arrow\` feature, the Sans-I/O and async drivers, \`object_store\` I/O). Left: M2d-3 (golden conformance vectors, crates.io publish), then M3–M8.` Decisions cell: `D-CF-1`–`D-CF-10`. Plan cell: after the M1 links, add `[M2a plan](plans/cetra-format/02a-m2-wasm-open-reader-refactor.md)`, `[M2b plan](plans/cetra-format/02b-m2-pack-machines-and-wave-steppers.md)`, `[M2b-b plan](plans/cetra-format/02b-b-m2-search-eval-plan-finish-splits.md)`, `[M2b-c plan](plans/cetra-format/02b-c-m2-search-cr01-wave-steppers.md)`, `[M2c-1 plan](plans/cetra-format/02c-1-m2-staged-take-scan-machines.md)`, `[M2c-1 addendum](plans/cetra-format/02c-1-2b-state5-addendum.md)`, `[M2c-2 plan](plans/cetra-format/02c-2-m2-async-and-object-store-drivers.md)`, `[M2d-1 plan](plans/cetra-format/02d-1-m2-arrow-schema-ipc-and-converters.md)`, `[M2d-2 plan](plans/cetra-format/02d-2-m2-arrow-readers-writer-and-heuristics.md)` (check each file exists; drop a link whose file does not).
    - Row FR, Status cell: replace `**M4** (the first-trace moment) in review` with `**M4** (the first-trace moment) merged (#360)`; if the cell starts with a state word in bold that is not Done, change it to `**Done.**`.
    - Row AO, Status cell: replace the leading `**Design** approved;` with `**Implemented.** Design approved;`.
    - Row SA, Status cell: replace `Left: interop by hand with Okta and Keycloak (the user), then merge;` with `Merged. Left: interop by hand with Okta and Keycloak (the user);`.
    - Add a row at the end of the Wave 2 table:

      ```
      | **RL** Release 0.1.0 | The pre-0.1.0 release review's fixes: format freeze, release checklist, HTTP read timeouts, SQL view memory, API headers, media disposition, invitation cap, docs accuracy, repository hygiene and community files | 02, 03, 05, 08, 09, 10, 12 | all MVP tracks | [`plans/release-0-1-0-fixes.md`](plans/release-0-1-0-fixes.md) | **Implemented.** Tagging and publishing are the user's (the plan's manual steps). | D-RL-1–D-RL-8, D-CF-10, D-N-40 |
      ```
    - Right after the table (before the `**Order.**` paragraph), add: `Merged outside the tracks since the last update: cell-encoded Cloud keys (D199, #398), the Cloud cell hint cookie (D200, #399), seven dashboard chart types (#368), and the benchmark reorganisation with the 8-platform comparison (#380, #381, #394).`
    - Replace the `**Order.**` paragraph with: `**Order.** The MVP is complete, and 0.1.0 is the first stable release (track RL). After it: CF M2d-3 (golden conformance vectors, crates.io), track R's 72 h soak (not a release gate, D-RL-7), and the SAML and SCIM interop runs on live tenants. At most 6 sessions run at a time (D53).`

15. `CHANGELOG.md`:
    - Lines 5–6: the sentence `A release that needs action on upgrade starts with an \`### Upgrade notes\` section (https://cetra.sh/docs/self-hosting/upgrade/).` (it spans the two lines) becomes `A release that needs action on upgrade has an \`### Upgrade notes\` section before its other sections (https://cetra.sh/docs/self-hosting/operate/#upgrading).` Keep the file's line wrapping style.
    - Line 98 (in the rc.3 section): replace `https://cetra.sh/docs/self-hosting/telemetry/` with `https://cetra.sh/docs/self-hosting/security-and-telemetry/#telemetry-and-crash-reports`.
    - Under `## [Unreleased]`, before `### Added`, insert:

      ```
      First stable release. cetra is an LLM observability and evaluation platform that runs as one binary on one machine: OTLP ingestion over HTTP and gRPC, its own columnar storage on local disk or S3, a SQL console, online evaluation with LLM judges and checks, datasets and experiments, prompts and a playground, alerts, annotation queues, issue clustering, an MCP server and the web UI. It ships as binaries for Linux (x86_64, aarch64) and macOS (arm64), a multi-arch Docker image, a Helm chart and Compose files, with the Python SDK (`cetra-sdk`), the TypeScript SDK (`@cetra-ai/sdk`) and `@cetra-ai/cli`. The storage format is frozen at this release: every later release opens the data directories that 0.1.0 writes. The sections below list the changes since 0.1.0-rc.5; the release candidates' sections list the rest.

      ### Upgrade notes

      - From a 0.1.0 release candidate: the compatibility promise starts with 0.1.0, so directories written by `0.1.0-rc.N` are not covered. Take a backup (`cetra admin backup`) before you upgrade. If 0.1.0 refuses the directory or its data looks wrong, restore the backup on the release candidate, or start 0.1.0 on an empty data directory and send your traces again.
      ```
    - Append to `### Changed` (keep the existing lines):

      ```
      - An OTLP/HTTP request body must arrive within 30 seconds; a stalled one is answered `400` and frees its share of the ingest budget. Every HTTP listener closes a connection that sends no complete request headers within 620 seconds, idle keep-alive time included. The main and OTLP/HTTP ports serve HTTP/1.1 only: cleartext HTTP/2 is no longer accepted there (gRPC keeps its own port) (D-RL-1).
      - The `dataset_items` and `experiment_items` SQL views count against the query's memory budget (`storage.query.max_memory`); a view that does not fit answers `422 query_too_large` (D-RL-2).
      - API answers carry `Cache-Control: no-store` (unless the route sets its own) and `X-Content-Type-Options: nosniff` (D-RL-3).
      - Media files that are not an image (SVG included), audio, video or PDF download as attachments instead of opening in the browser (D-RL-4).
      - An org can create at most 100 invitations per 24 hours (D-RL-5).
      - `cetra serve` logs a warning when requests carry `X-Forwarded-For` while `trusted_proxies` is empty (D-RL-8).
      - GitHub releases are created as drafts and published once the SDK packages are out (D-N-40).
      - The Compose service runs with a read-only root file system, no Linux capabilities and `no-new-privileges`.
      - The Docker image carries OCI labels (source, version, revision, licences).
      - `install.sh` retries failed downloads and times out a stuck connection.
      ```
    - Append to `### Fixed` (keep the existing lines):

      ```
      - Debug bundles redact the one-time setup token.
      - The self-hosting page said the binary does not phone home; release builds send one anonymous daily heartbeat by default (`CETRA_TELEMETRY=off` turns it off).
      - The Helm chart mounts an `emptyDir` at `/tmp`, so SQLite can write temporary files under the read-only root file system.
      - The commented sample admin password in `deploy/compose/cetra.env.example` was shorter than the 10-character minimum.
      - The docs state the memory a host needs: 8 GiB with the defaults, about 4.5 GiB with the small host profile.
      - The Compose guide says how to download the Compose files.
      - OTLP header examples percent-encode the space after `Bearer` (`Authorization=Bearer%20…`), including the UI's onboarding snippet.
      - The changelog's links to the upgrade and telemetry docs.
      ```

**Tests:** none (docs). Checked by the plan-end `just check-docs` (the changelog is rendered into the site).

**Done when:** every step is applied; `grep -n 'v1-draft' docs/spec/03-storage.md` is empty; `grep -n 'self-hosting/upgrade/\|self-hosting/telemetry/' CHANGELOG.md` is empty. Commit.

**Commit:** `Record the 0.1.0 format freeze, release checklist and RL decisions`

---

## P2 — Release pipeline and packaging

**Goal:** stable releases start as drafts and need green CI; packaging gets labels, hardening, retries and the missing notices; small metadata fixes.

**Edit:**
- `.github/workflows/release.yml`
- `tools/packaging/release-prep.sh`
- `tools/packaging/notices.sh`, `tools/packaging/in-tree-notices.txt` (new)
- `deploy/install.sh`
- `deploy/compose/compose.yaml`, `deploy/compose/.env.example`, `deploy/compose/cetra.env.example`
- `deploy/helm/cetra/values.yaml`, `deploy/helm/cetra/Chart.yaml`, `deploy/helm/cetra/templates/statefulset.yaml`
- `sdks/python/pyproject.toml`
- `crates/cli/Cargo.toml`
- `justfile`

**Steps:**

1. `release.yml`, the "Create the GitHub release" step: replace

   ```
             flags=()
             if [[ "$PRERELEASE" == "true" ]]; then
               flags=(--draft --prerelease)
             fi
   ```
   with
   ```
             # Every release starts as a draft; a stable one is published by hand once the
             # pypi and npm jobs are green (D-N-40).
             flags=(--draft)
             if [[ "$PRERELEASE" == "true" ]]; then
               flags+=(--prerelease)
             fi
   ```
   Update the header comment of the file (lines 3–8) so it says every release is created as a draft, a pre-release one as a draft pre-release, and a stable one is published by hand after the SDK jobs (D-N-40).

2. `release.yml`, `verify` job: add `actions: read` to its `permissions` (keep `contents: read`). Add this step right after the step that fetches `origin/main` and before `just release-verify`:

   ```yaml
         - name: Require a green CI run on the tagged commit
           env:
             GH_TOKEN: ${{ secrets.GITHUB_TOKEN }}
           run: |
             set -euo pipefail
             runs="$(gh run list --repo "$GITHUB_REPOSITORY" --workflow ci.yml --commit "$GITHUB_SHA" \
               --event push --status success --json databaseId --jq 'length')"
             if [[ "$runs" == "0" ]]; then
               echo "release: no successful ci.yml push run for $GITHUB_SHA; wait for CI on main, then re-run" >&2
               exit 1
             fi
   ```
   Match the indentation of the surrounding steps.

3. `release.yml`, the `docker/build-push-action` step (it has `platforms:`, `sbom:`, `provenance:`): add a `labels:` input (the `publish` job already `needs: verify`):

   ```yaml
             labels: |
               org.opencontainers.image.title=cetra
               org.opencontainers.image.description=LLM observability and evaluation in one binary
               org.opencontainers.image.source=https://github.com/${{ github.repository }}
               org.opencontainers.image.version=${{ needs.verify.outputs.version }}
               org.opencontainers.image.revision=${{ github.sha }}
               org.opencontainers.image.licenses=MIT AND Elastic-2.0
   ```

4. `tools/packaging/release-prep.sh`: insert before the comment line `# A stable release writes its golden data directory` (about line 70, which precedes the golden-dir `if`):

   ```bash
   # The Compose guide downloads deploy/compose/ at the newest stable tag (D-N-40).
   if [[ "$new" != *-* ]]; then
     guide=website/src/content/docs/docs/self-hosting/deploy.mdx
     sed -i.bak "s/^VERSION=[0-9][0-9.]*\$/VERSION=$new/" "$guide"
     rm -f "$guide.bak"
     grep -q "^VERSION=$new\$" "$guide" || { echo "release-prep: $guide has no VERSION= line" >&2; exit 1; }
   fi
   ```
   (P6 adds the line `VERSION=0.1.0` to that guide.) Add to the script's header comment (lines 2–6, the list of files it rewrites): `the Compose guide's \`VERSION=\` line (\`website/src/content/docs/docs/self-hosting/deploy.mdx\`, stable versions only, D-N-40)`.

5. `tools/packaging/in-tree-notices.txt` (new): a section titled `## In-tree ports` that says `cetra-column` and `cetra-format` include a pure-Rust port of Yann Collet's liblz4 block encoder, followed by the BSD-2-Clause text exactly as in the header of `crates/format/src/codec/lz4.rs` (the copyright line, the grant, both conditions and the disclaimer), without the `//!` prefixes. `tools/packaging/notices.sh`: in the final block that writes `target/dist/THIRD-PARTY-NOTICES.md` (about lines 21–30), add an `echo` (blank line) and `cat tools/packaging/in-tree-notices.txt` after `cat "$js"`, last in the block, so the section is in every archive and image (use the path form the script uses for its other files). Change the intro echo (about line 25) from `first the Rust crates, then the JavaScript packages of the embedded web UI` to `first the Rust crates, then the JavaScript packages of the embedded web UI, then code ported into cetra's own crates`.

6. `deploy/install.sh`: add `--retry 3 --retry-delay 2 --connect-timeout 15` to each of the three `curl` calls (the `releases/latest` lookup and the two downloads). Keep their other flags.

7. `deploy/compose/compose.yaml`: in the `cetra` service, after `restart:` (or with the other service keys, matching the file's order), add:

   ```yaml
       # The same hardening as the Helm chart. The server writes to /data; SQLite may spill
       # temporary files (large sorts, statement journals) to /tmp.
       read_only: true
       tmpfs:
         - /tmp
       cap_drop: [ALL]
       security_opt: ["no-new-privileges:true"]
   ```

8. `deploy/compose/.env.example` line 5: replace the comment with `# Image. Pin a version in production; \`latest\` is the newest stable release.`

9. `deploy/compose/cetra.env.example` line 12: replace `#CETRA_INIT_ADMIN_PASSWORD=change-me` with two lines:

   ```
   # 10 to 128 characters, not a common password.
   #CETRA_INIT_ADMIN_PASSWORD=
   ```
   Check that the comment on lines 9–10 ("Set the first four together") still reads right.

10. `deploy/helm/cetra/values.yaml`: above `resources: {}` (line 60), add:

    ```yaml
    # The default settings need about 8 GiB of memory. A smaller limit needs the small host
    # profile under config.storage: https://cetra.sh/docs/self-hosting/operate/#memory-budgets-and-host-sizing
    # resources:
    #   requests: { cpu: "2", memory: 8Gi }
    #   limits: { memory: 8Gi }
    ```

10b. `deploy/helm/cetra/templates/statefulset.yaml`: the root filesystem is read-only, and SQLite spills large sorts and statement journals to `/tmp`. Replace the conditional `volumes:` block (about lines 163–173):

    ```
          {{- if or .Values.config .Values.extraVolumes }}
          volumes:
            {{- if .Values.config }}
            - name: config
              configMap:
                name: {{ include "cetra.fullname" . }}
            {{- end }}
            {{- with .Values.extraVolumes }}
            {{- toYaml . | nindent 8 }}
            {{- end }}
          {{- end }}
    ```
    with (keep the file's real indentation):
    ```
          volumes:
            # SQLite's temporary files (read-only root filesystem).
            - name: tmp
              emptyDir: {}
            {{- if .Values.config }}
            - name: config
              configMap:
                name: {{ include "cetra.fullname" . }}
            {{- end }}
            {{- with .Values.extraVolumes }}
            {{- toYaml . | nindent 8 }}
            {{- end }}
    ```
    and in the container's `volumeMounts:` (about line 152), after the `data` mount, add:
    ```
                - name: tmp
                  mountPath: /tmp
    ```

11. `deploy/helm/cetra/Chart.yaml`: append

    ```yaml
    annotations:
      artifacthub.io/license: MIT AND Elastic-2.0
    ```

12. `sdks/python/pyproject.toml` line 22: `"Development Status :: 3 - Alpha",` becomes `"Development Status :: 4 - Beta",`.

13. `crates/cli/Cargo.toml` line 8: `license.workspace = true` becomes `license = "MIT AND Elastic-2.0"` (the binary links the Elastic-2.0 crates, as `cetra-server` declares).

14. `justfile`, recipe `docs-links`: add `--exclude-path website/dist/demo` after the existing `--exclude-path website/dist/docs/reference/api`. Add a comment line above the `lychee` line: `# website/dist/demo holds the prerendered demo embeds, whose links are in-app routes.`

**Tests:** none run in the phase. Plan-end: `just check-workflows` (actionlint, zizmor), `just check-packaging-lint` (versions, chart, compose), `just deny-policy` (licence metadata), `bash -n deploy/install.sh tools/packaging/release-prep.sh tools/packaging/notices.sh`.

**Done when:** every step is applied; `grep -c -- '--retry 3' deploy/install.sh` is 3. Commit.

**Commit:** `Draft stable releases, gate on CI, harden packaging`

---

## P3 — HTTP read timeouts (D-RL-1)

**Goal:** a header read timeout (620 s, idle keep-alive included) on every HTTP listener, and a 30 s deadline on OTLP/HTTP body reads.

**Edit:**
- `Cargo.toml` (root `[workspace.dependencies]`)
- `crates/server/Cargo.toml`
- `crates/server/src/lib.rs`
- `crates/server/src/listen.rs` (new)
- `crates/server/src/serve.rs`
- `crates/server/src/ingest/body.rs`
- `crates/server/src/ingest/mod.rs`
- `crates/server/src/routes/otlp.rs`

**Steps:**

1. Root `Cargo.toml`, `[workspace.dependencies]`, next to `axum`:

   ```toml
   # The HTTP listeners' accept loop, for hyper's header read timeout (D-RL-1).
   hyper = { version = "1.12.0", default-features = false, features = ["server", "http1"] }
   hyper-util = { version = "0.1.21", default-features = false, features = ["tokio", "server", "server-graceful", "service", "http1"] }
   ```
   `crates/server/Cargo.toml` `[dependencies]`: `hyper.workspace = true` and `hyper-util.workspace = true`, in the file's order. Do not touch or commit `Cargo.lock`: the coordinator refreshes it at the plan-end checks.

2. New file `crates/server/src/listen.rs`, in full:

   ```rust
   //! The accept loop of the HTTP listeners (D-RL-1). `axum::serve` sets no timer, so hyper's
   //! header read timeout never runs there, and a client that never finishes its headers keeps
   //! its connection for ever. This loop serves each connection with hyper's HTTP/1 builder, a
   //! Tokio timer and that timeout, and inserts the peer address that `ClientIp` reads.

   use std::io;
   use std::net::SocketAddr;
   use std::time::Duration;

   use axum::Router;
   use axum::extract::ConnectInfo;
   use axum::http::Request;
   use hyper::body::Incoming;
   use hyper_util::rt::{TokioIo, TokioTimer};
   use hyper_util::server::graceful::GracefulShutdown;
   use hyper_util::service::TowerToHyperService;
   use tokio::net::TcpListener;
   use tower::ServiceExt as _;

   /// How long a connection may go without a complete request header, on every HTTP listener
   /// (D-RL-1). hyper restarts this timer whenever a connection goes idle, so it is also the idle
   /// keep-alive timeout: it stays above the upstream idle timeouts of common proxies and load
   /// balancers (the longest, Google Cloud's, is 600 s), which would otherwise reuse a connection
   /// that is being closed.
   pub(crate) const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(620);

   /// The pause after an accept error that is not about one connection (no file descriptors
   /// left, for example), so the loop does not spin.
   const ACCEPT_ERROR_PAUSE: Duration = Duration::from_secs(1);

   /// Serves `app` on `listener` until `shutdown` resolves, then stops accepting and waits for
   /// the open connections to finish (the caller bounds that wait). Each request carries
   /// `ConnectInfo<SocketAddr>` with its peer address.
   ///
   /// # Errors
   ///
   /// None today: accept errors are logged and retried. The `io::Result` matches the other
   /// listeners' tasks.
   pub(crate) async fn serve_http(
       listener: TcpListener,
       app: Router,
       header_read_timeout: Duration,
       shutdown: impl Future<Output = ()> + Send + 'static,
   ) -> io::Result<()> {
       let graceful = GracefulShutdown::new();
       let mut shutdown = std::pin::pin!(shutdown);
       loop {
           let (stream, peer) = tokio::select! {
               accepted = listener.accept() => match accepted {
                   Ok(pair) => pair,
                   Err(error) if is_connection_error(&error) => continue,
                   Err(error) => {
                       tracing::error!(error = %error, "accepting a connection failed");
                       tokio::time::sleep(ACCEPT_ERROR_PAUSE).await;
                       continue;
                   }
               },
               () = &mut shutdown => break,
           };
           let service = app
               .clone()
               .map_request(move |mut request: Request<Incoming>| {
                   request
                       .extensions_mut()
                       .insert(ConnectInfo::<SocketAddr>(peer));
                   request.map(axum::body::Body::new)
               });
           let connection = hyper::server::conn::http1::Builder::new()
               .timer(TokioTimer::new())
               .header_read_timeout(header_read_timeout)
               .serve_connection(TokioIo::new(stream), TowerToHyperService::new(service));
           let connection = graceful.watch(connection);
           tokio::spawn(async move {
               if let Err(error) = connection.await {
                   // An idle connection closed by the header timeout is routine.
                   if error.is_timeout() {
                       tracing::trace!("an idle HTTP connection timed out");
                   } else {
                       tracing::debug!(error = %error, "an HTTP connection ended with an error");
                   }
               }
           });
       }
       drop(listener);
       graceful.shutdown().await;
       Ok(())
   }

   /// Errors about one connection that went away before it was accepted.
   fn is_connection_error(error: &io::Error) -> bool {
       matches!(
           error.kind(),
           io::ErrorKind::ConnectionRefused
               | io::ErrorKind::ConnectionAborted
               | io::ErrorKind::ConnectionReset
       )
   }
   ```
   `Future` is in the 2024 prelude: do not qualify it (`unused_qualifications` is denied). If the compiler would need a different path for a type (the coordinator compiles at the end), keep the logic and report the guess. Do not add HTTP/2 or upgrades: the listeners are HTTP/1.1 only (D-RL-1), and no route upgrades.

3. `crates/server/src/lib.rs`: add `pub(crate) mod listen;` among the module declarations, in rustfmt's order: right after `pub(crate) mod issues;` and before `pub(crate) mod live;`. Mention it in the crate doc comment's sentence about `serve` only if that comment lists modules (`` [`serve`] binds it for `cetra serve` `` may become `` [`serve`] binds it for `cetra serve` through `listen` ``).

4. `crates/server/src/serve.rs`: replace the three `axum::serve(listener, app).with_graceful_shutdown(async move { let _ = <rx>.await; }).await` calls (main listener, OTLP/HTTP listener, metrics listener) with `crate::listen::serve_http(listener, app, crate::listen::HEADER_READ_TIMEOUT, async move { let _ = <rx>.await; }).await`. For the main and OTLP listeners, `app` becomes the router itself: drop `.into_make_service_with_connect_info::<SocketAddr>()` (the loop inserts `ConnectInfo`). Keep everything else (the spawned task, the handles, `drain`). Remove an import that becomes unused.

5. `crates/server/src/ingest/body.rs`:
   - Add `use std::time::Duration;` and

     ```rust
     /// How long an OTLP/HTTP body may take to arrive, from the start of the read (D-RL-1). The
     /// request's budget reservation is held during the read, so a stalled body must not hold
     /// it for ever; gRPC has the same bound (D-G-29).
     pub(crate) const OTLP_BODY_TIMEOUT: Duration = Duration::from_secs(30);
     ```
   - `BodyError` gets a variant after `Read`:

     ```rust
     /// 400 `bad_request`, detail "the request body did not arrive in time" (D-RL-1).
     Timeout,
     ```
   - `read_capped` gets a fourth parameter `deadline: Duration` and its doc gains `The whole body must arrive within \`deadline\`; otherwise \`Timeout\`.` Wrap the `Limited::new(body, max).collect()` future in `tokio::time::timeout(deadline, …)`; `Err(_elapsed)` returns `Err(BodyError::Timeout)`, and the inner result is mapped as today.
   - Update the existing `read_capped` tests to pass `OTLP_BODY_TIMEOUT`.

6. Callers: the three `read_capped(…, state.ingest.max_request_bytes())` calls in `crates/server/src/routes/otlp.rs` (about lines 94 in `drop_logs`, 131 in `export_metrics`, which passes `&headers`, and 234 in `export_body`) pass `crate::ingest::body::OTLP_BODY_TIMEOUT` as the fourth argument. `grep -rn 'read_capped(' crates/` must show no other caller.

7. `crates/server/src/ingest/mod.rs`, `impl From<IngestError> for ApiError`: add `IngestError::Body(BodyError::Timeout) => bad_request("the request body did not arrive in time"),` next to the `BodyError::Read` arm.

8. `crates/server/src/routes/otlp.rs`, `log_refusal`: add `crate::ingest::body::BodyError::Timeout => "timeout",` to the body match. Grep `BodyError::Read` for any other exhaustive `match` on `BodyError` inside this phase's Edit list and add the variant there, mapped like `Read`. `ingest_outcome` (`telemetry.rs`) matches `Body(_)` and needs no edit.

**Tests:**
- `listen::tests::a_client_that_never_finishes_its_headers_is_disconnected` (the test passes its own 200 ms timeout): bind `127.0.0.1:0`, spawn `serve_http` with a one-route router and a 200 ms header timeout; connect a `tokio::net::TcpStream`, write `b"GET / HTTP/1.1\r\nHost: localhost\r\n"` (no final blank line); `tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut buf))` must return `Ok(_)` (EOF or a reset: either is a closed connection). Then send the shutdown signal and assert the serve task returns `Ok(())`.
- `listen::tests::a_complete_request_is_served_with_the_peer_address`: the route returns the `ConnectInfo<SocketAddr>` peer IP as text; send a full `GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n` and assert the response starts with `HTTP/1.1 200` and contains `127.0.0.1`.
- `listen::tests::shutdown_stops_accepting`: after the shutdown signal and the task's end, `TcpStream::connect` to the address fails (or the connection is closed at once with no response).
- `body::tests::a_stalled_body_times_out`: a `Body::from_stream(futures::stream::pending::<Result<Bytes, std::io::Error>>())` read with a 50 ms deadline returns `Err(BodyError::Timeout)` within 5 s (wrap in an outer `tokio::time::timeout`).
- `body::tests::a_body_that_arrives_in_time_is_read`: a 10-byte body with a 5 s deadline is read whole.
- In `ingest/mod.rs` tests (where the other `ApiError` mappings are tested, if any): `BodyError::Timeout` maps to 400 with detail `the request body did not arrive in time`.
- The existing `serve.rs` tests (shutdown, both listeners, the lock) must still pass at the plan-end checks; they exercise the new loop. `TestApp::serve_loopback` (`test_support/mod.rs`) keeps `axum::serve`; tests on it do not cover the timeout, which is fine.

The budget is released because the reservation is a guard owned by the handler: a timed-out read returns early and drops it, as the existing gRPC test `a_stalled_grpc_export_is_cut_and_releases_its_reservation` shows for gRPC.

**Done when:** steps applied, tests written; `cargo fmt -p cetra-server` (formatting only, no build) leaves no diff. Commit (no build; the plan-end checks compile and run them).

**Commit:** `Add header and OTLP body read timeouts to the HTTP listeners`

---

## P4 — SQL view rows in the query memory pool (D-RL-2)

**Goal:** the `dataset_items` and `experiment_items` views are charged to the query's `ScopedPool` while they are read and for as long as the query context lives.

**Edit:**
- `crates/storage/src/views/mod.rs`
- `crates/server/src/datasets/sql_views.rs`
- `crates/server/src/meta/datasets.rs`
- `crates/server/src/meta/experiments.rs`
- `crates/server/src/routes/sql.rs`

**Steps:**

1. `crates/storage/src/views/mod.rs`, `QueryContext`:
   - Add a field `view_memory: Mutex<Vec<Reservation>>` (`std::sync::Mutex`; lock with `.unwrap_or_else(PoisonError::into_inner)` like `extra_tables`), initialised empty in `new` and `from_engine`. `Reservation` is `cetra_column::Reservation`.
   - Add:

     ```rust
     /// A zero-byte reservation on this query's memory pool, for the rows of a server-built view
     /// while they are read (D-RL-2). Grow it as rows arrive; [`Self::register_sqlite_view`]
     /// takes it and keeps it while this context lives.
     pub fn view_reservation(&self) -> Reservation {
         self.engine.pool().register("sqlite_view", false)
     }
     ```
   - `register_sqlite_view` gets a fourth parameter `mut memory: Reservation`. Before building the `BatchSource`, compute `bytes` = the sum of `Batch::memory_bytes()` over `batches`, then `memory.resize(bytes).map_err(|_| RunError::TooLarge)?;` (the existing `Reservation::resize`). Then build the source as today, take the `extra_tables` lock and check for a duplicate as today, insert the source, and push `memory` onto `view_memory`. On every error path the reservation is dropped, which gives its bytes back. Document the new parameter and the `TooLarge` error in the doc comment.

2. `crates/server/src/meta/datasets.rs`:
   - `ViewItems` gets a variant `NoMemory` with the doc `/// The query's memory pool refused the rows (D-RL-2).`
   - `view_rows` gets a last parameter `memory: &mut cetra_column::Reservation`. In the loop, after `text_bytes` is checked against `max_text_bytes`, grow the reservation by `row.text_bytes() + size_of::<ViewItem>()`; when `try_grow` fails, return `Ok(ViewItems::NoMemory)`. The row-count and text checks keep their order and come first.
   - Update its tests (about line 1650–1690) to pass a reservation from `cetra_column::GlobalPool::standalone(64 * 1024 * 1024).register("test", false)` (keep the pool `Arc` alive in a local).

3. `crates/server/src/meta/experiments.rs`: the same for `ViewRows` (`NoMemory`) and its `view_rows` (last parameter `memory: &mut cetra_column::Reservation`, grow by `row.text_bytes() + size_of::<ViewRow>()`), and its tests (about line 1620–1660).

4. `crates/server/src/routes/sql.rs`, `start_export`: the export stream outlives `ctx` today (`drop(ctx);` with the comment "The stream owns the query's runtime and memory admission from here on"), but the view reservations live in `ctx`. Replace those two lines with:

   ```rust
   // The stream owns the query's runtime and memory admission from here on, and `ctx` holds
   // the views' memory charge (D-RL-2): keep it until the export ends.
   let stream = stream
       .map(move |item| {
           let _ = &ctx;
           item
       })
       .boxed();
   ```
   (`StreamExt` is already imported: the file calls `.boxed()`.) `run_json` needs no change: `ctx` lives until the JSON answer is built.

5. `crates/server/src/datasets/sql_views.rs`, `register_with`:
   - For each view: `let mut memory = ctx.view_reservation();` before the read; pass `&mut memory` to `view_rows`; `ViewItems::NoMemory` / `ViewRows::NoMemory` return `Err(ApiError::Sql(RunError::TooLarge))` (import `RunError` from `cetra_storage`, which the file already uses for other types).
   - Build the batches as today, then drop the rows vector (`drop(items)` / `drop(rows)`) before calling `ctx.register_sqlite_view(view, schema, batches, memory)`, so the reservation is fitted to the batches while the rows are gone. Make the batch builders take the rows by value if they borrow today and that is needed for the `drop`; otherwise let the borrow end before the `drop`.
   - Update the module and function doc comments: the views are charged to the query pool (D-RL-2); the substring test stays (D-J-15). Say that the charge counts the text columns and the row structs while reading (names are not counted), then the batches, so the peak can briefly be about twice the charge.

**Tests:**
- `crates/storage/src/views/mod.rs` (no test calls `register_sqlite_view` today; use the module's `context()` test helper, and build the one-`Utf8`-column schema and batch the way `crates/server/src/datasets/sql_views.rs` builds its batches, about lines 426–441):
  - `register_sqlite_view_charges_the_query_pool`: `let ctx = context(); let pool = Arc::clone(ctx.engine().pool());` build one `Batch` of a `Utf8` column with about 64 KiB of text and record `n = batch.memory_bytes()`; `ctx.register_sqlite_view(SqliteView::DatasetItems, schema, vec![batch], ctx.view_reservation())` is `Ok`; `assert!(pool.reserved() >= n)`; `drop(ctx); assert_eq!(pool.reserved(), 0)`.
  - `register_sqlite_view_over_the_pool_cap_is_too_large`: `let ctx = context(); let pool = Arc::clone(ctx.engine().pool()); let mut hog = pool.register("hog", false); hog.try_grow(pool.cap() - 1024).unwrap();` registering the 64 KiB batch (pass `batch.clone()` and a fresh `ctx.view_reservation()`) gives an error that `matches!(_, RunError::TooLarge)` (`RunError` has no `PartialEq`); `drop(hog)`; registering the same view again with the batch and another fresh `view_reservation()` succeeds (nothing was registered the first time).
- `crates/server/src/meta/datasets.rs`: `view_rows_stops_when_the_pool_refuses`: with a reservation from a 1 KiB standalone pool and items whose text is larger, the answer is `ViewItems::NoMemory`.
- `crates/server/src/meta/experiments.rs`: the same for `ViewRows::NoMemory`.
- `crates/server/src/datasets/sql_views.rs` tests: `a_view_larger_than_the_query_memory_is_query_too_large`: a `TestApp` configured like `routes/sql.rs` around line 1205 (`storage.query.max_memory`, `initial_memory` and `max_memory_total` all 1 MiB), a dataset with at least two items of about 600 KiB of text each (an item is at most 1 MiB, `datasets::MAX_ITEM_BYTES`), created with the module's existing test helpers (`faq` or its neighbours), and `POST .../sql` with `SELECT count(*) FROM dataset_items` answers 422 with code `query_too_large`.
- `crates/server/src/routes/sql.rs` tests: `an_export_keeps_the_view_charge_until_its_body_is_dropped` is not required (the pool is not reachable from a route test); instead, keep the existing export tests passing, and check by reading that `ctx` is moved into the stream.
- The existing view tests keep passing (a small view still answers).

**Done when:** steps applied, tests written; `cargo fmt -p cetra-storage -p cetra-server` (formatting only, no build) leaves no diff. Commit.

**Commit:** `Charge SQL view rows to the query memory pool`

---

## P5 — Server hardening (D-RL-3, D-RL-4, D-RL-5, D-RL-8) and small fixes

**Goal:** API cache and sniffing headers, media disposition by type, the invitation cap, the untrusted-forwarding warning, the setup token scrubbed from bundles, and "the control plane" wording in OpenAPI text.

**Edit:**
- `crates/server/src/http/mod.rs`
- `crates/server/src/http/client_ip.rs`
- `crates/server/src/routes/media.rs`
- `crates/server/src/auth/limits.rs`
- `crates/server/src/routes/invites.rs`
- `crates/server/src/observability/scrub.rs`
- `crates/server/src/api/entitlements.rs`, `crates/server/src/api/openapi.rs`

**Steps:**

1. **API headers (D-RL-3), `http/mod.rs`:**
   - Extract the path test in `fallback` into `fn is_api_path(path: &str) -> bool` (same body: `matches!(path, "/api" | "/v1" | "/mcp" | "/scim/v2" | "/healthz" | "/readyz") || path.starts_with("/api/") || …`), and use it in `fallback`.
   - Add:

     ```rust
     /// API answers are neither cached nor sniffed (D-RL-3). A value the route set (media's
     /// `Cache-Control`, an export's `no-store`) is kept.
     async fn api_headers(request: Request, next: Next) -> Response {
         let api = is_api_path(request.uri().path());
         let mut response = next.run(request).await;
         if api {
             let headers = response.headers_mut();
             headers
                 .entry(header::CACHE_CONTROL)
                 .or_insert(HeaderValue::from_static("no-store"));
             headers
                 .entry(header::X_CONTENT_TYPE_OPTIONS)
                 .or_insert(HeaderValue::from_static("nosniff"));
         }
         response
     }
     ```
     The file already imports `Request`, `Response` and `Next` (`use axum::middleware::{self, Next};`); add `use axum::http::{HeaderValue, header};` to its imports.
   - In `finish`, add `.layer(middleware::from_fn(api_headers))` immediately before `.layer(middleware::from_fn(log_request))`, so authentication and CSRF refusals get the headers too.
   - Fix the module doc comment (lines 3–6): it says `cetra serve` binds the router with `into_make_service_with_connect_info` "in P5"; it now reads: `` `cetra serve` serves [`router`] through `crate::listen::serve_http`, which inserts the socket peer that [`ClientIp`] reads (D-RL-1). `` Keep the `#![cfg_attr(not(test), allow(dead_code))]` line (`router_with` has only a test caller); change its comment to `// some helpers are used only by tests`.

2. **Media disposition (D-RL-4), `routes/media.rs`:** `media_headers` sets `Content-Disposition` from a new function:

   ```rust
   /// `inline` for the types a browser shows without running anything from them (D-RL-4):
   /// images other than SVG, audio, video and PDF. Any other declared type downloads.
   fn disposition(mime_type: &str) -> &'static str {
       let essence = mime_type
           .split(';')
           .next()
           .unwrap_or_default()
           .trim()
           .to_ascii_lowercase();
       let inline = (essence.starts_with("image/") && essence != "image/svg+xml")
           || essence.starts_with("audio/")
           || essence.starts_with("video/")
           || essence == "application/pdf";
       if inline { "inline" } else { "attachment" }
   }
   ```
   `headers.insert(CONTENT_DISPOSITION, HeaderValue::from_static(disposition(mime_type)));`

3. **Invitation cap (D-RL-5), `auth/limits.rs`:** add to `Limits`:

   ```rust
   /// 100 invitations per 24 hours per org (D-RL-5).
   pub(crate) invites: KeyedLimiter<cetra_core::ids::OrgId>,
   ```
   and in `Limits::new`: `invites: KeyedLimiter::new(Bucket { capacity: 100, per: Duration::from_secs(24 * 60 * 60) }, MAX_KEYS),` in the same style as the others; add `self.invites.prune(now);` to `Limits::prune`. The check runs before the role and duplicate checks, so every attempt counts (D-RL-5 says so). `routes/invites.rs`, `create_invite`: right after `let now = state.clock.now_ns();`, add

   ```rust
   state
       .limits
       .invites
       .check(&org_id, now)
       .map_err(|retry| ApiError::RateLimited {
           retry_after_s: retry.0.as_secs().max(1),
       })?;
   ```

4. **Untrusted forwarding (D-RL-8), `http/client_ip.rs`:**
   - Add

     ```rust
     /// True when a request carries `X-Forwarded-For` and no proxy is trusted: the header is
     /// ignored, and behind a proxy every client has the proxy's address (D-RL-8).
     pub(crate) fn ignored_forwarding(headers: &HeaderMap, trusted: &[IpNet]) -> bool {
         trusted.is_empty() && headers.contains_key("x-forwarded-for")
     }
     ```
   - In `ClientIp::from_request_parts`, before computing the address: if `ignored_forwarding(&parts.headers, &state.config.trusted_proxies)`, call `warn_ignored_forwarding()`, a function that logs once per process with a `static WARNED: std::sync::atomic::AtomicBool` (`swap(true, Ordering::Relaxed)` returns `false` the first time):

     ```rust
     tracing::warn!(
         "a request carries X-Forwarded-For but trusted_proxies is empty: the header is ignored and per-IP rate limits see the proxy's address; set trusted_proxies (CETRA_TRUSTED_PROXIES) to the proxy's CIDR"
     );
     ```
     The message names no address or header value.

5. **Setup token in bundles, `observability/scrub.rs`:** add a step to `scrub_text` (after the existing ones) that replaces the token after every `/setup?token=` with `REDACTED`: the token is the longest run of bytes that are ASCII alphanumeric, `-` or `_` after the `=`; replace it only when that run is not empty (so a second pass over `<redacted>` changes nothing). Write it as a plain byte scan like the other steps (no regex). Text without `/setup?token=` is returned unchanged. Update the module doc comment and `scrub_text`'s doc ("URL user info, cetra keys, email addresses and setup tokens").

6. **OpenAPI wording, `api/entitlements.rs` and `api/openapi.rs`:** in doc comments and `#[schema(description = …)]`/`utoipa` texts that reach the OpenAPI document, replace `cetra-control` with `the control plane` (adjust articles so the sentence reads). Do not change Rust identifiers, string constants used at run time, or comments in other files. Do not regenerate `openapi.json`: the coordinator runs `just openapi` at the end.

**Tests:**
- `http/mod.rs`: `api_answers_are_not_cached_or_sniffed`: with `TestApp`, an unauthenticated `GET /api/auth/me` (or any `/api/` route that answers without setup) has `cache-control: no-store` and `x-content-type-options: nosniff`. `is_api_path` unit test: `/api/v1/x`, `/v1/traces`, `/mcp`, `/scim/v2/Users`, `/healthz` are API; `/`, `/login`, `/assets/app.js` are not.
- `routes/media.rs`: `media_disposition_depends_on_the_type`: `image/png` and `image/png; charset=x` inline, `IMAGE/JPEG` inline, `image/svg+xml` attachment, `text/html` attachment, `application/pdf` inline, `audio/mpeg` and `video/mp4` inline, `application/octet-stream` attachment. `whole_blob_is_served_with_the_fixed_headers` keeps its `cache-control` assertion; it now also proves that the API layer does not replace it.
- `routes/invites.rs`: `invites_are_capped_per_org`: without advancing the test clock, create 100 invitations with role `viewer` (no seat limit applies) and distinct emails (use the existing invite test helpers), the 101st answers 429 `rate_limited` with a `Retry-After` header. Check that no existing invite test creates more than 100 invitations in one org.
- `http/client_ip.rs`: `ignored_forwarding_needs_a_header_and_no_trusted_proxy`: true with the header and an empty list; false with no header; false with a non-empty list.
- `observability/scrub.rs`: `the_setup_token_is_redacted`: `setup required: open http://localhost:8080/setup?token=abcDEF123_-xyz` becomes `… /setup?token=<redacted>` (use `REDACTED`); two URLs on one line are both scrubbed; `?token=` without `/setup` is unchanged; scrubbing twice gives the same text (the existing idempotence test style).

**Done when:** steps applied, tests written; `cargo fmt -p cetra-server` (formatting only, no build) leaves no diff. Commit.

**Commit:** `Harden API headers, media disposition and invitations`

---

## P6 — Website, docs and README

**Goal:** the public pages tell the truth about the heartbeat, memory, Compose downloads, upgrades, backups in Docker, platforms and OTLP header encoding; README fixes.

**Edit:**
- `website/src/pages/self-hosting.astro`, `website/src/pages/ai-agents.astro`, `website/src/pages/coding-agents.astro`, `website/src/pages/integrations.astro`, `website/src/pages/opentelemetry.astro`
- `website/src/marketing/home/CloudOrSelfHost.astro`, `website/src/marketing/site.ts`
- `website/src/content/docs/docs/index.mdx`
- `website/src/content/docs/docs/self-hosting/deploy.mdx`, `operate.mdx`
- `website/src/content/docs/docs/get-started/quickstart.mdx`, `get-started/instrument.mdx`
- `website/src/content/docs/docs/reference/otlp.mdx`
- `website/src/content/docs/docs/platform/organizations-and-access.mdx`, `website/src/content/docs/docs/tracing/sql-analytics.mdx`, `website/src/content/docs/docs/tracing/media.mdx`
- `website/src/content/docs/docs/concepts/how-cetra-works.mdx`, `website/src/assets/diagrams/architecture.svg`
- `website/src/content/docs/docs/integrations/*.mdx` (only the files with a raw-space `OTEL_EXPORTER_OTLP_*HEADERS` value, step 9)
- `web/src/components/onboarding/snippets.ts`, `web/src/components/onboarding/onboarding.test.ts`, `web/src/components/onboarding/first-screen.test.tsx`, `web/src/components/secret-dialog.test.tsx`
- `README.md`

Follow `AGENTS.md` § User documentation for all prose (short paragraphs, lead with commands and tables; no validation bounds in guides). Do not run `just docs-gen` (the coordinator regenerates `skills/cetra/references/` at the end).

**Steps:**

1. `self-hosting.astro`:
   - The `NEEDS` row `{ label: "Memory", value: "8 GiB default · 2–4 GiB small-machine mode" }` becomes `{ label: "Memory", value: "8 GiB default · about 4.5 GiB with the small host profile" }`.
   - The first FAQ's `answerText` becomes: `"Only an anonymous daily heartbeat, which release builds send by default; set CETRA_TELEMETRY=off to turn it off. Traces, prompts and metadata never leave your infrastructure, licence keys are verified offline, and cetra runs without internet access."`
2. `CloudOrSelfHost.astro` line 15: the sentence about the heartbeat says it is sent by default and that `CETRA_TELEMETRY=off` turns it off (keep the sentence's length and tone; drop the word "optional").
3. `site.ts`: lines 19 and 27, `llmobs-control` becomes `cetra-control`. Line 56 (the home page `docker run` copy box): publish the ports on `127.0.0.1` (`-p 127.0.0.1:8080:8080 -p 127.0.0.1:4318:4318`).
4. `deploy.mdx`:
   - After the intro paragraph (before `## Ports`), add:

     ```mdx
     <Aside>
       With the default settings, plan for **8 GiB of RAM**. A host with 4.5 to 8 GiB needs the [small host profile](/docs/self-hosting/operate/#memory-budgets-and-host-sizing).
     </Aside>
     ```
   - The Docker Compose tab: replace the sentence `Use the manifests in \`deploy/compose/\`:` and the `cd deploy/compose` block with:

     ````mdx
     Download the Compose files of the release:

     ```bash
     VERSION=0.1.0
     mkdir cetra && cd cetra
     for f in compose.yaml compose.s3.yaml cetra.env.example .env.example garage.toml garage-init.sh; do
       curl -fsSLO "https://raw.githubusercontent.com/cetra-ai/cetra/v$VERSION/deploy/compose/$f"
     done
     cp cetra.env.example cetra.env
     # Set CETRA_PUBLIC_URL, CETRA_TRUSTED_PROXIES, etc. (leave unused vars commented out)
     docker compose up -d
     ```
     ````
     The line `VERSION=0.1.0` must stay alone on its line with no leading spaces, even inside the `<TabItem>`: `just release-prep` rewrites `^VERSION=…$`.
   - In the single-binary tab, after the install command block, add one sentence: `On macOS, a tarball downloaded with a browser is quarantined; \`install.sh\` is not. Clear it with \`xattr -d com.apple.quarantine cetra\`.`
   - In `## First-start bootstrap`, after the bullet list's code block, add: `The setup URL is for a browser: its API checks the \`Origin\` header. Scripts use the \`CETRA_INIT_*\` variables.`
   - In `## Ports`, after the sentence `Terminate TLS at a reverse proxy in front of cetra:` and its table, add one sentence: `Behind a proxy, set \`CETRA_TRUSTED_PROXIES\` to its address range; otherwise every client has the proxy's address, and the per-IP rate limits apply to all of them at once.`
5. `operate.mdx`:
   - `### Upgrading`: insert a first step `Read the release's \`### Upgrade notes\` in the [changelog](/docs/platform/changelog/): an upgrade that needs action says so there.` and renumber. After the steps, add: `With Docker, change the image tag and recreate the container; with Helm, run \`helm upgrade\` with \`--version\` (the data volume is kept).`
   - `### Online backups`: after the bare-metal example, add a Docker example:

     ````mdx
     With Docker, mount a backup directory owned by the container's user, then run the command in the container:

     ```bash
     sudo install -d -o 65532 -g 65532 /srv/cetra-backups
     # Start the container with: -v /srv/cetra-backups:/backups
     docker exec cetra cetra admin backup --to /backups/2026-12-08
     ```
     ````
     Then add: `With Compose, add \`- /srv/cetra-backups:/backups\` under the service's \`volumes:\` and run \`docker compose exec cetra cetra admin backup --to /backups/2026-12-08\`.`
   - `### Memory budgets and host sizing`: `**Small host profile (~4 GiB RAM):**` becomes `**Small host profile (about 4.5 GiB RAM):**`.
6. `quickstart.mdx`, Self-hosted tab:
   - After the code block that ends with `cetra serve` (about line 123), add: `The binary is for Linux (x86_64, aarch64) and macOS (arm64); elsewhere, use the container image. The default settings need 8 GiB of RAM; Docker Desktop's VM is often smaller, so raise its memory or use the [small host profile](/docs/self-hosting/operate/#memory-budgets-and-host-sizing).`
   - In the paragraph about the one-time setup URL (about line 134), right after `(\`http://localhost:8080/setup?token=…\`).`, insert ` In Docker, find it with \`docker logs cetra 2>&1 | grep setup\`.` (the paragraph's last sentence, ending with a colon before the `export` block, stays last).
7. Integration counts (141 integration pages): `ai-agents.astro` "80+ integration guides" → "140+ integration guides"; `coding-agents.astro` "All 80+ integrations" → "All 140+ integrations"; `docs/index.mdx` "130+ tools" → "140+ tools"; `README.md` line 94 "80+ integrations" → "140+ integrations". Leave `README.md` line 32 ("80+ SDKs") alone.
8. Statam, user-visible: `how-cetra-works.mdx` line 13: `native Statam columnar files` → `native cetra-format columnar files (.cetra)` (no backticks: it is inside a JSX `alt` string; if the hit is in prose instead, use backticks around `cetra-format` and `.cetra`). `architecture.svg` lines 58 and 70: `.statam / .stpk` → `.cetra / .ctpk`, `.statam files` → `.cetra files`.
9. **OTLP header encoding.** Run `grep -rln 'Authorization=Bearer ' website/src web/src crates/cli/src`. In each hit, change `Authorization=Bearer ` (with the space) to `Authorization=Bearer%20` **only** where the value is an OpenTelemetry exporter header setting parsed by an OTel SDK: an environment variable named `OTEL_EXPORTER_OTLP_HEADERS` or `OTEL_EXPORTER_OTLP_<SIGNAL>_HEADERS` (in shell, dotenv, YAML `env:`, Docker `-e`, a Rust `format!`), or the Java property `otel.exporter.otlp.headers`. Leave every other form unchanged (`OTEL_HEADERS` for LiteLLM, `otlp_headers=` arguments, `exporter_otlp_headers`, Arconia or other framework properties, Python dicts) and list them in your report. This covers `get-started/instrument.mdx`, `reference/otlp.mdx`, `integrations.astro`, `opentelemetry.astro`, the integration pages, `web/src/components/onboarding/snippets.ts` line 19 with the assertions in `onboarding.test.ts` and `secret-dialog.test.tsx`; in `first-screen.test.tsx` (lines 172, 203, 287) change `/Bearer sk-cetra-…/` to `/Bearer%20sk-cetra-…/`, `/Bearer sk-cetra-EXAMPLE0/` to `/Bearer%20sk-cetra-EXAMPLE0/`, and ``new RegExp(`Bearer ${SECRET}`)`` to ``new RegExp(`Bearer%20${SECRET}`)``; then `grep -rn 'Bearer \(sk-\|\${\)' web/src` must show only the evaluator-webhook test (`evaluators/new.test.tsx`, a real HTTP header). Leave `crates/cli/src/agents/oh_my_pi.rs` and its tests unchanged: its `.env` line keeps the plain space the M7 spike verified (D-IN-29 item 6, the doc comment of `omp_lines`); list it in your report. Do not edit `tools/capture/**` (captured fixtures are never hand-edited) or `skills/` (generated).
9b. User docs for P3–P5's behaviour (each one sentence or one table row, in the page's style):
    - `reference/otlp.mdx` § Limits table: a row for the OTLP/HTTP body, `30 s` to arrive, `400` when late; and one for the request headers, `620 s` (idle keep-alive included), connection closed. Match the table's columns (read its header first). Below the table, one sentence: the OTLP/HTTP ports speak HTTP/1.1; use gRPC on 4317 for HTTP/2.
    - `platform/organizations-and-access.mdx`, the "Invitations & resets" bullet (about line 43): add `An org can create at most 100 invitations per 24 hours.`
    - `tracing/sql-analytics.mdx`, where `dataset_items` / `experiment_items` are described: add `These views count against the query's memory limit (\`storage.query.max_memory\` when self-hosted); a view too large for it answers \`query_too_large\`.`
    - `tracing/media.mdx` line 27: replace `PDFs and other binary files open or download in a new tab.` with `Images (except SVG), audio, video and PDFs open in a new tab; any other type downloads as a file.`

10. `README.md`:
    - The last line's `[Contributing (\`AGENTS.md\`)](AGENTS.md)` becomes `[Contributing](CONTRIBUTING.md)`.
    - The `docker run` example (about line 89): publish on loopback and add gRPC: `docker run -p 127.0.0.1:8080:8080 -p 127.0.0.1:4317:4317 -p 127.0.0.1:4318:4318 -v cetra-data:/data \` (keep the following lines).
    - After the `curl -fsSL https://cetra.sh/install.sh | sh` line's code block, add `Linux (x86_64, aarch64) and macOS (arm64); elsewhere, use Docker.` if the README has a sentence there; otherwise put it in the code block as a comment `# Linux x86_64/aarch64, macOS arm64`.
    - `## Licence`: after the Elastic License 2.0 sentence, add: `The storage format crate \`cetra-format\` (\`crates/format/\`) is Apache-2.0. The Elastic-2.0 directories are source-available, not open source.`
    - Benchmark date (line 60, `2026-12-02`): open `docs/benchmarks/platform.md`. If its date line is `2026-12-07` and it lists the same versions as the README sentence (Langfuse 4.86, Laminar 2026-11-28, Phoenix 22.0.1) and the README's numbers, change the README date to `2026-12-07`. Otherwise leave it and report the mismatch.

**Tests:** the updated web assertions (step 9). Plan-end: `just check-docs`, `just check-web`.

**Done when:** steps applied; `grep -rn 'OTEL_EXPORTER_OTLP[A-Z_]*HEADERS.*Authorization=Bearer ' website/src web/src crates/cli/src | grep -v 'crates/cli/src/agents/oh_my_pi.rs'` is empty. Commit.

**Commit:** `Fix docs on telemetry, memory, Compose and OTLP headers`

---

## P7 — Repository hygiene and community files

Starts after P1 is merged into the plan branch (its scrub covers files P1 edits).

**Goal:** no personal paths, private session-note paths, internal host names or private addresses in tracked files (except `AGENTS.md` and test data); contributor-facing files.

**Edit:**
- `docs/plans/**`, `docs/research/**`, `docs/reviews/**`, `docs/benchmarks/**`, `docs/mvp-decisions.md` (scrub only; not this plan file)
- `website/src/marketing/data/embeds.test.mjs`
- `.gitignore`
- `CONTRIBUTING.md`, `CODE_OF_CONDUCT.md`, `SECURITY.md` (new)

**Steps:**

1. Run the scrub script the coordinator gives in the phase brief (it lives outside the repository, because it names what it removes) from the worktree root. It rewrites, in tracked files under `docs/` except this plan: worktree paths to repo-relative `.claude/worktrees/…`, the checkout's absolute path to repo-relative paths, the private session-notes directory to `<session-notes>/`, other home-directory paths to `~/…`, and the internal host names to neutral names. Then run the verification commands from the brief; each must print nothing.
2. Read the diff of five scrubbed files from different directories, and fix any sentence the replacement left broken (for example "in `<session-notes>/x.md`" is fine; a sentence that only made sense with the absolute path gets reworded minimally).
3. `docs/benchmarks/platform.md`, `docs/benchmarks/format.md` and `docs/benchmarks/README.md`: under the title of each, add one line: `Statam is the working name of \`cetra-format\`: \`.statam\` files are now \`.cetra\`, and \`.stpk\` packs are \`.ctpk\`. The measurements predate the rename.` (only in files that mention Statam).
4. `website/src/marketing/data/embeds.test.mjs` line 110: replace the private address (both occurrences on the line) with `192.0.2.10` (TEST-NET-1).
5. `.gitignore`: add, with a comment line `# Local agent state`:

   ```
   /.claude/settings.local.json
   /.claude/worktrees/
   ```
   Do not ignore `.cursor/` (D58 keeps `.cursor/rules`; see `docs/mvp-decisions.md` § Open).
6. `CONTRIBUTING.md` (new), in this shape (keep it under 80 lines; plain words, no decision IDs except where linked):
   - `# Contributing to cetra`; one paragraph: issues and pull requests are welcome; for a large change, open an issue first.
   - `## Build and test`: the required tools (point at `AGENTS.md` § Commands for the list), then `just check` must pass before a pull request; `just fmt` formats.
   - `## Pull requests`: small commits with a short imperative subject; a user-visible change adds a line to `CHANGELOG.md` § `[Unreleased]` and updates its page under `website/src/content/docs/docs/`; tests for every behaviour change.
   - `## Licensing of contributions` (D-RL-6): the repository is MIT by default; `crates/server/src/ee/`, `crates/token/`, `crates/saml/`, `web/src/ee/` and `tools/license/` are Elastic License 2.0; `crates/format/` is Apache-2.0 (see `LICENSE`). A contribution is licensed under the licence of the files it changes. Every commit of a pull request must carry a `Signed-off-by: Name <email>` line (`git commit -s`), certifying the [Developer Certificate of Origin 1.1](https://developercertificate.org/).
   - `## Security`: do not open a public issue; see `SECURITY.md`.
   - `## Coding agents`: agents follow `AGENTS.md`, which holds the project's rules and source-of-truth documents.
   - `## Code of conduct`: link `CODE_OF_CONDUCT.md`.
7. `CODE_OF_CONDUCT.md` (new): a short original text (about 25 lines): the project wants a welcoming and harassment-free community; expected behaviour (be respectful, assume good faith, give and take criticism of work, not people); unacceptable behaviour (harassment, insults, sexualised language or imagery, publishing others' private information, sustained disruption); scope (project spaces: issues, pull requests, discussions, and representing the project elsewhere); reporting to `hello@cetra.sh`, handled confidentially by the maintainers, who may remove content or ban contributors who break it.
8. `SECURITY.md` (new):

   ```markdown
   # Security policy

   Please report vulnerabilities privately, never in a public issue:

   - GitHub: [report a vulnerability](https://github.com/cetra-ai/cetra/security/advisories/new)
   - Email: security@cetra.sh

   We acknowledge every report and keep you informed until a fix is released. Contact details are also in [security.txt](https://cetra.sh/.well-known/security.txt).

   ## Supported versions

   Security fixes go into the latest release. Before 1.0, upgrade to the newest 0.x release to get them.
   ```

**Tests:** none. Plan-end: `just check-docs`, the website script tests (`embeds.test.mjs`).

**Done when:** the brief's verification commands print nothing; `git ls-files CONTRIBUTING.md CODE_OF_CONDUCT.md SECURITY.md` lists three files after commit. Commit.

**Commit:** `Scrub local paths and hosts from docs, add community files`

---

## Plan-end checks (the coordinator)

After every phase is merged into the plan branch, on the heavy-run host, with the nvm Node on `PATH`:

1. `cargo metadata --format-version 1 > /dev/null` (lockfile), `just openapi` (P5's wording), `just docs-gen` (skills references, CLI and SQL references).
2. `just check` in full. `just check-workflows`, `just check-packaging-lint`.
3. The scrub verification script (P7's brief) prints nothing: `$HOME` appears only in `AGENTS.md`, `CLAUDE.md` and `tools/capture/src/scrub.rs`, and no internal host name or session-notes path remains.
4. Failures go to a fix phase (an implementer with an exact brief), then the checks run again.
5. A code review (Sonnet) of the whole branch against `origin/main`; findings fixed the same way.

## User's manual steps

Not done by this plan:
- Cut 0.1.0 with the release checklist (`docs/plans/n-packaging/README.md` § Releasing): `just release-prep 0.1.0`, tag, approve environments, publish the draft.
- Re-run the rc.5 `pypi` job if PyPI should match rc.5 (optional once 0.1.0 is out).
- After 0.1.0: remove the npm `placeholder` dist-tag; mark `v0.1.0-rc.2` as a pre-release or delete it.
- Optional: open an rc.5 data directory with the 0.1.0 candidate (local and S3) before the tag.
- Land or drop the format-changing experiment plans before the tag; after it they need `FORMAT_VERSION` 2 (D-CF-10).
- The privacy policy (served by the control plane): mention the self-hosted heartbeat and its deletion route, and check the Stripe sentence against the paid plans.
- Decide on the pricing page's "half the industry usage rate" claim.
- Enable private vulnerability reporting (Settings → Security) so the SECURITY.md advisory link works.
- Merge this plan's PR close to the 0.1.0 tag: the Compose guide names `v0.1.0`, which 404s until the tag is pushed.
- Issue #303: comment and close once the nightly is green.
- Close or rebase PRs #122 and #170.
- SAML (Okta, Keycloak) and SCIM (Okta, Entra ID) interop on live tenants.
