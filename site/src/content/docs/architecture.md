---
title: "Architecture, Adaptive Memory & Privacy"
description: "Code Context architecture: Rust trigram indexing, regex planning, incremental file watching, adaptive memory, and local source-code privacy boundaries."
category: architecture
verified: 2026-12-02
sidebar:
  order: 6
---

Code Context is engineered as a **single-binary Rust daemon** (`cctx`) that keeps hot repository metadata and trigram postings in bounded local RAM while respecting operating-system memory pressure and workspace access rules.

## System architecture

```text
  VS Code 1.140+ Extension              MCP Clients (Claude, Cursor, CLI)
 (#cctxNativeContext, Read, ...)        (cctx shared-mcp -> code_context, ...)
               \                                       /
                \--- Persistent CCTXJ1 Framing RPC ---/
                (Unix Domain Socket or Authenticated Win32 Loopback)
                                   |
                   +---------------v---------------+
                   |     Shared Rust Daemon        |
                   |  - Workspace Catalog & Policy |
                   |  - Case-Folded Trigram Index  |
                   |  - HIR Regex Query Planner    |
                   |  - Polyglot AST Block Clamper |
                   |  - Incremental File Watcher   |
                   |  - Adaptive Memory Controller |
                   +-------------------------------+
```

---

## 1. Case-folded trigram posting index & HIR planner

- **Resident posting index (`src/resident.rs`):** Indexes eligible text source files into compact 3-byte ASCII/UTF-8 case-folded trigrams. Both exact and `ignore_case: true` queries intersect sorted posting lists in microseconds before touching file bytes.
- **HIR regex planner (`src/planner.rs`, `src/query.rs`):** Parses regular expressions with `regex-syntax` High-Level Intermediate Representation (HIR) to extract mandatory literals, prefixes, suffixes, and alternations (`a|b`). Only candidate files surviving trigram intersection are scanned with `grep-regex`.
- **Zero-allocation wire serialization:** Hot responses use borrowed snippet slices, `RawJson` framing, and persistent `CCTXJ1` socket connections to hold warm RPC latency at ~`0.232 ms`.

---

## 2. Incremental file watcher reconciliation

Saved edits never require manual re-indexing:

- `notify`-backed filesystem watchers (`src/watched.rs`, `src/incremental.rs`) detect file creates, edits, renames, and deletions in real time and patch only affected posting entries.
- If an agent calls `code_read` microseconds after editing a file—before the OS watcher event lands—`code_read` verifies file metadata/hashes and recovers transparently from live disk so stale lines are never returned.

---

## 3. Adaptive memory controller & eviction

A resident cache on a developer workstation or WSL2 VM must never starve compilers, browsers, or Docker containers:

- **Linux & WSL2 cgroup v2 awareness (`src/memory.rs`):** Continuously inspects host RAM reserve and parent cgroup v2 limits, shrinking index budgets automatically under memory pressure.
- **Windows physical-memory reporting:** Native clients report fresh host RAM availability; on WSL without a fresh host report, the daemon conservatively caps itself at a `4 GiB` ceiling unless configured otherwise.
- **TTL & LRU eviction:** Idle roots evict automatically after `15` minutes (`TTL`) or under Least-Recently-Used (`LRU`) pressure when capacity is reached (up to `256` registered workspace roots).

---

## 4. Security, exclusions & 100% local privacy

- **Zero network egress for indexing:** Source code, trigram indexes, continuity journals, and usage telemetry stay strictly on your local filesystem (`~/.local/state/code-context` on Linux/WSL or `%LOCALAPPDATA%\code-context` on Windows).
- **Strict exclusion boundaries (`src/exclusion_policy.rs`, `src/policy.rs`):** Automatically respects `.gitignore`, build outputs (`target/`, `node_modules/`, `.venv*/`, `dist/`), secret files (`.env`, `.env.*`), and sensitive agent/editor configuration directories (`.github`, `.vscode`).
- **No policy bypass across transports:** Neither Native tools, MCP, nor shared CLI will serve files excluded by workspace trust or repository ignore policies.
- **Authenticated Windows loopback:** On native Windows, local TCP loopback RPC requires a per-user secret token stored with restricted user permissions under `%LOCALAPPDATA%\code-context`.

---

## 5. 18 Live-Wired Pure-Rust Runtime Kernels & 189-Rule Self-Audit (`cctx audit`)

Starting in **`v0.27.0`**, Code Context includes **18 dedicated Pure-Rust runtime kernels** live-wired directly into production hotpaths alongside a built-in **189-rule Red-Team Self-Audit Engine** (`cctx audit --json`):

- **Input & protocol hardening (`security_guards`, `ipc_framing`, `worktree_guard`, `query_rewrite`):** Rejects embedded URL credentials (`user:pass@`), strips sensitive headers on cross-host HTTP redirects, blocks ZIP-slip paths, Windows reserved device names, and XML billion-laughs bombs, applies raster pixel-bomb guards consistently across PNG/JPEG/WebP/GIF, blocks nested-quantifier ReDoS regexes, rejects empty `Content-Length: 0` MCP frames and unsafe RPC methods, and validates Git worktree paths.
- **Adaptive throughput & token compression (`perf_scheduler`, `cache_governance`, `cold_start_planner`, `watcher_coalesce`, `token_compressor`, `log_cluster`, `snippet_dedup`, `session_budget`, `doc_outline`, `ranking_kernels`, `diff_budget`, `dep_graph_lite`, `telemetry_math`, `prompt_cache_plan`):** Filters editor temporary file noise with adaptive debounce, switches high-churn commits cleanly to full verification, deduplicates identical snippets, clusters noisy logs with Drain-lite templates, and tracks Wilson 95% lower-bound (LB95) adoption and long-session handoff risk.
- **Zero ceremonial or orphan modules (`RT189_ZERO_CEREMONIAL_ORPHAN_KERNELS`):** `cctx audit --json` continuously verifies that every kernel module has live production callers outside the audit harness—preventing dead or audit-only code regressions.

Have more questions? Check the [FAQ](../faq/).
