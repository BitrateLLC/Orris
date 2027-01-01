#!/usr/bin/env bash
# Installs, upgrades or removes Orris on a Proxmox VE node.
set -euo pipefail

REPO="${ORRIS_REPO:-BitrateLLC/Orris}"
# The public key releases are signed with, such as "ssh-ed25519 AAAA...". Without one only the
# checksums are looked at, and those come from the same place as the release.
RELEASE_KEY=""
# Everything is in here: the program, the settings, the records and a copy of this script.
DIR=/usr/local/bin/Orris
BIN="${DIR}/orris"
CONFIG="${DIR}/config.json"
STATE="${DIR}/state"
LINK=/usr/local/bin/orris
UNITS=/etc/systemd/system
REQUEST="${STATE}/upgrade-request"
TEMPLATE_REQUEST="${STATE}/template-request"
# How making templates went, a file for each job. Only root writes here.
RESULTS="${DIR}/template-results"
TEMPLATE_TAG=thorn-template
CA=/etc/pve/pve-root-ca.pem
RUN_USER=orris
PVE_USER=orris@pve
ROLE=Orris
# What it may do outside of its pool, if it has one.
AUDIT_ROLE=OrrisAudit
# What it needs besides to have machines started on other nodes.
HA_ROLE=OrrisHA
NODES=/etc/pve/nodes
# Where 0.1.0 kept things.
OLD_ENV=/etc/orris.env
OLD_STATE=/var/lib/orris

ACTION=install VERSION="" ARCHIVE=""
PANEL_URL="" AGENT_ID="" AGENT_TOKEN=""
# The pool that is asked for ('-' for none), and the one from before.
POOL="" OLD_POOL=""
# Whether high availability is asked for: 1, '-' for no longer, or nothing for as before.
HA=""
TMP="" PAUSED=""
# The job of the panel that waits for an answer.
JOB=""
clean_up() {
  [[ -z "${TMP}" ]] || rm -rf "${TMP}"
  [[ -z "${JOB}" ]] || answer "it did not finish; see 'journalctl -u orris-template' on $(uname -n)"
  [[ -z "${PAUSED}" ]] || systemctl start orris || true
}
trap clean_up EXIT

say() { printf '%s\n' "$*"; }
die() {
  printf 'Error: %s\n' "$*" >&2
  [[ -z "${JOB}" ]] || answer "$*"
  exit 1
}

# Says how the job went: "done", maybe with a warning, or what is wrong.
answer() {
  install -d -m 755 "${RESULTS}"
  printf '%s\n' "$(tr '\n' ' ' <<< "$*")" > "${RESULTS}/.new"
  chmod 644 "${RESULTS}/.new"
  mv -f "${RESULTS}/.new" "${RESULTS}/${JOB}"
  JOB=""
}

usage() {
  cat <<'EOF'
Usage: install.sh [install|upgrade|uninstall] [options]
       install.sh template --help

  --panel-url URL    Address of the Thorn panel, e.g. https://panel.example.com
  --agent-id ID      Id of the cluster, from the panel
  --token TOKEN      Token of the cluster, from the panel
  --version TAG      Release to install, e.g. v0.1.0 (default: the latest)
  --file PATH        Install from a downloaded orris-*.tar.gz
  --pool NAME        Let the account in Proxmox VE only manage the machines in this resource
                     pool, and copy the templates in NAME-templates. Makes both, and moves the
                     machines of Orris and the templates in
  --no-pool          Let it manage all machines again
  --ha               Let it have Proxmox VE start machines on another node if theirs fails.
                     That takes the right Sys.Console on / (not on the nodes)
  --no-ha            Take that right back

Everything is kept in /usr/local/bin/Orris, the settings in config.json there, so an upgrade
needs no options. 'uninstall' removes all of it, and the account in Proxmox VE. The virtual
machines are never touched.
EOF
}

