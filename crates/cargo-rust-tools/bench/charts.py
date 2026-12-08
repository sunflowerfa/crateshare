#!/usr/bin/env python3
"""Draws the charts of the README from the results of worktrees.sh.

usage: charts.py <bench.txt> <output dir>

Writes worktrees.svg (five worktrees: time and disk), builds.svg (the
build of each worktree) and edits.svg (editing, undoing, two worktrees
editing at once, a new worktree, nothing to do). Each SVG follows the
reader's light or dark scheme.
"""

import collections
import re
import sys
from pathlib import Path

# 图里只画原版和 cargo-rust 两种设置：share-lean 是开 share-incremental、调试信息精简的
# cargo-rust（cr.5 起的默认）；结果文件里其余的组不画
ALL_TOOLS = [
    ("stock", "Cargo"),
    ("ours", "cargo-rust, stable only"),
    ("share-lean", "cargo-rust, shared + lean"),
]
# 结果里有的才画；main() 按结果改写
TOOLS = list(ALL_TOOLS)

STYLE = """
<style>
  .t { font: 13px -apple-system, BlinkMacSystemFont, "Segoe UI", Helvetica, Arial, sans-serif; fill: #191919; }
  .s { font: 12px -apple-system, BlinkMacSystemFont, "Segoe UI", Helvetica, Arial, sans-serif; fill: #666666; }
  .h { font: 600 14px -apple-system, BlinkMacSystemFont, "Segoe UI", Helvetica, Arial, sans-serif; fill: #191919; }
  .v { font: 600 12px -apple-system, BlinkMacSystemFont, "Segoe UI", Helvetica, Arial, sans-serif; fill: #191919; }
  .grid { stroke: #e5e5e5; stroke-width: 1; }
  .axis { stroke: #c4c4c4; stroke-width: 1; }
  .stock { fill: #00b894; } .ours { fill: #2563eb; }
  .share-lean { fill: url(#lean); } .lean-bg { fill: #dbe6fd; } .lean-stripe { stroke: #2563eb; }
  .bg { fill: #ffffff; }
  @media (prefers-color-scheme: dark) {
    .bg { fill: #0d1117; }
    .t, .h, .v { fill: #efefef; } .s { fill: #9c9c9c; }
    .grid { stroke: #2e2e2e; } .axis { stroke: #4a4a4a; }
    .stock { fill: #00a888; } .ours { fill: #4d84f5; }
    .lean-bg { fill: #1b2b4d; } .lean-stripe { stroke: #4d84f5; }
  }
</style>
<defs>
  <pattern id="lean" patternUnits="userSpaceOnUse" width="6" height="6" patternTransform="rotate(45)">
    <rect class="lean-bg" width="6" height="6"/>
    <line class="lean-stripe" x1="1.5" y1="0" x2="1.5" y2="6" stroke-width="3"/>
  </pattern>
</defs>
"""


def parse(text):
    r = collections.defaultdict(lambda: {"builds": {}})
    for line in text.splitlines():
        m = re.match(r"A ([\w-]+) worktree (\d+) build ([\d.]+)s disk ([\d.]+)GB", line)
        if m:
            r[m[1]]["builds"][int(m[2])] = float(m[3])
            continue
        m = re.match(r"A ([\w-]+) total ([\d.]+)s disk ([\d.]+)GB", line)
        if m:
            r[m[1]]["total"] = float(m[2])
            r[m[1]]["disk5"] = float(m[3])
            continue
        m = re.match(r"B ([\w-]+) edit ([\d.]+)s again ([\d.]+)s undo ([\d.]+)s", line)
        if m:
            r[m[1]].update(edit=float(m[2]), again=float(m[3]), undo=float(m[4]))
            continue
        m = re.match(r"D ([\w-]+) nothing-to-do ([\d.]+)s", line)
        if m:
            r[m[1]]["noop"] = float(m[2])
            continue
        m = re.match(r"C ([\w-]+) new worktree build ([\d.]+)s, edit right away ([\d.]+)s", line)
        if m:
            r[m[1]].update(new_build=float(m[2]), new_edit=float(m[3]))
            continue
        m = re.match(r"C ([\w-]+) same worktree, edit after background work ended ([\d.]+)s", line)
        if m:
            r[m[1]]["later_edit"] = float(m[2])
            continue
        m = re.match(r"E ([\w-]+) disk, all worktrees ([\d.]+)GB", line)
        if m:
            r[m[1]]["disk_all"] = float(m[2])
            continue
        m = re.match(
            r"F ([\w-]+) two worktrees editing the same crate at once ([\d.]+)s and ([\d.]+)s, both done in ([\d.]+)s",
            line,
        )
        if m:
            r[m[1]]["parallel"] = float(m[4])
    return r


