#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Question {
    Release {
        tag: String,
        host: String,
        remember: bool,
    },
    Act {
        tool: String,
        arguments: Vec<String>,
        sources: Vec<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Grant {
    tag: String,
    host: String,
}

impl Question {
    pub(super) fn json(&self) -> serde_json::Value {
        match self {
            Self::Release {
                tag,
                host,
                remember,
            } => serde_json::json!({
                "kind": "release",
                "tag": tag,
                "host": host,
                "remember": remember,
            }),
            Self::Act {
                tool,
                arguments,
                sources,
            } => serde_json::json!({
                "kind": "act",
                "tool": tool,
                "arguments": arguments,
                "sources": sources,
            }),
        }
    }

    pub(super) fn grant(&self) -> Option<Grant> {
        match self {
            Self::Release {
                tag,
                host,
                remember: true,
            } => Some(Grant {
                tag: tag.clone(),
                host: host.clone(),
            }),
            _ => None,
        }
    }
}

impl Grant {
    pub(super) fn json(&self) -> serde_json::Value {
        serde_json::json!({"tag": self.tag, "host": self.host})
    }
}
