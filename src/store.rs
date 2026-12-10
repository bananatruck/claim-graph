//! Writes a parsed draft and run log into a single-file Relate store.
//!
//! See SPEC.md, section "Graph model". The questions asked of the store are in `answers`.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde_json::{Value as Json, json};

use crate::draft::Draft;
use crate::queries;
use crate::runlog::RunLog;

/// What `ingest` wrote, counted from the graph after the commit.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct IngestSummary {
    pub claims: i64,
    pub prose: i64,
    pub sources: i64,
    pub experiments: i64,
    pub runs: i64,
    pub metrics: i64,
    pub figures: i64,
    pub matches: i64,
    pub derivations: i64,
    /// `(claim id, reference)` for each reference that points at nothing,
    /// written as `@key`, `run:ID` or `exp:ID`, in reading order.
    pub unresolved: Vec<(String, String)>,
}

#[derive(Debug)]
pub enum StoreError {
    /// The store path does not end in `.rl`.
    NotSingleFile(PathBuf),
    /// The store already exists and `replace` was not set.
    Exists(PathBuf),
    /// The store path names one of the ingest's own inputs.
    IsInput(PathBuf),
    /// There is no store at the path.
    Missing(PathBuf),
    /// The path is not valid UTF-8, which Relate's open call needs.
    NotUtf8(PathBuf),
    /// No sentence has the requested ID.
    UnknownSentence(String),
    Io(std::io::Error),
    /// Relate could not open the file at the path as a store.
    Open(PathBuf, relate::Error),
    Relate(relate::Error),
    /// The store answered with a shape this program does not expect.
    Unexpected(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::NotSingleFile(p) => {
                write!(f, "store path must end in .rl: {}", p.display())
            }
            StoreError::Exists(p) => write!(
                f,
                "store already exists: {} (pass --replace to rebuild it)",
                p.display()
            ),
            StoreError::IsInput(p) => write!(
                f,
                "{} is an input of this ingest; refusing to replace it",
                p.display()
            ),
            StoreError::Missing(p) => write!(f, "no store at {}", p.display()),
            StoreError::NotUtf8(p) => write!(f, "store path is not valid UTF-8: {}", p.display()),
            StoreError::UnknownSentence(id) => write!(f, "no sentence with ID {id} in the store"),
            StoreError::Io(e) => write!(f, "{e}"),
            StoreError::Open(p, e) => write!(f, "cannot open store {}: relate: {e}", p.display()),
            StoreError::Relate(e) => write!(f, "relate: {e}"),
            StoreError::Unexpected(m) => write!(f, "unexpected result from the store: {m}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<relate::Error> for StoreError {
    fn from(e: relate::Error) -> Self {
        StoreError::Relate(e)
    }
}

impl From<std::io::Error> for StoreError {
    fn from(e: std::io::Error) -> Self {
        StoreError::Io(e)
    }
}

/// Build the graph in a new store at `path`, in one transaction, then checkpoint and close it.
///
/// The store is built in a temporary file beside `path` and moved into place only when it
/// is complete, so a failed ingest with `replace` leaves the previous store untouched.
pub fn ingest(
    path: &Path,
    draft_path: &str,
    draft: &Draft,
    log: &RunLog,
    replace: bool,
) -> Result<IngestSummary, StoreError> {
    ingest_guarded(path, draft_path, draft, log, replace, &[])
}

/// `ingest` that also refuses, at the moment of replacement, to replace any file open as
/// `inputs`. The inputs are identified by these handles, which stay open until this returns,
/// so the file protected is the file that was read, whatever its path names by then.
///
/// Only on Unix: elsewhere standard Rust has no stable file identity, `inputs` is ignored,
/// and the caller's own check is the only one (the command line compares canonical paths).
pub fn ingest_guarded(
    path: &Path,
    draft_path: &str,
    draft: &Draft,
    log: &RunLog,
    replace: bool,
    inputs: &[&std::fs::File],
) -> Result<IngestSummary, StoreError> {
    store_uri(path)?;
    if path.exists() {
        if !replace {
            return Err(StoreError::Exists(path.to_path_buf()));
        }
        if !path.is_file() {
            return Err(StoreError::Unexpected(format!(
                "{} exists and is not a file; refusing to replace it",
                path.display()
            )));
        }
    }
    // The destination is bound now, before anything is built, and the workspace is created
    // beneath it (the rule is stated on `Destination`).
    let destination = Destination::open(path, if replace { inputs } else { &[] })?;
    let workspace = Workspace::create(&destination)?;
    publish(&workspace, draft_path, draft, log, &destination, replace)
}

/// Build the store in `workspace`, then publish it at `destination`.
///
/// Without `replace`, the store is published with a hard link, which fails atomically if
/// the destination exists by then, so a store another ingest published meanwhile is never
/// replaced; checking for it again first would leave the race open. With `replace`, a
/// rename swaps the new store in (see `replace_entry`). The workspace is beneath the
/// destination's directory, on the same file system.
fn publish(
    workspace: &Workspace,
    draft_path: &str,
    draft: &Draft,
    log: &RunLog,
    destination: &Destination,
    replace: bool,
) -> Result<IngestSummary, StoreError> {
    if workspace.holds_store() {
        // Not built by this call: report it and leave it alone.
        return Err(StoreError::Exists(workspace.store_path().to_path_buf()));
    }
    let result = build(workspace.store_path(), draft_path, draft, log).and_then(|summary| {
        if replace {
            replace_entry(destination, workspace, || {})?;
        } else {
            link_into_place(destination, workspace)?;
        }
        Ok(summary)
    });
    if result.is_err() {
        let _ = workspace.remove_store();
    }
    result
}

/// The name of the store inside its workspace.
const STORE_FILE: &str = "store.rl";

/// Where an ingest publishes, bound when the ingest starts, and the identities of the
/// inputs, which a replacement must never replace.
///
/// The rule publication follows: once the ingest has started, no name on the store path is
/// looked up again for anything that decides what is published or where it goes.
/// On Unix the directory that holds the store is opened once, here.
/// The workspace is created beneath that handle and held open as well (`Workspace`).
/// The final link or rename names its source relative to the workspace handle and its
/// destination relative to the directory handle.
/// A directory on the store path that another process repoints later (which needs write
/// access to a directory above the store's) can then redirect neither end.
/// Binding one end is not enough: a source looked up again by name can be swapped for a
/// planted file, which the bound destination would then receive.
///
/// The build is the one step that goes by path, because Relate opens a store only by path.
/// Relate opens and locks the store file once and works through that handle
/// (relate-storage 1.2.0, src/vfs/bundle/host.rs, `lock_host`), so a path repointed during
/// the build sends the store elsewhere; the workspace handle then finds nothing to publish
/// and the ingest fails. What the build wrote there is left there: removing it would mean
/// trusting the repointed path by name, and whoever repointed it could read the store while
/// it was being built anyway.
///
/// A process that can write to the store's own directory is outside what this protects
/// against, because it can replace the published store itself.
pub(crate) struct Destination {
    path: PathBuf,
    parent: PathBuf,
    #[cfg(unix)]
    dir: rustix::fd::OwnedFd,
    #[cfg(unix)]
    name: std::ffi::OsString,
    #[cfg(unix)]
    inputs: Vec<(u64, u64)>,
}

fn parent_of(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

impl Destination {
    #[cfg(unix)]
    fn open(path: &Path, inputs: &[&std::fs::File]) -> Result<Self, StoreError> {
        use rustix::fs::{Mode, OFlags};
        use std::os::unix::fs::MetadataExt;
        let parent = parent_of(path);
        let name = path
            .file_name()
            .ok_or_else(|| StoreError::NotSingleFile(path.to_path_buf()))?
            .to_os_string();
        // The handle is only ever a base for lookups, so on Linux it is a path-only handle,
        // which needs no permission to list the directory: writing to it and searching it
        // is what publishing needs. Elsewhere the directory must also be readable.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let access = OFlags::PATH;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let access = OFlags::RDONLY;
        let dir = rustix::fs::open(
            parent,
            OFlags::DIRECTORY | access | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| in_directory(parent, "cannot open", e.into()))?;
        let inputs = inputs
            .iter()
            .map(|f| f.metadata().map(|m| (m.dev(), m.ino())))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            path: path.to_path_buf(),
            parent: parent.to_path_buf(),
            dir,
            name,
            inputs,
        })
    }

    /// Only Unix is built and tested; elsewhere publication goes by path, after the
    /// command line's own check.
    #[cfg(not(unix))]
    fn open(path: &Path, _inputs: &[&std::fs::File]) -> Result<Self, StoreError> {
        Ok(Self {
            path: path.to_path_buf(),
            parent: parent_of(path).to_path_buf(),
        })
    }
}

/// A fresh directory beneath the destination's directory that holds the store while it is
/// built. It is created exclusively, so no two ingests share it, readable and writable only
/// by its owner, and removed with everything in it when dropped.
pub(crate) struct Workspace<'a> {
    /// The store's path for the build, which opens it by name (see `Destination`).
    store: PathBuf,
    #[cfg(unix)]
    parent: rustix::fd::BorrowedFd<'a>,
    #[cfg(unix)]
    name: String,
    #[cfg(unix)]
    dir: rustix::fd::OwnedFd,
    #[cfg(not(unix))]
    dir: tempfile::TempDir,
    #[cfg(not(unix))]
    _destination: std::marker::PhantomData<&'a Destination>,
}

