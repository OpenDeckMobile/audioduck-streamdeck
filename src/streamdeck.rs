//! Stream Deck (and OpenDeck) side. One key action; a key's settings are what it does (`engine::Rule` fields plus its
//! style). A tap turns the key off and on, the image (see keyimage.rs) shows its state, and the property inspector edits
//! it (plus the shared timings and the key's style) and shows live levels.
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tungstenite::protocol::Role;
use tungstenite::{Message, WebSocket};
use windows::Win32::Foundation::WAIT_OBJECT_0;
use windows::Win32::Storage::FileSystem::{FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FindFirstChangeNotificationW, FindNextChangeNotification};
use windows::Win32::System::Threading::{INFINITE, WaitForMultipleObjects};
use windows::core::HSTRING;

use crate::audio::Wake;
use crate::keyimage::{Icons, State, key_image};
use crate::engine::Rule;
use crate::{Config, SharedRef, save_config};

/// Between two updates of an open inspector, and from a profile being saved to reading it.
const PACE: Duration = Duration::from_millis(250);
const ACTION: &str = "com.xenside.audioduck.rule";

type Ws = WebSocket<TcpStream>;

/// What `run` waits for.
pub enum Msg {
    Deck(Value),  // from Stream Deck
    Raw(Vec<u8>), // a reply the reading side owes (a pong)
    Profiles,     // Stream Deck saved a profile
    Active,       // the keys that are ducking changed (`Live::active`)
    NewApp(String), // the first session of an app, so it is running
    Quit,         // Stream Deck is gone
}

/// The reading side of the socket. What the WebSocket layer wants to answer goes through `run`, the only writer.
struct ReadHalf(TcpStream, Sender<Msg>);

impl Read for ReadHalf {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for ReadHalf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let _ = self.1.send(Msg::Raw(buf.to_vec()));
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// What Stream Deck passes on the command line.
pub struct Args {
    port: u16,
    uuid: String,
    event: String,
}

impl Args {
    pub fn parse() -> Option<Self> {
        let args: Vec<String> = std::env::args().collect();
        let arg = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
        Some(Self { port: arg("-port")?.parse().ok()?, uuid: arg("-pluginUUID")?, event: arg("-registerEvent")? })
    }
}

pub fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() { T[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

fn send(ws: &mut Ws, v: Value) {
    let _ = ws.send(Message::text(v.to_string()));
}

/// What a key does, from its settings.
fn setup(settings: &Value) -> Rule {
    serde_json::from_value(settings.clone()).unwrap_or_default()
}

/// Whether a key has been given something to do (until then it shows "Set up" and does nothing).
fn is_set_up(r: &Rule) -> bool {
    !r.sources.is_empty() && (r.all_others || !r.targets.is_empty())
}

fn state(shared: &SharedRef, r: &Rule) -> State {
    if !is_set_up(r) {
        State::SetUp
    } else if !r.enabled {
        State::Off
    } else if shared.lock().unwrap().live.active.contains(r) {
        State::Ducking // identical keys do the same thing, so they show the same state
    } else {
        State::Listening
    }
}

fn set_config(shared: &SharedRef, change: impl FnOnce(&mut Config)) {
    let mut sh = shared.lock().unwrap();
    change(&mut sh.config);
    sh.rev += 1;
    let _ = sh.wake.send(Wake::Check);
    save_config(&sh.config);
}

fn set_inspector(shared: &SharedRef, open: bool) {
    let mut sh = shared.lock().unwrap();
    sh.inspector_open = open;
    let _ = sh.wake.send(Wake::Check);
}

/// Adds the settings of every AudioDuck key in a profile manifest.
fn collect(v: &Value, out: &mut Vec<Value>) {
    match v {
        Value::Object(m) => {
            if m.get("UUID").and_then(Value::as_str) == Some(ACTION) {
                out.push(m.get("Settings").cloned().unwrap_or_default());
            }
            m.values().for_each(|x| collect(x, out));
        }
        Value::Array(a) => a.iter().for_each(|x| collect(x, out)),
        _ => {}
    }
}

fn profile_dirs() -> Vec<PathBuf> {
    let root = PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join("Elgato").join("StreamDeck");
    vec![root.join("ProfilesV3"), root.join("ProfilesV2")]
}

/// Sends a note at once, then sleeps until Windows reports Stream Deck writing a profile (right after a key is added,
/// changed or deleted) and sends one each time. Runs until the plugin side is gone.
fn watch_profiles(msgs: Sender<Msg>) {
    let filter = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE;
    let handles: Vec<_> = profile_dirs().iter().filter_map(|d| unsafe { FindFirstChangeNotificationW(&HSTRING::from(d.as_path()), true, filter) }.ok()).collect();
    if msgs.send(Msg::Profiles).is_err() || handles.is_empty() {
        return;
    }
    loop {
        let i = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) }.0.wrapping_sub(WAIT_OBJECT_0.0) as usize;
        if i >= handles.len() || msgs.send(Msg::Profiles).is_err() {
            return;
        }
        let _ = unsafe { FindNextChangeNotification(handles[i]) };
    }
}

/// Settings of every AudioDuck key in Stream Deck's saved profiles (every device, page and profile). None when they
/// can't all be read (a profile half-written, or none at all), so a bad read never silences ducking.
fn saved_keys() -> Option<Vec<Value>> {
    let (mut out, mut read_any) = (vec![], false);
    let mut dirs = profile_dirs();
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for path in entries.flatten().map(|e| e.path()) {
            if path.is_dir() {
                dirs.push(path);
            } else if path.file_name().is_some_and(|n| n == "manifest.json") {
                collect(&serde_json::from_str(&std::fs::read_to_string(&path).ok()?).ok()?, &mut out);
                read_any = true;
            }
        }
    }
    read_any.then_some(out)
}

