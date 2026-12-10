# List recipes
default:
    @just --list

# Format Rust, the web and TypeScript SDK (Biome), and the Python SDK (ruff)
fmt:
    cargo fmt --all
    cargo fmt --manifest-path fuzz/Cargo.toml
    pnpm exec biome format --write .
    cd sdks/python && uv run ruff format

# Check formatting
fmt-check:
    cargo fmt --all -- --check
    cargo fmt --manifest-path fuzz/Cargo.toml -- --check

# Lint (warnings are errors)
lint:
    # `--all-targets` skips `test = false` targets (benchmarks, S3 probes); name them.
    cargo clippy --workspace --all-targets --all-features --test ingest_bench --test trace_bench --test s3_chaos --test s3_probe -- -D warnings

# The ignored tests that `just test` runs too, as a nextest filterset: the storage crash harness
# (each crash test re-runs its own test binary as the child it kills).
crash_tests := "test(=crash_tests::every_flush_hook_aborts_safely) | test(=crash_tests::every_compaction_hook_aborts_safely) | test(=crash_tests::every_deletion_hook_aborts_safely) | test(=crash_tests::every_media_hook_aborts_safely) | test(=crash_tests::every_drop_hook_aborts_safely) | test(=crash_tests::every_flush_hook_survives_a_lossy_crash) | test(=crash_tests::every_compaction_hook_survives_a_lossy_crash) | test(=crash_tests::every_deletion_hook_survives_a_lossy_crash) | test(=crash_tests::every_media_hook_survives_a_lossy_crash) | test(=crash_tests::every_drop_hook_survives_a_lossy_crash) | test(=model_tests::hook_crash::every_model_hook_crash_reads_back) | test(=crash_tests::every_retention_hook_aborts_safely) | test(=crash_tests::a_rotation_crash_reopens_with_the_acknowledged_rows)"

# Run all Rust tests: cargo-nextest runs the unit and integration tests and the crash harness,
# cargo test the doctests
test: (test-nextest "") test-crash test-doc

# The unit and integration tests with nextest. `partition` is empty for every test, or one CI
# shard as a nextest slice, e.g. `slice:2/4`. The Rust test recipes use the workspace feature
# set: `-p cetra-storage` resolves different features and rebuilds every dependency.
test-nextest partition:
    cargo nextest run --workspace --all-features {{ if partition == "" { "" } else { "--partition " + partition } }}

# The storage crash harness (ignored tests, run in parallel)
test-crash:
    cargo nextest run --workspace --all-features --run-ignored only -E '{{crash_tests}}'

# The doctests (nextest does not run them); CI runs them in rust-lint
test-doc:
    cargo test --workspace --all-features --doc

# One shard of `just test` in CI (`shard` of `total`, .github/CI.md § Rust tests): a slice of
# the unit and integration tests; the last shard also runs the crash harness. The doctests run
# in rust-lint.
test-shard shard total: (test-nextest "slice:" + shard + "/" + total)
    {{ if shard == total { "just test-crash" } else { "true" } }}

# Upload the build's compiled crates to the kache remote now, failing on any failed upload. CI
# runs it on main pushes: kache-action's own upload only warns, so a full bucket would go unseen
# (.github/CI.md § Cache cleanup).
cache-push:
    kache sync --push

# The storage model test with more cases (D-R-14), in release mode.
model cases="500":
    CETRA_MODEL_CASES={{cases}} cargo test --release --workspace --all-features -- model_tests::storage_matches_the_model

# The concurrent model stress test (track R M6), release mode. `secs` is the
# run time; CETRA_STRESS_* variables tune it (docs/plans/r-hardening/06-m6-concurrency.md).
stress secs="300":
    CETRA_STRESS_SECS={{secs}} cargo test --release --workspace --all-features -- --ignored --exact --nocapture model_tests::stress::concurrent_lanes_match_the_model

# Write a golden data directory from the current build (track R M8, D-R-29) and a golden server
# backup directory (track SF6, D-R-38): `just golden-dir 0.1.0` at a release; `just golden-dir
# scratch` to look at both.
golden-dir name:
    #!/usr/bin/env bash
    set -euo pipefail
    root="{{justfile_directory()}}"
    name="{{name}}"
    # A look (scratch, scratch-anything, no dot or slash) or a release version of digits only. An
    # rc tag gets no directory (spec 03 § 12, R8.8).
    if ! [[ "$name" =~ ^(scratch[A-Za-z0-9_-]*|[0-9]+\.[0-9]+\.[0-9]+)$ ]]; then
        echo "golden-dir: $name is not a golden directory name: use scratch (or scratch-<suffix>) for a look, or a release version X.Y.Z with digits only (no pre-release suffix, no / or ..)" >&2; exit 1
    fi
    out="$root/fixtures/storage/golden/$name"
    server_out="$root/fixtures/server/golden/$name"
    for dir in "$out" "$server_out"; do
        if [ -e "$dir" ]; then
            echo "golden-dir: $dir exists; a released directory is never rewritten. If it is a partial write that is not in RELEASES, delete it and run again." >&2; exit 1
        fi
    done
    CETRA_GOLDEN_OUT="$out" cargo test --workspace --all-features -- --ignored --exact golden_tests::write_golden_dir
    CETRA_SERVER_GOLDEN_OUT="$server_out" cargo test -p cetra-server --all-features -- --ignored --exact golden_tests::write_server_golden_dir
    case "$name" in
        scratch*) ;;
        *) echo "$name" >> "$root/fixtures/storage/golden/RELEASES" ;;
    esac

# Fetch main into origin/main with its full history, so check-golden finds the merge base (CI's rust-policy job).
fetch-main:
    git fetch --no-tags origin +refs/heads/main:refs/remotes/origin/main

# Released golden directories and RELEASES lines are never removed (spec 03 § 12, D-R-30).
# Skipped without origin/main. CETRA_GOLDEN_DROP=1 allows the clean-up at 1.0 (D-R-12).
check-golden:
    #!/usr/bin/env bash
    set -euo pipefail
    if ! git rev-parse --verify -q origin/main >/dev/null; then echo "check-golden: no origin/main, skipped"; exit 0; fi
    if [ "${CETRA_GOLDEN_DROP:-}" = 1 ]; then exit 0; fi
    base="$(git merge-base origin/main HEAD)" || { echo "check-golden: no merge base with origin/main (shallow clone?), skipped"; exit 0; }
    gone="$(git diff --no-renames --name-only --diff-filter=D "$base" -- fixtures/storage/golden fixtures/server/golden || true)"
    lines="$(git diff --no-renames --text "$base" -- fixtures/storage/golden/RELEASES | grep -E '^-[^-]' || true)"
    if [ -n "$gone$lines" ]; then
        echo "check-golden: released golden directories must stay (D-R-12):" >&2
        echo "$gone$lines" >&2; exit 1
    fi

