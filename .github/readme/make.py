#!/usr/bin/env python3
"""Draws the images of the READMEs.

usage: python3 .github/readme/make.py   (from the repository root)

Writes, next to this script, a light and a dark version of each image:
hero-, stats-, flow- and bench-<lang>-<theme>.svg for each README language. The benchmark numbers are read from the results of
crates/crateshare-tools/bench/worktrees.sh.
"""

import importlib.util
from html import escape
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
BENCH = ROOT / "crates/crateshare-tools/bench"

THEMES = {
    "light": dict(
        bg="#ffffff", card="#f6f8fa", border="#d1d9e0", fg="#1f2328", fg2="#59636e",
        fg3="#818b98", accent="#2563eb", accent2="#1d4ed8", accent3="#93b4f8",
        soft="#e8effd", stock="#9aa4af", track="#eaeef2", grid="#eaeef2",
    ),
    "dark": dict(
        bg="#0d1117", card="#151b23", border="#30363d", fg="#e6edf3", fg2="#9198a1",
        fg3="#6e7681", accent="#4f8bff", accent2="#2f6fe4", accent3="#9dbdff",
        soft="#132443", stock="#5b636d", track="#21262d", grid="#21262d",
    ),
}

LATIN = '-apple-system, BlinkMacSystemFont, "Segoe UI", "Noto Sans", Helvetica, Arial'
FONTS = {
    "en": f"{LATIN}, sans-serif",
    "zh": f'{LATIN}, "PingFang SC", "Hiragino Sans GB", "Microsoft YaHei", "Noto Sans CJK SC", sans-serif',
    "ja": f'{LATIN}, "Hiragino Sans", "Hiragino Kaku Gothic ProN", "Yu Gothic", "Noto Sans CJK JP", sans-serif',
}
MONO = 'ui-monospace, SFMono-Regular, "SF Mono", Menlo, Consolas, monospace'

