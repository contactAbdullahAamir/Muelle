//! Moves the windows under a revealed menu bar down, as macOS does with the
//! title bar of a full-screen window, and back once the bar leaves.
//!
//! Windows are moved, never resized: their content is not laid out again. A
//! window the user moves, resizes, minimizes or closes meanwhile is let go.

use std::{
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    thread,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, POINT, RECT},
        Graphics::Dwm::DwmFlush,
        System::Threading::GetCurrentProcessId,
        UI::WindowsAndMessaging::{
            EnumWindows, GWL_EXSTYLE, GWL_STYLE, GetWindowLongW, GetWindowPlacement, GetWindowRect,
            GetWindowThreadProcessId, IsIconic, IsWindowVisible, SW_SHOWMINNOACTIVE,
            SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER,
            SetWindowPlacement, SetWindowPos, WINDOWPLACEMENT, WPF_ASYNCWINDOWPLACEMENT,
            WPF_RESTORETOMAXIMIZED, WS_CAPTION, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
            WS_EX_TRANSPARENT, WS_THICKFRAME,
        },
    },
    core::BOOL,
};

use super::{fullscreen::intersects, is_cloaked, is_desktop, is_launcher, visible_rect};

/// How far above the screen a title bar may start and still be in view: the
/// resize border of a maximized window.
const BORDER: i32 = 16;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Pushed {
    hwnd: isize,
    /// The whole window before it was pushed.
    home: RECT,
    drop: i32,
}

impl Pushed {
    /// Whether `now` is a place this module put the window in.
    fn owns(&self, now: RECT) -> bool {
        let home = self.home;
        now.left == home.left
            && now.right == home.right
            && now.bottom - now.top == home.bottom - home.top
            && (home.top..=home.top + self.drop).contains(&now.top)
    }

    fn top(&self, down: bool) -> i32 {
        self.home.top + if down { self.drop } else { 0 }
    }
}

#[derive(Default)]
struct State {
    windows: Vec<Pushed>,
    down: bool,
    /// A transition is running; a newer `epoch` cancels it.
    moving: bool,
    epoch: u64,
}

/// The windows one menu bar has pushed down.
#[derive(Default)]
pub struct Push(Arc<Mutex<State>>);

impl Push {
    /// Pushes the windows in view under `strip` below it. Call it again when
    /// the windows change: those already down stay as they are.
    pub fn down(&self, strip: RECT, over: Option<Duration>) {
        let mut state = lock(&self.0);
        state.windows.retain(|window| place(window).is_some());
        let held = state.windows.len();
        let found = windows_under(strip, &state.windows);
        state.windows.extend(found);
        let settled = state.down
            && state.windows.len() == held
            && (state.moving
                || state.windows.iter().all(|window| {
                    rect(window.hwnd).is_some_and(|now| now.top == window.top(true))
                }));
        if !settled {
            self.start(state, true, over);
        }
    }

    /// Returns every window to where it was.
    pub fn back(&self, over: Option<Duration>) {
        let mut state = lock(&self.0);
        if state.windows.is_empty() || (!state.down && over.is_some()) {
            return;
        }
        state.windows.retain(|window| place(window).is_some());
        self.start(state, false, over);
    }

    /// Whether `hwnd` is under the bar but for having been pushed.
    #[must_use]
    pub fn holds(&self, hwnd: isize) -> bool {
        lock(&self.0)
            .windows
            .iter()
            .any(|window| window.hwnd == hwnd && rect(hwnd).is_some_and(|now| window.owns(now)))
    }

    /// Whether `point` is on the title bar, `height` tall, of a window pushed
    /// below `strip`.
    #[must_use]
    pub fn title_at(&self, point: POINT, strip: RECT, height: i32) -> bool {
        if !(strip.bottom..strip.bottom + height).contains(&point.y) {
            return false;
        }
        let state = lock(&self.0);
        state.down
            && state.windows.iter().any(|window| {
                (window.home.left..window.home.right).contains(&point.x)
                    && rect(window.hwnd).is_some_and(|now| window.owns(now))
            })
    }

    fn start(&self, mut state: MutexGuard<'_, State>, down: bool, over: Option<Duration>) {
        state.epoch = state.epoch.wrapping_add(1);
        state.down = down;
        state.moving = false;
        if state.windows.is_empty() {
            return;
        }
        let epoch = state.epoch;
        if let Some(over) = over {
            let from: Vec<(isize, i32)> = state
                .windows
                .iter()
                .filter_map(|window| Some((window.hwnd, rect(window.hwnd)?.top)))
                .collect();
            let shared = Arc::clone(&self.0);
            state.moving = thread::Builder::new()
                .name("muelle-push".into())
                .spawn(move || animate(&shared, epoch, &from, over))
                .is_ok();
        }
        if !state.moving {
            step(&mut state, |window| window.top(down));
            if !down {
                state.windows.clear();
            }
        }
    }
}