# Resource exhaustion (track R M5, D-R-9): a full disk, a memory limit and few file descriptors.
# Needs unprivileged user namespaces, or CETRA_TEST_SMALL_FS (a small mounted filesystem).
# Ubuntu 24.04 and later restrict them with AppArmor: run
# `sudo sysctl kernel.apparmor_restrict_unprivileged_userns=0` first (until the next reboot).
resources:
    cargo test --workspace --all-features -- --ignored --test-threads=1 model_tests::resources::small_fs:: model_tests::resources::disk_full:: model_tests::resources::descriptors::

# Memory-limit runs (track R M5, D-R-9), release mode, under a systemd user scope.
resources-memory:
    cargo test --release --workspace --all-features -- --ignored --test-threads=1 --exact model_tests::resources::memory::defaults_at_the_documented_minimum model_tests::resources::memory::small_profile_at_its_minimum model_tests::resources::memory::child_sees_the_scope_limit

# The smallest memory limit a profile survives (defaults or small). Takes tens of minutes.
resources-memory-min profile="defaults":
    CETRA_MEMORY_PROFILE={{profile}} cargo test --release --workspace --all-features -- --ignored --exact --nocapture model_tests::resources::memory::minimum_memory

# The storage model test on a remote store with injected S3 faults, in release mode (R4.5).
model-s3 cases="200":
    CETRA_MODEL_S3_CASES={{cases}} CETRA_MODEL_S3_STATS=1 cargo test --release --workspace --all-features -- model_tests::storage_matches_the_model_on_s3

# S3 chaos through toxiproxy in front of an S3 endpoint (R M4). Needs
# CETRA_TEST_S3_ENDPOINT, CETRA_TEST_S3_BUCKET, AWS_ACCESS_KEY_ID,
# AWS_SECRET_ACCESS_KEY and CETRA_TEST_TOXIPROXY; see crates/storage/tests/s3_chaos.rs.
s3-chaos:
    cargo test --release --workspace --all-features --test s3_chaos -- --ignored --test-threads 1 --nocapture

# Cross-check the storage crash tests on LazyFS, which drops unsynced data at each crash (R2.12).
# Needs FUSE 3 and `user_allow_other`: tools/lazyfs/README.md. Manual, not in `just test`.
lazyfs:
    tools/lazyfs/lazyfs.sh build && tools/lazyfs/lazyfs.sh run

# Download the pinned text corpus of the storage benchmarks and soak (OpenAssistant oasst2, Apache-2.0; track R M7)
fetch-corpus:
    mkdir -p target/bench-corpus
    curl -fL --retry 3 -o target/bench-corpus/oasst2-ready-messages.jsonl.gz.part https://huggingface.co/datasets/OpenAssistant/oasst2/resolve/179dd21fc55192153d94adb0e0ce8f69e222bf75/2023-11-05_oasst2_ready.messages.jsonl.gz
    echo "a9f240c4c77aa1378364f70d37e753c07ba284e247b019d700e1947a0e5da751  target/bench-corpus/oasst2-ready-messages.jsonl.gz.part" | sha256sum --check --strict -
    mv target/bench-corpus/oasst2-ready-messages.jsonl.gz.part target/bench-corpus/oasst2-ready-messages.jsonl.gz

# Storage soak (D-R-11). Needs CETRA_SOAK_DIR and CETRA_SOAK_OUT; see crates/storage/tests/it/soak.rs
soak:
    RUST_MIN_STACK=33554432 cargo test --release -p cetra-storage --all-features --test it -- --ignored --nocapture --exact soak::soak

# Plots of a soak run's samples into <out>/plots
soak-plot out:
    cd tools/soak && uv run --locked python plot.py {{absolute_path(out)}}

# Lint and type-check the soak plot script (not part of `just check`)
check-soak-plot:
    cd tools/soak && uv sync --locked && uv run ruff format --check && uv run ruff check && uv run mypy plot.py

# Deep metamorphic equivalence and SQLancer TLP sweep of `cetra-query` (track QE M9), release mode.
metamorphic cases="1000":
    CETRA_METAMORPHIC_CASES={{cases}} cargo test --release -p cetra-query --all-features --test verify -- metamorphic:: --nocapture

# Differential SQL test of `cetra-query` against DuckDB (track QE M9, not part of `just check`).
sql-diff cases="2000" seed="0":
    cargo build --release -p cetra-sql-diff
    cd tools/sql-diff/py && uv run --locked python diff_runner.py --cetra-bin "${CARGO_TARGET_DIR:-{{justfile_directory()}}/target}/release/cetra-sql-diff" --cases {{cases}} --seed {{seed}} --slt

# Lint, type-check, unit-test, and smoke-diff `tools/sql-diff` (not part of `just check`).
check-sql-diff:
    cargo build -p cetra-sql-diff
    cd tools/sql-diff/py && uv sync --locked && uv run ruff format --check && uv run ruff check && uv run mypy diff_runner.py dialect.py test_dialect.py && uv run python -m unittest discover -s . -p "test_*.py" && uv run python diff_runner.py --cetra-bin "${CARGO_TARGET_DIR:-{{justfile_directory()}}/target}/debug/cetra-sql-diff" --cases 50 --seed 1 --slt

# Run columnar format benchmarks (`suite`: core|external|lance|peak_mem|all; `mode`: local|r2-direct|r2-cache)
bench-format suite="core" mode="local":
    #!/usr/bin/env bash
    set -euo pipefail
    unset STATAM_SWE_DIR STATAM_OASST2 CETRA_PACK_POSTING_MODE || true
    export STATAM_BENCH_SCALE="${STATAM_BENCH_SCALE:-full}"
    case "{{mode}}" in
        local)
            unset STATAM_REAL_S3 STATAM_S3_ONLY CETRA_ASYNC_READER || true
            ;;
        r2-direct)
            export STATAM_REAL_S3=direct STATAM_S3_ONLY=1 CETRA_ASYNC_READER=1
            ;;
        r2-cache)
            export STATAM_REAL_S3=readcache STATAM_S3_ONLY=1
            unset CETRA_ASYNC_READER || true
            ;;
        *)
            echo "bench-format: unknown mode '{{mode}}' (expected local|r2-direct|r2-cache)" >&2; exit 1
            ;;
    esac
    bins=()
    case "{{suite}}" in
        core) bins=(core_bench) ;;
        external) bins=(external_bench) ;;
        lance) bins=(lance_suites_bench) ;;
        peak_mem) bins=(peak_mem_bench) ;;
        all) bins=(core_bench external_bench lance_suites_bench) ;;
        *) echo "bench-format: unknown suite '{{suite}}' (expected core|external|lance|peak_mem|all)" >&2; exit 1 ;;
    esac
    target_dir="${CARGO_TARGET_DIR:-tools/bench/format/target}"
    build_args=()
    for b in "${bins[@]}"; do build_args+=(--bin "$b"); done
    cargo build --release --manifest-path tools/bench/format/Cargo.toml "${build_args[@]}"
    for b in "${bins[@]}"; do
        "$target_dir/release/$b"
    done

