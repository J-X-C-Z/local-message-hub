use local_message_hub_rs::plugins::generate_token;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(8);
const TOOL: &str = "test.mcp";
const DESKTOP: &str = "test.desktop";
const CONTACTS: &str = "test.contacts";

struct Fixture {
    dir: tempfile::TempDir,
    archive: PathBuf,
    grants: PathBuf,
    token: String,
    desktop_token: String,
    contacts_token: String,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("index.sqlite3");
        let db = Connection::open(&archive).unwrap();
        db.execute_batch(include_str!("fixtures/index-v9.sql"))
            .unwrap();
        db.close().unwrap();
        let grants = dir.path().join("plugins.json");
        let (token, sha) = generate_token().unwrap();
        let (desktop_token, desktop_sha) = generate_token().unwrap();
        let (contacts_token, contacts_sha) = generate_token().unwrap();
        fs::write(
            &grants,
            json!({"version":1,"grants":[
                {"id":TOOL,"kind":"tool","permissions":["messages.read","conversations.read"],"token_sha256":sha},
                {"id":DESKTOP,"kind":"desktop","permissions":["contacts.read"],"token_sha256":desktop_sha},
                {"id":CONTACTS,"kind":"tool","permissions":["contacts.read"],"token_sha256":contacts_sha}
            ]}).to_string(),
        ).unwrap();
        Self {
            dir,
            archive,
            grants,
            token,
            desktop_token,
            contacts_token,
        }
    }

    fn command(&self, plugin_id: &str, token: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_local-message-hub-rs"));
        command
            .args(["mcp", "--snapshot"])
            .arg(&self.archive)
            .arg("--grants")
            .arg(&self.grants)
            .args(["--plugin-id", plugin_id])
            .env("LMH_PLUGIN_TOKEN", token);
        command
    }
}

struct Proc {
    child: Child,
    input: ChildStdin,
    responses: Receiver<String>,
}

impl Proc {
    fn new(mut cli: Command) -> Self {
        let mut child = cli
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let reader = BufReader::new(child.stdout.take().unwrap());
        let (tx, responses) = mpsc::channel();
        std::thread::spawn(move || {
            for line in reader.lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            input,
            responses,
        }
    }

    fn send(&mut self, packet: Value) {
        writeln!(self.input, "{packet}").unwrap();
        self.input.flush().unwrap();
    }

    fn receive(&self) -> Value {
        serde_json::from_str(&self.responses.recv_timeout(TIMEOUT).unwrap()).unwrap()
    }

    fn rpc(&mut self, id: u32, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        let response = self.receive();
        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], id);
        response
    }

    fn initialize(&mut self, version: &str) -> Value {
        let r = self.rpc(1, "initialize", json!({
            "protocolVersion":version,"capabilities":{},"clientInfo":{"name":"fixture", "version":"1"}
        }));
        self.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        r
    }

    fn call(&mut self, id: u32, tool: &str, args: Value) -> Value {
        self.rpc(id, "tools/call", json!({"name":tool,"arguments":args}))
    }

    fn wait(&mut self) -> std::process::ExitStatus {
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(start.elapsed() < TIMEOUT, "child did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn structured(value: &Value) -> &Value {
    &value["result"]["structuredContent"]
}

fn insert_image(fixture: &Fixture, id: &str, path: &std::path::Path) {
    let conn = Connection::open(&fixture.archive).unwrap();
    conn.execute(
        "INSERT INTO messages(platform,account_id,id,conversation_id,timestamp,type,text,media_url,file_name,raw_type)
         VALUES('wechat','owner',?,'room',500,'image','[图片]',?,'image.png','3')",
        rusqlite::params![id, format!("file://{}", path.display())],
    ).unwrap();
    conn.close().unwrap();
}

fn large_png() -> Vec<u8> {
    use image::{ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;
    let mut image = RgbImage::new(1400, 1400);
    let mut seed = 0x1234_5678_u32;
    for pixel in image.pixels_mut() {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        *pixel = Rgb([seed as u8, (seed >> 8) as u8, (seed >> 16) as u8]);
    }
    let mut out = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(image)
        .write_to(&mut out, ImageFormat::Png)
        .unwrap();
    out.into_inner()
}

#[test]
fn mcp_message_tools_return_image_content_and_compress_oversized_images() {
    const PNG_1X1: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H',
        b'D', b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
        0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, b'I', b'D', b'A', b'T', 0x78,
        0x9c, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, b'B', 0x00,
        0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
    ];
    let fixture = Fixture::new();
    let small = fixture.dir.path().join("small.png");
    fs::write(&small, PNG_1X1).unwrap();
    insert_image(&fixture, "image-small", &small);
    let large = fixture.dir.path().join("large.png");
    let large_bytes = large_png();
    assert!(large_bytes.len() > 240 * 1024);
    fs::write(&large, &large_bytes).unwrap();
    insert_image(&fixture, "image-large", &large);

    let mut child = Proc::new(fixture.command(TOOL, &fixture.token));
    child.initialize("2025-11-25");
    let response = child.call(
        2,
        "list_messages",
        json!({"platform":"wechat","account_id":"owner","conversation_id":"room","type":"image"}),
    );
    assert_eq!(response["result"]["isError"], false);
    let items = structured(&response)["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let image_blocks: Vec<&Value> = response["result"]["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|block| block["type"] == "image")
        .collect();
    assert_eq!(image_blocks.len(), 2);
    let small_block = image_blocks
        .iter()
        .find(|block| block["mimeType"] == "image/png")
        .unwrap();
    assert_eq!(
        STANDARD.decode(small_block["data"].as_str().unwrap()).unwrap(),
        PNG_1X1
    );
    let large_item = items
        .iter()
        .find(|item| item["id"] == "image-large")
        .unwrap();
    assert_eq!(large_item["media"]["compressed"], true);
    assert_eq!(large_item["media"]["mime_type"], "image/jpeg");
    assert_eq!(large_item["media"]["inline"], true);
    let jpeg_block = image_blocks
        .iter()
        .find(|block| block["mimeType"] == "image/jpeg")
        .unwrap();
    let jpeg = STANDARD.decode(jpeg_block["data"].as_str().unwrap()).unwrap();
    assert!(jpeg.starts_with(&[0xff, 0xd8, 0xff]));
    assert!(jpeg.len() <= 240 * 1024);
    child.send(json!({"jsonrpc":"2.0","method":"exit"}));
    assert!(child.wait().success());
}

#[test]
fn native_stdio_negotiates_scopes_and_rejects_cross_scope_cursor() {
    let fixture = Fixture::new();
    let before = fs::read(&fixture.archive).unwrap();
    let mut child = Proc::new(fixture.command(TOOL, &fixture.token));
    assert_eq!(
        child.rpc(0, "tools/list", json!({}))["error"]["code"],
        -32002
    );
    assert_eq!(
        child.initialize("2099-01-01")["result"]["protocolVersion"],
        "2025-11-25"
    );
    assert_eq!(child.rpc(2, "ping", json!({}))["result"], json!({}));
    let listed = child.rpc(3, "tools/list", json!({}));
    let names: Vec<_> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        ["list_conversations", "list_messages", "list_recent_messages", "search_messages", "get_message_context"]
    );
    assert_eq!(
        child.call(4, "list_contacts", json!({}))["error"]["code"],
        -32602
    );
    assert_eq!(
        child.call(5, "send_wechat_message", json!({}))["error"]["code"],
        -32602
    );
    assert_eq!(
        child.call(6, "list_conversations", json!({"query":"Fixture"}))["result"]["structuredContent"]
            ["total"],
        1
    );

    let first = child.call(
        7,
        "list_messages",
        json!({"platform":"wechat","account_id":"owner","conversation_id":"room","limit":1}),
    );
    let value = structured(&first);
    let cursor = value["next_cursor"].as_str().unwrap();
    assert_eq!(value["items"][0]["id"], "m3");
    let text = first["result"]["content"][0]["text"].as_str().unwrap();
    assert_eq!(serde_json::from_str::<Value>(text).unwrap(), *value);
    let second = child.call(8, "list_messages", json!({"platform":"wechat","account_id":"owner","conversation_id":"room","limit":1,"cursor":cursor}));
    assert_eq!(structured(&second)["items"][0]["id"], "m2");
    let crossed = child.call(9, "list_messages", json!({"platform":"wechat","account_id":"other","conversation_id":"room","limit":1,"cursor":cursor}));
    assert_eq!(crossed["result"]["isError"], true);
    assert!(crossed["result"].get("structuredContent").is_none());

    assert_eq!(
        child.call(
            10,
            "search_messages",
            json!({"query":"example","account_id":"owner"})
        )["result"]["isError"],
        true
    );
    assert_eq!(structured(&child.call(11, "search_messages", json!({"platform":"wechat","query":"example","account_id":"owner","conversation_id":"room"})))["total"], 2);
    for invalid in [
        json!({"query": "example", "limit": true}),
        json!({"query": "example", "q":"extra"}),
        json!({"query": 8}),
        json!({"query":"   "}),
        json!({"query":"example","offset":100001}),
    ] {
        let r = child.call(12, "search_messages", invalid);
        assert_eq!(r["result"]["isError"], true);
    }

    // A live profile created after login must immediately disable data calls.
    fs::write(
        fixture.dir.path().join("settings.json"),
        r#"{"account_lock":{"salt":"synthetic","digest":"synthetic"}}"#,
    )
    .unwrap();
    let locked = child.call(13, "list_conversations", json!({}));
    assert_eq!(locked["result"]["isError"], true);
    assert!(locked["result"].get("structuredContent").is_none());

    assert_eq!(child.rpc(14, "shutdown", json!({}))["result"], Value::Null);
    child.send(json!({"jsonrpc":"2.0","method":"exit"}));
    assert!(child.wait().success());
    assert_eq!(before, fs::read(&fixture.archive).unwrap());
    assert!(!fixture.archive.with_file_name("index.sqlite3-wal").exists());
    assert!(!fixture.archive.with_file_name("index.sqlite3-shm").exists());
}

