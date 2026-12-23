use zed::settings::LspSettings;
use zed_extension_api::{self as zed, LanguageServerId, Result, serde_json};

const SERVER_ID: &str = "unreal-ls";
const HELPER: &str = "wu-unreal";
const JSON_SERVER_ID: &str = "json-language-server";

const UPROJECT_SCHEMA: &str = include_str!("../schemas/uproject.schema.json");
const UPLUGIN_SCHEMA: &str = include_str!("../schemas/uplugin.schema.json");

struct UnrealExtension;

impl zed::Extension for UnrealExtension {
    fn new() -> Self {
        Self
    }

    fn language_server_command(
        &mut self,
        _language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<zed::Command> {
        let binary = LspSettings::for_worktree(SERVER_ID, worktree)
            .ok()
            .and_then(|settings| settings.binary);
        let args = binary
            .as_ref()
            .and_then(|binary| binary.arguments.clone())
            .unwrap_or_else(|| vec!["lsp".into()]);

        let command = binary
            .and_then(|binary| binary.path)
            .or_else(|| worktree.which(HELPER))
            .ok_or_else(|| {
                let is_unreal_project = worktree.read_text_file(".wu/unreal.json").is_ok();
                if is_unreal_project {
                    format!(
                        "`{HELPER}` is not on PATH. Install it with `cargo install --path tooling/wu-unreal` \
                         from the Wu repository, or set lsp.{SERVER_ID}.binary.path."
                    )
                } else {
                    format!(
                        "`{HELPER}` is not on PATH, so Unreal specifier completion is off. \
                         Disable {SERVER_ID} in settings if this is not an Unreal project."
                    )
                }
            })?;

        Ok(zed::Command {
            command,
            args,
            env: Default::default(),
        })
    }

    /// Teaches Wu's JSON language server the `.uproject` and `.uplugin`
    /// schemas, for completion and validation of descriptors.
    fn language_server_additional_workspace_configuration(
        &mut self,
        _language_server_id: &LanguageServerId,
        target_language_server_id: &LanguageServerId,
        _worktree: &zed::Worktree,
    ) -> Result<Option<serde_json::Value>> {
        if target_language_server_id.as_ref() != JSON_SERVER_ID {
            return Ok(None);
        }
        let uproject: serde_json::Value =
            serde_json::from_str(UPROJECT_SCHEMA).map_err(|err| err.to_string())?;
        let uplugin: serde_json::Value =
            serde_json::from_str(UPLUGIN_SCHEMA).map_err(|err| err.to_string())?;
        Ok(Some(serde_json::json!({
            "json": {
                "schemas": [
                    { "fileMatch": ["*.uproject"], "schema": uproject },
                    { "fileMatch": ["*.uplugin"], "schema": uplugin },
                ]
            }
        })))
    }
}

zed::register_extension!(UnrealExtension);
