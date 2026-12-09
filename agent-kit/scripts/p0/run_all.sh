#!/usr/bin/env bash
# P0-3 混沌演练 + P0-4 基线，一键顺序执行。
# 用法：scripts/p0/run_all.sh [--debug]
#   AGENT_KIT_BASE 可显式指定基座二进制；未指定时用 release（缺省构建）。
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

PROFILE="release"
if [[ "${1:-}" == "--debug" ]]; then
  PROFILE="debug"
fi
BASE="${AGENT_KIT_BASE:-$ROOT/core/target/$PROFILE/agent-kit}"
if [[ ! -x "$BASE" ]]; then
  echo "==> base missing: $BASE"
  if [[ "$PROFILE" == "release" ]]; then
    echo "==> cargo build --release --locked"
    (cd core && cargo build --release --locked)
  else
    echo "==> cargo build --locked"
    (cd core && cargo build --locked)
  fi
fi

echo "==> using base: $BASE"
echo
echo "==> P0-3: kill -9 基座 + 检查点恢复"
python3 scripts/p0/kill9_resume.py --base "$BASE"
echo
echo "==> P0-3: 控制链路 15s 闪断 + SDK 重连重放"
python3 scripts/p0/control_blip_15s.py --base "$BASE"
echo
echo "==> P0-4: 64 并发 / TLS / 10MB / 断连 基线"
python3 scripts/p0/p0_baseline.py --base "$BASE"
