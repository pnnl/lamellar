#!/bin/bash
# One SPIN check of the Darc Promela model (darc.pml) or the lock model (lock.pml).
#
#   ./run-spin.sh <config> <n> safety              # every safety property + no deadlock, exhaustive (pan -c0)
#   ./run-spin.sh <config> <n> ltl "<names>" "<fair>"  # LTL properties; fair: wf (weak fairness, pan -f), none
#   ./run-spin.sh list
#
# The configuration names are those of the Stateright model (../darc-model/src/lib.rs `configs::by_name`), plus
# the liveness-only ones below. Prints one RESULT line (states stored, transitions, depth, memory, times) and,
# for a safety run, each violated property. Needs SPIN on PATH (or $SPIN) and gcc. Works in $WORK (default: a
# fresh directory under ${TMPDIR:-/tmp}); trails are copied to $TRAILS if set.
#
# Environment: SPIN, CC (gcc), PANFLAGS (extra pan options), CFLAGS_EXTRA (extra -D for pan.c), HASH (pan -w,
# default 26), DEPTH (pan -m, default 10000000), LIMIT (timeout per pan run, e.g. 2h), MEMLIM (MB, default 200000),
# STORE (collapse | hc4 | plain, default collapse).
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
SPIN=${SPIN:-spin}
CC=${CC:-gcc}

cfg_flags() { # <config> <n>: the cpp flags of a configuration
  local c=$1 n=$2
  local f="-DN=$n"
  local n3=""
  [ "$n" = 3 ] && n3="-DSENDERS=2 -DWEAK_PES=1"
  case $c in
    drop)             f="$f -DSENDS=1 -DHOPS=1" ;;
    drop-sends2)      f="$f -DSENDS=2 -DHOPS=1" ;;
    drop-weak)        f="$f -DSENDS=0 -DHOPS=1 -DWEAK=1" ;;
    drop-weak-upg2)   f="$f -DSENDS=0 -DHOPS=1 -DWEAK=1 -DFIX_UPG2=1" ;;
    drop-weak-s1)     f="$f -DSENDS=1 -DHOPS=1 -DWEAK=1" ;;
    drop-weak-s1-upg2) f="$f -DSENDS=1 -DHOPS=1 -DWEAK=1 -DFIX_UPG2=1" ;;
    conv-lock)        f="$f -DSCEN_CONV=1 -DLOCK=1 -DSENDS=0" ;;
    conv-lock-fifo)   f="$f -DSCEN_CONV=1 -DLOCK=1 -DSENDS=0 -DLOCK_FIFO=1" ;;
    conv-weak)        f="$f -DSCEN_CONV=1 -DWEAK=1 -DSENDS=1 -DHOPS=1" ;;
    conv-weak-small)  f="$f -DSCEN_CONV=1 -DWEAK=1 -DSENDS=0 -DHOPS=1" ;;
    conv-lock-drop)   f="$f -DSCEN_CONV=1 -DLOCK=1 -DSENDS=0 -DDROP_AFTER=1" ;;
    conv-lock-drop-fifo) f="$f -DSCEN_CONV=1 -DLOCK=1 -DSENDS=0 -DDROP_AFTER=1 -DLOCK_FIFO=1" ;;
    conv-full)        f="$f -DSCEN_CONV=1 -DLOCK=1 -DSENDS=0 -DHOPS=1 -DDROP_AFTER=1 -DWEAK=1" ;;
    conv-full-upg2)   f="$f -DSCEN_CONV=1 -DLOCK=1 -DSENDS=0 -DHOPS=1 -DDROP_AFTER=1 -DWEAK=1 -DFIX_UPG2=1" ;;
    mf-h1)            f="$f -DSCEN_CONV=1 -DWEAK=1 -DSENDS=0 -DHOPS=1 -DFIX_H1=0" ;;
    mf-grwd-drop1)    f="$f -DSCEN_CONV=1 -DLOCK=1 -DSENDS=0 -DFIX_GRWD=0" ;;
    mf-c1)            f="$f -DSENDS=1 -DHOPS=1 -DFIX_C1_THR=0" ;;
    mf-c1-order)      f="$f -DSENDS=1 -DHOPS=1 -DFIX_C1_ORDER=0" ;;
    mf-c4)            f="$f -DSENDS=0 -DHOPS=1 -DFIX_C4=0 -DVISIBLE_PUTS=0 -DTIMEOUTS=1" ;;
    mf-c4-visible)    f="$f -DSENDS=0 -DHOPS=1 -DFIX_C4=0 -DVISIBLE_PUTS=1 -DTIMEOUTS=1" ;;
    c4fix-late-puts)  f="$f -DSENDS=0 -DHOPS=1 -DVISIBLE_PUTS=0 -DTIMEOUTS=1" ;;
    mf-c4-t2)         f="$f -DSENDS=0 -DHOPS=1 -DFIX_C4=0 -DVISIBLE_PUTS=0 -DTIMEOUTS=2" ;;
    mf-c4-t3)         f="$f -DSENDS=0 -DHOPS=1 -DFIX_C4=0 -DVISIBLE_PUTS=0 -DTIMEOUTS=3" ;;
    hardening)        f="$f -DSENDS=1 -DHOPS=1 -DFIX_C1_THR=0 -DFIX_C1_ORDER=0 -DFIX_C4=0" ;;
    *) return 1 ;;
  esac
  echo "$f $n3"
}

