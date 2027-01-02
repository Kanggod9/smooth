//! Notification-area icons. Programs send them to whatever window is called `Shell_TrayWnd`;
//! this one stands in front of Explorer's, keeps a copy, and passes every message on.
use crate::image::{self, Pixels};
use crate::util::{hwnd, id};
use crate::Post;
use smooth_core::config::tray_key;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::atomic::{AtomicIsize, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Instant;
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
use windows::Win32::UI::Controls::{WM_MOUSEHOVER, WM_MOUSELEAVE};
use windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Icon {
    pub hwnd: isize,
    pub uid: u32,
    guid: u128,
    /// Window handles, list positions and tooltips can all change during a session.
    pub pin_key: String,
    pub tip: String,
    pub image: Option<std::sync::Arc<Pixels>>,
    pub hidden: bool,
    callback: u32,
    version: u32,
}

/// The target of a click. Two windows can use the same number, tooltip or pin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct IconId {
    hwnd: isize,
    uid: u32,
    guid: u128,
}

impl Icon {
    pub fn id(&self) -> IconId {
        IconId { hwnd: self.hwnd, uid: self.uid, guid: self.guid }
    }

    pub fn available(&self) -> bool {
        !self.hidden && !self.of_windows() && self.image.is_some()
    }

    /// Volume, network, battery, notifications and microphone, which Windows itself puts there.
    pub fn of_windows(&self) -> bool {
        // Windows shell notification-area icons share `-23E3-4229-82C1-E41CB67D5B9C`.
        const TAIL: u128 = 0x9C5B_7DB6_1CE4_C182_4229_23E3;
        self.guid >> 32 == TAIL && matches!(self.guid as u32, 0x7820_AE73..=0x7820_AE76 | 0x7820_AE82)
    }

    fn matches(&self, guid: u128, hwnd: isize, uid: u32) -> bool {
        if guid != 0 {
            self.guid == guid
        } else {
            self.guid == 0 && self.hwnd == hwnd && self.uid == uid
        }
    }
}

fn pin_key(r: &Request, by_guid: bool) -> String {
    if by_guid {
        return format!("guid:{:032x}", r.guid);
    }
    let h = hwnd(r.hwnd);
    if let Some(path) = crate::util::process_path(crate::wins::pid(h)) {
        return tray_key(&format!("app:{}", crate::util::file_stem(&path).to_lowercase()), r.uid);
    }
    // A higher-integrity process may not allow a query for its executable.
    let mut name = [0u16; 256];
    let len = unsafe { GetClassNameW(h, &mut name) };
    tray_key(&format!("class:{}", String::from_utf16_lossy(&name[..len as usize])), r.uid)
}

/// If another live icon already uses `base`, pick the lowest free slot (`<base>#2`, `<base>#3`, …)
/// so multiple icons from the same program can be pinned, hidden and ordered separately.
fn unique_pin_key(list: &[Icon], base: String) -> String {
    if !list.iter().any(|i| i.pin_key == base) {
        return base;
    }
    (2u32..).map(|n| format!("{base}#{n}")).find(|k| !list.iter().any(|i| i.pin_key == *k)).unwrap()
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Icons(Vec<Icon>),
    /// The small pictures programs put on their taskbar buttons, most often a number.
    Badges(Badges),
    /// How far they are with something, by window.
    Progress(HashMap<isize, Progress>),
    /// An old-style balloon: icon owner, title, text.
    Balloon {
        hwnd: isize,
        title: String,
        body: String,
        /// Unknown when it was there before us.
        icon: Option<Icon>,
    },
}

/// By window.
pub type Badges = HashMap<isize, Arc<Pixels>>;

/// How far a program is, such as with copying files, as it tells its taskbar button.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Progress {
    pub percent: u8,
    pub pace: Pace,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Pace {
    Going,
    Paused,
    Failed,
}

/// One request to add, change or remove an icon, as it travels between processes.
#[derive(Clone, Debug, PartialEq)]
struct Request {
    what: u32,
    hwnd: isize,
    uid: u32,
    flags: u32,
    callback: u32,
    hicon: isize,
    tip: String,
    state: u32,
    mask: u32,
    info: String,
    version: u32,
    title: String,
    guid: u128,
}
impl Request {
    /// The GUID, if it says that it names its icon by one.
    fn named(&self) -> u128 {
        if self.flags & NIF_GUID.0 != 0 {
            self.guid
        } else {
            0
        }
    }
    fn has_balloon(&self) -> bool {
        // Some programs probe the tray with text but no icon. A number alone
        // only means something together with the window that owns it.
        self.what <= MODIFY && self.flags & NIF_INFO.0 != 0 && !self.info.is_empty() && (self.hwnd != 0 || self.named() != 0)
    }
}
fn parse(b: &[u8]) -> Option<Request> {
    let u = |at: usize| b.get(at..at + 4).map(|x| u32::from_le_bytes(x.try_into().unwrap()));
    if u(0)? != 0x3475_3423 {
        return None;
    }
    const N: usize = 8;
    let flags = u(N + 12)?;
    // Most changes carry no text. Only decode the fields supplied, up to their first NUL.
    let s = |flag, at: usize, n: usize| {
        if flags & flag == 0 {
            return String::new();
        }
        let bytes = b.get(at..at + n * 2).unwrap_or_default();
        let words = bytes.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).take_while(|&c| c != 0);
        char::decode_utf16(words).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)).collect()
    };
    Some(Request {
        what: u(4)?,
        // Handles travel as 32 bits and are sign-extended.
        hwnd: u(N + 4)? as i32 as isize,
        uid: u(N + 8)?,
        flags,
        callback: u(N + 16)?,
        hicon: u(N + 20)? as i32 as isize,
        tip: s(NIF_TIP.0, N + 24, 128),
        state: u(N + 280).unwrap_or(0),
        mask: u(N + 284).unwrap_or(0),
        info: s(NIF_INFO.0, N + 288, 256),
        version: u(N + 800).unwrap_or(0),
        title: s(NIF_INFO.0, N + 804, 64),
        guid: b.get(N + 936..N + 952).map_or(0, |x| u128::from_le_bytes(x.try_into().unwrap())),
    })
}

/// An icon and its place on screen.
struct Located {
    id: IconId,
    place: RECT,
}
impl Located {
    fn new(i: &Icon, place: RECT) -> Self {
        Self { id: i.id(), place }
    }
}
/// The one under the pointer, and the one clicked last: its menu stays after the pointer has gone.
static HOVERED: Mutex<Option<Located>> = Mutex::new(None);
static CLICKED: Mutex<Option<Located>> = Mutex::new(None);

/// A program asks where its icon is (`Shell_NotifyIconGetRect`), often to put a menu there. It asks
/// twice, for the corner and for the size. Explorer would name a place on its hidden taskbar.
/// Questions about icons that nobody touches still go to Explorer.
fn whereabouts(b: &[u8], icon: &Located) -> Option<isize> {
    let u = |at: usize| b.get(at..at + 4).map(|x| u32::from_le_bytes(x.try_into().unwrap()));
    if u(0)? != 0x3475_3423 {
        return None;
    }
    let guid = u128::from_le_bytes(b.get(24..40)?.try_into().unwrap());
    let same = if guid != 0 { guid == icon.id.guid } else { (u(16)? as i32 as isize, u(20)?) == (icon.id.hwnd, icon.id.uid) };
    let (x, y) = match u(4)? {
        1 => (icon.place.left, icon.place.top),
        2 => (icon.place.right - icon.place.left, icon.place.bottom - icon.place.top),
        _ => return None,
    };
    same.then_some(((y as i16 as i32) << 16 | x as u16 as i32) as isize)
}

const ADD: u32 = 0;
const MODIFY: u32 = 1;
const DELETE: u32 = 2;
const SETVERSION: u32 = 4;

fn position(list: &[Icon], r: &Request) -> Option<usize> {
    let guid = r.named();
    // A program may have an icon named by GUID and one by number, with the same number in both. Only when a change fits none
    // of them is it for the one whose GUID was left out this time.
    let same = |i: &Icon| guid == 0 && r.what != ADD && (i.hwnd, i.uid) == (r.hwnd, r.uid);
    list.iter().position(|i| i.matches(guid, r.hwnd, r.uid)).or_else(|| list.iter().position(same))
}

impl Icon {
    fn new(r: &Request) -> Self {
        let guid = r.named();
        Self { hwnd: r.hwnd, uid: r.uid, guid, pin_key: pin_key(r, guid != 0), ..Default::default() }
    }

    /// Only the fields named in this request are new. Copy the picture before its sender gets the handle back.
    fn change(&mut self, r: &Request, image: impl Fn(isize) -> Option<Pixels>) -> bool {
        let mut changed = false;
        // An icon named by GUID may leave its window out of later requests.
        if r.hwnd != 0 && (self.hwnd, self.uid) != (r.hwnd, r.uid) {
            (self.hwnd, self.uid) = (r.hwnd, r.uid);
            changed = true;
        }
        if r.flags & NIF_MESSAGE.0 != 0 {
            changed |= std::mem::replace(&mut self.callback, r.callback) != r.callback;
        }
        if r.flags & NIF_TIP.0 != 0 && self.tip != r.tip {
            self.tip.clone_from(&r.tip);
            changed = true;
        }
        if r.flags & NIF_ICON.0 != 0 {
            // No picture is one half of blinking. Keep the place, even through repeated blank frames.
            if r.hicon == 0 {
                if let Some(p) = self.image.as_mut().filter(|p| p.bgra.iter().any(|b| *b != 0)) {
                    Arc::make_mut(p).bgra.fill(0);
                    changed = true;
                }
            } else if let Some(p) = image(r.hicon).filter(|p| self.image.as_deref() != Some(p)) {
                self.image = Some(p.into());
                changed = true;
            }
        }
        if r.flags & NIF_STATE.0 != 0 && r.mask & NIS_HIDDEN.0 != 0 {
            let hidden = r.state & NIS_HIDDEN.0 != 0;
            changed |= std::mem::replace(&mut self.hidden, hidden) != hidden;
        }
        changed
    }
}

/// Both a fresh ADD and a completed split registration must claim a distinct pin.
/// Reclaim a dead owner's slot if its replacement beat the next sweep.
fn insert_icon(list: &mut Vec<Icon>, mut icon: Icon, alive: impl Fn(isize) -> bool) {
    if list.iter().any(|i| i.pin_key == icon.pin_key) {
        list.retain(|i| i.hwnd == icon.hwnd || alive(i.hwnd));
        icon.pin_key = unique_pin_key(list, icon.pin_key);
    }
    list.push(icon);
}

/// Apply a request. Returns whether the list changed, or `None` if there was no such icon.
fn apply(list: &mut Vec<Icon>, r: &Request, image: impl Fn(isize) -> Option<Pixels>, alive: impl Fn(isize) -> bool, removed: impl FnOnce(Icon)) -> Option<bool> {
    let at = position(list, r);
    match r.what {
        DELETE => at.map(|i| {
            removed(list.remove(i));
            true
        }),
        SETVERSION => at.map(|i| {
            // Clicks are sent from a copy of the list, which has to learn it too.
            std::mem::replace(&mut list[i].version, r.version) != r.version
        }),
        ADD if at.is_none() => {
            let mut icon = Icon::new(r);
            icon.change(r, image);
            insert_icon(list, icon, alive);
            Some(true)
        }
        ADD | MODIFY => at.map(|i| list[i].change(r, image)),
        _ => Some(false),
    }
}

fn remember_icon(retired: &mut Vec<Icon>, icon: &Icon) {
    if icon.image.is_none() {
        return;
    }
    retired.retain(|i| i.id() != icon.id());
    if retired.len() >= 64 {
        retired.remove(0);
    }
    retired.push(icon.clone());
}

/// Some programs remove their icon and add it again without a picture for a moment (WeCom does).
/// Keep what the same icon showed last time instead of making it vanish.
fn reuse_icon(retired: &[Icon], icon: &mut Icon) -> bool {
    let Some(old) = retired.iter().rev().find(|i| i.id() == icon.id() && i.pin_key == icon.pin_key) else { return false };
    let mut changed = false;
    if icon.image.is_none() && old.image.is_some() {
        icon.image = old.image.clone();
        changed = true;
    }
    if icon.tip.is_empty() && !old.tip.is_empty() {
        icon.tip = old.tip.clone();
        changed = true;
    }
    if icon.callback == 0 && old.callback != 0 {
        icon.callback = old.callback;
        changed = true;
    }
    if icon.version == 0 && old.version != 0 {
        icon.version = old.version;
        changed = true;
    }
    changed
}

