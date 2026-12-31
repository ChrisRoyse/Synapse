//! Which files a shell command changed: the watched folders are listed before the
//! command starts and again when it ends, and the two lists are compared.
//!
//! Files are compared by size and modified time, so nothing is opened. Anything else
//! writing to the same folders meanwhile shows up too; the report cannot tell who wrote.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs, io,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex, PoisonError},
    time::{Duration, Instant, SystemTime},
};

use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};
use synapse_core::error_codes;

use super::super::{ErrorData, mcp_error};

/// Finished background jobs whose report is kept for later status calls.
const KEPT_REPORTS: usize = 256;

/// Asks `shell` to report what a command changed.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WatchFiles {
    /// Folders to compare before and after, absolute or relative to `working_dir`.
    /// Omit for `working_dir` itself.
    #[serde(default)]
    pub folders: Vec<String>,
    /// Files or folders the command is meant to change. Changes anywhere else in the
    /// watched folders are marked outside. Omit to mark nothing.
    #[serde(default)]
    pub may_change: Option<Vec<String>>,
}

#[derive(Clone, Debug, Default, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FileChanges {
    pub folders: Vec<String>,
    /// New files. A new folder is one line with its file count.
    pub added: Vec<String>,
    pub edited: Vec<String>,
    pub deleted: Vec<String>,
    /// The changes above that fall outside `may_change`.
    pub outside: Vec<String>,
    /// Folders that could not be read, so changes in them are unknown.
    pub unreadable: Vec<String>,
    pub files_watched: usize,
    /// Time spent listing files, on top of the command itself.
    pub listing_ms: u64,
}

#[derive(Clone, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
    /// Linux also records when the content or details last changed, which a program
    /// cannot set back.
    changed: (i64, i64),
}

#[derive(Default)]
struct Listing {
    files: BTreeMap<PathBuf, Stamp>,
    folders: BTreeSet<PathBuf>,
    unreadable: BTreeSet<PathBuf>,
}

/// The watched folders as they were before the command started.
pub struct Watch {
    roots: Vec<PathBuf>,
    may_change: Option<Vec<PathBuf>>,
    before: Listing,
    listing: Duration,
}

enum Report {
    Running,
    Done(Result<FileChanges, String>),
}

static REPORTS: LazyLock<Mutex<HashMap<String, (Instant, Report)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

impl Watch {
    pub async fn start(params: WatchFiles, working_dir: Option<String>) -> Result<Self, ErrorData> {
        let base = working_dir.map(PathBuf::from);
        if params.folders.is_empty() && base.is_none() {
            return Err(invalid(
                "watch_files needs folders, or a working_dir to watch; the command was not run",
            ));
        }
        let resolve = |path: &String| -> Result<PathBuf, ErrorData> {
            let path = Path::new(path);
            match &base {
                _ if path.is_absolute() => Ok(clean(path)),
                Some(base) => Ok(clean(&base.join(path))),
                None => Err(invalid(format!(
                    "watch_files path {} is relative but no working_dir was given; the command was not run",
                    path.display()
                ))),
            }
        };
        let mut roots = params
            .folders
            .iter()
            .map(resolve)
            .collect::<Result<Vec<_>, _>>()?;
        if roots.is_empty() {
            roots.extend(base.as_deref().map(clean));
        }
        // A folder inside another watched one would be listed twice.
        roots.sort();
        roots.dedup_by(|inner, outer| inner.starts_with(&*outer));
        let may_change = params
            .may_change
            .map(|paths| paths.iter().map(resolve).collect::<Result<Vec<_>, _>>())
            .transpose()?;
        for root in &roots {
            if !root.is_dir() {
                return Err(invalid(format!(
                    "watch_files folder {} does not exist; the command was not run",
                    root.display()
                )));
            }
        }
        let started = Instant::now();
        let (roots, before) = off_thread(move || {
            let before = list(&roots);
            (roots, before)
        })
        .await?;
        Ok(Self {
            roots,
            may_change,
            before,
            listing: started.elapsed(),
        })
    }

    pub async fn finish(self) -> Result<FileChanges, ErrorData> {
        off_thread(move || self.compare()).await
    }

    /// Reports on a background job as soon as it ends, so later edits by others are
    /// not blamed on it.
    pub fn finish_with_job(self, job_id: String, session_id: String) {
        remember(&job_id, Report::Running);
        tokio::spawn(async move {
            let report = loop {
                match super::shell_job_finished(&job_id, &session_id).await {
                    Ok(true) => {
                        break self
                            .finish()
                            .await
                            .map_err(|error| error.message.to_string());
                    }
                    Ok(false) => tokio::time::sleep(Duration::from_millis(250)).await,
                    Err(error) => break Err(error),
                }
            };
            remember(&job_id, Report::Done(report));
        });
    }

