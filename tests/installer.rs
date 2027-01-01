//! The part of `install.sh` that decides whether a release is what it says it is.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Stands in for the network: serves files from `$SERVED`.
const CURL: &str = r#"#!/usr/bin/env bash
while [[ $# -gt 1 ]]; do [[ "$1" != -o ]] || out="$2"; shift; done
[[ -f "${SERVED}/${1##*/}" ]] && cp "${SERVED}/${1##*/}" "${out}"
"#;

struct Release {
    dir: PathBuf,
    public_key: String,
}

impl Release {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("orris-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join("bin/curl"), CURL).unwrap();
        let made = bash(
            &dir,
            r#"set -e
            chmod +x bin/curl
            mkdir -p served stage/pkg
            touch stage/pkg/{orris,orris.service,install.sh}
            case "$(uname -m)" in x86_64) arch=amd64 ;; *) arch=arm64 ;; esac
            tar -C stage -czf "served/orris-v1.2.3-linux-${arch}.tar.gz" pkg
            (cd served && sha256sum *.tar.gz > SHA256SUMS.txt)
            ssh-keygen -q -t ed25519 -N '' -C '' -f key
            ssh-keygen -q -Y sign -f key -n orris-release served/SHA256SUMS.txt"#,
        );
        assert!(made.0, "{}", made.1);
        let public_key = std::fs::read_to_string(dir.join("key.pub")).unwrap();
        let public_key = public_key.trim().to_string();
        Self { dir, public_key }
    }

    /// Downloads the release as the installer does, with this key in it.
    fn get(&self, key: &str) -> (bool, String) {
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/install.sh");
        let run = format!(
            r#"export SERVED="$PWD/served" PATH="$PWD/bin:$PATH"
            source <(sed '$d' '{script}')
            RELEASE_KEY='{key}' VERSION=v1.2.3 TMP="$(mktemp -d)"
            get_release"#
        );
        bash(&self.dir, &run)
    }
}

impl Drop for Release {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn bash(dir: &Path, script: &str) -> (bool, String) {
    let mut command = Command::new("bash");
    let out = command.arg("-c").arg(script).current_dir(dir).output();
    let out = out.unwrap();
    let text = String::from_utf8_lossy(&out.stderr).into_owned();
    (out.status.success(), text)
}

#[test]
fn only_a_signed_release_is_installed() {
    let release = Release::new("signed");
    let (ok, text) = release.get(&release.public_key);
    assert!(ok, "{text}");
    // Whoever can replace the release can replace the checksums as well.
    let change = "echo evil > stage/pkg/orris && cd served &&
        for f in *.gz; do tar -C ../stage -czf $f pkg; done && sha256sum *.gz > SHA256SUMS.txt";
    assert!(bash(&release.dir, change).0);
    let (ok, text) = release.get(&release.public_key);
    assert!(
        !ok && text.contains("signature of v1.2.3 is wrong"),
        "{text}"
    );
    assert!(release.get("").0);

    // Not by someone else, and not without a signature.
    let sign = "rm served/*.sig key key.pub && ssh-keygen -q -t ed25519 -N '' -f key &&
        ssh-keygen -q -Y sign -f key -n orris-release served/SHA256SUMS.txt";
    assert!(bash(&release.dir, sign).0);
    let (ok, text) = release.get(&release.public_key);
    assert!(
        !ok && text.contains("signature of v1.2.3 is wrong"),
        "{text}"
    );
    assert!(bash(&release.dir, "rm served/*.sig").0);
    let (ok, text) = release.get(&release.public_key);
    assert!(!ok && text.contains("is not signed"), "{text}");
}

#[test]
fn a_damaged_release_is_not_installed() {
    let release = Release::new("damaged");
    assert!(release.get("").0);
    let change = "for f in served/*.gz; do echo x >> $f; done";
    assert!(bash(&release.dir, change).0);
    let (ok, text) = release.get("");
    assert!(!ok && text.contains("checksum"), "{text}");
}

/// Stands in for the user management of Proxmox VE: roles, rights and pools in a file each.
const PVEUM: &str = r#"#!/usr/bin/env bash
list() { printf '['; sed "s/.*/{\"$1\":\"&\"}/" "$2" | paste -sd, | tr -d '\n'; echo ']'; }
echo "$*" >> log
case "$1 $2" in
  "role list") list roleid roles ;;
  "role add") echo "$3" >> roles ;;
  "role modify") grep -qxF "$3" roles ;;
  "user list") echo '[{"userid":"orris@pve"}]' ;;
  "acl modify") echo "$3 $7" >> acl; sort -u -o acl acl ;;
  "acl delete") sed -i "\\|^$3 $7\$|d" acl ;;
  "pool list") list poolid pools ;;
  "pool add") echo "$3" >> pools ;;
  "pool modify") grep -qxF "$3" pools ;;
  *) exit 1 ;;
