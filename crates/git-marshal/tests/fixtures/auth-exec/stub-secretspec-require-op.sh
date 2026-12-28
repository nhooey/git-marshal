#!/bin/sh
op_path="$(command -v op 2>/dev/null || true)"
if [ -z "$op_path" ]; then
  printf 'OnePassword CLI (op) is not installed.\n' >&2
  exit 1
fi
if [ -n "${STUB_OP_RECORD_FILE:-}" ]; then
  printf '%s\n' "$op_path" > "$STUB_OP_RECORD_FILE"
fi
profile=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --profile)
      profile="$2"
      shift 2
      ;;
    --reason | --file)
      shift 2
      ;;
    --)
      shift
      if [ "$profile" = "pull-request-merge" ]; then
        exec env GITHUB_TOKEN="stub-merge-secret-from-op" "$@"
      else
        exec env GITHUB_TOKEN="stub-standard-secret-from-op" "$@"
      fi
      ;;
    *)
      shift
      ;;
  esac
done
if [ "$profile" = "pull-request-merge" ]; then
  printf 'stub-merge-secret-from-op\n'
else
  printf 'stub-standard-secret-from-op\n'
fi
