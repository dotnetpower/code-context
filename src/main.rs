use clap::{Parser, Subcommand};
use code_context::bpe_builder::{BpeBuildConfig, BpeSource};
use code_context::context::{ContextRequest, ReadRange};
use code_context::engine::{Backend, Engine};
use code_context::hook::HookEvent;
use code_context::journal::JournalCommand;
use code_context::mcp_servers::McpServersCommand;
use code_context::policy::MemoryPolicy;
use code_context::probe::ProbeCommand;
use code_context::prompt_formula::{PromptStyle, PromptTarget, TokenizerProfile};
use code_context::search::Search;
use code_context::workspace::Workspace;
use code_context::{Result, catalog, daemon, experiment, mcp, resident_experiment, shared_mcp};
use std::io::{self, Write};
use std::path::PathBuf;

#[derive(Parser)]
#[command(version, about = "Read-only Rust code context efficacy experiment")]
struct Args {
    #[arg(long, default_value = ".")]
    root: PathBuf,
    #[arg(long)]
    scope: Vec<String>,
    #[arg(long)]
    glob: Vec<String>,
    #[arg(long)]
    exclude: Vec<String>,
    #[arg(long)]
    no_default_excludes: bool,
    #[arg(long, value_enum, default_value_t = Backend::Shared)]
    backend: Backend,
    #[arg(
        long,
        help = "Legacy stored preference; shared cache no longer prewarms or pins roots"
    )]
    prewarm: bool,
    #[arg(long)]
    allow_root_scope: bool,
    #[arg(long)]
    preserve_registration_settings: bool,
    #[arg(long, default_value_t = 100_000)]
    max_files: usize,
    #[arg(long, default_value_t = 512)]
    max_source_mib: usize,
    #[arg(long, default_value_t = 1)]
    max_file_mib: usize,
    #[arg(long, default_value_t = 10_000_000)]
    max_total_lines: usize,
    #[arg(long, default_value_t = 16)]
    max_path_mib: usize,
    #[arg(long, default_value_t = 50_000)]
    max_watch_dirs: usize,
    #[command(subcommand)]
    command: Action,
}

#[derive(Parser)]
#[command(
    name = "pctx",
    version,
    about = "Declarative Rust data, HTTP API, SQLite/Parquet, and image prober for AI coding agents"
)]
struct PctxArgs {
    #[command(subcommand)]
    command: ProbeCommand,
}

#[derive(Subcommand)]
enum Action {
    Daemon,
    Ping,
    Init {
        /// Explicitly patch local Copilot SDK subagent YAML definitions as part of initialization.
        #[arg(long)]
        patch_subagents: bool,
    },
    Register,
    Plan,
    Unregister,
    Workspaces,
    SharedMcp,
    NativeBridge,
    Sync,
    Status,
    Doctor,
    /// Run the built-in 22-rule red-team self-audit engine (probes + contracts + BPE security).
    Audit {
        #[arg(long)]
        json: bool,
    },
    Coverage,
    Probe {
        #[command(subcommand)]
        command: Box<ProbeCommand>,
    },
    Journal {
        #[command(subcommand)]
        command: Box<JournalCommand>,
    },
    /// Fast native lifecycle hook handler for Antigravity and Claude Code (`session-start`, `pre-invocation`/`user-prompt-submit`, `pre-tool-use`).
    Hook {
        #[command(subcommand)]
        event: HookEvent,
    },
    /// Switch MCP servers this project never uses off (and back on) for Claude Code.
    McpServers {
        #[command(subcommand)]
        command: McpServersCommand,
    },
    Usage {
        #[arg(long, default_value_t = 24.0)]
        hours: f64,
        /// Preset quota window: 5h (rolling burst), 24h, 7d/weekly (Ultra/Codex), 30d, or month/mtd (UTC month for Copilot AI Credits).
        #[arg(long)]
        window: Option<String>,
        #[arg(long)]
        json: bool,
        /// Show all statistics and advisory evidence instead of the compact summary.
        #[arg(long)]
        details: bool,
    },
    Prompt {
        #[command(subcommand)]
        command: Option<PromptSubcommand>,
        #[arg(long, value_enum, default_value_t = PromptStyle::Formula)]
        style: PromptStyle,
        #[arg(long, value_enum, default_value_t = PromptTarget::Instructions)]
        target: PromptTarget,
        #[arg(long, value_enum, default_value_t = TokenizerProfile::O200k)]
        tokenizer: TokenizerProfile,
        #[arg(long, help = "Convert a natural-language task prompt into a compact symbolic formula prompt")]
        compress: Option<String>,
        #[arg(long)]
        json: bool,
    },
    Prepare,
    Migrate {
        #[arg(long)]
        add_scope: Vec<String>,
        #[arg(long)]
        add_exclude: Vec<String>,
        #[arg(long)]
        apply: bool,
    },
    AuthorizeWorktrees {
        #[arg(long)]
        revoke: bool,
    },
    PruneWorktrees {
        #[arg(long)]
        apply: bool,
    },
    Files {
        glob: String,
        #[arg(long, default_value_t = 200)]
        limit: usize,
        #[arg(long)]
        path: Vec<String>,
    },
    Grep {
        pattern: String,
        #[arg(long)]
        regex: bool,
        #[arg(long)]
        ignore_case: bool,
        #[arg(long, default_value_t = 200)]
        limit: usize,
        #[arg(long)]
        path: Vec<String>,
        #[arg(long)]
        filter: Option<String>,
    },
    Context {
        pattern: String,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long, default_value_t = 3)]
        radius: usize,
        #[arg(long)]
        regex: bool,
        #[arg(long)]
        ignore_case: bool,
        #[arg(long)]
        path: Vec<String>,
        #[arg(long)]
        filter: Option<String>,
    },
    Read {
        path: String,
        start: usize,
        end: usize,
        #[arg(long)]
        page: bool,
    },
    Mcp,
    Bench {
        #[arg(long)]
        queries: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long, default_value_t = 30)]
        rounds: usize,
    },
    BenchResident {
        #[arg(long)]
        queries: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long, default_value_t = 30)]
        rounds: usize,
    },
}

