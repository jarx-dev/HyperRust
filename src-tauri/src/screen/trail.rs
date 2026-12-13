//! Short-lived cursor marks in physical desktop pixels. Nothing is written alongside the MP4.
use std::collections::VecDeque;

const PULSE: u64 = 450;
const PAD: i32 = 44;

#[derive(Clone, Copy)]
struct Mark {
    x: i32,
    y: i32,
    ms: u64,
    // A stroke owns its starting point even after the preceding stroke fades.
    // None represents a button-down pulse at (x, y).
    from: Option<(i32, i32)>,
}

struct Trail {
    fade_ms: u64,
    marks: VecDeque<Mark>,
    last: Option<(i32, i32)>,
}

#[cfg(test)]
impl Default for Trail {
    fn default() -> Self {
        Self::new(700)
    }
}

impl Trail {
    fn new(fade_ms: u64) -> Self {
        Self { fade_ms, marks: VecDeque::new(), last: None }
    }

    fn click(&mut self, x: i32, y: i32, ms: u64) {
        self.marks.push_back(Mark {
            x,
            y,
            ms,
            from: None,
        });
    }

    fn sample(&mut self, x: i32, y: i32, ms: u64) {
        self.marks
            .retain(|p| ms - p.ms < if p.from.is_some() { self.fade_ms } else { PULSE });
        if let Some((mut px, mut py)) = self.last.replace((x, y)).filter(|&p| p != (x, y)) {
            // A single jump across a virtual desktop can exceed the bitmap budget.
            while !fits(
                x.abs_diff(px) + 2 * PAD as u32 + 1,
                y.abs_diff(py) + 2 * PAD as u32 + 1,
            ) {
                px += (x - px) / 2;
                py += (y - py) / 2;
            }
            self.marks.push_back(Mark {
                x,
                y,
                ms,
                from: Some((px, py)),
            });
        }
    }

    // One bounded motion bitmap plus a tiny independent bitmap per pulse.
    // Distance between clicks never affects memory use or the motion history.
    fn layers(&self) -> impl Iterator<Item = Trail> + '_ {
        let mut motion = Trail::new(self.fade_ms);
        motion
            .marks
            .extend(self.marks.iter().filter(|p| p.from.is_some()).copied());
        while let Some((_, _, w, h)) = motion.bounds() {
            if fits(w as u32, h as u32) {
                break;
            }
            motion.marks.pop_front();
        }
        let pulses = self
            .marks
            .iter()
            .rev()
            .filter(|p| p.from.is_none())
            .take(32)
            .map(|&p| Trail {
                fade_ms: self.fade_ms,
                marks: VecDeque::from([p]),
                last: None,
            });
        (!motion.marks.is_empty())
            .then_some(motion)
            .into_iter()
            .chain(pulses)
    }

    fn bounds(&self) -> Option<(i32, i32, i32, i32)> {
        let first = self.marks.front()?;
        let (mut l, mut t, mut r, mut b) = (first.x, first.y, first.x, first.y);
        for p in &self.marks {
            let (x, y) = p.from.unwrap_or((p.x, p.y));
            l = l.min(p.x).min(x);
            t = t.min(p.y).min(y);
            r = r.max(p.x).max(x);
            b = b.max(p.y).max(y);
        }
        Some((l - PAD, t - PAD, r - l + 2 * PAD + 1, b - t + 2 * PAD + 1))
    }

    // UpdateLayeredWindow expects premultiplied BGRA. Paint soft-edged
    // circles along the path, with a transparent centre for the click ring.
    fn draw(&self, ms: u64, left: i32, top: i32, width: i32, pixels: &mut [u32]) {
        let mut circle = |x: i32, y: i32, radius: f32, ring: bool, opacity: f32| {
            let extent = radius.ceil() as i32;
            for dy in -extent..=extent {
                for dx in -extent..=extent {
                    let edge = radius - ((dx * dx + dy * dy) as f32).sqrt();
                    let coverage = if ring { edge.min(6.0 - edge) } else { edge };
                    let a = (opacity * coverage.clamp(0.0, 1.0) * 245.0) as u32;
                    let index = (y + dy - top) * width + x + dx - left;
                    let pixel = &mut pixels[index as usize];
                    *pixel = (*pixel).max(a << 24 | a << 16 | (a / 12) << 8 | (a / 8));
                }
            }
        };
        for p in &self.marks {
            let age = ms - p.ms;
            if let Some((px, py)) = p.from {
                let (dx, dy) = (p.x - px, p.y - py);
                let steps = dx.abs().max(dy.abs());
                let fade = 1.0 - age as f32 / self.fade_ms as f32;
                for i in 0..=steps {
                    let f = i as f32 / steps as f32;
                    circle(
                        px + (dx as f32 * f).round() as i32,
                        py + (dy as f32 * f).round() as i32,
                        2.0 + 4.0 * fade,
                        false,
                        fade,
                    );
                }
            } else if age < PULSE {
                let t = age as f32 / PULSE as f32;
                circle(p.x, p.y, 15.0 + 26.0 * t, true, 1.0 - t * t);
            }
        }
    }
}

