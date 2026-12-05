#!/usr/bin/env bash
# Fetch prebuilt `noetl-control-plane` (noetl/server) and `noetl-worker`
# (noetl/worker) binaries for one target, so the CLI release archives and the
# .deb can ship them next to `noetl` / `ntl`.
#
# Nothing is compiled here: the binaries are downloaded from the noetl/server
# and noetl/worker GitHub releases with `gh release download`.  A binary that
# is not published for the requested target is skipped with a warning; the
# script never fails the release because a companion binary is missing.  It
# always ends with one summary line listing what was bundled and what is
# missing (also appended to $GITHUB_STEP_SUMMARY when set).
#
# Usage:
#   ci/fetch-companion-binaries.sh <dest_dir> <artifact_os> <artifact_arch>
#     artifact_os:   linux | darwin
#     artifact_arch: x86_64 | aarch64 | arm64 | amd64
#
# Environment:
#   NOETL_SERVER_RELEASE  noetl/server release to take noetl-control-plane from
#                         (a version like 2.3.4 / v2.3.4, or "latest"; default latest)
#   NOETL_WORKER_RELEASE  noetl/worker release to take noetl-worker from (same format)
#   GH_TOKEN              token for `gh` (github.token is enough: both repos are public)
#
# Asset matching: any asset whose name contains both the OS and an alias of the
# architecture (x86_64/amd64, aarch64/arm64) is considered, e.g.
# `noetl-control-plane-x86_64-unknown-linux-gnu.tar.gz` or
# `noetl-worker-linux-arm64`.  Archives (.tar.gz/.tgz/.zip) are unpacked and
# searched for the binary by name; a bare asset is used as the binary itself.
set -euo pipefail

if [[ $# -ne 3 ]]; then
  echo "usage: $0 <dest_dir> <artifact_os> <artifact_arch>" >&2
  exit 2
fi

DEST="$1"
OS="$2"
ARCH="$3"
mkdir -p "${DEST}"

case "${ARCH}" in
  x86_64 | amd64) ARCH_ALIASES=(x86_64 amd64) ;;
  aarch64 | arm64) ARCH_ALIASES=(aarch64 arm64) ;;
  *) ARCH_ALIASES=("${ARCH}") ;;
esac

case "${OS}" in
  darwin | macos) OS_ALIASES=(darwin apple macos) ;;
  *) OS_ALIASES=("${OS}") ;;
esac

warn() {
  echo "::warning title=$1::$2"
}

BUNDLED=()
MISSING=()

fetch_one() {
  local repo="$1" binary="$2" release="$3"
  local work
  work="$(mktemp -d)"

  local tag_args=()
  if [[ -n "${release}" && "${release}" != "latest" ]]; then
    tag_args=("v${release#v}")
  fi

  local pattern_args=()
  local os arch
  for os in "${OS_ALIASES[@]}"; do
    for arch in "${ARCH_ALIASES[@]}"; do
      pattern_args+=(--pattern "*${os}*${arch}*" --pattern "*${arch}*${os}*")
    done
  done

  if ! gh release download ${tag_args[@]+"${tag_args[@]}"} --repo "noetl/${repo}" \
    "${pattern_args[@]}" --dir "${work}/dl" >/dev/null 2>"${work}/err"; then
    warn "${binary} not bundled (${OS}-${ARCH})" \
      "No ${OS}-${ARCH} asset found in noetl/${repo} release '${release:-latest}': $(tr '\n' ' ' <"${work}/err"). The archive ships without ${binary}."
    MISSING+=("${binary}")
    rm -rf "${work}"
    return 0
  fi

  mkdir -p "${work}/x"
  local f
  for f in "${work}"/dl/*; do
    case "${f}" in
      *.sha256 | *.sha512 | *.sig | *.asc | *.pem | *.sbom* | *.json | *.txt) ;;
      *.tar.gz | *.tgz) tar -C "${work}/x" -xzf "${f}" ;;
      *.zip) unzip -q -o "${f}" -d "${work}/x" ;;
      *) cp "${f}" "${work}/x/" ;;
    esac
  done

  local found
  found="$(find "${work}/x" -type f -name "${binary}" | head -n1)"
  if [[ -z "${found}" ]]; then
    # A bare (non-archive) asset named after the binary plus a target suffix.
    found="$(find "${work}/x" -maxdepth 1 -type f -name "${binary}*" \
      ! -name '*.tar.gz' ! -name '*.tgz' ! -name '*.zip' | head -n1)"
  fi

  if [[ -z "${found}" ]]; then
    warn "${binary} not bundled (${OS}-${ARCH})" \
      "noetl/${repo} release '${release:-latest}' has a ${OS}-${ARCH} asset but no '${binary}' binary inside it. The archive ships without ${binary}."
    MISSING+=("${binary}")
  else
    install -m 0755 "${found}" "${DEST}/${binary}"
    echo "Bundled ${binary} from noetl/${repo} release '${release:-latest}' (${OS}-${ARCH})."
    BUNDLED+=("${binary}")
  fi
  rm -rf "${work}"
}

fetch_one server noetl-control-plane "${NOETL_SERVER_RELEASE:-latest}"
fetch_one worker noetl-worker "${NOETL_WORKER_RELEASE:-latest}"

# One explicit summary line per target, in the job log and (on GitHub) in the
# job summary, so an archive shipping without the companions is never silent.
join() { local IFS=','; echo "${*:-none}"; }
summary="Companion binaries (${OS}-${ARCH}): bundled=[$(join ${BUNDLED[@]+"${BUNDLED[@]}"})] missing=[$(join ${MISSING[@]+"${MISSING[@]}"})]"
echo "${summary}"
if [[ ${#MISSING[@]} -gt 0 ]]; then
  echo "::warning title=Companion binaries missing (${OS}-${ARCH})::${summary}. noetl/server and noetl/worker must attach per-target binaries to their GitHub releases for these to be bundled."
fi
if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
  echo "- ${summary}" >>"${GITHUB_STEP_SUMMARY}"
fi
