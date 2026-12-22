#!/usr/bin/env bash
set -euo pipefail

# Release gate: succeed only if ci.yml passed on the code being released.
#
# version-bump.yml pushes its commit with GITHUB_TOKEN, which starts no CI run,
# so a tag usually sits on a commit CI never saw. For such a commit (a
# "chore(release): bump version to" subject AND only version files changed) the
# parent is checked instead. Any other commit without a CI run is refused.
#
# A run that is still going is waited for, so tagging right after a merge works.
# No run at all? Start one on the tag, then re-run this job:
#   gh workflow run ci.yml --ref v<version>
#
# Usage: GH_TOKEN=... GITHUB_REPOSITORY=owner/repo require-green-ci.sh [commit]
# Needs full history and `actions: read`.

repo=${GITHUB_REPOSITORY:?}
commit=$(git rev-parse --verify "${1:-HEAD}^{commit}")
deadline=$((SECONDS + ${VOISU_CI_WAIT_SECONDS:-2400}))
poll=${VOISU_CI_POLL_SECONDS:-30}

# In step with the whitelist in .github/workflows/version-bump.yml.
version_files='crates/voisu-app/Cargo.toml
crates/voisu-core/Cargo.toml
crates/voisu-cloud/Cargo.toml
Cargo.lock
packaging/voisu.spec
tools/transcript-quality/Cargo.lock
apps/windows/src-tauri/Cargo.toml
apps/windows/src-tauri/Cargo.lock'

# "<status> <conclusion> <url>" of the newest run on $1, or nothing. PR runs do
# not count: only a run on main, or one started by hand, tested this commit.
newest_run() {
    gh api "repos/$repo/actions/workflows/ci.yml/runs?head_sha=$1&per_page=50" --jq '
        [.workflow_runs[] | select(.event == "push" or .event == "workflow_dispatch")]
        | sort_by(.created_at) | last // empty
        | "\(.status) \(.conclusion // "none") \(.html_url)"'
}

is_version_bump() {
    local changed
    [[ $(git log -1 --format=%s "$1") == 'chore(release): bump version to '* ]] || return 1
    changed=$(git diff --name-only "$1^" "$1") || return 1
    [ -n "$changed" ] && ! grep -vxFq "$version_files" <<<"$changed"
}

while :; do
    if ! run=$(newest_run "$commit"); then
        echo "could not read CI runs for $commit; trying again" >&2
    elif [ -z "$run" ]; then
        if is_version_bump "$commit"; then
            echo "$commit only bumps the version; checking its parent"
            commit=$(git rev-parse "$commit^")
            continue
        fi
        echo "refusing: no CI run on $commit" >&2
        echo "start one with 'gh workflow run ci.yml --ref <tag>', then re-run this job" >&2
        exit 1
    else
        read -r status conclusion url <<<"$run"
        if [ "$status" = completed ]; then
            if [ "$conclusion" = success ]; then
                echo "CI passed on $commit: $url"
                exit 0
            fi
            echo "refusing: CI ended with '$conclusion' on $commit: $url" >&2
            exit 1
        fi
        echo "CI is $status on $commit; waiting: $url"
    fi
    if [ "$SECONDS" -ge "$deadline" ]; then
        echo "refusing: gave up waiting for CI on $commit" >&2
        exit 1
    fi
    sleep "$poll"
done