/// An icon that Explorer already knew about. Its picture, callback and version
/// can arrive separately. Keep them off the panel until it can be drawn and clicked.
struct Pending {
    icon: Icon,
    requested_add: bool,
}

#[derive(Debug, PartialEq)]
enum Update {
    Forward,
    Missing,
    Unchanged,
    Changed,
}

#[derive(Default)]
struct Missed {
    bar: isize,
    pending: Vec<Pending>,
}
impl Missed {
    // Explorer can change between two messages, before the next timer tick.
    fn on_bar(&mut self, bar: isize) {
        if self.bar != bar {
            self.bar = bar;
            self.pending.clear();
        }
    }

    /// Apply the request to the live list or keep it with an incomplete registration.
    /// Return how to answer the sender and, if needed, an owner to ask again.
    fn receive(&mut self, icons: &mut Vec<Icon>, r: &Request, bar: isize, accepted: Option<bool>, image: impl Fn(isize) -> Option<Pixels>, removed: impl FnOnce(Icon)) -> (Update, Option<isize>) {
        self.on_bar(bar);
        let staged = self.pending.iter().position(|p| p.icon.matches(r.named(), r.hwnd, r.uid));
        // A timeout says nothing about whether Explorer still has the icon.
        if matches!(r.what, ADD | DELETE) || r.what == MODIFY && accepted == Some(false) {
            if let Some(at) = staged {
                self.pending.swap_remove(at);
            }
        }
        // A numbered change with an exact match here must never fall back to
        // a live GUID icon with the same window and number.
        if staged.is_none() || r.what == ADD {
            if let Some(changed) = apply(icons, r, &image, crate::wins::exists, removed) {
                return (if changed { Update::Changed } else { Update::Unchanged }, None);
            }
        }
        if !matches!(r.what, MODIFY | SETVERSION) || accepted != Some(true) {
            return (Update::Forward, None);
        }
        // Preserve Explorer's success so the sender can finish a series of changes.
        let at = match staged {
            Some(i) => i,
            None if r.hwnd == 0 => return (Update::Forward, None),
            None => {
                self.pending.push(Pending { icon: Icon::new(r), requested_add: false });
                self.pending.len() - 1
            }
        };
        let pending = &mut self.pending[at];
        let icon = &mut pending.icon;
        if r.what == SETVERSION {
            icon.version = r.version;
        } else {
            let changed = icon.change(r, image);
            // Some programs (including Windows Security) first try MODIFY and
            // only send ADD if the icon is missing. Give split updates a chance
            // to finish. Ask once when the same picture and tip come back
            // without a callback, keeping the partial icon in either case.
            let fields = NIF_ICON.0 | NIF_TIP.0;
            let repeated = !changed && r.flags & fields == fields && r.hicon != 0 && icon.image.is_some();
            if repeated && icon.callback == 0 && !icon.hidden && !pending.requested_add {
                pending.requested_add = true;
                return (Update::Missing, None);
            }
        }
        if icon.callback == 0 || icon.image.is_none() {
            return (Update::Unchanged, staged.is_none().then_some(icon.hwnd));
        }
        // A MODIFY carries no callback version. Ask even for an initially
        // hidden icon, as the owner may later show it with a state change alone.
        let ask = (icon.version == 0).then_some(icon.hwnd);
        insert_icon(icons, self.pending.swap_remove(at).icon, crate::wins::exists);
        (Update::Changed, ask)
    }
}

/// On TaskbarCreated some programs (e.g. Proton VPN) delete their icon before adding it
/// again. The delete can come to us and the add go to Explorer's new window.
#[derive(Default)]
struct Restart {
    bar: isize,
    wait: u8,
    removed: Vec<Removed>,
}
struct Removed {
    guid: u128,
    hwnd: isize,
    uid: u32,
    pid: u32,
}
impl Restart {
    fn remember(&mut self, i: &Icon, owner: impl Fn(isize) -> u32) {
        // A delete can precede the first tick of a restart. Ignore ordinary deletes
        // while the taskbar from the last tick is still alive.
        if !i.available() || (self.wait == 0 && owner(self.bar) != 0) {
            return;
        }
        let pid = owner(i.hwnd);
        if pid != 0 && pid != std::process::id() && !self.removed.iter().any(|r| r.pid == pid && i.matches(r.guid, r.hwnd, r.uid)) {
            self.removed.push(Removed { guid: i.guid, hwnd: i.hwnd, uid: i.uid, pid });
        }
    }

    /// Once the new taskbar has settled, ask only owners whose icons never came back.
    fn tick(&mut self, bar: isize, in_front: bool, icons: &[Icon], pid: impl Fn(isize) -> u32) -> Vec<isize> {
        if bar != self.bar {
            self.bar = bar;
            self.wait = 2;
            return vec![];
        }
        // A slow restart can outlive the settling delay. Keep the request until
        // the reply would actually reach us, as long as the owner still exists.
        if bar == 0 || !in_front {
            self.removed.retain(|r| pid(r.hwnd) == r.pid);
            return vec![];
        }
        if self.wait == 0 {
            self.removed.clear();
            return vec![];
        }
        self.wait -= 1;
        if self.wait > 0 {
            return vec![];
        }
        let mut ask = vec![];
        for r in self.removed.drain(..) {
            if icons.iter().any(|i| i.matches(r.guid, r.hwnd, r.uid)) {
                continue;
            }
            if !ask.contains(&r.hwnd) && pid(r.hwnd) == r.pid {
                ask.push(r.hwnd);
            }
        }
        ask
    }
}

/// Explorer can have a different icon in each window. Message-only windows
/// cannot hear the broadcast even if another window of their app does.
#[derive(Clone, Copy)]
struct Owner {
    window: isize,
    pid: u32,
    independent: bool,
}
impl Owner {
    fn new(window: isize, pid: u32, explorer: u32, message_only: bool) -> Self {
        Self { window, pid, independent: message_only || pid == explorer }
    }
}

/// How often each window was asked for its icon. Most programs never had one, so there has to be an end to it. What is new
/// since is asked like any other.
#[derive(Default)]
struct Asked {
    counts: HashMap<(isize, u32), u8>,
    last_round: Option<Instant>,
    /// How many of the scheduled checks in `CALLS` have run.
    calls: usize,
}
const TRIES: u8 = 8;
impl Asked {
    /// Let posted requests reach their owners before a panel opening asks them again.
    /// Reopening the panel does not extend the wait or spend a scheduled retry.
    fn panel_wait(&self, now: Instant) -> u32 {
        let Some(last) = self.last_round else { return 0 };
        100u128.saturating_sub(now.saturating_duration_since(last).as_millis()) as u32
    }

    /// May this one be asked once more?
    fn again(&mut self, w: isize, pid: u32) -> bool {
        if pid == 0 || pid == std::process::id() {
            return false;
        }
        // Leave one request for each startup timer. Reopening the panel several
        // times must not exhaust the retries before a slow owner is ready.
        let reserved = CALLS.len().saturating_sub(self.calls);
        let n = self.counts.entry((w, pid)).or_default();
        let more = usize::from(*n) + reserved < usize::from(TRIES);
        *n += more as u8;
        more
    }
    /// `windows` are all there are; the others are forgotten.
    fn missing(&mut self, windows: Vec<Owner>, icons: &[Icon], pending: &[Pending], pid: impl Fn(isize) -> u32) -> Vec<isize> {
        let mut there: HashSet<_> = windows.iter().map(|w| (w.window, w.pid)).collect();
        self.counts.retain(|key, _| there.contains(key));
        // Leave a working program alone: it might remove and add its icon again. A message-only window
        // can have an independent icon. A registration without a picture still needs another chance.
        let known: HashSet<_> = icons.iter().filter(|i| i.image.is_some() || i.hidden).map(|i| i.hwnd).collect();
        // An accepted fragment is direct evidence of a missing icon, even
        // when a sibling (or this same window) has already supplied another.
        let incomplete: HashSet<_> = icons.iter().filter(|i| i.image.is_none()).chain(pending.iter().map(|p| &p.icon)).filter(|i| !i.hidden).map(|i| i.hwnd).collect();
        let programs: HashSet<_> = known.iter().copied().map(pid).collect();
        self.last_round = Some(Instant::now());
        windows
            .into_iter()
            .filter(|w| there.remove(&(w.window, w.pid)))
            .filter(|w| incomplete.contains(&w.window) || !known.contains(&w.window) && (w.independent || !programs.contains(&w.pid)))
            .filter(|w| self.again(w.window, w.pid))
            .map(|w| w.window)
            .collect()
    }
}

/// Keep the badge of a window, or take it away. Says whether anything changed.
fn put_badge(all: &mut Badges, window: isize, image: Option<Pixels>) -> bool {
    match image {
        Some(p) if all.get(&window).is_some_and(|old| **old == p) => false,
        Some(p) => {
            all.insert(window, p.into());
            true
        }
        None => all.remove(&window).is_some(),
    }
}

/// Keep what a window says about its progress. Says whether anything changed that can be seen.
fn put_progress(all: &mut HashMap<isize, Progress>, window: isize, m: u32, l: isize) -> bool {
    let was = all.get(&window).copied();
    let now = match (m, TBPFLAG(l as i32)) {
        // A number alone starts it, too.
        (DONE, _) => Some(Progress { percent: (l.clamp(0, WHOLE) * 100 / WHOLE) as u8, pace: was.map_or(Pace::Going, |p| p.pace) }),
        (_, TBPF_NORMAL) => Some(Progress { percent: was.map_or(0, |p| p.percent), pace: Pace::Going }),
        (_, TBPF_PAUSED) => Some(Progress { percent: was.map_or(100, |p| p.percent), pace: Pace::Paused }),
        (_, TBPF_ERROR) => Some(Progress { percent: was.map_or(100, |p| p.percent), pace: Pace::Failed }),
        // Finished, or at work without knowing for how long.
        _ => None,
    };
    match now {
        Some(p) => all.insert(window, p),
        None => all.remove(&window),
    };
    was != now
}

struct Host {
    icons: Vec<Icon>,
    missed: Missed,
    badges: Badges,
    progress: HashMap<isize, Progress>,
    post: Post<Event>,
    restart: Restart,
    asked: Asked,
    behind: bool,
    /// The last picture of icons that were removed, in case they come back without one.
    retired: Vec<Icon>,
}
thread_local!(static HOST: RefCell<Option<Host>> = const { RefCell::new(None) });

