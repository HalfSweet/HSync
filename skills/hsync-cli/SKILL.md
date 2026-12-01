---
name: hsync-cli
description: Use HSync's standalone CLI (`hsync-cli`) to discover logic analyzers, capture digital/analog signals, triage wiring and timing, and decode protocols with token-efficient progressive disclosure.
---

# Using `hsync-cli` for Logic Analyzer Capture and Protocol Debugging

Follow a **progressive-disclosure workflow** (L0 -> L1 -> L2 -> L3) so you pinpoint wiring, timing, and protocol bugs accurately without overflowing your context window.

Always pass `--json` when parsing fields programmatically; `hsync-cli` returns structured JSON on stdout and structured errors (`{ "error": { "code", "message", "retryable", "hint" } }`) on stderr.

## 1. Environment & Device Discovery

1. Run `hsync-cli doctor --json` first if you have not verified hardware/firmware setup in this session.
2. Run `hsync-cli devices --json`, then `hsync-cli devices info <id> --json` to inspect:
   - `rateTiers`: higher sample rates require enabling fewer channels (often D0..D3 or D0..D7).
   - `options`: allowed sample rates, modes (`buffer` vs `stream`), threshold voltage (`vth` / `threshold`).
   - `trigger`: whether advanced triggers are supported and maximum pre-trigger percentage.
3. If no physical analyzer is attached, dry-run or test your pipeline using `--demo` (`virtual-demo`).

## 2. Capturing Safely and Deterministically

- **Sampling rate rule of thumb**: choose `--rate` at least **4x-10x** the bus clock or baud rate (e.g. >= 1-2 MHz for 115200 UART, >= 4 MHz for 400 kHz I2C, >= 25-50 MHz for 5-10 MHz SPI).
- **Check memory before big captures**: pass `--dry-run --json` first when unsure. `--max-memory` defaults to `512M` to protect host RAM.
- **Arm-then-Act for DUT stimulation**: when triggering on firmware boot, reset, or a test command, use `--exec "<cmd>"` so `hsync-cli` arms the analyzer trigger first and launches your stimulus once `LivePhase::Waiting` is active:
  ```sh
  hsync-cli capture --channels 0-3 --name 0=CLK --name 1=CS --name 2=MOSI --name 3=MISO \
    --rate 25MHz --duration 100ms --trigger CS=F --trigger-timeout 5s \
    --exec "python trigger_dut.py" -o /tmp/cap.hsync --json
  ```
  A stimulus still running when the capture ends gets `--exec-grace` (default `10s`) before it is killed; raise it for slow flashing or reset scripts.
- **Always save `.hsync` (`-o`)** so you can run multiple analysis queries against the saved capture without re-capturing, and so a human engineer can open the exact same capture (with channel names and attached decoders) in the HSync desktop app.
- **Handling exit code 3 (`cli.triggerTimeout`)**: do not blindly retry in a loop. Re-run with `--fallback-instant` to inspect whether lines are stuck high/low, wrong polarity, or floating.

## 3. Progressive Analysis (L0 -> L1 -> L2 -> L3)

Never dump raw CSV or unbounded NDJSON into context. Work top-down:

### L0: Signal Triage (`inspect`)

Run `hsync-cli inspect /tmp/cap.hsync --json` first:

- Confirm expected channels are `active` (not `constantLow` / `constantHigh`).
- Check `estimatedFrequencyHz`, `suggestedBaud`, and `bursts` to find _when_ bus activity actually happens.

### L1: Decode Overview (`catalog` + `decode --view summary`)

- Discover protocol names, options and stackable device layers with:
  ```sh
  hsync-cli catalog --search <keyword> --json
  hsync-cli catalog show <protocol> --json
  ```
- Run a summary decode first to see event counts, error counts, and the first error timestamps:
  ```sh
  hsync-cli decode /tmp/cap.hsync \
    --decoder 'spi(clk=CLK,cs=CS,mosi=MOSI,miso=MISO,mode=0) | spi-nor' \
    --view summary --json
  ```

### L2: Compact Transcript & Filtered Queries (`decode`)

- Inspect protocol traffic concisely with `--view transcript --limit 50` (folds I2C/SPI/UART/CAN events into compact transactions).
- Zoom into anomalies with `--errors-only`, `--from` / `--to` (supports `12.5ms`, `t-100us`, `t+500us`, `@sample`), `--kind`, `--where 'address=0x50'`, or `--search '0x4F 0x32'`.
- Only use `--view rows` (with `--offset` / `--limit`) when you need every field of specific rows.

