//! Private Responses API wire shapes.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;

#[derive(Debug, Serialize)]
pub(crate) struct ResponsesRequest<'a> {
    pub(crate) model: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) instructions: Option<String>,
    pub(crate) input: Vec<ResponsesInputItem<'a>>,
    pub(crate) stream: bool,
    pub(crate) store: bool,
    pub(crate) parallel_tool_calls: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) prompt_cache_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) max_output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reasoning: Option<ResponsesReasoning<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) include: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) service_tier: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) text: Option<ResponsesText<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) tools: Vec<ResponsesTool<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) tool_choice: Option<&'static str>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ResponsesReasoning<'a> {
    pub(crate) effort: &'a str,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(crate) enum ResponsesInputItem<'a> {
    Message(ResponsesMessageInputItem<'a>),
    AssistantMessage(ResponsesAssistantMessageInputItem<'a>),
    Reasoning {
        #[serde(rename = "type")]
        kind: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<&'a str>,
        summary: Vec<ResponsesReasoningSummaryItem<'a>>,
        encrypted_content: &'a str,
    },
    FunctionCall(ResponsesFunctionCallInputItem<'a>),
    FunctionCallOutput(ResponsesFunctionCallOutputInputItem<'a>),
}

impl<'a> ResponsesInputItem<'a> {
    pub(crate) fn message(role: &'static str, text: impl Into<Cow<'a, str>>) -> Self {
        let text = text.into();
        if role == "assistant" {
            return Self::AssistantMessage(ResponsesAssistantMessageInputItem {
                kind: "message",
                role,
                content: vec![ResponsesOutputMessageContent::output_text(text)],
            });
        }

        Self::Message(ResponsesMessageInputItem {
            role,
            content: vec![ResponsesInputContent::Text { text }],
        })
    }

    pub(crate) fn message_content(
        role: &'static str,
        content: Vec<ResponsesInputContent<'a>>,
    ) -> Self {
        Self::Message(ResponsesMessageInputItem { role, content })
    }

    pub(crate) fn reasoning(
        id: Option<&'a str>,
        summary: &'a [String],
        encrypted_content: &'a str,
    ) -> Self {
        let summary = summary
            .iter()
            .map(|t| ResponsesReasoningSummaryItem::SummaryText {
                text: Cow::Borrowed(t),
            })
            .collect();
        Self::Reasoning {
            kind: "reasoning",
            id,
            summary,
            encrypted_content,
        }
    }

    pub(crate) fn function_call(call_id: &'a str, name: &'a str, arguments: String) -> Self {
        Self::FunctionCall(ResponsesFunctionCallInputItem {
            kind: "function_call",
            call_id,
            name,
            arguments,
        })
    }

    pub(crate) fn function_call_output(
        call_id: &'a str,
        output: ResponsesFunctionCallOutput<'a>,
    ) -> Self {
        Self::FunctionCallOutput(ResponsesFunctionCallOutputInputItem {
            kind: "function_call_output",
            call_id,
            output,
        })
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct ResponsesMessageInputItem<'a> {
    pub(crate) role: &'static str,
    pub(crate) content: Vec<ResponsesInputContent<'a>>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ResponsesAssistantMessageInputItem<'a> {
    #[serde(rename = "type")]
    pub(crate) kind: &'static str,
    pub(crate) role: &'static str,
    pub(crate) content: Vec<ResponsesOutputMessageContent<'a>>,
}

#[derive(Debug, Default, Serialize)]
pub(crate) struct ResponsesInputImage<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) image_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) file_id: Option<&'a str>,
}

#[derive(Debug, Default, Serialize)]
pub(crate) struct ResponsesInputFile<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) file_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) file_url: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) filename: Option<Cow<'a, str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) file_data: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type")]
pub(crate) enum ResponsesInputContent<'a> {
    #[serde(rename = "input_text")]
    Text { text: Cow<'a, str> },
    #[serde(rename = "input_image")]
    Image(ResponsesInputImage<'a>),
    #[serde(rename = "input_file")]
    File(ResponsesInputFile<'a>),
}

impl<'a> ResponsesInputContent<'a> {
    pub(crate) fn input_text(text: &'a str) -> Self {
        Self::Text {
            text: Cow::Borrowed(text),
        }
    }

    pub(crate) fn owned_text(text: String) -> Self {
        Self::Text {
            text: Cow::Owned(text),
        }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct ResponsesOutputMessageContent<'a> {
    #[serde(rename = "type")]
    pub(crate) kind: &'static str,
    pub(crate) text: Cow<'a, str>,
    pub(crate) annotations: Vec<Value>,
}

impl<'a> ResponsesOutputMessageContent<'a> {
    fn output_text(text: Cow<'a, str>) -> Self {
        Self {
            kind: "output_text",
            text,
            annotations: Vec::new(),
        }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct ResponsesFunctionCallInputItem<'a> {
    #[serde(rename = "type")]
    pub(crate) kind: &'static str,
    pub(crate) call_id: &'a str,
    pub(crate) name: &'a str,
    pub(crate) arguments: String,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(crate) enum ResponsesFunctionCallOutput<'a> {
    Text(&'a str),
    Parts(Vec<ResponsesInputContent<'a>>),
}

#[derive(Debug, Serialize)]
pub(crate) struct ResponsesFunctionCallOutputInputItem<'a> {
    #[serde(rename = "type")]
    pub(crate) kind: &'static str,
    pub(crate) call_id: &'a str,
    pub(crate) output: ResponsesFunctionCallOutput<'a>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ResponsesTool<'a> {
    #[serde(rename = "type")]
    pub(crate) kind: &'static str,
    pub(crate) name: &'a str,
    pub(crate) description: &'a str,
    pub(crate) parameters: &'a Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) strict: Option<bool>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ResponsesText<'a> {
    pub(crate) format: ResponsesTextFormat<'a>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ResponsesTextFormat<'a> {
    JsonSchema {
        name: &'a str,
        strict: bool,
        schema: &'a Value,
    },
    JsonObject,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ResponsesResponse {
    pub(crate) status: Option<String>,
    pub(crate) usage: Option<ResponsesUsage>,
    pub(crate) incomplete_details: Option<ResponsesIncompleteDetails>,
    #[serde(default)]
    pub(crate) error: Option<ResponsesResponseError>,
}

/// Why a Responses generation ended before it completed; interpreted by the adapter.
#[derive(Debug, Deserialize)]
pub(crate) struct ResponsesIncompleteDetails {
    #[serde(default)]
    pub(crate) reason: Option<String>,
}

/// Error details from a failed Responses generation; interpreted by the adapter.
#[derive(Debug, Deserialize)]
pub(crate) struct ResponsesResponseError {
    #[serde(default)]
    pub(crate) code: Option<String>,
    #[serde(default)]
    pub(crate) message: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
pub(crate) struct ResponsesUsage {
    pub(crate) input_tokens: u64,
    #[serde(default)]
    pub(crate) input_tokens_details: Option<ResponsesInputTokensDetails>,
    pub(crate) output_tokens: u64,
    #[serde(default)]
    pub(crate) output_tokens_details: Option<ResponsesOutputTokensDetails>,
    #[serde(default)]
    pub(crate) total_tokens: Option<u64>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
pub(crate) struct ResponsesInputTokensDetails {
    #[serde(default)]
    pub(crate) cached_tokens: Option<u64>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
pub(crate) struct ResponsesOutputTokensDetails {
    #[serde(default)]
    pub(crate) reasoning_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
pub(crate) enum ResponsesStreamEvent {
    #[serde(rename = "response.created")]
    Created,
    #[serde(rename = "response.output_text.delta")]
    OutputTextDelta { delta: String },
    #[serde(rename = "response.reasoning_text.delta")]
    ReasoningTextDelta { delta: String },
    #[serde(rename = "response.reasoning_summary_text.delta")]
    ReasoningSummaryTextDelta { delta: String },
    #[serde(rename = "response.output_item.added")]
    OutputItemAdded {
        output_index: u64,
        item: ResponsesStreamOutputItem,
    },
    #[serde(rename = "response.function_call_arguments.delta")]
    FunctionCallArgumentsDelta { output_index: u64, delta: String },
    #[serde(rename = "response.function_call_arguments.done")]
    FunctionCallArgumentsDone {
        output_index: u64,
        arguments: String,
    },
    #[serde(rename = "response.output_item.done")]
    OutputItemDone {
        output_index: u64,
        item: ResponsesStreamOutputItem,
    },
    #[serde(rename = "response.completed")]
    Completed { response: ResponsesResponse },
    #[serde(rename = "response.incomplete")]
    Incomplete { response: ResponsesResponse },
    #[serde(rename = "response.failed")]
    Failed { response: ResponsesResponse },
    #[serde(rename = "error")]
    Error {
        code: Option<String>,
        message: Option<String>,
    },
    #[serde(other)]
    Other,
}

fn null_as_empty_vec<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Vec<T>, D::Error> {
    Ok(Option::<Vec<T>>::deserialize(d)?.unwrap_or_default())
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type")]
pub(crate) enum ResponsesReasoningSummaryItem<'a> {
    #[serde(rename = "summary_text")]
    SummaryText { text: Cow<'a, str> },
    #[serde(other, skip_serializing)]
    Other,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
pub(crate) enum ResponsesStreamOutputItem {
    #[serde(rename = "reasoning")]
    Reasoning {
        id: Option<String>,
        #[serde(default, deserialize_with = "null_as_empty_vec")]
        summary: Vec<ResponsesReasoningSummaryItem<'static>>,
        encrypted_content: Option<String>,
    },
    #[serde(rename = "function_call")]
    FunctionCall {
        call_id: Option<String>,
        name: Option<String>,
        arguments: Option<String>,
    },
    #[serde(rename = "image_generation_call")]
    ImageGenerationCall {
        result: Option<String>,
        output_format: Option<String>,
    },
    #[serde(other)]
    Other,
}
