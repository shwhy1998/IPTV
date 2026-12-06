#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C

cd dist
package="IPTV-${1:?Expected a release version}-fnOS.fpk"
tar -tf "$package"
contents=$(mktemp)
trap 'rm -f -- "$contents"' EXIT
tar -xOf "$package" app.tgz | tar -tzvf - > "$contents"
grep -aE '^-rwx.*[[:space:]](\./)?iptv-manager-x86_64[[:space:]]*$' "$contents"
grep -aE '^-rwx.*[[:space:]](\./)?iptv-manager-aarch64[[:space:]]*$' "$contents"
if grep -aq '^l' "$contents"; then
  echo "The fnOS payload must not contain symbolic links" >&2
  exit 1
fi
sha256sum "$package" > "$package.sha256"
