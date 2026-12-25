//! Finds paths in a [`Sandbox`] with a glob pattern.
//!
//! The `glob` crate parses and matches each part of the pattern. Its directory walk is not
//! used: that walk follows links and `..` out of the sandbox, and reads the same directory
//! again for each way in which the pattern can reach it. The number of ways grows
//! exponentially with the length of the pattern, and with the number of links.

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::ffi::OsStr;
use std::path::{Path, PathBuf, is_separator};

use glob::{Pattern, PatternError};

use super::sandbox::{Directory, Entry, Sandbox};

/// Finds the paths in the sandbox that match a pattern, in alphabetical order.
///
/// The pattern is relative to the resolved directory `start`, or absolute. Paths outside the
/// sandbox are never in the result, whatever the pattern.
pub(super) fn find_by_glob(
    sandbox: &Sandbox,
    start: PathBuf,
    pattern: &str,
) -> Result<BTreeSet<PathBuf>, PatternError> {
    let glob = SandboxGlob::new(pattern)?;
    if !Path::new(pattern).has_root() {
        return Ok(glob.find(sandbox, start));
    }
    match strip_directory(pattern, sandbox.root()) {
        Some(relative) => {
            Ok(SandboxGlob::new(relative)?.find(sandbox, sandbox.root().to_path_buf()))
        }
        None => Ok(BTreeSet::new()),
    }
}

/// Removes a directory from the start of an absolute pattern.
fn strip_directory<'a>(pattern: &'a str, directory: &Path) -> Option<&'a str> {
    let directory = directory.to_str()?;
    pattern.strip_prefix(directory).filter(|rest| {
        rest.is_empty() || rest.starts_with(is_separator) || directory.ends_with(is_separator)
    })
}

/// One part of a pattern, between two separators.
#[derive(Debug, PartialEq)]
enum Part {
    /// `**`: this directory and every directory below it.
    AnyDirectories,
    /// A name without wildcards, which can also be `..`.
    Name(String),
    Wildcard(Pattern),
}

impl Part {
    fn matches(&self, name: Option<&str>) -> bool {
        match (self, name) {
            (Part::AnyDirectories, _) => true,
            (Part::Name(expected), Some(name)) => expected == name,
            (Part::Wildcard(pattern), Some(name)) => pattern.matches(name),
            (_, None) => false,
        }
    }
}

/// A pattern that is relative to the directory where the search starts.
#[derive(Debug, PartialEq)]
struct SandboxGlob {
    parts: Vec<Part>,
    directories_only: bool,
}

impl SandboxGlob {
    fn new(pattern: &str) -> Result<Self, PatternError> {
        Pattern::new(pattern)?;

        let mut parts = Vec::new();
        for part in pattern.split(is_separator) {
            match part {
                "" | "." => {}
                "**" if parts.last() == Some(&Part::AnyDirectories) => {}
                "**" => parts.push(Part::AnyDirectories),
                wildcard if wildcard.contains(['*', '?', '[']) => {
                    parts.push(Part::Wildcard(Pattern::new(wildcard)?));
                }
                name => parts.push(Part::Name(name.to_string())),
            }
        }
        Ok(Self {
            parts,
            directories_only: pattern.ends_with(is_separator),
        })
    }

    /// Finds the matching paths below a resolved directory.
    fn find(&self, sandbox: &Sandbox, start: PathBuf) -> BTreeSet<PathBuf> {
        let mut search = Search {
            glob: self,
            found: BTreeSet::new(),
            pending: Vec::new(),
            linked: VecDeque::new(),
        };
        let start = Entry::start(start);
        if start.is_directory {
            search.reach(&start, 0);
        }
        search.run(sandbox);
        search.found
    }
}

/// A walk that reads each directory at most once for each part of the pattern.
struct Search<'a> {
    glob: &'a SandboxGlob,
    found: BTreeSet<PathBuf>,
    /// Directories to read, with the index of the part that their entries must match.
    pending: Vec<(Directory, usize)>,
    /// Linked directories come last, so that a path without links is found first.
    linked: VecDeque<(Directory, usize)>,
}

impl Search<'_> {
    fn run(&mut self, sandbox: &Sandbox) {
        let parts = &self.glob.parts;
        let mut visited = HashSet::new();

        while let Some((directory, index)) = self.pending.pop().or_else(|| self.linked.pop_front())
        {
            if !visited.insert((directory.location.clone(), index)) {
                continue;
            }
            if let Part::Name(name) = &parts[index] {
                if let Some(entry) = sandbox.entry(&directory, OsStr::new(name)) {
                    self.reach(&entry, index + 1);
                }
                continue;
            }
            // A directory that cannot be read has no matches, as in the `glob` crate.
            for entry in sandbox.read_directory(&directory).unwrap_or_default() {
                self.match_entry(entry, index);
            }
        }
    }

    fn match_entry(&mut self, entry: Entry, index: usize) {
        let parts = &self.glob.parts;
        let name = entry.path.file_name().and_then(OsStr::to_str);

        if parts[index] != Part::AnyDirectories {
            if parts[index].matches(name) {
                self.reach(&entry, index + 1);
            }
            return;
        }

        if entry.is_directory {
            self.read_later(&entry, index);
        }
        match parts.get(index + 1) {
            Some(next) if next.matches(name) => self.reach(&entry, index + 2),
            Some(_) => {}
            None if entry.is_directory => self.reach(&entry, index + 1),
            None => {}
        }
    }

    /// Handles an entry for which all parts before `index` match.
    fn reach(&mut self, entry: &Entry, index: usize) {
        if index < self.glob.parts.len() {
            if entry.is_directory {
                self.read_later(entry, index);
            }
        } else if entry.is_directory || !self.glob.directories_only {
            self.found.insert(entry.path.clone());
        }
    }

    fn read_later(&mut self, entry: &Entry, index: usize) {
        if entry.is_link {
            self.linked.push_back((entry.to_directory(), index));
        } else {
            self.pending.push((entry.to_directory(), index));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wildcard(pattern: &str) -> Part {
        Part::Wildcard(Pattern::new(pattern).unwrap())
    }

    fn name(name: &str) -> Part {
        Part::Name(name.to_string())
    }

    #[test]
    fn splits_a_pattern_into_parts() {
        let glob = SandboxGlob::new("src/**/*.rs").unwrap();

        assert_eq!(glob.parts, [name("src"), Part::AnyDirectories, wildcard("*.rs")]);
        assert!(!glob.directories_only);
    }

    #[test]
    fn leaves_out_parts_that_change_nothing() {
        let glob = SandboxGlob::new("./a//**/**/./**/b/").unwrap();

        assert_eq!(glob.parts, [name("a"), Part::AnyDirectories, name("b")]);
        assert!(glob.directories_only);
    }

    #[test]
    fn rejects_an_invalid_pattern() {
        for pattern in ["a**", "***", "[a", "[a/b]"] {
            assert!(SandboxGlob::new(pattern).is_err(), "{pattern}");
        }
    }

    #[test]
    fn strips_only_the_whole_directory() {
        let directory = Path::new("/box");

        assert_eq!(strip_directory("/box/*.txt", directory), Some("/*.txt"));
        assert_eq!(strip_directory("/box", directory), Some(""));
        assert_eq!(strip_directory("/boxes/*.txt", directory), None);
        assert_eq!(strip_directory("/other/*.txt", directory), None);
        assert_eq!(strip_directory("/a/*.txt", Path::new("/")), Some("a/*.txt"));
    }
}
