//! Optional process per hybrid checkout. Only saved snapshots are sent.
//! The OS releases the worker lock after a crash. A stop request doesn't
//! signal a cached PID, which might by then belong to another process.
use crate::{hybrid, offline, team, Cli};
use anyhow::{ensure, Context, Result};
use flow_local::Store;
use serde_json::{json, Value};
use std::{
    env,
    fs::{self, File},
    io::{self, Write},
    path::Path,
    process::{self, Stdio},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const LOCK: &str = ".flow/replicator.lock";
const REQUEST: &str = ".flow/replicator.run";
const REPORT: &str = ".flow/replicator.json";

#[derive(clap::Subcommand)]
pub enum Action {
    /// Run background checkpoints using this process's Flow credentials.
    Start {
        /// Seconds between replication attempts.
        #[arg(long,default_value_t=5,value_parser=clap::value_parser!(u32).range(1..=60))]
        interval: u32,
        /// Publish the task and edited paths, including names of unsaved files.
        #[arg(long)]
        activity: bool,
    },
    /// Inspect the worker and its latest attempt without contacting the server.
    Status,
    /// Stop after any current checkpoint, leaving local history intact.
    Stop,
    #[command(hide = true)]
    Serve {
        interval: u32,
        #[arg(long)]
        activity: bool,
    },
}

fn lock(root: &Path) -> Result<Option<File>> {
    let path = root.join(LOCK);
    ensure!(!path.is_symlink(), "Invalid worker lock.");
    let file = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    ensure!(file.metadata()?.is_file(), "Invalid worker lock.");
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub fn running(root: &Path) -> Result<bool> {
    Ok(root.join(LOCK).try_exists()? && lock(root)?.is_none())
}

// Retry brief contention with the worker. No worker holds the checkout
// lock while waiting on a server. Unrelated operation errors pass through.
pub fn open(root: &Path) -> Result<Store> {
    for _ in 0..50 {
        match Store::open(root) {
            Err(e)
                if matches!(
                    e.downcast_ref::<fs::TryLockError>(),
                    Some(fs::TryLockError::WouldBlock)
                ) && running(root)? =>
            {
                thread::sleep(Duration::from_millis(10))
            }
            result => return result,
        }
    }
    Store::open(root)
}

fn write(root: &Path, name: &str, data: &Value) -> Result<()> {
    let mut out = tempfile::NamedTempFile::new_in(root.join(".flow"))?;
    out.write_all(&serde_json::to_vec(data)?)?;
    out.persist(root.join(name))?;
    Ok(())
}

fn read(root: &Path, name: &str) -> Result<Value> {
    let path = root.join(name);
    ensure!(!path.is_symlink(), "Invalid worker file.");
    match fs::read(path) {
        Ok(data) => Ok(serde_json::from_slice(&data)?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(json!({})),
        Err(e) => Err(e.into()),
    }
}

// Pin the exact authorization decision across the fork. A different link
// installed during startup must never inherit the launching credential.
fn fingerprint(link: &hybrid::Link) -> Result<String> {
    Ok(blake3::hash(&serde_json::to_vec(link)?)
        .to_hex()
        .to_string())
}

fn start(root: &Path, interval: u32, activity: bool) -> Result<()> {
    let store = open(root)?;
    crate::working::resume(&store)?;
    let link = hybrid::load(&store)?.context("Use 'flow open REPO --hybrid' first.")?;
    link.api(&store)?;
    let _guard = lock(root)?.context("Replication is already running.")?;
    let id = uuid::Uuid::new_v4().to_string();
    write(root, REQUEST, &json!(id))?;
    let mut cmd = process::Command::new(env::current_exe()?);
    cmd.args(["replicate", "serve", &interval.to_string()]);
    if activity {
        cmd.arg("--activity");
    }
    cmd.current_dir(root)
        .env_clear()
        .env("FLOW_URL", crate::server())
        .env("FLOW_TOKEN", env::var("FLOW_TOKEN")?)
        .env("FLOW_WORKER_ID", &id)
        .env("FLOW_WORKER_LINK", fingerprint(&link)?)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    drop(_guard);
    let mut child = cmd.spawn()?;
    drop(store);
    let started = (|| -> Result<()> {
        for _ in 0..200 {
            if read(root, REPORT)?["run"] == id && running(root)? {
                return Ok(());
            }
            ensure!(
                child.try_wait()?.is_none(),
                "Could not start background replication."
            );
            thread::sleep(Duration::from_millis(25));
        }
        anyhow::bail!("Replication startup timed out.")
    })();
    if started.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    started
}

fn serve(root: &Path, interval: u32, activity: bool) -> Result<()> {
    #[cfg(target_os = "linux")]
    rustix::process::setsid()?;
    let id = env::var("FLOW_WORKER_ID")?;
    let _guard = lock(root)?.context("Duplicate replication worker.")?;
    let requested = || -> Result<bool> {
        Ok(env::current_dir()? == root
            && !root.join(".flow").is_symlink()
            && read(root, REQUEST)? == id)
    };
    ensure!(
        requested()? && (1..=60).contains(&interval),
        "Unexpected worker invocation."
    );
    let original = hybrid::load(&open(root)?)?.context("Missing hybrid link.")?;
    ensure!(
        fingerprint(&original)? == env::var("FLOW_WORKER_LINK")?,
        "Hybrid link changed during startup."
    );
    let mut state = json!({"run":id,"pid":process::id(),"interval":interval,"activity":activity});
    write(root, REPORT, &state)?;
    loop {
        if !requested()? {
            break;
        }
        let now = || {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
        };
        if let Ok(store) = Store::open(root) {
            if !hybrid::load(&store)?.is_some_and(|l| l.same_checkout(&original)) {
                break;
            }
        }
        state["error"] = Value::Null;
        state["overlaps"] = json!([]);
        state["truncated"] = json!(false);
        match hybrid::background(root, &original) {
            Ok(link) => {
                state["last_success"] = json!(now());
                state["local"] = json!(link.local);
                state["remote"] = json!(link.remote);
                if activity && requested()? {
                    match team::announce(root, Some(&original), vec![], (interval * 3).max(10)) {
                        Ok(row) => {
                            state["overlaps"] = json!(row.overlaps);
                            state["truncated"] = json!(row.truncated);
                        }
                        Err(_) => {
                            state["error"] =
                                json!("Checkpoint complete. Activity could not be announced.")
                        }
                    }
                }
            }
            // Never persist arbitrary HTTP error bodies or credential-bearing URLs.
            Err(e) => {
                state["error"] = json!(if e
                    .downcast_ref::<flow_client::ApiError>()
                    .is_some_and(|e| matches!(e.status, 401 | 403))
                {
                    "Access denied. Check the credential and restart replication."
                } else {
                    "Checkpoint failed. Retrying automatically. Run 'flow checkpoint' for details."
                })
            }
        }
        state["last_attempt"] = json!(now());
        if !requested()? {
            break;
        }
        write(root, REPORT, &state)?;
        for _ in 0..interval * 10 {
            thread::sleep(Duration::from_millis(100));
            if !requested()? {
                return Ok(());
            }
        }
    }
    Ok(())
}

pub fn command(cli: &Cli, action: &Action) -> Result<()> {
    let root = offline::find()?.context("Replication requires a hybrid checkout.")?;
    let root = &root;
    match *action {
        Action::Serve { interval, activity } => return serve(root, interval, activity),
        Action::Start { interval, activity } => start(root, interval, activity)?,
        Action::Stop if running(root)? => {
            write(root, REQUEST, &Value::Null)?;
            for _ in 0..100 {
                if !running(root)? {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
            ensure!(
                !running(root)?,
                "Stop requested. Waiting for the current checkpoint to finish."
            );
        }
        _ => {}
    }
    let mut data = read(root, REPORT)?;
    let active = running(root)?;
    ensure!(data.is_object(), "Invalid worker report.");
    data["running"] = json!(active);
    let mut message = if active {
        "Background replication running."
    } else {
        "Background replication stopped."
    }
    .to_owned();
    if let Some(err) = data["error"].as_str() {
        message.push_str(&format!(" Last attempt: {err}"))
    }
    if let Some(hints) = data["overlaps"].as_array().filter(|v| !v.is_empty()) {
        message.push_str(&format!(" {} overlaps. See 'flow activity'.", hints.len()));
    }
    cli.print(data, message)
}