TEXT = {
    "en": dict(
        s1_label="New checkout, first build", s1_value="1.1 s", s1_vs="Cargo: 79.8 s",
        s1_ctx="50-package workspace, a commit built elsewhere",
        s2_label="Disk for five worktrees", s2_value="7.7 GB", s2_vs="Cargo: 43.1 GB",
        s2_ctx="nsh, 762 units, dev profile",
        s3_label="Undo an edit", s3_value="0.3 s", s3_vs="Cargo: 15.5 s",
        s3_ctx="50-package workspace, release profile",
        f_checkouts="Your checkouts", f_target="its own target/, unchanged",
        f_name="crateshare", f_sub="runs as cargo, in its place",
        f1="Key each unit by its inputs", f1s="sources, dependencies, flags, toolchain",
        f2="In the store? Check, then restore", f2s="every input hashed again, outputs cloned",
        f3="Not there? Compile, then store", f3s="only if no input changed meanwhile",
        f_store="Shared store", f_store_sub="one copy of each unit",
        f_build="cargo build", f_put="new units",
        f_back="restored as file clones: no extra disk",
        b_title="nsh: five fresh worktrees of the same commit",
        b_p1="Build all five", b_p2="Disk for all five", b_p3="Undo two edits",
        b_r1="{x}× faster", b_r2="{p}% less", b_r3="{x}× faster",
        b_note="crateshare with share-incremental and lean debug info, the defaults now. One run each, Apple M4 Pro.",
        sec="s", gb="GB",
    ),
    "zh": dict(
        s1_label="新副本首次构建", s1_value="1.1 秒", s1_vs="Cargo：79.8 秒",
        s1_ctx="50 个包的工作区，该提交已在别处编过",
        s2_label="5 个 worktree 的硬盘占用", s2_value="7.7 GB", s2_vs="Cargo：43.1 GB",
        s2_ctx="nsh，762 个编译单元，dev 档",
        s3_label="撤销一处改动", s3_value="0.3 秒", s3_vs="Cargo：15.5 秒",
        s3_ctx="50 个包的工作区，release 档",
        f_checkouts="你的各个副本", f_target="各自的 target/，照旧不变",
        f_name="crateshare", f_sub="作为 cargo 运行，直接替换",
        f1="按输入给每个编译单元算键", f1s="源码、依赖、编译参数、工具链",
        f2="库里有？核对后恢复", f2s="全部输入重新算哈希，产物以克隆方式放回",
        f3="库里没有？编译后入库", f3s="编译期间输入没变才入库",
        f_store="共享库", f_store_sub="每个单元只存一份",
        f_build="cargo build", f_put="新编的单元",
        f_back="以文件克隆方式恢复，不额外占硬盘",
        b_title="nsh：同一提交的 5 个新 worktree",
        b_p1="依次构建 5 个", b_p2="5 个的硬盘占用", b_p3="撤销两处改动",
        b_r1="快 {x} 倍", b_r2="少 {p}%", b_r3="快 {x} 倍",
        b_note="crateshare 开 share-incremental 与精简调试信息，即现在的默认设置。各跑一轮，Apple M4 Pro。",
        sec="秒", gb="GB",
    ),
    "ja": dict(
        s1_label="新しいチェックアウトの初回ビルド", s1_value="1.1 秒", s1_vs="Cargo：79.8 秒",
        s1_ctx="50 パッケージ、他所でビルド済みのコミット",
        s2_label="5 つの worktree のディスク", s2_value="7.7 GB", s2_vs="Cargo：43.1 GB",
        s2_ctx="nsh、762 ユニット、dev プロファイル",
        s3_label="編集を元に戻す", s3_value="0.3 秒", s3_vs="Cargo：15.5 秒",
        s3_ctx="50 パッケージ、release プロファイル",
        f_checkouts="各チェックアウト", f_target="それぞれの target/ はそのまま",
        f_name="crateshare", f_sub="cargo として、その場所で動作",
        f1="入力からユニットをキー化", f1s="ソース、依存、フラグ、ツールチェーン",
        f2="ストアにあれば検証して復元", f2s="全入力を再ハッシュし、成果物はクローン",
        f3="なければコンパイルして保存", f3s="コンパイル中に入力が変わらなかった場合のみ",
        f_store="共有ストア", f_store_sub="各ユニットを一つだけ保存",
        f_build="cargo build", f_put="新規ユニット",
        f_back="ファイルのクローンで復元：追加のディスク不要",
        b_title="nsh：同じコミットの新しい worktree を 5 つ",
        b_p1="5 つを順にビルド", b_p2="5 つのディスク", b_p3="2 つの編集を元に戻す",
        b_r1="{x} 倍速い", b_r2="{p}% 削減", b_r3="{x} 倍速い",
        b_note="crateshare は share-incremental と軽量デバッグ情報（現在の既定）。各 1 回、Apple M4 Pro。",
        sec="秒", gb="GB",
    ),
}


def tw(text, size, bold=False, mono=False):
    """Rough width of text: CJK takes a full em, Latin a bit over half."""
    w = 0.0
    for ch in text:
        if ord(ch) > 0x2E7F:
            w += 1.0
        elif mono:
            w += 0.6
        elif ch in "il.,:;|'!":
            w += 0.3
        elif ch == " ":
            w += 0.28
        elif ch.isupper() or ch in "mw":
            w += 0.68
        else:
            w += 0.56
    return w * size * (1.06 if bold else 1.0)


def svg(width, height, title, lang, body, c):
    return (
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" '
        f'viewBox="0 0 {width} {height}" role="img" aria-label="{escape(title)}" '
        f'font-family=\'{FONTS[lang]}\'>'
        f"<title>{escape(title)}</title>"
        f'<style>.m{{font-family:{MONO}}} .n{{font-variant-numeric:tabular-nums}}</style>'
        f"{body}</svg>\n"
    )


def text(x, y, s, size, fill, weight=400, anchor="start", cls="", spacing=None):
    sp = f' letter-spacing="{spacing}"' if spacing is not None else ""
    cl = f' class="{cls}"' if cls else ""
    return (
        f'<text x="{x:.1f}" y="{y:.1f}" font-size="{size}" font-weight="{weight}" '
        f'fill="{fill}" text-anchor="{anchor}"{sp}{cl}>{escape(s)}</text>'
    )


def rect(x, y, w, h, r, fill, stroke=None, sw=1, extra=""):
    st = f' stroke="{stroke}" stroke-width="{sw}"' if stroke else ""
    return f'<rect x="{x:.1f}" y="{y:.1f}" width="{w:.1f}" height="{h:.1f}" rx="{r}" fill="{fill}"{st}{extra}/>'


