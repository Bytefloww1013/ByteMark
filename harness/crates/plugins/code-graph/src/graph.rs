//! The in-memory index of the PR head tree: every definition and call site in the files that
//! `shared-syntax` parses, and the call-path search over them. It reads the tree only through
//! [`RepoFiles`] and keeps nothing on disk.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use plugin_api::{RepoEntryKind, RepoFiles, RepoPath, RepoReadError};
use shared_syntax::{FileIndex, Language, ParseError, SymbolKind};

use crate::{
    MAX_CALL_SITES, MAX_DEFINITIONS, MAX_FILE_BYTES, MAX_FILES, MAX_INDEX_SOURCE_BYTES,
    READ_BATCH_FILES,
};

/// The caps that stop an index. The tool always uses [`Limits::TOOL`]; the tests pass small caps
/// to reach each one with a small tree. The index keeps the caps it used, so its header names
/// them.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    pub files: usize,
    pub source_bytes: u64,
    pub definitions: usize,
    pub call_sites: usize,
}

impl Limits {
    pub const TOOL: Limits = Limits {
        files: MAX_FILES,
        source_bytes: MAX_INDEX_SOURCE_BYTES,
        definitions: MAX_DEFINITIONS,
        call_sites: MAX_CALL_SITES,
    };
}

impl Default for Limits {
    fn default() -> Limits {
        Limits::TOOL
    }
}

/// Marks a missing id: a call outside every definition, or a definition with no call name.
pub(crate) const NONE: u32 = u32::MAX;

/// One indexed file.
pub(crate) struct File {
    pub path: RepoPath,
}

/// One definition, as `outline` lists it.
pub(crate) struct Definition {
    pub file: u32,
    pub kind: SymbolKind,
    pub name: Box<str>,
    /// The id of the name that a call uses to reach it, or [`NONE`].
    pub call_name: u32,
    pub start_line: u32,
    pub end_line: u32,
}

/// One call site.
pub(crate) struct Call {
    pub file: u32,
    pub line: u32,
    /// The id of the called name.
    pub callee: u32,
    /// The innermost definition that holds the call, or [`NONE`] at the top level of a file.
    pub caller: u32,
}

/// Why the index stopped before it indexed every file it could parse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Stop {
    TimeLimit,
    Files,
    SourceBytes,
    Definitions,
    CallSites,
    ReadFailed(String),
}

/// One reason the index stopped before the end of its files, and how many files in a supported
/// language it left out for that reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Cut {
    pub stop: Stop,
    pub files: usize,
}

/// What the index covers and what it left out.
#[derive(Debug, Default)]
pub(crate) struct Coverage {
    pub other_languages: usize,
    pub symlinks: usize,
    pub submodules: usize,
    pub other_entries: usize,
    pub too_large: usize,
    pub binary: usize,
    pub unreadable: usize,
    pub unparsable: usize,
    pub with_syntax_errors: usize,
    /// The tree listing stopped at the kernel's cap, so files past it are not even counted.
    pub listing_truncated: bool,
    /// A stop while reading and parsing, then a cap reached while choosing the files to read.
    pub cuts: Vec<Cut>,
}

impl Coverage {
    /// Whether any file of the tree is missing from the index.
    pub fn partial(&self) -> bool {
        self.other_languages
            + self.symlinks
            + self.submodules
            + self.other_entries
            + self.too_large
            + self.binary
            + self.unreadable
            + self.unparsable
            > 0
            || self.listing_truncated
            || !self.cuts.is_empty()
    }
}

/// Item ids grouped by a key, each group in id order: the start of each group in one array and
/// the members in another, so a group costs no allocation of its own.
#[derive(Default)]
struct Groups {
    starts: Vec<u32>,
    members: Vec<u32>,
}

impl Groups {
    /// Groups the ids `0..items` by `key_of`, which gives a key below `keys` or [`NONE`].
    fn new(keys: usize, items: usize, key_of: impl Fn(usize) -> u32) -> Groups {
        let mut starts = vec![0u32; keys + 1];
        for item in 0..items {
            let key = key_of(item);
            if key != NONE {
                starts[key as usize + 1] += 1;
            }
        }
        for key in 0..keys {
            starts[key + 1] += starts[key];
        }
        let mut next = starts.clone();
        let mut members = vec![0u32; starts[keys] as usize];
        for item in 0..items {
            let key = key_of(item);
            if key != NONE {
                members[next[key as usize] as usize] = item as u32;
                next[key as usize] += 1;
            }
        }
        Groups { starts, members }
    }

