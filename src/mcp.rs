use crate::{
    events::EventStore,
    media,
    message_index::{self, Embeddings, Scope},
    mcp_compat, mcp_incoming, mcp_metadata, mcp_moments, mcp_scoped, mcp_send,
    mcp_sync::{self, LiveSyncConfig},
    plugins::{AccountScope, Permission, Plugin, PluginKind},
    snapshot::Snapshot,
    store::{ContextQuery, Query, RankedSearch, Store, StoreError},
};
use serde_json::{Map, Value, json};
use std::io::{self, BufRead, Write};

const MAX_INPUT_BYTES: usize = 64 * 1024;
const MAX_RESULT_BYTES: usize = 512 * 1024; // before duplicating into text and structuredContent
const MAX_LINE_BYTES: usize = 2 * 1024 * 1024;
const DEFAULT_PROTOCOL: &str = "2025-11-25";
const PROTOCOLS: &[&str] = &[DEFAULT_PROTOCOL, "2025-06-18", "2025-03-26", "2024-11-05"];
const PLATFORMS: &[&str] = &["wechat", "wecom", "qq", "telegram", "email"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tool {
    Conversations,
    Messages,
    RecentMessages,
    Search,
    Index,
    MessageContext,
    Contacts,
}

#[derive(Clone, Copy)]
enum Rule {
    Platform { exact: bool },
    Text { min: usize, max: usize },
    Number { min: i64, max: i64 },
    StringList { max_items: usize, min: usize, max: usize },
    Choice(&'static [&'static str]),
}

#[derive(Clone, Copy)]
struct Field {
    name: &'static str,
    required: bool,
    rule: Rule,
}

const PLATFORM: Field = Field {
    name: "platform",
    required: false,
    rule: Rule::Platform { exact: false },
};
const LIMIT: Field = Field {
    name: "limit",
    required: false,
    rule: Rule::Number { min: 1, max: 100 },
};
const BATCH_LIMIT: Field = Field {
    name: "limit",
    required: false,
    rule: Rule::Number { min: 1, max: 200 },
};
const OFFSET: Field = Field {
    name: "offset",
    required: false,
    rule: Rule::Number {
        min: 0,
        max: 100_000,
    },
};

const fn field(name: &'static str, required: bool, min: usize, max: usize) -> Field {
    Field {
        name,
        required,
        rule: Rule::Text { min, max },
    }
}

const BROWSE_FIELDS: &[Field] = &[
    PLATFORM,
    field("account_id", false, 1, 256),
    field("query", false, 0, 1000),
    field("start", false, 0, 128),
    field("end", false, 0, 128),
    BATCH_LIMIT,
    OFFSET,
];
const CONTACT_FIELDS: &[Field] = &[
    PLATFORM,
    field("query", false, 0, 1000),
    LIMIT,
    OFFSET,
    field("account_id", false, 0, 256),
];
const MESSAGE_FIELDS: &[Field] = &[
    Field {
        required: true,
        rule: Rule::Platform { exact: true },
        ..PLATFORM
    },
    field("account_id", true, 1, 256),
    field("conversation_id", true, 1, 1024),
    field("query", false, 0, 2000),
    field("type", false, 0, 128),
    field("start", false, 0, 128),
    field("end", false, 0, 128),
    field("cursor", false, 0, 128),
    LIMIT,
    OFFSET,
];
const SEARCH_FIELDS: &[Field] = &[
    PLATFORM,
    field("account_id", false, 1, 256),
    field("conversation_id", false, 1, 1024),
    field("query", true, 1, 2000),
    field("type", false, 0, 128),
    field("start", false, 0, 128),
    field("end", false, 0, 128),
    field("cursor", false, 0, 128),
    LIMIT,
    OFFSET,
    Field {
        name: "mode",
        required: false,
        rule: Rule::Choice(&["keyword", "semantic", "hybrid"]),
    },
];
const INDEX_FIELDS: &[Field] = &[
    PLATFORM,
    field("account_id", false, 1, 256),
    Field {
        name: "limit",
        required: false,
        rule: Rule::Number { min: 1, max: message_index::MAX_BATCH as i64 },
    },
];
const RECENT_MESSAGE_FIELDS: &[Field] = &[
    PLATFORM,
    field("account_id", false, 1, 256),
    field("conversation_id", false, 1, 1024),
    Field {
        name: "conversation_ids",
        required: false,
        rule: Rule::StringList {
            max_items: 100,
            min: 1,
            max: 1024,
        },
    },
    field("query", false, 0, 2000),
    field("type", false, 0, 128),
    field("start", false, 0, 128),
    field("end", false, 0, 128),
    field("cursor", false, 0, 128),
    BATCH_LIMIT,
    OFFSET,
];
const CONTEXT_FIELDS: &[Field] = &[
    Field {
        required: true,
        rule: Rule::Platform { exact: true },
        ..PLATFORM
    },
    field("account_id", true, 1, 256),
    field("conversation_id", true, 1, 1024),
    field("message_id", true, 1, 1024),
    Field {
        name: "before",
        required: false,
        rule: Rule::Number { min: 0, max: 50 },
    },
    Field {
        name: "after",
        required: false,
        rule: Rule::Number { min: 0, max: 50 },
    },
];
const TOOLS: &[Tool] = &[
    Tool::Conversations,
    Tool::Messages,
    Tool::RecentMessages,
    Tool::Search,
    Tool::Index,
    Tool::MessageContext,
    Tool::Contacts,
];