#[test]
fn mcp_rejects_mismatched_identity_wrong_token_desktop_kind_and_live_profile() {
    let fixture = Fixture::new();
    for (id, token) in [
        (DESKTOP, fixture.token.as_str()),
        (TOOL, "not-a-token"),
        (DESKTOP, fixture.desktop_token.as_str()),
    ] {
        let output = fixture
            .command(id, token)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&output.stderr).contains(token));
    }
    fs::write(fixture.dir.path().join("hub.sqlite3"), []).unwrap();
    let output = fixture
        .command(TOOL, &fixture.token)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
}

#[test]
fn mcp_oversized_input_terminates_while_writer_remains_open() {
    let fixture = Fixture::new();
    let mut child = Proc::new(fixture.command(TOOL, &fixture.token));
    assert_eq!(
        child.initialize("2025-06-18")["result"]["protocolVersion"],
        "2025-06-18"
    );
    // Keep stdin open and do not send a newline; an unbounded drain would hang.
    let oversized = vec![b'x'; 64 * 1024 + 1];
    child.input.write_all(&oversized).unwrap();
    child.input.flush().unwrap();
    let r = child.receive();
    assert_eq!(r["error"]["code"], -32700);
    assert_eq!(r["id"], Value::Null);
    assert!(!child.wait().success());
}

#[test]
fn mcp_contact_only_grant_and_old_protocol_use_text_result() {
    let fixture = Fixture::new();
    for (version, has_structured) in [
        ("2024-11-05", false),
        ("2025-03-26", false),
        ("2025-06-18", true),
    ] {
        let mut child = Proc::new(fixture.command(CONTACTS, &fixture.contacts_token));
        assert_eq!(
            child.initialize(version)["result"]["protocolVersion"],
            version
        );
        let listed = child.rpc(2, "tools/list", json!({"_meta":{}}));
        assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 1);
        assert_eq!(listed["result"]["tools"][0]["name"], "list_contacts");
        assert_eq!(
            listed["result"]["tools"][0].get("annotations").is_some(),
            has_structured
        );
        assert_eq!(
            child.call(3, "search_messages", json!({"query":"example"}))["error"]["code"],
            -32602
        );
        let response = child.call(
            4,
            "list_contacts",
            json!({"platform":"wechat","account_id":"owner","query":"Fixture"}),
        );
        assert_eq!(response["result"]["isError"], false);
        assert_eq!(
            response["result"].get("structuredContent").is_some(),
            has_structured
        );
        let text: Value =
            serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(text["items"][0]["id"], "friend");
        if has_structured {
            assert_eq!(*structured(&response), text);
        }
        child.send(json!({"jsonrpc":"2.0","method":"exit"}));
        assert!(child.wait().success());
    }
}

