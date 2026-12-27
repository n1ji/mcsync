#!/bin/sh
# mcsync by n1ji, https://github.com/n1ji/mcsync
# GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.
#
# Starts or updates the mcsync server and prints a pairing code.
# Run it again for every computer you want to connect.
#
# Without a terminal it asks nothing and takes MCSYNC_PUBLIC_URL and
# CF_TUNNEL_TOKEN from the environment.
set -eu
cd "$(dirname "$0")"

fail() {
  printf '\n%s\n' "$*" >&2
  exit 1
}

# The token in the command that Cloudflare shows. All of them start with eyJ.
find_token() (
  set -f
  for word in $1; do
    case $word in eyJ*) printf %s "$word" && return ;; esac
  done
)

command -v docker >/dev/null 2>&1 ||
  fail "Docker is missing. Install it (https://docs.docker.com/engine/install/), then run ./setup.sh again."
docker compose version >/dev/null 2>&1 ||
  fail "Docker Compose is missing. Install it (https://docs.docker.com/compose/install/), then run ./setup.sh again."
docker info >/dev/null 2>&1 ||
  fail "Docker isn't running, or you're not allowed to use it. Start Docker, or try: sudo ./setup.sh"

# An .env from before setup.sh existed only has the token.
if ! grep -qs '^MCSYNC_PUBLIC_URL=' .env; then
  url=${MCSYNC_PUBLIC_URL:-}
  token=${CF_TUNNEL_TOKEN:-$(sed -n 's/^CF_TUNNEL_TOKEN=//p' .env 2>/dev/null | tr -d "\"'")}
  if [ -t 0 ]; then
    cat <<'TEXT'

Which address will your computers use? For example: https://mcsync.example.com
Just press Enter to try mcsync on this machine only.
TEXT
    printf 'Address: '
    read -r url
    if [ -n "$url" ] && [ -z "$token" ]; then
      cat <<'TEXT'

Paste the command that Cloudflare shows for your tunnel, or just its token.
It stays hidden while you paste. You find it in the Cloudflare dashboard:
Networking > Tunnels > Create Tunnel.
Just press Enter if something else already forwards the address to port 8080.
TEXT
      printf 'Command: '
      trap 'stty echo' EXIT
      stty -echo
      read -r token
      stty echo
      trap - EXIT
      printf '\n'
    fi
  fi

  url=${url%/}
  case $url in
    '') url=http://localhost:8080 ;;
    *[!A-Za-z0-9.:/_-]*) fail "That address has a character in it that doesn't belong there. Run ./setup.sh again." ;;
    https://?* | http://localhost* | http://127.0.0.1*) ;;
    *://*) fail "The address has to start with https:// so nobody can read along. Run ./setup.sh again." ;;
    *) url=https://$url ;;
  esac
  if [ -n "$token" ]; then
    token=$(find_token "$token")
    case $token in
      '' | *[!A-Za-z0-9+/=_-]*) fail "There is no tunnel token in that. It starts with eyJ. Run ./setup.sh again." ;;
    esac
  fi

  umask 077
  {
    grep -Ev '^(CF_TUNNEL_TOKEN|MCSYNC_TRUST_CF_HEADER)=' .env 2>/dev/null || true
    echo "# Written by setup.sh. To change something, edit this file and run setup.sh again."
    echo "MCSYNC_PUBLIC_URL=$url"
    echo "# With a tunnel token, the server is only reachable through Cloudflare."
    echo "CF_TUNNEL_TOKEN=$token"
    echo "MCSYNC_TRUST_CF_HEADER=$([ -n "$token" ] && echo true || echo false)"
  } >.env.new
  mv .env.new .env
fi

url=$(sed -n 's/^MCSYNC_PUBLIC_URL=//p' .env)
url=${url:-http://localhost:8080}
if grep -q '^CF_TUNNEL_TOKEN=.' .env; then
  set -- --profile tunnel
else
  set --
fi

printf '\nStarting the server. The first time takes a few minutes.\n\n'
docker compose "$@" up -d --build --wait || fail "The server didn't start. To see why, run: docker compose logs"

# A tunnel needs a moment to connect.
if command -v curl >/dev/null 2>&1; then
  tries=0
  until [ "$(curl -fsS --max-time 5 "$url/health" 2>/dev/null)" = ok ]; do
    tries=$((tries + 1))
    if [ "$tries" -ge 10 ]; then
      printf '\n%s does not answer yet.\n' "$url"
      printf 'With a Cloudflare Tunnel: open it in the dashboard, select Add route > Published\n'
      printf 'application, and enter this address and http://mcsync:8080 as the service URL.\n'
      break
    fi
    sleep 2
  done
fi

printf '\n'
docker compose exec -T mcsync /usr/local/bin/mcsync-server pair
printf 'For another computer, run ./setup.sh again.\n'
