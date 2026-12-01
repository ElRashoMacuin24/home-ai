use crate::print_json;
use anyhow::Result;
use clap::Subcommand;
use home_exploration::{browser, desktop, diagnostic_proxy};
use std::{path::PathBuf, time::Duration};

#[derive(Subcommand)]
pub(crate) enum DiagnosticCommand {
    /// Summarize metadata from a browser-exported HAR file locally.
    Browser {
        #[arg(value_name = "HAR")]
        input: PathBuf,
    },
    /// Record timing and status for a local development server's health endpoint.
    Proxy {
        #[arg(long)]
        upstream_port: u16,
        #[arg(long, default_value_t = 8765)]
        port: u16,
        #[arg(long, default_value_t = 60)]
        seconds: u64,
        #[arg(long)]
        report: PathBuf,
    },
    /// Inspect, capture, or click a selected local Windows foreground window.
    Desktop {
        /// Allow time to switch to the window before running the action.
        #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u64).range(0..=30000), global = true)]
        wait_ms: u64,
        #[command(subcommand)]
        command: DesktopCommand,
    },
}

#[derive(Subcommand)]
pub(crate) enum DesktopCommand {
    /// Get the foreground window's identifier and client dimensions.
    Foreground,
    /// Save the selected foreground window's client area to a new BMP.
    Capture {
        #[arg(long)]
        window: String,
        #[arg(long)]
        output: PathBuf,
    },
    /// Click the selected foreground window at client pixel coordinates.
    Click {
        #[arg(long)]
        window: String,
        #[arg(long, allow_negative_numbers = true)]
        x: i32,
        #[arg(long, allow_negative_numbers = true)]
        y: i32,
    },
}

pub(crate) async fn run(command: DiagnosticCommand) -> Result<()> {
    match command {
        DiagnosticCommand::Browser { input } => print_json(&browser::summarize_har(&input)?),
        DiagnosticCommand::Proxy {
            upstream_port,
            port,
            seconds,
            report,
        } => print_json(
            &diagnostic_proxy::record_health(port, upstream_port, seconds, &report).await?,
        ),
        DiagnosticCommand::Desktop { wait_ms, command } => {
            if wait_ms > 0 {
                tokio::time::sleep(Duration::from_millis(wait_ms)).await;
            }
            match command {
                DesktopCommand::Foreground => print_json(&desktop::foreground()?),
                DesktopCommand::Capture { window, output } => {
                    print_json(&desktop::capture(&window, &output)?)
                }
                DesktopCommand::Click { window, x, y } => {
                    print_json(&desktop::click(&window, x, y)?)
                }
            }
        }
    }
}
