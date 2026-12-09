//! Windows clipboard formats as the wire carries them: a `CF_HDROP` file list
//! (a `DROPFILES` block), the remote's file list as a `FILEGROUPDESCRIPTORW`
//! a `CF_DIB` picture, which crosses as PNG, and `HTML Format` (CF_HTML),
//! which crosses as `text/html`. Pure byte work, so it is tested on any
//! platform.

use gliff_proto::ClipboardFile;

/// Size of the `DROPFILES` header in front of the names.
#[cfg(test)]
const DROPFILES_LEN: usize = 20;
/// Size of a `BITMAPINFOHEADER`.
const INFO_LEN: usize = 40;
const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;
/// Cap on a decoded picture, so a small PNG cannot claim a huge buffer: 8K
/// by 8K at four bytes a pixel.
const MAX_PIXEL_BYTES: usize = 256 * 1024 * 1024;

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn i32_at(b: &[u8], at: usize) -> Option<i32> {
    u32_at(b, at).map(|v| v as i32)
}

/// The paths of a `DROPFILES` block, as UTF-16 without their NULs. A block
/// of ANSI names (very old programs) or a broken one gives none.
pub fn parse_dropfiles(block: &[u8]) -> Vec<Vec<u16>> {
    let (Some(start), Some(wide)) = (u32_at(block, 0), i32_at(block, 16)) else {
        return Vec::new();
    };
    let Some(names) = block.get(start as usize..) else {
        return Vec::new();
    };
    if wide == 0 {
        return Vec::new();
    }
    let units: Vec<u16> = names
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    units
        .split(|&u| u == 0)
        .take_while(|name| !name.is_empty())
        .map(<[u16]>::to_vec)
        .collect()
}

