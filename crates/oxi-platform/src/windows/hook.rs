//! `WH_KEYBOARD_LL` hook thread (ARCHITECTURE section 2, section 11 items 6-12).
//!
//! The thread owns its own `GetMessage` loop, so a busy coordinator never pushes the hook past
//! `LowLevelHooksTimeout`. The callback maps the key, asks the core [`Tracker`] and does what the
//! [`oxi_core::hotkey::Verdict`] says; every decision lives in the tracker.

use std::cell::RefCell;
use std::io;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use oxi_core::hotkey::{Chord, Ctx, Key, KeyId, KeyInput, Tracker};
use oxi_core::machine::{Event, Phase, PhaseCell};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::SystemInformation::GetTickCount;
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentThreadId, INFINITE, SetEvent, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, HHOOK, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, MSG, PM_NOREMOVE,
    PeekMessageW, PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL,
    WM_APP, WM_KEYDOWN, WM_QUIT, WM_SYSKEYDOWN,
};

use super::input::MODIFIERS;
use super::keys;
use super::ring::{self, Consumer, Producer};

/// `dwExtraInfo` of every key `OxiYapper` injects ("OXIY"): the hook passes such keys untracked.
pub const INJECT_TAG: usize = 0x4F58_4959;

/// The person's own key-downs the hook saw (see [`own_key`]); only compared, never a key.
static OWN_KEYS: AtomicU64 = AtomicU64::new(0);
/// The hook is installed: while it is not, [`own_keys`] cannot tell and answers `None`.
static HOOKED: AtomicBool = AtomicBool::new(false);

/// When the last `ChordDown` was pressed, by the key event's own time (d11).
static CHORD_DOWN_AT: Mutex<Option<Instant>> = Mutex::new(None);

/// When the chord went down for the last `ChordDown`, once: the key event's own time, so the
/// wait before the hook ran counts too (within the 10-16 ms tick). `None` once taken.
pub fn take_chord_down() -> Option<Instant> {
    CHORD_DOWN_AT.lock().ok()?.take()
}

/// `now` moved back by the age of a key event stamped `event_ms`, `now_ms` being the tick count
/// (`GetTickCount`, the base of the hook's `time`) at `now`. The count wraps every 49.7 days; an
/// age past a minute is no real key-down, so it gives `now`.
fn pressed_at(now: Instant, now_ms: u32, event_ms: u32) -> Instant {
    let age = Duration::from_millis(u64::from(now_ms.wrapping_sub(event_ms)));
    if age > Duration::from_secs(60) {
        return now;
    }
    now.checked_sub(age).unwrap_or(now)
}

/// How many of the person's own key-downs the hook has seen, for the optional Enter's "field
/// edited" check; `None` while no hook is installed. Windows may drop a hook that answered too
/// slowly without telling: then the count stands still.
pub fn own_keys() -> Option<u64> {
    HOOKED
        .load(Ordering::Relaxed)
        .then(|| OWN_KEYS.load(Ordering::Relaxed))
}

/// A key-down of the person's own that may edit a field: not injected by us, not a modifier
/// alone, not a chord key pressed while the rest of the chord is `held` (its re-press in the
/// hold gap, its auto-repeat). A chord key alone types (Space of Ctrl+Space): it counts.
/// Unknown keys count (ISO `<>` types), so does Esc.
fn own_key(input: KeyInput, chord: &Chord, held: impl Fn(Key) -> bool) -> bool {
    if !input.down || input.ours {
        return false;
    }
    match input.key {
        KeyId::Known(k) => {
            // `is_held` with every key down but this one is false only when it is a chord key.
            let chord_key = !chord.is_held(|c| c != k);
            let dictation = chord_key && chord.is_held(|c| c == k || held(c));
            !MODIFIERS.contains(&k) && !dictation
        }
        KeyId::Other(_) => true,
    }
}

