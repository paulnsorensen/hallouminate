//! Sorts the changed paths of one drain before the watcher takes a lock.
//!
//! Most changes need a direct reindex of one file. A change below a directory
//! that a scan never enters needs nothing. A change that affects files which
//! got no event of their own, such as a moved directory, needs a full walk at
//! the next reconcile tick.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use hallouminate_domain::common::CorpusKey;
use hallouminate_domain::corpus::{ensure_corpus_allows_relative, reachable_paths};
use hallouminate_domain::indexer::ChunkStore as _;

use super::{WatchRoot, canonical_event_path, owning_corpus, resolve_registration_config};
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

/// The result of the file system checks for one drain.
#[derive(Default)]
struct Verdicts {
    reindex: Vec<PathBuf>,
    walk: Vec<WatchRoot>,
    /// Paths that may have been directories, for each root that contained them.
    vanished: Vec<(WatchRoot, HashSet<PathBuf>)>,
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
        vanished,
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
    for (root, paths) in &vanished {
        if !walk.contains(root) && held_indexed_files(state, root, paths).await {
            registry.expire_walks(registry.registrations_for_root(root));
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
        inspect_root(roots, root, &changes, &mut verdicts);
    }
    verdicts
}

fn inspect_root(
    roots: &[WatchRoot],
    root: &WatchRoot,
    changes: &[Change],
    verdicts: &mut Verdicts,
) {
    let is_directory_root = root.canonical_file_root.is_none();
    let mut relevant = Vec::new();
    for change in changes {
        let Ok(relative) = change.canonical.strip_prefix(&root.canonical_watched) else {
            continue;
        };
        if relative.as_os_str().is_empty() {
            continue;
        }
        let accepted = accepts(root, &change.canonical, relative);
        let may_affect_other_files = is_directory_root
            && (is_ignore_file(relative)
                || match change.on_disk {
                    OnDisk::Directory | OnDisk::Vanished => change.moved,
                    OnDisk::Leaf => false,
                });
        if accepted || may_affect_other_files {
            relevant.push((change, relative.to_path_buf(), accepted));
        }
    }
    if relevant.is_empty() {
        return;
    }
    let mut relative_paths = HashSet::new();
    for (_, relative, _) in &relevant {
        relative_paths.insert(relative.clone());
    }
    // The declared file of a file root is reachable whatever ignore rules say.
    let reachable = match &root.canonical_file_root {
        Some(_) => relative_paths,
        None => reachable_paths(&root.corpus, &root.watched, relative_paths),
    };

    let mut needs_walk = false;
    let mut vanished = HashSet::new();
    for (change, relative, accepted) in relevant {
        if !reachable.contains(&relative) {
            continue;
        }
        needs_walk |= is_directory_root && is_ignore_file(&relative);
        match change.on_disk {
            OnDisk::Directory => {
                needs_walk |= is_directory_root && change.moved;
                continue;
            }
            OnDisk::Vanished if is_directory_root && change.moved => {
                vanished.insert(change.canonical.clone());
            }
            OnDisk::Vanished | OnDisk::Leaf => {}
        }
        if !accepted {
            continue;
        }
        if owning_corpus(roots, &change.canonical) == Some(root) {
            verdicts.reindex.push(change.event.clone());
        } else {
            // Only the deepest root gets a direct reindex, so an overlapping
            // corpus that also holds the file needs a walk.
            needs_walk = true;
        }
    }
    if needs_walk {
        verdicts.walk.push(root.clone());
    }
    if !vanished.is_empty() {
        verdicts.vanished.push((root.clone(), vanished));
    }
}

/// Whether a scan of `root` would index a file at `path`, as far as the
/// corpus patterns decide.
fn accepts(root: &WatchRoot, path: &Path, relative: &Path) -> bool {
    if root
        .canonical_file_root
        .as_ref()
        .is_some_and(|file| file != path)
    {
        return false;
    }
    ensure_corpus_allows_relative(&root.corpus, relative).is_ok()
}

fn is_ignore_file(relative: &Path) -> bool {
    relative
        .file_name()
        .is_some_and(|name| IGNORE_FILES.iter().any(|ignore_file| name == *ignore_file))
}

/// Whether the index has a file below one of `paths`. The events of a removed
/// or moved directory do not name the files that it held.
async fn held_indexed_files(
    state: &DaemonState,
    root: &WatchRoot,
    paths: &HashSet<PathBuf>,
) -> bool {
    let ids = state.watch_registry().registrations_for_root(root);
    let (corpus, cfg) = resolve_registration_config(state, root, &ids);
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
    let files = match resources.store.list_files(&corpus_key).await {
        Ok(files) => files,
        Err(error) => {
            tracing::warn!(target: "hallouminate::daemon", error = %error, "watcher: could not list indexed files");
            return true;
        }
    };
    for file in files {
        for ancestor in Path::new(&file.file_ref).ancestors().skip(1) {
            if paths.contains(ancestor) {
                return true;
            }
        }
    }
    false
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

        let mut failures = crate::watch::FailureCoalescer::new(Duration::ZERO, 1);
        let mut churn = crate::churn::ChurnTracker::new(u32::MAX, u32::MAX);
        crate::watch::process_change_batch(
            &fixture.state,
            &fixture.roots,
            vec![page],
            &mut failures,
            &mut churn,
        )
        .await;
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn changed_ignore_rules_make_a_walk_due() {
        let fixture = Fixture::open(&[("docs", "repo"), ("other", "elsewhere")]).await;
        for name in IGNORE_FILES {
            let rules = fixture.base.join("repo").join(name);
            std::fs::write(&rules, "drafts/\n").expect("write rules");
            assert_eq!(fixture.sort(&[rules], &[]).await, Vec::<PathBuf>::new());
            assert_eq!(fixture.take_due_walks(), ["docs"], "{name}");
        }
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
