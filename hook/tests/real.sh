#!/bin/sh
# Whole path on a real Docker (used by CI; it creates and deletes its own containers):
#   sh hook/tests/real.sh <branch pushed to GitHub>
set -eu
branch=$1
here=$(cd "$(dirname "$0")/.." && pwd)
dir=/opt/roselet-hook-test
name=roselet-hook-test
stack=roselet-hook-try
address=http://127.0.0.1:18480
plain=roselet-hook-plain
registry=roselet-hook-registry
sshd=roselet-hook-sshd
network=roselet-hook-net
picture=127.0.0.1:15000/try:latest

clean() {
    docker rm -f "$stack-web-1" "$plain-web-1" "$plain-off-1" "$registry" "$sshd" "$name" \
        >/dev/null 2>&1 || true
    docker network rm "${stack}_default" "${plain}_default" "$network" >/dev/null 2>&1 || true
    docker run --rm -v /opt:/opt busybox:1.37 rm -rf "$dir" || true
}
# What went wrong is shown on the page of the run, readable without an account.
explain() {
    for container in "$name" "$sshd"; do
        docker logs "$container" 2>&1 | tail -n 15 | sed "s/^/$container: /" || true
    done
    { cat "$log"; docker logs "$name" 2>&1; docker logs "$sshd" 2>&1; } | tail -n 40 |
        sed 's/%/%25/g' | awk '{ printf "%s%%0A", $0 } END { print "" }' | sed 's/^/::error::/'
}
log=$(mktemp)
trap 'status=$?; [ $status = 0 ] || explain; clean; exit $status' EXIT
step() { echo "== $1" | tee -a "$log"; }
fail() { echo "FAILED: $1" | tee -a "$log"; exit 1; }
hook() { docker exec "$name" roselet-hook "$@"; }

# finished <stack>: waits for the end of its last deployment.
finished() {
    for _ in $(seq 60); do
        case $(hook runs "$1") in
            *'"state":"running"'* | *'"waiting":true'* | *'"runs":[]'*) sleep 2 ;;
            *) break ;;
        esac
    done
    hook runs "$1" | grep -o '"state":"[a-z]*"' | head -1 | grep -q done || {
        hook runs "$1" | tee -a "$log"
        fail "deployment of $1"
    }
}

clean
docker build -t roselet-hook:test "$here"
docker network create "$network"
docker run -d --name "$name" --network "$network" --restart unless-stopped --security-opt label=disable \
    -e ROSELET_HOOK_DIR="$dir" -e ROSELET_HOOK_IMAGE=roselet-hook:test -v "$dir:$dir" -v /var/run/docker.sock:/var/run/docker.sock \
    -p 127.0.0.1:18480:8480 roselet-hook:test
sleep 2
hook health

# Like the plugin: through the Docker API, with a terminal, one line of JSON comes back.
api() { curl -s --unix-socket /var/run/docker.sock -H 'Content-Type: application/json' -d "$2" "http://docker$1"; }
exec=$(api "/containers/$name/exec" '{"AttachStdout":true,"AttachStderr":true,"Tty":true,"Cmd":["roselet-hook","list"]}' |
    sed -n 's/.*"Id":"\([0-9a-f]*\)".*/\1/p')
answer=$(api "/exec/$exec/start" '{"Detach":false,"Tty":true}' | tr -d '\r')
case $answer in
    '{'*'"stacks":[]'*'}') ;;
    *) fail "answer through the API: $answer" ;;
esac

step "public repository"
settings='{"project":"'$stack'","repo":"https://github.com/hermash-git/sshrust-docker","branch":"'$branch'","files":["hook/tests/stack/compose.yaml"],"env":"MESSAGE=hello\n"}'
secret=$(docker exec -e ROSELET_HOOK_INPUT="$settings" "$name" roselet-hook set |
    sed -n 's/.*"secret":"\([0-9a-f]*\)".*/\1/p')
