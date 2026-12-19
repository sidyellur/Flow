//! One inotify queue covers the directory tree, regular-file inodes and a
//! private fence. Install it before reading the baseline. Any loss of coverage
//! invalidates this instance, requiring a fresh watch set and a full scan.
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs::{self, File},
    mem::MaybeUninit,
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
};

use anyhow::{ensure, Context, Result};
use flow_core::validate_path;
use rustix::{
    fd::{AsFd, BorrowedFd, OwnedFd},
    fs::inotify::{self, CreateFlags, ReadFlags as R, WatchFlags as W},
    io::Errno,
};

enum Target {
    Directory(String),
    // Watching the inode also sees writes via aliases outside the project.
    Files(BTreeSet<String>),
    // Explicit removal queues IGNORED after any already-pending events.
    Retired,
}

#[derive(Default)]
struct Delta {
    dirty: BTreeSet<String>,
    rebind: BTreeSet<String>,
    // Expand a large hardlink family at most once per kind of change.
    touched: HashSet<i32>,
    moved: HashSet<i32>,
}

pub(super) struct Watch {
    root: PathBuf,
    dev: u64,
    fd: OwnedFd,
    marker: File,
    fence: i32,
    targets: HashMap<i32, Target>,
    files: HashMap<String, i32>,
    valid: bool,
}

fn excluded(parent: &str, name: &str) -> bool {
    (parent.is_empty() && name == ".flow") || name.eq_ignore_ascii_case(".git")
}

fn relative(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    }
}

impl Watch {
    pub(super) fn new(root: &Path) -> Result<Self> {
        let info = fs::symlink_metadata(root)?;
        ensure!(info.is_dir(), "monitor root must be a real directory");
        // Remote writes need not generate local inotify events. Linux
        // magic numbers for NFS, SMB/CIFS, SMB2, 9P, Ceph, AFS and Coda.
        let kind = rustix::fs::statfs(root)?.f_type as u32;
        ensure!(
            !matches!(
                kind,
                0x6969
                    | 0x517b
                    | 0xff534d42
                    | 0xfe534d42
                    | 0x01021997
                    | 0x00c36400
                    | 0x5346414f
                    | 0x73757245
            ),
            "monitor requires a local filesystem"
        );
        let meta = root.join(".flow");
        ensure!(
            fs::symlink_metadata(&meta)?.is_dir(),
            "invalid .flow directory"
        );
        let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
        // Unlink immediately after attaching the watch. Only this process
        // holds the descriptor. Markers never enter the user's working tree.
        let marker = tempfile::NamedTempFile::new_in(meta)?;
        let fence = inotify::add_watch(&fd, marker.path(), W::MODIFY | W::DONT_FOLLOW)?;
        let mut watch = Self {
            root: root.into(),
            dev: info.dev(),
            fd,
            marker: marker.into_file(),
            fence,
            targets: HashMap::new(),
            files: HashMap::new(),
            valid: true,
        };
        watch.register(root, String::new(), &info)?;
        Ok(watch)
    }

    pub(super) fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    fn register(&mut self, path: &Path, name: String, info: &fs::Metadata) -> Result<()> {
        ensure!(info.dev() == self.dev, "nested mount at {name}");
        if info.is_symlink() {
            // A link's text can change only via replacement of its dirent.
            return Ok(());
        }
        let flags =
            W::MODIFY | W::CLOSE_WRITE | W::ATTRIB | W::DELETE_SELF | W::MOVE_SELF | W::DONT_FOLLOW;
        if info.is_dir() {
            // Add the parent before listing so that additions made while
            // registering children also enter the queue.
            let wd = inotify::add_watch(
                &self.fd,
                path,
                flags
                    | W::ONLYDIR
                    | W::EXCL_UNLINK
                    | W::CREATE
                    | W::DELETE
                    | W::MOVE
                    | W::MASK_CREATE,
            )
            .with_context(|| format!("cannot monitor directory {}", path.display()))?;
            ensure!(
                self.targets
                    .insert(wd, Target::Directory(name.clone()))
                    .is_none(),
                "duplicate directory watch"
            );
            for child in fs::read_dir(path)? {
                let child = child?;
                let entry = child.file_name();
                let part = entry.to_str().context("non-UTF-8 path in monitored tree")?;
                if excluded(&name, part) {
                    continue;
                }
                let next = relative(&name, part);
                validate_path(&next).map_err(anyhow::Error::msg)?;
                self.register(&child.path(), next, &child.metadata()?)?;
            }
        } else {
            ensure!(info.is_file(), "unsupported file type at {name}");
            let wd = inotify::add_watch(&self.fd, path, flags | W::MASK_ADD)
                .with_context(|| format!("cannot monitor {name}"))?;
            let Target::Files(aliases) = self
                .targets
                .entry(wd)
                .or_insert_with(|| Target::Files(BTreeSet::new()))
            else {
                anyhow::bail!("ambiguous inode watch at {name}");
            };
            ensure!(
                aliases.insert(name.clone()) && self.files.insert(name, wd).is_none(),
                "duplicate path during watch installation"
            );
        }
        Ok(())
    }