    fn get(&self, key: u32) -> &[u32] {
        let key = key as usize;
        match (self.starts.get(key), self.starts.get(key + 1)) {
            (Some(&start), Some(&end)) => &self.members[start as usize..end as usize],
            _ => &[],
        }
    }
}

/// The index of one head tree.
#[derive(Default)]
pub(crate) struct RepoIndex {
    pub head: String,
    /// The caps this index was built with.
    pub limits: Limits,
    pub files: Vec<File>,
    pub definitions: Vec<Definition>,
    pub calls: Vec<Call>,
    pub coverage: Coverage,
    names: Vec<Box<str>>,
    name_ids: HashMap<Box<str>, u32>,
    definitions_by_name: Groups,
    calls_by_callee: Groups,
    calls_by_caller: Groups,
}

/// One step of a call path: the call that reached `definition`, or `None` for the first step.
pub(crate) struct Step {
    pub call: Option<u32>,
    pub definition: u32,
}

/// The time left before `deadline`, or zero once it has passed.
fn remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

/// Lists the head tree and indexes every file in a supported language, in listing order, until
/// a limit stops it. Only a failed listing is an error: every later failure leaves a partial
/// index that says what it misses.
pub(crate) fn build(
    repo: &dyn RepoFiles,
    deadline: Instant,
    limits: Limits,
) -> Result<RepoIndex, RepoReadError> {
    let listing = repo.list_tree_with_timeout(None, remaining(deadline))?;
    let mut index = RepoIndex {
        head: repo.head_sha().to_string(),
        limits,
        ..RepoIndex::default()
    };
    let coverage = &mut index.coverage;
    coverage.listing_truncated = listing.truncated;

    // The files to parse, within the caps on their number and total size.
    let mut queue: Vec<(RepoPath, Language)> = Vec::new();
    let mut queued_bytes: u64 = 0;
    let mut listing_cut: Option<Cut> = None;
    for entry in listing.entries {
        match entry.kind {
            RepoEntryKind::File => {}
            RepoEntryKind::Symlink => {
                coverage.symlinks += 1;
                continue;
            }
            RepoEntryKind::Submodule => {
                coverage.submodules += 1;
                continue;
            }
            _ => {
                coverage.other_entries += 1;
                continue;
            }
        }
        let Some(language) = Language::for_path(&entry.path) else {
            coverage.other_languages += 1;
            continue;
        };
        if entry.size > MAX_FILE_BYTES {
            coverage.too_large += 1;
            continue;
        }
        let Ok(path) = RepoPath::new(&entry.path) else {
            coverage.unreadable += 1;
            continue;
        };
        if listing_cut.is_none() && queue.len() == limits.files {
            listing_cut = Some(Cut::new(Stop::Files));
        }
        if listing_cut.is_none() && queued_bytes + entry.size > limits.source_bytes {
            listing_cut = Some(Cut::new(Stop::SourceBytes));
        }
        if let Some(cut) = &mut listing_cut {
            cut.files += 1;
            continue;
        }
        queued_bytes += entry.size;
        queue.push((path, language));
    }

    let mut read_cut: Option<Cut> = None;
    for chunk in queue.chunks(READ_BATCH_FILES) {
        if read_cut.is_none() && Instant::now() >= deadline {
            read_cut = Some(Cut::new(Stop::TimeLimit));
        }
        if let Some(cut) = &mut read_cut {
            cut.files += chunk.len();
            continue;
        }
        let paths: Vec<RepoPath> = chunk.iter().map(|(path, _)| path.clone()).collect();
        let results = match repo.read_files_batch(&paths, MAX_FILE_BYTES, remaining(deadline)) {
            Ok(results) => results,
            Err(err) => {
                let stop = match err {
                    RepoReadError::TimedOut => Stop::TimeLimit,
                    other => Stop::ReadFailed(other.to_string()),
                };
                read_cut = Some(Cut {
                    stop,
                    files: chunk.len(),
                });
                continue;
            }
        };
        for ((path, language), result) in chunk.iter().zip(results) {
            // A batch can return close to the deadline, so check it again before each file. The
            // file in hand and the rest of the chunk count as cut, not as indexed or binary.
            if read_cut.is_none() && Instant::now() >= deadline {
                read_cut = Some(Cut::new(Stop::TimeLimit));
            }
            if let Some(cut) = &mut read_cut {
                cut.files += 1;
                continue;
            }
            let bytes = match result {
                Ok(Some(bytes)) => bytes,
                Err(RepoReadError::TooLarge { .. }) => {
                    index.coverage.too_large += 1;
                    continue;
                }
                Ok(None) | Err(_) => {
                    index.coverage.unreadable += 1;
                    continue;
                }
            };
            if bytes.contains(&0) {
                index.coverage.binary += 1;
                continue;
            }
            match shared_syntax::index(*language, &bytes, deadline) {
                Ok(file) => {
                    if let Err(stop) = index.add(path, file, limits) {
                        read_cut = Some(Cut { stop, files: 1 });
                    }
                }
                Err(ParseError::TimedOut { .. }) => {
                    read_cut = Some(Cut {
                        stop: Stop::TimeLimit,
                        files: 1,
                    });
                }
                Err(_) => index.coverage.unparsable += 1,
            }
        }
    }
    index.coverage.cuts.extend(read_cut);
    index.coverage.cuts.extend(listing_cut);
    index.group();
    Ok(index)
}

