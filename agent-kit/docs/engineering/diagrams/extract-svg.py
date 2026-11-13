#!/usr/bin/env python3
"""从 archify deliver 的交互 HTML 中提取静态 SVG（内联页内样式，供 Markdown/GitHub 内嵌）。

用法：python3 extract-svg.py <in.html> <out.svg>
之后可用 chrome --headless --screenshot 人工核对渲染效果。
"""
import re
import sys
import xml.etree.ElementTree as ET


def extract(html_path: str, svg_path: str) -> None:
    html = open(html_path, encoding="utf-8").read()
    css = "\n".join(re.findall(r"<style>(.*?)</style>", html, re.S))
    m = re.search(r"<svg[^>]*>.*?</svg>", html, re.S)
    if not m:
        sys.exit(f"no <svg> in {html_path}")
    svg = m.group(0)
    injected = svg.replace(">", ">\n<style><![CDATA[\n" + css + "\n]]></style>", 1)
    if "xmlns=" not in injected.split(">")[0]:
        injected = injected.replace("<svg", '<svg xmlns="http://www.w3.org/2000/svg"', 1)
    open(svg_path, "w", encoding="utf-8").write(injected)
    ET.fromstring(injected)  # well-formed 校验
    print(f"{svg_path}: {len(injected) // 1024} KB")


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    extract(sys.argv[1], sys.argv[2])
