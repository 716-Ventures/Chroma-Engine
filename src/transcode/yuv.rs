use super::VideoDecodeError;

pub(super) fn limited_yuv_to_bgra(y: u8, u: u8, v: u8) -> [u8; 4] {
    let c = i32::from(y).saturating_sub(16);
    let d = i32::from(u) - 128;
    let e = i32::from(v) - 128;
    let red = ((298 * c + 459 * e + 128) >> 8).clamp(0, 255) as u8;
    let green = ((298 * c - 55 * d - 136 * e + 128) >> 8).clamp(0, 255) as u8;
    let blue = ((298 * c + 541 * d + 128) >> 8).clamp(0, 255) as u8;
    [blue, green, red, 255]
}

/// Converts a BT.2020 non-constant-luminance HDR base layer into BT.709
/// before reducing the bit depth. The shoulder uses a fixed SDR reference
/// so consecutive HLS segments do not introduce brightness changes.
#[derive(Debug)]
pub(super) struct HdrToneMapper {
    eotf: Box<[f32]>,
    oetf: Box<[u8]>,
    hlg: bool,
    full_range: bool,
}

impl HdrToneMapper {
    pub(super) fn new(transfer: u8, full_range: bool) -> Self {
        let hlg = transfer == 18;
        let eotf = (0..=4096)
            .map(|i| {
                let value = i as f32 / 4096.0;
                if hlg {
                    // BT.2100 inverse HLG OETF. The display OOTF is applied per pixel.
                    if value <= 0.5 {
                        value * value / 3.0
                    } else {
                        (((value - 0.559_910_7) / 0.178_832_77).exp() + 0.284_668_92) / 12.0
                    }
                } else {
                    // ST 2084 EOTF, in units of the 100-nit SDR reference white.
                    let p = value.powf(32.0 / 2523.0);
                    100.0
                        * ((p - 3424.0 / 4096.0).max(0.0) / (2413.0 / 128.0 - (2392.0 / 128.0) * p))
                            .powf(16384.0 / 2610.0)
                }
            })
            .collect();
        let oetf = (0..=4096)
            .map(|i| {
                let value = i as f32 / 4096.0;
                let gamma = if value < 0.018 {
                    4.5 * value
                } else {
                    1.099 * value.powf(0.45) - 0.099
                };
                (255.0 * gamma).round() as u8
            })
            .collect();
        Self {
            eotf,
            oetf,
            hlg,
            full_range,
        }
    }

    pub(super) fn pixel(&self, y: u16, cb: u16, cr: u16, bit_depth: u8) -> [u8; 4] {
        let scale = f32::from(1_u16 << (bit_depth - 8));
        let (luma, chroma) = if self.full_range {
            let max = f32::from((1_u16 << (bit_depth - 1)) - 1) * 2.0 + 1.0;
            (f32::from(y) / max, max)
        } else {
            ((f32::from(y) / scale - 16.0) / 219.0, 224.0 * scale)
        };
        let cb = (f32::from(cb) - 128.0 * scale) / chroma;
        let cr = (f32::from(cr) - 128.0 * scale) / chroma;
        let linear = |signal: f32| self.eotf[(signal.clamp(0.0, 1.0) * 4096.0 + 0.5) as usize];
        let r = linear(luma + 1.4746 * cr);
        let g = linear(luma - 0.164_553 * cb - 0.571_353 * cr);
        let b = linear(luma + 1.8814 * cb);
        let luminance = 0.2627 * r + 0.6780 * g + 0.0593 * b;
        let hlg_display = if self.hlg {
            10.0 * luminance.powf(0.2)
        } else {
            1.0
        };
        let display_luminance = luminance * hlg_display;
        let excess = (display_luminance - 0.6).max(0.0);
        let mapped = display_luminance.min(0.6) + 0.4 * excess / (excess + 0.4);
        let gain = mapped / luminance.max(f32::EPSILON);
        let rgb = [
            gain * (1.660_491 * r - 0.587_641 * g - 0.072_850 * b),
            gain * (-0.124_550 * r + 1.132_900 * g - 0.008_349 * b),
            gain * (-0.018_151 * r - 0.100_579 * g + 1.118_730 * b),
        ];
        // Pull out-of-gamut colors toward the mapped neutral axis while
        // retaining luminance instead of clipping individual channels.
        let mut saturation: f32 = 1.0;
        for value in rgb {
            if value < 0.0 {
                saturation = saturation.min(mapped / (mapped - value));
            } else if value > 1.0 {
                saturation = saturation.min((1.0 - mapped) / (value - mapped));
            }
        }
        let quantize = |value: f32| {
            let value = mapped + saturation * (value - mapped);
            self.oetf[(value.clamp(0.0, 1.0) * 4096.0 + 0.5) as usize]
        };
        [quantize(rgb[2]), quantize(rgb[1]), quantize(rgb[0]), 255]
    }
}

