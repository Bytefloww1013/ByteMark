#!/usr/bin/env bash
# Install a pinned OpenCode CLI binary into an isolated directory.
# Defaults to npm (@opencode/cli@<version>) for deterministic caching on GitHub runners,
# with optional fallback to the official installer script.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=scripts/lib.sh
source "${SCRIPT_DIR}/lib.sh"

oa_install_opencode() {
  local version="${1:?version required}"
  local install_dir="${2:?install_dir required}"
  local method="${3:-npm}"

  mkdir -p "${install_dir}"

  case "${method}" in
    npm)
      oa_require_cmd npm
      local bin_path="${install_dir}/node_modules/.bin/opencode"
      if [[ ! -x "${bin_path}" ]]; then
        npm install --no-audit --no-fund --prefix "${install_dir}" "@opencode/cli@${version}" >&2
      fi
      if [[ ! -x "${bin_path}" ]]; then
        oa_error "npm installed @opencode/cli@${version}, but '${bin_path}' was not found."
        return 1
      fi
      printf '%s\n' "${bin_path}"
      ;;
    installer)
      oa_require_cmd curl bash
      local bin_path="${install_dir}/.opencode/bin/opencode"
      if [[ ! -x "${bin_path}" ]]; then
        local shim_dir
        shim_dir="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/opencode-installer.XXXXXXXX")"
        trap 'rm -rf -- "${shim_dir}"' RETURN
        printf '#!/usr/bin/env bash\nprintf "0.0.0\\n"\n' >"${shim_dir}/opencode"
        chmod 700 "${shim_dir}/opencode"
        curl -fsSL "https://opencode.ai/v2/install" | \
          HOME="${install_dir}" TMPDIR="${shim_dir}" PATH="${shim_dir}:${PATH}" GITHUB_PATH=/dev/null \
          bash -s -- --version "${version}" --no-modify-path >&2
      fi
      if [[ ! -x "${bin_path}" ]]; then
        oa_error "OpenCode installer completed, but '${bin_path}' was not found."
        return 1
      fi
      printf '%s\n' "${bin_path}"
      ;;
    *)
      oa_error "Unsupported install-method '${method}'. Use 'npm' or 'installer'."
      return 1
      ;;
  esac
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  bin_path="$(oa_install_opencode "${OPENCODE_VERSION:?OPENCODE_VERSION required}" "${OPENCODE_INSTALL_DIR:?OPENCODE_INSTALL_DIR required}" "${INSTALL_METHOD:-npm}")"
  "${bin_path}" --version >&2
  oa_set_output "opencode-bin" "${bin_path}"
fi
