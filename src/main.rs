#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! AudioDuck runs as a Stream Deck / OpenDeck plugin: no window, no tray. Each key is set up in its own property
//! inspector (streamdeck/…/ui/rule.html) and its settings are what it does; tapping the key turns it off and on.
mod audio;
mod engine;
mod icon;
mod keyimage;
mod streamdeck;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use audio::Wake;
use engine::{Ducker, Rule, Settings};
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::Threading::CreateMutexW;
use windows::core::w;

use streamdeck::Msg;

const TICK: Duration = Duration::from_millis(30);
/// The first ticks after a sleep: a loopback opened then delivers after about 20 ms, and a full TICK would add to that.
const FIRST_TICKS: (u32, Duration) = (8, Duration::from_millis(5));
const REFRESH: Duration = Duration::from_secs(1);

/// Shared by all keys: threshold and timings.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub settings: Settings,
}

/// What the engine measured. Per-app values are only filled while a property inspector is open.
#[derive(Default, Serialize)]
pub struct Live {
    pub peaks: Vec<(String, f32)>,
    pub gains: HashMap<String, f32>,
    pub volumes: HashMap<String, f32>,
    /// Key setups ducking right now.
    #[serde(skip)]
    pub active: Vec<Rule>,
}

pub struct Shared {
    pub config: Config,
    /// One per AudioDuck key, from the keys' own settings (see streamdeck.rs).
    pub rules: Vec<Rule>,
    pub rev: u64, // bumped on every config change so the engine picks it up
    pub live: Live,
    pub inspector_open: bool,
    pub quit: bool,
    pub wake: Sender<Wake>, // the engine sleeps while nothing plays: send this after changing anything above
}

pub type SharedRef = Arc<Mutex<Shared>>;

pub(crate) fn app_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join("AudioDuck")
}

// config.json belongs to the desktop app (rules and all); the plugin only reads its timings until it has saved its own.
const CONFIG: &str = "plugin.json";

