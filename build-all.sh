#!/usr/bin/env bash
# Builds Qrk for Windows (here) and macOS ARM (on the Mac, over SSH) at the same time.
# The Mac build stays on the Mac: ~/qrk/target/release/qrk
set -euo pipefail
cd "$(dirname "$0")"
MAC="${QRK_MAC:-Javi@192.168.1.26}"

cargo build --release > target/build-win.log 2>&1 &
WIN=$!

# Ship the sources (not target/) and build there; Rust must be installed on the Mac
( tar --exclude=./target --exclude=./.claude -czf - . \
  | ssh "$MAC" 'mkdir -p ~/qrk && tar -xzf - -C ~/qrk && cd ~/qrk && ~/.cargo/bin/cargo build --release' ) > target/build-mac.log 2>&1 &
MACPID=$!

ok=0
wait $WIN && echo "Windows OK: target/release/qrk.exe" || { echo "Windows FALLÓ (target/build-win.log)"; ok=1; }
wait $MACPID && echo "macOS OK: $MAC:~/qrk/target/release/qrk" || { echo "macOS FALLÓ (target/build-mac.log)"; ok=1; }
exit $ok
