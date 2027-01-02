//! Windows audio sessions on all active output devices: measure each app's real output, set per-app volume, restore.
//! All COM objects live on the engine thread (MTA); Windows' notifications only send it a `Wake`.
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, Ordering::SeqCst};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE, PROPERTYKEY};
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, IAgileObject, IAgileObject_Impl};
use windows::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS};
use windows::Win32::System::Threading::CreateEventW;
use windows::core::{BOOL, GUID, IUnknown, Interface, PCWSTR, PWSTR, Ref, Result, implement};

/// What gets the engine out of its sleep.
#[derive(Clone, Copy, PartialEq)]
pub enum Wake {
    /// Sessions or devices came or went: look at them again (`Mixer::refresh`).
    Sessions,
    /// Something else changed: an app started or stopped playing, the rules, the inspector, quitting.
    Check,
}

/// Windows' audio notifications, each turned into a `Wake`.
#[implement(IAudioSessionNotification, IMMNotificationClient)]
struct Notify(mpsc::Sender<Wake>);

impl IAudioSessionNotification_Impl for Notify_Impl {
    fn OnSessionCreated(&self, _: Ref<IAudioSessionControl>) -> Result<()> {
        let _ = self.0.send(Wake::Sessions);
        Ok(())
    }
}

impl IMMNotificationClient_Impl for Notify_Impl {
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> Result<()> {
        let _ = self.0.send(Wake::Sessions);
        Ok(())
    }
    fn OnDeviceAdded(&self, _: &PCWSTR) -> Result<()> {
        let _ = self.0.send(Wake::Sessions);
        Ok(())
    }
    fn OnDeviceRemoved(&self, _: &PCWSTR) -> Result<()> {
        let _ = self.0.send(Wake::Sessions);
        Ok(())
    }
    fn OnDefaultDeviceChanged(&self, _: EDataFlow, _: ERole, _: &PCWSTR) -> Result<()> {
        Ok(())
    }
    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> Result<()> {
        Ok(())
    }
}

const UNKNOWN: i32 = -1;
const DISCONNECTED: i32 = -2;

/// Keeps a session's state (an `AudioSessionState`, or one of the two above) current.
#[implement(IAudioSessionEvents)]
struct Events(Arc<AtomicI32>, mpsc::Sender<Wake>);

impl IAudioSessionEvents_Impl for Events_Impl {
    fn OnStateChanged(&self, state: AudioSessionState) -> Result<()> {
        self.0.store(state.0, SeqCst);
        let _ = self.1.send(if state == AudioSessionStateExpired { Wake::Sessions } else { Wake::Check });
        Ok(())
    }
    fn OnSessionDisconnected(&self, _: AudioSessionDisconnectReason) -> Result<()> {
        self.0.store(DISCONNECTED, SeqCst);
        let _ = self.1.send(Wake::Sessions);
        Ok(())
    }
    fn OnDisplayNameChanged(&self, _: &PCWSTR, _: *const GUID) -> Result<()> {
        Ok(())
    }
    fn OnIconPathChanged(&self, _: &PCWSTR, _: *const GUID) -> Result<()> {
        Ok(())
    }
    fn OnSimpleVolumeChanged(&self, _: f32, _: BOOL, _: *const GUID) -> Result<()> {
        Ok(())
    }
    fn OnChannelVolumeChanged(&self, _: u32, _: *const f32, _: u32, _: *const GUID) -> Result<()> {
        Ok(())
    }
    fn OnGroupingParamChanged(&self, _: *const GUID, _: *const GUID) -> Result<()> {
        Ok(())
    }
}

/// An output device we hear about new sessions from.
struct Device {
    mgr: IAudioSessionManager2,
    notify: IAudioSessionNotification,
}

impl Drop for Device {
    fn drop(&mut self) {
        let _ = unsafe { self.mgr.UnregisterSessionNotification(&self.notify) };
    }
}

/// Session peak meters can lie (Discord's mirrors the whole device mix), so each app's level comes from
/// process loopback: a capture of only that process tree's output (Windows 10 2004+).
pub struct ProcessMeter {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    event: HANDLE,
}

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct Activated(mpsc::SyncSender<()>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(&self, _: Ref<IActivateAudioInterfaceAsyncOperation>) -> Result<()> {
        let _ = self.0.send(());
        Ok(())
    }
}
impl IAgileObject_Impl for Activated_Impl {}

