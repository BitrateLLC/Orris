#!/usr/bin/env bash
# Installs, upgrades or removes Orris on a Proxmox VE node.
set -euo pipefail

REPO="${ORRIS_REPO:-BitrateLLC/Orris}"
BIN=/usr/local/bin/orris
UNIT=/etc/systemd/system/orris.service
ENV_FILE=/etc/orris.env
CA=/etc/pve/pve-root-ca.pem
PVE_USER=orris@pve
ROLE=Orris

ACTION=install VERSION="" ARCHIVE="" PURGE=0
PANEL_URL="" AGENT_ID="" AGENT_TOKEN=""
TMP=""
trap '[[ -z "${TMP}" ]] || rm -rf "${TMP}"' EXIT

say() { printf '%s\n' "$*"; }
die() { printf 'Error: %s\n' "$*" >&2; exit 1; }

usage() {
  cat <<'EOF'
Usage: install.sh [install|upgrade|uninstall] [options]

  --panel-url URL    Address of the Thorn panel, e.g. https://panel.example.com
  --agent-id ID      Id of the cluster, from the panel
  --token TOKEN      Token of the cluster, from the panel
  --version TAG      Release to install, e.g. v0.1.0 (default: the latest)
  --file PATH        Install from a downloaded orris-*.tar.gz
  --purge            With uninstall: also remove the settings, the records and the API token

The settings are kept in /etc/orris.env, so an upgrade needs no options.
EOF
}

parse() {
  case "${1:-}" in
    install|upgrade|uninstall) ACTION="$1"; shift ;;
  esac
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --purge) PURGE=1; shift; continue ;;
      -h|--help) usage; exit 0 ;;
      --panel-url|--agent-id|--token|--version|--file) [[ $# -ge 2 ]] || die "$1 needs a value" ;;
      *) die "unknown option $1 (see --help)" ;;
    esac
    case "$1" in
      --panel-url) PANEL_URL="${2%/}" ;;
      --agent-id) AGENT_ID="$2" ;;
      --token) AGENT_TOKEN="$2" ;;
      --version) VERSION="$2" ;;
      --file) ARCHIVE="$2" ;;
    esac
    shift 2
  done
  # These end up in a file that is also read by a shell.
  [[ -z "${PANEL_URL}" || "${PANEL_URL}" =~ ^https?://[][A-Za-z0-9._:/-]+$ ]] || die "this is no panel address: ${PANEL_URL}"
  [[ "${AGENT_ID}" =~ ^[A-Za-z0-9_-]*$ ]] || die "this is no agent id: ${AGENT_ID}"
  [[ "${AGENT_TOKEN}" =~ ^[A-Za-z0-9._-]*$ ]] || die "--token has characters no token has"
}

setting() {
  [[ -f "${ENV_FILE}" ]] || return 0
  sed -n "s/^$1=//p" "${ENV_FILE}" | tail -n 1
}

# Replaces one line and leaves the others as they are.
set_setting() {
  local rest
  rest="$(grep -v "^$1=" "${ENV_FILE}" || true)"
  printf '%s\n' ${rest:+"${rest}"} "$1=$2" > "${ENV_FILE}"
}

fetch() { curl -fsSL --retry 3 -o "$2" "$1"; }

# Leaves the unpacked release in ${TMP}/release.
get_release() {
  local arch name
  case "$(uname -m)" in
    x86_64) arch=linux-amd64 ;;
    aarch64) arch=linux-arm64 ;;
    *) die "there is no release for $(uname -m)" ;;
  esac
  TMP="$(mktemp -d)"
  if [[ -z "${ARCHIVE}" ]]; then
    local base="https://github.com/${REPO}/releases"
    if [[ -z "${VERSION}" ]]; then
      VERSION="$(curl -fsSL -o /dev/null -w '%{url_effective}' "${base}/latest" || true)"
      [[ "${VERSION}" == */releases/tag/* ]] || die "cannot find the latest release of ${REPO}"
      VERSION="${VERSION##*/}"
    fi
    name="orris-${VERSION}-${arch}.tar.gz"
    say "Downloading ${name}"
    fetch "${base}/download/${VERSION}/${name}" "${TMP}/${name}" || die "cannot download ${name}"
    fetch "${base}/download/${VERSION}/SHA256SUMS.txt" "${TMP}/SHA256SUMS.txt" || die "cannot download the checksums"
    (cd "${TMP}" && grep -F "  ${name}" SHA256SUMS.txt | sha256sum -c --quiet -) || die "the checksum of ${name} is wrong"
    ARCHIVE="${TMP}/${name}"
  fi
  mkdir "${TMP}/release"
  tar -xzf "${ARCHIVE}" -C "${TMP}/release" --strip-components=1 --no-same-owner
  [[ -f "${TMP}/release/orris" && -f "${TMP}/release/orris.service" ]] || die "${ARCHIVE} is not a release of Orris"
}

token_name() { printf 'agent-%s' "$(uname -n | cut -d. -f1)"; }

