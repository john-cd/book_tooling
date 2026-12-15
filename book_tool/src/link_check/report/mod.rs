//! Read-only, deterministic HTTP review. No raw request URL is persisted.
//!
//! TODO Reviewed ??-??-2026.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::Path;

use anyhow::Context as _;
use anyhow::Result;
use anyhow::ensure;
use aws_lc_rs::digest::SHA256;
use aws_lc_rs::digest::digest;
use serde::Deserialize;
use serde::Serialize;
use tempfile::NamedTempFile;
use url::Url;

use super::visit_external_links;
use crate::common::Scope;
use crate::common::walk_directories_and_process_files;
use crate::links::AsyncLinkChecker;

/// A destination fingerprint maps to all its root-relative source paths.
type Findings = BTreeMap<String, BTreeSet<String>>;

/// Human-readable classification of the final response after retries and redirects.
#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Category {
    /// A successful final response.
    Reachable,
    /// HTTP 404 or 410.
    Missing,
    /// Authentication or permission required.
    Restricted,
    /// Unavailable, throttled or timed out.
    Transient,
    /// Another non-success result.
    Other,
}

/// Keep status classification independent from baseline policy.
fn category(status: Option<u16>) -> Category {
    match status {
        Some(200..=299) => Category::Reachable,
        Some(404 | 410) => Category::Missing,
        Some(401 | 403 | 407) => Category::Restricted,
        None | Some(408 | 429 | 500..=599) => Category::Transient,
        Some(_) => Category::Other,
    }
}

/// One-based line and UTF-8 byte column of a URL in source.
#[derive(Ord, PartialOrd, PartialEq, Eq, Serialize, Deserialize)]
struct Location {
    /// Physical source line.
    line: usize,
    /// Byte offset from line start plus one.
    column: usize,
}

/// One request shared by all references, keyed by SHA-256 of the normalized URL.
#[derive(Serialize, Deserialize)]
struct Destination {
    /// URL without credentials, query or fragment.
    display: String,
    /// Final HTTP code, absent for transport errors.
    status: Option<u16>,
    /// Interpretation of the final response.
    category: Category,
    /// All source positions grouped by path.
    sources: BTreeMap<String, BTreeSet<Location>>,
}

/// Compare by destination and source file, never by line or column.
#[derive(Default, Serialize, Deserialize)]
struct Changes {
    /// Newly confirmed missing destinations.
    new: Findings,
    /// Previously missing and still returning 404 or 410.
    known: Findings,
    /// Previously missing and now returning success in the same file.
    recovered: Findings,
    /// No affirmative evidence of recovery.
    unverified: Findings,
}

/// Stable schema for CI artifacts and explicitly selected comparison inputs.
#[derive(Serialize, Deserialize)]
struct Report {
    /// Incompatible report formats must not become empty baselines.
    version: u8,
    /// Files successfully parsed, including files without links.
    scanned: usize,
    /// Files that could not be read or parsed.
    skipped: BTreeSet<String>,
    /// Whether traversal, parsing and verification all completed.
    complete: bool,
    /// Destination fingerprint to observed result.
    destinations: BTreeMap<String, Destination>,
    /// Per-category destination counts.
    counts: BTreeMap<String, usize>,
    /// Comparison against the supplied report, or an empty baseline.
    changes: Changes,
}

/// Convert prior confirmed missing evidence to stable identities.
fn baseline(path: &Path) -> Result<Findings> {
    let report: Report = serde_json::from_slice(&fs::read(path)?)
        .map_err(|_error| anyhow::anyhow!("Invalid link report baseline"))?;
    ensure!(
        report.version == 1 && report.complete,
        "Expected a complete version 1 baseline"
    );
    let mut missing = Findings::new();
    for (id, item) in report.destinations {
        ensure!(
            id.len() == 64
                && id.bytes().all(|byte| byte.is_ascii_hexdigit())
                && !item.sources.is_empty()
                && item.category == category(item.status),
            "Invalid baseline destination"
        );
        if item.category == Category::Missing {
            missing.insert(id, item.sources.into_keys().collect());
        }
    }
    Ok(missing)
}

/// Only a successful observation at the same source can prove recovery.
fn compare(current: &BTreeMap<String, Destination>, previous: Findings) -> Changes {
    let mut changes = Changes::default();
    for (id, item) in current {
        if item.category == Category::Missing {
            for file in item.sources.keys() {
                let group = if previous.get(id).is_some_and(|files| files.contains(file)) {
                    &mut changes.known
                } else {
                    &mut changes.new
                };
                group.entry(id.clone()).or_default().insert(file.clone());
            }
        }
    }
    for (id, files) in previous {
        for file in files {
            let observed = current
                .get(&id)
                .filter(|item| item.sources.contains_key(&file));
            let group = match observed.map(|item| &item.category) {
                Some(Category::Missing) => continue,
                Some(Category::Reachable) => &mut changes.recovered,
                _ => &mut changes.unverified,
            };
            group.entry(id.clone()).or_default().insert(file);
        }
    }
    changes
}

