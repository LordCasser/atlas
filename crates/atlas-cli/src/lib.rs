//! CLI: clap-based command definitions.

pub mod commands;
pub mod logging;
pub mod runtime;
pub mod tui;

use clap::Parser;

/// Atlas -- Local-first semantic knowledge graph builder.
#[derive(Parser, Debug)]
#[command(name = "atlas", version, about)]
pub struct Cli {
    /// Increase diagnostic output (info level). Stderr only.
    #[arg(short, long, global = true)]
    pub verbose: bool,

    /// Enable debug-level diagnostics. Stderr only.
    #[arg(long, global = true)]
    pub debug: bool,

    /// Log format: "json" for structured JSON, default is compact.
    #[arg(long, global = true, default_value = "compact")]
    pub log_format: logging::LogFormat,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

impl Cli {
    /// Derive the effective verbosity from CLI flags.
    ///
    /// `is_mcp` signals that the command is an MCP server; MCP always defaults
    /// to `info` level so that operational events are never silent.
    pub fn verbosity(&self, is_mcp: bool) -> logging::Verbosity {
        if is_mcp {
            // MCP: verbose (info) floor, debug if --debug is set
            if self.debug {
                return logging::Verbosity::Debug;
            }
            return logging::Verbosity::Verbose;
        }
        if self.debug {
            logging::Verbosity::Debug
        } else if self.verbose {
            logging::Verbosity::Verbose
        } else {
            logging::Verbosity::Default
        }
    }

    /// Derive the effective log format.
    pub fn log_format(&self) -> logging::LogFormat {
        self.log_format
    }
}

#[derive(clap::Subcommand, Debug)]
pub enum Commands {
    /// Show project indexing status and statistics
    Status {
        /// Project root directory
        #[arg(short, long, default_value = ".")]
        project: String,
    },
    /// Check environment readiness (SQLite FTS5, grammar support, schema version)
    Doctor {
        /// Project root directory
        #[arg(short, long, default_value = ".")]
        project: String,
    },
    /// Index a codebase
    Index {
        /// Project root directory
        #[arg(short, long, default_value = ".")]
        project: String,
        /// Only include files matching these glob patterns (can be specified multiple times, e.g. --include "src/**")
        #[arg(long)]
        include: Vec<String>,
        /// Restrict indexing to these directories (convenience: --scope drivers/net is equivalent to --include "drivers/net/**")
        #[arg(long)]
        scope: Vec<String>,
        /// Exclude files matching these glob patterns (can be specified multiple times, e.g. "**/*.test.ts")
        #[arg(long)]
        exclude: Vec<String>,
        /// Analysis depth: "manifest" (fastest, top-level symbols only), "structural" (default, symbols+references+callgraph), or "full" (slower, complete dataflow/CFG)
        #[arg(long, default_value = "structural", value_parser = ["manifest", "structural", "full"])]
        analysis: String,
        /// Allow a lower analysis depth to replace an existing structural/full index.
        #[arg(long)]
        force_reindex: bool,
    },
    /// Incremental sync
    Sync {
        #[arg(short, long, default_value = ".")]
        project: String,
        /// Analysis depth: "structural" (default) | "manifest" (top-level only) | "full"
        #[arg(long, default_value = "structural", value_parser = ["manifest", "structural", "full"])]
        analysis: String,
        /// Allow a lower analysis depth to replace an existing structural/full index.
        #[arg(long)]
        force_reindex: bool,
    },
    /// List indexed files
    Files {
        #[arg(short, long, default_value = ".")]
        project: String,
    },
    /// Inspect and clean recorded Atlas databases and disk usage (~/.atlas-store)
    Store {
        /// Override registry file path (defaults to ~/.atlas-store or $ATLAS_STORE_REGISTRY)
        #[arg(long, global = true)]
        registry: Option<std::path::PathBuf>,

        #[command(subcommand)]
        action: Option<StoreCommands>,
    },
    /// Start MCP server
    #[cfg(feature = "mcp")]
    Mcp {
        #[arg(short, long, default_value = ".")]
        project: String,
        /// Maximum simultaneously open project slots in the MCP registry (1..=64)
        #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u16).range(1..=64))]
        max_open_projects: u16,
        /// Maximum concurrent blocking tool calls (1..=64)
        #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u16).range(1..=64))]
        max_concurrent_calls: u16,
        /// Per-store SQLite page cache budget in MiB for write connection and read-pool total (4..=512)
        #[arg(long, default_value_t = 16, value_parser = clap::value_parser!(u32).range(4..=512))]
        sqlite_cache_mb: u32,
        /// Per-store SQLite mmap cap in MiB (0 disables mmap, max 1024)
        #[arg(long, default_value_t = 64, value_parser = clap::value_parser!(u32).range(0..=1024))]
        sqlite_mmap_mb: u32,
        /// Idle seconds before soft-evicting in-memory GraphSnapshot and InventoryScanCache (0 disables)
        #[arg(long, default_value_t = 300)]
        idle_snapshot_evict_secs: u64,
        /// Optional shared content-addressed FileFacts cache directory across linked worktrees (auto-created)
        #[arg(long)]
        cas_dir: Option<std::path::PathBuf>,
        /// Maximum disk budget in MiB for the shared CAS directory (0 disables size limit)
        #[arg(long, default_value_t = 1024)]
        cas_max_mb: u64,
    },
}

#[derive(clap::Subcommand, Debug)]
pub enum StoreCommands {
    /// List recorded Atlas databases, CAS caches, and disk usage (default)
    List,
    /// Show compact aggregate disk usage statistics across all recorded stores
    Stats,
    /// Remove stale registry entries whose database files no longer exist on disk
    Prune {
        /// Show what would be pruned without modifying the registry
        #[arg(long)]
        dry_run: bool,
    },
    /// Delete Atlas database files and remove their registry entries
    Clean {
        /// Clean the database for a specific project root or database path
        #[arg(long, conflicts_with_all = ["older_than", "all"])]
        project: Option<std::path::PathBuf>,
        /// Clean databases not opened or modified for at least this many days
        #[arg(long, value_name = "DAYS", conflicts_with_all = ["project", "all"])]
        older_than: Option<u64>,
        /// Clean all recorded Atlas databases
        #[arg(long, conflicts_with_all = ["project", "older_than"])]
        all: bool,
        /// Also clean matching recorded shared CAS cache directories (--cas-dir)
        #[arg(long)]
        include_cas: bool,
        /// Show what would be deleted without removing any files or modifying the registry
        #[arg(long)]
        dry_run: bool,
        /// Delete even if a live Atlas process appears to hold a lock on the database
        #[arg(long)]
        force: bool,
    },
}

#[cfg(test)]
mod store_cli_tests {
    use super::*;

