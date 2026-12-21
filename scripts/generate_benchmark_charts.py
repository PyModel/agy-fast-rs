#!/usr/bin/env python3
"""Generate dark and light SVG benchmark charts from site/data/benchmarks.json."""

from __future__ import annotations

import argparse
import html
import json
import math
from pathlib import Path
from typing import Any

FONT_SANS = "-apple-system, BlinkMacSystemFont, 'Segoe UI', Inter, Helvetica, Arial, sans-serif"
FONT_MONO = "ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace"

THEMES: dict[str, dict[str, str]] = {
    "dark": {
        "bg0": "#0B0E12",
        "bg1": "#101318",
        "bg2": "#151A22",
        "panel": "#191E26",
        "panel_border": "#2D3540",
        "card": "#191E26",
        "card_border": "#2D3540",
        "grid": "#232A35",
        "dot": "#2D3540",
        "ink": "#F5F6F7",
        "muted": "#A8B3BC",
        "subtle": "#7B8591",
        "ts_bar": "#4B5563",
        "ts_text": "#CBD5E1",
        "rs_bar0": "#F97330",
        "rs_bar1": "#FB923C",
        "rules_ts": "#64748B",
        "schema_ts": "#475569",
        "rules_rs": "#FDBA74",
        "schema_rs": "#F97330",
        "badge_bg": "#0F2E22",
        "badge_border": "#1F6B4A",
        "badge_text": "#4ADE80",
        "accent": "#F97330",
        "cyan": "#FB923C",
        "divider": "#2D3540",
    },
    "light": {
        "bg0": "#FFFFFF",
        "bg1": "#F4F2ED",
        "bg2": "#EBE7DF",
        "panel": "#FFFFFF",
        "panel_border": "#DDD7CC",
        "card": "#FAF9F6",
        "card_border": "#DDD7CC",
        "grid": "#E5E0D6",
        "dot": "#D5CEC2",
        "ink": "#101318",
        "muted": "#5B646F",
        "subtle": "#6B7280",
        "ts_bar": "#94A3B8",
        "ts_text": "#334155",
        "rs_bar0": "#B4420A",
        "rs_bar1": "#F97330",
        "rules_ts": "#64748B",
        "schema_ts": "#94A3B8",
        "rules_rs": "#F97330",
        "schema_rs": "#B4420A",
        "badge_bg": "#DCFCE7",
        "badge_border": "#86EFAC",
        "badge_text": "#15803D",
        "accent": "#B4420A",
        "cyan": "#D95516",
        "divider": "#E5E0D6",
    },
}


def esc(text: str) -> str:
    return html.escape(text, quote=True)


def fmt_ms(val: float) -> str:
    if val >= 10:
        return f"{val:.1f} ms"
    return f"{val:.2f} ms"


def fmt_ratio(val: float) -> str:
    if val >= 10:
        return f"{val:.1f}x"
    return f"{val:.2f}x"


def fmt_int(val: int) -> str:
    return f"{val:,}"


def fmt_k(val: int) -> str:
    return f"{val / 1000.0:.1f}k"


def nice_ceil(value: float, step: float) -> float:
    return math.ceil(value / step) * step


def svg_header(width: int, height: int, theme: str, aria_label: str, uid: str) -> list[str]:
    t = THEMES[theme]
    dot_op = "0.42" if theme == "dark" else "0.50"
    return [
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {width} {height}" width="{width}" height="{height}" fill="none" role="img" aria-label="{esc(aria_label)}">',
        "  <defs>",
        f'    <linearGradient id="bg-{uid}" x1="0" y1="0" x2="{width}" y2="{height}" gradientUnits="userSpaceOnUse">',
        f'      <stop offset="0%" stop-color="{t["bg0"]}" />',
        f'      <stop offset="55%" stop-color="{t["bg1"]}" />',
        f'      <stop offset="100%" stop-color="{t["bg2"]}" />',
        "    </linearGradient>",
        f'    <linearGradient id="top-{uid}" x1="80" y1="0" x2="{width - 80}" y2="0" gradientUnits="userSpaceOnUse">',
        f'      <stop offset="0%" stop-color="{t["rs_bar0"]}" stop-opacity="0" />',
        f'      <stop offset="30%" stop-color="{t["rs_bar0"]}" stop-opacity="0.9" />',
        f'      <stop offset="70%" stop-color="{t["rs_bar1"]}" stop-opacity="0.9" />',
        f'      <stop offset="100%" stop-color="{t["rs_bar1"]}" stop-opacity="0" />',
        "    </linearGradient>",
        f'    <linearGradient id="rsbar-{uid}" x1="0" y1="0" x2="1" y2="0">',
        f'      <stop offset="0%" stop-color="{t["rs_bar0"]}" />',
        f'      <stop offset="100%" stop-color="{t["rs_bar1"]}" />',
        "    </linearGradient>",
        f'    <pattern id="dots-{uid}" width="24" height="24" patternUnits="userSpaceOnUse">',
        f'      <circle cx="12" cy="12" r="0.9" fill="{t["dot"]}" fill-opacity="{dot_op}" />',
        "    </pattern>",
        f'    <clipPath id="clip-{uid}">',
        f'      <rect width="{width}" height="{height}" rx="18" />',
        "    </clipPath>",
        "  </defs>",
        f'  <g clip-path="url(#clip-{uid})">',
        f'    <rect width="{width}" height="{height}" rx="18" fill="url(#bg-{uid})" />',
        f'    <rect width="{width}" height="{height}" fill="url(#dots-{uid})" />',
        f'    <rect x="0" y="0" width="{width}" height="2.5" fill="url(#top-{uid})" />',
        f'    <rect x="0.75" y="0.75" width="{width - 1.5}" height="{height - 1.5}" rx="17.25" stroke="{t["panel_border"]}" stroke-width="1.5" />',
    ]


