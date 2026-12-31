//! The part of the Model Context Protocol that a server of tools needs: `initialize`,
//! `tools/list`, `tools/call` and `ping`, as JSON-RPC messages, one per line.

use serde_json::{Value, json};

const PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

pub struct Tool {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
}

pub enum Content {
    Text(String),
    Image { png: Vec<u8> },
}

/// What a tool returns: its content, or a message saying why it failed, which the agent reads.
pub type ToolResult = Result<Vec<Content>, String>;

/// What to do with a message from the client.
#[derive(Debug, PartialEq)]
pub enum Incoming {
    Reply(Value),
    Call {
        id: Value,
        name: String,
        arguments: Value,
    },
    /// A notification, or a reply to a request the server never sends.
    Ignore,
}

pub fn handle_message(
    line: &str,
    server_name: &str,
    instructions: &str,
    tools: &[Tool],
) -> Incoming {
    let Ok(message) = serde_json::from_str::<Value>(line) else {
        return Incoming::Reply(error(Value::Null, -32700, "Parse error"));
    };
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        return Incoming::Ignore;
    };
    let Some(id) = message.get("id").cloned() else {
        return Incoming::Ignore;
    };
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    match method {
        "initialize" => {
            let requested = params.get("protocolVersion").and_then(Value::as_str);
            let version = requested
                .filter(|requested| PROTOCOL_VERSIONS.contains(requested))
                .unwrap_or(PROTOCOL_VERSIONS[0]);
            Incoming::Reply(result(
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": server_name, "version": env!("CARGO_PKG_VERSION") },
                    "instructions": instructions,
                }),
            ))
        }
        "ping" => Incoming::Reply(result(id, json!({}))),
        "tools/list" => {
            let tools = tools
                .iter()
                .map(|tool| {
                    json!({
                        "name": tool.name,
                        "description": tool.description,
                        "inputSchema": tool.input_schema,
                    })
                })
                .collect::<Vec<_>>();
            Incoming::Reply(result(id, json!({ "tools": tools })))
        }
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Incoming::Reply(error(id, -32602, "tools/call needs a tool name"));
            };
            if !tools.iter().any(|tool| tool.name == name) {
                return Incoming::Reply(error(id, -32602, &format!("Unknown tool: {name}")));
            }
            let arguments = params
                .get("arguments")
                .cloned()
                .filter(|arguments| !arguments.is_null())
                .unwrap_or_else(|| json!({}));
            Incoming::Call {
                id,
                name: name.to_string(),
                arguments,
            }
        }
        _ => Incoming::Reply(error(id, -32601, &format!("Method not found: {method}"))),
    }
}

pub fn call_result(id: Value, outcome: ToolResult) -> Value {
    let (content, is_error) = match outcome {
        Ok(content) => (content, false),
        Err(message) => (vec![Content::Text(message)], true),
    };
    let content = content
        .into_iter()
        .map(|content| match content {
            Content::Text(text) => json!({ "type": "text", "text": text }),
            Content::Image { png } => {
                use base64::Engine as _;
                json!({
                    "type": "image",
                    "data": base64::engine::general_purpose::STANDARD.encode(png),
                    "mimeType": "image/png",
                })
            }
        })
        .collect::<Vec<_>>();
    result(id, json!({ "content": content, "isError": is_error }))
}

fn result(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools() -> Vec<Tool> {
        vec![Tool {
            name: "browser_open",
            description: "Opens a page.",
            input_schema: json!({ "type": "object", "properties": { "url": { "type": "string" } } }),
        }]
    }

    fn reply_to(line: &str) -> Value {
        match handle_message(line, "cheetah-browser", "Use the tools.", &tools()) {
            Incoming::Reply(reply) => reply,
            other => panic!("expected a reply to {line}, got {other:?}"),
        }
    }

    #[test]
    fn initialize_agrees_on_a_version() {
        let reply = reply_to(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"claude-code"}}}"#,
        );
        assert_eq!(reply["id"], 1);
        assert_eq!(reply["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(reply["result"]["serverInfo"]["name"], "cheetah-browser");
        assert_eq!(reply["result"]["instructions"], "Use the tools.");
        assert!(reply["result"]["capabilities"]["tools"].is_object());

        let reply = reply_to(
            r#"{"jsonrpc":"2.0","id":"a","method":"initialize","params":{"protocolVersion":"2099-01-01"}}"#,
        );
        assert_eq!(reply["result"]["protocolVersion"], PROTOCOL_VERSIONS[0]);
    }

    #[test]
    fn tools_are_listed_and_called() {
        let reply = reply_to(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#);
        assert_eq!(reply["result"]["tools"][0]["name"], "browser_open");
        assert_eq!(reply["result"]["tools"][0]["inputSchema"]["type"], "object");

        assert_eq!(
            handle_message(
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"browser_open","arguments":{"url":"http://localhost"}}}"#,
                "cheetah-browser",
                "",
                &tools()
            ),
            Incoming::Call {
                id: json!(3),
                name: "browser_open".into(),
                arguments: json!({ "url": "http://localhost" }),
            }
        );
        let reply =
            reply_to(r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"rm"}}"#);
        assert_eq!(reply["error"]["code"], -32602);
    }

    #[test]
    fn notifications_get_no_reply_and_unknown_methods_an_error() {
        assert_eq!(
            handle_message(
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                "",
                "",
                &tools()
            ),
            Incoming::Ignore
        );
        assert_eq!(
            reply_to(r#"{"jsonrpc":"2.0","id":5,"method":"resources/list"}"#)["error"]["code"],
            -32601
        );
        assert_eq!(reply_to("not json")["error"]["code"], -32700);
        assert_eq!(
            reply_to(r#"{"jsonrpc":"2.0","id":6,"method":"ping"}"#)["result"],
            json!({})
        );
    }

    #[test]
    fn results_carry_text_images_and_errors() {
        let reply = call_result(
            json!(7),
            Ok(vec![
                Content::Text("done".into()),
                Content::Image { png: vec![1, 2, 3] },
            ]),
        );
        assert_eq!(reply["result"]["isError"], false);
        assert_eq!(
            reply["result"]["content"][0],
            json!({ "type": "text", "text": "done" })
        );
        assert_eq!(reply["result"]["content"][1]["data"], "AQID");
        assert_eq!(reply["result"]["content"][1]["mimeType"], "image/png");

        let reply = call_result(json!(8), Err("no such page".into()));
        assert_eq!(reply["result"]["isError"], true);
        assert_eq!(reply["result"]["content"][0]["text"], "no such page");
    }
}
