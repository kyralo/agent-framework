"""一份图形描述，同时生成：独立 SVG（十六进制颜色，可单独分发）和文档内嵌小部件的 JSX（主题变量颜色）。"""
import html

HEX = {'ink': '#1F2937', 'quiet': '#6B7280', 'edge': '#9CA3AF', 'grid': '#D1D5DB', 'tint': '#F3F4F6',
       'blue': '#2F6FEB', 'orange': '#E8590C', 'green': '#12A06B', 'navy': '#274472', 'pink': '#D6336C'}
VAR = {'ink': 'var(--cds-text-primary)', 'quiet': 'var(--cds-text-secondary)', 'edge': 'var(--cds-chart-axis)',
       'grid': 'var(--cds-chart-grid)', 'tint': 'var(--cds-chart-reference-tint)',
       'blue': 'var(--cds-chart-categorical-1)', 'orange': 'var(--cds-chart-categorical-2)',
       'green': 'var(--cds-chart-categorical-3)', 'navy': 'var(--cds-chart-categorical-4)',
       'pink': 'var(--cds-chart-categorical-5)'}
FONT = "PingFang SC, Microsoft YaHei, Noto Sans CJK SC, Helvetica, Arial, sans-serif"


class Fig:
    def __init__(self, w, h, aria):
        self.w, self.h, self.aria = w, h, aria
        self.items = []
        self.n = 0

    def _id(self, hint):
        self.n += 1
        return f"{hint}-{self.n}"

    # 基本元素 ------------------------------------------------------------
    def rect(self, x, y, w, h, stroke='grid', fill=None, fill_op=None, sw=1.25, dash=False, rx=8):
        self.items.append(('rect', dict(x=x, y=y, w=w, h=h, stroke=stroke, fill=fill, fill_op=fill_op, sw=sw, dash=dash, rx=rx)))

    def text(self, x, y, s, tone='ink', size=13, weight=400, anchor='start', hint='t'):
        self.items.append(('text', dict(x=x, y=y, s=s, tone=tone, size=size, weight=weight, anchor=anchor, id=self._id(hint))))

    def arrow(self, x1, y1, x2, y2, both=False, dash=False):
        self.items.append(('arrow', dict(x1=x1, y1=y1, x2=x2, y2=y2, both=both, dash=dash)))

    # 组合元素 ------------------------------------------------------------
    def open(self, slug):
        self.items.append(('open', dict(slug=slug)))

    def close(self):
        self.items.append(('close', {}))

    def lane(self, y, h, name, desc, color, slug, x=24, w=None, desc_x=320, tinted=False):
        w = w or (self.w - 48)
        self.open(slug)
        self.rect(x, y, w, h, stroke='grid', fill='tint' if tinted else None)
        self.items.append(('dot', dict(x=x + 16, y=y + 13, color=color)))
        self.text(x + 34, y + 22, name, weight=600, hint='lane')
        self.text(desc_x, y + 22, desc, tone='quiet', size=11.5, hint='lane-desc')
        self.close()

    def box(self, x, y, w, color, name, subs, slug, strong=False):
        subs = [subs] if isinstance(subs, str) else subs
        h = 40 + 16 * len(subs)
        self.open(slug)
        self.rect(x, y, w, h, stroke=color, fill=color, fill_op=0.2 if strong else 0.12, sw=2 if strong else 1.25)
        cx = x + w / 2
        self.text(cx, y + 22, name, weight=600, anchor='middle', hint='box')
        for i, line in enumerate(subs):
            self.text(cx, y + 40 + 16 * i, line, tone='quiet', size=11.5, anchor='middle', hint='sub')
        self.close()
        return h

    # 输出 ----------------------------------------------------------------
    def svg(self):
        c = HEX
        o = [f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {self.w} {self.h}" width="{self.w}" height="{self.h}" '
             f'role="img" aria-label="{html.escape(self.aria)}" font-family="{FONT}" font-size="13">',
             f'<defs><marker id="g-arrow" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse">'
             f'<path d="M0 0L10 5L0 10z" fill="{c["edge"]}"/></marker></defs>',
             f'<rect width="{self.w}" height="{self.h}" fill="#FFFFFF"/>']
        for kind, d in self.items:
            if kind == 'rect':
                fill = c[d['fill']] if d['fill'] else 'none'
                extra = f' fill-opacity="{d["fill_op"]}"' if d['fill_op'] else ''
                dash = ' stroke-dasharray="4 4"' if d['dash'] else ''
                o.append(f'<rect x="{d["x"]}" y="{d["y"]}" width="{d["w"]}" height="{d["h"]}" rx="{d["rx"]}" fill="{fill}"{extra} '
                         f'stroke="{c[d["stroke"]]}" stroke-width="{d["sw"]}"{dash}/>')
            elif kind == 'open':
                o.append(f'<g id="{d["slug"]}">')
            elif kind == 'close':
                o.append('</g>')
            elif kind == 'dot':
                o.append(f'<rect x="{d["x"]}" y="{d["y"]}" width="10" height="10" rx="2" fill="{c[d["color"]]}"/>')
            elif kind == 'text':
                anchor = f' text-anchor="{d["anchor"]}"' if d['anchor'] != 'start' else ''
                weight = f' font-weight="{d["weight"]}"' if d['weight'] != 400 else ''
                o.append(f'<text x="{d["x"]}" y="{d["y"]}"{anchor}{weight} font-size="{d["size"]}" fill="{c[d["tone"]]}">{html.escape(d["s"])}</text>')
            elif kind == 'arrow':
                ms = ' marker-start="url(#g-arrow)"' if d['both'] else ''
                dash = ' stroke-dasharray="4 4"' if d['dash'] else ''
                o.append(f'<path d="M{d["x1"]} {d["y1"]}L{d["x2"]} {d["y2"]}" fill="none" stroke="{c["edge"]}" stroke-width="1.25"{dash}{ms} marker-end="url(#g-arrow)"/>')
        o.append('</svg>')
        return '\n'.join(o)

    def jsx(self):
        v = VAR
        o = [f"export default () => <svg viewBox='0 0 {self.w} {self.h}' role='img' aria-label='{self.aria}' fontSize='13'>",
             f"<defs><marker id='g-arrow' viewBox='0 0 10 10' refX='9' refY='5' markerWidth='6' markerHeight='6' orient='auto-start-reverse'>"
             f"<path d='M0 0L10 5L0 10z' fill='{v['edge']}'/></marker></defs>"]
        for kind, d in self.items:
            if kind == 'rect':
                fill = v[d['fill']] if d['fill'] else 'none'
                extra = f" fillOpacity='{d['fill_op']}'" if d['fill_op'] else ''
                dash = " strokeDasharray='4 4'" if d['dash'] else ''
                o.append(f"<rect x='{d['x']}' y='{d['y']}' width='{d['w']}' height='{d['h']}' rx='{d['rx']}' fill='{fill}'{extra} "
                         f"stroke='{v[d['stroke']]}' strokeWidth='{d['sw']}'{dash}/>")
            elif kind == 'open':
                o.append(f"<g data-claude-anchor='{d['slug']}'>")
            elif kind == 'close':
                o.append('</g>')
            elif kind == 'dot':
                o.append(f"<rect x='{d['x']}' y='{d['y']}' width='10' height='10' rx='2' fill='{v[d['color']]}'/>")
            elif kind == 'text':
                anchor = f" textAnchor='{d['anchor']}'" if d['anchor'] != 'start' else ''
                weight = f" fontWeight='{d['weight']}'" if d['weight'] != 400 else ''
                o.append(f"<text data-claude-text-id='{d['id']}' x='{d['x']}' y='{d['y']}'{anchor}{weight} fontSize='{d['size']}' fill='{v[d['tone']]}'>{html.escape(d['s'], quote=False)}</text>")
            elif kind == 'arrow':
                ms = " markerStart='url(#g-arrow)'" if d['both'] else ''
                dash = " strokeDasharray='4 4'" if d['dash'] else ''
                o.append(f"<path d='M{d['x1']} {d['y1']}L{d['x2']} {d['y2']}' fill='none' stroke='{v['edge']}' strokeWidth='1.25'{dash}{ms} markerEnd='url(#g-arrow)'/>")
        o.append('</svg>;')
        return ''.join(o)


