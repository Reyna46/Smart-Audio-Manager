//! Extracts crisp 32x32 RGBA application icons from running Windows executables
//! via Shell32 (`SHGetFileInfoW`) and GDI (`GetDIBits`), with an in-memory cache so icons
//! are extracted at most once per executable path.

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use windows::core::PCWSTR;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC, SelectObject,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
};
use windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES;
use windows::Win32::UI::Shell::{SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON};
use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, DrawIconEx, DI_NORMAL, HICON};

#[derive(Debug, Clone)]
pub struct IconRgba {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

pub struct IconCache {
    cache: HashMap<String, Option<IconRgba>>,
}

impl IconCache {
    pub fn new() -> Self {
        Self {
            cache: HashMap::new(),
        }
    }

    pub fn get_or_extract(&mut self, exe_path: &str) -> Option<IconRgba> {
        let key = exe_path.to_lowercase();
        if let Some(cached) = self.cache.get(&key) {
            return cached.clone();
        }
        let extracted = extract_icon_rgba(exe_path, 32);
        self.cache.insert(key, extracted.clone());
        extracted
    }
}

fn extract_icon_rgba(exe_path: &str, size: i32) -> Option<IconRgba> {
    if exe_path.is_empty() {
        return None;
    }
    let wide: Vec<u16> = exe_path.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let mut sfi = SHFILEINFOW::default();
        let res = SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&mut sfi),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON,
        );
        if res == 0 || sfi.hIcon.is_invalid() {
            return None;
        }
        let rgba = hicon_to_rgba(sfi.hIcon, size);
        let _ = DestroyIcon(sfi.hIcon);
        rgba
    }
}

unsafe fn hicon_to_rgba(hicon: HICON, size: i32) -> Option<IconRgba> {
    let screen_dc = GetDC(None);
    let mem_dc = CreateCompatibleDC(screen_dc);
    let _ = ReleaseDC(None, screen_dc);
    if mem_dc.is_invalid() {
        return None;
    }

    let mut bmi = BITMAPINFO::default();
    bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = size;
    bmi.bmiHeader.biHeight = -size; // top-down
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB.0;

    let mut bits: *mut c_void = std::ptr::null_mut();
    let hbmp = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
    if bits.is_null() {
        let _ = DeleteObject(hbmp);
        let _ = DeleteDC(mem_dc);
        return None;
    }

    let total_bytes = (size * size * 4) as usize;
    std::ptr::write_bytes(bits as *mut u8, 0, total_bytes);

    let old = SelectObject(mem_dc, hbmp);
    let ok = DrawIconEx(mem_dc, 0, 0, hicon, size, size, 0, None, DI_NORMAL).is_ok();

    let mut rgba = vec![0u8; total_bytes];
    if ok {
        let src = std::slice::from_raw_parts(bits as *const u8, total_bytes);
        // Convert BGRA -> RGBA and fix legacy opaque icons whose alpha byte stayed 0
        let mut any_alpha = false;
        let (src_chunks, _) = src.as_chunks::<4>();
        for chunk in src_chunks {
            if chunk[3] != 0 {
                any_alpha = true;
                break;
            }
        }
        let (dst_chunks, _) = rgba.as_chunks_mut::<4>();
        for (dst_px, src_px) in dst_chunks.iter_mut().zip(src_chunks.iter()) {
            dst_px[0] = src_px[2]; // R
            dst_px[1] = src_px[1]; // G
            dst_px[2] = src_px[0]; // B
            dst_px[3] = if any_alpha {
                src_px[3]
            } else if src_px[0] != 0 || src_px[1] != 0 || src_px[2] != 0 {
                255
            } else {
                0
            };
        }
    }

    SelectObject(mem_dc, old);
    let _ = DeleteObject(hbmp);
    let _ = DeleteDC(mem_dc);

    if ok {
        Some(IconRgba {
            width: size as u32,
            height: size as u32,
            data: rgba,
        })
    } else {
        None
    }
}
