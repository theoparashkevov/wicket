#!/usr/bin/env bash
# wicket release: merge development -> main, tag, build, publish a Forgejo
# release with a packaged binary attached.
#
# usage: scripts/release.sh <version>        e.g. scripts/release.sh 0.2.0
set -euo pipefail

VERSION="${1:?usage: release.sh <version> (e.g. 0.2.0)}"
TAG="v$VERSION"
NOTES_FILE="$(mktemp)"

cd "$(git rev-parse --show-toplevel)"

if [ -n "$(git status --porcelain)" ]; then
    echo "error: working tree is not clean" >&2
    exit 1
fi
command -v tea >/dev/null || { echo "error: tea CLI not found" >&2; exit 1; }

git fetch origin
git checkout main
git pull --ff-only origin main
git merge --ff-only origin/development

# Version bump is the one commit allowed directly on main (see AGENTS.md).
sed -i "s/^version = \".*\"/version = \"$VERSION\"/" Cargo.toml
cargo build --release
cargo test --release
git add Cargo.toml Cargo.lock
# first release: Cargo.toml may already carry the target version — only
# commit when the bump actually changed something
if ! git diff --cached --quiet; then
    git commit -m "chore: release $TAG"
fi
git push origin main

git tag -a "$TAG" -m "wicket $TAG"
git push origin "$TAG"

PREV_TAG=$(git tag --sort=-v:refname | sed -n '2p' || true)
{
    echo "Auto-generated release. Highlights since ${PREV_TAG:-the beginning}:"
    echo
    if [ -n "$PREV_TAG" ]; then
        git log --no-merges --oneline --reverse "$PREV_TAG..$TAG"
    else
        git log --no-merges --oneline --reverse "$TAG"
    fi
} >"$NOTES_FILE"

ARCHIVE="wicket-$TAG-linux-x86_64.tar.gz"
cp target/release/wicket "target/release/wicket-$TAG"
strip "target/release/wicket-$TAG" 2>/dev/null || true
cp contrib/install.sh target/release/install.sh
cp README.md target/release/README.md
tar -C target/release -czf "target/$ARCHIVE" "wicket-$TAG" install.sh README.md
rm "target/release/wicket-$TAG" target/release/install.sh target/release/README.md

if command -v sha256sum >/dev/null 2>&1; then
    (cd target && sha256sum "$ARCHIVE" > "$ARCHIVE.sha256")
else
    (cd target && shasum -a 256 "$ARCHIVE" > "$ARCHIVE.sha256")
fi

tea releases create --tag "$TAG" --target main \
    --title "wicket $TAG" \
    --note-file "$NOTES_FILE" \
    --asset "target/$ARCHIVE" \
    --asset "target/$ARCHIVE.sha256"

rm -f "$NOTES_FILE"
echo "released $TAG with $ARCHIVE"
