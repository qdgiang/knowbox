use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, Write};

use anyhow::{Context, Result, ensure};
use serde::Serialize;

use super::super::history::{Image, head, read_cmd};
use super::super::process::{command, run_with_input};
use super::super::{GitRepo, discover, run};
use super::worktree::pending;
use super::{ReadError, Row, labels, log, reachable, row, shallow, valid_oid, visible};
use crate::config::KbRoot;

pub(super) const IMAGE_LIMIT: u64 = 16 * 1024 * 1024;

#[derive(Debug, Serialize)]
pub(crate) struct Detail {
    #[serde(flatten)]
    row: Row,
    before: Option<Content>,
    after: Option<Content>,
    patch: Option<String>,
}

#[derive(Debug, Serialize)]
struct Content {
    state: ContentState,
    path: String,
    content_id: String,
    size: Option<u64>,
    text: Option<String>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ContentState {
    Text,
    Binary,
    TooLarge,
    Missing,
}

pub(super) struct Blob {
    pub(super) size: Option<u64>,
    pub(super) bytes: Option<Vec<u8>>,
}

pub(super) fn read_blobs(
    repo: &GitRepo<'_>,
    ids: &BTreeSet<&str>,
    limit: u64,
) -> Result<BTreeMap<String, Blob>> {
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut input = tempfile::tempfile()?;
    let mut contents = tempfile::tempfile()?;
    for id in ids {
        writeln!(input, "{id}")?;
    }
    input.rewind()?;
    let data = run_with_input(
        read_cmd(repo).args(["cat-file", "--batch-check"]),
        "cat-file",
        input.into(),
    )?
    .checked()?;
    let mut lines = std::str::from_utf8(&data)?.lines();
    let mut result = BTreeMap::new();
    let mut reads = Vec::new();
    for id in ids {
        let line = lines.next().context("truncated Git blob list")?;
        let size = blob_size(id, line)?;
        if let Some(size) = size.filter(|&size| size <= limit) {
            writeln!(contents, "{id}")?;
            reads.push((id, size));
        }
        result.insert((*id).to_owned(), Blob { size, bytes: None });
    }
    ensure!(
        lines.next().is_none(),
        "unexpected data after Git blob list"
    );
    if reads.is_empty() {
        return Ok(result);
    }
    contents.rewind()?;
    let file = run_with_input(
        read_cmd(repo).args(["cat-file", "--batch"]),
        "cat-file",
        contents.into(),
    )?
    .checked_file()?;
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    for (id, size) in reads {
        line.clear();
        reader.read_line(&mut line)?;
        let reported = blob_size(id, line.trim_end())?;
        let blob = result.get_mut(*id).context("missing Git blob descriptor")?;
        if reported.is_none() {
            blob.size = None;
            continue;
        }
        ensure!(reported == Some(size), "Git blob size changed");
        let mut bytes = vec![0; usize::try_from(size)?];
        reader.read_exact(&mut bytes)?;
        let mut separator = [0];
        reader.read_exact(&mut separator)?;
        ensure!(separator == *b"\n", "missing Git blob separator");
        blob.bytes = Some(bytes);
    }
    ensure!(
        reader.fill_buf()?.is_empty(),
        "unexpected data after Git blobs"
    );
    Ok(result)
}

fn blob_size(id: &str, line: &str) -> Result<Option<u64>> {
    let mut fields = line.split_ascii_whitespace();
    match (fields.next(), fields.next(), fields.next(), fields.next()) {
        (Some(found), Some("blob"), Some(size), None) if found == id => Ok(Some(size.parse()?)),
        (Some(found), Some("missing"), None, None) if found == id => Ok(None),
        _ => anyhow::bail!("invalid Git blob descriptor"),
    }
}

pub(crate) fn detail(root: &KbRoot, path: &str, revision: &str) -> Result<Detail> {
    let working = revision.strip_prefix("worktree:");
    ensure!(
        visible(path) && valid_oid(working.unwrap_or(revision)),
        ReadError::Selection
    );
    let repo = discover(root)?.context(ReadError::NotFound)?;
    let (row, change, live) = if working.is_some() {
        let (head, changes) = pending(&repo)?;
        let pending = changes
            .into_iter()
            .find(|item| item.row.path == path && item.row.revision == revision)
            .context(ReadError::NotFound)?;
        let live = pending.live_content(&repo, head.as_deref())?;
        (pending.row, pending.change, live)
    } else {
        let current = head(&repo)?;
        ensure!(
            reachable(&repo, current.as_deref(), revision)?,
            ReadError::NotFound
        );
        let item = log(&repo, revision, 0, 1)?
            .pop()
            .context(ReadError::NotFound)?;
        ensure!(
            !item.commit.parents.is_empty() || !shallow(&repo)?,
            ReadError::NotFound
        );
        let change = item
            .changes
            .into_iter()
            .find(|change| {
                change
                    .after
                    .as_ref()
                    .or(change.before.as_ref())
                    .is_some_and(|image| image.path == path)
            })
            .context(ReadError::NotFound)?;
        (
            row(&change, revision.to_owned(), Some(item.commit.time), false)?,
            change,
            None,
        )
    };
    let ids = change
        .before
        .iter()
        .chain(change.after.iter().filter(|_| live.is_none()))
        .map(|image| image.oid.as_str())
        .collect();
    let files = read_blobs(&repo, &ids, IMAGE_LIMIT)?;
    let before = change
        .before
        .map(|image| content(image, &files, None))
        .transpose()?;
    let after = change
        .after
        .map(|image| content(image, &files, live))
        .transpose()?;
    let patch = patch(before.as_ref(), after.as_ref())?;
    let mut row = row;
    let selected = after.as_ref().or(before.as_ref());
    row.labels = selected
        .and_then(|content| content.text.as_deref())
        .map(|text| labels(text.as_bytes()))
        .unwrap_or_default();
    Ok(Detail {
        row,
        before,
        after,
        patch,
    })
}

fn content(image: Image, files: &BTreeMap<String, Blob>, live: Option<Blob>) -> Result<Content> {
    let blob = live
        .as_ref()
        .or_else(|| files.get(&image.oid))
        .context("missing change content")?;
    let (state, text) = match &blob.bytes {
        Some(bytes) => match std::str::from_utf8(bytes) {
            Ok(text) if !text.contains('\0') => (ContentState::Text, Some(text.to_owned())),
            _ => (ContentState::Binary, None),
        },
        None if blob.size.is_some() => (ContentState::TooLarge, None),
        None => (ContentState::Missing, None),
    };
    Ok(Content {
        state,
        path: image.path,
        content_id: image.oid,
        size: blob.size,
        text,
    })
}

fn patch(before: Option<&Content>, after: Option<&Content>) -> Result<Option<String>> {
    if before
        .into_iter()
        .chain(after)
        .any(|image| image.state != ContentState::Text)
    {
        return Ok(None);
    }
    let before_text = before
        .and_then(|image| image.text.as_deref())
        .unwrap_or_default();
    let after_text = after
        .and_then(|image| image.text.as_deref())
        .unwrap_or_default();
    if before_text == after_text {
        return Ok(Some(String::new()));
    }
    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join("before"), before_text)?;
    fs::write(dir.path().join("after"), after_text)?;
    let data = run(
        command(dir.path()).args([
            "diff",
            "--no-index",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--no-relative",
            "--no-indent-heuristic",
            "--diff-algorithm=myers",
            "--text",
            "--unified=3",
            "--",
            "before",
            "after",
        ]),
        "diff",
    )?
    .difference()?;
    let data = std::str::from_utf8(&data)?;
    let offset = data.find("\n@@ ").context("missing Git patch hunk")?;
    let name = |image: Option<&Content>, prefix: &str| {
        image.map_or_else(
            || "/dev/null".to_owned(),
            |image| format!("{prefix}{}", image.path),
        )
    };
    Ok(Some(format!(
        "--- {}\n+++ {}{}",
        name(before, "a/"),
        name(after, "b/"),
        &data[offset..]
    )))
}

impl Detail {
    pub(crate) fn render(&self, out: &mut impl Write) -> Result<()> {
        writeln!(
            out,
            "{:?} {:?} at {}",
            self.row.kind, self.row.path, self.row.revision
        )?;
        match &self.patch {
            Some(patch) if !patch.is_empty() => write!(out, "{patch}")?,
            Some(_) => writeln!(out, "No text differences")?,
            None => {
                for (side, image) in [("Before", &self.before), ("After", &self.after)] {
                    if let Some(image) = image {
                        writeln!(out, "{side} {:?}: {:?}", image.path, image.state)?;
                    }
                }
            }
        }
        Ok(())
    }
}
