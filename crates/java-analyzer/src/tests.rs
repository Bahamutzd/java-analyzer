//! 端到端测试：在进程内启动服务器，经内存通道走完整的
//! initialize → didOpen → 各请求 → shutdown → exit 流程。
//!
//! 这些测试不依赖 JDK：只用到工作区自己的类型。

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use lsp_server::{Connection, Message, Notification, Request, RequestId, Response};
use lsp_types::{notification::Notification as _, request::Request as _, Url};
use serde_json::{json, Value};

const TIMEOUT: Duration = Duration::from_secs(60);

/// 轮询异步导入的结果最多等这么久：CI 上并行的测试同时加载 JDK 时，导入会慢得多。
const IMPORT_TIMEOUT: Duration = Duration::from_secs(180);

/// 轮询到 [`IMPORT_TIMEOUT`] 为止，每轮由调用方自己休眠。
fn polling() -> impl Iterator<Item = ()> {
    let deadline = Instant::now() + IMPORT_TIMEOUT;
    std::iter::from_fn(move || (Instant::now() < deadline).then_some(()))
}

/// 每个测试一个独立的临时工程目录，结束时删除。
struct TempProject {
    root: PathBuf,
}

impl TempProject {
    fn new(files: &[(&str, &str)]) -> TempProject {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "java-analyzer-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        for (path, text) in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        // 临时目录可能是符号链接（macOS 的 /var → /private/var）：统一成规范路径（Windows 上不带 `\\?\` 前缀）
        TempProject {
            root: project_model::canonicalize(&root).unwrap(),
        }
    }

    /// `relative` 用 `/` 分隔；拼出来的路径用平台的分隔符，和服务器给出的路径逐字一致
    fn path(&self, relative: &str) -> PathBuf {
        relative
            .split('/')
            .fold(self.root.clone(), |path, part| path.join(part))
    }

    fn url(&self, relative: &str) -> Url {
        Url::from_file_path(self.path(relative)).unwrap()
    }
}

impl Drop for TempProject {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct Client {
    connection: Connection,
    server: Option<JoinHandle<anyhow::Result<()>>>,
    next_id: i32,
    /// 等待响应期间收到的通知
    notifications: Vec<Notification>,
}

impl Client {
    fn start(root: &Path, capabilities: Value) -> Client {
        Client::start_with_options(root, capabilities, Value::Null)
    }

    fn start_with_options(root: &Path, capabilities: Value, options: Value) -> Client {
        Client::start_with_locale(root, capabilities, options, None)
    }

    /// `locale`：`initialize` 里客户端声明的界面语言。
    fn start_with_locale(
        root: &Path,
        capabilities: Value,
        options: Value,
        locale: Option<&str>,
    ) -> Client {
        let (server_side, client_side) = Connection::memory();
        let server = std::thread::spawn(move || crate::serve(server_side));
        let mut client = Client {
            connection: client_side,
            server: Some(server),
            next_id: 0,
            notifications: Vec::new(),
        };
        let result = client.request_raw(
            "initialize",
            json!({
                "processId": null,
                "rootUri": Url::from_file_path(root).unwrap(),
                "capabilities": capabilities,
                "initializationOptions": options,
                "locale": locale,
            }),
        );
        assert_eq!(result["serverInfo"]["name"], "java-analyzer");
        assert!(result["capabilities"]["completionProvider"].is_object());
        assert_eq!(result["capabilities"]["typeHierarchyProvider"], true);
        for method in [
            "java-analyzer/classFile",
            "java-analyzer/projectClasspath",
            "java-analyzer/springBeanMarkers",
            "java-analyzer/sourceOrigin",
            "java-analyzer/attachSources",
            "java-analyzer/extractInterfaceInfo",
            "java-analyzer/extractInterface",
        ] {
            assert_eq!(result["capabilities"]["experimental"][method], true);
        }
        client.notify_raw("initialized", json!({}));
        client
    }

    fn notify_raw(&self, method: &str, params: Value) {
        self.connection
            .sender
            .send(Message::Notification(Notification {
                method: method.to_owned(),
                params,
            }))
            .unwrap();
    }

    fn send_request(&mut self, method: &str, params: Value) -> RequestId {
        self.next_id += 1;
        let id = RequestId::from(self.next_id);
        self.connection
            .sender
            .send(Message::Request(Request {
                id: id.clone(),
                method: method.to_owned(),
                params,
            }))
            .unwrap();
        id
    }

    /// 等到指定请求的响应。期间服务器发来的请求一律回复成功，通知先存起来。
    fn wait_response(&mut self, id: &RequestId) -> Response {
        loop {
            let message = self
                .connection
                .receiver
                .recv_timeout(TIMEOUT)
                .expect("等待服务器响应超时");
            match message {
                Message::Response(response) if response.id == *id => return response,
                Message::Response(_) => {}
                Message::Request(request) => {
                    self.connection
                        .sender
                        .send(Message::Response(Response::new_ok(request.id, Value::Null)))
                        .unwrap();
                }
                Message::Notification(notification) => self.notifications.push(notification),
            }
        }
    }

    /// 发请求并取结果。服务器因并发的编辑回复 `ContentModified` 时按协议重发。
    fn request_raw(&mut self, method: &str, params: Value) -> Value {
        for _ in 0..20 {
            let id = self.send_request(method, params.clone());
            let response = self.wait_response(&id);
            match response.error {
                None => return response.result.unwrap_or(Value::Null),
                Some(err) if err.code == lsp_server::ErrorCode::ContentModified as i32 => continue,
                Some(err) => panic!("{method} 失败: {err:?}"),
            }
        }
        panic!("{method} 反复被取消");
    }

    fn open(&self, url: &Url, text: &str) {
        self.notify_raw(
            lsp_types::notification::DidOpenTextDocument::METHOD,
            json!({ "textDocument": { "uri": url, "languageId": "java", "version": 1, "text": text } }),
        );
    }

    /// 等到一条满足条件的通知（先看已经存下来的）。
    fn wait_notification(&mut self, method: &str, accept: impl Fn(&Value) -> bool) -> Value {
        if let Some(idx) = self
            .notifications
            .iter()
            .position(|n| n.method == method && accept(&n.params))
        {
            return self.notifications.remove(idx).params;
        }
        loop {
            let message = self
                .connection
                .receiver
                .recv_timeout(TIMEOUT)
                .unwrap_or_else(|_| panic!("等待通知 {method} 超时"));
            match message {
                Message::Notification(n) if n.method == method && accept(&n.params) => {
                    return n.params;
                }
                Message::Notification(n) => self.notifications.push(n),
                Message::Request(request) => {
                    self.connection
                        .sender
                        .send(Message::Response(Response::new_ok(request.id, Value::Null)))
                        .unwrap();
                }
                Message::Response(_) => {}
            }
        }
    }

    /// 等到服务器发来指定方法的请求（回复成功），返回它的参数。
    fn wait_server_request(&mut self, method: &str) -> Value {
        loop {
            let message = self
                .connection
                .receiver
                .recv_timeout(TIMEOUT)
                .unwrap_or_else(|_| panic!("等待服务器请求 {method} 超时"));
            match message {
                Message::Request(request) => {
                    self.connection
                        .sender
                        .send(Message::Response(Response::new_ok(
                            request.id,
                            json!({ "applied": true }),
                        )))
                        .unwrap();
                    if request.method == method {
                        return request.params;
                    }
                }
                Message::Notification(n) => self.notifications.push(n),
                Message::Response(_) => {}
            }
        }
    }

    fn shutdown(mut self) {
        let result = self.request_raw(lsp_types::request::Shutdown::METHOD, Value::Null);
        assert!(result.is_null());
        self.notify_raw(lsp_types::notification::Exit::METHOD, Value::Null);
        let server = self.server.take().unwrap();
        server
            .join()
            .expect("服务器线程 panic")
            .expect("服务器以错误退出");
    }
}

/// `text` 里 `needle` 第 `nth` 次出现处的 LSP 位置（再向右偏移 `delta` 列）。
fn position_of(text: &str, needle: &str, nth: usize, delta: u32) -> Value {
    let (offset, _) = text.match_indices(needle).nth(nth).expect("找不到标记");
    let line = text[..offset].matches('\n').count();
    let line_start = text[..offset].rfind('\n').map_or(0, |i| i + 1);
    let character = text[line_start..offset].encode_utf16().count() as u32 + delta;
    json!({ "line": line, "character": character })
}

const MANUAL_CONFIG: &str = "[[module]]\nname = \"app\"\nsources = [\"src\"]\n";

const GREETER: &str = "package app;\n\npublic class Greeter {\n    private final String name;\n\n    public Greeter(String name) {\n        this.name = name;\n    }\n\n    /** Says hello. */\n    public String greet() {\n        return name;\n    }\n}\n";

const MAIN: &str = "package app;\n\npublic class Main {\n    void run() {\n        Greeter greeter = new Greeter(\"x\");\n        greeter.greet();\n    }\n}\n";

fn manual_project() -> TempProject {
    TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
    ])
}

