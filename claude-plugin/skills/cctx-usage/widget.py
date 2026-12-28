#!/usr/bin/env python3
"""Print the `cctx usage` savings view as an HTML fragment, in Korean or English.

First line: `lang=<ko|en>`. The rest is the widget code. Exit code 1 with a reason on stderr when
there is nothing to draw; use plain `cctx usage` then.
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timedelta
from pathlib import Path

TEXT = {
    "ko": {
        "hero": "최근 {days}일 절감 추정액",
        "used_total": "실제 사용 {used}",
        "without": "cctx 없이 예상 {total}",
        "percent": "{percent}% 절감",
        "last_day": "최근 24시간 절감",
        "lookups": "cctx 조회",
        "lookups_value": "{n}회",
        "warm": "즉시 응답 비율",
        "adoption": "소스 조회 중 cctx",
        "daily": "하루 비용 (Claude Code)",
        "used": "실제 사용",
        "saved": "절감 추정",
        "bars": "각 막대는 해당 날짜 {time}부터 24시간입니다.",
        "why": "무엇이 줄였나 (모든 에이전트)",
        "turns": "줄어든 대화 턴",
        "payload": "짧아진 조회 결과",
        "rules": "압축한 지침 문구",
        "note": "금액은 API 정가로 환산한 추정치이며 청구액이 아닙니다. 같은 작업을 직접 비교한 "
        "실험에서는 약 9% 절감됐습니다(2026-12-25, 과제 3개). 조회 수와 비율은 모든 에이전트 합계입니다.",
        "summary": "최근 {days}일 Claude Code 절감 추정액 {saved}, cctx 없이 예상한 {total}의 {percent}%.",
        "day": "{date} 사용 {used}, 절감 {saved}",
    },
    "en": {
        "hero": "Estimated savings, last {days} days",
        "used_total": "Used {used}",
        "without": "Expected without cctx {total}",
        "percent": "{percent}% saved",
        "last_day": "Saved in 24 hours",
        "lookups": "cctx lookups",
        "lookups_value": "{n}",
        "warm": "Instant replies",
        "adoption": "Lookups via cctx",
        "daily": "Cost per day (Claude Code)",
        "used": "Used",
        "saved": "Estimated savings",
        "bars": "Each bar covers 24 hours from {time} on that date.",
        "why": "Where the savings come from (all agents)",
        "turns": "Fewer turns",
        "payload": "Shorter results",
        "rules": "Compressed rules",
        "note": "Amounts are estimates at API list price, not a bill. A direct comparison on the same tasks "
        "saved about 9% (2026-12-25, 3 tasks). Lookup counts and percentages cover all agents.",
        "summary": "Estimated Claude Code savings over the last {days} days: {saved}, {percent}% of the "
        "{total} expected without cctx.",
        "day": "{date} used {used}, saved {saved}",
    },
}

HTML = """<h2 class="sr-only">@summary@</h2>
<style>
.u{background:#878787}.s{background:#00b894}.k{display:inline-block;width:10px;height:10px;border-radius:2px;margin-right:5px}
.c{font-size:13px;color:var(--text-secondary)}.h{font-size:14px;font-weight:500}
.m{background:var(--bg-neutral);border-radius:var(--radius);padding:1rem}.m b{font-size:24px;font-weight:500;font-variant-numeric:tabular-nums}
.r{display:grid;grid-template-columns:150px minmax(0,1fr) 44px;gap:12px;align-items:center;font-size:13px;margin-top:8px}
</style>
<div style="padding:1rem 0">
<div style="display:flex;flex-wrap:wrap;align-items:flex-end;gap:12px 24px;margin-bottom:1.25rem">
<div><div class="c">@hero@</div><div style="font-family:var(--font-voice);font-size:52px;line-height:1.1;font-variant-numeric:tabular-nums lining-nums">@saved_usd@</div></div>
<div style="flex:1;min-width:240px"><div class="c" style="display:flex;justify-content:space-between;gap:12px;margin-bottom:6px"><span>@used_total@</span><span>@without@</span></div>
<div style="display:flex;gap:2px;height:14px" aria-hidden="true"><div class="u" style="width:@used_share@%;border-radius:4px 0 0 4px"></div><div class="s" style="flex:1;border-radius:0 4px 4px 0"></div></div>
<div style="text-align:right;font-size:13px;margin-top:6px">@percent@</div></div>
</div>
<div style="display:grid;grid-template-columns:repeat(auto-fit,minmax(140px,1fr));gap:12px;margin-bottom:1.5rem">@tiles@</div>
<div style="display:flex;flex-wrap:wrap;align-items:center;gap:16px;margin-bottom:8px;font-size:12px;color:var(--text-secondary)"><span class="h" style="color:var(--text-primary)">@daily@</span><span><span class="u k"></span>@used@</span><span><span class="s k"></span>@saved@</span></div>
<div style="position:relative;height:250px"><canvas id="cctx-days" role="img" aria-label="@days_label@"></canvas></div>
<div style="font-size:12px;color:var(--text-secondary);margin:6px 0 1.5rem">@bars@</div>
<div class="h">@why@</div>@rows@
<div style="font-size:12px;color:var(--text-secondary);margin-top:1.25rem">@note@</div>
</div>
<script src="https://cdnjs.cloudflare.com/ajax/libs/Chart.js/4.4.1/chart.umd.js"></script>
<script>
(function(){var D=@data@,m=document.documentElement.dataset.mode,dk=m?m==='dark':matchMedia('(prefers-color-scheme: dark)').matches,ink=getComputedStyle(document.documentElement).getPropertyValue('--text-secondary').trim();
function usd(v){return '$'+v.toLocaleString('en-US')}
new Chart(document.getElementById('cctx-days'),{type:'bar',data:{labels:D.dates,datasets:[{label:D.usedLabel,data:D.used,backgroundColor:'#878787',maxBarThickness:24},{label:D.savedLabel,data:D.saved,backgroundColor:'#00b894',maxBarThickness:24,borderRadius:{topLeft:4,topRight:4}}]},
options:{responsive:true,maintainAspectRatio:false,animation:false,interaction:{mode:'index',intersect:false},layout:{padding:{top:18}},plugins:{legend:{display:false},tooltip:{callbacks:{label:function(c){return c.dataset.label+' '+usd(c.raw)}}}},
scales:{x:{stacked:true,grid:{display:false},border:{color:dk?'#474747':'#c2c2c2'},ticks:{color:ink}},y:{stacked:true,border:{display:false},grid:{color:dk?'#303030':'#e7e7e7'},ticks:{color:ink,maxTicksLimit:5,callback:usd}}}},
plugins:[{id:'saved',afterDatasetsDraw:function(c){var x=c.ctx;x.save();x.font='12px sans-serif';x.fillStyle=ink;x.textAlign='center';c.getDatasetMeta(1).data.forEach(function(e,i){if(D.saved[i])x.fillText('-'+usd(D.saved[i]),e.x,e.y-6)});x.restore()}}]});})();
</script>"""


def language_of(value: object) -> str | None:
    """`ko` for Korean, `en` for any other language, None when nothing is set."""
    if not isinstance(value, str) or not value.strip():
        return None
    name = value.strip().lower()
    korean = name in {"ko", "kor", "한국어", "한글"} or name.startswith(("ko-", "ko_", "korean"))
    return "ko" if korean else "en"


def language_setting(project: Path, config: Path) -> str | None:
    """Claude Code's `language` setting; the project's local file wins, then project, then user."""
    for path in (
        project / ".claude" / "settings.local.json",
        project / ".claude" / "settings.json",
        config / "settings.json",
    ):
        try:
            found = language_of(json.loads(path.read_text(encoding="utf-8")).get("language"))
        except (OSError, ValueError, AttributeError):
            continue
        if found:
            return found
    return None


def pick_language(asked: str | None, setting: str | None, chat: str | None) -> str:
    return language_of(asked) or setting or language_of(chat) or "en"


def usage(hours: int) -> dict:
    run = subprocess.run(
        ["cctx", "usage", "--hours", str(hours), "--json"], capture_output=True, text=True, timeout=120, check=True
    )
    return json.loads(run.stdout)["token_summary"]


def usd(value: float) -> str:
    return f"${value:,.0f}"


def render(totals: list[dict], now: datetime, lang: str) -> str:
    """`totals[i]` covers the last (i + 1) * 24 hours."""
    text = TEXT[lang]
    used = [t.get("claude_code_used_usd_list") or 0.0 for t in totals]
    saved = [t.get("claude_code_saved_usd_list") or 0.0 for t in totals]
    if used[-1] + saved[-1] <= 0:
        raise ValueError("no Claude Code usage in this period")
    days = len(totals)

    def per_day(values: list[float]) -> list[int]:
        newest_first = [values[0], *(max(0.0, b - a) for a, b in zip(values, values[1:]))]
        return [round(v) for v in reversed(newest_first)]

    starts = [now - timedelta(days=days - i) for i in range(days)]
    dates = [f"{d.month}/{d.day}" for d in starts]
    day_used, day_saved = per_day(used), per_day(saved)
    all_time = totals[-1]
    parts = [
        (text[label], max(0.0, all_time.get(key) or 0.0))
        for label, key in (
            ("turns", "avoided_turn_saved_aic"),
            ("payload", "payload_saved_aic"),
            ("rules", "bpe_formula_saved_aic"),
        )
    ]
    whole = sum(v for _, v in parts) or 1.0
    total = used[-1] + saved[-1]
    percent = f"{saved[-1] / total * 100:.1f}"
    tiles = [
        (text["last_day"], usd(saved[0])),
        (text["lookups"], text["lookups_value"].format(n=f"{all_time.get('cctx_lookup_calls') or 0:,}")),
        (text["warm"], f"{all_time.get('cctx_warm_cache_hit_percent') or 0:.1f}%"),
        (text["adoption"], f"{all_time.get('cctx_selection_percent') or 0:.1f}%"),
    ]
    data = {
        "dates": dates, "used": day_used, "saved": day_saved, "usedLabel": text["used"], "savedLabel": text["saved"],
    }
    values = {
        **{k: text[k] for k in ("daily", "used", "saved", "why", "note")},
        "summary": text["summary"].format(days=days, saved=usd(saved[-1]), total=usd(total), percent=percent),
        "hero": text["hero"].format(days=days),
        "saved_usd": usd(saved[-1]),
        "used_total": text["used_total"].format(used=usd(used[-1])),
        "without": text["without"].format(total=usd(total)),
        "used_share": f"{used[-1] / total * 100:.1f}",
        "percent": text["percent"].format(percent=percent),
        "tiles": "".join(f'<div class="m"><div class="c">{k}</div><b>{v}</b></div>' for k, v in tiles),
        "days_label": "; ".join(
            text["day"].format(date=d, used=usd(u), saved=usd(s)) for d, u, s in zip(dates, day_used, day_saved)
        ),
        "bars": text["bars"].format(time=now.strftime("%H:%M")),
        "rows": "".join(
            f'<div class="r"><span>{k}</span><div class="s" style="height:12px;border-radius:0 4px 4px 0;'
            f'width:{v / whole * 100:.1f}%"></div><span style="text-align:right">{v / whole * 100:.0f}%</span></div>'
            for k, v in parts
        ),
        "data": json.dumps(data, ensure_ascii=False, separators=(",", ":")),
    }
    html = HTML
    for key, value in values.items():
        html = html.replace(f"@{key}@", value)
    return html


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--days", type=int, default=7, choices=range(2, 15), metavar="2-14")
    parser.add_argument("--lang", help="language the user asked for; wins over the setting")
    parser.add_argument("--chat-lang", help="language of the conversation; used when no language is set")
    args = parser.parse_args()
    sys.stdout.reconfigure(encoding="utf-8")
    config = Path(os.environ.get("CLAUDE_CONFIG_DIR") or Path.home() / ".claude")
    project = Path(os.environ.get("CLAUDE_PROJECT_DIR") or Path.cwd())
    lang = pick_language(args.lang, language_setting(project, config), args.chat_lang)
    try:
        with ThreadPoolExecutor(max_workers=3) as pool:
            totals = list(pool.map(usage, (24 * (i + 1) for i in range(args.days))))
        html = render(totals, datetime.now(), lang)
    except (OSError, subprocess.SubprocessError, ValueError, KeyError) as error:
        print(f"lang={lang}\nno view: {error}", file=sys.stderr)
        return 1
    print(f"lang={lang}\n{html}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
