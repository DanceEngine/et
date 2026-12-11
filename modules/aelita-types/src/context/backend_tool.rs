//! 服务端托管执行的工具调用上下文条目。

use aelita_protocol::openai::responses::items::{
    CodeInterpreterToolCall, CustomToolCall, WebSearchAction, WebSearchToolCall,
};
use aelita_protocol::openai::responses::tools::ResponsesToolCall;
use serde::{Deserialize, Serialize};

use crate::macros::{truncate_bytes, wire_struct};

wire_struct! { no_eq pub struct BackendToolCallItem { pub kind: BackendToolKind } }

impl BackendToolCallItem {
    #[must_use]
    pub fn new(kind: BackendToolKind) -> Self {
        Self { kind }
    }

    #[must_use]
    pub fn id(&self) -> Option<&str> {
        match &self.kind {
            BackendToolKind::WebSearch(ws) => Some(ws.id.as_str()),
            BackendToolKind::XSearch(ct) => ct.id.as_deref().or(Some(ct.call_id.as_str())),
            BackendToolKind::CodeInterpreter(ci) => Some(ci.id.as_str()),
            BackendToolKind::Responses { call } => call.identity().0,
        }
    }

    #[must_use]
    pub fn text_summary(&self) -> String {
        match &self.kind {
            BackendToolKind::WebSearch(ws) => {
                let desc = match ws.action.as_ref() {
                    Some(WebSearchAction::Search { query, queries, .. }) => {
                        match query
                            .as_deref()
                            .or_else(|| queries.first().map(String::as_str))
                        {
                            Some(term) => format!("search: {term}"),
                            None => "search".to_owned(),
                        }
                    }
                    Some(WebSearchAction::OpenPage { url }) => match url.as_deref() {
                        Some(target) => format!("open: {target}"),
                        None => "open".to_owned(),
                    },
                    Some(WebSearchAction::FindInPage { pattern, url }) => match url.as_deref() {
                        Some(target) => format!("find \"{pattern}\" in {target}"),
                        None => format!("find \"{pattern}\""),
                    },
                    Some(WebSearchAction::Unknown) | None => "search".to_owned(),
                };
                format!("[backend web_search] {desc}")
            }
            BackendToolKind::XSearch(ct) => format!("[backend x_search] {}({})", ct.name, ct.input),
            BackendToolKind::CodeInterpreter(ci) => match ci.code.as_deref() {
                Some(code) if code.len() > 100 => format!(
                    "[backend code_interpreter] {}...",
                    truncate_bytes(code, 100)
                ),
                Some(code) => format!("[backend code_interpreter] {code}"),
                None => "[backend code_interpreter]".to_owned(),
            },
            BackendToolKind::Responses { call } => format!("[backend {}]", call.identity().1),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "tool_type", rename_all = "snake_case")]
pub enum BackendToolKind {
    WebSearch(WebSearchToolCall),
    XSearch(CustomToolCall),
    CodeInterpreter(CodeInterpreterToolCall),
    Responses { call: Box<ResponsesToolCall> },
}

impl BackendToolKind {
    #[must_use]
    pub fn from_custom_tool_call(call: CustomToolCall) -> Self {
        match call.name.as_str() {
            "x_keyword_search" | "x_semantic_search" | "x_user_search" | "x_thread_fetch" => {
                Self::XSearch(call)
            }
            _ => Self::Responses {
                call: Box::new(ResponsesToolCall::CustomToolCall(call)),
            },
        }
    }
}
