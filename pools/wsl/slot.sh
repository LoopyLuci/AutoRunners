#!/usr/bin/env bash
# AutoRunners Linux slot helper. Installed to /opt/autorunners/slot.sh and run as root by the supervisor via wsl.exe.
#   slot.sh prepare <user> <slotdir> <runner-tgz>      (reads the slot .env on stdin)
#   slot.sh health  <user> <slotdir> <threads> <full:0|1> <sccache:0|1> <min_free_gb>
#   slot.sh config  <user> <slotdir> <url> <name> <labels> <nodefault:0|1>   (reads the registration token on stdin)
#   slot.sh run     <unit> <user> <slotdir> <cpus> <mem_mb> <swap_mb> [command args...]   (default command: ./run.sh)
#   (prepare takes "-" instead of <runner-tgz> for DevPlat slots, which have no GitHub runner package)
#   (<cpus> "cg:<list>" pins through the scope's cpuset (AllowedCPUs) so `cpus` can change it live; a plain list
#    pins with taskset for good. Without cpuset support "cg:" falls back to taskset.)
#   slot.sh cpus    <unit> <cpus>       live re-pin of a running scope started with "cg:" (prints cpus=<effective>)
#   slot.sh stop    <unit>
#   slot.sh stats   <unit...>           -> "<unit> <memory.current bytes> <cpu usage_usec> <active>"
#   slot.sh sccache-stats <user> <sccache_dir> <port>
set -uo pipefail
cmd=${1:-}; shift || true
as() { local u=$1; shift; runuser -u "$u" -- "$@"; }
case "$cmd" in
prepare)
  U=$1 D=$2 PKG=$3
  mkdir -p "$D"; chown "$U:$U" "$D"
  if [ "$PKG" != "-" ] && [ ! -x "$D/run.sh" ]; then as "$U" tar xzf "$PKG" -C "$D" || { echo "extract failed"; exit 2; }; fi
  # Ephemeral slot: nothing from a previous job survives.
  rm -rf "$D/_work" "$D/_tmp" "$D/.runner" "$D/.credentials" "$D/.credentials_rsaparams" "$D/.runner_migrated" "$D/.credentials_migrated"
  find "$D/_diag" -type f -mtime +3 -delete 2>/dev/null || true
  as "$U" mkdir -p "$D/_work" "$D/_tmp"
  cat > "$D/.env"; chown "$U:$U" "$D/.env"; tr -d '\r' < "$D/.env" > "$D/.env.n" && mv "$D/.env.n" "$D/.env"; chown "$U:$U" "$D/.env"
  # The runner also prepends .path to PATH for jobs.
  grep '^PATH=' "$D/.env" | cut -d= -f2- > "$D/.path"; chown "$U:$U" "$D/.path"
  echo prepared ;;
