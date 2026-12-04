#!/bin/sh
# Первый запуск без утилиты canterlot. Каждый шаг здесь — то, что пользователь
# иначе делал бы руками; в продукте это должен делать сам хаб.
#   init.sh secrets  — пароли и секрет прокси (до старта PostgreSQL)
#   init.sh hub      — УЦ, сертификат gRPC, hub.toml, миграции и владелец, машина воркера
set -eu
umask 077

ETC=/etc/canterlot
HUB_UID=980
WORKER_UID=1000
ORIGIN="${CPROBE_ORIGIN:-http://localhost:18480}"
SUBNET="${CPROBE_SUBNET:-172.30.99.0/24}"

step() { echo "init: $*"; }

if [ "$1" = secrets ]; then
    mkdir -p /secrets
    if [ ! -s /secrets/postgres ]; then
        step "generate postgres password and proxy secret"
        openssl rand -hex 24 >/secrets/postgres
        openssl rand -hex 32 | tr -d '\n' >/secrets/proxy
    fi
    chmod 0755 /secrets
    # PostgreSQL читает файл пароля от root, Caddy тоже; хабу отдаётся копия ниже.
    chmod 0400 /secrets/postgres /secrets/proxy
    exit 0
fi

mkdir -p "$ETC/hub/tls" "$ETC/manifest" /var/lib/canterlot/hub /worker-conf

if [ ! -s "$ETC/hub/tls/hub.crt" ]; then
    step "generate installation CA and hub gRPC certificate"
    cd "$ETC/hub/tls"
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 3650 \
        -subj "/CN=cprobe CA" -addext "basicConstraints=critical,CA:TRUE" \
        -addext "keyUsage=critical,keyCertSign,cRLSign" -keyout ca.key -out ca.crt 2>/dev/null
    openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
        -subj "/CN=hub" -keyout hub.key -out hub.csr 2>/dev/null
    printf 'subjectAltName=DNS:hub,DNS:localhost,IP:127.0.0.1\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n' >ext
    openssl x509 -req -in hub.csr -CA ca.crt -CAkey ca.key -CAcreateserial -days 825 \
        -extfile ext -out hub.crt 2>/dev/null
    rm hub.csr ext
    cd /
fi

step "write hub config"
printf 'postgres://canterlot:%s@postgres/canterlot\n' "$(cat /secrets/postgres)" >"$ETC/hub/db.url"
cp /secrets/proxy "$ETC/hub/proxy.secret.tmp"
mv -f "$ETC/hub/proxy.secret.tmp" "$ETC/hub/proxy.secret"
cat >"$ETC/hub/hub.toml" <<EOF
database_url_file = "$ETC/hub/db.url"
grpc_listen = "0.0.0.0:7443"
tls_cert = "$ETC/hub/tls/hub.crt"
tls_key = "$ETC/hub/tls/hub.key"
tls_ca = "$ETC/hub/tls/ca.crt"
manifest = "$ETC/manifest/installation.toml"

[http]
listen = "0.0.0.0:8080"
trusted_proxies = ["$SUBNET"]
owner_login = "owner"
allowed_origins = ["$ORIGIN"]
proxy_secret_file = "$ETC/hub/proxy.secret"

[attachments]
blob_dir = "/var/lib/canterlot/hub/attachments"

[auth.geoip]
path = "/var/lib/canterlot/hub/geoip/dbip-city-lite.mmdb"

[dictation]
enabled = false

[enroll]
grpc_endpoint = "hub:7443"
EOF

if [ ! -s "$ETC/manifest/installation.toml" ]; then
    step "canterlot-hub init (migrations, owner, manifest)"
    canterlot-hub init --config "$ETC/hub/hub.toml"
fi

if [ ! -s /worker-conf/worker.toml ]; then
    step "canterlot-hub machine add (token without a pairing code)"
    out=$(canterlot-hub machine add --config "$ETC/hub/hub.toml" --name compose-worker)
    field() { printf '%s\n' "$out" | sed -n "s/^$1=//p"; }
    field token >/worker-conf/token
    cp "$ETC/hub/tls/ca.crt" /worker-conf/ca.pem
    cat >/worker-conf/worker.toml <<EOF
hub_url = "https://hub:7443"
ca_cert = "/etc/canterlot-worker/ca.pem"
token_file = "/etc/canterlot-worker/token"
machine_id = "$(field machine_id)"
installation_id = "$(field installation_id)"
restore_generation = "$(field restore_generation)"
data_dir = "/home/canterlot/.local/state/canterlot-worker"

[execution]
allowed_workdir_roots = ["/workspace"]

[claude_code]
executable = "claude"

[codex]
executable = "codex"

[opencode]
executable = "opencode"
providers = ["fake"]

[pi]
executable = "pi"
EOF
fi

step "set ownership"
chown -R "$HUB_UID:$HUB_UID" "$ETC" /var/lib/canterlot/hub
chmod 0755 "$ETC" "$ETC/manifest"
chmod 0644 "$ETC/manifest/installation.toml"
chown -R "$WORKER_UID:$WORKER_UID" /worker-conf
chmod 0700 /worker-conf
chmod 0600 /worker-conf/token
step "done"
