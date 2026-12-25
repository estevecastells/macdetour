#!/bin/bash
# Authorize MacDetour's tunnel key on the server, restricted to port forwarding:
# no shell, no commands, no agent or X11 forwarding. Run as your user; it uses
# your own SSH access to the server once.
#
#   scripts/authorize-key.sh <ssh-alias>
set -euo pipefail
alias_name="${1:?usage: authorize-key.sh <ssh-alias>}"
if [[ "$alias_name" =~ ^([^/@]+@)?\[([0-9A-Fa-f:.]+)\]$ && "${BASH_REMATCH[2]}" == *:* ]]; then
  alias_name="${BASH_REMATCH[1]:-}${BASH_REMATCH[2]}"
fi
pub_file="${MACDETOUR_PUB_KEY:-/Library/Application Support/MacDetour/id_ed25519.pub}"
pub="$(cat "$pub_file")"
[[ -n "$pub" && "$pub" != *$'\n'* && "$pub" != *$'\r'* ]] || { echo "unexpected public key format" >&2; exit 1; }
read -r key_type key_body _rest <<<"$pub"
[[ "$key_type" =~ ^[A-Za-z0-9@._-]+$ && "$key_type" != -* && "$key_body" =~ ^[A-Za-z0-9+/=]+$ ]] \
  || { echo "unexpected public key format" >&2; exit 1; }
entry="restrict,port-forwarding,command=\"/usr/bin/false\" ${pub}"
ssh -T -- "$alias_name" "umask 077 && mkdir -p ~/.ssh && touch ~/.ssh/authorized_keys && \
  (grep -qF -- '${key_body}' ~/.ssh/authorized_keys || cat >> ~/.ssh/authorized_keys)" <<<"$entry"
