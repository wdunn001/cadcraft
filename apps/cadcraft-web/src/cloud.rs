//! CollabCraft from the browser build.
//!
//! Same jobs and events as the desktop worker ([`cadcraft::cloud`]), but the
//! client is async and the session rides the cookie the service set at
//! sign-in. There is no device flow and no token file.

use std::cell::Cell;
use std::rc::Rc;

use cadcraft_ui_egui::cloud::{Account, CloudBackend, Event, Fault, Job, Post};
use craft_cloud_client::{Client, Error};
use wasm_bindgen::JsCast as _;
use wasm_bindgen_futures::spawn_local;

/// Hands cloud jobs to async tasks. Cheap to clone.
#[derive(Clone)]
pub struct Service {
    client: Client,
    ctx: egui::Context,
    /// Updated on the UI thread each frame; read when an expired session is detected.
    session_dirty: Rc<Cell<bool>>,
}

impl Service {
    /// Always available when the app is served by CollabCraft on the same
    /// origin. The page names the service; nothing is compiled in.
    pub fn new(ctx: egui::Context, session_dirty: Rc<Cell<bool>>) -> Service {
        log::info!("cloud storage through {}", Client::from_page().base());
        Service { client: Client::from_page(), ctx, session_dirty }
    }
}

/// Whether this page is meant to talk to CollabCraft.
///
/// `Client::from_page()` falls back to the page origin when no
/// `<meta name="craft-cloud-url">` is present, which is correct for a build
/// CollabCraft itself serves, but wrong for a standalone wasm host (trunk,
/// a static mirror) that has no `/auth/login`. Connect when any of these
/// same-origin / explicit signals is present:
/// - `<meta name="craft-cloud-url">` (page served elsewhere, pointing at CollabCraft)
/// - `collabcraft_app` cookie (set by CollabCraft on `/<app>/…` responses; not HttpOnly,
///   unlike `collabcraft_session`)
/// - path `/cadcraft/…` (CollabCraft's app URL layout, covers the first paint before
///   the app cookie is visible)
pub fn configured() -> bool {
    meta_content("craft-cloud-url").is_some() || cookie_has("collabcraft_app") || served_under_app_path()
}

fn meta_content(name: &str) -> Option<String> {
    let document = web_sys::window()?.document()?;
    let element = document.query_selector(&format!("meta[name=\"{name}\"]")).ok()??;
    let content = element.get_attribute("content")?;
    let trimmed = content.trim();
    if trimmed.is_empty() { None } else { Some(trimmed.to_owned()) }
}

fn cookie_has(name: &str) -> bool {
    let Some(document) = web_sys::window().and_then(|w| w.document()) else {
        return false;
    };
    // `cookie` lives on HtmlDocument; an XML document simply has no cookie.
    let Ok(document) = document.dyn_into::<web_sys::HtmlDocument>() else {
        return false;
    };
    let Ok(cookie) = document.cookie() else {
        return false;
    };
    cookie.split(';').map(str::trim).any(|part| part == name || part.starts_with(&format!("{name}=")))
}

fn served_under_app_path() -> bool {
    let Some(window) = web_sys::window() else {
        return false;
    };
    let Ok(path) = window.location().pathname() else {
        return false;
    };
    path.trim_start_matches('/').split('/').next() == Some("cadcraft")
}

impl CloudBackend for Service {
    fn submit(&self, job: Job, post: Post) {
        let worker = self.clone();
        spawn_local(async move {
            worker.run(job, post).await;
        });
    }
}

impl Service {
    async fn run(self, job: Job, post: Post) {
        let post = |event: Event| {
            post.send(event);
            self.ctx.request_repaint();
        };
        match job {
            Job::Account => {
                let answer =
                    self.me().await.map(|me| Account { display: me.display, capabilities: me.capabilities, provider_linked: me.provider_linked });
                if matches!(&answer, Err(Fault::Unauthenticated)) {
                    offer_login(self.client.base(), self.session_dirty.get());
                }
                post(Event::Account(answer));
            }
            Job::SignIn => {
                // The browser build signs in by navigating to the service's
                // login page; the page comes back signed in, and the fresh page
                // asks for the account itself. Already signed in, the answer
                // unsticks the working badge. An explicit press navigates even
                // with unsaved changes, so the dirty guard is bypassed.
                match self.me().await {
                    Ok(me) => {
                        post(Event::Account(Ok(Account { display: me.display, capabilities: me.capabilities, provider_linked: me.provider_linked })))
                    }
                    Err(Fault::Unauthenticated) => offer_login(self.client.base(), false),
                    Err(fault) => post(Event::Account(Err(fault))),
                }
            }
            Job::LinkStart => match self.client.link_start().await.map_err(fault) {
                Ok(start) => post(Event::Browser { url: start.login_url, handle: Some(start.handle) }),
                Err(fault) => post(Event::Linked(Err(fault))),
            },
            Job::LinkPoll(handle) => {
                let answer = self.client.link_poll(&handle).await.map_err(fault);
                post(Event::Linked(answer));
            }
            Job::SignOut => {
                // Only reload after the service confirmed logout. Reloading on a
                // failed request would leave the cookie alive while the UI looks signed out.
                match fetch_logout(self.client.base()).await {
                    Ok(()) => {
                        let _ = web_sys::window().and_then(|w| w.location().reload().ok());
                    }
                    Err(e) => log::warn!("sign-out did not complete: {e}"),
                }
            }
            Job::List(path) => {
                let entries = self.client.list(&path).await.map_err(fault);
                post(Event::Listed { path, entries });
            }
            Job::SharedWithMe => {
                let answer = self.client.shared_with_me().await.map_err(fault);
                post(Event::Shared(answer));
            }
            Job::Read { entry, into } => {
                let id = entry.id.clone();
                let bytes = self.client.read(&id).await.map_err(fault);
                post(Event::Read { entry, into, bytes });
            }
            Job::Write { uid, entry, bytes } => {
                let id = entry.id.clone();
                let etag = entry.etag.clone();
                let answer = self.client.write(&id, &bytes, etag.as_deref()).await.map_err(fault);
                post(Event::Saved { uid, entry: answer });
            }
            Job::Create { uid, folder, name, bytes } => {
                let answer = self.client.create(&folder, &name, &bytes).await.map_err(fault);
                post(Event::Saved { uid, entry: answer });
            }
            Job::Conversation(id) => {
                let answer = self.client.conversation(&id).await.map_err(fault);
                post(Event::Conversation(answer));
            }
        }
    }