#[cfg(unix)]
impl<'a> Workspace<'a> {
    fn create(destination: &'a Destination) -> Result<Self, StoreError> {
        use rustix::fd::AsFd;
        use rustix::fs::{AtFlags, Mode, OFlags};
        use std::hash::{BuildHasher, RandomState};
        let random = RandomState::new();
        for attempt in 0u32..64 {
            let name = format!(
                ".claim-graph-ingest-{:016x}",
                random.hash_one((std::process::id(), attempt))
            );
            match rustix::fs::mkdirat(&destination.dir, name.as_str(), Mode::RWXU) {
                Ok(()) => {}
                Err(rustix::io::Errno::EXIST) => continue,
                Err(e) => {
                    return Err(in_directory(
                        &destination.parent,
                        "cannot create the ingest workspace in",
                        e.into(),
                    ));
                }
            }
            let opened = rustix::fs::openat(
                &destination.dir,
                name.as_str(),
                OFlags::DIRECTORY | OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            );
            let dir = match opened {
                Ok(dir) => dir,
                Err(e) => {
                    let _ =
                        rustix::fs::unlinkat(&destination.dir, name.as_str(), AtFlags::REMOVEDIR);
                    return Err(in_directory(
                        &destination.parent,
                        "cannot open the ingest workspace in",
                        e.into(),
                    ));
                }
            };
            return Ok(Self {
                store: destination.parent.join(&name).join(STORE_FILE),
                parent: destination.dir.as_fd(),
                name,
                dir,
            });
        }
        Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "could not create a fresh workspace directory in {}",
                destination.parent.display()
            ),
        )))
    }

    fn holds_store(&self) -> bool {
        rustix::fs::statat(&self.dir, STORE_FILE, rustix::fs::AtFlags::SYMLINK_NOFOLLOW).is_ok()
    }

    fn remove_store(&self) -> std::io::Result<()> {
        rustix::fs::unlinkat(&self.dir, STORE_FILE, rustix::fs::AtFlags::empty())
            .map_err(std::io::Error::from)
    }
}

