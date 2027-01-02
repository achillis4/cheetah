use anyhow::Context as _;
use collections::HashMap;
use fancy_regex::Regex;
use serde::Deserialize;
use util::ResultExt as _;

use crate::{
    BuildTaskDefinition, DebugScenario, DebugTaskFile, EnvVariableReplacer, TcpArgumentsTemplate,
    VariableName,
};

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct VsCodeDebugTaskDefinition {
    r#type: String,
    name: String,
    #[serde(default)]
    port: Option<u16>,
    #[serde(flatten)]
    other_attributes: serde_json::Value,
}

impl VsCodeDebugTaskDefinition {
    fn try_to_zed(mut self, replacer: &EnvVariableReplacer) -> anyhow::Result<DebugScenario> {
        let label = replacer.replace(&self.name);
        let mut config = replacer.replace_value(self.other_attributes);
        let adapter = task_type_to_adapter_name(&self.r#type);
        if let Some(config) = config.as_object_mut()
            && adapter == "JavaScript"
        {
            config.insert("type".to_owned(), self.r#type.clone().into());
            if let Some(port) = self.port.take() {
                config.insert("port".to_owned(), port.into());
            }
        }
        let build = config
            .get("preLaunchTask")
            .and_then(|label| label.as_str())
            .map(|label| BuildTaskDefinition::ByName(label.to_owned().into()));
        let definition = DebugScenario {
            label: label.into(),
            build,
            adapter: adapter.into(),
            tcp_connection: self.port.map(|port| TcpArgumentsTemplate {
                port: Some(port),
                host: None,
                timeout: None,
            }),
            config,
        };
        Ok(definition)
    }
}

impl VsCodeCompound {
    fn try_to_zed(self, scenarios: &[DebugScenario]) -> anyhow::Result<DebugScenario> {
        let members = self
            .configurations
            .iter()
            .map(|name| {
                scenarios
                    .iter()
                    .find(|scenario| scenario.label == name.as_str())
                    .with_context(|| {
                        format!(
                            "compound `{}` names the unknown configuration `{name}`",
                            self.name
                        )
                    })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let adapter = members
            .first()
            .map(|member| member.adapter.clone())
            .with_context(|| format!("compound `{}` has no configurations", self.name))?;
        let mut config = serde_json::Map::new();
        config.insert("compound".to_owned(), serde_json::to_value(&members)?);
        if let Some(task) = self.pre_launch_task {
            config.insert("preLaunchTask".to_owned(), task.into());
        }
        Ok(DebugScenario {
            label: self.name.into(),
            adapter,
            build: None,
            tcp_connection: None,
            config: config.into(),
        })
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct VsCodeDebugTaskFile {
    #[serde(default)]
    version: Option<String>,
    configurations: Vec<VsCodeDebugTaskDefinition>,
    #[serde(default)]
    compounds: Vec<VsCodeCompound>,
}

/// Several configurations that are started together.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct VsCodeCompound {
    name: String,
    configurations: Vec<String>,
    #[serde(default)]
    pre_launch_task: Option<String>,
}

/// A `serverReadyAction` of a launch configuration: opens the page of a server once the server
/// says where it listens.
#[derive(Debug)]
pub struct ServerReadyAction {
    pattern: Regex,
    uri_format: Option<String>,
}

impl ServerReadyAction {
    const DEFAULT_PATTERN: &'static str = r"listening on.*?(https?://\S+|[0-9]+)";

    pub fn from_config(config: &serde_json::Value) -> anyhow::Result<Option<Self>> {
        let Some(action) = config.get("serverReadyAction") else {
            return Ok(None);
        };
        let field = |name: &str| action.get(name).and_then(|value| value.as_str());
        if let Some(kind) = field("action")
            && kind != "openExternally"
        {
            anyhow::bail!("the serverReadyAction `{kind}` is not supported");
        }
        let pattern = Regex::new(field("pattern").unwrap_or(Self::DEFAULT_PATTERN))?;
        Ok(Some(Self {
            pattern,
            uri_format: field("uriFormat").map(str::to_owned),
        }))
    }

    /// The page to open, if this line of output says that the server is ready.
    pub fn url_in(&self, line: &str) -> Option<String> {
        let captures = self.pattern.captures(line).ok()??;
        let found = captures.get(1).or_else(|| captures.get(0))?.as_str();
        let url = match &self.uri_format {
            Some(format) => format.replace("%s", found),
            None if found.parse::<u16>().is_ok() => format!("http://localhost:{found}"),
            None => found.to_owned(),
        };
        // The line comes from the program being debugged, so only web pages are opened.
        (url.starts_with("http://") || url.starts_with("https://")).then_some(url)
    }
}

impl TryFrom<VsCodeDebugTaskFile> for DebugTaskFile {
    type Error = anyhow::Error;

    fn try_from(file: VsCodeDebugTaskFile) -> Result<Self, Self::Error> {
        let replacer = EnvVariableReplacer::new(HashMap::from_iter([
            (
                "workspaceFolder".to_owned(),
                VariableName::WorktreeRoot.to_string(),
            ),
            (
                "relativeFile".to_owned(),
                VariableName::RelativeFile.to_string(),
            ),
            ("file".to_owned(), VariableName::File.to_string()),
        ]))
        .with_commands([(
            "pickMyProcess".to_owned(),
            VariableName::PickProcessId.to_string(),
        )]);
        let templates = file
            .configurations
            .into_iter()
            .filter_map(|config| config.try_to_zed(&replacer).log_err())
            .collect::<Vec<_>>();
        let mut templates = templates;
        let compounds = file
            .compounds
            .into_iter()
            .filter_map(|compound| compound.try_to_zed(&templates).log_err())
            .collect::<Vec<_>>();
        templates.extend(compounds);
        Ok(DebugTaskFile(templates))
    }
}

fn task_type_to_adapter_name(task_type: &str) -> String {
    match task_type {
        "pwa-node" | "node" | "node-terminal" | "chrome" | "pwa-chrome" | "edge" | "pwa-edge"
        | "msedge" | "pwa-msedge" | "cheetah-browser" => "JavaScript",
        "go" => "Delve",
        "php" => "Xdebug",
        "cppdbg" | "lldb" => "CodeLLDB",
        "debugpy" => "Debugpy",
        "rdbg" => "rdbg",
        _ => task_type,
    }
    .to_owned()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::{DebugScenario, DebugTaskFile, VariableName};

    use super::VsCodeDebugTaskFile;

    #[test]
    fn test_parsing_vscode_launch_json() {
        let raw = r#"
            {
                "version": "0.2.0",
                "configurations": [
                    {
                        "name": "Debug my JS app",
                        "request": "launch",
                        "type": "node",
                        "program": "${workspaceFolder}/xyz.js",
                        "showDevDebugOutput": false,
                        "stopOnEntry": true,
                        "args": ["--foo", "${workspaceFolder}/thing"],
                        "cwd": "${workspaceFolder}/${env:FOO}/sub",
                        "env": {
                            "X": "Y"
                        },
                        "port": 17
                    },
                ]
            }
        "#;
        let parsed: VsCodeDebugTaskFile =
            serde_json_lenient::from_str(raw).expect("deserializing launch.json");
        let zed = DebugTaskFile::try_from(parsed).expect("converting to Cheetah debug templates");
        pretty_assertions::assert_eq!(
            zed,
            DebugTaskFile(vec![DebugScenario {
                label: "Debug my JS app".into(),
                adapter: "JavaScript".into(),
                config: json!({
                    "request": "launch",
                    "program": "${ZED_WORKTREE_ROOT}/xyz.js",
                    "showDevDebugOutput": false,
                    "stopOnEntry": true,
                    "args": [
                        "--foo",
                        "${ZED_WORKTREE_ROOT}/thing",
                    ],
                    "cwd": "${ZED_WORKTREE_ROOT}/${FOO}/sub",
                    "env": {
                        "X": "Y",
                    },
                    "type": "node",
                    "port": 17,
                }),
                tcp_connection: None,
                build: None
            }])
        );
    }

    #[test]
    fn test_command_pickmyprocess_replacement() {
        let raw = r#"
            {
                "version": "0.2.0",
                "configurations": [
                    {
                        "name": "Attach to Process",
                        "request": "attach",
                        "type": "cppdbg",
                        "processId": "${command:pickMyProcess}"
                    }
                ]
            }
        "#;
        let parsed: VsCodeDebugTaskFile =
            serde_json_lenient::from_str(raw).expect("deserializing launch.json");
        let zed = DebugTaskFile::try_from(parsed).expect("converting to Cheetah debug templates");

        let expected_placeholder = format!("${{{}}}", VariableName::PickProcessId);
        pretty_assertions::assert_eq!(
            zed,
            DebugTaskFile(vec![DebugScenario {
                label: "Attach to Process".into(),
                adapter: "CodeLLDB".into(),
                config: json!({
                    "request": "attach",
                    "processId": expected_placeholder,
                }),
                tcp_connection: None,
                build: None
            }])
        );
    }

    #[test]
    fn test_pre_launch_task_becomes_the_build_task() {
        let file: VsCodeDebugTaskFile = serde_json_lenient::from_str(
            r#"{ "configurations": [
                { "name": "app", "type": "node", "request": "launch", "preLaunchTask": "server" }
            ] }"#,
        )
        .unwrap();
        let DebugTaskFile(scenarios) = file.try_into().unwrap();
        assert_eq!(
            scenarios[0].build,
            Some(crate::BuildTaskDefinition::ByName("server".into()))
        );
    }

    #[test]
    fn test_compounds_hold_their_configurations() {
        let file: VsCodeDebugTaskFile = serde_json_lenient::from_str(
            r#"{
                "configurations": [
                    { "name": "server", "type": "node", "request": "launch" },
                    { "name": "client", "type": "chrome", "request": "launch" }
                ],
                "compounds": [
                    { "name": "both", "configurations": ["server", "client"], "preLaunchTask": "build" },
                    { "name": "broken", "configurations": ["missing"] }
                ]
            }"#,
        )
        .unwrap();
        let DebugTaskFile(scenarios) = file.try_into().unwrap();
        assert_eq!(scenarios.len(), 3);
        assert_eq!(scenarios[2].label, "both");
        assert_eq!(scenarios[2].config["preLaunchTask"], "build");
        let members: Vec<DebugScenario> =
            serde_json::from_value(scenarios[2].config["compound"].clone()).unwrap();
        assert_eq!(members, scenarios[..2]);
    }

    #[test]
    fn test_server_ready_action() {
        let action = |action: serde_json::Value| {
            crate::ServerReadyAction::from_config(&json!({ "serverReadyAction": action }))
        };
        let default = action(json!({})).unwrap().unwrap();
        assert_eq!(
            default.url_in("Server listening on port 3000").as_deref(),
            Some("http://localhost:3000")
        );
        assert_eq!(
            default
                .url_in("listening on https://127.0.0.1:8443/a")
                .as_deref(),
            Some("https://127.0.0.1:8443/a")
        );
        assert_eq!(default.url_in("starting"), None);
        let custom = action(json!({
            "action": "openExternally",
            "pattern": "Local: +port ([0-9]+)",
            "uriFormat": "http://localhost:%s/app"
        }))
        .unwrap()
        .unwrap();
        assert_eq!(
            custom.url_in("  Local:  port 5173").as_deref(),
            Some("http://localhost:5173/app")
        );
        let file_url = action(json!({ "pattern": "(file:\\S+)" }))
            .unwrap()
            .unwrap();
        assert_eq!(file_url.url_in("file:///etc/passwd"), None);
        assert!(action(json!({ "action": "debugWithChrome" })).is_err());
    }
}