#[test]
fn mcp_bounds_results_and_omits_inline_and_nested_binary_data() {
    let fixture = Fixture::new();
    let conn = Connection::open(&fixture.archive).unwrap();
    let mut statement = conn.prepare("INSERT INTO messages(platform,account_id,id,conversation_id,timestamp,type,text,media_url,extra)
                VALUES('wechat','owner',?,'room',100,'text',?,'DaTa:synthetic',?)").unwrap();
    let text = "响".repeat(7000);
    let extra =
        json!({"nested":{"binary_value":"synthetic-binary", "image_data":"synthetic-image"}})
            .to_string();
    for n in 0..52 {
        statement
            .execute(rusqlite::params![format!("big{n}"), &text, &extra])
            .unwrap();
    }
    drop(statement);
    conn.close().unwrap();
    let mut child = Proc::new(fixture.command(TOOL, &fixture.token));
    child.initialize("2025-11-25");
    let oversized = child.call(
        2,
        "list_messages",
        json!({"platform":"wechat","account_id":"owner","conversation_id":"room","limit":100}),
    );
    assert_eq!(oversized["result"]["isError"], true);
    assert!(oversized["result"].get("structuredContent").is_none());
    let one = child.call(
        3,
        "list_messages",
        json!({"platform":"wechat","account_id":"owner","conversation_id":"room","limit":1}),
    );
    let item = &structured(&one)["items"][0];
    assert_eq!(one["result"]["isError"], false);
    assert!(item["text"].as_str().unwrap().ends_with("…[truncated]"));
    assert_eq!(item["media_url"], "[inline media omitted]");
    assert_eq!(
        item["extra"]["nested"]["binary_value"],
        "[binary data omitted]"
    );
    assert_eq!(
        item["extra"]["nested"]["image_data"],
        "[binary data omitted]"
    );
    child.send(json!({"jsonrpc":"2.0","method":"exit"}));
    assert!(child.wait().success());
}

const SCOPED: &str = "test.scoped";
const SCOPED_MINIMAL: &str = "test.statsonly";
const SCOPED_CHAT: &str = "test.chatonly";
const SCOPED_ACCOUNT: &str = "owner";
const SPECIAL_ID: &str = "path/百分%";
const SPECIAL_URI: &str = "lmh://message/wechat/owner/path%2F%E7%99%BE%E5%88%86%25";

fn append_scoped(fixture: &Fixture) -> (String,String,String) {
    let (scoped,sha) = generate_token().unwrap();
    let (minimal,min_sha) = generate_token().unwrap();
    let (chat,chat_sha) = generate_token().unwrap();
    let mut cfg: Value = serde_json::from_slice(&fs::read(&fixture.grants).unwrap()).unwrap();
    let scope = json!({"platform":"wechat","account_id":SCOPED_ACCOUNT});
    cfg["grants"].as_array_mut().unwrap().extend([
        json!({"id":SCOPED,"kind":"scoped-tool","account_scope":scope,"token_sha256":sha,
            "permissions":["messages.read","mcp.sources.read","mcp.prompts.read"]}),
        json!({"id":SCOPED_MINIMAL,"kind":"scoped-tool","account_scope":scope,"token_sha256":min_sha,
            "permissions":["mcp.sources.read"]}),
        json!({"id":SCOPED_CHAT,"kind":"scoped-tool","account_scope":scope,"token_sha256":chat_sha,
            "permissions":["messages.read"]}),
    ]);
    fs::write(&fixture.grants,serde_json::to_vec(&cfg).unwrap()).unwrap();
    let db=Connection::open(&fixture.archive).unwrap();
    for (owner, body, id) in [("owner","synthetic needle good",SPECIAL_ID),("other","synthetic needle private foreign",SPECIAL_ID),
        ("other","unrelated private","only-other")] {
        db.execute("INSERT INTO messages(platform,account_id,id,conversation_id,timestamp,type,text,media_url,file_name,raw_type,extra)
            VALUES('wechat',?,?,'room',999,'text',?,'file://path-secret','attachment-secret','internal-code','{\"x\":\"extra-secret\"}')",
            (owner,id,body)).unwrap();
    }
    (scoped,minimal,chat)
}

fn resource_text(response: &Value) -> Value {
    serde_json::from_str(response["result"]["contents"][0]["text"].as_str().unwrap()).unwrap()
}
fn tool_text(response: &Value) -> Value {
    serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[test]
fn scoped_stdio_discovers_and_reads_only_exact_account_under_all_supported_revisions() {
    let fixture=Fixture::new();
    let (scoped,_,_)=append_scoped(&fixture);
    for (version,has_structured) in [("2025-11-25",true),("2025-06-18",true),("2025-03-26",false),("2024-11-05",false)] {
        let mut p=Proc::new(fixture.command(SCOPED,&scoped));
        let initialized=p.initialize(version);
        assert_eq!(initialized["result"]["protocolVersion"],version);
        assert_eq!(initialized["result"]["capabilities"]["resources"]["subscribe"],false);
        assert_eq!(initialized["result"]["capabilities"]["prompts"]["listChanged"],false);
        let manifest=p.rpc(2,"tools/list",json!({}));
        let names:Vec<_>=manifest["result"]["tools"].as_array().unwrap().iter()
            .map(|tool| tool["name"].as_str().unwrap()).collect();
        assert_eq!(names,vec!["list_messages","list_recent_messages","search_messages","get_message_context","get_source_status"]);
        let resources=p.rpc(3,"resources/list",json!({}));
        assert_eq!(resources["result"]["resources"][0]["uri"],"lmh://sources");
        let templates=p.rpc(4,"resources/templates/list",json!({}));
        assert_eq!(templates["result"]["resourceTemplates"][0]["uriTemplate"],"lmh://message/{platform}/{account_id}/{message_id}");
        let source=p.rpc(5,"resources/read",json!({"uri":"lmh://sources"}));
        let source=resource_text(&source);
        assert_eq!(source["items"].as_array().unwrap().len(),1);
        assert_eq!(source["items"][0]["platform"],"wechat");
        assert_eq!(source["items"][0]["message_count"],4);
        let stats=p.call(6,"get_source_status",json!({}));
        assert_eq!(stats["result"].get("structuredContent").is_some(),has_structured);
        assert_eq!(tool_text(&stats)["items"][0]["message_count"],4);
        let found=p.call(7,"search_messages",json!({"query":"synthetic needle"}));
        assert_eq!(found["result"].get("structuredContent").is_some(),has_structured);
        assert_eq!(tool_text(&found)["total"],1);
        let result=p.rpc(8,"resources/read",json!({"uri":SPECIAL_URI}));
        assert_eq!(result["result"]["contents"][0]["uri"],SPECIAL_URI);
        let value=resource_text(&result);
        assert_eq!(value["id"],SPECIAL_ID);
        assert_eq!(value["text"],"synthetic needle good");
        assert_eq!(value["resource_uri"],SPECIAL_URI);
        assert!(value.get("extra").is_none() && value.get("media_url").is_none() && value.get("raw_type").is_none());
        let filtered=tool_text(&found)["items"][0].clone();
        assert_eq!(filtered["resource_uri"],SPECIAL_URI);
        let text=format!("{result}{filtered}");
        for suppressed in ["path-secret","attachment-secret","internal-code","extra-secret","private foreign"] {
            assert!(!text.contains(suppressed));
        }
        for foreign in [SPECIAL_URI.replace("/owner/","/other/"),SPECIAL_URI.replace("%2F","%2f"),SPECIAL_URI.replace("%25","%"),
            format!("{SPECIAL_URI}?x=1"),format!("{SPECIAL_URI}#test"),SPECIAL_URI.replace("%2F","/"),"lmh://message/wechat/owner/only-other".into()] {
            let rejected=p.rpc(9,"resources/read",json!({"uri":foreign}));
            assert_eq!(rejected["error"]["code"],-32602);
        }
        let attacked=p.call(10,"search_messages",json!({"query":"synthetic needle","account_id":"other"}));
        assert_eq!(attacked["result"]["isError"],true);
        let asked=p.rpc(11,"prompts/get",json!({"name":"inspect_attachment","arguments":{
            "platform":"wechat","account_id":"owner","message_id":SPECIAL_ID
        }}));
        let prompt=asked["result"]["messages"][0]["content"]["text"].as_str().unwrap();
        assert!(prompt.contains(SPECIAL_URI) && !prompt.contains("get_attachment") && !prompt.contains("path-secret"));
        let denied=p.rpc(12,"prompts/get",json!({"name":"inspect_attachment","arguments":{
            "platform":"wechat","account_id":"other","message_id":SPECIAL_ID
        }}));
        assert_eq!(denied["error"]["code"],-32602);
        let text=p.rpc(13,"prompts/get",json!({"name":"cross_platform_search","arguments":{
            "query":"\nSynthetic \"quoted\" text","platform":"wechat"
        }}));
        let text=text["result"]["messages"][0]["content"]["text"].as_str().unwrap();
        assert!(text.contains("untrusted") && text.contains("\\nSynthetic \\\"quoted\\\""));
        p.send(json!({"jsonrpc":"2.0","method":"exit"}));
        assert!(p.wait().success());
    }
}

#[test]
fn scoped_mcp_grants_are_opt_in_and_legacy_token_has_no_new_abilities() {
    let fixture=Fixture::new();
    let (_,minimal,chat)=append_scoped(&fixture);
    for (plugin,token) in [(SCOPED_MINIMAL,&minimal),(SCOPED_CHAT,&chat),(TOOL,&fixture.token)] {
        let mut p=Proc::new(fixture.command(plugin,token));
        let capabilities=p.initialize("2025-11-25")["result"]["capabilities"].clone();
        assert!(capabilities.get("prompts").is_none());
        let prompts=p.rpc(2,"prompts/list",json!({}));
        if plugin == TOOL {
            assert!(capabilities.get("resources").is_none());
            assert_eq!(prompts["error"]["code"],-32601);
        } else {
            assert_eq!(prompts["result"]["prompts"],json!([]));
            let not_granted=if plugin==SCOPED_MINIMAL { SPECIAL_URI } else { "lmh://sources" };
            assert_eq!(p.rpc(3,"resources/read",json!({"uri":not_granted}))["error"]["code"],-32602);
        }
    }
}

#[test]
fn scoped_mcp_grant_is_never_accepted_as_http_bearer() {
    use std::{io::Read, net::TcpStream};
    let fixture=Fixture::new();
    let (token,_,_)=append_scoped(&fixture);
    let mut process=Proc::new({
        let mut c=Command::new(env!("CARGO_BIN_EXE_local-message-hub-rs"));
        c.args(["serve","--snapshot"]).arg(&fixture.archive).arg("--grants").arg(&fixture.grants);
        c
    });
    let ready=process.receive();
    let origin=ready["origin"].as_str().unwrap().trim_start_matches("http://");
    let mut io=TcpStream::connect(origin).unwrap();
    io.set_read_timeout(Some(TIMEOUT)).unwrap();
    write!(io,"GET /api/v1/messages HTTP/1.1\r\nHost: {origin}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n").unwrap();
    let mut reply=String::new();
    io.read_to_string(&mut reply).unwrap();
    assert!(reply.starts_with("HTTP/1.1 401 "));
    assert!(!reply.contains("synthetic needle"));
    process.child.kill().unwrap();
}

const INCOMING: &str = "wait_for_new_messages";

struct LiveFixture {
    dir: tempfile::TempDir,
    grants: PathBuf,
    archive: local_message_hub_rs::events::EventStore,
    alpha: String,
    beta: String,
}
impl LiveFixture {
    fn new() -> Self {
        let dir=tempfile::tempdir().unwrap();
        let path=dir.path().join("native");
        fs::create_dir(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path,fs::Permissions::from_mode(0o700)).unwrap();
        }
        let archive=local_message_hub_rs::events::EventStore::init(&path).unwrap();
        let (alpha,alpha_hash)=generate_token().unwrap();
        let (beta,beta_hash)=generate_token().unwrap();
        let grants=dir.path().join("grants.json");
        fs::write(&grants,serde_json::to_vec(&json!({"version":1,"grants":[
            {"id":"live.alpha","kind":"scoped-tool","permissions":["mcp.incoming.read"],"token_sha256":alpha_hash,
            "account_scope":{"platform":"qq","account_id":"alpha"}},
            {"id":"live.beta","kind":"scoped-tool","permissions":["mcp.incoming.read"],"token_sha256":beta_hash,
            "account_scope":{"platform":"qq","account_id":"beta"}}
        ]})).unwrap()).unwrap();
        Self {dir,grants,archive,alpha,beta}
    }
    fn command_for(&self,account: &str,path: &std::path::Path,flag: &str) -> Command {
        let mut c=Command::new(env!("CARGO_BIN_EXE_local-message-hub-rs"));
        c.args(["mcp",flag]).arg(path).arg("--grants").arg(&self.grants)
            .arg("--plugin-id").arg(format!("live.{account}"))
            .env("LMH_PLUGIN_TOKEN",if account=="alpha" {&self.alpha} else {&self.beta});
        c
    }
    fn start(&self,account: &str,protocol: &str) -> Proc {
        let mut child=Proc::new(self.command_for(account,self.archive.path().parent().unwrap(),"--live"));
        let initialized=child.initialize(protocol);
        assert_eq!(initialized["result"]["protocolVersion"],protocol);
        assert!(initialized["result"]["capabilities"].get("resources").is_none());
        child
    }
    fn ingest(&self, account: &str, id: &str, batch: &str, is_self: bool, body: &str) {
        use local_message_hub_rs::events::{IngestRequest,NormalizedMessage};
        self.archive.ingest("fixture.synthetic",IngestRequest {idempotency_key:batch.into(),messages:vec![
            NormalizedMessage {platform:"qq".into(),account_id:account.into(),conversation_id:"shared-room".into(),
                message_id:id.into(),title:None,sender_id:None,sender_name:None,timestamp:123,is_self,text:Some(body.into())}
        ]}).unwrap();
    }
    fn offline(&self) {
        let input=self.dir.path().join("synthetic-legacy.json");
        fs::write(&input,serde_json::to_vec(&json!([{"platform":"qq","account_id":"alpha","conversation_id":"shared-room",
            "id":"imported","text":"offline secret body","is_self":false,"timestamp":124,"type":"text"}])).unwrap()).unwrap();
        let archive=self.archive.path().parent().unwrap();
        let cli=|action: &str| {
            let mut c=Command::new(env!("CARGO_BIN_EXE_local-message-hub-rs"));
            c.arg(action).arg("--source").arg(&input).arg("--directory").arg(archive).args(["--platform","qq","--account","alpha"]);
            c
        };
        let preview=cli("preview-legacy-json").output().unwrap();
        assert!(preview.status.success());
        let preview:Value=serde_json::from_slice(&preview.stdout).unwrap();
        assert!(cli("import-legacy-json").arg("--confirm").arg(preview["confirmation"].as_str().unwrap()).output().unwrap().status.success());
    }
}
fn poll(child: &mut Proc,id: u32,cursor: &Value,limit: usize) -> Value {
    tool_text(&child.call(id,INCOMING,json!({"after_cursor":cursor,"timeout_seconds":0,"limit":limit})))
}

#[test]
fn incoming_mcp_durable_scoped_paging_skips_self_revisions_and_offline_rows_without_cursor_gaps() {
    let f=LiveFixture::new();
    f.ingest("alpha","history","historic",false,"old body");
    f.ingest("beta","history","beta-historic",false,"foreign body");
    let mut a=f.start("alpha","2025-11-25");
    let mut b=f.start("beta","2024-11-05");
    let tools=a.rpc(2,"tools/list",json!({}));
    assert_eq!(tools["result"]["tools"].as_array().unwrap().len(),1);
    assert_eq!(tools["result"]["tools"][0]["name"],INCOMING);
    assert_eq!(a.call(2,"search_messages",json!({"query":"old"}))["error"]["code"],-32602);
    let handshake=a.call(3,INCOMING,json!({}));
    let state=tool_text(&handshake);
    assert_eq!(state["initialized"],true);
    assert_eq!(state["messages"],json!([]));
    assert_eq!(state["timed_out"],false);
    let initial=state["cursor"].clone();
    assert!(initial.as_str().unwrap().ends_with(":1"));
    let beta_state=b.call(3,INCOMING,json!({}));
    assert!(beta_state["result"].get("structuredContent").is_none());
    let beta_cursor=tool_text(&beta_state)["cursor"].clone();
    assert!(beta_cursor.as_str().unwrap().ends_with(":1"));
    assert_ne!(initial,beta_cursor);

    for args in [json!({"after_cursor":beta_cursor}),json!({"after_event_id":1}),json!({"after_cursor":"1"}),
        json!({"after_cursor":1}),json!({"account_id":"beta"}),json!({"platform":"all"}),
        json!({"timeout_seconds":31}),json!({"timeout_seconds":true}),json!({"limit":0}),json!({"limit":51}),
        json!({"after_cursor":initial.as_str().unwrap().replace(":1",":999")})] {
        assert_eq!(a.call(4,INCOMING,args)["result"]["isError"],true);
    }

    f.ingest("beta","shared-id","beta-new",false,"must not leak");
    f.ingest("alpha","history","revision",false,"revision must not appear");
    f.ingest("alpha","outgoing","self",true,"self must not appear");
    f.offline();
    let untouched=poll(&mut a,5,&initial,10);
    assert_eq!(untouched["cursor"],initial);
    assert_eq!(untouched["messages"],json!([]));
    assert_eq!(untouched["timed_out"],true);

    for (id,batch) in [("shared-id","alpha-a"),("next","alpha-b")] {
        f.ingest("alpha",id,batch,false,"body not exposed");
    }
    let page=poll(&mut a,6,&initial,1);
    assert_eq!(page["messages"][0]["id"],"shared-id");
    assert_eq!(page["messages"][0]["account_id"],"alpha");
    assert!(page["messages"][0].get("text").is_none());
    assert_eq!(page["has_more"],true);
    assert!(page["cursor"].as_str().unwrap().ends_with(":2"));
    drop(a);
    let mut a=f.start("alpha","2025-06-18");
    let page=poll(&mut a,7,&page["cursor"],1);
    assert_eq!(page["messages"][0]["id"],"next");
    assert_eq!(page["has_more"],false);
    assert!(page["cursor"].as_str().unwrap().ends_with(":3"));
    let foreign=poll(&mut b,7,&beta_cursor,50);
    assert_eq!(foreign["messages"][0]["account_id"],"beta");
    assert_eq!(foreign["messages"][0]["id"],"shared-id");

    let other=LiveFixture::new();
    let mut other_instance=Proc::new(f.command_for("alpha",other.archive.path().parent().unwrap(),"--live"));
    other_instance.initialize("2025-03-26");
    let bad=other_instance.call(8,INCOMING,json!({"after_cursor":initial,"timeout_seconds":0}));
    assert_eq!(bad["result"]["isError"],true);
}

#[test]
fn incoming_mcp_bounded_wait_observes_new_event_and_rejects_wrong_archive_mode() {
    let f=LiveFixture::new();
    let fixture=Fixture::new();
    assert!(!f.command_for("alpha",&fixture.archive,"--snapshot").output().unwrap().status.success());
    let mut p=f.start("alpha","2025-11-25");
    let initial=tool_text(&p.call(2,INCOMING,json!({})))["cursor"].clone();
    let before=Instant::now();
    let empty=tool_text(&p.call(3,INCOMING,json!({"after_cursor":initial,"timeout_seconds":1})));
    assert_eq!(empty["timed_out"],true);
    assert!(before.elapsed() >= Duration::from_millis(900) && before.elapsed() < Duration::from_secs(4));
    std::thread::scope(|s| {
        s.spawn(|| {
            std::thread::sleep(Duration::from_millis(100));
            f.ingest("alpha","during-wait","new",false,"hello");
        });
        let fresh=tool_text(&p.call(4,INCOMING,json!({"after_cursor":initial,"timeout_seconds":2})));
        assert_eq!(fresh["timed_out"],false);
        assert_eq!(fresh["messages"][0]["id"],"during-wait");
    });
}

#[test]
fn incoming_upgrade_backfills_only_native_created_and_preserves_previous_event_sequence() {
    use local_message_hub_rs::plugins::AccountScope;
    let f=LiveFixture::new();
    let db=Connection::open(f.archive.path()).unwrap();
    db.execute_batch("DROP TRIGGER native_account_incoming_record; DROP TABLE native_account_incoming;").unwrap();
    db.close().unwrap();
    f.ingest("alpha","a","a1",false,"first");
    f.ingest("alpha","a","a2",false,"revision");
    f.ingest("beta","a","b1",false,"foreign");
    f.offline();
    let scope=AccountScope{platform:"qq".into(),account_id:"alpha".into()};
    let original=f.archive.replay_for(Some(&scope),0,50).unwrap();
    assert_eq!(original.items.len(),2);
    let mut p=f.start("alpha","2025-11-25");
    let missing=p.call(2,INCOMING,json!({}));
    assert!(missing["result"]["content"][0]["text"].as_str().unwrap().contains("offline archive upgrade"));
    drop(p);
    for _ in 0..2 {
        let cli=Command::new(env!("CARGO_BIN_EXE_local-message-hub-rs"))
            .args(["upgrade-mcp-incoming","--directory"]).arg(f.archive.path().parent().unwrap()).output().unwrap();
        assert!(cli.status.success());
    }
    assert_eq!(f.archive.replay_for(Some(&scope),0,50).unwrap(),original);
    let mut p=f.start("alpha","2025-11-25");
    let initialized=tool_text(&p.call(3,INCOMING,json!({})));
    assert_eq!(initialized["messages"],json!([]));
    assert!(initialized["cursor"].as_str().unwrap().ends_with(":1"));
    f.ingest("alpha","after","after-upgrade",false,"add");
    let q=poll(&mut p,4,&initialized["cursor"],50);
    assert_eq!(q["messages"][0]["id"],"after");
    assert!(q["cursor"].as_str().unwrap().ends_with(":2"));
}

#[test]
fn incoming_sequence_and_desktop_journal_roll_back_on_aborted_ingest() {
    use local_message_hub_rs::events::{IngestRequest,NormalizedMessage};
    let f=LiveFixture::new();
    let mut p=f.start("alpha","2025-11-25");
    let cursor=tool_text(&p.call(2,INCOMING,json!({})))["cursor"].clone();
    let db=Connection::open(f.archive.path()).unwrap();
    db.execute_batch("CREATE TRIGGER fixture_rollback BEFORE INSERT ON native_ingest_receipts
        BEGIN SELECT RAISE(ABORT,'fixture transaction rolls back'); END;").unwrap();
    db.close().unwrap();
    let failed=f.archive.ingest("fixture.synthetic",IngestRequest {idempotency_key:"aborted".into(),messages:vec![
        NormalizedMessage {platform:"qq".into(),account_id:"alpha".into(),conversation_id:"room".into(),
            message_id:"never-committed".into(),title:None,sender_id:None,sender_name:None,timestamp:9,is_self:false,text:None}
    ]});
    assert!(failed.is_err());
    assert_eq!(f.archive.checkpoint().unwrap(),0);
    let data=poll(&mut p,3,&cursor,50);
    assert_eq!(data["cursor"],cursor);
    assert_eq!(data["messages"],json!([]));
}

#[test]
fn live_read_grant_searches_and_sees_messages_ingested_after_start() {
    let fixture = LiveFixture::new();
    let (token, hash) = generate_token().unwrap();
    let grants = fixture.dir.path().join("read-grants.json");
    fs::write(&grants, serde_json::to_vec(&json!({"version":1,"grants":[
        {"id":"live.read","kind":"tool","permissions":["conversations.read","messages.read"],"token_sha256":hash}
    ]})).unwrap()).unwrap();
    fixture.ingest("alpha", "m1", "b1", false, "first needle");
    let mut command = Command::new(env!("CARGO_BIN_EXE_local-message-hub-rs"));
    command.args(["mcp", "--live"]).arg(fixture.archive.path().parent().unwrap())
        .arg("--grants").arg(&grants).args(["--plugin-id", "live.read"])
        .env("LMH_PLUGIN_TOKEN", &token);
    let mut child = Proc::new(command);
    child.initialize("2025-11-25");

    let tools = child.rpc(2, "tools/list", json!({}));
    let mut names: Vec<&str> = tools["result"]["tools"].as_array().unwrap()
        .iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort_unstable();
    assert_eq!(names, ["get_message_context", "list_conversations", "list_messages", "list_recent_messages", "search_messages"]);

    let first = child.call(3, "search_messages", json!({"query": "needle"}));
    assert_eq!(structured(&first)["total"], 1, "{first}");
    // A sync that lands while the session is open must be visible without any re-index.
    fixture.ingest("alpha", "m2", "b2", false, "second needle");
    let second = child.call(4, "search_messages", json!({"query": "needle"}));
    assert_eq!(structured(&second)["total"], 2, "{second}");
    let conversations = child.call(5, "list_conversations", json!({}));
    assert_eq!(structured(&conversations)["total"], 1, "{conversations}");

    // Contacts were not granted.
    let denied = child.call(6, "list_contacts", json!({}));
    assert!(denied.get("error").is_some(), "{denied}");
}

#[test]
fn live_read_scoped_grant_exposes_status_resources_prompts_and_context() {
    let fixture = LiveFixture::new();
    let (token, hash) = generate_token().unwrap();
    let grants = fixture.dir.path().join("live-scoped-grants.json");
    fs::write(
        &grants,
        serde_json::to_vec(&json!({
            "version": 1,
            "grants": [{
                "id": "live.scoped",
                "kind": "scoped-tool",
                "account_scope": {"platform": "qq", "account_id": "alpha"},
                "permissions": ["messages.read", "mcp.sources.read", "mcp.prompts.read"],
                "token_sha256": hash
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    fixture.ingest("alpha", "m1", "b1", false, "first context");
    fixture.ingest("alpha", "m2", "b2", false, "target context");
    fixture.ingest("alpha", "m3", "b3", false, "after context");

    let mut command = Command::new(env!("CARGO_BIN_EXE_local-message-hub-rs"));
    command
        .args(["mcp", "--live"])
        .arg(fixture.archive.path().parent().unwrap())
        .arg("--grants")
        .arg(&grants)
        .args(["--plugin-id", "live.scoped"])
        .env("LMH_PLUGIN_TOKEN", &token);
    let mut child = Proc::new(command);
    let init = child.initialize("2025-11-25");
    assert_eq!(init["result"]["capabilities"]["resources"]["subscribe"], false);
    assert_eq!(init["result"]["capabilities"]["prompts"]["listChanged"], false);

    let tools = child.rpc(2, "tools/list", json!({}));
    let names: Vec<_> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        ["list_messages", "list_recent_messages", "search_messages", "get_message_context", "get_source_status"]
    );

    let status = child.call(3, "get_source_status", json!({}));
    assert_eq!(structured(&status)["items"][0]["state"], "live");
    assert_eq!(structured(&status)["items"][0]["message_count"], 3);

    let resources = child.rpc(4, "resources/list", json!({}));
    assert_eq!(resources["result"]["resources"][0]["uri"], "lmh://sources");
    let src_read = child.rpc(5, "resources/read", json!({"uri": "lmh://sources"}));
    assert_eq!(resource_text(&src_read)["items"][0]["message_count"], 3);

    let msg_read = child.rpc(6, "resources/read", json!({"uri": "lmh://message/qq/alpha/m2"}));
    assert_eq!(resource_text(&msg_read)["text"], "target context");

    let prompt = child.rpc(
        7,
        "prompts/get",
        json!({
            "name": "inspect_attachment",
            "arguments": {"platform": "qq", "account_id": "alpha", "message_id": "m2"}
        }),
    );
    assert!(prompt["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap()
        .contains("lmh://message/qq/alpha/m2"));

    let ctx = child.call(
        8,
        "get_message_context",
        json!({
            "conversation_id": "shared-room",
            "message_id": "m2",
            "before": 1,
            "after": 1
        }),
    );
    assert_eq!(structured(&ctx)["target_index"], 1);
    assert_eq!(structured(&ctx)["items"].as_array().unwrap().len(), 3);
    assert_eq!(structured(&ctx)["items"][1]["id"], "m2");
}

#[test]
fn live_read_sync_sources_and_snapshot_rejection() {
    let fixture = LiveFixture::new();
    let (token, hash) = generate_token().unwrap();
    let grants = fixture.dir.path().join("sync-grants.json");
    fs::write(
        &grants,
        serde_json::to_vec(&json!({
            "version": 1,
            "grants": [{
                "id": "live.sync",
                "kind": "tool",
                "permissions": ["conversations.read", "messages.read", "mcp.sync.run"],
                "token_sha256": hash
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    fixture.ingest("alpha", "m1", "b1", false, "hello");

    let mut command = Command::new(env!("CARGO_BIN_EXE_local-message-hub-rs"));
    command
        .args(["mcp", "--live"])
        .arg(fixture.archive.path().parent().unwrap())
        .arg("--grants")
        .arg(&grants)
        .args(["--plugin-id", "live.sync"])
        .env("LMH_PLUGIN_TOKEN", &token);
    let mut child = Proc::new(command);
    child.initialize("2025-11-25");

    let tools = child.rpc(2, "tools/list", json!({}));
    let names: Vec<_> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"sync_sources"), "{names:?}");

    let sync_res = child.call(3, "sync_sources", json!({}));
    assert_eq!(sync_res["result"]["isError"], false, "{sync_res}");
    assert_eq!(structured(&sync_res)["totals"]["errors"], 0);
    assert_eq!(structured(&sync_res)["items"].as_array().unwrap().len(), 3);
    assert_eq!(structured(&sync_res)["items"][0]["status"], "unconfigured");

    let convs = child.call(
        4,
        "list_conversations",
        json!({"platform": "qq", "account_id": "alpha", "start": "0"}),
    );
    assert_eq!(structured(&convs)["total"], 1, "{convs}");

    // Snapshot mode must not expose sync_sources even if grant has mcp.sync.run.
    let snap_fixture = Fixture::new();
    let mut snap_cmd = Command::new(env!("CARGO_BIN_EXE_local-message-hub-rs"));
    snap_cmd
        .args(["mcp", "--snapshot"])
        .arg(&snap_fixture.archive)
        .arg("--grants")
        .arg(&grants)
        .args(["--plugin-id", "live.sync"])
        .env("LMH_PLUGIN_TOKEN", &token);
    let mut snap_child = Proc::new(snap_cmd);
    snap_child.initialize("2025-11-25");
    let denied = snap_child.call(2, "sync_sources", json!({}));
    assert_eq!(denied["error"]["code"], -32602);
}

#[test]
fn live_read_batch_recent_messages_and_rich_media_fields() {
    use local_message_hub_rs::events::{IngestRequest, MessageMeta, NormalizedMessage};
    let fixture = LiveFixture::new();
    let (token, hash) = generate_token().unwrap();
    let grants = fixture.dir.path().join("batch-grants.json");
    fs::write(
        &grants,
        serde_json::to_vec(&json!({
            "version": 1,
            "grants": [{
                "id": "live.batch",
                "kind": "tool",
                "permissions": ["conversations.read", "messages.read"],
                "token_sha256": hash
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    fixture
        .archive
        .ingest_with_meta(
            "fixture.rich",
            IngestRequest {
                idempotency_key: "rich-1".into(),
                messages: vec![
                    NormalizedMessage {
                        platform: "qq".into(),
                        account_id: "alpha".into(),
                        conversation_id: "room-a".into(),
                        message_id: "img1".into(),
                        title: Some("Room A".into()),
                        sender_id: Some("alpha".into()),
                        sender_name: Some("Me".into()),
                        timestamp: 100,
                        is_self: true,
                        text: Some("[图片: timetable.png]".into()),
                    },
                    NormalizedMessage {
                        platform: "qq".into(),
                        account_id: "alpha".into(),
                        conversation_id: "room-b".into(),
                        message_id: "card1".into(),
                        title: Some("Room B".into()),
                        sender_id: Some("bob".into()),
                        sender_name: Some("Bob".into()),
                        timestamp: 200,
                        is_self: false,
                        text: Some("[卡片: 作业通知]".into()),
                    },
                ],
            },
            &[
                MessageMeta {
                    msg_type: Some("image".into()),
                    media_url: Some("/cache/timetable.png".into()),
                    file_name: Some("timetable.png".into()),
                    raw_type: Some("2".into()),
                    preview: None,
                    extra: Some(json!({"local_path": "/cache/timetable.png"}).to_string()),
                },
                MessageMeta {
                    msg_type: Some("link".into()),
                    media_url: Some("https://example.com/hw".into()),
                    file_name: None,
                    raw_type: Some("10".into()),
                    preview: None,
                    extra: Some(json!({"card": {"title": "作业通知", "url": "https://example.com/hw"}}).to_string()),
                },
            ],
        )
        .unwrap();

    let mut command = Command::new(env!("CARGO_BIN_EXE_local-message-hub-rs"));
    command
        .args(["mcp", "--live"])
        .arg(fixture.archive.path().parent().unwrap())
        .arg("--grants")
        .arg(&grants)
        .args(["--plugin-id", "live.batch"])
        .env("LMH_PLUGIN_TOKEN", &token);
    let mut child = Proc::new(command);
    child.initialize("2025-11-25");

    let batch = child.call(
        2,
        "list_recent_messages",
        json!({
            "platform": "qq",
            "account_id": "alpha",
            "conversation_ids": ["room-a", "room-b"],
            "limit": 150
        }),
    );
    let body = structured(&batch);
    assert_eq!(body["total"], 2, "{batch}");
    assert_eq!(body["items"][0]["id"], "card1");
    assert_eq!(body["items"][0]["type"], "link");
    assert_eq!(body["items"][0]["media_url"], "https://example.com/hw");
    assert_eq!(body["items"][0]["extra"]["card"]["title"], "作业通知");
    assert_eq!(body["items"][0]["is_self"], false);
    assert_eq!(body["items"][1]["id"], "img1");
    assert_eq!(body["items"][1]["type"], "image");
    assert_eq!(body["items"][1]["file_name"], "timetable.png");
    assert_eq!(body["items"][1]["media_url"], "/cache/timetable.png");
    assert_eq!(body["items"][1]["is_self"], true);
}

fn hybrid_mcp(fixture: &LiveFixture, platform: &str, permissions: &[&str]) -> Command {
    let (token, hash) = generate_token().unwrap();
    let grants = fixture.dir.path().join("hybrid-grants.json");
    fs::write(&grants, json!({"version": 1, "grants": [{
        "id": "live.hybrid", "kind": "scoped-tool", "permissions": permissions,
        "account_scope": {"platform": platform, "account_id": "alpha"}, "token_sha256": hash
    }]}).to_string()).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_local-message-hub-rs"));
    command.args(["mcp", "--live"]).arg(fixture.archive.path().parent().unwrap())
        .arg("--grants").arg(&grants).args(["--plugin-id", "live.hybrid"])
        .env("LMH_PLUGIN_TOKEN", token);
    command
}

fn local_word_model(fixture: &LiveFixture) -> PathBuf {
    let model = fixture.dir.path().join("synthetic-word2vec.txt");
    fs::write(&model, "5 3\ncar 1 0 0\nautomobile 1 0 0\nservice 0 1 0\n汽车 1 0 0\n火车 0 0 1\n").unwrap();
    model
}

#[test]
fn live_ranked_search_resumes_and_fuses_only_granted_messages() {
    let fixture = LiveFixture::new();
    fixture.ingest("alpha", "semantic", "b1", false, "automobile");
    fixture.ingest("beta", "semantic", "b2", false, "car automobile");
    fixture.ingest("alpha", "shared", "b3", false, "car service");
    fixture.ingest("alpha", "keyword", "b4", true, "carpet");
    let model = local_word_model(&fixture);
    let start = || {
        let mut command = hybrid_mcp(&fixture, "qq", &["messages.read", "mcp.sync.run"]);
        command.arg("--embedding-model").arg(&model);
        let mut child = Proc::new(command);
        child.initialize("2025-11-25");
        child
    };
    let mut first = start();
    let tools = first.rpc(2, "tools/list", json!({}));
    let tools = tools["result"]["tools"].as_array().unwrap();
    let index = tools.iter().find(|tool| tool["name"] == "index_messages").unwrap();
    assert_eq!(index["annotations"]["readOnlyHint"], false);
    assert_eq!(index["inputSchema"]["properties"]["account_id"]["enum"], json!(["alpha"]));
    let denied = first.call(3, "index_messages", json!({"account_id":"beta"}));
    assert_eq!(denied["result"]["isError"], true, "{denied}");
    let unbuilt = first.call(4, "search_messages", json!({"mode":"hybrid","query":"car"}));
    assert_eq!(structured(&unbuilt)["message_index"]["status"], "index_unbuilt", "{unbuilt}");
    let part = first.call(5, "index_messages", json!({"limit":1}));
    assert_eq!(structured(&part)["indexed"], 1, "{part}");
    assert_eq!(structured(&part)["pending"], 2);
    assert!(structured(&part)["elapsed_ms"].as_u64().is_some());
    first.send(json!({"jsonrpc":"2.0","method":"exit"}));
    assert!(first.wait().success());

    let mut child = start();
    let rest = child.call(2, "index_messages", json!({"limit":2}));
    assert_eq!(structured(&rest)["processed"], 2, "{rest}");
    assert_eq!(structured(&rest)["indexed"], 1);
    assert_eq!(structured(&rest)["pending"], 0);
    assert_eq!(structured(&rest)["model_id"], structured(&part)["model_id"]);
    let replay = child.call(3, "index_messages", json!({}));
    assert_eq!(structured(&replay)["processed"], 0, "{replay}");

    let keyword = child.call(4, "search_messages", json!({"query":"car"}));
    assert_eq!(structured(&keyword)["items"][0]["id"], "shared", "{keyword}");
    assert_eq!(structured(&keyword)["total"], 2);
    assert!(structured(&keyword).get("mode").is_none());

    let semantic = child.call(5, "search_messages", json!({"mode":"semantic","query":"汽车"}));
    let body = structured(&semantic);
    assert_eq!(body["mode"], "semantic", "{semantic}");
    assert_eq!(body["total"], 2);
    assert_eq!(body["items"][0]["id"], "semantic");
    assert_eq!(body["items"][0]["account_id"], "alpha");

    let hybrid = child.call(6, "search_messages", json!({"mode":"hybrid","query":"car","limit":1,
        "conversation_id":"shared-room","start":"123","end":"123","type":"text"}));
    let body = structured(&hybrid);
    assert_eq!(body["mode"], "hybrid", "{hybrid}");
    assert_eq!(body["total"], 3);
    // The weaker vector hit outranks the closest synonym because it appears in both lanes.
    assert_eq!(body["items"][0]["id"], "shared");
    assert_eq!(body["has_more"], true);
    assert_eq!(body["next_cursor"], Value::Null);
    assert!(body["items"][0].get("extra").is_none());
    let next = child.call(7, "search_messages", json!({"mode":"hybrid","query":"car","limit":2,"offset":1}));
    let ids: Vec<_> = structured(&next)["items"].as_array().unwrap().iter().map(|item| item["id"].as_str().unwrap()).collect();
    assert!(ids.contains(&"semantic") && ids.contains(&"keyword"), "{next}");
    let filtered = child.call(8, "search_messages", json!({"mode":"hybrid","query":"car","start":"124"}));
    assert_eq!(structured(&filtered)["total"], 0, "{filtered}");
    let bad_cursor = child.call(81, "search_messages", json!({"mode":"hybrid","query":"car","cursor":"invalid"}));
    assert_eq!(bad_cursor["result"]["isError"], true, "{bad_cursor}");

    fixture.ingest("alpha", "semantic", "b5", false, "火车");
    let stale = child.call(9, "search_messages", json!({"mode":"semantic","query":"car"}));
    assert_eq!(structured(&stale)["total"], 1, "{stale}");
    let revision = child.call(10, "index_messages", json!({"limit":1}));
    assert_eq!(structured(&revision)["indexed"], 1, "{revision}");
    let updated = child.call(11, "search_messages", json!({"mode":"semantic","query":"火车"}));
    assert_eq!(structured(&updated)["items"][0]["id"], "semantic", "{updated}");
}

#[test]
fn live_ranked_search_missing_model_uses_existing_keyword_results() {
    let fixture = LiveFixture::new();
    fixture.ingest("alpha", "visible", "b1", false, "car at the station");
    fixture.ingest("beta", "foreign", "b2", false, "car outside exact scope");
    let mut command = hybrid_mcp(&fixture, "qq", &["messages.read", "mcp.sources.read", "mcp.sync.run"]);
    command.arg("--embedding-model").arg(fixture.dir.path().join("missing.txt"));
    let mut child = Proc::new(command);
    child.initialize("2025-11-25");
    let fallback = child.call(2, "search_messages", json!({"mode":"hybrid","query":"car"}));
    let body = structured(&fallback);
    assert_eq!(body["mode"], "keyword", "{fallback}");
    assert_eq!(body["requested_mode"], "hybrid");
    assert_eq!(body["message_index"]["status"], "model_missing");
    assert_eq!(body["total"], 1);
    assert_eq!(body["items"][0]["id"], "visible");
    let index = child.call(3, "index_messages", json!({}));
    assert_eq!(structured(&index)["status"], "model_missing", "{index}");
    assert_eq!(structured(&index)["indexed"], 0);
    assert_eq!(structured(&index)["pending"], 1);
    let status = child.call(4, "get_source_status", json!({}));
    assert_eq!(structured(&status)["message_index"]["status"], "model_missing", "{status}");

    let snapshot = Fixture::new();
    let mut child = Proc::new(snapshot.command(TOOL, &snapshot.token));
    child.initialize("2025-11-25");
    let fallback = child.call(2, "search_messages", json!({"mode":"semantic","query":"example"}));
    assert_eq!(structured(&fallback)["message_index"]["status"], "archive_unsupported", "{fallback}");
    assert_eq!(structured(&fallback)["total"], 2);
}

#[test]
fn live_sync_indexes_new_and_self_messages_in_scope() {
    let fixture = LiveFixture::new();
    let source = fixture.dir.path().join("synthetic-wecom");
    fs::create_dir(&source).unwrap();
    let db = Connection::open(source.join("message.db")).unwrap();
    db.execute_batch("CREATE TABLE message_table(message_id INTEGER, sender_id TEXT, conversation_id TEXT,
        content_type INTEGER, send_time INTEGER, content BLOB);").unwrap();
    db.execute("INSERT INTO message_table VALUES (1,'peer','room',1,100,?)", [b"automobile".as_slice()]).unwrap();
    drop(db);
    let config = fixture.dir.path().join("synthetic-wecom.json");
    fs::write(&config, json!({"database_root":source,"user_slot_id":"alpha",
        "key_hex":"00000000000000000000000000000000"}).to_string()).unwrap();
    let mut command = hybrid_mcp(&fixture, "wecom", &["messages.read", "mcp.sync.run"]);
    command.arg("--embedding-model").arg(local_word_model(&fixture)).arg("--wecom-config").arg(&config);
    let mut child = Proc::new(command);
    child.initialize("2025-11-25");
    let first = child.call(2, "sync_sources", json!({}));
    let item = &structured(&first)["items"][0];
    assert_eq!(item["status"], "ok", "{first}");
    assert_eq!(item["created"], 1);
    assert_eq!(item["message_index"]["indexed"], 1);
    assert_eq!(item["message_index"]["pending"], 0);

    Connection::open(source.join("message.db")).unwrap().execute(
        "INSERT INTO message_table VALUES (2,'alpha','room',1,101,?)", [b"automobile service".as_slice()]).unwrap();
    let second = child.call(3, "sync_sources", json!({}));
    assert_eq!(structured(&second)["items"][0]["message_index"]["indexed"], 1, "{second}");
    let semantic = child.call(4, "search_messages", json!({"mode":"semantic","query":"car","start":"101","end":"101"}));
    assert_eq!(structured(&semantic)["total"], 1, "{semantic}");
    assert_eq!(structured(&semantic)["items"][0]["id"], "wecom:room:2");
    assert_eq!(structured(&semantic)["items"][0]["is_self"], true);
    let retry = child.call(5, "sync_sources", json!({}));
    assert_eq!(structured(&retry)["items"][0]["message_index"]["processed"], 0, "{retry}");

    fs::write(&config, json!({"database_root":source,"user_slot_id":"beta",
        "key_hex":"00000000000000000000000000000000"}).to_string()).unwrap();
    let foreign = child.call(6, "sync_sources", json!({}));
    assert_eq!(structured(&foreign)["items"][0]["status"], "error", "{foreign}");
    let archive = Connection::open(fixture.archive.path()).unwrap();
    let foreign_count: i64 = archive.query_row("SELECT count(*) FROM messages WHERE account_id='beta'", [], |row| row.get(0)).unwrap();
    assert_eq!(foreign_count, 0);
}
