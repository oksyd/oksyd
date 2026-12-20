#!/usr/bin/env bash
set -euo pipefail

# Cargo has already validated SemVer. Restrict releases to channels whose
# order is preserved by dpkg; build metadata has no unambiguous ordering.
if [[ ! ${1:-} =~ ^([0-9]+\.[0-9]+\.[0-9]+)(-(alpha|beta|rc)(\.[0-9]+)?)?$ ]]; then
  printf 'Unsupported release version: %s (expected X.Y.Z or X.Y.Z-{alpha,beta,rc}[.N])\n' "${1:-}" >&2
  exit 1
fi

version="${1/-/\~}-1"
dpkg --validate-version "$version"
printf '%s\n' "$version"