def cube(cx, cy, s, top, left, right, stroke=None, sw=1.5):
    """An isometric cube centred on (cx, cy), s the length of an edge."""
    k = 0.8660254 * s
    st = f' stroke="{stroke}" stroke-width="{sw}" stroke-linejoin="round"' if stroke else ""
    t = f"{cx},{cy - s} {cx + k},{cy - s / 2} {cx},{cy} {cx - k},{cy - s / 2}"
    lf = f"{cx - k},{cy - s / 2} {cx},{cy} {cx},{cy + s} {cx - k},{cy + s / 2}"
    rt = f"{cx},{cy} {cx + k},{cy - s / 2} {cx + k},{cy + s / 2} {cx},{cy + s}"
    return (
        f'<polygon points="{t}" fill="{top}"{st}/>'
        f'<polygon points="{lf}" fill="{left}"{st}/>'
        f'<polygon points="{rt}" fill="{right}"{st}/>'
    )


def frame(w, h, c, r=16):
    return rect(0.5, 0.5, w - 1, h - 1, r, c["bg"], c["border"])


# ---------------------------------------------------------------- hero


HERO = {
    "en": dict(
        tagline="Build each crate once. Restore it in every checkout.",
        chips=("Fork of Cargo 1.100", "Stable Rust 1.95+", "macOS · Linux · Windows"),
        added="WHAT IT ADDS TO CARGO",
        features=(
            ("store", "Shared unit store", "Worktrees restore, not rebuild"),
            ("clone", "Zero-copy restores", "File clones on APFS, Btrfs, XFS"),
            ("verify", "Verified by content", "Inputs re-hashed before reuse"),
            ("script", "Build scripts run once", "And the C code they compile"),
            ("steps", "Shared incremental", "First edit stays incremental"),
            ("reuse", "check reuses build", "clippy, doc, rust-analyzer too"),
            ("merge", "One compile per unit", "Two agents, one compile"),
            ("clean", "Self-cleaning store", "Stays under 50 GiB by default"),
        ),
    ),
    "zh": dict(
        tagline="每个 crate 只编一次，在每个副本里恢复。",
        chips=("Cargo 1.100 的分支", "稳定版 Rust 1.95+", "macOS · Linux · Windows"),
        added="在 Cargo 之上新增",
        features=(
            ("store", "共享编译单元库", "新 worktree 直接恢复，不重编"),
            ("clone", "克隆恢复", "APFS、Btrfs、XFS 上不占空间"),
            ("verify", "按内容核验", "复用前全部输入重算哈希"),
            ("script", "构建脚本只跑一次", "连同它们编译的 C 代码"),
            ("steps", "共享增量缓存", "新副本第一次改动也是增量编译"),
            ("reuse", "check 复用 build", "clippy、doc 也一样"),
            ("merge", "并发构建只编一次", "多个代理同时编也不重复"),
            ("clean", "自动清理", "库默认不超过 50 GiB"),
        ),
    ),
    "ja": dict(
        tagline="各 crate を一度だけビルドし、すべてのチェックアウトで復元。",
        chips=("Cargo 1.100 のフォーク", "安定版 Rust 1.95+", "macOS · Linux · Windows"),
        added="Cargo に加えたもの",
        features=(
            ("store", "共有ユニットストア", "新しい worktree は復元で済む"),
            ("clone", "クローンで復元", "APFS・Btrfs・XFS で容量不要"),
            ("verify", "内容で検証", "再利用前に全入力を再ハッシュ"),
            ("script", "ビルドスクリプトは一度", "コンパイルする C コードも含む"),
            ("steps", "共有インクリメンタル", "初回の編集もインクリメンタル"),
            ("reuse", "check が build を再利用", "clippy・doc も同様"),
            ("merge", "並行ビルドでも一度", "複数エージェントで共有"),
            ("clean", "自動クリーンアップ", "既定で 50 GiB 以内"),
        ),
    ),
}


