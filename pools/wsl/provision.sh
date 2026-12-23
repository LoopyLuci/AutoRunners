#!/usr/bin/env bash
# AutoRunners: idempotent provisioning of a WSL distro for Linux runner slots. Run as root inside the distro.
# Usage: provision.sh <runner-user> <runner-version>
set -euo pipefail
U=${1:-gh-runner}; RV=${2:-2.338.2}; SCV=0.21.0
# Jobs run as this user and can write, replace or symlink anything under its home. Root does not create, write, copy,
# download or re-own anything there: that work runs as the user, in the `sudo -u` blocks.
log(){ echo "[provision] $*"; }
export DEBIAN_FRONTEND=noninteractive
PKGS="build-essential pkg-config libssl-dev curl git jq ca-certificates xz-utils util-linux time unzip zstd \
 libgtk-3-dev libappindicator3-dev libglib2.0-dev libasound2-dev libpulse-dev libxdo-dev libv4l-dev python3 python3-venv"
missing=""
for p in $PKGS; do dpkg-query -W -f='${Status}' "$p" 2>/dev/null | grep -q "ok installed" || missing="$missing $p"; done
if [ -n "$(echo $missing)" ]; then log "apt install:$missing"; apt-get update -q; apt-get install -y -q $missing; fi
# sccache (pinned, checksum-verified)
if ! /usr/local/bin/sccache --version 2>/dev/null | grep -q "$SCV"; then
  t=$(mktemp -d); cd "$t"; f=sccache-v$SCV-x86_64-unknown-linux-musl.tar.gz
  curl -fsSLO https://github.com/mozilla/sccache/releases/download/v$SCV/$f
  curl -fsSLO https://github.com/mozilla/sccache/releases/download/v$SCV/$f.sha256
  echo "$(cat $f.sha256 | cut -c1-64)  $f" | sha256sum -c -
  tar xzf $f; install -m 0755 sccache-v$SCV-x86_64-unknown-linux-musl/sccache /usr/local/bin/sccache; cd /; rm -rf "$t"
  log "sccache $SCV installed"
fi
# rustup + toolchains for the runner user
if ! sudo -u "$U" -H bash -c 'test -x ~/.cargo/bin/rustup'; then
  log "installing rustup for $U"
  sudo -u "$U" -H bash -c 'curl --proto =https --tlsv1.2 -fsSL https://sh.rustup.rs | sh -s -- -y --no-modify-path --default-toolchain stable --profile minimal -c rustfmt -c clippy'
fi
sudo -u "$U" -H bash -c '~/.cargo/bin/rustup toolchain install stable --profile minimal -c rustfmt -c clippy --no-self-update >/dev/null && ~/.cargo/bin/rustup toolchain install nightly --profile minimal --no-self-update >/dev/null && ~/.cargo/bin/rustup default stable >/dev/null'
# Tools the workflows `cargo install` on every run: preinstall so those steps are no-ops.
for t in cargo-audit cargo-fuzz; do
  sudo -u "$U" -H bash -c 'test -x ~/.cargo/bin/$1 || ~/.cargo/bin/cargo install $1 --locked -q' provision "$t"
done
# runner package and cache directory
sudo -u "$U" -H bash -c 'set -e
  mkdir -p ~/ar/pkg ~/ar/sccache
  P=~/ar/pkg/actions-runner-linux-x64-$1.tar.gz
  if [ ! -s "$P" ]; then
    if [ -s ~/runner-pkg/actions-runner-$1.tar.gz ]; then cp ~/runner-pkg/actions-runner-$1.tar.gz "$P"
    else curl -fsSL -o "$P" https://github.com/actions/runner/releases/download/v$1/actions-runner-linux-x64-$1.tar.gz; fi
  fi' provision "$RV"
# Several runner slots share this distro, and workflows run `sudo apt-get update/install` concurrently:
# serialize apt through one lock (and let apt itself wait for its locks) so jobs never fail on "Could not get lock".
cat > /etc/apt/apt.conf.d/90autorunners-lock <<'APT'
DPkg::Lock::Timeout "900";
APT
cat > /usr/local/sbin/apt-get <<'WRAP'
#!/bin/sh
# AutoRunners: serialize apt across runner slots sharing this distro.
exec /usr/bin/flock -w 1800 /run/autorunners-apt.lock /usr/bin/apt-get "$@"
WRAP
chmod 755 /usr/local/sbin/apt-get
# sudo resolves `apt-get` through secure_path (/usr/local/sbin first), so mirror the existing NOPASSWD apt rule
# for the wrapper path: same commands, same privilege.
if [ -f /etc/sudoers.d/gh-runner ]; then
  # A fresh file from mktemp: a job could plant a fixed name in /tmp, or rewrite it between the check and the install.
  t=$(mktemp)
  sed -n 's#^\(gh-runner .*NOPASSWD: \)\(.*\)$#\1\2#p' /etc/sudoers.d/gh-runner | sed 's#/usr/bin/apt-get#/usr/local/sbin/apt-get#g' > "$t"
  if [ -s "$t" ] && visudo -cf "$t" >/dev/null; then install -m 0440 "$t" /etc/sudoers.d/autorunners-apt; fi
  rm -f "$t"
fi
log "OK"
