//! Images that a script adds after the page loaded were only requested once
//! something painted them, so the first screenshot always missed them.

#![cfg(feature = "render")]

use base64::Engine as _;
use obscura_cdp::dispatch::{dispatch, CdpContext};
use obscura_cdp::types::CdpRequest;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const SESSION: &str = "inserted-images";
const RED: [u8; 4] = [255, 0, 0, 255];
const BLANK: [u8; 4] = [255, 255, 255, 255];

async fn cdp(ctx: &mut CdpContext, method: &str, params: Value) -> Value {
    let request = CdpRequest {
        id: 1,
        method: method.into(),
        params,
        session_id: Some(SESSION.into()),
    };
    let response = dispatch(&request, ctx).await;
    assert!(response.error.is_none(), "{method} failed: {:?}", response.error);
    response.result.unwrap_or_else(|| json!({}))
}

/// Serves a blank page, a red picture for `*.svg` after a short delay, and
/// never answers `/held.svg`. Returns the page and the requested paths.
async fn open_blank_page() -> (CdpContext, String, Rc<RefCell<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let requested = Rc::new(RefCell::new(Vec::new()));
    let log = requested.clone();
    tokio::task::spawn_local(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let log = log.clone();
            tokio::task::spawn_local(async move {
                let mut buffer = [0; 4096];
                let read = stream.read(&mut buffer).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                let path = request.split(' ').nth(1).unwrap_or("").to_string();
                log.borrow_mut().push(path.clone());
                if path == "/held.svg" {
                    let _ = stream.read(&mut buffer).await;
                    return;
                }
                let (kind, body) = if path.ends_with(".svg") {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    ("image/svg+xml", "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'><rect width='20' height='20' fill='#f00'/></svg>")
                } else {
                    ("text/html", "<!doctype html><style>body{margin:0;background:#fff}img,div{display:block;width:20px;height:20px}</style><body></body>")
                };
                let _ = stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
            });
        }
    });
    let context = obscura_browser::context::BrowserContext::with_storage_and_network(
        "inserted-images-test".into(), None, false, None, None, true,
    );
    let mut ctx = CdpContext::new_with_shared_context(std::sync::Arc::new(context));
    let page_id = ctx.create_page();
    ctx.sessions.insert(SESSION.into(), page_id.clone());
    cdp(&mut ctx, "Page.navigate", json!({"url": format!("http://{address}/")})).await;
    (ctx, page_id, requested)
}

async fn insert(ctx: &mut CdpContext, html: &str) {
    let expression = format!("document.body.innerHTML = {}", json!(html));
    cdp(ctx, "Runtime.evaluate", json!({ "expression": expression })).await;
}

async fn screenshot(ctx: &mut CdpContext) -> image::RgbaImage {
    let result = cdp(ctx, "Page.captureScreenshot", json!({})).await;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(result["data"].as_str().unwrap())
        .unwrap();
    image::load_from_memory(&bytes).unwrap().into_rgba8()
}

#[tokio::test(flavor = "current_thread")]
async fn an_inserted_image_is_requested_without_a_capture() {
    tokio::task::LocalSet::new().run_until(async {
        let (mut ctx, page_id, requested) = open_blank_page().await;
        insert(&mut ctx, "<img src='/a.svg'>").await;
        let page = ctx.get_page_mut(&page_id).unwrap();
        for _ in 0..50 {
            if requested.borrow().iter().any(|path| path == "/a.svg") {
                break;
            }
            let _ = tokio::time::timeout(
                Duration::from_millis(40),
                page.run_autonomous_event_loop_turn(),
            )
            .await;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let count = requested.borrow().iter().filter(|path| *path == "/a.svg").count();
        assert_eq!(count, 1, "{:?}", requested.borrow());
    }).await;
}

#[tokio::test(flavor = "current_thread")]
async fn the_first_screenshot_shows_images_and_backgrounds_just_inserted() {
    tokio::task::LocalSet::new().run_until(async {
        let (mut ctx, _, requested) = open_blank_page().await;
        insert(&mut ctx, "<img src='/a.svg'><div style='background:url(/b.svg)'></div>").await;
        let shot = screenshot(&mut ctx).await;
        assert_eq!(shot.get_pixel(10, 10).0, RED, "image; {:?}", requested.borrow());
        assert_eq!(shot.get_pixel(10, 30).0, RED, "background; {:?}", requested.borrow());
        assert_eq!(shot.get_pixel(10, 50).0, BLANK);
    }).await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_response_that_never_ends_delays_only_one_screenshot() {
    tokio::task::LocalSet::new().run_until(async {
        let (mut ctx, _, _) = open_blank_page().await;
        insert(&mut ctx, "<img src='/held.svg'><img src='/a.svg'>").await;
        let started = Instant::now();
        let shot = screenshot(&mut ctx).await;
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        assert_eq!(shot.get_pixel(10, 30).0, RED);
        tokio::time::sleep(Duration::from_millis(1_600)).await;
        let started = Instant::now();
        screenshot(&mut ctx).await;
        assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
    }).await;
}
