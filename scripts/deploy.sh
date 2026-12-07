#!/usr/bin/env bash
# Builds the release app, commits with a message from the local LLM (with fallback),
# pushes main + tag atomically, publishes a GitHub release (DMG + updater tar.gz),
# and updates the Homebrew tap cask.
#
# Usage: make deploy [VERSION=1.2.3] [LLM_URL=...] [LLM_MODEL=...] [TAP=...]
set -euo pipefail

REPO="its-ash/xsh"
CASK="xsh"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

TAP="${TAP:-$ROOT/../homebrew-tap}"
LLM_URL="${LLM_URL:-http://127.0.0.1:9694/v1/chat/completions}"
LLM_MODEL="${LLM_MODEL:-router/text}"
EXPLICIT_VERSION="${VERSION:-}"

die() {
  echo "deploy: $*" >&2
  exit 1
}

for tool in git gh make curl python3 shasum tar hdiutil cargo; do
  command -v "$tool" >/dev/null || die "$tool is not installed"
done

git rev-parse --is-inside-work-tree >/dev/null 2>&1 \
  || die "this folder is not a git repository. Run: git init -b main"
url="$(git config --get remote.origin.url || true)"
case "$url" in
  *"$REPO" | *"$REPO".git) ;;
  *) die "the remote 'origin' must be $REPO (it is '$url')" ;;
esac
gh auth status >/dev/null 2>&1 || die "GitHub CLI has no login. Run: gh auth login"
[[ -d "$TAP/.git" && -x "$TAP/scripts/release.sh" ]] || die "homebrew-tap not found at $TAP"

git checkout main

tag_exists() {
  local v="$1"
  git rev-parse -q --verify "refs/tags/v$v" >/dev/null 2>&1 && return 0
  git ls-remote --exit-code --tags origin "refs/tags/v$v" >/dev/null 2>&1 && return 0
  return 1
}

current="$(awk -F'"' '/^version = / { print $2; exit }' Cargo.toml)"
[[ -n "$current" ]] || die "could not read version from Cargo.toml"

if [[ -n "$EXPLICIT_VERSION" ]]; then
  [[ "$EXPLICIT_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "bad VERSION: $EXPLICIT_VERSION"
  ! tag_exists "$EXPLICIT_VERSION" || die "tag v$EXPLICIT_VERSION already exists"
  version="$EXPLICIT_VERSION"
else
  version="$current"
  while tag_exists "$version"; do
    version="$(echo "$version" | awk -F. '{ printf "%d.%d.%d", $1, $2, $3 + 1 }')"
  done
fi
tag="v$version"

# Until the commit, a failure restores Cargo.toml and Cargo.lock.
work="$(mktemp -d)"
committed=0
cp Cargo.toml Cargo.lock "$work/"
cleanup() {
  if [[ "$committed" -eq 0 ]]; then
    git reset -q 2>/dev/null || true
    cp "$work/Cargo.toml" "$work/Cargo.lock" "$ROOT/"
    echo "deploy: stopped; nothing was pushed" >&2
  fi
  rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

if [[ "$version" != "$current" ]]; then
  awk -v v="$version" '!done && /^version = / { print "version = \"" v "\""; done = 1; next } { print }' \
    "$work/Cargo.toml" > Cargo.toml
  echo "deploy: bumped version $current -> $version"
else
  echo "deploy: version $version"
fi

echo "deploy: verify formatting, clippy, and tests"
cargo fmt --check || die "cargo fmt --check failed"
cargo clippy --workspace --all-targets -- -D warnings || die "cargo clippy failed"
cargo test --workspace || die "cargo test failed"

echo "deploy: make build ($tag)"
make build

# The updater downloads xsh-<tag>-<target>.tar.gz and its .sha256.
target="$(uname -m | sed 's/arm64/aarch64/')-apple-darwin"
dist="$ROOT/target/release-assets/$tag"
rm -rf "$dist"
mkdir -p "$dist"
name="xsh-$tag-$target"
mkdir "$work/$name"
cp -R target/xsh.app "$work/$name/"
cp target/xsh.app/Contents/MacOS/xsh "$work/$name/"
tar -C "$work" -czf "$dist/$name.tar.gz" "$name"
(cd "$dist" && shasum -a 256 "$name.tar.gz" > "$name.tar.gz.sha256")

# The DMG: the app, a link to /Applications to drag it onto, and the read-me
# with the command that removes the quarantine flag.
echo "deploy: make $name.dmg"
vol="$work/dmg"
mkdir "$vol"
cp -R target/xsh.app "$vol/"
ln -s /Applications "$vol/Applications"
cp "app/installer/Read Me First.txt" "$vol/"
hdiutil create -quiet -volname "xsh $version" -srcfolder "$vol" -fs HFS+ -format UDZO -ov "$dist/$name.dmg"
(cd "$dist" && shasum -a 256 "$name.dmg" > "$name.dmg.sha256")

git add -A
secrets="$(git diff --cached --name-only | grep -Ei '(^|/)(\.env(\..*)?|.*\.(pem|key|p12)|id_rsa|id_ed25519)$' || true)"
[[ -z "$secrets" ]] || die "these staged files can hold secrets: $secrets"

endpoint="${LLM_URL%/}"
[[ "$endpoint" == */chat/completions ]] || endpoint="$endpoint/chat/completions"

echo "deploy: generating commit message"
message="$(git diff --cached -- . ':(exclude)Cargo.lock' | python3 -c '
import json, sys, urllib.request
diff = sys.stdin.read()[:12000]
if not diff.strip():
    sys.exit(0)
payload = {
    "model": sys.argv[2],
    "temperature": 0.2,
    "messages": [
        {"role": "system", "content": "Generate one concise conventional commit message for the git diff. Output ONLY the commit message, no quotes, no markdown, no explanation."},
        {"role": "user", "content": diff},
    ],
}
req = urllib.request.Request(sys.argv[1], data=json.dumps(payload).encode(), headers={"Content-Type": "application/json"})
with urllib.request.urlopen(req, timeout=30) as resp:
    text = json.loads(resp.read())["choices"][0]["message"]["content"].strip()
for line in text.splitlines():
    line = line.strip().strip("\"\x27`")
    if line and not line.startswith("```"):
        print(line)
        break
' "$endpoint" "$LLM_MODEL" 2>/dev/null || true)"
message="${message:-chore: release $tag}"
echo "deploy: $message"

git diff --cached --quiet || git commit -q -m "$message"
git tag -a "$tag" -m "$tag"
committed=1

git push --atomic origin main "$tag" \
  || die "the push failed. Commit and tag $tag are local. Fix the cause, then run: git push --atomic origin main $tag"
gh release create "$tag" "$dist"/* --repo "$REPO" --title "$tag" --generate-notes --verify-tag \
  || die "the release failed. The push is done. Run: gh release create $tag $dist/* --repo $REPO --title $tag --generate-notes --verify-tag"
echo "deploy: published $tag"

(
  cd "$TAP"
  git pull --ff-only -q
  scripts/release.sh "$CASK" "$version" "$dist/$name.dmg"
  git add "Casks/$CASK.rb"
  git diff --cached --quiet || git commit -m "$CASK $version"
  git push origin main
)

echo "deploy: updated homebrew-tap ($CASK $version)"
