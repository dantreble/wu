use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::Editor;
use anyhow::{Context as _, Result};
use collections::{HashMap, HashSet};
use futures::TryFutureExt;
use gpui::{App, AppContext as _, AsyncWindowContext, Context, Entity, Task, WeakEntity, Window};
use gpui::{AsyncApp, FutureExt};
use i18n::t;
use language::{Bias, Buffer, Language, PointUtf16, Unclipped};
use lsp::LanguageServerId;
use lsp::LanguageServerName;
use project::CodeAction;
use project::LanguageServerToQuery;
use project::LocationLink;
use project::Project;
use project::ProjectTransaction;
use project::TaskSourceKind;
use project::lsp_store::LspStore;
use project::lsp_store::lsp_ext_command::GetLspRunnables;
use serde::Deserialize as _;
use settings::WorktreeId;
use task::ResolvedTask;
use task::TaskContext;
use text::{BufferId, Point};
use ui::{IconName, SharedString};
use util::ResultExt as _;
use workspace::{
    Workspace,
    notifications::{
        NotificationId, NotifyTaskExt as _, simple_message_notification::MessageNotification,
    },
};

/// Lists what a Blueprint uses. Written by `wu-unreal`, the Unreal language server.
const BLUEPRINT_USAGES_EXTENSION: &str = "blueprint-usages";
const BLUEPRINT_USAGES_DIRECTORY: &str = ".wu/blueprint-usages/";
const OPEN_BLUEPRINT_COMMAND: &str = "unreal.openBlueprint";
const FIND_REDIRECT_COMMAND: &str = "unreal.findPropertyRedirect";
const ADD_REDIRECT_COMMAND: &str = "unreal.addPropertyRedirect";

/// The asset that a list of Blueprint usages is about, as a path in Unreal's
/// Content folders. The list for the package `/Game/Doors/BP_Door` is
/// `.wu/blueprint-usages/Game/Doors/BP_Door.blueprint-usages`, and stands for
/// `Content/Doors/BP_Door`. Other packages start with the name of their plugin.
pub(crate) fn blueprint_content_path(list_path: &str) -> Option<String> {
    let path = list_path
        .strip_suffix(BLUEPRINT_USAGES_EXTENSION)?
        .strip_suffix('.')?
        .replace('\\', "/");
    let (project, package) = path.split_once(BLUEPRINT_USAGES_DIRECTORY)?;
    if !project.is_empty() && !project.ends_with('/') {
        return None;
    }
    let (mount, asset) = package.split_once('/')?;
    Some(if mount == "Game" {
        format!("{project}Content/{asset}")
    } else {
        format!("{project}{mount}/Content/{asset}")
    })
}

/// Opens the usage on `row` in the Unreal Editor if `buffer` lists Blueprint
/// usages. Returns false if the buffer should open as usual.
pub(crate) fn open_blueprint_usage(
    workspace: &mut Workspace,
    buffer: &Entity<Buffer>,
    row: u32,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> bool {
    let Some(file) = project::File::from_dyn(buffer.read(cx).file()) else {
        return false;
    };
    if file.path.extension() != Some(BLUEPRINT_USAGES_EXTENSION) {
        return false;
    }
    let path = file.worktree.read(cx).absolutize(&file.path);
    let worktree_id = file.worktree_id(cx);
    let lsp_store = workspace.project().read(cx).lsp_store();
    let server_id = server_with_command(&lsp_store, worktree_id, OPEN_BLUEPRINT_COMMAND, cx);
    // Without the server the list is still worth reading.
    let Some(server_id) = server_id else {
        return false;
    };
    let arguments = vec![serde_json::json!({
        "path": path.to_string_lossy(),
        "line": row,
    })];
    let open = lsp_store.update(cx, |lsp_store, cx| {
        lsp_store.execute_lsp_command(server_id, OPEN_BLUEPRINT_COMMAND.to_string(), arguments, cx)
    });
    open.detach_and_notify_err(cx.weak_entity(), window, cx);
    true
}

fn server_with_command(
    lsp_store: &Entity<LspStore>,
    worktree_id: WorktreeId,
    command: &str,
    cx: &App,
) -> Option<LanguageServerId> {
    let lsp_store = lsp_store.read(cx);
    lsp_store
        .language_server_statuses()
        .filter(|(_, status)| status.worktree.is_none_or(|id| id == worktree_id))
        .find(|(server_id, _)| {
            lsp_store
                .lsp_server_capabilities
                .get(server_id)
                .and_then(|capabilities| capabilities.execute_command_provider.as_ref())
                .is_some_and(|provider| provider.commands.iter().any(|name| name == command))
        })
        .map(|(server_id, _)| server_id)
}

/// The part of the server's redirect that is shown. The rest only goes back to it.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct PropertyRedirect {
    old_name: String,
    new_name: String,
    config_path: PathBuf,
    /// Where earlier redirects to the old name may be, besides `config_path`.
    project_config_path: Option<PathBuf>,
}

