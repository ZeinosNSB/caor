#!/usr/bin/env bash
set -euo pipefail

BIN_NAME="caor"
INSTALL_DIR="${CAOR_INSTALL_DIR:-$HOME/.local/bin}"

usage() {
  cat <<EOF
Usage: $(basename "$0") [options]

Uninstall the CAOR CLI binary.
Runtime state, Herdr mods, layouts, and themes are left untouched.

Options:
  --install-dir DIR   Binary directory (default: \$HOME/.local/bin)
  --prefix DIR        Shorthand for --install-dir DIR/bin
  -h, --help          Show this help message

Environment variables:
  CAOR_INSTALL_DIR
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --install-dir)
      INSTALL_DIR="${2:?missing value for --install-dir}"
      shift 2
      ;;
    --prefix)
      prefix="${2:?missing value for --prefix}"
      INSTALL_DIR="${prefix}/bin"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

if command -v systemctl >/dev/null 2>&1; then
  if systemctl --user is-active --quiet caor.service 2>/dev/null; then
    echo "WARNING: caor.service is currently active. Stop it with:"
    echo "  systemctl --user disable --now caor.service"
  fi
fi

BIN_PATH="${INSTALL_DIR}/${BIN_NAME}"
if [[ -e "${BIN_PATH}" || -L "${BIN_PATH}" ]]; then
  rm -f "${BIN_PATH}"
  echo "Removed ${BIN_PATH}"
else
  echo "Binary not found at ${BIN_PATH} (skipping)"
fi

remove_path_marker() {
  local rc_file="$1"
  if [[ -f "${rc_file}" ]] && grep -Fq "# caor-path" "${rc_file}"; then
    local tmp
    tmp="$(mktemp)"
    grep -Fv "# caor-path" "${rc_file}" > "${tmp}" || true
    mv "${tmp}" "${rc_file}"
    echo "Removed PATH entry from ${rc_file}"
  fi
}

remove_path_marker "${HOME}/.bashrc"
remove_path_marker "${HOME}/.zshrc"
remove_path_marker "${HOME}/.profile"
remove_path_marker "${XDG_CONFIG_HOME:-$HOME/.config}/fish/config.fish"
