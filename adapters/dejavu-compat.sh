#!/bin/sh
# Keep the local project-memory extension available beside the native release.
set -eu

if [ "${1-}" = memory ] && [ "${2-}" = project ]; then
  exec "$HOME/.bun/bin/bun" "$HOME/dejavu/src/cli.ts" "$@"
fi

exec "$HOME/.local/share/dejavu/bin/dejavu" "$@"
