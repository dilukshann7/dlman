//! CLI command implementations

use crate::{ConfigAction, OutputFormat, QueueAction};
use anyhow::{anyhow, Result};
use console::style;
use dlman_core::DlmanCore;
use dlman_types::{Download, DownloadStatus, QueueOptions};
use std::path::PathBuf;
use uuid::Uuid;

// ============================================================================
// Download Commands
// ============================================================================

pub async fn add_download(
    core: &DlmanCore,
    url: &str,
    output: Option<PathBuf>,
    queue: Option<String>,
    connections: Option<u32>,
    now: bool,
    format: OutputFormat,
) -> Result<()> {
    // The saved folder must not depend on where a later command runs.
    let destination = std::path::absolute(output.unwrap_or_else(|| PathBuf::from(".")))?;
    if destination.is_file() {
        return Err(anyhow!("{} is a file. --output takes the folder to save in.", destination.display()));
    }

    let queue_id = match queue {
        Some(id) => Uuid::parse_str(&id)?,
        None => Uuid::nil(), // Default queue
    };

    // The CLI process owns its transfers: a download starts only with --now,
    // and then the command stays until it finishes.
    let download = core.add_download(url, destination, queue_id, None, None, false).await?;

    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&download.clone().without_secrets())?);
        }
        OutputFormat::Human | OutputFormat::Table => {
            println!(
                "{} Added download: {}",
                style("✓").green().bold(),
                style(&download.filename).cyan()
            );
            println!("  ID: {}", download.id);
            if let Some(size) = download.size {
                println!("  Size: {}", human_bytes::human_bytes(size as f64));
            }
            if !now {
                println!("  Queued. Start it with: dlman resume {}", download.id);
            }
        }
    }

    if now {
        run_to_completion(core, download.id, connections, format).await?;
    }
    Ok(())
}

