//! Per-checkout inotify worker. The socket is ephemeral. Its state is never
//! backed up, reused across daemon lifetimes, or required to open a repository.
use super::{watch::Watch, Action};
use crate::{offline, Cli};
use anyhow::{bail, ensure, Context, Result};
use flow_local::Store;
use rustix::{
    event::{poll, PollFd, PollFlags, Timespec},
    fs::{fcntl_setfl, OFlags},
    net::{self, sockopt::socket_peercred, AddressFamily, SocketAddrUnix, SocketFlags, SocketType},
    process::geteuid,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    env, fs,
    io::{self, Read, Write},
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt},
        io::AsRawFd,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{self, Stdio},
    time::Duration,
};
use uuid::Uuid;

const DIRECTORY: &str = "monitor-v1";
const SOCKET: &str = "worker.sock";
const MAX_DIRTY: usize = 128;
const FRAME_LIMIT: usize = 1024 * 1024;
const TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Serialize, Deserialize)]
enum Request {
    Status,
    Stop,
    Begin {
        head: String,
    },
    Finish {
        token: Uuid,
        head: String,
        fast: bool,
        dirty: Vec<String>,
    },
}

#[derive(Serialize, Deserialize, Default)]
struct Status {
    running: bool,
    pid: Option<u32>,
    ready: bool,
    fast_scans: u64,
    full_scans: u64,
}

#[derive(Serialize, Deserialize)]
pub struct Ticket {
    token: Uuid,
    pub paths: Option<Vec<String>>,
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Status(Status),
    Scan(Ticket),
    Done,
}

// Length-bounded messages. A partial response cannot be interpreted as
// an empty change list, even if the daemon dies mid-reply.
fn send(out: &mut impl Write, data: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(data)?;
    ensure!(bytes.len() <= FRAME_LIMIT, "monitor response too large");
    out.write_all(&(bytes.len() as u32).to_le_bytes())?;
    out.write_all(&bytes)?;
    out.flush()?;
    Ok(())
}

fn receive<T: DeserializeOwned>(input: &mut impl Read) -> Result<T> {
    let mut size = [0; 4];
    input.read_exact(&mut size)?;
    let size = u32::from_le_bytes(size) as usize;
    ensure!(size <= FRAME_LIMIT, "invalid monitor frame");
    let mut bytes = vec![0; size];
    input.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn private_dir(root: &Path, create: bool) -> Result<Option<fs::File>> {
    let dir = root.join(".flow").join(DIRECTORY);
    if create {
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.into()),
        }
    }
    let file = match fs::File::options()
        .read(true)
        .custom_flags((OFlags::DIRECTORY | OFlags::NOFOLLOW).bits() as i32)
        .open(&dir)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("unsafe monitor directory"),
    };
    let m = file.metadata()?;
    ensure!(
        m.uid() == geteuid().as_raw() && m.mode() & 0o077 == 0,
        "monitor directory must be private and owned by this user"
    );
    Ok(Some(file))
}

// Pin the directory during lookup and stay below Linux's Unix socket path
// length even when a checkout is deeply nested.
fn pinned(dir: &fs::File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()))
}