# ======================= 图 1：整体架构 =======================
def arch():
    f = Fig(760, 648, 'Java 入口拉起 Rust 引擎：引擎只管机制，策略与能力由扩展提供')
    f.text(24, 28, 'Java 入口拉起 Rust 引擎：引擎只管机制，策略与能力由扩展提供', size=15, weight=600, hint='title')

    def row(y, h, color, name, desc, slug, boxes, strong=None):
        f.lane(y, h, name, desc, color, 'lane-' + slug)
        n = len(boxes)
        gap = 10 if n > 4 else (12 if n == 4 else 16)
        bw = round((680 - gap * (n - 1)) / n, 1)
        for i, (bn, subs, bslug) in enumerate(boxes):
            f.box(round(40 + i * (bw + gap), 1), y + 34, bw, color, bn, subs, 'box-' + bslug, strong=(strong == i))

    row(48, 102, 'blue', '入口与对外扩展层（Java SDK）', '应用的启动入口，提供全部能力与策略实现', 'entry', [
        ('AgentKit 入口', '拉起基座·下发任务·回收', 'agentkit'),
        ('能力实现', '模型·工具·上下文·记忆', 'capabilities'),
        ('编排扩展', '外循环·规划·子 Agent', 'orchestration'),
        ('策略扩展', '权限规则·hooks·评测', 'policies')])
    row(178, 120, 'navy', '消息管线（私有协议）', '入口与引擎之间唯一的通信通道', 'pipeline', [
        ('插件连接', '引擎调用入口里的扩展实现', 'plugin-conn'),
        ('控制连接', '入口下发任务·恢复·回传事件', 'control-conn'),
        ('协议能力', ['握手协商·超时与取消', '多路复用（规划中）'], 'protocol')])
    row(326, 120, 'orange', 'Agent Engine · Rust 基座（只含机制）', '内循环由引擎持有，外循环的执行机制在引擎', 'engine', [
        ('transport', '帧·握手·路由', 'transport'),
        ('supervisor', ['启停·口令', '防孤儿进程'], 'supervisor'),
        ('registry', ['清单校验', '装配·降级'], 'registry'),
        ('guard', ['权限执行', '超时·预算'], 'guard'),
        ('loop', ['ReAct', '状态机'], 'loop'),
        ('state', ['会话·检查点', '草稿区'], 'state')], strong=4)
    row(474, 120, 'green', '契约、内置实例与清单', '契约是协议的类型来源；内置实例仅用于测试与降级', 'contracts', [
        ('contracts', ['各槽位 trait', '线上数据模型'], 'contracts'),
        ('defaults', ['回显模型·时钟工具', '内存存储（测试与降级）'], 'defaults'),
        ('manifest.json', ['启用模块·注册扩展', 'profiles·limits'], 'manifest')])
    ys = [(150, 178, '扩展实现与任务经管线进出'), (298, 326, '请求 / 响应 / 事件'), (446, 474, '按契约装配·清单驱动')]
    f.open('flows')
    for y1, y2, label in ys:
        f.arrow(380, y1, 380, y2, both=True)
    f.close()
    for y1, y2, label in ys:
        f.text(394, (y1 + y2) / 2 + 4, label, tone='quiet', size=11.5, hint='flow')
    f.text(24, 622, '粗框是引擎的内循环驱动。引擎只含机制，不含针对具体模型、工具、业务的分支。', tone='quiet', size=11.5, hint='legend')
    return f


