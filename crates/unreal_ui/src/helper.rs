//! Talks to `wu-unreal new-class`, which knows the project's modules and the
//! engine's classes. Each side sends one JSON object per line.

use std::{
    path::{Path, PathBuf},
    pin::pin,
};

use anyhow::{Context as _, Result, anyhow};
use futures::{
    AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, StreamExt as _,
    channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded},
    future::{Either, join, select},
    io::BufReader,
};
use gpui::{App, AppContext as _, SharedString};
use serde::{Deserialize, Serialize};
use util::{
    ResultExt as _,
    command::{Stdio, new_command},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParentKind {
    #[default]
    Class,
    Interface,
    SlateWidget,
    Empty,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Parent {
    pub kind: ParentKind,
    pub name: SharedString,
    pub base: SharedString,
    pub module: SharedString,
    pub include: SharedString,
    pub header: SharedString,
    pub description: SharedString,
    pub in_project: bool,
    pub is_exported: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Module {
    pub name: SharedString,
    pub folder: String,
    pub default_folder: String,
}

#[derive(Debug, Serialize)]
pub struct Request {
    pub id: u64,
    pub name: String,
    pub parent: Parent,
    pub folder: String,
    pub create: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Plan {
    pub class_name: SharedString,
    pub header: SharedString,
    pub source: SharedString,
    pub changes: Vec<SharedString>,
    pub warnings: Vec<SharedString>,
}

#[derive(Debug, Deserialize)]
pub struct CreatedFile {
    pub path: PathBuf,
    pub line: u32,
    pub column: u32,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Message {
    Project {
        modules: Vec<Module>,
        folder: String,
        common: Vec<Parent>,
    },
    Progress {
        done: usize,
        total: usize,
    },
    Classes {
        classes: Vec<Parent>,
        is_complete: bool,
    },
    ClassesFailed {
        message: SharedString,
    },
    Plan {
        id: u64,
        #[serde(flatten)]
        plan: Plan,
    },
    Created {
        id: u64,
        files: Vec<CreatedFile>,
        problem: Option<SharedString>,
    },
    Rejected {
        id: u64,
        message: SharedString,
    },
}

pub struct Helper {
    pub requests: UnboundedSender<Request>,
    /// Ends after an error, which says why the helper stopped.
    pub messages: UnboundedReceiver<Result<Message>>,
}

impl Helper {
    /// Closing `requests` lets the process finish what it is indexing and exit.
    pub fn start(program: PathBuf, project_file: &Path, folder: Option<&Path>, cx: &App) -> Self {
        let (requests, request_receiver) = unbounded();
        let (message_sender, messages) = unbounded();
        let mut command = new_command(program);
        command.arg("new-class").arg(project_file);
        if let Some(folder) = folder {
            command.arg("--folder").arg(folder);
        }
        cx.background_spawn(async move {
            if let Err(error) = run(command, request_receiver, &message_sender).await {
                // Fails when the dialog has closed, and nobody is waiting for it.
                message_sender.unbounded_send(Err(error)).ok();
            }
        })
        .detach();
        Self { requests, messages }
    }
}

async fn run(
    mut command: util::command::Command,
    mut requests: UnboundedReceiver<Request>,
    messages: &UnboundedSender<Result<Message>>,
) -> Result<()> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting wu-unreal")?;
    let mut input = child.stdin.take().context("wu-unreal has no input")?;
    let output = child.stdout.take().context("wu-unreal has no output")?;
    let mut errors = child.stderr.take().context("wu-unreal has no errors")?;

    let write = async move {
        while let Some(request) = requests.next().await {
            let mut line = serde_json::to_string(&request)?;
            line.push('\n');
            input.write_all(line.as_bytes()).await?;
            input.flush().await?;
        }
        anyhow::Ok(())
    };
    let read = async {
        let mut lines = BufReader::new(output).lines();
        while let Some(line) = lines.next().await {
            let message = serde_json::from_str(&line?)
                .context("wu-unreal and Wu are from different versions");
            // Keep reading after the dialog closes: a full pipe would stop the
            // helper from finishing its index.
            messages.unbounded_send(message).ok();
        }
        anyhow::Ok(())
    };
    let read_errors = async {
        let mut text = String::new();
        errors.read_to_string(&mut text).await?;
        anyhow::Ok(text)
    };
    // The helper can stop by itself, when there is still a dialog to write for.
    let (read, error_text) = match select(pin!(write), pin!(join(read, read_errors))).await {
        Either::Left((written, reading)) => {
            written.log_err();
            reading.await
        }
        Either::Right((finished, _)) => finished,
    };
    let status = child.status().await?;
    read?;
    let error_text = error_text?;
    if status.success() {
        return Ok(());
    }
    if error_text.contains("unrecognized subcommand") {
        return Err(anyhow!(
            "This version of wu-unreal can't create classes. Install the one that came with this \
             version of Wu."
        ));
    }
    let error_text = error_text.trim();
    Err(anyhow!(
        "{}",
        error_text.strip_prefix("wu-unreal: ").unwrap_or(error_text)
    ))
}
