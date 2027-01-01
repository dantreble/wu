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
    globs: Vec<String>,
    shown: GlobSet,
    /// The folders on the way to something shown.
    parents: GlobSet,
}

impl PartialEq for SolutionFilter {
    fn eq(&self, other: &Self) -> bool {
        self.globs == other.globs
    }
}

impl Settings for SolutionViewSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let Some(solution_view) = content.project.solution_view.clone() else {
            return Self::default();
        };
        Self {
            root: SolutionFolder::new(solution_view.name, solution_view.show),
            folders: solution_view
                .folders
                .unwrap_or_default()
                .into_iter()
                .map(|(path, folder)| (path, SolutionFolder::new(folder.name, folder.show)))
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
    fn new(name: Option<String>, show: Option<Vec<String>>) -> Self {
        Self {
            name,
            filter: show.map(SolutionFilter::new),
        }
    }
}

impl SolutionFilter {
    fn new(globs: Vec<String>) -> Self {
        let parents = globs
            .iter()
            .flat_map(|glob| {
                glob.match_indices('/')
                    .map(|(index, _)| glob[..index].to_string())
            })
            // A parent of `**/x` would be every folder.
            .filter(|parent| !parent.is_empty() && !parent.contains("**"))
            .collect::<Vec<_>>();
        Self {
            shown: glob_set(&globs),
            parents: glob_set(&parents),
            globs,
        }
    }

    pub fn shows(&self, entry: &Entry, snapshot: &Snapshot) -> bool {
        let path: &RelPath = &entry.path;
        if path.is_empty()
            || path
                .ancestors()
                .any(|path| self.shown.is_match(path.as_unix_str()))
        {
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
