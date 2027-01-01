//! Dialogs, script-opened windows and downloads, over a real socket: each of
//! them needs the client to answer, or act, while the page is still running.

use std::io::{Read, Write};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};

const PAGE: &str = r#"<!doctype html><title>start</title>
<a id="tab" href="/second" target="_blank">tab</a>
<a id="file" href="/report" download>file</a>
<a id="named" href="/plain" download="chosen.txt">named</a>"#;

fn serve_site() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut request = [0; 8192];
            let length = stream.read(&mut request).unwrap_or(0);
            let request = String::from_utf8_lossy(&request[..length]).into_owned();
            let path = request.split(' ').nth(1).unwrap_or("/").to_string();
            let (headers, body) = match path.as_str() {
                "/second" => ("Content-Type: text/html", "<!doctype html><title>second</title>"),
                "/report" => ("Content-Type: text/csv\r\nContent-Disposition: attachment; filename=\"report.csv\"", "a,b"),
                "/plain" => ("Content-Type: text/plain", "plain"),
                "/binary" => ("Content-Type: application/octet-stream", "binary"),
                _ => ("Content-Type: text/html", PAGE),
            };
            let _ = write!(stream, "HTTP/1.1 200 OK\r\n{headers}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        }
    });
    port
}

struct Client {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    inbox: Vec<Value>,
    next_id: u64,
}

impl Client {
    async fn connect() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        tokio::task::spawn_local(async move { let _ = obscura_cdp::server::start(port).await; });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            match connect_async(format!("ws://127.0.0.1:{port}/devtools/browser")).await {
                Ok((ws, _)) => return Client { ws, inbox: Vec::new(), next_id: 0 },
                Err(error) => {
                    assert!(tokio::time::Instant::now() < deadline, "server failed: {error}");
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        }
    }

    async fn send(&mut self, session: Option<&str>, method: &str, params: Value) -> u64 {
        self.next_id += 1;
        let mut request = json!({"id": self.next_id, "method": method, "params": params});
        if let Some(session) = session { request["sessionId"] = json!(session); }
        self.ws.send(Message::Text(request.to_string().into())).await.unwrap();
        self.next_id
    }

    async fn wait(&mut self, what: &str, matches: impl Fn(&Value) -> bool) -> Value {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(index) = self.inbox.iter().position(&matches) { return self.inbox.remove(index); }
            let frame = tokio::time::timeout_at(deadline, self.ws.next()).await
                .unwrap_or_else(|_| panic!("timed out waiting for {what}; got {:#?}", self.inbox))
                .expect("socket closed").unwrap();
            if let Message::Text(text) = frame { self.inbox.push(serde_json::from_str(&text).unwrap()); }
        }
    }

    async fn event(&mut self, method: &str) -> Value {
        self.wait(method, |message| message["method"] == method).await
    }

    async fn reply(&mut self, id: u64) -> Value {
        self.wait("a reply", |message| message["id"] == id).await
    }

    async fn call(&mut self, session: Option<&str>, method: &str, params: Value) -> Value {
        let id = self.send(session, method, params).await;
        let reply = self.reply(id).await;
        assert!(reply["error"].is_null(), "{method} failed: {reply}");
        reply["result"].clone()
    }

    async fn evaluate(&mut self, session: &str, expression: &str) -> Value {
        self.call(Some(session), "Runtime.evaluate",
            json!({"expression": expression, "returnByValue": true})).await["result"]["value"].clone()
    }

    async fn open(&mut self, url: &str) -> String {
        let target = self.call(None, "Target.createTarget", json!({"url": "about:blank"})).await;
        let attached = self.call(None, "Target.attachToTarget",
            json!({"targetId": target["targetId"], "flatten": true})).await;
        let session = attached["sessionId"].as_str().unwrap().to_string();
        self.call(Some(&session), "Page.navigate", json!({"url": url})).await;
        session
    }
}

fn run(test: impl std::future::Future<Output = ()>) {
    std::env::set_var("OBSCURA_ALLOW_PRIVATE_NETWORK", "1");
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    tokio::task::LocalSet::new().block_on(&runtime, test);
}

#[test]
fn a_dialog_blocks_the_script_until_the_client_answers() {
    let site = serve_site();
    run(async move {
        let mut client = Client::connect().await;
        let session = client.open(&format!("http://127.0.0.1:{site}/")).await;
        // Nobody listens for dialogs yet, so none may block.
        assert_eq!(client.evaluate(&session, "confirm('unseen')").await, false);

        client.call(Some(&session), "Page.enable", json!({})).await;
        for (expression, kind, answer, expected) in [
            ("confirm('sure?')", "confirm", json!({"accept": true}), json!(true)),
            ("confirm('sure?')", "confirm", json!({"accept": false}), json!(false)),
            ("prompt('sure?', 'x')", "prompt", json!({"accept": true, "promptText": "typed"}), json!("typed")),
            ("prompt('sure?', 'x')", "prompt", json!({"accept": false}), json!(null)),
            ("alert('sure?'), 'after'", "alert", json!({"accept": true}), json!("after")),
        ] {
            let evaluation = client.send(Some(&session), "Runtime.evaluate",
                json!({"expression": expression, "returnByValue": true})).await;
            let opening = client.event("Page.javascriptDialogOpening").await;
            assert_eq!(opening["sessionId"], session.as_str());
            assert_eq!(opening["params"]["type"], kind);
            assert_eq!(opening["params"]["message"], "sure?");
            client.call(Some(&session), "Page.handleJavaScriptDialog", answer).await;
            client.event("Page.javascriptDialogClosed").await;
            assert_eq!(client.reply(evaluation).await["result"]["result"]["value"], expected, "{expression}");
        }
    });
}

