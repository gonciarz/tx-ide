#!/usr/bin/env bash
# check-release-tag.sh TAG: whether the commit that is checked out may be released as TAG. TAG has
# to be `v` and the workspace's version, and the commit one that `main` itself moved to: a commit
# of develop is in main's history too once a release merged it, but it is not the release.
# Needs origin/main and its history.
set -euo pipefail

tag="$1"
version=$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' Cargo.toml)
commit=$(git rev-parse HEAD)

if [[ "$tag" != "v$version" ]]; then
  echo "tag $tag does not match the version in Cargo.toml, $version" >&2
  exit 1
fi
if ! git rev-list --first-parent origin/main | grep -x "$commit" >/dev/null; then
  echo "$commit is not a release commit of main: tag the merge commit on main" >&2
  exit 1
fi
echo "$tag is $commit on main"