    /// A bounded prefix of the queue ending at or beyond our marker. An
    /// event read after the marker in the same buffer must not be discarded.
    /// None and errors both permanently invalidate this watch set.
    pub(super) fn changes(&mut self) -> Result<Option<BTreeSet<String>>> {
        if !self.valid {
            return Ok(None);
        }
        self.valid = false;
        ensure!(
            self.marker.write_at(b".", 0)? == 1,
            "monitor fence write failed"
        );
        let mut buf = [MaybeUninit::uninit(); 16384];
        let mut reader = inotify::Reader::new(&self.fd, &mut buf);
        let mut delta = Delta::default();
        let mut seen = false;
        while !seen || !reader.is_buffer_empty() {
            let event = match reader.next() {
                Ok(event) => event,
                Err(Errno::INTR) => continue,
                Err(Errno::AGAIN) => return Ok(None),
                Err(e) => return Err(e.into()),
            };
            let flags = event.events();
            if event.wd() == self.fence {
                if seen || flags != R::MODIFY {
                    return Ok(None);
                }
                seen = true;
            } else if !delta.event(
                &mut self.targets,
                event.wd(),
                flags,
                event.file_name().map(|s| s.to_bytes()),
            ) {
                return Ok(None);
            }
        }
        self.rebind(delta.rebind)?;
        self.valid = true;
        Ok(Some(delta.dirty))
    }

