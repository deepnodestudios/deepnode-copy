//! Shows the progress of a transfer on the taskbar: colour fills the box around the icon from left
//! to right. Up to Windows 10 the taskbar does that itself for programs that report their progress
//! (`ITaskbarList3`). Since Windows 11 it only draws a thin line for them, so there the box is
//! filled by a see-through window that lies exactly on top of it and lets every click through.

use std::time::{Duration, Instant};

use tauri::image::Image;
use windows::core::{w, Result, PCWSTR, VARIANT};
use windows::Win32::Foundation::{COLORREF, HANDLE, HWND, POINT, RECT, SIZE};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO,
    BITMAPINFOHEADER, BLENDFUNCTION, DIB_RGB_COLORS,
};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationCondition, IUIAutomationElement, IUIAutomationTreeWalker,
    TreeScope_Descendants, UIA_AutomationIdPropertyId, UIA_ImageControlTypeId,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Shell::{
    ITaskbarList3, SetCurrentProcessExplicitAppUserModelID, TaskbarList, TBPF_ERROR, TBPF_INDETERMINATE, TBPF_NOPROGRESS,
    TBPF_NORMAL, TBPF_PAUSED,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, FindWindowExW, GetAncestor, GetWindow, PeekMessageW, SetWindowPos,
    ShowWindow, UpdateLayeredWindow, WindowFromPoint, GA_ROOT, GW_HWNDPREV, HWND_TOPMOST, MSG, PM_REMOVE, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SW_HIDE, SW_SHOWNOACTIVATE, ULW_ALPHA, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::{copy_window, log_engine, AppState, CurrentTransferState};

/// The installer gives the Start menu shortcut the same one, so both share a taskbar button.
const APP_ID: PCWSTR = w!("com.deepnode.copy");

const LOGO: Image<'_> = tauri::include_image!("icons/64x64.png");
const GREEN: [u8; 3] = [0, 215, 75];
const YELLOW: [u8; 3] = [255, 190, 0];
const RED: [u8; 3] = [255, 50, 50];
const OPACITY: f32 = 0.45;

const GLOW_CYCLE: Duration = Duration::from_millis(1500);
/// How far the light shines to each side, as a share of the box.
const GLOW_REACH: f32 = 0.4;

/// To be called before any window exists: makes the taskbar button one that can be found.
pub fn identify() {
    let _ = unsafe { SetCurrentProcessExplicitAppUserModelID(APP_ID) };
}

/// What is in the box; positions are shares of its width.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Fill {
    /// Colour from the left edge on.
    Part { color: [u8; 3], share: f32 },
    /// The size is still unknown: a light that moves to the right.
    Glow { center: f32 },
}

fn fill_of(transfer: &CurrentTransferState, elapsed: Duration) -> Option<Fill> {
    // Never without any colour: that a transfer runs has to be visible from the start.
    let share = (transfer.stats.overall_percentage / 100.0).clamp(0.05, 1.0);
    match transfer.status.as_str() {
        "paused" => Some(Fill::Part { color: YELLOW, share }),
        // Waits for an answer, often before anything was copied: must not be overlooked.
        "transferring" if transfer.active_conflict.is_some() => Some(Fill::Part { color: YELLOW, share: 1.0 }),
        "transferring" => Some(Fill::Part { color: GREEN, share }),
        "scanning" => {
            let cycle = (elapsed.as_secs_f32() / GLOW_CYCLE.as_secs_f32()).fract();
            Some(Fill::Glow { center: cycle * (1.0 + 2.0 * GLOW_REACH) - GLOW_REACH })
        }
        "failed" => Some(Fill::Part { color: RED, share: 1.0 }),
        "completed" if transfer.stats.failed_files > 0 => Some(Fill::Part { color: RED, share: 1.0 }),
        _ => None,
    }
}

