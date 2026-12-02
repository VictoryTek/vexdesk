//! The app's icon on its window and taskbar button. `assets/` holds the
//! icon as an SVG and a multi-size `.ico` (which the MSI's shortcuts use);
//! the window takes this 256 px PNG of it.

use winit::window::Icon;

const PNG: &[u8] = include_bytes!("../assets/vexdesk-256.png");

/// The window icon, or None (and a log line) if it cannot be decoded.
pub fn window_icon() -> Option<Icon> {
    let icon = decode(PNG).and_then(|(rgba, width, height)| {
        Icon::from_rgba(rgba, width, height).map_err(anyhow::Error::from)
    });
    icon.inspect_err(|e| tracing::warn!("no window icon: {e:#}"))
        .ok()
}

/// The PNG's pixels as 8-bit RGBA, with its width and height.
fn decode(png_bytes: &[u8]) -> anyhow::Result<(Vec<u8>, u32, u32)> {
    let mut reader = png::Decoder::new(png_bytes).read_info()?;
    let mut rgba = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut rgba)?;
    anyhow::ensure!(
        (info.color_type, info.bit_depth) == (png::ColorType::Rgba, png::BitDepth::Eight),
        "the icon is {:?} {:?}, not 8-bit RGBA",
        info.color_type,
        info.bit_depth
    );
    rgba.truncate(info.buffer_size());
    Ok((rgba, info.width, info.height))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_embedded_icon_is_a_256_px_rgba_picture() {
        let (rgba, width, height) = decode(PNG).unwrap();
        assert_eq!((width, height), (256, 256));
        assert_eq!(rgba.len(), 256 * 256 * 4);
        assert!(window_icon().is_some());
    }
}
