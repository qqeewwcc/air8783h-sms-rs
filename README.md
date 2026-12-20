# Air8783H SMS (Rust + Tauri + local authenticated G1 bridge)

一个面向 **Air8783H（Air780EH2_A11 / LuatOS V2056）** 的 Windows 本地短信
桌面程序。它通过 USB 读取运营商短信，并用独立的精简固件 + 认证 VUART
在本机发送中文、emoji 和自动级联的长短信；不依赖公共 MQTT 转发。

> 这是个人项目/实验性固件，不是经运营商或安全机构认证的商业产品。
> 真机发送按运营商分片计费；固件和桌面源码均按现状提供。

## 功能

- Rust `smsd` + redb ACID 本地库；Tauri 2 桌面界面；Windows DPAPI 保护配对材料。
- 自动发现接收日志口和 G1 发送 VUART；无需手工固定 COM 口或标记文件。
- 首次安装自动配对；换电脑/换 Windows 用户时对已配对模块显式重新配对，
  新主机获得新随机令牌，旧主机发送权限随即失效。
- 中文、emoji 等 Unicode 使用 UCS2；GSM 字符使用 GSM‑7；超出单条容量自动
  生成级联长短信。当前产品上限 1080 个 Unicode scalar、最多 64 个规划分片。
- 报价显示编码、预计分片及费用提醒，必须二次确认；按分片持久化
  `SMS_SENT` / `SMS_REPORT`，全部成功才 `Delivered`，混合为 `PartialFailed`，
  证据不足保持 `Submitted`，传输未知 `Unknown` 不自动重发。
- 本地 FSKV 持久事件日志，模组重启后仍可对账；同 `requestId` 重放不重发。
- 固件烧录脚本、G1 v0.2.0 源码和独立烧录套件。

## 目录

```text
crates/sms-core       纯领域模型、GSM7/UCS2 规划、协议/校验
crates/sms-storage    redb 存储、逐片原子状态迁移
crates/sms-transport  设备发现、G1 认证协议/串口/DPAPI 检查点
crates/smsd           Windows 服务进程、IPC、发送队列与回执 worker
apps/desktop          Tauri 2 + React/TypeScript 桌面界面
vendor/tauri-winres   构建所需的小型上游补丁
firmware/g1-v0.2.0    G1 精简 LuatOS 应用源码
firmware/flasher      固件烧录脚本与说明（发布 ZIP 内含第三方烧录器与 SOC）
```

## 安全边界（请先读）

- G1 配对 token 是随机生成的本地凭证，MAC 使用 SHA‑256 绑定请求/响应与单调序号；
  它不是经审计的硬件安全模块。拥有本机 USB 物理访问权的程序可发送显式
  `G1REPAIR` 让设备重配并重置旧 token，因此不要把它当作防物理攻击方案。
- Windows DPAPI 检查点绑定当前 Windows 用户；**不要提交/分享**
  `g1-checkpoint.dpapi`、运行时 token、短信数据库、日志或个人号码。
- 旧 G0 固件中的公共 MQTT 静态凭证、SIP/AirCloud 模块不在此仓库；不要复用到新桥。
- 仅用于你有权管理的 SIM/设备和合法短信。费用、运营商政策及号码/内容责任由使用者承担。
- 固件烧录会替换模组应用区。先自行保留原机备份；公开的烧录套件不包含旧私有 G0 固件。

## 桌面安装与使用

从 GitHub Releases 下载 `Air8783H-SMS-RS-G1-portable-win64.zip`，解压后运行
`install.ps1`，无需管理员。当前硬件需已运行 G1 v0.2.0 固件；若为其他固件，
使用 `Air8783H-G1-v0.2.0-flasher.zip` 的说明先备份再烧录。

启动后程序自动寻找认证 VUART 并为本 Windows 用户配对。发送：输入正文 → 获取报价
→ 核对编码/预计片数/费用 → 明确确认。`AIR8783H_G1_DISABLE=1` 可强制只收；
`AIR8783H_G1_PORT=COMx` 可手动指定发送口。

数据位置：`%LOCALAPPDATA%\Air8783H-SMS-RS\data\sms.db` 与
`g1-checkpoint.dpapi`，日志在 `%LOCALAPPDATA%\Air8783H-SMS-RS\logs`。

## 构建

先构建前端并放入 Tauri 嵌入资源，再构建 Rust：

```powershell
cd apps\desktop
npm ci
npm run build
cd ..\desktop\src-tauri
cargo build --release
cd ..\..\..
cargo build --release -p smsd
cargo test --workspace
cargo clippy -p smsd --all-targets -- -D warnings
```

环境：Windows x64、Rust GNU 工具链（含 `rust-lld`，见 `.cargo/config.toml`）、
Node.js/npm、WebView2。`apps/desktop/src-tauri/Cargo.toml` 通过 `vendor/tauri-winres`
固定所需补丁。发布包由项目脚本封装，二进制不提交进 Git。

## 固件烧录

烧录套件解压后运行 `flash-g1.cmd`，按说明输入 `FLASH`。脚本会拒绝在桌面程序或
`luatos-cli` 仍运行时继续，不会自动杀进程；使用未修改的工厂 SOC 作为引导基础，
写入精简 G1 脚本区，不触碰电脑端数据库。

套件包含：G1 v0.2.0 Lua、随附的两个 LuatOS 支持脚本、上游 `luatos-cli.exe`
与工厂 SOC。它们按原上游条款提供，详见套件 `README.md` 与 `SHA256SUMS.txt`。

## 已验证范围

- Air780EH2_A11 / LuatOS V2056、真实 USB 模块、单条短中文与 71/105 字中文
  自动两片、成功回执、应用/后台重启保持、幂等重放、部分失败模拟与回滚流程。
- Rust workspace 120 项测试、前端 8 项测试、严格 Clippy；真实费用以运营商账单为准。
- 其他模组/固件版本、所有地区/运营商、语音/VoLTE、原生 eUICC Profile 下载不在范围。

## License

本项目自有源码采用 MIT（见 `LICENSE`）。第三方固件、SOC、工具和依赖遵循各自许可；
不要将上游二进制误认为 MIT 授权。