impl Tool {
    fn fields(self) -> &'static [Field] {
        match self {
            Self::Conversations => BROWSE_FIELDS,
            Self::Messages => MESSAGE_FIELDS,
            Self::RecentMessages => RECENT_MESSAGE_FIELDS,
            Self::Search => SEARCH_FIELDS,
            Self::Index => INDEX_FIELDS,
            Self::MessageContext => CONTEXT_FIELDS,
            Self::Contacts => CONTACT_FIELDS,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Conversations => "list_conversations",
            Self::Messages => "list_messages",
            Self::RecentMessages => "list_recent_messages",
            Self::Search => "search_messages",
            Self::Index => "index_messages",
            Self::MessageContext => "get_message_context",
            Self::Contacts => "list_contacts",
        }
    }

    fn permission(self) -> Permission {
        match self {
            Self::Conversations => Permission::Conversations,
            Self::Messages | Self::RecentMessages | Self::Search | Self::MessageContext => {
                Permission::Messages
            }
            Self::Contacts => Permission::Contacts,
            Self::Index => Permission::McpSync,
        }
    }

    fn permitted(self, plugin: &Plugin, live: bool) -> bool {
        plugin.permissions.contains(&self.permission()) && (self != Self::Index
            || (live && plugin.permissions.contains(&Permission::Messages)))
    }

    fn description(self) -> &'static str {
        match self {
            Self::Conversations => "List indexed conversations in the archive.",
            Self::Messages => {
                "List messages from an exact indexed platform, account and conversation."
            }
            Self::RecentMessages => {
                "Batch-scan recent messages across all or selected conversations with optional time window and cursor pagination."
            }
            Self::Search => {
                "Search message text in keyword (default), semantic, or hybrid mode. Ranked modes use offset pagination and a local model when available. Optional account and conversation filters require an exact platform."
            }
            Self::Index => "Build or resume a bounded batch of local message embeddings and report pending work.",
            Self::MessageContext => {
                "Get surrounding messages before and after an exact indexed message in a conversation."
            }
            Self::Contacts => "List indexed contacts and groups in the archive.",
        }
    }

    fn definition(self, annotated: bool, scope: Option<&AccountScope>) -> Value {
        let mut properties = Map::new();
        let mut required = Vec::new();
        for field in self.fields() {
            if field.required && !(scope.is_some() && matches!(field.name,"platform"|"account_id")) {
                required.push(field.name);
            }
            let schema = match field.rule {
                Rule::Text { min, max } => {
                    json!({ "type":"string", "minLength":min, "maxLength":max, "description":format!("Maximum {max} UTF-8 bytes.") })
                }
                Rule::Number { min, max } => json!({"type":"integer","minimum":min,"maximum":max}),
                Rule::Platform { exact } => {
                    let mut platforms = PLATFORMS.to_vec();
                    if !exact {
                        platforms.insert(0, "all");
                    }
                    json!({"type":"string","enum":platforms})
                }
                Rule::StringList { max_items, min, max } => {
                    json!({
                        "type": "array",
                        "maxItems": max_items,
                        "items": { "type": "string", "minLength": min, "maxLength": max }
                    })
                }
                Rule::Choice(choices) => json!({"type":"string","enum":choices}),
            };
            let schema = match (scope,field.name) {
                (Some(scope),"platform") => json!({"type":"string","enum":[scope.platform]}),
                (Some(scope),"account_id") => json!({"type":"string","enum":[scope.account_id]}),
                (Some(_),"cursor") => json!({"type":"string","maxLength":2048}),
                _ => schema,
            };
            properties.insert(field.name.to_owned(), schema);
        }
        let description = match (scope,self) {
            (Some(_),Self::Search) => "Search messages in the granted account in keyword (default), semantic, or hybrid mode. Ranked modes use offset pagination.",
            _ => self.description(),
        };
        let mut definition = json!({
            "name":self.name(), "description":description,
            "inputSchema":{"type":"object","additionalProperties":false,"required":required,"properties":properties}
        });
        if annotated {
            let reads = self != Self::Index;
            definition["annotations"] = json!({"readOnlyHint":reads,"destructiveHint":false,"idempotentHint":reads,"openWorldHint":false});
        }
        definition
    }

    fn validate_args(self, args: &Map<String, Value>, scoped: bool) -> Result<(), &'static str> {
        let fields = self.fields();
        if args
            .keys()
            .any(|name| !fields.iter().any(|f| f.name == name))
        {
            return Err("Unknown tool argument.");
        }
        for field in fields {
            match args.get(field.name) {
                None if field.required => return Err("A required tool argument is missing."),
                None => continue,
                Some(value) => {
                    let valid = match field.rule {
                        Rule::Text { min, max } => value.as_str().is_some_and(|v| {
                            let max = if scoped && field.name == "cursor" { 2048 } else { max };
                            v.len() <= max && v.len() >= min && (min == 0 || !v.trim().is_empty())
                        }),
                        Rule::Number { min, max } => {
                            value.as_i64().is_some_and(|v| (min..=max).contains(&v))
                        }
                        Rule::Platform { exact } => value
                            .as_str()
                            .is_some_and(|v| PLATFORMS.contains(&v) || (!exact && v == "all")),
                        Rule::StringList { max_items, min, max } => value.as_array().is_some_and(|items| {
                            items.len() <= max_items
                                && items.iter().all(|item| {
                                    item.as_str().is_some_and(|v| {
                                        v.len() <= max && v.len() >= min && (min == 0 || !v.trim().is_empty())
                                    })
                                })
                        }),
                        Rule::Choice(choices) => value.as_str().is_some_and(|value| choices.contains(&value)),
                    };
                    if !valid {
                        return Err("Invalid tool argument type, length or range.");
                    }
                }
            }
        }
        if matches!(self, Self::Search | Self::Conversations | Self::RecentMessages | Self::Index) {
            let exact_platform = args
                .get("platform")
                .and_then(Value::as_str)
                .is_some_and(|platform| PLATFORMS.contains(&platform));
            if args.contains_key("account_id") && !exact_platform
                || (matches!(self, Self::Search | Self::RecentMessages)
                    && (args.contains_key("conversation_id") || args.contains_key("conversation_ids"))
                    && !args.contains_key("account_id"))
            {
                return Err("Search filters require an exact platform and account scope.");
            }
        }
        Ok(())
    }

    fn query(self, mut args: Map<String, Value>, scoped: bool) -> Result<Query, &'static str> {
        self.validate_args(&args, scoped)?;
        if let Some(term) = args.remove("query") {
            args.insert("q".to_owned(), term);
        }
        args.remove("mode");
        args.entry("limit").or_insert(json!(50));
        serde_json::from_value(Value::Object(args)).map_err(|_| "Invalid tool arguments.")
    }

    fn context_query(self, args: Map<String, Value>, scoped: bool) -> Result<ContextQuery, &'static str> {
        self.validate_args(&args, scoped)?;
        serde_json::from_value(Value::Object(args)).map_err(|_| "Invalid tool arguments.")
    }

    fn call(self, store: &Store, query: &Query) -> Result<Value, StoreError> {
        match self {
            Self::Conversations => store.conversations(query),
            Self::Messages => store.messages(query),
            Self::RecentMessages | Self::Search => store.search(query),
            Self::Contacts => store.contacts(query),
            Self::MessageContext | Self::Index => Err(StoreError::BadQuery("invalid tool dispatch")),
        }
    }
}

