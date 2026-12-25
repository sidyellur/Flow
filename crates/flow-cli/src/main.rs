//! Human and machine interfaces share the same authenticated client and state.
mod bridge;
mod hybrid;
mod local;
mod monitor;
mod monitored;
mod offline;
mod reconcile;
mod replication;
mod safety;
mod shared;
mod team;
mod transfer;
mod tree;
mod working;

use std::{
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use clap::{Parser, Subcommand};
use flow_client::{ApiError, Repository};
use flow_core::*;
use local::Local;
use serde_json::json;
use uuid::Uuid;

#[derive(Parser)]
#[command(
    name = "flow",
    version,
    about = "Version control for people and agents",
    after_help = "Run 'flow init' to work offline here. Server mode uses FLOW_TOKEN and optionally FLOW_URL."
)]
struct Cli {
    /// Emit JSON to stdout on success, or to stderr on failure.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Initialize this directory offline. With REPO, create a server project.
    Init {
        repo: Option<String>,
        dir: Option<PathBuf>,
    },
    /// Import Git branch history from a local path or public HTTPS URL.
    Import {
        source: String,
        dir: Option<PathBuf>,
    },
    /// Write saved local history to a new, independent Git repository.
    Export {
        #[arg(long, value_name = "DEST")]
        git: PathBuf,
    },
    /// Manage optional Linux file monitoring in a local checkout.
    Monitor {
        #[command(subcommand)]
        action: monitor::Action,
    },
    /// Check local history, object integrity and workspace references.
    Doctor,
    /// Verify and compact local history without changing working files or branch tips.
    Pack,
    /// Save a verified archive of local history outside the working copy.
    Backup { destination: PathBuf },
    /// Reopen a trusted local backup in a new directory.
    Recover {
        archive: PathBuf,
        destination: PathBuf,
    },
    /// List recent local operations, including workspace removals.
    Timeline {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Link this local workspace to a named server repository.
    Connect {
        repo: String,
        #[arg(long, default_value = "main")]
        branch: String,
        /// Create the remote repository first (requires server administrator).
        #[arg(long)]
        create: bool,
        #[command(flatten)]
        link: HybridOptions,
    },
    /// Remove the local server link. Leaves both repositories intact.
    Disconnect,
    /// Open an existing project. The directory defaults to ./REPO.
    Open {
        repo: String,
        dir: Option<PathBuf>,
        #[arg(long, default_value = "main")]
        branch: String,
        /// Repeat for individual files or directories.
        #[arg(long)]
        sparse: Vec<String>,
        #[command(flatten)]
        link: HybridOptions,
        /// Recover a checkpoint from an existing server workspace.
        #[arg(long, requires_all = ["workspace", "hybrid"])]
        resume: bool,
    },
    /// Replicate saved work to the server workspace without submitting it.
    Checkpoint,
    /// Run or inspect optional background checkpoints.
    Replicate {
        #[command(subcommand)]
        action: replication::Action,
    },
    /// List delegated agents, grant credentials or revoke access.
    Agents {
        #[arg(long, global = true)]
        repo: Option<String>,
        #[command(subcommand)]
        action: Option<team::AgentAction>,
    },
    /// List live tasks and advisory overlaps, or announce planned edits.
    Activity(team::ActivityArgs),
    /// Begin a task in a new workspace. Use --branch for a fresh branch tip.
    Start {
        task: String,
        #[arg(long)]
        branch: Option<String>,
    },
    /// See local edits, saved work, target progress and known conflicts.
    Status {
        /// Read file contents even when timestamps and monitor events imply no change.
        #[arg(long)]
        verify: bool,
    },
    /// Save all local edits as an immutable workspace revision.
    Save {
        message: String,
        /// Also checkpoint this save to a linked hybrid workspace.
        #[arg(long)]
        replicate: bool,
        /// Read file contents even when timestamps and monitor events imply no change.
        #[arg(long)]
        verify: bool,
    },
    /// Integrate saved work into its target, subject to checks and review.
    Submit {
        /// Publish this saved snapshot to the connected server.
        #[arg(long, conflicts_with_all=["key","target","expected_target"])]
        server: bool,
        #[arg(long)]
        target: Option<String>,
        /// Use a caller-supplied retry key for this submission.
        #[arg(long)]
        key: Option<String>,
        /// Fail if the target has moved from this revision.
        #[arg(long)]
        expected_target: Option<String>,
    },
    /// Inspect local edits relative to the last saved revision.
    Diff {
        /// Read file contents even when timestamps and monitor events imply no change.
        #[arg(long)]
        verify: bool,
    },
    /// Show history of the current workspace.
    History {
        #[arg(long, default_value_t = 100)]
        limit: usize,
        #[arg(long)]
        path: Option<String>,
    },
    /// Inspect a saved change or write the exact bytes of one historical file.
    Show {
        revision: String,
        path: Option<String>,
    },
    /// Merge the latest target into this workspace.
    Sync {
        /// Pull the connected server branch into this local workspace.
        #[arg(long)]
        server: bool,
    },
    /// Display conflicts from the last failed integration or sync.
    Conflicts {
        /// Inspect one competing file. Omit to list all conflicts.
        #[arg(long, requires = "side")]
        path: Option<String>,
        /// Write the exact bytes from the requested side to stdout.
        #[arg(long, requires="path",value_parser=["ours", "theirs", "base"])]
        side: Option<String>,
    },
    /// Save a compensating change reverting this workspace head to its first parent.
    Undo,
    /// Load an earlier revision into clean working files as unsaved edits.
    Restore { revision: String },
    /// Switch to another saved workspace.
    Switch { name: String },
    /// List workspaces.
    Workspaces,
    /// Create, list, or remove workspaces.
    Workspace {
        #[command(subcommand)]
        action: WorkspaceCommand,
    },
    /// List branches or create a named branch at the current saved revision.
    Branch { name: Option<String> },
    /// Merge a branch or revision into this workspace, then inspect and submit.
    Merge { source: String },
    /// List open review requests and whether their targets have moved.
    Reviews,
    /// Approve an exact pending integration as administrator.
    Approve { candidate: String },
}

#[derive(clap::Args)]
struct HybridOptions {
    /// Keep history locally and checkpoint to an isolated server workspace.
    #[arg(long)]
    hybrid: bool,
    /// Server workspace name. Defaults to a unique name.
    #[arg(long, requires = "hybrid")]
    workspace: Option<String>,
    /// Short task description for optional activity announcements.
    #[arg(long, requires = "hybrid")]
    task: Option<String>,
}

impl HybridOptions {
    fn config<'a>(
        &'a self,
        repo: &'a str,
        branch: &'a str,
        paths: &'a [String],
        resume: bool,
        name: &'a str,
    ) -> Result<hybrid::Config<'a>> {
        let workspace = self.workspace.as_deref().unwrap_or(name);
        let task = self.task.as_deref().unwrap_or(workspace);
        ensure!(
            !task.trim().is_empty() && task.len() <= 256 && !task.contains(char::is_control),
            "Supply a one-line task of 1 to 256 bytes."
        );
        Ok(hybrid::Config {
            repo,
            branch,
            paths,
            workspace,
            task,
            resume,
            task_provided: self.task.is_some(),
        })
    }
}
fn unique_workspace() -> String {
    format!("agent-{}", Uuid::new_v4().simple())
}