parse() {
  case "${1:-}" in
    install|upgrade|uninstall|upgrade-requested|template-requested) ACTION="$1"; shift ;;
  esac
  while [[ $# -gt 0 ]]; do
    case "$1" in
      -h|--help) usage; exit 0 ;;
      --no-pool) POOL=-; shift; continue ;;
      --ha) HA=1; shift; continue ;;
      --no-ha) HA=-; shift; continue ;;
      --panel-url|--agent-id|--token|--version|--file|--pool) [[ $# -ge 2 ]] || die "$1 needs a value" ;;
      *) die "unknown option $1 (see --help)" ;;
    esac
    case "$1" in
      --panel-url) PANEL_URL="${2%/}" ;;
      --agent-id) AGENT_ID="$2" ;;
      --token) AGENT_TOKEN="$2" ;;
      --version) VERSION="$2" ;;
      --file) ARCHIVE="$2" ;;
      --pool) POOL="$2"; [[ "${POOL}" =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ ]] || die "this is no name for a pool: ${POOL}" ;;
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
    elsif ($do eq "unset") { delete $all->{$key}; }
    elsif (!exists $all->{$key}) { $all->{$key} = $json->decode($given); }
    my @order = qw(panel_url agent_id token pve_url pve_token pve_ca_file pve_pool pve_ha report_interval_secs parallel_jobs);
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
  OLD_POOL="$(setting pve_pool)"
  case "${POOL}" in
    '') ;;
    -) config unset pve_pool ;;
    *) set_setting pve_pool "${POOL}" ;;
  esac
  [[ -z "${HA}" ]] || config unset pve_ha
  [[ "${HA}" != 1 ]] || default_setting pve_ha true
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

fetch() { curl -fsSL --proto '=https' --retry 3 --connect-timeout 20 --max-time 600 -o "$2" "$1"; }

# Whether whoever has the secret half of RELEASE_KEY signed this file. An upgrade is judged by
# the key of the script that is installed, not by that of the new release.
is_signed() {
  printf 'orris-release namespaces="orris-release" %s\n' "${RELEASE_KEY}" > "${TMP}/signers"
  ssh-keygen -Y verify -f "${TMP}/signers" -I orris-release -n orris-release -s "$1.sig" < "$1" >/dev/null 2>&1
}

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
      VERSION="$(curl -fsSL --proto '=https' --connect-timeout 20 --max-time 60 -o /dev/null -w '%{url_effective}' "${base}/latest" || true)"
      [[ "${VERSION}" == */releases/tag/* ]] || die "cannot find the latest release of ${REPO}"
      VERSION="${VERSION##*/}"
    fi
    name="orris-${VERSION}-${arch}.tar.gz"
    say "Downloading ${name}"
    fetch "${base}/download/${VERSION}/${name}" "${TMP}/${name}" || die "cannot download ${name}"
    fetch "${base}/download/${VERSION}/SHA256SUMS.txt" "${TMP}/SHA256SUMS.txt" || die "cannot download the checksums"
    if [[ -n "${RELEASE_KEY}" ]]; then
      fetch "${base}/download/${VERSION}/SHA256SUMS.txt.sig" "${TMP}/SHA256SUMS.txt.sig" || die "${VERSION} is not signed"
      is_signed "${TMP}/SHA256SUMS.txt" || die "the signature of ${VERSION} is wrong"
    fi
    (cd "${TMP}" && grep -F "  ${name}" SHA256SUMS.txt | sha256sum -c --quiet -) || die "the checksum of ${name} is wrong"
    ARCHIVE="${TMP}/${name}"
  fi
  mkdir "${TMP}/release"
  tar -xzf "${ARCHIVE}" -C "${TMP}/release" --strip-components=1 --no-same-owner
  [[ -f "${TMP}/release/orris" && -f "${TMP}/release/orris.service" && -f "${TMP}/release/install.sh" ]] || die "${ARCHIVE} is not a release of Orris"
}

# An older release does not start with settings it does not know, so nothing may change yet.
settings_fit() {
  local key
  for key in pve_pool pve_ha; do
    [[ -z "$(setting "${key}")" ]] || grep -qw -- "${key}" "${TMP}/release/install.sh" \
      || die "this release of Orris is too old for --${key#pve_}; take a newer one, or --no-${key#pve_}"
  done
}

