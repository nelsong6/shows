#!/bin/bash
# release/image.sh <commit> <version, as v0.1.0>: makes the service's container image from
# that commit in a pod of the home cluster, tests it there, pushes it to Forgejo's registry
# and pins it in k8s/deployment.yaml here. Committing and pushing that to main deploys it.
# Nothing is left on this PC. Needs `ssh cluster` and cargo.
set -euo pipefail
cd "$(dirname "$0")/.."
commit=$(git rev-parse --verify "${1:?which commit}^{commit}") version=${2:?which version}
[[ $version =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "no version: $version" >&2; exit 2; }
image=forgejo.romaine.life/shows-images/shows:$version
work=$(mktemp -d)
k() { ssh cluster "sudo -n k3s kubectl -n shows $*"; }
trap 'rm -rf "$work"' EXIT

mkdir "$work/src"
git archive "$commit" Cargo.toml Cargo.lock core server desktop release | tar -x -C "$work/src"
echo "$image" > "$work/image"
(cd "$work/src" && cargo vendor --locked "$work/vendor" 2> /dev/null) | sed "s#$work/vendor#/w/vendor#" > "$work/config.toml"
k create -f - < release/image-pod.yaml > /dev/null # fails while somebody else makes one
trap 'rm -rf "$work"; k delete pod image --now --ignore-not-found > /dev/null' EXIT
k wait --for=condition=Ready pod/image --timeout=120s > /dev/null
tar -C "$work" -czf "$work/in.tgz" src vendor image config.toml
# In pieces, since the cluster ends a long stream partway; each is there whole or sent again.
split -b 8M "$work/in.tgz" "$work/piece."
for piece in "$work"/piece.*; do
  sum=$(sha256sum < "$piece") to=/w/${piece##*/}
  for try in 1 2 3 4; do
    k exec -i image -- sh -c "'cat > $to && sha256sum < $to'" < "$piece" 2> /dev/null | grep -qxF "$sum" && break
    [ "$try" -lt 4 ] || { echo "the pod didn't get ${piece##*/}" >&2; exit 1; }
  done
done
# The pod starts on /w/given.
k exec image -- sh -c "'cat /w/piece.* | tar -C /w -xzf - && rm /w/piece.* && touch /w/given'"
until ended=$(k exec image -- cat /w/ended 2> /dev/null); do sleep 5; done
if [ "$ended" != 0 ]; then
  k exec image -- tail -n 40 /w/log >&2
  exit 1
fi
k exec image -- grep "'^test result'" /w/log
pushed=$(k exec image -- cat /w/pushed)
sed -i "s#^\( *image: \).*#\1$pushed#" k8s/deployment.yaml
echo "$pushed"