/// A `DROPFILES` block of wide names, as Explorer puts on `CF_HDROP`.
#[cfg(test)]
pub fn dropfiles(paths: &[Vec<u16>]) -> Vec<u8> {
    let mut out = Vec::with_capacity(
        DROPFILES_LEN + paths.iter().map(|p| p.len() * 2 + 2).sum::<usize>() + 2,
    );
    out.extend_from_slice(&(DROPFILES_LEN as u32).to_le_bytes()); // pFiles
    out.extend_from_slice(&[0; 12]); // pt, fNC
    out.extend_from_slice(&1u32.to_le_bytes()); // fWide
    for unit in paths.iter().flat_map(|p| p.iter().copied().chain([0])) {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out.extend_from_slice(&[0, 0]);
    out
}

/// Size of a `FILEDESCRIPTORW`.
const DESCRIPTOR_LEN: usize = 592;
/// Offset of its name: flags, CLSID, size and point, attributes, three
/// times and the size in two halves come first.
const NAME_AT: usize = 72;
/// Its name holds `MAX_PATH` units with the NUL.
const NAME_UNITS: usize = 260;
const FD_ATTRIBUTES: u32 = 0x4;
const FD_FILESIZE: u32 = 0x40;
const FD_PROGRESSUI: u32 = 0x4000;
const FD_UNICODE: u32 = 0x8000_0000;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;

/// The `FILEGROUPDESCRIPTORW` naming the remote's files, in offer order so
/// the descriptor index is the file's index, with `\\` paths. `None` if a
/// path does not fit a descriptor's name.
pub fn file_descriptors(files: &[ClipboardFile]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(4 + files.len() * DESCRIPTOR_LEN);
    out.extend_from_slice(&u32::try_from(files.len()).ok()?.to_le_bytes());
    for f in files {
        let name: Vec<u16> = f.path.replace('/', "\\").encode_utf16().collect();
        if name.len() >= NAME_UNITS {
            return None;
        }
        let mut d = [0u8; DESCRIPTOR_LEN];
        let flags = FD_ATTRIBUTES | FD_FILESIZE | FD_PROGRESSUI | FD_UNICODE;
        d[0..4].copy_from_slice(&flags.to_le_bytes());
        let attributes = if f.dir {
            FILE_ATTRIBUTE_DIRECTORY
        } else {
            FILE_ATTRIBUTE_NORMAL
        };
        d[36..40].copy_from_slice(&attributes.to_le_bytes());
        d[64..68].copy_from_slice(&((f.size >> 32) as u32).to_le_bytes());
        d[68..72].copy_from_slice(&(f.size as u32).to_le_bytes());
        for (i, unit) in name.iter().enumerate() {
            d[NAME_AT + i * 2..NAME_AT + i * 2 + 2].copy_from_slice(&unit.to_le_bytes());
        }
        out.extend_from_slice(&d);
    }
    Some(out)
}

/// A `CF_DIB` picture as PNG. Takes 24- and 32-bit pictures, plain or with
/// the usual BGR masks; a 32-bit picture whose alpha is all zero (the byte
/// is unused in most) is taken as opaque. Anything else gives `None`.
pub fn dib_to_png(dib: &[u8]) -> Option<Vec<u8>> {
    let header = u32_at(dib, 0)? as usize;
    let width = i32_at(dib, 4)?;
    let height = i32_at(dib, 8)?;
    let bits = u16_at(dib, 14)?;
    let compression = u32_at(dib, 16)?;
    let colours = u32_at(dib, 32)? as usize;
    if header < INFO_LEN || width <= 0 || height == 0 || height == i32::MIN {
        return None;
    }
    let (w, h) = (width as u32, height.unsigned_abs());
    if (w as usize).checked_mul(h as usize)?.checked_mul(4)? > MAX_PIXEL_BYTES {
        return None;
    }
    let mut data = header.checked_add(colours.checked_mul(4)?)?;
    match (compression, bits) {
        (BI_RGB, 24 | 32) => {}
        (BI_BITFIELDS, 32) => {
            // Masks follow a plain header, or sit inside a bigger one.
            let masks = (u32_at(dib, 40)?, u32_at(dib, 44)?, u32_at(dib, 48)?);
            if masks != (0x00FF_0000, 0x0000_FF00, 0x0000_00FF) {
                return None;
            }
            if header == INFO_LEN {
                data += 12;
            }
        }
        _ => return None,
    }
    let px = usize::from(bits / 8);
    let stride = (w as usize * px).div_ceil(4) * 4;
    let pixels = dib.get(data..data.checked_add(stride.checked_mul(h as usize)?)?)?;
    let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
    for y in 0..h as usize {
        // A positive height stores the bottom row first.
        let row = if height > 0 { h as usize - 1 - y } else { y };
        let row = &pixels[row * stride..row * stride + w as usize * px];
        for p in row.chunks_exact(px) {
            let a = if px == 4 { p[3] } else { 255 };
            rgba.extend_from_slice(&[p[2], p[1], p[0], a]);
        }
    }
    if px == 4 && rgba.chunks_exact(4).all(|p| p[3] == 0) {
        rgba.chunks_exact_mut(4).for_each(|p| p[3] = 255);
    }
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().ok()?.write_image_data(&rgba).ok()?;
    Some(out)
}

/// A PNG as a 32-bit `CF_DIB` (bottom-up, alpha in the fourth byte), or
/// `None` if it does not decode.
pub fn png_to_dib(png_bytes: &[u8]) -> Option<Vec<u8>> {
    let mut decoder = png::Decoder::new_with_limits(
        png_bytes,
        png::Limits {
            bytes: MAX_PIXEL_BYTES,
        },
    );
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    let (w, h) = reader.info().size();
    // The decoder's limit covers only its own buffers, not the picture.
    let pixels = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    if w == 0 || h == 0 || pixels > MAX_PIXEL_BYTES || reader.output_buffer_size() > MAX_PIXEL_BYTES
    {
        return None;
    }
    let mut buf = vec![0; reader.output_buffer_size()];
    let frame = reader.next_frame(&mut buf).ok()?;
    let channels = match frame.color_type {
        png::ColorType::Grayscale => 1,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        png::ColorType::Indexed => return None,
    };
    let (w, h) = (w as usize, h as usize);
    let size = w.checked_mul(h)?.checked_mul(4)?;
    let mut out = Vec::with_capacity(INFO_LEN + size);
    for v in [INFO_LEN as u32, w as u32, h as u32] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(&1u16.to_le_bytes()); // planes
    out.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
    out.extend_from_slice(&BI_RGB.to_le_bytes());
    out.extend_from_slice(&[0; 20]); // image size (may be 0 for BI_RGB), resolution, palette
    for y in (0..h).rev() {
        let row = &buf[y * frame.line_size..][..w * channels];
        for p in row.chunks_exact(channels) {
            let (r, g, b, a) = match *p {
                [v] => (v, v, v, 255),
                [v, a] => (v, v, v, a),
                [r, g, b] => (r, g, b, 255),
                [r, g, b, a] => (r, g, b, a),
                _ => unreachable!("chunks of `channels` bytes"),
            };
            out.extend_from_slice(&[b, g, r, a]);
        }
    }
    Some(out)
}

const HTML_PREFIX: &str = "<html><body>\r\n<!--StartFragment-->";
const HTML_SUFFIX: &str = "<!--EndFragment-->\r\n</body></html>";
/// Digits of each offset in the CF_HTML header.
const HEADER_FIELD: usize = 10;

/// `html` as CF_HTML (`HTML Format`): a header of UTF-8 byte offsets, then
/// the fragment between its markers inside a minimal page, NUL-terminated.
pub fn html_to_cf_html(html: &str) -> Vec<u8> {
    let head = |start_html: usize, end_html: usize, start_frag: usize, end_frag: usize| {
        format!(
            "Version:0.9\r\nStartHTML:{start_html:0w$}\r\nEndHTML:{end_html:0w$}\r\nStartFragment:{start_frag:0w$}\r\nEndFragment:{end_frag:0w$}\r\n",
            w = HEADER_FIELD
        )
    };
    // The offsets are fixed-width, so the header's length does not depend on
    // them.
    let len = head(0, 0, 0, 0).len();
    let start_frag = len + HTML_PREFIX.len();
    let end_frag = start_frag + html.len();
    let end_html = end_frag + HTML_SUFFIX.len();
    let mut out = head(len, end_html, start_frag, end_frag).into_bytes();
    out.extend_from_slice(HTML_PREFIX.as_bytes());
    out.extend_from_slice(html.as_bytes());
    out.extend_from_slice(HTML_SUFFIX.as_bytes());
    out.push(0);
    out
}

/// The value of a header field of CF_HTML, such as `StartFragment`.
fn header_field(header: &str, name: &str) -> Option<usize> {
    header
        .lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))?
        .trim()
        .parse()
        .ok()
}

