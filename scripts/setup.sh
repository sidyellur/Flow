#!/bin/sh
# Generate credentials once, beside compose.yaml, without overwriting an existing file.
set -eu
cd "$(dirname "$0")/.."
umask 077
set -C
token=$(openssl rand -hex 32)
password=$(openssl rand -hex 32)
printf 'FLOW_TOKEN=%s\nFLOW_DB_PASSWORD=%s\n' "$token" "$password" > .env
echo 'Created .env. Keep it private and retain it alongside your backups.'
