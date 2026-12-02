#!/usr/bin/env bash
# Headless Android AVD (platform-tools + CDP) E2E user emulation script for n²sac.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
AVD_NAME="${2:-medium_phone}"
EMULATOR_BIN="${ANDROID_EMULATOR_BIN:-$HOME/.android/sdk/emulator/emulator}"
HMR_PORT="${HMR_PORT:-5173}"
API_PORT="${API_PORT:-18080}"
CDP_PORT="${CDP_PORT:-9333}"
PG_CONTAINER="${PG_CONTAINER:-n2sac-dev-pg}"

log() { printf '\033[1;36m▸ %s\033[0m\n' "$*"; }

boot_avd() {
  if ! adb devices | awk 'NR>1 && $2=="device" {found=1} END{exit !found}'; then
    log "Iniciando emulador Android ($AVD_NAME) em modo headless..."
    setsid nohup "$EMULATOR_BIN" -avd "$AVD_NAME" \
      -no-window -no-audio -no-boot-anim -gpu swiftshader_indirect -no-snapshot-save \
      </dev/null >/tmp/n2sac-avd.log 2>&1 &
    adb wait-for-device
    for _ in $(seq 1 90); do
      if [ "$(adb shell getprop sys.boot_completed 2>/dev/null | tr -d '\r')" = "1" ]; then
        break
      fi
      sleep 1
    done
  else
    log "Dispositivo/emulador ADB já conectado."
  fi

  adb reverse "tcp:$HMR_PORT" "tcp:$HMR_PORT" >/dev/null
  adb reverse "tcp:$API_PORT" "tcp:$API_PORT" >/dev/null
  log "adb reverse configurado: $HMR_PORT (web) e $API_PORT (API)."

  # Skip Chrome First-Run Experience on fresh emulators
  adb shell "echo '_ --disable-fre --no-default-browser-check --no-first-run' > /data/local/tmp/chrome-command-line" 2>/dev/null || true
  adb shell am start -n com.android.chrome/com.google.android.apps.chrome.Main \
    -a android.intent.action.VIEW -d "http://localhost:$HMR_PORT/" >/dev/null
  sleep 3
  adb forward "tcp:$CDP_PORT" localabstract:chrome_devtools_remote >/dev/null
  log "Chrome aberto em http://localhost:$HMR_PORT/ e CDP encaminhado na porta $CDP_PORT."
}

