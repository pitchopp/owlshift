#!/bin/sh
# OWL-676 live check, quoted in docs/design/records/OWL-676.md: whether a freed pid is handed out again before the
# pid space has gone round. The sentinel kills a process group by its id, which is the pid of the group's first
# leader; how soon a freed pid can come back bounds the chance that the group it kills is another's.
#
#   sh docs/design/live-checks/owl-676.sh [N]                              (macOS, or Linux on the host)
#   docker run --rm -v "$PWD/docs/design/live-checks/owl-676.sh:/check.sh:ro" ubuntu:24.04 sh /check.sh 100000
#
# It starts `/usr/bin/env true` until a pid passes 1000 (above the 300 pids Linux reserves once it has gone round),
# frees that pid, then starts N more (3000 by default) one after another, each reaped at once. It prints each time a
# pid is lower than the one before (the pid space went round), the start at which the freed pid came back, if it
# did, and the time taken. POSIX sh and `/usr/bin/env` only. It starts N short processes: with N = 100,000, about
# four minutes on macOS and half a minute in a container, and in a fresh container the pids start at 1.
n=${1:-3000}
freed=0
while [ "$freed" -lt 1000 ]; do
  /usr/bin/env true & freed=$!
  wait
done
start=$(date +%s)
prev=$freed
back=0
again=
first=
last=
i=0
while [ "$i" -lt "$n" ]; do
  /usr/bin/env true & p=$!
  wait
  i=$((i + 1))
  [ -z "$first" ] && first=$p
  [ "$p" -eq "$freed" ] && [ -z "$again" ] && again=$i
  [ "$p" -lt "$prev" ] && back=$((back + 1)) && echo "wrapped after $i starts: $prev then $p"
  prev=$p
  last=$p
done
end=$(date +%s)
echo "uname: $(uname -sr)"
[ -r /proc/sys/kernel/pid_max ] && echo "pid_max: $(cat /proc/sys/kernel/pid_max)"
echo "freed: $freed, next $n pids: first $first, last $last"
echo "freed pid given again at start: ${again:-never}; wraps: $back"
echo "seconds: $((end - start))"