# Run cetra-storage benchmarks (`which`: ingest|trace|all)
bench-storage which="all":
    #!/usr/bin/env bash
    set -euo pipefail
    root="{{justfile_directory()}}"
    case "{{which}}" in
        ingest)
            CETRA_INGEST_BENCH_DIR="${CETRA_INGEST_BENCH_DIR:-$root/target/bench-data/ingest}" \
                cargo test --release -p cetra-storage --test ingest_bench -- --ignored --nocapture
            ;;
        trace)
            CETRA_TRACE_BENCH_DIR="${CETRA_TRACE_BENCH_DIR:-$root/target/bench-data/trace}" \
                cargo test --release -p cetra-storage --test trace_bench -- --ignored --nocapture
            ;;
        all)
            CETRA_INGEST_BENCH_DIR="${CETRA_INGEST_BENCH_DIR:-$root/target/bench-data/ingest}" \
                cargo test --release -p cetra-storage --test ingest_bench -- --ignored --nocapture
            CETRA_TRACE_BENCH_DIR="${CETRA_TRACE_BENCH_DIR:-$root/target/bench-data/trace}" \
                cargo test --release -p cetra-storage --test trace_bench -- --ignored --nocapture
            ;;
        *)
            echo "bench-storage: unknown target '{{which}}' (expected ingest|trace|all)" >&2; exit 1
            ;;
    esac

# Run a fast local cetra serve benchmark smoke test
bench-platform-smoke spans="200":
    uv --project tools/bench/platform/driver run --frozen python tools/bench/platform/driver/bench.py smoke cetra --spans {{spans}}

# Compare two or more git refs across benchmark suites (isolated worktrees + target dirs)
bench-compare base head suites="format-local,storage":
    uv --project tools/bench/platform/driver run --frozen python tools/bench/compare.py --refs {{base}} {{head}} --suites {{suites}}

# Lint, type-check, and unit-test benchmark tooling (manual, like check-soak-plot, not in `just check`)
check-bench:
    cargo fmt --manifest-path tools/bench/format/Cargo.toml -- --check
    uv --project tools/bench/platform/driver run --frozen ruff format --check --config tools/bench/platform/driver/pyproject.toml tools/bench/platform/driver tools/bench/compare.py tools/bench/test_compare.py
    uv --project tools/bench/platform/driver run --frozen ruff check --config tools/bench/platform/driver/pyproject.toml tools/bench/platform/driver tools/bench/compare.py tools/bench/test_compare.py
    uv --directory tools/bench/platform/driver run --frozen mypy
    uv --project tools/bench/platform/driver run --frozen mypy --strict tools/bench/compare.py tools/bench/test_compare.py
    uv --project tools/bench/platform/driver run --frozen python -m unittest discover -s tools/bench/platform/driver -p 'test_*.py'
    PYTHONPATH=tools/bench uv --project tools/bench/platform/driver run --frozen python -m unittest test_compare

# Write the fuzz seed corpus from the test fixtures (track R M3)
fuzz-seed:
    cargo test --workspace --all-features -- --ignored --exact fuzz_entry::tests::write_seed_corpus

# The fuzzing toolchain, updated by hand like rust-toolchain.toml (track R M3)
fuzz_toolchain := "nightly-2026-11-03"
fuzz_targets := "wal_record wal_replay parquet_file read_cache_block catalog_rows filter_dsl otlp_http_protobuf otlp_http_json otlp_grpc saml_response saml_metadata saml_assertion column_frame query_expr sql cetra_file"

# Install the fuzzing toolchain and cargo-fuzz (track R M3)
# Install the fuzzing toolchain (track R M3); CI installs cargo-fuzz with taiki-e instead
fuzz-toolchain:
    rustup toolchain install {{fuzz_toolchain}} --profile minimal

# Install the fuzzing toolchain and cargo-fuzz (track R M3)
fuzz-tools: fuzz-toolchain
    cargo install cargo-fuzz --version 0.13.2 --locked

# Write fuzz/Cargo.lock: the root lock's versions, plus the exact libfuzzer-sys pin
fuzz-lock:
    cp Cargo.lock fuzz/Cargo.lock
    cargo metadata --manifest-path fuzz/Cargo.toml --format-version 1 > /dev/null

# The host triple. cargo-fuzz defaults to the target it was itself built for, so a prebuilt
# (musl) cargo-fuzz would build for musl, which the sanitizer rejects.
_fuzz-host:
    @rustc -vV | sed -n 's/^host: //p'

# Fuzz one target for `secs` seconds; new inputs go into its committed corpus
fuzz target secs="60": fuzz-lock
    cargo +{{fuzz_toolchain}} fuzz run --target "$(just _fuzz-host)" {{target}} fuzz/corpus/{{target}} -- -max_total_time={{secs}} -rss_limit_mb=4096 -timeout=30 -max_len=$(just _fuzz-max-len {{target}})

# Fuzz one target for CI: new inputs go to target/fuzz-new/<target>, so the checkout stays clean
fuzz-ci target secs: fuzz-lock
    mkdir -p target/fuzz-new/{{target}}
    cargo +{{fuzz_toolchain}} fuzz run --target "$(just _fuzz-host)" {{target}} target/fuzz-new/{{target}} fuzz/corpus/{{target}} -- -max_total_time={{secs}} -rss_limit_mb=4096 -timeout=30 -max_len=$(just _fuzz-max-len {{target}})

# Fuzz every target in turn; fails if any target crashed
fuzz-all secs="60":
    #!/usr/bin/env bash
    set -uo pipefail
    rc=0
    for target in {{fuzz_targets}}; do just fuzz "$target" {{secs}} || rc=1; done
    exit "$rc"

