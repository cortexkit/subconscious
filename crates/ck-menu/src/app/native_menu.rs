//! Turns the menu model into native menu items.

use std::io;

use muda::{
    CheckMenuItem, Icon, IsMenuItem, Menu, MenuItem as NativeItem, PredefinedMenuItem, Submenu,
};

use super::dots;
use crate::model::{Command, DotColor, MenuItem};

/// The width of a dot's picture in points, and its pixels per point.
///
/// On macOS, muda takes a pixel for a point and shrinks a picture taller than 18
/// points to 18. So 36 pixels come out at two pixels per point.
#[cfg(target_os = "macos")]
const PICTURE: (u32, u32) = (18, 2);
/// On Windows and Linux, muda scales every picture to 16 by 16 pixels. For a
/// high-resolution display see `fit_dots` and `sharpen_dots`.
#[cfg(not(target_os = "macos"))]
const PICTURE: (u32, u32) = (16, 1);

/// Adds the items to the empty `menu`. Returns the "Open at login" item.
pub(super) fn fill(menu: &Menu, items: &[MenuItem]) -> io::Result<Option<CheckMenuItem>> {
    let login_check = append_items(items, &|item| menu.append(item))?;
    #[cfg(target_os = "macos")]
    describe_dots(menu, items);
    #[cfg(target_os = "linux")]
    sharpen_dots(menu, items);
    Ok(login_check)
}

fn append_items(
    items: &[MenuItem],
    append: &dyn Fn(&dyn IsMenuItem) -> muda::Result<()>,
) -> io::Result<Option<CheckMenuItem>> {
    let mut login_check = None;
    for item in items {
        match item {
            MenuItem::Text(label) => append(&NativeItem::new(menu_label(label), false, None)),
            MenuItem::Separator => append(&PredefinedMenuItem::separator()),
            MenuItem::Action {
                label,
                command,
                enabled,
            } => append(&NativeItem::with_id(
                command.id().into_owned(),
                menu_label(label),
                *enabled,
                None,
            )),
            MenuItem::Submenu {
                label,
                dot,
                items,
                enabled,
            } => {
                let submenu = Submenu::new(menu_label(label), *enabled);
                if let Some(dot) = dot {
                    // Not `set_icon_templated`: macOS would then draw it without its color.
                    submenu.set_icon(Some(picture(dot.color)?));
                }
                append_items(items, &|item| submenu.append(item))?;
                append(&submenu)
            }
            MenuItem::Check {
                label,
                command,
                checked,
                enabled,
            } => {
                let item = CheckMenuItem::with_id(
                    command.id().into_owned(),
                    menu_label(label),
                    *enabled,
                    *checked,
                    None,
                );
                append(&item).map_err(io::Error::other)?;
                if *command == Command::ToggleOpenAtLogin {
                    login_check = Some(item);
                }
                Ok(())
            }
        }
        .map_err(io::Error::other)?;
    }
    Ok(login_check)
}

fn menu_label(label: &str) -> String {
    // Muda interprets '&' as a mnemonic marker, not as literal label text.
    label.replace('&', "&&")
}

fn picture(color: DotColor) -> io::Result<Icon> {
    let (points, scale) = PICTURE;
    let side = points * scale;
    Icon::from_rgba(dots::rgba(color, points, side), side, side).map_err(io::Error::other)
}

/// Gives each dot its word for screen readers. Muda offers no way to do it.
#[cfg(target_os = "macos")]
fn describe_dots(menu: &Menu, items: &[MenuItem]) {
    use muda::ContextMenu;
    use objc2_app_kit::NSMenu;
    use objc2_foundation::NSString;

    fn describe(menu: &NSMenu, items: &[MenuItem]) {
        for (index, item) in items.iter().enumerate() {
            let MenuItem::Submenu { dot, items, .. } = item else {
                continue;
            };
            let Some(native) = menu.itemAtIndex(index as isize) else {
                continue;
            };
            if let (Some(dot), Some(image)) = (dot, native.image()) {
                image.setAccessibilityDescription(Some(&NSString::from_str(dot.word)));
            }
            if let Some(submenu) = native.submenu() {
                describe(&submenu, items);
            }
        }
    }

    // SAFETY: `menu` owns this NSMenu and outlives the reference. A muda menu exists
    // only on the main thread.
    let native = unsafe { &*menu.ns_menu().cast::<NSMenu>() };
    describe(native, items);
}

