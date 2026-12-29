# Run `just` with no args to list recipes. CONTRIBUTING.md says what CI runs beyond
# `just check`.

# Default: show available recipes.
default:
    @just --list

# What CI runs on Linux, except the API docs and the supply-chain audit.
check: fmt-check clippy test crate-budget

# Format check (CI: fmt job).
fmt-check:
    cargo fmt --all --check

# Apply formatting.
fmt:
    cargo fmt --all

# Lint with warnings denied (CI: clippy job).
clippy:
    cargo clippy --all-targets -- -D warnings

# Run the full test suite, including the supply-chain guard (CI: test job).
test:
    cargo test --all-targets

# Enforce the transitive-crate budget (CI: crate-budget job).
# Budget lives in .github/workflows/ci.yml as CRATE_BUDGET; keep this in sync.
crate-budget budget="155":
    #!/usr/bin/env bash
    set -euo pipefail
    count=$(cargo metadata --format-version 1 | jq '[.resolve.nodes[].id] | length - 1')
    echo "Transitive crate count: ${count} (budget: {{budget}})"
    if [ "${count}" -gt "{{budget}}" ]; then
        echo "ERROR: crate count ${count} exceeds budget {{budget}}" >&2
        exit 1
    fi

# Supply-chain audit (CI: supply-chain job). Needs cargo-deny + cargo-audit,
# which CI installs on the runner; skipped locally when they are not present.
audit:
    #!/usr/bin/env bash
    set -euo pipefail
    if command -v cargo-deny >/dev/null 2>&1; then cargo deny check; else echo "skip: cargo-deny not installed"; fi
    if command -v cargo-audit >/dev/null 2>&1; then cargo audit; else echo "skip: cargo-audit not installed"; fi

# Line-coverage summary (informational; no threshold enforced, not a CI gate).
# Needs cargo-llvm-cov (install: cargo install cargo-llvm-cov); skipped when absent.
coverage:
    #!/usr/bin/env bash
    set -euo pipefail
    if command -v cargo-llvm-cov >/dev/null 2>&1; then
        cargo llvm-cov --all-targets --summary-only
    else
        echo "skip: cargo-llvm-cov not installed (cargo install cargo-llvm-cov)"
    fi
