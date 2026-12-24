//! Sorts the changed paths of one drain before the watcher takes a lock.
//!
//! Most changes need a direct reindex of one file. A change below a directory
//! that a scan never enters needs nothing. A change that affects files which
//! got no event of their own, such as a moved directory, needs a full walk at
//! the next reconcile tick.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use hallouminate_domain::common::CorpusKey;
use hallouminate_domain::corpus::{CorpusPatterns, reachable_paths};

use super::{
    RegistrationId, WatchRoot, canonical_event_path, deepest_root, resolve_registration_config,
};
use crate::state::DaemonState;

/// Names of the files that change which other files a scan visits.
const IGNORE_FILES: [&str; 2] = [".gitignore", ".ignore"];

/// What a changed path is now.
#[derive(Clone, Copy)]
enum OnDisk {
    Directory,
    Leaf,
    Vanished,
}

struct Change {
    /// The path as the event reported it.
    event: PathBuf,
    canonical: PathBuf,
    on_disk: OnDisk,
    /// Whether the event can move or remove a whole directory.
    moved: bool,
}

impl Change {
    /// The directory whose scan this change can alter through ignore rules, or
    /// `None` for a path that holds no rules. Git applies a repository's rules
    /// only while its `.git` exists.
    fn ignore_rules_scope(&self) -> Option<&Path> {
        let name = self.canonical.file_name()?;
        let parent = self.canonical.parent()?;
        if IGNORE_FILES.iter().any(|file| name == *file) {
            return Some(parent);
        }
        if name == ".git" {
            return match self.on_disk {
                // Most Git commands touch this directory without moving it.
                OnDisk::Directory => self.moved.then_some(parent),
                OnDisk::Leaf | OnDisk::Vanished => Some(parent),
            };
        }
        if self.canonical.ends_with(".git/info/exclude") {
            return parent.parent()?.parent();
        }
        None
    }
}

/// The result of the file system checks for one drain.
#[derive(Default)]
struct Verdicts {
    reindex: Vec<PathBuf>,
    walk: Vec<WatchRoot>,
    /// Paths that may have been directories before, for each root that
    /// contains them.
    former_directories: Vec<(WatchRoot, HashSet<PathBuf>)>,
}

/// Returns the paths that need a direct reindex or prune, and makes a walk due
/// for each root that needs more than that.
pub(super) async fn paths_to_reindex(
    state: &DaemonState,
    roots: &[WatchRoot],
    paths: Vec<PathBuf>,
    moved: HashSet<PathBuf>,
) -> Vec<PathBuf> {
    let registry = state.watch_registry();
    let owned_roots = roots.to_vec();
    let checked = tokio::task::spawn_blocking(move || inspect(&owned_roots, paths, &moved)).await;
    let Verdicts {
        reindex,
        walk,
        former_directories,
    } = match checked {
        Ok(verdicts) => verdicts,
        Err(error) => {
            tracing::warn!(
                target: "hallouminate::daemon",
                error = %error,
                "watcher: could not check the changed paths; scanning every root",
            );
            registry.expire_all_walks();
            return Vec::new();
        }
    };
    for root in &walk {
        registry.expire_walks(registry.registrations_for_root(root));
    }
    for (root, paths) in &former_directories {
        if walk.contains(root) {
            continue;
        }
        let ids = registry.registrations_for_root(root);
        // A running walk can still add rows below a directory that is gone, so
        // look for one before the index lookup.
        if registry.walk_in_flight(&ids) || held_indexed_files(state, root, &ids, paths).await {
            registry.expire_walks(ids);
        }
    }
    reindex
}

fn inspect(roots: &[WatchRoot], paths: Vec<PathBuf>, moved: &HashSet<PathBuf>) -> Verdicts {
    let mut changes = Vec::with_capacity(paths.len());
    for event in paths {
        let canonical = canonical_event_path(roots, &event);
        let on_disk = match canonical.symlink_metadata() {
            Ok(meta) if meta.is_dir() => OnDisk::Directory,
            Ok(_) => OnDisk::Leaf,
            Err(_) => OnDisk::Vanished,
        };
        changes.push(Change {
            moved: moved.contains(&event),
            event,
            canonical,
            on_disk,
        });
    }
    let mut distinct: Vec<&WatchRoot> = Vec::new();
    for root in roots {
        if !distinct.contains(&root) {
            distinct.push(root);
        }
    }

    let mut verdicts = Verdicts::default();
    for root in distinct {
        match &root.canonical_file_root {
            Some(file) => inspect_file_root(roots, root, file, &changes, &mut verdicts),
            None => inspect_directory_root(roots, root, &changes, &mut verdicts),
        }
    }
    verdicts
}