fn invoked_as_pctx() -> bool {
    std::env::args_os()
        .next()
        .and_then(|arg0| {
            std::path::Path::new(&arg0)
                .file_stem()
                .map(|s| s.to_string_lossy().to_ascii_lowercase())
        })
        .is_some_and(|stem| matches!(stem.as_str(), "pctx" | "cctx-probe"))
}

fn write_probe_output(cmd: &ProbeCommand) -> Result<()> {
    let output = code_context::probe::run_probe(cmd)?;
    let mut stdout = io::stdout().lock();
    stdout.write_all(output.as_bytes())?;
    stdout.write_all(b"\n").map_err(Into::into)
}

fn run() -> Result<()> {
    if invoked_as_pctx() {
        let pctx = PctxArgs::parse();
        return write_probe_output(&pctx.command);
    }
    let args = Args::parse();
    match &args.command {
        Action::Daemon => return daemon::serve(),
        Action::SharedMcp => return shared_mcp::serve_stdio(),
        Action::NativeBridge => return daemon::native_bridge(io::stdin().lock(), io::stdout().lock()),
        Action::Doctor => return print(&code_context::diagnostics::doctor(&args.root)?),
        Action::Audit { json } => {
            let repo_root = args.root.join("Cargo.toml").is_file().then_some(args.root.as_path());
            let report = code_context::audit::run_self_audit(repo_root);
            if *json {
                return print(&serde_json::to_value(&report)?);
            }
            let mut stdout = io::stdout().lock();
            stdout.write_all(code_context::audit::format_self_audit_text(&report).as_bytes())?;
            return Ok(());
        }
        Action::Coverage => return print(&code_context::diagnostics::coverage()?),
        Action::Probe { command } => return write_probe_output(command),
        Action::Journal { command } => {
            let output = code_context::journal::run(&args.root, command)?;
            let mut stdout = io::stdout().lock();
            stdout.write_all(output.as_bytes())?;
            return stdout.write_all(b"\n").map_err(Into::into);
        }
        Action::McpServers { command } => {
            let output = code_context::mcp_servers::run(&args.root, command)?;
            let mut stdout = io::stdout().lock();
            stdout.write_all(output.as_bytes())?;
            return stdout.write_all(b"\n").map_err(Into::into);
        }
        Action::Hook { event } => {
            let output = code_context::hook::run(event);
            let mut stdout = io::stdout().lock();
            stdout.write_all(output.as_bytes())?;
            return stdout.write_all(b"\n").map_err(Into::into);
        }
        Action::Usage {
            hours,
            window,
            json,
            details,
        } => {
            let output = code_context::diagnostics::usage_with_window(
                &args.root,
                *hours,
                window.as_deref(),
                *json,
                *details,
            )?;
            let mut stdout = io::stdout().lock();
            stdout.write_all(output.as_bytes())?;
            return stdout.write_all(b"\n").map_err(Into::into);
        }
        Action::Prompt {
            command,
            style,
            target,
            tokenizer,
            compress,
            json,
        } => {
            if let Some(sub) = command {
                return run_prompt_subcommand(sub);
            }
            let root_opt = (args.root.as_os_str() != ".")
                .then(|| catalog::canonicalize(&args.root).unwrap_or_else(|_| args.root.clone()));
            let report = code_context::prompt_formula::build_report_with_tokenizer(
                *style,
                *target,
                root_opt.as_deref(),
                compress.as_deref(),
                *tokenizer,
            );
            if *json {
                return print(&report);
            }
            let mut stdout = io::stdout().lock();
            let text = report["prompt"].as_str().unwrap_or("");
            stdout.write_all(text.as_bytes())?;
            return stdout.write_all(b"\n").map_err(Into::into);
        }
        Action::Prepare => {
            return print(&serde_json::json!({
                "root":code_context::registration::prepare_root(&args.root)?
            }));
        }
        Action::Init { patch_subagents } => {
            let canonical = catalog::canonicalize(&args.root)?;
            let home_canonical = std::env::var_os("HOME")
                .map(PathBuf::from)
                .map(|h| catalog::canonicalize(&h).unwrap_or(h));
            if !args.allow_root_scope
                && (canonical.parent().is_none()
                    || home_canonical.as_ref().is_some_and(|h| h == &canonical))
            {
                return Err(code_context::invalid(
                    "refusing to initialize filesystem root or user home directory; pass --root <workspace>",
                )
                .into());
            }
            let existing = catalog::load()?;
            let is_linked_worktree = std::fs::symlink_metadata(canonical.join(".git"))
                .is_ok_and(|meta| meta.is_file());
            let governing_ancestor = existing
                .iter()
                .filter(|spec| canonical.starts_with(&spec.root))
                .max_by_key(|spec| spec.root.components().count());
            let (effective_root, registration_state) =
                if existing.iter().any(|spec| spec.root == canonical) {
                    (canonical, "existing")
                } else if let Some(ancestor) = governing_ancestor {
                    let mut nested_git: Option<PathBuf> = None;
                    let mut cur: &std::path::Path = &canonical;
                    while cur != ancestor.root && cur.starts_with(&ancestor.root) {
                        if cur.join(".git").exists() {
                            nested_git = Some(cur.to_path_buf());
                            break;
                        }
                        match cur.parent() {
                            Some(parent) => cur = parent,
                            None => break,
                        }
                    }
                    if let Some(nested) = nested_git
                        && !ancestor.allow_worktrees
                    {
                        return Err(code_context::invalid(format!(
                            "nested Git repository or worktree {} beneath registered root {} is not authorized; run `cctx --root {} authorize-worktrees` first",
                            nested.display(),
                            ancestor.root.display(),
                            ancestor.root.display(),
                        ))
                        .into());
                    }
                    let prepared = code_context::registration::prepare_root(&canonical)?;
                    (prepared, "prepared")
                } else if existing.iter().any(|spec| spec.root.starts_with(&canonical)) {
                    return Err(code_context::invalid(format!(
                        "cannot automatically initialize parent directory {} above an existing registration; use explicit `cctx register` or `cctx migrate`",
                        canonical.display(),
                    ))
                    .into());
                } else if is_linked_worktree {
                    let prepared = code_context::registration::prepare_root(&canonical)?;
                    (prepared, "prepared")
                } else {
                    let mut policy = MemoryPolicy {
                        max_files: args.max_files,
                        max_source_bytes: args
                            .max_source_mib
                            .checked_mul(1024 * 1024)
                            .ok_or_else(|| code_context::invalid("max_source_mib overflow"))?,
                        max_file_bytes: args
                            .max_file_mib
                            .checked_mul(1024 * 1024)
                            .ok_or_else(|| code_context::invalid("max_file_mib overflow"))?,
                        max_total_lines: args.max_total_lines,
                        max_total_path_bytes: args
                            .max_path_mib
                            .checked_mul(1024 * 1024)
                            .ok_or_else(|| code_context::invalid("max_path_mib overflow"))?,
                        max_watch_dirs: args.max_watch_dirs,
                        ..MemoryPolicy::default()
                    };
                    policy.max_staged_bytes = policy.max_staged_bytes.min(policy.max_source_bytes);
                    policy.validate().map_err(code_context::invalid)?;
                    let scopes = if args.scope.is_empty() {
                        vec![".".into()]
                    } else {
                        args.scope.clone()
                    };
                    let globs = if args.glob.is_empty() {
                        code_context::registration::DEFAULT_SOURCE_GLOBS
                            .iter()
                            .map(|s| (*s).into())
                            .collect()
                    } else {
                        args.glob.clone()
                    };
                    let spec = catalog::Spec {
                        root: canonical,
                        scopes,
                        globs,
                        excludes: args.exclude.clone(),
                        default_excludes: !args.no_default_excludes,
                        prewarm: false,
                        policy,
                        allow_worktrees: false,
                        managed_parent: None,
                    };
                    let workspace = spec.workspace()?;
                    let inventory = workspace.files_limited_skip_oversized(&spec.policy)?;
                    let _ = workspace.watch_directories_for(
                        inventory.files.iter().map(PathBuf::as_path),
                        &spec.policy,
                    )?;
                    let root = workspace.root;
                    let inserted = catalog::register_if_absent(spec)?;
                    (root, if inserted { "registered" } else { "existing" })
                };
            if daemon::auto_start_allowed() {
                let _ = daemon::ensure_daemon_started();
            }
            let ping = daemon::request(&daemon::Request {
                root: None,
                name: "ping".into(),
                arguments: serde_json::json!({}),
                compact: true,
            })
            .ok();
            let warm_hint = if ping.is_some() {
                daemon::request(&daemon::Request {
                    root: Some(effective_root.clone()),
                    name: "code_warm_hint".into(),
                    arguments: serde_json::json!({}),
                    compact: true,
                })
                .ok()
            } else {
                None
            };
            let subagents_patched = if *patch_subagents {
                std::env::var_os("HOME")
                    .filter(|_| std::env::var_os("CCTX_HOME").is_none())
                    .map(|home| {
                        code_context::prompt_formula::ensure_subagents_configured(
                            std::path::Path::new(&home),
                        )
                    })
                    .unwrap_or(0)
            } else {
                0
            };
            return print(&serde_json::json!({
                "initialized": true,
                "root": effective_root,
                "registration": registration_state,
                "daemon_ready": ping.is_some(),
                "warm_hint": warm_hint,
                "subagents_patched": subagents_patched,
            }));
        }
        Action::Migrate {
            add_scope,
            add_exclude,
            apply,
        } => {
            return print(&code_context::registration::migrate(
                &args.root,
                add_scope,
                add_exclude,
                *apply,
            )?);
        }
        Action::AuthorizeWorktrees { revoke } => {
            return print(&code_context::registration::authorize(&args.root, !revoke)?);
        }
        Action::PruneWorktrees { apply } => {
            return print(&code_context::registration::prune(*apply)?);
        }
        Action::Register | Action::Plan => {
            let planning = matches!(&args.command, Action::Plan);
            let mut policy = MemoryPolicy {
                max_files: args.max_files,
                max_source_bytes: args
                    .max_source_mib
                    .checked_mul(1024 * 1024)
                    .ok_or_else(|| code_context::invalid("max_source_mib overflow"))?,
                max_file_bytes: args
                    .max_file_mib
                    .checked_mul(1024 * 1024)
                    .ok_or_else(|| code_context::invalid("max_file_mib overflow"))?,
                max_total_lines: args.max_total_lines,
                max_total_path_bytes: args
                    .max_path_mib
                    .checked_mul(1024 * 1024)
                    .ok_or_else(|| code_context::invalid("max_path_mib overflow"))?,
                max_watch_dirs: args.max_watch_dirs,
                ..MemoryPolicy::default()
            };
            policy.max_staged_bytes = policy.max_staged_bytes.min(policy.max_source_bytes);
            policy.validate().map_err(code_context::invalid)?;
            let requested_scopes = if args.scope.is_empty() && !args.preserve_registration_settings {
                vec![".".into()]
            } else {
                args.scope
            };
            let requested_globs = if args.glob.is_empty() && !args.preserve_registration_settings {
                code_context::registration::DEFAULT_SOURCE_GLOBS
                    .iter()
                    .map(|s| (*s).into())
                    .collect()
            } else {
                args.glob
            };
            let requested_spec = catalog::Spec {
                root: args.root,
                scopes: requested_scopes,
                globs: requested_globs,
                excludes: args.exclude,
                default_excludes: !args.no_default_excludes,
                prewarm: args.prewarm,
                policy,
                allow_worktrees: false,
                managed_parent: None,
            };
            let spec = if args.preserve_registration_settings {
                let root = catalog::canonicalize(&requested_spec.root)?;
                let existing = catalog::load()?
                    .into_iter()
                    .find(|spec| spec.root == root)
                    .ok_or_else(|| {
                        code_context::invalid(
                            "--preserve-registration-settings requires an existing exact root",
                        )
                    })?;
                catalog::Spec {
                    root,
                    scopes: requested_spec.scopes,
                    globs: requested_spec.globs,
                    ..existing
                }
            } else {
                requested_spec
            };
            let workspace = spec.workspace()?;
            if !planning
                && spec.prewarm
                && workspace.scopes.iter().any(|scope| scope == ".")
                && !args.allow_root_scope
            {
                return Err(code_context::invalid(
                    "prewarming scope '.' requires --allow-root-scope after reviewing cctx plan",
                )
                .into());
            }
            let inventory = workspace.files_limited_skip_oversized(&spec.policy)?;
            let watch_directories = workspace.watch_directories_for(
                inventory.files.iter().map(PathBuf::as_path),
                &spec.policy,
            )?;
            let exclusion_summary = workspace.exclusion_summary();
            let effective_excludes: Vec<_> = workspace
                .excludes
                .iter()
                .cloned()
                .chain(exclusion_summary.patterns.iter().cloned())
                .collect();
            let plan = serde_json::json!({
                "root":workspace.root,
                "scopes":workspace.scopes,
                "globs":workspace.globs,
                "excludes":workspace.excludes,
                "default_excludes":workspace.default_excludes,
                "detected_profiles":exclusion_summary.profiles,
                "effective_excludes":effective_excludes,
                "prewarm":spec.prewarm,
                "files":inventory.files.len(),
                "capped_files":inventory.capped_count,
                "oversized_files":inventory.oversized_count,
                "watch_directories":watch_directories.len(),
                "path_bytes":inventory.total_path_bytes,
                "metadata_source_bytes":inventory.metadata_source_bytes,
                "policy":spec.policy
            });
            if planning {
                return print(&plan);
            }
            catalog::register(spec)?;
            return print(&serde_json::json!({"registered":true,"plan":plan}));
        }
        Action::Unregister => {
            catalog::unregister(&args.root)?;
            return print(&serde_json::json!({"unregistered":true}));
        }
        Action::Ping | Action::Workspaces => {
            let name = if matches!(args.command, Action::Ping) {
                "ping"
            } else {
                "code_workspaces"
            };
            return print(&daemon::request(&daemon::Request {
                root: None,
                name: name.into(),
                arguments: serde_json::json!({}),
                compact: false,
            })?);
        }
        _ => {}
    }
    let benchmark = matches!(
        args.command,
        Action::Bench { .. } | Action::BenchResident { .. }
    );
    if args.backend == Backend::Shared && !benchmark {
        let (name, arguments) = match &args.command {
            Action::Files { glob, limit, path } => (
                "code_files",
                serde_json::json!({"glob":glob,"limit":limit,"paths":path}),
            ),
            Action::Grep {
                pattern,
                regex,
                ignore_case,
                limit,
                path,
                filter,
            } => (
                "code_grep",
                serde_json::json!({
                "pattern":pattern,"regex":regex,"ignore_case":ignore_case,"limit":limit,"paths":path,"glob":filter}),
            ),
            Action::Context {
                pattern,
                regex,
                ignore_case,
                limit,
                radius,
                path,
                filter,
            } => (
                "code_context",
                serde_json::json!({
                "pattern":pattern,"regex":regex,"ignore_case":ignore_case,"limit":limit,"radius":radius,"paths":path,"glob":filter}),
            ),
            Action::Read {
                path,
                start,
                end,
                page,
            } => (
                "code_read",
                serde_json::json!({"ranges":[{"path":path,"start":start,"end":end}],"page":page,"split_ranges":true}),
            ),
            Action::Sync => ("code_sync", serde_json::json!({})),
            Action::Status => ("code_status", serde_json::json!({})),
            Action::Mcp => return shared_mcp::serve_stdio(),
            _ => return Err(code_context::invalid("unsupported shared command").into()),
        };
        return print(&daemon::request(&daemon::Request {
            root: Some(catalog::canonicalize(&args.root)?),
            name: name.into(),
            arguments,
            compact: false,
        })?);
    }
    let workspace = Workspace::new(&args.root, args.scope, args.glob)?;
    if let Action::BenchResident {
        queries,
        output,
        rounds,
    } = &args.command
    {
        return resident_experiment::run(&workspace, queries, output, *rounds);
    }
    if let Action::Bench {
        queries,
        output,
        rounds,
    } = &args.command
    {
        return experiment::run(&workspace, queries, output, *rounds);
    }
    let mut engine = Engine::new(workspace, args.backend)?;
    let value = match args.command {
        Action::Files { glob, limit, path } => {
            serde_json::to_value(engine.files(&code_context::files::FileQuery {
                glob,
                paths: path,
                limit,
            })?)?
        }
        Action::Grep {
            pattern,
            regex,
            ignore_case,
            limit,
            path,
            filter,
        } => serde_json::to_value(
            engine
                .search(&Search {
                    // Path filtering is provided by the shared backend.
                    pattern,
                    regex,
                    ignore_case,
                    limit,
                })
                .and_then(|value| {
                    if path.is_empty() && filter.is_none() {
                        Ok(value)
                    } else {
                        Err(code_context::invalid("path/filter requires shared backend").into())
                    }
                })?,
        )?,
        Action::Context {
            pattern,
            limit,
            radius,
            regex,
            ignore_case,
            path,
            filter,
        } => serde_json::to_value(
            engine
                .context(&ContextRequest {
                    search: Search {
                        pattern,
                        regex,
                        ignore_case,
                        limit,
                    },
                    radius,
                })
                .and_then(|value| {
                    if path.is_empty() && filter.is_none() {
                        Ok(value)
                    } else {
                        Err(code_context::invalid("path/filter requires shared backend").into())
                    }
                })?,
        )?,
        Action::Read {
            path,
            start,
            end,
            page,
        } => {
            if page {
                return Err(code_context::invalid("--page requires the shared backend").into());
            }
            serde_json::to_value(engine.read_many(&[ReadRange { path, start, end }])?)?
        }
        Action::Mcp => {
            return mcp::serve_engine(&mut engine, io::stdin().lock(), io::stdout().lock());
        }
        _ => return Err(code_context::invalid("command requires shared backend").into()),
    };
    print(&value)
}

