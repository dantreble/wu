use zed::settings::LspSettings;
use zed_extension_api::{self as zed, LanguageServerId, Result, serde_json};

const SHADER_SERVER_ID: &str = "unreal-shaders";
const HELPER: &str = "wu-unreal";
const JSON_SERVER_ID: &str = "json-language-server";

const UPROJECT_SCHEMA: &str = include_str!("../schemas/uproject.schema.json");
const UPLUGIN_SCHEMA: &str = include_str!("../schemas/uplugin.schema.json");

/// Set by `wu-unreal` on tasks that run an automation test.
const DEBUG_SCENARIO_VARIABLE: &str = "WU_UNREAL_DEBUG_SCENARIO";

struct UnrealExtension;

/// Wu substitutes the test's name in the config when it starts the scenario.
fn test_debug_scenario(scenario: &str, label: String) -> Option<zed::DebugScenario> {
    let mut config: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(scenario).ok()?;
    config.remove("label");
    let mut take = |key| match config.remove(key) {
        Some(serde_json::Value::String(value)) => Some(value),
        _ => None,
    };
    let adapter = take("adapter")?;
    let build = take("build").map(zed::BuildTaskDefinition::ByName);
    Some(zed::DebugScenario {
        label,
        adapter,
        build,
        config: serde_json::Value::Object(config).to_string(),
        tcp_connection: None,
    })
}

impl zed::Extension for UnrealExtension {
    fn new() -> Self {
        Self
    }

    fn language_server_command(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<zed::Command> {
        let server_id = language_server_id.as_ref();
        let is_shader_server = server_id == SHADER_SERVER_ID;
        let binary = LspSettings::for_worktree(server_id, worktree)
            .ok()
            .and_then(|settings| settings.binary);
        let args = binary
            .as_ref()
            .and_then(|binary| binary.arguments.clone())
            .unwrap_or_else(|| vec![if is_shader_server { "shaders" } else { "lsp" }.into()]);

        let command = binary
            .and_then(|binary| binary.path)
            .or_else(|| worktree.which(HELPER))
            .ok_or_else(|| {
                let is_unreal_project = worktree.read_text_file(".wu/unreal.json").is_ok();
                if is_unreal_project {
                    format!(
                        "`{HELPER}` is not on PATH. Install it with `cargo install --path tooling/wu-unreal` \
                         from the Wu repository, or set lsp.{server_id}.binary.path."
                    )
                } else {
                    let feature = if is_shader_server {
                        "go to definition in shaders"
                    } else {
                        "Unreal specifier completion"
                    };
                    format!(
                        "`{HELPER}` is not on PATH, so {feature} is off. \
                         Disable {server_id} in settings if this is not an Unreal project."
                    )
                }
            })?;

        Ok(zed::Command {
            command,
            args,
            env: Default::default(),
        })
    }

    fn dap_locator_create_scenario(
        &mut self,
        _locator_name: String,
        build_task: zed::TaskTemplate,
        resolved_label: String,
        _debug_adapter_name: String,
    ) -> Option<zed::DebugScenario> {
        let (_, scenario) = build_task
            .env
            .iter()
            .find(|(name, _)| name == DEBUG_SCENARIO_VARIABLE)?;
        test_debug_scenario(scenario, resolved_label)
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