#[derive(Subcommand)]
enum WorkspaceCommand {
    /// Recover a removed local workspace without changing files.
    Recover {
        name: String,
    },
    Create {
        name: String,
        #[arg(long)]
        branch: Option<String>,
    },
    List,
    Remove {
        name: String,
    },
}

// Imported metadata, server messages and subprocess errors can all include
// terminal controls. Preserve layout in human output and leave JSON intact.
fn terminal_text(value: impl std::fmt::Display) -> String {
    value
        .to_string()
        .replace(|c: char| c.is_control() && !matches!(c, '\n' | '\t'), "�")
}

fn diagnostic(message: impl std::fmt::Display) {
    // Losing the error stream should not turn a failure into a panic.
    let _ = writeln!(io::stderr(), "{message}");
}

// Only suppress broken pipes from writing stdout. A failed network request
// or a closed pipe to a Git subprocess must still fail the command.
fn write_stdout(emit: impl FnOnce(&mut dyn Write) -> io::Result<()>) -> Result<()> {
    let mut sink = io::BufWriter::new(io::stdout().lock());
    match emit(&mut sink).and_then(|()| sink.flush()) {
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => Ok(result?),
    }
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) if err.use_stderr() && env::args_os().any(|a| a == "--json") => {
            diagnostic(
                json!({"code":"usage","message":err.to_string(),"retryable":false,"conflicts":[]}),
            );
            return ExitCode::from(2);
        }
        Err(err) => err.exit(),
    };
    if let Err(err) = cli.run() {
        let api = err.downcast_ref::<ApiError>();
        if cli.json {
            let detail = api.map(|a| json!(a.detail)).unwrap_or_else(|| json!({
                "code":"local_error","message":format!("{err:#}"),"retryable":false,"conflicts":[]
            }));
            diagnostic(detail);
        } else {
            diagnostic(terminal_text(format_args!("flow: {err:#}")));
            if let Some(api) = api {
                if !api.detail.conflicts.is_empty() {
                    diagnostic("Run 'flow conflicts' to inspect the saved versions.");
                } else if api.detail.code == "stale_head" {
                    diagnostic("Run 'flow status' and reconcile with the latest revision.");
                } else if api.detail.retryable {
                    diagnostic("Retry the same request.");
                }
            }
        }
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn slug(task: &str) -> Result<String> {
    let name = task
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase();
    validate_name(&name).map_err(anyhow::Error::msg)?;
    Ok(name)
}

// A new checkout may have several missing parents. Probe the nearest
// existing directory before mkdir, reserving a workspace or sending data.
fn check_new_checkout_parent(dir: &Path) -> Result<()> {
    if dir.try_exists()? {
        return Ok(());
    }
    for path in dir.ancestors().skip(1) {
        let path = if path.as_os_str().is_empty() {
            Path::new(".")
        } else {
            path
        };
        if path.try_exists()? {
            return flow_local::require_case_sensitive(path);
        }
    }
    bail!("No accessible checkout parent for {}", dir.display())
}

fn branch_head(api: &Repository, branch: &str) -> Result<String> {
    api.branches()?
        .into_iter()
        .find(|b| b.name == branch)
        .map(|b| b.head)
        .ok_or_else(|| anyhow!("unknown branch {branch}. Run 'flow branch' to list branches."))
}

fn server() -> String {
    env::var("FLOW_URL").unwrap_or_else(|_| "http://127.0.0.1:3000".into())
}

fn connect(repo: &str) -> Result<Repository> {
    validate_name(repo).map_err(anyhow::Error::msg)?;
    Repository::new(
        &server(),
        &env::var("FLOW_TOKEN").context("set FLOW_TOKEN before running Flow")?,
        repo,
    )
}

// Stream the byte array directly. Converting large files to a JSON value
// first would allocate a separate object for every single byte.
#[derive(serde::Serialize)]
struct FileOutput<'a> {
    path: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    revision: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hash: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    side: Option<&'a str>,
    bytes: &'a [u8],
}