#[repr(C)]
struct PropVariantBlob {
    vt: u16,
    reserved: [u16; 3],
    size: u32,
    data: *const u8,
}

impl ProcessMeter {
    pub fn new(pid: u32) -> Result<Self> {
        unsafe {
            let params = AUDIOCLIENT_ACTIVATION_PARAMS {
                ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
                Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                    ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                        TargetProcessId: pid,
                        ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                    },
                },
            };
            let pv = PropVariantBlob {
                vt: 65, // VT_BLOB
                reserved: [0; 3],
                size: size_of_val(&params) as u32,
                data: &params as *const _ as *const u8,
            };
            let (tx, rx) = mpsc::sync_channel(1);
            let handler: IActivateAudioInterfaceCompletionHandler = Activated(tx).into();
            let op = ActivateAudioInterfaceAsync(
                VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                &IAudioClient::IID,
                Some(&pv as *const _ as *const _),
                &handler,
            )?;
            rx.recv_timeout(Duration::from_secs(2)).map_err(|_| windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL))?;
            let (mut hr, mut unk) = (windows::core::HRESULT(0), None::<IUnknown>);
            op.GetActivateResult(&mut hr, &mut unk)?;
            hr.ok()?;
            let client: IAudioClient = unk.ok_or_else(|| windows::core::Error::from_hresult(windows::Win32::Foundation::E_POINTER))?.cast()?;
            // Process loopback has no mix format; ask for s16 stereo at the usual mix rate (48k) so Windows needn't resample.
            let fmt = WAVEFORMATEX { wFormatTag: 1, nChannels: 2, nSamplesPerSec: 48000, nAvgBytesPerSec: 48000 * 4, nBlockAlign: 4, wBitsPerSample: 16, cbSize: 0 };
            let flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM;
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &fmt, None)?;
            let event = CreateEventW(None, false, false, PCWSTR::null())?;
            client.SetEventHandle(event)?; // required in this mode even though we poll
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            Ok(Self { client, capture, event })
        }
    }

    /// Peak (0..1) of everything captured since the last call.
    pub fn peak(&self) -> Result<f32> {
        let mut peak = 0i32;
        unsafe {
            while self.capture.GetNextPacketSize()? > 0 {
                let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                if frames > 0 && flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 == 0 {
                    let samples = std::slice::from_raw_parts(data as *const i16, frames as usize * 2);
                    peak = samples.iter().fold(peak, |m, &s| m.max((s as i32).abs()));
                }
                self.capture.ReleaseBuffer(frames)?;
            }
        }
        Ok((peak as f32 / 32768.0).min(1.0))
    }
}

impl Drop for ProcessMeter {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
            let _ = CloseHandle(self.event);
        }
    }
}

/// Event context on our volume writes, so session-event listeners can tell AudioDuck from other apps.
const CTX: GUID = GUID::from_u128(0x41d1_0d0c_7a3e_4b5f_9c2d_a0d1_0c4e_5f60);

struct Session {
    name: String,
    sid: String, // GetSessionIdentifier: app + device, survives the session being recreated
    root: u32,
    tree: Vec<u32>, // its process, then each parent
    ctl: IAudioSessionControl2,
    events: IAudioSessionEvents,
    state: Arc<AtomicI32>,
    vol: ISimpleAudioVolume, // the user's own volume (what mixers show and set): read, never ducked
    // Ducking lowers the per-channel volumes instead, which multiply with the user's and no mixer touches, so the
    // user can change an app's volume mid-duck without AudioDuck overwriting it or putting an old value back.
    chan: IChannelAudioVolume,
    meter: IAudioMeterInformation,
    last_set: Option<f32>, // gain we last wrote to every channel; None = channels untouched
}

impl Session {
    fn playing(&self) -> bool {
        self.state.load(SeqCst) == AudioSessionStateActive.0
    }

    fn gone(&self) -> bool {
        [DISCONNECTED, AudioSessionStateExpired.0].contains(&self.state.load(SeqCst))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = unsafe { self.ctl.UnregisterAudioSessionNotification(&self.events) };
    }
}

fn set_channels(chan: &IChannelAudioVolume, g: f32) -> bool {
    unsafe { chan.GetChannelCount().and_then(|n| chan.SetAllVolumes(&vec![g; n as usize], &CTX)) }.is_ok()
}

