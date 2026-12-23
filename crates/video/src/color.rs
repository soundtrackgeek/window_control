/// Rounds a dimension up to an even integer >= 64 (required by H.264 YUV 4:2:0).
#[inline]
pub fn even_dim(v: u32) -> u32 {
    ((v + 1) & !1).max(64)
}

/// Converts BGRA8 pixels to BT.709 limited-range NV12, returning the padded `(enc_w, enc_h)`.
pub fn bgra_to_nv12(
    bgra: &[u8],
    src_w: u32,
    src_h: u32,
    src_stride: usize,
    dst_nv12: &mut Vec<u8>,
) -> (u32, u32) {
    assert!(src_w > 0 && src_h > 0, "source dimensions must be > 0");
    let enc_w = even_dim(src_w);
    let enc_h = even_dim(src_h);
    let y_size = (enc_w as usize) * (enc_h as usize);
    let total_size = y_size + y_size / 2;
    dst_nv12.resize(total_size, 0);

    let (y_plane, uv_plane) = dst_nv12.split_at_mut(y_size);
    let enc_w_usize = enc_w as usize;
    let enc_h_usize = enc_h as usize;
    let max_sx = (src_w - 1) as usize;
    let max_sy = (src_h - 1) as usize;

    for y in 0..enc_h_usize {
        let sy = y.min(max_sy);
        let row_src = &bgra[sy * src_stride..];
        let row_y = &mut y_plane[y * enc_w_usize..(y + 1) * enc_w_usize];
        for (x, y_out) in row_y.iter_mut().enumerate() {
            let sx = x.min(max_sx) * 4;
            let b = row_src[sx] as i32;
            let g = row_src[sx + 1] as i32;
            let r = row_src[sx + 2] as i32;
            let luma = ((47 * r + 157 * g + 16 * b + 128) >> 8) + 16;
            *y_out = luma.clamp(16, 235) as u8;
        }
    }

    for by in 0..(enc_h_usize / 2) {
        let sy0 = (by * 2).min(max_sy);
        let sy1 = (by * 2 + 1).min(max_sy);
        let row0 = &bgra[sy0 * src_stride..];
        let row1 = &bgra[sy1 * src_stride..];
        let uv_row = &mut uv_plane[by * enc_w_usize..(by + 1) * enc_w_usize];
        for bx in 0..(enc_w_usize / 2) {
            let sx0 = (bx * 2).min(max_sx) * 4;
            let sx1 = (bx * 2 + 1).min(max_sx) * 4;

            let b = (row0[sx0] as i32
                + row0[sx1] as i32
                + row1[sx0] as i32
                + row1[sx1] as i32
                + 2)
                >> 2;
            let g = (row0[sx0 + 1] as i32
                + row0[sx1 + 1] as i32
                + row1[sx0 + 1] as i32
                + row1[sx1 + 1] as i32
                + 2)
                >> 2;
            let r = (row0[sx0 + 2] as i32
                + row0[sx1 + 2] as i32
                + row1[sx0 + 2] as i32
                + row1[sx1 + 2] as i32
                + 2)
                >> 2;

            let u = ((-26 * r - 86 * g + 112 * b + 128) >> 8) + 128;
            let v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
            uv_row[bx * 2] = u.clamp(16, 240) as u8;
            uv_row[bx * 2 + 1] = v.clamp(16, 240) as u8;
        }
    }

    (enc_w, enc_h)
}

/// Converts BT.709 limited-range NV12 (`stride * coded_h` Y plane, then UV plane) into `0x00RRGGBB` pixels for `softbuffer`.
pub fn nv12_to_xrgb_u32(
    nv12: &[u8],
    stride: usize,
    coded_h: usize,
    display_w: u32,
    display_h: u32,
    dst: &mut Vec<u32>,
) {
    let dw = display_w as usize;
    let dh = display_h as usize;
    dst.resize(dw * dh, 0);
    if dw == 0 || dh == 0 || stride == 0 || coded_h == 0 {
        return;
    }

    let y_plane_bytes = stride * coded_h;
    if nv12.len() < y_plane_bytes {
        return;
    }
    let y_plane = &nv12[..y_plane_bytes];
    let uv_plane = &nv12[y_plane_bytes..];

    for y in 0..dh {
        let y_row = &y_plane[y * stride..y * stride + dw];
        let uv_y = y / 2;
        let uv_offset = uv_y * stride;
        let out_row = &mut dst[y * dw..(y + 1) * dw];

        if uv_offset + ((dw + 1) & !1) > uv_plane.len() {
            // Fallback grayscale if UV buffer is somehow shorter than expected.
            for (x, out_px) in out_row.iter_mut().enumerate() {
                let c = (y_row[x] as i32) - 16;
                let g = ((298 * c + 128) >> 8).clamp(0, 255) as u32;
                *out_px = (g << 16) | (g << 8) | g;
            }
            continue;
        }

        let uv_row = &uv_plane[uv_offset..];
        for (x, out_px) in out_row.iter_mut().enumerate() {
            let c = (y_row[x] as i32) - 16;
            let uv_idx = x & !1;
            let d = (uv_row[uv_idx] as i32) - 128;
            let e = (uv_row[uv_idx + 1] as i32) - 128;

            let r = ((298 * c + 459 * e + 128) >> 8).clamp(0, 255) as u32;
            let g = ((298 * c - 55 * d - 136 * e + 128) >> 8).clamp(0, 255) as u32;
            let b = ((298 * c + 541 * d + 128) >> 8).clamp(0, 255) as u32;
            *out_px = (r << 16) | (g << 8) | b;
        }
    }
}