/// 工程导入是异步的：反复请求直到另一个文件里的类能被找到。
fn wait_until_loaded(client: &mut Client, project: &TempProject) {
    let params = json!({
        "textDocument": { "uri": project.url("src/app/Main.java") },
        "position": position_of(MAIN, "Greeter greeter", 0, 1),
    });
    for () in polling() {
        let result = client.request_raw("textDocument/definition", params.clone());
        if result
            .as_array()
            .is_some_and(|locations| !locations.is_empty())
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("工程迟迟没有导入完成");
}

#[test]
fn full_session_with_manual_project() {
    let project = manual_project();
    let mut client = Client::start(&project.root, json!({}));
    let main_url = project.url("src/app/Main.java");
    client.open(&main_url, MAIN);
    wait_until_loaded(&mut client, &project);

    // 跳转到另一个文件里的方法
    let result = client.request_raw(
        "textDocument/definition",
        json!({
            "textDocument": { "uri": main_url },
            "position": position_of(MAIN, "greet()", 0, 1),
        }),
    );
    let location = &result.as_array().unwrap()[0];
    assert_eq!(location["uri"], json!(project.url("src/app/Greeter.java")));
    assert_eq!(
        location["range"]["start"],
        position_of(GREETER, "greet()", 0, 0)
    );

    // 悬停：签名 + 文档
    let hover = client.request_raw(
        "textDocument/hover",
        json!({
            "textDocument": { "uri": main_url },
            "position": position_of(MAIN, "greet()", 0, 1),
        }),
    );
    let markdown = hover["contents"]["value"].as_str().unwrap();
    assert!(markdown.contains("greet()"), "{markdown}");
    assert!(markdown.contains("Says hello."), "{markdown}");

    // 成员补全
    let completion = client.request_raw(
        "textDocument/completion",
        json!({
            "textDocument": { "uri": main_url },
            "position": position_of(MAIN, "greeter.greet", 0, 8),
        }),
    );
    let labels: Vec<&str> = completion["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["label"].as_str())
        .collect();
    assert!(labels.contains(&"greet"), "{labels:?}");
    assert!(
        !labels.contains(&"name"),
        "私有字段在别的类里不可见: {labels:?}"
    );

    // 查找引用（含声明）跨文件
    let references = client.request_raw(
        "textDocument/references",
        json!({
            "textDocument": { "uri": main_url },
            "position": position_of(MAIN, "greet()", 0, 1),
            "context": { "includeDeclaration": true },
        }),
    );
    assert_eq!(references.as_array().unwrap().len(), 2);

    // 文档符号（客户端未声明层级支持时是扁平列表）
    let symbols = client.request_raw(
        "textDocument/documentSymbol",
        json!({ "textDocument": { "uri": main_url } }),
    );
    let names: Vec<&str> = symbols
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    assert_eq!(names, ["Main", "run"]);

    // 工作区符号
    let symbols = client.request_raw("workspace/symbol", json!({ "query": "Greet" }));
    assert!(symbols
        .as_array()
        .unwrap()
        .iter()
        .any(|symbol| symbol["name"] == "Greeter"));

    // 重命名方法：声明和另一个文件里的调用一起改
    let edit = client.request_raw(
        "textDocument/rename",
        json!({
            "textDocument": { "uri": main_url },
            "position": position_of(MAIN, "greet()", 0, 1),
            "newName": "hello",
        }),
    );
    let changes = edit["changes"].as_object().expect("应当返回 changes");
    assert_eq!(changes.len(), 2, "{edit}");
    assert!(changes.values().all(|edits| edits[0]["newText"] == "hello"));

    // 名字不合法时以错误回复，消息给用户看
    let id = client.send_request(
        "textDocument/rename",
        json!({
            "textDocument": { "uri": main_url },
            "position": position_of(MAIN, "greet()", 0, 1),
            "newName": "class",
        }),
    );
    let response = client.wait_response(&id);
    assert_eq!(
        response.error.map(|e| e.code),
        Some(lsp_server::ErrorCode::RequestFailed as i32)
    );

    // 格式化：已经规整的文件没有改动
    let edits = client.request_raw(
        "textDocument/formatting",
        json!({
            "textDocument": { "uri": main_url },
            "options": { "tabSize": 4, "insertSpaces": true },
        }),
    );
    assert!(edits.as_array().unwrap().is_empty(), "{edits}");

    // 代码操作：在类体里至少能生成 toString()
    let actions = client.request_raw(
        "textDocument/codeAction",
        json!({
            "textDocument": { "uri": main_url },
            "range": { "start": position_of(MAIN, "void run", 0, 0), "end": position_of(MAIN, "void run", 0, 0) },
            "context": { "diagnostics": [] },
        }),
    );
    let titles: Vec<&str> = actions
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["title"].as_str())
        .collect();
    assert!(titles.contains(&"Generate toString()"), "{titles:?}");

    // 不支持的请求得到 MethodNotFound，而不是没有回应
    let id = client.send_request("textDocument/moniker", json!({}));
    let response = client.wait_response(&id);
    assert_eq!(
        response.error.map(|e| e.code),
        Some(lsp_server::ErrorCode::MethodNotFound as i32)
    );

    client.shutdown();
}

#[test]
fn incremental_edits_and_pushed_diagnostics() {
    let project = manual_project();
    // 没有声明 pull 诊断能力：服务器应当主动推送
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Main.java");
    client.open(&url, MAIN);

    let clean = client.wait_notification("textDocument/publishDiagnostics", |params| {
        params["uri"] == json!(url)
    });
    let syntax_errors = |params: &Value| {
        params["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["code"] == "syntax-error")
            .count()
    };
    assert_eq!(syntax_errors(&clean), 0);

    // 增量编辑：删掉 `greeter.greet();` 末尾的分号
    let semicolon = position_of(MAIN, "greet();", 0, 7);
    let after = json!({ "line": semicolon["line"], "character": semicolon["character"].as_u64().unwrap() + 1 });
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": url, "version": 2 },
            "contentChanges": [{ "range": { "start": semicolon, "end": after }, "text": "" }],
        }),
    );
    let broken = client.wait_notification("textDocument/publishDiagnostics", |params| {
        params["uri"] == json!(url) && params["version"] == 2
    });
    assert!(syntax_errors(&broken) > 0, "{broken}");

    // 再补回去：错误消失
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": url, "version": 3 },
            "contentChanges": [{ "range": { "start": semicolon, "end": semicolon }, "text": ";" }],
        }),
    );
    let fixed = client.wait_notification("textDocument/publishDiagnostics", |params| {
        params["uri"] == json!(url) && params["version"] == 3
    });
    assert_eq!(syntax_errors(&fixed), 0, "{fixed}");

    // 关闭文件时清空它的诊断
    client.notify_raw(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": url } }),
    );
    let cleared = client.wait_notification("textDocument/publishDiagnostics", |params| {
        params["uri"] == json!(url) && params["version"].is_null()
    });
    assert!(cleared["diagnostics"].as_array().unwrap().is_empty());

    client.shutdown();
}

#[test]
fn pull_diagnostics_and_semantic_token_delta() {
    let project = manual_project();
    let capabilities = json!({
        "general": { "positionEncodings": ["utf-8", "utf-16"] },
        "textDocument": { "diagnostic": {} },
    });
    let mut client = Client::start(&project.root, capabilities);
    let url = project.url("src/app/Main.java");
    client.open(&url, MAIN);
    wait_until_loaded(&mut client, &project);

    let report = client.request_raw(
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": url } }),
    );
    assert_eq!(report["kind"], "full");
    assert!(report["items"].is_array());

    let full = client.request_raw(
        "textDocument/semanticTokens/full",
        json!({ "textDocument": { "uri": url } }),
    );
    let result_id = full["resultId"].as_str().unwrap().to_owned();
    assert!(!full["data"].as_array().unwrap().is_empty());

    // 文本没变：增量为空
    let delta = client.request_raw(
        "textDocument/semanticTokens/full/delta",
        json!({ "textDocument": { "uri": url }, "previousResultId": result_id }),
    );
    assert!(delta["edits"].as_array().unwrap().is_empty(), "{delta}");

    // 过期的 result id：退回全量
    let stale = client.request_raw(
        "textDocument/semanticTokens/full/delta",
        json!({ "textDocument": { "uri": url }, "previousResultId": "no-such-id" }),
    );
    assert!(stale["data"].is_array(), "{stale}");

    client.shutdown();
}

/// 规范里的键是 `workspace.diagnostics`（复数）：导入完成后请客户端重新拉取诊断。
#[test]
fn import_asks_client_to_pull_diagnostics_again() {
    let project = manual_project();
    let capabilities = json!({
        "textDocument": { "diagnostic": {} },
        "workspace": { "diagnostics": { "refreshSupport": true } },
    });
    let mut client = Client::start(&project.root, capabilities);
    let url = project.url("src/app/Main.java");
    client.open(&url, MAIN);
    client.wait_server_request("workspace/diagnostic/refresh");
    wait_until_loaded(&mut client, &project);
    client.shutdown();
}

#[test]
fn workspace_diagnostics_cover_closed_files() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        (
            "src/app/Broken.java",
            "package app;\n\nclass Broken {\n    int x = \"s\";\n}\n",
        ),
    ]);
    let capabilities = json!({
        "general": { "positionEncodings": ["utf-8", "utf-16"] },
        "textDocument": { "diagnostic": {} },
        "workspace": { "diagnostic": { "refreshSupport": false } },
    });
    let mut client = Client::start(&project.root, capabilities);
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);
    let broken = project.url("src/app/Broken.java");

    let report = client.request_raw("workspace/diagnostic", json!({ "previousResultIds": [] }));
    let items = report["items"].as_array().unwrap();
    let entry = items
        .iter()
        .find(|i| i["uri"] == broken.as_str())
        .unwrap_or_else(|| panic!("没有打开的文件也要有诊断: {report}"));
    assert_eq!(entry["kind"], "full");
    assert!(!entry["items"].as_array().unwrap().is_empty(), "{entry}");
    // 没有问题的文件不出现
    assert!(
        !items
            .iter()
            .any(|i| i["uri"] == project.url("src/app/Main.java").as_str()),
        "{report}"
    );

    // 带上次的 result id 再问：没有变化
    let result_id = entry["resultId"].clone();
    let again = client.request_raw(
        "workspace/diagnostic",
        json!({ "previousResultIds": [{ "uri": broken, "value": result_id }] }),
    );
    let entry = again["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["uri"] == broken.as_str())
        .unwrap();
    assert_eq!(entry["kind"], "unchanged", "{again}");

    client.shutdown();
}

