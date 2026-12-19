//! Team queries and opt-in, expiring activity announcements.
use crate::{
    hybrid::{self, Link},
    offline, Cli,
};
use anyhow::{ensure, Context, Result};
use flow_client::Repository;
use flow_core::{Activity, DelegateAgent, Heartbeat, Touch};
use flow_local::Store;
use std::{collections::BTreeSet, env, path::Path};

#[derive(clap::Subcommand)]
pub enum AgentAction {
    /// Grant a separate credential supplied through FLOW_AGENT_TOKEN.
    Add {
        name: String,
        #[arg(long,default_value="writer",value_parser=["reader","writer"])]
        role: String,
        /// Lifetime in seconds. Defaults to 24 hours.
        #[arg(long,value_parser=clap::value_parser!(u32).range(1..=2592000))]
        ttl: Option<u32>,
    },
    /// Invalidate an agent's access to this repository.
    Revoke { name: String },
}

fn repository(repo: Option<&str>) -> Result<Repository> {
    if let Some(name) = repo {
        return crate::connect(name);
    }
    if let Some(dir) = offline::find()? {
        let store = crate::replication::open(&dir)?;
        let link =
            hybrid::load(&store)?.context("Specify --repo REPO or use a hybrid checkout.")?;
        ensure!(
            link.url == crate::server(),
            "FLOW_URL differs from the linked server."
        );
        return crate::connect(&link.repo);
    }
    crate::connect(&crate::Local::find()?.state.repo)
}

