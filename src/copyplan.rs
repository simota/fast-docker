use crate::transfer::SizedReader;
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

type Entries = BTreeMap<OsString, Node>;

struct Node {
    mode: u32,
    uid: u32,
    gid: u32,
    kind: Kind,
}

enum Kind {
    Dir(Entries),
    File(PathBuf),
    Link(PathBuf),
}

pub struct Plan {
    root: Node,
    new_dir_mode: u32,
}

#[derive(Debug)]
pub struct Conflict;

fn umask() -> u32 {
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    let value = status.lines().find_map(|l| l.strip_prefix("Umask:")).and_then(|v| u32::from_str_radix(v.trim(), 8).ok());
    value.unwrap_or(0o022)
}

fn mode_after_chown(mode: u32) -> u32 {
    let mode = mode & 0o7777 & !libc::S_ISUID;
    if mode & libc::S_IXGRP != 0 { mode & !libc::S_ISGID } else { mode }
}

impl Plan {
    pub fn new() -> Plan {
        let new_dir_mode = 0o777 & !umask();
        Plan { root: Node { mode: new_dir_mode, uid: 0, gid: 0, kind: Kind::Dir(Entries::new()) }, new_dir_mode }
    }

    fn names(path: &Path) -> Result<Vec<OsString>, Conflict> {
        path.components()
            .filter(|c| *c != Component::CurDir)
            .map(|c| if let Component::Normal(name) = c { Ok(name.to_os_string()) } else { Err(Conflict) })
            .collect()
    }

    pub fn dir(&mut self, path: &Path) -> Result<(), Conflict> {
        self.entries(path).map(|_| ())
    }

    fn entries(&mut self, path: &Path) -> Result<&mut Entries, Conflict> {
        let new_dir_mode = self.new_dir_mode;
        let Kind::Dir(root) = &mut self.root.kind else { return Err(Conflict) };
        let mut entries = root;
        for name in Plan::names(path)? {
            let node = entries.entry(name).or_insert_with(|| Node { mode: new_dir_mode, uid: 0, gid: 0, kind: Kind::Dir(Entries::new()) });
            let Kind::Dir(next) = &mut node.kind else { return Err(Conflict) };
            entries = next;
        }
        Ok(entries)
    }

    fn node(&mut self, path: &Path) -> Result<Option<&mut Node>, Conflict> {
        let mut node = &mut self.root;
        for name in Plan::names(path)? {
            let Kind::Dir(entries) = &mut node.kind else { return Ok(None) };
            match entries.get_mut(&name) {
                Some(next) => node = next,
                None => return Ok(None),
            }
        }
        Ok(Some(node))
    }

    pub fn set_dir(&mut self, path: &Path, mode: u32, uid: u32, gid: u32) -> Result<(), Conflict> {
        let node = self.node(path)?.ok_or(Conflict)?;
        (node.mode, node.uid, node.gid) = (mode & 0o7777, uid, gid);
        Ok(())
    }

    pub fn put(&mut self, from: &Path, md: &fs::Metadata, to: &Path, uid: u32, gid: u32) -> Result<(), Conflict> {
        let kind = if md.is_file() {
            Kind::File(from.to_path_buf())
        } else if md.is_symlink() {
            Kind::Link(fs::read_link(from).map_err(|_| Conflict)?)
        } else if self.node(to)?.is_some() {
            return Err(Conflict);
        } else {
            return self.dir(to.parent().ok_or(Conflict)?);
        };
        let name = to.file_name().ok_or(Conflict)?.to_os_string();
        let entries = self.entries(to.parent().ok_or(Conflict)?)?;
        match (entries.get(&name).map(|n| &n.kind), &kind) {
            (None | Some(Kind::File(_)), _) | (Some(Kind::Link(_)), Kind::Link(_)) => {}
            _ => return Err(Conflict),
        }
        entries.insert(name, Node { mode: mode_after_chown(md.mode()), uid, gid, kind });
        Ok(())
    }

    pub fn change(&mut self, top: &Path, owner: Option<(u32, u32)>, mode: Option<u32>) -> Result<(), Conflict> {
        fn walk(node: &mut Node, owner: Option<(u32, u32)>, mode: Option<u32>) {
            if let Some(owner) = owner {
                (node.uid, node.gid) = owner;
            }
            if let Some(mode) = mode.filter(|_| !matches!(node.kind, Kind::Link(_))) {
                node.mode = mode & 0o7777;
            }
            if let Kind::Dir(entries) = &mut node.kind {
                entries.values_mut().for_each(|n| walk(n, owner, mode));
            }
        }
        if let Some(node) = self.node(top)? {
            walk(node, owner, mode);
        }
        Ok(())
    }

    pub fn write_tar(&self, out: &mut dyn Write) -> Result<()> {
        let mut tar = tar::Builder::new(out);
        let now = crate::util::now_nanos() as u64 / 1_000_000_000;
        write_dir(&mut tar, &self.root, Path::new(""), now)?;
        tar.finish()?;
        Ok(())
    }
}

fn write_dir(tar: &mut tar::Builder<&mut dyn Write>, dir: &Node, path: &Path, now: u64) -> Result<()> {
    let Kind::Dir(entries) = &dir.kind else { return Ok(()) };
    for (name, node) in entries {
        let path = path.join(name);
        let mut h = tar::Header::new_gnu();
        h.set_mode(node.mode);
        h.set_uid(node.uid as u64);
        h.set_gid(node.gid as u64);
        h.set_mtime(now);
        h.set_size(0);
        match &node.kind {
            Kind::Dir(_) => {
                h.set_entry_type(tar::EntryType::Directory);
                tar.append_data(&mut h, &path, io::empty())?;
            }
            Kind::Link(target) => {
                h.set_entry_type(tar::EntryType::Symlink);
                h.set_mode(0o777);
                tar.append_link(&mut h, &path, target)?;
            }
            Kind::File(from) => {
                let file = fs::File::open(from).with_context(|| format!("open {}", from.display()))?;
                let size = file.metadata()?.len();
                h.set_entry_type(tar::EntryType::Regular);
                h.set_size(size);
                tar.append_data(&mut h, &path, SizedReader::new(file, size, from))?;
            }
        }
    }
    for (name, node) in entries {
        if matches!(node.kind, Kind::Dir(_)) {
            write_dir(tar, node, &path.join(name), now)?;
        }
    }
    Ok(())
}
