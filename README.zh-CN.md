# SteamController-Dongle-Flash

[English](README.md) | [简体中文](README.zh-CN.md)

将刷成 **SteamVR Watchman** 的 **SteamController 2015 接收器**恢复为 Steam Controller 固件。Windows x64 Rust 命令行工具，无需 Python、外部 `hidapi.dll`，恢复时也不需要调用 Valve 升级器。

**这是破坏性的固件操作。进入 bootloader 本身就可能擦除页 0；之后的备份无法找回原来的页 0。操作可能导致接收器损坏或无法恢复。**

## 下载与固件

在 [Releases](https://github.com/Sonic853/SteamController-Dongle-Flash/releases/latest) 下载 `SteamController-Dongle-Flash.exe`，核对同一版本 `SHA256SUMS.txt` 中的摘要：

```powershell
Get-FileHash .\SteamController-Dongle-Flash.exe -Algorithm SHA256
```

EXE 未签名。仓库和发布文件**不包含、不下载、不内嵌 Valve 固件**。请使用自己 Steam 安装中的受支持 `d0ggle.bin`，常见位置：

```text
C:\Program Files\Steam\controller_base\d0ggle.bin
```

安装路径可能不同。工具仅接受以下镜像，没有跳过摘要检查的选项：

| 项目 | 要求 |
|---|---|
| 文件长度 | 19,118 字节 |
| SHA-256 | `93112caa267e5d79cd8bc26acfd6cda5a1a6b5a682ab7594b262dde510edba21` |
| 填充后写入及验证范围 | `0x0000–0x4BFF`，19,456 字节 |
| 预期运行态身份 | `28DE:1142 / Steam Controller` |

不要把 Watchman 镜像或任意备份当作恢复镜像。

## 操作前

* 完全退出 Steam 和 SteamVR；拔掉其他接收器及 VR 硬件，只留下目标接收器。
* 保持稳定 USB 供电，操作期间不要拔插、移动或复位。
* 在 Windows 设备管理器记录物理 USB 位置。设备可能没有序列号，切换模式后 HID 路径会变化。
* 每次重新枚举后核对物理端口。枚举候选不等于同一物理设备，不能直接选择列表第一项。
* 如果设备可能停在一次中断的页数据传输中，**不要继续发送命令或重复刷写**。普通读取器假定 bootloader 处于空闲协议状态，先保留日志并调查。

## PowerShell 操作步骤

在下载的 EXE 所在目录运行。以下是需要分别确认的步骤，不是无人值守恢复脚本。

### 1. 离线检查固件，枚举设备

```powershell
$tool = (Resolve-Path '.\SteamController-Dongle-Flash.exe').Path
$firmware = 'C:\Program Files\Steam\controller_base\d0ggle.bin'
& $tool --version
& $tool inspect-firmware --firmware $firmware
& $tool list
```

`inspect-firmware` 仅读取本地文件，不初始化 HID。`list` 只枚举受支持设备，不发送 Feature 报告；不传子命令也默认枚举。

| VID:PID | 状态 |
|---|---|
| `28DE:2100 / 2101 / 2102` | Watchman 运行态 |
| `28DE:1142` | Steam Controller 运行态 |
| `28DE:1042 / 1043` | bootloader |

复制目标设备完整的 `path_b64`。SC 运行态有多个接口，进入模式必须选择 **interface 1 / `MI_01`**；bootloader 接口要求为 0 或未知。工具在发送报文前检查描述符。

### 2. 进入 bootloader——可能擦除页 0

如果已确认目标处于 bootloader，跳过此步。

```powershell
$runtimePath = '<粘贴已核对的运行态_PATH_B64>'
& $tool enter-bootloader --path-b64 $runtimePath `
  --confirm-mode-switch --accept-flash-modification
& $tool list
```

**切换模式不保证无损。** Windows error 31 等断连错误也可能发生在已经成功切换时。不要盲目重发命令；先枚举，检查同一物理 USB 位置是否出现新的 bootloader。

PID 对应并不固定：转换后的 Watchman 可能仍保留 `1042` bootloader。`--wait-seconds` 只帮助查找候选，不证明物理身份，也不会自动刷写。

复制 bootloader 的**新** `path_b64`，不能复用运行态路径：

```powershell
$bootPath = '<粘贴已核对的_BOOTLOADER_PATH_B64>'
```

### 3. 可选：双遍备份整个主 Flash

```powershell
New-Item -ItemType Directory -Force .\backups | Out-Null
$backupDir = ".\backups\before-$(Get-Date -Format yyyyMMdd-HHmmss)"
& $tool dump --path-b64 $bootPath --output $backupDir --length 0x8000
```

只请求版本、半区选择和读块操作，双遍读取 32 KiB，保存 `pass1.bin`、`pass2.bin`、`session.json`、`events.jsonl`。输出目录必须是**全新目录**，父目录必须存在。

这是**进入 bootloader 后的主 Flash 快照**，不是切换前原始完整备份，不包含 InfoPage。两遍一致不能证明没有读取屏蔽。两遍不同或内容可疑时，应停止调查，不自动重试。

### 4. 刷回 Steam Controller

```powershell
New-Item -ItemType Directory -Force .\sessions | Out-Null
$sessionDir = ".\sessions\restore-$(Get-Date -Format yyyyMMdd-HHmmss)"
& $tool flash-steam-controller --path-b64 $bootPath `
  --firmware $firmware --output $sessionDir `
  --confirm-flash --reset-after-verify
```

工具依次：

1. 在访问 HID 前核对固定固件摘要。
2. 双遍备份覆盖区 `0x0000–0x4BFF`；内容不同或可疑则拒绝写入。
3. 按页 `2–37 → 必要时完整八块安全跳转页 → 1 → 0` 处理；相同页跳过，实际写入页完整读回。
4. 再次读回整个填充后的应用范围，比对成功才允许复位。

末尾以 FF 填充。不主动写 `0x4C00–0x7FFF`，不替换 bootloader、不解锁 Flash、不接受任意镜像。未指定 `--reset-after-verify` 时，校验成功后仍留在 bootloader。

### 5. 确认结果

```powershell
& $tool list
```

确认同一 USB 位置已返回 `28DE:1142 / Steam Controller`。本次实测接收器提供接口 0–4。之后再打开 Steam，自行测试配对和输入。

**不要为了验证再次进入 bootloader，那可能再次擦除刚恢复的页 0。**

复位可能先断开，来不及返回完成应答。退出码 4 / `verified_reset_unconfirmed` 表示应用读回通过、复位应答未确认；应独立检查枚举，不要仅因该状态重刷或重发复位。

## 命令与退出状态

```powershell
& $tool --help
& $tool enter-bootloader --help
& $tool flash-steam-controller --help
```

| 退出码 | 含义 |
|---|---|
| `0` | 请求操作完成，不代表无线功能验证通过 |
| `2` | 失败；停止并保留日志 |
| `3` | 双遍读取一致，但内容存在可疑模式 |
| `4` | 应用读回通过，复位完成未确认 |
| `130` | 用户取消；不自动恢复或复位 |

`--timeout-ms` 默认 3000（100–60000），限制协议完成标记的等待，不是 Windows HID 调用的硬超时。Ctrl+C 在后续协议检查点取消，不能撤销已发生的写入。

## 已验证范围与限制

底层修正后的实现已在**一只备用 SteamController 2015 接收器**（bootloader `19.0 / 1042`）上完成：

* 原生 Valve 升级器刷成 `2101 / Watchman Dongle`，再用 Rust 刷回 SC，整应用范围读回一致并恢复运行态枚举。
* Rust 已写入的 SC 再刷同一镜像，仅模式切换修改过的页 0 需要重写，另外 37 页一致跳过。
* 完整八块安全跳转页分支已实机执行。此前单块短写实现曾失败，本版不再使用该实现。

公开版移除了只适用于某次事故的手动恢复程序，公开版本从 **1.0.0** 开始。离线测试使用合成数据和模拟 Transport，不包含固件，也不访问真实 USB 设备。

不保证其他硬件兼容，尚未测试无线配对/输入；不备份 InfoPage，也不提供自动救砖。备份一致和正常枚举都不能代替完整功能测试。

## 源码编译

需要 Windows x64、稳定版 Rust、MSVC C++ 生成工具及 Windows SDK：

```powershell
git clone https://github.com/Sonic853/SteamController-Dongle-Flash.git
cd SteamController-Dongle-Flash
cargo fmt --all -- --check
cargo test --release --locked --target x86_64-pc-windows-msvc
cargo clippy --locked --all-targets --target x86_64-pc-windows-msvc -- -D warnings
cargo build --release --locked --target x86_64-pc-windows-msvc
```

产物：`target\x86_64-pc-windows-msvc\release\steamcontroller-dongle-flash.exe`。`.cargo/config.toml` 启用静态 CRT，`hidapi` 使用 `windows-native`。从仓库根目录运行 Cargo，确保配置生效。

GitHub Actions 自动检查格式、运行离线测试/Clippy、构建 Windows x64 并上传构建产物。推送与 Cargo 版本一致的 `v<版本号>` 标签（首版 `v1.0.0`）后，自动创建 Release，发布已测试的 EXE、SHA-256 文件和许可证。CI 不刷真实硬件，也不需要固件文件。

## 许可证

[MIT](LICENSE)。Valve 固件不属于本仓库，不受本仓库许可证授权。Steam、SteamVR、Steam Controller、Watchman 等名称属于其各自权利人；本项目独立开发，非 Valve 官方工具。