pub(crate) fn bounded_content(value: &mut Value) {
    match value {
        Value::String(text) => {
            if text
                .get(..5)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"))
            {
                *text = "[inline media omitted]".into();
            } else if let Some((index, _)) = text.char_indices().nth(6000) {
                text.truncate(index);
                text.push_str("…[truncated]");
            }
        }
        Value::Array(items) => {
            items.truncate(100);
            items.iter_mut().for_each(bounded_content);
        }
        Value::Object(object) => {
            let overflow: Vec<_> = object.keys().skip(100).cloned().collect();
            for key in overflow {
                object.remove(&key);
            }
            for (key, item) in object.iter_mut() {
                let normalized = key.to_ascii_lowercase();
                if ["base64", "_bytes", "binary"]
                    .iter()
                    .any(|marker| normalized.contains(marker))
                    || [
                        "image_data",
                        "audio_data",
                        "video_data",
                        "attachment_data",
                        "thumbnail_data",
                    ]
                    .contains(&normalized.as_str())
                {
                    *item = json!("[binary data omitted]");
                } else {
                    bounded_content(item);
                }
            }
        }
        _ => {}
    }
}

fn error(id: Value, code: i64, message: &'static str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn result(id: Value, value: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":value})
}

fn tool_error(id: Value, message: &'static str) -> Value {
    result(
        id,
        json!({"content":[{"type":"text","text":message}],"isError":true}),
    )
}

enum Frame {
    Line,
    Eof,
    Partial,
    Oversized,
}

/// Process one newline-delimited JSON-RPC frame without draining oversized input.
fn read_frame(reader: &mut impl BufRead, line: &mut Vec<u8>) -> io::Result<Frame> {
    line.clear();
    loop {
        let bytes = reader.fill_buf()?;
        if bytes.is_empty() {
            return Ok(if line.is_empty() {
                Frame::Eof
            } else {
                Frame::Partial
            });
        }
        let remaining = MAX_INPUT_BYTES - line.len();
        let newline = bytes
            .iter()
            .take(remaining + 1)
            .position(|&byte| byte == b'\n');
        let count = newline.unwrap_or(bytes.len());
        if count > remaining {
            return Ok(Frame::Oversized);
        }
        line.extend_from_slice(&bytes[..count]);
        reader.consume(count + usize::from(newline.is_some()));
        if newline.is_some() {
            return Ok(Frame::Line);
        }
    }
}

fn emit(output: &mut impl Write, value: &Value) -> io::Result<()> {
    // A successful result is bounded already, but JSON escaping of the text duplicate
    // can still expand it. Never send a partial oversize frame or include sensitive details.
    let mut line = serde_json::to_vec(value)?;
    if line.len() > MAX_LINE_BYTES {
        line = serde_json::to_vec(&tool_error(
            value["id"].clone(),
            "Result exceeds the response budget; use a smaller page.",
        ))?;
    }
    output.write_all(&line)?;
    output.write_all(b"\n")?;
    output.flush()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Session {
    New,
    Initializing,
    Ready,
    Shutdown,
}

fn valid_id(id: &Value) -> bool {
    id.as_str().is_some_and(|id| id.len() <= 128) || id.as_i64().is_some() || id.as_u64().is_some()
}

enum Archive {
    Snapshot(Snapshot, Store),
    Live(EventStore),
    /// Read tools and active sync over the live archive, so results are never older than the last sync.
    LiveRead(EventStore, Store, LiveSyncConfig, Embeddings),
}

/// Run detached snapshot MCP on pipes. CLI authenticates the supplied plugin.
pub fn serve(input: impl BufRead, output: impl Write, snapshot: Snapshot, store: Store, plugin: Plugin) -> io::Result<()> {
    serve_archive(input,output,Archive::Snapshot(snapshot,store),plugin)
}

/// Run only read-only incoming live MCP on pipes. No HTTP host is started.
pub fn serve_incoming(input: impl BufRead, output: impl Write, events: EventStore, plugin: Plugin) -> io::Result<()> {
    if !plugin.permissions.contains(&Permission::McpIncoming) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied,"MCP incoming grant required"));
    }
    serve_live(input,output,events,plugin)
}

