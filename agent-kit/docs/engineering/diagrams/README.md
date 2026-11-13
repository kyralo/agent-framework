# 图表目录

| 文件 | 类型 | 来源 | 内嵌于 |
|---|---|---|---|
| `system-architecture.svg` / `.html` | 系统架构（三进程域） | archify（9/9 artifact 检查通过） | [code-architecture](../code-architecture.md) |
| `eval-dataflow.svg` / `.html` | 评测体系数据流 | archify（9/9） | [eval-system](../design/eval-system.md) |
| `run-loop-state-machine.svg` | 运行循环状态机 | 仓库手绘风格（同 architecture/diagrams 调色板） | [run-loop 设计](../design/run-loop.md) |
| `*.architecture.json` / `*.dataflow.json` | archify 规格（可复现） | `archify render` 可再生 | — |

## 再生命令

```bash
cd docs/engineering/diagrams
archify render architecture system-architecture.architecture.json system-architecture.html --quality standard
archify render dataflow eval-dataflow.dataflow.json eval-dataflow.html --quality standard
python3 extract-svg.py system-architecture.html system-architecture.svg   # 内嵌 svg + 页内样式 → 静态 SVG
python3 extract-svg.py eval-dataflow.html eval-dataflow.svg
# 人工核对：chrome --headless --screenshot=out.png --window-size=1440,900 file://$PWD/<html|svg>
```

## 仓库其他图

[architecture/diagrams/](../../architecture/diagrams/)（四层架构 / 三层循环 / 范式映射 / 评审门，gen.py 生成）。
