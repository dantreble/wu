//! The dialog that creates an Unreal Engine class from a parent class.

mod helper;
mod parent_picker;

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use editor::Editor;
use futures::StreamExt as _;
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Subscription, Task,
    WeakEntity, Window,
};
use helper::{CreatedFile, Helper, Message, Module, Parent, ParentKind, Plan, Request};
use i18n::t;
use language::Point;
use lsp::LanguageServerName;
use parent_picker::{ParentPickerDelegate, Scope};
use picker::Picker;
use project::{Project, ProjectPath, project_settings::ProjectSettings};
use settings::Settings as _;
use ui::{
    ContextMenu, DropdownMenu, DropdownStyle, KeyBinding, Modal, ModalFooter, ModalHeader,
    ToggleButtonGroup, ToggleButtonGroupSize, ToggleButtonGroupStyle, ToggleButtonSimple,
    prelude::*,
};
use ui_input::{ErasedEditorEvent, InputField};
use util::{ResultExt as _, rel_path::RelPath};
use workspace::{
    ModalView, OpenOptions, OpenVisible, Workspace,
    notifications::{DetachAndPromptErr as _, NotifyResultExt as _},
};
use wu_actions::unreal::{NewClass, RefreshProject};

const HELPER_NAME: &str = "wu-unreal";
/// The extension's language server, whose settings name the helper's path.
const LANGUAGE_SERVER_NAME: &str = "unreal-ls";
/// Answered by `wu-unreal clangd`, which wu runs in place of clangd.
const REFRESH_COMMAND: &str = "wu-unreal.refresh";

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, action: &NewClass, window, cx| {
            open(workspace, action, window, cx).notify_err(workspace, cx);
        });
        workspace.register_action(|workspace, _: &RefreshProject, window, cx| {
            match refresh(workspace.project(), &[], cx) {
                Some(refreshed) => refreshed.detach_and_prompt_err(
                    &t!("Could not refresh the Unreal project"),
                    window,
                    cx,
                    |_, _, _| None,
                ),
                None => {
                    Err::<(), _>(anyhow::anyhow!(t!(
                        "No C++ language server from wu-unreal is running. Open a C++ file of \
                         the project first."
                    )))
                    .notify_err(workspace, cx);
                }
            }
        });
    })
    .detach();
}