/// Run an explicitly scoped native-live stdio grant without enabling HTTP.
pub fn serve_live(input: impl BufRead, output: impl Write, events: EventStore, plugin: Plugin) -> io::Result<()> {
    serve_archive(input,output,Archive::Live(events),plugin)
}

/// Run message tools against a native-live archive on pipes.
pub fn serve_live_read(input: impl BufRead, output: impl Write, events: EventStore, store: Store, plugin: Plugin) -> io::Result<()> {
    serve_live_read_with_sync(input, output, events, store, plugin, LiveSyncConfig::default())
}

/// Run message tools and optional active local source sync against a native-live archive on pipes.
pub fn serve_live_read_with_sync(
    input: impl BufRead,
    output: impl Write,
    events: EventStore,
    store: Store,
    plugin: Plugin,
    sync_config: LiveSyncConfig,
) -> io::Result<()> {
    let embeddings = Embeddings::load(sync_config.embedding_model.as_deref());
    serve_archive(input, output, Archive::LiveRead(events, store, sync_config, embeddings), plugin)
}

fn serve_archive(
    mut input: impl BufRead, mut output: impl Write, archive: Archive, plugin: Plugin,
) -> io::Result<()> {
    let scope = match plugin.kind {
        PluginKind::ScopedTool => plugin.account_scope.as_ref(),
        _ => None,
    };
    let incoming_exclusive = plugin.kind == PluginKind::ScopedTool
        && plugin.permissions.len() == 1
        && plugin.permissions.contains(&Permission::McpIncoming);
    let note_exclusive = plugin.kind == PluginKind::ScopedTool
        && plugin.permissions.len() == 1
        && plugin.permissions.contains(&Permission::McpConversationNote);
    let live_tool = incoming_exclusive || note_exclusive;
    let incoming_enabled = plugin.permissions.contains(&Permission::McpIncoming)
        && plugin.permissions.contains(&Permission::Messages)
        && !incoming_exclusive;
    let available = match &archive {
        Archive::Live(_) => scope.is_some() && live_tool && plugin.permissions.len() == 1,
        Archive::Snapshot(..) | Archive::LiveRead(..) => !live_tool && (plugin.kind == PluginKind::Tool || scope.is_some()),
    };
    // Resources, prompts and the source-status tool are projections available on both Snapshot and LiveRead.
    let supports_scoped_projection = matches!(archive, Archive::Snapshot(..) | Archive::LiveRead(..));
    let is_live_read = matches!(archive, Archive::LiveRead(..));
    if !available {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied,"MCP grant does not authorize this archive mode"));
    }
    let mut session = Session::New;
    let mut structured = true;
    let mut line = Vec::with_capacity(4096);
    loop {
        match read_frame(&mut input, &mut line)? {
            Frame::Eof => return Ok(()),
            Frame::Partial | Frame::Oversized => {
                emit(
                    &mut output,
                    &error(Value::Null, -32700, "Invalid or oversized JSON-RPC frame."),
                )?;
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid MCP input frame",
                ));
            }
            Frame::Line => {}
        }
        let mut message = match serde_json::from_slice::<Value>(&line) {
            Ok(Value::Object(message)) => message,
            Ok(_) => {
                emit(&mut output, &error(Value::Null, -32600, "Invalid request."))?;
                continue;
            }
            Err(_) => {
                emit(&mut output, &error(Value::Null, -32700, "Parse error."))?;
                continue;
            }
        };
        let id = message.remove("id");
        let method = message.get("method").and_then(Value::as_str);
        if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
            || method.is_none_or(str::is_empty)
            || id.as_ref().is_some_and(|value| !valid_id(value))
        {
            emit(&mut output, &error(Value::Null, -32600, "Invalid request."))?;
            continue;
        }
        let method = method.expect("method validated");
        let params = message.get("params");
        let Some(id) = id else {
            if method == "exit" && params.is_none_or(Value::is_object) {
                return Ok(());
            }
            if session == Session::Initializing
                && method == "notifications/initialized"
                && params.is_none_or(Value::is_object)
            {
                session = Session::Ready;
            }
            continue;
        };
        let response = match method {
            "initialize" if session == Session::New => {
                if let Some(requested) = params
                    .and_then(Value::as_object)
                    .and_then(|p| p.get("protocolVersion"))
                    .and_then(Value::as_str)
                {
                    let protocol = if PROTOCOLS.contains(&requested) {
                        requested
                    } else {
                        DEFAULT_PROTOCOL
                    };
                    session = Session::Initializing;
                    structured = matches!(protocol, DEFAULT_PROTOCOL | "2025-06-18");
                    let mut capabilities = json!({"tools":{"listChanged":false}});
                    if scope.is_some() && !live_tool && supports_scoped_projection {
                        capabilities["resources"] = json!({"listChanged":false,"subscribe":false});
                        if plugin.permissions.contains(&Permission::McpPrompts) {
                            capabilities["prompts"] = json!({"listChanged":false});
                        }
                    }
                    result(id,json!({"protocolVersion":protocol,"capabilities":capabilities,
                        "serverInfo":{"name":"local-message-hub-rs","version":env!("CARGO_PKG_VERSION")}}))
                } else {
                    error(id, -32602, "initialize requires a protocolVersion string.")
                }
            }
            "ping" if params.is_none_or(Value::is_object) => result(id, json!({})),
            "shutdown" if session == Session::Ready && params.is_none_or(Value::is_object) => {
                session = Session::Shutdown;
                result(id, Value::Null)
            }
            "exit" if params.is_none_or(Value::is_object) => {
                emit(&mut output, &result(id, Value::Null))?;
                return Ok(());
            }
            _ if session != Session::Ready => error(id, -32002, "MCP session is not ready."),
            "tools/list"
                if params.is_none_or(|value| {
                    value.as_object().is_some_and(|params| {
                        params.keys().all(|key| key == "_meta")
                            && params.get("_meta").is_none_or(Value::is_object)
                    })
                }) =>
            {
                if incoming_exclusive {
                    emit(&mut output,&result(id,json!({"tools":[mcp_incoming::definition(scope.unwrap(),structured)]})))?;
                    continue;
                }
                if note_exclusive {
                    emit(&mut output,&result(id,json!({"tools":[mcp_metadata::definition(scope.unwrap(),structured)]})))?;
                    continue;
                }
                let mut tools: Vec<_> = TOOLS
                    .iter()
                    .copied()
                    .filter(|tool| tool.permitted(&plugin, is_live_read))
                    .map(|tool| tool.definition(structured,scope))
                    .collect();
                if let Some(scope) = scope.filter(|_| supports_scoped_projection && plugin.permissions.contains(&Permission::McpSources)) {
                    tools.push(mcp_scoped::status_tool(scope,structured));
                }
                if is_live_read && plugin.permissions.contains(&Permission::McpSync) {
                    tools.push(mcp_sync::definition(structured, scope));
                }
                if incoming_enabled && matches!(archive, Archive::Live(_) | Archive::LiveRead(..)) {
                    tools.push(match scope {
                        Some(scope) => mcp_incoming::definition(scope, structured),
                        None => mcp_incoming::definition_generic(structured),
                    });
                }
                if is_live_read {
                    for tool in mcp_send::TOOLS.iter().copied().filter(|tool| tool.permitted(&plugin)) {
                        tools.push(tool.definition(structured, scope));
                    }
                }
                for tool in media::TOOLS.iter().copied().filter(|tool| tool.permitted(&plugin)) {
                    tools.push(tool.definition(structured, scope));
                }
                if mcp_moments::permitted(&plugin) {
                    for name in mcp_moments::TOOLS {
                        if let Some(definition) = mcp_moments::definition(name, structured, scope) {
                            tools.push(definition);
                        }
                    }
                }
                for name in mcp_compat::TOOLS.iter().copied() {
                    if name == mcp_scoped::STATUS && scope.is_some() {
                        continue;
                    }
                    if mcp_compat::permitted(name, &plugin)
                        && let Some(definition) = mcp_compat::definition(name, structured, scope)
                    {
                        tools.push(definition);
                    }
                }
                result(id, json!({"tools":tools}))
            }
            "tools/list" | "ping" => error(id, -32602, "Invalid params."),
            "tools/call" => match &archive {
                Archive::Snapshot(snapshot,store) => call(id, params, None, &|| snapshot.verify().is_ok(), store, &plugin, scope, structured),
                Archive::LiveRead(events,store,sync_config,embeddings) => call(id, params, Some((events, sync_config, embeddings)), &|| events.verify().is_ok(), store, &plugin, scope, structured),
                Archive::Live(events) => call_live(id,params,events,&plugin,scope.unwrap(),structured),
            },
            "resources/list" | "resources/templates/list" | "resources/read" | "prompts/list" | "prompts/get"
                if scope.is_some() && !live_tool && supports_scoped_projection => {
                let dispatched = match &archive {
                    Archive::Snapshot(snapshot, store) => {
                        mcp_scoped::dispatch(method, params, &|| snapshot.verify().is_ok(), store, &plugin, scope.unwrap())
                    }
                    Archive::LiveRead(events, store, ..) => {
                        mcp_scoped::dispatch(method, params, &|| events.verify().is_ok(), store, &plugin, scope.unwrap())
                    }
                    Archive::Live(_) => unreachable!(),
                };
                match dispatched {
                    Ok(value) => result(id, value),
                    Err((code, message)) => error(id, code, message),
                }
            }
            _ => error(id, -32601, "Method not found."),
        };
        emit(&mut output, &response)?;
    }
}

