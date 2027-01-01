//! What a page needs from its DevTools client: an answer to a dialog, and
//! someone to notice its windows and take its downloads.
//!
//! A dialog blocks the page's thread inside V8, so the answer cannot arrive
//! through the command queue that thread drains. The socket thread hands it
//! over through [`ConnectionRoutes`] instead.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, LockResult, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use obscura_js::host::{DialogRequest, PageHost, PageRequest};
use obscura_js::ops::PendingNavigation;
use serde_json::{json, Value};
use tokio::sync::mpsc::UnboundedSender;

use crate::dispatch::CdpContext;
use crate::downloads::DownloadSettings;
use crate::types::{CdpEvent, CdpRequest, CdpResponse};

const DEFAULT_DIALOG_TIMEOUT_MS: u64 = 300_000;

fn dialog_timeout() -> Duration {
    Duration::from_millis(std::env::var("OBSCURA_DIALOG_TIMEOUT_MS").ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_DIALOG_TIMEOUT_MS))
}

/// State the socket thread and the page threads of one connection share.
/// Take `sessions` before `state` when both are needed.
#[derive(Default)]
pub(crate) struct ConnectionRoutes {
    sessions: Mutex<HashMap<String, String>>, // session_id -> page_id
    state: Mutex<HostState>,
    answered: Condvar,
}

#[derive(Default)]
struct HostState {
    sink: Option<UnboundedSender<String>>,
    /// Sessions that called Page.enable, and so see dialogs open.
    page_sessions: HashSet<String>,
    /// Browser sessions that asked to hear about new targets.
    target_watchers: HashSet<Option<String>>,
    /// New windows waiting for Runtime.runIfWaitingForDebugger.
    held_pages: HashSet<String>,
    /// Download settings by browser context.
    downloads: HashMap<String, DownloadSettings>,
    dialog: Option<OpenDialog>,
}

struct OpenDialog {
    page_id: String,
    /// `Some(None)` is a dismissal, `Some(Some(text))` an acceptance.
    reply: Option<Option<String>>,
}