/// Start a download and stay until it finishes. Ctrl+C pauses it, so a later
/// `dlman resume` continues where it stopped.
pub async fn run_to_completion(
    core: &DlmanCore,
    id: Uuid,
    connections: Option<u32>,
    format: OutputFormat,
) -> Result<()> {
    use dlman_types::CoreEvent;
    let mut events = core.subscribe();
    let progress = crate::progress::DownloadProgress::new();
    let show = !matches!(format, OutputFormat::Json);
    if show {
        progress.add_download(&core.get_download(id).await?).await;
    }
    core.resume_download_with(id, connections).await?;
    let status = loop {
        tokio::select! {
            event = events.recv() => match event {
                Ok(event) => {
                    if show {
                        progress.handle_event(&event).await;
                    }
                    if let CoreEvent::DownloadStatusChanged { id: changed, status, error } = event {
                        if changed == id && !matches!(status, DownloadStatus::Downloading | DownloadStatus::Queued | DownloadStatus::Pending) {
                            break (status, error);
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    // Progress was dropped; the record still has the true status.
                    let download = core.get_download(id).await?;
                    if !matches!(download.status, DownloadStatus::Downloading | DownloadStatus::Queued | DownloadStatus::Pending) {
                        break (download.status, download.error);
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break (DownloadStatus::Failed, Some("The engine stopped.".into())),
            },
            _ = tokio::signal::ctrl_c() => {
                core.pause_download(id).await?;
                break (DownloadStatus::Paused, None);
            }
        }
    };
    if show {
        progress.clear().await;
    }
    match status {
        (DownloadStatus::Completed, _) => {
            if show {
                println!("{} Download complete", style("✓").green().bold());
            }
            Ok(())
        }
        (DownloadStatus::Paused, _) => {
            if show {
                println!("{} Paused. Continue with: dlman resume {id}", style("⏸").yellow());
            }
            Ok(())
        }
        (status, error) => anyhow::bail!(
            "Download ended as {:?}: {}",
            status,
            error.as_deref().unwrap_or("no details")
        ),
    }
}

/// Run a queue and stay until its work is done. Ctrl+C pauses its downloads, so
/// a later `dlman queue start` continues where they stopped.
async fn run_queue(core: &DlmanCore, id: Uuid, format: OutputFormat) -> Result<()> {
    use dlman_types::CoreEvent;
    let show = !matches!(format, OutputFormat::Json);
    let progress = crate::progress::DownloadProgress::new();
    let mut events = core.subscribe();
    let queued: Vec<Uuid> = core
        .get_all_downloads()
        .await?
        .into_iter()
        .filter(|d| {
            d.queue_id == id
                && !matches!(d.status, DownloadStatus::Completed | DownloadStatus::Cancelled | DownloadStatus::Deleted)
        })
        .map(|d| d.id)
        .collect();
    core.start_queue(id).await?;
    if show {
        println!("{} Queue started: {} download(s)", style("✓").green().bold(), queued.len());
    }

    // The queue itself knows when it is done; events only move the bars.
    let mut check = tokio::time::interval(std::time::Duration::from_millis(250));
    let interrupted = loop {
        tokio::select! {
            event = events.recv() => {
                let Ok(event) = event else { continue };
                if !show { continue }
                if let CoreEvent::DownloadStatusChanged { id: changed, status: DownloadStatus::Downloading, .. } = &event {
                    if let Ok(download) = core.get_download(*changed).await {
                        progress.show_download(&download).await;
                    }
                }
                progress.handle_event(&event).await;
            }
            _ = check.tick() => {
                if !core.is_queue_running(id).await {
                    break false;
                }
            }
            _ = tokio::signal::ctrl_c() => {
                core.stop_queue(id).await?;
                break true;
            }
        }
    };
    if show {
        progress.clear().await;
    }

    let mut completed = 0;
    let mut failed = Vec::new();
    for id in &queued {
        // Deleted in the meantime
        let Ok(download) = core.get_download(*id).await else { continue };
        match download.status {
            DownloadStatus::Completed => completed += 1,
            DownloadStatus::Failed => failed.push(download),
            _ => {}
        }
    }
    if matches!(format, OutputFormat::Json) {
        let summary = serde_json::json!({
            "queue_id": id, "total": queued.len(), "completed": completed,
            "failed": failed.len(), "paused": interrupted,
        });
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        for download in &failed {
            println!(
                "{} {}: {}",
                style("✗").red(),
                download.filename,
                download.error.as_deref().unwrap_or("no details")
            );
        }
        if interrupted {
            println!("{} Paused. Continue with: dlman queue start {id}", style("⏸").yellow());
        } else {
            println!("{} {completed} of {} download(s) complete", style("✓").green().bold(), queued.len());
        }
    }
    if !interrupted && !failed.is_empty() {
        anyhow::bail!("{} download(s) failed", failed.len());
    }
    Ok(())
}

/// `text` cut to `max` characters, with an ellipsis if something is missing.
fn shorten(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let start: String = text.chars().take(max.saturating_sub(3)).collect();
    format!("{start}...")
}

pub async fn list_downloads(
    core: &DlmanCore,
    status_filter: Option<String>,
    queue_filter: Option<String>,
    show_all: bool,
    format: OutputFormat,
) -> Result<()> {
    let downloads = core.get_all_downloads().await?;

    // Apply filters
    let filtered: Vec<_> = downloads
        .into_iter()
        .filter(|d| {
            if let Some(ref status) = status_filter {
                let s = format!("{:?}", d.status).to_lowercase();
                if !s.contains(&status.to_lowercase()) {
                    return false;
                }
            }
            if let Some(ref queue) = queue_filter {
                if let Ok(qid) = Uuid::parse_str(queue) {
                    if d.queue_id != qid {
                        return false;
                    }
                }
            }
            true
        })
        .collect();

    match format {
        OutputFormat::Json => {
            let filtered: Vec<_> = filtered.into_iter().map(Download::without_secrets).collect();
            println!("{}", serde_json::to_string_pretty(&filtered)?);
        }
        OutputFormat::Table => {
            use tabled::{Table, Tabled};

            #[derive(Tabled)]
            struct DownloadRow {
                id: String,
                filename: String,
                size: String,
                progress: String,
                status: String,
            }

            let rows: Vec<DownloadRow> = filtered
                .iter()
                .map(|d| DownloadRow {
                    id: d.id.to_string()[..8].to_string(),
                    filename: shorten(&d.filename, 30),
                    size: d
                        .size
                        .map(|s| human_bytes::human_bytes(s as f64))
                        .unwrap_or_else(|| "?".to_string()),
                    progress: format!("{:.1}%", d.progress()),
                    status: format!("{:?}", d.status),
                })
                .collect();

            println!("{}", Table::new(rows));
        }
        OutputFormat::Human => {
            if filtered.is_empty() {
                println!("{}", style("No downloads found").dim());
                return Ok(());
            }

            for download in &filtered {
                print_download_summary(download, show_all);
            }
            println!();
            println!(
                "{} download(s) total",
                style(filtered.len()).bold()
            );
        }
    }

    Ok(())
}

fn print_download_summary(download: &Download, detailed: bool) {
    let status_icon = match download.status {
        DownloadStatus::Completed => style("✓").green(),
        DownloadStatus::Downloading => style("↓").cyan(),
        DownloadStatus::Paused => style("⏸").yellow(),
        DownloadStatus::Failed => style("✗").red(),
        DownloadStatus::Cancelled => style("○").dim(),
        _ => style("·").dim(),
    };

    let progress = format!("{:.1}%", download.progress());

    println!(
        "{} {} {} [{}]",
        status_icon,
        style(&download.filename).bold(),
        style(&progress).dim(),
        style(format!("{:?}", download.status)).dim()
    );

    if detailed {
        println!("    ID: {}", download.id);
        println!("    URL: {}", download.url);
        if let Some(size) = download.size {
            println!(
                "    Size: {} / {}",
                human_bytes::human_bytes(download.downloaded as f64),
                human_bytes::human_bytes(size as f64)
            );
        }
        if let Some(ref error) = download.error {
            println!("    Error: {}", style(error).red());
        }
        println!();
    }
}

pub async fn show_info(core: &DlmanCore, id: &str, format: OutputFormat) -> Result<()> {
    let uuid = Uuid::parse_str(id)?;
    let download = core.get_download(uuid).await?;

    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&download.without_secrets())?);
        }
        _ => {
            print_download_summary(&download, true);
        }
    }

    Ok(())
}

