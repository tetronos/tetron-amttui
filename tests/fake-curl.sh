#!/bin/sh
# Fake curl for tests: answers like the web service of AMT. One password is
# right: s3cret"\Pw. The address in the url picks the behaviour.
here=$(dirname "$0")
case "$*" in *s3cret*) echo "fake: password in the arguments" >&2; exit 9 ;; esac
env | grep -q s3cret && { echo "fake: password in the environment" >&2; exit 9; }
[ -r "$OPENSSL_CONF" ] || { echo "fake: no openssl settings" >&2; exit 9; }
settings=$(cat)
has() { case $settings in *"$1"*) ;; *) return 1 ;; esac; }
has '//away.example:' && { echo "curl: (7) Failed to connect" >&2; exit 7; }
if has 'dump-header'; then
  printf 'HTTP/1.1 401 Unauthorized\r\n'
  has '//not-amt.example:' || printf 'Server: Intel(R) Active Management Technology 16.1.25.2124\r\n'
  printf '\n401'; exit
fi
has 'user = "admin:s3cret\"\\Pw"' || { printf '\n401'; exit; }
# Settings for the next start. Each step is noted beside this script.
for step in ChangeBootOrder SetBootConfigRole transfer/Put; do
  if has "/$step<"; then
    [ -f "$here/state" ] && echo "$step" >>"$here/requests"
    printf '<a:Body><g:X_OUTPUT><g:ReturnValue>0</g:ReturnValue></g:X_OUTPUT></a:Body>\n200'; exit
  fi
done
if has 'enumeration/Enumerate<'; then
  printf '<a:Body><g:EnumerateResponse><g:EnumerationContext>7</g:EnumerationContext></g:EnumerateResponse></a:Body>\n200'; exit
fi
for f in "$here"/fixtures/*.xml; do
  class=$(basename "$f" .xml)
  has "/$class<" && { cat "$f"; printf '\n200'; exit; }
done
printf '<a:Body></a:Body>\n200'
