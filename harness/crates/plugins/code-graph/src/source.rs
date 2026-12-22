use std::time::Instant;

use plugin_api::{OutputRedactor, RepoFiles, RepoPath, RepoReadError};

use crate::graph::RepoIndex;
use crate::out::char_cut;
use crate::{MAX_EXCERPT_BYTES, MAX_FILE_BYTES, MAX_SHOWN_SOURCE_BYTES};

/// A line from `split_inclusive('\n')` as `read` shows it: without its `\n`, and without a `\r`
/// just before that `\n`.
fn line_text(line: &str) -> &str {
    match line.strip_suffix('\n') {
        Some(line) => line.strip_suffix('\r').unwrap_or(line),
        None => line,
    }
}

/// The lines of `text` numbered from `start` as `read` splits and numbers them, and the number
/// after the last one.
pub(crate) fn numbered_lines(text: &str, start: usize) -> (String, usize) {
    let mut out = String::new();
    let mut next = start;
    for line in text.split_inclusive('\n') {
        out.push_str(&format!("{next}: {}\n", line_text(line)));
        next += 1;
    }
    (out, next)
}

/// What a query keeps of the file of one shown definition.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Excerpt {
    /// The definition from the start of its first line, then up to the redactor's lookahead of
    /// the file after it.
    pub(crate) bytes: Vec<u8>,
    /// How many of `bytes` the definition shows: at most [`MAX_EXCERPT_BYTES`], and never past
    /// its last line. The rest is lookahead.
    pub(crate) kept: usize,
    /// The definition goes on past the kept bytes.
    pub(crate) cut: bool,
    /// The file goes on past `bytes`.
    pub(crate) more: bool,
}

/// Lines `start..=end` of `bytes`, counted from 1: at most [`MAX_EXCERPT_BYTES`] of them, then
/// up to `lookahead` bytes of the file after them.
pub(crate) fn excerpt(bytes: &[u8], start: usize, end: usize, lookahead: usize) -> Excerpt {
    let mut lines = bytes.split_inclusive(|&byte| byte == b'\n');
    let skipped: usize = lines
        .by_ref()
        .take(start.saturating_sub(1))
        .map(<[u8]>::len)
        .sum();
    let mut length = 0;
    let mut cut = false;
    for line in lines.take((end + 1).saturating_sub(start)) {
        length += line.len();
        if length > MAX_EXCERPT_BYTES {
            cut = true;
            break;
        }
    }
    let kept = length.min(MAX_EXCERPT_BYTES);
    let stop = bytes.len().min(skipped + kept + lookahead);
    Excerpt {
        bytes: bytes[skipped..stop].to_vec(),
        kept,
        cut,
        more: stop < bytes.len(),
    }
}

/// `bytes` decoded as [`String::from_utf8_lossy`] decodes them, and how many bytes of that text
/// come from `bytes[..raw]`, stopping before a character that `raw` splits.
pub(crate) fn decode(bytes: &[u8], raw: usize) -> (String, usize) {
    let mut text = String::with_capacity(bytes.len());
    let mut kept = None;
    let mut at = 0;
    for chunk in bytes.utf8_chunks() {
        let valid = chunk.valid();
        if kept.is_none() && raw <= at + valid.len() {
            let mut end = raw - at;
            while !valid.is_char_boundary(end) {
                end -= 1;
            }
            kept = Some(text.len() + end);
        }
        text.push_str(valid);
        at += valid.len();
        let invalid = chunk.invalid();
        if !invalid.is_empty() {
            if kept.is_none() && raw < at + invalid.len() {
                kept = Some(text.len());
            }
            text.push(char::REPLACEMENT_CHARACTER);
            at += invalid.len();
        }
    }
    let kept = kept.unwrap_or(text.len());
    (text, kept)
}

/// The note after the start of a first line that is cut.
fn cut_inside_note(start: usize, end: usize) -> String {
    format!(
        " [line cut]\n[source cut inside line {start} of {start}-{end}: `read` with offset {start} \
         shows that line and the rest]\n"
    )
}

/// The note after the last line shown, when lines are left out.
fn cut_after_note(last: usize, start: usize, end: usize) -> String {
    format!(
        "[source cut after line {last} of {start}-{end}: `read` with offset {} shows the rest]\n",
        last + 1
    )
}

