#!/usr/bin/env bash
# Print the CHANGELOG.md section of a release tag, for the GitHub release page.
#   scripts/release-notes.sh v1.2.3        section [1.2.3]
#   scripts/release-notes.sh v1.2.3-rc.1   the same section, for a candidate
set -euo pipefail

cd "$(dirname "$0")/.."
version="${1:?usage: release-notes.sh <tag>}"
version="${version#v}"
version="${version%-rc.*}"

notes=$(awk -v heading="## [$version]" '
  index($0, heading) == 1 { found = 1; next }
  /^## \[/ || /^\[[^]]+\]: / { found = 0 }
  found' CHANGELOG.md)
if [ -z "${notes//[[:space:]]/}" ]; then
  echo "CHANGELOG.md has no notes for $version" >&2
  exit 1
fi
# GitHub shows each line break of a release page, so join the wrapped lines.
printf '%s\n' "$notes" | awk '
  /^[[:space:]]*$/ { if (line != "") { print line; print ""; line = "" } next }
  /^#/ || /^[[:space:]]*- / { if (line != "") print line; line = $0; next }
  { sub(/^[[:space:]]+/, line == "" ? "&" : ""); line = line == "" ? $0 : line " " $0 }
  END { if (line != "") print line }'

link=$(awk -v label="[$version]: " 'index($0, label) == 1 { print substr($0, length(label) + 1) }' CHANGELOG.md)
if [ -n "$link" ]; then
  printf '\n**Full changelog:** %s\n' "$link"
fi
