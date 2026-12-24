#!/usr/bin/env bash
# Build the recall adapter and install it to ~/.local/bin/dejavu-recall.
#
# Needs cargo. Re-run this after editing adapters/recall-hook.
set -euo pipefail

repo_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
crate_dir="$repo_dir/adapters/recall-hook"
source_file="$crate_dir/target/release/dejavu-recall"
target="${DEJAVU_RECALL_TARGET:-$HOME/.local/bin/dejavu-recall}"

cargo build --release --locked --manifest-path "$crate_dir/Cargo.toml" --target-dir "$crate_dir/target"

mkdir -p "$(dirname "$target")"

if [ -e "$target" ] && ! cmp -s "$source_file" "$target"; then
  backup="$target.bak-$(date +%Y%m%d-%H%M%S)"
  cp -p "$target" "$backup"
  echo "backed up existing adapter to $backup"
fi

install -m 0755 "$source_file" "$target"
echo "installed $target"

# The native upstream release omits this checkout's project-memory extension.
# Install its dispatcher only when the native binary is already provisioned.
if [ -x "$HOME/.local/share/dejavu/bin/dejavu" ]; then
  launcher="$HOME/.local/bin/dejavu"
  if [ -e "$launcher" ] && ! cmp -s "$repo_dir/adapters/dejavu-compat.sh" "$launcher"; then
    cp -p "$launcher" "$launcher.bak-$(date +%Y%m%d-%H%M%S)"
  fi
  install -m 0755 "$repo_dir/adapters/dejavu-compat.sh" "$launcher"
  ln -sfn dejavu "$HOME/.local/bin/deja"
  echo "installed native release launcher with project-memory compatibility"
fi

cat <<'NOTE'

Registered harness hooks that call this adapter (verified 2026-12-24):
  Claude Code  ~/.claude/settings.json        UserPromptSubmit
  Codex        ~/.codex/hooks.json            UserPromptSubmit
  OpenCode     ~/.config/opencode/plugins/agent-overlay.ts   session.hook("prompt")
Changing the adapter's contents needs no hook re-registration; Codex hashes the
hook command string, not the program.
NOTE
