use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Seek, Write};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use sha1::{Digest, Sha1};

use super::super::history::{Change, Image, oid, read_cmd};
use super::super::process::run_with_input;
use super::super::status::working_status;
use super::super::{GitRepo, discover, run, strip_lf};
use super::contents::{Blob, IMAGE_LIMIT};
use super::{Labels, PROJECT_LIMIT, ReadError, Row, digest, hex, labels, row, visible};
use crate::{config::KbRoot, store};

pub(super) struct Pending {
    pub(super) row: Row,
    pub(super) change: Change,
    modified: Option<jiff::Timestamp>,
    live: bool,
}

impl Pending {
    pub(super) fn row_with_project(&self) -> (Row, Option<String>) {
        let source =
            (self.row.path.ends_with(".md") && !self.live).then(|| self.row.content_id.clone());
        (self.row.clone(), source)
    }

    pub(super) fn live_content(
        &self,
        repo: &GitRepo<'_>,
        head: Option<&str>,
    ) -> Result<Option<Blob>> {
        if !self.live {
            return Ok(None);
        }
        let format = ObjectFormat::read(repo, head)?;
        let file = working_file(repo, &self.row.path, format, Capture::Detail)?
            .filter(|file| file.oid == self.row.content_id)
            .context(ReadError::NotFound)?;
        Ok(Some(file.blob))
    }
}

pub(super) fn pending(repo: &GitRepo<'_>) -> Result<(Option<String>, Vec<Pending>)> {
    let status = working_status(repo)?;
    let hash = ObjectFormat::read(repo, status.head.as_deref())?;
    let mut changes = Vec::new();
    let reported: BTreeSet<_> = status
        .changes
        .iter()
        .filter(|change| change.tracked())
        .map(|change| change.path.as_str())
        .collect();
    for change in &status.changes {
        if !change.valid_path || (!change.tracked() && reported.contains(change.path.as_str())) {
            continue;
        }
        let previous = change.original_path.as_deref().unwrap_or(&change.path);
        let before = change
            .original
            .as_ref()
            .filter(|_| visible(previous))
            .map(|oid| Image {
                path: previous.to_owned(),
                oid: oid.clone(),
            });
        let live = if visible(&change.path) {
            working_file(repo, &change.path, hash, Capture::Project)?
        } else {
            None
        };
        let unchanged = match (&before, &live) {
            (Some(before), Some(live)) => before.path == change.path && before.oid == live.oid,
            (None, None) => true,
            _ => false,
        };
        let staged_changed = change.original != change.staged || previous != change.path;
        let (after, live) = if unchanged && staged_changed && change.has_staged_change() {
            let staged = change
                .staged
                .as_ref()
                .filter(|_| visible(&change.path))
                .map(|oid| Image {
                    path: change.path.clone(),
                    oid: oid.clone(),
                });
            (staged, None)
        } else {
            (
                live.as_ref().map(|live| Image {
                    path: change.path.clone(),
                    oid: live.oid.clone(),
                }),
                live,
            )
        };
        if before.is_none() && after.is_none()
            || unchanged && !(staged_changed && change.has_staged_change() || change.mode_changed())
        {
            continue;
        }
        let live = live.map(|file| Live {
            modified: file.modified,
            labels: file.blob.bytes.as_deref().map(labels).unwrap_or_default(),
        });
        changes.push((Change { before, after }, live));
    }
    pair_pending_renames(&mut changes);
    let mut rows = Vec::new();
    for (change, live) in changes {
        if change.before.is_none() && change.after.is_none() {
            continue;
        }
        let images: Vec<_> = [change.before.as_ref(), change.after.as_ref()]
            .into_iter()
            .map(|image| image.map(|image| (&image.path, &image.oid)))
            .collect();
        let identity = serde_json::to_vec(&images)?;
        let revision = format!("worktree:{}", digest(&identity)?);
        let modified = live.as_ref().and_then(|live| live.modified);
        let mut row = row(
            &change,
            revision,
            modified.map(|time| time.to_string()),
            true,
        )?;
        let is_live = live.is_some();
        if let Some(live) = live {
            row.labels = live.labels;
        }
        rows.push(Pending {
            row,
            change,
            modified,
            live: is_live,
        });
    }
    rows.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.row.path.cmp(&b.row.path))
    });
    Ok((status.head, rows))
}

struct Live {
    modified: Option<jiff::Timestamp>,
    labels: Labels,
}

