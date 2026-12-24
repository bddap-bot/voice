#!/bin/sh
# shellcheck disable=SC2016
set -eu
supervisor=$1
work=$(mktemp -d)
trap 'if [ -n "${supervisor_pid:-}" ]; then kill "$supervisor_pid" 2>/dev/null || :; wait "$supervisor_pid" 2>/dev/null || :; fi; if [ -e "$work/bin/voice-vr-host.pid" ]; then kill "$(cat "$work/bin/voice-vr-host.pid")" 2>/dev/null || :; fi; rm -rf "$work"' EXIT
mkdir "$work/bin" "$work/stub"
cp "$supervisor" "$work/bin/voice-vr"
chmod +x "$work/bin/voice-vr"
printf '#!/bin/sh\nexit 0\n' > "$work/stub/pgrep"
printf '#!/bin/sh\necho 0\n' > "$work/stub/date"
chmod +x "$work/stub/pgrep" "$work/stub/date"
host() {
  { echo '#!/bin/sh'; echo "n=\$(cat '$work/runs' 2>/dev/null || echo 0); echo \$((n + 1)) > '$work/runs'"; echo "$1"; } > "$work/bin/voice-vr-host"
  chmod +x "$work/bin/voice-vr-host"
  rm -f "$work/runs"
}
export XDG_CONFIG_HOME="$work/config" XDG_STATE_HOME="$work/state"
crashes() { find "$XDG_STATE_HOME/voice-vr/crashes" -type f 2>/dev/null | wc -l; }
run() { rm -rf "$XDG_STATE_HOME"; PATH="$work/stub:$PATH" "$work/bin/voice-vr" "$@" 2>/dev/null && rc=0 || rc=$?; runs=$(cat "$work/runs"); }
fail() { echo "voice-vr supervisor: $*"; exit 1; }

host 'exit 0'; run
[ "$rc" = 0 ] && [ "$runs" = 1 ] || fail "a quit from SteamVR: rc $rc after $runs runs"

host 'kill -TERM $$'; run
[ "$rc" = 143 ] && [ "$runs" = 1 ] && [ "$(crashes)" = 0 ] || fail "a deliberate stop: rc $rc after $runs runs, $(crashes) crash reports"

host '[ "$n" -ge 2 ] && exit 0; [ "$n" = 0 ] && exit 101; kill -ABRT $$'; run
[ "$rc" = 0 ] && [ "$runs" = 3 ] || fail "a panic, then an abort, then a quit: rc $rc after $runs runs"
grep -q 'signal 6' "$XDG_STATE_HOME"/voice-vr/crashes/* && [ "$(crashes)" = 1 ] || fail "the abort left $(crashes) crash reports"

mkdir -p "$XDG_CONFIG_HOME/voice-vr"
printf '%s\n' "VOICE_VR_PROBE='from the environment file'" > "$XDG_CONFIG_HOME/voice-vr/environment"
host '[ "$VOICE_VR_PROBE" = "from the environment file" ]'; run
[ "$rc" = 0 ] || fail "the environment file did not reach the host: rc $rc"
rm "$XDG_CONFIG_HOME/voice-vr/environment"

host 'exit 101'; run
[ "$rc" = 101 ] && [ "$runs" = 5 ] || fail "a crash loop: rc $rc after $runs runs"

host '[ "$*" = "wear out" ] || exit 2; kill -ABRT $$'; run wear out
[ "$rc" = 134 ] && [ "$runs" = 1 ] && [ "$(crashes)" = 0 ] || fail "a failed command: rc $rc after $runs runs, $(crashes) crash reports"

printf '#!/bin/sh\nexit 1\n' > "$work/stub/pgrep"
host 'exit 101'; run
[ "$rc" = 101 ] && [ "$runs" = 1 ] || fail "a crash with vrserver gone: rc $rc after $runs runs"

printf '#!/bin/sh\nexit 0\n' > "$work/stub/pgrep"
mkfifo "$work/bin/voice-vr-host.fifo"
host 'echo $$ > "$0.pid.new"; mv "$0.pid.new" "$0.pid"; read token < "$0.fifo"'
PATH="$work/stub:$PATH" "$work/bin/voice-vr" 2>/dev/null & supervisor_pid=$!
while [ ! -e "$work/bin/voice-vr-host.pid" ]; do sleep 0.1; done
kill -TERM "$supervisor_pid"
wait "$supervisor_pid" && rc=0 || rc=$?
supervisor_pid=
[ "$rc" = 143 ] || fail "stopping the supervisor: rc $rc"
! kill -0 "$(cat "$work/bin/voice-vr-host.pid")" 2>/dev/null || fail "the host outlived its supervisor"
rm "$work/bin/voice-vr-host.pid"
echo "voice-vr supervisor: checks passed"