#[test]
fn maven_project_layout_is_recognized() {
    let pom = "<project>\n  <modelVersion>4.0.0</modelVersion>\n  <groupId>g</groupId>\n  <artifactId>a</artifactId>\n  <version>1</version>\n</project>\n";
    let project = TempProject::new(&[
        ("pom.xml", pom),
        ("src/main/java/app/Greeter.java", GREETER),
        ("src/main/java/app/Main.java", MAIN),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/main/java/app/Main.java");
    client.open(&url, MAIN);

    // 另一个文件没有被打开过：能跳过去说明源码根是从 POM 的约定里识别出来的
    let params = json!({
        "textDocument": { "uri": url },
        "position": position_of(MAIN, "Greeter greeter", 0, 1),
    });
    let mut found = Value::Null;
    for () in polling() {
        found = client.request_raw("textDocument/definition", params.clone());
        if found
            .as_array()
            .is_some_and(|locations| !locations.is_empty())
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        found[0]["uri"],
        json!(project.url("src/main/java/app/Greeter.java")),
        "{found}"
    );
    client.shutdown();
}

/// 工作区根目录的 POM 只聚合了一部分子目录：旁边没列进 reactor 的独立 Maven 工程也要导入，
/// 否则那个工程里的类跳不过去（根 POM 旁边摆着几个独立工程的历史仓库里很常见）。
#[test]
fn maven_subproject_beside_the_reactor_root_is_imported() {
    let aggregator = "<project>\n  <modelVersion>4.0.0</modelVersion>\n  <groupId>g</groupId>\n  <artifactId>root</artifactId>\n  <version>1</version>\n  <packaging>pom</packaging>\n  <modules>\n    <module>lib</module>\n  </modules>\n</project>\n";
    let subproject = "<project>\n  <modelVersion>4.0.0</modelVersion>\n  <groupId>other</groupId>\n  <artifactId>extra</artifactId>\n  <version>1</version>\n</project>\n";
    let project = TempProject::new(&[
        ("pom.xml", aggregator),
        ("lib/pom.xml", subproject),
        ("extra/pom.xml", subproject),
        ("extra/src/main/java/app/Greeter.java", GREETER),
        ("extra/src/main/java/app/Main.java", MAIN),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("extra/src/main/java/app/Main.java");
    client.open(&url, MAIN);

    // 目标文件从没打开过：能跳过去说明 `extra` 作为工程导入了，它的源码根落到了模块上
    let params = json!({
        "textDocument": { "uri": url },
        "position": position_of(MAIN, "Greeter greeter", 0, 1),
    });
    let mut found = Value::Null;
    for () in polling() {
        found = client.request_raw("textDocument/definition", params.clone());
        if found
            .as_array()
            .is_some_and(|locations| !locations.is_empty())
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        found[0]["uri"],
        json!(project.url("extra/src/main/java/app/Greeter.java")),
        "{found}"
    );
    client.shutdown();
}

/// 声明了 GBK 编码的模块：没打开的 GBK 源文件按 GBK 解码，按 UTF-8 存的文件照样按 UTF-8 读，
/// 位置和编辑器里看到的一致。
#[test]
fn closed_files_are_decoded_with_the_module_encoding() {
    let pom = "<project>\n  <modelVersion>4.0.0</modelVersion>\n  <groupId>g</groupId>\n  <artifactId>a</artifactId>\n  <version>1</version>\n  <properties>\n    <project.build.sourceEncoding>GBK</project.build.sourceEncoding>\n  </properties>\n</project>\n";
    let gbk_text = "package app;\n\npublic class Greeter {\n    /* 问候一下 */ public String greet() {\n        return \"你好\";\n    }\n}\n";
    let utf8_text =
        "package app;\n\npublic class Helper {\n    /* 帮忙 */ public void help() {}\n}\n";
    let main = "package app;\n\npublic class Main {\n    void run() {\n        new Greeter().greet();\n        new Helper().help();\n    }\n}\n";
    let project = TempProject::new(&[
        ("pom.xml", pom),
        ("src/main/java/app/Greeter.java", ""),
        ("src/main/java/app/Helper.java", utf8_text),
        ("src/main/java/app/Main.java", main),
    ]);
    let gbk = vfs::encoding_for_label("GBK").unwrap();
    let (gbk_bytes, _, _) = gbk.encode(gbk_text);
    std::fs::write(project.path("src/main/java/app/Greeter.java"), &gbk_bytes).unwrap();

    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/main/java/app/Main.java");
    client.open(&url, main);
    let definition = |client: &mut Client, needle: &str| {
        let params = json!({
            "textDocument": { "uri": url },
            "position": position_of(main, needle, 0, 1),
        });
        for () in polling() {
            let found = client.request_raw("textDocument/definition", params.clone());
            if found.as_array().is_some_and(|l| !l.is_empty()) {
                return found[0].clone();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("找不到 {needle} 的定义");
    };

    let location = definition(&mut client, "greet()");
    assert_eq!(
        location["uri"],
        json!(project.url("src/main/java/app/Greeter.java"))
    );
    assert_eq!(
        location["range"]["start"],
        position_of(gbk_text, "greet()", 0, 0)
    );
    let location = definition(&mut client, "help()");
    assert_eq!(
        location["range"]["start"],
        position_of(utf8_text, "help()", 0, 0)
    );
    client.shutdown();
}

/// `java-analyzer/projectClasspath`：Maven 多模块工程的运行 / 测试类路径，和调试器算的一致。
/// 请求在导入完成前就发出：服务器等导入完再回复，不返回空结果。
#[test]
fn project_classpath_of_maven_modules() {
    let root_pom = "<project><modelVersion>4.0.0</modelVersion><groupId>g</groupId>\
        <artifactId>parent</artifactId><version>1</version><packaging>pom</packaging>\
        <modules><module>core</module><module>app</module></modules></project>";
    let core_pom = "<project><modelVersion>4.0.0</modelVersion><groupId>g</groupId>\
        <artifactId>core</artifactId><version>1</version></project>";
    let app_pom = "<project><modelVersion>4.0.0</modelVersion><groupId>g</groupId>\
        <artifactId>app</artifactId><version>1</version>\
        <properties><project.build.sourceEncoding>UTF-8</project.build.sourceEncoding></properties>\
        <dependencies>\
        <dependency><groupId>g</groupId><artifactId>core</artifactId><version>1</version></dependency>\
        <dependency><groupId>g</groupId><artifactId>core</artifactId><version>1</version>\
        <type>test-jar</type><scope>test</scope></dependency>\
        </dependencies></project>";
    let main =
        "package demo;\n\npublic class Main {\n    public static void main(String[] args) {}\n}\n";
    let main_test = "package demo;\n\nclass MainTest {}\n";
    let project = TempProject::new(&[
        ("pom.xml", root_pom),
        ("core/pom.xml", core_pom),
        ("app/pom.xml", app_pom),
        ("app/src/main/java/demo/Main.java", main),
        ("app/src/test/java/demo/MainTest.java", main_test),
        ("app/target/classes/demo/Main.class", ""),
        ("app/target/test-classes/demo/MainTest.class", ""),
        ("core/target/classes/.keep", ""),
        ("core/target/test-classes/.keep", ""),
    ]);
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "maven": { "useCli": false } }),
    );
    let strings = |paths: &[&str]| -> Value {
        json!(paths
            .iter()
            .map(|p| project.path(p).to_string_lossy().into_owned())
            .collect::<Vec<_>>())
    };

    let runtime = client.request_raw(
        "java-analyzer/projectClasspath",
        json!({ "uri": project.url("app/src/main/java/demo/Main.java") }),
    );
    assert_eq!(runtime["scope"], "runtime", "{runtime}");
    assert_eq!(runtime["module"], "app");
    assert_eq!(
        runtime["projectRoot"],
        project.path("app").to_string_lossy().as_ref()
    );
    assert_eq!(
        runtime["classPaths"],
        strings(&["app/target/classes", "core/target/classes"])
    );
    assert_eq!(runtime["outputDirs"], strings(&["app/target/classes"]));
    assert_eq!(runtime["modulePaths"], json!([]));
    assert_eq!(runtime["encoding"], "UTF-8");

    // 测试源码里的文件默认按 test 算：测试输出目录在前，带上 test scope 的 test-jar 依赖
    let test = client.request_raw(
        "java-analyzer/projectClasspath",
        json!({ "uri": project.url("app/src/test/java/demo/MainTest.java") }),
    );
    let expected_test = strings(&[
        "app/target/test-classes",
        "app/target/classes",
        "core/target/classes",
        "core/target/test-classes",
    ]);
    assert_eq!(test["scope"], "test");
    assert_eq!(test["classPaths"], expected_test);
    // 模块目录加显式 scope 也行
    let by_dir = client.request_raw(
        "java-analyzer/projectClasspath",
        json!({ "uri": project.url("app"), "scope": "test" }),
    );
    assert_eq!(by_dir["classPaths"], expected_test);

    // 和调试器 launch 不给 classPaths 时用的一样
    let graph = dap::load_project(&project.root, false, &dap::ProjectSettings::default()).graph;
    for (class, result) in [("demo.Main", &runtime), ("demo.MainTest", &test)] {
        let debugger: Vec<String> = dap::runtime_class_path(&graph, class)
            .unwrap()
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert_eq!(result["classPaths"], json!(debugger), "{class}");
    }

    // 不属于任何模块的路径
    let id = client.send_request(
        "java-analyzer/projectClasspath",
        json!({ "uri": Url::from_file_path(std::env::temp_dir().join("ja-nowhere")).unwrap() }),
    );
    let response = client.wait_response(&id);
    assert_eq!(
        response.error.map(|e| e.code),
        Some(lsp_server::ErrorCode::RequestFailed as i32)
    );
    client.shutdown();
}

/// Gradle 工程：不运行 Gradle，而是预先写好它会导出的模型（放进导入缓存），
/// 再验证服务器按模型里的源码目录加载——目录名故意不符合约定，约定兜底找不到它。
#[test]
fn gradle_project_is_imported_from_exported_model() {
    let project = TempProject::new(&[
        ("settings.gradle", "rootProject.name = 'demo'\n"),
        ("build.gradle", "plugins { id 'java' }\n"),
        ("code/java/app/Greeter.java", GREETER),
        ("code/java/app/Main.java", MAIN),
    ]);
    let model = json!([{
        "name": "demo",
        "dir": project.root,
        "buildDir": project.path("build"),
        "languageLevel": "17",
        "sourceSets": [{
            "name": "main",
            "srcDirs": [project.path("code/java")],
            "classpath": [],
            "outputDirs": [project.path("build/classes/java/main")],
        }],
    }]);
    let cache_file = project_model::gradle_cache_file(&project.root).expect("没有可用的缓存目录");
    std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
    std::fs::write(&cache_file, model.to_string()).unwrap();

    // 关掉 Gradle：只能用缓存里的模型
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "gradle": { "enabled": false } }),
    );
    let url = project.url("code/java/app/Main.java");
    client.open(&url, MAIN);
    let params = json!({
        "textDocument": { "uri": url },
        "position": position_of(MAIN, "Greeter greeter", 0, 1),
    });
    let mut found = Value::Null;
    for () in polling() {
        found = client.request_raw("textDocument/definition", params.clone());
        if found
            .as_array()
            .is_some_and(|locations| !locations.is_empty())
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = std::fs::remove_file(&cache_file);
    assert_eq!(
        found[0]["uri"],
        json!(project.url("code/java/app/Greeter.java")),
        "{found}"
    );
    client.shutdown();
}

// ---------------------------------------------------------------------------
// 协议层的行为：补全项怎么插入、界面文案、code lens 的开关
// ---------------------------------------------------------------------------

/// `greeter.` 后面什么都没有：成员补全的现场。
const MAIN_MEMBER_ACCESS: &str = "package app;\n\npublic class Main {\n    void run() {\n        Greeter greeter = new Greeter(\"x\");\n        greeter.;\n    }\n}\n";

/// 有一处确定的错误（调用了不存在的方法）。
const MAIN_WITH_ERROR: &str = "package app;\n\npublic class Main {\n    void run() {\n        Greeter greeter = new Greeter(\"x\");\n        greeter.missing();\n    }\n}\n";

fn member_completion_items(client: &mut Client, project: &TempProject) -> Vec<Value> {
    let url = project.url("src/app/Main.java");
    client.open(&url, MAIN_MEMBER_ACCESS);
    wait_until_loaded(client, project);
    let completion = client.request_raw(
        "textDocument/completion",
        json!({
            "textDocument": { "uri": url },
            "position": position_of(MAIN_MEMBER_ACCESS, "greeter.;", 0, 8),
        }),
    );
    completion["items"].as_array().cloned().unwrap_or_default()
}

fn item<'a>(items: &'a [Value], label: &str) -> &'a Value {
    items
        .iter()
        .find(|item| item["label"] == label)
        .unwrap_or_else(|| panic!("候选里没有 {label}"))
}

#[test]
fn method_completion_inserts_call_with_snippet_support() {
    let project = manual_project();
    let capabilities = json!({
        "textDocument": { "completion": { "completionItem": { "snippetSupport": true } } },
    });
    let mut client = Client::start(&project.root, capabilities);
    let items = member_completion_items(&mut client, &project);

    // 没有形参：直接补上一对括号
    let greet = item(&items, "greet");
    assert_eq!(greet["textEdit"]["newText"], "greet()", "{greet}");
    // 有形参：片段，光标停在括号里
    let equals = item(&items, "equals");
    assert_eq!(equals["textEdit"]["newText"], "equals($0)", "{equals}");
    assert_eq!(equals["insertTextFormat"], 2, "{equals}");
    // 有重载的方法也一样带括号
    let wait = item(&items, "wait");
    let text = wait["textEdit"]["newText"].as_str().unwrap();
    assert!(text.starts_with("wait("), "{wait}");

    // 排序：接收者自己的成员在 Object 的成员前面
    let rank = |label: &str| item(&items, label)["sortText"].as_str().unwrap().to_owned();
    assert!(rank("greet") < rank("hashCode"), "{items:?}");
    assert!(rank("greet") < rank("wait"), "{items:?}");
    client.shutdown();
}

#[test]
fn method_completion_without_snippet_support_is_plain_text() {
    let project = manual_project();
    let mut client = Client::start(&project.root, json!({}));
    let items = member_completion_items(&mut client, &project);
    for label in ["greet", "equals", "wait"] {
        let item = item(&items, label);
        let text = item["textEdit"]["newText"].as_str().unwrap();
        assert!(text.ends_with("()"), "{item}");
        assert!(!text.contains('$'), "{item}");
        assert_eq!(item["insertTextFormat"], 1, "{item}");
    }
    client.shutdown();
}

fn is_ascii_text(value: &Value) -> bool {
    value.as_str().is_some_and(str::is_ascii)
}

#[test]
fn messages_follow_client_locale() {
    let project = manual_project();
    let capabilities = json!({ "textDocument": { "diagnostic": {} } });
    let mut client =
        Client::start_with_locale(&project.root, capabilities, Value::Null, Some("en"));
    let main_url = project.url("src/app/Main.java");
    client.open(&main_url, MAIN_WITH_ERROR);
    wait_until_loaded(&mut client, &project);

    let report = client.request_raw(
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": main_url } }),
    );
    let diagnostics = report["items"].as_array().unwrap();
    assert!(!diagnostics.is_empty(), "{report}");
    for diagnostic in diagnostics {
        assert!(is_ascii_text(&diagnostic["message"]), "{diagnostic}");
    }

    let greeter_url = project.url("src/app/Greeter.java");
    client.open(&greeter_url, GREETER);
    let lenses = client.request_raw(
        "textDocument/codeLens",
        json!({ "textDocument": { "uri": greeter_url } }),
    );
    let lenses = lenses.as_array().unwrap();
    assert!(!lenses.is_empty());
    for lens in lenses {
        let resolved = client.request_raw("codeLens/resolve", lens.clone());
        assert!(is_ascii_text(&resolved["command"]["title"]), "{resolved}");
    }
    client.shutdown();
}

#[test]
fn code_lens_carries_the_configured_command() {
    let project = manual_project();
    let options = json!({ "codeLens": { "command": "test.showLocations" } });
    let mut client = Client::start_with_options(&project.root, json!({}), options);
    let main_url = project.url("src/app/Main.java");
    client.open(&main_url, MAIN);
    wait_until_loaded(&mut client, &project);

    let greeter_url = project.url("src/app/Greeter.java");
    client.open(&greeter_url, GREETER);
    let lenses = client.request_raw(
        "textDocument/codeLens",
        json!({ "textDocument": { "uri": greeter_url } }),
    );
    // `greet()` 在 Main 里被调用了一次
    let resolved: Vec<Value> = lenses
        .as_array()
        .unwrap()
        .iter()
        .map(|lens| client.request_raw("codeLens/resolve", lens.clone()))
        .collect();
    let with_refs = resolved
        .iter()
        .find(|lens| lens["command"]["command"] == "test.showLocations")
        .unwrap_or_else(|| panic!("{resolved:?}"));
    let locations = with_refs["command"]["arguments"][2].as_array().unwrap();
    assert!(!locations.is_empty(), "{with_refs}");
    assert!(
        locations.iter().any(|l| l["uri"] == main_url.as_str()),
        "{with_refs}"
    );
    client.shutdown();
}

