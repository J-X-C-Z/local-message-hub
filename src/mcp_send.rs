//! MCP-facing send preparation only. No MCP tool can approve or deliver.
use crate::{
    events::EventStore,
    plugins::{AccountScope, Permission, Plugin},
    send_requests::{self, ConversationType, Error as SendError, Prepare},
};
use serde_json::{Map, Value, json};

pub(crate) const SEND: &str = "send_wechat_message";
pub(crate) const STATUS: &str = "get_wechat_send_status";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tool {
    Send,
    Status,
}

pub(crate) const TOOLS: &[Tool] = &[Tool::Send, Tool::Status];

impl Tool {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Send => SEND,
            Self::Status => STATUS,
        }
    }

    fn permission(self) -> Permission {
        match self {
            Self::Send => Permission::SendPrepare,
            Self::Status => Permission::SendRead,
        }
    }

    pub(crate) fn permitted(self, plugin: &Plugin) -> bool {
        plugin.permissions.contains(&self.permission())
    }

    pub(crate) fn definition(
        self,
        annotated: bool,
        scope: Option<&AccountScope>,
    ) -> Value {
        let mut properties = Map::new();
        let mut required = Vec::new();
        match self {
            Self::Send => {
                let account_schema = if let Some(scope) = scope {
                    json!({"type":"string","const":scope.account_id})
                } else {
                    json!({"type":"string","minLength":1,"maxLength":64,
                           "pattern":"^[A-Za-z0-9_-]{1,64}$"})
                };
                properties.insert("account_id".into(), account_schema);
                if scope.is_none() {
                    required.push("account_id".into());
                }
                properties.insert(
                    "conversation_type".into(),
                    json!({"type":"string","enum":["private","group"]}),
                );
                properties.insert(
                    "conversation_id".into(),
                    json!({"type":"string","minLength":1,"maxLength":73,
                           "pattern":"^[A-Za-z0-9_-]{1,64}(@chatroom)?$"}),
                );
                properties.insert(
                    "text".into(),
                    json!({"type":"string","minLength":1,"maxLength":4000}),
                );
                properties.insert(
                    "request_id".into(),
                    json!({"type":"string","minLength":8,"maxLength":80,
                           "pattern":"^[A-Za-z0-9_-]{8,80}$"}),
                );
                required.extend(
                    ["conversation_type", "conversation_id", "text", "request_id"]
                        .map(str::to_owned),
                );
            }
            Self::Status => {
                properties.insert(
                    "request_id".into(),
                    json!({"type":"string","minLength":8,"maxLength":80,
                           "pattern":"^[A-Za-z0-9_-]{8,80}$"}),
                );
                required.push("request_id".into());
            }
        }
        let description = match self {
            Self::Send => {
                "Prepare an auditable personal-WeChat text-send request for explicit local human review. Creates a pending request only; MCP cannot approve or deliver it."
            }
            Self::Status => {
                "Read the local state and append-only audit trail of a previously prepared WeChat send request. Never approves or delivers."
            }
        };
        let mut tool = json!({
            "name": self.name(),
            "description": description,
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": required,
                "properties": properties
            }
        });
        if annotated {
            tool["annotations"] = match self {
                Self::Send => json!({
                    "readOnlyHint": false,
                    "destructiveHint": false,
                    "idempotentHint": true,
                    "openWorldHint": false
                }),
                Self::Status => json!({
                    "readOnlyHint": true,
                    "destructiveHint": false,
                    "idempotentHint": true,
                    "openWorldHint": false
                }),
            };
        }
        tool
    }
}

