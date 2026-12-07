#!/usr/bin/env bash
# AutoRunners thread-split benchmark (run as root inside the WSL distro).
# For each N: a cold build of a real TransferDaemon CI workload with CARGO_BUILD_JOBS=N, pinned to N vCPUs,
# inside a systemd scope so memory.peak (whole job, all processes) is measured. Then one warm-sccache run.
set -u
U=gh-runner; B=/home/$U/ar-bench; R=$B/results.txt
WORK=${WORK:-"build --release -p relayd -p transferd-relay -p transferd-cat"}
mkdir -p $B; chown $U:$U $B
sudo -u $U -H bash -lc "cd $B && { [ -d td ] || git clone -q --depth 1 https://github.com/LoopyLuci/TransferDaemon td; } && cd td && git rev-parse --short HEAD > $B/commit && ~/.cargo/bin/cargo fetch -q"
run() { # name N wrapper
  local name=$1 N=$2 W=$3 unit=arbench-$1-$2-$RANDOM
  local T0=$(date +%s.%N)
  systemd-run --quiet --wait --collect --unit=$unit --uid=$U --gid=$U -p AllowedCPUs=0-$((N-1)) -p MemoryAccounting=yes \
    --working-directory=$B/td -E HOME=/home/$U -E PATH=/home/$U/.cargo/bin:/usr/local/bin:/usr/bin:/bin \
    -E CARGO_INCREMENTAL=0 -E CARGO_TARGET_DIR=$B/target-$name-$N -E CARGO_BUILD_JOBS=$N -E RUSTFLAGS="-D warnings" \
    $( [ "$W" = sccache ] && echo "-E RUSTC_WRAPPER=/usr/local/bin/sccache -E SCCACHE_DIR=$B/sccache -E SCCACHE_SERVER_PORT=4299" ) \
    -p StandardOutput=file:$B/log-$name-$N.txt -p StandardError=file:$B/log-$name-$N.txt \
    -p ExecStopPost="/bin/sh -c 'cat /sys/fs/cgroup/system.slice/$unit.service/memory.peak > $B/peak-$name-$N 2>/dev/null || true'" \
    taskset -c 0-$((N-1)) /home/$U/.cargo/bin/cargo $WORK -q
  local rc=$? T1=$(date +%s.%N)
  echo "$name N=$N rc=$rc wall=$(awk "BEGIN{printf \"%.1f\", $T1-$T0}") peak_mb=$(( $(cat $B/peak-$name-$N 2>/dev/null || echo 0) / 1048576 ))" | tee -a $R
}
for N in ${NS:-2 3 4 6 8 12}; do rm -rf $B/target-cold-$N; run cold $N none; rm -rf $B/target-cold-$N; done
# sccache: prime once at N=4, then measure a fresh target dir with a warm cache
rm -rf $B/sccache $B/target-prime-4 $B/target-warm-4
run prime 4 sccache; rm -rf $B/target-prime-4
run warm 4 sccache; rm -rf $B/target-warm-4
SCCACHE_DIR=$B/sccache SCCACHE_SERVER_PORT=4299 sudo -u $U -E /usr/local/bin/sccache --show-stats | grep -E "Compile requests|Cache hits|Cache misses|Non-cacheable" | tee -a $R
SCCACHE_SERVER_PORT=4299 sudo -u $U -E /usr/local/bin/sccache --stop-server >/dev/null 2>&1
echo DONE | tee -a $R
