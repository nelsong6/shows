#!/bin/bash
# In release/image-pod.yaml's pod: builds the service from /w/src with the crates in
# /w/vendor, tests it, lays it on Debian's slim image and pushes that. The last line of
# /w/pushed names it with its digest.
set -euo pipefail
image=$(cat /w/image)
export CARGO_HOME=/w/cargo CARGO_NET_OFFLINE=true CARGO_BUILD_JOBS=4
mkdir -p "$CARGO_HOME" && cp /w/config.toml "$CARGO_HOME/config.toml"
cd /w/src
cargo test --release --locked -p shows-core -p shows-server
cargo build --release --locked -p shows-server
target/release/shows-server --self-test

base=artifacts.home.romaine.life/dockerhub/library/debian:trixie-slim@sha256:a72b4433de1cf7d6bae0c4cee74d0547f58601a643b3375f070c51600d63b6b2
crane() { /tools/crane "$@"; }
install -D -m 755 target/release/shows-server /w/layer/usr/local/bin/shows-server
tar -C /w/layer --owner=0 --group=0 -cf /w/layer.tar usr/local/bin/shows-server
# It is put together in a registry of crane's own, in this pod alone.
crane registry serve --address 127.0.0.1:5000 > /w/registry.log 2>&1 &
curl -fsS --retry 30 --retry-delay 1 --retry-connrefused http://127.0.0.1:5000/v2/ > /dev/null 2>&1
made=127.0.0.1:5000/shows
crane append --platform linux/amd64 --base "$base" --new_layer /w/layer.tar --new_tag $made:layer 2> /w/crane.log > /dev/null
crane mutate $made:layer --entrypoint /usr/local/bin/shows-server --exposed-ports 8080 --tag $made:whole 2>> /w/crane.log > /dev/null
digest=$(crane digest $made:whole)

# No token is stored: Kubernetes signs who this pod is, OpenBao takes that for its role and
# signs a token of five minutes, which Forgejo takes as the account shows-images.
umask 077
bao=https://bao.home.romaine.life/v1 role=forgejo-shows-images
field() { sed -n "s/.*\"$1\":\"\([^\"]*\)\".*/\1/p"; }
login=$(printf '{"role":"%s","jwt":"%s"}' "$role" "$(cat /run/bao/token)" | curl -fsS --data @- "$bao/auth/kubernetes/login" | field client_token)
token=$(curl -fsS -H @<(printf 'X-Vault-Token: %s' "$login") "$bao/identity/oidc/token/$role" | field token)
[ -n "$token" ] || { echo "OpenBao gave no token" >&2; exit 1; }
export DOCKER_CONFIG=/w/auth
mkdir $DOCKER_CONFIG
printf '{"auths":{"forgejo.romaine.life":{"auth":"%s"}}}' "$(printf 'shows-images:%s' "$token" | base64 -w0)" > $DOCKER_CONFIG/config.json
# A version is one image for good.
if crane digest "$image" > /dev/null 2> /w/there; then
  echo "$image is there already: take the next version" >&2
  exit 1
fi
# Any other answer may be a fault that hides one that is there.
grep -qE 'MANIFEST_UNKNOWN|NAME_UNKNOWN' /w/there || { cat /w/there >&2; exit 1; }
crane copy "$made@$digest" "$image" 2>> /w/crane.log
rm -r $DOCKER_CONFIG
echo "$image@$digest" > /w/pushed
