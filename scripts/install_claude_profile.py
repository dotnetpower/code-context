#!/usr/bin/env python3
"""Install the Claude-tuned cctx instruction profile (`cctx prompt --target claude-copilot`).

Writes an `applyTo: "**"` instruction file that Copilot SDK / AgentHost loads for every model
(Claude Sonnet/Opus follow it; the block is ~420 BPE tokens), and refreshes the Claude Code
`~/.claude/CLAUDE.md` managed block. Idempotent: unchanged content is never rewritten.
"""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
from pathlib import Path

FRONTMATTER = (
    "---\n"
    'description: "Use when: Claude (Sonnet/Opus) searches, reads, or edits saved source in a registered workspace '
    '- Turn-0 tool-load gate, shell-to-cctx swap table, 5m-TTL cache economics"\n'
    'applyTo: "**"\n'
    "---\n\n"
)
TARGET_NAME = "cctx-claude.instructions.md"


def render(cctx: str, target: str) -> str:
    out = subprocess.run(
        [cctx, "prompt", "--style", "formula", "--target", target],
        check=True,
        capture_output=True,
        text=True,
        timeout=30,
    ).stdout
    return out.strip() + "\n"


def write_if_changed(path: Path, text: str, dry_run: bool) -> str:
    if path.exists() and path.read_text(encoding="utf-8") == text:
        return "unchanged"
    if dry_run:
        return "would-write"
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(path.name + ".tmp")
    tmp.write_text(text, encoding="utf-8")
    os.replace(tmp, path)
    return "written"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cctx", default=str(Path.home() / ".local/bin/cctx"))
    parser.add_argument("--home", default=str(Path.home()))
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--uninstall", action="store_true")
    parser.add_argument("--skip-claude-md", action="store_true")
    args = parser.parse_args()

    home = Path(args.home)
    instr = home / ".copilot" / "instructions" / TARGET_NAME
    if args.uninstall:
        if instr.exists() and not args.dry_run:
            instr.unlink()
        print(f"{instr}: {'removed' if not args.dry_run and not instr.exists() else 'would-remove'}")
        return 0

    body = render(args.cctx, "claude-copilot")
    print(f"{instr}: {write_if_changed(instr, FRONTMATTER + body, args.dry_run)}")
    if not args.skip_claude_md:
        claude_md = home / ".claude" / "CLAUDE.md"
        print(f"{claude_md}: {write_if_changed(claude_md, render(args.cctx, 'claude-md'), args.dry_run)}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
