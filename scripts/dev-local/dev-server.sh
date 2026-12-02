#!/usr/bin/env bash
# Fast, non-destructive local dev helper for n²sac (API restart, Vite HMR, DB inspection).
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
BACK_DIR="$(cd "$HERE/../.." && pwd)"
FRONT_DIR="$(cd "$BACK_DIR/../front" && pwd)"
RUN_DIR="$HERE/.run"
mkdir -p "$RUN_DIR"

API_PORT="${API_PORT:-18080}"
HMR_PORT="${HMR_PORT:-5173}"
PG_CONTAINER="${PG_CONTAINER:-n2sac-dev-pg}"
DB_URL="${DATABASE_URL:-postgres://postgres:postgres@127.0.0.1:55433/n2sac_dev}"
API_PID_FILE="$RUN_DIR/nsac-server.pid"

log() { printf '\033[1;36m▸ %s\033[0m\n' "$*"; }

kill_port() {
  local port="$1"
  local pids=""
  if command -v lsof >/dev/null 2>&1; then
    pids="$(lsof -tiTCP:"$port" -sTCP:LISTEN 2>/dev/null || true)"
  elif command -v ss >/dev/null 2>&1; then
    pids="$(ss -tlnp "sport = :$port" 2>/dev/null | grep -oE 'pid=[0-9]+' | cut -d= -f2 | sort -u || true)"
  fi
  if [ -n "$pids" ]; then
    # shellcheck disable=SC2086
    kill $pids 2>/dev/null || true
    sleep 0.4
    # shellcheck disable=SC2086
    kill -9 $pids 2>/dev/null || true
  fi
}

restart_api() {
  log "Compilando nsac-server (--bin nsac-server)..."
  (cd "$BACK_DIR" && cargo build -q -p nsac-server --bin nsac-server)

  log "Reiniciando nsac-server na porta $API_PORT..."
  if [ -f "$API_PID_FILE" ]; then
    kill "$(cat "$API_PID_FILE")" 2>/dev/null || true
    rm -f "$API_PID_FILE"
  fi
  kill_port "$API_PORT"

  HTTP_BIND="127.0.0.1:$API_PORT" \
  RUST_LOG="${RUST_LOG:-info,sqlx=warn,tower_http=debug}" \
  DATABASE_URL="$DB_URL" \
  ENCRYPTION_KEY="${ENCRYPTION_KEY:-0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef}" \
  NSAC_BASE_URL="${NSAC_BASE_URL:-http://200.145.153.1/nsac}" \
  SENTINEL_ENABLED=false \
  FCM_ENABLED=false \
  CACHE_AUTH_TTL_SECS=0 \
  GOOGLE_OAUTH_CLIENT_ID="${GOOGLE_OAUTH_CLIENT_ID:-}" \
    setsid nohup "$BACK_DIR/target/debug/nsac-server" </dev/null >"$RUN_DIR/server.log" 2>&1 &
  echo $! >"$API_PID_FILE"

  for _ in $(seq 1 40); do
    if curl -sf "http://127.0.0.1:$API_PORT/api/v1/health" >/dev/null; then
      log "nsac-server saudável em http://127.0.0.1:$API_PORT (PID $(cat "$API_PID_FILE"))"
      return 0
    fi
    sleep 0.3
  done

  echo "Erro: nsac-server não subiu. Últimas linhas de $RUN_DIR/server.log:" >&2
  tail -n 30 "$RUN_DIR/server.log" >&2
  exit 1
}

start_hmr() {
  kill_port "$HMR_PORT"
  log "Iniciando Vite HMR em http://localhost:$HMR_PORT (API = http://localhost:$API_PORT)..."
  (cd "$FRONT_DIR" && VITE_API_BASE_URL="http://localhost:$API_PORT" \
    setsid nohup npm run dev -- --port "$HMR_PORT" --strictPort </dev/null >"$RUN_DIR/vite-hmr.log" 2>&1 &)
  for _ in $(seq 1 30); do
    if curl -sf "http://127.0.0.1:$HMR_PORT/" >/dev/null; then
      log "Vite HMR pronto em http://localhost:$HMR_PORT/"
      return 0
    fi
    sleep 0.3
  done
  echo "Erro: Vite HMR não respondeu. Veja $RUN_DIR/vite-hmr.log" >&2
  exit 1
}

inspect_db() {
  log "Últimos eventos de uso (telemetry_events WHERE event_type = 'usage'):"
  docker exec -i "$PG_CONTAINER" psql -U postgres -d n2sac_dev -c \
    "SELECT id, platform, app_version, created_at, jsonb_pretty(metrics_json) AS metrics FROM telemetry_events WHERE event_type = 'usage' ORDER BY id DESC LIMIT 3;"
  log "Últimas respostas da pesquisa (survey_responses):"
  docker exec -i "$PG_CONTAINER" psql -U postgres -d n2sac_dev -c \
    "SELECT id, survey_id, account_id, created_at, jsonb_pretty(answers_json) AS answers, jsonb_pretty(theme_json) AS theme, comment FROM survey_responses ORDER BY id DESC LIMIT 3;"
}

reset_telemetry() {
  docker exec -i "$PG_CONTAINER" psql -U postgres -d n2sac_dev -c \
    "DELETE FROM telemetry_events WHERE event_type = 'usage'; DELETE FROM survey_responses;"
  log "Tabelas de teste (usage + survey_responses) limpas."
}

case "${1:-}" in
  restart-api) restart_api ;;
  hmr) start_hmr ;;
  inspect) inspect_db ;;
  reset-telemetry) reset_telemetry ;;
  *)
    echo "Uso: $0 {restart-api|hmr|inspect|reset-telemetry}"
    exit 1
    ;;
esac
