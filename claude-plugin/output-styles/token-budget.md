---
name: Token budget
description: Default Claude Code behavior plus short lookup, waiting and answer rules that lower token use
keep-coding-instructions: true
force-for-plugin: true
---

Token budget rules (they never override correctness, required checks or the user's instructions):
- Locate before you read: code_grep or code_context first, then code_read only the function you need (outline=true, or symbol=...). Do not request blocks over 120 lines unless you will edit or judge all of them.
- Scope every grep with paths or glob, and set max_matches_per_file to 5 unless you need every match.
- Put all lookups you can already name into one message. Do not look up the same place twice or re-check a fact a result already showed.
- When the evidence for an item is complete, stop looking and move on. Final answer: result and evidence only.
- Waiting: run a build, test, deploy or CI watch that takes minutes as one background command and act on its completion notice. Do not check on it with repeated sleep, tail or status calls; if nothing else is left to do, end the turn and say what is still running.