fn fits(w: u32, h: u32) -> bool {
    u64::from(w) * u64::from(h) <= 2_097_152
}

#[cfg(windows)]
pub(super) fn start(
    ready: tokio::sync::oneshot::Sender<()>,
    fade_ms: u64,
) -> (
    std::sync::mpsc::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
) {
    let (tx, rx) = std::sync::mpsc::channel();
    let (done, finished) = tokio::sync::oneshot::channel();
    if let Err(e) = std::thread::Builder::new()
        .name("cursor-trail".into())
        .spawn(move || {
            if let Err(e) = platform::run(rx, ready, fade_ms) {
                tracing::warn!("Nie udało się wyświetlić smugi kursora: {e}");
            }
            let _ = done.send(());
        })
    {
        tracing::warn!("Nie udało się uruchomić smugi kursora: {e}");
    }
    (tx, finished)
}

#[cfg(windows)]
mod platform {
    use super::Trail;
    use std::io::{Error, Result};
    use std::ptr::{null, null_mut};
    use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::*;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    thread_local! {
        static CLICKS: std::cell::OnceCell<mpsc::SyncSender<(POINT, Instant)>> = const { std::cell::OnceCell::new() };
    }

    unsafe extern "system" fn mouse(code: i32, msg: WPARAM, data: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32
            && matches!(msg as u32, WM_LBUTTONDOWN | WM_MBUTTONDOWN | WM_RBUTTONDOWN)
        {
            // WH_MOUSE_LL provides the physical position at button-down, even
            // for a touchpad tap completed between two rendered frames.
            let point = (*(data as *const MSLLHOOKSTRUCT)).pt;
            CLICKS.with(|slot| {
                if let Some(tx) = slot.get() {
                    let _ = tx.try_send((point, Instant::now()));
                }
            });
        }
        CallNextHookEx(null_mut(), code, msg, data)
    }

