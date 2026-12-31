#!/usr/bin/env bash
# Built in CI from the exact Linux shared release. Application builds consume
# the checked-in declarations and do not run bindgen or require libclang.
set -euo pipefail
cd "$(dirname "$0")"
: "${CIRCT_ROOT:?Set CIRCT_ROOT to the shared firtool-1.162.0 release}"
test "$(bindgen --version)" = 'bindgen 0.71.1' || {
  echo 'Expected bindgen-cli 0.71.1' >&2
  exit 1
}
"$CIRCT_ROOT/bin/circt-opt" --version | grep -Eq 'CIRCT firtool-1[.]162[.]0(-|$)'
tmp=$(mktemp)
trap 'rm -f "$tmp"' EXIT
bindgen wrapper.h --rust-target 1.82 --no-doc-comments --no-derive-debug \
    --with-derive-hash --with-derive-eq --no-prepend-enum-name \
    --allowlist-function "($(paste -sd'|' allowlist.txt))" \
    -- -I"$CIRCT_ROOT/include" -isystem "$(cc -print-file-name=include)" > "$tmp"
diff -u allowlist.txt <(sed -n 's/.*pub fn \([^(]*\).*/\1/p' "$tmp" | LC_ALL=C sort)
if [ "${1:-}" = --check ]; then
  diff -u src/bindings.rs "$tmp"
else
  cp "$tmp" src/bindings.rs
fi
