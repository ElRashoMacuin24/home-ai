//! One-shot Windows controls for a human-selected foreground window.
//!
//! This module runs locally on an interactive desktop. A window ID combines the
//! handle and process ID, and actions require that same window to be foreground.
//! Captures are explicit, local BMP files. The native planner does not use this
//! interface.

use anyhow::Result;
use serde::Serialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Serialize)]
pub struct Window {
    pub id: String,
    pub title: String,
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Serialize)]
pub struct DesktopCapture {
    pub window: Window,
    pub output: PathBuf,
}

#[derive(Debug, Serialize)]
pub struct DesktopClick {
    pub window: Window,
    pub x: i32,
    pub y: i32,
}

#[cfg(windows)]
pub use windows::{capture, click, foreground};

#[cfg(not(windows))]
pub fn foreground() -> Result<Window> {
    anyhow::bail!("desktop diagnostics require an interactive Windows desktop")
}

#[cfg(not(windows))]
pub fn capture(_window: &str, _output: &Path) -> Result<DesktopCapture> {
    anyhow::bail!("desktop diagnostics require an interactive Windows desktop")
}

#[cfg(not(windows))]
pub fn click(_window: &str, _x: i32, _y: i32) -> Result<DesktopClick> {
    anyhow::bail!("desktop diagnostics require an interactive Windows desktop")
}

#[cfg(windows)]
mod windows {
    use super::*;
    use anyhow::{ensure, Context};
    use std::{ffi::c_void, fs::OpenOptions, io::Write, ptr};

    type Handle = *mut c_void;
    const MAX_CAPTURE_PIXELS: i64 = 16_777_216;
    const SOURCE_COPY: u32 = 0x00cc0020;
    const MOUSE_MOVE_ABSOLUTE_VIRTUAL: u32 = 0xc001;
    const MOUSE_LEFT_DOWN: u32 = 0x0002;
    const MOUSE_LEFT_UP: u32 = 0x0004;

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    // INPUT's union has the size and alignment of MOUSEINPUT, its largest
    // variant on both 32- and 64-bit Windows. SendInput receives INPUT_MOUSE.
    #[repr(C)]
    struct MouseInput {
        x: i32,
        y: i32,
        mouse_data: u32,
        flags: u32,
        time: u32,
        extra_info: usize,
    }

    #[repr(C)]
    struct Input {
        kind: u32,
        mouse: MouseInput,
    }

    #[repr(C)]
    struct BitmapInfoHeader {
        size: u32,
        width: i32,
        height: i32,
        planes: u16,
        bits: u16,
        compression: u32,
        image_size: u32,
        x_resolution: i32,
        y_resolution: i32,
        colors_used: u32,
        colors_important: u32,
    }

    #[repr(C)]
    struct BitmapInfo {
        header: BitmapInfoHeader,
        colors: u32,
    }

    #[link(name = "user32")]
    extern "system" {
        fn SetThreadDpiAwarenessContext(context: Handle) -> Handle;
        fn GetForegroundWindow() -> Handle;
        fn GetWindowThreadProcessId(window: Handle, process_id: *mut u32) -> u32;
        fn GetWindowTextW(window: Handle, title: *mut u16, limit: i32) -> i32;
        fn IsWindowVisible(window: Handle) -> i32;
        fn IsWindowEnabled(window: Handle) -> i32;
        fn IsIconic(window: Handle) -> i32;
        fn GetClientRect(window: Handle, rect: *mut Rect) -> i32;
        fn ClientToScreen(window: Handle, point: *mut Point) -> i32;
        fn WindowFromPoint(point: Point) -> Handle;
        fn GetAncestor(window: Handle, flags: u32) -> Handle;
        fn GetSystemMetrics(index: i32) -> i32;
        fn SendInput(count: u32, inputs: *const Input, input_size: i32) -> u32;
        fn GetDC(window: Handle) -> Handle;
        fn ReleaseDC(window: Handle, dc: Handle) -> i32;
    }

    #[link(name = "gdi32")]
    extern "system" {
        fn CreateCompatibleDC(dc: Handle) -> Handle;
        fn DeleteDC(dc: Handle) -> i32;
        fn CreateDIBSection(
            dc: Handle,
            info: *const BitmapInfo,
            usage: u32,
            bits: *mut *mut c_void,
            section: Handle,
            offset: u32,
        ) -> Handle;
        fn DeleteObject(object: Handle) -> i32;
        fn SelectObject(dc: Handle, object: Handle) -> Handle;
        fn BitBlt(
            dest: Handle,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            source: Handle,
            source_x: i32,
            source_y: i32,
            operation: u32,
        ) -> i32;
        fn GdiFlush() -> i32;
    }

    struct DpiContext(Handle);

    impl DpiContext {
        fn physical_pixels() -> Result<Self> {
            // -4 is DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 on Windows 10+.
            let previous = unsafe { SetThreadDpiAwarenessContext(-4_isize as Handle) };
            ensure!(
                !previous.is_null(),
                "could not set per-monitor pixel coordinates"
            );
            Ok(Self(previous))
        }
    }

