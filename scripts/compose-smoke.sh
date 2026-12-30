#!/usr/bin/env bash
# compose-smoke.sh — prove the documented container path works, in one command.
#
#   bash scripts/compose-smoke.sh
#
# Requires: docker with the compose v2 plugin, a reachable daemon, and the
# repository checked out (the image is built from the repo Dockerfile).
#
# What it checks, and why no Soulseek account is needed:
#   1. `docker compose build` — the Dockerfile still builds;
#   2. image metadata — runs as uid 10001 (`slskrd`), keeps the /healthz
#      HEALTHCHECK, entrypoint is /usr/local/bin/slskrd;
#   3. `slskrd reset-password` inside the container — the one code path that
#      works without the network. It proves the mounted config parses, the
#      state volume is writable by the unprivileged user, and the credentials
#      file lands with mode 0600;
#   4. a real `docker compose up` with `restart: no`, pointed at an unreachable
#      Soulseek server — asserts the *documented* failure mode: exit code 3
#      ("движок не стартовал"), no restart loop, and state.json already
#      persisted before the login attempt.
#
# What it cannot check without real Soulseek credentials: /api/status, /api/metrics,
# `/` (the web UI) and the rest of the HTTP surface. The daemon starts HTTP only
# after Engine::start() logs in (src/main.rs), and a rejected login is exit(3).
# Those endpoints stay covered by the Rust test suite, not by this smoke.
#
# Everything runs in a throwaway project (`slskrd-smoke-$$`) with its own port,
# volumes and temp directory; the trap removes all of it, pass or fail.

set -Eeuo pipefail

# ⛔ У Compose переменные окружения шелла приоритетнее `--env-file`: если у
# разработчика экспортированы SLSKRD_IMAGE или SLSKRD_MUSIC_DIR, смоук собирал
# не тот тег и монтировал НАСТОЯЩИЙ музыкальный каталог вместо пустого.
# Всё, кроме собственных SLSKRD_SMOKE_*, снимаем — фальшивые значения ниже
# должны быть единственным источником.
while IFS= read -r name; do
  case "$name" in
    SLSKRD_SMOKE_*) : ;;
    SLSKRD_*) unset "$name" ;;
  esac
done < <(compgen -e)

repo_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
# ⛔ Фиксированный тег `slskrd:compose-smoke` мог совпасть с чужим образом:
# скрипт перезаписывал его сборкой, а cleanup удалял. Теперь тег уникален для
# прогона, и образ удаляется только если он появился в этом прогоне.
image=${SLSKRD_SMOKE_IMAGE:-slskrd:compose-smoke-$$-$RANDOM}
image_pre_existing=
if docker image inspect "$image" >/dev/null 2>&1; then image_pre_existing=1; fi
project=${SLSKRD_SMOKE_PROJECT:-slskrd-smoke-$$}
workdir=$(mktemp -d "${TMPDIR:-/tmp}/slskrd-compose-smoke.XXXXXX")
started_at=$SECONDS
build_seconds=unknown
cid=

step() { printf '\n==> %s\n' "$*"; }

fail() {
  printf '\nFAIL: %s\n' "$*" >&2
  if [[ -n "$cid" ]]; then
    printf '\n--- container state ---\n' >&2
    docker inspect --format \
      'status={{.State.Status}} exit={{.State.ExitCode}} restarts={{.RestartCount}}' \
      "$cid" >&2 || true
    printf '\n--- container logs ---\n' >&2
    docker logs "$cid" >&2 || true
  fi
  exit 1
}