pub struct Mixer {
    wake: mpsc::Sender<Wake>,
    enumerator: Option<IMMDeviceEnumerator>, // once it reports device changes
    devices: HashMap<String, Device>,        // active outputs by device id
    sessions: HashMap<String, Session>,
    procs: HashMap<u32, (String, u32)>, // as of the last new session; listing them is the slow part of a refresh
    // Root pids of the apps to measure. Each has a loopback only while something in its process tree plays (and for
    // LINGER after): a loopback wakes up 100 times a second even when the app is silent or has no stream at all.
    measured: HashSet<u32>,
    // root pid -> meter and when its app last played; None = loopback failed, use the session meter; absent = app not
    // measured (reads as 0)
    loopbacks: HashMap<u32, (Option<ProcessMeter>, Instant)>,
    // root pid -> app name of running rule sources. Their own sessions aren't enough: a child process with another
    // name can be the one playing.
    watched: HashMap<u32, String>,
    state_path: PathBuf,
    // Windows remembers per-app channel volumes, so sessions that vanish while ducked (or all of them, if we died) get
    // full channels back when they reappear. Keyed by session identifier.
    pending_restore: HashSet<String>,
    saved: HashSet<String>,
    // Builds before channel ducking lowered the user's volume itself and left sid -> their volume in LEGACY_STATE for
    // sessions that vanished ducked; each gets it back once, when it reappears.
    legacy: HashMap<String, f32>,
}

/// Opening a loopback delays the first level by about 20 ms, so an app that stops and starts again keeps its own.
const LINGER: Duration = Duration::from_secs(2);

const LEGACY_STATE: &str = "ducked_state.json";

/// pid -> (lowercase exe name, parent pid)
pub fn processes() -> HashMap<u32, (String, u32)> {
    let mut out = HashMap::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
        let mut e = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            out.insert(e.th32ProcessID, (String::from_utf16_lossy(&e.szExeFile[..len]).to_lowercase(), e.th32ParentProcessID));
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    out
}

/// Topmost ancestor with the same exe name, so the loopback covers the whole app (renderers, utilities).
fn root_pid(procs: &HashMap<u32, (String, u32)>, pid: u32, name: &str) -> u32 {
    let mut cur = pid;
    for _ in 0..32 {
        match procs.get(&cur).and_then(|(_, ppid)| procs.get(ppid).map(|(n, _)| (n, *ppid))) {
            Some((n, ppid)) if n == name && ppid != cur => cur = ppid,
            _ => break,
        }
    }
    cur
}

/// A process and its ancestors.
fn tree(procs: &HashMap<u32, (String, u32)>, pid: u32) -> Vec<u32> {
    let mut out = vec![pid];
    while let Some(&(_, parent)) = procs.get(out.last().unwrap())
        && procs.contains_key(&parent)
        && !out.contains(&parent)
    {
        out.push(parent);
    }
    out
}

/// A string Windows allocated for us.
fn take(s: PWSTR) -> String {
    unsafe {
        let out = s.to_string().unwrap_or_default();
        CoTaskMemFree(Some(s.0 as _));
        out
    }
}