fn valid_account(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn valid_conversation(value: &str) -> bool {
    let base = value.strip_suffix("@chatroom").unwrap_or(value);
    (1..=64).contains(&base.len())
        && base
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn valid_request_id(value: &str) -> bool {
    (8..=80).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn valid_body(value: &str) -> bool {
    !value.trim().is_empty()
        && value.chars().count() <= 4000
        && value.len() <= 16 * 1024
        && !value
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
}

fn error_message(error: SendError) -> &'static str {
    match error {
        SendError::Input => "Invalid send request arguments.",
        SendError::Conflict => "Request id is already bound to a different message.",
        SendError::Missing => "Send request not found.",
        SendError::Stale => "Send request is no longer current.",
        SendError::Quota => "Local pending send request quota reached.",
        SendError::Disabled | SendError::Storage => "Send request store unavailable.",
    }
}

pub(crate) fn call(
    tool: Tool,
    args: &Map<String, Value>,
    store: &EventStore,
    plugin: &Plugin,
    scope: Option<&AccountScope>,
) -> Result<Value, &'static str> {
    match tool {
        Tool::Send => {
            if args
                .keys()
                .any(|key| !matches!(key.as_str(), "account_id" | "conversation_type" | "conversation_id" | "text" | "request_id"))
            {
                return Err("Unknown tool argument.");
            }
            let account = match (scope, args.get("account_id")) {
                (Some(scope), Some(value)) if value.as_str() == Some(scope.account_id.as_str()) => {
                    scope.account_id.clone()
                }
                (Some(scope), None) => scope.account_id.clone(),
                (None, Some(value)) => value
                    .as_str()
                    .filter(|value| valid_account(value))
                    .ok_or("Invalid tool argument type, length or range.")?
                    .to_owned(),
                _ => return Err("Invalid or ungranted account scope."),
            };
            let conversation_type = match args.get("conversation_type").and_then(Value::as_str) {
                Some("private") => ConversationType::Private,
                Some("group") => ConversationType::Group,
                _ => return Err("Invalid tool argument type, length or range."),
            };
            let conversation_id = args
                .get("conversation_id")
                .and_then(Value::as_str)
                .filter(|value| valid_conversation(value))
                .ok_or("Invalid tool argument type, length or range.")?;
            let text = args
                .get("text")
                .and_then(Value::as_str)
                .filter(|value| valid_body(value))
                .ok_or("Invalid tool argument type, length or range.")?;
            let request_id = args
                .get("request_id")
                .and_then(Value::as_str)
                .filter(|value| valid_request_id(value))
                .ok_or("Invalid tool argument type, length or range.")?;
            let status = send_requests::prepare(
                store,
                &plugin.id,
                scope,
                Prepare {
                    platform: "wechat".into(),
                    account_id: account,
                    conversation_type,
                    conversation_id: conversation_id.to_owned(),
                    text: text.to_owned(),
                    request_id: request_id.to_owned(),
                },
            )
            .map_err(error_message)?;
            serde_json::to_value(status).map_err(|_| "Local query failed.")
        }
        Tool::Status => {
            if args.keys().any(|key| key != "request_id") {
                return Err("Unknown tool argument.");
            }
            let request_id = args
                .get("request_id")
                .and_then(Value::as_str)
                .filter(|value| valid_request_id(value))
                .ok_or("Invalid tool argument type, length or range.")?;
            let status = send_requests::status(store, &plugin.id, scope, request_id)
                .map_err(error_message)?;
            serde_json::to_value(status).map_err(|_| "Local query failed.")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::{Permission, PluginKind};
    fn plugin(permissions: &[Permission]) -> Plugin {
        Plugin {
            id: "local.http-bridge".into(),
            kind: PluginKind::Tool,
            permissions: permissions.iter().copied().collect(),
            account_scope: None,
            campus_profile: None,
        }
    }

    #[test]
    fn prepare_and_status_permissions_are_distinct_and_never_deliver() {
        let dir = tempfile::tempdir().unwrap();
        let archive = EventStore::init(dir.path()).unwrap();
        assert!(Tool::Send.permitted(&plugin(&[Permission::SendPrepare])));
        assert!(!Tool::Send.permitted(&plugin(&[Permission::SendRead])));
        assert!(Tool::Status.permitted(&plugin(&[Permission::SendRead])));
        let p = plugin(&[Permission::SendPrepare, Permission::SendRead]);
        let mut args = Map::new();
        args.insert("account_id".into(), json!("wxid_fixture"));
        args.insert("conversation_type".into(), json!("private"));
        args.insert("conversation_id".into(), json!("wxid_peer"));
        args.insert("text".into(), json!("hello"));
        args.insert("request_id".into(), json!("request_0001"));
        let prepared = call(Tool::Send, &args, &archive, &p, None).unwrap();
        assert_eq!(prepared["state"], "pending");
        assert_eq!(prepared["confirmation_required"], true);
        assert_eq!(prepared["delivery_performed"], false);
        assert!(prepared.get("body").is_none());
        let mut status_args = Map::new();
        status_args.insert("request_id".into(), json!("request_0001"));
        let status = call(Tool::Status, &status_args, &archive, &p, None).unwrap();
        assert_eq!(status["state"], "pending");
        assert_eq!(status["audit"][0]["action"], "prepared");
        status_args.insert("unknown".into(), json!(true));
        assert!(call(Tool::Status, &status_args, &archive, &p, None).is_err());
    }

    #[test]
    fn scoped_prepare_rejects_cross_account_account_id() {
        let dir = tempfile::tempdir().unwrap();
        let archive = EventStore::init(dir.path()).unwrap();
        let p = plugin(&[Permission::SendPrepare]);
        let scope = AccountScope {
            platform: "wechat".into(),
            account_id: "wxid_fixture".into(),
        };
        let mut args = Map::new();
        args.insert("account_id".into(), json!("wxid_other"));
        args.insert("conversation_type".into(), json!("private"));
        args.insert("conversation_id".into(), json!("wxid_peer"));
        args.insert("text".into(), json!("hello"));
        args.insert("request_id".into(), json!("request_0001"));
        assert!(call(Tool::Send, &args, &archive, &p, Some(&scope)).is_err());
    }
}
