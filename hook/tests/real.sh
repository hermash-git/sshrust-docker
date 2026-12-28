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

clean() {
    docker rm -f "$stack-web-1" "$name" >/dev/null 2>&1 || true
    docker network rm "${stack}_default" >/dev/null 2>&1 || true
    docker run --rm -v /opt:/opt busybox:1.37 rm -rf "$dir" || true
}
trap 'status=$?; [ $status = 0 ] || docker logs "$name" || true; clean; exit $status' EXIT
fail() { echo "FAILED: $1"; exit 1; }
hook() { docker exec "$name" roselet-hook "$@"; }

clean
docker build -t roselet-hook:test "$here"
docker run -d --name "$name" --restart unless-stopped --security-opt label=disable \
    -e ROSELET_HOOK_DIR="$dir" -v "$dir:$dir" -v /var/run/docker.sock:/var/run/docker.sock \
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

for _ in $(seq 60); do
    hook list | grep -q '"state":"done"' && break
    hook list | grep -q '"state":"failed"' && { hook runs "$stack"; fail "deployment"; }
    sleep 2
done
page=$(docker exec "$stack-web-1" cat /www/index.html) || fail "the stack does not run"
[ "$page" = "deployed by roselet-hook" ] || fail "relative folder: $page"
message=$(docker exec "$stack-web-1" printenv MESSAGE)
[ "$message" = hello ] || fail ".env: $message"
docker compose ls | grep -q "$dir/stacks/$stack/hook/tests/stack/compose.yaml" || fail "compose ls"
echo "OK"
