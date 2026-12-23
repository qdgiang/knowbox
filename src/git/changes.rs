mod contents;
mod worktree;

use std::collections::BTreeSet;
use std::fmt::{self, Write as _};
use std::io::Write;

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use sha1::{Digest, Sha1};
use thiserror::Error;

use super::history::{Change, DIFF_ARGS, FORMAT, Revision, head, oid, parse_revisions, read_cmd};
use super::{GitRepo, discover, run, strip_lf};
use crate::{config::KbRoot, notes};

pub(crate) use self::contents::detail;
use self::contents::read_blobs;
pub(crate) use self::worktree::revision;
use self::worktree::{pending, pending_digest};

const PAGE_SIZE: usize = 50;
const COMMIT_BATCH: usize = 64;
const PROJECT_LIMIT: u64 = 512 * 1024;

#[derive(Debug, Error)]
pub(crate) enum ReadError {
    #[error("invalid changes cursor")]
    Cursor,
    #[error("baseline must be a full Git revision or unborn")]
    Baseline,
    #[error("invalid file path or revision")]
    Selection,
    #[error("the change feed moved; reload the first page")]
    Moved,
    #[error("file change not found at this revision")]
    NotFound,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    NoGit,
    Unborn,
    Head,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Added,
    Modified,
    Deleted,
    Renamed,
}

#[derive(Debug, Serialize)]
pub(crate) struct Page {
    library: String,
    head: Option<String>,
    state: State,
    changes: Vec<Row>,
    next_cursor: Option<String>,
    more_new: bool,
    baseline_available: bool,
    shallow: bool,
}

#[derive(Clone, Debug, Serialize)]
struct Row {
    path: String,
    previous_path: Option<String>,
    revision: String,
    kind: Kind,
    time: Option<String>,
    #[serde(flatten)]
    labels: Labels,
    content_id: String,
    is_new: bool,
}

#[derive(Default)]
struct Position {
    skip: usize,
    offset: usize,
    pending: Option<PendingPosition>,
}

struct PendingPosition {
    digest: String,
    offset: usize,
}

struct Cursor<'a> {
    head: Option<&'a str>,
    position: Position,
}

impl<'a> Cursor<'a> {
    fn parse(value: &'a str) -> Result<Self, ReadError> {
        let fields: Vec<_> = value.split(':').collect();
        let [head, skip, offset, rest @ ..] = fields.as_slice() else {
            return Err(ReadError::Cursor);
        };
        let head = match *head {
            "unborn" => None,
            id if valid_oid(id) => Some(id),
            _ => return Err(ReadError::Cursor),
        };
        let number = |n: &str| {
            let number = n.parse::<i32>().map_err(|_| ReadError::Cursor)?;
            usize::try_from(number).map_err(|_| ReadError::Cursor)
        };
        let skip = number(skip)?;
        let offset = number(offset)?;
        let pending = match rest {
            [] if head.is_some() => None,
            [digest, pending] if skip == 0 && offset == 0 && valid_oid(digest) => {
                Some(PendingPosition {
                    digest: (*digest).to_owned(),
                    offset: number(pending)?,
                })
            }
            _ => return Err(ReadError::Cursor),
        };
        Ok(Self {
            head,
            position: Position {
                skip,
                offset,
                pending,
            },
        })
    }

    fn encode(head: Option<&str>, position: &Position) -> String {
        let head = head.unwrap_or("unborn");
        let mut cursor = format!("{head}:{}:{}", position.skip, position.offset);
        if let Some(pending) = &position.pending {
            cursor.push_str(&format!(":{}:{}", pending.digest, pending.offset));
        }
        cursor
    }
}

fn valid_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn visible(path: &str) -> bool {
    if matches!(
        path,
        "index.md" | "log.md" | "SCHEMA.md" | "lint-waivers.md" | "README.md"
    ) {
        return true;
    }
    let Some((directory, relative)) = path.split_once('/') else {
        return false;
    };
    crate::config::SUBDIRS.contains(&directory)
        && relative.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && !part.ends_with(['.', ' '])
                && !part.contains(['\\', ':'])
                && !part.chars().any(char::is_control)
        })
}