/// Posted to the hook thread when [`Command`]s wait in its channel.
const WM_HOOK_COMMAND: u32 = WM_APP;

enum Command {
    SetChord(Chord),
    SetEscCancels(bool),
    SetCapture { on: bool, swallow: bool },
    Reinstall,
    Poll,
}

/// Everything the callback needs; lives in the hook thread's [`STATE`].
struct State {
    tracker: Tracker,
    phase: PhaseCell,
    capture_swallow: bool,
    on_event: EventOut,
    on_captured: Sender<(Key, bool)>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Where the callback puts machine events: a ring that exists from the start, so the callback never
/// allocates, and an auto-reset event that wakes [`Relay`], which hands them on in order.
struct EventOut {
    ring: Producer<Event>,
    /// The `HANDLE` of the event, as a number (`HANDLE` is not `Send`).
    wake: usize,
}

impl EventOut {
    /// False when the ring was full and the event is lost (counted in the ring).
    fn send(&mut self, event: Event) -> bool {
        let kept = self.ring.push(event);
        // SAFETY: the handle is open for as long as the owning `Relay` lives, which outlives the
        // hook thread; a failed call only delays the relay until the next event.
        unsafe { SetEvent(self.wake as HANDLE) };
        kept
    }
}

/// The thread that moves events from the ring to the coordinator's channel, where a send may
/// allocate. Ends, after a last drain, when dropped (the hook thread is gone by then).
struct Relay {
    stop: Arc<AtomicBool>,
    wake: usize,
    thread: Option<JoinHandle<()>>,
}

impl Relay {
    fn start(mut ring: Consumer<Event>, to: Sender<Event>) -> io::Result<Self> {
        // SAFETY: no security attributes, no name; an auto-reset event that starts unsignalled.
        let wake = unsafe { CreateEventW(ptr::null(), 0, 0, ptr::null()) };
        if wake.is_null() {
            return Err(io::Error::last_os_error());
        }
        let wake = wake as usize;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("hook-events".into())
            .spawn(move || {
                let mut warned = 0;
                loop {
                    // SAFETY: the handle is closed only after this thread is joined.
                    unsafe { WaitForSingleObject(wake as HANDLE, INFINITE) };
                    let stopping = flag.load(Ordering::Acquire);
                    while let Some(event) = ring.pop() {
                        if to.send(event).is_err() {
                            return;
                        }
                    }
                    let lost = ring.dropped();
                    if lost != warned {
                        warned = lost;
                        tracing::warn!(lost, "hook events lost, the ring was full");
                    }
                    if stopping {
                        return;
                    }
                }
            });
        match thread {
            Ok(thread) => Ok(Self {
                stop,
                wake,
                thread: Some(thread),
            }),
            Err(e) => {
                // SAFETY: opened above and not shared.
                unsafe { CloseHandle(wake as HANDLE) };
                Err(e)
            }
        }
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // SAFETY: the handle is open until the close below.
        unsafe { SetEvent(self.wake as HANDLE) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        // SAFETY: the only thread that waits on it is joined.
        unsafe { CloseHandle(self.wake as HANDLE) };
    }
}

/// The global hotkey hook.
pub struct Hook;

impl Hook {
    /// Starts the hook thread and installs the hook. Machine events go to `on_event`, keys seen
    /// in capture mode to `on_captured`. Fails when Windows refuses the hook.
    pub fn spawn(
        chord: Chord,
        phase: PhaseCell,
        on_event: Sender<Event>,
        on_captured: Sender<(Key, bool)>,
    ) -> io::Result<HookHandle> {
        let (ring, events) = ring::ring(ring::CAPACITY);
        let relay = Relay::start(events, on_event)?;
        let state = State {
            tracker: Tracker::new(chord),
            phase,
            capture_swallow: false,
            on_event: EventOut {
                ring,
                wake: relay.wake,
            },
            on_captured,
        };
        let (ready_tx, ready_rx) = mpsc::channel();
        let (commands, commands_rx) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("hook".into())
            .spawn(move || run(state, &commands_rx, &ready_tx))?;
        let ready = ready_rx.recv();
        match ready {
            Ok(Ok(thread_id)) => Ok(HookHandle {
                thread_id,
                commands,
                thread: Some(thread),
                _relay: relay,
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                let _ = thread.join();
                Err(io::Error::other("hook thread ended before installing"))
            }
        }
    }
}

/// Controls the running hook thread; dropping it unhooks and joins the thread.
pub struct HookHandle {
    thread_id: u32,
    commands: Sender<Command>,
    thread: Option<JoinHandle<()>>,
    /// Dropped after the hook thread is joined (field order), so its last drain sees every event.
    _relay: Relay,
}

impl HookHandle {
    /// Replaces the chord (the coordinator calls it when the phase is Idle, item 11).
    pub fn set_chord(&self, chord: Chord) {
        self.send(Command::SetChord(chord));
    }

