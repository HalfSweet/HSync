<div align="center">

<img src="assets/brand/app-icon.svg" width="112" height="112" alt="HSync 图标">

# HSync

**现代的通用逻辑分析仪上位机**

采集、触发、解码、测量：多家厂商的逻辑分析仪，用同一个上位机。

[![Release](https://img.shields.io/github/v/release/HalfSweet/HSync?style=flat-square&label=release&color=45658D)](https://github.com/HalfSweet/HSync/releases/latest)
[![Downloads](https://img.shields.io/github/downloads/HalfSweet/HSync/total?style=flat-square&color=277165)](https://github.com/HalfSweet/HSync/releases)
[![Platform](https://img.shields.io/badge/platform-macOS%20%7C%20Windows%20%7C%20Linux-665A8A?style=flat-square)](#下载)
[![License](https://img.shields.io/badge/license-Apache--2.0%20OR%20GPL--3.0-845169?style=flat-square)](#许可)

[English](README.md) · **简体中文**

[下载](#下载) · [快速上手](#快速上手) · [用户指南（英文）](docs/user-guide.md) · [反馈问题](https://github.com/HalfSweet/HSync/issues/new)

</div>

<br>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/screenshots/zh-CN/hero-dark.webp">
  <img src="assets/screenshots/zh-CN/hero-light.webp" alt="HSync 显示一段包含 I²C、UART、SPI 与 CAN-FD 总线的采集：解码结果位于对应波形上方，右侧是 I²C 的数据流">
</picture>

HSync 是不绑定任何厂商的逻辑分析仪桌面上位机。它支持 DreamSourceLab 的 DSLogic、正点原子（ALIENTEK）的 ATK-Logic、PXLogic 的 PX-Logic 与矽速（Sipeed）的 SLogic 系列，以及 8 通道 Saleae Logic 克隆版（[完整列表](#支持的设备)），每台设备都能用上同样的功能。接上设备，按下「采集」：I²C、UART、SPI 与 CAN 的解码结果就显示在对应波形的正上方，采集还没结束就能看到，数十种协议解码器搜索即用。HSync 以自己的 `.hsync` 格式保存采集，能打开、导出 DSView 的 `.dsl` 文件，也能导入 VCD、FST、GHW 波形，以前的采集照常可用；运行所需的一切都已打包在内：设备固件与解码器。

手边没有硬件？HSync 会打开内置的「演示设备」，回放一段包含四种总线的采集数据，所有功能都可以马上试用。

uiharu 也作为独立的 Apache-2.0 Rust 库提供：`cargo add uiharu`。
命令行工具可通过 `cargo install uiharu-cli --locked` 安装。发布包已包含解码器实现，
无需安装 Node/pnpm。参见[引擎指南](uiharu/)与 [API 文档](https://docs.rs/uiharu)。

## 支持者

感谢矽速科技（Sipeed）对 SLogic 系列逻辑分析仪适配工作的大力支持，也感谢 PocketJS 对 HSync 的赞助。

<a href="https://sipeed.com/">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/supporters/sipeed-dark.svg">
    <img src="assets/supporters/sipeed.svg" height="36" align="absmiddle" alt="矽速科技 Sipeed">
  </picture>
</a>
&emsp;
<a href="https://pocketjs.dev/">
  <img src="assets/supporters/pocketjs.svg" height="44" align="absmiddle" alt="">&nbsp;<strong>PocketJS</strong>
</a>

## 功能

### 采集

- **支持多家厂商的逻辑分析仪**：全部 DreamSourceLab DSLogic 型号、正点原子 ATK-Logic DL16 与 DL16 Plus、PXLogic 的 PX-Logic 32、16 Pro、16 Plus 与 16 Base，矽速 SLogic Combo 8、SLogic16U3 与 SLogic32U3，以及运行 sigrok fx2lafw 固件的 8 通道 Saleae Logic 克隆版（[完整列表](#支持的设备)）。HSync 按各厂商自家软件的方式驱动设备（Saleae Logic 克隆版则按 sigrok fx2lafw 固件定义的方式），所需的固件与 FPGA 位流自动加载。
- **Buffer 与 Stream 两种模式**：设备支持时，可启用 RLE 压缩让时长超出设备内存；所需内存超过本机一半时会提前提醒。
- **单次、重复、循环、即时四种采集方式。** 重复采集时，屏幕保留上一次的完整结果，新的一次在后台采集；循环采集持续进行，只保留最新的一段。
- **设备选项**：阈值电压、毛刺滤波、外部时钟、外部触发输入等，设置会被记住。
- **支持热插拔。** 打开演示设备时插入逻辑分析仪，HSync 会提示切换过去；USB 短暂断开后，HSync 会重新打开设备并恢复设置。

### 触发

- **触发条件直接设在通道行上。** 点通道名右侧的触发位，选择上升沿、下降沿、任意沿、高电平或低电平。
- **多级触发**最多 16 级，每级由两组条件组合而成，满足指定次数后进入下一级；**串行触发**可匹配最多 16 位的数据值（DSLogic 的 Buffer 模式）。
- **触发位置可调**，标尺以触发点为零点计时。

![触发面板设置为三级触发，条件设在通道 D0、D1 与 D5 上](assets/screenshots/zh-CN/trigger.webp)

### 解码

- **I²C、UART、SPI 与 CAN 解码器**，解码块与波形对齐，逐事件显示总线上实际传输的内容，不猜测其含义。
- **数十种协议**来自 HSync 自己的解码引擎 [uiharu](uiharu/)，涵盖总线、调试与跟踪链路、闪存与 SD 卡、RTC、传感器、转换器、显示器和无线接口。兼容的解码层可以连成链，例如 UART → Modbus RTU → Modbus PDU，或 JTAG → JTAG-DP → MEM-AP。[覆盖记录](docs/decoder-coverage.md)列出了支持的器件配置，以及与 DSView、sigrok 尚存的差异。
- **更深层的协议解析**涵盖 cJTAG OScan0/1、SWD 调试与内存访问观测、1-Wire 存储器和 PIO 器件、CFP 管理、MIDI 名称、DMX 时序以及按版本选择的 LIN 校验。
- **解码跟着采集走**：设备还在填充采集时结果就陆续出现，期间也能添加或修改解码器。
- **自己编写解码器**：用 HSync 的 TypeScript 解码器语言编写，可自带多语言名称，在设置中加载即可使用，无需重新构建应用，用到它的采集文件会随文件携带；与内置解码器同名的模块会替代它。
- **数值可用十六进制、十进制、八进制、二进制或 ASCII 显示**，每个解码器各自选择。
- 波形右侧的**数据流**（也可以放进独立窗口，挪到另一块屏幕上）列出一个解码器的全部结果：点一行跳到波形上的对应位置并查看它的全部字段，也可以复制列表或导出为 CSV、文本。

![搜索 0x4F：含有它的 I²C 数据字节在时间线与数据流中都被高亮](assets/screenshots/zh-CN/search.webp)

### 测量与搜索

- **全程概览**显示整段采集与各解码器的活动区间，哪里有数据一目了然，点一下就能跳过去。
- **悬停在脉冲上**读出宽度，以及它与下一个脉冲构成的周期、频率与占空比。
- **单击两个边沿**测量间隔，同一通道或跨通道均可，指针会自动吸附到边沿。
- **在标尺上拖出选段**，查看时长以及每个通道在段内的上升沿、下降沿数量。
- **搜索**解码结果中的数值、字节序列或事件种类（`0x4F 0x32`、`address`），或按电平条件查找（如 `D3=R D5=1`）。

![暗色主题下测量一个 SCL 周期（10.04 µs），并列出选段内各通道的边沿数](assets/screenshots/zh-CN/measure.webp)

### 文件

- **以 `.hsync` 文件保存采集**，解码器、通道名、颜色与视图一并保存；**打开各版本的 DSView `.dsl` 采集文件**，支持的解码设置会被转换，暂不支持的设置仍会保留并显示导入说明；导出的 `.dsl` 文件 DSView 也能打开，通道名一并保存。
- **导入 VCD、FST、GHW 波形**：仿真器与 FPGA 片上逻辑分析仪（Vivado ILA、Signal Tap 等）导出的波形，勾选信号后每一位成为一个通道，采样率就是文件当初的采样时钟。
- **导出 DSView `.dsl`、CSV、VCD、FST、sigrok `.sr` 与原始二进制**：可以导出全程或选段、全部通道或部分通道。
- **会话**保存设备设置、通道、触发与解码器；也能加载 DSView 的 `.dsc` 会话。

### 界面

- **「亮色」与「暗色」两种主题**，「舒适」与「紧凑」两种密度，简体中文与英文界面。
- **支持时用 WebGPU 绘制波形**，不支持时回退到 Canvas2D。
- **快捷键**覆盖缩放、平移、搜索、打开、保存等操作，均可自定义。
- **应用内更新**：启动时检查新版本，一键安装。

### 命令行与自动化（`hsync-cli`）

- **独立无头命令行工具（`hsync-cli`）**，面向脚本、硬件在环测试与 AI Agent：涵盖 `doctor`、`devices`、`catalog`、声明式 `capture`（支持 `--trigger-timeout`、`--fallback-instant`、内存护栏、`--exec` 先武装后激励协同，以及基于 `--stop-on-error` / `--stop-on-event` / `--post-trigger` 的实时协议事件软件触发早停）、L0 信号体检 `inspect`、L1/L2 `decode`（简写流水线、解码摘要、结构化 `--where` 过滤、紧凑协议视图与 NDJSON）、L3 `transitions` / Unicode `wave` / `measure`（脉宽、边沿、毛刺、跨通道延迟）、`search`、前后对照 `diff`、声明式断言 `assert` 与 `export`。
- **内置有状态 MCP 服务器（`hsync-cli mcp`）**（stdio JSON-RPC 2.0）：在多轮 Agent 会话期间保持 USB 逻辑分析仪常驻与采集数据驻留内存，提供两阶段 `capture_arm` / `capture_collect`、实时协议事件早停、`capture_diff`、`capture_assert` 与自定义 `uiharu` DSL IR 模块热加载。
- **全局 `--json` 结构化输出**（统一双坐标系与可恢复错误提示），并在 [skills/hsync-cli/SKILL.md](skills/hsync-cli/SKILL.md) 提供官方 Agent Skill。参见[命令行指南（英文）](docs/cli.md)。

## 下载

在 [Releases 页面](https://github.com/HalfSweet/HSync/releases/latest)下载最新版本。

| 平台    | 安装包                               | 系统要求                           |
| ------- | ------------------------------------ | ---------------------------------- |
| macOS   | `.dmg`（Apple 芯片与 Intel）         | macOS 13.3 或更高版本              |
| Windows | `-setup.exe`（x64）                  | Windows 10 或 11                   |
| Linux   | `.AppImage`、`.deb` 或 `.rpm`（x64） | Ubuntu 22.04、Debian 12 或更新版本 |

固件与协议解码器都已包含在内，无需另装厂商软件。其他平台可以[从源码构建](#从源码构建)。

### 首次运行

- **macOS**：HSync 尚未经过 Apple 公证，第一次打开时 macOS 会提示无法验证此 App。关闭提示后，打开「系统设置 → 隐私与安全性」，在关于 HSync 的提示旁点击「仍要打开」。只需操作一次。
- **Windows**：安装程序尚未签名，SmartScreen 可能会拦截：点击「更多信息 → 仍要运行」。HSync 通过 WinUSB 驱动访问逻辑分析仪；如果提示没有可用的 USB 驱动，用 [Zadig](https://zadig.akeo.ie/) 为设备安装 WinUSB（「Options → List All Devices」，选中该设备，选择「WinUSB」后点击「Install Driver」或「Replace Driver」）。
- **Linux**：要以普通用户身份使用逻辑分析仪，为它的厂商添加 udev 规则，然后重新插拔设备。DSView 与 PXView 会安装各自的规则，已覆盖的可以跳过。

  ```sh
  # DreamSourceLab DSLogic
  sudo tee /etc/udev/rules.d/60-dreamsourcelab.rules > /dev/null <<'EOF'
  SUBSYSTEM=="usb", ATTRS{idVendor}=="2a0e", MODE="0666"
  EOF
  # 正点原子 ATK-Logic
  sudo tee /etc/udev/rules.d/60-atk-logic.rules > /dev/null <<'EOF'
  SUBSYSTEM=="usb", ATTRS{idVendor}=="1a86", ATTRS{idProduct}=="ffcc", MODE="0666"
  EOF
  # PXLogic PX-Logic
  sudo tee /etc/udev/rules.d/60-pxlogic.rules > /dev/null <<'EOF'
  SUBSYSTEM=="usb", ATTRS{idVendor}=="1a86", ATTRS{idProduct}=="5237", MODE="0666"
  SUBSYSTEM=="usb", ATTRS{idVendor}=="16c0", ATTRS{idProduct}=="05dc", ATTRS{manufacturer}=="PX*", MODE="0666"
  EOF
  # 矽速 SLogic
  sudo tee /etc/udev/rules.d/60-sipeed-slogic.rules > /dev/null <<'EOF'
  SUBSYSTEM=="usb", ATTRS{idVendor}=="359f", ATTRS{idProduct}=="0300|3000|3031|3032", MODE="0666"
  EOF
  # Saleae Logic 克隆版（fx2lafw）
  sudo tee /etc/udev/rules.d/60-fx2lafw.rules > /dev/null <<'EOF'
  SUBSYSTEM=="usb", ATTRS{idVendor}=="0925", ATTRS{idProduct}=="3881", MODE="0666"
  EOF
  sudo udevadm control --reload-rules
  sudo udevadm trigger
  ```

### 更新

HSync 每次启动时检查新版本（可在「设置 → 行为」里关闭）。有新版本时，设置按钮上会出现一个小圆点：打开「设置 → 关于」，点击「下载并重启」。

### Nix

在启用了 flakes 的 x86_64 Linux 上，`nix run github:HalfSweet/HSync` 会构建并启动 HSync。在 NixOS 上，flake 提供的模块会同时安装 HSync 和 udev 规则：

```nix
{
  inputs.hsync.url = "github:HalfSweet/HSync";

  # 加入 nixosSystem 的 modules：
  #   hsync.nixosModules.default
  #   { programs.hsync.enable = true; }
}
```

Nix 软件包不会自行更新，请改为更新 flake 输入。`nix develop` 会打开一个包含 HSync 开发所需工具的 shell。

## 快速上手

1. **打开设备。** 连接逻辑分析仪，在左上角的设备菜单里选中它。有些设备第一次打开时，HSync 要先加载固件，需要几秒钟。没有硬件时，当前设备就是「演示设备」。
2. **设置采集。** 设备菜单右边的按钮显示采样率、时长与通道数，点它即可修改这些以及设备选项：运行模式（Buffer / Stream）、阈值，以及设备提供的其他设置，如毛刺滤波或外部时钟。
3. **设置触发**（可选）。点通道名右侧的触发位，选择一种边沿或电平。顶栏的「触发」里有触发位置、多级触发与串行触发。
4. **采集。** 点「采集」。旁边的下拉箭头可以在「单次」「重复」「循环」之间切换，或发起忽略触发条件的「即时」采集。
5. **解码。** 点「添加协议解码」，搜索协议并为它选择通道。点顶栏右侧的「数据流」按钮查看全部解码结果。
6. **细看。** Ctrl/⌘ + 滚轮缩放，拖动平移，`Home` 缩放到全程。指针悬停在脉冲上即可读数，单击两个边沿测量间隔，按 `/` 搜索。
7. **保存。** ⌘S / Ctrl+S 保存为 `.hsync` 文件，解码器、颜色与视图一并保存；导出菜单里的「导出…」可以导出 DSView `.dsl`、CSV、VCD、FST、sigrok 与二进制文件。

全部功能与快捷键见[用户指南](docs/user-guide.md)（英文）。

## 支持的设备

| 厂商           | 设备                | 通道数 | USB       |
| -------------- | ------------------- | ------ | --------- |
| DreamSourceLab | DSLogic             | 16     | 2.0       |
| DreamSourceLab | DSLogic Pro         | 16     | 2.0       |
| DreamSourceLab | DSLogic Plus        | 16     | 2.0       |
| DreamSourceLab | DSLogic Basic       | 16     | 2.0       |
| DreamSourceLab | DSLogic U2Basic     | 16     | 2.0       |
| DreamSourceLab | DSLogic U2Pro16     | 16     | 2.0       |
| DreamSourceLab | DSLogic U3Pro16     | 16     | 3.0       |
| DreamSourceLab | DSLogic U3Pro32     | 32     | 3.0       |
| 正点原子       | ATK-Logic DL16      | 16     | 2.0       |
| 正点原子       | ATK-Logic DL16 Plus | 16     | 2.0       |
| PXLogic        | PX-Logic 32         | 32     | 3.0       |
| PXLogic        | PX-Logic 16 Pro     | 16     | 3.0       |
| PXLogic        | PX-Logic 16 Plus    | 16     | 3.0       |
| PXLogic        | PX-Logic 16 Base    | 16     | 3.0       |
| 矽速           | SLogic Combo 8      | 8      | 2.0       |
| 矽速           | SLogic16U3          | 16     | 3.0       |
| 矽速           | SLogic32U3          | 32     | 3.2 Gen 2 |
| 多家           | Saleae Logic 克隆版 | 8      | 2.0       |
| —              | 演示设备            | 16     | 内置      |

HSync 与每台设备的通信方式都与其厂商的软件逐字节一致：DSLogic 同 DSView，ATK-Logic 同正点原子的 ATK-Logic 软件，PX-Logic 同 PXView。已在 DSLogic U2Pro16 上实测；如果你在用其他型号，欢迎[反馈使用情况](https://github.com/HalfSweet/HSync/issues/new)。DSCope 示波器、DSView 的示波器与数据采集模式、ATK-Logic 设备的 PWM 输出，以及 PX-Logic 设备的触发输出与 PWM 输出暂不支持。ATK-Logic 设备的固件请用正点原子的 ATK-Logic 软件更新。HSync 打开固件版本不同的 PX-Logic 设备时，会先把 PXView 1.6.5 的固件写入设备，与 PXView 对待自家固件的做法相同。

SLogic16U3 与 SLogic32U3 的驱动使用 Rust 与 nusb，参照[矽速官方驱动](https://github.com/sipeed/libsigrok/tree/slogic-dev/src/hardware/sipeed-slogic-analyzer)移植。支持 Stream 采集、简单软件触发、循环采集和 0–6 V 阈值，用到的高位通道越少，采样率越高。SLogic16U3 在 USB 3.0 下 16 通道最高 200 MHz，仅用 D0–D7 时 400 MHz，仅用 D0–D3 时 800 MHz。SLogic32U3 接 10 Gbps USB 端口时 32 通道最高 200 MHz，仅用 D0–D15 时 400 MHz，仅用 D0–D7 时 800 MHz，仅用 D0–D3 时 1400 MHz；接 5 Gbps 端口时依次为 100、200、400 和 800 MHz。HSync 使用设备已安装的固件，不会刷写固件；SLogic32U3 需要 S/N 202610150528 或更新的固件（[升级方法](https://wiki.sipeed.com/hardware/zh/logic_analyzer/slogic32u3/Hardware_Specification.html#%E6%9B%B4%E6%96%B0%E5%9B%BA%E4%BB%B6)）。接上 SLogic32U3 的 ADC 模组后，每组 8 个输入（D0–D7 … D24–D31）都可以读成一路 ±15 V 的 8 位模拟通道，和数字通道一起显示为波形。引导加载模式暂不支持。详见[连接与采集说明（英文）](docs/user-guide.md#sipeed-slogic)。

**SLogic Combo 8** 同样使用设备现有固件，支持 Stream 采集、简单软件触发和循环采集。连接前请切换到逻辑分析仪模式（蓝色指示灯）；支持 `359f:0300` 和较新固件的 `359f:3000` 两种 USB ID。阈值固定，不可调节。官方驱动提供 D0–D1 最高 160 MHz、D0–D3 最高 80 MHz、D0–D7 最高 40 MHz；HSync 沿用该采样率表，包括超出原始 80 MHz 产品规格的 160 MHz 模式。Combo 8 适配已覆盖参考命令记录和模拟采集，仍待实机验证；不支持调试器与串口模式。

**8 通道 Saleae Logic 克隆版**（Cypress FX2，USB ID `0925:3881`）运行 sigrok 的开源固件 [fx2lafw](https://sigrok.org/wiki/Fx2lafw)，每次接入时由 HSync 加载到分析仪的 RAM 中。HSync 从不写入分析仪的 EEPROM，拔下后设备即恢复原状。HSync 原样附带 fx2lafw 0.1.7；该固件采用 GPL-2.0-or-later 许可，HSync 依 GPLv3 分发它，并注明其源代码的获取位置（[详情（英文）](src-tauri/resources/firmware/README.md#fx2lafw)）。HSync 以 Stream 模式采集 D0–D7，采样率 20 kHz 至 24 MHz，支持简单软件触发；克隆版把输入标为 1–8，对应 D0–D7。USB 跟不上时，采集会报错停止，不会留下缺口。原版 Saleae Logic 的 USB ID 相同，应可同样使用，但尚未实测，Windows 与 macOS 也未实测；已在 Linux 上用一台克隆版实测。

## 常见问题

**需要安装逻辑分析仪厂商的软件吗？**
不需要。HSync 自带固件与解码器。DSView 等厂商软件可以同时安装，HSync 也能打开 DSView 的采集文件与会话。

**能把采集数据带到其他软件里吗？**
可以：导出为 DSView 采集文件后用 DSView 打开，导出为 sigrok 会话后用 PulseView 打开，导出为 VCD 或 FST 后用 GTKWave、Surfer 等波形查看器打开，或导出为 CSV 用表格与脚本处理。反过来，「打开文件…」也能导入这些工具和 FPGA 片上逻辑分析仪写出的 VCD、FST、GHW 波形。

**日志在哪里？**
打开「设置」，在「诊断」下点击「在文件夹中显示」。[反馈问题](https://github.com/HalfSweet/HSync/issues/new)时附上最新的日志会很有帮助。

## 从源码构建

需要：

- [Node.js](https://nodejs.org/) 22.12 或更高版本，以及 [pnpm](https://pnpm.io/) 12
- [Rust](https://rustup.rs/)（stable）
- 所在平台的 [Tauri 系统依赖](https://tauri.app/start/prerequisites/)

解码器 TypeScript 源码由 Git 跟踪，生成的 IR 和 Rust 代码是可随时重新生成的本地输出。直接运行工作区 Cargo 命令之前，请先运行 `pnpm dsl:generate`。`pnpm tauri dev`、`pnpm tauri build` 和 `pnpm bundle` 会自动生成，`pnpm test` 仅准备 IR。环境要求及检查方法详见 [DSL 工作流程（英文）](uiharu/docs/dsl.md)。