# The ones of templates are only in releases after 0.1.1.
install_units() {
  local unit
  for unit in orris.service orris-{upgrade,template}.{service,path}; do
    if [[ "${unit}" == orris-template.* && ! -f "${TMP}/release/${unit}" ]]; then
      remove_unit "${unit}"
    else
      install -m 644 "${TMP}/release/${unit}" "${UNITS}/${unit}"
    fi
  done
}

start_units() {
  local paths=(orris-upgrade.path)
  [[ ! -f "${UNITS}/orris-template.path" ]] || paths+=(orris-template.path)
  systemctl daemon-reload
  systemctl enable --quiet orris "${paths[@]}"
  systemctl restart "${paths[@]}" orris
}

remove_unit() {
  # One at a time: systemd does nothing at all if one of them is not there.
  systemctl stop "$1" 2>/dev/null || true
  systemctl disable --quiet "$1" 2>/dev/null || true
  systemctl reset-failed "$1" 2>/dev/null || true
  # With what 'systemctl edit' made.
  rm -rf "${UNITS:?}/$1" "${UNITS:?}/$1.d"
}

token_name() { printf 'agent-%s' "$(uname -n | cut -d. -f1)"; }

make_role() {
  local do=add
  ! pveum role list --output-format json | grep -qF "\"roleid\":\"$1\"" || do=modify
  pveum role "${do}" "$1" --privs "$2"
}

grant() { pveum acl modify "$1" --users "${PVE_USER}" --roles "$2"; }
revoke() { pveum acl delete "$1" --users "${PVE_USER}" --roles "$2"; }

has_ha() { [[ "$(setting pve_ha)" == 1 ]]; }

# Rights only add up here; what is too much goes once the settings are in place.
grant_rights() {
  local pool
  pool="$(setting pve_pool)"
  if has_ha; then
    make_role "${HA_ROLE}" Sys.Console
    # Not for what is below: there it would open a console of the nodes.
    pveum acl modify / --users "${PVE_USER}" --roles "${HA_ROLE}" --propagate 0
  fi
  if [[ -z "${pool}" ]]; then grant / "${ROLE}"; return 0; fi
  make_role "${AUDIT_ROLE}" Sys.Audit
  grant / "${AUDIT_ROLE}"
  # Without the right to machines in there, nobody can delete their disks or backups with these.
  grant /storage PVEDatastoreUser
  grant /sdn PVESDNUser
  grant "/pool/${pool}" "${ROLE}"
  grant "/pool/${pool}-templates" PVETemplateUser
}

drop_rights() {
  local pool
  pool="$(setting pve_pool)"
  [[ "${HA}" != - ]] || revoke / "${HA_ROLE}"
  if [[ -n "${pool}" ]]; then
    revoke / "${ROLE}"
  elif [[ -n "${OLD_POOL}" ]]; then
    revoke / "${AUDIT_ROLE}"
    revoke /storage PVEDatastoreUser
    revoke /sdn PVESDNUser
  fi
  if [[ -n "${OLD_POOL}" && "${OLD_POOL}" != "${pool}" ]]; then
    revoke "/pool/${OLD_POOL}" "${ROLE}"
    revoke "/pool/${OLD_POOL}-templates" PVETemplateUser
  fi
}