/// Follows the transfers for as long as the app runs. Needs a thread of its own.
pub fn run(state: AppState) {
    let mut progress = match unsafe { Progress::new() } {
        Ok(progress) => progress,
        Err(e) => return log_engine(&format!("no progress on the taskbar: {e}")),
    };
    loop {
        tauri::async_runtime::block_on(state.transfer_claimed.notified());
        let since = Instant::now();
        loop {
            let busy = state.is_busy();
            let fill = fill_of(&state.transfer_state.blocking_lock(), since.elapsed());
            let windows = [copy_window::handle(), state.screens().details_handle()];
            unsafe { progress.show(fill, windows.into_iter().flatten()) };
            if !busy && fill.is_none() {
                break;
            }
            // Errors stay visible until the next transfer.
            std::thread::sleep(Duration::from_millis(match fill {
                Some(Fill::Glow { .. }) => 40,
                _ => 100,
            }));
        }
    }
}

struct Progress {
    taskbar: ITaskbarList3,
    automation: IUIAutomation,
    is_our_button: IUIAutomationCondition,
    /// Sees the icon in a button, which is not among the controls that searches find.
    walker: IUIAutomationTreeWalker,
    /// One per taskbar, as there is one on every screen.
    boxes: Vec<IconBox>,
    /// When a transfer without a box to fill began.
    missing_since: Option<Instant>,
    /// What the taskbar was told, for the windows it was told about.
    reported: Vec<(isize, Fill)>,
}

impl Progress {
    unsafe fn new() -> Result<Self> {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let taskbar: ITaskbarList3 = CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER)?;
        taskbar.HrInit()?;
        let automation: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
        let id = VARIANT::from(format!("Appid: {}", APP_ID.display()).as_str());
        let is_our_button = automation.CreatePropertyCondition(UIA_AutomationIdPropertyId, &id)?;
        let walker = automation.RawViewWalker()?;
        Ok(Self { taskbar, automation, is_our_button, walker, boxes: vec![], missing_since: None, reported: vec![] })
    }

    unsafe fn show(&mut self, fill: Option<Fill>, windows: impl Iterator<Item = isize>) {
        // Windows expects every thread with a window to do this.
        let mut message = MSG::default();
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            DispatchMessageW(&message);
        }

        let Some(fill) = fill else {
            self.boxes.clear();
            self.missing_since = None;
            return self.report(None, windows);
        };
        let bars = drawn_taskbars();
        self.boxes.retain(|b| bars.contains(&b.bar));
        for &bar in &bars {
            if !self.boxes.iter().any(|b| b.bar == bar) {
                self.boxes.push(IconBox::new(bar));
            }
        }
        let mut found = false;
        for b in &mut self.boxes {
            found |= b.show(fill, &self.automation, &self.is_our_button, &self.walker);
        }
        if found {
            self.missing_since = None;
        } else {
            self.missing_since.get_or_insert_with(Instant::now);
        }
        // The thin line is better than nothing where the box cannot be found.
        let lost = self.missing_since.is_some_and(|since| since.elapsed() > Duration::from_secs(3));
        self.report((bars.is_empty() || lost).then_some(fill), windows);
    }

    /// Leaves the drawing to the taskbar.
    unsafe fn report(&mut self, fill: Option<Fill>, windows: impl Iterator<Item = isize>) {
        if fill.is_none() && self.reported.is_empty() {
            return;
        }
        let next: Vec<_> = windows.filter_map(|window| Some((window, fill?))).collect();
        for &(window, _) in &self.reported {
            if !next.iter().any(|n| n.0 == window) {
                let _ = self.taskbar.SetProgressState(HWND(window as *mut _), TBPF_NOPROGRESS);
            }
        }
        for &(window, fill) in next.iter().filter(|n| !self.reported.contains(n)) {
            let window = HWND(window as *mut _);
            let _ = match fill {
                Fill::Glow { .. } => self.taskbar.SetProgressState(window, TBPF_INDETERMINATE),
                Fill::Part { color, share } => {
                    let state = match color {
                        GREEN => TBPF_NORMAL,
                        YELLOW => TBPF_PAUSED,
                        _ => TBPF_ERROR,
                    };
                    let _ = self.taskbar.SetProgressState(window, state);
                    self.taskbar.SetProgressValue(window, (share * 1000.0) as u64, 1000)
                }
            };
        }
        self.reported = next;
    }
}