/// Write a new report and return 0 for no regression, 2 for regression, 3 for incomplete
/// analysis, or 4 for both. Never rewrite a source or existing report.
///
/// # Errors
/// Returns an error for invalid inputs, unsafe outputs or failed report publication.
pub async fn review(root: &Path, output: &Path, prior: Option<&Path>, scope: &Scope) -> Result<u8> {
    let checker = AsyncLinkChecker::new()?;
    run(root, output, prior, scope, &checker).await
}

/// Validate before network access and publish atomically without replacing concurrent writes.
async fn run(
    root: &Path,
    output: &Path,
    prior: Option<&Path>,
    scope: &Scope,
    checker: &AsyncLinkChecker,
) -> Result<u8> {
    ensure!(root.is_dir(), "Expected a source directory");
    ensure!(
        matches!(output.symlink_metadata(), Err(error) if error.kind() == std::io::ErrorKind::NotFound),
        "Report must be a new file"
    );
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    ensure!(
        !parent.canonicalize()?.starts_with(root.canonicalize()?),
        "Report must be outside the source directory"
    );
    let previous = prior.map(baseline).transpose()?.unwrap_or_default();
    let mut temp = NamedTempFile::new_in(parent)?;
    let Scan {
        mut pending,
        skipped,
        scanned,
        traversed,
    } = scan(root, scope);
    let results = checker.check_urls(pending.keys().cloned()).await;
    let mut complete =
        traversed && scanned > 0 && skipped.is_empty() && results.len() == pending.len();
    let mut destinations = BTreeMap::new();
    for (url, result) in results {
        let mut item = pending.remove(&url).context("Unexpected checker result")?;
        item.status = result.status.map(|code| code.as_u16());
        item.category = category(item.status);
        complete &= item.category != Category::Transient;
        let mut id = String::with_capacity(64);
        for byte in digest(&SHA256, url.as_str().as_bytes()).as_ref() {
            write!(id, "{byte:02x}")?;
        }
        destinations.insert(id, item);
    }
    let changes = compare(&destinations, previous);
    complete &= changes.unverified.is_empty();
    let counts = BTreeMap::from([
        ("new".to_owned(), changes.new.len()),
        ("known".to_owned(), changes.known.len()),
        ("recovered".to_owned(), changes.recovered.len()),
        ("unverified".to_owned(), changes.unverified.len()),
    ]);
    let code = match (changes.new.is_empty(), complete) {
        (true, true) => 0,
        (false, true) => 2,
        (true, false) => 3,
        (false, false) => 4,
    };
    let report = Report {
        version: 1,
        scanned,
        skipped,
        complete,
        destinations,
        counts,
        changes,
    };
    serde_json::to_writer_pretty(&mut temp, &report)?;
    writeln!(temp)?;
    temp.persist_noclobber(output)?;
    Ok(code)
}

/// Keep the request URL private and include only the server and path in the report.
fn redacted(url: &Url) -> String {
    format!(
        "{}://{}",
        url.scheme(),
        &url[url::Position::BeforeHost..url::Position::AfterPath]
    )
}

/// Describes the requested source tree, including gaps before HTTP checks.
struct Scan {
    /// URLs with their original source positions.
    pending: BTreeMap<Url, Destination>,
    /// Unreadable or invalid paths.
    skipped: BTreeSet<String>,
    /// Number of successfully parsed files.
    scanned: usize,
    /// Whether directory enumeration completed.
    traversed: bool,
}

/// Parser URL slices borrow the original source. Resolve their positions before dropping it.
fn scan(root: &Path, scope: &Scope) -> Scan {
    let mut pending = BTreeMap::new();
    let mut skipped = BTreeSet::new();
    let mut scanned = 0;
    let traversal = walk_directories_and_process_files([root], scope, |path| {
        let file = path
            .strip_prefix(root)?
            .components()
            .map(|component| component.as_os_str().to_str().context("Non-UTF-8 path"))
            .collect::<Result<Vec<_>>>()?
            .join("/");
        let Ok(input) = fs::read_to_string(path) else {
            skipped.insert(file);
            return Ok(());
        };
        let Ok(doc) = parse_lib::parse_document("file", None, &input) else {
            skipped.insert(file);
            return Ok(());
        };
        scanned += 1;
        let lines: Vec<_> = std::iter::once(0)
            .chain(input.match_indices('\n').map(|(index, _)| index + 1))
            .collect();
        visit_external_links(&doc, None, |mut url, raw| {
            url.set_fragment(None);
            let offset = raw.as_ptr().addr().wrapping_sub(input.as_ptr().addr());
            if offset >= input.len() {
                skipped.insert(file.clone());
                return;
            }
            let line = lines.partition_point(|&index| index <= offset);
            let location = Location {
                line,
                column: offset - lines.get(line - 1).copied().unwrap_or_default() + 1,
            };
            let item = pending.entry(url.clone()).or_insert_with(|| Destination {
                display: redacted(&url),
                status: None,
                category: Category::Transient,
                sources: BTreeMap::new(),
            });
            item.sources
                .entry(file.clone())
                .or_default()
                .insert(location);
        });
        Ok(())
    });

    Scan {
        pending,
        skipped,
        scanned,
        traversed: traversal.is_ok(),
    }
}

#[cfg(test)]
mod tests;
