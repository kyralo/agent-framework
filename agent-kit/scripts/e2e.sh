#!/usr/bin/env bash
# 端到端：Java 是启动入口，拉起 Rust 基座，经消息管线联调。
# 需要 cargo、JDK 17+；有 mvn 用 mvn，否则用 JACKSON_DIR（默认 /usr/share/java）下的 jackson jar。
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

echo "==> build base (Rust)"
(cd core && cargo build --quiet)
BASE="$ROOT/core/target/debug/agent-kit"

echo "==> build sdk (Java)"
OUT="$ROOT/sdk-java/target/classes"
mkdir -p "$OUT"
if command -v mvn >/dev/null 2>&1; then
  (cd sdk-java && mvn -q -DskipTests package dependency:build-classpath -Dmdep.outputFile=target/cp.txt)
  CP="$OUT:$(cat sdk-java/target/cp.txt)"
else
  JD="${JACKSON_DIR:-/usr/share/java}"
  JARS="$JD/jackson-core.jar:$JD/jackson-databind.jar:$JD/jackson-annotations.jar"
  javac --release 17 -cp "$JARS" -d "$OUT" $(find sdk-java/src/main/java -name '*.java')
  CP="$OUT:$JARS"
fi
JAVA_APP=(java "-Dagentkit.base=$BASE" "-Dagentkit.manifest=$ROOT/manifest.json" -cp "$CP" com.agentkit.sdk.demo.DemoApp)

fail() { echo "FAIL: $*" >&2; exit 1; }
alive() { local s; s="$(ps -o stat= -p "$1" 2>/dev/null | tr -d ' ')"; [[ -n "$s" && "$s" != Z* ]]; }

echo "==> case 1: Java 入口拉起基座；Java 模型层 + Java 工具；同一入口连续两个任务"
OUT1="$("${JAVA_APP[@]}" "greet Alice" "ping" 2>/dev/null)"
echo "$OUT1"
grep -q "tool said: Hello, Alice! (from Java)" <<<"$OUT1" || fail "greet answer missing"
grep -q "\[java-llm\] echo: ping" <<<"$OUT1" || fail "ping answer missing"

echo "==> case 2: 正常退出后基座子进程已回收"
PID1="$(sed -n 's/^BASE_PID=//p' <<<"$OUT1")"
sleep 0.5
alive "$PID1" && fail "base $PID1 still running after Java exited"

echo "==> case 3: delegate 子运行（worker profile，独立上下文，只返回最终答案）"
OUT3="$("${JAVA_APP[@]}" "delegate hello" 2>/dev/null)"
echo "$OUT3"
grep -q "CHILD_RUNS=1" <<<"$OUT3" || fail "expected exactly one child run"
grep -q "\[java-llm\] tool said: \[java-llm\] echo: hello" <<<"$OUT3" || fail "delegate answer missing"

echo "==> case 4: 写类工具使运行挂起，入口批准后继续；工具恰好执行一次"
OUT4="$("${JAVA_APP[@]}" "save hello" 2>/dev/null)"
echo "$OUT4"
grep -q "SUSPENDED: tool 'save_note' wants to write" <<<"$OUT4" || fail "run should suspend for approval"
grep -q "tool said: saved note: hello (key=r-" <<<"$OUT4" || fail "approved run should finish with the tool result"
[[ "$(grep -c 'saved note: hello' <<<"$OUT4")" == "1" ]] || fail "tool must run exactly once"

echo "==> case 5: 入口拒绝审批，工具不执行，运行照常结束"
OUT5="$("${JAVA_APP[@]}" "save hello" --deny 2>/dev/null)"
echo "$OUT5"
grep -q "SUSPENDED:" <<<"$OUT5" || fail "run should suspend"
grep -q "tool said: not approved by user" <<<"$OUT5" || fail "denied run should report not approved"
grep -q "saved note" <<<"$OUT5" && fail "tool must not run when denied"

echo "==> case 6: 同一会话的多个任务共享会话草稿区"
OUT6="$("${JAVA_APP[@]}" "ping" "ping again" --same-session 2>/dev/null)"
echo "$OUT6"
grep -q "SESSIONS=1" <<<"$OUT6" || fail "both tasks should share one session"
grep -q 'SCRATCH={"tasks_done":2}' <<<"$OUT6" || fail "scratch roundtrip failed"

echo "==> case 7: Java 被 kill -9，基座自行退出（不留孤儿）"
HOLD_LOG="$(mktemp)"
"${JAVA_APP[@]}" "ping" --hold >"$HOLD_LOG" 2>/dev/null &
JPID=$!
for _ in $(seq 1 100); do grep -q HOLDING "$HOLD_LOG" 2>/dev/null && break; sleep 0.1; done
grep -q HOLDING "$HOLD_LOG" || fail "java app did not reach HOLDING"
PID2="$(sed -n 's/^BASE_PID=//p' "$HOLD_LOG")"
alive "$PID2" || fail "base should be running while Java holds"
kill -9 "$JPID"
for _ in $(seq 1 50); do alive "$PID2" || break; sleep 0.1; done
alive "$PID2" && fail "base $PID2 survived kill -9 of its parent"
rm -f "$HOLD_LOG"

