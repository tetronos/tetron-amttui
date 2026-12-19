#!/bin/sh
# Fake meshcmd for tests. Replays recorded output, and misbehaves on request.
# The user name in the action file picks the behaviour:
#   echo       print the action file and its path
#   status600  the answer for a wrong password, a closed port and no answer
#   silent     end without a word
#   hang       never answer, like a lost AMT connection, and ignore SIGTERM
#   anything else: the recorded answer of a real machine, with exit code 1
here=$(dirname "$0")
case "$*" in *s3cret*) echo "fake: password in the arguments"; exit 9 ;; esac
env | grep -q s3cret && { echo "fake: password in the environment"; exit 9; }
[ "$1" = --actionfile ] || { echo "fake: no action file"; exit 9; }
[ "$(stat -c %a "$2")" = 600 ] || { echo "fake: action file is not private"; exit 9; }
[ "$(pwd)" = "$(dirname "$2")" ] || { echo "fake: not started in the private folder"; exit 9; }
field() { sed -n "s/.*\"$1\":\"\([^\"]*\)\".*/\1/p" "$file"; }
file=$2
case $(field username) in
echo) cat "$file"; echo; echo "file $file" ;;
status600) echo "Error, status 600."; exit 1 ;;
silent) exit 1 ;;
hang) trap '' TERM; echo "Connecting..."; sleep 60 ;;
*) cat "$here/fixtures/$(field action).txt"; exit 1 ;;
esac