pub async fn pause_download(core: &DlmanCore, id: &str, _format: OutputFormat) -> Result<()> {
    let uuid = Uuid::parse_str(id)?;
    core.pause_download(uuid).await?;
    println!("{} Download paused", style("✓").green().bold());
    Ok(())
}

pub async fn resume_download(core: &DlmanCore, id: &str, format: OutputFormat) -> Result<()> {
    let uuid = Uuid::parse_str(id)?;
    run_to_completion(core, uuid, None, format).await
}

pub async fn cancel_download(core: &DlmanCore, id: &str, _format: OutputFormat) -> Result<()> {
    let uuid = Uuid::parse_str(id)?;
    core.cancel_download(uuid).await?;
    println!("{} Download cancelled", style("✓").green().bold());
    Ok(())
}

pub async fn delete_download(
    core: &DlmanCore,
    id: &str,
    with_file: bool,
    _format: OutputFormat,
) -> Result<()> {
    let uuid = Uuid::parse_str(id)?;
    core.delete_download(uuid, with_file).await?;
    println!("{} Download deleted", style("✓").green().bold());
    Ok(())
}

// ============================================================================
// Queue Commands
// ============================================================================

pub async fn queue_action(
    core: &DlmanCore,
    action: QueueAction,
    format: OutputFormat,
) -> Result<()> {
    match action {
        QueueAction::List => {
            let queues = core.get_queues().await;

            match format {
                OutputFormat::Json => {
                    println!("{}", serde_json::to_string_pretty(&queues)?);
                }
                OutputFormat::Table => {
                    use tabled::{Table, Tabled};

                    #[derive(Tabled)]
                    struct QueueRow {
                        id: String,
                        name: String,
                        color: String,
                        max_concurrent: u32,
                    }

                    let rows: Vec<QueueRow> = queues
                        .iter()
                        .map(|q| QueueRow {
                            id: q.id.to_string()[..8].to_string(),
                            name: q.name.clone(),
                            color: q.color.clone(),
                            max_concurrent: q.max_concurrent,
                        })
                        .collect();

                    println!("{}", Table::new(rows));
                }
                OutputFormat::Human => {
                    for queue in &queues {
                        println!(
                            "{} {} ({})",
                            style("•").color256(
                                queue.color.get(1..3)
                                    .and_then(|red| u8::from_str_radix(red, 16).ok())
                                    .unwrap_or(255)
                            ),
                            style(&queue.name).bold(),
                            queue.id
                        );
                    }
                }
            }
        }

        QueueAction::Create {
            name,
            color,
            max_concurrent,
            speed_limit,
        } => {
            let options = QueueOptions {
                color,
                max_concurrent,
                speed_limit: speed_limit.map(Some),
                ..Default::default()
            };

            let queue = core.create_queue(&name, options).await?;
            println!(
                "{} Created queue: {} ({})",
                style("✓").green().bold(),
                style(&queue.name).cyan(),
                queue.id
            );
        }

        QueueAction::Delete { id } => {
            let uuid = Uuid::parse_str(&id)?;
            core.delete_queue(uuid).await?;
            println!("{} Queue deleted", style("✓").green().bold());
        }

        QueueAction::Start { id } => {
            let uuid = Uuid::parse_str(&id)?;
            run_queue(core, uuid, format).await?;
        }

        QueueAction::Stop { id } => {
            let uuid = Uuid::parse_str(&id)?;
            core.stop_queue(uuid).await?;
            println!("{} Queue stopped", style("✓").green().bold());
        }
    }

    Ok(())
}

// ============================================================================
// Probe Commands
// ============================================================================