impl Drop for Push {
    fn drop(&mut self) {
        self.back(None);
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Moves the windows once per composed frame until they arrive.
fn animate(shared: &Mutex<State>, epoch: u64, from: &[(isize, i32)], over: Duration) {
    let start = Instant::now();
    loop {
        let t = (start.elapsed().as_secs_f32() / over.as_secs_f32().max(0.001)).min(1.0);
        {
            let mut state = lock(shared);
            if state.epoch != epoch {
                return;
            }
            let down = state.down;
            step(&mut state, |window| {
                let to = window.top(down);
                let from = from
                    .iter()
                    .find(|(hwnd, _)| *hwnd == window.hwnd)
                    .map_or(to, |(_, top)| *top);
                between(from, to, down, t)
            });
            if t >= 1.0 {
                state.moving = false;
                if !down {
                    state.windows.clear();
                }
                return;
            }
        }
        // SAFETY: Waits for the next composed frame; no arguments.
        if unsafe { DwmFlush() }.is_err() {
            thread::sleep(Duration::from_millis(8));
        }
    }
}

/// Eases as the bar does: out while it appears, in while it leaves.
fn between(from: i32, to: i32, down: bool, t: f32) -> i32 {
    let eased = if down { 1.0 - (1.0 - t).powi(3) } else { t * t };
    from + ((to - from) as f32 * eased).round() as i32
}

fn step(state: &mut State, top: impl Fn(&Pushed) -> i32) {
    state.windows.retain(|window| {
        let Some(now) = place(window) else {
            return false;
        };
        let top = top(window);
        if top != now.top {
            // SAFETY: Moves another app's window without activating, resizing
            // or reordering it; asynchronous, so a hung app cannot block us.
            unsafe {
                let _ = SetWindowPos(
                    HWND(window.hwnd as *mut _),
                    None,
                    window.home.left,
                    top,
                    0,
                    0,
                    SWP_NOSIZE
                        | SWP_NOZORDER
                        | SWP_NOOWNERZORDER
                        | SWP_NOACTIVATE
                        | SWP_ASYNCWINDOWPOS,
                );
            }
        }
        true
    });
}

/// Where the window is, or none once the user took it elsewhere: the caller
/// then lets it go, which is the last chance to correct a minimized one.
fn place(window: &Pushed) -> Option<RECT> {
    // SAFETY: Read-only query; false on a window that is gone.
    if unsafe { IsIconic(HWND(window.hwnd as *mut _)) }.as_bool() {
        return_minimized(window);
        return None;
    }
    rect(window.hwnd).filter(|now| window.owns(*now))
}

/// A window minimized while pushed would come back that much lower. One that
/// comes back maximized is placed by Windows.
fn return_minimized(window: &Pushed) {
    let hwnd = HWND(window.hwnd as *mut _);
    let mut placement = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    // SAFETY: The structure has its size set and outlives both calls.
    unsafe {
        if GetWindowPlacement(hwnd, &mut placement).is_err()
            || placement.flags.0 & WPF_RESTORETOMAXIMIZED.0 != 0
        {
            return;
        }
        let normal = &mut placement.rcNormalPosition;
        let same = normal.right - normal.left == window.home.right - window.home.left
            && normal.bottom - normal.top == window.home.bottom - window.home.top
            && normal.top == window.top(true);
        if !same {
            return;
        }
        normal.top -= window.drop;
        normal.bottom -= window.drop;
        placement.showCmd = SW_SHOWMINNOACTIVE.0 as u32;
        placement.flags |= WPF_ASYNCWINDOWPLACEMENT;
        let _ = SetWindowPlacement(hwnd, &placement);
    }
}

fn rect(hwnd: isize) -> Option<RECT> {
    let mut rect = RECT::default();
    // SAFETY: Valid output; fails on a window that is gone.
    unsafe { GetWindowRect(HWND(hwnd as *mut _), &mut rect) }
        .is_ok()
        .then_some(rect)
}

/// How far a window whose visible top is `top` goes to clear `strip`, or none
/// if its title bar is not under it.
fn drop_for(top: i32, strip: RECT) -> Option<i32> {
    (top >= strip.top - BORDER && top < strip.bottom).then(|| strip.bottom - top.max(strip.top))
}

/// Whether some of `from..to` shows between the spans in `covers`.
fn shows(from: i32, to: i32, covers: &[(i32, i32)]) -> bool {
    let mut x = from;
    while x < to {
        match covers
            .iter()
            .find(|(left, right)| (*left..*right).contains(&x))
        {
            Some((_, right)) => x = *right,
            None => return true,
        }
    }
    false
}

/// The app windows whose title bar is in view under `strip`, besides `held`.
/// Those behind others stay where they are.
fn windows_under(strip: RECT, held: &[Pushed]) -> Vec<Pushed> {
    unsafe extern "system" fn collect(hwnd: HWND, list: LPARAM) -> BOOL {
        // SAFETY: `list` points to the Vec below, alive for the whole
        // synchronous enumeration.
        unsafe { (*(list.0 as *mut Vec<HWND>)).push(hwnd) };
        true.into()
    }
    let mut all: Vec<HWND> = Vec::new();
    let mut covers: Vec<(i32, i32)> = Vec::new();
    let mut found = Vec::new();
    // SAFETY: Read-only queries, front to back; the Vec outlives the call.
    unsafe {
        let _ = EnumWindows(Some(collect), LPARAM(&raw mut all as isize));
        let own = GetCurrentProcessId();
        for hwnd in all {
            let id = hwnd.0 as isize;
            if let Some(window) = held.iter().find(|window| window.hwnd == id) {
                covers.push((window.home.left, window.home.right));
                continue;
            }
            if !IsWindowVisible(hwnd).as_bool()
                || IsIconic(hwnd).as_bool()
                || is_cloaked(hwnd)
                || is_desktop(hwnd)
                || is_launcher(hwnd)
            {
                continue;
            }
            let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            let skipped =
                WS_EX_TOOLWINDOW.0 | WS_EX_TRANSPARENT.0 | WS_EX_NOACTIVATE.0 | WS_EX_TOPMOST.0;
            if ex & skipped != 0 {
                continue;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == own {
                continue;
            }
            let Some(visible) = visible_rect(id).filter(|visible| intersects(*visible, strip))
            else {
                continue;
            };
            let (left, right) = (visible.left.max(strip.left), visible.right.min(strip.right));
            let in_view = shows(left, right, &covers);
            covers.push((left, right));
            // Without a frame it has no title bar to bring into view.
            let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
            let framed = style & WS_CAPTION.0 == WS_CAPTION.0 || style & WS_THICKFRAME.0 != 0;
            if in_view
                && framed
                && let Some(drop) = drop_for(visible.top, strip)
                && let Some(home) = rect(id)
            {
                found.push(Pushed {
                    hwnd: id,
                    home,
                    drop,
                });
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    const STRIP: RECT = RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 28,
    };

    #[test]
    fn a_title_bar_under_the_strip_clears_it_exactly() {
        assert_eq!(drop_for(0, STRIP), Some(28));
        // A maximized window's border starts above the screen.
        assert_eq!(drop_for(-8, STRIP), Some(28));
        assert_eq!(drop_for(20, STRIP), Some(8));
        assert_eq!(drop_for(28, STRIP), None);
        assert_eq!(drop_for(-200, STRIP), None);
    }

    #[test]
    fn only_windows_in_view_count() {
        assert!(shows(0, 1920, &[]));
        assert!(shows(0, 1920, &[(0, 960)]));
        assert!(!shows(0, 1920, &[(960, 1920), (0, 960)]));
        assert!(!shows(100, 500, &[(0, 1920)]));
    }

    #[test]
    fn a_window_the_user_moved_or_resized_is_let_go() {
        let home = RECT {
            left: -8,
            top: -8,
            right: 1928,
            bottom: 1088,
        };
        let window = Pushed {
            hwnd: 1,
            home,
            drop: 28,
        };
        let shifted = |by: i32| RECT {
            top: home.top + by,
            bottom: home.bottom + by,
            ..home
        };
        assert!(window.owns(home) && window.owns(shifted(28)) && window.owns(shifted(10)));
        assert!(!window.owns(shifted(29)) && !window.owns(shifted(-1)));
        assert!(!window.owns(RECT { left: 0, ..home }));
        assert!(!window.owns(RECT {
            bottom: 900,
            ..home
        }));
    }

    #[test]
    fn a_transition_starts_and_ends_exactly_in_place() {
        for down in [true, false] {
            assert_eq!(between(-8, 20, down, 0.0), -8);
            assert_eq!(between(-8, 20, down, 1.0), 20);
        }
    }
}