    impl Drop for DpiContext {
        fn drop(&mut self) {
            unsafe { SetThreadDpiAwarenessContext(self.0) };
        }
    }

    struct ClientDc(Handle, Handle);
    impl Drop for ClientDc {
        fn drop(&mut self) {
            unsafe { ReleaseDC(self.0, self.1) };
        }
    }

    struct MemoryDc(Handle);
    impl Drop for MemoryDc {
        fn drop(&mut self) {
            unsafe { DeleteDC(self.0) };
        }
    }

    struct Dib(Handle);
    impl Drop for Dib {
        fn drop(&mut self) {
            unsafe { DeleteObject(self.0) };
        }
    }

    struct Selection(Handle, Handle);
    impl Drop for Selection {
        fn drop(&mut self) {
            unsafe { SelectObject(self.0, self.1) };
        }
    }

    pub fn foreground() -> Result<Window> {
        let _dpi = DpiContext::physical_pixels()?;
        current_window().map(|(_, window)| window)
    }

    pub fn capture(window: &str, output: &Path) -> Result<DesktopCapture> {
        ensure!(
            output
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("bmp")),
            "choose an output file ending in .bmp"
        );
        let _dpi = DpiContext::physical_pixels()?;
        let (handle, window) = selected_window(window)?;
        let mut bitmap = client_bitmap(handle, window.width, window.height)?;
        let (_, after) = selected_window(&window.id)?;
        ensure!(
            (after.width, after.height) == (window.width, window.height),
            "foreground window resized during capture"
        );
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(output)
            .with_context(|| format!("create new screenshot {}", output.display()))?;
        // GDI does not define the reserved byte in its 32-bit BGR bitmap.
        // Zero it so the file contains only the documented RGB pixel channels.
        for pixel in bitmap.as_chunks_mut::<4>().0 {
            pixel[3] = 0;
        }
        file.write_all(&bmp_header(
            window.width,
            window.height,
            bitmap.len() as u32,
        ))?;
        file.write_all(&bitmap)?;
        Ok(DesktopCapture {
            window,
            output: output.to_owned(),
        })
    }

    pub fn click(window: &str, x: i32, y: i32) -> Result<DesktopClick> {
        let _dpi = DpiContext::physical_pixels()?;
        let (handle, window) = selected_window(window)?;
        ensure!(
            (0..window.width).contains(&x) && (0..window.height).contains(&y),
            "click is outside the window client bounds"
        );
        let mut point = Point { x, y };
        unsafe {
            ensure!(
                ClientToScreen(handle, &mut point) != 0,
                "could not map window coordinates"
            );
            ensure!(IsWindowEnabled(handle) != 0, "target window is disabled");
        }
        let (desktop_x, desktop_y, desktop_width, desktop_height) = unsafe {
            (
                GetSystemMetrics(76),
                GetSystemMetrics(77),
                GetSystemMetrics(78),
                GetSystemMetrics(79),
            )
        };
        let pixel_x = absolute_pixel(point.x, desktop_x, desktop_width)?;
        let pixel_y = absolute_pixel(point.y, desktop_y, desktop_height)?;
        let input = [
            mouse(pixel_x, pixel_y, MOUSE_MOVE_ABSOLUTE_VIRTUAL),
            mouse(0, 0, MOUSE_LEFT_DOWN),
            mouse(0, 0, MOUSE_LEFT_UP),
        ];
        unsafe {
            let hit = WindowFromPoint(point);
            ensure!(
                !hit.is_null() && GetAncestor(hit, 2) == handle && GetForegroundWindow() == handle,
                "another window covers the point or the foreground window changed"
            );
            let sent = SendInput(
                input.len() as u32,
                input.as_ptr(),
                size_of::<Input>() as i32,
            );
            if sent == 2 {
                // Best effort release if the OS accepted the first two events only.
                SendInput(1, &input[2], size_of::<Input>() as i32);
            }
            ensure!(sent == 3, "Windows did not accept the complete click");
        }
        Ok(DesktopClick { window, x, y })
    }

    fn mouse(x: i32, y: i32, flags: u32) -> Input {
        Input {
            kind: 0,
            mouse: MouseInput {
                x,
                y,
                mouse_data: 0,
                flags,
                time: 0,
                extra_info: 0,
            },
        }
    }

    fn absolute_pixel(screen: i32, origin: i32, extent: i32) -> Result<i32> {
        let index = i64::from(screen) - i64::from(origin);
        let extent = i64::from(extent);
        ensure!(
            (0..extent).contains(&index),
            "click is off the visible desktop"
        );
        // Point at the center of the normalized interval that maps to this pixel.
        Ok(((2 * index + 1) * 65_536 / (2 * extent)) as i32)
    }

    fn selected_window(expected: &str) -> Result<(Handle, Window)> {
        let (handle, window) = current_window()?;
        ensure!(
            window.id == expected,
            "selected window is not in the foreground"
        );
        Ok((handle, window))
    }

    fn current_window() -> Result<(Handle, Window)> {
        let handle = unsafe { GetForegroundWindow() };
        ensure!(!handle.is_null(), "no foreground window on this desktop");
        let mut process_id = 0;
        let mut rect = Rect::default();
        let mut title = [0_u16; 512];
        let title_len = unsafe {
            ensure!(
                IsWindowVisible(handle) != 0 && IsIconic(handle) == 0,
                "foreground window is not visible"
            );
            ensure!(
                GetWindowThreadProcessId(handle, &mut process_id) != 0,
                "could not identify foreground window"
            );
            ensure!(
                GetClientRect(handle, &mut rect) != 0,
                "could not read the foreground window bounds"
            );
            GetWindowTextW(handle, title.as_mut_ptr(), title.len() as i32)
        };
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        ensure!(
            width > 0 && height > 0,
            "foreground window has an empty client area"
        );
        Ok((
            handle,
            Window {
                id: format!("{process_id}:{:x}", handle as usize),
                title: String::from_utf16_lossy(&title[..title_len.max(0) as usize]),
                width,
                height,
            },
        ))
    }

    fn client_bitmap(window: Handle, width: i32, height: i32) -> Result<Vec<u8>> {
        let count = i64::from(width) * i64::from(height);
        ensure!(
            (1..=MAX_CAPTURE_PIXELS).contains(&count),
            "foreground window exceeds the screenshot size limit"
        );
        let len = 4 * count as usize;
        let info = BitmapInfo {
            header: BitmapInfoHeader {
                size: 40,
                width,
                height: -height,
                planes: 1,
                bits: 32,
                compression: 0,
                image_size: len as u32,
                x_resolution: 0,
                y_resolution: 0,
                colors_used: 0,
                colors_important: 0,
            },
            colors: 0,
        };
        // These resources stay on this thread and release in reverse order, so
        // the original bitmap is selected into the memory DC before deletion.
        unsafe {
            let source = GetDC(window);
            ensure!(!source.is_null(), "could not open foreground client pixels");
            let _source = ClientDc(window, source);
            let dest = CreateCompatibleDC(source);
            ensure!(
                !dest.is_null(),
                "could not create screenshot memory context"
            );
            let _dest = MemoryDc(dest);
            let mut pixels = ptr::null_mut();
            let dib = CreateDIBSection(source, &info, 0, &mut pixels, ptr::null_mut(), 0);
            ensure!(!dib.is_null(), "could not allocate screenshot pixels");
            let _dib = Dib(dib);
            ensure!(
                !pixels.is_null(),
                "Windows returned no screenshot pixel buffer"
            );
            // Clipping or an occluded edge can leave some pixels untouched.
            ptr::write_bytes(pixels.cast::<u8>(), 0, len);
            let previous = SelectObject(dest, dib);
            ensure!(
                !previous.is_null() && previous as isize != -1,
                "could not select screenshot bitmap"
            );
            let _selection = Selection(dest, previous);
            ensure!(
                BitBlt(dest, 0, 0, width, height, source, 0, 0, SOURCE_COPY) != 0,
                "could not copy foreground window pixels"
            );
            ensure!(GdiFlush() != 0, "could not complete the screenshot copy");
            Ok(std::slice::from_raw_parts(pixels.cast::<u8>(), len).to_vec())
        }
    }

    fn bmp_header(width: i32, height: i32, image_bytes: u32) -> [u8; 54] {
        let mut header = [0; 54];
        header[..2].copy_from_slice(b"BM");
        header[2..6].copy_from_slice(&(54 + image_bytes).to_le_bytes());
        header[10..14].copy_from_slice(&54_u32.to_le_bytes());
        header[14..18].copy_from_slice(&40_u32.to_le_bytes());
        header[18..22].copy_from_slice(&width.to_le_bytes());
        header[22..26].copy_from_slice(&(-height).to_le_bytes());
        header[26..28].copy_from_slice(&1_u16.to_le_bytes());
        header[28..30].copy_from_slice(&32_u16.to_le_bytes());
        header[34..38].copy_from_slice(&image_bytes.to_le_bytes());
        header
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn virtual_screen_mapping_handles_negative_monitor_offsets() {
            assert_eq!(absolute_pixel(-1500, -1500, 3000).unwrap(), 10);
            assert_eq!(absolute_pixel(1499, -1500, 3000).unwrap(), 65525);
            assert!(absolute_pixel(-1501, -1500, 3000).is_err());
            assert!(absolute_pixel(1500, -1500, 3000).is_err());
        }

        #[test]
        fn windows_input_layout_and_bitmap_offsets_are_exact() {
            let expected = if cfg!(target_pointer_width = "64") {
                40
            } else {
                28
            };
            assert_eq!(size_of::<Input>(), expected);
            assert_eq!(size_of::<BitmapInfoHeader>(), 40);
            let header = bmp_header(320, 200, 256_000);
            assert_eq!(&header[..2], b"BM");
            assert_eq!(
                u32::from_le_bytes(header[2..6].try_into().unwrap()),
                256_054
            );
            assert_eq!(i32::from_le_bytes(header[22..26].try_into().unwrap()), -200);
        }
    }
}
