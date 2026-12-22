use std::borrow::Cow;

use plugin_api::{BoundedGitOutput, OutputRedactor};
use shared_syntax::MAX_NAME_CHARS;

use crate::count;

/// Stands in for the kernel's redactor when the context has none, as in a plugin test. It finds
/// no secret, looks at nothing past a cut and cuts on a character boundary, so the output is
/// built one way with or without a redactor.
pub(crate) struct PassThrough;

impl OutputRedactor for PassThrough {
    fn lookahead_bytes(&self) -> usize {
        0
    }

    fn finalize_bounded(&self, bytes: &[u8], cap: usize, truncated: bool) -> BoundedGitOutput {
        // Decode before the cut, as the kernel does, so that a cut inside a character drops it
        // and shows no replacement character for it.
        let text = String::from_utf8_lossy(bytes);
        BoundedGitOutput::new(char_cut(&text, cap), truncated || bytes.len() > cap)
    }

    fn redact_text(&self, _text: &str) -> Option<String> {
        None
    }

    fn redact_object_keys(&self, keys: &[String]) -> Result<Vec<String>, String> {
        Ok(keys.to_vec())
    }
}

/// The start of `text`, at most `cut` bytes, on a character boundary.
pub(crate) fn char_cut(text: &str, cut: usize) -> &str {
    let mut end = cut.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// `text` with the held secrets that the redactor finds replaced. The kernel redacts the whole
/// output again. Redacting each part first makes the length that [`Out`] fits to its bound the
/// length that the model gets, and leaves no whole held secret for a later cut to split.
fn clean(redactor: &dyn OutputRedactor, text: String) -> String {
    redactor.redact_text(&text).unwrap_or(text)
}

/// The start of `text`, at most `cut` bytes, on a character boundary, as the redactor cuts it.
/// The redactor sees up to its lookahead of `text` past `cut`, so it hides a held secret that the
/// cut would split, and it never shows a byte past `cut`. `more` says that something follows
/// `text`, so that the redactor also hides the start of a held secret that ends what it sees.
pub(crate) fn cut_text(
    redactor: &dyn OutputRedactor,
    text: &str,
    cut: usize,
    more: bool,
) -> String {
    let mut seen = text
        .len()
        .min(cut.saturating_add(redactor.lookahead_bytes()));
    // The redactor sees whole characters, so it drops the one that the cut splits instead of
    // showing a replacement character for its first bytes.
    while !text.is_char_boundary(seen) {
        seen += 1;
    }
    redactor
        .finalize_bounded(&text.as_bytes()[..seen], cut, more || seen < text.len())
        .text
}

/// The length of the marker that the kernel's redactor puts in place of a held secret.
const MARKER_LEN: usize = "[REDACTED]".len();

/// A name as the output shows it. `shared-syntax` cuts a name longer than [`MAX_NAME_CHARS`]
/// characters to that many and ends it in `...`, and the rest of the name is gone. The redactor
/// makes that cut again, with nothing to look at past it, so it hides the start of a held secret
/// that ends the name. A held secret can be shorter than its marker, and a name can hold many of
/// them, so the cut leaves room for a marker in place of every byte. The name has no bytes past
/// the cut, so the room shows nothing else.
pub(crate) fn shown_name<'a>(redactor: &dyn OutputRedactor, name: &'a str) -> Cow<'a, str> {
    match name.strip_suffix("...") {
        Some(kept) if kept.chars().count() == MAX_NAME_CHARS => {
            let cut = cut_text(redactor, kept, kept.len() * MARKER_LEN, true);
            Cow::Owned(format!("{cut}..."))
        }
        _ => Cow::Borrowed(name),
    }
}

/// What an output entry holds, for the note that says what did not fit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Entry {
    /// The heading of the call paths, with the pairs that have none.
    PathSummary,
    Path,
    /// The line that opens the results of one name and counts its definitions.
    NameHeading,
    Definition,
    MoreDefinitions,
    Callers,
}

impl Entry {
    /// The noun that the closing note uses for this entry, singular and plural. The match names
    /// every variant, so a new variant does not compile until it has its words.
    pub(crate) fn label(self) -> (&'static str, &'static str) {
        match self {
            Entry::PathSummary => ("call path summary", "call path summaries"),
            Entry::Path => ("call path", "call paths"),
            Entry::NameHeading => ("name heading", "name headings"),
            Entry::Definition => ("definition", "definitions"),
            Entry::MoreDefinitions => ("list of more definitions", "lists of more definitions"),
            Entry::Callers => ("list of callers", "lists of callers"),
        }
    }
}