fn pair_pending_renames(changes: &mut [(Change, Option<Live>)]) {
    let mut additions: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut deletions: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, (change, _)) in changes.iter().enumerate() {
        match (&change.before, &change.after) {
            (None, Some(after)) => additions.entry(after.oid.clone()).or_default().push(index),
            (Some(before), None) => deletions.entry(before.oid.clone()).or_default().push(index),
            _ => {}
        }
    }
    for (oid, added) in additions {
        if let [after] = added.as_slice()
            && let Some([before]) = deletions.get(&oid).map(Vec::as_slice)
        {
            changes[*after].0.before = changes[*before].0.before.take();
        }
    }
}

pub(super) fn pending_digest(rows: &[Pending]) -> Result<String> {
    let ids: Vec<_> = rows
        .iter()
        .map(|pending| (&pending.row.revision, &pending.row.time))
        .collect();
    digest(&serde_json::to_vec(&ids)?)
}

pub(crate) fn revision(root: &KbRoot) -> Result<String> {
    let Some(repo) = discover(root)? else {
        return Ok("no_git".to_owned());
    };
    let (head, rows) = pending(&repo)?;
    Ok(format!(
        "{}:{}",
        head.as_deref().unwrap_or("unborn"),
        pending_digest(&rows)?
    ))
}

#[derive(Clone, Copy)]
enum ObjectFormat {
    Sha1,
    Sha256,
}

impl ObjectFormat {
    fn read(repo: &GitRepo<'_>, head: Option<&str>) -> Result<Self> {
        if let Some(head) = head {
            return Ok(if head.len() == 64 {
                Self::Sha256
            } else {
                Self::Sha1
            });
        }
        let data = run(
            read_cmd(repo).args(["rev-parse", "--show-object-format"]),
            "rev-parse",
        )?
        .checked()?;
        match strip_lf(&data) {
            b"sha1" => Ok(Self::Sha1),
            b"sha256" => Ok(Self::Sha256),
            _ => anyhow::bail!("unsupported Git object format"),
        }
    }

    fn null_oid(self) -> String {
        "0".repeat(match self {
            Self::Sha1 => 40,
            Self::Sha256 => 64,
        })
    }
}

#[derive(Clone, Copy)]
enum Capture {
    Project,
    Detail,
}

impl Capture {
    fn limit(self) -> u64 {
        match self {
            Self::Project => PROJECT_LIMIT,
            Self::Detail => IMAGE_LIMIT,
        }
    }
}

struct WorkingFile {
    oid: String,
    modified: Option<jiff::Timestamp>,
    blob: Blob,
}

fn working_file(
    repo: &GitRepo<'_>,
    path: &str,
    format: ObjectFormat,
    capture: Capture,
) -> Result<Option<WorkingFile>> {
    let mut file = match store::open_relative_regular(repo.root.path(), Path::new(path)) {
        Ok(Some(file)) => file,
        Ok(None) => return Ok(None),
        // Git's null ID marks content it cannot name, so one locked file does not hide the feed.
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            return Ok(Some(WorkingFile {
                oid: format.null_oid(),
                modified: None,
                blob: Blob {
                    size: None,
                    bytes: None,
                },
            }));
        }
        Err(error) => return Err(error).with_context(|| format!("opening {path:?}")),
    };
    let metadata = file.metadata()?;
    let size = metadata.len();
    let mut sha1 = Sha1::new();
    sha1.update(format!("blob {size}\0"));
    let mut bytes = (size <= capture.limit()).then(Vec::new);
    let mut buffer = [0; 32 * 1024];
    let mut copied = 0;
    let mut hash_input = match format {
        ObjectFormat::Sha1 => None,
        ObjectFormat::Sha256 => Some(tempfile::tempfile()?),
    };
    loop {
        let size = file.read(&mut buffer)?;
        if size == 0 {
            break;
        }
        let chunk = &buffer[..size];
        if let Some(input) = &mut hash_input {
            input.write_all(chunk)?;
        } else {
            sha1.update(chunk);
        }
        copied += u64::try_from(size)?;
        if copied > metadata.len() {
            break;
        }
        if let Some(bytes) = &mut bytes {
            bytes.extend_from_slice(chunk);
        }
    }
    ensure!(copied == size, "file size changed while reading {path:?}");
    let oid = if let Some(mut input) = hash_input {
        input.rewind()?;
        let data = run_with_input(
            read_cmd(repo).args(["hash-object", "--stdin"]),
            "hash-object",
            input.into(),
        )?
        .checked()?;
        oid(strip_lf(&data))?
    } else {
        hex(&sha1.finalize())?
    };
    let modified = match metadata.modified() {
        Ok(time) => Some(jiff::Timestamp::try_from(time)?),
        Err(error) if error.kind() == io::ErrorKind::Unsupported => None,
        Err(error) => return Err(error.into()),
    };
    Ok(Some(WorkingFile {
        oid,
        modified,
        blob: Blob {
            size: Some(size),
            bytes,
        },
    }))
}
