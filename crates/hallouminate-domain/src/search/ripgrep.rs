//! Case-insensitive literal retrieval with ripgrep's matcher and file walker.
//!
//! The root pass and candidate-pool pass rank existing chunks. Lexical
//! fallback searches only explicit files with no indexed rows.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::path::Path;
use std::time::Instant;

use grep_matcher::Matcher;
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{BinaryDetection, SearcherBuilder, sinks::Bytes};
use ignore::{WalkBuilder, overrides::OverrideBuilder};
use tokio::sync::{Semaphore, oneshot};

use crate::common::{HallouminateError, Result, canonicalize_or_passthrough};

#[derive(Debug, Clone)]
pub struct RipgrepHit {
    /// Canonical path matching the indexer's file reference.
    pub file_ref: String,
    pub line: u64,
    /// Distinct lowercased, non-overlapping matches in appearance order.
    pub matched: Vec<String>,
}

/// Literal evidence and diagnostics from one search pass.
#[derive(Debug, Clone, Default)]
pub struct RipgrepRun {
    pub hits: Vec<RipgrepHit>,
    /// Whether collection stopped at the run-wide hit limit.
    pub truncated: bool,
    /// Wall-clock duration of the pass in milliseconds.
    pub elapsed_ms: u64,
    /// Matching lines with paths that cannot be represented as UTF-8.
    pub unparseable: usize,
}

const MIN_FILES_SPREAD: usize = 10;

// A cancelled scan can still be in a filesystem call. Keep its permit until
// the worker exits so repeated timeouts cannot fill the blocking pool.
static SCAN_SLOTS: Semaphore = Semaphore::const_new(8);
type Reply = oneshot::Sender<Result<RipgrepRun>>;

/// Searches files in deterministic order for any literal in `terms`.
///
/// Explicit files take precedence over ignore rules and glob overrides.
/// A per-file limit keeps a dense early file from consuming the hit budget.
/// Dropping this future stops the worker at its next cancellation check.
///
/// # Errors
///
/// Returns a search error for an invalid pattern or glob, or if a file
/// cannot be read and no other file supplied a usable hit.
pub async fn run(
    paths: &[String],
    terms: &[String],
    globs: &[String],
    max_hits: usize,
) -> Result<RipgrepRun> {
    if paths.is_empty() || terms.is_empty() || max_hits == 0 {
        return Ok(RipgrepRun::default());
    }
    let started = Instant::now();
    let permit = SCAN_SLOTS.acquire().await.map_err(search_error)?;
    let paths = paths.to_vec();
    let terms = terms.to_vec();
    let globs = globs.to_vec();
    let (reply, result) = oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        if reply.is_closed() {
            return;
        }
        let outcome = scan(&paths, &terms, &globs, max_hits, &reply);
        let _ = reply.send(outcome);
    });
    let mut run = result.await.map_err(search_error)??;
    run.elapsed_ms = started.elapsed().as_millis() as u64;
    Ok(run)
}

fn search_error(error: impl std::fmt::Display) -> HallouminateError {
    HallouminateError::Search(error.to_string())
}