fn load_config() -> Config {
    [CONFIG, "config.json"].iter().find_map(|f| std::fs::read_to_string(app_dir().join(f)).ok()).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

pub fn save_config(c: &Config) {
    let _ = std::fs::create_dir_all(app_dir());
    let _ = std::fs::write(app_dir().join(CONFIG), serde_json::to_string_pretty(c).unwrap_or_default());
}

/// What the engine needs from the mixer, so its tests can do without sound.
trait Audio {
    fn refresh(&mut self, measure: impl Fn(&str) -> bool, watch: impl Fn(&str) -> bool, scan: bool) -> bool;
    fn peaks(&mut self) -> HashMap<String, f32>;
    fn listening(&self) -> bool;
    fn apply(&mut self, gains: &HashMap<String, f32>);
    fn volumes(&self) -> HashMap<String, f32>;
    fn restore_all(&mut self);
}

impl Audio for audio::Mixer {
    fn refresh(&mut self, measure: impl Fn(&str) -> bool, watch: impl Fn(&str) -> bool, scan: bool) -> bool {
        self.refresh(measure, watch, scan)
    }
    fn peaks(&mut self) -> HashMap<String, f32> {
        self.peaks()
    }
    fn listening(&self) -> bool {
        self.listening()
    }
    fn apply(&mut self, gains: &HashMap<String, f32>) {
        self.apply(gains)
    }
    fn volumes(&self) -> HashMap<String, f32> {
        self.volumes()
    }
    fn restore_all(&mut self) {
        self.restore_all()
    }
}

/// Audio loop. Owns every COM object; talks to the plugin side only through `Shared` and `deck`. Measures every TICK
/// while a trigger app plays, something is ducked or the inspector is open; otherwise sleeps until a `Wake`.
fn engine(shared: &SharedRef, mixer: &mut impl Audio, wakes: &Receiver<Wake>, deck: &Sender<Msg>) {
    let (mut cfg, mut rules) = { let sh = shared.lock().unwrap(); (sh.config.clone(), sh.rules.clone()) };
    let mut ducker = Ducker::default();
    let mut rev = u64::MAX;
    let (mut last_tick, mut last_refresh) = (Instant::now(), Instant::now());
    let (mut look, mut failed) = (true, false); // sessions changed; the last look at them didn't fully work
    let mut was_open = false;
    let mut seen = HashSet::new(); // apps the deck side has been told about
    let mut busy = true;
    let mut ticks = 0; // since the last sleep

    loop {
        if busy {
            std::thread::sleep(if ticks < FIRST_TICKS.0 { FIRST_TICKS.1 } else { TICK });
            ticks += 1;
        } else {
            ticks = 0;
            let wake = if failed { wakes.recv_timeout(REFRESH).ok() } else { wakes.recv().ok() };
            look |= wake == Some(Wake::Sessions);
            last_tick = Instant::now() - TICK; // the sleep was no part of any fade
        }
        look |= wakes.try_iter().filter(|&w| w == Wake::Sessions).count() > 0;
        let now = Instant::now();
        let dt = (now - last_tick).as_secs_f64().min(0.2) * 1000.0;
        last_tick = now;
        let open = {
            let sh = shared.lock().unwrap();
            if sh.quit {
                mixer.restore_all();
                return;
            }
            if sh.rev != rev {
                rev = sh.rev;
                if sh.rules != rules {
                    ducker.rules_changed();
                    look = true; // measure new sources right away
                    rules = sh.rules.clone();
                }
                cfg = sh.config.clone();
            }
            sh.inspector_open
        };
        if open != was_open {
            was_open = open;
            look = true;
        }
        if look || (open || failed) && now - last_refresh >= REFRESH {
            last_refresh = now;
            look = false;
            // Inspector closed: only rule sources need accurate levels. Open: every app, for the meters.
            let source = |app: &str| rules.iter().any(|r| r.enabled && r.sources.iter().any(|s| s == app));
            failed = !mixer.refresh(|app| open || source(app), source, open);
        }
        let peaks = mixer.peaks();
        for app in peaks.keys().filter(|a| !seen.contains(*a)).cloned().collect::<Vec<_>>() {
            seen.insert(app.clone());
            let _ = deck.send(Msg::NewApp(app));
        }
        mixer.apply(ducker.step(&rules, &cfg.settings, &peaks, dt));
        let active: Vec<Rule> = rules.iter().zip(&ducker.active).filter(|&(_, &a)| a).map(|(r, _)| r.clone()).collect();
        {
            let mut sh = shared.lock().unwrap();
            if sh.live.active != active {
                sh.live.active = active;
                let _ = deck.send(Msg::Active);
            }
            if open {
                let mut list: Vec<_> = peaks.into_iter().collect();
                list.sort_by(|a, b| a.0.cmp(&b.0));
                sh.live.peaks = list;
                sh.live.gains = ducker.gains.clone();
                sh.live.volumes = mixer.volumes();
            }
        }
        busy = open || mixer.listening() || ducker.busy();
        if !busy {
            ducker.rules_changed(); // its clock stops here, so what it last heard can't count as recent later
        }
    }
}

fn main() {
    let Some(plugin) = streamdeck::Args::parse() else { return }; // only runs when started by Stream Deck / OpenDeck
    // Two instances would each take the other's ducked volume as the user's and push it down for good.
    let _single = unsafe { CreateMutexW(None, false, w!("AudioDuck.SingleInstance")) };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return;
    }
    let config = load_config();
    let (wake, wakes) = channel();
    let (deck, msgs) = channel();
    let shared: SharedRef = Arc::new(Mutex::new(Shared { config, rules: vec![], rev: 0, live: Live::default(), inspector_open: false, quit: false, wake: wake.clone() }));
    let (sd, tx) = (shared.clone(), deck.clone());
    std::thread::spawn(move || {
        streamdeck::run(plugin, &sd, tx, msgs);
        let mut sh = sd.lock().unwrap();
        sh.quit = true; // Stream Deck is gone: restore volumes and exit with it
        let _ = sh.wake.send(Wake::Check);
    });
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let mut mixer = audio::Mixer::new(app_dir().join("ducked_channels.json"), wake);
    engine(&shared, &mut mixer, &wakes, &deck);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pretend mixer: the test sets what plays and how loud, and sees the gains.
    #[derive(Default)]
    struct World {
        playing: bool,
        level: f32,
        refreshes: u32,
        ticks: u32,
        gain: f32,
        lowest: f32,
        restored: bool,
    }

    struct Fake(Arc<Mutex<World>>, bool);

    impl Audio for Fake {
        fn refresh(&mut self, _: impl Fn(&str) -> bool, _: impl Fn(&str) -> bool, _: bool) -> bool {
            self.0.lock().unwrap().refreshes += 1;
            true
        }
        fn peaks(&mut self) -> HashMap<String, f32> {
            let mut w = self.0.lock().unwrap();
            w.ticks += 1;
            let level = if self.1 { w.level } else { 0.0 }; // heard from the tick after it started, like a real loopback
            self.1 = w.playing;
            [("talk.exe".to_string(), level), ("music.exe".to_string(), 0.5)].into()
        }
        fn listening(&self) -> bool {
            self.1
        }
        fn apply(&mut self, gains: &HashMap<String, f32>) {
            let mut w = self.0.lock().unwrap();
            w.gain = gains["music.exe"];
            w.lowest = w.lowest.min(w.gain);
        }
        fn volumes(&self) -> HashMap<String, f32> {
            HashMap::new()
        }
        fn restore_all(&mut self) {
            self.0.lock().unwrap().restored = true;
        }
    }

    fn until(what: &str, ms: u64, ok: impl Fn() -> bool) -> Duration {
        let t = Instant::now();
        while !ok() {
            assert!(t.elapsed() < Duration::from_millis(ms), "{what}: not within {ms} ms");
            std::thread::sleep(Duration::from_millis(1));
        }
        t.elapsed()
    }

    #[test]
    fn sleeps_while_nothing_plays_and_ducks_when_something_does() {
        let (wake, wakes) = channel();
        let (deck, msgs) = channel();
        let rule = Rule { sources: vec!["talk.exe".into()], targets: vec!["music.exe".into()], ..Default::default() };
        let config = Config { settings: Settings { threshold: 0.05, attack_ms: 60, hold_ms: 200, release_ms: 300 } };
        let shared: SharedRef = Arc::new(Mutex::new(Shared { config, rules: vec![rule.clone()], rev: 0, live: Live::default(), inspector_open: false, quit: false, wake: wake.clone() }));
        let world = Arc::new(Mutex::new(World { lowest: 1.0, gain: 1.0, ..Default::default() }));
        let (sh, w) = (shared.clone(), world.clone());
        let t = std::thread::spawn(move || engine(&sh, &mut Fake(w, false), &wakes, &deck));
        let see = |f: fn(&World) -> bool| { let w = world.clone(); move || f(&w.lock().unwrap()) };
        let set = |playing, level| { let mut w = world.lock().unwrap(); (w.playing, w.level) = (playing, level); drop(w); wake.send(Wake::Check).unwrap(); };
        let asleep = |why: &str| {
            std::thread::sleep(Duration::from_millis(100));
            let before = world.lock().unwrap().ticks;
            std::thread::sleep(Duration::from_millis(500));
            assert_eq!(world.lock().unwrap().ticks, before, "{why}: still ticking");
        };

        until("first look", 500, see(|w| w.refreshes == 1));
        asleep("nothing plays");
        set(true, 0.5);
        let took = until("ducking", 500, see(|w| w.gain < 1.0));
        assert!(took < Duration::from_millis(150), "reacted in {took:?}");
        until("down", 500, see(|w| w.gain == 0.2));
        assert_eq!(shared.lock().unwrap().live.active, [rule]);
        // Silence inside a stream that stays open: hold, fade back, keep listening.
        world.lock().unwrap().level = 0.0;
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(world.lock().unwrap().gain, 0.2, "held");
        until("back up", 1000, see(|w| w.gain == 1.0));
        // The app closes its stream mid-sound: the fade still finishes, then it sleeps.
        world.lock().unwrap().level = 0.5;
        until("down again", 500, see(|w| w.gain == 0.2));
        set(false, 0.0);
        until("back up again", 1000, see(|w| w.gain == 1.0));
        asleep("stream closed");
        assert!(shared.lock().unwrap().live.active.is_empty());
        // A longer hold set hours later doesn't bring the old sound back.
        { let mut sh = shared.lock().unwrap(); sh.config.settings.hold_ms = 5000; sh.rev += 1; }
        wake.send(Wake::Check).unwrap();
        asleep("only the timings changed");
        assert!(see(|w| w.gain == 1.0 && w.refreshes == 1)());
        // A burst of new sessions is one look at them.
        (0..20).for_each(|_| wake.send(Wake::Sessions).unwrap());
        asleep("sessions came");
        assert!(world.lock().unwrap().refreshes <= 3, "{} looks", world.lock().unwrap().refreshes);
        assert_eq!(msgs.try_iter().filter(|m| matches!(m, Msg::Active)).count(), 4, "on, off, on, off");

        shared.lock().unwrap().quit = true;
        wake.send(Wake::Check).unwrap();
        t.join().unwrap();
        assert!(world.lock().unwrap().restored);
    }
}
