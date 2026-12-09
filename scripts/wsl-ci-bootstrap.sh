#!/usr/bin/env bash
# AutoRunners: turn a fresh Ubuntu 24.04 WSL distro into a confined CI distro like `td-ci`:
# a `gh-runner` user, no Windows drive mounts or interop (a job cannot see or run anything on the host), the
# packages the pools' workflows expect, and the sudo rule for the apt installs they do. Idempotent; run as root.
# Afterwards run the daemon's `provision` operation for each pool (rust, sccache, runner package).
# Usage: wsl-ci-bootstrap.sh [runner-user]
set -euo pipefail
U=${1:-gh-runner}
export DEBIAN_FRONTEND=noninteractive
id "$U" >/dev/null 2>&1 || useradd -m -s /bin/bash -u 1000 "$U" 2>/dev/null || useradd -m -s /bin/bash "$U"
PKGS="build-essential pkg-config libssl-dev curl wget git jq ca-certificates xz-utils unzip zip zstd util-linux sudo \
 clang cmake lld protobuf-compiler python3 python3-pip python3-venv gh openssh-client xvfb xauth \
 libgtk-3-dev libappindicator3-dev libglib2.0-dev libasound2-dev libpulse-dev libxdo-dev libv4l-dev \
 libegl1 libgl1 libfontconfig1 libdbus-1-3 libxkbcommon0 libxkbcommon-x11-0 libxcb-cursor0 libxcb-icccm4 \
 libxcb-image0 libxcb-keysyms1 libxcb-randr0 libxcb-render-util0 libxcb-shape0 libxcb-xinerama0"
apt-get update -q
apt-get install -y -q $PKGS
cat > /etc/sudoers.d/$U <<SUDO
$U ALL=(root) NOPASSWD: /usr/bin/apt-get update, /usr/bin/apt-get install -y libgtk-3-dev libappindicator3-dev libglib2.0-dev libasound2-dev libpulse-dev libxdo-dev libv4l-dev
SUDO
chmod 0440 /etc/sudoers.d/$U; visudo -cf /etc/sudoers.d/$U >/dev/null
# Confinement + systemd + default user. Takes effect when the distro next starts.
cat > /etc/wsl.conf <<CONF
[boot]
systemd=true

[automount]
enabled=false
mountFsTab=false

[interop]
enabled=false
appendWindowsPath=false

[user]
default=$U
CONF
echo "[bootstrap] OK: stop and start the distro (wsl --terminate <distro>) for wsl.conf to apply"
