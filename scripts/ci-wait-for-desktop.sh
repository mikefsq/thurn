#!/usr/bin/env bash
# Keep the packages on the build runner until this architecture's GUI job passes.
# The workflow step limits the wait to the desktop job's timeout plus queue time.
set -euo pipefail
name="Linux desktop ($1)"
endpoint="repos/$GITHUB_REPOSITORY/actions/runs/$GITHUB_RUN_ID/jobs?filter=all&per_page=100"
while true; do
    # A reusable workflow prefixes job names. A failed-job rerun can reuse a
    # successful desktop job from an earlier attempt of this same run.
    result=$(gh api --paginate "$endpoint" | jq -rs --arg name "$name" '
        [.[].jobs[] | select(.name == $name or (.name | endswith(" / " + $name)))]
        | max_by([.run_attempt, .id])
        | if . == null or .status != "completed" then "waiting"
          else .conclusion // "unknown" end')
    case "$result" in
        success) echo "$name passed"; exit 0 ;;
        waiting) echo "Waiting for $name"; sleep 30 ;;
        *) echo "::error::$name did not pass ($result)"; exit 1 ;;
    esac
done