impl Cli {
    fn print(&self, data: impl serde::Serialize, human: impl std::fmt::Display) -> Result<()> {
        write_stdout(|sink| {
            if self.json {
                serde_json::to_writer(&mut *sink, &data)?;
                writeln!(sink)
            } else {
                writeln!(sink, "{}", terminal_text(human))
            }
        })
    }

    fn opened(
        &self,
        dir: &std::path::Path,
        repo: &str,
        branch: &str,
        paths: &[String],
        create: bool,
    ) -> Result<()> {
        validate_name(repo).map_err(anyhow::Error::msg)?;
        for path in paths {
            validate_path(path).map_err(anyhow::Error::msg)?;
        }
        ensure!(
            !dir.is_symlink(),
            "Choose a checkout directory that is not a symlink."
        );
        check_new_checkout_parent(dir)?;
        fs::create_dir_all(dir)?;
        ensure!(
            fs::read_dir(dir)?.next().is_none(),
            "{} isn't empty. Choose a new directory.",
            dir.display()
        );
        // Confirm the actual new directory as well. Case folding can be per-directory.
        flow_local::require_case_sensitive(dir)?;
        let api = connect(repo)?;
        if create {
            api.init()?;
        }
        let workspace = api.create_workspace(&CreateWorkspace {
            name: format!("open-{}", Uuid::new_v4().simple()),
            branch: branch.into(),
            at: None,
            paths: paths.into(),
        })?;
        let local = Local::init(dir, repo, &api, &workspace)?;
        self.print(
            &workspace,
            format!(
                "Opened {repo} in {}\nWorkspace {} on {branch} at {}",
                local.root.display(),
                workspace.name,
                workspace.head
            ),
        )
    }

