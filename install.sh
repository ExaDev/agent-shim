#!/usr/bin/env sh
set -eu

# Downloads the latest GitHub Release binary for the running platform and installs it as `agent-shim` in ~/.local/bin (or $AGENT_SHIM_INSTALL_DIR, if set). That is the only thing this script does to your PATH: it never touches the `claude` command. `agent-shim run [args...]` reaches the same launcher a `claude`-named binary would, so nothing further is needed to use every feature. For the shorter `claude @<name>` form, run `agent-shim shim enable` afterwards, a separate and reversible step (`agent-shim shim disable` undoes it).
#
# macOS and Linux only: this is a POSIX shell script, and Windows has no `sh` to pipe it into. Windows users get the same two commands through Scoop (see the README's Install section).

repo="ExaDev/agent-shim"

install_dir="${AGENT_SHIM_INSTALL_DIR:-$HOME/.local/bin}"
mkdir -p "$install_dir"
target="$install_dir/agent-shim"
legacy_target="$install_dir/claude-use"

# The project was named claude-use until it was renamed to agent-shim. The old name stays a symlink beside the new one so existing scripts and shell history keep working; any earlier copy of the old executable is replaced by it.
link_legacy_name() {
  rm -f "$legacy_target"
  ln -s agent-shim "$legacy_target"
}

os=$(uname -s)
arch=$(uname -m)

case "$os" in
  Darwin)
    case "$arch" in
      arm64) asset="agent-shim-macos-arm64" ;;
      x86_64) asset="agent-shim-macos-x64" ;;
      *) echo "error: unsupported macOS architecture '$arch'" >&2; exit 1 ;;
    esac
    ;;
  Linux)
    case "$arch" in
      aarch64 | arm64) asset="agent-shim-linux-arm64" ;;
      x86_64) asset="agent-shim-linux-x64" ;;
      *) echo "error: unsupported Linux architecture '$arch'" >&2; exit 1 ;;
    esac
    ;;
  *)
    echo "error: unsupported platform '$os'. On Windows, use Scoop instead:" >&2
    echo "  scoop bucket add agent-shim https://github.com/ExaDev/scoop-agent-shim" >&2
    echo "  scoop install agent-shim" >&2
    exit 1
    ;;
esac

tmp_dir=$(mktemp -d)
trap 'rm -rf "$tmp_dir"' EXIT

base_url="https://github.com/$repo/releases/latest/download"
echo "Downloading $asset..."
curl -fsSL --retry 3 -o "$tmp_dir/$asset" "$base_url/$asset"
curl -fsSL --retry 3 -o "$tmp_dir/$asset.sha256" "$base_url/$asset.sha256"

expected_sha=$(awk '{print $1}' "$tmp_dir/$asset.sha256")
if command -v shasum >/dev/null 2>&1; then
  actual_sha=$(shasum -a 256 "$tmp_dir/$asset" | awk '{print $1}')
elif command -v sha256sum >/dev/null 2>&1; then
  actual_sha=$(sha256sum "$tmp_dir/$asset" | awk '{print $1}')
else
  echo "error: neither shasum nor sha256sum is available to verify the download" >&2
  exit 1
fi
if [ "$actual_sha" != "$expected_sha" ]; then
  echo "error: checksum mismatch for $asset (expected $expected_sha, got $actual_sha)" >&2
  exit 1
fi

chmod +x "$tmp_dir/$asset"

rm -f "$target"
if ln "$tmp_dir/$asset" "$target" 2>/dev/null; then
  :
else
  # Cross-device or otherwise hardlink-incapable filesystem: fall back to a plain copy.
  cp "$tmp_dir/$asset" "$target"
  chmod 755 "$target"
fi
link_legacy_name
echo "installed $target"

echo
echo "Want a \`claude\` command too? Run: $target shim enable"
