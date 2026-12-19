use std::{ffi::c_void, ptr::NonNull, slice, sync::OnceLock};

use windows::{
    Win32::{
        Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, BitBlt, CreateCompatibleDC,
            CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, EndPaint, GdiFlush, HBITMAP,
            HDC, HGDIOBJ, MapWindowPoints, PAINTSTRUCT, RDW_INVALIDATE, RDW_NOERASE, RDW_UPDATENOW,
            RedrawWindow, SRCCOPY, SelectObject,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::*,
    },
    core::{Error, PCWSTR, w},
};

use crate::crossfade::{FadeOverlay, Frame};

const CLASS: PCWSTR = w!("WallsetDesktopCrossfade");
// Private Explorer message used to prepare the desktop wallpaper layer.
const RAISE_DESKTOP: u32 = 0x052c;
const PAINT_FAILED: WINDOW_LONG_PTR_INDEX = WINDOW_LONG_PTR_INDEX(0);

pub struct DesktopOverlay {
    window: HWND,
    host: DesktopHost,
    rect: RECT,
    dib: Bitmap,
    visible: bool,
}

#[derive(Clone, Copy)]
struct DesktopHost {
    parent: HWND,
    icons: Option<HWND>,
    wallpaper: HWND,
}

impl DesktopHost {
    fn find() -> Result<Self, String> {
        unsafe {
            let progman = FindWindowW(w!("Progman"), PCWSTR::null())
                .map_err(|_| "Explorer's desktop window is unavailable")?;

            // Explorer's private desktop placement differs for layered and older desktops.
            let raised =
                GetWindowLongW(progman, GWL_EXSTYLE) as u32 & WS_EX_NOREDIRECTIONBITMAP.0 != 0;
            let child = |parent, class| FindWindowExW(Some(parent), None, class, PCWSTR::null());
            if !raised || child(progman, w!("WorkerW")).is_err() {
                SendMessageTimeoutW(
                    progman,
                    RAISE_DESKTOP,
                    WPARAM(0xD),
                    LPARAM(0x1),
                    SMTO_ABORTIFHUNG,
                    200,
                    None,
                );
            }

            if raised {
                let icons = child(progman, w!("SHELLDLL_DefView"))
                    .map_err(|_| "Explorer's desktop icon window is unavailable")?;
                let wallpaper = child(progman, w!("WorkerW"))
                    .map_err(|_| "Explorer's wallpaper layer is unavailable")?;
                if !is_above(icons, wallpaper) {
                    return Err("Explorer's wallpaper layer is above the desktop icons".into());
                }
                Ok(Self {
                    parent: progman,
                    icons: Some(icons),
                    wallpaper,
                })
            } else {
                let mut top = GetTopWindow(None);
                while let Ok(window) = top {
                    if child(window, w!("SHELLDLL_DefView")).is_ok() {
                        let wallpaper =
                            FindWindowExW(None, Some(window), w!("WorkerW"), PCWSTR::null())
                                .map_err(|_| "Explorer's wallpaper layer is unavailable")?;
                        if child(wallpaper, w!("SHELLDLL_DefView")).is_ok() {
                            return Err("Explorer's wallpaper layer contains desktop icons".into());
                        }
                        return Ok(Self {
                            parent: wallpaper,
                            icons: None,
                            wallpaper,
                        });
                    }
                    top = GetWindow(window, GW_HWNDNEXT);
                }
                Err("Explorer's desktop icon window is unavailable".into())
            }
        }
    }

    fn contains(self, window: HWND) -> bool {
        unsafe {
            IsWindow(Some(self.wallpaper)).as_bool()
                && GetAncestor(window, GA_PARENT) == self.parent
                && self
                    .icons
                    .is_none_or(|icons| is_above(icons, window) && is_above(window, self.wallpaper))
        }
    }
}

fn is_above(upper: HWND, lower: HWND) -> bool {
    unsafe {
        let mut next = GetWindow(upper, GW_HWNDNEXT);
        while let Ok(window) = next {
            if window == lower {
                return true;
            }
            next = GetWindow(window, GW_HWNDNEXT);
        }
    }
    false
}