fn explorer() -> Option<HWND> {
    crate::taskbar::explorer_bars().into_iter().next()
}
/// Explorer sends this to whichever window is called `Shell_TrayWnd` while it starts its taskbar.
/// Forwarded with `SendMessage`, Explorer runs the startup inside our synchronous send and
/// aborts; posted, Explorer handles it in its own loop, as it expects.
const START_TASKBAR: u32 = 0x574;
fn forward(m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let Some(h) = explorer() else { return LRESULT(0) };
    if m == START_TASKBAR {
        let _ = unsafe { PostMessageW(Some(h), m, w, l) };
        return LRESULT(0);
    }
    pass(h, m, w, l).unwrap_or_default()
}
fn pass(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> Option<LRESULT> {
    let mut out = 0usize;
    let sent = unsafe { SendMessageTimeoutW(h, m, w, l, SMTO_ABORTIFHUNG | SMTO_NOTIMEOUTIFNOTHUNG, 1500, Some(&mut out)) };
    (sent.0 != 0).then_some(LRESULT(out as isize))
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AppBarDataV2 {
    size: u32,
    hwnd: u32,
    callback: u32,
    edge: u32,
    rect: RECT,
    param: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AppBarMsg {
    data: AppBarDataV2,
    message: u32,
    _pad0: u32,
    shared: i64,
    source_pid: u32,
    _pad1: u32,
}

type FarProc = unsafe extern "system" fn() -> isize;
type ShAllocSharedFn = unsafe extern "system" fn(*const c_void, u32, u32) -> *mut c_void;
type ShLockSharedFn = unsafe extern "system" fn(*mut c_void, u32) -> *mut c_void;
type ShUnlockSharedFn = unsafe extern "system" fn(*mut c_void) -> BOOL;
type ShFreeSharedFn = unsafe extern "system" fn(*mut c_void, u32) -> BOOL;

struct ShShared {
    alloc: ShAllocSharedFn,
    lock: ShLockSharedFn,
    unlock: ShUnlockSharedFn,
    free: ShFreeSharedFn,
}

fn sh_shared() -> Option<&'static ShShared> {
    static API: OnceLock<Option<ShShared>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let m = LoadLibraryExW(w!("shlwapi.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        let alloc = std::mem::transmute::<FarProc, ShAllocSharedFn>(GetProcAddress(m, s!("SHAllocShared"))?);
        let lock = std::mem::transmute::<FarProc, ShLockSharedFn>(GetProcAddress(m, s!("SHLockShared"))?);
        let unlock = std::mem::transmute::<FarProc, ShUnlockSharedFn>(GetProcAddress(m, s!("SHUnlockShared"))?);
        let free = std::mem::transmute::<FarProc, ShFreeSharedFn>(GetProcAddress(m, s!("SHFreeShared"))?);
        Some(ShShared { alloc, lock, unlock, free })
    })
    .as_ref()
}

fn appbar_needs_remarshal(cb_data: u32, msg: &AppBarMsg) -> bool {
    cb_data as usize == size_of::<AppBarMsg>() && msg.data.size as usize == size_of::<AppBarDataV2>() && msg.shared != 0 && msg.source_pid != 0
}

/// Explorer's taskbar is set to hide itself while ours is there, but it never comes back at the edge. Told that it waits
/// there, Windows Terminal leaves a gap for it when maximised, and so does Chromium, which asks for the state as well.
unsafe fn answer_appbar(w: WPARAM, c: &COPYDATASTRUCT) -> LRESULT {
    let answer = unsafe { forward_appbar(w, c) };
    if answer.0 == 0 || c.lpData.is_null() || c.cbData as usize != size_of::<AppBarMsg>() || !crate::taskbar::hidden() {
        return answer;
    }
    told(&unsafe { std::ptr::read_unaligned(c.lpData as *const AppBarMsg) }, answer, crate::taskbar::explorer_bars)
}
/// The answer of Explorer without its hidden taskbar. Bars of other programs that hide are a different matter.
fn told(msg: &AppBarMsg, answer: LRESULT, bars: impl Fn() -> Vec<HWND>) -> LRESULT {
    match msg.message {
        ABM_GETAUTOHIDEBAR | ABM_GETAUTOHIDEBAREX if names(answer, &bars()) => LRESULT(0),
        ABM_GETSTATE if msg.data.param != crate::taskbar::OURSELVES as i64 => LRESULT(answer.0 & !(ABS_AUTOHIDE as isize)),
        _ => answer,
    }
}
/// Is a window among these? Only the lower half of a handle counts, and an answer may bring no more along.
fn names(answer: LRESULT, bars: &[HWND]) -> bool {
    bars.iter().any(|b| id(*b) as u32 == answer.0 as u32)
}

/// `SHAppBarMessage` allocates its shared `APPBARDATA` block for whichever process owns the
/// topmost `Shell_TrayWnd` (us). Re-allocate it for Explorer's process before forwarding so
/// in-process, elevated, and third-party AppBar calls (`ABM_QUERYPOS`, `ABM_SETPOS`, etc.) all
/// succeed and receive Explorer's updated rectangle back.
unsafe fn forward_appbar(w: WPARAM, c: &COPYDATASTRUCT) -> LRESULT {
    let raw = || forward(WM_COPYDATA, w, LPARAM(c as *const _ as isize));
    if c.lpData.is_null() || c.cbData as usize != size_of::<AppBarMsg>() {
        return raw();
    }
    let mut msg = unsafe { std::ptr::read_unaligned(c.lpData as *const AppBarMsg) };
    if !appbar_needs_remarshal(c.cbData, &msg) {
        return raw();
    }
    let (Some(eh), Some(sh)) = (explorer(), sh_shared()) else {
        return raw();
    };
    let mut explorer_pid = 0u32;
    unsafe { GetWindowThreadProcessId(eh, Some(&mut explorer_pid)) };
    if explorer_pid == 0 {
        return raw();
    }
    let old = unsafe { (sh.lock)(msg.shared as *mut c_void, msg.source_pid) };
    if old.is_null() {
        return raw();
    }
    let new_h = unsafe { (sh.alloc)(old, size_of::<AppBarDataV2>() as u32, explorer_pid) };
    if new_h.is_null() {
        unsafe {
            let _ = (sh.unlock)(old);
        }
        return raw();
    }
    msg.shared = new_h as isize as i64;
    msg.source_pid = explorer_pid;
    let fwd = COPYDATASTRUCT { dwData: c.dwData, cbData: size_of::<AppBarMsg>() as u32, lpData: &mut msg as *mut _ as *mut c_void };
    let mut out = 0usize;
    let sent = unsafe { SendMessageTimeoutW(eh, WM_COPYDATA, w, LPARAM(&fwd as *const _ as isize), SMTO_ABORTIFHUNG | SMTO_NOTIMEOUTIFNOTHUNG, 1500, Some(&mut out)) };
    if sent.0 != 0 {
        let back = unsafe { (sh.lock)(new_h, explorer_pid) };
        if !back.is_null() {
            unsafe {
                std::ptr::copy_nonoverlapping(back as *const u8, old as *mut u8, size_of::<AppBarDataV2>());
                let _ = (sh.unlock)(back);
            }
        }
    }
    unsafe {
        let _ = (sh.free)(new_h, explorer_pid);
        let _ = (sh.unlock)(old);
    }
    LRESULT(out as isize)
}

/// Programs look on the first taskbar for the window that keeps the list of tasks. Without it `ITaskbarList` refuses to
/// work at all, which some programs do not survive.
const TASKS: PCWSTR = w!("TaskbandHWND");
/// Where the one of Explorer is noted on its taskbar while ours takes its place.
const REAL: PCWSTR = w!("Smooth.Tasks");
/// The class of ours, and the window itself.
const OURS: &str = "SmoothTasks";
static LIST: AtomicIsize = AtomicIsize::new(0);
/// `ITaskbarList3::SetOverlayIcon`: a window and its icon. Like the icons themselves, not documented.
const OVERLAY: u32 = WM_USER + 79;
/// How far it is, out of `WHOLE`, and how it is going (`SetProgressValue`, `SetProgressState`).
const DONE: u32 = WM_USER + 64;
const PACE: u32 = WM_USER + 65;
const WHOLE: isize = 65534;

/// A list of tasks that is there and not ours, nor that of a copy before.
unsafe fn foreign(h: HANDLE) -> Option<HWND> {
    let h = HWND(h.0);
    (unsafe { IsWindow(Some(h)) }.as_bool() && crate::wins::class(h) != OURS).then_some(h)
}
unsafe fn noted(bar: HWND) -> Option<HWND> {
    unsafe { foreign(GetPropW(bar, REAL)) }
}
/// Explorer's own list of tasks. It has a new one whenever it starts again.
fn real_tasks() -> Option<HWND> {
    thread_local!(static KNOWN: Cell<isize> = const { Cell::new(0) });
    let known = hwnd(KNOWN.get());
    unsafe {
        if IsWindow(Some(known)).as_bool() {
            return Some(known);
        }
        let bar = explorer()?;
        let real = noted(bar).or_else(|| foreign(GetPropW(bar, TASKS)))?;
        KNOWN.set(id(real));
        Some(real)
    }
}
/// Explorer can lift its taskbar to where no other program may follow, and then it is the first one that programs find.
/// So it names our list of tasks as well. What it had is noted beside it, for whoever has to put it back.
unsafe fn stand_in(ours: isize) {
    unsafe {
        let Some(bar) = explorer().filter(|_| ours != 0) else { return };
        let now = GetPropW(bar, TASKS);
        if now.0 as isize == ours {
            return;
        }
        if let Some(real) = foreign(now) {
            let _ = SetPropW(bar, REAL, Some(HANDLE(real.0)));
        }
        if noted(bar).is_some() {
            let _ = SetPropW(bar, TASKS, Some(HANDLE(ours as _)));
        }
    }
}
/// Give Explorer its own list of tasks back. Safe to call at any time, from any process.
pub fn return_tasks() {
    unsafe {
        let Some(bar) = explorer() else { return };
        if let Some(real) = noted(bar).filter(|_| foreign(GetPropW(bar, TASKS)).is_none()) {
            let _ = SetPropW(bar, TASKS, Some(HANDLE(real.0)));
        }
        let _ = RemovePropW(bar, REAL);
    }
}

/// Stands in for Explorer's list of tasks: looks at the badges and passes everything on, so Explorer has them too.
unsafe extern "system" fn tasks_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if m < WM_USER {
        return unsafe { DefWindowProcW(h, m, w, l) };
    }
    if let DONE | PACE = m {
        let news = HOST.with_borrow_mut(|host| {
            let host = host.as_mut()?;
            put_progress(&mut host.progress, w.0 as isize, m, l.0).then(|| (host.post.clone(), host.progress.clone()))
        });
        if let Some((post, all)) = news {
            post(Event::Progress(all));
        }
    }
    if m == OVERLAY {
        // The icon belongs to the program and may be gone once it has its answer.
        let image = if l.0 != 0 && badges_wanted() { image::from_hicon(HICON(l.0 as _)) } else { None };
        badges(|all| put_badge(all, w.0 as isize, image));
    }
    real_tasks().and_then(|real| pass(real, m, w, l)).unwrap_or_default()
}
/// Change them, and tell if anything did.
fn badges(change: impl FnOnce(&mut Badges) -> bool) {
    let news = HOST.with_borrow_mut(|host| {
        let host = host.as_mut()?;
        change(&mut host.badges).then(|| (host.post.clone(), host.badges.clone()))
    });
    if let Some((post, all)) = news {
        post(Event::Badges(all));
    }
}
/// "Show badges on taskbar apps" in the settings of Windows.
pub(crate) fn badges_wanted() -> bool {
    use windows::Win32::System::Registry::HKEY_CURRENT_USER;
    crate::util::reg_u32(HKEY_CURRENT_USER, r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced", "TaskbarBadges") != Some(0)
}

const RAISE: usize = 1;
const CALL: usize = 2;
/// Not every program hears the first call, above all while Windows is still starting. Seconds between the ones after it.
const CALLS: [u32; 3] = [3, 12, 40];
/// Somebody looks at the icons, and one may be missing.
const LOOK: usize = 3;

fn next_call(h: HWND, done: usize) {
    unsafe {
        if let Some(seconds) = CALLS.get(done) {
            SetTimer(Some(h), CALL, seconds * 1000, None);
        } else {
            let _ = KillTimer(Some(h), CALL);
        }
    }
}

/// Include Explorer as well. Its Bluetooth icon can have a window of its own.
fn owners(include_top_level: bool) -> Vec<Owner> {
    let mut all = if include_top_level { crate::wins::all() } else { vec![] };
    let top = all.len();
    let mut last = None;
    let mut seen = HashSet::new();
    while let Ok(h) = unsafe { FindWindowExW(Some(HWND_MESSAGE), last, None, None) } {
        // The order can change while we walk through it.
        if !seen.insert(id(h)) || all.len() > 20_000 {
            break;
        }
        all.push(h);
        last = Some(h);
    }
    let shell = explorer().map_or(0, crate::wins::pid);
    all.into_iter().enumerate().map(|(i, h)| Owner::new(id(h), crate::wins::pid(h), shell, i >= top)).collect()
}
/// Ask programs to add their icon again. Posted, so one that hangs cannot hold us up.
fn call(owners: Vec<isize>) {
    if owners.is_empty() {
        return;
    }
    let created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    for w in owners {
        let _ = unsafe { PostMessageW(Some(hwnd(w)), created, WPARAM(0), LPARAM(0)) };
    }
}

unsafe extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        match m {
            WM_COPYDATA => {
                let Some(c) = (l.0 as *const COPYDATASTRUCT).as_ref() else { return LRESULT(0) };
                if c.dwData == 3 && !c.lpData.is_null() {
                    let bytes = std::slice::from_raw_parts(c.lpData as *const u8, c.cbData as usize);
                    let look = |i: &Mutex<Option<Located>>| i.lock().unwrap().as_ref().and_then(|i| whereabouts(bytes, i));
                    if let Some(at) = look(&HOVERED).or_else(|| look(&CLICKED)) {
                        return LRESULT(at);
                    }
                }
                if c.dwData != 1 || c.lpData.is_null() {
                    return if c.dwData == 0 { answer_appbar(w, c) } else { forward(m, w, l) };
                }
                let bar = explorer();
                let through = bar.and_then(|h| pass(h, m, w, l));
                let mut ok = through.unwrap_or_default();
                let bytes = std::slice::from_raw_parts(c.lpData as *const u8, c.cbData as usize);
                let Some(r) = parse(bytes) else { return ok };
                let mut events = vec![];
                let mut ask = vec![];
                let mut fallback = None;
                HOST.with_borrow_mut(|host| {
                    let Some(host) = host else { return };
                    let image = |i| image::from_hicon(HICON(i as _));
                    let (result, owner) = host.missed.receive(&mut host.icons, &r, bar.map_or(0, id), through.map(|v| v.0 != 0), image, |i| {
                        remember_icon(&mut host.retired, &i);
                        host.restart.remember(&i, window_pid);
                    });
                    ok = match result {
                        Update::Forward => ok,
                        Update::Missing => LRESULT(0),
                        Update::Unchanged | Update::Changed => LRESULT(1),
                    };
                    let mut changed = result == Update::Changed;
                    if r.what <= MODIFY && matches!(result, Update::Unchanged | Update::Changed) {
                        // Pin keys can acquire a suffix. Find the actual callback window and icon,
                        // never the first icon from the same application with a similar pin.
                        if let Some(icon) = host.icons.iter_mut().find(|i| i.matches(r.named(), r.hwnd, r.uid)) {
                            if r.what == ADD {
                                changed |= reuse_icon(&host.retired, icon);
                            }
                            if icon.image.is_none() && r.flags & NIF_ICON.0 != 0 && r.hicon == 0 {
                                fallback = Some(icon.id());
                            }
                        }
                    }
                    if changed {
                        events.push((host.post.clone(), Event::Icons(host.icons.clone())));
                    }
                    if let Some(h) = owner.filter(|&h| host.asked.again(h, window_pid(h))) {
                        ask.push(h);
                    }
                    if r.has_balloon() {
                        let icon = host.icons.iter().find(|i| i.matches(r.named(), r.hwnd, r.uid)).cloned();
                        // Without a window, it is the one that came with the icon.
                        let hwnd = if r.hwnd != 0 { r.hwnd } else { icon.as_ref().map_or(0, |i| i.hwnd) };
                        events.push((host.post.clone(), Event::Balloon { hwnd, title: r.title.clone(), body: r.info.clone(), icon }));
                    }
                });
                // Post the first snapshot before requesting a fallback image. The query
                // can re-enter the window procedure and publish a newer snapshot.
                for (p, e) in events {
                    p(e);
                }
                if let Some(target) = fallback {
                    if let Some(p) = crate::wins::icon(target.hwnd) {
                        let found = HOST.with_borrow_mut(|host| {
                            let host = host.as_mut()?;
                            let icon = host.icons.iter_mut().find(|i| i.id() == target && i.image.is_none())?;
                            icon.image = Some(p.into());
                            Some((host.post.clone(), host.icons.clone()))
                        });
                        if let Some((p, icons)) = found {
                            p(Event::Icons(icons));
                        }
                    }
                }
                call(ask);
                ok
            }
            WM_TIMER if w.0 == CALL || w.0 == LOOK => {
                if w.0 == LOOK {
                    let _ = KillTimer(Some(h), LOOK);
                    let wait = HOST.with_borrow(|host| host.as_ref().map_or(0, |host| host.asked.panel_wait(Instant::now())));
                    if wait > 0 && SetTimer(Some(h), LOOK, wait, None) != 0 {
                        return LRESULT(0);
                    }
                }
                // Do not spend a retry when Explorer would get the answer.
                if FindWindowW(w!("Shell_TrayWnd"), None).ok() != Some(h) {
                    let _ = KillTimer(Some(h), CALL);
                    HOST.with_borrow_mut(|host| host.iter_mut().for_each(|host| host.behind = true));
                    return LRESULT(0);
                }
                let windows = owners(true);
                let ask = HOST.with_borrow_mut(|host| {
                    let host = host.as_mut()?;
                    // Opening the panel checks for missing icons without advancing the startup timers.
                    if w.0 == CALL {
                        host.asked.calls += 1;
                        next_call(h, host.asked.calls);
                    }
                    Some(host.asked.missing(windows, &host.icons, &host.missed.pending, window_pid))
                });
                call(ask.unwrap_or_default());
                LRESULT(0)
            }
            WM_TIMER => {
                let bar = explorer().map_or(0, id);
                // A new Explorer has a new list.
                stand_in(LIST.load(Relaxed));
                badges(|all| {
                    let n = all.len();
                    all.retain(|w, _| crate::wins::exists(*w));
                    n != all.len()
                });
                HOST.with_borrow_mut(|host| host.iter_mut().for_each(|host| host.progress.retain(|w, _| crate::wins::exists(*w))));
                // Explorer raises its own window now and then; whoever is in front gets the icons.
                let mut first = FindWindowW(w!("Shell_TrayWnd"), None).ok();
                let behind = first != Some(h);
                if behind {
                    let _ = SetWindowPos(h, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                    first = FindWindowW(w!("Shell_TrayWnd"), None).ok();
                }
                let front = first == Some(h);
                let back = front && (behind || HOST.with_borrow(|host| host.as_ref().is_some_and(|host| host.behind)));
                let windows = back.then(|| owners(true));
                let mut ask = vec![];
                let dead = HOST.with_borrow_mut(|host| {
                    let host = host.as_mut()?;
                    let n = host.icons.len();
                    host.icons.retain(|i| IsWindow(Some(hwnd(i.hwnd))).as_bool());
                    let restart = bar != host.restart.bar;
                    if restart {
                        host.asked = Asked::default();
                    }
                    host.missed.on_bar(bar);
                    host.missed.pending.retain(|p| crate::wins::exists(p.icon.hwnd));
                    if front && (host.behind || restart && bar != 0) {
                        next_call(h, host.asked.calls);
                    }
                    ask = host.restart.tick(bar, front, &host.icons, window_pid);
                    if let Some(windows) = windows {
                        let more = host.asked.missing(windows, &host.icons, &host.missed.pending, window_pid);
                        // Refresh known callbacks once, after regaining precedence over Explorer.
                        ask = smooth_core::tray_refresh::after_raise(std::mem::take(&mut ask), more, host.icons.iter().map(|i| i.hwnd), std::process::id(), window_pid(bar), window_pid);
                    }
                    host.behind = !front;
                    (n != host.icons.len()).then(|| (host.post.clone(), host.icons.clone()))
                });
                if let Some((p, i)) = dead {
                    p(Event::Icons(i));
                }
                call(ask);
                if back {
                    // Until now Explorer has answered for its taskbar itself.
                    crate::taskbar::look_again();
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                let _ = DestroyWindow(h);
                LRESULT(0)
            }
            WM_DESTROY => {
                return_tasks();
                let _ = RemovePropW(h, TASKS);
                PostQuitMessage(0);
                LRESULT(0)
            }
            // Everything else that programs ask of the taskbar goes to the real one.
            _ if m >= WM_USER => forward(m, w, l),
            _ => DefWindowProcW(h, m, w, l),
        }
    }
}

/// Reserve the host before spawning its thread. A stop can arrive before the
/// window exists, and a new start can arrive while the old window is closing.
enum Session {
    Off,
    Starting,
    Running(isize),
    Stopping(Option<Post<Event>>),
}
static SESSION: Mutex<Session> = Mutex::new(Session::Off);
static STOPPED: Condvar = Condvar::new();

/// Also releases the reservation if the thread or window could not be created.
struct Reservation;
impl Drop for Reservation {
    fn drop(&mut self) {
        let mut session = SESSION.lock().unwrap();
        let restart = match std::mem::replace(&mut *session, Session::Off) {
            Session::Stopping(Some(post)) => {
                *session = Session::Starting;
                Some(post)
            }
            _ => None,
        };
        drop(session);
        STOPPED.notify_all();
        if let Some(post) = restart {
            launch(post);
        }
    }
}

/// Start collecting icons. Programs are asked to send theirs again.
pub fn start(post: Post<Event>) {
    let mut session = SESSION.lock().unwrap();
    match &mut *session {
        Session::Starting | Session::Running(_) => return,
        Session::Stopping(next) => {
            *next = Some(post);
            return;
        }
        Session::Off => *session = Session::Starting,
    }
    drop(session);
    launch(post);
}
fn launch(post: Post<Event>) {
    let reservation = Reservation;
    crate::util::thread("tray", move || unsafe {
        let _reservation = reservation;
        if !matches!(*SESSION.lock().unwrap(), Session::Starting) {
            return;
        }
        let Ok(hi) = GetModuleHandleW(None) else { return };
        let wc = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: hi.into(), lpszClassName: w!("Shell_TrayWnd"), ..Default::default() };
        RegisterClassW(&wc);
        HOST.set(Some(Host {
            icons: vec![],
            missed: Missed::default(),
            badges: Badges::new(),
            progress: HashMap::new(),
            post,
            restart: Restart::default(),
            asked: Asked::default(),
            behind: false,
            retired: vec![],
        }));
        let Ok(h) = CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, w!("Shell_TrayWnd"), None, WS_POPUP, 0, 0, 0, 0, None, None, Some(hi.into()), None) else {
            let _ = UnregisterClassW(w!("Shell_TrayWnd"), Some(hi.into()));
            return;
        };
        let mut session = SESSION.lock().unwrap();
        if !matches!(*session, Session::Starting) {
            drop(session);
            let _ = DestroyWindow(h);
            let _ = UnregisterClassW(w!("Shell_TrayWnd"), Some(hi.into()));
            return;
        }
        *session = Session::Running(id(h));
        drop(session);
        // Programs look for the notification area inside.
        let _ = CreateWindowExW(Default::default(), w!("Static"), None, WS_CHILD, 0, 0, 0, 0, Some(h), None, Some(hi.into()), None);
        // Programs running as administrator are allowed to talk to us, and so are the ones below. If it is us who run as
        // administrator, the one below is Explorer, with what it tells its own taskbar.
        let open = |h| {
            for m in [WM_COPYDATA].into_iter().chain(WM_USER..WM_USER + 1024) {
                let _ = ChangeWindowMessageFilterEx(h, m, MSGFLT_ALLOW, None);
            }
        };
        open(h);
        let class = HSTRING::from(OURS);
        let wc = WNDCLASSW { lpfnWndProc: Some(tasks_proc), hInstance: hi.into(), lpszClassName: PCWSTR(class.as_ptr()), ..Default::default() };
        RegisterClassW(&wc);
        let tasks = CreateWindowExW(Default::default(), &class, None, Default::default(), 0, 0, 0, 0, Some(HWND_MESSAGE), None, Some(hi.into()), None).ok();
        if let Some(t) = tasks {
            open(t);
            LIST.store(id(t), Relaxed);
            stand_in(id(t));
        }
        if let Some(t) = tasks.or_else(real_tasks) {
            let _ = SetPropW(h, TASKS, Some(HANDLE(t.0)));
        }
        let bar = explorer().map_or(0, id);
        HOST.with_borrow_mut(|host| {
            if let Some(host) = host {
                host.restart.bar = bar;
            }
        });
        let _ = SetWindowPos(h, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        SetTimer(Some(h), RAISE, 2000, None);
        let _ = SendNotifyMessageW(HWND_BROADCAST, RegisterWindowMessageW(w!("TaskbarCreated")), WPARAM(0), LPARAM(0));
        // Reach message-only owners on the first pass too, before anyone opens the panel.
        let windows = owners(false);
        let ask = HOST.with_borrow_mut(|host| host.as_mut().map(|host| host.asked.missing(windows, &host.icons, &host.missed.pending, window_pid)));
        call(ask.unwrap_or_default());
        // And for their badges. Some set them again when they hear of a new button, others wait until theirs changes.
        let _ = SendNotifyMessageW(HWND_BROADCAST, RegisterWindowMessageW(w!("TaskbarButtonCreated")), WPARAM(0), LPARAM(0));
        // What is maximised may have asked Explorer already.
        crate::taskbar::look_again();
        next_call(h, 0);
        let mut m = MSG::default();
        while GetMessageW(&mut m, None, 0, 0).0 > 0 {
            // A full message queue may have rejected WM_CLOSE. Any queued
            // message (or the next timer tick) also gives us a chance to stop.
            if matches!(*SESSION.lock().unwrap(), Session::Stopping(_)) {
                let _ = DestroyWindow(h);
                break;
            }
            DispatchMessageW(&m);
        }
        if let Some(t) = tasks {
            LIST.store(0, Relaxed);
            let _ = DestroyWindow(t);
        }
        let _ = UnregisterClassW(&class, Some(hi.into()));
        let _ = UnregisterClassW(w!("Shell_TrayWnd"), Some(hi.into()));
    });
}
/// Ask the programs without an icon once more, as long as they were not asked too often already.
pub fn ask_again() {
    if let Session::Running(h) = *SESSION.lock().unwrap() {
        let _ = unsafe { PostMessageW(Some(hwnd(h)), WM_TIMER, WPARAM(LOOK), LPARAM(0)) };
    }
}
pub fn stop() {
    let mut session = SESSION.lock().unwrap();
    match *session {
        Session::Off => return,
        Session::Running(h) => unsafe {
            let _ = PostMessageW(Some(hwnd(h)), WM_CLOSE, WPARAM(0), LPARAM(0));
        },
        _ => {}
    }
    *session = Session::Stopping(None);
    let _ = STOPPED.wait_timeout_while(session, std::time::Duration::from_millis(200), |s| matches!(s, Session::Stopping(_)));
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Click {
    Left,
    /// The second click; the first was already sent.
    Double,
    Right,
    Middle,
}

/// How the icon's owner is told what happened to it, which depends on the version it asked for.
fn wording(i: &Icon, msg: u32, x: i32, y: i32) -> (WPARAM, LPARAM) {
    if i.version >= 4 {
        (WPARAM(((y as u16 as usize) << 16) | x as u16 as usize), LPARAM(((i.uid << 16) | msg) as isize))
    } else {
        (WPARAM(i.uid as usize), LPARAM(msg as isize))
    }
}
fn tell(i: &Icon, msg: u32, x: i32, y: i32) {
    let (w, l) = wording(i, msg, x, y);
    let _ = unsafe { SendNotifyMessageW(hwnd(i.hwnd), i.callback, w, l) };
}
fn reachable(i: &Icon) -> bool {
    i.callback != 0 && crate::wins::exists(i.hwnd)
}
/// Tell the icon's owner that its message was clicked. False if there is nobody to tell.
pub fn balloon_clicked(i: &Icon) -> bool {
    let there = reachable(i);
    if there {
        let (x, y) = crate::util::cursor();
        let _ = unsafe { AllowSetForegroundWindow(owner_pid(i)) };
        tell(i, NIN_BALLOONUSERCLICK, x, y);
    }
    there
}

/// The icon under the pointer. Some programs show more than a tooltip then, and look only at that moment how things are.
#[derive(Default)]
pub struct Hover {
    /// With the place of the pointer, and whether it has rested there.
    over: Option<(Icon, (i32, i32), bool)>,
}
impl Hover {
    pub fn to(&mut self, i: &Icon, x: i32, y: i32, place: RECT) {
        // The picture, the text and the place in the list may change meanwhile.
        let same = |o: &Icon| (o.id(), o.callback, o.version) == (i.id(), i.callback, i.version);
        if !self.over.as_ref().is_some_and(|o| same(&o.0)) {
            self.end();
            if !reachable(i) {
                return;
            }
            self.over = Some((i.clone(), (i32::MIN, 0), false));
        }
        let Some((_, at, _)) = &mut self.over else { return };
        // Known before the owner hears of the pointer, since it may ask at once.
        *HOVERED.lock().unwrap() = Some(Located::new(i, place));
        if std::mem::replace(at, (x, y)) != (x, y) {
            tell(i, WM_MOUSEMOVE, x, y);
        }
    }
    /// The pointer has rested there for as long as it takes to show a tooltip.
    pub fn rest(&mut self) {
        if let Some((i, (x, y), rested @ false)) = &mut self.over {
            *rested = true;
            tell(i, WM_MOUSEHOVER, *x, *y);
            if i.version >= 4 {
                tell(i, NIN_POPUPOPEN, *x, *y);
            }
        }
    }
    pub fn end(&mut self) {
        let Some((i, (x, y), rested)) = self.over.take() else { return };
        *HOVERED.lock().unwrap() = None;
        tell(&i, WM_MOUSELEAVE, x, y);
        if rested && i.version >= 4 {
            tell(&i, NIN_POPUPCLOSE, x, y);
        }
    }
}

/// Tell the icon's owner it was clicked at a point on screen. `place`: where the icon itself is.
pub fn click(i: &Icon, c: Click, x: i32, y: i32, place: RECT) {
    unsafe {
        if !reachable(i) {
            return;
        }
        *CLICKED.lock().unwrap() = Some(Located::new(i, place));
        let _ = AllowSetForegroundWindow(owner_pid(i));
        let send = |msg| tell(i, msg, x, y);
        send(WM_MOUSEMOVE);
        match c {
            Click::Left => {
                send(WM_LBUTTONDOWN);
                send(WM_LBUTTONUP);
                if i.version >= 3 {
                    send(NIN_SELECT);
                }
            }
            Click::Double => {
                send(WM_LBUTTONDBLCLK);
                send(WM_LBUTTONUP);
            }
            Click::Right => {
                send(WM_RBUTTONDOWN);
                send(WM_RBUTTONUP);
                if i.version >= 3 {
                    send(WM_CONTEXTMENU);
                }
            }
            Click::Middle => {
                send(WM_MBUTTONDOWN);
                send(WM_MBUTTONUP);
            }
        }
    }
}
pub fn window_pid(w: isize) -> u32 {
    crate::wins::pid(hwnd(w))
}
pub fn owner_pid(i: &Icon) -> u32 {
    window_pid(i.hwnd)
}
pub fn double_click_time() -> std::time::Duration {
    std::time::Duration::from_millis(unsafe { GetDoubleClickTime() } as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn wire(what: u32, uid: u32, flags: u32, tip: &str) -> Vec<u8> {
        let mut b = vec![0u8; 8 + 956];
        let mut put = |at: usize, v: u32| b[at..at + 4].copy_from_slice(&v.to_le_bytes());
        put(0, 0x3475_3423);
        put(4, what);
        put(8 + 4, 0xFFFF_FF00);
        put(8 + 8, uid);
        put(8 + 12, flags);
        put(8 + 16, 1234);
        for (i, u) in tip.encode_utf16().enumerate() {
            b[8 + 24 + i * 2..][..2].copy_from_slice(&u.to_le_bytes());
        }
        b
    }
    #[test]
    fn changes_read_only_the_text_the_sender_supplied() {
        assert!(parse(&wire(MODIFY, 1, NIF_ICON.0, "old")).unwrap().tip.is_empty());
        let mut b = wire(MODIFY, 1, NIF_TIP.0 | NIF_INFO.0, "🎧\0old");
        b[296..300].copy_from_slice(&[0x00, 0xd8, b'!', 0]);
        b[812] = b'A';
        let r = parse(&b).unwrap();
        assert_eq!((r.tip.as_str(), r.info.as_str(), r.title.as_str()), ("🎧", "�!", "A"));
    }
    #[test]
    fn a_balloon_must_identify_a_tray_icon() {
        let mut b = wire(MODIFY, 7, NIF_INFO.0, "");
        b[296] = b'b';
        b[812] = b'a';
        assert!(parse(&b).unwrap().has_balloon(), "a real icon may have the same short text");
        b[12..16].fill(0);
        b[24..28].fill(0);
        assert!(!parse(&b).unwrap().has_balloon(), "a number without an owner identifies no icon");
        b[944] = 1;
        assert!(!parse(&b).unwrap().has_balloon(), "an unused GUID field can contain anything");
        b[20..24].copy_from_slice(&(NIF_INFO.0 | NIF_GUID.0).to_le_bytes());
        assert!(parse(&b).unwrap().has_balloon(), "a GUID by itself can identify the icon");
        b[296] = 0;
        assert!(!parse(&b).unwrap().has_balloon(), "an empty message withdraws a balloon");
    }
    #[test]
    fn life_of_an_icon() {
        let mut l = vec![];
        let go = |l: &mut Vec<Icon>, b: Vec<u8>| apply(l, &parse(&b).unwrap(), |_| None, |_| true, drop);
        assert_eq!(go(&mut l, wire(MODIFY, 7, 5, "x")), None, "changing an unknown icon fails");
        assert_eq!(go(&mut l, wire(ADD, 7, 5, "Zażółć")), Some(true));
        assert_eq!((l[0].tip.as_str(), l[0].hwnd, l[0].callback), ("Zażółć", -256, 1234));
        assert_eq!(go(&mut l, wire(MODIFY, 7, 4, "Zażółć")), Some(false), "same tip, nothing to redraw");
        let mut version = wire(SETVERSION, 7, 0, "");
        version[8 + 800] = 4;
        assert_eq!(go(&mut l, version.clone()), Some(true), "clicks are sent differently now");
        assert_eq!((l[0].version, go(&mut l, version)), (4, Some(false)));
        assert_eq!(go(&mut l, wire(DELETE, 7, 0, "")), Some(true));
        assert!(l.is_empty());
    }
    /// Its program was there before us, and only ever changes it.
    #[test]
    fn a_change_that_says_everything_brings_the_icon() {
        let go = |flags| {
            let r = Request { hicon: 1, ..parse(&wire(MODIFY, 7, flags, "x")).unwrap() };
            let mut icons = vec![];
            Missed::default().receive(&mut icons, &r, 10, Some(true), picture, drop);
            icons.pop()
        };
        assert!(go(NIF_TIP.0 | NIF_MESSAGE.0).is_none(), "no picture");
        assert!(go(NIF_TIP.0 | NIF_ICON.0).is_none(), "nobody to tell about clicks");
        let mut l = vec![go(7).unwrap()];
        assert_eq!((l[0].uid, l[0].callback, l[0].tip.as_str()), (7, 1234, "x"));
        let add = Request { hicon: 1, ..parse(&wire(ADD, 7, 7, "x")).unwrap() };
        assert_eq!(apply(&mut l, &add, picture, |_| true, drop), Some(false), "added properly later, it stays one icon");
        assert_eq!(l.len(), 1);
    }
    fn picture(i: isize) -> Option<Pixels> {
        (i != 0).then(|| Pixels { w: 1, h: 1, bgra: vec![i as u8; 4] })
    }
    #[test]
    fn an_earlier_icon_may_send_its_picture_and_callback_separately() {
        let (mut missed, mut live) = (Missed::default(), vec![]);
        let mut change = |flags| {
            let r = Request { hicon: 5, ..parse(&wire(MODIFY, 7, flags, "chat")).unwrap() };
            missed.receive(&mut live, &r, 10, Some(true), picture, drop)
        };
        assert_eq!(change(NIF_TIP.0), (Update::Unchanged, Some(-256)));
        assert_eq!(change(NIF_ICON.0), (Update::Unchanged, None));
        assert_eq!(change(NIF_MESSAGE.0), (Update::Changed, Some(-256)));
        let icon = &live[0];
        assert!(icon.available());
        assert_eq!((icon.tip.as_str(), icon.callback), ("chat", 1234));
        assert!(missed.pending.is_empty());
    }
    #[test]
    fn a_modify_first_program_gets_one_chance_to_add_the_whole_icon() {
        let flags = NIF_ICON.0 | NIF_TIP.0 | NIF_GUID.0 | NIF_STATE.0 | NIF_SHOWTIP.0;
        let r = Request { hicon: 1, guid: 17, callback: 0, ..parse(&wire(MODIFY, 100, flags, "status")).unwrap() };
        for what in [ADD, MODIFY] {
            let (mut missed, mut live) = (Missed::default(), vec![]);
            let mut receive = |r: &Request| missed.receive(&mut live, r, 10, Some(true), picture, drop);
            assert_eq!(receive(&r), (Update::Unchanged, Some(r.hwnd)));
            assert_eq!(receive(&r), (Update::Missing, None));
            assert_eq!(receive(&r), (Update::Unchanged, None), "no loop if ADD never comes");
            // The program can either re-add the whole thing or finish sending the fields separately.
            let flags = NIF_MESSAGE.0 | if what == ADD { flags } else { NIF_GUID.0 };
            assert_eq!(receive(&Request { what, flags, callback: 5678, ..r.clone() }).0, Update::Changed);
            receive(&Request { what: SETVERSION, version: 4, ..r.clone() });
            assert_eq!(live.len(), 1);
            assert_eq!((live[0].callback, live[0].version), (5678, 4));
            assert!(live[0].available() && missed.pending.is_empty());
        }
    }
    #[test]
    fn separate_fields_and_changing_images_keep_explorers_success() {
        let (mut missed, mut live) = (Missed::default(), vec![]);
        let r = Request { hicon: 1, ..parse(&wire(MODIFY, 7, NIF_ICON.0 | NIF_TIP.0, "status")).unwrap() };
        let mut receive = |r: &Request| missed.receive(&mut live, r, 10, Some(true), picture, drop).0;
        for hicon in [1, 2, 3] {
            assert_eq!(receive(&Request { hicon, ..r.clone() }), Update::Unchanged);
        }
        for flags in [NIF_ICON.0, NIF_ICON.0, NIF_TIP.0, NIF_TIP.0] {
            assert_eq!(receive(&Request { flags, ..r.clone() }), Update::Unchanged);
        }
        assert_eq!(receive(&Request { flags: NIF_MESSAGE.0, ..r }), Update::Changed);
        assert!(live[0].available());
    }
    #[test]
    fn recovering_a_picture_does_not_tell_us_the_click_version() {
        let r = Request { hicon: 5, ..parse(&wire(MODIFY, 7, NIF_ICON.0 | NIF_MESSAGE.0, "chat")).unwrap() };
        let (mut missed, mut live) = (Missed::default(), vec![]);
        assert_eq!(missed.receive(&mut live, &r, 10, Some(true), picture, drop), (Update::Changed, Some(r.hwnd)));
        assert_eq!(live.pop().unwrap().version, 0);
        let version = Request { what: SETVERSION, version: 4, ..r.clone() };
        assert_eq!(missed.receive(&mut live, &version, 10, Some(true), picture, drop), (Update::Unchanged, Some(r.hwnd)));
        assert_eq!(missed.receive(&mut live, &r, 10, Some(true), picture, drop), (Update::Changed, None));
        assert_eq!(live[0].version, 4);
    }
    #[test]
    fn recovery_keeps_each_icon_separate_and_respects_its_state() {
        let (mut missed, mut live) = (Missed::default(), vec![]);
        let mut receive = |r: &Request| missed.receive(&mut live, r, 10, Some(true), picture, drop).0;
        let step = |flags| Request { hicon: 9, ..parse(&wire(MODIFY, 7, flags, "")).unwrap() };
        let by_guid = |flags| Request { guid: 17, ..step(flags | NIF_GUID.0) };
        let hidden = Request { mask: NIS_HIDDEN.0, state: NIS_HIDDEN.0, ..by_guid(NIF_STATE.0 | NIF_MESSAGE.0) };
        assert_eq!(receive(&hidden), Update::Unchanged);
        assert_eq!(receive(&step(NIF_ICON.0)), Update::Unchanged);
        let version = Request { what: SETVERSION, version: 4, ..by_guid(0) };
        assert_eq!(receive(&version), Update::Unchanged);
        assert_eq!(receive(&Request { hwnd: 0, ..by_guid(NIF_ICON.0) }), Update::Changed);
        assert_eq!(receive(&step(NIF_MESSAGE.0)), Update::Changed);
        let icon = &live[0];
        assert_eq!((icon.version, icon.hwnd, icon.guid), (4, -256, 17));
        assert!(icon.hidden && !icon.available());
        let numbered = &live[1];
        assert!(numbered.available() && numbered.guid == 0);
    }
    #[test]
    fn a_staged_number_takes_precedence_over_an_omitted_guid() {
        for what in [MODIFY, DELETE] {
            let (mut missed, mut live) = (Missed::default(), vec![]);
            let numbered = Request { hicon: 1, ..parse(&wire(MODIFY, 7, NIF_ICON.0, "")).unwrap() };
            let named = Request { guid: 17, callback: 5678, flags: NIF_GUID.0 | NIF_ICON.0 | NIF_MESSAGE.0, ..numbered.clone() };
            let mut receive = |r: &Request| missed.receive(&mut live, r, 10, Some(true), picture, drop);
            receive(&numbered);
            receive(&named);
            receive(&Request { what: SETVERSION, version: 4, ..numbered.clone() });
            receive(&Request { what, flags: NIF_MESSAGE.0, ..numbered });
            assert!(missed.pending.is_empty());
            assert_eq!(live.len(), if what == DELETE { 1 } else { 2 });
            assert_eq!((live[0].guid, live[0].callback, live[0].version), (17, 5678, 0));
            if what == MODIFY {
                assert_eq!((live[1].guid, live[1].callback, live[1].version), (0, 1234, 4));
            }
        }
    }
    #[test]
    fn only_fragments_from_the_same_explorer_belong_together() {
        let (mut missed, mut live) = (Missed::default(), vec![]);
        let r = Request { hicon: 1, ..parse(&wire(MODIFY, 7, NIF_ICON.0, "")).unwrap() };
        let message = Request { flags: NIF_MESSAGE.0, ..r.clone() };
        missed.receive(&mut live, &r, 10, Some(true), picture, drop);
        // The new Explorer accepts a callback before the timer notices the change.
        missed.receive(&mut live, &message, 11, Some(true), picture, drop);
        assert!(live.is_empty());
        missed.on_bar(11);
        missed.receive(&mut live, &Request { hicon: 2, ..r }, 11, Some(true), picture, drop);
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].image.as_deref(), picture(2).as_ref());
    }
    #[test]
    fn a_timeout_does_not_reject_a_pending_icon() {
        let r = Request { hicon: 1, ..parse(&wire(MODIFY, 7, NIF_ICON.0, "")).unwrap() };
        for (reply, expected) in [(None, 1), (Some(false), 0)] {
            let (mut missed, mut live) = (Missed::default(), vec![]);
            missed.receive(&mut live, &r, 10, Some(true), picture, drop);
            let message = Request { flags: NIF_MESSAGE.0, ..r.clone() };
            assert_eq!(missed.receive(&mut live, &message, 10, reply, picture, drop), (Update::Forward, None));
            assert!(live.is_empty());
            missed.receive(&mut live, &message, 10, Some(true), picture, drop);
            assert_eq!(live.len(), expected);
        }
    }
    #[test]
    fn an_initially_hidden_icon_needs_its_click_version_when_shown() {
        let (mut missed, mut live) = (Missed::default(), vec![]);
        let flags = NIF_ICON.0 | NIF_MESSAGE.0 | NIF_STATE.0;
        let r = Request { hicon: 1, mask: NIS_HIDDEN.0, state: NIS_HIDDEN.0, ..parse(&wire(MODIFY, 7, flags, "")).unwrap() };
        assert_eq!(missed.receive(&mut live, &r, 10, Some(true), picture, drop), (Update::Changed, Some(r.hwnd)));
        assert!(!live[0].available());
        let version = Request { what: SETVERSION, version: 4, ..r.clone() };
        missed.receive(&mut live, &version, 10, Some(true), picture, drop);
        let show = Request { state: 0, flags: NIF_STATE.0, ..r };
        missed.receive(&mut live, &show, 10, Some(true), picture, drop);
        assert!(live[0].available());
        assert_eq!(live[0].version, 4);
    }
    #[test]
    fn a_deleted_icon_does_not_lend_its_picture_to_the_next_one() {
        let (mut missed, mut live) = (Missed::default(), vec![]);
        let mut receive = |r: &Request, decode: fn(isize) -> Option<Pixels>| missed.receive(&mut live, r, 10, Some(true), decode, drop).0;
        let r = Request { hicon: 1, ..parse(&wire(MODIFY, 7, NIF_ICON.0, "")).unwrap() };
        assert_eq!(receive(&r, picture), Update::Unchanged);
        receive(&Request { what: DELETE, ..r.clone() }, picture);
        assert_eq!(receive(&Request { flags: NIF_MESSAGE.0, ..r.clone() }, picture), Update::Unchanged);
        assert_eq!(receive(&r, |_| None), Update::Unchanged, "the handle could not be read");
        assert_eq!(receive(&Request { hicon: 0, ..r.clone() }, picture), Update::Unchanged);
        assert_eq!(receive(&r, picture), Update::Changed);
        assert_eq!(receive(&Request { hwnd: 0, ..r }, picture), Update::Forward);
        assert_eq!(live.len(), 1);
        assert!(live[0].available());
        assert!(missed.pending.is_empty());
    }
    #[test]
    fn a_click_is_told_in_the_way_that_was_asked_for() {
        let icon = |version| Icon { uid: 7, version, ..Default::default() };
        assert_eq!(wording(&icon(3), NIN_BALLOONUSERCLICK, 5, 6), (WPARAM(7), LPARAM(0x405)));
        assert_eq!(wording(&icon(4), NIN_BALLOONUSERCLICK, 5, -1), (WPARAM(0xFFFF_0005), LPARAM(0x7_0405)));
    }
    /// As Proton VPN does it: the window comes with the icon and is left out afterwards.
    #[test]
    fn an_icon_named_by_guid_keeps_its_window() {
        let named = |what: u32, window: u32, state: u32| {
            let mut b = wire(what, 0, NIF_GUID.0 | NIF_STATE.0, "");
            let mut put = |at: usize, v: u32| b[8 + at..][..4].copy_from_slice(&v.to_le_bytes());
            put(4, window);
            put(280, state);
            put(284, NIS_HIDDEN.0);
            put(936, 0x5048_7227);
            b
        };
        let mut l = vec![];
        let go = |l: &mut Vec<Icon>, b: Vec<u8>| apply(l, &parse(&b).unwrap(), |_| None, |_| true, drop);
        assert_eq!(go(&mut l, named(ADD, 67296, NIS_HIDDEN.0)), Some(true));
        let key = l[0].pin_key.clone();
        assert_eq!(go(&mut l, named(MODIFY, 0, 0)), Some(true), "it comes out of hiding");
        assert_eq!((l.len(), l[0].hwnd, l[0].hidden), (1, 67296, false));
        go(&mut l, named(DELETE, 67296, 0));
        go(&mut l, named(ADD, 72951, 0));
        assert_eq!(l[0].pin_key, key);
    }
    #[test]
    fn an_icon_by_number_leaves_the_one_by_guid_alone() {
        let mut l = vec![];
        let go = |l: &mut Vec<Icon>, what: u32, guid: u128, tip: &str| {
            let flags = NIF_TIP.0 | if guid != 0 { NIF_GUID.0 } else { 0 };
            apply(l, &Request { guid, ..parse(&wire(what, 7, flags, tip)).unwrap() }, |_| None, |_| true, drop)
        };
        go(&mut l, ADD, 5, "Named");
        go(&mut l, MODIFY, 0, "Renamed");
        assert_eq!((l.len(), l[0].tip.as_str()), (1, "Renamed"), "it left out the GUID");
        go(&mut l, ADD, 0, "Numbered");
        assert_eq!(l.len(), 2);
        go(&mut l, DELETE, 0, "");
        assert_eq!((l.len(), l[0].tip.as_str()), (1, "Renamed"));
    }
    #[test]
    fn split_registrations_keep_independent_pins_and_callbacks() {
        let mut missed = Missed::default();
        let mut icons = vec![];
        for n in 1..=2 {
            let mut r = Request { hicon: n as isize, ..parse(&wire(MODIFY, 0x10000 + n, NIF_ICON.0, "")).unwrap() };
            assert_eq!(missed.receive(&mut icons, &r, 10, Some(true), picture, drop).0, Update::Unchanged);
            r.flags = NIF_MESSAGE.0;
            r.callback = 100 + n;
            assert_eq!(missed.receive(&mut icons, &r, 10, Some(true), picture, drop).0, Update::Changed);
        }
        assert_eq!(icons[1].pin_key, format!("{}#2", icons[0].pin_key));
        assert_eq!((icons[0].callback, icons[1].callback), (101, 102));
        let mut retired = vec![];
        remember_icon(&mut retired, &icons[0]);
        let mut other = Icon { hwnd: icons[0].hwnd, uid: 0x10003, pin_key: icons[0].pin_key.clone(), ..Default::default() };
        assert!(!reuse_icon(&retired, &mut other));
        assert_eq!(other.callback, 0);
        assert!(other.image.is_none());
    }
    #[test]
    fn icons_from_the_same_app_get_separate_pin_keys() {
        let mut l = vec![];
        let req = |what: u32, hwnd: isize, uid: u32, tip: &str| Request { hwnd, ..parse(&wire(what, uid, NIF_TIP.0, tip)).unwrap() };
        // Large numbers (> 0xFFFF) collapse to `:any`, as with sensor icons on one window.
        apply(&mut l, &req(ADD, 10, 0x10001, "Main"), |_| None, |_| true, drop);
        apply(&mut l, &req(ADD, 10, 0x10002, "CPU"), |_| None, |_| true, drop);
        apply(&mut l, &req(ADD, 10, 0x10003, "GPU"), |_| None, |_| true, drop);
        let base = l[0].pin_key.clone();
        assert!(base.ends_with(":any"), "{base}");
        assert_eq!(l[1].pin_key, format!("{base}#2"));
        assert_eq!(l[2].pin_key, format!("{base}#3"));
        // Modifying an icon keeps its key, and removing another does not shift it.
        apply(&mut l, &req(MODIFY, 10, 0x10002, "CPU 55C"), |_| None, |_| true, drop);
        apply(&mut l, &req(DELETE, 10, 0x10001, ""), |_| None, |_| true, drop);
        assert_eq!((l[0].tip.as_str(), l[0].pin_key.as_str()), ("CPU 55C", format!("{base}#2").as_str()));
        // A new icon reuses the lowest free slot.
        apply(&mut l, &req(ADD, 10, 0x10004, "Main again"), |_| None, |_| true, drop);
        assert_eq!(l[2].pin_key, base);
        // Separate callback windows using the same small number also get separate keys.
        let mut same_uid = vec![];
        apply(&mut same_uid, &req(ADD, 20, 1, "Account 1"), |_| None, |_| true, drop);
        apply(&mut same_uid, &req(ADD, 21, 1, "Account 2"), |_| None, |_| true, drop);
        assert_ne!(same_uid[0].pin_key, same_uid[1].pin_key);
        assert_eq!(same_uid[1].pin_key, format!("{}#2", same_uid[0].pin_key));
        // An app that crashes (no DELETE) and restarts before the 2-second sweep keeps its original key.
        let mut crashed = vec![];
        apply(&mut crashed, &req(ADD, 30, 1, "Before crash"), |_| None, |h| h == 30, drop);
        let original = crashed[0].pin_key.clone();
        apply(&mut crashed, &req(ADD, 31, 1, "After crash"), |_| None, |h| h == 31, drop);
        assert_eq!((crashed.len(), crashed[0].hwnd, crashed[0].pin_key.as_str()), (1, 31, original.as_str()));
    }
    #[test]
    fn ask_once_for_an_icon_that_went_to_explorer() {
        let mut restart = Restart { bar: 10, ..Default::default() };
        let owner = |h| if h == 42 { 7 } else { 0 };
        let icon = Icon { hwnd: 42, guid: 123, image: Some(Pixels { w: 1, h: 1, bgra: vec![0; 4] }.into()), ..Default::default() };
        let mut list = vec![icon.clone()];
        let mut delete = parse(&wire(DELETE, 0, NIF_GUID.0, "")).unwrap();
        delete.hwnd = 0;
        delete.guid = 123;
        // The old bar is gone, but we haven't had a timer tick yet.
        assert_eq!(apply(&mut list, &delete, |_| None, |_| true, |i| restart.remember(&i, owner)), Some(true));
        assert!(list.is_empty());
        assert_eq!(restart.removed.len(), 1);
        assert!(restart.tick(0, true, &list, owner).is_empty());
        assert!(restart.tick(0, true, &list, owner).is_empty());
        assert!(restart.tick(11, false, &list, owner).is_empty());
        restart.remember(&Icon { guid: 456, ..icon }, owner);
        assert!(restart.tick(12, false, &list, owner).is_empty());
        assert!(restart.tick(12, true, &list, owner).is_empty());
        assert_eq!(restart.tick(12, true, &list, owner), [42], "one message even for two icons");
        assert!(restart.tick(12, true, &list, owner).is_empty());
    }
    #[test]
    fn recovery_waits_for_explorer_and_the_tray_host() {
        let mut restart = Restart { bar: 10, ..Default::default() };
        let owner = |h| if h == 42 { 7 } else { 0 };
        let icon = Icon { hwnd: 42, image: picture(1).map(Arc::new), ..Default::default() };
        restart.remember(&icon, owner);
        for (bar, front) in [(0, true), (11, false)] {
            for _ in 0..5 {
                assert!(restart.tick(bar, front, &[], owner).is_empty());
            }
        }
        let ask: Vec<_> = (0..4).flat_map(|_| restart.tick(11, true, &[], owner)).collect();
        assert_eq!(ask, [42]);
    }
    #[test]
    fn opening_the_tray_during_a_round_waits_for_in_flight_replies() {
        use std::time::Duration;
        let mut asked = Asked::default();
        assert_eq!(asked.panel_wait(Instant::now()), 0);
        let owners = || vec![Owner::new(1, 7, 0, true), Owner::new(2, 7, 0, true)];
        assert_eq!(asked.missing(owners(), &[], &[], |_| 7), [1, 2]);
        let start = asked.last_round.unwrap();
        for ms in [0, 5, 40, 99, 100, 3000] {
            assert_eq!(asked.panel_wait(start + Duration::from_millis(ms)), 100u32.saturating_sub(ms as u32));
        }
        let r = Request { hwnd: 1, hicon: 1, ..parse(&wire(ADD, 10, NIF_ICON.0, "")).unwrap() };
        let mut icons = vec![];
        apply(&mut icons, &r, picture, |_| true, drop);
        assert_eq!(asked.missing(owners(), &icons, &[], |_| 7), [2]);
        assert_eq!((asked.calls, asked.counts[&(1, 7)], asked.counts[&(2, 7)]), (0, 1, 2));
    }

    #[test]
    fn ask_again_only_who_has_no_icon() {
        // Two windows each of a program whose icon came and one whose icon did not, and one of our own.
        let owner = |h| match h {
            1 | 2 => 7,
            3 | 4 => 8,
            _ => std::process::id(),
        };
        let windows = |shell| (1..=5).map(|w| Owner::new(w, owner(w), shell, false)).collect();
        let icon = Icon { hwnd: 2, image: picture(1).map(Arc::new), ..Default::default() };
        assert_eq!(Asked::default().missing(windows(0), std::slice::from_ref(&icon), &[], owner), [3, 4]);
        assert_eq!(Asked::default().missing(windows(0), &[], &[], owner), [1, 2, 3, 4]);
        assert_eq!(Asked::default().missing(windows(7), &[icon], &[], owner), [1, 3, 4], "in Explorer each window answers for itself");
    }
    #[test]
    fn a_slow_second_icon_still_gets_the_scheduled_retries() {
        let mut asked = Asked::default();
        let windows = || (1..=3).map(|window| Owner { window, pid: 7, independent: false }).collect();
        let icon = |hwnd, uid| Icon { hwnd, uid, image: picture(1).map(Arc::new), ..Default::default() };
        let live = [icon(1, 1)];
        let pending = [icon(1, 2), icon(2, 3), Icon { hidden: true, ..icon(3, 4) }].map(|icon| Pending { icon, requested_add: false });
        assert_eq!(asked.missing(windows(), &live, &pending, |_| 7), [1, 2]);
        assert!(asked.missing(windows(), &live, &[], |_| 7).is_empty());
    }
    #[test]
    fn a_registration_without_a_picture_does_not_stop_recovery() {
        let icon = Icon { hwnd: 42, ..Default::default() };
        let windows = vec![Owner { window: 42, pid: 7, independent: false }];
        assert_eq!(Asked::default().missing(windows.clone(), std::slice::from_ref(&icon), &[], |_| 7), [42]);
        let other = Icon { hwnd: 9, image: picture(1).map(Arc::new), ..Default::default() };
        assert_eq!(Asked::default().missing(windows.clone(), &[other, icon.clone()], &[], |_| 7), [42]);
        assert!(Asked::default().missing(windows, &[Icon { hidden: true, ..icon }], &[], |_| 7).is_empty());
    }
    #[test]
    fn ask_a_message_only_window_even_when_its_program_has_another_icon() {
        let mut asked = Asked::default();
        let first = Owner { window: 1, pid: 7, independent: false };
        let second = Owner { window: 2, independent: true, ..first };
        let icon = Icon { hwnd: 1, image: picture(1).map(Arc::new), ..Default::default() };
        let mut icons = vec![icon.clone()];
        assert_eq!(asked.missing(vec![first, second], &icons, &[], |_| 7), [2]);
        icons.push(Icon { hwnd: 2, ..icon });
        assert!(asked.missing(vec![first, second], &icons, &[], |_| 7).is_empty());
    }
    #[test]
    fn opening_the_panel_leaves_a_retry_for_each_startup_timer() {
        let mut asked = Asked::default();
        let owner = std::process::id() + 1;
        let mut count = 0;
        while asked.again(1, owner) {
            count += 1;
        }
        assert_eq!(count + CALLS.len(), usize::from(TRIES));
        for _ in CALLS {
            asked.calls += 1;
            assert!(asked.again(1, owner));
            assert!(!asked.again(1, owner));
        }
    }
    #[test]
    fn raising_after_explorer_refreshes_known_callbacks_without_using_up_missing_retries() {
        let own = std::process::id();
        let owner = |h| match h {
            41..=43 => own.wrapping_add(1),
            50 => own.wrapping_add(2),
            60 => own.wrapping_add(3),
            _ => own,
        };
        let icons = [
            Icon { hwnd: 42, image: picture(1).map(Arc::new), ..Default::default() },
            Icon { hwnd: 43, image: picture(1).map(Arc::new), ..Default::default() },
            Icon { hwnd: 60, image: picture(1).map(Arc::new), ..Default::default() },
        ];
        let windows = || [41, 42, 43, 50, 60].map(|w| Owner::new(w, owner(w), owner(60), false)).to_vec();
        let mut asked = Asked { calls: CALLS.len(), ..Default::default() };
        // Normal startup and panel-open retries still exclude the existing icons' processes.
        assert_eq!(asked.missing(windows(), &icons, &[], owner), [50]);
        let missing = asked.missing(windows(), &icons, &[], owner);
        let ask = smooth_core::tray_refresh::after_raise(vec![43], missing, icons.iter().map(|i| i.hwnd), own, owner(60), owner);
        assert_eq!(ask, [43, 50, 42], "refresh only callback windows, without repeating the Explorer or restart request");
        for _ in 2..TRIES {
            assert_eq!(asked.missing(windows(), &icons, &[], owner), [50]);
        }
        assert!(asked.missing(windows(), &icons, &[], owner).is_empty());
    }
    #[test]
    fn nobody_is_asked_for_an_icon_forever() {
        let mut asked = Asked { calls: CALLS.len(), ..Default::default() };
        let owner = |h| h as u32 + 1_000_000;
        let window = |window| Owner { window, pid: owner(window), independent: false };
        for _ in 0..TRIES {
            assert_eq!(asked.missing(vec![window(1), window(2)], &[], &[], owner), [1, 2]);
        }
        assert!(asked.missing(vec![window(1), window(2)], &[], &[], owner).is_empty());
        assert_eq!(asked.missing(vec![window(2), window(3)], &[], &[], owner), [3], "a program that has just started");
        assert_eq!(asked.missing(vec![window(1), window(2)], &[], &[], owner), [1], "another window by the same name");
        assert_eq!(asked.missing(vec![Owner { pid: 99, ..window(2) }], &[], &[], owner), [2], "the handle was reused");
    }
    #[test]
    fn skip_normal_deletes_returned_icons_and_reused_windows() {
        let mut restart = Restart { bar: 10, ..Default::default() };
        let icon = Icon { hwnd: 42, guid: 123, image: Some(Pixels { w: 1, h: 1, bgra: vec![0; 4] }.into()), ..Default::default() };
        restart.remember(&icon, |_| 7);
        assert!(restart.removed.is_empty(), "old taskbar still alive");
        let owner = |h| if h == 10 { 0 } else { 7 };
        restart.remember(&icon, owner);
        restart.remember(&Icon { hwnd: 43, guid: 0, ..icon.clone() }, owner);
        assert_eq!(restart.removed.len(), 2);
        let list = [Icon { hwnd: 44, ..icon }];
        for _ in 0..3 {
            assert!(restart.tick(11, true, &list, |h| if h == 43 { 8 } else { 7 }).is_empty());
        }
        assert!(restart.removed.is_empty());
    }
    #[test]
    fn a_program_learns_where_its_icon_was_clicked() {
        let ask = |what: u32, window: u32, uid: u32, guid: u128| {
            let mut b: Vec<u8> = [0x3475_3423, what, 40, 0, window, uid].iter().flat_map(|v: &u32| v.to_le_bytes()).collect();
            b.extend(guid.to_le_bytes());
            b
        };
        // On a screen to the left of the main one.
        let mut i = Located { id: IconId { hwnd: -256, uid: 7, guid: 0 }, place: RECT { left: -300, top: 1030, right: -268, bottom: 1062 } };
        let pair = |v: Option<isize>| v.map(|v| (v as i16, (v >> 16) as i16));
        assert_eq!(pair(whereabouts(&ask(1, 0xFFFF_FF00, 7, 0), &i)), Some((-300, 1030)));
        assert_eq!(pair(whereabouts(&ask(2, 0xFFFF_FF00, 7, 0), &i)), Some((32, 32)), "the size and not the other corner");
        assert_eq!(whereabouts(&ask(1, 0xFFFF_FF00, 8, 0), &i), None, "another icon");
        assert_eq!(whereabouts(&ask(1, 0, 0, 5), &i), None);
        i.id.guid = 5;
        assert_eq!(pair(whereabouts(&ask(1, 0, 0, 5), &i)), Some((-300, 1030)));
        assert_eq!(whereabouts(&ask(1, 0, 0, 5)[..30], &i), None);
        assert_eq!(whereabouts(&[], &i), None);
    }
    #[test]
    fn an_icon_that_returns_without_a_picture_keeps_the_last_picture() {
        let mut list = vec![];
        let mut retired = vec![];
        let go = |l: &mut Vec<Icon>, r: &Request, picture_it: bool, retired: &mut Vec<Icon>| {
            let image = move |_: isize| picture_it.then_some(Pixels { w: 1, h: 1, bgra: vec![1, 2, 3, 255] });
            let Some(mut changed) = apply(l, r, image, |_| true, |i| remember_icon(retired, &i)) else {
                return;
            };
            if let Some(icon) = l.iter_mut().find(|i| i.matches(r.named(), r.hwnd, r.uid)) {
                if reuse_icon(retired, icon) {
                    changed = true;
                }
            }
            assert!(changed);
        };
        let add = || {
            let mut b = wire(ADD, 7, NIF_GUID.0 | NIF_ICON.0 | NIF_TIP.0, "WeCom");
            let mut put = |at: usize, v: u32| b[at..at + 4].copy_from_slice(&v.to_le_bytes());
            put(8 + 20, 1234);
            b[8 + 936..8 + 952].copy_from_slice(&0x1122_3344_5566_7788_99aa_bbcc_ddee_ff00u128.to_le_bytes());
            parse(&b).unwrap()
        };
        // The first add has a real icon.
        go(&mut list, &add(), true, &mut retired);
        assert!(list[0].available());
        // WeCom deletes it and adds it again without an image.
        let mut delete = add();
        delete.what = DELETE;
        go(&mut list, &delete, false, &mut retired);
        assert!(list.is_empty());
        assert_eq!(retired.len(), 1);
        let mut again = add();
        again.hicon = 0;
        go(&mut list, &again, false, &mut retired);
        assert!(list[0].available());
        assert!(list[0].image.is_some());
        assert_eq!(list[0].tip, "WeCom");
    }
    #[test]
    fn a_blinking_icon_keeps_its_place() {
        let mut l = vec![];
        let mut go = |what, hicon| {
            let r = Request { hicon, ..parse(&wire(what, 7, NIF_ICON.0, "")).unwrap() };
            apply(&mut l, &r, |i| (i != 0).then(|| Pixels { w: 1, h: 1, bgra: vec![255; 4] }), |_| true, drop);
            (l[0].available(), l[0].image.as_ref().map(|p| p.bgra[0]))
        };
        assert_eq!(go(ADD, 0), (false, None));
        assert_eq!(go(MODIFY, 1), (true, Some(255)));
        assert_eq!(go(MODIFY, 0), (true, Some(0)));
        assert_eq!(go(MODIFY, 1), (true, Some(255)));
    }
    #[test]
    fn an_icon_hears_of_the_pointer() {
        const CALLBACK: u32 = WM_APP + 8;
        thread_local!(static GOT: RefCell<Vec<(usize, isize)>> = const { RefCell::new(vec![]) });
        unsafe extern "system" fn hear(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            if m == CALLBACK {
                GOT.with_borrow_mut(|v| v.push((w.0, l.0 & 0xFFFF)));
            }
            unsafe { DefWindowProcW(h, m, w, l) }
        }
        let h = unsafe {
            let wc = WNDCLASSW { lpfnWndProc: Some(hear), lpszClassName: w!("SmoothTrayTest"), ..Default::default() };
            RegisterClassW(&wc);
            CreateWindowExW(Default::default(), wc.lpszClassName, None, Default::default(), 0, 0, 0, 0, Some(HWND_MESSAGE), None, None, None).unwrap()
        };
        let mut i = Icon { hwnd: id(h), callback: CALLBACK, uid: 3, version: 4, ..Default::default() };
        let mut hover = Hover::default();
        let place = RECT { left: -40, ..Default::default() };
        hover.to(&i, -30, 20, place);
        assert_eq!(HOVERED.lock().unwrap().as_ref().map(|l| l.place), Some(place));
        i.tip = "new".into();
        hover.to(&i, -30, 20, place);
        hover.rest();
        hover.rest();
        hover.end();
        hover.end();
        assert!(HOVERED.lock().unwrap().is_none());
        i.version = 0;
        hover.to(&i, 5, 6, place);
        hover.rest();
        hover.end();
        let _ = unsafe { DestroyWindow(h) };
        let got = GOT.take();
        assert_eq!(got[0], (0x0014_FFE2, WM_MOUSEMOVE as isize));
        let said: Vec<u32> = got.iter().map(|g| g.1 as u32).collect();
        assert_eq!(said, [WM_MOUSEMOVE, WM_MOUSEHOVER, NIN_POPUPOPEN, WM_MOUSELEAVE, NIN_POPUPCLOSE, WM_MOUSEMOVE, WM_MOUSEHOVER, WM_MOUSELEAVE]);
        assert_eq!(got[5].0, 3);
    }
    #[test]
    fn badges_come_change_and_go() {
        let mut all = Badges::new();
        let number = |n: u8| Some(Pixels { w: 1, h: 1, bgra: vec![n; 4] });
        assert!(!put_badge(&mut all, 7, None), "there was none");
        assert!(put_badge(&mut all, 7, number(1)));
        assert!(!put_badge(&mut all, 7, number(1)), "the same one again, nothing to draw");
        assert!(put_badge(&mut all, 7, number(2)) && all[&7].bgra[0] == 2);
        assert!(put_badge(&mut all, 7, None) && all.is_empty());
    }
    #[test]
    fn progress_grows_pauses_and_ends() {
        let mut all = HashMap::new();
        let mut go = |m, l| (put_progress(&mut all, 7, m, l), all.get(&7).map(|p| (p.percent, p.pace)));
        assert_eq!(go(PACE, TBPF_INDETERMINATE.0 as isize), (false, None), "no number to show");
        assert_eq!(go(DONE, WHOLE / 2), (true, Some((50, Pace::Going))));
        assert_eq!(go(DONE, WHOLE / 2 + 1), (false, Some((50, Pace::Going))), "less than one per cent more");
        assert_eq!(go(PACE, TBPF_PAUSED.0 as isize), (true, Some((50, Pace::Paused))));
        assert_eq!(go(DONE, WHOLE * 9), (true, Some((100, Pace::Paused))));
        assert_eq!(go(PACE, 0), (true, None));
    }
    #[test]
    fn rubbish_is_refused() {
        assert_eq!(parse(&[]), None);
        assert_eq!(parse(&[1; 40]), None);
        assert!(parse(&wire(ADD, 1, 0, "a")[..40]).is_some_and(|r| r.tip.is_empty()));
    }
    #[test]
    fn only_the_hidden_taskbar_is_no_bar_that_waits() {
        let bars = [hwnd(0x1_04D2), hwnd(-0x7FFF_FF00)];
        assert!(names(LRESULT(0x1_04D2), &bars));
        assert!(names(LRESULT(0x8000_0100), &bars), "without the sign");
        assert!(!names(LRESULT(0x1_04D3), &bars), "the bar of another program");
        assert!(!names(LRESULT(0x1_04D2), &[]));
    }
    #[test]
    fn nobody_leaves_room_for_the_hidden_taskbar() {
        let asks = |message, param, answer| {
            let data = AppBarDataV2 { size: 40, hwnd: 0, callback: 0, edge: 3, rect: RECT::default(), param };
            told(&AppBarMsg { data, message, _pad0: 0, shared: 0, source_pid: 42, _pad1: 0 }, LRESULT(answer), || vec![hwnd(0x1_04D2)]).0
        };
        let (hides, both) = (ABS_AUTOHIDE as isize, (ABS_AUTOHIDE | ABS_ALWAYSONTOP) as isize);
        assert_eq!([asks(ABM_GETSTATE, 0, hides), asks(ABM_GETSTATE, 0, both)], [0, ABS_ALWAYSONTOP as isize]);
        assert_eq!(asks(ABM_GETSTATE, crate::taskbar::OURSELVES as i64, hides), hides, "we have to know");
        assert_eq!([asks(ABM_GETAUTOHIDEBAR, 0, 0x1_04D2), asks(ABM_GETAUTOHIDEBAREX, 0, 0x1_04D3)], [0, 0x1_04D3]);
        assert_eq!(asks(ABM_GETTASKBARPOS, 0, 1), 1);
    }
    #[test]
    fn appbar_wire_layout_matches_windows() {
        assert_eq!(size_of::<AppBarDataV2>(), 40);
        assert_eq!(size_of::<AppBarMsg>(), 64);
        assert_eq!(std::mem::offset_of!(AppBarDataV2, rect), 16);
        assert_eq!(std::mem::offset_of!(AppBarMsg, message), 40);
        assert_eq!(std::mem::offset_of!(AppBarMsg, shared), 48);
        assert_eq!(std::mem::offset_of!(AppBarMsg, source_pid), 56);
        let mut msg =
            AppBarMsg { data: AppBarDataV2 { size: 40, hwnd: 1, callback: 0, edge: 3, rect: RECT::default(), param: 0 }, message: ABM_SETPOS, _pad0: 0, shared: 0x1234, source_pid: 42, _pad1: 0 };
        assert!(appbar_needs_remarshal(64, &msg));
        assert!(!appbar_needs_remarshal(32, &msg));
        msg.shared = 0;
        assert!(!appbar_needs_remarshal(64, &msg));
        msg.shared = 0x1234;
        msg.data.size = 48;
        assert!(!appbar_needs_remarshal(64, &msg));
    }
    #[test]
    fn windows_microphone_and_status_icons_are_left_out() {
        let icon = |guid: [u8; 16]| {
            let mut b = wire(ADD, 101, NIF_GUID.0 | NIF_ICON.0 | NIF_TIP.0, "App is using your microphone");
            // Supply a real image to the filter. A null handle is a blank frame.
            b[8 + 20..8 + 24].copy_from_slice(&1u32.to_le_bytes());
            b[8 + 936..8 + 952].copy_from_slice(&guid);
            let mut l = vec![];
            apply(&mut l, &parse(&b).unwrap(), picture, |_| true, drop);
            l.pop().unwrap()
        };
        let shell = |first: u32| {
            let mut g = [0u8; 16];
            g[..4].copy_from_slice(&first.to_le_bytes());
            g[4..].copy_from_slice(&[0xE3, 0x23, 0x29, 0x42, 0x82, 0xC1, 0xE4, 0x1C, 0xB6, 0x7D, 0x5B, 0x9C]);
            icon(g)
        };
        for first in [0x7820_AE73, 0x7820_AE74, 0x7820_AE75, 0x7820_AE76, 0x7820_AE82] {
            let i = shell(first);
            assert!(i.of_windows() && !i.available(), "0x{first:08X} belongs to Windows' status indicators");
        }
        for first in [0x7820_AE78, 0x7820_AE81] {
            let i = shell(first);
            assert!(!i.of_windows() && i.available(), "0x{first:08X} should stay in the tray");
        }
        // Another GUID that only happens to share the first 32 bits must stay visible.
        let mut foreign = [0u8; 16];
        foreign[..4].copy_from_slice(&0x7820_AE82u32.to_le_bytes());
        foreign[4] = 0x01;
        let other = icon(foreign);
        assert!(!other.of_windows() && other.available());
    }
}