pub async fn probe_urls(core: &DlmanCore, urls: Vec<String>, format: OutputFormat) -> Result<()> {
    let results = core.probe_links(urls).await;

    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&results)?);
        }
        OutputFormat::Table => {
            use tabled::{Table, Tabled};

            #[derive(Tabled)]
            struct LinkRow {
                filename: String,
                size: String,
                resumable: String,
            }

            let rows: Vec<LinkRow> = results
                .iter()
                .map(|info| LinkRow {
                    filename: shorten(&info.filename, 40),
                    size: info
                        .size
                        .map(|s| human_bytes::human_bytes(s as f64))
                        .unwrap_or_else(|| "?".to_string()),
                    resumable: if info.resumable { "Yes" } else { "No" }.to_string(),
                })
                .collect();

            println!("{}", Table::new(rows));
        }
        OutputFormat::Human => {
            for info in &results {
                if let Some(ref error) = info.error {
                    println!(
                        "{} {}: {}",
                        style("✗").red(),
                        info.url,
                        style(error).red()
                    );
                } else {
                    println!("{} {}", style("✓").green(), info.filename);
                    if let Some(size) = info.size {
                        println!("    Size: {}", human_bytes::human_bytes(size as f64));
                    }
                    if let Some(ref ct) = info.content_type {
                        println!("    Type: {}", ct);
                    }
                    println!(
                        "    Resumable: {}",
                        if info.resumable {
                            style("Yes").green()
                        } else {
                            style("No").yellow()
                        }
                    );
                }
            }
        }
    }

    Ok(())
}

// ============================================================================
// Data Commands
// ============================================================================

pub async fn import_data(
    core: &DlmanCore,
    file: PathBuf,
    _format: OutputFormat,
) -> Result<()> {
    let content = tokio::fs::read_to_string(&file).await?;
    core.import_data(&content).await?;
    println!(
        "{} Data imported from {}",
        style("✓").green().bold(),
        file.display()
    );
    Ok(())
}

pub async fn export_data(
    core: &DlmanCore,
    output: Option<PathBuf>,
    include_secrets: bool,
    _format: OutputFormat,
) -> Result<()> {
    let data = core.export_data(include_secrets).await?;

    match output {
        Some(path) => {
            tokio::fs::write(&path, &data).await?;
            println!(
                "{} Data exported to {}",
                style("✓").green().bold(),
                path.display()
            );
        }
        None => {
            println!("{}", data);
        }
    }

    Ok(())
}

// ============================================================================
// Config Commands
// ============================================================================

pub async fn config_action(
    core: &DlmanCore,
    action: Option<ConfigAction>,
    format: OutputFormat,
) -> Result<()> {
    match action {
        None | Some(ConfigAction::Show) => {
            let settings = core.get_settings().await;

            match format {
                OutputFormat::Json => {
                    println!("{}", serde_json::to_string_pretty(&settings.without_secrets())?);
                }
                _ => {
                    println!("DLMan Configuration:");
                    println!();
                    println!(
                        "  Default download path: {}",
                        settings.default_download_path.display()
                    );
                    println!(
                        "  Max concurrent downloads: {}",
                        settings.max_concurrent_downloads
                    );
                    println!("  Default segments: {}", settings.default_segments);
                    println!(
                        "  Global speed limit: {}",
                        settings
                            .global_speed_limit
                            .map(|s| human_bytes::human_bytes(s as f64) + "/s")
                            .unwrap_or_else(|| "Unlimited".to_string())
                    );
                    println!("  Theme: {:?}", settings.theme);
                    println!("  Dev mode: {}", settings.dev_mode);
                }
            }
        }

        Some(ConfigAction::Get { key }) => {
            let settings = core.get_settings().await;
            let value = match key.as_str() {
                "default_download_path" => settings.default_download_path.display().to_string(),
                "max_concurrent_downloads" => settings.max_concurrent_downloads.to_string(),
                "default_segments" => settings.default_segments.to_string(),
                "theme" => format!("{:?}", settings.theme),
                "dev_mode" => settings.dev_mode.to_string(),
                _ => return Err(anyhow!("Unknown config key: {}", key)),
            };
            println!("{}", value);
        }

        Some(ConfigAction::Set { key, value }) => {
            let mut settings = core.get_settings().await;

            match key.as_str() {
                "default_download_path" => settings.default_download_path = PathBuf::from(value),
                "max_concurrent_downloads" => settings.max_concurrent_downloads = value.parse()?,
                "default_segments" => settings.default_segments = value.parse()?,
                "dev_mode" => settings.dev_mode = value.parse()?,
                _ => return Err(anyhow!("Unknown or read-only config key: {}", key)),
            }

            core.update_settings(settings).await?;
            println!("{} Config updated", style("✓").green().bold());
        }

        Some(ConfigAction::Reset) => {
            use dialoguer::Confirm;

            let confirmed = Confirm::new()
                .with_prompt("Reset all settings to defaults?")
                .default(false)
                .interact()?;

            if confirmed {
                core.update_settings(dlman_types::Settings::default())
                    .await?;
                println!("{} Settings reset to defaults", style("✓").green().bold());
            }
        }
    }

    Ok(())
}