impl DesktopOverlay {
    pub fn new(rect: RECT) -> Result<Self, String> {
        let host = DesktopHost::find()?;
        let instance = window_class()
            .map_err(|error| format!("Cannot register the crossfade window class: {error}"))?;
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        let dib = Bitmap::new(width, height)
            .map_err(|error| format!("Cannot allocate the crossfade bitmap: {error}"))?;
        let mut origin = [POINT {
            x: rect.left,
            y: rect.top,
        }];
        unsafe {
            MapWindowPoints(None, Some(host.parent), &mut origin);
        }

        let window = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                CLASS,
                PCWSTR::null(),
                WS_POPUP,
                rect.left,
                rect.top,
                width,
                height,
                None,
                None,
                Some(instance),
                None,
            )
        }
        .map_err(|error| format!("Cannot create the crossfade window: {error}"))?;
        let overlay = Self {
            window,
            host,
            rect,
            dib,
            visible: false,
        };
        unsafe {
            // Create the HWND on Wallset's thread before attaching it to Explorer.
            SetWindowLongW(window, GWL_STYLE, WS_CHILD.0 as i32);
            let attached = SetParent(window, Some(host.parent));
            if GetAncestor(window, GA_PARENT) != host.parent {
                return Err(format!(
                    "Cannot attach the crossfade window to Explorer: {}",
                    attached.err().unwrap_or_else(Error::from_thread)
                ));
            }
            SetWindowPos(
                window,
                Some(host.icons.unwrap_or(HWND_TOP)),
                origin[0].x,
                origin[0].y,
                width,
                height,
                SWP_NOACTIVATE | SWP_FRAMECHANGED,
            )
        }
        .map_err(|error| format!("Cannot position the crossfade window: {error}"))?;
        overlay.check_placement()?;
        unsafe {
            SetLayeredWindowAttributes(window, COLORREF(0), 255, LWA_ALPHA)
                .map_err(|error| format!("Cannot set the crossfade window opacity: {error}"))?;
            // WM_PAINT borrows the DC on this thread. DesktopOverlay destroys the window
            // before Bitmap releases the DC and its selected DIB.
            SetWindowLongPtrW(window, GWLP_USERDATA, overlay.dib.dc.0 as isize);
        }
        Ok(overlay)
    }

    fn check_placement(&self) -> Result<(), String> {
        if !self.host.contains(self.window)
            || (self.visible && !unsafe { IsWindowVisible(self.window) }.as_bool())
        {
            return Err("Explorer's desktop layout changed".into());
        }
        let mut actual = RECT::default();
        unsafe { GetWindowRect(self.window, &mut actual) }
            .map_err(|error| format!("Cannot read the crossfade window rectangle: {error}"))?;
        if actual != self.rect {
            return Err("The crossfade window does not match the monitor rectangle".into());
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn accepts_input_at(&self, x: i32, y: i32) -> bool {
        unsafe { WindowFromPoint(POINT { x, y }) == self.window }
    }
}

impl FadeOverlay for DesktopOverlay {
    fn present(&mut self, frame: Frame<'_>) -> Result<(), String> {
        self.check_placement()?;
        if frame.dimensions()
            != (
                (self.rect.right - self.rect.left) as u32,
                (self.rect.bottom - self.rect.top) as u32,
            )
        {
            return Err("The crossfade frame does not match the monitor rectangle".into());
        }

        // SAFETY: Bitmap owns an initialized 32-bit DIB with width * 4 bytes per row.
        // WM_PAINT flushes its GDI reads on this thread, and the slice is released
        // before any further window calls can dispatch a paint.
        let pixels = unsafe { slice::from_raw_parts_mut(self.dib.pixels.as_ptr(), self.dib.len) };
        frame.draw_bgra(pixels);
        unsafe {
            SetWindowLongPtrW(self.window, PAINT_FAILED, 0);
            if !self.visible {
                SetWindowPos(
                    self.window,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOSIZE | SWP_NOMOVE | SWP_SHOWWINDOW,
                )
                .map_err(|error| format!("Cannot show the crossfade window: {error}"))?;
                self.visible = true;
            }
            if !RedrawWindow(
                Some(self.window),
                None,
                None,
                RDW_INVALIDATE | RDW_UPDATENOW | RDW_NOERASE,
            )
            .as_bool()
                || GetWindowLongPtrW(self.window, PAINT_FAILED) != 0
            {
                return Err(format!(
                    "Cannot paint the crossfade window: {}",
                    Error::from_thread()
                ));
            }
        }
        Ok(())
    }
}

impl Drop for DesktopOverlay {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.window);
        }
    }
}