#[cfg(unix)]
impl Drop for Workspace<'_> {
    fn drop(&mut self) {
        use rustix::fs::AtFlags;
        // Whatever the build left here is removed through the handle, never by name.
        let names: Vec<std::ffi::CString> = rustix::fs::Dir::read_from(&self.dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|e| e.file_name().to_owned())
                    .filter(|n| n.as_bytes() != b"." && n.as_bytes() != b"..")
                    .collect()
            })
            .unwrap_or_default();
        for name in &names {
            let _ = rustix::fs::unlinkat(&self.dir, name.as_c_str(), AtFlags::empty());
        }
        let _ = rustix::fs::unlinkat(self.parent, self.name.as_str(), AtFlags::REMOVEDIR);
    }
}

#[cfg(not(unix))]
impl<'a> Workspace<'a> {
    fn create(destination: &'a Destination) -> Result<Self, StoreError> {
        let dir = tempfile::Builder::new()
            .prefix(".claim-graph-ingest-")
            .tempdir_in(&destination.parent)
            .map_err(|e| {
                in_directory(
                    &destination.parent,
                    "cannot create the ingest workspace in",
                    e,
                )
            })?;
        Ok(Self {
            store: dir.path().join(STORE_FILE),
            dir,
            _destination: std::marker::PhantomData,
        })
    }

    fn holds_store(&self) -> bool {
        self.store.exists()
    }

    fn remove_store(&self) -> std::io::Result<()> {
        std::fs::remove_file(&self.store)
    }
}

impl Workspace<'_> {
    fn store_path(&self) -> &Path {
        &self.store
    }
}

/// An error from the store's directory, naming the directory: the operating system's own
/// message does not say which path it was about.
fn in_directory(dir: &Path, what: &str, e: std::io::Error) -> StoreError {
    StoreError::Io(std::io::Error::new(
        e.kind(),
        format!("{what} the store's directory {}: {e}", dir.display()),
    ))
}