/// Every key's settings: the saved ones, with each on-screen key's live settings (`current`) in place of its saved copy
/// (`on_disk`, which may lag behind a tap or an edit until Stream Deck saves). Once that copy is gone, Stream Deck has
/// saved the change and `on_disk` catches up. A leftover identical copy is harmless: identical keys do the same thing.
fn merge<'a>(mut saved: Vec<Value>, keys: impl IntoIterator<Item = (&'a mut Value, &'a Value)>) -> Vec<Value> {
    let mut out = vec![];
    for (on_disk, current) in keys {
        if let Some(i) = saved.iter().position(|s| s == on_disk) {
            saved.swap_remove(i);
        } else {
            *on_disk = current.clone();
            if let Some(i) = saved.iter().position(|s| s == current) {
                saved.swap_remove(i);
            }
        }
        out.push(current.clone());
    }
    out.extend(saved);
    out
}

/// Whether the host is Elgato's Stream Deck app (whose profiles `profile_rules` reads), not OpenDeck.
fn hosted_by_stream_deck() -> bool {
    let procs = crate::audio::processes();
    procs.get(&std::process::id()).and_then(|(_, parent)| procs.get(parent)).is_some_and(|(name, _)| name == "streamdeck.exe")
}

/// An on-screen key.
struct Key {
    settings: Value,
    on_disk: Value, // its settings as of when it appeared, until Stream Deck has saved a change (see `merge`)
    shown: String,  // image last sent
    drawn: Option<(Value, State)>, // what it was drawn from; None = draw it again
    missing: Vec<String>, // apps it shows whose icon we don't have yet
}