fn call_live(id: Value, params: Option<&Value>, events: &EventStore,
    plugin: &Plugin, scope: &AccountScope, structured: bool) -> Value {
    let Some(params) = params.and_then(Value::as_object).filter(|p|
        p.keys().all(|key| matches!(key.as_str(),"name"|"arguments"|"_meta"))
            && p.get("_meta").is_none_or(Value::is_object)) else {
        return error(id,-32602,"Invalid tool call params.");
    };
    let note = plugin.permissions.contains(&Permission::McpConversationNote);
    let expected_tool = if note { mcp_metadata::TOOL } else { mcp_incoming::TOOL };
    if params.get("name").and_then(Value::as_str) != Some(expected_tool) {
        return error(id,-32602,"Unknown or ungranted tool.");
    }
    let empty=Map::new();
    let Some(args) = params.get("arguments").map_or(Some(&empty),Value::as_object) else {
        return error(id,-32602,"Tool arguments must be an object.");
    };
    let response = if note { mcp_metadata::call(args,events,scope) }
        else { mcp_incoming::call(args,events,plugin,Some(scope)) };
    match response {
        Ok(value) => tool_result(id,value,structured,false),
        Err(message) => tool_error(id,message),
    }
}

fn call(
    id: Value,
    params: Option<&Value>,
    live: Option<(&EventStore, &LiveSyncConfig, &Embeddings)>,
    verify: &dyn Fn() -> bool,
    store: &Store,
    plugin: &Plugin,
    scope: Option<&AccountScope>,
    structured: bool,
) -> Value {
    let Some(params) = params.and_then(Value::as_object).filter(|params| {
        params
            .keys()
            .all(|key| matches!(key.as_str(), "name" | "arguments" | "_meta"))
    }) else {
        return error(id, -32602, "Invalid tool call params.");
    };
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return error(id, -32602, "A tool name is required.");
    };
    let mut args = match params.get("arguments") {
        None => Map::new(),
        Some(Value::Object(arguments)) => arguments.clone(),
        _ => return error(id, -32602, "Tool arguments must be an object."),
    };
    if params.get("_meta").is_some_and(|value| !value.is_object()) {
        return error(id, -32602, "Invalid tool call metadata.");
    }
    if name == mcp_scoped::STATUS && scope.is_some() {
        let Some(scope) = scope.filter(|_| plugin.permissions.contains(&Permission::McpSources)) else {
            return error(id,-32602,"Unknown or ungranted tool.");
        };
        if !mcp_scoped::status_args(&args,scope) { return tool_error(id,"Invalid or ungranted account scope."); }
        return match mcp_scoped::status(verify,store,scope,live.is_some()) {
            Some(mut value) => {
                if let Some((_, _, embeddings)) = live {
                    value["message_index"] = embeddings.status_value();
                }
                tool_result(id,value,structured,false)
            }
            None => tool_error(id,"Local query failed."),
        };
    }
    if name == mcp_sync::SYNC_TOOL {
        let Some((events, sync_config, embeddings)) = live.filter(|_| plugin.permissions.contains(&Permission::McpSync)) else {
            return error(id, -32602, "Unknown or ungranted tool.");
        };
        let reads = plugin.permissions.contains(&Permission::Messages);
        return match mcp_sync::call(&args, events, sync_config, scope, embeddings, reads) {
            Ok(value) => tool_result(id, value, structured, false),
            Err(message) => tool_error(id, message),
        };
    }
    if name == mcp_incoming::TOOL
        && plugin.permissions.contains(&Permission::McpIncoming)
        && plugin.permissions.contains(&Permission::Messages)
    {
        let Some((events, _, _)) = live else {
            return error(id, -32602, "Unknown or ungranted tool.");
        };
        if !verify() { return tool_error(id, "Archive is no longer available."); }
        return match mcp_incoming::call(&args, events, plugin, scope) {
            Ok(value) => tool_result(id, value, structured, false),
            Err(message) => tool_error(id, message),
        };
    }
    if let Some(tool) = mcp_send::TOOLS.iter().copied().find(|tool| tool.name() == name) {
        if !tool.permitted(plugin) {
            return error(id, -32602, "Unknown or ungranted tool.");
        }
        let Some((events, _, _)) = live else {
            return error(id, -32602, "Unknown or ungranted tool.");
        };
        if !verify() { return tool_error(id, "Archive is no longer available."); }
        return match mcp_send::call(tool, &args, events, plugin, scope) {
            Ok(value) => tool_result(id, value, structured, false),
            Err(message) => tool_error(id, message),
        };
    }
    if let Some(tool) = media::TOOLS.iter().copied().find(|tool| tool.name() == name) {
        if !tool.permitted(plugin) {
            return error(id, -32602, "Unknown or ungranted tool.");
        }
        if let Some(scope) = scope {
            if args.get("platform").and_then(Value::as_str).is_some_and(|v| v != scope.platform)
                || args.get("account_id").and_then(Value::as_str).is_some_and(|v| v != scope.account_id)
            {
                return tool_error(id, "Invalid or ungranted account scope.");
            }
            args.insert("platform".into(), json!(scope.platform));
            args.insert("account_id".into(), json!(scope.account_id));
        }
        let parsed = match tool.decode_args(&args, scope) {
            Ok(value) => value,
            Err(message) => return tool_error(id, message),
        };
        if !verify() {
            return tool_error(id, "Archive is no longer available.");
        }
        return match media::call(tool, &parsed, store) {
            Ok(value) => tool_result(id, value, structured, false),
            Err(message) => tool_error(id, message),
        };
    }
    if mcp_moments::TOOLS.contains(&name) {
        if !mcp_moments::permitted(plugin) {
            return error(id, -32602, "Unknown or ungranted tool.");
        }
        if !verify() { return tool_error(id, "Archive is no longer available."); }
        return match mcp_moments::call(name, &args, store, scope) {
            Ok(value) => tool_result(id, value, structured, false),
            Err(message) => tool_error(id, message),
        };
    }
    if mcp_compat::TOOLS.contains(&name)
        && !(name == mcp_scoped::STATUS && scope.is_some())
    {
        if !mcp_compat::permitted(name, plugin) {
            return error(id, -32602, "Unknown or ungranted tool.");
        }
        if !verify() { return tool_error(id, "Archive is no longer available."); }
        let events = live.map(|(events, _, _)| events);
        let value = match mcp_compat::call(
            name,
            &args,
            store,
            events,
            plugin,
            scope,
            live.is_some(),
        ) {
            Ok(value) => value,
            Err(message) => return tool_error(id, message),
        };
        if !verify() { return tool_error(id, "Archive is no longer available."); }
        return tool_result(id, value, structured, false);
    }
    let Some(tool) = TOOLS.iter().copied()
        .find(|tool| tool.name() == name && tool.permitted(plugin, live.is_some())) else {
        return error(id, -32602, "Unknown or ungranted tool.");
    };
    if let Some(scope) = scope {
        if !matches!(tool, Tool::Messages | Tool::RecentMessages | Tool::Search | Tool::MessageContext | Tool::Index)
            || args.get("platform").is_some_and(|v| v.as_str() != Some(&scope.platform))
            || args.get("account_id").is_some_and(|v| v.as_str() != Some(&scope.account_id))
        {
            return tool_error(id,"Invalid or ungranted account scope.");
        }
        args.insert("platform".into(),json!(scope.platform));
        args.insert("account_id".into(),json!(scope.account_id));
    }
    if tool == Tool::Index {
        let (events, _, embeddings) = live.expect("indexing requires a live archive");
        if let Err(message) = tool.validate_args(&args, scope.is_some()) {
            return tool_error(id, message);
        }
        let selection = Scope {
            platform: args.get("platform").and_then(Value::as_str).filter(|&value| value != "all"),
            account_id: args.get("account_id").and_then(Value::as_str),
        };
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(message_index::DEFAULT_BATCH);
        return match message_index::build(events, embeddings, selection, limit, false) {
            Ok(value) => tool_result(id, value, structured, false),
            Err(message) => tool_error(id, message),
        };
    }
    if tool == Tool::MessageContext {
        let ctx = match tool.context_query(args, scope.is_some()) {
            Ok(q) => q,
            Err(message) => return tool_error(id, message),
        };
        if !verify() {
            return tool_error(id, "Archive is no longer available.");
        }
        let mut value = match store.message_context(&ctx) {
            Ok(Some(value)) => value,
            Ok(None) => return tool_error(id, "Message not found in conversation."),
            Err(StoreError::BadQuery(message)) => return tool_error(id, message),
            Err(StoreError::TooLarge) => {
                return tool_error(
                    id,
                    "Result exceeds the response budget; use a smaller page.",
                );
            }
            Err(_) => return tool_error(id, "Local query failed."),
        };
        if !verify() {
            return tool_error(id, "Archive is no longer available.");
        }
        if let Some(scope) = scope {
            mcp_scoped::redact_page(&mut value, scope);
        }
        return tool_result(id, value, structured, scope.is_none());
    }
    let mode = match args.get("mode").and_then(Value::as_str) {
        Some("semantic") => Some(RankedSearch::Semantic),
        Some("hybrid") => Some(RankedSearch::Hybrid),
        _ => None,
    };
    let mut q = match tool.query(args,scope.is_some()) {
        Ok(q) => q,
        Err(message) => return tool_error(id, message),
    };
    q.account_scoped = scope.is_some();
    if !verify() {
        return tool_error(id, "Archive is no longer available.");
    }
    let page = match mode {
        Some(mode) => store.ranked_search(&q, mode, live.map(|(_, _, embeddings)| embeddings)),
        None => tool.call(store, &q),
    };
    let mut value = match page {
        Ok(value) => value,
        Err(StoreError::BadQuery(message)) => return tool_error(id, message),
        Err(StoreError::TooLarge) => {
            return tool_error(
                id,
                "Result exceeds the response budget; use a smaller page.",
            );
        }
        Err(_) => return tool_error(id, "Local query failed."),
    };
    if !verify() {
        return tool_error(id, "Archive is no longer available.");
    }
    if let Some(scope) = scope { mcp_scoped::redact_page(&mut value,scope); }
    let with_images = scope.is_none()
        && matches!(tool, Tool::Messages | Tool::RecentMessages | Tool::Search);
    tool_result(id,value,structured,with_images)
}