fn scan(
    paths: &[String],
    terms: &[String],
    globs: &[String],
    max_hits: usize,
    reply: &Reply,
) -> Result<RipgrepRun> {
    let matcher = RegexMatcherBuilder::new()
        .fixed_strings(true)
        .case_insensitive(true)
        .line_terminator(Some(b'\n'))
        .ban_byte(Some(0))
        .build_many(terms)
        .map_err(search_error)?;
    let mut overrides = OverrideBuilder::new(std::env::current_dir()?);
    for glob in globs {
        overrides.add(glob).map_err(search_error)?;
    }
    let walk = WalkBuilder::from_iter(paths)
        .add_custom_ignore_filename(".rgignore")
        .overrides(overrides.build().map_err(search_error)?)
        .sort_by_file_path(Path::cmp)
        .build();
    let per_file_cap = max_hits.div_ceil(MIN_FILES_SPREAD).max(terms.len());
    let mut searcher = SearcherBuilder::new()
        .max_matches(Some(per_file_cap as u64))
        .heap_limit(Some(32 * 1024 * 1024))
        .build();
    // For up to ten explicit files rg normally uses mmap, which preserves
    // NUL bytes. Reproduce its line numbers without mapping mutable files.
    let mut explicit = BinaryDetection::none();
    for path in paths {
        if paths.len() > 10 || !Path::new(path).is_file() {
            explicit = BinaryDetection::convert(0);
            break;
        }
    }
    let mut run = RipgrepRun::default();
    let mut failure = None;
    for entry in walk {
        if reply.is_closed() {
            break;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                failure.get_or_insert_with(|| search_error(error));
                continue;
            }
        };
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let path = entry.path();
        searcher.set_binary_detection(if entry.depth() == 0 {
            explicit.clone()
        } else {
            BinaryDetection::quit(0)
        });
        let mut canonical = None;
        let sink = Bytes(|line, bytes: &[u8]| {
            if reply.is_closed() {
                return Ok(false);
            }
            if path.to_str().is_none() {
                run.unparseable += 1;
                return Ok(true);
            }
            let file_ref = canonical.get_or_insert_with(|| {
                canonicalize_or_passthrough(path)
                    .as_path()
                    .to_string_lossy()
                    .into_owned()
            });
            run.hits.push(RipgrepHit {
                file_ref: file_ref.clone(),
                line,
                matched: matched_terms(&matcher, bytes, reply)?,
            });
            run.truncated = run.hits.len() >= max_hits;
            Ok(!run.truncated)
        });
        let result = open_file(&entry)
            .and_then(|file| searcher.search_reader(&matcher, ScanReader { file, reply }, sink));
        if let Err(error) = result {
            failure.get_or_insert_with(|| search_error(format!("{}: {error}", path.display())));
        }
        if run.truncated {
            break;
        }
    }
    if run.hits.is_empty()
        && let Some(error) = failure
    {
        return Err(error);
    }
    Ok(run)
}

fn matched_terms(matcher: &RegexMatcher, bytes: &[u8], reply: &Reply) -> io::Result<Vec<String>> {
    let mut terms = Vec::new();
    matcher.find_iter(bytes, |m| {
        if let Ok(text) = std::str::from_utf8(&bytes[m]) {
            let term = text.to_lowercase();
            if !terms.contains(&term) {
                terms.push(term);
            }
        }
        !reply.is_closed()
    })?;
    Ok(terms)
}

fn open_file(entry: &ignore::DirEntry) -> io::Result<File> {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        // A file replaced with a FIFO after traversal must not block a worker.
        let mut flags = OFlags::NONBLOCK;
        if !entry.path_is_symlink() {
            flags |= OFlags::NOFOLLOW;
        }
        options.custom_flags(flags.bits() as i32);
    }
    let file = options.read(true).open(entry.path())?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    Ok(file)
}

struct ScanReader<'a> {
    file: File,
    reply: &'a Reply,
}

