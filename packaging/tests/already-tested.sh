#!/usr/bin/env bash
set -euo pipefail

# packaging/ci/already-tested.sh must skip only what really passed before.

script=$(cd "$(dirname "$0")/.." && pwd)/ci/already-tested.sh
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# A fake `gh`: $tmp/artifacts holds "<name> <expired> <head repo id>" lines and
# the script's own --jq filter runs over them (the repository's id is 1).
mkdir "$tmp/bin" "$tmp/repo"
cat >"$tmp/bin/gh" <<'GH'
#!/usr/bin/env bash
set -euo pipefail
[ ! -e "$FAKE/api-down" ] || exit 1
name=${2#*name=}
awk -v n="${name%%&*}" '$1 == n' "$FAKE/artifacts" | jq -Rn '{artifacts: [inputs | split(" ")
    | {name: .[0], expired: (.[1] == "true"),
       workflow_run: {repository_id: 1, head_repository_id: (.[2] | tonumber)}}]}' | jq "$4"
GH
chmod +x "$tmp/bin/gh"
export FAKE=$tmp PATH=$tmp/bin:$PATH GITHUB_REPOSITORY=owner/repo
unset GITHUB_OUTPUT GITHUB_STEP_SUMMARY GITHUB_RUN_ATTEMPT
: >"$tmp/artifacts"

cd "$tmp/repo"
git init -q
mkdir -p apps core packaging
printf '[package]\nname = "voisu-core"\nversion = "1.0.0"\n\n[dependencies]\nserde = "1"\n' >core/Cargo.toml
printf '[[package]]\nname = "serde"\nversion = "1.0.0"\n\n[[package]]\nname = "voisu-core"\nversion = "1.0.0"\n' >Cargo.lock
printf 'Name: voisu\nVersion:        1.0.0\nRequires: a\n%%changelog\n- one\n' >packaging/voisu.spec
echo a >apps/a.js
git add -A

fail() { echo "FAIL: $*" >&2; exit 1; }
plan() { GITHUB_EVENT_NAME=$1 GITHUB_REF=$2 "$script" ci . ':(exclude)apps' 2>/dev/null; }
marker() { plan pull_request refs/pull/1/merge | sed -n 's/^marker=//p'; }
expect() {
    local got
    got=$(plan "$2" "$3" | sed -n 's/^run=//p')
    [ "$got" = "$1" ] || fail "$4: run=$got, expected $1"
}
pr=(pull_request refs/pull/1/merge)
main=(push refs/heads/main)

expect true "${pr[@]}" "nothing passed yet"
first=$(marker)
echo "$first false 1" >"$tmp/artifacts"
expect false "${pr[@]}" "same files passed before"
expect true "${main[@]}" "main has had no full run this week"
echo "ci-full-run-on-main false 1" >>"$tmp/artifacts"
expect false "${main[@]}" "same files passed and main ran lately"
expect true push refs/tags/v1 "a tag"
expect true workflow_dispatch refs/heads/main "a run by hand"
GITHUB_RUN_ATTEMPT=2 expect true "${pr[@]}" "Re-run all jobs"
touch "$tmp/api-down"
expect true "${pr[@]}" "the API is down"
rm "$tmp/api-down"

echo "$first true 1" >"$tmp/artifacts"
expect true "${pr[@]}" "the marker expired"
echo "$first false 2" >"$tmp/artifacts"
expect true "${pr[@]}" "the marker came from a fork"

# What changes the marker, and what must not.
echo b >apps/a.js && git add -A
[ "$(marker)" = "$first" ] || fail "an excluded file changed the marker"
sed -i 's/^version = "1.0.0"/version = "1.0.1"/' core/Cargo.toml
sed -i '7s/1.0.0/1.0.1/' Cargo.lock
sed -i 's/1.0.0/1.0.1/; $a- two' packaging/voisu.spec
git add -A
[ "$(marker)" = "$first" ] || fail "a version bump changed the marker"
sed -i '3s/1.0.0/1.0.1/' Cargo.lock && git add -A
[ "$(marker)" != "$first" ] || fail "a dependency update kept the marker"
sed -i '3s/1.0.1/1.0.0/' Cargo.lock && git add -A
[ "$(marker)" = "$first" ] || fail "undoing the update did not restore the marker"
sed -i 's/Requires: a/Requires: b/' packaging/voisu.spec && git add -A
[ "$(marker)" != "$first" ] || fail "a spec change kept the marker"

echo "already-tested: all checks passed"
