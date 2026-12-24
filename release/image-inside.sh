#!/bin/bash
# In release/image-pod.yaml's pod: builds the service from /w/src with the crates in
# /w/vendor, tests it, lays it on Debian's slim image and pushes that. The last line of
# /w/pushed names it with its digest.
set -euo pipefail
image=$(cat /w/image)
export CARGO_HOME=/w/cargo CARGO_NET_OFFLINE=true CARGO_BUILD_JOBS=4 DEBIAN_FRONTEND=noninteractive
(apt-get update -qq && apt-get install -y -qq --no-install-recommends umoci skopeo jq) > /w/apt.log 2>&1 &
mkdir -p "$CARGO_HOME" && cp /w/config.toml "$CARGO_HOME/config.toml"
cd /w/src
cargo test --release --locked -p shows-core -p shows-server
cargo build --release --locked -p shows-server
target/release/shows-server --self-test
wait %1

base=artifacts.home.romaine.life/dockerhub/library/debian:trixie-slim@sha256:a72b4433de1cf7d6bae0c4cee74d0547f58601a643b3375f070c51600d63b6b2
skopeo copy -q "docker://${base/:trixie-slim/}" oci:/w/oci:shows
umoci insert --image /w/oci:shows target/release/shows-server /usr/local/bin/shows-server
umoci config --image /w/oci:shows --clear=config.cmd --config.entrypoint /usr/local/bin/shows-server --config.exposedports 8080

# No token is stored: Kubernetes signs who this pod is, OpenBao takes that for its role and
# signs a token of five minutes, which Forgejo takes as the account shows-images.
umask 077
bao=https://bao.home.romaine.life/v1 role=forgejo-shows-images
login=$(jq -cR --arg r $role '{role: $r, jwt: .}' < /run/bao/token | curl -fsS --data @- "$bao/auth/kubernetes/login" | jq -r .auth.client_token)
token=$(curl -fsS -H @<(printf 'X-Vault-Token: %s' "$login") "$bao/identity/oidc/token/$role" | jq -r .data.token)
jq -n --arg a "$(printf 'shows-images:%s' "$token" | base64 -w0)" '{auths: {"forgejo.romaine.life": {auth: $a}}}' > /w/auth.json
# A version is one image for good.
if skopeo inspect --authfile /w/auth.json --raw "docker://$image" > /dev/null 2>&1; then
  echo "$image is there already: take the next version" >&2
  exit 1
fi
skopeo copy -q --authfile /w/auth.json --preserve-digests --digestfile /w/digest oci:/w/oci:shows "docker://$image"
rm -f /w/auth.json
echo "$image@$(cat /w/digest)" > /w/pushed