    /// `hotkey.esc_cancels`: while it is off (the default) the hook never swallows Esc.
    pub fn set_esc_cancels(&self, on: bool) {
        self.send(Command::SetEscCancels(on));
    }

    /// Hotkey capture on or off; `swallow` while the settings window is foreground.
    pub fn set_capture(&self, on: bool, swallow: bool) {
        self.send(Command::SetCapture { on, swallow });
    }

    /// Installs the hook again (resume, session unlock: item 12) and forgets keys whose
    /// key-up was lost; a chord that is no longer held gives `ChordUp`.
    pub fn reinstall(&self) {
        self.send(Command::Reinstall);
    }

    /// Answers `Effect::PollChord` (item 8): forgets keys whose key-up was lost, then sends
    /// `ChordPolled` with the physical chord state.
    pub fn poll(&self) {
        self.send(Command::Poll);
    }

    /// Unhooks and joins the thread.
    pub fn stop(self) {
        drop(self);
    }

    fn send(&self, command: Command) {
        if self.commands.send(command).is_ok() {
            post(self.thread_id, WM_HOOK_COMMAND);
        }
    }
}

impl Drop for HookHandle {
    fn drop(&mut self) {
        post(self.thread_id, WM_QUIT);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn post(thread_id: u32, message: u32) {
    // SAFETY: posting a message without pointers to a thread id; a dead thread only fails.
    if unsafe { PostThreadMessageW(thread_id, message, 0, 0) } == 0 {
        tracing::warn!(error = %io::Error::last_os_error(), message, "hook thread message lost");
    }
}

fn run(state: State, commands: &Receiver<Command>, ready: &Sender<io::Result<u32>>) {
    let mut msg = MSG::default();
    // SAFETY: `msg` is a valid MSG; this call only creates the thread's message queue, so
    // PostThreadMessageW cannot fail once `ready` is sent.
    unsafe { PeekMessageW(&raw mut msg, ptr::null_mut(), 0, 0, PM_NOREMOVE) };
    STATE.set(Some(state));
    pin_hot_pages();
    let mut hook = match install() {
        Ok(hook) => hook,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    HOOKED.store(true, Ordering::Relaxed);
    // SAFETY: no arguments, no preconditions.
    let _ = ready.send(Ok(unsafe { GetCurrentThreadId() }));
    // SAFETY: `msg` is a valid MSG; a null window takes every message of this thread.
    while unsafe { GetMessageW(&raw mut msg, ptr::null_mut(), 0, 0) } > 0 {
        if msg.message == WM_HOOK_COMMAND {
            for command in commands.try_iter() {
                apply(command, &mut hook);
            }
        }
    }
    HOOKED.store(false, Ordering::Relaxed);
    uninstall(hook);
}

fn apply(command: Command, hook: &mut HHOOK) {
    if let Command::Reinstall = command {
        uninstall(*hook);
        *hook = install().unwrap_or_else(|e| {
            tracing::error!(error = %e, "hotkey hook reinstall failed");
            ptr::null_mut()
        });
        HOOKED.store(!hook.is_null(), Ordering::Relaxed);
    }
    let mut moved = false;
    STATE.with_borrow_mut(|state| {
        let Some(s) = state.as_mut() else { return };
        match command {
            Command::SetChord(chord) => {
                let old = s.tracker.chord().buffer_span();
                s.tracker.set_chord(chord);
                // A new chord is a new buffer: its pages are pinned, the old buffer's are let go.
                if s.tracker.chord().buffer_span() != old {
                    super::pin::unpin(old.0, old.1);
                    moved = true;
                }
            }
            Command::SetEscCancels(on) => s.tracker.set_esc_cancels(on),
            Command::SetCapture { on, swallow } => {
                s.tracker.set_capture(on);
                s.capture_swallow = swallow;
            }
            Command::Reinstall => {
                if let Some(event) = s.tracker.resync(keys::id_held) {
                    let _ = s.on_event.send(event);
                }
            }
            Command::Poll => {
                // The poll answer says whether the chord is up, so resync's own ChordUp is dropped.
                let _ = s.tracker.resync(keys::id_held);
                let held = keys::chord_held_now(s.tracker.chord());
                let _ = s.on_event.send(Event::ChordPolled { held });
            }
        }
    });
    // The unpin may have let go of a neighbour that shared a page: everything is pinned again.
    if moved {
        pin_hot_pages();
    }
}

/// Locks what the callback touches into the working set, so neither the daemon's idle trim
/// ([`super::trim_private_pages`]) nor another tool that empties working sets can send it to the
/// pagefile: a hard fault inside the callback past `LowLevelHooksTimeout` drops the hook. Runs on the
/// hook thread: its stack, its thread-local state, the chord buffer, the phase cell, the statics and
/// the event ring. The key-capture channel (settings' "press the new hotkey" mode, off while
/// dictating) still sends through `mpsc` and may allocate.
fn pin_hot_pages() {
    use super::pin::{pin, pin_stack_top};
    pin_stack_top();
    super::pin::pin_thread_block();
    STATE.with(|cell| {
        pin(ptr::from_ref(cell) as usize, size_of_val(cell));
        if let Ok(state) = cell.try_borrow()
            && let Some(s) = state.as_ref()
        {
            pin_chord(&s.tracker);
            pin(s.phase.addr(), 1);
            let ring = &s.on_event.ring;
            for (addr, len) in [ring.state_span(), ring.slots_span()] {
                pin(addr, len);
            }
        }
    });
    pin(ptr::from_ref(&OWN_KEYS) as usize, size_of::<AtomicU64>());
    pin(
        ptr::from_ref(&CHORD_DOWN_AT) as usize,
        size_of::<Mutex<Option<Instant>>>(),
    );
    pin(ptr::from_ref(&HOOKED) as usize, size_of::<AtomicBool>());
}

fn pin_chord(tracker: &Tracker) {
    let (addr, len) = tracker.chord().buffer_span();
    super::pin::pin(addr, len);
}

fn install() -> io::Result<HHOOK> {
    // SAFETY: a null name asks for the exe's own module handle, valid for the process lifetime.
    let module = unsafe { GetModuleHandleW(ptr::null()) };
    // SAFETY: `keyboard_proc` has the HOOKPROC signature and lives as long as the process; a
    // low-level hook with thread id 0 is global and called on this thread's message loop.
    let hook = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), module, 0) };
    if hook.is_null() {
        Err(io::Error::last_os_error())
    } else {
        Ok(hook)
    }
}

fn uninstall(hook: HHOOK) {
    if !hook.is_null() {
        // SAFETY: `hook` came from SetWindowsHookExW on this thread and is unhooked once.
        unsafe { UnhookWindowsHookEx(hook) };
    }
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        // SAFETY: for WH_KEYBOARD_LL with code >= 0, `lparam` points to a KBDLLHOOKSTRUCT that
        // is valid for the duration of this call.
        let event = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        // A panic must not unwind into Windows; in dev and test builds the key then passes.
        // Release builds abort on panic, so `on_key` itself never panics on re-entry.
        if std::panic::catch_unwind(|| on_key(event, wparam)).unwrap_or(false) {
            return 1;
        }
    }
    // SAFETY: the hook's own arguments, passed on unchanged.
    unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) }
}

