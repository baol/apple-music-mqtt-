#!/bin/bash
# Sign the running service in with a media-user-token from another browser.
read -rsp 'Paste media-user-token (hidden), then Enter: ' T; echo
printf '%s' "$T" | node "$(dirname "$(readlink -f "$0")")/set-token.mjs"
