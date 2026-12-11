//! 系统剪贴板：文本与图片。
//!
//! 输入同步要跨机搬运的不只是文字。图片在两端各有自己的原生格式
//! （Windows 是 DIB，macOS 是 PNG/TIFF），这里统一成 PNG 交换，
//! 两端各自转回本地可粘贴的格式。

/// 把本地图片文件转成 PNG 字节；只处理常见格式，不做缩放。
pub fn image_file_to_png(path: &str) -> Option<Vec<u8>> {
    let lower = path.to_ascii_lowercase();
    let data = std::fs::read(path).ok()?;
    if data.len() > 32 * 1024 * 1024 {
        return None;
    }
    if lower.ends_with(".png") {
        return Some(data);
    }
    if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        let mut dec = jpeg_decoder::Decoder::new(std::io::Cursor::new(&data));
        let pixels = dec.decode().ok()?;
        let info = dec.info()?;
        let w = info.width as u32;
        let h = info.height as u32;
        let rgba = match info.pixel_format {
            jpeg_decoder::PixelFormat::RGB24 => {
                let mut v = Vec::with_capacity(pixels.len() / 3 * 4);
                for c in pixels.chunks_exact(3) {
                    v.extend_from_slice(&[c[0], c[1], c[2], 255]);
                }
                v
            }
            jpeg_decoder::PixelFormat::L8 => pixels.iter().flat_map(|g| [*g, *g, *g, 255]).collect(),
            _ => return None,
        };
        return encode_png_pub(&rgba, w, h);
    }
    None
}

pub fn encode_png_pub(rgba: &[u8], w: u32, h: u32) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut wr = enc.write_header().ok()?;
        wr.write_image_data(rgba).ok()?;
    }
    Some(out)
}

#[cfg(target_os = "windows")]
mod imp {
    use std::ptr;

    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
        IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

    const CF_DIB: u32 = 8;
    const CF_UNICODETEXT: u32 = 13;
    const CF_HDROP: u32 = 15;

    fn read_bytes(format: u32) -> Option<Vec<u8>> {
        unsafe {
            if IsClipboardFormatAvailable(format) == 0 {
                return None;
            }
            let h = GetClipboardData(format);
            if h.is_null() {
                return None;
            }
            let p = GlobalLock(h as _) as *const u8;
            if p.is_null() {
                return None;
            }
            let out = if format == CF_DIB {
                dib_to_png(p)
            } else {
                let mut len = 0usize;
                while *p.add(len * 2) != 0 || *p.add(len * 2 + 1) != 0 {
                    len += 1;
                    if len > 8 * 1024 * 1024 {
                        break;
                    }
                }
                let wide = std::slice::from_raw_parts(p as *const u16, len);
                Some(String::from_utf16_lossy(wide).into_bytes())
            };
            GlobalUnlock(h as _);
            out
        }
    }

    pub fn seq() -> i64 {
        unsafe { GetClipboardSequenceNumber() as i64 }
    }

    pub fn read_text() -> Option<String> {
        // GetClipboardData 必须在 OpenClipboard 之后调用，否则一律返回 NULL。
        // 图片那条路径里有自己的一对开关，文本这里漏掉了，结果文本永远读成空。
        unsafe {
            if OpenClipboard(ptr::null_mut()) == 0 {
                return None;
            }
            let out = read_bytes(CF_UNICODETEXT)
                .and_then(|b| String::from_utf8(b).ok())
                .filter(|s| !s.is_empty());
            CloseClipboard();
            out
        }
    }

    pub fn write_text(s: &str) -> bool {
        let wide: Vec<u16> = s.encode_utf16().chain(std::iter::once(0)).collect();
        let size = wide.len() * 2;
        unsafe {
            if OpenClipboard(ptr::null_mut()) == 0 {
                return false;
            }
            EmptyClipboard();
            let h = GlobalAlloc(GMEM_MOVEABLE, size);
            if h.is_null() {
                CloseClipboard();
                return false;
            }
            let p = GlobalLock(h as _) as *mut u16;
            ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
            GlobalUnlock(h as _);
            let ok = !SetClipboardData(CF_UNICODETEXT, h as HANDLE).is_null();
            CloseClipboard();
            ok
        }
    }

    pub fn read_image_png() -> Option<Vec<u8>> {
        unsafe {
            if OpenClipboard(ptr::null_mut()) == 0 {
                return None;
            }
            let mut out = read_bytes(CF_DIB);
            if out.is_none() {
                // 复制的是「图片文件」时，剪贴板里只有文件列表，没有位图。
                if IsClipboardFormatAvailable(CF_HDROP) != 0 {
                    let h = GetClipboardData(CF_HDROP);
                    if !h.is_null() {
                        out = drop_to_image(h);
                    }
                }
            }
            CloseClipboard();
            out
        }
    }

