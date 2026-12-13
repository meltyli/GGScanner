//! Linux desktop shortcut for stopping scans and Manager operations.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Once, Weak};

use anyhow::{bail, Context, Result};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

use crate::cancel::{CancelToken, StopReason};

const SHORTCUT_ID: &str = "cancel-scan";
const PORTAL: &str = "org.freedesktop.portal.Desktop";
const DESKTOP_PATH: &str = "/org/freedesktop/portal/desktop";
const REQUEST_PATH: &str = "/org/freedesktop/portal/desktop/request";
type PortalOptions<'a> = HashMap<&'a str, Value<'a>>;
type PortalResults = HashMap<String, OwnedValue>;

static ACTIVE: Mutex<Vec<Weak<CancelToken>>> = Mutex::new(Vec::new());
// shortcut: registration only runs once per launch; add reconnection if desktop restarts must recover in place.
static START: Once = Once::new();

/// Dropping the guard disarms the shortcut for this run, even if the UI still holds its token.
#[must_use]
pub struct Registration {
    _token: Arc<CancelToken>,
}

impl Registration {
    pub fn new(token: &CancelToken) -> Self {
        Self::register(token, &ACTIVE)
    }

    fn register(token: &CancelToken, active: &Mutex<Vec<Weak<CancelToken>>>) -> Self {
        let token = Arc::new(token.clone());
        let mut active = active.lock().unwrap();
        active.retain(|entry| entry.strong_count() > 0);
        active.push(Arc::downgrade(&token));
        Self { _token: token }
    }
}

fn cancel_registered(active: &Mutex<Vec<Weak<CancelToken>>>) -> bool {
    let mut cancelled = false;
    for token in active.lock().unwrap().iter().filter_map(Weak::upgrade) {
        if !token.is_cancelled() {
            token.cancel(StopReason::UserAbort);
            cancelled = true;
        }
    }
    cancelled
}

pub fn cancel_active() -> bool {
    cancel_registered(&ACTIVE)
}

fn on_shortcut() {
    if cancel_active() {
        crate::log_info!("已按下全局停止快捷键", "Global stop shortcut pressed");
    }
}

pub fn start_listener() {
    START.call_once(|| {
        std::thread::spawn(|| {
            let wayland = std::env::var_os("WAYLAND_DISPLAY")
                .is_some_and(|value| !value.is_empty())
                || std::env::var("XDG_SESSION_TYPE").as_deref() == Ok("wayland");
            let result = if wayland {
                listen_portal()
            } else {
                listen_x11()
            };
            if let Err(error) = result {
                crate::log_warn!(
                    "全局停止任务快捷键不可用：{}。可使用界面上的停止按钮。",
                    "Global stop shortcut unavailable: {}. The Stop button is still available.",
                    error
                );
            }
        });
    });
}

fn listen_x11() -> Result<()> {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{ConnectionExt, GrabMode, ModMask};
    use x11rb::protocol::Event;

    let (key, _) = crate::utils::keysym_to_keycode(xkeysym::key::F12)?;
    let num_lock = crate::utils::keysym_to_keycode(xkeysym::key::Num_Lock).ok();
    crate::utils::with_x11(|conn, _| {
        let mapping = conn.get_modifier_mapping()?.reply()?;
        let width = usize::from(mapping.keycodes_per_modifier());
        let num_lock_mask = num_lock
            .filter(|_| width != 0)
            .and_then(|(code, _)| {
                mapping
                    .keycodes
                    .chunks(width)
                    .position(|keys| keys.contains(&code))
            })
            .map_or(0, |index| 1u16 << index);
        let modifiers = ModMask::CONTROL | ModMask::SHIFT;
        for screen in &conn.setup().roots {
            for locks in [
                0,
                u16::from(ModMask::LOCK),
                num_lock_mask,
                u16::from(ModMask::LOCK) | num_lock_mask,
            ] {
                conn.grab_key(
                    false,
                    screen.root,
                    modifiers | ModMask::from(locks),
                    key,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                )?
                .check()?;
            }
        }
        log_binding("Ctrl+Shift+F12");
        loop {
            if matches!(conn.wait_for_event()?, Event::KeyPress(event) if event.detail == key) {
                on_shortcut();
            }
        }
    })
}