/// 把 LSP 的文本编辑应用到（只含 ASCII 的）文本上。
fn apply_lsp_edits(text: &str, edits: &Value) -> String {
    let offset = |pos: &Value| -> usize {
        let line = pos["line"].as_u64().unwrap() as usize;
        let start: usize = text.split_inclusive('\n').take(line).map(str::len).sum();
        start + pos["character"].as_u64().unwrap() as usize
    };
    let mut edits: Vec<(usize, usize, &str)> = edits
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            let range = &e["range"];
            (
                offset(&range["start"]),
                offset(&range["end"]),
                e["newText"].as_str().unwrap(),
            )
        })
        .collect();
    edits.sort_by_key(|&(start, _, _)| std::cmp::Reverse(start));
    let mut text = text.to_owned();
    for (start, end, new_text) in edits {
        text.replace_range(start..end, new_text);
    }
    text
}

#[test]
fn formatting_uses_the_configured_code_style() {
    const STYLED: &str =
        "package app;\n\nclass Styled {\n    void f() {\n        int x = 1;\n    }\n}";
    const OWN: &str = "package app.own;\n\nclass Own {\n  void f() {\n    int x = 1;\n  }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/Styled.java", STYLED),
        ("src/app/own/Own.java", OWN),
        ("src/app/own/.editorconfig", "[*.java]\nindent_size = 4\n"),
    ]);
    let options = json!({
        "format": {
            "indent_size": 2,
            "ij_java_class_brace_style": "next_line",
            "insert_final_newline": true,
            "ij_java_imports_layout": ["ignored"],
        }
    });
    let mut client = Client::start_with_options(&project.root, json!({}), options);
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);

    let format = |client: &mut Client, path: &str, text: &str| {
        let url = project.url(path);
        client.open(&url, text);
        let edits = client.request_raw(
            "textDocument/formatting",
            json!({
                "textDocument": { "uri": url },
                "options": { "tabSize": 4, "insertSpaces": true },
            }),
        );
        apply_lsp_edits(text, &edits)
    };
    // 配置里的风格覆盖编辑器传来的 tabSize
    assert_eq!(
        format(&mut client, "src/app/Styled.java", STYLED),
        "package app;\n\nclass Styled\n{\n  void f() {\n    int x = 1;\n  }\n}\n"
    );
    // 工程里的 `.editorconfig` 又覆盖配置
    assert_eq!(
        format(&mut client, "src/app/own/Own.java", OWN),
        "package app.own;\n\nclass Own\n{\n    void f() {\n        int x = 1;\n    }\n}\n"
    );
    client.shutdown();
}

/// `textDocument/codeAction` 在 `needle` 处返回的操作。
fn code_actions_at(client: &mut Client, url: &Url, text: &str, needle: &str) -> Vec<Value> {
    let position = position_of(text, needle, 0, 1);
    let actions = client.request_raw(
        "textDocument/codeAction",
        json!({
            "textDocument": { "uri": url },
            "range": { "start": position, "end": position },
            "context": { "diagnostics": [] },
        }),
    );
    actions.as_array().cloned().unwrap_or_default()
}

#[test]
fn code_action_edits_are_resolved_lazily() {
    let project = manual_project();
    let capabilities = json!({
        "textDocument": { "codeAction": { "resolveSupport": { "properties": ["edit"] } } },
    });
    let mut client = Client::start(&project.root, capabilities);
    let url = project.url("src/app/Main.java");
    client.open(&url, MAIN);
    wait_until_loaded(&mut client, &project);

    let actions = code_actions_at(&mut client, &url, MAIN, "void run");
    let action = actions
        .iter()
        .find(|a| a["title"] == "Generate toString()")
        .unwrap_or_else(|| panic!("{actions:?}"))
        .clone();
    assert!(action.get("edit").is_none_or(Value::is_null), "{action}");
    assert!(action["data"].is_object(), "{action}");

    let resolved = client.request_raw("codeAction/resolve", action);
    let changes = resolved["edit"].to_string();
    assert!(changes.contains("toString()"), "{resolved}");

    // 列表里的项和文件内容对不上时报错，而不是给出错误的修改
    let mut stale = actions
        .iter()
        .find(|a| a["title"] == "Generate toString()")
        .unwrap()
        .clone();
    stale["data"]["label"] = json!("No such action");
    let id = client.send_request("codeAction/resolve", stale);
    assert!(client.wait_response(&id).error.is_some());

    client.shutdown();
}

#[test]
fn documents_links_in_comments() {
    let project = manual_project();
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Main.java");
    client.open(&url, MAIN);
    wait_until_loaded(&mut client, &project);
    let links_url = project.url("src/app/Links.java");
    let text = "package app;\n\n/** See https://openjdk.org/jeps/1. */\npublic class Links {\n}\n";
    client.open(&links_url, text);
    let links = client.request_raw(
        "textDocument/documentLink",
        json!({ "textDocument": { "uri": links_url } }),
    );
    assert_eq!(links[0]["target"], "https://openjdk.org/jeps/1", "{links}");
    assert_eq!(
        links[0]["range"]["start"],
        json!({ "line": 2, "character": 8 })
    );
    client.shutdown();
}

#[test]
fn edited_signature_offers_to_update_usages() {
    const UPDATE: &str = "Update usages to the new signature";
    let project = manual_project();
    let capabilities = json!({ "textDocument": { "codeAction": { "disabledSupport": true } } });
    let mut client = Client::start(&project.root, capabilities);
    let main_url = project.url("src/app/Main.java");
    client.open(&main_url, MAIN);
    wait_until_loaded(&mut client, &project);
    let greeter_url = project.url("src/app/Greeter.java");
    client.open(&greeter_url, GREETER);

    // 没改过签名时不提供
    let titles = |actions: &[Value]| -> Vec<String> {
        actions
            .iter()
            .filter_map(|a| a["title"].as_str().map(str::to_owned))
            .collect()
    };
    let actions = code_actions_at(&mut client, &greeter_url, GREETER, "greet()");
    assert!(!titles(&actions).iter().any(|t| t == UPDATE), "{actions:?}");

    // 在编辑器里给 `greet()` 加一个形参
    let inside = position_of(GREETER, "greet()", 0, 6);
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": greeter_url, "version": 2 },
            "contentChanges": [{ "range": { "start": inside, "end": inside }, "text": "String prefix" }],
        }),
    );
    let edited = GREETER.replace("greet()", "greet(String prefix)");
    let actions = code_actions_at(&mut client, &greeter_url, &edited, "greet(");
    let action = actions
        .iter()
        .find(|a| a["title"] == UPDATE)
        .unwrap_or_else(|| panic!("{actions:?}"))
        .clone();
    assert!(action["disabled"].is_null(), "{action}");
    let edit = action["edit"].to_string();
    assert!(edit.contains("null"), "{edit}");
    assert!(edit.contains("Main.java"), "{edit}");
    assert_eq!(
        action["command"]["command"],
        "java-analyzer.acceptSignature"
    );

    // 应用之后客户端执行命令：签名记录结束，不再提供
    let result = client.request_raw(
        "workspace/executeCommand",
        json!({
            "command": action["command"]["command"],
            "arguments": action["command"]["arguments"],
        }),
    );
    assert!(result.is_null(), "{result}");
    let actions = code_actions_at(&mut client, &greeter_url, &edited, "greet(");
    assert!(!titles(&actions).iter().any(|t| t == UPDATE), "{actions:?}");

    client.shutdown();
}

#[test]
fn reference_code_lens_can_be_turned_off() {
    let project = manual_project();
    let options = json!({ "codeLens": { "references": false } });
    let mut client = Client::start_with_options(&project.root, json!({}), options);
    let main_url = project.url("src/app/Main.java");
    client.open(&main_url, MAIN);
    wait_until_loaded(&mut client, &project);

    let greeter_url = project.url("src/app/Greeter.java");
    client.open(&greeter_url, GREETER);
    let lenses = client.request_raw(
        "textDocument/codeLens",
        json!({ "textDocument": { "uri": greeter_url } }),
    );
    let references: Vec<&Value> = lenses
        .as_array()
        .unwrap()
        .iter()
        .filter(|lens| lens["data"]["implementations"] == false)
        .collect();
    assert!(references.is_empty(), "{references:?}");
    client.shutdown();
}

// ---------------------------------------------------------------------------
// Spring 配置文件
// ---------------------------------------------------------------------------

const APP_PROPERTIES: &str = "package app;\n\nimport org.springframework.boot.context.properties.ConfigurationProperties;\n\n@ConfigurationProperties(prefix = \"app\")\npublic class AppProperties {\n    /** Request timeout in seconds. */\n    private int timeout = 30;\n    private boolean enabled;\n}\n";

const CONFIGURATION_PROPERTIES: &str = "package org.springframework.boot.context.properties;\n\npublic @interface ConfigurationProperties {\n    String value() default \"\";\n    String prefix() default \"\";\n}\n";

#[test]
fn spring_config_file_completion_hover_and_diagnostics() {
    let config = "app.ti\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/AppProperties.java", APP_PROPERTIES),
        (
            "src/org/springframework/boot/context/properties/ConfigurationProperties.java",
            CONFIGURATION_PROPERTIES,
        ),
        ("src/main/resources/application.properties", config),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/main/resources/application.properties");
    client.notify_raw(
        lsp_types::notification::DidOpenTextDocument::METHOD,
        json!({ "textDocument": { "uri": url, "languageId": "jproperties", "version": 1, "text": config } }),
    );

    // 工程导入是异步的：反复请求直到 `@ConfigurationProperties` 的键出现
    let params = json!({
        "textDocument": { "uri": url },
        "position": position_of(config, "app.ti", 0, 6),
    });
    let mut items = Vec::new();
    for () in polling() {
        let completion = client.request_raw("textDocument/completion", params.clone());
        items = completion["items"].as_array().cloned().unwrap_or_default();
        if items.iter().any(|i| i["label"] == "app.timeout") {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let timeout = item(&items, "app.timeout");
    assert_eq!(timeout["textEdit"]["newText"], "app.timeout=", "{timeout}");
    assert_eq!(
        timeout["textEdit"]["range"]["start"],
        json!({ "line": 0, "character": 0 }),
        "{timeout}"
    );
    assert!(
        !items.iter().any(|i| i["label"] == "app.enabled"),
        "前缀不匹配的键不该出现: {items:?}"
    );

    // 补全条目的文档来自字段的 Javadoc
    let resolved = client.request_raw("completionItem/resolve", timeout.clone());
    assert!(
        resolved["documentation"]["value"]
            .as_str()
            .is_some_and(|d| d.contains("Request timeout")),
        "{resolved}"
    );

    // 改成完整的键：悬停显示类型、默认值和说明
    let edited = "app.timeout=5\napp.timeot=1\n";
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": url, "version": 2 },
            "contentChanges": [{ "text": edited }],
        }),
    );
    let hover = client.request_raw(
        "textDocument/hover",
        json!({
            "textDocument": { "uri": url },
            "position": position_of(edited, "timeout", 0, 2),
        }),
    );
    let value = hover["contents"]["value"].as_str().unwrap_or_default();
    assert!(value.contains("int app.timeout = 30"), "{hover}");
    assert!(value.contains("Request timeout"), "{hover}");

    // 拼错的键：`app` 是已知分组，推送警告
    let diagnostics = client.wait_notification("textDocument/publishDiagnostics", |params| {
        params["uri"] == json!(url) && params["version"] == 2
    });
    let unknown: Vec<&Value> = diagnostics["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["code"] == "unknown-config-property")
        .collect();
    assert_eq!(unknown.len(), 1, "{diagnostics}");
    assert_eq!(unknown[0]["range"]["start"]["line"], 1, "{diagnostics}");
    client.shutdown();
}

const CONDITIONAL_ON_PROPERTY: &str = "package org.springframework.boot.autoconfigure.condition;\n\npublic @interface ConditionalOnProperty {\n    String[] value() default {};\n    String prefix() default \"\";\n    String[] name() default {};\n    String havingValue() default \"\";\n}\n";

