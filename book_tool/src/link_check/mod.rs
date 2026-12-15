//! Verifies external links in Markdown documents.
//!
//! TODO Reviewed ??-??-2026.

use std::collections::HashSet;
use std::path::PathBuf;

use anyhow::Result;
use parse_lib::ast::AutolinkData;
use parse_lib::ast::InlineImageData;
use parse_lib::ast::InlineLinkData;
use parse_lib::ast::ReferenceDefinitionData;
use parse_lib::visit::Visitor;
use url::Url;

use crate::common::Scope;
use crate::common::walk_directories_and_process_files;
use crate::common::walk_parsed_markdown_files;
use crate::common::warn_and_continue_on_parse_failure;
use crate::links::AsyncLinkChecker;
use crate::refdefs::find_unused_refdefs_in_scopes;
use crate::refdefs::normalize_reference_label;
use crate::refdefs::remove_proven_unused_refdefs;

/// Collects the external http(s) URLs of `doc`, skipping links that use unused reference
/// definitions.
fn collect_active_external_links(
    doc: &parse_lib::Document<'_>,
    unused_refdefs: Option<&HashSet<String>>,
) -> HashSet<Url> {
    let mut urls = HashSet::new();
    visit_external_links(doc, unused_refdefs, |url, _| {
        urls.insert(url);
    });
    urls
}

mod report;

pub use report::review;

/// Keep the original URL slice for byte-accurate source locations before deduplication.
fn visit_external_links(
    doc: &parse_lib::Document<'_>,
    unused_refdefs: Option<&HashSet<String>>,
    mut record: impl FnMut(Url, &str),
) {
    /// Collects external URL occurrences while visiting a parsed Markdown document.
    struct ActiveLinkCollector<'a> {
        /// HTTP and HTTPS destinations found in the document.
        record: &'a mut dyn FnMut(Url, &str),
        /// Labels of definitions to skip because analysis proved them unused.
        unused_refdefs: Option<&'a HashSet<String>>,
    }

    impl ActiveLinkCollector<'_> {
        /// Adds `url` to the collected set when it parses as an http or https URL.
        fn add_url(&mut self, url: &str) {
            if let Ok(parsed) = Url::parse(url)
                && matches!(parsed.scheme(), "http" | "https")
            {
                (self.record)(parsed, url);
            }
        }
    }

    impl<'ast> Visitor<'ast> for ActiveLinkCollector<'_> {
        /// Collects the destination of an inline link.
        fn visit_inline_link(&mut self, data: &'ast InlineLinkData<'ast>) {
            self.add_url(data.url);
        }

        /// Collects the destination of an autolink.
        fn visit_autolink(&mut self, data: &'ast AutolinkData<'ast>) {
            self.add_url(data.url);
        }

        /// Collects the source URL of an inline image.
        fn visit_inline_image(&mut self, data: &'ast InlineImageData<'ast>) {
            self.add_url(data.url);
        }

        /// Collects the destination of a reference definition unless it is unused.
        fn visit_reference_definition(&mut self, data: &'ast ReferenceDefinitionData<'ast>) {
            if self.unused_refdefs.is_some_and(|unused| {
                unused.iter().any(|label| {
                    normalize_reference_label(label) == normalize_reference_label(data.label)
                })
            }) {
                return;
            }

            self.add_url(data.url);
        }
    }

    let mut collector = ActiveLinkCollector {
        record: &mut record,
        unused_refdefs,
    };
    collector.visit_document(doc);
}