def kpi_cards(
    cards: list[tuple[str, str, str]],
    x: int,
    y: int,
    total_w: int,
    theme: str,
) -> list[str]:
    t = THEMES[theme]
    gap = 16
    card_w = (total_w - gap * (len(cards) - 1)) / len(cards)
    out: list[str] = []
    for idx, (value, title, detail) in enumerate(cards):
        cx = x + idx * (card_w + gap)
        out.append(
            f'    <rect x="{cx:.1f}" y="{y}" width="{card_w:.1f}" height="82" rx="12" fill="{t["card"]}" stroke="{t["card_border"]}" stroke-width="1.2" />'
        )
        out.append(
            f'    <text x="{cx + 16:.1f}" y="{y + 33}" fill="{t["accent"]}" font-family="{FONT_MONO}" font-size="26" font-weight="700">{esc(value)}</text>'
        )
        out.append(
            f'    <text x="{cx + 16:.1f}" y="{y + 54}" fill="{t["ink"]}" font-family="{FONT_SANS}" font-size="13" font-weight="600">{esc(title)}</text>'
        )
        out.append(
            f'    <text x="{cx + 16:.1f}" y="{y + 71}" fill="{t["muted"]}" font-family="{FONT_MONO}" font-size="11">{esc(detail)}</text>'
        )
    return out


