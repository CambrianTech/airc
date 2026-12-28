//! Which of a repository's pull requests are merged, asked in one request.
//!
//! A board follows its pull requests, and a pull request can be merged by something other than
//! airc's own merge (the GitHub page, a raw `gh pr merge`). Asking one request per pull request
//! spends the account's budget in a single pass over a board (the M5, 2026-12-28: 107 Review cards
//! with a linked pull request, 31 of them merged, against a budget of 30 requests a minute), so
//! the question is one GraphQL document with one alias per pull request.

use std::collections::BTreeMap;

use serde::Deserialize;

use super::{parse_iso_timestamp_ms, GhError};

/// The pull requests of one repository to ask about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrsMergedArgs {
    /// `owner/name`.
    pub repo: String,
    pub numbers: Vec<u64>,
}

/// One pull request GitHub reports merged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedPr {
    pub number: u64,
    /// The head commit of the pull request's branch.
    pub head_sha: String,
    /// GitHub's `mergedAt`.
    pub merged_at_ms: u64,
}

/// The GraphQL document asking whether each of `args.numbers` is merged.
///
/// The repository's two names are written into the document, so they are held to the characters
/// GitHub allows in them; anything else is refused, never escaped.
pub fn merged_prs_query(args: &PrsMergedArgs) -> Result<String, GhError> {
    let named = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    let (owner, name) = args
        .repo
        .split_once('/')
        .filter(|(owner, name)| named(owner) && named(name))
        .ok_or_else(|| {
            GhError::OutputParse(format!("repository `{}` is not owner/name", args.repo))
        })?;
    if args.numbers.is_empty() {
        return Err(GhError::OutputParse(
            "no pull request to ask about".to_string(),
        ));
    }
    let mut asked = String::new();
    for number in &args.numbers {
        asked.push_str(&format!(
            " p{number}: pullRequest(number: {number}) {{ number merged mergedAt headRefOid }}"
        ));
    }
    Ok(format!(
        "query {{ repository(owner: \"{owner}\", name: \"{name}\") {{{asked} }} }}"
    ))
}

/// GitHub's answer to [`merged_prs_query`].
#[derive(Debug, Deserialize)]
pub struct MergedAnswer {
    data: Option<MergedData>,
}

#[derive(Debug, Deserialize)]
struct MergedData {
    repository: Option<BTreeMap<String, Option<AskedPr>>>,
}

#[derive(Debug, Deserialize)]
struct AskedPr {
    number: u64,
    merged: bool,
    #[serde(rename = "mergedAt")]
    merged_at: Option<String>,
    #[serde(rename = "headRefOid")]
    head_ref_oid: String,
}

impl MergedAnswer {
    /// The pull requests the answer reports merged. One GitHub did not answer for (a number that
    /// names no pull request comes back null beside an error) is absent: unknown, never "not
    /// merged". So is one whose merge time cannot be read. An answer with no repository at all is a
    /// failure, not an empty list.
    pub fn merged(self) -> Result<Vec<MergedPr>, GhError> {
        let asked = self.data.and_then(|data| data.repository).ok_or_else(|| {
            GhError::OutputParse("the merged-pull-request answer names no repository".into())
        })?;
        Ok(asked
            .into_values()
            .flatten()
            .filter(|pr| pr.merged)
            .filter_map(|pr| {
                Some(MergedPr {
                    number: pr.number,
                    head_sha: pr.head_ref_oid,
                    merged_at_ms: parse_iso_timestamp_ms(pr.merged_at.as_deref()?)?,
                })
            })
            .collect())
    }
}

/// Decode the bytes of GitHub's answer (`gh api graphql` prints it) into the merged pull requests.
pub fn parse_merged_prs(answer: &[u8]) -> Result<Vec<MergedPr>, GhError> {
    serde_json::from_slice::<MergedAnswer>(answer)
        .map_err(|refused| GhError::OutputParse(format!("merged pull requests: {refused}")))?
        .merged()
}