# Minimize every corpus, then fit the 2 MiB and file-count budgets by dropping the largest files
fuzz-cmin: fuzz-lock
    #!/usr/bin/env bash
    set -euo pipefail
    for target in {{fuzz_targets}}; do
        dir="fuzz/corpus/$target"
        cargo +{{fuzz_toolchain}} fuzz cmin --target "$(just _fuzz-host)" "$target" "$dir" -- -max_len="$(just _fuzz-max-len "$target")"
        dropped=0
        while [ "$(du -sb "$dir" | cut -f1)" -gt 2097152 ]; do
            rm -- "$dir/$(ls -S "$dir" | head -n 1)"
            dropped=$((dropped + 1))
        done
        max_files="$(just _fuzz-max-files "$target")"
        while [ "$(find "$dir" -type f | wc -l)" -gt "$max_files" ]; do
            rm -- "$dir/$(ls -S "$dir" | head -n 1)"
            dropped=$((dropped + 1))
        done
        if [ "$dropped" -gt 0 ]; then
            echo "$target: dropped $dropped largest files to fit the budgets" >&2
        fi
    done

# The largest input a target takes, in bytes (libFuzzer's default is too small for Parquet)
[private]
_fuzz-max-len target:
    #!/usr/bin/env bash
    case "{{target}}" in
        parquet_file|cetra_file) echo 1048576 ;;
        wal_replay|otlp_http_protobuf|otlp_http_json|otlp_grpc|saml_response|saml_metadata|saml_assertion) echo 262144 ;;
        *) echo 65536 ;;
    esac

# The file-count budget of a target's corpus, so its stable replay stays under 10 s in debug
[private]
_fuzz-max-files target:
    #!/usr/bin/env bash
    case "{{target}}" in
        parquet_file|filter_dsl|catalog_rows|sql|cetra_file) echo 300 ;;
        *) echo 2000 ;;
    esac

# Open or update the one open `nightly` issue for a failed nightly run (RUN_URL from the environment)
nightly-issue:
    #!/usr/bin/env bash
    set -euo pipefail
    gh label create nightly --force --description "A nightly run failed"
    number="$(gh issue list --label nightly --state open --json number --jq '.[0].number // empty')"
    if [ -n "$number" ]; then
        gh issue comment "$number" --body "Nightly failed again: $RUN_URL"
    else
        gh issue create --title "Nightly run failed" --label nightly --body "Nightly run failed: $RUN_URL"
    fi

# Opt-in live provider tests. Ignored by `just check` (D167).
eval-live:
    cargo test -p cetra-eval --test live -- --ignored --test-threads 1

# Supply-chain checks: advisories, bans, licences, sources (D-P-3), for the root graph and the fuzz graph (track R M3). The release workflow runs it before publishing (D196)
deny: fuzz-lock
    cargo deny check advisories bans licenses sources
    cargo deny --manifest-path fuzz/Cargo.toml check advisories bans licenses sources

# The checks that only change when the dependencies do: bans, licences, sources (D196). In `check-rust`; advisories run nightly
deny-policy: fuzz-lock
    cargo deny check bans licenses sources
    cargo deny --manifest-path fuzz/Cargo.toml check bans licenses sources

# Debug build
build:
    cargo build --workspace

# Build the web UI, then the release binary with the UI embedded (D-G-18)
build-release: js-install
    pnpm --dir web run build
    cargo build --release -p cetra-cli

# Build the release binary and check that the UI is embedded (D-G-37)
check-release: build-release
    ./target/release/cetra version | grep -qx 'ui: embedded'

# Run the binary with arguments, e.g. `just run --version`
run *args:
    cargo run -p cetra-cli -- {{args}}

# Rust checks: format, lint, tests, licence headers, format boundary, golden directories, cargo deny's bans, licences and sources (D196)
check-rust: fmt-check lint test check-ee check-format-boundary check-golden deny-policy

# Install JS dependencies from the lockfile
js-install:
    pnpm install --frozen-lockfile

# Web UI checks: lint, types, tests, production build
check-web: js-install
    pnpm --dir web run check

# The web checks without the tests (API types, Biome, types, production build); CI's `web` job
check-web-static: js-install
    pnpm --dir web run check:static

# One shard of the web tests in CI (`shard` of `total`, vitest --shard; .github/CI.md § Web tests)
test-web-shard shard total: js-install
    pnpm --dir web run test --shard={{shard}}/{{total}}

# Python SDK checks: format, lint, types, tests
check-py:
    cd sdks/python && uv sync --locked && uv run ruff format --check && uv run ruff check && uv run mypy && uv run pytest

# TypeScript SDK checks: lint, types, tests, package
check-ts: js-install
    pnpm --dir sdks/typescript run check

# The cetra-cli package: lint, types, build, tests, package lint (D-AO-2)
check-cli-js: js-install
    pnpm --dir node-cli run check

# The standalone agentwaste package: lint, types, build, tests, package lint
check-agentwaste: js-install
    pnpm --dir agentwaste run check

# Documentation site checks: lint, script tests, types, content checks, build with link validation (D-W-13)
check-docs: js-install
    pnpm --dir website run check

# Rewrite the docs' UI screenshots from the web UI on its mocks (D-W-12). Needs Chromium:
# `pnpm --dir website exec playwright install chromium` once. Optional: shot names.
docs-screenshots *names: js-install
    cd website && node scripts/screenshots.mjs {{names}}

# Every check (D79); must pass before every commit
check: check-rust check-web check-py check-ts check-cli-js check-agentwaste check-docs

# Build the web, run the Rust e2e tests with the UI embedded, then the SDK suites against a real server (D-G-20, D-G-18)
e2e: js-install
    pnpm --dir web run build
    E2E_REQUIRE_UI=1 cargo test --workspace --all-features --test e2e
    bash tools/e2e/run.sh
    ./target/debug/cetra version | grep -qx 'ui: embedded'

# Fail if the working tree changed (generated files, snapshot or fixture writes)
assert-clean:
    git status --porcelain --untracked-files=all
    git diff --exit-code
    test -z "$(git status --porcelain --untracked-files=all)"

# Install a packed TypeScript SDK into a scratch project and load it from ESM and CommonJS
ts-smoke tarball:
    #!/usr/bin/env bash
    set -euo pipefail
    tarball="$(realpath '{{tarball}}')"
    expected="$(tar -xOzf "$tarball" package/package.json | node -p 'JSON.parse(require("fs").readFileSync(0, "utf8")).version')"
    dir="$(mktemp -d)"
    trap 'rm -rf "$dir"' EXIT
    cd "$dir"
    npm init -y >/dev/null
    # The SDK's dependencies come from npm, with no lockfile. Hold them to the 7-day age gate that
    # pnpm's minimumReleaseAge applies to the repo (D74); npm 10, shipped with Node 22.12, supports --before.
    before="$(node -p 'new Date(Date.now() - 7*24*3600*1000).toISOString()')"
    npm install --no-audit --no-fund --ignore-scripts --before "$before" "$tarball" >/dev/null
    EXPECTED="$expected" node --input-type=module -e 'import { VERSION } from "@cetra-ai/sdk"; if (VERSION !== process.env.EXPECTED) { console.error(`ESM: VERSION ${VERSION}`); process.exit(1); }'
    EXPECTED="$expected" node -e 'const { VERSION } = require("@cetra-ai/sdk"); if (VERSION !== process.env.EXPECTED) { console.error(`CJS: VERSION ${VERSION}`); process.exit(1); }'
    echo "cetra ${expected} loads from ESM and CommonJS on Node $(node --version)"

