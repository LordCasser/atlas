//! `atlas store` — inspect and clean recorded Atlas databases and CAS disk usage
//! tracked in `~/.atlas-store`.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use atlas_engine::{StoreCleanFilter, StoreCleanReport, StoreRegistry, StoreUsageSummary};

use crate::StoreCommands;

pub fn run(
    registry_override: Option<PathBuf>,
    action: Option<StoreCommands>,
) -> anyhow::Result<()> {
    let reg_path = match registry_override {
        Some(path) => path,
        None => StoreRegistry::cli_default_path()?,
    };
    let registry = StoreRegistry::open(reg_path);

    match action.unwrap_or(StoreCommands::List) {
        StoreCommands::List => run_list(&registry),
        StoreCommands::Stats => run_stats(&registry),
        StoreCommands::Prune { dry_run } => run_prune(&registry, dry_run),
        StoreCommands::Clean {
            project,
            older_than,
            all,
            include_cas,
            dry_run,
            force,
        } => run_clean(
            &registry,
            project,
            older_than,
            all,
            include_cas,
            dry_run,
            force,
        ),
    }
}

fn run_list(registry: &StoreRegistry) -> anyhow::Result<()> {
    let summary = registry.inspect()?;
    println!("Atlas Store Registry");
    println!("====================");
    println!("  Registry file:   {}", summary.registry_path.display());
    println!(
        "  Databases:       {} total ({} present, {} missing)",
        summary.total_entries, summary.existing_entries, summary.missing_entries
    );
    if !summary.cas_dirs.is_empty() {
        let existing_cas = summary.cas_dirs.iter().filter(|c| c.exists).count();
        println!(
            "  CAS caches:      {} total ({} present)",
            summary.cas_dirs.len(),
            existing_cas
        );
    }
    println!("  Total disk use:  {}", format_bytes(summary.total_bytes));

    if summary.entries.is_empty() && summary.cas_dirs.is_empty() {
        println!();
        println!("  (No Atlas databases recorded yet.)");
        return Ok(());
    }

    if !summary.entries.is_empty() {
        let now = unix_now_secs();
        let mut sorted = summary.entries.clone();
        sorted.sort_by(|a, b| {
            b.total_bytes
                .cmp(&a.total_bytes)
                .then_with(|| a.entry.db_path.cmp(&b.entry.db_path))
        });

        println!();
        println!(
            "  {:<10} {:<10} {:<12} Database",
            "Size", "Status", "Last Opened"
        );
        println!("  {:-<10} {:-<10} {:-<12} {:-<40}", "", "", "", "");
        for item in &sorted {
            let status = if item.exists { "present" } else { "missing" };
            let age = format_age(now.saturating_sub(item.entry.last_opened_at));
            let mut detail = item.entry.db_path.display().to_string();
            if item.wal_shm_bytes > 0 || item.backup_bytes > 0 {
                detail.push_str(&format!(
                    "  [db={}, wal/shm={}, backups={}]",
                    format_bytes(item.db_bytes),
                    format_bytes(item.wal_shm_bytes),
                    format_bytes(item.backup_bytes),
                ));
            }
            println!(
                "  {:<10} {:<10} {:<12} {}",
                format_bytes(item.total_bytes),
                status,
                age,
                detail
            );
        }
    }

    if !summary.cas_dirs.is_empty() {
        let now = unix_now_secs();
        println!();
        println!("  Shared CAS Caches:");
        println!("  {:<10} {:<10} {:<12} Path", "Size", "Status", "Last Used");
        println!("  {:-<10} {:-<10} {:-<12} {:-<40}", "", "", "", "");
        for cas in &summary.cas_dirs {
            let status = if cas.exists { "present" } else { "missing" };
            let age = format_age(now.saturating_sub(cas.entry.last_used_at));
            println!(
                "  {:<10} {:<10} {:<12} {} ({} files)",
                format_bytes(cas.total_bytes),
                status,
                age,
                cas.entry.path.display(),
                cas.file_count
            );
        }
    }

    if summary.missing_entries > 0 {
        println!();
        println!(
            "  Tip: {} missing database entry(s) can be removed with `atlas store prune`.",
            summary.missing_entries
        );
    }

    Ok(())
}

