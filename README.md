<div align="center">

<img src="assets/brand/app-icon.svg" width="112" height="112" alt="HSync logo">

# HSync

**A modern, general-purpose logic analyzer app**

Capture, trigger, decode and measure, with one app for logic analyzers from several makers.

[![Release](https://img.shields.io/github/v/release/HalfSweet/HSync?style=flat-square&label=release&color=45658D)](https://github.com/HalfSweet/HSync/releases/latest)
[![Downloads](https://img.shields.io/github/downloads/HalfSweet/HSync/total?style=flat-square&color=277165)](https://github.com/HalfSweet/HSync/releases)
[![Platform](https://img.shields.io/badge/platform-macOS%20%7C%20Windows%20%7C%20Linux-665A8A?style=flat-square)](#download)
[![License](https://img.shields.io/badge/license-Apache--2.0%20OR%20GPL--3.0-845169?style=flat-square)](#license)

**English** · [简体中文](README.zh-CN.md)

[Download](#download) · [Getting started](#getting-started) · [User guide](docs/user-guide.md) · [Report a problem](https://github.com/HalfSweet/HSync/issues/new)

</div>

<br>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/screenshots/en-US/hero-dark.webp">
  <img src="assets/screenshots/en-US/hero-light.webp" alt="HSync showing a capture of I²C, UART, SPI and CAN-FD buses, with decoded transfers above their waveforms and the I²C data stream beside them">
</picture>

HSync is a desktop app for logic analyzers that isn't tied to any one maker. It drives DreamSourceLab's DSLogic, ALIENTEK's ATK-Logic, PXLogic's PX-Logic and Sipeed's SLogic analyzers, as well as 8-channel Saleae Logic clones ([full list](#supported-devices)), and gives them all the same tools. Plug one in and press **Capture**: decoded I²C, UART, SPI and CAN traffic appears right above the waveforms it came from, while the capture is still running, and dozens of protocol decoders are a search away. HSync saves captures in its own `.hsync` format, opens and exports DSView's `.dsl` files and imports VCD, FST and GHW waveforms, so your captures come along, and everything it needs is in the package: the device firmware and the decoders.

No hardware at hand? HSync opens its built-in **Demo device**, which plays back a recording of four buses, so you can try everything straight away.

uiharu is also available as an independent Apache-2.0 Rust library: `cargo add uiharu`.
Use `cargo install uiharu-cli --locked` for its command line. Published packages
include the decoder implementations and need no Node/pnpm installation. See the
[engine guide](uiharu/) and [API documentation](https://docs.rs/uiharu).

## Supporters

Thank you to Sipeed for supporting our work on SLogic analyzers and to PocketJS for sponsoring HSync.

<a href="https://sipeed.com/">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/supporters/sipeed-dark.svg">
    <img src="assets/supporters/sipeed.svg" height="36" align="absmiddle" alt="Sipeed">
  </picture>
</a>
&emsp;
<a href="https://pocketjs.dev/">
  <img src="assets/supporters/pocketjs.svg" height="44" align="absmiddle" alt="">&nbsp;<strong>PocketJS</strong>
</a>

## Features

### Capture

- **Logic analyzers from several makers**: every DreamSourceLab DSLogic, ALIENTEK's ATK-Logic DL16 and DL16 Plus, PXLogic's PX-Logic 32, 16 Pro, 16 Plus and 16 Base, Sipeed's SLogic Combo 8, SLogic16U3 and SLogic32U3, and 8-channel Saleae Logic clones running sigrok's fx2lafw firmware ([full list](#supported-devices)). HSync drives each one the way its maker's own app does, or for the Saleae Logic clones the way sigrok's fx2lafw firmware defines, and loads the firmware and FPGA bitstreams they need by itself.
- **Buffer and Stream modes**, with RLE compression for captures longer than the device's memory where the device has it, and a warning when a capture would need more than half of your computer's memory.
- **Single, Repeat, Loop and Instant capture.** Repeat keeps the last complete capture on screen while the next one records in the background; Loop keeps capturing and holds on to the most recent stretch.
- **Device options** for the threshold voltage, glitch filter, external clock, external trigger input and more, remembered for next time.
- **Hot-plug aware.** Plug in a logic analyzer while the demo is open and HSync offers to switch to it; if the USB connection drops for a moment, HSync reopens the device with its settings.

### Trigger

- **Triggers on the channel rows.** Click the trigger slot to the right of a channel's name and pick a rising, falling or any edge, or a high or low level.
- **Stage triggers** with up to 16 stages, each combining two patterns that must hold a set number of times, and **serial triggers** on a data value of up to 16 bits (on a DSLogic in Buffer mode).
- **Adjustable trigger position**, with the ruler counting time from the trigger.

![The trigger panel set to a three-stage trigger, with conditions on channels D0, D1 and D5](assets/screenshots/en-US/trigger.webp)

### Decode

- **I²C, UART, SPI and CAN decoders**, drawn in line with the waveforms. They show what the bus carried, event by event, without guessing what it meant.
- **Dozens of protocols** from HSync's own decode engine, [uiharu](uiharu/): buses, debug and trace links, flash and SD cards, RTCs, sensors, converters, displays and radio interfaces. Compatible layers form chains, such as UART → Modbus RTU → Modbus PDU or JTAG → JTAG-DP → MEM-AP. The [coverage record](docs/decoder-coverage.md) lists supported device profiles and remaining differences from DSView and sigrok.
- **Deeper protocol interpretation** includes cJTAG OScan0/1, SWD debug and memory-access observations, 1-Wire memory/PIO devices, CFP management, MIDI names, DMX timing and version-specific LIN checksums.
- **Decoding keeps up with the capture**: results appear while the device is still filling it, and decoders can be added or changed meanwhile.
- **Decoders of your own**, written in HSync's TypeScript decoder language with their names in any language, loaded from Settings without rebuilding the app and carried along in the captures that use them; one named like a built-in decoder stands in for it.
- **Values in hex, decimal, octal, binary or ASCII**, chosen per decoder.
- **The data stream** beside the waveforms, or in a window of its own on another screen, lists everything a decoder found. Click a row to jump to it on the waveform and read all of its fields; copy the list or export it as CSV or text.

![A search for 0x4F: the I²C data byte that holds it, highlighted on the timeline and in the data stream](assets/screenshots/en-US/search.webp)

### Measure and search

- **An overview of the whole capture**, with each decoder's activity, to see where things happen and get there in one click.
- **Hover a pulse** to read its width, plus the period, frequency and duty cycle it makes with the next pulse.
- **Click two edges** to measure the time between them, on one channel or across channels; the pointer snaps to edges.
- **Mark a segment** on the ruler to see its duration and every channel's rising and falling edges inside it.
- **Search** decoded data for values, byte sequences or event kinds (`0x4F 0x32`, `address`), or find a level pattern such as `D3=R D5=1`.

![An edge measurement of one SCL period, 10.04 µs, and the edge counts of every channel in a marked segment, in the Dark theme](assets/screenshots/en-US/measure.webp)

### Files

- **Saves captures as `.hsync` files** with their decoders, channel names, colours and view, and **opens DSView `.dsl` captures** of every version. Supported decoder settings are translated; unsupported settings remain saved with import notes. Exported `.dsl` files open in DSView, with channel names.
- **Imports VCD, FST and GHW waveforms** from simulators and FPGA logic analyzers (Vivado ILA, Signal Tap, …): pick the signals, and each bit becomes a channel on the clock the file was sampled with.
- **Exports DSView `.dsl`, CSV, VCD, FST, sigrok `.sr` and raw binary**: the whole capture or a segment, all channels or a few.
- **Sessions** keep your device settings, channels, triggers and decoders; DSView `.dsc` sessions load too.

### Interface

- **Light and Dark themes**, Comfortable and Compact density, and English or Simplified Chinese.
- **Waveforms drawn with WebGPU** where it is available, with Canvas2D as the fallback.
- **Keyboard shortcuts** for zooming, panning, searching, opening, saving and more, all of which you can change.
- **Updates inside the app**: HSync checks at startup and installs a new version in one click.

### Command line & automation (`hsync-cli`)

- **Standalone headless CLI (`hsync-cli`)** for scripts, hardware-in-the-loop tests and AI coding agents: `doctor`, `devices`, `catalog`, declarative `capture` (with `--trigger-timeout`, `--fallback-instant`, memory guardrails, `--exec` arm-then-act DUT stimulation and live software protocol-event early stop via `--stop-on-error` / `--stop-on-event` / `--post-trigger`), L0 signal `inspect`, L1/L2 `decode` (shorthand pipelines, summaries, structured `--where` filters, compact protocol transcripts and NDJSON), L3 `transitions`, Unicode `wave`, `measure` (pulses, edges, glitches, cross-channel deltas), `search`, before/after `diff`, declarative `assert` and `export`.
- **Built-in stateful MCP server (`hsync-cli mcp`)** over stdio JSON-RPC 2.0: keeps USB analyzers and captures open in memory across multi-turn agent sessions, exposes two-phase `capture_arm` / `capture_collect`, live protocol-event early stop, `capture_diff`, `capture_assert` and hot-loading custom `uiharu` DSL IR modules.
- **Structured `--json` mode** across every command (including dual sample/time coordinates and actionable error hints) plus a ready-to-use Agent Skill in [skills/hsync-cli/SKILL.md](skills/hsync-cli/SKILL.md). See the [CLI guide](docs/cli.md).

## Download

Get the latest version from the [Releases page](https://github.com/HalfSweet/HSync/releases/latest).

| Platform | Package                             | Requirements                     |
| -------- | ----------------------------------- | -------------------------------- |
| macOS    | `.dmg` (Apple silicon and Intel)    | macOS 13.3 or later              |
| Windows  | `-setup.exe` (x64)                  | Windows 10 or 11                 |
| Linux    | `.AppImage`, `.deb` or `.rpm` (x64) | Ubuntu 22.04, Debian 12 or newer |

The firmware and the protocol decoders are included; you don't need any maker's app. On another platform, you can [build HSync from source](#building-from-source).

### First launch

- **macOS**: HSync isn't notarized by Apple yet, so the first time you open it, macOS says it can't verify the app. Close the message, open **System Settings → Privacy & Security** and click **Open Anyway** next to the note about HSync. You only need to do this once.
- **Windows**: the installer isn't code-signed yet, so SmartScreen may stop it: click **More info → Run anyway**. HSync reaches logic analyzers through the WinUSB driver; if it says no usable USB driver is available, install WinUSB for the device with [Zadig](https://zadig.akeo.ie/) (**Options → List All Devices**, select the device, choose **WinUSB** and click **Install Driver** or **Replace Driver**).
- **Linux**: to use a logic analyzer without root, add the udev rule for its maker, then plug the device in again. DSView and PXView install rules of their own, so you can skip the ones they cover.

  ```sh
  # DreamSourceLab DSLogic
  sudo tee /etc/udev/rules.d/60-dreamsourcelab.rules > /dev/null <<'EOF'
  SUBSYSTEM=="usb", ATTRS{idVendor}=="2a0e", MODE="0666"
  EOF
  # ALIENTEK ATK-Logic
  sudo tee /etc/udev/rules.d/60-atk-logic.rules > /dev/null <<'EOF'
  SUBSYSTEM=="usb", ATTRS{idVendor}=="1a86", ATTRS{idProduct}=="ffcc", MODE="0666"
  EOF
  # PXLogic PX-Logic
  sudo tee /etc/udev/rules.d/60-pxlogic.rules > /dev/null <<'EOF'
  SUBSYSTEM=="usb", ATTRS{idVendor}=="1a86", ATTRS{idProduct}=="5237", MODE="0666"
  SUBSYSTEM=="usb", ATTRS{idVendor}=="16c0", ATTRS{idProduct}=="05dc", ATTRS{manufacturer}=="PX*", MODE="0666"
  EOF
  # Sipeed SLogic
  sudo tee /etc/udev/rules.d/60-sipeed-slogic.rules > /dev/null <<'EOF'
  SUBSYSTEM=="usb", ATTRS{idVendor}=="359f", ATTRS{idProduct}=="0300|3000|3031|3032", MODE="0666"
  EOF
  # Saleae Logic clones (fx2lafw)
  sudo tee /etc/udev/rules.d/60-fx2lafw.rules > /dev/null <<'EOF'
  SUBSYSTEM=="usb", ATTRS{idVendor}=="0925", ATTRS{idProduct}=="3881", MODE="0666"
  EOF
  sudo udevadm control --reload-rules
  sudo udevadm trigger
  ```

### Updates

HSync looks for a new version each time it starts (turn this off under **Settings → Behaviour**). When one is out, a dot appears on the settings button: open **Settings → About** and click **Download and restart**.

### Nix

On x86_64 Linux with flakes enabled, `nix run github:HalfSweet/HSync` builds and starts HSync. On NixOS, the flake's module installs it together with the udev rules:

```nix
{
  inputs.hsync.url = "github:HalfSweet/HSync";

  # In the modules of your nixosSystem:
  #   hsync.nixosModules.default
  #   { programs.hsync.enable = true; }
}
```

The Nix package doesn't update itself: update the flake input instead. `nix develop` opens a shell with what you need to work on HSync.

## Getting started

1. **Open a device.** Connect your logic analyzer and choose it from the device menu at the top left. Some devices take a few seconds to open the first time, while HSync loads their firmware. Without hardware, you're on the **Demo device**.
2. **Set up the capture.** The button next to the device menu shows the sample rate, duration and channel count; click it to change them and the device's options: the operation mode (Buffer or Stream), the threshold and whatever else the device offers, such as a glitch filter or an external clock.
3. **Set a trigger** (optional). Click the trigger slot to the right of a channel's name and pick an edge or a level. **Trigger** in the top bar has the trigger position, stage triggers and serial triggers.
4. **Capture.** Press **Capture**. The arrow beside it switches between **Single**, **Repeat** and **Loop**, or starts an **Instant** capture that ignores the trigger.
5. **Decode.** Click **Add decoder**, search for a protocol and choose its channels. Open the **Data stream** from the button at the right of the top bar to list everything it decoded.
6. **Look closer.** Ctrl/⌘ + wheel zooms, dragging pans and `Home` shows the whole capture. Hover a pulse to read it, click two edges to measure between them and press `/` to search.
7. **Save.** ⌘S / Ctrl+S saves an `.hsync` file with the decoders, colours and view; **Export…** in the export menu writes DSView `.dsl`, CSV, VCD, FST, sigrok and binary files.

The [user guide](docs/user-guide.md) covers every feature and keyboard shortcut.

## Supported devices

| Maker          | Device              | Channels | USB       |
| -------------- | ------------------- | -------- | --------- |
| DreamSourceLab | DSLogic             | 16       | 2.0       |
| DreamSourceLab | DSLogic Pro         | 16       | 2.0       |
| DreamSourceLab | DSLogic Plus        | 16       | 2.0       |
| DreamSourceLab | DSLogic Basic       | 16       | 2.0       |
| DreamSourceLab | DSLogic U2Basic     | 16       | 2.0       |
| DreamSourceLab | DSLogic U2Pro16     | 16       | 2.0       |
| DreamSourceLab | DSLogic U3Pro16     | 16       | 3.0       |
| DreamSourceLab | DSLogic U3Pro32     | 32       | 3.0       |
| ALIENTEK       | ATK-Logic DL16      | 16       | 2.0       |
| ALIENTEK       | ATK-Logic DL16 Plus | 16       | 2.0       |
| PXLogic        | PX-Logic 32         | 32       | 3.0       |
| PXLogic        | PX-Logic 16 Pro     | 16       | 3.0       |
| PXLogic        | PX-Logic 16 Plus    | 16       | 3.0       |
| PXLogic        | PX-Logic 16 Base    | 16       | 3.0       |
| Sipeed         | SLogic Combo 8      | 8        | 2.0       |
| Sipeed         | SLogic16U3          | 16       | 3.0       |
| Sipeed         | SLogic32U3          | 32       | 3.2 Gen 2 |
| Various        | Saleae Logic clone  | 8        | 2.0       |
| —              | Demo device         | 16       | built in  |

HSync talks to each device the way its maker's app does, byte for byte: to DSLogic devices like DSView, to ATK-Logic devices like ALIENTEK's ATK-Logic app and to PX-Logic devices like PXView. It has been tested on a DSLogic U2Pro16; if you use another model, please [let us know how it went](https://github.com/HalfSweet/HSync/issues/new). DSCope oscilloscopes, DSView's oscilloscope and data acquisition modes, the PWM outputs of ATK-Logic devices, and the trigger and PWM outputs of PX-Logic devices aren't supported yet. To update the firmware of an ATK-Logic device, use ALIENTEK's ATK-Logic app. When HSync opens a PX-Logic device that runs another firmware version, it first writes the firmware of PXView 1.6.5 into the device, as PXView does with its own.

The SLogic16U3 and SLogic32U3 follow [Sipeed's official driver](https://github.com/sipeed/libsigrok/tree/slogic-dev/src/hardware/sipeed-slogic-analyzer), ported to Rust and nusb. They capture in Stream mode, with simple software triggers, Loop capture and a 0–6 V threshold, and sample faster the fewer high channels are in use. Over USB 3.0 the SLogic16U3 reaches 200 MHz across 16 channels, 400 MHz on D0–D7 and 800 MHz on D0–D3. On a 10 Gbps USB port the SLogic32U3 reaches 200 MHz across 32 channels, 400 MHz on D0–D15, 800 MHz on D0–D7 and 1400 MHz on D0–D3; on a 5 Gbps port, 100, 200, 400 and 800 MHz. HSync uses the firmware installed on the analyzer and doesn't flash it; the SLogic32U3 needs firmware S/N 202610150528 or newer ([how to update it](https://wiki.sipeed.com/hardware/en/logic_analyzer/slogic32u3/Hardware_Specification.html#Firmware-Update)). With the SLogic32U3's optional ADC module, each group of eight inputs (D0–D7 … D24–D31) can be read as an 8-bit analog channel of ±15 V, drawn as a waveform beside the logic channels. Bootloader mode is not supported. See the [connection and capture notes](docs/user-guide.md#sipeed-slogic).

The **SLogic Combo 8** also uses its installed firmware and supports Stream captures, simple software triggers and Loop. Switch it to logic-analyzer mode (blue indicator) before connecting; both `359f:0300` and newer `359f:3000` firmware are recognized. Its threshold is fixed. The official driver offers up to 160 MHz on D0–D1, 80 MHz on D0–D3 and 40 MHz on D0–D7; HSync follows that rate table, including the 160 MHz mode beyond the original 80 MHz product specification. Combo 8 support is covered by reference command traces and simulated captures; real-device validation remains pending. Its debugger and UART modes are not supported.

The **8-channel Saleae Logic clones** (Cypress FX2, USB ID `0925:3881`) run sigrok's open-source [fx2lafw](https://sigrok.org/wiki/Fx2lafw) firmware, which HSync loads into the analyzer's RAM each time it is plugged in. HSync never writes to the analyzer's EEPROM, so unplugging it brings back what it had. HSync ships fx2lafw 0.1.7 unchanged; the firmware is GPL-2.0-or-later, and HSync distributes it under GPLv3, with directions to its source ([details](src-tauri/resources/firmware/README.md#fx2lafw)). HSync captures D0–D7 in Stream mode at 20 kHz to 24 MHz, with simple software triggers; the clones label their inputs 1–8, which are D0–D7. When USB can't keep up, the capture stops with an error rather than leaving a gap. An original Saleae Logic has the same USB ID and should work the same way, but it hasn't been tested, nor have Windows and macOS; a clone has been tested on Linux.

## Questions

**Do I need my logic analyzer's own app?**
No. HSync brings its own firmware and decoders. You can keep DSView or another maker's app installed alongside it, and HSync opens DSView's captures and sessions.

**Can I take a capture to other tools?**
Yes: export it as a DSView capture for DSView, as a sigrok session for PulseView, as VCD or FST for GTKWave, Surfer and other waveform viewers, or as CSV for spreadsheets and scripts. The other way round, **Open file…** imports the VCD, FST and GHW waveforms those tools and FPGA logic analyzers write.

**Where are the logs?**
Open **Settings**, and under **Diagnostics** click **Show in folder**. Attach the latest log when you [report a problem](https://github.com/HalfSweet/HSync/issues/new).

## Building from source

You need:

- [Node.js](https://nodejs.org/) 22.12 or later and [pnpm](https://pnpm.io/) 12
- [Rust](https://rustup.rs/) (stable)
- [Tauri's system dependencies](https://tauri.app/start/prerequisites/) for your platform

Decoder TypeScript sources are tracked; generated IR and Rust are disposable local output. Run `pnpm dsl:generate` before direct workspace Cargo commands. `pnpm tauri dev`, `pnpm tauri build` and `pnpm bundle` generate automatically; `pnpm test` prepares only IR. See the [DSL workflow](uiharu/docs/dsl.md) for setup and checks.
