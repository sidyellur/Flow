#!/bin/sh
# Restore a trusted snapshot into an empty deployment running only db.
set -eu
src=${1:?Usage: scripts/restore.sh /path/to/trusted-backup}
case "$src" in /*) ;; *) src="$PWD/$src";; esac
(cd "$src" && sha256sum -c SHA256SUMS)
cd "$(dirname "$0")/.."
running=$(docker compose ps --status running -q server)
tables=$(docker compose exec -T db psql -U flow -d flow -Atc \
    "SELECT count(*) FROM pg_tables WHERE schemaname='public'")
if [ -n "$running" ] || [ "$tables" != 0 ]; then
    echo 'Refusing to restore into a running or initialized deployment. Use a fresh Compose project.' >&2
    exit 1
fi
docker compose run --rm --no-deps -T --entrypoint sh server -ec '
    cd /var/lib/flow
    test -z "$(ls -A)" || { echo "Object store must be empty." >&2; exit 1; }
    exec tar --no-same-owner -xf -
' < "$src/objects.tar"
docker compose exec -T db pg_restore -U flow -d flow --no-owner --no-acl \
    --single-transaction < "$src/metadata.dump"
echo 'Restore complete. Start the server with docker compose up -d --wait.'