fn tool_result(id: Value, mut value: Value, structured: bool, images: bool) -> Value {
    let images = if images {
        crate::mcp_media::attach_images(&mut value)
    } else {
        Vec::new()
    };
    bounded_content(&mut value);
    let Ok(text) = serde_json::to_string(&value) else {
        return tool_error(id, "Local query failed.");
    };
    if text.len() > MAX_RESULT_BYTES {
        return tool_error(
            id,
            "Result exceeds the response budget; use a smaller page.",
        );
    }
    // The text and structured value already have owners. Move them into the
    // same wire objects rather than reserializing either through json!'s Value serializer.
    let mut response = json!({"content":[{"type":"text","text":null}],"isError":false});
    response["content"][0]["text"] = Value::String(text);
    for image in images {
        let content = response["content"]
            .as_array_mut()
            .expect("tool content is an array");
        content.push(json!({"type":"text","text":image.label}));
        content.push(json!({"type":"image","data":image.data,"mimeType":image.mime_type}));
    }
    if structured {
        response["structuredContent"] = value;
    }
    let mut envelope = json!({"jsonrpc":"2.0","id":null,"result":null});
    envelope["id"] = id;
    envelope["result"] = response;
    envelope
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message_index::Embeddings;
    use crate::mcp_sync::LiveSyncConfig;

    fn bridge_plugin() -> Plugin {
        Plugin {
            id: "local.http-bridge".into(),
            kind: PluginKind::Tool,
            permissions: [
                Permission::Conversations,
                Permission::Messages,
                Permission::Contacts,
                Permission::McpSync,
                Permission::Media,
                Permission::McpIncoming,
                Permission::McpSources,
                Permission::CampusRead,
                Permission::ImportsRead,
                Permission::AnnualReport,
                Permission::PairReport,
                Permission::RelationshipRead,
                Permission::AnalyticsProfiles,
                Permission::SendPrepare,
                Permission::SendRead,
                Permission::MomentsMcpRead,
            ]
            .into_iter()
            .collect(),
            account_scope: None,
            campus_profile: None,
        }
    }

    fn frames(input: &str, archive: Archive, plugin: Plugin) -> Vec<Value> {
        let mut output = Vec::new();
        serve_archive(input.as_bytes(), &mut output, archive, plugin).unwrap();
        String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect()
    }

    fn session(requests: &[Value]) -> String {
        let mut lines = vec![
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                "protocolVersion":"2025-11-25","capabilities":{},
                "clientInfo":{"name":"test","version":"1"}}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        ];
        lines.extend_from_slice(requests);
        lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    }

    fn call_request(id: i64, name: &str, args: Value) -> Value {
        json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
               "params":{"name":name,"arguments":args}})
    }

    #[test]
    fn bridge_tools_list_reaches_43_and_prepare_never_delivers() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("live");
        std::fs::create_dir(&live).unwrap();
        let events = EventStore::init(&live).unwrap();
        events
            .write_connection()
            .unwrap()
            .execute_batch(
                "INSERT INTO messages(platform,account_id,id,conversation_id,sender_id,sender_name,
                    timestamp,type,text,is_self) VALUES(
                    'wechat','wxid_fixture','m1','wxid_peer','wxid_peer','Peer',
                    1700000000,'text','hello',0);",
            )
            .unwrap();
        let store = Store::open_live(events.clone()).unwrap();
        let archive = Archive::LiveRead(
            events.clone(),
            store,
            LiveSyncConfig::default(),
            Embeddings::Missing,
        );
        let input = session(&[
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
            call_request(
                3,
                "get_message",
                json!({"platform":"wechat","account_id":"wxid_fixture","message_id":"m1"}),
            ),
            call_request(
                4,
                "get_message",
                json!({"platform":"wechat","account_id":"wxid_fixture","message_id":"m1","unknown":true}),
            ),
            call_request(
                5,
                "send_wechat_message",
                json!({"account_id":"wxid_fixture","conversation_type":"private",
                       "conversation_id":"wxid_peer","text":"hello",
                       "request_id":"request_0001"}),
            ),
            call_request(
                6,
                "get_wechat_send_status",
                json!({"request_id":"request_0001"}),
            ),
            call_request(
                7,
                "send_wechat_message",
                json!({"account_id":"wxid_fixture","conversation_type":"private",
                       "conversation_id":"wxid_peer","text":"changed",
                       "request_id":"request_0001"}),
            ),
        ]);
        let responses = frames(&input, archive, bridge_plugin());
        assert_eq!(responses.len(), 7);
        assert_eq!(
            responses[0]["result"]["serverInfo"]["name"],
            "local-message-hub-rs"
        );
        let names = responses[1]["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(names.len(), 43, "{names:?}");
        for required in [
            "send_wechat_message",
            "get_wechat_send_status",
            "wait_for_new_messages",
            "get_source_status",
            "list_accounts",
            "get_wechat_article_full_text",
            "list_campus_sources",
            "get_annual_report",
            "list_group_chat_profiles",
            "search_moments",
            "get_moment_media",
        ] {
            assert!(names.contains(&required), "{required} missing: {names:?}");
        }
        let message = &responses[2]["result"];
        assert_eq!(message["isError"], false);
        assert_eq!(
            serde_json::from_str::<Value>(message["content"][0]["text"].as_str().unwrap())
                .unwrap()["id"],
            "m1"
        );
        assert_eq!(responses[3]["result"]["isError"], true);
        let prepared = &responses[4]["result"];
        assert_eq!(prepared["isError"], false);
        assert_eq!(prepared["structuredContent"]["state"], "pending");
        assert_eq!(prepared["structuredContent"]["delivery_performed"], false);
        assert_eq!(
            responses[5]["result"]["structuredContent"]["state"],
            "pending"
        );
        assert_eq!(responses[6]["result"]["isError"], true);
    }

    #[test]
    fn scoped_tool_smoke_fills_scope_and_rejects_cross_account_id() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("live");
        std::fs::create_dir(&live).unwrap();
        let events = EventStore::init(&live).unwrap();
        events
            .write_connection()
            .unwrap()
            .execute_batch(
                "INSERT INTO messages(platform,account_id,id,conversation_id,text,timestamp)
                 VALUES('wechat','wxid_owner','m1','wxid_peer','hello',1700000000);",
            )
            .unwrap();
        let store = Store::open_live(events.clone()).unwrap();
        let scope = AccountScope {
            platform: "wechat".into(),
            account_id: "wxid_owner".into(),
        };
        let plugin = Plugin {
            id: "local.scoped".into(),
            kind: PluginKind::ScopedTool,
            permissions: [Permission::Messages].into_iter().collect(),
            account_scope: Some(scope.clone()),
            campus_profile: None,
        };
        let archive = Archive::LiveRead(
            events.clone(),
            store,
            LiveSyncConfig::default(),
            Embeddings::Missing,
        );
        let input = session(&[
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
            call_request(3, "get_message", json!({"message_id":"m1"})),
            call_request(
                4,
                "get_message",
                json!({"account_id":"wxid_other","message_id":"m1"}),
            ),
        ]);
        let responses = frames(&input, archive, plugin);
        let names = responses[1]["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert!(names.contains(&"get_message"));
        assert!(!names.contains(&"send_wechat_message"));
        assert!(!names.contains(&"get_annual_report"));
        assert_eq!(responses[2]["result"]["isError"], false);
        assert_eq!(responses[3]["result"]["isError"], true);
        let _ = scope;
    }
}