    async fn me(&self) -> Result<craft_cloud_client::Me, Fault> {
        self.client.me().await.map_err(fault)
    }
}

fn fault(e: Error) -> Fault {
    match e {
        Error::Unauthenticated => Fault::Unauthenticated,
        Error::NotLinked => Fault::NotLinked,
        Error::Unreachable(detail) => Fault::Unreachable(detail),
        Error::Refused { code, .. } if code == "conflict" || code == "409" || code == "412" => Fault::Conflict,
        Error::Refused { code, detail } => Fault::Refused(if detail.trim().is_empty() { code } else { detail }),
        Error::Malformed(detail) => Fault::Refused(format!("the cloud service gave an answer CadCraft could not read: {detail}")),
        Error::Unsendable(detail) => {
            log::error!("cloud request could not be encoded: {detail}");
            Fault::Refused("CadCraft could not build that request".to_owned())
        }
    }
}

/// Auth paths against the configured CollabCraft origin.
///
/// Same-origin CollabCraft pages use relative `/auth/…`. A page that points at
/// another host via `<meta name="craft-cloud-url">` must sign in and out there,
/// not on the page host (which may have no auth routes).
fn auth_url(base: &str, path: &str) -> String {
    let base = base.trim_end_matches('/');
    if base.is_empty() { path.to_owned() } else { format!("{base}{path}") }
}

/// Redirect to the sign-in page when the session cookie has expired or was
/// never set. Guard: avoids a redirect loop inside `/auth/`.
fn offer_login(base: &str, session_dirty: bool) {
    if session_dirty {
        return;
    }
    let Some(window) = web_sys::window() else { return };
    let Ok(path) = window.location().pathname() else { return };
    if path.starts_with("/auth/") {
        return;
    }
    let _ = window.location().set_href(&auth_url(base, "/auth/login"));
}

/// CollabCraft's sign-out route. Must stay in sync with the service router.
const LOGOUT_PATH: &str = "/auth/logout";

async fn fetch_logout(base: &str) -> Result<(), String> {
    let global = js_sys::global();
    let fetch = js_sys::Reflect::get(&global, &wasm_bindgen::JsValue::from_str("fetch"))
        .ok()
        .and_then(|v| v.dyn_into::<js_sys::Function>().ok())
        .ok_or_else(|| "no fetch".to_owned())?;
    let init = web_sys::RequestInit::new();
    init.set_method("POST");
    init.set_credentials(web_sys::RequestCredentials::Include);
    let logout = auth_url(base, LOGOUT_PATH);
    let req = web_sys::Request::new_with_str_and_init(&logout, &init).map_err(|e| format!("{e:?}"))?;
    let promised = fetch.call1(global.as_ref(), req.as_ref()).map_err(|e| format!("{e:?}"))?;
    let promised: js_sys::Promise = promised.dyn_into().map_err(|_| "not a promise".to_owned())?;
    let value = wasm_bindgen_futures::JsFuture::from(promised).await.map_err(|e| format!("{e:?}"))?;
    let response: web_sys::Response = value.dyn_into().map_err(|_| "logout did not return a Response".to_owned())?;
    if !response.ok() {
        return Err(format!("logout returned HTTP {}", response.status()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::LOGOUT_PATH;

    /// The logout path must match the CollabCraft route. A plain `/logout`
    /// stub was removed; the correct endpoint is `/auth/logout`.
    #[test]
    fn logout_path_is_auth_logout() {
        assert_eq!(LOGOUT_PATH, "/auth/logout");
    }
}
