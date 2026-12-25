#!/usr/bin/env bash
set -euo pipefail

BIN_NAME="caor"
DEFAULT_REPO="ZeinosNSB/caor"
REPO="${CAOR_REPO:-$DEFAULT_REPO}"
VERSION="${CAOR_VERSION:-latest}"
INSTALL_DIR="${CAOR_INSTALL_DIR:-$HOME/.local/bin}"
SHARE_DIR="${CAOR_SHARE_DIR:-$HOME/.local/share/caor/dist}"
FROM_SOURCE=0
MODIFY_PATH=1
WITH_HERDR_APP=0
APP_INSTALL_ARGS=()

usage() {
  cat <<EOF
Usage:
  curl -fsSL https://raw.githubusercontent.com/${DEFAULT_REPO}/main/scripts/install.sh | bash
  curl -fsSL https://raw.githubusercontent.com/${DEFAULT_REPO}/main/scripts/install.sh | CAOR_VERSION=v0.1.0 bash

Install the CAOR CLI binary from GitHub Releases (with SHA256 verification)
and add its directory to your shell PATH.

Options:
  --install-dir DIR   Binary destination directory (default: \$HOME/.local/bin)
  --prefix DIR        Shorthand for --install-dir DIR/bin
  --repo OWNER/REPO   GitHub repository hosting releases (default: ${DEFAULT_REPO})
  --version TAG       Release tag to download (default: latest)
  --from-source       Build from a local source checkout with cargo --release --locked
  --with-herdr-app    Also install CAOR mods and patch Herdr App layout via \`caor app-install\`
  -- [ARGS...]        Extra arguments forwarded to \`caor app-install\` (with --with-herdr-app)
  --no-path           Do not modify shell profile files
  -h, --help          Show this help message

Environment variables:
  CAOR_REPO, CAOR_VERSION, CAOR_INSTALL_DIR, CAOR_SHARE_DIR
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
    --repo)
      REPO="${2:?missing value for --repo}"
      shift 2
      ;;
    --version)
      VERSION="${2:?missing value for --version}"
      shift 2
      ;;
    --from-source)
      FROM_SOURCE=1
      shift
      ;;
    --with-herdr-app)
      WITH_HERDR_APP=1
      shift
      ;;
    --no-path)
      MODIFY_PATH=0
      shift
      ;;
    --)
      shift
      APP_INSTALL_ARGS=("$@")
      break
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

TMP_DIR=""
cleanup() {
  if [[ -n "${TMP_DIR}" && -d "${TMP_DIR}" ]]; then
    rm -rf "${TMP_DIR}"
  fi
}
trap cleanup EXIT

install_binary() {
  local bin_src="$1"
  mkdir -p "${INSTALL_DIR}"
  install -m 0755 "${bin_src}" "${INSTALL_DIR}/${BIN_NAME}"
  echo "Installed ${BIN_NAME} to ${INSTALL_DIR}/${BIN_NAME}"
}

install_assets() {
  local asset_root="$1"
  mkdir -p "${SHARE_DIR}"
  local share_parent
  share_parent="$(dirname "${SHARE_DIR}")"
  if [[ -d "${share_parent}" && "$(basename "${share_parent}")" == "caor" ]]; then
    chmod 700 "${share_parent}"
  fi
  for asset in mods layouts themes integrations; do
    if [[ -d "${asset_root}/${asset}" && ! -L "${asset_root}/${asset}" ]]; then
      rm -rf "${SHARE_DIR:?}/${asset}"
      cp -R "${asset_root}/${asset}" "${SHARE_DIR}/${asset}"
    fi
  done
}

ensure_path() {
  local dir="$1"
  if [[ "${MODIFY_PATH}" -eq 0 ]]; then
    return 0
  fi
  case ":${PATH}:" in
    *":${dir}:"*) return 0 ;;
  esac

  local shell_name rc_file line
  shell_name="$(basename "${SHELL:-}")"
  case "${shell_name}" in
    fish)
      rc_file="${XDG_CONFIG_HOME:-$HOME/.config}/fish/config.fish"
      line="fish_add_path \"${dir}\" # caor-path"
      ;;
    zsh)
      rc_file="${HOME}/.zshrc"
      line="export PATH=\"${dir}:\$PATH\" # caor-path"
      ;;
    bash)
      rc_file="${HOME}/.bashrc"
      line="export PATH=\"${dir}:\$PATH\" # caor-path"
      ;;
    *)
      rc_file="${HOME}/.profile"
      line="export PATH=\"${dir}:\$PATH\" # caor-path"
      ;;
  esac

  mkdir -p "$(dirname "${rc_file}")"
  touch "${rc_file}"
  if grep -Fq "# caor-path" "${rc_file}" || grep -Fq "${dir}" "${rc_file}"; then
    echo "PATH entry already present in ${rc_file}"
  else
    printf '\n%s\n' "${line}" >> "${rc_file}"
    echo "Added ${dir} to PATH in ${rc_file}"
  fi
  echo "Reload your shell or run: source \"${rc_file}\""
}

download_release() {
  local os arch suffix base_url archive_name archive_path sums_path
  os="$(uname -s)"
  arch="$(uname -m)"
  case "${os}:${arch}" in
    Linux:x86_64)
      suffix="linux-x86_64"
      ;;
    Darwin:arm64)
      suffix="macos-arm64"
      ;;
    *)
      echo "Unsupported platform: ${os} ${arch} (supported: Linux x86_64, macOS arm64)." >&2
      exit 1
      ;;
  esac

  command -v curl >/dev/null 2>&1 || { echo "curl is required to download releases." >&2; exit 1; }
  command -v tar >/dev/null 2>&1 || { echo "tar is required to extract releases." >&2; exit 1; }
  local sha_cmd=""
  if command -v sha256sum >/dev/null 2>&1; then
    sha_cmd="sha256sum -c -"
  elif command -v shasum >/dev/null 2>&1; then
    sha_cmd="shasum -a 256 -c -"
  else
    echo "sha256sum or shasum is required to verify releases." >&2
    exit 1
  fi

  if [[ "${VERSION}" == "latest" ]]; then
    base_url="https://github.com/${REPO}/releases/latest/download"
    VERSION="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/${REPO}/releases/latest" | sed 's|.*/||')"
    if [[ -z "${VERSION}" || "${VERSION}" == "latest" ]]; then
      echo "Could not resolve latest release tag for ${REPO}." >&2
      exit 1
    fi
  else
    base_url="https://github.com/${REPO}/releases/download/${VERSION}"
  fi

  if [[ ! "${VERSION}" =~ ^[A-Za-z0-9._-]+$ ]]; then
    echo "Invalid version tag: ${VERSION}" >&2
    exit 1
  fi

  TMP_DIR="$(mktemp -d)"
  archive_name="caor-${VERSION}-${suffix}.tar.gz"
  archive_path="${TMP_DIR}/${archive_name}"
  sums_path="${TMP_DIR}/SHA256SUMS.txt"

  echo "Downloading ${archive_name} from ${REPO}..."
  curl -fsSL "${base_url}/${archive_name}" -o "${archive_path}"
  curl -fsSL "${base_url}/SHA256SUMS.txt" -o "${sums_path}"

  echo "Verifying SHA256 checksum..."
  (cd "${TMP_DIR}" && awk -v f="${archive_name}" '$2 == f || $2 == "*"f { print; found=1 } END { exit !found }' SHA256SUMS.txt | ${sha_cmd})

  tar -C "${TMP_DIR}" -xzf "${archive_path}"
  local unpacked="${TMP_DIR}/caor-${VERSION}-${suffix}"
  install_binary "${unpacked}/${BIN_NAME}"
  install_assets "${unpacked}"
}

if [[ "${FROM_SOURCE}" -eq 1 ]]; then
  if [[ -z "${BASH_SOURCE[0]:-}" ]]; then
    echo "--from-source must be run from a local checkout." >&2
    exit 1
  fi
  ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
  command -v cargo >/dev/null 2>&1 || { echo "cargo is required for --from-source." >&2; exit 1; }
  echo "Building ${BIN_NAME} from source..."
  cargo build --release --locked --manifest-path "${ROOT_DIR}/Cargo.toml" -p caor
  install_binary "${ROOT_DIR}/target/release/${BIN_NAME}"
  install_assets "${ROOT_DIR}"
else
  download_release
fi

ensure_path "${INSTALL_DIR}"

if [[ "${WITH_HERDR_APP}" -eq 1 ]]; then
  echo "Installing CAOR Herdr App mods and layout..."
  "${INSTALL_DIR}/${BIN_NAME}" app-install --source "${SHARE_DIR}" ${APP_INSTALL_ARGS[@]+"${APP_INSTALL_ARGS[@]}"}
else
  echo "Tip: to install CAOR mods & layout into Herdr App, run: caor app-install"
fi