/// The declared file of a file root is indexed whatever ignore rules say.
fn inspect_file_root(
    roots: &[WatchRoot],
    root: &WatchRoot,
    file: &Path,
    changes: &[Change],
    verdicts: &mut Verdicts,
) {
    let Ok(patterns) = CorpusPatterns::compile(&root.corpus) else {
        return;
    };
    for change in changes {
        let Ok(relative) = change.canonical.strip_prefix(&root.canonical_watched) else {
            continue;
        };
        if change.canonical != file || patterns.check(relative).is_err() {
            continue;
        }
        match change.on_disk {
            OnDisk::Directory => {}
            OnDisk::Leaf | OnDisk::Vanished => {
                if reindexes_directly(roots, root, change) {
                    verdicts.reindex.push(change.event.clone());
                } else {
                    verdicts.walk.push(root.clone());
                }
            }
        }
    }
}

fn inspect_directory_root(
    roots: &[WatchRoot],
    root: &WatchRoot,
    changes: &[Change],
    verdicts: &mut Verdicts,
) {
    // Nothing is indexed for a corpus with an invalid pattern.
    let Ok(patterns) = CorpusPatterns::compile(&root.corpus) else {
        return;
    };
    let mut needs_walk = false;
    let mut relevant = Vec::new();
    let mut rule_scopes = Vec::new();
    let mut probes = HashSet::new();
    for change in changes {
        if let Some(scope) = change.ignore_rules_scope() {
            match scope.strip_prefix(&root.canonical_watched) {
                // Ask about the directory: a rule file can hide itself.
                Ok(relative) if !relative.as_os_str().is_empty() => {
                    probes.insert(relative.to_path_buf());
                    rule_scopes.push(relative);
                }
                Ok(_) => needs_walk = true,
                Err(_) => needs_walk |= root.canonical_watched.starts_with(scope),
            }
        }
        let Ok(relative) = change.canonical.strip_prefix(&root.canonical_watched) else {
            continue;
        };
        if relative.as_os_str().is_empty() {
            // The root moved away or back, with changes that nothing reported.
            needs_walk |= change.moved;
            continue;
        }
        let accepted = patterns.check(relative).is_ok();
        if accepted || change.moved {
            probes.insert(relative.to_path_buf());
            relevant.push((change, relative, accepted));
        }
    }
    let reachable = if probes.is_empty() {
        probes
    } else {
        reachable_paths(&root.corpus, &root.watched, probes)
    };
    for scope in rule_scopes {
        needs_walk |= reachable.contains(scope);
    }

    let mut former_directories = HashSet::new();
    for (change, relative, accepted) in relevant {
        if !reachable.contains(relative) {
            // Where names ignore case, the old name of a page that changed
            // only its case still opens the page, but no scan returns it.
            needs_walk |= accepted && change.moved && has_another_name(&change.canonical);
            continue;
        }
        match change.on_disk {
            OnDisk::Directory => {
                needs_walk |= change.moved;
                continue;
            }
            // A file or symlink can replace a directory that moved away.
            OnDisk::Leaf | OnDisk::Vanished => {
                if change.moved {
                    former_directories.insert(change.canonical.clone());
                }
            }
        }
        if !accepted {
            continue;
        }
        if reindexes_directly(roots, root, change) {
            verdicts.reindex.push(change.event.clone());
        } else {
            needs_walk = true;
        }
    }
    if needs_walk {
        verdicts.walk.push(root.clone());
    }
    if !former_directories.is_empty() {
        verdicts
            .former_directories
            .push((root.clone(), former_directories));
    }
}

/// Whether a direct reindex of the change writes to the corpus of `root`. It
/// writes only to the deepest root, so an overlapping corpus that also holds
/// the file needs a walk.
fn reindexes_directly(roots: &[WatchRoot], root: &WatchRoot, change: &Change) -> bool {
    deepest_root(roots, &change.canonical) == Some(root)
}

