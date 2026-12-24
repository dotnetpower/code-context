pub mod log_cluster;
pub mod watcher_coalesce;
pub mod prompt_cache_plan;
pub mod cold_start_planner;
pub mod snippet_dedup;
pub mod dep_graph_lite;
pub mod session_budget;
pub mod worktree_guard;
pub mod diff_budget;
pub mod doc_outline;
pub mod query_rewrite;
pub mod cache_governance;
pub mod telemetry_math;
pub mod ipc_framing;
pub mod ranking_kernels;
pub mod security_guards;
pub mod token_compressor;
pub mod perf_scheduler;
pub mod audit;
pub mod bpe_builder;
pub mod catalog;
pub mod context;
pub mod daemon;
pub mod diagnostics;
pub mod document;
pub mod engine;
pub mod exclusion_policy;
pub mod experiment;
pub mod files;
pub mod hook;
pub mod incremental;
pub mod journal;
pub mod mcp;
pub mod mcp_servers;
pub mod memory;
pub mod inline_budget;
pub mod outcome;
pub mod probe;
pub mod instruction_optimizer;
pub mod prompt_formula;
pub mod usage_insights;
pub mod planner;
pub mod policy;
pub mod query;
pub mod registration;
pub mod resident;
pub mod resident_experiment;
pub mod search;
pub mod mcp_session_guard;
pub mod shared_mcp;
pub mod watched;
pub mod workspace;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub fn invalid(message: impl Into<String>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, message.into())
}
