use crate::messages::WindowIcon;
use anyhow::{Result, bail};

/// Encode straight RGBA pixels into a single-image Windows `.ico` file using an
/// uncompressed 32-bit BGRA DIB XOR bitmap + 1-bpp AND mask.
pub fn encode_rgba_to_ico(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    if width == 0 || height == 0 || width > 256 || height > 256 {
        bail!("ICO dimensions must be 1..=256, got {width}x{height}");
    }
    let expected_len = (width as usize) * (height as usize) * 4;
    if rgba.len() != expected_len {
        bail!(
            "ICO RGBA buffer length mismatch: expected {expected_len}, got {}",
            rgba.len()
        );
    }

    let xor_size = expected_len;
    let and_row_stride = (width as usize).div_ceil(32) * 4;
    let and_size = and_row_stride * (height as usize);
    let dib_header_size = 40usize;
    let bytes_in_res = dib_header_size + xor_size + and_size;
    let image_offset = 6usize + 16usize;

    let mut out = Vec::with_capacity(image_offset + bytes_in_res);

    // ICONDIR (6 bytes)
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type: 1 = icon
    out.extend_from_slice(&1u16.to_le_bytes()); // count: 1 image

    // ICONDIRENTRY (16 bytes)
    out.push(if width == 256 { 0 } else { width as u8 });
    out.push(if height == 256 { 0 } else { height as u8 });
    out.push(0); // color count (0 = >= 8bpp)
    out.push(0); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // color planes
    out.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
    out.extend_from_slice(&(bytes_in_res as u32).to_le_bytes());
    out.extend_from_slice(&(image_offset as u32).to_le_bytes());

    // BITMAPINFOHEADER (40 bytes) — height is doubled (XOR + AND masks).
    out.extend_from_slice(&(dib_header_size as u32).to_le_bytes());
    out.extend_from_slice(&(width as i32).to_le_bytes());
    out.extend_from_slice(&((height * 2) as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // planes
    out.extend_from_slice(&32u16.to_le_bytes()); // bitCount
    out.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&((xor_size + and_size) as u32).to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes()); // xPelsPerMeter
    out.extend_from_slice(&0i32.to_le_bytes()); // yPelsPerMeter
    out.extend_from_slice(&0u32.to_le_bytes()); // clrUsed
    out.extend_from_slice(&0u32.to_le_bytes()); // clrImportant

    // Bottom-up BGRA XOR bitmap.
    let w = width as usize;
    let h = height as usize;
    for y in (0..h).rev() {
        let row_start = y * w * 4;
        for x in 0..w {
            let idx = row_start + x * 4;
            out.push(rgba[idx + 2]); // B
            out.push(rgba[idx + 1]); // G
            out.push(rgba[idx]); // R
            out.push(rgba[idx + 3]); // A
        }
    }

    // Bottom-up 1-bpp AND mask (bit=1 marks transparent pixel).
    for y in (0..h).rev() {
        let row_offset = out.len();
        out.resize(row_offset + and_row_stride, 0u8);
        let row_start = y * w * 4;
        for x in 0..w {
            let alpha = rgba[row_start + x * 4 + 3];
            if alpha < 128 {
                out[row_offset + (x / 8)] |= 0x80u8 >> (x % 8);
            }
        }
    }

    Ok(out)
}

/// Generate a crisp 32x32 RGBA fallback icon for Window Control trays and shortcuts.
pub fn default_app_icon() -> WindowIcon {
    const SIZE: u32 = 32;
    let s = SIZE as usize;
    let mut rgba = vec![0u8; s * s * 4];

    let mut set_px = |x: usize, y: usize, r: u8, g: u8, b: u8, a: u8| {
        if x < s && y < s {
            let idx = (y * s + x) * 4;
            rgba[idx] = r;
            rgba[idx + 1] = g;
            rgba[idx + 2] = b;
            rgba[idx + 3] = a;
        }
    };

    // Rounded dark-slate app window body with indigo titlebar.
    for y in 2..30 {
        for x in 2..30 {
            let dx_edge = x.min(31 - x);
            let dy_edge = y.min(31 - y);
            let corner_cut = (dx_edge == 2 && dy_edge <= 3) || (dx_edge == 3 && dy_edge == 2);
            if corner_cut {
                continue;
            }
            let is_border = dx_edge == 2 || dy_edge == 2 || (dx_edge == 3 && dy_edge == 3);
            if is_border {
                set_px(x, y, 99, 102, 241, 255); // Indigo-500 border
            } else if y < 9 {
                set_px(x, y, 79, 70, 229, 255); // Indigo-600 titlebar
            } else {
                set_px(x, y, 22, 27, 42, 255); // Slate-900 client area
            }
        }
    }

    // Two subtle window buttons on top-right of titlebar.
    set_px(25, 5, 224, 231, 255, 255);
    set_px(26, 5, 224, 231, 255, 255);
    set_px(22, 5, 165, 180, 252, 255);
    set_px(23, 5, 165, 180, 252, 255);

    // Stylized stream/play glyph centered in the lower client area (rows 13..=25).
    for row in 0..13usize {
        let half_dist = row.abs_diff(6);
        let width_cols = (7usize).saturating_sub(half_dist) * 2;
        let y = 13 + row;
        for dx in 0..width_cols {
            set_px(11 + dx, y, 248, 250, 252, 255);
        }
    }

    WindowIcon {
        width: SIZE,
        height: SIZE,
        rgba,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_rgba_to_ico_structure_and_bottom_up_pixels() {
        // 3x2 image with odd width so AND mask row padding to 4 bytes is exercised.
        #[rustfmt::skip]
        let rgba = [
            // row 0 (top): red(opaque), green(transparent), blue(opaque)
            255, 0, 0, 255,   0, 255, 0, 0,   0, 0, 255, 255,
            // row 1 (bottom): white(opaque), black(semi-transparent < 128), yellow(opaque)
            255, 255, 255, 255,   0, 0, 0, 100,   255, 255, 0, 255,
        ];
        let ico = encode_rgba_to_ico(3, 2, &rgba).expect("encode ico");

        // Header + dir entry
        assert_eq!(&ico[0..6], &[0, 0, 1, 0, 1, 0]);
        assert_eq!(ico[6], 3);
        assert_eq!(ico[7], 2);
        assert_eq!(u16::from_le_bytes([ico[10], ico[11]]), 1);
        assert_eq!(u16::from_le_bytes([ico[12], ico[13]]), 32);
        let bytes_in_res = u32::from_le_bytes(ico[14..18].try_into().unwrap()) as usize;
        let offset = u32::from_le_bytes(ico[18..22].try_into().unwrap()) as usize;
        assert_eq!(offset, 22);
        // DIB(40) + XOR(3*2*4=24) + AND(4*2=8) = 72
        assert_eq!(bytes_in_res, 72);
        assert_eq!(ico.len(), 22 + 72);

        // BITMAPINFOHEADER
        assert_eq!(u32::from_le_bytes(ico[22..26].try_into().unwrap()), 40);
        assert_eq!(i32::from_le_bytes(ico[26..30].try_into().unwrap()), 3);
        assert_eq!(i32::from_le_bytes(ico[30..34].try_into().unwrap()), 4); // 2 * height

        // First XOR pixel is bottom-left: white opaque -> BGRA [255, 255, 255, 255]
        assert_eq!(&ico[62..66], &[255, 255, 255, 255]);
        // Top-left pixel is near end of XOR: red -> BGRA [0, 0, 255, 255]
        let top_left = 62 + 3 * 4;
        assert_eq!(&ico[top_left..top_left + 4], &[0, 0, 255, 255]);

        // AND mask starts at 62 + 24 = 86 (bottom row first: x=1 transparent -> bit 0x40)
        assert_eq!(ico[86], 0x40);
        assert_eq!(&ico[87..90], &[0, 0, 0]);
        // Top row AND mask (x=1 transparent -> bit 0x40)
        assert_eq!(ico[90], 0x40);
    }

    #[test]
    fn encode_rgba_to_ico_256_encodes_zero_dim_and_rejects_bad_inputs() {
        let px = vec![255u8; 256 * 256 * 4];
        let ico = encode_rgba_to_ico(256, 256, &px).expect("256x256 ico");
        assert_eq!(ico[6], 0);
        assert_eq!(ico[7], 0);

        assert!(encode_rgba_to_ico(0, 16, &[]).is_err());
        assert!(encode_rgba_to_ico(257, 16, &vec![0u8; 257 * 16 * 4]).is_err());
        assert!(encode_rgba_to_ico(4, 4, &[0u8; 12]).is_err());
    }

    #[test]
    fn default_app_icon_valid_ico() {
        let icon = default_app_icon();
        assert_eq!(icon.width, 32);
        assert_eq!(icon.height, 32);
        assert_eq!(icon.rgba.len(), 32 * 32 * 4);
        assert_eq!(icon.rgba[3], 0); // outer corner transparent
        let ico = encode_rgba_to_ico(icon.width, icon.height, &icon.rgba).expect("encode default");
        assert!(!ico.is_empty());
    }
}