run_e2e() {
  local user_name="${1:-voce}"
  local wait_bg_secs="${WAIT_BG_SECS:-35}"

  "$HERE/dev-server.sh" reset-telemetry
  log "Emulando sessão completa do usuário '$user_name' no Android..."

  CDP_PORT="$CDP_PORT" HMR_PORT="$HMR_PORT" node - <<'EOF'
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const cdpPort = process.env.CDP_PORT || '9333';
const hmrPort = process.env.HMR_PORT || '5173';

const pages = await (await fetch(`http://127.0.0.1:${cdpPort}/json`)).json();
const page = pages.find((p) => p.type === 'page' && p.url.includes(`localhost:${hmrPort}`));
if (!page) throw new Error(`Aba localhost:${hmrPort} não encontrada no Chrome do emulador.`);

const ws = new WebSocket(page.webSocketDebuggerUrl);
await new Promise((r) => ws.addEventListener('open', r));

let seq = 1;
const evalJs = (expression) => new Promise((resolve, reject) => {
  const id = seq++;
  const onMsg = (ev) => {
    const msg = JSON.parse(ev.data);
    if (msg.id === id) {
      ws.removeEventListener('message', onMsg);
      if (msg.result?.exceptionDetails) reject(new Error(JSON.stringify(msg.result.exceptionDetails)));
      else resolve(msg.result?.result?.value);
    }
  };
  ws.addEventListener('message', onMsg);
  ws.send(JSON.stringify({ id, method: 'Runtime.evaluate', params: { expression, returnByValue: true, awaitPromise: true } }));
});

const session = {
  account_id: 1,
  nsac_email: 'voce.teste@aluno.example',
  class_code: 'INI3',
  token: 'nsac_usr_' + 'a'.repeat(64),
  expires_at: new Date(Date.now() + 365 * 86400000).toISOString(),
};
const theme = {
  designSystem: 'material-you',
  mode: 'amoled',
  paletteStyle: 'expressive',
  presetId: 'aperture-purple',
  seedHex: '#7C4DFF',
  useSystemDynamicColor: false,
  autoCourseSeed: false,
  amoledInAdaptiveDark: true,
  stayDarkAtNight: true,
  contrastLevel: 0,
  iconShape: 'squircle',
  avatarShape: 'circle',
};

await evalJs(`
  localStorage.setItem("nsac_expressive_session_v2", ${JSON.stringify(JSON.stringify(session))});
  localStorage.setItem("n2sac_telemetry_consent_v1", "granted");
  localStorage.setItem("nsac_design_system_theme_v4", ${JSON.stringify(JSON.stringify(theme))});
  localStorage.setItem("nsac_user_customized_theme_v1", "1");
  localStorage.removeItem("nsac_survey_answered_pulse_2026_design_v1");
  localStorage.removeItem("nsac_survey_dismissed_pulse_2026_design_v1");
  localStorage.removeItem("n2sac_usage_buffer_v1");
  location.reload();
  "ok"
`);
await sleep(3500);

// Answer Quick Survey
await evalJs(`[...document.querySelectorAll("button")].find(b => b.textContent?.trim() === "Responder")?.click(); "ok"`);
await sleep(500);
for (const label of ['Muito satisfeito', 'Satisfeito', 'Muito satisfeito', 'Médio', 'Satisfeito', 'Muito satisfeito']) {
  await evalJs(`[...document.querySelectorAll("[role=radio]")].find(r => r.textContent?.trim() === ${JSON.stringify(label)})?.click(); "ok"`);
  await sleep(320);
}
await sleep(250);
await evalJs(`
  [...document.querySelectorAll("button")].find(b => b.textContent?.includes("Uso sempre o Material You"))?.click();
  const ta = document.querySelector("#quick-survey-comment");
  if (ta) {
    Object.getOwnPropertyDescriptor(window.HTMLTextAreaElement.prototype, "value").set.call(ta, "Teste automatizado E2E no emulador Android");
    ta.dispatchEvent(new Event("input", { bubbles: true }));
  }
  [...document.querySelectorAll("button")].find(b => b.textContent?.includes("Enviar pesquisa"))?.click();
  "ok"
`);
await sleep(800);
await evalJs(`[...document.querySelectorAll("button")].find(b => b.textContent?.includes("Voltar para o app"))?.click(); "ok"`);
await sleep(500);

// Navigate tabs
for (const [label, ms] of [['Ranking', 1800], ['Frequência', 1500], ['Perfil', 1800]]) {
  await evalJs(`[...document.querySelectorAll("button, [role=tab]")].find(b => b.textContent?.trim() === ${JSON.stringify(label)})?.click(); "ok"`);
  await sleep(ms);
}

// Simulate push notification opens
await evalJs(`
  window.dispatchEvent(new CustomEvent("n2sac:app-push", { detail: { kind: "grade_update", title: "Nota nova", body: "Física: 9.0" } }));
  window.dispatchEvent(new CustomEvent("n2sac:app-push-open", { detail: { kind: "grade_update", title: "Nota nova", body: "Física: 9.0", highlights: [] } }));
  window.dispatchEvent(new CustomEvent("n2sac:app-push-open", { detail: { kind: "dev_announcement", title: "Update", body: "Novidades" } }));
  window.dispatchEvent(new CustomEvent("n2sac:social-push", { detail: { kind: "chat_message", actorId: 2, actorLabel: "Bruno Lima", title: "Bruno Lima", body: "Oi" } }));
  window.dispatchEvent(new CustomEvent("n2sac:social-push-open", { detail: { kind: "chat_message", actorId: 2, actorLabel: "Bruno Lima", title: "Bruno Lima", body: "Oi" } }));
  "ok"
`);
await sleep(1000);
ws.close();
console.log("Sessão emulada concluída.");
EOF

  log "Enviando app para segundo plano (KEYCODE_HOME) e aguardando ${wait_bg_secs}s..."
  adb shell input keyevent KEYCODE_HOME
  sleep "$wait_bg_secs"
  "$HERE/dev-server.sh" inspect
}

stop_avd() {
  adb emu kill >/dev/null 2>&1 || true
  log "Emulador Android encerrado."
}

case "${1:-}" in
  boot) boot_avd ;;
  run) run_e2e "${2:-voce}" ;;
  stop) stop_avd ;;
  full)
    boot_avd
    run_e2e "${2:-voce}"
    stop_avd
    ;;
  *)
    echo "Uso: $0 {boot [avd]|run [usuario]|stop|full [usuario]}"
    exit 1
    ;;
esac