def bar_h(x, y, w, h, cls):
    """A horizontal bar anchored at x, its far end rounded by 4px."""
    w = max(w, 1.0)
    rr = min(4.0, w, h / 2)
    return (
        f'<path class="{cls}" d="M{x:.1f},{y:.1f} h{w - rr:.1f} '
        f"a{rr},{rr} 0 0 1 {rr},{rr} v{h - 2 * rr:.1f} a{rr},{rr} 0 0 1 -{rr},{rr} "
        f'h-{w - rr:.1f} z"/>'
    )


def bar_v(x, y0, w, h, cls):
    """A vertical bar standing on y0, its top rounded by 4px."""
    h = max(h, 1.0)
    rr = min(4.0, h, w / 2)
    return (
        f'<path class="{cls}" d="M{x:.1f},{y0:.1f} v-{h - rr:.1f} '
        f"a{rr},{rr} 0 0 1 {rr},-{rr} h{w - 2 * rr:.1f} a{rr},{rr} 0 0 1 {rr},{rr} "
        f'v{h - rr:.1f} z"/>'
    )


def svg(width, height, body, title):
    return (
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{width + 32}" height="{height + 32}" '
        f'viewBox="-16 -16 {width + 32} {height + 32}" role="img" aria-label="{title}">'
        f'<title>{title}</title>{STYLE}<rect class="bg" x="-16" y="-16" width="{width + 32}" '
        f'height="{height + 32}" rx="8"/>{body}</svg>\n'
    )


def fmt_time(s):
    return f"{s:.0f} s" if s >= 100 else f"{s:.1f} s"


def panel(x0, y0, width, title, values, unit_fmt):
    """Three horizontal bars, one per tool, with their values."""
    out = [f'<text class="h" x="{x0}" y="{y0}">{title}</text>']
    label_w = 178
    plot_w = width - label_w - 70
    top = max(values.values()) or 1
    bar, gap = 22, 10
    y = y0 + 16
    for tool, name in TOOLS:
        v = values.get(tool)
        out.append(f'<text class="t" x="{x0}" y="{y + 15}">{name}</text>')
        if v is None:
            out.append(f'<text class="s" x="{x0 + label_w}" y="{y + 15}">not measured</text>')
        else:
            w = plot_w * v / top
            out.append(bar_h(x0 + label_w, y, w, bar, tool))
            out.append(
                f'<text class="v" x="{x0 + label_w + w + 6:.1f}" y="{y + 15}">{unit_fmt(v)}</text>'
            )
        y += bar + gap
    return "".join(out), y


def worktrees_chart(r, n):
    width = 760
    left, end = panel(
        0,
        20,
        370,
        f"Build {n} fresh worktrees, one after another",
        {t: r[t].get("total") for t, _ in TOOLS if r[t].get("total") is not None},
        fmt_time,
    )
    right, _ = panel(
        390,
        20,
        370,
        f"Disk used by the {n} worktrees",
        {t: r[t].get("disk5") for t, _ in TOOLS if r[t].get("disk5") is not None},
        lambda v: f"{v:.1f} GB",
    )
    return svg(width, end + 8, left + right, f"{n} worktrees: build time and disk")