/// Replace the destination entry with the complete store in `workspace`. `before` runs just
/// before the replacement, so a test can change the file system at that point.
///
/// On Unix the entry is looked up again in the bound directory at the last moment, and the
/// replacement is refused if it is, or links to, an input. The rename then replaces the
/// directory entry itself and never writes through a link, so a link put there after that
/// look-up is replaced, not followed. What remains: the look-up and the rename are two
/// steps, so another process can change the entry in that instant. One that can write to
/// the store's directory can put a hard link to an input there; the rename then removes only
/// that extra name, and the input keeps its content under its own name. One that can also
/// write to the input's own directory can move the input itself there, and the rename
/// replaces it; such a process can already delete the input.
fn replace_entry(
    destination: &Destination,
    workspace: &Workspace,
    before: impl FnOnce(),
) -> Result<(), StoreError> {
    before();
    #[cfg(unix)]
    {
        use rustix::fs::AtFlags;
        // `st_dev` and `st_ino` are not u64 on every Unix.
        #[allow(clippy::unnecessary_cast)]
        if let Ok(st) = rustix::fs::statat(&destination.dir, &destination.name, AtFlags::empty())
            && destination
                .inputs
                .contains(&(st.st_dev as u64, st.st_ino as u64))
        {
            return Err(StoreError::IsInput(destination.path.clone()));
        }
        rustix::fs::renameat(
            &workspace.dir,
            STORE_FILE,
            &destination.dir,
            &destination.name,
        )
        .map_err(std::io::Error::from)?;
    }
    #[cfg(not(unix))]
    std::fs::rename(workspace.store_path(), &destination.path)?;
    Ok(())
}

/// Publish the complete store in `workspace` at `destination` with a hard link, which fails
/// atomically if the destination exists. Once the link exists the store is published, so
/// only the link decides the result: the workspace name is a second name for the same file,
/// and if removing it fails here, dropping the workspace removes it where it can.
fn link_into_place(destination: &Destination, workspace: &Workspace) -> Result<(), StoreError> {
    link_then_remove(
        &destination.path,
        || {
            #[cfg(unix)]
            {
                rustix::fs::linkat(
                    &workspace.dir,
                    STORE_FILE,
                    &destination.dir,
                    &destination.name,
                    rustix::fs::AtFlags::empty(),
                )
                .map_err(std::io::Error::from)
            }
            #[cfg(not(unix))]
            {
                std::fs::hard_link(workspace.store_path(), &destination.path)
            }
        },
        || workspace.remove_store(),
    )
}

/// `link_into_place` with the link and the removal of the workspace name passed in, so a
/// test can make the removal fail without depending on file permissions or the privileges
/// of the process. `path` names the destination in messages.
fn link_then_remove(
    path: &Path,
    link: impl FnOnce() -> std::io::Result<()>,
    remove: impl FnOnce() -> std::io::Result<()>,
) -> Result<(), StoreError> {
    match link() {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(StoreError::Exists(path.to_path_buf()));
        }
        Err(e) => {
            // FAT and exFAT, for example, have no hard links; --replace is not a
            // substitute, because it overwrites.
            return Err(StoreError::Io(std::io::Error::new(
                e.kind(),
                format!(
                    "cannot publish {}: {e}; without --replace the store is published with a hard link, so it needs a file system that supports hard links",
                    path.display()
                ),
            )));
        }
        Ok(()) => {}
    }
    let _ = remove();
    Ok(())
}

