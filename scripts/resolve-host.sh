#!/bin/bash
# Print "<ip> <user> <port>" for an SSH alias from your ~/.ssh/config.
#   scripts/resolve-host.sh <ssh-alias>
set -euo pipefail
alias_name="${1:?usage: resolve-host.sh <ssh-alias>}"
if [[ "$alias_name" =~ ^([^/@]+@)?\[([0-9A-Fa-f:.]+)\]$ && "${BASH_REMATCH[2]}" == *:* ]]; then
  alias_name="${BASH_REMATCH[1]:-}${BASH_REMATCH[2]}"
fi
resolved="$(ssh -G -- "$alias_name")"
host_name="$(awk '$1=="hostname"{print $2; exit}' <<<"$resolved")"
user="$(awk '$1=="user"{print $2; exit}' <<<"$resolved")"
port="$(awk '$1=="port"{print $2; exit}' <<<"$resolved")"
if [[ "$host_name" =~ ^\[([0-9A-Fa-f:.]+)\]$ && "${BASH_REMATCH[1]}" == *:* ]]; then
  host_name="${BASH_REMATCH[1]}"
fi
ip="$host_name"
if ! [[ "$ip" =~ ^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$ || ( "$ip" == *:* && "$ip" =~ ^[0-9A-Fa-f:.]+$ ) ]]; then
  ip="$(dscacheutil -q host -a name "$host_name" | awk '$1=="ip_address:"{v4=$2; exit} $1=="ipv6_address:"&&!v6{v6=$2} END{print (v4?v4:v6)}')"
fi
[[ -n "$ip" ]] || { echo "cannot resolve $host_name" >&2; exit 1; }
echo "$ip $user $port"
