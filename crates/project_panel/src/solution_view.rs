use collections::{BTreeMap, HashMap};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use project::git_store::{RepositoryId, RepositorySnapshot};
use settings::{RegisterSetting, Settings};
use sum_tree::SumTree;
use util::{ResultExt as _, rel_path::RelPath};
use worktree::{Entry, EntryKind, Snapshot};

/// A project's `solution_view` setting.
#[derive(Clone, Debug, Default, PartialEq, RegisterSetting)]
pub(crate) struct SolutionViewSettings {
    pub root: SolutionFolder,
    /// Other folders to list, by absolute or relative path.
    pub folders: BTreeMap<String, SolutionFolder>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct SolutionFolder {
    pub name: Option<String>,
    /// `None` shows everything.
    pub filter: Option<SolutionFilter>,
}

#[derive(Clone, Debug)]
pub(crate) struct SolutionFilter {
    show: Option<Vec<String>>,
    files: Option<Vec<String>>,
    /// `None` shows every folder.
    shown: Option<GlobSet>,
    /// The file names to show inside those folders. `None` shows every file.
    listed: Option<GlobSet>,
    /// The folders on the way to something shown.
    parents: GlobSet,
}

impl PartialEq for SolutionFilter {
    fn eq(&self, other: &Self) -> bool {
        self.show == other.show && self.files == other.files
    }
}

impl Settings for SolutionViewSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let Some(solution_view) = content.project.solution_view.clone() else {
            return Self::default();
        };
        let files = solution_view.files;
        Self {
            root: SolutionFolder::new(solution_view.name, solution_view.show, files.clone()),
            folders: solution_view
                .folders
                .unwrap_or_default()
                .into_iter()
                .map(|(path, folder)| {
                    (
                        path,
                        SolutionFolder::new(folder.name, folder.show, files.clone()),
                    )
                })
                .collect(),
        }
    }
}

impl SolutionViewSettings {
    pub fn is_configured(&self) -> bool {
        self.root.filter.is_some() || !self.folders.is_empty()
    }
}

impl SolutionFolder {
    fn new(name: Option<String>, show: Option<Vec<String>>, files: Option<Vec<String>>) -> Self {
        Self {
            name,
            filter: (show.is_some() || files.is_some()).then(|| SolutionFilter::new(show, files)),
        }
    }
}

impl SolutionFilter {
    fn new(show: Option<Vec<String>>, files: Option<Vec<String>>) -> Self {
        let parents = show
            .iter()
            .flatten()
            .flat_map(|glob| {
                glob.match_indices('/')
                    .map(|(index, _)| glob[..index].to_string())
            })
            // A parent of `**/x` would be every folder.
            .filter(|parent| !parent.is_empty() && !parent.contains("**"))
            .collect::<Vec<_>>();
        Self {
            shown: show.as_deref().map(glob_set),
            listed: files.as_deref().map(glob_set),
            parents: glob_set(&parents),
            show,
            files,
        }
    }

    pub fn shows(&self, entry: &Entry, snapshot: &Snapshot) -> bool {
        let path: &RelPath = &entry.path;
        if path.is_empty() {
            return true;
        }
        if !entry.is_dir() {
            return self.shows_file(path);
        }
        let in_shown_folder = self.shown.as_ref().is_none_or(|shown| {
            path.ancestors()
                .any(|path| shown.is_match(path.as_unix_str()))
        });
        if in_shown_folder {
            return self.lists_folder(entry, snapshot);
        }
        self.parents.is_match(path.as_unix_str())
            && snapshot
                .child_entries(path)
                .any(|child| self.shows(child, snapshot))
    }

    /// The repositories without the changes to files that are not shown, so that
    /// a folder's colour comes only from files the user can see in it.
    pub fn shown_statuses(
        &self,
        repositories: &HashMap<RepositoryId, RepositorySnapshot>,
        snapshot: &Snapshot,
    ) -> HashMap<RepositoryId, RepositorySnapshot> {
        let root = snapshot.abs_path();
        repositories
            .iter()
            .map(|(id, repository)| {
                let mut repository = repository.clone();
                let statuses = repository
                    .statuses_by_path
                    .iter()
                    .filter(|status| {
                        let path = repository.repo_path_to_abs_path(&status.repo_path);
                        snapshot
                            .path_style()
                            .strip_prefix(&path, root)
                            .is_none_or(|path| self.shows_file(&path))
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                repository.statuses_by_path = SumTree::from_iter(statuses, ());
                (*id, repository)
            })
            .collect()
    }

    /// Goes by the path alone, so it also works for deleted files. A file named
    /// in `show` is shown whatever its type.
    fn shows_file(&self, path: &RelPath) -> bool {
        let Some(shown) = &self.shown else {
            return self.lists_file(path);
        };
        shown.is_match(path.as_unix_str())
            || (self.lists_file(path)
                && path
                    .ancestors()
                    .any(|path| shown.is_match(path.as_unix_str())))
    }

    /// Files without an extension are always listed: some C++ headers have
    /// none, and a glob cannot name such files.
    fn lists_file(&self, path: &RelPath) -> bool {
        self.listed.as_ref().is_none_or(|listed| {
            path.file_name()
                .is_some_and(|name| !name.contains('.') || listed.is_match(name))
        })
    }

    /// Leaves out folders that hold only files that are not listed. An empty
    /// folder may be one the user just made, and one that is not loaded yet
    /// may hold anything, so those stay.
    fn lists_folder(&self, folder: &Entry, snapshot: &Snapshot) -> bool {
        if self.listed.is_none() || folder.kind != EntryKind::Dir {
            return true;
        }
        let mut children = snapshot.child_entries(&folder.path).peekable();
        children.peek().is_none() || children.any(|child| self.shows(child, snapshot))
    }
}

/// `PathMatcher` also matches paths that end with a pattern, so `Config` would
/// show every `Config` folder.
fn glob_set(globs: &[String]) -> GlobSet {
    let mut builder = GlobSetBuilder::new();
    for glob in globs {
        if let Some(glob) = GlobBuilder::new(glob)
            .literal_separator(true)
            .case_insensitive(true)
            .build()
            .log_err()
        {
            builder.add(glob);
        }
    }
    builder.build().log_err().unwrap_or_default()
}