fn build(
    path: &Path,
    draft_path: &str,
    draft: &Draft,
    log: &RunLog,
) -> Result<IngestSummary, StoreError> {
    let uri = store_uri(path)?;
    if path.exists() {
        return Err(StoreError::Exists(path.to_path_buf()));
    }
    let rows = rows(draft_path, draft, log);
    // The codec is pinned: otherwise RELATE_SNAPSHOT_FORMAT in the environment chooses it
    // for a new store (relate 1.2.0, open_config.rs resolve_snapshot_codec).
    let db = relate::Database::open_with(
        uri,
        relate::OpenOptions {
            snapshot_codec: Some(relate::SnapshotCodecKind::Json),
            ..Default::default()
        },
    )?;
    let mut conn = db.connect()?;
    conn.begin()?;
    for (statement, param) in queries::WRITES {
        let params = match param {
            Some(name) => params(&json!({ *name: rows[*name] }))?,
            None => BTreeMap::new(),
        };
        if let Err(e) = conn.query_with_params(statement, params) {
            conn.rollback()?;
            return Err(e.into());
        }
    }
    conn.commit()?;

    let counts = conn.query(queries::COUNTS)?;
    let row = counts
        .rows
        .first()
        .ok_or_else(|| StoreError::Unexpected("counts".into()))?;
    let count = |i: usize| -> Result<i64, StoreError> {
        row.get(i)
            .and_then(relate::Value::as_int)
            .ok_or_else(|| StoreError::Unexpected(format!("count column {i}")))
    };
    let mut summary = IngestSummary {
        claims: count(0)?,
        prose: count(1)?,
        sources: count(2)?,
        experiments: count(3)?,
        runs: count(4)?,
        metrics: count(5)?,
        figures: count(6)?,
        matches: count(7)?,
        derivations: count(8)?,
        unresolved: Vec::new(),
    };
    summary.unresolved = unresolved(&mut conn)?
        .into_iter()
        .map(|(_, claim, reference)| (claim, reference))
        .collect();
    drop(conn);
    db.checkpoint()?;
    drop(db);
    Ok(summary)
}

/// `(ordinal, claim id, reference)` for every dangling reference, in reading order.
pub(crate) fn unresolved(
    conn: &mut relate::Connection,
) -> Result<Vec<(i64, String, String)>, StoreError> {
    let result = conn.query(queries::UNRESOLVED)?;
    let mut out = Vec::new();
    for row in &result.rows {
        out.push((
            int(&row[0], "ordinal")?,
            string(&row[1], "claim")?,
            string(&row[2], "ref")?,
        ));
    }
    out.sort();
    Ok(out)
}

/// Open an existing store read-only.
pub fn open_read_only(path: &Path) -> Result<relate::Database, StoreError> {
    let uri = store_uri(path)?;
    if !path.is_file() {
        return Err(StoreError::Missing(path.to_path_buf()));
    }
    relate::Database::open_read_only(uri).map_err(|e| StoreError::Open(path.to_path_buf(), e))
}

fn store_uri(path: &Path) -> Result<&str, StoreError> {
    if path.extension().is_none_or(|ext| ext != "rl") {
        return Err(StoreError::NotSingleFile(path.to_path_buf()));
    }
    path.to_str()
        .ok_or_else(|| StoreError::NotUtf8(path.to_path_buf()))
}

pub(crate) fn params(value: &Json) -> Result<BTreeMap<String, relate::Value>, StoreError> {
    relate::params_from_value(value).map_err(StoreError::Unexpected)
}

pub(crate) fn string(value: &relate::Value, column: &str) -> Result<String, StoreError> {
    value
        .as_string()
        .map(str::to_string)
        .ok_or_else(|| StoreError::Unexpected(format!("column {column} is not a string")))
}

pub(crate) fn int(value: &relate::Value, column: &str) -> Result<i64, StoreError> {
    value
        .as_int()
        .ok_or_else(|| StoreError::Unexpected(format!("column {column} is not an integer")))
}

pub(crate) fn float(value: &relate::Value, column: &str) -> Result<f64, StoreError> {
    match value {
        relate::Value::Float(f) => Ok(*f),
        relate::Value::Int(i) => Ok(*i as f64),
        _ => Err(StoreError::Unexpected(format!(
            "column {column} is not a number"
        ))),
    }
}

pub(crate) fn string_list(value: &relate::Value, column: &str) -> Result<Vec<String>, StoreError> {
    match value {
        relate::Value::Null => Ok(Vec::new()),
        relate::Value::List(items) => items.iter().map(|item| string(item, column)).collect(),
        _ => Err(StoreError::Unexpected(format!(
            "column {column} is not a list"
        ))),
    }
}