#[test]
fn spring_config_key_references_include_conditional_on_property() {
    let config = "petclinic.security.enable=true\n";
    let enabled = "package app;\n\nimport org.springframework.boot.autoconfigure.condition.ConditionalOnProperty;\n\n@ConditionalOnProperty(name = \"petclinic.security.enable\", havingValue = \"true\")\nclass BasicAuthenticationConfig {}\n";
    let disabled = "package app;\n\nimport org.springframework.boot.autoconfigure.condition.ConditionalOnProperty;\n\n@ConditionalOnProperty(prefix = \"petclinic.security\", value = {\"enable\"}, havingValue = \"false\")\nclass DisableSecurityConfig {\n    String text = \"petclinic.security.enable\";\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/BasicAuthenticationConfig.java", enabled),
        ("src/app/DisableSecurityConfig.java", disabled),
        (
            "src/org/springframework/boot/autoconfigure/condition/ConditionalOnProperty.java",
            CONDITIONAL_ON_PROPERTY,
        ),
        ("src/main/resources/application.properties", config),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/main/resources/application.properties");
    client.notify_raw(
        lsp_types::notification::DidOpenTextDocument::METHOD,
        json!({ "textDocument": { "uri": url, "languageId": "jproperties", "version": 1, "text": config } }),
    );

    // 工程导入是异步的：反复请求直到两个注解都找到
    let params = json!({
        "textDocument": { "uri": url },
        "position": position_of(config, "security", 0, 2),
        "context": { "includeDeclaration": false },
    });
    let mut found = Vec::new();
    for () in polling() {
        let references = client.request_raw("textDocument/references", params.clone());
        found = references.as_array().cloned().unwrap_or_default();
        if found.len() >= 2 {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut locations: Vec<(String, Value)> = found
        .iter()
        .map(|l| {
            (
                l["uri"].as_str().unwrap_or_default().to_owned(),
                l["range"]["start"].clone(),
            )
        })
        .collect();
    locations.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        locations,
        vec![
            (
                project
                    .url("src/app/BasicAuthenticationConfig.java")
                    .to_string(),
                position_of(enabled, "petclinic", 0, 0),
            ),
            (
                project
                    .url("src/app/DisableSecurityConfig.java")
                    .to_string(),
                position_of(disabled, "\"enable\"", 0, 1),
            ),
        ],
        "{found:?}"
    );
    client.shutdown();
}

#[test]
fn new_empty_file_gets_package_and_class() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/util/Strings.java", ""),
    ]);
    let capabilities = json!({ "workspace": { "applyEdit": true } });
    let mut client = Client::start(&project.root, capabilities);
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);

    let url = project.url("src/app/util/Strings.java");
    client.open(&url, "");
    let params = client.wait_server_request("workspace/applyEdit");
    let edits = &params["edit"]["changes"][url.as_str()];
    assert_eq!(
        edits[0]["newText"], "package app.util;\n\npublic class Strings {\n}\n",
        "{params}"
    );
    assert_eq!(
        edits[0]["range"]["start"],
        json!({ "line": 0, "character": 0 })
    );
    client.shutdown();
}

/// 只有类名、父类是 `Object` 的最小 class 文件。
fn class_bytes(name: &str) -> Vec<u8> {
    fn utf8(bytes: &mut Vec<u8>, text: &str) {
        bytes.push(1);
        bytes.extend((text.len() as u16).to_be_bytes());
        bytes.extend(text.as_bytes());
    }
    let mut bytes = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 52];
    bytes.extend(5u16.to_be_bytes());
    utf8(&mut bytes, name);
    bytes.push(7);
    bytes.extend(1u16.to_be_bytes());
    utf8(&mut bytes, "java/lang/Object");
    bytes.push(7);
    bytes.extend(3u16.to_be_bytes());
    bytes.extend(0x0021u16.to_be_bytes());
    bytes.extend(2u16.to_be_bytes());
    bytes.extend(4u16.to_be_bytes());
    // 接口、字段、方法、属性都没有
    bytes.extend([0; 8]);
    bytes
}

fn write_jar(path: &Path, entries: &[(&str, Vec<u8>)]) {
    use std::io::Write;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut jar = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, bytes) in entries {
        jar.start_file(*name, options).unwrap();
        jar.write_all(bytes).unwrap();
    }
    jar.finish().unwrap();
}

/// 语义 token 解码成 `(文本, 修饰符位)`。
fn decode_semantic_tokens(text: &str, data: &Value) -> Vec<(String, u64)> {
    let lines: Vec<&str> = text.lines().collect();
    let data: Vec<u64> = data
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_u64().unwrap())
        .collect();
    let (mut line, mut start) = (0usize, 0usize);
    let mut res = Vec::new();
    for token in data.chunks(5) {
        let delta_line = token[0] as usize;
        line += delta_line;
        start = if delta_line == 0 {
            start + token[1] as usize
        } else {
            token[1] as usize
        };
        let word = &lines[line][start..start + token[2] as usize];
        res.push((word.to_owned(), token[4]));
    }
    res
}

/// 同名类一部分在依赖库（含嵌套类）、一部分在源码里：限定静态方法调用的那个名字，
/// 导入建议把声明了这个静态方法的库类排在最前，纯类型用法保持原来的顺序。
#[test]
fn add_import_prefers_library_class_declaring_the_called_static_method() {
    let main = "package app;\n\nclass Main {\n    Validation kept;\n    Object f() { return Validation.buildDefaultValidatorFactory(); }\n}\n";
    let project = TempProject::new(&[
        (
            "java-analyzer.toml",
            "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../lib/deps.jar\"]\n",
        ),
        ("app/src/app/Main.java", main),
        (
            "app/src/org/apache/el/Validation.java",
            "package org.apache.el;\n\npublic class Validation {\n    public static boolean isIdentifier(String s) { return true; }\n}\n",
        ),
    ]);
    write_jar(
        &project.path("lib/deps.jar"),
        &[
            ("com/mysql/Schema.class", class_bytes("com/mysql/Schema")),
            (
                "com/mysql/Schema$Validation.class",
                class_bytes("com/mysql/Schema$Validation"),
            ),
            (
                "jakarta/validation/Validation.class",
                class_bytes_with_static_method(
                    "jakarta/validation/Validation",
                    "buildDefaultValidatorFactory",
                    "()Ljava/lang/Object;",
                ),
            ),
        ],
    );
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "downloadSources": false }),
    );
    // 等导入完成
    client.request_raw(
        "java-analyzer/classFile",
        json!({ "binaryName": "jakarta.validation.Validation" }),
    );
    let url = project.url("app/src/app/Main.java");
    client.open(&url, main);
    let imports = |client: &mut Client, needle: &str| -> Vec<String> {
        code_actions_at(client, &url, main, needle)
            .iter()
            .filter_map(|a| a["title"].as_str())
            .filter_map(|t| t.rsplit(' ').next())
            // JDK 内部也有同名嵌套类（`com.sun.tools.javac.util.Convert.Validation`），随 JDK 版本而变
            .filter(|name| name.ends_with(".Validation") && !name.starts_with("com.sun."))
            .map(str::to_owned)
            .collect()
    };
    assert_eq!(
        imports(&mut client, "Validation.build"),
        [
            "jakarta.validation.Validation",
            "com.mysql.Schema.Validation",
            "org.apache.el.Validation",
        ]
    );
    assert_eq!(
        imports(&mut client, "Validation kept"),
        [
            "com.mysql.Schema.Validation",
            "jakarta.validation.Validation",
            "org.apache.el.Validation",
        ]
    );
    client.shutdown();
}

#[test]
fn default_library_marks_only_jdk_references() {
    let project = TempProject::new(&[
        (
            "java-analyzer.toml",
            "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../lib/plain.jar\"]\n",
        ),
        (
            "app/src/app/Main.java",
            "package app;\n\nimport plain.Thing;\n\npublic class Main {\n    String name;\n\n    void run(Thing thing) {\n        String local = name;\n        Object other = thing;\n    }\n}\n",
        ),
    ]);
    write_jar(
        &project.path("lib/plain.jar"),
        &[("plain/Thing.class", class_bytes("plain/Thing"))],
    );
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "downloadSources": false }),
    );
    // 等导入完成；顺便拿到依赖库类的桩代码文件
    let thing = client.request_raw(
        "java-analyzer/classFile",
        json!({ "binaryName": "plain.Thing" }),
    );
    let stub_url: Url = serde_json::from_value(thing["uri"].clone()).unwrap();
    let stub_text = std::fs::read_to_string(stub_url.to_file_path().unwrap()).unwrap();
    let main_url = project.url("app/src/app/Main.java");
    let main_text = std::fs::read_to_string(project.path("app/src/app/Main.java")).unwrap();
    client.open(&main_url, &main_text);
    client.open(&stub_url, &stub_text);

    // 图例里 `defaultLibrary` 是第 6 个修饰符
    const DEFAULT_LIBRARY: u64 = 1 << 5;
    let tokens = |client: &mut Client, url: &Url, text: &str| {
        let full = client.request_raw(
            "textDocument/semanticTokens/full",
            json!({ "textDocument": { "uri": url } }),
        );
        decode_semantic_tokens(text, &full["data"])
    };
    let main_tokens = tokens(&mut client, &main_url, &main_text);
    let marked = |word: &str| {
        let found: Vec<bool> = main_tokens
            .iter()
            .filter(|(w, _)| w == word)
            .map(|(_, mods)| mods & DEFAULT_LIBRARY != 0)
            .collect();
        assert!(!found.is_empty(), "`{word}` 没有 token：{main_tokens:?}");
        found
    };
    // 第三方库的类型、工作区的声明、参数、局部变量都不算标准库
    for word in ["Thing", "thing", "name", "local", "other", "Main", "run"] {
        assert!(
            marked(word).iter().all(|m| !m),
            "`{word}` 不应带 defaultLibrary：{main_tokens:?}"
        );
    }
    // JDK 的类型算
    if std::env::var_os("JAVA_HOME").is_some() {
        assert!(marked("String").iter().all(|m| *m), "{main_tokens:?}");
        assert!(marked("Object").iter().all(|m| *m), "{main_tokens:?}");
    }

    // 打开依赖库的桩代码：文件自己的声明不带 defaultLibrary
    let stub_tokens = tokens(&mut client, &stub_url, &stub_text);
    let own: Vec<&(String, u64)> = stub_tokens.iter().filter(|(w, _)| w == "Thing").collect();
    assert!(!own.is_empty(), "{stub_tokens:?}");
    assert!(
        own.iter().all(|(_, mods)| mods & DEFAULT_LIBRARY == 0),
        "{stub_tokens:?}"
    );
    client.shutdown();
}

const CLASS_FILE_CONFIG: &str = "[[module]]\nname = \"core\"\nroot = \"core\"\nsources = [\"src\"]\noutput = \"out\"\nclasspath = [\"../lib/demo.jar\", \"../lib/plain.jar\"]\ndependencies = []\n\n[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\noutput = \"out\"\nclasspath = [\"../lib/demo.jar\", \"../lib/plain.jar\"]\ndependencies = [\"core\"]\n";

