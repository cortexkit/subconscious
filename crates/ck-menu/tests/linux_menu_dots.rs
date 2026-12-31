//! The dots as a Linux desktop gets them: libdbusmenu reads the GTK menu and sends
//! each row's label and picture over D-Bus.

#![cfg(target_os = "linux")]

#[path = "../src/app/dots.rs"]
mod dots;
mod menu_dots;
#[path = "../src/app/native_menu.rs"]
mod native_menu;
/// The files included above name the model as they do in the program.
mod model {
    pub use ck_menu::model::*;
}

use std::ffi::{c_char, c_void, CStr};

use gtk::{
    glib::{ffi, translate::*, Variant},
    prelude::*,
};
use libloading::Library;
use muda::{ContextMenu, Menu};

type Parse = unsafe extern "C" fn(*mut gtk::ffi::GtkWidget) -> *mut c_void;
type Children = unsafe extern "C" fn(*mut c_void) -> *mut ffi::GList;
type Property = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut ffi::GVariant;

struct DbusMenu {
    glib: Library,
    gtk: Library,
}

impl DbusMenu {
    fn load() -> Self {
        // SAFETY: The program's tray backend loads the same libraries.
        unsafe {
            Self {
                glib: Library::new("libdbusmenu-glib.so.4").unwrap(),
                gtk: Library::new("libdbusmenu-gtk3.so.4").unwrap(),
            }
        }
    }

    fn parse(&self, menu: &gtk::Menu) -> *mut c_void {
        // SAFETY: The function has this signature and the caller keeps the menu alive.
        unsafe {
            let parse = self
                .gtk
                .get::<Parse>(b"dbusmenu_gtk_parse_menu_structure\0")
                .unwrap();
            parse(menu.upcast_ref::<gtk::Widget>().to_glib_none().0)
        }
    }

    fn children(&self, item: *mut c_void) -> Vec<*mut c_void> {
        // SAFETY: `item` comes from `parse`, which owns it and its list of children.
        unsafe {
            let children = self
                .glib
                .get::<Children>(b"dbusmenu_menuitem_get_children\0")
                .unwrap();
            let mut next = children(item);
            let mut found = Vec::new();
            while let Some(link) = next.as_ref() {
                found.push(link.data);
                next = link.next;
            }
            found
        }
    }

    fn property(&self, item: *mut c_void, name: &CStr) -> Option<Variant> {
        // SAFETY: As for `children`. The item keeps its reference to the value.
        unsafe {
            let property = self
                .glib
                .get::<Property>(b"dbusmenu_menuitem_property_get_variant\0")
                .unwrap();
            from_glib_none(property(item, name.as_ptr()))
        }
    }

    fn label(&self, item: *mut c_void) -> Option<String> {
        self.property(item, c"label")?.get()
    }
}

#[test]
#[ignore = "needs a display and libdbusmenu-gtk3"]
fn linux_desktop_gets_each_module_row_with_its_dot() {
    gtk::init().unwrap();
    native_menu::show_pictures();
    let menu = Menu::new();
    native_menu::fill(&menu, &menu_dots::items()).unwrap();

    // Never unloaded: GTK keeps calling into the libraries while it drops the menu.
    let library = std::mem::ManuallyDrop::new(DbusMenu::load());
    let native = menu.gtk_context_menu();
    let root = library.parse(&native);
    let modules = library
        .children(root)
        .into_iter()
        .find(|item| library.label(*item).as_deref() == Some("Modules"))
        .unwrap();
    assert!(library.property(modules, c"icon-data").is_none());
    let rows = library.children(modules);
    assert_eq!(rows.len(), menu_dots::ROWS.len());
    for (row, expected) in rows.into_iter().zip(menu_dots::ROWS) {
        assert_eq!(library.label(row).as_deref(), Some(expected.name));
        let first = library.children(row)[0];
        assert_eq!(library.label(first).as_deref(), Some(expected.line));

        let data: Vec<u8> = library
            .property(row, c"icon-data")
            .expect("a dot")
            .get()
            .unwrap();
        let mut reader = png::Decoder::new(std::io::Cursor::new(data))
            .read_info()
            .unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let frame = reader.next_frame(&mut pixels).unwrap();
        assert_eq!(frame.color_type, png::ColorType::Rgba);
        assert_eq!((frame.width, frame.height), (32, 32));
        expected.check_picture(&pixels, 2.0);
    }
}
