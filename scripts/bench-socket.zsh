#!/usr/bin/env zsh
# bench-socket.zsh — per-keystroke round trip: zsh socket vs forking `nerv`.
#
# Usage: zsh scripts/bench-socket.zsh [N] [--assert]
# Requires: cargo-built binaries — target/release when built (cargo build
# --release -p nerv-cli -p nerv-daemon), else target/debug. A debug daemon
# spends ~10 ms building the 400-row reply, which hides the transport.
#
# Starts an isolated daemon (temp HOME, fixture specs plus one synthetic
# spec, no history) and times two replies N times each way:
#   small — `git ch`, a few rows (the common keystroke)
#   big   — `big `, 400 rows of ~200 bytes (~80 KB, the size of `aws `)
# The socket side goes through the widget's own __nerv_sock_call
# (_nerv.zsh is sourced), so it measures the reader the widget runs. The
# fork side runs `nerv _complete` the way the fork fallback does.
# `big split` times the widget's first step after the read: taking the
# reply rows, empty lines dropped (__nerv_complete).
# --assert prints PASS when the big socket p50 is at most 5 ms, else FAIL.
# 5 ms sits above the measured floor of a 73 KB reply (docs/history-
# suggestions.md §6): ~1 ms the daemon builds it, ~1.2 ms sysread takes it
# in, ~1 ms zsh splits 400 rows. The line reader it replaced took 29 ms.
emulate -L zsh
setopt err_return
zmodload zsh/datetime zsh/net/socket

local repo=${0:A:h:h}
local nerv=$repo/target/release/nerv
[[ -x $nerv ]] || nerv=$repo/target/debug/nerv
local N=20 assert=0 a
for a in "$@"; do
  case $a in
    --assert) assert=1 ;;
    *) N=$a ;;
  esac
done
[[ -x $nerv ]] || { print -u2 "missing $nerv — run: cargo build -p nerv-cli -p nerv-daemon"; return 2 }

local home=$(mktemp -d)
local specs=$home/specs
mkdir -p $specs
cp $repo/crates/nerv-engine/tests/fixtures/specs/*.json $specs/
# The synthetic spec: 400 subcommands whose descriptions sit under the
# wire's 200-character cap, a third of them Hangul so rows carry
# multibyte characters the way real descriptions do.
{
  local i desc
  print -rn -- '{"name":"big","description":"synthetic","subcommands":['
  for (( i = 1; i <= 400; i++ )); do
    if (( i % 3 )); then
      desc="Subcommand $i of the synthetic spec: a long description that fills most of the popup footer line the widget renders, about as long as the longest aws ones"
    else
      desc="합성 스펙의 $i 번째 서브커맨드: 위젯 푸터 한 줄을 거의 채우는 긴 설명입니다. 실제 aws 설명 가운데 긴 것과 비슷한 길이로 맞췄습니다"
    fi
    (( i > 1 )) && print -rn -- ','
    print -rn -- "{\"name\":\"sub-$i\",\"description\":\"$desc\"}"
  done
  print -r -- ']}'
} > $specs/big.json

export HOME=$home NERV_SPECS_DIR=$specs NERV_AUTOSTART=0 \
       NERV_PATH_SCAN=0 NERV_HISTORY_FILE=- NERV_FRECENCY_FILE=- NERV_MISSES_FILE=-
trap '$nerv stop >/dev/null 2>&1; rm -rf $home' EXIT
$nerv start >/dev/null 2>&1
local sock=$home/Library/Caches/nerv/nervd.sock
for (( i = 0; i < 50; i++ )); do [[ -S $sock ]] && break; sleep 0.1; done

# The widget, for its socket client. NERV_AUTOSTART=0 above keeps it from
# starting a second daemon. err_return off while it loads: the widget's
# own probes (a missing module, an unset option) are allowed to fail.
unsetopt err_return
source $repo/shell-integrations/zsh/_nerv.zsh
setopt err_return
(( $+functions[__nerv_sock_call] )) || { print -u2 "widget did not load"; return 1 }

# p50/p95 of the global `samples` array, in ms. Zero-padded first: zsh's
# numeric sort compares digit runs, so `0.3` would sort before `0.24`.
typeset -ga samples
typeset -g P50
report() {
  local -a s
  local x
  for x in $samples; do s+=($(printf '%012.4f' $x)); done
  s=(${(o)s})
  P50=$(( ${s[$(( (${#s} + 1) / 2 ))]} ))
  printf '%s p50 %.2f ms  p95 %.2f ms  (n=%d)\n' "$1" $P50 \
    $(( ${s[$(( ${#s} * 95 / 100 ))]} )) ${#s}
}

# One request through the widget's socket client; fails loudly on no reply.
sock_once() {
  local line=$1
  __nerv_sock_call 2 complete "$line" ${#line} "$PWD" "" "$line" c \
    || { print -u2 "no socket reply for '$line'"; return 1 }
}

time_socket() {
  local line=$1 t0
  samples=()
  for (( i = 1; i <= N; i++ )); do
    t0=$EPOCHREALTIME
    sock_once "$line"
    samples+=($(( (EPOCHREALTIME - t0) * 1000 )))
  done
}

time_fork() {
  local line=$1 t0 row
  samples=()
  for (( i = 1; i <= N; i++ )); do
    t0=$EPOCHREALTIME
    row=$(NERV_TYPED=$line $nerv _complete --compsys "$line" ${#line})
    samples+=($(( (EPOCHREALTIME - t0) * 1000 )))
  done
}

# Warm the spec loads (a cold parse is not what this measures).
sock_once 'git ch'; sock_once 'big '; sock_once 'big '
local big_rows=${#__NERV_SOCK_LINES}
(( big_rows >= 400 )) || { print -u2 "big reply has $big_rows rows, want 400+"; return 1 }

print -r -- "binaries: ${nerv:h:t}"
time_socket 'git ch'; report 'small socket'
time_fork 'git ch'; report 'small fork'
time_socket 'big '; report 'big socket'; local big_p50=$P50
time_fork 'big '; report 'big fork'

# The widget's first step after the read (__nerv_complete).
local resp t0
local -a rlines
sock_once 'big '
samples=()
for (( i = 1; i <= N; i++ )); do
  t0=$EPOCHREALTIME
  rlines=("${(@)__NERV_SOCK_LINES:#}")
  samples+=($(( (EPOCHREALTIME - t0) * 1000 )))
done
report 'big split'
resp=${(pj:\n:)__NERV_SOCK_LINES}
print -r -- "big reply: $big_rows rows, ${#resp} chars, $(print -rn -- $resp | wc -c | tr -d ' ') bytes"

if (( assert )); then
  if (( big_p50 <= 5 )); then
    print PASS
  else
    printf 'FAIL big socket p50 %.2f ms > 5 ms\n' $big_p50
    return 1
  fi
fi