/// Whether the file at `path` is stored under a name with other letter case.
fn has_another_name(path: &Path) -> bool {
    let Ok(stored) = path.canonicalize() else {
        return false;
    };
    stored.file_name() != path.file_name()
}

/// Whether the index has a file below one of `paths`. The events of a removed
/// or moved directory do not name the files that it held.
async fn held_indexed_files(
    state: &DaemonState,
    root: &WatchRoot,
    ids: &[RegistrationId],
    paths: &HashSet<PathBuf>,
) -> bool {
    let (corpus, cfg) = resolve_registration_config(state, root, ids);
    let resources = match state.resources_for(&cfg).await {
        Ok(resources) => resources,
        Err(error) => {
            tracing::warn!(target: "hallouminate::daemon", error = %error, "watcher: resources unavailable");
            return true;
        }
    };
    let corpus_key = CorpusKey {
        name: corpus.name,
        canonical_root: root.canonical_watched.clone(),
    };
    let mut directories = Vec::with_capacity(paths.len());
    for path in paths {
        // The index holds no file whose path is not UTF-8.
        if let Some(path) = path.to_str() {
            directories.push(path.to_owned());
        }
    }
    match resources
        .store
        .has_files_below(&corpus_key, &directories)
        .await
    {
        Ok(held) => held,
        Err(error) => {
            tracing::warn!(target: "hallouminate::daemon", error = %error, "watcher: could not look up indexed files");
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use hallouminate_domain::common::CorpusConfig;

    use super::*;
    use crate::watch::watch_roots_for;

    struct Fixture {
        _tmp: tempfile::TempDir,
        base: PathBuf,
        state: DaemonState,
        roots: Vec<WatchRoot>,
    }

    impl Fixture {
        /// Opens a daemon whose corpora cover `corpora`, given as name and
        /// directory below the base. No walk is due when this returns.
        async fn open(corpora: &[(&str, &str)]) -> Self {
            let tmp = tempfile::tempdir().expect("tempdir");
            let base = tmp.path().canonicalize().expect("canonical tempdir");
            std::fs::create_dir_all(base.join("repo/.git")).expect("create repository");
            let mut cfg = hallouminate_config::Config::default();
            cfg.embeddings.enabled = false;
            cfg.storage.ground_dir = base.join("ground").to_string_lossy().into_owned();
            let state = DaemonState::open(cfg, None).await.expect("open");
            let mut roots = Vec::new();
            for (name, directory) in corpora {
                let directory = base.join(directory);
                std::fs::create_dir_all(&directory).expect("create corpus root");
                let corpus = CorpusConfig {
                    name: (*name).into(),
                    paths: vec![directory.to_string_lossy().into_owned()],
                    globs: vec!["**/*.md".into()],
                    exclude: vec!["**/vendor/**".into()],
                    global: false,
                };
                let corpus_roots = watch_roots_for(&corpus);
                roots.extend(corpus_roots.clone());
                state
                    .watch_registry()
                    .seed_baseline(corpus, state.baseline_arc(), corpus_roots);
            }
            let fixture = Self {
                _tmp: tmp,
                base,
                state,
                roots,
            };
            fixture.take_due_walks();
            fixture
        }

        fn write(&self, relative: &str) -> PathBuf {
            let path = self.base.join(relative);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
            std::fs::write(&path, "# Page\n\nbody\n").expect("write file");
            path
        }

        async fn index(&self, page: PathBuf) {
            let _coord = crate::debt::OBSERVED_HARD_COORD.read().await;
            let mut failures = crate::watch::FailureCoalescer::new(Duration::ZERO, 1);
            let mut churn = crate::churn::ChurnTracker::new(u32::MAX, u32::MAX);
            crate::watch::process_change_batch(
                &self.state,
                &self.roots,
                vec![page],
                &mut failures,
                &mut churn,
            )
            .await;
        }

        async fn sort(&self, paths: &[PathBuf], moved: &[PathBuf]) -> Vec<PathBuf> {
            let moved = moved.iter().cloned().collect();
            let mut reindex =
                paths_to_reindex(&self.state, &self.roots, paths.to_vec(), moved).await;
            reindex.sort();
            reindex
        }

        /// Runs the walks that the next reconcile tick would queue, and
        /// returns the names of their corpora.
        fn take_due_walks(&self) -> Vec<String> {
            let registry = self.state.watch_registry();
            registry.mark_walks_due(Duration::from_secs(3600));
            let mut names = Vec::new();
            while let Some(id) = registry.begin_next_catch_up(1) {
                names.push(id.corpus_key.name.clone());
                registry.finish_catch_up(&id, Ok(()));
            }
            names.sort();
            names
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn changes_below_a_skipped_directory_need_nothing() {
        let fixture = Fixture::open(&[("docs", "repo")]).await;
        fixture.write("repo/keep.md");
        std::fs::write(fixture.base.join("repo/.gitignore"), "target/\n").expect("write ignore");
        let mut changed = Vec::new();
        for index in 0..2500 {
            changed.push(fixture.write(&format!("repo/target/deep/{index}.md")));
            changed.push(fixture.write(&format!("repo/vendor/deep/{index}.md")));
        }

        assert_eq!(
            fixture.sort(&changed, &changed).await,
            Vec::<PathBuf>::new()
        );
        assert_eq!(fixture.take_due_walks(), Vec::<String>::new());

        for directory in ["repo/target/deep", "repo/vendor/deep"] {
            std::fs::remove_dir_all(fixture.base.join(directory)).expect("remove output");
        }
        assert_eq!(
            fixture.sort(&changed, &changed).await,
            Vec::<PathBuf>::new()
        );
        assert_eq!(fixture.take_due_walks(), Vec::<String>::new());

        // Nothing shows any more that rules hid the files, so each one gets a
        // lookup. None has a row, so there is nothing to delete or walk.
        std::fs::remove_dir_all(fixture.base.join("repo/target")).expect("remove target");
        assert_eq!(fixture.sort(&changed, &changed).await.len(), 2500);
        assert_eq!(fixture.take_due_walks(), Vec::<String>::new());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_changed_or_deleted_file_needs_only_a_direct_reindex() {
        let fixture = Fixture::open(&[("docs", "repo")]).await;
        let present = fixture.write("repo/present.md");
        let deleted = fixture.base.join("repo/sub/deleted.md");
        let directory = fixture.base.join("repo/created");
        std::fs::create_dir(&directory).expect("create directory");
        let other = fixture.write("repo/notes.txt");
        // An editor writes a temporary file and renames it over the page.
        let temporary = fixture.base.join("repo/.present.md.tmp");
        let changed = [
            present.clone(),
            deleted.clone(),
            directory,
            other,
            temporary.clone(),
        ];

        let reindex = fixture
            .sort(&changed, &[present.clone(), deleted.clone(), temporary])
            .await;

        assert_eq!(reindex, [present, deleted]);
        assert_eq!(fixture.take_due_walks(), Vec::<String>::new());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_directory_that_moves_in_or_out_makes_one_walk_due() {
        let fixture = Fixture::open(&[("docs", "repo"), ("other", "elsewhere")]).await;
        let page = fixture.write("repo/guide/page.md");
        let guide = fixture.base.join("repo/guide");

        assert_eq!(
            fixture
                .sort(std::slice::from_ref(&guide), std::slice::from_ref(&guide))
                .await,
            Vec::<PathBuf>::new()
        );
        assert_eq!(fixture.take_due_walks(), ["docs"], "the directory moved in");

        fixture.index(page).await;
        std::fs::rename(&guide, fixture.base.join("away")).expect("move the directory out");
        assert_eq!(
            fixture
                .sort(std::slice::from_ref(&guide), std::slice::from_ref(&guide))
                .await,
            Vec::<PathBuf>::new()
        );
        assert_eq!(
            fixture.take_due_walks(),
            ["docs"],
            "the index still holds files of the directory"
        );
    }

    /// The sort sees one drain, so a file or directory can already be back at
    /// the path when it looks.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_file_that_replaces_an_indexed_directory_makes_a_walk_due() {
        let fixture = Fixture::open(&[("docs", "repo")]).await;
        let page = fixture.write("repo/guide/page.md");
        fixture.index(page).await;
        let guide = fixture.base.join("repo/guide");
        std::fs::rename(&guide, fixture.base.join("away")).expect("move the directory out");
        std::fs::write(&guide, "text").expect("write a file at the same path");

        fixture
            .sort(std::slice::from_ref(&guide), std::slice::from_ref(&guide))
            .await;

        assert_eq!(fixture.take_due_walks(), ["docs"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_root_that_moves_away_and_back_gets_a_walk() {
        let fixture = Fixture::open(&[("docs", "repo"), ("other", "elsewhere")]).await;
        let root = fixture.base.join("repo");

        fixture.sort(std::slice::from_ref(&root), &[]).await;
        assert_eq!(fixture.take_due_walks(), Vec::<String>::new());

        fixture
            .sort(std::slice::from_ref(&root), std::slice::from_ref(&root))
            .await;
        assert_eq!(fixture.take_due_walks(), ["docs"]);
    }

    /// The walk listed the files of the directory before it went away and adds
    /// their rows after the lookup.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_directory_that_leaves_during_a_walk_makes_another_walk_due() {
        let fixture = Fixture::open(&[("docs", "repo")]).await;
        let registry = fixture.state.watch_registry();
        registry.expire_all_walks();
        registry.mark_walks_due(Duration::from_secs(3600));
        let running = registry.begin_next_catch_up(1).expect("a walk starts");
        let gone = fixture.base.join("repo/guide");

        fixture
            .sort(std::slice::from_ref(&gone), std::slice::from_ref(&gone))
            .await;
        registry.finish_catch_up(&running, Ok(()));

        assert_eq!(fixture.take_due_walks(), ["docs"]);
    }

    #[cfg(any(target_os = "macos", windows))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rename_that_changes_only_the_case_makes_a_walk_due() {
        let fixture = Fixture::open(&[("docs", "repo")]).await;
        let old = fixture.write("repo/page.md");
        let new = fixture.base.join("repo/Page.md");
        std::fs::rename(&old, &new).expect("rename the page");
        let changed = [old, new.clone()];

        assert_eq!(fixture.sort(&changed, &changed).await, [new]);
        assert_eq!(fixture.take_due_walks(), ["docs"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn changed_ignore_rules_make_a_walk_due() {
        let fixture = Fixture::open(&[
            ("inner", "repo/notes/wiki"),
            ("other", "elsewhere"),
            ("outer", "repo"),
        ])
        .await;
        fixture.write("repo/target/page.md");
        std::fs::create_dir_all(fixture.base.join("repo/.git/info")).expect("create info");
        // The last pattern makes each rule file hide itself.
        let rules = "target/\n.*\n";
        for (path, expected) in [
            ("repo/.gitignore", vec!["inner", "outer"]),
            ("repo/.ignore", vec!["inner", "outer"]),
            ("repo/.git/info/exclude", vec!["inner", "outer"]),
            ("repo/notes/.gitignore", vec!["inner", "outer"]),
            ("repo/notes/wiki/.gitignore", vec!["inner", "outer"]),
            ("repo/target/.gitignore", vec![]),
        ] {
            let path = fixture.base.join(path);
            std::fs::write(&path, rules).expect("write rules");
            assert_eq!(
                fixture.sort(std::slice::from_ref(&path), &[]).await,
                Vec::<PathBuf>::new()
            );
            assert_eq!(fixture.take_due_walks(), expected, "{}", path.display());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_repository_that_appears_or_disappears_makes_a_walk_due() {
        let fixture = Fixture::open(&[("docs", "repo")]).await;
        let git = fixture.base.join("repo/.git");

        fixture.sort(std::slice::from_ref(&git), &[]).await;
        assert_eq!(
            fixture.take_due_walks(),
            Vec::<String>::new(),
            "a Git command changed the directory"
        );
        fixture
            .sort(std::slice::from_ref(&git), std::slice::from_ref(&git))
            .await;
        assert_eq!(fixture.take_due_walks(), ["docs"], "git init");
        std::fs::remove_dir_all(&git).expect("remove the repository");
        fixture
            .sort(std::slice::from_ref(&git), std::slice::from_ref(&git))
            .await;
        assert_eq!(fixture.take_due_walks(), ["docs"], "removed");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_overlapping_corpus_gets_a_walk_for_a_file_that_it_does_not_own() {
        let fixture = Fixture::open(&[("inner", "repo/wiki"), ("outer", "repo")]).await;
        let page = fixture.write("repo/wiki/page.md");

        let reindex = fixture.sort(std::slice::from_ref(&page), &[]).await;

        assert_eq!(reindex, [page], "the inner corpus owns the file");
        assert_eq!(fixture.take_due_walks(), ["outer"]);
    }
}
