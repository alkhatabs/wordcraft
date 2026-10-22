//! Host-page bridge (Siraaj R&D): lets the page that embeds WordCraft open a document, drive the
//! editor as a chat member and receive saved bytes, over `postMessage`. It replaces the desktop's
//! TCP control port, which a browser cannot open.
//!
//! Parent → editor (`event.source` must be `window.parent`):
//! - `{type: "siraaj.open", name, bytes: ArrayBuffer}`: open a document.
//! - `{type: "siraaj.join", id, handle}`: start the chat and seat `handle` (e.g. `@siraaj`).
//! - `{type: "siraaj.control", id, as: "agent"|"host", handle?, method, params}`: one control
//!   request; as `agent` it goes through the chat gate (tracked changes under the agent's name).
//!
//! Editor → parent: `siraaj.ready`, `siraaj.reply {id, reply}`, `siraaj.saved {name, bytes}`,
//! `siraaj.dirty {dirty}`, `siraaj.selection {first, last}` (top-level body blocks the selection
//! covers; both -1 when nothing is selected).

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};

use serde_json::{Value, json};
use wasm_bindgen::JsCast as _;
use wasm_bindgen::JsValue;
use wordcraft_chat::{Chat, Env, Hub, Port, Principal};
use wordcraft_ui_egui::{ControlRequest, Inbox};

pub struct WebEnv;

impl Env for WebEnv {
    fn now_ms(&self) -> u64 {
        js_sys::Date::now() as u64
    }
    fn random(&self, buf: &mut [u8]) -> Result<(), String> {
        getrandom::fill(buf).map_err(|e| e.to_string())
    }
}

/// There is no socket in a browser: the "port" is just an open flag the chat reads.
#[derive(Default)]
pub struct WebPort(AtomicBool);

impl Port for WebPort {
    fn open(&self) -> Result<String, String> {
        self.0.store(true, Ordering::SeqCst);
        Ok("siraaj-bridge".into())
    }
    fn close(&self) {
        self.0.store(false, Ordering::SeqCst);
    }
    fn address(&self) -> Option<String> {
        self.0.load(Ordering::SeqCst).then(|| "siraaj-bridge".to_string())
    }
}

type Pending = Rc<RefCell<Vec<(JsValue, Receiver<Value>)>>>;

pub struct Bridge {
    pub chat: Arc<Chat>,
    pending: Pending,
}

fn post(msg: &JsValue, transfer: Option<&JsValue>) {
    let Some(window) = web_sys::window() else { return };
    let Some(parent) = window.parent().ok().flatten() else { return };
    // The host page is served from the same origin as the editor; never broadcast to others.
    let Ok(origin) = window.location().origin() else { return };
    let _ = match transfer {
        Some(t) => parent.post_message_with_transfer(msg, &origin, &js_sys::Array::of1(t)),
        None => parent.post_message(msg, &origin),
    };
}

fn message(ty: &str, fields: &[(&str, JsValue)]) -> JsValue {
    let o = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&o, &"type".into(), &ty.into());
    for (k, v) in fields {
        let _ = js_sys::Reflect::set(&o, &(*k).into(), v);
    }
    o.into()
}

fn json_to_js(v: &Value) -> JsValue {
    js_sys::JSON::parse(&v.to_string()).unwrap_or(JsValue::NULL)
}

fn js_to_json(v: &JsValue) -> Value {
    js_sys::JSON::stringify(v).ok().and_then(|s| s.as_string()).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null)
}

fn field(o: &JsValue, k: &str) -> JsValue {
    js_sys::Reflect::get(o, &k.into()).unwrap_or(JsValue::UNDEFINED)
}

/// Saved or exported bytes go to the parent page instead of a browser download.
pub fn save_to_parent(name: &str, bytes: &[u8]) -> Result<(), String> {
    let buf = js_sys::Uint8Array::from(bytes).buffer();
    let msg = message("siraaj.saved", &[("name", name.into()), ("bytes", buf.clone().into())]);
    post(&msg, Some(&buf.into()));
    Ok(())
}

pub fn report_dirty(dirty: bool) {
    post(&message("siraaj.dirty", &[("dirty", dirty.into())]), None);
}