#[test]
fn class_files_map_to_source_files() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", CLASS_FILE_CONFIG),
        (
            "core/src/shared/Dup.java",
            "package shared;\n\npublic class Dup {\n    Runnable task = new Runnable() {\n        public void run() {}\n    };\n}\n",
        ),
        ("app/src/shared/Dup.java", "package shared;\n\npublic class Dup {}\n"),
        (
            "app/src/app/Main.java",
            "package app;\n\npublic class Main {\n    static class Inner {}\n}\n",
        ),
        // 编译输出目录（内容无关紧要）
        ("core/out/shared/Dup.class", ""),
        ("app/out/shared/Dup.class", ""),
    ]);
    write_jar(
        &project.path("lib/demo.jar"),
        &[
            ("demo/Widget.class", class_bytes("demo/Widget")),
            ("demo/Widget$Part.class", class_bytes("demo/Widget$Part")),
            (
                "META-INF/versions/11/demo/Widget.class",
                class_bytes("demo/Widget"),
            ),
        ],
    );
    write_jar(
        &project.path("lib/demo-sources.jar"),
        &[(
            "demo/Widget.java",
            b"package demo;\n\npublic class Widget {\n    public static class Part {}\n}\n"
                .to_vec(),
        )],
    );
    write_jar(
        &project.path("lib/plain.jar"),
        &[("plain/Thing.class", class_bytes("plain/Thing"))],
    );
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "downloadSources": false }),
    );
    let demo_jar = project.path("lib/demo.jar");
    let path_of = |result: &Value| -> PathBuf {
        let uri: Url = serde_json::from_value(result["uri"].clone()).expect("应该返回 uri");
        uri.to_file_path().unwrap()
    };

    // 工程还在导入时发出的请求等导入完成再回答：依赖 jar 里的内部类落到外层类的源码
    let part = client.request_raw(
        "java-analyzer/classFile",
        json!({ "archive": demo_jar, "entry": "demo/Widget$Part.class" }),
    );
    let widget = path_of(&part);
    assert!(widget.ends_with("demo/Widget.java"), "{part}");
    assert!(std::fs::read_to_string(&widget)
        .unwrap()
        .contains("public static class Part"));

    // 多版本 jar 的条目、`file:` URI 形式的 archive
    let versioned = client.request_raw(
        "java-analyzer/classFile",
        json!({
            "archive": Url::from_file_path(&demo_jar).unwrap(),
            "entry": "META-INF/versions/11/demo/Widget.class",
        }),
    );
    assert_eq!(path_of(&versioned), widget);

    // 没有源码包的类：生成桩代码
    let thing = client.request_raw(
        "java-analyzer/classFile",
        json!({ "archive": project.path("lib/plain.jar"), "entry": "plain/Thing.class" }),
    );
    let stub = path_of(&thing);
    assert!(stub.ends_with("plain/Thing.java"), "{thing}");
    assert!(std::fs::read_to_string(&stub).unwrap().contains("Thing"));

    // 工作区里的类按二进制名找到源文件
    let inner = client.request_raw(
        "java-analyzer/classFile",
        json!({ "binaryName": "app.Main$Inner" }),
    );
    assert_eq!(path_of(&inner), project.path("app/src/app/Main.java"));

    // 两个模块里都有的类：按编译输出目录选模块；匿名类落到外层类
    let core_dup = client.request_raw(
        "java-analyzer/classFile",
        json!({ "archive": project.path("core/out"), "entry": "shared/Dup$1.class" }),
    );
    assert_eq!(path_of(&core_dup), project.path("core/src/shared/Dup.java"));
    let app_dup = client.request_raw(
        "java-analyzer/classFile",
        json!({ "archive": project.path("app/out"), "entry": "shared/Dup.class" }),
    );
    assert_eq!(path_of(&app_dup), project.path("app/src/shared/Dup.java"));

    // 找不到的类
    let missing = client.request_raw(
        "java-analyzer/classFile",
        json!({ "binaryName": "no.such.Type" }),
    );
    assert!(missing.is_null(), "{missing}");

    // JDK 的类：二进制名、运行时镜像和 jmod 里的条目
    if let Some(java_home) = std::env::var_os("JAVA_HOME").map(PathBuf::from) {
        let itr = client.request_raw(
            "java-analyzer/classFile",
            json!({ "binaryName": "java.util.ArrayList$Itr" }),
        );
        let array_list = path_of(&itr);
        assert!(array_list.ends_with("java/util/ArrayList.java"), "{itr}");
        let modules = java_home.join("lib/modules");
        if modules.is_file() {
            let from_image = client.request_raw(
                "java-analyzer/classFile",
                json!({ "archive": modules, "entry": "/java.base/java/util/ArrayList.class" }),
            );
            assert_eq!(path_of(&from_image), array_list);
        }
        let jmod = java_home.join("jmods/java.base.jmod");
        if jmod.is_file() {
            let from_jmod = client.request_raw(
                "java-analyzer/classFile",
                json!({ "archive": jmod, "entry": "classes/java/util/ArrayList.class" }),
            );
            assert_eq!(path_of(&from_jmod), array_list);
        }
    }
    client.shutdown();
}

#[test]
fn opening_an_unmodified_file_publishes_its_diagnostics() {
    // 磁盘上的 Main.java 本身有一处错误
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN_WITH_ERROR),
    ]);
    // 让服务器在导入完成时发 `workspace/semanticTokens/refresh`：用它确定工程已经导入
    // （`wait_until_loaded` 要请求的 Main.java 还没打开，导入完成前不在 VFS 里）
    let mut client = Client::start(
        &project.root,
        json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } }),
    );
    let greeter_url = project.url("src/app/Greeter.java");
    client.open(&greeter_url, GREETER);
    client.wait_server_request("workspace/semanticTokens/refresh");
    wait_until_loaded(&mut client, &project);

    // 工程导入完之后再打开一个文件：内容和磁盘上一致，没有文件变更，服务器仍要给出它的诊断
    let url = project.url("src/app/Main.java");
    client.open(&url, MAIN_WITH_ERROR);
    let pushed = client.wait_notification("textDocument/publishDiagnostics", |params| {
        params["uri"] == json!(url)
    });
    assert!(
        pushed["diagnostics"]
            .as_array()
            .is_some_and(|d| !d.is_empty()),
        "{pushed}"
    );
    client.shutdown();
}

/// 带一个 `public static` 方法的最小 class 文件（`descriptor` 如 `"()I"`、`"()J"`）。
fn class_bytes_with_static_method(name: &str, method_name: &str, descriptor: &str) -> Vec<u8> {
    fn utf8(bytes: &mut Vec<u8>, text: &str) {
        bytes.push(1);
        bytes.extend((text.len() as u16).to_be_bytes());
        bytes.extend(text.as_bytes());
    }
    let mut bytes = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 52];
    // 6 entries => constant_pool_count = 7
    bytes.extend(7u16.to_be_bytes());
    utf8(&mut bytes, name); // #1
    bytes.push(7);
    bytes.extend(1u16.to_be_bytes()); // #2 this_class
    utf8(&mut bytes, "java/lang/Object"); // #3
    bytes.push(7);
    bytes.extend(3u16.to_be_bytes()); // #4 super_class
    utf8(&mut bytes, method_name); // #5
    utf8(&mut bytes, descriptor); // #6
    bytes.extend(0x0021u16.to_be_bytes()); // ACC_PUBLIC | ACC_SUPER
    bytes.extend(2u16.to_be_bytes()); // this_class
    bytes.extend(4u16.to_be_bytes()); // super_class
    bytes.extend(0u16.to_be_bytes()); // interfaces_count
    bytes.extend(0u16.to_be_bytes()); // fields_count
    bytes.extend(1u16.to_be_bytes()); // methods_count
    bytes.extend(0x0009u16.to_be_bytes()); // ACC_PUBLIC | ACC_STATIC
    bytes.extend(5u16.to_be_bytes()); // name_index
    bytes.extend(6u16.to_be_bytes()); // descriptor_index
    bytes.extend(0u16.to_be_bytes()); // method attributes_count
    bytes.extend(0u16.to_be_bytes()); // class attributes_count
    bytes
}

#[test]
fn goto_definition_opens_selected_jar_sources_when_two_jars_define_same_class() {
    let config = "\
[[module]]
name = \"aaa\"
root = \"aaa\"
sources = [\"src\"]
classpath = [\"../lib/provider-1.jar\"]

[[module]]
name = \"app\"
root = \"app\"
sources = [\"src\"]
classpath = [\"../lib/external-1.jar\"]
";
    let use_a = "package use;\nimport api.Same;\nclass UseA { int read() { return Same.id(); } }\n";
    let use_b =
        "package use;\nimport api.Same;\nclass UseB { long read() { return Same.id(); } }\n";
    let provider_src = "package api;\npublic class Same {\n    /** provider doc */\n    public static int id() { return 1; }\n    public static int onlyProvider() { return 2; }\n}\n";
    let external_src = "package api;\npublic class Same {\n    /** external doc */\n    public static long id() { return 2L; }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("aaa/src/use/UseA.java", use_a),
        ("app/src/use/UseB.java", use_b),
    ]);
    write_jar(
        &project.path("lib/provider-1.jar"),
        &[(
            "api/Same.class",
            class_bytes_with_static_method("api/Same", "id", "()I"),
        )],
    );
    write_jar(
        &project.path("lib/provider-1-sources.jar"),
        &[("api/Same.java", provider_src.as_bytes().to_vec())],
    );
    write_jar(
        &project.path("lib/external-1.jar"),
        &[(
            "api/Same.class",
            class_bytes_with_static_method("api/Same", "id", "()J"),
        )],
    );
    write_jar(
        &project.path("lib/external-1-sources.jar"),
        &[("api/Same.java", external_src.as_bytes().to_vec())],
    );

    let mut client = Client::start_with_options(
        &project.root,
        json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } }),
        json!({ "downloadSources": false }),
    );
    let url_a = project.url("aaa/src/use/UseA.java");
    let url_b = project.url("app/src/use/UseB.java");
    client.open(&url_a, use_a);
    client.open(&url_b, use_b);
    client.wait_server_request("workspace/semanticTokens/refresh");

    let def_uri = |client: &mut Client, url: &Url, text: &str, needle: &str| -> Url {
        let pos = position_of(text, needle, 0, 0);
        let resp = client.request_raw(
            "textDocument/definition",
            json!({ "textDocument": { "uri": url }, "position": pos }),
        );
        let item = resp
            .as_array()
            .and_then(|a| a.first())
            .unwrap_or_else(|| panic!("expected definition for `{needle}`: {resp}"));
        let raw = item["targetUri"]
            .as_str()
            .or_else(|| item["uri"].as_str())
            .unwrap_or_else(|| panic!("missing uri in {item}"));
        Url::parse(raw).unwrap()
    };

    let hover_value = |client: &mut Client, url: &Url, text: &str, needle: &str| -> String {
        let pos = position_of(text, needle, 0, 0);
        let resp = client.request_raw(
            "textDocument/hover",
            json!({ "textDocument": { "uri": url }, "position": pos }),
        );
        resp["contents"]["value"]
            .as_str()
            .unwrap_or_else(|| panic!("expected hover for `{needle}`: {resp}"))
            .to_owned()
    };

    // 打开库源码之前，悬停就已经读取各自 sources jar 的 Javadoc
    let hover_b = hover_value(&mut client, &url_b, use_b, "id()");
    assert!(
        hover_b.contains("long id()") && hover_b.contains("external doc"),
        "expected external signature & Javadoc, got:\n{hover_b}"
    );
    let hover_a = hover_value(&mut client, &url_a, use_a, "id()");
    assert!(
        hover_a.contains("int id()") && hover_a.contains("provider doc"),
        "expected provider signature & Javadoc, got:\n{hover_a}"
    );

    // 先打开 provider 的源码：不应劫持 app 里的跳转，也不应把 onlyProvider 泄漏给 app
    let prov_call = def_uri(&mut client, &url_a, use_a, "id()");
    let prov_text = std::fs::read_to_string(prov_call.to_file_path().unwrap()).unwrap();
    assert!(
        prov_text.contains("public static int id()"),
        "expected provider sources, got:\n{prov_text}"
    );
    client.open(&prov_call, &prov_text);

    // app 里的 import、类型、方法调用都应该跳到 external 的 Same.java
    let ext_import = def_uri(&mut client, &url_b, use_b, "Same;");
    let ext_type = def_uri(&mut client, &url_b, use_b, "Same.id");
    let ext_call = def_uri(&mut client, &url_b, use_b, "id()");
    assert_eq!(ext_import, ext_type);
    assert_eq!(ext_type, ext_call);
    let ext_text = std::fs::read_to_string(ext_call.to_file_path().unwrap()).unwrap();
    assert!(
        ext_text.contains("public static long id()"),
        "expected external sources, got:\n{ext_text}"
    );
    assert_ne!(prov_call, ext_call);

    // 物化出来的文件能查到来源：源码包里的条目，以及对应的二进制 jar
    let origin = client.request_raw("java-analyzer/sourceOrigin", json!({ "uri": ext_call }));
    assert_eq!(
        origin["archive"],
        json!(project.url("lib/external-1-sources.jar")),
        "{origin}"
    );
    assert_eq!(origin["entry"], "api/Same.java");
    assert_eq!(
        origin["binaryArchive"],
        json!(project.url("lib/external-1.jar"))
    );
    assert_eq!(origin["decompiled"], false);
    // 工程里的文件不是物化出来的
    let none = client.request_raw("java-analyzer/sourceOrigin", json!({ "uri": url_a }));
    assert_eq!(none, Value::Null);

    // 两份物化的源码都在编辑器里打开后，两个模块的跳转和各自的悬停互不干扰
    client.open(&ext_call, &ext_text);

    assert_eq!(def_uri(&mut client, &url_a, use_a, "id()"), prov_call);
    assert_eq!(def_uri(&mut client, &url_b, use_b, "id()"), ext_call);

    assert!(
        hover_value(&mut client, &prov_call, &prov_text, "id()").contains("int id()"),
        "provider source hover should show int id()"
    );
    assert!(
        hover_value(&mut client, &ext_call, &ext_text, "id()").contains("long id()"),
        "external source hover should show long id()"
    );

    // provider 源码里独有的 onlyProvider() 不应泄漏到 app 里的 Same
    let use_b_bad = "package use;\nimport api.Same;\nclass UseB { int read() { return Same.onlyProvider(); } }\n";
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": url_b, "version": 2 },
            "contentChanges": [{ "text": use_b_bad }],
        }),
    );
    let diag = client.request_raw(
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": url_b } }),
    );
    assert!(
        diag["items"]
            .as_array()
            .is_some_and(|items| items.iter().any(|d| d["code"] == "unresolved-method")),
        "provider-only method leaked into external copy: {diag}"
    );

    client.shutdown();
}

