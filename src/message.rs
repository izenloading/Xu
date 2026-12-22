//! Provider-neutral transcript. Each adapter translates it at the HTTP boundary.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Text {
        text: String,
    },
    Thinking {
        text: String,
        /// The provider's own block, replayed unchanged to the same model only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        opaque: Option<Value>,
    },
    Image {
        mime: String,
        data: String,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
        /// Set when the model sent arguments that are not a JSON object.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        invalid: Option<String>,
    },
}

impl Block {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Usage {
    /// Input tokens that were neither read from nor written to a cache.
    pub input: u64,
    pub output: u64,
    #[serde(default)]
    pub cache_read: u64,
    #[serde(default)]
    pub cache_write: u64,
}

impl Usage {
    pub fn context(&self) -> u64 {
        self.input + self.output + self.cache_read + self.cache_write
    }

    pub fn add(&mut self, other: &Self) {
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    End,
    Tools,
    Length,
    Refusal,
    Aborted,
    Error,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Assistant {
    pub content: Vec<Block>,
    /// Retain the wire protocol and native effort for safe continuation after /model or /thinking.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<super::config::Api>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_thinking_level: Option<String>,
    /// Signed parts, including tool calls. Only the originating model may receive them back.
    #[serde(
        default,
        deserialize_with = "signature_map",
        skip_serializing_if = "std::collections::BTreeMap::is_empty"
    )]
    pub signatures: std::collections::BTreeMap<usize, String>,
    /// `provider/model`, so that opaque reasoning never reaches a different model.
    pub model: String,
    #[serde(default)]
    pub usage: Usage,
    pub stop: StopReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Digest of the system prompt, tools and compaction this reply was produced under.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub prefix: String,
    /// Dollars, at the prices known when the reply arrived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
}

// Internally tagged session entries are buffered by serde. At that point JSON
// object keys are strings and no longer benefit from serde_json's integer coercion.
fn signature_map<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<std::collections::BTreeMap<usize, String>, D::Error> {
    std::collections::BTreeMap::<String, String>::deserialize(deserializer)?
        .into_iter()
        .map(|(key, value)| {
            let index = key.parse().map_err(serde::de::Error::custom)?;
            Ok((index, value))
        })
        .collect()
}

impl Assistant {
    pub fn text(&self) -> String {
        text_of(&self.content)
    }

    pub fn calls(&self) -> impl Iterator<Item = (&str, &str, &Value, Option<&str>)> {
        self.content.iter().filter_map(|block| match block {
            Block::ToolCall { id, name, arguments, invalid } => {
                Some((id.as_str(), name.as_str(), arguments, invalid.as_deref()))
            },
            _ => None,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum Message {
    User {
        content: Vec<Block>,
    },
    Assistant(Assistant),
    ToolResult {
        id: String,
        name: String,
        content: Vec<Block>,
        #[serde(default)]
        error: bool,
        /// Shown to the user, never sent to the model.
        #[serde(default, skip_serializing_if = "Value::is_null")]
        details: Value,
    },
}

impl Message {
    pub fn user(text: impl Into<String>) -> Self {
        Self::User { content: vec![Block::text(text)] }
    }

    pub fn content(&self) -> &[Block] {
        match self {
            Self::User { content } | Self::ToolResult { content, .. } => content,
            Self::Assistant(reply) => &reply.content,
        }
    }
}

pub fn text_of(content: &[Block]) -> String {
    let mut out = String::new();
    for block in content {
        if let Block::Text { text } = block {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(text);
        }
    }
    out
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum Fault {
    #[error("cancelled")]
    Aborted,
    #[error("{0}")]
    Failed(String),
    /// The conversation no longer fits the model. Compacting may help.
    #[error("context window exceeded: {0}")]
    Overflow(String),
    #[error("{message}")]
    Transient { message: String, after: Option<std::time::Duration> },
}

impl Fault {
    pub fn failed(message: impl Into<String>) -> Self {
        Self::Failed(message.into())
    }
}

pub type Outcome<T> = Result<T, Fault>;