health)
  U=$1 D=$2 N=$3 FULL=$4 SC=$5 MINFREE=$6
  H=$(getent passwd "$U" | cut -d: -f6)
  r() { printf '%s\t%s\t%s\n' "$1" "$2" "$3"; }
  set -a; . "$D/.env"; set +a
  export HOME=$H
  # 1. bash: the runner resolves `bash` from PATH. It must be a real GNU bash that runs a script by absolute path.
  B=$(PATH=$PATH command -v bash); T="$D/_work/_temp/ar-health-$$.sh"; as "$U" mkdir -p "$D/_work/_temp"
  printf 'echo ar-bash-ok:$BASH_VERSION:$(pwd)\n' > "$T"; chown "$U:$U" "$T"
  out=$(cd "$D/_work" && as "$U" env PATH="$PATH" "$B" --noprofile --norc -e -o pipefail "$T" 2>&1); rm -f "$T"
  case "$out" in ar-bash-ok:*) r ok bash "$B $out";; *) r fail bash "$B: $out";; esac
  # 2. work dir writable + free space
  if as "$U" touch "$D/_work/.ar-w" && as "$U" rm -f "$D/_work/.ar-w"; then r ok workdir "$D/_work writable"; else r fail workdir "$D/_work not writable"; fi
  free=$(df -BG --output=avail "$D" | tail -1 | tr -dc 0-9); [ "${free:-0}" -ge "$MINFREE" ] && r ok disk "${free}G free" || r fail disk "${free}G free < ${MINFREE}G"
  # 3. toolchains the workflows use
  for t in git gcc cc pkg-config curl tar python3 taskset; do p=$(command -v $t) && r ok "tool:$t" "$p" || r fail "tool:$t" "missing"; done
  v=$(as "$U" env PATH="$PATH" HOME=$H rustup --version 2>/dev/null | head -1) && r ok rustup "$v" || r fail rustup "rustup not runnable"
  for tc in stable nightly; do v=$(as "$U" env PATH="$PATH" HOME=$H rustc +$tc -V 2>&1) && r ok "rust:$tc" "$v" || r fail "rust:$tc" "$v"; done
  for t in cargo-audit cargo-fuzz; do [ -x "$H/.cargo/bin/$t" ] && r ok "tool:$t" preinstalled || r warn "tool:$t" "not preinstalled (job will build it)"; done
  sudo -n -l -U "$U" /usr/bin/apt-get update >/dev/null 2>&1 && r ok sudo-apt "passwordless apt-get allowed" || r fail sudo-apt "gh-runner cannot sudo apt-get"
  pkg-config --exists gtk+-3.0 && r ok gtk-dev "gtk+-3.0 headers present" || r warn gtk-dev "gtk headers missing (jobs install them)"
  [ "$(nproc)" -ge "$N" ] && r ok cpus "VM has $(nproc) vCPUs" || r fail cpus "VM has $(nproc) < $N"
  # 4. sccache: the wrapper must be an absolute, runnable path with a server started from a directory that is never deleted.
  if [ "$SC" = 1 ]; then
    if [ -x "${RUSTC_WRAPPER:-/nonexistent}" ]; then r ok sccache-bin "$($RUSTC_WRAPPER --version)"; else r fail sccache-bin "RUSTC_WRAPPER=${RUSTC_WRAPPER:-unset} not executable"; fi
    as "$U" mkdir -p "$SCCACHE_DIR" && r ok sccache-dir "$SCCACHE_DIR (port $SCCACHE_SERVER_PORT, server starts inside the slot scope)" || r fail sccache-dir "cannot create $SCCACHE_DIR"
  else
    [ -z "${RUSTC_WRAPPER:-}" ] && r ok sccache-off "no wrapper set" || r fail sccache-off "RUSTC_WRAPPER set but sccache disabled"
  fi
  # 5. full check: a real cargo build through the exact slot environment (rustc + linker + wrapper end to end)
  if [ "$FULL" = 1 ]; then
    P="$D/_work/_temp/ar-probe"; rm -rf "$P"; as "$U" mkdir -p "$P/src"
    printf '[package]\nname="ar_probe"\nversion="0.1.0"\nedition="2021"\n[dependencies]\n' > "$P/Cargo.toml"
    printf 'fn main(){println!("ar-probe-ok");}\n' > "$P/src/main.rs"; chown -R "$U:$U" "$P"
    o=$(cd "$P" && as "$U" env PATH="$PATH" HOME=$H CARGO_BUILD_JOBS="$N" RUSTC_WRAPPER="${RUSTC_WRAPPER:-}" SCCACHE_DIR="${SCCACHE_DIR:-}" SCCACHE_SERVER_PORT="${SCCACHE_SERVER_PORT:-}" SCCACHE_IGNORE_SERVER_IO_ERROR=0 cargo run -q 2>&1)
    [ "$o" = ar-probe-ok ] && r ok cargo-build "probe crate built and ran" || r fail cargo-build "$(echo "$o" | tail -3 | tr '\n' ' ')"
    rm -rf "$P"
    # The probe started a cache server outside the slot scope: stop it; the slot starts its own inside its limits.
    [ "$SC" = 1 ] && (cd "$SCCACHE_DIR" && as "$U" env SCCACHE_SERVER_PORT="$SCCACHE_SERVER_PORT" "$RUSTC_WRAPPER" --stop-server >/dev/null 2>&1)
  fi ;;