/// The parameter rows for every write. References are passed as written; whether they
/// resolve is decided by the graph, not here.
fn rows(draft_path: &str, draft: &Draft, log: &RunLog) -> Json {
    let mut claims = Vec::new();
    let mut prose = Vec::new();
    let mut cites = Vec::new();
    let mut run_links = Vec::new();
    let mut experiment_links = Vec::new();
    let mut figures = Vec::new();
    for sentence in &draft.sentences {
        let row = json!({
            "id": sentence.id,
            "ordinal": sentence.ordinal,
            "section": sentence.section,
            "text": sentence.text,
            "reasons": sentence.reasons.iter().map(|r| r.as_str()).collect::<Vec<_>>(),
        });
        if !sentence.is_claim() {
            prose.push(row);
            continue;
        }
        claims.push(row);
        for key in dedup(&sentence.citations) {
            cites.push(json!({"claim": sentence.id, "key": key}));
        }
        for id in dedup(&sentence.runs) {
            run_links.push(json!({"claim": sentence.id, "id": id}));
        }
        for id in dedup(&sentence.experiments) {
            experiment_links.push(json!({"claim": sentence.id, "id": id}));
        }
        for (index, figure) in sentence.figures.iter().enumerate() {
            // Percentages and numbers written with a decimal point or an exponent are
            // measurements; bare integers are usually counts ("3 seeds", "2024").
            figures.push(json!({
                "claim": sentence.id,
                "index": index,
                "as_written": figure.as_written,
                "value": figure.value,
                "tolerance": figure.tolerance,
                "raw": figure.raw,
                "raw_tolerance": figure.raw_tolerance,
                "percent": figure.percent,
                "measured": figure.measured,
            }));
        }
    }

    json!({
        "draft": {"path": draft_path, "title": draft.title},
        "sources": draft.sources.iter()
            .map(|s| json!({"key": s.key, "entry": s.entry})).collect::<Vec<_>>(),
        "experiments": log.experiments.iter()
            .map(|e| json!({"id": e.id, "name": e.name})).collect::<Vec<_>>(),
        "supersedes": log.experiments.iter()
            .filter_map(|e| e.supersedes.as_ref().map(|older| json!({"newer": e.id, "older": older})))
            .collect::<Vec<_>>(),
        "runs": log.runs.iter()
            .map(|r| json!({"id": r.id, "experiment": r.experiment, "seed": r.seed, "status": r.status}))
            .collect::<Vec<_>>(),
        "metrics": log.metrics.iter()
            .map(|m| json!({"run": m.run, "name": m.name, "value": m.value})).collect::<Vec<_>>(),
        "claims": claims,
        "prose": prose,
        "cites": cites,
        "run_links": run_links,
        "experiment_links": experiment_links,
        "figures": figures,
    })
}