#[test]
fn a_link_to_a_new_window_opens_a_page_its_client_can_drive() {
    let site = serve_site();
    run(async move {
        let mut client = Client::connect().await;
        let opener = client.open(&format!("http://127.0.0.1:{site}/")).await;
        client.call(None, "Target.setAutoAttach",
            json!({"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true})).await;
        client.inbox.clear();

        client.evaluate(&opener, "document.getElementById('tab').click()").await;
        let attached = client.event("Target.attachedToTarget").await;
        let info = &attached["params"]["targetInfo"];
        assert!(info["openerId"].is_string(), "{attached}");
        assert_eq!(attached["params"]["waitingForDebugger"], true);
        let window = attached["params"]["sessionId"].as_str().unwrap().to_string();

        // Held: the client still has time to install its scripts.
        client.call(Some(&window), "Page.enable", json!({})).await;
        let tree = client.call(Some(&window), "Page.getFrameTree", json!({})).await;
        assert_eq!(tree["frameTree"]["frame"]["url"], ":");
        client.call(Some(&window), "Runtime.runIfWaitingForDebugger", json!({})).await;
        client.wait("the new window's load", |message|
            message["method"] == "Page.loadEventFired" && message["sessionId"] == window.as_str()).await;
        assert_eq!(client.evaluate(&window, "document.title").await, "second");
        assert_eq!(client.evaluate(&opener, "document.title").await, "start");

        // A handle from window.open() steers and closes the same page.
        client.evaluate(&opener, "globalThis.w = window.open('about:blank'); !!w").await;
        let blank = client.event("Target.attachedToTarget").await;
        let target = blank["params"]["targetInfo"]["targetId"].clone();
        client.evaluate(&opener, "w.close()").await;
        client.wait("the window to close", |message|
            message["method"] == "Target.targetDestroyed" && message["params"]["targetId"] == target).await;
    });
}

#[test]
fn downloads_reach_the_directory_the_client_chose() {
    let site = serve_site();
    let directory = std::env::temp_dir().join(format!("obscura-downloads-{}", uuid::Uuid::new_v4()));
    let saved = directory.clone();
    run(async move {
        let mut client = Client::connect().await;
        let session = client.open(&format!("http://127.0.0.1:{site}/")).await;
        client.call(None, "Browser.setDownloadBehavior", json!({
            "behavior": "allowAndName", "downloadPath": saved.to_str().unwrap(), "eventsEnabled": true,
        })).await;

        let blob = "const a = document.createElement('a'); a.download = 'made.bin'; \
            a.href = URL.createObjectURL(new Blob([new Uint8Array([0, 255, 7])])); a.click()";
        for (action, name, bytes) in [
            ("document.getElementById('file').click()", "report.csv", &b"a,b"[..]),
            ("document.getElementById('named').click()", "chosen.txt", b"plain"),
            (blob, "made.bin", &[0, 255, 7]),
        ] {
            client.evaluate(&session, action).await;
            expect_download(&mut client, &saved, name, bytes).await;
        }

        // Navigating to a file saves it and leaves the document alone.
        for (path, name, bytes) in [("report", "report.csv", &b"a,b"[..]), ("binary", "binary", b"binary")] {
            let navigated = client.call(Some(&session), "Page.navigate",
                json!({"url": format!("http://127.0.0.1:{site}/{path}")})).await;
            assert_eq!(navigated["errorText"], "net::ERR_ABORTED", "{navigated}");
            assert_eq!(navigated["isDownload"], true);
            expect_download(&mut client, &saved, name, bytes).await;
            assert_eq!(client.evaluate(&session, "document.title").await, "start");
        }

        // A suggested name never leaves the directory.
        client.evaluate(&session, "{ const a = document.createElement('a'); a.download = '../up.txt'; \
            a.href = 'data:text/plain;base64,w6k='; a.click() }").await;
        expect_download(&mut client, &saved, "up.txt", "é".as_bytes()).await;
    });
    std::fs::remove_dir_all(directory).unwrap();
}

async fn expect_download(client: &mut Client, directory: &std::path::Path, name: &str, bytes: &[u8]) {
    let begin = client.event("Browser.downloadWillBegin").await;
    assert_eq!(begin["params"]["suggestedFilename"], name);
    let progress = client.event("Browser.downloadProgress").await;
    assert_eq!(progress["params"]["state"], "completed", "{progress}");
    assert_eq!(progress["params"]["guid"], begin["params"]["guid"]);
    let file = directory.join(begin["params"]["guid"].as_str().unwrap());
    assert_eq!(std::fs::read(file).unwrap(), bytes, "{name}");
}