fn run_stats(registry: &StoreRegistry) -> anyhow::Result<()> {
    let summary = registry.inspect()?;
    print_stats_summary(&summary);
    Ok(())
}

fn print_stats_summary(summary: &StoreUsageSummary) {
    println!("Atlas Store Disk Usage");
    println!("======================");
    println!("  Registry file:   {}", summary.registry_path.display());
    println!(
        "  Databases:       {} total ({} present, {} missing)",
        summary.total_entries, summary.existing_entries, summary.missing_entries
    );
    println!(
        "  SQLite DBs:      {}",
        format_bytes(summary.total_db_bytes)
    );
    println!(
        "  WAL/SHM files:   {}",
        format_bytes(summary.total_wal_shm_bytes)
    );
    println!(
        "  Corrupt backups: {}",
        format_bytes(summary.total_backup_bytes)
    );
    println!(
        "  Shared CAS dirs: {} ({} recorded)",
        format_bytes(summary.total_cas_bytes),
        summary.cas_dirs.len()
    );
    println!("  Total disk use:  {}", format_bytes(summary.total_bytes));
}

fn run_prune(registry: &StoreRegistry, dry_run: bool) -> anyhow::Result<()> {
    let report = registry.prune_missing(dry_run)?;
    print_clean_report("Atlas Store Prune", &report);
    Ok(())
}

fn run_clean(
    registry: &StoreRegistry,
    project: Option<PathBuf>,
    older_than: Option<u64>,
    all: bool,
    include_cas: bool,
    dry_run: bool,
    force: bool,
) -> anyhow::Result<()> {
    let filter = if let Some(path) = project {
        StoreCleanFilter::Project(path)
    } else if let Some(days) = older_than {
        StoreCleanFilter::OlderThanDays(days)
    } else if all {
        StoreCleanFilter::All
    } else {
        anyhow::bail!(
            "Specify a clean target: --project <PATH>, --older-than <DAYS>, or --all (add --dry-run to preview)."
        );
    };

    let report = registry.clean(filter, include_cas, dry_run, force)?;
    print_clean_report("Atlas Store Clean", &report);
    Ok(())
}

fn print_clean_report(title: &str, report: &StoreCleanReport) {
    let suffix = if report.dry_run { " (dry run)" } else { "" };
    println!("{title}{suffix}");
    println!("{}", "=".repeat(title.len() + suffix.len()));

    let verb = if report.dry_run {
        "Would remove"
    } else {
        "Removed"
    };
    let prune_verb = if report.dry_run {
        "Would prune"
    } else {
        "Pruned"
    };

    println!("  {verb} DBs:      {}", report.removed_dbs.len());
    if !report.removed_cas_dirs.is_empty() {
        println!("  {verb} CAS dirs: {}", report.removed_cas_dirs.len());
    }
    if report.files_removed > 0 || report.bytes_reclaimed > 0 {
        let reclaim_label = if report.dry_run {
            "Would reclaim"
        } else {
            "Reclaimed"
        };
        println!(
            "  {reclaim_label:<16} {} ({} files)",
            format_bytes(report.bytes_reclaimed),
            report.files_removed
        );
    }
    if !report.pruned_missing_dbs.is_empty() || !report.pruned_missing_cas_dirs.is_empty() {
        println!(
            "  {prune_verb} stale:  {} DB(s), {} CAS dir(s)",
            report.pruned_missing_dbs.len(),
            report.pruned_missing_cas_dirs.len()
        );
    }
    if !report.skipped.is_empty() {
        println!("  Skipped:         {}", report.skipped.len());
    }

    for path in &report.removed_dbs {
        println!("    - [db] {}", path.display());
    }
    for path in &report.removed_cas_dirs {
        println!("    - [cas] {}", path.display());
    }
    for path in &report.pruned_missing_dbs {
        println!("    - [stale db] {}", path.display());
    }
    for path in &report.pruned_missing_cas_dirs {
        println!("    - [stale cas] {}", path.display());
    }
    for skipped in &report.skipped {
        println!(
            "    ! [skipped] {} — {}",
            skipped.db_path.display(),
            skipped.reason
        );
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn format_age(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s ago")
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86_400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86_400)
    }
}