/// Gives each dot a picture in the size that fits a display with `dpi` dots per inch.
/// Windows scales a menu's letters, but shows its pictures pixel by pixel, so the
/// ones from muda would be half as large as they should be at a scale of 200 %.
#[cfg(windows)]
pub(super) fn fit_dots(menu: &Menu, items: &[MenuItem], dpi: u32) -> io::Result<()> {
    use muda::ContextMenu;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetSubMenu, SetMenuItemInfoW, HMENU, MENUITEMINFOW, MIIM_BITMAP,
    };

    fn fit(menu: HMENU, items: &[MenuItem], side: u32) -> io::Result<()> {
        for (index, item) in (0..).zip(items) {
            let MenuItem::Submenu { dot, items, .. } = item else {
                continue;
            };
            if let Some(dot) = dot {
                let info = MENUITEMINFOW {
                    cbSize: std::mem::size_of::<MENUITEMINFOW>() as u32,
                    fMask: MIIM_BITMAP,
                    hbmpItem: bitmap(dot.color, side)?,
                    ..Default::default()
                };
                // SAFETY: `info` gives its own size, and the bitmap stays until the
                // program ends.
                if unsafe { SetMenuItemInfoW(menu, index, 1, &info) } == 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            // SAFETY: The caller's menu owns the submenu and outlives this call.
            fit(unsafe { GetSubMenu(menu, index as i32) }, items, side)?;
        }
        Ok(())
    }

    // Windows calls 96 dots per inch a scale of 100 %.
    let side = (PICTURE.0 * dpi + 48) / 96;
    fit(menu.hpopupmenu() as HMENU, items, side)
}

/// The dot as a menu of Windows takes it. A menu never deletes a picture, so all rows
/// share one, which stays: there is only one for each color and scale.
#[cfg(windows)]
fn bitmap(color: DotColor, side: u32) -> io::Result<windows_sys::Win32::Graphics::Gdi::HBITMAP> {
    use std::{cell::RefCell, mem::size_of, ptr::null_mut};
    use windows_sys::Win32::Graphics::Gdi::{
        CreateDIBSection, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP,
    };

    thread_local! {
        static MADE: RefCell<Vec<(DotColor, u32, HBITMAP)>> = const { RefCell::new(Vec::new()) };
    }
    let made = MADE.with_borrow(|made| {
        made.iter()
            .find(|row| (row.0, row.1) == (color, side))
            .map(|row| row.2)
    });
    if let Some(bitmap) = made {
        return Ok(bitmap);
    }
    // Windows wants the bottom row first, blue before green and red, and each of them
    // multiplied by the opacity.
    let rgba = dots::rgba(color, PICTURE.0, side);
    let pixels: Vec<u8> = rgba
        .chunks_exact(side as usize * 4)
        .rev()
        .flat_map(|line| line.as_chunks::<4>().0)
        .flat_map(|&[red, green, blue, alpha]| {
            let part = |part: u8| ((u32::from(part) * u32::from(alpha) + 127) / 255) as u8;
            [part(blue), part(green), part(red), alpha]
        })
        .collect();
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: side as i32,
            biHeight: side as i32,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = null_mut();
    // SAFETY: `info` describes a picture without a palette, and `bits` is writable.
    let bitmap =
        unsafe { CreateDIBSection(null_mut(), &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0) };
    if bitmap.is_null() || bits.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: Windows has just made room at `bits` for `side` rows of `side` pixels with
    // four bytes each, which is what `pixels` holds.
    unsafe { std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast(), pixels.len()) };
    MADE.with_borrow_mut(|made| made.push((color, side, bitmap)));
    Ok(bitmap)
}

/// Replaces the dots with pictures of twice the resolution. The desktop gets the
/// picture itself and scales it to the menu, so more pixels make it sharp on a
/// high-resolution display. Muda scales what it is given down to 16 pixels.
#[cfg(target_os = "linux")]
fn sharpen_dots(menu: &Menu, items: &[MenuItem]) {
    use gtk::{gdk_pixbuf, prelude::*};
    use muda::ContextMenu;

    fn sharpen(menu: &gtk::Menu, items: &[MenuItem]) {
        for (native, item) in menu.children().iter().zip(items) {
            let MenuItem::Submenu { dot, items, .. } = item else {
                continue;
            };
            let Some(native) = native.downcast_ref::<gtk::MenuItem>() else {
                continue;
            };
            // Muda builds the row of a submenu from a box with an image and a label.
            let image = native
                .child()
                .and_downcast::<gtk::Box>()
                .and_then(|row| row.children().into_iter().next())
                .and_downcast::<gtk::Image>();
            if let (Some(dot), Some(image)) = (dot, image) {
                const SCALE: u32 = 2;
                let side = (PICTURE.0 * SCALE) as i32;
                image.set_from_pixbuf(Some(&gdk_pixbuf::Pixbuf::from_mut_slice(
                    dots::rgba(dot.color, PICTURE.0, PICTURE.0 * SCALE),
                    gdk_pixbuf::Colorspace::Rgb,
                    true,
                    8,
                    side,
                    side,
                    side * 4,
                )));
            }
            if let Some(submenu) = native.submenu().and_downcast::<gtk::Menu>() {
                sharpen(&submenu, items);
            }
        }
    }

    sharpen(&menu.gtk_context_menu(), items);
}

/// Lets this program's menus have pictures. GTK 3 turns them off by default, and
/// libdbusmenu, which passes the menu on to the desktop, then leaves the dots out.
#[cfg(target_os = "linux")]
pub(super) fn show_pictures() {
    use gtk::prelude::*;

    if let Some(settings) = gtk::Settings::default() {
        settings.set_property("gtk-menu-images", true);
    }
}
