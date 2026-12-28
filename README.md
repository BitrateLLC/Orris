# Orris

在 Proxmox VE 上替 [Thorn](https://github.com/BitrateLLC/Thorn) 面板开通和管理虚拟机（KVM）。面板下发任务，Orris 调 PVE 的接口执行，再把结果、资源和流量报回去。Orris 主动连面板，宿主机不用开端口。一个集群装一个就够，支持 PVE 8 和 9。

消息格式见 [`protocol`](protocol/src/lib.rs)。

## 安装

在面板的「IDC 管理 → PVE 集群 → 接入配置」复制安装命令，在集群里任意一个节点上用 root 运行：

```bash
curl -fsSL https://raw.githubusercontent.com/BitrateLLC/Orris/main/install.sh | bash -s -- \
  --panel-url https://panel.example.com \
  --agent-id 面板给的编号 \
  --token 面板给的密钥
```

脚本会校验并安装 Release 里的程序，建好只给 Orris 用的 PVE 账号 `orris@pve`、角色和 API 令牌，写好 `/etc/orris.env` 并启动服务。

升级、卸载（`--purge` 连配置、记录和 API 令牌一起删，虚拟机不受影响）：

```bash
curl -fsSL https://raw.githubusercontent.com/BitrateLLC/Orris/main/install.sh | bash -s -- upgrade
curl -fsSL https://raw.githubusercontent.com/BitrateLLC/Orris/main/install.sh | bash -s -- uninstall
```

## 准备 PVE

1. 做系统模板：带 cloud-init 盘，装好 `qemu-guest-agent`（在线改密码要用），第一块网卡是 `net0`。模板名就是面板里选的系统名。模板不在共享存储上时，每个节点放一份同名的。
2. 打开数据中心防火墙，否则客户可以冒用别人的 IP。打开后宿主机的入站默认是拒绝，先放行自己的管理地址。

## 配置

都在 `/etc/orris.env`，改完运行 `systemctl restart orris`。

| 变量 | 默认 | 说明 |
| --- | --- | --- |
| `ORRIS_PANEL_URL` | 必填 | 面板地址 |
| `ORRIS_AGENT_ID` | 必填 | 面板给的编号 |
| `ORRIS_AGENT_TOKEN` | 必填 | 面板给的密钥 |
| `PVE_TOKEN` | 必填 | PVE 的 API 令牌，格式是 `账号!令牌名=密钥` |
| `PVE_URL` | `https://127.0.0.1:8006` | PVE 接口地址 |
| `PVE_CA_FILE` | 公共 CA | 签发 PVE 证书的 CA。PVE 换成了 Let's Encrypt 之类的证书时，去掉服务文件里相关的两行，`PVE_URL` 写域名 |
| `ORRIS_REPORT_SECS` | `30` | 多久上报一次用量，最少 5 秒 |
| `ORRIS_PARALLEL_JOBS` | `4` | 同时执行几个任务；同一台虚拟机的任务始终按顺序执行 |

任务记录和流量累计在 `/var/lib/orris`，删掉后流量从零开始算。

## 只碰自己开的机器

Orris 开的虚拟机描述里有一行 `thorn-instance: 编号`，标签是 `thorn`。没有这一行或编号对不上的机器，Orris 一律拒绝操作。不要手动删这一行。

## 开发

```bash
cargo test --workspace
```

测试用假的 PVE 和假的面板，不需要真实环境。

`protocol/` 是和面板之间的消息格式，面板仓库的 `backend/src/idc-protocol` 里有一份同样的，两边要一起改，包括 `messages.json`。面板和 Orris 不会同时升级，新加的字段要有默认值；对方不认识就没法工作的改动，才把 `PROTOCOL_VERSION` 加一。

发布：改 `Cargo.toml` 里的版本号，再推送同名的标签，例如 `v0.1.0`。

## 开源协议

GPL-3.0-or-later，见 [LICENSE](LICENSE)。
