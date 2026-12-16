//! A document larger than GitHub serves whole travels as numbered parts and is reassembled only
//! when every part is present.
//!
//! GitHub's REST API returns a gist file's content in full only up to 1 MB; past that the file
//! comes back `truncated` (REST "Get a gist", 2022-11-28). A document over that size is written as
//! `<name>.part-<i>-of-<n>`, each part at most [`PART_BYTES`], and the reader joins the parts in
//! order. Each part names the total, so a missing part is detected, never read as a short
//! document. Splitting and joining live here once; adapters only move the files.

use std::collections::BTreeMap;

/// The largest content GitHub serves untruncated in one gist file: 1 MB (REST "Get a gist").
pub const PART_BYTES: usize = 1_000_000;

const PART_MARKER: &str = ".part-";

/// The files that carry `content` under the logical name `name`: `name` itself when it fits in
/// one file, otherwise its numbered parts. Parts split on UTF-8 boundaries.
pub fn split(name: &str, content: &str) -> Vec<(String, String)> {
    if content.len() <= PART_BYTES {
        return vec![(name.to_string(), content.to_string())];
    }
    let mut chunks = Vec::new();
    let mut rest = content;
    while !rest.is_empty() {
        let mut end = rest.len().min(PART_BYTES);
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        let (chunk, tail) = rest.split_at(end);
        chunks.push(chunk);
        rest = tail;
    }
    let total = chunks.len();
    chunks
        .into_iter()
        .enumerate()
        .map(|(index, chunk)| (part_name(name, index + 1, total), chunk.to_string()))
        .collect()
}

/// A gist's files as documents: complete documents by logical name, and the logical names whose
/// parts are not all present.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Assembled {
    pub documents: BTreeMap<String, String>,
    pub incomplete: Vec<String>,
}

/// Join each logical document from the files that carry it.
pub fn assemble(files: BTreeMap<String, String>) -> Assembled {
    let mut whole = BTreeMap::new();
    let mut parted: BTreeMap<String, (usize, BTreeMap<usize, String>)> = BTreeMap::new();
    let mut inconsistent: Vec<String> = Vec::new();
    for (filename, content) in files {
        match parse_part(&filename) {
            Some(Part {
                logical,
                index,
                total,
            }) => {
                let entry = parted
                    .entry(logical.clone())
                    .or_insert_with(|| (total, BTreeMap::new()));
                if entry.0 != total {
                    inconsistent.push(logical);
                    continue;
                }
                entry.1.insert(index, content);
            }
            None => {
                whole.insert(filename, content);
            }
        }
    }
    let mut assembled = Assembled {
        documents: whole,
        incomplete: Vec::new(),
    };
    for (logical, (total, parts)) in parted {
        if inconsistent.contains(&logical) || parts.len() != total {
            assembled.incomplete.push(logical);
            continue;
        }
        assembled
            .documents
            .insert(logical, parts.into_values().collect());
    }
    assembled
}

/// The logical document a stored file belongs to.
pub fn logical_name(filename: &str) -> String {
    match parse_part(filename) {
        Some(part) => part.logical,
        None => filename.to_string(),
    }
}

/// Of a gist's `existing` file names, those carrying `logical` that `written` does not replace:
/// what a write deletes so no stale part outlives the document.
pub fn stale<'a>(
    existing: impl IntoIterator<Item = &'a str>,
    logical: &str,
    written: &[(String, String)],
) -> Vec<String> {
    existing
        .into_iter()
        .filter(|name| logical_name(name) == logical)
        .filter(|name| !written.iter().any(|(written, _)| written == name))
        .map(str::to_string)
        .collect()
}

struct Part {
    logical: String,
    index: usize,
    total: usize,
}

fn part_name(name: &str, index: usize, total: usize) -> String {
    format!("{name}{PART_MARKER}{index}-of-{total}")
}

fn parse_part(filename: &str) -> Option<Part> {
    let at = filename.rfind(PART_MARKER)?;
    let (index, total) = filename[at + PART_MARKER.len()..].split_once("-of-")?;
    let index: usize = index.parse().ok()?;
    let total: usize = total.parse().ok()?;
    if index == 0 || index > total {
        return None;
    }
    Some(Part {
        logical: filename[..at].to_string(),
        index,
        total,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // what this catches: a document over GitHub's untruncated size written as one file (served
    // truncated) or reassembled out of order, or split inside a UTF-8 character.
    #[test]
    fn a_large_document_round_trips_through_its_parts() {
        // One ASCII byte, then 2-byte characters: every PART_BYTES boundary falls mid-character.
        let content = format!("a{}", "é".repeat(PART_BYTES));
        let parts = split("reg.json", &content);
        assert_eq!(parts.len(), 3);
        assert!(parts.iter().all(|(_, chunk)| chunk.len() <= PART_BYTES));
        assert_eq!(parts[0].0, "reg.json.part-1-of-3");
        let assembled = assemble(parts.into_iter().rev().collect());
        assert!(assembled.incomplete.is_empty());
        assert_eq!(assembled.documents["reg.json"], content);
    }

    // what this catches: a document that fits gaining a part suffix (renaming every reader's
    // file), and a missing part read as a short document instead of an incomplete one.
    #[test]
    fn a_small_document_is_one_file_and_a_missing_part_is_incomplete() {
        assert_eq!(
            split("reg.json", "{}"),
            vec![("reg.json".to_string(), "{}".to_string())]
        );
        let mut parts: BTreeMap<String, String> = split("reg.json", &"x".repeat(PART_BYTES + 1))
            .into_iter()
            .collect();
        parts.remove("reg.json.part-2-of-2");
        let assembled = assemble(parts);
        assert_eq!(assembled.incomplete, vec!["reg.json"]);
        assert!(assembled.documents.is_empty());
    }

    // what this catches: a document that shrinks leaving its old parts behind, so the gist grows
    // without bound and a reader meets two part sets.
    #[test]
    fn a_rewrite_deletes_the_parts_it_no_longer_writes() {
        let existing = [
            "reg.json.part-1-of-3",
            "reg.json.part-2-of-3",
            "reg.json.part-3-of-3",
            "other.json",
        ];
        let written = split("reg.json", "{}");
        let mut gone = stale(existing, "reg.json", &written);
        gone.sort();
        assert_eq!(
            gone,
            vec![
                "reg.json.part-1-of-3",
                "reg.json.part-2-of-3",
                "reg.json.part-3-of-3"
            ]
        );
    }
}