fn open(
    workspace: &mut Workspace,
    action: &NewClass,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Result<()> {
    let project = workspace.project().read(cx);
    anyhow::ensure!(
        project.is_local(),
        t!("Unreal classes can only be created in projects on this computer")
    );
    let active_path = workspace
        .active_item(cx)
        .and_then(|item| item.project_path(cx));
    let folder = action.folder.clone().or_else(|| {
        let path = project.absolute_path(active_path.as_ref()?, cx)?;
        Some(path.parent()?.to_path_buf())
    });
    let project_file = find_project_file(project, folder.as_deref(), cx)
        .context(t!("There is no .uproject file in this window's folders"))?;
    let helper_path = ProjectSettings::get_global(cx)
        .lsp
        .get(&LanguageServerName::new_static(LANGUAGE_SERVER_NAME))
        .and_then(|settings| settings.binary.as_ref()?.path.clone())
        .map(PathBuf::from)
        .or_else(|| which::which(HELPER_NAME).ok())
        .context(t!(
            "wu-unreal is not installed, or not on PATH. The Unreal extension's README says how \
             to install it."
        ))?;

    let helper = Helper::start(helper_path, &project_file, folder.as_deref(), cx);
    let weak_workspace = workspace.weak_handle();
    workspace.toggle_modal(window, cx, |window, cx| {
        NewClassModal::new(weak_workspace, helper, window, cx)
    });
    Ok(())
}

/// Asks each running `wu-unreal clangd` to refresh its project, and returns once
/// they have started. Does nothing if they have already seen all of `files`.
/// `None` when there are none.
fn refresh(project: &Entity<Project>, files: &[PathBuf], cx: &mut App) -> Option<Task<Result<()>>> {
    let lsp_store = project.read(cx).lsp_store();
    let servers: Vec<_> = lsp_store
        .read(cx)
        .language_server_statuses()
        .map(|(id, _)| id)
        .filter(|id| {
            lsp_store
                .read(cx)
                .language_server_for_id(*id)
                .and_then(|server| server.capabilities().execute_command_provider)
                .is_some_and(|provider| {
                    provider.commands.iter().any(|name| name == REFRESH_COMMAND)
                })
        })
        .collect();
    if servers.is_empty() {
        return None;
    }
    let files: Vec<serde_json::Value> = files
        .iter()
        .map(|file| file.to_string_lossy().into())
        .collect();
    let requests = lsp_store.update(cx, |lsp_store, cx| {
        servers
            .into_iter()
            .map(|id| {
                lsp_store.execute_lsp_command(id, REFRESH_COMMAND.to_string(), files.clone(), cx)
            })
            .collect::<Vec<_>>()
    });
    Some(cx.background_spawn(async move {
        futures::future::try_join_all(requests).await?;
        Ok(())
    }))
}

/// The nearest `.uproject` file above `folder`, or the first at the top of any
/// folder in the window.
fn find_project_file(project: &Project, folder: Option<&Path>, cx: &App) -> Option<PathBuf> {
    let project_file_in = |path: &ProjectPath| {
        let worktree = project.worktree_for_id(path.worktree_id, cx)?;
        let worktree = worktree.read(cx);
        worktree
            .child_entries(&path.path)
            .find(|entry| entry.is_file() && entry.path.extension() == Some("uproject"))
            .map(|entry| worktree.absolutize(&entry.path))
    };
    let start = folder.and_then(|folder| project.find_project_path(folder, cx));
    let above = start.iter().flat_map(|start| {
        start.path.ancestors().map(|path| ProjectPath {
            worktree_id: start.worktree_id,
            path: path.into(),
        })
    });
    let roots = project.visible_worktrees(cx).map(|worktree| ProjectPath {
        worktree_id: worktree.read(cx).id(),
        path: RelPath::empty().into(),
    });
    above.chain(roots).find_map(|path| project_file_in(&path))
}

enum Outcome {
    /// Nothing to say, because there is no name or parent yet.
    Incomplete,
    Planned(Plan),
    Rejected(SharedString),
}

enum ClassList {
    Loading,
    Indexing { percent: usize },
    Complete,
    Failed(SharedString),
}

pub struct NewClassModal {
    workspace: WeakEntity<Workspace>,
    requests: futures::channel::mpsc::UnboundedSender<Request>,
    last_request: u64,
    is_creating: bool,
    planned_parent: Option<Parent>,
    modules: Vec<Module>,
    class_list: ClassList,
    outcome: Outcome,
    /// Set when the helper stopped, after which nothing works.
    failure: Option<SharedString>,
    picker: Entity<Picker<ParentPickerDelegate>>,
    name: Entity<InputField>,
    folder: Entity<InputField>,
    _message_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl ModalView for NewClassModal {}
impl EventEmitter<DismissEvent> for NewClassModal {}

impl Focusable for NewClassModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl NewClassModal {
    fn new(
        workspace: WeakEntity<Workspace>,
        helper: Helper,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let Helper {
            requests,
            mut messages,
        } = helper;
        let delegate = ParentPickerDelegate::new(cx.weak_entity());
        let picker = cx.new(|cx| {
            Picker::uniform_list(delegate, window, cx)
                .embedded()
                .reopenable(false, cx)
                .initial_width(rems(40.))
                // The dialog's list area, less the search field.
                .max_height(rems(15.25))
                .show_scrollbar(true)
        });
        let name = cx.new(|cx| InputField::new(window, cx, "MyClass").label(t!("Name")));
        let folder =
            cx.new(|cx| InputField::new(window, cx, "Source/MyGame/Public").label(t!("Folder")));
        let mut subscriptions: Vec<Subscription> = [&name, &folder]
            .into_iter()
            .map(|field| {
                let modal = cx.weak_entity();
                field.read(cx).editor().clone().subscribe(
                    Box::new(move |event, _, cx| {
                        if event == ErasedEditorEvent::BufferEdited {
                            modal.update(cx, |modal, cx| modal.request_plan(cx)).ok();
                        }
                    }),
                    window,
                    cx,
                )
            })
            .collect();
        subscriptions.push(cx.observe(&picker, |this, picker, cx| {
            if picker.read(cx).delegate.selected_parent() != this.planned_parent.as_ref() {
                this.request_plan(cx);
            }
        }));

        let message_task = cx.spawn_in(window, async move |this, cx| {
            while let Some(message) = messages.next().await {
                let updated = this.update_in(cx, |this, window, cx| {
                    match message {
                        Ok(message) => this.receive(message, window, cx),
                        Err(error) => this.failure = Some(format!("{error:#}").into()),
                    }
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            }
        });

        Self {
            workspace,
            requests,
            last_request: 0,
            is_creating: false,
            planned_parent: None,
            modules: Vec::new(),
            class_list: ClassList::Loading,
            outcome: Outcome::Incomplete,
            failure: None,
            picker,
            name,
            folder,
            _message_task: message_task,
            _subscriptions: subscriptions,
        }
    }

    fn receive(&mut self, message: Message, window: &mut Window, cx: &mut Context<Self>) {
        match message {
            Message::Project {
                modules,
                folder,
                common,
            } => {
                self.modules = modules;
                self.set_folder(&folder, window, cx);
                self.update_classes(window, cx, |delegate| delegate.set_common(common));
            }
            Message::Progress { done, total } => {
                self.class_list = ClassList::Indexing {
                    percent: done * 100 / total.max(1),
                };
            }
            Message::Classes {
                classes,
                is_complete,
            } => {
                if is_complete {
                    self.class_list = ClassList::Complete;
                }
                self.update_classes(window, cx, |delegate| delegate.set_all(classes));
                // Names of existing classes are known only now.
                self.request_plan(cx);
            }
            Message::ClassesFailed { message } => self.class_list = ClassList::Failed(message),
            Message::Plan { id, plan } if id == self.last_request => {
                self.outcome = Outcome::Planned(plan);
            }
            Message::Rejected { id, message } if id == self.last_request => {
                self.is_creating = false;
                self.outcome = Outcome::Rejected(message);
            }
            Message::Created { id, files, problem } if id == self.last_request => {
                self.open_files(files, window, cx);
                if let Some(problem) = problem {
                    self.workspace
                        .update(cx, |workspace, cx| {
                            Err::<(), _>(anyhow::anyhow!(problem)).notify_err(workspace, cx);
                        })
                        .ok();
                }
                cx.emit(DismissEvent);
            }
            // Answers to a name or folder that has changed since.
            Message::Plan { .. } | Message::Rejected { .. } | Message::Created { .. } => {}
        }
    }

    fn update_classes(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut ParentPickerDelegate),
    ) {
        self.picker.update(cx, |picker, cx| {
            change(&mut picker.delegate);
            picker.refresh(window, cx);
        });
    }

    fn open_files(&self, files: Vec<CreatedFile>, window: &mut Window, cx: &mut Context<Self>) {
        let created: Vec<PathBuf> = files.iter().map(|file| file.path.clone()).collect();
        self.workspace
            .update(cx, |_, cx| {
                cx.spawn_in(window, async move |workspace, cx| {
                    // The header comes first, and is the one to end up in front.
                    for file in files.into_iter().rev() {
                        let item = workspace
                            .update_in(cx, |workspace, window, cx| {
                                let options = OpenOptions {
                                    visible: Some(OpenVisible::None),
                                    focus: Some(true),
                                    ..Default::default()
                                };
                                workspace.open_abs_path(file.path, options, window, cx)
                            })?
                            .await?;
                        if let Some(editor) = item.downcast::<Editor>() {
                            editor.update_in(cx, |editor, window, cx| {
                                let point = Point::new(file.line, file.column);
                                editor.go_to_singleton_buffer_point(point, window, cx);
                            })?;
                        }
                    }
                    // Until Unreal generates the class's header, clangd reports
                    // errors all over it.
                    let refreshed = workspace.update(cx, |workspace, cx| {
                        refresh(workspace.project(), &created, cx)
                    })?;
                    if let Some(refreshed) = refreshed {
                        refreshed.await.log_err();
                    }
                    anyhow::Ok(())
                })
                .detach_and_prompt_err(
                    &t!("Could not open the new class"),
                    window,
                    cx,
                    |_, _, _| None,
                );
            })
            .ok();
    }

    fn set_folder(&mut self, folder: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.folder
            .update(cx, |field, cx| field.set_text(folder, window, cx));
    }

    fn request(&mut self, create: bool, cx: &mut Context<Self>) {
        if self.is_creating {
            return;
        }
        // Also makes any answer still on its way out of date.
        self.last_request += 1;
        let name = self.name.read(cx).text(cx).trim().to_string();
        let parent = self.picker.read(cx).delegate.selected_parent().cloned();
        self.planned_parent = parent.clone();
        let folder = self.folder.read(cx).text(cx);
        match parent {
            Some(parent) if !name.is_empty() && !self.modules.is_empty() => {
                let request = Request {
                    id: self.last_request,
                    name,
                    parent,
                    folder,
                    create,
                };
                // Fails when the helper has stopped, which `failure` reports.
                self.is_creating = self.requests.unbounded_send(request).is_ok() && create;
            }
            _ => self.outcome = Outcome::Incomplete,
        }
        cx.notify();
    }

    fn request_plan(&mut self, cx: &mut Context<Self>) {
        self.request(false, cx);
    }

    /// The module that holds the chosen folder, and the path inside it.
    fn chosen_module<'a>(&'a self, folder: &'a str) -> Option<(&'a Module, &'a str)> {
        self.modules
            .iter()
            .filter_map(|module| {
                let inside = folder.strip_prefix(module.folder.as_str())?;
                (inside.is_empty() || inside.starts_with('/'))
                    .then(|| (module, inside.trim_matches('/')))
            })
            .max_by_key(|(module, _)| module.folder.len())
    }

    fn move_to(&mut self, visibility: Visibility, window: &mut Window, cx: &mut Context<Self>) {
        let folder = self.folder_text(cx);
        let Some((module, inside)) = self.chosen_module(&folder) else {
            return;
        };
        let rest = match Visibility::of(inside) {
            Some(_) => inside.split_once('/').map_or("", |(_, rest)| rest),
            None => inside,
        };
        let mut target = format!("{}/{}", module.folder, visibility.folder());
        if !rest.is_empty() {
            target.push('/');
            target.push_str(rest);
        }
        self.set_folder(&target, window, cx);
    }

    fn folder_text(&self, cx: &App) -> String {
        self.folder.read(cx).text(cx).trim().replace('\\', "/")
    }

    pub(crate) fn focus_name(&self, window: &mut Window, cx: &mut App) {
        window.focus(&self.name.focus_handle(cx), cx);
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, _: &menu::Confirm, _: &mut Window, cx: &mut Context<Self>) {
        self.request(true, cx);
    }

    fn focus_order(&self, cx: &App) -> [FocusHandle; 3] {
        [
            self.picker.focus_handle(cx),
            self.name.focus_handle(cx),
            self.folder.focus_handle(cx),
        ]
    }

    /// The picker handles these itself, so they arrive from the other fields.
    fn focus_next(&mut self, _: &menu::SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        self.move_focus(1, window, cx);
    }

    fn focus_previous(
        &mut self,
        _: &menu::SelectPrevious,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_focus(2, window, cx);
    }

    fn move_focus(&self, distance: usize, window: &mut Window, cx: &mut Context<Self>) {
        let order = self.focus_order(cx);
        let current = order
            .iter()
            .position(|handle| handle.contains_focused(window, cx))
            .unwrap_or(0);
        if let Some(handle) = order.get((current + distance) % order.len()) {
            window.focus(handle, cx);
        }
    }

    fn set_scope(&mut self, scope: Scope, window: &mut Window, cx: &mut Context<Self>) {
        self.update_classes(window, cx, |delegate| delegate.scope = scope);
        window.focus(&self.picker.focus_handle(cx), cx);
        cx.notify();
    }

    fn render_scope(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let delegate = &self.picker.read(cx).delegate;
        let scope = delegate.scope;
        let status = match &self.class_list {
            ClassList::Loading => Some((t!("Reading classes…"), Color::Muted)),
            ClassList::Indexing { percent } => Some((
                t!(
                    "Reading the engine's code, once: {percent}%",
                    percent = percent
                ),
                Color::Muted,
            )),
            ClassList::Complete => (scope == Scope::All).then(|| {
                (
                    t!("{count} classes", count = delegate.all_count()),
                    Color::Muted,
                )
            }),
            ClassList::Failed(message) => Some((message.clone(), Color::Error)),
        };
        h_flex()
            .px_3()
            .pb_1()
            .gap_2()
            .justify_between()
            .child(
                ToggleButtonGroup::single_row(
                    "parent-scope",
                    [
                        ToggleButtonSimple::new(
                            t!("Common Parents"),
                            cx.listener(|this, _, window, cx| {
                                this.set_scope(Scope::Common, window, cx)
                            }),
                        ),
                        ToggleButtonSimple::new(
                            t!("All Parents"),
                            cx.listener(|this, _, window, cx| {
                                this.set_scope(Scope::All, window, cx)
                            }),
                        ),
                    ],
                )
                .style(ToggleButtonGroupStyle::Outlined)
                .size(ToggleButtonGroupSize::Default)
                .label_size(LabelSize::Small)
                .auto_width()
                .selected_index(match scope {
                    Scope::Common => 0,
                    Scope::All => 1,
                }),
            )
            .children(status.map(|(status, color)| {
                Label::new(status)
                    .size(LabelSize::Small)
                    .color(color)
                    .truncate()
            }))
    }

    fn render_location(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let folder = self.folder_text(cx);
        let chosen = self.chosen_module(&folder);
        let module_name =
            chosen.map_or_else(|| t!("Choose a module"), |(module, _)| module.name.clone());
        let visibility = chosen.and_then(|(_, inside)| Visibility::of(inside));
        let has_module = chosen.is_some();
        let module_menu = (self.modules.len() > 1).then(|| {
            let modules = self.modules.clone();
            let modal = cx.weak_entity();
            let menu = ContextMenu::build(window, cx, move |mut menu, _, _| {
                for module in modules {
                    let modal = modal.clone();
                    let folder = module.default_folder;
                    menu = menu.entry(module.name, None, move |window, cx| {
                        modal
                            .update(cx, |modal, cx| modal.set_folder(&folder, window, cx))
                            .ok();
                    });
                }
                menu
            });
            DropdownMenu::new("module", module_name, menu)
                .style(DropdownStyle::Outlined)
                .trigger_size(ButtonSize::Medium)
        });
        h_flex()
            .items_end()
            .gap_2()
            .child(self.folder.clone())
            .children(module_menu)
            .when(has_module, |this| {
                this.child(
                    ToggleButtonGroup::single_row(
                        "visibility",
                        [Visibility::Public, Visibility::Private].map(|visibility| {
                            ToggleButtonSimple::new(
                                visibility.folder(),
                                cx.listener(move |this, _, window, cx| {
                                    this.move_to(visibility, window, cx)
                                }),
                            )
                        }),
                    )
                    .style(ToggleButtonGroupStyle::Outlined)
                    .size(ToggleButtonGroupSize::Medium)
                    .label_size(LabelSize::Small)
                    .auto_width()
                    .selected_index(match visibility {
                        Some(Visibility::Public) => 0,
                        Some(Visibility::Private) => 1,
                        // Past the end: neither is selected.
                        None => 2,
                    }),
                )
            })
    }

    fn render_outcome(&self, cx: &App) -> impl IntoElement {
        let line = |text: SharedString, color| Label::new(text).size(LabelSize::Small).color(color);
        let lines = if let Some(failure) = &self.failure {
            vec![line(failure.clone(), Color::Error)]
        } else {
            match &self.outcome {
                Outcome::Incomplete => vec![line(
                    t!("Choose a parent class, then enter a name"),
                    Color::Muted,
                )],
                Outcome::Rejected(message) => vec![line(message.clone(), Color::Error)],
                Outcome::Planned(plan) => {
                    let parent = self.picker.read(cx).delegate.selected_parent();
                    let declaration = match parent {
                        Some(parent) if parent.kind == ParentKind::Class => {
                            format!("{} : {}", plan.class_name, parent.name).into()
                        }
                        _ => plan.class_name.clone(),
                    };
                    [
                        line(declaration, Color::Default),
                        line(plan.header.clone(), Color::Muted),
                        line(plan.source.clone(), Color::Muted),
                    ]
                    .into_iter()
                    .chain(
                        plan.changes
                            .iter()
                            .map(|change| line(change.clone(), Color::Muted)),
                    )
                    .chain(
                        plan.warnings
                            .iter()
                            .map(|warning| line(warning.clone(), Color::Warning)),
                    )
                    .collect()
                }
            }
        };
        // As tall as a plan, so that typing a name does not move the dialog.
        v_flex().min_h(rems(4.5)).children(lines)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Visibility {
    Public,
    Private,
}

impl Visibility {
    /// Named after Unreal's folders, so these are not translated.
    fn folder(self) -> &'static str {
        match self {
            Self::Public => "Public",
            Self::Private => "Private",
        }
    }

    fn of(inside: &str) -> Option<Self> {
        match inside.split('/').next()? {
            "Public" | "Classes" => Some(Self::Public),
            "Private" => Some(Self::Private),
            _ => None,
        }
    }
}

impl Render for NewClassModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let can_create = matches!(self.outcome, Outcome::Planned(_))
            && !self.is_creating
            && self.failure.is_none();
        let focus_handle = self.name.focus_handle(cx);
        v_flex()
            .key_context("NewUnrealClass")
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::focus_next))
            .on_action(cx.listener(Self::focus_previous))
            .w(rems(40.))
            .elevation_3(cx)
            .child(
                Modal::new("new-unreal-class", None)
                    .header(ModalHeader::new().headline(t!("New Unreal Class")))
                    .child(self.render_scope(cx))
                    .child(
                        v_flex()
                            .h(rems(18.))
                            .overflow_hidden()
                            .border_y_1()
                            .border_color(cx.theme().colors().border_variant)
                            .child(self.picker.clone()),
                    )
                    .child(
                        v_flex()
                            .px_3()
                            .pb_2()
                            .gap_2()
                            .child(self.name.clone())
                            .child(self.render_location(window, cx))
                            .child(self.render_outcome(cx)),
                    )
                    .footer(
                        ModalFooter::new().end_slot(
                            h_flex()
                                .gap_1()
                                .child(Button::new("cancel", t!("Cancel")).on_click(cx.listener(
                                    |this, _, window, cx| this.cancel(&menu::Cancel, window, cx),
                                )))
                                .child(
                                    Button::new("create", t!("Create"))
                                        .disabled(!can_create)
                                        .key_binding(KeyBinding::for_action_in(
                                            &menu::Confirm,
                                            &focus_handle,
                                            cx,
                                        ))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.confirm(&menu::Confirm, window, cx)
                                        })),
                                ),
                        ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
    use gpui::{TestAppContext, VisualTestContext};
    use project::FakeFs;
    use workspace::MultiWorkspace;

    struct Fixture {
        modal: Entity<NewClassModal>,
        messages: UnboundedSender<Result<Message>>,
        requests: UnboundedReceiver<Request>,
    }

    fn class(name: &str, base: &str) -> Parent {
        Parent {
            name: name.to_string().into(),
            base: base.to_string().into(),
            ..Parent::default()
        }
    }

    async fn open_modal(cx: &mut TestAppContext) -> (Fixture, &mut VisualTestContext) {
        cx.update(|cx| {
            let store = settings::SettingsStore::test(cx);
            cx.set_global(store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |this, _| this.workspace().clone());
        let (request_sender, requests) = unbounded();
        let (messages, message_receiver) = unbounded();
        let modal = workspace.update_in(cx, |workspace, window, cx| {
            let helper = Helper {
                requests: request_sender,
                messages: message_receiver,
            };
            let weak_workspace = workspace.weak_handle();
            workspace.toggle_modal(window, cx, |window, cx| {
                NewClassModal::new(weak_workspace, helper, window, cx)
            });
            workspace.active_modal::<NewClassModal>(cx).unwrap()
        });
        let fixture = Fixture {
            modal,
            messages,
            requests,
        };
        fixture.send(Message::Project {
            modules: vec![
                Module {
                    name: "Game".into(),
                    folder: "Source/Game".into(),
                    default_folder: "Source/Game/Public".into(),
                },
                Module {
                    name: "GameEditor".into(),
                    folder: "Source/GameEditor".into(),
                    default_folder: "Source/GameEditor".into(),
                },
            ],
            folder: "Source/Game/Public/Props".into(),
            common: vec![class("ACharacter", "APawn"), class("AActor", "UObject")],
        });
        fixture.send(Message::Classes {
            classes: vec![
                class("AActor", "UObject"),
                class("UActorComponent", "UObject"),
                class("UDoorComponent", "UActorComponent"),
            ],
            is_complete: true,
        });
        cx.run_until_parked();
        (fixture, cx)
    }

    impl Fixture {
        fn send(&self, message: Message) {
            self.messages.unbounded_send(Ok(message)).unwrap();
        }

        fn last_request(&mut self) -> Option<Request> {
            std::iter::from_fn(|| self.requests.try_recv().ok()).last()
        }

        fn matches(&self, cx: &mut VisualTestContext) -> Vec<String> {
            self.modal.read_with(cx, |modal, cx| {
                let delegate = &modal.picker.read(cx).delegate;
                delegate
                    .matched_names()
                    .into_iter()
                    .map(str::to_string)
                    .collect()
            })
        }
    }

    #[gpui::test]
    async fn searches_common_and_all_parents(cx: &mut TestAppContext) {
        let (fixture, cx) = open_modal(cx).await;
        assert_eq!(fixture.matches(cx), ["ACharacter", "AActor"]);
        cx.simulate_input("actor");
        cx.run_until_parked();
        assert_eq!(fixture.matches(cx)[0], "AActor");
        assert!(!fixture.matches(cx).contains(&"UActorComponent".to_string()));

        fixture.modal.update_in(cx, |modal, window, cx| {
            modal.set_scope(Scope::All, window, cx)
        });
        cx.run_until_parked();
        let matches = fixture.matches(cx);
        assert_eq!(matches[0], "AActor");
        assert!(matches.contains(&"UActorComponent".to_string()));
    }

    #[gpui::test]
    async fn creates_from_the_chosen_parent(cx: &mut TestAppContext) {
        let (mut fixture, cx) = open_modal(cx).await;
        assert!(fixture.last_request().is_none(), "there is no name yet");

        cx.dispatch_action(menu::SelectNext);
        cx.dispatch_action(menu::Confirm);
        cx.simulate_input("Door");
        cx.run_until_parked();
        let request = fixture.last_request().unwrap();
        assert_eq!(request.name, "Door");
        assert_eq!(request.parent.name, "AActor");
        assert_eq!(request.folder, "Source/Game/Public/Props");
        assert!(!request.create);

        // An answer about an earlier name must not be shown for this one.
        fixture.send(Message::Rejected {
            id: request.id - 1,
            message: "stale".into(),
        });
        cx.run_until_parked();
        fixture.modal.read_with(cx, |modal, _| {
            assert!(matches!(modal.outcome, Outcome::Incomplete))
        });

        cx.dispatch_action(menu::Confirm);
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        let request = fixture.last_request().unwrap();
        assert!(request.create);
        fixture.send(Message::Rejected {
            id: request.id,
            message: "exists".into(),
        });
        cx.run_until_parked();
        fixture.modal.read_with(cx, |modal, _| {
            assert!(matches!(&modal.outcome, Outcome::Rejected(message) if message == "exists"));
            assert!(!modal.is_creating);
        });
    }

    #[gpui::test]
    async fn moves_between_public_and_private(cx: &mut TestAppContext) {
        let (fixture, cx) = open_modal(cx).await;
        let mut moved = |from: &str, visibility| {
            fixture.modal.update_in(cx, |modal, window, cx| {
                modal.set_folder(from, window, cx);
                modal.move_to(visibility, window, cx);
                modal.folder_text(cx)
            })
        };
        assert_eq!(
            moved("Source/Game/Public/Props", Visibility::Private),
            "Source/Game/Private/Props"
        );
        assert_eq!(
            moved("Source\\Game\\Private", Visibility::Public),
            "Source/Game/Public"
        );
        assert_eq!(
            moved("Source/GameEditor/Tools", Visibility::Public),
            "Source/GameEditor/Public/Tools"
        );
        assert_eq!(moved("Elsewhere", Visibility::Public), "Elsewhere");
    }
}