# Install a packed cetra-cli into a scratch project and check that its bin prints the tarball's version (D-AO-2)
cli-smoke tarball:
    #!/usr/bin/env bash
    set -euo pipefail
    tarball="$(realpath '{{tarball}}')"
    expected="$(tar -xOzf "$tarball" package/package.json | node -p 'JSON.parse(require("fs").readFileSync(0, "utf8")).version')"
    dir="$(mktemp -d)"
    trap 'rm -rf "$dir"' EXIT
    cd "$dir"
    npm init -y >/dev/null
    # The same 7-day age gate as ts-smoke (D74); npm 10, shipped with Node 22.12, supports --before.
    before="$(node -p 'new Date(Date.now() - 7*24*3600*1000).toISOString()')"
    npm install --no-audit --no-fund --ignore-scripts --before "$before" "$tarball" >/dev/null
    actual="$(node_modules/.bin/cetra-cli --version)"
    if [ "$actual" != "$expected" ]; then
        echo "cetra-cli --version prints $actual, not $expected" >&2
        exit 1
    fi
    echo "cetra-cli ${expected} runs on Node $(node --version)"

# Install a packed agentwaste into a scratch project and check --version, --help, and empty --json
agentwaste-smoke tarball:
    #!/usr/bin/env bash
    set -euo pipefail
    tarball="$(realpath '{{tarball}}')"
    expected="$(tar -xOzf "$tarball" package/package.json | node -p 'JSON.parse(require("fs").readFileSync(0, "utf8")).version')"
    dir="$(mktemp -d)"
    trap 'rm -rf "$dir"' EXIT
    cd "$dir"
    npm init -y >/dev/null
    # The same 7-day age gate as ts-smoke (D74); npm 10, shipped with Node 22.12, supports --before.
    before="$(node -p 'new Date(Date.now() - 7*24*3600*1000).toISOString()')"
    npm install --no-audit --no-fund --ignore-scripts --before "$before" "$tarball" >/dev/null
    actual="$(node_modules/.bin/agentwaste --version)"
    if [ "$actual" != "$expected" ]; then
        echo "agentwaste --version prints $actual, not $expected" >&2
        exit 1
    fi
    help_out="$(node_modules/.bin/agentwaste --help 2>&1)"
    if [[ "$help_out" != *"Usage: agentwaste [options]"* ]]; then
        echo "agentwaste --help missing Usage: agentwaste [options]" >&2
        exit 1
    fi
    mkdir -p "$dir/empty"
    env -u CLAUDE_CONFIG_DIR -u CODEX_HOME -u XDG_DATA_HOME -u XDG_CONFIG_HOME -u APPDATA \
        -u ANTIGRAVITY_HOME -u PI_CODING_AGENT_DIR -u PI_CODING_AGENT_SESSION_DIR \
        -u OPENCLAW_STATE_DIR -u CLINE_DATA_DIR -u COPILOT_HOME -u GOOSE_PATH_ROOT \
        -u KIMI_DATA_DIR -u KIMI_CODE_HOME HOME="$dir/empty" node_modules/.bin/agentwaste --json \
        | node -e 'const d = JSON.parse(require("fs").readFileSync(0, "utf8")); if (d.totalTurns !== 0) { console.error("expected totalTurns === 0, got", d.totalTurns); process.exit(1); }'
    echo "agentwaste ${expected} runs on Node $(node --version)"

# Lint GitHub Actions workflows (actionlint) and audit them for security issues (zizmor)
check-workflows:
    actionlint
    zizmor --offline .github

# RustSec advisories only; run weekly by CI
deny-advisories: fuzz-lock
    cargo deny check advisories
    cargo deny --manifest-path fuzz/Cargo.toml check advisories