esac
"#;

struct Node(PathBuf);

impl Node {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("orris-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for sub in [
            "bin",
            "state/jobs",
            "nodes/pve1/qemu-server",
            "nodes/pve1/lxc",
        ] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        let node = Self(dir);
        node.write("bin/pveum", PVEUM);
        node.write("bin/pvesh", "#!/usr/bin/env bash\ncat resources.json\n");
        node.write("roles", "Orris\n");
        node.write("acl", "/ Orris\n");
        node.write("pools", "customers\n");
        node.write(
            "config.json",
            r#"{"panel_url":"https://p","agent_id":"a","token":"t","pve_token":"orris@pve!x=y"}"#,
        );
        // As Proxmox VE writes them. A snapshot may hold the mark of a machine that is not ours.
        let ours = "#thorn-instance%3A i1\nmemory: 512\n";
        node.write("nodes/pve1/qemu-server/101.conf", ours);
        node.write("nodes/pve1/lxc/102.conf", &format!("#note\n{ours}"));
        let other = format!("#thorn%3A no\nmemory: 1\n\n[old]\n{ours}");
        node.write("nodes/pve1/qemu-server/103.conf", &other);
        node.write("nodes/pve1/qemu-server/104.conf", ours);
        node.machines("");
        let made = bash(&node.0, "chmod +x bin/*");
        assert!(made.0);
        node
    }

    fn write(&self, file: &str, text: &str) {
        std::fs::write(self.0.join(file), text).unwrap();
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.0.join(file)).unwrap()
    }

    /// The last of ours is in this pool.
    fn machines(&self, pool: &str) {
        let pool = if pool.is_empty() {
            String::new()
        } else {
            format!(r#","pool":"{pool}""#)
        };
        let list = format!(
            r#"[{{"vmid":101,"type":"qemu","node":"pve1","template":0}},
            {{"vmid":102,"type":"lxc","node":"pve1","template":0}},
            {{"vmid":103,"type":"qemu","node":"pve1","template":0}},
            {{"vmid":104,"type":"qemu","node":"pve1","template":0{pool}}},
            {{"vmid":900,"type":"qemu","node":"pve1","template":1}},
            {{"vmid":901,"type":"qemu","node":"pve1","template":1,"pool":"customers"}}]"#
        );
        self.write("resources.json", &list);
    }

    /// The part of an installation that is about rights, with these options.
    fn install(&self, options: &str) -> (bool, String) {
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/install.sh");
        let run = format!(
            r#"export PATH="$PWD/bin:$PATH"
            source <(sed '$d' '{script}')
            CONFIG="$PWD/config.json" STATE="$PWD/state" NODES="$PWD/nodes" OLD_ENV=/nowhere
            parse upgrade {options}
            TMP="$(mktemp -d)"
            stage_settings
            [[ -z "${{POOL}}" || "${{POOL}}" == - ]] || fill_pool
            prepare_pve 9
            cp "${{STAGED}}" "${{CONFIG}}"
            drop_rights"#
        );
        bash(&self.0, &run)
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const SCOPED: &str = "/pool/thorn Orris\n/pool/thorn-templates PVETemplateUser\n\
    /sdn PVESDNUser\n/storage PVEDatastoreUser\n/ OrrisAudit\n";

fn sorted(text: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = text.lines().collect();
    lines.sort_unstable();
    lines
}

#[test]
fn a_pool_takes_the_rights_on_everything_else() {
    let node = Node::new("pool");
    // Nobody who does not ask for it gets one.
    let (ok, text) = node.install("");
    assert!(ok, "{text}");
    assert_eq!(node.read("acl"), "/ Orris\n");
    assert!(!node.read("config.json").contains("pve_pool"));

    let (ok, text) = node.install("--pool thorn");
    assert!(ok, "{text}");
    assert_eq!(sorted(&node.read("acl")), sorted(SCOPED));
    let log = node.read("log");
    assert!(
        log.contains("pool modify thorn --vms 101,102,104\n"),
        "{log}"
    );
    assert!(
        log.contains("pool modify thorn-templates --vms 900\n"),
        "{log}"
    );
    assert!(node.read("config.json").contains(r#""pve_pool": "thorn""#));

    // An upgrade must not give it everything again.
    let (ok, text) = node.install("");
    assert!(ok, "{text}");
    assert_eq!(sorted(&node.read("acl")), sorted(SCOPED));

    // Another pool, and then none.
    node.machines("other");
    let (ok, text) = node.install("--pool other");
    assert!(ok, "{text}");
    let other = SCOPED.replace("/pool/thorn", "/pool/other");
    assert_eq!(sorted(&node.read("acl")), sorted(&other));
    let (ok, text) = node.install("--no-pool");
    assert!(ok, "{text}");
    assert_eq!(node.read("acl"), "/ Orris\n");
    assert!(!node.read("config.json").contains("pve_pool"));
}

#[test]
fn a_pool_leaves_no_machine_behind() {
    let node = Node::new("left");
    // One in a pool of somebody else is for them to move.
    node.machines("customers");
    let (ok, text) = node.install("--pool thorn");
    assert!(!ok && text.contains("--allow-move 1 --vms 104"), "{text}");
    // One that is being made is in none yet.
    node.machines("");
    node.write("state/jobs/j1.json", r#"{"id":"j1","job":{"id":"j1"}}"#);
    let (ok, text) = node.install("--pool thorn");
    assert!(!ok && text.contains("still works on something"), "{text}");
    assert_eq!(node.read("acl"), "/ Orris\n");
    assert!(!node.read("config.json").contains("pve_pool"));

    node.write("state/jobs/j1.json", r#"{"id":"j1","job":null}"#);
    let (ok, text) = node.install("--pool thorn");
    assert!(ok, "{text}");
    let (ok, text) = node.install("--pool ../x");
    assert!(!ok && text.contains("no name for a pool"), "{text}");
}

#[test]
fn high_availability_takes_one_right_more() {
    let node = Node::new("ha");
    let (ok, text) = node.install("--ha");
    assert!(ok, "{text}");
    assert_eq!(sorted(&node.read("acl")), ["/ Orris", "/ OrrisHA"]);
    // On the nodes, it would open a console of theirs.
    let log = node.read("log");
    assert!(log.contains("OrrisHA --propagate 0\n"), "{log}");
    assert!(node.read("config.json").contains(r#""pve_ha": true"#));
    // It stays, also with a pool, until it is taken back.
    let (ok, text) = node.install("--pool thorn");
    assert!(ok, "{text}");
    let scoped = format!("{SCOPED}/ OrrisHA\n");
    assert_eq!(sorted(&node.read("acl")), sorted(&scoped));
    let (ok, text) = node.install("--no-ha");
    assert!(ok, "{text}");
    assert_eq!(sorted(&node.read("acl")), sorted(SCOPED));
    assert!(!node.read("config.json").contains("pve_ha"));
}

/// The online command runs the newest script, but installs the release that is out.
#[test]
fn an_older_release_can_be_installed_too() {
    let node = Node::new("older");
    node.write(
        "bin/systemctl",
        "#!/usr/bin/env bash\necho \"systemctl $*\" >> log\n",
    );
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/install.sh");
    let run = |package: &str, options: &str| {
        let run = format!(
            r#"export PATH="$PWD/bin:$PATH"
            chmod +x bin/*; mkdir -p units; rm -f log
            source <(sed '$d' '{script}')
            CONFIG="$PWD/config.json" UNITS="$PWD/units" OLD_ENV=/nowhere
            parse upgrade {options}
            TMP="$(mktemp -d)"
            mkdir "${{TMP}}/release"
            {package}
            stage_settings
            settings_fit
            install_units
            start_units"#
        );
        bash(&node.0, &run)
    };
    let units = || {
        let list = std::fs::read_dir(node.0.join("units")).unwrap();
        let mut list: Vec<String> = list
            .map(|f| f.unwrap().file_name().into_string().unwrap())
            .collect();
        list.sort_unstable();
        list
    };
    let now = r#"touch "${TMP}/release"/orris{.service,-{upgrade,template}.{service,path}}
        echo 'pve_pool pve_ha' > "${TMP}/release/install.sh""#;
    let older = r#"touch "${TMP}/release"/orris{.service,-upgrade.{service,path}}
        echo nothing > "${TMP}/release/install.sh""#;

    let (ok, text) = run(now, "--ha");
    assert!(ok, "{text}");
    assert_eq!(units().len(), 5);
    assert!(
        node.read("log")
            .contains("restart orris-upgrade.path orris-template.path orris\n")
    );

    // What only the newer one has goes, and nothing asks systemd for it.
    let (ok, text) = run(older, "");
    assert!(ok, "{text}");
    assert_eq!(
        units(),
        [
            "orris-upgrade.path",
            "orris-upgrade.service",
            "orris.service"
        ]
    );
    let log = node.read("log");
    assert!(
        log.contains("disable --quiet orris-template.path\n"),
        "{log}"
    );
    assert!(log.contains("restart orris-upgrade.path orris\n"), "{log}");

    // It would not start with these, so it is not even installed.
    for (options, name) in [("--ha", "--ha"), ("--pool thorn", "--pool")] {
        let (ok, text) = run(older, options);
        assert!(
            !ok && text.contains(&format!("too old for {name};")),
            "{text}"
        );
        assert!(!node.0.join("log").exists());
    }
    // Nor if it was set before.
    let with = node.read("config.json").replace('{', r#"{"pve_ha":true,"#);
    node.write("config.json", &with);
    assert!(!run(older, "").0);
    let (ok, text) = run(older, "--no-ha");
    assert!(ok, "{text}");
}

/// Stands in for the command that makes machines: a file for each, as there.
const QM: &str = r#"#!/usr/bin/env bash
echo "qm $*" >> log
conf="nodes/$(uname -n | cut -d. -f1)/qemu-server/$2.conf"
case "$1" in
  create)
    for ((i = 3; i < $#; i++)); do
      n=$((i + 1))
      case "${!i}" in --name) echo "name: ${!n}" ;; --tags) echo "tags: ${!n}" ;; --scsi0) cp "$(sed 's/.*import-from=\([^,]*\).*/\1/' <<< "${!n}")" disk ;; esac
    done > "${conf}" ;;
  template) echo "template: 1" >> "${conf}" ;;
  destroy) rm "${conf}" ;;
  *) exit 1 ;;
esac
"#;

const PVESH: &str = r#"#!/usr/bin/env bash
case "$*" in
  "get /cluster/nextid --vmid "*) ! compgen -G "nodes/*/*/$4.conf" ;;
  "get /nodes/"*"/tasks --source active"*) cat tasks.json ;;
  *) exit 1 ;;
esac
"#;

impl Node {
    fn makes_templates(name: &str) -> Self {
        let node = Self::new(name);
        node.write("bin/qm", QM);
        node.write("bin/pvesh", PVESH);
        node.write("bin/curl", CURL);
        node.write(
            "bin/virt-customize",
            "#!/usr/bin/env bash\necho \"$*\" >> log\n",
        );
        node.write(
            "bin/pvesm",
            "#!/usr/bin/env bash\necho Name Type Status\n[[ $3 != lvm ]] || echo lvm lvmthin active\n",
        );
        node.write("tasks.json", "[]");
        let made = bash(
            &node.0,
            r#"set -e
            chmod +x bin/*
            here="nodes/$(uname -n | cut -d. -f1)/qemu-server"
            mkdir -p served "$here"
            echo system > served/debian-12-generic-amd64.qcow2
            (cd served && sha512sum *.qcow2 > SHA512SUMS)
            echo other > served/Rocky-9-GenericCloud-Base.latest.x86_64.qcow2
            (cd served && sha256sum --tag Rocky* > CHECKSUM)
            printf 'name: debian-12\ntags: thorn-template\ntemplate: 1\n' > "$here/901.conf"
            printf 'name: debian-12\ntags: mine\ntemplate: 1\n' > "$here/902.conf"
            printf 'name: debian-12\ntags: thorn-template\n[old]\ntemplate: 1\n' > "$here/903.conf""#,
        );
        assert!(made.0, "{}", made.1);
        node
    }

    /// Does what the note says; gives the answer for the job.
    fn request(&self, text: &str) -> String {
        self.write("state/template-request", text);
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/install.sh");
        let run = format!(
            r#"export PATH="$PWD/bin:$PATH" SERVED="$PWD/served"
            source <(sed '$d' '{script}')
            CONFIG="$PWD/config.json" NODES="$PWD/nodes" RESULTS="$PWD/results"
            TEMPLATE_REQUEST="$PWD/state/template-request"
            requested_template"#
        );
        bash(&self.0, &run);
        assert!(!self.0.join("state/template-request").exists());
        let job = text.split(' ').next().unwrap();
        let answer = std::fs::read_to_string(self.0.join("results").join(job));
        answer.unwrap_or_default().trim().to_string()
    }

    fn machines_here(&self) -> String {
        let list = r#"cd "nodes/$(uname -n | cut -d. -f1)/qemu-server" && echo *.conf >&2"#;
        bash(&self.0, list).1.trim().replace(".conf", "")
    }
}

#[test]
fn templates_are_made_from_what_was_published() {
    let node = Node::makes_templates("template");
    assert_eq!(node.request("t1 build 950 debian-12 lvm\n"), "done");
    // The older one of ours went; those of others stay, and what only looks like one.
    assert_eq!(node.machines_here(), "902 903 950");
    assert_eq!(node.read("disk"), "system\n");
    let log = node.read("log");
    assert!(log.contains("--install qemu-guest-agent"), "{log}");
    assert!(log.contains("qm template 950\n"), "{log}");
    // Asked again after a restart.
    assert_eq!(node.request("t1 build 950 debian-12 lvm\n"), "done");
    assert_eq!(node.read("log"), log);

    // The other way to write checksums.
    assert_eq!(node.request("t2 build 951 rocky-9 lvm\n"), "done");
    assert!(node.read("log").contains("--selinux-relabel"));
    node.write(
        "served/Rocky-9-GenericCloud-Base.latest.x86_64.qcow2",
        "evil",
    );
    let answer = node.request("t3 build 952 rocky-9 lvm\n");
    assert!(answer.contains("checksum"), "{answer}");
    for (note, problem) in [
        ("t4 build 950 debian-12 lvm\n", "is in use"),
        ("t5 build 953 debian-12 nas\n", "takes no disks"),
        ("t6 build 953 windows lvm\n", "no image for this system"),
        ("t7 build 953 debian-12 $(id)\n", "is no storage"),
        ("t8 delete 902\n", "no template that Orris made"),
        ("t9 delete 903\n", "no template that Orris made"),
        ("t10 delete ../950\n", "is no VMID"),
        ("t11 sell 950\n", "nothing known"),
    ] {
        let answer = node.request(note);
        assert!(answer.contains(problem), "{note}: {answer}");
    }
    assert_eq!(node.request("../t12 delete 950\n"), "");
    assert_eq!(node.machines_here(), "902 903 950 951");

    // Not while somebody copies it.
    node.write("tasks.json", r#"[{"type":"qmclone","id":"950"}]"#);
    assert!(node.request("t13 delete 950\n").contains("being made"));
    let answer = node.request("t14 build 954 debian-12 lvm\n");
    assert_eq!(answer, "done the older template 950 is still there");
    node.write("tasks.json", "[]");
    assert_eq!(node.request("t15 delete 950\n"), "done");
    assert_eq!(node.request("t16 delete 950\n"), "done");
    assert_eq!(node.machines_here(), "902 903 951 954");
}
