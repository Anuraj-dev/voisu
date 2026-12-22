#!/usr/bin/env bash
set -euo pipefail

# Has a CI run already passed on exactly these files? Then this one can skip
# the slow jobs. The answer depends on file content, not on what a PR changed,
# so a desktop-only change on top of a broken main still runs everything.
#
# A run that passes uploads an artifact named after the hash of its files
# (`marker`), kept 14 days. A full run on main also uploads `main-marker`, kept
# 7 days: a push to main skips only while that one exists, so main still runs in
# full every week and keeps the build caches that PRs restore from fresh.
#
# The voisu version is left out of the hash: version-bump.yml changes only that
# after every merge, and would otherwise make each PR's files look new.
#
# Anything else runs in full: a tag, a run started by hand, "Re-run all jobs",
# a marker from a fork, or an API error.
#
# Usage: GH_TOKEN=... already-tested.sh <name> [<pathspec>...]
# Writes run, marker and main-marker to $GITHUB_OUTPUT. Needs `actions: read`.

name=${1:?}
shift
repo=${GITHUB_REPOSITORY:?}

# Blob ids of the files, with the voisu version blanked where a bump edits it.
listing() {
    local mode blob stage path
    git ls-files -s -- "$@" | while read -r mode blob stage path; do
        case "$path" in
        *Cargo.toml | *Cargo.lock)
            blob=$(git show ":$path" | awk '
                after_name && /^version = "/ { $0 = "version" }
                { after_name = /^name = "voisu-/; print }' | git hash-object --stdin)
            ;;
        packaging/voisu.spec)
            blob=$(git show ":$path" | sed -e '/^%changelog/,$d' -e '/^Version:/d' |
                git hash-object --stdin)
            ;;
        esac
        printf '%s %s %s\n' "$mode" "$blob" "$path"
    done
}

# Succeeds if this repository (not a fork) has an unexpired artifact named $1.
have() {
    local count
    count=$(gh api "repos/$repo/actions/artifacts?name=$1&per_page=100" --jq '
        [.artifacts[] | select(.expired == false
            and .workflow_run.head_repository_id == .workflow_run.repository_id)] | length') || {
        echo "could not look up $1" >&2
        return 1
    }
    [ "$count" -gt 0 ]
}

files=$(listing "$@")
[ -n "$files" ] || { echo "no files match: $*" >&2; exit 1; }
hash=$(sha256sum <<<"$files" | cut -d' ' -f1)
marker=$name-tested-$hash
main_marker=$name-full-run-on-main

run=true
if [ "${GITHUB_RUN_ATTEMPT:-1}" = 1 ]; then
    case "${GITHUB_EVENT_NAME:-} ${GITHUB_REF:-}" in
    'pull_request '*) if have "$marker"; then run=false; fi ;;
    'push refs/heads/main') if have "$marker" && have "$main_marker"; then run=false; fi ;;
    esac
fi

if [ "$run" = false ]; then
    echo "An earlier run passed on exactly these files; skipping the slow jobs." |
        tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}"
else
    echo "Running everything."
fi
printf 'run=%s\nmarker=%s\nmain-marker=%s\n' "$run" "$marker" "$main_marker" |
    tee -a "${GITHUB_OUTPUT:-/dev/null}"
