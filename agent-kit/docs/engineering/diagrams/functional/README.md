# 功能图组

三张详细版 flat-region SVG，共用同一套调色板/字号/箭头语义：

| 图 | 文件 | 说明 |
|---|---|---|
| 图 1 | `functional-modules.svg` / `.png` | 功能模块架构：入口进程、基座引擎、扩展进程、可替换状态后端 |
| 图 2 | `functional-sequence.svg` / `.png` | 功能时序：一次带工具调用的运行（控制通道 → ReAct → 工具/委派 → 门 → 输出） |
| 图 3 | `functional-flow.svg` / `.png` | 功能流程：清单 → 装配 → 受理 → ReAct 循环 → 上下文/治理/门 → 可观测 |

交互/连续阅读：`functional-overview.html`（内联同一份 SVG）。

再生：

```bash
python3 ~/.zcode/skills/flat-architecture-diagram/scripts/validate_svg.py functional-modules.svg --strict
python3 ~/.zcode/skills/flat-architecture-diagram/scripts/render_svg.py functional-modules.svg --scale 2
```
