<!-- TODO Reviewed ??-??-2026. -->

# Requirements

## Functional Requirements

- **Directive Expansion**: Automatically resolve and replace custom templates like `{{cat xyz}}` or `{{#crate my_crate}}` with expanded Markdown/HTML badges and links.
- **Reference-style Conversion**: Transform "naked" URLs (`https://...`) and inline links (`[text](url)`) into reference-style links for improved source readability.
- **Link Integrity**: Asynchronously verify external HTTP/HTTPS links and identify broken references.
- **Reference Definition Management**: Detect and optionally prune unused Markdown reference definitions (`[label]: url`) to keep documents clean.
- **Content-Aware Search**: Provide a CLI search tool that looks at the plain-text content of documents, bypassing Markdown formatting and metadata.
- **HTML Comment Auditing**: Extract and aggregate HTML comments across multiple files for review.

## External link review for documentation teams

Proposal [#109](https://github.com/john-cd/book_tooling/issues/109) | [Proposed design](architecture.md#proposed-design-for-external-link-review-for-documentation-teams)

A release editor should be able to tell which external links have newly disappeared and where to
fix them. Offer an opt-in, read-only comparison with a prior report and leave default link
checks unchanged.

Separate confirmed missing pages (404 or 410), restricted access, transient errors and
incomplete traversal. Identify every source location without exposing sensitive URLs.
Distinguish new from known failures and require successful evidence to report recovery. Never
rewrite a source or promote a baseline during comparison.

**Acceptance example.** Use a local HTTP server with a known 404, a new 410 referenced twice, a
redirect to a good page, a 403, a 429, a 503 and a timeout. Report a single new missing
destination with both locations. A timeout for the known 404 leaves it unverified. A skipped
chapter marks the run incomplete.

**Proposed pilot.** Replay two documentation revisions with an injected outage and a new 404.
Count unnecessary release blocks and time to locate the broken source. Offer a supported CI
setup only if a maintainer wants repeat runs.

## Non-Functional Requirements

- **High Performance**: Utilize the `winnow` parser and `tokio` async runtime to process large document sets efficiently.
- **Non-Destructive Processing**: Ensure that transformations preserve original document structure and formatting as much as possible.
- **Zero-Copy Parsing**: Use Rust lifetimes to avoid unnecessary allocations during AST generation.
- **Robustness**: Correctly handle complex Markdown edge cases, such as escaped characters, nested formatting, and content within code blocks.
- **Atomic Operations**: Use temporary file swapping to prevent data loss during file updates.