    fn drop_to_image(hdrop: HANDLE) -> Option<Vec<u8>> {
        use windows_sys::Win32::UI::Shell::{DragQueryFileW, HDROP};
        let drop = hdrop as HDROP;
        let count = unsafe { DragQueryFileW(drop, 0xFFFFFFFF, ptr::null_mut(), 0) };
        for i in 0..count {
            let len = unsafe { DragQueryFileW(drop, i, ptr::null_mut(), 0) } as usize;
            if len == 0 {
                continue;
            }
            let mut buf = vec![0u16; len + 1];
            let n = unsafe { DragQueryFileW(drop, i, buf.as_mut_ptr(), (len + 1) as u32) };
            if n == 0 {
                continue;
            }
            let path = String::from_utf16_lossy(&buf[..n as usize]);
            if let Some(png) = super::image_file_to_png(&path) {
                return Some(png);
            }
        }
        None
    }

    pub fn write_image_png(bytes: &[u8]) -> bool {
        let Some(dib) = png_to_dib(bytes) else {
            return false;
        };
        unsafe {
            if OpenClipboard(ptr::null_mut()) == 0 {
                return false;
            }
            EmptyClipboard();
            let h = GlobalAlloc(GMEM_MOVEABLE, dib.len());
            if h.is_null() {
                CloseClipboard();
                return false;
            }
            let p = GlobalLock(h as _) as *mut u8;
            ptr::copy_nonoverlapping(dib.as_ptr(), p, dib.len());
            GlobalUnlock(h as _);
            let ok = !SetClipboardData(CF_DIB, h as HANDLE).is_null();
            CloseClipboard();
            ok
        }
    }

    fn u16_at(p: *const u8, off: usize) -> u16 {
        unsafe { u16::from_le_bytes([*p.add(off), *p.add(off + 1)]) }
    }

    fn u32_at(p: *const u8, off: usize) -> u32 {
        unsafe {
            u32::from_le_bytes([*p.add(off), *p.add(off + 1), *p.add(off + 2), *p.add(off + 3)])
        }
    }

    fn i32_at(p: *const u8, off: usize) -> i32 {
        u32_at(p, off) as i32
    }

    /// CF_DIB：BITMAPINFOHEADER + 可选调色板 + 像素（BGRA/BGR，通常自下而上）。
    fn dib_to_png(p: *const u8) -> Option<Vec<u8>> {
        let bi_size = u32_at(p, 0) as usize;
        if bi_size < 40 {
            return None;
        }
        let w = i32_at(p, 4);
        let h_raw = i32_at(p, 8);
        let bpp = u16_at(p, 14) as usize;
        let compression = u32_at(p, 16);
        if w <= 0 || h_raw == 0 || compression != 0 {
            return None;
        }
        if bpp != 24 && bpp != 32 {
            return None;
        }
        let top_down = h_raw < 0;
        let h = h_raw.unsigned_abs() as usize;
        let w = w as usize;
        let clr_used = u32_at(p, 32) as usize;
        let palette = if bpp <= 8 {
            if clr_used > 0 {
                clr_used
            } else {
                1usize << bpp
            }
        } else {
            0
        };
        let px_off = bi_size + palette * 4;
        let src_stride = (w * bpp + 31) / 32 * 4;
        let mut rgba = vec![0u8; w * h * 4];
        for y in 0..h {
            let sy = if top_down { y } else { h - 1 - y };
            let row = unsafe { p.add(px_off + sy * src_stride) };
            for x in 0..w {
                let (b, g, r, a) = if bpp == 32 {
                    unsafe {
                        (
                            *row.add(x * 4),
                            *row.add(x * 4 + 1),
                            *row.add(x * 4 + 2),
                            *row.add(x * 4 + 3),
                        )
                    }
                } else {
                    unsafe {
                        (
                            *row.add(x * 3),
                            *row.add(x * 3 + 1),
                            *row.add(x * 3 + 2),
                            255,
                        )
                    }
                };
                let o = (y * w + x) * 4;
                rgba[o] = r;
                rgba[o + 1] = g;
                rgba[o + 2] = b;
                rgba[o + 3] = a;
            }
        }
        encode_png(&rgba, w as u32, h as u32)
    }

    fn png_to_dib(bytes: &[u8]) -> Option<Vec<u8>> {
        let dec = png::Decoder::new(std::io::Cursor::new(bytes));
        let mut reader = dec.read_info().ok()?;
        let mut buf = vec![0u8; reader.output_buffer_size()];
        let info = reader.next_frame(&mut buf).ok()?;
        let w = info.width as usize;
        let h = info.height as usize;
        let rgba = match info.color_type {
            png::ColorType::Rgba => buf[..info.buffer_size()].to_vec(),
            png::ColorType::Rgb => {
                let mut v = vec![0u8; w * h * 4];
                for i in 0..w * h {
                    v[i * 4] = buf[i * 3];
                    v[i * 4 + 1] = buf[i * 3 + 1];
                    v[i * 4 + 2] = buf[i * 3 + 2];
                    v[i * 4 + 3] = 255;
                }
                v
            }
            _ => return None,
        };
        let stride = w * 4;
        let mut dib = vec![0u8; 40 + stride * h];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&(w as i32).to_le_bytes());
        dib[8..12].copy_from_slice(&(h as i32).to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib[16..20].copy_from_slice(&0u32.to_le_bytes());
        dib[20..24].copy_from_slice(&((stride * h) as u32).to_le_bytes());
        for y in 0..h {
            let sy = h - 1 - y;
            for x in 0..w {
                let s = (sy * w + x) * 4;
                let d = 40 + y * stride + x * 4;
                dib[d] = rgba[s + 2];
                dib[d + 1] = rgba[s + 1];
                dib[d + 2] = rgba[s];
                dib[d + 3] = rgba[s + 3];
            }
        }
        Some(dib)
    }

