use gpui::RenderImage;
use std::{path::Path, sync::Arc};

#[cfg(target_os = "macos")]
pub(crate) fn load_application_icon(path: &Path, edge: u32) -> Option<Arc<RenderImage>> {
    use objc2::{ClassType, rc::autoreleasepool};
    use objc2_app_kit::{
        NSBitmapImageRep, NSCompositingOperation, NSDeviceRGBColorSpace, NSGraphicsContext,
        NSWorkspace,
    };
    use objc2_foundation::{NSCopying, NSPoint, NSRect, NSSize, NSString};

    let mut pixels = vec![0; (edge * edge * 4) as usize];
    let ns_edge = edge as isize;
    let rect = NSRect::new(NSPoint::ZERO, NSSize::new(f64::from(edge), f64::from(edge)));
    autoreleasepool(|_| {
        let path = NSString::from_str(path.to_str()?);
        let mut planes = [pixels.as_mut_ptr()];
        // SAFETY: AppKit permits iconForFile from a worker. Draw a private copy
        // in its thread-local graphics context. The bitmap and context are
        // released before the backing pixel buffer is reused.
        unsafe {
            let bitmap = NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
                NSBitmapImageRep::alloc(),
                planes.as_mut_ptr(),
                ns_edge,
                ns_edge,
                8,
                4,
                true,
                false,
                NSDeviceRGBColorSpace,
                ns_edge * 4,
                32,
            )?;
            let context = NSGraphicsContext::graphicsContextWithBitmapImageRep(&bitmap)?;
            let icon = NSWorkspace::sharedWorkspace().iconForFile(&path).copy();
            NSGraphicsContext::saveGraphicsState_class();
            NSGraphicsContext::setCurrentContext(Some(&context));
            icon.drawInRect_fromRect_operation_fraction(
                rect,
                NSRect::ZERO,
                NSCompositingOperation::Copy,
                1.0,
            );
            NSGraphicsContext::restoreGraphicsState_class();
        }
        Some(())
    })?;

    let mut has_content = false;
    // AppKit writes premultiplied RGBA. GPUI textures use straight BGRA.
    for pixel in pixels.as_chunks_mut::<4>().0 {
        let alpha = u16::from(pixel[3]);
        if alpha == 0 {
            continue;
        }
        has_content = true;
        pixel.swap(0, 2);
        for channel in &mut pixel[..3] {
            *channel = ((u16::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8;
        }
    }
    if !has_content {
        return None;
    }
    let image = image::RgbaImage::from_raw(edge, edge, pixels)?;
    Some(Arc::new(RenderImage::new(smallvec::smallvec![
        image::Frame::new(image)
    ])))
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn load_application_icon(_path: &Path, _edge: u32) -> Option<Arc<RenderImage>> {
    None
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn installed_applications_have_distinct_icons_with_transparency() {
        let calculator =
            load_application_icon(Path::new("/System/Applications/Calculator.app"), 192)
                .expect("Calculator icon");
        let text_edit = load_application_icon(Path::new("/System/Applications/TextEdit.app"), 48)
            .expect("TextEdit menu icon");
        let text_edit_large =
            load_application_icon(Path::new("/System/Applications/TextEdit.app"), 192)
                .expect("TextEdit grid icon");

        let calculator_pixels = calculator.as_bytes(0).expect("Calculator pixels");
        assert_eq!(calculator_pixels.len(), 192 * 192 * 4);
        assert_eq!(
            text_edit.as_bytes(0).expect("TextEdit pixels").len(),
            48 * 48 * 4
        );
        assert!(
            calculator_pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[3] == 0)
        );
        assert_ne!(
            calculator_pixels,
            text_edit_large.as_bytes(0).expect("TextEdit pixels")
        );
    }
}
