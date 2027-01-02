//! `textDocument/inlineCompletion` from LSP 3.18, and the Copilot language server's sign-in.

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Params {
    pub text_document: lsp::VersionedTextDocumentIdentifier,
    pub position: lsp::Position,
    pub context: Context,
    pub formatting_options: FormattingOptions,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Context {
    /// 1 when the user asked, 2 when they were typing.
    pub trigger_kind: u8,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct FormattingOptions {
    pub tab_size: u32,
    pub insert_spaces: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    pub insert_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<lsp::Range>,
    /// To be run when the suggestion is accepted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<lsp::Command>,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(untagged)]
pub enum Response {
    List { items: Vec<Item> },
    Items(Vec<Item>),
}

impl Response {
    pub fn into_items(self) -> Vec<Item> {
        match self {
            Response::List { items } | Response::Items(items) => items,
        }
    }
}

pub enum InlineCompletion {}

impl lsp::request::Request for InlineCompletion {
    type Params = Params;
    type Result = Option<Response>;
    const METHOD: &'static str = "textDocument/inlineCompletion";
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SignInResult {
    pub status: String,
    #[serde(default)]
    pub user_code: Option<String>,
    #[serde(default)]
    pub verification_uri: Option<String>,
    #[serde(default)]
    pub command: Option<lsp::Command>,
}

pub enum SignIn {}

impl lsp::request::Request for SignIn {
    type Params = serde_json::Value;
    type Result = SignInResult;
    const METHOD: &'static str = "signIn";
}

pub enum SignOut {}

impl lsp::request::Request for SignOut {
    type Params = serde_json::Value;
    type Result = serde_json::Value;
    const METHOD: &'static str = "signOut";
}
