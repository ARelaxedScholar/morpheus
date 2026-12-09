#!/usr/bin/env sh
# Morpheus installer (https://getmorpheus.sh | https://getmorpheus.dev/install.sh)
# Installs a prebuilt GitHub Release binary when available, or falls back to
# `nix profile install` or `cargo install --git`.
set -eu

REPO="ARelaxedScholar/morpheus"
BIN_NAME="morpheus"
INSTALL_DIR="${MORPHEUS_INSTALL_DIR:-$HOME/.local/bin}"

info()  { printf '\033[1;36m◆\033[0m %s\n' "$1"; }
ok()    { printf '\033[1;32m✓\033[0m %s\n' "$1"; }
warn()  { printf '\033[1;33m!\033[0m %s\n' "$1"; }
die()   { printf '\033[1;31m✗\033[0m %s\n' "$1" >&2; exit 1; }

detect_target() {
  os="$(uname -s | tr '[:upper:]' '[:lower:]')"
  arch="$(uname -m)"

  case "$os" in
    linux)  os_part="unknown-linux-gnu" ;;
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

try_release_binary() {
  target="$(detect_target)" || return 1
  command -v curl >/dev/null 2>&1 || return 1
  command -v tar >/dev/null 2>&1 || return 1

  url="https://github.com/${REPO}/releases/latest/download/${BIN_NAME}-${target}.tar.gz"
  tmpdir="$(mktemp -d)"
  trap 'rm -rf "$tmpdir"' EXIT

  info "Checking prebuilt release for ${target}..."
  if ! curl -fsSL "$url" -o "$tmpdir/morpheus.tar.gz" 2>/dev/null; then
    rm -rf "$tmpdir"
    trap - EXIT
    return 1
  fi

  tar -xzf "$tmpdir/morpheus.tar.gz" -C "$tmpdir"
  if [ ! -f "$tmpdir/$BIN_NAME" ]; then
    rm -rf "$tmpdir"
    trap - EXIT
    return 1
  fi

  mkdir -p "$INSTALL_DIR"
  install -m 755 "$tmpdir/$BIN_NAME" "$INSTALL_DIR/$BIN_NAME"
  rm -rf "$tmpdir"
  trap - EXIT
  ok "Installed ${BIN_NAME} to ${INSTALL_DIR}/${BIN_NAME}"
  return 0
}

main() {
  info "Installing Morpheus (https://getmorpheus.dev)"

  if try_release_binary; then
    :
  elif command -v cargo >/dev/null 2>&1; then
    info "No prebuilt archive found for this platform; building from source via cargo..."
    cargo install --git "https://github.com/${REPO}" morpheus-cli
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
        printf '  export PATH="%s:$PATH"\n' "$INSTALL_DIR"
      fi
      ;;
  esac

  printf '\nRun \033[1;36mmorpheus\033[0m to launch the control pane (use \033[1;36m/auth\033[0m inside to manage accounts), or \033[1;36mmorpheus status\033[0m to inspect your setup.\n'
}

main "$@"
