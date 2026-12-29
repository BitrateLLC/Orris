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

从 0.1.0 升上来要手动运行一次下面这条，配置、记录和流量会自动搬到新目录：

```bash
curl -fsSL https://raw.githubusercontent.com/BitrateLLC/Orris/main/install.sh | bash -s -- upgrade
```

卸载会全部删掉：程序、配置、记录、服务、系统用户，以及 PVE 里的 `orris@pve` 账号、角色和令牌。虚拟机不受影响。

```bash
orris uninstall
```

## 准备 PVE

1. 做系统模板：带 cloud-init 盘，装好 `qemu-guest-agent`（在线改密码要用），第一块网卡是 `net0`。模板名就是面板里选的系统名。模板不在共享存储上时，每个节点放一份同名的。
2. 打开数据中心防火墙，否则客户可以冒用别人的 IP，封 25 端口和客户自己设的防火墙规则也不会生效。打开后宿主机的入站默认是拒绝，先放行自己的管理地址。

按需准备：

- **备份**：加一个内容类型含「备份」的存储（NFS、PBS 都行），在面板的集群设置里选它。
- **救援系统**：把救援 ISO（例如 SystemRescue）传到内容类型含「ISO 镜像」的存储，在面板的集群设置里选它。存储不共享时每个节点放一份。
- **容器**：在 PVE 里下载容器模板（`pveam`）。容器不能在线改密码，也没有救援系统；硬盘 IO 上限只对虚拟机有效。
- **Windows**：模板里装好 VirtIO 驱动、`qemu-guest-agent` 和 [cloudbase-init](https://cloudbase.it/cloudbase-init/)（用 ConfigDrive），系统类型选 Windows，关机前用 sysprep 收尾。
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
| `report_interval_secs` | 多久上报一次用量，最少 5 秒 |
| `parallel_jobs` | 同时执行几个任务；同一台虚拟机的任务始终按顺序执行 |

改完检查一下再重启：

```bash
orris check && systemctl restart orris
```

服务文件升级时会被覆盖，要改用 `systemctl edit orris`。

## 只碰自己开的机器

Orris 开的虚拟机描述里有一行 `thorn-instance: 编号`，标签是 `thorn`。没有这一行或编号对不上的机器，Orris 一律拒绝操作。不要手动删这一行。

## 开发

```bash
cargo test --workspace
```

测试用假的 PVE 和假的面板，不需要真实环境。

`protocol/` 是和面板之间的消息格式，面板仓库的 `backend/src/idc-protocol` 里有一份同样的，两边要一起改，包括 `messages.json`。面板和 Orris 不会同时升级，新加的字段要有默认值；对方不认识就没法工作的改动，才把 `PROTOCOL_VERSION` 加一。

发布：推送标签，例如 `v0.1.2`。版本号取自标签，不用改 `Cargo.toml`。

## 开源协议

GPL-3.0-only，见 [LICENSE](LICENSE)。