/// The old and new name, for a quick fix of clangd's that renames a symbol.
pub(crate) fn renamed_by_action(action: &CodeAction, buffer: &Buffer) -> Option<(String, String)> {
    let command = action.lsp_action.command()?;
    if command.command != "clangd.applyRename" {
        return None;
    }
    let argument = command.arguments.as_ref()?.first()?;
    let position = lsp::Position::deserialize(argument.get("position")?).log_err()?;
    let new_name = argument.get("newName")?.as_str()?.to_string();
    let snapshot = buffer.snapshot();
    let position = snapshot.clip_point_utf16(
        Unclipped(PointUtf16::new(position.line, position.character)),
        Bias::Left,
    );
    let (range, _) = snapshot.surrounding_word(position, None);
    Some((snapshot.text_for_range(range).collect(), new_name))
}

/// Offers to add a redirect to the project's config if a rename changed a
/// property that Unreal's assets refer to by name.
pub(crate) fn offer_property_redirect(
    editor: WeakEntity<Editor>,
    workspace: WeakEntity<Workspace>,
    old_name: &str,
    new_name: &str,
    renamed: &ProjectTransaction,
    cx: &mut AsyncWindowContext,
) -> Task<Result<()>> {
    let request = workspace.update(cx, |workspace, cx| {
        let lsp_store = workspace.project().read(cx).lsp_store();
        let mut server_id = None;
        let mut files = Vec::new();
        for (buffer, transaction) in &renamed.0 {
            let buffer = buffer.read(cx);
            let Some(file) = project::File::from_dyn(buffer.file()) else {
                continue;
            };
            // Unreal only reads properties from these.
            if file.path.extension() != Some("h") {
                continue;
            }
            if server_id.is_none() {
                let worktree_id = file.worktree_id(cx);
                server_id = server_with_command(&lsp_store, worktree_id, FIND_REDIRECT_COMMAND, cx);
            }
            files.push(serde_json::json!({
                "path": file.worktree.read(cx).absolutize(&file.path).to_string_lossy(),
                "text": buffer.text(),
                "rows": buffer
                    .edited_ranges_for_transaction::<Point>(transaction)
                    .map(|range| range.start.row)
                    .collect::<Vec<_>>(),
            }));
        }
        let server_id = server_id?;
        let arguments = vec![serde_json::json!({
            "oldName": old_name,
            "newName": new_name,
            "files": files,
        })];
        let find = lsp_store.update(cx, |lsp_store, cx| {
            let command = FIND_REDIRECT_COMMAND.to_string();
            lsp_store.execute_lsp_command(server_id, command, arguments, cx)
        });
        Some((server_id, find))
    });
    cx.spawn(async move |cx| {
        let Some((server_id, find)) = request? else {
            return Ok(());
        };
        let Some(redirect) = find.await?.filter(|redirect| !redirect.is_null()) else {
            return Ok(());
        };
        let shown = PropertyRedirect::deserialize(&redirect)?;
        let config_name = shown
            .config_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let message: SharedString = t!(
            "Assets saved before this rename still use {old_name}. Add a redirect to {new_name} in {config}?",
            old_name = shown.old_name,
            new_name = shown.new_name,
            config = config_name
        )
        .to_string()
        .into();
        workspace.update(cx, |workspace, cx| {
            struct PropertyRedirectOffer;
            // A second rename must not take away the offer for the first.
            let id = NotificationId::composite::<PropertyRedirectOffer>(SharedString::from(
                redirect.to_string(),
            ));
            let workspace_handle = cx.weak_entity();
            workspace.show_notification(id, cx, |cx| {
                cx.new(|cx| {
                    MessageNotification::new(message, cx)
                        .show_suppress_button(false)
                        .primary_message(t!("Add Redirect"))
                        .primary_icon(IconName::Plus)
                        .primary_on_click(move |window, cx| {
                            add_property_redirect(
                                editor.clone(),
                                workspace_handle.clone(),
                                server_id,
                                redirect.clone(),
                                window,
                                cx,
                            )
                            .detach_and_notify_err(workspace_handle.clone(), window, cx);
                        })
                })
            });
        })
    })
}