NAMES="drop drop-sends2 drop-weak drop-weak-upg2 drop-weak-s1 drop-weak-s1-upg2 conv-lock conv-lock-fifo conv-weak
conv-weak-small conv-lock-drop conv-lock-drop-fifo conv-full conv-full-upg2 mf-h1 mf-grwd-drop1 mf-c1 mf-c1-order
mf-c4 mf-c4-visible c4fix-late-puts mf-c4-t2 mf-c4-t3 hardening"

if [ "${1:-list}" = list ]; then echo $NAMES; exit 0; fi
CONFIG=$1; NPE=$2; MODE=$3; PROP=${4:-}; FAIR=${5:-none}
MODEL=${MODEL:-darc.pml}
if [ "$MODEL" = darc.pml ]; then
  FLAGS=$(cfg_flags "$CONFIG" "$NPE") || { echo "unknown config $CONFIG" >&2; exit 2; }
else
  FLAGS="-DN=$NPE ${LOCKFLAGS:-}"
fi
if [ -z "${WORK:-}" ]; then
  WORK=$(mktemp -d "${TMPDIR:-/tmp}/spin.XXXXXX")
  [ -n "${KEEP:-}" ] || trap 'rm -rf "$WORK"' EXIT
fi
mkdir -p "$WORK"; cp "$HERE/$MODEL" "$WORK/"; cd "$WORK" || exit 2
HASH=${HASH:-26}; DEPTH=${DEPTH:-10000000}; MEMLIM=${MEMLIM:-200000}
# state storage: collapse (exhaustive, -DCOLLAPSE), hc4 (hash compaction, -DHC4: a few bytes per state, a small
# probability of missing states, which pan reports), plain
case ${STORE:-collapse} in
  collapse) COLL="-DCOLLAPSE" ;;
  hc4) COLL="-DHC4" ;;
  *) COLL="" ;;
esac

propname() {
  case $1 in
    *'viol&247)!=0'*) echo "no deadlock" ;;
    *'(viol&1)==0'*) echo "no message after free" ;;
    *'(viol&8)==0'*) echo "free only without strong refs" ;;
    *'(viol&32)==0'*) echo "header released after the last WeakDarc" ;;
    *'(viol&2)==0'*) echo "lock AM sees the DistRwLock" ;;
    *nupg*) echo "WeakDarc never upgrades across a conversion" ;;
    *'(viol&64)==0'*) echo "no stale-typed handle" ;;
    *'(viol&16)==0'*) echo "lock mutual exclusion" ;;
    *conv_done*) echo "modes agree after conversion" ;;
    *'(viol&4)==0'*) echo "no count underflow" ;;
    *) echo "$1" | cut -c1-200 ;;
  esac
}