fn socket_identity(path: &Path) -> Result<Option<(u64, u64)>> {
    match fs::symlink_metadata(path) {
        Ok(m) => {
            ensure!(
                m.file_type().is_socket() && m.uid() == geteuid().as_raw(),
                "unexpected file at monitor socket path"
            );
            Ok(Some((m.dev(), m.ino())))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn configure(socket: &UnixStream) -> Result<()> {
    ensure!(
        socket_peercred(socket)?.uid == geteuid(),
        "monitor belongs to another user"
    );
    socket.set_read_timeout(Some(TIMEOUT))?;
    socket.set_write_timeout(Some(TIMEOUT))?;
    Ok(())
}

fn request(root: &Path, message: Request) -> Result<Option<Reply>> {
    let Some(dir) = private_dir(root, false)? else {
        return Ok(None);
    };
    let path = pinned(&dir).join(SOCKET);
    if socket_identity(&path)?.is_none() {
        return Ok(None);
    }
    ensure!(
        fs::symlink_metadata(&path)?.nlink() == 1,
        "unexpected monitor socket link"
    );
    // Even a stopped daemon with a full accept queue cannot block saves.
    let fd = net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )?;
    match net::connect(&fd, &SocketAddrUnix::new(path)?) {
        Ok(()) => (),
        Err(rustix::io::Errno::CONNREFUSED | rustix::io::Errno::NOENT) => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    fcntl_setfl(&fd, OFlags::empty())?;
    let mut socket = UnixStream::from(fd);
    configure(&socket)?;
    // A copied checkout can have exactly the same history and a linked
    // socket. Bind every request to the working directory and metadata.
    send(
        &mut socket,
        &(identity(root)?, identity(&root.join(".flow"))?, message),
    )?;
    Ok(Some(receive(&mut socket)?))
}

pub fn begin(store: &Store) -> Option<Ticket> {
    if env::var_os("FLOW_NO_MONITOR").is_some() {
        return None;
    }
    let query = Request::Begin {
        head: store.head().into(),
    };
    let Reply::Scan(ticket) = request(&store.root, query).ok()?? else {
        return None;
    };
    if let Some(paths) = &ticket.paths {
        if paths.len() > MAX_DIRTY
            || !paths.windows(2).all(|pair| pair[0] < pair[1])
            || paths.iter().any(|p| flow_core::validate_path(p).is_err())
        {
            return None;
        }
    }
    Some(ticket)
}

impl Ticket {
    pub fn finish(self, store: &Store, fast: bool, dirty: Vec<String>) {
        // Missing acknowledgements leave the watcher without a baseline.
        // The client has already completed the real scan or durable save.
        if dirty.len() <= MAX_DIRTY {
            let _ = request(
                &store.root,
                Request::Finish {
                    token: self.token,
                    head: store.head().into(),
                    fast,
                    dirty,
                },
            );
        }
    }
}

#[derive(Default)]
struct State {
    head: Option<String>,
    pending: Option<Uuid>,
    dirty: BTreeSet<String>,
    fast: u64,
    full: u64,
}

impl State {
    fn invalidate(&mut self) {
        self.head = None;
        self.pending = None;
        self.dirty.clear();
    }

    fn append(&mut self, paths: BTreeSet<String>) {
        self.dirty.extend(paths);
        if self.dirty.len() > MAX_DIRTY {
            self.invalidate();
        }
    }

    // Begin consumes the old baseline. A failed command, stale response,
    // interrupted save or dead client consequently forces a full scan.
    fn begin(&mut self, head: String) -> Ticket {
        let paths = (self.head.take() == Some(head))
            .then(|| std::mem::take(&mut self.dirty).into_iter().collect());
        self.dirty.clear();
        let token = Uuid::new_v4();
        self.pending = Some(token);
        Ticket { token, paths }
    }

    fn finish(&mut self, token: Uuid, head: String, fast: bool, dirty: Vec<String>) {
        if self.pending != Some(token) {
            return;
        }
        self.pending = None;
        self.head = Some(head);
        // Include any events received *during* the scan. Never clear the
        // event queue on acknowledgement of a successful save.
        self.append(dirty.into_iter().collect());
        if fast {
            self.fast += 1;
        } else {
            self.full += 1;
        }
    }

    fn status(&self) -> Status {
        Status {
            running: true,
            pid: Some(process::id()),
            ready: self.head.is_some(),
            fast_scans: self.fast,
            full_scans: self.full,
        }
    }
}

struct Worker {
    watch: Option<Watch>,
    state: State,
}

impl Worker {
    fn drain(&mut self) {
        match self.watch.as_mut().and_then(|w| w.changes().ok().flatten()) {
            Some(paths) => self.state.append(paths),
            None => {
                self.watch = None;
                self.state.invalidate();
            }
        }
    }

    fn handle(&mut self, root: &Path, socket: &mut UnixStream) -> Result<bool> {
        configure(socket)?;
        let (checkout, meta, request): ((u64, u64), (u64, u64), Request) = receive(socket)?;
        ensure!(
            checkout == identity(root)? && meta == identity(&root.join(".flow"))?,
            "monitor does not belong to this checkout"
        );
        let reply = match request {
            Request::Status => Reply::Status(self.state.status()),
            Request::Stop => return Ok(true),
            Request::Begin { head } => {
                // Complete a kernel event barrier before handing out paths.
                // If topology changed, arm a fresh watcher BEFORE requesting
                // a full scan. Failure to arm leaves the CLI on full scans.
                self.drain();
                if self.watch.is_none() {
                    self.watch = Some(Watch::new(root)?);
                }
                Reply::Scan(self.state.begin(head))
            }
            Request::Finish {
                token,
                head,
                fast,
                dirty,
            } => {
                self.state.finish(token, head, fast, dirty);
                Reply::Done
            }
        };
        send(socket, &reply)?;
        Ok(false)
    }
}

fn identity(path: &Path) -> Result<(u64, u64)> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(meta.is_dir(), "monitor lost its checkout");
    Ok((meta.dev(), meta.ino()))
}

struct Endpoint {
    _dir: fs::File,
    _lock: fs::File,
    listener: UnixListener,
    path: PathBuf,
    inode: (u64, u64),
}

impl Endpoint {
    fn bind(root: &Path) -> Result<Self> {
        let dir = private_dir(root, true)?.context("missing monitor directory")?;
        let base = pinned(&dir);
        let lock = fs::File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
            .open(base.join("lock"))?;
        ensure!(lock.metadata()?.is_file(), "invalid monitor lock");
        lock.try_lock()
            .context("another monitor is already active")?;
        let path = base.join(SOCKET);
        // Holding the monitor lock distinguishes a left-over socket from
        // a live daemon. Never delete regular files or follow symlinks.
        if socket_identity(&path)?.is_some() {
            fs::remove_file(&path)?;
        }
        let listener = UnixListener::bind(&path)?;
        let inode = socket_identity(&path)?.context("monitor socket disappeared")?;
        Ok(Self {
            _dir: dir,
            _lock: lock,
            listener,
            path,
            inode,
        })
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        if socket_identity(&self.path).ok().flatten() == Some(self.inode) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

// The worker never opens Store or takes the repository lock. Its only
// mutable state is the current in-memory set of suspect paths.
fn serve(root: &Path) -> Result<()> {
    let init = || -> Result<_> {
        rustix::process::setsid()?;
        let meta = root.join(".flow");
        let original = (identity(root)?, identity(&meta)?);
        let endpoint = Endpoint::bind(root)?;
        let worker = Worker {
            watch: Some(Watch::new(root)?),
            state: State::default(),
        };
        Ok((meta, original, endpoint, worker))
    };
    let (meta, original, endpoint, mut worker) = match init() {
        Ok(value) => value,
        Err(e) => {
            send(&mut io::stdout(), &Some(format!("{e:#}")))?;
            return Err(e);
        }
    };
    send(&mut io::stdout(), &None::<String>)?;
    let socket_path = meta.join(DIRECTORY).join(SOCKET);
    loop {
        // Idle checks also retire a detached worker after checkout deletion.
        let timeout = Timespec {
            tv_sec: 2,
            tv_nsec: 0,
        };
        let mut fds = vec![PollFd::new(&endpoint.listener, PollFlags::IN)];
        if let Some(watch) = &worker.watch {
            fds.push(PollFd::from_borrowed_fd(watch.fd(), PollFlags::IN));
        }
        match poll(&mut fds, Some(&timeout)) {
            Err(rustix::io::Errno::INTR) => continue,
            result => {
                result?;
            }
        }
        if (identity(root)?, identity(&meta)?) != original
            || socket_identity(&socket_path)? != Some(endpoint.inode)
        {
            break;
        }
        let incoming = fds[0].revents().contains(PollFlags::IN);
        let changed = fds.get(1).is_some_and(|fd| !fd.revents().is_empty());
        if changed {
            worker.drain();
        }
        if incoming {
            let (mut socket, _) = endpoint.listener.accept()?;
            if worker.handle(root, &mut socket).unwrap_or(false) {
                // Once the caller sees the reply a new monitor can bind
                // immediately, without racing a stale socket or lock.
                drop(endpoint);
                return send(&mut socket, &Reply::Status(Status::default()));
            }
        }
    }
    Ok(())
}

fn status(root: &Path, action: Request) -> Result<Status> {
    match request(root, action)? {
        Some(Reply::Status(status)) => Ok(status),
        None => Ok(Status::default()),
        _ => bail!("unexpected monitor response"),
    }
}

fn start(root: &Path) -> Result<Status> {
    let store = Store::open(root)?;
    crate::working::resume(&store)?;
    let current = status(root, Request::Status)?;
    if current.running {
        return Ok(current);
    }
    let mut child = process::Command::new(env::current_exe()?)
        .args(["monitor", "serve"])
        .current_dir(root)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let result = (|| -> Result<Status> {
        let mut pipe = child.stdout.take().context("monitor startup pipe")?;
        let mut fds = [PollFd::new(&pipe, PollFlags::IN)];
        ensure!(
            poll(
                &mut fds,
                Some(&Timespec {
                    tv_sec: 60,
                    tv_nsec: 0
                })
            )? != 0,
            "monitor startup timed out"
        );
        if let Some(error) = receive::<Option<String>>(&mut pipe).context("starting monitor")? {
            bail!("{error}");
        }
        // All watches must exist before the first scan, including when a
        // checkout was already dirty at start. The parent holds the lock.
        offline::warm_monitor(&store)?;
        let current = status(root, Request::Status)?;
        ensure!(
            current.pid == Some(child.id()),
            "monitor exited during startup"
        );
        Ok(current)
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

pub fn command(cli: &Cli, root: &Path, action: &Action) -> Result<()> {
    let state = match action {
        Action::Serve => return serve(root),
        Action::Start => start(root)?,
        Action::Status => status(root, Request::Status)?,
        Action::Stop => status(root, Request::Stop)?,
    };
    let text = match state.pid {
        Some(pid) => format!(
            "Local monitor running (PID {pid}). {} monitored scans, {} full scans. {}",
            state.fast_scans,
            state.full_scans,
            if state.ready {
                "Watching for edits."
            } else {
                "A full scan is needed."
            }
        ),
        None => "Local monitor stopped. Flow will scan the working tree.".to_owned(),
    };
    cli.print(state, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_edits_survive_acks_and_replayed_tickets() {
        let mut state = State::default();
        let initial = state.begin("base".into());
        assert!(initial.paths.is_none());
        state.append(BTreeSet::from(["late".into()]));
        state.finish(initial.token, "base".into(), false, vec!["early".into()]);
        let next = state.begin("base".into());
        assert_eq!(next.paths.unwrap(), ["early", "late"]);
        state.append(BTreeSet::from(["overlap".into()]));
        state.finish(initial.token, "stale".into(), true, vec![]);
        state.finish(next.token, "saved".into(), true, vec![]);
        assert_eq!(state.begin("saved".into()).paths.unwrap(), ["overlap"]);
        assert_eq!((state.fast, state.full), (1, 1));
    }

    #[test]
    fn missed_replies_overflow_and_head_changes_force_rescan() {
        let mut state = State::default();
        let first = state.begin("base".into());
        state.finish(first.token, "base".into(), false, vec![]);
        let lost = state.begin("base".into());
        assert_eq!(lost.paths.unwrap().len(), 0);
        let retry = state.begin("base".into());
        assert!(retry.paths.is_none());
        state.finish(lost.token, "wrong".into(), true, vec![]);
        assert!(!state.status().ready);
        state.finish(retry.token, "base".into(), false, vec![]);
        let switched = state.begin("different".into());
        assert!(switched.paths.is_none());
        state.append((0..=MAX_DIRTY).map(|n| n.to_string()).collect());
        state.finish(switched.token, "different".into(), false, vec![]);
        assert!(!state.status().ready);
        assert!(state.begin("different".into()).paths.is_none());
    }
}