/// The source of the definition on lines `start..=end`, numbered as `read` numbers lines, from
/// the bytes that [`excerpt`] keeps: at most [`MAX_SHOWN_SOURCE_BYTES`], and a note that says
/// where `read` goes on when it cuts. The redactor redacts the kept bytes, seeing the lookahead
/// past them, and makes each later cut too. Redaction keeps every line break but can make a line
/// longer or shorter. Longer, the kept text can lose its end at the redactor's bound. Shorter, a
/// cut excerpt can fit under [`MAX_SHOWN_SOURCE_BYTES`] before it reaches its partial last line.
/// So only whole lines are numbered, and a note sends `read` to the first line not shown.
pub(crate) fn source_text(
    excerpt: &Excerpt,
    start: usize,
    end: usize,
    redactor: &dyn OutputRedactor,
) -> String {
    if excerpt.kept == 0 {
        return String::new();
    }
    let (mut decoded, mut kept) = decode(&excerpt.bytes, excerpt.kept);
    // A definition that ends the file without a line break gets one, so that the whole
    // definition always ends in a line break.
    if !excerpt.cut && kept == decoded.len() && !decoded.is_empty() && !decoded.ends_with('\n') {
        decoded.push('\n');
        kept += 1;
    }
    let text = redactor
        .finalize_bounded(decoded.as_bytes(), kept, excerpt.more)
        .text;
    // The redactor keeps every line break and shows nothing past `kept`. So the text is the whole
    // definition exactly when it still ends in a line break and has every line break.
    let line_breaks = |text: &str| text.bytes().filter(|&byte| byte == b'\n').count();
    let whole =
        !excerpt.cut && text.ends_with('\n') && line_breaks(&text) == line_breaks(&decoded[..kept]);
    // The whole lines that fit: `fit` bytes of `text`, up to line `next`.
    let mut fit = 0;
    let mut size = 0;
    let mut next = start;
    for line in text.split_inclusive('\n') {
        if !line.ends_with('\n') {
            break;
        }
        let numbered = format!("{next}: ").len() + line_text(line).len() + 1;
        if size + numbered > MAX_SHOWN_SOURCE_BYTES {
            break;
        }
        size += numbered;
        fit += line.len();
        next += 1;
    }
    if whole && fit == text.len() {
        return numbered_lines(&text, start).0;
    }
    if next == start {
        // The first line does not fit or is not whole. Show its start, and send `read` back to
        // that line.
        let prefix = format!("{start}: ");
        let first = line_text(text.split_inclusive('\n').next().unwrap_or_default());
        let room = MAX_SHOWN_SOURCE_BYTES.saturating_sub(prefix.len());
        // The redactor has seen past every byte of `text`, so this cut needs none.
        let shown = char_cut(first, room);
        return format!("{prefix}{shown}{}", cut_inside_note(start, end));
    }
    // `fit` ends a line, and the redactor has seen past it, so this cut needs none.
    let (mut out, next) = numbered_lines(&text[..fit], start);
    out.push_str(&cut_after_note(next - 1, start, end));
    out
}

/// What [`read_excerpts`] gives for one definition: its excerpt, or why it cannot be read.
pub(crate) type Source = Result<Excerpt, String>;

/// The excerpt of each definition in `shown`, in order, with `lookahead` bytes after it. Reads
/// their files in one batch and keeps only the excerpts, so no file body outlives the call.
pub(crate) fn read_excerpts(
    repo: &dyn RepoFiles,
    index: &RepoIndex,
    shown: &[u32],
    deadline: Instant,
    lookahead: usize,
) -> Vec<Source> {
    let mut files: Vec<u32> = shown
        .iter()
        .map(|&id| index.definitions[id as usize].file)
        .collect();
    files.sort_unstable();
    files.dedup();
    let paths: Vec<RepoPath> = files.iter().map(|&file| index.path(file).clone()).collect();
    let left = deadline.saturating_duration_since(Instant::now());
    let results = if left.is_zero() {
        Err(RepoReadError::TimedOut)
    } else {
        repo.read_files_batch(&paths, MAX_FILE_BYTES, left)
    };
    shown
        .iter()
        .map(|&id| {
            let definition = &index.definitions[id as usize];
            let results = results.as_ref().map_err(ToString::to_string)?;
            let result = files
                .binary_search(&definition.file)
                .ok()
                .and_then(|position| results.get(position));
            match result {
                Some(Ok(Some(bytes))) => Ok(excerpt(
                    bytes,
                    definition.start_line as usize,
                    definition.end_line as usize,
                    lookahead,
                )),
                Some(Ok(None)) => Err("the file is no longer in the tree".to_string()),
                Some(Err(err)) => Err(err.to_string()),
                None => Err("the read returned no result".to_string()),
            }
        })
        .collect()
}
