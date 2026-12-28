# Device firmware

Firmware images and FPGA bitstreams that HSync loads into the devices it drives, copied
unchanged from the projects that publish them.

## DSLogic

FX2 firmware images (`*.fw`) and FPGA bitstreams (`DSLogic*.bin`) for DreamSourceLab DSLogic
logic analyzers, copied from DSView's `DSView/res` directory. DreamSourceLab publishes them
under the MIT license in `LICENSE`; they are not covered by HSync's GPL.

The file names are the ones `crates/hsync-dslogic/src/profiles.rs` refers to. Only the
original DSLogic and the DSLogic Pro receive FX2 firmware from the host; every other model
boots its own and only needs its bitstream.

## PXLogic

The MCU firmware (`SCI_LOGIC.bin`) and FPGA bitstreams (`hspi_ddr_RST.bin`, `hspi_ddr.bin`)
for PXLogic logic analyzers, copied from the `PXView/res` directory of PXView 1.6.5 (commit
`ce89195`). PXView ships them in its GPL-3.0-or-later repository without a separate license.

The file names are the ones `crates/hsync-pxlogic/src/profiles.rs` refers to. Every opening
loads both bitstreams into the FPGA; a device running another MCU firmware version first has
`SCI_LOGIC.bin` written into its flash and restarts.

## fx2lafw

`fx2lafw-saleae-logic.fw` is sigrok's open-source [fx2lafw](https://sigrok.org/wiki/Fx2lafw)
firmware for Cypress FX2 analyzers with the Saleae Logic's USB ID (`0925:3881`), which HSync
loads into the analyzer's RAM. It is copied unchanged from the fx2lafw 0.1.7 binary release,
`sigrok-firmware-fx2lafw-bin-0.1.7.tar.gz` (sha256
`c876fd075549e7783a6d5bfc8d99a695cfc583ddbcea0217d8e3f9351d1723af`), and its own sha256 is
`dbb9fc37e9cceaa1034f6f68d99d752e0570f449b3a6c1b7dec45df28e614863`.

The firmware is free software, licensed under the GNU General Public License, version 2 or
later (`fx2lafw-COPYING`), and includes fx2lib, licensed under the GNU Lesser General Public
License, version 2.1 or later (`fx2lafw-COPYING.LESSER`). Both texts are copied unchanged from
the release. They cover this file alone: it is not covered by HSync's licenses, and HSync only
sends it to the device and doesn't link with it.

HSync distributes this file under the GNU General Public License, version 3, as the "or
later" of its license allows; that version's text is `fx2lafw-COPYING.GPL3`, unchanged from
<https://www.gnu.org/licenses/gpl-3.0.txt>. As section 6(d) of that version provides, its
complete corresponding source is offered from sigrok's server:
`sigrok-firmware-fx2lafw-0.1.7.tar.gz` (sha256
`a3f440d6a852a46e2c5d199fc1c8e4dacd006bc04e0d5576298ee55d056ace3b`), at
<https://sigrok.org/download/source/sigrok-firmware-fx2lafw/sigrok-firmware-fx2lafw-0.1.7.tar.gz>.
It includes fx2lib's source and both license texts.

The file name is the one `crates/hsync-fx2lafw/src/protocol.rs` refers to.
