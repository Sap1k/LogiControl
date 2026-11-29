// SPDX-License-Identifier: GPL-3.0-or-later

//! Restoring the window placement: pure clamping against the monitors' work
//! areas (physical pixels), plus the Win32 monitor enumeration.

use crate::prefs::WindowPlacement;

/// A rectangle in physical pixels.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    fn right(&self) -> i64 {
        i64::from(self.x) + i64::from(self.width)
    }
    fn bottom(&self) -> i64 {
        i64::from(self.y) + i64::from(self.height)
    }
    fn overlap(&self, other: &Rect) -> i64 {
        let w = self.right().min(other.right()) - i64::from(self.x.max(other.x));
        let h = self.bottom().min(other.bottom()) - i64::from(self.y.max(other.y));
        if w > 0 && h > 0 { w * h } else { 0 }
    }
}

/// The saved rectangle moved and shrunk so it lies inside the work area it
/// overlaps most (or the first, primary, work area when it overlaps none).
/// `None` when nothing was saved or there are no monitors: the system
/// chooses. `minimum` is the smallest size kept (the window's minimum).
pub fn restore(saved: &WindowPlacement, work_areas: &[Rect], minimum: (u32, u32)) -> Option<Rect> {
    let (x, y, width, height) = (saved.x?, saved.y?, saved.width?, saved.height?);
    let wanted = Rect {
        x,
        y,
        width,
        height,
    };
    let area = work_areas
        .iter()
        .max_by_key(|a| a.overlap(&wanted))
        .filter(|a| a.overlap(&wanted) > 0)
        .or_else(|| work_areas.first())?;
    let width = width.clamp(minimum.0.min(area.width), area.width);
    let height = height.clamp(minimum.1.min(area.height), area.height);
    let max_x = area.right() - i64::from(width);
    let max_y = area.bottom() - i64::from(height);
    let x = i64::from(x).clamp(i64::from(area.x), max_x);
    let y = i64::from(y).clamp(i64::from(area.y), max_y);
    Some(Rect {
        x: i32::try_from(x).ok()?,
        y: i32::try_from(y).ok()?,
        width,
        height,
    })
}

/// The work areas of all monitors, primary first.
pub fn work_areas() -> Vec<Rect> {
    use windows::Win32::Foundation::{LPARAM, RECT};
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
    };
    use windows::core::BOOL;

    const MONITORINFOF_PRIMARY: u32 = 1;

    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _: HDC,
        _: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `monitor` comes from EnumDisplayMonitors; `info` is a
        // properly sized MONITORINFO. `data` is the `&mut Vec` passed below,
        // alive for the whole enumeration.
        unsafe {
            if GetMonitorInfoW(monitor, &mut info).as_bool() {
                let list = &mut *(data.0 as *mut Vec<(bool, Rect)>);
                let r = info.rcWork;
                list.push((
                    info.dwFlags & MONITORINFOF_PRIMARY != 0,
                    Rect {
                        x: r.left,
                        y: r.top,
                        width: u32::try_from(r.right - r.left).unwrap_or(0),
                        height: u32::try_from(r.bottom - r.top).unwrap_or(0),
                    },
                ));
            }
        }
        BOOL(1)
    }

    let mut list: Vec<(bool, Rect)> = Vec::new();
    // SAFETY: the callback only runs during this call and writes to `list`.
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut list as *mut Vec<(bool, Rect)> as isize),
        );
    }
    list.sort_by_key(|(primary, _)| !*primary);
    list.into_iter().map(|(_, r)| r).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRIMARY: Rect = Rect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1040,
    };
    const LEFT: Rect = Rect {
        x: -1280,
        y: 200,
        width: 1280,
        height: 984,
    };

    fn saved(x: i32, y: i32, w: u32, h: u32) -> WindowPlacement {
        WindowPlacement {
            x: Some(x),
            y: Some(y),
            width: Some(w),
            height: Some(h),
            maximized: false,
        }
    }

    #[test]
    fn inside_placement_is_kept() {
        let r = restore(&saved(100, 50, 1120, 780), &[PRIMARY, LEFT], (820, 560)).unwrap();
        assert_eq!(
            r,
            Rect {
                x: 100,
                y: 50,
                width: 1120,
                height: 780
            }
        );
    }

    #[test]
    fn placement_on_a_removed_monitor_moves_to_the_primary() {
        let r = restore(&saved(3000, 100, 1120, 780), &[PRIMARY], (820, 560)).unwrap();
        assert_eq!(r.x, 1920 - 1120);
        assert_eq!(r.y, 100);
    }

    #[test]
    fn placement_on_the_left_monitor_stays_there_and_is_clamped() {
        let r = restore(&saved(-1400, 150, 1120, 780), &[PRIMARY, LEFT], (820, 560)).unwrap();
        assert_eq!((r.x, r.y), (-1280, 200));
    }

    #[test]
    fn oversized_placement_shrinks_to_the_work_area() {
        let small = Rect {
            x: 0,
            y: 0,
            width: 1024,
            height: 728,
        };
        let r = restore(&saved(0, 0, 3000, 2000), &[small], (820, 560)).unwrap();
        assert_eq!((r.width, r.height), (1024, 728));
        let tiny = Rect {
            x: 0,
            y: 0,
            width: 800,
            height: 500,
        };
        let r = restore(&saved(0, 0, 1120, 780), &[tiny], (820, 560)).unwrap();
        assert_eq!((r.width, r.height), (800, 500));
    }

    #[test]
    fn nothing_saved_or_no_monitors_lets_the_system_choose() {
        assert_eq!(
            restore(&WindowPlacement::default(), &[PRIMARY], (1, 1)),
            None
        );
        assert_eq!(restore(&saved(0, 0, 100, 100), &[], (1, 1)), None);
    }
}
