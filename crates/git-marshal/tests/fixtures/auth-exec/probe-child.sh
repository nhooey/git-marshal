#!/bin/sh
printf 'GITHUB_TOKEN=%s\nGH_TOKEN=%s\nARG=%s\n' "${GITHUB_TOKEN:-<unset>}" "${GH_TOKEN:-<unset>}" "${1:-}"
exit "${2:-0}"