    fn run(&self) -> Result<()> {
        use Command::*;
        match &self.command {
            Agents { repo, action } => return team::agents(self, repo.as_deref(), action.as_ref()),
            Activity(args) => return team::activity(self, args),
            Replicate { action } => return replication::command(self, action),
            Monitor { action } => {
                let root =
                    offline::find()?.context("File monitoring requires a local Flow checkout.")?;
                return monitor::command(self, &root, action);
            }
            Recover {
                archive,
                destination,
            } => {
                let report = safety::recover(archive, destination)?;
                return self.print(
                    &report,
                    format!(
                        "Recovered {} revisions in {}.",
                        report.revisions,
                        destination.display()
                    ),
                );
            }
            Import { source, dir } => {
                let dest = match dir {
                    Some(dir) => dir.clone(),
                    None => {
                        let name = std::path::Path::new(source)
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("project");
                        PathBuf::from(format!(
                            "{}-flow",
                            name.strip_suffix(".git").unwrap_or(name)
                        ))
                    }
                };
                let result = bridge::import(source, &dest)?;
                if env::var_os("FLOW_BACKUP_DIR").is_some() {
                    let repo = flow_local::Store::open(&dest);
                    offline::auto_backup(self, repo.as_ref().map_err(|e| anyhow!("{e:#}")));
                }
                return self.print(&result,format!("Imported {} Git commits into {}. Run 'flow history' there to inspect them.",result["commits"],dest.display()));
            }
            Init { repo: None, .. } => return offline::init(self),
            Init {
                repo: Some(repo),
                dir,
            } => {
                return self.opened(
                    &dir.clone().unwrap_or_else(|| repo.into()),
                    repo,
                    "main",
                    &[],
                    true,
                )
            }
            Open {
                repo,
                dir,
                branch,
                sparse,
                link,
                resume,
            } => {
                if link.hybrid {
                    return hybrid::open(
                        self,
                        &dir.clone().unwrap_or_else(|| repo.into()),
                        link.config(repo, branch, sparse, *resume, &unique_workspace())?,
                    );
                }
                return self.opened(
                    &dir.clone().unwrap_or_else(|| repo.into()),
                    repo,
                    branch,
                    sparse,
                    false,
                );
            }
            _ => {}
        }

        if let Some(root) = offline::find()? {
            return offline::run(self, replication::open(&root)?);
        }
        let mut local = Local::find()?;
        let api = connect(&local.state.repo)?;
        let ws = local.state.workspace.clone();
        let target_head = || branch_head(&api, &ws.branch);
        let create = |name: String, branch: &Option<String>| -> Result<flow_core::Workspace> {
            api.create_workspace(&CreateWorkspace {
                name,
                branch: branch.as_ref().unwrap_or(&ws.branch).clone(),
                at: branch.is_none().then(|| ws.head.clone()),
                paths: ws.paths.clone(),
            })
        };

        match &self.command {
            Init { .. } | Open { .. } | Import { .. } | Recover { .. } | Monitor { .. } | Agents { .. } | Activity(_) | Replicate {..} => unreachable!(),
            Sync {server:true} | Submit {server:true,..} => bail!("Already using a server checkout. Omit --server."),
            Checkpoint | Save { replicate:true, .. } => bail!("This command requires a hybrid checkout."),
            Connect {..} | Disconnect => bail!("Connections are managed from local repositories. This checkout already uses a server."),
            Export { .. } | Backup { .. } | Doctor | Pack | Timeline { .. }
            | Workspace {action:WorkspaceCommand::Recover { .. }} =>
                bail!("This command requires a local Flow repository. For shared server backups use scripts/backup.sh."),
            Start { task, branch } => {
                local.clean()?;
                let name = slug(task)?;
                let new = if branch.is_some() {
                    create(name, branch)?
                } else {
                    // Keep unsubmitted commits. Once integrated, prefer the latest
                    // target so each new task starts from the combined result.
                    let target = target_head()?;
                    let integrated =
                        local::common_base(&api, &ws.head, &target)?.as_ref() == Some(&ws.head);
                    api.create_workspace(&CreateWorkspace {
                        name,
                        branch: ws.branch.clone(),
                        at: Some(if integrated { target } else { ws.head.clone() }),
                        paths: ws.paths.clone(),
                    })?
                };
                local.switch(&api, &new)?;
                self.print(
                    &new,
                    format!(
                        "Started {} at {} targeting {}",
                        new.name, new.head, new.branch
                    ),
                )
            }
            Status { .. } => local.status(self, &api, target_head()?),
            Save { message, .. } => {
                let revision = local.save(&api, message)?;
                self.print(
                    &revision,
                    format!(
                        "Saved {} to {}. Run 'flow submit' to integrate.",
                        revision.id, ws.name
                    ),
                )
            }
            Submit {
                server: _,
                target,
                key,
                expected_target,
            } => {
                local.clean()?;
                let target = target.as_ref().unwrap_or(&ws.branch).clone();
                let mut input = flow_core::Submit {
                    workspace: ws.name,
                    expected_head: ws.head.clone(),
                    target,
                    expected_target: expected_target.clone(),
                    key: String::new(),
                };
                input.key = match key {
                    Some(key) => key.clone(),
                    None => local::retry_key("submit", &(&local.state.activation, &input))?,
                };
                let outcome = local.record(api.submit(&input))?;
                local.state.last_target = Some(input.target);
                local.state.outcome = Some(outcome.clone());
                local.persist()?;
                self.outcome(&outcome, &ws.head)
            }
            Reviews => {
                let reviews = api.reviews()?;
                let mut lines = Vec::new();
                for review in &reviews {
                    let status = if review.stale { "stale" } else { "pending" };
                    lines.push(format!(
                        "{}  {}  {} -> {} (expected {})",
                        review.candidate, status, review.requester, review.target, review.expected
                    ));
                }
                if reviews.is_empty() {
                    lines.push("No open reviews.".to_owned());
                } else if reviews.iter().any(|r| r.stale) {
                    lines.push("Stale proposals require a fresh submission. Run 'flow submit --key NEW_UNIQUE_KEY' in the original workspace.".to_owned());
                }
                self.print(reviews, lines.join("\n"))
            }
            Approve { candidate } => {
                let outcome = api.approve(&flow_core::Approve {
                    candidate: candidate.clone(),
                })?;
                if local
                    .state
                    .outcome
                    .as_ref()
                    .is_some_and(|p| p.candidate == *candidate)
                {
                    local.state.outcome = Some(outcome.clone());
                    local.persist()?;
                }
                self.outcome(&outcome, &ws.head)
            }
            Diff { .. } => local.diff(self, &api),
            History { limit, path } => {
                let history = api.history(&ws.head, *limit, path.as_deref())?;
                let lines = history
                    .iter()
                    .map(|c| format!("{}  {}  {}  {}", c.id, c.timestamp, c.author, c.message))
                    .collect::<Vec<_>>();
                self.print(history, lines.join("\n"))
            }
            Show {
                revision,
                path: Some(path),
            } => {
                let content = api.file(revision, path)?;
                if self.json {
                    self.print(
                        FileOutput {
                            path,
                            revision: Some(revision),
                            hash: None,
                            side: None,
                            bytes: &content,
                        },
                        "",
                    )
                } else {
                    write_stdout(|out| out.write_all(&content))
                }
            }
            Show {
                revision,
                path: None,
            } => {
                let details = api.show(revision)?;
                let human = format!(
                    "{} by {}\n{}\n{}",
                    details.commit.id,
                    details.commit.author,
                    details.commit.message,
                    serde_json::to_string_pretty(&details.changes)?
                );
                self.print(details, human)
            }
            Sync {..} | Merge { .. } => {
                local.clean()?;
                let source = match &self.command {
                    Merge { source } if Uuid::parse_str(source).is_ok() => source.clone(),
                    Merge { source } => branch_head(&api, source)?,
                    _ => target_head()?,
                };
                let new = local.sync(&api, source)?;
                self.print(&new, format!("{} is now at {}", new.name, new.head))
            }
            Restore { revision } => {
                local.restore(&api, revision)?;
                self.print(
                    json!({"restored":revision}),
                    format!("Restored {revision} locally. Inspect with 'flow diff' before saving."),
                )
            }
            Undo => {
                local.clean()?;
                ensure!(
                    ws.paths.is_empty(),
                    "undo requires a complete checkout. Open this branch without --sparse."
                );
                let details = api.show(&ws.head)?;
                let parent = details
                    .commit
                    .parents
                    .first()
                    .context("no earlier revision to restore")?;
                local.restore(&api, parent)?;
                let revision = local.save(&api, &format!("Undo {}", ws.head))?;
                self.print(
                    &revision,
                    format!(
                        "Saved compensating revision {}. Run 'flow submit' to integrate.",
                        revision.id
                    ),
                )
            }
            Conflicts {
                path: Some(path),
                side: Some(side),
            } => {
                let conflict = local
                    .state
                    .conflicts
                    .iter()
                    .find(|c| &c.path == path)
                    .context("path not in the last known conflict list. Run 'flow conflicts'.")?;
                let hash = match side.as_str() {
                    "ours" => &conflict.ours,
                    "theirs" => &conflict.theirs,
                    _ => &conflict.base,
                }
                .as_ref()
                .context("this file is absent on the chosen side")?;
                let content = api.blob(hash)?;
                ensure!(
                    tree::digest(&content) == *hash,
                    "server returned different contents for {path}"
                );
                if self.json {
                    self.print(
                        FileOutput {
                            path,
                            revision: None,
                            hash: Some(hash),
                            side: Some(side),
                            bytes: &content,
                        },
                        "",
                    )
                } else {
                    write_stdout(|out| out.write_all(&content))
                }
            }
            Conflicts { .. } => {
                let list = &local.state.conflicts;
                let info = if list.is_empty() {
                    "No recorded conflicts.".to_string()
                } else {
                    format!("Last known conflicts:\n{}\nInspect versions with 'flow conflicts --path PATH --side ours' or '--side theirs'.\nRun 'flow start NAME --branch {}' for a fresh workspace, then reapply your edits from {}.",
                        serde_json::to_string_pretty(list)?,ws.branch,ws.head)
                };
                self.print(list, info)
            }
            Switch { name } => {
                local.clean()?;
                let new = api.workspace(name)?;
                local.switch(&api, &new)?;
                self.print(&new, format!("Switched to {name} at {}", new.head))
            }
            Workspace {
                action: WorkspaceCommand::Create { name, branch },
            } => {
                let new = create(name.clone(), branch)?;
                self.print(
                    &new,
                    format!("Created {name}. Run 'flow switch {name}' to use it."),
                )
            }
            Workspace {
                action: WorkspaceCommand::Remove { name },
            } => {
                ensure!(
                    name != &ws.name,
                    "cannot remove the active workspace. Switch away first."
                );
                let old = api.workspace(name)?;
                let removed = api.remove_workspace(name, &old.head)?;
                self.print(
                    removed,
                    format!("Removed workspace {name}. Revisions remain accessible by ID."),
                )
            }
            Workspaces
            | Workspace {
                action: WorkspaceCommand::List,
            } => {
                let all = api.workspaces()?;
                let lines = all
                    .iter()
                    .map(|w| {
                        format!(
                            "{} {}  {}  {}  {}",
                            if w.name == ws.name { "*" } else { " " },
                            w.name,
                            w.branch,
                            w.head,
                            w.owner
                        )
                    })
                    .collect::<Vec<_>>();
                self.print(all, lines.join("\n"))
            }
            Branch { name: Some(name) } => {
                let branch = api.create_branch(&CreateBranch {
                    name: name.clone(),
                    at: ws.head,
                })?;
                self.print(
                    &branch,
                    format!(
                      "Created {name} at {}. Use 'flow start TASK --branch {name}' to work on it.",
                      branch.head
                   ),
                )
            }
            Branch { name: None } => {
                let all = api.branches()?;
                let lines = all
                    .iter()
                    .map(|b| {
                        format!(
                            "{} {}  {}",
                            if b.name == ws.branch { "*" } else { " " },
                            b.name,
                            b.head
                        )
                    })
                    .collect::<Vec<_>>();
                self.print(all, lines.join("\n"))
            }
        }
    }