pub(crate) fn page(root: &KbRoot, cursor: Option<&str>, since: Option<&str>) -> Result<Page> {
    let cursor = cursor.map(Cursor::parse).transpose()?;
    if since.is_some_and(|value| value != "unborn" && !valid_oid(value)) {
        return Err(ReadError::Baseline.into());
    }
    let library = library_key(root)?;
    let Some(repo) = discover(root)? else {
        ensure!(cursor.is_none(), ReadError::Moved);
        return Ok(Page {
            library,
            state: State::NoGit,
            head: None,
            changes: Vec::new(),
            next_cursor: None,
            more_new: false,
            baseline_available: true,
            shallow: false,
        });
    };
    let (snapshot, working, mut position) = match cursor {
        Some(cursor) if cursor.position.pending.is_none() => {
            let current = head(&repo)?;
            let saved = cursor.head.context(ReadError::Cursor)?;
            ensure!(
                reachable(&repo, current.as_deref(), saved)?,
                ReadError::Moved
            );
            (Some(saved.to_owned()), Vec::new(), cursor.position)
        }
        cursor => {
            let (current, working) = pending(&repo)?;
            let mut position = Position::default();
            if let Some(cursor) = cursor {
                ensure!(cursor.head == current.as_deref(), ReadError::Moved);
                position = cursor.position;
                let saved = position.pending.as_ref().context(ReadError::Cursor)?;
                ensure!(saved.digest == pending_digest(&working)?, ReadError::Moved);
            }
            (current, working, position)
        }
    };
    let state = if snapshot.is_some() {
        State::Head
    } else {
        State::Unborn
    };
    let shallow = shallow(&repo)?;
    let newer = match &snapshot {
        Some(snapshot) => Newer::read(&repo, snapshot, since)?,
        None => Newer::None,
    };
    let start = position.pending.take().map_or(0, |value| value.offset);
    let mut rows = Vec::new();
    let mut candidates = Vec::new();
    for working in working.iter().skip(start).take(PAGE_SIZE) {
        candidates.push(working.row_with_project());
    }
    let pending_end = start + candidates.len();
    let next_cursor;
    let more_new;
    if pending_end < working.len() {
        position.pending = Some(PendingPosition {
            digest: pending_digest(&working)?,
            offset: pending_end,
        });
        next_cursor = Some(Cursor::encode(snapshot.as_deref(), &position));
        more_new = true;
    } else if let Some(snapshot) = &snapshot {
        let next = committed_page(
            &repo,
            snapshot,
            shallow,
            &mut position,
            &newer,
            &mut candidates,
        )?;
        next_cursor = next.then(|| Cursor::encode(Some(snapshot), &position));
        more_new = next && newer.remains(&repo, snapshot, &position)?;
    } else {
        next_cursor = None;
        more_new = false;
    }
    let ids = candidates
        .iter()
        .filter_map(|(_, source)| source.as_deref())
        .collect();
    let blobs = read_blobs(&repo, &ids, PROJECT_LIMIT)?;
    for (mut row, source) in candidates {
        if let Some(bytes) = source
            .and_then(|id| blobs.get(&id))
            .and_then(|blob| blob.bytes.as_deref())
        {
            row.labels = labels(bytes);
        }
        rows.push(row);
    }
    Ok(Page {
        library,
        head: snapshot,
        state,
        changes: rows,
        next_cursor,
        more_new,
        baseline_available: newer.baseline_available(),
        shallow,
    })
}

fn shallow(repo: &GitRepo<'_>) -> Result<bool> {
    let bytes = run(
        read_cmd(repo).args(["rev-parse", "--is-shallow-repository"]),
        "rev-parse",
    )?
    .checked()?;
    Ok(strip_lf(&bytes) == b"true")
}

