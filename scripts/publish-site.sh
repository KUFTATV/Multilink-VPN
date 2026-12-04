#!/usr/bin/env bash
# publish-site.sh: puts the project's index page online.
#
# The page is crates/mlv-client/src/index.html, the same file the client serves at
# http://localhost:8099/index. This code repository stays private, so the page is published from a
# separate public repository that holds only the page: KUFTATV/multilink-vpn-site, shown by GitHub
# Pages at https://kuftatv.github.io/multilink-vpn-site/ . Its download buttons open that
# repository's latest release, where the built programs are attached.
#
# Usage:  scripts/publish-site.sh          (needs `gh auth login` once)
# It copies the page into a fresh copy of the site repository, and commits and pushes it only if it
# changed. GitHub Pages then shows the new version within a minute or two.
set -euo pipefail
cd "$(dirname "$0")/.."
SITE_REPO=KUFTATV/multilink-vpn-site
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

gh repo clone "$SITE_REPO" "$WORK/site" -- --quiet
cp crates/mlv-client/src/index.html "$WORK/site/index.html"
# The page's diagrams (the client serves the same files at /figures/).
mkdir -p "$WORK/site/figures"
cp docs/figures/*.png "$WORK/site/figures/"
cd "$WORK/site"
git add index.html figures
if git diff --cached --quiet; then
  echo "The page online is already up to date."
  exit 0
fi
git commit --quiet -m "Update the index page from the MultiLink VPN repository"
git push --quiet
echo "Pushed. The page updates at https://kuftatv.github.io/multilink-vpn-site/ within a minute or two."