impl Cut {
    fn new(stop: Stop) -> Cut {
        Cut { stop, files: 0 }
    }
}

impl RepoIndex {
    /// Adds one parsed file, unless it would pass the cap on definitions or call sites.
    fn add(&mut self, path: &RepoPath, file: FileIndex, limits: Limits) -> Result<(), Stop> {
        if self.definitions.len() + file.definitions.len() > limits.definitions {
            return Err(Stop::Definitions);
        }
        if self.calls.len() + file.calls.len() > limits.call_sites {
            return Err(Stop::CallSites);
        }
        let file_id = self.files.len() as u32;
        let first = self.definitions.len() as u32;
        self.files.push(File { path: path.clone() });
        if file.has_syntax_errors {
            self.coverage.with_syntax_errors += 1;
        }
        // Push every definition of the file, in order, even one without a call name:
        // `CallSite::caller` is a position in `file.definitions`, so `first + caller` below finds
        // the right definition only while none is skipped or moved.
        for definition in file.definitions {
            let call_name = self.intern(definition.call_name);
            let symbol = definition.symbol;
            self.definitions.push(Definition {
                file: file_id,
                kind: symbol.kind,
                name: symbol.name.into_boxed_str(),
                call_name,
                start_line: symbol.start_line as u32,
                end_line: symbol.end_line as u32,
            });
        }
        for call in file.calls {
            let callee = self.intern(call.callee);
            if callee == NONE {
                continue;
            }
            self.calls.push(Call {
                file: file_id,
                line: call.line as u32,
                callee,
                caller: call.caller.map_or(NONE, |caller| first + caller as u32),
            });
        }
        Ok(())
    }

    /// The id of `name`, added on first use, or [`NONE`] for an empty name.
    fn intern(&mut self, name: String) -> u32 {
        if name.is_empty() {
            return NONE;
        }
        if let Some(&id) = self.name_ids.get(name.as_str()) {
            return id;
        }
        let id = self.names.len() as u32;
        let name = name.into_boxed_str();
        self.names.push(name.clone());
        self.name_ids.insert(name, id);
        id
    }

    /// Builds the lookups by name and by caller, once every file is in.
    fn group(&mut self) {
        let definitions = &self.definitions;
        let calls = &self.calls;
        self.definitions_by_name = Groups::new(self.names.len(), definitions.len(), |id| {
            definitions[id].call_name
        });
        self.calls_by_callee = Groups::new(self.names.len(), calls.len(), |id| calls[id].callee);
        self.calls_by_caller = Groups::new(definitions.len(), calls.len(), |id| calls[id].caller);
    }

    pub fn name(&self, id: u32) -> &str {
        &self.names[id as usize]
    }

    pub fn name_id(&self, name: &str) -> Option<u32> {
        self.name_ids.get(name).copied()
    }

    pub fn path(&self, file: u32) -> &RepoPath {
        &self.files[file as usize].path
    }