/// Talks to Stream Deck until it disconnects. Sleeps until a message, except for an open inspector's live levels.
pub fn run(a: Args, shared: &SharedRef, tx: Sender<Msg>, msgs: Receiver<Msg>) {
    let Ok(stream) = TcpStream::connect(("127.0.0.1", a.port)) else { return };
    // No timeout on the handshake: a starting Stream Deck takes up to 16 s to answer. If it dies, the read fails.
    let Ok((mut ws, _)) = tungstenite::client(format!("ws://127.0.0.1:{}", a.port), stream) else { return };
    send(&mut ws, json!({ "event": a.event, "uuid": a.uuid }));
    let Ok(stream) = ws.get_ref().try_clone() else { return };
    let (half, from_deck) = (ReadHalf(stream, tx.clone()), tx.clone());
    std::thread::spawn(move || {
        let mut ws = WebSocket::from_raw_socket(half, Role::Client, None);
        loop {
            match ws.read() {
                Ok(Message::Text(t)) => if let Ok(v) = serde_json::from_str(&t) { let _ = from_deck.send(Msg::Deck(v)); },
                Ok(Message::Close(_)) | Err(_) => break, // Stream Deck closed the connection
                Ok(_) => {}
            }
        }
        let _ = from_deck.send(Msg::Quit);
    });

    let mut keys: HashMap<String, Key> = HashMap::new();
    let mut icons = Icons::default();
    let mut inspector: Option<(String, String)> = None; // (action, context) of the open property inspector
    let mut sent_rev = None; // config revision the open inspector has
    let mut sent_settings = Value::Null; // key settings the open inspector has
    // Keys on other pages and profiles come from Stream Deck's saved profiles, re-read whenever Windows reports Stream
    // Deck saving one (a key added, changed or deleted). Elgato's app only: elsewhere, on-screen keys only.
    let from_profiles = hosted_by_stream_deck();
    if from_profiles {
        std::thread::spawn(move || watch_profiles(tx));
    }
    let mut saved = (!from_profiles).then(Vec::new); // what they held when last read
    let mut read_at: Option<Instant> = None; // when to read them again
    let mut dirty = false; // the list of what every key does needs rebuilding
    loop {
        let wait = read_at.map(|t| t.saturating_duration_since(Instant::now())).or(inspector.is_some().then_some(PACE));
        let first = match wait {
            Some(wait) => msgs.recv_timeout(wait).ok(),
            None => msgs.recv().ok(),
        };
        for msg in first.into_iter().chain(msgs.try_iter()) {
            match msg {
                Msg::Deck(v) => {
                    let ctx = v["context"].as_str().unwrap_or_default().to_string();
                    let action = v["action"].as_str().unwrap_or_default().to_string();
                    let settings = v["payload"]["settings"].clone();
                    match v["event"].as_str().unwrap_or_default() {
                        "willAppear" => {
                            // Earlier versions titled the key; the image carries everything now.
                            send(&mut ws, json!({ "event": "setTitle", "context": ctx, "payload": { "title": "", "target": 0 } }));
                            keys.insert(ctx, Key { on_disk: settings.clone(), settings, shown: String::new(), drawn: None, missing: vec![] });
                            dirty = true;
                        }
                        "didReceiveSettings" => {
                            if let Some(k) = keys.get_mut(&ctx) {
                                k.settings = settings;
                                dirty = true;
                            }
                        }
                        "willDisappear" => {
                            keys.remove(&ctx);
                            dirty = true;
                        }
                        "keyUp" => match keys.get_mut(&ctx) {
                            Some(k) if is_set_up(&setup(&k.settings)) => {
                                let on = setup(&k.settings).enabled;
                                k.settings["enabled"] = (!on).into();
                                let settings = k.settings.clone();
                                send(&mut ws, json!({ "event": "setSettings", "context": ctx, "payload": settings }));
                                dirty = true;
                            }
                            _ => send(&mut ws, json!({ "event": "showAlert", "context": ctx })), // not set up yet
                        },
                        "propertyInspectorDidAppear" => {
                            set_inspector(shared, true);
                            inspector = Some((action, ctx));
                            sent_rev = None;
                            sent_settings = Value::Null;
                        }
                        "propertyInspectorDidDisappear" => {
                            set_inspector(shared, false);
                            inspector = None;
                        }
                        "sendToPlugin" => {
                            // The inspector sends the shared timings on every change, or {} when it loads and wants them.
                            if let Ok(config) = serde_json::from_value::<Config>(v["payload"]["config"].clone()) {
                                set_config(shared, |c| *c = config);
                            } else {
                                sent_rev = None;
                                sent_settings = Value::Null;
                            }
                        }
                        _ => {}
                    }
                }
                Msg::Raw(bytes) => _ = ws.get_mut().write_all(&bytes),
                Msg::Profiles => _ = read_at.get_or_insert(Instant::now() + PACE), // a burst of writes is read once
                Msg::Active => {} // drawn below
                Msg::NewApp(app) => keys.values_mut().filter(|k| k.missing.contains(&app)).for_each(|k| k.drawn = None),
                Msg::Quit => return,
            }
        }
        if read_at.is_some_and(|t| t <= Instant::now()) {
            match saved_keys() {
                Some(now) => (saved, read_at, dirty) = (Some(now), None, true),
                None => read_at = Some(Instant::now() + PACE), // Stream Deck is mid-write: the last list stands until then
            }
        }
        if dirty && let Some(saved) = &saved {
            dirty = false;
            let all = merge(saved.clone(), keys.values_mut().map(|k| (&mut k.on_disk, &k.settings)));
            let rules: Vec<Rule> = all.iter().map(setup).filter(is_set_up).collect();
            let mut sh = shared.lock().unwrap();
            if sh.rules != rules {
                sh.rules = rules;
                sh.rev += 1;
                let _ = sh.wake.send(Wake::Check);
            }
        }
        for (ctx, k) in keys.iter_mut() {
            let r = setup(&k.settings);
            let state = state(shared, &r);
            if k.drawn.as_ref().is_some_and(|(s, st)| *st == state && *s == k.settings) {
                continue;
            }
            let now = key_image(&mut icons, &k.settings, state, &r);
            k.missing = std::mem::take(&mut icons.missing);
            k.drawn = Some((k.settings.clone(), state));
            if now != k.shown {
                send(&mut ws, json!({ "event": "setImage", "context": ctx, "payload": { "image": now, "target": 0 } }));
                k.shown = now;
            }
        }
        if let Some((action, ctx)) = &inspector {
            let (action, ctx) = (action.clone(), ctx.clone());
            let mut payload = json!({});
            {
                let sh = shared.lock().unwrap();
                payload["live"] = serde_json::to_value(&sh.live).unwrap_or_default();
                if sent_rev != Some(sh.rev) {
                    sent_rev = Some(sh.rev); // config changed (here or by the inspector itself): resend it
                    payload["config"] = serde_json::to_value(&sh.config).unwrap_or_default();
                }
                if let Some(k) = keys.get(&ctx) {
                    let r = setup(&k.settings);
                    payload["ducking"] = (r.enabled && is_set_up(&r) && sh.live.active.contains(&r)).into();
                    if k.settings != sent_settings {
                        sent_settings = k.settings.clone(); // e.g. a tap turned it off: the inspector must not undo that
                        payload["settings"] = sent_settings.clone();
                    }
                }
            }
            send(&mut ws, json!({ "event": "sendToPropertyInspector", "action": action, "context": ctx, "payload": payload }));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::sync::mpsc::{Sender, channel};
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};
    use tungstenite::Message;

    use super::{Msg, Ws};

    fn shared() -> crate::SharedRef {
        std::sync::Arc::new(std::sync::Mutex::new(crate::Shared { config: Default::default(), rules: vec![], rev: 0, live: Default::default(), inspector_open: false, quit: false, wake: channel().0 }))
    }

    /// `run` against a fake host on its own port: the host's listener, the plugin's thread and the engine's way in.
    fn start(shared: crate::SharedRef) -> (TcpListener, std::thread::JoinHandle<()>, Sender<Msg>) {
        let host = TcpListener::bind("127.0.0.1:0").unwrap();
        let args = super::Args { port: host.local_addr().unwrap().port(), uuid: "u".into(), event: "registerPlugin".into() };
        let (tx, msgs) = channel();
        let engine = tx.clone();
        (host, std::thread::spawn(move || super::run(args, &shared, tx, msgs)), engine)
    }

    /// The next thing the plugin sends, or Null after `ms` of silence.
    fn next(ws: &mut Ws, ms: u64) -> Value {
        ws.get_ref().set_read_timeout(Some(Duration::from_millis(ms))).unwrap();
        ws.read().ok().and_then(|m| serde_json::from_str(m.to_text().ok()?).ok()).unwrap_or_default()
    }

    #[test]
    fn draws_a_key_only_when_it_changes() {
        let shared = shared();
        let (host, plugin, engine) = start(shared.clone());
        let mut ws = tungstenite::accept(host.accept().unwrap().0).unwrap();
        assert_eq!(next(&mut ws, 2000)["event"], "registerPlugin");
        let mut settings = json!({ "sources": ["qqnoapp.exe"], "targets": ["zznoapp.exe"], "enabled": true });
        ws.send(Message::text(json!({ "event": "willAppear", "context": "k", "payload": { "settings": settings } }).to_string())).unwrap();
        assert_eq!(next(&mut ws, 2000)["event"], "setTitle");
        let listening = next(&mut ws, 2000);
        assert_eq!(listening["event"], "setImage");
        assert_eq!(shared.lock().unwrap().rules, [super::setup(&settings)]);
        // Nothing changes: nothing is sent, also when an app starts without bringing its icon.
        engine.send(Msg::NewApp("qqnoapp.exe".into())).unwrap();
        engine.send(Msg::Active).unwrap();
        assert_eq!(next(&mut ws, 600), Value::Null);
        // Ducking starts, then ends.
        shared.lock().unwrap().live.active = vec![super::setup(&settings)];
        engine.send(Msg::Active).unwrap();
        let ducking = next(&mut ws, 2000);
        assert!(ducking["event"] == "setImage" && ducking != listening);
        shared.lock().unwrap().live.active.clear();
        engine.send(Msg::Active).unwrap();
        assert_eq!(next(&mut ws, 2000), listening);
        // A tap turns it off: saved, drawn once, and the engine has the new list.
        ws.send(Message::text(json!({ "event": "keyUp", "context": "k" }).to_string())).unwrap();
        settings["enabled"] = false.into();
        assert_eq!(next(&mut ws, 2000), json!({ "event": "setSettings", "context": "k", "payload": settings }));
        assert_eq!(next(&mut ws, 2000)["event"], "setImage");
        assert!(!shared.lock().unwrap().rules[0].enabled);
        // An open inspector gets levels four times a second, a closed one none.
        ws.send(Message::text(json!({ "event": "propertyInspectorDidAppear", "context": "k", "action": "a" }).to_string())).unwrap();
        let t = Instant::now();
        (0..4).for_each(|_| assert!(next(&mut ws, 2000)["payload"]["live"].is_object()));
        assert!((500..1500).contains(&t.elapsed().as_millis()), "{:?}", t.elapsed());
        ws.send(Message::text(json!({ "event": "propertyInspectorDidDisappear", "context": "k" }).to_string())).unwrap();
        while !next(&mut ws, 600).is_null() {}
        // Pings are answered although the reading thread never writes.
        ws.send(Message::Ping("x".into())).unwrap();
        assert!(matches!(ws.read(), Ok(Message::Pong(_))));
        drop(ws);
        ends(plugin);
    }

    fn ends(plugin: std::thread::JoinHandle<()>) {
        let t = Instant::now();
        while !plugin.is_finished() {
            assert!(t.elapsed() < Duration::from_secs(5), "still running without a host");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn waits_for_a_host_that_answers_late() {
        let (host, plugin, _engine) = start(shared());
        let stream = host.accept().unwrap().0;
        std::thread::sleep(Duration::from_secs(1)); // Stream Deck starting up: 7 to 16 s
        assert!(!plugin.is_finished(), "gave up on the handshake");
        let mut ws = tungstenite::accept(stream).unwrap();
        let hello: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(hello, json!({ "event": "registerPlugin", "uuid": "u" }));
        drop(ws);
        ends(plugin);
    }

    #[test]
    fn ends_when_the_host_dies_before_answering() {
        let (host, plugin, _engine) = start(shared());
        drop(host.accept().unwrap());
        ends(plugin);
    }

    #[test]
    fn collect_finds_keys_at_any_depth() {
        let page = json!({ "Controllers": [{ "Actions": {
            "0,0": { "UUID": "com.xenside.audioduck.rule", "Settings": { "sources": ["discord.exe"] } },
            "1,0": { "UUID": "com.elgato.discord.mute", "Settings": { "sources": ["x.exe"] } },
            "2,0": { "UUID": "com.elgato.streamdeck.multiactions", "Settings": {}, "Actions": [[{ "UUID": "com.xenside.audioduck.rule", "Settings": { "level": 0.5 } }]] }
        } }] });
        let mut out = vec![];
        super::collect(&page, &mut out);
        assert_eq!(out.len(), 2);
        assert!(out.contains(&json!({ "sources": ["discord.exe"] })) && out.contains(&json!({ "level": 0.5 })));
    }

    #[test]
    fn merge_prefers_live_settings_and_catches_up_once_saved() {
        let (old, new, other) = (json!({ "enabled": true }), json!({ "enabled": false }), json!({ "level": 0.5 }));
        // Tapped off, not saved yet: the stale saved copy is replaced, the hidden key stays.
        let mut on_disk = old.clone();
        assert_eq!(super::merge(vec![old.clone(), other.clone()], [(&mut on_disk, &new)]), [new.clone(), other.clone()]);
        assert_eq!(on_disk, old);
        // Saved: on_disk catches up and the saved copy isn't counted twice.
        assert_eq!(super::merge(vec![new.clone(), other.clone()], [(&mut on_disk, &new)]), [new.clone(), other.clone()]);
        assert_eq!(on_disk, new);
        // Deleted: gone from the profile and off screen.
        assert_eq!(super::merge(vec![other.clone()], []), [other]);
    }

    #[test]
    fn base64_matches_rfc4648() {
        for (i, o) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg=="), ("fooba", "Zm9vYmE="), ("foobar", "Zm9vYmFy")] {
            assert_eq!(super::base64(i.as_bytes()), o);
        }
    }
}
