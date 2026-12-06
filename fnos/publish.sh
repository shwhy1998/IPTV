#!/usr/bin/env bash
set -euo pipefail

tag="v${VERSION:?Expected a release version}"
package="IPTV-${VERSION}-fnOS.fpk"
tagged=$(git rev-parse --verify "refs/tags/$tag^{commit}" 2>/dev/null || true)
if [[ -n "$tagged" && "$tagged" != "$GITHUB_SHA" ]]; then
  echo "Tag $tag already points to another commit" >&2
  exit 1
fi
if existing=$(gh release view "$tag" --repo "$GITHUB_REPOSITORY" --json isDraft,assets); then
  if [[ "$tagged" == "$GITHUB_SHA" ]] && jq -e --arg package "$package" '
    (.isDraft | not) and
    (.assets | map(.name) | (index($package) != null and index($package + ".sha256") != null))
  ' <<< "$existing" >/dev/null; then
    echo "Release $tag already published with both assets"
    exit 0
  fi
  echo "Existing release $tag is incomplete, a draft, or points to another commit" >&2
  exit 1
fi

previous=$(git describe --first-parent --tags --match 'v[0-9]*' --abbrev=0 "$GITHUB_SHA^" 2>/dev/null || true)
range="$GITHUB_SHA"
if [[ -n "$previous" ]]; then
  range="$previous..$GITHUB_SHA"
fi

notes=$(mktemp)
trap 'rm -f -- "$notes"' EXIT
{
  printf '## 本版改动\n\n'
  git log --format='- %s (%h)%n%b' "$range" -- . ':(exclude)logo/**'
  if [[ -n "$previous" ]]; then
    printf '\n[查看完整变更](https://github.com/%s/compare/%s...%s)\n' "$GITHUB_REPOSITORY" "$previous" "$tag"
  fi
} > "$notes"

gh release create "$tag" "dist/$package" "dist/$package.sha256" \
  --repo "$GITHUB_REPOSITORY" --target "$GITHUB_SHA" --title "IPTV $VERSION" --notes-file "$notes"