impl ConnectionRoutes {
    pub(crate) fn lock(&self) -> LockResult<MutexGuard<'_, HashMap<String, String>>> {
        self.sessions.lock()
    }

    fn state(&self) -> MutexGuard<'_, HostState> {
        self.state.lock().unwrap()
    }

    pub(crate) fn connect(&self, sink: UnboundedSender<String>) {
        self.state().sink = Some(sink);
    }

    /// The client left: release a page blocked on a dialog it will not answer.
    pub(crate) fn disconnect(&self) {
        let mut state = self.state();
        state.sink = None;
        Self::answer(&mut state, None);
        self.answered.notify_all();
    }

    fn answer(state: &mut HostState, reply: Option<String>) {
        if let Some(dialog) = &mut state.dialog {
            dialog.reply.get_or_insert(reply);
        }
    }

    fn session_page(&self, session: &Option<String>) -> Option<String> {
        self.sessions.lock().unwrap().get(session.as_ref()?).cloned()
    }

    /// See a command before it is queued. Returns the response to the one
    /// command that cannot wait its turn: the answer to an open dialog.
    pub(crate) fn observe(&self, request: &CdpRequest) -> Option<CdpResponse> {
        let flag = |name: &str| request.params.get(name).and_then(Value::as_bool) == Some(true);
        match request.method.as_str() {
            "Page.enable" => {
                self.state().page_sessions.extend(request.session_id.clone());
            }
            "Page.disable" => {
                if let Some(session) = &request.session_id { self.state().page_sessions.remove(session); }
            }
            "Target.setAutoAttach" | "Target.setDiscoverTargets" => {
                let browser_scope = request.session_id.is_none()
                    || self.session_page(&request.session_id).as_deref() == Some("browser");
                // Turning one of them off leaves the other unknown, so only
                // ever start watching; an unseen window does no harm.
                if browser_scope && (flag("autoAttach") || flag("discover")) {
                    self.state().target_watchers.insert(request.session_id.clone());
                }
            }
            "Page.handleJavaScriptDialog" => {
                let page = self.session_page(&request.session_id)?;
                let mut state = self.state();
                let dialog = state.dialog.as_mut()
                    .filter(|dialog| dialog.page_id == page && dialog.reply.is_none())?;
                let Some(accept) = request.params.get("accept").and_then(Value::as_bool) else {
                    return Some(CdpResponse::error(request.id, -32602, "accept required".into(),
                        request.session_id.clone()));
                };
                dialog.reply = Some(accept.then(|| request.params.get("promptText")
                    .and_then(Value::as_str).unwrap_or_default().to_string()));
                self.answered.notify_all();
                return Some(CdpResponse::success(request.id, json!({}), request.session_id.clone()));
            }
            "Page.close" | "Runtime.terminateExecution" => {
                let page = self.session_page(&request.session_id);
                self.dismiss(|dialog| Some(&dialog.page_id) == page.as_ref());
            }
            "Target.closeTarget" => {
                let target = request.params.get("targetId").and_then(Value::as_str);
                self.dismiss(|dialog| Some(dialog.page_id.as_str()) == target);
            }
            "Target.disposeBrowserContext" | "Browser.close" => self.dismiss(|_| true),
            _ => {}
        }
        None
    }

    fn dismiss(&self, applies: impl Fn(&OpenDialog) -> bool) {
        let mut state = self.state();
        if state.dialog.as_ref().is_some_and(applies) {
            Self::answer(&mut state, None);
            self.answered.notify_all();
        }
    }

    pub(crate) fn hold(&self, page_id: &str) {
        self.state().held_pages.insert(page_id.to_string());
    }

    pub(crate) fn release(&self, page_id: &str) {
        self.state().held_pages.remove(page_id);
    }

    pub(crate) fn holds(&self, page_id: &str) -> bool {
        self.state().held_pages.contains(page_id)
    }

    pub(crate) fn holds_session(&self, session: &Option<String>) -> bool {
        self.session_page(session).is_some_and(|page| self.holds(&page))
    }

    pub(crate) fn download_settings(&self, context_id: &str) -> Option<DownloadSettings> {
        self.state().downloads.get(context_id).cloned()
    }

    pub(crate) fn set_download_settings(&self, context_id: &str, settings: Option<DownloadSettings>) {
        let mut state = self.state();
        match settings {
            Some(settings) => state.downloads.insert(context_id.to_string(), settings),
            None => state.downloads.remove(context_id),
        };
    }

    /// Only a live client can answer for a page; embedders and tests that
    /// drive a context directly keep the headless defaults.
    pub(crate) fn page_host(routes: &Arc<Self>, page_id: &str, context_id: &str) -> Option<Arc<dyn PageHost>> {
        routes.state().sink.as_ref()?;
        Some(Arc::new(CdpPageHost {
            routes: routes.clone(),
            page_id: page_id.to_string(),
            context_id: context_id.to_string(),
        }))
    }
}

struct CdpPageHost {
    routes: Arc<ConnectionRoutes>,
    page_id: String,
    context_id: String,
}

fn send_to(sink: &UnboundedSender<String>, sessions: &[String], method: &str, params: Value) {
    for session in sessions {
        let event = CdpEvent::with_session(method, params.clone(), session.clone());
        if let Ok(text) = serde_json::to_string(&event) { let _ = sink.send(text); }
    }
}

impl PageHost for CdpPageHost {
    fn dialog(&self, request: DialogRequest<'_>) -> Option<Option<String>> {
        let mut sessions: Vec<String> = self.routes.sessions.lock().unwrap().iter()
            .filter(|(_, page)| **page == self.page_id)
            .map(|(session, _)| session.clone())
            .collect();
        sessions.sort_unstable();
        let mut state = self.routes.state();
        sessions.retain(|session| state.page_sessions.contains(session));
        if sessions.is_empty() || state.dialog.is_some() { return None; }
        let sink = state.sink.clone()?;

        let _paused = obscura_js::cdp_watchdog::pause_current_thread();
        state.dialog = Some(OpenDialog { page_id: self.page_id.clone(), reply: None });
        send_to(&sink, &sessions, "Page.javascriptDialogOpening", json!({
            "url": request.url,
            "frameId": self.page_id,
            "message": request.message,
            "type": request.kind,
            "hasBrowserHandler": false,
            "defaultPrompt": request.default_prompt,
        }));

        let deadline = Instant::now() + dialog_timeout();
        let reply = loop {
            if let Some(reply) = state.dialog.as_mut().and_then(|dialog| dialog.reply.take()) { break reply; }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                tracing::warn!("a {} dialog went unanswered; dismissing it", request.kind);
                break None;
            }
            state = self.routes.answered.wait_timeout(state, left).unwrap().0;
        };
        state.dialog = None;
        drop(state);