/// Copies a mapped 8-bit NV12 hardware surface into tightly packed BGRA.
///
/// The source planes may have independent row padding. Odd display dimensions are
/// accepted, with the chroma plane rounded up to the next complete UV sample.
pub fn convert_nv12_to_bgra(
    y_plane: &[u8],
    y_stride: usize,
    uv_plane: &[u8],
    uv_stride: usize,
    width: usize,
    height: usize,
) -> Result<Vec<u8>, VideoDecodeError> {
    if width == 0 || height == 0 {
        return Err(invalid_output("NV12 dimensions must be non-zero"));
    }

    let chroma_width = width.div_ceil(2);
    let chroma_height = height.div_ceil(2);
    let uv_row_bytes = chroma_width
        .checked_mul(2)
        .ok_or_else(|| invalid_output("NV12 chroma row byte count overflowed"))?;
    validate_plane(y_plane, y_stride, width, height, "Y")?;
    validate_plane(uv_plane, uv_stride, uv_row_bytes, chroma_height, "UV")?;

    let output_len = width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| invalid_output("NV12 BGRA byte count overflowed"))?;
    let mut output = vec![0; output_len];
    for row in 0..height {
        let y_row = row * y_stride;
        let uv_row = (row / 2) * uv_stride;
        for column in 0..width {
            let uv_offset = uv_row + (column / 2) * 2;
            let pixel = limited_yuv_to_bgra(
                y_plane[y_row + column],
                uv_plane[uv_offset],
                uv_plane[uv_offset + 1],
            );
            let output_offset = (row * width + column) * 4;
            output[output_offset..output_offset + 4].copy_from_slice(&pixel);
        }
    }
    Ok(output)
}

/// Copies a mapped 10-bit P010 hardware surface into tightly packed BGRA.
///
/// P010 stores each component in the upper ten bits of a little-endian 16-bit
/// sample. The source planes may have independent row padding.
pub fn convert_p010_to_bgra(
    y_plane: &[u8],
    y_stride: usize,
    uv_plane: &[u8],
    uv_stride: usize,
    width: usize,
    height: usize,
) -> Result<Vec<u8>, VideoDecodeError> {
    if width == 0 || height == 0 {
        return Err(invalid_output("P010 dimensions must be non-zero"));
    }

    let y_row_bytes = width
        .checked_mul(2)
        .ok_or_else(|| invalid_output("P010 luma row byte count overflowed"))?;
    let chroma_width = width.div_ceil(2);
    let chroma_height = height.div_ceil(2);
    let uv_row_bytes = chroma_width
        .checked_mul(4)
        .ok_or_else(|| invalid_output("P010 chroma row byte count overflowed"))?;
    validate_plane(y_plane, y_stride, y_row_bytes, height, "Y")?;
    validate_plane(uv_plane, uv_stride, uv_row_bytes, chroma_height, "UV")?;

    let output_len = width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| invalid_output("P010 BGRA byte count overflowed"))?;
    let mut output = vec![0; output_len];
    for row in 0..height {
        let y_row = row * y_stride;
        let uv_row = (row / 2) * uv_stride;
        for column in 0..width {
            let y_offset = y_row + column * 2;
            let uv_offset = uv_row + (column / 2) * 4;
            let y = p010_sample_to_u8(&y_plane[y_offset..y_offset + 2]);
            let u = p010_sample_to_u8(&uv_plane[uv_offset..uv_offset + 2]);
            let v = p010_sample_to_u8(&uv_plane[uv_offset + 2..uv_offset + 4]);
            let pixel = limited_yuv_to_bgra(y, u, v);
            let output_offset = (row * width + column) * 4;
            output[output_offset..output_offset + 4].copy_from_slice(&pixel);
        }
    }
    Ok(output)
}

/// Pack BT.709 SDR RGB into limited-range I420 without a BT.601 conversion.
pub(super) fn bt709_yuv420<'a>(
    bgra: &[u8],
    width: usize,
    height: usize,
    planes: &'a mut Vec<u8>,
) -> openh264::formats::YUVSlices<'a> {
    let size = width * height;
    planes.resize(size + size / 2, 0);
    let (y, chroma) = planes.split_at_mut(size);
    let (u, v) = chroma.split_at_mut(size / 4);
    for (index, &[b, g, r, _]) in bgra.as_chunks::<4>().0.iter().enumerate() {
        y[index] =
            (16 + ((47 * i32::from(r) + 157 * i32::from(g) + 16 * i32::from(b) + 128) >> 8)) as u8;
    }
    for row in (0..height).step_by(2) {
        for column in (0..width).step_by(2) {
            let mut rgb = [0_i32; 3];
            for offset in [0, 1, width, width + 1] {
                let pixel = (row * width + column + offset) * 4;
                rgb[0] += i32::from(bgra[pixel + 2]);
                rgb[1] += i32::from(bgra[pixel + 1]);
                rgb[2] += i32::from(bgra[pixel]);
            }
            let [r, g, b] = rgb;
            let index = row / 2 * (width / 2) + column / 2;
            u[index] = (128 + ((-26 * r - 86 * g + 112 * b + 512) >> 10)) as u8;
            v[index] = (128 + ((112 * r - 102 * g - 10 * b + 512) >> 10)) as u8;
        }
    }
    openh264::formats::YUVSlices::new((y, u, v), (width, height), (width, width / 2, width / 2))
}