    fn encode_png(rgba: &[u8], w: u32, h: u32) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, w, h);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut wr = enc.write_header().ok()?;
            wr.write_image_data(rgba).ok()?;
        }
        Some(out)
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use objc2::msg_send;
    use objc2::runtime::{AnyClass, AnyObject};

    fn pasteboard() -> *mut AnyObject {
        unsafe {
            msg_send![AnyClass::get(c"NSPasteboard").unwrap(), generalPasteboard]
        }
    }

    pub fn seq() -> i64 {
        unsafe {
            let pb = pasteboard();
            if pb.is_null() {
                return 0;
            }
            let n: i64 = msg_send![pb, changeCount];
            n
        }
    }

    pub fn read_text() -> Option<String> {
        unsafe {
            let pb = pasteboard();
            if pb.is_null() {
                return None;
            }
            let ty = nsstring("public.utf8-plain-text");
            let s: *mut AnyObject = msg_send![pb, stringForType: ty];
            if s.is_null() {
                return None;
            }
            let c: *const std::ffi::c_char = msg_send![s, UTF8String];
            if c.is_null() {
                return None;
            }
            Some(std::ffi::CStr::from_ptr(c).to_string_lossy().into_owned())
        }
    }

    pub fn write_text(s: &str) -> bool {
        unsafe {
            let pb = pasteboard();
            if pb.is_null() {
                return false;
            }
            let _: () = msg_send![pb, clearContents];
            let ty = nsstring("public.utf8-plain-text");
            let cs = std::ffi::CString::new(s).unwrap_or_default();
            let ns: *mut AnyObject = msg_send![
                AnyClass::get(c"NSString").unwrap(),
                stringWithUTF8String: cs.as_ptr()
            ];
            let ok: bool = msg_send![pb, setString: ns, forType: ty];
            ok
        }
    }

    pub fn read_image_png() -> Option<Vec<u8>> {
        unsafe {
            let pb = pasteboard();
            if pb.is_null() {
                return None;
            }
            for t in ["public.png", "Apple PNG pasteboard type", "public.tiff"] {
                let ty = nsstring(t);
                let data: *mut AnyObject = msg_send![pb, dataForType: ty];
                if data.is_null() {
                    continue;
                }
                let len: usize = msg_send![data, length];
                let p: *const u8 = msg_send![data, bytes];
                if p.is_null() || len == 0 {
                    continue;
                }
                let raw = std::slice::from_raw_parts(p, len).to_vec();
                if t == "public.tiff" {
                    // TIFF 交给上层探测不划算，这里只认 PNG。
                    continue;
                }
                return Some(raw);
            }
            // 复制的是「图片文件」时，剪贴板里只有一个 file-url。
            let ty = nsstring("public.file-url");
            let u: *mut AnyObject = msg_send![pb, stringForType: ty];
            if !u.is_null() {
                let c: *const std::ffi::c_char = msg_send![u, UTF8String];
                if !c.is_null() {
                    let s = std::ffi::CStr::from_ptr(c).to_string_lossy().into_owned();
                    if let Some(rest) = s.strip_prefix("file://") {
                        return super::image_file_to_png(&percent_decode(rest));
                    }
                }
            }
            None
        }
    }

    fn percent_decode(s: &str) -> String {
        let b = s.as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'%' && i + 2 < b.len() {
                let hex = std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("");
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
            out.push(b[i]);
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    pub fn write_image_png(bytes: &[u8]) -> bool {
        unsafe {
            let pb = pasteboard();
            if pb.is_null() {
                return false;
            }
            let _: () = msg_send![pb, clearContents];
            let ty = nsstring("public.png");
            let data: *mut AnyObject = msg_send![
                AnyClass::get(c"NSData").unwrap(),
                dataWithBytes: bytes.as_ptr(),
                length: bytes.len()
            ];
            let ok: bool = msg_send![pb, setData: data, forType: ty];
            ok
        }
    }

    fn nsstring(s: &str) -> *mut AnyObject {
        unsafe {
            let cs = std::ffi::CString::new(s).unwrap_or_default();
            msg_send![
                AnyClass::get(c"NSString").unwrap(),
                stringWithUTF8String: cs.as_ptr()
            ]
        }
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod imp {
    pub fn seq() -> i64 { 0 }
    pub fn read_text() -> Option<String> { None }
    pub fn write_text(_s: &str) -> bool { false }
    pub fn read_image_png() -> Option<Vec<u8>> { None }
    pub fn write_image_png(_b: &[u8]) -> bool { false }
}

pub use imp::*;
