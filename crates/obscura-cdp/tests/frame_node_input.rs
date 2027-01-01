// A child frame numbers its nodes independently of the page. Box, scroll, focus
// and keyboard commands must reach the frame's own document instead of the page
// node that happens to share the number.
#![cfg(feature = "render")]

use obscura_cdp::dispatch::{dispatch, CdpContext};
use obscura_cdp::types::CdpRequest;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const PAGE: &str = "<body style='margin:0'><h1 style='margin:0;height:50px'>a</h1>\
    <input id=outer><div style='height:2000px'></div>\
    <iframe src='/frame' style='border:3px solid;padding:5px;width:300px;height:200px'></iframe></body>";
const FRAME: &str = "<body style='margin:0'><div style='height:40px'></div>\
    <button id=b style='display:block;width:80px;height:30px' \
      onclick=\"document.title='clicked'\">go</button><input id=i></body>";

async fn serve() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let read = socket.read(&mut buf).await.unwrap_or(0);
                let body = if buf[..read].starts_with(b"GET /frame") { FRAME } else { PAGE };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}/")
}

async fn cdp(ctx: &mut CdpContext, method: &str, params: Value) -> Value {
    let resp = dispatch(
        &CdpRequest { id: 1, method: method.into(), params, session_id: Some("s".into()) },
        ctx,
    )
    .await;
    assert!(resp.error.is_none(), "CDP {method} failed: {:?}", resp.error);
    resp.result.unwrap_or_else(|| json!({}))
}

async fn eval(ctx: &mut CdpContext, expression: &str) -> Value {
    cdp(ctx, "Runtime.evaluate", json!({"expression": expression, "returnByValue": true}))
        .await["result"]["value"].clone()
}

async fn object(ctx: &mut CdpContext, expression: &str) -> Value {
    cdp(ctx, "Runtime.evaluate", json!({"expression": expression})).await["result"]["objectId"].clone()
}

#[tokio::test(flavor = "current_thread")]
async fn frame_nodes_resolve_boxes_scroll_and_keyboard_in_their_document() {
    std::env::set_var("OBSCURA_ALLOW_PRIVATE_NETWORK", "1");
    let url = serve().await;
    let mut ctx = CdpContext::new();
    let page = ctx.create_page();
    ctx.sessions.insert("s".into(), page);
    cdp(&mut ctx, "Page.navigate", json!({"url": url, "waitUntil": "load"})).await;

    let button = object(&mut ctx, "document.querySelector('iframe').contentDocument.querySelector('#b')").await;
    cdp(&mut ctx, "DOM.scrollIntoViewIfNeeded", json!({"objectId": button})).await;
    assert!(eval(&mut ctx, "scrollY").await.as_f64().unwrap() > 0.0, "the page scrolls to the frame");

    let expected = eval(&mut ctx, "(() => { const r = document.querySelector('iframe').getBoundingClientRect(); \
        return [r.left + 8, r.top + 48]; })()").await;
    let quads = cdp(&mut ctx, "DOM.getContentQuads", json!({"objectId": button})).await;
    let quad: Vec<f64> = quads["quads"][0].as_array().unwrap().iter().map(|n| n.as_f64().unwrap()).collect();
    assert_eq!(quad[0], expected[0].as_f64().unwrap());
    assert_eq!(quad[1], expected[1].as_f64().unwrap());
    assert_eq!((quad[2] - quad[0], quad[5] - quad[1]), (80.0, 30.0));
    let model = cdp(&mut ctx, "DOM.getBoxModel", json!({"objectId": button})).await;
    assert_eq!(model["model"]["content"], quads["quads"][0]);

    let (x, y) = (quad[0] + 40.0, quad[1] + 15.0);
    for kind in ["mousePressed", "mouseReleased"] {
        cdp(&mut ctx, "Input.dispatchMouseEvent",
            json!({"type": kind, "x": x, "y": y, "button": "left", "clickCount": 1})).await;
    }
    assert_eq!(eval(&mut ctx, "document.querySelector('iframe').contentDocument.title").await, "clicked");

    let input = object(&mut ctx, "document.querySelector('iframe').contentDocument.querySelector('#i')").await;
    cdp(&mut ctx, "DOM.focus", json!({"objectId": input})).await;
    cdp(&mut ctx, "Input.insertText", json!({"text": "ab"})).await;
    cdp(&mut ctx, "Input.dispatchKeyEvent", json!({"type": "keyDown", "key": "c", "code": "KeyC", "text": "c"})).await;
    assert_eq!(eval(&mut ctx, "document.querySelector('iframe').contentDocument.querySelector('#i').value").await, "abc");

    // Focus returning to the page takes the keyboard with it.
    eval(&mut ctx, "document.querySelector('#outer').focus()").await;
    cdp(&mut ctx, "Input.insertText", json!({"text": "z"})).await;
    assert_eq!(eval(&mut ctx, "document.querySelector('#outer').value").await, "z");
    assert_eq!(eval(&mut ctx, "document.querySelector('iframe').contentDocument.querySelector('#i').value").await, "abc");

    cdp(&mut ctx, "Input.setInterceptDrags", json!({"enabled": true})).await;
}