/// Leaves the config unsaved, like the files that the rename changed.
fn add_property_redirect(
    editor: WeakEntity<Editor>,
    workspace: WeakEntity<Workspace>,
    server_id: LanguageServerId,
    redirect: serde_json::Value,
    window: &mut Window,
    cx: &mut App,
) -> Task<Result<()>> {
    window.spawn(cx, async move |cx| {
        let shown = PropertyRedirect::deserialize(&redirect)?;
        let project = workspace.read_with(cx, |workspace, _| workspace.project().clone())?;
        let mut changed = ProjectTransaction::default();
        let configs = [
            Some((&shown.config_path, false)),
            shown.project_config_path.as_ref().map(|path| (path, true)),
        ];
        for (path, only_earlier) in configs.into_iter().flatten() {
            let buffer = project
                .update(cx, |project, cx| {
                    match project.project_path_for_absolute_path(path, cx) {
                        Some(path) => project.open_buffer(path, cx),
                        None => project.open_local_buffer(path, cx),
                    }
                })
                .await?;
            let text = project
                .update(cx, |project, cx| {
                    let arguments = vec![serde_json::json!({
                        "redirect": redirect,
                        "text": buffer.read(cx).text(),
                        "onlyEarlier": only_earlier,
                    })];
                    project.lsp_store().update(cx, |lsp_store, cx| {
                        let command = ADD_REDIRECT_COMMAND.to_string();
                        lsp_store.execute_lsp_command(server_id, command, arguments, cx)
                    })
                })
                .await?
                .and_then(|text| Some(text.as_str()?.to_string()))
                .context("the Unreal language server did not add the redirect")?;
            let diff = buffer
                .read_with(cx, |buffer, cx| buffer.diff(text, cx))
                .await;
            let transaction = buffer.update(cx, |buffer, cx| {
                buffer.finalize_last_transaction();
                buffer.start_transaction();
                buffer.apply_diff(diff, cx);
                let transaction_id = buffer.end_transaction(cx)?;
                buffer.finalize_last_transaction();
                buffer.get_transaction(transaction_id).cloned()
            });
            if let Some(transaction) = transaction {
                changed.0.insert(buffer, transaction);
            }
        }
        let title = t!(
            "Redirect: {old_name} → {new_name}",
            old_name = shown.old_name,
            new_name = shown.new_name
        )
        .to_string();
        Editor::open_project_transaction(&editor, workspace, changed, title, cx).await
    })
}

pub(crate) fn find_specific_language_server_in_selection<F>(
    editor: &Editor,
    cx: &mut App,
    filter_language: F,
    language_server_name: LanguageServerName,
) -> Option<(
    text::Anchor,
    Arc<Language>,
    LanguageServerId,
    Entity<Buffer>,
)>
where
    F: Fn(&Language) -> bool,
{
    let project = editor.project.clone()?;
    let multi_buffer = editor.buffer();
    let mut seen_buffer_ids = HashSet::default();
    editor
        .selections
        .disjoint_anchors_arc()
        .iter()
        .find_map(|selection| {
            let multi_buffer = multi_buffer.read(cx);
            let multi_buffer_snapshot = multi_buffer.snapshot(cx);
            let (position, buffer) = multi_buffer_snapshot
                .anchor_to_buffer_anchor(selection.head())
                .and_then(|(anchor, _)| Some((anchor, multi_buffer.buffer(anchor.buffer_id)?)))?;
            if !seen_buffer_ids.insert(buffer.read(cx).remote_id()) {
                return None;
            }

            let language = buffer.read(cx).language_at(position)?;
            if filter_language(&language) {
                let server_id = buffer.update(cx, |buffer, cx| {
                    project
                        .read(cx)
                        .language_server_id_for_name(buffer, &language_server_name, cx)
                })?;
                Some((position, language, server_id, buffer))
            } else {
                None
            }
        })
}