        send_to(&sink, &sessions, "Page.javascriptDialogClosed", json!({
            "frameId": self.page_id,
            "result": reply.is_some(),
            "userInput": reply.as_deref().unwrap_or_default(),
        }));
        Some(reply)
    }

    fn accepts_windows(&self) -> bool {
        let state = self.routes.state();
        state.sink.is_some() && !state.target_watchers.is_empty()
    }

    fn accepts_downloads(&self) -> bool {
        self.routes.state().downloads.contains_key(&self.context_id)
    }
}

/// Carry out what pages asked for since the last turn.
pub(crate) async fn serve_page_requests(ctx: &mut CdpContext) {
    let mut requests = Vec::new();
    for page in &ctx.pages {
        requests.extend(page.take_page_requests().into_iter().map(|request| (page.id.clone(), request)));
    }
    for (page_id, request) in requests {
        match request {
            PageRequest::Open { window, navigation } => {
                crate::domains::target::open_window(ctx, &page_id, window, navigation);
            }
            PageRequest::Steer { window, url } => {
                let Some(target) = ctx.windows.get(&window).cloned() else { continue; };
                if url.trim_start().to_ascii_lowercase().starts_with("javascript:") { continue; }
                let Some(page) = ctx.get_page_mut(&target) else { continue; };
                page.queue_navigation(PendingNavigation {
                    url, method: "GET".into(), body: Vec::new(), content_type: None,
                });
            }
            PageRequest::Close { window } => {
                if let Some(target) = ctx.windows.get(&window).cloned() {
                    crate::domains::target::close_target(ctx, &target);
                }
            }
            // As in a browser, a script may close only a window a script opened.
            PageRequest::CloseSelf => {
                if ctx.page_openers.contains_key(&page_id) {
                    crate::domains::target::close_target(ctx, &page_id);
                }
            }
            PageRequest::Download { url, name, bytes } => {
                crate::downloads::save_link(ctx, &page_id, &url, &name, bytes).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(method: &str, params: Value) -> CdpRequest {
        CdpRequest { id: 1, method: method.into(), params, session_id: Some("s".into()) }
    }

    fn ask(routes: &Arc<ConnectionRoutes>) -> std::thread::JoinHandle<Option<Option<String>>> {
        let host = ConnectionRoutes::page_host(routes, "p", "c").unwrap();
        std::thread::spawn(move || host.dialog(DialogRequest {
            kind: "prompt", message: "m", default_prompt: "", url: "about:blank",
        }))
    }

    fn connected() -> (Arc<ConnectionRoutes>, tokio::sync::mpsc::UnboundedReceiver<String>) {
        let routes = Arc::new(ConnectionRoutes::default());
        let (sink, events) = tokio::sync::mpsc::unbounded_channel();
        routes.connect(sink);
        routes.lock().unwrap().insert("s".into(), "p".into());
        (routes, events)
    }

    #[test]
    fn a_page_without_a_client_has_no_host() {
        assert!(ConnectionRoutes::page_host(&Arc::default(), "p", "c").is_none());
    }

    #[test]
    fn a_dialog_nobody_listens_for_returns_at_once() {
        let (routes, _events) = connected();
        assert_eq!(ask(&routes).join().unwrap(), None);
    }

    #[test]
    fn a_dialog_waits_for_its_answer_and_is_released_when_the_client_leaves() {
        let (routes, mut events) = connected();
        assert!(routes.observe(&request("Page.enable", json!({}))).is_none());

        let asking = ask(&routes);
        assert!(events.blocking_recv().unwrap().contains("Page.javascriptDialogOpening"));
        let answer = request("Page.handleJavaScriptDialog", json!({"accept": true, "promptText": "ok"}));
        assert!(routes.observe(&answer).unwrap().error.is_none());
        assert_eq!(asking.join().unwrap(), Some(Some("ok".into())));
        assert!(events.blocking_recv().unwrap().contains("Page.javascriptDialogClosed"));
        // With no dialog open the command goes to the beforeunload handler.
        assert!(routes.observe(&answer).is_none());

        let asking = ask(&routes);
        assert!(events.blocking_recv().unwrap().contains("Page.javascriptDialogOpening"));
        routes.disconnect();
        assert_eq!(asking.join().unwrap(), Some(None));
    }
}