### L3: Raw Timing & Phase Debugging (`wave`, `transitions`, `measure`)

When decoding shows framing errors, NACKs, wrong CPOL/CPHA, or glitches, inspect the raw edges around the failure timestamp:

- Visual phase check: `hsync-cli wave /tmp/cap.hsync --channels 0-3 --from t-20us --to t+100us --width 80`
- Exact edge table: `hsync-cli transitions /tmp/cap.hsync --channels 0-3 --from t-20us --to t+100us --limit 60 --json`
- Glitch scan: `hsync-cli measure /tmp/cap.hsync --glitches D0 --max-width 200ns --json`
- Pulse width and period: `hsync-cli measure /tmp/cap.hsync --pulse CLK@t+10us --json`; when the result says `truncated`, the capture cut the pulse off, so do not read its width (or a missing period) as the signal's.
- Setup/hold or latency: `hsync-cli measure /tmp/cap.hsync --delta CS:fall..CLK:rise --json`

## 4. Closed-Loop Verification (`diff`, `assert` & Live Protocol Stop)

When iterating on firmware fixes or running hardware-in-the-loop regression checks:

- **Live protocol-event early stop**: when hunting intermittent bus faults (e.g. a sporadic I2C NACK, UART framing error, or specific command frame), stream continuously and stop automatically right after the event occurs:
  ```sh
  hsync-cli capture --channels 0-1 --rate 4MHz --decoder 'i2c(scl=0,sda=1)' \
    --stop-on-error --post-trigger 5ms --timeout 30s -o /tmp/fault.hsync --json
  ```
  `--stop-after-events N` with `--stop-on-event`/`--stop-where` stops at the Nth match (e.g. the third NACK). A decoder that cannot run, or a `--stop-stream` naming nothing, fails at once with its own error instead of a trigger timeout; check `endReason` (`protocolTrigger` only when the match stopped the capture) and `protocolTrigger.evictedFromBuffer`.
- **Before/after diff**: compare a baseline capture against a post-fix capture across signal metrics and decoded transcripts to pinpoint the exact first divergence:
  ```sh
  hsync-cli diff /tmp/before.hsync /tmp/after.hsync --json
  ```
- **Declarative pass/fail assertions**: encode expected signal frequencies, glitch bounds, timing deltas, and protocol invariants (exits `0` on pass, `4` on assertion failure with structured evidence):
  ```sh
  hsync-cli assert /tmp/after.hsync \
    --active SCL --freq SCL=95kHz..105kHz --no-errors \
    --expect-event 'i2c:address 0x62' --json
  ```
  In `--rules` files and MCP `capture_assert`, every field is camelCase (`minHz`, `maxHz`, `maxWidth`) and `channelActivity.expected` is one of `active`, `constantHigh`, `constantLow`, `empty`. A `diff` stream can be `identical` and `truncated` at once: long streams are compared on their first transcript lines.

## 5. Custom Protocols (`--ir`)

If the DUT uses a proprietary protocol, compile a `uiharu` TypeScript DSL decoder to IR JSON and pass `--ir <module.json>` to `catalog`, `capture`, `decode`, `diff`, or `assert` (and `--save` in `decode` to embed the custom module inside the `.hsync` file).

## 6. Stateful MCP Mode (`hsync-cli mcp`)

When connected via MCP (`hsync-cli mcp`), prefer the stateful workflow:

- Call `device_open` once at the start of debugging so firmware/bitstreams stay resident across captures, and `device_close` when finished to release the USB interface.
- For complex DUT stimulation (flashing firmware, resetting via OpenOCD, sending serial commands), use two-phase `capture_arm` → stimulate DUT → `capture_collect` instead of stuffing everything into a shell command.
- Keep captures in memory (`captureId`) while running `capture_inspect`, `decode_set`, `decode_summary`, `decode_query`, `capture_wave`, `capture_measure`, `capture_diff`, and `capture_assert`; call `capture_save` to persist `.hsync` artifacts for human review and `capture_close` to free RAM when done. `maxMemory` counts every capture the session holds, so close the ones you no longer need.
- Pass arguments with the types the tool schema declares (sizes, rates and durations are strings such as `"4096"`, `"1MHz"`, `"10ms"`); unknown or mistyped parameters are rejected.
- `capture_collect` counts `triggerTimeout` and `timeout` from the collect call, so stimulate the DUT for as long as needed after `capture_arm`. If saving to `outPath` fails, the capture stays in memory under the `captureId` the error names.