    fn compare(self) -> FileChanges {
        let started = Instant::now();
        let after = list(&self.roots);
        let mut report = FileChanges {
            folders: self.roots.iter().map(|root| show(root)).collect(),
            files_watched: self.before.files.len(),
            ..FileChanges::default()
        };
        // Folders unreadable on either side say nothing about what is in them.
        let unknown = &self.before.unreadable | &after.unreadable;
        let known = |path: &Path| !unknown.iter().any(|folder| path.starts_with(folder));
        let outside = |path: &Path| {
            self.may_change
                .as_ref()
                .is_some_and(|allowed| !allowed.iter().any(|allowed| path.starts_with(allowed)))
        };
        let gone = |from: &Listing, to: &Listing| {
            from.files
                .keys()
                .filter(|path| !to.files.contains_key(*path) && known(path))
                .cloned()
                .collect::<Vec<_>>()
        };
        for (paths, folders, lines) in [
            (
                gone(&after, &self.before),
                &self.before.folders,
                &mut report.added,
            ),
            (
                gone(&self.before, &after),
                &after.folders,
                &mut report.deleted,
            ),
        ] {
            for (path, files, is_outside) in by_whole_folder(&paths, folders, &outside) {
                let line = files.map_or_else(
                    || show(&path),
                    |files| {
                        format!(
                            "{}{} ({files} files)",
                            show(&path),
                            std::path::MAIN_SEPARATOR
                        )
                    },
                );
                if is_outside {
                    report.outside.push(line.clone());
                }
                lines.push(line);
            }
        }
        for (path, stamp) in &after.files {
            if self
                .before
                .files
                .get(path)
                .is_some_and(|before| before != stamp)
            {
                if outside(path) {
                    report.outside.push(show(path));
                }
                report.edited.push(show(path));
            }
        }
        report.unreadable = unknown.iter().map(|folder| show(folder)).collect();
        report.listing_ms =
            u64::try_from((self.listing + started.elapsed()).as_millis()).unwrap_or(u64::MAX);
        report
    }
}

/// What a background job changed. `Ok(None)` when it was not watched or still runs.
pub fn job_report(job_id: &str, running: bool) -> Result<Option<FileChanges>, ErrorData> {
    let reports = REPORTS.lock().unwrap_or_else(PoisonError::into_inner);
    match reports.get(job_id) {
        Some((_, Report::Done(Ok(changes)))) if !running => Ok(Some(changes.clone())),
        Some((_, Report::Done(Err(error)))) if !running => Err(mcp_error(
            error_codes::TOOL_INTERNAL_ERROR,
            format!("the job ended, but its changed files could not be listed: {error}"),
        )),
        _ => Ok(None),
    }
}

/// Waits for the report of a job that has ended. False when it is still being made.
pub async fn job_report_ready(job_id: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let pending = {
            let reports = REPORTS.lock().unwrap_or_else(PoisonError::into_inner);
            matches!(reports.get(job_id), Some((_, Report::Running)))
        };
        if !pending || Instant::now() > deadline {
            return !pending;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn remember(job_id: &str, report: Report) {
    let mut reports = REPORTS.lock().unwrap_or_else(PoisonError::into_inner);
    reports.insert(job_id.to_owned(), (Instant::now(), report));
    if reports.len() > KEPT_REPORTS
        && let Some(oldest) = reports
            .iter()
            .filter(|(_, (_, report))| matches!(report, Report::Done(_)))
            .min_by_key(|(_, (at, _))| *at)
            .map(|(id, _)| id.clone())
    {
        reports.remove(&oldest);
    }
}

/// Folds files whose folder exists on one side only into that one folder.
/// Yields the path, the file count when it is a folder, and whether it is outside.
fn by_whole_folder(
    paths: &[PathBuf],
    other_side: &BTreeSet<PathBuf>,
    outside: &impl Fn(&Path) -> bool,
) -> Vec<(PathBuf, Option<usize>, bool)> {
    let mut folded: BTreeMap<(PathBuf, bool), usize> = BTreeMap::new();
    let mut single = Vec::new();
    for path in paths {
        let is_outside = outside(path);
        let whole = path
            .ancestors()
            .skip(1)
            .take_while(|folder| !other_side.contains(*folder))
            .last();
        match whole {
            Some(folder) => {
                *folded
                    .entry((folder.to_path_buf(), is_outside))
                    .or_default() += 1;
            }
            None => single.push((path.clone(), None, is_outside)),
        }
    }
    single.extend(
        folded
            .into_iter()
            .map(|((folder, is_outside), files)| (folder, Some(files), is_outside)),
    );
    single.sort();
    single
}

fn list(roots: &[PathBuf]) -> Listing {
    let mut listing = Listing::default();
    let mut waiting = roots.to_vec();
    while let Some(folder) = waiting.pop() {
        let entries = match fs::read_dir(&folder) {
            Ok(entries) => entries,
            // Deleted while listing: simply not there any more.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => {
                listing.unreadable.insert(folder);
                continue;
            }
        };
        for entry in entries {
            let Ok(entry) = entry else {
                listing.unreadable.insert(folder.clone());
                break;
            };
            // Never follows links, so a link to a parent cannot loop.
            let Ok(details) = entry.metadata() else {
                continue;
            };
            if details.is_dir() {
                waiting.push(entry.path());
            } else {
                listing.files.insert(entry.path(), stamp(&details));
            }
        }
        listing.folders.insert(folder);
    }
    listing
}

fn stamp(details: &fs::Metadata) -> Stamp {
    #[cfg(unix)]
    let changed = {
        use std::os::unix::fs::MetadataExt as _;
        (details.ctime(), details.ctime_nsec())
    };
    #[cfg(not(unix))]
    let changed = (0, 0);
    Stamp {
        len: details.len(),
        modified: details.modified().ok(),
        changed,
    }
}

/// Removes `.` and `..` so paths compare by their parts.
fn clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    out
}

fn show(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn invalid(message: impl Into<String>) -> ErrorData {
    mcp_error(error_codes::TOOL_PARAMS_INVALID, message)
}

async fn off_thread<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ErrorData> {
    tokio::task::spawn_blocking(work).await.map_err(|error| {
        mcp_error(
            error_codes::TOOL_INTERNAL_ERROR,
            format!("listing the watched folders did not finish: {error}"),
        )
    })
}
