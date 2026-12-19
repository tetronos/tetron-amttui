#!/bin/sh
# Fake meshcmd for tests. Replays recorded output, and misbehaves on request.
#
# The user name in the action file picks the behaviour:
#   echo       print the action file and its path
#   status600  the answer for a wrong password, a closed port and no answer
#   silent     end without a word
#   hang       never answer, like a lost AMT connection, and ignore SIGTERM
#   anything else: the recorded answer of a real machine, with exit code 1
#
# Power changes need a file `state` beside this script, so a test copies the
# script into a folder of its own. `state` holds `on` or `off`. A file `mood`
# there changes the answer to a power change:
#   notready N   refuse N times, then do it
#   lost         do it, but end like a broken connection
#   deaf         do not do it, and end like a broken connection
#   never        always refuse
# Every request for a change is added to `requests`.
#
# The console (`amtterm`) answers with what is typed, control characters as ^X,
# until a file `drop` appears beside the script. With a file `busy` it does not
# open, with `stuck` it never says a word. Opening and closing go to `requests`.
#
# Boot media (`amtider`) reads the CD file a little until `drop_media` appears.
# Then it says Disconnected but goes on, as the real one does. `busy_media` and
# the notes in `requests` work as for the console.
here=$(dirname "$0")
case "$*" in *s3cret*) echo "fake: password in the arguments"; exit 9 ;; esac
env | grep -q s3cret && { echo "fake: password in the environment"; exit 9; }
# MeshCommander only has to accept a connection here.
[ "$1" = MeshCommander ] && { echo "web open $3" >>"$here/requests"; exec openssl s_server -quiet -accept "$3" -nocert 2>/dev/null; }
[ "$1" = --actionfile ] || { echo "fake: no action file"; exit 9; }
[ "$(stat -c %a "$2")" = 600 ] || { echo "fake: action file is not private"; exit 9; }
[ "$(pwd)" = "$(dirname "$2")" ] || { echo "fake: not started in the private folder"; exit 9; }
field() { sed -n "s/.*\"$1\":\"\([^\"]*\)\".*/\1/p" "$file"; }
file=$2
case $(field username) in
echo) cat "$file"; echo; echo "file $file"; exit ;;
status600) echo "Error, status 600."; exit 1 ;;
silent) exit 1 ;;
hang) trap '' TERM; echo "Connecting..."; sleep 60 ;;
esac
shift 2
if [ "$(field action)" = amtider ]; then
  trap 'echo "media closed" >>"$here/requests"; exit 0' TERM
  echo "Connecting..."
  [ -f "$here/busy_media" ] && { echo "Disconnected"; while :; do sleep 0.05; done; }
  echo "media $(basename "$(field cdrom)") $(stat -c %s "$(field floppy)")" >>"$here/requests"
  exec 4<"$(field cdrom)"
  echo "Connected..."; echo "Started IDER..."
  for i in 1 2 3 4 5 6 7 8; do read -r x <&4; done
  while [ ! -f "$here/drop_media" ]; do read -r x <&4; sleep 0.05; done
  rm "$here/drop_media"; echo "Disconnected"
  while :; do sleep 0.05; done
fi
if [ "$(field action)" = amtterm ]; then
  echo "Connecting..."
  [ -f "$here/stuck" ] && { trap '' TERM; sleep 60; }
  [ -f "$here/busy" ] && { echo "Disconnected"; exit 0; }
  trap 'echo "console closed" >>"$here/requests"; exit 0' TERM
  echo "console open" >>"$here/requests"
  echo "Connected..."; echo "Started Serial-over-LAN..."
  printf 'testbox login: '
  exec 3<&0
  cat -v <&3 &
  n=0
  while [ ! -f "$here/drop" ]; do
    sleep 0.05; n=$((n + 1))
    [ $n = 10 ] && [ -e "$file" ] && echo "password file still there" >>"$here/requests"
  done
  kill $!; rm "$here/drop"; echo "console dropped" >>"$here/requests"; echo "Disconnected"; exit 0
fi
if [ "$(field action)" = amtpower ] && [ -f "$here/state" ]; then
  [ $# = 0 ] && { case $(cat "$here/state") in on) echo "Current power state: Power on" ;; *) echo "Current power state: Soft off" ;; esac; exit 0; }
  echo "$*" >>"$here/requests"
  read -r mood count 2>/dev/null <"$here/mood"
  case $mood in
  never) echo "NOT READY"; exit 0 ;;
  deaf) echo "Error, status 600."; exit 1 ;;
  notready) [ "$count" -gt 0 ] && { echo "notready $((count - 1))" >"$here/mood"; echo "NOT READY"; exit 0; } ;;
  esac
  case $1 in --poweroff) echo off ;; *) echo on ;; esac >"$here/state"
  [ "$mood" = lost ] && { echo "Error, status 600."; exit 1; }
  echo SUCCESS; exit 0
fi
cat "$here/fixtures/$(field action).txt"; exit 1