/// When `check_refdefs` is `true`, the workflow reports unused reference definitions.
/// When `delete_unused` is also `true`, those definitions are removed before link verification.
/// # Errors
/// Returns an error if a directory cannot be processed, a link is broken, or unused definitions
/// cannot be deleted.
#[expect(
    clippy::too_many_lines,
    reason = "Linear workflow: check links, report them, then optionally clean up definitions."
)]
pub async fn execute(
    directories: Vec<PathBuf>,
    check_refdefs: bool,
    delete_unused: bool,
    scope: &Scope,
) -> Result<()> {
    if delete_unused && !check_refdefs {
        anyhow::bail!("--delete requires --refdefs to be enabled");
    }

    tracing::info!(
        directory_count = directories.len(),
        check_refdefs,
        delete_unused,
        "Starting external link verification workflow"
    );

    let checker = AsyncLinkChecker::new()?;
    let mut all_links = HashSet::new();

    // Reference checks include the shared definitions by default. An explicit
    // exclusion remains after removing the default entry.
    let mut scope = scope.clone();
    if check_refdefs
        && let Some(default_exclusion) = scope
            .excluded_filenames
            .iter()
            .position(|filename| filename == "refs.incl.md")
    {
        scope.excluded_filenames.remove(default_exclusion);
    }

    let refdef_analysis = if check_refdefs {
        let mut analysis = find_unused_refdefs_in_scopes(&directories)?;
        if analysis.unused_by_file.is_empty() {
            println!("No unused reference definitions found.");
        } else {
            let mut reports = analysis.unused_by_file.iter().collect::<Vec<_>>();
            reports.sort_by(|left, right| left.0.cmp(right.0));
            for (path, labels) in reports {
                let mut labels = labels.iter().cloned().collect::<Vec<_>>();
                labels.sort();
                println!(
                    "Unused reference definitions in {}: {}",
                    path.display(),
                    labels.join(", ")
                );
            }
        }

        if delete_unused {
            let mut eligible = HashSet::new();
            walk_directories_and_process_files(&directories, &scope, |path| {
                eligible.insert(path.canonicalize()?);
                Ok(())
            })?;
            let unused = analysis.unused_by_file.clone();
            analysis
                .unused_by_file
                .retain(|path, _| eligible.contains(path));
            remove_proven_unused_refdefs(&analysis)?;
            analysis.unused_by_file = unused;
        }
        Some(analysis)
    } else {
        None
    };

    walk_parsed_markdown_files(
        &directories,
        &scope,
        |path, doc| {
            let unused = if let Some(analysis) = &refdef_analysis {
                let canonical = path.canonicalize()?;
                analysis.unused_by_file.get(&canonical)
            } else {
                None
            };

            let active_links = collect_active_external_links(doc, unused);
            tracing::debug!(
                path = %path.display(),
                active_link_count = active_links.len(),
                "Collected active external links from file"
            );
            all_links.extend(active_links);

            Ok(())
        },
        warn_and_continue_on_parse_failure,
    )?;

    tracing::info!(
        unique_external_links = all_links.len(),
        "Finished collecting links"
    );

    println!(
        "Found {} unique external links. Verifying...",
        all_links.len()
    );

    let mut results = checker.check_urls(all_links).await;
    results.sort_by(|(left, _), (right, _)| left.as_str().cmp(right.as_str()));
    let verified_links = results.len();

    let mut broken_links = 0_usize;
    for (url, result) in results {
        if result.success {
            tracing::info!("OK: {}", url);
        } else {
            broken_links += 1;
            // Printed directly so the evidence survives any tracing filter.
            eprintln!("BROKEN: {url} ({})", result.describe());
        }
    }

    if broken_links > 0 {
        anyhow::bail!("Found {broken_links} broken links.");
    }
    tracing::info!(verified_links, "All external links verified successfully");
    println!("All links verified successfully.");
    Ok(())
}

/// Tests for active URL selection and link-check outcomes.
#[cfg(test)]
mod tests {
    use super::*;

    /// Collects sorted active HTTP and HTTPS URLs from fixture Markdown, optionally ignoring unused
    /// reference labels.
    ///
    /// # Panics
    /// Panics if the fixture Markdown cannot be parsed.
    fn active(source: &str, unused: Option<&HashSet<String>>) -> Vec<String> {
        let doc = parse_lib::parse_document("t", None, source).expect("parses");
        let mut found: Vec<_> = collect_active_external_links(&doc, unused)
            .into_iter()
            .map(String::from)
            .collect();
        found.sort();
        found
    }

    /// Checks that only HTTP and HTTPS destinations are eligible for network verification.
    #[test]
    fn only_http_and_https_links_are_collected() {
        let found = active(
            "[a](https://a.example/) [m](mailto:x@y.z) <http://b.example/> ![i](ftp://c.example/x)\n",
            None,
        );
        assert_eq!(found, ["http://b.example/", "https://a.example/"]);
    }

    /// Checks that filtering unused definitions applies normalized reference labels.
    #[test]
    fn unused_definitions_are_skipped_case_and_space_insensitively() {
        let source = "[Keep Me]: https://keep.example/\n[Drop  Me]: https://drop.example/\n";
        let unused = HashSet::from(["drop me".to_owned()]);
        assert_eq!(active(source, Some(&unused)), ["https://keep.example/"]);
        assert_eq!(active(source, None).len(), 2);
    }

    /// Checks that unused filtering recognizes full Unicode case-fold equivalents.
    #[test]
    fn unused_case_fold_equivalent_definitions_are_skipped() {
        let source = "[Stra\u{df}e]: https://drop.example/\n[Keep]: https://keep.example/\n";
        let unused = HashSet::from(["STRASSE".to_owned()]);
        assert_eq!(active(source, Some(&unused)), ["https://keep.example/"]);
    }

    /// Removes or resets the without refdefs is rejected state owned by active link collector,
    /// preventing stale data from affecting later work.
    #[tokio::test]
    async fn delete_without_refdefs_is_rejected() {
        let err = execute(vec![], false, true, &Scope::default())
            .await
            .expect_err("invalid flag combination");
        assert!(
            err.to_string().contains("--delete requires --refdefs"),
            "{err}"
        );
    }

    /// Checks that a chapter with only local links passes without an HTTP request.
    #[tokio::test]
    async fn directory_without_external_links_verifies_trivially() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("a.md"), "[local](other.md)\n")?;
        execute(
            vec![dir.path().to_path_buf()],
            false,
            false,
            &Scope::default(),
        )
        .await
    }

    /// Checks that link verification reports missing input directories.
    #[tokio::test]
    async fn missing_directory_is_an_error() {
        let dir = tempfile::tempdir().expect("temp dir");
        execute(
            vec![dir.path().join("absent")],
            false,
            false,
            &Scope::default(),
        )
        .await
        .expect_err("missing directory");
    }
}
