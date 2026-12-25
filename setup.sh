#!/bin/sh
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

command -v docker >/dev/null 2>&1 ||
  fail "Docker is missing. Install it (https://docs.docker.com/engine/install/), then run ./setup.sh again."
docker compose version >/dev/null 2>&1 ||
  fail "Docker Compose is missing. Install it (https://docs.docker.com/compose/install/), then run ./setup.sh again."
docker info >/dev/null 2>&1 ||
  fail "Docker isn't running, or you're not allowed to use it. Start Docker, or try: sudo ./setup.sh"

if [ ! -f .env ]; then
  url=${MCSYNC_PUBLIC_URL:-}
  token=${CF_TUNNEL_TOKEN:-}
  if [ -t 0 ]; then
    cat <<'TEXT'

Which address will your computers use? For example: https://mcsync.example.com
Just press Enter to try mcsync on this machine only.
TEXT
    printf 'Address: '
    read -r url
    if [ -n "$url" ]; then
      cat <<'TEXT'

Paste the token of your Cloudflare Tunnel, or the whole install command from
the Cloudflare dashboard. It stays hidden while you paste.
Just press Enter if something else already forwards the address to port 8080.
TEXT
      printf 'Token: '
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
  token=${token##* } # the token is the last word of the install command
  case $token in
    *[!A-Za-z0-9+/=_-]*) fail "That doesn't look like a tunnel token. Run ./setup.sh again." ;;
  esac

  umask 077
  {
    echo "# Written by setup.sh. To change something, edit this file and run setup.sh again."
    echo "MCSYNC_PUBLIC_URL=$url"
    echo "# With a tunnel token, the server is only reachable through Cloudflare."
    echo "CF_TUNNEL_TOKEN=$token"
    echo "MCSYNC_TRUST_CF_HEADER=$([ -n "$token" ] && echo true || echo false)"
  } >.env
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
      printf 'With a Cloudflare Tunnel: add a public hostname for this address in the dashboard,\n'
      printf 'and point it to http://mcsync:8080. Then connect your computers.\n'
      break
    fi
    sleep 2
  done
fi

printf '\n'
docker compose exec -T mcsync /usr/local/bin/mcsync-server pair
printf 'For another computer, run ./setup.sh again.\n'
