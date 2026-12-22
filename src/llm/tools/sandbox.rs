//! Keeps paths that a model supplies inside one directory.

use std::collections::{HashSet, VecDeque};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Component, Path, PathBuf};

use crate::error::{MojenticError, Result};

/// The most dangling links that one path can lead through, as in the Linux kernel.
const MAX_DANGLING_LINKS: usize = 40;

/// A directory that no path can leave, also not through symbolic links.
#[derive(Debug, Clone)]
pub(super) struct Sandbox {
    /// The location of the directory, with every link followed.
    root: PathBuf,
}

/// A directory inside the sandbox that a search reads.
#[derive(Debug, Clone)]
pub(super) struct Directory {
    /// The path that the search took, which can go through links.
    pub(super) path: PathBuf,
    /// The location of the directory, with every link followed.
    pub(super) location: PathBuf,
}

/// Something in a directory that is inside the sandbox after its links are followed.
#[derive(Debug)]
pub(super) struct Entry {
    pub(super) path: PathBuf,
    pub(super) location: PathBuf,
    pub(super) is_link: bool,
    pub(super) is_directory: bool,
    pub(super) is_regular_file: bool,
}

impl Entry {
    /// The entry where a search starts. The location must be resolved.
    pub(super) fn start(location: PathBuf) -> Self {
        Self {
            is_link: false,
            is_directory: location.is_dir(),
            is_regular_file: location.is_file(),
            path: location.clone(),
            location,
        }
    }

    pub(super) fn to_directory(&self) -> Directory {
        Directory {
            path: self.path.clone(),
            location: self.location.clone(),
        }
    }
}

impl Sandbox {
    pub(super) fn new(root: &Path) -> Result<Self> {
        Ok(Self {
            root: root.canonicalize()?,
        })
    }

    pub(super) fn root(&self) -> &Path {
        &self.root
    }

    /// Follows every link in a path and gives the location, which does not have to exist.
    ///
    /// The result has no links and no `..`, so it is the location that was checked.
    pub(super) fn resolve(&self, path: &Path) -> Result<PathBuf> {
        self.locate(&self.root.join(path))?.ok_or_else(|| escape_error(path))
    }

    /// Resolves a file in a directory. Both must stay in the sandbox.
    pub(super) fn resolve_file(&self, directory: &Path, file_name: &str) -> Result<PathBuf> {
        let directory = self.resolve(directory)?;
        self.locate(&directory.join(file_name))?
            .ok_or_else(|| escape_error(Path::new(file_name)))
    }

    /// Gives the location of an absolute path, or `None` if it is outside the sandbox.
    fn locate(&self, absolute: &Path) -> io::Result<Option<PathBuf>> {
        let mut dangling_links_left = MAX_DANGLING_LINKS;
        let location = follow_links(absolute, &mut dangling_links_left)?;
        Ok(location.starts_with(&self.root).then_some(location))
    }

    /// Gives a path relative to the root of the sandbox.
    pub(super) fn relative(&self, path: &Path) -> Result<String> {
        path.strip_prefix(&self.root)
            .map(|relative| relative.to_string_lossy().into_owned())
            .map_err(|_| escape_error(path))
    }

    /// Reads a directory. Leaves out links that lead outside, lead nowhere or form a cycle.
    pub(super) fn read_directory(&self, directory: &Directory) -> io::Result<Vec<Entry>> {
        let mut entries = Vec::new();
        for entry in fs::read_dir(&directory.location)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            if file_type.is_symlink() {
                entries.extend(self.entry(directory, &entry.file_name()));
            } else {
                entries.push(Entry {
                    path: directory.path.join(entry.file_name()),
                    location: entry.path(),
                    is_link: false,
                    is_directory: file_type.is_dir(),
                    is_regular_file: file_type.is_file(),
                });
            }
        }
        Ok(entries)
    }

    /// Finds one entry of a directory by name, or `None` if it is missing or outside.
    pub(super) fn entry(&self, directory: &Directory, name: &OsStr) -> Option<Entry> {
        let named = directory.location.join(name);
        let location = named.canonicalize().ok()?;
        if !location.starts_with(&self.root) {
            return None;
        }
        let metadata = fs::metadata(&location).ok()?;
        Some(Entry {
            path: directory.path.join(name),
            is_link: fs::symlink_metadata(&named).ok()?.is_symlink(),
            is_directory: metadata.is_dir(),
            is_regular_file: metadata.is_file(),
            location,
        })
    }

    /// Finds all files below a resolved directory, and visits each directory once.
    ///
    /// Linked directories come last, so that a file that is also reached without a link
    /// has its own path in the result.
    pub(super) fn files_below(&self, start: PathBuf) -> io::Result<Vec<Entry>> {
        let start = Entry::start(start);
        let mut files = Vec::new();
        if !start.is_directory {
            return Ok(files);
        }

        let mut visited = HashSet::new();
        let mut linked = VecDeque::new();
        let mut pending = vec![start.to_directory()];
        while let Some(directory) = pending.pop().or_else(|| linked.pop_front()) {
            if !visited.insert(directory.location.clone()) {
                continue;
            }
            for entry in self.read_directory(&directory)? {
                match (entry.is_directory, entry.is_link) {
                    (false, _) => files.push(entry),
                    (true, false) => pending.push(entry.to_directory()),
                    (true, true) => linked.push_back(entry.to_directory()),
                }
            }
        }
        Ok(files)
    }
}

fn escape_error(path: &Path) -> MojenticError {
    MojenticError::ToolError(format!("Path {path:?} attempts to escape the sandbox"))
}

/// Follows every link in an absolute path and gives the location it leads to.
///
/// The location does not have to exist. For a new file, or for a link whose target is
/// missing, the result is the place that a write would create.
fn follow_links(path: &Path, dangling_links_left: &mut usize) -> io::Result<PathBuf> {
    match path.canonicalize() {
        Err(error) if is_missing(&error) => {}
        result => return result,
    }

    let Some(parent) = path.parent() else {
        return Ok(path.to_path_buf());
    };
    let mut location = follow_links(parent, dangling_links_left)?;
    match path.components().next_back() {
        // The parent has no links left, so the last part can go.
        Some(Component::ParentDir) => {
            location.pop();
            return Ok(location);
        }
        Some(name) => location.push(name),
        None => return Ok(location),
    }

    match fs::symlink_metadata(&location) {
        Ok(metadata) if metadata.is_symlink() => {}
        Ok(_) => return Ok(location),
        Err(error) if is_missing(&error) => return Ok(location),
        Err(error) => return Err(error),
    }
    *dangling_links_left = dangling_links_left
        .checked_sub(1)
        .ok_or_else(|| io::Error::other("Too many levels of symbolic links"))?;
    let target = fs::read_link(&location)?;
    location.pop();
    follow_links(&location.join(target), dangling_links_left)
}

fn is_missing(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}