# Check the ee licence files and SPDX headers (D-P-2)
check-ee:
    #!/usr/bin/env bash
    set -euo pipefail
    expected=6448026f2e06ab3da9ed8ddda686694bba37179e88db92dea6d4aab516c957ea
    header='// SPDX-License-Identifier: Elastic-2.0'
    status=0
    for dir in crates/server/src/ee web/src/ee tools/license crates/token crates/saml; do
        if [ ! -f "$dir/LICENSE" ]; then
            echo "$dir/LICENSE is missing"
            status=1
        elif [ "$(sha256sum "$dir/LICENSE" | cut -d' ' -f1)" != "$expected" ]; then
            echo "$dir/LICENSE is not the Elastic License 2.0 text"
            status=1
        fi
        while IFS= read -r -d '' file; do
            if [ "$(head -n 1 "$file")" != "$header" ]; then
                echo "$file: the first line must be '$header'"
                status=1
            fi
        done < <(find "$dir" -type f \( -name '*.rs' -o -name '*.ts' -o -name '*.tsx' \) -print0)
    done
    while IFS= read -r file; do
        case "$file" in
            crates/server/src/ee/*|web/src/ee/*|tools/license/*|crates/token/*|crates/saml/*) ;;
            *) echo "$file: Elastic-2.0 header outside an ee directory"; status=1 ;;
        esac
    done < <(git grep -l -F 'SPDX-License-Identifier: Elastic-2.0' -- '*.rs' '*.ts' '*.tsx' || true)
    exit "$status"

# Check cetra-format Apache-2.0 boundary, zero workspace deps, and zero arrow in default-feature cetra-cli (D-CF-3, D-ST-1)
check-format-boundary:
    #!/usr/bin/env bash
    set -euo pipefail
    grep -q 'Apache License' crates/format/LICENSE
    grep -q 'Version 2.0' crates/format/LICENSE
    test -s crates/format/NOTICE
    grep -q '^license = "Apache-2.0"$' crates/format/Cargo.toml
    grep -q '^publish = true$' crates/format/Cargo.toml
    grep -q '^rust-version = "1.88"$' crates/format/Cargo.toml
    ws_tree=$(cargo tree --locked -p cetra-format --edges normal,build --prefix none)
    ws_deps=$(printf '%s\n' "$ws_tree" | awk '{print $1}' | grep -E '^cetra-' | grep -vx 'cetra-format' || true)
    if [ -n "$ws_deps" ]; then
      echo "cetra-format must not depend on workspace crates: $ws_deps" >&2
      exit 1
    fi
    ee_files=$(git grep -l 'SPDX-License-Identifier: Elastic-2.0' -- crates/format/ || true)
    if [ -n "$ee_files" ]; then
      echo "Elastic-2.0 file found inside crates/format/: $ee_files" >&2
      exit 1
    fi
    cli_tree=$(cargo tree --locked -p cetra-cli --edges normal --prefix none)
    cli_arrow=$(printf '%s\n' "$cli_tree" | awk '{print $1}' | grep -E '^(arrow|flatbuffers)(-|$)' || true)
    if [ -n "$cli_arrow" ]; then
      echo "cetra-cli default features must not pull arrow or flatbuffers crates (D-ST-1): $cli_arrow" >&2
      exit 1
    fi
    native_tree=$(cargo tree --locked -p cetra-format --edges normal --prefix none)
    native_ruzstd=$(printf '%s\n' "$native_tree" | awk '{print $1}' | grep -x 'ruzstd' || true)
    if [ -n "$native_ruzstd" ]; then
      echo "cetra-format must not pull ruzstd on native targets (wasm32-only decoder)" >&2
      exit 1
    fi
    native_arrow=$(printf '%s\n' "$native_tree" | awk '{print $1}' | grep -E '^(arrow|flatbuffers)(-|$)' || true)
    if [ -n "$native_arrow" ]; then
      echo "cetra-format default features must not pull arrow or flatbuffers crates (D-CF-7): $native_arrow" >&2
      exit 1
    fi
    arrow_tree=$(cargo tree --locked -p cetra-format --features arrow --edges normal --prefix none)
    arrow_umbrella=$(printf '%s\n' "$arrow_tree" | awk '{print $1}' | grep -E '^(arrow|parquet)$' || true)
    if [ -n "$arrow_umbrella" ]; then
      echo "cetra-format's arrow feature must depend on arrow-{array,buffer,data,ipc,schema}, never the umbrella arrow or parquet (D-CF-7): $arrow_umbrella" >&2
      exit 1
    fi
    object_store_tree=$(cargo tree --locked -p cetra-format --features object_store --edges normal --prefix none)
    object_store_cloud=$(printf '%s\n' "$object_store_tree" | awk '{print $1}' | grep -E '^(tokio|reqwest|walkdir|rustls)(-|$)' || true)
    if [ -n "$object_store_cloud" ]; then
      echo "cetra-format's object_store feature must not pull tokio, reqwest, walkdir or rustls (00-design.md § 2.1): $object_store_cloud" >&2
      exit 1
    fi

# Install the Rust 1.88.0 MSRV toolchain (and its wasm32 target) for cetra-format checks.
format-msrv-toolchain:
    rustup toolchain install 1.88.0 --profile minimal --no-self-update
    rustup target add --toolchain 1.88.0 wasm32-unknown-unknown

# Install the wasm32 target used by the read-only cetra-format build.
format-wasm-toolchain:
    rustup target add wasm32-unknown-unknown

# Check cetra-format compiles cleanly on its published MSRV (Rust 1.88.0), native and wasm32 read-only.
check-format-msrv:
    RUSTFLAGS="" cargo +1.88.0 check --locked -p cetra-format --lib --tests
    RUSTFLAGS="" cargo +1.88.0 check --locked -p cetra-format --no-default-features --lib
    RUSTFLAGS="" cargo +1.88.0 check --locked -p cetra-format --features object_store --lib --tests
    RUSTFLAGS="" cargo +1.88.0 check --locked -p cetra-format --no-default-features --features object_store --lib
    RUSTFLAGS="" cargo +1.88.0 check --locked --target wasm32-unknown-unknown -p cetra-format --no-default-features --lib
    RUSTFLAGS="" cargo +1.88.0 check --locked -p cetra-format --features arrow --lib --tests
    RUSTFLAGS="" cargo +1.88.0 check --locked -p cetra-format --no-default-features --features arrow --lib
    RUSTFLAGS="" cargo +1.88.0 check --locked -p cetra-format --features arrow,object_store --lib --tests
    RUSTFLAGS="" cargo +1.88.0 check --locked --target wasm32-unknown-unknown -p cetra-format --no-default-features --features arrow --lib
    RUSTFLAGS="" cargo +1.88.0 check --locked -p cetra-format --no-default-features --features arrow,object_store --lib
    RUSTFLAGS="" cargo +1.88.0 check --locked --target wasm32-unknown-unknown -p cetra-format --no-default-features --features arrow,object_store --lib

# Check cetra-format's read-only wasm32 build and its native no-write build with warnings denied.
check-format-wasm:
    RUSTFLAGS="-D warnings" cargo check --locked --target wasm32-unknown-unknown -p cetra-format --no-default-features --lib
    RUSTFLAGS="-D warnings" cargo check --locked -p cetra-format --no-default-features --lib
    RUSTFLAGS="-D warnings" cargo check --locked --target wasm32-unknown-unknown -p cetra-format --no-default-features --features arrow --lib
    RUSTFLAGS="-D warnings" cargo check --locked -p cetra-format --no-default-features --features arrow --lib
    RUSTFLAGS="-D warnings" cargo check --locked --target wasm32-unknown-unknown -p cetra-format --no-default-features --features arrow,object_store --lib
    RUSTFLAGS="-D warnings" cargo check --locked -p cetra-format --no-default-features --features arrow,object_store --lib

# Re-sign fixtures/license/payloads with the dev key (D-P-6)
license-fixtures:
    cargo run -q -p cetra-license-tool -- fixtures

# Web dev server with mocked API (fixtures/api)
web-dev: js-install
    pnpm --dir web run dev

# Web dev server proxied at the real API (no mocks)
web-dev-server: js-install
    pnpm --dir web run dev:server

# Documentation site dev server on http://localhost:4321
docs-dev: js-install
    pnpm --dir website run dev

# Needs CLOUDFLARE_API_TOKEN and CLOUDFLARE_ACCOUNT_ID (or a `wrangler login`); the
# last line printed is `url=<deployed URL>`.
# Build the site and deploy it to the `cetra-site` Worker: `main` is production, `pr-<number>` a Preview (D-W-3)
docs-deploy branch: js-install
    #!/usr/bin/env bash
    set -euo pipefail
    pnpm --dir website run build
    case "{{branch}}" in
      main) out="$(pnpm --dir website exec wrangler deploy)" ;;
      pr-[0-9]*) out="$(pnpm --dir website exec wrangler preview --name "{{branch}}")" ;;
      *) echo "branch must be main or pr-<number>, not {{branch}}" >&2; exit 1 ;;
    esac
    echo "$out"
    if [ "{{branch}}" = main ]; then
      url="https://cetra.sh"
    else
      url="$(grep -oE 'https://{{branch}}-cetra-site\.[a-z0-9-]+\.workers\.dev' <<<"$out" | head -n1)"
      test -n "$url" || { echo "no workers.dev URL in the wrangler output" >&2; exit 1; }
    fi
    echo "url=$url/"

# Post or update the PR comment that carries a Preview's URL: one comment per `key`, edited on
# every push. Needs GH_TOKEN (pull-requests: write), REPO and PR; the deploy workflows run it.
preview-comment key body:
    #!/usr/bin/env bash
    set -euo pipefail
    marker="<!-- preview:{{key}} -->"
    body="$(printf '%s\n%s' "$marker" "{{body}}")"
    id="$(gh api --paginate "repos/$REPO/issues/$PR/comments" \
      --jq ".[] | select(.user.login == \"github-actions[bot]\" and (.body | startswith(\"$marker\"))) | .id" | head -n1)"
    if [ -n "$id" ]; then
      gh api -X PATCH "repos/$REPO/issues/comments/$id" -f body="$body" > /dev/null
    else
      gh api "repos/$REPO/issues/$PR/comments" -f body="$body" > /dev/null
    fi

# Needs CLOUDFLARE_API_TOKEN and CLOUDFLARE_ACCOUNT_ID (or a `wrangler login`); the
# last line printed is `url=<deployed URL>`.
# Build the web UI on its mocks and deploy it to the `cetra-web-demo` Worker: `main` is production, `pr-<number>` a Preview (D-C-22)
web-demo-deploy branch: js-install
    #!/usr/bin/env bash
    set -euo pipefail
    case "{{branch}}" in
      main | pr-[0-9]*) ;;
      *) echo "branch must be main or pr-<number>, not {{branch}}" >&2; exit 1 ;;
    esac
    pnpm --dir web run build:demo
    test -f web/dist-demo/mockServiceWorker.js || { echo "the demo build has no mockServiceWorker.js" >&2; exit 1; }
    if [ "{{branch}}" = main ]; then
      out="$(pnpm --dir web exec wrangler deploy)"
    else
      out="$(pnpm --dir web exec wrangler preview --name "{{branch}}")"
    fi
    echo "$out"
    if [ "{{branch}}" = main ]; then
      url="$(grep -oE 'https://cetra-web-demo\.[a-z0-9-]+\.workers\.dev' <<<"$out" | head -n1)"
    else
      url="$(grep -oE 'https://{{branch}}-cetra-web-demo\.[a-z0-9-]+\.workers\.dev' <<<"$out" | head -n1)"
    fi
    test -n "$url" || { echo "no workers.dev URL in the wrangler output" >&2; exit 1; }
    echo "url=$url/"

# Check the docs site's external links (D-W-13); needs lychee 0.24.2 and builds the site first.
# Root-relative links resolve in website/dist. The https://cetra.sh/ URLs (canonical links) are
# skipped: starlight-links-validator checks the site's own pages during the build.
docs-links: js-install
    pnpm --dir website run build
    # website/dist/demo holds the prerendered demo embeds, whose links are in-app routes.
    lychee --no-progress --max-concurrency 8 --accept 200,206,429 --root-dir "$PWD/website/dist" --exclude '^http://localhost' --exclude '^https://cetra\.sh/' --exclude-path website/dist/docs/reference/api --exclude-path website/dist/demo 'website/dist/**/*.html'