[ ${#secret} = 64 ] || fail "no secret"

# send <secret>: prints the HTTP status.
send() {
    body='{"ref":"refs/heads/'$branch'"}'
    hash=$(printf %s "$body" | openssl dgst -sha256 -hmac "$1" | sed 's/.* //')
    curl -s -o /dev/null -w '%{http_code}' -H 'Content-Type: application/json' \
        -H 'X-GitHub-Event: push' -H "X-Hub-Signature-256: sha256=$hash" \
        --data-raw "$body" "$address/any/path?app=roselet"
}
[ "$(send wrong)" = 403 ] || fail "a wrong secret was accepted"
[ "$(send "$secret")" = 202 ] || fail "the webhook was refused"

finished "$stack"
page=$(docker exec "$stack-web-1" cat /www/index.html) || fail "the stack does not run"
[ "$page" = "deployed by roselet-hook" ] || fail "relative folder: $page"
message=$(docker exec "$stack-web-1" printenv MESSAGE)
[ "$message" = hello ] || fail ".env: $message"
docker compose ls | grep -q "$dir/stacks/$stack/hook/tests/stack/compose.yaml" || fail "compose ls"
# A private repository, read over SSH from a real server with the key of the stack.
step "private repository"
settings='{"project":"'$stack'","repo":"ssh://git@'$sshd'/srv/try.git","branch":"main","files":["compose.yaml"]}'
key=$(docker exec -e ROSELET_HOOK_INPUT="$settings" "$name" roselet-hook set |
    sed -n 's/.*"key":"\(ssh-ed25519 [^"]*\)".*/\1/p')
[ -n "$key" ] || fail "no public key"
docker run -d --name "$sshd" --network "$network" -e KEY="$key" alpine:3.22 sh -ec '
    apk add -q git openssh-server
    adduser -D -s /bin/sh git && passwd -u git
    ssh-keygen -A
    git init -q -b main /tmp/try && cd /tmp/try
    printf "services:\n  web:\n    image: busybox:1.37\n    command: sleep 9999\n    init: true\n" > compose.yaml
    git add -A && git -c user.name=t -c user.email=t@example.org commit -q -m private
    git clone -q --bare /tmp/try /srv/try.git && chown -R git /srv/try.git
    mkdir -m 700 /home/git/.ssh && echo "$KEY" > /home/git/.ssh/authorized_keys
    chown -R git /home/git/.ssh && chmod 600 /home/git/.ssh/authorized_keys
    exec /usr/sbin/sshd -D -e'
for _ in $(seq 30); do
    docker logs "$sshd" 2>&1 | grep -q 'Server listening' && break
    sleep 2
done
hook deploy "$stack"
finished "$stack"
hook runs "$stack" | grep -q '"subject":"private"' || fail "private repository"

# GitLab sends the secret itself.
step "GitLab"
code=$(curl -s -o /dev/null -w '%{http_code}' -H 'X-Gitlab-Event: Push Hook' \
    -H "X-Gitlab-Token: $secret" --data-raw '{"ref":"refs/heads/main"}' "$address/")
[ "$code" = 202 ] || fail "GitLab: $code"

# A stack without a repository: only its images are updated, and only what runs is replaced.
step "images: registry"
docker run -d --name "$registry" -p 127.0.0.1:15000:5000 registry:2
publish() {
    printf 'FROM busybox:1.37\nENV VERSION=%s\nCMD ["sleep", "9999"]\n' "$1" |
        docker build -q -t "$picture" -
    docker push -q "$picture"
}
sleep 2
publish 1
docker run --rm -i -v "$dir:$dir" busybox:1.37 sh -c \
    'mkdir -p "$1/a b/conf" && cat > "$1/a b/compose.yaml" && echo TAG=latest > "$1/a b/.env" && echo here > "$1/a b/conf/x"' \
    sh "$dir" <<EOF
services:
  web:
    image: 127.0.0.1:15000/try:\${TAG}
    init: true
    volumes: ["./conf:/conf:ro"]
  off:
    image: 127.0.0.1:15000/try:\${TAG}
EOF
helper() {
    docker run --rm -v "$dir:$dir" -v /var/run/docker.sock:/var/run/docker.sock \
        --entrypoint docker roselet-hook:test compose -p "$plain" -f "$dir/a b/compose.yaml" "$@"
}
step "images: stack"
helper up -d 2>&1 | tee -a "$log"
helper stop off
step "images: link"
link() {
    docker exec -e ROSELET_HOOK_INPUT='{"project":"'$plain'","repo":"","branch":"","images":true,"files":["'"$1"'"]}' \
        "$name" roselet-hook set || true
}
case $(link "$dir/nowhere/compose.yaml") in
    *'"missing"'*) ;;
    *) fail "a missing file was accepted" ;;
esac
secret=$(link "$dir/a b/compose.yaml" | sed -n 's/.*"secret":"\([0-9a-f]*\)".*/\1/p')
[ ${#secret} = 64 ] || fail "no secret for the images"
step "images: nothing new"
before=$(docker inspect -f '{{.Id}}' "$plain-web-1")
hook deploy "$plain"
finished "$plain"
[ "$(docker inspect -f '{{.Id}}' "$plain-web-1")" = "$before" ] || fail "replaced for nothing"
step "images: new version"
publish 2
code=$(curl -s -o /dev/null -w '%{http_code}' -X POST "$address/x?app=roselet&key=$secret")
[ "$code" = 202 ] || fail "simple call: $code"
finished "$plain"
[ "$(docker exec "$plain-web-1" printenv VERSION)" = 2 ] || fail "the image was not updated"
[ "$(docker exec "$plain-web-1" cat /conf/x)" = here ] || fail "relative folder lost"
[ "$(docker inspect -f '{{.State.Running}}' "$plain-off-1")" = false ] || fail "a stopped service was started"
echo "OK"