    #[test]
    fn store_subcommands_parse_defaults_and_options() {
        let default_store = Cli::try_parse_from(["atlas", "store"]).expect("bare atlas store");
        assert!(matches!(
            default_store.command,
            Some(Commands::Store {
                registry: None,
                action: None
            })
        ));

        let stats = Cli::try_parse_from(["atlas", "store", "--registry", "/tmp/reg", "stats"])
            .expect("store stats with registry");
        assert!(matches!(
            stats.command,
            Some(Commands::Store {
                registry: Some(ref p),
                action: Some(StoreCommands::Stats),
            }) if p == std::path::Path::new("/tmp/reg")
        ));

        let clean = Cli::try_parse_from([
            "atlas",
            "store",
            "clean",
            "--all",
            "--include-cas",
            "--dry-run",
            "--force",
        ])
        .expect("store clean flags");
        assert!(matches!(
            clean.command,
            Some(Commands::Store {
                action: Some(StoreCommands::Clean {
                    project: None,
                    older_than: None,
                    all: true,
                    include_cas: true,
                    dry_run: true,
                    force: true,
                }),
                ..
            })
        ));

        // Conflicting selectors must be rejected by clap.
        assert!(
            Cli::try_parse_from(["atlas", "store", "clean", "--all", "--older-than", "7"]).is_err()
        );
    }
}

#[cfg(all(test, feature = "mcp"))]
mod mcp_cli_tests {
    use super::*;

    #[test]
    fn mcp_subcommand_parses_defaults_and_stage1_stage2_flags() {
        let defaults = Cli::try_parse_from(["atlas", "mcp"]).expect("default mcp flags");
        match defaults.command {
            Some(Commands::Mcp {
                max_open_projects,
                max_concurrent_calls,
                sqlite_cache_mb,
                sqlite_mmap_mb,
                idle_snapshot_evict_secs,
                cas_dir,
                cas_max_mb,
                ..
            }) => {
                assert_eq!(max_open_projects, 4);
                assert_eq!(max_concurrent_calls, 4);
                assert_eq!(sqlite_cache_mb, 16);
                assert_eq!(sqlite_mmap_mb, 64);
                assert_eq!(idle_snapshot_evict_secs, 300);
                assert!(cas_dir.is_none());
                assert_eq!(cas_max_mb, 1024);
            }
            other => panic!("expected Commands::Mcp, got {other:?}"),
        }

        let custom = Cli::try_parse_from([
            "atlas",
            "mcp",
            "--max-open-projects",
            "6",
            "--max-concurrent-calls",
            "8",
            "--sqlite-cache-mb",
            "32",
            "--sqlite-mmap-mb",
            "0",
            "--idle-snapshot-evict-secs",
            "120",
            "--cas-dir",
            "/tmp/atlas-cas",
            "--cas-max-mb",
            "512",
        ])
        .expect("custom mcp flags");
        match custom.command {
            Some(Commands::Mcp {
                max_open_projects,
                max_concurrent_calls,
                sqlite_cache_mb,
                sqlite_mmap_mb,
                idle_snapshot_evict_secs,
                cas_dir,
                cas_max_mb,
                ..
            }) => {
                assert_eq!(max_open_projects, 6);
                assert_eq!(max_concurrent_calls, 8);
                assert_eq!(sqlite_cache_mb, 32);
                assert_eq!(sqlite_mmap_mb, 0);
                assert_eq!(idle_snapshot_evict_secs, 120);
                assert_eq!(cas_dir, Some(std::path::PathBuf::from("/tmp/atlas-cas")));
                assert_eq!(cas_max_mb, 512);
            }
            other => panic!("expected Commands::Mcp, got {other:?}"),
        }
    }
}