# Regenerate crates/server/openapi.json and web/src/api/schema.gen.ts
openapi: js-install
    CETRA_OPENAPI_WRITE=1 cargo test -p cetra-server --test openapi -- contract_file_is_up_to_date
    pnpm --dir web run gen:api

# Regenerate the generated docs pages (D-W-7): the CLI and SQL schema references, and the skill references (D-AO-8)
docs-gen: js-install
    CETRA_DOCS_WRITE=1 cargo test -p cetra-cli cli_reference_is_up_to_date
    CETRA_DOCS_WRITE=1 cargo test -p cetra-server sql_schema_reference_is_up_to_date
    cd website && CETRA_DOCS_WRITE=1 node scripts/skill-references.mjs

# Copy the agent skill and its plugin manifests into a checkout of cetra-ai/skills (D-AO-9); --push commits and pushes
skills-mirror dest *flags:
    tools/skills/mirror.sh "{{dest}}" {{flags}}

# Regenerate fixtures/api responses and manifest
api-examples:
    CETRA_API_EXAMPLES_WRITE=1 cargo test -p cetra-server --lib api_examples::examples_are_up_to_date

# Validate OTLP fixtures
fixtures-check:
    cargo test -p cetra-otel --test fixtures

# Rewrite OTLP fixtures in canonical JSON formatting
fixtures-fmt:
    CETRA_FIXTURES_FMT=1 cargo test -p cetra-otel --test fixtures -- canonical_formatting

# Rewrite expected.json from the normalizer. Review the diff before committing.
fixtures-bless:
    CETRA_BLESS=1 cargo test -p cetra-otel --test golden

# Regenerate the built-in price snapshot from a downloaded LiteLLM JSON (D104).
# Download model_prices_and_context_window.json from
# https://github.com/BerriAI/litellm/blob/main/model_prices_and_context_window.json
# by hand. This recipe does not fetch it.
prices-update litellm_json:
    CETRA_LITELLM_JSON={{litellm_json}} cargo test -p cetra-otel --test prices -- refresh
    pnpm --dir node-cli run gen:prices

# Fixture capture

# Fetch the pinned gateway binaries (Temporal CLI, Bifrost, aigw, Envoy), the JDK, Maven and the
# .NET SDK into target/capture-tools, and build the Java and .NET capture scenarios (online)
capture-tools:
    bash tools/capture/fetch-tools.sh

# Capture OTLP fixtures from real instrumentations (tools/capture), e.g. `just capture openinference/openai-chat-tool`.
# Runs in a network namespace with only loopback (D-IN-26 item 11): no capture reaches the internet.
# /root is a throwaway tmpfs inside it, where envoy-gateway's certgen writes (aigw, Amendment A point 7).
capture +cases: capture-tools capture-py-sync capture-ts-sync
    {{just_executable()}} _capture-namespace {{cases}}