/// The body blocks a selection covers, or `None` for a caret or a selection outside the body.
pub fn report_selection(blocks: Option<(usize, usize)>) {
    let (first, last) = blocks.map_or((-1.0, -1.0), |(a, b)| (a as f64, b as f64));
    post(&message("siraaj.selection", &[("first", first.into()), ("last", last.into())]), None);
}

/// Starts the listener. Control requests arrive on the returned receiver (give it to
/// `WordApp::with_control`); call [`Bridge::poll_replies`] after each pass to answer them.
pub fn start(inbox: Inbox, ctx: egui::Context) -> (Bridge, Receiver<ControlRequest>) {
    let hub = Hub::new(Arc::new(WebEnv));
    let repaint = ctx.clone();
    hub.set_notify(Box::new(move || repaint.request_repaint()));
    let chat = Arc::new(Chat::new(hub, Arc::new(WebPort::default())));
    let (tx, rx): (Sender<ControlRequest>, Receiver<ControlRequest>) = std::sync::mpsc::channel();
    let pending: Pending = Rc::default();
    let (chat_l, pending_l) = (chat.clone(), pending.clone());
    let on_message = wasm_bindgen::closure::Closure::<dyn FnMut(web_sys::MessageEvent)>::new(move |e: web_sys::MessageEvent| {
        let parent = web_sys::window().and_then(|w| w.parent().ok().flatten());
        let from_parent = match (e.source(), parent) {
            (Some(s), Some(p)) => js_sys::Object::is(&s, &p),
            _ => false,
        };
        if !from_parent {
            return;
        }
        let data = e.data();
        let id = field(&data, "id");
        match field(&data, "type").as_string().as_deref() {
            Some("siraaj.open") => {
                let name = field(&data, "name").as_string().unwrap_or_else(|| "document.docx".into());
                let bytes = js_sys::Uint8Array::new(&field(&data, "bytes")).to_vec();
                inbox.lock().unwrap_or_else(|e| e.into_inner()).push((name, bytes));
            }
            Some("siraaj.join") => {
                let handle = field(&data, "handle").as_string().unwrap_or_else(|| "@siraaj".into());
                let reply = join(&chat_l, &handle);
                post(&message("siraaj.reply", &[("id", id), ("reply", json_to_js(&reply))]), None);
            }
            Some("siraaj.control") => {
                let method = field(&data, "method").as_string().unwrap_or_default();
                let params = Some(js_to_json(&field(&data, "params"))).filter(|v| !v.is_null()).unwrap_or(json!({}));
                let (mut req, reply_rx) = ControlRequest::new(method, params);
                if field(&data, "as").as_string().as_deref() == Some("agent") {
                    let handle = field(&data, "handle").as_string().unwrap_or_else(|| "@siraaj".into());
                    req = req.with_principal(Principal::Member(handle));
                }
                if tx.send(req).is_ok() {
                    pending_l.borrow_mut().push((id, reply_rx));
                }
            }
            _ => {}
        }
        ctx.request_repaint();
    });
    if let Some(w) = web_sys::window() {
        let _ = w.add_event_listener_with_callback("message", on_message.as_ref().unchecked_ref());
    }
    on_message.forget();
    post(&message("siraaj.ready", &[]), None);
    (Bridge { chat, pending }, rx)
}

fn join(chat: &Chat, handle: &str) -> Value {
    if !chat.hub().is_open() {
        if let Err(e) = chat.start() {
            return json!({"ok": false, "error": e});
        }
    }
    match chat.invite(handle).and_then(|inv| chat.hub().join(&inv.code).map_err(|e| e.to_string())) {
        Ok((handle, _key)) => json!({"ok": true, "result": {"handle": handle}}),
        Err(e) => json!({"ok": false, "error": e}),
    }
}

impl Bridge {
    pub fn poll_replies(&self) {
        self.pending.borrow_mut().retain(|(id, rx)| match rx.try_recv() {
            Ok(v) => {
                post(&message("siraaj.reply", &[("id", id.clone()), ("reply", json_to_js(&v))]), None);
                false
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => true,
            Err(_) => false,
        });
    }
}