impl Mixer {
    pub fn new(state_path: PathBuf, wake: mpsc::Sender<Wake>) -> Self {
        let pending: HashSet<String> = std::fs::read_to_string(&state_path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        let legacy = std::fs::read_to_string(state_path.with_file_name(LEGACY_STATE)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        Self { wake, enumerator: None, devices: HashMap::new(), sessions: HashMap::new(), procs: HashMap::new(), measured: HashSet::new(), loopbacks: HashMap::new(), watched: HashMap::new(), state_path, saved: pending.clone(), pending_restore: pending, legacy }
    }

    /// Brings `devices` in line with the active outputs. New ones report their new sessions from here on. False if one
    /// couldn't be opened.
    fn update_devices(&mut self) -> Result<bool> {
        unsafe {
            if self.enumerator.is_none() {
                let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                let notify: IMMNotificationClient = Notify(self.wake.clone()).into();
                en.RegisterEndpointNotificationCallback(&notify)?; // never unregistered: the mixer lives as long as the process
                self.enumerator = Some(en);
            }
            let Some(en) = &self.enumerator else { return Ok(false) };
            let list = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
            let (mut active, mut ok) = (HashSet::new(), true);
            for i in 0..list.GetCount()? {
                let device = list.Item(i)?;
                let id = take(device.GetId()?);
                if !self.devices.contains_key(&id) {
                    let open = || {
                        let mgr: IAudioSessionManager2 = device.Activate(CLSCTX_ALL, None)?;
                        let notify: IAudioSessionNotification = Notify(self.wake.clone()).into();
                        mgr.RegisterSessionNotification(&notify)?;
                        Result::Ok(Device { mgr, notify })
                    };
                    match open() {
                        Ok(d) => _ = self.devices.insert(id.clone(), d),
                        Err(_) => ok = false,
                    }
                }
                active.insert(id);
            }
            self.devices.retain(|id, _| active.contains(id));
            Ok(ok)
        }
    }

    /// Looks at every device and session again; needed after a `Wake::Sessions` or when the rules change.
    /// `measure(app)`: whether that app needs an accurate level (each loopback costs a capture pipeline).
    /// `watch(app)`: a rule source, measured also when only a child process of it has the session.
    /// `scan`: list the running processes again even without a new session, for sources that have none yet.
    /// False when Windows refused some of it (say, its audio service is restarting): try again later.
    pub fn refresh(&mut self, measure: impl Fn(&str) -> bool, watch: impl Fn(&str) -> bool, mut scan: bool) -> bool {
        // Sessions that ended come back as new ones, so let go of them before looking.
        if self.sessions.values().any(|s| s.state.load(SeqCst) == DISCONNECTED) {
            self.devices.clear(); // the audio service may have restarted under them
        }
        let (gone, kept) = std::mem::take(&mut self.sessions).into_iter().partition(|(_, s)| s.gone());
        self.sessions = kept;
        self.let_go(gone);

        let Ok(mut ok) = self.update_devices() else { return false };
        if scan {
            self.procs = processes();
        }
        let me = std::process::id();
        let mut found = HashMap::new();
        let mut legacy_hit = false;
        let mut broken = vec![];
        for (id, device) in &self.devices {
            unsafe {
                let Ok(sessions) = device.mgr.GetSessionEnumerator() else {
                    broken.push(id.clone());
                    continue;
                };
                for j in 0..sessions.GetCount().unwrap_or(0) {
                    let Ok(ctl) = sessions.GetSession(j).and_then(|c| c.cast::<IAudioSessionControl2>()) else { continue };
                    let pid = ctl.GetProcessId().unwrap_or(0);
                    if pid == 0 || pid == me || ctl.GetState().is_ok_and(|s| s == AudioSessionStateExpired) {
                        continue; // pid 0 = system sounds
                    }
                    let Ok(key) = ctl.GetSessionInstanceIdentifier().map(take) else { continue };
                    if let Some(s) = self.sessions.remove(&key) {
                        found.insert(key, s);
                        continue;
                    }
                    if !std::mem::replace(&mut scan, true) {
                        self.procs = processes();
                    }
                    let Some((name, _)) = self.procs.get(&pid) else { continue };
                    let (Ok(vol), Ok(chan), Ok(meter)) = (ctl.cast::<ISimpleAudioVolume>(), ctl.cast::<IChannelAudioVolume>(), ctl.cast::<IAudioMeterInformation>()) else { continue };
                    let Ok(sid) = ctl.GetSessionIdentifier().map(take) else { continue };
                    let state = Arc::new(AtomicI32::new(UNKNOWN));
                    let events: IAudioSessionEvents = Events(state.clone(), self.wake.clone()).into();
                    if ctl.RegisterAudioSessionNotification(&events).is_err() {
                        ok = false;
                        continue;
                    }
                    // Only if no notification came first: that one is newer.
                    let _ = state.compare_exchange(UNKNOWN, ctl.GetState().map_or(UNKNOWN, |s| s.0), SeqCst, SeqCst);
                    // A session recreated while we had it ducked starts with the ducked channels (Windows persists them).
                    if self.pending_restore.remove(&sid) {
                        set_channels(&chan, 1.0);
                    }
                    if let Some(v) = self.legacy.remove(&sid) {
                        let _ = vol.SetMasterVolume(v, &CTX);
                        legacy_hit = true;
                    }
                    let (root, tree) = (root_pid(&self.procs, pid, name), tree(&self.procs, pid));
                    found.insert(key, Session { name: name.clone(), sid, root, tree, ctl, events, state, vol, chan, meter, last_set: None });
                }
            }
        }
        for id in broken {
            self.devices.remove(&id);
            ok = false;
        }
        if legacy_hit {
            let path = self.state_path.with_file_name(LEGACY_STATE);
            let _ = if self.legacy.is_empty() { std::fs::remove_file(path) } else { std::fs::write(path, serde_json::to_string(&self.legacy).unwrap_or_default()) };
        }
        let gone = std::mem::replace(&mut self.sessions, found);
        self.let_go(gone);

        self.watched = self.procs.iter().filter(|(_, (n, _))| watch(n)).map(|(&pid, (n, _))| (root_pid(&self.procs, pid, n), n.clone())).collect();
        self.measured = self.sessions.values().filter(|s| measure(&s.name)).map(|s| s.root).chain(self.watched.keys().copied()).collect();
        ok
    }

    fn let_go(&mut self, sessions: HashMap<String, Session>) {
        for mut s in sessions.into_values() {
            if s.last_set.is_some() {
                self.pending_restore.insert(s.sid.clone()); // in case it comes back with the ducked channels
            }
            restore(&mut s); // best effort: the session is usually gone already
        }
    }

    /// Opens the loopbacks of the measured apps that started playing and closes those of the ones that stopped a while ago.
    fn listen(&mut self) {
        let playing: HashSet<u32> = self.sessions.values().filter(|s| s.playing()).flat_map(|s| &s.tree).copied().collect();
        let now = Instant::now();
        for &r in self.measured.intersection(&playing) {
            self.loopbacks.entry(r).or_insert_with(|| (ProcessMeter::new(r).ok(), now)).1 = now;
        }
        self.loopbacks.retain(|r, (_, played)| self.measured.contains(r) && now - *played < LINGER);
    }

    /// Whether a measured app is playing or just was, so its level can change at any moment.
    pub fn listening(&self) -> bool {
        !self.loopbacks.is_empty()
    }

    /// Each app's peak since the last call.
    pub fn peaks(&mut self) -> HashMap<String, f32> {
        let mut out: HashMap<String, f32> = HashMap::new();
        let mut read = HashSet::new();
        for (&root, name) in &self.watched {
            let e = out.entry(name.clone()).or_default();
            if let Some((Some(m), _)) = self.loopbacks.get(&root)
                && read.insert(root)
            {
                *e = e.max(m.peak().unwrap_or(0.0));
            }
        }
        for s in self.sessions.values() {
            let peak = match self.loopbacks.get(&s.root) {
                Some((Some(m), _)) if read.insert(s.root) => m.peak().unwrap_or(0.0),
                Some((Some(_), _)) => 0.0, // already drained this app's loopback this call
                Some((None, _)) => unsafe { s.meter.GetPeakValue().unwrap_or(0.0) },
                None => 0.0,
            };
            let e = out.entry(s.name.clone()).or_default();
            *e = e.max(peak);
        }
        self.listen(); // after reading, so the end of a sound that just stopped counts
        out
    }

    pub fn apply(&mut self, gains: &HashMap<String, f32>) {
        for s in self.sessions.values_mut() {
            let g = gains.get(&s.name).copied().unwrap_or(1.0);
            if s.last_set.is_none() && g >= 1.0 {
                continue; // not ducked and not about to be: no COM calls
            }
            if g >= 1.0 {
                restore(s);
                continue;
            }
            if s.last_set.is_none_or(|last| (g - last).abs() > 0.001) && set_channels(&s.chan, g) {
                s.last_set = Some(g);
            }
        }
        self.save_state();
    }

    pub fn restore_all(&mut self) {
        self.sessions.values_mut().for_each(restore);
        self.save_state();
    }

    /// User-facing volume of each app (ducking doesn't change it).
    pub fn volumes(&self) -> HashMap<String, f32> {
        self.sessions.values().filter_map(|s| Some((s.name.clone(), unsafe { s.vol.GetMasterVolume() }.ok()?))).collect()
    }

    fn save_state(&mut self) {
        let mut ducked: HashSet<String> = self.sessions.values().filter(|s| s.last_set.is_some()).map(|s| s.sid.clone()).collect();
        ducked.extend(self.pending_restore.iter().cloned());
        if ducked != self.saved {
            let _ = std::fs::write(&self.state_path, serde_json::to_string(&ducked).unwrap_or_default());
            self.saved = ducked;
        }
    }
}

fn restore(s: &mut Session) {
    if s.last_set.is_some() {
        set_channels(&s.chan, 1.0);
    }
    s.last_set = None;
}
