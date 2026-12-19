#!/bin/sh
# Snapshot a stopped Flow server. Keep db running for pg_dump.
set -eu
umask 077
dest=${1:?Usage: scripts/backup.sh /path/to/new-backup}
case "$dest" in /*) ;; *) dest="$PWD/$dest";; esac
cd "$(dirname "$0")/.."
running=$(docker compose ps --status running -q server)
if [ -n "$running" ]; then
    echo 'Stop writes first with docker compose stop server.' >&2
    exit 1
fi
mkdir "$dest"
docker compose exec -T db pg_dump -U flow -d flow -Fc > "$dest/metadata.dump"
docker compose run --rm --no-deps -T --entrypoint tar server \
    -C /var/lib/flow -cf - . > "$dest/objects.tar"
(cd "$dest" && sha256sum metadata.dump objects.tar > SHA256SUMS)
echo "Snapshot complete in $dest. Keep the matching .env file secure separately."