pub fn agents(cli: &Cli, repo: Option<&str>, action: Option<&AgentAction>) -> Result<()> {
    let api = repository(repo)?;
    match action {
        Some(AgentAction::Add { name, role, ttl }) => {
            let token = env::var("FLOW_AGENT_TOKEN")
                .context("Set FLOW_AGENT_TOKEN to a new random credential for this agent.")?;
            let agent = api.delegate_agent(&DelegateAgent {
                name: name.clone(),
                role: role.clone(),
                token,
                ttl_seconds: *ttl,
            })?;
            cli.print(
                &agent,
                format!(
                    "Granted {name} {role} access for {} seconds.",
                    ttl.unwrap_or(86400)
                ),
            )
        }
        Some(AgentAction::Revoke { name }) => {
            cli.print(api.revoke_agent(name)?, format!("Revoked {name}."))
        }
        None => {
            let list = api.agents()?;
            let text = list
                .iter()
                .map(|a| {
                    format!(
                        "{}  {}  {}  {}  {}",
                        a.name,
                        a.owner.as_deref().unwrap_or("unassigned"),
                        a.role,
                        if a.active { "active" } else { "inactive" },
                        a.expires_at.map(|v| v.to_string()).unwrap_or_default()
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            cli.print(
                &list,
                format!("AGENT  OWNER  ROLE  ACCESS  EXPIRES (UNIX)\n{text}"),
            )
        }
    }
}

#[derive(clap::Args)]
pub struct ActivityArgs {
    /// List activity from outside a connected checkout.
    #[arg(long, conflicts_with_all=["announce","path","clear"])]
    repo: Option<String>,
    /// Share the task and changed paths from this hybrid checkout.
    #[arg(long, conflicts_with_all=["path","clear"])]
    announce: bool,
    /// Announce a particular path. Repeat for more paths.
    #[arg(long, conflicts_with = "clear")]
    path: Vec<String>,
    /// Inclusive lines of one file in the workspace base, e.g. 10-25.
    #[arg(long,requires="path",value_parser=lines)]
    lines: Option<[u32; 2]>,
    /// Withdraw this checkout's current announcement.
    #[arg(long)]
    clear: bool,
}

fn lines(s: &str) -> Result<[u32; 2]> {
    let (a, b) = s.split_once('-').context("Use START-END.")?;
    let range = [a.parse()?, b.parse()?];
    ensure!(
        range[0] != 0 && range[0] <= range[1],
        "Use a positive, increasing range."
    );
    Ok(range)
}

fn describe(a: &Activity) -> String {
    let mut text = format!(
        "{} ({})  {}  {}  {}",
        a.actor,
        a.owner.as_deref().unwrap_or("unassigned"),
        a.branch,
        a.workspace,
        a.task
    );
    for t in &a.paths {
        text.push_str(&format!("\n  {}", t.path));
        if let Some([start, end]) = t.lines {
            text.push_str(&format!(" lines {start}-{end}"))
        }
    }
    for o in &a.overlaps {
        text.push_str(&format!(
            "\n  Overlap on {} with {} in {} ({})",
            o.path, o.actor, o.workspace, o.other_path
        ));
    }
    if a.truncated {
        text.push_str("\n  More overlaps omitted.");
    }
    text
}

fn edited(store: &Store, link: &Link) -> Result<BTreeSet<String>> {
    let old = store
        .revision(&store.state.workspaces[&link.local_workspace].head)?
        .tree;
    let mut paths: BTreeSet<_> = offline::inspect(store, &old, false)?
        .into_iter()
        .map(|(p, _)| p)
        .collect();
    let paired = link.previous(store)?;
    paths.extend(
        crate::reconcile::changed(&paired, &old)
            .into_iter()
            .map(str::to_owned),
    );
    Ok(paths)
}

// Server I/O never holds the working tree lock. Auto-detection deliberately
// uses whole files because unsaved line numbers can drift from the server base.
pub fn announce(
    root: &Path,
    expected: Option<&Link>,
    explicit: Vec<Touch>,
    ttl: u32,
) -> Result<Activity> {
    let (api, link, mut names, integrated) = {
        let store = crate::replication::open(root)?;
        let link = hybrid::load(&store)?.context("Announce from a hybrid checkout.")?;
        ensure!(
            expected.is_none_or(|e| link.same_checkout(e)),
            "The hybrid link changed."
        );
        let api = link.api(&store)?;
        let names = if explicit.is_empty() {
            edited(&store, &link)?
        } else {
            BTreeSet::new()
        };
        let integrated = link.status(&store)?["state"] == "integrated";
        (api, link, names, integrated)
    };
    let paths = if explicit.is_empty() {
        if !integrated && link.base != link.remote {
            // The original fork may predate a sync or a successful submit.
            // Exclude upstream files already included in the shared branch.
            let target = crate::branch_head(&api, &link.branch)?;
            let base = crate::local::common_base(&api, &link.remote, &target)?
                .unwrap_or_else(|| link.base.clone());
            names.extend(
                api.diff(&base, &link.remote)?
                    .into_keys()
                    .filter(|p| crate::working::selected(p, &link.paths)),
            );
        }
        let mut bytes = 0;
        names
            .into_iter()
            .take(128)
            .take_while(|p| {
                bytes += p.len();
                bytes <= 8192
            })
            .map(|path| Touch { path, lines: None })
            .collect()
    } else {
        explicit
    };
    api.heartbeat(&Heartbeat {
        workspace: link.workspace,
        task: link.task,
        paths,
        ttl_seconds: Some(ttl),
    })
}

pub fn activity(cli: &Cli, args: &ActivityArgs) -> Result<()> {
    if args.announce || !args.path.is_empty() || args.clear {
        let root = offline::find()?.context("Use a hybrid checkout to announce activity.")?;
        if args.clear {
            let store = crate::replication::open(&root)?;
            let link = hybrid::load(&store)?.context("Use a hybrid checkout.")?;
            let api = link.api(&store)?;
            drop(store);
            return cli.print(api.clear_activity(&link.workspace)?, "Activity cleared.");
        }
        ensure!(
            args.lines.is_none() || args.path.len() == 1,
            "Use --lines with a single --path."
        );
        let paths = args
            .path
            .iter()
            .map(|path| Touch {
                path: path.clone(),
                lines: args.lines,
            })
            .collect();
        let row = announce(&root, None, paths, 30)?;
        return cli.print(&row, describe(&row));
    }
    let rows = repository(args.repo.as_deref())?.activity()?;
    let text = rows.iter().map(describe).collect::<Vec<_>>().join("\n");
    cli.print(&rows, format!("{} active workspaces\n{text}", rows.len()))
}
