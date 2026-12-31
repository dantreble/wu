use std::sync::Arc;

use fuzzy::{StringMatch, StringMatchCandidate, match_strings};
use gpui::{App, Context, Task, WeakEntity, Window};
use i18n::t;
use picker::{Picker, PickerDelegate};
use ui::{HighlightedLabel, ListItem, ListItemSpacing, prelude::*};

use crate::NewClassModal;
use crate::helper::{Parent, ParentKind};

const MAX_MATCHES: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Common,
    All,
}

#[derive(Default)]
struct Classes {
    parents: Arc<[Parent]>,
    candidates: Arc<[StringMatchCandidate]>,
}

impl Classes {
    fn new(parents: Vec<Parent>) -> Self {
        Self {
            candidates: parents
                .iter()
                .enumerate()
                .map(|(index, parent)| StringMatchCandidate::new(index, &parent.name))
                .collect(),
            parents: parents.into(),
        }
    }
}

struct Match {
    parent: Parent,
    positions: Vec<usize>,
}

pub struct ParentPickerDelegate {
    modal: WeakEntity<NewClassModal>,
    pub scope: Scope,
    common: Classes,
    all: Classes,
    matches: Vec<Match>,
    selected_index: usize,
    query: String,
}

impl ParentPickerDelegate {
    pub fn new(modal: WeakEntity<NewClassModal>) -> Self {
        Self {
            modal,
            scope: Scope::Common,
            common: Classes::default(),
            all: Classes::default(),
            matches: Vec::new(),
            selected_index: 0,
            query: String::new(),
        }
    }

    pub fn set_common(&mut self, parents: Vec<Parent>) {
        self.common = Classes::new(parents);
    }

    pub fn set_all(&mut self, parents: Vec<Parent>) {
        self.all = Classes::new(parents);
    }

    pub fn all_count(&self) -> usize {
        self.all.parents.len()
    }

    pub fn selected_parent(&self) -> Option<&Parent> {
        Some(&self.matches.get(self.selected_index)?.parent)
    }

    #[cfg(test)]
    pub fn matched_names(&self) -> Vec<&str> {
        self.matches
            .iter()
            .map(|found| &*found.parent.name)
            .collect()
    }

    fn set_matches(&mut self, query: String, matches: Vec<Match>) {
        // A new list for the same query, such as one with the engine's classes
        // added, should not move the choice to another class.
        let selected = (query == self.query)
            .then(|| self.selected_parent())
            .flatten();
        self.selected_index = selected
            .and_then(|selected| matches.iter().position(|found| found.parent == *selected))
            .unwrap_or(0);
        self.query = query;
        self.matches = matches;
    }
}

impl PickerDelegate for ParentPickerDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "unreal parent class"
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        t!("Search parent classes…").as_ref().into()
    }

    fn no_matches_text(&self, _: &mut Window, _: &mut App) -> Option<SharedString> {
        Some(match self.scope {
            Scope::Common if !self.query.is_empty() => {
                t!("No common class matches. Try All Parents.")
            }
            Scope::Common => t!("Reading the project…"),
            Scope::All if self.all.parents.is_empty() => t!("Reading classes…"),
            Scope::All => t!("No matches"),
        })
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(&mut self, index: usize, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.selected_index = index;
        cx.notify();
    }

    /// The selection is the chosen parent, which should survive moving the mouse
    /// to the other fields.
    fn select_on_hover(&self) -> bool {
        false
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let classes = match self.scope {
            Scope::Common => &self.common,
            Scope::All => &self.all,
        };
        let parents = classes.parents.clone();
        let candidates = classes.candidates.clone();
        cx.spawn_in(window, async move |this, cx| {
            let executor = cx.background_executor().clone();
            let matches = if query.trim().is_empty() {
                parents
                    .iter()
                    .map(|parent| Match {
                        parent: parent.clone(),
                        positions: Vec::new(),
                    })
                    .collect()
            } else {
                match_strings(
                    &candidates,
                    query.trim(),
                    false,
                    true,
                    MAX_MATCHES,
                    &Default::default(),
                    executor,
                )
                .await
                .into_iter()
                .filter_map(
                    |StringMatch {
                         candidate_id,
                         positions,
                         ..
                     }| {
                        Some(Match {
                            parent: parents.get(candidate_id)?.clone(),
                            positions,
                        })
                    },
                )
                .collect()
            };
            // Fails when the dialog has closed.
            this.update(cx, |this, cx| {
                this.delegate.set_matches(query, matches);
                cx.notify();
            })
            .ok();
        })
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.modal
            .update(cx, |modal, cx| modal.focus_name(window, cx))
            .ok();
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.modal
            .update(cx, |_, cx| cx.emit(gpui::DismissEvent))
            .ok();
    }

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let Match { parent, positions } = self.matches.get(index)?;
        let detail = if !parent.description.is_empty() {
            parent.description.clone()
        } else if parent.base.is_empty() {
            SharedString::default()
        } else {
            format!(": {}", parent.base).into()
        };
        let origin = match parent.kind {
            ParentKind::Class if self.scope == Scope::All => parent.module.clone(),
            _ => SharedString::default(),
        };
        Some(
            ListItem::new(index)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(
                    h_flex()
                        .gap_2()
                        .child(HighlightedLabel::new(
                            parent.name.clone(),
                            positions.clone(),
                        ))
                        .child(
                            Label::new(detail)
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate(),
                        ),
                )
                .end_slot(
                    Label::new(origin)
                        .size(LabelSize::Small)
                        .color(if parent.in_project {
                            Color::Accent
                        } else {
                            Color::Muted
                        }),
                ),
        )
    }
}