    /// The definitions that a call of the name `id` reaches.
    pub fn definitions_named(&self, id: u32) -> &[u32] {
        self.definitions_by_name.get(id)
    }

    /// The call sites that call the name `id`.
    pub fn calls_to(&self, id: u32) -> &[u32] {
        self.calls_by_callee.get(id)
    }

    /// The call sites whose innermost definition is `definition`.
    pub fn calls_from(&self, definition: u32) -> &[u32] {
        self.calls_by_caller.get(definition)
    }

    /// The definitions that `name` names, by call name, by full name or as `outline` lists
    /// them (`kind name`), under `prefix` when one is given, in index order. A call name keeps
    /// the `#` of a JavaScript private member and the `r#` of a Rust raw identifier, so a call
    /// of `total` does not reach `#total`. A query for `total` or `type` finds `#total` or
    /// `r#type` too.
    pub fn lookup(&self, name: &str, prefix: Option<&RepoPath>) -> Vec<u32> {
        let under = |definition: u32| {
            let Some(prefix) = prefix else {
                return true;
            };
            let path = self
                .path(self.definitions[definition as usize].file)
                .as_str();
            path.strip_prefix(prefix.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        let mut found: Vec<u32> = ["", "#", "r#"]
            .iter()
            .filter_map(|sigil| self.name_id(&format!("{sigil}{name}")))
            .flat_map(|id| self.definitions_named(id).iter().copied())
            .collect();
        let kind_and_name = name.split_once(' ');
        found.extend((0..self.definitions.len() as u32).filter(|&id| {
            let definition = &self.definitions[id as usize];
            *definition.name == *name
                || kind_and_name.is_some_and(|(kind, rest)| {
                    *definition.name == *rest && definition.kind.to_string() == kind
                })
        }));
        found.sort_unstable();
        found.dedup();
        found.retain(|&id| under(id));
        found
    }

    /// The shortest call path, of at most `max_calls` calls, from any of `sources` to any
    /// definition of each target set. A breadth-first search that expands each called name once,
    /// so a name defined thousands of times costs its definitions once, not once per call.
    pub fn shortest_paths(
        &self,
        sources: &[u32],
        targets: &[Vec<u32>],
        max_calls: usize,
    ) -> Vec<Option<Vec<Step>>> {
        const UNSEEN: u32 = u32::MAX;
        const SOURCE: u32 = u32::MAX - 1;
        let mut reached_by = vec![UNSEEN; self.definitions.len()];
        let mut expanded = vec![false; self.names.len()];
        let mut target_of: HashMap<u32, Vec<usize>> = HashMap::new();
        for (target, definitions) in targets.iter().enumerate() {
            for &definition in definitions {
                target_of.entry(definition).or_default().push(target);
            }
        }
        let mut found: Vec<Option<u32>> = vec![None; targets.len()];
        let mut frontier: Vec<u32> = sources.to_vec();
        for &source in sources {
            reached_by[source as usize] = SOURCE;
        }
        for _ in 0..max_calls {
            let mut next = Vec::new();
            for &definition in &frontier {
                for &call in self.calls_from(definition) {
                    let name = self.calls[call as usize].callee;
                    if std::mem::replace(&mut expanded[name as usize], true) {
                        continue;
                    }
                    for &reached in self.definitions_named(name) {
                        if reached_by[reached as usize] != UNSEEN {
                            continue;
                        }
                        reached_by[reached as usize] = call;
                        next.push(reached);
                        for &target in target_of.get(&reached).into_iter().flatten() {
                            found[target].get_or_insert(reached);
                        }
                    }
                }
            }
            let all_found = found
                .iter()
                .zip(targets)
                .all(|(end, definitions)| end.is_some() || definitions.is_empty());
            if next.is_empty() || all_found {
                break;
            }
            frontier = next;
        }
        found
            .into_iter()
            .map(|end| {
                let mut definition = end?;
                let mut steps = Vec::new();
                while reached_by[definition as usize] != SOURCE {
                    let call = reached_by[definition as usize];
                    steps.push(Step {
                        call: Some(call),
                        definition,
                    });
                    definition = self.calls[call as usize].caller;
                }
                steps.push(Step {
                    call: None,
                    definition,
                });
                steps.reverse();
                Some(steps)
            })
            .collect()
    }
}
