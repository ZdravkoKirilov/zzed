//! Zzed: file paths an agent mentions become links when they name a file in
//! the folder the thread's agent works in.
//!
//! Upstream only resolves a path against the project's worktree roots, which
//! misses two common cases: agents in a monorepo writing paths relative to a
//! package (`app-integrated/app-integrated.tsx:81` for
//! `tonks/lib/app-integrated/app-integrated.tsx`), and threads that run in a
//! git worktree other than the one open in the project. Paths are looked up
//! against the thread's work dirs first, by exact join and then by suffix.
//! Lookups that need a file-system round trip or a walk of a large worktree
//! run in the background, and the windows refresh once they settle.

use super::*;

use gpui::AsyncApp;

/// Suffix searches through a matching worktree stop after this many matches.
const MAX_SUFFIX_MATCHES: usize = 64;

pub(super) struct ZzedFileLinks {
    work_dirs: Mutex<Vec<PathBuf>>,
    lookups: Mutex<LruCache<Arc<str>, Lookup>>,
}

#[derive(Clone)]
enum Lookup {
    Pending,
    Done(Option<SharedString>),
}

impl ZzedFileLinks {
    pub(super) fn new() -> Self {
        Self {
            work_dirs: Mutex::new(Vec::new()),
            lookups: Mutex::new(LruCache::new(CODE_SPAN_CACHE_CAPACITY)),
        }
    }
}

impl AgentCodeSpanResolver {
    /// Points lookups at the folders the thread's agent runs in.
    pub(crate) fn zzed_set_work_dirs(&self, work_dirs: Option<&PathList>) {
        let work_dirs = work_dirs
            .map(|work_dirs| work_dirs.ordered_paths().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        let zzed = &self.inner.zzed;
        {
            let mut current = zzed.work_dirs.lock();
            if *current == work_dirs {
                return;
            }
            *current = work_dirs;
        }
        zzed.lookups.lock().clear();
        self.clear_cache();
    }

    pub(super) fn zzed_resolve(&self, trimmed: &str, cx: &App) -> Option<SharedString> {
        if let Some(lookup) = self.inner.zzed.lookups.lock().get(trimmed).cloned() {
            return match lookup {
                Lookup::Pending => None,
                Lookup::Done(link) => link,
            };
        }

        let position = PathWithPosition::parse_str(trimmed);
        if position.path.as_os_str().is_empty() {
            return None;
        }
        let work_dirs = self.inner.zzed.work_dirs.lock().clone();
        if let Some(link) = self.resolve_in_work_dirs(&position, &work_dirs, cx) {
            return Some(link);
        }
        // Against the project's roots, a relative path would link a thread in
        // another git worktree to the open checkout's copy of the file.
        if (work_dirs.is_empty() || position.path.is_absolute())
            && let Some(link) = self.resolve_uncached(trimmed, cx)
        {
            return Some(link);
        }

        self.inner
            .zzed
            .lookups
            .lock()
            .push(Arc::from(trimmed), Lookup::Pending);
        let resolver = self.clone();
        let key: Arc<str> = Arc::from(trimmed);
        cx.spawn(async move |cx| {
            let link = resolver.lookup(&position, work_dirs, cx).await;
            let found = link.is_some();
            resolver
                .inner
                .zzed
                .lookups
                .lock()
                .push(key, Lookup::Done(link));
            if found {
                resolver.clear_cache();
                cx.update(|cx| cx.refresh_windows());
            }
        })
        .detach();
        None
    }

    /// The exact path joined onto each work dir, from worktree entries only, so
    /// it can run while rendering.
    fn resolve_in_work_dirs(
        &self,
        position: &PathWithPosition,
        work_dirs: &[PathBuf],
        cx: &App,
    ) -> Option<SharedString> {
        let project = self.inner.project.upgrade()?;
        let project = project.read(cx);
        let path_style = project.path_style(cx);
        if path_style.is_absolute(&position.path) {
            return None;
        }
        let relative = relative_path(&position.path, path_style)?;
        work_dirs.iter().find_map(|work_dir| {
            let (worktree, base) = project.find_worktree(work_dir, cx)?;
            let worktree = worktree.read(cx);
            let path = base.join(&relative);
            worktree
                .entry_for_path(&path)
                .is_some_and(|entry| entry.is_file())
                .then(|| mention_link(worktree.absolutize(&path), position))
        })
    }

    async fn lookup(
        &self,
        position: &PathWithPosition,
        work_dirs: Vec<PathBuf>,
        cx: &mut AsyncApp,
    ) -> Option<SharedString> {
        let project = self.inner.project.clone();
        let path_style = project
            .read_with(cx, |project, cx| project.path_style(cx))
            .ok()?;

        if path_style.is_absolute(&position.path) {
            let path = position.path.to_str()?;
            return existing_file(&project, path, cx)
                .await
                .map(|path| mention_link(path, position));
        }

        let relative = relative_path(&position.path, path_style)?;
        let bases = if work_dirs.is_empty() {
            project
                .read_with(cx, |project, cx| {
                    project
                        .visible_worktrees(cx)
                        .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
                        .collect::<Vec<_>>()
                })
                .ok()?
        } else {
            work_dirs
        };

        for base in &bases {
            let joined = path_style.join(base, relative.as_std_path());
            if let Some(path) = existing_file(&project, joined.to_str()?, cx).await {
                return Some(mention_link(path, position));
            }
        }

        for base in &bases {
            let base_in_project = project
                .read_with(cx, |project, cx| {
                    project.find_worktree(base, cx).map(|(worktree, base)| {
                        let worktree = worktree.read(cx);
                        (worktree.abs_path().to_path_buf(), worktree.snapshot(), base)
                    })
                })
                .ok()?;
            if let Some((root, snapshot, base)) = base_in_project {
                let relative = relative.clone();
                let found = cx
                    .background_spawn(async move {
                        best_suffix_match(
                            snapshot
                                .files(false, 0)
                                .map(|entry| entry.path.as_ref())
                                .filter(|path| path.starts_with(&base)),
                            &relative,
                        )
                    })
                    .await;
                if let Some(found) = found {
                    return Some(mention_link(
                        path_style.join(&root, found.as_std_path()),
                        position,
                    ));
                }
                continue;
            }

            // A work dir outside the project, such as a git worktree of the
            // checkout that is open: find the file in the open checkout, then
            // look for the same path in the work dir.
            let worktrees = project
                .read_with(cx, |project, cx| {
                    project
                        .visible_worktrees(cx)
                        .map(|worktree| worktree.read(cx).snapshot())
                        .collect::<Vec<_>>()
                })
                .ok()?;
            for snapshot in worktrees {
                let relative = relative.clone();
                let candidates = cx
                    .background_spawn(async move {
                        suffix_matches(
                            snapshot.files(false, 0).map(|entry| entry.path.as_ref()),
                            &relative,
                        )
                    })
                    .await;
                for candidate in candidates {
                    let joined = path_style.join(base, candidate.as_std_path());
                    if let Some(path) = existing_file(&project, joined.to_str()?, cx).await {
                        return Some(mention_link(path, position));
                    }
                }
            }
        }
        None
    }
}

fn relative_path(path: &Path, path_style: PathStyle) -> Option<Arc<RelPath>> {
    let text = path.to_str()?;
    let text = text.strip_prefix("./").unwrap_or(text);
    let relative = RelPath::new(Path::new(text), path_style).ok()?;
    (!relative.is_empty()).then(|| relative.into_owned().into())
}

/// The path of an existing file, from the local file system or the remote
/// server.
async fn existing_file(
    project: &WeakEntity<Project>,
    path: &str,
    cx: &mut AsyncApp,
) -> Option<PathBuf> {
    let task = project
        .read_with(cx, |project, cx| project.resolve_abs_path(path, cx))
        .ok()?;
    match task.await? {
        project::ResolvedPath::AbsPath {
            path,
            is_dir: false,
        } => Some(PathBuf::from(path)),
        _ => None,
    }
}

fn mention_link(abs_path: PathBuf, position: &PathWithPosition) -> SharedString {
    let mention = match position.row.and_then(|row| row.checked_sub(1)) {
        Some(line) => MentionUri::Selection {
            abs_path: Some(abs_path),
            line_range: line..=line,
            column: position.column.map(|column| column.saturating_sub(1)),
        },
        None => MentionUri::File { abs_path },
    };
    mention.to_uri().to_string().into()
}

/// Paths ending in `suffix`, shallowest first.
fn suffix_matches<'a>(
    paths: impl Iterator<Item = &'a RelPath>,
    suffix: &RelPath,
) -> Vec<Arc<RelPath>> {
    let mut matches = paths
        .filter(|path| path.ends_with(suffix))
        .take(MAX_SUFFIX_MATCHES)
        .map(RelPath::into_arc)
        .collect::<Vec<_>>();
    matches.sort_by(|left, right| {
        left.len()
            .cmp(&right.len())
            .then_with(|| left.as_unix_str().cmp(right.as_unix_str()))
    });
    matches
}