def glyph(kind, x, y, c):
    """A 20 px line icon whose top-left corner is (x, y)."""
    a = c["accent"]
    st = f'fill="none" stroke="{a}" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"'
    if kind == "store":
        return cube(x + 10, y + 10, 9.5, c["soft"], c["soft"], c["soft"], a, 1.8)
    if kind == "clone":
        return (
            f'<rect x="{x + 1}" y="{y + 1}" width="12" height="12" rx="3" {st}/>'
            f'<rect x="{x + 7}" y="{y + 7}" width="12" height="12" rx="3" fill="{c["soft"]}" stroke="{a}" stroke-width="1.8"/>'
        )
    if kind == "verify":
        return (
            f'<path d="M{x + 10} {y + 1} L{x + 18} {y + 4} V{y + 10} C{x + 18} {y + 15} {x + 14} {y + 18} {x + 10} {y + 19} '
            f'C{x + 6} {y + 18} {x + 2} {y + 15} {x + 2} {y + 10} V{y + 4} Z" {st}/>'
            f'<path d="M{x + 6.5} {y + 10} L{x + 9} {y + 12.5} L{x + 13.5} {y + 7.5}" {st}/>'
        )
    if kind == "script":
        return (
            f'<rect x="{x + 1}" y="{y + 2}" width="18" height="16" rx="3" {st}/>'
            f'<path d="M{x + 5} {y + 8} L{x + 8} {y + 10.5} L{x + 5} {y + 13}" {st}/>'
            f'<path d="M{x + 10.5} {y + 13} H{x + 15}" {st}/>'
        )
    if kind == "steps":
        return (
            f'<path d="M{x + 1} {y + 18} H{x + 6} V{y + 13} H{x + 11} V{y + 8} H{x + 16} V{y + 3} H{x + 19}" {st}/>'
        )
    if kind == "reuse":
        return (
            f'<path d="M{x + 3} {y + 9} A7 7 0 0 1 {x + 16} {y + 6}" {st}/>'
            f'<path d="M{x + 16.5} {y + 1.5} V{y + 6.5} H{x + 11.5}" {st}/>'
            f'<path d="M{x + 17} {y + 11} A7 7 0 0 1 {x + 4} {y + 14}" {st}/>'
            f'<path d="M{x + 3.5} {y + 18.5} V{y + 13.5} H{x + 8.5}" {st}/>'
        )
    if kind == "merge":
        return (
            f'<path d="M{x + 1} {y + 3} C{x + 8} {y + 3} {x + 8} {y + 10} {x + 13} {y + 10}" {st}/>'
            f'<path d="M{x + 1} {y + 10} H{x + 13}" {st}/>'
            f'<path d="M{x + 1} {y + 17} C{x + 8} {y + 17} {x + 8} {y + 10} {x + 13} {y + 10}" {st}/>'
            f'<circle cx="{x + 16}" cy="{y + 10}" r="3" fill="{a}"/>'
            + "".join(f'<circle cx="{x + 1.5}" cy="{y + yy}" r="1.6" fill="{a}"/>' for yy in (3, 10, 17))
        )
    if kind == "clean":
        return (
            f'<path d="M{x + 2} {y + 5} H{x + 18}" {st}/>'
            f'<path d="M{x + 7.5} {y + 5} V{y + 2.5} H{x + 12.5} V{y + 5}" {st}/>'
            f'<path d="M{x + 4} {y + 5} L{x + 5} {y + 18.5} H{x + 15} L{x + 16} {y + 5}" {st}/>'
            f'<path d="M{x + 8.5} {y + 9} V{y + 15} M{x + 11.5} {y + 9} V{y + 15}" {st}/>'
        )
    raise ValueError(kind)


