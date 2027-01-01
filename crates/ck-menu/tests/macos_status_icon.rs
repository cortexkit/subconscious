#[cfg(target_os = "macos")]
#[path = "../src/app/macos_badge.rs"]
mod macos_badge;

#[cfg(target_os = "macos")]
#[path = "../src/app/dots.rs"]
mod dots;
#[cfg(target_os = "macos")]
mod menu_dots;
#[cfg(target_os = "macos")]
#[path = "../src/app/native_menu.rs"]
mod native_menu;
/// The files included above name the model as they do in the program.
#[cfg(target_os = "macos")]
mod model {
    pub use ck_menu::model::*;
}

// AppKit requires the process's main thread, which the default test harness does not use.
fn main() {
    #[cfg(target_os = "macos")]
    {
        const TESTS: [(&str, fn()); 2] = [
            (
                "macos_status_icon_follows_appearance_without_tinting_the_dot",
                appearance::check,
            ),
            (
                "macos_module_rows_show_their_dot_in_color_with_its_word",
                module_dots::check,
            ),
        ];
        let args: Vec<_> = std::env::args().skip(1).collect();
        if args.iter().any(|arg| arg == "--ignored") {
            return;
        }
        let list = args.iter().any(|arg| arg == "--list");
        for (name, check) in TESTS {
            if list {
                println!("{name}: test");
            } else if args.iter().all(|arg| arg.starts_with('-'))
                || args.iter().any(|arg| name.contains(arg))
            {
                check();
                println!("test {name} ... ok");
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod appearance {
    use std::{fs, io::Cursor, path::Path};

    use objc2::MainThreadMarker;
    use objc2_app_kit::{
        NSAppearance, NSAppearanceCustomization, NSAppearanceName, NSAppearanceNameAqua,
        NSAppearanceNameDarkAqua, NSApplication, NSBitmapImageFileType, NSButton,
    };
    use objc2_foundation::{NSDictionary, NSPoint};
    use tray_icon::{Icon, TrayIconBuilder};

    use super::macos_badge::BadgeView;

    pub(super) fn check() {
        let mtm = MainThreadMarker::new().expect("AppKit test must run on the main thread");
        let _app = NSApplication::sharedApplication(mtm);
        let (rgba, frame) = pixels(include_bytes!("../assets/running-update-template.png"));
        let icon = Icon::from_rgba_with_scale(rgba, frame.width, frame.height, 2.0).unwrap();
        let tray = TrayIconBuilder::new()
            .with_icon_templated(icon)
            .with_tooltip("CortexKit")
            .build()
            .unwrap();
        let button = tray.ns_status_item().unwrap().button(mtm).unwrap();
        let frame = button.cell().unwrap().imageRectForBounds(button.bounds());
        let x = frame.origin.x + frame.size.width * 28.5 / 36.0;
        let top = frame.size.height * 7.5 / 36.0;
        let y = frame.origin.y
            + if button.isFlipped() {
                top
            } else {
                frame.size.height - top
            };
        // SAFETY: The tray owns the button and its enclosing AppKit view on the main thread.
        let parent = unsafe { button.superview() };
        let dot = button.convertPoint_toView(NSPoint::new(x, y), parent.as_deref());
        let target = button
            .hitTest(dot)
            .expect("tray click target under the dot");
        let badge = BadgeView::attach(&button);
        badge
            .set_png(Some(include_bytes!("../assets/update-mark.png")))
            .unwrap();
        assert_eq!(button.hitTest(dot).as_ref(), Some(&target));
        assert_eq!(button.toolTip().unwrap().to_string(), "CortexKit");

        let output = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/out");
        fs::create_dir_all(&output).unwrap();
        // SAFETY: AppKit exports these immutable appearance name constants.
        let (light, dark) = unsafe { (NSAppearanceNameAqua, NSAppearanceNameDarkAqua) };
        let light = render(&button, light, &output.join("cortexkit-menu-icon-aqua.png"));
        let dark = render(
            &button,
            dark,
            &output.join("cortexkit-menu-icon-dark-aqua.png"),
        );
        assert!(logo_ink(&light) < 100, "logo should be dark on Aqua");
        assert!(logo_ink(&dark) > 155, "logo should be light on Dark Aqua");
        assert_eq!(dot_ink(&light), dot_ink(&dark));
    }

    fn render(button: &NSButton, name: &NSAppearanceName, path: &Path) -> Vec<u8> {
        let appearance = NSAppearance::appearanceNamed(name).unwrap();
        button.setAppearance(Some(&appearance));
        let bounds = button.bounds();
        let bitmap = button
            .bitmapImageRepForCachingDisplayInRect(bounds)
            .unwrap();
        button.cacheDisplayInRect_toBitmapImageRep(bounds, &bitmap);
        // SAFETY: An empty dictionary supplies no format-specific properties.
        let data = unsafe {
            bitmap.representationUsingType_properties(
                NSBitmapImageFileType::PNG,
                &NSDictionary::new(),
            )
        }
        .unwrap();
        let png = data.to_vec();
        fs::write(path, &png).unwrap();
        let (pixels, frame) = pixels(&png);
        assert_eq!(frame.color_type, png::ColorType::Rgba);
        pixels
    }

    pub(super) fn pixels(png: &[u8]) -> (Vec<u8>, png::OutputInfo) {
        let mut reader = png::Decoder::new(Cursor::new(png)).read_info().unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let frame = reader.next_frame(&mut pixels).unwrap();
        pixels.truncate(frame.buffer_size());
        (pixels, frame)
    }

    fn logo_ink(bitmap: &[u8]) -> u8 {
        let mut grayscale: Vec<_> = bitmap
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[3] > 0 && p[0].abs_diff(p[2]) < 12)
            .map(|p| p[0])
            .collect();
        grayscale.sort_unstable();
        assert!(!grayscale.is_empty(), "the bitmap must contain the logo");
        grayscale[grayscale.len() / 2]
    }

    fn dot_ink(bitmap: &[u8]) -> [u8; 4] {
        *bitmap
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[2].saturating_sub(p[0]) > 120)
            .max_by_key(|p| p[3])
            .expect("blue update dot should be drawn")
    }
}

#[cfg(target_os = "macos")]
mod module_dots {
    use muda::{ContextMenu, Menu};
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSBitmapImageFileType, NSBitmapImageRep, NSMenu};
    use objc2_foundation::NSDictionary;

    use super::{appearance::pixels, menu_dots, native_menu};

    pub(super) fn check() {
        let mtm = MainThreadMarker::new().expect("AppKit test must run on the main thread");
        let _app = NSApplication::sharedApplication(mtm);
        let menu = Menu::new();
        native_menu::fill(&menu, &menu_dots::items()).unwrap();
        // SAFETY: `menu` owns this NSMenu and lives to the end of the function.
        let native = unsafe { &*menu.ns_menu().cast::<NSMenu>() };
        let modules = native
            .itemArray()
            .iter()
            .find(|item| item.title().to_string() == "Modules")
            .unwrap();
        assert!(modules.image().is_none());
        let rows = modules.submenu().unwrap().itemArray();
        assert_eq!(rows.len(), menu_dots::ROWS.len());
        for (row, expected) in rows.iter().zip(menu_dots::ROWS) {
            assert_eq!(row.title().to_string(), expected.name);
            let first = row.submenu().unwrap().itemAtIndex(0).unwrap();
            assert_eq!(first.title().to_string(), expected.line);

            let image = row.image().expect("a dot");
            assert!(!image.isTemplate(), "macOS draws a template without color");
            assert_eq!(
                image.accessibilityDescription().unwrap().to_string(),
                expected.word
            );
            let size = image.size();
            assert_eq!((size.width, size.height), (18.0, 18.0));
            let bitmap =
                NSBitmapImageRep::imageRepWithData(&image.TIFFRepresentation().unwrap()).unwrap();
            // SAFETY: An empty dictionary supplies no format-specific properties.
            let data = unsafe {
                bitmap.representationUsingType_properties(
                    NSBitmapImageFileType::PNG,
                    &NSDictionary::new(),
                )
            }
            .unwrap();
            let (pixels, frame) = pixels(&data.to_vec());
            assert_eq!(frame.color_type, png::ColorType::Rgba);
            assert_eq!((frame.width, frame.height), (36, 36));
            expected.check_picture(&pixels, 2.0);
        }
    }
}