async fn lsp_task_context(
    project: &Entity<Project>,
    buffer: &Entity<Buffer>,
    cx: &mut AsyncApp,
) -> Option<TaskContext> {
    let (worktree_store, environment) = project.read_with(cx, |project, _| {
        (project.worktree_store(), project.environment().clone())
    });

    let worktree_abs_path = cx.update(|cx| {
        let worktree_id = buffer.read(cx).file().map(|f| f.worktree_id(cx));

        worktree_id
            .and_then(|worktree_id| worktree_store.read(cx).worktree_for_id(worktree_id, cx))
            .and_then(|worktree| worktree.read(cx).root_dir())
    });

    let project_env = environment
        .update(cx, |environment, cx| {
            environment.buffer_environment(buffer, &worktree_store, cx)
        })
        .await;

    Some(TaskContext {
        cwd: worktree_abs_path.map(|p| p.to_path_buf()),
        project_env: project_env.unwrap_or_default(),
        ..TaskContext::default()
    })
}

pub fn lsp_tasks(
    project: Entity<Project>,
    task_sources: &HashMap<LanguageServerName, Vec<BufferId>>,
    for_position: Option<text::Anchor>,
    cx: &mut App,
) -> Task<Vec<(TaskSourceKind, Vec<(Option<LocationLink>, ResolvedTask)>)>> {
    let lsp_task_sources = task_sources
        .iter()
        .filter_map(|(name, buffer_ids)| {
            let buffers = buffer_ids
                .iter()
                .filter(|&&buffer_id| match for_position {
                    Some(for_position) => for_position.buffer_id == buffer_id,
                    None => true,
                })
                .filter_map(|&buffer_id| project.read(cx).buffer_for_id(buffer_id, cx))
                .collect::<Vec<_>>();

            let server_id = buffers.iter().find_map(|buffer| {
                project.read_with(cx, |project, cx| {
                    project.language_server_id_for_name(buffer.read(cx), name, cx)
                })
            });
            server_id.zip(Some(buffers))
        })
        .collect::<Vec<_>>();

    cx.spawn(async move |cx| {
        cx.spawn(async move |cx| {
            let mut lsp_tasks = HashMap::default();
            for (server_id, buffers) in lsp_task_sources {
                let mut new_lsp_tasks = Vec::new();
                for buffer in buffers {
                    let source_kind = match buffer.update(cx, |buffer, _| {
                        buffer.language().map(|language| language.name())
                    }) {
                        Some(language_name) => TaskSourceKind::Lsp {
                            server: server_id,
                            language_name: SharedString::from(language_name),
                        },
                        None => continue,
                    };
                    let id_base = source_kind.to_id_base();
                    let lsp_buffer_context = lsp_task_context(&project, &buffer, cx)
                        .await
                        .unwrap_or_default();

                    let runnables_task = project.update(cx, |project, cx| {
                        let buffer_id = buffer.read(cx).remote_id();
                        project.request_lsp(
                            buffer,
                            LanguageServerToQuery::Other(server_id),
                            GetLspRunnables {
                                buffer_id,
                                position: for_position,
                            },
                            cx,
                        )
                    });
                    if let Some(new_runnables) = runnables_task.await.log_err() {
                        new_lsp_tasks.extend(new_runnables.runnables.into_iter().filter_map(
                            |(location, runnable)| {
                                let resolved_task =
                                    runnable.resolve_task(&id_base, &lsp_buffer_context)?;
                                Some((location, resolved_task))
                            },
                        ));
                    }
                    if !new_lsp_tasks.is_empty() {
                        lsp_tasks
                            .entry(source_kind)
                            .or_insert_with(Vec::new)
                            .append(&mut new_lsp_tasks);
                    }
                }
            }
            lsp_tasks.into_iter().collect()
        })
        .with_timeout(Duration::from_millis(200), &cx.background_executor())
        .unwrap_or_else(|_| {
            log::debug!("Timed out waiting for LSP tasks");
            Vec::new()
        })
        .await
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use futures::StreamExt as _;
    use gpui::{AppContext as _, Entity, TestAppContext};
    use language::{FakeLspAdapter, Language};
    use languages::rust_lang;
    use lsp::{LanguageServerId, LanguageServerName};
    use multi_buffer::MultiBuffer;
    use project::{FakeFs, Project};
    use util::path;

    use crate::{MoveToEnd, editor_tests::init_test, test::build_editor_with_project};

    use super::{blueprint_content_path, find_specific_language_server_in_selection};

    #[test]
    fn test_blueprint_content_path() {
        for (list, asset) in [
            (
                r".wu\blueprint-usages\Game\Doors\BP_Door.blueprint-usages",
                Some("Content/Doors/BP_Door"),
            ),
            (
                ".wu/blueprint-usages/Game/BP_Door.blueprint-usages",
                Some("Content/BP_Door"),
            ),
            (
                ".wu/blueprint-usages/Extra/UI/WBP_Menu.blueprint-usages",
                Some("Extra/Content/UI/WBP_Menu"),
            ),
            (
                "MyGame/.wu/blueprint-usages/Game/BP_Door.blueprint-usages",
                Some("MyGame/Content/BP_Door"),
            ),
            ("Source/Door.cpp", None),
            ("Notes/Door.blueprint-usages", None),
            (".wu/blueprint-usages/Game/BP_Door.txt", None),
        ] {
            assert_eq!(blueprint_content_path(list).as_deref(), asset, "{list}");
        }
    }

    #[gpui::test]
    async fn test_find_language_server_at_end_of_file(cx: &mut TestAppContext) {
        init_test(cx, |_| {});

        let fs = FakeFs::new(cx.executor());
        fs.insert_file(path!("/file.rs"), "fn main() {}".into())
            .await;

        let project = Project::test(fs, [path!("/file.rs").as_ref()], cx).await;
        let language_registry = project.read_with(cx, |project, _| project.languages().clone());
        language_registry.add(rust_lang());
        let mut fake_servers =
            language_registry.register_fake_lsp("Rust", FakeLspAdapter::default());

        let underlying_buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(path!("/file.rs"), cx)
            })
            .await
            .unwrap();

        let buffer = cx.new(|cx| MultiBuffer::singleton(underlying_buffer.clone(), cx));
        let (editor, cx) = cx.add_window_view(|window, cx| {
            build_editor_with_project(project.clone(), buffer, window, cx)
        });

        let fake_server = fake_servers.next().await.unwrap();
        cx.executor().run_until_parked();

        let expected_server_id = fake_server.server.server_id();
        let language_server_name = LanguageServerName::new_static("the-fake-language-server");
        let filter = |language: &Language| language.name().as_ref() == "Rust";

        let assert_result = |result: Option<(
            text::Anchor,
            Arc<Language>,
            LanguageServerId,
            Entity<language::Buffer>,
        )>,
                             message: &str| {
            let (_, language, server_id, buffer) = result.expect(message);
            assert_eq!(
                language.name().as_ref(),
                "Rust",
                "{message}: wrong language"
            );
            assert_eq!(server_id, expected_server_id, "{message}: wrong server ID");
            assert_eq!(buffer, underlying_buffer, "{message}: wrong buffer");
        };

        editor.update(cx, |editor, cx| {
            assert_result(
                find_specific_language_server_in_selection(
                    editor,
                    cx,
                    filter,
                    language_server_name.clone(),
                ),
                "should find correct language server at beginning of file",
            );
        });

        editor.update_in(cx, |editor, window, cx| {
            editor.move_to_end(&MoveToEnd, window, cx);
        });

        editor.update(cx, |editor, cx| {
            assert_result(
                find_specific_language_server_in_selection(
                    editor,
                    cx,
                    filter,
                    language_server_name.clone(),
                ),
                "should find correct language server at end of file",
            );
        });
    }
}