#[test]
fn attached_sources_replace_stubs() {
    let config = "[[module]]\nname = \"app\"\nsources = [\"src\"]\nclasspath = [\"lib/lib-1.jar\", \"lib/other-1.jar\"]\n";
    let main = "package app;\nimport api.Same;\nimport api.Other;\nclass Main { int a() { return Same.id(); } int b() { return Other.id(); } }\n";
    let project = TempProject::new(&[("java-analyzer.toml", config), ("src/app/Main.java", main)]);
    write_jar(
        &project.path("lib/lib-1.jar"),
        &[(
            "api/Same.class",
            class_bytes_with_static_method("api/Same", "id", "()I"),
        )],
    );
    write_jar(
        &project.path("lib/other-1.jar"),
        &[(
            "api/Other.class",
            class_bytes_with_static_method("api/Other", "id", "()I"),
        )],
    );
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "downloadSources": false }),
    );
    let url = project.url("src/app/Main.java");
    client.open(&url, main);
    let definition = |client: &mut Client, needle: &str| -> Url {
        let pos = position_of(main, needle, 0, 0);
        for () in polling() {
            let resp = client.request_raw(
                "textDocument/definition",
                json!({ "textDocument": { "uri": url }, "position": pos }),
            );
            if let Some(item) = resp.as_array().and_then(|a| a.first()) {
                let raw = item["targetUri"]
                    .as_str()
                    .or_else(|| item["uri"].as_str())
                    .unwrap();
                return Url::parse(raw).unwrap();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("no definition for {needle}");
    };
    let read = |url: &Url| std::fs::read_to_string(url.to_file_path().unwrap()).unwrap();

    // 还没有源码包：跳到桩文件；旁边也找不到源码包
    let stub = definition(&mut client, "Same.id");
    assert!(!read(&stub).contains("real source"), "{}", read(&stub));
    let result = client.request_raw(
        "java-analyzer/attachSources",
        json!({ "archive": project.url("lib/lib-1.jar") }),
    );
    assert_eq!(result["attached"], false, "{result}");

    // 编辑器下载了 jar 旁边的 `-sources.jar`：桩文件就地换成源码，之后的跳转打开源码
    let source = "package api;\n/** real source */\npublic class Same { public static int id() { return 1; } }\n";
    write_jar(
        &project.path("lib/lib-1-sources.jar"),
        &[("api/Same.java", source.as_bytes().to_vec())],
    );
    let result = client.request_raw(
        "java-analyzer/attachSources",
        json!({ "archive": project.url("lib/lib-1.jar") }),
    );
    assert_eq!(result["attached"], true, "{result}");
    assert_eq!(
        result["sources"],
        json!(project.url("lib/lib-1-sources.jar"))
    );
    assert_eq!(read(&stub), source);
    let opened = definition(&mut client, "Same.id");
    assert_eq!(read(&opened), source);
    let origin = client.request_raw("java-analyzer/sourceOrigin", json!({ "uri": opened }));
    assert_eq!(
        origin["archive"],
        json!(project.url("lib/lib-1-sources.jar")),
        "{origin}"
    );

    // 用户手动选的源码包，名字不必是 `-sources.jar`
    let other_stub = definition(&mut client, "Other.id");
    let other = "package api;\n/** chosen */\npublic class Other { public static int id() { return 2; } }\n";
    write_jar(
        &project.path("picked/other-src.zip"),
        &[("api/Other.java", other.as_bytes().to_vec())],
    );
    let result = client.request_raw(
        "java-analyzer/attachSources",
        json!({
            "archive": project.path("lib/other-1.jar").to_string_lossy(),
            "sources": project.url("picked/other-src.zip"),
        }),
    );
    assert_eq!(result["attached"], true, "{result}");
    assert_eq!(read(&other_stub), other);
    assert_eq!(read(&definition(&mut client, "Other.id")), other);
    client.shutdown();
}

#[test]
fn goto_definition_generates_selected_jar_stub_when_two_jars_have_no_sources() {
    let config = "\
[[module]]
name = \"aaa\"
root = \"aaa\"
sources = [\"src\"]
classpath = [\"../lib/provider-1.jar\"]

[[module]]
name = \"app\"
root = \"app\"
sources = [\"src\"]
classpath = [\"../lib/external-1.jar\"]
";
    let use_a = "package use;\nimport api.Same;\nclass UseA { int read() { return Same.id(); } }\n";
    let use_b =
        "package use;\nimport api.Same;\nclass UseB { long read() { return Same.id(); } }\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("aaa/src/use/UseA.java", use_a),
        ("app/src/use/UseB.java", use_b),
    ]);
    write_jar(
        &project.path("lib/provider-1.jar"),
        &[(
            "api/Same.class",
            class_bytes_with_static_method("api/Same", "id", "()I"),
        )],
    );
    write_jar(
        &project.path("lib/external-1.jar"),
        &[(
            "api/Same.class",
            class_bytes_with_static_method("api/Same", "id", "()J"),
        )],
    );

    let mut client = Client::start_with_options(
        &project.root,
        json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } }),
        json!({ "downloadSources": false }),
    );
    let url_a = project.url("aaa/src/use/UseA.java");
    let url_b = project.url("app/src/use/UseB.java");
    client.open(&url_a, use_a);
    client.open(&url_b, use_b);
    client.wait_server_request("workspace/semanticTokens/refresh");

    let def_uri = |client: &mut Client, url: &Url, text: &str, needle: &str| -> Url {
        let pos = position_of(text, needle, 0, 0);
        let resp = client.request_raw(
            "textDocument/definition",
            json!({ "textDocument": { "uri": url }, "position": pos }),
        );
        let item = resp
            .as_array()
            .and_then(|a| a.first())
            .unwrap_or_else(|| panic!("expected definition for `{needle}`: {resp}"));
        let raw = item["targetUri"]
            .as_str()
            .or_else(|| item["uri"].as_str())
            .unwrap_or_else(|| panic!("missing uri in {item}"));
        Url::parse(raw).unwrap()
    };

    let ext_stub = def_uri(&mut client, &url_b, use_b, "id()");
    let ext_text = std::fs::read_to_string(ext_stub.to_file_path().unwrap()).unwrap();
    assert!(
        ext_text.contains("long id()"),
        "expected external stub with long id(), got:\n{ext_text}"
    );

    let prov_stub = def_uri(&mut client, &url_a, use_a, "id()");
    let prov_text = std::fs::read_to_string(prov_stub.to_file_path().unwrap()).unwrap();
    assert!(
        prov_text.contains("int id()"),
        "expected provider stub with int id(), got:\n{prov_text}"
    );
    assert_ne!(prov_stub, ext_stub);

    // 桩代码的来源是 jar 里的类文件
    let origin = client.request_raw("java-analyzer/sourceOrigin", json!({ "uri": prov_stub }));
    assert_eq!(
        origin["archive"],
        json!(project.url("lib/provider-1.jar")),
        "{origin}"
    );
    assert_eq!(origin["entry"], "api/Same.class");
    assert_eq!(origin["binaryArchive"], Value::Null);
    assert_eq!(origin["decompiled"], true);

    client.open(&prov_stub, &prov_text);
    client.open(&ext_stub, &ext_text);
    assert_eq!(def_uri(&mut client, &url_a, use_a, "id()"), prov_stub);
    assert_eq!(def_uri(&mut client, &url_b, use_b, "id()"), ext_stub);

    client.shutdown();
}

const SPRING_FILES: &[(&str, &str)] = &[
    (
        "src/org/springframework/stereotype/Component.java",
        "package org.springframework.stereotype;\npublic @interface Component { String value() default \"\"; }\n",
    ),
    (
        "src/org/springframework/beans/factory/annotation/Qualifier.java",
        "package org.springframework.beans.factory.annotation;\npublic @interface Qualifier { String value() default \"\"; }\n",
    ),
    ("src/app/Notifier.java", "package app;\npublic interface Notifier {}\n"),
    (
        "src/app/Email.java",
        "package app;\nimport org.springframework.stereotype.Component;\n@Component\nclass Email implements Notifier {}\n",
    ),
];

const SMS: &str = "package app;\nimport org.springframework.stereotype.Component;\n@Component(\"sms\")\nclass Sms implements Notifier {}\n";

const ALERTS: &str = "package app;\nimport org.springframework.beans.factory.annotation.Qualifier;\nimport org.springframework.stereotype.Component;\n@Component\nclass Alerts {\n    Alerts(@Qualifier(\"sms\") Notifier channel, Notifier other) {}\n}\n";

fn spring_project() -> TempProject {
    let mut files = vec![
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/Sms.java", SMS),
        ("src/app/Alerts.java", ALERTS),
    ];
    files.extend_from_slice(SPRING_FILES);
    TempProject::new(&files)
}

/// 每个标记一行：`名字 方向 -> 目标文件:行 resolution, ...`，按来源位置排好
fn bean_markers(client: &mut Client, url: &Url) -> Vec<String> {
    let result = client.request_raw(
        "java-analyzer/springBeanMarkers",
        json!({ "textDocument": { "uri": url } }),
    );
    result["markers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            let targets: Vec<String> = m["targets"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| {
                    let uri = t["location"]["uri"].as_str().unwrap();
                    format!(
                        "{}:{} {}",
                        uri.rsplit('/').next().unwrap(),
                        t["location"]["range"]["start"]["line"],
                        t["resolution"].as_str().unwrap()
                    )
                })
                .collect();
            format!(
                "{} {} -> {}",
                m["name"].as_str().unwrap(),
                m["direction"].as_str().unwrap(),
                targets.join(", ")
            )
        })
        .collect()
}

#[test]
fn spring_bean_markers_follow_edits_in_other_files() {
    let project = spring_project();
    let capabilities =
        json!({ "experimental": { "java-analyzer/springBeanMarkersChanged": true } });
    let mut client = Client::start(&project.root, capabilities);
    client.open(&project.url("src/app/Main.java"), MAIN);
    let alerts = project.url("src/app/Alerts.java");
    client.open(&alerts, ALERTS);
    // 导入完成时通知一次
    client.wait_notification("java-analyzer/springBeanMarkersChanged", |_| true);
    wait_until_loaded(&mut client, &project);

    let result = client.request_raw(
        "java-analyzer/springBeanMarkers",
        json!({ "textDocument": { "uri": alerts } }),
    );
    let markers = result["markers"].as_array().unwrap();
    // 同一行的两个形参各有自己的范围
    assert_eq!(
        markers[0]["range"]["start"],
        position_of(ALERTS, "channel", 0, 0),
        "{result}"
    );
    assert_eq!(
        markers[1]["range"]["start"],
        position_of(ALERTS, "other", 0, 0),
        "{result}"
    );
    assert_eq!(
        bean_markers(&mut client, &alerts),
        [
            "channel toBean -> Sms.java:3 resolved",
            "other toBean -> Email.java:3 candidate, Sms.java:3 candidate",
        ]
    );

    // 另一个文件里去掉 `@Component`（不保存）：通知客户端，`channel` 不再有目标，`other` 只剩 Email
    let sms = project.url("src/app/Sms.java");
    client.open(&sms, SMS);
    client.notifications.clear();
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": sms, "version": 2 },
            "contentChanges": [{ "text": SMS.replace("@Component(\"sms\")\n", "") }],
        }),
    );
    client.wait_notification("java-analyzer/springBeanMarkersChanged", |_| true);
    assert_eq!(
        bean_markers(&mut client, &alerts),
        ["other toBean -> Email.java:3 resolved"]
    );
    client.shutdown();
}

#[test]
fn spring_bean_markers_changed_needs_the_client_capability() {
    let project = spring_project();
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let alerts = project.url("src/app/Alerts.java");
    client.open(&alerts, ALERTS);
    wait_until_loaded(&mut client, &project);
    // 通知合并后会晚一个窗口才发：等过窗口再看有没有收到
    std::thread::sleep(
        crate::global_state::BEAN_MARKERS_CHANGED_DELAY + Duration::from_millis(500),
    );
    assert_eq!(bean_markers(&mut client, &alerts).len(), 2);
    assert!(
        !client
            .notifications
            .iter()
            .any(|n| n.method == "java-analyzer/springBeanMarkersChanged"),
        "{:?}",
        client.notifications
    );
    client.shutdown();
}