    // Keep the low-level hook responsive even while GDI paints a large bitmap.
    fn clicks(
        tx: mpsc::SyncSender<(POINT, Instant)>,
        shutdown: Receiver<()>,
        ready: tokio::sync::oneshot::Sender<()>,
    ) {
        CLICKS.with(|slot| {
            let _ = slot.set(tx);
        });
        unsafe {
            let hook = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse), GetModuleHandleW(null()), 0);
            if hook.is_null() {
                tracing::warn!(
                    "Nie udało się włączyć wyróżniania kliknięć: {}",
                    Error::last_os_error()
                );
                return;
            }
            let _ = ready.send(());
            let mut msg = MSG::default();
            while matches!(shutdown.try_recv(), Err(TryRecvError::Empty)) {
                MsgWaitForMultipleObjectsEx(0, null(), 16, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
                while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    DispatchMessageW(&msg);
                }
            }
            UnhookWindowsHookEx(hook);
        }
    }

    pub(super) fn run(stop: Receiver<()>, ready: tokio::sync::oneshot::Sender<()>, fade_ms: u64) -> Result<()> {
        let start = Instant::now();
        let (tx, rx) = mpsc::sync_channel(64);
        std::thread::scope(|scope| {
            let (shutdown, quit) = mpsc::channel();
            std::thread::Builder::new()
                .name("cursor-clicks".into())
                .spawn_scoped(scope, move || clicks(tx, quit, ready))?;
            let result = render(stop, rx, start, fade_ms);
            drop(shutdown);
            result
        })
    }

    struct Layer(HWND);

    impl Drop for Layer {
        fn drop(&mut self) {
            unsafe {
                DestroyWindow(self.0);
            }
        }
    }

    fn create_layer() -> Result<Layer> {
        // This thread owns the popup and pumps its messages. WS_EX_TRANSPARENT
        // on a layered window passes hit tests through even on painted pixels.
        unsafe {
            let window = CreateWindowExW(
                WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOOLWINDOW
                    | WS_EX_TOPMOST,
                windows_sys::w!("STATIC"),
                null(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                null_mut(),
                null_mut(),
                null_mut(),
                null(),
            );
            if window.is_null() {
                return Err(Error::last_os_error());
            }
            Ok(Layer(window))
        }
    }

    fn render(
        stop: Receiver<()>,
        clicks: Receiver<(POINT, Instant)>,
        start: Instant,
        fade_ms: u64,
    ) -> Result<()> {
        unsafe {
            let mut trail = Trail::new(fade_ms);
            let mut windows = Vec::new();
            let mut msg = MSG::default();
            while let Err(RecvTimeoutError::Timeout) = stop.recv_timeout(Duration::from_millis(16))
            {
                while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    DispatchMessageW(&msg);
                }
                let mut pos = POINT::default();
                if GetCursorPos(&mut pos) != 0 {
                    let ms = start.elapsed().as_millis() as u64;
                    trail.sample(pos.x, pos.y, ms);
                    for (point, at) in clicks.try_iter().take(64) {
                        let at = (at.duration_since(start).as_millis() as u64).min(ms);
                        if ms - at < super::PULSE {
                            trail.click(point.x, point.y, at);
                        }
                    }
                    let mut count = 0;
                    for layer in trail.layers() {
                        let Some((x, y, w, h)) = layer.bounds() else {
                            continue;
                        };
                        let new = count == windows.len();
                        if new {
                            windows.push(create_layer()?);
                        }
                        let window = windows[count].0;
                        count += 1;
                        paint(
                            window,
                            &layer,
                            ms,
                            POINT { x, y },
                            SIZE { cx: w, cy: h },
                            &stop,
                        )?;
                        if !matches!(stop.try_recv(), Err(TryRecvError::Empty)) {
                            return Ok(());
                        }
                        if new {
                            ShowWindow(window, SW_SHOWNOACTIVATE);
                        }
                    }
                    windows.truncate(count);
                } else {
                    trail = Trail::new(fade_ms);
                    clicks.try_iter().take(64).for_each(drop);
                    windows.clear();
                }
            }
        }
        Ok(())
    }

    unsafe fn paint(
        window: HWND,
        trail: &Trail,
        ms: u64,
        pos: POINT,
        size: SIZE,
        stop: &Receiver<()>,
    ) -> Result<()> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size.cx,
                biHeight: -size.cy,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        let dc = CreateCompatibleDC(null_mut());
        if dc.is_null() {
            return Err(Error::last_os_error());
        }
        let mut bits = null_mut();
        let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bitmap.is_null() {
            let error = Error::last_os_error();
            DeleteDC(dc);
            return Err(error);
        }
        // A 32-bit DIB has exactly one DWORD per pixel, with no row padding.
        // Initialize it before borrowing its storage as a Rust slice.
        let len = (size.cx * size.cy) as usize;
        bits.cast::<u32>().write_bytes(0, len);
        let pixels = std::slice::from_raw_parts_mut(bits.cast::<u32>(), len);
        trail.draw(ms, pos.x, pos.y, size.cx, pixels);
        if !matches!(stop.try_recv(), Err(TryRecvError::Empty)) {
            DeleteDC(dc);
            DeleteObject(bitmap);
            return Ok(());
        }
        if SelectObject(dc, bitmap).is_null() {
            let error = Error::last_os_error();
            DeleteDC(dc);
            DeleteObject(bitmap);
            return Err(error);
        }
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let ok = UpdateLayeredWindow(
            window,
            null_mut(),
            &pos,
            &size,
            dc,
            &POINT::default(),
            0,
            &blend,
            ULW_ALPHA,
        );
        let error = (ok == 0).then(Error::last_os_error);
        // Deleting this private DC deselects its bitmap.
        DeleteDC(dc);
        DeleteObject(bitmap);
        error.map_or(Ok(()), Err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(trail: &Trail, ms: u64, x: i32, y: i32) -> u32 {
        trail
            .layers()
            .map(|layer| {
                let (l, t, w, h) = layer.bounds().unwrap();
                assert!(fits(w as u32, h as u32));
                if !(l..l + w).contains(&x) || !(t..t + h).contains(&y) {
                    return 0;
                }
                let mut pixels = vec![0; (w * h) as usize];
                layer.draw(ms, l, t, w, &mut pixels);
                pixels[((y - t) * w + x - l) as usize]
            })
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn duration_controls_stroke_opacity_and_expiry_but_not_clicks() {
        for duration in [200, 700, 2000] {
            let mut trail = Trail::new(duration);
            trail.sample(0, 0, 0);
            trail.sample(50, 0, 10);
            trail.click(150, 0, 10);
            let half = 10 + duration / 2;
            trail.sample(50, 0, half);
            assert_eq!(pixel(&trail, half, 25, 0) >> 24, 122);
            assert_eq!(trail.layers().count(), if duration / 2 < PULSE { 2 } else { 1 });
            trail.sample(50, 0, 10 + duration);
            assert_eq!(pixel(&trail, 10 + duration, 25, 0), 0);
            assert_eq!(trail.layers().count(), usize::from(duration < PULSE));
        }
    }

    #[test]
    fn motion_crosses_negative_coordinates_and_fades_while_idle() {
        let mut trail = Trail::default();
        trail.sample(-50, -10, 0);
        trail.sample(50, -10, 20);
        let red = pixel(&trail, 20, 0, -10);
        assert!(red >> 24 > 220 && (red >> 16) & 255 > 220);
        assert!(pixel(&trail, 370, 0, -10) < red);
        trail.sample(50, -10, 720);
        assert!(trail.bounds().is_none());
    }

    #[test]
    fn new_motion_after_a_pause_keeps_its_own_start_until_it_fades() {
        let mut trail = Trail::default();
        trail.sample(0, 0, 0);
        trail.sample(40, 0, 20);
        trail.sample(80, 0, 690);
        trail.sample(80, 0, 720);
        assert_ne!(pixel(&trail, 720, 60, 0), 0);
        trail.sample(80, 0, 1390);
        assert!(trail.bounds().is_none());
    }

    #[test]
    fn large_jump_keeps_recent_motion_and_click_within_budget() {
        let mut trail = Trail::default();
        trail.sample(-3840, 0, 0);
        trail.sample(0, 2159, 20);
        trail.click(0, 2159, 20);
        let (_, _, w, h) = trail.bounds().unwrap();
        assert!(fits(w as u32, h as u32));
        assert_ne!(pixel(&trail, 20, -8, 2155), 0);
        assert_ne!(pixel(&trail, 20, 12, 2159), 0);
    }

    #[test]
    fn a_click_survives_a_large_move_in_either_delivery_order() {
        for late in [false, true] {
            let mut trail = Trail::default();
            trail.sample(100, 100, 0);
            if !late {
                trail.click(100, 100, 10);
            }
            trail.sample(2100, 1200, 26);
            if late {
                trail.click(100, 100, 10);
            }
            trail.sample(2100, 1200, 77);
            assert_ne!(pixel(&trail, 77, 116, 100), 0);
        }
    }

    #[test]
    fn distant_clicks_and_local_motion_are_visible_in_the_same_frame() {
        let mut trail = Trail::default();
        trail.click(100, 100, 0);
        trail.click(2100, 1200, 8);
        trail.sample(2100, 1200, 16);
        trail.sample(2140, 1200, 32);
        assert_ne!(pixel(&trail, 67, 116, 100), 0);
        assert_ne!(pixel(&trail, 67, 2100, 1216), 0);
        assert_ne!(pixel(&trail, 67, 2130, 1200), 0);
    }

    #[test]
    fn two_presses_between_samples_keep_both_positions() {
        let mut trail = Trail::default();
        trail.sample(0, 0, 0);
        trail.click(10, 0, 2);
        trail.click(110, 0, 7);
        trail.sample(0, 0, 16);
        assert_eq!(trail.marks.len(), 2);
        assert_ne!(pixel(&trail, 16, 22, 0), 0);
        assert_ne!(pixel(&trail, 16, 122, 0), 0);
    }

    #[test]
    fn one_press_pulses_once_and_leaves_the_target_clear() {
        let mut trail = Trail::default();
        trail.sample(0, 0, 0);
        trail.click(0, 0, 10);
        trail.sample(0, 0, 110);
        assert_eq!(trail.marks.len(), 1);
        assert_eq!(pixel(&trail, 10, 0, 0), 0);
        assert_ne!(pixel(&trail, 10, 12, 0), 0);
        assert_ne!(pixel(&trail, 235, 25, 0), 0);
        assert_eq!(pixel(&trail, 460, 38, 0), 0);
    }
}
