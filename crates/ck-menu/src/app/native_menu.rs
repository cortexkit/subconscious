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
/// On Windows and Linux, muda scales every picture to 16 by 16 pixels. Windows
/// enlarges the whole menu on a high-resolution display, because this program doesn't
/// declare that it does so itself. For Linux see `sharpen_dots`.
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
    Icon::from_rgba(dots::rgba(color, points, scale), side, side).map_err(io::Error::other)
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
                    dots::rgba(dot.color, PICTURE.0, SCALE),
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
