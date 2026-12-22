#!/bin/sh
# Install the diffreview opencode plugin.
#
# Adds this checkout's opencode/ directory to the "plugins" list in
# ~/.config/opencode/cli.json (or $XDG_CONFIG_HOME/opencode/cli.json),
# preserving any other settings already in that file. Running it again
# is a no-op if the plugin is already registered.
#
# Usage:
#   opencode/install.sh [--config PATH] [--dry-run]
#   opencode/install.sh --uninstall [--config PATH]
#
# Requires python3. The plugin itself needs the `diffreview` binary on
# your PATH; the script warns if it is missing but still installs.

set -eu

usage() {
    cat <<'EOF'
Usage: install.sh [--config PATH] [--dry-run]
       install.sh --uninstall [--config PATH]

Install (or, with --uninstall, remove) the diffreview opencode plugin by
editing the global cli.json, preserving other settings.

  --config PATH   Edit PATH instead of $XDG_CONFIG_HOME/opencode/cli.json
                  (default: ~/.config/opencode/cli.json)
  --dry-run       Print the resulting cli.json without writing it
  --uninstall     Remove the plugin from cli.json
  -h, --help      Show this help
EOF
}

die() {
    printf '%s\n' "install.sh: $*" >&2
    exit 1
}

config=""
uninstall=0
dry_run=0

while [ $# -gt 0 ]; do
    case "$1" in
        --config)
            [ $# -ge 2 ] || die "--config needs a path"
            config=$2
            shift 2
            ;;
        --config=*)
            config=${1#--config=}
            [ -n "$config" ] || die "--config needs a path"
            shift
            ;;
        --uninstall)
            uninstall=1
            shift
            ;;
        --dry-run)
            dry_run=1
            shift
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        --)
            shift
            break
            ;;
        -*)
            printf 'install.sh: unknown option: %s\n' "$1" >&2
            usage >&2
            exit 2
            ;;
        *)
            printf 'install.sh: unexpected argument: %s\n' "$1" >&2
            usage >&2
            exit 2
            ;;
    esac