echo "==> case 8: 没有 Java 时，纯 Rust 内置实现仍可独立运行"
"$BASE" run "hello" --manifest manifest.minimal.json --expect "echo: hello" 2>/dev/null

echo "==> case 9: Python 入口拉起基座；Python 模型层 + 工具；挂起批准；流式增量"
if command -v python3 >/dev/null 2>&1; then
  OUT9="$(AGENT_KIT_BASE="$BASE" python3 sdk-python/demo/demo_app.py --manifest manifest.py.json "greet Alice" "save hello" 2>/dev/null)"
  echo "$OUT9"
  grep -q "tool said: Hello, Alice! (from Python)" <<<"$OUT9" || fail "python greet answer missing"
  grep -q "SUSPENDED: tool 'save_note' wants to write" <<<"$OUT9" || fail "python run should suspend for approval"
  grep -q "tool said: saved note: hello (key=r-" <<<"$OUT9" || fail "approved python run should finish with the tool result"
  grep -q "DELTAS=" <<<"$OUT9" || fail "streaming llm.delta should surface in events"
  PID9="$(sed -n 's/^BASE_PID=//p' <<<"$OUT9")"
  sleep 0.5
  alive "$PID9" && fail "base $PID9 still running after Python exited"
else
  echo "skip: python3 not found"
fi

echo "==> case 10: TypeScript 入口拉起基座；TypeScript 模型层 + 工具"
if command -v node >/dev/null 2>&1; then
  if [ ! -d sdk-typescript/node_modules ] || [ ! -f sdk-typescript/dist/demo/demo-app.js ]; then
    (cd sdk-typescript && npm install --no-fund --no-audit --silent && npm run build --silent)
  fi
  OUT10="$(AGENT_KIT_BASE="$BASE" node sdk-typescript/dist/demo/demo-app.js --manifest manifest.ts.json "greet Alice" "save hello" 2>/dev/null)"
  echo "$OUT10"
  grep -q "tool said: Hello, Alice! (from TypeScript)" <<<"$OUT10" || fail "typescript greet answer missing"
  grep -q "SUSPENDED: tool 'save_note' wants to write" <<<"$OUT10" || fail "typescript run should suspend for approval"
  grep -q "tool said: saved note: hello (key=r-" <<<"$OUT10" || fail "approved typescript run should finish with the tool result"
  grep -q "DELTAS=" <<<"$OUT10" || fail "streaming llm.delta should surface in events"
  PID10="$(sed -n 's/^BASE_PID=//p' <<<"$OUT10")"
  sleep 0.5
  alive "$PID10" && fail "base $PID10 still running after Node exited"
else
  echo "skip: node not found"
fi

echo "==> case 11: 四范式流水线（Python）：Planning → Tool Use → Multi-agent → Reflection"
if command -v python3 >/dev/null 2>&1; then
  OUT11="$(AGENT_KIT_BASE="$BASE" python3 sdk-python/demo/paradigm_app.py --manifest manifest.paradigm-py.json 2>/dev/null)"
  echo "$OUT11" | grep -q "PIPELINE_PLAN" || fail "paradigm pipeline should plan"
  echo "$OUT11" | grep -q "PIPELINE_DELEGATE.*checker" || fail "paradigm should delegate to checker"
  echo "$OUT11" | grep -q "PIPELINE_TEAM_NOTE" || fail "checker should share via team_note"
  echo "$OUT11" | grep -q "PIPELINE_REVIEW.*passed=[Ff]alse" || fail "first review should be rejected"
  echo "$OUT11" | grep -q "PIPELINE_REVIEW.*passed=[Tt]rue" || fail "second review should pass"
  echo "$OUT11" | grep -q "ANSWER: SPEC v2" || fail "final answer should be revised v2"
else
  echo "skip: python3 not found"
fi

echo "==> case 12: 四范式流水线（TypeScript）"
if command -v node >/dev/null 2>&1; then
  [ -f sdk-typescript/dist/demo/paradigm-app.js ] || (cd sdk-typescript && npm run build --silent)
  OUT12="$(AGENT_KIT_BASE="$BASE" node sdk-typescript/dist/demo/paradigm-app.js --manifest manifest.paradigm-ts.json 2>/dev/null)"
  echo "$OUT12" | grep -q "PIPELINE_PLAN" || fail "ts paradigm pipeline should plan"
  echo "$OUT12" | grep -q "PIPELINE_REVIEW.*passed=[Tt]rue" || fail "ts review should eventually pass"
  echo "$OUT12" | grep -q "ANSWER: SPEC v2" || fail "ts final answer should be v2"
else
  echo "skip: node not found"
fi

echo "==> case 13: hook 载荷中文截断（UTF-8 边界回归）"
if command -v python3 >/dev/null 2>&1; then
  AGENT_KIT_BASE="$BASE" python3 scripts/check_hook_cjk.py | tail -1 || fail "hook CJK preview regression"
else
  echo "skip: python3 not found"
fi

echo "==> e2e passed"