/// Largest centered `(x, y, width, height)` inside `dst` that keeps the aspect ratio of `src`.
/// Differences of up to 2 px (rounding) fill `dst` completely instead of leaving hairline bars.
pub fn fit_rect(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> (u32, u32, u32, u32) {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return (0, 0, dst_w, dst_h);
    }
    let (sw, sh) = (u64::from(src_w), u64::from(src_h));
    let (dw, dh) = (u64::from(dst_w), u64::from(dst_h));
    let (w, h) = if sw * dh > sh * dw {
        (dst_w, ((sh * dw + sw / 2) / sw).max(1) as u32)
    } else {
        (((sw * dh + sh / 2) / sh).max(1) as u32, dst_h)
    };
    if dst_w - w <= 2 && dst_h - h <= 2 {
        return (0, 0, dst_w, dst_h);
    }
    ((dst_w - w) / 2, (dst_h - h) / 2, w, h)
}

/// Copies `src` into `dst`, scaling with nearest-neighbor if dimensions differ. The aspect ratio
/// is kept (see [`fit_rect`]); any area left over is filled with `background`.
pub fn blit_fitted_xrgb(
    src: &[u32],
    src_w: u32,
    src_h: u32,
    dst: &mut [u32],
    dst_w: u32,
    dst_h: u32,
    background: u32,
) {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return;
    }
    if src_w == dst_w && src_h == dst_h && src.len() == dst.len() {
        dst.copy_from_slice(src);
        return;
    }
    let sw = src_w as usize;
    let sh = src_h as usize;
    let pitch = dst_w as usize;
    let (x, y, w, h) = fit_rect(src_w, src_h, dst_w, dst_h);
    if (w, h) != (dst_w, dst_h) {
        dst.fill(background);
    }
    let (x, y, dw, dh) = (x as usize, y as usize, w as usize, h as usize);
    for dy in 0..dh {
        let sy = dy * sh / dh;
        let src_row = &src[sy * sw..(sy + 1) * sw];
        let row_start = (y + dy) * pitch + x;
        let dst_row = &mut dst[row_start..row_start + dw];
        for (dx, out_px) in dst_row.iter_mut().enumerate() {
            let sx = dx * sw / dw;
            *out_px = src_row[sx];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_solid_bgra(w: u32, h: u32, b: u8, g: u8, r: u8) -> Vec<u8> {
        let mut out = vec![0u8; (w as usize) * (h as usize) * 4];
        for px in out.chunks_exact_mut(4) {
            px[0] = b;
            px[1] = g;
            px[2] = r;
            px[3] = 255;
        }
        out
    }

    #[test]
    fn fit_rect_keeps_aspect_ratio() {
        // Maximized 5120x1392 ultrawide window in a maximized 1920x1009 viewer.
        assert_eq!(fit_rect(5120, 1392, 1920, 1009), (0, 243, 1920, 522));
        assert_eq!(fit_rect(1000, 2000, 1920, 1000), (710, 0, 500, 1000));
        assert_eq!(fit_rect(3840, 2160, 1920, 1080), (0, 0, 1920, 1080));
        // Rounding differences do not produce bars.
        assert_eq!(fit_rect(1920, 1009, 1280, 672), (0, 0, 1280, 672));
        assert_eq!(fit_rect(0, 0, 640, 480), (0, 0, 640, 480));
    }

    #[test]
    fn blit_fitted_letterboxes_and_overwrites_stale_pixels() {
        let mut dst = vec![9u32; 4 * 8];
        blit_fitted_xrgb(&[1, 2], 2, 1, &mut dst, 4, 8, 7);
        for (i, row) in dst.chunks_exact(4).enumerate() {
            let expected = if (3..5).contains(&i) { [1, 1, 2, 2] } else { [7; 4] };
            assert_eq!(row, expected, "row {i}");
        }
    }

    #[test]
    fn bgra_nv12_xrgb_roundtrip_colors_and_odd_dimensions() {
        let colors = [
            (0, 0, 0),       // black
            (255, 255, 255), // white
            (128, 128, 128), // mid gray
            (0, 0, 255),     // pure red (BGR)
            (0, 255, 0),     // pure green (BGR)
            (255, 0, 0),     // pure blue (BGR)
        ];

        let mut nv12 = Vec::new();
        let mut xrgb = Vec::new();
        for (b, g, r) in colors {
            let w = 131u32;
            let h = 97u32;
            let bgra = make_solid_bgra(w, h, b, g, r);
            let (enc_w, enc_h) = bgra_to_nv12(&bgra, w, h, (w as usize) * 4, &mut nv12);
            assert_eq!(enc_w, 132);
            assert_eq!(enc_h, 98);
            nv12_to_xrgb_u32(&nv12, enc_w as usize, enc_h as usize, w, h, &mut xrgb);
            assert_eq!(xrgb.len(), (w * h) as usize);

            let px = xrgb[0];
            let got_r = ((px >> 16) & 0xff) as i32;
            let got_g = ((px >> 8) & 0xff) as i32;
            let got_b = (px & 0xff) as i32;
            assert!(
                (got_r - r as i32).abs() <= 4
                    && (got_g - g as i32).abs() <= 4
                    && (got_b - b as i32).abs() <= 4,
                "color mismatch for BGR({b},{g},{r}): got RGB({got_r},{got_g},{got_b})"
            );
        }
    }
}
