#!/bin/sh
# Install telex from GitHub Releases.
#
#   curl -fsSL https://raw.githubusercontent.com/lossyrob/telex/main/install.sh | sh
#
# Options (environment variables):
#   TELEX_INSTALL_ROOT versioned install root (default: $HOME/.local/share/telex)
#   TELEX_INSTALL_DIR  legacy override; if it ends in /bin, its parent is used as TELEX_INSTALL_ROOT
#   TELEX_VERSION      version tag to install (default: latest)
#   TELEX_UPGRADE_API_BASE / TELEX_UPGRADE_DOWNLOAD_BASE
#                      trusted release mirror overrides (default: GitHub)
#   GITHUB_TOKEN       optional, raises GitHub API rate limits
set -eu

REPO="lossyrob/telex"
api_base="${TELEX_UPGRADE_API_BASE:-https://api.github.com}"
download_base="${TELEX_UPGRADE_DOWNLOAD_BASE:-https://github.com}"
if [ -n "${TELEX_INSTALL_ROOT:-}" ]; then
  install_root="${TELEX_INSTALL_ROOT}"
elif [ -n "${TELEX_INSTALL_DIR:-}" ]; then
  case "${TELEX_INSTALL_DIR}" in
    */bin) install_root="$(dirname "${TELEX_INSTALL_DIR}")" ;;
    *) install_root="${TELEX_INSTALL_DIR}" ;;
  esac
else
  install_root="$HOME/.local/share/telex"
fi
bin_dir="${install_root}/bin"
path_dir="${bin_dir}"
legacy_link=""
if [ -z "${TELEX_INSTALL_ROOT:-}" ] && [ -z "${TELEX_INSTALL_DIR:-}" ]; then
  path_dir="$HOME/.local/bin"
  legacy_link="${path_dir}/telex"
fi

say() { printf '%s\n' "$*"; }
err() { printf 'error: %s\n' "$*" >&2; exit 1; }
need() { command -v "$1" >/dev/null 2>&1 || err "missing required tool: $1"; }

# Refuse before fetching or executing a potentially older installer.
if [ -e "${install_root}/managed-entry.json" ] || [ -L "${install_root}/managed-entry.json" ]; then
  err "Managed installation. Inspect telex --json service status and use the managed upgrade path."
fi

need curl
need tar

# curl wrapper that adds a GitHub token header when available (raises rate limits).
gh_curl() {
  if [ -n "${GITHUB_TOKEN:-}" ]; then
    curl -fsSL -H "Authorization: Bearer ${GITHUB_TOKEN}" "$@"
  else
    curl -fsSL "$@"
  fi
}

os="$(uname -s)"
arch="$(uname -m)"
case "${os}-${arch}" in
  Linux-x86_64|Linux-amd64)   target="x86_64-unknown-linux-gnu" ;;
  Darwin-arm64|Darwin-aarch64) target="aarch64-apple-darwin" ;;
  Darwin-x86_64)               target="x86_64-apple-darwin" ;;
  *)
    err "unsupported platform ${os}-${arch} — install with: cargo install --git https://github.com/${REPO} --features entra" ;;
esac

# Resolve the version tag.
tag="${TELEX_VERSION:-}"
if [ -z "${tag}" ]; then
  tag="$(gh_curl "${api_base%/}/repos/${REPO}/releases/latest" \
    | grep '"tag_name"' | head -n1 | sed 's/.*"tag_name": *"\([^"]*\)".*/\1/')"
  [ -n "${tag}" ] || err "could not determine the latest release tag (is a release published?)"
fi

asset="telex-${tag}-${target}.tar.gz"
url="${download_base%/}/${REPO}/releases/download/${tag}/${asset}"

tmp="$(mktemp -d)"
trap 'rm -rf "${tmp}"' EXIT

say "Downloading ${asset} ..."
curl -fsSL "${url}" -o "${tmp}/${asset}" || err "download failed: ${url}"

# Refuse an unverified archive.
if curl -fsSL "${url}.sha256" -o "${tmp}/${asset}.sha256" 2>/dev/null; then
  expected="$(awk '{print $1}' "${tmp}/${asset}.sha256")"
  if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "${tmp}/${asset}" | awk '{print $1}')"
  else
    actual="$(shasum -a 256 "${tmp}/${asset}" | awk '{print $1}')"
  fi
  [ "${expected}" = "${actual}" ] || err "checksum mismatch for ${asset}"
  say "Checksum OK."
else
  err "missing checksum sidecar for ${asset}; refusing to install"
fi

tar -C "${tmp}" -xzf "${tmp}/${asset}"
chmod 0755 "${tmp}/telex"
if ! "${tmp}/telex" --json version --root "${install_root}" >"${tmp}/version.json"; then
  err "downloaded Telex metadata probe failed"
fi
source="${tmp}/telex"
bundled=false
if grep -q '"current_watcher"' "${tmp}/version.json"; then
  bundled=true
  source="${tmp}"
  for member in telex telex-watcher watcher_process_guard bundle.json; do
    [ -f "${tmp}/${member}" ] || err "incomplete release bundle: missing ${member}"
  done
fi
if ! "${tmp}/telex" --json upgrade --from "${source}" --version "${tag}" --root "${install_root}" --force >/dev/null; then
  err "downloaded telex ${tag} could not run the versioned installer; install a newer release or use cargo install"
fi
if [ -n "${legacy_link}" ]; then
  mkdir -p "${path_dir}"
  ln -sf "${bin_dir}/telex" "${legacy_link}" || err "could not create launcher link ${legacy_link}"
fi

say ""
say "Installed telex ${tag} under ${install_root}"
say "Launcher: ${bin_dir}/telex"
if [ "${bundled}" = true ]; then
  say "Watcher files: ${install_root}/versions/${tag}/watcher/telex-watcher"
  say "Watcher runtime setup/cutover remains explicit; see the Watcher installation guide."
else
  say "Legacy release: Telex only; no Watcher bundle installed."
fi
if [ -n "${legacy_link}" ]; then
  say "PATH shim: ${legacy_link} -> ${bin_dir}/telex"
fi
case ":${PATH}:" in
  *":${path_dir}:"*) : ;;
  *) say "Add it to your PATH:  export PATH=\"${path_dir}:\$PATH\"" ;;
esac
say "Next:  telex skill"
say "Copilot plugin marketplace:"
say "  copilot plugin marketplace add lossyrob/telex#${tag}"
say "  copilot plugin install telex@telex"