/// The HTML fragment of CF_HTML bytes, found by the header's offsets. `None`
/// if the header is missing or its offsets do not fit the data or fall
/// inside a UTF-8 character.
pub fn cf_html_to_html(data: &[u8]) -> Option<String> {
    let data = data.strip_suffix(&[0]).unwrap_or(data);
    // The header is ASCII and ends before the first tag.
    let header_end = data.iter().position(|&b| b == b'<').unwrap_or(data.len());
    let header = std::str::from_utf8(&data[..header_end]).ok()?;
    let start = header_field(header, "StartFragment")?;
    let end = header_field(header, "EndFragment")?;
    if start > end {
        return None;
    }
    String::from_utf8(data.get(start..end)?.to_vec()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn a_file_list_crosses_through_dropfiles() {
        let paths = vec![
            wide(r"C:\Users\ana\a.txt"),
            wide(r"C:\Users\ana\photos \u{e9}"),
        ];
        let block = dropfiles(&paths);
        assert_eq!(&block[..4], &[20, 0, 0, 0]);
        assert_eq!(&block[block.len() - 4..], &[0; 4]);
        assert_eq!(parse_dropfiles(&block), paths);
    }

    #[test]
    fn an_ansi_or_broken_dropfiles_gives_no_paths() {
        let mut ansi = dropfiles(&[wide("a")]);
        ansi[16] = 0;
        assert!(parse_dropfiles(&ansi).is_empty());
        assert!(parse_dropfiles(&[20, 0]).is_empty());
        let mut past_end = dropfiles(&[wide("a")]);
        past_end[0] = 200;
        assert!(parse_dropfiles(&past_end).is_empty());
    }

    #[test]
    fn the_remote_files_are_named_in_offer_order() {
        let files = vec![
            ClipboardFile {
                path: "d".into(),
                size: 0,
                dir: true,
            },
            ClipboardFile {
                path: "d/big \u{e9}.iso".into(),
                size: 0x1_0000_0002,
                dir: false,
            },
        ];
        let block = file_descriptors(&files).unwrap();
        assert_eq!(block.len(), 4 + 2 * DESCRIPTOR_LEN);
        assert_eq!(u32_at(&block, 0), Some(2));
        let second = &block[4 + DESCRIPTOR_LEN..];
        assert_eq!(u32_at(&block, 4 + 36), Some(FILE_ATTRIBUTE_DIRECTORY));
        assert_eq!(u32_at(second, 36), Some(FILE_ATTRIBUTE_NORMAL));
        assert_eq!((u32_at(second, 64), u32_at(second, 68)), (Some(1), Some(2)));
        let name: Vec<u16> = second[NAME_AT..NAME_AT + NAME_UNITS * 2]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&u| u != 0)
            .collect();
        assert_eq!(String::from_utf16(&name).unwrap(), "d\\big \u{e9}.iso");
    }

    #[test]
    fn a_path_too_long_for_a_descriptor_gives_none() {
        let long = ClipboardFile {
            path: "a".repeat(NAME_UNITS),
            size: 1,
            dir: false,
        };
        assert!(file_descriptors(&[long]).is_none());
    }

    /// A 2x2 BITMAPINFOHEADER picture of `bits` per pixel with these
    /// rows, top first, written bottom-up as Windows stores them.
    fn dib(bits: u16, compression: u32, top_down: bool, rows: [[&[u8]; 2]; 2]) -> Vec<u8> {
        let mut d = Vec::new();
        let height: i32 = if top_down { -2 } else { 2 };
        for v in [40u32, 2, height as u32] {
            d.extend_from_slice(&v.to_le_bytes());
        }
        d.extend_from_slice(&1u16.to_le_bytes());
        d.extend_from_slice(&bits.to_le_bytes());
        d.extend_from_slice(&compression.to_le_bytes());
        d.extend_from_slice(&[0; 20]);
        if compression == BI_BITFIELDS {
            for m in [0x00FF_0000u32, 0x0000_FF00, 0x0000_00FF] {
                d.extend_from_slice(&m.to_le_bytes());
            }
        }
        let order: Vec<_> = if top_down { vec![0, 1] } else { vec![1, 0] };
        for y in order {
            let mut row: Vec<u8> = rows[y].concat();
            while !row.len().is_multiple_of(4) {
                row.push(0);
            }
            d.extend_from_slice(&row);
        }
        d
    }

    fn decode(png_bytes: &[u8]) -> (u32, u32, Vec<u8>) {
        let mut reader = png::Decoder::new(png_bytes).read_info().unwrap();
        let mut buf = vec![0; reader.output_buffer_size()];
        let info = reader.next_frame(&mut buf).unwrap();
        assert_eq!(info.color_type, png::ColorType::Rgba);
        buf.truncate(info.buffer_size());
        (info.width, info.height, buf)
    }

    const RED: [u8; 4] = [255, 0, 0, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    const BLUE: [u8; 4] = [0, 0, 255, 255];
    const WHITE: [u8; 4] = [255, 255, 255, 255];

    fn picture() -> Vec<u8> {
        [RED, GREEN, BLUE, WHITE].concat()
    }

    #[test]
    fn a_24_bit_dib_becomes_an_opaque_png() {
        let d = dib(
            24,
            BI_RGB,
            false,
            [[&[0, 0, 255], &[0, 255, 0]], [&[255, 0, 0], &[255; 3]]],
        );
        assert_eq!(decode(&dib_to_png(&d).unwrap()), (2, 2, picture()));
    }

    #[test]
    fn a_32_bit_dib_keeps_its_alpha_unless_it_is_all_zero() {
        let unused = dib(
            32,
            BI_RGB,
            true,
            [
                [&[0, 0, 255, 0], &[0, 255, 0, 0]],
                [&[255, 0, 0, 0], &[255, 255, 255, 0]],
            ],
        );
        assert_eq!(decode(&dib_to_png(&unused).unwrap()), (2, 2, picture()));
        let alpha = dib(
            32,
            BI_BITFIELDS,
            false,
            [
                [&[0, 0, 255, 128], &[0, 255, 0, 255]],
                [&[255, 0, 0, 255], &[255; 4]],
            ],
        );
        let (_, _, px) = decode(&dib_to_png(&alpha).unwrap());
        assert_eq!(&px[..4], &[255, 0, 0, 128]);
        assert_eq!(&px[4..], &picture()[4..]);
    }

    #[test]
    fn a_dib_this_cannot_read_gives_none() {
        let paletted = dib(8, BI_RGB, false, [[&[0], &[1]], [&[1], &[0]]]);
        assert!(dib_to_png(&paletted).is_none());
        let mut short = dib(24, BI_RGB, false, [[&[0; 3], &[0; 3]], [&[0; 3], &[0; 3]]]);
        short.truncate(50);
        assert!(dib_to_png(&short).is_none());
    }

    #[test]
    fn a_png_becomes_a_bottom_up_dib_and_back() {
        let d = dib(
            32,
            BI_RGB,
            false,
            [
                [&[0, 0, 255, 255], &[0, 255, 0, 255]],
                [&[255, 0, 0, 255], &[255; 4]],
            ],
        );
        let png_bytes = dib_to_png(&d).unwrap();
        assert_eq!(png_to_dib(&png_bytes).unwrap(), d);
        assert!(png_to_dib(b"not a png").is_none());
    }

    #[test]
    fn html_crosses_through_cf_html_with_utf8_offsets() {
        let html = "<b>caf\u{e9} \u{1f600}</b>";
        let data = html_to_cf_html(html);
        let text = std::str::from_utf8(&data[..data.len() - 1]).unwrap();
        assert!(text.starts_with("Version:0.9\r\nStartHTML:"));
        assert_eq!(data.last(), Some(&0));
        let field = |n: &str| header_field(text, n).unwrap();
        // The offsets count bytes, not characters.
        assert_eq!(
            &data[field("StartFragment")..field("EndFragment")],
            html.as_bytes()
        );
        assert_eq!(field("EndHTML"), data.len() - 1);
        assert!(data[field("StartHTML")..].starts_with(b"<html>"));
        assert_eq!(cf_html_to_html(&data).as_deref(), Some(html));
    }

    #[test]
    fn a_browsers_cf_html_gives_its_fragment() {
        let body =
            "<html><body>\r\n<!--StartFragment--><b>hi</b><!--EndFragment-->\r\n</body></html>";
        let head = "Version:1.0\r\nStartHTML:0000000097\r\nEndHTML:0000000200\r\nSourceURL:https://x/\r\nStartFragment:0000000130\r\nEndFragment:0000000138\r\n";
        let mut data = head.as_bytes().to_vec();
        data.extend_from_slice(body.as_bytes());
        let start = head.len() + "<html><body>\r\n<!--StartFragment-->".len();
        let fixed = String::from_utf8(data.clone())
            .unwrap()
            .replace("0000000130", &format!("{start:010}"))
            .replace("0000000138", &format!("{:010}", start + 9));
        assert_eq!(
            cf_html_to_html(fixed.as_bytes()).as_deref(),
            Some("<b>hi</b>")
        );
    }

    #[test]
    fn a_broken_cf_html_gives_none() {
        assert!(cf_html_to_html(b"").is_none());
        assert!(cf_html_to_html(b"<b>no header</b>").is_none());
        let mut data = html_to_cf_html("<i>x</i>");
        data.truncate(data.len() / 2);
        assert!(cf_html_to_html(&data).is_none());
        let reversed = b"StartFragment:0000000009\r\nEndFragment:0000000003\r\n<b>abc</b>";
        assert!(cf_html_to_html(reversed).is_none());
        // An offset into the middle of a character.
        let mut split = html_to_cf_html("\u{e9}");
        let at = split.windows(2).position(|w| w == [0xC3, 0xA9]).unwrap();
        split.remove(at);
        assert!(cf_html_to_html(&split).is_none());
    }
}