/// The taskbars in the style of Windows 11, the main one first.
unsafe fn drawn_taskbars() -> Vec<isize> {
    let mut bars = vec![];
    for class in [w!("Shell_TrayWnd"), w!("Shell_SecondaryTrayWnd")] {
        let mut last = HWND::default();
        while let Ok(bar) = FindWindowExW(None, last, class, None) {
            if FindWindowExW(bar, None, w!("Windows.UI.Composition.DesktopWindowContentBridge"), None).is_ok() {
                bars.push(bar.0 as isize);
            }
            last = bar;
        }
    }
    bars
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Look {
    area: RECT,
    icon: Option<RECT>,
    radius: f32,
    fill: Fill,
}

/// The box around our icon on one taskbar.
struct IconBox {
    bar: isize,
    button: Option<IUIAutomationElement>,
    icon: Option<IUIAutomationElement>,
    found_at: Instant,
    next_search: Instant,
    pause: Duration,
    /// The window on top of the box.
    window: Option<HWND>,
    shown: Option<Look>,
}

impl IconBox {
    fn new(bar: isize) -> Self {
        let now = Instant::now();
        let pause = Duration::from_millis(100);
        Self { bar, button: None, icon: None, found_at: now, next_search: now, pause, window: None, shown: None }
    }

    /// False when there is no button of ours on this taskbar.
    unsafe fn show(
        &mut self,
        fill: Fill,
        automation: &IUIAutomation,
        is_our_button: &IUIAutomationCondition,
        walker: &IUIAutomationTreeWalker,
    ) -> bool {
        let bar = HWND(self.bar as *mut _);
        if self.button.is_none() && Instant::now() >= self.next_search {
            self.button = automation
                .ElementFromHandle(bar)
                .and_then(|bar| bar.FindFirst(TreeScope_Descendants, is_our_button))
                .ok();
            self.found_at = Instant::now();
            // A search keeps the taskbar busy for up to 0.1 s, and not every one shows our button.
            self.next_search = Instant::now() + self.pause;
            self.pause = (self.pause * 2).min(Duration::from_secs(5));
        }
        // The button moves whenever another program opens or closes.
        let Some(area) = self.button.as_ref().and_then(|button| place(button)) else {
            if self.button.take().is_some() {
                self.icon = None;
                self.next_search = Instant::now();
                self.pause = Duration::from_millis(100);
            }
            self.hide();
            return false;
        };
        if self.icon.is_none() {
            self.icon = self.button.as_ref().and_then(|button| icon_in(button, walker));
        }
        let icon = self.icon.as_ref().and_then(|icon| place(icon));
        // A new button is still invisible, its icon comes a moment later.
        if icon.is_none() && self.found_at.elapsed() < Duration::from_secs(2) {
            return true;
        }

        let scale = GetDpiForWindow(bar) as f32 / 96.0;
        let look = Look { area: visible_part(area, scale), icon, radius: 4.0 * scale, fill };
        // Something else covers the taskbar, such as a video on the whole screen.
        let center = POINT { x: (look.area.left + look.area.right) / 2, y: (look.area.top + look.area.bottom) / 2 };
        if GetAncestor(WindowFromPoint(center), GA_ROOT) != bar {
            self.hide();
            return true;
        }
        if self.shown != Some(look) {
            match self.draw(&look) {
                Ok(()) => self.shown = Some(look),
                Err(e) => {
                    log_engine(&format!("taskbar progress could not be drawn: {e}"));
                    return false;
                }
            }
        }
        // The taskbar comes to the front when it is clicked.
        if let Some(window) = self.window.filter(|&window| !is_above(window, bar)) {
            let _ = SetWindowPos(window, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
        true
    }

    unsafe fn hide(&mut self) {
        if let (Some(window), Some(_)) = (self.window, self.shown.take()) {
            let _ = ShowWindow(window, SW_HIDE);
        }
    }

    unsafe fn draw(&mut self, look: &Look) -> Result<()> {
        let window = match self.window {
            Some(window) => window,
            None => {
                let style = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST;
                let window = CreateWindowExW(style, w!("Static"), None, WS_POPUP, 0, 0, 0, 0, None, None, None, None)?;
                *self.window.insert(window)
            }
        };
        let size = SIZE { cx: look.area.right - look.area.left, cy: look.area.bottom - look.area.top };
        let pixels = paint(look, size.cx, size.cy);

        let format = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size.cx,
                biHeight: -size.cy, // the first line is the top one
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let canvas = CreateCompatibleDC(None);
        let mut bits = std::ptr::null_mut();
        let drawn = CreateDIBSection(canvas, &format, DIB_RGB_COLORS, &mut bits, HANDLE::default(), 0).and_then(|bitmap| {
            std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast(), pixels.len());
            let before = SelectObject(canvas, bitmap);
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
                ..Default::default()
            };
            let result = UpdateLayeredWindow(
                window,
                None,
                Some(&POINT { x: look.area.left, y: look.area.top }),
                Some(&size),
                canvas,
                Some(&POINT::default()),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            SelectObject(canvas, before);
            let _ = DeleteObject(bitmap);
            result
        });
        let _ = DeleteDC(canvas);
        drawn?;
        let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
        Ok(())
    }
}

impl Drop for IconBox {
    fn drop(&mut self) {
        if let Some(window) = self.window {
            let _ = unsafe { DestroyWindow(window) };
        }
    }
}

unsafe fn icon_in(button: &IUIAutomationElement, walker: &IUIAutomationTreeWalker) -> Option<IUIAutomationElement> {
    let mut child = walker.GetFirstChildElement(button).ok()?;
    while child.CurrentControlType().ok()? != UIA_ImageControlTypeId {
        child = walker.GetNextSiblingElement(&child).ok()?;
    }
    Some(child)
}

/// Where something on the taskbar is, if it still exists.
unsafe fn place(element: &IUIAutomationElement) -> Option<RECT> {
    element.CurrentBoundingRectangle().ok().filter(|r| r.right > r.left && r.bottom > r.top)
}

unsafe fn is_above(window: HWND, other: HWND) -> bool {
    let mut next = GetWindow(other, GW_HWNDPREV);
    while let Ok(above) = next {
        if above == window {
            return true;
        }
        next = GetWindow(above, GW_HWNDPREV);
    }
    false
}

/// The box Windows 11 draws is smaller than the button that reacts to the mouse.
fn visible_part(button: RECT, scale: f32) -> RECT {
    let (x, y) = (2.0 * scale, 4.0 * scale);
    RECT {
        left: (button.left as f32 + x).round() as i32,
        top: (button.top as f32 + y).round() as i32,
        right: (button.right as f32 - x).round() as i32,
        bottom: (button.bottom as f32 - y).round() as i32,
    }
}

/// The colour lies behind the icon: where the icon is, the picture is see-through. Blue, green,
/// red and opacity per pixel, the colours already multiplied by the opacity.
fn paint(look: &Look, width: i32, height: i32) -> Vec<u8> {
    let color = match look.fill {
        Fill::Part { color, .. } => color,
        Fill::Glow { .. } => GREEN,
    };
    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let strength = match look.fill {
                Fill::Part { share, .. } => (share * width as f32 - x as f32).clamp(0.0, 1.0),
                Fill::Glow { center } => {
                    (1.0 - ((x as f32 + 0.5) / width as f32 - center).abs() / GLOW_REACH).max(0.0)
                }
            };
            let icon = look.icon.map_or(0.0, |icon| icon_at(icon, look.area.left + x, look.area.top + y));
            let opacity = OPACITY * strength * inside_corner(x, y, width, height, look.radius) * (1.0 - icon);
            let [r, g, b] = color.map(|channel| (f32::from(channel) * opacity).round() as u8);
            pixels.extend([b, g, r, (255.0 * opacity).round() as u8]);
        }
    }
    pixels
}

