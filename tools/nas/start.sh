#!/bin/sh
# Run S3 with a single bucket. Only the TLS listener is published.
set -eu
umask 077

# Compose secret mounts retain the host's UID. Copy them to private tmpfs,
# then drop root before starting either the initializer or the gateway.
if [ "$(id -u)" = 0 ]; then
    work=$(mktemp -d)
    for name in key certificate player; do
        cp "/run/secrets/$name" "$work/$name"
        chmod 600 "$work/$name"
    done
    chown -R 65532:65532 "$work"
    chown 65532:65532 /state
    exec su-exec 65532:65532 /bin/sh "$0" "$work" /state
fi

work=$1
state=$2
secret=$(cat "$work/player")
case "$secret" in
    *[!0-9a-fA-F]*) echo 'Expected a hexadecimal player secret' >&2; exit 1 ;;
esac
if [ "$(printf %s "$secret" | wc -c)" -ne 64 ]; then
    echo 'Expected 64 hexadecimal digits in the player secret file' >&2
    exit 1
fi

# Rebuild IAM in private memory on every boot. The bucket owner is stable.
# Its administrator secret is random and never supplied to players.
ROOT_ACCESS_KEY_ID=hitode-root
ROOT_SECRET_ACCESS_KEY=$(od -An -tx1 -N32 /dev/urandom | tr -d ' \n')
[ "$(printf %s "$ROOT_SECRET_ACCESS_KEY" | wc -c)" -eq 64 ]
export ROOT_ACCESS_KEY_ID ROOT_SECRET_ACCESS_KEY
export ADMIN_ACCESS_KEY_ID="$ROOT_ACCESS_KEY_ID"
export ADMIN_SECRET_ACCESS_KEY="$ROOT_SECRET_ACCESS_KEY"
export ADMIN_ENDPOINT_URL=http://127.0.0.1:7072
export NO_PROXY=127.0.0.1

mkdir "$work/iam"
mkdir -p "$state/data"
endpoint=http://127.0.0.1:7071
versitygw --port 127.0.0.1:7071 --admin-port 127.0.0.1:7072 \
    --iam-dir "$work/iam" --quiet --health /health \
    posix --object-lock-mode flock --fsync "$state/data" &
pid=$!
trap 'kill "$pid" 2>/dev/null || true; wait "$pid" || true' EXIT
attempt=0
until curl -fs "$endpoint/health" >/dev/null; do
    kill -0 "$pid"
    attempt=$((attempt + 1))
    [ "$attempt" -lt 30 ]
    sleep 1
done

versitygw admin create-user --access hitode-player --secret "$secret" --role user >/dev/null
unset secret
rm "$work/player"
if [ ! -d "$state/data/hitode-saves" ]; then
    if [ -f "$state/initialized" ]; then
        echo 'Missing repository bucket. Restore the original volume before restarting.' >&2
        exit 1
    fi
    versitygw admin create-bucket --bucket hitode-saves --owner hitode-root >/dev/null
fi

# Built-in IAM principals are account names. No bucket administration,
# object deletion, or access to any other bucket is needed by the launcher.
policy='{"Version":"2012-10-17","Statement":[
{"Effect":"Allow","Principal":"hitode-player","Action":["s3:ListBucket"],"Resource":["arn:aws:s3:::hitode-saves"]},
{"Effect":"Allow","Principal":"hitode-player","Action":["s3:GetObject","s3:PutObject"],"Resource":["arn:aws:s3:::hitode-saves/*"]}]}'
hash=$(printf %s "$policy" | sha256sum | cut -d' ' -f1)
printf 'user = "%s:%s"\n' "$ROOT_ACCESS_KEY_ID" "$ROOT_SECRET_ACCESS_KEY" |
    curl --config - --fail --silent --show-error --aws-sigv4 aws:amz:us-east-1:s3 \
        --request PUT --header "x-amz-content-sha256: $hash" --header 'Content-Type: application/json' \
        --data-raw "$policy" "$endpoint/hitode-saves?policy"
touch "$state/initialized"
kill "$pid"
wait "$pid"
trap - EXIT
unset ADMIN_ACCESS_KEY_ID ADMIN_SECRET_ACCESS_KEY ADMIN_ENDPOINT_URL

exec versitygw --port :7070 --admin-port 127.0.0.1:7072 --quiet \
    --cert "$work/certificate" --key "$work/key" --iam-dir "$work/iam" \
    posix --object-lock-mode flock --fsync "$state/data"