done
[ $# -eq 0 ] || die "unexpected argument: $1"

# The plugin directory is this script's directory, so the script works
# from any checkout, wherever it lives.
plugin_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
[ -f "$plugin_dir/package.json" ] && [ -f "$plugin_dir/tui.ts" ] ||
    die "this does not look like the diffreview opencode plugin directory: $plugin_dir"

if [ -z "$config" ]; then
    if [ -n "${XDG_CONFIG_HOME:-}" ]; then
        config=$XDG_CONFIG_HOME/opencode/cli.json
    elif [ -n "${HOME:-}" ]; then
        config=$HOME/.config/opencode/cli.json
    else
        die "neither XDG_CONFIG_HOME nor HOME is set; pass --config PATH"
    fi
fi

command -v python3 >/dev/null 2>&1 ||
    die "python3 is required to edit cli.json safely"

if [ "$uninstall" -eq 0 ] && ! command -v diffreview >/dev/null 2>&1; then
    printf '%s\n' \
        "warning: 'diffreview' is not on your PATH; install it first" \
        "  (cargo install --locked --path .) or the /diffreview command will not run." >&2
fi

# Passed as environment variables so paths with spaces survive intact.
export DIFFREVIEW_INSTALL_CONFIG=$config
export DIFFREVIEW_INSTALL_PLUGIN_DIR=$plugin_dir
export DIFFREVIEW_INSTALL_UNINSTALL=$uninstall
export DIFFREVIEW_INSTALL_DRY_RUN=$dry_run

python3 - <<'PY'
import json
import os
import sys
import tempfile
from pathlib import Path
from urllib.parse import unquote

SCHEMA = "https://opencode.ai/v2/cli.json"


def die(message):
    print(f"install.sh: {message}", file=sys.stderr)
    raise SystemExit(1)


def decode_entry(value):
    """Return the filesystem path an entry points at, or None if it is not one."""
    if not isinstance(value, str):
        return None
    if value.startswith("file://"):
        rest = value[len("file://"):]
        if rest.startswith("localhost/"):
            rest = rest[len("localhost"):]
        value = unquote(rest)
    return value


def is_plugin_entry(entry, plugin_dir, config_dir):
    """True if a plugins entry refers to plugin_dir, in string or object form."""
    candidate = decode_entry(entry if isinstance(entry, str) else entry.get("package") if isinstance(entry, dict) else None)
    if candidate is None:
        return False
    path = Path(candidate)
    if not path.is_absolute():
        path = config_dir / path
    try:
        return path.resolve() == plugin_dir.resolve()
    except (OSError, RuntimeError):
        return False


def load_config(config_path):
    if not config_path.exists():
        return {}
    try:
        text = config_path.read_text(encoding="utf-8")
    except OSError as error:
        die(f"cannot read {config_path}: {error}")
    if not text.strip():
        return {}
    try:
        data = json.loads(text)
    except json.JSONDecodeError as error:
        die(f"{config_path} is not valid JSON ({error}); fix it by hand and re-run")
    if not isinstance(data, dict):
        die(f"{config_path} must contain a JSON object at the top level")
    return data


def with_schema(data):
    if "$schema" not in data:
        return {"$schema": SCHEMA, **data}
    return data


def main():
    config_path = Path(os.environ["DIFFREVIEW_INSTALL_CONFIG"]).expanduser()
    plugin_dir = Path(os.environ["DIFFREVIEW_INSTALL_PLUGIN_DIR"])
    uninstall = os.environ["DIFFREVIEW_INSTALL_UNINSTALL"] == "1"
    dry_run = os.environ["DIFFREVIEW_INSTALL_DRY_RUN"] == "1"
    if not plugin_dir.is_dir():
        die(f"plugin directory not found: {plugin_dir}")

    data = load_config(config_path)
    plugins = data.get("plugins", [])
    if not isinstance(plugins, list):
        die(f'"plugins" in {config_path} is not an array; fix it by hand and re-run')

    matching = [entry for entry in plugins if is_plugin_entry(entry, plugin_dir, config_path.parent)]
    kept = [entry for entry in plugins if not is_plugin_entry(entry, plugin_dir, config_path.parent)]

    if uninstall:
        if not matching:
            print(f"diffreview plugin is not installed in {config_path}")
            return
        if kept:
            data["plugins"] = kept
        else:
            data.pop("plugins", None)
        past = "Removed"
    else:
        if len(matching) == 1 and len(kept) + 1 == len(plugins):
            print(f"diffreview plugin already installed in {config_path}")
            return
        data = with_schema(data)
        # Deduplicating must not drop options a user set by hand, so keep the
        # first object-form entry verbatim instead of always writing a string.
        entry = next((item for item in matching if isinstance(item, dict)), str(plugin_dir))
        data["plugins"] = [*kept, entry]
        past = "Installed"

    rendered = json.dumps(data, indent=2, ensure_ascii=False) + "\n"
    if dry_run:
        action = "Removing" if uninstall else "Installing"
        print(f"# {action} diffreview plugin in {config_path} (dry run)", file=sys.stderr)
        sys.stdout.write(rendered)
        return

    try:
        config_path.parent.mkdir(parents=True, exist_ok=True)
        mode = config_path.stat().st_mode & 0o777 if config_path.exists() else 0o644
        fd, tmp_name = tempfile.mkstemp(dir=config_path.parent, prefix=".cli.json.", suffix=".tmp")
        try:
            with os.fdopen(fd, "w", encoding="utf-8") as handle:
                handle.write(rendered)
                handle.flush()
                os.fsync(handle.fileno())
            os.chmod(tmp_name, mode)
            os.replace(tmp_name, config_path)
        except BaseException:
            try:
                os.unlink(tmp_name)
            except OSError:
                pass
            raise
    except OSError as error:
        die(f"cannot write {config_path}: {error}")

    print(f"{past} diffreview plugin in {config_path}")


main()
PY