# run pan once and print its RESULT line: <propname> <fairname> <build seconds> <pan args...>
run_pan() {
  local pn=$1 fn=$2 bs=$3; shift 3
  /usr/bin/time -f "maxrss_kb=%M" ${LIMIT:+timeout $LIMIT} ./pan "$@" > pan.out 2> time.out
  local rc=$?
  local errors stored trans depth mem vec el rss outcome
  errors=$(sed -n 's/.*errors: \([0-9]*\).*/\1/p' pan.out | head -1)
  stored=$(sed -n 's/^ *\([0-9.e+]*\) states, stored.*/\1/p' pan.out | head -1)
  trans=$(sed -n 's/^ *\([0-9.e+]*\) transitions.*/\1/p' pan.out | head -1)
  depth=$(sed -n 's/.*depth reached \([0-9]*\).*/\1/p' pan.out | head -1)
  mem=$(sed -n 's/^ *\([0-9.]*\)[[:space:]]*total actual memory usage.*/\1/p' pan.out | head -1)
  vec=$(sed -n 's/^State-vector \([0-9]*\) byte.*/\1/p' pan.out | head -1)
  el=$(sed -n 's/^pan: elapsed time \([0-9.e+]*\) seconds.*/\1/p' pan.out | tail -1)
  rss=$(sed -n 's/^maxrss_kb=//p' time.out)
  outcome=PASS; [ "${errors:-1}" != 0 ] && outcome=FAIL
  grep -q "error: max search depth too small" pan.out && outcome="$outcome(depth-limit)"
  grep -q "out of memory" pan.out && outcome="INCOMPLETE(out-of-memory)"
  grep -q "reached -DMEMLIM bound" pan.out && outcome="INCOMPLETE(memory-limit)"
  [ $rc = 124 ] && outcome="INCOMPLETE(time-limit)"
  printf 'RESULT model=%s config=%s n=%s prop=%s fair=%s outcome=%s errors=%s states=%s transitions=%s depth=%s vector=%s mem_mb=%s maxrss_kb=%s pan_s=%s build_s=%s store=%s\n' \
    "$MODEL" "$CONFIG" "$NPE" "$pn" "$fn" "$outcome" "$errors" "$stored" "$trans" "$depth" "$vec" "$mem" "$rss" "$el" "$bs" "${STORE:-collapse}"
  grep -E "hash factor|probability" pan.out | sed 's/^/  /' | head -2
  # each violated property once
  grep -E "^pan:[0-9]+: (assertion violated|acceptance cycle|invalid end state)" pan.out \
    | sed 's/ (at depth.*//; s/^pan:[0-9]*: //' | sort -u | while read -r l; do echo "  VIOLATED: $(propname "$l")"; done | sort -u
  if [ -n "${TRAILS:-}" ] && ls ./*.trail >/dev/null 2>&1; then
    mkdir -p "$TRAILS"
    local b="$CONFIG-n$NPE-$pn-$fn" t
    for t in ./*.trail; do
      cp "$t" "$TRAILS/$b.trail"
      $SPIN $FLAGS $( [ "$MODE" = safety ] && echo -DSAFETY_CHECKS ) -t -p -g -l "$MODEL" 2>&1 | head -20000 > "$TRAILS/$b.spin-trace.txt"
      break
    done
    rm -f ./*.trail
  fi
}

echo "# $CONFIG n=$NPE flags: $FLAGS"
t0=$(date +%s.%N)
if [ "$MODE" = safety ]; then
  $SPIN $FLAGS -DSAFETY_CHECKS ${SEENFLAG:-} -a "$MODEL" > spin.out 2>&1 || { cat spin.out; exit 2; }
  $CC -O2 -w -DSAFETY -DNOREDUCE $COLL -DMEMLIM=$MEMLIM ${CFLAGS_EXTRA:-} -o pan pan.c || exit 2
  bs=$(printf %.1f "$(echo "$(date +%s.%N) - $t0" | bc)")
  # -c0: do not stop at the first error, so that every violated property is reported (once each)
  run_pan safety - "$bs" -c${STOPAT:-0} -E -m$DEPTH -w$HASH ${PANFLAGS:-}
else
  $SPIN $FLAGS -a "$MODEL" > spin.out 2>&1 || { cat spin.out; exit 2; }
  $CC -O2 -w -DNOREDUCE -DNFAIR=${NFAIR:-4} $COLL -DMEMLIM=$MEMLIM ${CFLAGS_EXTRA:-} -o pan pan.c || exit 2
  bs=$(printf %.1f "$(echo "$(date +%s.%N) - $t0" | bc)")
  for p in $PROP; do
    for f in $FAIR; do
      FF=""; [ "$f" = wf ] && FF="-f"
      run_pan "$p" "$f" "$bs" -a $FF -N "$p" -m$DEPTH -w$HASH ${PANFLAGS:-}
    done
  done
fi