# An account that may do what Orris needs and no more. Run on upgrades too: a release may
# need another permission.
prepare_pve() {
  local major="$1" privs guest secret
  # Renamed in Proxmox VE 9.
  if (( major >= 9 )); then guest=VM.GuestAgent.Unrestricted; else guest=VM.Monitor; fi
  privs="VM.Allocate VM.Audit VM.Clone VM.Console VM.Config.CPU VM.Config.Cloudinit VM.Config.Disk
    VM.Config.Memory VM.Config.Network VM.Config.Options VM.PowerMgmt VM.Snapshot ${guest}
    Datastore.AllocateSpace Datastore.Audit Sys.Audit SDN.Use"
  privs="$(xargs <<< "${privs}")"
  if pveum role list --output-format json | grep -q "\"roleid\":\"${ROLE}\""; then
    pveum role modify "${ROLE}" --privs "${privs}"
  else
    pveum role add "${ROLE}" --privs "${privs}"
  fi
  if ! pveum user list --output-format json | grep -q "\"userid\":\"${PVE_USER}\""; then
    pveum user add "${PVE_USER}" --comment "Orris, the agent of the Thorn panel"
  fi
  pveum acl modify / --users "${PVE_USER}" --roles "${ROLE}"

  [[ -z "$(setting PVE_TOKEN)" ]] || return 0
  # The secret is shown once, so a token without its setting is of no use.
  pveum user token remove "${PVE_USER}" "$(token_name)" >/dev/null 2>&1 || true
  secret="$(pveum user token add "${PVE_USER}" "$(token_name)" --privsep 0 --output-format json \
    | sed -n 's/.*"value" *: *"\([^"]*\)".*/\1/p')"
  [[ -n "${secret}" ]] || die "Proxmox VE gave no API token"
  set_setting PVE_TOKEN "${PVE_USER}!$(token_name)=${secret}"
}

install_orris() {
  local major token
  command -v pveversion >/dev/null && command -v pveum >/dev/null || die "this is not a Proxmox VE node"
  major="$(pveversion | sed -n 's|^pve-manager/\([0-9]*\).*|\1|p')"
  [[ -n "${major}" ]] && (( major >= 8 )) || die "Orris needs Proxmox VE 8 or later"
  [[ -n "${PANEL_URL:-$(setting ORRIS_PANEL_URL)}" ]] || die "--panel-url is missing"
  [[ -n "${AGENT_ID:-$(setting ORRIS_AGENT_ID)}" ]] || die "--agent-id is missing"
  [[ -n "${AGENT_TOKEN:-$(setting ORRIS_AGENT_TOKEN)}" ]] || die "--token is missing"

  get_release
  [[ -f "${ENV_FILE}" ]] || install -m 600 /dev/null "${ENV_FILE}"
  chmod 600 "${ENV_FILE}"
  [[ -z "${PANEL_URL}" ]] || set_setting ORRIS_PANEL_URL "${PANEL_URL}"
  [[ -z "${AGENT_ID}" ]] || set_setting ORRIS_AGENT_ID "${AGENT_ID}"
  [[ -z "${AGENT_TOKEN}" ]] || set_setting ORRIS_AGENT_TOKEN "${AGENT_TOKEN}"
  token="$(setting PVE_TOKEN)"
  # Someone may have made an account by hand; that one is theirs.
  if [[ -z "${token}" || "${token}" == "${PVE_USER}!"* ]]; then prepare_pve "${major}"; fi

  install -m 755 "${TMP}/release/orris" "${BIN}"
  # A unit somebody changed, for a certificate of their own say, stays.
  if [[ -f "${UNIT}" ]] && ! cmp -s "${UNIT}" "${TMP}/release/orris.service"; then
    install -m 644 "${TMP}/release/orris.service" "${UNIT}.new"
    say "${UNIT} differs from the one of this release, which is now next to it as orris.service.new"
  else
    install -m 644 "${TMP}/release/orris.service" "${UNIT}"
  fi

  (set -a; . "${ENV_FILE}"; export PVE_CA_FILE="${PVE_CA_FILE:-${CA}}"; "${BIN}" check) \
    || say "Orris runs, but see to what is listed above; 'systemctl restart orris' afterwards"
  systemctl daemon-reload
  systemctl enable --quiet orris
  systemctl restart orris
  say "$("${BIN}" --version) is installed. Log: journalctl -u orris -f"
}

uninstall_orris() {
  systemctl disable --now orris 2>/dev/null || true
  rm -f "${BIN}" "${UNIT}" "${UNIT}.new"
  systemctl daemon-reload
  if (( PURGE )); then
    rm -f "${ENV_FILE}"
    rm -rf /var/lib/private/orris /var/lib/orris
    pveum user token remove "${PVE_USER}" "$(token_name)" >/dev/null 2>&1 || true
    say "Orris and its settings are gone. The virtual machines are untouched."
  else
    say "Orris is gone. ${ENV_FILE} and /var/lib/orris are kept (--purge removes them)."
  fi
}

# In a function, so that a download that breaks off runs nothing.
main() {
  parse "$@"
  [[ "$(id -u)" -eq 0 ]] || die "run this as root"
  case "${ACTION}" in
    install|upgrade) install_orris ;;
    uninstall) uninstall_orris ;;
  esac
}

main "$@"
