#!/usr/bin/env bash
# Builds the launcher for Linux -> dist/crosscom-launcher-linux-x86_64: the client DLLs first
# (32-bit Windows, as the game, which runs under Wine), and the Linux server (Host runs it), then
# the launcher (launcher-slint) with them built in. The server goes to dist/ on its own too.
# Everything in the build image (IMAGE, default fes-build:local, Debian 12: the launcher runs on
# glibc 2.36 and newer); TARGET is where the build volume's outputs go inside it (default
# /target). The build gets the source read-only, without .git, and the files are copied out
# afterwards (scripts/build-container.sh).
#
#   scripts/build-launcher-linux.sh
set -euo pipefail
cd "$(dirname "$0")/.."
. scripts/build-container.sh
image=${IMAGE:-fes-build:local}
target=${TARGET:-/target}
docker run --rm "${CONFINED[@]}" "${SOURCE_MOUNTS[@]}" -w /src -v fe-cargo-registry:/usr/local/cargo/registry \
  -v fe-xwin-cache:/root/.cache/cargo-xwin -v ccb-target:/target \
  -e XWIN_ACCEPT_LICENSE=1 -e XWIN_ARCH=x86,x86_64 -e T="$target" "$image" sh -euc '
  # The client DLLs the launcher carries: the same as Windows'"'"', for the game under Wine.
  CARGO_TARGET_DIR=$T/win cargo xwin build -q --release -p crosscom-orbit -p crosscom-uplay --target i686-pc-windows-msvc
  mkdir -p $T/client
  cp $T/win/i686-pc-windows-msvc/release/ubiorbitapi_r2_loader.dll $T/win/i686-pc-windows-msvc/release/uplay_r1_loader.dll $T/client/
  # The server, for Host.
  CARGO_TARGET_DIR=$T/linux cargo build -q --release -p crosscom-server
  mkdir -p $T/server-linux
  cp $T/linux/release/crosscom-server $T/server-linux/

  # The launcher, with them built in.
  cd launcher-slint
  CARGO_TARGET_DIR=$T/launcher-slint-linux CROSSCOM_CLIENT_DIR=$T/client CROSSCOM_SERVER_DIR=$T/server-linux \
    cargo build -q --release --features embed-dlls,embed-server
  cp $T/launcher-slint-linux/release/crosscom-launcher $T/crosscom-launcher-linux-x86_64
  cp $T/server-linux/crosscom-server $T/crosscom-server-linux-x86_64
'
copy_out "$image" "$target/crosscom-launcher-linux-x86_64" dist
copy_out "$image" "$target/crosscom-server-linux-x86_64" dist
ls -la dist/crosscom-launcher-linux-x86_64 dist/crosscom-server-linux-x86_64