/// Runs one key event through the tracker; true means swallow it.
fn on_key(event: &KBDLLHOOKSTRUCT, wparam: WPARAM) -> bool {
    let input = KeyInput {
        // VK codes are below 256; anything else is an untracked Other.
        key: keys::key_id(
            u16::try_from(event.vkCode).unwrap_or(u16::MAX),
            event.flags & LLKHF_EXTENDED != 0,
        ),
        down: matches!(u32::try_from(wparam), Ok(WM_KEYDOWN | WM_SYSKEYDOWN)),
        ours: event.dwExtraInfo == INJECT_TAG,
    };
    // The blocker's SendInput re-enters this callback on this thread before it returns, so the
    // state is borrowed only to decide; a borrow that is still held passes the key untouched.
    let verdict = STATE.with(|cell| {
        let mut state = cell.try_borrow_mut().ok()?;
        let s = state.as_mut()?;
        let ctx = Ctx {
            recording: s.phase.load() == Phase::Recording,
            capture_swallow: s.capture_swallow,
        };
        if own_key(input, s.tracker.chord(), keys::key_held) {
            OWN_KEYS.fetch_add(1, Ordering::Relaxed);
        }
        #[cfg_attr(not(test), expect(unused_mut, reason = "only a test changes it"))]
        let mut verdict = s.tracker.on_key(input, ctx);
        #[cfg(test)]
        tests::seam(input, &mut verdict);
        if verdict.event == Some(Event::ChordDown)
            && let Ok(mut at) = CHORD_DOWN_AT.lock()
        {
            // SAFETY: no arguments; reads the tick count.
            let now_ms = unsafe { GetTickCount() };
            *at = Some(pressed_at(Instant::now(), now_ms, event.time));
        }
        if let Some(event) = verdict.event {
            let _ = s.on_event.send(event);
        }
        if let Some(captured) = verdict.captured {
            let _ = s.on_captured.send(captured);
        }
        Some((verdict.suppress_start, verdict.swallow))
    });
    let Some((suppress_start, swallow)) = verdict else {
        return false;
    };
    if suppress_start && let Err(e) = keys::send_start_blocker() {
        tracing::warn!(error = %e, "Start menu blocker not sent");
    }
    swallow
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use oxi_core::hotkey::{KeyId, Verdict};

    use super::*;

    /// Every untagged key-up asks for the Start blocker, as a Win-up ending a Win chord does,
    /// so the blocker path runs from the callback without pressing Win.
    static FORCE_START_BLOCKER: AtomicBool = AtomicBool::new(false);
    /// Our own injected events the callback saw.
    static OURS_SEEN: AtomicUsize = AtomicUsize::new(0);

    pub(super) fn seam(input: KeyInput, verdict: &mut Verdict) {
        if input.ours {
            OURS_SEEN.fetch_add(1, Ordering::Relaxed);
        } else if !input.down && FORCE_START_BLOCKER.load(Ordering::Relaxed) {
            verdict.suppress_start = true;
        }
    }

    /// d11 review #3: the key-down time comes from the event's own tick, across the wrap.
    #[test]
    fn a_key_down_is_dated_by_its_own_tick() {
        let now = Instant::now() + Duration::from_secs(120);
        let at = |now_ms, event_ms| now - pressed_at(now, now_ms, event_ms);
        assert_eq!(at(5_000, 4_700), Duration::from_millis(300));
        assert_eq!(at(100, u32::MAX - 199), Duration::from_millis(300));
        assert_eq!(at(5_000, 5_000), Duration::ZERO);
        // A stamp from the future or a minute old is no key-down of this press.
        assert_eq!(at(5_000, 5_001), Duration::ZERO);
        assert_eq!(at(70_000, 1_000), Duration::ZERO);
    }

    /// Review d08 #4: what counts as the person's own key for the optional Enter.
    #[test]
    fn own_keys_are_untagged_downs_other_than_modifiers_and_the_chord() {
        let chord = Chord::parse(&["Ctrl".into(), "Space".into()]).unwrap();
        let key = |key, down, ours| KeyInput { key, down, ours };
        let a = KeyId::Known(Key::A);
        let ctrl_down = |k: Key| k == Key::LCtrl;
        for (input, want) in [
            (key(a, true, false), true),
            (key(KeyId::Known(Key::Esc), true, false), true),
            (key(KeyId::Other(0xE2), true, false), true),
            (key(a, false, false), false),
            (key(a, true, true), false),
            (key(KeyId::Known(Key::Space), true, false), false),
            (key(KeyId::Known(Key::RCtrl), true, false), false),
            (key(KeyId::Known(Key::LShift), true, false), false),
        ] {
            assert_eq!(own_key(input, &chord, ctrl_down), want, "{input:?}");
        }
        // Review d08 re-review: a bare Space with Ctrl up types a space into the field.
        let space = key(KeyId::Known(Key::Space), true, false);
        assert!(own_key(space, &chord, |_| false));
        // Typing while the whole chord is held still counts.
        let held = |k: Key| matches!(k, Key::LCtrl | Key::Space);
        assert!(own_key(key(a, true, false), &chord, held));
    }

    /// Puts a tracker on the Ctrl+Alt+Shift+F24 chord into this thread's `STATE`, as the hook thread
    /// does, and returns the consumer end of its event ring (no wake event: nobody waits on it).
    fn install_test_state() -> Consumer<Event> {
        let chord =
            Chord::parse(&["Ctrl".into(), "Alt".into(), "Shift".into(), "F24".into()]).unwrap();
        let (ring, events) = ring::ring(ring::CAPACITY);
        let (captured, keep) = mpsc::channel();
        std::mem::forget(keep);
        STATE.with(|cell| {
            *cell.borrow_mut() = Some(State {
                tracker: Tracker::new(chord),
                phase: PhaseCell::default(),
                capture_swallow: false,
                on_event: EventOut { ring, wake: 0 },
                on_captured: captured,
            });
        });
        events
    }

    /// Whether the page holding `addr` is in this process's working set.
    fn resident(addr: usize) -> bool {
        use windows_sys::Win32::System::ProcessStatus::K32QueryWorkingSetEx;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        #[repr(C)]
        struct Info {
            address: usize,
            attributes: usize,
        }
        let mut info = Info {
            address: addr & !0xfff,
            attributes: 0,
        };
        // SAFETY: one PSAPI_WORKING_SET_EX_INFORMATION-shaped entry (address, flags) and its size.
        let ok = unsafe {
            K32QueryWorkingSetEx(
                GetCurrentProcess(),
                (&raw mut info).cast(),
                u32::try_from(size_of::<Info>()).unwrap(),
            )
        };
        assert_ne!(ok, 0, "QueryWorkingSetEx failed");
        info.attributes & 1 != 0 // the Valid bit
    }

    /// The ring, its wake event and the relay carry a burst to the channel whole and in order, and a
    /// drop right after the last send still delivers all of it.
    #[test]
    fn the_relay_hands_a_burst_on_in_order() {
        let (ring, events) = ring::ring(ring::CAPACITY);
        let (tx, rx) = mpsc::channel();
        let relay = Relay::start(events, tx).unwrap();
        let mut out = EventOut {
            ring,
            wake: relay.wake,
        };
        for i in 0..200 {
            let event = if i % 2 == 0 {
                Event::ChordDown
            } else {
                Event::ChordUp
            };
            assert!(out.send(event));
        }
        drop(relay);
        let got: Vec<Event> = rx.try_iter().collect();
        assert_eq!(got.len(), 200);
        assert!(got.iter().enumerate().all(|(i, e)| *e
            == if i % 2 == 0 {
                Event::ChordDown
            } else {
                Event::ChordUp
            }));
    }

    /// R7.1 review: the daemon's own trim walk leaves what the callback touches in the working set
    /// (the thread's TEB too), while pages that are not pinned go. Not checked: the PEB (the trim
    /// thread's own allocations read it, so it is resident whatever is pinned) and the hook
    /// statics (the walk keeps the exe's written pages whole).
    #[test]
    fn pinned_hook_pages_stay_resident_through_the_trim() {
        use super::super::pin;
        use windows_sys::Win32::System::Threading::GetCurrentThreadStackLimits;
        let _events = install_test_state();
        pin_hot_pages();
        let control = vec![7u8; 128 * 4096];
        std::hint::black_box(&control);
        // Every address is read before the trim and only queried after it, on the trim's own
        // thread: this thread waits in `join`, so nothing here pulls a page back in (the trim's
        // own failed calls write the last error into its caller's TEB, and any read of the
        // state or the ring would fault their pages in).
        let (mut low, mut high) = (0usize, 0usize);
        // SAFETY: two valid out-pointers.
        unsafe { GetCurrentThreadStackLimits(&raw mut low, &raw mut high) };
        let (state, chord, ring_state, ring_slots) = STATE.with(|cell| {
            let s = cell.borrow();
            let s = s.as_ref().unwrap();
            (
                ptr::from_ref(cell) as usize,
                s.tracker.chord().buffer_span().0,
                s.on_event.ring.state_span(),
                s.on_event.ring.slots_span(),
            )
        });
        let teb = pin::teb();
        let pinned: Vec<(&str, usize)> = vec![
            ("state cell", state),
            ("chord buffer", chord),
            ("stack top", high - 8),
            ("stack, 32 KB down", high - 32 * 1024),
            ("ring counters", ring_state.0),
            ("ring first slot", ring_slots.0),
            ("ring last slot", ring_slots.0 + ring_slots.1 - 1),
            ("TEB first page", teb),
            ("TEB last page", teb + 0x1800),
        ];
        let control_pages: Vec<usize> = (0..128)
            .map(|i| control.as_ptr() as usize + i * 4096)
            .collect();
        let (lost, control_left) = thread::spawn(move || {
            super::super::trim_private_pages(|| true);
            let lost: Vec<&str> = pinned
                .iter()
                .filter(|&&(_, addr)| !resident(addr))
                .map(|&(what, _)| what)
                .collect();
            let left = control_pages.iter().filter(|&&p| resident(p)).count();
            (lost, left)
        })
        .join()
        .unwrap();
        assert!(lost.is_empty(), "trimmed away: {lost:?}");
        assert!(
            control_left < 64,
            "the control pages stayed resident ({control_left} of 128 left)"
        );
    }

    /// R7.1 probe, run by hand: `cargo test -p oxi-platform --lib hook::tests::trim_probe -- --ignored
    /// --nocapture`. Feeds the callback's own code a whole chord (no key is pressed, no hook is
    /// installed) with the process trimmed before it and without, and prints the time of the
    /// chord's last key-down, the one that ends in `ChordDown`.
    #[test]
    #[ignore = "timing probe for the idle trim: it prints, it asserts no speed"]
    fn trim_probe() {
        const WM_DOWN: usize = 0x0100;
        const WM_UP: usize = 0x0101;
        let mut events = install_test_state();
        pin_hot_pages();
        let key = |vk: u32, wparam: usize| {
            let event = KBDLLHOOKSTRUCT {
                vkCode: vk,
                scanCode: 0,
                flags: 0,
                time: 0,
                dwExtraInfo: 0,
            };
            let at = Instant::now();
            on_key(&event, wparam);
            at.elapsed()
        };
        let chord_keys = [0xA2, 0xA4, 0xA0, 0x87]; // LCtrl, LAlt, LShift, F24
        let mut round = |trim: Option<fn()>| {
            if let Some(trim) = trim {
                trim();
                thread::sleep(Duration::from_millis(50));
            }
            let total: Duration = chord_keys.iter().map(|&vk| key(vk, WM_DOWN)).sum();
            assert_eq!(
                events.pop(),
                Some(Event::ChordDown),
                "the probe misses the path"
            );
            for &vk in chord_keys.iter().rev() {
                key(vk, WM_UP);
            }
            while events.pop().is_some() {}
            total
        };
        for _ in 0..5 {
            round(None);
        }
        let (mut warm, mut trimmed, mut private) = (Vec::new(), Vec::new(), Vec::new());
        for _ in 0..40 {
            warm.push(round(None));
            trimmed.push(round(Some(super::super::trim_working_set)));
            private.push(round(Some(|| super::super::trim_private_pages(|| true))));
        }
        let stat = |v: &mut Vec<Duration>| {
            v.sort();
            format!(
                "min {:?} median {:?} max {:?}",
                v[0],
                v[v.len() / 2],
                v[v.len() - 1]
            )
        };
        eprintln!("chord, 4 key-downs, warm   : {}", stat(&mut warm));
        eprintln!("chord, 4 key-downs, full trim   : {}", stat(&mut trimmed));
        eprintln!("chord, 4 key-downs, private trim: {}", stat(&mut private));
    }

    // Live: needs OXI_HOOK_TEST=1 and `--test-threads=1`; injects F13 chords and a swallowed Esc.
    #[test]
    fn start_blocker_sent_inside_the_callback_reenters_it_safely() {
        if std::env::var_os("OXI_HOOK_TEST").is_none_or(|v| v != "1") {
            eprintln!("skipped: set OXI_HOOK_TEST=1");
            return;
        }
        let chord = Chord::parse(&["Ctrl".into(), "Shift".into(), "F13".into()]).unwrap();
        let phase = PhaseCell::default();
        let (tx, events) = mpsc::channel();
        let (captured, _) = mpsc::channel();
        let handle = Hook::spawn(chord, phase.clone(), tx, captured).unwrap();
        handle.set_esc_cancels(true); // off is the default, and then Esc is no event
        handle.poll(); // commands run in order: the answer says the setting is in
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(2)),
            Ok(Event::ChordPolled { .. })
        ));
        phase.store(Phase::Recording);
        FORCE_START_BLOCKER.store(true, Ordering::Relaxed);
        OURS_SEEN.store(0, Ordering::Relaxed);
        keys::send_keys_untagged(&[
            (Key::LCtrl, true),
            (Key::LShift, true),
            (Key::F13, true),
            (Key::F13, false),
            (Key::LShift, false),
            (Key::LCtrl, false),
            (Key::Esc, true),
            (Key::Esc, false),
        ])
        .unwrap();
        let wait = Duration::from_secs(2);
        assert_eq!(events.recv_timeout(wait), Ok(Event::ChordDown));
        assert_eq!(events.recv_timeout(wait), Ok(Event::ChordUp));
        // Esc comes after the three key-ups, so their nested blocker events are all done.
        assert_eq!(events.recv_timeout(wait), Ok(Event::Esc));
        FORCE_START_BLOCKER.store(false, Ordering::Relaxed);
        // Three key-ups, each a 0xE8 down and up seen by the same (re-entered) callback.
        assert!(OURS_SEEN.load(Ordering::Relaxed) >= 6, "blocker not seen");
        assert_eq!(keys::key_id(0xE8, false), KeyId::Other(0xE8));
        drop(handle);
    }
}