/// The file `suffix` most likely means. A bare file name only links when one
/// file has it, since `index.ts` names hundreds of files in a monorepo; a path
/// with folders links to the shallowest file it ends.
fn best_suffix_match<'a>(
    paths: impl Iterator<Item = &'a RelPath>,
    suffix: &RelPath,
) -> Option<Arc<RelPath>> {
    let matches = suffix_matches(paths, suffix);
    if suffix.len() == 1 && matches.len() != 1 {
        return None;
    }
    matches.into_iter().next()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(paths: &[&'static str]) -> Vec<Arc<RelPath>> {
        paths
            .iter()
            .map(|path| RelPath::new_test(path).into_owned().into())
            .collect()
    }

    #[test]
    fn test_best_suffix_match() {
        let files = paths(&[
            "tonks/lib/app-integrated/app-integrated.tsx",
            "tonks/lib/control-mode/components-next/editor/shell/artboard-frame.tsx",
            "old/tonks/lib/app-integrated/app-integrated.tsx",
            "a/index.ts",
            "b/index.ts",
            "only/unique.ts",
        ]);
        let find = |suffix: &str| {
            best_suffix_match(files.iter().map(AsRef::as_ref), &RelPath::new_test(suffix))
                .map(|path| path.as_unix_str().to_string())
        };

        assert_eq!(
            find("app-integrated/app-integrated.tsx").as_deref(),
            Some("tonks/lib/app-integrated/app-integrated.tsx")
        );
        assert_eq!(
            find("editor/shell/artboard-frame.tsx").as_deref(),
            Some("tonks/lib/control-mode/components-next/editor/shell/artboard-frame.tsx")
        );
        assert_eq!(find("unique.ts").as_deref(), Some("only/unique.ts"));
        assert_eq!(find("index.ts"), None);
        assert_eq!(find("integrated/app-integrated.tsx"), None);
        assert_eq!(find("missing/file.ts"), None);
    }
}