fn dedup(items: &[String]) -> Vec<&String> {
    let mut seen = Vec::new();
    for item in items {
        if !seen.contains(&item) {
            seen.push(item);
        }
    }
    seen
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::draft::parse_draft;
    use crate::runlog::parse_run_log;

    #[test]
    fn a_failed_ingest_leaves_a_store_file_it_did_not_build() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claims.rl");
        let destination = Destination::open(&path, &[]).unwrap();
        let workspace = Workspace::create(&destination).unwrap();
        std::fs::write(workspace.store_path(), b"another ingest's store").unwrap();
        let draft = parse_draft(include_str!("../data/synthetic/draft.md")).unwrap();
        let log = parse_run_log(include_str!("../data/synthetic/runs.jsonl")).unwrap();
        let result = publish(&workspace, "draft.md", &draft, &log, &destination, false);
        assert!(matches!(result, Err(StoreError::Exists(_))));
        assert_eq!(
            std::fs::read(workspace.store_path()).unwrap(),
            b"another ingest's store"
        );
        assert!(!path.exists());
    }

    /// The workspace is a directory of its own beside the store, and nothing of it is left
    /// once the ingest is over.
    #[test]
    fn the_workspace_is_removed_when_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claims.rl");
        let destination = Destination::open(&path, &[]).unwrap();
        let workspace = Workspace::create(&destination).unwrap();
        let store = workspace.store_path().to_path_buf();
        assert_eq!(store.parent().unwrap().parent().unwrap(), dir.path());
        std::fs::write(&store, b"a store").unwrap();
        std::fs::write(store.with_file_name("other"), b"left by the build").unwrap();
        drop(workspace);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    /// Once the hard link exists the store is published; failing to remove the temporary
    /// name afterwards must not report the ingest as failed, or a retry without `replace`
    /// would refuse the store this ingest just published.
    #[test]
    fn publication_succeeds_once_linked_even_if_the_temporary_name_stays() {
        let dir = tempfile::tempdir().unwrap();
        let temporary = dir.path().join("store.rl");
        std::fs::write(&temporary, b"complete store").unwrap();
        let path = dir.path().join("claims.rl");
        let mut attempted = false;
        let result = link_then_remove(
            &path,
            || std::fs::hard_link(&temporary, &path),
            || {
                attempted = true;
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            },
        );
        assert!(attempted);
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(std::fs::read(&path).unwrap(), b"complete store");
    }

    /// The input check runs before the store is built; another process with write access
    /// to the store's directories could change them before the store is published. These
    /// changes are made at that seam, deterministically.
    #[cfg(unix)]
    #[test]
    fn a_swap_before_publication_cannot_replace_an_input() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        // The draft happens to be named like the store, in another directory.
        let draft = b.join("claims.rl");
        std::fs::write(&draft, b"the draft").unwrap();
        let other_input = dir.path().join("runs.jsonl");
        std::fs::write(&other_input, b"the run log").unwrap();
        let link = dir.path().join("out");
        let inputs = [
            std::fs::File::open(&draft).unwrap(),
            std::fs::File::open(&other_input).unwrap(),
        ];
        let inputs = [&inputs[0], &inputs[1]];

        // 1. A directory on the store path is repointed at the draft's directory.
        symlink(&a, &link).unwrap();
        let path = link.join("claims.rl");
        let destination = Destination::open(&path, &inputs).unwrap();
        let workspace = Workspace::create(&destination).unwrap();
        std::fs::write(workspace.store_path(), b"the new store").unwrap();
        let result = replace_entry(&destination, &workspace, || {
            std::fs::remove_file(&link).unwrap();
            symlink(&b, &link).unwrap();
        });
        assert_eq!(std::fs::read(&draft).unwrap(), b"the draft", "{result:?}");
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            std::fs::read(a.join("claims.rl")).unwrap(),
            b"the new store"
        );

        // 2. The store entry itself becomes a link to an input: refused, input intact.
        std::fs::remove_file(&link).unwrap();
        symlink(&a, &link).unwrap();
        std::fs::remove_file(a.join("claims.rl")).unwrap();
        let destination = Destination::open(&path, &inputs).unwrap();
        let workspace = Workspace::create(&destination).unwrap();
        std::fs::write(workspace.store_path(), b"the new store").unwrap();
        let result = replace_entry(&destination, &workspace, || {
            symlink(&other_input, a.join("claims.rl")).unwrap();
        });
        assert!(result.is_err(), "{result:?}");
        assert_eq!(std::fs::read(&other_input).unwrap(), b"the run log");
    }

    /// Both ends of the publication resolve through held handles: repointing a directory
    /// on the store path after the build cannot substitute a planted file for the new
    /// store, and repointing it before the build sends the build elsewhere, so nothing is
    /// published (see `Destination`).
    #[cfg(unix)]
    #[test]
    fn a_swap_on_the_store_path_cannot_substitute_the_new_store() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let link = dir.path().join("out");
        symlink(&a, &link).unwrap();
        let path = link.join("claims.rl");
        // The same workspace name under the other directory, as a planted look-alike.
        let planted = |workspace: &Workspace| {
            let relative = workspace.store_path().strip_prefix(&link).unwrap();
            std::fs::create_dir_all(b.join(relative).parent().unwrap()).unwrap();
            b.join(relative)
        };

        for replace in [false, true] {
            // 1. Repointed after the build: the new store is published, not the planted one.
            let destination = Destination::open(&path, &[]).unwrap();
            let workspace = Workspace::create(&destination).unwrap();
            let decoy = planted(&workspace);
            std::fs::write(&decoy, b"a planted store").unwrap();
            std::fs::write(workspace.store_path(), b"the new store").unwrap();
            std::fs::remove_file(&link).unwrap();
            symlink(&b, &link).unwrap();
            let result = if replace {
                replace_entry(&destination, &workspace, || {})
            } else {
                link_into_place(&destination, &workspace)
            };
            assert!(result.is_ok(), "{result:?}");
            assert_eq!(
                std::fs::read(a.join("claims.rl")).unwrap(),
                b"the new store"
            );
            assert!(!b.join("claims.rl").exists());

            // 2. Repointed before the build: the build lands elsewhere, nothing is published.
            std::fs::remove_file(&link).unwrap();
            symlink(&a, &link).unwrap();
            std::fs::remove_file(a.join("claims.rl")).unwrap();
            let destination = Destination::open(&path, &[]).unwrap();
            let workspace = Workspace::create(&destination).unwrap();
            let elsewhere = planted(&workspace);
            std::fs::remove_file(&link).unwrap();
            symlink(&b, &link).unwrap();
            std::fs::write(workspace.store_path(), b"built elsewhere").unwrap();
            assert_eq!(std::fs::read(&elsewhere).unwrap(), b"built elsewhere");
            let result = if replace {
                replace_entry(&destination, &workspace, || {})
            } else {
                link_into_place(&destination, &workspace)
            };
            assert!(result.is_err(), "{result:?}");
            assert!(!a.join("claims.rl").exists());
            assert!(!b.join("claims.rl").exists());
            std::fs::remove_file(&link).unwrap();
            symlink(&a, &link).unwrap();
        }
    }

    /// The inputs are identified by the handles they were read from: a path to an input that
    /// is repointed after the read must not let a replacement overwrite the file that was read.
    #[cfg(unix)]
    #[test]
    fn an_input_repointed_after_it_was_read_is_still_never_replaced() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let (v1, v2) = (dir.path().join("v1"), dir.path().join("v2"));
        std::fs::create_dir_all(&v1).unwrap();
        std::fs::create_dir_all(&v2).unwrap();
        std::fs::write(v1.join("claims.rl"), b"the draft that was read").unwrap();
        std::fs::write(v2.join("claims.rl"), b"another draft").unwrap();
        let current = dir.path().join("current");
        symlink(&v1, &current).unwrap();
        let input = current.join("claims.rl");
        let read = std::fs::File::open(&input).unwrap();
        std::fs::remove_file(&current).unwrap();
        symlink(&v2, &current).unwrap();
        let path = v1.join("claims.rl");
        let destination = Destination::open(&path, &[&read]).unwrap();
        let workspace = Workspace::create(&destination).unwrap();
        std::fs::write(workspace.store_path(), b"the new store").unwrap();
        let result = replace_entry(&destination, &workspace, || {});
        assert!(matches!(result, Err(StoreError::IsInput(_))), "{result:?}");
        assert_eq!(std::fs::read(&path).unwrap(), b"the draft that was read");
        drop(read);
    }

    /// Publishing needs permission to write to and search the store's directory, not to
    /// list it, with or without `replace`. Only where the directory is bound with a
    /// path-only handle (see `Destination::open`); elsewhere it must be readable.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_store_directory_that_cannot_be_listed_still_takes_the_store() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        if std::fs::metadata(dir.path()).unwrap().uid() == 0 {
            // Directory permissions do not bind root; CI runs this test unprivileged.
            return;
        }
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o300)).unwrap();
        let path = out.join("claims.rl");
        let draft = parse_draft(include_str!("../data/synthetic/draft.md")).unwrap();
        let log = parse_run_log(include_str!("../data/synthetic/runs.jsonl")).unwrap();
        let created = ingest(&path, "draft.md", &draft, &log, false);
        let replaced = ingest(&path, "draft.md", &draft, &log, true);
        std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(created.is_ok(), "{created:?}");
        assert!(replaced.is_ok(), "{replaced:?}");
        assert!(path.is_file());
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 1);
    }

    #[test]
    fn a_failed_hard_link_says_publication_needs_hard_links() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claims.rl");
        let destination = Destination::open(&path, &[]).unwrap();
        // The workspace holds no store, so the link fails.
        let workspace = Workspace::create(&destination).unwrap();
        let result = link_into_place(&destination, &workspace);
        let message = result.unwrap_err().to_string();
        assert!(
            message.contains("needs a file system that supports hard links"),
            "{message}"
        );
        assert!(!path.exists());
    }

    /// Two ingests without `replace` can both pass the first existence check; the one
    /// that publishes second must fail instead of replacing the first one's store.
    #[test]
    fn publishing_without_replace_never_overwrites_a_store_published_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claims.rl");
        let draft = parse_draft(include_str!("../data/synthetic/draft.md")).unwrap();
        let log = parse_run_log(include_str!("../data/synthetic/runs.jsonl")).unwrap();
        let destination = Destination::open(&path, &[]).unwrap();
        let workspace = Workspace::create(&destination).unwrap();
        std::fs::write(&path, b"the store another ingest published").unwrap();

        let result = publish(&workspace, "draft.md", &draft, &log, &destination, false);
        assert!(
            matches!(&result, Err(StoreError::Exists(p)) if p == &path),
            "{result:?}"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"the store another ingest published"
        );
        assert!(!workspace.holds_store());

        let replaced = publish(&workspace, "draft.md", &draft, &log, &destination, true);
        assert!(replaced.is_ok(), "{replaced:?}");
        assert_ne!(
            std::fs::read(&path).unwrap(),
            b"the store another ingest published"
        );
    }
}