fn portal_request(
    conn: &Connection,
    token: &str,
    send: impl FnOnce(PortalOptions<'_>) -> zbus::Result<OwnedObjectPath>,
) -> Result<PortalResults> {
    let sender = conn
        .unique_name()
        .context("D-Bus connection has no unique name")?;
    let sender = sender.as_str().trim_start_matches(':').replace('.', "_");
    let expected = format!("{REQUEST_PATH}/{sender}/{token}");
    // Subscribe before sending: the portal can respond before the method returns.
    let request = Proxy::new(
        conn,
        PORTAL,
        expected.as_str(),
        "org.freedesktop.portal.Request",
    )?;
    let mut responses = request.receive_signal("Response")?;
    let returned = send(HashMap::from([("handle_token", Value::from(token))]))?;
    if returned.as_str() != expected {
        bail!("unexpected shortcut portal request path: {returned}");
    }
    let response = responses.next().context("shortcut portal disconnected")?;
    let (code, results): (u32, PortalResults) = response.body().deserialize()?;
    if code != 0 {
        bail!("shortcut portal declined the request (response {code})");
    }
    Ok(results)
}

fn listen_portal() -> Result<()> {
    let conn = Connection::session()?;
    let portal = Proxy::new(
        &conn,
        PORTAL,
        DESKTOP_PATH,
        "org.freedesktop.portal.GlobalShortcuts",
    )?;
    let created = portal_request(&conn, "create_cancel_scan", |mut options| {
        options.insert("session_handle_token", Value::from("ggscanner_scan"));
        portal.call("CreateSession", &(options,))
    })?;
    let handle: &str = created
        .get("session_handle")
        .context("missing shortcut session")?
        .try_into()?;
    let session = ObjectPath::try_from(handle)?;
    let mut activations = portal.receive_signal_with_args("Activated", &[(1, SHORTCUT_ID)])?;
    let mut bound = portal_request(&conn, "bind_cancel_scan", |options| {
        let shortcuts = [(
            SHORTCUT_ID,
            HashMap::from([
                (
                    "description",
                    Value::from(crate::lang::localize(
                        "停止 GGScanner 操作 / Stop GGScanner operation",
                    )),
                ),
                ("preferred_trigger", Value::from("CTRL+SHIFT+F12")),
            ]),
        )];
        portal.call("BindShortcuts", &(&session, &shortcuts[..], "", options))
    })?;
    let shortcuts: Vec<(String, PortalResults)> = bound
        .remove("shortcuts")
        .context("shortcut portal did not return a binding")?
        .try_into()?;
    let (_, binding) = shortcuts
        .iter()
        .find(|(id, _)| id == SHORTCUT_ID)
        .context("shortcut portal did not bind the scan shortcut")?;
    let trigger = binding
        .get("trigger_description")
        .and_then(|value| <&str>::try_from(value).ok());
    if let Some(trigger) = trigger.filter(|value| !value.is_empty()) {
        log_binding(trigger);
    } else {
        crate::log_warn!(
            "请在桌面的键盘快捷键设置中为 GGScanner 的停止操作分配按键。",
            "Assign a key to the GGScanner stop action in the desktop keyboard shortcuts settings."
        );
    }
    for signal in &mut activations {
        let body = signal.body();
        let (handle, id, _, _): (ObjectPath<'_>, &str, u64, PortalResults) = body.deserialize()?;
        if handle == session && id == SHORTCUT_ID {
            on_shortcut();
        }
    }
    bail!("shortcut portal disconnected")
}

fn log_binding(trigger: &str) {
    crate::log_info!(
        "全局停止任务快捷键：{}",
        "Global stop shortcut: {}",
        trigger
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcut_cancels_only_registered_runs() {
        let active = Mutex::new(Vec::new());
        let previous = CancelToken::new();
        drop(Registration::register(&previous, &active));
        let local = CancelToken::new();
        let browser = CancelToken::new();
        let _local = Registration::register(&local, &active);
        let _browser = Registration::register(&browser, &active);

        assert!(cancel_registered(&active));
        assert!(!cancel_registered(&active));
        assert_eq!(local.reason(), Some(StopReason::UserAbort));
        assert_eq!(browser.reason(), Some(StopReason::UserAbort));
        assert!(!previous.is_cancelled());
        assert!(!CancelToken::new().is_cancelled());
    }
}