/// How much of the pixel is inside the rounded box, 0 to 1.
fn inside_corner(x: i32, y: i32, width: i32, height: i32, radius: f32) -> f32 {
    let beyond = |at: i32, size: i32| {
        let at = at as f32 + 0.5;
        (radius - at).max(at - (size as f32 - radius)).max(0.0)
    };
    (radius + 0.5 - beyond(x, width).hypot(beyond(y, height))).clamp(0.0, 1.0)
}

/// How much of the pixel the icon covers, 0 to 1.
fn icon_at(icon: RECT, x: i32, y: i32) -> f32 {
    const POINTS: [f32; 2] = [0.25, 0.75];
    let logo = |at: f32, from: i32, to: i32, size: u32| {
        let position = (at - from as f32) / (to - from) as f32 * size as f32;
        (0.0..size as f32).contains(&position).then_some(position as usize)
    };
    let mut sum = 0.0;
    for dx in POINTS {
        for dy in POINTS {
            let column = logo(x as f32 + dx, icon.left, icon.right, LOGO.width());
            let row = logo(y as f32 + dy, icon.top, icon.bottom, LOGO.height());
            if let (Some(column), Some(row)) = (column, row) {
                sum += f32::from(LOGO.rgba()[(row * LOGO.width() as usize + column) * 4 + 3]) / 255.0;
            }
        }
    }
    sum / 4.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transfer(status: &str, percent: f32, failed: usize) -> CurrentTransferState {
        let mut transfer = CurrentTransferState { status: status.into(), ..Default::default() };
        transfer.stats.overall_percentage = percent;
        transfer.stats.failed_files = failed;
        transfer
    }

    #[test]
    fn colour_and_amount_follow_the_transfer() {
        let fill = |status, percent, failed| fill_of(&transfer(status, percent, failed), Duration::ZERO);
        let part = |color, share| Some(Fill::Part { color, share });
        assert_eq!(fill("transferring", 50.0, 0), part(GREEN, 0.5));
        assert_eq!(fill("transferring", 0.0, 0), part(GREEN, 0.05));
        assert_eq!(fill("paused", 100.0, 0), part(YELLOW, 1.0));
        assert_eq!(fill("completed", 100.0, 1), part(RED, 1.0));
        assert_eq!(fill("failed", 10.0, 0), part(RED, 1.0));
        assert_eq!(fill("completed", 100.0, 0), None);
        assert_eq!(fill("canceled", 40.0, 0), None);
        assert_eq!(fill("idle", 0.0, 0), None);
    }

    #[test]
    fn a_light_crosses_the_box_while_the_size_is_unknown() {
        let at = |ms| match fill_of(&transfer("scanning", 0.0, 0), Duration::from_millis(ms)) {
            Some(Fill::Glow { center }) => (center * 100.0).round(),
            other => panic!("{other:?}"),
        };
        assert_eq!((at(0), at(750), at(1500)), (-40.0, 50.0, -40.0));
    }

    /// The box measured on a screen at 125 %: button 1334,1380 55x60, icon 30x30 in its middle.
    #[test]
    fn colour_fills_the_box_but_not_the_icon() {
        let button = RECT { left: 1334, top: 1380, right: 1389, bottom: 1440 };
        let area = visible_part(button, 1.25);
        assert_eq!(area, RECT { left: 1337, top: 1385, right: 1387, bottom: 1435 });

        let icon = Some(RECT { left: 1347, top: 1395, right: 1377, bottom: 1425 });
        let look = Look { area, icon, radius: 5.0, fill: Fill::Part { color: GREEN, share: 0.5 } };
        let pixels = paint(&look, 50, 50);
        let at = |x: usize, y: usize| <[u8; 4]>::try_from(&pixels[(y * 50 + x) * 4..][..4]).unwrap();
        let green = [34, 97, 0, 115];
        assert_eq!((at(1, 25), at(24, 3), at(24, 46)), (green, green, green));
        assert_eq!((at(25, 3), at(48, 25)), ([0; 4], [0; 4])); // not finished yet
        assert_eq!(at(20, 25), [0; 4]); // the icon
        assert_eq!(at(0, 0), [0; 4]); // the rounded corner
    }
}