/// Builds the output from whole entries that fit in `bound` bytes. Once one entry does not fit,
/// every later entry is left out too, and a closing note says what is missing: how many entries
/// of each kind, and the names whose results lost an entry. When the note does not fit, `finish`
/// takes back whole entries from the end until it does. The header, each entry and the note are
/// redacted before they are measured, and both cuts in `finish` go through [`cut_text`].
pub(crate) struct Out<'a> {
    names: &'a [String],
    text: String,
    bound: usize,
    /// Where each entry starts in `text`, with its kind and the position of its name.
    shown: Vec<(usize, Entry, Option<usize>)>,
    /// The entries left out, in output order, with the position of each one's name.
    left_out: Vec<(Entry, Option<usize>)>,
    pub(crate) full: bool,
    redactor: &'a dyn OutputRedactor,
    /// The first entry that did not fit: what the redactor looks at past the end of the entries
    /// shown.
    next: String,
}

impl<'a> Out<'a> {
    pub(crate) fn new(
        bound: usize,
        names: &'a [String],
        header: String,
        redactor: &'a dyn OutputRedactor,
    ) -> Out<'a> {
        Out {
            names,
            text: clean(redactor, header),
            bound,
            shown: Vec::new(),
            left_out: Vec::new(),
            full: false,
            redactor,
            next: String::new(),
        }
    }

    /// Adds the entry that `make` formats, if it fits. `make` runs only while the output has
    /// room, so entries that cannot fit cost nothing to format. `name` is the position of the
    /// queried name that the entry belongs to, if any.
    pub(crate) fn push(&mut self, kind: Entry, name: Option<usize>, make: impl FnOnce() -> String) {
        if !self.full {
            let entry = clean(self.redactor, make());
            if self.text.len() + entry.len() <= self.bound {
                self.shown.push((self.text.len(), kind, name));
                self.text.push_str(&entry);
                return;
            }
            self.full = true;
            self.next = entry;
        }
        self.left_out.push((kind, name));
    }

    pub(crate) fn finish(mut self) -> String {
        if !self.full {
            return self.text;
        }
        // The entries left out, in output order, as far as they were formatted.
        let mut after = std::mem::take(&mut self.next);
        let mut note = clean(
            self.redactor,
            closing_note(self.bound, self.names, &self.left_out),
        );
        while self.text.len() + note.len() > self.bound {
            let Some((start, kind, name)) = self.shown.pop() else {
                break;
            };
            let entry = self.text.split_off(start);
            after = entry + &after;
            self.left_out.insert(0, (kind, name));
            note = clean(
                self.redactor,
                closing_note(self.bound, self.names, &self.left_out),
            );
        }
        // The entries shown end here, and the redactor sees the entries left out past the cut.
        let end = self.text.len();
        self.text.push_str(&after);
        let mut text = cut_text(self.redactor, &self.text, end, true);
        text.push_str(&note);
        // Only a bound too small for the header and the note gets here; cut to fit.
        if text.len() > self.bound {
            text = cut_text(self.redactor, &text, self.bound, false);
        }
        text
    }
}

/// The note that ends a full output: how many entries of each kind it left out, in output
/// order, and the names whose results lost an entry.
pub(crate) fn closing_note(
    bound: usize,
    names: &[String],
    left_out: &[(Entry, Option<usize>)],
) -> String {
    let mut kinds: Vec<(Entry, usize)> = Vec::new();
    for &(kind, _) in left_out {
        match kinds.iter_mut().find(|(seen, _)| *seen == kind) {
            Some((_, n)) => *n += 1,
            None => kinds.push((kind, 1)),
        }
    }
    let parts: Vec<String> = kinds
        .into_iter()
        .map(|(kind, n)| {
            let (one, many) = kind.label();
            count(n, one, many)
        })
        .collect();
    let mut cut: Vec<usize> = left_out.iter().filter_map(|&(_, name)| name).collect();
    cut.sort_unstable();
    cut.dedup();
    let cut: Vec<String> = cut
        .into_iter()
        .map(|name| format!("`{}`", names[name]))
        .collect();
    let by_name = if cut.is_empty() {
        String::new()
    } else {
        format!(" Names with results left out: {}.", cut.join(", "))
    };
    format!(
        "[The output stops at its {bound}-byte bound. Left out: {}.{by_name} Ask for fewer \
         names, or narrow them with `path`.]\n",
        parts.join(", ")
    )
}
