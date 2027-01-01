# Orris

在 Proxmox VE 上替 [Thorn](https://github.com/BitrateLLC/Thorn) 面板开通和管理虚拟机（KVM）和容器（LXC）。面板下发任务，Orris 调 PVE 的接口执行，再把结果、资源和流量报回去。Orris 主动连面板，宿主机不用开端口。一个集群装一个就够，支持 PVE 8 和 9。

消息格式见 [`protocol`](protocol/src/lib.rs)。

## 安装

在面板的「IDC 管理 → PVE 集群 → 接入配置」复制安装命令，在集群里任意一个节点上用 root 运行：

```bash
curl -fsSL https://raw.githubusercontent.com/BitrateLLC/Orris/main/install.sh | bash -s -- \
  --panel-url https://panel.example.com \
  --agent-id 面板给的编号 \
  --token 面板给的密钥
```

脚本会校验并安装 Release 里的程序，建好只给 Orris 用的 PVE 账号 `orris@pve`、角色和 API 令牌，写好配置并启动服务。所有东西都在 `/usr/local/bin/Orris`：

```
orris          程序，/usr/local/bin/orris 是指向它的链接
config.json    配置
pve-ca.pem     PVE 证书的 CA，每次启动时从 PVE 复制
install.sh     升级和卸载用
state/         任务记录和流量累计，删掉后流量从零开始算
```

升级可以在面板的集群卡片上点「升级」，也可以在节点上运行：

```bash
orris upgrade
```

从 0.1.0 升上来要手动运行一次下面这条，配置、记录和流量会自动搬到新目录。从 0.1.1 升上来可以在面板上点「升级」；在节点上升级时也用这条，不要用 `orris upgrade`，否则面板里做不了模板：

```bash
curl -fsSL https://raw.githubusercontent.com/BitrateLLC/Orris/main/install.sh | bash -s -- upgrade
```

卸载会全部删掉：程序、配置、记录、服务、系统用户，以及 PVE 里的 `orris@pve` 账号、角色和令牌。虚拟机不受影响。

```bash
orris uninstall
```

## 准备 PVE

1. 做系统模板，两种办法：
   - 让 Orris 做：在面板的集群菜单里点「模板」，或者在节点上运行 `orris template build debian-13 local-lvm`。它从发行版官网下载云镜像，核对校验和，装好 `qemu-guest-agent`，允许密码登录。支持 Debian 12/13、Ubuntu 22.04/24.04、AlmaLinux 9 和 Rocky Linux 9，只能在 amd64 的节点上做。节点上没有 `libguestfs-tools` 时会自动装上。同一个系统再做一次，会换掉这个节点上 Orris 做的旧模板，手动做的不动。
   - 自己做：带 cloud-init 盘，装好 `qemu-guest-agent`（在线改密码要用），第一块网卡是 `net0`。

   模板名就是面板里选的系统名。模板不在共享存储上时，每个节点放一份同名的；面板只会让装了 Orris 的那个节点做，其他节点要自己放。
2. 打开数据中心防火墙，否则客户可以冒用别人的 IP，封 25 端口和客户自己设的防火墙规则也不会生效。打开后宿主机的入站默认是拒绝，先放行自己的管理地址。开着之后又被关掉、或者哪个节点的 `pve-firewall` 服务停了，Orris 会告诉面板，原因写在日志里。
3. 给每个 IP 池填上 VLAN。没填时，Orris 会在开了「VLAN aware」的网桥上挡住客户自己打的 VLAN 标签；普通网桥、Open vSwitch 和 SDN 挡不了，要在交换机口上只放行需要的 VLAN。

按需准备：

- **备份**：加一个内容类型含「备份」的存储（NFS、PBS 都行），在面板的集群设置里选它。存储最好是共享的；不共享时，机器迁走后要先迁回备份所在的节点才能恢复。
- **救援系统**：把救援 ISO（例如 SystemRescue）传到内容类型含「ISO 镜像」的存储，在面板的集群设置里选它。存储不共享时每个节点放一份。
- **容器**：在 PVE 里下载容器模板（`pveam`）。容器不能在线改密码，也没有救援系统；硬盘 IO 上限只对虚拟机有效。
- **数据盘**：只支持虚拟机，和系统盘放在同一个存储上，在面板的产品里定价。重装系统时数据盘保留，同时有这几点：
  - 重装时新旧系统盘会短暂并存，存储要留出一块系统盘的空间；机器留在原来的节点，快照会删掉。
  - 备份默认不含数据盘，从备份恢复也不动它们。在产品里打开「备份时连数据盘一起备份」后，新做的备份会包含，恢复时数据盘也回到当时的样子；备份之后才加的数据盘不动。快照总是含数据盘。
  - 数据盘靠序列号 `thorn-编号` 辨认，不要在 PVE 里改。手动拆掉后，Orris 不会补一块空盘，面板会提醒管理员。
  - 模板里有只有 root 能设的选项（例如 `args`、直通设备）时，带数据盘的机器不能用它重装。
- **私有网络**：只支持虚拟机。在面板的集群设置里选一个网桥和一段 VLAN，每个用户占其中一个，加入的机器多一块网卡 `net1`，地址在 `10.66.0.0/24` 里。
  - 网桥在每个节点上要同名。多个节点时，节点之间的交换机口要放行这段 VLAN，否则跨节点不通。
  - 这段 VLAN 不要用在别处，用户靠它互相隔开。
  - 私有网卡的流量不计入每月流量，速度上限 1000 Mbps。模板里不要放第二块网卡。
- **自选光盘**：把 ISO 传到内容类型含「ISO 镜像」的存储，再到面板的集群设置里勾选给用户用的。用户只能选这些，不能自己上传。
- **Windows**：模板里装好 VirtIO 驱动、`qemu-guest-agent` 和 [cloudbase-init](https://cloudbase.it/cloudbase-init/)（用 ConfigDrive），系统类型选 Windows，关机前用 sysprep 收尾。
- **故障自动恢复**：节点坏了，由 PVE 的 HA 在其他节点上把机器启动起来。要有至少三个节点（或者两个节点加 QDevice），机器的硬盘都在共享存储上，并运行一次 `orris upgrade --ha`，再到面板的产品或云主机里打开。
  - 它会多给令牌一项权限：根路径上的 `Sys.Console`，PVE 管理 HA 只认这一项。不含节点，所以开不了宿主机的终端。用 `orris upgrade --no-ha` 收回。
  - 关着的、停用的和救援模式里的机器不在 HA 里，开机后由 Orris 加回去。备份、恢复、重装和迁移时会先移出，做完再加。
  - 客户在系统里关机，PVE 会把它重新开起来，要从面板关。
  - 节点失联到机器重新启动，一般要两三分钟。内存里没写进硬盘的数据会丢。
- **迁移**：没有共享存储也能迁，但要把硬盘整个复制过去；有快照的机器在本地存储上可能迁不走，PVE 会说明原因。

## 配置

都在 `/usr/local/bin/Orris/config.json`：

```json
{
  "panel_url": "https://panel.example.com",
  "agent_id": "面板给的编号",
  "token": "面板给的密钥",
  "pve_url": "https://127.0.0.1:8006",
  "pve_token": "orris@pve!agent-pve1=密钥",
  "pve_ca_file": "pve-ca.pem",
  "report_interval_secs": 30,
  "parallel_jobs": 4
}
```

| 字段 | 说明 |
| --- | --- |
| `panel_url`、`agent_id`、`token` | 面板地址、编号和密钥 |
| `pve_url` | PVE 接口地址 |
| `pve_token` | PVE 的 API 令牌，格式是 `账号!令牌名=密钥` |
| `pve_ca_file` | 签发 PVE 证书的 CA。PVE 换成了 Let's Encrypt 之类的证书时写 `null`，`pve_url` 写域名 |
| `pve_pool` | 令牌只能管理这个资源池时填它的名字，由 `--pool` 写入，不要手动改；默认没有 |
| `pve_ha` | 允许设置故障自动恢复，由 `--ha` 写入，不要手动改；默认没有 |
| `report_interval_secs` | 多久上报一次用量，最少 5 秒；流量每 10 秒左右计一次，客户在系统里自己关机时，最后这十几秒的算不到 |
| `parallel_jobs` | 同时执行几个任务；开通、备份、迁移这类慢任务和开关机、停用、改设置这类快任务各算各的，慢任务不会堵住关机；同一台虚拟机的任务始终按顺序执行 |

改完检查一下再重启：

```bash
orris check && systemctl restart orris
```

服务文件升级时会被覆盖，要改用 `systemctl edit orris`。

## 只碰自己开的机器

Orris 开的虚拟机描述里有一行 `thorn-instance: 编号`，标签是 `thorn`。没有这一行或编号对不上的机器，Orris 一律拒绝操作。不要手动删这一行。

手动建的机器，只有管理员在面板的「接管和清理」里点了「接管」，才会加上这一行，变成某个用户的云主机。机器不会停，硬盘和系统不动；网卡限速、允许的 IP 和防火墙改按面板的设置。有多块网卡、硬盘接法不支持的机器和特权容器不能接管。

面板每 6 小时把机器的配置和 PVE 里的核对一次，不一样的地方会列出来，由管理员决定要不要改回去。Orris 不会自己改。

在 PVE 里给这些机器手动加的防火墙规则会保留，并且排在客户自己设的规则前面。不要把备注写成 `thorn`，那是 Orris 用来认自己规则的。

这个限制由 Orris 自己遵守，`orris@pve` 令牌本身默认能管理整个集群的虚拟机。`config.json` 里有这个令牌，不要外传。

### 用资源池限制令牌（可选）

让令牌只能管理一个资源池里的机器，对其他机器连看都看不到：

```bash
orris upgrade --pool thorn
```

脚本会停一下 Orris，建好资源池 `thorn` 和 `thorn-templates`，把 Orris 开的机器和虚拟机模板分别放进去，再收回令牌对整个集群的权限。虚拟机不受影响。以后新开的机器会自动进池，升级时保持不变。

- 新做的虚拟机模板要自己放进 `thorn-templates`，否则面板里看不到。容器模板不用。
- 不要把机器移出 `thorn`。移出后 Orris 管不了它，任务会报「not in the pool」。
- 已经在别的资源池里的机器，脚本不会动，会停下来告诉你怎么移；在别的池里的模板会列出来，由你决定。
- 令牌仍然能看节点状态、在所有存储上分配空间、使用所有网桥。

重新运行同一条命令会把漏掉的机器和模板补进池里。退回原来的权限：

```bash
orris upgrade --no-pool
```

## 开发

```bash
cargo test --workspace
```

测试用假的 PVE 和假的面板，不需要真实环境。

`protocol/` 是和面板之间的消息格式，面板仓库的 `backend/src/idc-protocol` 里有一份同样的，两边要一起改，包括 `messages.json`。面板和 Orris 不会同时升级，新加的字段要有默认值；对方不认识就没法工作的改动，才把 `PROTOCOL_VERSION` 加一。

发布：推送标签，例如 `v0.1.2`。版本号取自标签，不用改 `Cargo.toml`。

给发布签名（建议做，只用做一次）：在自己的电脑上生成一对密钥，

```bash
ssh-keygen -t ed25519 -N '' -C orris-release -f orris-release-key
```

把 `orris-release-key` 的内容存成仓库的 Secret `ORRIS_RELEASE_KEY`，再把 `orris-release-key.pub` 的内容填进 `install.sh` 的 `RELEASE_KEY`，然后发布。装过这一版的节点以后只接受有签名的版本，私钥要另外备份好。`RELEASE_KEY` 留空时只核对校验和。

## 开源协议

GPL-3.0-only，见 [LICENSE](LICENSE)。
