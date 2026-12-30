#!/usr/bin/env bash
# Installs, upgrades or removes Orris on a Proxmox VE node.
set -euo pipefail

REPO="${ORRIS_REPO:-BitrateLLC/Orris}"
# Everything is in here: the program, the settings, the records and a copy of this script.
DIR=/usr/local/bin/Orris
BIN="${DIR}/orris"
CONFIG="${DIR}/config.json"
STATE="${DIR}/state"
LINK=/usr/local/bin/orris
UNITS=/etc/systemd/system
REQUEST="${STATE}/upgrade-request"
CA=/etc/pve/pve-root-ca.pem
RUN_USER=orris
PVE_USER=orris@pve
ROLE=Orris
# Where 0.1.0 kept things.
OLD_ENV=/etc/orris.env
OLD_STATE=/var/lib/orris

ACTION=install VERSION="" ARCHIVE=""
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

Everything is kept in /usr/local/bin/Orris, the settings in config.json there, so an upgrade
needs no options. 'uninstall' removes all of it, and the account in Proxmox VE. The virtual
machines are never touched.
EOF
}

parse() {
  case "${1:-}" in
    install|upgrade|uninstall|upgrade-requested) ACTION="$1"; shift ;;
  esac
  while [[ $# -gt 0 ]]; do
    case "$1" in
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
  [[ -z "${PANEL_URL}" || "${PANEL_URL}" =~ ^https?://[][A-Za-z0-9._:/-]+$ ]] || die "this is no panel address: ${PANEL_URL}"
  [[ "${AGENT_ID}" =~ ^[A-Za-z0-9_-]*$ ]] || die "this is no agent id: ${AGENT_ID}"
  [[ "${AGENT_TOKEN}" =~ ^[A-Za-z0-9._-]*$ ]] || die "--token has characters no token has"
}

# The settings as they will be; put in place once they are complete.
STAGED=""

# Reads or changes the staged settings. In Perl, as Proxmox VE itself is.
config() {
  perl -MJSON::PP -e '
    use strict;
    my ($file, $do, $key, $given) = @ARGV;
    my $json = JSON::PP->new->allow_nonref;
    my $all = {};
    if (-e $file) {
      open(my $in, "<", $file) or die "Error: $file: $!\n";
      local $/;
      $all = eval { $json->decode(<$in>) };
      die "Error: config.json is no valid JSON: $@" if ref($all) ne "HASH";
    }
    if ($do eq "get") { print $all->{$key} // ""; exit; }
    if ($do eq "set") { $all->{$key} = $ENV{VALUE}; }
    elsif (!exists $all->{$key}) { $all->{$key} = $json->decode($given); }
    my @order = qw(panel_url agent_id token pve_url pve_token pve_ca_file report_interval_secs parallel_jobs);
    my %known = map { $_ => 1 } @order;
    my @keys = grep { exists $all->{$_} } @order, sort grep { !$known{$_} } keys %$all;
    open(my $out, ">", $file) or die "Error: $file: $!\n";
    print $out "{\n", join(",\n", map { "  " . $json->encode($_) . ": " . $json->encode($all->{$_}) } @keys), "\n}\n";
    close($out) or die "Error: $file: $!\n";
  ' "${STAGED}" "$@"
}

setting() { config get "$1"; }
# The value goes through the environment: everybody can see the arguments of a program.
set_setting() { VALUE="$2" config set "$1"; }
# A value in JSON, for what is not set yet.
default_setting() { config default "$1" "$2"; }

old_setting() { sed -n "s/^$1=//p" "${OLD_ENV}" | tail -n 1 | sed 's/^"\(.*\)"$/\1/'; }

take_over_old_settings() {
  local pair value
  for pair in ORRIS_PANEL_URL:panel_url ORRIS_AGENT_ID:agent_id ORRIS_AGENT_TOKEN:token \
    PVE_URL:pve_url PVE_TOKEN:pve_token PVE_CA_FILE:pve_ca_file; do
    value="$(old_setting "${pair%%:*}")"
    [[ -z "${value}" ]] || set_setting "${pair#*:}" "${value}"
  done
  for pair in ORRIS_REPORT_SECS:report_interval_secs ORRIS_PARALLEL_JOBS:parallel_jobs; do
    value="$(old_setting "${pair%%:*}")"
    [[ ! "${value}" =~ ^[1-9][0-9]*$ ]] || default_setting "${pair#*:}" "${value}"
  done
  # Taken out of the unit by who has a certificate of a public authority.
  grep -q '^Environment=PVE_CA_FILE=' "${UNITS}/orris.service" 2>/dev/null || default_setting pve_ca_file null
}

stage_settings() {
  STAGED="${TMP}/config.json"
  if [[ -f "${CONFIG}" ]]; then
    install -m 600 "${CONFIG}" "${STAGED}"
    setting panel_url >/dev/null
  elif [[ -f "${OLD_ENV}" ]]; then
    take_over_old_settings
  fi
  [[ -z "${PANEL_URL}" ]] || set_setting panel_url "${PANEL_URL}"
  [[ -z "${AGENT_ID}" ]] || set_setting agent_id "${AGENT_ID}"
  [[ -z "${AGENT_TOKEN}" ]] || set_setting token "${AGENT_TOKEN}"
  default_setting pve_url '"https://127.0.0.1:8006"'
  default_setting pve_ca_file '"pve-ca.pem"'
  default_setting report_interval_secs 30
  default_setting parallel_jobs 4
  [[ -n "$(setting panel_url)" ]] || die "--panel-url is missing"
  [[ -n "$(setting agent_id)" ]] || die "--agent-id is missing"
  [[ -n "$(setting token)" ]] || die "--token is missing"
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
  [[ -f "${TMP}/release/orris" && -f "${TMP}/release/orris.service" && -f "${TMP}/release/install.sh" ]] || die "${ARCHIVE} is not a release of Orris"
}

token_name() { printf 'agent-%s' "$(uname -n | cut -d. -f1)"; }

# An account that may do what Orris needs and no more. Run on upgrades too: a release may
# need another permission.
prepare_pve() {
  local major="$1" privs guest secret
  # Renamed in Proxmox VE 9.
  if (( major >= 9 )); then guest=VM.GuestAgent.Unrestricted; else guest=VM.Monitor; fi
  privs="VM.Allocate VM.Audit VM.Backup VM.Clone VM.Console VM.Config.CDROM VM.Config.CPU VM.Config.Cloudinit VM.Config.Disk
    VM.Config.Memory VM.Config.Network VM.Config.Options VM.Migrate VM.PowerMgmt VM.Snapshot ${guest}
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

  [[ -z "$(setting pve_token)" ]] || return 0
  # The secret is shown once, so a token without its setting is of no use.
  pveum user token remove "${PVE_USER}" "$(token_name)" >/dev/null 2>&1 || true
  secret="$(pveum user token add "${PVE_USER}" "$(token_name)" --privsep 0 --output-format json \
    | sed -n 's/.*"value" *: *"\([^"]*\)".*/\1/p')"
  [[ -n "${secret}" ]] || die "Proxmox VE gave no API token"
  set_setting pve_token "${PVE_USER}!$(token_name)=${secret}"
}

# The records of 0.1.0 say how much traffic was used and which jobs are done.
prepare_state() {
  [[ ! -d "${STATE}" ]] || return 0
  rm -rf "${STATE}.new"
  install -d -m 700 "${STATE}.new"
  [[ ! -d "${OLD_STATE}/" ]] || cp -R "${OLD_STATE}/." "${STATE}.new/"
  chown -R "${RUN_USER}:${RUN_USER}" "${STATE}.new"
  mv "${STATE}.new" "${STATE}"
}

install_orris() {
  local major token unit
  command -v pveversion >/dev/null && command -v pveum >/dev/null || die "this is not a Proxmox VE node"
  major="$(pveversion | sed -n 's|^pve-manager/\([0-9]*\).*|\1|p')"
  [[ -n "${major}" ]] && (( major >= 8 )) || die "Orris needs Proxmox VE 8 or later"
  TMP="$(mktemp -d)"
  stage_settings
  get_release
  token="$(setting pve_token)"
  # Someone may have made an account by hand; that one is theirs.
  if [[ -z "${token}" || "${token}" == "${PVE_USER}!"* ]]; then prepare_pve "${major}"; fi

  # 0.1.0 ran as a user of the same name that is only there while it runs.
  [[ ! -f "${OLD_ENV}" ]] || systemctl stop orris 2>/dev/null || true
  if ! grep -q "^${RUN_USER}:" /etc/passwd; then
    useradd --system --user-group --no-create-home --home-dir "${DIR}" --shell /usr/sbin/nologin "${RUN_USER}"
  fi
  install -d -m 755 -o root -g root "${DIR}"
  prepare_state
  install -m 755 "${TMP}/release/orris" "${BIN}.new"
  mv -f "${BIN}.new" "${BIN}"
  install -m 640 -o root -g "${RUN_USER}" "${STAGED}" "${CONFIG}.new"
  mv -f "${CONFIG}.new" "${CONFIG}"
  install -m 755 "${TMP}/release/install.sh" "${DIR}/install.sh"
  [[ ! -f "${CA}" ]] || install -m 644 "${CA}" "${DIR}/pve-ca.pem"
  ln -sfn "${BIN}" "${LINK}"
  for unit in orris.service orris-upgrade.service orris-upgrade.path; do
    install -m 644 "${TMP}/release/${unit}" "${UNITS}/${unit}"
  done

  "${BIN}" check || say "See to what is listed above; 'systemctl restart orris' afterwards"
  systemctl daemon-reload
  systemctl enable --quiet orris orris-upgrade.path
  systemctl restart orris-upgrade.path orris
  sleep 2
  if ! systemctl is-active --quiet orris; then
    journalctl -u orris -n 20 --no-pager >&2 || true
    die "Orris does not run"
  fi
  remove_old
  say "$("${BIN}" --version) is installed in ${DIR}. Log: journalctl -u orris -f"
}

remove_old() {
  rm -f "${OLD_ENV}" "${UNITS}/orris.service.new"
  rm -rf /var/lib/private/orris "${OLD_STATE}"
}

# The agent runs without rights and only leaves a note; what is in it is not to be trusted.
requested_upgrade() {
  local now
  if [[ ! -f "${REQUEST}" || -L "${REQUEST}" ]]; then rm -f -- "${REQUEST}"; return 0; fi
  VERSION="$(head -c 64 -- "${REQUEST}" | head -n 1)"
  rm -f -- "${REQUEST}"
  [[ "${VERSION}" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[A-Za-z0-9.]+)?$ ]] || die "the request names no release"
  now="v$("${BIN}" --version | cut -d' ' -f2)"
  # '~' sorts before the end, as a release candidate comes before its release.
  [[ "${VERSION}" != "${now}" && "$(printf '%s\n' "${now/-/\~}" "${VERSION/-/\~}" | sort -V | tail -n 1)" == "${VERSION/-/\~}" ]] \
    || die "${VERSION} is not newer than ${now}"
  TMP="$(mktemp -d)"
  get_release
  cp -p "${BIN}" "${CONFIG}" "${DIR}/install.sh" "${UNITS}"/orris{.service,-upgrade.service,-upgrade.path} "${TMP}/"
  # The new release knows best how to install itself.
  if bash "${TMP}/release/install.sh" upgrade --file "${ARCHIVE}" && sleep "${ORRIS_SETTLE_SECS:-10}" && systemctl is-active --quiet orris; then
    return 0
  fi
  cp -p --remove-destination "${TMP}/orris" "${TMP}/config.json" "${TMP}/install.sh" "${DIR}/"
  cp -p "${TMP}"/orris{.service,-upgrade.service,-upgrade.path} "${UNITS}/"
  systemctl daemon-reload
  systemctl restart orris
  die "${VERSION} does not run; ${now} is back"
}

# The account in Proxmox VE, unless another node of the cluster uses it too.
remove_pve_account() {
  command -v pveum >/dev/null || return 0
  pveum user list --output-format json 2>/dev/null | grep -q "\"userid\":\"${PVE_USER}\"" || return 0
  pveum user token remove "${PVE_USER}" "$(token_name)" >/dev/null 2>&1 || true
  if pveum user token list "${PVE_USER}" --output-format json | grep -q '"tokenid"'; then
    say "${PVE_USER} stays: it has other API tokens"
    return 0
  fi
  pveum user delete "${PVE_USER}" && pveum role delete "${ROLE}"
}

uninstall_orris() {
  local unit
  # One at a time: systemd does nothing at all if one of them is not there.
  for unit in orris-upgrade.path orris-upgrade.service orris.service; do
    systemctl stop "${unit}" 2>/dev/null || true
    systemctl disable --quiet "${unit}" 2>/dev/null || true
    systemctl reset-failed "${unit}" 2>/dev/null || true
    # With what 'systemctl edit' made.
    rm -rf "${UNITS:?}/${unit}" "${UNITS:?}/${unit}.d"
  done
  systemctl daemon-reload
  remove_pve_account || say "Remove the user ${PVE_USER} and the role ${ROLE} in Proxmox VE by hand"
  remove_old
  rm -f "${LINK}"
  rm -rf "${DIR}"
  if grep -q "^${RUN_USER}:" /etc/passwd; then userdel "${RUN_USER}" || say "Remove the user ${RUN_USER} by hand"; fi
  # Usually goes with the user.
  if grep -q "^${RUN_USER}:" /etc/group; then groupdel "${RUN_USER}" || say "Remove the group ${RUN_USER} by hand"; fi
  say "Orris is gone, with its settings and records. The virtual machines are untouched."
}

# In a function, so that a download that breaks off runs nothing.
main() {
  parse "$@"
  [[ "$(id -u)" -eq 0 ]] || die "run this as root"
  case "${ACTION}" in
    install|upgrade) install_orris ;;
    uninstall) uninstall_orris ;;
    upgrade-requested) requested_upgrade ;;
  esac
}

main "$@"