config)
  U=$1 D=$2 URL=$3 NAME=$4 LABELS=$5 NODEF=$6; read -r TOKEN
  extra=(); [ "$NODEF" = 1 ] && extra+=(--no-default-labels)
  cd "$D" && as "$U" env ACTIONS_RUNNER_INPUT_TOKEN="$TOKEN" ./config.sh --unattended --ephemeral --replace --disableupdate \
    --url "$URL" --name "$NAME" --labels "$LABELS" --work _work "${extra[@]}" 2>&1 | grep -v -i token
  [ -f "$D/.runner" ] && { echo "agentId=$(grep -o '"agentId": *[0-9]*' "$D/.runner" | tr -dc 0-9)"; exit 0; } || exit 3 ;;
run)
  UNIT=$1 U=$2 D=$3 CPUS=$4 MEM=$5 SWAP=$6; shift 6
  systemctl stop "$UNIT.scope" >/dev/null 2>&1 || true
  # "cg:<list>" pins through the scope's cpuset so `slot.sh cpus` can move it live; a plain list (or a host without
  # the cpuset controller) pins with taskset for good.
  pin=(taskset -c "${CPUS#cg:}"); cgp=()
  if [ "${CPUS#cg:}" != "$CPUS" ] && grep -qw cpuset /sys/fs/cgroup/cgroup.controllers 2>/dev/null; then
    pin=(); cgp=(-p "AllowedCPUs=${CPUS#cg:}")
  fi
  cd "$D" && exec systemd-run --scope --quiet --collect --unit="$UNIT" -p MemoryMax="${MEM}M" -p MemorySwapMax="${SWAP}M" -p CPUWeight=60 "${cgp[@]}" \
    runuser -u "$U" -- "${pin[@]}" bash -c 'set -a; . ./.env; set +a
      # Per-slot cache server, started inside the scope so CPU and memory limits apply to its compiles; cwd is a dir that is never deleted.
      if [ -n "${RUSTC_WRAPPER:-}" ]; then (cd "$SCCACHE_DIR" && "$RUSTC_WRAPPER" --start-server >/dev/null 2>&1) || echo "sccache server did not start"; fi
      if [ $# -gt 0 ]; then exec "$@"; fi
      exec ./run.sh' slot-run "$@" ;;
cpus)
  UNIT=$1 LIST=$2; c=/sys/fs/cgroup/system.slice/$UNIT.scope
  [ -d "$c" ] || { echo "no scope $UNIT"; exit 4; }
  if systemctl set-property --runtime "$UNIT.scope" "AllowedCPUs=$LIST" >/dev/null 2>&1; then :
  elif [ -w "$c/cpuset.cpus" ] && echo "$LIST" > "$c/cpuset.cpus" 2>/dev/null; then :
  else echo "cannot change cpuset of $UNIT"; exit 5; fi
  echo "cpus=$(cat "$c/cpuset.cpus.effective" 2>/dev/null)" ;;
stop)
  systemctl stop "$1.scope" >/dev/null 2>&1; systemctl reset-failed "$1.scope" >/dev/null 2>&1; echo stopped ;;
stats)
  for u in "$@"; do c=/sys/fs/cgroup/system.slice/$u.scope
    if [ -d "$c" ]; then
      pid=$(head -1 $c/cgroup.procs 2>/dev/null); al=$(awk '/Cpus_allowed_list/{print $2}' /proc/$pid/status 2>/dev/null)
      echo "$u $(cat $c/memory.current) $(awk '/usage_usec/{print $2}' $c/cpu.stat) 1 $(cat $c/memory.max) ${al:-?} $(wc -l < $c/cgroup.procs)"
    else echo "$u 0 0 0"; fi; done
  echo "vm $(nproc) $(awk '/MemTotal/{print $2}' /proc/meminfo) $(awk '/MemAvailable/{print $2}' /proc/meminfo) $(awk '{print $1}' /proc/loadavg)" ;;
sccache-stats)
  U=$1 SD=$2 PORT=$3; cd "$SD" 2>/dev/null && runuser -u "$U" -- env SCCACHE_SERVER_PORT="$PORT" /usr/local/bin/sccache --show-stats --stats-format json 2>/dev/null ;;
*) echo "usage: slot.sh prepare|health|config|run|cpus|stop|stats|sccache-stats"; exit 64 ;;
esac