# ======================= 图 2：三层循环 =======================
def loops():
    f = Fig(760, 500, '内循环由引擎内置，外循环的拓扑在扩展、机制在引擎')
    f.text(24, 28, '内循环由引擎内置，外循环的拓扑在扩展、机制在引擎', size=15, weight=600, hint='title')
    f.open('outer-loop')
    f.rect(24, 48, 712, 376, stroke='orange', fill='orange', fill_op=0.05, sw=1.5, rx=10)
    f.text(40, 72, '外循环 · 编排', weight=600, hint='outer')
    f.text(150, 72, '决定跑哪些运行、顺序、上下文与汇合；拓扑与策略在扩展，执行机制在引擎', tone='quiet', size=11.5, hint='outer-desc')
    f.close()
    # 运行 A
    f.open('run-a')
    f.rect(40, 92, 344, 316, stroke='blue', fill='blue', fill_op=0.06, sw=1.5, rx=10)
    f.text(56, 116, '运行 A · 内循环 ReAct', weight=600, hint='inner')
    f.text(56, 134, '显式状态机，每次迁移存一次检查点', tone='quiet', size=11.5, hint='inner-desc')
    f.close()
    f.box(56, 150, 120, 'blue', 'await_model', '调用模型', 'state-await', strong=True)
    f.box(248, 150, 120, 'blue', 'run_tools', '逐个执行工具', 'state-tools')
    f.box(56, 272, 120, 'green', 'done', ['写答案·事件', '结束'], 'state-done')
    f.box(248, 272, 120, 'pink', 'suspended', ['等审批', '发恢复令牌'], 'state-suspended')
    f.open('run-a-edges')
    f.arrow(176, 178, 248, 178)
    f.arrow(248, 194, 176, 194)
    f.arrow(116, 206, 116, 272)
    f.arrow(308, 206, 308, 272)
    f.close()
    f.text(212, 170, '有工具调用', tone='quiet', size=11.5, anchor='middle', hint='edge')
    f.text(212, 210, '结果回填', tone='quiet', size=11.5, anchor='middle', hint='edge')
    f.text(126, 244, '无工具调用', tone='quiet', size=11.5, hint='edge')
    f.text(298, 244, '需要人工确认', tone='quiet', size=11.5, anchor='end', hint='edge')
    f.text(308, 364, 'resume 后回到 run_tools', tone='quiet', size=11.5, anchor='middle', hint='edge')
    f.text(56, 384, '步 = 一次模型或工具调用，是超时、重试、检查点的粒度', tone='quiet', size=11.5, hint='note')
    f.text(56, 400, '恢复时已完成的步不重复执行，有副作用的工具带幂等键', tone='quiet', size=11.5, hint='note')
    # 子运行 B
    f.open('run-b')
    f.rect(424, 92, 296, 120, stroke='orange', fill='orange', fill_op=0.12, sw=1.5, rx=10)
    f.text(440, 116, '子运行 B · delegate', weight=600, hint='child')
    f.text(440, 142, '独立上下文，独立 profile', tone='quiet', size=11.5, hint='child-line')
    f.text(440, 162, '预算从父运行继承，有深度上限', tone='quiet', size=11.5, hint='child-line')
    f.text(440, 182, '只把最终结果还给父运行', tone='quiet', size=11.5, hint='child-line')
    f.close()
    f.arrow(384, 150, 424, 150, both=True)
    f.text(404, 142, '委托', tone='quiet', size=11.5, anchor='middle', hint='edge')
    # 引擎原语
    f.open('primitives')
    f.rect(424, 232, 296, 176, stroke='green', fill='green', fill_op=0.12, sw=1.5, rx=10)
    f.text(440, 256, '引擎原语（机制）', weight=600, hint='prim')
    for i, line in enumerate(['运行树：run_id / parent_run_id', 'profile：模型、工具白名单、预算', '总预算与预算继承', '会话草稿区（按命名空间隔离）', '挂起与恢复 · 幂等键']):
        f.text(440, 282 + i * 22, line, tone='quiet', size=11.5, hint='prim-line')
    f.close()
    # 改进循环
    f.open('improve-loop')
    f.rect(24, 440, 712, 36, stroke='edge', dash=True, rx=8)
    f.text(40, 463, '改进循环（评测、调 prompt）在运行时之外，不属于引擎', tone='quiet', size=11.5, hint='improve')
    f.close()
    return f


if __name__ == '__main__':
    for name, fig in [('arch', arch()), ('loops', loops())]:
        open(f'{name}.svg', 'w').write(fig.svg())
        open(f'{name}.jsx.txt', 'w').write(fig.jsx())
    print('ok')