def builds_chart(r, n):
    width, height = 760, 300
    x0, y0, plot_h = 48, 250, 200
    top = max(max(r[t]["builds"].values(), default=0) for t, _ in TOOLS) or 1
    # 刻度取 1、2、2.5、5 乘 10 的幂，四到六格
    step = 1.0
    for k in range(-1, 6):
        for m in (1, 2, 2.5, 5):
            if top / (m * 10**k) >= 4:
                step = m * 10**k
    body = [f'<text class="h" x="0" y="18">Time to build each worktree</text>']
    ticks = int(top // step) + 1
    for k in range(ticks + 1):
        v = k * step
        if v > top * 1.05:
            break
        y = y0 - plot_h * v / top
        body.append(f'<line class="grid" x1="{x0}" x2="{width}" y1="{y:.1f}" y2="{y:.1f}"/>')
        body.append(f'<text class="s" x="{x0 - 8}" y="{y + 4:.1f}" text-anchor="end">{v:g} s</text>')
    group_w = (width - x0) / n
    k_tools = len(TOOLS)
    bw = min(28, (group_w - 24) / k_tools)
    for i in range(1, n + 1):
        gx = x0 + group_w * (i - 1) + (group_w - k_tools * bw - 2 * (k_tools - 1)) / 2
        for k, (tool, _) in enumerate(TOOLS):
            v = r[tool]["builds"].get(i)
            if v is None:
                continue
            h = plot_h * v / top
            bx = gx + k * (bw + 2)
            body.append(bar_v(bx, y0, bw, h, tool))
            if v < top * 0.12:
                body.append(
                    f'<text class="s" x="{bx + bw / 2:.1f}" y="{y0 - h - 5:.1f}" text-anchor="middle">{v:.1f}</text>'
                )
        body.append(
            f'<text class="s" x="{x0 + group_w * (i - 0.5):.1f}" y="{y0 + 18}" text-anchor="middle">worktree {i}</text>'
        )
    body.append(f'<line class="axis" x1="{x0}" x2="{width}" y1="{y0}" y2="{y0}"/>')
    lx = x0
    for tool, name in TOOLS:
        body.append(f'<rect class="{tool}" x="{lx}" y="{height - 14}" width="12" height="12" rx="3"/>')
        body.append(f'<text class="t" x="{lx + 18}" y="{height - 3}">{name}</text>')
        lx += 40 + 7 * len(name)
    return svg(width, height, "".join(body), "Time to build each worktree")


def edits_chart(r):
    steps = [
        ("edit", "Edit a crate"),
        ("again", "Edit it again"),
        ("undo", "Undo the edit"),
        ("parallel", "Two worktrees edit it at once"),
        ("new_edit", "New worktree: edit right after its build"),
        ("later_edit", "New worktree: edit after background work"),
        ("noop", "Build with nothing to do"),
    ]
    width = 760
    label_w, bar, gap, group_gap = 300, 16, 2, 18
    plot_w = width - label_w - 70
    top = max(r[t].get(k, 0) for t, _ in TOOLS for k, _ in steps) or 1
    body = ['<text class="h" x="0" y="18">Edit, undo, and a new worktree (seconds)</text>']
    y = 34
    for key, title in steps:
        body.append(f'<text class="t" x="0" y="{y + bar + 6}">{title}</text>')
        for tool, _ in TOOLS:
            v = r[tool].get(key)
            if v is not None:
                w = plot_w * v / top
                body.append(bar_h(label_w, y, w, bar, tool))
                body.append(
                    f'<text class="v" x="{label_w + w + 6:.1f}" y="{y + 12}">{v:.1f}</text>'
                )
            y += bar + gap
        y += group_gap
    lx = 0
    for tool, name in TOOLS:
        body.append(f'<rect class="{tool}" x="{lx}" y="{y}" width="12" height="12" rx="3"/>')
        body.append(f'<text class="t" x="{lx + 18}" y="{y + 11}">{name}</text>')
        lx += 40 + 7 * len(name)
    return svg(width, y + 20, "".join(body), "Edit, undo, and a new worktree")


def main():
    text = Path(sys.argv[1]).read_text()
    out = Path(sys.argv[2])
    out.mkdir(parents=True, exist_ok=True)
    r = parse(text)
    TOOLS[:] = [(t, name) for t, name in ALL_TOOLS if r[t]["builds"]]
    n = max((max(r[t]["builds"], default=0) for t, _ in TOOLS), default=0)
    (out / "worktrees.svg").write_text(worktrees_chart(r, n))
    (out / "builds.svg").write_text(builds_chart(r, n))
    (out / "edits.svg").write_text(edits_chart(r))


if __name__ == "__main__":
    main()