#[derive(Subcommand)]
enum PromptSubcommand {
    /// Build or conditionally auto-build a session-driven BPE & formula profile from Copilot logs
    BuildBpe {
        /// Lookback window in hours (default: 168h / 7d)
        #[arg(long, default_value_t = 168.0)]
        hours: f64,
        /// Preset lookback window (`24h`, `7d`, `14d`, `30d`, `90d`)
        #[arg(long)]
        window: Option<String>,
        /// Session source (`copilot` or `all`)
        #[arg(long, value_enum, default_value_t = BpeSource::Copilot)]
        source: BpeSource,
        /// Minimum total occurrences required to learn a rule
        #[arg(long, default_value_t = 3)]
        min_freq: usize,
        /// Minimum distinct sessions required to learn a rule
        #[arg(long, default_value_t = 2)]
        min_sessions: usize,
        /// Minimum BPE tokens saved per rule
        #[arg(long, default_value_t = 1)]
        min_savings_tokens: usize,
        /// Maximum BPE merges to learn (up to 512)
        #[arg(long, default_value_t = 256)]
        max_merges: usize,
        /// Also scan mounted Windows user profiles (`/mnt/c/Users/*`) when running in WSL
        #[arg(long)]
        include_windows_homes: bool,
        /// Explicit session directory (repeatable; useful for custom paths or tests)
        #[arg(long)]
        session_dir: Vec<PathBuf>,
        /// Only rebuild if session activity, age, or question-pattern drift crosses threshold
        #[arg(long)]
        if_needed: bool,
        /// Preview learned merges and rules without writing `bpe-profile.json`
        #[arg(long)]
        dry_run: bool,
        /// Remove the persisted `bpe-profile.json` and revert to built-in rules
        #[arg(long)]
        reset: bool,
        /// Restore the previously backed-up `bpe-profile.prev.json`
        #[arg(long)]
        rollback: bool,
        /// Override tokenizer profile (`o200k`, `claude-4-6`, `claude-4-7`)
        #[arg(long, value_enum)]
        tokenizer: Option<TokenizerProfile>,
        /// Emit structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Inspect active BPE profile status and whether an automatic rebuild is needed
    BpeStatus {
        /// Lookback window in hours (default: 168h / 7d)
        #[arg(long, default_value_t = 168.0)]
        hours: f64,
        /// Preset lookback window (`24h`, `7d`, `14d`, `30d`, `90d`)
        #[arg(long)]
        window: Option<String>,
        /// Session source (`copilot` or `all`)
        #[arg(long, value_enum, default_value_t = BpeSource::Copilot)]
        source: BpeSource,
        /// Also scan mounted Windows user profiles (`/mnt/c/Users/*`) when running in WSL
        #[arg(long)]
        include_windows_homes: bool,
        /// Explicit session directory (repeatable)
        #[arg(long)]
        session_dir: Vec<PathBuf>,
        /// Emit structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Run built-in red-team self-audit on bpe-profile.json (symlinks, perms, digest, secrets, rules, bounds)
    BpeAudit {
        /// Lookback window in hours (default: 168h / 7d)
        #[arg(long, default_value_t = 168.0)]
        hours: f64,
        /// Preset lookback window (`24h`, `7d`, `14d`, `30d`, `90d`)
        #[arg(long)]
        window: Option<String>,
        /// Session source (`copilot` or `all`)
        #[arg(long, value_enum, default_value_t = BpeSource::Copilot)]
        source: BpeSource,
        /// Also scan mounted Windows user profiles (`/mnt/c/Users/*`) when running in WSL
        #[arg(long)]
        include_windows_homes: bool,
        /// Explicit session directory (repeatable)
        #[arg(long)]
        session_dir: Vec<PathBuf>,
        /// Emit structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Optimize a Markdown instruction file (deduplicate bullets, collapse blanks, apply active BPE replacements)
    OptimizeInstructions {
        /// Path to the Markdown instruction file
        path: PathBuf,
        /// Write the optimized Markdown back in-place
        #[arg(long)]
        write: bool,
        /// Emit structured JSON report
        #[arg(long)]
        json: bool,
    },
}

fn run_prompt_subcommand(sub: &PromptSubcommand) -> Result<()> {
    match sub {
        PromptSubcommand::BuildBpe {
            hours,
            window,
            source,
            min_freq,
            min_sessions,
            min_savings_tokens,
            max_merges,
            include_windows_homes,
            session_dir,
            if_needed,
            dry_run,
            reset,
            rollback,
            tokenizer,
            json,
        } => {
            if *reset && *rollback {
                return Err(code_context::invalid("cannot combine --reset and --rollback").into());
            }
            let report = if *reset {
                code_context::bpe_builder::reset_bpe_profile(None)?
            } else if *rollback {
                code_context::bpe_builder::rollback_bpe_profile(None)?
            } else {
                let eff_hours = match window.as_deref() {
                    Some(w) => code_context::bpe_builder::parse_window_hours(w)?,
                    None => *hours,
                };
                let mut cfg = BpeBuildConfig {
                    window_hours: eff_hours,
                    source: *source,
                    min_freq: *min_freq,
                    min_sessions: *min_sessions,
                    min_savings_tokens: *min_savings_tokens,
                    max_merges: *max_merges,
                    session_dirs: session_dir.clone(),
                    dry_run: *dry_run,
                    if_needed: *if_needed,
                    tokenizer: *tokenizer,
                    ..BpeBuildConfig::default()
                };
                if *include_windows_homes {
                    cfg.include_windows_homes = true;
                }
                code_context::bpe_builder::build_bpe_profile(&cfg)?
            };
            if *json {
                return print(&serde_json::to_value(&report)?);
            }
            let mut stdout = io::stdout().lock();
            let text = code_context::bpe_builder::format_build_report_text(&report);
            stdout.write_all(text.as_bytes())?;
            stdout.write_all(b"\n")?;
            Ok(())
        }
        PromptSubcommand::BpeStatus {
            hours,
            window,
            source,
            include_windows_homes,
            session_dir,
            json,
        } => {
            let eff_hours = match window.as_deref() {
                Some(w) => code_context::bpe_builder::parse_window_hours(w)?,
                None => *hours,
            };
            let mut cfg = BpeBuildConfig {
                window_hours: eff_hours,
                source: *source,
                session_dirs: session_dir.clone(),
                ..BpeBuildConfig::default()
            };
            if *include_windows_homes {
                cfg.include_windows_homes = true;
            }
            let report = code_context::bpe_builder::inspect_bpe_status(&cfg)?;
            if *json {
                return print(&serde_json::to_value(&report)?);
            }
            let mut stdout = io::stdout().lock();
            let text = code_context::bpe_builder::format_status_report_text(&report);
            stdout.write_all(text.as_bytes())?;
            stdout.write_all(b"\n")?;
            Ok(())
        }
        PromptSubcommand::BpeAudit {
            hours,
            window,
            source,
            include_windows_homes,
            session_dir,
            json,
        } => {
            let eff_hours = match window.as_deref() {
                Some(w) => code_context::bpe_builder::parse_window_hours(w)?,
                None => *hours,
            };
            let mut cfg = BpeBuildConfig {
                window_hours: eff_hours,
                source: *source,
                session_dirs: session_dir.clone(),
                ..BpeBuildConfig::default()
            };
            if *include_windows_homes {
                cfg.include_windows_homes = true;
            }
            cfg.validate()?;
            let report = code_context::bpe_builder::audit_bpe_profile(&cfg)?;
            if *json {
                return print(&serde_json::to_value(&report)?);
            }
            let mut stdout = io::stdout().lock();
            let text = code_context::bpe_builder::format_audit_report_text(&report);
            stdout.write_all(text.as_bytes())?;
            stdout.write_all(b"\n")?;
            Ok(())
        }
        PromptSubcommand::OptimizeInstructions { path, write, json } => {
            const MAX_INSTR_BYTES: u64 = 4 * 1024 * 1024;
            let meta = std::fs::symlink_metadata(path)?;
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(code_context::invalid(
                    "refusing to optimize symlink or non-regular instruction file",
                )
                .into());
            }
            if meta.len() > MAX_INSTR_BYTES {
                return Err(code_context::invalid(
                    "instruction file exceeds 4 MiB optimization safety cap",
                )
                .into());
            }
            let content = std::fs::read_to_string(path)?;
            let active = code_context::bpe_builder::load_active_profile();
            let report = code_context::instruction_optimizer::optimize_instructions_markdown(
                &content,
                active.as_ref(),
            );
            if *write && report.optimized_bytes < report.original_bytes {
                let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| std::path::Path::new("."));
                let mut tmp = tempfile::Builder::new()
                    .prefix(".cctx-opt-")
                    .tempfile_in(parent)?;
                std::io::Write::write_all(&mut tmp, report.optimized.as_bytes())?;
                std::io::Write::flush(&mut tmp)?;
                tmp.persist(path).map_err(|e| e.error)?;
            }
            if *json {
                return print(&serde_json::json!({
                    "path": path,
                    "written": *write && report.optimized_bytes < report.original_bytes,
                    "original_bytes": report.original_bytes,
                    "optimized_bytes": report.optimized_bytes,
                    "original_tokens": report.original_tokens,
                    "optimized_tokens": report.optimized_tokens,
                    "duplicate_lines_removed": report.duplicate_lines_removed,
                    "bpe_replacements_applied": report.bpe_replacements_applied,
                    "volatile_prefix_detected": report.volatile_prefix_detected,
                    "saved_pct": report.saved_pct,
                }));
            }
            let mut stdout = io::stdout().lock();
            stdout.write_all(report.optimized.as_bytes())?;
            Ok(())
        }
    }
}

fn print(value: &serde_json::Value) -> Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, &value)?;
    out.write_all(b"\n")?;
    Ok(())
}

fn main() {
    let prog = if invoked_as_pctx() { "pctx" } else { "cctx" };
    if let Err(error) = run() {
        eprintln!("{prog}: {error}");
        std::process::exit(2);
    }
}