fn reachable(repo: &GitRepo<'_>, current: Option<&str>, id: &str) -> Result<bool> {
    let Some(current) = current else {
        return Ok(false);
    };
    if current == id {
        return Ok(true);
    }
    if !has_commit(repo, id)? {
        return Ok(false);
    }
    Ok(run(
        read_cmd(repo).args(["merge-base", "--is-ancestor", id, current]),
        "merge-base",
    )?
    .optional()?
    .is_some())
}

fn has_commit(repo: &GitRepo<'_>, id: &str) -> Result<bool> {
    let spec = format!("{id}^{{commit}}");
    let value = run(
        read_cmd(repo).args(["rev-parse", "--verify", "-q", &spec]),
        "rev-parse",
    )?
    .optional()?;
    Ok(value.is_some_and(|value| strip_lf(&value) == id.as_bytes()))
}

#[derive(Default)]
enum Newer {
    #[default]
    None,
    All,
    UnknownBaseline,
    Some(BTreeSet<String>),
}

impl Newer {
    fn read(repo: &GitRepo<'_>, head: &str, since: Option<&str>) -> Result<Self> {
        match since {
            None => Ok(Self::None),
            Some(since) if since == head => Ok(Self::None),
            Some("unborn") => Ok(Self::All),
            Some(since) if !has_commit(repo, since)? => Ok(Self::UnknownBaseline),
            Some(since) => {
                let older = format!("^{since}");
                let bytes = run(
                    read_cmd(repo).args(["rev-list", head, &older, "--"]),
                    "rev-list",
                )?
                .checked()?;
                Ok(Self::Some(
                    bytes
                        .split(|&byte| byte == b'\n')
                        .filter(|id| !id.is_empty())
                        .map(oid)
                        .collect::<Result<_>>()?,
                ))
            }
        }
    }

    fn includes(&self, revision: &str) -> bool {
        match self {
            Self::None => false,
            Self::All | Self::UnknownBaseline => true,
            Self::Some(ids) => ids.contains(revision),
        }
    }

    fn baseline_available(&self) -> bool {
        !matches!(self, Self::UnknownBaseline)
    }

    fn remains(&self, repo: &GitRepo<'_>, head: &str, position: &Position) -> Result<bool> {
        let ids = match self {
            Self::None => return Ok(false),
            Self::All | Self::UnknownBaseline => return Ok(true),
            Self::Some(ids) if ids.is_empty() => return Ok(false),
            Self::Some(ids) => ids,
        };
        let skip = format!("--skip={}", position.skip);
        let bytes = run(
            read_cmd(repo).args(["rev-list", "--date-order", &skip, head, "--"]),
            "rev-list",
        )?
        .checked()?;
        Ok(std::str::from_utf8(&bytes)?
            .lines()
            .any(|id| ids.contains(id)))
    }
}

fn log(repo: &GitRepo<'_>, revision: &str, skip: usize, limit: usize) -> Result<Vec<Revision>> {
    let skip = format!("--skip={skip}");
    let limit = format!("--max-count={limit}");
    let data = run(
        read_cmd(repo)
            .args([
                "log",
                "--date-order",
                "--full-history",
                "--root",
                "-z",
                "--raw",
                "--diff-merges=first-parent",
                "--no-notes",
                "--no-decorate",
                "--no-show-signature",
                FORMAT,
                &skip,
                &limit,
            ])
            .args(DIFF_ARGS)
            .args([revision, "--"]),
        "log",
    )?
    .checked()?;
    let mut revisions = parse_revisions(&data, visible)?;
    for revision in &mut revisions {
        for change in &mut revision.changes {
            change.before = change.before.take().filter(|image| visible(&image.path));
            change.after = change.after.take().filter(|image| visible(&image.path));
        }
        revision
            .changes
            .retain(|change| change.before.is_some() || change.after.is_some());
        revision.changes.sort_by(|left, right| {
            let left = left
                .after
                .as_ref()
                .or(left.before.as_ref())
                .map(|image| &image.path);
            let right = right
                .after
                .as_ref()
                .or(right.before.as_ref())
                .map(|image| &image.path);
            left.cmp(&right)
        });
    }
    Ok(revisions)
}