# The capture run in a private network namespace (Amendment B point 6). Builds cetra-capture outside
# the namespace, probes that the namespace works (its own stderr is printed on failure), then runs
# `cetra-capture run ARGS` inside it with loopback up.
[private]
_capture-namespace +args:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo build -q -p cetra-capture
    unshare --user --map-root-user --net --mount sh -c 'command -v ip >/dev/null && ip link set lo up && mount -t tmpfs tmpfs /root' || { echo "captures need unprivileged user namespaces, ip (iproute2) and a tmpfs mount on /root: see AGENTS.md" >&2; exit 1; }
    # /root is a throwaway tmpfs: envoy-gateway's certgen writes to the passwd home of uid 0, which
    # is /root whatever HOME says (Amendment A point 7). It is not mounted when HOME is /root or
    # inside it, because the mount would hide HOME.
    mount_root=''
    case "${HOME:-}" in /root|/root/*) ;; *) mount_root='mount -t tmpfs tmpfs /root && ' ;; esac
    UV_OFFLINE=1 CARGO_NET_OFFLINE=true unshare --user --map-root-user --net --mount sh -c "ip link set lo up && ${mount_root}exec cargo run -q -p cetra-capture -- run \"\$@\"" sh {{args}}

# Recapture every scenario
capture-all: capture-tools capture-py-sync capture-ts-sync
    {{just_executable()}} _capture-namespace --all

# Install the capture harness package (tools/capture/harness)
capture-harness-sync:
    cd tools/capture/harness && uv sync --locked

# Install the Python capture project (tools/capture/py)
capture-py-sync:
    cd tools/capture/py && uv sync --locked

# Install the TypeScript capture project (tools/capture/ts)
capture-ts-sync:
    pnpm --dir tools/capture/ts install --frozen-lockfile

# Lint and type-check the capture scenarios, then recapture every scenario and compare (timing excluded)
check-capture: capture-tools capture-harness-sync capture-py-sync capture-ts-sync
    cd tools/capture/harness && uv run ruff format --check && uv run ruff check && uv run mypy
    cd tools/capture/py && uv run ruff format --check && uv run ruff check && uv run mypy
    for env in tools/capture/envs/*/; do [ -d "${env}scenarios" ] || continue; (cd "$env" && uv run --locked ruff format --check && uv run --locked ruff check && uv run --locked mypy) || exit 1; done
    pnpm --dir tools/capture/ts run typecheck
    pnpm exec biome check tools/capture/ts
    {{just_executable()}} _capture-namespace --all --check

# Packaging and release (track N, docs/plans/n-packaging/)

# Write target/dist/THIRD-PARTY-NOTICES.md: licences of the crates and web packages in the binary (D-N-8)
notices: js-install
    tools/packaging/notices.sh

# Build the release archive of one target into target/dist; Linux targets also stage the image context (D-N-1, D-N-16).
# `just dist <target> debug` builds the dev profile, which trusts the public dev-1 key: test stacks only (D-N-39)
dist target profile="release": js-install
    tools/packaging/dist.sh {{target}} {{profile}}

# Stage target/dist/image/linux-<arch> from a Linux release archive (D-N-3)
image-context archive arch:
    tools/packaging/image-context.sh {{archive}} {{arch}}

# Start a binary on free ports and smoke-test it: /readyz, the UI, one OTLP span read back (D-N-13)
binary-smoke binary:
    tools/packaging/binary-smoke.sh {{binary}}

# Write SHA256SUMS for the archives in a directory (D-N-7)
checksums dir:
    tools/packaging/checksums.sh {{dir}}

# Build the image for this machine's architecture from target/dist/image (run `just dist` first) (D-N-3)
image tag="cetra:dev":
    docker build -f deploy/docker/Dockerfile -t {{tag}} .

# Run an image with a fresh volume and smoke-test it, healthcheck included (D-N-13)
image-smoke tag="cetra:dev":
    tools/packaging/image-smoke.sh {{tag}}

# Check an image's build profile by the dev-1 licence: `trusted` for a -debug image, `refused` otherwise (D-N-39)
license-smoke tag expect:
    tools/packaging/license-smoke.sh {{tag}} {{expect}}

# Print the per-commit image reference <image>:sha-<commit>[-debug] of a 40-hex commit (D-N-39)
commit-image-tag image commit profile:
    tools/packaging/commit-image-tag.sh {{image}} {{commit}} {{profile}}

# Run deploy/install.sh against target/dist served on loopback (D-N-15)
install-smoke:
    tools/packaging/install-smoke.sh

# Run deploy/compose with an image and smoke-test it; `just compose-smoke cetra:dev s3` adds Garage (D-N-9)
compose-smoke tag="cetra:dev" *mode:
    tools/packaging/compose-smoke.sh {{tag}} {{mode}}

# Lint the Helm chart and validate its manifests with kubeconform (D-N-10)
helm-check:
    tools/packaging/helm-check.sh

# Install the chart with an image on a throwaway kind cluster and smoke-test it (D-N-10)
helm-smoke tag="cetra:dev":
    tools/packaging/helm-smoke.sh {{tag}}

# Check that the chart and compose files carry the workspace version (D-N-5)
versions-check:
    tools/packaging/versions-check.sh

# Set the release version everywhere and date the changelog section, e.g. `just release-prep 0.1.0`
# (D-N-5); a stable version also writes its golden data directory (D-R-30)
release-prep version:
    tools/packaging/release-prep.sh {{version}}

# Release workflow gate: tag = version, files agree, changelog section, tag on origin/main (D-N-5)
release-verify tag:
    tools/packaging/release-verify.sh {{tag}}

# Print a version's changelog section (the GitHub release notes)
release-notes version:
    tools/packaging/release-notes.sh {{version}}

# Cheap packaging checks: versions, chart, compose files, Biome on tools/packaging (CI's packaging job, D-N-13)
check-packaging-lint: versions-check helm-check js-install
    pnpm exec biome check tools/packaging
    tools/packaging/telemetry-off-check.sh
    cd deploy/compose && docker compose config --quiet
    cd deploy/compose && GARAGE_RPC_SECRET=x GARAGE_ADMIN_TOKEN=x GARAGE_ACCESS_KEY_ID=x GARAGE_SECRET_ACCESS_KEY=x docker compose -f compose.yaml -f compose.s3.yaml config --quiet

# Full packaging checks on x86_64 Linux: the lint checks, the archive, binary, install, image and compose smokes (packaging.yml, D-N-13)
check-packaging: check-packaging-lint
    just dist x86_64-unknown-linux-musl
    just binary-smoke target/x86_64-unknown-linux-musl/release/cetra
    just install-smoke
    just image cetra:dev
    just image-smoke cetra:dev
    just license-smoke cetra:dev refused
    just compose-smoke cetra:dev
    just compose-smoke cetra:dev s3
