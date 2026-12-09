//! `atlas mcp` command — start the MCP (Model Context Protocol) server.
//!
//! Reads JSON-RPC requests from stdin, writes responses to stdout,
//! using rmcp's newline-delimited JSON-RPC stdio transport.

pub fn run(project: &str) -> anyhow::Result<()> {
    run_with_config(project, atlas_mcp::McpServerConfig::default())
}

pub fn run_with_config(project: &str, config: atlas_mcp::McpServerConfig) -> anyhow::Result<()> {
    let config = config.normalized();
    tracing::info!(
        max_open_projects = config.max_open_projects,
        max_concurrent_calls = config.max_concurrent_calls,
        sqlite_cache_mb = config.sqlite_cache_mb,
        sqlite_mmap_mb = config.sqlite_mmap_mb,
        idle_snapshot_evict_secs = config.idle_snapshot_evict_secs,
        cas_dir = ?config.cas_dir,
        cas_max_mb = config.cas_max_mb,
        "Starting Atlas MCP server..."
    );
    tracing::info!(
        "Initial project argument ignored by MCP startup; call project(action=\"open\", project_path=\"{}\") from the MCP client.",
        project
    );

    let server = atlas_mcp::McpServer::new_unopened_with_config(config);
    server.serve()
}
