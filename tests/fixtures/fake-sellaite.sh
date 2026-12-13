#!/usr/bin/env bash
# Mock `sellaite mcp serve-mcp`: answers initialize and start_desktop over stdio, creates the
# desktop directory under $FAKE_SELLAITE_ROOT, and removes it when stdin closes.
set -u
root="${FAKE_SELLAITE_ROOT:?}"
mkdir -p "$root"
printf '%s\n' "$*" > "$root/args"
id="fake$$"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$root/requests"
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"fake-sellaite","version":"0"}}}'
      ;;
    *'"name":"start_desktop"'*)
      if [ -n "${FAKE_SELLAITE_FAIL:-}" ]; then
        printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"fake sway failed to start"}],"isError":true}}'
      else
        dir="$root/sel.$id"
        mkdir -p "$dir"
        : > "$dir/wayland-1"
        printf '{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"{\\"Id\\":\\"%s\\",\\"WaylandDisplay\\":\\"wayland-1\\",\\"XdgRuntimeDir\\":\\"%s\\"}"}]}}\n' "$id" "$dir"
        echo "$id" >> "$root/started"
      fi
      ;;
  esac
done
rm -rf "$root/sel.$id"
echo "$id" >> "$root/torn-down"