impl Read for ScanReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.reply.is_closed() {
            return Ok(0);
        }
        self.file.read(buf)
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn empty_inputs_short_circuit() {
        assert!(
            run(&[], &["q".to_string()], &[], 5)
                .await
                .unwrap()
                .hits
                .is_empty()
        );
        assert!(
            run(&["/tmp".into()], &[], &[], 5)
                .await
                .unwrap()
                .hits
                .is_empty()
        );
        assert!(
            run(&["/tmp".into()], &["q".to_string()], &[], 0)
                .await
                .unwrap()
                .hits
                .is_empty()
        );
    }

    #[tokio::test]
    async fn finds_literal_match_in_markdown_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("notes.md");
        std::fs::write(&path, "# Notes\n\nsome caerbannog beast here.\n").unwrap();
        let hits = run(
            &[dir.path().to_string_lossy().into_owned()],
            &["caerbannog".to_string()],
            &[],
            5,
        )
        .await
        .expect("literal search")
        .hits;
        assert_eq!(hits.len(), 1, "exactly one match in fixture");
        assert!(
            hits[0].file_ref.ends_with("notes.md"),
            "expected notes.md, got {}",
            hits[0].file_ref
        );
        assert_eq!(hits[0].line, 3);
        assert_eq!(hits[0].matched, vec!["caerbannog".to_string()]);
    }

    #[tokio::test]
    async fn globs_filter_includes_matching_extension() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("notes.txt"), "caerbannog beast here.\n").unwrap();
        let hits = run(
            &[dir.path().to_string_lossy().into_owned()],
            &["caerbannog".to_string()],
            &["**/*.txt".to_string()],
            5,
        )
        .await
        .expect("literal search")
        .hits;
        assert_eq!(
            hits.len(),
            1,
            "glob matching the fixture's extension must find it"
        );
    }

    #[tokio::test]
    async fn globs_filter_excludes_non_matching_extension() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("notes.txt"), "caerbannog beast here.\n").unwrap();
        let hits = run(
            &[dir.path().to_string_lossy().into_owned()],
            &["caerbannog".to_string()],
            &["**/*.md".to_string()],
            5,
        )
        .await
        .expect("literal search")
        .hits;
        assert!(
            hits.is_empty(),
            "glob not matching the fixture's extension must exclude it"
        );
    }

    /// A multi-word natural-language question must produce hits when its
    /// individual terms appear in the corpus, even though the question
    /// itself appears nowhere.
    ///
    /// This is the defect the per-term pass exists to fix. Passing the raw
    /// query as one literal returned zero files for every one of the
    /// original twelve evaluation queries, so the signal cost a subprocess
    /// spawn on every request and contributed nothing. The assertion on the
    /// whole-query form is what makes this test meaningful: without it, a
    /// regression to whole-query matching would still find the fixture via
    /// some other term and the test would pass.
    #[tokio::test]
    async fn natural_language_query_matches_per_term_though_the_phrase_does_not() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("melange.md"),
            "# Navigation\n\nGuild navigators fold space using melange.\n",
        )
        .expect("write fixture");
        let roots = [dir.path().to_string_lossy().into_owned()];
        let question = "why is the spice melange important to navigation";

        let terms = crate::search::terms::split_terms(question);
        let hits = run(&roots, &terms, &[], 10)
            .await
            .expect("per-term run")
            .hits;
        assert!(
            !hits.is_empty(),
            "per-term matching must find the fixture for a natural-language question"
        );
        assert!(
            hits.iter().any(|h| h.matched.contains(&"melange".into())),
            "the matching term must be reported so the caller can rank by term coverage"
        );

        // The whole question as a single literal matches nothing — which is
        // exactly the behaviour that made this signal dead weight.
        let whole = run(&roots, &[question.to_string()], &[], 10)
            .await
            .expect("whole-query run")
            .hits;
        assert!(
            whole.is_empty(),
            "the raw question appears nowhere in the corpus; got {} hits",
            whole.len()
        );
    }

    /// Repeated runs over the same tree must return the same hits in the
    /// same order, including when `max_hits` truncates.
    ///
    /// Ranking downstream is derived from this sequence, so a
    /// nondeterministic order makes search results irreproducible. rg walks
    /// in parallel by default and emits matches in whatever order its
    /// threads finish; truncating that mid-stream keeps a different subset
    /// each run. This caught a real regression — the evaluation moved by
    /// four queries between two identical runs before `--sort path` was
    /// added.
    #[tokio::test]
    async fn repeated_runs_return_identical_hits_even_when_truncated() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Enough files that a parallel walk has room to reorder them, and
        // enough matches that `max_hits` truncates well short of the total.
        for i in 0..24 {
            let path = dir.path().join(format!("page{i:02}.md"));
            std::fs::write(
                &path,
                "# Page\n\nshrubbery and swallow here.\nswallow again.\n",
            )
            .expect("write fixture");
        }
        let roots = [dir.path().to_string_lossy().into_owned()];
        let terms = ["shrubbery".to_string(), "swallow".to_string()];

        let first = run(&roots, &terms, &[], 10).await.expect("first run");
        assert_eq!(first.hits.len(), 10, "max_hits must actually truncate here");
        assert!(
            first.truncated,
            "collection stopped at max_hits, so truncated must be true"
        );
        for _ in 0..4 {
            let again = run(&roots, &terms, &[], 10).await.expect("repeat run");
            assert!(again.truncated, "every truncated run must report truncated");
            let a: Vec<_> = first
                .hits
                .iter()
                .map(|h| (&h.file_ref, h.line, &h.matched))
                .collect();
            let b: Vec<_> = again
                .hits
                .iter()
                .map(|h| (&h.file_ref, h.line, &h.matched))
                .collect();
            assert_eq!(a, b, "truncated rg output must be reproducible");
        }
    }

    /// A single common term is the case that motivates the per-file cap:
    /// under `--sort path` the alphabetically-first file is walked first,
    /// and without a cap its matches alone exhaust the run-wide budget, so
    /// every later file is ranked as though it never matched at all.
    #[tokio::test]
    async fn budget_spreads_across_files_instead_of_exhausting_on_the_first() {
        let dir = tempfile::tempdir().expect("tempdir");
        // `aaa.md` sorts first and on its own carries more matches than the
        // whole budget allows.
        let mut hot = String::from("# Hot\n\n");
        for _ in 0..50 {
            hot.push_str("shrubbery appears again.\n");
        }
        std::fs::write(dir.path().join("aaa.md"), hot).unwrap();
        for name in ["bbb.md", "ccc.md", "ddd.md"] {
            std::fs::write(dir.path().join(name), "# Page\n\nshrubbery here.\n").unwrap();
        }
        let hits = run(
            &[dir.path().to_string_lossy().into_owned()],
            &["shrubbery".to_string()],
            &[],
            6,
        )
        .await
        .expect("literal search")
        .hits;
        let files: std::collections::HashSet<&str> = hits
            .iter()
            .map(|h| {
                Path::new(&h.file_ref)
                    .file_name()
                    .expect("fixture filename")
                    .to_str()
                    .expect("UTF-8 fixture filename")
            })
            .collect();
        assert!(
            files.contains("bbb.md") && files.contains("ccc.md") && files.contains("ddd.md"),
            "later-sorting files must still contribute evidence even though \
             aaa.md alone could fill the budget; got {files:?}"
        );
    }

    #[tokio::test]
    async fn multiple_terms_match_different_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("a.md"), "# A\n\ncaerbannog beast.\n").unwrap();
        std::fs::write(dir.path().join("b.md"), "# B\n\nknight of ni.\n").unwrap();
        let hits = run(
            &[dir.path().to_string_lossy().into_owned()],
            &["caerbannog".to_string(), "ni".to_string()],
            &[],
            10,
        )
        .await
        .expect("literal search")
        .hits;
        let files: std::collections::HashSet<&str> = hits
            .iter()
            .map(|h| {
                Path::new(&h.file_ref)
                    .file_name()
                    .expect("fixture filename")
                    .to_str()
                    .expect("UTF-8 fixture filename")
            })
            .collect();
        assert_eq!(
            files,
            std::collections::HashSet::from(["a.md", "b.md"]),
            "both files must be matched by their own term"
        );
    }

    #[tokio::test]
    async fn only_some_terms_hit() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("a.md"), "# A\n\ncaerbannog beast.\n").unwrap();
        let hits = run(
            &[dir.path().to_string_lossy().into_owned()],
            &["caerbannog".to_string(), "nonexistentterm".to_string()],
            &[],
            10,
        )
        .await
        .expect("literal search")
        .hits;
        assert_eq!(hits.len(), 1, "only the matching term produces a hit");
        assert_eq!(hits[0].matched, vec!["caerbannog".to_string()]);
    }

    #[tokio::test]
    async fn limit_reached_returns_promptly_without_scanning_the_whole_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("big.md");
        let mut content = String::from("# Big\n\n");
        for _ in 0..20_000 {
            content.push_str("caerbannog beast appears again in the text\n");
        }
        std::fs::write(&path, content).unwrap();

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            run(
                &[dir.path().to_string_lossy().into_owned()],
                &["caerbannog".to_string()],
                &[],
                1,
            ),
        )
        .await
        .expect("collection must stop at the hit limit")
        .expect("literal search");

        assert_eq!(
            result.hits.len(),
            1,
            "limit of 1 must cap the returned hits"
        );
    }

    #[tokio::test]
    async fn no_lexical_match_returns_empty_ok_not_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("notes.md");
        std::fs::write(&path, "# Notes\n\nnothing relevant here.\n").unwrap();
        let hits = run(
            &[dir.path().to_string_lossy().into_owned()],
            &["caerbannog".to_string()],
            &[],
            5,
        )
        .await
        .expect("no hits must be Ok, not Err")
        .hits;
        assert!(hits.is_empty(), "expected no hits, got {hits:?}");
    }

    #[tokio::test]
    async fn missing_root_errors_with_the_path() {
        let err = run(
            &["/no/such/path/hallouminate-test".into()],
            &["q".to_string()],
            &[],
            5,
        )
        .await
        .expect_err("a missing root must surface as an error");
        let HallouminateError::Search(msg) = err else {
            panic!("expected Search variant, got {err:?}");
        };
        assert!(
            msg.contains("/no/such/path/hallouminate-test"),
            "expected the failing path, got: {msg}"
        );
    }

    #[test]
    fn dropping_the_receiver_stops_a_sparse_scan_between_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sparse.txt");
        std::fs::write(&path, b"abc").unwrap();
        let (reply, result) = oneshot::channel();
        let mut reader = ScanReader {
            file: File::open(&path).unwrap(),
            reply: &reply,
        };
        let mut buf = [0];
        assert_eq!(reader.read(&mut buf).unwrap(), 1);
        drop(result);
        assert_eq!(reader.read(&mut buf).unwrap(), 0);
        assert_eq!(reader.file.read(&mut buf).unwrap(), 1);
        assert_eq!(&buf, b"b");
    }

    #[tokio::test]
    async fn literal_search_without_rg_on_path() {
        let dir = tempfile::tempdir().unwrap();
        if std::env::var_os("HALLOUMINATE_NO_RG_CHILD").is_none() {
            // Isolate PATH without mutating the environment of other tests.
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .env("PATH", dir.path())
                .env("HALLOUMINATE_NO_RG_CHILD", "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let path = dir.path().join("00000.txt");
        std::fs::write(&path, "The quartzsignal carries a value.\n").unwrap();
        let result = run(
            &[dir.path().display().to_string()],
            &["quartzsignal".into()],
            &["**/*.txt".into()],
            10,
        )
        .await
        .unwrap();
        assert_eq!(result.hits.len(), 1);
        assert_eq!(result.hits[0].line, 1);
        assert_eq!(result.hits[0].matched, ["quartzsignal"]);
        assert_eq!(
            Path::new(&result.hits[0].file_ref),
            canonicalize_or_passthrough(&path).as_path()
        );
    }

    #[tokio::test]
    async fn reports_only_actual_non_overlapping_literals_in_appearance_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("terms.txt");
        let body = format!("fooXbar\r\n{}Café FOO.BAR foo.bar\r\n", " ".repeat(800));
        std::fs::write(&path, body).unwrap();
        let result = run(
            &[path.display().to_string()],
            &["foo.bar".into(), "oo.ba".into(), "CAFÉ".into()],
            &[],
            10,
        )
        .await
        .unwrap();
        assert_eq!(result.hits.len(), 1);
        assert_eq!(result.hits[0].line, 2);
        assert_eq!(result.hits[0].matched, ["café", "foo.bar"]);
    }

    #[tokio::test]
    async fn traversal_honors_ignores_and_glob_precedence_but_explicit_paths_win() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join(".git")).unwrap();
        for (ignore, name) in [
            (".gitignore", "git.txt"),
            (".ignore", "skip.txt"),
            (".rgignore", "rg.txt"),
        ] {
            std::fs::write(root.join(ignore), name).unwrap();
            std::fs::write(root.join(name), "marker").unwrap();
        }
        std::fs::write(root.join(".hidden.txt"), "marker").unwrap();
        std::fs::write(root.join("visible.txt"), "marker").unwrap();
        let roots = [root.display().to_string()];
        let terms = ["marker".into()];
        let result = run(&roots, &terms, &[], 10).await.unwrap();
        assert_eq!(result.hits.len(), 1);
        assert!(result.hits[0].file_ref.ends_with("visible.txt"));

        let globs = ["**/*.txt".into(), "!visible.txt".into()];
        let result = run(&roots, &terms, &globs, 10).await.unwrap();
        assert_eq!(result.hits.len(), 4);
        for (hit, name) in result
            .hits
            .iter()
            .zip([".hidden.txt", "git.txt", "rg.txt", "skip.txt"])
        {
            assert!(hit.file_ref.ends_with(name), "{hit:?}");
        }

        let paths = [
            root.join("skip.txt").display().to_string(),
            root.join("missing.txt").display().to_string(),
            root.join(".hidden.txt").display().to_string(),
        ];
        let result = run(&paths, &terms, &["*.md".into()], 10).await.unwrap();
        assert_eq!(result.hits.len(), 2);
        assert!(result.hits[0].file_ref.ends_with("skip.txt"));
        assert!(result.hits[1].file_ref.ends_with(".hidden.txt"));
    }

    #[tokio::test]
    async fn binary_detection_differs_for_explicit_files_and_walked_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("binary.txt");
        std::fs::write(&file, b"before\0needle\n").unwrap();
        let terms = ["needle".into()];
        let result = run(&[dir.path().display().to_string()], &terms, &[], 10)
            .await
            .unwrap();
        assert!(result.hits.is_empty());
        for (count, line) in [(1, 1), (10, 1), (11, 2)] {
            let paths = vec![file.display().to_string(); count];
            let result = run(&paths, &terms, &[], 10).await.unwrap();
            assert_eq!(result.hits.len(), count.min(10));
            assert_eq!(result.hits[0].line, line);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_explicit_symlinks_are_followed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file.txt");
        std::fs::write(&file, "needle\n").unwrap();
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        for root in [dir.path(), link.as_path()] {
            let result = run(&[root.display().to_string()], &["needle".into()], &[], 10)
                .await
                .unwrap();
            assert_eq!(result.hits.len(), 1);
            assert_eq!(
                Path::new(&result.hits[0].file_ref),
                file.canonicalize().unwrap()
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unrepresentable_paths_are_counted_but_not_mapped_lossily() {
        use std::os::unix::ffi::OsStrExt;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(std::ffi::OsStr::from_bytes(b"bad\xff.txt"));
        std::fs::write(&file, "needle\nneedle\n").unwrap();
        let result = run(
            &[dir.path().display().to_string()],
            &["needle".into()],
            &[],
            10,
        )
        .await
        .unwrap();
        assert!(result.hits.is_empty());
        assert_eq!(result.unparseable, 1);
    }
}