def render_speed_chart(data: dict[str, Any], theme: str) -> str:
    t = THEMES[theme]
    vs = data["vsTypescript"]
    ref = vs["reference"]
    proj = data["project"]
    env = data["environment"]
    poly = vs["latency"]["polyglot"]
    hook = vs["latency"]["sessionStart"]
    out6 = vs["latency"]["outline6RustFiles"]
    rss = vs["memoryRssMb"]

    width, height = 1200, 796
    uid = f"spd-{theme}"
    lines = svg_header(
        width,
        height,
        theme,
        "Speed and peak memory benchmark comparing agy-fast-rs (Rust) to INK-Q/agy-fast (TypeScript/Node.js)",
        uid,
    )

    # Header
    lines.append(
        f'    <text x="40" y="50" fill="{t["ink"]}" font-family="{FONT_SANS}" font-size="26" font-weight="750" letter-spacing="-0.5">'
        f'Speed &amp; Memory: <tspan fill="{t["accent"]}">agy-fast-rs</tspan> (Rust) vs agy-fast (TypeScript)</text>'
    )
    subtitle = (
        f'v{proj["version"]} (Rust 2024) vs INK-Q/agy-fast v{ref["version"]} ({ref["runtime"]}) · '
        f'{env["cpu"]} ({env["os"]}) · {vs["samples"]} interleaved samples (p50, lower is better)'
    )
    lines.append(
        f'    <text x="40" y="75" fill="{t["muted"]}" font-family="{FONT_SANS}" font-size="13.5">{esc(subtitle)}</text>'
    )

    # Legend in header right
    leg_x = 878
    lines.append(f'    <rect x="{leg_x}" y="35" width="12" height="12" rx="3" fill="{t["ts_bar"]}" />')
    lines.append(
        f'    <text x="{leg_x + 18}" y="45" fill="{t["muted"]}" font-family="{FONT_SANS}" font-size="12.5" font-weight="600">TypeScript v{esc(ref["version"])}</text>'
    )
    lines.append(f'    <rect x="{leg_x + 150}" y="35" width="12" height="12" rx="3" fill="url(#rsbar-{uid})" />')
    lines.append(
        f'    <text x="{leg_x + 168}" y="45" fill="{t["ink"]}" font-family="{FONT_SANS}" font-size="12.5" font-weight="700">Rust v{esc(proj["version"])}</text>'
    )

    # 4 Headline KPI cards
    cards = [
        (
            f'{poly["search4"]["p50Speedup"]["ink"]:.1f}x faster',
            "4-query batch_search",
            f'{fmt_ms(poly["search4"]["ink"]["p50Ms"])} -> {fmt_ms(poly["search4"]["candidate"]["p50Ms"])}',
        ),
        (
            f'{out6["p50Speedup"]:.1f}x faster',
            "6-file Rust skeleton",
            f'{fmt_ms(out6["ts"]["p50Ms"])} -> {fmt_ms(out6["rust"]["p50Ms"])}',
        ),
        (
            f'{poly["initialize"]["p50Speedup"]["ink"]:.1f}x faster',
            "MCP cold start",
            f'{fmt_ms(poly["initialize"]["ink"]["p50Ms"])} -> {fmt_ms(poly["initialize"]["candidate"]["p50Ms"])}',
        ),
        (
            f'{rss["reductionRatio"]:.2f}x less RAM',
            f'Peak RSS (-{rss["savedPct"]:.0f}%)',
            f'{rss["ts"]:.1f} MB -> {rss["rust"]:.1f} MB',
        ),
    ]
    lines.extend(kpi_cards(cards, 40, 94, 1120, theme))

    # Panel 1: Heavy workloads & startup (0..max_ms, full width 1120)
    p1_x, p1_y, p1_w, p1_h = 40, 194, 1120, 294
    lines.append(
        f'    <rect x="{p1_x}" y="{p1_y}" width="{p1_w}" height="{p1_h}" rx="14" fill="{t["panel"]}" stroke="{t["panel_border"]}" stroke-width="1.2" />'
    )
    lines.append(
        f'    <text x="{p1_x + 20}" y="{p1_y + 28}" fill="{t["ink"]}" font-family="{FONT_SANS}" font-size="14.5" font-weight="700">Startup, Hook &amp; Search Latency (2,000-file polyglot repo &amp; real-repo hook)</text>'
    )
    lines.append(
        f'    <text x="{p1_x + p1_w - 20}" y="{p1_y + 28}" text-anchor="end" fill="{t["muted"]}" font-family="{FONT_MONO}" font-size="11.5">p50 median (ms) · linear scale</text>'
    )

    heavy_rows = [
        (
            "SessionStart hook",
            "Fresh process + git/repo snapshot",
            hook["ts"]["p50Ms"],
            hook["rust"]["p50Ms"],
            hook["p50Speedup"],
        ),
        (
            "Warm batch_search (4 queries)",
            "TS + Go + Python + Rust tokens",
            poly["search4"]["ink"]["p50Ms"],
            poly["search4"]["candidate"]["p50Ms"],
            poly["search4"]["p50Speedup"]["ink"],
        ),
        (
            "MCP cold start (initialize)",
            "Process spawn -> initialize ready",
            poly["initialize"]["ink"]["p50Ms"],
            poly["initialize"]["candidate"]["p50Ms"],
            poly["initialize"]["p50Speedup"]["ink"],
        ),
        (
            "Cold firstSearch (1 query)",
            "Fresh process first search",
            poly["firstSearch"]["ink"]["p50Ms"],
            poly["firstSearch"]["candidate"]["p50Ms"],
            poly["firstSearch"]["p50Speedup"]["ink"],
        ),
        (
            "Warm batch_search (1 query)",
            "Steady-state indexed search",
            poly["search1"]["ink"]["p50Ms"],
            poly["search1"]["candidate"]["p50Ms"],
            poly["search1"]["p50Speedup"]["ink"],
        ),
    ]
    heavy_max = nice_ceil(max(max(r[2], r[3]) for r in heavy_rows) * 1.05, 20.0)
    label_x = p1_x + 20
    bar_x = p1_x + 290
    bar_w = 600
    badge_x = p1_x + p1_w - 116

    # Vertical grid lines for Panel 1
    grid_top = p1_y + 44
    grid_bot = p1_y + p1_h - 24
    tick_step = max(10, int(heavy_max // 4))
    for tick in range(0, int(heavy_max) + 1, tick_step):
        gx = bar_x + (tick / heavy_max) * bar_w
        lines.append(
            f'    <line x1="{gx:.1f}" y1="{grid_top}" x2="{gx:.1f}" y2="{grid_bot}" stroke="{t["grid"]}" stroke-width="1" />'
        )
        lines.append(
            f'    <text x="{gx:.1f}" y="{grid_bot + 14}" text-anchor="middle" fill="{t["subtle"]}" font-family="{FONT_MONO}" font-size="10.5">{tick} ms</text>'
        )

    for idx, (label, sub, ts_v, rs_v, spd) in enumerate(heavy_rows):
        ry = p1_y + 52 + idx * 44
        lines.append(
            f'    <text x="{label_x}" y="{ry + 12}" fill="{t["ink"]}" font-family="{FONT_SANS}" font-size="13" font-weight="650">{esc(label)}</text>'
        )
        lines.append(
            f'    <text x="{label_x}" y="{ry + 28}" fill="{t["muted"]}" font-family="{FONT_SANS}" font-size="11">{esc(sub)}</text>'
        )
        w_ts = max(4.0, (ts_v / heavy_max) * bar_w)
        w_rs = max(4.0, (rs_v / heavy_max) * bar_w)
        lines.append(
            f'    <rect x="{bar_x}" y="{ry + 1}" width="{w_ts:.1f}" height="12" rx="4" fill="{t["ts_bar"]}" />'
        )
        lines.append(
            f'    <text x="{bar_x + w_ts + 8:.1f}" y="{ry + 11}" fill="{t["ts_text"]}" font-family="{FONT_MONO}" font-size="11">{esc(fmt_ms(ts_v))}</text>'
        )
        lines.append(
            f'    <rect x="{bar_x}" y="{ry + 17}" width="{w_rs:.1f}" height="12" rx="4" fill="url(#rsbar-{uid})" />'
        )
        lines.append(
            f'    <text x="{bar_x + w_rs + 8:.1f}" y="{ry + 27}" fill="{t["ink"]}" font-family="{FONT_MONO}" font-size="11" font-weight="700">{esc(fmt_ms(rs_v))}</text>'
        )
        lines.append(
            f'    <rect x="{badge_x}" y="{ry + 4}" width="96" height="24" rx="12" fill="{t["badge_bg"]}" stroke="{t["badge_border"]}" stroke-width="1" />'
        )
        lines.append(
            f'    <text x="{badge_x + 48}" y="{ry + 20}" text-anchor="middle" fill="{t["badge_text"]}" font-family="{FONT_MONO}" font-size="11.5" font-weight="700">{esc(fmt_ratio(spd))} faster</text>'
        )

    # Panel 2 (Bottom-left): Fast sub-10ms tool calls
    p2_x, p2_y, p2_w, p2_h = 40, 506, 700, 238
    lines.append(
        f'    <rect x="{p2_x}" y="{p2_y}" width="{p2_w}" height="{p2_h}" rx="14" fill="{t["panel"]}" stroke="{t["panel_border"]}" stroke-width="1.2" />'
    )
    lines.append(
        f'    <text x="{p2_x + 20}" y="{p2_y + 28}" fill="{t["ink"]}" font-family="{FONT_SANS}" font-size="14.5" font-weight="700">Sub-10 ms Tool Calls (p50, lower is better)</text>'
    )
    fast_rows = [
        (
            "quick_outline (6 Rust files)",
            out6["ts"]["p50Ms"],
            out6["rust"]["p50Ms"],
            out6["p50Speedup"],
        ),
        (
            "run_checks (2 echo cmds)",
            poly["checks"]["ink"]["p50Ms"],
            poly["checks"]["candidate"]["p50Ms"],
            poly["checks"]["p50Speedup"]["ink"],
        ),
        (
            "read_slices (line range)",
            poly["slice"]["ink"]["p50Ms"],
            poly["slice"]["candidate"]["p50Ms"],
            poly["slice"]["p50Speedup"]["ink"],
        ),
        (
            "apply_edits (dryRun)",
            poly["editPreview"]["ink"]["p50Ms"],
            poly["editPreview"]["candidate"]["p50Ms"],
            poly["editPreview"]["p50Speedup"]["ink"],
        ),
    ]
    fast_max = nice_ceil(max(max(r[1], r[2]) for r in fast_rows) * 1.12, 2.0)
    f_bar_x = p2_x + 215
    f_bar_w = 285
    f_badge_x = p2_x + p2_w - 110
    f_grid_top = p2_y + 42
    f_grid_bot = p2_y + p2_h - 24
    for i_tick in range(5):
        tv = (fast_max / 4.0) * i_tick
        gx = f_bar_x + (tv / fast_max) * f_bar_w
        lines.append(
            f'    <line x1="{gx:.1f}" y1="{f_grid_top}" x2="{gx:.1f}" y2="{f_grid_bot}" stroke="{t["grid"]}" stroke-width="1" />'
        )
        lines.append(
            f'    <text x="{gx:.1f}" y="{f_grid_bot + 14}" text-anchor="middle" fill="{t["subtle"]}" font-family="{FONT_MONO}" font-size="10">{tv:.0f} ms</text>'
        )

    for idx, (label, ts_v, rs_v, spd) in enumerate(fast_rows):
        ry = p2_y + 48 + idx * 41
        lines.append(
            f'    <text x="{p2_x + 20}" y="{ry + 20}" fill="{t["ink"]}" font-family="{FONT_SANS}" font-size="12.5" font-weight="650">{esc(label)}</text>'
        )
        w_ts = max(4.0, (ts_v / fast_max) * f_bar_w)
        w_rs = max(4.0, (rs_v / fast_max) * f_bar_w)
        lines.append(
            f'    <rect x="{f_bar_x}" y="{ry + 2}" width="{w_ts:.1f}" height="11" rx="3.5" fill="{t["ts_bar"]}" />'
        )
        lines.append(
            f'    <text x="{f_bar_x + w_ts + 6:.1f}" y="{ry + 11}" fill="{t["ts_text"]}" font-family="{FONT_MONO}" font-size="10.5">{esc(fmt_ms(ts_v))}</text>'
        )
        lines.append(
            f'    <rect x="{f_bar_x}" y="{ry + 16}" width="{w_rs:.1f}" height="11" rx="3.5" fill="url(#rsbar-{uid})" />'
        )
        lines.append(
            f'    <text x="{f_bar_x + w_rs + 6:.1f}" y="{ry + 25}" fill="{t["ink"]}" font-family="{FONT_MONO}" font-size="10.5" font-weight="700">{esc(fmt_ms(rs_v))}</text>'
        )
        lines.append(
            f'    <rect x="{f_badge_x}" y="{ry + 4}" width="90" height="22" rx="11" fill="{t["badge_bg"]}" stroke="{t["badge_border"]}" stroke-width="1" />'
        )
        lines.append(
            f'    <text x="{f_badge_x + 45}" y="{ry + 19}" text-anchor="middle" fill="{t["badge_text"]}" font-family="{FONT_MONO}" font-size="11" font-weight="700">{esc(fmt_ratio(spd))} faster</text>'
        )

    # Panel 3 (Bottom-right): Peak Memory RSS (MB)
    p3_x, p3_y, p3_w, p3_h = 758, 506, 402, 238
    lines.append(
        f'    <rect x="{p3_x}" y="{p3_y}" width="{p3_w}" height="{p3_h}" rx="14" fill="{t["panel"]}" stroke="{t["panel_border"]}" stroke-width="1.2" />'
    )
    lines.append(
        f'    <text x="{p3_x + 20}" y="{p3_y + 28}" fill="{t["ink"]}" font-family="{FONT_SANS}" font-size="14.5" font-weight="700">Peak Process Memory (RSS)</text>'
    )
    lines.append(
        f'    <text x="{p3_x + 20}" y="{p3_y + 46}" fill="{t["muted"]}" font-family="{FONT_SANS}" font-size="11.5">initialize + tools/list + search (median of 5 runs)</text>'
    )

    rss_max = nice_ceil(max(rss["ts"], rss["rust"]) * 1.15, 10.0)
    m_bar_x = p3_x + 20
    m_bar_w = p3_w - 115
    w_ts_m = max(8.0, (rss["ts"] / rss_max) * m_bar_w)
    w_rs_m = max(8.0, (rss["rust"] / rss_max) * m_bar_w)

    lines.append(
        f'    <text x="{m_bar_x}" y="{p3_y + 76}" fill="{t["ts_text"]}" font-family="{FONT_SANS}" font-size="12" font-weight="600">TypeScript / {esc(ref["runtime"])}</text>'
    )
    lines.append(
        f'    <rect x="{m_bar_x}" y="{p3_y + 84}" width="{w_ts_m:.1f}" height="20" rx="6" fill="{t["ts_bar"]}" />'
    )
    lines.append(
        f'    <text x="{m_bar_x + w_ts_m + 10:.1f}" y="{p3_y + 99}" fill="{t["ts_text"]}" font-family="{FONT_MONO}" font-size="12.5" font-weight="600">{rss["ts"]:.2f} MB</text>'
    )

    lines.append(
        f'    <text x="{m_bar_x}" y="{p3_y + 128}" fill="{t["ink"]}" font-family="{FONT_SANS}" font-size="12" font-weight="700">agy-fast-rs (Pure Rust static binary)</text>'
    )
    lines.append(
        f'    <rect x="{m_bar_x}" y="{p3_y + 136}" width="{w_rs_m:.1f}" height="20" rx="6" fill="url(#rsbar-{uid})" />'
    )
    lines.append(
        f'    <text x="{m_bar_x + w_rs_m + 10:.1f}" y="{p3_y + 151}" fill="{t["ink"]}" font-family="{FONT_MONO}" font-size="12.5" font-weight="700">{rss["rust"]:.2f} MB</text>'
    )

    lines.append(
        f'    <rect x="{m_bar_x}" y="{p3_y + 174}" width="{p3_w - 40}" height="46" rx="10" fill="{t["card"]}" stroke="{t["card_border"]}" stroke-width="1" />'
    )
    lines.append(
        f'    <text x="{m_bar_x + 14}" y="{p3_y + 194}" fill="{t["badge_text"]}" font-family="{FONT_MONO}" font-size="12.5" font-weight="700">-{rss["savedPct"]:.1f}% RAM ({rss["reductionRatio"]:.2f}x smaller footprint)</text>'
    )
    lines.append(
        f'    <text x="{m_bar_x + 14}" y="{p3_y + 211}" fill="{t["muted"]}" font-family="{FONT_SANS}" font-size="11">Single {env["binaryMb"]:.2f} MB binary · Zero Node.js · Zero OpenSSL</text>'
    )

    # Footer
    footer = (
        f'Reproducible: ./evals/measure_docs_benchmarks.sh --ink <INK-Q/agy-fast> --samples {vs["samples"]} · '
        f'Rust {proj["gitSha"]} vs TS {ref["gitSha"]} · Measured {data["generatedAtUtc"]}'
    )
    lines.append(
        f'    <text x="40" y="{height - 20}" fill="{t["subtle"]}" font-family="{FONT_MONO}" font-size="11">{esc(footer)}</text>'
    )
    lines.append("  </g>")
    lines.append("</svg>")
    return "\n".join(lines) + "\n"


def render_tokens_chart(data: dict[str, Any], theme: str) -> str:
    t = THEMES[theme]
    vs = data["vsTypescript"]
    ref = vs["reference"]
    proj = data["project"]
    po = vs["promptOverheadPerTurn"]
    comp = data["contextCompression"]
    q6 = comp["quickOutline6RustFiles"]
    s2 = comp["readSlices2Symbols"]

    ts_rules_tok = po["rules"]["ts"]["estTokens"]
    ts_schema_tok = po["schema"]["ts"]["estTokens"]
    ts_tot = po["combined"]["tsDefault"]["estTokens"]

    rs_def_rules_tok = po["rules"]["rustDefault"]["estTokens"]
    rs_def_schema_tok = po["schema"]["rustFull"]["estTokens"]
    rs_def_tot = po["combined"]["rustDefault"]["estTokens"]

    rs_cmp_rules_tok = po["rules"]["rustCompact"]["estTokens"]
    rs_min_schema_tok = po["schema"]["rustMinimalProfile"]["estTokens"]
    rs_cmp_tot = po["combined"]["rustCompactMinimal"]["estTokens"]

    rs_ro_schema_tok = po["schema"]["rustReadonlyProfile"]["estTokens"]
    rs_ro_tot = rs_cmp_rules_tok + rs_ro_schema_tok
    rs_ro_saved_pct = round((1.0 - rs_ro_tot / ts_tot) * 100.0, 1)
    rs_ro_saved_40 = (ts_tot - rs_ro_tot) * 40

    width, height = 1200, 680
    uid = f"tok-{theme}"
    lines = svg_header(
        width,
        height,
        theme,
        "Token savings and per-turn prompt overhead comparing agy-fast-rs to INK-Q/agy-fast TypeScript and raw file reads",
        uid,
    )

    # Header
    lines.append(
        f'    <text x="40" y="50" fill="{t["ink"]}" font-family="{FONT_SANS}" font-size="26" font-weight="750" letter-spacing="-0.5">'
        f'Token Savings: <tspan fill="{t["accent"]}">agy-fast-rs</tspan> vs TypeScript &amp; Raw File Reads</text>'
    )
    subtitle = (
        f'Exact measured bytes &amp; estimated tokens (ceil(bytes / 4)) · '
        f'v{proj["version"]} vs INK-Q/agy-fast v{ref["version"]} on real repository files'
    )
    lines.append(
        f'    <text x="40" y="75" fill="{t["muted"]}" font-family="{FONT_SANS}" font-size="13.5">{subtitle}</text>'
    )

    # 4 Headline KPI cards
    cards = [
        (
            f'-{po["rules"]["rustDefault"]["savedPct"]:.1f}% rules',
            "Always-on rules vs TS",
            f'{fmt_int(ts_rules_tok)} -> {fmt_int(rs_def_rules_tok)} tok (-{po["rules"]["rustCompact"]["savedPct"]:.1f}% compact)',
        ),
        (
            f'-{fmt_k(po["combined"]["rustCompactMinimal"]["savedTokens40Turns"])} tok',
            "Saved per 40-turn session",
            f'-{po["combined"]["rustCompactMinimal"]["savedPct"]:.1f}%/turn vs TS (compact+min)',
        ),
        (
            f'{q6["reductionRatio"]:.1f}x fewer',
            f'quick_outline (-{q6["tokensSavedPct"]:.1f}%)',
            f'{fmt_int(q6["rawEstTokens"])} -> {fmt_int(q6["batchedEstTokens"])} tok (6 files)',
        ),
        (
            f'{s2["reductionRatio"]:.1f}x fewer',
            f'read_slices (-{s2["tokensSavedPct"]:.1f}%)',
            f'{fmt_int(s2["rawEstTokens"])} -> {fmt_int(s2["batchedEstTokens"])} tok (2 symbols)',
        ),
    ]
    lines.extend(kpi_cards(cards, 40, 94, 1120, theme))

    # Left Panel: Per-Turn Prompt Overhead (TS vs Rust, stacked Rules + Schema)
    lp_x, lp_y, lp_w, lp_h = 40, 196, 560, 426
    lines.append(
        f'    <rect x="{lp_x}" y="{lp_y}" width="{lp_w}" height="{lp_h}" rx="14" fill="{t["panel"]}" stroke="{t["panel_border"]}" stroke-width="1.2" />'
    )
    lines.append(
        f'    <text x="{lp_x + 20}" y="{lp_y + 30}" fill="{t["ink"]}" font-family="{FONT_SANS}" font-size="15" font-weight="700">Per-Turn Prompt Overhead (TS vs Rust)</text>'
    )
    lines.append(
        f'    <text x="{lp_x + 20}" y="{lp_y + 49}" fill="{t["muted"]}" font-family="{FONT_SANS}" font-size="11.5">Paid on every model turn: rules/AGENTS.md + tools/list MCP schema</text>'
    )

    # Stacked legend
    lines.append(f'    <rect x="{lp_x + 20}" y="{lp_y + 62}" width="11" height="11" rx="2.5" fill="{t["rules_rs"]}" />')
    lines.append(
        f'    <text x="{lp_x + 37}" y="{lp_y + 72}" fill="{t["muted"]}" font-family="{FONT_SANS}" font-size="11.5">rules/AGENTS.md</text>'
    )
    lines.append(f'    <rect x="{lp_x + 158}" y="{lp_y + 62}" width="11" height="11" rx="2.5" fill="{t["schema_rs"]}" />')
    lines.append(
        f'    <text x="{lp_x + 175}" y="{lp_y + 72}" fill="{t["muted"]}" font-family="{FONT_SANS}" font-size="11.5">tools/list MCP schema</text>'
    )
    lines.append(f'    <rect x="{lp_x + 324}" y="{lp_y + 62}" width="11" height="11" rx="2.5" fill="{t["rules_ts"]}" />')
    lines.append(
        f'    <text x="{lp_x + 341}" y="{lp_y + 72}" fill="{t["muted"]}" font-family="{FONT_SANS}" font-size="11.5">TypeScript baseline</text>'
    )

    turn_rows = [
        (
            f'agy-fast TS v{ref["version"]} (default)',
            f'Rules {fmt_int(ts_rules_tok)} + Schema {fmt_int(ts_schema_tok)} tok',
            ts_rules_tok,
            ts_schema_tok,
            ts_tot,
            "Baseline",
            True,
        ),
        (
            f'agy-fast-rs v{proj["version"]} (default)',
            f'Rules {fmt_int(rs_def_rules_tok)} + Schema {fmt_int(rs_def_schema_tok)} tok · -{fmt_k(po["combined"]["rustDefault"]["savedTokens40Turns"])}/40 turns',
            rs_def_rules_tok,
            rs_def_schema_tok,
            rs_def_tot,
            f'-{po["combined"]["rustDefault"]["savedPct"]:.1f}%',
            False,
        ),
        (
            "agy-fast-rs (compact + minimal 3-tool)",
            f'Rules {fmt_int(rs_cmp_rules_tok)} + Schema {fmt_int(rs_min_schema_tok)} tok · -{fmt_k(po["combined"]["rustCompactMinimal"]["savedTokens40Turns"])}/40 turns',
            rs_cmp_rules_tok,
            rs_min_schema_tok,
            rs_cmp_tot,
            f'-{po["combined"]["rustCompactMinimal"]["savedPct"]:.1f}%',
            False,
        ),
        (
            "agy-fast-rs (compact + readonly 3-tool)",
            f'Rules {fmt_int(rs_cmp_rules_tok)} + Schema {fmt_int(rs_ro_schema_tok)} tok · -{fmt_k(rs_ro_saved_40)}/40 turns',
            rs_cmp_rules_tok,
            rs_ro_schema_tok,
            rs_ro_tot,
            f'-{rs_ro_saved_pct:.1f}%',
            False,
        ),
    ]
    turn_max = nice_ceil(ts_tot * 1.08, 400.0)
    l_bar_x = lp_x + 20
    l_bar_w = lp_w - 170

    # Subtle vertical grid lines for Left Panel
    l_grid_top = lp_y + 84
    axis_y = lp_y + lp_h - 24
    for i_tick in range(5):
        tv = int((turn_max / 4.0) * i_tick)
        gx = l_bar_x + (tv / turn_max) * l_bar_w
        lines.append(
            f'    <line x1="{gx:.1f}" y1="{l_grid_top}" x2="{gx:.1f}" y2="{axis_y - 4}" stroke="{t["grid"]}" stroke-width="1" />'
        )
        lines.append(
            f'    <text x="{gx:.1f}" y="{axis_y + 10}" text-anchor="middle" fill="{t["subtle"]}" font-family="{FONT_MONO}" font-size="10">{fmt_int(tv)}</text>'
        )

    for idx, (label, detail, r_tok, s_tok, tot_tok, badge, is_ts) in enumerate(turn_rows):
        ry = lp_y + 92 + idx * 74
        lines.append(
            f'    <text x="{l_bar_x}" y="{ry + 14}" fill="{t["ts_text"] if is_ts else t["ink"]}" font-family="{FONT_SANS}" font-size="13" font-weight="{"600" if is_ts else "700"}">{esc(label)}</text>'
        )
        lines.append(
            f'    <text x="{l_bar_x}" y="{ry + 30}" fill="{t["muted"]}" font-family="{FONT_MONO}" font-size="10.8">{esc(detail)}</text>'
        )
        w_rules = max(6.0, (r_tok / turn_max) * l_bar_w)
        w_schema = max(6.0, (s_tok / turn_max) * l_bar_w)
        c_rules = t["rules_ts"] if is_ts else t["rules_rs"]
        c_schema = t["schema_ts"] if is_ts else t["schema_rs"]
        lines.append(
            f'    <rect x="{l_bar_x}" y="{ry + 38}" width="{w_rules:.1f}" height="20" rx="4" fill="{c_rules}" />'
        )
        lines.append(
            f'    <rect x="{l_bar_x + w_rules + 2:.1f}" y="{ry + 38}" width="{w_schema:.1f}" height="20" rx="4" fill="{c_schema}" />'
        )
        tot_x = l_bar_x + w_rules + w_schema + 10
        lines.append(
            f'    <text x="{tot_x:.1f}" y="{ry + 52}" fill="{t["ts_text"] if is_ts else t["ink"]}" font-family="{FONT_MONO}" font-size="11.5" font-weight="700">{fmt_int(tot_tok)} tok</text>'
        )
        bx = lp_x + lp_w - 92
        if is_ts:
            lines.append(
                f'    <rect x="{bx}" y="{ry + 2}" width="72" height="22" rx="11" fill="{t["card"]}" stroke="{t["card_border"]}" stroke-width="1" />'
            )
            lines.append(
                f'    <text x="{bx + 36}" y="{ry + 17}" text-anchor="middle" fill="{t["muted"]}" font-family="{FONT_MONO}" font-size="10.5" font-weight="600">{esc(badge)}</text>'
            )
        else:
            lines.append(
                f'    <rect x="{bx}" y="{ry + 2}" width="72" height="22" rx="11" fill="{t["badge_bg"]}" stroke="{t["badge_border"]}" stroke-width="1" />'
            )
            lines.append(
                f'    <text x="{bx + 36}" y="{ry + 17}" text-anchor="middle" fill="{t["badge_text"]}" font-family="{FONT_MONO}" font-size="11" font-weight="700">{esc(badge)}</text>'
            )

    # Right Panel: Context Compression vs Unbatched Raw Reads
    rp_x, rp_y, rp_w, rp_h = 618, 196, 542, 426
    lines.append(
        f'    <rect x="{rp_x}" y="{rp_y}" width="{rp_w}" height="{rp_h}" rx="14" fill="{t["panel"]}" stroke="{t["panel_border"]}" stroke-width="1.2" />'
    )
    lines.append(
        f'    <text x="{rp_x + 20}" y="{rp_y + 30}" fill="{t["ink"]}" font-family="{FONT_SANS}" font-size="15" font-weight="700">Context Compression (vs Raw File Reads)</text>'
    )
    lines.append(
        f'    <text x="{rp_x + 20}" y="{rp_y + 49}" fill="{t["muted"]}" font-family="{FONT_SANS}" font-size="11.5">Real agy-fast-rs Rust modules · Bounded inline cap &lt;= 9.6 KB (~2.4k tok)</text>'
    )

    lines.append(f'    <rect x="{rp_x + 20}" y="{rp_y + 62}" width="11" height="11" rx="2.5" fill="{t["ts_bar"]}" />')
    lines.append(
        f'    <text x="{rp_x + 37}" y="{rp_y + 72}" fill="{t["muted"]}" font-family="{FONT_SANS}" font-size="11.5">Full file reads (est. tokens)</text>'
    )
    lines.append(f'    <rect x="{rp_x + 215}" y="{rp_y + 62}" width="11" height="11" rx="2.5" fill="url(#rsbar-{uid})" />')
    lines.append(
        f'    <text x="{rp_x + 232}" y="{rp_y + 72}" fill="{t["ink"]}" font-family="{FONT_SANS}" font-size="11.5" font-weight="650">agy-fast-rs output</text>'
    )

    comp_rows = [
        (
            "quick_outline (6 installer .rs files)",
            f'{q6["rawBytes"] / 1000:.1f} KB raw -> {q6["batchedBytes"] / 1000:.1f} KB skeleton',
            q6["rawEstTokens"],
            q6["batchedEstTokens"],
            f'{q6["reductionRatio"]:.1f}x fewer (-{q6["tokensSavedPct"]:.1f}%)',
        ),
        (
            "read_slices (2 symbols from 2 .rs files)",
            f'{s2["rawBytes"] / 1000:.1f} KB raw -> {s2["batchedBytes"] / 1000:.1f} KB targeted slices',
            s2["rawEstTokens"],
            s2["batchedEstTokens"],
            f'{s2["reductionRatio"]:.1f}x fewer (-{s2["tokensSavedPct"]:.1f}%)',
        ),
    ]
    comp_max = nice_ceil(max(r[2] for r in comp_rows) * 1.05, 10000.0)
    r_bar_x = rp_x + 20
    r_bar_w = rp_w - 135

    for idx, (label, detail, raw_tok, out_tok, badge) in enumerate(comp_rows):
        ry = rp_y + 96 + idx * 108
        lines.append(
            f'    <text x="{r_bar_x}" y="{ry + 14}" fill="{t["ink"]}" font-family="{FONT_SANS}" font-size="13.5" font-weight="700">{esc(label)}</text>'
        )
        lines.append(
            f'    <text x="{r_bar_x}" y="{ry + 31}" fill="{t["muted"]}" font-family="{FONT_MONO}" font-size="11">{esc(detail)}</text>'
        )
        bx = rp_x + rp_w - 166
        lines.append(
            f'    <rect x="{bx}" y="{ry + 1}" width="146" height="23" rx="11.5" fill="{t["badge_bg"]}" stroke="{t["badge_border"]}" stroke-width="1" />'
        )
        lines.append(
            f'    <text x="{bx + 73}" y="{ry + 16}" text-anchor="middle" fill="{t["badge_text"]}" font-family="{FONT_MONO}" font-size="11" font-weight="700">{esc(badge)}</text>'
        )

        w_raw = max(8.0, (raw_tok / comp_max) * r_bar_w)
        w_out = max(8.0, (out_tok / comp_max) * r_bar_w)
        lines.append(
            f'    <rect x="{r_bar_x}" y="{ry + 42}" width="{w_raw:.1f}" height="18" rx="5" fill="{t["ts_bar"]}" />'
        )
        lines.append(
            f'    <text x="{r_bar_x + w_raw + 8:.1f}" y="{ry + 55}" fill="{t["ts_text"]}" font-family="{FONT_MONO}" font-size="11.5">{fmt_int(raw_tok)} tok</text>'
        )
        lines.append(
            f'    <rect x="{r_bar_x}" y="{ry + 66}" width="{w_out:.1f}" height="18" rx="5" fill="url(#rsbar-{uid})" />'
        )
        lines.append(
            f'    <text x="{r_bar_x + w_out + 8:.1f}" y="{ry + 79}" fill="{t["ink"]}" font-family="{FONT_MONO}" font-size="11.5" font-weight="700">{fmt_int(out_tok)} tok</text>'
        )

    # Bottom callout box inside Right Panel
    box_y = rp_y + 316
    lines.append(
        f'    <rect x="{r_bar_x}" y="{box_y}" width="{rp_w - 40}" height="90" rx="12" fill="{t["card"]}" stroke="{t["card_border"]}" stroke-width="1" />'
    )
    lines.append(
        f'    <text x="{r_bar_x + 16}" y="{box_y + 25}" fill="{t["ink"]}" font-family="{FONT_SANS}" font-size="13" font-weight="700">Batch Round-Trip &amp; Spill Protection</text>'
    )
    lines.append(
        f'    <text x="{r_bar_x + 16}" y="{box_y + 47}" fill="{t["muted"]}" font-family="{FONT_SANS}" font-size="12">• <tspan fill="{t["accent"]}" font-family="{FONT_MONO}" font-weight="700">{comp["batchSearchRoundTrips"]["roundTripCompressionRatio"]:.0f}x</tspan> fewer cloud-reviewed calls (5 searches in 1 call)</text>'
    )
    conc_spd = data["latency"]["runChecksConcurrencySpeedup"]
    cap_kb = data["budgets"]["inlineResponseCapBytes"] / 1000.0
    lines.append(
        f'    <text x="{r_bar_x + 16}" y="{box_y + 67}" fill="{t["muted"]}" font-family="{FONT_SANS}" font-size="12">• <tspan fill="{t["accent"]}" font-family="{FONT_MONO}" font-weight="700">{conc_spd:.2f}x</tspan> concurrent check speedup · Auto spill-to-disk past {cap_kb:.1f} KB</text>'
    )

    # Footer
    footer = (
        f'Source: site/data/benchmarks.json · Generated by scripts/generate_benchmark_charts.py · '
        f'Rust {proj["gitSha"]} vs TS {ref["gitSha"]} · {data["generatedAtUtc"]}'
    )
    lines.append(
        f'    <text x="40" y="{height - 20}" fill="{t["subtle"]}" font-family="{FONT_MONO}" font-size="11">{esc(footer)}</text>'
    )
    lines.append("  </g>")
    lines.append("</svg>")
    return "\n".join(lines) + "\n"


def generate_all(data: dict[str, Any], out_dir: Path) -> list[Path]:
    if "vsTypescript" not in data:
        raise ValueError("benchmarks.json is missing required 'vsTypescript' comparison section")
    out_dir.mkdir(parents=True, exist_ok=True)
    written: list[Path] = []
    for theme in ("dark", "light"):
        p_speed = out_dir / f"bench-speed-vs-ts-{theme}.svg"
        p_speed.write_text(render_speed_chart(data, theme), encoding="utf-8")
        written.append(p_speed)

        p_tokens = out_dir / f"bench-tokens-vs-ts-{theme}.svg"
        p_tokens.write_text(render_tokens_chart(data, theme), encoding="utf-8")
        written.append(p_tokens)
    return written


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--input",
        type=Path,
        default=Path("site/data/benchmarks.json"),
        help="Path to measured benchmarks.json",
    )
    parser.add_argument(
        "--out-dir",
        type=Path,
        default=Path("assets"),
        help="Output directory for generated SVG charts",
    )
    args = parser.parse_args()
    data = json.loads(args.input.read_text(encoding="utf-8"))
    written = generate_all(data, args.out_dir)
    for path in written:
        print(f"Generated {path} ({path.stat().st_size} B)")


if __name__ == "__main__":
    main()
