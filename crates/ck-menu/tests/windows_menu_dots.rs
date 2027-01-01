//! The dots as Windows has them in its menu.

#![cfg(windows)]

#[path = "../src/app/dots.rs"]
mod dots;
mod menu_dots;
#[path = "../src/app/native_menu.rs"]
mod native_menu;
/// The files included above name the model as they do in the program.
mod model {
    pub use ck_menu::model::*;
}

use std::mem;

use muda::{ContextMenu, Menu};
use windows_sys::Win32::{
    Graphics::Gdi::{GetObjectW, BITMAP, HBITMAP},
    UI::WindowsAndMessaging::{
        GetMenuItemCount, GetMenuItemInfoW, GetSubMenu, HMENU, MENUITEMINFOW, MIIM_BITMAP,
        MIIM_STRING,
    },
};

fn row(menu: HMENU, index: u32) -> (String, HBITMAP) {
    let mut text = [0u16; 100];
    let mut info = MENUITEMINFOW {
        cbSize: mem::size_of::<MENUITEMINFOW>() as u32,
        fMask: MIIM_STRING | MIIM_BITMAP,
        dwTypeData: text.as_mut_ptr(),
        cch: text.len() as u32,
        ..Default::default()
    };
    // SAFETY: `info` gives its own size and the room for the text.
    assert_ne!(unsafe { GetMenuItemInfoW(menu, index, 1, &mut info) }, 0);
    let text = String::from_utf16(&text[..info.cch as usize]).unwrap();
    (text, info.hbmpItem)
}

/// The bitmap as RGBA pixels, top row first.
fn pixels(bitmap: HBITMAP) -> ((i32, i32), Vec<u8>) {
    let mut info = BITMAP::default();
    // SAFETY: `info` has the size given. The menu owns the bitmap.
    let read = unsafe {
        GetObjectW(
            bitmap,
            mem::size_of::<BITMAP>() as i32,
            (&raw mut info).cast(),
        )
    };
    assert_ne!(read, 0);
    assert_eq!(info.bmBitsPixel, 32);
    assert!(!info.bmBits.is_null());
    let stride = info.bmWidth as usize * 4;
    // SAFETY: The bitmap is 32 bits deep and holds its own pixels.
    let bytes = unsafe {
        std::slice::from_raw_parts(info.bmBits.cast::<u8>(), stride * info.bmHeight as usize)
    };
    let rgba = bytes
        .chunks_exact(stride)
        .rev()
        .flat_map(|line| line.as_chunks::<4>().0)
        // Windows stores blue first and multiplies each color by the opacity.
        .flat_map(|&[blue, green, red, alpha]| {
            let ink = |part: u8| match u32::from(alpha) {
                0 => 0,
                alpha => (u32::from(part) * 255 / alpha).min(255) as u8,
            };
            [ink(red), ink(green), ink(blue), alpha]
        })
        .collect();
    ((info.bmWidth, info.bmHeight), rgba)
}

#[test]
fn windows_module_rows_show_their_dot() {
    let menu = Menu::new();
    let items = menu_dots::items();
    native_menu::fill(&menu, &items).unwrap();
    let native = menu.hpopupmenu() as HMENU;
    // SAFETY: `menu` owns the native menus and lives to the end of the test.
    let count = |menu: HMENU| unsafe { GetMenuItemCount(menu) } as u32;
    // SAFETY: As above.
    let submenu = |menu: HMENU, index: u32| unsafe { GetSubMenu(menu, index as i32) };

    let index = (0..count(native))
        .find(|&index| row(native, index).0 == "Modules")
        .unwrap();
    assert!(row(native, index).1.is_null());
    let modules = submenu(native, index);
    assert_eq!(count(modules) as usize, menu_dots::ROWS.len());
    // Windows shows the picture pixel by pixel, so it has to grow with the scale.
    for (dpi, side) in [(96, 16), (144, 24), (192, 32), (96, 16)] {
        native_menu::fit_dots(&menu, &items, dpi).unwrap();
        assert!(row(native, index).1.is_null());
        for (index, expected) in (0..).zip(menu_dots::ROWS) {
            let (label, bitmap) = row(modules, index);
            assert_eq!(label.replace("&&", "&"), expected.name);
            let first = row(submenu(modules, index), 0).0;
            assert_eq!(first, expected.line);
            assert!(!bitmap.is_null(), "{label} has no dot");
            let (size, pixels) = pixels(bitmap);
            assert_eq!(size, (side, side), "{label} at {dpi} dots per inch");
            expected.check_picture(&pixels, f64::from(dpi) / 96.0);
        }
    }
}