    fn outcome(&self, outcome: &Outcome, current: &str) -> Result<()> {
        let human = if outcome.status == "integrated" && outcome.head == current {
            format!("Integrated at {}.", outcome.head)
        } else if outcome.status == "integrated" {
            format!(
                "Integrated at {}. Run 'flow sync' to bring in changes from other workspaces.",
                outcome.head
            )
        } else {
            format!(
                "Waiting for review of {}. An administrator can run 'flow approve {}'.\nCheck 'flow reviews' for stale proposals before retrying.",
                outcome.candidate, outcome.candidate
            )
        };
        self.print(outcome, human)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_tree_is_consistent() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
        assert!(Cli::try_parse_from(["flow", "conflicts", "--side", "base"]).is_err());
        assert!(
            Cli::try_parse_from([
                "flow",
                "conflicts",
                "--path",
                "f",
                "--side",
                "ours",
                "--json"
            ])
            .unwrap()
            .json
        );
    }

    #[test]
    fn task_titles_form_portable_workspace_names() {
        assert_eq!(
            slug("Fix  duplicate refunds!").unwrap(),
            "fix-duplicate-refunds"
        );
        assert!(slug("..").is_err());
    }

    #[test]
    fn repeating_the_same_request_reuses_its_key() {
        let mut input = Save {
            checkpoint: None,
            workspace: "a".into(),
            expected_head: "v1".into(),
            message: "demo".into(),
            changes: Patch::from([("a".into(), None)]),
            key: String::new(),
        };
        let key = local::retry_key("save", &input).unwrap();
        assert_eq!(key, local::retry_key("save", &input).unwrap());
        input.expected_head = "v2".into();
        assert_ne!(key, local::retry_key("save", &input).unwrap());
    }
}
