//! OpenAI Responses API 原生压缩窗口（`/v1/responses/compact`）与引用/对数概率数据结构。

use serde::{Deserialize, Serialize};

use crate::macros::{deserialize_null_default, wire_enum, wire_structs};
use crate::protocol::AssistantPhase;

use super::reasoning::{ReasoningTextContent, SummaryTextContent};

wire_enum! {
    #[serde(tag = "type", rename_all = "snake_case")]
    no_eq pub enum Annotation {
        FileCitation { file_id: String, index: u32, filename?: String },
        UrlCitation { url: String, #[serde(default)] start_index: u32, #[serde(default)] end_index: u32, title?: String },
        ContainerFileCitation { container_id: String, file_id: String, filename: String, #[serde(default)] start_index: u32, #[serde(default)] end_index: u32 },
        FilePath { file_id: String, index: u32 },
        #[serde(other)] Unknown,
    }
}

wire_structs! {
    no_eq pub struct ResponseTopLogProb {
        pub token?: String,
        #[serde(default, deserialize_with = "deserialize_null_default", skip_serializing_if = "Vec::is_empty")] pub bytes: Vec<u8>,
        pub logprob?: f64,
    }
    no_eq pub struct LogProb {
        pub token: String,
        #[serde(default, deserialize_with = "deserialize_null_default", skip_serializing_if = "Vec::is_empty")] pub bytes: Vec<u8>,
        pub logprob: f64,
        #[serde(default, deserialize_with = "deserialize_null_default", skip_serializing_if = "Vec::is_empty")] pub top_logprobs: Vec<ResponseTopLogProb>,
    }
    pub struct CompactAudio { pub data: String, pub format: String }
}

wire_enum! {
    #[serde(tag = "type", rename_all = "snake_case")]
    no_eq pub enum CompactContentBlock {
        InputText { text: String },
        OutputText { text: String, annotations?: Vec<Annotation>, logprobs?: Vec<LogProb> },
        InputImage { image_url?: String, file_id?: String, detail?: String },
        InputFile { file_id?: String, file_data?: String, file_url?: String, filename?: String },
        InputAudio { input_audio: CompactAudio },
        InputVideo { video_url: String },
        Refusal { refusal: String },
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CompactMessageContent {
    Text(String),
    Blocks(Vec<CompactContentBlock>),
}

wire_enum! {
    #[serde(tag = "type", rename_all = "snake_case")]
    no_eq pub enum CompactItem {
        #[serde(alias = "compaction_summary")]
        Compaction { id?: String, encrypted_content: String },
        Message { id?: String, role: String, content: CompactMessageContent, status?: String, phase?: AssistantPhase },
        Reasoning { id: String, summary?: Vec<SummaryTextContent>, content?: Vec<ReasoningTextContent>, encrypted_content?: String, status?: String },
        FunctionCall { id?: String, call_id: String, name: String, arguments: String, status?: String },
        FunctionCallOutput { id?: String, call_id: String, output: CompactMessageContent, status?: String },
    }
}