    // A rename can move a watched inode out of the project, swap two
    // watched names, or replace an open file. Detach all old names before
    // binding new ones, then retire watches that no longer have aliases.
    fn rebind(&mut self, paths: BTreeSet<String>) -> Result<()> {
        let mut old = BTreeSet::new();
        for path in &paths {
            if let Some(wd) = self.files.remove(path) {
                if let Some(Target::Files(names)) = self.targets.get_mut(&wd) {
                    names.remove(path);
                    old.insert(wd);
                }
            }
        }
        for path in paths {
            // A directory may have changed after the marker. Do not descend
            // through a replacement symlink while attaching a new watch.
            for (slash, _) in path.match_indices('/') {
                ensure!(
                    fs::symlink_metadata(self.root.join(&path[..slash]))?.is_dir(),
                    "unsafe parent directory of {path}"
                );
            }
            let file = self.root.join(&path);
            match fs::symlink_metadata(&file) {
                Ok(meta) => {
                    ensure!(!meta.is_dir(), "directory appeared at {path}");
                    self.register(&file, path, &meta)?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        for wd in old {
            if matches!(self.targets.get(&wd), Some(Target::Files(names)) if names.is_empty()) {
                inotify::remove_watch(&self.fd, wd)?;
                self.targets.insert(wd, Target::Retired);
            }
        }
        Ok(())
    }
}

impl Delta {
    fn event(
        &mut self,
        targets: &mut HashMap<i32, Target>,
        wd: i32,
        flags: R,
        name: Option<&[u8]>,
    ) -> bool {
        if flags.intersects(R::QUEUE_OVERFLOW | R::UNMOUNT) {
            return false;
        }
        match targets.get(&wd) {
            Some(Target::Directory(parent)) => {
                let Some(part) = name.and_then(|raw| std::str::from_utf8(raw).ok()) else {
                    return false;
                };
                if excluded(parent, part) {
                    return true;
                }
                if flags.intersects(R::ISDIR | R::IGNORED | R::MOVE_SELF | R::DELETE_SELF) {
                    return false;
                }
                let path = relative(parent, part);
                if path == ".flowignore" || validate_path(&path).is_err() {
                    return false;
                }
                if flags.intersects(R::CREATE | R::DELETE | R::MOVED_FROM | R::MOVED_TO) {
                    self.rebind.insert(path.clone());
                }
                self.dirty.insert(path);
            }
            Some(Target::Files(aliases)) => {
                if name.is_some()
                    || flags.contains(R::ISDIR)
                    || aliases.contains(".flowignore")
                    || (flags.contains(R::IGNORED) && !self.moved.contains(&wd))
                {
                    // Automatic removal follows a self-delete. Unexplained
                    // watch loss may conceal writes via a hardlink.
                    return false;
                }
                if self.touched.insert(wd) {
                    self.dirty.extend(aliases.iter().cloned());
                }
                if flags.intersects(R::IGNORED | R::MOVE_SELF | R::DELETE_SELF)
                    && self.moved.insert(wd)
                {
                    self.rebind.extend(aliases.iter().cloned());
                }
            }
            Some(Target::Retired) => (),
            None => return false,
        }
        if flags.contains(R::IGNORED) {
            targets.remove(&wd);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::{tempdir, TempDir};

    fn project() -> Result<TempDir> {
        let dir = tempdir()?;
        for name in [".flow", ".git", "lib", "lib/nested"] {
            fs::create_dir(dir.path().join(name))?;
        }
        Ok(dir)
    }

    fn paths(names: &[&str]) -> Option<BTreeSet<String>> {
        Some(names.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn barrier_drains_all_prior_writes_without_exposing_markers() -> Result<()> {
        let dir = project()?;
        let root = dir.path();
        let mut watch = Watch::new(root)?;
        assert!(fs::read_dir(root.join(".flow"))?.next().is_none());
        assert_eq!(watch.changes()?, paths(&[]));
        for name in [".flow/HEAD", ".git/config", "lib/nested/first"] {
            fs::write(root.join(name), name)?;
        }
        assert_eq!(watch.changes()?, paths(&["lib/nested/first"]));
        for i in 0..80 {
            fs::write(root.join("lib/nested/first"), i.to_string())?;
            assert_eq!(watch.changes()?, paths(&["lib/nested/first"]));
            assert_eq!(watch.changes()?, paths(&[]));
        }
        Ok(())
    }

    #[test]
    fn hardlinks_report_every_alias_across_rename_and_unlink() -> Result<()> {
        let dir = project()?;
        let root = dir.path();
        let outside = tempfile::NamedTempFile::new()?;
        let save = || fs::write(outside.path(), "external edit");
        for name in ["one", "lib/two"] {
            fs::hard_link(outside.path(), root.join(name))?;
        }
        let mut watch = Watch::new(root)?;
        save()?;
        assert_eq!(watch.changes()?, paths(&["one", "lib/two"]));
        fs::remove_file(root.join("one"))?;
        fs::rename(root.join("lib/two"), root.join("three"))?;
        fs::hard_link(outside.path(), root.join("four"))?;
        assert_eq!(
            watch.changes()?,
            paths(&["one", "lib/two", "three", "four"])
        );
        save()?;
        assert_eq!(watch.changes()?, paths(&["three", "four"]));
        fs::remove_file(root.join("three"))?;
        fs::remove_file(root.join("four"))?;
        assert_eq!(watch.changes()?, paths(&["three", "four"]));
        save()?;
        assert_eq!(watch.changes()?, paths(&[]));
        Ok(())
    }

    #[test]
    fn replacement_keeps_watching_new_inode_only() -> Result<()> {
        let dir = project()?;
        let file = dir.path().join("file");
        fs::write(&file, "before")?;
        let old = File::options().write(true).open(&file)?;
        let mut watch = Watch::new(dir.path())?;
        let incoming = tempfile::NamedTempFile::new()?;
        fs::rename(incoming.path(), &file)?;
        assert_eq!(watch.changes()?, paths(&["file"]));
        old.write_at(b"x", 0)?;
        assert_eq!(watch.changes()?, paths(&[]));
        incoming.as_file().write_at(b"y", 0)?;
        assert_eq!(watch.changes()?, paths(&["file"]));
        fs::remove_file(file)?;
        assert_eq!(watch.changes()?, paths(&["file"]));
        Ok(())
    }

    #[test]
    fn links_are_not_followed_and_structural_events_invalidate_forever() -> Result<()> {
        let dir = project()?;
        let outside = tempdir()?;
        symlink(outside.path(), dir.path().join("other"))?;
        let mut watch = Watch::new(dir.path())?;
        fs::write(outside.path().join("unrelated"), "no")?;
        assert_eq!(watch.changes()?, paths(&[]));
        fs::create_dir(dir.path().join("lib/new"))?;
        assert_eq!(watch.changes()?, None);
        assert_eq!(watch.changes()?, None);
        let mut watch = Watch::new(dir.path())?;
        fs::write(dir.path().join(".flowignore"), "lib")?;
        assert_eq!(watch.changes()?, None);
        Ok(())
    }

    #[test]
    fn normal_unlink_rebinds_but_unexpected_watch_loss_forces_reset() -> Result<()> {
        let dir = project()?;
        let path = dir.path().join("old");
        fs::write(&path, "before")?;
        let mut watch = Watch::new(dir.path())?;
        fs::remove_file(&path)?;
        assert_eq!(watch.changes()?, paths(&["old"]));
        fs::write(&path, "again")?;
        assert_eq!(watch.changes()?, paths(&["old"]));
        inotify::remove_watch(watch.fd(), watch.files["old"])?;
        assert_eq!(watch.changes()?, None);
        assert_eq!(watch.changes()?, None);
        Ok(())
    }

    #[test]
    fn queue_loss_and_unrepresentable_events_require_rescan() {
        for (wd, flags, name) in [
            (-1, R::QUEUE_OVERFLOW, None),
            (42, R::UNMOUNT, None),
            (42, R::IGNORED, None),
            (42, R::CREATE, Some(&b"\xff"[..])),
            (42, R::MOVED_FROM, Some(&b".."[..])),
            (73, R::MODIFY, None),
        ] {
            let mut targets = HashMap::from([(42, Target::Directory(String::new()))]);
            assert!(!Delta::default().event(&mut targets, wd, flags, name));
        }
    }
}