#[test]
fn spring_bean_markers_changed_is_coalesced() {
    let project = spring_project();
    let capabilities =
        json!({ "experimental": { "java-analyzer/springBeanMarkersChanged": true } });
    let mut client = Client::start(&project.root, capabilities);
    client.open(&project.url("src/app/Main.java"), MAIN);
    let alerts = project.url("src/app/Alerts.java");
    client.open(&alerts, ALERTS);
    let sms = project.url("src/app/Sms.java");
    client.open(&sms, SMS);
    wait_until_loaded(&mut client, &project);
    // 等导入完成的那次通知发出去再开始计数
    let settle = crate::global_state::BEAN_MARKERS_CHANGED_DELAY + Duration::from_millis(500);
    std::thread::sleep(settle);
    bean_markers(&mut client, &alerts);
    client.notifications.clear();

    // 连续输入：接连几次修改只通知一次
    for version in 2..7 {
        client.notify_raw(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": sms, "version": version },
                "contentChanges": [{ "text": format!("{SMS}// {version}\n") }],
            }),
        );
    }
    client.wait_notification("java-analyzer/springBeanMarkersChanged", |_| true);
    std::thread::sleep(settle);
    bean_markers(&mut client, &alerts);
    let count = |client: &Client| {
        client
            .notifications
            .iter()
            .filter(|n| n.method == "java-analyzer/springBeanMarkersChanged")
            .count()
    };
    assert_eq!(count(&client), 0, "{:?}", client.notifications);

    // 之后单独的一次修改仍然通知一次
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": sms, "version": 7 },
            "contentChanges": [{ "text": SMS }],
        }),
    );
    client.wait_notification("java-analyzer/springBeanMarkersChanged", |_| true);
    client.shutdown();
}

#[test]
fn extract_interface_info_and_edit() {
    let project = TempProject::new(&[(
        "src/app/MainImpl.java",
        "package app;\npublic class MainImpl {\n    public void hello() {}\n    public int count() { return 1; }\n}\n",
    )]);
    let caps = json!({
        "workspace": {
            "workspaceEdit": {
                "documentChanges": true,
                "resourceOperations": ["create", "rename", "delete"],
            },
        },
    });
    let mut client = Client::start(&project.root, caps);
    let url = project.url("src/app/MainImpl.java");
    let text = std::fs::read_to_string(project.path("src/app/MainImpl.java")).unwrap();
    client.open(&url, &text);
    let position = json!({ "line": 1, "character": 16 });

    let info = client.request_raw(
        "java-analyzer/extractInterfaceInfo",
        json!({ "textDocument": { "uri": url }, "position": position }),
    );
    assert_eq!(info["interfaceName"], "Main");
    assert_eq!(info["packages"], json!(["app"]));
    let members = info["members"].as_array().unwrap();
    assert_eq!(members.len(), 2);
    assert_eq!(members[0]["name"], "hello");
    assert_eq!(members[0]["typeName"], "void");
    assert_eq!(members[0]["parameters"], json!([]));
    assert_eq!(members[0]["handleIdentifier"], "hello()");
    let handle = members[0]["handleIdentifier"].as_str().unwrap().to_owned();

    let result = client.request_raw(
        "java-analyzer/extractInterface",
        json!({
            "textDocument": { "uri": url },
            "position": position,
            "name": "Main",
            "package": "app",
            "members": [handle],
        }),
    );
    assert_eq!(result["problems"], json!([]));
    let changes = result["edit"]["documentChanges"].as_array().unwrap();
    assert!(changes
        .iter()
        .any(|c| c["kind"] == "create" && c["uri"].as_str().unwrap().ends_with("/Main.java")));
    let created_uri = changes.iter().find(|c| c["kind"] == "create").unwrap()["uri"].clone();
    let created = changes
        .iter()
        .find(|c| c["edits"].is_array() && c["textDocument"]["uri"] == created_uri)
        .unwrap()["edits"][0]["newText"]
        .as_str()
        .unwrap();
    assert!(created.contains("public interface Main {"));
    assert!(created.contains("void hello();"));
    assert!(!created.contains("count();"));
    let class_edit = changes
        .iter()
        .find(|c| c["edits"].is_array() && c["textDocument"]["uri"] == json!(url))
        .unwrap();
    let edits = class_edit["edits"].as_array().unwrap();
    assert!(edits.iter().any(|e| e["newText"] == " implements Main"));
    assert!(edits.iter().any(|e| e["newText"] == "@Override\n    "));

    // 同名类已存在时只返回问题，编辑为 null（服务器不保存状态，可用同一会话再试）
    let conflict = client.request_raw(
        "java-analyzer/extractInterface",
        json!({
            "textDocument": { "uri": url },
            "position": position,
            "name": "MainImpl",
            "package": "app",
            "members": [handle],
        }),
    );
    assert_eq!(conflict["edit"], Value::Null);
    assert_eq!(conflict["problems"][0]["severity"], "error");

    // 不传 package 时用类所在的包；别的包、关键字、已经不存在的方法都只返回问题
    let request = |client: &mut Client, extra: Value| {
        let mut params =
            json!({ "textDocument": { "uri": url }, "position": position, "name": "Main" });
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        client.request_raw("java-analyzer/extractInterface", params)
    };
    let default_package = request(&mut client, json!({}));
    assert_eq!(default_package["problems"], json!([]));
    assert!(default_package["edit"]["documentChanges"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["edits"][0]["newText"]
            .as_str()
            .is_some_and(|t| t.starts_with("package app;\n"))));
    for extra in [
        json!({ "package": "other" }),
        json!({ "name": "class" }),
        json!({ "members": ["gone()"] }),
    ] {
        let result = request(&mut client, extra.clone());
        assert_eq!(result["edit"], Value::Null, "{extra}");
        assert_eq!(result["problems"][0]["severity"], "error", "{extra}");
    }
    client.shutdown();

    // 客户端不能在编辑里建文件时不给编辑
    let mut client = Client::start(&project.root, json!({}));
    client.open(&url, &text);
    let result = client.request_raw(
        "java-analyzer/extractInterface",
        json!({ "textDocument": { "uri": url }, "position": position, "name": "Main" }),
    );
    assert_eq!(result["edit"], Value::Null);
    assert_eq!(result["problems"][0]["severity"], "error");
    client.shutdown();
}

#[test]
fn change_signature_info_and_edit() {
    let project = TempProject::new(&[
        (
            "src/app/Shape.java",
            "package app;\npublic class Shape {\n    public void scale(String label, double factor) {}\n    public Shape(int size) {}\n}\n",
        ),
        (
            "src/app/Main.java",
            "package app;\nclass Main {\n    void run(Shape shape) { shape.scale(\"x\", 2.0); }\n}\n",
        ),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Shape.java");
    let text = std::fs::read_to_string(project.path("src/app/Shape.java")).unwrap();
    client.open(&url, &text);

    let info = client.request_raw(
        "java-analyzer/changeSignatureInfo",
        json!({ "textDocument": { "uri": url }, "position": { "line": 2, "character": 16 } }),
    );
    assert_eq!(info["isConstructor"], false);
    assert_eq!(info["modifier"], "public");
    assert_eq!(info["returnType"], "void");
    assert_eq!(info["methodName"], "scale");
    assert_eq!(info["parameters"][1]["type"], "double");
    assert_eq!(info["exceptions"], json!([]));

    let ctor = client.request_raw(
        "java-analyzer/changeSignatureInfo",
        json!({ "textDocument": { "uri": url }, "position": { "line": 3, "character": 18 } }),
    );
    assert_eq!(ctor["isConstructor"], true);
    assert_eq!(ctor["returnType"], "");
    assert_eq!(ctor["methodName"], "Shape");

    let result = client.request_raw(
        "java-analyzer/changeSignature",
        json!({
            "textDocument": { "uri": url },
            "position": { "line": 2, "character": 16 },
            "isConstructor": false,
            "modifier": "public",
            "returnType": "void",
            "methodName": "scale",
            "parameters": [
                { "name": "label", "type": "String" },
                { "name": "factor", "type": "double" },
                { "name": "round", "type": "boolean", "defaultValue": "false" },
            ],
            "exceptions": [],
        }),
    );
    assert_eq!(result["problems"], json!([]));
    let json = serde_json::to_string(&result).unwrap();
    assert!(json.contains("boolean round"), "{json}");
    assert!(json.contains("2.0, false"), "{json}");

    // 非法的新签名只返回问题，编辑为 null
    let refused = client.request_raw(
        "java-analyzer/changeSignature",
        json!({
            "textDocument": { "uri": url },
            "position": { "line": 2, "character": 16 },
            "modifier": "public",
            "returnType": "",
            "methodName": "scale",
            "parameters": [],
        }),
    );
    assert_eq!(refused["edit"], Value::Null);
    assert_eq!(refused["problems"][0]["severity"], "error");
    client.shutdown();
}

#[test]
fn pull_up_info_and_edit_move_dependencies() {
    let project = TempProject::new(&[
        (
            "src/app/Animal.java",
            "package app;\npublic class Animal {\n}\n",
        ),
        (
            "src/app/Dog.java",
            "package app;\npublic class Dog extends Animal {\n    int tail;\n    int wag() { return tail; }\n}\n",
        ),
        (
            "src/app/Main.java",
            "package app;\nclass Main {\n    int run(Dog dog) { return dog.wag(); }\n}\n",
        ),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let dog_url = project.url("src/app/Dog.java");
    let dog_text = std::fs::read_to_string(project.path("src/app/Dog.java")).unwrap();
    client.open(&dog_url, &dog_text);

    let info = client.request_raw(
        "java-analyzer/pullUpInfo",
        json!({ "textDocument": { "uri": dog_url }, "position": { "line": 1, "character": 13 } }),
    );
    assert_eq!(info["className"], "Dog");
    assert_eq!(info["targets"][0]["id"], "app.Animal");
    assert!(info["members"]
        .as_array()
        .unwrap()
        .iter()
        .any(|member| member["id"] == "method:wag()"));
    assert!(info["members"]
        .as_array()
        .unwrap()
        .iter()
        .any(|member| member["id"] == "field:tail"));

    let result = client.request_raw(
        "java-analyzer/pullUp",
        json!({
            "textDocument": { "uri": dog_url },
            "position": { "line": 1, "character": 13 },
            "target": "app.Animal",
            "members": [{ "id": "method:wag()", "makeAbstract": false }],
        }),
    );
    assert_eq!(result["problems"], json!([]));
    let json = serde_json::to_string(&result).unwrap();
    assert!(json.contains("int tail;"), "{json}");
    assert!(json.contains("int wag()"), "{json}");
    assert!(json.contains("return tail;"), "{json}");
    client.shutdown();
}

#[test]
fn push_down_info_and_edit_reach_direct_subclasses() {
    let project = TempProject::new(&[
        (
            "src/app/Animal.java",
            "package app;\npublic class Animal {\n    String name;\n    String describe() { return name; }\n}\n",
        ),
        ("src/app/Dog.java", "package app;\npublic class Dog extends Animal {\n}\n"),
        ("src/app/Cat.java", "package app;\npublic class Cat extends Animal {\n}\n"),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Animal.java");
    let text = std::fs::read_to_string(project.path("src/app/Animal.java")).unwrap();
    client.open(&url, &text);

    let info = client.request_raw(
        "java-analyzer/pushDownInfo",
        json!({ "textDocument": { "uri": url }, "position": { "line": 1, "character": 13 } }),
    );
    assert_eq!(info["className"], "Animal");
    let mut targets: Vec<String> = info["targets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|target| target["id"].as_str().unwrap().to_owned())
        .collect();
    targets.sort();
    assert_eq!(targets, ["app.Cat", "app.Dog"]);

    let result = client.request_raw(
        "java-analyzer/pushDown",
        json!({
            "textDocument": { "uri": url },
            "position": { "line": 1, "character": 13 },
            "members": [{ "id": "method:describe()", "makeAbstract": true }],
        }),
    );
    assert_eq!(result["problems"], json!([]));
    let json = serde_json::to_string(&result).unwrap();
    assert!(json.contains("abstract String describe();"), "{json}");
    assert!(json.contains("\"abstract \""), "{json}");
    assert!(json.contains("abstract String describe();"), "{json}");
    assert_eq!(json.matches("@Override").count(), 2, "{json}");
    client.shutdown();
}
