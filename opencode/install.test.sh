#!/bin/sh
# Tests for install.sh. Run from anywhere: opencode/install.test.sh
# Uses a throwaway HOME/XDG_CONFIG_HOME, so it never touches real config.

set -u

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
install=$script_dir/install.sh
plugin_dir=$script_dir
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

fail() {
    printf 'FAIL: %s\n' "$*" >&2
    exit 1
}

# assert_json <file> <python expression over `data` that must be truthy>
assert_json() {
    python3 - "$1" "$2" <<'PY' || fail "assertion failed for $1: $2"
import json, sys
with open(sys.argv[1], encoding="utf-8") as handle:
    data = json.load(handle)
assert eval(sys.argv[2], {"__builtins__": {}}, {"data": data, "len": len})
PY
}

run() { # run <description> <expected-status> <args...>
    desc=$1; want=$2; shift 2
    if "$@" >"$tmp/out" 2>"$tmp/err"; then got=0; else got=$?; fi
    [ "$got" -eq "$want" ] || fail "$desc: expected exit $want, got $got (stderr: $(cat "$tmp/err"))"
    printf 'ok - %s\n' "$desc"
}

export HOME=$tmp/home
export XDG_CONFIG_HOME=$tmp/xdg
unset PATH_DIFFREVIEW 2>/dev/null || true
config=$XDG_CONFIG_HOME/opencode/cli.json

# 1. Fresh install creates cli.json with schema and the plugin path.
run "fresh install" 0 "$install"
[ -f "$config" ] || fail "fresh install did not create $config"
assert_json "$config" "data['\$schema'] == 'https://opencode.ai/v2/cli.json'"
assert_json "$config" "data['plugins'] == ['$plugin_dir']"
grep -q "Installed diffreview plugin" "$tmp/out" || fail "fresh install printed no confirmation"

# 2. Reinstalling is a no-op and leaves the file untouched.
cp "$config" "$tmp/before"
run "reinstall is a no-op" 0 "$install"
cmp -s "$config" "$tmp/before" || fail "reinstall rewrote cli.json"
grep -q "already installed" "$tmp/out" || fail "reinstall did not report already installed"

# 3. Existing settings and other plugins are preserved; ours is appended.
mkdir -p "$tmp/other"
cat >"$tmp/other/cli.json" <<EOF
{
  "\$schema": "https://opencode.ai/v2/cli.json",
  "theme": {"name": "tokyonight"},
  "plugins": ["opencode.example", {"package": "@example/tui", "options": {"compact": true}}]
}
EOF
run "install preserves existing config" 0 "$install" --config "$tmp/other/cli.json"
assert_json "$tmp/other/cli.json" "data['theme'] == {'name': 'tokyonight'}"
assert_json "$tmp/other/cli.json" "data['plugins'][0] == 'opencode.example'"
assert_json "$tmp/other/cli.json" "data['plugins'][1] == {'package': '@example/tui', 'options': {'compact': True}}"
assert_json "$tmp/other/cli.json" "data['plugins'][2] == '$plugin_dir'"

# 4. An object-form entry for this plugin counts as already installed.
cat >"$tmp/other/cli.json" <<EOF
{"plugins": [{"package": "$plugin_dir", "options": {}}]}
EOF
run "object-form entry is recognised" 0 "$install" --config "$tmp/other/cli.json"
assert_json "$tmp/other/cli.json" "len(data['plugins']) == 1"

# 4b. Duplicate entries are deduplicated without dropping hand-set options.
mkdir -p "$tmp/dup"
cat >"$tmp/dup/cli.json" <<EOF
{"plugins": ["$plugin_dir", {"package": "$plugin_dir", "options": {"model": "provider/model-id"}}]}
EOF
run "duplicate entries are deduplicated" 0 "$install" --config "$tmp/dup/cli.json"
assert_json "$tmp/dup/cli.json" "len(data['plugins']) == 1"
assert_json "$tmp/dup/cli.json" "data['plugins'][0]['package'] == '$plugin_dir'"
assert_json "$tmp/dup/cli.json" "data['plugins'][0]['options'] == {'model': 'provider/model-id'}"

# 5. Uninstall removes only our entry and drops an emptied plugins key.
run "uninstall removes our entry" 0 "$install" --uninstall --config "$tmp/other/cli.json"
assert_json "$tmp/other/cli.json" "'plugins' not in data"
run "uninstall when absent is a no-op" 0 "$install" --uninstall --config "$tmp/other/cli.json"

# 6. Invalid JSON is refused and left untouched.
printf '{not json' >"$tmp/other/cli.json"
cp "$tmp/other/cli.json" "$tmp/before"
run "invalid JSON is refused" 1 "$install" --config "$tmp/other/cli.json"
cmp -s "$tmp/other/cli.json" "$tmp/before" || fail "invalid JSON file was modified"

# 7. --dry-run prints the result without writing.
rm -f "$tmp/dry/cli.json"
"$install" --config "$tmp/dry/cli.json" --dry-run >"$tmp/dry.out" 2>/dev/null ||
    fail "--dry-run failed"
[ ! -e "$tmp/dry/cli.json" ] || fail "--dry-run wrote a file"
python3 - "$tmp/dry.out" <<'PY' || fail "--dry-run output is not the expected JSON"
import json, sys
with open(sys.argv[1], encoding="utf-8") as handle:
    data = json.load(handle)
assert data["plugins"], "dry-run output has no plugins"
PY

# 8. Without XDG_CONFIG_HOME, HOME/.config is used.
unset XDG_CONFIG_HOME
run "falls back to ~/.config" 0 "$install"
[ -f "$HOME/.config/opencode/cli.json" ] || fail "no cli.json under HOME/.config"

printf 'All install.sh tests passed.\n'