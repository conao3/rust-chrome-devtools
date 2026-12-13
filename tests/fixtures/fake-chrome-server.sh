#!/bin/sh
# Mock Chrome that keeps running until SIGTERM. It records its arguments, environment and pid
# under $FAKE_CHROME_DUMP; the test serves DevTools on the --remote-debugging-port it was given.
tr '\0' '\n' < /proc/$$/environ > "$FAKE_CHROME_DUMP.tmp"
mv "$FAKE_CHROME_DUMP.tmp" "$FAKE_CHROME_DUMP"
echo $$ > "$FAKE_CHROME_DUMP.pid"
echo launch >> "$FAKE_CHROME_DUMP.launches"
printf '%s\n' "$@" > "$FAKE_CHROME_DUMP.args.tmp"
mv "$FAKE_CHROME_DUMP.args.tmp" "$FAKE_CHROME_DUMP.args"
trap 'exit 0' TERM INT
while :; do sleep 0.1; done
