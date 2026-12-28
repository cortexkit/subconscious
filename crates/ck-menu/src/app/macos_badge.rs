use std::{cell::RefCell, io};

use objc2::{define_class, msg_send, rc::Retained, AnyThread, DefinedClass, MainThreadMarker};
use objc2_app_kit::{NSAutoresizingMaskOptions, NSButton, NSCompositingOperation, NSImage, NSView};
use objc2_foundation::{NSData, NSPoint, NSRect};

define_class!(
    // SAFETY: The view stays on the main thread and has no initialization requirements beyond NSView's.
    #[unsafe(super(NSView))]
    #[ivars = RefCell<Option<Retained<NSImage>>>]
    pub(super) struct BadgeView;

    impl BadgeView {
        // Let the tray's existing click target receive events even over the badge.
        #[unsafe(method_id(hitTest:))]
        fn hit_test(&self, _point: NSPoint) -> Option<Retained<NSView>> {
            None
        }

        #[unsafe(method(isAccessibilityElement))]
        fn is_accessibility_element(&self) -> bool {
            false
        }

        #[unsafe(method(drawRect:))]
        fn draw_badge(&self, _dirty: NSRect) {
            let image = self.ivars().borrow();
            let Some(image) = image.as_deref() else { return };
            // SAFETY: The button owns this subview and AppKit calls drawRect on the main thread.
            let Some(parent) = (unsafe { self.superview() }) else { return };
            let Some(button) = parent.downcast_ref::<NSButton>() else { return };
            let Some(cell) = button.cell() else { return };
            // The badge PNG and template use the same canvas. Match AppKit's image rect.
            let frame = self.convertRect_fromView(cell.imageRectForBounds(button.bounds()), Some(button));
            image.drawInRect_fromRect_operation_fraction(
                frame, NSRect::ZERO, NSCompositingOperation::SourceOver, 1.0,
            );
        }
    }
);

impl BadgeView {
    pub(super) fn attach(button: &NSButton) -> Retained<Self> {
        let this = MainThreadMarker::from(button)
            .alloc()
            .set_ivars(RefCell::new(None));
        // SAFETY: Initialize the view through NSView before adding it to the button.
        let view: Retained<Self> =
            unsafe { msg_send![super(this), initWithFrame: button.bounds()] };
        view.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        button.addSubview(&view);
        view
    }

    pub(super) fn set_png(&self, png: Option<&[u8]>) -> io::Result<()> {
        let image = png
            .map(|png| {
                NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(png))
                    .ok_or_else(|| io::Error::other("could not load menu bar badge"))
            })
            .transpose()?;
        self.ivars().replace(image);
        self.setNeedsDisplay(true);
        Ok(())
    }
}
