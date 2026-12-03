#!/usr/bin/env bash
# The local gate, mirroring .github/workflows/ci.yml on this machine's
# platform: fmt, clippy -D warnings, full workspace tests.
#
# Two test invocations on purpose. `--all-targets` covers every compiled
# target but silently EXCLUDES doctests, while CI's plain `cargo test
# --workspace` includes them — so a doctest-only break passes an
# `--all-targets` run locally and lands red on CI (b83ab4a). The `--doc`
# pass closes that gap.
#
# The Windows symlink boundary tests have no counterpart here; see the case
# below. A green Unix run therefore does not cover Windows-only code.
set -euo pipefail
cd "$(dirname "$0")/.."

debug_cache_usage() {
  echo 'Cargo dev/test artifacts (read-only estimate):' >&2
  cargo clean --locked --profile dev --dry-run
}

if [[ $# -gt 0 ]]; then
  if [[ $# -eq 1 && $1 == --disk-usage ]]; then
    debug_cache_usage
    exit 0
  fi
  echo 'Usage: bash scripts/preflight.sh [--disk-usage]' >&2
  exit 2
fi

# A shared cache can have millions of files. Probe its volumes on normal
# runs and leave the per-file walk to an explicit --disk-usage request.
echo 'For a Cargo dev/test size estimate, run: bash scripts/preflight.sh --disk-usage' >&2
if command -v python3 >/dev/null 2>&1; then
  if ! cargo metadata --locked --offline --no-deps --format-version 1 | python3 scripts/build-space.py; then
    echo 'Could not read available build space. Continuing preflight.' >&2
  fi
fi

cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
# ci.yml's rustdoc job, both halves: the public pass catches a doc link that
# points at a private item from an item that just became public (re-exporting
# a type is enough), the private pass catches everything else. The public one
# runs first in CI too, so a red there means the private pass never ran.
RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --no-deps
RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --no-deps --document-private-items

case "$(uname -s)" in
  MINGW* | MSYS* | CYGWIN*)
    # Neither require variable is set here, and the two have different reasons.
    #
    # DEEPCODE_REQUIRE_SANDBOX: inert on Windows, so setting it would change
    # nothing either way. It is read at exactly one place — `require_backend_
    # or_skip` in sandbox/mod.rs — which is `cfg(all(test, any(linux, macos)))`
    # and called only from the linux and seatbelt backends, so on a Windows
    # target nothing ever reads it. (The earlier claim here, that an
    # unconditional one "hard-failed on the one platform whose CI never demands
    # it", was never true — it cannot fail what it cannot reach. And release.yml
    # now DOES set it on every matrix leg including windows, for that same
    # reason: harmless today, correct the day a Windows backend exists.)
    #
    # DEEPCODE_REQUIRE_SYMLINKS: ci.yml's windows job DOES set it — this is a
    # deliberate divergence, not a mirror. The hosted runner is elevated and
    # can always create symlinks, so demanding it there turns a runner that
    # lost the privilege into a red build; a local Windows box without
    # Developer Mode genuinely cannot, and the tests are designed to skip.
    # The cost of that choice, stated plainly: on Windows a green preflight
    # does NOT imply a green CI, and the gap is exactly the symlink boundary
    # tests. Set DEEPCODE_REQUIRE_SYMLINKS=1 by hand to close it on a box that
    # has the privilege.
    cargo test --locked --workspace --all-targets
    cargo test --locked --workspace --doc
    ;;
  *)
    # DEEPCODE_REQUIRE_SANDBOX=1 turns "no sandbox backend → skip" into a
    # hard failure, so a machine that silently lost its backend cannot report
    # green. (No symlink counterpart needed on unix: the test helper panics
    # on any symlink-creation failure there instead of skipping.)
    DEEPCODE_REQUIRE_SANDBOX=1 cargo test --locked --workspace --all-targets
    DEEPCODE_REQUIRE_SANDBOX=1 cargo test --locked --workspace --doc
    ;;
esac
