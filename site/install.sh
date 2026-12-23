#!/usr/bin/env sh
# Morpheus installer (https://getmorpheus.sh | https://getmorpheus.dev/install.sh)
# Installs a checksum-verified GitHub Release binary when available, or falls
# back to `cargo install --locked --git` or `nix profile install`.
#
# Optional environment variables:
#   MORPHEUS_VERSION      Pin a specific release tag (e.g. v0.2.0-beta.4)
#   MORPHEUS_CHANNEL      Set to "stable" to skip pre-releases
#   MORPHEUS_INSTALL_DIR  Destination directory (default: $HOME/.local/bin)
set -eu

REPO="${MORPHEUS_REPO:-ARelaxedScholar/morpheus}"
BIN_NAME="morpheus"
INSTALL_DIR="${MORPHEUS_INSTALL_DIR:-$HOME/.local/bin}"
VERSION="${MORPHEUS_VERSION:-}"
CHANNEL="${MORPHEUS_CHANNEL:-}"
TMPDIR_INSTALL=""

info()  { printf '\033[1;36m◆\033[0m %s\n' "$1"; }
ok()    { printf '\033[1;32m✓\033[0m %s\n' "$1"; }
warn()  { printf '\033[1;33m!\033[0m %s\n' "$1"; }
die()   { printf '\033[1;31m✗\033[0m %s\n' "$1" >&2; exit 1; }

cleanup() {
  if [ -n "$TMPDIR_INSTALL" ] && [ -d "$TMPDIR_INSTALL" ]; then
    rm -rf "$TMPDIR_INSTALL"
  fi
}
trap cleanup EXIT INT TERM

check_platform() {
  os_raw="$(uname -s 2>/dev/null || printf 'unknown')"
  os_lower="$(printf '%s' "$os_raw" | tr '[:upper:]' '[:lower:]')"

  case "$os_lower" in
    mingw*|msys*|cygwin*|windows_nt*)
      warn "Native Windows shells (${os_raw}) are not supported directly."
      printf 'Install and run Morpheus inside WSL2 instead:\n' >&2
      printf '  1. In PowerShell (Administrator): wsl --install\n' >&2
      printf '  2. Open your WSL2 Linux terminal and run:\n' >&2
      printf '     curl -fsSL https://getmorpheus.sh | sh\n' >&2
      exit 1
      ;;
  esac
}

is_musl_linux() {
  for loader in /lib/ld-musl-*.so.1 /usr/lib/ld-musl-*.so.1; do
    if [ -e "$loader" ]; then
      return 0
    fi
  done
  if command -v ldd >/dev/null 2>&1; then
    if ldd --version 2>&1 | grep -qi 'musl'; then
      return 0
    fi
  fi
  return 1
}

detect_target() {
  os="$(uname -s | tr '[:upper:]' '[:lower:]')"
  arch="$(uname -m)"

  case "$os" in
    linux)
      if is_musl_linux; then
        os_part="unknown-linux-musl"
      else
        os_part="unknown-linux-gnu"
      fi
      ;;
    darwin) os_part="apple-darwin" ;;
    *)      return 1 ;;
  esac

  case "$arch" in
    x86_64|amd64)  arch_part="x86_64" ;;
    aarch64|arm64) arch_part="aarch64" ;;
    *)             return 1 ;;
  esac

  printf '%s-%s' "$arch_part" "$os_part"
}

valid_tag() {
  case "$1" in
    ""|*..*|*/*|*\\*) return 1 ;;
  esac
  printf '%s\n' "$1" | grep -Eq '^[A-Za-z0-9._+-]+$'
}

extract_first_tag() {
  # Parse the first "tag_name" value from GitHub API JSON (compact or pretty).
  match="$(grep -o '"tag_name"[[:space:]]*:[[:space:]]*"[^"]*"' | head -n 1 || true)"
  if [ -z "$match" ]; then
    return 1
  fi
  printf '%s\n' "$match" | sed 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/'
}

resolve_latest_tag() {
  api_headers="Accept: application/vnd.github+json"

  if [ "$CHANNEL" = "stable" ]; then
    api_urls="https://api.github.com/repos/${REPO}/releases/latest"
  else
    # Query published releases (newest first, including pre-releases) so beta
    # users are never silently downgraded to an older non-prerelease tag.
    api_urls="https://api.github.com/repos/${REPO}/releases?per_page=5 https://api.github.com/repos/${REPO}/releases/latest"
  fi

  for api_url in $api_urls; do
    json="$(curl -fsSL -H "$api_headers" "$api_url" 2>/dev/null || true)"
    if [ -n "$json" ]; then
      tag="$(printf '%s\n' "$json" | extract_first_tag || true)"
      if valid_tag "$tag"; then
        printf '%s' "$tag"
        return 0
      fi
    fi
  done

  # Fallback when GitHub REST API is rate-limited: inspect the web redirect.
  effective="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/${REPO}/releases/latest" 2>/dev/null || true)"
  case "$effective" in
    */releases/tag/*)
      tag="${effective##*/releases/tag/}"
      tag="${tag%%\?*}"
      if valid_tag "$tag"; then
        printf '%s' "$tag"
        return 0
      fi
      ;;
  esac

  return 1
}