fn committed_page(
    repo: &GitRepo<'_>,
    head: &str,
    shallow: bool,
    position: &mut Position,
    newer: &Newer,
    rows: &mut Vec<(Row, Option<String>)>,
) -> Result<bool> {
    loop {
        let revisions = log(repo, head, position.skip, COMMIT_BATCH)?;
        let end = revisions.len() < COMMIT_BATCH;
        for revision in revisions {
            if !shallow || !revision.commit.parents.is_empty() {
                for change in revision.changes.iter().skip(position.offset) {
                    if rows.len() == PAGE_SIZE {
                        return Ok(true);
                    }
                    let row = row(
                        change,
                        revision.commit.oid.clone(),
                        Some(revision.commit.time.clone()),
                        newer.includes(&revision.commit.oid),
                    )?;
                    let project_id = change
                        .images()
                        .any(|image| image.path.ends_with(".md"))
                        .then(|| row.content_id.clone());
                    rows.push((row, project_id));
                    position.offset += 1;
                }
            }
            position.skip += 1;
            position.offset = 0;
        }
        if end {
            return Ok(false);
        }
    }
}

fn row(change: &Change, revision: String, time: Option<String>, is_new: bool) -> Result<Row> {
    let (before, after) = (change.before.as_ref(), change.after.as_ref());
    let (kind, previous_path) = match (before, after) {
        (Some(before), Some(after)) if before.path != after.path => {
            (Kind::Renamed, Some(before.path.clone()))
        }
        (Some(_), Some(_)) => (Kind::Modified, None),
        (Some(_), None) => (Kind::Deleted, None),
        (None, Some(_)) => (Kind::Added, None),
        (None, None) => anyhow::bail!("file change has no images"),
    };
    let image = after.or(before).context("file change has no image")?;
    Ok(Row {
        path: image.path.clone(),
        previous_path,
        revision,
        kind,
        time,
        labels: Labels::default(),
        content_id: image.oid.clone(),
        is_new,
    })
}

#[derive(Clone, Debug, Default, Serialize)]
struct Labels {
    project: Option<String>,
    title: Option<String>,
}

fn labels(bytes: &[u8]) -> Labels {
    let Ok(note) = notes::parse(bytes) else {
        return Labels::default();
    };
    let field = |name| {
        note.scalar(name)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    Labels {
        project: field("project").map(str::to_owned),
        title: field("title").map(str::to_owned),
    }
}

fn library_key(root: &KbRoot) -> Result<String> {
    let path = root.path();
    let metadata = path.metadata()?;
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        (metadata.dev(), metadata.ino())
    };
    #[cfg(windows)]
    let identity = {
        use std::os::windows::fs::MetadataExt;
        metadata.creation_time()
    };
    digest(&serde_json::to_vec(&(
        path.as_os_str().as_encoded_bytes(),
        identity,
    ))?)
}

fn digest(bytes: &[u8]) -> Result<String> {
    Ok(hex(&Sha1::digest(bytes))?)
}

fn hex(bytes: &[u8]) -> Result<String, fmt::Error> {
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(encoded, "{byte:02x}")?;
    }
    Ok(encoded)
}

impl Page {
    pub(crate) fn render(&self, out: &mut impl Write) -> Result<()> {
        match self.state {
            State::NoGit => writeln!(out, "No Git repository")?,
            State::Unborn => writeln!(out, "No committed Git history")?,
            State::Head if self.changes.is_empty() => writeln!(out, "No file changes")?,
            State::Head => {}
        }
        if self.shallow {
            writeln!(out, "Git history is shallow")?;
        }
        for row in &self.changes {
            let time = row.time.as_deref().unwrap_or("pending");
            write!(out, "{} {time} {:?} ", row.revision, row.kind)?;
            if let Some(path) = &row.previous_path {
                write!(out, "{path:?} → ")?;
            }
            writeln!(out, "{:?}", row.path)?;
        }
        if let Some(cursor) = &self.next_cursor {
            writeln!(out, "Next page: knowbox changes --cursor {cursor}")?;
        }
        Ok(())
    }
}
