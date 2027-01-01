use collections::BTreeMap;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use settings::{RegisterSetting, Settings};
use util::{ResultExt as _, rel_path::RelPath};
use worktree::{Entry, Snapshot};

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
    hide: Vec<String>,
    /// `None` shows everything that is not hidden.
    shown: Option<GlobSet>,
    hidden: GlobSet,
    /// The folders on the way to something shown.
    parents: GlobSet,
}

impl PartialEq for SolutionFilter {
    fn eq(&self, other: &Self) -> bool {
        self.show == other.show && self.hide == other.hide
    }
}

impl Settings for SolutionViewSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let Some(solution_view) = content.project.solution_view.clone() else {
            return Self::default();
        };
        let hide = solution_view.hide.unwrap_or_default();
        Self {
            root: SolutionFolder::new(solution_view.name, solution_view.show, &hide),
            folders: solution_view
                .folders
                .unwrap_or_default()
                .into_iter()
                .map(|(path, folder)| (path, SolutionFolder::new(folder.name, folder.show, &hide)))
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
    fn new(name: Option<String>, show: Option<Vec<String>>, hide: &[String]) -> Self {
        Self {
            name,
            filter: (show.is_some() || !hide.is_empty())
                .then(|| SolutionFilter::new(show, hide.to_vec())),
        }
    }
}

impl SolutionFilter {
    fn new(show: Option<Vec<String>>, hide: Vec<String>) -> Self {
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
            hidden: glob_set(&hide),
            parents: glob_set(&parents),
            show,
            hide,
        }
    }

    pub fn shows(&self, entry: &Entry, snapshot: &Snapshot) -> bool {
        let path: &RelPath = &entry.path;
        if path.is_empty() {
            return true;
        }
        let matches = |globs: &GlobSet| {
            path.ancestors()
                .any(|path| globs.is_match(path.as_unix_str()))
        };
        if matches(&self.hidden) {
            return false;
        }
        if self.shown.as_ref().is_none_or(matches) {
            return true;
        }
        entry.is_dir()
            && self.parents.is_match(path.as_unix_str())
            && snapshot
                .child_entries(path)
                .any(|child| self.shows(child, snapshot))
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
