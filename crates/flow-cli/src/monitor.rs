//! Optional file notifications are hints, never an alternative store.
//! The CLI holds the ordinary repository lock from query through publication.
//! A monitor can only nominate paths. It cannot supply content or write history.
#[cfg(not(target_os = "linux"))]
use crate::Cli;
#[cfg(not(target_os = "linux"))]
use anyhow::Result;
#[cfg(not(target_os = "linux"))]
use flow_local::Store;
#[cfg(not(target_os = "linux"))]
use std::path::Path;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod watch;
#[cfg(target_os = "linux")]
pub use linux::{begin, command, Ticket};

#[derive(clap::Subcommand)]
pub enum Action {
    /// Start one background watcher for this local project.
    Start,
    /// Report whether the watcher is active and how often it avoided a full scan.
    Status,
    /// Stop watching. Ordinary Flow commands continue to work.
    Stop,
    #[cfg(target_os = "linux")]
    #[command(hide = true)]
    Serve,
}

#[cfg(not(target_os = "linux"))]
pub fn command(_: &Cli, _: &Path, _: &Action) -> Result<()> {
    anyhow::bail!("File monitoring needs Linux inotify. Flow still works without monitoring.")
}

#[cfg(not(target_os = "linux"))]
pub struct Ticket {
    pub paths: Option<Vec<String>>,
}
#[cfg(not(target_os = "linux"))]
pub fn begin(_: &Store) -> Option<Ticket> {
    None
}
#[cfg(not(target_os = "linux"))]
impl Ticket {
    pub fn finish(self, _: &Store, _: bool, _: Vec<String>) {}
}