struct Bitmap {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    pixels: NonNull<u8>,
    len: usize,
}

impl Bitmap {
    fn new(width: i32, height: i32) -> Result<Self, String> {
        let Some(len) = (width > 0 && height > 0)
            .then(|| (width as usize).checked_mul(height as usize))
            .flatten()
            .and_then(|pixels| pixels.checked_mul(4))
            .filter(|&bytes| bytes <= isize::MAX as usize)
        else {
            return Err("The monitor has no usable wallpaper area".into());
        };

        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                return Err(Error::from_thread().to_string());
            }
            let mut bits: *mut c_void = std::ptr::null_mut();
            let bitmap = match CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
            {
                Ok(bitmap) => bitmap,
                Err(error) => {
                    let _ = DeleteDC(dc);
                    return Err(error.to_string());
                }
            };
            let Some(pixels) = NonNull::new(bits.cast::<u8>()) else {
                let _ = DeleteObject(HGDIOBJ(bitmap.0));
                let _ = DeleteDC(dc);
                return Err("Windows did not allocate a crossfade bitmap".into());
            };
            // SAFETY: CreateDIBSection allocated len writable bytes for this 32-bit
            // bitmap. Initialize them before selecting it into a DC or borrowing a slice.
            pixels.as_ptr().write_bytes(0, len);
            let previous = SelectObject(dc, HGDIOBJ(bitmap.0));
            if previous.is_invalid() {
                let error = Error::from_thread();
                let _ = DeleteObject(HGDIOBJ(bitmap.0));
                let _ = DeleteDC(dc);
                return Err(error.to_string());
            }
            Ok(Self {
                dc,
                bitmap,
                previous,
                pixels,
                len,
            })
        }
    }
}

impl Drop for Bitmap {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.previous);
            let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
            let _ = DeleteDC(self.dc);
        }
    }
}

fn window_class() -> Result<HINSTANCE, String> {
    static CLASS_REGISTERED: OnceLock<Result<(), String>> = OnceLock::new();
    let module = unsafe { GetModuleHandleW(PCWSTR::null()) }.map_err(|error| error.to_string())?;
    let instance = HINSTANCE(module.0);
    CLASS_REGISTERED
        .get_or_init(|| {
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                cbWndExtra: size_of::<isize>() as i32,
                hInstance: instance,
                lpszClassName: CLASS,
                ..Default::default()
            };
            if unsafe { RegisterClassW(&class) } == 0 {
                Err(Error::from_thread().to_string())
            } else {
                Ok(())
            }
        })
        .clone()?;
    Ok(instance)
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_PAINT => unsafe {
            let mut paint = PAINTSTRUCT::default();
            let target = BeginPaint(window, &mut paint);
            let source = HDC(GetWindowLongPtrW(window, GWLP_USERDATA) as *mut c_void);
            let area = paint.rcPaint;
            if !target.is_invalid()
                && !source.is_invalid()
                && area.right > area.left
                && area.bottom > area.top
            {
                let copied = BitBlt(
                    target,
                    area.left,
                    area.top,
                    area.right - area.left,
                    area.bottom - area.top,
                    Some(source),
                    area.left,
                    area.top,
                    SRCCOPY,
                );
                // Complete even a batched blit before the controller rewrites the DIB.
                let flushed = GdiFlush().as_bool();
                if copied.is_err() || !flushed {
                    SetWindowLongPtrW(window, PAINT_FAILED, 1);
                }
            }
            let _ = EndPaint(window, &paint);
            LRESULT(0)
        },
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}

pub fn dispatch_messages() {
    unsafe {
        let mut message = MSG::default();
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

#[cfg(test)]
pub(crate) fn desktop_pixel(x: i32, y: i32) -> [u8; 3] {
    use windows::Win32::Graphics::Gdi::{BitBlt, CAPTUREBLT, GetDC, GetPixel, ReleaseDC, SRCCOPY};

    let sample = Bitmap::new(1, 1).unwrap();
    unsafe {
        let desktop = GetDC(None);
        let copied = BitBlt(
            sample.dc,
            0,
            0,
            1,
            1,
            Some(desktop),
            x,
            y,
            SRCCOPY | CAPTUREBLT,
        );
        ReleaseDC(None, desktop);
        copied.unwrap();
        let [red, green, blue, _] = GetPixel(sample.dc, 0, 0).0.to_le_bytes();
        [red, green, blue]
    }
}
