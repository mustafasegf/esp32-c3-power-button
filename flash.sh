#!/usr/bin/env bash
set -euo pipefail

# Flash script for ESP32-C3 Super Mini
# Works on macOS and Linux

# Auto-detect the serial port
detect_port() {
	# macOS: USB JTAG/serial (built-in on ESP32-C3)
	for p in /dev/cu.usbmodem* /dev/cu.usbserial* /dev/cu.wchusbserial* /dev/cu.SLAB_USBtoUART*; do
		[ -e "$p" ] && echo "$p" && return
	done
	# Linux
	for p in /dev/ttyUSB* /dev/ttyACM*; do
		[ -e "$p" ] && echo "$p" && return
	done
	echo ""
}

PORT="${1:-$(detect_port)}"

if [ -z "$PORT" ]; then
	echo "ERROR: No ESP32 serial port detected."
	echo "Make sure the device is plugged in."
	echo "Usage: $0 [/dev/cu.usbmodemXXXX]"
	exit 1
fi

echo "==> Detected port: $PORT"
echo "==> Building release..."
cargo build --release

BINARY="target/riscv32imc-unknown-none-elf/release/esp32-c3-power-button"

echo "==> Flashing to $PORT..."
espflash flash --monitor --port "$PORT" "$BINARY"