fn p010_sample_to_u8(bytes: &[u8]) -> u8 {
    (u16::from_le_bytes([bytes[0], bytes[1]]) >> 8) as u8
}

fn validate_plane(
    plane: &[u8],
    stride: usize,
    row_bytes: usize,
    height: usize,
    name: &str,
) -> Result<(), VideoDecodeError> {
    if stride < row_bytes {
        return Err(invalid_output(format!(
            "NV12 {name} stride {stride} is smaller than its {row_bytes}-byte row"
        )));
    }
    let required = (height - 1)
        .checked_mul(stride)
        .and_then(|offset| offset.checked_add(row_bytes))
        .ok_or_else(|| invalid_output(format!("NV12 {name} plane size overflowed")))?;
    if plane.len() < required {
        return Err(invalid_output(format!(
            "NV12 {name} plane has {} byte(s), expected at least {required}",
            plane.len()
        )));
    }
    Ok(())
}

fn invalid_output(reason: impl Into<String>) -> VideoDecodeError {
    VideoDecodeError::InvalidOutputFormat {
        reason: reason.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bt709_yuv420_uses_709_matrix_for_saturated_red() {
        use openh264::formats::YUVSource as _;
        let bgra = [0, 0, 255, 255].repeat(4);
        let mut planes = Vec::new();
        let yuv = bt709_yuv420(&bgra, 2, 2, &mut planes);
        assert_eq!(yuv.y(), &[63; 4]);
        assert_eq!(yuv.u(), &[102]);
        assert_eq!(yuv.v(), &[240]);
    }

    #[test]
    fn hdr_mapping_preserves_grayscale_and_highlight_detail() {
        for transfer in [16, 18] {
            let mapper = HdrToneMapper::new(transfer, false);
            let grayscale = |y| {
                let pixel = mapper.pixel(y, 512, 512, 10);
                assert_eq!(pixel, [pixel[0], pixel[0], pixel[0], 255]);
                pixel[0]
            };
            assert_eq!(grayscale(64), 0);
            assert!(grayscale(400) < grayscale(700));
            assert!(grayscale(700) < grayscale(900));
            assert!(grayscale(900) <= grayscale(940));
        }
    }

    #[test]
    fn converts_limited_range_black_and_white() {
        let black = convert_nv12_to_bgra(&[16; 4], 2, &[128, 128], 2, 2, 2).unwrap();
        assert_eq!(black, [0, 0, 0, 255].repeat(4));

        let white = convert_nv12_to_bgra(&[235; 4], 2, &[128, 128], 2, 2, 2).unwrap();
        assert_eq!(white, [255, 255, 255, 255].repeat(4));
    }

    #[test]
    fn converts_p010_black_and_white() {
        let black_y = [0x00, 0x10].repeat(4);
        let white_y = [0x00, 0xeb].repeat(4);
        let neutral_uv = [0x00, 0x80].repeat(2);

        let black = convert_p010_to_bgra(&black_y, 4, &neutral_uv, 4, 2, 2).unwrap();
        assert_eq!(black, [0, 0, 0, 255].repeat(4));

        let white = convert_p010_to_bgra(&white_y, 4, &neutral_uv, 4, 2, 2).unwrap();
        assert_eq!(white, [255, 255, 255, 255].repeat(4));
    }

    #[test]
    fn p010_respects_padding_and_rejects_short_planes() {
        let y = [0x00, 0x10, 0x00, 0xeb, 0, 0, 0x00, 0x10, 0x00, 0xeb];
        let uv = [0x00, 0x80, 0x00, 0x80];
        let output = convert_p010_to_bgra(&y, 6, &uv, 4, 2, 2).unwrap();
        assert_eq!(output[0..4], [0, 0, 0, 255]);
        assert_eq!(output[4..8], [255, 255, 255, 255]);

        let error = convert_p010_to_bgra(&y[..9], 6, &uv, 4, 2, 2).unwrap_err();
        assert!(error.to_string().contains("Y plane"));
    }

    #[test]
    fn respects_plane_strides_and_odd_dimensions() {
        let y = [81, 81, 81, 0, 81, 81, 81, 0, 81, 81, 81];
        let uv = [90, 240, 90, 240, 0, 0, 90, 240, 90, 240];
        let output = convert_nv12_to_bgra(&y, 4, &uv, 6, 3, 3).unwrap();
        assert_eq!(output.len(), 3 * 3 * 4);
        assert!(
            output
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| *pixel == [0, 24, 255, 255])
        );
    }

    #[test]
    fn rejects_short_planes_and_invalid_strides() {
        let short_y = convert_nv12_to_bgra(&[16; 3], 2, &[128, 128], 2, 2, 2).unwrap_err();
        assert!(short_y.to_string().contains("Y plane"));

        let short_uv = convert_nv12_to_bgra(&[16; 4], 2, &[128], 2, 2, 2).unwrap_err();
        assert!(short_uv.to_string().contains("UV plane"));

        let narrow_uv = convert_nv12_to_bgra(&[16; 4], 2, &[128, 128], 1, 2, 2).unwrap_err();
        assert!(narrow_uv.to_string().contains("UV stride"));
    }
}
