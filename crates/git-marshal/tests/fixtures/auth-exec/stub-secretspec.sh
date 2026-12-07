#!/bin/sh
profile=""
reason=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --profile)
      profile="$2"
      shift 2
      ;;
    --reason)
      reason="$2"
      shift 2
      ;;
    --file)
      shift 2
      ;;
    *)
      shift
      ;;
  esac
done
if [ "$profile" = "pull-request-merge" ]; then
  printf 'stub-merge-secret-xyz\n'
else
  printf 'stub-standard-secret-abc\n'
fi