def hero(lang, c):
    h = HERO[lang]
    W, H = 1200, 490
    b = [frame(W, H, c, 20)]
    # 右上：一只实心大箱子是库，四周的空心小箱子是各副本，虚线连向它
    b.append('<g opacity="0.95">')
    hub = (985, 128)
    sats = [(848, 73), (872, 198), (1118, 67), (1110, 193)]
    for sx, sy in sats:
        b.append(
            f'<line x1="{sx}" y1="{sy}" x2="{hub[0]}" y2="{hub[1]}" stroke="{c["accent3"]}" '
            f'stroke-width="1.5" stroke-dasharray="4 6" opacity="0.8"/>'
        )
    for sx, sy in sats:
        b.append(cube(sx, sy, 20, c["bg"], c["bg"], c["bg"], c["accent3"], 1.5))
    b.append(cube(hub[0], hub[1], 52, c["accent3"], c["accent"], c["accent2"]))
    b.append("</g>")
    # 左上：标识、字标、标语、标签
    b.append(cube(78, 91, 26, c["accent3"], c["accent"], c["accent2"]))
    b.append(
        f'<text x="122" y="115" font-size="68" font-weight="700" letter-spacing="-2.5">'
        f'<tspan fill="{c["fg"]}">crate</tspan><tspan fill="{c["accent"]}">share</tspan></text>'
    )
    b.append(text(56, 163, h["tagline"], 25, c["fg2"]))
    x = 56
    for label in h["chips"]:
        w = tw(label, 15) + 28
        b.append(rect(x, 186, w, 32, 16, c["card"], c["border"]))
        b.append(text(x + w / 2, 207, label, 15, c["fg2"], 500, "middle"))
        x += w + 10
    # 下半：在 Cargo 之上新增的功能，两行四格
    top = 252
    b.append(f'<line x1="40" y1="{top}" x2="{W - 40}" y2="{top}" stroke="{c["border"]}" stroke-width="1"/>')
    spacing = 1.6 if lang == "en" else 0.5
    b.append(text(40, top + 34, h["added"], 13, c["accent"], 700, spacing=spacing))
    gap, cols = 12, 4
    tile_w = (W - 80 - gap * (cols - 1)) / cols
    tile_h = 70
    for i, (kind, name, sub) in enumerate(h["features"]):
        tx = 40 + (i % cols) * (tile_w + gap)
        ty = top + 52 + (i // cols) * (tile_h + gap)
        b.append(rect(tx, ty, tile_w, tile_h, 12, c["card"], c["border"]))
        b.append(rect(tx + 14, ty + 17, 36, 36, 9, c["soft"]))
        b.append(glyph(kind, tx + 22, ty + 25, c))
        b.append(text(tx + 64, ty + 31, name, 16, c["fg"], 650))
        b.append(text(tx + 64, ty + 52, sub, 13.5, c["fg2"]))
    title = "crateshare: " + h["tagline"] + " " + "; ".join(n for _, n, _ in h["features"])
    return svg(W, H, title, lang, "".join(b), c)


# ---------------------------------------------------------------- stats


def stats(lang, c):
    t = TEXT[lang]
    W, H, gap = 1200, 214, 24
    cw = (W - 2 * gap) / 3
    rows = [
        (t["s1_label"], t["s1_value"], t["s1_vs"], t["s1_ctx"], 1.14 / 79.84),
        (t["s2_label"], t["s2_value"], t["s2_vs"], t["s2_ctx"], 7.72 / 43.07),
        (t["s3_label"], t["s3_value"], t["s3_vs"], t["s3_ctx"], 0.25 / 15.51),
    ]
    b = []
    for i, (label, value, vs, ctx, ratio) in enumerate(rows):
        x = i * (cw + gap)
        b.append(rect(x + 0.5, 0.5, cw - 1, H - 1, 16, c["bg"], c["border"]))
        b.append(text(x + 28, 46, label, 18, c["fg2"], 600))
        num, unit = value.rsplit(" ", 1)
        b.append(
            f'<text x="{x + 26:.1f}" y="114" font-weight="700" fill="{c["accent"]}" class="n" letter-spacing="-1.5">'
            f'<tspan font-size="60">{escape(num)}</tspan><tspan font-size="30" dx="8" letter-spacing="0">{escape(unit)}</tspan></text>'
        )
        b.append(text(x + 28, 146, vs, 18, c["fg2"], 400, cls="n"))
        # 一条刻度：整条是 Cargo 的量，蓝色是 crateshare 的
        bw = cw - 56
        b.append(rect(x + 28, 160, bw, 6, 3, c["track"]))
        b.append(rect(x + 28, 160, max(bw * ratio, 6), 6, 3, c["accent"]))
        b.append(text(x + 28, 194, ctx, 15, c["fg3"]))
    title = f"{rows[0][0]} {rows[0][1]}; {rows[1][0]} {rows[1][1]}; {rows[2][0]} {rows[2][1]}"
    return svg(W, H, title, lang, "".join(b), c)


# ---------------------------------------------------------------- flow


def arrow_head(x, y, color, direction="right", s=8):
    if direction == "right":
        pts = f"{x},{y} {x - s},{y - s * 0.6} {x - s},{y + s * 0.6}"
    else:
        pts = f"{x},{y} {x + s},{y - s * 0.6} {x + s},{y + s * 0.6}"
    return f'<polygon points="{pts}" fill="{color}"/>'


def flow(lang, c):
    t = TEXT[lang]
    W, H = 1200, 470
    b = [frame(W, H, c, 20)]
    # 左：三个副本
    lx, lw, ch = 36, 262, 92
    b.append(text(lx, 52, t["f_checkouts"], 17, c["fg2"], 600))
    names = ["~/app", "~/app-feature", "agents/7/app"]
    ys = [72, 178, 284]
    for name, y in zip(names, ys):
        b.append(rect(lx, y, lw, ch, 14, c["card"], c["border"]))
        b.append(cube(lx + 34, y + 44, 13, c["bg"], c["bg"], c["bg"], c["fg3"], 1.3))
        b.append(text(lx + 62, y + 42, name, 19, c["fg"], 500, cls="m"))
        b.append(text(lx + 62, y + 68, t["f_target"], 14, c["fg3"]))
    # 中：crateshare 三步
    mx, mw, my, mh = 424, 380, 72, 304
    b.append(rect(mx, my, mw, mh, 16, c["soft"], c["accent"], 1.5))
    b.append(cube(mx + 38, my + 46, 15, c["accent3"], c["accent"], c["accent2"]))
    b.append(text(mx + 66, my + 46, t["f_name"], 23, c["fg"], 700))
    b.append(text(mx + 66, my + 70, t["f_sub"], 14, c["fg2"]))
    for k, (a, s) in enumerate(((t["f1"], t["f1s"]), (t["f2"], t["f2s"]), (t["f3"], t["f3s"]))):
        y = my + 118 + k * 64
        b.append(f'<circle cx="{mx + 38}" cy="{y - 6}" r="14" fill="{c["accent"]}"/>')
        b.append(text(mx + 38, y - 1, str(k + 1), 15, "#ffffff", 700, "middle"))
        b.append(text(mx + 66, y, a, 17, c["fg"], 600))
        b.append(text(mx + 66, y + 23, s, 14, c["fg2"]))
    # 右：库
    rx, rw = 906, 258
    b.append(text(rx, 52, t["f_store"], 17, c["fg2"], 600))
    b.append(rect(rx, 72, rw, mh, 16, c["card"], c["border"]))
    b.append(text(rx + 22, 106, t["f_store_sub"], 15, c["fg3"]))
    chips = ["serde 1.0", "syn 2.0", "tokio 1.48", "libc 0.2", "my-core", "my-app", "build.rs run", "…"]
    for k, name in enumerate(chips):
        col, row = k % 2, k // 2
        x = rx + 22 + col * 116
        y = 126 + row * 56
        filled = name not in ("…",)
        b.append(rect(x, y, 106, 40, 10, c["soft"] if filled else c["bg"], c["accent3"] if filled else c["border"]))
        b.append(text(x + 53, y + 26, name, 14 if len(name) < 12 else 13, c["fg"] if filled else c["fg3"], 500, "middle", cls="m"))
    # 连线：副本汇到 crateshare，crateshare 入库
    for y in ys:
        cy = y + ch / 2
        b.append(
            f'<path d="M{lx + lw} {cy} C {lx + lw + 44} {cy}, {mx - 44} {my + mh / 2}, {mx - 6} {my + mh / 2}" '
            f'fill="none" stroke="{c["fg3"]}" stroke-width="1.5"/>'
        )
    b.append(arrow_head(mx - 1, my + mh / 2, c["fg3"]))
    bl = tw(t["f_build"], 14, mono=True) + 16
    b.append(rect((lx + lw + mx) / 2 - bl / 2 - 3, my + mh / 2 - 13, bl, 26, 13, c["bg"], c["border"]))
    b.append(text((lx + lw + mx) / 2 - 3, my + mh / 2 + 5, t["f_build"], 14, c["fg2"], 500, "middle", cls="m"))
    yy = my + mh / 2
    b.append(f'<line x1="{mx + mw}" y1="{yy}" x2="{rx - 6}" y2="{yy}" stroke="{c["accent"]}" stroke-width="2"/>')
    b.append(arrow_head(rx - 1, yy, c["accent"]))
    b.append(text((mx + mw + rx) / 2, yy - 12, t["f_put"], 14, c["accent"], 600, "middle"))
    # 回路：库以克隆方式恢复到各副本
    by = 416
    b.append(
        f'<path d="M{rx + rw / 2} {72 + mh} V {by} H {lx + lw / 2} V {ys[-1] + ch + 6}" fill="none" '
        f'stroke="{c["accent"]}" stroke-width="2" stroke-dasharray="7 6"/>'
    )
    b.append(
        f'<polygon points="{lx + lw / 2},{ys[-1] + ch + 2} {lx + lw / 2 - 6},{ys[-1] + ch + 12} '
        f'{lx + lw / 2 + 6},{ys[-1] + ch + 12}" fill="{c["accent"]}"/>'
    )
    label = t["f_back"]
    lw2 = tw(label, 16, bold=True) + 32
    b.append(rect((W - lw2) / 2, by - 17, lw2, 34, 17, c["bg"], c["accent"], 1.5))
    b.append(text(W / 2, by + 6, label, 16, c["accent"], 600, "middle"))
    title = f'{t["f_checkouts"]} → {t["f_name"]} → {t["f_store"]}'
    return svg(W, H, title, lang, "".join(b), c)


# ---------------------------------------------------------------- bench


def load_bench():
    spec = importlib.util.spec_from_file_location("charts", BENCH / "charts.py")
    charts = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(charts)
    return charts.parse((BENCH / "results/bench.txt").read_text())


def bench(lang, c, r):
    t = TEXT[lang]
    W, H = 1200, 330
    b = [frame(W, H, c, 20)]
    b.append(text(36, 54, t["b_title"], 21, c["fg"], 700))
    st, sh = r["stock"], r["share-lean"]
    panels = [
        (t["b_p1"], st["total"], sh["total"], lambda v: f'{v:.1f} {t["sec"]}',
         t["b_r1"].format(x=f'{st["total"] / sh["total"]:.1f}')),
        (t["b_p2"], st["disk5"], sh["disk5"], lambda v: f'{v:.1f} {t["gb"]}',
         t["b_r2"].format(p=f'{(1 - sh["disk5"] / st["disk5"]) * 100:.0f}')),
        (t["b_p3"], st["undo"], sh["undo"], lambda v: f'{v:.1f} {t["sec"]}',
         t["b_r3"].format(x=f'{st["undo"] / sh["undo"]:.1f}')),
    ]
    pw, gap, x0 = 352, 38, 36
    for i, (title, a, z, fmt, ratio) in enumerate(panels):
        x = x0 + i * (pw + gap)
        b.append(text(x, 104, title, 17, c["fg2"], 600))
        b.append(text(x + pw, 106, ratio, 23, c["accent"], 700, "end"))
        b.append(f'<line x1="{x}" y1="118" x2="{x + pw}" y2="118" stroke="{c["grid"]}" stroke-width="1"/>')
        top = max(a, z)
        for k, (name, v, col) in enumerate((("Cargo", a, c["stock"]), ("crateshare", z, c["accent"]))):
            y = 140 + k * 70
            b.append(text(x, y + 14, name, 15, c["fg2"] if k == 0 else c["fg"], 500 if k == 0 else 700))
            bw = (pw - 96) * v / top
            b.append(rect(x, y + 24, max(bw, 6), 26, 7, col))
            b.append(text(x + max(bw, 6) + 10, y + 43, fmt(v), 16, c["fg"], 600, cls="n"))
    b.append(text(36, H - 28, t["b_note"], 14, c["fg3"]))
    return svg(W, H, t["b_title"], lang, "".join(b), c)


def main():
    r = load_bench()
    for theme, c in THEMES.items():
        for lang in TEXT:
            (HERE / f"hero-{lang}-{theme}.svg").write_text(hero(lang, c))
            (HERE / f"stats-{lang}-{theme}.svg").write_text(stats(lang, c))
            (HERE / f"flow-{lang}-{theme}.svg").write_text(flow(lang, c))
            (HERE / f"bench-{lang}-{theme}.svg").write_text(bench(lang, c, r))


if __name__ == "__main__":
    main()