compute_sha256() {
  file="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$file" | awk '{print tolower($1)}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$file" | awk '{print tolower($1)}'
  else
    return 1
  fi
}

verify_sha256() {
  archive="$1"
  checksum_file="$2"
  asset_name="$3"

  expected="$(awk '{print tolower($1); exit}' "$checksum_file")"
  if ! printf '%s\n' "$expected" | grep -Eq '^[0-9a-f]{64}$'; then
    die "Malformed SHA-256 checksum file for ${asset_name}; aborting install."
  fi

  actual="$(compute_sha256 "$archive" || true)"
  if [ -z "$actual" ]; then
    die "Neither sha256sum nor shasum is installed; cannot verify SHA-256 for ${asset_name}."
  fi

  if [ "$actual" != "$expected" ]; then
    die "SHA-256 mismatch for ${asset_name} (expected ${expected}, got ${actual}). Aborting install."
  fi

  ok "Verified SHA-256 checksum for ${asset_name}"
}

try_release_binary() {
  target="$(detect_target)" || return 1
  command -v curl >/dev/null 2>&1 || return 1
  command -v tar >/dev/null 2>&1 || return 1

  asset="${BIN_NAME}-${target}.tar.gz"
  if [ -n "$VERSION" ]; then
    tag="$VERSION"
    case "$tag" in
      [0-9]*) tag="v${tag}" ;;
    esac
    if ! valid_tag "$tag"; then
      die "Invalid MORPHEUS_VERSION: ${VERSION}"
    fi
  else
    tag="$(resolve_latest_tag || true)"
  fi

  if [ -n "$tag" ]; then
    base_url="https://github.com/${REPO}/releases/download/${tag}"
    info "Checking prebuilt release ${tag} for ${target}..."
  else
    base_url="https://github.com/${REPO}/releases/latest/download"
    info "Checking latest prebuilt release for ${target}..."
  fi

  TMPDIR_INSTALL="$(mktemp -d)"

  if ! curl -fsSL "${base_url}/${asset}" -o "${TMPDIR_INSTALL}/${asset}" 2>/dev/null; then
    if [ -n "$VERSION" ]; then
      die "Prebuilt release archive ${asset} not found for ${tag}. Check MORPHEUS_VERSION or build from source."
    fi
    rm -rf "$TMPDIR_INSTALL"
    TMPDIR_INSTALL=""
    return 1
  fi

  if ! curl -fsSL "${base_url}/${asset}.sha256" -o "${TMPDIR_INSTALL}/${asset}.sha256" 2>/dev/null; then
    die "Failed to download ${asset}.sha256; refusing to install unverified archive."
  fi

  verify_sha256 "${TMPDIR_INSTALL}/${asset}" "${TMPDIR_INSTALL}/${asset}.sha256" "$asset"

  tar -xzf "${TMPDIR_INSTALL}/${asset}" -C "$TMPDIR_INSTALL"
  if [ ! -f "${TMPDIR_INSTALL}/${BIN_NAME}" ]; then
    die "Release archive ${asset} did not contain ${BIN_NAME}; aborting install."
  fi

  mkdir -p "$INSTALL_DIR"
  install -m 755 "${TMPDIR_INSTALL}/${BIN_NAME}" "${INSTALL_DIR}/${BIN_NAME}"
  rm -rf "$TMPDIR_INSTALL"
  TMPDIR_INSTALL=""
  ok "Installed ${BIN_NAME} to ${INSTALL_DIR}/${BIN_NAME}"
  return 0
}

main() {
  check_platform
  info "Installing Morpheus (https://getmorpheus.dev)"

  if try_release_binary; then
    :
  elif command -v cargo >/dev/null 2>&1; then
    info "No prebuilt archive found for this platform; building from source via cargo..."
    cargo install --locked --git "https://github.com/${REPO}" morpheus-cli
    ok "Installed ${BIN_NAME} via cargo"
  elif command -v nix >/dev/null 2>&1; then
    info "No prebuilt archive found for this platform; installing via Nix flake..."
    nix profile install "github:${REPO}"
    ok "Installed ${BIN_NAME} via Nix"
  else
    die "Could not find a prebuilt release binary, cargo, or nix. Install Rust (https://rustup.rs) or Nix and re-run."
  fi

  case ":${PATH}:" in
    *":${INSTALL_DIR}:"*) ;;
    *)
      if [ -x "${INSTALL_DIR}/${BIN_NAME}" ]; then
        warn "Add ${INSTALL_DIR} to your PATH:"
        # shellcheck disable=SC2016
        printf '  export PATH="%s:$PATH"\n' "$INSTALL_DIR"
      fi
      ;;
  esac

  printf '\n\033[1;32m✓ Morpheus is ready\033[0m (100%% local Rust binary · 0 telemetry · 0 vendor configs modified)\n'
  printf '  1. \033[1;36mmorpheus\033[0m                      Launch the interactive terminal control plane\n'
  printf '  2. \033[1;36mmorpheus onboard\033[0m              30s guided setup (CLIs, 0600 API keys, Ollama, /trust & tour)\n'
  printf '  3. \033[1;36mmorpheus completions zsh\033[0m      Generate shell tab-completions (bash | zsh | fish)\n'
}

main "$@"