cleanup() {
  local rc=$?
  trap - EXIT INT TERM HUP
  if [[ -f "$workdir/compose.yaml" ]]; then
    docker compose -p "$project" -f "$workdir/compose.yaml" \
      --env-file "$workdir/.env" down -v --remove-orphans >/dev/null 2>&1 || true
  fi
  if [[ -n "$cid" ]]; then
    docker rm -f "$cid" >/dev/null 2>&1 || true
  fi
  if [[ -z "$image_pre_existing" ]]; then
    docker image rm -f "$image" >/dev/null 2>&1 || true
  fi
  rm -rf "$workdir"
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP

# A second file, not an edit of the copy: compose merges `-f` files, while a
# duplicated top-level `services:` key would be a conflict. The override exists
# because some hosts default their daemon to `log-driver: none` — there
# `docker logs` answers "configured logging driver does not support reading",
# and the smoke could not verify the documented failure message.
compose() {
  docker compose -p "$project" \
    -f "$workdir/compose.yaml" -f "$workdir/override.yaml" \
    --env-file "$workdir/.env" "$@"
}

# --- preflight -------------------------------------------------------------

step "preflight"
command -v docker >/dev/null 2>&1 || fail "docker is not installed"
docker info >/dev/null 2>&1 || fail "docker daemon is not reachable (check DOCKER_HOST)"
docker compose version >/dev/null 2>&1 || fail "the docker compose v2 plugin is not available"

# ⛔ Проверка занятого тега была только для дефолта: явный
# `SLSKRD_SMOKE_IMAGE` мог совпасть с рабочим образом, и `compose build`
# перетегировал его сборкой смоука (прежний образ уходил в dangling), а cleanup
# лишь не удалял чужое. Отказываемся, а не портим чужой тег.
if docker image inspect "$image" >/dev/null 2>&1; then
  if [[ -n "${SLSKRD_SMOKE_IMAGE:-}" ]]; then
    fail "тег '$image' уже существует: смоук перетегирует чужой образ — задайте свободный SLSKRD_SMOKE_IMAGE"
  fi
fi

# A free-ish port per run: two smokes on one host must not fight over 5030.
port=${SLSKRD_SMOKE_PORT:-$((20000 + RANDOM % 20000))}
cp "$repo_root/examples/compose.yaml" "$workdir/compose.yaml"
cat > "$workdir/override.yaml" <<'YAML'
services:
  slskrd:
    logging:
      driver: json-file
      options:
        max-size: "1m"
YAML
mkdir -p "$workdir/music"

# The compose file is copied into the temp dir so its relative bind mounts
# (`./slskrd.toml`, `./music`) resolve there; the build context and the image
# tag are absolute and come from here. Credentials are fake on purpose.
cat >"$workdir/.env" <<EOF
SLSKRD_PASSWORD=compose-smoke-not-a-real-password
SLSKRD_API_TOKEN=compose-smoke-token
SLSKRD_WEB_USERNAME=compose-smoke
SLSKRD_WEB_PASSWORD=compose-smoke-not-a-real-password
SLSKRD_BUILD_CONTEXT=$repo_root
SLSKRD_IMAGE=$image
SLSKRD_RESTART=no
SLSKRD_HTTP_PORT=$port
SLSKRD_MUSIC_DIR=$workdir/music
EOF

# Config for both container runs. `server_address` points at a closed port on
# loopback: the failure is deterministic and never touches the real Soulseek
# network, so the smoke cannot go red because a third party is slow.
# `listen_port = 0` disables the peer listener (no port 2234 in CI).
cat >"$workdir/slskrd.toml" <<'EOF'
http_bind = "0.0.0.0:5030"
server_address = "127.0.0.1:1"
listen_port = 0
username = "compose-smoke"
download_dir = "/srv/slskrd/downloads"
state_dir = "/var/lib/slskrd"
share_dirs = []
max_active_downloads = 1
EOF

# --- 1. build --------------------------------------------------------------

step "build $image from the repository Dockerfile"
build_started=$SECONDS
compose build slskrd || fail "docker compose build failed"
build_seconds=$((SECONDS - build_started))
printf 'build: %ss\n' "$build_seconds"

# --- 2. image contract -----------------------------------------------------

step "image contract"
user=$(docker image inspect --format '{{.Config.User}}' "$image")
[[ "$user" == "slskrd" ]] \
  || fail "image must run as the unprivileged user 'slskrd', got '$user'"
# ⛔ Имя пользователя ничего не говорит о uid: USER slskrd с uid 10002 прошёл
# бы проверку. Заявлен именно 10001.
uid=$(docker run --rm --entrypoint id "$image" -u 2>/dev/null || true)
[[ "$uid" == "10001" ]] \
  || fail "image must run as uid 10001, got '$uid'"

healthcheck=$(docker image inspect --format '{{.Config.Healthcheck.Test}}' "$image")
[[ "$healthcheck" == *"/healthz"* ]] \
  || fail "image lost the /healthz HEALTHCHECK, got '$healthcheck'"

entrypoint=$(docker image inspect --format '{{index .Config.Entrypoint 0}}' "$image")
[[ "$entrypoint" == "/usr/local/bin/slskrd" ]] \
  || fail "unexpected entrypoint '$entrypoint'"
printf 'user: %s\nhealthcheck: %s\nentrypoint: %s\n' "$user" "$healthcheck" "$entrypoint"

# --- 3. offline entry point ------------------------------------------------

step "reset-password inside the container (works without the network)"
if ! compose run --rm -T slskrd reset-password /etc/slskrd/slskrd.toml \
    >"$workdir/reset.log" 2>&1; then
  cat "$workdir/reset.log" >&2
  fail "reset-password exited non-zero"
fi
grep -q 'Новый пароль веб-морды' "$workdir/reset.log" \
  || fail "reset-password printed no password line"
grep -q 'Логин: admin' "$workdir/reset.log" \
  || fail "reset-password printed no login line"
printf 'reset-password: exit 0, password and login printed\n'

# It must have written the credentials into the *volume*, as uid 10001, 0600.
state_volume="${project}_slskrd-state"
docker run --rm --entrypoint sh -v "$state_volume:/state:ro" "$image" -c \
  'test -s /state/web_auth.json && test "$(stat -c %a /state/web_auth.json)" = 600' \
  || fail "no 0600 state/web_auth.json in the state volume after reset-password"
printf 'state volume: web_auth.json present, mode 0600\n'

# --- 4. compose up: documented failure mode without a Soulseek session -----

step "compose up with restart: no and an unreachable Soulseek server"
compose up -d --no-build slskrd >/dev/null || fail "docker compose up failed"
cid=$(compose ps -aq slskrd)
[[ -n "$cid" ]] || fail "compose created no container"
# ⛔ `compose ps -aq` мог отдать несколько id (остаток прошлого прогона, ручной
# запуск): `docker inspect`/`logs` получали несколько аргументов и падали,
# маскируя исходную причину.
if [[ $(wc -l <<<"$cid") -ne 1 ]]; then
  fail "compose ps вернул несколько контейнеров сервиса: $(tr '\n' ' ' <<<"$cid")"
fi

deadline=$((SECONDS + 90))
while :; do
  status=$(docker inspect --format '{{.State.Status}}' "$cid" 2>/dev/null || echo missing)
  [[ "$status" == "exited" ]] && break
  (( SECONDS < deadline )) || fail "container did not exit within 90s (status=$status)"
  sleep 1
done

exit_code=$(docker inspect --format '{{.State.ExitCode}}' "$cid")
restarts=$(docker inspect --format '{{.RestartCount}}' "$cid")
[[ "$exit_code" == "3" ]] \
  || fail "expected exit 3 (Engine::start failed), got $exit_code"
[[ "$restarts" == "0" ]] \
  || fail "restart: no must not restart the container, RestartCount=$restarts"

logs=$(docker logs "$cid" 2>&1 || true)
# ⛔ Текст сообщения — не контракт: он может измениться или быть переведён, и
# тогда smoke падал бы на исправном демоне. Жёстко требуем то, что от языка не
# зависит (адрес сервера), а формулировку проверяем мягко.
grep -q '127\.0\.0\.1:1' <<<"$logs" \
  || fail "log does not name the unreachable server (127.0.0.1:1)"
grep -q 'движок не стартовал' <<<"$logs" \
  || printf 'warning: engine-start message text changed; exit 3 + address still prove the path\n' >&2
printf 'container: exit 3, restarts 0, engine start failure logged\n'

# state.json is written before connect/login, so the failed start still proves
# persistence works in the volume. `docker cp` rather than `compose cp`: it
# works on a stopped container without resolving the compose project.
if ! docker cp "$cid:/var/lib/slskrd/state.json" "$workdir/state.json" >/dev/null 2>&1; then
  printf '\n--- volume contents (diagnostic) ---\n' >&2
  docker cp "$cid:/var/lib/slskrd" "$workdir/state-dir" >/dev/null 2>&1 || true
  ls -la "$workdir/state-dir" >&2 2>/dev/null || printf 'docker cp of the state dir also failed\n' >&2
  docker inspect --format 'mounts={{range .Mounts}}{{.Type}} {{.Name}}/{{.Source}} -> {{.Destination}}; {{end}}' "$cid" >&2 || true
  fail "state.json was not persisted before the login attempt"
fi
if command -v python3 >/dev/null 2>&1; then
  python3 - "$workdir/state.json" <<'PY' || fail "state.json is not the expected snapshot"
import json, sys
data = json.load(open(sys.argv[1], encoding="utf-8"))
missing = [key for key in ("downloads", "pending") if key not in data]
if missing:
    raise SystemExit(f"missing keys: {missing}")
PY
else
  if ! grep -q '"downloads"' "$workdir/state.json" \
      || ! grep -q '"pending"' "$workdir/state.json"; then
    fail "state.json is not the expected snapshot"
  fi
fi
printf 'state volume: state.json persisted and valid\n'

# --- done ------------------------------------------------------------------

step "PASS"
printf 'build %ss, total %ss\n' "$build_seconds" "$((SECONDS - started_at))"