# What is not in its pool yet, as "machine|template VMID POOL-IT-IS-IN". The settings of a
# machine say whether it is ours, as they do for Orris itself; in the file, ':' is '%3A'.
outside_of() {
  pvesh get /cluster/resources --type vm --output-format json | perl -MJSON::PP -e '
    use strict;
    my ($pool, $nodes) = @ARGV;
    local $/;
    for my $m (sort { $a->{vmid} <=> $b->{vmid} } @{ decode_json(<STDIN>) }) {
      my $in = $m->{pool} // "";
      next if $in eq $pool;
      if ($m->{template}) {
        print "template $m->{vmid} $in\n" if $m->{type} eq "qemu" && $in ne "$pool-templates";
        next;
      }
      my $file = "$nodes/$m->{node}/" . ($m->{type} eq "lxc" ? "lxc" : "qemu-server") . "/$m->{vmid}.conf";
      open(my $conf, "<", $file) or die "Error: $file: $!\n";
      local $/ = "\n";
      while (<$conf>) {
        last if /^\[/;
        next if !/^#\s*thorn-instance(?:%3A|:)/i;
        print "machine $m->{vmid} $in\n";
        last;
      }
    }
  ' "$1" "${NODES}"
}

# With Orris stopped, or it makes a machine meanwhile that is then left out.
fill_pool() {
  local list kind id in name machines="" templates="" elsewhere="" unseen=""
  ! grep -lF '"job":{' "${STATE}"/jobs/*.json >/dev/null 2>&1 || die "Orris still works on something; try again when it is done"
  list="$(outside_of "${POOL}")" || die "cannot tell which machines are those of Orris"
  while read -r kind id in; do
    case "${kind}:${in:+other}" in
      machine:) machines+=",${id}" ;;
      machine:other) elsewhere+=",${id}" ;;
      template:) templates+=",${id}" ;;
      template:other) unseen+=" ${id}" ;;
    esac
  done <<< "${list}"
  for name in "${POOL}" "${POOL}-templates"; do
    pveum pool list --output-format json | grep -qF "\"poolid\":\"${name}\"" \
      || pveum pool add "${name}" --comment "Orris, the agent of the Thorn panel"
  done
  # Others may have rights through the pool they are in, so that is not for us to change.
  [[ -z "${elsewhere}" ]] || die "these machines of Orris are in other pools. No rights are changed yet; move them with
  pveum pool modify ${POOL} --allow-move 1 --vms ${elsewhere#,}"
  [[ -z "${machines}" ]] || pveum pool modify "${POOL}" --vms "${machines#,}"
  [[ -z "${templates}" ]] || pveum pool modify "${POOL}-templates" --vms "${templates#,}"
  [[ -z "${unseen}" ]] || say "These templates are in other pools, so Orris will not see them:${unseen}"
}

# An account that may do what Orris needs and no more. Run on upgrades too: a release may
# need another permission.
prepare_pve() {
  local major="$1" privs guest secret
  # Renamed in Proxmox VE 9.
  if (( major >= 9 )); then guest=VM.GuestAgent.Unrestricted; else guest=VM.Monitor; fi
  privs="VM.Allocate VM.Audit VM.Backup VM.Clone VM.Console VM.Config.CDROM VM.Config.CPU VM.Config.Cloudinit VM.Config.Disk
    VM.Config.HWType VM.Config.Memory VM.Config.Network VM.Config.Options VM.Migrate VM.PowerMgmt VM.Snapshot ${guest}
    Datastore.AllocateSpace Datastore.Audit Sys.Audit SDN.Use"
  privs="$(xargs <<< "${privs}")"
  make_role "${ROLE}" "${privs}"
  if ! pveum user list --output-format json | grep -q "\"userid\":\"${PVE_USER}\""; then
    pveum user add "${PVE_USER}" --comment "Orris, the agent of the Thorn panel"
  fi
  grant_rights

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
  local major token ours=""
  command -v pveversion >/dev/null && command -v pveum >/dev/null || die "this is not a Proxmox VE node"
  major="$(pveversion | sed -n 's|^pve-manager/\([0-9]*\).*|\1|p')"
  [[ -n "${major}" ]] && (( major >= 8 )) || die "Orris needs Proxmox VE 8 or later"
  TMP="$(mktemp -d)"
  stage_settings
  get_release
  settings_fit
  token="$(setting pve_token)"
  # Someone may have made an account by hand; that one is theirs.
  if [[ -z "${token}" || "${token}" == "${PVE_USER}!"* ]]; then ours=1; fi
  [[ -z "${POOL}${HA}" || -n "${ours}" ]] || die "the API token in config.json is not one of ${PVE_USER}; its rights are yours to set"
  if [[ -n "${POOL}" ]] && systemctl is-active --quiet orris; then
    PAUSED=1
    systemctl stop orris
  fi
  [[ -z "${POOL}" || "${POOL}" == - ]] || fill_pool
  [[ -z "${ours}" ]] || prepare_pve "${major}"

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
  install_units

  [[ -z "${ours}" ]] || drop_rights
  "${BIN}" check || say "See to what is listed above; 'systemctl restart orris' afterwards"
  start_units
  PAUSED=""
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
  cp -p "${BIN}" "${CONFIG}" "${DIR}/install.sh" "${UNITS}"/orris{,-upgrade,-template}.service "${UNITS}"/orris-{upgrade,template}.path "${TMP}/"
  # The new release knows best how to install itself.
  if bash "${TMP}/release/install.sh" upgrade --file "${ARCHIVE}" && sleep "${ORRIS_SETTLE_SECS:-10}" && systemctl is-active --quiet orris; then
    return 0
  fi
  cp -p --remove-destination "${TMP}/orris" "${TMP}/config.json" "${TMP}/install.sh" "${DIR}/"
  cp -p "${TMP}"/orris{,-upgrade,-template}.service "${TMP}"/orris-{upgrade,template}.path "${UNITS}/"
  systemctl daemon-reload
  systemctl restart orris
  die "${VERSION} does not run; ${now} is back"
}

template_usage() {
  cat <<'EOF'
Usage: orris template build SYSTEM STORAGE [VMID]
       orris template delete VMID
       orris template list

Makes a template on this node from the image the distribution publishes, with the guest agent
of QEMU in it and login by password allowed. An older one of the same system that was made
like this is deleted. Needs the package libguestfs-tools and installs it if it is missing.

Systems: debian-12 debian-13 ubuntu-22.04 ubuntu-24.04 almalinux-9 rocky-9
EOF
}

# Where the image of a system is, its name, and the name of the file with the checksums.
image_of() {
  case "$1" in
    debian-12) echo https://cloud.debian.org/images/cloud/bookworm/latest debian-12-generic-amd64.qcow2 SHA512SUMS ;;
    debian-13) echo https://cloud.debian.org/images/cloud/trixie/latest debian-13-generic-amd64.qcow2 SHA512SUMS ;;
    ubuntu-22.04) echo https://cloud-images.ubuntu.com/jammy/current jammy-server-cloudimg-amd64.img SHA256SUMS ;;
    ubuntu-24.04) echo https://cloud-images.ubuntu.com/noble/current noble-server-cloudimg-amd64.img SHA256SUMS ;;
    almalinux-9) echo https://repo.almalinux.org/almalinux/9/cloud/x86_64/images AlmaLinux-9-GenericCloud-latest.x86_64.qcow2 CHECKSUM ;;
    rocky-9) echo https://dl.rockylinux.org/pub/rocky/9/images/x86_64 Rocky-9-GenericCloud-Base.latest.x86_64.qcow2 CHECKSUM ;;
    *) return 1 ;;
  esac
}

# Downloads an image to this file, and looks whether it is what its maker published.
get_image() {
  local system="$1" to="$2" base name sums sum tool
  read -r base name sums <<< "$(image_of "${system}")"
  say "Downloading ${name}"
  curl -fsSL --proto '=https' --retry 3 --connect-timeout 20 --max-time 3000 -o "${to}" "${base}/${name}" || die "cannot download ${name}"
  fetch "${base}/${sums}" "${TMP}/sums" || die "cannot download the checksum of ${name}"
  # Either "SUM  NAME" or "SHA256 (NAME) = SUM".
  sum="$(awk -v name="${name}" '
    $2 == name || $2 == "*" name { print $1; exit }
    $2 == "(" name ")" && $3 == "=" { print $4; exit }' "${TMP}/sums")"
  case "${#sum}" in
    64) tool=sha256sum ;;
    128) tool=sha512sum ;;
    *) die "there is no checksum for ${name}" ;;
  esac
  "${tool}" -c --quiet - <<< "${sum}  ${to}" || die "the checksum of ${name} is wrong"
}

need_guestfs() {
  ! command -v virt-customize >/dev/null || return 0
  say "Installing libguestfs-tools"
  local plan
  plan="$(LC_ALL=C apt-get -s install --no-install-recommends libguestfs-tools)" || die "cannot install libguestfs-tools; try 'apt update' on $(uname -n)"
  # A mix of package sources may make it want to remove Proxmox VE itself.
  ! grep -q '^Remv ' <<< "${plan}" || die "installing libguestfs-tools would remove other packages; do it by hand"
  DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends libguestfs-tools >&2 || die "cannot install libguestfs-tools"
}

# The image as customers need it: root logs in with the password from the panel, and the
# host can talk to the system.
prepare_image() {
  local image="$1" system="$2"
  local login='PermitRootLogin yes\nPasswordAuthentication yes\n' options
  options=(--install qemu-guest-agent
    --mkdir /etc/ssh/sshd_config.d --write "/etc/ssh/sshd_config.d/00-thorn.conf:$(printf '%b' "${login}")")
  case "${system}" in
    almalinux-*|rocky-*)
      # There the agent must not set passwords unless it is told that it may.
      options+=(--run-command "sed -i -E 's/^(FILTER_RPC_ARGS|BLACKLIST_RPC)=/#&/' /etc/sysconfig/qemu-ga" --selinux-relabel) ;;
  esac
  # Every copy makes its own.
  options+=(--run-command 'rm -f /etc/ssh/ssh_host_*' --truncate /etc/machine-id)
  virt-customize -q -a "${image}" "${options[@]}" >&2 || die "cannot put the guest agent into the image of ${system}"
}

# The settings of a machine on this node, without its snapshots.
machine_config() {
  local file
  file="${NODES}/$(uname -n | cut -d. -f1)/qemu-server/$1.conf"
  [[ -f "${file}" ]] || return 1
  sed '/^\[/,$d' "${file}"
}

is_our_template() {
  local conf
  conf="$(machine_config "$1")" || return 1
  grep -q '^template: *1' <<< "${conf}" && grep -qE "^tags:(.*[ ;,])?${TEMPLATE_TAG}([;, ]|\$)" <<< "${conf}"
}

# As "VMID SYSTEM", those this script made here.
our_templates() {
  local file id
  for file in "${NODES}/$(uname -n | cut -d. -f1)"/qemu-server/*.conf; do
    id="$(basename "${file}" .conf)"
    ! is_our_template "${id}" || say "${id} $(machine_config "${id}" | sed -n 's/^name: *//p')"
  done
}

# Whether a machine is being made from it right now.
is_copied() {
  pvesh get "/nodes/$(uname -n | cut -d. -f1)/tasks" --source active --output-format json \
    | perl -MJSON::PP -e '
      local $/;
      my $busy = grep { ($_->{type} // "") eq "qmclone" && ($_->{id} // "") eq $ARGV[0] } @{ decode_json(<STDIN>) };
      exit($busy ? 0 : 1)' "$1"
}

delete_template() {
  local id="$1"
  [[ "${id}" =~ ^[1-9][0-9]{2,8}$ ]] || die "this is no VMID: ${id}"
  # Done before, maybe.
  compgen -G "${NODES}/*/qemu-server/${id}.conf" >/dev/null || { say "There is no template ${id}"; return 0; }
  [[ -e "${NODES}/$(uname -n | cut -d. -f1)/qemu-server/${id}.conf" ]] || die "template ${id} is on another node; delete it there"
  is_our_template "${id}" || die "${id} is no template that Orris made"
  ! is_copied "${id}" || die "a machine is being made from template ${id}; try again later"
  qm destroy "${id}" --purge 1 >&2 || die "cannot delete template ${id}"
}

build_template() {
  local system="$1" storage="$2" id="${3:-}" pool old name warning=""
  [[ "$(uname -m)" == x86_64 ]] || die "there are only images for amd64"
  image_of "${system}" >/dev/null || die "there is no image for this system: ${system}"
  [[ "${storage}" =~ ^[A-Za-z][A-Za-z0-9._-]*$ ]] || die "this is no storage: ${storage}"
  [[ -n "${id}" ]] || id="$(pvesh get /cluster/nextid --output-format json | tr -d '"')"
  [[ "${id}" =~ ^[1-9][0-9]{2,8}$ ]] || die "this is no VMID: ${id}"
  pvesh get /cluster/nextid --vmid "${id}" >/dev/null 2>&1 || die "the VMID ${id} is in use"
  pvesm status --storage "${storage}" --content images 2>/dev/null | awk 'NR > 1 && $3 == "active" { found = 1 } END { exit !found }' \
    || die "the storage ${storage} takes no disks of machines on $(uname -n)"
  need_guestfs
  # Not in /tmp, which may be in memory.
  TMP="$(mktemp -d /var/tmp/orris.XXXXXX)"
  get_image "${system}" "${TMP}/image.qcow2"
  say "Installing the guest agent in it"
  prepare_image "${TMP}/image.qcow2" "${system}"
  say "Making template ${id}"
  qm create "${id}" --name "${system}" --ostype l26 --cores 1 --memory 1024 --cpu x86-64-v2-AES \
    --scsihw virtio-scsi-single --scsi0 "${storage}:0,import-from=${TMP}/image.qcow2,discard=on,iothread=1" \
    --ide2 "${storage}:cloudinit" --boot order=scsi0 --net0 virtio,bridge=vmbr0 --serial0 socket \
    --agent enabled=1 --tags "${TEMPLATE_TAG}" --description "Made by Orris on $(date +%F)" >&2 || die "cannot make the machine ${id}"
  qm template "${id}" >&2 || { qm destroy "${id}" --purge 1 >&2 || true; die "cannot make a template of ${id}"; }
  pool="$(STAGED="${CONFIG}"; [[ ! -f "${CONFIG}" ]] || setting pve_pool)"
  [[ -z "${pool}" ]] || pveum pool modify "${pool}-templates" --vms "${id}" >&2 || warning+="template ${id} is not in the pool ${pool}-templates; "
  # Orris takes the newest, so the older ones are of no more use.
  while read -r old name; do
    [[ -n "${old}" && "${old}" != "${id}" && "${name}" == "${system}" ]] || continue
    # In a shell of its own: this is no reason to fail.
    (JOB="" TMP="" PAUSED=""; delete_template "${old}") || warning+="the older template ${old} is still there; "
  done <<< "$(our_templates)"
  WARNING="${warning%; }"
}

WARNING=""
template_command() {
  case "${1:-}" in
    build) [[ $# -ge 3 && $# -le 4 ]] || { template_usage; exit 1; }
      build_template "${@:2}"
      say "Done${WARNING:+, but ${WARNING}}" ;;
    delete) [[ $# -eq 2 ]] || { template_usage; exit 1; }
      delete_template "$2"; say "Done" ;;
    list) our_templates ;;
    -h|--help|'') template_usage ;;
    *) template_usage; exit 1 ;;
  esac
}

# As with an upgrade, what the note says is not to be trusted.
requested_template() {
  local job what first second third rest
  if [[ ! -f "${TEMPLATE_REQUEST}" || -L "${TEMPLATE_REQUEST}" ]]; then rm -f -- "${TEMPLATE_REQUEST}"; return 0; fi
  read -r job what first second third rest <<< "$(head -c 256 -- "${TEMPLATE_REQUEST}" | head -n 1)"
  rm -f -- "${TEMPLATE_REQUEST}"
  [[ "${job}" =~ ^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$ ]] || die "the request names no job"
  # Asked again after Orris was restarted.
  [[ ! -e "${RESULTS}/${job}" ]] || return 0
  JOB="${job}"
  case "${what}" in
    build) build_template "${second}" "${third}" "${first}" ;;
    delete) delete_template "${first}" ;;
    *) die "the request asks for nothing known" ;;
  esac
  answer "done ${WARNING}"
  # Nobody asks for the old ones any more.
  find "${RESULTS}" -type f -mtime +30 -delete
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
  pveum user delete "${PVE_USER}" && pveum role delete "${ROLE}" || return 1
  # Only there if it had a pool. The pool stays, as the machines in it do.
  pveum role delete "${AUDIT_ROLE}" >/dev/null 2>&1 || true
  pveum role delete "${HA_ROLE}" >/dev/null 2>&1 || true
}

uninstall_orris() {
  local unit
  for unit in orris-{upgrade,template}.{path,service} orris.service; do
    remove_unit "${unit}"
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
  if [[ "${1:-}" == template ]]; then
    [[ "$(id -u)" -eq 0 ]] || die "run this as root"
    template_command "${@:2}"
    return
  fi
  parse "$@"
  [[ "$(id -u)" -eq 0 ]] || die "run this as root"
  case "${ACTION}" in
    install|upgrade) install_orris ;;
    uninstall) uninstall_orris ;;
    upgrade-requested) requested_upgrade ;;
    template-requested) requested_template ;;
  esac
}

main "$@"
